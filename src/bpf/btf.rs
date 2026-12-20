/*
 *
 *       src/bpf/btf.rs
 *       Minimal BPF Type Format (BTF) validator, registry, and kernel vmlinux BTF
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

use super::map::Errno;
use crate::{sync::SpinLock, vfs::abi};

const BTF_MAGIC: u16 = 0xeB9F;
const BTF_VERSION: u8 = 1;
const BTF_HDR_MIN_LEN: usize = 24;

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

/// Type IDs in the synthesized `/sys/kernel/btf/vmlinux` blob.
pub const BTF_ID_SUPER_BLOCK: u32 = 3;
pub const BTF_ID_INODE: u32 = 5;
pub const BTF_ID_FILE: u32 = 7;
pub const BTF_ID_LSM_FILE_OPEN: u32 = 10;

pub const MAX_BTF_SIZE: usize = 16 * 1024 * 1024;

static NEXT_BTF_ID: AtomicU32 = AtomicU32::new(2);
static BTFS: SpinLock<BTreeMap<u32, Weak<BpfBtf>>> = SpinLock::new(BTreeMap::new());
static VMLINUX_BTF: SpinLock<Option<Vec<u8>>> = SpinLock::new(None);

pub struct BpfBtf {
    pub id: u32,
    pub raw: Vec<u8>,
}

impl BpfBtf {
    pub fn register(raw: Vec<u8>) -> Arc<Self> {
        let obj = Arc::new(Self {
            id: NEXT_BTF_ID.fetch_add(1, Ordering::Relaxed),
            raw,
        });
        let mut table = BTFS.lock();
        table.retain(|_, w| w.strong_count() != 0);
        table.insert(obj.id, Arc::downgrade(&obj));
        obj
    }
}

pub fn btf_by_id(id: u32) -> Option<Arc<BpfBtf>> {
    BTFS.lock().get(&id).and_then(Weak::upgrade)
}

fn r16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes(b[o..o + 2].try_into().unwrap())
}

fn r32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}

/// Validate a raw BTF blob per `btf_parse_hdr` / `btf_check_all_metas`.
pub fn validate_btf(raw: &[u8]) -> Result<(), Errno> {
    if raw.len() < BTF_HDR_MIN_LEN || raw.len() > MAX_BTF_SIZE {
        return Err(abi::EINVAL);
    }
    if r16(raw, 0) != BTF_MAGIC || raw[2] != BTF_VERSION || raw[3] != 0 {
        return Err(abi::EINVAL);
    }
    let hdr_len = r32(raw, 4) as usize;
    if hdr_len < BTF_HDR_MIN_LEN || hdr_len > raw.len() {
        return Err(abi::EINVAL);
    }
    let type_off = r32(raw, 8) as usize;
    let type_len = r32(raw, 12) as usize;
    let str_off = r32(raw, 16) as usize;
    let str_len = r32(raw, 20) as usize;
    let body = &raw[hdr_len..];
    let type_end = type_off.checked_add(type_len).ok_or(abi::EINVAL)?;
    let str_end = str_off.checked_add(str_len).ok_or(abi::EINVAL)?;
    if type_end > body.len() || str_end > body.len() || type_off % 4 != 0 || type_len % 4 != 0 {
        return Err(abi::EINVAL);
    }
    if str_len == 0 || body[str_off] != 0 || body[str_end - 1] != 0 {
        return Err(abi::EINVAL);
    }
    let types = &body[type_off..type_end];
    let mut off = 0usize;
    while off < types.len() {
        if off + 12 > types.len() {
            return Err(abi::EINVAL);
        }
        let name_off = r32(types, off) as usize;
        let info = r32(types, off + 4);
        if name_off >= str_len {
            return Err(abi::EINVAL);
        }
        let kind = (info >> 24) & 0x7f;
        let vlen = (info & 0x00ff_ffff) as usize;
        off += 12;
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
            _ => return Err(abi::EINVAL),
        };
        off = off.checked_add(extra).ok_or(abi::EINVAL)?;
        if off > types.len() {
            return Err(abi::EINVAL);
        }
    }
    Ok(())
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

/// Build (once) the minimal `/sys/kernel/btf/vmlinux` describing the kernel
/// types exposed to BPF LSM programs (`bpf_lsm_file_open`).
pub fn vmlinux_btf() -> Vec<u8> {
    let mut guard = VMLINUX_BTF.lock();
    if let Some(blob) = guard.as_ref() {
        return blob.clone();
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
    let blob = b.finish();
    debug_assert!(validate_btf(&blob).is_ok());
    *guard = Some(blob.clone());
    blob
}
