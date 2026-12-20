/*
 *
 *       src/bpf/self_test.rs
 *       Boot self-test for maps, the verifier, the interpreter and cgroup
 *       attachment
 *
 *       2026/12/19 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! The programs below are assembled instruction for instruction the way
//! systemd builds them (src/core/bpf-firewall.c, src/core/bpf-devices.c),
//! so the self-test exercises the exact code systemd loads at boot.

use alloc::{sync::Arc, vec, vec::Vec};

use super::{
    btf,
    cgroup::{self, BPF_F_ALLOW_MULTI, BPF_F_ALLOW_OVERRIDE, Packet},
    ctx::*,
    insn::{asm::*, *},
    interp::{self, Image},
    lsm,
    map::*,
    prog::BpfProg,
    verifier::{self, Log},
};
use crate::vfs::{abi, cgroup as cgfs};

fn new_map(
    map_type: u32,
    key: u32,
    value: u32,
    max: u32,
    flags: u32,
) -> Result<Arc<BpfMap>, Errno> {
    BpfMap::create(MapAttr {
        map_type,
        key_size: key,
        value_size: value,
        max_entries: max,
        map_flags: flags,
        numa_node: -1,
        name: [0; 16],
    })
}

fn lpm_key(prefixlen: u32, addr: [u8; 4]) -> Vec<u8> {
    let mut key = prefixlen.to_le_bytes().to_vec();
    key.extend_from_slice(&addr);
    key
}

fn test_array() {
    assert_eq!(
        new_map(BPF_MAP_TYPE_ARRAY, 8, 8, 2, 0).err(),
        Some(abi::EINVAL),
        "array key must be 4 bytes"
    );
    assert_eq!(
        new_map(BPF_MAP_TYPE_ARRAY, 4, 8, 0, 0).err(),
        Some(abi::EINVAL)
    );
    let map = new_map(BPF_MAP_TYPE_ARRAY, 4, 8, 2, 0).expect("array");
    let zero = 0u32.to_le_bytes();
    let one = 1u32.to_le_bytes();
    assert_eq!(map.lookup(&zero).unwrap().to_vec(), vec![0; 8]);
    assert!(map.lookup(&2u32.to_le_bytes()).is_none());
    map.update(&one, &7u64.to_le_bytes(), BPF_ANY).unwrap();
    assert_eq!(map.lookup(&one).unwrap().load(0, 8), 7);
    assert_eq!(map.update(&one, &[0; 8], BPF_NOEXIST), Err(abi::EEXIST));
    assert_eq!(
        map.update(&2u32.to_le_bytes(), &[0; 8], BPF_ANY),
        Err(abi::E2BIG)
    );
    assert_eq!(map.update(&one, &[0; 8], 3), Err(abi::EINVAL));
    assert_eq!(map.delete(&one), Err(abi::EINVAL));
    assert_eq!(map.next_key(None).unwrap(), zero.to_vec());
    assert_eq!(map.next_key(Some(&zero)).unwrap(), one.to_vec());
    assert_eq!(map.next_key(Some(&one)), Err(abi::ENOENT));
    assert_eq!(
        map.next_key(Some(&9u32.to_le_bytes())).unwrap(),
        zero.to_vec()
    );
}

fn test_hash() {
    let map = new_map(BPF_MAP_TYPE_HASH, 4, 4, 2, 0).expect("hash");
    let (a, b, c) = (1u32.to_le_bytes(), 2u32.to_le_bytes(), 3u32.to_le_bytes());
    assert!(map.lookup(&a).is_none());
    assert_eq!(map.update(&a, &[1; 4], BPF_EXIST), Err(abi::ENOENT));
    map.update(&a, &[1; 4], BPF_NOEXIST).unwrap();
    assert_eq!(map.update(&a, &[2; 4], BPF_NOEXIST), Err(abi::EEXIST));
    map.update(&a, &[2; 4], BPF_EXIST).unwrap();
    assert_eq!(map.lookup(&a).unwrap().to_vec(), vec![2; 4]);
    map.update(&b, &[3; 4], BPF_ANY).unwrap();
    assert_eq!(map.update(&c, &[4; 4], BPF_ANY), Err(abi::E2BIG), "full");
    let first = map.next_key(None).unwrap();
    let second = map.next_key(Some(&first)).unwrap();
    assert_ne!(first, second);
    assert_eq!(map.next_key(Some(&second)), Err(abi::ENOENT));
    map.delete(&a).unwrap();
    assert_eq!(map.delete(&a), Err(abi::ENOENT));
    map.update(&c, &[4; 4], BPF_ANY).unwrap();
}

fn test_lpm() {
    assert_eq!(
        new_map(BPF_MAP_TYPE_LPM_TRIE, 8, 8, 8, 0).err(),
        Some(abi::EINVAL),
        "LPM trie requires BPF_F_NO_PREALLOC"
    );
    assert_eq!(
        new_map(BPF_MAP_TYPE_LPM_TRIE, 4, 8, 8, BPF_F_NO_PREALLOC).err(),
        Some(abi::EINVAL),
        "LPM key needs at least one data byte"
    );
    let map = new_map(BPF_MAP_TYPE_LPM_TRIE, 8, 8, 5, BPF_F_NO_PREALLOC).expect("lpm");
    let value = |v: u64| v.to_le_bytes();
    map.update(&lpm_key(8, [10, 0, 0, 0]), &value(1), BPF_ANY)
        .unwrap();
    map.update(&lpm_key(16, [10, 1, 0, 0]), &value(2), BPF_ANY)
        .unwrap();
    map.update(&lpm_key(0, [0, 0, 0, 0]), &value(3), BPF_ANY)
        .unwrap();
    let hit = |addr: [u8; 4]| map.lookup(&lpm_key(32, addr)).map(|v| v.load(0, 8));
    assert_eq!(hit([10, 1, 2, 3]), Some(2), "longest prefix wins");
    assert_eq!(hit([10, 2, 0, 1]), Some(1));
    assert_eq!(hit([192, 168, 1, 1]), Some(3), "default route");
    // A lookup key's own prefix length bounds the match.
    assert_eq!(
        map.lookup(&lpm_key(12, [10, 1, 0, 0]))
            .map(|v| v.load(0, 8)),
        Some(1)
    );
    assert_eq!(
        map.update(&lpm_key(33, [0; 4]), &value(0), BPF_ANY),
        Err(abi::EINVAL)
    );
    // Bits beyond the prefix do not make a different key.
    assert_eq!(
        map.update(&lpm_key(8, [10, 9, 9, 9]), &value(5), BPF_NOEXIST),
        Err(abi::EEXIST)
    );
    assert_eq!(
        map.update(&lpm_key(24, [10, 1, 2, 0]), &value(6), BPF_EXIST),
        Err(abi::ENOENT)
    );
    map.delete(&lpm_key(16, [10, 1, 0, 0])).unwrap();
    assert_eq!(hit([10, 1, 2, 3]), Some(1));
    assert_eq!(map.delete(&lpm_key(16, [10, 1, 0, 0])), Err(abi::ENOENT));
    map.delete(&lpm_key(0, [0; 4])).unwrap();
    assert_eq!(hit([192, 168, 1, 1]), None);

    // The post-order walk Linux documents in lpm_trie.c.
    let map = new_map(BPF_MAP_TYPE_LPM_TRIE, 8, 8, 4, BPF_F_NO_PREALLOC).unwrap();
    for (len, addr) in [
        (16, [192, 168, 0, 0]),
        (24, [192, 168, 128, 0]),
        (24, [192, 168, 0, 0]),
        (24, [192, 168, 1, 0]),
    ] {
        map.update(&lpm_key(len, addr), &value(0), BPF_ANY).unwrap();
    }
    let mut order = Vec::new();
    let mut key = None;
    while let Ok(next) = map.next_key(key.as_deref()) {
        order.push(next.clone());
        key = Some(next);
    }
    assert_eq!(
        order,
        vec![
            lpm_key(24, [192, 168, 0, 0]),
            lpm_key(24, [192, 168, 1, 0]),
            lpm_key(24, [192, 168, 128, 0]),
            lpm_key(16, [192, 168, 0, 0]),
        ]
    );
    assert_eq!(
        map.update(&lpm_key(32, [1, 2, 3, 4]), &value(0), BPF_ANY),
        Err(abi::ENOSPC)
    );
}

/// Verify `insns`; map fds in `ld_map_fd` are indexes into `maps`.
fn load(
    insns: &[Insn],
    prog_type: u32,
    expected: u32,
    maps: &[Arc<BpfMap>],
) -> Result<Arc<BpfProg>, (Errno, alloc::string::String)> {
    let mut insns = insns.to_vec();
    let mut log = Log::new(1);
    let digest = verifier::prog_digest(&insns);
    let verified = verifier::verify(&mut insns, prog_type, expected, false, &mut log, |fd| {
        maps.get(fd as usize).cloned().ok_or(abi::EBADF)
    })
    .map_err(|e| (e, log.text.clone()))?;
    Ok(BpfProg::register(BpfProg {
        id: 0,
        prog_type,
        expected_attach_type: expected,
        enforce_expected_attach_type: verified.enforce_expected_attach_type,
        insns,
        maps: verified.maps,
        digest,
        name: [0; 16],
        load_time: 0,
        uid: 0,
        gpl_compatible: true,
        verified_insns: verified.processed,
        btf: None,
        attach_btf_id: 0,
        func_info: Vec::new(),
        line_info: Vec::new(),
    }))
}

fn reject(insns: &[Insn], prog_type: u32, maps: &[Arc<BpfMap>], errno: Errno, message: &str) {
    match load(insns, prog_type, 0, maps) {
        Ok(_) => panic!("bpf verifier accepted a program that must fail with '{message}'"),
        Err((got, log)) => {
            assert_eq!(got, errno, "errno for '{message}', log: {log}");
            assert!(log.contains(message), "expected '{message}' in log: {log}");
        }
    }
}

const SKB: u32 = BPF_PROG_TYPE_CGROUP_SKB;
const DEV: u32 = BPF_PROG_TYPE_CGROUP_DEVICE;
const R0: u8 = 0;
const R1: u8 = 1;
const R2: u8 = 2;
const R3: u8 = 3;
const R4: u8 = 4;
const R5: u8 = 5;
const R6: u8 = 6;
const R7: u8 = 7;
const R8: u8 = 8;
const R10: u8 = 10;

fn cat(parts: &[&[Insn]]) -> Vec<Insn> {
    parts.iter().flat_map(|part| part.iter().copied()).collect()
}

fn test_verifier_rejects() {
    let ok_exit = [mov64_imm(R0, 1), exit()];
    load(&ok_exit, SKB, 0, &[]).expect("trivial program (systemd's probe)");

    reject(
        &[ja(-1)],
        SKB,
        &[],
        abi::EINVAL,
        "back-edge from insn 0 to 0",
    );
    reject(
        &[mov64_imm(R0, 0), jmp_imm(BPF_JEQ, R0, 0, -2), exit()],
        SKB,
        &[],
        abi::EINVAL,
        "back-edge from insn 1 to 0",
    );
    reject(
        &[mov64_imm(R0, 1), exit(), mov64_imm(R0, 0), exit()],
        SKB,
        &[],
        abi::EINVAL,
        "unreachable insn 2",
    );
    reject(
        &[mov64_imm(R0, 1), ja(5), exit()],
        SKB,
        &[],
        abi::EINVAL,
        "jump out of range from insn 1 to 7",
    );
    reject(
        &[mov64_imm(R0, 1)],
        SKB,
        &[],
        abi::EINVAL,
        "last insn is not an exit or jmp",
    );
    let imm = ld_imm64(R0, 1);
    reject(
        &[
            jmp_imm(BPF_JEQ, R1, 0, 1),
            imm[0],
            imm[1],
            mov64_imm(R0, 1),
            exit(),
        ],
        SKB,
        &[],
        abi::EINVAL,
        "jump into the middle of ldimm64 insn 1",
    );
    reject(
        &[mov64_imm(R10, 0), exit()],
        SKB,
        &[],
        abi::EACCES,
        "frame pointer is read only",
    );
    reject(
        &[mov64_reg(R0, R2), exit()],
        SKB,
        &[],
        abi::EACCES,
        "R2 !read_ok",
    );
    reject(
        &[mov64_imm(11, 0), exit()],
        SKB,
        &[],
        abi::EINVAL,
        "R11 is invalid",
    );
    reject(
        &[Insn::new(0x0e, 0, 0, 0, 0), exit()],
        SKB,
        &[],
        abi::EINVAL,
        "unknown opcode 0e",
    );
    reject(
        &[mov64_imm(R0, 1), alu64_imm(BPF_DIV, R0, 0), exit()],
        SKB,
        &[],
        abi::EINVAL,
        "div by zero",
    );
    reject(
        &[ldx_mem(BPF_DW, R0, R10, -8), exit()],
        SKB,
        &[],
        abi::EACCES,
        "invalid read from stack off -8+0 size 8",
    );
    reject(
        &[st_mem(BPF_DW, R10, -520, 0), mov64_imm(R0, 1), exit()],
        SKB,
        &[],
        abi::EACCES,
        "invalid write to stack R10 off=-520 size=8",
    );
    reject(
        &[st_mem(BPF_W, R1, 8, 0), mov64_imm(R0, 1), exit()],
        SKB,
        &[],
        abi::EACCES,
        "invalid bpf_context access off=8 size=4",
    );
    reject(
        &[ldx_mem(BPF_W, R0, R1, 48), exit()],
        SKB,
        &[],
        abi::EACCES,
        "invalid bpf_context access off=48 size=4",
    );
    reject(
        &[ldx_mem(BPF_W, R0, R1, 12), exit()],
        DEV,
        &[],
        abi::EACCES,
        "invalid bpf_context access off=12 size=4",
    );
    reject(
        &[mov64_imm(R0, 2), exit()],
        SKB,
        &[],
        abi::EINVAL,
        "At program exit the register R0 has smin=2 smax=2 should have been in [0, 1]",
    );
    reject(
        &[mov64_reg(R0, R10), exit()],
        SKB,
        &[],
        abi::EACCES,
        "At program exit the register R0 is not a known value (fp)",
    );
    reject(
        &[call(9999), exit()],
        SKB,
        &[],
        abi::EINVAL,
        "invalid func unknown#9999",
    );
    reject(
        &[
            mov64_imm(R2, 0),
            mov64_reg(R3, R10),
            alu64_imm(BPF_ADD, R3, -4),
            mov64_imm(R4, 4),
            call(26),
            mov64_imm(R0, 1),
            exit(),
        ],
        DEV,
        &[],
        abi::EINVAL,
        "program of this type cannot use helper bpf_skb_load_bytes#26",
    );
    reject(
        &[alu64_imm(BPF_AND, R1, 1), mov64_imm(R0, 1), exit()],
        SKB,
        &[],
        abi::EACCES,
        "R1 bitwise operator &= on pointer prohibited",
    );
    reject(
        &[mov32_reg(R0, R1), exit()],
        SKB,
        &[],
        abi::EACCES,
        "R1 partial copy of pointer",
    );

    let map = new_map(BPF_MAP_TYPE_ARRAY, 4, 8, 1, 0).unwrap();
    let maps = [map];
    let fd = ld_map_fd(R1, 0);
    let lookup = [
        st_mem(BPF_W, R10, -4, 0),
        mov64_reg(R2, R10),
        alu64_imm(BPF_ADD, R2, -4),
        fd[0],
        fd[1],
        call(1),
    ];
    reject(
        &cat(&[&lookup, &[ldx_mem(BPF_DW, R0, R0, 0), exit()]]),
        SKB,
        &maps,
        abi::EACCES,
        "R0 invalid mem access 'map_value_or_null'",
    );
    reject(
        &cat(&[
            &lookup,
            &[
                jmp_imm(BPF_JEQ, R0, 0, 1),
                ldx_mem(BPF_DW, R0, R0, 4),
                mov64_imm(R0, 1),
                exit(),
            ],
        ]),
        SKB,
        &maps,
        abi::EACCES,
        "invalid access to map value, value_size=8 off=4 size=8",
    );
    reject(
        &cat(&[
            &lookup,
            &[
                jmp_imm(BPF_JEQ, R0, 0, 1),
                stx_mem(BPF_DW, R0, R10, 0),
                mov64_imm(R0, 1),
                exit(),
            ],
        ]),
        SKB,
        &maps,
        abi::EACCES,
        "leaks addr into map",
    );
    reject(
        &cat(&[&fd, &[mov64_imm(R0, 1), exit()]])
            .iter()
            .map(|i| {
                let mut i = *i;
                if i.is_ld_imm64() {
                    i.imm = 7;
                }
                i
            })
            .collect::<Vec<_>>(),
        SKB,
        &maps,
        abi::EBADF,
        "fd 7 is not pointing to valid bpf_map",
    );
    // A null-checked lookup with a correct access is accepted.
    load(
        &cat(&[
            &lookup,
            &[
                jmp_imm(BPF_JEQ, R0, 0, 2),
                mov64_imm(R1, 1),
                xadd(BPF_DW, R0, R1, 0),
                mov64_imm(R0, 1),
                exit(),
            ],
        ]),
        SKB,
        0,
        &maps,
    )
    .expect("null-checked map access");
}

const ACCESS_ALLOWED: i32 = 1;
const ACCESS_DENIED: i32 = 2;
const ETH_P_IP_BE: i32 = 0x0008;

/// bpf_firewall_compile_bpf() for one IPv4 deny map, one IPv4 allow map,
/// optional "deny any", and the accounting map.
fn firewall(
    ingress: bool,
    deny_map: Option<i32>,
    allow_map: Option<i32>,
    deny_any: bool,
    accounting: i32,
) -> Vec<Insn> {
    let mut out = vec![
        mov64_reg(R6, R1),
        ldx_mem(BPF_W, R7, R6, SKB_PROTOCOL as i16),
        mov32_imm(R8, 0),
    ];
    let addr_offset = if ingress { 12 } else { 16 };
    for (map_fd, verdict) in [(deny_map, ACCESS_DENIED), (allow_map, ACCESS_ALLOWED)] {
        let Some(map_fd) = map_fd else { continue };
        let fd = ld_map_fd(R1, map_fd);
        let block = [
            jmp_imm(BPF_JNE, R7, ETH_P_IP_BE, 0),
            mov64_reg(R1, R6),
            mov32_imm(R2, addr_offset),
            mov64_reg(R3, R10),
            alu64_imm(BPF_ADD, R3, -4),
            mov32_imm(R4, 4),
            call(26),
            fd[0],
            fd[1],
            mov64_reg(R2, R10),
            alu64_imm(BPF_ADD, R2, -8),
            st_mem(BPF_W, R2, 0, 32),
            call(1),
            jmp_imm(BPF_JEQ, R0, 0, 1),
            alu32_imm(BPF_OR, R8, verdict),
        ];
        let mut block = block.to_vec();
        block[0].off = (block.len() - 1) as i16;
        out.extend(block);
    }
    if deny_any {
        out.push(alu32_imm(BPF_OR, R8, ACCESS_DENIED));
    }
    out.extend([
        mov64_imm(R0, 1),
        jmp_imm(BPF_JNE, R8, ACCESS_DENIED, 1),
        mov64_imm(R0, 0),
    ]);
    let fd = ld_map_fd(R1, accounting);
    let mut acct = vec![
        jmp_imm(BPF_JEQ, R0, 0, 0),
        mov64_imm(R0, 0),
        stx_mem(BPF_W, R10, R0, -4),
        mov64_reg(R2, R10),
        alu64_imm(BPF_ADD, R2, -4),
        fd[0],
        fd[1],
        call(1),
        jmp_imm(BPF_JEQ, R0, 0, 2),
        mov64_imm(R1, 1),
        xadd(BPF_DW, R0, R1, 0),
        mov64_imm(R0, 1),
        stx_mem(BPF_W, R10, R0, -4),
        mov64_reg(R2, R10),
        alu64_imm(BPF_ADD, R2, -4),
        fd[0],
        fd[1],
        call(1),
        jmp_imm(BPF_JEQ, R0, 0, 2),
        ldx_mem(BPF_W, R1, R6, SKB_LEN as i16),
        xadd(BPF_DW, R0, R1, 0),
        mov64_imm(R0, 1),
    ];
    acct[0].off = (acct.len() - 1) as i16;
    out.extend(acct);
    out.push(exit());
    out
}

fn ipv4(src: [u8; 4], dst: [u8; 4], payload: usize) -> Vec<u8> {
    let mut packet = vec![0u8; 20 + payload];
    packet[0] = 0x45;
    packet[2..4].copy_from_slice(&((20 + payload) as u16).to_be_bytes());
    packet[9] = 1;
    packet[12..16].copy_from_slice(&src);
    packet[16..20].copy_from_slice(&dst);
    packet
}

fn skb<'a>(data: &'a [u8]) -> Ctx<'a> {
    Ctx::Skb(SkbCtx {
        data,
        pkt_type: 0,
        mark: 0,
        protocol_be: 0x0800,
        priority: 0,
        ingress_ifindex: 1,
        ifindex: 1,
    })
}

fn test_firewall() {
    let deny = new_map(BPF_MAP_TYPE_LPM_TRIE, 8, 8, 4, BPF_F_NO_PREALLOC).unwrap();
    let allow = new_map(BPF_MAP_TYPE_LPM_TRIE, 8, 8, 4, BPF_F_NO_PREALLOC).unwrap();
    let acct = new_map(BPF_MAP_TYPE_ARRAY, 4, 8, 2, 0).unwrap();
    // IPAddressDeny=10.0.0.0/8, IPAddressAllow=10.1.0.0/16.
    deny.update(&lpm_key(8, [10, 0, 0, 0]), &1u64.to_le_bytes(), BPF_ANY)
        .unwrap();
    allow
        .update(&lpm_key(16, [10, 1, 0, 0]), &1u64.to_le_bytes(), BPF_ANY)
        .unwrap();
    let maps = [deny, allow, acct.clone()];
    let egress = load(&firewall(false, Some(0), Some(1), false, 2), SKB, 0, &maps)
        .unwrap_or_else(|(e, log)| panic!("systemd egress firewall rejected ({e}): {log}"));
    let run = |dst: [u8; 4]| {
        let packet = ipv4([127, 0, 0, 1], dst, 44);
        egress.run(&skb(&packet))
    };
    assert_eq!(run([10, 2, 3, 4]), 0, "denied by prefix");
    assert_eq!(run([10, 1, 3, 4]), 1, "allow wins over deny");
    assert_eq!(run([8, 8, 8, 8]), 1, "not listed");
    // Accounting counted the two passing packets of 64 bytes each.
    assert_eq!(acct.lookup(&0u32.to_le_bytes()).unwrap().load(0, 8), 2);
    assert_eq!(acct.lookup(&1u32.to_le_bytes()).unwrap().load(0, 8), 128);
    // A non-IPv4 packet skips the address checks.
    let packet = ipv4([10, 0, 0, 1], [10, 0, 0, 2], 0);
    let mut ctx = skb(&packet);
    if let Ctx::Skb(inner) = &mut ctx {
        inner.protocol_be = 0x86dd;
    }
    assert_eq!(egress.run(&ctx), 1);

    // IPAddressDeny=any.
    let acct2 = new_map(BPF_MAP_TYPE_ARRAY, 4, 8, 2, 0).unwrap();
    let deny_any = load(
        &firewall(true, None, None, true, 0),
        SKB,
        0,
        &[acct2.clone()],
    )
    .unwrap_or_else(|(e, log)| panic!("deny-any firewall rejected ({e}): {log}"));
    let packet = ipv4([127, 0, 0, 1], [127, 0, 0, 1], 8);
    assert_eq!(deny_any.run(&skb(&packet)), 0);
    assert_eq!(acct2.lookup(&0u32.to_le_bytes()).unwrap().load(0, 8), 0);
    // skb_load_bytes past the end of the packet fails and zero-fills.
    let short = [0x45u8; 10];
    assert_eq!(egress.run(&skb(&short)), 1);
}

/// bpf_devices_cgroup_init() + allow-list entries + bpf_devices_apply_policy().
fn device_program(entries: &[(u32, u32, Option<u32>, u32)], deny_everything: bool) -> Vec<Insn> {
    const PASS: i16 = 0x7fff;
    let mut out = vec![
        ldx_mem(BPF_W, R2, R1, DEV_ACCESS_TYPE as i16),
        alu32_imm(BPF_AND, R2, 0xffff),
        ldx_mem(BPF_W, R3, R1, DEV_ACCESS_TYPE as i16),
        alu32_imm(BPF_RSH, R3, 16),
        ldx_mem(BPF_W, R4, R1, DEV_MAJOR as i16),
        ldx_mem(BPF_W, R5, R1, DEV_MINOR as i16),
    ];
    for &(dev_type, major, minor, access) in entries {
        out.extend([
            mov32_reg(R1, R3),
            alu32_imm(BPF_AND, R1, access as i32),
            jmp_reg(BPF_JNE, R1, R3, if minor.is_some() { 4 } else { 3 }),
            jmp_imm(
                BPF_JNE,
                R2,
                dev_type as i32,
                if minor.is_some() { 3 } else { 2 },
            ),
            jmp_imm(
                BPF_JNE,
                R4,
                major as i32,
                if minor.is_some() { 2 } else { 1 },
            ),
        ]);
        if let Some(minor) = minor {
            out.push(jmp_imm(BPF_JNE, R5, minor as i32, 1));
        }
        out.push(ja(PASS));
    }
    out.extend([mov64_imm(R0, 0), ja(1)]);
    let exit_at = out.len();
    for (index, insn) in out.iter_mut().enumerate() {
        if insn.code == BPF_JMP | BPF_JA && insn.off == PASS {
            insn.off = (exit_at - index - 1) as i16;
        }
    }
    out.extend([mov64_imm(R0, if deny_everything { 0 } else { 1 }), exit()]);
    out
}

fn dev_ctx(dev_type: u32, major: u32, minor: u32, access: u32) -> Ctx<'static> {
    Ctx::Dev(DevCtx {
        access_type: (access << 16) | dev_type,
        major,
        minor,
    })
}

fn test_devices() {
    let rw = BPF_DEVCG_ACC_READ | BPF_DEVCG_ACC_WRITE;
    // DevicePolicy=closed: /dev/null rwm, plus every pty (major 136) rw.
    let prog = load(
        &device_program(
            &[
                (BPF_DEVCG_DEV_CHAR, 1, Some(3), rw | BPF_DEVCG_ACC_MKNOD),
                (BPF_DEVCG_DEV_CHAR, 136, None, rw),
            ],
            false,
        ),
        DEV,
        0,
        &[],
    )
    .unwrap_or_else(|(e, log)| panic!("systemd device program rejected ({e}): {log}"));
    let run = |t, ma, mi, acc| prog.run(&dev_ctx(t, ma, mi, acc));
    assert_eq!(run(BPF_DEVCG_DEV_CHAR, 1, 3, BPF_DEVCG_ACC_READ), 1);
    assert_eq!(run(BPF_DEVCG_DEV_CHAR, 1, 3, BPF_DEVCG_ACC_MKNOD), 1);
    assert_eq!(
        run(BPF_DEVCG_DEV_CHAR, 1, 5, BPF_DEVCG_ACC_READ),
        0,
        "/dev/zero"
    );
    assert_eq!(
        run(BPF_DEVCG_DEV_BLOCK, 1, 3, BPF_DEVCG_ACC_READ),
        0,
        "block 1:3"
    );
    assert_eq!(run(BPF_DEVCG_DEV_CHAR, 136, 7, rw), 1);
    assert_eq!(run(BPF_DEVCG_DEV_CHAR, 136, 7, BPF_DEVCG_ACC_MKNOD), 0);
}

/// Programs that skip the verifier must still be stopped by the
/// interpreter's own checks.
fn test_interpreter_checks() {
    let fault = |insns: &[Insn], ctx: &Ctx<'_>| {
        let image = Image {
            prog_type: ctx.prog_type(),
            insns,
            maps: &[],
        };
        interp::run(&image, ctx).err()
    };
    let packet = ipv4([1, 1, 1, 1], [2, 2, 2, 2], 0);
    let ctx = skb(&packet);
    let cases: [(&[Insn], &str); 8] = [
        (
            &[ldx_mem(BPF_DW, R0, R10, 0), exit()],
            "stack access out of bounds",
        ),
        (
            &[ldx_mem(BPF_DW, R0, R10, -520), exit()],
            "stack access out of bounds",
        ),
        (&[st_mem(BPF_W, R1, 0, 1), exit()], "write to the context"),
        (
            &[ldx_mem(BPF_W, R0, R1, 48), exit()],
            "invalid context access",
        ),
        (
            &[mov64_imm(R2, 0x1000), ldx_mem(BPF_B, R0, R2, 0), exit()],
            "dereference of a scalar",
        ),
        (
            &[mov64_imm(R0, 0), ja(-2)],
            "jump target out of range or backward",
        ),
        (
            &[stx_mem(BPF_W, R10, R1, -8), exit()],
            "unaligned or partial pointer spill",
        ),
        (&[mov64_reg(R0, R10), exit()], "pointer returned"),
    ];
    for (insns, what) in cases {
        let got = fault(insns, &ctx).map(|f| f.what);
        assert_eq!(got, Some(what), "interpreter check");
    }
    // A spilled pointer cannot be read back as bytes.
    let got = fault(
        &[
            stx_mem(BPF_DW, R10, R1, -8),
            ldx_mem(BPF_W, R0, R10, -8),
            exit(),
        ],
        &ctx,
    );
    assert_eq!(
        got.map(|f| f.what),
        Some("partial read of a spilled pointer")
    );
    // ...but restores intact as a pointer.
    let ok = interp::run(
        &Image {
            prog_type: SKB,
            insns: &[
                stx_mem(BPF_DW, R10, R1, -8),
                ldx_mem(BPF_DW, R2, R10, -8),
                ldx_mem(BPF_W, R0, R2, SKB_LEN as i16),
                exit(),
            ],
            maps: &[],
        },
        &ctx,
    );
    assert_eq!(ok.ok(), Some(20));
}

fn test_cgroup_attach() {
    use crate::vfs::FileSystem;
    let root = cgfs::new_fs().root_inode();
    let parent_dir = root.mkdir("__bpf_selftest", 0o755).expect("mkdir");
    let child_dir = parent_dir.mkdir("child", 0o755).expect("mkdir child");
    let node = |inode: &Arc<dyn crate::vfs::Inode>| {
        let any: Arc<dyn core::any::Any + Send + Sync> = inode.clone();
        any.downcast::<cgfs::CgroupDirInode>().unwrap().node()
    };
    let (parent, child) = (node(&parent_dir), node(&child_dir));
    let allow = load(&[mov64_imm(R0, 1), exit()], SKB, 0, &[]).unwrap();
    let deny = load(&[mov64_imm(R0, 0), exit()], SKB, 0, &[]).unwrap();
    let egress = BPF_CGROUP_INET_EGRESS;
    let packet = ipv4([1, 1, 1, 1], [2, 2, 2, 2], 0);
    let pkt = Packet {
        data: &packet,
        ethertype: 0x0800,
        pkt_type: 0,
        mark: 0,
        priority: 0,
        ifindex: 1,
        ingress_ifindex: 0,
    };

    // A plain (no flag) attachment on the parent forbids the child.
    cgroup::attach(&parent, deny.clone(), None, egress, 0, 0).unwrap();
    assert_eq!(
        cgroup::attach(&child, allow.clone(), None, egress, 0, 0),
        Err(abi::EPERM)
    );
    assert_eq!(
        cgroup::inet_egress(&child, &pkt),
        Err(abi::EPERM),
        "inherited"
    );
    cgroup::detach(&parent, None, egress, 0).unwrap();
    assert_eq!(cgroup::detach(&parent, None, egress, 0), Err(abi::ENOENT));

    // ALLOW_OVERRIDE: the child's own program replaces the parent's.
    cgroup::attach(&parent, deny.clone(), None, egress, BPF_F_ALLOW_OVERRIDE, 0).unwrap();
    cgroup::attach(&child, allow.clone(), None, egress, BPF_F_ALLOW_OVERRIDE, 0).unwrap();
    assert_eq!(cgroup::inet_egress(&child, &pkt), Ok(()));
    assert_eq!(cgroup::inet_egress(&parent, &pkt), Err(abi::EPERM));
    // Changing the mode of a populated slot is refused.
    assert_eq!(
        cgroup::attach(&child, deny.clone(), None, egress, BPF_F_ALLOW_MULTI, 0),
        Err(abi::EPERM)
    );
    cgroup::detach(&child, None, egress, 0).unwrap();
    cgroup::detach(&parent, None, egress, 0).unwrap();

    // ALLOW_MULTI: both levels run, child first, and all must allow.
    cgroup::attach(&parent, deny.clone(), None, egress, BPF_F_ALLOW_MULTI, 0).unwrap();
    cgroup::attach(&child, allow.clone(), None, egress, BPF_F_ALLOW_MULTI, 0).unwrap();
    assert_eq!(
        cgroup::attach(&child, allow.clone(), None, egress, BPF_F_ALLOW_MULTI, 0),
        Err(abi::EINVAL),
        "same program twice"
    );
    let effective = cgroup::query(&child, egress, true).unwrap();
    assert_eq!(effective.prog_ids, vec![allow.id, deny.id]);
    assert_eq!(cgroup::inet_egress(&child, &pkt), Err(abi::EPERM));
    assert_eq!(cgroup::detach(&parent, None, egress, 0), Err(abi::EINVAL));
    cgroup::detach(&parent, Some(deny.clone()), egress, 0).unwrap();
    assert_eq!(cgroup::inet_egress(&child, &pkt), Ok(()));
    let direct = cgroup::query(&child, egress, false).unwrap();
    assert_eq!(direct.attach_flags, BPF_F_ALLOW_MULTI);
    assert_eq!(direct.prog_ids, vec![allow.id]);
    cgroup::detach(&child, Some(allow.clone()), egress, 0).unwrap();
    // Ingress is unaffected by egress attachments.
    assert_eq!(cgroup::inet_ingress(&child, &pkt), Ok(()));

    parent_dir.rmdir("child").expect("rmdir child");
    root.rmdir("__bpf_selftest").expect("rmdir");
    assert!(child.bpf.is_dead());
    assert_eq!(
        cgroup::attach(&child, allow, None, egress, BPF_F_ALLOW_MULTI, 0),
        Err(abi::ENOENT)
    );
}

// Exercise the actual VFS and network call sites before other tasks run.
// Attach after socket creation: the socket owns a cgroup, not a snapshot
// of its filters. A drop on ingress must not turn into a send error.
fn test_hooks() {
    use crate::{
        net::{dev, ip::Ipv4Addr, socket::encode_sockaddr_in, udp::UdpSocket},
        vfs::{self, VfsError},
    };
    let cg = cgfs::current_cgroup();
    let deny = [mov64_imm(R0, 0), exit()];
    let device = load(&deny, DEV, 0, &[]).unwrap();
    cgroup::attach(&cg, device, None, BPF_CGROUP_DEVICE, 0, 0).unwrap();
    assert!(matches!(
        vfs::open_abs("/dev/null", abi::O_RDONLY, 0),
        Err(VfsError::NotPermitted)
    ));
    vfs::open_abs("/dev/null", abi::O_PATH, 0).unwrap();
    cgroup::detach(&cg, None, BPF_CGROUP_DEVICE, 0).unwrap();
    vfs::open_abs("/dev/null", abi::O_RDONLY, 0).unwrap();

    let dst = encode_sockaddr_in(Ipv4Addr::LOCALHOST, 23_459);
    let rx = UdpSocket::create(true);
    rx.bind(&dst).unwrap();
    let tx = UdpSocket::create(true);
    let send = || tx.send_to(b"bpf", Some(&dst), 0);
    let filter = load(&deny, SKB, 0, &[]).unwrap();
    let out = BPF_CGROUP_INET_EGRESS;
    let input = BPF_CGROUP_INET_INGRESS;
    cgroup::attach(&cg, filter.clone(), None, out, 0, 0).unwrap();
    assert!(matches!(send(), Err(VfsError::NotPermitted)));
    cgroup::detach(&cg, None, out, 0).unwrap();
    cgroup::attach(&cg, filter, None, input, 0, 0).unwrap();
    assert_eq!(send().unwrap(), 3);
    dev::process_pending();
    assert!(matches!(rx.receive(8, 0), Err(VfsError::WouldBlock)));
    cgroup::detach(&cg, None, input, 0).unwrap();
    assert_eq!(send().unwrap(), 3);
    dev::process_pending();
    assert_eq!(rx.receive(8, 0).unwrap().0, b"bpf");
    // SO_ATTACH_BPF holds a reference independently of the loading fd.
    use crate::net::{
        skb::{SO_ATTACH_BPF, SO_DETACH_FILTER},
        socket::SOL_SOCKET,
    };
    for limit in [0, 10] {
        let prog = load(
            &[mov64_imm(R0, limit), exit()],
            super::ctx::BPF_PROG_TYPE_SOCKET_FILTER,
            0,
            &[],
        )
        .unwrap();
        let fd = super::prog_fd_install(prog).unwrap() as i32;
        rx.setsockopt(SOL_SOCKET, SO_ATTACH_BPF, &fd.to_ne_bytes())
            .unwrap();
        vfs::current_fd_table().lock().close(fd as usize).unwrap();
        assert_eq!(send().unwrap(), 3);
        dev::process_pending();
        if limit == 0 {
            assert!(matches!(rx.receive(8, 0), Err(VfsError::WouldBlock)));
        } else {
            assert_eq!(rx.receive(8, 0).unwrap().0, b"bp");
        }
    }
    rx.setsockopt(SOL_SOCKET, SO_DETACH_FILTER, &0i32.to_ne_bytes())
        .unwrap();
}

fn test_lsm_and_btf() {
    use crate::vfs::{self, VfsError};
    // BTF: vmlinux is ID 1 and passes full type-graph validation.
    let vmlinux = btf::vmlinux_btf_obj();
    assert_eq!(vmlinux.id, btf::VMLINUX_BTF_ID);
    assert!(btf::btf_by_id(btf::VMLINUX_BTF_ID).is_some());
    assert_eq!(btf::next_btf_id(0), Some(btf::VMLINUX_BTF_ID));
    let mut log = Log::new(1);
    assert_eq!(
        btf::validate_btf_with_log(&vmlinux.raw, &mut log),
        Ok(vmlinux.type_count)
    );
    let mut bad = vmlinux.raw.clone();
    bad[0] ^= 0xff;
    let mut bad_log = Log::new(1);
    assert_eq!(
        btf::validate_btf_with_log(&bad, &mut bad_log),
        Err(abi::EINVAL)
    );
    assert!(!bad_log.text.is_empty());

    // ARRAY_OF_MAPS: template max_entries enforced unless BPF_F_INNER_MAP is set.
    let make_attr = |map_type, key_size, value_size, max_entries, map_flags| MapAttr {
        map_type,
        key_size,
        value_size,
        max_entries,
        map_flags,
        numa_node: -1,
        name: [0; 16],
    };
    let arr4 = BpfMap::create(make_attr(BPF_MAP_TYPE_ARRAY, 4, 8, 4, 0)).unwrap();
    let arr4_b = BpfMap::create(make_attr(BPF_MAP_TYPE_ARRAY, 4, 8, 4, 0)).unwrap();
    let arr8 = BpfMap::create(make_attr(BPF_MAP_TYPE_ARRAY, 4, 8, 8, 0)).unwrap();
    let arr_tmpl = BpfMap::create(make_attr(BPF_MAP_TYPE_ARRAY, 4, 8, 4, BPF_F_INNER_MAP)).unwrap();
    let aom_strict =
        BpfMap::create_with_inner(make_attr(BPF_MAP_TYPE_ARRAY_OF_MAPS, 4, 4, 2, 0), &arr4)
            .unwrap();
    assert_eq!(
        aom_strict.update_inner(&0u32.to_le_bytes(), arr8.clone(), BPF_ANY),
        Err(abi::EINVAL)
    );
    aom_strict
        .update_inner(&0u32.to_le_bytes(), arr4_b.clone(), BPF_ANY)
        .unwrap();
    assert_eq!(
        aom_strict.lookup_inner(&0u32.to_le_bytes()).unwrap().id,
        arr4_b.id
    );
    for flags in [BPF_NOEXIST, BPF_EXIST] {
        assert_eq!(
            aom_strict.update_inner(&0u32.to_le_bytes(), arr4.clone(), flags),
            Err(abi::EINVAL)
        );
    }
    assert_eq!(aom_strict.delete(&0u32.to_le_bytes()), Ok(()));
    assert!(aom_strict.lookup_inner(&0u32.to_le_bytes()).is_none());
    assert_eq!(aom_strict.delete(&0u32.to_le_bytes()), Err(abi::ENOENT));
    assert_eq!(aom_strict.delete(&2u32.to_le_bytes()), Err(abi::E2BIG));
    assert_eq!(aom_strict.next_key(None), Ok(0u32.to_le_bytes().to_vec()));
    assert_eq!(
        aom_strict.next_key(Some(&0u32.to_le_bytes())),
        Ok(1u32.to_le_bytes().to_vec())
    );
    let aom_flex =
        BpfMap::create_with_inner(make_attr(BPF_MAP_TYPE_ARRAY_OF_MAPS, 4, 4, 2, 0), &arr_tmpl)
            .unwrap();
    assert_eq!(
        aom_flex.update_inner(&0u32.to_le_bytes(), arr8, BPF_ANY),
        Err(abi::EINVAL)
    );
    let arr8 = BpfMap::create(make_attr(BPF_MAP_TYPE_ARRAY, 4, 8, 8, BPF_F_INNER_MAP)).unwrap();
    aom_flex
        .update_inner(&0u32.to_le_bytes(), arr8, BPF_ANY)
        .unwrap();
    assert_eq!(
        BpfMap::create_with_inner(make_attr(BPF_MAP_TYPE_ARRAY_OF_MAPS, 4, 4, 2, 0), &aom_flex,)
            .err(),
        Some(abi::EINVAL),
        "nested map-of-maps must be rejected"
    );

    // HASH_OF_MAPS: dummy template without BPF_F_INNER_MAP accepts varying max_entries.
    let h_tmpl = BpfMap::create(make_attr(BPF_MAP_TYPE_HASH, 4, 8, 128, 0)).unwrap();
    let h_real = BpfMap::create(make_attr(BPF_MAP_TYPE_HASH, 4, 8, 8, 0)).unwrap();
    h_real
        .update(&7u32.to_le_bytes(), &0x1234_5678u64.to_le_bytes(), BPF_ANY)
        .unwrap();
    let hom = BpfMap::create_with_inner(make_attr(BPF_MAP_TYPE_HASH_OF_MAPS, 4, 4, 4, 0), &h_tmpl)
        .unwrap();
    hom.update_inner(&1u32.to_le_bytes(), h_real, BPF_ANY)
        .unwrap();
    let out_map = new_map(BPF_MAP_TYPE_ARRAY, 4, 8, 4, 0).unwrap();

    // LSM file_open: probe_read_kernel(file->f_inode->i_sb->s_magic),
    // outer->inner map lookup, cgroup id, pid_tgid, comm, probe_read_kernel_str.
    let mut insns = Vec::new();
    // [fp-8]=inode, [fp-16]=sb, [fp-24]=s_magic
    insns.push(ldx_mem(BPF_DW, R3, R1, 0));
    insns.push(mov64_reg(R1, R10));
    insns.push(alu64_imm(BPF_ADD, R1, -8));
    insns.push(mov64_imm(R2, 8));
    insns.push(call(verifier::FUNC_PROBE_READ_KERNEL));
    insns.push(ldx_mem(BPF_DW, R3, R10, -8));
    insns.push(mov64_reg(R1, R10));
    insns.push(alu64_imm(BPF_ADD, R1, -16));
    insns.push(mov64_imm(R2, 8));
    insns.push(call(verifier::FUNC_PROBE_READ_KERNEL));
    insns.push(ldx_mem(BPF_DW, R3, R10, -16));
    insns.push(mov64_reg(R1, R10));
    insns.push(alu64_imm(BPF_ADD, R1, -24));
    insns.push(mov64_imm(R2, 8));
    insns.push(call(verifier::FUNC_PROBE_READ_KERNEL));
    // out[0] = s_magic
    insns.push(st_mem(BPF_W, R10, -28, 0));
    insns.extend_from_slice(&ld_map_fd(R1, 0));
    insns.push(mov64_reg(R2, R10));
    insns.push(alu64_imm(BPF_ADD, R2, -28));
    insns.push(call(verifier::FUNC_MAP_LOOKUP_ELEM));
    insns.push(jmp_imm(BPF_JEQ, R0, 0, 2));
    insns.push(ldx_mem(BPF_DW, R1, R10, -24));
    insns.push(stx_mem(BPF_DW, R0, R1, 0));
    // outer[1] -> inner[7] -> out[1]
    insns.push(st_mem(BPF_W, R10, -28, 1));
    insns.extend_from_slice(&ld_map_fd(R1, 1));
    insns.push(mov64_reg(R2, R10));
    insns.push(alu64_imm(BPF_ADD, R2, -28));
    insns.push(call(verifier::FUNC_MAP_LOOKUP_ELEM));
    insns.push(jmp_imm(BPF_JEQ, R0, 0, 15));
    insns.push(st_mem(BPF_W, R10, -32, 7));
    insns.push(mov64_reg(R1, R0));
    insns.push(mov64_reg(R2, R10));
    insns.push(alu64_imm(BPF_ADD, R2, -32));
    insns.push(call(verifier::FUNC_MAP_LOOKUP_ELEM));
    insns.push(jmp_imm(BPF_JEQ, R0, 0, 9));
    insns.push(ldx_mem(BPF_DW, R6, R0, 0));
    insns.push(st_mem(BPF_W, R10, -28, 1));
    insns.extend_from_slice(&ld_map_fd(R1, 0));
    insns.push(mov64_reg(R2, R10));
    insns.push(alu64_imm(BPF_ADD, R2, -28));
    insns.push(call(verifier::FUNC_MAP_LOOKUP_ELEM));
    insns.push(jmp_imm(BPF_JEQ, R0, 0, 1));
    insns.push(stx_mem(BPF_DW, R0, R6, 0));
    // Helpers: cgroup id, pid_tgid, comm, probe_read_kernel_str (-EFAULT)
    insns.push(call(verifier::FUNC_GET_CURRENT_CGROUP_ID));
    insns.push(mov64_reg(R6, R0));
    insns.push(st_mem(BPF_W, R10, -28, 2));
    insns.extend_from_slice(&ld_map_fd(R1, 0));
    insns.push(mov64_reg(R2, R10));
    insns.push(alu64_imm(BPF_ADD, R2, -28));
    insns.push(call(verifier::FUNC_MAP_LOOKUP_ELEM));
    insns.push(jmp_imm(BPF_JEQ, R0, 0, 1));
    insns.push(stx_mem(BPF_DW, R0, R6, 0));
    insns.push(call(verifier::FUNC_GET_CURRENT_PID_TGID));
    insns.push(mov64_reg(R1, R10));
    insns.push(alu64_imm(BPF_ADD, R1, -48));
    insns.push(mov64_imm(R2, 16));
    insns.push(call(verifier::FUNC_GET_CURRENT_COMM));
    insns.push(mov64_reg(R1, R10));
    insns.push(alu64_imm(BPF_ADD, R1, -64));
    insns.push(mov64_imm(R2, 16));
    insns.push(mov64_imm(R3, 0));
    insns.push(call(verifier::FUNC_PROBE_READ_KERNEL_STR));
    insns.push(mov64_reg(R6, R0));
    insns.push(st_mem(BPF_W, R10, -28, 3));
    insns.extend_from_slice(&ld_map_fd(R1, 0));
    insns.push(mov64_reg(R2, R10));
    insns.push(alu64_imm(BPF_ADD, R2, -28));
    insns.push(call(verifier::FUNC_MAP_LOOKUP_ELEM));
    insns.push(jmp_imm(BPF_JEQ, R0, 0, 1));
    insns.push(stx_mem(BPF_DW, R0, R6, 0));
    insns.push(mov64_imm(R0, 0));
    insns.push(exit());

    let p_obs = load(
        &insns,
        BPF_PROG_TYPE_LSM,
        BPF_LSM_MAC,
        &[out_map.clone(), hom],
    )
    .unwrap();
    let p_eperm = load(
        &[mov64_imm(R0, -abi::EPERM as i32), exit()],
        BPF_PROG_TYPE_LSM,
        BPF_LSM_MAC,
        &[],
    )
    .unwrap();
    let p_eacces = load(
        &[mov64_imm(R0, -abi::EACCES as i32), exit()],
        BPF_PROG_TYPE_LSM,
        BPF_LSM_MAC,
        &[],
    )
    .unwrap();

    let link = lsm::attach_file_open(p_obs.clone());
    assert_eq!(lsm::link_by_id(link.id).unwrap().id, link.id);
    assert_eq!(lsm::next_link_id(0), Some(link.id));
    vfs::open_abs("/dev/null", abi::O_RDONLY, 0).unwrap();
    let read_slot = |idx: u32| out_map.lookup(&idx.to_le_bytes()).unwrap().load(0, 8);
    assert_ne!(read_slot(0), 0, "lsm/file_open must observe s_magic");
    assert_eq!(read_slot(1), 0x1234_5678);
    assert_eq!(read_slot(2), cgfs::current_cgroup().id);
    assert_eq!(read_slot(3) as i64, -abi::EFAULT);

    assert_eq!(
        link.update(p_eperm.clone(), Some(&p_eacces)),
        Err(abi::EPERM)
    );
    link.update(p_eperm.clone(), Some(&p_obs)).unwrap();
    assert!(matches!(
        vfs::open_abs("/dev/null", abi::O_RDONLY, 0),
        Err(VfsError::NotPermitted)
    ));
    link.update(p_eacces, None).unwrap();
    assert!(matches!(
        vfs::open_abs("/dev/null", abi::O_RDONLY, 0),
        Err(VfsError::PermissionDenied)
    ));
    link.detach().unwrap();
    assert_eq!(link.detach(), Err(abi::ENOENT));
    vfs::open_abs("/dev/null", abi::O_RDONLY, 0).unwrap();

    // Dropping the last link handle detaches automatically.
    {
        let _scoped = lsm::attach_file_open(p_eperm.clone());
        assert!(matches!(
            vfs::open_abs("/dev/null", abi::O_RDONLY, 0),
            Err(VfsError::NotPermitted)
        ));
        let allow = load(
            &[mov64_imm(R0, 0), exit()],
            BPF_PROG_TYPE_LSM,
            BPF_LSM_MAC,
            &[],
        )
        .unwrap();
        let next = lsm::attach_file_open(allow);
        // Linux invoke_bpf_mod_ret stops on the first non-zero verdict.
        assert_eq!(lsm::file_open(1), Err(VfsError::NotPermitted));
        // If the first program returns 0, the following program runs.
        _scoped.update(p_obs, None).unwrap();
        assert_eq!(lsm::file_open(1), Ok(()));
        let deny_next = load(
            &[mov64_imm(R0, -abi::EACCES as i32), exit()],
            BPF_PROG_TYPE_LSM,
            BPF_LSM_MAC,
            &[],
        )
        .unwrap();
        next.update(deny_next, None).unwrap();
        assert_eq!(lsm::file_open(1), Err(VfsError::PermissionDenied));
        _scoped.update(p_eperm, None).unwrap();
        assert_eq!(lsm::file_open(1), Err(VfsError::NotPermitted));
    }
    vfs::open_abs("/dev/null", abi::O_RDONLY, 0).unwrap();
}

pub fn run() {
    test_array();
    test_hash();
    test_lpm();
    test_verifier_rejects();
    test_firewall();
    test_devices();
    test_interpreter_checks();
    test_cgroup_attach();
    test_hooks();
    test_lsm_and_btf();
    crate::kinfo!("bpf: self-test passed (maps, verifier, interpreter, cgroup attach, lsm/btf)");
}
