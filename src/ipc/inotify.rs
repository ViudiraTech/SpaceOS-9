/*
 *
 *       src/ipc/inotify.rs
 *       Linux inotify file change notification
 *
 *       2026/10/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Watches are keyed by resolved absolute path because the VFS hooks report
//! changes by path. Event routing follows Linux fsnotify
//! (include/linux/fsnotify.h, fs/notify/fsnotify.c):
//!
//! * file events (`fsnotify_parent()`: open, access, modify, attrib, close)
//!   reach the object's own watch without a name and its parent directory's
//!   watch with the final component, the parent first;
//! * directory-entry events (`fsnotify_name()`: create, delete, moved_from,
//!   moved_to) reach only the parent directory's watch;
//! * inode events (`fsnotify_inode()`: delete_self, move_self and the
//!   link-count attrib) reach only the object's own watch.
//!
//! A queued event is dropped when it repeats the last queued one
//! (`inotify_merge()`), and a full queue ends with a single `IN_Q_OVERFLOW`.

use crate::{
    sync::SpinLock,
    vfs::{self, Inode, InodeKind, Stat, VfsError},
};
use alloc::{
    collections::{BTreeMap, VecDeque},
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

pub const IN_ACCESS: u32 = 0x0000_0001;
pub const IN_MODIFY: u32 = 0x0000_0002;
pub const IN_ATTRIB: u32 = 0x0000_0004;
pub const IN_CLOSE_WRITE: u32 = 0x0000_0008;
pub const IN_CLOSE_NOWRITE: u32 = 0x0000_0010;
pub const IN_OPEN: u32 = 0x0000_0020;
pub const IN_MOVED_FROM: u32 = 0x0000_0040;
pub const IN_MOVED_TO: u32 = 0x0000_0080;
pub const IN_CREATE: u32 = 0x0000_0100;
pub const IN_DELETE: u32 = 0x0000_0200;
pub const IN_DELETE_SELF: u32 = 0x0000_0400;
pub const IN_MOVE_SELF: u32 = 0x0000_0800;
const IN_ALL_EVENTS: u32 = 0x0000_0FFF;
const IN_UNMOUNT: u32 = 0x0000_2000;
const IN_Q_OVERFLOW: u32 = 0x0000_4000;
const IN_IGNORED: u32 = 0x0000_8000;
const IN_ONLYDIR: u32 = 0x0100_0000;
const IN_DONT_FOLLOW: u32 = 0x0200_0000;
const IN_EXCL_UNLINK: u32 = 0x0400_0000;
const IN_MASK_CREATE: u32 = 0x1000_0000;
const IN_MASK_ADD: u32 = 0x2000_0000;
pub const IN_ISDIR: u32 = 0x4000_0000;
const IN_ONESHOT: u32 = 0x8000_0000;
const WATCH_FLAGS: u32 =
    IN_ONLYDIR | IN_DONT_FOLLOW | IN_EXCL_UNLINK | IN_MASK_CREATE | IN_MASK_ADD | IN_ONESHOT;
/// `inotify_mask_to_arg()`: the bits an event reports to user space.
const REPORTED_BITS: u32 = IN_ALL_EVENTS | IN_ISDIR | IN_UNMOUNT | IN_IGNORED | IN_Q_OVERFLOW;

struct Watch {
    path: String,
    mask: u32,
}

struct Event {
    wd: i32,
    mask: u32,
    cookie: u32,
    name: String,
}

// Charge the opener and, across nested user namespaces, their owners.
// Keep the charge on the group when a descriptor changes hands.
type Owner = (u64, u32);
static COUNTS: SpinLock<BTreeMap<Owner, [u32; 2]>> = SpinLock::new(BTreeMap::new());

fn charge(owners: &[Owner], kind: usize) -> Result<(), VfsError> {
    let (limit, error) = if kind == 0 {
        (
            vfs::procfs::MAX_USER_INSTANCES.get(),
            VfsError::TooManyOpenFiles,
        )
    } else {
        (vfs::procfs::MAX_USER_WATCHES.get(), VfsError::NoSpace)
    };
    let mut counts = COUNTS.lock();
    if owners
        .iter()
        .any(|key| counts.get(key).map_or(0, |n| n[kind]) >= limit)
    {
        return Err(error);
    }
    for key in owners {
        counts.entry(*key).or_default()[kind] += 1;
    }
    Ok(())
}
fn uncharge(owners: &[Owner], instances: u32, watches: u32) {
    let mut counts = COUNTS.lock();
    for key in owners {
        let n = counts.get_mut(key).expect("missing inotify charge");
        n[0] -= instances;
        n[1] -= watches;
        if *n == [0, 0] {
            counts.remove(key);
        }
    }
}

struct State {
    owners: Vec<Owner>,
    queue_limit: usize,
    watches: BTreeMap<i32, Watch>,
    next_wd: i32,
    queue: VecDeque<Event>,
    /// Events queued ever.
    queued: u64,
    /// The group's single overflow event sits somewhere in `queue`.
    overflow_queued: bool,
    nonblock: bool,
}

pub struct Inotify {
    state: SpinLock<State>,
    ino: u64,
    /// Readers blocked on an empty event queue.
    wait: crate::sched::WaitQueue,
}

/// Which watches an event is reported to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Route {
    /// `fsnotify_parent()`: the object's watch and its parent's.
    Both,
    /// `fsnotify_name()` directory-entry events: the parent only.
    Parent,
    /// `fsnotify_inode()`: the object's own watch only.
    Own,
}

static INSTANCES: SpinLock<Vec<Weak<Inotify>>> = SpinLock::new(Vec::new());
static ACTIVE_WATCHES: AtomicUsize = AtomicUsize::new(0);
/// Watched paths and how many watches name each one. Lock order: an
/// instance's `state` before `WATCHED`.
static WATCHED: SpinLock<BTreeMap<String, usize>> = SpinLock::new(BTreeMap::new());
/// Bumped whenever the set of watched paths changes, so open files can
/// cache whether their path is watched.
static GENERATION: AtomicU64 = AtomicU64::new(1);
/// `fsnotify_get_cookie()`: rename pairs share one, the first being 1.
static COOKIE: AtomicU32 = AtomicU32::new(0);

fn watched_insert(path: &str) {
    *WATCHED.lock().entry(String::from(path)).or_insert(0) += 1;
    ACTIVE_WATCHES.fetch_add(1, Ordering::Relaxed);
    GENERATION.fetch_add(1, Ordering::Release);
}

fn watched_remove(path: &str) {
    let mut watched = WATCHED.lock();
    if let Some(count) = watched.get_mut(path) {
        *count -= 1;
        if *count == 0 {
            watched.remove(path);
        }
    }
    drop(watched);
    ACTIVE_WATCHES.fetch_sub(1, Ordering::Relaxed);
    GENERATION.fetch_add(1, Ordering::Release);
}

/// `/a/b` -> (`/a`, `b`), `/b` -> (`/`, `b`); the root has no parent.
fn parent_of(path: &str) -> Option<(&str, &str)> {
    let index = path.rfind('/')?;
    let name = &path[index + 1..];
    if name.is_empty() {
        return None;
    }
    Some((if index == 0 { "/" } else { &path[..index] }, name))
}

fn is_within(path: &str, root: &str) -> bool {
    path == root
        || (path.len() > root.len()
            && path.starts_with(root)
            && (root == "/" || path.as_bytes()[root.len()] == b'/'))
}

/// Whether any watch names `root` or a path below it.
fn watched_within(root: &str) -> bool {
    if ACTIVE_WATCHES.load(Ordering::Relaxed) == 0 {
        return false;
    }
    WATCHED
        .lock()
        .range::<str, _>((
            core::ops::Bound::Included(root),
            core::ops::Bound::Unbounded,
        ))
        .take_while(|(path, _)| path.starts_with(root))
        .any(|(path, _)| is_within(path, root))
}

fn interested(path: &str, route: Route) -> bool {
    if ACTIVE_WATCHES.load(Ordering::Relaxed) == 0 || !path.starts_with('/') {
        return false;
    }
    let watched = WATCHED.lock();
    (route != Route::Parent && watched.contains_key(path))
        || (route != Route::Own
            && parent_of(path).is_some_and(|(parent, _)| watched.contains_key(parent)))
}

/// Current watch-set generation; see [`watched`].
pub fn generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}

/// Whether a file event on `path` would reach any watch. Callers that cache
/// the answer read [`generation`] first and recheck once it moves.
pub fn watched(path: &str) -> bool {
    interested(path, Route::Both)
}

impl State {
    /// `fsnotify_add_event()` with `inotify_merge()`.
    fn queue(&mut self, event: Event) {
        if self.queue.len() >= self.queue_limit {
            if !self.overflow_queued {
                self.overflow_queued = true;
                self.queued += 1;
                self.queue.push_back(Event {
                    wd: -1,
                    mask: IN_Q_OVERFLOW,
                    cookie: 0,
                    name: String::new(),
                });
            }
            return;
        }
        if let Some(last) = self.queue.back()
            && last.mask & IN_IGNORED == 0
            && last.mask == event.mask
            && last.wd == event.wd
            && last.name == event.name
        {
            return;
        }
        self.queued += 1;
        self.queue.push_back(event);
    }

    /// Drop the watch and report `IN_IGNORED` (`inotify_ignored_and_remove_idr()`).
    fn drop_watch(&mut self, wd: i32) {
        if let Some(watch) = self.watches.remove(&wd) {
            uncharge(&self.owners, 0, 1);
            watched_remove(&watch.path);
            self.queue(Event {
                wd,
                mask: IN_IGNORED,
                cookie: 0,
                name: String::new(),
            });
        }
    }
}

impl Inotify {
    pub fn create(nonblock: bool) -> Result<Arc<Self>, VfsError> {
        let mut ns = crate::sched::ns::current_ns_proxy().user.clone();
        let mut uid = crate::sched::current().map_or(0, |t| t.credentials().euid);
        let mut owners = Vec::new();
        loop {
            owners.push((ns.id, uid));
            let Some(parent) = ns.parent.clone() else {
                break;
            };
            uid = ns.owner_uid;
            ns = parent;
        }
        charge(&owners, 0)?;
        let instance = Arc::new(Self {
            state: SpinLock::new(State {
                owners,
                queue_limit: crate::vfs::procfs::MAX_QUEUED_EVENTS.get() as usize,
                watches: BTreeMap::new(),
                next_wd: 1,
                queue: VecDeque::new(),
                queued: 0,
                overflow_queued: false,
                nonblock,
            }),
            ino: vfs::tree::ino(),
            wait: crate::sched::WaitQueue::new(),
        });
        let mut instances = INSTANCES.lock();
        instances.retain(|weak| weak.strong_count() != 0);
        instances.push(Arc::downgrade(&instance));
        Ok(instance)
    }

    pub fn add_watch<'a>(
        &self,
        path: impl Into<vfs::PathRef<'a>>,
        mask: u32,
    ) -> Result<i32, VfsError> {
        // Linux inotify_add_watch(): only a mask with no ALL_INOTIFY_BITS bit
        // is invalid; event-type bits such as IN_ISDIR are accepted and
        // filtered out of the watch mask (inotify_arg_to_mask()).
        const ALL_INOTIFY_BITS: u32 =
            IN_ALL_EVENTS | IN_UNMOUNT | IN_Q_OVERFLOW | IN_IGNORED | IN_ISDIR | WATCH_FLAGS;
        if mask & ALL_INOTIFY_BITS == 0 {
            return Err(VfsError::InvalidArgument);
        }
        if mask & IN_MASK_ADD != 0 && mask & IN_MASK_CREATE != 0 {
            return Err(VfsError::InvalidArgument);
        }
        let (inode, resolved) = vfs::lookup_abs(path, mask & IN_DONT_FOLLOW == 0)?;
        if mask & IN_ONLYDIR != 0 && inode.metadata()?.kind != InodeKind::Directory {
            return Err(VfsError::NotADirectory);
        }
        vfs::permission::permission(&*inode, vfs::permission::MAY_READ)?;
        let events = (mask & IN_ALL_EVENTS) | (mask & IN_ONESHOT);
        let mut state = self.state.lock();
        if let Some((&wd, watch)) = state
            .watches
            .iter_mut()
            .find(|(_, watch)| watch.path == resolved)
        {
            if mask & IN_MASK_CREATE != 0 {
                return Err(VfsError::AlreadyExists);
            }
            watch.mask = if mask & IN_MASK_ADD != 0 {
                watch.mask | events
            } else {
                events
            };
            return Ok(wd);
        }
        let wd = state.next_wd;
        let next = state.next_wd.checked_add(1).ok_or(VfsError::NoSpace)?;
        charge(&state.owners, 1)?;
        state.next_wd = next;
        watched_insert(&resolved);
        state.watches.insert(
            wd,
            Watch {
                path: resolved,
                mask: events,
            },
        );
        Ok(wd)
    }

    pub fn remove_watch(&self, wd: i32) -> Result<(), VfsError> {
        let mut state = self.state.lock();
        if !state.watches.contains_key(&wd) {
            return Err(VfsError::InvalidArgument);
        }
        state.drop_watch(wd);
        drop(state);
        self.wait.wake_all();
        Ok(())
    }

    fn record(&self, path: &str, mask: u32, cookie: u32, route: Route) {
        let parent = parent_of(path);
        // inotify never reported IN_ISDIR with the self events.
        let mask = if mask & (IN_MOVE_SELF | IN_DELETE_SELF) != 0 {
            mask & !IN_ISDIR
        } else {
            mask
        };
        let mut state = self.state.lock();
        let mut queued: Vec<(i32, &str)> = Vec::new();
        // fsnotify_handle_event(): the parent's mark first, then the inode's.
        if route != Route::Own
            && let Some((directory, name)) = parent
        {
            for (&wd, watch) in state.watches.iter() {
                if watch.path == directory && watch.mask & mask & IN_ALL_EVENTS != 0 {
                    queued.push((wd, name));
                }
            }
        }
        if route != Route::Parent {
            for (&wd, watch) in state.watches.iter() {
                if watch.path == path && watch.mask & mask & IN_ALL_EVENTS != 0 {
                    queued.push((wd, ""));
                }
            }
        }
        for (wd, name) in queued {
            let Some(oneshot) = state.watches.get(&wd).map(|w| w.mask & IN_ONESHOT != 0) else {
                continue;
            };
            state.queue(Event {
                wd,
                mask: mask & REPORTED_BITS,
                cookie,
                name: String::from(name),
            });
            if oneshot {
                state.drop_watch(wd);
            }
        }
    }

    /// Drop every watch on `root` or below it, as their inodes are gone.
    fn forget(&self, root: &str) {
        let mut state = self.state.lock();
        let gone: Vec<i32> = state
            .watches
            .iter()
            .filter(|(_, watch)| is_within(&watch.path, root))
            .map(|(&wd, _)| wd)
            .collect();
        for wd in gone {
            state.drop_watch(wd);
        }
    }

    /// Watches follow their inode across a rename.
    fn relocate(&self, old: &str, new: &str) {
        let mut state = self.state.lock();
        for watch in state.watches.values_mut() {
            if is_within(&watch.path, old) {
                let moved = alloc::format!("{}{}", new, &watch.path[old.len()..]);
                watched_remove(&watch.path);
                watched_insert(&moved);
                watch.path = moved;
            }
        }
    }
}

impl Drop for Inotify {
    fn drop(&mut self) {
        let state = self.state.lock();
        uncharge(&state.owners, 1, state.watches.len() as u32);
        for watch in state.watches.values() {
            watched_remove(&watch.path);
        }
    }
}

fn instances() -> Vec<Arc<Inotify>> {
    INSTANCES.lock().iter().filter_map(Weak::upgrade).collect()
}

fn deliver(path: &str, mask: u32, cookie: u32, route: Route) {
    if !interested(path, route) {
        return;
    }
    for instance in instances() {
        instance.record(path, mask, cookie, route);
        instance.wait.wake_all();
        crate::ipc::wake_object(Arc::as_ptr(&instance));
    }
}

/// A file event on `path` (`fsnotify_parent()`); the caller includes
/// `IN_ISDIR` when the object is a directory. Cheap when nothing watches.
pub fn notify(path: &str, mask: u32) {
    deliver(path, mask, 0, Route::Both);
}

/// [`notify`] for an object whose type is only read when someone watches.
pub fn notify_inode(path: &str, mask: u32, inode: &dyn Inode) {
    if !interested(path, Route::Both) {
        return;
    }
    let is_dir = inode
        .metadata()
        .is_ok_and(|meta| meta.kind == InodeKind::Directory);
    notify(path, mask | if is_dir { IN_ISDIR } else { 0 });
}

/// `fsnotify_create()` / `fsnotify_mkdir()`: `path` was linked into its parent.
pub fn created(path: &str, is_dir: bool) {
    let mask = IN_CREATE | if is_dir { IN_ISDIR } else { 0 };
    deliver(path, mask, 0, Route::Parent);
}

/// `fsnotify_link()`: a new name `new` for the inode at `old`.
pub fn linked(old: &str, new: &str) {
    deliver(old, IN_ATTRIB, 0, Route::Own);
    deliver(new, IN_CREATE, 0, Route::Parent);
}

/// `fsnotify_inoderemove()`: the inode last named `path` is gone; its
/// watches see `IN_DELETE_SELF` and are dropped with `IN_IGNORED`.
fn removed(path: &str) {
    if !watched_within(path) {
        return;
    }
    deliver(path, IN_DELETE_SELF, 0, Route::Own);
    for instance in instances() {
        instance.forget(path);
        instance.wait.wake_all();
        crate::ipc::wake_object(Arc::as_ptr(&instance));
    }
}

/// `vfs_unlink()` / `vfs_rmdir()`: `fsnotify_link_count()` on a file, then
/// `d_delete_notify()`, whose `d_delete()` drops the last link's inode
/// (`fsnotify_inoderemove()`) before `fsnotify_delete()` tells the parent.
/// `links` is what the inode has left.
pub fn unlinked(path: &str, is_dir: bool, links: u32) {
    if !is_dir {
        deliver(path, IN_ATTRIB, 0, Route::Own);
    }
    if is_dir || links == 0 {
        removed(path);
    }
    let mask = IN_DELETE | if is_dir { IN_ISDIR } else { 0 };
    deliver(path, mask, 0, Route::Parent);
}

/// `fsnotify_move()` for `old` renamed to `new`. `replaced` describes the
/// inode `new` named before, as (is a directory, links it has left).
pub fn renamed(old: &str, new: &str, is_dir: bool, replaced: Option<(bool, u32)>) {
    if ACTIVE_WATCHES.load(Ordering::Relaxed) == 0 {
        return;
    }
    let cookie = COOKIE.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
    let isdir = if is_dir { IN_ISDIR } else { 0 };
    deliver(old, IN_MOVED_FROM | isdir, cookie, Route::Parent);
    deliver(new, IN_MOVED_TO | isdir, cookie, Route::Parent);
    if let Some((target_dir, _)) = replaced {
        deliver(
            new,
            IN_ATTRIB | if target_dir { IN_ISDIR } else { 0 },
            0,
            Route::Own,
        );
    }
    deliver(old, IN_MOVE_SELF, 0, Route::Own);
    if let Some((target_dir, links)) = replaced
        && (target_dir || links == 0)
    {
        removed(new);
    }
    if watched_within(old) {
        for instance in instances() {
            instance.relocate(old, new);
        }
    }
}

impl Inode for Inotify {
    fn metadata(&self) -> Result<Stat, VfsError> {
        Ok(Stat::simple(self.ino, InodeKind::CharDevice, 0o600, 0))
    }

    fn read_at(&self, _offset: u64, buffer: &mut [u8]) -> Result<usize, VfsError> {
        loop {
            {
                let mut state = self.state.lock();
                if let Some(first) = state.queue.front() {
                    if buffer.len() < encoded_len(first) {
                        return Err(VfsError::InvalidArgument);
                    }
                    let mut written = 0;
                    while let Some(event) = state.queue.front() {
                        let size = encoded_len(event);
                        if written + size > buffer.len() {
                            break;
                        }
                        encode(event, &mut buffer[written..written + size]);
                        written += size;
                        if let Some(event) = state.queue.pop_front()
                            && event.mask == IN_Q_OVERFLOW
                        {
                            state.overflow_queued = false;
                        }
                    }
                    return Ok(written);
                }
                if state.nonblock {
                    return Err(VfsError::WouldBlock);
                }
            }
            let ready = || !self.state.lock().queue.is_empty();
            if self.wait.wait_interruptible(ready) == crate::sched::WaitResult::Interrupted {
                return Err(VfsError::Interrupted);
            }
        }
    }

    fn poll_sources(&self, sources: &mut crate::ipc::pollwait::PollSources) {
        sources.object(self as *const Self);
    }

    fn poll_read_generation(&self) -> u64 {
        self.state.lock().queued
    }

    fn poll(&self) -> u32 {
        u32::from(!self.state.lock().queue.is_empty())
    }

    fn set_nonblock(&self, nonblock: bool) -> Result<(), VfsError> {
        self.state.lock().nonblock = nonblock;
        Ok(())
    }

    /// `FIONREAD` reports the bytes a read would return.
    fn ioctl(&self, cmd: u64, arg: u64) -> Result<u64, VfsError> {
        const FIONREAD: u64 = 0x541B;
        if cmd != FIONREAD {
            return Err(VfsError::NotATty);
        }
        let total: usize = self.state.lock().queue.iter().map(encoded_len).sum();
        crate::user::uaccess::write_value(arg, &(total as i32))?;
        Ok(0)
    }
}

/// `round_event_name_len()`: the name and its NUL padded to 16 bytes.
fn encoded_len(event: &Event) -> usize {
    if event.name.is_empty() {
        16
    } else {
        16 + (event.name.len() + 1).div_ceil(16) * 16
    }
}

fn encode(event: &Event, out: &mut [u8]) {
    out.fill(0);
    out[0..4].copy_from_slice(&event.wd.to_ne_bytes());
    out[4..8].copy_from_slice(&event.mask.to_ne_bytes());
    out[8..12].copy_from_slice(&event.cookie.to_ne_bytes());
    let length = out.len() as u32 - 16;
    out[12..16].copy_from_slice(&length.to_ne_bytes());
    out[16..16 + event.name.len()].copy_from_slice(event.name.as_bytes());
}

pub fn instance(fd: u64) -> Result<Arc<Inotify>, VfsError> {
    if fd > i32::MAX as u64 {
        return Err(VfsError::BadFileDescriptor);
    }
    let inode = vfs::current_fd_table()
        .read()
        .get(fd as usize)
        .ok_or(VfsError::BadFileDescriptor)?
        .file
        .inode
        .clone();
    let any: Arc<dyn core::any::Any + Send + Sync> = inode;
    any.downcast::<Inotify>()
        .map_err(|_| VfsError::InvalidArgument)
}
