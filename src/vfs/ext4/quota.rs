//! Quota files are metadata. They share the allocator, transaction and lock of
//! the operation being charged; they never go through delayed allocation.
use super::*;
use crate::vfs::quota::{
    Op, Reply,
    tree::{Corrupt, Format, Storage, Tree, Usage},
};
use alloc::boxed::Box;
use core::ops::{Deref, DerefMut};

#[derive(Clone)]
pub(super) struct Attachment {
    ino: u32,
    tree: Tree,
    system: bool,
    enforced: bool,
}

struct File<'a>(&'a mut State, u32);
impl Storage for File<'_> {
    type Error = VfsError;
    fn size(&mut self) -> Result<u64, VfsError> {
        self.0.file_size(self.1)
    }
    fn read(&mut self, offset: u64, buffer: &mut [u8]) -> Result<(), VfsError> {
        buffer.fill(0);
        self.0.read_file(self.1, offset, buffer)?;
        Ok(())
    }
    fn write(&mut self, offset: u64, data: &[u8]) -> Result<(), VfsError> {
        let state = &mut *self.0;
        let ino = self.1;
        let bs = state.geometry.block_size;
        let logical = u32::try_from(offset / bs as u64).map_err(|_| VfsError::Range)?;
        let start = (offset % bs as u64) as usize;
        if start + data.len() > bs || logical == u32::MAX {
            return Err(Corrupt("quota write outside block").into());
        }
        let block = if let Some(block) = state.map_block(ino, logical)?.0 {
            state.modify(block)?
        } else {
            state.allocate_range(ino, logical, logical + 1)?;
            let block = state.map_block(ino, logical)?.0.ok_or(VfsError::IoError)?;
            state.modify_fresh(block)?
        };
        block[start..start + data.len()].copy_from_slice(data);
        let end = offset + data.len() as u64;
        let memory = state.inode_mut(ino)?;
        if end > State::inode_size(&memory.raw) {
            State::set_inode_size(&mut memory.raw, end);
            memory.size = None;
        }
        State::set_times(&mut memory.raw, false, true, true, now_seconds());
        state.inode_changed(ino)
    }
}

// A journal transaction batches multiple operations. Roll back just this
// operation, including a partially split quota tree or an earlier quota type.
pub(super) struct Undo {
    inodes: BTreeMap<u32, Option<MemInode>>,
    blocks: BTreeMap<u64, Option<CacheEntry>>,
    quotas: [Option<Attachment>; 3],
    tx: BTreeSet<u64>,
    checkpoint: BTreeSet<u64>,
    ordered: BTreeSet<u64>,
    revokes: BTreeSet<u64>,
    pending: BTreeSet<u64>,
    block_maps: BTreeSet<u32>,
    inode_maps: BTreeSet<u32>,
    groups: BTreeSet<u32>,
    dirty: BTreeSet<u32>,
    orphans: BTreeSet<u32>,
    super_dirty: bool,
    reserved: u64,
    free_blocks: u64,
    free_inodes: u32,
    last_group: u32,
    started: u64,
}

pub(super) struct Change<'a>(MutexGuard<'a, State>);
impl<'a> Change<'a> {
    pub(super) fn new(mut state: MutexGuard<'a, State>) -> Self {
        state.savepoint();
        Self(state)
    }
}
impl Deref for Change<'_> {
    type Target = State;
    fn deref(&self) -> &State {
        &self.0
    }
}
impl DerefMut for Change<'_> {
    fn deref_mut(&mut self) -> &mut State {
        &mut self.0
    }
}
impl Drop for Change<'_> {
    fn drop(&mut self) {
        self.rollback();
    }
}

