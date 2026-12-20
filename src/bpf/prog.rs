/*
 *
 *       src/bpf/prog.rs
 *       Loaded BPF programs and the program/map id registries
 *
 *       2026/12/19 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

use alloc::{collections::BTreeMap, sync::Arc, sync::Weak, vec::Vec};
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use super::{
    ctx::Ctx,
    insn::Insn,
    interp::{self, Image},
    map::BpfMap,
};
use crate::sync::SpinLock;

static NEXT_PROG_ID: AtomicU32 = AtomicU32::new(1);
static PROGS: SpinLock<BTreeMap<u32, Weak<BpfProg>>> = SpinLock::new(BTreeMap::new());
static MAPS: SpinLock<BTreeMap<u32, Weak<BpfMap>>> = SpinLock::new(BTreeMap::new());
static FAULTS: AtomicU64 = AtomicU64::new(0);

/// A verified program (`struct bpf_prog` + `bpf_prog_aux`).
pub struct BpfProg {
    pub id: u32,
    pub prog_type: u32,
    pub expected_attach_type: u32,
    pub enforce_expected_attach_type: bool,
    /// The instructions as verified; `ld_imm64` map loads carry an index
    /// into `maps` in `imm`.
    pub insns: Vec<Insn>,
    pub maps: Vec<Arc<BpfMap>>,
    pub digest: [u8; 32],
    pub name: [u8; 16],
    /// `CLOCK_BOOTTIME` nanoseconds at load (`aux->load_time`).
    pub load_time: u64,
    pub uid: u32,
    pub gpl_compatible: bool,
    pub verified_insns: u32,
    pub btf: Option<Arc<super::btf::BpfBtf>>,
    pub attach_btf_id: u32,
    pub func_info: Vec<u8>,
    pub line_info: Vec<u8>,
}

impl BpfProg {
    pub fn register(mut prog: BpfProg) -> Arc<BpfProg> {
        prog.id = NEXT_PROG_ID.fetch_add(1, Ordering::Relaxed);
        let prog = Arc::new(prog);
        let mut table = PROGS.lock();
        table.retain(|_, weak| weak.strong_count() != 0);
        table.insert(prog.id, Arc::downgrade(&prog));
        prog
    }

    pub fn tag(&self) -> [u8; 8] {
        self.digest[..8].try_into().unwrap()
    }

    /// Run the program. A run-time check failure is reported once per
    /// program load and counts as a 0 return, the denying verdict.
    pub fn run(&self, ctx: &Ctx<'_>) -> u64 {
        let image = Image {
            prog_type: self.prog_type,
            insns: &self.insns,
            maps: &self.maps,
        };
        match interp::run(&image, ctx) {
            Ok(value) => value,
            Err(fault) => {
                if FAULTS.fetch_add(1, Ordering::Relaxed) < 16 {
                    crate::kwarn!(
                        "bpf: program {} stopped at insn {}: {}; treated as returning 0",
                        self.id,
                        fault.pc,
                        fault.what
                    );
                }
                0
            }
        }
    }
}

pub fn register_map(map: &Arc<BpfMap>) {
    let mut table = MAPS.lock();
    table.retain(|_, weak| weak.strong_count() != 0);
    table.insert(map.id, Arc::downgrade(map));
}

pub fn prog_by_id(id: u32) -> Option<Arc<BpfProg>> {
    PROGS.lock().get(&id).and_then(Weak::upgrade)
}

pub fn map_by_id(id: u32) -> Option<Arc<BpfMap>> {
    MAPS.lock().get(&id).and_then(Weak::upgrade)
}

/// Smallest live id greater than `start`.
pub fn next_prog_id(start: u32) -> Option<u32> {
    PROGS
        .lock()
        .range(start.saturating_add(1)..)
        .find(|(_, weak)| weak.strong_count() != 0)
        .map(|(id, _)| *id)
}

pub fn next_map_id(start: u32) -> Option<u32> {
    MAPS.lock()
        .range(start.saturating_add(1)..)
        .find(|(_, weak)| weak.strong_count() != 0)
        .map(|(id, _)| *id)
}
