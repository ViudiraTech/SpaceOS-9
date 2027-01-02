#[path = "allocator.rs"]
mod allocator;
#[path = "block_io.rs"]
mod block_io;
#[path = "commit.rs"]
mod commit;
#[path = "directory.rs"]
mod directory;
#[path = "format.rs"]
mod format;
#[path = "journal.rs"]
mod journal;
#[path = "namespace.rs"]
mod namespace;
#[path = "objects.rs"]
mod objects;
#[path = "tree.rs"]
mod tree;
#[path = "volume.rs"]
mod volume;
#[path = "window_io.rs"]
mod window_io;
#[path = "xattr.rs"]
mod xattr;

use alloc::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet},
};
use core::cell::{Cell, RefCell};

use crate::block::{BlockDevice, BlockDeviceKind, SECTOR_SIZE, devices, ramdisk::RamDisk};
use block_io::BlockIo;
use commit::{CommitHead, Device};
use format::{Anchor, BLOCK_SIZE, Block, Error, NO_BLOCK, PageRef, WINDOW_PAGES, Window};
use tree::{Store, Tree};
use volume::{Budget, Volume};

const SECTORS: usize = BLOCK_SIZE / SECTOR_SIZE;
const BLOCKS: u64 = 256;

struct Disk {
    disk: alloc::sync::Arc<RamDisk>,
    next_free: u64,
    retired: BTreeSet<u64>,
}

impl Disk {
    fn new() -> Self {
        Self {
            disk: RamDisk::new("spfs-test", BLOCKS as usize * SECTORS),
            next_free: format::first_object_block(BLOCKS),
            retired: BTreeSet::new(),
        }
    }
}

impl Device for Disk {
    fn blocks(&self) -> u64 {
        BLOCKS
    }

    fn read(&self, index: u64, buffer: &mut Block) -> Result<(), Error> {
        self.disk
            .read_blocks(index * SECTORS as u64, SECTORS, buffer)
            .map_err(|_| Error::Io)
    }

    fn write(&self, index: u64, buffer: &Block) -> Result<(), Error> {
        self.disk
            .write_blocks(index * SECTORS as u64, SECTORS, buffer)
            .map_err(|_| Error::Io)
    }

    fn flush(&self) -> Result<(), Error> {
        self.disk.flush().map_err(|_| Error::Io)
    }
}

impl Store for Disk {
    fn blocks(&self) -> u64 {
        Device::blocks(self)
    }

    fn read(&self, address: u64, into: &mut Block) -> Result<(), Error> {
        Device::read(self, address, into)
    }

    fn allocate(&mut self, data: &Block) -> Result<u64, Error> {
        if !format::valid_pointer(self.next_free, BLOCKS) {
            return Err(Error::Exhausted);
        }
        let block = self.next_free;
        self.write(block, data)?;
        self.next_free += 1;
        Ok(block)
    }

    fn retire(&mut self, address: u64) -> Result<(), Error> {
        if !self.retired.insert(address) {
            return Err(Error::Corrupt);
        }
        Ok(())
    }
}

pub fn run() {
    test_format();
    test_windows();
    test_journal(&mut page(0), &mut page(0));
    test_allocator();
    test_objects();
    test_namespace();
}

fn test_namespace() {
    use namespace::{Fs, FsError, NewInode};
    use objects::{Kind, ROOT_INO, Timestamp};

    let disk = PowerDisk::new();
    let now = Timestamp {
        seconds: 39,
        nanos: 10,
    };
    let spec = |kind| NewInode {
        kind,
        mode: 0o750,
        uid: 79,
        gid: 36,
        rdev: 0,
        now,
    };
    let mut fs = namespace::format(&disk, TEST_IMAGE_UUID, now).unwrap();
    let a = fs
        .create(ROOT_INO, b"a", spec(Kind::Directory), None)
        .unwrap();
    let b = fs
        .create(ROOT_INO, b"b", spec(Kind::Directory), None)
        .unwrap();
    let sub = fs
        .create(a.id, b"sub", spec(Kind::Directory), None)
        .unwrap();
    assert_eq!(
        fs.rename(ROOT_INO, b"a", sub.id, b"loop", false, now),
        Err(FsError::Disk(Error::Invalid))
    );
    assert_eq!(fs.unlink(ROOT_INO, b"a", true, now), Err(FsError::NotEmpty));
    fs.rename(a.id, b"sub", b.id, b"moved", false, now).unwrap();
    assert_eq!(fs.lookup(sub.id, b"..").unwrap().id, b.id);
    assert_eq!(fs.stat(a.id).unwrap().nlink, 2);
    assert_eq!(fs.stat(b.id).unwrap().nlink, 3);
    let file = fs.create(a.id, b"file", spec(Kind::Regular), None).unwrap();
    let place = format::WINDOW_BYTES + 4095;
    assert_eq!(fs.write(file.id, place, b"spfs", now).unwrap(), 4);
    let xattr = alloc::vec![0xc3; 6200];
    fs.setxattr(file.id, b"user.test", Some(&xattr), 1, now)
        .unwrap();
    assert_eq!(fs.getxattr(file.id, b"user.test").unwrap(), xattr);
    fs.link(b.id, b"alias", file.id, now).unwrap();
    assert_eq!(fs.stat(file.id).unwrap().nlink, 2);
    let symlink = fs
        .create(b.id, b"sym", spec(Kind::Symlink), Some(b"alias"))
        .unwrap();
    let mut target = [0; 5];
    assert_eq!(fs.read(symlink.id, 0, &mut target).unwrap(), 5);
    assert_eq!(&target, b"alias");
    assert_eq!(
        fs.rename(b.id, b"alias", b.id, b"sym", true, now),
        Err(FsError::Exists)
    );
    assert_eq!(
        fs.rename(b.id, b"alias", b.id, b"sym", false, now).unwrap(),
        Some(symlink.id)
    );
    assert_eq!(fs.unlink(a.id, b"file", false, now).unwrap(), file.id);
    assert_eq!(fs.unlink(b.id, b"sym", false, now).unwrap(), file.id);
    assert!(matches!(fs.lookup(b.id, b"sym"), Err(FsError::NotFound)));
    drop(fs);
    disk.cut_power();
    let mut fs = Fs::open(&disk, true).unwrap();
    assert_eq!(fs.orphan_ids().unwrap(), [file.id, symlink.id]);
    fs.check().unwrap();
    let mut out = [0xff; 7];
    assert_eq!(fs.read(file.id, place - 3, &mut out).unwrap(), out.len());
    assert_eq!(&out, b"\0\0\0spfs");
    for id in fs.orphan_ids().unwrap() {
        while !fs.reap(id).unwrap() {}
        assert!(matches!(fs.stat(id), Err(FsError::NotFound)));
    }
    assert!(fs.orphan_ids().unwrap().is_empty());
}

