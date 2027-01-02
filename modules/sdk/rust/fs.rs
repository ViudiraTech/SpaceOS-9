//! Versioned C ABI for block-backed filesystem modules. All pointers are
//! borrowed for one call except the opaque mount cookie.

pub const VERSION: u32 = 2;
pub const STAT: u32 = 1;
pub const LOOKUP: u32 = 2;
pub const LIST: u32 = 3;
pub const READ: u32 = 4;
pub const WRITE: u32 = 5;
pub const CREATE: u32 = 6;
pub const UNLINK: u32 = 7;
pub const LINK: u32 = 8;
pub const RENAME: u32 = 9;
pub const SYNC: u32 = 10;
pub const STATFS: u32 = 11;
pub const TRUNCATE: u32 = 12;
pub const ATTRIBUTES: u32 = 13;
// Reap one bounded chunk; result 0 = linked, 1 = absent, 2 = more work.
pub const REAP: u32 = 14;
pub const GETXATTR: u32 = 15;
pub const SETXATTR: u32 = 16;
pub const LISTXATTR: u32 = 17;
pub const REMOVEXATTR: u32 = 18;
pub const SEEK: u32 = 19;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct BlockDevice {
    pub context: usize,
    pub blocks: u64,
    // Transfer `count` consecutive 4 KiB blocks in one request.
    pub read: unsafe extern "C" fn(usize, u64, usize, *mut u8) -> i32,
    pub write: unsafe extern "C" fn(usize, u64, usize, *const u8) -> i32,
    pub flush: unsafe extern "C" fn(usize) -> i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Time {
    pub seconds: i64,
    pub nanos: u32,
    pub pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Stat {
    pub ino: u64,
    pub size: u64,
    pub rdev: u64,
    pub blocks: u64,
    pub kind: u32,
    pub mode: u32,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub pad: u32,
    pub times: [Time; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct StatFs {
    pub magic: u64,
    pub total: u64,
    pub free: u64,
    pub names: u64,
}

pub type Emitter = unsafe extern "C" fn(usize, *const u8, usize, u64, u32) -> i32;

#[repr(C)]
pub struct Request {
    pub inode: u64,
    pub other: u64,
    pub offset: u64,
    pub flags: u32,
    pub mode: u32,
    pub kind: u32,
    pub uid: u32,
    pub gid: u32,
    pub now: Time,
    pub times: [Time; 2],
    pub name: *const u8,
    pub name_len: usize,
    pub input: *const u8,
    pub input_len: usize,
    pub output: *mut u8,
    pub output_len: usize,
    pub stat: Stat,
    pub statfs: StatFs,
    pub emit: Option<Emitter>,
    pub emit_context: usize,
    pub result: u64,
}

impl Request {
    pub fn new(inode: u64) -> Self {
        Self {
            inode,
            other: 0,
            offset: 0,
            flags: 0,
            mode: 0,
            kind: 0,
            uid: 0,
            gid: 0,
            now: Time::default(),
            times: [Time::default(); 2],
            name: core::ptr::null(),
            name_len: 0,
            input: core::ptr::null(),
            input_len: 0,
            output: core::ptr::null_mut(),
            output_len: 0,
            stat: Stat::default(),
            statfs: StatFs::default(),
            emit: None,
            emit_context: 0,
            result: 0,
        }
    }

    pub fn name(&mut self, value: &[u8]) {
        self.name = value.as_ptr();
        self.name_len = value.len();
    }
    pub fn input(&mut self, value: &[u8]) {
        self.input = value.as_ptr();
        self.input_len = value.len();
    }
    pub fn output(&mut self, value: &mut [u8]) {
        self.output = value.as_mut_ptr();
        self.output_len = value.len();
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Driver {
    pub version: u32,
    pub size: usize,
    pub mount: unsafe extern "C" fn(*const BlockDevice, u32, *mut usize) -> i32,
    pub dispatch: unsafe extern "C" fn(usize, u32, *mut Request) -> i32,
    pub unmount: unsafe extern "C" fn(usize),
}
