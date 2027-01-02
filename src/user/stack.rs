/*
 *       src/user/stack.rs
 *       Bounded cross-page System V initial stack and auxiliary vectors
 *       2026/10/24 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 */
use super::{
    address_space::{ProcessImage, UserAddressSpace},
    elf::LoadedElf,
};
use alloc::{string::String, vec, vec::Vec};

pub fn stack_top() -> u64 {
    UserAddressSpace::user_limit() - 0x10000
}

fn push(
    space: &mut UserAddressSpace,
    sp: &mut u64,
    base: u64,
    bytes: &[u8],
) -> Result<u64, &'static str> {
    *sp = sp
        .checked_sub(bytes.len() as u64)
        .filter(|s| *s >= base)
        .ok_or("arguments exceed user stack")?;
    space
        .initialize(*sp, bytes)
        .map_err(|_| "stack copy failed")?;
    Ok(*sp)
}
fn strings(
    space: &mut UserAddressSpace,
    sp: &mut u64,
    base: u64,
    items: &[&[u8]],
) -> Result<(Vec<u64>, Vec<u8>), &'static str> {
    let mut flat = Vec::new();
    for item in items {
        if item.contains(&0) {
            return Err("NUL in arguments");
        }
        flat.extend_from_slice(item);
        flat.push(0);
    }
    // Linux places argv then envp strings contiguously in increasing
    // address order. setproctitle users rely on this writable span.
    let mut cursor = push(space, sp, base, &flat)?;
    let pointers = items
        .iter()
        .map(|item| {
            let addr = cursor;
            cursor += item.len() as u64 + 1;
            addr
        })
        .collect();
    Ok((pointers, flat))
}
pub fn setup_user_stack(
    space: &mut UserAddressSpace,
    loaded: &LoadedElf,
    name: &str,
) -> Result<u64, &'static str> {
    setup(space, loaded, name, &[name.as_bytes()], &[], false)
}
pub fn setup(
    space: &mut UserAddressSpace,
    loaded: &LoadedElf,
    name: &str,
    argv: &[&[u8]],
    env: &[&[u8]],
    secure: bool,
) -> Result<u64, &'static str> {
    let top = stack_top();
    // The whole stack is demand-zero memory; writing the arguments below
    // populates the pages they need.
    let limit = crate::syscall::current_stack_limit().min(1 << 34) & !4095;
    let stack_base = top.checked_sub(limit).ok_or("invalid stack limit")?;
    let base = stack_base;
    let guard = stack_base - 4096;
    if limit == 0 || space.find_free(guard, limit + 4096) != Ok(guard) {
        return Err("invalid stack limit or ELF overlaps stack guard");
    }
    space
        .map_lazy(stack_base, limit, 3, 7, None, 0, false)
        .map_err(|_| "cannot reserve user stack")?;
    let result = (|| {
        let mut sp = top;
        let mut executable = name.as_bytes().to_vec();
        executable.push(0);
        let execfn = push(space, &mut sp, base, &executable)?;
        let (envp, env_flat) = strings(space, &mut sp, base, env)?;
        let env_start = sp;
        let (args, argv_flat) = strings(space, &mut sp, base, argv)?;
        let arg_start = sp;
        #[cfg(target_arch = "x86_64")]
        let platform_str = b"x86_64\0";
        #[cfg(target_arch = "aarch64")]
        let platform_str = b"aarch64\0";
        #[cfg(target_arch = "riscv64")]
        let platform_str = b"riscv64\0";
        let platform = push(space, &mut sp, base, platform_str)?;
        let mut aux = vec![
            (3, loaded.phdr),
            (4, 56),
            (5, loaded.phnum as u64),
            (6, 4096),
            (7, loaded.interpreter_base),
            (8, 0),
            (9, loaded.entry),
            (11, 0),
            (12, 0),
            (13, 0),
            (14, 0),
            (15, platform),
            (16, crate::arch::cpuid::hwcap()),
            (17, 100),
            (23, u64::from(secure)),
            (26, crate::arch::cpuid::hwcap2()),
            (31, execfn),
            (27, 28), // AT_RSEQ_FEATURE_SIZE
            (28, 32), // AT_RSEQ_ALIGN
        ];
        let mut random = [0; 16];
        if crate::random::fill(&mut random).is_ok() {
            let p = push(space, &mut sp, base, &random)?;
            aux.push((25, p));
        }
        if let Some(vdso) = super::vdso::map_into(space) {
            aux.push((33, vdso)); // AT_SYSINFO_EHDR
        }
        aux.push((0, 0));
        let mut values = vec![args.len() as u64];
        values.extend(args);
        values.push(0);
        values.extend(envp);
        values.push(0);
        let mut auxbytes = Vec::new();
        for &(key, value) in &aux {
            values.extend([key, value]);
            auxbytes.extend_from_slice(&key.to_le_bytes());
            auxbytes.extend_from_slice(&value.to_le_bytes());
        }
        let length = values.len().checked_mul(8).ok_or("stack vector overflow")?;
        sp = sp
            .checked_sub(length as u64)
            .filter(|&v| v >= base)
            .ok_or("stack overflow")?
            & !15;
        if sp < base {
            return Err("stack alignment overflow");
        }
        for (index, value) in values.iter().enumerate() {
            space
                .initialize(sp + index as u64 * 8, &value.to_le_bytes())
                .map_err(|_| "stack vector copy failed")?;
        }
        space.image = Some(ProcessImage {
            code: loaded.code,
            data: loaded.data,
            initial_sp: sp,
            arg_start,
            env_start,
            stack_base,
            executable: String::from(name),
            argv: argv_flat,
            environ: env_flat,
            auxv: auxbytes,
        });
        Ok(sp)
    })();
    if result.is_err() {
        let _ = space.unmap(stack_base, top - stack_base);
    }
    result
}
