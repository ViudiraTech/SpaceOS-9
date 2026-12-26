/*
 *       src/user/vdso.rs
 *       Linux-ABI ELF64 [vdso] and [vvar] mapping and clocksource publisher
 *
 *       2026/12/21 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 */

//! Maps the real linker-built `linux-vdso.so.1` ELF64 shared object
//! (`arch/x86_64/vdso/`) as `[vdso]` (`PROT_READ | PROT_EXEC`, advertised via
//! `AT_SYSINFO_EHDR`) together with the adjacent read-only `[vvar]` data page
//! (`_vdso_data = -4096`) containing seqlock-protected clocksource parameters.

use super::address_space::UserAddressSpace;

/// Length in bytes of the embedded `[vdso]` mapping.
#[cfg(target_arch = "x86_64")]
#[inline]
pub fn vdso_size() -> u64 {
    imp::vdso_size()
}

#[cfg(not(target_arch = "x86_64"))]
#[inline]
pub fn vdso_size() -> u64 {
    0
}

/// Base virtual address of `[vdso]` (`AT_SYSINFO_EHDR`).
#[inline]
pub fn vdso_addr() -> u64 {
    // Fixed top slot below the guard margin; supports up to 2 pages (8 KiB).
    UserAddressSpace::user_limit() - 0x4000
}

/// Base virtual address of `[vvar]`, strictly one page below `[vdso]` to
/// match `_vdso_data = -4096` in `arch/x86_64/vdso/vdso.lds`.
#[inline]
pub fn vvar_addr() -> u64 {
    vdso_addr() - 0x1000
}

#[cfg(target_arch = "x86_64")]
mod imp {
    use super::*;
    use crate::mm::pmm;
    use core::{
        mem::offset_of,
        sync::atomic::{AtomicI32, AtomicU32, AtomicU64, Ordering, fence},
    };

    const VDSO_FLAG_ACTIVE: u32 = 1 << 0;
    const VDSO_FLAG_RDTSCP: u32 = 1 << 1;
    const VDSO_FLAG_NTP_ACTIVE: u32 = 1 << 2;

    static VDSO_IMAGE: &[u8] = include_bytes!(env!("SPK_VDSO_SO"));

    /// Must match `struct vdso_data` in `arch/x86_64/vdso/vvar.h` byte-for-byte.
    #[repr(C, align(64))]
    pub struct VdsoData {
        pub seq: AtomicU32,              // +0
        pub flags: AtomicU32,            // +4
        pub tai_offset_sec: AtomicI32,   // +8
        pub _pad: u32,                   // +12
        pub cycle_last: AtomicU64,       // +16
        pub mult: AtomicU64,             // +24
        pub shift: AtomicU64,            // +32
        pub realtime_base_ns: AtomicU64, // +40
        pub coarse_mono_ns: AtomicU64,   // +48
        pub coarse_real_ns: AtomicU64,   // +56
    }

    const _: () = {
        assert!(core::mem::size_of::<VdsoData>() == 64);
        assert!(offset_of!(VdsoData, seq) == 0);
        assert!(offset_of!(VdsoData, flags) == 4);
        assert!(offset_of!(VdsoData, tai_offset_sec) == 8);
        assert!(offset_of!(VdsoData, cycle_last) == 16);
        assert!(offset_of!(VdsoData, mult) == 24);
        assert!(offset_of!(VdsoData, shift) == 32);
        assert!(offset_of!(VdsoData, realtime_base_ns) == 40);
        assert!(offset_of!(VdsoData, coarse_mono_ns) == 48);
        assert!(offset_of!(VdsoData, coarse_real_ns) == 56);
    };

    const MAX_VDSO_PAGES: usize = 2;

    struct VdsoPages {
        vvar_phys: u64,
        vdso_phys: [u64; MAX_VDSO_PAGES],
        page_count: usize,
    }

