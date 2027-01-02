#![no_std]

extern crate alloc;

mod allocator;
mod commit;
mod directory;
mod format;
mod journal;
mod namespace;
mod objects;
mod tree;
mod volume;
mod window_io;
mod xattr;

#[path = "../../sdk/rust/spk.rs"]
mod spk;
#[path = "../../sdk/rust/fs.rs"]
mod wire;

use alloc::boxed::Box;
use commit::Device;
use core::{
    alloc::{GlobalAlloc, Layout},
    ffi::{c_char, c_int},
};
use format::{BLOCK_SIZE, Block, Error};
use namespace::{Fs, FsError, NewInode};
use objects::{Inode, Kind, Timestamp};

unsafe extern "C" {
    fn spk_fs_register(name: *const c_char, driver: *const wire::Driver) -> c_int;
    fn spk_fs_alloc(size: usize, align: usize) -> *mut u8;
    fn spk_fs_free(ptr: *mut u8, size: usize, align: usize);
    fn spk_fs_panic() -> !;
}

struct Heap;
unsafe impl GlobalAlloc for Heap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        unsafe { spk_fs_alloc(layout.size(), layout.align()) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { spk_fs_free(ptr, layout.size(), layout.align()) }
    }
}
#[global_allocator]
static HEAP: Heap = Heap;

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    unsafe { spk_fs_panic() }
}

struct Media(wire::BlockDevice);
impl Device for Media {
    fn blocks(&self) -> u64 {
        self.0.blocks
    }
    fn read(&self, at: u64, raw: &mut Block) -> Result<(), Error> {
        self.read_run(at, raw)
    }
    fn write(&self, at: u64, raw: &Block) -> Result<(), Error> {
        self.write_run(at, raw)
    }
    fn read_run(&self, at: u64, raw: &mut [u8]) -> Result<(), Error> {
        if !raw.len().is_multiple_of(BLOCK_SIZE) {
            return Err(Error::Invalid);
        }
        io(unsafe { (self.0.read)(self.0.context, at, raw.len() / BLOCK_SIZE, raw.as_mut_ptr()) })
    }
    fn write_run(&self, at: u64, raw: &[u8]) -> Result<(), Error> {
        if !raw.len().is_multiple_of(BLOCK_SIZE) {
            return Err(Error::Invalid);
        }
        io(unsafe { (self.0.write)(self.0.context, at, raw.len() / BLOCK_SIZE, raw.as_ptr()) })
    }
    fn flush(&self) -> Result<(), Error> {
        io(unsafe { (self.0.flush)(self.0.context) })
    }
}

fn io(status: i32) -> Result<(), Error> {
    match status {
        0 => Ok(()),
        -30 => Err(Error::ReadOnly),
        _ => Err(Error::Io),
    }
}

fn errno(error: FsError) -> i32 {
    match error {
        FsError::Disk(error) => match error {
            Error::Corrupt | Error::Io => -5,
            Error::Unsupported => -95,
            Error::ReadOnly => -30,
            Error::Invalid => -22,
            Error::Exhausted => -28,
        },
        FsError::NotFound => -2,
        FsError::Exists => -17,
        FsError::NotDirectory => -20,
        FsError::IsDirectory => -21,
        FsError::NotEmpty => -39,
        FsError::TooManyLinks => -31,
        FsError::NameTooLong => -36,
        FsError::NoData => -61,
        FsError::Range => -34,
        FsError::NoNextExtent => -6,
    }
}

fn timestamp(time: wire::Time) -> Timestamp {
    Timestamp {
        seconds: time.seconds,
        nanos: time.nanos,
    }
}
fn stat(node: Inode) -> wire::Stat {
    wire::Stat {
        ino: node.id,
        size: node.size,
        rdev: node.rdev,
        blocks: node.blocks,
        kind: node.kind as u32,
        mode: u32::from(node.mode),
        nlink: node.nlink,
        uid: node.uid,
        gid: node.gid,
        pad: 0,
        times: node.times.map(|stamp| wire::Time {
            seconds: stamp.seconds,
            nanos: stamp.nanos,
            pad: 0,
        }),
    }
}

struct Mount {
    fs: Fs<Media>,
    readonly: bool,
}

unsafe extern "C" fn mount(
    device: *const wire::BlockDevice,
    readonly: u32,
    out: *mut usize,
) -> i32 {
    if device.is_null() || out.is_null() {
        return -22;
    }
    let media = Media(unsafe { *device });
    let readonly = readonly != 0;
    let mut fs = match Fs::open(media, !readonly) {
        Ok(fs) => fs,
        Err(error) => return errno(error),
    };
    if !readonly {
        let result = (|| {
            for id in fs.orphan_ids()? {
                while !fs.reap(id)? {}
            }
            Ok(())
        })();
        if let Err(error) = result {
            return errno(error);
        }
    }
    unsafe {
        *out = Box::into_raw(Box::new(Mount { fs, readonly })) as usize;
    }
    0
}

unsafe extern "C" fn unmount(cookie: usize) {
    // The VFS explicitly syncs mounted filesystems. An already committed
    // transaction can also be recovered without an unmount checkpoint.
    drop(unsafe { Box::from_raw(cookie as *mut Mount) });
}

unsafe fn input<'a>(ptr: *const u8, len: usize) -> &'a [u8] {
    if len == 0 {
        &[]
    } else {
        unsafe { core::slice::from_raw_parts(ptr, len) }
    }
}

