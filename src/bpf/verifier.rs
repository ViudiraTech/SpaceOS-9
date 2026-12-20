/*
 *
 *       src/bpf/verifier.rs
 *       eBPF program verifier (kernel/bpf/verifier.c, kernel/bpf/cfg.c)
 *
 *       2026/12/19 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Load-time checks, in the order Linux runs them:
//!
//! 1. `resolve_pseudo_ldimm64`: well-formed two-slot immediates, map fds
//!    turned into references held by the program.
//! 2. `check_subprogs`: every jump lands inside the program, and the last
//!    instruction is an exit or an unconditional jump.
//! 3. `check_cfg`: a depth-first walk from instruction 0 that rejects
//!    back-edges (this kernel has no bounded-loop support), unreachable
//!    instructions and jumps into the second slot of an `ld_imm64`.
//! 4. `do_check`: abstract interpretation of every reachable instruction:
//!    opcode and reserved-field validation, register initialisation, `r10`
//!    is read-only, pointer arithmetic rules, memory access bounds for the
//!    stack, the context and map values, helper argument types, and the
//!    return-value range at each exit.
//!
//! Without back-edges, instruction order is a topological order of the
//! control-flow graph, so step 4 is a single forward pass: the state at an
//! instruction is the join of the states flowing into it. The join only
//! widens (ranges grow, conflicting types become unusable), so the analysis
//! may refuse a program Linux's path-by-path exploration accepts, never the
//! reverse. Memory safety does not rest on this pass alone: the interpreter
//! checks every access again at run time (see `interp`).

use alloc::{string::String, sync::Arc, vec, vec::Vec};
use core::fmt::Write;

use super::{
    alu,
    ctx::{
        self, BPF_CGROUP_INET_EGRESS, BPF_OBJ_FILE, BPF_OBJ_INODE, BPF_OBJ_SUPER_BLOCK,
        BPF_PROG_TYPE_CGROUP_DEVICE, BPF_PROG_TYPE_CGROUP_SKB, BPF_PROG_TYPE_LSM,
        BPF_PROG_TYPE_SOCKET_FILTER,
    },
    insn::*,
    map::{BpfMap, Errno},
};
use crate::vfs::abi;

/// `BPF_COMPLEXITY_LIMIT_INSNS`.
pub const INSN_LIMIT: usize = 1_000_000;
/// `MAX_USED_MAPS`.
const MAX_USED_MAPS: usize = 64;
/// `BPF_MAX_VAR_OFF`: bound on pointer offsets.
const MAX_VAR_OFF: i64 = 1 << 29;

pub const FUNC_MAP_LOOKUP_ELEM: i32 = 1;
pub const FUNC_MAP_UPDATE_ELEM: i32 = 2;
pub const FUNC_MAP_DELETE_ELEM: i32 = 3;
pub const FUNC_KTIME_GET_NS: i32 = 5;
pub const FUNC_GET_CURRENT_PID_TGID: i32 = 14;
pub const FUNC_GET_CURRENT_UID_GID: i32 = 15;
pub const FUNC_GET_CURRENT_COMM: i32 = 16;
pub const FUNC_SKB_LOAD_BYTES: i32 = 26;
pub const FUNC_GET_CURRENT_CGROUP_ID: i32 = 80;
pub const FUNC_PROBE_READ: i32 = 4;
pub const FUNC_PROBE_READ_KERNEL: i32 = 113;
pub const FUNC_PROBE_READ_KERNEL_STR: i32 = 115;

fn helper_name(id: i32) -> Option<&'static str> {
    Some(match id {
        FUNC_MAP_LOOKUP_ELEM => "bpf_map_lookup_elem",
        FUNC_MAP_UPDATE_ELEM => "bpf_map_update_elem",
        FUNC_MAP_DELETE_ELEM => "bpf_map_delete_elem",
        FUNC_KTIME_GET_NS => "bpf_ktime_get_ns",
        FUNC_GET_CURRENT_PID_TGID => "bpf_get_current_pid_tgid",
        FUNC_GET_CURRENT_UID_GID => "bpf_get_current_uid_gid",
        FUNC_GET_CURRENT_COMM => "bpf_get_current_comm",
        FUNC_SKB_LOAD_BYTES => "bpf_skb_load_bytes",
        FUNC_GET_CURRENT_CGROUP_ID => "bpf_get_current_cgroup_id",
        FUNC_PROBE_READ => "bpf_probe_read",
        FUNC_PROBE_READ_KERNEL => "bpf_probe_read_kernel",
        FUNC_PROBE_READ_KERNEL_STR => "bpf_probe_read_kernel_str",
        _ => return None,
    })
}

/// `get_func_proto` of each supported program type.
fn helper_allowed(prog_type: u32, id: i32) -> bool {
    match id {
        FUNC_MAP_LOOKUP_ELEM
        | FUNC_MAP_UPDATE_ELEM
        | FUNC_MAP_DELETE_ELEM
        | FUNC_KTIME_GET_NS
        | FUNC_GET_CURRENT_PID_TGID
        | FUNC_GET_CURRENT_UID_GID
        | FUNC_GET_CURRENT_COMM
        | FUNC_GET_CURRENT_CGROUP_ID => true,
        FUNC_SKB_LOAD_BYTES => matches!(
            prog_type,
            BPF_PROG_TYPE_CGROUP_SKB | BPF_PROG_TYPE_SOCKET_FILTER
        ),
        FUNC_PROBE_READ | FUNC_PROBE_READ_KERNEL | FUNC_PROBE_READ_KERNEL_STR => {
            prog_type == BPF_PROG_TYPE_LSM
        }
        _ => false,
    }
}

/// Verifier log (`struct bpf_verifier_log`).
pub struct Log {
    pub level: u32,
    pub text: String,
}

impl Log {
    pub fn new(level: u32) -> Self {
        Self {
            level,
            text: String::new(),
        }
    }

    fn write(&mut self, args: core::fmt::Arguments<'_>) {
        if self.level != 0 {
            let _ = self.text.write_fmt(args);
        }
    }
}

macro_rules! vlog {
    ($log:expr, $($arg:tt)*) => {
        $log.write(format_args!($($arg)*))
    };
}

/// Abstract register (`struct bpf_reg_state`, reduced to what this kernel's
/// program types need). Offsets are inclusive ranges; a fixed offset has
/// `lo == hi`. Stack offsets are relative to `r10`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reg {
    NotInit,
    Scalar {
        lo: u64,
        hi: u64,
    },
    Ctx {
        lo: i64,
        hi: i64,
    },
    Stack {
        lo: i64,
        hi: i64,
    },
    MapValue {
        map: u16,
        inner: bool,
        lo: i64,
        hi: i64,
    },
    /// Result of `map_lookup_elem` before its null check. `id` ties copies
    /// of the same result together (0: no other copy is tracked).
    MapValueOrNull {
        map: u16,
        inner: bool,
        lo: i64,
        hi: i64,
        id: u32,
    },
    MapPtr {
        map: u16,
    },
    /// Inner map pointer returned by looking up a `HASH_OF_MAPS`.
    InnerMapPtr {
        outer: u16,
    },
    InnerMapPtrOrNull {
        outer: u16,
        id: u32,
    },
    /// Safe typed pointer to a synthetic kernel object in `lsm/file_open`.
    BtfPtr {
        kind: u8,
        off: i64,
    },
    /// Two paths joined with incompatible types; any use is refused.
    Mixed,
}

const UNKNOWN: Reg = Reg::Scalar {
    lo: 0,
    hi: u64::MAX,
};

impl Reg {
    const fn constant(value: u64) -> Self {
        Reg::Scalar {
            lo: value,
            hi: value,
        }
    }

    fn is_pointer(self) -> bool {
        !matches!(self, Reg::Scalar { .. } | Reg::NotInit)
    }

    fn const_value(self) -> Option<u64> {
        match self {
            Reg::Scalar { lo, hi } if lo == hi => Some(lo),
            _ => None,
        }
    }

    /// `reg_type_str`.
    fn type_str(self) -> &'static str {
        match self {
            Reg::NotInit => "?",
            Reg::Scalar { .. } => "scalar",
            Reg::Ctx { .. } => "ctx",
            Reg::Stack { .. } => "fp",
            Reg::MapValue { .. } => "map_value",
            Reg::MapValueOrNull { .. } => "map_value_or_null",
            Reg::MapPtr { .. } | Reg::InnerMapPtr { .. } => "map_ptr",
            Reg::InnerMapPtrOrNull { .. } => "map_ptr_or_null",
            Reg::BtfPtr { .. } => "ptr_",
            Reg::Mixed => "mixed",
        }
    }

    fn join(self, other: Reg) -> Reg {
        use Reg::*;
        if self == other {
            return self;
        }
        let zero = Reg::constant(0);
        match (self, other) {
            (NotInit, _) | (_, NotInit) => NotInit,
            (Scalar { lo: a, hi: b }, Scalar { lo: c, hi: d }) => Scalar {
                lo: a.min(c),
                hi: b.max(d),
            },
            (Ctx { lo: a, hi: b }, Ctx { lo: c, hi: d }) => Ctx {
                lo: a.min(c),
                hi: b.max(d),
            },
            (Stack { lo: a, hi: b }, Stack { lo: c, hi: d }) => Stack {
                lo: a.min(c),
                hi: b.max(d),
            },
            (
                MapValue {
                    map: m,
                    inner: im,
                    lo: a,
                    hi: b,
                },
                MapValue {
                    map: n,
                    inner: jn,
                    lo: c,
                    hi: d,
                },
            ) if m == n && im == jn => MapValue {
                map: m,
                inner: im,
                lo: a.min(c),
                hi: b.max(d),
            },
            (
                MapValueOrNull {
                    map: m,
                    inner: im,
                    lo: a,
                    hi: b,
                    id: i,
                },
                MapValueOrNull {
                    map: n,
                    inner: jn,
                    lo: c,
                    hi: d,
                    id: j,
                },
            ) if m == n && im == jn => MapValueOrNull {
                map: m,
                inner: im,
                lo: a.min(c),
                hi: b.max(d),
                id: if i == j { i } else { 0 },
            },
            (
                MapValue { map, inner, lo, hi },
                MapValueOrNull {
                    map: n,
                    inner: jn,
                    lo: c,
                    hi: d,
                    ..
                },
            )
            | (
                MapValueOrNull {
                    map: n,
                    inner: jn,
                    lo: c,
                    hi: d,
                    ..
                },
                MapValue { map, inner, lo, hi },
            ) if map == n && inner == jn => MapValueOrNull {
                map,
                inner,
                lo: lo.min(c),
                hi: hi.max(d),
                id: 0,
            },
            (MapValueOrNull { .. }, z) | (z, MapValueOrNull { .. }) if z == zero => {
                if let MapValueOrNull {
                    map, inner, lo, hi, ..
                } = if self == zero { other } else { self }
                {
                    MapValueOrNull {
                        map,
                        inner,
                        lo,
                        hi,
                        id: 0,
                    }
                } else {
                    Mixed
                }
            }
            (MapValue { map, inner, lo, hi }, z) | (z, MapValue { map, inner, lo, hi })
                if z == zero =>
            {
                MapValueOrNull {
                    map,
                    inner,
                    lo,
                    hi,
                    id: 0,
                }
            }
            (InnerMapPtrOrNull { outer: a, id: i }, InnerMapPtrOrNull { outer: b, id: j })
                if a == b =>
            {
                InnerMapPtrOrNull {
                    outer: a,
                    id: if i == j { i } else { 0 },
                }
            }
            (InnerMapPtr { outer: a }, InnerMapPtrOrNull { outer: b, .. })
            | (InnerMapPtrOrNull { outer: b, .. }, InnerMapPtr { outer: a })
                if a == b =>
            {
                InnerMapPtrOrNull { outer: a, id: 0 }
            }
            (InnerMapPtrOrNull { outer, .. }, z)
            | (z, InnerMapPtrOrNull { outer, .. })
            | (InnerMapPtr { outer }, z)
            | (z, InnerMapPtr { outer })
                if z == zero =>
            {
                InnerMapPtrOrNull { outer, id: 0 }
            }
            _ => Mixed,
        }
    }
}

const STACK_SLOTS: usize = STACK_SIZE / 8;

/// Verifier state at one instruction.
#[derive(Clone, PartialEq, Eq)]
struct State {
    regs: [Reg; MAX_BPF_REG as usize],
    /// One bit per stack byte (index 0 is `r10 - 512`): written on every
    /// path reaching this point.
    init: [u64; STACK_SIZE / 64],
    /// Registers spilled to an 8-byte stack slot with one 8-byte store.
    spill: [Option<Reg>; STACK_SLOTS],
}

impl State {
    fn entry() -> Self {
        let mut regs = [Reg::NotInit; MAX_BPF_REG as usize];
        regs[1] = Reg::Ctx { lo: 0, hi: 0 };
        regs[BPF_REG_FP as usize] = Reg::Stack { lo: 0, hi: 0 };
        Self {
            regs,
            init: [0; STACK_SIZE / 64],
            spill: [None; STACK_SLOTS],
        }
    }

    fn join(&mut self, other: &State) {
        for (reg, theirs) in self.regs.iter_mut().zip(other.regs.iter()) {
            *reg = reg.join(*theirs);
        }
        for (word, theirs) in self.init.iter_mut().zip(other.init.iter()) {
            *word &= theirs;
        }
        for (slot, theirs) in self.spill.iter_mut().zip(other.spill.iter()) {
            *slot = match (*slot, *theirs) {
                (None, None) => None,
                (Some(a), Some(b)) => Some(a.join(b)),
                // A spilled pointer on one path and plain bytes on the
                // other: the slot cannot be reloaded as either.
                (Some(a), None) | (None, Some(a)) if a.is_pointer() => Some(Reg::Mixed),
                _ => None,
            };
        }
    }

    fn byte_init(&self, index: usize) -> bool {
        self.init[index / 64] & (1 << (index % 64)) != 0
    }

    fn mark_init(&mut self, index: usize) {
        self.init[index / 64] |= 1 << (index % 64);
    }

    /// Record a store of `size` bytes at stack byte `start`.
    fn stack_store(&mut self, start: usize, size: usize, value: Option<Reg>) {
        for index in start..start + size {
            self.mark_init(index);
        }
        for slot in start / 8..=(start + size - 1) / 8 {
            self.spill[slot] = None;
        }
        if let Some(value) = value
            && size == 8
            && start % 8 == 0
        {
            self.spill[start / 8] = Some(value);
        }
    }

    /// Replace every copy of map lookup result `id` after its null check.
    fn resolve_null(&mut self, id: u32, null: bool) {
        let fix = |reg: &mut Reg| match *reg {
            Reg::MapValueOrNull {
                map,
                inner,
                lo,
                hi,
                id: other,
            } if other == id => {
                *reg = if null {
                    Reg::constant(0)
                } else {
                    Reg::MapValue { map, inner, lo, hi }
                };
            }
            Reg::InnerMapPtrOrNull { outer, id: other } if other == id => {
                *reg = if null {
                    Reg::constant(0)
                } else {
                    Reg::InnerMapPtr { outer }
                };
            }
            _ => {}
        };
        for reg in self.regs.iter_mut() {
            fix(reg);
        }
        for slot in self.spill.iter_mut().flatten() {
            fix(slot);
        }
    }
}

/// Outcome of a successful verification.
pub struct Verified {
    pub maps: Vec<Arc<BpfMap>>,
    /// `prog->enforce_expected_attach_type`.
    pub enforce_expected_attach_type: bool,
    pub processed: u32,
}

struct Verifier<'a> {
    insns: &'a [Insn],
    prog_type: u32,
    expected_attach_type: u32,
    maps: &'a [Arc<BpfMap>],
    log: &'a mut Log,
    next_id: u32,
    enforce_expected: bool,
    /// `BPF_F_STRICT_ALIGNMENT`: every stack and map value access must be
    /// naturally aligned, not only atomic ones.
    strict_alignment: bool,
}

/// Verify `insns` for a program of `prog_type`. `map_of_fd` resolves the
/// map fds of `BPF_PSEUDO_MAP_FD`/`BPF_PSEUDO_MAP_VALUE` loads; their `imm`
/// is rewritten to an index into the returned map list, which the program
/// keeps (`env->used_maps`). Errors are reported in `log` in Linux's words
/// and returned as an errno.
pub fn verify(
    insns: &mut [Insn],
    prog_type: u32,
    expected_attach_type: u32,
    strict_alignment: bool,
    log: &mut Log,
    mut map_of_fd: impl FnMut(i32) -> Result<Arc<BpfMap>, Errno>,
) -> Result<Verified, Errno> {
    let maps = resolve_pseudo_ldimm64(insns, log, &mut map_of_fd)?;
    check_subprogs(insns, log)?;
    check_cfg(insns, log)?;
    let mut verifier = Verifier {
        insns,
        prog_type,
        expected_attach_type,
        maps: &maps,
        log,
        next_id: 1,
        enforce_expected: false,
        strict_alignment,
    };
    let processed = verifier.do_check()?;
    let enforce = verifier.enforce_expected;
    Ok(Verified {
        maps,
        enforce_expected_attach_type: enforce,
        processed,
    })
}

// Like bpf_opcode_in_insntable(), validate the complete opcode before
// interpreting its fields or calculating jump targets. In particular,
// JMP32 has an immediate JA, but no register JA, CALL or EXIT.
fn supported_opcode(code: u8) -> bool {
    match class(code) {
        BPF_LD => {
            code == BPF_LD | BPF_IMM | BPF_DW
                || matches!(mode(code), BPF_ABS | BPF_IND) && size(code) != BPF_DW
        }
        BPF_LDX => mode(code) == BPF_MEM || mode(code) == BPF_MEMSX && size(code) != BPF_DW,
        BPF_ST => mode(code) == BPF_MEM,
        BPF_STX => matches!(mode(code), BPF_MEM | BPF_ATOMIC),
        BPF_ALU | BPF_ALU64 => match op(code) {
            BPF_NEG => src(code) == BPF_K,
            BPF_END => class(code) == BPF_ALU || src(code) == BPF_K,
            op => op <= BPF_ARSH,
        },
        BPF_JMP | BPF_JMP32 => match op(code) {
            BPF_JA => src(code) == BPF_K,
            BPF_CALL | BPF_EXIT => class(code) == BPF_JMP && src(code) == BPF_K,
            op => op <= BPF_JSLE,
        },
        _ => false,
    }
}

fn resolve_pseudo_ldimm64(
    insns: &mut [Insn],
    log: &mut Log,
    map_of_fd: &mut impl FnMut(i32) -> Result<Arc<BpfMap>, Errno>,
) -> Result<Vec<Arc<BpfMap>>, Errno> {
    let mut maps: Vec<Arc<BpfMap>> = Vec::new();
    let mut i = 0;
    while i < insns.len() {
        let insn = insns[i];
        if !supported_opcode(insn.code) {
            vlog!(log, "unknown opcode {:02x}\n", insn.code);
            return Err(abi::EINVAL);
        }
        if class(insn.code) == BPF_LDX && insn.imm != 0 {
            vlog!(log, "BPF_LDX uses reserved fields\n");
            return Err(abi::EINVAL);
        }
        if !insn.is_ld_imm64() {
            i += 1;
            continue;
        }
        if i == insns.len() - 1
            || insns[i + 1].code != 0
            || insns[i + 1].dst != 0
            || insns[i + 1].src != 0
            || insns[i + 1].off != 0
        {
            vlog!(log, "invalid bpf_ld_imm64 insn\n");
            return Err(abi::EINVAL);
        }
        match insn.src {
            0 => {}
            BPF_PSEUDO_MAP_FD | BPF_PSEUDO_MAP_VALUE => {
                if insn.src == BPF_PSEUDO_MAP_FD && insns[i + 1].imm != 0 {
                    vlog!(log, "unrecognized bpf_ld_imm64 insn\n");
                    return Err(abi::EINVAL);
                }
                let map = map_of_fd(insn.imm).inspect_err(|_| {
                    vlog!(log, "fd {} is not pointing to valid bpf_map\n", insn.imm);
                })?;
                if insn.src == BPF_PSEUDO_MAP_VALUE {
                    // array_map_direct_value_addr(): single-element arrays.
                    let off = insns[i + 1].imm as u32;
                    let error = if map.attr.map_type != super::map::BPF_MAP_TYPE_ARRAY
                        || map.attr.max_entries != 1
                    {
                        Some(abi::EOPNOTSUPP)
                    } else if off >= map.attr.value_size {
                        Some(abi::EPERM)
                    } else {
                        None
                    };
                    if let Some(error) = error {
                        vlog!(
                            log,
                            "invalid access to map value pointer, value_size={} off={}\n",
                            map.attr.value_size,
                            off
                        );
                        return Err(error);
                    }
                }
                let index = match maps.iter().position(|known| Arc::ptr_eq(known, &map)) {
                    Some(index) => index,
                    None => {
                        if maps.len() >= MAX_USED_MAPS {
                            vlog!(
                                log,
                                "The total number of maps per program has reached the limit of {}\n",
                                MAX_USED_MAPS
                            );
                            return Err(abi::E2BIG);
                        }
                        maps.push(map);
                        maps.len() - 1
                    }
                };
                insns[i].imm = index as i32;
            }
            _ => {
                // BTF ids, subprogram addresses and fd_array indexes need
                // BTF and bpf-to-bpf calls, which this kernel does not have.
                vlog!(log, "unrecognized bpf_ld_imm64 insn\n");
                return Err(abi::EINVAL);
            }
        }
        i += 2;
    }
    Ok(maps)
}

/// Target of the jump at `i`, or `None` for calls and exits.
fn jump_target(insns: &[Insn], i: usize) -> Option<i64> {
    let insn = insns[i];
    let cls = class(insn.code);
    if cls != BPF_JMP && cls != BPF_JMP32 {
        return None;
    }
    match op(insn.code) {
        BPF_CALL | BPF_EXIT => None,
        // BPF_JMP32 | BPF_JA ("gotol") carries its offset in imm.
        BPF_JA if cls == BPF_JMP32 => Some(i as i64 + insn.imm as i64 + 1),
        _ => Some(i as i64 + insn.off as i64 + 1),
    }
}

fn check_subprogs(insns: &[Insn], log: &mut Log) -> Result<(), Errno> {
    for i in 0..insns.len() {
        if let Some(target) = jump_target(insns, i)
            && (target < 0 || target >= insns.len() as i64)
        {
            vlog!(log, "jump out of range from insn {} to {}\n", i, target);
            return Err(abi::EINVAL);
        }
    }
    let last = insns[insns.len() - 1].code;
    if last != BPF_JMP | BPF_EXIT && last != BPF_JMP | BPF_JA && last != BPF_JMP32 | BPF_JA {
        vlog!(log, "last insn is not an exit or jmp\n");
        return Err(abi::EINVAL);
    }
    Ok(())
}

/// Successors of instruction `i` in the control-flow graph.
fn successors(insns: &[Insn], i: usize) -> ([i64; 2], usize) {
    let insn = insns[i];
    let cls = class(insn.code);
    if cls == BPF_JMP || cls == BPF_JMP32 {
        match op(insn.code) {
            BPF_EXIT => return ([0, 0], 0),
            BPF_CALL => return ([i as i64 + 1, 0], 1),
            BPF_JA => return ([jump_target(insns, i).unwrap(), 0], 1),
            _ => return ([i as i64 + 1, jump_target(insns, i).unwrap()], 2),
        }
    }
    let step = if insn.is_ld_imm64() { 2 } else { 1 };
    ([(i + step) as i64, 0], 1)
}

/// `check_cfg`: iterative depth-first search. A successor still on the DFS
/// stack is a back-edge.
fn check_cfg(insns: &[Insn], log: &mut Log) -> Result<(), Errno> {
    const DISCOVERED: u8 = 1;
    const EXPLORED: u8 = 2;
    let n = insns.len();
    let mut state = vec![0u8; n];
    // (instruction, next successor to visit)
    let mut stack: Vec<(usize, usize)> = vec![(0, 0)];
    state[0] = DISCOVERED;
    while let Some(&mut (t, ref mut next)) = stack.last_mut() {
        let (succ, count) = successors(insns, t);
        if *next == count {
            state[t] = EXPLORED;
            stack.pop();
            continue;
        }
        let w = succ[*next];
        *next += 1;
        if w < 0 || w >= n as i64 {
            vlog!(log, "jump out of range from insn {} to {}\n", t, w);
            return Err(abi::EINVAL);
        }
        let w = w as usize;
        match state[w] {
            0 => {
                state[w] = DISCOVERED;
                stack.push((w, 0));
            }
            DISCOVERED => {
                vlog!(log, "back-edge from insn {} to {}\n", t, w);
                return Err(abi::EINVAL);
            }
            _ => {}
        }
    }
    let mut i = 0;
    while i < n {
        if state[i] != EXPLORED {
            vlog!(log, "unreachable insn {}\n", i);
            return Err(abi::EINVAL);
        }
        if insns[i].is_ld_imm64() {
            if state[i + 1] != 0 {
                vlog!(log, "jump into the middle of ldimm64 insn {}\n", i);
                return Err(abi::EINVAL);
            }
            i += 1;
        }
        i += 1;
    }
    Ok(())
}

/// Return-value range a program of this type must produce
/// (`return_retval_range`).
fn retval_range(prog_type: u32, expected_attach_type: u32) -> (u64, u64) {
    if prog_type == BPF_PROG_TYPE_CGROUP_SKB && expected_attach_type == BPF_CGROUP_INET_EGRESS {
        (0, 3)
    } else {
        (0, 1)
    }
}

impl Verifier<'_> {
    fn reject(&mut self, errno: Errno, args: core::fmt::Arguments<'_>) -> Errno {
        self.log.write(args);
        errno
    }

    fn check_reg_index(&mut self, reg: u8) -> Result<(), Errno> {
        if reg >= MAX_BPF_REG {
            return Err(self.reject(abi::EINVAL, format_args!("R{} is invalid\n", reg)));
        }
        Ok(())
    }

    /// `check_reg_arg(..., SRC_OP)`.
    fn read_reg(&mut self, state: &State, reg: u8) -> Result<Reg, Errno> {
        self.check_reg_index(reg)?;
        let value = state.regs[reg as usize];
        if value == Reg::NotInit {
            return Err(self.reject(abi::EACCES, format_args!("R{} !read_ok\n", reg)));
        }
        Ok(value)
    }

    /// `check_reg_arg(..., DST_OP)`.
    fn check_dst(&mut self, reg: u8) -> Result<(), Errno> {
        self.check_reg_index(reg)?;
        if reg == BPF_REG_FP {
            return Err(self.reject(abi::EACCES, format_args!("frame pointer is read only\n")));
        }
        Ok(())
    }

    fn do_check(&mut self) -> Result<u32, Errno> {
        let n = self.insns.len();
        let mut incoming: Vec<Option<State>> = vec![None; n];
        incoming[0] = Some(State::entry());
        let mut processed = 0u32;
        let mut i = 0;
        while i < n {
            let Some(mut state) = incoming[i].take() else {
                i += if self.insns[i].is_ld_imm64() { 2 } else { 1 };
                continue;
            };
            processed += 1;
            let insn = self.insns[i];
            let step = if insn.is_ld_imm64() { 2 } else { 1 };
            let flow = |target: usize, state: State, incoming: &mut Vec<Option<State>>| {
                match &mut incoming[target] {
                    Some(existing) => existing.join(&state),
                    slot => *slot = Some(state),
                }
            };
            match class(insn.code) {
                BPF_ALU | BPF_ALU64 => {
                    self.check_alu(&mut state, insn)?;
                    flow(i + 1, state, &mut incoming);
                }
                BPF_LDX => {
                    self.check_ldx(&mut state, insn)?;
                    flow(i + 1, state, &mut incoming);
                }
                BPF_STX if mode(insn.code) == BPF_ATOMIC => {
                    self.check_atomic(&mut state, insn)?;
                    flow(i + 1, state, &mut incoming);
                }
                BPF_STX | BPF_ST => {
                    self.check_store(&mut state, insn)?;
                    flow(i + 1, state, &mut incoming);
                }
                BPF_LD => {
                    self.check_ld(&mut state, insn, self.insns[i + 1])?;
                    flow(i + 2, state, &mut incoming);
                }
                BPF_JMP | BPF_JMP32 => match op(insn.code) {
                    BPF_EXIT => self.check_exit(&state, insn)?,
                    BPF_CALL => {
                        self.check_call(&mut state, insn)?;
                        flow(i + 1, state, &mut incoming);
                    }
                    BPF_JA => {
                        self.check_ja(insn)?;
                        let target = jump_target(self.insns, i).unwrap() as usize;
                        flow(target, state, &mut incoming);
                    }
                    _ => {
                        let target = jump_target(self.insns, i).unwrap() as usize;
                        let (taken, fall) = self.check_cond_jmp(state, insn)?;
                        if let Some(fall) = fall {
                            flow(i + 1, fall, &mut incoming);
                        }
                        if let Some(taken) = taken {
                            flow(target, taken, &mut incoming);
                        }
                    }
                },
                _ => unreachable!(),
            }
            i += step;
        }
        vlog!(
            self.log,
            "processed {} insns (limit {}) max_states_per_insn 1 total_states {} peak_states {} mark_read 0\n",
            processed,
            INSN_LIMIT,
            processed,
            processed
        );
        Ok(processed)
    }

    fn unknown_opcode(&mut self, insn: Insn) -> Errno {
        self.reject(
            abi::EINVAL,
            format_args!("unknown opcode {:02x}\n", insn.code),
        )
    }

    // ---- ALU ------------------------------------------------------------

    fn check_alu(&mut self, state: &mut State, insn: Insn) -> Result<(), Errno> {
        let is64 = class(insn.code) == BPF_ALU64;
        let opcode = op(insn.code);
        let src_x = src(insn.code) == BPF_X;
        match opcode {
            BPF_NEG => {
                if src_x || insn.src != 0 || insn.off != 0 || insn.imm != 0 {
                    return Err(
                        self.reject(abi::EINVAL, format_args!("BPF_NEG uses reserved fields\n"))
                    );
                }
            }
            BPF_END => {
                if insn.src != 0
                    || insn.off != 0
                    || !matches!(insn.imm, 16 | 32 | 64)
                    || (is64 && src_x)
                {
                    return Err(
                        self.reject(abi::EINVAL, format_args!("BPF_END uses reserved fields\n"))
                    );
                }
            }
            BPF_MOV => {
                let bad = if src_x {
                    insn.imm != 0
                        || !(insn.off == 0
                            || (is64 && matches!(insn.off, 8 | 16 | 32))
                            || (!is64 && matches!(insn.off, 8 | 16)))
                } else {
                    insn.src != 0 || insn.off != 0
                };
                if bad {
                    return Err(
                        self.reject(abi::EINVAL, format_args!("BPF_MOV uses reserved fields\n"))
                    );
                }
            }
            BPF_ADD | BPF_SUB | BPF_MUL | BPF_DIV | BPF_OR | BPF_AND | BPF_LSH | BPF_RSH
            | BPF_MOD | BPF_XOR | BPF_ARSH => {
                let off_ok =
                    insn.off == 0 || (insn.off == 1 && matches!(opcode, BPF_DIV | BPF_MOD));
                let bad = if src_x {
                    insn.imm != 0 || !off_ok
                } else {
                    insn.src != 0 || !off_ok
                };
                if bad {
                    return Err(
                        self.reject(abi::EINVAL, format_args!("BPF_ALU uses reserved fields\n"))
                    );
                }
                if !src_x && matches!(opcode, BPF_DIV | BPF_MOD) && insn.imm == 0 {
                    return Err(self.reject(abi::EINVAL, format_args!("div by zero\n")));
                }
                if !src_x && matches!(opcode, BPF_LSH | BPF_RSH | BPF_ARSH) {
                    let width = if is64 { 64 } else { 32 };
                    if insn.imm < 0 || insn.imm >= width {
                        return Err(
                            self.reject(abi::EINVAL, format_args!("invalid shift {}\n", insn.imm))
                        );
                    }
                }
            }
            _ => {
                return Err(self.reject(
                    abi::EINVAL,
                    format_args!("invalid BPF_ALU opcode {:x}\n", opcode),
                ));
            }
        }

        // Operands.
        let src_val = if src_x && !matches!(opcode, BPF_NEG | BPF_END) {
            Some(self.read_reg(state, insn.src)?)
        } else {
            None
        };
        if opcode != BPF_MOV {
            self.read_reg(state, insn.dst)?;
        }
        self.check_dst(insn.dst)?;
        let dst_val = state.regs[insn.dst as usize];

        if opcode == BPF_MOV {
            let result = match src_val {
                Some(value) if value.is_pointer() => {
                    if !is64 || insn.off != 0 {
                        // A pointer is an opaque handle here; its bits
                        // cannot be copied into a scalar.
                        return Err(self.reject(
                            abi::EACCES,
                            format_args!("R{} partial copy of pointer\n", insn.src),
                        ));
                    }
                    value
                }
                Some(Reg::Scalar { lo, hi }) => {
                    if lo == hi {
                        Reg::constant(alu::alu(is64, BPF_MOV, BPF_X, 0, lo, insn.off, 0))
                    } else if is64 && insn.off == 0 {
                        Reg::Scalar { lo, hi }
                    } else if !is64 && insn.off == 0 && hi <= u32::MAX as u64 {
                        Reg::Scalar { lo, hi }
                    } else if is64 {
                        UNKNOWN
                    } else {
                        Reg::Scalar {
                            lo: 0,
                            hi: u32::MAX as u64,
                        }
                    }
                }
                Some(_) => unreachable!(),
                None => Reg::constant(if is64 {
                    insn.imm as i64 as u64
                } else {
                    insn.imm as u32 as u64
                }),
            };
            state.regs[insn.dst as usize] = result;
            return Ok(());
        }

        // Pointer arithmetic.
        let src_reg = src_val.unwrap_or(Reg::constant(insn.imm as i64 as u64));
        if dst_val.is_pointer() || src_reg.is_pointer() {
            let result = self.pointer_alu(insn, is64, opcode, dst_val, src_reg)?;
            state.regs[insn.dst as usize] = result;
            return Ok(());
        }

        // Scalar arithmetic.
        let Reg::Scalar { lo: dlo, hi: dhi } = dst_val else {
            unreachable!()
        };
        let Reg::Scalar { lo: slo, hi: shi } = src_reg else {
            unreachable!()
        };
        let src_const = if src_x {
            (slo == shi).then_some(slo)
        } else {
            Some(if is64 {
                insn.imm as i64 as u64
            } else {
                insn.imm as u32 as u64
            })
        };
        let full = if is64 { u64::MAX } else { u32::MAX as u64 };
        let result = if let (Some(dst), Some(srcv)) = ((dlo == dhi).then_some(dlo), src_const) {
            Reg::constant(alu::alu(
                is64,
                opcode,
                src(insn.code),
                dst,
                srcv,
                insn.off,
                insn.imm,
            ))
        } else {
            let in32 = |hi: u64| is64 || hi <= u32::MAX as u64;
            match (opcode, src_const) {
                (BPF_AND, Some(mask)) => Reg::Scalar {
                    lo: 0,
                    hi: (mask & full).min(if in32(dhi) { dhi } else { full }),
                },
                (BPF_RSH, Some(shift)) if in32(dhi) => {
                    let shift = shift & if is64 { 63 } else { 31 };
                    Reg::Scalar {
                        lo: dlo >> shift,
                        hi: dhi >> shift,
                    }
                }
                (BPF_MOD, Some(divisor)) if divisor != 0 && insn.off == 0 => Reg::Scalar {
                    lo: 0,
                    hi: (divisor & full) - 1,
                },
                (BPF_ADD, _) if in32(dhi) && in32(shi) => {
                    match (dlo.checked_add(slo), dhi.checked_add(shi)) {
                        (Some(lo), Some(hi)) if hi <= full => Reg::Scalar { lo, hi },
                        _ => Reg::Scalar { lo: 0, hi: full },
                    }
                }
                (BPF_SUB, _) if in32(dhi) && in32(shi) && dlo >= shi => Reg::Scalar {
                    lo: dlo - shi,
                    hi: dhi - slo,
                },
                _ => Reg::Scalar { lo: 0, hi: full },
            }
        };
        state.regs[insn.dst as usize] = result;
        Ok(())
    }

    fn pointer_alu(
        &mut self,
        insn: Insn,
        is64: bool,
        opcode: u8,
        dst: Reg,
        src: Reg,
    ) -> Result<Reg, Errno> {
        if !is64 {
            let reg = if dst.is_pointer() { insn.dst } else { insn.src };
            return Err(self.reject(
                abi::EACCES,
                format_args!("R{} 32-bit pointer arithmetic prohibited\n", reg),
            ));
        }
        if dst.is_pointer() && src.is_pointer() {
            // Only the distance between two stack pointers is a value
            // that exists independently of where the stack lives.
            if opcode == BPF_SUB
                && let (Reg::Stack { lo: a, hi: b }, Reg::Stack { lo: c, hi: d }) = (dst, src)
            {
                if a == b && c == d {
                    return Ok(Reg::constant((a - c) as u64));
                }
                return Ok(UNKNOWN);
            }
            return Err(self.reject(
                abi::EACCES,
                format_args!(
                    "R{} pointer {} pointer prohibited\n",
                    insn.dst,
                    alu::op_name(opcode)
                ),
            ));
        }
        let (pointer, scalar, pointer_reg) = if dst.is_pointer() {
            (dst, src, insn.dst)
        } else {
            (src, dst, insn.src)
        };
        if !matches!(opcode, BPF_ADD | BPF_SUB) || (opcode == BPF_SUB && !dst.is_pointer()) {
            if matches!(opcode, BPF_AND | BPF_OR | BPF_XOR) {
                return Err(self.reject(
                    abi::EACCES,
                    format_args!(
                        "R{} bitwise operator {} on pointer prohibited\n",
                        pointer_reg,
                        alu::op_name(opcode)
                    ),
                ));
            }
            return Err(self.reject(
                abi::EACCES,
                format_args!(
                    "R{} pointer arithmetic with {} operator prohibited\n",
                    pointer_reg,
                    alu::op_name(opcode)
                ),
            ));
        }
        let Reg::Scalar { lo: slo, hi: shi } = scalar else {
            unreachable!()
        };
        let (slo, shi) = (slo as i64, shi as i64);
        if slo > shi {
            // The unsigned range crosses the sign boundary.
            return Err(self.reject(
                abi::EACCES,
                format_args!(
                    "R{} math between {} pointer and register with unbounded min value is not allowed\n",
                    pointer_reg,
                    pointer.type_str()
                ),
            ));
        }
        let (dlo, dhi) = if opcode == BPF_ADD {
            (slo, shi)
        } else {
            (shi.wrapping_neg(), slo.wrapping_neg())
        };
        let shift = |lo: i64, hi: i64| -> Option<(i64, i64)> {
            let lo = lo.checked_add(dlo)?;
            let hi = hi.checked_add(dhi)?;
            (lo > -MAX_VAR_OFF && hi < MAX_VAR_OFF).then_some((lo, hi))
        };
        let out_of_bounds = |me: &mut Self| {
            me.reject(
                abi::EACCES,
                format_args!(
                    "value {} makes {} pointer be out of bounds\n",
                    dlo,
                    pointer.type_str()
                ),
            )
        };
        Ok(match pointer {
            Reg::Ctx { lo, hi } => {
                if slo != shi {
                    return Err(self.reject(
                        abi::EACCES,
                        format_args!("R{} variable ctx access prohibited\n", pointer_reg),
                    ));
                }
                let (lo, hi) = shift(lo, hi).ok_or_else(|| out_of_bounds(self))?;
                Reg::Ctx { lo, hi }
            }
            Reg::Stack { lo, hi } => {
                let (lo, hi) = shift(lo, hi).ok_or_else(|| out_of_bounds(self))?;
                Reg::Stack { lo, hi }
            }
            Reg::MapValue { map, inner, lo, hi } => {
                let (lo, hi) = shift(lo, hi).ok_or_else(|| out_of_bounds(self))?;
                Reg::MapValue { map, inner, lo, hi }
            }
            Reg::BtfPtr { kind, off } if slo == shi => {
                let next = off.checked_add(dlo).ok_or_else(|| out_of_bounds(self))?;
                if !(0..=8).contains(&next) {
                    return Err(out_of_bounds(self));
                }
                Reg::BtfPtr { kind, off: next }
            }
            other => {
                let what = if matches!(
                    other,
                    Reg::MapValueOrNull { .. } | Reg::InnerMapPtrOrNull { .. }
                ) {
                    ", null-check it first"
                } else {
                    ""
                };
                return Err(self.reject(
                    abi::EACCES,
                    format_args!(
                        "R{} pointer arithmetic on {} prohibited{}\n",
                        pointer_reg,
                        other.type_str(),
                        what
                    ),
                ));
            }
        })
    }

    // ---- memory -----------------------------------------------------------

    /// Check an access of `size` bytes at `base + off` and return the
    /// register value a load produces (for writes, `value` is stored).
    fn check_mem(
        &mut self,
        state: &mut State,
        base_reg: u8,
        off: i16,
        size: usize,
        write: Option<Reg>,
        atomic: bool,
    ) -> Result<Reg, Errno> {
        let base = state.regs[base_reg as usize];
        let off = off as i64;
        match base {
            Reg::Stack { lo, hi } => {
                let (start, end) = (lo + off, hi + off + size as i64);
                if lo != hi {
                    if write.is_some() {
                        // A variable-offset store would leave the set of
                        // written bytes unknown.
                        return Err(self.reject(
                            abi::EACCES,
                            format_args!(
                                "variable stack access var_off=({}; {}) off={} size={}\n",
                                lo, hi, off, size
                            ),
                        ));
                    }
                }
                if start < -(STACK_SIZE as i64) || end > 0 {
                    let what = if write.is_some() {
                        "write to"
                    } else {
                        "read from"
                    };
                    return Err(self.reject(
                        abi::EACCES,
                        format_args!(
                            "invalid {} stack R{} off={} size={}\n",
                            what, base_reg, start, size
                        ),
                    ));
                }
                if (atomic || self.strict_alignment) && start % size as i64 != 0 {
                    return Err(self.reject(
                        abi::EACCES,
                        format_args!("misaligned stack access off {}+{} size {}\n", lo, off, size),
                    ));
                }
                let first = (start + STACK_SIZE as i64) as usize;
                let last = (end + STACK_SIZE as i64) as usize;
                match write {
                    Some(value) => {
                        if value.is_pointer() {
                            if size != 8 {
                                return Err(self.reject(
                                    abi::EACCES,
                                    format_args!("invalid size of register spill\n"),
                                ));
                            }
                            if first % 8 != 0 {
                                return Err(self.reject(
                                    abi::EACCES,
                                    format_args!(
                                        "misaligned stack access off {}+{} size {}\n",
                                        lo, off, size
                                    ),
                                ));
                            }
                        }
                        state.stack_store(first, size, Some(value));
                        Ok(value)
                    }
                    None => {
                        for index in first..last {
                            if !state.byte_init(index) {
                                return Err(self.reject(
                                    abi::EACCES,
                                    format_args!(
                                        "invalid read from stack off {}+{} size {}\n",
                                        start,
                                        index - first,
                                        size
                                    ),
                                ));
                            }
                        }
                        let slots = first / 8..=(last - 1) / 8;
                        let spilled: Vec<Option<Reg>> =
                            slots.clone().map(|slot| state.spill[slot]).collect();
                        if lo == hi && size == 8 && first % 8 == 0 {
                            return Ok(spilled[0].unwrap_or(UNKNOWN));
                        }
                        if spilled.iter().flatten().any(|reg| reg.is_pointer()) {
                            return Err(self.reject(
                                abi::EACCES,
                                format_args!("invalid size of register fill\n"),
                            ));
                        }
                        Ok(width_unknown(size))
                    }
                }
            }
            Reg::Ctx { lo, hi } => {
                if lo != hi || lo != 0 {
                    return Err(self.reject(
                        abi::EACCES,
                        format_args!(
                            "dereference of modified ctx ptr R{} off={} disallowed\n",
                            base_reg, lo
                        ),
                    ));
                }
                if write.is_some() || atomic {
                    if let Some(value) = write
                        && value.is_pointer()
                    {
                        return Err(
                            self.reject(abi::EACCES, format_args!("R? leaks addr into ctx\n"))
                        );
                    }
                    return Err(self.reject(
                        abi::EACCES,
                        format_args!("invalid bpf_context access off={} size={}\n", off, size),
                    ));
                }
                if !ctx::ctx_read_ok(self.prog_type, off, size) {
                    return Err(self.reject(
                        abi::EACCES,
                        format_args!("invalid bpf_context access off={} size={}\n", off, size),
                    ));
                }
                if self.prog_type == BPF_PROG_TYPE_LSM && off == 0 && size == 8 {
                    return Ok(Reg::BtfPtr {
                        kind: BPF_OBJ_FILE,
                        off: 0,
                    });
                }
                Ok(width_unknown(size))
            }
            Reg::BtfPtr {
                kind,
                off: base_off,
            } => {
                if write.is_some() || atomic {
                    return Err(self.reject(
                        abi::EACCES,
                        format_args!("cannot write into kernel BTF object\n"),
                    ));
                }
                let at = base_off + off;
                match (kind, at, size) {
                    (BPF_OBJ_FILE, 0, 8) => Ok(Reg::BtfPtr {
                        kind: BPF_OBJ_INODE,
                        off: 0,
                    }),
                    (BPF_OBJ_INODE, 0, 8) => Ok(Reg::BtfPtr {
                        kind: BPF_OBJ_SUPER_BLOCK,
                        off: 0,
                    }),
                    (BPF_OBJ_SUPER_BLOCK, 0..=7, sz) if at + sz as i64 <= 8 => {
                        Ok(width_unknown(sz))
                    }
                    _ => Err(self.reject(
                        abi::EACCES,
                        format_args!("invalid bpf_btf_ptr access off={} size={}\n", at, size),
                    )),
                }
            }
            Reg::MapValue { map, inner, lo, hi } => {
                let (value_size, can_read, can_write) = self.map_value_info(map, inner);
                let (start, end) = (lo + off, hi + off + size as i64);
                if start < 0 || end > value_size {
                    return Err(self.reject(
                        abi::EACCES,
                        format_args!(
                            "invalid access to map value, value_size={} off={} size={}\n",
                            value_size, start, size
                        ),
                    ));
                }
                if (atomic || self.strict_alignment) && (lo != hi || start % size as i64 != 0) {
                    return Err(self.reject(
                        abi::EACCES,
                        format_args!("misaligned value access off {}+{} size {}\n", lo, off, size),
                    ));
                }
                if write.is_some() && !can_write {
                    return Err(self.reject(
                        abi::EACCES,
                        format_args!(
                            "write into map forbidden, value_size={} off={} size={}\n",
                            value_size, start, size
                        ),
                    ));
                }
                if (write.is_none() || atomic) && !can_read {
                    return Err(self.reject(
                        abi::EACCES,
                        format_args!(
                            "read from map forbidden, value_size={} off={} size={}\n",
                            value_size, start, size
                        ),
                    ));
                }
                if let Some(value) = write {
                    if value.is_pointer() {
                        return Err(
                            self.reject(abi::EACCES, format_args!("R? leaks addr into map\n"))
                        );
                    }
                    return Ok(value);
                }
                Ok(width_unknown(size))
            }
            Reg::NotInit => Err(self.reject(abi::EACCES, format_args!("R{} !read_ok\n", base_reg))),
            other => Err(self.reject(
                abi::EACCES,
                format_args!("R{} invalid mem access '{}'\n", base_reg, other.type_str()),
            )),
        }
    }

    fn check_ldx(&mut self, state: &mut State, insn: Insn) -> Result<(), Errno> {
        // Reserved fields were checked by resolve_pseudo_ldimm64.
        let size = size_bytes(insn.code);
        if mode(insn.code) == BPF_MEMSX && size == 8 {
            return Err(self.unknown_opcode(insn));
        }
        self.read_reg(state, insn.src)?;
        self.check_dst(insn.dst)?;
        let mut value = self.check_mem(state, insn.src, insn.off, size, None, false)?;
        if mode(insn.code) == BPF_MEMSX {
            value = match value.const_value() {
                Some(v) => {
                    Reg::constant(alu::alu(true, BPF_MOV, BPF_X, 0, v, (size * 8) as i16, 0))
                }
                None => UNKNOWN,
            };
        }
        state.regs[insn.dst as usize] = value;
        Ok(())
    }

    fn check_store(&mut self, state: &mut State, insn: Insn) -> Result<(), Errno> {
        let is_st = class(insn.code) == BPF_ST;
        if mode(insn.code) != BPF_MEM {
            return Err(self.unknown_opcode(insn));
        }
        if is_st && insn.src != 0 {
            return Err(self.reject(abi::EINVAL, format_args!("BPF_ST uses reserved fields\n")));
        }
        if !is_st && insn.imm != 0 {
            return Err(self.reject(abi::EINVAL, format_args!("BPF_STX uses reserved fields\n")));
        }
        let size = size_bytes(insn.code);
        let value = if is_st {
            let raw = insn.imm as i64 as u64;
            Reg::constant(if size == 8 {
                raw
            } else {
                raw & ((1u64 << (size * 8)) - 1)
            })
        } else {
            let value = self.read_reg(state, insn.src)?;
            if value == Reg::Mixed {
                return Err(self.reject(
                    abi::EACCES,
                    format_args!("R{} invalid mem access 'mixed'\n", insn.src),
                ));
            }
            match value {
                Reg::Scalar { lo, hi } if size < 8 => match lo == hi {
                    true => Reg::constant(lo & ((1u64 << (size * 8)) - 1)),
                    false => width_unknown(size),
                },
                other => other,
            }
        };
        self.read_reg(state, insn.dst)?;
        self.check_mem(state, insn.dst, insn.off, size, Some(value), false)?;
        Ok(())
    }

    fn check_atomic(&mut self, state: &mut State, insn: Insn) -> Result<(), Errno> {
        let size = size_bytes(insn.code);
        let valid_op = matches!(
            insn.imm,
            x if x == BPF_ADD as i32
                || x == (BPF_ADD as i32 | BPF_FETCH)
                || x == BPF_AND as i32
                || x == (BPF_AND as i32 | BPF_FETCH)
                || x == BPF_OR as i32
                || x == (BPF_OR as i32 | BPF_FETCH)
                || x == BPF_XOR as i32
                || x == (BPF_XOR as i32 | BPF_FETCH)
                || x == BPF_XCHG
                || x == BPF_CMPXCHG
        );
        if !valid_op {
            return Err(self.reject(
                abi::EINVAL,
                format_args!("BPF_ATOMIC uses invalid atomic opcode {:02x}\n", insn.imm),
            ));
        }
        if size != 4 && size != 8 {
            return Err(self.reject(abi::EINVAL, format_args!("invalid atomic operand size\n")));
        }
        let value = self.read_reg(state, insn.src)?;
        let base = self.read_reg(state, insn.dst)?;
        if insn.imm == BPF_CMPXCHG {
            let r0 = self.read_reg(state, 0)?;
            if r0.is_pointer() {
                return Err(self.reject(abi::EACCES, format_args!("R0 leaks addr into mem\n")));
            }
        }
        if value.is_pointer() {
            return Err(self.reject(
                abi::EACCES,
                format_args!("R{} leaks addr into mem\n", insn.src),
            ));
        }
        if !matches!(base, Reg::Stack { .. } | Reg::MapValue { .. }) {
            return Err(self.reject(
                abi::EACCES,
                format_args!(
                    "BPF_ATOMIC stores into R{} {} is not allowed\n",
                    insn.dst,
                    base.type_str()
                ),
            ));
        }
        // The read half of the read-modify-write.
        self.check_mem(state, insn.dst, insn.off, size, None, true)?;
        self.check_mem(
            state,
            insn.dst,
            insn.off,
            size,
            Some(width_unknown(size)),
            true,
        )?;
        let fetched = width_unknown(size);
        if insn.imm == BPF_CMPXCHG {
            state.regs[0] = fetched;
        } else if insn.imm & BPF_FETCH != 0 {
            self.check_dst(insn.src)?;
            state.regs[insn.src as usize] = fetched;
        }
        Ok(())
    }

    fn check_ld(&mut self, state: &mut State, insn: Insn, next: Insn) -> Result<(), Errno> {
        if mode(insn.code) == BPF_ABS || mode(insn.code) == BPF_IND {
            return Err(self.reject(
                abi::EINVAL,
                format_args!("BPF_LD_[ABS|IND] instructions not allowed for this program type\n"),
            ));
        }
        if !insn.is_ld_imm64() {
            return Err(self.reject(abi::EINVAL, format_args!("invalid BPF_LD_IMM insn\n")));
        }
        self.check_dst(insn.dst)?;
        state.regs[insn.dst as usize] = match insn.src {
            0 => Reg::constant((insn.imm as u32 as u64) | ((next.imm as u32 as u64) << 32)),
            BPF_PSEUDO_MAP_FD => Reg::MapPtr {
                map: insn.imm as u16,
            },
            _ => {
                let off = next.imm as u32 as i64;
                Reg::MapValue {
                    map: insn.imm as u16,
                    inner: false,
                    lo: off,
                    hi: off,
                }
            }
        };
        Ok(())
    }

    // ---- control flow ---------------------------------------------------

    fn check_ja(&mut self, insn: Insn) -> Result<(), Errno> {
        let bad = if class(insn.code) == BPF_JMP32 {
            insn.off != 0
        } else {
            insn.imm != 0
        };
        if src(insn.code) != BPF_K || insn.src != 0 || insn.dst != 0 || bad {
            return Err(self.reject(abi::EINVAL, format_args!("BPF_JA uses reserved fields\n")));
        }
        Ok(())
    }

    fn check_exit(&mut self, state: &State, insn: Insn) -> Result<(), Errno> {
        if class(insn.code) == BPF_JMP32
            || src(insn.code) != BPF_K
            || insn.imm != 0
            || insn.src != 0
            || insn.dst != 0
            || insn.off != 0
        {
            return Err(self.reject(abi::EINVAL, format_args!("BPF_EXIT uses reserved fields\n")));
        }
        let r0 = self.read_reg(state, 0)?;
        let Reg::Scalar { lo, hi } = r0 else {
            return Err(self.reject(
                abi::EACCES,
                format_args!(
                    "At program exit the register R0 is not a known value ({})\n",
                    r0.type_str()
                ),
            ));
        };
        if self.prog_type == BPF_PROG_TYPE_LSM && lo == hi && !(-4095..=0).contains(&(lo as i32)) {
            return Err(self.reject(abi::EINVAL, format_args!("LSM return outside [-4095, 0]\n")));
        }
        if matches!(
            self.prog_type,
            BPF_PROG_TYPE_LSM | BPF_PROG_TYPE_SOCKET_FILTER
        ) {
            return Ok(());
        }
        let (min, max) = retval_range(self.prog_type, self.expected_attach_type);
        if lo < min || hi > max {
            vlog!(self.log, "At program exit the register R0 has");
            if hi <= i64::MAX as u64 {
                vlog!(self.log, " smin={} smax={}", lo, hi);
            } else {
                vlog!(self.log, " unknown scalar value");
            }
            vlog!(self.log, " should have been in [{}, {}]\n", min, max);
            return Err(abi::EINVAL);
        }
        if self.prog_type == BPF_PROG_TYPE_CGROUP_SKB
            && self.expected_attach_type == BPF_CGROUP_INET_EGRESS
            && lo >= 2
            && hi <= 3
        {
            self.enforce_expected = true;
        }
        Ok(())
    }

    /// Returns the states flowing along the taken and the fall-through
    /// edge; `None` when that edge is impossible.
    fn check_cond_jmp(
        &mut self,
        state: State,
        insn: Insn,
    ) -> Result<(Option<State>, Option<State>), Errno> {
        let opcode = op(insn.code);
        let is32 = class(insn.code) == BPF_JMP32;
        if !matches!(
            opcode,
            BPF_JEQ
                | BPF_JNE
                | BPF_JGT
                | BPF_JGE
                | BPF_JSET
                | BPF_JSGT
                | BPF_JSGE
                | BPF_JLT
                | BPF_JLE
                | BPF_JSLT
                | BPF_JSLE
        ) {
            return Err(self.reject(
                abi::EINVAL,
                format_args!("invalid BPF_JMP/JMP32 opcode {:x}\n", opcode),
            ));
        }
        let src_x = src(insn.code) == BPF_X;
        if (src_x && insn.imm != 0) || (!src_x && insn.src != 0) {
            return Err(self.reject(
                abi::EINVAL,
                format_args!("BPF_JMP/JMP32 uses reserved fields\n"),
            ));
        }
        let dst = self.read_reg(&state, insn.dst)?;
        let src_val = if src_x {
            self.read_reg(&state, insn.src)?
        } else {
            Reg::constant(if is32 {
                insn.imm as u32 as u64
            } else {
                insn.imm as i64 as u64
            })
        };
        if dst == Reg::Mixed || src_val == Reg::Mixed {
            let reg = if dst == Reg::Mixed {
                insn.dst
            } else {
                insn.src
            };
            return Err(self.reject(
                abi::EACCES,
                format_args!("R{} pointer comparison prohibited\n", reg),
            ));
        }

        // Pointer comparisons.
        if dst.is_pointer() || src_val.is_pointer() {
            let null_test = |reg: Reg| reg == Reg::constant(0);
            let (pointer, other) = if dst.is_pointer() {
                (dst, src_val)
            } else {
                (src_val, dst)
            };
            if !is32 && matches!(opcode, BPF_JEQ | BPF_JNE) && null_test(other) {
                let mut taken = state.clone();
                let mut fall = state;
                if let Reg::MapValueOrNull {
                    map,
                    inner,
                    lo,
                    hi,
                    id,
                } = pointer
                {
                    let reg = if dst.is_pointer() { insn.dst } else { insn.src } as usize;
                    // On the "== 0" side the result is NULL, on the other
                    // side it is a valid value pointer.
                    let (null_side, value_side) = if opcode == BPF_JEQ {
                        (&mut taken, &mut fall)
                    } else {
                        (&mut fall, &mut taken)
                    };
                    if id != 0 {
                        null_side.resolve_null(id, true);
                        value_side.resolve_null(id, false);
                    }
                    null_side.regs[reg] = Reg::constant(0);
                    value_side.regs[reg] = Reg::MapValue { map, inner, lo, hi };
                    return Ok((Some(taken), Some(fall)));
                }
                if let Reg::InnerMapPtrOrNull { outer, id } = pointer {
                    let reg = if dst.is_pointer() { insn.dst } else { insn.src } as usize;
                    let (null_side, value_side) = if opcode == BPF_JEQ {
                        (&mut taken, &mut fall)
                    } else {
                        (&mut fall, &mut taken)
                    };
                    if id != 0 {
                        null_side.resolve_null(id, true);
                        value_side.resolve_null(id, false);
                    }
                    null_side.regs[reg] = Reg::constant(0);
                    value_side.regs[reg] = Reg::InnerMapPtr { outer };
                    return Ok((Some(taken), Some(fall)));
                }
                // Any other pointer is never NULL.
                return Ok(if opcode == BPF_JEQ {
                    (None, Some(fall))
                } else {
                    (Some(taken), None)
                });
            }
            let comparable = match (dst, src_val) {
                (Reg::Stack { .. }, Reg::Stack { .. }) | (Reg::Ctx { .. }, Reg::Ctx { .. }) => {
                    !is32
                }
                (Reg::MapPtr { map: a }, Reg::MapPtr { map: b }) => {
                    !is32 && a == b && matches!(opcode, BPF_JEQ | BPF_JNE)
                }
                _ => false,
            };
            if !comparable {
                let reg = if dst.is_pointer() { insn.dst } else { insn.src };
                return Err(self.reject(
                    abi::EACCES,
                    format_args!("R{} pointer comparison prohibited\n", reg),
                ));
            }
            if let (Reg::MapPtr { .. }, Reg::MapPtr { .. }) = (dst, src_val) {
                return Ok(if opcode == BPF_JEQ {
                    (Some(state), None)
                } else {
                    (None, Some(state))
                });
            }
            return Ok((Some(state.clone()), Some(state)));
        }

        // Scalars.
        let (Reg::Scalar { lo: dlo, hi: dhi }, Reg::Scalar { lo: slo, hi: shi }) = (dst, src_val)
        else {
            unreachable!()
        };
        if dlo == dhi && slo == shi {
            let result = alu::cond(opcode, is32, dlo, slo);
            return Ok(if result {
                (Some(state), None)
            } else {
                (None, Some(state))
            });
        }
        // Range refinement against a constant, for unsigned comparisons of
        // values that fit the compared width.
        let mut taken = state.clone();
        let mut fall = state;
        if let Some(k) = (slo == shi).then_some(slo)
            && (!is32 || (dhi <= u32::MAX as u64 && k <= u32::MAX as u64))
        {
            let reg = insn.dst as usize;
            let set = |side: &mut State, lo: u64, hi: u64| -> bool {
                if lo > hi {
                    return false;
                }
                side.regs[reg] = Reg::Scalar { lo, hi };
                true
            };
            let (t_ok, f_ok) = match opcode {
                BPF_JEQ => (k >= dlo && k <= dhi && set(&mut taken, k, k), true),
                BPF_JNE => (true, k >= dlo && k <= dhi && set(&mut fall, k, k)),
                BPF_JGT => (
                    k < u64::MAX && set(&mut taken, dlo.max(k + 1), dhi),
                    set(&mut fall, dlo, dhi.min(k)),
                ),
                BPF_JGE => (
                    set(&mut taken, dlo.max(k), dhi),
                    k > 0 && set(&mut fall, dlo, dhi.min(k - 1)),
                ),
                BPF_JLT => (
                    k > 0 && set(&mut taken, dlo, dhi.min(k - 1)),
                    set(&mut fall, dlo.max(k), dhi),
                ),
                BPF_JLE => (
                    set(&mut taken, dlo, dhi.min(k)),
                    k < u64::MAX && set(&mut fall, dlo.max(k + 1), dhi),
                ),
                _ => (true, true),
            };
            return Ok((t_ok.then_some(taken), f_ok.then_some(fall)));
        }
        Ok((Some(taken), Some(fall)))
    }

    // ---- helper calls ----------------------------------------------------

    fn check_call(&mut self, state: &mut State, insn: Insn) -> Result<(), Errno> {
        if class(insn.code) == BPF_JMP32
            || src(insn.code) != BPF_K
            || insn.off != 0
            || insn.dst != 0
            || insn.src > BPF_PSEUDO_KFUNC_CALL
        {
            return Err(self.reject(abi::EINVAL, format_args!("BPF_CALL uses reserved fields\n")));
        }
        match insn.src {
            BPF_PSEUDO_CALL => {
                return Err(self.reject(
                    abi::EINVAL,
                    format_args!("calls to bpf subprograms are not supported by this kernel\n"),
                ));
            }
            BPF_PSEUDO_KFUNC_CALL => {
                return Err(self.reject(
                    abi::EINVAL,
                    format_args!(
                        "calling kernel functions are not allowed in non-JITed programs\n"
                    ),
                ));
            }
            _ => {}
        }
        let id = insn.imm;
        let Some(name) = helper_name(id) else {
            return Err(self.reject(abi::EINVAL, format_args!("invalid func unknown#{}\n", id)));
        };
        if !helper_allowed(self.prog_type, id) {
            return Err(self.reject(
                abi::EINVAL,
                format_args!("program of this type cannot use helper {}#{}\n", name, id),
            ));
        }
        let ret = match id {
            FUNC_MAP_LOOKUP_ELEM | FUNC_MAP_UPDATE_ELEM | FUNC_MAP_DELETE_ELEM => {
                match self.read_reg(state, 1)? {
                    Reg::MapPtr { map } => {
                        let map_ref = self.maps[map as usize].clone();
                        if id != FUNC_MAP_LOOKUP_ELEM
                            && (map_ref.is_map_of_maps() || !map_ref.prog_can_write())
                        {
                            return Err(self
                                .reject(abi::EACCES, format_args!("write into map forbidden\n")));
                        }
                        self.arg_mem(state, 2, map_ref.key_size(), false)?;
                        if id == FUNC_MAP_UPDATE_ELEM {
                            self.arg_mem(state, 3, map_ref.value_size(), false)?;
                            self.arg_scalar(state, 4)?;
                        }
                        if id == FUNC_MAP_LOOKUP_ELEM {
                            let uid = self.next_id;
                            self.next_id += 1;
                            if map_ref.is_map_of_maps() {
                                Reg::InnerMapPtrOrNull {
                                    outer: map,
                                    id: uid,
                                }
                            } else {
                                Reg::MapValueOrNull {
                                    map,
                                    inner: false,
                                    lo: 0,
                                    hi: 0,
                                    id: uid,
                                }
                            }
                        } else {
                            UNKNOWN
                        }
                    }
                    Reg::InnerMapPtr { outer } => {
                        let Some(meta) = self.maps[outer as usize].inner_meta.clone() else {
                            return Err(self.reject(
                                abi::EACCES,
                                format_args!("R1 inner map missing metadata\n"),
                            ));
                        };
                        if id != FUNC_MAP_LOOKUP_ELEM && !meta.prog_can_write() {
                            return Err(self
                                .reject(abi::EACCES, format_args!("write into map forbidden\n")));
                        }
                        self.arg_mem(state, 2, meta.key_size as usize, false)?;
                        if id == FUNC_MAP_UPDATE_ELEM {
                            self.arg_mem(state, 3, meta.value_size as usize, false)?;
                            self.arg_scalar(state, 4)?;
                        }
                        if id == FUNC_MAP_LOOKUP_ELEM {
                            let uid = self.next_id;
                            self.next_id += 1;
                            Reg::MapValueOrNull {
                                map: outer,
                                inner: true,
                                lo: 0,
                                hi: 0,
                                id: uid,
                            }
                        } else {
                            UNKNOWN
                        }
                    }
                    other => {
                        return Err(self.reject(
                            abi::EACCES,
                            format_args!("R1 type={} expected=map_ptr\n", other.type_str()),
                        ));
                    }
                }
            }
            FUNC_GET_CURRENT_COMM => {
                let size = self.arg_scalar(state, 2)?;
                let Reg::Scalar { lo, hi } = size else {
                    unreachable!()
                };
                if lo == 0 {
                    return Err(self.reject(
                        abi::EACCES,
                        format_args!("R2 invalid zero-sized comm buffer: u64=[{},{}]\n", lo, hi),
                    ));
                }
                if hi > STACK_SIZE as u64 {
                    return Err(self.reject(
                        abi::EACCES,
                        format_args!("R2 unbounded get_current_comm size\n"),
                    ));
                }
                self.arg_mem(state, 1, hi as usize, true)?;
                if lo == hi {
                    self.mark_written(state, 1, lo as usize);
                }
                UNKNOWN
            }
            FUNC_PROBE_READ_KERNEL_STR => {
                let size = self.arg_scalar(state, 2)?;
                let Reg::Scalar { lo, hi } = size else {
                    unreachable!()
                };
                if hi > STACK_SIZE as u64 {
                    return Err(self.reject(
                        abi::EACCES,
                        format_args!("R2 unbounded probe_read_kernel_str size\n"),
                    ));
                }
                self.arg_mem(state, 1, hi.max(1) as usize, true)?;
                let _ = self.read_reg(state, 3)?;
                if lo == hi && lo > 0 {
                    self.mark_written(state, 1, lo as usize);
                }
                UNKNOWN
            }
            FUNC_PROBE_READ | FUNC_PROBE_READ_KERNEL => {
                let size = self.arg_scalar(state, 2)?;
                let Reg::Scalar { lo, hi } = size else {
                    unreachable!()
                };
                if hi > STACK_SIZE as u64 {
                    return Err(self.reject(
                        abi::EACCES,
                        format_args!("R2 unbounded probe_read_kernel size\n"),
                    ));
                }
                self.arg_mem(state, 1, hi.max(1) as usize, true)?;
                let src_reg = self.read_reg(state, 3)?;
                let spilled_ptr = if lo == 8 && hi == 8 {
                    match src_reg {
                        Reg::BtfPtr {
                            kind: BPF_OBJ_FILE,
                            off: 0,
                        } => Some(Reg::BtfPtr {
                            kind: BPF_OBJ_INODE,
                            off: 0,
                        }),
                        Reg::BtfPtr {
                            kind: BPF_OBJ_INODE,
                            off: 0,
                        } => Some(Reg::BtfPtr {
                            kind: BPF_OBJ_SUPER_BLOCK,
                            off: 0,
                        }),
                        _ => None,
                    }
                } else {
                    None
                };
                if lo == hi && lo > 0 {
                    if let (Some(ptr), Reg::Stack { lo: slo, hi: shi }) =
                        (spilled_ptr, state.regs[1])
                        && slo == shi
                        && (slo + STACK_SIZE as i64) % 8 == 0
                    {
                        state.stack_store((slo + STACK_SIZE as i64) as usize, 8, Some(ptr));
                    } else {
                        self.mark_written(state, 1, lo as usize);
                    }
                }
                UNKNOWN
            }
            FUNC_SKB_LOAD_BYTES => {
                let ctx = self.read_reg(state, 1)?;
                if ctx != (Reg::Ctx { lo: 0, hi: 0 }) {
                    return Err(self.reject(
                        abi::EACCES,
                        format_args!("R1 type={} expected=ctx\n", ctx.type_str()),
                    ));
                }
                self.arg_scalar(state, 2)?;
                let size = self.arg_scalar(state, 4)?;
                let Reg::Scalar { lo, hi } = size else {
                    unreachable!()
                };
                if lo == 0 {
                    return Err(self.reject(
                        abi::EACCES,
                        format_args!("R4 invalid zero-sized read: u64=[{},{}]\n", lo, hi),
                    ));
                }
                if hi > STACK_SIZE as u64 * 16 {
                    return Err(self.reject(
                        abi::EACCES,
                        format_args!(
                            "R4 unbounded memory access, use 'var &= const' or 'if (var < const)'\n"
                        ),
                    ));
                }
                self.arg_mem(state, 3, hi as usize, true)?;
                if lo == hi {
                    self.mark_written(state, 3, lo as usize);
                }
                UNKNOWN
            }
            _ => UNKNOWN,
        };
        for reg in 1..=5 {
            state.regs[reg] = Reg::NotInit;
        }
        state.regs[0] = ret;
        Ok(())
    }

    fn arg_scalar(&mut self, state: &State, regno: u8) -> Result<Reg, Errno> {
        let value = self.read_reg(state, regno)?;
        if value.is_pointer() {
            return Err(self.reject(
                abi::EACCES,
                format_args!("R{} leaks addr into helper function\n", regno),
            ));
        }
        Ok(value)
    }

    fn arg_map(&mut self, state: &State, regno: u8) -> Result<u16, Errno> {
        match self.read_reg(state, regno)? {
            Reg::MapPtr { map } => Ok(map),
            other => Err(self.reject(
                abi::EACCES,
                format_args!("R{} type={} expected=map_ptr\n", regno, other.type_str()),
            )),
        }
    }

    /// A helper argument that points to `size` bytes of stack or map value
    /// memory; `uninit` for buffers the helper fills.
    fn map_value_info(&self, map: u16, inner: bool) -> (i64, bool, bool) {
        let m = &self.maps[map as usize];
        if inner {
            let meta = m.inner_meta.as_ref().unwrap();
            (
                meta.value_size as i64,
                meta.prog_can_read(),
                meta.prog_can_write(),
            )
        } else {
            (
                m.attr.value_size as i64,
                m.prog_can_read(),
                m.prog_can_write(),
            )
        }
    }

    fn arg_mem(
        &mut self,
        state: &State,
        regno: u8,
        size: usize,
        uninit: bool,
    ) -> Result<(), Errno> {
        let value = self.read_reg(state, regno)?;
        match value {
            Reg::Stack { lo, hi } => {
                if lo < -(STACK_SIZE as i64) || hi + size as i64 > 0 {
                    return Err(self.reject(
                        abi::EACCES,
                        format_args!(
                            "invalid indirect access to stack R{} off={} size={}\n",
                            regno, lo, size
                        ),
                    ));
                }
                if uninit {
                    return Ok(());
                }
                if lo != hi {
                    return Err(self.reject(
                        abi::EACCES,
                        format_args!(
                            "R{} variable offset stack access prohibited for !root, var_off=({}; {})\n",
                            regno, lo, hi
                        ),
                    ));
                }
                let first = (lo + STACK_SIZE as i64) as usize;
                for index in first..first + size {
                    let spilled_ptr = state.spill[index / 8].is_some_and(|reg| reg.is_pointer());
                    if !state.byte_init(index) || spilled_ptr {
                        return Err(self.reject(
                            abi::EACCES,
                            format_args!(
                                "invalid indirect read from stack R{} off {}+{} size {}\n",
                                regno,
                                lo,
                                index - first,
                                size
                            ),
                        ));
                    }
                }
                Ok(())
            }
            Reg::MapValue { map, inner, lo, hi } => {
                let (value_size, can_read, can_write) = self.map_value_info(map, inner);
                if lo < 0 || hi + size as i64 > value_size {
                    return Err(self.reject(
                        abi::EACCES,
                        format_args!(
                            "invalid access to map value, value_size={} off={} size={}\n",
                            value_size, lo, size
                        ),
                    ));
                }
                let allowed = if uninit { can_write } else { can_read };
                if !allowed {
                    return Err(self.reject(
                        abi::EACCES,
                        format_args!(
                            "{} map forbidden, value_size={} off={} size={}\n",
                            if uninit { "write into" } else { "read from" },
                            value_size,
                            lo,
                            size
                        ),
                    ));
                }
                Ok(())
            }
            other => Err(self.reject(
                abi::EACCES,
                format_args!(
                    "R{} type={} expected=fp, map_value\n",
                    regno,
                    other.type_str()
                ),
            )),
        }
    }

    fn mark_written(&mut self, state: &mut State, regno: u8, size: usize) {
        if let Reg::Stack { lo, hi } = state.regs[regno as usize]
            && lo == hi
        {
            let first = (lo + STACK_SIZE as i64) as usize;
            state.stack_store(first, size, None);
        }
    }
}

/// An unknown value loaded with `size` bytes.
fn width_unknown(size: usize) -> Reg {
    Reg::Scalar {
        lo: 0,
        hi: if size >= 8 {
            u64::MAX
        } else {
            (1u64 << (size * 8)) - 1
        },
    }
}

/// `bpf_prog_calc_tag`: SHA-256 over the program with map references
/// zeroed; the tag is the first eight bytes.
pub fn prog_digest(insns: &[Insn]) -> [u8; 32] {
    let mut image = Vec::with_capacity(insns.len() * INSN_SIZE);
    let mut was_ld_map = false;
    for insn in insns {
        let mut copy = *insn;
        if !was_ld_map
            && copy.is_ld_imm64()
            && (copy.src == BPF_PSEUDO_MAP_FD || copy.src == BPF_PSEUDO_MAP_VALUE)
        {
            was_ld_map = true;
            copy.imm = 0;
        } else if was_ld_map && copy.code == 0 && copy.dst == 0 && copy.src == 0 && copy.off == 0 {
            was_ld_map = false;
            copy.imm = 0;
        } else {
            was_ld_map = false;
        }
        image.extend_from_slice(&copy.encode());
    }
    super::sha256::digest(&image)
}

/// True for the program types this kernel can load and attach.
pub fn prog_type_supported(prog_type: u32) -> bool {
    matches!(
        prog_type,
        BPF_PROG_TYPE_CGROUP_SKB
            | BPF_PROG_TYPE_CGROUP_DEVICE
            | BPF_PROG_TYPE_LSM
            | BPF_PROG_TYPE_SOCKET_FILTER
    )
}
