//! Linux VM_ACCOUNT. Commit is a promise of backing store, independent of RSS.
//! Serialize admission with policy changes and with concurrent allocating CPUs.
use crate::{block::zram, sched::cap, sync::SpinLock, vfs::VfsError};
const KB: u64 = super::pmm::PAGE_SIZE / 1024;
struct Policy {
    mode: u64,
    ratio: u64,
    kbytes: u64,
    admin: u64,
    user: u64,
    committed: u64,
}
static VM: SpinLock<Policy> = SpinLock::new(Policy {
    mode: 0,
    ratio: 50,
    kbytes: 0,
    admin: 0,
    user: 0,
    committed: 0,
});

pub(crate) fn init() {
    let free = super::pmm::stats().free as u64 * KB;
    let mut vm = VM.lock();
    vm.admin = (free / 32).min(8192);
    vm.user = (free / 32).min(131072);
}
pub(crate) fn read(name: &str) -> Result<u64, VfsError> {
    let vm = VM.lock();
    Ok(match name {
        "overcommit_memory" => vm.mode,
        "overcommit_ratio" => vm.ratio,
        "overcommit_kbytes" => vm.kbytes,
        "admin_reserve_kbytes" => vm.admin,
        "user_reserve_kbytes" => vm.user,
        _ => return Err(VfsError::NotFound),
    })
}
pub(crate) fn write(name: &str, b: &[u8]) -> Result<usize, VfsError> {
    let v = core::str::from_utf8(b)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .ok_or(VfsError::InvalidArgument)?;
    let mut vm = VM.lock();
    match name {
        "overcommit_memory" if v <= 2 => vm.mode = v,
        "overcommit_ratio" if v <= i32::MAX as u64 => {
            vm.ratio = v;
            vm.kbytes = 0;
        }
        "overcommit_kbytes" => {
            vm.kbytes = v;
            vm.ratio = 0;
        }
        "admin_reserve_kbytes" => vm.admin = v,
        "user_reserve_kbytes" => vm.user = v,
        _ => return Err(VfsError::InvalidArgument),
    }
    Ok(b.len())
}
impl Policy {
    fn limit(&self, ram: u64, swap: u64) -> u64 {
        let base = if self.kbytes != 0 {
            self.kbytes / KB
        } else {
            ram.saturating_mul(self.ratio) / 100
        };
        base.saturating_add(swap)
    }
}
pub(crate) fn stats_kb() -> (u64, u64) {
    let ram = super::pmm::stats().frames as u64;
    let swap = zram::swap_stats().0 / KB;
    let vm = VM.lock();
    (vm.limit(ram, swap).saturating_mul(KB), vm.committed * KB)
}
pub(crate) fn noreserve(requested: bool) -> bool {
    requested && VM.lock().mode != 2
}
pub(crate) fn charge(bytes: u64, total_vm: u64) -> Result<(), VfsError> {
    if bytes == 0 {
        return Ok(());
    }
    let pages = bytes.div_ceil(super::pmm::PAGE_SIZE);
    let ram = super::pmm::stats().frames as u64;
    let swap = zram::swap_stats().0 / KB;
    let privileged = cap::current_capable(cap::CAP_SYS_ADMIN);
    let mut vm = VM.lock();
    let next = vm.committed.checked_add(pages).ok_or(VfsError::NoMemory)?;
    match vm.mode {
        0 if pages > ram + swap => return Err(VfsError::NoMemory),
        2 => {
            let admin = if privileged { 0 } else { vm.admin / KB };
            let user = (total_vm / super::pmm::PAGE_SIZE / 32).min(vm.user / KB);
            if next
                >= vm
                    .limit(ram, swap)
                    .saturating_sub(admin)
                    .saturating_sub(user)
            {
                return Err(VfsError::NoMemory);
            }
        }
        _ => {}
    }
    vm.committed = next;
    Ok(())
}
pub(crate) fn release(bytes: u64) {
    if bytes == 0 {
        return;
    }
    let mut vm = VM.lock();
    vm.committed = vm
        .committed
        .checked_sub(bytes.div_ceil(super::pmm::PAGE_SIZE))
        .expect("unbalanced VM_ACCOUNT");
}
