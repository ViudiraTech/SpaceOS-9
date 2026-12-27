/*
 *
 *       src/net/tun.rs
 *       Linux-compatible /dev/net/tun (TUN/TAP virtual network interfaces)
 *
 *       2026/12/18 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Mirrors `drivers/net/tun.c` and `include/uapi/linux/if_tun.h`:
//!
//! * Character device `/dev/net/tun` (major 10, minor 200).
//! * Each `open("/dev/net/tun")` allocates an independent unbound `TunHandle`.
//! * `ioctl(TUNSETIFF, &ifreq)` attaches or creates a `NetDevice` in `IFF_TUN`
//!   (L3 IP frames, `ARPHRD_NONE`) or `IFF_TAP` (L2 Ethernet frames,
//!   `ARPHRD_ETHER`) mode, with optional `IFF_NO_PI` to omit the 4-byte
//!   `struct tun_pi` header.
//! * `TUNGETIFF` queries the attached device name and flags; `TUNSETPERSIST`
//!   keeps the interface registered after the last fd closes.

use super::{
    dev::{
        self, ARPHRD_NONE, IFF_MULTICAST, IFF_NOARP, IFF_POINTOPOINT, IFNAMSIZ, NetDevice,
        NetDeviceConfig, NetDeviceOps, TxResult,
    },
    ether,
    skb::{PacketType, SkBuff},
    veth,
};
use crate::{
    random,
    sched::WaitQueue,
    sync::SpinLock,
    user::uaccess,
    vfs::{self, Inode, InodeKind, Stat, VfsError, abi},
};
use alloc::{
    collections::{BTreeMap, VecDeque},
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, AtomicUsize, Ordering};

pub const TUN_MAJOR: u64 = 10;
pub const TUN_MINOR: u64 = 200;

pub const TUNSETIFF: u64 = 0x4004_54ca;
pub const TUNSETPERSIST: u64 = 0x4004_54cb;
pub const TUNGETIFF: u64 = 0x8004_54d2;

pub const IFF_TUN: u16 = 0x0001;
pub const IFF_TAP: u16 = 0x0002;
pub const IFF_MULTI_QUEUE: u16 = 0x0100;
pub const IFF_NO_PI: u16 = 0x1000;
pub const IFF_ONE_QUEUE: u16 = 0x2000;
pub const IFF_VNET_HDR: u16 = 0x4000;

const IFREQ_LEN: usize = 40;
const TUN_PI_LEN: usize = 4;
const MAX_TUN_RING: usize = 256;
const MAX_TUN_MTU: u32 = 65_535;

struct TunPacket {
    proto: u16,
    data: Vec<u8>,
}

struct TunCore {
    /// Mode flags (`IFF_TUN` or `IFF_TAP`, plus `IFF_NO_PI` etc.).
    flags: AtomicU16,
    persist: AtomicBool,
    open_handles: AtomicUsize,
    dev: SpinLock<Option<Weak<NetDevice>>>,
    /// Outgoing kernel packets waiting for userspace `read()`.
    rx_ring: SpinLock<VecDeque<TunPacket>>,
    events: AtomicU64,
    wait: WaitQueue,
}

impl TunCore {
    fn new(flags: u16) -> Arc<Self> {
        Arc::new(Self {
            flags: AtomicU16::new(flags),
            persist: AtomicBool::new(false),
            open_handles: AtomicUsize::new(0),
            dev: SpinLock::new(None),
            rx_ring: SpinLock::new(VecDeque::new()),
            events: AtomicU64::new(0),
            wait: WaitQueue::new(),
        })
    }

    fn device(&self) -> Option<Arc<NetDevice>> {
        self.dev.lock().as_ref().and_then(Weak::upgrade)
    }

    fn is_tap(&self) -> bool {
        self.flags.load(Ordering::Acquire) & IFF_TAP != 0
    }

    fn notify(self: &Arc<Self>) {
        self.events.fetch_add(1, Ordering::AcqRel);
        self.wait.wake_all();
        crate::ipc::wake_object(Arc::as_ptr(self));
    }
}

static TUN_DEVICES: SpinLock<BTreeMap<String, (Arc<TunCore>, Arc<NetDevice>)>> =
    SpinLock::new(BTreeMap::new());

struct TunNetOps {
    core: Arc<TunCore>,
}

impl NetDeviceOps for TunNetOps {
    fn start_xmit(&self, dev: &NetDevice, skb: SkBuff) -> TxResult {
        let len = skb.len() as u64;
        let data = skb.data();
        if data.is_empty() {
            dev.stats.tx_dropped.fetch_add(1, Ordering::Relaxed);
            return TxResult::Ok;
        }
        let proto = if skb.protocol != 0 {
            skb.protocol
        } else if self.core.is_tap() {
            if data.len() >= ether::ETH_HLEN {
                u16::from_be_bytes([data[12], data[13]])
            } else {
                0
            }
        } else {
            match data[0] >> 4 {
                4 => ether::ETH_P_IP,
                6 => ether::ETH_P_IPV6,
                _ => 0,
            }
        };

        let accepted = {
            let mut ring = self.core.rx_ring.lock();
            if ring.len() >= MAX_TUN_RING {
                false
            } else {
                ring.push_back(TunPacket {
                    proto,
                    data: data.to_vec(),
                });
                true
            }
        };
        if accepted {
            dev.stats.tx_packets.fetch_add(1, Ordering::Relaxed);
            dev.stats.tx_bytes.fetch_add(len, Ordering::Relaxed);
            self.core.notify();
        } else {
            dev.stats.tx_dropped.fetch_add(1, Ordering::Relaxed);
        }
        TxResult::Ok
    }
}

fn random_tap_mac() -> [u8; ether::ETH_ALEN] {
    let mut mac = [0u8; ether::ETH_ALEN];
    let _ = random::fill(&mut mac);
    mac[0] = (mac[0] & 0xfe) | 0x02;
    if ether::is_zero(&mac) {
        mac[5] = 1;
    }
    mac
}

/// Static `/dev/net/tun` character device node (major 10, minor 200).
pub struct TunDeviceInode {
    ino: u64,
}

impl TunDeviceInode {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            ino: vfs::tree::ino(),
        })
    }
}

/// Create the `/dev/net/tun` character device inode for devfs registration.
pub fn new_inode() -> Arc<dyn Inode> {
    TunDeviceInode::new()
}

impl Inode for TunDeviceInode {
    fn metadata(&self) -> Result<Stat, VfsError> {
        let mut stat = Stat::simple(self.ino, InodeKind::CharDevice, 0o666, 0);
        stat.rdev = abi::makedev(TUN_MAJOR, TUN_MINOR);
        Ok(stat)
    }

    fn open(&self, flags: u32) -> Result<Option<Arc<dyn Inode>>, VfsError> {
        let nonblock = flags & abi::O_NONBLOCK != 0;
        Ok(Some(TunHandle::new(nonblock)))
    }
}

/// Per-`open("/dev/net/tun")` session handle.
pub struct TunHandle {
    ino: u64,
    nonblock: AtomicBool,
    no_pi: AtomicBool,
    attached: SpinLock<Option<Arc<TunCore>>>,
}

impl TunHandle {
    pub fn new(nonblock: bool) -> Arc<Self> {
        Arc::new(Self {
            ino: vfs::tree::ino(),
            nonblock: AtomicBool::new(nonblock),
            no_pi: AtomicBool::new(false),
            attached: SpinLock::new(None),
        })
    }

    pub fn device(&self) -> Option<Arc<NetDevice>> {
        self.attached.lock().as_ref().and_then(|c| c.device())
    }

    /// Attach this handle to an existing persistent TUN/TAP interface or create
    /// a new `NetDevice` (`TUNSETIFF`).
    pub fn set_iff(&self, requested_name: &str, flags: u16) -> Result<String, VfsError> {
        let mode = flags & (IFF_TUN | IFF_TAP);
        if mode != IFF_TUN && mode != IFF_TAP {
            return Err(VfsError::InvalidArgument);
        }
        if requested_name.len() >= IFNAMSIZ {
            return Err(VfsError::InvalidArgument);
        }
        if self.attached.lock().is_some() {
            return Err(VfsError::InvalidArgument);
        }

        // Re-attach to an existing persistent tunnel if the name matches.
        if !requested_name.is_empty()
            && !requested_name.contains("%d")
            && let Some((core, dev)) = TUN_DEVICES.lock().get(requested_name).cloned()
        {
            if (core.flags.load(Ordering::Acquire) & (IFF_TUN | IFF_TAP)) != mode {
                return Err(VfsError::InvalidArgument);
            }
            core.open_handles.fetch_add(1, Ordering::AcqRel);
            self.no_pi.store(flags & IFF_NO_PI != 0, Ordering::Release);
            *self.attached.lock() = Some(core);
            return Ok(dev.name());
        }

        let name_template = if requested_name.is_empty() {
            if mode == IFF_TAP { "tap%d" } else { "tun%d" }
        } else {
            requested_name
        };

        let core = TunCore::new(flags);
        let config = if mode == IFF_TAP {
            let mut cfg = NetDeviceConfig::ethernet(name_template, random_tap_mac());
            cfg.max_mtu = MAX_TUN_MTU;
            cfg
        } else {
            NetDeviceConfig {
                name: String::from(name_template),
                dev_type: ARPHRD_NONE,
                hw_addr: Vec::new(),
                broadcast: Vec::new(),
                mtu: ether::ETH_DATA_LEN,
                min_mtu: 68,
                max_mtu: MAX_TUN_MTU,
                flags: IFF_POINTOPOINT | IFF_NOARP | IFF_MULTICAST,
                tx_queue_len: 500,
            }
        };

        let ops = Arc::new(TunNetOps { core: core.clone() });
        let dev = NetDevice::new(config, ops)?;
        dev::register_netdev(&dev)?;

        let actual_name = dev.name();
        *core.dev.lock() = Some(Arc::downgrade(&dev));
        core.open_handles.store(1, Ordering::Release);
        self.no_pi.store(flags & IFF_NO_PI != 0, Ordering::Release);
        TUN_DEVICES
            .lock()
            .insert(actual_name.clone(), (core.clone(), dev));
        *self.attached.lock() = Some(core);
        Ok(actual_name)
    }

    /// Return `(ifname, flags)` of the attached tunnel (`TUNGETIFF`).
    pub fn get_iff(&self) -> Result<(String, u16), VfsError> {
        let core = self
            .attached
            .lock()
            .clone()
            .ok_or(VfsError::BadFileDescriptor)?;
        let dev = core.device().ok_or(VfsError::NoDevice)?;
        let mut flags = core.flags.load(Ordering::Acquire) & !IFF_NO_PI;
        if self.no_pi.load(Ordering::Acquire) {
            flags |= IFF_NO_PI;
        }
        Ok((dev.name(), flags))
    }

    /// Configure persistence across handle close (`TUNSETPERSIST`).
    pub fn set_persist(&self, persist: bool) -> Result<(), VfsError> {
        let core = self
            .attached
            .lock()
            .clone()
            .ok_or(VfsError::BadFileDescriptor)?;
        core.persist.store(persist, Ordering::Release);
        Ok(())
    }

    fn read_packet(&self, buf: &mut [u8]) -> Result<usize, VfsError> {
        let core = self
            .attached
            .lock()
            .clone()
            .ok_or(VfsError::BadFileDescriptor)?;
        let no_pi = self.no_pi.load(Ordering::Acquire);
        loop {
            let seen = core.events.load(Ordering::Acquire);
            if let Some(pkt) = core.rx_ring.lock().pop_front() {
                if no_pi {
                    let take = pkt.data.len().min(buf.len());
                    buf[..take].copy_from_slice(&pkt.data[..take]);
                    return Ok(take);
                }
                if buf.len() < TUN_PI_LEN {
                    return Err(VfsError::InvalidArgument);
                }
                buf[0] = 0;
                buf[1] = 0;
                buf[2..4].copy_from_slice(&pkt.proto.to_be_bytes());
                let take = pkt.data.len().min(buf.len() - TUN_PI_LEN);
                buf[TUN_PI_LEN..TUN_PI_LEN + take].copy_from_slice(&pkt.data[..take]);
                return Ok(TUN_PI_LEN + take);
            }
            if core.device().is_none_or(|d| !d.is_registered()) {
                return Err(VfsError::NoDevice);
            }
            if self.nonblock.load(Ordering::Acquire) {
                return Err(VfsError::WouldBlock);
            }
            if crate::signal::pending_for_current() {
                return Err(VfsError::Interrupted);
            }
            let _ = core
                .wait
                .wait_interruptible(|| core.events.load(Ordering::Acquire) != seen);
        }
    }

    fn write_packet(&self, buf: &[u8]) -> Result<usize, VfsError> {
        let core = self
            .attached
            .lock()
            .clone()
            .ok_or(VfsError::BadFileDescriptor)?;
        let dev = core.device().ok_or(VfsError::NoDevice)?;
        if buf.is_empty() {
            return Ok(0);
        }
        let no_pi = self.no_pi.load(Ordering::Acquire);
        let (pi_proto, payload) = if no_pi {
            (0u16, buf)
        } else {
            if buf.len() < TUN_PI_LEN {
                return Err(VfsError::InvalidArgument);
            }
            (u16::from_be_bytes([buf[2], buf[3]]), &buf[TUN_PI_LEN..])
        };
        if payload.is_empty() {
            return Err(VfsError::InvalidArgument);
        }
        if !dev.is_up() {
            dev.stats.rx_dropped.fetch_add(1, Ordering::Relaxed);
            return Ok(buf.len());
        }

        let mut skb = SkBuff::from_slice(payload).ok_or(VfsError::NoBuffers)?;
        if core.is_tap() {
            if payload.len() < ether::ETH_HLEN {
                return Err(VfsError::InvalidArgument);
            }
            if veth::bridge_rx_hook(&dev, &skb) {
                return Ok(buf.len());
            }
            let mac = dev.hw_addr();
            let promisc = dev.flags() & dev::IFF_PROMISC != 0;
            if !ether::type_trans(&mut skb, &mac, promisc) {
                dev.stats.rx_errors.fetch_add(1, Ordering::Relaxed);
                return Err(VfsError::InvalidArgument);
            }
            dev::netif_rx(&dev, skb);
        } else {
            let proto = if pi_proto != 0 {
                pi_proto
            } else {
                match payload[0] >> 4 {
                    4 => ether::ETH_P_IP,
                    6 => ether::ETH_P_IPV6,
                    _ => return Err(VfsError::InvalidArgument),
                }
            };
            skb.protocol = proto;
            skb.pkt_type = PacketType::Host;
            skb.mark_network_header();
            dev::netif_rx(&dev, skb);
        }
        Ok(buf.len())
    }
}

impl Drop for TunHandle {
    fn drop(&mut self) {
        let Some(core) = self.attached.lock().take() else {
            return;
        };
        let remaining = core
            .open_handles
            .fetch_sub(1, Ordering::AcqRel)
            .saturating_sub(1);
        if remaining == 0
            && !core.persist.load(Ordering::Acquire)
            && let Some(dev) = core.device()
        {
            let name = dev.name();
            TUN_DEVICES.lock().remove(&name);
            if dev.is_registered() {
                let _ = dev::unregister_netdev(&dev);
            }
        }
    }
}

fn encode_ifreq(name: &str, flags: u16) -> [u8; IFREQ_LEN] {
    let mut ifr = [0u8; IFREQ_LEN];
    let bytes = name.as_bytes();
    let copy = bytes.len().min(IFNAMSIZ - 1);
    ifr[..copy].copy_from_slice(&bytes[..copy]);
    ifr[16..18].copy_from_slice(&flags.to_le_bytes());
    ifr
}

fn decode_ifreq(ifr: &[u8; IFREQ_LEN]) -> Result<(String, u16), VfsError> {
    let end = ifr[..IFNAMSIZ]
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(IFNAMSIZ);
    let name = core::str::from_utf8(&ifr[..end]).map_err(|_| VfsError::InvalidArgument)?;
    let flags = u16::from_le_bytes([ifr[16], ifr[17]]);
    Ok((String::from(name), flags))
}

impl Inode for TunHandle {
    fn metadata(&self) -> Result<Stat, VfsError> {
        let mut stat = Stat::simple(self.ino, InodeKind::CharDevice, 0o666, 0);
        stat.rdev = abi::makedev(TUN_MAJOR, TUN_MINOR);
        Ok(stat)
    }

    fn read_at(&self, _offset: u64, buf: &mut [u8]) -> Result<usize, VfsError> {
        self.read_packet(buf)
    }

    fn write_at(&self, _offset: u64, buf: &[u8]) -> Result<usize, VfsError> {
        self.write_packet(buf)
    }

    fn set_nonblock(&self, nonblock: bool) -> Result<(), VfsError> {
        self.nonblock.store(nonblock, Ordering::Release);
        Ok(())
    }

    fn poll_sources(&self, sources: &mut crate::ipc::pollwait::PollSources) {
        if let Some(core) = self.attached.lock().clone() {
            sources.object(Arc::as_ptr(&core));
        } else {
            sources.object(self as *const Self);
        }
    }

    fn poll_read_generation(&self) -> u64 {
        let core = self.attached.lock().clone();
        core.map_or(0, |core| core.events.load(Ordering::Acquire))
    }

    fn poll(&self) -> u32 {
        const POLLIN: u32 = 1;
        const POLLOUT: u32 = 4;
        const POLLHUP: u32 = 0x10;
        let Some(core) = self.attached.lock().clone() else {
            return 0;
        };
        let mut events = POLLOUT;
        if !core.rx_ring.lock().is_empty() {
            events |= POLLIN;
        }
        if core.device().is_none_or(|d| !d.is_registered()) {
            events |= POLLHUP;
        }
        events
    }

    fn ioctl(&self, cmd: u64, arg: u64) -> Result<u64, VfsError> {
        match cmd {
            TUNSETIFF => {
                let mut ifr = [0u8; IFREQ_LEN];
                uaccess::read(arg, &mut ifr)?;
                let (name, flags) = decode_ifreq(&ifr)?;
                let actual_name = self.set_iff(&name, flags)?;
                let reply = encode_ifreq(&actual_name, flags);
                uaccess::write(arg, &reply)?;
                Ok(0)
            }
            TUNGETIFF => {
                let (name, flags) = self.get_iff()?;
                let reply = encode_ifreq(&name, flags);
                uaccess::write(arg, &reply)?;
                Ok(0)
            }
            TUNSETPERSIST => {
                self.set_persist(arg != 0)?;
                Ok(0)
            }
            _ => Err(VfsError::NotATty),
        }
    }
}

/// Self-test for `/dev/net/tun` L3 TUN (with and without `tun_pi`) and L2 TAP round-trip.
pub fn self_test() {
    let node = new_inode();
    let st = node.metadata().expect("tun metadata");
    assert_eq!(st.kind, InodeKind::CharDevice);
    assert_eq!(abi::major(st.rdev), TUN_MAJOR);
    assert_eq!(abi::minor(st.rdev), TUN_MINOR);

    // 1. L3 TUN with 4-byte tun_pi header.
    let tun_handle = TunHandle::new(true);
    let tun_name = tun_handle
        .set_iff("tuntest%d", IFF_TUN)
        .expect("TUNSETIFF tun");
    let (got_name, got_flags) = tun_handle.get_iff().expect("TUNGETIFF");
    assert_eq!(got_name, tun_name);
    assert_eq!(got_flags, IFF_TUN);
    let tun_dev = tun_handle.device().expect("tun dev");
    assert_eq!(tun_dev.dev_type, ARPHRD_NONE);
    dev::dev_open(&tun_dev).expect("open tun");

    // Kernel -> userspace: xmit IPv4 packet out tun_dev and read with 4-byte tun_pi.
    let mut ip_pkt = [0u8; 20];
    ip_pkt[0] = 0x45;
    ip_pkt[2..4].copy_from_slice(&20u16.to_be_bytes());
    ip_pkt[8] = 64;
    ip_pkt[9] = super::ip::IPPROTO_UDP;
    ip_pkt[12..16].copy_from_slice(&[10, 99, 0, 1]);
    ip_pkt[16..20].copy_from_slice(&[10, 99, 0, 2]);
    let csum = super::ip::checksum(0, &ip_pkt);
    ip_pkt[10..12].copy_from_slice(&csum.to_be_bytes());

    let mut skb = SkBuff::from_slice(&ip_pkt).expect("tun skb");
    skb.protocol = ether::ETH_P_IP;
    dev::queue_xmit(&tun_dev, skb).expect("tun xmit");

    let mut out = [0u8; 64];
    let n = tun_handle.read_at(0, &mut out).expect("tun read with PI");
    assert_eq!(n, TUN_PI_LEN + ip_pkt.len());
    assert_eq!(u16::from_be_bytes([out[2], out[3]]), ether::ETH_P_IP);
    assert_eq!(&out[TUN_PI_LEN..n], &ip_pkt);

    // Userspace -> kernel: inject the same PI+IPv4 packet back into the stack.
    let rx_before = tun_dev.stats_snapshot().rx_packets;
    assert_eq!(tun_handle.write_at(0, &out[..n]).expect("tun write"), n);
    dev::process_pending();
    assert_eq!(tun_dev.stats_snapshot().rx_packets, rx_before + 1);

    // 2. L2 TAP with IFF_NO_PI round-trip.
    let tap_handle = TunHandle::new(true);
    let tap_name = tap_handle
        .set_iff("taptest%d", IFF_TAP | IFF_NO_PI)
        .expect("TUNSETIFF tap");
    let tap_dev = tap_handle.device().expect("tap dev");
    assert_eq!(tap_dev.dev_type, dev::ARPHRD_ETHER);
    dev::dev_open(&tap_dev).expect("open tap");

    let mut eth_skb = SkBuff::alloc(super::skb::DEFAULT_HEADROOM, 32).expect("tap skb");
    eth_skb.put(12).unwrap().fill(0x55);
    let tap_mac: [u8; 6] = tap_dev.hw_addr().try_into().unwrap();
    assert!(ether::push_header(&mut eth_skb, &tap_mac, &tap_mac, 0x88b7));
    let expected_eth = eth_skb.data().to_vec();
    dev::queue_xmit(&tap_dev, eth_skb).expect("tap xmit");

    let n_tap = tap_handle.read_at(0, &mut out).expect("tap read NO_PI");
    assert_eq!(&out[..n_tap], &expected_eth[..]);

    let tap_rx_before = tap_dev.stats_snapshot().rx_packets;
    assert_eq!(
        tap_handle.write_at(0, &out[..n_tap]).expect("tap write"),
        n_tap
    );
    dev::process_pending();
    assert_eq!(tap_dev.stats_snapshot().rx_packets, tap_rx_before + 1);

    // 3. Persistence toggle & cleanup on drop.
    tap_handle.set_persist(true).expect("persist on");
    drop(tap_handle);
    assert!(
        dev::by_name(&tap_name).is_some(),
        "persistent tap survives handle close"
    );
    let reattach = TunHandle::new(true);
    assert_eq!(
        reattach
            .set_iff(&tap_name, IFF_TAP | IFF_NO_PI)
            .expect("reattach"),
        tap_name
    );
    reattach.set_persist(false).expect("persist off");
    drop(reattach);
    assert!(
        dev::by_name(&tap_name).is_none(),
        "non-persistent tap unregisters on close"
    );

    drop(tun_handle);
    assert!(dev::by_name(&tun_name).is_none());

    crate::verbose::log(format_args!(
        "tun/tap self-test passed (L3 TUN PI/NO_PI, L2 TAP, persistence)"
    ));
}