impl State {
    pub(super) fn savepoint(&mut self) {
        if self.quotas.iter().all(Option::is_none) {
            return;
        }
        debug_assert!(self.undo.is_none());
        self.undo = Some(Box::new(Undo {
            inodes: BTreeMap::new(),
            blocks: BTreeMap::new(),
            quotas: self.quotas.clone(),
            tx: self.tx_blocks.clone(),
            checkpoint: self.checkpoint_blocks.clone(),
            ordered: self.ordered.clone(),
            revokes: self.revokes.clone(),
            pending: self.pending_free.clone(),
            block_maps: self.dirty_block_bitmaps.clone(),
            inode_maps: self.dirty_inode_bitmaps.clone(),
            groups: self.dirty_groups.clone(),
            dirty: self.dirty_inodes.clone(),
            orphans: self.orphans.clone(),
            super_dirty: self.super_dirty,
            reserved: self.reserved,
            free_blocks: self.free_blocks,
            free_inodes: self.free_inodes,
            last_group: self.last_group,
            started: self.tx_started_micros,
        }));
    }
    pub(super) fn remember_inode(&mut self, ino: u32) {
        if let Some(undo) = &mut self.undo {
            undo.inodes
                .entry(ino)
                .or_insert_with(|| self.inodes.get(&ino).cloned());
        }
    }
    pub(super) fn remember_new(&mut self, ino: u32) {
        if let Some(undo) = &mut self.undo {
            undo.inodes.insert(ino, None);
        }
    }
    pub(super) fn remember_block(&mut self, block: u64) {
        if let Some(undo) = &mut self.undo {
            undo.blocks
                .entry(block)
                .or_insert_with(|| self.cache.get(block).cloned());
        }
    }
    pub(super) fn rollback(&mut self) {
        let Some(u) = self.undo.take() else { return };
        for (ino, old) in u.inodes {
            if let Some(memory) = old {
                self.inodes.insert(ino, memory);
            } else {
                self.inodes.remove(&ino);
            }
        }
        for (block, old) in u.blocks {
            self.cache.remove(block);
            if let Some(entry) = old {
                self.cache.insert_clean(block, entry.data);
                let restored = self.cache.entry(block);
                restored.running = entry.running;
                restored.checkpoint = entry.checkpoint;
                restored.data_dirty = entry.data_dirty;
            }
        }
        self.quotas = u.quotas;
        self.tx_blocks = u.tx;
        self.checkpoint_blocks = u.checkpoint;
        self.ordered = u.ordered;
        self.revokes = u.revokes;
        self.pending_free = u.pending;
        self.dirty_block_bitmaps = u.block_maps;
        self.dirty_inode_bitmaps = u.inode_maps;
        self.dirty_groups = u.groups;
        self.dirty_inodes = u.dirty;
        self.orphans = u.orphans;
        self.super_dirty = u.super_dirty;
        self.reserved = u.reserved;
        self.free_blocks = u.free_blocks;
        self.free_inodes = u.free_inodes;
        self.last_group = u.last_group;
        self.tx_started_micros = u.started;
    }
}

const PROJINHERIT: u32 = 0x20000000;
fn ids(raw: &[u8]) -> [u32; 3] {
    [
        u32::from(le16(raw, 2)) | (u32::from(le16(raw, 0x78)) << 16),
        u32::from(le16(raw, 0x18)) | (u32::from(le16(raw, 0x7a)) << 16),
        if raw.len() >= 160 && le16(raw, 0x80) >= 32 {
            le32(raw, 0x9c)
        } else {
            0
        },
    ]
}

#[derive(Default)]
struct Delta {
    bytes: i128,
    reserved: i128,
    inodes: i128,
}
fn adjust(old: u64, delta: i128) -> Result<u64, VfsError> {
    u64::try_from((i128::from(old) + delta).max(0)).map_err(|_| VfsError::Range)
}

fn check(
    total: u64,
    soft: u64,
    hard: u64,
    time: &mut i64,
    grace: u32,
    growing: bool,
    enforced: bool,
) -> Result<(), VfsError> {
    let now = now_seconds() as i64;
    let over = soft != 0 && total > soft;
    if growing
        && enforced
        && ((hard != 0 && total > hard) || (over && *time != 0 && now >= *time))
        && !crate::sched::cap::current_capable(crate::sched::cap::CAP_SYS_RESOURCE)
    {
        return Err(VfsError::QuotaExceeded);
    }
    if !over {
        *time = 0;
    } else if growing && *time == 0 && enforced {
        *time = now.saturating_add(grace.into());
    }
    Ok(())
}

