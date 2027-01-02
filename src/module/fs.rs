//! Kernel ownership and VFS wrappers for the versioned filesystem module ABI.

#[path = "../../modules/sdk/rust/fs.rs"]
mod wire;

use alloc::{
    boxed::Box,
    collections::{BTreeMap, VecDeque},
    string::String,
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use core::{
    ffi::c_char,
    sync::atomic::{AtomicU8, Ordering},
};

use super::LoadedModule;
use crate::block::BlockDevice;
use crate::mm::pmm;
use crate::sched::WaitQueueHead;
use crate::sync::{Mutex, SpinLock};
use crate::user::address_space::{PROT_ALL, PROT_WRITE, UserAddressSpace};
use crate::vfs::{DirEntry, FileSystem, Inode, InodeKind, Stat, StatFs, VfsError, abi};

const ROOT: u64 = 1;
const PAGE: usize = 4096;

struct Registration {
    name: &'static str,
    ops: wire::Driver,
    owner: Arc<LoadedModule>,
}

static STAGED: SpinLock<Option<(&'static str, wire::Driver)>> = SpinLock::new(None);
static TYPES: SpinLock<Vec<Registration>> = SpinLock::new(Vec::new());
static DEVICES: SpinLock<Vec<usize>> = SpinLock::new(Vec::new());

pub unsafe extern "C" fn allocate(size: usize, align: usize) -> *mut u8 {
    let Ok(layout) = core::alloc::Layout::from_size_align(size, align) else {
        return core::ptr::null_mut();
    };
    unsafe { alloc::alloc::alloc(layout) }
}

pub unsafe extern "C" fn deallocate(ptr: *mut u8, size: usize, align: usize) {
    if let Ok(layout) = core::alloc::Layout::from_size_align(size, align) {
        unsafe { alloc::alloc::dealloc(ptr, layout) };
    }
}

pub extern "C" fn driver_panic() -> ! {
    panic!("filesystem module panic")
}

pub unsafe extern "C" fn register(name: *const c_char, ops: *const wire::Driver) -> i32 {
    if name.is_null() || ops.is_null() || !super::api::has_current_name() {
        return -(abi::EINVAL as i32);
    }
    // SAFETY: registration is only available to trusted module init code.
    let name = unsafe { core::ffi::CStr::from_ptr(name) }.to_bytes();
    // Static type names are kernel-owned and survive unload (VFS returns
    // &'static str). New names have to be explicitly added to the ABI.
    let name = match name {
        b"spfs" => "spfs",
        _ => return -(abi::EINVAL as i32),
    };
    // SAFETY: the module provides a full driver descriptor.
    let ops = unsafe { *ops };
    if ops.version != wire::VERSION || ops.size != core::mem::size_of::<wire::Driver>() {
        return -(abi::EINVAL as i32);
    }
    let mut pending = STAGED.lock();
    if pending.is_some() || TYPES.lock().iter().any(|reg| reg.name == name) {
        return -(abi::EEXIST as i32);
    }
    *pending = Some((name, ops));
    0
}

pub(super) fn discard_pending() {
    STAGED.lock().take();
}

pub(super) fn publish(owner: &Arc<LoadedModule>) {
    if let Some((name, ops)) = STAGED.lock().take() {
        TYPES.lock().push(Registration {
            name,
            ops,
            owner: owner.clone(),
        });
    }
}

pub(super) fn unpublish(owner: &Arc<LoadedModule>) -> Result<(), i32> {
    let mut types = TYPES.lock();
    if let Some(i) = types.iter().position(|r| Arc::ptr_eq(owner, &r.owner)) {
        if owner.refcount.load(Ordering::Acquire) != 0 {
            return Err(-(abi::EBUSY as i32)); // Even force must not unmap live callbacks.
        }
        types.remove(i);
    }
    Ok(())
}

pub fn registered(name: &str) -> bool {
    TYPES.lock().iter().any(|r| r.name == name)
}
pub fn names() -> Vec<&'static str> {
    TYPES.lock().iter().map(|r| r.name).collect()
}

struct Pin(Arc<LoadedModule>);
impl Drop for Pin {
    fn drop(&mut self) {
        self.0.refcount.fetch_sub(1, Ordering::Release);
    }
}

struct Media {
    device: Arc<dyn BlockDevice>,
    unit: usize,
    blocks: u64,
    id: usize,
    readonly: bool,
}

impl Drop for Media {
    fn drop(&mut self) {
        DEVICES.lock().retain(|id| *id != self.id);
    }
}

unsafe extern "C" fn media_read(ctx: usize, index: u64, count: usize, out: *mut u8) -> i32 {
    // SAFETY: the mount owns Media until after unmount. Blocks are exactly 4 KiB.
    let media = unsafe { &*(ctx as *const Media) };
    if !(1..=32).contains(&count)
        || index
            .checked_add(count as u64)
            .is_none_or(|end| end > media.blocks)
        || out.is_null()
    {
        return -(abi::EINVAL as i32);
    }
    let out = unsafe { core::slice::from_raw_parts_mut(out, PAGE * count) };
    media
        .device
        .read_blocks(index * media.unit as u64, media.unit * count, out)
        .map_or(-(abi::EIO as i32), |()| 0)
}

unsafe extern "C" fn media_write(ctx: usize, index: u64, count: usize, data: *const u8) -> i32 {
    // SAFETY: same lifetime and size contract as media_read.
    let media = unsafe { &*(ctx as *const Media) };
    if media.readonly {
        return -(abi::EROFS as i32);
    }
    if !(1..=32).contains(&count)
        || index
            .checked_add(count as u64)
            .is_none_or(|end| end > media.blocks)
        || data.is_null()
    {
        return -(abi::EINVAL as i32);
    }
    let data = unsafe { core::slice::from_raw_parts(data, PAGE * count) };
    media
        .device
        .write_blocks(index * media.unit as u64, media.unit * count, data)
        .map_or(-(abi::EIO as i32), |()| 0)
}

unsafe extern "C" fn media_flush(ctx: usize) -> i32 {
    let media = unsafe { &*(ctx as *const Media) };
    media.device.flush().map_or(-(abi::EIO as i32), |()| 0)
}

fn status(code: i32) -> Result<(), VfsError> {
    match i64::from(code) {
        0 => Ok(()),
        n if n == -abi::ENOENT => Err(VfsError::NotFound),
        n if n == -abi::EEXIST => Err(VfsError::AlreadyExists),
        n if n == -abi::EINVAL => Err(VfsError::InvalidArgument),
        n if n == -abi::EISDIR => Err(VfsError::IsADirectory),
        n if n == -abi::ENOTDIR => Err(VfsError::NotADirectory),
        n if n == -abi::ENOTEMPTY => Err(VfsError::NotEmpty),
        n if n == -abi::ENOSPC => Err(VfsError::NoSpace),
        n if n == -abi::EROFS => Err(VfsError::ReadOnlyFs),
        n if n == -abi::EIO => Err(VfsError::IoError),
        n if n == -abi::ENODATA => Err(VfsError::NoData),
        n if n == -abi::ERANGE => Err(VfsError::Range),
        n if n == -abi::ENOMEM => Err(VfsError::NoMemory),
        -6 => Err(VfsError::NoSuchDeviceOrAddress),
        -31 => Err(VfsError::TooManyLinks),
        -95 => Err(VfsError::NotSupported),
        -36 => Err(VfsError::NameTooLong),
        _ => Err(VfsError::IoError),
    }
}

pub fn mount(
    name: &str,
    source: &str,
    data: &str,
    readonly: bool,
) -> Result<Arc<dyn FileSystem>, VfsError> {
    let (name, ops, pin) = {
        let types = TYPES.lock();
        let reg = types
            .iter()
            .find(|r| r.name == name)
            .ok_or(VfsError::NoDevice)?;
        reg.owner.refcount.fetch_add(1, Ordering::AcqRel);
        (reg.name, reg.ops, Pin(reg.owner.clone()))
    };
    if data.split(',').any(|s| !matches!(s, "" | "ro" | "rw")) {
        return Err(VfsError::InvalidArgument);
    }
    let source = source.strip_prefix("/dev/").unwrap_or(source);
    let (id, device) = crate::block::find_device(source).ok_or(VfsError::NotFound)?;
    let g = device.geometry();
    if g.block_size == 0 || !PAGE.is_multiple_of(g.block_size) {
        return Err(VfsError::NotSupported);
    }
    let unit = PAGE / g.block_size;
    let readonly = readonly || g.read_only || data.split(',').any(|s| s == "ro");
    {
        let mut devices = DEVICES.lock();
        if devices.contains(&id) {
            return Err(VfsError::Busy);
        }
        devices.push(id);
    }
    let media = Box::new(Media {
        device,
        unit,
        blocks: g.total_blocks / unit as u64,
        id,
        readonly,
    });
    start_worker()?;
    let block = wire::BlockDevice {
        context: (&*media as *const Media) as usize,
        blocks: media.blocks,
        read: media_read,
        write: media_write,
        flush: media_flush,
    };
    let mut handle = 0;
    // SAFETY: the pinned registration stays mapped and the media outlives the returned cookie.
    status(unsafe { (ops.mount)(&block, u32::from(readonly), &mut handle) })?;
    let session = Arc::new(Session {
        name,
        ops,
        cookie: handle,
        media,
        state: Mutex::new(SessionState::default()),
        refs: SpinLock::new(BTreeMap::new()),
        _pin: pin,
    });
    if !readonly {
        ACTIVE.lock().push(Arc::downgrade(&session));
    }
    Ok(Arc::new(Super {
        root: session.node(ROOT),
    }))
}

type UserSpace = Mutex<UserAddressSpace>;

#[derive(Default)]
struct Handles {
    count: usize,
    unlinked: bool,
    mapped: bool,
}

#[derive(Default)]
struct SessionState {
    pages: BTreeMap<(u64, u64), SharedPage>,
    spaces: BTreeMap<usize, Weak<UserSpace>>,
    writeback_error: Option<VfsError>,
}

struct SharedPage {
    frame: u64,
    // Keep an exact copy of committed bytes. Writable PTEs may be reused
    // indefinitely, so first-fault dirty marks cannot tell us when to flush.
    committed: Option<Box<[u8]>>,
}

impl SharedPage {
    fn bytes(&self, offset: usize, len: usize) -> &[AtomicU8] {
        // SAFETY: this object pins the frame. All kernel accesses to an
        // installed shared frame are byte-atomic, including while sampling it.
        unsafe {
            core::slice::from_raw_parts(
                (pmm::phys_to_virt(self.frame) as *const AtomicU8).add(offset),
                len,
            )
        }
    }

    fn read(&self, offset: usize, out: &mut [u8]) {
        let source = self.bytes(offset, out.len());
        for (dest, src) in out.iter_mut().zip(source) {
            *dest = src.load(Ordering::Relaxed);
        }
    }

    fn replace(&mut self, offset: usize, data: &[u8]) {
        for (dest, src) in self.bytes(offset, data.len()).iter().zip(data) {
            dest.store(*src, Ordering::Relaxed);
        }
        if let Some(committed) = &mut self.committed {
            committed[offset..offset + data.len()].copy_from_slice(data);
        }
    }

    fn zero_tail(&mut self, offset: usize) {
        for byte in self.bytes(offset, PAGE - offset) {
            byte.store(0, Ordering::Relaxed);
        }
        if let Some(committed) = &mut self.committed {
            committed[offset..].fill(0);
        }
    }
}

impl Drop for SharedPage {
    fn drop(&mut self) {
        let _ = pmm::release(self.frame, 1);
    }
}

struct Work {
    session: Arc<Session>,
    ino: u64,
    reap: bool,
}

static WORK: SpinLock<VecDeque<Work>> = SpinLock::new(VecDeque::new());
static ACTIVE: SpinLock<Vec<Weak<Session>>> = SpinLock::new(Vec::new());
static WORK_READY: WaitQueueHead = WaitQueueHead::new();
static WORK_START: Mutex<bool> = Mutex::new(false);

fn queue(session: &Arc<Session>, ino: u64, reap: bool) {
    WORK.lock().push_back(Work {
        session: session.clone(),
        ino,
        reap,
    });
    WORK_READY.wake_one();
}

fn start_worker() -> Result<(), VfsError> {
    let mut started = WORK_START.lock();
    if !*started {
        crate::sched::spawn(worker, 10).map_err(|_| VfsError::NoMemory)?;
        *started = true;
    }
    Ok(())
}

fn worker() {
    let mut deadline = crate::time::uptime_micros() + 1_000_000;
    loop {
        WORK_READY.wait_event(|| !WORK.lock().is_empty(), false, Some(deadline));
        let work = WORK.lock().pop_front();
        if let Some(job) = work {
            let more = job.session.maintain(job.ino, job.reap);
            if more {
                queue(&job.session, job.ino, job.reap);
            }
        }
        if crate::time::uptime_micros() < deadline {
            continue;
        }
        let active = {
            let mut list = ACTIVE.lock();
            list.retain(|session| session.strong_count() != 0);
            list.clone()
        };
        for session in active.into_iter().filter_map(|session| session.upgrade()) {
            let mut state = session.state.lock();
            if let Err(error) = session.flush_pages(&mut state, None, 0, u64::MAX, true) {
                state.writeback_error.get_or_insert(error);
            }
        }
        deadline = crate::time::uptime_micros() + 1_000_000;
    }
}

struct Session {
    name: &'static str,
    ops: wire::Driver,
    cookie: usize,
    media: Box<Media>,
    // Lock order: state, then VM or refs. Destruction from a locked VM
    // only queues work and never calls into the filesystem.
    state: Mutex<SessionState>,
    refs: SpinLock<BTreeMap<u64, Handles>>,
    _pin: Pin,
}

impl Session {
    fn dispatch(&self, op: u32, request: &mut wire::Request) -> Result<(), VfsError> {
        let ns = crate::time::realtime_nanos();
        request.now = wire::Time {
            seconds: (ns / 1_000_000_000) as i64,
            nanos: (ns % 1_000_000_000) as u32,
            pad: 0,
        };
        // SAFETY: the caller holds state, this mount retains the module pin,
        // and every request buffer is owned by the synchronous caller.
        status(unsafe { (self.ops.dispatch)(self.cookie, op, request) })
    }

    fn call(&self, op: u32, request: &mut wire::Request) -> Result<(), VfsError> {
        let _guard = self.state.lock();
        self.dispatch(op, request)
    }

    fn node(self: &Arc<Self>, ino: u64) -> Arc<Node> {
        self.refs.lock().entry(ino).or_default().count += 1;
        Arc::new(Node {
            fs: self.clone(),
            ino,
        })
    }

    fn stat(&self, ino: u64) -> Result<wire::Stat, VfsError> {
        let mut req = wire::Request::new(ino);
        self.dispatch(wire::STAT, &mut req)?;
        Ok(req.stat)
    }

    fn read(&self, ino: u64, offset: u64, out: &mut [u8]) -> Result<usize, VfsError> {
        let mut req = wire::Request::new(ino);
        req.offset = offset;
        req.output(out);
        self.dispatch(wire::READ, &mut req)?;
        if req.result > out.len() as u64 {
            return Err(VfsError::IoError);
        }
        Ok(req.result as usize)
    }

    fn write(&self, ino: u64, offset: u64, bytes: &[u8]) -> Result<usize, VfsError> {
        let mut req = wire::Request::new(ino);
        req.offset = offset;
        req.input(bytes);
        self.dispatch(wire::WRITE, &mut req)?;
        if req.result > bytes.len() as u64 {
            return Err(VfsError::IoError);
        }
        Ok(req.result as usize)
    }

    fn zero_eof_tail(state: &mut SessionState, ino: u64, size: u64) {
        let offset = size % PAGE as u64;
        if offset != 0
            && let Some(page) = state.pages.get_mut(&(ino, size - offset))
        {
            page.zero_tail(offset as usize);
        }
    }

    fn flush_pages(
        &self,
        state: &mut SessionState,
        ino: Option<u64>,
        start: u64,
        end: u64,
        evict: bool,
    ) -> Result<(), VfsError> {
        let first = (ino.unwrap_or(0), start / PAGE as u64 * PAGE as u64);
        let last = (ino.unwrap_or(u64::MAX), end);
        let mut image: Option<Box<[u8]>> = None;
        let mut size = None;
        let mut reclaim = Vec::new();
        let mut first_error = None;
        for (&(id, at), page) in state.pages.range_mut(first..last) {
            // Check before taking the snapshot. Checking afterwards could
            // discard a final store racing with munmap during writeback.
            let unused = evict && pmm::refcount(page.frame) == Ok(1);
            let result = (|| {
                if let Some(committed) = &mut page.committed {
                    let eof = match size {
                        Some((prev, size)) if prev == id => size,
                        _ => {
                            let eof = self.stat(id)?.size;
                            size = Some((id, eof));
                            eof
                        }
                    };
                    let len = eof.min(end).saturating_sub(at).min(PAGE as u64) as usize;
                    let from = start.saturating_sub(at).min(len as u64) as usize;
                    if from < len {
                        let image = image.get_or_insert_with(|| vec![0; PAGE].into_boxed_slice());
                        // The commit operates on a stable snapshot. Racing
                        // stores remain different from it for the next sync.
                        let committed = &mut committed[from..len];
                        for (i, byte) in image[from..len].iter_mut().enumerate() {
                            let ptr = (pmm::phys_to_virt(page.frame) as *const AtomicU8)
                                .wrapping_add(from + i);
                            // SAFETY: the page keeps this frame alive.
                            *byte = unsafe { (*ptr).load(Ordering::Relaxed) };
                        }
                        let bytes = &image[from..len];
                        if bytes != committed {
                            let n = self.write(id, at + from as u64, bytes)?;
                            committed[..n].copy_from_slice(&bytes[..n]);
                            if n != bytes.len() {
                                return Err(VfsError::IoError);
                            }
                        }
                    }
                }
                Ok(())
            })();
            if let Err(error) = result {
                first_error.get_or_insert(error);
            } else if unused && start <= at && end.saturating_sub(at) >= PAGE as u64 {
                reclaim.push((id, at));
            }
        }
        for key in reclaim {
            state.pages.remove(&key);
        }
        first_error.map_or(Ok(()), Err)
    }

    fn sync(
        &self,
        ino: Option<u64>,
        start: u64,
        end: u64,
        checkpoint: bool,
    ) -> Result<(), VfsError> {
        let mut state = self.state.lock();
        if end > start {
            self.flush_pages(&mut state, ino, start, end, true)?;
        }
        if checkpoint {
            self.dispatch(wire::SYNC, &mut wire::Request::new(ino.unwrap_or(ROOT)))?;
        }
        state.writeback_error.take().map_or(Ok(()), Err)
    }

    fn maintain(&self, ino: u64, reap: bool) -> bool {
        let mut state = self.state.lock();
        if let Some(handles) = self.refs.lock().get_mut(&ino) {
            handles.unlinked |= reap;
            handles.mapped |= state
                .pages
                .range((ino, 0)..=(ino, u64::MAX))
                .next()
                .is_some();
            return false;
        }
        if reap {
            let mut request = wire::Request::new(ino);
            match self.dispatch(wire::REAP, &mut request) {
                Ok(()) if request.result != 0 => {
                    state.pages.retain(|&(id, _), _| id != ino);
                    return request.result == 2;
                }
                Ok(()) => (),
                Err(error) => {
                    crate::kwarn!("{}: deferred orphan {}: {:?}", self.name, ino, error);
                    state.writeback_error.get_or_insert(error);
                    return false;
                }
            }
        }
        if let Err(error) = self.flush_pages(&mut state, Some(ino), 0, u64::MAX, true) {
            crate::kwarn!(
                "{}: shared writeback for inode {}: {:?}",
                self.name,
                ino,
                error
            );
            state.writeback_error.get_or_insert(error);
        }
        false
    }

    fn note_unlink(self: &Arc<Self>, ino: u64) {
        if ino == 0 {
            return;
        }
        if let Some(handles) = self.refs.lock().get_mut(&ino) {
            handles.unlinked = true;
            return;
        }
        queue(self, ino, true);
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: no callback can run now; fields (including the pin) are live.
        unsafe { (self.ops.unmount)(self.cookie) };
    }
}

struct Super {
    root: Arc<Node>,
}
impl FileSystem for Super {
    fn fs_type(&self) -> &'static str {
        self.root.fs.name
    }
    fn root_inode(&self) -> Arc<dyn Inode> {
        self.root.clone()
    }
    fn statfs(&self) -> Result<StatFs, VfsError> {
        let mut req = wire::Request::new(ROOT);
        self.root.fs.call(wire::STATFS, &mut req)?;
        let fs = req.statfs;
        Ok(StatFs {
            magic: fs.magic,
            block_size: PAGE as u64,
            total_blocks: fs.total,
            free_blocks: fs.free,
            total_files: 0,
            free_files: 0,
            max_name_len: fs.names,
        })
    }
    fn sync(&self) -> Result<(), VfsError> {
        self.root.fs.sync(None, 0, u64::MAX, true)
    }
    fn fixed_readonly(&self) -> Option<bool> {
        Some(self.root.fs.media.readonly)
    }
}

