//! Atomic namespace operations. Unlinked inodes stay addressable by number
//! until the last handle closes; their orphan entries survive a reboot.

use alloc::{boxed::Box, vec, vec::Vec};

use super::commit::Device;
use super::directory::{Directory, Target, valid_name};
use super::format::{BLOCK_SIZE, Block, Error, NO_BLOCK, WINDOW_BYTES, WINDOW_PAGES, split_page};
use super::objects::{Inode, Kind, Objects, ROOT_INO, Timestamp};
use super::tree::{Store, Tree};
use super::volume::{Budget, Volume};
use super::{window_io, xattr};

const ORPHAN_OWNER: u64 = u64::MAX - 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FsError {
    Disk(Error),
    NotFound,
    Exists,
    NotDirectory,
    IsDirectory,
    NotEmpty,
    TooManyLinks,
    NameTooLong,
    NoData,
    Range,
    NoNextExtent,
}

impl From<Error> for FsError {
    fn from(error: Error) -> Self {
        Self::Disk(error)
    }
}

fn page() -> Box<Block> {
    vec![0; BLOCK_SIZE].into_boxed_slice().try_into().unwrap()
}

pub fn format<D: Device>(device: D, uuid: [u8; 16], now: Timestamp) -> Result<Fs<D>, FsError> {
    let mut raw = page();
    Objects::bootstrap(&mut raw);
    Volume::initialize(&device, uuid, &raw)?;
    let mut volume = Volume::open(device, true)?;
    change(&mut volume, Budget::Data, |store, table, _, buf| {
        buf.put(
            table,
            store,
            NewInode {
                kind: Kind::Directory,
                mode: 0o755,
                uid: 0,
                gid: 0,
                rdev: 0,
                now,
            }
            .make(ROOT_INO, ROOT_INO),
        )
    })?;
    volume.checkpoint()?;
    Ok(Fs { volume })
}

pub struct NewInode {
    pub kind: Kind,
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    pub rdev: u64,
    pub now: Timestamp,
}

impl NewInode {
    fn make(&self, id: u64, parent: u64) -> Inode {
        let dir = self.kind == Kind::Directory;
        Inode {
            id,
            kind: self.kind,
            mode: self.mode,
            uid: self.uid,
            gid: self.gid,
            rdev: self.rdev,
            nlink: if dir { 2 } else { 1 },
            size: 0,
            blocks: 0,
            parent: if dir { parent } else { 0 },
            data: Tree::new(id),
            xattrs: NO_BLOCK,
            directory: NO_BLOCK,
            times: [self.now; 4],
        }
    }
}

struct Buffers {
    raw: Box<Block>,
    scratch: Box<Block>,
    updated: Box<Block>,
}

impl Buffers {
    fn new() -> Self {
        Self {
            raw: page(),
            scratch: page(),
            updated: page(),
        }
    }

    fn put(
        &mut self,
        table: &mut Objects,
        store: &mut impl Store,
        inode: Inode,
    ) -> Result<(), FsError> {
        Ok(table.put(
            store,
            inode,
            &mut self.raw,
            &mut self.scratch,
            &mut self.updated,
        )?)
    }
}

pub struct Fs<D> {
    volume: Volume<D>,
}

fn dir(inode: Inode) -> Result<Directory, FsError> {
    if inode.kind != Kind::Directory {
        return Err(FsError::NotDirectory);
    }
    Ok(Directory {
        root: inode.directory,
        owner: inode.id,
    })
}

fn inode(table: Objects, store: &impl Store, id: u64, raw: &mut Block) -> Result<Inode, FsError> {
    table.get(store, id, raw)?.ok_or(FsError::NotFound)
}

fn linked_inode(
    table: Objects,
    store: &impl Store,
    entry: Target,
    raw: &mut Block,
) -> Result<Inode, FsError> {
    let inode = table.get(store, entry.ino, raw)?.ok_or(Error::Corrupt)?;
    if inode.kind != entry.kind || inode.nlink == 0 {
        return Err(Error::Corrupt.into());
    }
    Ok(inode)
}

fn name(name: &[u8]) -> Result<(), FsError> {
    if name.len() > super::directory::NAME_MAX {
        return Err(FsError::NameTooLong);
    }
    if !valid_name(name) {
        return Err(Error::Invalid.into());
    }
    Ok(())
}