impl Attachment {
    fn load(&self, state: &mut State, id: u32) -> Result<(Option<u64>, Usage), VfsError> {
        let mut file = File(state, self.ino);
        let at = self.tree.find(&mut file, id)?;
        let usage = match at {
            Some(pos) => self.tree.read(&mut file, pos)?,
            None => Usage::default(),
        };
        Ok((at, usage))
    }
    fn store(
        mut self,
        state: &mut State,
        kind: usize,
        id: u32,
        at: Option<u64>,
        usage: Usage,
    ) -> Result<(), VfsError> {
        let mut file = File(state, self.ino);
        if usage.inodes > self.tree.format.maximum().1 {
            return Err(VfsError::Range);
        }
        if usage.unlimited() && usage.inodes == 0 && usage.space == 0 {
            if let Some(pos) = at {
                self.tree.remove(&mut file, id, pos)?;
            }
        } else if let Some(pos) = at {
            self.tree.write(&mut file, pos, id, &usage)?;
        } else {
            self.tree.insert(&mut file, id, &usage)?;
        }
        if self.tree.changed {
            self.tree.write_info(&mut file)?;
        }
        state.quotas[kind] = Some(self);
        Ok(())
    }
}

impl State {
    pub(super) fn protect(&self, ino: u32) -> Result<(), VfsError> {
        if self.quotas.iter().flatten().any(|q| q.ino == ino) {
            Err(VfsError::NotPermitted)
        } else {
            Ok(())
        }
    }
    pub(super) fn inherit_project(
        &mut self,
        parent: u32,
        raw: &mut [u8],
        directory: bool,
    ) -> Result<(), VfsError> {
        if self.geometry.ro_compat & RO_PROJECT != 0 {
            let dir = self.inode_raw(parent)?;
            if le32(dir, 0x20) & PROJINHERIT != 0 {
                if raw.len() < 160 {
                    return Err(VfsError::NotSupported);
                }
                put32(raw, 0x9c, ids(dir)[2]);
                if directory {
                    let flags = le32(raw, 0x20);
                    put32(raw, 0x20, flags | PROJINHERIT);
                }
            }
        }
        Ok(())
    }
    pub(super) fn check_link(&mut self, parent: u32, ino: u32) -> Result<(), VfsError> {
        self.protect(ino)?;
        if self.geometry.ro_compat & RO_PROJECT != 0 {
            let dir = self.inode_raw(parent)?;
            if le32(dir, 0x20) & PROJINHERIT != 0 && ids(dir)[2] != ids(self.inode_raw(ino)?)[2] {
                return Err(VfsError::CrossDevice);
            }
        }
        Ok(())
    }
    fn reserved_for(&self, kind: usize, id: u32) -> u64 {
        if self.reserved == 0 {
            return 0;
        }
        self.inodes
            .iter()
            .filter(|(_, m)| !m.delayed.is_empty() && ids(&m.raw)[kind] == id)
            .map(|(_, m)| m.delayed_blocks())
            .sum::<u64>()
            * self.geometry.block_size as u64
    }
    // Compare the inode images, rather than individual allocation calls: this
    // also covers metadata, chown, and releasing an orphan on last close.
    pub(super) fn charge(&mut self) -> Result<(), VfsError> {
        let Some(u) = &self.undo else { return Ok(()) };
        let mut changes = BTreeMap::<(usize, u32), Delta>::new();
        for (&ino, old) in &u.inodes {
            if self.protect(ino).is_err() {
                continue;
            }
            for (sign, memory) in [(-1i128, old.as_ref()), (1, self.inodes.get(&ino))] {
                let Some(m) = memory else { continue };
                for (kind, id) in ids(&m.raw).into_iter().enumerate() {
                    if self.quotas[kind].is_none() {
                        continue;
                    }
                    let d = changes.entry((kind, id)).or_default();
                    d.inodes += sign;
                    d.bytes += sign
                        * i128::from(Self::inode_sectors(&m.raw, self.geometry.block_size))
                        * 512;
                    d.reserved +=
                        sign * i128::from(m.delayed_blocks()) * self.geometry.block_size as i128;
                }
            }
        }
        for ((kind, id), d) in changes {
            if d.inodes == 0 && d.bytes == 0 && d.reserved == 0 {
                continue;
            }
            let q = self.quotas[kind].clone().ok_or(VfsError::NoSuchProcess)?;
            let (at, old) = q.load(self, id)?;
            let mut v = old;
            v.space = adjust(v.space, d.bytes)?;
            v.inodes = adjust(v.inodes, d.inodes)?;
            let total = v.space.saturating_add(self.reserved_for(kind, id));
            check(
                total,
                v.space_soft,
                v.space_hard,
                &mut v.space_time,
                q.tree.space_grace,
                d.bytes + d.reserved > 0,
                q.enforced,
            )?;
            check(
                v.inodes,
                v.inode_soft,
                v.inode_hard,
                &mut v.inode_time,
                q.tree.inode_grace,
                d.inodes > 0,
                q.enforced,
            )?;
            if old != v {
                q.store(self, kind, id, at, v)?;
            }
        }
        Ok(())
    }
    fn attach(
        &mut self,
        kind: usize,
        ino: u32,
        format: Format,
        system: bool,
    ) -> Result<(), VfsError> {
        if ino == 0 || ino > self.geometry.inodes_count {
            return Err(VfsError::InvalidArgument);
        }
        self.protect(ino)?;
        let raw = self.inode_raw(ino)?;
        if le16(raw, 0) & S_IFMT != S_IFREG || le16(raw, 0x1a) == 0 {
            return Err(VfsError::InvalidArgument);
        }
        if le32(raw, 0x20) & FL_EXTENTS == 0 {
            return Err(VfsError::NotSupported);
        }
        if !system {
            self.load_extents(ino)?;
            for extent in self.extents(ino)?.to_vec() {
                for b in extent.physical..extent.physical + u64::from(extent.length) {
                    self.cache.remove(b);
                }
            }
        }
        let tree =
            Tree::open(&mut File(self, ino), kind, format)?.ok_or(VfsError::InvalidArgument)?;
        self.quotas[kind] = Some(Attachment {
            ino,
            tree,
            system,
            enforced: !system,
        });
        Ok(())
    }
    pub(super) fn open_quotas(&mut self) -> Result<(), VfsError> {
        if self.geometry.ro_compat & RO_QUOTA != 0 {
            let (block, start) = self.super_location();
            for (kind, field) in [0x240, 0x244, 0x26c].into_iter().enumerate() {
                let ino = le32(self.read_block(block)?, start + field);
                if ino != 0 {
                    self.attach(kind, ino, Format::V1, true)?;
                }
            }
        }
        Ok(())
    }
}

