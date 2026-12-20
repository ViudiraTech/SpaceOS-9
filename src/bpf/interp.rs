/*
 *
 *       src/bpf/interp.rs
 *       eBPF interpreter with run-time checked memory access
 *
 *       2026/12/19 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Executes a verified program. The verifier already rejects every access
//! it can prove wrong; the interpreter does not rely on that. A program
//! never sees a kernel address: a register holds either a scalar or a
//! tagged pointer, a (region, offset) pair, where the region is the 512-byte
//! stack, the read-only context, a map value obtained from a lookup in this
//! run, or a map reference. Every load, store, atomic operation and helper
//! buffer is resolved through its region and bounds-checked before any byte
//! moves. Pointers spilled to the stack are kept in a per-slot tag array,
//! never as bytes, so they cannot be forged or read back as numbers.
//!
//! A check that fails at run time means the verifier let through something
//! it should not have. The run stops and the caller treats it as the
//! program having returned 0, the denying verdict for every supported
//! program type.

use alloc::{sync::Arc, vec::Vec};

use super::{
    alu,
    ctx::{BPF_OBJ_FILE, BPF_OBJ_INODE, BPF_OBJ_SUPER_BLOCK, Ctx, ctx_read_ok},
    insn::*,
    map::{BpfMap, Value},
    verifier::{
        FUNC_GET_CURRENT_CGROUP_ID, FUNC_GET_CURRENT_COMM, FUNC_GET_CURRENT_PID_TGID,
        FUNC_GET_CURRENT_UID_GID, FUNC_KTIME_GET_NS, FUNC_MAP_DELETE_ELEM, FUNC_MAP_LOOKUP_ELEM,
        FUNC_MAP_UPDATE_ELEM, FUNC_PROBE_READ, FUNC_PROBE_READ_KERNEL, FUNC_PROBE_READ_KERNEL_STR,
        FUNC_SKB_LOAD_BYTES,
    },
};
use crate::vfs::abi;

/// Map values one run may hold (one per executed lookup or direct value
/// load; the instruction budget bounds this as well).
const MAX_HELD: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Region {
    Stack,
    Ctx,
    /// Index into the run's held map values.
    Value(u16),
    /// Index into the program's map list: a `CONST_PTR_TO_MAP`.
    Map(u16),
    /// Index into the run's held inner maps (from `HASH_OF_MAPS`).
    HeldMap(u16),
    /// Synthetic read-only kernel BTF object for `lsm/file_open`.
    BtfObj(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Val {
    Scalar(u64),
    Ptr(Region, i64),
}

/// Why a run was stopped.
#[derive(Debug)]
pub struct Fault {
    pub pc: usize,
    pub what: &'static str,
}

/// What a running program needs from its loaded image.
pub struct Image<'a> {
    pub prog_type: u32,
    pub insns: &'a [Insn],
    pub maps: &'a [Arc<BpfMap>],
}

enum Loc {
    Stack(usize),
    Ctx(u32),
    Value(u16, usize),
    BtfObj(u8, usize),
}

struct Machine<'a, 'c> {
    image: &'a Image<'a>,
    ctx: &'a Ctx<'c>,
    regs: [Val; MAX_BPF_REG as usize],
    stack: [u8; STACK_SIZE],
    tags: [Option<(Region, i64)>; STACK_SIZE / 8],
    /// `(value, can_read, can_write)`
    held: Vec<(Arc<Value>, bool, bool)>,
    held_maps: Vec<Arc<BpfMap>>,
}

type Step<T> = Result<T, &'static str>;

/// Run `image` on `ctx` and return R0.
pub fn run(image: &Image<'_>, ctx: &Ctx<'_>) -> Result<u64, Fault> {
    if ctx.prog_type() != image.prog_type {
        return Err(Fault {
            pc: 0,
            what: "context does not match the program type",
        });
    }
    let mut machine = Machine {
        image,
        ctx,
        regs: [Val::Scalar(0); MAX_BPF_REG as usize],
        stack: [0; STACK_SIZE],
        tags: [None; STACK_SIZE / 8],
        held: Vec::new(),
        held_maps: Vec::new(),
    };
    machine.regs[1] = Val::Ptr(Region::Ctx, 0);
    machine.regs[BPF_REG_FP as usize] = Val::Ptr(Region::Stack, 0);
    let mut pc = 0usize;
    // Every jump goes forward, so each instruction runs at most once. The
    // budget enforces that bound instead of trusting it.
    let mut budget = image.insns.len();
    loop {
        if budget == 0 {
            return Err(Fault {
                pc,
                what: "instruction budget exhausted",
            });
        }
        budget -= 1;
        match machine.step(pc) {
            Ok(Some(next)) => pc = next,
            Ok(None) => match machine.regs[0] {
                Val::Scalar(value) => return Ok(value),
                Val::Ptr(..) => {
                    return Err(Fault {
                        pc,
                        what: "pointer returned",
                    });
                }
            },
            Err(what) => return Err(Fault { pc, what }),
        }
    }
}

fn scalar(value: Val) -> Step<u64> {
    match value {
        Val::Scalar(v) => Ok(v),
        Val::Ptr(..) => Err("pointer used as a scalar"),
    }
}

impl Machine<'_, '_> {
    fn reg(&self, index: u8) -> Step<Val> {
        self.regs
            .get(index as usize)
            .copied()
            .ok_or("register out of range")
    }

    fn set(&mut self, index: u8, value: Val) -> Step<()> {
        if index >= BPF_REG_FP {
            return Err("write to a read-only register");
        }
        self.regs[index as usize] = value;
        Ok(())
    }

    fn insn(&self, pc: usize) -> Step<Insn> {
        self.image
            .insns
            .get(pc)
            .copied()
            .ok_or("program counter out of range")
    }

    fn jump(&self, pc: usize, delta: i64) -> Step<usize> {
        let target = pc as i64 + 1 + delta;
        if target <= pc as i64 || target >= self.image.insns.len() as i64 {
            return Err("jump target out of range or backward");
        }
        Ok(target as usize)
    }

    /// Execute the instruction at `pc`; `None` means the program exited.
    fn step(&mut self, pc: usize) -> Step<Option<usize>> {
        let insn = self.insn(pc)?;
        let next = pc + 1;
        match class(insn.code) {
            BPF_ALU | BPF_ALU64 => {
                self.exec_alu(insn)?;
                Ok(Some(next))
            }
            BPF_LDX => {
                let base = self.reg(insn.src)?;
                let size = size_bytes(insn.code);
                let loc = self.locate(base, insn.off, size)?;
                let mut value = self.load(&loc, size)?;
                if mode(insn.code) == BPF_MEMSX {
                    value = Val::Scalar(alu::alu(
                        true,
                        BPF_MOV,
                        BPF_X,
                        0,
                        scalar(value)?,
                        (size * 8) as i16,
                        0,
                    ));
                }
                self.set(insn.dst, value)?;
                Ok(Some(next))
            }
            BPF_ST | BPF_STX if mode(insn.code) == BPF_MEM => {
                let size = size_bytes(insn.code);
                let value = if class(insn.code) == BPF_ST {
                    Val::Scalar(insn.imm as i64 as u64)
                } else {
                    self.reg(insn.src)?
                };
                let loc = self.locate(self.reg(insn.dst)?, insn.off, size)?;
                self.store(&loc, size, value)?;
                Ok(Some(next))
            }
            BPF_STX if mode(insn.code) == BPF_ATOMIC => {
                self.exec_atomic(insn)?;
                Ok(Some(next))
            }
            BPF_LD if insn.is_ld_imm64() => {
                let high = self.insn(next)?;
                let value = match insn.src {
                    0 => Val::Scalar((insn.imm as u32 as u64) | ((high.imm as u32 as u64) << 32)),
                    BPF_PSEUDO_MAP_FD => {
                        let index = insn.imm as u16;
                        if index as usize >= self.image.maps.len() {
                            return Err("map index out of range");
                        }
                        Val::Ptr(Region::Map(index), 0)
                    }
                    BPF_PSEUDO_MAP_VALUE => {
                        let index = insn.imm as u16;
                        let map = self
                            .image
                            .maps
                            .get(index as usize)
                            .ok_or("map index out of range")?;
                        let value = map
                            .lookup(&0u32.to_le_bytes())
                            .ok_or("direct value of an empty map")?;
                        let held = self.hold(value, map.prog_can_read(), map.prog_can_write())?;
                        Val::Ptr(Region::Value(held), high.imm as u32 as i64)
                    }
                    _ => return Err("unsupported ld_imm64"),
                };
                self.set(insn.dst, value)?;
                Ok(Some(pc + 2))
            }
            BPF_JMP | BPF_JMP32 => self.exec_jmp(pc, insn),
            _ => Err("invalid opcode"),
        }
    }

    fn exec_alu(&mut self, insn: Insn) -> Step<()> {
        let is64 = class(insn.code) == BPF_ALU64;
        let opcode = op(insn.code);
        let src_val = if src(insn.code) == BPF_X && !matches!(opcode, BPF_NEG | BPF_END) {
            self.reg(insn.src)?
        } else if is64 {
            Val::Scalar(insn.imm as i64 as u64)
        } else {
            Val::Scalar(insn.imm as u32 as u64)
        };
        if opcode == BPF_MOV {
            let value = match src_val {
                Val::Ptr(..) if is64 && insn.off == 0 => src_val,
                Val::Ptr(..) => return Err("partial copy of a pointer"),
                Val::Scalar(v) => Val::Scalar(alu::alu(is64, BPF_MOV, BPF_X, 0, v, insn.off, 0)),
            };
            return self.set(insn.dst, value);
        }
        let dst_val = self.reg(insn.dst)?;
        let result = match (dst_val, src_val) {
            (Val::Scalar(d), Val::Scalar(s)) => Val::Scalar(alu::alu(
                is64,
                opcode,
                src(insn.code),
                d,
                s,
                insn.off,
                insn.imm,
            )),
            (Val::Ptr(region, off), Val::Scalar(s)) if is64 && opcode == BPF_ADD => {
                Val::Ptr(region, off.checked_add(s as i64).ok_or("pointer overflow")?)
            }
            (Val::Ptr(region, off), Val::Scalar(s)) if is64 && opcode == BPF_SUB => {
                Val::Ptr(region, off.checked_sub(s as i64).ok_or("pointer overflow")?)
            }
            (Val::Scalar(s), Val::Ptr(region, off)) if is64 && opcode == BPF_ADD => {
                Val::Ptr(region, off.checked_add(s as i64).ok_or("pointer overflow")?)
            }
            (Val::Ptr(Region::Stack, a), Val::Ptr(Region::Stack, b))
                if is64 && opcode == BPF_SUB =>
            {
                Val::Scalar(a.wrapping_sub(b) as u64)
            }
            _ => return Err("invalid pointer arithmetic"),
        };
        // An offset context or map reference stays representable; `locate`
        // refuses to dereference it.
        self.set(insn.dst, result)
    }

    fn exec_jmp(&mut self, pc: usize, insn: Insn) -> Step<Option<usize>> {
        let is32 = class(insn.code) == BPF_JMP32;
        match op(insn.code) {
            BPF_EXIT => Ok(None),
            BPF_CALL => {
                self.call(insn.imm)?;
                Ok(Some(pc + 1))
            }
            BPF_JA => {
                let delta = if is32 {
                    insn.imm as i64
                } else {
                    insn.off as i64
                };
                self.jump(pc, delta).map(Some)
            }
            opcode => {
                let dst = self.reg(insn.dst)?;
                let src_val = if src(insn.code) == BPF_X {
                    self.reg(insn.src)?
                } else if is32 {
                    Val::Scalar(insn.imm as u32 as u64)
                } else {
                    Val::Scalar(insn.imm as i64 as u64)
                };
                let taken = match (dst, src_val) {
                    (Val::Scalar(a), Val::Scalar(b)) => alu::cond(opcode, is32, a, b),
                    // A pointer is never NULL.
                    (Val::Ptr(..), Val::Scalar(0)) | (Val::Scalar(0), Val::Ptr(..))
                        if !is32 && matches!(opcode, BPF_JEQ | BPF_JNE) =>
                    {
                        opcode == BPF_JNE
                    }
                    (Val::Ptr(ra, a), Val::Ptr(rb, b)) if !is32 && ra == rb => {
                        alu::cond(opcode, false, a as u64, b as u64)
                    }
                    _ => return Err("invalid pointer comparison"),
                };
                if taken {
                    self.jump(pc, insn.off as i64).map(Some)
                } else {
                    Ok(Some(pc + 1))
                }
            }
        }
    }

    // ---- memory -----------------------------------------------------------

    fn hold(&mut self, value: Arc<Value>, can_read: bool, can_write: bool) -> Step<u16> {
        if self.held.len() >= MAX_HELD {
            return Err("too many map values held");
        }
        self.held.push((value, can_read, can_write));
        Ok((self.held.len() - 1) as u16)
    }

    fn hold_map(&mut self, map: Arc<BpfMap>) -> Step<u16> {
        if self.held_maps.len() >= MAX_HELD {
            return Err("too many inner maps held");
        }
        self.held_maps.push(map);
        Ok((self.held_maps.len() - 1) as u16)
    }

    fn locate(&self, base: Val, off: i16, size: usize) -> Step<Loc> {
        let Val::Ptr(region, base_off) = base else {
            return Err("dereference of a scalar");
        };
        let at = base_off.checked_add(off as i64).ok_or("pointer overflow")?;
        match region {
            Region::Stack => {
                if at < -(STACK_SIZE as i64) || at + size as i64 > 0 {
                    return Err("stack access out of bounds");
                }
                Ok(Loc::Stack((at + STACK_SIZE as i64) as usize))
            }
            Region::Ctx => {
                if base_off != 0 || !ctx_read_ok(self.image.prog_type, at, size) {
                    return Err("invalid context access");
                }
                Ok(Loc::Ctx(at as u32))
            }
            Region::Value(held) => {
                let (value, _, _) = self.held.get(held as usize).ok_or("stale map value")?;
                if at < 0 || at + size as i64 > value.len() as i64 {
                    return Err("map value access out of bounds");
                }
                Ok(Loc::Value(held, at as usize))
            }
            Region::BtfObj(kind) => {
                if at < 0 || at + size as i64 > 8 {
                    return Err("btf object access out of bounds");
                }
                Ok(Loc::BtfObj(kind, at as usize))
            }
            Region::Map(_) | Region::HeldMap(_) => Err("dereference of a map reference"),
        }
    }

    fn tag_range(start: usize, size: usize) -> core::ops::RangeInclusive<usize> {
        start / 8..=(start + size - 1) / 8
    }

    fn load(&self, loc: &Loc, size: usize) -> Step<Val> {
        match *loc {
            Loc::Stack(start) => {
                if Self::tag_range(start, size).any(|slot| self.tags[slot].is_some()) {
                    if size == 8 && start % 8 == 0 {
                        let (region, off) = self.tags[start / 8].unwrap();
                        return Ok(Val::Ptr(region, off));
                    }
                    return Err("partial read of a spilled pointer");
                }
                let mut bytes = [0u8; 8];
                bytes[..size].copy_from_slice(&self.stack[start..start + size]);
                Ok(Val::Scalar(u64::from_le_bytes(bytes)))
            }
            Loc::Ctx(off) => {
                if matches!(self.ctx, Ctx::LsmFileOpen { .. }) && off == 0 && size == 8 {
                    return Ok(Val::Ptr(Region::BtfObj(BPF_OBJ_FILE), 0));
                }
                Ok(Val::Scalar(self.ctx.read(off, size)))
            }
            Loc::Value(held, off) => {
                let (ref val, can_read, _) = self.held[held as usize];
                if !can_read {
                    return Err("read from a write-only map");
                }
                Ok(Val::Scalar(val.load(off, size)))
            }
            Loc::BtfObj(kind, off) => {
                let Ctx::LsmFileOpen { magic, .. } = *self.ctx else {
                    return Err("btf object outside lsm hook");
                };
                match (kind, off, size) {
                    (BPF_OBJ_FILE, 0, 8) => Ok(Val::Ptr(Region::BtfObj(BPF_OBJ_INODE), 0)),
                    (BPF_OBJ_INODE, 0, 8) => Ok(Val::Ptr(Region::BtfObj(BPF_OBJ_SUPER_BLOCK), 0)),
                    (BPF_OBJ_SUPER_BLOCK, o, sz) if o + sz <= 8 => {
                        let mut bytes = [0u8; 8];
                        bytes[..sz].copy_from_slice(&magic.to_le_bytes()[o..o + sz]);
                        Ok(Val::Scalar(u64::from_le_bytes(bytes)))
                    }
                    _ => Err("invalid btf object read"),
                }
            }
        }
    }

    fn store(&mut self, loc: &Loc, size: usize, value: Val) -> Step<()> {
        match *loc {
            Loc::Stack(start) => {
                for slot in Self::tag_range(start, size) {
                    self.tags[slot] = None;
                }
                match value {
                    Val::Ptr(region, off) => {
                        if size != 8 || start % 8 != 0 {
                            return Err("unaligned or partial pointer spill");
                        }
                        self.stack[start..start + 8].fill(0);
                        self.tags[start / 8] = Some((region, off));
                    }
                    Val::Scalar(v) => {
                        self.stack[start..start + size].copy_from_slice(&v.to_le_bytes()[..size]);
                    }
                }
                Ok(())
            }
            Loc::Ctx(_) => Err("write to the context"),
            Loc::BtfObj(..) => Err("write to read-only object"),
            Loc::Value(held, off) => {
                if !self.held[held as usize].2 {
                    return Err("write to a read-only map");
                }
                let v = scalar(value).map_err(|_| "pointer stored into a map value")?;
                self.held[held as usize].0.store(off, size, v);
                Ok(())
            }
        }
    }

    fn exec_atomic(&mut self, insn: Insn) -> Step<()> {
        let size = size_bytes(insn.code);
        if size != 4 && size != 8 {
            return Err("invalid atomic width");
        }
        let operand = scalar(self.reg(insn.src)?)?;
        let loc = self.locate(self.reg(insn.dst)?, insn.off, size)?;
        let mask = if size == 8 { u64::MAX } else { u32::MAX as u64 };
        let expected = if insn.imm == BPF_CMPXCHG {
            scalar(self.reg(0)?)? & mask
        } else {
            0
        };
        let imm = insn.imm;
        let apply = move |old: u64| -> Option<u64> {
            let new = match imm {
                x if x & !BPF_FETCH == BPF_ADD as i32 => old.wrapping_add(operand),
                x if x & !BPF_FETCH == BPF_AND as i32 => old & operand,
                x if x & !BPF_FETCH == BPF_OR as i32 => old | operand,
                x if x & !BPF_FETCH == BPF_XOR as i32 => old ^ operand,
                BPF_XCHG => operand,
                BPF_CMPXCHG => {
                    if old != expected {
                        return None;
                    }
                    operand
                }
                _ => return None,
            };
            Some(new & mask)
        };
        let known = matches!(imm, BPF_XCHG | BPF_CMPXCHG)
            || [BPF_ADD, BPF_AND, BPF_OR, BPF_XOR]
                .iter()
                .any(|&o| imm & !BPF_FETCH == o as i32);
        if !known {
            return Err("invalid atomic operation");
        }
        let old = match loc {
            Loc::Stack(start) => {
                if start % size != 0 {
                    return Err("misaligned atomic access");
                }
                let Val::Scalar(old) = self.load(&loc, size)? else {
                    return Err("atomic on a spilled pointer");
                };
                if let Some(new) = apply(old) {
                    self.store(&loc, size, Val::Scalar(new))?;
                }
                old
            }
            Loc::Value(held, off) => {
                if off % size != 0 {
                    return Err("misaligned atomic access");
                }
                let (_, can_read, can_write) = self.held[held as usize];
                if !can_write || !can_read {
                    return Err("atomic on a read-only or write-only map");
                }
                self.held[held as usize].0.atomic_update(off, size, apply)
            }
            Loc::Ctx(_) => return Err("atomic on the context"),
            Loc::BtfObj(..) => return Err("atomic on read-only object"),
        };
        if imm == BPF_CMPXCHG {
            self.set(0, Val::Scalar(old))?;
        } else if imm & BPF_FETCH != 0 {
            self.set(insn.src, Val::Scalar(old))?;
        }
        Ok(())
    }

    /// Copy `len` bytes a helper reads from program memory.
    fn read_mem(&self, ptr: Val, len: usize) -> Step<Vec<u8>> {
        match self.locate(ptr, 0, len.max(1))? {
            Loc::Stack(start) => {
                if Self::tag_range(start, len.max(1)).any(|slot| self.tags[slot].is_some()) {
                    return Err("helper read of a spilled pointer");
                }
                Ok(self.stack[start..start + len].to_vec())
            }
            Loc::Value(held, off) => {
                if !self.held[held as usize].1 {
                    return Err("read from a write-only map");
                }
                let mut out = alloc::vec![0u8; len];
                self.held[held as usize].0.read(off, &mut out);
                Ok(out)
            }
            Loc::Ctx(_) => Err("helper memory argument points to the context"),
            Loc::BtfObj(..) => Err("helper memory argument points to read-only object"),
        }
    }

    /// Store bytes a helper produces into program memory.
    fn write_mem(&mut self, ptr: Val, bytes: &[u8]) -> Step<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        match self.locate(ptr, 0, bytes.len())? {
            Loc::Stack(start) => {
                for slot in Self::tag_range(start, bytes.len()) {
                    self.tags[slot] = None;
                }
                self.stack[start..start + bytes.len()].copy_from_slice(bytes);
                Ok(())
            }
            Loc::Value(held, off) => {
                if !self.held[held as usize].2 {
                    return Err("write to a read-only map");
                }
                self.held[held as usize].0.write(off, bytes);
                Ok(())
            }
            Loc::Ctx(_) => Err("helper writes to the context"),
            Loc::BtfObj(..) => Err("helper writes to read-only object"),
        }
    }

    fn map_arg(&self) -> Step<Arc<BpfMap>> {
        match self.reg(1)? {
            Val::Ptr(Region::Map(index), 0) => self
                .image
                .maps
                .get(index as usize)
                .cloned()
                .ok_or("map index out of range"),
            Val::Ptr(Region::HeldMap(index), 0) => self
                .held_maps
                .get(index as usize)
                .cloned()
                .ok_or("inner map index out of range"),
            _ => Err("helper argument is not a map"),
        }
    }

    fn call(&mut self, id: i32) -> Step<()> {
        let errno = |e: i64| Val::Scalar((-e) as u64);
        let result = match id {
            FUNC_MAP_LOOKUP_ELEM => {
                let map = self.map_arg()?;
                let key = self.read_mem(self.reg(2)?, map.key_size())?;
                if map.is_map_of_maps() {
                    match map.lookup_inner(&key) {
                        Some(inner) => Val::Ptr(Region::HeldMap(self.hold_map(inner)?), 0),
                        None => Val::Scalar(0),
                    }
                } else {
                    match map.lookup(&key) {
                        Some(value) => {
                            let held =
                                self.hold(value, map.prog_can_read(), map.prog_can_write())?;
                            Val::Ptr(Region::Value(held), 0)
                        }
                        None => Val::Scalar(0),
                    }
                }
            }
            FUNC_MAP_UPDATE_ELEM => {
                let map = self.map_arg()?;
                if map.is_map_of_maps() || !map.prog_can_write() {
                    return Err("update of a read-only map");
                }
                let key = self.read_mem(self.reg(2)?, map.key_size())?;
                let value = self.read_mem(self.reg(3)?, map.value_size())?;
                let flags = scalar(self.reg(4)?)?;
                match map.update(&key, &value, flags) {
                    Ok(()) => Val::Scalar(0),
                    Err(e) => errno(e),
                }
            }
            FUNC_MAP_DELETE_ELEM => {
                let map = self.map_arg()?;
                if map.is_map_of_maps() || !map.prog_can_write() {
                    return Err("delete from a read-only map");
                }
                let key = self.read_mem(self.reg(2)?, map.key_size())?;
                match map.delete(&key) {
                    Ok(()) => Val::Scalar(0),
                    Err(e) => errno(e),
                }
            }
            FUNC_KTIME_GET_NS => Val::Scalar(crate::time::uptime_nanos()),
            FUNC_GET_CURRENT_PID_TGID => match crate::sched::current() {
                Some(task) => {
                    let st = task.stats();
                    Val::Scalar((st.tgid << 32) | (st.ltid & 0xffff_ffff))
                }
                None => errno(abi::EINVAL),
            },
            FUNC_GET_CURRENT_COMM => {
                let dst = self.reg(1)?;
                let len = scalar(self.reg(2)?)? as u32 as usize;
                if len == 0 || len > STACK_SIZE {
                    return Err("invalid get_current_comm length");
                }
                let mut buf = alloc::vec![0u8; len];
                match crate::sched::current() {
                    Some(task) => {
                        let comm = task.comm();
                        let nul = comm.iter().position(|&b| b == 0).unwrap_or(comm.len());
                        let copy = nul.min(len - 1);
                        buf[..copy].copy_from_slice(&comm[..copy]);
                        self.write_mem(dst, &buf)?;
                        Val::Scalar(0)
                    }
                    None => {
                        self.write_mem(dst, &buf)?;
                        errno(abi::EINVAL)
                    }
                }
            }
            FUNC_GET_CURRENT_CGROUP_ID => Val::Scalar(crate::vfs::cgroup::current_cgroup().id),
            FUNC_PROBE_READ_KERNEL_STR => {
                let dst = self.reg(1)?;
                let len = scalar(self.reg(2)?)? as u32 as usize;
                if len > STACK_SIZE {
                    return Err("invalid probe_read_kernel_str length");
                }
                if len == 0 {
                    Val::Scalar(0)
                } else {
                    // Only tagged, readable memory can be probed. Preserve
                    // pointer tags: never expose their representation as bytes.
                    let source = self.reg(3)?;
                    let mut text = alloc::vec![0u8;len];
                    let mut copied = None;
                    if let Val::Ptr(region, off) = source {
                        for i in 0..len {
                            let Some(pos) = off.checked_add(i as i64) else {
                                break;
                            };
                            let byte = match (region, self.ctx) {
                                (
                                    Region::BtfObj(BPF_OBJ_SUPER_BLOCK),
                                    Ctx::LsmFileOpen { magic, .. },
                                ) => magic.to_le_bytes().get(pos as usize).copied(),
                                (Region::Stack | Region::Value(_), _) => {
                                    self.read_mem(Val::Ptr(region, pos), 1).ok().map(|v| v[0])
                                }
                                _ => None,
                            };
                            let Some(byte) = byte else {
                                break;
                            };
                            if byte == 0 || i + 1 == len {
                                copied = Some(i + 1);
                                break;
                            }
                            text[i] = byte;
                        }
                    }
                    if copied.is_none() {
                        text.fill(0);
                    }
                    self.write_mem(dst, &text)?;
                    copied.map_or_else(|| errno(abi::EFAULT), |n| Val::Scalar(n as u64))
                }
            }
            FUNC_PROBE_READ | FUNC_PROBE_READ_KERNEL => {
                let dst = self.reg(1)?;
                let len = scalar(self.reg(2)?)? as u32 as usize;
                if len > STACK_SIZE {
                    return Err("invalid probe_read_kernel length");
                }
                if len == 0 {
                    Val::Scalar(0)
                } else {
                    let loc = self.locate(dst, 0, len)?;
                    let src_val = self.reg(3)?;
                    let ok = match (src_val, self.ctx) {
                        (Val::Ptr(Region::BtfObj(kind), off), Ctx::LsmFileOpen { magic, .. })
                            if off >= 0 =>
                        {
                            let o = off as usize;
                            match (kind, o, len) {
                                (BPF_OBJ_FILE, 0, 8) => {
                                    self.store(
                                        &loc,
                                        8,
                                        Val::Ptr(Region::BtfObj(BPF_OBJ_INODE), 0),
                                    )?;
                                    true
                                }
                                (BPF_OBJ_INODE, 0, 8) => {
                                    self.store(
                                        &loc,
                                        8,
                                        Val::Ptr(Region::BtfObj(BPF_OBJ_SUPER_BLOCK), 0),
                                    )?;
                                    true
                                }
                                (BPF_OBJ_SUPER_BLOCK, o, sz) if o + sz <= 8 => {
                                    self.write_mem(dst, &magic.to_le_bytes()[o..o + sz])?;
                                    true
                                }
                                _ => false,
                            }
                        }
                        (Val::Ptr(Region::Stack | Region::Value(_), _), _) => {
                            if let Ok(bytes) = self.read_mem(src_val, len) {
                                self.write_mem(dst, &bytes)?;
                                true
                            } else {
                                false
                            }
                        }
                        _ => false,
                    };
                    if ok {
                        Val::Scalar(0)
                    } else {
                        self.write_mem(dst, &alloc::vec![0u8; len])?;
                        errno(abi::EFAULT)
                    }
                }
            }
            FUNC_GET_CURRENT_UID_GID => match crate::sched::current() {
                Some(task) => {
                    let creds = task.credentials();
                    Val::Scalar(((creds.gid as u64) << 32) | creds.uid as u64)
                }
                None => errno(abi::EINVAL),
            },
            FUNC_SKB_LOAD_BYTES => {
                let (Ctx::Skb(skb) | Ctx::Socket(skb)) = self.ctx else {
                    return Err("skb helper without an skb");
                };
                if self.reg(1)? != Val::Ptr(Region::Ctx, 0) {
                    return Err("skb helper argument is not the context");
                }
                // bpf_skb_load_bytes(skb, u32 offset, to, u32 len).
                let offset = scalar(self.reg(2)?)? as u32 as usize;
                let len = scalar(self.reg(4)?)? as u32 as usize;
                if len == 0 || len > STACK_SIZE * 16 {
                    return Err("invalid skb_load_bytes length");
                }
                let to = self.reg(3)?;
                // The destination must be valid for the whole length before
                // anything is copied.
                self.locate(to, 0, len)?;
                let data = skb.data;
                match offset.checked_add(len) {
                    Some(end) if offset <= i32::MAX as usize && end <= data.len() => {
                        let bytes = data[offset..end].to_vec();
                        self.write_mem(to, &bytes)?;
                        Val::Scalar(0)
                    }
                    _ => {
                        self.write_mem(to, &alloc::vec![0u8; len])?;
                        errno(abi::EFAULT)
                    }
                }
            }
            _ => return Err("unknown helper"),
        };
        for reg in 1..=5 {
            self.regs[reg] = Val::Scalar(0);
        }
        self.regs[0] = result;
        Ok(())
    }
}
