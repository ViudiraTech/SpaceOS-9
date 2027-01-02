/*
 *
 *       src/net/virtio_net.rs
 *       Modern VirtIO 1.0 PCI network device driver with NAPI and IRQ completion
 *
 *       2026/12/18 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Modern VirtIO 1.0 PCI network driver (`virtio-net`).
//!
//! Discovers modern (`0x1af4:0x1041`) and transitional (`0x1af4:0x1000`) VirtIO
//! PCI network devices via modern PCI capabilities, negotiates
//! `VIRTIO_F_VERSION_1`, `VIRTIO_NET_F_MAC`, `VIRTIO_NET_F_STATUS`, and
//! `VIRTIO_NET_F_MRG_RXBUF`, pre-fills a 64-buffer RX virtqueue and 64-buffer
//! TX virtqueue (2048 B per buffer: 12-byte `virtio_net_hdr_v1` + Ethernet
//! frame), and integrates with SpaceKernel's `NetDeviceOps` + `Napi` RX/TX path.

use super::{
    dev::{self, IFF_PROMISC, Napi, NetDevice, NetDeviceConfig, NetDeviceOps, TxResult},
    ether,
    skb::SkBuff,
};
use crate::{
    kinfo, kwarn,
    mm::{pmm, vmm},
    pci::{self, Bar, DeviceInfo},
    sync::SpinLock,
    vfs::VfsError,
};
use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering, fence};

const VIRTIO_VENDOR_ID: u16 = 0x1af4;
const VIRTIO_NET_DEV_TRANSITIONAL: u16 = 0x1000;
const VIRTIO_NET_DEV_MODERN: u16 = 0x1041;

// VirtIO PCI capability types (PCI cap ID 0x09)
const PCI_CAP_ID_VENDOR: u8 = 0x09;
#[cfg(target_arch = "x86_64")]
const PCI_CAP_ID_MSIX: u8 = 0x11;
const VIRTIO_PCI_CAP_COMMON_CFG: u8 = 1;
const VIRTIO_PCI_CAP_NOTIFY_CFG: u8 = 2;
const VIRTIO_PCI_CAP_ISR_CFG: u8 = 3;
const VIRTIO_PCI_CAP_DEVICE_CFG: u8 = 4;

// VirtIO status bits
const VIRTIO_STATUS_ACKNOWLEDGE: u8 = 1;
const VIRTIO_STATUS_DRIVER: u8 = 2;
const VIRTIO_STATUS_DRIVER_OK: u8 = 4;
const VIRTIO_STATUS_FEATURES_OK: u8 = 8;

// VirtIO net feature bits
const VIRTIO_NET_F_MAC: u64 = 1 << 5;
const VIRTIO_NET_F_MRG_RXBUF: u64 = 1 << 15;
const VIRTIO_NET_F_STATUS: u64 = 1 << 16;
const VIRTIO_F_VERSION_1: u64 = 1 << 32;

// VirtIO net status flags
const VIRTIO_NET_S_LINK_UP: u16 = 1 << 0;

// Split virtqueue constants
const VRING_DESC_F_WRITE: u16 = 2;
const VRING_AVAIL_F_NO_INTERRUPT: u16 = 1;

const RING_SLOTS: usize = 64;
const BUF_SIZE: usize = 2048;
const HDR_LEN: usize = core::mem::size_of::<VirtioNetHdrV1>();
const NAPI_WEIGHT: usize = 64;

/// Modern VirtIO 1.0 network header (`struct virtio_net_hdr_v1`, 12 bytes).
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct VirtioNetHdrV1 {
    flags: u8,
    gso_type: u8,
    hdr_len: u16,
    gso_size: u16,
    csum_start: u16,
    csum_offset: u16,
    num_buffers: u16,
}

const _: () = assert!(HDR_LEN == 12);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IrqKind {
    Msix,
    Intx,
    Poll,
}

impl IrqKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Msix => "msix",
            Self::Intx => "intx",
            Self::Poll => "poll",
        }
    }
}

#[inline]
fn rd8(addr: u64) -> u8 {
    // SAFETY: mapped MMIO or DMA ring memory.
    unsafe { (addr as *const u8).read_volatile() }
}

#[inline]
fn rd16(addr: u64) -> u16 {
    // SAFETY: mapped MMIO or DMA ring memory.
    u16::from_le(unsafe { (addr as *const u16).read_volatile() })
}

#[inline]
fn rd32(addr: u64) -> u32 {
    // SAFETY: mapped MMIO or DMA ring memory.
    u32::from_le(unsafe { (addr as *const u32).read_volatile() })
}

#[inline]
fn wr8(addr: u64, val: u8) {
    // SAFETY: mapped MMIO or DMA ring memory.
    unsafe { (addr as *mut u8).write_volatile(val) }
}

#[inline]
fn wr16(addr: u64, val: u16) {
    // SAFETY: mapped MMIO or DMA ring memory.
    unsafe { (addr as *mut u16).write_volatile(val.to_le()) }
}

#[inline]
fn wr32(addr: u64, val: u32) {
    // SAFETY: mapped MMIO or DMA ring memory.
    unsafe { (addr as *mut u32).write_volatile(val.to_le()) }
}

#[inline]
fn wr64(addr: u64, val: u64) {
    wr32(addr, val as u32);
    wr32(addr + 4, (val >> 32) as u32);
}

struct DmaBuf {
    phys: u64,
    virt: u64,
    pages: usize,
}

impl DmaBuf {
    fn alloc_zeroed(pages: usize) -> Option<Self> {
        let phys = pmm::alloc(pages)?;
        let virt = pmm::phys_to_virt(phys) as u64;
        // SAFETY: freshly allocated, exclusively owned contiguous DMA memory.
        unsafe {
            core::ptr::write_bytes(virt as *mut u8, 0, pages * 4096);
        }
        Some(Self { phys, virt, pages })
    }
}

impl Drop for DmaBuf {
    fn drop(&mut self) {
        let _ = pmm::free(self.phys, self.pages);
    }
}

struct RxQueue {
    ring: DmaBuf,
    pool: DmaBuf,
    size: usize,
    avail_idx: u16,
    last_used: u16,
    notify_addr: u64,
    posted: [bool; RING_SLOTS],
}

// SAFETY: `RxQueue` is accessed exclusively under `SpinLock<RxQueue>`.
unsafe impl Send for RxQueue {}

impl RxQueue {
    fn slot_phys(&self, slot: usize) -> u64 {
        self.pool.phys + (slot * BUF_SIZE) as u64
    }

    fn slot_virt(&self, slot: usize) -> *mut u8 {
        (self.pool.virt as usize + slot * BUF_SIZE) as *mut u8
    }

    fn set_irq_masked(&self, masked: bool) {
        let avail_base = self.ring.virt + 4096;
        wr16(
            avail_base,
            if masked {
                VRING_AVAIL_F_NO_INTERRUPT
            } else {
                0
            },
        );
    }

    fn has_used(&self) -> bool {
        rd16(self.ring.virt + 8192 + 2) != self.last_used
    }

    fn post_slot(&mut self, slot: usize) {
        if slot >= self.size || self.posted[slot] {
            return;
        }
        let desc = self.ring.virt + (slot as u64) * 16;
        wr64(desc, self.slot_phys(slot));
        wr32(desc + 8, BUF_SIZE as u32);
        wr16(desc + 12, VRING_DESC_F_WRITE);
        wr16(desc + 14, 0);

        let avail_base = self.ring.virt + 4096;
        let ring_pos = (self.avail_idx as usize) % self.size;
        wr16(avail_base + 4 + (ring_pos as u64) * 2, slot as u16);
        self.avail_idx = self.avail_idx.wrapping_add(1);
        self.posted[slot] = true;
    }

    fn commit_avail(&self) {
        let avail_base = self.ring.virt + 4096;
        fence(Ordering::Release);
        wr16(avail_base + 2, self.avail_idx);
        fence(Ordering::SeqCst);
        wr16(self.notify_addr, 0);
    }

    fn refill_all(&mut self) {
        let mut added = 0usize;
        for slot in 0..self.size {
            if !self.posted[slot] {
                self.post_slot(slot);
                added += 1;
            }
        }
        if added > 0 {
            self.commit_avail();
        }
    }

    fn discard_pending(&mut self) {
        let used_base = self.ring.virt + 8192;
        let used_idx = rd16(used_base + 2);
        fence(Ordering::Acquire);
        let mut reposted = false;
        while self.last_used != used_idx {
            let entry = used_base + 4 + ((self.last_used as usize % self.size) as u64) * 8;
            let id = rd32(entry) as usize;
            self.last_used = self.last_used.wrapping_add(1);
            if id < self.size {
                self.posted[id] = false;
                self.post_slot(id);
                reposted = true;
            }
        }
        if reposted {
            self.commit_avail();
        }
    }
}

struct TxQueue {
    ring: DmaBuf,
    pool: DmaBuf,
    size: usize,
    avail_idx: u16,
    last_used: u16,
    notify_addr: u64,
    free_slots: Vec<u16>,
    in_flight: [bool; RING_SLOTS],
}

// SAFETY: `TxQueue` is accessed exclusively under `SpinLock<TxQueue>`.
unsafe impl Send for TxQueue {}

impl TxQueue {
    fn slot_phys(&self, slot: usize) -> u64 {
        self.pool.phys + (slot * BUF_SIZE) as u64
    }

    fn slot_virt(&self, slot: usize) -> *mut u8 {
        (self.pool.virt as usize + slot * BUF_SIZE) as *mut u8
    }

    fn set_irq_masked(&self, masked: bool) {
        let avail_base = self.ring.virt + 4096;
        wr16(
            avail_base,
            if masked {
                VRING_AVAIL_F_NO_INTERRUPT
            } else {
                0
            },
        );
    }

    fn has_used(&self) -> bool {
        rd16(self.ring.virt + 8192 + 2) != self.last_used
    }

    fn reclaim(&mut self) -> usize {
        let used_base = self.ring.virt + 8192;
        let used_idx = rd16(used_base + 2);
        fence(Ordering::Acquire);
        let mut count = 0usize;
        while self.last_used != used_idx {
            let entry = used_base + 4 + ((self.last_used as usize % self.size) as u64) * 8;
            let id = rd32(entry) as usize;
            self.last_used = self.last_used.wrapping_add(1);
            if id < self.size && self.in_flight[id] {
                self.in_flight[id] = false;
                self.free_slots.push(id as u16);
                count += 1;
            }
        }
        count
    }
}

struct VirtioNetDevice {
    common: u64,
    isr: u64,
    config: u64,
    config_size: u64,
    features: u64,
    rx: SpinLock<RxQueue>,
    tx: SpinLock<TxQueue>,
    open: AtomicBool,
    irq_kind: IrqKind,
    irq_line: u32,
    irq_count: AtomicU32,
    netdev: SpinLock<Option<Weak<NetDevice>>>,
    napi: SpinLock<Option<Weak<Napi>>>,
}

// SAFETY: all mutable state inside `VirtioNetDevice` is protected by atomics or `SpinLock`.
unsafe impl Send for VirtioNetDevice {}
unsafe impl Sync for VirtioNetDevice {}

static NET_DEVICES: SpinLock<Vec<Arc<VirtioNetDevice>>> = SpinLock::new(Vec::new());
static DEVICE_COUNT: AtomicUsize = AtomicUsize::new(0);

impl VirtioNetDevice {
    fn read_link_up(&self) -> bool {
        if (self.features & VIRTIO_NET_F_STATUS) == 0 || self.config_size < 8 {
            return true;
        }
        loop {
            let gen0 = rd8(self.common + 21);
            let status = rd16(self.config + 6);
            fence(Ordering::Acquire);
            if gen0 == rd8(self.common + 21) {
                return (status & VIRTIO_NET_S_LINK_UP) != 0;
            }
        }
    }

    fn update_carrier(&self, dev: &NetDevice) {
        if self.read_link_up() {
            dev.carrier_on();
        } else {
            dev.carrier_off();
        }
    }

    fn schedule_napi(&self) {
        let napi = self.napi.lock().as_ref().and_then(Weak::upgrade);
        if let Some(napi) = napi
            && napi.schedule()
        {
            self.rx.lock().set_irq_masked(true);
            self.tx.lock().set_irq_masked(true);
        }
    }

    fn handle_irq(&self) {
        self.irq_count.fetch_add(1, Ordering::Relaxed);
        if let Some(dev) = self.netdev.lock().as_ref().and_then(Weak::upgrade) {
            self.update_carrier(&dev);
        }
        if self.open.load(Ordering::Acquire) {
            self.schedule_napi();
        }
    }

    fn poll_napi(&self, napi: &Napi, budget: usize) -> usize {
        let Some(netdev) = self.netdev.lock().as_ref().and_then(Weak::upgrade) else {
            napi.complete();
            return 0;
        };

        // 1. Reclaim completed TX descriptors and wake the TX queue if space freed up.
        let wake_tx = {
            let mut tx = self.tx.lock();
            let reclaimed = tx.reclaim();
            reclaimed > 0 && !tx.free_slots.is_empty()
        };
        if wake_tx && netdev.queue_stopped() {
            netdev.wake_queue();
        }

        // 2. Drain up to `budget` completed RX packets into `SkBuff`s.
        let hw_addr = netdev.hw_addr();
        let promiscuous = (netdev.flags() & IFF_PROMISC) != 0;
        let mrg_rxbuf = (self.features & VIRTIO_NET_F_MRG_RXBUF) != 0;
        let mut batch: Vec<SkBuff> = Vec::new();
        let mut work = 0usize;

        {
            let mut rx = self.rx.lock();
            let used_base = rx.ring.virt + 8192;
            let used_idx = rd16(used_base + 2);
            fence(Ordering::Acquire);
            let mut reposted = false;

            while work < budget && rx.last_used != used_idx {
                let entry = used_base + 4 + ((rx.last_used as usize % rx.size) as u64) * 8;
                let id = rd32(entry) as usize;
                let len = (rd32(entry + 4) as usize).min(BUF_SIZE);
                rx.last_used = rx.last_used.wrapping_add(1);

                if id >= rx.size {
                    netdev.stats.rx_errors.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                rx.posted[id] = false;

                if len <= HDR_LEN {
                    rx.post_slot(id);
                    reposted = true;
                    netdev.stats.rx_errors.fetch_add(1, Ordering::Relaxed);
                    work += 1;
                    continue;
                }

                // SAFETY: `id < rx.size` and `len <= BUF_SIZE`; device finished writing before advancing `used.idx`.
                let slot_slice =
                    unsafe { core::slice::from_raw_parts(rx.slot_virt(id) as *const u8, len) };
                let num_buffers = if mrg_rxbuf {
                    u16::from_le_bytes([slot_slice[10], slot_slice[11]]).max(1) as usize
                } else {
                    1
                };

                let frame_skb = if num_buffers == 1 {
                    SkBuff::from_slice(&slot_slice[HDR_LEN..len])
                } else {
                    let mut assembled = Vec::with_capacity(len - HDR_LEN);
                    assembled.extend_from_slice(&slot_slice[HDR_LEN..len]);
                    rx.post_slot(id);
                    reposted = true;

                    let mut ok = true;
                    for _ in 1..num_buffers {
                        if rx.last_used == used_idx {
                            ok = false;
                            break;
                        }
                        let cont_entry =
                            used_base + 4 + ((rx.last_used as usize % rx.size) as u64) * 8;
                        let cont_id = rd32(cont_entry) as usize;
                        let cont_len = (rd32(cont_entry + 4) as usize).min(BUF_SIZE);
                        rx.last_used = rx.last_used.wrapping_add(1);
                        if cont_id >= rx.size {
                            ok = false;
                            continue;
                        }
                        rx.posted[cont_id] = false;
                        // SAFETY: `cont_id < rx.size` and `cont_len <= BUF_SIZE`.
                        let cont_slice = unsafe {
                            core::slice::from_raw_parts(
                                rx.slot_virt(cont_id) as *const u8,
                                cont_len,
                            )
                        };
                        if assembled.len().saturating_add(cont_len) <= super::skb::MAX_SKB {
                            assembled.extend_from_slice(cont_slice);
                        } else {
                            ok = false;
                        }
                        rx.post_slot(cont_id);
                        reposted = true;
                    }
                    if ok {
                        SkBuff::from_slice(&assembled)
                    } else {
                        None
                    }
                };

                if num_buffers == 1 {
                    rx.post_slot(id);
                    reposted = true;
                }

                if self.open.load(Ordering::Acquire) {
                    match frame_skb {
                        Some(mut skb) => {
                            if ether::type_trans(&mut skb, &hw_addr, promiscuous) {
                                batch.push(skb);
                            } else {
                                netdev.stats.rx_errors.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        None => {
                            netdev.stats.rx_dropped.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                work += 1;
            }

            if reposted {
                rx.commit_avail();
            }
        }

        // 3. Deliver collected frames outside the RX spinlock.
        for skb in batch {
            dev::netif_rx(&netdev, skb);
        }

        // 4. Complete NAPI and re-arm interrupts if budget was not exhausted.
        if work < budget {
            napi.complete();
            if self.open.load(Ordering::Acquire) {
                self.rx.lock().set_irq_masked(false);
                self.tx.lock().set_irq_masked(false);
                fence(Ordering::SeqCst);
                let more = self.rx.lock().has_used() || self.tx.lock().has_used();
                if more {
                    self.schedule_napi();
                }
            }
        }

        work
    }
}

fn virtio_net_irq(irq: u32) {
    let devices = NET_DEVICES.lock();
    for dev in devices.iter() {
        if dev.irq_line != irq {
            continue;
        }
        let mine = match dev.irq_kind {
            IrqKind::Msix => true,
            IrqKind::Intx => rd8(dev.isr) != 0,
            IrqKind::Poll => false,
        };
        if mine {
            dev.handle_irq();
        }
    }
}

struct VirtioNetOps {
    device: Arc<VirtioNetDevice>,
}

impl NetDeviceOps for VirtioNetOps {
    fn driver_name(&self) -> Option<alloc::string::String> {
        Some("virtio_net".into())
    }

    fn open(&self, dev: &NetDevice) -> Result<(), VfsError> {
        self.device.update_carrier(dev);
        self.device.tx.lock().reclaim();
        self.device.rx.lock().refill_all();
        self.device.open.store(true, Ordering::Release);
        self.device.rx.lock().set_irq_masked(false);
        self.device.tx.lock().set_irq_masked(false);
        fence(Ordering::SeqCst);
        dev.start_queue();
        if self.device.rx.lock().has_used() || self.device.tx.lock().has_used() {
            self.device.schedule_napi();
        }
        Ok(())
    }

    fn stop(&self, dev: &NetDevice) -> Result<(), VfsError> {
        self.device.open.store(false, Ordering::Release);
        self.device.rx.lock().set_irq_masked(true);
        self.device.tx.lock().set_irq_masked(true);
        fence(Ordering::SeqCst);
        dev.stop_queue();
        // Safely reclaim completed TX descriptors and recycle any unread RX slots with zero leaks.
        self.device.tx.lock().reclaim();
        self.device.rx.lock().discard_pending();
        Ok(())
    }

    fn start_xmit(&self, dev: &NetDevice, skb: SkBuff) -> TxResult {
        if !self.device.open.load(Ordering::Acquire) {
            dev.stats.tx_dropped.fetch_add(1, Ordering::Relaxed);
            return TxResult::Ok;
        }

        let frame_len = skb.len();
        if frame_len == 0 || HDR_LEN + frame_len > BUF_SIZE {
            dev.stats.tx_dropped.fetch_add(1, Ordering::Relaxed);
            return TxResult::Ok;
        }

        let mut tx = self.device.tx.lock();
        tx.reclaim();

        let Some(slot_u16) = tx.free_slots.pop() else {
            tx.set_irq_masked(false);
            drop(tx);
            dev.stop_queue();
            return TxResult::Busy(skb);
        };
        let slot = usize::from(slot_u16);
        let buf_ptr = tx.slot_virt(slot);

        // Write 12-byte zeroed `virtio_net_hdr_v1` followed by Ethernet frame bytes.
        // SAFETY: `slot < tx.size` and `HDR_LEN + frame_len <= BUF_SIZE`.
        unsafe {
            core::ptr::write_bytes(buf_ptr, 0, HDR_LEN);
            core::ptr::copy_nonoverlapping(skb.data().as_ptr(), buf_ptr.add(HDR_LEN), frame_len);
        }

        let desc = tx.ring.virt + (slot as u64) * 16;
        wr64(desc, tx.slot_phys(slot));
        wr32(desc + 8, (HDR_LEN + frame_len) as u32);
        wr16(desc + 12, 0); // device-readable single descriptor
        wr16(desc + 14, 0);

        tx.in_flight[slot] = true;
        let avail_base = tx.ring.virt + 4096;
        let ring_pos = (tx.avail_idx as usize) % tx.size;
        wr16(avail_base + 4 + (ring_pos as u64) * 2, slot_u16);
        fence(Ordering::Release);
        tx.avail_idx = tx.avail_idx.wrapping_add(1);
        wr16(avail_base + 2, tx.avail_idx);
        fence(Ordering::SeqCst);
        wr16(tx.notify_addr, 1);

        let exhausted = tx.free_slots.is_empty();
        if exhausted {
            tx.set_irq_masked(false);
        }
        drop(tx);

        if exhausted {
            dev.stop_queue();
        }

        dev.stats.tx_packets.fetch_add(1, Ordering::Relaxed);
        dev.stats
            .tx_bytes
            .fetch_add(frame_len as u64, Ordering::Relaxed);
        TxResult::Ok
    }

    fn set_mac_address(&self, dev: &NetDevice, address: &[u8]) -> Result<(), VfsError> {
        if !ether::is_valid(address) {
            return Err(VfsError::AddressNotAvailable);
        }
        dev.set_hw_addr(address);
        Ok(())
    }
}

fn bar_span(
    cfg: &mut pci::ConfigSpace<'_>,
    device: &DeviceInfo,
    index: usize,
) -> Option<(u64, u64)> {
    let (base, is_64) = match device.bars.get(index).copied().flatten() {
        Some(Bar::Memory32 { base, .. }) if base != 0 => (u64::from(base), false),
        Some(Bar::Memory64 { base, .. }) if base != 0 => (base, true),
        _ => return None,
    };
    let offset = 0x10 + (index as u16) * 4;
    let orig_low = cfg.read_u32(offset).ok()?;
    let cmd = cfg.read_u16(0x04).ok()?;
    cfg.write_u16(0x04, cmd & !0x2).ok()?;
    cfg.write_u32(offset, 0xFFFF_FFFF).ok()?;
    let mask_low = cfg.read_u32(offset).ok()?;
    cfg.write_u32(offset, orig_low).ok()?;
    let size = if is_64 {
        let orig_high = cfg.read_u32(offset + 4).ok()?;
        cfg.write_u32(offset + 4, 0xFFFF_FFFF).ok()?;
        let mask_high = cfg.read_u32(offset + 4).ok()?;
        cfg.write_u32(offset + 4, orig_high).ok()?;
        let full_mask = (u64::from(mask_high) << 32) | (u64::from(mask_low) & !0xFu64);
        (!full_mask).wrapping_add(1)
    } else {
        let full_mask = u64::from(mask_low) & !0xFu64;
        (!full_mask & 0xFFFF_FFFF).wrapping_add(1)
    };
    cfg.write_u16(0x04, cmd).ok()?;
    if size == 0 {
        return None;
    }
    Some((base, size))
}

struct VirtioWindows {
    common: u64,
    notify: u64,
    notify_mult: u32,
    isr: u64,
    config: u64,
    config_size: u64,
}

fn map_windows(device: &DeviceInfo, caps: &[pci::Capability]) -> Option<VirtioWindows> {
    let mut common = 0u64;
    let mut notify = 0u64;
    let mut notify_mult = 0u32;
    let mut isr = 0u64;
    let mut config = 0u64;
    let mut config_size = 0u64;

    for cap in caps {
        if cap.id != PCI_CAP_ID_VENDOR {
            continue;
        }
        let mut cfg = pci::config_for(device.address).ok()?;
        let o = u16::from(cap.offset);
        let length = cfg.read_u8(o + 2).ok()?;
        if length < 16 || usize::from(o) + usize::from(length) > 256 {
            continue;
        }
        let kind = cfg.read_u8(o + 3).ok()?;
        if !matches!(
            kind,
            VIRTIO_PCI_CAP_COMMON_CFG
                | VIRTIO_PCI_CAP_NOTIFY_CFG
                | VIRTIO_PCI_CAP_ISR_CFG
                | VIRTIO_PCI_CAP_DEVICE_CFG
        ) {
            continue;
        }
        let bar_idx = cfg.read_u8(o + 4).ok()? as usize;
        let (bar_base, bar_size) = bar_span(&mut cfg, device, bar_idx)?;
        let offset = u64::from(cfg.read_u32(o + 8).ok()?);
        let size = u64::from(cfg.read_u32(o + 12).ok()?);
        if size == 0
            || size > 1024 * 1024
            || offset.checked_add(size).is_none_or(|end| end > bar_size)
        {
            continue;
        }
        let phys = bar_base.checked_add(offset)?;
        let mapped = vmm::map_device_range(phys, size as usize).ok()?;
        match kind {
            VIRTIO_PCI_CAP_COMMON_CFG if size >= 56 => common = mapped,
            VIRTIO_PCI_CAP_NOTIFY_CFG if length >= 20 => {
                notify = mapped;
                notify_mult = cfg.read_u32(o + 16).ok()?;
            }
            VIRTIO_PCI_CAP_ISR_CFG => isr = mapped,
            VIRTIO_PCI_CAP_DEVICE_CFG if size >= 6 => {
                config = mapped;
                config_size = size;
            }
            _ => {}
        }
    }

    if common == 0 || notify == 0 || isr == 0 || config == 0 {
        return None;
    }
    Some(VirtioWindows {
        common,
        notify,
        notify_mult,
        isr,
        config,
        config_size,
    })
}

fn read_mac(windows: &VirtioWindows, features: u64) -> [u8; ether::ETH_ALEN] {
    if (features & VIRTIO_NET_F_MAC) != 0 && windows.config_size >= 6 {
        loop {
            let gen0 = rd8(windows.common + 21);
            let mut mac = [0u8; ether::ETH_ALEN];
            for (i, byte) in mac.iter_mut().enumerate() {
                *byte = rd8(windows.config + i as u64);
            }
            fence(Ordering::Acquire);
            if gen0 == rd8(windows.common + 21) {
                if ether::is_valid(&mac) {
                    return mac;
                }
                break;
            }
        }
    }
    let mut mac = [0u8; ether::ETH_ALEN];
    crate::random::get_random_bytes(&mut mac);
    // Locally administered unicast Ethernet MAC (U/L bit set, I/G bit clear).
    mac[0] = (mac[0] & !0x01) | 0x02;
    if ether::is_zero(&mac) {
        mac = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
    }
    mac
}

fn setup_irq(device: &DeviceInfo, caps: &[pci::Capability]) -> (IrqKind, u32) {
    #[cfg(target_arch = "x86_64")]
    {
        if let Some(cap) = caps.iter().find(|c| c.id == PCI_CAP_ID_MSIX) {
            let cap_off = u16::from(cap.offset);
            let setup = (|| -> Option<u32> {
                let mut cfg = pci::config_for(device.address).ok()?;
                let control = cfg.read_u16(cap_off + 2).ok()?;
                let table_reg = cfg.read_u32(cap_off + 4).ok()?;
                let (bar_base, bar_size) = bar_span(&mut cfg, device, (table_reg & 7) as usize)?;
                let table_offset = u64::from(table_reg & !7);
                if table_offset
                    .checked_add(16)
                    .is_none_or(|end| end > bar_size)
                {
                    return None;
                }
                let table_phys = bar_base.checked_add(table_offset)?;
                let table = vmm::map_device_range(table_phys, 16).ok()?;
                let msg = crate::arch::apic::request_msi(virtio_net_irq).ok()?;
                if let Ok(cmd) = cfg.read_u16(0x04) {
                    let _ = cfg.write_u16(0x04, cmd | 0x0406);
                }
                cfg.write_u16(cap_off + 2, control | 0xC000).ok()?;
                wr32(table + 12, 1);
                wr64(table, msg.address);
                wr32(table + 8, msg.data);
                fence(Ordering::SeqCst);
                wr32(table + 12, 0);
                cfg.write_u16(cap_off + 2, (control | 0x8000) & !0x4000)
                    .ok()?;
                crate::device::pci_irq(device.address, Some(u32::from(msg.vector)));
                Some(u32::from(msg.vector))
            })();
            if let Some(vector) = setup {
                return (IrqKind::Msix, vector);
            }
        }
    }

    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = caps;
        if let Ok(resolved) = pci::resolve_irq(device) {
            let token = 0x766E_6574_0000_0000usize
                | (usize::from(device.address.bus()) << 16)
                | (usize::from(device.address.device()) << 8)
                | usize::from(device.address.function());

            #[cfg(target_arch = "aarch64")]
            let ok = crate::arch::gic::request_shared(
                resolved.irq,
                virtio_net_irq,
                token,
                resolved.edge,
            )
            .and_then(|()| crate::arch::gic::set_mask(resolved.irq, false))
            .is_ok();

            #[cfg(target_arch = "riscv64")]
            let ok = crate::arch::plic::request_shared(resolved.irq, virtio_net_irq, token)
                .and_then(|()| crate::arch::plic::set_mask(resolved.irq, false))
                .is_ok();

            if ok {
                return (IrqKind::Intx, resolved.irq);
            }
        }
    }

    (IrqKind::Poll, 0)
}

fn configure_queue(
    windows: &VirtioWindows,
    queue_index: u16,
    msix: bool,
) -> Option<(DmaBuf, DmaBuf, usize, u64)> {
    let common = windows.common;
    wr16(common + 22, queue_index);
    let max = rd16(common + 24) as usize;
    if max < 2 {
        return None;
    }
    let size = if max >= RING_SLOTS {
        RING_SLOTS
    } else {
        1usize << max.ilog2()
    };

    let ring = DmaBuf::alloc_zeroed(3)?;
    let pool_pages = (size * BUF_SIZE).div_ceil(4096);
    let pool = DmaBuf::alloc_zeroed(pool_pages)?;

    wr16(common + 24, size as u16);
    wr16(common + 26, if msix { 0 } else { 0xFFFF });
    if msix && rd16(common + 26) == 0xFFFF {
        return None;
    }
    wr64(common + 32, ring.phys);
    wr64(common + 40, ring.phys + 4096);
    wr64(common + 48, ring.phys + 8192);

    let notify_off = u64::from(rd16(common + 30)).checked_mul(u64::from(windows.notify_mult))?;
    let notify_addr = windows.notify.checked_add(notify_off)?;
    wr16(common + 28, 1); // queue_enable
    Some((ring, pool, size, notify_addr))
}

fn probe_device(device: &DeviceInfo) -> Option<Arc<NetDevice>> {
    let caps = pci::standard_capabilities(device.address).ok()?;
    let windows = map_windows(device, &caps)?;

    // Enable PCI Memory Space (bit 1), Bus Master (bit 2), clear INTx disable (bit 10).
    {
        let mut cfg = pci::config_for(device.address).ok()?;
        let cmd = cfg.read_u16(0x04).ok()?;
        cfg.write_u16(0x04, (cmd | 0x0006) & !0x0400).ok()?;
    }

    let common = windows.common;
    wr8(common + 20, 0);
    let reset_deadline = crate::time::uptime_micros().saturating_add(1_000_000);
    while rd8(common + 20) != 0 {
        if crate::time::uptime_micros() > reset_deadline {
            kwarn!("virtio-net: reset timeout on {}", device.address);
            return None;
        }
        core::hint::spin_loop();
    }

    wr8(
        common + 20,
        VIRTIO_STATUS_ACKNOWLEDGE | VIRTIO_STATUS_DRIVER,
    );

    wr32(common, 0);
    let feat_lo = rd32(common + 4);
    wr32(common, 1);
    let feat_hi = rd32(common + 4);
    let device_features = u64::from(feat_lo) | (u64::from(feat_hi) << 32);
    if (device_features & VIRTIO_F_VERSION_1) == 0 {
        kwarn!("virtio-net: {} lacks VIRTIO_F_VERSION_1", device.address);
        return None;
    }

    let wanted =
        VIRTIO_F_VERSION_1 | VIRTIO_NET_F_MAC | VIRTIO_NET_F_STATUS | VIRTIO_NET_F_MRG_RXBUF;
    let features = device_features & wanted;

    wr32(common + 8, 0);
    wr32(common + 12, features as u32);
    wr32(common + 8, 1);
    wr32(common + 12, (features >> 32) as u32);

    wr8(
        common + 20,
        VIRTIO_STATUS_ACKNOWLEDGE | VIRTIO_STATUS_DRIVER | VIRTIO_STATUS_FEATURES_OK,
    );
    if (rd8(common + 20) & VIRTIO_STATUS_FEATURES_OK) == 0 {
        kwarn!("virtio-net: {} rejected features", device.address);
        return None;
    }

    let mac = read_mac(&windows, features);
    let (irq_kind, irq_line) = setup_irq(device, &caps);
    let msix = irq_kind == IrqKind::Msix;
    wr16(common + 16, if msix { 0 } else { 0xFFFF });

    // Queue 0 = RX, Queue 1 = TX
    let (rx_ring, rx_pool, rx_size, rx_notify) = configure_queue(&windows, 0, msix)?;
    let (tx_ring, tx_pool, tx_size, tx_notify) = configure_queue(&windows, 1, msix)?;

    let mut rx_queue = RxQueue {
        ring: rx_ring,
        pool: rx_pool,
        size: rx_size,
        avail_idx: 0,
        last_used: 0,
        notify_addr: rx_notify,
        posted: [false; RING_SLOTS],
    };
    // Suppress interrupts until `open()`, while pre-filling all RX buffers.
    rx_queue.set_irq_masked(true);
    for slot in 0..rx_size {
        rx_queue.post_slot(slot);
    }

    let tx_queue = TxQueue {
        ring: tx_ring,
        pool: tx_pool,
        size: tx_size,
        avail_idx: 0,
        last_used: 0,
        notify_addr: tx_notify,
        free_slots: (0..tx_size as u16).collect(),
        in_flight: [false; RING_SLOTS],
    };
    tx_queue.set_irq_masked(true);

    let vnet = Arc::new(VirtioNetDevice {
        common: windows.common,
        isr: windows.isr,
        config: windows.config,
        config_size: windows.config_size,
        features,
        rx: SpinLock::new(rx_queue),
        tx: SpinLock::new(tx_queue),
        open: AtomicBool::new(false),
        irq_kind,
        irq_line,
        irq_count: AtomicU32::new(0),
        netdev: SpinLock::new(None),
        napi: SpinLock::new(None),
    });

    let ops: Arc<dyn NetDeviceOps> = Arc::new(VirtioNetOps {
        device: vnet.clone(),
    });
    let config = NetDeviceConfig::ethernet("eth%d", mac);
    let netdev = NetDevice::new(config, ops).ok()?;

    let poll_dev = Arc::downgrade(&vnet);
    let napi = netdev.napi_add(NAPI_WEIGHT, move |napi, budget| {
        poll_dev
            .upgrade()
            .map_or(0, |device| device.poll_napi(napi, budget))
    });

    *vnet.netdev.lock() = Some(Arc::downgrade(&netdev));
    *vnet.napi.lock() = Some(Arc::downgrade(&napi));

    if let Err(err) = dev::register_netdev(&netdev) {
        kwarn!(
            "virtio-net: register_netdev failed on {}: {err:?}",
            device.address
        );
        return None;
    }

    NET_DEVICES.lock().push(vnet.clone());

    // Bring device live (DRIVER_OK) and publish pre-filled RX buffers.
    wr8(
        common + 20,
        VIRTIO_STATUS_ACKNOWLEDGE
            | VIRTIO_STATUS_DRIVER
            | VIRTIO_STATUS_FEATURES_OK
            | VIRTIO_STATUS_DRIVER_OK,
    );
    vnet.rx.lock().commit_avail();
    vnet.update_carrier(&netdev);

    kinfo!(
        "virtio-net: {} {} {:04x}:{:04x} mac={} rx={} tx={} mrg_rxbuf={} link={} irq={}",
        netdev.name(),
        device.address,
        device.vendor_id,
        device.device_id,
        dev::format_mac(&mac),
        rx_size,
        tx_size,
        (features & VIRTIO_NET_F_MRG_RXBUF) != 0,
        if netdev.carrier_ok() { "up" } else { "down" },
        irq_kind.as_str()
    );

    Some(netdev)
}

/// Discover, initialize, and register all VirtIO PCI network devices.
pub fn init() {
    for dev in pci::devices() {
        if dev.vendor_id != VIRTIO_VENDOR_ID {
            continue;
        }
        if dev.device_id != VIRTIO_NET_DEV_MODERN && dev.device_id != VIRTIO_NET_DEV_TRANSITIONAL {
            continue;
        }
        if probe_device(dev).is_some() {
            crate::device::pci_bind(dev.address, "virtio-pci");
            DEVICE_COUNT.fetch_add(1, Ordering::Release);
        }
    }
}

/// Number of VirtIO PCI network devices registered by this driver.
pub fn device_count() -> usize {
    DEVICE_COUNT.load(Ordering::Acquire)
}
