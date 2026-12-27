//! ELF64 core output for fatal signals. Keep the failing task alive until
//! its helper has consumed the stream so /proc and the pidfd remain usable.
use super::{UserAddressSpace, elf, exec, process, stack};
use crate::{
    sched,
    vfs::{self, OpenFile, abi, procfs},
};
use alloc::{
    format,
    string::{String, ToString},
    sync::Arc,
    vec,
    vec::Vec,
};
use core::sync::atomic::{AtomicU32, Ordering};

static PIPES: AtomicU32 = AtomicU32::new(0);
struct PipeSlot;
impl Drop for PipeSlot {
    fn drop(&mut self) {
        PIPES.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(crate) fn dump(task: &sched::TaskRef, signal: u32, regs: Option<&crate::signal::UserRegs>) {
    let mode = task.dumpable();
    if mode == 0 {
        return;
    }
    let stats = task.stats();
    // Capture thread-local registers on the crashing CPU, before handing
    // the stream to a kernel worker with its own register state.
    let status = regs.map(|regs| prstatus(task, signal, regs));
    let limit = crate::syscall::core_limit(stats.tgid);
    let pattern = procfs::core_pattern();
    let expand = |word: &str| {
        let mut out = String::new();
        let mut chars = word.chars();
        while let Some(c) = chars.next() {
            if c != '%' {
                out.push(c);
                continue;
            }
            let Some(key) = chars.next() else { break };
            let n = match key {
                '%' => {
                    out.push('%');
                    continue;
                }
                'p' | 'P' => stats.tgid,
                'i' | 'I' => stats.ltid,
                'u' => u64::from(stats.creds.uid),
                'g' => u64::from(stats.creds.gid),
                's' => u64::from(signal),
                't' => crate::time::realtime_micros() / 1_000_000,
                'd' => u64::from(mode),
                'c' => limit,
                'F' => 3,
                'h' => {
                    out.push_str(&crate::spk::hostname().replace('/', "!"));
                    continue;
                }
                'e' => {
                    out.push_str(
                        &String::from_utf8_lossy(&stats.comm)
                            .trim_end_matches('\0')
                            .replace('/', "!"),
                    );
                    continue;
                }
                _ => continue,
            };
            out.push_str(&n.to_string());
        }
        out
    };
    if let Some(command) = pattern.strip_prefix('|') {
        // RLIMIT_CORE=1 is the recursion guard inherited by pipe helpers.
        if limit == 1 {
            return;
        }
        let max = procfs::CORE_PIPE_LIMIT.get();
        if PIPES
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                (max == 0 || v < max).then_some(v + 1)
            })
            .is_err()
        {
            return;
        }
        let slot = PipeSlot;
        let mut words = command.split_ascii_whitespace();
        let Some(path) = words.next() else {
            return;
        };
        if !path.starts_with('/') || path.contains('%') {
            return;
        }
        let mut argv = vec![String::from(path)];
        argv.extend(words.map(expand));
        let target = task.clone();
        let done = Arc::new(sched::Completion::new());
        let notify = done.clone();
        // Resolve the administrator's command and its ELF interpreter in
        // the initial mount namespace, never in the crashing task's root.
        if sched::spawn(
            move || {
                let _slot = slot;
                if pipe(&target, signal, status.as_deref(), &argv, max != 0).is_none() {
                    crate::kwarn!("core: pipe delivery failed for pid {}", stats.tgid);
                }
                notify.complete();
            },
            0,
        )
        .is_ok()
        {
            done.wait();
        }
    } else if limit >= 4096 {
        let mut name = expand(&pattern);
        if !pattern.contains("%p") && procfs::CORE_USES_PID.get() != 0 {
            name.push_str(&format!(".{}", stats.tgid));
        }
        if name.is_empty() || (mode == 2 && !name.starts_with('/')) {
            return;
        }
        let path = vfs::path::normalize_path(&vfs::current_cwd(), &name);
        // Only create a new private file. Never follow or truncate a target.
        if mode == 2 && stats.creds.fsuid != 0 {
            return;
        }
        if let Ok(file) = vfs::open_abs(
            &path,
            abi::O_CREAT | abi::O_EXCL | abi::O_NOFOLLOW | abi::O_WRONLY,
            0o600,
        ) {
            if write_core(task, signal, status.as_deref(), &file, limit).is_none() {
                crate::kwarn!("core: file delivery failed for pid {}", stats.tgid);
            }
        }
    }
}

