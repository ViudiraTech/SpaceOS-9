/*
 *
 *       src/net/wireless.rs
 *       cfg80211 / nl80211 IEEE 802.11 wireless subsystem over NETLINK_GENERIC
 *
 *       2026/12/18 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Mirrors Linux `net/wireless/` (`cfg80211`) and `include/uapi/linux/nl80211.h`.
//!
//! Provides:
//! - Standard Linux `nl80211` Generic Netlink family (`"nl80211"`) with commands,
//!   nested attributes, and multicast event groups (`config`, `scan`, `mlme`, `regulatory`)
//! - `Wiphy` / `WirelessDev` registry linked to `NetDevice` instances
//! - `WirelessOps` driver trait for real hardware or virtual 802.11 radios
//! - Built-in virtual 802.11 radio (`hwsim`: `phy0` + `wlan0`) with simulated APs
//!   for end-to-end `TRIGGER_SCAN` -> `GET_SCAN` -> `CONNECT` -> `GET_STATION` -> `DISCONNECT`.

use alloc::{
    boxed::Box,
    collections::BTreeMap,
    format,
    string::{String, ToString},
    sync::Arc,
    vec,
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, AtomicU16, Ordering};

use super::{
    dev::{
        self, NetDevice, NetDeviceConfig, NetDeviceOps, StatsSnapshot, TxResult, register_netdev,
        unregister_netdev,
    },
    netlink::{
        self, NETLINK_GENERIC, Request, SKIP_ACK,
        genl::{
            self, GENL_ADMIN_PERM, GENL_CMD_CAP_DO, GENL_CMD_CAP_DUMP, GenlFamily,
            GenlMulticastGroup, GenlOp,
        },
        msg::{Attrs, ExtAck, MsgBuilder, NLM_F_DUMP, NLM_F_MULTI},
    },
    skb::SkBuff,
};
use crate::{
    sync::SpinLock,
    vfs::{VfsError, abi},
};

// ---- Linux UAPI nl80211 constants (include/uapi/linux/nl80211.h) -----------

pub const NL80211_GENL_NAME: &str = "nl80211";
pub const NL80211_GENL_VERSION: u32 = 1;

// Commands (enum nl80211_commands)
pub const NL80211_CMD_UNSPEC: u8 = 0;
pub const NL80211_CMD_GET_WIPHY: u8 = 1;
pub const NL80211_CMD_SET_WIPHY: u8 = 2;
pub const NL80211_CMD_NEW_WIPHY: u8 = 3;
pub const NL80211_CMD_DEL_WIPHY: u8 = 4;
pub const NL80211_CMD_GET_INTERFACE: u8 = 5;
pub const NL80211_CMD_SET_INTERFACE: u8 = 6;
pub const NL80211_CMD_NEW_INTERFACE: u8 = 7;
pub const NL80211_CMD_DEL_INTERFACE: u8 = 8;
pub const NL80211_CMD_GET_STATION: u8 = 17;
pub const NL80211_CMD_NEW_STATION: u8 = 19;
pub const NL80211_CMD_GET_REG: u8 = 31;
pub const NL80211_CMD_GET_SCAN: u8 = 32;
pub const NL80211_CMD_TRIGGER_SCAN: u8 = 33;
pub const NL80211_CMD_NEW_SCAN_RESULTS: u8 = 34;
pub const NL80211_CMD_SCAN_ABORTED: u8 = 35;
pub const NL80211_CMD_CONNECT: u8 = 46;
pub const NL80211_CMD_ROAM: u8 = 47;
pub const NL80211_CMD_DISCONNECT: u8 = 48;

// Attributes (enum nl80211_attrs)
pub const NL80211_ATTR_UNSPEC: u16 = 0;
pub const NL80211_ATTR_WIPHY: u16 = 1;
pub const NL80211_ATTR_WIPHY_NAME: u16 = 2;
pub const NL80211_ATTR_IFINDEX: u16 = 3;
pub const NL80211_ATTR_IFNAME: u16 = 4;
pub const NL80211_ATTR_IFTYPE: u16 = 5;
pub const NL80211_ATTR_MAC: u16 = 6;
pub const NL80211_ATTR_STA_INFO: u16 = 21;
pub const NL80211_ATTR_WIPHY_BANDS: u16 = 22;
pub const NL80211_ATTR_SUPPORTED_IFTYPES: u16 = 32;
pub const NL80211_ATTR_REG_ALPHA2: u16 = 33;
pub const NL80211_ATTR_REG_RULES: u16 = 34;
pub const NL80211_ATTR_WIPHY_FREQ: u16 = 38;
pub const NL80211_ATTR_SCAN_SSIDS: u16 = 45;
pub const NL80211_ATTR_GENERATION: u16 = 46;
pub const NL80211_ATTR_BSS: u16 = 47;
pub const NL80211_ATTR_MAX_SCAN_SSIDS: u16 = 50;
pub const NL80211_ATTR_SSID: u16 = 52;
pub const NL80211_ATTR_AUTH_TYPE: u16 = 53;
pub const NL80211_ATTR_REASON_CODE: u16 = 54;
pub const NL80211_ATTR_MAX_SCAN_IE_LEN: u16 = 56;
pub const NL80211_ATTR_STATUS_CODE: u16 = 72;
pub const NL80211_ATTR_WIPHY_TX_POWER_SETTING: u16 = 96;
pub const NL80211_ATTR_WIPHY_TX_POWER_LEVEL: u16 = 97;
pub const NL80211_ATTR_WDEV: u16 = 153;
pub const NL80211_ATTR_MAX: u32 = 340;

// Interface types (enum nl80211_iftype)
pub const NL80211_IFTYPE_UNSPECIFIED: u32 = 0;
pub const NL80211_IFTYPE_ADHOC: u32 = 1;
pub const NL80211_IFTYPE_STATION: u32 = 2;
pub const NL80211_IFTYPE_AP: u32 = 3;
pub const NL80211_IFTYPE_MONITOR: u32 = 6;

// Bands (enum nl80211_band)
pub const NL80211_BAND_2GHZ: u16 = 0;
pub const NL80211_BAND_5GHZ: u16 = 1;

// Band / Frequency / Bitrate attributes
pub const NL80211_BAND_ATTR_FREQS: u16 = 1;
pub const NL80211_BAND_ATTR_RATES: u16 = 2;
pub const NL80211_FREQUENCY_ATTR_FREQ: u16 = 1;
pub const NL80211_FREQUENCY_ATTR_DISABLED: u16 = 2;
pub const NL80211_FREQUENCY_ATTR_MAX_TX_POWER: u16 = 6;
pub const NL80211_BITRATE_ATTR_RATE: u16 = 1;

// BSS attributes (enum nl80211_bss)
pub const NL80211_BSS_BSSID: u16 = 1;
pub const NL80211_BSS_FREQUENCY: u16 = 2;
pub const NL80211_BSS_TSF: u16 = 3;
pub const NL80211_BSS_BEACON_INTERVAL: u16 = 4;
pub const NL80211_BSS_CAPABILITY: u16 = 5;
pub const NL80211_BSS_INFORMATION_ELEMENTS: u16 = 6;
pub const NL80211_BSS_SIGNAL_MBM: u16 = 7;
pub const NL80211_BSS_STATUS: u16 = 9;
pub const NL80211_BSS_SEEN_MS_AGO: u16 = 10;

pub const NL80211_BSS_STATUS_ASSOCIATED: u32 = 1;

// Station info attributes (enum nl80211_sta_info)
pub const NL80211_STA_INFO_INACTIVE_TIME: u16 = 1;
pub const NL80211_STA_INFO_RX_BYTES: u16 = 2;
pub const NL80211_STA_INFO_TX_BYTES: u16 = 3;
pub const NL80211_STA_INFO_SIGNAL: u16 = 7;
pub const NL80211_STA_INFO_TX_BITRATE: u16 = 8;
pub const NL80211_STA_INFO_RX_PACKETS: u16 = 9;
pub const NL80211_STA_INFO_TX_PACKETS: u16 = 10;
pub const NL80211_STA_INFO_CONNECTED_TIME: u16 = 16;

// Rate info attributes (enum nl80211_rate_info)
pub const NL80211_RATE_INFO_BITRATE: u16 = 1;
pub const NL80211_RATE_INFO_BITRATE32: u16 = 5;

// Regulatory rule attributes (enum nl80211_reg_rule_attr)
pub const NL80211_ATTR_REG_RULE_FLAGS: u16 = 1;
pub const NL80211_ATTR_FREQ_RANGE_START: u16 = 2;
pub const NL80211_ATTR_FREQ_RANGE_END: u16 = 3;
pub const NL80211_ATTR_FREQ_RANGE_MAX_BW: u16 = 4;
pub const NL80211_ATTR_POWER_RULE_MAX_ANT_GAIN: u16 = 5;
pub const NL80211_ATTR_POWER_RULE_MAX_EIRP: u16 = 6;

// Fixed nl80211 multicast group IDs (within NETLINK_GENERIC's 64 groups)
pub const NL80211_MCGRP_CONFIG: u32 = 24;
pub const NL80211_MCGRP_SCAN: u32 = 25;
pub const NL80211_MCGRP_MLME: u32 = 26;
pub const NL80211_MCGRP_REGULATORY: u32 = 27;

// ---- Core cfg80211 Data Model ----------------------------------------------

/// Single 802.11 channel descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Channel {
    pub freq_mhz: u32,
    pub max_power_mbm: u32,
    pub disabled: bool,
}

/// Supported frequency band and bitrates (in 100 kbps units).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Band {
    pub band_id: u16,
    pub channels: Vec<Channel>,
    pub bitrates_100kbps: Vec<u32>,
}

/// Cached 802.11 BSS entry from a scan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BssEntry {
    pub bssid: [u8; 6],
    pub ssid: Vec<u8>,
    pub freq_mhz: u32,
    pub signal_mbm: i32,
    pub capability: u16,
    pub beacon_interval: u16,
    pub seen_ms: u64,
}

/// Parameters for an `NL80211_CMD_CONNECT` request.
#[derive(Clone, Debug)]
pub struct ConnectRequest {
    pub ssid: Vec<u8>,
    pub bssid: Option<[u8; 6]>,
    pub freq_mhz: Option<u32>,
    pub auth_type: u32,
}

/// Active STA association state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectedInfo {
    pub bssid: [u8; 6],
    pub ssid: Vec<u8>,
    pub freq_mhz: u32,
    pub signal_mbm: i32,
    pub tx_bitrate_100kbps: u32,
    pub connected_at_us: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectionState {
    Disconnected,
    Connected(ConnectedInfo),
}

/// Station statistics returned by `NL80211_CMD_GET_STATION`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StationInfo {
    pub bssid: [u8; 6],
    pub inactive_ms: u32,
    pub rx_bytes: u32,
    pub tx_bytes: u32,
    pub rx_packets: u32,
    pub tx_packets: u32,
    pub signal_dbm: i8,
    pub tx_bitrate_100kbps: u32,
    pub connected_secs: u32,
}

/// Driver operations implemented by hardware or virtual 802.11 radios.
pub trait WirelessOps: Send + Sync {
    fn scan(
        &self,
        wiphy_idx: u32,
        ifindex: u32,
        filter_ssids: &[Vec<u8>],
    ) -> Result<Vec<BssEntry>, i32>;

    fn connect(
        &self,
        wiphy_idx: u32,
        ifindex: u32,
        req: &ConnectRequest,
        cached_bss: &[BssEntry],
    ) -> Result<ConnectedInfo, i32>;

    fn disconnect(&self, wiphy_idx: u32, ifindex: u32, reason_code: u16) -> Result<(), i32>;

    fn set_iftype(&self, _wiphy_idx: u32, _ifindex: u32, _iftype: u32) -> Result<(), i32> {
        Ok(())
    }

    fn get_station(
        &self,
        _wiphy_idx: u32,
        _ifindex: u32,
        conn: &ConnectedInfo,
        stats: StatsSnapshot,
    ) -> StationInfo {
        let now_us = crate::time::uptime_micros();
        let connected_secs = (now_us.saturating_sub(conn.connected_at_us) / 1_000_000) as u32;
        StationInfo {
            bssid: conn.bssid,
            inactive_ms: 0,
            rx_bytes: stats.rx_bytes as u32,
            tx_bytes: stats.tx_bytes as u32,
            rx_packets: stats.rx_packets as u32,
            tx_packets: stats.tx_packets as u32,
            signal_dbm: (conn.signal_mbm / 100).clamp(-127, 0) as i8,
            tx_bitrate_100kbps: conn.tx_bitrate_100kbps,
            connected_secs,
        }
    }
}

/// Physical 802.11 radio (`struct wiphy`).
#[derive(Clone)]
pub struct Wiphy {
    pub index: u32,
    pub name: String,
    pub bands: Vec<Band>,
    pub supported_iftypes: Vec<u32>,
    pub tx_power_mbm: u32,
    pub ops: Arc<dyn WirelessOps>,
}

/// Virtual or physical wireless interface linked to a `NetDevice` (`struct wireless_dev`).
#[derive(Clone)]
pub struct WirelessDev {
    pub wdev_id: u64,
    pub wiphy_idx: u32,
    pub ifindex: u32,
    pub iftype: u32,
    pub freq_mhz: u32,
    pub netdev: Arc<NetDevice>,
    pub conn: ConnectionState,
    pub scan_cache: Vec<BssEntry>,
    pub virtual_iface: bool,
}

struct Cfg80211Registry {
    next_wiphy: u32,
    next_wdev: u64,
    generation: u32,
    reg_alpha2: [u8; 2],
    wiphys: BTreeMap<u32, Wiphy>,
    wdevs: BTreeMap<u32, WirelessDev>, // keyed by NetDevice ifindex
    hwsim_registered: Option<(u32, u32)>,
}

impl Cfg80211Registry {
    const fn new() -> Self {
        Self {
            next_wiphy: 0,
            next_wdev: 1,
            generation: 1,
            reg_alpha2: *b"00",
            wiphys: BTreeMap::new(),
            wdevs: BTreeMap::new(),
            hwsim_registered: None,
        }
    }
}

static CFG80211: SpinLock<Cfg80211Registry> = SpinLock::new(Cfg80211Registry::new());
static NL80211_FAMILY_ID: AtomicU16 = AtomicU16::new(0);
static INITIALIZED: AtomicBool = AtomicBool::new(false);

// ---- Public cfg80211 Registration API --------------------------------------

/// Register a physical wireless radio (`wiphy`) and return its assigned index.
pub fn register_wiphy(
    name: Option<&str>,
    bands: Vec<Band>,
    supported_iftypes: Vec<u32>,
    ops: Arc<dyn WirelessOps>,
) -> Result<u32, VfsError> {
    let mut reg = CFG80211.lock();
    let index = reg.next_wiphy;
    reg.next_wiphy = reg.next_wiphy.saturating_add(1);
    let phy_name = name
        .map(String::from)
        .unwrap_or_else(|| format!("phy{index}"));
    if reg.wiphys.values().any(|w| w.name == phy_name) {
        return Err(VfsError::AlreadyExists);
    }
    reg.wiphys.insert(
        index,
        Wiphy {
            index,
            name: phy_name,
            bands,
            supported_iftypes,
            tx_power_mbm: 2000, // 20 dBm
            ops,
        },
    );
    reg.generation = reg.generation.wrapping_add(1);
    Ok(index)
}

/// Bind a registered `NetDevice` to a `Wiphy` as a `WirelessDev`.
pub fn register_wdev(
    wiphy_idx: u32,
    netdev: Arc<NetDevice>,
    iftype: u32,
    virtual_iface: bool,
) -> Result<u64, VfsError> {
    let ifindex = netdev.ifindex();
    if ifindex == 0 {
        return Err(VfsError::InvalidArgument);
    }
    let mut reg = CFG80211.lock();
    let Some(wiphy) = reg.wiphys.get(&wiphy_idx) else {
        return Err(VfsError::NotFound);
    };
    if !wiphy.supported_iftypes.contains(&iftype) {
        return Err(VfsError::NotSupported);
    }
    if reg.wdevs.contains_key(&ifindex) {
        return Err(VfsError::AlreadyExists);
    }
    let wdev_id = reg.next_wdev;
    reg.next_wdev = reg.next_wdev.saturating_add(1);
    reg.wdevs.insert(
        ifindex,
        WirelessDev {
            wdev_id,
            wiphy_idx,
            ifindex,
            iftype,
            freq_mhz: 2412,
            netdev,
            conn: ConnectionState::Disconnected,
            scan_cache: Vec::new(),
            virtual_iface,
        },
    );
    reg.generation = reg.generation.wrapping_add(1);
    Ok(wdev_id)
}

/// Remove a `WirelessDev` from the cfg80211 registry.
pub fn unregister_wdev(ifindex: u32) -> Result<Option<Arc<NetDevice>>, VfsError> {
    let mut reg = CFG80211.lock();
    let removed = reg.wdevs.remove(&ifindex).ok_or(VfsError::NotFound)?;
    reg.generation = reg.generation.wrapping_add(1);
    Ok(Some(removed.netdev))
}

/// Unregister a `Wiphy` and any attached wireless interfaces.
pub fn unregister_wiphy(wiphy_idx: u32) -> Result<(), VfsError> {
    let mut reg = CFG80211.lock();
    reg.wiphys.remove(&wiphy_idx).ok_or(VfsError::NotFound)?;
    reg.wdevs.retain(|_, wdev| wdev.wiphy_idx != wiphy_idx);
    if reg.hwsim_registered.is_some_and(|(w, _)| w == wiphy_idx) {
        reg.hwsim_registered = None;
    }
    reg.generation = reg.generation.wrapping_add(1);
    Ok(())
}

// ---- Built-in Virtual 802.11 Radio (`hwsim`: phy0 + wlan0) -----------------

struct HwsimNetOps;

impl NetDeviceOps for HwsimNetOps {
    fn start_xmit(&self, dev: &NetDevice, skb: SkBuff) -> TxResult {
        let len = skb.len() as u64;
        dev.stats.tx_packets.fetch_add(1, Ordering::Relaxed);
        dev.stats.tx_bytes.fetch_add(len, Ordering::Relaxed);
        TxResult::Ok
    }
}

struct HwsimWirelessOps;

impl HwsimWirelessOps {
    fn simulated_aps() -> Vec<BssEntry> {
        let now_ms = crate::time::uptime_micros() / 1000;
        vec![
            BssEntry {
                bssid: [0x02, 0x53, 0x50, 0x4b, 0x50, 0x01],
                ssid: b"SpaceNet-5G".to_vec(),
                freq_mhz: 5180,
                signal_mbm: -4200,
                capability: 0x0411, // ESS | Privacy | ShortSlot
                beacon_interval: 100,
                seen_ms: now_ms,
            },
            BssEntry {
                bssid: [0x02, 0x53, 0x50, 0x4b, 0x24, 0x02],
                ssid: b"SpaceNet-Guest".to_vec(),
                freq_mhz: 2437,
                signal_mbm: -5500,
                capability: 0x0401, // ESS | ShortSlot
                beacon_interval: 100,
                seen_ms: now_ms,
            },
            BssEntry {
                bssid: [0x02, 0x53, 0x50, 0x4b, 0x50, 0x03],
                ssid: b"ViudiraLab".to_vec(),
                freq_mhz: 5220,
                signal_mbm: -6300,
                capability: 0x0411,
                beacon_interval: 100,
                seen_ms: now_ms,
            },
        ]
    }
}

impl WirelessOps for HwsimWirelessOps {
    fn scan(
        &self,
        _wiphy_idx: u32,
        _ifindex: u32,
        filter_ssids: &[Vec<u8>],
    ) -> Result<Vec<BssEntry>, i32> {
        let aps = Self::simulated_aps();
        if filter_ssids.is_empty() || filter_ssids.iter().any(|s| s.is_empty()) {
            return Ok(aps);
        }
        Ok(aps
            .into_iter()
            .filter(|ap| filter_ssids.iter().any(|wanted| wanted == &ap.ssid))
            .collect())
    }

    fn connect(
        &self,
        _wiphy_idx: u32,
        _ifindex: u32,
        req: &ConnectRequest,
        cached_bss: &[BssEntry],
    ) -> Result<ConnectedInfo, i32> {
        let pool: Vec<BssEntry> = if cached_bss.is_empty() {
            Self::simulated_aps()
        } else {
            cached_bss.to_vec()
        };
        let found = pool
            .iter()
            .find(|bss| {
                let ssid_ok = req.ssid.is_empty() || bss.ssid == req.ssid;
                let bssid_ok = req.bssid.is_none_or(|b| b == bss.bssid);
                let freq_ok = req.freq_mhz.is_none_or(|f| f == bss.freq_mhz);
                ssid_ok && bssid_ok && freq_ok
            })
            .ok_or(-(abi::ENOENT as i32))?;

        let tx_bitrate_100kbps = if found.freq_mhz >= 5000 { 8667 } else { 1444 };
        Ok(ConnectedInfo {
            bssid: found.bssid,
            ssid: found.ssid.clone(),
            freq_mhz: found.freq_mhz,
            signal_mbm: found.signal_mbm,
            tx_bitrate_100kbps,
            connected_at_us: crate::time::uptime_micros(),
        })
    }

    fn disconnect(&self, _wiphy_idx: u32, _ifindex: u32, _reason_code: u16) -> Result<(), i32> {
        Ok(())
    }
}

fn default_bands() -> Vec<Band> {
    let mut ch24 = Vec::with_capacity(13);
    for idx in 0..13u32 {
        ch24.push(Channel {
            freq_mhz: 2412 + idx * 5,
            max_power_mbm: 2000,
            disabled: false,
        });
    }
    let freqs5 = [5180u32, 5200, 5220, 5240, 5745, 5765, 5785, 5805];
    let ch5: Vec<Channel> = freqs5
        .iter()
        .map(|&f| Channel {
            freq_mhz: f,
            max_power_mbm: 2300,
            disabled: false,
        })
        .collect();
    vec![
        Band {
            band_id: NL80211_BAND_2GHZ,
            channels: ch24,
            bitrates_100kbps: vec![10, 20, 55, 110, 60, 120, 240, 540],
        },
        Band {
            band_id: NL80211_BAND_5GHZ,
            channels: ch5,
            bitrates_100kbps: vec![60, 90, 120, 180, 240, 360, 480, 540],
        },
    ]
}

/// Register the built-in virtual 802.11 radio (`phy0` + `wlan0`). Idempotent.
pub fn register_hwsim() -> Result<(u32, u32), VfsError> {
    if let Some(existing) = CFG80211.lock().hwsim_registered {
        return Ok(existing);
    }
    let wiphy_idx = register_wiphy(
        Some("phy0"),
        default_bands(),
        vec![NL80211_IFTYPE_STATION, NL80211_IFTYPE_AP],
        Arc::new(HwsimWirelessOps),
    )?;
    let mac = [0x02, 0x53, 0x50, 0x4b, 0x80, 0x11];
    let netdev = NetDevice::new(
        NetDeviceConfig::ethernet("wlan%d", mac),
        Arc::new(HwsimNetOps),
    )?;
    if let Err(err) = register_netdev(&netdev) {
        let _ = unregister_wiphy(wiphy_idx);
        return Err(err);
    }
    netdev.carrier_off();
    let ifindex = netdev.ifindex();
    if let Err(err) = register_wdev(wiphy_idx, netdev.clone(), NL80211_IFTYPE_STATION, false) {
        let _ = unregister_netdev(&netdev);
        let _ = unregister_wiphy(wiphy_idx);
        return Err(err);
    }
    CFG80211.lock().hwsim_registered = Some((wiphy_idx, ifindex));
    crate::verbose::log(format_args!(
        "wireless: hwsim registered phy{wiphy_idx} / {} (ifindex={ifindex})",
        netdev.name()
    ));
    Ok((wiphy_idx, ifindex))
}

// ---- Generic Netlink Family Registration & Dispatch ------------------------

/// Initialize the `nl80211` Generic Netlink family and built-in virtual `hwsim` radio.
pub fn init() {
    init_with_hwsim(true);
}

/// Initialize the `nl80211` Generic Netlink family, optionally registering `hwsim` (`phy0`/`wlan0`).
pub fn init_with_hwsim(enable_hwsim: bool) {
    if !INITIALIZED.swap(true, Ordering::AcqRel) {
        let family = GenlFamily {
            id: 0,
            name: String::from(NL80211_GENL_NAME),
            version: NL80211_GENL_VERSION,
            hdrsize: 0,
            maxattr: NL80211_ATTR_MAX,
            ops: vec![
                GenlOp {
                    cmd: NL80211_CMD_GET_WIPHY,
                    flags: GENL_CMD_CAP_DO | GENL_CMD_CAP_DUMP,
                    doit: Some(nl80211_doit),
                    dumpit: Some(nl80211_dumpit),
                },
                GenlOp {
                    cmd: NL80211_CMD_SET_WIPHY,
                    flags: GENL_ADMIN_PERM | GENL_CMD_CAP_DO,
                    doit: Some(nl80211_doit),
                    dumpit: None,
                },
                GenlOp {
                    cmd: NL80211_CMD_GET_INTERFACE,
                    flags: GENL_CMD_CAP_DO | GENL_CMD_CAP_DUMP,
                    doit: Some(nl80211_doit),
                    dumpit: Some(nl80211_dumpit),
                },
                GenlOp {
                    cmd: NL80211_CMD_SET_INTERFACE,
                    flags: GENL_ADMIN_PERM | GENL_CMD_CAP_DO,
                    doit: Some(nl80211_doit),
                    dumpit: None,
                },
                GenlOp {
                    cmd: NL80211_CMD_NEW_INTERFACE,
                    flags: GENL_ADMIN_PERM | GENL_CMD_CAP_DO,
                    doit: Some(nl80211_doit),
                    dumpit: None,
                },
                GenlOp {
                    cmd: NL80211_CMD_DEL_INTERFACE,
                    flags: GENL_ADMIN_PERM | GENL_CMD_CAP_DO,
                    doit: Some(nl80211_doit),
                    dumpit: None,
                },
                GenlOp {
                    cmd: NL80211_CMD_GET_STATION,
                    flags: GENL_CMD_CAP_DO | GENL_CMD_CAP_DUMP,
                    doit: Some(nl80211_doit),
                    dumpit: Some(nl80211_dumpit),
                },
                GenlOp {
                    cmd: NL80211_CMD_GET_REG,
                    flags: GENL_CMD_CAP_DO,
                    doit: Some(nl80211_doit),
                    dumpit: None,
                },
                GenlOp {
                    cmd: NL80211_CMD_GET_SCAN,
                    flags: GENL_CMD_CAP_DUMP,
                    doit: None,
                    dumpit: Some(nl80211_dumpit),
                },
                GenlOp {
                    cmd: NL80211_CMD_TRIGGER_SCAN,
                    flags: GENL_ADMIN_PERM | GENL_CMD_CAP_DO,
                    doit: Some(nl80211_doit),
                    dumpit: None,
                },
                GenlOp {
                    cmd: NL80211_CMD_CONNECT,
                    flags: GENL_ADMIN_PERM | GENL_CMD_CAP_DO,
                    doit: Some(nl80211_doit),
                    dumpit: None,
                },
                GenlOp {
                    cmd: NL80211_CMD_DISCONNECT,
                    flags: GENL_ADMIN_PERM | GENL_CMD_CAP_DO,
                    doit: Some(nl80211_doit),
                    dumpit: None,
                },
            ],
            mcgrps: vec![
                GenlMulticastGroup {
                    name: String::from("config"),
                    id: NL80211_MCGRP_CONFIG,
                },
                GenlMulticastGroup {
                    name: String::from("scan"),
                    id: NL80211_MCGRP_SCAN,
                },
                GenlMulticastGroup {
                    name: String::from("mlme"),
                    id: NL80211_MCGRP_MLME,
                },
                GenlMulticastGroup {
                    name: String::from("regulatory"),
                    id: NL80211_MCGRP_REGULATORY,
                },
            ],
        };
        match genl::register_family(family) {
            Ok(id) => {
                NL80211_FAMILY_ID.store(id, Ordering::Release);
                crate::verbose::log(format_args!(
                    "net: nl80211 Generic Netlink family registered (id={id})"
                ));
            }
            Err(VfsError::AlreadyExists) => {
                if let Some(id) = genl::family_id_by_name(NL80211_GENL_NAME) {
                    NL80211_FAMILY_ID.store(id, Ordering::Release);
                }
            }
            Err(error) => {
                INITIALIZED.store(false, Ordering::Release);
                crate::kwarn!("net: nl80211 family registration failed: {error:?}");
                return;
            }
        }
    }
    if enable_hwsim && let Err(err) = register_hwsim() {
        crate::kwarn!("wireless: hwsim setup failed: {err:?}");
    }
}

pub fn nl80211_family_id() -> u16 {
    let cached = NL80211_FAMILY_ID.load(Ordering::Acquire);
    if cached != 0 {
        return cached;
    }
    genl::family_id_by_name(NL80211_GENL_NAME).unwrap_or(genl::GENL_ID_CTRL + 1)
}

fn nl80211_doit(
    request: &Request<'_>,
    cmd: u8,
    _version: u8,
    attrs: &[u8],
    _ext: &mut ExtAck,
) -> Result<(), i32> {
    let replies = genl_family_handler(
        cmd,
        attrs,
        request.header.flags,
        request.header.seq,
        request.socket.portid(),
    )?;
    for msg in replies {
        request
            .reply(msg)
            .map_err(|error| error.to_errno() as i32)?;
    }
    Ok(())
}

fn nl80211_dumpit(
    request: &Request<'_>,
    cmd: u8,
    _version: u8,
    attrs: &[u8],
    _ext: &mut ExtAck,
) -> Result<(), i32> {
    let replies = genl_family_handler(
        cmd,
        attrs,
        request.header.flags | NLM_F_DUMP,
        request.header.seq,
        request.socket.portid(),
    )?;
    let mut next = 0usize;
    request.dump_start(Box::new(move |ctx| {
        while next < replies.len() {
            if !ctx.try_put(&replies[next]) {
                return Ok(true);
            }
            next += 1;
        }
        Ok(false)
    }))?;
    Err(SKIP_ACK)
}

/// Core `nl80211` Generic Netlink dispatcher returning zero or more wire-format
/// response messages ready for unicast reply or multipart dump streaming.
pub fn genl_family_handler(
    cmd: u8,
    attrs: &[u8],
    flags: u16,
    seq: u32,
    portid: u32,
) -> Result<Vec<Vec<u8>>, i32> {
    if !Attrs::valid(attrs) {
        return Err(-(abi::EINVAL as i32));
    }
    let family_id = nl80211_family_id();
    let is_dump = flags & NLM_F_DUMP != 0;
    let reply_flags = if is_dump { NLM_F_MULTI } else { 0 };

    match cmd {
        NL80211_CMD_GET_WIPHY => {
            handle_get_wiphy(family_id, attrs, is_dump, reply_flags, seq, portid)
        }
        NL80211_CMD_SET_WIPHY => handle_set_wiphy(attrs),
        NL80211_CMD_GET_INTERFACE => {
            handle_get_interface(family_id, attrs, is_dump, reply_flags, seq, portid)
        }
        NL80211_CMD_SET_INTERFACE => handle_set_interface(attrs),
        NL80211_CMD_NEW_INTERFACE => handle_new_interface(family_id, attrs, seq, portid),
        NL80211_CMD_DEL_INTERFACE => handle_del_interface(attrs),
        NL80211_CMD_GET_REG => handle_get_reg(family_id, reply_flags, seq, portid),
        NL80211_CMD_TRIGGER_SCAN => handle_trigger_scan(family_id, attrs),
        NL80211_CMD_GET_SCAN => handle_get_scan(family_id, attrs, seq, portid),
        NL80211_CMD_CONNECT => handle_connect(family_id, attrs, seq, portid),
        NL80211_CMD_DISCONNECT => handle_disconnect(family_id, attrs),
        NL80211_CMD_GET_STATION => {
            handle_get_station(family_id, attrs, is_dump, reply_flags, seq, portid)
        }
        _ => Err(-(abi::EOPNOTSUPP as i32)),
    }
}

// ---- Individual nl80211 Command Implementations ----------------------------

fn handle_get_wiphy(
    family_id: u16,
    attrs: &[u8],
    is_dump: bool,
    reply_flags: u16,
    seq: u32,
    portid: u32,
) -> Result<Vec<Vec<u8>>, i32> {
    let filter_wiphy = Attrs::find(attrs, NL80211_ATTR_WIPHY).and_then(|a| a.u32());
    let filter_ifindex = Attrs::find(attrs, NL80211_ATTR_IFINDEX).and_then(|a| a.u32());

    let (wiphys, generation) = {
        let reg = CFG80211.lock();
        let target_wiphy = filter_wiphy
            .or_else(|| filter_ifindex.and_then(|idx| reg.wdevs.get(&idx).map(|w| w.wiphy_idx)));
        let list: Vec<Wiphy> = if let Some(idx) = target_wiphy {
            reg.wiphys.get(&idx).cloned().into_iter().collect()
        } else if is_dump {
            reg.wiphys.values().cloned().collect()
        } else {
            return Err(-(abi::EINVAL as i32));
        };
        (list, reg.generation)
    };
    if !is_dump && wiphys.is_empty() {
        return Err(-(abi::ENOENT as i32));
    }
    Ok(wiphys
        .iter()
        .map(|w| build_wiphy_msg(family_id, w, generation, reply_flags, seq, portid))
        .collect())
}

fn handle_set_wiphy(attrs: &[u8]) -> Result<Vec<Vec<u8>>, i32> {
    let mut reg = CFG80211.lock();
    let wiphy_idx = resolve_wiphy_idx(&reg, attrs)?;
    let Some(wiphy) = reg.wiphys.get_mut(&wiphy_idx) else {
        return Err(-(abi::ENOENT as i32));
    };
    if let Some(name) = Attrs::find(attrs, NL80211_ATTR_WIPHY_NAME).and_then(|a| a.string()) {
        if name.is_empty() || name.len() >= 16 {
            return Err(-(abi::EINVAL as i32));
        }
        wiphy.name = String::from(name);
    }
    if let Some(power) = Attrs::find(attrs, NL80211_ATTR_WIPHY_TX_POWER_LEVEL).and_then(|a| a.u32())
    {
        wiphy.tx_power_mbm = power;
    }
    if let Some(freq) = Attrs::find(attrs, NL80211_ATTR_WIPHY_FREQ).and_then(|a| a.u32())
        && let Some(ifindex) = Attrs::find(attrs, NL80211_ATTR_IFINDEX).and_then(|a| a.u32())
        && let Some(wdev) = reg.wdevs.get_mut(&ifindex)
    {
        wdev.freq_mhz = freq;
    }
    reg.generation = reg.generation.wrapping_add(1);
    Ok(Vec::new())
}

fn handle_get_interface(
    family_id: u16,
    attrs: &[u8],
    is_dump: bool,
    reply_flags: u16,
    seq: u32,
    portid: u32,
) -> Result<Vec<Vec<u8>>, i32> {
    let filter_ifindex = Attrs::find(attrs, NL80211_ATTR_IFINDEX).and_then(|a| a.u32());
    let filter_wiphy = Attrs::find(attrs, NL80211_ATTR_WIPHY).and_then(|a| a.u32());

    let (wdevs, generation) = {
        let reg = CFG80211.lock();
        let list: Vec<WirelessDev> = if let Some(idx) = filter_ifindex {
            reg.wdevs.get(&idx).cloned().into_iter().collect()
        } else if is_dump {
            reg.wdevs
                .values()
                .filter(|w| filter_wiphy.is_none_or(|p| w.wiphy_idx == p))
                .cloned()
                .collect()
        } else {
            return Err(-(abi::EINVAL as i32));
        };
        (list, reg.generation)
    };
    if !is_dump && wdevs.is_empty() {
        return Err(-(abi::ENODEV as i32));
    }
    Ok(wdevs
        .iter()
        .map(|w| build_interface_msg(family_id, w, generation, reply_flags, seq, portid))
        .collect())
}

fn handle_set_interface(attrs: &[u8]) -> Result<Vec<Vec<u8>>, i32> {
    let ifindex = Attrs::find(attrs, NL80211_ATTR_IFINDEX)
        .and_then(|a| a.u32())
        .ok_or(-(abi::EINVAL as i32))?;
    let Some(new_type) = Attrs::find(attrs, NL80211_ATTR_IFTYPE).and_then(|a| a.u32()) else {
        return Ok(Vec::new());
    };
    let (wiphy_idx, ops) = {
        let reg = CFG80211.lock();
        let wdev = reg.wdevs.get(&ifindex).ok_or(-(abi::ENODEV as i32))?;
        let wiphy = reg
            .wiphys
            .get(&wdev.wiphy_idx)
            .ok_or(-(abi::ENOENT as i32))?;
        if !wiphy.supported_iftypes.contains(&new_type) {
            return Err(-(abi::EOPNOTSUPP as i32));
        }
        (wdev.wiphy_idx, wiphy.ops.clone())
    };
    ops.set_iftype(wiphy_idx, ifindex, new_type)?;
    let mut reg = CFG80211.lock();
    if let Some(wdev) = reg.wdevs.get_mut(&ifindex) {
        wdev.iftype = new_type;
    }
    reg.generation = reg.generation.wrapping_add(1);
    Ok(Vec::new())
}

fn handle_new_interface(
    family_id: u16,
    attrs: &[u8],
    seq: u32,
    portid: u32,
) -> Result<Vec<Vec<u8>>, i32> {
    let ifname = Attrs::find(attrs, NL80211_ATTR_IFNAME)
        .and_then(|a| a.string().map(ToString::to_string))
        .ok_or(-(abi::EINVAL as i32))?;
    let iftype = Attrs::find(attrs, NL80211_ATTR_IFTYPE)
        .and_then(|a| a.u32())
        .unwrap_or(NL80211_IFTYPE_STATION);

    let (wiphy_idx, unit_hint) = {
        let reg = CFG80211.lock();
        let wiphy_idx = resolve_wiphy_idx(&reg, attrs)?;
        let wiphy = reg.wiphys.get(&wiphy_idx).ok_or(-(abi::ENOENT as i32))?;
        if !wiphy.supported_iftypes.contains(&iftype) {
            return Err(-(abi::EOPNOTSUPP as i32));
        }
        (wiphy_idx, (reg.next_wdev & 0xFF) as u8)
    };

    let mac = Attrs::find(attrs, NL80211_ATTR_MAC)
        .and_then(|a| <[u8; 6]>::try_from(a.data).ok())
        .unwrap_or([0x02, 0x53, 0x50, 0x4b, 0x80, 0x10u8.wrapping_add(unit_hint)]);
    let netdev = NetDevice::new(
        NetDeviceConfig::ethernet(&ifname, mac),
        Arc::new(HwsimNetOps),
    )
    .map_err(|e| e.to_errno() as i32)?;
    register_netdev(&netdev).map_err(|e| e.to_errno() as i32)?;
    netdev.carrier_off();
    if let Err(err) = register_wdev(wiphy_idx, netdev.clone(), iftype, true) {
        let _ = unregister_netdev(&netdev);
        return Err(err.to_errno() as i32);
    }

    let (wdev, generation) = {
        let reg = CFG80211.lock();
        let wdev = reg
            .wdevs
            .get(&netdev.ifindex())
            .cloned()
            .ok_or(-(abi::ENODEV as i32))?;
        (wdev, reg.generation)
    };
    let msg = build_interface_msg(family_id, &wdev, generation, 0, seq, portid);
    Ok(vec![msg])
}

fn handle_del_interface(attrs: &[u8]) -> Result<Vec<Vec<u8>>, i32> {
    let ifindex = Attrs::find(attrs, NL80211_ATTR_IFINDEX)
        .and_then(|a| a.u32())
        .ok_or(-(abi::EINVAL as i32))?;
    let removed = {
        let mut reg = CFG80211.lock();
        let removed = reg.wdevs.remove(&ifindex).ok_or(-(abi::ENODEV as i32))?;
        reg.generation = reg.generation.wrapping_add(1);
        removed
    };
    let _ = unregister_netdev(&removed.netdev);
    Ok(Vec::new())
}

fn handle_get_reg(
    family_id: u16,
    reply_flags: u16,
    seq: u32,
    portid: u32,
) -> Result<Vec<Vec<u8>>, i32> {
    let alpha2 = CFG80211.lock().reg_alpha2;
    let alpha_str = core::str::from_utf8(&alpha2).unwrap_or("00");
    let mut b = MsgBuilder::new(family_id, reply_flags, seq, portid);
    b.put_payload(&[NL80211_CMD_GET_REG, NL80211_GENL_VERSION as u8, 0, 0]);
    b.put_str(NL80211_ATTR_REG_ALPHA2, alpha_str);
    let rules = b.nest_start(NL80211_ATTR_REG_RULES);
    // 2.4 GHz world rule: 2402..2482 MHz, 40 MHz max BW, 20 dBm EIRP
    let r1 = b.nest_start(0);
    b.put_u32(NL80211_ATTR_REG_RULE_FLAGS, 0);
    b.put_u32(NL80211_ATTR_FREQ_RANGE_START, 2_402_000);
    b.put_u32(NL80211_ATTR_FREQ_RANGE_END, 2_482_000);
    b.put_u32(NL80211_ATTR_FREQ_RANGE_MAX_BW, 40_000);
    b.put_u32(NL80211_ATTR_POWER_RULE_MAX_ANT_GAIN, 0);
    b.put_u32(NL80211_ATTR_POWER_RULE_MAX_EIRP, 2000);
    b.nest_end(r1);
    // 5 GHz world rule: 5170..5835 MHz, 80 MHz max BW, 23 dBm EIRP
    let r2 = b.nest_start(1);
    b.put_u32(NL80211_ATTR_REG_RULE_FLAGS, 0);
    b.put_u32(NL80211_ATTR_FREQ_RANGE_START, 5_170_000);
    b.put_u32(NL80211_ATTR_FREQ_RANGE_END, 5_835_000);
    b.put_u32(NL80211_ATTR_FREQ_RANGE_MAX_BW, 80_000);
    b.put_u32(NL80211_ATTR_POWER_RULE_MAX_ANT_GAIN, 0);
    b.put_u32(NL80211_ATTR_POWER_RULE_MAX_EIRP, 2300);
    b.nest_end(r2);
    b.nest_end(rules);
    Ok(vec![b.finish()])
}

fn handle_trigger_scan(family_id: u16, attrs: &[u8]) -> Result<Vec<Vec<u8>>, i32> {
    let ifindex = Attrs::find(attrs, NL80211_ATTR_IFINDEX)
        .and_then(|a| a.u32())
        .ok_or(-(abi::EINVAL as i32))?;
    let mut filter_ssids = Vec::new();
    if let Some(nest) = Attrs::find(attrs, NL80211_ATTR_SCAN_SSIDS) {
        for sub in nest.nested() {
            filter_ssids.push(sub.data.to_vec());
        }
    }
    let (wiphy_idx, wdev_id, ops) = {
        let reg = CFG80211.lock();
        let wdev = reg.wdevs.get(&ifindex).ok_or(-(abi::ENODEV as i32))?;
        let wiphy = reg
            .wiphys
            .get(&wdev.wiphy_idx)
            .ok_or(-(abi::ENOENT as i32))?;
        (wdev.wiphy_idx, wdev.wdev_id, wiphy.ops.clone())
    };
    let results = ops.scan(wiphy_idx, ifindex, &filter_ssids)?;
    {
        let mut reg = CFG80211.lock();
        if let Some(wdev) = reg.wdevs.get_mut(&ifindex) {
            wdev.scan_cache = results;
        }
    }
    // Emit NL80211_CMD_NEW_SCAN_RESULTS on the "scan" multicast group.
    let mut evt = MsgBuilder::new(family_id, 0, 0, 0);
    evt.put_payload(&[
        NL80211_CMD_NEW_SCAN_RESULTS,
        NL80211_GENL_VERSION as u8,
        0,
        0,
    ]);
    evt.put_u32(NL80211_ATTR_WIPHY, wiphy_idx);
    evt.put_u32(NL80211_ATTR_IFINDEX, ifindex);
    evt.put_u64(NL80211_ATTR_WDEV, wdev_id);
    netlink::broadcast(NETLINK_GENERIC, 0, NL80211_MCGRP_SCAN, &evt.finish());
    Ok(Vec::new())
}

fn handle_get_scan(
    family_id: u16,
    attrs: &[u8],
    seq: u32,
    portid: u32,
) -> Result<Vec<Vec<u8>>, i32> {
    let ifindex = Attrs::find(attrs, NL80211_ATTR_IFINDEX)
        .and_then(|a| a.u32())
        .ok_or(-(abi::EINVAL as i32))?;
    let (wiphy_idx, wdev_id, generation, cache, connected_bssid) = {
        let reg = CFG80211.lock();
        let wdev = reg.wdevs.get(&ifindex).ok_or(-(abi::ENODEV as i32))?;
        let assoc_bssid = match &wdev.conn {
            ConnectionState::Connected(c) => Some(c.bssid),
            ConnectionState::Disconnected => None,
        };
        (
            wdev.wiphy_idx,
            wdev.wdev_id,
            reg.generation,
            wdev.scan_cache.clone(),
            assoc_bssid,
        )
    };
    let now_ms = crate::time::uptime_micros() / 1000;
    let mut out = Vec::with_capacity(cache.len());
    for entry in &cache {
        let mut b = MsgBuilder::new(family_id, NLM_F_MULTI, seq, portid);
        b.put_payload(&[
            NL80211_CMD_NEW_SCAN_RESULTS,
            NL80211_GENL_VERSION as u8,
            0,
            0,
        ]);
        b.put_u32(NL80211_ATTR_GENERATION, generation);
        b.put_u32(NL80211_ATTR_WIPHY, wiphy_idx);
        b.put_u32(NL80211_ATTR_IFINDEX, ifindex);
        b.put_u64(NL80211_ATTR_WDEV, wdev_id);
        let bss = b.nest_start(NL80211_ATTR_BSS);
        b.put_attr(NL80211_BSS_BSSID, &entry.bssid);
        b.put_u32(NL80211_BSS_FREQUENCY, entry.freq_mhz);
        b.put_u64(NL80211_BSS_TSF, crate::time::uptime_micros());
        b.put_u16(NL80211_BSS_BEACON_INTERVAL, entry.beacon_interval);
        b.put_u16(NL80211_BSS_CAPABILITY, entry.capability);
        let ies = build_beacon_ies(&entry.ssid);
        b.put_attr(NL80211_BSS_INFORMATION_ELEMENTS, &ies);
        b.put_u32(NL80211_BSS_SIGNAL_MBM, entry.signal_mbm as u32);
        b.put_u32(
            NL80211_BSS_SEEN_MS_AGO,
            now_ms.saturating_sub(entry.seen_ms) as u32,
        );
        if connected_bssid == Some(entry.bssid) {
            b.put_u32(NL80211_BSS_STATUS, NL80211_BSS_STATUS_ASSOCIATED);
        }
        b.nest_end(bss);
        out.push(b.finish());
    }
    Ok(out)
}

fn handle_connect(
    family_id: u16,
    attrs: &[u8],
    seq: u32,
    portid: u32,
) -> Result<Vec<Vec<u8>>, i32> {
    let ifindex = Attrs::find(attrs, NL80211_ATTR_IFINDEX)
        .and_then(|a| a.u32())
        .ok_or(-(abi::EINVAL as i32))?;
    let ssid = Attrs::find(attrs, NL80211_ATTR_SSID)
        .map(|a| a.data.to_vec())
        .unwrap_or_default();
    let bssid = Attrs::find(attrs, NL80211_ATTR_MAC).and_then(|a| <[u8; 6]>::try_from(a.data).ok());
    let freq_mhz = Attrs::find(attrs, NL80211_ATTR_WIPHY_FREQ).and_then(|a| a.u32());
    let auth_type = Attrs::find(attrs, NL80211_ATTR_AUTH_TYPE)
        .and_then(|a| a.u32())
        .unwrap_or(0);
    if ssid.is_empty() && bssid.is_none() {
        return Err(-(abi::EINVAL as i32));
    }

    let req = ConnectRequest {
        ssid,
        bssid,
        freq_mhz,
        auth_type,
    };
    let (wiphy_idx, wdev_id, netdev, ops, cache) = {
        let reg = CFG80211.lock();
        let wdev = reg.wdevs.get(&ifindex).ok_or(-(abi::ENODEV as i32))?;
        let wiphy = reg
            .wiphys
            .get(&wdev.wiphy_idx)
            .ok_or(-(abi::ENOENT as i32))?;
        (
            wdev.wiphy_idx,
            wdev.wdev_id,
            wdev.netdev.clone(),
            wiphy.ops.clone(),
            wdev.scan_cache.clone(),
        )
    };

    let connected = ops.connect(wiphy_idx, ifindex, &req, &cache)?;
    let assoc_bssid = connected.bssid;
    let assoc_freq = connected.freq_mhz;
    {
        let mut reg = CFG80211.lock();
        if let Some(wdev) = reg.wdevs.get_mut(&ifindex) {
            wdev.freq_mhz = assoc_freq;
            wdev.conn = ConnectionState::Connected(connected);
        }
    }
    netdev.carrier_on();

    // Build NL80211_CMD_CONNECT status event (unicast reply + MLME broadcast).
    let build_evt = |s: u32, p: u32| {
        let mut b = MsgBuilder::new(family_id, 0, s, p);
        b.put_payload(&[NL80211_CMD_CONNECT, NL80211_GENL_VERSION as u8, 0, 0]);
        b.put_u32(NL80211_ATTR_WIPHY, wiphy_idx);
        b.put_u32(NL80211_ATTR_IFINDEX, ifindex);
        b.put_u64(NL80211_ATTR_WDEV, wdev_id);
        b.put_attr(NL80211_ATTR_MAC, &assoc_bssid);
        b.put_u32(NL80211_ATTR_WIPHY_FREQ, assoc_freq);
        b.put_u16(NL80211_ATTR_STATUS_CODE, 0);
        b.finish()
    };
    netlink::broadcast(NETLINK_GENERIC, 0, NL80211_MCGRP_MLME, &build_evt(0, 0));
    Ok(vec![build_evt(seq, portid)])
}

fn handle_disconnect(family_id: u16, attrs: &[u8]) -> Result<Vec<Vec<u8>>, i32> {
    let ifindex = Attrs::find(attrs, NL80211_ATTR_IFINDEX)
        .and_then(|a| a.u32())
        .ok_or(-(abi::EINVAL as i32))?;
    let reason = Attrs::find(attrs, NL80211_ATTR_REASON_CODE)
        .and_then(|a| a.u16())
        .unwrap_or(3); // WLAN_REASON_DEAUTH_LEAVING

    let (wiphy_idx, wdev_id, netdev, ops) = {
        let reg = CFG80211.lock();
        let wdev = reg.wdevs.get(&ifindex).ok_or(-(abi::ENODEV as i32))?;
        let wiphy = reg
            .wiphys
            .get(&wdev.wiphy_idx)
            .ok_or(-(abi::ENOENT as i32))?;
        (
            wdev.wiphy_idx,
            wdev.wdev_id,
            wdev.netdev.clone(),
            wiphy.ops.clone(),
        )
    };
    ops.disconnect(wiphy_idx, ifindex, reason)?;
    {
        let mut reg = CFG80211.lock();
        if let Some(wdev) = reg.wdevs.get_mut(&ifindex) {
            wdev.conn = ConnectionState::Disconnected;
        }
    }
    netdev.carrier_off();

    let mut evt = MsgBuilder::new(family_id, 0, 0, 0);
    evt.put_payload(&[NL80211_CMD_DISCONNECT, NL80211_GENL_VERSION as u8, 0, 0]);
    evt.put_u32(NL80211_ATTR_WIPHY, wiphy_idx);
    evt.put_u32(NL80211_ATTR_IFINDEX, ifindex);
    evt.put_u64(NL80211_ATTR_WDEV, wdev_id);
    evt.put_u16(NL80211_ATTR_REASON_CODE, reason);
    netlink::broadcast(NETLINK_GENERIC, 0, NL80211_MCGRP_MLME, &evt.finish());
    Ok(Vec::new())
}

fn handle_get_station(
    family_id: u16,
    attrs: &[u8],
    is_dump: bool,
    reply_flags: u16,
    seq: u32,
    portid: u32,
) -> Result<Vec<Vec<u8>>, i32> {
    let ifindex = Attrs::find(attrs, NL80211_ATTR_IFINDEX)
        .and_then(|a| a.u32())
        .ok_or(-(abi::EINVAL as i32))?;
    let wanted_mac =
        Attrs::find(attrs, NL80211_ATTR_MAC).and_then(|a| <[u8; 6]>::try_from(a.data).ok());

    let (wiphy_idx, netdev, ops, conn, generation) = {
        let reg = CFG80211.lock();
        let wdev = reg.wdevs.get(&ifindex).ok_or(-(abi::ENODEV as i32))?;
        let wiphy = reg
            .wiphys
            .get(&wdev.wiphy_idx)
            .ok_or(-(abi::ENOENT as i32))?;
        (
            wdev.wiphy_idx,
            wdev.netdev.clone(),
            wiphy.ops.clone(),
            wdev.conn.clone(),
            reg.generation,
        )
    };

    let ConnectionState::Connected(info) = conn else {
        return if is_dump {
            Ok(Vec::new())
        } else {
            Err(-(abi::ENOENT as i32))
        };
    };
    if let Some(mac) = wanted_mac
        && mac != info.bssid
    {
        return Err(-(abi::ENOENT as i32));
    }

    let sta = ops.get_station(wiphy_idx, ifindex, &info, netdev.stats_snapshot());
    let mut b = MsgBuilder::new(family_id, reply_flags, seq, portid);
    b.put_payload(&[NL80211_CMD_NEW_STATION, NL80211_GENL_VERSION as u8, 0, 0]);
    b.put_u32(NL80211_ATTR_IFINDEX, ifindex);
    b.put_attr(NL80211_ATTR_MAC, &sta.bssid);
    b.put_u32(NL80211_ATTR_GENERATION, generation);
    let sta_nest = b.nest_start(NL80211_ATTR_STA_INFO);
    b.put_u32(NL80211_STA_INFO_INACTIVE_TIME, sta.inactive_ms);
    b.put_u32(NL80211_STA_INFO_RX_BYTES, sta.rx_bytes);
    b.put_u32(NL80211_STA_INFO_TX_BYTES, sta.tx_bytes);
    b.put_u8(NL80211_STA_INFO_SIGNAL, sta.signal_dbm as u8);
    b.put_u32(NL80211_STA_INFO_RX_PACKETS, sta.rx_packets);
    b.put_u32(NL80211_STA_INFO_TX_PACKETS, sta.tx_packets);
    b.put_u32(NL80211_STA_INFO_CONNECTED_TIME, sta.connected_secs);
    let rate = b.nest_start(NL80211_STA_INFO_TX_BITRATE);
    b.put_u16(
        NL80211_RATE_INFO_BITRATE,
        sta.tx_bitrate_100kbps.min(u32::from(u16::MAX)) as u16,
    );
    b.put_u32(NL80211_RATE_INFO_BITRATE32, sta.tx_bitrate_100kbps);
    b.nest_end(rate);
    b.nest_end(sta_nest);
    Ok(vec![b.finish()])
}

// ---- Wire Message Builders -------------------------------------------------

fn resolve_wiphy_idx(reg: &Cfg80211Registry, attrs: &[u8]) -> Result<u32, i32> {
    if let Some(idx) = Attrs::find(attrs, NL80211_ATTR_WIPHY).and_then(|a| a.u32()) {
        return Ok(idx);
    }
    if let Some(ifindex) = Attrs::find(attrs, NL80211_ATTR_IFINDEX).and_then(|a| a.u32()) {
        return reg
            .wdevs
            .get(&ifindex)
            .map(|w| w.wiphy_idx)
            .ok_or(-(abi::ENODEV as i32));
    }
    Err(-(abi::EINVAL as i32))
}

fn build_wiphy_msg(
    family_id: u16,
    wiphy: &Wiphy,
    generation: u32,
    flags: u16,
    seq: u32,
    portid: u32,
) -> Vec<u8> {
    let mut b = MsgBuilder::new(family_id, flags, seq, portid);
    b.put_payload(&[NL80211_CMD_NEW_WIPHY, NL80211_GENL_VERSION as u8, 0, 0]);
    b.put_u32(NL80211_ATTR_WIPHY, wiphy.index);
    b.put_str(NL80211_ATTR_WIPHY_NAME, &wiphy.name);
    b.put_u32(NL80211_ATTR_GENERATION, generation);
    b.put_u8(NL80211_ATTR_MAX_SCAN_SSIDS, 4);
    b.put_u16(NL80211_ATTR_MAX_SCAN_IE_LEN, 512);

    let iftypes = b.nest_start(NL80211_ATTR_SUPPORTED_IFTYPES);
    for &ty in &wiphy.supported_iftypes {
        b.put_attr(ty as u16, &[]);
    }
    b.nest_end(iftypes);

    let bands = b.nest_start(NL80211_ATTR_WIPHY_BANDS);
    for band in &wiphy.bands {
        let band_nest = b.nest_start(band.band_id);
        let freqs = b.nest_start(NL80211_BAND_ATTR_FREQS);
        for (idx, ch) in band.channels.iter().enumerate() {
            let one = b.nest_start(idx as u16);
            b.put_u32(NL80211_FREQUENCY_ATTR_FREQ, ch.freq_mhz);
            b.put_u32(NL80211_FREQUENCY_ATTR_MAX_TX_POWER, ch.max_power_mbm);
            if ch.disabled {
                b.put_attr(NL80211_FREQUENCY_ATTR_DISABLED, &[]);
            }
            b.nest_end(one);
        }
        b.nest_end(freqs);

        let rates = b.nest_start(NL80211_BAND_ATTR_RATES);
        for (idx, &rate) in band.bitrates_100kbps.iter().enumerate() {
            let one = b.nest_start(idx as u16);
            b.put_u32(NL80211_BITRATE_ATTR_RATE, rate);
            b.nest_end(one);
        }
        b.nest_end(rates);
        b.nest_end(band_nest);
    }
    b.nest_end(bands);
    b.finish()
}

fn build_interface_msg(
    family_id: u16,
    wdev: &WirelessDev,
    generation: u32,
    flags: u16,
    seq: u32,
    portid: u32,
) -> Vec<u8> {
    let mut b = MsgBuilder::new(family_id, flags, seq, portid);
    b.put_payload(&[NL80211_CMD_NEW_INTERFACE, NL80211_GENL_VERSION as u8, 0, 0]);
    b.put_u32(NL80211_ATTR_IFINDEX, wdev.ifindex);
    b.put_str(NL80211_ATTR_IFNAME, &wdev.netdev.name());
    b.put_u32(NL80211_ATTR_WIPHY, wdev.wiphy_idx);
    b.put_u32(NL80211_ATTR_IFTYPE, wdev.iftype);
    b.put_u64(NL80211_ATTR_WDEV, wdev.wdev_id);
    b.put_attr(NL80211_ATTR_MAC, &wdev.netdev.hw_addr());
    b.put_u32(NL80211_ATTR_GENERATION, generation);
    if wdev.freq_mhz != 0 {
        b.put_u32(NL80211_ATTR_WIPHY_FREQ, wdev.freq_mhz);
    }
    if let ConnectionState::Connected(ref conn) = wdev.conn {
        b.put_attr(NL80211_ATTR_SSID, &conn.ssid);
    }
    b.finish()
}

fn build_beacon_ies(ssid: &[u8]) -> Vec<u8> {
    let ssid_len = ssid.len().min(32);
    let mut ies = Vec::with_capacity(2 + ssid_len + 6);
    // Element ID 0: SSID
    ies.push(0);
    ies.push(ssid_len as u8);
    ies.extend_from_slice(&ssid[..ssid_len]);
    // Element ID 1: Supported Rates (6, 12, 24, 54 Mbps)
    ies.extend_from_slice(&[1, 4, 0x8C, 0x18, 0x30, 0x6C]);
    ies
}

// ---- End-to-End Boot Self-Test ---------------------------------------------

fn drain_socket(sock: &netlink::NetlinkSocket) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    while let Ok((_, _, payload)) = sock.receive(true) {
        out.push(payload);
    }
    out
}

fn parse_ssid_from_ies(ies: &[u8]) -> Option<&[u8]> {
    let mut pos = 0usize;
    while pos + 2 <= ies.len() {
        let id = ies[pos];
        let len = usize::from(ies[pos + 1]);
        if pos + 2 + len > ies.len() {
            break;
        }
        if id == 0 {
            return Some(&ies[pos + 2..pos + 2 + len]);
        }
        pos += 2 + len;
    }
    None
}

/// End-to-end `nl80211` / `cfg80211` test over `NETLINK_GENERIC` using the built-in `hwsim` radio.
pub fn self_test() {
    use super::netlink::{
        NetlinkSocket, encoded_source,
        msg::{Messages, NLM_F_ACK, NLM_F_REQUEST, NLMSG_DONE, NLMSG_ERROR},
    };

    init();

    let sock = NetlinkSocket::create(NETLINK_GENERIC, true).expect("create genl socket");
    sock.bind(&encoded_source(0, 0)).expect("bind genl socket");
    let kernel_addr = encoded_source(0, 0);

    // 1. Discover "nl80211" family ID via nlctrl (CTRL_CMD_GETFAMILY).
    let mut req = MsgBuilder::new(genl::GENL_ID_CTRL, NLM_F_REQUEST, 1, 0);
    req.put_payload(&[genl::CTRL_CMD_GETFAMILY, 2, 0, 0]);
    req.put_str(genl::CTRL_ATTR_FAMILY_NAME, NL80211_GENL_NAME);
    sock.send(&kernel_addr, &req.finish())
        .expect("send CTRL_CMD_GETFAMILY");
    let replies = drain_socket(&sock);
    assert_eq!(replies.len(), 1);
    let (_, payload) = Messages::new(&replies[0]).next().expect("family reply");
    let family_id = Attrs::find(&payload[4..], genl::CTRL_ATTR_FAMILY_ID)
        .and_then(|a| a.u16())
        .expect("nl80211 family id missing");
    assert_eq!(family_id, nl80211_family_id());

    // 2. Subscribe a monitor socket to "scan" and "mlme" multicast groups.
    let monitor = NetlinkSocket::create(NETLINK_GENERIC, true).expect("create monitor socket");
    monitor.bind(&encoded_source(0, 0)).expect("bind monitor");
    monitor
        .setsockopt(270, 1, &NL80211_MCGRP_SCAN.to_le_bytes())
        .expect("join scan mcgrp");
    monitor
        .setsockopt(270, 1, &NL80211_MCGRP_MLME.to_le_bytes())
        .expect("join mlme mcgrp");

    // 3. GET_WIPHY dump -> verify phy0 with 2.4 GHz & 5 GHz bands.
    let mut msg = MsgBuilder::new(family_id, NLM_F_REQUEST | NLM_F_DUMP, 2, 0);
    msg.put_payload(&[NL80211_CMD_GET_WIPHY, 1, 0, 0]);
    sock.send(&kernel_addr, &msg.finish()).expect("get_wiphy");
    let mut saw_phy0 = false;
    for chunk in drain_socket(&sock) {
        for (hdr, body) in Messages::new(&chunk) {
            if hdr.kind == NLMSG_DONE {
                continue;
            }
            assert_eq!(body[0], NL80211_CMD_NEW_WIPHY);
            let attrs = &body[4..];
            if Attrs::find(attrs, NL80211_ATTR_WIPHY_NAME).and_then(|a| a.string()) == Some("phy0")
            {
                assert!(Attrs::find(attrs, NL80211_ATTR_WIPHY_BANDS).is_some());
                assert!(Attrs::find(attrs, NL80211_ATTR_SUPPORTED_IFTYPES).is_some());
                saw_phy0 = true;
            }
        }
    }
    assert!(saw_phy0, "phy0 missing from GET_WIPHY dump");

    // 4. GET_INTERFACE dump -> locate wlan0 ifindex.
    let mut msg = MsgBuilder::new(family_id, NLM_F_REQUEST | NLM_F_DUMP, 3, 0);
    msg.put_payload(&[NL80211_CMD_GET_INTERFACE, 1, 0, 0]);
    sock.send(&kernel_addr, &msg.finish())
        .expect("get_interface");
    let mut wlan0_ifindex = 0u32;
    for chunk in drain_socket(&sock) {
        for (hdr, body) in Messages::new(&chunk) {
            if hdr.kind == NLMSG_DONE {
                continue;
            }
            let attrs = &body[4..];
            if Attrs::find(attrs, NL80211_ATTR_IFNAME).and_then(|a| a.string()) == Some("wlan0") {
                wlan0_ifindex = Attrs::find(attrs, NL80211_ATTR_IFINDEX)
                    .and_then(|a| a.u32())
                    .unwrap_or(0);
                assert_eq!(
                    Attrs::find(attrs, NL80211_ATTR_IFTYPE).and_then(|a| a.u32()),
                    Some(NL80211_IFTYPE_STATION)
                );
            }
        }
    }
    assert_ne!(wlan0_ifindex, 0, "wlan0 missing from GET_INTERFACE");
    let wlan0_dev = dev::by_index(wlan0_ifindex).expect("wlan0 NetDevice");
    assert!(!wlan0_dev.carrier_ok());

    // 5. GET_REG -> regulatory domain "00".
    let mut msg = MsgBuilder::new(family_id, NLM_F_REQUEST, 4, 0);
    msg.put_payload(&[NL80211_CMD_GET_REG, 1, 0, 0]);
    sock.send(&kernel_addr, &msg.finish()).expect("get_reg");
    let replies = drain_socket(&sock);
    assert_eq!(replies.len(), 1);
    let (_, body) = Messages::new(&replies[0]).next().expect("reg reply");
    assert_eq!(
        Attrs::find(&body[4..], NL80211_ATTR_REG_ALPHA2).and_then(|a| a.string()),
        Some("00")
    );

    // 6. TRIGGER_SCAN -> ACK + multicast NEW_SCAN_RESULTS.
    let mut msg = MsgBuilder::new(family_id, NLM_F_REQUEST | NLM_F_ACK, 5, 0);
    msg.put_payload(&[NL80211_CMD_TRIGGER_SCAN, 1, 0, 0]);
    msg.put_u32(NL80211_ATTR_IFINDEX, wlan0_ifindex);
    sock.send(&kernel_addr, &msg.finish())
        .expect("trigger_scan");
    let acks = drain_socket(&sock);
    assert_eq!(acks.len(), 1);
    let (ack_hdr, ack_body) = Messages::new(&acks[0]).next().expect("scan ack");
    assert_eq!(ack_hdr.kind, NLMSG_ERROR);
    assert_eq!(i32::from_le_bytes(ack_body[0..4].try_into().unwrap()), 0);
    let scan_evts = drain_socket(&monitor);
    assert_eq!(scan_evts.len(), 1);
    let (_, evt_body) = Messages::new(&scan_evts[0]).next().expect("scan mcgrp evt");
    assert_eq!(evt_body[0], NL80211_CMD_NEW_SCAN_RESULTS);

    // 7. GET_SCAN dump -> verify SpaceNet-5G BSS entry.
    let mut msg = MsgBuilder::new(family_id, NLM_F_REQUEST | NLM_F_DUMP, 6, 0);
    msg.put_payload(&[NL80211_CMD_GET_SCAN, 1, 0, 0]);
    msg.put_u32(NL80211_ATTR_IFINDEX, wlan0_ifindex);
    sock.send(&kernel_addr, &msg.finish()).expect("get_scan");
    let mut bss_count = 0usize;
    let mut found_spacenet = false;
    for chunk in drain_socket(&sock) {
        for (hdr, body) in Messages::new(&chunk) {
            if hdr.kind == NLMSG_DONE {
                continue;
            }
            bss_count += 1;
            let bss_attr = Attrs::find(&body[4..], NL80211_ATTR_BSS).expect("BSS attr");
            let bss_bytes = bss_attr.data;
            let ies = Attrs::find(bss_bytes, NL80211_BSS_INFORMATION_ELEMENTS)
                .expect("BSS IEs")
                .data;
            if parse_ssid_from_ies(ies) == Some(b"SpaceNet-5G") {
                assert_eq!(
                    Attrs::find(bss_bytes, NL80211_BSS_FREQUENCY).and_then(|a| a.u32()),
                    Some(5180)
                );
                assert_eq!(
                    Attrs::find(bss_bytes, NL80211_BSS_SIGNAL_MBM).and_then(|a| a.u32()),
                    Some((-4200i32) as u32)
                );
                found_spacenet = true;
            }
        }
    }
    assert_eq!(bss_count, 3);
    assert!(found_spacenet, "SpaceNet-5G missing from scan results");

    // 8. CONNECT to "SpaceNet-5G" -> reply STATUS_CODE=0, carrier ON, MLME broadcast.
    let mut msg = MsgBuilder::new(family_id, NLM_F_REQUEST | NLM_F_ACK, 7, 0);
    msg.put_payload(&[NL80211_CMD_CONNECT, 1, 0, 0]);
    msg.put_u32(NL80211_ATTR_IFINDEX, wlan0_ifindex);
    msg.put_attr(NL80211_ATTR_SSID, b"SpaceNet-5G");
    sock.send(&kernel_addr, &msg.finish()).expect("connect");
    let replies = drain_socket(&sock);
    assert_eq!(replies.len(), 2); // CONNECT reply + ACK
    let (_, conn_body) = Messages::new(&replies[0]).next().expect("connect reply");
    assert_eq!(conn_body[0], NL80211_CMD_CONNECT);
    assert_eq!(
        Attrs::find(&conn_body[4..], NL80211_ATTR_STATUS_CODE).and_then(|a| a.u16()),
        Some(0)
    );
    assert!(wlan0_dev.carrier_ok());
    assert_eq!(drain_socket(&monitor).len(), 1);

    // 9. GET_STATION -> verify STA_INFO signal and tx bitrate.
    let mut msg = MsgBuilder::new(family_id, NLM_F_REQUEST, 8, 0);
    msg.put_payload(&[NL80211_CMD_GET_STATION, 1, 0, 0]);
    msg.put_u32(NL80211_ATTR_IFINDEX, wlan0_ifindex);
    sock.send(&kernel_addr, &msg.finish()).expect("get_station");
    let replies = drain_socket(&sock);
    assert_eq!(replies.len(), 1);
    let (_, sta_body) = Messages::new(&replies[0]).next().expect("station reply");
    assert_eq!(sta_body[0], NL80211_CMD_NEW_STATION);
    let sta_info = Attrs::find(&sta_body[4..], NL80211_ATTR_STA_INFO)
        .expect("STA_INFO attr")
        .data;
    assert_eq!(
        Attrs::find(sta_info, NL80211_STA_INFO_SIGNAL).and_then(|a| a.u8()),
        Some((-42i8) as u8)
    );
    let tx_rate = Attrs::find(sta_info, NL80211_STA_INFO_TX_BITRATE)
        .expect("TX_BITRATE")
        .data;
    assert_eq!(
        Attrs::find(tx_rate, NL80211_RATE_INFO_BITRATE32).and_then(|a| a.u32()),
        Some(8667)
    );

    // 10. DISCONNECT -> carrier OFF + MLME event + GET_STATION -> -ENOENT.
    let mut msg = MsgBuilder::new(family_id, NLM_F_REQUEST | NLM_F_ACK, 9, 0);
    msg.put_payload(&[NL80211_CMD_DISCONNECT, 1, 0, 0]);
    msg.put_u32(NL80211_ATTR_IFINDEX, wlan0_ifindex);
    sock.send(&kernel_addr, &msg.finish()).expect("disconnect");
    let _ = drain_socket(&sock);
    assert!(!wlan0_dev.carrier_ok());
    assert_eq!(drain_socket(&monitor).len(), 1);

    let mut msg = MsgBuilder::new(family_id, NLM_F_REQUEST, 10, 0);
    msg.put_payload(&[NL80211_CMD_GET_STATION, 1, 0, 0]);
    msg.put_u32(NL80211_ATTR_IFINDEX, wlan0_ifindex);
    sock.send(&kernel_addr, &msg.finish())
        .expect("get_station after disconnect");
    let replies = drain_socket(&sock);
    let (err_hdr, err_body) = Messages::new(&replies[0]).next().expect("enoent reply");
    assert_eq!(err_hdr.kind, NLMSG_ERROR);
    assert_eq!(
        i32::from_le_bytes(err_body[0..4].try_into().unwrap()),
        -(abi::ENOENT as i32)
    );

    // 11. NEW_INTERFACE (wlan1 AP) -> SET_INTERFACE -> DEL_INTERFACE.
    let mut msg = MsgBuilder::new(family_id, NLM_F_REQUEST, 11, 0);
    msg.put_payload(&[NL80211_CMD_NEW_INTERFACE, 1, 0, 0]);
    msg.put_u32(NL80211_ATTR_WIPHY, 0);
    msg.put_str(NL80211_ATTR_IFNAME, "wlan1");
    msg.put_u32(NL80211_ATTR_IFTYPE, NL80211_IFTYPE_AP);
    sock.send(&kernel_addr, &msg.finish())
        .expect("new_interface");
    let replies = drain_socket(&sock);
    let (_, new_body) = Messages::new(&replies[0]).next().expect("new_iface reply");
    let wlan1_ifindex = Attrs::find(&new_body[4..], NL80211_ATTR_IFINDEX)
        .and_then(|a| a.u32())
        .expect("wlan1 ifindex");

    let mut msg = MsgBuilder::new(family_id, NLM_F_REQUEST | NLM_F_ACK, 12, 0);
    msg.put_payload(&[NL80211_CMD_SET_INTERFACE, 1, 0, 0]);
    msg.put_u32(NL80211_ATTR_IFINDEX, wlan1_ifindex);
    msg.put_u32(NL80211_ATTR_IFTYPE, NL80211_IFTYPE_STATION);
    sock.send(&kernel_addr, &msg.finish())
        .expect("set_interface");
    let _ = drain_socket(&sock);

    let mut msg = MsgBuilder::new(family_id, NLM_F_REQUEST | NLM_F_ACK, 13, 0);
    msg.put_payload(&[NL80211_CMD_DEL_INTERFACE, 1, 0, 0]);
    msg.put_u32(NL80211_ATTR_IFINDEX, wlan1_ifindex);
    sock.send(&kernel_addr, &msg.finish())
        .expect("del_interface");
    let _ = drain_socket(&sock);
    assert!(dev::by_index(wlan1_ifindex).is_none());

    crate::verbose::log(format_args!("nl80211 / cfg80211 self-test passed"));
}