fn test_objects() {
    use objects::{Inode, Kind, Objects, ROOT_INO, Timestamp};

    let disk = PowerDisk::new();
    let (mut raw, mut scratch, mut updated) = (page(0), page(0), page(0));
    Objects::bootstrap(&mut raw);
    Volume::initialize(&disk, TEST_IMAGE_UUID, &raw).unwrap();
    let mut volume = Volume::open(&disk, true).unwrap();
    let block = volume.anchor().objects;
    let mut tx = volume.begin(Budget::Data).unwrap();
    let mut objects = Objects::open(&tx, block, &mut raw).unwrap();
    let mut inode = Inode {
        id: ROOT_INO,
        kind: Kind::Directory,
        mode: 0o755,
        uid: 1000,
        gid: 1001,
        nlink: 2,
        size: 0,
        rdev: 0,
        blocks: 0,
        parent: ROOT_INO,
        data: Tree::new(ROOT_INO),
        xattrs: NO_BLOCK,
        directory: NO_BLOCK,
        times: [Timestamp::default(); 4],
    };
    objects
        .put(&mut tx, inode, &mut raw, &mut scratch, &mut updated)
        .unwrap();
    inode.id = objects.next_id().unwrap();
    inode.data = Tree::new(inode.id);
    inode.kind = Kind::Regular;
    inode.parent = 0;
    inode.nlink = 1;
    inode.times[0] = Timestamp {
        seconds: -42,
        nanos: 25,
    };
    objects
        .put(&mut tx, inode, &mut raw, &mut scratch, &mut updated)
        .unwrap();
    let block = objects.save(&mut tx, &mut raw).unwrap();
    tx.commit(block, NO_BLOCK).unwrap();
    drop(volume);
    disk.cut_power();
    let mut volume = Volume::open(&disk, true).unwrap();
    let recovered = Objects::open(&volume.view(), volume.anchor().objects, &mut raw).unwrap();
    let found = recovered
        .get(&volume.view(), inode.id, &mut raw)
        .unwrap()
        .unwrap();
    assert_eq!(
        (found.kind, found.uid, found.gid, found.times),
        (Kind::Regular, 1000, 1001, inode.times)
    );
    let mut tx = volume.begin(Budget::Delete).unwrap();
    let mut recovered = recovered;
    assert_eq!(
        recovered.remove(&mut tx, inode.id, &mut scratch, &mut updated),
        Err(Error::Invalid)
    );
    inode.nlink = 0;
    recovered
        .put(&mut tx, inode, &mut raw, &mut scratch, &mut updated)
        .unwrap();
    recovered
        .remove(&mut tx, inode.id, &mut scratch, &mut updated)
        .unwrap();
    let block = recovered.save(&mut tx, &mut raw).unwrap();
    tx.commit(block, NO_BLOCK).unwrap();
    let objects = Objects::open(&volume.view(), block, &mut raw).unwrap();
    assert!(
        objects
            .get(&volume.view(), inode.id, &mut raw)
            .unwrap()
            .is_none()
    );
    assert_eq!(objects.next_id().unwrap(), inode.id + 1);
}