fn pipe(
    task: &sched::TaskRef,
    signal: u32,
    status: Option<&[u8]>,
    argv: &[String],
    wait: bool,
) -> Option<()> {
    let resolved = exec::resolve(&argv[0], argv).ok()?;
    if resolved.program.meta.uid != 0 || resolved.program.meta.mode & 0o022 != 0 {
        return None;
    }
    let mut space = UserAddressSpace::new().ok()?;
    let loaded = elf::load_elf(&mut space, elf::Image::File(&resolved.program)).ok()?;
    let args: Vec<_> = resolved.argv.iter().map(String::as_str).collect();
    let sp = stack::setup(&mut space, &loaded, &argv[0], &args, &[], true).ok()?;
    let (reader, writer) = vfs::create_pipe_pair();
    let closed = Arc::downgrade(&reader);
    let mut files = vfs::FileDescriptorTable::empty();
    files
        .insert_at(
            0,
            vfs::FdEntry {
                file: reader,
                cloexec: false,
            },
        )
        .ok()?;
    let inode = vfs::fd::PidFdInode::new(task.downgrade());
    let pidfd = Arc::new(OpenFile::new(
        inode,
        "anon_inode:[pidfd]".into(),
        abi::O_RDWR,
    ));
    files
        .insert_at(
            3,
            vfs::FdEntry {
                file: pidfd,
                cloexec: false,
            },
        )
        .ok()?;
    process::spawn_image(space, loaded, sp, &argv[0], files, true).ok()?;
    write_core(task, signal, status, &writer, u64::MAX)?;
    drop(writer);
    while wait && closed.strong_count() != 0 {
        sched::sleep_micros(1000);
    }
    Some(())
}

fn write_all(file: &OpenFile, mut bytes: &[u8]) -> Option<()> {
    while !bytes.is_empty() {
        let n = file.write(bytes).ok()?;
        if n == 0 {
            return None;
        }
        bytes = &bytes[n..];
    }
    Some(())
}

fn note(bytes: &mut Vec<u8>, kind: u32, data: &[u8]) {
    for n in [5, data.len() as u32, kind] {
        bytes.extend_from_slice(&n.to_le_bytes());
    }
    bytes.extend_from_slice(b"CORE\0\0\0\0");
    bytes.extend_from_slice(data);
    bytes.resize(bytes.len().next_multiple_of(4), 0);
}