fn add_links(node: &mut Inode, count: u32) -> Result<(), FsError> {
    node.nlink = node.nlink.checked_add(count).ok_or(FsError::TooManyLinks)?;
    Ok(())
}

fn remove_links(node: &mut Inode, count: u32) -> Result<(), FsError> {
    node.nlink = node.nlink.checked_sub(count).ok_or(Error::Corrupt)?;
    Ok(())
}

fn update_dir(node: &mut Inode, index: Directory, now: Timestamp) {
    node.directory = index.root;
    node.times[1] = now;
    node.times[2] = now;
}

fn target(inode: Inode) -> Target {
    Target {
        ino: inode.id,
        kind: inode.kind,
    }
}

fn orphan_key(mut id: u64) -> [u8; 16] {
    let mut name = [b'0'; 16];
    for byte in name.iter_mut().rev() {
        *byte = b"0123456789abcdef"[(id & 15) as usize];
        id >>= 4;
    }
    name
}

fn orphan(
    store: &mut impl Store,
    index: &mut Directory,
    node: &mut Inode,
    now: Timestamp,
    raw: &mut Block,
) -> Result<(), FsError> {
    let count = if node.kind == Kind::Directory { 2 } else { 1 };
    remove_links(node, count)?;
    node.times[2] = now;
    if node.nlink == 0
        && index
            .set(store, &orphan_key(node.id), Some(target(*node)), raw)?
            .is_some()
    {
        return Err(Error::Corrupt.into());
    }
    Ok(())
}

fn change<D: Device, R>(
    volume: &mut Volume<D>,
    budget: Budget,
    op: impl FnOnce(
        &mut super::volume::Transaction<'_, D>,
        &mut Objects,
        &mut Directory,
        &mut Buffers,
    ) -> Result<R, FsError>,
) -> Result<R, FsError> {
    let anchor = volume.anchor();
    let mut store = volume.begin(budget)?;
    let mut buf = Buffers::new();
    let mut table = Objects::open(&store, anchor.objects, &mut buf.raw)?;
    let mut orphans = Directory {
        root: anchor.orphans,
        owner: ORPHAN_OWNER,
    };
    let value = op(&mut store, &mut table, &mut orphans, &mut buf)?;
    let root = table.save(&mut store, &mut buf.raw)?;
    store.commit(root, orphans.root)?;
    Ok(value)
}

impl<D: Device> Fs<D> {
    pub fn open(device: D, writable: bool) -> Result<Self, FsError> {
        let volume = Volume::open(device, writable)?;
        let fs = Self { volume };
        let root = fs.stat(ROOT_INO)?;
        if root.kind != Kind::Directory || root.parent != ROOT_INO || root.nlink < 2 {
            return Err(Error::Corrupt.into());
        }
        Ok(fs)
    }

    pub fn checkpoint(&mut self) -> Result<(), FsError> {
        Ok(self.volume.checkpoint()?)
    }
    pub fn free_blocks(&self) -> Result<u64, FsError> {
        Ok(self.volume.free_blocks()?)
    }
    pub fn blocks(&self) -> u64 {
        self.volume.anchor().blocks
    }

    pub fn stat(&self, id: u64) -> Result<Inode, FsError> {
        let store = self.volume.view();
        let mut raw = page();
        let table = Objects::open(&store, self.volume.anchor().objects, &mut raw)?;
        inode(table, &store, id, &mut raw)
    }

    pub fn lookup(&self, parent: u64, name: &[u8]) -> Result<Inode, FsError> {
        let store = self.volume.view();
        let mut raw = page();
        let table = Objects::open(&store, self.volume.anchor().objects, &mut raw)?;
        let parent = inode(table, &store, parent, &mut raw)?;
        let index = dir(parent)?;
        match name {
            b"." => Ok(parent),
            b".." => inode(table, &store, parent.parent, &mut raw),
            _ => {
                let entry = index
                    .get(&store, name, &mut raw)?
                    .ok_or(FsError::NotFound)?;
                linked_inode(table, &store, entry, &mut raw)
            }
        }
    }