impl Attachment {
    fn set(
        self,
        state: &mut State,
        kind: usize,
        id: u32,
        new: Usage,
        valid: u32,
    ) -> Result<(), VfsError> {
        if valid & !63 != 0 {
            return Err(VfsError::InvalidArgument);
        }
        let (at, mut v) = self.load(state, id)?;
        let (space, inodes) = self.tree.format.maximum();
        let reserved = state.reserved_for(kind, id);
        if valid & 1 != 0 {
            if new.space_soft > space || new.space_hard > space {
                return Err(VfsError::Range);
            }
            v.space_soft = new.space_soft;
            v.space_hard = new.space_hard;
        }
        if valid & 2 != 0 {
            v.space = new.space.saturating_sub(reserved);
        }
        if valid & 4 != 0 {
            if new.inode_soft > inodes || new.inode_hard > inodes {
                return Err(VfsError::Range);
            }
            v.inode_soft = new.inode_soft;
            v.inode_hard = new.inode_hard;
        }
        if valid & 8 != 0 {
            v.inodes = new.inodes;
        }
        let now = now_seconds() as i64;
        if valid & (1 | 2 | 16) != 0 {
            v.space_time = if v.space_soft == 0 || v.space.saturating_add(reserved) <= v.space_soft
            {
                0
            } else if valid & 16 != 0 {
                new.space_time
            } else {
                now.saturating_add(self.tree.space_grace.into())
            };
        }
        if valid & (4 | 8 | 32) != 0 {
            v.inode_time = if v.inode_soft == 0 || v.inodes <= v.inode_soft {
                0
            } else if valid & 32 != 0 {
                new.inode_time
            } else {
                now.saturating_add(self.tree.inode_grace.into())
            };
        }
        self.store(state, kind, id, at, v)
    }
}

