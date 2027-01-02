//! CoW inode table and per-inode disk records. The table uses 4 KiB inode
//! records as pages in the sparse window index; inode zero is not assigned.

use super::format::{
    Block, CRC_AT, Error, NO_BLOCK, checksum, put32, put64, split_page, u32_at, u64_at,
    valid_pointer,
};
use super::tree::{Store, Tree};
use super::window_io;

const TABLE_MAGIC: &[u8; 8] = b"SPFS5OBJ";
const INODE_MAGIC: &[u8; 8] = b"SPFS5INO";
const TABLE_OWNER: u64 = u64::MAX;
pub const ROOT_INO: u64 = 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Kind {
    Regular = 1,
    Directory = 2,
    Symlink = 3,
    Character = 4,
    Block = 5,
    Fifo = 6,
    Socket = 7,
}

impl Kind {
    pub(super) fn parse(raw: u8) -> Result<Self, Error> {
        Ok(match raw {
            1 => Self::Regular,
            2 => Self::Directory,
            3 => Self::Symlink,
            4 => Self::Character,
            5 => Self::Block,
            6 => Self::Fifo,
            7 => Self::Socket,
            _ => return Err(Error::Corrupt),
        })
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Timestamp {
    pub seconds: i64,
    pub nanos: u32,
}

#[derive(Clone, Copy)]
pub struct Inode {
    pub id: u64,
    pub kind: Kind,
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u32,
    pub size: u64,
    pub rdev: u64,
    pub blocks: u64,
    pub parent: u64,
    pub data: Tree,
    pub xattrs: u64,
    pub directory: u64,
    pub times: [Timestamp; 4],
}

impl Inode {
    fn valid(&self, blocks: u64) -> bool {
        self.id != 0
            && self.id < TABLE_OWNER
            && self.id <= u64::MAX / super::format::BLOCK_SIZE as u64
            && self.mode & !0o7777 == 0
            && self.data.owner == self.id
            && self.data.valid(blocks)
            && self.blocks <= blocks
            && (self.kind == Kind::Directory) == (self.parent != 0)
            && (self.directory == NO_BLOCK
                || (self.kind == Kind::Directory && valid_pointer(self.directory, blocks)))
            && (self.kind != Kind::Directory || self.data.root == NO_BLOCK)
            && (self.id != ROOT_INO || (self.parent == ROOT_INO && self.nlink >= 2))
            && (matches!(self.kind, Kind::Character | Kind::Block) || self.rdev == 0)
            && (matches!(self.kind, Kind::Regular | Kind::Symlink | Kind::Directory)
                || (self.data.root == NO_BLOCK && self.size == 0 && self.blocks == 0))
            && (self.xattrs == NO_BLOCK || valid_pointer(self.xattrs, blocks))
            && self.times.iter().all(|time| time.nanos < 1_000_000_000)
    }

    fn encode(&self, raw: &mut Block, blocks: u64) -> Result<(), Error> {
        if !self.valid(blocks) {
            return Err(Error::Invalid);
        }
        raw.fill(0);
        raw[..8].copy_from_slice(INODE_MAGIC);
        put64(raw, 8, self.id);
        raw[16] = self.kind as u8;
        raw[17] = self.data.depth;
        raw[18..20].copy_from_slice(&self.mode.to_le_bytes());
        put32(raw, 20, self.uid);
        put32(raw, 24, self.gid);
        put32(raw, 28, self.nlink);
        put64(raw, 32, self.size);
        put64(raw, 40, self.rdev);
        put64(raw, 48, self.blocks);
        put64(raw, 56, self.parent);
        put64(raw, 64, self.data.root);
        put64(raw, 72, self.xattrs);
        for (i, time) in self.times.iter().enumerate() {
            put64(raw, 80 + 16 * i, time.seconds as u64);
            put32(raw, 88 + 16 * i, time.nanos);
        }
        put64(raw, 144, self.directory);
        seal(raw);
        Ok(())
    }

    fn decode(raw: &Block, id: u64, blocks: u64) -> Result<Self, Error> {
        if &raw[..8] != INODE_MAGIC || u64_at(raw, 8) != id || !sealed(raw, 152) {
            return Err(Error::Corrupt);
        }
        let mut times = [Timestamp::default(); 4];
        for (i, time) in times.iter_mut().enumerate() {
            if u32_at(raw, 92 + 16 * i) != 0 {
                return Err(Error::Corrupt);
            }
            time.seconds = u64_at(raw, 80 + 16 * i) as i64;
            time.nanos = u32_at(raw, 88 + 16 * i);
        }
        let inode = Self {
            id,
            kind: Kind::parse(raw[16])?,
            mode: u16::from_le_bytes(raw[18..20].try_into().unwrap()),
            uid: u32_at(raw, 20),
            gid: u32_at(raw, 24),
            nlink: u32_at(raw, 28),
            size: u64_at(raw, 32),
            rdev: u64_at(raw, 40),
            blocks: u64_at(raw, 48),
            parent: u64_at(raw, 56),
            data: Tree {
                root: u64_at(raw, 64),
                depth: raw[17],
                owner: id,
            },
            xattrs: u64_at(raw, 72),
            directory: u64_at(raw, 144),
            times,
        };
        if !inode.valid(blocks) {
            return Err(Error::Corrupt);
        }
        Ok(inode)
    }
}

fn seal(raw: &mut Block) {
    let crc = checksum(&raw[..CRC_AT]);
    put32(raw, CRC_AT, crc);
}

fn sealed(raw: &Block, end: usize) -> bool {
    checksum(&raw[..CRC_AT]) == u32_at(raw, CRC_AT)
        && raw[end..CRC_AT].iter().all(|&byte| byte == 0)
}

#[derive(Clone, Copy)]
pub struct Objects {
    block: u64,
    next_id: u64,
    index: Tree,
}

impl Objects {
    /// A bootstrap table has no inodes yet. Formatters must insert inode 1
    /// and checkpoint it before exposing the volume to the VFS.
    pub fn bootstrap(raw: &mut Block) {
        Self {
            block: NO_BLOCK,
            next_id: ROOT_INO,
            index: Tree::new(TABLE_OWNER),
        }
        .encode(raw);
    }

    fn encode(self, raw: &mut Block) {
        raw.fill(0);
        raw[..8].copy_from_slice(TABLE_MAGIC);
        put64(raw, 8, self.next_id);
        put64(raw, 16, self.index.root);
        raw[24] = self.index.depth;
        seal(raw);
    }

    pub fn open(store: &impl Store, block: u64, raw: &mut Block) -> Result<Self, Error> {
        store.read(block, raw)?;
        if &raw[..8] != TABLE_MAGIC || !sealed(raw, 25) {
            return Err(Error::Corrupt);
        }
        let next_id = u64_at(raw, 8);
        let index = Tree {
            root: u64_at(raw, 16),
            depth: raw[24],
            owner: TABLE_OWNER,
        };
        if !(ROOT_INO..=u64::MAX / super::format::BLOCK_SIZE as u64 + 1).contains(&next_id)
            || !index.valid(store.blocks())
            || (next_id == ROOT_INO) != (index.root == NO_BLOCK)
        {
            return Err(Error::Corrupt);
        }
        Ok(Self {
            block,
            next_id,
            index,
        })
    }

    fn reference(
        self,
        store: &impl Store,
        id: u64,
        raw: &mut Block,
    ) -> Result<Option<super::format::PageRef>, Error> {
        if id == 0 || id >= self.next_id {
            return Ok(None);
        }
        let (window, slot) = split_page(id);
        Ok(self
            .index
            .get(store, window, raw)?
            .and_then(|record| record.get(slot)))
    }

    pub fn get(self, store: &impl Store, id: u64, raw: &mut Block) -> Result<Option<Inode>, Error> {
        let Some(reference) = self.reference(store, id, raw)? else {
            return Ok(None);
        };
        store.read(reference.block, raw)?;
        if checksum(raw) != reference.checksum {
            return Err(Error::Corrupt);
        }
        Inode::decode(raw, id, store.blocks()).map(Some)
    }

    pub fn scan(
        self,
        store: &impl Store,
        raw: &mut Block,
        data: &mut Block,
        mark: impl Fn(u64) -> Result<(), Error>,
    ) -> Result<alloc::vec::Vec<Inode>, Error> {
        let mut nodes = alloc::vec::Vec::new();
        mark(self.block)?;
        self.index.walk(store, 0, raw, &mark, |index, window| {
            for slot in 0..super::format::WINDOW_PAGES {
                if let Some(reference) = window.get(slot) {
                    let id = index * super::format::WINDOW_PAGES as u64 + slot as u64;
                    if id == 0 || id >= self.next_id {
                        return Err(Error::Corrupt);
                    }
                    mark(reference.block)?;
                    store.read(reference.block, data)?;
                    if checksum(data) != reference.checksum {
                        return Err(Error::Corrupt);
                    }
                    nodes.push(Inode::decode(data, id, store.blocks())?);
                }
            }
            Ok(true)
        })?;
        Ok(nodes)
    }

    pub fn next_id(self) -> Result<u64, Error> {
        if self.next_id > u64::MAX / super::format::BLOCK_SIZE as u64 {
            return Err(Error::Exhausted);
        }
        Ok(self.next_id)
    }

    /// Insert at `next_id()` or replace a currently allocated inode. Never
    /// recycle a removed inode number, even if its physical blocks are reused.
    pub fn put(
        &mut self,
        store: &mut impl Store,
        inode: Inode,
        record: &mut Block,
        scratch: &mut Block,
        updated: &mut Block,
    ) -> Result<(), Error> {
        let is_new = inode.id == self.next_id;
        if is_new {
            self.next_id()?;
        } else if self.reference(store, inode.id, scratch)?.is_none() {
            return Err(Error::Invalid);
        }
        inode.encode(record, store.blocks())?;
        let (window, slot) = split_page(inode.id);
        window_io::write_window(
            &mut self.index,
            store,
            window,
            [(slot, Some(&*record))],
            scratch,
            updated,
        )?;
        if is_new {
            self.next_id += 1;
        }
        Ok(())
    }

    pub fn remove(
        &mut self,
        store: &mut impl Store,
        id: u64,
        scratch: &mut Block,
        updated: &mut Block,
    ) -> Result<(), Error> {
        let inode = self.get(store, id, scratch)?.ok_or(Error::Invalid)?;
        if id == ROOT_INO
            || inode.nlink != 0
            || inode.data.root != NO_BLOCK
            || inode.xattrs != NO_BLOCK
            || inode.directory != NO_BLOCK
        {
            return Err(Error::Invalid);
        }
        let (window, slot) = split_page(id);
        window_io::write_window(
            &mut self.index,
            store,
            window,
            [(slot, None)],
            scratch,
            updated,
        )
    }

    pub fn save(self, store: &mut impl Store, raw: &mut Block) -> Result<u64, Error> {
        self.encode(raw);
        let block = store.allocate(raw)?;
        store.retire(self.block)?;
        Ok(block)
    }
}