    pub fn list(&self, parent: u64) -> Result<Vec<(Box<[u8]>, Target)>, FsError> {
        let store = self.volume.view();
        let mut raw = page();
        let table = Objects::open(&store, self.volume.anchor().objects, &mut raw)?;
        let parent = inode(table, &store, parent, &mut raw)?;
        let mut entries = vec![
            (Box::from(&b"."[..]), target(parent)),
            (
                Box::from(&b".."[..]),
                Target {
                    ino: parent.parent,
                    kind: Kind::Directory,
                },
            ),
        ];
        dir(parent)?.visit(&store, &mut raw, |name, entry| {
            entries.push((name.into(), entry));
            Ok(())
        })?;
        Ok(entries)
    }

    pub fn create(
        &mut self,
        parent: u64,
        key: &[u8],
        spec: NewInode,
        symlink: Option<&[u8]>,
    ) -> Result<Inode, FsError> {
        name(key)?;
        if (spec.kind == Kind::Symlink) != symlink.is_some() {
            return Err(Error::Invalid.into());
        }
        if symlink.is_some_and(|target| {
            target.is_empty() || target.len() >= BLOCK_SIZE || target.contains(&0)
        }) {
            return Err(Error::Invalid.into());
        }
        change(&mut self.volume, Budget::Data, |store, table, _, buf| {
            let mut parent = inode(*table, store, parent, &mut buf.raw)?;
            let mut index = dir(parent)?;
            if parent.nlink == 0 {
                return Err(FsError::NotFound);
            }
            if index.get(store, key, &mut buf.raw)?.is_some() {
                return Err(FsError::Exists);
            }
            let mut node = spec.make(table.next_id()?, parent.id);
            if node.kind == Kind::Directory {
                add_links(&mut parent, 1)?;
            }
            if let Some(symlink) = symlink {
                write_ranges(store, &mut node, 0, symlink, buf)?;
            }
            index.set(store, key, Some(target(node)), &mut buf.raw)?;
            update_dir(&mut parent, index, spec.now);
            buf.put(table, store, node)?;
            buf.put(table, store, parent)?;
            Ok(node)
        })
    }

    pub fn link(
        &mut self,
        parent: u64,
        key: &[u8],
        id: u64,
        now: Timestamp,
    ) -> Result<(), FsError> {
        name(key)?;
        change(&mut self.volume, Budget::Data, |store, table, _, buf| {
            let mut parent = inode(*table, store, parent, &mut buf.raw)?;
            let mut node = inode(*table, store, id, &mut buf.raw)?;
            let mut index = dir(parent)?;
            if parent.nlink == 0 || node.nlink == 0 {
                return Err(FsError::NotFound);
            }
            if node.kind == Kind::Directory {
                return Err(FsError::IsDirectory);
            }
            if index.get(store, key, &mut buf.raw)?.is_some() {
                return Err(FsError::Exists);
            }
            index.set(store, key, Some(target(node)), &mut buf.raw)?;
            add_links(&mut node, 1)?;
            node.times[2] = now;
            update_dir(&mut parent, index, now);
            buf.put(table, store, node)?;
            buf.put(table, store, parent)
        })
    }

    pub fn unlink(
        &mut self,
        parent: u64,
        key: &[u8],
        directory: bool,
        now: Timestamp,
    ) -> Result<u64, FsError> {
        name(key)?;
        change(
            &mut self.volume,
            Budget::Delete,
            |store, table, orphans, buf| {
                let mut parent = inode(*table, store, parent, &mut buf.raw)?;
                let mut index = dir(parent)?;
                let entry = index
                    .get(store, key, &mut buf.raw)?
                    .ok_or(FsError::NotFound)?;
                let mut node = linked_inode(*table, store, entry, &mut buf.raw)?;
                if directory {
                    if node.kind != Kind::Directory {
                        return Err(FsError::NotDirectory);
                    }
                    if node.directory != NO_BLOCK {
                        return Err(FsError::NotEmpty);
                    }
                    if node.parent != parent.id || node.nlink != 2 {
                        return Err(Error::Corrupt.into());
                    }
                    remove_links(&mut parent, 1)?;
                } else if node.kind == Kind::Directory {
                    return Err(FsError::IsDirectory);
                }
                index.set(store, key, None, &mut buf.raw)?;
                orphan(store, orphans, &mut node, now, &mut buf.raw)?;
                update_dir(&mut parent, index, now);
                buf.put(table, store, node)?;
                buf.put(table, store, parent)?;
                Ok(node.id)
            },
        )
    }