fn write_core(
    task: &sched::TaskRef,
    signal: u32,
    status: Option<&[u8]>,
    file: &OpenFile,
    limit: u64,
) -> Option<()> {
    let space = task.address_space()?;
    let mut notes = Vec::new();
    if let Some(status) = status {
        note(&mut notes, 1, status);
    }
    let mut info = [0; 128];
    info[..4].copy_from_slice(&signal.to_le_bytes());
    note(&mut notes, 0x53494749, &info); // NT_SIGINFO
    let stats = task.stats();
    let mut ps = [0; 136];
    for (i, n) in [
        stats.creds.uid,
        stats.creds.gid,
        stats.tgid as u32,
        stats.ppid as u32,
        stats.pgid as u32,
        stats.sid as u32,
    ]
    .into_iter()
    .enumerate()
    {
        ps[16 + i * 4..20 + i * 4].copy_from_slice(&n.to_le_bytes());
    }
    ps[40..56].copy_from_slice(&stats.comm);
    let ranges = {
        let guard = space.lock();
        if let Some(image) = &guard.image {
            let len = image.argv.len().min(79);
            ps[56..56 + len].copy_from_slice(&image.argv[..len]);
            note(&mut notes, 6, &image.auxv);
        }
        guard.core_ranges()?
    };
    note(&mut notes, 3, &ps);
    let phnum = ranges.len() + 1;
    let note_offset = 64 + 56 * phnum;
    let start = (note_offset + notes.len()).next_multiple_of(4096);
    if start as u64 > limit {
        return None;
    }
    let mut header = Vec::new();
    header.try_reserve_exact(start).ok()?;
    header.resize(start, 0);
    header[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    header[16..18].copy_from_slice(&4u16.to_le_bytes()); // ET_CORE
    header[18..20].copy_from_slice(&elf::MACHINE.to_le_bytes());
    header[20] = 1;
    header[32] = 64;
    header[52] = 64;
    header[54] = 56;
    header[56..58].copy_from_slice(&(phnum as u16).to_le_bytes());
    header[note_offset..note_offset + notes.len()].copy_from_slice(&notes);
    let mut offset = start as u64;
    let mut phdr =
        |i: usize, kind: u32, flags: u32, off: u64, addr: u64, size: u64, mem: u64, align: u64| {
            let p = &mut header[64 + i * 56..][..56];
            p[..4].copy_from_slice(&kind.to_le_bytes());
            p[4..8].copy_from_slice(&flags.to_le_bytes());
            for (chunk, v) in p[8..]
                .chunks_exact_mut(8)
                .zip([off, addr, 0, size, mem, align])
            {
                chunk.copy_from_slice(&v.to_le_bytes());
            }
        };
    phdr(0, 4, 0, note_offset as u64, 0, notes.len() as u64, 0, 4);
    for (i, &(lo, hi, prot)) in ranges.iter().enumerate() {
        let flags = (prot & 1) << 2 | (prot & 2) | (prot & 4) >> 2;
        let size = (hi - lo).min((limit - offset) & !4095);
        phdr(i + 1, 1, flags, offset, lo, size, hi - lo, 4096);
        offset += size;
    }
    write_all(file, &header)?;
    let mut remaining = offset - start as u64;
    let mut page = vec![0; 4096];
    for (lo, hi, _) in ranges {
        for addr in (lo..hi).step_by(4096) {
            if remaining == 0 {
                return Some(());
            }
            space.lock().read_bytes(addr, &mut page).ok()?;
            write_all(file, &page)?;
            remaining -= 4096;
        }
    }
    Some(())
}

// Linux elf_prstatus_common occupies 112 bytes on all three LP64 targets.
// The register order is the architecture's ptrace ABI, not our trap frame.
fn prstatus(task: &sched::TaskRef, signal: u32, r: &crate::signal::UserRegs) -> Vec<u8> {
    #[cfg(target_arch = "x86_64")]
    let words = [
        r.r15,
        r.r14,
        r.r13,
        r.r12,
        r.rbp,
        r.rbx,
        r.r11,
        r.r10,
        r.r9,
        r.r8,
        r.rax,
        r.rcx,
        r.rdx,
        r.rsi,
        r.rdi,
        u64::MAX,
        r.rip,
        0x23,
        r.flags,
        r.rsp,
        0x1b,
        crate::arch::read_fs_base(),
        crate::arch::read_user_gs_base(),
        0,
        0,
        0,
        0,
    ];
    #[cfg(target_arch = "aarch64")]
    let words = {
        let mut words = [0u64; 34];
        words[..31].copy_from_slice(&r.x);
        words[31..].copy_from_slice(&[r.sp, r.pc, r.pstate]);
        words
    };
    #[cfg(target_arch = "riscv64")]
    let words = {
        let f = &r.frame;
        [
            f.sepc, f.ra, f.sp, f.gp, f.tp, f.t0, f.t1, f.t2, f.s0, f.s1, f.a0, f.a1, f.a2, f.a3,
            f.a4, f.a5, f.a6, f.a7, f.s2, f.s3, f.s4, f.s5, f.s6, f.s7, f.s8, f.s9, f.s10, f.s11,
            f.t3, f.t4, f.t5, f.t6,
        ]
    };
    let stats = task.stats();
    let mut bytes = vec![0u8; 112];
    bytes[..4].copy_from_slice(&signal.to_le_bytes());
    bytes[12..14].copy_from_slice(&(signal as u16).to_le_bytes());
    {
        let thread = task.thread_signals();
        let state = thread.lock();
        bytes[16..24].copy_from_slice(&state.pending_mask().to_le_bytes());
        bytes[24..32].copy_from_slice(&state.blocked.to_le_bytes());
    }
    for (slot, id) in bytes[32..48]
        .chunks_exact_mut(4)
        .zip([stats.ltid, stats.ppid, stats.pgid, stats.sid])
    {
        slot.copy_from_slice(&(id as u32).to_le_bytes());
    }
    for (slot, ns) in bytes[48..80]
        .chunks_exact_mut(16)
        .zip([stats.user_ns, stats.system_ns])
    {
        slot[..8].copy_from_slice(&(ns / 1_000_000_000).to_le_bytes());
        slot[8..].copy_from_slice(&(ns % 1_000_000_000 / 1000).to_le_bytes());
    }
    for word in words {
        bytes.extend_from_slice(&word.to_le_bytes())
    }
    bytes.extend_from_slice(&[0; 8]); // pr_fpvalid and alignment
    bytes
}

#[cfg(feature = "boot-self-test")]
pub(crate) fn test_status() {
    let task = sched::current().unwrap();
    let mut regs = crate::signal::UserRegs::default();
    #[cfg(target_arch = "x86_64")]
    let pc = {
        regs.rip = 0x1234;
        16
    };
    #[cfg(target_arch = "aarch64")]
    let pc = {
        regs.pc = 0x1234;
        32
    };
    #[cfg(target_arch = "riscv64")]
    let pc = {
        regs.frame.sepc = 0x1234;
        0
    };
    let bytes = prstatus(&task, 11, &regs);
    assert_eq!(&bytes[112 + pc * 8..120 + pc * 8], &0x1234u64.to_le_bytes());
    assert_eq!(&bytes[32..36], &(task.stats().ltid as u32).to_le_bytes());
}