    static VVAR_PHYS: AtomicU64 = AtomicU64::new(0);
    static VDSO_PHYS: [AtomicU64; MAX_VDSO_PAGES] = [const { AtomicU64::new(0) }; MAX_VDSO_PAGES];
    static VDSO_PAGES: AtomicU32 = AtomicU32::new(0);
    static INIT_LOCK: crate::sync::SpinLock<()> = crate::sync::SpinLock::new(());

    #[inline]
    pub fn vdso_pages() -> usize {
        VDSO_IMAGE.len().div_ceil(4096)
    }

    #[inline]
    pub fn vdso_size() -> u64 {
        vdso_pages() as u64 * 4096
    }

    fn ensure_init() -> Option<VdsoPages> {
        let count = VDSO_PAGES.load(Ordering::Acquire) as usize;
        let vvar = VVAR_PHYS.load(Ordering::Acquire);
        if count != 0 && vvar != 0 {
            let mut vdso_phys = [0u64; MAX_VDSO_PAGES];
            for (i, slot) in vdso_phys.iter_mut().enumerate().take(count) {
                *slot = VDSO_PHYS[i].load(Ordering::Acquire);
            }
            return Some(VdsoPages {
                vvar_phys: vvar,
                vdso_phys,
                page_count: count,
            });
        }
        let _guard = INIT_LOCK.lock();
        let count = VDSO_PAGES.load(Ordering::Relaxed) as usize;
        let vvar = VVAR_PHYS.load(Ordering::Relaxed);
        if count != 0 && vvar != 0 {
            let mut vdso_phys = [0u64; MAX_VDSO_PAGES];
            for (i, slot) in vdso_phys.iter_mut().enumerate().take(count) {
                *slot = VDSO_PHYS[i].load(Ordering::Relaxed);
            }
            return Some(VdsoPages {
                vvar_phys: vvar,
                vdso_phys,
                page_count: count,
            });
        }

        let pages = vdso_pages();
        assert!(
            (1..=MAX_VDSO_PAGES).contains(&pages),
            "compiled vDSO image exceeds reserved slot"
        );
        let vvar_phys = pmm::alloc(1)?;
        let mut vdso_phys = [0u64; MAX_VDSO_PAGES];
        for i in 0..pages {
            match pmm::alloc(1) {
                Some(p) => vdso_phys[i] = p,
                None => {
                    for &prev in &vdso_phys[..i] {
                        let _ = pmm::free(prev, 1);
                    }
                    let _ = pmm::free(vvar_phys, 1);
                    return None;
                }
            }
        }
        // SAFETY: freshly allocated permanent physical frames mapped in HHDM.
        unsafe {
            core::ptr::write_bytes(pmm::phys_to_virt(vvar_phys) as *mut u8, 0, 4096);
            for (i, &phys) in vdso_phys.iter().enumerate().take(pages) {
                let dst = pmm::phys_to_virt(phys) as *mut u8;
                core::ptr::write_bytes(dst, 0, 4096);
                let start = i * 4096;
                let end = (start + 4096).min(VDSO_IMAGE.len());
                if start < end {
                    core::ptr::copy_nonoverlapping(
                        VDSO_IMAGE.as_ptr().add(start),
                        dst,
                        end - start,
                    );
                }
            }
        }
        for (i, &phys) in vdso_phys.iter().enumerate().take(pages) {
            VDSO_PHYS[i].store(phys, Ordering::Release);
        }
        VVAR_PHYS.store(vvar_phys, Ordering::Release);
        VDSO_PAGES.store(pages as u32, Ordering::Release);
        Some(VdsoPages {
            vvar_phys,
            vdso_phys,
            page_count: pages,
        })
    }