#[cfg(all(feature = "modules", feature = "module-unload"))]
pub fn module_mount() {
    use crate::vfs::{self, InodeKind, VfsError, abi};
    let disk = RamDisk::new("spfsvfs", BLOCKS as usize * SECTORS);
    let fs = namespace::format(
        BlockIo::new(disk.clone()).unwrap(),
        TEST_IMAGE_UUID,
        objects::Timestamp::default(),
    )
    .unwrap();
    drop(fs);
    let disk_id = crate::block::register_device(disk);
    assert!(!vfs::fs_type_available("spfs"));
    assert!(
        !include_bytes!(env!("SPK_SPFS_KO")).is_empty(),
        "build spfs.ko for the test"
    );
    crate::module::load(include_bytes!(env!("SPK_SPFS_KO")), "").unwrap();
    assert!(vfs::fs_type_available("spfs"));
    assert!(
        vfs::read_file("/proc/filesystems")
            .unwrap()
            .ends_with(b"\tspfs\n")
    );
    vfs::mkdir_abs("/tmp/spfs-test", 0o755).unwrap();
    vfs::mount_by_type("/dev/spfsvfs", "/tmp/spfs-test", "spfs").unwrap();
    let file = vfs::create_fs("spfsvfs", "spfs", "");
    assert!(matches!(file, Err(VfsError::Busy)));
    assert_eq!(
        vfs::remount("/tmp/spfs-test", abi::MS_RDONLY),
        Err(VfsError::NotSupported)
    );
    let (root, _) = vfs::lookup_abs("/tmp/spfs-test", true).unwrap();
    let a = root.mkdir("dir", 0o755).unwrap();
    batched_file(&a);
    shared_mapping(
        &a,
        &BlockIo::new(crate::block::find_device("spfsvfs").unwrap().1).unwrap(),
    );
    let file = a.create("file", InodeKind::Regular, 0o644).unwrap();
    let far = format::WINDOW_BYTES + 11;
    assert_eq!(file.write_at(far, b"abc").unwrap(), 3);
    file.truncate(far + 1).unwrap();
    file.truncate(far + 3).unwrap();
    let mut bytes = [0xff; 4];
    assert_eq!(file.read_at(far - 1, &mut bytes).unwrap(), bytes.len());
    assert_eq!(&bytes, b"\0a\0\0");
    assert_eq!(file.seek(0, abi::SEEK_DATA).unwrap(), format::WINDOW_BYTES);
    assert_eq!(file.seek(0, abi::SEEK_HOLE).unwrap(), 0);
    file.setxattr("user.module-test", b"durable", 1).unwrap();
    assert_eq!(file.getxattr("user.module-test").unwrap(), b"durable");
    assert_eq!(file.listxattr().unwrap(), ["user.module-test"]);
    root.rename("dir", &root, "moved", false).unwrap();
    assert_eq!(
        root.lookup("moved").unwrap().metadata().unwrap().ino,
        a.metadata().unwrap().ino
    );
    a.unlink("file").unwrap();
    assert_eq!(file.metadata().unwrap().nlink, 0);
    file.sync().unwrap();
    assert_eq!(
        crate::module::unload("spfs", true),
        Err(-(abi::EBUSY as i32))
    );
    drop(a);
    drop(root);
    vfs::umount("/tmp/spfs-test").unwrap();
    assert_eq!(
        crate::module::unload("spfs", true),
        Err(-(abi::EBUSY as i32))
    );
    drop(file);
    let deadline = crate::time::uptime_micros() + 5_000_000;
    loop {
        match crate::module::unload("spfs", false) {
            Ok(()) => break,
            Err(error)
                if error == -(abi::EBUSY as i32) && crate::time::uptime_micros() < deadline =>
            {
                crate::sched::sleep_micros(1000)
            }
            error => panic!("SPFS unload after draining worker: {error:?}"),
        }
    }
    assert!(!vfs::fs_type_available("spfs"));
    crate::block::unregister_device(disk_id);
}

#[cfg(all(feature = "modules", feature = "module-unload"))]
fn batched_file(parent: &alloc::sync::Arc<dyn crate::vfs::Inode>) {
    let file = parent
        .create("batched", crate::vfs::InodeKind::Regular, 0o600)
        .unwrap();
    let mut input = alloc::vec![0; 4 * BLOCK_SIZE];
    for (page, bytes) in input.chunks_exact_mut(BLOCK_SIZE).enumerate() {
        bytes.fill((page + 1) as u8);
    }
    let offset = format::WINDOW_BYTES - 2 * BLOCK_SIZE as u64;
    assert_eq!(file.write_at(offset, &input).unwrap(), input.len());
    let mut out = alloc::vec![0xff; input.len() + BLOCK_SIZE];
    assert_eq!(
        file.read_at(offset - BLOCK_SIZE as u64, &mut out).unwrap(),
        out.len()
    );
    assert!(out[..BLOCK_SIZE].iter().all(|&byte| byte == 0));
    assert_eq!(&out[BLOCK_SIZE..], &input);
    assert_eq!(
        file.read_at(offset + 17, &mut out[..input.len() - 32])
            .unwrap(),
        input.len() - 32
    );
    assert_eq!(&out[..input.len() - 32], &input[17..input.len() - 15]);
    parent.unlink("batched").unwrap();
}

