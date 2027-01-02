/*
 *       src/user/elf.rs
 *       Transactional ELF64 mapping and interpreter handoff
 *       2026/10/24 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 */
//! As in Linux `load_elf_binary`, a program is not read when it starts: its
//! segments become private mappings of the file, whose pages arrive on first
//! use and are shared with every other process that runs it.
use super::{
    address_space::{PAGE_SIZE, UserAddressSpace, align_up},
    elf_format::{self, PT_LOAD, Plan, Segment, Source},
    exec::Program,
};
pub(super) use crate::arch::ELF_MACHINE as MACHINE;
use crate::vfs::{Inode, VfsError};
use alloc::{sync::Arc, vec, vec::Vec};

pub struct LoadedElf {
    pub code: (u64, u64),
    pub data: (u64, u64),
    pub entry: u64,
    pub initial_pc: u64,
    pub phdr: u64,
    pub phnum: u16,
    pub interpreter_base: u64,
    pub tls: Option<Segment>,
    pub tls_tp: u64,
    pub relro: Option<(u64, u64)>,
}
/// An executable to map.
#[derive(Clone, Copy)]
pub enum Image<'a> {
    /// Built into the kernel, so that its pages have to be copied.
    Memory(&'a [u8]),
    File(&'a Program),
}
impl Image<'_> {
    fn inode(&self) -> Option<Arc<dyn Inode>> {
        match self {
            Self::Memory(_) => None,
            Self::File(program) => Some(program.inode.clone()),
        }
    }
}
impl Source for Image<'_> {
    fn size(&self) -> u64 {
        match self {
            Self::Memory(data) => data.len() as u64,
            Self::File(program) => program.meta.size,
        }
    }
    fn read(&self, offset: u64, buffer: &mut [u8]) -> Result<(), &'static str> {
        match self {
            Self::Memory(data) => {
                let bytes = usize::try_from(offset)
                    .ok()
                    .and_then(|start| data.get(start..start.checked_add(buffer.len())?))
                    .ok_or("truncated ELF")?;
                buffer.copy_from_slice(bytes);
                Ok(())
            }
            Self::File(program) => match program.read(offset, buffer) {
                Ok(length) if length == buffer.len() => Ok(()),
                Ok(_) => Err("truncated ELF"),
                Err(_) => Err("ELF read failed"),
            },
        }
    }
}
fn page_down(address: u64) -> u64 {
    address & !(PAGE_SIZE - 1)
}
/// Copy `length` bytes of the image from `offset` to `address`.
fn copy_in(
    space: &mut UserAddressSpace,
    image: Image,
    offset: u64,
    address: u64,
    length: u64,
) -> Result<(), &'static str> {
    let mut chunk = vec![0; length.min(64 * 1024) as usize];
    let mut done = 0;
    while done < length {
        let part = &mut chunk[..(length - done).min(64 * 1024) as usize];
        image.read(offset + done, part)?;
        space
            .initialize(address + done, part)
            .map_err(|_| "ELF initialization failed")?;
        done += part.len() as u64;
    }
    Ok(())
}
/// Map the image and return where its program headers are. `mapped` receives
/// every range that was mapped, also on failure.
fn map_plan(
    space: &mut UserAddressSpace,
    image: Image,
    plan: &Plan,
    mapped: &mut Vec<(u64, u64)>,
) -> Result<u64, &'static str> {
    let file = image.inode();
    for range in &plan.ranges {
        let covers = |s: &&Segment| {
            s.kind == PT_LOAD
                && s.memsz != 0
                && s.address < range.end
                && range.start < s.address + s.memsz
        };
        let mut covering = plan.segments.iter().filter(covers);
        // A page that two segments share needs bytes of both, so it cannot be
        // a page of the file.
        let only = covering.next().filter(|_| covering.next().is_none());
        let file_end = match (only, &file) {
            // The page where the file contents end and .bss begins is copied
            // too: the rest of it has to be zero (Linux `padzero`).
            (Some(s), Some(_)) if s.filesz != 0 && s.memsz > s.filesz => {
                page_down(s.address + s.filesz).clamp(range.start, range.end)
            }
            (Some(s), Some(_)) if s.filesz != 0 => range.end,
            _ => range.start,
        };
        if let Some((s, file)) = only.zip(file.clone())
            && file_end != range.start
        {
            let offset = page_down(s.offset) + (range.start - page_down(s.address));
            let length = file_end - range.start;
            reserve(space, range.start, length, range.prot, Some((file, offset)))?;
            mapped.push((range.start, file_end));
        }
        if file_end == range.end {
            continue;
        }
        // Pages appear as contents are copied in; the rest of .bss waits for
        // its first use.
        reserve(space, file_end, range.end - file_end, range.prot, None)?;
        mapped.push((file_end, range.end));
        for s in plan.segments.iter().filter(covers) {
            let start = s.address.max(file_end);
            let end = (s.address + s.filesz).min(range.end);
            if start < end {
                copy_in(
                    space,
                    image,
                    s.offset + (start - s.address),
                    start,
                    end - start,
                )?;
            }
        }
    }
    if let Some(phdr) = plan.phdr {
        return Ok(phdr);
    }
    let size = plan.headers.len() as u64;
    let address = space
        .find_free(0x6000_0000, size)
        .map_err(|_| "no room for PHDR")?;
    let length = align_up(size).ok_or("PHDR size overflow")?;
    space.map_zeroed(address, length, 1)?;
    mapped.push((address, address + length));
    space
        .initialize(address, &plan.headers)
        .map_err(|_| "PHDR initialization failed")?;
    Ok(address)
}
/// Map a free range to pages of a file, or to zero pages.
fn reserve(
    space: &mut UserAddressSpace,
    address: u64,
    length: u64,
    prot: u32,
    file: Option<(Arc<dyn Inode>, u64)>,
) -> Result<(), &'static str> {
    if !UserAddressSpace::valid_range(address, length as usize)
        || space.range_in_use(address, address + length)
    {
        return Err("invalid or overlapping user mapping");
    }
    let (file, offset) = file.map_or((None, 0), |(file, offset)| (Some(file), offset));
    space
        .map_lazy(address, length, prot, 7, file, offset, false)
        .map_err(|_| "too many user mappings")
}
fn bias(base: u64) -> u64 {
    let mut bytes = [0; 8];
    if crate::random::fill(&mut bytes).is_ok() {
        base + (u64::from_le_bytes(bytes) & 0x0ffe_0000)
    } else {
        base
    }
}
/// Why an image could not be loaded.
#[derive(Debug)]
pub enum LoadError {
    /// The file system or the policy refused the interpreter.
    Interpreter(VfsError),
    Format(&'static str),
}
impl From<&'static str> for LoadError {
    fn from(reason: &'static str) -> Self {
        Self::Format(reason)
    }
}
impl From<LoadError> for VfsError {
    fn from(error: LoadError) -> Self {
        match error {
            LoadError::Interpreter(error) => error,
            LoadError::Format(_) => Self::ExecFormat,
        }
    }
}
impl From<LoadError> for &'static str {
    fn from(error: LoadError) -> Self {
        match error {
            LoadError::Interpreter(_) => "ELF interpreter unavailable",
            LoadError::Format(reason) => reason,
        }
    }
}
pub fn load_elf(space: &mut UserAddressSpace, image: Image) -> Result<LoadedElf, LoadError> {
    let main = elf_format::parse(
        &image,
        MACHINE,
        bias(0x1000_0000),
        UserAddressSpace::user_limit(),
    )?;
    // Parse both images before publishing a single page. `ld.so` cannot be
    // written to while it is being mapped; the program itself, for as long as
    // it runs.
    let interpreter = if let Some(path) = &main.interpreter {
        let program = Program::open(path).map_err(LoadError::Interpreter)?;
        let plan = elf_format::parse(
            &Image::File(&program),
            MACHINE,
            bias(UserAddressSpace::user_limit() / 2),
            UserAddressSpace::user_limit(),
        )?;
        if plan.interpreter.is_some() {
            return Err("recursive ELF interpreter".into());
        }
        if plan.ranges.iter().any(|theirs| {
            main.ranges
                .iter()
                .any(|ours| ours.start < theirs.end && theirs.start < ours.end)
        }) {
            return Err("interpreter overlaps executable".into());
        }
        Some((program, plan))
    } else {
        None
    };
    if main
        .ranges
        .iter()
        .any(|range| space.range_in_use(range.start, range.end))
    {
        return Err("ELF overlaps existing mapping".into());
    }
    let mut mapped = Vec::new();
    let result = (|| -> Result<LoadedElf, &'static str> {
        let phdr = map_plan(space, image, &main, &mut mapped)?;
        let (initial_pc, interpreter_base) = if let Some((program, plan)) = &interpreter {
            map_plan(space, Image::File(program), plan, &mut mapped)?;
            (plan.entry, plan.bias)
        } else {
            (main.entry, 0)
        };
        let mut tls_tp = 0;
        // PT_GNU_RELRO is the program's business, as in Linux load_elf_binary():
        // ld.so, or a static libc's _dl_relocate_static_pie/_dl_protect_relro,
        // mprotects it read-only once relocations and early startup writes
        // (glibc's __libc_stack_end lives there) are done.
        if interpreter.is_none() {
            if let Some(tls) = main.tls {
                let align = tls.align.max(8);
                let tcb_size = 16u64.max(align);
                let tls_memsz = tls
                    .memsz
                    .checked_add(align - 1)
                    .ok_or("TLS size overflow")?
                    & !(align - 1);
                let total = tls_memsz
                    .checked_add(tcb_size)
                    .and_then(align_up)
                    .ok_or("TLS size overflow")?;
                let base = space
                    .find_free(0x5000_0000, total)
                    .map_err(|_| "no room for TLS")?;
                space.map_zeroed(base, total, 3)?;
                mapped.push((base, base + total));
                #[cfg(target_arch = "x86_64")]
                let (data_start, tp) = (base + tls_memsz - tls.memsz, base + tls_memsz);
                #[cfg(target_arch = "aarch64")]
                let (data_start, tp) = (base + tcb_size, base);
                #[cfg(target_arch = "riscv64")]
                let (data_start, tp) = (base + tcb_size, base + tcb_size);
                copy_in(space, image, tls.offset, data_start, tls.filesz)?;
                #[cfg(target_arch = "x86_64")]
                space
                    .initialize(tp, &tp.to_le_bytes())
                    .map_err(|_| "TLS TCB initialization failed")?;
                tls_tp = tp;
            }
        }
        // Linux binfmt_elf uses the first load address, the end of the
        // executable file range, and the last load address/file end.
        let mut code = (u64::MAX, 0u64);
        let mut data = (0u64, 0u64);
        for s in main.segments.iter().filter(|s| s.kind == PT_LOAD) {
            code.0 = code.0.min(s.address);
            if s.flags & 1 != 0 {
                code.1 = code.1.max(s.address + s.filesz);
            }
            data.0 = data.0.max(s.address);
            data.1 = data.1.max(s.address + s.filesz);
        }
        Ok(LoadedElf {
            code,
            data,
            entry: main.entry,
            initial_pc,
            phdr,
            phnum: main.phnum,
            interpreter_base,
            tls: main.tls,
            tls_tp,
            relro: main.relro,
        })
    })();
    if result.is_err() {
        for (start, end) in mapped {
            let _ = space.unmap(start, end - start);
        }
    } else {
        let (_, end) = main.span();
        space.brk_base = end;
        space.brk = end;
        if let Image::File(program) = image {
            space.executable_file = Some(program.busy.clone());
        }
    }
    Ok(result?)
}