    pub fn rename(
        &mut self,
        from: u64,
        old: &[u8],
        to: u64,
        new: &[u8],
        no_replace: bool,
        now: Timestamp,
    ) -> Result<Option<u64>, FsError> {
        name(old)?;
        name(new)?;
        change(
            &mut self.volume,
            Budget::Data,
            |store, table, orphans, buf| {
                let mut src = inode(*table, store, from, &mut buf.raw)?;
                let mut dst = inode(*table, store, to, &mut buf.raw)?;
                let mut src_index = dir(src)?;
                let mut dst_index = dir(dst)?;
                if src.nlink == 0 || dst.nlink == 0 {
                    return Err(FsError::NotFound);
                }
                let entry = src_index
                    .get(store, old, &mut buf.raw)?
                    .ok_or(FsError::NotFound)?;
                let mut moving = linked_inode(*table, store, entry, &mut buf.raw)?;
                let moved_dir = moving.kind == Kind::Directory;
                let existing = dst_index.get(store, new, &mut buf.raw)?;
                if existing.is_some() && no_replace {
                    return Err(FsError::Exists);
                }
                if existing == Some(entry) {
                    return Ok(None);
                }
                if moved_dir {
                    if moving.parent != from {
                        return Err(Error::Corrupt.into());
                    }
                    if from != to {
                        let mut ancestor = dst;
                        let mut seen = alloc::collections::BTreeSet::new();
                        loop {
                            if ancestor.id == moving.id {
                                return Err(Error::Invalid.into());
                            }
                            if ancestor.id == ROOT_INO {
                                break;
                            }
                            if !seen.insert(ancestor.id) {
                                return Err(Error::Corrupt.into());
                            }
                            ancestor = inode(*table, store, ancestor.parent, &mut buf.raw)?;
                            dir(ancestor)?;
                        }
                        remove_links(&mut src, 1)?;
                        add_links(&mut dst, 1)?;
                        moving.parent = to;
                    }
                }
                let mut unlinked = None;
                if let Some(existing) = existing {
                    let mut node = linked_inode(*table, store, existing, &mut buf.raw)?;
                    if (node.kind == Kind::Directory) != moved_dir {
                        return Err(if moved_dir {
                            FsError::NotDirectory
                        } else {
                            FsError::IsDirectory
                        });
                    }
                    if moved_dir {
                        if node.directory != NO_BLOCK {
                            return Err(FsError::NotEmpty);
                        }
                        if node.nlink != 2 || node.parent != to {
                            return Err(Error::Corrupt.into());
                        }
                        if from == to {
                            remove_links(&mut src, 1)?;
                        } else {
                            remove_links(&mut dst, 1)?;
                        }
                    }
                    orphan(store, orphans, &mut node, now, &mut buf.raw)?;
                    unlinked = Some(node.id);
                    buf.put(table, store, node)?;
                }
                src_index.set(store, old, None, &mut buf.raw)?;
                if from == to {
                    src_index.set(store, new, Some(entry), &mut buf.raw)?;
                } else {
                    dst_index.set(store, new, Some(entry), &mut buf.raw)?;
                    update_dir(&mut dst, dst_index, now);
                    buf.put(table, store, dst)?;
                }
                moving.times[2] = now;
                update_dir(&mut src, src_index, now);
                buf.put(table, store, moving)?;
                buf.put(table, store, src)?;
                Ok(unlinked)
            },
        )
    }

    pub fn getxattr(&self, id: u64, key: &[u8]) -> Result<Vec<u8>, FsError> {
        name(key)?;
        let node = self.stat(id)?;
        let store = self.volume.view();
        let mut raw = page();
        let entry = xattr::index(id, node.xattrs)
            .get(&store, key, &mut raw)?
            .ok_or(FsError::NoData)?;
        Ok(xattr::read(&store, id, entry, &mut raw)?.0)
    }

    pub fn listxattr(&self, id: u64) -> Result<Vec<Box<[u8]>>, FsError> {
        let node = self.stat(id)?;
        let mut names = Vec::new();
        xattr::index(id, node.xattrs).visit(&self.volume.view(), &mut page(), |name, _| {
            names.push(name.into());
            Ok(())
        })?;
        Ok(names)
    }

