/*
 *       src/device.rs
 *       Device identities, registry views and removal-safe node sessions
 *       2026/10/24 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 */
//! Registry lock -> tree locks. No device callbacks while registry lock is held.
use crate::{
    sync::SpinLock,
    user::UserAddressSpace,
    vfs::{
        DirEntry, Inode, InodeKind, Stat, VfsError,
        tree::{Attribute, Directory, Symlink},
    },
};
use alloc::{
    collections::{BTreeMap, VecDeque},
    format,
    string::String,
    sync::Arc,
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
static MANAGER: SpinLock<Option<Manager>> = SpinLock::new(None);
static INITIALIZED: AtomicBool = AtomicBool::new(false);
static NEXT: AtomicU64 = AtomicU64::new(1);
struct Manager {
    dev: Arc<Directory>,
    sys: Arc<Directory>,
    devices: Arc<Directory>,
    classes: BTreeMap<String, Arc<Directory>>,
    records: Vec<Arc<Device>>,
    events: VecDeque<Event>,
    sequence: u64,
}
#[derive(Clone)]
pub struct Event {
    pub sequence: u64,
    pub action: &'static str,
    pub path: String,
}
pub struct Device {
    pub id: u64,
    pub name: String,
    pub subsystem: String,
    pub path: String,
    pub node: Option<String>,
    pub rdev: u64,
    pub active: AtomicBool,
    properties: Vec<(String, String)>,
    pub directory: Arc<Directory>,
    backend: Option<Arc<dyn Inode>>,
    metadata: SpinLock<Stat>,
    xattrs: crate::vfs::ramfs::Xattrs,
}
struct DeviceNode {
    device: Arc<Device>,
    session: Arc<dyn Inode>,
    metadata: Arc<SpinLock<Stat>>,
}
impl DeviceNode {
    fn check(&self) -> Result<(), VfsError> {
        if self.device.active.load(Ordering::Acquire) {
            Ok(())
        } else {
            Err(VfsError::NoDevice)
        }
    }
}
impl Inode for DeviceNode {
    fn metadata(&self) -> Result<Stat, VfsError> {
        Ok(*self.metadata.lock())
    }
    fn open(&self, flags: u32) -> Result<Option<Arc<dyn Inode>>, VfsError> {
        self.check()?;
        let session = self.session.open(flags)?.unwrap_or(self.session.clone());
        Ok(Some(Arc::new(Self {
            device: self.device.clone(),
            session,
            metadata: self.metadata.clone(),
        })))
    }
    fn read_at(&self, o: u64, b: &mut [u8]) -> Result<usize, VfsError> {
        self.check()?;
        self.session.read_at(o, b)
    }
    fn write_at(&self, o: u64, b: &[u8]) -> Result<usize, VfsError> {
        self.check()?;
        self.session.write_at(o, b)
    }
    // Preserve message boundaries for devices such as /dev/fuse.
    fn write_iter(
        &self,
        offset: u64,
        from: &crate::user::uaccess::IoBuffer<'_>,
        len: usize,
    ) -> Option<Result<usize, VfsError>> {
        if let Err(e) = self.check() {
            return Some(Err(e));
        }
        self.session.write_iter(offset, from, len)
    }
    fn read_iter(
        &self,
        offset: u64,
        to: &crate::user::uaccess::IoBuffer<'_>,
        len: usize,
    ) -> Option<Result<usize, VfsError>> {
        if let Err(e) = self.check() {
            return Some(Err(e));
        }
        self.session.read_iter(offset, to, len)
    }
    fn ioctl(&self, c: u64, a: u64) -> Result<u64, VfsError> {
        self.check()?;
        self.session.ioctl(c, a)
    }
    fn poll_sources(&self, sources: &mut crate::ipc::pollwait::PollSources) {
        self.session.poll_sources(sources);
    }
    fn poll_read_generation(&self) -> u64 {
        self.session.poll_read_generation()
    }
    fn poll_write_generation(&self) -> u64 {
        self.session.poll_write_generation()
    }
    fn poll(&self) -> u32 {
        if self.check().is_err() {
            8 | 16
        } else {
            self.session.poll()
        }
    }
    fn mmap(
        &self,
        s: &mut UserAddressSpace,
        a: u64,
        l: u64,
        o: u64,
        p: u32,
    ) -> Result<(), VfsError> {
        self.check()?;
        self.session.mmap(s, a, l, o, p)
    }
    fn sync(&self) -> Result<(), VfsError> {
        self.check()?;
        self.session.sync()
    }
    fn seek(&self, offset: i64, whence: u32) -> Result<u64, VfsError> {
        self.check()?;
        self.session.seek(offset, whence)
    }
    fn set_nonblock(&self, nonblock: bool) -> Result<(), VfsError> {
        self.session.set_nonblock(nonblock)
    }
    #[cfg(feature = "sound")]
    fn sound_substream(&self) -> Option<alloc::sync::Arc<crate::sound::pcm::Substream>> {
        self.session.sound_substream()
    }
    fn console_vt(&self) -> Option<usize> {
        self.session.console_vt()
    }
    fn chmod(&self, mode: u32) -> Result<(), VfsError> {
        self.metadata.lock().mode = mode & 0o7777;
        Ok(())
    }
    fn chown(&self, uid: u32, gid: u32) -> Result<(), VfsError> {
        let mut m = self.metadata.lock();
        m.uid = uid;
        m.gid = gid;
        Ok(())
    }
    // udev gives whoever sits at the machine access by an ACL.
    fn getxattr(&self, name: &str) -> Result<Vec<u8>, VfsError> {
        self.device.xattrs.get(name)
    }
    fn setxattr(&self, name: &str, value: &[u8], flags: u32) -> Result<(), VfsError> {
        self.device.xattrs.set(name, value, flags)
    }
    fn listxattr(&self) -> Result<Vec<String>, VfsError> {
        Ok(self.device.xattrs.list())
    }
    fn removexattr(&self, name: &str) -> Result<(), VfsError> {
        self.device.xattrs.remove(name)
    }
}
fn init_empty() {
    let mut manager = MANAGER.lock();
    if manager.is_some() {
        return;
    }
    let dev = Directory::new(0o755, true);
    let sys = Directory::new(0o555, false);
    let devices = Directory::new(0o555, false);
    sys.insert("devices", devices.clone()).unwrap();
    for name in ["block", "class", "bus", "dev", "kernel", "fs"] {
        sys.insert(name, Directory::new(0o555, false)).unwrap();
    }
    // Mount points that Linux filesystems create when they register
    // (sysfs_create_mount_point): cgroup2, pstore, bpf and securityfs.
    for name in ["cgroup", "pstore", "bpf"] {
        sys.lookup("fs")
            .unwrap()
            .insert_node(name, Directory::new(0o755, false))
            .unwrap();
    }
    sys.lookup("kernel")
        .unwrap()
        .insert_node("security", Directory::new(0o755, false))
        .unwrap();
    let btf_dir = Directory::new(0o755, false);
    let _ = btf_dir.insert(
        "vmlinux",
        crate::vfs::tree::Snapshot::new(crate::vfs::tree::ino(), crate::bpf::btf::vmlinux_btf()),
    );
    sys.lookup("kernel")
        .unwrap()
        .insert_node("btf", btf_dir)
        .unwrap();
    sys.lookup("kernel")
        .unwrap()
        .insert_node(
            "uevent_seqnum",
            Attribute::new(0o444, || {
                Ok(format!(
                    "{}\n",
                    MANAGER.lock().as_ref().map(|m| m.sequence).unwrap_or(0)
                )
                .into_bytes())
            }),
        )
        .unwrap();
    sys.lookup("kernel")
        .unwrap()
        .insert_node(
            "uevents",
            Attribute::new(0o444, || {
                let mut out = String::new();
                if let Some(m) = MANAGER.lock().as_ref() {
                    for ev in &m.events {
                        out.push_str(&format!(
                            "SEQNUM={}\nACTION={}\nDEVPATH={}\n\n",
                            ev.sequence, ev.action, ev.path
                        ));
                    }
                }
                Ok(out.into_bytes())
            }),
        )
        .unwrap();
    // Graphical boot/shutdown splash (src/tty/fbcon/splash.rs). The shutdown
    // transaction writes "poweroff", "reboot" or "halt"; "off" shows text.
    sys.lookup("kernel")
        .unwrap()
        .insert_node(
            "splash",
            Attribute::writable(
                0o644,
                || Ok(format!("{}\n", crate::tty::splash_mode()).into_bytes()),
                |buf| {
                    let word = core::str::from_utf8(buf)
                        .map_err(|_| VfsError::InvalidArgument)?
                        .trim();
                    crate::tty::set_splash_mode(word)
                },
            ),
        )
        .unwrap();
    // Log panel outside the splash (text console overlay; the desktop reads
    // this to draw its own). "1" shows it, "0" hides it.
    sys.lookup("kernel")
        .unwrap()
        .insert_node(
            "log_overlay",
            Attribute::writable(
                0o644,
                || Ok(format!("{}\n", u8::from(crate::tty::log_overlay())).into_bytes()),
                |buf| {
                    let word = core::str::from_utf8(buf)
                        .map_err(|_| VfsError::InvalidArgument)?
                        .trim();
                    crate::tty::set_log_overlay(word)
                },
            ),
        )
        .unwrap();
    // The hwmon class exists even on machines without registered sensors.
    let mut classes = BTreeMap::new();
    let hwmon = Directory::new(0o555, false);
    sys.lookup("class")
        .unwrap()
        .insert_node("hwmon", hwmon.clone())
        .unwrap();
    classes.insert(String::from("hwmon"), hwmon);
    *manager = Some(Manager {
        dev,
        sys,
        devices,
        classes,
        records: Vec::new(),
        events: VecDeque::new(),
        sequence: 0,
    });
}
pub fn dev_root() -> Arc<Directory> {
    init_empty();
    MANAGER.lock().as_ref().unwrap().dev.clone()
}
pub fn sys_root() -> Arc<Directory> {
    init_empty();
    MANAGER.lock().as_ref().unwrap().sys.clone()
}
pub fn records() -> Vec<Arc<Device>> {
    init_empty();
    MANAGER.lock().as_ref().unwrap().records.clone()
}

/// /proc/devices (Linux devinfo_show). Group active device numbers by
/// registered subsystem; devpts allocates its slave minors on demand and
/// has a major even before the first pty is opened.
pub fn proc_devices() -> String {
    use core::fmt::Write;
    let devices = records();
    let mut chars = alloc::collections::BTreeSet::new();
    let mut blocks = alloc::collections::BTreeSet::new();
    chars.insert((crate::tty::pty::PTS_MAJOR, "pts"));
    for dev in &devices {
        if dev.node.is_none() || !dev.active.load(Ordering::Acquire) || dev.rdev == 0 {
            continue;
        }
        let entry = (crate::vfs::abi::major(dev.rdev), dev.subsystem.as_str());
        match dev.metadata.lock().kind {
            InodeKind::CharDevice => {
                chars.insert(entry);
            }
            InodeKind::BlockDevice => {
                blocks.insert(entry);
            }
            _ => {}
        }
    }
    let mut out = String::from("Character devices:\n");
    for (major, name) in chars {
        let _ = writeln!(out, "{major:3} {name}");
    }
    out.push_str("\nBlock devices:\n");
    for (major, name) in blocks {
        let _ = writeln!(out, "{major:3} {name}");
    }
    out
}

fn descend(root: Arc<dyn Inode>, parts: &[&str]) -> Result<Arc<dyn Inode>, VfsError> {
    let mut node = root;
    for part in parts {
        node = node.lookup(part)?;
    }
    Ok(node)
}
struct ActiveAttr {
    device: Arc<Device>,
    inner: Arc<dyn Inode>,
}
impl Inode for ActiveAttr {
    fn metadata(&self) -> Result<Stat, VfsError> {
        if !self.device.active.load(Ordering::Acquire) {
            return Err(VfsError::NoDevice);
        }
        self.inner.metadata()
    }
    fn open(&self, flags: u32) -> Result<Option<Arc<dyn Inode>>, VfsError> {
        if !self.device.active.load(Ordering::Acquire) {
            return Err(VfsError::NoDevice);
        }
        self.inner.open(flags)
    }
    fn read_at(&self, o: u64, b: &mut [u8]) -> Result<usize, VfsError> {
        if !self.device.active.load(Ordering::Acquire) {
            return Err(VfsError::NoDevice);
        }
        self.inner.read_at(o, b)
    }
    fn write_at(&self, o: u64, b: &[u8]) -> Result<usize, VfsError> {
        if !self.device.active.load(Ordering::Acquire) {
            return Err(VfsError::NoDevice);
        }
        self.inner.write_at(o, b)
    }
    fn readlink(&self) -> Result<String, VfsError> {
        if !self.device.active.load(Ordering::Acquire) {
            return Err(VfsError::NoDevice);
        }
        self.inner.readlink()
    }
    fn truncate(&self, size: u64) -> Result<(), VfsError> {
        if !self.device.active.load(Ordering::Acquire) {
            return Err(VfsError::NoDevice);
        }
        self.inner.truncate(size)
    }
    // Attribute groups (Linux `attribute_group` with a name, e.g. an input
    // device's `capabilities/` and `id/`) are subdirectories: forward lookup
    // and readdir, and keep the children tied to the device's lifetime.
    fn lookup(&self, name: &str) -> Result<Arc<dyn Inode>, VfsError> {
        if !self.device.active.load(Ordering::Acquire) {
            return Err(VfsError::NoDevice);
        }
        let inner = self.inner.lookup(name)?;
        Ok(Arc::new(ActiveAttr {
            device: self.device.clone(),
            inner,
        }))
    }
    fn readdir(&self) -> Result<Vec<DirEntry>, VfsError> {
        if !self.device.active.load(Ordering::Acquire) {
            return Err(VfsError::NoDevice);
        }
        self.inner.readdir()
    }
}

pub fn register(
    name: &str,
    subsystem: &str,
    node: Option<&str>,
    backend: Option<Arc<dyn Inode>>,
    attributes: Vec<(&str, Arc<dyn Inode>)>,
) -> Result<Arc<Device>, VfsError> {
    register_inner(
        name,
        subsystem,
        node,
        backend,
        attributes,
        None,
        None,
        Vec::new(),
    )
}

/// Like `register`, with extra `KEY=VALUE` properties for `uevent` and netlink.
pub fn register_with_uevent(
    name: &str,
    subsystem: &str,
    node: Option<&str>,
    backend: Option<Arc<dyn Inode>>,
    attributes: Vec<(&str, Arc<dyn Inode>)>,
    properties: Vec<(String, String)>,
) -> Result<Arc<Device>, VfsError> {
    register_inner(
        name, subsystem, node, backend, attributes, None, None, properties,
    )
}

/// Register a device nested below `parent` in `/sys/devices`, as udev expects
/// for class devices such as `input0/event0`.
pub fn register_child(
    parent: &Arc<Device>,
    name: &str,
    subsystem: &str,
    node: Option<&str>,
    backend: Option<Arc<dyn Inode>>,
    attributes: Vec<(&str, Arc<dyn Inode>)>,
) -> Result<Arc<Device>, VfsError> {
    register_inner(
        name,
        subsystem,
        node,
        backend,
        attributes,
        Some(parent),
        None,
        Vec::new(),
    )
}

/// Register a device nested under an intermediate sysfs directory of `parent`,
/// matching Linux layouts such as `<pci-device>/drm/card0`.
pub fn register_child_in(
    parent: &Arc<Device>,
    subdir: &str,
    name: &str,
    subsystem: &str,
    node: Option<&str>,
    backend: Option<Arc<dyn Inode>>,
    attributes: Vec<(&str, Arc<dyn Inode>)>,
) -> Result<Arc<Device>, VfsError> {
    register_inner(
        name,
        subsystem,
        node,
        backend,
        attributes,
        Some(parent),
        Some(subdir),
        Vec::new(),
    )
}

fn register_inner(
    name: &str,
    subsystem: &str,
    node: Option<&str>,
    backend: Option<Arc<dyn Inode>>,
    attributes: Vec<(&str, Arc<dyn Inode>)>,
    parent_device: Option<&Arc<Device>>,
    parent_subdir: Option<&str>,
    properties: Vec<(String, String)>,
) -> Result<Arc<Device>, VfsError> {
    init_empty();
    if name.is_empty() || name.contains('/') || name == "." || name == ".." {
        return Err(VfsError::InvalidArgument);
    }
    if parent_subdir.is_some_and(|s| s.is_empty() || s.contains('/') || s == "." || s == "..") {
        return Err(VfsError::InvalidArgument);
    }
    if node.is_some() && backend.is_none() {
        return Err(VfsError::NoDevice);
    }
    let directory = Directory::new(0o555, false);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let path = match parent_device {
        Some(parent) => match parent_subdir {
            Some(subdir) => format!("{}/{}/{}", parent.path, subdir, name),
            None => format!("{}/{}", parent.path, name),
        },
        None if subsystem == "sound" && name.starts_with("card") => {
            format!("/devices/sound/{name}")
        }
        None => format!("/devices/{}", name),
    };
    // Relative route from this device's sysfs directory back to /sys.
    let to_sys = "../".repeat(path.split('/').filter(|part| !part.is_empty()).count());
    let mut meta = if let Some(b) = &backend {
        b.metadata()?
    } else {
        Stat::simple(crate::vfs::tree::ino(), InodeKind::CharDevice, 0o600, 0)
    };
    meta.ino = crate::vfs::tree::ino();
    let device = Arc::new(Device {
        id,
        name: String::from(name),
        subsystem: String::from(subsystem),
        path: path.clone(),
        node: node.map(String::from),
        rdev: meta.rdev,
        active: AtomicBool::new(false),
        properties: properties.clone(),
        directory: directory.clone(),
        backend: backend.clone(),
        metadata: SpinLock::new(meta),
        xattrs: crate::vfs::ramfs::Xattrs::new(),
    });
    for (key, value) in attributes {
        let wrapped: Arc<dyn Inode> = Arc::new(ActiveAttr {
            device: device.clone(),
            inner: value,
        });
        directory.insert(key, wrapped)?;
    }
    let extra: String = properties
        .iter()
        .map(|(key, value)| format!("{}={}\n", key, value))
        .collect();
    let major = crate::vfs::abi::major(meta.rdev);
    let minor = crate::vfs::abi::minor(meta.rdev);
    let uevent_text = format!(
        "DEVPATH={}\nSUBSYSTEM={}\n{}{}",
        path,
        subsystem,
        node.map(|n| format!("DEVNAME={}\nMAJOR={}\nMINOR={}\n", n, major, minor))
            .unwrap_or_default(),
        extra
    );
    let pci_name = (subsystem == "pci").then(|| String::from(name));
    let uevent_attr = Attribute::writable(
        0o644,
        move || {
            if let Some(driver) = pci_name.as_deref().and_then(pci_driver) {
                return Ok(format!("{uevent_text}DRIVER={driver}\n").into_bytes());
            }
            Ok(uevent_text.as_bytes().to_vec())
        },
        move |buf| {
            let (action, properties) = synthetic_event(buf)?;
            emit_event(id, action, properties)
        },
    );
    directory.insert(
        "uevent",
        Arc::new(ActiveAttr {
            device: device.clone(),
            inner: uevent_attr,
        }),
    )?;
    if node.is_some() {
        directory.insert(
            "dev",
            Arc::new(ActiveAttr {
                device: device.clone(),
                inner: Attribute::text(format!("{}:{}\n", major, minor)),
            }),
        )?;
    }
    let mut manager = MANAGER.lock();
    let m = manager.as_mut().unwrap();
    if m.records
        .iter()
        .any(|d| d.path == path || (d.subsystem == subsystem && d.name == name))
    {
        return Err(VfsError::AlreadyExists);
    }
    let mut created_dev_dirs: Vec<(Arc<dyn Inode>, String)> = Vec::new();
    let node_parent = if let Some(node) = node {
        let parts: Vec<&str> = node.split('/').collect();
        if parts
            .iter()
            .any(|p| p.is_empty() || *p == "." || *p == "..")
        {
            return Err(VfsError::InvalidArgument);
        }
        let mut parent: Arc<dyn Inode> = m.dev.clone();
        for part in &parts[..parts.len() - 1] {
            parent = match parent.lookup(part) {
                Ok(n) => n,
                Err(VfsError::NotFound) => {
                    let dir = parent.mkdir(part, 0o755)?;
                    created_dev_dirs.push((parent.clone(), String::from(*part)));
                    dir
                }
                Err(e) => {
                    for (p, d) in created_dev_dirs.into_iter().rev() {
                        let _ = p.rmdir(&d);
                    }
                    return Err(e);
                }
            };
        }
        if parent.lookup(parts[parts.len() - 1]).is_ok() {
            for (p, d) in created_dev_dirs.into_iter().rev() {
                let _ = p.rmdir(&d);
            }
            return Err(VfsError::AlreadyExists);
        }
        Some((parent, String::from(parts[parts.len() - 1])))
    } else {
        None
    };
    if !m.classes.contains_key(subsystem) {
        let class = Directory::new(0o555, false);
        let parent = m.sys.lookup("class")?;
        parent.insert_node(subsystem, class.clone())?;
        m.classes.insert(String::from(subsystem), class);
    }
    directory.insert(
        "subsystem",
        Symlink::new(&format!(
            "{}{}/{}",
            to_sys,
            if subsystem == "pci" { "bus" } else { "class" },
            subsystem
        )),
    )?;
    if let Some(parent) = parent_device {
        if let Some(subdir) = parent_subdir {
            let container = match parent.directory.lookup(subdir) {
                Ok(container) => container,
                Err(VfsError::NotFound) => {
                    let container: Arc<dyn Inode> = Directory::new(0o555, false);
                    parent.directory.insert(subdir, container.clone())?;
                    container
                }
                Err(error) => return Err(error),
            };
            container.insert_node(name, directory.clone())?;
            // Linux: cardN/device -> the bus device above the drm category directory.
            directory.insert("device", Symlink::new("../.."))?;
        } else {
            parent.directory.insert(name, directory.clone())?;
            directory.insert("device", Symlink::new(".."))?;
        }
    } else {
        if path.starts_with("/devices/sound/") {
            if matches!(m.devices.lookup("sound"), Err(VfsError::NotFound)) {
                m.devices.insert("sound", Directory::new(0o555, false))?;
            }
            m.devices
                .lookup("sound")?
                .insert_node(name, directory.clone())?;
        } else {
            m.devices.insert(name, directory.clone())?;
        }
    }
    let class = m.classes.get(subsystem).unwrap().clone();
    class.insert(name, Symlink::new(&format!("../..{}", path)))?;
    if let Some((parent, leaf)) = node_parent {
        let wrapper: Arc<dyn Inode> = Arc::new(DeviceNode {
            device: device.clone(),
            session: backend.ok_or(VfsError::NoDevice)?,
            metadata: Arc::new(SpinLock::new(meta)),
        });
        if let Err(e) = parent.insert_node(&leaf, wrapper) {
            let _ = m.devices.remove(name);
            let _ = class.remove(name);
            for (p, d) in created_dev_dirs.into_iter().rev() {
                let _ = p.rmdir(&d);
            }
            return Err(e);
        }
    }
    if node.is_some() {
        let root = m.sys.lookup("dev")?;
        let kind = if meta.kind == InodeKind::BlockDevice {
            "block"
        } else {
            "char"
        };
        let parent = match root.lookup(kind) {
            Ok(d) => d,
            Err(_) => {
                let d = Directory::new(0o555, false);
                root.insert_node(kind, d.clone())?;
                d
            }
        };
        let key = format!("{}:{}", major, minor);
        if parent.lookup(&key).is_err() {
            parent.insert_node(&key, Symlink::new(&format!("../..{}", path)))?;
        }
    }
    // Linux /sys/block contains whole disks. Partitions live below them.
    if subsystem == "block"
        && !device
            .properties
            .iter()
            .any(|(k, v)| k == "DEVTYPE" && v == "partition")
    {
        m.sys
            .lookup("block")?
            .insert_node(name, Symlink::new(&format!("..{}", path)))?;
    }
    if subsystem == "pci" {
        let busroot = m.sys.lookup("bus")?;
        let bus = match busroot.lookup("pci") {
            Ok(d) => d,
            Err(_) => {
                let d = Directory::new(0o555, false);
                busroot.insert_node("pci", d.clone())?;
                d
            }
        };
        let devices = match bus.lookup("devices") {
            Ok(d) => d,
            Err(_) => {
                let d = Directory::new(0o555, false);
                bus.insert_node("devices", d.clone())?;
                d
            }
        };
        devices.insert_node(name, Symlink::new(&format!("../../../devices/{}", name)))?;
    }
    device.active.store(true, Ordering::Release);
    m.records.push(device.clone());
    m.sequence += 1;
    let sequence = m.sequence;
    if m.events.len() == 256 {
        m.events.pop_front();
    }
    m.events.push_back(Event {
        sequence,
        action: "add",
        path: path.clone(),
    });
    drop(manager);
    multicast(&device, "add", sequence, Vec::new());
    Ok(device)
}
pub fn unregister(id: u64) -> Result<(), VfsError> {
    let mut manager = MANAGER.lock();
    let m = manager.as_mut().ok_or(VfsError::NoDevice)?;
    let index = m
        .records
        .iter()
        .position(|d| d.id == id)
        .ok_or(VfsError::NotFound)?;
    let device = m.records.remove(index);
    device.active.store(false, Ordering::Release);
    if let Some((parent_path, _)) = device.path.rsplit_once('/')
        && let Some(parent) = m.records.iter().find(|d| d.path == parent_path)
    {
        let _ = parent.directory.remove(&device.name);
    } else {
        let parent_path = device.path.rsplit_once('/').map(|(path, _)| path);
        let parts: Vec<&str> = parent_path
            .unwrap_or("")
            .split('/')
            .filter(|part| !part.is_empty())
            .collect();
        if parent_path.is_some()
            && !parts.is_empty()
            && let Ok(parent) = descend(m.sys.clone(), &parts)
        {
            let _ = parent.remove_node(&device.name);
        } else if let Some(name) = device.path.strip_prefix("/devices/sound/") {
            let _ = m.devices.lookup("sound")?.remove_node(name);
        } else {
            let _ = m.devices.remove(&device.name);
        }
    }
    if device.node.is_some()
        && !m
            .records
            .iter()
            .any(|d| d.rdev == device.rdev && d.node.is_some())
    {
        let kind = if device.metadata.lock().kind == InodeKind::BlockDevice {
            "block"
        } else {
            "char"
        };
        if let Ok(parent) = descend(m.sys.clone(), &["dev", kind]) {
            let _ = parent.remove_node(&format!("{}:{}", device.rdev >> 8, device.rdev & 255));
        }
    }
    if device.subsystem == "block" {
        if let Ok(block) = m.sys.lookup("block") {
            let _ = block.remove_node(&device.name);
        }
    }
    if device.subsystem == "pci" {
        if let Ok(parent) = descend(m.sys.clone(), &["bus", "pci", "devices"]) {
            let _ = parent.remove_node(&device.name);
        }
    }
    if let Some(class) = m.classes.get(&device.subsystem) {
        let _ = class.remove(&device.name);
    }
    if let Some(path) = &device.node {
        let parts: Vec<&str> = path.split('/').collect();
        if let Ok(parent) = descend(m.dev.clone(), &parts[..parts.len() - 1]) {
            let leaf = parts[parts.len() - 1];
            if parent
                .lookup(leaf)
                .and_then(|n| n.metadata())
                .is_ok_and(|s| s.ino == device.metadata.lock().ino)
            {
                let _ = parent.unlink(leaf);
            }
        }
    }
    m.sequence += 1;
    let sequence = m.sequence;
    if m.events.len() == 256 {
        m.events.pop_front();
    }
    m.events.push_back(Event {
        sequence,
        action: "remove",
        path: device.path.clone(),
    });
    let backend = device.backend.clone();
    drop(manager);
    multicast(&device, "remove", sequence, Vec::new());
    if let Some(backend) = backend {
        backend.deactivate()?;
    }
    Ok(())
}
pub fn events_after(sequence: u64) -> Vec<Event> {
    MANAGER
        .lock()
        .as_ref()
        .map(|m| {
            m.events
                .iter()
                .filter(|e| e.sequence > sequence)
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}
/// Publish one devfs node (character or block device) in the device model:
/// `/dev` node, `/sys/class/<subsystem>` entry and, for disks, the block
/// queue/stat attributes.
fn publish_legacy(name: &str, kind: InodeKind, backend: Arc<dyn Inode>) {
    let subsystem = if kind == InodeKind::BlockDevice {
        "block"
    } else if matches!(
        name,
        "null" | "zero" | "full" | "random" | "urandom" | "kmsg"
    ) {
        "mem"
    } else if name == "rtc0" || name == "autofs" {
        "misc"
    } else {
        "tty"
    };
    let mut attrs: Vec<(&str, Arc<dyn Inode>)> = Vec::new();
    let mut parent = None;
    let mut properties = Vec::new();
    if let Some((id, b)) = crate::block::find_device(name) {
        let info = b.info();
        attrs.push((
            "removable",
            Attribute::text(format!("{}\n", u8::from(info.removable))),
        ));
        attrs.push(("device_model", Attribute::text(format!("{}\n", info.model))));
        attrs.push((
            "size",
            Attribute::text(format!("{}\n", b.info().capacity_bytes() / 512)),
        ));
        attrs.push((
            "ro",
            Attribute::text(format!("{}\n", u8::from(b.info().read_only))),
        ));
        attrs.push((
            "stat",
            Attribute::new(0o444, move || {
                let s = crate::block::accounting::stats(id);
                Ok(format!(
                    "{} 0 {} {} {} 0 {} {} {} {} {}\n",
                    s.reads,
                    s.read_sectors,
                    s.read_us / 1000,
                    s.writes,
                    s.write_sectors,
                    s.write_us / 1000,
                    s.inflight,
                    s.busy_us / 1000,
                    s.weighted_us / 1000
                )
                .into_bytes())
            }),
        ));
        if name == "zram0" {
            attrs.push((
                "mm_stat",
                Attribute::new(0o444, || {
                    Ok(crate::block::zram::zram0()
                        .ok_or(VfsError::NoDevice)?
                        .mm_stat_string()
                        .into_bytes())
                }),
            ));
        }
        // Linux add_disk publishes the queue on the whole disk. A
        // partition lives below it and shares that queue, even for
        // digit-ending disk names such as nvme0n1.
        if let Some((disk, number)) = b.partition() {
            parent = records()
                .into_iter()
                .find(|d| d.subsystem == "block" && d.name == disk);
            attrs.push(("partition", Attribute::text(format!("{number}\n"))));
            properties.push((String::from("DEVTYPE"), String::from("partition")));
            properties.push((String::from("PARTN"), format!("{number}")));
        } else {
            let queue = Directory::new(0o555, false);
            queue
                .insert(
                    "logical_block_size",
                    Attribute::text(format!("{}\n", b.info().block_size)),
                )
                .expect("new block queue");
            attrs.push(("queue", queue));
            attrs.push(("slaves", Directory::new(0o555, false)));
            attrs.push(("holders", Directory::new(0o555, false)));
            properties.push((String::from("DEVTYPE"), String::from("disk")));
        }
    }
    if name == "console" {
        attrs.push((
            "active",
            Attribute::new(0o444, || {
                let text = if crate::tty::status().framebuffer {
                    "tty0 ttyS0\n"
                } else {
                    "ttyS0\n"
                };
                Ok(String::from(text).into_bytes())
            }),
        ));
    }
    if name == "tty0" {
        attrs.push((
            "active",
            Attribute::new(0o444, || {
                Ok(format!("tty{}\n", crate::tty::status().active_vt).into_bytes())
            }),
        ));
    }
    if let Err(error) = register_inner(
        name,
        subsystem,
        Some(name),
        Some(backend),
        attrs,
        parent.as_ref(),
        None,
        properties,
    ) {
        crate::kwarn!("devtmpfs: failed to publish {name}: {error:?}");
    }
}

/// Publish a block device registered after boot (hot-plugged disks and their
/// partitions). Before `init` the boot-time scan picks it up instead.
pub fn publish_block(name: &str) {
    if !INITIALIZED.load(Ordering::Acquire) {
        return;
    }
    use crate::vfs::FileSystem;
    let legacy = crate::vfs::devfs::DevFs::new().root_inode();
    if let Ok(backend) = legacy.lookup(name) {
        publish_legacy(name, InodeKind::BlockDevice, backend);
    }
}

/// Remove a device published under `name` (and its uevent "remove").
pub fn unpublish(name: &str) {
    let id = MANAGER
        .lock()
        .as_ref()
        .and_then(|m| m.records.iter().find(|d| d.name == name).map(|d| d.id));
    if let Some(id) = id {
        let _ = unregister(id);
    }
}

pub fn init() {
    crate::vfs::devfs::devkmsg_setup_cmdline();
    init_empty();
    if INITIALIZED.swap(true, Ordering::AcqRel) {
        return;
    }
    use crate::vfs::FileSystem;
    let legacy = crate::vfs::devfs::DevFs::new().root_inode();
    for entry in legacy.readdir().unwrap_or_default() {
        if entry.name == "." || entry.name == ".." {
            continue;
        }
        if let Ok(backend) = legacy.lookup(&entry.name) {
            if entry.kind == InodeKind::Directory {
                // Register devices below /dev/net individually so that the
                // parent remains a directory, not a device wrapper.
                if entry.name == "net"
                    && let Ok(tun) = backend.lookup("tun")
                {
                    if let Err(error) =
                        register("tun", "misc", Some("net/tun"), Some(tun), Vec::new())
                    {
                        crate::kwarn!("devtmpfs: failed to publish net/tun: {error:?}");
                    }
                }
                continue;
            }
            publish_legacy(&entry.name, entry.kind, backend);
        }
    }
    for pci in crate::pci::devices() {
        let name = format!("{}", pci.address);
        let address = pci.address;
        let config_attr = Attribute::new(0o444, move || {
            let config = crate::pci::config_for(address).map_err(|_| VfsError::IoError)?;
            let mut bytes = alloc::vec![0u8; 256];
            for (offset, byte) in bytes.iter_mut().enumerate() {
                *byte = config
                    .read_u8(offset as u16)
                    .map_err(|_| VfsError::IoError)?;
            }
            Ok(bytes)
        });
        let mut resource_text = String::new();
        for (start, end, flags) in pci.resources() {
            resource_text.push_str(&format!("0x{start:016x} 0x{end:016x} 0x{flags:016x}\n"));
        }
        let is_display = pci.class == 0x03;
        let boot_display = crate::boot::framebuffer()
            .and_then(|fb| (fb.address() as u64).checked_sub(crate::mm::pmm::hhdm()))
            .is_some_and(|addr| {
                pci.resources()
                    .any(|(start, end, flags)| flags & 0x200 != 0 && (start..=end).contains(&addr))
            });
        let subsystem_vendor = pci.subsystem_vendor_id.unwrap_or_default();
        let subsystem_device = pci.subsystem_device_id.unwrap_or_default();
        let irq = if pci.interrupt_pin == 0 {
            0
        } else if matches!(pci.interrupt_line, 0 | 255) {
            crate::pci::resolve_irq(pci).map_or(0, |route| route.irq)
        } else {
            u32::from(pci.interrupt_line)
        };
        // Linux drivers/pci/pci-sysfs.c modalias_show().
        let modalias = format!(
            "pci:v{:08X}d{:08X}sv{:08X}sd{:08X}bc{:02X}sc{:02X}i{:02X}",
            pci.vendor_id,
            pci.device_id,
            subsystem_vendor,
            subsystem_device,
            pci.class,
            pci.subclass,
            pci.programming_interface
        );
        // Linux pci_uevent().
        let properties = alloc::vec![
            (
                String::from("PCI_CLASS"),
                format!(
                    "{:X}",
                    (u32::from(pci.class) << 16)
                        | (u32::from(pci.subclass) << 8)
                        | u32::from(pci.programming_interface)
                ),
            ),
            (
                String::from("PCI_ID"),
                format!("{:04X}:{:04X}", pci.vendor_id, pci.device_id),
            ),
            (
                String::from("PCI_SUBSYS_ID"),
                format!("{:04X}:{:04X}", subsystem_vendor, subsystem_device),
            ),
            (String::from("PCI_SLOT_NAME"), name.clone()),
            (String::from("MODALIAS"), modalias.clone()),
        ];
        let mut attrs: Vec<(&str, Arc<dyn Inode>)> = alloc::vec![
            ("config", config_attr),
            ("resource", Attribute::text(resource_text)),
            (
                "irq",
                Attribute::new(0o444, move || {
                    let key = format!("{address}");
                    let current = PCI_IRQS.lock().get(&key).copied().unwrap_or(irq);
                    Ok(format!("{current}\n").into_bytes())
                })
            ),
            (
                "subsystem_vendor",
                Attribute::text(format!("0x{:04x}\n", subsystem_vendor))
            ),
            (
                "subsystem_device",
                Attribute::text(format!("0x{:04x}\n", subsystem_device))
            ),
            ("modalias", Attribute::text(format!("{modalias}\n"))),
            (
                "vendor",
                Attribute::text(format!("0x{:04x}\n", pci.vendor_id))
            ),
            (
                "device",
                Attribute::text(format!("0x{:04x}\n", pci.device_id))
            ),
            (
                "class",
                Attribute::text(format!(
                    "0x{:02x}{:02x}{:02x}\n",
                    pci.class, pci.subclass, pci.programming_interface
                ))
            ),
            (
                "revision",
                Attribute::text(format!("0x{:02x}\n", pci.revision))
            )
        ];
        if is_display {
            attrs.push((
                "boot_vga",
                Attribute::text(format!("{}\n", u8::from(boot_display))),
            ));
        }
        if register_with_uevent(&name, "pci", None, None, attrs, properties).is_ok()
            && let Some(driver) = pci_driver(&name)
        {
            pci_links(&name, &driver, true);
        }
    }
    publish_acpi_sysfs();
    let dev = dev_root();
    for (name, target) in [
        ("fd", "/proc/self/fd"),
        ("stdin", "/proc/self/fd/0"),
        ("stdout", "/proc/self/fd/1"),
        ("stderr", "/proc/self/fd/2"),
    ] {
        let _ = dev.insert_node(name, Symlink::new(target));
    }
}

fn publish_acpi_sysfs() {
    let sys = sys_root();
    if let Ok(class_dir) = sys.lookup("class") {
        let ps_dir = Directory::new(0o555, false);
        for ps in crate::hardware::acpi::power::power_supply_entries() {
            let entry = Directory::new(0o555, false);
            for key in [
                "type",
                "present",
                "online",
                "capacity",
                "status",
                "voltage_now",
            ] {
                if ps.kind == "Mains" && !matches!(key, "type" | "online") {
                    continue;
                }
                if (key == "online" && ps.online.is_none())
                    || (key == "capacity" && ps.capacity.is_none())
                    || (key == "voltage_now" && ps.voltage_uv.is_none())
                {
                    continue;
                }
                let name = ps.name.clone();
                let _ = entry.insert(
                    key,
                    Attribute::new(0o444, move || {
                        let ps = crate::hardware::acpi::power::power_supply_entries()
                            .into_iter()
                            .find(|p| p.name == name)
                            .ok_or(VfsError::NoDevice)?;
                        let value = match key {
                            "type" => String::from(ps.kind),
                            "present" => format!("{}", u8::from(ps.present)),
                            "online" => {
                                format!("{}", u8::from(ps.online.ok_or(VfsError::IoError)?))
                            }
                            "capacity" => format!("{}", ps.capacity.ok_or(VfsError::IoError)?),
                            "status" => String::from(ps.status),
                            _ => format!("{}", ps.voltage_uv.ok_or(VfsError::IoError)?),
                        };
                        Ok(format!("{value}\n").into_bytes())
                    }),
                );
            }
            let _ = ps_dir.insert(&ps.name, entry);
        }
        let _ = class_dir.insert_node("power_supply", ps_dir);
        let bl_dir = Directory::new(0o555, false);
        for bl in crate::hardware::acpi::power::backlight_entries() {
            let entry = Directory::new(0o555, false);
            for key in ["actual_brightness", "brightness", "max_brightness"] {
                if (key == "actual_brightness" && bl.actual_brightness.is_none())
                    || (key == "brightness" && bl.brightness.is_none())
                {
                    continue;
                }
                let name = bl.name.clone();
                let _ = entry.insert(
                    key,
                    Attribute::new(0o444, move || {
                        let bl = crate::hardware::acpi::power::backlight_entries()
                            .into_iter()
                            .find(|b| b.name == name)
                            .ok_or(VfsError::NoDevice)?;
                        let value = match key {
                            "actual_brightness" => bl.actual_brightness,
                            "brightness" => bl.brightness,
                            _ => Some(bl.max_brightness),
                        }
                        .ok_or(VfsError::IoError)?;
                        Ok(format!("{value}\n").into_bytes())
                    }),
                );
            }
            let _ = bl_dir.insert(&bl.name, entry);
        }
        let _ = class_dir.insert_node("backlight", bl_dir);
    }
    let cpu_root = Directory::new(0o555, false);
    let _ = cpu_root.insert(
        "online",
        Attribute::new(0o444, || {
            use core::fmt::Write;

            // Read the SMP state on open, since sysfs is populated before AP startup.
            let mut list = String::new();
            let mut cpu = 0;
            let count = crate::boot::cpu_count();
            while cpu < count {
                if !crate::smp::online(cpu) {
                    cpu += 1;
                    continue;
                }
                let first = cpu;
                cpu += 1;
                while cpu < count && crate::smp::online(cpu) {
                    cpu += 1;
                }
                if !list.is_empty() {
                    list.push(',');
                }
                let _ = write!(list, "{first}");
                if cpu - first > 1 {
                    let _ = write!(list, "-{}", cpu - 1);
                }
            }
            list.push('\n');
            Ok(list.into_bytes())
        }),
    );
    let system_dir = Directory::new(0o555, false);
    let cpufreq_dir = Directory::new(0o555, false);
    let cf = crate::hardware::acpi::power::cpufreq_sysfs();
    for (key, available) in [
        ("scaling_cur_freq", cf.scaling_cur_freq != 0),
        ("cpuinfo_min_freq", cf.cpuinfo_min_freq != 0),
        ("cpuinfo_max_freq", cf.cpuinfo_max_freq != 0),
    ] {
        if !available {
            continue;
        }
        let _ = cpufreq_dir.insert(
            key,
            Attribute::new(0o444, move || {
                let cf = crate::hardware::acpi::power::cpufreq_sysfs();
                let value = match key {
                    "scaling_cur_freq" => cf.scaling_cur_freq,
                    "cpuinfo_min_freq" => cf.cpuinfo_min_freq,
                    _ => cf.cpuinfo_max_freq,
                };
                if value == 0 {
                    return Err(VfsError::IoError);
                }
                Ok(format!("{value}\n").into_bytes())
            }),
        );
    }
    let _ = cpu_root.insert("cpufreq", cpufreq_dir);
    let _ = system_dir.insert("cpu", cpu_root);
    let devices_dir = sys.lookup("devices").ok();
    if let Some(d) = devices_dir {
        let _ = d.insert_node("system", system_dir);
    }
}

pub fn alias(rdev: u64, kind: InodeKind, mode: u32) -> Result<Arc<dyn Inode>, VfsError> {
    let device = records()
        .into_iter()
        .find(|d| {
            d.rdev == rdev
                && d.node.is_some()
                && d.metadata.lock().kind == kind
                && d.active.load(Ordering::Acquire)
        })
        .ok_or(VfsError::NoDevice)?;
    let backend = device.backend.clone().ok_or(VfsError::NoDevice)?;
    let mut stat = backend.metadata()?;
    stat.ino = crate::vfs::tree::ino();
    stat.mode = mode & 0o7777;
    Ok(Arc::new(DeviceNode {
        device,
        session: backend,
        metadata: Arc::new(SpinLock::new(stat)),
    }))
}

pub fn trigger_event(id: u64, action: &'static str) -> Result<(), VfsError> {
    emit_event(id, action, Vec::new())
}

type EventProperties = Vec<(String, String)>;

// Linux lib/kobject_uevent.c: one optional terminator, literal space
// separators and an optional UUID followed by alphanumeric KEY=VALUE pairs.
fn synthetic_event(buf: &[u8]) -> Result<(&'static str, EventProperties), VfsError> {
    const ACTIONS: [&str; 8] = [
        "add", "remove", "change", "move", "online", "offline", "bind", "unbind",
    ];
    let invalid = VfsError::InvalidArgument;
    let text = core::str::from_utf8(buf).map_err(|_| invalid)?;
    let mut fields = text.strip_suffix(['\n', '\0']).unwrap_or(text).split(' ');
    let name = fields.next().ok_or(invalid)?;
    let action = ACTIONS
        .into_iter()
        .find(|&action| action == name)
        .ok_or(invalid)?;
    let uuid = match fields.next() {
        None => "0",
        Some(id)
            if id.len() == 36
                && id.bytes().enumerate().all(|(i, b)| {
                    if matches!(i, 8 | 13 | 18 | 23) {
                        b == b'-'
                    } else {
                        b.is_ascii_hexdigit()
                    }
                }) =>
        {
            id
        }
        _ => return Err(invalid),
    };
    let mut env = Vec::new();
    env.push((String::from("SYNTH_UUID"), String::from(uuid)));
    let mut size = "SYNTH_UUID=".len() + uuid.len() + 1;
    let word = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_alphanumeric());
    for field in fields {
        let (key, value) = field.split_once('=').ok_or(invalid)?;
        size += "SYNTH_ARG_".len() + field.len() + 1;
        if !word(key) || !word(value) || size > 2048 || env.len() >= 64 {
            return Err(invalid);
        }
        env.push((format!("SYNTH_ARG_{key}"), String::from(value)));
    }
    Ok((action, env))
}

fn multicast(device: &Device, action: &str, sequence: u64, extra: EventProperties) {
    let mut env = device.properties.clone();
    if device.subsystem == "pci"
        && let Some(driver) = pci_driver(&device.name)
    {
        env.push((String::from("DRIVER"), driver));
    }
    env.push((String::from("SUBSYSTEM"), device.subsystem.clone()));
    env.push((String::from("SEQNUM"), format!("{sequence}")));
    if let Some(node) = &device.node {
        env.push((String::from("DEVNAME"), node.clone()));
        env.push((
            String::from("MAJOR"),
            format!("{}", crate::vfs::abi::major(device.rdev)),
        ));
        env.push((
            String::from("MINOR"),
            format!("{}", crate::vfs::abi::minor(device.rdev)),
        ));
    }
    env.extend(extra);
    crate::ipc::netlink::broadcast_uevent(action, &device.path, &env);
}

fn emit_event(id: u64, action: &'static str, extra: EventProperties) -> Result<(), VfsError> {
    let mut manager = MANAGER.lock();
    let m = manager.as_mut().ok_or(VfsError::NoDevice)?;
    let device = m
        .records
        .iter()
        .find(|d| d.id == id && d.active.load(Ordering::Acquire))
        .cloned()
        .ok_or(VfsError::NotFound)?;
    let path = device.path.clone();
    m.sequence += 1;
    let sequence = m.sequence;
    if m.events.len() == 256 {
        m.events.pop_front();
    }
    m.events.push_back(Event {
        sequence,
        action,
        path,
    });
    drop(manager);
    multicast(&device, action, sequence, extra);
    Ok(())
}

pub fn change(id: u64) -> Result<(), VfsError> {
    trigger_event(id, "change")
}

pub(crate) fn change_with_property(id: u64, key: &str, value: &str) -> Result<(), VfsError> {
    emit_event(
        id,
        "change",
        alloc::vec![(String::from(key), String::from(value))],
    )
}

static PCI_IRQS: SpinLock<BTreeMap<String, u32>> = SpinLock::new(BTreeMap::new());
pub(crate) fn pci_irq(address: crate::pci::Address, irq: Option<u32>) {
    let key = format!("{address}");
    let mut irqs = PCI_IRQS.lock();
    if let Some(n) = irq {
        irqs.insert(key, n);
    } else {
        irqs.remove(&key);
    }
}
static PCI_DRIVERS: SpinLock<BTreeMap<String, String>> = SpinLock::new(BTreeMap::new());

fn pci_driver(name: &str) -> Option<String> {
    PCI_DRIVERS.lock().get(name).cloned()
}

/// Early block probes precede sysfs publication. Later probes update both
/// links in the existing tree, without replacing the device or its children.
pub fn pci_bind(address: crate::pci::Address, driver: &str) {
    let name = format!("{address}");
    {
        let mut drivers = PCI_DRIVERS.lock();
        if drivers.contains_key(&name) {
            return;
        }
        drivers.insert(name.clone(), String::from(driver));
    }
    if INITIALIZED.load(Ordering::Acquire) {
        pci_links(&name, driver, true);
    }
}

#[cfg(feature = "modules")]
pub fn pci_unbind(address: crate::pci::Address) {
    let name = format!("{address}");
    let driver = PCI_DRIVERS.lock().remove(&name);
    if let Some(driver) = driver {
        pci_links(&name, &driver, false);
    }
}

fn pci_links(name: &str, driver: &str, bind: bool) {
    let sys = sys_root();
    let Ok(node) = descend(sys.clone(), &["devices", name]) else {
        return;
    };
    let Ok(bus) = descend(sys, &["bus", "pci"]) else {
        return;
    };
    let mkdir = |dir: Arc<dyn Inode>, key: &str| {
        if dir.lookup(key).is_err() {
            let _ = dir.insert_node(key, Directory::new(0o555, false));
        }
        dir.lookup(key)
    };
    let Ok(dir) = mkdir(bus, "drivers").and_then(|d| mkdir(d, driver)) else {
        return;
    };
    if bind {
        let _ = node.insert_node(
            "driver",
            Symlink::new(&format!("../../bus/pci/drivers/{driver}")),
        );
        let _ = dir.insert_node(name, Symlink::new(&format!("../../../../devices/{name}")));
    } else {
        let _ = node.remove_node("driver");
        let _ = dir.remove_node(name);
    }
}