#[cfg(all(feature = "modules", feature = "module-unload"))]
fn shared_mapping(parent: &alloc::sync::Arc<dyn crate::vfs::Inode>, disk: &BlockIo) {
    use crate::sync::Mutex;
    use crate::user::address_space::{PAGE_SIZE, PROT_READ, PROT_WRITE, UserAddressSpace};
    use crate::user::uaccess::{read_remote, resolve_fault, write_remote};
    use crate::vfs::{InodeKind, VfsError};
    use alloc::sync::Arc;

    let file = parent.create("mapped", InodeKind::Regular, 0o600).unwrap();
    let alias = parent.lookup("mapped").unwrap();
    let id = file.metadata().unwrap().ino;
    file.truncate(PAGE_SIZE + 3).unwrap();
    let max = file.prepare_shared_mmap().unwrap().unwrap();
    let addr = 0x20_0000;
    let space = Arc::new(Mutex::new(UserAddressSpace::new().unwrap()));
    space
        .lock()
        .map_lazy(
            addr,
            2 * PAGE_SIZE,
            PROT_READ,
            max,
            Some(file.clone()),
            0,
            true,
        )
        .unwrap();
    let child = Arc::new(Mutex::new(space.lock().fork_copy().unwrap()));
    let mut bytes = [0; 4];
    assert_eq!(read_remote(&space, addr, &mut bytes), 4);
    assert_eq!(&bytes, b"\0\0\0\0");
    space
        .lock()
        .protect(addr, 2 * PAGE_SIZE, PROT_READ | PROT_WRITE)
        .unwrap();
    assert_eq!(write_remote(&space, addr, b"abcd"), 4);
    assert_eq!(read_remote(&child, addr, &mut bytes), 4);
    assert_eq!(&bytes, b"abcd");
    assert_eq!(alias.read_at(0, &mut bytes).unwrap(), 4);
    assert_eq!(&bytes, b"abcd");
    assert_eq!(alias.write_at(1, b"x").unwrap(), 1);
    assert_eq!(read_remote(&space, addr, &mut bytes), 4);
    assert_eq!(&bytes, b"axcd");

    // Read through an independent on-disk mount, not back through the frames.
    let read_disk = |offset, out: &mut [u8]| {
        namespace::Fs::open(disk, false)
            .unwrap()
            .read(id, offset, out)
            .unwrap()
    };
    file.sync_mapping(0, PAGE_SIZE).unwrap();
    assert_eq!(read_disk(0, &mut bytes), 4);
    assert_eq!(&bytes, b"axcd");
    assert_eq!(write_remote(&space, addr, b"next"), 4); // same writable PTE
    assert_eq!(write_remote(&space, addr + PAGE_SIZE, b"end!"), 4);
    alias.sync().unwrap();
    assert_eq!(read_disk(0, &mut bytes), 4);
    assert_eq!(&bytes, b"next");
    assert_eq!(read_disk(PAGE_SIZE, &mut bytes), 3);
    assert_eq!(&bytes[..3], b"end");
    assert_eq!(file.metadata().unwrap().size, PAGE_SIZE + 3);
    assert_eq!(read_remote(&child, addr + PAGE_SIZE, &mut bytes), 4);
    file.truncate(PAGE_SIZE).unwrap();
    for mm in [&space, &child] {
        assert!(!mm.lock().page_present(addr + PAGE_SIZE));
        assert_eq!(
            resolve_fault(mm, addr + PAGE_SIZE, false, false),
            Err(VfsError::MappedPastEnd)
        );
    }
    file.truncate(PAGE_SIZE + 4).unwrap();
    assert_eq!(read_remote(&space, addr + PAGE_SIZE, &mut bytes), 4);
    assert_eq!(&bytes, b"\0\0\0\0");
    assert_eq!(write_remote(&space, addr, b"last"), 4);
    space.lock().unmap(addr, 2 * PAGE_SIZE).unwrap();
    drop(child);
    file.sync_filesystem().unwrap().unwrap();
    assert_eq!(read_disk(0, &mut bytes), 4);
    assert_eq!(&bytes, b"last");
    parent.unlink("mapped").unwrap();
}

const TEST_DISK_SERIAL: &str = "SPFS-QEMU-TEST";
const TEST_IMAGE_UUID: [u8; 16] = *b"SPFS5-QEMU-TEST!";

fn journal_disk() -> BlockIo {
    let mut matches = devices().into_iter().filter(|device| {
        let info = device.info();
        info.kind == BlockDeviceKind::Ahci
            && info.serial.trim() == TEST_DISK_SERIAL
            && info.capacity_bytes() == 256 * 1024 * 1024
            && !info.read_only
    });
    let disk = matches.next().expect("dedicated SPFS QEMU disk missing");
    assert!(matches.next().is_none(), "ambiguous SPFS QEMU disk");
    BlockIo::new(disk).unwrap()
}