    pub fn setxattr(
        &mut self,
        id: u64,
        key: &[u8],
        value: Option<&[u8]>,
        flags: u32,
        now: Timestamp,
    ) -> Result<(), FsError> {
        name(key)?;
        if flags > 2 || value.is_none() && flags != 0 {
            return Err(Error::Invalid.into());
        }
        if value.is_some_and(|value| value.len() > xattr::VALUE_MAX) {
            return Err(FsError::Range);
        }
        let budget = if value.is_some() {
            Budget::Data
        } else {
            Budget::Delete
        };
        change(&mut self.volume, budget, |store, table, _, buf| {
            let mut node = inode(*table, store, id, &mut buf.raw)?;
            let mut index = xattr::index(id, node.xattrs);
            let old = index.get(store, key, &mut buf.raw)?;
            if old.is_some() && flags == 1 {
                return Err(FsError::Exists);
            }
            if old.is_none() && (flags == 2 || value.is_none()) {
                return Err(FsError::NoData);
            }
            let entry = value
                .map(|value| xattr::write(store, id, value, &mut buf.raw))
                .transpose()?;
            index.set(store, key, entry, &mut buf.raw)?;
            if let Some(old) = old {
                for block in xattr::read(store, id, old, &mut buf.raw)?.1 {
                    store.retire(block)?;
                }
            }
            node.xattrs = index.root;
            node.times[2] = now;
            buf.put(table, store, node)
        })
    }

    pub fn attributes(&mut self, id: u64, update: impl FnOnce(&mut Inode)) -> Result<(), FsError> {
        change(&mut self.volume, Budget::Data, |store, table, _, buf| {
            let mut node = inode(*table, store, id, &mut buf.raw)?;
            update(&mut node);
            buf.put(table, store, node)
        })
    }

    pub fn seek_extent(&self, id: u64, offset: u64, data: bool) -> Result<u64, FsError> {
        let node = self.stat(id)?;
        if node.kind != Kind::Regular {
            return Err(Error::Invalid.into());
        }
        if offset >= node.size {
            return Err(FsError::NoNextExtent);
        }
        let store = self.volume.view();
        let (first, slot) = split_page(offset / BLOCK_SIZE as u64);
        let mut result = None;
        let mut next = first;
        node.data
            .visit_from(&store, first, &mut page(), |index, window| {
                if !data && index != next {
                    result = Some(if next == first {
                        offset
                    } else {
                        next * WINDOW_BYTES
                    });
                    return Ok(false);
                }
                let start = if index == first { slot } else { 0 };
                for i in start..WINDOW_PAGES {
                    if window.get(i).is_some() == data {
                        let pos = (index * WINDOW_BYTES + i as u64 * BLOCK_SIZE as u64).max(offset);
                        result = Some(pos.min(node.size));
                        return Ok(false);
                    }
                }
                next = index + 1;
                Ok(true)
            })?;
        if data {
            result
                .filter(|&at| at < node.size)
                .ok_or(FsError::NoNextExtent)
        } else {
            Ok(result
                .unwrap_or_else(|| {
                    if next == first {
                        offset
                    } else {
                        next.saturating_mul(WINDOW_BYTES)
                    }
                })
                .min(node.size))
        }
    }

    pub fn read(&self, id: u64, offset: u64, out: &mut [u8]) -> Result<usize, FsError> {
        let node = self.stat(id)?;
        if !matches!(node.kind, Kind::Regular | Kind::Symlink) {
            return Err(if node.kind == Kind::Directory {
                FsError::IsDirectory
            } else {
                Error::Invalid.into()
            });
        }
        let bytes = out
            .len()
            .min(usize::try_from(node.size.saturating_sub(offset)).unwrap_or(usize::MAX));
        let store = self.volume.view();
        let (mut raw, mut scratch) = (page(), page());
        let mut count = 0;
        while count < bytes {
            let at = offset + count as u64;
            let within = (at % WINDOW_BYTES) as usize;
            let length = (WINDOW_BYTES as usize - within).min(bytes - count);
            let dest = &mut out[count..count + length];
            if let Some(window) = node.data.get(&store, at / WINDOW_BYTES, &mut scratch)? {
                window_io::read_window(&store, &window, within, dest, &mut raw)?;
            } else {
                dest.fill(0);
            }
            count += length;
        }
        Ok(bytes)
    }

