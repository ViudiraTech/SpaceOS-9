// Linux SysV IPC. Each IPC namespace owns its objects. Waiters keep an
// object alive across IPC_RMID, but cannot operate on a replacement.
use crate::{
    sched::{self, WaitQueue, WaitResult, cap, ns},
    sync::Mutex,
    user::uaccess,
    vfs::abi,
};
use alloc::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use core::sync::atomic::{AtomicU64, Ordering};

type Result<T> = core::result::Result<T, i64>;
const IPC_CREAT: u32 = 0o1000;
const IPC_EXCL: u32 = 0o2000;
const NOWAIT: u32 = 0o4000;
const SEM_UNDO: u16 = 0o10000;
const EIDRM: i64 = 43;
const ENOMSG: i64 = 42;
const MSGMAX: usize = 8192;
const MSGMNB: usize = 16384;
const SEMMSL: usize = 32000;
const SEMOPM: usize = 500;
const MAX_IDS: i32 = 32000;

fn now() -> u64 {
    crate::time::realtime_micros() / 1_000_000
}
fn pid() -> u64 {
    sched::with_current(|task| task.tgid()).unwrap_or(0)
}
fn local_pid(id: u64) -> u32 {
    ns::current_ns_proxy().pid.nr(id) as u32
}
fn read<T: uaccess::UserPod>(addr: u64) -> Result<T> {
    uaccess::read_value(addr).map_err(|e| e.to_errno())
}
fn write(addr: u64, data: &[u8]) -> Result<i64> {
    uaccess::write(addr, data).map_err(|e| e.to_errno())?;
    Ok(0)
}