/// Destructive only on a fresh, dedicated scratch disk with the test serial.
pub fn journal_disk_write() {
    let disk = journal_disk();
    let mut raw = page(0);
    let mut other = page(0);
    disk.read(0, &mut raw).unwrap();
    disk.read(disk.blocks() - 1, &mut other).unwrap();
    // A host-written cookie also keeps the boot self-test's FAT32 fixture
    // provisioner from treating the scratch disk as blank hardware.
    assert_eq!(raw[..TEST_IMAGE_UUID.len()], TEST_IMAGE_UUID);
    assert!(
        raw[TEST_IMAGE_UUID.len()..]
            .iter()
            .chain(other.iter())
            .all(|&byte| byte == 0)
    );
    raw.fill(0x17);
    Volume::initialize(&disk, TEST_IMAGE_UUID, &raw).unwrap();
    let mut volume = Volume::open(disk, true).unwrap();
    let initial = volume.anchor();
    let free = volume.free_blocks().unwrap();
    let mut tx = volume.begin(Budget::Data).unwrap();
    raw.fill(0x74);
    let root = tx.allocate(&raw).unwrap();
    tx.retire(initial.objects).unwrap();
    let next = tx.commit(root, NO_BLOCK).unwrap();
    assert_eq!(next.generation, 2);
    assert_eq!(next.reclaim_through, 1);
    assert_eq!(volume.free_blocks().unwrap(), free - 2);
    // The host kills QEMU after this message, without any guest checkpoint.
    crate::kinfo!("SPFS_DISK_COMMITTED generation=2 checkpoint=1");
}

pub fn journal_disk_recover() {
    let disk = journal_disk();
    let (mut raw, mut other) = (page(0), page(0));
    disk.read(0, &mut raw).unwrap();
    disk.read(disk.blocks() - 1, &mut other).unwrap();
    let (old, _) = format::select_anchor(&raw, &other, disk.blocks(), false).unwrap();
    assert_eq!(old.generation, 1);
    assert_eq!(old.uuid, TEST_IMAGE_UUID);
    let mut volume = Volume::open(disk, true).unwrap();
    let recovered = volume.anchor();
    assert_eq!(recovered.generation, 2);
    assert_eq!(recovered.objects, old.objects + 1);
    assert_ne!(recovered.free_space, old.free_space);
    assert_ne!(recovered.retired, NO_BLOCK);
    for (address, value) in [(recovered.objects, 0x74), (old.objects, 0x17)] {
        volume.view().read(address, &mut raw).unwrap();
        assert!(raw.iter().all(|&byte| byte == value));
    }
    assert_eq!(
        volume.free_blocks().unwrap(),
        old.blocks - 1 - old.objects - 3
    );
    volume.checkpoint().unwrap();
    let mut tx = volume.begin(Budget::Data).unwrap();
    raw.fill(0x82);
    assert_eq!(tx.allocate(&raw).unwrap(), old.objects);
    drop(tx);
}

fn page(fill: u8) -> Box<Block> {
    alloc::vec![fill; BLOCK_SIZE]
        .into_boxed_slice()
        .try_into()
        .unwrap()
}

fn test_format() {
    assert_eq!(format::checksum(b"123456789"), 0xe306_9283);
    let mut encoded = [0; format::MAX_WINDOW_SIZE];
    let mut window = Window::new();
    for slot in 0..WINDOW_PAGES {
        let value = PageRef {
            block: format::first_object_block(BLOCKS) + slot as u64,
            checksum: slot as u32,
        };
        window.replace(slot, Some(value), BLOCKS).unwrap();
    }
    window.replace(3, None, BLOCKS).unwrap();
    window
        .replace(
            41,
            Some(PageRef {
                block: 241,
                checksum: 42,
            }),
            BLOCKS,
        )
        .unwrap();
    let len = window.encode(&mut encoded).unwrap();
    assert_eq!(encoded[0], 1);
    let (restored, n) = Window::decode(&encoded[..len], BLOCKS).unwrap();
    assert_eq!(n, len);
    assert!(restored.get(3).is_none());
    assert_eq!(restored.get(41).unwrap().block, 241);
    assert!(Window::decode(&encoded[..len - 1], BLOCKS).is_err());
    for slot in 0..20 {
        window
            .replace(
                slot,
                Some(PageRef {
                    block: 160 + slot as u64,
                    checksum: 0,
                }),
                BLOCKS,
            )
            .unwrap();
    }
    let len = window.encode(&mut encoded).unwrap();
    assert_eq!(encoded[0], 0);
    let (restored, _) = Window::decode(&encoded[..len], BLOCKS).unwrap();
    assert_eq!(restored.get(3).unwrap().block, 163);
}