    pub fn write(
        &mut self,
        id: u64,
        offset: u64,
        bytes: &[u8],
        now: Timestamp,
    ) -> Result<usize, FsError> {
        let end = offset
            .checked_add(bytes.len() as u64)
            .ok_or(Error::Invalid)?;
        if !bytes.is_empty() {
            let size = self.stat(id)?.size;
            if end > size {
                self.finish_trim(id, size)?;
            }
        }
        let mut done = 0;
        while done < bytes.len() {
            let at = offset + done as u64;
            let count = (WINDOW_BYTES - at % WINDOW_BYTES) as usize;
            let count = count.min(bytes.len() - done);
            let result = change(&mut self.volume, Budget::Data, |store, table, _, buf| {
                let mut node = inode(*table, store, id, &mut buf.raw)?;
                if node.kind != Kind::Regular {
                    return Err(Error::Invalid.into());
                }
                write_ranges(store, &mut node, at, &bytes[done..done + count], buf)?;
                node.times[1] = now;
                node.times[2] = now;
                buf.put(table, store, node)
            });
            match result {
                Ok(()) => done += count,
                Err(error) if done == 0 => return Err(error),
                Err(_) => break,
            }
        }
        Ok(done)
    }

    /// Persist the new EOF before retiring pages. If interrupted, reads
    /// still respect EOF, and a later write or grow finishes the trim first.
    pub fn truncate(&mut self, id: u64, size: u64, now: Timestamp) -> Result<(), FsError> {
        let old = self.stat(id)?;
        if old.kind != Kind::Regular {
            return Err(Error::Invalid.into());
        }
        if size > old.size {
            self.finish_trim(id, old.size)?;
        }
        change(
            &mut self.volume,
            if size <= old.size {
                Budget::Delete
            } else {
                Budget::Data
            },
            |store, table, _, buf| {
                let mut node = inode(*table, store, id, &mut buf.raw)?;
                if size < old.size && size % BLOCK_SIZE as u64 != 0 {
                    let page_no = size / BLOCK_SIZE as u64;
                    let (index, slot) = split_page(page_no);
                    if node
                        .data
                        .get(store, index, &mut buf.scratch)?
                        .and_then(|window| window.get(slot))
                        .is_some()
                    {
                        let mut raw = page();
                        window_io::read_page(
                            node.data,
                            store,
                            page_no,
                            &mut buf.scratch,
                            &mut raw,
                        )?;
                        raw[(size % BLOCK_SIZE as u64) as usize..].fill(0);
                        window_io::write_window(
                            &mut node.data,
                            store,
                            index,
                            [(slot, Some(raw.as_ref()))],
                            &mut buf.scratch,
                            &mut buf.updated,
                        )?;
                    }
                }
                node.size = size;
                node.times[1] = now;
                node.times[2] = now;
                buf.put(table, store, node)
            },
        )?;
        if size <= old.size {
            self.finish_trim(id, size)?;
        }
        Ok(())
    }

    fn finish_trim(&mut self, id: u64, size: u64) -> Result<(), FsError> {
        let (first, slot) = split_page(size.div_ceil(BLOCK_SIZE as u64));
        let mut scratch = page();
        loop {
            let node = self.stat(id)?;
            let store = self.volume.view();
            let mut found = None;
            node.data
                .visit_from(&store, first, &mut scratch, |index, window| {
                    let start = if index == first { slot } else { 0 };
                    if (start..WINDOW_PAGES).any(|n| window.get(n).is_some()) {
                        found = Some((index, start));
                        return Ok(false);
                    }
                    Ok(true)
                })?;
            drop(store);
            let Some((index, start)) = found else {
                return Ok(());
            };
            change(&mut self.volume, Budget::Delete, |store, table, _, buf| {
                let mut node = inode(*table, store, id, &mut buf.raw)?;
                clear_window(store, &mut node, index, start, buf)?;
                buf.put(table, store, node)
            })?;
        }
    }