#[derive(Clone, Copy)]
#[repr(C)]
struct Perm {
    key: i32,
    uid: u32,
    gid: u32,
    cuid: u32,
    cgid: u32,
    mode: u32,
    seq: u32,
    pad: u32,
    unused: [u64; 2],
}
// SAFETY: explicitly padded ipc64_perm, integer fields only.
unsafe impl uaccess::UserPod for Perm {}
impl Perm {
    fn access(&self, want: u32) -> Result<()> {
        let task = sched::current().ok_or(-abi::ESRCH)?;
        let cred = task.credentials();
        let bits = if [self.uid, self.cuid].contains(&cred.euid) {
            self.mode >> 6
        } else if [self.gid, self.cgid]
            .iter()
            .any(|&gid| gid == cred.egid || task.groups().contains(&gid))
        {
            self.mode >> 3
        } else {
            self.mode
        };
        if want & !bits != 0 && !cap::current_capable(cap::CAP_IPC_OWNER) {
            return Err(-abi::EACCES);
        }
        Ok(())
    }
    fn owner(&self) -> Result<()> {
        let uid = sched::current().ok_or(-abi::ESRCH)?.credentials().euid;
        if uid == self.uid || uid == self.cuid || cap::current_capable(cap::CAP_SYS_ADMIN) {
            Ok(())
        } else {
            Err(-abi::EPERM)
        }
    }
    fn export(&self) -> Perm {
        Perm {
            uid: ns::uid_to_user(self.uid),
            gid: ns::gid_to_user(self.gid),
            cuid: ns::uid_to_user(self.cuid),
            cgid: ns::gid_to_user(self.cgid),
            ..*self
        }
    }
    fn update(&mut self, input: Perm) -> Result<()> {
        self.owner()?;
        let uid = ns::uid_from_user(input.uid).ok_or(-abi::EINVAL)?;
        let gid = ns::gid_from_user(input.gid).ok_or(-abi::EINVAL)?;
        self.uid = uid;
        self.gid = gid;
        self.mode = input.mode & 0o777;
        Ok(())
    }
}
struct State<T> {
    perm: Perm,
    ctime: u64,
    removed: bool,
    data: T,
}
struct Object<T> {
    state: Mutex<State<T>>,
    changed: WaitQueue,
}
struct Table<T> {
    objects: BTreeMap<i32, Arc<Object<T>>>,
    next: i32,
}
impl<T> Table<T> {
    fn new() -> Self {
        Self {
            objects: BTreeMap::new(),
            next: 0,
        }
    }
    fn get(&self, id: i32) -> Result<Arc<Object<T>>> {
        self.objects.get(&id).cloned().ok_or(-abi::EINVAL)
    }
    fn by_index(&self, index: i32) -> Result<i32> {
        self.objects
            .keys()
            .find(|&&id| id & 32767 == index)
            .copied()
            .ok_or(-abi::EINVAL)
    }
    fn create(
        &mut self,
        key: i32,
        flags: u32,
        check: impl Fn(&T) -> Result<()>,
        make: impl FnOnce() -> Result<T>,
    ) -> Result<i64> {
        if key != 0 {
            for (&id, item) in &self.objects {
                let s = item.state.lock();
                if s.perm.key != key {
                    continue;
                }
                if flags & (IPC_CREAT | IPC_EXCL) == IPC_CREAT | IPC_EXCL {
                    return Err(-abi::EEXIST);
                }
                check(&s.data)?;
                s.perm.access((flags | flags >> 3 | flags >> 6) & 7)?;
                return Ok(id as i64);
            }
            if flags & IPC_CREAT == 0 {
                return Err(-abi::ENOENT);
            }
        }
        if self.objects.len() >= MAX_IDS as usize {
            return Err(-abi::ENOSPC);
        }
        let cred = sched::current().ok_or(-abi::ESRCH)?.credentials();
        let data = make()?;
        let id = loop {
            let id = self.next;
            self.next = self.next.wrapping_add(1) & i32::MAX;
            if id & 32767 < MAX_IDS && self.by_index(id & 32767).is_err() {
                break id;
            }
        };
        let perm = Perm {
            key,
            uid: cred.euid,
            gid: cred.egid,
            cuid: cred.euid,
            cgid: cred.egid,
            mode: flags & 0o777,
            seq: (id >> 15) as u32,
            pad: 0,
            unused: [0; 2],
        };
        let state = State {
            perm,
            ctime: now(),
            removed: false,
            data,
        };
        self.objects.insert(
            id,
            Arc::new(Object {
                state: Mutex::new(state),
                changed: WaitQueue::new(),
            }),
        );
        Ok(id as i64)
    }
    fn remove(&mut self, id: i32) -> Result<i64> {
        let obj = self.get(id)?;
        let mut s = obj.state.lock();
        s.perm.owner()?;
        s.removed = true;
        self.objects.remove(&id);
        drop(s);
        obj.changed.wake_all();
        Ok(0)
    }
}
pub struct Ipc {
    messages: Mutex<Table<Queue>>,
    sems: Mutex<Table<Set>>,
}
impl Ipc {
    pub fn new() -> Self {
        Self {
            messages: Mutex::new(Table::new()),
            sems: Mutex::new(Table::new()),
        }
    }
}
impl<T> Object<T> {
    fn attempt<R>(
        &self,
        want: u32,
        deadline: Option<u64>,
        mut op: impl FnMut(&mut T) -> Result<Option<R>>,
    ) -> Result<R> {
        let mut result = None;
        let status = self.changed.wait_event(
            || {
                let mut s = self.state.lock();
                if s.removed {
                    result = Some(Err(-EIDRM));
                    return true;
                }
                result = s
                    .perm
                    .access(want)
                    .and_then(|_| op(&mut s.data))
                    .transpose();
                result.is_some()
            },
            true,
            deadline,
        );
        match status {
            WaitResult::Interrupted => Err(-abi::EINTR),
            WaitResult::TimedOut => Err(-abi::EAGAIN),
            WaitResult::Ready => {
                let value = result.unwrap()?;
                self.changed.wake_all();
                Ok(value)
            }
        }
    }
}