impl Ext4Fs {
    pub(super) fn quota_op(&self, kind: usize, op: Op) -> Result<Reply, VfsError> {
        if kind >= 3 {
            return Err(VfsError::InvalidArgument);
        }
        if matches!(op, Op::Sync) {
            self.sync()?;
            return Ok(Reply::Done);
        }
        let mut state = self.begin()?;
        if !matches!(op, Op::Info | Op::Get(_) | Op::Next(_)) && (state.read_only || state.aborted)
        {
            return Err(VfsError::ReadOnlyFs);
        }
        if let Op::On { format, inode } = op {
            if let Some(q) = &mut state.quotas[kind] {
                if q.enforced {
                    return Err(VfsError::AlreadyExists);
                }
                q.enforced = true;
                return Ok(Reply::Done);
            }
            if state.geometry.ro_compat & RO_QUOTA != 0 {
                return Err(VfsError::NoSuchProcess);
            }
            let ino = u32::try_from(inode.ok_or(VfsError::Fault)?)
                .map_err(|_| VfsError::InvalidArgument)?;
            let format = match format {
                2 => Format::V0,
                4 => Format::V1,
                _ => return Err(VfsError::NoSuchProcess),
            };
            state.protect(ino)?;
            if le16(state.inode_raw(ino)?, 0) & S_IFMT != S_IFREG {
                return Err(VfsError::InvalidArgument);
            }
            drop(state);
            // Serialize the transition from ordinary page-cache data to
            // journalled metadata with writes and truncation of this inode.
            let file = self.strong()?.handle(ino, InodeKind::Regular);
            let _io = file.io.lock();
            let mapping = file.mapping();
            mapping.sync()?;
            mapping.truncate(0);
            file.size.store(SIZE_UNKNOWN, Ordering::Release);
            let mut state = self.state.lock();
            if state.quotas[kind].is_some() {
                return Err(VfsError::AlreadyExists);
            }
            state.sync_all()?;
            state.attach(kind, ino, format, false)?;
            return Ok(Reply::Done);
        }
        let mut q = state.quotas[kind].clone().ok_or(VfsError::NoSuchProcess)?;
        match op {
            Op::Off => {
                if !q.enforced {
                    return Err(VfsError::AlreadyExists);
                }
                if q.system {
                    q.enforced = false;
                    state.quotas[kind] = Some(q);
                } else {
                    drop(state);
                    let file = self.strong()?.handle(q.ino, InodeKind::Regular);
                    let _io = file.io.lock();
                    if !self.state.lock().quotas[kind]
                        .as_ref()
                        .is_some_and(|active| active.ino == q.ino)
                    {
                        return Err(VfsError::NoSuchProcess);
                    }
                    page_cache::sync_device(self.dev_id)?;
                    file.mapping().truncate(0);
                    let mut state = self.state.lock();
                    state.sync_all()?;
                    file.size.store(SIZE_UNKNOWN, Ordering::Release);
                    state.quotas[kind] = None;
                }
            }
            Op::Info => {
                let blocks =
                    State::inode_sectors(state.inode_raw(q.ino)?, self.geometry.block_size);
                return Ok(Reply::Info {
                    format: match q.tree.format {
                        Format::V0 => 2,
                        Format::V1 => 4,
                    },
                    space_grace: q.tree.space_grace,
                    inode_grace: q.tree.inode_grace,
                    system: q.system,
                    enforced: q.enforced,
                    ino: q.ino.into(),
                    blocks,
                });
            }
            Op::SetInfo {
                space_grace,
                inode_grace,
            } => {
                let mut state = Change::new(state);
                if let Some(value) = space_grace {
                    q.tree.space_grace = value;
                }
                if let Some(value) = inode_grace {
                    q.tree.inode_grace = value;
                }
                q.tree.write_info(&mut File(&mut state, q.ino))?;
                state.quotas[kind] = Some(q);
                state.operation_end()?;
            }
            Op::Get(id) | Op::Next(id) => {
                let id = if matches!(op, Op::Next(_)) {
                    q.tree
                        .next(&mut File(&mut state, q.ino), id)?
                        .ok_or(VfsError::NotFound)?
                } else {
                    id
                };
                let (_, mut v) = q.load(&mut state, id)?;
                v.space = v.space.saturating_add(state.reserved_for(kind, id));
                return Ok(Reply::Record(id, v));
            }
            Op::Set { id, usage, valid } => {
                let mut state = Change::new(state);
                q.set(&mut state, kind, id, usage, valid)?;
                state.operation_end()?;
            }
            Op::On { .. } | Op::Sync => unreachable!(),
        }
        Ok(Reply::Done)
    }
}