    /// Reclaim one bounded chunk of a closed orphan. The caller is responsible
    /// for dropping the last open/mmap handle before calling this function.
    pub fn reap(&mut self, id: u64) -> Result<bool, FsError> {
        change(
            &mut self.volume,
            Budget::Delete,
            |store, table, orphans, buf| {
                let mut node = inode(*table, store, id, &mut buf.raw)?;
                if node.nlink != 0
                    || orphans.get(store, &orphan_key(id), &mut buf.raw)? != Some(target(node))
                {
                    return Err(Error::Invalid.into());
                }
                if node.xattrs != NO_BLOCK {
                    let mut index = xattr::index(id, node.xattrs);
                    let key = index.first(store, &mut buf.raw)?.ok_or(Error::Corrupt)?;
                    let entry = index
                        .set(store, &key, None, &mut buf.raw)?
                        .ok_or(Error::Corrupt)?;
                    for block in xattr::read(store, id, entry, &mut buf.raw)?.1 {
                        store.retire(block)?;
                    }
                    node.xattrs = index.root;
                    buf.put(table, store, node)?;
                    return Ok(false);
                }
                if let Some(window) = first_window(node.data, store, 0, &mut buf.scratch)? {
                    clear_window(store, &mut node, window, 0, buf)?;
                    buf.put(table, store, node)?;
                    return Ok(false);
                }
                orphans.set(store, &orphan_key(id), None, &mut buf.raw)?;
                table.remove(store, id, &mut buf.scratch, &mut buf.updated)?;
                Ok(true)
            },
        )
    }

    /// Read-only structural and data verification. Detect dangling directory
    /// entries, invalid ownership, topology cycles and link count mismatches.
    pub fn check(&self) -> Result<(u64, u64), FsError> {
        use alloc::collections::{BTreeMap, BTreeSet};
        let store = self.volume.view();
        let mut raw = page();
        let mut scratch = page();
        let table = Objects::open(&store, self.volume.anchor().objects, &mut raw)?;
        let blocks = core::cell::RefCell::new(BTreeSet::new());
        let mark = |block| {
            if blocks.borrow_mut().insert(block) {
                Ok(())
            } else {
                Err(Error::Corrupt)
            }
        };
        let nodes = table.scan(&store, &mut scratch, &mut raw, mark)?;
        let mut records = BTreeMap::new();
        let mut references = BTreeMap::<u64, u32>::new();
        let mut subdirs = BTreeMap::<u64, u32>::new();
        let mut orphan = BTreeMap::new();
        Directory {
            root: self.volume.anchor().orphans,
            owner: ORPHAN_OWNER,
        }
        .walk_nodes(&store, &mut scratch, mark, |name, entry| {
            if name != orphan_key(entry.ino) || orphan.insert(entry.ino, entry.kind).is_some() {
                return Err(Error::Corrupt);
            }
            Ok(())
        })?;
        let mut pages = 0u64;
        for node in nodes {
            let id = node.id;
            if orphan.get(&id).copied() != (node.nlink == 0).then_some(node.kind) {
                return Err(Error::Corrupt.into());
            }
            let mut count = 0;
            node.data.walk(&store, 0, &mut scratch, mark, |_, window| {
                for slot in 0..WINDOW_PAGES {
                    if let Some(reference) = window.get(slot) {
                        mark(reference.block)?;
                        store.read(reference.block, &mut raw)?;
                        if super::format::checksum(&raw[..]) != reference.checksum {
                            return Err(Error::Corrupt);
                        }
                        count += 1;
                    }
                }
                Ok(true)
            })?;
            if count != node.blocks {
                return Err(Error::Corrupt.into());
            }
            pages += count;
            xattr::index(id, node.xattrs).walk_nodes(&store, &mut scratch, mark, |_, entry| {
                for block in xattr::read(&store, id, entry, &mut raw)?.1 {
                    mark(block)?;
                }
                Ok(())
            })?;
            records.insert(id, node);
        }
        if orphan.keys().any(|id| !records.contains_key(id)) {
            return Err(Error::Corrupt.into());
        }
        let mut seen = BTreeSet::new();
        let mut pending = vec![ROOT_INO];
        while let Some(id) = pending.pop() {
            if !seen.insert(id) {
                return Err(Error::Corrupt.into());
            }
            let parent = records.get(&id).ok_or(Error::Corrupt)?;
            dir(*parent)?.walk_nodes(&store, &mut scratch, mark, |_, entry| {
                let child = records.get(&entry.ino).ok_or(Error::Corrupt)?;
                if child.kind != entry.kind || child.nlink == 0 {
                    return Err(Error::Corrupt);
                }
                let links = references.entry(child.id).or_default();
                *links = links.checked_add(1).ok_or(Error::Corrupt)?;
                if child.kind == Kind::Directory {
                    if child.parent != id {
                        return Err(Error::Corrupt);
                    }
                    let children = subdirs.entry(id).or_default();
                    *children = children.checked_add(1).ok_or(Error::Corrupt)?;
                    pending.push(child.id);
                }
                Ok(())
            })?;
        }
        for node in records.values() {
            let links = references.get(&node.id).copied().unwrap_or(0);
            if node.kind == Kind::Directory {
                if node.nlink == 0 {
                    if node.directory != NO_BLOCK || links != 0 {
                        return Err(Error::Corrupt.into());
                    }
                } else if !seen.contains(&node.id)
                    || links != u32::from(node.id != ROOT_INO)
                    || subdirs.get(&node.id).copied().unwrap_or(0).checked_add(2)
                        != Some(node.nlink)
                {
                    return Err(Error::Corrupt.into());
                }
            } else if links != node.nlink {
                return Err(Error::Corrupt.into());
            }
        }
        self.volume.check_blocks(blocks.into_inner())?;
        Ok((records.len() as u64, pages))
    }