#[derive(Clone)]
struct Message {
    kind: i64,
    body: Vec<u8>,
}
#[derive(Default)]
struct Queue {
    messages: VecDeque<Message>,
    bytes: usize,
    limit: usize,
    stime: u64,
    rtime: u64,
    sender: u64,
    receiver: u64,
}
pub fn msgget(key: i32, flags: u32) -> Result<i64> {
    ns::current_ns_proxy().ipc.sysv.messages.lock().create(
        key,
        flags,
        |_| Ok(()),
        || {
            Ok(Queue {
                limit: MSGMNB,
                ..Default::default()
            })
        },
    )
}
pub fn msgsnd(id: i32, ptr: u64, len: usize, flags: u32) -> Result<i64> {
    if len > MSGMAX || id < 0 {
        return Err(-abi::EINVAL);
    }
    let kind = read::<i64>(ptr)?;
    if kind <= 0 {
        return Err(-abi::EINVAL);
    }
    let mut body = vec![0; len];
    uaccess::read(ptr + 8, &mut body).map_err(|e| e.to_errno())?;
    let obj = ns::current_ns_proxy().ipc.sysv.messages.lock().get(id)?;
    obj.attempt(2, None, |q| {
        if q.bytes + len > q.limit || q.messages.len() >= q.limit {
            return if flags & NOWAIT != 0 {
                Err(-abi::EAGAIN)
            } else {
                Ok(None)
            };
        }
        q.messages.push_back(Message {
            kind,
            body: core::mem::take(&mut body),
        });
        q.bytes += len;
        q.stime = now();
        q.sender = pid();
        Ok(Some(0))
    })
}
pub fn msgrcv(id: i32, ptr: u64, len: usize, kind: i64, flags: u32) -> Result<i64> {
    const NOERROR: u32 = 0o10000;
    const EXCEPT: u32 = 0o20000;
    const COPY: u32 = 0o40000;
    let copy = flags & COPY != 0;
    if len > isize::MAX as usize || copy && flags & (EXCEPT | NOWAIT) != NOWAIT {
        return Err(-abi::EINVAL);
    }
    let obj = ns::current_ns_proxy().ipc.sysv.messages.lock().get(id)?;
    let msg = obj.attempt(4, None, |q| {
        let index = if copy {
            ((kind as usize) < q.messages.len()).then_some(kind as usize)
        } else if kind < 0 {
            q.messages
                .iter()
                .enumerate()
                .filter(|(_, m)| m.kind <= kind.saturating_abs())
                .min_by_key(|(_, m)| m.kind)
                .map(|(i, _)| i)
        } else {
            q.messages
                .iter()
                .position(|m| kind == 0 || (m.kind == kind) != (flags & EXCEPT != 0))
        };
        let Some(i) = index else {
            return if flags & NOWAIT != 0 {
                Err(-ENOMSG)
            } else {
                Ok(None)
            };
        };
        if q.messages[i].body.len() > len && flags & NOERROR == 0 {
            return Err(-abi::E2BIG);
        }
        if copy {
            return Ok(Some(q.messages[i].clone()));
        }
        let msg = q.messages.remove(i).unwrap();
        q.bytes -= msg.body.len();
        q.rtime = now();
        q.receiver = pid();
        Ok(Some(msg))
    })?;
    let size = len.min(msg.body.len());
    write(ptr, &msg.kind.to_ne_bytes())?;
    write(ptr + 8, &msg.body[..size])?;
    Ok(size as i64)
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MsgDs {
    perm: Perm,
    stime: u64,
    rtime: u64,
    ctime: u64,
    bytes: u64,
    count: u64,
    limit: u64,
    sender: u32,
    receiver: u32,
    unused: [u64; 2],
}
// SAFETY: ipc64_perm followed by aligned integers, no padding.
unsafe impl uaccess::UserPod for MsgDs {}
pub fn msgctl(mut id: i32, cmd: u32, ptr: u64) -> Result<i64> {
    let ns = ns::current_ns_proxy();
    let mut table = ns.ipc.sysv.messages.lock();
    match cmd {
        0 => return table.remove(id),
        3 | 12 => {
            let mut info = [
                MAX_IDS * 16,
                16384,
                MSGMAX as i32,
                MSGMNB as i32,
                MAX_IDS,
                16,
                16384,
                65535,
            ];
            if cmd == 12 {
                info[0] = table.objects.len() as i32;
                info[1] = 0;
                info[6] = 0;
                for obj in table.objects.values() {
                    let s = obj.state.lock();
                    info[1] += s.data.messages.len() as i32;
                    info[6] += s.data.bytes as i32;
                }
            }
            let max = table.objects.keys().map(|id| id & 32767).max().unwrap_or(0);
            drop(table);
            uaccess::write_value(ptr, &info).map_err(|e| e.to_errno())?;
            return Ok(max as i64);
        }
        11 | 13 => id = table.by_index(id)?,
        1 | 2 => {}
        _ => return Err(-abi::EINVAL),
    }
    let obj = table.get(id)?;
    drop(table);
    if cmd == 1 {
        let input = read::<MsgDs>(ptr)?;
        let mut s = obj.state.lock();
        if s.removed {
            return Err(-EIDRM);
        }
        if input.limit > MSGMNB as u64 && !cap::current_capable(cap::CAP_SYS_RESOURCE) {
            return Err(-abi::EPERM);
        }
        s.perm.update(input.perm)?;
        s.data.limit = input.limit as usize;
        s.ctime = now();
        drop(s);
        obj.changed.wake_all();
        return Ok(0);
    }
    let s = obj.state.lock();
    if s.removed {
        return Err(-EIDRM);
    }
    if cmd != 13 {
        s.perm.access(4)?
    }
    let q = &s.data;
    let out = MsgDs {
        perm: s.perm.export(),
        stime: q.stime,
        rtime: q.rtime,
        ctime: s.ctime,
        bytes: q.bytes as u64,
        count: q.messages.len() as u64,
        limit: q.limit as u64,
        sender: local_pid(q.sender),
        receiver: local_pid(q.receiver),
        unused: [0; 2],
    };
    drop(s);
    uaccess::write_value(ptr, &out).map_err(|e| e.to_errno())?;
    Ok(if cmd == 2 { 0 } else { id as i64 })
}

#[derive(Default, Clone, Copy)]
struct Semaphore {
    value: i32,
    pid: u64,
}
struct Set {
    values: Vec<Semaphore>,
    otime: u64,
    blocked: BTreeMap<u64, (usize, bool)>,
    adjustments: BTreeMap<(u64, usize), i32>,
}

// CLONE_SYSVSEM shares the same undo list until its last task exits.
// Weak object references prevent stale IDs from adjusting a reused set.
pub struct Undo {
    id: u64,
    sets: Mutex<BTreeMap<usize, Weak<Object<Set>>>>,
}
impl Undo {
    pub fn new() -> Arc<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Arc::new(Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            sets: Mutex::new(BTreeMap::new()),
        })
    }
}
impl Drop for Undo {
    fn drop(&mut self) {
        for weak in self.sets.lock().values() {
            let Some(obj) = weak.upgrade() else { continue };
            let mut state = obj.state.lock();
            if state.removed {
                continue;
            }
            let set = &mut state.data;
            let mut changed = false;
            set.adjustments.retain(|&(owner, index), adj| {
                if owner != self.id {
                    return true;
                }
                let sem = &mut set.values[index];
                sem.value = (sem.value + *adj).clamp(0, 32767);
                sem.pid = pid();
                changed = true;
                false
            });
            if changed {
                set.otime = now();
                drop(state);
                obj.changed.wake_all();
            }
        }
    }
}
pub fn semget(key: i32, n: i32, flags: u32) -> Result<i64> {
    if n < 0 || n as usize > SEMMSL {
        return Err(-abi::EINVAL);
    }
    ns::current_ns_proxy().ipc.sysv.sems.lock().create(
        key,
        flags,
        |set| {
            if n as usize > set.values.len() {
                Err(-abi::EINVAL)
            } else {
                Ok(())
            }
        },
        || {
            if n == 0 {
                return Err(-abi::EINVAL);
            }
            Ok(Set {
                values: vec![Semaphore::default(); n as usize],
                otime: 0,
                blocked: BTreeMap::new(),
                adjustments: BTreeMap::new(),
            })
        },
    )
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Operation {
    number: u16,
    delta: i16,
    flags: u16,
}
// SAFETY: three contiguous 16-bit integers.
unsafe impl uaccess::UserPod for Operation {}
pub fn semop(id: i32, ptr: u64, count: usize, timeout: u64) -> Result<i64> {
    if count == 0 || id < 0 {
        return Err(-abi::EINVAL);
    }
    if count > SEMOPM {
        return Err(-abi::E2BIG);
    }
    let deadline = if timeout == 0 {
        None
    } else {
        let [sec, nsec] = read::<[u64; 2]>(timeout)?;
        if sec > i64::MAX as u64 || nsec >= 1_000_000_000 {
            return Err(-abi::EINVAL);
        }
        Some(
            crate::time::uptime_micros()
                .saturating_add(sec.saturating_mul(1_000_000))
                .saturating_add(nsec.div_ceil(1000)),
        )
    };
    let mut ops = Vec::with_capacity(count);
    for i in 0..count {
        ops.push(read::<Operation>(
            ptr.checked_add((i * 6) as u64).ok_or(-abi::EFAULT)?,
        )?);
    }
    let obj = ns::current_ns_proxy().ipc.sysv.sems.lock().get(id)?;
    let task = sched::current().ok_or(-abi::ESRCH)?;
    let tid = task.tid();
    let undo = task.lock().sem_undo.clone().ok_or(-abi::ESRCH)?;
    if ops.iter().any(|op| op.flags & SEM_UNDO != 0) {
        undo.sets
            .lock()
            .insert(Arc::as_ptr(&obj) as usize, Arc::downgrade(&obj));
    }
    let want = if ops.iter().any(|op| op.delta != 0) {
        2
    } else {
        4
    };
    let result = obj.attempt(want, deadline, |set| {
        set.blocked.remove(&tid);
        if ops.iter().any(|op| op.number as usize >= set.values.len()) {
            return Err(-abi::EFBIG);
        }
        // Stage only touched indices. Repeated indices see previous operations
        // in this vector. No mutation is visible until all tests succeed.
        let mut updates = BTreeMap::new();
        for op in &ops {
            let i = op.number as usize;
            let (value, adj) = updates.entry(i).or_insert_with(|| {
                (
                    set.values[i].value,
                    *set.adjustments.get(&(undo.id, i)).unwrap_or(&0),
                )
            });
            let delta = i32::from(op.delta);
            if delta == 0 && *value != 0 || *value + delta < 0 {
                if op.flags & NOWAIT as u16 != 0 {
                    return Err(-abi::EAGAIN);
                }
                set.blocked.insert(tid, (i, delta == 0));
                return Ok(None);
            }
            *value += delta;
            if *value > 32767 {
                return Err(-abi::ERANGE);
            }
            if op.flags & SEM_UNDO != 0 {
                *adj -= delta;
                if !(-32768..=32767).contains(adj) {
                    return Err(-abi::ERANGE);
                }
            }
        }
        let caller = pid();
        for (i, (value, adj)) in updates {
            set.values[i] = Semaphore { value, pid: caller };
            if adj != 0 {
                set.adjustments.insert((undo.id, i), adj);
            } else {
                set.adjustments.remove(&(undo.id, i));
            }
        }
        set.otime = now();
        Ok(Some(0))
    });
    if result.is_err() {
        obj.state.lock().data.blocked.remove(&tid);
    }
    result
}

#[derive(Clone, Copy)]
#[repr(C)]
struct SemDs {
    perm: Perm,
    otime: u64,
    #[cfg(target_arch = "x86_64")]
    unused1: u64,
    ctime: u64,
    #[cfg(target_arch = "x86_64")]
    unused2: u64,
    nsems: u64,
    unused: [u64; 2],
}
// SAFETY: aligned ipc64_perm followed only by u64 fields.
unsafe impl uaccess::UserPod for SemDs {}
pub fn semctl(mut id: i32, num: usize, cmd: u32, arg: u64) -> Result<i64> {
    let ns = ns::current_ns_proxy();
    let mut table = ns.ipc.sysv.sems.lock();
    match cmd {
        0 => return table.remove(id),
        3 | 19 => {
            let total = MAX_IDS * SEMMSL as i32;
            let mut info = [
                total,
                MAX_IDS,
                total,
                total,
                SEMMSL as i32,
                SEMOPM as i32,
                SEMOPM as i32,
                20,
                32767,
                32767,
            ];
            if cmd == 19 {
                info[7] = table.objects.len() as i32;
                info[9] = table
                    .objects
                    .values()
                    .map(|o| o.state.lock().data.values.len() as i32)
                    .sum();
            }
            let max = table.objects.keys().map(|id| id & 32767).max().unwrap_or(0);
            drop(table);
            uaccess::write_value(arg, &info).map_err(|e| e.to_errno())?;
            return Ok(max as i64);
        }
        18 | 20 => id = table.by_index(id)?,
        1 | 2 | 11..=17 => {}
        _ => return Err(-abi::EINVAL),
    }
    let obj = table.get(id)?;
    drop(table);
    let mut s = obj.state.lock();
    if s.removed {
        return Err(-EIDRM);
    }
    let count = s.data.values.len();
    if cmd == 1 {
        drop(s);
        let input = read::<SemDs>(arg)?;
        s = obj.state.lock();
        if s.removed {
            return Err(-EIDRM);
        }
        s.perm.update(input.perm)?;
        s.ctime = now();
        drop(s);
        obj.changed.wake_all();
        return Ok(0);
    }
    if cmd != 20 {
        s.perm.access(if cmd == 16 || cmd == 17 { 2 } else { 4 })?
    }
    match cmd {
        2 | 18 | 20 => {
            let out = SemDs {
                perm: s.perm.export(),
                otime: s.data.otime,
                ctime: s.ctime,
                nsems: count as u64,
                unused: [0; 2],
                #[cfg(target_arch = "x86_64")]
                unused1: 0,
                #[cfg(target_arch = "x86_64")]
                unused2: 0,
            };
            drop(s);
            uaccess::write_value(arg, &out).map_err(|e| e.to_errno())?;
            return Ok(if cmd == 2 { 0 } else { id as i64 });
        }
        13 => {
            let bytes = s
                .data
                .values
                .iter()
                .flat_map(|sem| (sem.value as u16).to_ne_bytes())
                .collect::<Vec<_>>();
            drop(s);
            return write(arg, &bytes);
        }
        17 => {
            drop(s);
            let mut bytes = vec![0; count * 2];
            uaccess::read(arg, &mut bytes).map_err(|e| e.to_errno())?;
            let values = bytes
                .chunks_exact(2)
                .map(|b| u16::from_ne_bytes([b[0], b[1]]) as i32)
                .collect::<Vec<_>>();
            if values.iter().any(|&v| v > 32767) {
                return Err(-abi::ERANGE);
            }
            s = obj.state.lock();
            if s.removed {
                return Err(-EIDRM);
            }
            s.perm.access(2)?;
            let caller = pid();
            for (sem, value) in s.data.values.iter_mut().zip(values) {
                *sem = Semaphore { value, pid: caller };
            }
            s.data.adjustments.clear();
        }
        _ if num >= count => return Err(-abi::EINVAL),
        11 => return Ok(local_pid(s.data.values[num].pid) as i64),
        12 => return Ok(s.data.values[num].value as i64),
        14 | 15 => {
            return Ok(s
                .data
                .blocked
                .values()
                .filter(|&&entry| entry == (num, cmd == 15))
                .count() as i64);
        }
        16 => {
            let value = arg as i32;
            if !(0..=32767).contains(&value) {
                return Err(-abi::ERANGE);
            }
            s.data.values[num] = Semaphore { value, pid: pid() };
            s.data.adjustments.retain(|&(_, index), _| index != num);
        }
        _ => return Err(-abi::EINVAL),
    }
    s.ctime = now();
    drop(s);
    obj.changed.wake_all();
    Ok(0)
}