struct Node {
    fs: Arc<Session>,
    ino: u64,
}
impl Drop for Node {
    fn drop(&mut self) {
        let mut refs = self.fs.refs.lock();
        let handles = refs.get_mut(&self.ino).expect("live filesystem inode");
        handles.count -= 1;
        if handles.count == 0 {
            let pending = refs.remove(&self.ino).unwrap();
            if pending.unlinked || pending.mapped {
                drop(refs);
                queue(&self.fs, self.ino, pending.unlinked);
            }
        }
    }
}

fn kind(n: u32) -> Result<InodeKind, VfsError> {
    match n {
        1 => Ok(InodeKind::Regular),
        2 => Ok(InodeKind::Directory),
        3 => Ok(InodeKind::Symlink),
        4 => Ok(InodeKind::CharDevice),
        5 => Ok(InodeKind::BlockDevice),
        6 => Ok(InodeKind::Fifo),
        7 => Ok(InodeKind::Socket),
        _ => Err(VfsError::IoError),
    }
}
fn wire_kind(kind: InodeKind) -> u32 {
    match kind {
        InodeKind::Regular => 1,
        InodeKind::Directory => 2,
        InodeKind::Symlink => 3,
        InodeKind::CharDevice => 4,
        InodeKind::BlockDevice => 5,
        InodeKind::Fifo => 6,
        InodeKind::Socket => 7,
    }
}