fn test_windows() {
    let mut disk = Disk::new();
    let mut scratch = page(0);
    let mut updated = page(0);
    let mut output = page(0);
    let data = page(0x5a);
    let next_data = page(0xa5);
    let mut index = Tree::new(1);
    window_io::write_window(
        &mut index,
        &mut disk,
        0,
        [(0, Some(data.as_ref())), (3, Some(data.as_ref()))],
        &mut scratch,
        &mut updated,
    )
    .unwrap();
    let old = index;
    window_io::write_window(
        &mut index,
        &mut disk,
        0,
        [(0, None), (3, Some(next_data.as_ref()))],
        &mut scratch,
        &mut updated,
    )
    .unwrap();
    window_io::read_page(index, &disk, 0, &mut scratch, &mut output).unwrap();
    assert!(output.iter().all(|&byte| byte == 0));
    window_io::read_page(index, &disk, 3, &mut scratch, &mut output).unwrap();
    assert_eq!(output, next_data);
    window_io::read_page(old, &disk, 3, &mut scratch, &mut output).unwrap();
    assert_eq!(output, data);
    let far = u64::MAX / format::WINDOW_BYTES;
    window_io::write_window(
        &mut index,
        &mut disk,
        far,
        [(63, Some(data.as_ref()))],
        &mut scratch,
        &mut updated,
    )
    .unwrap();
    let page = far * WINDOW_PAGES as u64 + 63;
    window_io::read_page(index, &disk, page, &mut scratch, &mut output).unwrap();
    assert_eq!(output, data);
    window_io::read_page(index, &disk, page - 1, &mut scratch, &mut output).unwrap();
    assert!(output.iter().all(|&byte| byte == 0));
    let mut visited = alloc::vec::Vec::new();
    index
        .visit_from(&disk, 0, &mut scratch, |id, _| {
            visited.push(id);
            Ok(true)
        })
        .unwrap();
    assert_eq!(visited, [0, far]);
    visited.clear();
    index
        .visit_from(&disk, 1, &mut scratch, |id, window| {
            assert!(window.get(63).is_some());
            visited.push(id);
            Ok(true)
        })
        .unwrap();
    assert_eq!(visited, [far]);
    index
        .visit_from(&disk, far + 1, &mut scratch, |_, _| {
            panic!("visited outside file index")
        })
        .unwrap();
    index
        .visit_from(&disk, 0, &mut scratch, |id, _| {
            assert_eq!(id, 0);
            Ok(false)
        })
        .unwrap();
    window_io::write_window(
        &mut index,
        &mut disk,
        far,
        [(63, None)],
        &mut scratch,
        &mut updated,
    )
    .unwrap();
    assert_eq!(index.depth, 0);
    let reference = index
        .get(&disk, 0, &mut scratch)
        .unwrap()
        .unwrap()
        .get(3)
        .unwrap();
    disk.write(reference.block, &data).unwrap();
    assert_eq!(
        window_io::read_page(index, &disk, 3, &mut scratch, &mut output),
        Err(Error::Corrupt)
    );
}

// Writes acknowledged by the device are visible before flush but disappear
// on power loss. The failed operation can also have reached some of the media.
struct PowerDisk {
    durable: Disk,
    pending: RefCell<BTreeMap<u64, Box<Block>>>,
    operation: Cell<usize>,
    fail: Cell<Option<usize>>,
}

impl PowerDisk {
    fn new() -> Self {
        Self {
            durable: Disk::new(),
            pending: RefCell::new(BTreeMap::new()),
            operation: Cell::new(0),
            fail: Cell::new(None),
        }
    }

    fn step(&self) -> Result<(), Error> {
        let operation = self.operation.get() + 1;
        self.operation.set(operation);
        if self.fail.get() == Some(operation) {
            return Err(Error::Io);
        }
        Ok(())
    }

    fn fail_in(&self, operations: usize) {
        self.fail.set(Some(self.operation.get() + operations));
    }

    fn cut_power(&self) {
        self.pending.borrow_mut().clear();
        self.fail.set(None);
    }
}

impl Device for PowerDisk {
    fn blocks(&self) -> u64 {
        BLOCKS
    }

    fn read(&self, index: u64, buffer: &mut Block) -> Result<(), Error> {
        if let Some(pending) = self.pending.borrow().get(&index) {
            buffer.copy_from_slice(pending.as_ref());
            Ok(())
        } else {
            Device::read(&self.durable, index, buffer)
        }
    }

    fn write(&self, index: u64, buffer: &Block) -> Result<(), Error> {
        self.step()?;
        let copy = buffer.to_vec().into_boxed_slice().try_into().unwrap();
        self.pending.borrow_mut().insert(index, copy);
        Ok(())
    }

    fn flush(&self) -> Result<(), Error> {
        self.step()?;
        for (index, block) in self.pending.take() {
            self.durable.write(index, &block)?;
        }
        Ok(())
    }
}

