/*
 *
 *       src/bpf/btf.rs
 *       BPF Type Format (BTF) validator, registry, and kernel vmlinux BTF
 *       (kernel/bpf/btf.c, include/uapi/linux/btf.h)
 *
 *       2026/12/19 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

use alloc::{
    collections::BTreeMap,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{AtomicU32, Ordering};

use super::{map::Errno, verifier::Log};
use crate::{sync::SpinLock, vfs::abi};

const BTF_MAGIC: u16 = 0xeB9F;
const BTF_VERSION: u8 = 1;
const BTF_HDR_MIN_LEN: usize = 24;
const BTF_HDR_LAYOUT_LEN: usize = 32;

const BTF_KIND_UNKN: u32 = 0;
const BTF_KIND_INT: u32 = 1;
const BTF_KIND_PTR: u32 = 2;
const BTF_KIND_ARRAY: u32 = 3;
const BTF_KIND_STRUCT: u32 = 4;
const BTF_KIND_UNION: u32 = 5;
const BTF_KIND_ENUM: u32 = 6;
const BTF_KIND_FWD: u32 = 7;
const BTF_KIND_TYPEDEF: u32 = 8;
const BTF_KIND_VOLATILE: u32 = 9;
const BTF_KIND_CONST: u32 = 10;
const BTF_KIND_RESTRICT: u32 = 11;
const BTF_KIND_FUNC: u32 = 12;
const BTF_KIND_FUNC_PROTO: u32 = 13;
const BTF_KIND_VAR: u32 = 14;
const BTF_KIND_DATASEC: u32 = 15;
const BTF_KIND_FLOAT: u32 = 16;
const BTF_KIND_DECL_TAG: u32 = 17;
const BTF_KIND_TYPE_TAG: u32 = 18;
const BTF_KIND_ENUM64: u32 = 19;

const BTF_INT_SIGNED: u32 = 1 << 0;
const BTF_FUNC_GLOBAL: u32 = 1;

/// Fixed BTF object ID for `/sys/kernel/btf/vmlinux` (matches Linux).
pub const VMLINUX_BTF_ID: u32 = 1;

/// Type IDs in the kernel `/sys/kernel/btf/vmlinux` blob.
pub const BTF_ID_SUPER_BLOCK: u32 = 3;
pub const BTF_ID_INODE: u32 = 5;
pub const BTF_ID_FILE: u32 = 7;
pub const BTF_ID_LSM_FILE_OPEN: u32 = 10;

pub const MAX_BTF_SIZE: usize = 16 * 1024 * 1024;
const BTF_MAX_TYPE: usize = 0x000f_ffff;

static NEXT_BTF_ID: AtomicU32 = AtomicU32::new(2);
static BTFS: SpinLock<BTreeMap<u32, Weak<BpfBtf>>> = SpinLock::new(BTreeMap::new());
static VMLINUX_BTF: SpinLock<Option<Arc<BpfBtf>>> = SpinLock::new(None);

pub struct BpfBtf {
    pub id: u32,
    pub raw: Vec<u8>,
    pub type_count: u32,
    types: Vec<TypeMeta>,
    pub name: [u8; 64],
}

impl BpfBtf {
    pub(super) fn register(raw: Vec<u8>, types: Vec<TypeMeta>) -> Arc<Self> {
        let obj = Arc::new(Self {
            id: NEXT_BTF_ID.fetch_add(1, Ordering::Relaxed),
            raw,
            type_count: types.len() as u32,
            types,
            name: [0; 64],
        });
        let mut table = BTFS.lock();
        table.retain(|_, w| w.strong_count() != 0);
        table.insert(obj.id, Arc::downgrade(&obj));
        obj
    }

    pub fn is_func(&self, id: u32) -> bool {
        self.types
            .get(id.wrapping_sub(1) as usize)
            .is_some_and(|t| t.kind == BTF_KIND_FUNC)
    }

    pub fn type_size(&self, id: u32) -> Option<u32> {
        self.types.get(id.wrapping_sub(1) as usize)?.size
    }

    pub fn string_offset_valid(&self, off: u32) -> bool {
        off < r32(&self.raw, 20)
    }
}

pub fn btf_by_id(id: u32) -> Option<Arc<BpfBtf>> {
    if id == VMLINUX_BTF_ID {
        return Some(vmlinux_btf_obj());
    }
    BTFS.lock().get(&id).and_then(Weak::upgrade)
}

pub fn next_btf_id(start: u32) -> Option<u32> {
    if start < VMLINUX_BTF_ID {
        let _ = vmlinux_btf_obj();
        return Some(VMLINUX_BTF_ID);
    }
    BTFS.lock()
        .range(start.saturating_add(1)..)
        .find(|(_, w)| w.strong_count() != 0)
        .map(|(id, _)| *id)
}

fn r16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes(b[o..o + 2].try_into().unwrap())
}

fn r32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}

#[derive(Clone, Copy)]
pub(super) struct TypeMeta {
    kind: u32,
    size_or_type: u32,
    extra_off: usize,
    vlen: usize,
    kflag: bool,
    size: Option<u32>,
}

fn btf_str_valid(strings: &[u8], off: usize) -> bool {
    // The final byte of the string section has already been checked.
    off < strings.len()
}

pub fn validate_btf_with_log(raw: &[u8], log: &mut Log) -> Result<u32, Errno> {
    parse_types(raw, log).map(|types| types.len() as u32)
}

fn identifier(strings: &[u8], offset: usize) -> bool {
    let Some(name) = strings.get(offset..) else {
        return false;
    };
    let Some(end) = name.iter().take(128).position(|&b| b == 0) else {
        return false;
    };
    end != 0
        && !name[0].is_ascii_digit()
        && name[..end]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

fn base_type(metas: &[TypeMeta], mut id: u32) -> Option<TypeMeta> {
    for _ in 0..32 {
        let m = *metas.get(id.checked_sub(1)? as usize)?;
        if !matches!(
            m.kind,
            BTF_KIND_CONST
                | BTF_KIND_RESTRICT
                | BTF_KIND_VOLATILE
                | BTF_KIND_TYPEDEF
                | BTF_KIND_TYPE_TAG
        ) {
            return Some(m);
        }
        id = m.size_or_type;
    }
    None
}

/// Resolve by-value dependencies without recursing on the kernel stack. A
/// pointer breaks a struct cycle; an array element or a typedef does not.
fn resolve_sizes(metas: &mut [TypeMeta], types: &[u8]) -> bool {
    let mut visited = alloc::vec![false;metas.len()];
    let mut pending = Vec::new();
    for root in 0..metas.len() {
        pending.push((root, 0usize));
        while let Some((idx, member)) = pending.pop() {
            if visited[idx] {
                continue;
            }
            if pending.len() >= 32 {
                return false;
            }
            let m = metas[idx];
            let mut dep = |id: u32| -> Option<Option<u32>> {
                let i = id.checked_sub(1)? as usize;
                let t = metas.get(i)?;
                if !visited[i] {
                    pending.push((idx, member));
                    pending.push((i, 0));
                    return Some(None);
                }
                Some(t.size)
            };
            let size = match m.kind {
                BTF_KIND_PTR => Some(8),
                BTF_KIND_ARRAY => {
                    let id = r32(types, m.extra_off);
                    let Some(size) = dep(id) else {
                        return false;
                    };
                    if !visited[(id - 1) as usize] {
                        continue;
                    }
                    let Some(n) = size.and_then(|s| s.checked_mul(r32(types, m.extra_off + 8)))
                    else {
                        return false;
                    };
                    Some(n)
                }
                BTF_KIND_STRUCT | BTF_KIND_UNION if member < m.vlen => {
                    let id = r32(types, m.extra_off + 12 * member + 4);
                    let Some(size) = dep(id) else {
                        return false;
                    };
                    if size.is_none() {
                        if visited[(id - 1) as usize] {
                            return false;
                        }
                        continue;
                    }
                    pending.push((idx, member + 1));
                    continue;
                }
                BTF_KIND_CONST | BTF_KIND_RESTRICT | BTF_KIND_VOLATILE | BTF_KIND_TYPEDEF
                | BTF_KIND_TYPE_TAG | BTF_KIND_VAR
                    if m.size_or_type != 0 =>
                {
                    let Some(size) = dep(m.size_or_type) else {
                        return false;
                    };
                    if !visited[(m.size_or_type - 1) as usize] {
                        continue;
                    }
                    size
                }
                BTF_KIND_INT | BTF_KIND_FLOAT | BTF_KIND_ENUM | BTF_KIND_ENUM64
                | BTF_KIND_STRUCT | BTF_KIND_UNION | BTF_KIND_DATASEC => Some(m.size_or_type),
                _ => None,
            };
            metas[idx].size = size;
            visited[idx] = true;
        }
    }
    true
}

/// Validate the header, kind-specific records and their type graph.
pub(super) fn parse_types(raw: &[u8], log: &mut Log) -> Result<Vec<TypeMeta>, Errno> {
    use core::fmt::Write;
    macro_rules! err {
        ($msg:expr $(, $arg:expr)*) => {{
            if log.level != 0 {
                let _ = writeln!(log.text, $msg $(, $arg)*);
            }
            return Err(abi::EINVAL);
        }};
    }
    if raw.len() < BTF_HDR_MIN_LEN || raw.len() > MAX_BTF_SIZE {
        err!("Invalid BTF size {}", raw.len());
    }
    if r16(raw, 0) != BTF_MAGIC {
        err!("Invalid magic {:#x}", r16(raw, 0));
    }
    if raw[2] != BTF_VERSION || raw[3] != 0 {
        err!("Unsupported BTF version {} flags {:#x}", raw[2], raw[3]);
    }
    let hdr_len = r32(raw, 4) as usize;
    if hdr_len < BTF_HDR_MIN_LEN || hdr_len > raw.len() {
        err!("Invalid hdr_len {}", hdr_len);
    }
    if hdr_len > BTF_HDR_LAYOUT_LEN && raw[BTF_HDR_LAYOUT_LEN..hdr_len].iter().any(|&b| b != 0) {
        return Err(abi::E2BIG);
    }
    let type_off = r32(raw, 8) as usize;
    let type_len = r32(raw, 12) as usize;
    let str_off = r32(raw, 16) as usize;
    let str_len = r32(raw, 20) as usize;
    let body = &raw[hdr_len..];
    let type_end = type_off.checked_add(type_len).ok_or(abi::EINVAL)?;
    let str_end = str_off.checked_add(str_len).ok_or(abi::EINVAL)?;
    if type_end > body.len() || str_end > body.len() || type_off % 4 != 0 || type_len % 4 != 0 {
        err!("Invalid type/string section bounds");
    }
    let mut sections = [(type_off, type_len), (str_off, str_len), (0, 0)];
    if hdr_len >= BTF_HDR_LAYOUT_LEN {
        let layout_off = r32(raw, 24) as usize;
        let layout_len = r32(raw, 28) as usize;
        let layout_end = layout_off.checked_add(layout_len).ok_or(abi::EINVAL)?;
        sections[2] = (layout_off, layout_len);
        if layout_end > body.len()
            || (layout_len != 0 && layout_off % 4 != 0)
            || layout_len % 4 != 0
        {
            err!("Invalid BTF layout section bounds");
        }
    } else if str_end != body.len() {
        err!("String section must end legacy BTF");
    }
    sections.sort_unstable();
    let mut end = 0;
    for (start, len) in sections {
        if start != end {
            err!("Gap or overlap in BTF sections");
        }
        end = start + len;
    }
    if end != body.len() || type_len == 0 {
        err!("Invalid BTF sections");
    }
    if str_len == 0 || body[str_off] != 0 || body[str_end - 1] != 0 {
        err!("Invalid string section");
    }
    let strings = &body[str_off..str_end];
    let types = &body[type_off..type_end];
    let mut metas: Vec<TypeMeta> = Vec::new();
    let mut off = 0usize;
    while off < types.len() {
        if off + 12 > types.len() {
            err!("Truncated btf_type at offset {}", off);
        }
        let name_off = r32(types, off) as usize;
        let info = r32(types, off + 4);
        let size_or_type = r32(types, off + 8);
        if !btf_str_valid(strings, name_off) {
            err!("Invalid name_off {} at offset {}", name_off, off);
        }
        let kind = (info >> 24) & 0x7f;
        let vlen = (info & 0x00ff_ffff) as usize;
        let kflag = (info >> 31) != 0;
        if kind == BTF_KIND_UNKN
            || (kflag
                && !matches!(
                    kind,
                    BTF_KIND_STRUCT
                        | BTF_KIND_UNION
                        | BTF_KIND_ENUM
                        | BTF_KIND_ENUM64
                        | BTF_KIND_FWD
                        | BTF_KIND_DECL_TAG
                        | BTF_KIND_TYPE_TAG
                ))
            || (vlen != 0
                && !matches!(
                    kind,
                    BTF_KIND_STRUCT
                        | BTF_KIND_UNION
                        | BTF_KIND_ENUM
                        | BTF_KIND_ENUM64
                        | BTF_KIND_FUNC
                        | BTF_KIND_FUNC_PROTO
                        | BTF_KIND_DATASEC
                ))
        {
            err!("Invalid kind, kflag or vlen at {}", off);
        }
        let valid_name = match kind {
            BTF_KIND_PTR | BTF_KIND_VOLATILE | BTF_KIND_CONST | BTF_KIND_RESTRICT
            | BTF_KIND_ARRAY | BTF_KIND_FUNC_PROTO => name_off == 0,
            BTF_KIND_STRUCT | BTF_KIND_UNION | BTF_KIND_ENUM | BTF_KIND_ENUM64 => {
                name_off == 0 || identifier(strings, name_off)
            }
            BTF_KIND_FUNC | BTF_KIND_VAR | BTF_KIND_TYPEDEF | BTF_KIND_FWD => {
                identifier(strings, name_off)
            }
            BTF_KIND_TYPE_TAG | BTF_KIND_DECL_TAG | BTF_KIND_DATASEC => strings[name_off] != 0,
            _ => true,
        };
        if !valid_name || (matches!(kind, BTF_KIND_FWD | BTF_KIND_ARRAY) && size_or_type != 0) {
            err!("Invalid name or type at {}", off);
        }
        let extra_off = off + 12;
        let extra = match kind {
            BTF_KIND_UNKN | BTF_KIND_PTR | BTF_KIND_FWD | BTF_KIND_TYPEDEF | BTF_KIND_VOLATILE
            | BTF_KIND_CONST | BTF_KIND_RESTRICT | BTF_KIND_FUNC | BTF_KIND_FLOAT
            | BTF_KIND_TYPE_TAG => 0,
            BTF_KIND_INT | BTF_KIND_VAR | BTF_KIND_DECL_TAG => 4,
            BTF_KIND_ARRAY => 12,
            BTF_KIND_STRUCT | BTF_KIND_UNION | BTF_KIND_DATASEC => {
                vlen.checked_mul(12).ok_or(abi::EINVAL)?
            }
            BTF_KIND_ENUM | BTF_KIND_FUNC_PROTO => vlen.checked_mul(8).ok_or(abi::EINVAL)?,
            BTF_KIND_ENUM64 => vlen.checked_mul(12).ok_or(abi::EINVAL)?,
            _ => err!("Unsupported BTF kind {}", kind),
        };
        let next = extra_off.checked_add(extra).ok_or(abi::EINVAL)?;
        if next > types.len() {
            err!("Truncated extra data for kind {}", kind);
        }
        if metas.len() >= BTF_MAX_TYPE {
            err!("Too many BTF types");
        }
        metas.push(TypeMeta {
            size: None,
            kind,
            size_or_type,
            extra_off,
            vlen,
            kflag,
        });
        off = next;
    }

    if !resolve_sizes(&mut metas, types) {
        err!("Invalid recursive or oversized BTF type");
    }
    let nr_types = metas.len() as u32;
    let check_tid = |tid: u32| tid <= nr_types;
    let ref_ok = |id: u32| {
        id == 0
            || (check_tid(id)
                && !matches!(
                    metas[(id - 1) as usize].kind,
                    BTF_KIND_VAR | BTF_KIND_DECL_TAG | BTF_KIND_DATASEC
                ))
    };
    for (idx, meta) in metas.iter().enumerate() {
        let tid = idx as u32 + 1;
        match meta.kind {
            BTF_KIND_INT => {
                let data = r32(types, meta.extra_off);
                let encoding = (data >> 24) & 0x0f;
                let bit_off = (data >> 16) & 0xff;
                let bits = data & 0xff;
                if meta.size_or_type == 0
                    || meta.size_or_type > 16
                    || bits == 0
                    || bits > 128
                    || bit_off + bits > meta.size_or_type * 8
                    || data >> 28 != 0
                    || bit_off + bits > 128
                    || !matches!(encoding, 0 | 1 | 2 | 4)
                {
                    err!("Invalid INT type [{}]", tid);
                }
            }
            BTF_KIND_FLOAT => {
                if !matches!(meta.size_or_type, 2 | 4 | 8 | 12 | 16) {
                    err!("Invalid FLOAT size {} in [{}]", meta.size_or_type, tid);
                }
            }
            BTF_KIND_PTR | BTF_KIND_TYPEDEF | BTF_KIND_VOLATILE | BTF_KIND_CONST
            | BTF_KIND_RESTRICT | BTF_KIND_TYPE_TAG => {
                if !ref_ok(meta.size_or_type) {
                    err!("Invalid target type {} in [{}]", meta.size_or_type, tid);
                }
            }
            BTF_KIND_ARRAY => {
                let elem = r32(types, meta.extra_off);
                let index = r32(types, meta.extra_off + 4);
                if !ref_ok(elem)
                    || !base_type(&metas, index).is_some_and(|m| {
                        m.kind == BTF_KIND_INT
                            && m.size_or_type <= 16
                            && r32(types, m.extra_off) & 0x00ff_00ff == m.size_or_type * 8
                    })
                {
                    err!("Invalid ARRAY type refs in [{}]", tid);
                }
            }
            BTF_KIND_STRUCT | BTF_KIND_UNION => {
                let mut previous = 0;
                for m in 0..meta.vlen {
                    let mo = meta.extra_off + m * 12;
                    let mname = r32(types, mo) as usize;
                    let mtype = r32(types, mo + 4);
                    let moff = r32(types, mo + 8);
                    if (mname != 0 && !identifier(strings, mname)) || mtype == 0 || !ref_ok(mtype) {
                        err!("Invalid member {} in struct/union [{}]", m, tid);
                    }
                    let (bit, width) = if meta.kflag {
                        (moff & 0x00ff_ffff, moff >> 24)
                    } else {
                        (moff, 0)
                    };
                    let Some(base) = base_type(&metas, mtype) else {
                        err!("Invalid member type");
                    };
                    let bits = u64::from(base.size.ok_or(abi::EINVAL)?) * 8;
                    let int = matches!(base.kind, BTF_KIND_INT | BTF_KIND_ENUM | BTF_KIND_ENUM64);
                    let mut span = bits;
                    if base.kind == BTF_KIND_INT {
                        let data = r32(types, base.extra_off);
                        span = u64::from((data & 255) + ((data >> 16) & 255));
                        if meta.kflag && (span != bits || data & 0xff0000 != 0) {
                            err!("Invalid bitfield base");
                        }
                    }
                    if bit < previous
                        || (meta.kind == BTF_KIND_UNION && bit != 0)
                        || (width != 0
                            && (!int || u64::from(width) > bits || width + bit % 8 > 128))
                        || (width == 0 && bit % 8 != 0 && (meta.kflag || base.kind != BTF_KIND_INT))
                        || u64::from(bit) + if width == 0 { span } else { u64::from(width) }
                            > u64::from(meta.size_or_type) * 8
                    {
                        err!("Invalid member layout {} in [{}]", m, tid);
                    }
                    previous = bit;
                }
            }
            BTF_KIND_FUNC_PROTO => {
                if !ref_ok(meta.size_or_type)
                    || (meta.size_or_type != 0
                        && metas[(meta.size_or_type - 1) as usize].size.is_none())
                {
                    err!("Invalid FUNC_PROTO return type in [{}]", tid);
                }
                for p in 0..meta.vlen {
                    let po = meta.extra_off + p * 8;
                    let pname = r32(types, po) as usize;
                    let ptype = r32(types, po + 4);
                    if (pname != 0 && !identifier(strings, pname))
                        || !ref_ok(ptype)
                        || (ptype == 0 && (p + 1 != meta.vlen || pname != 0))
                        || (ptype != 0 && metas[(ptype - 1) as usize].size.is_none())
                    {
                        err!("Invalid FUNC_PROTO param {} in [{}]", p, tid);
                    }
                }
            }
            BTF_KIND_FUNC => {
                if meta.vlen > 1 || meta.size_or_type == 0 || !check_tid(meta.size_or_type) {
                    err!("Invalid FUNC [{}]", tid);
                }
                if metas[meta.size_or_type as usize - 1].kind != BTF_KIND_FUNC_PROTO {
                    err!("FUNC [{}] does not point to FUNC_PROTO", tid);
                }
            }
            BTF_KIND_VAR => {
                let linkage = r32(types, meta.extra_off);
                if linkage > 1
                    || meta.size_or_type == 0
                    || !ref_ok(meta.size_or_type)
                    || meta.size.is_none()
                {
                    err!("Invalid VAR [{}]", tid);
                }
            }
            BTF_KIND_DATASEC => {
                if meta.size_or_type == 0 {
                    err!("Empty DATASEC");
                }
                let mut previous_end = 0;
                for v in 0..meta.vlen {
                    let vo = meta.extra_off + v * 12;
                    let vtype = r32(types, vo);
                    let voff = r32(types, vo + 4);
                    let vsize = r32(types, vo + 8);
                    if vtype == 0
                        || !check_tid(vtype)
                        || metas[(vtype - 1) as usize].kind != BTF_KIND_VAR
                        || voff < previous_end
                        || vsize == 0
                        || metas[(vtype - 1) as usize].size.is_none_or(|s| s > vsize)
                    {
                        err!("Invalid DATASEC entry {} in [{}]", v, tid);
                    }
                    if meta.size_or_type != 0 {
                        let Some(end) = voff.checked_add(vsize) else {
                            err!("DATASEC entry overflow in [{}]", tid);
                        };
                        if end > meta.size_or_type {
                            err!("DATASEC entry out of bounds in [{}]", tid);
                        }
                        previous_end = end;
                    }
                }
            }
            BTF_KIND_DECL_TAG => {
                let component_idx = r32(types, meta.extra_off) as i32;
                if meta.size_or_type == 0 || !check_tid(meta.size_or_type) || component_idx < -1 {
                    err!("Invalid DECL_TAG [{}]", tid);
                }
                let target = metas[(meta.size_or_type - 1) as usize];
                let count = match target.kind {
                    BTF_KIND_STRUCT | BTF_KIND_UNION => target.vlen,
                    BTF_KIND_FUNC => {
                        metas
                            .get(target.size_or_type.wrapping_sub(1) as usize)
                            .ok_or(abi::EINVAL)?
                            .vlen
                    }
                    BTF_KIND_VAR | BTF_KIND_TYPEDEF => 0,
                    _ => err!("Invalid DECL_TAG target"),
                };
                if component_idx >= 0 && component_idx as usize >= count {
                    err!("Invalid DECL_TAG component");
                }
            }
            BTF_KIND_ENUM | BTF_KIND_ENUM64 => {
                if !matches!(meta.size_or_type, 1 | 2 | 4 | 8) {
                    err!("Invalid enum size");
                }
                for e in 0..meta.vlen {
                    let eo = meta.extra_off + e * if meta.kind == BTF_KIND_ENUM { 8 } else { 12 };
                    if !identifier(strings, r32(types, eo) as usize) {
                        err!("Invalid ENUM name in [{}]", tid);
                    }
                }
            }
            _ => {}
        }
    }
    Ok(metas)
}

pub fn validate_btf(raw: &[u8]) -> Result<u32, Errno> {
    let mut log = Log::new(0);
    validate_btf_with_log(raw, &mut log)
}

struct Builder {
    types: Vec<u8>,
    strings: Vec<u8>,
}

impl Builder {
    fn new() -> Self {
        Self {
            types: Vec::new(),
            strings: alloc::vec![0],
        }
    }

    fn add_str(&mut self, s: &str) -> u32 {
        if s.is_empty() {
            return 0;
        }
        let off = self.strings.len() as u32;
        self.strings.extend_from_slice(s.as_bytes());
        self.strings.push(0);
        off
    }

    fn push_u32(&mut self, v: u32) {
        self.types.extend_from_slice(&v.to_le_bytes());
    }

    fn add_int(&mut self, name: &str, size: u32, encoding: u32) {
        let noff = self.add_str(name);
        self.push_u32(noff);
        self.push_u32(BTF_KIND_INT << 24);
        self.push_u32(size);
        self.push_u32((encoding << 24) | (size * 8));
    }

    fn add_ptr(&mut self, target: u32) {
        self.push_u32(0);
        self.push_u32(BTF_KIND_PTR << 24);
        self.push_u32(target);
    }

    fn add_struct(&mut self, name: &str, size: u32, members: &[(&str, u32, u32)]) {
        let noff = self.add_str(name);
        self.push_u32(noff);
        self.push_u32((BTF_KIND_STRUCT << 24) | members.len() as u32);
        self.push_u32(size);
        for &(mname, mtype, bit_off) in members {
            let moff = self.add_str(mname);
            self.push_u32(moff);
            self.push_u32(mtype);
            self.push_u32(bit_off);
        }
    }

    fn add_func_proto(&mut self, ret: u32, params: &[(&str, u32)]) {
        self.push_u32(0);
        self.push_u32((BTF_KIND_FUNC_PROTO << 24) | params.len() as u32);
        self.push_u32(ret);
        for &(pname, ptype) in params {
            let poff = self.add_str(pname);
            self.push_u32(poff);
            self.push_u32(ptype);
        }
    }

    fn add_func(&mut self, name: &str, proto: u32, linkage: u32) {
        let noff = self.add_str(name);
        self.push_u32(noff);
        self.push_u32((BTF_KIND_FUNC << 24) | linkage);
        self.push_u32(proto);
    }

    fn finish(self) -> Vec<u8> {
        let type_len = self.types.len() as u32;
        let str_len = self.strings.len() as u32;
        let mut out = Vec::with_capacity(BTF_HDR_MIN_LEN + self.types.len() + self.strings.len());
        out.extend_from_slice(&BTF_MAGIC.to_le_bytes());
        out.push(BTF_VERSION);
        out.push(0); // flags
        out.extend_from_slice(&(BTF_HDR_MIN_LEN as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // type_off
        out.extend_from_slice(&type_len.to_le_bytes());
        out.extend_from_slice(&type_len.to_le_bytes()); // str_off
        out.extend_from_slice(&str_len.to_le_bytes());
        out.extend_from_slice(&self.types);
        out.extend_from_slice(&self.strings);
        out
    }
}

/// Build (once) the kernel `/sys/kernel/btf/vmlinux` object (ID 1).
pub fn vmlinux_btf_obj() -> Arc<BpfBtf> {
    let mut guard = VMLINUX_BTF.lock();
    if let Some(obj) = guard.as_ref() {
        return obj.clone();
    }
    let mut b = Builder::new();
    // 1: int
    b.add_int("int", 4, BTF_INT_SIGNED);
    // 2: unsigned long
    b.add_int("unsigned long", 8, 0);
    // 3: struct super_block { unsigned long s_magic; }
    b.add_struct("super_block", 8, &[("s_magic", 2, 0)]);
    // 4: struct super_block *
    b.add_ptr(BTF_ID_SUPER_BLOCK);
    // 5: struct inode { struct super_block *i_sb; }
    b.add_struct("inode", 8, &[("i_sb", 4, 0)]);
    // 6: struct inode *
    b.add_ptr(BTF_ID_INODE);
    // 7: struct file { struct inode *f_inode; }
    b.add_struct("file", 8, &[("f_inode", 6, 0)]);
    // 8: struct file *
    b.add_ptr(BTF_ID_FILE);
    // 9: int (struct file *file, int ret)
    b.add_func_proto(1, &[("file", 8), ("ret", 1)]);
    // 10: bpf_lsm_file_open
    b.add_func("bpf_lsm_file_open", 9, BTF_FUNC_GLOBAL);
    // 11: unsigned int
    b.add_int("unsigned int", 4, 0);
    // 12: struct cred { unsigned int uid; unsigned int gid; }
    b.add_struct("cred", 8, &[("uid", 11, 0), ("gid", 11, 32)]);
    // 13: struct task_struct { unsigned int pid; unsigned int tgid; }
    b.add_struct("task_struct", 8, &[("pid", 11, 0), ("tgid", 11, 32)]);
    let blob = b.finish();
    let types = parse_types(&blob, &mut Log::new(0)).expect("kernel vmlinux BTF valid");
    let mut name = [0u8; 64];
    name[..7].copy_from_slice(b"vmlinux");
    let obj = Arc::new(BpfBtf {
        id: VMLINUX_BTF_ID,
        raw: blob,
        type_count: types.len() as u32,
        types,
        name,
    });
    *guard = Some(obj.clone());
    obj
}

pub fn vmlinux_btf() -> Vec<u8> {
    vmlinux_btf_obj().raw.clone()
}
