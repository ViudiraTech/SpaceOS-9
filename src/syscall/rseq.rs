// Linux kernel/rseq.c. User memory is only accessed in process context,
// never under a scheduler lock or with interrupts disabled.
use crate::{
    arch,
    sched::{
        self,
        task::{TIF_RSEQ, TIF_RSEQ_UPDATE},
    },
    signal,
    user::{UserAddressSpace, uaccess},
    vfs::{VfsError, abi},
};

#[derive(Clone, Copy)]
pub(crate) struct Registration {
    address: u64,
    len: u32,
    signature: u32,
}

pub fn register(address: u64, len: u32, flags: u32, signature: u32) -> i64 {
    let Some(task) = sched::current() else {
        return -abi::ESRCH;
    };
    if flags > 1 {
        return -abi::EINVAL;
    }
    let old = task.lock().rseq;
    if let Some(old) = old {
        if old.address != address || old.len != len {
            return -abi::EINVAL;
        }
        if old.signature != signature {
            return -abi::EPERM;
        }
        if flags == 0 {
            return -abi::EBUSY;
        }
        if uaccess::write_value(address, &[0u32, u32::MAX]).is_err()
            || uaccess::write_value(address + 20, &[0u32; 2]).is_err()
        {
            return -abi::EFAULT;
        }
        clear(&task);
        return 0;
    }
    if flags != 0 || len < 32 || address & 31 != 0 {
        return -abi::EINVAL;
    }
    if !UserAddressSpace::valid_range(address, len as usize) {
        return -abi::EFAULT;
    }
    task.lock().rseq = Some(Registration {
        address,
        len,
        signature,
    });
    task.set_tif(TIF_RSEQ | TIF_RSEQ_UPDATE);
    0
}
pub fn clear(task: &sched::TaskRef) {
    task.clear_tif(TIF_RSEQ | TIF_RSEQ_UPDATE);
    task.lock().rseq = None;
}
fn fixup(reg: Registration, ip: &mut u64) -> Result<(), VfsError> {
    let ptr = uaccess::read_value::<u64>(reg.address + 8)?;
    if ptr != 0 {
        let [header, start, offset, abort] = uaccess::read_value::<[u64; 4]>(ptr)?;
        let limit = UserAddressSpace::user_limit();
        let end = start.checked_add(offset).ok_or(VfsError::Fault)?;
        if header as u32 != 0
            || end >= limit
            || abort >= limit
            || abort < 4
            || (start..end).contains(&abort)
            || uaccess::read_value::<u32>(abort - 4)? != reg.signature
        {
            return Err(VfsError::Fault);
        }
        if (start..end).contains(ip) {
            if header >> 32 != 0 || uaccess::read_value::<u32>(reg.address + 16)? != 0 {
                return Err(VfsError::Fault);
            }
            *ip = abort;
        }
        uaccess::write_value(reg.address + 8, &0u64)?;
    }
    // Each physical execution slot is unique among concurrent users of an
    // mm. SpaceKernel exposes a single NUMA node, as in getcpu().
    let cpu = crate::smp::current_cpu() as u32;
    uaccess::write_value(reg.address, &[cpu, cpu])?;
    uaccess::write_value(reg.address + 20, &[0u32, cpu])
}
pub fn resume(task: &sched::TaskRef, ip: &mut u64) {
    task.clear_tif(TIF_RSEQ_UPDATE);
    let registration = task.lock().rseq;
    if let Some(reg) = registration
        && fixup(reg, ip).is_err()
    {
        clear(task);
        signal::force_fatal(signal::SIGSEGV, true)
    }
}
pub fn before_signal(task: &sched::TaskRef, frame: &mut arch::TrapFrame) {
    if task.tif_flags() & TIF_RSEQ == 0 {
        return;
    }
    #[cfg(target_arch = "x86_64")]
    resume(task, &mut frame.rip);
    #[cfg(target_arch = "aarch64")]
    resume(task, &mut frame.elr);
    #[cfg(target_arch = "riscv64")]
    resume(task, &mut frame.sepc);
}