unsafe extern "C" fn dispatch(cookie: usize, opcode: u32, req: *mut wire::Request) -> i32 {
    let mounted = unsafe { &mut *(cookie as *mut Mount) };
    let req = unsafe { &mut *req };
    let name = unsafe { input(req.name, req.name_len) };
    let bytes = unsafe { input(req.input, req.input_len) };
    let now = timestamp(req.now);
    let readonly = mounted.readonly;
    let fs = &mut mounted.fs;
    let mut run = || -> Result<(), FsError> {
        match opcode {
            wire::STAT => req.stat = stat(fs.stat(req.inode)?),
            wire::LOOKUP => req.result = fs.lookup(req.inode, name)?.id,
            wire::LIST => {
                let emit = req.emit.ok_or(Error::Invalid)?;
                for (name, target) in fs.list(req.inode)? {
                    if unsafe {
                        emit(
                            req.emit_context,
                            name.as_ptr(),
                            name.len(),
                            target.ino,
                            target.kind as u32,
                        )
                    } != 0
                    {
                        return Err(Error::Io.into());
                    }
                }
            }
            wire::SEEK => req.result = fs.seek_extent(req.inode, req.offset, req.flags == 3)?,
            wire::READ => {
                let output = if req.output_len == 0 {
                    &mut []
                } else {
                    unsafe { core::slice::from_raw_parts_mut(req.output, req.output_len) }
                };
                req.result = fs.read(req.inode, req.offset, output)? as u64;
            }
            wire::WRITE => req.result = fs.write(req.inode, req.offset, bytes, now)? as u64,
            wire::CREATE => {
                let kind = Kind::parse(u8::try_from(req.kind).map_err(|_| Error::Invalid)?)?;
                req.result = fs
                    .create(
                        req.inode,
                        name,
                        NewInode {
                            kind,
                            mode: (req.mode & 0o7777) as u16,
                            uid: req.uid,
                            gid: req.gid,
                            rdev: req.other,
                            now,
                        },
                        (kind == Kind::Symlink).then_some(bytes),
                    )?
                    .id;
            }
            wire::UNLINK => req.result = fs.unlink(req.inode, name, req.flags != 0, now)?,
            wire::LINK => fs.link(req.inode, name, req.other, now)?,
            wire::RENAME => {
                req.result = fs
                    .rename(req.inode, name, req.other, bytes, req.flags != 0, now)?
                    .unwrap_or(0)
            }
            wire::SYNC => {
                if !readonly {
                    fs.checkpoint()?;
                }
            }
            wire::STATFS => {
                req.statfs = wire::StatFs {
                    magic: u64::from_le_bytes(format::MAGIC),
                    total: fs.blocks() - 1 - format::first_object_block(fs.blocks()),
                    free: fs.free_blocks()?,
                    names: directory::NAME_MAX as u64,
                }
            }
            wire::TRUNCATE => fs.truncate(req.inode, req.offset, now)?,
            wire::ATTRIBUTES => fs.attributes(req.inode, |node| {
                if req.flags & 1 != 0 {
                    node.mode = (req.mode & 0o7777) as u16;
                }
                if req.flags & 2 != 0 {
                    if req.uid != u32::MAX {
                        node.uid = req.uid;
                    }
                    if req.gid != u32::MAX {
                        node.gid = req.gid;
                    }
                }
                for i in 0..2 {
                    if req.flags & (4 << i) != 0 {
                        node.times[i] = timestamp(req.times[i]);
                    }
                }
                node.times[2] = now;
            })?,
            wire::GETXATTR | wire::LISTXATTR => {
                let data = if opcode == wire::GETXATTR {
                    fs.getxattr(req.inode, name)?
                } else {
                    let mut data = alloc::vec::Vec::new();
                    for key in fs.listxattr(req.inode)? {
                        data.extend_from_slice(&key);
                        data.push(0);
                    }
                    data
                };
                req.result = data.len() as u64;
                if req.output_len != 0 {
                    if req.output_len < data.len() {
                        return Err(FsError::Range);
                    }
                    let out =
                        unsafe { core::slice::from_raw_parts_mut(req.output, req.output_len) };
                    out[..data.len()].copy_from_slice(&data);
                }
            }
            wire::SETXATTR => fs.setxattr(req.inode, name, Some(bytes), req.flags, now)?,
            wire::REMOVEXATTR => fs.setxattr(req.inode, name, None, 0, now)?,
            wire::REAP => match fs.stat(req.inode) {
                Ok(node) if node.nlink == 0 => req.result = if fs.reap(req.inode)? { 1 } else { 2 },
                Ok(_) => req.result = 0,
                Err(FsError::NotFound) => req.result = 1,
                Err(error) => return Err(error),
            },
            _ => return Err(Error::Unsupported.into()),
        }
        Ok(())
    };
    run().map_or_else(errno, |()| 0)
}

static DRIVER: wire::Driver = wire::Driver {
    version: wire::VERSION,
    size: core::mem::size_of::<wire::Driver>(),
    mount,
    dispatch,
    unmount,
};

unsafe extern "C" fn init() -> c_int {
    unsafe { spk_fs_register(c"spfs".as_ptr(), &DRIVER) }
}

#[used]
#[unsafe(no_mangle)]
#[unsafe(link_section = ".spk_module")]
static __spk_module: spk::SpkModule = spk::SpkModule {
    magic: spk::SPK_MODULE_MAGIC,
    abi_version: spk::SPK_MODULE_ABI_VERSION,
    name: c"spfs".as_ptr(),
    version: c"1.0".as_ptr(),
    license: c"Apache-2.0".as_ptr(),
    vermagic: spk::VERMAGIC_C.as_ptr() as *const c_char,
    init: Some(init),
    exit: None,
};