fn test_allocator() {
    let disk = PowerDisk::new();
    let data = page(0x56);
    Volume::initialize(&disk, TEST_IMAGE_UUID, &data).unwrap();
    let mut volume = Volume::open(&disk, true).unwrap();
    let initial = volume.anchor();
    let total = volume.free_blocks().unwrap();
    let mut tx = volume.begin(Budget::Data).unwrap();
    let candidate = tx.allocate(&data).unwrap();
    drop(tx);
    assert_eq!(volume.free_blocks().unwrap(), total);
    disk.cut_power();
    let mut tx = volume.begin(Budget::Data).unwrap();
    assert_eq!(tx.allocate(&data).unwrap(), candidate);
    tx.retire(candidate).unwrap();
    assert_eq!(tx.allocate(&data).unwrap(), candidate);
    tx.retire(initial.objects).unwrap();
    let second = tx.commit(candidate, NO_BLOCK).unwrap();
    assert_eq!(volume.free_blocks().unwrap(), total - 2);
    let mut tx = volume.begin(Budget::Data).unwrap();
    assert_ne!(tx.allocate(&data).unwrap(), initial.objects);
    drop(tx);
    drop(volume);
    disk.cut_power();
    let mut volume = Volume::open(&disk, true).unwrap();
    assert_eq!(volume.anchor(), second);
    volume.checkpoint().unwrap();
    let mut tx = volume.begin(Budget::Data).unwrap();
    assert_eq!(tx.allocate(&data).unwrap(), initial.objects);
    tx.retire(second.objects).unwrap();
    tx.commit(initial.objects, NO_BLOCK).unwrap();
    for _ in 0..format::journal_slots(BLOCKS) * 3 {
        let old = volume.anchor().objects;
        let mut tx = volume.begin(Budget::Data).unwrap();
        let active = tx.allocate(&data).unwrap();
        assert_ne!(active, old);
        tx.retire(old).unwrap();
        tx.commit(active, NO_BLOCK).unwrap();
    }
    let active = volume.anchor().objects;
    let mut tx = volume.begin(Budget::Data).unwrap();
    let mut allocated = BTreeSet::new();
    loop {
        match tx.allocate(&data) {
            Ok(block) => assert!(allocated.insert(block)),
            Err(Error::Exhausted) => break,
            Err(error) => panic!("allocation: {error:?}"),
        }
    }
    // An exhausted transaction cannot accidentally publish a partial update.
    assert_eq!(tx.commit(active, NO_BLOCK), Err(Error::Exhausted));
    let mut tx = volume.begin(Budget::Data).unwrap();
    for &block in &allocated {
        assert_eq!(tx.allocate(&data).unwrap(), block);
    }
    tx.commit(active, NO_BLOCK).unwrap();
    let mut deletion = volume.begin(Budget::Delete).unwrap();
    let new_root = deletion.allocate(&data).unwrap();
    for block in allocated {
        deletion.retire(block).unwrap();
    }
    deletion.retire(active).unwrap();
    let latest = deletion.commit(new_root, NO_BLOCK).unwrap();
    drop(volume);
    disk.cut_power();
    let mut volume = Volume::open(&disk, true).unwrap();
    assert_eq!(volume.anchor(), latest);
    volume.checkpoint().unwrap();
    let tx = volume.begin(Budget::Data).unwrap();
    tx.commit(new_root, NO_BLOCK).unwrap();
    assert!(volume.free_blocks().unwrap() >= total - 4);
}

impl<D: Device> Device for &D {
    fn blocks(&self) -> u64 {
        (*self).blocks()
    }
    fn read(&self, index: u64, raw: &mut Block) -> Result<(), Error> {
        (*self).read(index, raw)
    }
    fn write(&self, index: u64, raw: &Block) -> Result<(), Error> {
        (*self).write(index, raw)
    }
    fn flush(&self) -> Result<(), Error> {
        (*self).flush()
    }
}

