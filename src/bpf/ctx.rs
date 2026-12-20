/*
 *
 *       src/bpf/ctx.rs
 *       Program types, attach types and program context layouts
 *
 *       2026/12/19 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! The context a program receives in R1, and which bytes of it the program
//! may read. One table serves the verifier (`*_is_valid_access` in Linux)
//! and the interpreter, which repeats the check at run time.

pub const BPF_PROG_TYPE_CGROUP_SKB: u32 = 8;
pub const BPF_PROG_TYPE_CGROUP_DEVICE: u32 = 15;
pub const BPF_PROG_TYPE_SOCKET_FILTER: u32 = 1;
pub const BPF_PROG_TYPE_LSM: u32 = 29;

pub const BPF_CGROUP_INET_INGRESS: u32 = 0;
pub const BPF_CGROUP_INET_EGRESS: u32 = 1;
pub const BPF_CGROUP_DEVICE: u32 = 6;
pub const BPF_LSM_MAC: u32 = 27;

// Synthetic kernel object tags passed to `lsm/file_open` programs.
pub const BPF_OBJ_FILE: u8 = 1;
pub const BPF_OBJ_INODE: u8 = 2;
pub const BPF_OBJ_SUPER_BLOCK: u8 = 3;

/// `attach_type_to_prog_type` for the attach points this kernel runs.
pub fn attach_prog_type(attach_type: u32) -> Option<u32> {
    match attach_type {
        BPF_CGROUP_INET_INGRESS | BPF_CGROUP_INET_EGRESS => Some(BPF_PROG_TYPE_CGROUP_SKB),
        BPF_CGROUP_DEVICE => Some(BPF_PROG_TYPE_CGROUP_DEVICE),
        _ => None,
    }
}

// `struct __sk_buff` offsets (include/uapi/linux/bpf.h).
pub const SKB_LEN: u32 = 0;
pub const SKB_PKT_TYPE: u32 = 4;
pub const SKB_MARK: u32 = 8;
pub const SKB_QUEUE_MAPPING: u32 = 12;
pub const SKB_PROTOCOL: u32 = 16;
pub const SKB_VLAN_PRESENT: u32 = 20;
pub const SKB_VLAN_TCI: u32 = 24;
pub const SKB_VLAN_PROTO: u32 = 28;
pub const SKB_PRIORITY: u32 = 32;
pub const SKB_INGRESS_IFINDEX: u32 = 36;
pub const SKB_IFINDEX: u32 = 40;
pub const SKB_TC_INDEX: u32 = 44;
pub const SKB_HASH: u32 = 68;

/// `__sk_buff` fields a cgroup skb program may read. Each is a `__u32` the
/// program may also read in naturally aligned 1- or 2-byte pieces
/// (`bpf_ctx_narrow_access_ok`). Fields that would need socket or
/// classifier state this kernel does not keep (`cb[]`, `tc_classid`,
/// `data`/`data_end` direct packet access, the `sk` fields) are refused by
/// the verifier rather than answered with made-up values.
const SKB_FIELDS: [u32; 13] = [
    SKB_LEN,
    SKB_PKT_TYPE,
    SKB_MARK,
    SKB_QUEUE_MAPPING,
    SKB_PROTOCOL,
    SKB_VLAN_PRESENT,
    SKB_VLAN_TCI,
    SKB_VLAN_PROTO,
    SKB_PRIORITY,
    SKB_INGRESS_IFINDEX,
    SKB_IFINDEX,
    SKB_TC_INDEX,
    SKB_HASH,
];

// `struct bpf_cgroup_dev_ctx`.
pub const DEV_ACCESS_TYPE: u32 = 0;
pub const DEV_MAJOR: u32 = 4;
pub const DEV_MINOR: u32 = 8;

// Device and access encodings of `bpf_cgroup_dev_ctx.access_type`: the low
// 16 bits are the device type, the high 16 bits the access mask.
pub const BPF_DEVCG_DEV_BLOCK: u32 = 1;
pub const BPF_DEVCG_DEV_CHAR: u32 = 2;
pub const BPF_DEVCG_ACC_MKNOD: u32 = 1;
pub const BPF_DEVCG_ACC_READ: u32 = 2;
pub const BPF_DEVCG_ACC_WRITE: u32 = 4;

/// Whether a load of `size` bytes at `off` into the context of `prog_type`
/// is allowed. Writes are never allowed for the supported types: cgroup
/// skb programs see the packet read-only here, and `cgroup_dev_is_valid_access`
/// refuses every write.
pub fn ctx_read_ok(prog_type: u32, off: i64, size: usize) -> bool {
    if off < 0 || !matches!(size, 1 | 2 | 4 | 8) || off % size as i64 != 0 {
        return false;
    }
    let off = off as u32;
    let size = size as u32;
    match prog_type {
        BPF_PROG_TYPE_CGROUP_SKB | BPF_PROG_TYPE_SOCKET_FILTER => {
            let field = off & !3;
            SKB_FIELDS.contains(&field) && size <= 4
        }
        BPF_PROG_TYPE_CGROUP_DEVICE => match off & !3 {
            // Only access_type may be read in narrow pieces.
            DEV_ACCESS_TYPE => size <= 4,
            DEV_MAJOR | DEV_MINOR => size == 4,
            _ => false,
        },
        BPF_PROG_TYPE_LSM => (off == 0 || off == 8) && size == 8,
        _ => false,
    }
}

/// `struct sk_buff` facts a cgroup skb program can observe. `data` starts at
/// the network header, as `__cgroup_bpf_run_filter_skb` arranges, and `len`
/// counts the bytes from there.
pub struct SkbCtx<'a> {
    pub data: &'a [u8],
    pub pkt_type: u32,
    pub mark: u32,
    /// `skb->protocol`: the EtherType in network byte order as stored in
    /// memory, so a host-order u32 load yields `htons(ETH_P_IP)`.
    pub protocol_be: u16,
    pub priority: u32,
    pub ingress_ifindex: u32,
    pub ifindex: u32,
}

impl SkbCtx<'_> {
    fn field(&self, field: u32) -> u32 {
        match field {
            SKB_LEN => self.data.len() as u32,
            SKB_PKT_TYPE => self.pkt_type,
            SKB_MARK => self.mark,
            SKB_PROTOCOL => u16::from_ne_bytes(self.protocol_be.to_be_bytes()) as u32,
            SKB_PRIORITY => self.priority,
            SKB_INGRESS_IFINDEX => self.ingress_ifindex,
            SKB_IFINDEX => self.ifindex,
            // No transmit queue selection, hardware VLAN acceleration,
            // traffic-control index or flow hash exists in this stack:
            // these are the values Linux reports for such an skb.
            _ => 0,
        }
    }
}

pub struct DevCtx {
    pub access_type: u32,
    pub major: u32,
    pub minor: u32,
}

pub enum Ctx<'a> {
    Socket(SkbCtx<'a>),
    Skb(SkbCtx<'a>),
    Dev(DevCtx),
    LsmFileOpen { magic: u64, ret: i32 },
}

impl Ctx<'_> {
    pub fn prog_type(&self) -> u32 {
        match self {
            Ctx::Socket(_) => BPF_PROG_TYPE_SOCKET_FILTER,
            Ctx::Skb(_) => BPF_PROG_TYPE_CGROUP_SKB,
            Ctx::Dev(_) => BPF_PROG_TYPE_CGROUP_DEVICE,
            Ctx::LsmFileOpen { .. } => BPF_PROG_TYPE_LSM,
        }
    }

    /// Little-endian narrow-load semantics of `convert_ctx_access`: the
    /// bytes of the 32-bit field at `off - field`.
    pub fn read(&self, off: u32, size: usize) -> u64 {
        if let Ctx::LsmFileOpen { ret, .. } = *self {
            return if off == 8 { ret as i64 as u64 } else { 0 };
        }
        let field = off & !3;
        let value = match self {
            Ctx::Skb(skb) | Ctx::Socket(skb) => skb.field(field),
            Ctx::Dev(dev) => match field {
                DEV_ACCESS_TYPE => dev.access_type,
                DEV_MAJOR => dev.major,
                _ => dev.minor,
            },
            Ctx::LsmFileOpen { .. } => unreachable!(),
        };
        let shifted = value >> ((off - field) * 8);
        match size {
            1 => shifted as u8 as u64,
            2 => shifted as u16 as u64,
            _ => shifted as u64,
        }
    }
}