impl Node {
    fn create_node(
        &self,
        name: &str,
        kind: InodeKind,
        mode: u32,
        rdev: u64,
        bytes: &[u8],
    ) -> Result<Arc<dyn Inode>, VfsError> {
        let mut req = wire::Request::new(self.ino);
        req.name(name.as_bytes());
        req.input(bytes);
        req.kind = wire_kind(kind);
        req.mode = mode;
        req.other = rdev;
        if let Some(task) = crate::sched::current() {
            let cred = task.credentials();
            req.uid = cred.fsuid;
            req.gid = cred.fsgid;
        }
        let _state = self.fs.state.lock();
        self.fs.dispatch(wire::CREATE, &mut req)?;
        Ok(self.fs.node(req.result))
    }

    fn remove(&self, name: &str, directory: bool) -> Result<(), VfsError> {
        let mut req = wire::Request::new(self.ino);
        req.name(name.as_bytes());
        req.flags = u32::from(directory);
        let _state = self.fs.state.lock();
        self.fs.dispatch(wire::UNLINK, &mut req)?;
        self.fs.note_unlink(req.result);
        Ok(())
    }

    fn peer(&self, other: &Arc<dyn Inode>) -> Result<u64, VfsError> {
        let other = (&**other as &dyn core::any::Any)
            .downcast_ref::<Self>()
            .ok_or(VfsError::CrossDevice)?;
        if !Arc::ptr_eq(&self.fs, &other.fs) {
            return Err(VfsError::CrossDevice);
        }
        Ok(other.ino)
    }
}

