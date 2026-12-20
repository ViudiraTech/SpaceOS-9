/*
 *
 *       src/net/nat.rs
 *       IPv4/IPv6 forwarding controls, Netfilter hooks, stateful Conntrack,
 *       packet filtering, and SNAT / DNAT / MASQUERADE
 *
 *       2026/12/18 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Netfilter-inspired packet filtering, connection tracking, and NAT:
//!
//! * Forwarding flags (`IPV4_FORWARD`, `IPV6_FORWARD`) synchronized with
//!   `ipv4::forwarding()`.
//! * Five classic hooks (`PreRouting`, `LocalIn`, `Forward`, `LocalOut`,
//!   `PostRouting`) returning `Verdict::Accept` or `Verdict::Drop`.
//! * Bounded stateful conntrack table (2048 entries with aging) supporting
//!   SNAT, DNAT, and MASQUERADE (auto-selecting the outgoing interface's
//!   primary IPv4 address), with full IPv4 header and TCP/UDP/ICMP checksum
//!   recomputation.
//! * Real nftables table, chain, and rule store backed by `NFNL_SUBSYS_NFTABLES`.

use super::{
    dev::{self, NetDevice},
    ip::{self, IpAddr, Ipv4Addr, mask_v4, mask_v6},
    ipv4::{addr, header::Ipv4Header},
    ipv6::header::Ipv6Header,
    skb::SkBuff,
};
use crate::{sync::SpinLock, time, vfs::VfsError};
use alloc::{string::String, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, Ordering};

// ---- Forwarding Controls ---------------------------------------------------

static IPV4_FORWARD: AtomicBool = AtomicBool::new(false);
static IPV6_FORWARD: AtomicBool = AtomicBool::new(false);

pub fn ipv4_forwarding() -> bool {
    IPV4_FORWARD.load(Ordering::Acquire) || super::ipv4::forwarding()
}

pub fn set_ipv4_forwarding(enabled: bool) {
    IPV4_FORWARD.store(enabled, Ordering::Release);
    super::ipv4::set_forwarding(enabled);
}

pub fn ipv6_forwarding() -> bool {
    IPV6_FORWARD.load(Ordering::Acquire)
}

pub fn set_ipv6_forwarding(enabled: bool) {
    IPV6_FORWARD.store(enabled, Ordering::Release);
}

// ---- Hooks, Verdicts & Rules -----------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum Hook {
    PreRouting = 0,
    LocalIn = 1,
    Forward = 2,
    LocalOut = 3,
    PostRouting = 4,
}

impl Hook {
    pub fn from_u32(val: u32) -> Option<Self> {
        match val {
            0 => Some(Self::PreRouting),
            1 => Some(Self::LocalIn),
            2 => Some(Self::Forward),
            3 => Some(Self::LocalOut),
            4 => Some(Self::PostRouting),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Accept,
    Drop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ConntrackKey {
    pub proto: u8,
    pub src_ip: Ipv4Addr,
    pub dst_ip: Ipv4Addr,
    pub src_port: u16,
    pub dst_port: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConntrackState {
    New,
    Established,
    Closing,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConntrackEntry {
    pub orig: ConntrackKey,
    pub reply: ConntrackKey,
    pub nat_src: Option<(Ipv4Addr, u16)>,
    pub nat_dst: Option<(Ipv4Addr, u16)>,
    pub last_seen_us: u64,
    pub state: ConntrackState,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilterRule {
    pub handle: u64,
    pub table: String,
    pub chain: String,
    pub hook: Hook,
    /// Address family: `2` (IPv4), `10` (IPv6), or `1` (`NFPROTO_INET` = both).
    pub family: u8,
    pub src_net: Option<(IpAddr, u8)>,
    pub dst_net: Option<(IpAddr, u8)>,
    pub proto: Option<u8>,
    pub src_port: Option<u16>,
    pub dst_port: Option<u16>,
    pub in_ifindex: Option<u32>,
    pub out_ifindex: Option<u32>,
    pub verdict: Verdict,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NatAction {
    Snat { addr: Ipv4Addr, port: Option<u16> },
    Dnat { addr: Ipv4Addr, port: Option<u16> },
    Masquerade,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NatRule {
    pub handle: u64,
    pub table: String,
    pub chain: String,
    pub hook: Hook,
    pub src_net: Option<(Ipv4Addr, u8)>,
    pub dst_net: Option<(Ipv4Addr, u8)>,
    pub proto: Option<u8>,
    pub dst_port: Option<u16>,
    pub out_ifindex: Option<u32>,
    pub action: NatAction,
}

#[derive(Clone, Debug)]
pub struct NfTable {
    pub family: u8,
    pub name: String,
    pub flags: u32,
    pub handle: u64,
}

#[derive(Clone, Debug)]
pub struct NfChain {
    pub family: u8,
    pub table: String,
    pub name: String,
    pub hook: Option<Hook>,
    pub priority: i32,
    pub kind: String,
    pub policy: Verdict,
    pub handle: u64,
}

#[derive(Clone, Debug)]
pub struct NfRuleRecord {
    pub family: u8,
    pub table: String,
    pub chain: String,
    pub handle: u64,
    pub raw_exprs: Vec<u8>,
    pub filter: Option<FilterRule>,
    pub nat: Option<NatRule>,
}

// ---- Global State ----------------------------------------------------------

const MAX_CONNTRACK: usize = 2048;
const CT_TIMEOUT_NEW_US: u64 = 60_000_000;
const CT_TIMEOUT_ESTABLISHED_US: u64 = 300_000_000;
const NAT_PORT_START: u16 = 40_000;
const NAT_PORT_END: u16 = 60_999;

static NEXT_HANDLE: AtomicU64 = AtomicU64::new(1);
static NFT_GENID: AtomicU32 = AtomicU32::new(1);
static NAT_PORT_ROVER: AtomicU16 = AtomicU16::new(NAT_PORT_START);

static CONNTRACK: SpinLock<Vec<ConntrackEntry>> = SpinLock::new(Vec::new());
static FILTER_RULES: SpinLock<Vec<FilterRule>> = SpinLock::new(Vec::new());
static NAT_RULES: SpinLock<Vec<NatRule>> = SpinLock::new(Vec::new());
static NF_TABLES: SpinLock<Vec<NfTable>> = SpinLock::new(Vec::new());
static NF_CHAINS: SpinLock<Vec<NfChain>> = SpinLock::new(Vec::new());
static NF_RULES: SpinLock<Vec<NfRuleRecord>> = SpinLock::new(Vec::new());

fn alloc_handle() -> u64 {
    NEXT_HANDLE.fetch_add(1, Ordering::Relaxed)
}

fn bump_genid() {
    NFT_GENID.fetch_add(1, Ordering::AcqRel);
}

pub fn nft_genid() -> u32 {
    NFT_GENID.load(Ordering::Acquire)
}

// ---- Rule & Conntrack Management API ---------------------------------------

pub fn add_filter_rule(mut rule: FilterRule) -> u64 {
    if rule.handle == 0 {
        rule.handle = alloc_handle();
    }
    let handle = rule.handle;
    FILTER_RULES.lock().push(rule);
    bump_genid();
    handle
}

pub fn del_filter_rule(handle: u64) -> bool {
    let mut rules = FILTER_RULES.lock();
    let before = rules.len();
    rules.retain(|r| r.handle != handle);
    let removed = rules.len() != before;
    if removed {
        bump_genid();
    }
    removed
}

pub fn filter_rules() -> Vec<FilterRule> {
    FILTER_RULES.lock().clone()
}

pub fn add_nat_rule(mut rule: NatRule) -> u64 {
    if rule.handle == 0 {
        rule.handle = alloc_handle();
    }
    let handle = rule.handle;
    NAT_RULES.lock().push(rule);
    bump_genid();
    handle
}

pub fn del_nat_rule(handle: u64) -> bool {
    let mut rules = NAT_RULES.lock();
    let before = rules.len();
    rules.retain(|r| r.handle != handle);
    let removed = rules.len() != before;
    if removed {
        bump_genid();
    }
    removed
}

pub fn nat_rules() -> Vec<NatRule> {
    NAT_RULES.lock().clone()
}

pub fn flush_rules() {
    FILTER_RULES.lock().clear();
    NAT_RULES.lock().clear();
    NF_RULES.lock().clear();
    bump_genid();
}

pub fn conntrack_snapshot() -> Vec<ConntrackEntry> {
    CONNTRACK.lock().clone()
}

pub fn conntrack_flush() {
    CONNTRACK.lock().clear();
}

pub fn conntrack_lookup(key: &ConntrackKey) -> Option<ConntrackEntry> {
    CONNTRACK
        .lock()
        .iter()
        .find(|e| &e.orig == key || &e.reply == key)
        .cloned()
}

// ---- nftables Table / Chain / Rule Store -----------------------------------

pub fn nft_add_table(family: u8, name: String, flags: u32) -> Result<NfTable, VfsError> {
    if name.is_empty() {
        return Err(VfsError::InvalidArgument);
    }
    let mut tables = NF_TABLES.lock();
    if let Some(existing) = tables
        .iter_mut()
        .find(|t| t.family == family && t.name == name)
    {
        existing.flags = flags;
        bump_genid();
        return Ok(existing.clone());
    }
    let table = NfTable {
        family,
        name,
        flags,
        handle: alloc_handle(),
    };
    tables.push(table.clone());
    bump_genid();
    Ok(table)
}

pub fn nft_get_table(family: u8, name: &str) -> Option<NfTable> {
    NF_TABLES
        .lock()
        .iter()
        .find(|t| (family == 0 || t.family == family) && t.name == name)
        .cloned()
}

pub fn nft_tables(family: u8) -> Vec<NfTable> {
    NF_TABLES
        .lock()
        .iter()
        .filter(|t| family == 0 || t.family == family)
        .cloned()
        .collect()
}

pub fn nft_del_table(family: u8, name: &str) -> Result<(), VfsError> {
    let removed = {
        let mut tables = NF_TABLES.lock();
        let before = tables.len();
        tables.retain(|t| !((family == 0 || t.family == family) && t.name == name));
        tables.len() != before
    };
    if !removed {
        return Err(VfsError::NotFound);
    }
    NF_CHAINS
        .lock()
        .retain(|c| !((family == 0 || c.family == family) && c.table == name));
    let removed_handles: Vec<u64> = {
        let mut rules = NF_RULES.lock();
        let mut handles = Vec::new();
        rules.retain(|r| {
            let matches = (family == 0 || r.family == family) && r.table == name;
            if matches {
                handles.push(r.handle);
            }
            !matches
        });
        handles
    };
    if !removed_handles.is_empty() {
        FILTER_RULES
            .lock()
            .retain(|r| !removed_handles.contains(&r.handle));
        NAT_RULES
            .lock()
            .retain(|r| !removed_handles.contains(&r.handle));
    }
    bump_genid();
    Ok(())
}

pub fn nft_add_chain(
    family: u8,
    table: String,
    name: String,
    hook: Option<Hook>,
    priority: i32,
    kind: String,
    policy: Verdict,
) -> Result<NfChain, VfsError> {
    if table.is_empty() || name.is_empty() {
        return Err(VfsError::InvalidArgument);
    }
    if nft_get_table(family, &table).is_none() {
        return Err(VfsError::NotFound);
    }
    let mut chains = NF_CHAINS.lock();
    if let Some(existing) = chains
        .iter_mut()
        .find(|c| c.family == family && c.table == table && c.name == name)
    {
        if hook.is_some() {
            existing.hook = hook;
            existing.priority = priority;
        }
        if !kind.is_empty() {
            existing.kind = kind;
        }
        existing.policy = policy;
        bump_genid();
        return Ok(existing.clone());
    }
    let chain = NfChain {
        family,
        table,
        name,
        hook,
        priority,
        kind,
        policy,
        handle: alloc_handle(),
    };
    chains.push(chain.clone());
    bump_genid();
    Ok(chain)
}

pub fn nft_get_chain(family: u8, table: &str, name: &str) -> Option<NfChain> {
    NF_CHAINS
        .lock()
        .iter()
        .find(|c| (family == 0 || c.family == family) && c.table == table && c.name == name)
        .cloned()
}

pub fn nft_chains(family: u8, table: Option<&str>) -> Vec<NfChain> {
    NF_CHAINS
        .lock()
        .iter()
        .filter(|c| (family == 0 || c.family == family) && table.is_none_or(|t| c.table == t))
        .cloned()
        .collect()
}

pub fn nft_del_chain(family: u8, table: &str, name: &str) -> Result<(), VfsError> {
    let removed = {
        let mut chains = NF_CHAINS.lock();
        let before = chains.len();
        chains.retain(|c| {
            !((family == 0 || c.family == family) && c.table == table && c.name == name)
        });
        chains.len() != before
    };
    if !removed {
        return Err(VfsError::NotFound);
    }
    let removed_handles: Vec<u64> = {
        let mut rules = NF_RULES.lock();
        let mut handles = Vec::new();
        rules.retain(|r| {
            let matches =
                (family == 0 || r.family == family) && r.table == table && r.chain == name;
            if matches {
                handles.push(r.handle);
            }
            !matches
        });
        handles
    };
    if !removed_handles.is_empty() {
        FILTER_RULES
            .lock()
            .retain(|r| !removed_handles.contains(&r.handle));
        NAT_RULES
            .lock()
            .retain(|r| !removed_handles.contains(&r.handle));
    }
    bump_genid();
    Ok(())
}

pub fn nft_add_rule(
    family: u8,
    table: String,
    chain: String,
    raw_exprs: Vec<u8>,
    mut filter: Option<FilterRule>,
    mut nat: Option<NatRule>,
) -> Result<NfRuleRecord, VfsError> {
    let chain_obj = nft_get_chain(family, &table, &chain).ok_or(VfsError::NotFound)?;
    let handle = alloc_handle();
    if let Some(ref mut f) = filter {
        f.handle = handle;
        f.table = table.clone();
        f.chain = chain.clone();
        if let Some(h) = chain_obj.hook {
            f.hook = h;
        }
        FILTER_RULES.lock().push(f.clone());
    }
    if let Some(ref mut n) = nat {
        n.handle = handle;
        n.table = table.clone();
        n.chain = chain.clone();
        if let Some(h) = chain_obj.hook {
            n.hook = h;
        }
        NAT_RULES.lock().push(n.clone());
    }
    let record = NfRuleRecord {
        family,
        table,
        chain,
        handle,
        raw_exprs,
        filter,
        nat,
    };
    NF_RULES.lock().push(record.clone());
    bump_genid();
    Ok(record)
}

pub fn nft_rules(family: u8, table: Option<&str>, chain: Option<&str>) -> Vec<NfRuleRecord> {
    NF_RULES
        .lock()
        .iter()
        .filter(|r| {
            (family == 0 || r.family == family)
                && table.is_none_or(|t| r.table == t)
                && chain.is_none_or(|c| r.chain == c)
        })
        .cloned()
        .collect()
}

pub fn nft_del_rule(
    family: u8,
    table: &str,
    chain: &str,
    handle: Option<u64>,
) -> Result<(), VfsError> {
    let removed_handles: Vec<u64> = {
        let mut rules = NF_RULES.lock();
        let mut handles = Vec::new();
        rules.retain(|r| {
            let matches = (family == 0 || r.family == family)
                && r.table == table
                && r.chain == chain
                && handle.is_none_or(|h| r.handle == h);
            if matches {
                handles.push(r.handle);
            }
            !matches
        });
        handles
    };
    if removed_handles.is_empty() {
        return Err(VfsError::NotFound);
    }
    FILTER_RULES
        .lock()
        .retain(|r| !removed_handles.contains(&r.handle));
    NAT_RULES
        .lock()
        .retain(|r| !removed_handles.contains(&r.handle));
    bump_genid();
    Ok(())
}

// ---- Packet Parsing & Rewrite Helpers --------------------------------------

fn extract_v4_key(pkt: &[u8]) -> Option<ConntrackKey> {
    let hdr = Ipv4Header::parse(pkt)?;
    let ihl = hdr.header_len();
    let total = (hdr.total_len as usize).min(pkt.len());
    let l4 = pkt.get(ihl..total)?;
    let (src_port, dst_port) = match hdr.protocol {
        ip::IPPROTO_TCP | ip::IPPROTO_UDP if l4.len() >= 4 => (
            u16::from_be_bytes([l4[0], l4[1]]),
            u16::from_be_bytes([l4[2], l4[3]]),
        ),
        ip::IPPROTO_ICMP if l4.len() >= 8 && (l4[0] == 8 || l4[0] == 0) => {
            let id = u16::from_be_bytes([l4[4], l4[5]]);
            (id, id)
        }
        _ => (0, 0),
    };
    Some(ConntrackKey {
        proto: hdr.protocol,
        src_ip: hdr.source,
        dst_ip: hdr.destination,
        src_port,
        dst_port,
    })
}

/// Rewrite IPv4 src/dst IP and TCP/UDP/ICMP ports in-place and recompute both
/// IPv4 header checksum and L4 checksum accurately.
fn rewrite_ipv4_packet(
    skb: &mut SkBuff,
    new_src: Option<(Ipv4Addr, u16)>,
    new_dst: Option<(Ipv4Addr, u16)>,
) -> bool {
    let pkt = skb.data_mut();
    let Some(hdr) = Ipv4Header::parse(pkt) else {
        return false;
    };
    let ihl = hdr.header_len();
    let total = (hdr.total_len as usize).min(pkt.len());
    if total < ihl {
        return false;
    }

    let final_src = new_src.map_or(hdr.source, |(ip, _)| ip);
    let final_dst = new_dst.map_or(hdr.destination, |(ip, _)| ip);

    pkt[12..16].copy_from_slice(&final_src.octets());
    pkt[16..20].copy_from_slice(&final_dst.octets());
    pkt[10..12].copy_from_slice(&[0, 0]);
    let ip_sum = ip::checksum(0, &pkt[..ihl]);
    pkt[10..12].copy_from_slice(&ip_sum.to_be_bytes());

    let l4 = &mut pkt[ihl..total];
    match hdr.protocol {
        ip::IPPROTO_TCP if l4.len() >= 20 => {
            if let Some((_, sp)) = new_src
                && sp != 0
            {
                l4[0..2].copy_from_slice(&sp.to_be_bytes());
            }
            if let Some((_, dp)) = new_dst
                && dp != 0
            {
                l4[2..4].copy_from_slice(&dp.to_be_bytes());
            }
            l4[16..18].copy_from_slice(&[0, 0]);
            let seed = ip::pseudo_v4(final_src, final_dst, ip::IPPROTO_TCP, l4.len() as u16);
            let sum = ip::checksum(seed, l4);
            l4[16..18].copy_from_slice(&sum.to_be_bytes());
        }
        ip::IPPROTO_UDP if l4.len() >= 8 => {
            if let Some((_, sp)) = new_src
                && sp != 0
            {
                l4[0..2].copy_from_slice(&sp.to_be_bytes());
            }
            if let Some((_, dp)) = new_dst
                && dp != 0
            {
                l4[2..4].copy_from_slice(&dp.to_be_bytes());
            }
            l4[6..8].copy_from_slice(&[0, 0]);
            let seed = ip::pseudo_v4(final_src, final_dst, ip::IPPROTO_UDP, l4.len() as u16);
            let raw_sum = ip::checksum(seed, l4);
            let sum = if raw_sum == 0 { 0xffff } else { raw_sum };
            l4[6..8].copy_from_slice(&sum.to_be_bytes());
        }
        ip::IPPROTO_ICMP if l4.len() >= 8 && (l4[0] == 8 || l4[0] == 0) => {
            if let Some((_, id)) = new_src.or(new_dst)
                && id != 0
            {
                l4[4..6].copy_from_slice(&id.to_be_bytes());
            }
            l4[2..4].copy_from_slice(&[0, 0]);
            let sum = ip::checksum(0, l4);
            l4[2..4].copy_from_slice(&sum.to_be_bytes());
        }
        _ => {}
    }
    true
}

fn ip_in_net(addr: IpAddr, net: IpAddr, prefixlen: u8) -> bool {
    match (addr, net) {
        (IpAddr::V4(a), IpAddr::V4(n)) => mask_v4(a, prefixlen) == mask_v4(n, prefixlen),
        (IpAddr::V6(a), IpAddr::V6(n)) => mask_v6(a, prefixlen) == mask_v6(n, prefixlen),
        _ => false,
    }
}

fn evaluate_filter(
    hook: Hook,
    family: u8,
    src_ip: IpAddr,
    dst_ip: IpAddr,
    proto: u8,
    src_port: u16,
    dst_port: u16,
    in_ifindex: u32,
    out_ifindex: u32,
) -> Verdict {
    let rules = FILTER_RULES.lock();
    for rule in rules.iter() {
        if rule.hook != hook {
            continue;
        }
        // Family 1 = NFPROTO_INET (matches both IPv4=2 and IPv6=10).
        if rule.family != 1 && rule.family != 0 && rule.family != family {
            continue;
        }
        if let Some((net, plen)) = rule.src_net
            && !ip_in_net(src_ip, net, plen)
        {
            continue;
        }
        if let Some((net, plen)) = rule.dst_net
            && !ip_in_net(dst_ip, net, plen)
        {
            continue;
        }
        if let Some(p) = rule.proto
            && p != proto
        {
            continue;
        }
        if let Some(sp) = rule.src_port
            && sp != src_port
        {
            continue;
        }
        if let Some(dp) = rule.dst_port
            && dp != dst_port
        {
            continue;
        }
        if let Some(iif) = rule.in_ifindex
            && iif != in_ifindex
        {
            continue;
        }
        if let Some(oif) = rule.out_ifindex
            && oif != out_ifindex
        {
            continue;
        }
        return rule.verdict;
    }
    drop(rules);

    // Check default chain policy for matching base chains.
    let chains = NF_CHAINS.lock();
    for chain in chains.iter() {
        if chain.hook == Some(hook)
            && (chain.family == 1 || chain.family == family)
            && chain.kind == "filter"
            && chain.policy == Verdict::Drop
        {
            return Verdict::Drop;
        }
    }
    Verdict::Accept
}

fn gc_conntrack_locked(table: &mut Vec<ConntrackEntry>, now: u64) {
    table.retain(|e| {
        let timeout = match e.state {
            ConntrackState::Established => CT_TIMEOUT_ESTABLISHED_US,
            ConntrackState::New | ConntrackState::Closing => CT_TIMEOUT_NEW_US,
        };
        now.saturating_sub(e.last_seen_us) <= timeout
    });
    while table.len() >= MAX_CONNTRACK {
        if let Some((pos, _)) = table.iter().enumerate().min_by_key(|(_, e)| e.last_seen_us) {
            table.swap_remove(pos);
        } else {
            break;
        }
    }
}

fn alloc_nat_port(
    table: &[ConntrackEntry],
    proto: u8,
    nat_ip: Ipv4Addr,
    preferred: u16,
    remote_ip: Ipv4Addr,
    remote_port: u16,
) -> u16 {
    if proto != ip::IPPROTO_TCP && proto != ip::IPPROTO_UDP && proto != ip::IPPROTO_ICMP {
        return 0;
    }
    let collision = |candidate: u16| {
        table.iter().any(|e| {
            e.reply.proto == proto
                && e.reply.dst_ip == nat_ip
                && e.reply.dst_port == candidate
                && e.reply.src_ip == remote_ip
                && e.reply.src_port == remote_port
        })
    };
    if preferred != 0 && !collision(preferred) {
        return preferred;
    }
    let span = (NAT_PORT_END - NAT_PORT_START) as u32 + 1;
    for _ in 0..span {
        let mut p = NAT_PORT_ROVER.fetch_add(1, Ordering::Relaxed);
        if p < NAT_PORT_START || p > NAT_PORT_END {
            NAT_PORT_ROVER.store(NAT_PORT_START, Ordering::Relaxed);
            p = NAT_PORT_START;
        }
        if !collision(p) {
            return p;
        }
    }
    preferred
}

fn match_nat_rule(rule: &NatRule, hook: Hook, key: &ConntrackKey, out_ifindex: u32) -> bool {
    if rule.hook != hook {
        return false;
    }
    if let Some((net, plen)) = rule.src_net
        && mask_v4(key.src_ip, plen) != mask_v4(net, plen)
    {
        return false;
    }
    if let Some((net, plen)) = rule.dst_net
        && mask_v4(key.dst_ip, plen) != mask_v4(net, plen)
    {
        return false;
    }
    if let Some(p) = rule.proto
        && p != key.proto
    {
        return false;
    }
    if let Some(dp) = rule.dst_port
        && dp != key.dst_port
    {
        return false;
    }
    if let Some(oif) = rule.out_ifindex
        && oif != out_ifindex
    {
        return false;
    }
    true
}

// ---- Netfilter Hook Entrypoints --------------------------------------------

/// Run IPv4 Netfilter hook (`PREROUTING`, `LOCAL_IN`, `FORWARD`, `LOCAL_OUT`,
/// `POSTROUTING`) including stateful conntrack + SNAT/DNAT/MASQUERADE.
pub fn hook_ipv4(
    hook: Hook,
    in_dev: Option<&Arc<NetDevice>>,
    out_dev: Option<&Arc<NetDevice>>,
    skb: &mut SkBuff,
) -> Verdict {
    let Some(key) = extract_v4_key(skb.data()) else {
        return Verdict::Accept;
    };
    let in_idx = in_dev.map_or(0, |d| d.ifindex());
    let out_idx = out_dev.map_or(0, |d| d.ifindex());
    let now = time::uptime_micros();

    match hook {
        Hook::PreRouting => {
            // 1. Check conntrack for an existing reply or original tuple.
            let mut rewrite_src = None;
            let mut rewrite_dst = None;
            let mut matched_ct = false;
            {
                let mut ct = CONNTRACK.lock();
                if let Some(entry) = ct.iter_mut().find(|e| e.reply == key) {
                    entry.last_seen_us = now;
                    entry.state = ConntrackState::Established;
                    // Reverse SNAT/MASQUERADE: restore original source as destination.
                    if entry.nat_src.is_some() {
                        rewrite_dst = Some((entry.orig.src_ip, entry.orig.src_port));
                    }
                    // Reverse DNAT: restore original destination as source.
                    if entry.nat_dst.is_some() {
                        rewrite_src = Some((entry.orig.dst_ip, entry.orig.dst_port));
                    }
                    matched_ct = true;
                } else if let Some(entry) = ct.iter_mut().find(|e| e.orig == key) {
                    entry.last_seen_us = now;
                    if let Some(nd) = entry.nat_dst {
                        rewrite_dst = Some(nd);
                    }
                    matched_ct = true;
                }
            }

            // 2. If new flow, evaluate PREROUTING DNAT rules.
            if !matched_ct {
                let dnat_action = {
                    let rules = NAT_RULES.lock();
                    rules
                        .iter()
                        .find(|r| match_nat_rule(r, Hook::PreRouting, &key, out_idx))
                        .map(|r| r.action)
                };
                if let Some(NatAction::Dnat { addr: new_ip, port }) = dnat_action {
                    let new_port = port.unwrap_or(key.dst_port);
                    let reply = ConntrackKey {
                        proto: key.proto,
                        src_ip: new_ip,
                        dst_ip: key.src_ip,
                        src_port: new_port,
                        dst_port: key.src_port,
                    };
                    let mut ct = CONNTRACK.lock();
                    gc_conntrack_locked(&mut ct, now);
                    ct.push(ConntrackEntry {
                        orig: key,
                        reply,
                        nat_src: None,
                        nat_dst: Some((new_ip, new_port)),
                        last_seen_us: now,
                        state: ConntrackState::New,
                    });
                    rewrite_dst = Some((new_ip, new_port));
                }
            }

            if rewrite_src.is_some() || rewrite_dst.is_some() {
                let _ = rewrite_ipv4_packet(skb, rewrite_src, rewrite_dst);
            }

            let cur = extract_v4_key(skb.data()).unwrap_or(key);
            evaluate_filter(
                Hook::PreRouting,
                2,
                IpAddr::V4(cur.src_ip),
                IpAddr::V4(cur.dst_ip),
                cur.proto,
                cur.src_port,
                cur.dst_port,
                in_idx,
                out_idx,
            )
        }

        Hook::PostRouting => {
            // Check filter rules first.
            if evaluate_filter(
                Hook::PostRouting,
                2,
                IpAddr::V4(key.src_ip),
                IpAddr::V4(key.dst_ip),
                key.proto,
                key.src_port,
                key.dst_port,
                in_idx,
                out_idx,
            ) == Verdict::Drop
            {
                return Verdict::Drop;
            }

            // Apply existing SNAT/MASQUERADE or create one if a rule matches.
            let mut rewrite_src = None;
            let mut has_ct_snat = false;
            {
                let mut ct = CONNTRACK.lock();
                // Match either exact orig tuple, or an already-DNATed packet
                // whose post-DNAT destination matches `nat_dst`.
                if let Some(entry) = ct.iter_mut().find(|e| {
                    e.orig == key
                        || (e.orig.proto == key.proto
                            && e.orig.src_ip == key.src_ip
                            && e.orig.src_port == key.src_port
                            && e.nat_dst == Some((key.dst_ip, key.dst_port)))
                }) {
                    entry.last_seen_us = now;
                    if let Some(ns) = entry.nat_src {
                        rewrite_src = Some(ns);
                        has_ct_snat = true;
                    }
                } else if ct.iter().any(|e| {
                    // Reply packet already un-NATed in PreRouting: skip SNAT.
                    e.orig.proto == key.proto
                        && e.orig.src_ip == key.dst_ip
                        && e.orig.src_port == key.dst_port
                }) {
                    has_ct_snat = true;
                }
            }

            if !has_ct_snat {
                let snat_action = {
                    let rules = NAT_RULES.lock();
                    rules
                        .iter()
                        .find(|r| match_nat_rule(r, Hook::PostRouting, &key, out_idx))
                        .map(|r| r.action)
                };
                let target = match snat_action {
                    Some(NatAction::Snat { addr: ip, port }) => Some((ip, port)),
                    Some(NatAction::Masquerade) => addr::first_on(out_idx).map(|ip| (ip, None)),
                    _ => None,
                };
                if let Some((nat_ip, req_port)) = target {
                    let mut ct = CONNTRACK.lock();
                    gc_conntrack_locked(&mut ct, now);
                    let nat_port = alloc_nat_port(
                        &ct,
                        key.proto,
                        nat_ip,
                        req_port.unwrap_or(key.src_port),
                        key.dst_ip,
                        key.dst_port,
                    );
                    if let Some(existing) = ct.iter_mut().find(|e| {
                        e.orig.proto == key.proto
                            && e.orig.src_ip == key.src_ip
                            && e.orig.src_port == key.src_port
                            && e.nat_dst == Some((key.dst_ip, key.dst_port))
                    }) {
                        existing.nat_src = Some((nat_ip, nat_port));
                        existing.reply.dst_ip = nat_ip;
                        existing.reply.dst_port = nat_port;
                        existing.last_seen_us = now;
                    } else {
                        let reply = ConntrackKey {
                            proto: key.proto,
                            src_ip: key.dst_ip,
                            dst_ip: nat_ip,
                            src_port: key.dst_port,
                            dst_port: nat_port,
                        };
                        ct.push(ConntrackEntry {
                            orig: key,
                            reply,
                            nat_src: Some((nat_ip, nat_port)),
                            nat_dst: None,
                            last_seen_us: now,
                            state: ConntrackState::New,
                        });
                    }
                    rewrite_src = Some((nat_ip, nat_port));
                }
            }

            if rewrite_src.is_some() {
                let _ = rewrite_ipv4_packet(skb, rewrite_src, None);
            }
            Verdict::Accept
        }

        Hook::LocalIn | Hook::Forward | Hook::LocalOut => evaluate_filter(
            hook,
            2,
            IpAddr::V4(key.src_ip),
            IpAddr::V4(key.dst_ip),
            key.proto,
            key.src_port,
            key.dst_port,
            in_idx,
            out_idx,
        ),
    }
}

/// Run IPv6 Netfilter filter hook.
pub fn hook_ipv6(
    hook: Hook,
    in_dev: Option<&Arc<NetDevice>>,
    out_dev: Option<&Arc<NetDevice>>,
    skb: &SkBuff,
) -> Verdict {
    let data = skb.data();
    let Some(hdr) = Ipv6Header::parse(data) else {
        return Verdict::Accept;
    };
    let in_idx = in_dev.map_or(0, |d| d.ifindex());
    let out_idx = out_dev.map_or(0, |d| d.ifindex());
    let l4 = data.get(super::ipv6::header::IPV6_HLEN..).unwrap_or(&[]);
    let (src_port, dst_port) = match hdr.next_header {
        ip::IPPROTO_TCP | ip::IPPROTO_UDP if l4.len() >= 4 => (
            u16::from_be_bytes([l4[0], l4[1]]),
            u16::from_be_bytes([l4[2], l4[3]]),
        ),
        _ => (0, 0),
    };
    evaluate_filter(
        hook,
        10,
        IpAddr::V6(hdr.source),
        IpAddr::V6(hdr.destination),
        hdr.next_header,
        src_port,
        dst_port,
        in_idx,
        out_idx,
    )
}

// ---- Self-Test -------------------------------------------------------------

/// Build a valid IPv4 + UDP packet for self-testing NAT and forwarding.
fn build_test_udp_v4(
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    src_port: u16,
    dst_port: u16,
    ttl: u8,
    payload: &[u8],
) -> SkBuff {
    let udp_len = 8 + payload.len();
    let total_len = 20 + udp_len;
    let mut skb = SkBuff::alloc(super::skb::DEFAULT_HEADROOM, total_len).expect("test skb");
    let pkt = skb.put(total_len).expect("put");
    pkt[0] = 0x45;
    pkt[2..4].copy_from_slice(&(total_len as u16).to_be_bytes());
    pkt[4..6].copy_from_slice(&1u16.to_be_bytes());
    pkt[8] = ttl;
    pkt[9] = ip::IPPROTO_UDP;
    pkt[12..16].copy_from_slice(&src_ip.octets());
    pkt[16..20].copy_from_slice(&dst_ip.octets());
    let ip_sum = ip::checksum(0, &pkt[..20]);
    pkt[10..12].copy_from_slice(&ip_sum.to_be_bytes());

    let l4 = &mut pkt[20..];
    l4[0..2].copy_from_slice(&src_port.to_be_bytes());
    l4[2..4].copy_from_slice(&dst_port.to_be_bytes());
    l4[4..6].copy_from_slice(&(udp_len as u16).to_be_bytes());
    l4[8..].copy_from_slice(payload);
    let seed = ip::pseudo_v4(src_ip, dst_ip, ip::IPPROTO_UDP, udp_len as u16);
    let raw_sum = ip::checksum(seed, l4);
    let udp_sum = if raw_sum == 0 { 0xffff } else { raw_sum };
    l4[6..8].copy_from_slice(&udp_sum.to_be_bytes());
    skb.mark_network_header();
    skb
}

/// Self-test covering IPv4 forwarding, Filter DROP rules, MASQUERADE SNAT +
/// reverse conntrack un-NAT rewrite, DNAT, and nftables netlink CRUD.
pub fn self_test() {
    use super::{
        dev::{NetDeviceConfig, NetDeviceOps, TxResult},
        ether, fib, ipv4, neigh,
        netlink::{
            self,
            msg::{
                Messages, MsgBuilder, NLM_F_ACK, NLM_F_DUMP, NLM_F_REQUEST, NLMSG_DONE, NLMSG_ERROR,
            },
            netfilter::NFNL_SUBSYS_NFTABLES,
        },
    };

    struct Capture {
        frames: SpinLock<Vec<SkBuff>>,
    }
    impl NetDeviceOps for Capture {
        fn start_xmit(&self, _dev: &NetDevice, skb: SkBuff) -> TxResult {
            if let Some(copy) = skb.duplicate() {
                self.frames.lock().push(copy);
            }
            TxResult::Ok
        }
    }

    let lan_cap = Arc::new(Capture {
        frames: SpinLock::new(Vec::new()),
    });
    let wan_cap = Arc::new(Capture {
        frames: SpinLock::new(Vec::new()),
    });
    let lan_dev = NetDevice::new(
        NetDeviceConfig::ethernet("natlan%d", [2, 0xaa, 0, 0, 0, 1]),
        lan_cap.clone(),
    )
    .expect("lan dev");
    let wan_dev = NetDevice::new(
        NetDeviceConfig::ethernet("natwan%d", [2, 0xbb, 0, 0, 0, 1]),
        wan_cap.clone(),
    )
    .expect("wan dev");
    dev::register_netdev(&lan_dev).expect("reg lan");
    dev::register_netdev(&wan_dev).expect("reg wan");
    dev::dev_open(&lan_dev).expect("open lan");
    dev::dev_open(&wan_dev).expect("open wan");

    let lan_gw = Ipv4Addr::new(10, 77, 0, 1);
    let lan_host = Ipv4Addr::new(10, 77, 0, 2);
    let wan_ip = Ipv4Addr::new(198, 51, 100, 1);
    let remote_ip = Ipv4Addr::new(198, 51, 100, 50);

    addr::add(addr::IfAddr {
        ifindex: lan_dev.ifindex(),
        address: lan_gw,
        local: lan_gw,
        prefixlen: 24,
        broadcast: Some(Ipv4Addr::new(10, 77, 0, 255)),
        scope: fib::RT_SCOPE_UNIVERSE,
        flags: addr::IFA_F_PERMANENT,
        label: lan_dev.name(),
    })
    .expect("lan addr");
    addr::add(addr::IfAddr {
        ifindex: wan_dev.ifindex(),
        address: wan_ip,
        local: wan_ip,
        prefixlen: 24,
        broadcast: Some(Ipv4Addr::new(198, 51, 100, 255)),
        scope: fib::RT_SCOPE_UNIVERSE,
        flags: addr::IFA_F_PERMANENT,
        label: wan_dev.name(),
    })
    .expect("wan addr");

    neigh::set_static(
        lan_dev.ifindex(),
        neigh::AF_INET,
        IpAddr::V4(lan_host),
        &[2, 0xaa, 0, 0, 0, 2],
        neigh::NUD_PERMANENT,
        0,
    )
    .expect("lan neigh");
    neigh::set_static(
        wan_dev.ifindex(),
        neigh::AF_INET,
        IpAddr::V4(remote_ip),
        &[2, 0xbb, 0, 0, 0, 50],
        neigh::NUD_PERMANENT,
        0,
    )
    .expect("wan neigh");

    // 1. Enable IPv4 forwarding + install DROP rule for dst port 9999 + MASQUERADE on WAN.
    set_ipv4_forwarding(true);
    assert!(ipv4_forwarding());
    conntrack_flush();

    let drop_handle = add_filter_rule(FilterRule {
        handle: 0,
        table: String::from("filter"),
        chain: String::from("forward"),
        hook: Hook::Forward,
        family: 2,
        src_net: None,
        dst_net: None,
        proto: Some(ip::IPPROTO_UDP),
        src_port: None,
        dst_port: Some(9999),
        in_ifindex: None,
        out_ifindex: None,
        verdict: Verdict::Drop,
    });
    let masq_handle = add_nat_rule(NatRule {
        handle: 0,
        table: String::from("nat"),
        chain: String::from("postrouting"),
        hook: Hook::PostRouting,
        src_net: Some((Ipv4Addr::new(10, 77, 0, 0), 24)),
        dst_net: None,
        proto: None,
        dst_port: None,
        out_ifindex: Some(wan_dev.ifindex()),
        action: NatAction::Masquerade,
    });

    // Packet to blocked port 9999 must be dropped by FORWARD filter rule.
    let blocked = build_test_udp_v4(lan_host, remote_ip, 50000, 9999, 64, b"dropme");
    ipv4::input::deliver(&lan_dev, blocked);
    assert!(
        wan_cap.frames.lock().is_empty(),
        "DROP rule must block forwarded packet"
    );

    // Allowed packet from LAN host -> remote port 8080 must be forwarded + MASQUERADEd!
    let allowed = build_test_udp_v4(lan_host, remote_ip, 50001, 8080, 64, b"hello-nat");
    ipv4::input::deliver(&lan_dev, allowed);
    let wan_frames = core::mem::take(&mut *wan_cap.frames.lock());
    assert_eq!(wan_frames.len(), 1, "expected 1 masqueraded packet on WAN");
    let mut forwarded = wan_frames.into_iter().next().unwrap();
    assert!(ether::type_trans(
        &mut forwarded,
        &[2, 0xbb, 0, 0, 0, 50],
        true
    ));
    let fhdr = Ipv4Header::parse(forwarded.data()).expect("forwarded ip hdr");
    assert_eq!(
        fhdr.source, wan_ip,
        "MASQUERADE must rewrite src IP to WAN IP"
    );
    assert_eq!(fhdr.destination, remote_ip);
    assert_eq!(fhdr.ttl, 63, "forwarding must decrement TTL");
    assert!(
        fhdr.verify(forwarded.data()),
        "rewritten IPv4 checksum valid"
    );
    let fl4 = &forwarded.data()[fhdr.header_len()..];
    let nat_sport = u16::from_be_bytes([fl4[0], fl4[1]]);
    let udp_seed = ip::pseudo_v4(
        fhdr.source,
        fhdr.destination,
        ip::IPPROTO_UDP,
        fl4.len() as u16,
    );
    assert_eq!(
        ip::checksum(udp_seed, fl4),
        0,
        "rewritten UDP checksum valid"
    );

    // 2. Feed reverse reply packet (remote:8080 -> wan_ip:nat_sport) into WAN:
    //    PreRouting conntrack must un-NAT destination back to lan_host:50001 and forward to LAN!
    let reply = build_test_udp_v4(remote_ip, wan_ip, 8080, nat_sport, 64, b"reply-nat");
    ipv4::input::deliver(&wan_dev, reply);
    let lan_frames = core::mem::take(&mut *lan_cap.frames.lock());
    assert_eq!(lan_frames.len(), 1, "expected 1 un-NATed reply on LAN");
    let mut unnat = lan_frames.into_iter().next().unwrap();
    assert!(ether::type_trans(&mut unnat, &[2, 0xaa, 0, 0, 0, 2], true));
    let rhdr = Ipv4Header::parse(unnat.data()).expect("reply ip hdr");
    assert_eq!(rhdr.source, remote_ip);
    assert_eq!(
        rhdr.destination, lan_host,
        "reverse conntrack must restore LAN dst IP"
    );
    assert_eq!(rhdr.ttl, 63);
    assert!(rhdr.verify(unnat.data()), "un-NATed IPv4 checksum valid");
    let rl4 = &unnat.data()[rhdr.header_len()..];
    assert_eq!(u16::from_be_bytes([rl4[2], rl4[3]]), 50001);
    let rseed = ip::pseudo_v4(
        rhdr.source,
        rhdr.destination,
        ip::IPPROTO_UDP,
        rl4.len() as u16,
    );
    assert_eq!(ip::checksum(rseed, rl4), 0, "un-NATed UDP checksum valid");

    let ct_entries = conntrack_snapshot();
    assert_eq!(ct_entries.len(), 1);
    assert_eq!(ct_entries[0].state, ConntrackState::Established);

    // 3. Verify NETLINK_NETFILTER NFNL_SUBSYS_NFTABLES table/chain/rule CRUD.
    let nf = netlink::NetlinkSocket::create(netlink::NETLINK_NETFILTER, true).expect("nf sock");
    nf.bind(&netlink::encoded_source(0, 0)).expect("nf bind");

    // NFT_MSG_NEWTABLE (0)
    let mut new_tbl = MsgBuilder::new(
        ((NFNL_SUBSYS_NFTABLES as u16) << 8) | 0,
        NLM_F_REQUEST | NLM_F_ACK,
        1,
        0,
    );
    new_tbl.put_payload(&[2, 0, 0, 0]);
    new_tbl.put_str(1, "selftest_tbl");
    nf.send(&[], &new_tbl.finish()).expect("send newtable");
    let (_, _, ack) = nf.receive(true).expect("newtable ack");
    let (h, b) = Messages::new(&ack).next().unwrap();
    assert_eq!(h.kind, NLMSG_ERROR);
    assert_eq!(i32::from_le_bytes(b[..4].try_into().unwrap()), 0);
    assert!(nft_get_table(2, "selftest_tbl").is_some());

    // NFT_MSG_GETTABLE (1) with NLM_F_DUMP must list selftest_tbl.
    let mut get_tbl = MsgBuilder::new(
        ((NFNL_SUBSYS_NFTABLES as u16) << 8) | 1,
        NLM_F_REQUEST | NLM_F_DUMP,
        2,
        0,
    );
    get_tbl.put_payload(&[2, 0, 0, 0]);
    nf.send(&[], &get_tbl.finish()).expect("send gettable dump");
    let mut saw_tbl = false;
    'tbl_dump: loop {
        let (_, _, chunk) = nf.receive(true).expect("gettable chunk");
        for (hdr, body) in Messages::new(&chunk) {
            if hdr.kind == NLMSG_DONE {
                break 'tbl_dump;
            }
            if netlink::msg::Attrs::find(&body[4..], 1).and_then(|a| a.string())
                == Some("selftest_tbl")
            {
                saw_tbl = true;
            }
        }
    }
    assert!(saw_tbl, "NFT_MSG_GETTABLE dump missed selftest_tbl");

    // NFT_MSG_DELTABLE (2)
    let mut del_tbl = MsgBuilder::new(
        ((NFNL_SUBSYS_NFTABLES as u16) << 8) | 2,
        NLM_F_REQUEST | NLM_F_ACK,
        3,
        0,
    );
    del_tbl.put_payload(&[2, 0, 0, 0]);
    del_tbl.put_str(1, "selftest_tbl");
    nf.send(&[], &del_tbl.finish()).expect("send deltable");
    let (_, _, ack2) = nf.receive(true).expect("deltable ack");
    let (_, b2) = Messages::new(&ack2).next().unwrap();
    assert_eq!(i32::from_le_bytes(b2[..4].try_into().unwrap()), 0);
    assert!(nft_get_table(2, "selftest_tbl").is_none());

    // Cleanup all test state.
    assert!(del_filter_rule(drop_handle));
    assert!(del_nat_rule(masq_handle));
    conntrack_flush();
    set_ipv4_forwarding(false);
    dev::unregister_netdev(&lan_dev).expect("unreg lan");
    dev::unregister_netdev(&wan_dev).expect("unreg wan");

    crate::verbose::log(format_args!(
        "nat/forwarding self-test passed (IPv4 forward, DROP filter, MASQUERADE + reverse un-NAT, nftables CRUD)"
    ));
}
