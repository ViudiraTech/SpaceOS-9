/*
 *
 *       src/net/veth.rs
 *       Virtual Ethernet pairs (veth) and L2 Ethernet learning bridge
 *
 *       2026/12/18 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Mirrors `drivers/net/veth.c` and `net/bridge/br_*.c`:
//!
//! * `veth`: a linked pair of Ethernet `NetDevice`s where `start_xmit` on one
//!   side delivers the frame into the peer's receive path (or into its bridge
//!   master if enslaved). Carrier is ON only while both ends are UP.
//! * `bridge`: an L2 learning switch (`ARPHRD_ETHER`) maintaining a MAC
//!   forwarding database (FDB) with 300-second aging, unicast forwarding,
//!   broadcast/unknown flooding, and local delivery to the bridge interface.

use super::{
    dev::{self, ARPHRD_ETHER, NetDevice, NetDeviceConfig, NetDeviceOps, TxResult},
    ether,
    skb::SkBuff,
};
use crate::{random, sync::SpinLock, time, vfs::VfsError};
use alloc::{
    collections::BTreeMap,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// Bridge FDB entry aging timeout (300 seconds, matching Linux `BR_DEFAULT_AGEING_TIME`).
const FDB_AGE_US: u64 = 300_000_000;
const FDB_MAX_ENTRIES: usize = 1024;
const MAX_VIRTUAL_MTU: u32 = 65_535;

fn random_local_mac() -> [u8; ether::ETH_ALEN] {
    let mut mac = [0u8; ether::ETH_ALEN];
    let _ = random::fill(&mut mac);
    // Clear multicast bit (bit 0) and set locally-administered bit (bit 1).
    mac[0] = (mac[0] & 0xfe) | 0x02;
    if ether::is_zero(&mac) {
        mac[5] = 1;
    }
    mac
}

// ---- Global Registries & Cleanup Notifier ----------------------------------

struct VethRecord {
    ops: Arc<VethOps>,
    peer: Weak<NetDevice>,
}

#[derive(Clone, Copy, Debug)]
struct FdbEntry {
    port_ifindex: u32,
    updated_us: u64,
}

struct BridgeCore {
    bridge_ifindex: AtomicU32,
    dev: SpinLock<Option<Weak<NetDevice>>>,
    ports: SpinLock<Vec<u32>>,
    fdb: SpinLock<BTreeMap<[u8; ether::ETH_ALEN], FdbEntry>>,
}

static VETH_REGISTRY: SpinLock<BTreeMap<u32, VethRecord>> = SpinLock::new(BTreeMap::new());
static BRIDGES: SpinLock<BTreeMap<u32, Arc<BridgeCore>>> = SpinLock::new(BTreeMap::new());
static PORT_MASTER: SpinLock<BTreeMap<u32, u32>> = SpinLock::new(BTreeMap::new());
static NOTIFIER_INSTALLED: AtomicBool = AtomicBool::new(false);

fn ensure_notifier() {
    if !NOTIFIER_INSTALLED.swap(true, Ordering::AcqRel) {
        dev::register_notifier(on_netdev_event);
    }
}

fn on_netdev_event(event: dev::NetdevEvent, device: &Arc<NetDevice>) {
    if event != dev::NetdevEvent::Unregister {
        return;
    }
    let idx = device.ifindex();

    // Clean up veth peer reference if this was a veth end.
    let veth_peer = {
        let mut reg = VETH_REGISTRY.lock();
        if let Some(rec) = reg.remove(&idx) {
            *rec.ops.peer.lock() = None;
            let peer_dev = rec.peer.upgrade();
            if let Some(ref peer) = peer_dev
                && let Some(peer_rec) = reg.get(&peer.ifindex())
            {
                *peer_rec.ops.peer.lock() = None;
            }
            peer_dev
        } else {
            None
        }
    };
    if let Some(peer) = veth_peer {
        peer.carrier_off();
    }

    // If this device was enslaved to a bridge, detach it cleanly.
    let _ = bridge_del_port(idx);

    // If this device itself was a bridge, release all enslaved ports and remove it.
    if let Some(core) = BRIDGES.lock().remove(&idx) {
        let ports = core::mem::take(&mut *core.ports.lock());
        let mut masters = PORT_MASTER.lock();
        for port in ports {
            if masters.get(&port) == Some(&idx) {
                masters.remove(&port);
            }
        }
        core.fdb.lock().clear();
        *core.dev.lock() = None;
    }
}

// ---- veth Implementation ---------------------------------------------------

struct VethOps {
    peer: SpinLock<Option<Weak<NetDevice>>>,
}

impl VethOps {
    fn peer_device(&self) -> Option<Arc<NetDevice>> {
        self.peer.lock().as_ref().and_then(Weak::upgrade)
    }
}

impl NetDeviceOps for VethOps {
    fn open(&self, dev: &NetDevice) -> Result<(), VfsError> {
        // `dev::open_locked` sets `dev.up = true` right after `ops.open`, so
        // checking `peer.is_up()` tells us whether both ends are now UP.
        if let Some(peer) = self.peer_device()
            && peer.is_up()
        {
            dev.carrier_on();
            peer.carrier_on();
        } else {
            dev.carrier_off();
        }
        Ok(())
    }

    fn stop(&self, dev: &NetDevice) -> Result<(), VfsError> {
        dev.carrier_off();
        if let Some(peer) = self.peer_device() {
            peer.carrier_off();
        }
        Ok(())
    }

    fn start_xmit(&self, dev: &NetDevice, mut skb: SkBuff) -> TxResult {
        let Some(peer) = self.peer_device() else {
            dev.stats.tx_dropped.fetch_add(1, Ordering::Relaxed);
            return TxResult::Ok;
        };
        if !peer.is_up() || !peer.is_registered() {
            dev.stats.tx_dropped.fetch_add(1, Ordering::Relaxed);
            return TxResult::Ok;
        }
        let len = skb.len() as u64;
        dev.stats.tx_packets.fetch_add(1, Ordering::Relaxed);
        dev.stats.tx_bytes.fetch_add(len, Ordering::Relaxed);

        // If the peer is enslaved to an L2 bridge, hand the raw Ethernet frame
        // to the bridge before stripping the L2 header.
        if bridge_rx_hook(&peer, &skb) {
            return TxResult::Ok;
        }

        let peer_mac = peer.hw_addr();
        let promisc = peer.flags() & dev::IFF_PROMISC != 0;
        if !ether::type_trans(&mut skb, &peer_mac, promisc) {
            peer.stats.rx_errors.fetch_add(1, Ordering::Relaxed);
            return TxResult::Ok;
        }
        dev::netif_rx(&peer, skb);
        TxResult::Ok
    }
}

/// Create and register a connected `veth` pair `(name_a, name_b)`.
pub fn create_veth_pair(
    name_a: &str,
    name_b: &str,
) -> Result<(Arc<NetDevice>, Arc<NetDevice>), VfsError> {
    ensure_notifier();
    let ops_a = Arc::new(VethOps {
        peer: SpinLock::new(None),
    });
    let ops_b = Arc::new(VethOps {
        peer: SpinLock::new(None),
    });

    let mut cfg_a = NetDeviceConfig::ethernet(name_a, random_local_mac());
    cfg_a.max_mtu = MAX_VIRTUAL_MTU;
    let mut cfg_b = NetDeviceConfig::ethernet(name_b, random_local_mac());
    cfg_b.max_mtu = MAX_VIRTUAL_MTU;

    let dev_a = NetDevice::new(cfg_a, ops_a.clone())?;
    let dev_b = NetDevice::new(cfg_b, ops_b.clone())?;

    *ops_a.peer.lock() = Some(Arc::downgrade(&dev_b));
    *ops_b.peer.lock() = Some(Arc::downgrade(&dev_a));

    dev_a.carrier_off();
    dev_b.carrier_off();

    dev::register_netdev(&dev_a)?;
    if let Err(err) = dev::register_netdev(&dev_b) {
        *ops_a.peer.lock() = None;
        *ops_b.peer.lock() = None;
        let _ = dev::unregister_netdev(&dev_a);
        return Err(err);
    }

    {
        let mut reg = VETH_REGISTRY.lock();
        reg.insert(
            dev_a.ifindex(),
            VethRecord {
                ops: ops_a,
                peer: Arc::downgrade(&dev_b),
            },
        );
        reg.insert(
            dev_b.ifindex(),
            VethRecord {
                ops: ops_b,
                peer: Arc::downgrade(&dev_a),
            },
        );
    }

    Ok((dev_a, dev_b))
}

pub fn is_veth(ifindex: u32) -> bool {
    VETH_REGISTRY.lock().contains_key(&ifindex)
}

pub fn veth_peer(ifindex: u32) -> Option<Arc<NetDevice>> {
    VETH_REGISTRY
        .lock()
        .get(&ifindex)
        .and_then(|rec| rec.peer.upgrade())
}

// ---- Ethernet Bridge Implementation ----------------------------------------

struct BridgeOps {
    core: Arc<BridgeCore>,
}

impl NetDeviceOps for BridgeOps {
    fn start_xmit(&self, dev: &NetDevice, skb: SkBuff) -> TxResult {
        if skb.len() < ether::ETH_HLEN {
            dev.stats.tx_dropped.fetch_add(1, Ordering::Relaxed);
            return TxResult::Ok;
        }
        dev.stats.tx_packets.fetch_add(1, Ordering::Relaxed);
        dev.stats
            .tx_bytes
            .fetch_add(skb.len() as u64, Ordering::Relaxed);

        let mut dst_mac = [0u8; ether::ETH_ALEN];
        dst_mac.copy_from_slice(&skb.data()[0..6]);

        let now = time::uptime_micros();
        if !ether::is_multicast(&dst_mac) && !ether::is_broadcast(&dst_mac) {
            let learned_port = {
                let fdb = self.core.fdb.lock();
                fdb.get(&dst_mac).and_then(|entry| {
                    (now.saturating_sub(entry.updated_us) <= FDB_AGE_US)
                        .then_some(entry.port_ifindex)
                })
            };
            if let Some(target_idx) = learned_port
                && let Some(port_dev) = dev::by_index(target_idx)
                && port_dev.is_up()
            {
                let _ = dev::queue_xmit(&port_dev, skb);
                return TxResult::Ok;
            }
        }

        // Flood to every UP member port.
        let ports = self.core.ports.lock().clone();
        for port_idx in ports {
            if let Some(port_dev) = dev::by_index(port_idx)
                && port_dev.is_up()
                && let Some(copy) = skb.duplicate()
            {
                let _ = dev::queue_xmit(&port_dev, copy);
            }
        }
        TxResult::Ok
    }
}

/// Create and register an L2 Ethernet bridge device.
pub fn create_bridge(name: &str) -> Result<Arc<NetDevice>, VfsError> {
    ensure_notifier();
    let core = Arc::new(BridgeCore {
        bridge_ifindex: AtomicU32::new(0),
        dev: SpinLock::new(None),
        ports: SpinLock::new(Vec::new()),
        fdb: SpinLock::new(BTreeMap::new()),
    });
    let mut cfg = NetDeviceConfig::ethernet(name, random_local_mac());
    cfg.max_mtu = MAX_VIRTUAL_MTU;
    let dev = NetDevice::new(cfg, Arc::new(BridgeOps { core: core.clone() }))?;
    dev::register_netdev(&dev)?;
    let idx = dev.ifindex();
    core.bridge_ifindex.store(idx, Ordering::Release);
    *core.dev.lock() = Some(Arc::downgrade(&dev));
    BRIDGES.lock().insert(idx, core);
    Ok(dev)
}

/// Enslave an Ethernet `NetDevice` (`port_ifindex`) to `bridge_ifindex`.
pub fn bridge_add_port(bridge_ifindex: u32, port_ifindex: u32) -> Result<(), VfsError> {
    if bridge_ifindex == port_ifindex {
        return Err(VfsError::InvalidArgument);
    }
    let port_dev = dev::by_index(port_ifindex).ok_or(VfsError::NoDevice)?;
    if port_dev.dev_type != ARPHRD_ETHER {
        return Err(VfsError::InvalidArgument);
    }
    let core = {
        let bridges = BRIDGES.lock();
        if bridges.contains_key(&port_ifindex) {
            return Err(VfsError::InvalidArgument);
        }
        bridges
            .get(&bridge_ifindex)
            .cloned()
            .ok_or(VfsError::NoDevice)?
    };
    {
        let mut masters = PORT_MASTER.lock();
        if let Some(&existing) = masters.get(&port_ifindex) {
            if existing == bridge_ifindex {
                return Ok(());
            }
            return Err(VfsError::Busy);
        }
        masters.insert(port_ifindex, bridge_ifindex);
    }
    let mut ports = core.ports.lock();
    if !ports.contains(&port_ifindex) {
        ports.push(port_ifindex);
    }
    Ok(())
}

/// Detach an enslaved port from its bridge master.
pub fn bridge_del_port(port_ifindex: u32) -> Result<(), VfsError> {
    let Some(bridge_ifindex) = PORT_MASTER.lock().remove(&port_ifindex) else {
        return Err(VfsError::NotFound);
    };
    if let Some(core) = BRIDGES.lock().get(&bridge_ifindex).cloned() {
        core.ports.lock().retain(|&p| p != port_ifindex);
        core.fdb
            .lock()
            .retain(|_, entry| entry.port_ifindex != port_ifindex);
    }
    Ok(())
}

pub fn is_bridge(ifindex: u32) -> bool {
    BRIDGES.lock().contains_key(&ifindex)
}

/// Return the bridge master `ifindex` for a port, if enslaved (`IFLA_MASTER`).
pub fn master_of(port_ifindex: u32) -> Option<u32> {
    PORT_MASTER.lock().get(&port_ifindex).copied()
}

/// Return the `IFLA_INFO_KIND` string for virtual devices created by this module.
pub fn link_kind(ifindex: u32) -> Option<&'static str> {
    if is_veth(ifindex) {
        Some("veth")
    } else if is_bridge(ifindex) {
        Some("bridge")
    } else {
        None
    }
}

/// Lookup an active (non-aged) MAC entry in a bridge's FDB.
pub fn bridge_fdb_lookup(bridge_ifindex: u32, mac: [u8; ether::ETH_ALEN]) -> Option<u32> {
    let core = BRIDGES.lock().get(&bridge_ifindex).cloned()?;
    let now = time::uptime_micros();
    let fdb = core.fdb.lock();
    fdb.get(&mac).and_then(|entry| {
        (now.saturating_sub(entry.updated_us) <= FDB_AGE_US).then_some(entry.port_ifindex)
    })
}

/// Delete a virtual link (`veth` pair or `bridge`) for `RTM_DELLINK`.
pub fn delete_link(dev: &Arc<NetDevice>) -> Result<(), VfsError> {
    let idx = dev.ifindex();
    if is_veth(idx) {
        let peer = veth_peer(idx);
        dev::unregister_netdev(dev)?;
        if let Some(peer) = peer
            && peer.is_registered()
        {
            let _ = dev::unregister_netdev(&peer);
        }
        return Ok(());
    }
    if is_bridge(idx) {
        dev::unregister_netdev(dev)?;
        return Ok(());
    }
    Err(VfsError::NotSupported)
}

/// Bridge ingress hook (`br_handle_frame`).
///
/// Expects `skb` to start at the 14-byte Ethernet header. If `port_dev` is
/// enslaved to an active bridge, learns `(src_mac -> port_ifindex)` in the FDB
/// (300s aging), forwards unicast frames to the learned destination port (or
/// floods all other bridge ports + delivers to the bridge itself for local L3
/// termination), and returns `true`.
pub fn bridge_rx_hook(port_dev: &Arc<NetDevice>, skb: &SkBuff) -> bool {
    let in_ifindex = port_dev.ifindex();
    let Some(bridge_ifindex) = PORT_MASTER.lock().get(&in_ifindex).copied() else {
        return false;
    };
    let Some(core) = BRIDGES.lock().get(&bridge_ifindex).cloned() else {
        return false;
    };
    let Some(br_dev) = core.dev.lock().as_ref().and_then(Weak::upgrade) else {
        return false;
    };
    if !br_dev.is_up() {
        return false;
    }
    if skb.len() < ether::ETH_HLEN {
        port_dev.stats.rx_errors.fetch_add(1, Ordering::Relaxed);
        return true;
    }

    port_dev.stats.rx_packets.fetch_add(1, Ordering::Relaxed);
    port_dev
        .stats
        .rx_bytes
        .fetch_add(skb.len() as u64, Ordering::Relaxed);

    let data = skb.data();
    let mut dst_mac = [0u8; ether::ETH_ALEN];
    let mut src_mac = [0u8; ether::ETH_ALEN];
    dst_mac.copy_from_slice(&data[0..6]);
    src_mac.copy_from_slice(&data[6..12]);

    let now = time::uptime_micros();

    // Learn source MAC -> ingress port in FDB with 300s aging.
    if ether::is_valid(&src_mac) {
        let mut fdb = core.fdb.lock();
        if fdb.len() >= FDB_MAX_ENTRIES {
            fdb.retain(|_, entry| now.saturating_sub(entry.updated_us) <= FDB_AGE_US);
            if fdb.len() >= FDB_MAX_ENTRIES
                && let Some((&oldest_mac, _)) = fdb.iter().min_by_key(|(_, e)| e.updated_us)
            {
                fdb.remove(&oldest_mac);
            }
        }
        fdb.insert(
            src_mac,
            FdbEntry {
                port_ifindex: in_ifindex,
                updated_us: now,
            },
        );
    }

    let br_mac = br_dev.hw_addr();
    let to_bridge_self = dst_mac[..] == br_mac[..];

    let deliver_local = |skb_in: &SkBuff| {
        if let Some(mut local) = skb_in.duplicate()
            && ether::type_trans(&mut local, &br_mac, true)
        {
            dev::netif_rx(&br_dev, local);
        }
    };

    if to_bridge_self {
        deliver_local(skb);
        return true;
    }

    let is_group = ether::is_broadcast(&dst_mac) || ether::is_multicast(&dst_mac);
    if !is_group {
        let target_port = {
            let mut fdb = core.fdb.lock();
            match fdb.get(&dst_mac).copied() {
                Some(entry) if now.saturating_sub(entry.updated_us) <= FDB_AGE_US => {
                    Some(entry.port_ifindex)
                }
                Some(_) => {
                    fdb.remove(&dst_mac);
                    None
                }
                None => None,
            }
        };
        if let Some(target_idx) = target_port {
            if target_idx != in_ifindex
                && let Some(target_dev) = dev::by_index(target_idx)
                && target_dev.is_up()
                && let Some(copy) = skb.duplicate()
            {
                let _ = dev::queue_xmit(&target_dev, copy);
            }
            return true;
        }
    }

    // Flood to all other UP ports on this bridge AND deliver locally to the
    // bridge interface for host L3 termination.
    let ports = core.ports.lock().clone();
    for port_idx in ports {
        if port_idx == in_ifindex {
            continue;
        }
        if let Some(port_dev) = dev::by_index(port_idx)
            && port_dev.is_up()
            && let Some(copy) = skb.duplicate()
        {
            let _ = dev::queue_xmit(&port_dev, copy);
        }
    }
    deliver_local(skb);
    true
}

/// Self-test for `veth` pairs and L2 `bridge` FDB learning & forwarding.
pub fn self_test() {
    use core::sync::atomic::AtomicUsize;

    const TEST_PROTO: u16 = 0x88b6;
    static RX_ON_PEER: AtomicUsize = AtomicUsize::new(0);
    static RX_LAST_IFINDEX: AtomicU32 = AtomicU32::new(0);

    fn on_test_frame(dev: &Arc<NetDevice>, _skb: SkBuff) {
        RX_ON_PEER.fetch_add(1, Ordering::SeqCst);
        RX_LAST_IFINDEX.store(dev.ifindex(), Ordering::SeqCst);
    }

    dev::register_packet_type(TEST_PROTO, on_test_frame);

    // 1. veth pair L2 frame delivery & carrier state.
    let (va, vb) = create_veth_pair("vtesta%d", "vtestb%d").expect("create veth pair");
    assert!(!va.carrier_ok() && !vb.carrier_ok());
    dev::dev_open(&va).expect("open va");
    assert!(!va.carrier_ok(), "carrier stays off until peer is up");
    dev::dev_open(&vb).expect("open vb");
    assert!(
        va.carrier_ok() && vb.carrier_ok(),
        "carrier on when both up"
    );

    let mut frame = SkBuff::alloc(super::skb::DEFAULT_HEADROOM, 32).expect("skb");
    frame.put(16).expect("put").fill(0x42);
    let mac_a: [u8; 6] = va.hw_addr().try_into().unwrap();
    let mac_b: [u8; 6] = vb.hw_addr().try_into().unwrap();
    assert!(ether::push_header(&mut frame, &mac_b, &mac_a, TEST_PROTO));

    let before = RX_ON_PEER.load(Ordering::SeqCst);
    dev::queue_xmit(&va, frame).expect("veth xmit");
    dev::process_pending();
    assert_eq!(RX_ON_PEER.load(Ordering::SeqCst), before + 1);
    assert_eq!(RX_LAST_IFINDEX.load(Ordering::SeqCst), vb.ifindex());

    // 2. Bridge FDB learning, flooding, and selective unicast forwarding.
    let br = create_bridge("brtest%d").expect("create bridge");
    dev::dev_open(&br).expect("open bridge");

    let (p1_host, p1_br) = create_veth_pair("brh1_%d", "brp1_%d").expect("veth 1");
    let (p2_host, p2_br) = create_veth_pair("brh2_%d", "brp2_%d").expect("veth 2");
    let (p3_host, p3_br) = create_veth_pair("brh3_%d", "brp3_%d").expect("veth 3");
    for d in [&p1_host, &p1_br, &p2_host, &p2_br, &p3_host, &p3_br] {
        dev::dev_open(d).expect("open bridge veth");
    }
    bridge_add_port(br.ifindex(), p1_br.ifindex()).expect("add port 1");
    bridge_add_port(br.ifindex(), p2_br.ifindex()).expect("add port 2");
    bridge_add_port(br.ifindex(), p3_br.ifindex()).expect("add port 3");
    assert_eq!(master_of(p1_br.ifindex()), Some(br.ifindex()));

    let mac1: [u8; 6] = p1_host.hw_addr().try_into().unwrap();
    let mac2: [u8; 6] = p2_host.hw_addr().try_into().unwrap();

    // Frame from host 1 -> broadcast: bridge learns mac1 -> p1_br and floods to p2_br & p3_br.
    let mut bcast = SkBuff::alloc(super::skb::DEFAULT_HEADROOM, 32).expect("bcast");
    bcast.put(8).unwrap().fill(0xaa);
    assert!(ether::push_header(
        &mut bcast,
        &ether::BROADCAST,
        &mac1,
        TEST_PROTO
    ));
    dev::queue_xmit(&p1_host, bcast).expect("bcast xmit");
    dev::process_pending();
    assert_eq!(bridge_fdb_lookup(br.ifindex(), mac1), Some(p1_br.ifindex()));
    assert!(p2_host.stats_snapshot().rx_packets >= 1);
    assert!(p3_host.stats_snapshot().rx_packets >= 1);

    // Frame from host 2 -> mac1: bridge learns mac2 -> p2_br and unicast-forwards only to p1_br!
    let p3_rx_before = p3_host.stats_snapshot().rx_packets;
    let p1_rx_before = p1_host.stats_snapshot().rx_packets;
    let mut ucast = SkBuff::alloc(super::skb::DEFAULT_HEADROOM, 32).expect("ucast");
    ucast.put(8).unwrap().fill(0xbb);
    assert!(ether::push_header(&mut ucast, &mac1, &mac2, TEST_PROTO));
    dev::queue_xmit(&p2_host, ucast).expect("ucast xmit");
    dev::process_pending();
    assert_eq!(bridge_fdb_lookup(br.ifindex(), mac2), Some(p2_br.ifindex()));
    assert_eq!(p1_host.stats_snapshot().rx_packets, p1_rx_before + 1);
    assert_eq!(
        p3_host.stats_snapshot().rx_packets,
        p3_rx_before,
        "learned unicast must not flood to unrelated port"
    );

    // Tear down test devices cleanly.
    bridge_del_port(p1_br.ifindex()).expect("del port 1");
    assert_eq!(master_of(p1_br.ifindex()), None);
    delete_link(&br).expect("delete bridge");
    delete_link(&p1_host).expect("delete veth 1");
    delete_link(&p2_host).expect("delete veth 2");
    delete_link(&p3_host).expect("delete veth 3");
    delete_link(&va).expect("delete veth pair");
    assert!(!vb.is_registered(), "peer unregistered with veth delete");

    crate::verbose::log(format_args!(
        "veth & bridge self-test passed (pair delivery, FDB learning & unicast forwarding)"
    ));
}