fn test_journal(raw: &mut Block, other: &mut Block) {
    let base = format::first_object_block(BLOCKS);
    let first = Anchor {
        blocks: BLOCKS,
        generation: 1,
        uuid: [0x4d; 16],
        compat: 0,
        ro_compat: 0,
        incompat: 0,
        objects: base,
        free_space: format::allocator_root(BLOCKS).1,
        orphans: NO_BLOCK,
        retired: NO_BLOCK,
        reclaim_through: 0,
    };
    let second = Anchor {
        generation: 2,
        objects: base + 2,
        free_space: first.free_space + 1,
        orphans: base + 4,
        retired: base + 5,
        reclaim_through: 1,
        ..first
    };
    let third = Anchor {
        generation: 3,
        objects: base + 6,
        ..second
    };
    // Descriptor write, data+descriptor flush, commit write, commit flush.
    for phase in 1..=4 {
        let disk = PowerDisk::new();
        CommitHead::initialize(&disk, first, raw).unwrap();
        let mut head = CommitHead::load(&disk, true, raw, other).unwrap();
        disk.fail_in(phase);
        assert_eq!(head.publish(&disk, second, raw), Err(Error::Io));
        assert_eq!(head.publish(&disk, second, raw), Err(Error::Io));
        assert_eq!(head.reclaimable_through(), 0);
        if phase == 4 {
            // A torn marker is not a commit even though part of it made it
            // through to the media before the failed barrier.
            let marker = journal::address(journal::slot(BLOCKS, second.generation)) + 1;
            disk.read(marker, raw).unwrap();
            raw[BLOCK_SIZE - 1] ^= 0xff;
            disk.durable.write(marker, raw).unwrap();
        }
        disk.cut_power();
        assert_eq!(
            CommitHead::load(&disk, false, raw, other).unwrap().anchor(),
            first
        );
    }

    // A failed flush can also mean the commit reached disk in full. The
    // old mount must still stop; recovery has the final say about that write.
    {
        let disk = PowerDisk::new();
        CommitHead::initialize(&disk, first, raw).unwrap();
        let mut head = CommitHead::load(&disk, true, raw, other).unwrap();
        disk.fail_in(4);
        assert_eq!(head.publish(&disk, second, raw), Err(Error::Io));
        let at = journal::address(journal::slot(BLOCKS, second.generation)) + 1;
        disk.read(at, raw).unwrap();
        disk.durable.write(at, raw).unwrap();
        disk.cut_power();
        assert_eq!(
            CommitHead::load(&disk, true, raw, other).unwrap().anchor(),
            second
        );
    }

    let disk = PowerDisk::new();
    CommitHead::initialize(&disk, first, raw).unwrap();
    let mut head = CommitHead::load(&disk, true, raw, other).unwrap();
    raw.fill(0x5a);
    disk.write(second.objects, raw).unwrap();
    head.publish(&disk, second, raw).unwrap();
    assert_eq!(head.reclaimable_through(), first.generation);
    head.publish(&disk, third, raw).unwrap();
    disk.cut_power();
    let operations = disk.operation.get();
    for _ in 0..2 {
        let mut recovered = CommitHead::load(&disk, false, raw, other).unwrap();
        assert_eq!(recovered.anchor(), third);
        assert_eq!(recovered.publish(&disk, third, raw), Err(Error::ReadOnly));
        assert_eq!(recovered.reclaimable_through(), 0);
    }
    assert_eq!(disk.operation.get(), operations);
    disk.read(second.objects, raw).unwrap();
    assert!(raw.iter().all(|&byte| byte == 0x5a));
    disk.read(0, raw).unwrap();
    disk.read(BLOCKS - 1, other).unwrap();
    assert_eq!(
        format::select_anchor(raw, other, BLOCKS, false).unwrap().0,
        first
    );

    // Lose power at each point when checkpointing two already committed records.
    for phase in 1..=4 {
        let disk = PowerDisk::new();
        CommitHead::initialize(&disk, first, raw).unwrap();
        let mut head = CommitHead::load(&disk, true, raw, other).unwrap();
        head.publish(&disk, second, raw).unwrap();
        head.publish(&disk, third, raw).unwrap();
        disk.fail_in(phase);
        assert_eq!(head.checkpoint(&disk, raw), Err(Error::Io));
        disk.cut_power();
        let head = CommitHead::load(&disk, true, raw, other).unwrap();
        assert_eq!(head.anchor(), third);
        let safe = if phase >= 3 {
            third.generation
        } else {
            first.generation
        };
        assert_eq!(head.reclaimable_through(), safe);
    }

    // Several wraps must preserve the newest commit. Checkpointing is forced
    // before overwriting old slots; damaged or stale anchors cannot hide it.
    let mut head = CommitHead::load(&disk, true, raw, other).unwrap();
    let mut current = third;
    for _ in 0..(3 * format::journal_slots(BLOCKS)) {
        current.generation += 1;
        current.reclaim_through = head.reclaimable_through();
        head.publish(&disk, current, raw).unwrap();
    }
    assert!(head.reclaimable_through() > first.generation);
    disk.cut_power();
    disk.read(0, raw).unwrap();
    raw[500] ^= 1;
    disk.durable.write(0, raw).unwrap();
    let recovered = CommitHead::load(&disk, true, raw, other).unwrap();
    assert_eq!(recovered.anchor(), current);
    assert_eq!(recovered.reclaimable_through(), current.generation);

    let disk = PowerDisk::new();
    CommitHead::initialize(&disk, first, raw).unwrap();
    let mut head = CommitHead::load(&disk, true, raw, other).unwrap();
    head.publish(&disk, second, raw).unwrap();
    head.publish(&disk, third, raw).unwrap();
    let at = journal::address(journal::slot(BLOCKS, second.generation));
    disk.read(at, raw).unwrap();
    raw[500] ^= 1;
    disk.durable.write(at, raw).unwrap();
    assert!(matches!(
        CommitHead::load(&disk, false, raw, other),
        Err(Error::Corrupt)
    ));
    // If the earlier marker is gone but a later commit survives, this is
    // corruption, not a normal interrupted commit at the end of the chain.
    raw.fill(0);
    disk.durable.write(at + 1, raw).unwrap();
    assert!(matches!(
        CommitHead::load(&disk, false, raw, other),
        Err(Error::Corrupt)
    ));

    let unsupported = Anchor {
        incompat: 1,
        ..third
    };
    unsupported.encode(raw).unwrap();
    disk.durable.write(BLOCKS - 1, raw).unwrap();
    assert!(matches!(
        CommitHead::load(&disk, true, raw, other),
        Err(Error::Unsupported)
    ));
    let readonly = Anchor {
        ro_compat: 1,
        ..third
    };
    readonly.encode(raw).unwrap();
    disk.durable.write(BLOCKS - 1, raw).unwrap();
    assert!(matches!(
        CommitHead::load(&disk, true, raw, other),
        Err(Error::ReadOnly)
    ));
    assert_eq!(
        CommitHead::load(&disk, false, raw, other).unwrap().anchor(),
        readonly
    );
}
