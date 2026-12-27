/*
 *
 *       src/net/interface.rs
 *       Socket network namespace and Linux interface ioctls
 *
 *       2026/12/27 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Link and address configuration shared by socket ioctls and rtnetlink.

use super::{
    dev::{self, NetDevice},
    ip::{Ipv4Addr, Ipv6Addr},
    ipv4::addr,
    ipv6::addr as addr6,
};
use crate::{
    sched::{cap, ns::NetNamespace},
    sync::SpinLock,
    user::uaccess,
    vfs::VfsError,
};
use alloc::{string::String, sync::Arc, vec::Vec};
use core::sync::atomic::Ordering;

/// Non-initial namespaces start with their own down loopback at index 1.
/// Their addresses must never install routes in the initial namespace.
pub struct Interfaces {
    lo: Arc<NetDevice>,
    v4: SpinLock<Vec<addr::IfAddr>>,
    v6: SpinLock<Vec<addr6::IfAddr6>>,
}
impl Interfaces {
    pub fn new() -> Self {
        let lo = super::loopback::isolated();
        Self {
            lo,
            v4: SpinLock::new(Vec::new()),
            v6: SpinLock::new(Vec::new()),
        }
    }
}

impl NetNamespace {
    pub(crate) fn links(&self) -> Vec<Arc<NetDevice>> {
        match &self.interfaces {
            None => dev::devices(),
            Some(i) => alloc::vec![i.lo.clone()],
        }
    }
    pub(crate) fn link(&self, index: u32) -> Option<Arc<NetDevice>> {
        match &self.interfaces {
            None => dev::by_index(index),
            Some(i) => (index == i.lo.ifindex()).then(|| i.lo.clone()),
        }
    }
    pub(crate) fn named(&self, name: &str) -> Option<Arc<NetDevice>> {
        match &self.interfaces {
            None => dev::by_name(name),
            Some(i) => (name == i.lo.name()).then(|| i.lo.clone()),
        }
    }
    pub(crate) fn addresses(&self) -> Vec<addr::IfAddr> {
        self.interfaces
            .as_ref()
            .map_or_else(addr::snapshot, |i| i.v4.lock().clone())
    }
    pub(crate) fn addresses6(&self) -> Vec<addr6::IfAddr6> {
        self.interfaces
            .as_ref()
            .map_or_else(addr6::snapshot, |i| i.v6.lock().clone())
    }
    pub(crate) fn add_v4(&self, mut a: addr::IfAddr) -> Result<(), VfsError> {
        let Some(i) = &self.interfaces else {
            return addr::add(a);
        };
        if a.prefixlen > 32 {
            return Err(VfsError::InvalidArgument);
        }
        let dev = self.link(a.ifindex).ok_or(VfsError::NoDevice)?;
        if a.label.is_empty() {
            a.label = dev.name()
        }
        let mut list = i.v4.lock();
        if list.iter().any(|other| other.address == a.address) {
            return Err(VfsError::AlreadyExists);
        }
        if list.iter().any(|other| {
            other.prefixlen == a.prefixlen
                && super::ip::mask_v4(other.address, a.prefixlen)
                    == super::ip::mask_v4(a.address, a.prefixlen)
        }) {
            a.flags |= addr::IFA_F_SECONDARY;
        }
        list.push(a);
        Ok(())
    }
    pub(crate) fn add_v6(&self, a: addr6::IfAddr6) -> Result<(), VfsError> {
        let Some(i) = &self.interfaces else {
            return addr6::add(a);
        };
        if a.prefixlen > 128 || a.address.is_unspecified() || a.address.is_multicast() {
            return Err(VfsError::InvalidArgument);
        }
        self.link(a.ifindex).ok_or(VfsError::NoDevice)?;
        let mut list = i.v6.lock();
        if list.iter().any(|other| other.address == a.address) {
            return Err(VfsError::AlreadyExists);
        }
        list.push(a);
        Ok(())
    }
    pub(crate) fn del_v4(&self, index: u32, ip: Ipv4Addr, prefix: u8) -> Result<(), VfsError> {
        let Some(i) = &self.interfaces else {
            return addr::delete(index, ip, Some(prefix));
        };
        self.link(index).ok_or(VfsError::NoDevice)?;
        let mut list = i.v4.lock();
        let pos = list
            .iter()
            .position(|a| a.address == ip && a.prefixlen == prefix)
            .ok_or(VfsError::AddressNotAvailable)?;
        list.remove(pos);
        Ok(())
    }
    pub(crate) fn del_v6(&self, index: u32, ip: Ipv6Addr, prefix: u8) -> Result<(), VfsError> {
        let Some(i) = &self.interfaces else {
            return addr6::delete(index, ip, Some(prefix));
        };
        self.link(index).ok_or(VfsError::NoDevice)?;
        let mut list = i.v6.lock();
        let pos = list
            .iter()
            .position(|a| a.address == ip && a.prefixlen == prefix)
            .ok_or(VfsError::AddressNotAvailable)?;
        list.remove(pos);
        Ok(())
    }
    pub(crate) fn change_flags(&self, device: &Arc<NetDevice>, flags: u32) -> Result<(), VfsError> {
        let was_up = device.is_up();
        dev::change_flags_locked(device, flags)?;
        if let Some(i) = &self.interfaces
            && !was_up
            && device.is_up()
        {
            if i.v4.lock().is_empty() {
                self.add_v4(addr::IfAddr {
                    ifindex: device.ifindex(),
                    address: Ipv4Addr::LOCALHOST,
                    local: Ipv4Addr::LOCALHOST,
                    prefixlen: 8,
                    scope: super::fib::RT_SCOPE_HOST,
                    flags: addr::IFA_F_PERMANENT,
                    label: device.name(),
                    broadcast: None,
                })?;
            }
            if !i.v6.lock().iter().any(|a| a.address.is_loopback()) {
                self.add_v6(addr6::IfAddr6 {
                    ifindex: device.ifindex(),
                    address: Ipv6Addr::LOCALHOST,
                    prefixlen: 128,
                    scope: super::fib::RT_SCOPE_HOST,
                    flags: addr::IFA_F_PERMANENT,
                })?;
            }
        }
        Ok(())
    }
}

const IFREQ: usize = 40;
fn set_name(req: &mut [u8], name: &str) {
    let n = name.len().min(15);
    req[..n].copy_from_slice(&name.as_bytes()[..n]);
    req[n] = 0;
}
fn sockaddr(req: &mut [u8], ip: Ipv4Addr) {
    req[16..32].fill(0);
    req[16..18].copy_from_slice(&2u16.to_ne_bytes());
    req[20..24].copy_from_slice(&ip.octets());
}
fn ifconf(net: &NetNamespace, arg: u64) -> Result<(), VfsError> {
    let [length, ptr] = uaccess::read_value::<[u64; 2]>(arg)?;
    let mut total = 0i32;
    let addresses = net.addresses();
    for device in net.links() {
        for a in addresses.iter().filter(|a| a.ifindex == device.ifindex()) {
            if ptr != 0 {
                if (length as i32).saturating_sub(total) < IFREQ as i32 {
                    break;
                }
                let mut req = [0; IFREQ];
                set_name(&mut req, &a.label);
                sockaddr(&mut req, a.address);
                uaccess::write(ptr.checked_add(total as u64).ok_or(VfsError::Fault)?, &req)?;
            }
            total += IFREQ as i32;
        }
    }
    uaccess::write_value(arg, &total)
}

fn class_prefix(ip: Ipv4Addr) -> Result<u8, VfsError> {
    Ok(match ip.octets()[0] {
        0 => 0,
        1..=127 => 8,
        128..=191 => 16,
        192..=223 => 24,
        224..=239 => return Err(VfsError::InvalidArgument),
        _ if ip == Ipv4Addr::BROADCAST => 0,
        _ => 32,
    })
}

fn address_ioctl(
    net: &NetNamespace,
    dev: &NetDevice,
    name: &str,
    cmd: u64,
    req: &mut [u8],
) -> Result<(), VfsError> {
    let family = u16::from_ne_bytes(req[16..18].try_into().unwrap());
    let ip = Ipv4Addr::new(req[20], req[21], req[22], req[23]);
    let list = net.addresses();
    let mut matching = list
        .iter()
        .filter(|a| a.ifindex == dev.ifindex() && a.label == name);
    let old = matching
        .clone()
        .find(|a| cmd % 2 == 1 && family == 2 && a.address == ip)
        .or_else(|| matching.next());
    let mut a = match old {
        Some(a) => a.clone(),
        None if cmd == 0x8916 => addr::IfAddr {
            ifindex: dev.ifindex(),
            address: ip,
            local: ip,
            prefixlen: 0,
            scope: 0,
            flags: addr::IFA_F_PERMANENT,
            label: String::from(name),
            broadcast: None,
        },
        None => return Err(VfsError::AddressNotAvailable),
    };
    if cmd % 2 == 1 {
        sockaddr(
            req,
            match cmd {
                0x8915 => a.address,
                0x8917 => a.local,
                0x8919 => a.broadcast.unwrap_or(Ipv4Addr::UNSPECIFIED),
                _ => Ipv4Addr::from(u32::MAX.checked_shl(32 - a.prefixlen as u32).unwrap_or(0)),
            },
        );
        return Ok(());
    }
    match cmd {
        0x8916 => {
            if old.is_some_and(|a| a.address == ip) {
                return Ok(());
            }
            let prefix = class_prefix(ip)?;
            a.address = ip;
            a.local = ip;
            a.scope = if ip.is_loopback() {
                super::fib::RT_SCOPE_HOST
            } else {
                0
            };
            a.prefixlen = if dev.flags() & dev::IFF_POINTOPOINT != 0 {
                32
            } else {
                prefix
            };
            a.broadcast = (dev.flags() & dev::IFF_BROADCAST != 0 && a.prefixlen < 31)
                .then(|| super::fib::broadcast_v4(ip, a.prefixlen));
        }
        0x8918 => {
            class_prefix(ip)?;
            a.local = ip
        }
        0x891a => a.broadcast = Some(ip),
        0x891c => {
            let mask = u32::from(ip);
            if (!mask) & (!mask).wrapping_add(1) != 0 {
                return Err(VfsError::InvalidArgument);
            }
            let prefix = mask.leading_ones() as u8;
            if dev.flags() & dev::IFF_BROADCAST != 0
                && a.broadcast == Some(super::fib::broadcast_v4(a.address, a.prefixlen))
            {
                a.broadcast = Some(super::fib::broadcast_v4(a.address, prefix));
            }
            a.prefixlen = prefix;
        }
        _ => return Err(VfsError::InvalidArgument),
    }
    if let Some(old) = old {
        net.del_v4(old.ifindex, old.address, old.prefixlen)?
    }
    if a.address.is_unspecified() {
        return Ok(());
    }
    net.add_v4(a)
}

pub(crate) fn ioctl(net: &NetNamespace, cmd: u64, arg: u64) -> Result<(), VfsError> {
    if cmd == 0x8912 {
        return ifconf(net, arg);
    }
    let mut req = [0; IFREQ];
    uaccess::read(arg, &mut req)?;
    let write = request(net, cmd, &mut req)?;
    if write {
        uaccess::write(arg, &req)?
    }
    Ok(())
}

fn request(net: &NetNamespace, cmd: u64, req: &mut [u8; IFREQ]) -> Result<bool, VfsError> {
    req[15] = 0;
    let value = u32::from_ne_bytes(req[16..20].try_into().unwrap());
    if cmd == 0x8910 {
        let dev = net.link(value).ok_or(VfsError::NoDevice)?;
        set_name(req, &dev.name());
        return Ok(true);
    }
    let setting = matches!(
        cmd,
        0x8914
            | 0x8916
            | 0x8918
            | 0x891a
            | 0x891c
            | 0x891e
            | 0x8922
            | 0x8923
            | 0x8924
            | 0x8943
            | 0x8971
    );
    if setting && !cap::ns_capable(&net.user_ns, cap::CAP_NET_ADMIN) {
        return Err(VfsError::NotPermitted);
    }
    if matches!(cmd, 0x8916 | 0x8918 | 0x891a | 0x891c) && value as u16 != 2 {
        return Err(VfsError::InvalidArgument);
    }
    let end = req[..16].iter().position(|b| *b == 0).unwrap();
    let name = String::from(core::str::from_utf8(&req[..end]).map_err(|_| VfsError::NoDevice)?);
    let _lock = dev::rtnl_lock();
    let device = net
        .named(name.split(':').next().unwrap())
        .ok_or(VfsError::NoDevice)?;
    match cmd {
        0x8913 => req[16..18].copy_from_slice(&(device.flags() as u16).to_ne_bytes()),
        0x8914 => net.change_flags(&device, value & 0xffff)?,
        0x8915..=0x891c => address_ioctl(net, &device, &name, cmd, req)?,
        0x891d => req[16..20].fill(0),
        0x891e | 0x8971 => return Err(VfsError::MessageNotSupported),
        0x8921 => req[16..20].copy_from_slice(&device.mtu().to_ne_bytes()),
        0x8922 => dev::change_mtu_locked(&device, value)?,
        0x8923 => {
            req[31] = 0;
            let n = req[16..32].iter().position(|b| *b == 0).unwrap();
            let new =
                core::str::from_utf8(&req[16..16 + n]).map_err(|_| VfsError::InvalidArgument)?;
            dev::rename_locked(&device, new)?;
        }
        0x8924 => {
            if value as u16 != device.dev_type || device.addr_len > 14 {
                return Err(VfsError::InvalidArgument);
            }
            dev::set_mac_locked(&device, &req[18..18 + device.addr_len as usize])?;
        }
        0x8927 => {
            req[16..18].copy_from_slice(&device.dev_type.to_ne_bytes());
            let hw = device.hw_addr();
            let n = hw.len().min(14);
            req[18..18 + n].copy_from_slice(&hw[..n]);
        }
        0x8929 => return Err(VfsError::InvalidArgument),
        0x8933 => req[16..20].copy_from_slice(&device.ifindex().to_ne_bytes()),
        0x8942 => {
            req[16..20].copy_from_slice(&device.tx_queue_len.load(Ordering::Acquire).to_ne_bytes())
        }
        0x8943 => {
            if value > i32::MAX as u32 {
                return Err(VfsError::InvalidArgument);
            }
            device.tx_queue_len.store(value, Ordering::Release);
        }
        0x8970 => req[16..37].fill(0),
        _ => return Err(VfsError::NotATty),
    }
    Ok(!setting || cmd == 0x8923)
}

#[cfg(feature = "boot-self-test")]
pub(crate) fn test_namespace() {
    let owner = crate::sched::ns::init_user_ns();
    let first = NetNamespace::new_isolated(owner.clone());
    let other = NetNamespace::new_isolated(owner);
    let mut req = [0u8; IFREQ];
    set_name(&mut req, "lo");
    request(&first, 0x8933, &mut req).unwrap();
    assert_eq!(&req[16..20], &1u32.to_ne_bytes());
    let lo = first.link(1).unwrap();
    assert!(!lo.is_up());
    {
        let _lock = dev::rtnl_lock();
        first.change_flags(&lo, dev::IFF_UP).unwrap();
    }
    assert!(lo.is_up());
    assert!(!other.link(1).unwrap().is_up());
    request(&first, 0x8915, &mut req).unwrap();
    assert_eq!(&req[20..24], &[127, 0, 0, 1]);
    assert!(matches!(
        request(&other, 0x8915, &mut req),
        Err(VfsError::AddressNotAvailable)
    ));
    set_name(&mut req, "eth0");
    assert!(matches!(
        request(&first, 0x8933, &mut req),
        Err(VfsError::NoDevice)
    ));
}
