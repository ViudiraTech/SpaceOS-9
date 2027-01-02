//! VMware absolute pointer carried over the i8042 auxiliary interrupt.

use core::arch::asm;

const MAGIC: u32 = 0x564d_5868;
const DATA: u32 = 39;
const STATUS: u32 = 40;
const COMMAND: u32 = 41;
const ERROR: u32 = 0xffff_0000;

fn call(command: u32, argument: u32) -> (u32, u32, u32, u32) {
    let (a, b, c, d): (u32, u64, u32, u32);
    // SAFETY: only called in kernel mode after detecting the VMware CPUID
    // signature. The hypervisor traps the I/O and returns four registers.
    // Exchange RBX with a scratch register to preserve LLVM's reserved RBX.
    unsafe {
        asm!(
            "xchg rbx, {b}",
            "in eax, dx",
            "xchg rbx, {b}",
            b = inout(reg) u64::from(argument) => b,
            inout("eax") MAGIC => a,
            inout("ecx") command => c,
            inout("edx") 0x5658_u32 => d,
            out("rsi") _, out("rdi") _,
            options(nostack),
        );
    }
    (a, b as u32, c, d)
}

pub(super) fn enable() -> bool {
    use core::arch::x86_64::__cpuid;
    if __cpuid(1).ecx & (1 << 31) == 0 {
        return false;
    }
    let vendor = __cpuid(0x4000_0000);
    if [vendor.ebx, vendor.ecx, vendor.edx] != [0x6177_4d56, 0x4d56_6572, 0x6572_6177] {
        return false;
    }
    let (version, magic, _, _) = call(10, !MAGIC);
    if version == u32::MAX || magic != MAGIC {
        return false;
    }
    request_absolute()
}

fn request_absolute() -> bool {
    call(COMMAND, 0x4541_4552); // Enable and request the protocol signature.
    let pending = call(STATUS, 0).0;
    if pending & ERROR == ERROR || pending & 0xffff == 0 || call(DATA, 1).0 != 0x3442_554a {
        call(COMMAND, 0xf5); // Disable; keep the standard PS/2 decoder.
        return false;
    }
    call(86, 1); // Restrict the pointer port to kernel mode when supported.
    call(COMMAND, 0x5342_4152); // Request absolute reports.
    true
}

pub(super) fn drain() {
    for _ in 0..255 {
        let status = call(STATUS, 0).0;
        let words = status & 0xffff;
        if status & ERROR == ERROR {
            // The host can reset the virtual pointer on suspend/resume.
            request_absolute();
            break;
        }
        if words == 0 || words % 4 != 0 {
            break;
        }
        let (flags, x, y, wheel) = call(DATA, 4);
        crate::input::ps2::virtual_pointer(
            flags & 0x10000 == 0,
            x as i32,
            y as i32,
            -i32::from(wheel as i8),
            [flags & 0x20 != 0, flags & 0x10 != 0, flags & 0x08 != 0],
        );
    }
}
