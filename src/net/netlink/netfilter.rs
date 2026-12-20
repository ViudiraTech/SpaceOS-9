/*
 *
 *       src/net/netlink/netfilter.rs
 *       NETLINK_NETFILTER (nfnetlink): subsystem table, batch framing,
 *       NFNL_SUBSYS_NFTABLES CRUD and NFNL_SUBSYS_CTNETLINK inspection
 *
 *       2026/11/6 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Mirrors `net/netfilter/nfnetlink.c`, `net/netfilter/nf_tables_api.c`, and
//! `uapi/linux/netfilter/nfnetlink.h` / `nf_tables.h`.

use super::{
    KernelCfg, NETLINK_NETFILTER, Request, SKIP_ACK, kernel_create,
    msg::{Attrs, ExtAck, MsgBuilder, NLM_F_DUMP, NLM_F_MULTI},
};
use crate::{
    net::{
        ip::{IpAddr, Ipv4Addr, Ipv6Addr},
        nat::{
            self, FilterRule, Hook, NatAction, NatRule, NfChain, NfRuleRecord, NfTable, Verdict,
        },
    },
    sync::SpinLock,
    vfs::{VfsError, abi},
};
use alloc::{boxed::Box, string::String, vec, vec::Vec};

pub const NFNETLINK_V0: u8 = 0;
pub const NFGENMSG_HDRLEN: usize = 4;

pub const NFNL_SUBSYS_NONE: u8 = 0;
pub const NFNL_SUBSYS_CTNETLINK: u8 = 1;
pub const NFNL_SUBSYS_CTNETLINK_EXP: u8 = 2;
pub const NFNL_SUBSYS_QUEUE: u8 = 3;
pub const NFNL_SUBSYS_ULOG: u8 = 4;
pub const NFNL_SUBSYS_OSF: u8 = 5;
pub const NFNL_SUBSYS_IPSET: u8 = 6;
pub const NFNL_SUBSYS_ACCT: u8 = 7;
pub const NFNL_SUBSYS_CTNETLINK_TIMEOUT: u8 = 8;
pub const NFNL_SUBSYS_CTHELPER: u8 = 9;
pub const NFNL_SUBSYS_NFTABLES: u8 = 10;
pub const NFNL_SUBSYS_NFT_COMPAT: u8 = 11;
pub const NFNL_SUBSYS_HOOK: u8 = 12;
pub const NFNL_SUBSYS_COUNT: usize = 16;

pub const NFNL_MSG_BATCH_BEGIN: u16 = 0x10;
pub const NFNL_MSG_BATCH_END: u16 = 0x11;

// nftables message types (include/uapi/linux/netfilter/nf_tables.h).
pub const NFT_MSG_NEWTABLE: u8 = 0;
pub const NFT_MSG_GETTABLE: u8 = 1;
pub const NFT_MSG_DELTABLE: u8 = 2;
pub const NFT_MSG_NEWCHAIN: u8 = 3;
pub const NFT_MSG_GETCHAIN: u8 = 4;
pub const NFT_MSG_DELCHAIN: u8 = 5;
pub const NFT_MSG_NEWRULE: u8 = 6;
pub const NFT_MSG_GETRULE: u8 = 7;
pub const NFT_MSG_DELRULE: u8 = 8;
pub const NFT_MSG_GETGEN: u8 = 16;

// ctnetlink message types.
pub const IPCTNL_MSG_CT_GET: u8 = 1;
pub const IPCTNL_MSG_CT_DELETE: u8 = 2;

// nftables attribute IDs.
const NFTA_TABLE_NAME: u16 = 1;
const NFTA_TABLE_FLAGS: u16 = 2;
const NFTA_TABLE_USE: u16 = 3;
const NFTA_TABLE_HANDLE: u16 = 4;

const NFTA_CHAIN_TABLE: u16 = 1;
const NFTA_CHAIN_HANDLE: u16 = 2;
const NFTA_CHAIN_NAME: u16 = 3;
const NFTA_CHAIN_HOOK: u16 = 4;
const NFTA_CHAIN_POLICY: u16 = 5;
const NFTA_CHAIN_TYPE: u16 = 7;

const NFTA_HOOK_HOOKNUM: u16 = 1;
const NFTA_HOOK_PRIORITY: u16 = 2;

const NFTA_RULE_TABLE: u16 = 1;
const NFTA_RULE_CHAIN: u16 = 2;
const NFTA_RULE_HANDLE: u16 = 3;
const NFTA_RULE_EXPRESSIONS: u16 = 4;

const NFTA_LIST_ELEM: u16 = 1;
const NFTA_EXPR_NAME: u16 = 1;
const NFTA_EXPR_DATA: u16 = 2;

const NFTA_PAYLOAD_BASE: u16 = 2;
const NFTA_PAYLOAD_OFFSET: u16 = 3;
const NFTA_PAYLOAD_LEN: u16 = 4;

const NFTA_META_KEY: u16 = 2;
const NFTA_CMP_DATA: u16 = 3;
const NFTA_DATA_VALUE: u16 = 1;
const NFTA_DATA_VERDICT: u16 = 2;
const NFTA_VERDICT_CODE: u16 = 1;
const NFTA_IMMEDIATE_DATA: u16 = 2;
const NFTA_NAT_TYPE: u16 = 1;
const NFTA_GEN_ID: u16 = 1;

const CTA_TUPLE_ORIG: u16 = 1;
const CTA_TUPLE_REPLY: u16 = 2;
const CTA_TUPLE_IP: u16 = 1;
const CTA_TUPLE_PROTO: u16 = 2;
const CTA_IP_V4_SRC: u16 = 1;
const CTA_IP_V4_DST: u16 = 2;
const CTA_PROTO_NUM: u16 = 1;
const CTA_PROTO_SRC_PORT: u16 = 2;
const CTA_PROTO_DST_PORT: u16 = 3;

pub type NfCallback = fn(&Request<'_>, u8, u16, &[u8], &mut ExtAck) -> Result<(), i32>;

#[derive(Clone)]
pub struct NfSubsys {
    pub subsys_id: u8,
    pub callbacks: Vec<(u8, NfCallback)>,
}

static SUBSYSTEMS: SpinLock<[Option<NfSubsys>; NFNL_SUBSYS_COUNT]> =
    SpinLock::new([const { None }; NFNL_SUBSYS_COUNT]);

pub fn init() {
    let mut cfg = KernelCfg::new();
    cfg.groups = 32;
    cfg.input = Some(input);
    if let Err(error) = kernel_create(NETLINK_NETFILTER, cfg) {
        crate::kwarn!("net: NETLINK_NETFILTER registration failed: {error:?}");
        return;
    }
    let _ = register_subsys(NfSubsys {
        subsys_id: NFNL_SUBSYS_NFTABLES,
        callbacks: vec![
            (NFT_MSG_NEWTABLE, nft_newtable),
            (NFT_MSG_GETTABLE, nft_gettable),
            (NFT_MSG_DELTABLE, nft_deltable),
            (NFT_MSG_NEWCHAIN, nft_newchain),
            (NFT_MSG_GETCHAIN, nft_getchain),
            (NFT_MSG_DELCHAIN, nft_delchain),
            (NFT_MSG_NEWRULE, nft_newrule),
            (NFT_MSG_GETRULE, nft_getrule),
            (NFT_MSG_DELRULE, nft_delrule),
            (NFT_MSG_GETGEN, nft_getgen),
        ],
    });
    let _ = register_subsys(NfSubsys {
        subsys_id: NFNL_SUBSYS_CTNETLINK,
        callbacks: vec![
            (IPCTNL_MSG_CT_GET, ct_get),
            (IPCTNL_MSG_CT_DELETE, ct_delete),
        ],
    });
    crate::verbose::log(format_args!(
        "net: NETLINK_NETFILTER registered (nftables + ctnetlink)"
    ));
}

pub fn register_subsys(subsys: NfSubsys) -> Result<(), VfsError> {
    let idx = subsys.subsys_id as usize;
    if idx == 0 || idx >= NFNL_SUBSYS_COUNT {
        return Err(VfsError::InvalidArgument);
    }
    let mut table = SUBSYSTEMS.lock();
    if table[idx].is_some() {
        return Err(VfsError::AlreadyExists);
    }
    table[idx] = Some(subsys);
    Ok(())
}

pub fn unregister_subsys(subsys_id: u8) {
    let idx = subsys_id as usize;
    if idx < NFNL_SUBSYS_COUNT {
        SUBSYSTEMS.lock()[idx] = None;
    }
}

fn errno(error: VfsError) -> i32 {
    error.to_errno() as i32
}

fn be32(data: &[u8]) -> Option<u32> {
    Some(u32::from_be_bytes(data.get(..4)?.try_into().ok()?))
}

fn be64(data: &[u8]) -> Option<u64> {
    Some(u64::from_be_bytes(data.get(..8)?.try_into().ok()?))
}

fn nfmsg_kind(subsys: u8, msg: u8) -> u16 {
    ((subsys as u16) << 8) | (msg as u16)
}

fn nfgen_hdr(family: u8, res_id: u16) -> [u8; 4] {
    let res = res_id.to_be_bytes();
    [family, NFNETLINK_V0, res[0], res[1]]
}

// ---- nftables Encoding Helpers ---------------------------------------------

fn encode_table(table: &NfTable, flags: u16, seq: u32, portid: u32) -> Vec<u8> {
    let mut msg = MsgBuilder::new(
        nfmsg_kind(NFNL_SUBSYS_NFTABLES, NFT_MSG_NEWTABLE),
        flags,
        seq,
        portid,
    );
    msg.put_payload(&nfgen_hdr(table.family, nat::nft_genid() as u16));
    msg.put_str(NFTA_TABLE_NAME, &table.name);
    msg.put_attr(NFTA_TABLE_FLAGS, &table.flags.to_be_bytes());
    let chain_use = nat::nft_chains(table.family, Some(&table.name)).len() as u32;
    msg.put_attr(NFTA_TABLE_USE, &chain_use.to_be_bytes());
    msg.put_attr(NFTA_TABLE_HANDLE, &table.handle.to_be_bytes());
    msg.finish()
}

fn encode_chain(chain: &NfChain, flags: u16, seq: u32, portid: u32) -> Vec<u8> {
    let mut msg = MsgBuilder::new(
        nfmsg_kind(NFNL_SUBSYS_NFTABLES, NFT_MSG_NEWCHAIN),
        flags,
        seq,
        portid,
    );
    msg.put_payload(&nfgen_hdr(chain.family, nat::nft_genid() as u16));
    msg.put_str(NFTA_CHAIN_TABLE, &chain.table);
    msg.put_attr(NFTA_CHAIN_HANDLE, &chain.handle.to_be_bytes());
    msg.put_str(NFTA_CHAIN_NAME, &chain.name);
    if let Some(hook) = chain.hook {
        let h = msg.nest_start(NFTA_CHAIN_HOOK);
        msg.put_attr(NFTA_HOOK_HOOKNUM, &(hook as u32).to_be_bytes());
        msg.put_attr(NFTA_HOOK_PRIORITY, &(chain.priority as u32).to_be_bytes());
        msg.nest_end(h);
    }
    let pol: u32 = match chain.policy {
        Verdict::Drop => 0,
        Verdict::Accept => 1,
    };
    msg.put_attr(NFTA_CHAIN_POLICY, &pol.to_be_bytes());
    if !chain.kind.is_empty() {
        msg.put_str(NFTA_CHAIN_TYPE, &chain.kind);
    }
    msg.finish()
}

fn encode_rule(rule: &NfRuleRecord, flags: u16, seq: u32, portid: u32) -> Vec<u8> {
    let mut msg = MsgBuilder::new(
        nfmsg_kind(NFNL_SUBSYS_NFTABLES, NFT_MSG_NEWRULE),
        flags,
        seq,
        portid,
    );
    msg.put_payload(&nfgen_hdr(rule.family, nat::nft_genid() as u16));
    msg.put_str(NFTA_RULE_TABLE, &rule.table);
    msg.put_str(NFTA_RULE_CHAIN, &rule.chain);
    msg.put_attr(NFTA_RULE_HANDLE, &rule.handle.to_be_bytes());
    if !rule.raw_exprs.is_empty() {
        msg.put_attr(
            NFTA_RULE_EXPRESSIONS | super::msg::NLA_F_NESTED,
            &rule.raw_exprs,
        );
    }
    msg.finish()
}

// ---- nftables Expression Decoder -------------------------------------------

#[derive(Clone, Copy)]
enum LoadTarget {
    Ipv4Src,
    Ipv4Dst,
    Ipv4Proto,
    Ipv6Src,
    Ipv6Dst,
    Ipv6NextHdr,
    L4SrcPort,
    L4DstPort,
    InIfindex,
    OutIfindex,
}

fn decode_rule_expressions(
    family: u8,
    chain: &NfChain,
    exprs_bytes: &[u8],
) -> (Option<FilterRule>, Option<NatRule>) {
    let mut src_net: Option<(IpAddr, u8)> = None;
    let mut dst_net: Option<(IpAddr, u8)> = None;
    let mut proto: Option<u8> = None;
    let mut src_port: Option<u16> = None;
    let mut dst_port: Option<u16> = None;
    let mut in_ifindex: Option<u32> = None;
    let mut out_ifindex: Option<u32> = None;
    let mut verdict: Option<Verdict> = None;
    let mut nat_action: Option<NatAction> = None;

    let mut last_load: Option<LoadTarget> = None;
    let mut last_imm_v4: Option<Ipv4Addr> = None;
    let mut last_imm_port: Option<u16> = None;

    for elem in Attrs::new(exprs_bytes) {
        if elem.kind != NFTA_LIST_ELEM {
            continue;
        }
        let Some(name) = Attrs::find(elem.data, NFTA_EXPR_NAME).and_then(|a| a.string()) else {
            continue;
        };
        let data = Attrs::find(elem.data, NFTA_EXPR_DATA)
            .map(|a| a.data)
            .unwrap_or_default();

        match name {
            "payload" => {
                let base = Attrs::find(data, NFTA_PAYLOAD_BASE)
                    .and_then(|a| be32(a.data))
                    .unwrap_or(0);
                let off = Attrs::find(data, NFTA_PAYLOAD_OFFSET)
                    .and_then(|a| be32(a.data))
                    .unwrap_or(0);
                let len = Attrs::find(data, NFTA_PAYLOAD_LEN)
                    .and_then(|a| be32(a.data))
                    .unwrap_or(0);
                last_load = match (base, off, len) {
                    (1, 9, 1) => Some(LoadTarget::Ipv4Proto),
                    (1, 12, 4) => Some(LoadTarget::Ipv4Src),
                    (1, 16, 4) => Some(LoadTarget::Ipv4Dst),
                    (1, 6, 1) => Some(LoadTarget::Ipv6NextHdr),
                    (1, 8, 16) => Some(LoadTarget::Ipv6Src),
                    (1, 24, 16) => Some(LoadTarget::Ipv6Dst),
                    (2, 0, 2) => Some(LoadTarget::L4SrcPort),
                    (2, 2, 2) => Some(LoadTarget::L4DstPort),
                    _ => None,
                };
            }
            "meta" => {
                let key = Attrs::find(data, NFTA_META_KEY)
                    .and_then(|a| be32(a.data))
                    .unwrap_or(0);
                last_load = match key {
                    4 => Some(LoadTarget::InIfindex),
                    5 => Some(LoadTarget::OutIfindex),
                    16 => Some(LoadTarget::Ipv4Proto),
                    _ => None,
                };
            }
            "cmp" => {
                let val = Attrs::find(data, NFTA_CMP_DATA)
                    .and_then(|d| Attrs::find(d.data, NFTA_DATA_VALUE))
                    .map(|v| v.data)
                    .unwrap_or_default();
                if let Some(target) = last_load {
                    match target {
                        LoadTarget::Ipv4Proto | LoadTarget::Ipv6NextHdr if !val.is_empty() => {
                            proto = Some(val[0]);
                        }
                        LoadTarget::Ipv4Src if val.len() >= 4 => {
                            src_net = Some((
                                IpAddr::V4(Ipv4Addr::new(val[0], val[1], val[2], val[3])),
                                32,
                            ));
                        }
                        LoadTarget::Ipv4Dst if val.len() >= 4 => {
                            dst_net = Some((
                                IpAddr::V4(Ipv4Addr::new(val[0], val[1], val[2], val[3])),
                                32,
                            ));
                        }
                        LoadTarget::Ipv6Src if val.len() >= 16 => {
                            let mut oct = [0u8; 16];
                            oct.copy_from_slice(&val[..16]);
                            src_net = Some((IpAddr::V6(Ipv6Addr::from(oct)), 128));
                        }
                        LoadTarget::Ipv6Dst if val.len() >= 16 => {
                            let mut oct = [0u8; 16];
                            oct.copy_from_slice(&val[..16]);
                            dst_net = Some((IpAddr::V6(Ipv6Addr::from(oct)), 128));
                        }
                        LoadTarget::L4SrcPort if val.len() >= 2 => {
                            src_port = Some(u16::from_be_bytes([val[0], val[1]]));
                        }
                        LoadTarget::L4DstPort if val.len() >= 2 => {
                            dst_port = Some(u16::from_be_bytes([val[0], val[1]]));
                        }
                        LoadTarget::InIfindex if val.len() >= 4 => {
                            in_ifindex = Some(u32::from_le_bytes(val[..4].try_into().unwrap()));
                        }
                        LoadTarget::OutIfindex if val.len() >= 4 => {
                            out_ifindex = Some(u32::from_le_bytes(val[..4].try_into().unwrap()));
                        }
                        _ => {}
                    }
                }
            }
            "immediate" => {
                if let Some(imm) = Attrs::find(data, NFTA_IMMEDIATE_DATA) {
                    if let Some(v) = Attrs::find(imm.data, NFTA_DATA_VERDICT)
                        .and_then(|v| Attrs::find(v.data, NFTA_VERDICT_CODE))
                        .and_then(|c| be32(c.data))
                    {
                        verdict = Some(if v == 0 {
                            Verdict::Drop
                        } else {
                            Verdict::Accept
                        });
                    } else if let Some(val) = Attrs::find(imm.data, NFTA_DATA_VALUE) {
                        if val.data.len() == 4 {
                            last_imm_v4 = Some(Ipv4Addr::new(
                                val.data[0],
                                val.data[1],
                                val.data[2],
                                val.data[3],
                            ));
                        } else if val.data.len() == 2 {
                            last_imm_port = Some(u16::from_be_bytes([val.data[0], val.data[1]]));
                        }
                    }
                }
            }
            "masq" => {
                nat_action = Some(NatAction::Masquerade);
            }
            "nat" => {
                let nat_type = Attrs::find(data, NFTA_NAT_TYPE)
                    .and_then(|a| be32(a.data))
                    .unwrap_or(0);
                if let Some(addr) = last_imm_v4 {
                    nat_action = Some(if nat_type == 1 {
                        NatAction::Dnat {
                            addr,
                            port: last_imm_port,
                        }
                    } else {
                        NatAction::Snat {
                            addr,
                            port: last_imm_port,
                        }
                    });
                }
            }
            _ => {}
        }
    }

    let hook = chain.hook.unwrap_or(Hook::LocalIn);
    if let Some(action) = nat_action {
        let src_v4 = match src_net {
            Some((IpAddr::V4(ip), plen)) => Some((ip, plen)),
            _ => None,
        };
        let dst_v4 = match dst_net {
            Some((IpAddr::V4(ip), plen)) => Some((ip, plen)),
            _ => None,
        };
        let nat_rule = NatRule {
            handle: 0,
            table: chain.table.clone(),
            chain: chain.name.clone(),
            hook,
            src_net: src_v4,
            dst_net: dst_v4,
            proto,
            dst_port,
            out_ifindex,
            action,
        };
        return (None, Some(nat_rule));
    }

    let filter_rule = verdict.map(|v| FilterRule {
        handle: 0,
        table: chain.table.clone(),
        chain: chain.name.clone(),
        hook,
        family,
        src_net,
        dst_net,
        proto,
        src_port,
        dst_port,
        in_ifindex,
        out_ifindex,
        verdict: v,
    });
    (filter_rule, None)
}

// ---- nftables Callbacks ----------------------------------------------------

fn nft_newtable(
    _request: &Request<'_>,
    family: u8,
    _res_id: u16,
    attrs: &[u8],
    _ext: &mut ExtAck,
) -> Result<(), i32> {
    let name = Attrs::find(attrs, NFTA_TABLE_NAME)
        .and_then(|a| a.string())
        .ok_or(-(abi::EINVAL as i32))?;
    let flags = Attrs::find(attrs, NFTA_TABLE_FLAGS)
        .and_then(|a| be32(a.data))
        .unwrap_or(0);
    nat::nft_add_table(family, String::from(name), flags).map_err(errno)?;
    Ok(())
}

fn nft_gettable(
    request: &Request<'_>,
    family: u8,
    _res_id: u16,
    attrs: &[u8],
    _ext: &mut ExtAck,
) -> Result<(), i32> {
    if request.header.flags & NLM_F_DUMP != 0 {
        let tables = nat::nft_tables(family);
        let seq = request.header.seq;
        let portid = request.socket.portid();
        let mut next = 0usize;
        request.dump_start(Box::new(move |ctx| {
            while next < tables.len() {
                let msg = encode_table(&tables[next], NLM_F_MULTI, seq, portid);
                if !ctx.try_put(&msg) {
                    return Ok(true);
                }
                next += 1;
            }
            Ok(false)
        }))?;
        return Err(SKIP_ACK);
    }
    let Some(name) = Attrs::find(attrs, NFTA_TABLE_NAME).and_then(|a| a.string()) else {
        return Err(-(abi::EOPNOTSUPP as i32));
    };
    let table = nat::nft_get_table(family, name).ok_or(-(abi::ENOENT as i32))?;
    let msg = encode_table(&table, 0, request.header.seq, request.socket.portid());
    request.reply(msg).map_err(errno)?;
    Ok(())
}

fn nft_deltable(
    _request: &Request<'_>,
    family: u8,
    _res_id: u16,
    attrs: &[u8],
    _ext: &mut ExtAck,
) -> Result<(), i32> {
    let name = Attrs::find(attrs, NFTA_TABLE_NAME)
        .and_then(|a| a.string())
        .ok_or(-(abi::EINVAL as i32))?;
    nat::nft_del_table(family, name).map_err(errno)?;
    Ok(())
}

fn nft_newchain(
    _request: &Request<'_>,
    family: u8,
    _res_id: u16,
    attrs: &[u8],
    _ext: &mut ExtAck,
) -> Result<(), i32> {
    let table = Attrs::find(attrs, NFTA_CHAIN_TABLE)
        .and_then(|a| a.string())
        .ok_or(-(abi::EINVAL as i32))?;
    let name = Attrs::find(attrs, NFTA_CHAIN_NAME)
        .and_then(|a| a.string())
        .ok_or(-(abi::EINVAL as i32))?;
    let (hook, priority) = if let Some(hook_attr) = Attrs::find(attrs, NFTA_CHAIN_HOOK) {
        let hooknum = Attrs::find(hook_attr.data, NFTA_HOOK_HOOKNUM)
            .and_then(|a| be32(a.data))
            .and_then(Hook::from_u32);
        let prio = Attrs::find(hook_attr.data, NFTA_HOOK_PRIORITY)
            .and_then(|a| be32(a.data))
            .map(|v| v as i32)
            .unwrap_or(0);
        (hooknum, prio)
    } else {
        (None, 0)
    };
    let kind = Attrs::find(attrs, NFTA_CHAIN_TYPE)
        .and_then(|a| a.string())
        .unwrap_or("filter");
    let policy = match Attrs::find(attrs, NFTA_CHAIN_POLICY).and_then(|a| be32(a.data)) {
        Some(0) => Verdict::Drop,
        _ => Verdict::Accept,
    };
    nat::nft_add_chain(
        family,
        String::from(table),
        String::from(name),
        hook,
        priority,
        String::from(kind),
        policy,
    )
    .map_err(errno)?;
    Ok(())
}

fn nft_getchain(
    request: &Request<'_>,
    family: u8,
    _res_id: u16,
    attrs: &[u8],
    _ext: &mut ExtAck,
) -> Result<(), i32> {
    let table = Attrs::find(attrs, NFTA_CHAIN_TABLE).and_then(|a| a.string());
    if request.header.flags & NLM_F_DUMP != 0 {
        let chains = nat::nft_chains(family, table);
        let seq = request.header.seq;
        let portid = request.socket.portid();
        let mut next = 0usize;
        request.dump_start(Box::new(move |ctx| {
            while next < chains.len() {
                let msg = encode_chain(&chains[next], NLM_F_MULTI, seq, portid);
                if !ctx.try_put(&msg) {
                    return Ok(true);
                }
                next += 1;
            }
            Ok(false)
        }))?;
        return Err(SKIP_ACK);
    }
    let table = table.ok_or(-(abi::EINVAL as i32))?;
    let name = Attrs::find(attrs, NFTA_CHAIN_NAME)
        .and_then(|a| a.string())
        .ok_or(-(abi::EINVAL as i32))?;
    let chain = nat::nft_get_chain(family, table, name).ok_or(-(abi::ENOENT as i32))?;
    let msg = encode_chain(&chain, 0, request.header.seq, request.socket.portid());
    request.reply(msg).map_err(errno)?;
    Ok(())
}

fn nft_delchain(
    _request: &Request<'_>,
    family: u8,
    _res_id: u16,
    attrs: &[u8],
    _ext: &mut ExtAck,
) -> Result<(), i32> {
    let table = Attrs::find(attrs, NFTA_CHAIN_TABLE)
        .and_then(|a| a.string())
        .ok_or(-(abi::EINVAL as i32))?;
    let name = Attrs::find(attrs, NFTA_CHAIN_NAME)
        .and_then(|a| a.string())
        .ok_or(-(abi::EINVAL as i32))?;
    nat::nft_del_chain(family, table, name).map_err(errno)?;
    Ok(())
}

fn nft_newrule(
    _request: &Request<'_>,
    family: u8,
    _res_id: u16,
    attrs: &[u8],
    _ext: &mut ExtAck,
) -> Result<(), i32> {
    let table = Attrs::find(attrs, NFTA_RULE_TABLE)
        .and_then(|a| a.string())
        .ok_or(-(abi::EINVAL as i32))?;
    let chain_name = Attrs::find(attrs, NFTA_RULE_CHAIN)
        .and_then(|a| a.string())
        .ok_or(-(abi::EINVAL as i32))?;
    let chain = nat::nft_get_chain(family, table, chain_name).ok_or(-(abi::ENOENT as i32))?;
    let raw_exprs = Attrs::find(attrs, NFTA_RULE_EXPRESSIONS)
        .map(|a| a.data.to_vec())
        .unwrap_or_default();
    let (filter, nat_rule) = decode_rule_expressions(family, &chain, &raw_exprs);
    nat::nft_add_rule(
        family,
        String::from(table),
        String::from(chain_name),
        raw_exprs,
        filter,
        nat_rule,
    )
    .map_err(errno)?;
    Ok(())
}

fn nft_getrule(
    request: &Request<'_>,
    family: u8,
    _res_id: u16,
    attrs: &[u8],
    _ext: &mut ExtAck,
) -> Result<(), i32> {
    let table = Attrs::find(attrs, NFTA_RULE_TABLE).and_then(|a| a.string());
    let chain = Attrs::find(attrs, NFTA_RULE_CHAIN).and_then(|a| a.string());
    if request.header.flags & NLM_F_DUMP != 0 {
        let rules = nat::nft_rules(family, table, chain);
        let seq = request.header.seq;
        let portid = request.socket.portid();
        let mut next = 0usize;
        request.dump_start(Box::new(move |ctx| {
            while next < rules.len() {
                let msg = encode_rule(&rules[next], NLM_F_MULTI, seq, portid);
                if !ctx.try_put(&msg) {
                    return Ok(true);
                }
                next += 1;
            }
            Ok(false)
        }))?;
        return Err(SKIP_ACK);
    }
    let handle = Attrs::find(attrs, NFTA_RULE_HANDLE).and_then(|a| be64(a.data));
    let rules = nat::nft_rules(family, table, chain);
    let rule = rules
        .into_iter()
        .find(|r| handle.is_none_or(|h| r.handle == h))
        .ok_or(-(abi::ENOENT as i32))?;
    let msg = encode_rule(&rule, 0, request.header.seq, request.socket.portid());
    request.reply(msg).map_err(errno)?;
    Ok(())
}

fn nft_delrule(
    _request: &Request<'_>,
    family: u8,
    _res_id: u16,
    attrs: &[u8],
    _ext: &mut ExtAck,
) -> Result<(), i32> {
    let table = Attrs::find(attrs, NFTA_RULE_TABLE)
        .and_then(|a| a.string())
        .ok_or(-(abi::EINVAL as i32))?;
    let chain = Attrs::find(attrs, NFTA_RULE_CHAIN)
        .and_then(|a| a.string())
        .ok_or(-(abi::EINVAL as i32))?;
    let handle = Attrs::find(attrs, NFTA_RULE_HANDLE).and_then(|a| be64(a.data));
    nat::nft_del_rule(family, table, chain, handle).map_err(errno)?;
    Ok(())
}

fn nft_getgen(
    request: &Request<'_>,
    family: u8,
    _res_id: u16,
    _attrs: &[u8],
    _ext: &mut ExtAck,
) -> Result<(), i32> {
    let mut msg = MsgBuilder::new(
        nfmsg_kind(NFNL_SUBSYS_NFTABLES, NFT_MSG_GETGEN),
        0,
        request.header.seq,
        request.socket.portid(),
    );
    msg.put_payload(&nfgen_hdr(family, 0));
    msg.put_attr(NFTA_GEN_ID, &nat::nft_genid().to_be_bytes());
    request.reply(msg.finish()).map_err(errno)?;
    Ok(())
}

// ---- ctnetlink Callbacks ---------------------------------------------------

fn encode_ct_tuple(msg: &mut MsgBuilder, nest_kind: u16, key: &nat::ConntrackKey) {
    let t = msg.nest_start(nest_kind);
    let ip_n = msg.nest_start(CTA_TUPLE_IP);
    msg.put_attr(CTA_IP_V4_SRC, &key.src_ip.octets());
    msg.put_attr(CTA_IP_V4_DST, &key.dst_ip.octets());
    msg.nest_end(ip_n);
    let pr_n = msg.nest_start(CTA_TUPLE_PROTO);
    msg.put_u8(CTA_PROTO_NUM, key.proto);
    msg.put_attr(CTA_PROTO_SRC_PORT, &key.src_port.to_be_bytes());
    msg.put_attr(CTA_PROTO_DST_PORT, &key.dst_port.to_be_bytes());
    msg.nest_end(pr_n);
    msg.nest_end(t);
}

fn ct_get(
    request: &Request<'_>,
    _family: u8,
    _res_id: u16,
    _attrs: &[u8],
    _ext: &mut ExtAck,
) -> Result<(), i32> {
    let entries = nat::conntrack_snapshot();
    let seq = request.header.seq;
    let portid = request.socket.portid();
    let mut next = 0usize;
    request.dump_start(Box::new(move |ctx| {
        while next < entries.len() {
            let entry = &entries[next];
            let mut msg = MsgBuilder::new(
                nfmsg_kind(NFNL_SUBSYS_CTNETLINK, 0),
                NLM_F_MULTI,
                seq,
                portid,
            );
            msg.put_payload(&nfgen_hdr(2, 0));
            encode_ct_tuple(&mut msg, CTA_TUPLE_ORIG, &entry.orig);
            encode_ct_tuple(&mut msg, CTA_TUPLE_REPLY, &entry.reply);
            if !ctx.try_put(&msg.finish()) {
                return Ok(true);
            }
            next += 1;
        }
        Ok(false)
    }))?;
    Err(SKIP_ACK)
}

fn ct_delete(
    _request: &Request<'_>,
    _family: u8,
    _res_id: u16,
    _attrs: &[u8],
    _ext: &mut ExtAck,
) -> Result<(), i32> {
    nat::conntrack_flush();
    Ok(())
}

// ---- Dispatcher ------------------------------------------------------------

fn input(request: &Request<'_>, ext: &mut ExtAck) -> Result<(), i32> {
    if !request.is_privileged() {
        return Err(-(abi::EPERM as i32));
    }
    if request.payload.len() < NFGENMSG_HDRLEN {
        return Err(-(abi::EINVAL as i32));
    }
    let nfgen_family = request.payload[0];
    let version = request.payload[1];
    let res_id = u16::from_be_bytes([request.payload[2], request.payload[3]]);
    if version != NFNETLINK_V0 {
        return Err(-(abi::EINVAL as i32));
    }
    let kind = request.header.kind;
    if kind == NFNL_MSG_BATCH_BEGIN || kind == NFNL_MSG_BATCH_END {
        return Ok(());
    }
    let subsys_id = (kind >> 8) as usize;
    let msg_type = (kind & 0xff) as u8;
    if subsys_id == 0 || subsys_id >= NFNL_SUBSYS_COUNT {
        return Err(-(abi::EOPNOTSUPP as i32));
    }
    let callback = {
        let table = SUBSYSTEMS.lock();
        let Some(subsys) = table[subsys_id].as_ref() else {
            return Err(-(abi::EOPNOTSUPP as i32));
        };
        subsys
            .callbacks
            .iter()
            .find(|(id, _)| *id == msg_type)
            .map(|(_, cb)| *cb)
    };
    let Some(callback) = callback else {
        return Err(-(abi::EOPNOTSUPP as i32));
    };
    callback(
        request,
        nfgen_family,
        res_id,
        &request.payload[NFGENMSG_HDRLEN..],
        ext,
    )
}
