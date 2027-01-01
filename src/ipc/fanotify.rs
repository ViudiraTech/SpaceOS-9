// Linux fs/notify/fanotify: descriptor events keep the inode and its mount
// alive even if the pathname is removed before the listener reads the event.
use crate::{
    sched::{self, WaitQueue, cap},
    sync::SpinLock,
    user::uaccess,
    vfs::{self, Inode, InodeKind, OpenFile, Stat, VfsError, abi},
};
use alloc::{
    collections::VecDeque,
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{AtomicUsize, Ordering};

const NONBLOCK: u32 = 2;
const UNLIMITED_QUEUE: u32 = 16;
const UNLIMITED_MARKS: u32 = 32;
const REPORT_TID: u32 = 256;
const MOUNT: u32 = 16;
const FILESYSTEM: u32 = 256;
const IGNORED: u32 = 32;
const SURVIVE_MODIFY: u32 = 64;
const ON_CHILD: u32 = 0x08000000;
const ONDIR: u32 = 0x40000000;
const OVERFLOW: u32 = 0x4000;
const EVENTS: u32 = 0x103b;
const RECORD: usize = 24;

static GROUPS: SpinLock<Vec<Weak<Group>>> = SpinLock::new(Vec::new());
static ACTIVE: AtomicUsize = AtomicUsize::new(0);

struct Mark {
    kind: u32,
    id: u64,
    sb: u64,
    path: String,
    mask: u32,
    ignore: u32,
    survive: bool,
}
struct Event {
    inode: Arc<dyn Inode>,
    mount: Arc<vfs::MountEntry>,
    path: String,
    ino: u64,
    mask: u32,
    pid: u64,
}
struct State {
    marks: Vec<Mark>,
    events: VecDeque<Event>,
    overflow: bool,
    nonblock: bool,
    sequence: u64,
}
struct Group {
    state: SpinLock<State>,
    flags: u32,
    open_flags: u32,
    ino: u64,
    wait: WaitQueue,
}
impl Drop for Group {
    fn drop(&mut self) {
        ACTIVE.fetch_sub(1, Ordering::Release);
    }
}
pub fn init(flags: u32, open_flags: u32) -> Result<i64, VfsError> {
    if !cap::current_capable(cap::CAP_SYS_ADMIN) {
        return Err(VfsError::NotPermitted);
    }
    if flags & !(1 | NONBLOCK | UNLIMITED_QUEUE | UNLIMITED_MARKS | REPORT_TID) != 0
        || open_flags
            & !(abi::O_ACCMODE
                | abi::O_CLOEXEC
                | abi::O_NONBLOCK
                | abi::O_LARGEFILE
                | abi::O_APPEND
                | abi::O_SYNC
                | abi::O_NOATIME
                | abi::O_DIRECT)
            != 0
        || open_flags & abi::O_ACCMODE == 3
    {
        return Err(VfsError::InvalidArgument);
    }
    let group = Arc::new(Group {
        state: SpinLock::new(State {
            marks: Vec::new(),
            events: VecDeque::new(),
            nonblock: flags & NONBLOCK != 0,
            overflow: false,
            sequence: 0,
        }),
        flags,
        open_flags,
        ino: vfs::tree::ino(),
        wait: WaitQueue::new(),
    });
    ACTIVE.fetch_add(1, Ordering::Release);
    {
        let mut groups = GROUPS.lock();
        groups.retain(|g| g.strong_count() != 0);
        groups.push(Arc::downgrade(&group));
    }
    let file = Arc::new(OpenFile::new(
        group,
        String::from("anon_inode:[fanotify]"),
        abi::O_RDWR
            | if flags & NONBLOCK != 0 {
                abi::O_NONBLOCK
            } else {
                0
            },
    ));
    super::alloc_file(file, flags & 1 != 0).map(i64::from)
}
fn fd_file(fd: i32) -> Result<Arc<OpenFile>, VfsError> {
    vfs::current_fd_table()
        .read()
        .get(fd as usize)
        .map(|e| e.file)
        .ok_or(VfsError::BadFileDescriptor)
}
pub fn mark(fd: i32, flags: u32, mask: u64, dirfd: i32, path: u64) -> Result<i64, VfsError> {
    let inode: Arc<dyn core::any::Any + Send + Sync> = fd_file(fd)?.inode.clone();
    let group = inode
        .downcast::<Group>()
        .map_err(|_| VfsError::InvalidArgument)?;
    let kind = flags & (MOUNT | FILESYSTEM);
    if kind == MOUNT | FILESYSTEM || flags & !0x1ff != 0 {
        return Err(VfsError::InvalidArgument);
    }
    let cmd = flags & (1 | 2 | 128);
    if cmd == 128 && flags == 128 | kind {
        group.state.lock().marks.retain(|m| m.kind != kind);
        return Ok(0);
    }
    if !matches!(cmd, 1 | 2) || mask == 0 || mask & !u64::from(EVENTS | ON_CHILD | ONDIR) != 0 {
        return Err(VfsError::InvalidArgument);
    }
    let mask = mask as u32;
    let (inode, path) = if path != 0 {
        let name = uaccess::string(path, 4096)?;
        let full = vfs::resolve_at_path(dirfd, &name)?;
        vfs::lookup_abs(&full, flags & 4 == 0)?
    } else if dirfd == abi::AT_FDCWD {
        vfs::lookup_abs(&vfs::current_cwd(), true)?
    } else {
        let file = fd_file(dirfd)?;
        (file.inode.clone(), file.abs_path.clone())
    };
    let meta = inode.metadata()?;
    if flags & 8 != 0 && meta.kind != InodeKind::Directory {
        return Err(VfsError::NotADirectory);
    }
    vfs::permission::access(&*inode, &path, 4, false)?;
    let mount = vfs::find_mount(&path)?.0;
    let sb = mount.sb.id;
    let id = match kind {
        MOUNT => mount.id,
        FILESYSTEM => sb,
        _ => meta.ino,
    };
    let mut state = group.state.lock();
    let marks = &mut state.marks;
    let index = match marks
        .iter()
        .position(|m| m.kind == kind && m.id == id && m.sb == sb)
    {
        Some(i) => i,
        None if cmd == 2 => return Err(VfsError::NotFound),
        None => {
            if marks.len() >= 8192 && group.flags & UNLIMITED_MARKS == 0 {
                return Err(VfsError::NoSpace);
            }
            marks.push(Mark {
                kind,
                id,
                sb,
                path,
                mask: 0,
                ignore: 0,
                survive: false,
            });
            marks.len() - 1
        }
    };
    let mark = &mut marks[index];
    let field = if flags & IGNORED != 0 {
        mark.survive = flags & SURVIVE_MODIFY != 0;
        &mut mark.ignore
    } else {
        &mut mark.mask
    };
    if cmd == 1 {
        *field |= mask
    } else {
        *field &= !mask
    }
    if mark.mask | mark.ignore == 0 {
        marks.swap_remove(index);
    }
    Ok(0)
}

pub fn notify(file: &OpenFile, mask: u32) {
    if ACTIVE.load(Ordering::Acquire) == 0
        || file.flags() & abi::O_PATH != 0
        || file.notification_fd
    {
        return;
    }
    let Some(mount) = file.mount.as_ref() else {
        return;
    };
    let Some((ino, is_dir)) = file.event_identity else {
        return;
    };
    let groups: Vec<_> = GROUPS.lock().iter().filter_map(Weak::upgrade).collect();
    for group in groups {
        let mut state = group.state.lock();
        let mut wanted = 0;
        let mut ignored = 0;
        for mark in &mut state.marks {
            if mark.sb != mount.sb.id {
                continue;
            }
            let matches = match mark.kind {
                FILESYSTEM => true,
                MOUNT => mount.id == mark.id,
                _ => {
                    ino == mark.id
                        || mark.mask & ON_CHILD != 0
                            && file.abs_path.rsplit_once('/').is_some_and(|(parent, _)| {
                                parent == mark.path.trim_end_matches('/')
                            })
                }
            };
            if !matches {
                continue;
            }
            if mask & 2 != 0 && !mark.survive {
                mark.ignore = 0
            }
            if !is_dir || mark.mask & ONDIR != 0 {
                wanted |= mark.mask;
            }
            ignored |= mark.ignore;
        }
        let sent = mask & wanted & !ignored & EVENTS;
        if sent == 0 {
            continue;
        }
        let pid = sched::with_current(|t| {
            if group.flags & REPORT_TID != 0 {
                t.ltid()
            } else {
                t.tgid()
            }
        })
        .unwrap_or(0);
        if let Some(last) = state.events.back_mut()
            && last.ino == ino
            && last.mount.id == mount.id
            && last.pid == pid
        {
            last.mask |= sent;
            continue;
        }
        if state.events.len() >= 16384 && group.flags & UNLIMITED_QUEUE == 0 {
            state.overflow = true
        } else {
            state.events.push_back(Event {
                inode: file.inode.clone(),
                mount: mount.clone(),
                path: file.abs_path.clone(),
                ino,
                mask: sent,
                pid,
            });
        }
        state.sequence = state.sequence.wrapping_add(1);
        drop(state);
        group.wait.wake_all();
        super::wake_object(Arc::as_ptr(&group));
    }
}

impl Inode for Group {
    fn metadata(&self) -> Result<Stat, VfsError> {
        Ok(Stat::simple(self.ino, InodeKind::CharDevice, 0o600, 0))
    }
    fn poll_sources(&self, sources: &mut super::pollwait::PollSources) {
        sources.object(self as *const Self);
    }
    fn poll(&self) -> u32 {
        let s = self.state.lock();
        u32::from(!s.events.is_empty() || s.overflow)
    }
    fn poll_read_generation(&self) -> u64 {
        self.state.lock().sequence
    }
    fn set_nonblock(&self, value: bool) -> Result<(), VfsError> {
        self.state.lock().nonblock = value;
        Ok(())
    }
    fn read_at(&self, _offset: u64, buf: &mut [u8]) -> Result<usize, VfsError> {
        if buf.len() < RECORD {
            return Err(VfsError::InvalidArgument);
        }
        let mut written = 0;
        while written + RECORD <= buf.len() {
            let mut state = self.state.lock();
            let (mask, fd, pid) = if let Some(event) = state.events.pop_front() {
                drop(state);
                let file = vfs::open_notification(
                    event.inode,
                    event.path,
                    event.mount,
                    self.open_flags & !abi::O_CLOEXEC,
                );
                let fd = match file
                    .and_then(|f| super::alloc_file(f, self.open_flags & abi::O_CLOEXEC != 0))
                {
                    Ok(fd) => fd,
                    Err(_) if written != 0 => break,
                    Err(e) => return Err(e),
                };
                (
                    event.mask,
                    fd,
                    sched::ns::current_ns_proxy().pid.nr(event.pid) as u32,
                )
            } else if state.overflow {
                state.overflow = false;
                (OVERFLOW, -1, 0)
            } else {
                if written != 0 {
                    break;
                }
                if state.nonblock {
                    return Err(VfsError::WouldBlock);
                }
                drop(state);
                if self.wait.wait_interruptible(|| self.poll() != 0)
                    == sched::WaitResult::Interrupted
                {
                    return Err(VfsError::Interrupted);
                }
                continue;
            };
            let record = &mut buf[written..written + RECORD];
            record[..8].copy_from_slice(&[24, 0, 0, 0, 3, 0, 24, 0]);
            record[8..16].copy_from_slice(&u64::from(mask).to_ne_bytes());
            record[16..20].copy_from_slice(&fd.to_ne_bytes());
            record[20..24].copy_from_slice(&pid.to_ne_bytes());
            written += RECORD;
        }
        Ok(written)
    }
}