unsafe extern "C" fn emit_dir(
    context: usize,
    name: *const u8,
    len: usize,
    ino: u64,
    ty: u32,
) -> i32 {
    // SAFETY: the synchronous request holds the destination vector exclusively.
    let entries = unsafe { &mut *(context as *mut Vec<DirEntry>) };
    let bytes = unsafe { core::slice::from_raw_parts(name, len) };
    let Ok(name) = core::str::from_utf8(bytes) else {
        return -(abi::EIO as i32);
    };
    let Ok(kind) = kind(ty) else {
        return -(abi::EIO as i32);
    };
    entries.push(DirEntry {
        name: String::from(name),
        ino,
        kind,
    });
    0
}

impl Inode for Node {
    fn metadata(&self) -> Result<Stat, VfsError> {
        let _state = self.fs.state.lock();
        let st = self.fs.stat(self.ino)?;
        Ok(Stat {
            dev: abi::makedev(8, self.fs.media.id as u64),
            ino: st.ino,
            kind: kind(st.kind)?,
            mode: st.mode,
            nlink: st.nlink,
            uid: st.uid,
            gid: st.gid,
            rdev: st.rdev,
            size: st.size,
            blksize: PAGE as u64,
            blocks: st.blocks * 8,
            atime: st.times[0].seconds,
            atime_nsec: i64::from(st.times[0].nanos),
            mtime: st.times[1].seconds,
            mtime_nsec: i64::from(st.times[1].nanos),
            ctime: st.times[2].seconds,
            ctime_nsec: i64::from(st.times[2].nanos),
        })
    }

