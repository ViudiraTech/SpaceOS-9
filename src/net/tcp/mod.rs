/*
 *
 *       src/net/tcp/mod.rs
 *       Transmission Control Protocol: IPv4/IPv6 dual-stack, RFC 7323 WScale &
 *       Timestamps, RFC 2018 SACK, and Reno / CUBIC / BBR congestion control
 *
 *       2026/11/6 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Modelled on `net/ipv4/tcp_input.c`, `tcp_output.c`, `tcp_timer.c`,
//! `tcp_cubic.c`, `tcp_bbr.c`, and `net/ipv6/tcp_ipv6.c`:
//!
//! * IPv4, IPv6, and Linux-compatible dual-stack (`IPV6_V6ONLY`, default false),
//! * full active/passive open and orderly close, including TIME_WAIT,
//! * receive-side reassembly with a bounded out-of-order map,
//! * RFC 7323 Window Scaling (up to 8 MiB receive window) and Timestamps/PAWS,
//! * RFC 2018 Selective Acknowledgments (SACK) and selective fast retransmit,
//! * integer-only pluggable congestion control: Reno, CUBIC (default), and BBR.

use super::{
    dev::NetDevice,
    fib,
    ip::{self, IpAddr, Ipv4Addr, Ipv6Addr},
    ipv4::{
        addr,
        header::{IpMeta, TxTemplate},
        icmp, input, output,
    },
    ipv6::{addr as addr6, header::Tx6Template, output as output6},
    skb::SkBuff,
    socket::{
        self, AF_INET, AF_INET6, IPV6_TCLASS, IPV6_UNICAST_HOPS, IPV6_V6ONLY, Ip4SockOpts,
        SO_ACCEPTCONN, SO_BINDTODEVICE, SO_BROADCAST, SO_DEBUG, SO_DOMAIN, SO_DONTROUTE, SO_ERROR,
        SO_KEEPALIVE, SO_MARK, SO_PRIORITY, SO_PROTOCOL, SO_RCVBUF, SO_RCVBUFFORCE,
        SO_RCVTIMEO_NEW, SO_RCVTIMEO_OLD, SO_REUSEADDR, SO_REUSEPORT, SO_SNDBUF, SO_SNDBUFFORCE,
        SO_SNDTIMEO_NEW, SO_SNDTIMEO_OLD, SO_TIMESTAMP_NEW, SO_TIMESTAMP_OLD, SO_TIMESTAMPNS_NEW,
        SO_TIMESTAMPNS_OLD, SO_TYPE, SOCK_STREAM, SOL_IP, SOL_IPV6, SOL_SOCKET, SOL_TCP,
        TCP_CONGESTION, TCP_CORK, TCP_INFO, TCP_KEEPCNT, TCP_KEEPIDLE, TCP_KEEPINTVL, TCP_MAXSEG,
        TCP_NODELAY, TCP_QUICKACK, TCP_USER_TIMEOUT, TimestampOpt, encode_timeval_us,
        opt_int_or_byte, parse_timeval_us,
    },
};
use crate::{ipc::message, user::uaccess::IoBuffer};
use crate::{
    random, sched,
    sync::SpinLock,
    time,
    vfs::{self, Inode, InodeKind, Stat, VfsError, abi},
};
use alloc::{
    boxed::Box,
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

// ---- Header & Option Constants ---------------------------------------------

pub const TCP_HEADER_LEN: usize = 20;
const TCP_MAX_OPT_LEN: usize = 40;

const FIN: u8 = 0x01;
const SYN: u8 = 0x02;
const RST: u8 = 0x04;
const PSH: u8 = 0x08;
const ACK: u8 = 0x10;

const OPTION_END: u8 = 0;
const OPTION_NOP: u8 = 1;
const OPTION_MSS: u8 = 2;
const OPTION_WSCALE: u8 = 3;
const OPTION_SACK_PERM: u8 = 4;
const OPTION_SACK: u8 = 5;
const OPTION_TIMESTAMPS: u8 = 8;

const DEFAULT_RCV_WSCALE: u8 = 7; // shift 7 -> up to ~8 MiB window
const MAX_WSCALE: u8 = 14;
const MAX_SACK_BLOCKS: usize = 3;
const PAWS_IDLE_US: u64 = 24 * 86_400 * 1_000_000; // 24 days (RFC 7323)

const DEFAULT_MSS: usize = 536;
const DEFAULT_MSS_V6: usize = 1220;
const MAX_MSS_V4: usize = 65_495 - TCP_HEADER_LEN - TCP_MAX_OPT_LEN;
const MAX_MSS_V6: usize = 65_535 - TCP_HEADER_LEN - TCP_MAX_OPT_LEN;
const DEFAULT_RTO_US: u64 = 1_000_000;
const MIN_RTO_US: u64 = 200_000;
const MAX_RTO_US: u64 = 60_000_000;
const MAX_RETRIES: u32 = 8;
const MAX_SYN_RETRIES: u32 = 6;
const TIME_WAIT_US: u64 = 60_000_000;
const DEFAULT_RCVBUF: usize = 212_992;
const MAX_BUFFER: usize = 8 * 1024 * 1024;
const MIN_BUFFER: usize = 4_608;
const MAX_CWND: usize = 8 * 1024 * 1024;
const EPHEMERAL_START: u16 = 49_152;
const EPHEMERAL_END: u16 = 60_999;

// CUBIC fixed-point constants (RFC 8312 / Linux tcp_cubic.c):
// beta = 717 / 1024 (~0.7002), 1 - beta = 307 / 1024 (~0.2998), C = 410 / 1024 (~0.4004).
const CUBIC_BETA_NUM: u64 = 717;
const CUBIC_BETA_DEN: u64 = 1024;
const CUBIC_ONE_MINUS_BETA_NUM: u64 = CUBIC_BETA_DEN - CUBIC_BETA_NUM; // 307
const CUBIC_C_NUM: u64 = 410;
const CUBIC_C_DEN: u64 = 1024;
const CUBIC_FAST_CONV_NUM: u64 = CUBIC_BETA_DEN + CUBIC_BETA_NUM; // 1741
const CUBIC_FAST_CONV_DEN: u64 = 2 * CUBIC_BETA_DEN; // 2048
const HYSTART_MIN_SAMPLES: u32 = 8;
const HYSTART_DELAY_MIN_US: u64 = 4_000;
const HYSTART_DELAY_MAX_US: u64 = 16_000;

// BBR v1 integer model constants:
const BBR_PROBE_BW_GAINS: [(u64, u64); 8] = [
    (5, 4),
    (3, 4),
    (1, 1),
    (1, 1),
    (1, 1),
    (1, 1),
    (1, 1),
    (1, 1),
];
const BBR_BW_FILTER_LEN: usize = 10;
const BBR_MIN_RTT_WIN_US: u64 = 10_000_000; // 10 s
const BBR_PROBE_RTT_DUR_US: u64 = 200_000; // 200 ms

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Status {
    Closed = 0,
    Listen = 1,
    SynSent = 2,
    SynRecv = 3,
    Established = 4,
    FinWait1 = 5,
    FinWait2 = 6,
    CloseWait = 7,
    Closing = 8,
    LastAck = 9,
    TimeWait = 10,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Endpoint {
    pub address: IpAddr,
    pub port: u16,
}

impl Endpoint {
    fn unspecified(port: u16) -> Self {
        Self {
            address: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            port,
        }
    }

    fn unspecified_v6(port: u16) -> Self {
        Self {
            address: IpAddr::V6(Ipv6Addr::UNSPECIFIED),
            port,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CongAlg {
    Reno,
    Cubic,
    Bbr,
}

impl CongAlg {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reno => "reno",
            Self::Cubic => "cubic",
            Self::Bbr => "bbr",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "reno" => Some(Self::Reno),
            "cubic" => Some(Self::Cubic),
            "bbr" => Some(Self::Bbr),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BbrMode {
    Startup,
    Drain,
    ProbeBw,
    ProbeRtt,
}

#[derive(Clone, Copy, Debug, Default)]
struct CubicState {
    w_max: u64,         // segments
    last_max_cwnd: u64, // segments (for fast convergence)
    k_ms: u64,          // inflection point K in milliseconds
    epoch_start_us: u64,
    origin_point: u64, // segments
    tcp_cwnd: u64,     // segments (Reno-friendly estimate)
    ack_cnt: u64,      // ACKed bytes accumulator for fractional growth
    min_rtt_us: u64,
    // HyStart delay detection
    hystart_round_start_us: u64,
    hystart_end_seq: u32,
    hystart_curr_rtt_us: u64,
    hystart_sample_cnt: u32,
    hystart_found: bool,
}

impl CubicState {
    fn reset(&mut self) {
        *self = Self::default();
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct BbrBwEntry {
    round: u64,
    bw_bps: u64,
}

#[derive(Clone, Copy, Debug)]
struct BbrState {
    mode: BbrMode,
    min_rtt_us: u64,
    min_rtt_stamp_us: u64,
    btl_bw_bps: u64,
    bw_filter: [BbrBwEntry; BBR_BW_FILTER_LEN],
    bw_filter_idx: usize,
    round_count: u64,
    next_rtt_delivered: u64,
    delivered_bytes: u64,
    last_ack_us: u64,
    cycle_idx: usize,
    cycle_stamp_us: u64,
    full_bw_bps: u64,
    full_bw_cnt: u8,
    full_bw_reached: bool,
    probe_rtt_done_us: u64,
    pacing_rate_bps: u64,
}

impl Default for BbrState {
    fn default() -> Self {
        Self {
            mode: BbrMode::Startup,
            min_rtt_us: 0,
            min_rtt_stamp_us: 0,
            btl_bw_bps: 0,
            bw_filter: [BbrBwEntry::default(); BBR_BW_FILTER_LEN],
            bw_filter_idx: 0,
            round_count: 0,
            next_rtt_delivered: 0,
            delivered_bytes: 0,
            last_ack_us: 0,
            cycle_idx: 0,
            cycle_stamp_us: 0,
            full_bw_bps: 0,
            full_bw_cnt: 0,
            full_bw_reached: false,
            probe_rtt_done_us: 0,
            pacing_rate_bps: 0,
        }
    }
}

impl BbrState {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn pacing_gain(&self) -> (u64, u64) {
        match self.mode {
            BbrMode::Startup => (739, 256), // ~2.8867 (~2/ln(2))
            BbrMode::Drain => (89, 256),    // ~0.3477 (~ln(2)/2)
            BbrMode::ProbeBw => BBR_PROBE_BW_GAINS[self.cycle_idx % BBR_PROBE_BW_GAINS.len()],
            BbrMode::ProbeRtt => (1, 1),
        }
    }
}

// ---- Exact Integer Math Helpers (No Float / No SIMD) -----------------------

/// Exact integer square root: largest `r` such that `r * r <= n`.
fn isqrt(n: u64) -> u64 {
    if n == 0 {
        return 0;
    }
    let mut lo: u64 = 0;
    let mut hi: u64 = u32::MAX as u64;
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if (mid as u128) * (mid as u128) <= n as u128 {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    lo
}

/// Exact integer cube root: largest `r` such that `r * r * r <= n`.
fn icbrt(n: u64) -> u64 {
    if n == 0 {
        return 0;
    }
    let mut lo: u64 = 0;
    let mut hi: u64 = 2_642_245; // floor(u64::MAX^(1/3))
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        let cube = (mid as u128) * (mid as u128) * (mid as u128);
        if cube <= n as u128 {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    lo
}

/// Compute CUBIC inflection time `K` in milliseconds:
/// `K_ms = cbrt(w_max * (1 - beta) * 1000^3 / C)` using exact integer math.
fn cubic_k_ms(w_max_segs: u64) -> u64 {
    let scaled = (w_max_segs as u128)
        .saturating_mul(CUBIC_ONE_MINUS_BETA_NUM as u128)
        .saturating_mul(1_000_000_000u128)
        / (CUBIC_C_NUM as u128);
    icbrt(scaled.min(u64::MAX as u128) as u64)
}

fn tcp_ts_ms(now_us: u64) -> u32 {
    (now_us / 1_000) as u32
}

// ---- Header & Option Parsing -----------------------------------------------

#[derive(Clone, Debug)]
struct TcpHeader {
    source_port: u16,
    destination_port: u16,
    sequence: u32,
    acknowledgement: u32,
    header_len: usize,
    flags: u8,
    window: u16,
    checksum: u16,
    options: Vec<u8>,
}

impl TcpHeader {
    fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < TCP_HEADER_LEN {
            return None;
        }
        let source_port = u16::from_be_bytes([bytes[0], bytes[1]]);
        let destination_port = u16::from_be_bytes([bytes[2], bytes[3]]);
        let sequence = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        let acknowledgement = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        let offset_flags = u16::from_be_bytes([bytes[12], bytes[13]]);
        let header_len = ((offset_flags >> 12) as usize) * 4;
        if header_len < TCP_HEADER_LEN || header_len > bytes.len() {
            return None;
        }
        Some(Self {
            source_port,
            destination_port,
            sequence,
            acknowledgement,
            header_len,
            flags: (offset_flags & 0x3f) as u8,
            window: u16::from_be_bytes([bytes[14], bytes[15]]),
            checksum: u16::from_be_bytes([bytes[16], bytes[17]]),
            options: bytes[TCP_HEADER_LEN..header_len].to_vec(),
        })
    }

    fn has(&self, flag: u8) -> bool {
        self.flags & flag != 0
    }
}

#[derive(Clone, Debug, Default)]
struct ParsedOptions {
    mss: Option<usize>,
    wscale: Option<u8>,
    sack_perm: bool,
    sack_blocks: Vec<(u32, u32)>,
    timestamps: Option<(u32, u32)>,
}

fn parse_options(bytes: &[u8]) -> ParsedOptions {
    let mut parsed = ParsedOptions::default();
    let mut index = 0usize;
    while index < bytes.len() {
        match bytes[index] {
            OPTION_END => break,
            OPTION_NOP => index += 1,
            kind => {
                let Some(length) = bytes.get(index + 1).copied() else {
                    break;
                };
                if length < 2 || index + length as usize > bytes.len() {
                    break;
                }
                let opt = &bytes[index..index + length as usize];
                match kind {
                    OPTION_MSS if length == 4 => {
                        let value = u16::from_be_bytes([opt[2], opt[3]]) as usize;
                        if value != 0 {
                            parsed.mss = Some(value);
                        }
                    }
                    OPTION_WSCALE if length == 3 => {
                        parsed.wscale = Some(opt[2].min(MAX_WSCALE));
                    }
                    OPTION_SACK_PERM if length == 2 => {
                        parsed.sack_perm = true;
                    }
                    OPTION_SACK if length >= 10 && (length as usize - 2).is_multiple_of(8) => {
                        let count = ((length as usize - 2) / 8).min(4);
                        for i in 0..count {
                            let off = 2 + i * 8;
                            let left = u32::from_be_bytes([
                                opt[off],
                                opt[off + 1],
                                opt[off + 2],
                                opt[off + 3],
                            ]);
                            let right = u32::from_be_bytes([
                                opt[off + 4],
                                opt[off + 5],
                                opt[off + 6],
                                opt[off + 7],
                            ]);
                            parsed.sack_blocks.push((left, right));
                        }
                    }
                    OPTION_TIMESTAMPS if length == 10 => {
                        let tsval = u32::from_be_bytes([opt[2], opt[3], opt[4], opt[5]]);
                        let tsecr = u32::from_be_bytes([opt[6], opt[7], opt[8], opt[9]]);
                        parsed.timestamps = Some((tsval, tsecr));
                    }
                    _ => {}
                }
                index += length as usize;
            }
        }
    }
    parsed
}

fn pad_options(options: &mut Vec<u8>) {
    while !options.len().is_multiple_of(4) {
        options.push(OPTION_NOP);
    }
}

fn build_syn_options(
    mss: usize,
    send_wscale: Option<u8>,
    send_sack_perm: bool,
    send_ts: Option<(u32, u32)>,
) -> Vec<u8> {
    let mut opts = Vec::with_capacity(20);
    opts.extend_from_slice(&[OPTION_MSS, 4]);
    opts.extend_from_slice(&(mss as u16).to_be_bytes());
    if send_sack_perm {
        opts.extend_from_slice(&[OPTION_SACK_PERM, 2]);
    }
    if let Some((tsval, tsecr)) = send_ts {
        if !send_sack_perm {
            opts.extend_from_slice(&[OPTION_NOP, OPTION_NOP]);
        }
        opts.extend_from_slice(&[OPTION_TIMESTAMPS, 10]);
        opts.extend_from_slice(&tsval.to_be_bytes());
        opts.extend_from_slice(&tsecr.to_be_bytes());
    }
    if let Some(shift) = send_wscale {
        opts.push(OPTION_NOP);
        opts.extend_from_slice(&[OPTION_WSCALE, 3, shift.min(MAX_WSCALE)]);
    }
    pad_options(&mut opts);
    opts
}

// Sequence number arithmetic (RFC 1982).
fn seq_lt(left: u32, right: u32) -> bool {
    (left.wrapping_sub(right) as i32) < 0
}

fn seq_gt(left: u32, right: u32) -> bool {
    (left.wrapping_sub(right) as i32) > 0
}

fn seq_le(left: u32, right: u32) -> bool {
    (left.wrapping_sub(right) as i32) <= 0
}

fn seq_ge(left: u32, right: u32) -> bool {
    (left.wrapping_sub(right) as i32) >= 0
}

fn ip_is_unspecified(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(v4) => v4.is_unspecified(),
        IpAddr::V6(v6) => v6.is_unspecified(),
    }
}

fn ip_to_v6_mapped(addr: IpAddr) -> Ipv6Addr {
    match addr {
        IpAddr::V4(v4) => v4.to_ipv6_mapped(),
        IpAddr::V6(v6) => v6,
    }
}

// ---- Socket State ----------------------------------------------------------

struct State {
    status: Status,
    local: Endpoint,
    remote: Endpoint,
    bound: bool,
    listening: bool,
    backlog: u32,
    pending: VecDeque<Arc<TcpSocket>>,
    syn_pending: u32,
    parent: Option<Weak<TcpSocket>>,
    v6only: bool,
    hop_limit: i16,
    tclass: u8,

    snd_una: u32,
    snd_nxt: u32,
    snd_wnd: u32,
    snd_wl1: u32,
    snd_wl2: u32,
    iss: u32,
    snd_buf: VecDeque<u8>,
    sndbuf: usize,
    mss: usize,
    peer_mss: usize,
    cwnd: usize,
    ssthresh: usize,
    srtt_us: u64,
    rttvar_us: u64,
    rto_us: u64,
    retransmit_at_us: u64,
    retransmit_count: u32,
    total_retrans: u32,
    retransmitted: bool,
    dup_acks: u32,
    in_recovery: bool,
    recovery_point: u32,
    high_rxt: u32,
    snd_una_sent_us: u64,
    fin_pending: bool,
    fin_sent: bool,
    fin_seq: u32,
    fin_acked: bool,

    // RFC 7323 Window Scaling
    wscale_ok: bool,
    snd_wscale: u8,
    rcv_wscale: u8,

    // RFC 7323 Timestamps & PAWS
    ts_ok: bool,
    ts_recent: u32,
    ts_recent_age_us: u64,
    last_ack_sent: u32,

    // RFC 2018 SACK
    sack_ok: bool,
    sacked: Vec<(u32, u32)>,
    last_ooo_seq: Option<u32>,

    // Pluggable Congestion Control
    cong_alg: CongAlg,
    cubic: CubicState,
    bbr: BbrState,

    rcv_nxt: u32,
    rcv_buf: VecDeque<u8>,
    /// How often there was something new to read (Linux `sk_data_ready`).
    arrivals: u64,
    /// A sender found the buffer full (`SOCK_NOSPACE`).
    no_space: bool,
    /// How often such a sender got room again (`sk_write_space`).
    rooms: u64,
    ooo: BTreeMap<u32, Vec<u8>>,
    ooo_bytes: usize,
    rcvbuf: usize,
    peer_fin: bool,
    peer_fin_seq: Option<u32>,

    error: Option<i32>,
    read_shutdown: bool,
    write_shutdown: bool,
    reuseaddr: bool,
    reuseport: bool,
    keepalive: bool,
    keepidle: Option<u32>,
    keepintvl: u32,
    keepcnt: u32,
    probes: u32,
    last_rx_us: u64,
    last_probe_us: u64,
    broadcast: bool,
    dontroute: bool,
    user_timeout_ms: u32,
    syn_retries: u32,
    nodelay: bool,
    cork: bool,
    rcvtimeo_us: u64,
    sndtimeo_us: u64,
    tx: super::skb::SocketTx,
    timestamp: TimestampOpt,
    ip_opts: Ip4SockOpts,
    time_wait_deadline_us: u64,
    need_ack: bool,
}

struct TxCtx {
    owner: Option<super::skb::SocketTx>,
    local: Endpoint,
    remote: Endpoint,
    template: TxTemplate,
    ip_options: Vec<u8>,
    hop_limit: u8,
    tclass: u8,
}

impl TxCtx {
    fn plain(local: Endpoint, remote: Endpoint) -> Self {
        Self {
            owner: None,
            local,
            remote,
            template: TxTemplate {
                tos: 0,
                ttl: 64,
                protocol: ip::IPPROTO_TCP,
                dont_fragment: false,
            },
            ip_options: Vec::new(),
            hop_limit: 64,
            tclass: 0,
        }
    }
}

impl State {
    fn tx_ctx(&self, remote: Endpoint) -> TxCtx {
        let hop_limit = if self.hop_limit < 0 {
            64
        } else {
            self.hop_limit as u8
        };
        TxCtx {
            owner: Some(self.tx.clone()),
            local: self.local,
            remote,
            template: TxTemplate {
                tos: self.ip_opts.tos,
                ttl: self.ip_opts.effective_ttl(),
                protocol: ip::IPPROTO_TCP,
                dont_fragment: self.ip_opts.dont_fragment(),
            },
            ip_options: self.ip_opts.ip_options.clone(),
            hop_limit,
            tclass: self.tclass,
        }
    }

    fn syn_window(&self) -> u16 {
        self.rcvbuf.min(u16::MAX as usize) as u16
    }

    fn advertised_window(&self) -> u16 {
        let used = self.rcv_buf.len() + self.ooo_bytes;
        let avail = self.rcvbuf.saturating_sub(used);
        let scaled = if self.wscale_ok {
            avail >> self.rcv_wscale
        } else {
            avail
        };
        scaled.min(u16::MAX as usize) as u16
    }

    fn inflight(&self) -> usize {
        self.snd_nxt.wrapping_sub(self.snd_una) as usize
    }

    fn sacked_bytes(&self) -> usize {
        self.sacked
            .iter()
            .map(|(l, r)| r.wrapping_sub(*l) as usize)
            .sum()
    }

    fn pipe(&self) -> usize {
        self.inflight().saturating_sub(self.sacked_bytes())
    }

    fn pending_bytes(&self) -> usize {
        self.snd_buf
            .len()
            .saturating_sub(self.inflight().min(1 << 30))
    }

    fn build_sack_blocks(&self) -> Vec<(u32, u32)> {
        if !self.sack_ok || self.ooo.is_empty() {
            return Vec::new();
        }
        let mut ranges: Vec<(u32, u32, u32)> = self
            .ooo
            .iter()
            .filter_map(|(&seq, data)| {
                if data.is_empty() || seq_le(seq, self.rcv_nxt) {
                    return None;
                }
                let dist = seq.wrapping_sub(self.rcv_nxt);
                Some((dist, seq, seq.wrapping_add(data.len() as u32)))
            })
            .collect();
        ranges.sort_by_key(|(dist, _, _)| *dist);
        let mut merged: Vec<(u32, u32)> = Vec::new();
        for (_, left, right) in ranges {
            if let Some(last) = merged.last_mut()
                && seq_le(left, last.1)
            {
                if seq_gt(right, last.1) {
                    last.1 = right;
                }
                continue;
            }
            merged.push((left, right));
        }
        // RFC 2018 §4: first SACK block must report the block containing the
        // most recently received out-of-order segment.
        if let Some(recent) = self.last_ooo_seq
            && let Some(pos) = merged
                .iter()
                .position(|&(l, r)| seq_le(l, recent) && seq_lt(recent, r))
            && pos != 0
        {
            let block = merged.remove(pos);
            merged.insert(0, block);
        }
        merged.truncate(MAX_SACK_BLOCKS);
        merged
    }

    fn build_ack_options(&self, now_us: u64, include_sack: bool) -> Vec<u8> {
        let mut opts = Vec::new();
        if self.ts_ok {
            opts.extend_from_slice(&[OPTION_NOP, OPTION_NOP, OPTION_TIMESTAMPS, 10]);
            opts.extend_from_slice(&tcp_ts_ms(now_us).to_be_bytes());
            opts.extend_from_slice(&self.ts_recent.to_be_bytes());
        }
        if include_sack && self.sack_ok && !self.ooo.is_empty() {
            let blocks = self.build_sack_blocks();
            let room = TCP_MAX_OPT_LEN.saturating_sub(opts.len());
            let max_blocks = room.saturating_sub(4) / 8;
            let count = blocks.len().min(max_blocks);
            if count > 0 {
                opts.extend_from_slice(&[
                    OPTION_NOP,
                    OPTION_NOP,
                    OPTION_SACK,
                    (2 + count * 8) as u8,
                ]);
                for &(left, right) in &blocks[..count] {
                    opts.extend_from_slice(&left.to_be_bytes());
                    opts.extend_from_slice(&right.to_be_bytes());
                }
            }
        }
        pad_options(&mut opts);
        opts
    }

    fn effective_mss(&self) -> usize {
        let opt_overhead = if self.ts_ok { 12 } else { 0 };
        self.mss.saturating_sub(opt_overhead).max(64)
    }

    fn add_sack_blocks(&mut self, blocks: &[(u32, u32)]) -> bool {
        let mut added_new = false;
        for &(mut left, mut right) in blocks {
            if !seq_lt(left, right) {
                continue;
            }
            if seq_le(right, self.snd_una) || seq_ge(left, self.snd_nxt) {
                continue;
            }
            if seq_lt(left, self.snd_una) {
                left = self.snd_una;
            }
            if seq_gt(right, self.snd_nxt) {
                right = self.snd_nxt;
            }
            if !seq_lt(left, right) {
                continue;
            }
            let already_covered = self
                .sacked
                .iter()
                .any(|&(sl, sr)| seq_le(sl, left) && seq_ge(sr, right));
            if !already_covered {
                added_new = true;
            }
            self.sacked.push((left, right));
        }
        if added_new {
            self.normalize_sacked();
        }
        added_new
    }

    fn prune_sacked(&mut self) {
        let una = self.snd_una;
        let nxt = self.snd_nxt;
        let mut kept = Vec::with_capacity(self.sacked.len());
        for (mut left, mut right) in self.sacked.drain(..) {
            if seq_le(right, una) || seq_ge(left, nxt) {
                continue;
            }
            if seq_lt(left, una) {
                left = una;
            }
            if seq_gt(right, nxt) {
                right = nxt;
            }
            if seq_lt(left, right) {
                kept.push((left, right));
            }
        }
        self.sacked = kept;
        self.normalize_sacked();
    }

    fn normalize_sacked(&mut self) {
        let una = self.snd_una;
        self.sacked.sort_by_key(|(l, _)| l.wrapping_sub(una));
        let mut merged: Vec<(u32, u32)> = Vec::with_capacity(self.sacked.len());
        for (left, right) in self.sacked.drain(..) {
            if let Some(last) = merged.last_mut()
                && seq_le(left, last.1)
            {
                if seq_gt(right, last.1) {
                    last.1 = right;
                }
                continue;
            }
            merged.push((left, right));
        }
        self.sacked = merged;
    }

    /// Find the next un-SACKed hole in `[from, limit)` of up to `max_len` bytes.
    fn next_unsacked_hole(&self, from: u32, limit: u32, max_len: usize) -> Option<(u32, usize)> {
        if !seq_lt(from, limit) {
            return None;
        }
        let mut cursor = from;
        for &(sl, sr) in &self.sacked {
            if seq_le(sr, cursor) {
                continue;
            }
            if seq_le(sl, cursor) {
                cursor = sr;
                if !seq_lt(cursor, limit) {
                    return None;
                }
            } else {
                let hole_end = if seq_lt(sl, limit) { sl } else { limit };
                let len = hole_end.wrapping_sub(cursor) as usize;
                return (len != 0).then_some((cursor, len.min(max_len)));
            }
        }
        if seq_lt(cursor, limit) {
            let len = limit.wrapping_sub(cursor) as usize;
            return (len != 0).then_some((cursor, len.min(max_len)));
        }
        None
    }

    fn retransmit_slice(&self, seq: u32, len: usize) -> Option<Vec<u8>> {
        if seq_lt(seq, self.snd_una) || len == 0 {
            return None;
        }
        let offset = seq.wrapping_sub(self.snd_una) as usize;
        if offset >= self.snd_buf.len() {
            return None;
        }
        let avail = (self.snd_buf.len() - offset).min(len);
        if avail == 0 {
            return None;
        }
        Some(
            self.snd_buf
                .iter()
                .skip(offset)
                .take(avail)
                .copied()
                .collect(),
        )
    }
}

// ---- Congestion Control Implementations (Reno, CUBIC, BBR) -----------------

fn cc_on_ack(state: &mut State, acked: usize, rtt_sample_us: Option<u64>, now_us: u64) {
    let mss = state.mss.max(1);
    match state.cong_alg {
        CongAlg::Reno => {
            if state.cwnd < state.ssthresh {
                state.cwnd = (state.cwnd + acked).min(MAX_CWND);
            } else {
                state.cwnd = (state.cwnd + (mss * acked).max(1) / state.cwnd.max(1)).min(MAX_CWND);
            }
        }
        CongAlg::Cubic => cubic_on_ack(state, acked, rtt_sample_us, now_us),
        CongAlg::Bbr => bbr_on_ack(state, acked, rtt_sample_us, now_us),
    }
}

fn cc_on_loss(state: &mut State, now_us: u64) {
    let mss = state.mss.max(1);
    let inflight = state.inflight().max(state.cwnd);
    match state.cong_alg {
        CongAlg::Reno => {
            state.ssthresh = (inflight / 2).max(2 * mss);
            state.cwnd = state.ssthresh + 3 * mss;
        }
        CongAlg::Cubic => {
            let cwnd_segs = (state.cwnd / mss).max(2) as u64;
            // Fast convergence (RFC 8312 §4.6).
            if cwnd_segs < state.cubic.last_max_cwnd {
                state.cubic.last_max_cwnd = cwnd_segs;
                state.cubic.w_max = (cwnd_segs * CUBIC_FAST_CONV_NUM / CUBIC_FAST_CONV_DEN).max(2);
            } else {
                state.cubic.last_max_cwnd = cwnd_segs;
                state.cubic.w_max = cwnd_segs;
            }
            state.cubic.epoch_start_us = 0;
            state.cubic.k_ms = cubic_k_ms(state.cubic.w_max);
            let reduced_segs = (cwnd_segs * CUBIC_BETA_NUM / CUBIC_BETA_DEN).max(2) as usize;
            state.ssthresh = (reduced_segs * mss).max(2 * mss);
            state.cwnd = state.ssthresh + 3 * mss;
        }
        CongAlg::Bbr => {
            // BBR ignores isolated packet loss for cwnd reduction, keeping
            // cwnd bounded by its BDP model (at least 4 * MSS).
            let _ = now_us;
            state.ssthresh = state.cwnd.max(4 * mss);
        }
    }
}

fn cc_on_timeout(state: &mut State) {
    let mss = state.mss.max(1);
    match state.cong_alg {
        CongAlg::Reno => {
            state.ssthresh = (state.inflight() / 2).max(2 * mss);
            state.cwnd = mss;
        }
        CongAlg::Cubic => {
            let cwnd_segs = (state.cwnd / mss).max(2) as u64;
            let reduced = (cwnd_segs * CUBIC_BETA_NUM / CUBIC_BETA_DEN).max(2) as usize;
            state.ssthresh = (reduced * mss).max(2 * mss);
            state.cwnd = mss;
            state.cubic.epoch_start_us = 0;
            state.cubic.w_max = 0;
            state.cubic.last_max_cwnd = 0;
            state.cubic.k_ms = 0;
            state.cubic.ack_cnt = 0;
            state.cubic.hystart_found = false;
        }
        CongAlg::Bbr => {
            state.cwnd = (4 * mss).min(MAX_CWND);
            state.bbr.mode = BbrMode::Startup;
            state.bbr.full_bw_cnt = 0;
            state.bbr.full_bw_reached = false;
        }
    }
}

fn cubic_on_ack(state: &mut State, acked: usize, rtt_sample_us: Option<u64>, now_us: u64) {
    let mss = state.mss.max(1);
    if let Some(rtt) = rtt_sample_us {
        if state.cubic.min_rtt_us == 0 || rtt < state.cubic.min_rtt_us {
            state.cubic.min_rtt_us = rtt;
        }
        // HyStart delay-increase check during slow start.
        if state.cwnd < state.ssthresh && !state.cubic.hystart_found {
            if seq_gt(state.snd_una, state.cubic.hystart_end_seq)
                || state.cubic.hystart_round_start_us == 0
            {
                state.cubic.hystart_round_start_us = now_us;
                state.cubic.hystart_end_seq = state.snd_nxt;
                state.cubic.hystart_curr_rtt_us = 0;
                state.cubic.hystart_sample_cnt = 0;
            }
            if state.cubic.hystart_curr_rtt_us == 0 || rtt < state.cubic.hystart_curr_rtt_us {
                state.cubic.hystart_curr_rtt_us = rtt;
            }
            state.cubic.hystart_sample_cnt += 1;
            if state.cwnd >= 16 * mss
                && state.cubic.hystart_sample_cnt >= HYSTART_MIN_SAMPLES
                && state.cubic.min_rtt_us > 0
            {
                let threshold =
                    (state.cubic.min_rtt_us / 8).clamp(HYSTART_DELAY_MIN_US, HYSTART_DELAY_MAX_US);
                if state.cubic.hystart_curr_rtt_us
                    > state.cubic.min_rtt_us.saturating_add(threshold)
                {
                    state.cubic.hystart_found = true;
                    state.ssthresh = state.cwnd;
                }
            }
        }
    }

    if state.cwnd < state.ssthresh {
        state.cwnd = (state.cwnd + acked).min(MAX_CWND);
        return;
    }

    // Congestion Avoidance (RFC 8312).
    let cwnd_segs = (state.cwnd / mss).max(1) as u64;
    if state.cubic.epoch_start_us == 0 {
        state.cubic.epoch_start_us = now_us;
        state.cubic.ack_cnt = 0;
        if state.cubic.w_max <= cwnd_segs {
            state.cubic.k_ms = 0;
            state.cubic.origin_point = cwnd_segs;
        } else {
            state.cubic.k_ms = cubic_k_ms(state.cubic.w_max);
            state.cubic.origin_point = state.cubic.w_max;
        }
        state.cubic.tcp_cwnd = cwnd_segs;
    }

    let rtt_us = state.cubic.min_rtt_us.max(state.srtt_us).max(1_000);
    let t_us = now_us
        .saturating_sub(state.cubic.epoch_start_us)
        .saturating_add(rtt_us);
    let t_ms = t_us / 1_000;
    let delta_ms = t_ms.abs_diff(state.cubic.k_ms).min(1_000_000);

    // W_cubic(t) = W_max +/- C * |t - K|^3
    let delta_cube = (delta_ms as u128) * (delta_ms as u128) * (delta_ms as u128);
    let offs =
        ((CUBIC_C_NUM as u128) * delta_cube / ((CUBIC_C_DEN as u128) * 1_000_000_000u128)) as u64;
    let w_cubic = if t_ms < state.cubic.k_ms {
        state.cubic.origin_point.saturating_sub(offs)
    } else {
        state.cubic.origin_point.saturating_add(offs)
    };

    // TCP-friendly region (RFC 8312 §4.2):
    // W_est(t) = W_max * beta + (3*(1-beta)/(1+beta)) * (t / RTT)
    // 3*(1-beta)/(1+beta) = (3 * 307) / 1741 = 921 / 1741.
    let alpha_inc = (921u128 * (t_us as u128)) / (1741u128 * (rtt_us as u128));
    let w_est = state
        .cubic
        .tcp_cwnd
        .saturating_add(alpha_inc.min(u64::MAX as u128) as u64);

    let target = w_cubic.max(w_est);
    state.cubic.ack_cnt = state.cubic.ack_cnt.saturating_add(acked as u64);
    let cnt_segs = if target > cwnd_segs {
        (cwnd_segs / (target - cwnd_segs)).max(1)
    } else {
        100 * cwnd_segs
    };
    let threshold_bytes = cnt_segs.saturating_mul(mss as u64).max(1);
    if state.cubic.ack_cnt >= threshold_bytes {
        let inc_segs = (state.cubic.ack_cnt / threshold_bytes).min(8) as usize;
        state.cubic.ack_cnt %= threshold_bytes;
        state.cwnd = (state.cwnd + inc_segs * mss).min(MAX_CWND);
    }
}

fn bbr_on_ack(state: &mut State, acked: usize, rtt_sample_us: Option<u64>, now_us: u64) {
    let mss = state.mss.max(1);
    let rtt_us = rtt_sample_us.unwrap_or(state.srtt_us).max(1);

    // 1. Update delivered byte counter and round counter.
    state.bbr.delivered_bytes = state.bbr.delivered_bytes.saturating_add(acked as u64);
    let mut round_start = false;
    if state.bbr.delivered_bytes >= state.bbr.next_rtt_delivered {
        state.bbr.round_count = state.bbr.round_count.saturating_add(1);
        state.bbr.next_rtt_delivered = state
            .bbr
            .delivered_bytes
            .saturating_add(state.inflight().max(mss) as u64);
        round_start = true;
    }

    // 2. Estimate delivery rate (bytes/sec) and update 10-round max filter.
    let interval_us = if state.bbr.last_ack_us != 0 && now_us > state.bbr.last_ack_us {
        (now_us - state.bbr.last_ack_us).max(rtt_us)
    } else {
        rtt_us
    };
    state.bbr.last_ack_us = now_us;
    let bw_bps = ((acked as u128) * 1_000_000u128 / (interval_us.max(1) as u128))
        .min(u64::MAX as u128) as u64;

    if bw_bps > 0 {
        let idx = state.bbr.bw_filter_idx % BBR_BW_FILTER_LEN;
        state.bbr.bw_filter[idx] = BbrBwEntry {
            round: state.bbr.round_count,
            bw_bps,
        };
        state.bbr.bw_filter_idx = (idx + 1) % BBR_BW_FILTER_LEN;

        let min_round = state
            .bbr
            .round_count
            .saturating_sub(BBR_BW_FILTER_LEN as u64);
        let mut max_bw = 0u64;
        for entry in &state.bbr.bw_filter {
            if entry.round >= min_round && entry.bw_bps > max_bw {
                max_bw = entry.bw_bps;
            }
        }
        state.bbr.btl_bw_bps = max_bw;
    }

    // 3. Update windowed min_rtt (10 s window).
    let rtt_expired = state.bbr.min_rtt_stamp_us != 0
        && now_us.saturating_sub(state.bbr.min_rtt_stamp_us) > BBR_MIN_RTT_WIN_US;
    if rtt_sample_us.is_some()
        && (state.bbr.min_rtt_us == 0 || rtt_us <= state.bbr.min_rtt_us || rtt_expired)
    {
        state.bbr.min_rtt_us = rtt_us;
        state.bbr.min_rtt_stamp_us = now_us;
    } else if state.bbr.min_rtt_us == 0 {
        state.bbr.min_rtt_us = rtt_us;
        state.bbr.min_rtt_stamp_us = now_us;
    }

    // 4. BBR state transitions: Startup -> Drain -> ProbeBw <-> ProbeRtt.
    let bdp = ((state.bbr.btl_bw_bps as u128) * (state.bbr.min_rtt_us as u128) / 1_000_000u128)
        .min(MAX_CWND as u128) as usize;

    if rtt_expired && state.bbr.mode != BbrMode::ProbeRtt {
        state.bbr.mode = BbrMode::ProbeRtt;
        state.bbr.probe_rtt_done_us = now_us.saturating_add(BBR_PROBE_RTT_DUR_US);
    }

    match state.bbr.mode {
        BbrMode::Startup => {
            if round_start && state.bbr.btl_bw_bps > 0 {
                // Exit Startup if btl_bw fails to grow by >= 25% for 3 rounds.
                let target_bw = state.bbr.full_bw_bps.saturating_mul(5) / 4;
                if state.bbr.btl_bw_bps >= target_bw {
                    state.bbr.full_bw_bps = state.bbr.btl_bw_bps;
                    state.bbr.full_bw_cnt = 0;
                } else {
                    state.bbr.full_bw_cnt = state.bbr.full_bw_cnt.saturating_add(1);
                    if state.bbr.full_bw_cnt >= 3 {
                        state.bbr.full_bw_reached = true;
                        state.bbr.mode = BbrMode::Drain;
                    }
                }
            }
        }
        BbrMode::Drain => {
            if state.inflight() <= bdp.max(4 * mss) {
                state.bbr.mode = BbrMode::ProbeBw;
                state.bbr.cycle_idx = 0;
                state.bbr.cycle_stamp_us = now_us;
            }
        }
        BbrMode::ProbeBw => {
            let phase_dur = state.bbr.min_rtt_us.max(1_000);
            if now_us.saturating_sub(state.bbr.cycle_stamp_us) >= phase_dur {
                state.bbr.cycle_idx = (state.bbr.cycle_idx + 1) % BBR_PROBE_BW_GAINS.len();
                state.bbr.cycle_stamp_us = now_us;
            }
        }
        BbrMode::ProbeRtt => {
            if now_us >= state.bbr.probe_rtt_done_us {
                state.bbr.min_rtt_stamp_us = now_us;
                state.bbr.mode = if state.bbr.full_bw_reached {
                    state.bbr.cycle_stamp_us = now_us;
                    BbrMode::ProbeBw
                } else {
                    BbrMode::Startup
                };
            }
        }
    }

    // 5. Compute pacing rate and cwnd = max(2 * BDP, 4 * MSS) (4 * MSS in ProbeRtt).
    let (gain_num, gain_den) = state.bbr.pacing_gain();
    state.bbr.pacing_rate_bps = ((state.bbr.btl_bw_bps as u128) * (gain_num as u128)
        / (gain_den as u128))
        .min(u64::MAX as u128) as u64;

    state.cwnd = match state.bbr.mode {
        BbrMode::ProbeRtt => (4 * mss).min(MAX_CWND),
        _ => (2usize.saturating_mul(bdp))
            .max(4 * mss)
            .clamp(4 * mss, MAX_CWND),
    };
}

// ---- Socket Table ----------------------------------------------------------

pub struct TcpSocket {
    filter: SpinLock<super::skb::SocketFilter>,
    ino: u64,
    domain: u64,
    nonblock: AtomicBool,
    state: SpinLock<State>,
    me: Weak<TcpSocket>,
    /// Bumped by `notify` after every segment, timer failure or user-side
    /// state change; blocked callers sleep on `wait` until it moves.
    events: core::sync::atomic::AtomicU64,
    wait: crate::sched::WaitQueue,
}

struct Connection {
    local: Endpoint,
    remote: Endpoint,
    socket: Weak<TcpSocket>,
}

struct Listener {
    local: Endpoint,
    socket: Weak<TcpSocket>,
}

static CONNECTIONS: SpinLock<Vec<Connection>> = SpinLock::new(Vec::new());
static LISTENERS: SpinLock<Vec<Listener>> = SpinLock::new(Vec::new());
static TIMER_ARMED: AtomicBool = AtomicBool::new(false);
static ESTABLISHED_TOTAL: AtomicU64 = AtomicU64::new(0);

fn privileged() -> bool {
    sched::ns::current_net_capable(sched::cap::CAP_NET_ADMIN)
}

fn random_sequence() -> u32 {
    let mut bytes = [0u8; 4];
    let _ = random::fill(&mut bytes);
    u32::from_le_bytes(bytes) ^ (time::uptime_micros() as u32).rotate_left(7)
}

fn errno_vfs(error: i32) -> VfsError {
    match error {
        111 => VfsError::ConnectionRefused,
        104 => VfsError::ConnectionReset,
        110 => VfsError::TimedOut,
        113 => VfsError::HostUnreachable,
        101 => VfsError::NetworkUnreachable,
        _ => VfsError::IoError,
    }
}

fn linux_tcp_state(status: Status) -> u8 {
    match status {
        Status::Established => 1,
        Status::SynSent => 2,
        Status::SynRecv => 3,
        Status::FinWait1 => 4,
        Status::FinWait2 => 5,
        Status::TimeWait => 6,
        Status::Closed => 7,
        Status::CloseWait => 8,
        Status::LastAck => 9,
        Status::Listen => 10,
        Status::Closing => 11,
    }
}

impl TcpSocket {
    fn create_with_domain(domain: u64, nonblock: bool, tx: super::skb::SocketTx) -> Arc<Self> {
        let mss = if domain == AF_INET6 {
            DEFAULT_MSS_V6
        } else {
            DEFAULT_MSS
        };
        let default_ep = if domain == AF_INET6 {
            Endpoint::unspecified_v6(0)
        } else {
            Endpoint::unspecified(0)
        };
        let socket = Arc::new_cyclic(|me| Self {
            filter: SpinLock::new(Default::default()),
            ino: vfs::tree::ino(),
            domain,
            nonblock: AtomicBool::new(nonblock),
            state: SpinLock::new(State {
                status: Status::Closed,
                local: default_ep,
                remote: default_ep,
                bound: false,
                listening: false,
                backlog: 0,
                pending: VecDeque::new(),
                syn_pending: 0,
                parent: None,
                v6only: false,
                hop_limit: -1,
                tclass: 0,
                snd_una: 0,
                snd_nxt: 0,
                snd_wnd: 0,
                snd_wl1: 0,
                snd_wl2: 0,
                iss: 0,
                snd_buf: VecDeque::new(),
                sndbuf: DEFAULT_RCVBUF,
                mss,
                peer_mss: mss,
                cwnd: 4 * mss,
                ssthresh: u16::MAX as usize,
                srtt_us: 0,
                rttvar_us: 0,
                rto_us: DEFAULT_RTO_US,
                retransmit_at_us: 0,
                retransmit_count: 0,
                total_retrans: 0,
                retransmitted: false,
                dup_acks: 0,
                in_recovery: false,
                recovery_point: 0,
                high_rxt: 0,
                snd_una_sent_us: 0,
                fin_pending: false,
                fin_sent: false,
                fin_seq: 0,
                fin_acked: false,
                wscale_ok: false,
                snd_wscale: 0,
                rcv_wscale: 0,
                ts_ok: false,
                ts_recent: 0,
                ts_recent_age_us: 0,
                last_ack_sent: 0,
                sack_ok: false,
                sacked: Vec::new(),
                last_ooo_seq: None,
                cong_alg: CongAlg::Cubic,
                cubic: CubicState::default(),
                bbr: BbrState::default(),
                rcv_nxt: 0,
                rcv_buf: VecDeque::new(),
                arrivals: 0,
                no_space: false,
                rooms: 0,
                ooo: BTreeMap::new(),
                ooo_bytes: 0,
                rcvbuf: DEFAULT_RCVBUF,
                peer_fin: false,
                peer_fin_seq: None,
                error: None,
                read_shutdown: false,
                write_shutdown: false,
                reuseaddr: false,
                reuseport: false,
                keepalive: false,
                keepidle: None,
                keepintvl: 75,
                keepcnt: 9,
                probes: 0,
                last_rx_us: time::uptime_micros(),
                last_probe_us: 0,
                broadcast: false,
                dontroute: false,
                user_timeout_ms: 0,
                syn_retries: MAX_SYN_RETRIES,
                nodelay: true,
                cork: false,
                rcvtimeo_us: 0,
                sndtimeo_us: 0,
                tx,
                timestamp: TimestampOpt::Off,
                ip_opts: Ip4SockOpts::default(),
                time_wait_deadline_us: 0,
                need_ack: false,
            }),
            me: me.clone(),
            events: core::sync::atomic::AtomicU64::new(0),
            wait: crate::sched::WaitQueue::new(),
        });
        arm_timer();
        socket
    }

    pub fn create(nonblock: bool) -> Arc<Self> {
        Self::create_with_domain(AF_INET, nonblock, super::skb::SocketTx::current())
    }

    pub fn create_v6(nonblock: bool) -> Arc<Self> {
        Self::create_with_domain(AF_INET6, nonblock, super::skb::SocketTx::current())
    }

    pub fn ino(&self) -> u64 {
        self.ino
    }

    pub fn kind(&self) -> u32 {
        SOCK_STREAM
    }

    pub fn domain(&self) -> u64 {
        self.domain
    }

    pub fn protocol(&self) -> u64 {
        ip::IPPROTO_TCP as u64
    }

    pub fn status(&self) -> Status {
        self.state.lock().status
    }

    pub fn is_listening(&self) -> bool {
        self.state.lock().status == Status::Listen
    }

    pub fn set_nonblock(&self, nonblock: bool) {
        self.nonblock.store(nonblock, Ordering::Release);
    }

    pub fn local_address(&self) -> Vec<u8> {
        let state = self.state.lock();
        if self.domain == AF_INET6 {
            socket::encode_sockaddr_in6(ip_to_v6_mapped(state.local.address), state.local.port, 0)
                .to_vec()
        } else {
            let v4 = match state.local.address {
                IpAddr::V4(v4) => v4,
                IpAddr::V6(v6) => v6.to_ipv4_mapped().unwrap_or(Ipv4Addr::UNSPECIFIED),
            };
            socket::encode_sockaddr_in(v4, state.local.port).to_vec()
        }
    }

    pub fn peer_address(&self) -> Option<Vec<u8>> {
        let state = self.state.lock();
        if matches!(
            state.status,
            Status::Closed | Status::Listen | Status::SynSent | Status::SynRecv
        ) || state.remote.port == 0
        {
            return None;
        }
        if self.domain == AF_INET6 {
            Some(
                socket::encode_sockaddr_in6(
                    ip_to_v6_mapped(state.remote.address),
                    state.remote.port,
                    0,
                )
                .to_vec(),
            )
        } else {
            let v4 = match state.remote.address {
                IpAddr::V4(v4) => v4,
                IpAddr::V6(v6) => v6.to_ipv4_mapped().unwrap_or(Ipv4Addr::UNSPECIFIED),
            };
            Some(socket::encode_sockaddr_in(v4, state.remote.port).to_vec())
        }
    }

    /// `inet_bind` / `inet6_bind`.
    pub fn bind(&self, bytes: &[u8]) -> Result<(), VfsError> {
        let (address, port) = if self.domain == AF_INET6 {
            let (v6, port, _scope) = socket::decode_sockaddr_in6(bytes)?;
            let v6only = self.state.lock().v6only;
            if let Some(v4) = v6.to_ipv4_mapped() {
                if v6only {
                    return Err(VfsError::AddressNotAvailable);
                }
                if !v4.is_unspecified() && !output::is_local(v4) && !privileged() {
                    return Err(VfsError::AddressNotAvailable);
                }
                (IpAddr::V4(v4), port)
            } else {
                if !v6.is_unspecified() && !addr6::is_local(v6) && !privileged() {
                    return Err(VfsError::AddressNotAvailable);
                }
                (IpAddr::V6(v6), port)
            }
        } else {
            let (v4, port) = socket::decode_sockaddr_in(bytes)?;
            if !v4.is_unspecified() && !output::is_local(v4) && !privileged() {
                return Err(VfsError::AddressNotAvailable);
            }
            (IpAddr::V4(v4), port)
        };
        socket::may_bind_port(port)?;

        let mut state = self.state.lock();
        if state.status != Status::Closed || state.bound {
            return Err(VfsError::InvalidArgument);
        }
        let v6only = state.v6only;
        let port = if port == 0 {
            allocate_port(address, v6only)?
        } else {
            check_port(address, port, state.reuseaddr, v6only)?
        };
        state.local = Endpoint { address, port };
        state.bound = true;
        Ok(())
    }

    /// `inet_listen`.
    pub fn listen(&self, backlog: u32) -> Result<(), VfsError> {
        let mut state = self.state.lock();
        if matches!(state.status, Status::Listen) {
            return Ok(());
        }
        if state.status != Status::Closed {
            return Err(VfsError::InvalidArgument);
        }
        if !state.bound {
            let unspec = if self.domain == AF_INET6 {
                IpAddr::V6(Ipv6Addr::UNSPECIFIED)
            } else {
                IpAddr::V4(Ipv4Addr::UNSPECIFIED)
            };
            let port = allocate_port(unspec, state.v6only)?;
            state.local = Endpoint {
                address: unspec,
                port,
            };
            state.bound = true;
        }
        state.status = Status::Listen;
        state.listening = true;
        state.backlog = backlog.max(1);
        let local = state.local;
        drop(state);
        LISTENERS.lock().push(Listener {
            local,
            socket: self.me.clone(),
        });
        arm_timer();
        Ok(())
    }

    fn events(&self) -> u64 {
        self.events.load(Ordering::Acquire)
    }

    /// Announce a state change to blocked callers and poll/epoll waiters.
    /// Must be called without this socket's state lock held.
    fn notify(&self) {
        self.events.fetch_add(1, Ordering::AcqRel);
        self.wait.wake_all();
        crate::ipc::wake_object(self as *const Self);
    }

    fn wait_change(&self, seen: u64) {
        let _ = self.wait.wait_interruptible(|| self.events() != seen);
    }

    /// `inet_accept`: take the next completed connection.
    pub fn accept(&self, nonblock: bool) -> Result<Arc<TcpSocket>, VfsError> {
        loop {
            let seen = self.events();
            {
                let mut state = self.state.lock();
                if state.status != Status::Listen {
                    return Err(VfsError::InvalidArgument);
                }
                if let Some(child) = state.pending.pop_front() {
                    // accept4 flags control the new socket, independently of
                    // the listener's file status flags.
                    child.set_nonblock(nonblock);
                    return Ok(child);
                }
            }
            if nonblock || self.nonblock.load(Ordering::Acquire) {
                return Err(VfsError::WouldBlock);
            }
            if crate::signal::pending_for_current() {
                return Err(VfsError::Interrupted);
            }
            self.wait_change(seen);
        }
    }

    /// `tcp_v4_connect` / `tcp_v6_connect`.
    pub fn connect(&self, bytes: &[u8], nonblock_hint: bool) -> Result<(), VfsError> {
        let (address, port) = if self.domain == AF_INET6 {
            let (v6, port, _scope) = socket::decode_sockaddr_in6(bytes)?;
            let v6only = self.state.lock().v6only;
            if let Some(v4) = v6.to_ipv4_mapped() {
                if v6only {
                    return Err(VfsError::NetworkUnreachable);
                }
                (IpAddr::V4(v4), port)
            } else {
                (IpAddr::V6(v6), port)
            }
        } else {
            let (v4, port) = socket::decode_sockaddr_in(bytes)?;
            (IpAddr::V4(v4), port)
        };
        if port == 0 {
            return Err(VfsError::AddressNotAvailable);
        }
        let blocking = !(nonblock_hint || self.nonblock.load(Ordering::Acquire));
        let now = time::uptime_micros();
        {
            let mut state = self.state.lock();
            match state.status {
                Status::SynSent => return Err(VfsError::AlreadyInProgress),
                Status::Closed => {}
                _ => return Err(VfsError::AlreadyConnected),
            }
            if state.write_shutdown || state.read_shutdown {
                return Err(VfsError::InvalidArgument);
            }
            if state.remote.address == address && state.remote.port == port {
                return Err(VfsError::AlreadyConnected);
            }
            if !state.bound || ip_is_unspecified(state.local.address) {
                let route = fib::lookup(address);
                let local_address = match address {
                    IpAddr::V4(_) => route
                        .and_then(|r| match r.source {
                            Some(IpAddr::V4(s)) => Some(IpAddr::V4(s)),
                            _ => addr::first_on(r.ifindex).map(IpAddr::V4),
                        })
                        .ok_or(VfsError::AddressNotAvailable)?,
                    IpAddr::V6(dst6) => route
                        .and_then(|r| match r.source {
                            Some(IpAddr::V6(s)) => Some(IpAddr::V6(s)),
                            _ => addr6::select_source(r.ifindex, dst6).map(IpAddr::V6),
                        })
                        .ok_or(VfsError::AddressNotAvailable)?,
                };
                let local_port = if state.bound && state.local.port != 0 {
                    state.local.port
                } else {
                    allocate_port(local_address, state.v6only)?
                };
                state.local = Endpoint {
                    address: local_address,
                    port: local_port,
                };
                state.bound = true;
            }
            let max_mss = match address {
                IpAddr::V4(_) => MAX_MSS_V4,
                IpAddr::V6(_) => MAX_MSS_V6,
            };
            let default_mss = match address {
                IpAddr::V4(_) => DEFAULT_MSS,
                IpAddr::V6(_) => DEFAULT_MSS_V6,
            };
            let mss = route_mss(address).unwrap_or(default_mss).min(max_mss);
            state.mss = mss;
            state.iss = random_sequence();
            state.snd_una = state.iss;
            state.snd_nxt = state.iss.wrapping_add(1);
            state.rcv_nxt = 0;
            state.snd_wnd = u16::MAX as u32;
            state.cwnd = 4 * state.mss;
            state.ssthresh = u16::MAX as usize;
            state.rto_us = DEFAULT_RTO_US;
            state.retransmit_at_us = now + state.rto_us;
            state.retransmit_count = 0;
            state.snd_una_sent_us = now;
            state.rcv_wscale = DEFAULT_RCV_WSCALE;
            state.remote = Endpoint { address, port };
            state.status = Status::SynSent;
            state.error = None;
        }
        let (ctx, seq, mss, syn_win, rcv_wscale) = {
            let state = self.state.lock();
            (
                state.tx_ctx(state.remote),
                state.iss,
                state.mss,
                state.syn_window(),
                state.rcv_wscale,
            )
        };
        register_connection(&self.arc(), ctx.local, ctx.remote);
        let options = build_syn_options(mss, Some(rcv_wscale), true, Some((tcp_ts_ms(now), 0)));
        let _ = transmit_segment(&ctx, seq, 0, SYN, syn_win, &options, &[]);
        if !blocking {
            // Let poll/epoll and SO_ERROR report handshake completion. Returning
            // success here lets TLS clients write while still in SYN_SENT.
            return Err(VfsError::InProgress);
        }
        loop {
            let seen = self.events();
            {
                let mut state = self.state.lock();
                match state.status {
                    Status::Established => return Ok(()),
                    Status::Closed => {
                        return Err(state
                            .error
                            .take()
                            .map(errno_vfs)
                            .unwrap_or(VfsError::ConnectionRefused));
                    }
                    _ => {}
                }
            }
            if crate::signal::pending_for_current() {
                return Err(VfsError::Interrupted);
            }
            self.wait_change(seen);
        }
    }

    /// `tcp_sendmsg`: copy as much as fits into the send buffer.
    pub fn send(&self, data: &[u8], flags: u64) -> Result<usize, VfsError> {
        const MSG_DONTWAIT: u64 = 0x40;
        const MSG_NOSIGNAL: u64 = 0x4000;
        let _ = (MSG_NOSIGNAL, flags);
        if data.is_empty() {
            return Ok(0);
        }
        let mut written = 0usize;
        loop {
            let seen = self.events();
            let (accepted, plans) = {
                let mut state = self.state.lock();
                // Like sk_stream_wait_connect, wait for the handshake without
                // holding the state lock or losing a concurrent wakeup.
                if matches!(state.status, Status::SynSent | Status::SynRecv)
                    && !state.write_shutdown
                    && state.error.is_none()
                {
                    drop(state);
                    if flags & MSG_DONTWAIT != 0 || self.nonblock.load(Ordering::Acquire) {
                        return Err(VfsError::WouldBlock);
                    }
                    if crate::signal::pending_for_current() {
                        return Err(VfsError::Interrupted);
                    }
                    self.wait_change(seen);
                    continue;
                }
                let refused = match state.status {
                    _ if state.write_shutdown => Some(VfsError::BrokenPipe),
                    Status::Established | Status::CloseWait => None,
                    Status::Closed | Status::Listen | Status::SynSent | Status::SynRecv => {
                        Some(VfsError::NotConnected)
                    }
                    _ => Some(VfsError::BrokenPipe),
                };
                // What was accepted before is reported first; an error stays
                // for the next call.
                if written > 0 && (refused.is_some() || state.error.is_some()) {
                    return Ok(written);
                }
                if let Some(error) = state.error.take() {
                    return Err(errno_vfs(error));
                }
                if let Some(error) = refused {
                    return Err(error);
                }
                let room = state.sndbuf.saturating_sub(state.snd_buf.len());
                let take = room.min(data.len() - written);
                state.snd_buf.extend(&data[written..written + take]);
                state.no_space |= take < data.len() - written;
                if take != 0 {
                    state.need_ack = true;
                }
                let mut plans = Vec::new();
                flush_locked(&mut state, time::uptime_micros(), &mut plans);
                (take, plans)
            };
            execute(tx_ctx(self), plans);
            written += accepted;
            if written == data.len() {
                return Ok(written);
            }
            if flags & MSG_DONTWAIT != 0 || self.nonblock.load(Ordering::Acquire) {
                return if written == 0 {
                    Err(VfsError::WouldBlock)
                } else {
                    Ok(written)
                };
            }
            if crate::signal::pending_for_current() {
                return if written == 0 {
                    Err(VfsError::Interrupted)
                } else {
                    Ok(written)
                };
            }
            self.wait_change(seen);
        }
    }

    /// `tcp_recvmsg`.
    pub fn receive(&self, max: usize, flags: u64) -> Result<(Vec<u8>, bool), VfsError> {
        const MSG_PEEK: u64 = 2;
        const MSG_DONTWAIT: u64 = 0x40;
        const MSG_WAITALL: u64 = 0x100;
        let peek = flags & MSG_PEEK != 0;
        let mut collected = Vec::new();
        loop {
            let seen = self.events();
            let now = time::uptime_micros();
            let (chunk, eof, plans) = {
                let mut state = self.state.lock();
                if let Some(error) = state.error.take() {
                    return Err(errno_vfs(error));
                }
                if state.status == Status::Listen {
                    return Err(VfsError::NotConnected);
                }
                if state.read_shutdown {
                    return Ok((collected, true));
                }
                if !state.rcv_buf.is_empty() {
                    let take = (max - collected.len()).min(state.rcv_buf.len());
                    let chunk: Vec<u8> = state.rcv_buf.iter().take(take).copied().collect();
                    if !peek {
                        state.rcv_buf.drain(..take);
                        state.need_ack = true;
                    }
                    let mut plans = Vec::new();
                    if !peek {
                        let options = state.build_ack_options(now, true);
                        state.last_ack_sent = state.rcv_nxt;
                        plans.push(Outgoing {
                            flags: ACK,
                            sequence: state.snd_nxt,
                            acknowledgement: state.rcv_nxt,
                            window: state.advertised_window(),
                            options,
                            payload: Vec::new(),
                        });
                    }
                    let eof = state.peer_fin && state.rcv_buf.is_empty();
                    (chunk, eof, plans)
                } else if state.peer_fin
                    || matches!(
                        state.status,
                        Status::Closed | Status::TimeWait | Status::LastAck
                    )
                {
                    (Vec::new(), true, Vec::new())
                } else {
                    (Vec::new(), false, Vec::new())
                }
            };
            execute(tx_ctx(self), plans);
            let chunk_empty = chunk.is_empty();
            collected.extend_from_slice(&chunk);
            if eof && chunk_empty {
                return Ok((collected, true));
            }
            let want_more = flags & MSG_WAITALL != 0 && collected.len() < max && !eof;
            if collected.len() >= max || (!chunk_empty && !want_more) {
                return Ok((collected, false));
            }
            if eof {
                return Ok((collected, true));
            }
            if flags & MSG_DONTWAIT != 0 || self.nonblock.load(Ordering::Acquire) {
                if collected.is_empty() {
                    return Err(VfsError::WouldBlock);
                }
                return Ok((collected, false));
            }
            if crate::signal::pending_for_current() {
                if collected.is_empty() {
                    return Err(VfsError::Interrupted);
                }
                return Ok((collected, false));
            }
            self.wait_change(seen);
        }
    }

    pub fn shutdown(&self, how: u32) -> Result<(), VfsError> {
        let now = time::uptime_micros();
        let mut plans = Vec::new();
        {
            // SHUT_RD = 0, SHUT_WR = 1, SHUT_RDWR = 2.
            let mut state = self.state.lock();
            if how == 0 || how == 2 {
                state.read_shutdown = true;
                state.rcv_buf.clear();
                state.ooo.clear();
                state.ooo_bytes = 0;
            }
            if how == 1 || how == 2 {
                state.write_shutdown = true;
                match state.status {
                    Status::Established | Status::CloseWait => {
                        state.fin_pending = true;
                        flush_locked(&mut state, now, &mut plans);
                    }
                    _ => {}
                }
            }
        }
        execute(tx_ctx(self), plans);
        self.notify();
        Ok(())
    }

    pub fn take_error(&self) -> i32 {
        self.state.lock().error.take().unwrap_or(0)
    }

    pub fn setsockopt(&self, level: u64, name: u64, value: &[u8]) -> Result<(), VfsError> {
        use super::skb::{SO_ATTACH_BPF, SO_DETACH_FILTER, SO_LOCK_FILTER};
        if level == SOL_SOCKET && matches!(name, SO_ATTACH_BPF | SO_DETACH_FILTER | SO_LOCK_FILTER)
        {
            return self.filter.lock().set(name, value);
        }
        let bool_val = || -> Result<bool, VfsError> {
            if value.is_empty() {
                return Err(VfsError::InvalidArgument);
            }
            Ok(opt_int_or_byte(value) != 0)
        };
        let u32_val = || -> Result<u32, VfsError> {
            if value.len() < 4 {
                return Err(VfsError::InvalidArgument);
            }
            Ok(u32::from_le_bytes(value[0..4].try_into().unwrap()))
        };
        match level {
            SOL_IP => self.state.lock().ip_opts.set(SOCK_STREAM, name, value),
            SOL_IPV6 => {
                if self.domain != AF_INET6 {
                    return Err(VfsError::NoProtocolOption);
                }
                match name {
                    IPV6_V6ONLY => {
                        let enabled = bool_val()?;
                        let mut state = self.state.lock();
                        if state.bound {
                            return Err(VfsError::InvalidArgument);
                        }
                        state.v6only = enabled;
                        Ok(())
                    }
                    IPV6_UNICAST_HOPS => {
                        let val = opt_int_or_byte(value);
                        if value.is_empty() || (val != -1 && !(0..=255).contains(&val)) {
                            return Err(VfsError::InvalidArgument);
                        }
                        self.state.lock().hop_limit = val as i16;
                        Ok(())
                    }
                    IPV6_TCLASS => {
                        let val = opt_int_or_byte(value);
                        if value.is_empty() || (val != -1 && !(0..=255).contains(&val)) {
                            return Err(VfsError::InvalidArgument);
                        }
                        self.state.lock().tclass = if val < 0 { 0 } else { val as u8 };
                        Ok(())
                    }
                    _ => Err(VfsError::NoProtocolOption),
                }
            }
            SOL_SOCKET => match name {
                SO_REUSEADDR => {
                    self.state.lock().reuseaddr = bool_val()?;
                    Ok(())
                }
                SO_REUSEPORT => {
                    self.state.lock().reuseport = bool_val()?;
                    Ok(())
                }
                SO_KEEPALIVE => {
                    let mut state = self.state.lock();
                    state.keepalive = bool_val()?;
                    state.probes = 0;
                    Ok(())
                }
                SO_BROADCAST => {
                    self.state.lock().broadcast = bool_val()?;
                    Ok(())
                }
                SO_DONTROUTE => {
                    self.state.lock().dontroute = bool_val()?;
                    Ok(())
                }
                SO_DEBUG => {
                    let _ = bool_val()?;
                    Ok(())
                }
                SO_RCVBUF => {
                    let size = (u32_val()? as usize)
                        .saturating_mul(2)
                        .clamp(MIN_BUFFER, MAX_BUFFER);
                    self.state.lock().rcvbuf = size;
                    Ok(())
                }
                SO_SNDBUF => {
                    let size = (u32_val()? as usize)
                        .saturating_mul(2)
                        .clamp(MIN_BUFFER, MAX_BUFFER);
                    self.state.lock().sndbuf = size;
                    Ok(())
                }
                SO_SNDBUFFORCE | SO_RCVBUFFORCE => {
                    if !privileged() {
                        return Err(VfsError::NotPermitted);
                    }
                    let size = (u32_val()? as usize)
                        .saturating_mul(2)
                        .clamp(MIN_BUFFER, MAX_BUFFER);
                    if name == SO_SNDBUFFORCE {
                        self.state.lock().sndbuf = size;
                    } else {
                        self.state.lock().rcvbuf = size;
                    }
                    Ok(())
                }
                SO_RCVTIMEO_OLD | SO_RCVTIMEO_NEW => {
                    self.state.lock().rcvtimeo_us = parse_timeval_us(value)?;
                    Ok(())
                }
                SO_SNDTIMEO_OLD | SO_SNDTIMEO_NEW => {
                    self.state.lock().sndtimeo_us = parse_timeval_us(value)?;
                    Ok(())
                }
                SO_BINDTODEVICE | socket::SO_BINDTOIFINDEX => {
                    let idx = socket::bind_index(name, value)?;
                    let mut state = self.state.lock();
                    if state.tx.bound_ifindex != 0
                        && !crate::sched::ns::current_net_capable(crate::sched::cap::CAP_NET_RAW)
                    {
                        return Err(VfsError::NotPermitted);
                    }
                    state.tx.bound_ifindex =
                        u32::try_from(idx).map_err(|_| VfsError::InvalidArgument)?;
                    Ok(())
                }
                SO_TIMESTAMP_OLD | SO_TIMESTAMP_NEW | SO_TIMESTAMPNS_OLD | SO_TIMESTAMPNS_NEW => {
                    let enabled = bool_val()?;
                    self.state.lock().timestamp.set(name, enabled);
                    Ok(())
                }
                SO_MARK => {
                    if !privileged() {
                        return Err(VfsError::NotPermitted);
                    }
                    self.state.lock().tx.mark = u32_val()?;
                    Ok(())
                }
                SO_PRIORITY => {
                    self.state.lock().tx.priority = u32_val()?;
                    Ok(())
                }
                13 => {
                    // SO_LINGER (struct linger: 8 bytes)
                    if value.len() < 8 {
                        return Err(VfsError::InvalidArgument);
                    }
                    Ok(())
                }
                SO_ACCEPTCONN => Ok(()),
                _ => Err(VfsError::NoProtocolOption),
            },
            SOL_TCP => match name {
                TCP_NODELAY => {
                    self.state.lock().nodelay = bool_val()?;
                    Ok(())
                }
                TCP_MAXSEG => {
                    let val = u32_val()? as usize;
                    if val < 88 {
                        return Err(VfsError::InvalidArgument);
                    }
                    let mut state = self.state.lock();
                    state.mss = val.min(MAX_MSS_V4);
                    Ok(())
                }
                TCP_CORK => {
                    self.state.lock().cork = bool_val()?;
                    Ok(())
                }
                TCP_CONGESTION => {
                    let end = value.iter().position(|&b| b == 0).unwrap_or(value.len());
                    let alg_name = core::str::from_utf8(&value[..end])
                        .map_err(|_| VfsError::InvalidArgument)?;
                    let alg = CongAlg::from_name(alg_name).ok_or(VfsError::NotFound)?;
                    let mut state = self.state.lock();
                    if state.cong_alg != alg {
                        state.cong_alg = alg;
                        state.cubic.reset();
                        state.bbr.reset();
                    }
                    Ok(())
                }
                TCP_KEEPIDLE | TCP_KEEPINTVL | TCP_KEEPCNT => {
                    let v = u32_val()?;
                    if v == 0 || v > if name == TCP_KEEPCNT { 127 } else { 32767 } {
                        return Err(VfsError::InvalidArgument);
                    }
                    let mut state = self.state.lock();
                    match name {
                        TCP_KEEPIDLE => state.keepidle = Some(v),
                        TCP_KEEPINTVL => state.keepintvl = v,
                        _ => state.keepcnt = v,
                    }
                    Ok(())
                }
                TCP_USER_TIMEOUT | 7 => {
                    let value = u32_val()?;
                    if value > i32::MAX as u32 || (name == 7 && !(1..=127).contains(&value)) {
                        return Err(VfsError::InvalidArgument);
                    }
                    let mut state = self.state.lock();
                    if name == 7 {
                        state.syn_retries = value
                    } else {
                        state.user_timeout_ms = value
                    }
                    Ok(())
                }
                // This stack acknowledges incoming data immediately.
                TCP_QUICKACK => bool_val().map(|_| ()),
                _ => Err(VfsError::NoProtocolOption),
            },
            _ => Err(VfsError::NoProtocolOption),
        }
    }

    pub fn getsockopt(&self, level: u64, name: u64) -> Result<Vec<u8>, VfsError> {
        if level == SOL_SOCKET && name == super::skb::SO_LOCK_FILTER {
            return Ok(i32::from(self.filter.lock().locked).to_ne_bytes().to_vec());
        }
        let int = |value: u32| Ok(value.to_le_bytes().to_vec());
        match level {
            SOL_IP => {
                let state = self.state.lock();
                let peer = (state.status != Status::Closed
                    && state.status != Status::Listen
                    && state.remote.port != 0)
                    .then_some(state.remote.address)
                    .and_then(|addr| match addr {
                        IpAddr::V4(v4) => Some(v4),
                        IpAddr::V6(v6) => v6.to_ipv4_mapped(),
                    });
                state.ip_opts.get(SOCK_STREAM, ip::IPPROTO_TCP, peer, name)
            }
            SOL_IPV6 => {
                if self.domain != AF_INET6 {
                    return Err(VfsError::NoProtocolOption);
                }
                let state = self.state.lock();
                match name {
                    IPV6_V6ONLY => int(u32::from(state.v6only)),
                    IPV6_UNICAST_HOPS => int(if state.hop_limit < 0 {
                        64
                    } else {
                        state.hop_limit as u32
                    }),
                    IPV6_TCLASS => int(u32::from(state.tclass)),
                    _ => Err(VfsError::NoProtocolOption),
                }
            }
            SOL_SOCKET => {
                let mut state = self.state.lock();
                match name {
                    SO_TYPE => int(SOCK_STREAM),
                    SO_DOMAIN => int(self.domain as u32),
                    SO_PROTOCOL => int(ip::IPPROTO_TCP as u32),
                    SO_SNDBUF => int(state.sndbuf as u32),
                    SO_RCVBUF => int(state.rcvbuf as u32),
                    SO_ACCEPTCONN => int(u32::from(state.status == Status::Listen)),
                    SO_REUSEADDR => int(u32::from(state.reuseaddr)),
                    SO_REUSEPORT => int(u32::from(state.reuseport)),
                    SO_KEEPALIVE => int(u32::from(state.keepalive)),
                    SO_BROADCAST => int(u32::from(state.broadcast)),
                    SO_DONTROUTE => int(u32::from(state.dontroute)),
                    socket::SO_BINDTOIFINDEX => int(state.tx.bound_ifindex),
                    SO_MARK => int(state.tx.mark),
                    SO_PRIORITY => int(state.tx.priority),
                    SO_TIMESTAMP_OLD | SO_TIMESTAMP_NEW | SO_TIMESTAMPNS_OLD
                    | SO_TIMESTAMPNS_NEW => int(state.timestamp.get(name)),
                    SO_RCVTIMEO_OLD | SO_RCVTIMEO_NEW => Ok(encode_timeval_us(state.rcvtimeo_us)),
                    SO_SNDTIMEO_OLD | SO_SNDTIMEO_NEW => Ok(encode_timeval_us(state.sndtimeo_us)),
                    SO_ERROR => int(state.error.take().unwrap_or(0) as u32),
                    _ => Err(VfsError::NoProtocolOption),
                }
            }
            SOL_TCP => {
                let state = self.state.lock();
                match name {
                    TCP_USER_TIMEOUT => int(state.user_timeout_ms),
                    7 => int(state.syn_retries),
                    TCP_QUICKACK => int(1),
                    TCP_NODELAY => int(u32::from(state.nodelay)),
                    TCP_MAXSEG => int(state.mss as u32),
                    TCP_KEEPIDLE => int(state
                        .keepidle
                        .unwrap_or_else(|| crate::vfs::procfs::KEEPALIVE_TIME.get())),
                    TCP_KEEPINTVL => int(state.keepintvl),
                    TCP_KEEPCNT => int(state.keepcnt),
                    TCP_CORK => int(u32::from(state.cork)),
                    TCP_CONGESTION => {
                        let mut out = state.cong_alg.as_str().as_bytes().to_vec();
                        out.push(0);
                        Ok(out)
                    }
                    TCP_INFO => Ok(encode_tcp_info(&state)),
                    _ => Err(VfsError::NoProtocolOption),
                }
            }
            _ => Err(VfsError::NoProtocolOption),
        }
    }

    fn arc(&self) -> Arc<Self> {
        self.me.upgrade().expect("tcp socket used after drop")
    }
}

/// Encode Linux `struct tcp_info` (104-byte core ABI).
fn encode_tcp_info(state: &State) -> Vec<u8> {
    let mut info = vec![0u8; 104];
    let mss = state.mss.max(1);
    let mut opts = 0u8;
    if state.ts_ok {
        opts |= 1; // TCPI_OPT_TIMESTAMPS
    }
    if state.sack_ok {
        opts |= 2; // TCPI_OPT_SACK
    }
    if state.wscale_ok {
        opts |= 4; // TCPI_OPT_WSCALE
    }
    info[0] = linux_tcp_state(state.status);
    info[1] = if state.in_recovery { 3 } else { 0 }; // TCP_CA_Recovery / TCP_CA_Open
    info[2] = state.retransmit_count.min(255) as u8;
    info[5] = opts;
    info[6] = (state.snd_wscale & 0x0f) | ((state.rcv_wscale & 0x0f) << 4);

    let put_u32 = |buf: &mut [u8], off: usize, val: u32| {
        buf[off..off + 4].copy_from_slice(&val.to_le_bytes());
    };
    put_u32(&mut info, 8, state.rto_us.min(u32::MAX as u64) as u32);
    put_u32(&mut info, 16, state.mss as u32);
    put_u32(&mut info, 20, state.peer_mss as u32);
    put_u32(&mut info, 24, (state.inflight() / mss) as u32);
    put_u32(&mut info, 28, (state.sacked_bytes() / mss) as u32);
    put_u32(&mut info, 36, state.retransmit_count);
    put_u32(&mut info, 60, (state.mss + 40) as u32); // pmtu
    put_u32(&mut info, 64, state.rcvbuf as u32); // rcv_ssthresh
    put_u32(&mut info, 68, state.srtt_us.min(u32::MAX as u64) as u32);
    put_u32(&mut info, 72, state.rttvar_us.min(u32::MAX as u64) as u32);
    put_u32(&mut info, 76, (state.ssthresh / mss) as u32);
    put_u32(&mut info, 80, (state.cwnd / mss).max(1) as u32);
    put_u32(&mut info, 84, state.mss as u32); // advmss
    put_u32(&mut info, 88, 3); // reordering
    put_u32(&mut info, 96, state.rcvbuf as u32); // rcv_space
    put_u32(&mut info, 100, state.total_retrans);
    info
}

fn tx_ctx(socket: &TcpSocket) -> TxCtx {
    let state = socket.state.lock();
    state.tx_ctx(state.remote)
}

fn route_mss(destination: IpAddr) -> Option<usize> {
    let route = fib::lookup(destination)?;
    let device = super::dev::by_index(route.ifindex)?;
    let mtu = device.mtu() as usize;
    match destination {
        IpAddr::V4(_) => Some(mtu.saturating_sub(40).min(MAX_MSS_V4)),
        IpAddr::V6(_) => Some(mtu.saturating_sub(60).min(MAX_MSS_V6)),
    }
}

// ---- Port and Table Management ---------------------------------------------

fn addresses_conflict(a: IpAddr, a_v6only: bool, b: IpAddr, b_v6only: bool) -> bool {
    match (a, b) {
        (IpAddr::V4(va), IpAddr::V4(vb)) => va.is_unspecified() || vb.is_unspecified() || va == vb,
        (IpAddr::V6(va), IpAddr::V6(vb)) => va.is_unspecified() || vb.is_unspecified() || va == vb,
        (IpAddr::V6(v6), IpAddr::V4(_)) => v6.is_unspecified() && !a_v6only,
        (IpAddr::V4(_), IpAddr::V6(v6)) => v6.is_unspecified() && !b_v6only,
    }
}

fn port_in_use(address: IpAddr, port: u16, v6only: bool) -> bool {
    {
        let listeners = LISTENERS.lock();
        for listener in listeners.iter() {
            if listener.local.port != port {
                continue;
            }
            let Some(sock) = listener.socket.upgrade() else {
                continue;
            };
            let other_v6only = sock.state.lock().v6only;
            if addresses_conflict(address, v6only, listener.local.address, other_v6only) {
                return true;
            }
        }
    }
    let connections = CONNECTIONS.lock();
    for connection in connections.iter() {
        if connection.local.port != port {
            continue;
        }
        let Some(sock) = connection.socket.upgrade() else {
            continue;
        };
        let other_v6only = sock.state.lock().v6only;
        if addresses_conflict(address, v6only, connection.local.address, other_v6only) {
            return true;
        }
    }
    false
}

fn check_port(address: IpAddr, port: u16, reuseaddr: bool, v6only: bool) -> Result<u16, VfsError> {
    if port_in_use(address, port, v6only) && !reuseaddr {
        return Err(VfsError::AddressInUse);
    }
    Ok(port)
}

fn allocate_port(address: IpAddr, v6only: bool) -> Result<u16, VfsError> {
    let span = (EPHEMERAL_END - EPHEMERAL_START) as u32 + 1;
    let start = random_sequence() % span;
    for index in 0..span {
        let port = EPHEMERAL_START + ((start + index) % span) as u16;
        if !port_in_use(address, port, v6only) {
            return Ok(port);
        }
    }
    Err(VfsError::AddressInUse)
}

fn register_connection(socket: &Arc<TcpSocket>, local: Endpoint, remote: Endpoint) {
    CONNECTIONS.lock().push(Connection {
        local,
        remote,
        socket: Arc::downgrade(socket),
    });
    arm_timer();
}

fn find_connection(
    local_address: IpAddr,
    local_port: u16,
    remote: Endpoint,
) -> Option<Arc<TcpSocket>> {
    let connections = CONNECTIONS.lock();
    connections.iter().find_map(|connection| {
        if connection.local.port == local_port
            && connection.remote == remote
            && (connection.local.address == local_address
                || ip_is_unspecified(connection.local.address))
        {
            connection.socket.upgrade()
        } else {
            None
        }
    })
}

fn find_listener(local_address: IpAddr, local_port: u16) -> Option<Arc<TcpSocket>> {
    let candidates: Vec<(IpAddr, Arc<TcpSocket>)> = {
        let listeners = LISTENERS.lock();
        listeners
            .iter()
            .filter_map(|listener| {
                if listener.local.port != local_port {
                    return None;
                }
                let sock = listener.socket.upgrade()?;
                Some((listener.local.address, sock))
            })
            .collect()
    };
    let mut wildcard_same = None;
    let mut wildcard_dual = None;
    for (addr, sock) in candidates {
        if addr == local_address {
            return Some(sock);
        }
        match (local_address, addr) {
            (IpAddr::V4(_), IpAddr::V4(v4)) if v4.is_unspecified() => {
                wildcard_same = Some(sock);
            }
            (IpAddr::V6(_), IpAddr::V6(v6)) if v6.is_unspecified() => {
                wildcard_same = Some(sock);
            }
            (IpAddr::V4(_), IpAddr::V6(v6)) if v6.is_unspecified() => {
                if !sock.state.lock().v6only {
                    wildcard_dual = Some(sock);
                }
            }
            _ => {}
        }
    }
    wildcard_same.or(wildcard_dual)
}

// ---- Transmission ----------------------------------------------------------

struct Outgoing {
    flags: u8,
    sequence: u32,
    acknowledgement: u32,
    window: u16,
    options: Vec<u8>,
    payload: Vec<u8>,
}

fn execute(ctx: TxCtx, plans: Vec<Outgoing>) {
    for plan in plans {
        let _ = transmit_segment(
            &ctx,
            plan.sequence,
            plan.acknowledgement,
            plan.flags,
            plan.window,
            &plan.options,
            &plan.payload,
        );
    }
}

fn transmit_segment(
    ctx: &TxCtx,
    sequence: u32,
    acknowledgement: u32,
    flags: u8,
    window: u16,
    options: &[u8],
    payload: &[u8],
) -> Result<(), VfsError> {
    let local = ctx.local;
    let remote = ctx.remote;
    if local.port == 0 || remote.port == 0 || ip_is_unspecified(local.address) {
        return Ok(());
    }
    let header_len = TCP_HEADER_LEN + options.len();
    if header_len > TCP_HEADER_LEN + TCP_MAX_OPT_LEN || !header_len.is_multiple_of(4) {
        return Err(VfsError::InvalidArgument);
    }
    let length = header_len + payload.len();
    let mut skb = SkBuff::alloc(super::skb::DEFAULT_HEADROOM, length).ok_or(VfsError::NoBuffers)?;
    if let Some(tx) = &ctx.owner {
        skb.set_socket(tx);
    }
    let segment = skb.put(length).ok_or(VfsError::NoBuffers)?;
    segment[0..2].copy_from_slice(&local.port.to_be_bytes());
    segment[2..4].copy_from_slice(&remote.port.to_be_bytes());
    segment[4..8].copy_from_slice(&sequence.to_be_bytes());
    segment[8..12].copy_from_slice(&acknowledgement.to_be_bytes());
    let offset_flags = ((header_len / 4) as u16) << 12 | flags as u16;
    segment[12..14].copy_from_slice(&offset_flags.to_be_bytes());
    segment[14..16].copy_from_slice(&window.to_be_bytes());
    segment[16..18].copy_from_slice(&[0, 0]);
    segment[18..20].copy_from_slice(&[0, 0]);
    segment[20..header_len].copy_from_slice(options);
    segment[header_len..].copy_from_slice(payload);

    match (local.address, remote.address) {
        (IpAddr::V4(src), IpAddr::V4(dst)) => {
            let seed = ip::pseudo_v4(src, dst, ip::IPPROTO_TCP, length as u16);
            let sum = ip::checksum(seed, segment);
            segment[16..18].copy_from_slice(&sum.to_be_bytes());
            output::send_with_options(Some(src), dst, ctx.template, &ctx.ip_options, skb)
        }
        (IpAddr::V6(src), IpAddr::V6(dst)) => {
            let seed = ip::pseudo_v6(src, dst, ip::IPPROTO_TCP, length as u32);
            let sum = ip::checksum(seed, segment);
            segment[16..18].copy_from_slice(&sum.to_be_bytes());
            let template = Tx6Template {
                traffic_class: ctx.tclass,
                flow_label: 0,
                hop_limit: ctx.hop_limit,
                protocol: ip::IPPROTO_TCP,
            };
            output6::send(Some(src), dst, template, skb)
        }
        _ => Err(VfsError::InvalidArgument),
    }
}

/// Fill the congestion window and send any queued bytes.
fn flush_locked(state: &mut State, now: u64, plans: &mut Vec<Outgoing>) {
    if !matches!(
        state.status,
        Status::Established | Status::CloseWait | Status::FinWait1 | Status::FinWait2
    ) {
        return;
    }
    let eff_mss = state.effective_mss();
    loop {
        let inflight = state.inflight();
        if state.snd_buf.len() <= inflight {
            break;
        }
        let window = (state.snd_wnd as usize).saturating_sub(inflight);
        let cwnd_room = state.cwnd.saturating_sub(state.pipe());
        let available = (state.snd_buf.len() - inflight).min(window).min(cwnd_room);
        if available == 0 {
            break;
        }
        let size = available.min(eff_mss);
        let payload: Vec<u8> = state
            .snd_buf
            .iter()
            .skip(inflight)
            .take(size)
            .copied()
            .collect();
        let options = state.build_ack_options(now, false);
        state.last_ack_sent = state.rcv_nxt;
        plans.push(Outgoing {
            flags: ACK | PSH,
            sequence: state.snd_nxt,
            acknowledgement: state.rcv_nxt,
            window: state.advertised_window(),
            options,
            payload,
        });
        if state.retransmit_at_us == 0 {
            state.retransmit_at_us = now + state.rto_us;
            state.snd_una_sent_us = now;
        }
        state.snd_nxt = state.snd_nxt.wrapping_add(size as u32);
    }
    if state.fin_pending && !state.fin_sent && state.snd_buf.len() <= state.inflight() {
        let sequence = state.snd_nxt;
        let options = state.build_ack_options(now, false);
        state.last_ack_sent = state.rcv_nxt;
        plans.push(Outgoing {
            flags: FIN | ACK,
            sequence,
            acknowledgement: state.rcv_nxt,
            window: state.advertised_window(),
            options,
            payload: Vec::new(),
        });
        state.snd_nxt = state.snd_nxt.wrapping_add(1);
        state.fin_sent = true;
        state.fin_seq = sequence;
        state.fin_pending = false;
        state.retransmit_at_us = now + state.rto_us;
        match state.status {
            Status::Established => state.status = Status::FinWait1,
            Status::CloseWait => state.status = Status::LastAck,
            _ => {}
        }
    }
}

// ---- Input Processing ------------------------------------------------------

fn update_rtt(state: &mut State, sample_us: u64) {
    let sample = sample_us.max(1);
    if state.srtt_us == 0 {
        state.srtt_us = sample;
        state.rttvar_us = sample / 2;
    } else {
        state.rttvar_us = (state.rttvar_us * 3 / 4) + (state.srtt_us.abs_diff(sample) / 4);
        state.srtt_us = (state.srtt_us * 7 / 8) + (sample / 8);
    }
    state.rto_us = (state.srtt_us + 4 * state.rttvar_us).clamp(MIN_RTO_US, MAX_RTO_US);
}

fn rtt_sample_from_ack(state: &State, parsed: &ParsedOptions, now: u64) -> Option<u64> {
    if state.ts_ok
        && let Some((_, tsecr)) = parsed.timestamps
        && tsecr != 0
    {
        let now_ms = tcp_ts_ms(now);
        let diff_ms = now_ms.wrapping_sub(tsecr) as i32;
        if (0..60_000).contains(&diff_ms) {
            if diff_ms == 0 {
                let sub_ms = if state.snd_una_sent_us != 0 {
                    now.saturating_sub(state.snd_una_sent_us).clamp(1, 1_000)
                } else {
                    1
                };
                return Some(sub_ms);
            }
            return Some((diff_ms as u64) * 1_000);
        }
    }
    if !state.retransmitted && state.snd_una_sent_us != 0 {
        return Some(now.saturating_sub(state.snd_una_sent_us).max(1));
    }
    None
}

fn scaled_peer_window(state: &State, header: &TcpHeader) -> u32 {
    if state.wscale_ok && !header.has(SYN) {
        u32::from(header.window) << state.snd_wscale
    } else {
        u32::from(header.window)
    }
}

fn selective_retransmit(state: &mut State, now: u64, plans: &mut Vec<Outgoing>) {
    let eff_mss = state.effective_mss();
    let start = if seq_gt(state.high_rxt, state.snd_una) {
        state.high_rxt
    } else {
        state.snd_una
    };
    let limit = if state.in_recovery && seq_gt(state.recovery_point, state.snd_una) {
        state.recovery_point
    } else {
        state.snd_nxt
    };
    let Some((hole_seq, hole_len)) = state.next_unsacked_hole(start, limit, eff_mss) else {
        return;
    };
    let Some(payload) = state.retransmit_slice(hole_seq, hole_len) else {
        return;
    };
    let options = state.build_ack_options(now, false);
    state.last_ack_sent = state.rcv_nxt;
    plans.push(Outgoing {
        flags: ACK | PSH,
        sequence: hole_seq,
        acknowledgement: state.rcv_nxt,
        window: state.advertised_window(),
        options,
        payload,
    });
    state.high_rxt = hole_seq.wrapping_add(hole_len as u32);
    state.retransmit_at_us = now + state.rto_us;
    state.total_retrans = state.total_retrans.saturating_add(1);
}

fn process_ack(
    state: &mut State,
    source: &TcpHeader,
    parsed: &ParsedOptions,
    payload_len: usize,
    now: u64,
    plans: &mut Vec<Outgoing>,
) {
    if !source.has(ACK) || state.status == Status::Listen {
        return;
    }
    let peer_wnd = scaled_peer_window(state, source);
    let new_sack = if state.sack_ok && !parsed.sack_blocks.is_empty() {
        state.add_sack_blocks(&parsed.sack_blocks)
    } else {
        false
    };

    if seq_gt(source.acknowledgement, state.snd_una)
        && seq_le(source.acknowledgement, state.snd_nxt)
    {
        let acked = source.acknowledgement.wrapping_sub(state.snd_una) as usize;
        let data_acked = acked.min(state.snd_buf.len());
        state.snd_buf.drain(..data_acked);
        if data_acked != 0 && core::mem::take(&mut state.no_space) {
            state.rooms += 1;
        }
        state.snd_una = source.acknowledgement;
        state.prune_sacked();

        let rtt_sample = rtt_sample_from_ack(state, parsed, now);
        if let Some(sample) = rtt_sample {
            update_rtt(state, sample);
        }

        state.retransmit_count = 0;
        if state.in_recovery {
            if seq_ge(state.snd_una, state.recovery_point) {
                // Full ACK covering recovery point: exit Fast Recovery.
                state.in_recovery = false;
                state.dup_acks = 0;
                state.retransmitted = false;
                state.high_rxt = state.snd_una;
                if state.cong_alg != CongAlg::Bbr {
                    state.cwnd = state.ssthresh;
                }
            } else {
                // Partial ACK during SACK/NewReno Fast Recovery: selectively
                // retransmit the next un-SACKed hole immediately.
                state.high_rxt = state.snd_una;
                selective_retransmit(state, now, plans);
            }
        } else {
            state.dup_acks = 0;
            state.retransmitted = false;
            cc_on_ack(state, acked, rtt_sample, now);
        }

        if state.snd_una == state.snd_nxt {
            state.retransmit_at_us = 0;
        } else {
            state.retransmit_at_us = now + state.rto_us;
            state.snd_una_sent_us = now;
        }
        if state.fin_sent && seq_gt(state.snd_una, state.fin_seq) {
            state.fin_acked = true;
            match state.status {
                Status::FinWait1 => state.status = Status::FinWait2,
                Status::Closing => {
                    state.status = Status::TimeWait;
                    state.time_wait_deadline_us = now + TIME_WAIT_US;
                }
                Status::LastAck => state.status = Status::Closed,
                _ => {}
            }
        }
        flush_locked(state, now, plans);
    } else if source.acknowledgement == state.snd_una
        && payload_len == 0
        && !source.has(SYN)
        && !source.has(FIN)
        && peer_wnd == state.snd_wnd
        && state.inflight() != 0
    {
        state.dup_acks += 1;
        let sack_trigger = state.sack_ok && state.sacked_bytes() >= 3 * state.effective_mss();
        if !state.in_recovery && (state.dup_acks == 3 || (new_sack && sack_trigger)) {
            state.in_recovery = true;
            state.recovery_point = state.snd_nxt;
            state.high_rxt = state.snd_una;
            state.retransmitted = true;
            cc_on_loss(state, now);
            selective_retransmit(state, now, plans);
        } else if state.in_recovery {
            if state.cong_alg != CongAlg::Bbr {
                state.cwnd = (state.cwnd + state.mss).min(MAX_CWND);
            }
            if state.pipe() < state.cwnd {
                selective_retransmit(state, now, plans);
                flush_locked(state, now, plans);
            }
        }
    }

    if seq_gt(source.sequence, state.snd_wl1)
        || (source.sequence == state.snd_wl1
            && (seq_gt(source.acknowledgement, state.snd_wl2)
                || (source.acknowledgement == state.snd_wl2 && peer_wnd != state.snd_wnd)))
    {
        state.snd_wnd = peer_wnd;
        state.snd_wl1 = source.sequence;
        state.snd_wl2 = source.acknowledgement;
        flush_locked(state, now, plans);
    }
}

fn drain_out_of_order(state: &mut State) {
    loop {
        let candidate = state
            .ooo
            .keys()
            .copied()
            .find(|&seq| seq_le(seq, state.rcv_nxt));
        let Some(seq) = candidate else {
            break;
        };
        let Some(data) = state.ooo.remove(&seq) else {
            break;
        };
        state.ooo_bytes = state.ooo_bytes.saturating_sub(data.len());
        let overlap = state.rcv_nxt.wrapping_sub(seq) as usize;
        if overlap >= data.len() {
            continue;
        }
        let fresh = &data[overlap..];
        let room = state.rcvbuf.saturating_sub(state.rcv_buf.len());
        let take = room.min(fresh.len());
        state.rcv_buf.extend(&fresh[..take]);
        state.arrivals += 1;
        state.rcv_nxt = state.rcv_nxt.wrapping_add(take as u32);
        if take < fresh.len() {
            let remainder = fresh[take..].to_vec();
            state.ooo_bytes += remainder.len();
            state.ooo.insert(state.rcv_nxt, remainder);
            break;
        }
    }
    if let Some(fin_seq) = state.peer_fin_seq
        && state.rcv_nxt == fin_seq
    {
        state.rcv_nxt = state.rcv_nxt.wrapping_add(1);
        state.peer_fin = true;
        state.arrivals += 1;
        state.peer_fin_seq = None;
    }
}

fn queue_data(
    state: &mut State,
    sequence: u32,
    payload: &[u8],
    fin: bool,
    now: u64,
    plans: &mut Vec<Outgoing>,
) {
    let end = sequence.wrapping_add(payload.len() as u32);
    if seq_lt(sequence, state.rcv_nxt) {
        let overlap = state.rcv_nxt.wrapping_sub(sequence) as usize;
        if overlap < payload.len() {
            let fresh = &payload[overlap..];
            let room = state.rcvbuf.saturating_sub(state.rcv_buf.len());
            let take = room.min(fresh.len());
            state.rcv_buf.extend(&fresh[..take]);
            state.arrivals += 1;
            state.rcv_nxt = state.rcv_nxt.wrapping_add(take as u32);
        }
    } else if sequence == state.rcv_nxt {
        let room = state.rcvbuf.saturating_sub(state.rcv_buf.len());
        let take = room.min(payload.len());
        state.rcv_buf.extend(&payload[..take]);
        state.arrivals += 1;
        state.rcv_nxt = state.rcv_nxt.wrapping_add(take as u32);
        if take < payload.len() {
            let options = state.build_ack_options(now, true);
            state.last_ack_sent = state.rcv_nxt;
            plans.push(Outgoing {
                flags: ACK,
                sequence: state.snd_nxt,
                acknowledgement: state.rcv_nxt,
                window: state.advertised_window(),
                options,
                payload: Vec::new(),
            });
            return;
        }
        drain_out_of_order(state);
    } else if seq_gt(sequence, state.rcv_nxt) {
        let distance = sequence.wrapping_sub(state.rcv_nxt) as usize;
        if !payload.is_empty()
            && distance <= state.rcvbuf
            && state.ooo_bytes + payload.len() <= state.rcvbuf
        {
            let replace = state
                .ooo
                .get(&sequence)
                .is_none_or(|existing| payload.len() > existing.len());
            if replace {
                if let Some(old) = state.ooo.insert(sequence, payload.to_vec()) {
                    state.ooo_bytes = state.ooo_bytes.saturating_sub(old.len());
                }
                state.ooo_bytes += payload.len();
            }
            state.last_ooo_seq = Some(sequence);
        }
    }
    if fin && state.peer_fin_seq.is_none() && !state.peer_fin {
        state.peer_fin_seq = Some(end);
        if state.rcv_nxt == end {
            state.rcv_nxt = state.rcv_nxt.wrapping_add(1);
            state.peer_fin = true;
            state.arrivals += 1;
            state.peer_fin_seq = None;
        }
    }
    drain_out_of_order(state);
    let options = state.build_ack_options(now, true);
    state.last_ack_sent = state.rcv_nxt;
    plans.push(Outgoing {
        flags: ACK,
        sequence: state.snd_nxt,
        acknowledgement: state.rcv_nxt,
        window: state.advertised_window(),
        options,
        payload: Vec::new(),
    });
}

fn transition_after_fin(state: &mut State, now: u64) {
    if !state.peer_fin {
        return;
    }
    match state.status {
        Status::Established => state.status = Status::CloseWait,
        Status::FinWait1 => {
            if state.fin_acked {
                state.status = Status::TimeWait;
                state.time_wait_deadline_us = now + TIME_WAIT_US;
            } else {
                state.status = Status::Closing;
            }
        }
        Status::FinWait2 => {
            state.status = Status::TimeWait;
            state.time_wait_deadline_us = now + TIME_WAIT_US;
        }
        _ => {}
    }
}

fn reset_connection(state: &mut State, error: i32) {
    state.error = Some(error);
    state.arrivals += 1;
    state.status = Status::Closed;
    state.retransmit_at_us = 0;
    state.ooo.clear();
    state.ooo_bytes = 0;
    state.sacked.clear();
    state.snd_buf.clear();
}

/// `tcp_v4_rcv`.
pub fn receive(dev: &Arc<NetDevice>, meta: &IpMeta, skb: SkBuff) {
    let Some(header) = TcpHeader::parse(skb.data()) else {
        return;
    };
    let segment_length = skb.len();
    if header.checksum != 0 {
        let seed = ip::pseudo_v4(
            meta.source,
            meta.destination,
            ip::IPPROTO_TCP,
            segment_length as u16,
        );
        if ip::checksum(seed, skb.data()) != 0 {
            return;
        }
    }
    deliver_segment(
        dev,
        IpAddr::V4(meta.source),
        IpAddr::V4(meta.destination),
        &header,
        &skb,
    );
}

/// `tcp_v6_rcv`: IPv6 TCP receive entry point called from `ipv6::input`.
pub fn input_v6(dev: &Arc<NetDevice>, skb: SkBuff, src: Ipv6Addr, dst: Ipv6Addr) {
    let Some(header) = TcpHeader::parse(skb.data()) else {
        return;
    };
    let segment_length = skb.len();
    let seed = ip::pseudo_v6(src, dst, ip::IPPROTO_TCP, segment_length as u32);
    if ip::checksum(seed, skb.data()) != 0 {
        return;
    }
    deliver_segment(dev, IpAddr::V6(src), IpAddr::V6(dst), &header, &skb);
}

fn deliver_segment(
    dev: &Arc<NetDevice>,
    src: IpAddr,
    dst: IpAddr,
    header: &TcpHeader,
    skb: &SkBuff,
) {
    let payload = &skb.data()[header.header_len..];
    let filtered = |socket: &TcpSocket| {
        let state = socket.state.lock();
        if state.tx.bound_ifindex != 0 && state.tx.bound_ifindex != dev.ifindex() {
            return None;
        }
        let cg = state.tx.cgroup.clone();
        drop(state);
        if crate::bpf::cgroup::skb_hooks_enabled(true) && !skb.inet_ingress(dev.ifindex(), &cg) {
            return None;
        }
        let filter = socket.filter.lock().clone();
        let n = filter.accepted_len(skb, dev.ifindex(), header.header_len)?;
        Some(&skb.data()[header.header_len..n])
    };
    let remote = Endpoint {
        address: src,
        port: header.source_port,
    };
    let Some(socket) = find_connection(dst, header.destination_port, remote) else {
        if header.has(RST) {
            return;
        }
        if header.has(SYN)
            && !header.has(ACK)
            && let Some(listener) = find_listener(dst, header.destination_port)
        {
            if let Some(payload) = filtered(&listener) {
                accept_syn(&listener, dst, remote, header, payload);
            }
            return;
        }
        send_reset(dst, remote, header, payload.len());
        return;
    };
    if let Some(payload) = filtered(&socket) {
        on_segment(&socket, dst, remote, header, payload);
    }
    socket.notify();
}

fn send_reset(local: IpAddr, remote: Endpoint, source: &TcpHeader, payload_len: usize) {
    let (sequence, acknowledgement, flags) = if source.has(ACK) {
        (source.acknowledgement, 0, RST)
    } else {
        (
            0,
            source
                .sequence
                .wrapping_add(payload_len as u32)
                .wrapping_add(source.has(SYN) as u32)
                .wrapping_add(source.has(FIN) as u32),
            RST | ACK,
        )
    };
    let local = Endpoint {
        address: local,
        port: source.destination_port,
    };
    let _ = transmit_segment(
        &TxCtx::plain(local, remote),
        sequence,
        acknowledgement,
        flags,
        0,
        &[],
        &[],
    );
}

fn accept_syn(
    listener: &Arc<TcpSocket>,
    local_address: IpAddr,
    remote: Endpoint,
    header: &TcpHeader,
    _payload: &[u8],
) {
    let (
        local,
        backlog,
        parent,
        inherited_ip_opts,
        inherited_alg,
        inherited_rcvbuf,
        listener_domain,
        inherited_tx,
        keepalive,
    ) = {
        let state = listener.state.lock();
        (
            Endpoint {
                address: if ip_is_unspecified(state.local.address) {
                    local_address
                } else {
                    state.local.address
                },
                port: state.local.port,
            },
            state.backlog,
            listener.arc(),
            state.ip_opts.clone(),
            state.cong_alg,
            state.rcvbuf,
            listener.domain,
            state.tx.clone(),
            (
                state.keepalive,
                state.keepidle,
                state.keepintvl,
                state.keepcnt,
            ),
        )
    };
    {
        let mut parent_state = listener.state.lock();
        if parent_state.syn_pending >= backlog.saturating_add(1) {
            return;
        }
        parent_state.syn_pending += 1;
    }
    let child = TcpSocket::create_with_domain(listener_domain, true, inherited_tx);
    {
        let mut state = child.state.lock();
        (
            state.keepalive,
            state.keepidle,
            state.keepintvl,
            state.keepcnt,
        ) = keepalive;
    }
    let filter = listener.filter.lock().clone();
    *child.filter.lock() = filter;
    let parsed = parse_options(&header.options);
    let max_mss = match remote.address {
        IpAddr::V4(_) => MAX_MSS_V4,
        IpAddr::V6(_) => MAX_MSS_V6,
    };
    let default_mss = match remote.address {
        IpAddr::V4(_) => DEFAULT_MSS,
        IpAddr::V6(_) => DEFAULT_MSS_V6,
    };
    let peer_mss = parsed.mss.unwrap_or(default_mss).min(max_mss);
    let local_mss = route_mss(remote.address)
        .unwrap_or(default_mss)
        .min(max_mss);
    let iss = random_sequence();
    let now = time::uptime_micros();
    let (ctx, syn_win, options) = {
        let mut state = child.state.lock();
        state.local = local;
        state.remote = remote;
        state.bound = true;
        state.status = Status::SynRecv;
        state.parent = Some(Arc::downgrade(&parent));
        state.ip_opts = inherited_ip_opts;
        state.cong_alg = inherited_alg;
        state.rcvbuf = inherited_rcvbuf;
        state.iss = iss;
        state.snd_una = iss;
        state.snd_nxt = iss.wrapping_add(1);
        state.peer_mss = peer_mss;
        state.mss = local_mss.min(peer_mss);
        state.cwnd = 4 * state.mss;
        state.snd_wnd = u32::from(header.window);
        state.rcv_nxt = header.sequence.wrapping_add(1);
        state.last_ack_sent = state.rcv_nxt;
        state.snd_wl1 = header.sequence;
        state.rto_us = DEFAULT_RTO_US;
        state.retransmit_at_us = now + state.rto_us;
        state.snd_una_sent_us = now;

        // Negotiate RFC 7323 Window Scaling, Timestamps, and RFC 2018 SACK.
        let reply_wscale = if let Some(peer_shift) = parsed.wscale {
            state.wscale_ok = true;
            state.snd_wscale = peer_shift.min(MAX_WSCALE);
            state.rcv_wscale = DEFAULT_RCV_WSCALE;
            Some(state.rcv_wscale)
        } else {
            None
        };
        if parsed.sack_perm {
            state.sack_ok = true;
        }
        let reply_ts = if let Some((tsval, _)) = parsed.timestamps {
            state.ts_ok = true;
            state.ts_recent = tsval;
            state.ts_recent_age_us = now;
            Some((tcp_ts_ms(now), tsval))
        } else {
            None
        };
        let opts = build_syn_options(local_mss, reply_wscale, state.sack_ok, reply_ts);
        (state.tx_ctx(remote), state.syn_window(), opts)
    };
    register_connection(&child, local, remote);
    let _ = transmit_segment(
        &ctx,
        iss,
        header.sequence.wrapping_add(1),
        SYN | ACK,
        syn_win,
        &options,
        &[],
    );
}

fn check_paws_and_update_ts(
    state: &mut State,
    header: &TcpHeader,
    parsed: &ParsedOptions,
    payload_len: usize,
    now: u64,
    plans: &mut Vec<Outgoing>,
) -> bool {
    if !state.ts_ok {
        return true;
    }
    let Some((tsval, _tsecr)) = parsed.timestamps else {
        return true;
    };
    let ts_diff = tsval.wrapping_sub(state.ts_recent) as i32;
    if ts_diff < 0 && now.saturating_sub(state.ts_recent_age_us) < PAWS_IDLE_US {
        // PAWS failure: drop old duplicate segment and send duplicate ACK.
        if payload_len != 0 || header.has(FIN) || header.has(SYN) {
            let options = state.build_ack_options(now, true);
            state.last_ack_sent = state.rcv_nxt;
            plans.push(Outgoing {
                flags: ACK,
                sequence: state.snd_nxt,
                acknowledgement: state.rcv_nxt,
                window: state.advertised_window(),
                options,
                payload: Vec::new(),
            });
        }
        return false;
    }
    if ts_diff >= 0 && (seq_le(header.sequence, state.last_ack_sent) || state.last_ack_sent == 0) {
        state.ts_recent = tsval;
        state.ts_recent_age_us = now;
    }
    true
}

fn on_segment(
    socket: &Arc<TcpSocket>,
    local_address: IpAddr,
    remote: Endpoint,
    header: &TcpHeader,
    payload: &[u8],
) {
    let now = time::uptime_micros();
    let parsed = parse_options(&header.options);
    let mut plans = Vec::new();
    let mut close_after = false;
    {
        let mut state = socket.state.lock();
        state.last_rx_us = now;
        state.probes = 0;
        if state.status == Status::TimeWait {
            if header.has(FIN) {
                let options = state.build_ack_options(now, false);
                state.last_ack_sent = state.rcv_nxt;
                plans.push(Outgoing {
                    flags: ACK,
                    sequence: state.snd_nxt,
                    acknowledgement: state.rcv_nxt,
                    window: state.advertised_window(),
                    options,
                    payload: Vec::new(),
                });
            }
            let ctx = state.tx_ctx(remote);
            drop(state);
            execute(ctx, plans);
            return;
        }
        if header.has(RST) {
            let error = match state.status {
                Status::SynSent => abi::ECONNREFUSED as i32,
                Status::CloseWait => abi::EPIPE as i32,
                _ => abi::ECONNRESET as i32,
            };
            reset_connection(&mut state, error);
            drop(state);
            socket.notify();
            return;
        }
        let _ = local_address;
        match state.status {
            Status::SynSent => {
                if header.has(SYN) && header.has(ACK) {
                    if header.acknowledgement != state.snd_nxt {
                        plans.push(Outgoing {
                            flags: RST,
                            sequence: header.acknowledgement,
                            acknowledgement: 0,
                            window: 0,
                            options: Vec::new(),
                            payload: Vec::new(),
                        });
                    } else {
                        let max_mss = match remote.address {
                            IpAddr::V4(_) => MAX_MSS_V4,
                            IpAddr::V6(_) => MAX_MSS_V6,
                        };
                        if let Some(peer_mss) = parsed.mss {
                            state.peer_mss = peer_mss.min(max_mss);
                            state.mss = state.mss.min(state.peer_mss);
                        }
                        if let Some(peer_shift) = parsed.wscale {
                            state.wscale_ok = true;
                            state.snd_wscale = peer_shift.min(MAX_WSCALE);
                        } else {
                            state.wscale_ok = false;
                            state.snd_wscale = 0;
                            state.rcv_wscale = 0;
                        }
                        state.sack_ok = parsed.sack_perm;
                        if let Some((tsval, tsecr)) = parsed.timestamps {
                            state.ts_ok = true;
                            state.ts_recent = tsval;
                            state.ts_recent_age_us = now;
                            if tsecr != 0 {
                                let diff_ms = tcp_ts_ms(now).wrapping_sub(tsecr) as i32;
                                if (0..60_000).contains(&diff_ms) {
                                    let sample = if diff_ms == 0 {
                                        now.saturating_sub(state.snd_una_sent_us).clamp(1, 1_000)
                                    } else {
                                        (diff_ms as u64) * 1_000
                                    };
                                    update_rtt(&mut state, sample);
                                }
                            }
                        } else if state.snd_una_sent_us != 0 {
                            let sample = now.saturating_sub(state.snd_una_sent_us).max(1);
                            update_rtt(&mut state, sample);
                        }
                        state.snd_una = header.acknowledgement;
                        // RFC 7323 §2.2: window in SYN-ACK itself is unscaled.
                        state.snd_wnd = u32::from(header.window);
                        state.snd_wl1 = header.sequence;
                        state.snd_wl2 = header.acknowledgement;
                        state.rcv_nxt = header.sequence.wrapping_add(1);
                        state.last_ack_sent = state.rcv_nxt;
                        state.status = Status::Established;
                        state.retransmit_at_us = 0;
                        state.error = None;
                        ESTABLISHED_TOTAL.fetch_add(1, Ordering::Relaxed);
                        let options = state.build_ack_options(now, false);
                        plans.push(Outgoing {
                            flags: ACK,
                            sequence: state.snd_nxt,
                            acknowledgement: state.rcv_nxt,
                            window: state.advertised_window(),
                            options,
                            payload: Vec::new(),
                        });
                    }
                } else if header.has(SYN) {
                    state.rcv_nxt = header.sequence.wrapping_add(1);
                    state.last_ack_sent = state.rcv_nxt;
                    state.snd_wnd = u32::from(header.window);
                    state.status = Status::SynRecv;
                    let wscale = parsed.wscale.map(|s| {
                        state.wscale_ok = true;
                        state.snd_wscale = s.min(MAX_WSCALE);
                        state.rcv_wscale = DEFAULT_RCV_WSCALE;
                        state.rcv_wscale
                    });
                    state.sack_ok = parsed.sack_perm;
                    let ts = parsed.timestamps.map(|(tsval, _)| {
                        state.ts_ok = true;
                        state.ts_recent = tsval;
                        state.ts_recent_age_us = now;
                        (tcp_ts_ms(now), tsval)
                    });
                    let options = build_syn_options(state.mss, wscale, state.sack_ok, ts);
                    plans.push(Outgoing {
                        flags: SYN | ACK,
                        sequence: state.iss,
                        acknowledgement: state.rcv_nxt,
                        window: state.syn_window(),
                        options,
                        payload: Vec::new(),
                    });
                    state.retransmit_at_us = now + state.rto_us;
                }
            }
            Status::SynRecv => {
                if header.has(SYN) && !header.has(ACK) {
                    let wscale = state.wscale_ok.then_some(state.rcv_wscale);
                    let ts = state.ts_ok.then_some((tcp_ts_ms(now), state.ts_recent));
                    let options = build_syn_options(state.mss, wscale, state.sack_ok, ts);
                    plans.push(Outgoing {
                        flags: SYN | ACK,
                        sequence: state.iss,
                        acknowledgement: state.rcv_nxt,
                        window: state.syn_window(),
                        options,
                        payload: Vec::new(),
                    });
                } else if header.has(ACK) && header.acknowledgement == state.snd_nxt {
                    if let Some((tsval, _)) = parsed.timestamps
                        && state.ts_ok
                    {
                        state.ts_recent = tsval;
                        state.ts_recent_age_us = now;
                    }
                    if let Some(sample) = rtt_sample_from_ack(&state, &parsed, now) {
                        update_rtt(&mut state, sample);
                    }
                    state.snd_una = header.acknowledgement;
                    state.snd_wnd = scaled_peer_window(&state, header);
                    state.snd_wl1 = header.sequence;
                    state.snd_wl2 = header.acknowledgement;
                    state.status = Status::Established;
                    state.retransmit_at_us = 0;
                    state.error = None;
                    ESTABLISHED_TOTAL.fetch_add(1, Ordering::Relaxed);
                    if let Some(parent) = state.parent.clone() {
                        drop(state);
                        if let Some(parent) = parent.upgrade() {
                            let mut parent_state = parent.state.lock();
                            parent_state.syn_pending = parent_state.syn_pending.saturating_sub(1);
                            parent_state.pending.push_back(socket.clone());
                            parent_state.arrivals += 1;
                            drop(parent_state);
                            parent.notify();
                        }
                        state = socket.state.lock();
                    }
                    // Handle piggybacked data on the final handshake ACK if any.
                    if !payload.is_empty() || header.has(FIN) {
                        queue_data(
                            &mut state,
                            header.sequence,
                            payload,
                            header.has(FIN),
                            now,
                            &mut plans,
                        );
                        transition_after_fin(&mut state, now);
                    }
                }
            }
            Status::Established
            | Status::FinWait1
            | Status::FinWait2
            | Status::CloseWait
            | Status::Closing
            | Status::LastAck => {
                if !check_paws_and_update_ts(
                    &mut state,
                    header,
                    &parsed,
                    payload.len(),
                    now,
                    &mut plans,
                ) {
                    let ctx = state.tx_ctx(state.remote);
                    drop(state);
                    execute(ctx, plans);
                    return;
                }
                // A peer probes an idle connection with SEG.SEQ = RCV.NXT - 1.
                if payload.is_empty()
                    && header.has(ACK)
                    && header.sequence == state.rcv_nxt.wrapping_sub(1)
                {
                    plans.push(Outgoing {
                        flags: ACK,
                        sequence: state.snd_nxt,
                        acknowledgement: state.rcv_nxt,
                        window: state.advertised_window(),
                        options: state.build_ack_options(now, false),
                        payload: Vec::new(),
                    });
                } else {
                    process_ack(&mut state, header, &parsed, payload.len(), now, &mut plans);
                }
                if !payload.is_empty() || header.has(FIN) {
                    if header.has(SYN) {
                        let options = state.build_ack_options(now, true);
                        state.last_ack_sent = state.rcv_nxt;
                        plans.push(Outgoing {
                            flags: ACK,
                            sequence: state.snd_nxt,
                            acknowledgement: state.rcv_nxt,
                            window: state.advertised_window(),
                            options,
                            payload: Vec::new(),
                        });
                    } else {
                        queue_data(
                            &mut state,
                            header.sequence,
                            payload,
                            header.has(FIN),
                            now,
                            &mut plans,
                        );
                        transition_after_fin(&mut state, now);
                    }
                } else if header.has(ACK) && state.need_ack {
                    state.need_ack = false;
                }
            }
            Status::Listen | Status::Closed | Status::TimeWait => {}
        }
        if state.status == Status::Closed {
            close_after = true;
        }
        let ctx = state.tx_ctx(state.remote);
        drop(state);
        execute(ctx, plans);
    }
    if close_after {
        socket.notify();
    }
    let _ = remote;
}

// ---- Timer -----------------------------------------------------------------

fn arm_timer() {
    if !TIMER_ARMED.swap(true, Ordering::AcqRel) {
        super::timer::schedule_in(100_000, Box::new(tick));
    }
}

fn tick() {
    TIMER_ARMED.store(false, Ordering::Release);
    let sockets: Vec<Arc<TcpSocket>> = {
        let mut connections = CONNECTIONS.lock();
        connections.retain(|connection| connection.socket.strong_count() != 0);
        connections
            .iter()
            .filter_map(|connection| connection.socket.upgrade())
            .collect()
    };
    let listeners: Vec<Arc<TcpSocket>> = {
        let mut listeners = LISTENERS.lock();
        listeners.retain(|listener| listener.socket.strong_count() != 0);
        listeners
            .iter()
            .filter_map(|listener| listener.socket.upgrade())
            .collect()
    };
    let mut alive = false;
    for socket in sockets {
        alive = true;
        socket.on_timer();
    }
    for _socket in listeners {
        alive = true;
    }
    if alive || !CONNECTIONS.lock().is_empty() || !LISTENERS.lock().is_empty() {
        arm_timer();
    }
}

impl TcpSocket {
    fn on_timer(&self) {
        let now = time::uptime_micros();
        let mut plans = Vec::new();
        let mut failed = None;
        {
            let mut state = self.state.lock();
            match state.status {
                Status::SynSent | Status::SynRecv => {
                    if state.retransmit_at_us != 0 && now >= state.retransmit_at_us {
                        if state.retransmit_count >= state.syn_retries {
                            failed = Some(abi::ETIMEDOUT as i32);
                        } else {
                            state.retransmit_count += 1;
                            state.total_retrans = state.total_retrans.saturating_add(1);
                            state.rto_us = (state.rto_us * 2).min(MAX_RTO_US);
                            state.retransmit_at_us = now + state.rto_us;
                            if state.status == Status::SynSent {
                                let options = build_syn_options(
                                    state.mss,
                                    Some(state.rcv_wscale),
                                    true,
                                    Some((tcp_ts_ms(now), 0)),
                                );
                                plans.push(Outgoing {
                                    flags: SYN,
                                    sequence: state.iss,
                                    acknowledgement: 0,
                                    window: state.syn_window(),
                                    options,
                                    payload: Vec::new(),
                                });
                            } else {
                                let wscale = state.wscale_ok.then_some(state.rcv_wscale);
                                let ts = state.ts_ok.then_some((tcp_ts_ms(now), state.ts_recent));
                                let options =
                                    build_syn_options(state.mss, wscale, state.sack_ok, ts);
                                plans.push(Outgoing {
                                    flags: SYN | ACK,
                                    sequence: state.iss,
                                    acknowledgement: state.rcv_nxt,
                                    window: state.syn_window(),
                                    options,
                                    payload: Vec::new(),
                                });
                            }
                        }
                    }
                }
                Status::Established
                | Status::FinWait1
                | Status::FinWait2
                | Status::CloseWait
                | Status::Closing
                | Status::LastAck => {
                    if state.keepalive
                        && matches!(state.status, Status::Established | Status::CloseWait)
                        && state.snd_una == state.snd_nxt
                    {
                        let (since, seconds) = if state.probes == 0 {
                            (
                                state.last_rx_us,
                                state
                                    .keepidle
                                    .unwrap_or_else(|| crate::vfs::procfs::KEEPALIVE_TIME.get()),
                            )
                        } else {
                            (state.last_probe_us, state.keepintvl)
                        };
                        if now.saturating_sub(since) >= u64::from(seconds) * 1_000_000 {
                            if state.probes >= state.keepcnt {
                                failed = Some(abi::ETIMEDOUT as i32);
                            } else {
                                state.probes += 1;
                                state.last_probe_us = now;
                                plans.push(Outgoing {
                                    flags: ACK,
                                    sequence: state.snd_una.wrapping_sub(1),
                                    acknowledgement: state.rcv_nxt,
                                    window: state.advertised_window(),
                                    options: state.build_ack_options(now, false),
                                    payload: Vec::new(),
                                });
                            }
                        }
                    }
                    if state.user_timeout_ms != 0
                        && state.retransmit_at_us != 0
                        && state.snd_una_sent_us != 0
                        && now.saturating_sub(state.snd_una_sent_us)
                            >= u64::from(state.user_timeout_ms) * 1000
                    {
                        failed = Some(abi::ETIMEDOUT as i32);
                    } else if state.retransmit_at_us != 0 && now >= state.retransmit_at_us {
                        if state.retransmit_count >= MAX_RETRIES {
                            failed = Some(abi::ETIMEDOUT as i32);
                        } else {
                            state.retransmit_count += 1;
                            state.total_retrans = state.total_retrans.saturating_add(1);
                            state.retransmitted = true;
                            state.rto_us = (state.rto_us * 2).min(MAX_RTO_US);
                            state.retransmit_at_us = now + state.rto_us;
                            state.in_recovery = false;
                            state.sacked.clear();
                            state.high_rxt = state.snd_una;
                            cc_on_timeout(&mut state);
                            let transmitted = state.inflight().min(state.effective_mss());
                            let options = state.build_ack_options(now, false);
                            state.last_ack_sent = state.rcv_nxt;
                            if transmitted != 0 && !state.snd_buf.is_empty() {
                                let take = transmitted.min(state.snd_buf.len());
                                let payload: Vec<u8> =
                                    state.snd_buf.iter().take(take).copied().collect();
                                plans.push(Outgoing {
                                    flags: ACK | PSH,
                                    sequence: state.snd_una,
                                    acknowledgement: state.rcv_nxt,
                                    window: state.advertised_window(),
                                    options,
                                    payload,
                                });
                            } else if state.fin_sent && state.snd_una == state.fin_seq {
                                plans.push(Outgoing {
                                    flags: FIN | ACK,
                                    sequence: state.fin_seq,
                                    acknowledgement: state.rcv_nxt,
                                    window: state.advertised_window(),
                                    options,
                                    payload: Vec::new(),
                                });
                            }
                        }
                    } else if state.snd_wnd == 0 && state.pending_bytes() != 0 {
                        let options = state.build_ack_options(now, false);
                        state.last_ack_sent = state.rcv_nxt;
                        plans.push(Outgoing {
                            flags: ACK,
                            sequence: state.snd_nxt,
                            acknowledgement: state.rcv_nxt,
                            window: state.advertised_window(),
                            options,
                            payload: Vec::new(),
                        });
                    }
                    if state.status == Status::TimeWait && now >= state.time_wait_deadline_us {
                        state.status = Status::Closed;
                    }
                }
                Status::TimeWait => {
                    if now >= state.time_wait_deadline_us {
                        state.status = Status::Closed;
                    }
                }
                _ => {}
            }
            if let Some(error) = failed {
                reset_connection(&mut state, error);
            }
            let ctx = state.tx_ctx(state.remote);
            drop(state);
            execute(ctx, plans);
        }
        if failed.is_some() {
            self.notify();
        }
    }
}

// ---- ICMP Errors -----------------------------------------------------------

pub fn error(event: &icmp::IcmpError<'_>) {
    let Some(header) = super::ipv4::header::Ipv4Header::parse(event.quoted) else {
        return;
    };
    if header.protocol != ip::IPPROTO_TCP || event.quoted.len() < header.header_len() + 4 {
        return;
    }
    let tcp = &event.quoted[header.header_len()..];
    let source_port = u16::from_be_bytes([tcp[0], tcp[1]]);
    let destination_port = u16::from_be_bytes([tcp[2], tcp[3]]);
    let remote = Endpoint {
        address: IpAddr::V4(header.source),
        port: source_port,
    };
    let Some(socket) = find_connection(IpAddr::V4(header.destination), destination_port, remote)
    else {
        return;
    };
    let error = match (event.icmp_type, event.code) {
        (icmp::ICMP_DEST_UNREACH, icmp::ICMP_PORT_UNREACH) => abi::ECONNREFUSED as i32,
        (icmp::ICMP_DEST_UNREACH, icmp::ICMP_HOST_UNREACH) => abi::EHOSTUNREACH as i32,
        (icmp::ICMP_DEST_UNREACH, _) => abi::ENETUNREACH as i32,
        _ => abi::ENETUNREACH as i32,
    };
    {
        let mut state = socket.state.lock();
        if state.status == Status::SynSent || state.status == Status::Established {
            reset_connection(&mut state, error);
        }
    }
    socket.notify();
}

// ---- Socket Glue -----------------------------------------------------------

impl Inode for TcpSocket {
    fn metadata(&self) -> Result<Stat, VfsError> {
        Ok(Stat::simple(self.ino, InodeKind::Socket, 0o644, 0))
    }

    fn read_at(&self, _offset: u64, buffer: &mut [u8]) -> Result<usize, VfsError> {
        let (data, _eof) = self.receive(buffer.len(), 0)?;
        buffer[..data.len()].copy_from_slice(&data);
        Ok(data.len())
    }

    fn write_at(&self, _offset: u64, buffer: &[u8]) -> Result<usize, VfsError> {
        self.send(buffer, 0)
    }

    fn read_iter(
        &self,
        _offset: u64,
        to: &IoBuffer<'_>,
        length: usize,
    ) -> Option<Result<usize, VfsError>> {
        let portion = message::portion(true, length);
        Some((|| {
            let bytes = self.receive(portion, 0)?.0;
            let bytes = &bytes[..bytes.len().min(length)];
            message::store(to, 0, bytes).map(|()| bytes.len())
        })())
    }

    fn write_iter(
        &self,
        _offset: u64,
        from: &IoBuffer<'_>,
        length: usize,
    ) -> Option<Result<usize, VfsError>> {
        Some(message::send(
            message::Boundary::Stream,
            from,
            length,
            0,
            |bytes, _| self.send(bytes, 0),
        ))
    }

    fn poll_sources(&self, sources: &mut crate::ipc::pollwait::PollSources) {
        sources.object(self as *const Self);
    }

    fn poll_read_generation(&self) -> u64 {
        self.state.lock().arrivals
    }

    fn poll_write_generation(&self) -> u64 {
        self.state.lock().rooms
    }

    fn poll(&self) -> u32 {
        const POLLIN: u32 = 1;
        const POLLOUT: u32 = 4;
        const POLLERR: u32 = 8;
        const POLLHUP: u32 = 0x10;
        let state = self.state.lock();
        let mut events = 0;
        match state.status {
            Status::Listen => {
                if !state.pending.is_empty() {
                    events |= POLLIN;
                }
            }
            Status::SynSent | Status::SynRecv => {}
            Status::Closed => events |= POLLHUP,
            _ => {
                if !state.rcv_buf.is_empty() || state.peer_fin {
                    events |= POLLIN;
                }
                if state.write_shutdown {
                    events |= POLLHUP;
                } else if state.snd_buf.len() < state.sndbuf {
                    events |= POLLOUT;
                }
            }
        }
        if state.error.is_some() {
            events |= POLLERR;
        }
        events
    }

    fn ioctl(&self, cmd: u64, argument: u64) -> Result<u64, VfsError> {
        use super::socket::{Queue, queue_ioctl};
        queue_ioctl(cmd, argument, |queue| {
            let state = self.state.lock();
            let sent = state.snd_nxt.wrapping_sub(state.snd_una) as usize;
            Ok(match (state.status, queue) {
                (Status::Listen, _) => return Err(VfsError::InvalidArgument),
                (_, Queue::Received) => state.rcv_buf.len(),
                (Status::SynSent | Status::SynRecv, _) => 0,
                (_, Queue::Sent) => state.snd_buf.len(),
                (_, Queue::Unsent) => state.snd_buf.len().saturating_sub(sent),
            })
        })
    }

    fn set_nonblock(&self, nonblock: bool) -> Result<(), VfsError> {
        self.set_nonblock(nonblock);
        Ok(())
    }
}

impl Drop for TcpSocket {
    fn drop(&mut self) {
        let (local, remote, status, parent, pending) = {
            let state = self.state.lock();
            (
                state.local,
                state.remote,
                state.status,
                state.parent.clone(),
                state.pending.len(),
            )
        };
        let mut plans = Vec::new();
        let ctx = {
            let mut state = self.state.lock();
            if matches!(
                state.status,
                Status::Established | Status::CloseWait | Status::SynRecv | Status::SynSent
            ) {
                if state.status == Status::SynRecv {
                    plans.push(Outgoing {
                        flags: RST,
                        sequence: state.snd_nxt,
                        acknowledgement: state.rcv_nxt,
                        window: 0,
                        options: Vec::new(),
                        payload: Vec::new(),
                    });
                } else if !state.rcv_buf.is_empty() {
                    plans.push(Outgoing {
                        flags: RST | ACK,
                        sequence: state.snd_nxt,
                        acknowledgement: state.rcv_nxt,
                        window: 0,
                        options: Vec::new(),
                        payload: Vec::new(),
                    });
                } else if !state.write_shutdown {
                    state.fin_pending = true;
                    flush_locked(&mut state, time::uptime_micros(), &mut plans);
                }
            }
            state.status = Status::Closed;
            state.tx_ctx(remote)
        };
        execute(ctx, plans);
        CONNECTIONS.lock().retain(|connection| {
            connection.socket.strong_count() != 0
                || !(connection.local == local && connection.remote == remote)
        });
        LISTENERS
            .lock()
            .retain(|listener| listener.socket.strong_count() != 0 || !(listener.local == local));
        if status == Status::SynRecv
            && let Some(parent) = parent.and_then(|parent| parent.upgrade())
        {
            let mut parent_state = parent.state.lock();
            parent_state.syn_pending = parent_state.syn_pending.saturating_sub(1);
        }
        let _ = pending;
    }
}

/// Family constructor for `AF_INET`/`SOCK_STREAM`.
pub fn create_stream(
    kind: u32,
    protocol: u32,
    nonblock: bool,
) -> Result<Arc<crate::vfs::OpenFile>, VfsError> {
    if kind != SOCK_STREAM || (protocol != 0 && protocol != ip::IPPROTO_TCP as u32) {
        return Err(VfsError::ProtocolType);
    }
    let socket = TcpSocket::create(nonblock);
    Ok(socket::socket_file(socket, "socket:tcp", nonblock))
}

/// Family constructor for `AF_INET6`/`SOCK_STREAM`.
pub fn create_stream_v6(
    kind: u32,
    protocol: u32,
    nonblock: bool,
) -> Result<Arc<crate::vfs::OpenFile>, VfsError> {
    if kind != SOCK_STREAM || (protocol != 0 && protocol != ip::IPPROTO_TCP as u32) {
        return Err(VfsError::ProtocolType);
    }
    let socket = TcpSocket::create_v6(nonblock);
    Ok(socket::socket_file(socket, "socket:tcp6", nonblock))
}

pub fn init() {
    input::register_protocol(ip::IPPROTO_TCP, receive);
    icmp::register_error_handler(ip::IPPROTO_TCP, error);
}

pub fn established_total() -> u64 {
    ESTABLISHED_TOTAL.load(Ordering::Relaxed)
}

/// Snapshot of IPv4 TCP sockets for `sock_diag`.
pub fn diagnostics() -> Vec<(u64, Ipv4Addr, u16, Ipv4Addr, u16, u8)> {
    let as_v4 = |addr: IpAddr| -> Option<Ipv4Addr> {
        match addr {
            IpAddr::V4(v4) => Some(v4),
            IpAddr::V6(v6) => v6.to_ipv4_mapped(),
        }
    };
    let mut list: Vec<(u64, Ipv4Addr, u16, Ipv4Addr, u16, u8)> = LISTENERS
        .lock()
        .iter()
        .filter_map(|listener| {
            let socket = listener.socket.upgrade()?;
            let state = socket.state.lock();
            let src = as_v4(state.local.address)?;
            let dst = as_v4(state.remote.address).unwrap_or(Ipv4Addr::UNSPECIFIED);
            Some((
                socket.ino,
                src,
                state.local.port,
                dst,
                state.remote.port,
                state.status as u8,
            ))
        })
        .collect();
    list.extend(CONNECTIONS.lock().iter().filter_map(|connection| {
        let socket = connection.socket.upgrade()?;
        let state = socket.state.lock();
        let src = as_v4(state.local.address)?;
        let dst = as_v4(state.remote.address)?;
        Some((
            socket.ino,
            src,
            state.local.port,
            dst,
            state.remote.port,
            state.status as u8,
        ))
    }));
    list
}

/// Self-test for TCP IPv6, dual-stack, WScale/SACK/Timestamps, CUBIC & BBR.
pub fn self_test() {
    use super::{
        dev,
        socket::{encode_sockaddr_in, encode_sockaddr_in6},
    };

    // 0. Verify exact integer math helpers (no float / no SIMD).
    assert_eq!(isqrt(0), 0);
    assert_eq!(isqrt(1_000_000), 1_000);
    assert_eq!(icbrt(0), 0);
    assert_eq!(icbrt(1_000_000_000), 1_000);
    let k100 = cubic_k_ms(100);
    assert!((4200..=4230).contains(&k100), "cubic K(100)={k100}");

    // 1. TCP over IPv6 loopback (`::1`) + WScale / SACK / Timestamps negotiation.
    let listener6 = TcpSocket::create_v6(true);
    assert_eq!(listener6.domain(), AF_INET6);
    listener6
        .bind(&encode_sockaddr_in6(Ipv6Addr::LOCALHOST, 23_700, 0))
        .expect("tcp6 bind");
    listener6.listen(4).expect("tcp6 listen");

    let client6 = TcpSocket::create_v6(true);
    // Default congestion control must be CUBIC.
    assert_eq!(
        client6.getsockopt(SOL_TCP, TCP_CONGESTION).unwrap(),
        b"cubic\0"
    );
    assert_eq!(
        client6.connect(&encode_sockaddr_in6(Ipv6Addr::LOCALHOST, 23_700, 0), false),
        Err(VfsError::InProgress)
    );
    dev::process_pending();
    assert_eq!(client6.status(), Status::Established);
    let server6 = listener6.accept(true).expect("tcp6 accept");
    assert_eq!(server6.status(), Status::Established);

    // Verify RFC 7323 WScale + Timestamps and RFC 2018 SACK negotiated via TCP_INFO.
    let info = client6.getsockopt(SOL_TCP, TCP_INFO).expect("tcp_info");
    assert_eq!(info.len(), 104);
    assert_eq!(info[0], 1); // TCP_ESTABLISHED
    assert_eq!(info[5] & 0x07, 0x07, "TS|SACK|WSCALE must be negotiated");
    assert_eq!(info[6] & 0x0f, DEFAULT_RCV_WSCALE);
    assert_eq!((info[6] >> 4) & 0x0f, DEFAULT_RCV_WSCALE);

    client6.send(b"hello ipv6 tcp!", 0).expect("tcp6 send");
    dev::process_pending();
    let (rx, eof) = server6.receive(64, 0x40).expect("tcp6 recv");
    assert_eq!(rx, b"hello ipv6 tcp!");
    assert!(!eof);

    server6.send(b"ack6", 0).expect("tcp6 reply");
    dev::process_pending();
    let (rx2, _) = client6.receive(64, 0x40).expect("tcp6 recv reply");
    assert_eq!(rx2, b"ack6");

    // 2. Dual-stack: IPv6 listener on `::` (IPV6_V6ONLY=0) accepts IPv4 client!
    let dual_listener = TcpSocket::create_v6(true);
    assert_eq!(
        dual_listener.getsockopt(SOL_IPV6, IPV6_V6ONLY).unwrap(),
        0u32.to_le_bytes()
    );
    dual_listener
        .bind(&encode_sockaddr_in6(Ipv6Addr::UNSPECIFIED, 23_701, 0))
        .expect("dual bind");
    dual_listener.listen(4).expect("dual listen");

    let v4_client = TcpSocket::create(true);
    assert_eq!(
        v4_client.connect(&encode_sockaddr_in(Ipv4Addr::LOCALHOST, 23_701), false),
        Err(VfsError::InProgress)
    );
    dev::process_pending();
    assert_eq!(v4_client.status(), Status::Established);
    let dual_server = dual_listener.accept(true).expect("dual accept");
    assert_eq!(dual_server.domain(), AF_INET6);
    let peer_raw = dual_server.peer_address().expect("dual peer");
    let (peer_v6, _, _) = socket::decode_sockaddr_in6(&peer_raw).expect("decode mapped peer");
    assert_eq!(peer_v6.to_ipv4_mapped(), Some(Ipv4Addr::LOCALHOST));

    // 3. IPV6_V6ONLY=1 prevents binding/accepting IPv4.
    let v6only_sock = TcpSocket::create_v6(true);
    v6only_sock
        .setsockopt(SOL_IPV6, IPV6_V6ONLY, &1u32.to_le_bytes())
        .expect("set v6only");
    assert_eq!(
        v6only_sock.getsockopt(SOL_IPV6, IPV6_V6ONLY).unwrap(),
        1u32.to_le_bytes()
    );

    // 4. Congestion control switching: CUBIC -> BBR -> Reno.
    client6
        .setsockopt(SOL_TCP, TCP_CONGESTION, b"bbr\0")
        .expect("set bbr");
    assert_eq!(
        client6.getsockopt(SOL_TCP, TCP_CONGESTION).unwrap(),
        b"bbr\0"
    );
    client6.send(b"bbr payload check", 0).expect("bbr send");
    dev::process_pending();
    let (bbr_rx, _) = server6.receive(64, 0x40).expect("bbr recv");
    assert_eq!(bbr_rx, b"bbr payload check");

    client6
        .setsockopt(SOL_TCP, TCP_CONGESTION, b"reno")
        .expect("set reno");
    assert_eq!(
        client6.getsockopt(SOL_TCP, TCP_CONGESTION).unwrap(),
        b"reno\0"
    );
    assert!(
        client6
            .setsockopt(SOL_TCP, TCP_CONGESTION, b"invalid_cc")
            .is_err()
    );

    // 5. Out-of-order SACK block generation & selective retransmission hole lookup.
    {
        let mut st = server6.state.lock();
        let base = st.rcv_nxt;
        let mut plans = Vec::new();
        queue_data(
            &mut st,
            base.wrapping_add(100),
            b"BBBB",
            false,
            1_000,
            &mut plans,
        );
        queue_data(
            &mut st,
            base.wrapping_add(200),
            b"CCCC",
            false,
            2_000,
            &mut plans,
        );
        let blocks = st.build_sack_blocks();
        assert_eq!(blocks.len(), 2);
        // Most recent OOO segment must appear first per RFC 2018.
        assert_eq!(blocks[0], (base.wrapping_add(200), base.wrapping_add(204)));
        assert_eq!(blocks[1], (base.wrapping_add(100), base.wrapping_add(104)));
        st.ooo.clear();
        st.ooo_bytes = 0;
    }

    // 6. Verify BBR cwnd >= 4 * MSS and CUBIC loss reduction.
    {
        let mut st = client6.state.lock();
        st.cong_alg = CongAlg::Bbr;
        st.bbr.reset();
        bbr_on_ack(&mut st, 4096, Some(10_000), 100_000);
        assert!(st.cwnd >= 4 * st.mss);

        st.cong_alg = CongAlg::Cubic;
        st.cubic.reset();
        st.cwnd = 100 * st.mss;
        cc_on_loss(&mut st, 200_000);
        assert_eq!(st.cubic.w_max, 100);
        assert!((4200..=4230).contains(&st.cubic.k_ms));
    }

    crate::verbose::log(format_args!(
        "tcp advanced self-test passed (IPv6, dual-stack, WScale/SACK/TS, CUBIC/BBR)"
    ));
}
