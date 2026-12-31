//! Landlock filesystem rules. A domain snapshots each ruleset on restriction.
use crate::{
    sched,
    sync::SpinLock,
    user::uaccess,
    vfs::{self, FdEntry, Inode, InodeKind, OpenFile, Stat, VfsError as E, abi},
};
use alloc::{sync::Arc, vec::Vec};

const RIGHTS: u64 = (1 << 13) - 1;
pub const EXEC: u64 = 1;
pub const WRITE: u64 = 2;
pub const READ: u64 = 4;
pub const READ_DIR: u64 = 8;
pub const REMOVE_DIR: u64 = 16;
pub const REMOVE_FILE: u64 = 32;
pub fn make(kind: InodeKind) -> u64 {
    1 << match kind {
        InodeKind::CharDevice => 6,
        InodeKind::Directory => 7,
        InodeKind::Regular => 8,
        InodeKind::Socket => 9,
        InodeKind::Fifo => 10,
        InodeKind::BlockDevice => 11,
        InodeKind::Symlink => 12,
    }
}
#[derive(Clone)]
struct Rule {
    sb: u64,
    ino: u64,
    allowed: u64,
    // Keep the referenced object alive for the life of the rule.
    _anchor: Arc<dyn Inode>,
}
#[derive(Clone)]
struct Layer {
    handled: u64,
    rules: Vec<Rule>,
}
#[derive(Clone, Default)]
pub(crate) struct Domain(Vec<Layer>);
struct Ruleset {
    ino: u64,
    layer: SpinLock<Layer>,
}
impl Inode for Ruleset {
    fn metadata(&self) -> Result<Stat, E> {
        Ok(Stat::simple(self.ino, InodeKind::Regular, 0o600, 0))
    }
}
fn ruleset(fd: i32) -> Result<Arc<Ruleset>, E> {
    let file = super::get_open_file(fd)?;
    let any: Arc<dyn core::any::Any + Send + Sync> = file.file.inode.clone();
    any.downcast().map_err(|_| E::BadFileDescriptor)
}
pub fn create(ptr: u64, size: u64, flags: u32) -> Result<i64, E> {
    if flags == 1 && ptr == 0 && size == 0 {
        return Ok(1);
    }
    if flags != 0 || size < 8 {
        return Err(E::InvalidArgument);
    }
    if size > 4096 {
        return Err(E::TooBig);
    }
    let mut bytes = alloc::vec![0;size as usize];
    uaccess::read(ptr, &mut bytes)?;
    if bytes[8..].iter().any(|b| *b != 0) {
        return Err(E::TooBig);
    }
    let handled = u64::from_ne_bytes(bytes[..8].try_into().unwrap());
    if handled == 0 {
        return Ok(-42);
    }
    if handled & !RIGHTS != 0 {
        return Err(E::InvalidArgument);
    }
    let inode = Arc::new(Ruleset {
        ino: vfs::tree::ino(),
        layer: SpinLock::new(Layer {
            handled,
            rules: Vec::new(),
        }),
    });
    let file = Arc::new(OpenFile::new(
        inode,
        "anon_inode:[landlock-ruleset]".into(),
        abi::O_RDWR,
    ));
    Ok(vfs::fd::install(
        0,
        FdEntry {
            file,
            cloexec: true,
        },
    )? as i64)
}
pub fn add(fd: i32, kind: u32, ptr: u64, flags: u32) -> Result<i64, E> {
    if flags != 0 || kind != 1 {
        return Err(E::InvalidArgument);
    }
    let set = ruleset(fd)?;
    let allowed = uaccess::read_value::<u64>(ptr)?;
    if allowed == 0 {
        return Ok(-42);
    }
    if allowed & !set.layer.lock().handled != 0 {
        return Err(E::InvalidArgument);
    }
    let anchor = super::get_open_file(uaccess::read_value::<i32>(
        ptr.checked_add(8).ok_or(E::Fault)?,
    )?)?
    .file;
    let st = anchor.inode.metadata()?;
    if st.kind != InodeKind::Directory && allowed & !(EXEC | READ | WRITE) != 0 {
        return Err(E::InvalidArgument);
    }
    if !anchor.abs_path.starts_with('/') {
        return Err(E::BadFileDescriptor);
    }
    let sb = vfs::find_mount(&anchor.abs_path)?.0.sb.id;
    set.layer.lock().rules.push(Rule {
        sb,
        ino: st.ino,
        allowed,
        _anchor: anchor.inode.clone(),
    });
    Ok(0)
}
pub fn restrict(fd: i32, flags: u32) -> Result<i64, E> {
    if flags != 0 {
        return Err(E::InvalidArgument);
    }
    let task = sched::current().ok_or(E::NotPermitted)?;
    if !task.no_new_privs() && !sched::cap::current_capable(sched::cap::CAP_SYS_ADMIN) {
        return Err(E::NotPermitted);
    }
    let layer = ruleset(fd)?.layer.lock().clone();
    let mut domain = task.lock().landlock.as_deref().cloned().unwrap_or_default();
    if domain.0.len() >= 16 {
        return Ok(-7);
    }
    domain.0.push(layer);
    task.lock().landlock = Some(Arc::new(domain));
    Ok(0)
}
pub fn restricted() -> bool {
    sched::current().is_some_and(|task| task.lock().landlock.is_some())
}
pub fn check(path: &str, ino: u64, access: u64) -> Result<(), E> {
    let Some(domain) = sched::current().and_then(|task| task.lock().landlock.clone()) else {
        return Ok(());
    };
    let mut masks: Vec<_> = domain.0.iter().map(|l| l.handled & access).collect();
    let mut current = path;
    let mut id = ino;
    while masks.iter().any(|m| *m != 0) {
        let sb = vfs::find_mount(current)?.0.sb.id;
        for (mask, layer) in masks.iter_mut().zip(&domain.0) {
            for rule in &layer.rules {
                if rule.sb == sb && rule.ino == id {
                    *mask &= !rule.allowed;
                }
            }
        }
        if masks.iter().all(|m| *m == 0) {
            break;
        }
        if current == "/" {
            return Err(E::PermissionDenied);
        }
        let Some((parent, _)) = current.rsplit_once('/') else {
            return Err(E::PermissionDenied);
        };
        current = if parent.is_empty() { "/" } else { parent };
        id = vfs::lookup_abs(current, true)?.0.metadata()?.ino;
    }
    Ok(())
}