    fn device_special(&self) -> bool {
        true
    }

    fn lookup(&self, name: &str) -> Result<Arc<dyn Inode>, VfsError> {
        let mut req = wire::Request::new(self.ino);
        req.name(name.as_bytes());
        let _state = self.fs.state.lock();
        self.fs.dispatch(wire::LOOKUP, &mut req)?;
        Ok(self.fs.node(req.result))
    }

    fn readdir(&self) -> Result<Vec<DirEntry>, VfsError> {
        let mut entries = Vec::new();
        let mut req = wire::Request::new(self.ino);
        req.emit = Some(emit_dir);
        req.emit_context = (&mut entries as *mut Vec<DirEntry>) as usize;
        self.fs.call(wire::LIST, &mut req)?;
        Ok(entries)
    }

    fn create(&self, name: &str, kind: InodeKind, mode: u32) -> Result<Arc<dyn Inode>, VfsError> {
        self.create_node(name, kind, mode, 0, &[])
    }
    fn mkdir(&self, name: &str, mode: u32) -> Result<Arc<dyn Inode>, VfsError> {
        self.create_node(name, InodeKind::Directory, mode, 0, &[])
    }
    fn mknod_device(
        &self,
        name: &str,
        kind: InodeKind,
        mode: u32,
        rdev: u64,
    ) -> Result<Arc<dyn Inode>, VfsError> {
        self.create_node(name, kind, mode, rdev, &[])
    }
    fn symlink(&self, name: &str, target: &str) -> Result<Arc<dyn Inode>, VfsError> {
        self.create_node(name, InodeKind::Symlink, 0o777, 0, target.as_bytes())
    }
    fn unlink(&self, name: &str) -> Result<(), VfsError> {
        self.remove(name, false)
    }
    fn rmdir(&self, name: &str) -> Result<(), VfsError> {
        self.remove(name, true)
    }
    fn link(&self, name: &str, target: &Arc<dyn Inode>) -> Result<(), VfsError> {
        let mut req = wire::Request::new(self.ino);
        req.name(name.as_bytes());
        req.other = self.peer(target)?;
        self.fs.call(wire::LINK, &mut req)
    }
    fn rename(
        &self,
        old: &str,
        parent: &Arc<dyn Inode>,
        new: &str,
        no_replace: bool,
    ) -> Result<(), VfsError> {
        let mut req = wire::Request::new(self.ino);
        req.name(old.as_bytes());
        req.input(new.as_bytes());
        req.other = self.peer(parent)?;
        req.flags = u32::from(no_replace);
        let _state = self.fs.state.lock();
        self.fs.dispatch(wire::RENAME, &mut req)?;
        self.fs.note_unlink(req.result);
        Ok(())
    }
    fn seek(&self, offset: i64, whence: u32) -> Result<u64, VfsError> {
        if !matches!(whence, abi::SEEK_DATA | abi::SEEK_HOLE) {
            return Err(VfsError::IllegalSeek);
        }
        let mut req = wire::Request::new(self.ino);
        req.offset = u64::try_from(offset).map_err(|_| VfsError::InvalidArgument)?;
        req.flags = whence;
        self.fs.call(wire::SEEK, &mut req)?;
        Ok(req.result)
    }
    fn prepare_shared_mmap(&self) -> Option<Result<u32, VfsError>> {
        Some((|| {
            if self.metadata()?.kind != InodeKind::Regular {
                return Err(VfsError::NoDevice);
            }
            Ok(if self.fs.media.readonly {
                PROT_ALL & !PROT_WRITE
            } else {
                PROT_ALL
            })
        })())
    }