    fn vvar_data() -> Option<&'static VdsoData> {
        let pages = ensure_init()?;
        // SAFETY: permanent HHDM-mapped 4 KiB frame holding VdsoData at offset 0.
        Some(unsafe { &*(pmm::phys_to_virt(pages.vvar_phys) as *const VdsoData) })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_clocksource(
        active: bool,
        has_rdtscp: bool,
        ntp_active: bool,
        tai_offset_sec: i32,
        cycle_last: u64,
        mult: u64,
        shift: u64,
        realtime_base_ns: u64,
        coarse_mono_ns: u64,
        coarse_real_ns: u64,
    ) {
        let Some(data) = vvar_data() else {
            return;
        };
        let mut flags = 0u32;
        if active {
            flags |= VDSO_FLAG_ACTIVE;
        }
        if has_rdtscp {
            flags |= VDSO_FLAG_RDTSCP;
        }
        if ntp_active {
            flags |= VDSO_FLAG_NTP_ACTIVE;
        }
        let s = data.seq.load(Ordering::Relaxed);
        data.seq.store(s.wrapping_add(1) | 1, Ordering::Release);
        fence(Ordering::SeqCst);
        data.flags.store(flags, Ordering::Relaxed);
        data.tai_offset_sec.store(tai_offset_sec, Ordering::Relaxed);
        data.cycle_last.store(cycle_last, Ordering::Relaxed);
        data.mult.store(mult, Ordering::Relaxed);
        data.shift.store(shift, Ordering::Relaxed);
        data.realtime_base_ns
            .store(realtime_base_ns, Ordering::Relaxed);
        data.coarse_mono_ns.store(coarse_mono_ns, Ordering::Relaxed);
        data.coarse_real_ns.store(coarse_real_ns, Ordering::Relaxed);
        fence(Ordering::SeqCst);
        data.seq.store(s.wrapping_add(2) & !1, Ordering::Release);
    }

    pub fn update_coarse(coarse_mono_ns: u64, coarse_real_ns: u64) {
        let vvar_phys = VVAR_PHYS.load(Ordering::Acquire);
        if vvar_phys == 0 {
            return;
        }
        // SAFETY: permanent HHDM-mapped 4 KiB frame holding VdsoData at offset 0.
        let data = unsafe { &*(pmm::phys_to_virt(vvar_phys) as *const VdsoData) };
        let s = data.seq.load(Ordering::Relaxed);
        data.seq.store(s.wrapping_add(1) | 1, Ordering::Release);
        fence(Ordering::SeqCst);
        data.coarse_mono_ns.store(coarse_mono_ns, Ordering::Relaxed);
        data.coarse_real_ns.store(coarse_real_ns, Ordering::Relaxed);
        fence(Ordering::SeqCst);
        data.seq.store(s.wrapping_add(2) & !1, Ordering::Release);
    }

    pub fn map_into(space: &mut UserAddressSpace) -> Option<u64> {
        let pages = ensure_init()?;
        let base = vdso_addr();
        let vvar = vvar_addr();
        if space.map_pinned_ro(vvar, pages.vvar_phys, 1).is_err() {
            return None;
        }
        for i in 0..pages.page_count {
            if space
                .map_pinned_ro(base + i as u64 * 4096, pages.vdso_phys[i], 5)
                .is_err()
            {
                let _ = space.unmap(vvar, 4096);
                if i > 0 {
                    let _ = space.unmap(base, i as u64 * 4096);
                }
                return None;
            }
        }
        Some(base)
    }
}

#[cfg(target_arch = "x86_64")]
pub use imp::{map_into, update_clocksource, update_coarse};

#[cfg(not(target_arch = "x86_64"))]
#[allow(clippy::too_many_arguments)]
pub fn update_clocksource(
    _active: bool,
    _has_rdtscp: bool,
    _ntp_active: bool,
    _tai_offset_sec: i32,
    _cycle_last: u64,
    _mult: u64,
    _shift: u64,
    _realtime_base_ns: u64,
    _coarse_mono_ns: u64,
    _coarse_real_ns: u64,
) {
}

#[cfg(not(target_arch = "x86_64"))]
pub fn update_coarse(_coarse_mono_ns: u64, _coarse_real_ns: u64) {}

#[cfg(not(target_arch = "x86_64"))]
pub fn map_into(_space: &mut UserAddressSpace) -> Option<u64> {
    None
}
