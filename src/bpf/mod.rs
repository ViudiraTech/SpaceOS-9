/*
 *
 *       src/bpf/mod.rs
 *       bpf(2): maps, cgroup programs and the bpf filesystem objects
 *       (kernel/bpf/syscall.c, kernel/bpf/inode.c)
 *
 *       2026/12/19 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! The `bpf(2)` system call for systemd's cgroup and LSM integration:
//! ARRAY, HASH, LPM_TRIE, ARRAY_OF_MAPS and HASH_OF_MAPS maps; CGROUP_SKB,
//! CGROUP_DEVICE and LSM (`lsm/file_open`) programs attached with
//! `BPF_PROG_ATTACH` or tracing links (`BPF_LINK_CREATE`/`RAW_TRACEPOINT_OPEN`);
//! BTF loading and kernel `/sys/kernel/btf/vmlinux`; pinning in bpffs; and
//! object/link/BTF queries. Programs run in a checked interpreter (`interp`)
//! after the verifier (`verifier`) accepted them.
//!
//! Access follows Linux with `kernel.unprivileged_bpf_disabled = 2`: every
//! command needs `CAP_SYS_ADMIN`. Attribute handling follows `__sys_bpf`:
//! bytes beyond `sizeof(union bpf_attr)` must be zero (`E2BIG`), and bytes
//! past the last field a command uses must be zero (`CHECK_ATTR`,
//! `EINVAL`). Commands this kernel does not implement fail with `EINVAL`.

pub mod alu;
pub mod btf;
pub mod cgroup;
pub mod ctx;
pub mod insn;
pub mod interp;
pub mod lsm;
pub mod map;
pub mod prog;
pub mod self_test;
mod sha256;
pub mod verifier;

use alloc::{string::String, sync::Arc, vec::Vec};

use crate::{
    sched::cap,
    user::uaccess,
    vfs::{
        self, FdEntry, Inode, InodeKind, OpenFile, Stat, VfsError, abi,
        cgroup::{CgroupDirInode, CgroupNode},
    },
};
use insn::{INSN_SIZE, Insn};
use map::{BpfMap, Errno, MapAttr};
use prog::BpfProg;

// Commands (`enum bpf_cmd`).
const BPF_MAP_CREATE: u32 = 0;
const BPF_MAP_LOOKUP_ELEM: u32 = 1;
const BPF_MAP_UPDATE_ELEM: u32 = 2;
const BPF_MAP_DELETE_ELEM: u32 = 3;
const BPF_MAP_GET_NEXT_KEY: u32 = 4;
const BPF_PROG_LOAD: u32 = 5;
const BPF_OBJ_PIN: u32 = 6;
const BPF_OBJ_GET: u32 = 7;
const BPF_PROG_ATTACH: u32 = 8;
const BPF_PROG_DETACH: u32 = 9;
const BPF_PROG_GET_NEXT_ID: u32 = 11;
const BPF_MAP_GET_NEXT_ID: u32 = 12;
const BPF_PROG_GET_FD_BY_ID: u32 = 13;
const BPF_MAP_GET_FD_BY_ID: u32 = 14;
const BPF_OBJ_GET_INFO_BY_FD: u32 = 15;
const BPF_PROG_QUERY: u32 = 16;
const BPF_RAW_TRACEPOINT_OPEN: u32 = 17;
const BPF_BTF_LOAD: u32 = 18;
const BPF_BTF_GET_FD_BY_ID: u32 = 19;
const BPF_MAP_FREEZE: u32 = 22;
const BPF_BTF_GET_NEXT_ID: u32 = 23;
const BPF_LINK_CREATE: u32 = 28;
const BPF_LINK_UPDATE: u32 = 29;
const BPF_LINK_GET_FD_BY_ID: u32 = 30;
const BPF_LINK_GET_NEXT_ID: u32 = 31;
const BPF_LINK_DETACH: u32 = 34;

/// `sizeof(union bpf_attr)` in the Linux 7.3 UAPI.
const ATTR_SIZE: usize = 168;
const PAGE_SIZE: usize = 4096;
const BPF_OBJ_NAME_LEN: usize = 16;

// End offsets of the last field each command reads (`*_LAST_FIELD`).
const MAP_CREATE_END: usize = 72; // map_extra
const MAP_ELEM_END: usize = 32; // flags
const MAP_DELETE_END: usize = 16; // key
const MAP_NEXT_KEY_END: usize = 24; // next_key
const PROG_LOAD_END: usize = 140; // core_relo_rec_size
const OBJ_END: usize = 20; // path_fd
const ATTACH_END: usize = 32; // expected_revision
const QUERY_END: usize = 64; // query.revision
const INFO_END: usize = 16; // info.info
const NEXT_ID_END: usize = 8; // next_id
const PROG_FD_BY_ID_END: usize = 4; // prog_id
const MAP_FD_BY_ID_END: usize = 12; // open_flags
const RAW_TP_END: usize = 24; // raw_tracepoint.cookie
const BTF_LOAD_END: usize = 28; // btf_log_level
const BTF_FD_BY_ID_END: usize = 4; // btf_id
const LINK_CREATE_END: usize = 64; // link_create.uprobe_multi.path_fd
const LINK_UPDATE_END: usize = 16; // link_update.old_prog_fd
const LINK_FD_BY_ID_END: usize = 4; // link_id
const LINK_DETACH_END: usize = 4; // link_detach.link_fd

// `file_flags` / `open_flags`.
const BPF_F_PATH_FD: u32 = 1 << 14;
const BPF_OBJ_FLAG_MASK: u32 = map::BPF_F_RDONLY | map::BPF_F_WRONLY;
const BPF_F_QUERY_EFFECTIVE: u32 = 1;

// `prog_flags` this kernel accepts. The alignment flags select strict or
// relaxed alignment checking; the test flags only tune Linux's verifier
// internals and do not change what a program does.
const BPF_F_STRICT_ALIGNMENT: u32 = 1 << 0;
const BPF_F_ANY_ALIGNMENT: u32 = 1 << 1;
const BPF_F_TEST_RND_HI32: u32 = 1 << 2;
const BPF_F_TEST_STATE_FREQ: u32 = 1 << 3;
const PROG_FLAGS: u32 =
    BPF_F_STRICT_ALIGNMENT | BPF_F_ANY_ALIGNMENT | BPF_F_TEST_RND_HI32 | BPF_F_TEST_STATE_FREQ;

// Verifier log levels.
const BPF_LOG_LEVEL: u32 = 3;
const BPF_LOG_STATS: u32 = 4;
const BPF_LOG_FIXED: u32 = 8;
const BPF_LOG_MASK: u32 = BPF_LOG_LEVEL | BPF_LOG_STATS | BPF_LOG_FIXED;

/// One copied `union bpf_attr`.
struct Attr {
    bytes: [u8; ATTR_SIZE],
}

impl Attr {
    fn u32(&self, off: usize) -> u32 {
        u32::from_le_bytes(self.bytes[off..off + 4].try_into().unwrap())
    }
    fn i32(&self, off: usize) -> i32 {
        self.u32(off) as i32
    }
    fn u64(&self, off: usize) -> u64 {
        u64::from_le_bytes(self.bytes[off..off + 8].try_into().unwrap())
    }
    /// `CHECK_ATTR`: everything after the command's last field is zero.
    fn check(&self, end: usize) -> Result<(), Errno> {
        if self.bytes[end..].iter().any(|&b| b != 0) {
            Err(abi::EINVAL)
        } else {
            Ok(())
        }
    }
}

fn verr(error: VfsError) -> Errno {
    -error.to_errno()
}

/// `bpf(cmd, uattr, size)`.
pub fn sys_bpf(cmd: u32, uattr: u64, size: u32) -> i64 {
    match dispatch(cmd, uattr, size) {
        Ok(value) => value,
        Err(errno) => -errno,
    }
}

fn dispatch(cmd: u32, uattr: u64, size: u32) -> Result<i64, Errno> {
    // unprivileged_bpf_disabled = 2: only CAP_SYS_ADMIN may use bpf(2).
    if !cap::current_capable(cap::CAP_SYS_ADMIN) {
        return Err(abi::EPERM);
    }
    let size = size as usize;
    // bpf_check_uarg_tail_zero().
    if size > PAGE_SIZE {
        return Err(abi::E2BIG);
    }
    if size > ATTR_SIZE {
        let tail = uaccess::read_vec(
            uattr.checked_add(ATTR_SIZE as u64).ok_or(abi::EFAULT)?,
            size - ATTR_SIZE,
            PAGE_SIZE,
        )
        .map_err(verr)?;
        if tail.iter().any(|&b| b != 0) {
            return Err(abi::E2BIG);
        }
    }
    let copied = size.min(ATTR_SIZE);
    let mut attr = Attr {
        bytes: [0; ATTR_SIZE],
    };
    uaccess::read(uattr, &mut attr.bytes[..copied]).map_err(verr)?;
    match cmd {
        BPF_MAP_CREATE => map_create(&attr),
        BPF_MAP_LOOKUP_ELEM => map_lookup(&attr),
        BPF_MAP_UPDATE_ELEM => map_update(&attr),
        BPF_MAP_DELETE_ELEM => map_delete(&attr),
        BPF_MAP_GET_NEXT_KEY => map_next_key(&attr),
        BPF_MAP_FREEZE => {
            attr.check(4)?;
            let (map, file) = map_from_fd(attr.i32(0))?;
            writable(&file)?;
            let mut frozen = map.frozen.lock();
            if *frozen {
                return Err(abi::EPERM);
            }
            *frozen = true;
            Ok(0)
        }
        BPF_PROG_LOAD => prog_load(&attr, uattr),
        BPF_OBJ_PIN => obj_pin(&attr),
        BPF_OBJ_GET => obj_get(&attr),
        BPF_PROG_ATTACH => prog_attach(&attr),
        BPF_PROG_DETACH => prog_detach(&attr),
        BPF_PROG_GET_NEXT_ID | BPF_MAP_GET_NEXT_ID | BPF_BTF_GET_NEXT_ID | BPF_LINK_GET_NEXT_ID => {
            get_next_id(&attr, uattr, cmd)
        }
        BPF_PROG_GET_FD_BY_ID => prog_fd_by_id(&attr),
        BPF_MAP_GET_FD_BY_ID => map_fd_by_id(&attr),
        BPF_BTF_GET_FD_BY_ID => btf_fd_by_id(&attr),
        BPF_LINK_GET_FD_BY_ID => link_fd_by_id(&attr),
        BPF_OBJ_GET_INFO_BY_FD => obj_info(&attr, uattr),
        BPF_PROG_QUERY => prog_query(&attr, uattr, copied),
        BPF_RAW_TRACEPOINT_OPEN => raw_tracepoint_open(&attr),
        BPF_BTF_LOAD => btf_load(&attr),
        BPF_LINK_CREATE => link_create(&attr),
        BPF_LINK_UPDATE => link_update(&attr),
        BPF_LINK_DETACH => link_detach(&attr),
        _ => Err(abi::EINVAL),
    }
}

// ---- object files ---------------------------------------------------------

/// The file behind a map fd (`anon_inode:bpf-map`).
pub struct MapFile {
    ino: u64,
    pub map: Arc<BpfMap>,
}

/// The file behind a program fd (`anon_inode:bpf-prog`).
pub struct ProgFile {
    ino: u64,
    pub prog: Arc<BpfProg>,
}

/// The file behind a BTF fd (`anon_inode:bpf-btf`).
pub struct BtfFile {
    ino: u64,
    pub btf: Arc<btf::BpfBtf>,
}

/// The file behind a tracing/LSM link fd (`anon_inode:bpf-link`).
pub struct LinkFile {
    ino: u64,
    pub link: Arc<lsm::BpfLink>,
}

impl Inode for BtfFile {
    fn metadata(&self) -> Result<Stat, VfsError> {
        Ok(Stat::simple(self.ino, InodeKind::Regular, 0o600, 0))
    }
}

impl Inode for LinkFile {
    fn metadata(&self) -> Result<Stat, VfsError> {
        Ok(Stat::simple(self.ino, InodeKind::Regular, 0o600, 0))
    }
}

impl Inode for MapFile {
    fn metadata(&self) -> Result<Stat, VfsError> {
        Ok(Stat::simple(self.ino, InodeKind::Regular, 0o600, 0))
    }
}

impl Inode for ProgFile {
    fn metadata(&self) -> Result<Stat, VfsError> {
        Ok(Stat::simple(self.ino, InodeKind::Regular, 0o600, 0))
    }
}

#[derive(Clone)]
enum Object {
    Map(Arc<BpfMap>),
    Prog(Arc<BpfProg>),
}

/// A pinned object in bpffs (`bpf_mkprog`/`bpf_mkmap`): a 0600 regular
/// file that keeps the object alive while it exists. Opening it fails with
/// `EIO` (`bpffs_obj_open`); `BPF_OBJ_GET` turns it back into an fd.
struct PinInode {
    object: Object,
    stat: crate::sync::SpinLock<Stat>,
}

impl Inode for PinInode {
    fn metadata(&self) -> Result<Stat, VfsError> {
        Ok(*self.stat.lock())
    }
    fn open(&self, _flags: u32) -> Result<Option<Arc<dyn Inode>>, VfsError> {
        Err(VfsError::IoError)
    }
    fn chmod(&self, mode: u32) -> Result<(), VfsError> {
        self.stat.lock().mode = mode & 0o7777;
        Ok(())
    }
    fn chown(&self, uid: u32, gid: u32) -> Result<(), VfsError> {
        let mut stat = self.stat.lock();
        stat.uid = uid;
        stat.gid = gid;
        Ok(())
    }
}

fn downcast<T: Send + Sync + 'static>(inode: &Arc<dyn Inode>) -> Option<Arc<T>> {
    let any: Arc<dyn core::any::Any + Send + Sync> = inode.clone();
    any.downcast::<T>().ok()
}

fn open_file(fd: i32) -> Result<Arc<OpenFile>, Errno> {
    if fd < 0 {
        return Err(abi::EBADF);
    }
    vfs::current_fd_table()
        .lock()
        .get(fd as usize)
        .map(|entry| entry.file)
        .ok_or(abi::EBADF)
}

fn install(inode: Arc<dyn Inode>, name: &str, flags: u32) -> Result<i64, Errno> {
    let file = Arc::new(OpenFile::new(inode, String::from(name), flags));
    let fd = vfs::current_fd_table()
        .lock()
        .alloc_fd(
            0,
            FdEntry {
                file,
                cloexec: true,
            },
        )
        .map_err(verr)?;
    Ok(fd as i64)
}

fn map_fd_install(map: Arc<BpfMap>, f_flags: u32) -> Result<i64, Errno> {
    let file = Arc::new(MapFile {
        ino: vfs::tree::ino(),
        map,
    });
    install(file, "anon_inode:bpf-map", f_flags)
}

fn prog_fd_install(prog: Arc<BpfProg>) -> Result<i64, Errno> {
    let file = Arc::new(ProgFile {
        ino: vfs::tree::ino(),
        prog,
    });
    install(file, "anon_inode:bpf-prog", abi::O_RDWR)
}

fn btf_fd_install(btf: Arc<btf::BpfBtf>) -> Result<i64, Errno> {
    let file = Arc::new(BtfFile {
        ino: vfs::tree::ino(),
        btf,
    });
    install(file, "anon_inode:bpf-btf", abi::O_RDWR)
}

fn link_fd_install(link: Arc<lsm::BpfLink>) -> Result<i64, Errno> {
    let file = Arc::new(LinkFile {
        ino: vfs::tree::ino(),
        link,
    });
    install(file, "anon_inode:bpf-link", abi::O_RDWR)
}

fn link_from_fd(fd: i32) -> Result<Arc<lsm::BpfLink>, Errno> {
    let file = open_file(fd)?;
    downcast::<LinkFile>(&file.inode)
        .map(|f| f.link.clone())
        .ok_or(abi::EINVAL)
}

fn btf_from_fd(fd: i32) -> Result<Arc<btf::BpfBtf>, Errno> {
    let file = open_file(fd)?;
    downcast::<BtfFile>(&file.inode)
        .map(|f| f.btf.clone())
        .ok_or(abi::EINVAL)
}

/// `bpf_get_file_flag`.
fn file_flag(flags: u32) -> Result<u32, Errno> {
    if flags & map::BPF_F_RDONLY != 0 && flags & map::BPF_F_WRONLY != 0 {
        return Err(abi::EINVAL);
    }
    Ok(if flags & map::BPF_F_RDONLY != 0 {
        abi::O_RDONLY
    } else if flags & map::BPF_F_WRONLY != 0 {
        abi::O_WRONLY
    } else {
        abi::O_RDWR
    })
}

/// `__bpf_map_get`: `EBADF` for a bad fd, `EINVAL` for another file.
fn map_from_fd(fd: i32) -> Result<(Arc<BpfMap>, Arc<OpenFile>), Errno> {
    let file = open_file(fd)?;
    let map = downcast::<MapFile>(&file.inode)
        .ok_or(abi::EINVAL)?
        .map
        .clone();
    Ok((map, file))
}

pub(crate) fn socket_filter(fd: i32) -> Result<Arc<BpfProg>, VfsError> {
    prog_from_fd(fd, Some(ctx::BPF_PROG_TYPE_SOCKET_FILTER)).map_err(|e| {
        if e == abi::EBADF {
            VfsError::BadFileDescriptor
        } else {
            VfsError::InvalidArgument
        }
    })
}

/// `bpf_prog_get_type`.
fn prog_from_fd(fd: i32, prog_type: Option<u32>) -> Result<Arc<BpfProg>, Errno> {
    let file = open_file(fd)?;
    let prog = downcast::<ProgFile>(&file.inode)
        .ok_or(abi::EINVAL)?
        .prog
        .clone();
    if prog_type.is_some_and(|t| t != prog.prog_type) {
        return Err(abi::EINVAL);
    }
    Ok(prog)
}

/// `cgroup_get_from_fd`: a directory fd on the cgroup2 hierarchy.
fn cgroup_from_fd(fd: i32) -> Result<Arc<CgroupNode>, Errno> {
    let file = open_file(fd)?;
    let dir = downcast::<CgroupDirInode>(&file.inode).ok_or(abi::EBADF)?;
    let node = dir.node();
    if node.bpf.is_dead() {
        return Err(abi::ENOENT);
    }
    Ok(node)
}

/// `bpf_obj_name_cpy`: NUL-terminated, alphanumerics, `_` and `.`.
fn obj_name(bytes: &[u8]) -> Result<[u8; BPF_OBJ_NAME_LEN], Errno> {
    let mut name = [0u8; BPF_OBJ_NAME_LEN];
    let end = bytes.iter().position(|&b| b == 0).ok_or(abi::EINVAL)?;
    for (i, &b) in bytes[..end].iter().enumerate() {
        if !(b.is_ascii_alphanumeric() || b == b'_' || b == b'.') {
            return Err(abi::EINVAL);
        }
        name[i] = b;
    }
    Ok(name)
}

// ---- maps -------------------------------------------------------------------

fn map_create(attr: &Attr) -> Result<i64, Errno> {
    attr.check(MAP_CREATE_END)?;
    let map_type = attr.u32(0);
    let map_flags = attr.u32(16);
    // Offloaded maps need a device with BPF offload.
    if attr.u32(44) != 0 {
        return Err(abi::EINVAL);
    }
    if attr.u32(60) != 0 {
        return Err(abi::EINVAL);
    }
    let btf_fd = attr.u32(48);
    let btf_key_type_id = attr.u32(52);
    let btf_value_type_id = attr.u32(56);
    let btf = if btf_key_type_id != 0 || btf_value_type_id != 0 {
        let btf_obj = btf_from_fd(btf_fd as i32)?;
        if btf_obj.id == btf::VMLINUX_BTF_ID {
            return Err(abi::EACCES);
        }
        if (btf_key_type_id != 0 && btf_obj.type_size(btf_key_type_id) != Some(attr.u32(4)))
            || (btf_value_type_id != 0
                && (btf_obj.type_size(btf_value_type_id) != Some(attr.u32(8))
                    || matches!(
                        map_type,
                        map::BPF_MAP_TYPE_ARRAY_OF_MAPS | map::BPF_MAP_TYPE_HASH_OF_MAPS
                    )))
        {
            return Err(abi::EINVAL);
        }
        Some(btf_obj)
    } else {
        None
    };
    // map_extra is only meaningful for bloom filters and arenas.
    if attr.u64(64) != 0 {
        return Err(abi::EINVAL);
    }
    let f_flags = file_flag(map_flags)?;
    let name = obj_name(&attr.bytes[28..44])?;
    let map_attr = MapAttr {
        map_type,
        key_size: attr.u32(4),
        value_size: attr.u32(8),
        max_entries: attr.u32(12),
        map_flags,
        numa_node: attr.i32(24),
        name,
    };
    let map = if matches!(
        map_type,
        map::BPF_MAP_TYPE_HASH_OF_MAPS | map::BPF_MAP_TYPE_ARRAY_OF_MAPS
    ) {
        let inner = map_from_fd(attr.i32(20))?.0;
        BpfMap::create_with_inner(map_attr, &inner)?
    } else {
        BpfMap::create(map_attr)?
    };
    if let Some(obj) = btf {
        map.set_btf_ids(obj.id, btf_key_type_id, btf_value_type_id);
        *map.btf.lock() = Some(obj);
    }
    prog::register_map(&map);
    map_fd_install(map, f_flags)
}

fn readable(file: &OpenFile) -> Result<(), Errno> {
    if file.can_read() {
        Ok(())
    } else {
        Err(abi::EPERM)
    }
}

fn writable(file: &OpenFile) -> Result<(), Errno> {
    if file.can_write() {
        Ok(())
    } else {
        Err(abi::EPERM)
    }
}

fn map_lookup(attr: &Attr) -> Result<i64, Errno> {
    attr.check(MAP_ELEM_END)?;
    let flags = attr.u64(24);
    // BPF_F_LOCK needs a bpf_spin_lock in the value, which needs BTF.
    if flags != 0 {
        return Err(abi::EINVAL);
    }
    let (map, file) = map_from_fd(attr.i32(0))?;
    readable(&file)?;
    let key = uaccess::read_vec(attr.u64(8), map.key_size(), map.key_size()).map_err(verr)?;
    if map.is_map_of_maps() {
        let inner = map.lookup_inner(&key).ok_or(abi::ENOENT)?;
        uaccess::write(attr.u64(16), &inner.id.to_le_bytes()).map_err(verr)?;
        return Ok(0);
    }
    let value = map.lookup(&key).ok_or(abi::ENOENT)?;
    uaccess::write(attr.u64(16), &value.to_vec()).map_err(verr)?;
    Ok(0)
}

fn map_update(attr: &Attr) -> Result<i64, Errno> {
    attr.check(MAP_ELEM_END)?;
    let (map, file) = map_from_fd(attr.i32(0))?;
    writable(&file)?;
    let key = uaccess::read_vec(attr.u64(8), map.key_size(), map.key_size()).map_err(verr)?;
    let value =
        uaccess::read_vec(attr.u64(16), map.value_size(), map.value_size()).map_err(verr)?;
    let inner = if map.is_map_of_maps() {
        if map.attr.map_type == map::BPF_MAP_TYPE_ARRAY_OF_MAPS {
            if attr.u64(24) != map::BPF_ANY {
                return Err(abi::EINVAL);
            }
            if get32(&key, 0) >= map.attr.max_entries {
                return Err(abi::E2BIG);
            }
        }
        Some(map_from_fd(get32(&value, 0) as i32)?.0)
    } else {
        None
    };
    let frozen = map.frozen.lock();
    if *frozen {
        return Err(abi::EPERM);
    }
    if let Some(inner) = inner {
        map.update_inner(&key, inner, attr.u64(24))?;
        return Ok(0);
    }
    map.update(&key, &value, attr.u64(24))?;
    Ok(0)
}

fn map_delete(attr: &Attr) -> Result<i64, Errno> {
    attr.check(MAP_DELETE_END)?;
    let (map, file) = map_from_fd(attr.i32(0))?;
    writable(&file)?;
    let key = uaccess::read_vec(attr.u64(8), map.key_size(), map.key_size()).map_err(verr)?;
    let frozen = map.frozen.lock();
    if *frozen {
        return Err(abi::EPERM);
    }
    map.delete(&key)?;
    Ok(0)
}

fn map_next_key(attr: &Attr) -> Result<i64, Errno> {
    attr.check(MAP_NEXT_KEY_END)?;
    let (map, file) = map_from_fd(attr.i32(0))?;
    readable(&file)?;
    let key = match attr.u64(8) {
        0 => None,
        pointer => Some(uaccess::read_vec(pointer, map.key_size(), map.key_size()).map_err(verr)?),
    };
    let next = map.next_key(key.as_deref())?;
    uaccess::write(attr.u64(16), &next).map_err(verr)?;
    Ok(0)
}

// ---- programs -------------------------------------------------------------

/// `license_is_gpl_compatible`.
fn gpl_compatible(license: &str) -> bool {
    matches!(
        license,
        "GPL"
            | "GPL v2"
            | "GPL and additional rights"
            | "Dual BSD/GPL"
            | "Dual MIT/GPL"
            | "Dual MPL/GPL"
    )
}

/// Copy the verifier log to user space (`bpf_vlog_finalize`): rotating by
/// default (the tail is kept), `BPF_LOG_FIXED` keeps the head. A log that
/// did not fit returns `ENOSPC`.
fn finalize_log(log: &verifier::Log, buffer: u64, size: u32) -> Result<(), Errno> {
    if log.level == 0 || buffer == 0 || size == 0 {
        return Ok(());
    }
    let text = log.text.as_bytes();
    let room = size as usize - 1;
    let (kept, truncated) = if text.len() <= room {
        (text, false)
    } else if log.level & BPF_LOG_FIXED != 0 {
        (&text[..room], true)
    } else {
        (&text[text.len() - room..], true)
    };
    let mut out = Vec::with_capacity(kept.len() + 1);
    out.extend_from_slice(kept);
    out.push(0);
    uaccess::write(buffer, &out).map_err(verr)?;
    if truncated { Err(abi::ENOSPC) } else { Ok(()) }
}

/// Linux check_btf.c accepts aligned, zero-extended records. Store only
/// the known prefix and advertise its length on a non-zero extension.
fn debug_records(
    attr: &Attr,
    uattr: u64,
    offset: usize,
    known: usize,
    insns: &[Insn],
    btf: &btf::BpfBtf,
) -> Result<Vec<u8>, Errno> {
    let count = attr.u32(offset + 12) as usize;
    if count == 0 {
        return Ok(Vec::new());
    }
    let stride = attr.u32(offset) as usize;
    if !(known..=252).contains(&stride)
        || stride % 4 != 0
        || count > insns.len()
        || (known == 8 && count != 1)
    {
        return Err(abi::EINVAL);
    }
    let addr = attr.u64(offset + 4);
    let mut packed = Vec::new();
    packed
        .try_reserve_exact(known * count)
        .map_err(|_| abi::ENOMEM)?;
    let mut prev = 0;
    for i in 0..count {
        let mut buf = [0u8; 252];
        let ptr = addr.checked_add((stride * i) as u64).ok_or(abi::EFAULT)?;
        uaccess::read(ptr, &mut buf[..stride]).map_err(verr)?;
        if buf[known..stride].iter().any(|&b| b != 0) {
            uaccess::write_value(uattr + offset as u64, &(known as u32)).map_err(verr)?;
            return Err(abi::E2BIG);
        }
        let pc = get32(&buf, 0) as usize;
        if (i == 0 && pc != 0) || (i != 0 && pc <= prev) || pc >= insns.len() || insns[pc].code == 0
        {
            return Err(abi::EINVAL);
        }
        if known == 8 {
            if !btf.is_func(get32(&buf, 4)) {
                return Err(abi::EINVAL);
            }
        } else if !btf.string_offset_valid(get32(&buf, 4))
            || !btf.string_offset_valid(get32(&buf, 8))
        {
            return Err(abi::EINVAL);
        }
        prev = pc;
        packed.extend_from_slice(&buf[..known]);
    }
    Ok(packed)
}

fn prog_load(attr: &Attr, uattr: u64) -> Result<i64, Errno> {
    attr.check(PROG_LOAD_END)?;
    let prog_type = attr.u32(0);
    let insn_cnt = attr.u32(4) as usize;
    let prog_flags = attr.u32(44);
    let expected_attach_type = attr.u32(68);
    if prog_flags & !PROG_FLAGS != 0 {
        return Err(abi::EINVAL);
    }
    if insn_cnt == 0 || insn_cnt > verifier::INSN_LIMIT {
        return Err(abi::E2BIG);
    }
    // Device offload (prog_ifindex) is not available.
    if attr.u32(64) != 0 {
        return Err(abi::EINVAL);
    }
    // bpf_prog_load_check_attach().
    if prog_type == ctx::BPF_PROG_TYPE_CGROUP_SKB
        && !matches!(
            expected_attach_type,
            ctx::BPF_CGROUP_INET_INGRESS | ctx::BPF_CGROUP_INET_EGRESS
        )
    {
        return Err(abi::EINVAL);
    }
    let attach_btf_id = attr.u32(108);
    if prog_type == ctx::BPF_PROG_TYPE_LSM
        && (expected_attach_type != ctx::BPF_LSM_MAC
            || attach_btf_id != btf::BTF_ID_LSM_FILE_OPEN
            || attr.u32(112) != 0)
    {
        return Err(abi::EINVAL);
    }
    let raw =
        uaccess::read_vec(attr.u64(8), insn_cnt * INSN_SIZE, insn_cnt * INSN_SIZE).map_err(verr)?;
    let mut insns: Vec<Insn> = raw.chunks_exact(INSN_SIZE).map(Insn::decode).collect();
    let (btf, func_info, line_info) = if attr.u32(88) != 0 || attr.u32(104) != 0 {
        let btf = btf_from_fd(attr.i32(72))?;
        if btf.id == btf::VMLINUX_BTF_ID {
            return Err(abi::EACCES);
        }
        let func = debug_records(attr, uattr, 76, 8, &insns, &btf)?;
        let line = debug_records(attr, uattr, 92, 16, &insns, &btf)?;
        (Some(btf), func, line)
    } else {
        (None, Vec::new(), Vec::new())
    };
    let license = uaccess::string(attr.u64(16), 128).map_err(verr)?;
    if prog_type == ctx::BPF_PROG_TYPE_LSM && !gpl_compatible(&license) {
        return Err(abi::EINVAL);
    }
    let name = obj_name(&attr.bytes[48..64])?;
    if !verifier::prog_type_supported(prog_type) {
        return Err(abi::EINVAL);
    }
    // bpf_verifier_log_attr_valid().
    let log_level = attr.u32(24);
    let log_size = attr.u32(28);
    let log_buf = attr.u64(32);
    if (log_buf != 0) != (log_size != 0)
        || (log_buf != 0 && log_level == 0)
        || log_level & !BPF_LOG_MASK != 0
        || log_size > u32::MAX >> 2
    {
        return Err(abi::EINVAL);
    }
    let mut log = verifier::Log::new(if log_buf != 0 { log_level } else { 0 });
    let digest = verifier::prog_digest(&insns);
    let result = verifier::verify(
        &mut insns,
        prog_type,
        expected_attach_type,
        prog_flags & BPF_F_STRICT_ALIGNMENT != 0,
        &mut log,
        |fd| map_from_fd(fd).map(|(map, _)| map),
    );
    let log_status = finalize_log(&log, log_buf, log_size);
    let verified = result?;
    log_status?;
    let uid = crate::sched::current()
        .map(|task| task.credentials().uid)
        .unwrap_or(0);
    let prog = BpfProg::register(BpfProg {
        id: 0,
        prog_type,
        expected_attach_type,
        enforce_expected_attach_type: verified.enforce_expected_attach_type,
        insns,
        maps: verified.maps,
        digest,
        name,
        load_time: crate::time::uptime_nanos(),
        uid,
        gpl_compatible: gpl_compatible(&license),
        verified_insns: verified.processed,
        btf,
        attach_btf_id,
        func_info,
        line_info,
    });
    prog_fd_install(prog)
}

// ---- bpffs ----------------------------------------------------------------

fn obj_path(attr: &Attr) -> Result<String, Errno> {
    let file_flags = attr.u32(12);
    let path_fd = if file_flags & BPF_F_PATH_FD != 0 {
        attr.i32(16)
    } else {
        if attr.u32(16) != 0 {
            return Err(abi::EINVAL);
        }
        abi::AT_FDCWD
    };
    let path = uaccess::string(attr.u64(0), 4096).map_err(verr)?;
    if path.is_empty() {
        return Err(abi::ENOENT);
    }
    vfs::resolve_at_path(&vfs::current_fd_table().lock(), path_fd, &path).map_err(verr)
}

fn obj_pin(attr: &Attr) -> Result<i64, Errno> {
    attr.check(OBJ_END)?;
    if attr.u32(12) & !BPF_F_PATH_FD != 0 {
        return Err(abi::EINVAL);
    }
    // bpf_fd_probe_obj(): a map or a program fd.
    let file = open_file(attr.i32(8))?;
    let object = if let Some(map) = downcast::<MapFile>(&file.inode) {
        Object::Map(map.map.clone())
    } else if let Some(prog) = downcast::<ProgFile>(&file.inode) {
        Object::Prog(prog.prog.clone())
    } else {
        return Err(abi::EINVAL);
    };
    let path = obj_path(attr)?;
    let (uid, gid) = crate::sched::current()
        .map(|task| {
            let creds = task.credentials();
            (creds.fsuid, creds.fsgid)
        })
        .unwrap_or((0, 0));
    let mut stat = Stat::simple(
        vfs::tree::ino(),
        InodeKind::Regular,
        0o600 & !vfs::current_umask(),
        0,
    );
    stat.uid = uid;
    stat.gid = gid;
    let pin = Arc::new(PinInode {
        object,
        stat: crate::sync::SpinLock::new(stat),
    });
    vfs::bpf_mkobj_abs(&path, pin).map_err(verr)?;
    Ok(0)
}

fn obj_get(attr: &Attr) -> Result<i64, Errno> {
    attr.check(OBJ_END)?;
    let file_flags = attr.u32(12);
    if attr.u32(8) != 0 || file_flags & !(BPF_OBJ_FLAG_MASK | BPF_F_PATH_FD) != 0 {
        return Err(abi::EINVAL);
    }
    let f_flags = file_flag(file_flags)?;
    let path = obj_path(attr)?;
    let (inode, _) = vfs::lookup_abs(&path, true).map_err(verr)?;
    // bpf_inode_type(): anything but a pinned object is EACCES.
    let pin = downcast::<PinInode>(&inode).ok_or(abi::EACCES)?;
    match &pin.object {
        Object::Map(map) => map_fd_install(map.clone(), f_flags),
        Object::Prog(prog) => prog_fd_install(prog.clone()),
    }
}

// ---- cgroup attachment ------------------------------------------------------

fn prog_attach(attr: &Attr) -> Result<i64, Errno> {
    attr.check(ATTACH_END)?;
    let attach_type = attr.u32(8);
    let flags = attr.u32(12);
    let prog_type = ctx::attach_prog_type(attach_type).ok_or(abi::EINVAL)?;
    if flags & !(cgroup::BPF_F_ALLOW_OVERRIDE | cgroup::BPF_F_ALLOW_MULTI | cgroup::BPF_F_REPLACE)
        != 0
    {
        return Err(abi::EINVAL);
    }
    // relative_fd anchors BPF_F_BEFORE/AFTER placement, not supported.
    if attr.u32(20) != 0 {
        return Err(abi::EINVAL);
    }
    let prog = prog_from_fd(attr.i32(4), Some(prog_type))?;
    // bpf_prog_attach_check_attach_type().
    if prog.enforce_expected_attach_type && prog.expected_attach_type != attach_type {
        return Err(abi::EINVAL);
    }
    let cg = cgroup_from_fd(attr.i32(0))?;
    let replace = if flags & cgroup::BPF_F_ALLOW_MULTI != 0 && flags & cgroup::BPF_F_REPLACE != 0 {
        Some(prog_from_fd(attr.i32(16), Some(prog_type))?)
    } else {
        None
    };
    cgroup::attach(&cg, prog, replace, attach_type, flags, attr.u64(24))?;
    Ok(0)
}

fn prog_detach(attr: &Attr) -> Result<i64, Errno> {
    attr.check(ATTACH_END)?;
    let attach_type = attr.u32(8);
    let prog_type = ctx::attach_prog_type(attach_type).ok_or(abi::EINVAL)?;
    if attr.u32(12) != 0 || attr.u32(20) != 0 {
        return Err(abi::EINVAL);
    }
    let cg = cgroup_from_fd(attr.i32(0))?;
    let prog = prog_from_fd(attr.i32(4), Some(prog_type)).ok();
    cgroup::detach(&cg, prog, attach_type, attr.u64(24))?;
    Ok(0)
}

fn prog_query(attr: &Attr, uattr: u64, size: usize) -> Result<i64, Errno> {
    attr.check(QUERY_END)?;
    let query_flags = attr.u32(8);
    if query_flags & !BPF_F_QUERY_EFFECTIVE != 0 {
        return Err(abi::EINVAL);
    }
    let effective = query_flags & BPF_F_QUERY_EFFECTIVE != 0;
    let prog_ids = attr.u64(16);
    let prog_cnt = attr.u32(24) as usize;
    let prog_attach_flags = attr.u64(32);
    if effective && prog_attach_flags != 0 {
        return Err(abi::EINVAL);
    }
    let cg = cgroup_from_fd(attr.i32(0))?;
    let result = cgroup::query(&cg, attr.u32(4), effective)?;
    let total = result.prog_ids.len();
    uaccess::write_value(uattr + 12, &result.attach_flags).map_err(verr)?;
    uaccess::write_value(uattr + 24, &(total as u32)).map_err(verr)?;
    if size >= QUERY_END {
        uaccess::write_value(uattr + 56, &result.revision).map_err(verr)?;
    }
    if prog_cnt == 0 || prog_ids == 0 || total == 0 {
        return Ok(0);
    }
    let count = total.min(prog_cnt);
    for (i, id) in result.prog_ids.iter().take(count).enumerate() {
        uaccess::write_value(prog_ids + 4 * i as u64, id).map_err(verr)?;
        if prog_attach_flags != 0 {
            uaccess::write_value(prog_attach_flags + 4 * i as u64, &result.prog_flags[i])
                .map_err(verr)?;
        }
    }
    if prog_cnt < total {
        return Err(abi::ENOSPC);
    }
    Ok(0)
}

// ---- ids and info -----------------------------------------------------------

fn get_next_id(attr: &Attr, uattr: u64, cmd: u32) -> Result<i64, Errno> {
    attr.check(NEXT_ID_END)?;
    let start = attr.u32(0);
    if start >= i32::MAX as u32 {
        return Err(abi::EINVAL);
    }
    let next = match cmd {
        BPF_PROG_GET_NEXT_ID => prog::next_prog_id(start),
        BPF_MAP_GET_NEXT_ID => prog::next_map_id(start),
        BPF_BTF_GET_NEXT_ID => btf::next_btf_id(start),
        BPF_LINK_GET_NEXT_ID => lsm::next_link_id(start),
        _ => None,
    }
    .ok_or(abi::ENOENT)?;
    uaccess::write_value(uattr + 4, &next).map_err(verr)?;
    Ok(0)
}

fn prog_fd_by_id(attr: &Attr) -> Result<i64, Errno> {
    attr.check(PROG_FD_BY_ID_END)?;
    let prog = prog::prog_by_id(attr.u32(0)).ok_or(abi::ENOENT)?;
    prog_fd_install(prog)
}

fn map_fd_by_id(attr: &Attr) -> Result<i64, Errno> {
    attr.check(MAP_FD_BY_ID_END)?;
    let open_flags = attr.u32(8);
    if open_flags & !BPF_OBJ_FLAG_MASK != 0 {
        return Err(abi::EINVAL);
    }
    let f_flags = file_flag(open_flags)?;
    let map = prog::map_by_id(attr.u32(0)).ok_or(abi::ENOENT)?;
    map_fd_install(map, f_flags)
}

fn btf_fd_by_id(attr: &Attr) -> Result<i64, Errno> {
    attr.check(BTF_FD_BY_ID_END)?;
    let obj = btf::btf_by_id(attr.u32(0)).ok_or(abi::ENOENT)?;
    btf_fd_install(obj)
}

fn link_fd_by_id(attr: &Attr) -> Result<i64, Errno> {
    attr.check(LINK_FD_BY_ID_END)?;
    let link = lsm::link_by_id(attr.u32(0)).ok_or(abi::ENOENT)?;
    link_fd_install(link)
}

const PROG_INFO_SIZE: usize = 232;
const MAP_INFO_SIZE: usize = 104;

fn put32(buf: &mut [u8], off: usize, value: u32) {
    buf[off..off + 4].copy_from_slice(&value.to_le_bytes());
}

fn put64(buf: &mut [u8], off: usize, value: u64) {
    buf[off..off + 8].copy_from_slice(&value.to_le_bytes());
}

fn get32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
}

fn get64(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(buf[off..off + 8].try_into().unwrap())
}

/// Read the caller's info struct the way `bpf_*_get_info_by_fd` do: a
/// longer struct must be zero beyond what the kernel knows.
fn read_info(pointer: u64, user_len: usize, kernel_len: usize) -> Result<(Vec<u8>, usize), Errno> {
    if user_len > PAGE_SIZE {
        return Err(abi::E2BIG);
    }
    if user_len > kernel_len {
        let tail = uaccess::read_vec(
            pointer.checked_add(kernel_len as u64).ok_or(abi::EFAULT)?,
            user_len - kernel_len,
            PAGE_SIZE,
        )
        .map_err(verr)?;
        if tail.iter().any(|&b| b != 0) {
            return Err(abi::E2BIG);
        }
    }
    let len = user_len.min(kernel_len);
    let mut info = alloc::vec![0u8; kernel_len];
    uaccess::read(pointer, &mut info[..len]).map_err(verr)?;
    Ok((info, len))
}

fn btf_load(attr: &Attr) -> Result<i64, Errno> {
    attr.check(BTF_LOAD_END)?;
    let btf_ptr = attr.u64(0);
    let log_buf = attr.u64(8);
    let btf_size = attr.u32(16) as usize;
    let log_size = attr.u32(20);
    let log_level = attr.u32(24);
    if btf_size == 0 || btf_size > btf::MAX_BTF_SIZE {
        return Err(abi::EINVAL);
    }
    if (log_buf != 0) != (log_size != 0)
        || (log_buf != 0 && log_level == 0)
        || log_level & !BPF_LOG_MASK != 0
        || log_size > u32::MAX >> 2
    {
        return Err(abi::EINVAL);
    }
    let raw = uaccess::read_vec(btf_ptr, btf_size, btf::MAX_BTF_SIZE).map_err(verr)?;
    let mut log = verifier::Log::new(if log_buf != 0 { log_level } else { 0 });
    let result = btf::parse_types(&raw, &mut log);
    let log_status = finalize_log(&log, log_buf, log_size);
    let types = result?;
    log_status?;
    let obj = btf::BpfBtf::register(raw, types);
    btf_fd_install(obj)
}

fn raw_tracepoint_open(attr: &Attr) -> Result<i64, Errno> {
    attr.check(RAW_TP_END)?;
    if attr.u64(0) != 0 {
        return Err(abi::EINVAL);
    }
    let prog = prog_from_fd(attr.i32(8), Some(ctx::BPF_PROG_TYPE_LSM))?;
    let link = lsm::attach_file_open_with_cookie(prog, attr.u64(16));
    link_fd_install(link)
}

fn link_create(attr: &Attr) -> Result<i64, Errno> {
    attr.check(LINK_CREATE_END)?;
    let prog = prog_from_fd(attr.i32(0), Some(ctx::BPF_PROG_TYPE_LSM))?;
    let target_fd = attr.u32(4);
    let attach_type = attr.u32(8);
    let flags = attr.u32(12);
    if target_fd != 0 || attr.u32(16) != 0 || flags != 0 || attach_type != ctx::BPF_LSM_MAC {
        return Err(abi::EINVAL);
    }
    let link = lsm::attach_file_open_with_cookie(prog, attr.u64(24));
    link_fd_install(link)
}

fn link_update(attr: &Attr) -> Result<i64, Errno> {
    attr.check(LINK_UPDATE_END)?;
    let flags = attr.u32(8);
    if flags & !cgroup::BPF_F_REPLACE != 0 {
        return Err(abi::EINVAL);
    }
    let link = link_from_fd(attr.i32(0))?;
    let new_prog = prog_from_fd(attr.i32(4), None)?;
    let old_prog = if flags & cgroup::BPF_F_REPLACE != 0 {
        Some(prog_from_fd(attr.i32(12), None)?)
    } else if attr.u32(12) != 0 {
        return Err(abi::EINVAL);
    } else {
        None
    };
    // Linux bpf_tracing_link_lops has neither update_prog nor detach.
    // Validate descriptors first, like link_update in kernel/bpf/syscall.c.
    if link.link_type == lsm::BPF_LINK_TYPE_TRACING {
        return Err(abi::EINVAL);
    }
    link.update(new_prog, old_prog.as_ref())?;
    Ok(0)
}

fn link_detach(attr: &Attr) -> Result<i64, Errno> {
    attr.check(LINK_DETACH_END)?;
    let link = link_from_fd(attr.i32(0))?;
    if link.link_type == lsm::BPF_LINK_TYPE_TRACING {
        return Err(abi::EOPNOTSUPP);
    }
    link.detach()?;
    Ok(0)
}

fn obj_info(attr: &Attr, uattr: u64) -> Result<i64, Errno> {
    attr.check(INFO_END)?;
    let file = open_file(attr.i32(0))?;
    let user_len = attr.u32(4) as usize;
    let pointer = attr.u64(8);
    let len = if let Some(prog) = downcast::<ProgFile>(&file.inode) {
        prog_info(&prog.prog, pointer, user_len)?
    } else if let Some(map) = downcast::<MapFile>(&file.inode) {
        map_info(&map.map, pointer, user_len)?
    } else if let Some(btf_file) = downcast::<BtfFile>(&file.inode) {
        return btf_info(&btf_file.btf, pointer, user_len, uattr);
    } else if let Some(link_file) = downcast::<LinkFile>(&file.inode) {
        link_info(&link_file.link, pointer, user_len)?
    } else {
        return Err(abi::EINVAL);
    };
    uaccess::write_value(uattr + 4, &(len as u32)).map_err(verr)?;
    Ok(0)
}

fn btf_info(
    btf_obj: &btf::BpfBtf,
    pointer: u64,
    user_len: usize,
    uattr: u64,
) -> Result<i64, Errno> {
    const BTF_INFO_SIZE: usize = 32;
    let (input, len) = read_info(pointer, user_len.min(BTF_INFO_SIZE), BTF_INFO_SIZE)?;
    let mut info = alloc::vec![0u8; BTF_INFO_SIZE];
    let user_btf = get64(&input, 0);
    let user_btf_size = get32(&input, 8) as usize;
    let user_name = get64(&input, 16);
    let user_name_len = get32(&input, 24) as usize;
    let name_len = btf_obj
        .name
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(btf_obj.name.len());
    put64(&mut info, 0, user_btf);
    put32(&mut info, 8, btf_obj.raw.len() as u32);
    put32(&mut info, 12, btf_obj.id);
    put64(&mut info, 16, user_name);
    put32(&mut info, 24, name_len as u32);
    put32(&mut info, 28, u32::from(btf_obj.id == btf::VMLINUX_BTF_ID));
    if user_btf_size != 0 {
        let copy = btf_obj.raw.len().min(user_btf_size);
        uaccess::write(user_btf, &btf_obj.raw[..copy]).map_err(verr)?;
    }
    if (user_name == 0) != (user_name_len == 0) {
        return Err(abi::EINVAL);
    }
    if user_name_len != 0 {
        let copy = name_len.min(user_name_len - 1);
        uaccess::write(user_name, &btf_obj.name[..copy]).map_err(verr)?;
        uaccess::write(user_name.checked_add(copy as u64).ok_or(abi::EFAULT)?, &[0])
            .map_err(verr)?;
    }
    uaccess::write(pointer, &info[..len]).map_err(verr)?;
    uaccess::write_value(uattr + 4, &(len as u32)).map_err(verr)?;
    if user_name_len != 0 && user_name_len <= name_len {
        Err(abi::ENOSPC)
    } else {
        Ok(0)
    }
}

fn link_info(link: &lsm::BpfLink, pointer: u64, user_len: usize) -> Result<usize, Errno> {
    const LINK_INFO_SIZE: usize = 64;
    let (_, len) = read_info(pointer, user_len, LINK_INFO_SIZE)?;
    let mut info = alloc::vec![0u8; LINK_INFO_SIZE];
    put32(&mut info, 0, link.link_type);
    put32(&mut info, 4, link.id);
    put32(&mut info, 8, link.prog().id);
    put32(&mut info, 16, link.attach_type);
    put32(&mut info, 20, link.target_obj_id);
    put32(&mut info, 24, link.target_btf_id);
    put64(&mut info, 32, link.cookie);
    uaccess::write(pointer, &info[..len]).map_err(verr)?;
    Ok(len)
}

fn prog_info(prog: &BpfProg, pointer: u64, user_len: usize) -> Result<usize, Errno> {
    let (input, len) = read_info(pointer, user_len, PROG_INFO_SIZE)?;
    let mut info = alloc::vec![0u8; PROG_INFO_SIZE];
    put32(&mut info, 0, prog.prog_type);
    put32(&mut info, 4, prog.id);
    info[8..16].copy_from_slice(&prog.tag());
    put64(&mut info, 40, prog.load_time);
    put32(&mut info, 48, prog.uid);
    info[64..80].copy_from_slice(&prog.name);
    // gpl_compatible:1 is the first bit of the word after ifindex.
    put32(&mut info, 84, prog.gpl_compatible as u32);
    // No JIT: jited lengths stay 0. The record sizes are reported even
    // without BTF, as Linux does.
    put32(&mut info, 128, prog.btf.as_ref().map_or(0, |obj| obj.id));
    put32(&mut info, 224, prog.attach_btf_id);
    put32(&mut info, 132, 8); // func_info_rec_size
    let user_func_ptr = get64(&input, 136);
    let user_func_cnt = get32(&input, 144) as usize;
    let prog_func_cnt = prog.func_info.len() / 8;
    put64(&mut info, 136, user_func_ptr);
    put32(&mut info, 144, prog_func_cnt as u32);
    if user_func_ptr != 0 && user_func_cnt != 0 && prog_func_cnt != 0 {
        let copy = prog_func_cnt.min(user_func_cnt) * 8;
        uaccess::write(user_func_ptr, &prog.func_info[..copy]).map_err(verr)?;
    }
    let user_line_cnt = get32(&input, 148) as usize;
    let user_line_ptr = get64(&input, 152);
    let prog_line_cnt = prog.line_info.len() / 16;
    put32(&mut info, 148, prog_line_cnt as u32);
    put64(&mut info, 152, user_line_ptr);
    if user_line_ptr != 0 && user_line_cnt != 0 && prog_line_cnt != 0 {
        let copy = prog_line_cnt.min(user_line_cnt) * 16;
        uaccess::write(user_line_ptr, &prog.line_info[..copy]).map_err(verr)?;
    }
    put32(&mut info, 172, 16); // line_info_rec_size
    put32(&mut info, 176, 8); // jited_line_info_rec_size
    put32(&mut info, 216, prog.verified_insns);

    // Map ids.
    let user_nr_maps = get32(&input, 52) as usize;
    let user_map_ids = get64(&input, 56);
    put32(&mut info, 52, prog.maps.len() as u32);
    put64(&mut info, 56, user_map_ids);
    if user_map_ids != 0 {
        for (i, map) in prog.maps.iter().take(user_nr_maps).enumerate() {
            uaccess::write_value(user_map_ids + 4 * i as u64, &map.id).map_err(verr)?;
        }
    }

    // Translated instructions: the program as this kernel runs it, with
    // map references shown as map ids (bpf_insn_prepare_dump).
    let user_xlated_len = get32(&input, 20) as usize;
    let user_xlated = get64(&input, 32);
    let image_len = prog.insns.len() * INSN_SIZE;
    put32(&mut info, 20, image_len as u32);
    put64(&mut info, 32, user_xlated);
    if user_xlated_len != 0 && user_xlated != 0 {
        let mut image = Vec::with_capacity(image_len);
        let mut i = 0;
        while i < prog.insns.len() {
            let mut insn = prog.insns[i];
            if insn.is_ld_imm64()
                && (insn.src == insn::BPF_PSEUDO_MAP_FD || insn.src == insn::BPF_PSEUDO_MAP_VALUE)
            {
                insn.imm = prog.maps[insn.imm as usize].id as i32;
            }
            image.extend_from_slice(&insn.encode());
            i += 1;
        }
        let copy = image_len.min(user_xlated_len);
        uaccess::write(user_xlated, &image[..copy]).map_err(verr)?;
    }
    // Jited pointers echo back unchanged; their lengths are 0.
    put64(&mut info, 24, get64(&input, 24));

    // prog_tags: one tag for a program without subprograms.
    let user_nr_tags = get32(&input, 180);
    let user_tags = get64(&input, 184);
    put32(&mut info, 180, 1);
    put64(&mut info, 184, user_tags);
    if user_nr_tags != 0 && user_tags != 0 {
        uaccess::write(user_tags, &prog.tag()).map_err(verr)?;
    }
    uaccess::write(pointer, &info[..len]).map_err(verr)?;
    Ok(len)
}

fn map_info(map: &BpfMap, pointer: u64, user_len: usize) -> Result<usize, Errno> {
    let (_, len) = read_info(pointer, user_len, MAP_INFO_SIZE)?;
    let mut info = alloc::vec![0u8; MAP_INFO_SIZE];
    put32(&mut info, 0, map.attr.map_type);
    put32(&mut info, 4, map.id);
    put32(&mut info, 8, map.attr.key_size);
    put32(&mut info, 12, map.attr.value_size);
    put32(&mut info, 16, map.attr.max_entries);
    put32(&mut info, 20, map.attr.map_flags);
    info[24..40].copy_from_slice(&map.attr.name);
    put32(
        &mut info,
        64,
        map.btf_id.load(core::sync::atomic::Ordering::Acquire),
    );
    put32(
        &mut info,
        68,
        map.btf_key_type_id
            .load(core::sync::atomic::Ordering::Acquire),
    );
    put32(
        &mut info,
        72,
        map.btf_value_type_id
            .load(core::sync::atomic::Ordering::Acquire),
    );
    uaccess::write(pointer, &info[..len]).map_err(verr)?;
    Ok(len)
}