    fn fault_shared_mmap(
        &self,
        space: &Arc<UserSpace>,
        address: u64,
        file: &Arc<dyn Inode>,
        offset: u64,
    ) -> Option<Result<bool, VfsError>> {
        Some((|| {
            let mut state = self.fs.state.lock();
            let key = (self.ino, offset);
            let mut miss = false;
            if let alloc::collections::btree_map::Entry::Vacant(slot) = state.pages.entry(key) {
                if offset >= self.fs.stat(self.ino)?.size {
                    return Err(VfsError::MappedPastEnd);
                }
                let mut image = vec![0; PAGE].into_boxed_slice();
                self.fs.read(self.ino, offset, &mut image)?;
                let frame = crate::mm::page_cache::alloc_user_frame()?;
                // SAFETY: a freshly allocated frame, not published to any VM.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        image.as_ptr(),
                        pmm::phys_to_virt(frame) as *mut u8,
                        PAGE,
                    )
                };
                slot.insert(SharedPage {
                    frame,
                    committed: (!self.fs.media.readonly).then_some(image),
                });
                self.fs.refs.lock().get_mut(&self.ino).unwrap().mapped = true;
                miss = true;
            }
            let frame = state.pages[&key].frame;
            pmm::retain(frame, 1).map_err(|_| VfsError::NoMemory)?;
            if let Err(error) = space.lock().map_shared_page(address, frame, file, offset) {
                let _ = pmm::release(frame, 1);
                return match error {
                    VfsError::AlreadyExists | VfsError::Fault => Ok(false),
                    error => Err(error),
                };
            }
            let space_key = Arc::as_ptr(space) as usize;
            if !state.spaces.contains_key(&space_key) {
                state.spaces.retain(|_, mm| mm.strong_count() != 0);
                state.spaces.insert(space_key, Arc::downgrade(space));
            }
            Ok(miss)
        })())
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, VfsError> {
        let state = self.fs.state.lock();
        let n = self.fs.read(self.ino, offset, buf)?;
        if n != 0 {
            let last = offset + n as u64;
            for (&(_, at), page) in state
                .pages
                .range((self.ino, offset / PAGE as u64 * PAGE as u64)..(self.ino, last))
            {
                let start = offset.max(at);
                let end = last.min(at.saturating_add(PAGE as u64));
                page.read(
                    (start - at) as usize,
                    &mut buf[(start - offset) as usize..(end - offset) as usize],
                );
            }
        }
        Ok(n)
    }

    fn write_at(&self, offset: u64, input: &[u8]) -> Result<usize, VfsError> {
        let mut state = self.fs.state.lock();
        let end = offset
            .checked_add(input.len() as u64)
            .ok_or(VfsError::InvalidArgument)?;
        if !input.is_empty()
            && state
                .pages
                .range((self.ino, 0)..=(self.ino, u64::MAX))
                .next()
                .is_some()
        {
            let old = self.fs.stat(self.ino)?.size;
            if end > old {
                Session::zero_eof_tail(&mut state, self.ino, old);
            }
        }
        let n = self.fs.write(self.ino, offset, input)?;
        if n != 0 {
            let last = offset + n as u64;
            for (&(_, at), page) in state
                .pages
                .range_mut((self.ino, offset / PAGE as u64 * PAGE as u64)..(self.ino, last))
            {
                let start = offset.max(at);
                let end = last.min(at.saturating_add(PAGE as u64));
                page.replace(
                    (start - at) as usize,
                    &input[(start - offset) as usize..(end - offset) as usize],
                );
            }
        }
        Ok(n)
    }
    fn readlink(&self) -> Result<String, VfsError> {
        let stat = self.metadata()?;
        if stat.kind != InodeKind::Symlink || stat.size >= PAGE as u64 {
            return Err(VfsError::InvalidArgument);
        }
        let mut bytes = vec![0; stat.size as usize];
        let n = self.read_at(0, &mut bytes)?;
        bytes.truncate(n);
        String::from_utf8(bytes).map_err(|_| VfsError::IoError)
    }
    fn truncate(&self, size: u64) -> Result<(), VfsError> {
        let mut state = self.fs.state.lock();
        let old = self.fs.stat(self.ino)?.size;
        let mut req = wire::Request::new(self.ino);
        req.offset = size;
        let result = self.fs.dispatch(wire::TRUNCATE, &mut req);
        // Shrink publishes EOF before reclaim. Even if a later reclaim
        // fails, resident pages must agree with the committed inode size.
        let actual = if result.is_ok() {
            size
        } else {
            self.fs.stat(self.ino)?.size
        };
        if actual > old {
            Session::zero_eof_tail(&mut state, self.ino, old);
        } else if actual < old {
            if let Some(from) = crate::user::address_space::align_up(actual) {
                state.spaces.retain(|_, mm| {
                    let Some(mm) = mm.upgrade() else { return false };
                    mm.lock().invalidate_shared(from, |file| {
                        (file as &dyn core::any::Any)
                            .downcast_ref::<Self>()
                            .is_some_and(|node| {
                                node.ino == self.ino && Arc::ptr_eq(&node.fs, &self.fs)
                            })
                    });
                    true
                });
                state
                    .pages
                    .retain(|&(id, at), _| id != self.ino || at < from);
            }
            Session::zero_eof_tail(&mut state, self.ino, actual);
        }
        result
    }
    fn chmod(&self, mode: u32) -> Result<(), VfsError> {
        let mut req = wire::Request::new(self.ino);
        req.flags = 1;
        req.mode = mode;
        self.fs.call(wire::ATTRIBUTES, &mut req)
    }
    fn chown(&self, uid: u32, gid: u32) -> Result<(), VfsError> {
        let mut req = wire::Request::new(self.ino);
        req.flags = 2;
        req.uid = uid;
        req.gid = gid;
        self.fs.call(wire::ATTRIBUTES, &mut req)
    }
    fn set_times(
        &self,
        atime: Option<(i64, i64)>,
        mtime: Option<(i64, i64)>,
    ) -> Result<(), VfsError> {
        let mut req = wire::Request::new(self.ino);
        for (i, time) in [atime, mtime].into_iter().enumerate() {
            if let Some((seconds, nanos)) = time {
                if !(0..1_000_000_000).contains(&nanos) {
                    return Err(VfsError::InvalidArgument);
                }
                req.flags |= 4 << i;
                req.times[i] = wire::Time {
                    seconds,
                    nanos: nanos as u32,
                    pad: 0,
                };
            }
        }
        if req.flags == 0 {
            return Ok(());
        }
        self.fs.call(wire::ATTRIBUTES, &mut req)
    }
    fn sync(&self) -> Result<(), VfsError> {
        self.fs.sync(Some(self.ino), 0, u64::MAX, true)
    }
    fn sync_mapping(&self, start: u64, end: u64) -> Result<(), VfsError> {
        self.fs.sync(Some(self.ino), start, end, false)
    }
    fn sync_file_range(&self, start: u64, end: u64, flags: u32) -> Result<(), VfsError> {
        if flags == 0 {
            return Ok(());
        }
        self.fs
            .sync(Some(self.ino), start, end.saturating_add(1), false)
    }
    fn sync_filesystem(&self) -> Option<Result<(), VfsError>> {
        Some(self.fs.sync(None, 0, u64::MAX, true))
    }
    fn getxattr(&self, name: &str) -> Result<Vec<u8>, VfsError> {
        self.xattrs(wire::GETXATTR, name)
    }
    fn setxattr(&self, name: &str, value: &[u8], flags: u32) -> Result<(), VfsError> {
        let mut req = wire::Request::new(self.ino);
        req.name(name.as_bytes());
        req.input(value);
        req.flags = flags;
        self.fs.call(wire::SETXATTR, &mut req)
    }
    fn listxattr(&self) -> Result<Vec<String>, VfsError> {
        let data = self.xattrs(wire::LISTXATTR, "")?;
        if data.is_empty() {
            return Ok(Vec::new());
        }
        let body = data.strip_suffix(&[0]).ok_or(VfsError::IoError)?;
        body.split(|&byte| byte == 0)
            .map(|name| {
                core::str::from_utf8(name)
                    .map(String::from)
                    .map_err(|_| VfsError::IoError)
            })
            .collect()
    }
    fn removexattr(&self, name: &str) -> Result<(), VfsError> {
        let mut req = wire::Request::new(self.ino);
        req.name(name.as_bytes());
        self.fs.call(wire::REMOVEXATTR, &mut req)
    }
}

impl Node {
    fn xattrs(&self, op: u32, name: &str) -> Result<Vec<u8>, VfsError> {
        let mut req = wire::Request::new(self.ino);
        req.name(name.as_bytes());
        let _state = self.fs.state.lock();
        self.fs.dispatch(op, &mut req)?;
        let len = usize::try_from(req.result).map_err(|_| VfsError::Overflow)?;
        if len == 0 {
            return Ok(Vec::new());
        }
        let mut data = vec![0; len];
        req.output(&mut data);
        self.fs.dispatch(op, &mut req)?;
        if req.result != len as u64 {
            return Err(VfsError::IoError);
        }
        Ok(data)
    }
}