    pub fn orphan_ids(&self) -> Result<Vec<u64>, FsError> {
        let store = self.volume.view();
        let mut raw = page();
        let mut ids = Vec::new();
        Directory {
            root: self.volume.anchor().orphans,
            owner: ORPHAN_OWNER,
        }
        .visit(&store, &mut raw, |name, entry| {
            if name != orphan_key(entry.ino) {
                return Err(Error::Corrupt);
            }
            ids.push(entry.ino);
            Ok(())
        })?;
        Ok(ids)
    }
}

fn write_ranges(
    store: &mut impl Store,
    node: &mut Inode,
    at: u64,
    bytes: &[u8],
    buf: &mut Buffers,
) -> Result<(), FsError> {
    let (index, _) = split_page(at / BLOCK_SIZE as u64);
    let mut pages = Vec::new();
    let old = node.data.get(store, index, &mut buf.scratch)?;
    let mut done = 0;
    while done < bytes.len() {
        let offset = at + done as u64;
        let page_no = offset / BLOCK_SIZE as u64;
        let (_, slot) = split_page(page_no);
        let start = (offset % BLOCK_SIZE as u64) as usize;
        let count = (BLOCK_SIZE - start).min(bytes.len() - done);
        let mut raw = page();
        if old.as_ref().and_then(|w| w.get(slot)).is_none() {
            node.blocks += 1;
        } else if start != 0 || count != BLOCK_SIZE {
            window_io::read_page(node.data, store, page_no, &mut buf.scratch, &mut raw)?;
        }
        raw[start..start + count].copy_from_slice(&bytes[done..done + count]);
        pages.push((slot, raw));
        done += count;
    }
    window_io::write_window(
        &mut node.data,
        store,
        index,
        pages
            .iter()
            .map(|(slot, data)| (*slot, Some(data.as_ref()))),
        &mut buf.scratch,
        &mut buf.updated,
    )?;
    node.size = node.size.max(at + bytes.len() as u64);
    Ok(())
}

fn first_window(
    tree: Tree,
    store: &impl Store,
    first: u64,
    scratch: &mut Block,
) -> Result<Option<u64>, Error> {
    let mut found = None;
    tree.visit_from(store, first, scratch, |index, _| {
        found = Some(index);
        Ok(false)
    })?;
    Ok(found)
}

fn clear_window(
    store: &mut impl Store,
    node: &mut Inode,
    index: u64,
    start: usize,
    buf: &mut Buffers,
) -> Result<(), Error> {
    let window = node
        .data
        .get(store, index, &mut buf.scratch)?
        .ok_or(Error::Corrupt)?;
    let changes = (start..WINDOW_PAGES).filter(|&slot| window.get(slot).is_some());
    let removed = changes.clone().count();
    window_io::write_window(
        &mut node.data,
        store,
        index,
        changes.map(|slot| (slot, None)),
        &mut buf.scratch,
        &mut buf.updated,
    )?;
    node.blocks = node
        .blocks
        .checked_sub(removed as u64)
        .ok_or(Error::Corrupt)?;
    Ok(())
}
