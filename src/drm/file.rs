/*
 *
 *       src/drm/file.rs
 *       /dev/dri/cardN nodes, per-open DRM files and ioctl dispatch
 *
 *       2026/11/15 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Linux `drm_file` semantics: the first opener becomes master; modeset
//! ioctls require master; GEM handles, framebuffers, blobs and events are
//! per file and released on close; when the last file closes (`lastclose`)
//! the display is switched off and given back to the console.
//!
//! Render nodes (renderD128+N) serve GPU clients: they never become master
//! and may not use modeset or dumb-buffer ioctls. PRIME exports GEM objects
//! as dma-buf fds; driver-specific ioctls go to the driver's per-file state.

use super::{
    Device, DriverFile, GemBacking, GemObject, gem,
    ioctl::{self, Ioctl},
    kms::{self, Caller},
    syncobj,
};
use crate::{
    sched::WaitQueue,
    sync::{Guard, SpinLock},
    user::UserAddressSpace,
    vfs::{Inode, InodeKind, Stat, VfsError, abi},
};
use alloc::{
    collections::VecDeque,
    format,
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const DRM_MAJOR: u64 = 226;
/// Events a file may have queued before new ones are dropped (Linux limits
/// event space to 4 KiB per file).
const MAX_EVENTS: usize = 256;
/// Render node minors start here (renderD128).
const RENDER_MINOR: u64 = 128;
/// Enabled by the `drmtrace` kernel command line: log every DRM ioctl.
static TRACE: AtomicBool = AtomicBool::new(false);

pub(crate) fn init_trace() {
    let on = crate::boot::cmdline()
        .split_ascii_whitespace()
        .any(|w| w == "drmtrace");
    TRACE.store(on, Ordering::Relaxed);
}

fn node_minor(device: &Device, render: bool) -> u64 {
    device.minor as u64 + if render { RENDER_MINOR } else { 0 }
}

struct Node {
    device: Weak<Device>,
    render: bool,
}

impl Inode for Node {
    fn metadata(&self) -> Result<Stat, VfsError> {
        let device = self.device.upgrade().ok_or(VfsError::NoDevice)?;
        let minor = node_minor(&device, self.render);
        let mode = if self.render { 0o666 } else { 0o660 };
        let mut stat = Stat::simple(0x900000 + minor, InodeKind::CharDevice, mode, 0);
        stat.rdev = (DRM_MAJOR << 8) | minor;
        Ok(stat)
    }

    fn open(&self, flags: u32) -> Result<Option<Arc<dyn Inode>>, VfsError> {
        let device = self.device.upgrade().ok_or(VfsError::NoDevice)?;
        if device.gone.load(Ordering::Acquire) {
            return Err(VfsError::NoDevice);
        }
        let id = device.next_file.fetch_add(1, Ordering::Relaxed);
        // Linux: the first client of a primary node becomes master.
        if !self.render {
            let _ = device
                .master
                .compare_exchange(0, id, Ordering::AcqRel, Ordering::Acquire);
        }
        let file = Arc::new(File {
            device: device.clone(),
            id,
            render: self.render,
            lessee_id: None,
            handles: SpinLock::new(gem::Handles::new()),
            syncobjs: SpinLock::new(syncobj::Table::new()),
            events: SpinLock::new(VecDeque::new()),
            queued: AtomicU64::new(0),
            wait: WaitQueue::new(),
            atomic: AtomicBool::new(false),
            universal_planes: AtomicBool::new(false),
            nonblock: AtomicBool::new(flags & abi::O_NONBLOCK != 0),
            driver: SpinLock::new(None),
        });
        {
            let mut files = device.files.lock();
            files.retain(|f| f.strong_count() != 0);
            files.push(Arc::downgrade(&file));
        }
        let private = device.driver.open(&file)?;
        *file.driver.lock() = private;
        Ok(Some(file))
    }
}

/// Publish /dev/dri/cardN and the connector entries under /sys/class/drm.
pub(crate) fn publish(device: &Arc<Device>) -> Result<(), VfsError> {
    use crate::{
        device::register,
        vfs::tree::{Attribute, Symlink},
    };
    let config = &device.config;
    let name = format!("card{}", device.minor);
    let bus_parent = config.parent.as_ref().and_then(|parent| {
        crate::device::records()
            .into_iter()
            .find(|device| device.subsystem == "pci" && device.name == *parent)
    });
    let mut ids = Vec::new();
    // Keep what was registered so a failure can be unwound by the caller.
    let record = |ids: &mut Vec<u64>, id: u64| {
        ids.push(id);
        *device.nodes.lock() = ids.clone();
    };
    let mut nodes = vec![(name.clone(), false)];
    if config.render {
        nodes.push((format!("renderD{}", node_minor(device, true)), true));
    }
    let mut primary = None;
    for (node_name, render) in nodes {
        let node: Arc<dyn Inode> = Arc::new(Node {
            device: Arc::downgrade(device),
            render,
        });
        let attributes = config
            .attributes
            .iter()
            .map(|(key, value)| (*key, Attribute::text(value.clone()) as Arc<dyn Inode>))
            .collect();
        let entry = if let Some(parent) = &bus_parent {
            crate::device::register_child_in(
                parent,
                "drm",
                &node_name,
                "drm",
                Some(&format!("dri/{}", node_name)),
                Some(node),
                attributes,
            )?
        } else {
            let entry = register(
                &node_name,
                "drm",
                Some(&format!("dri/{}", node_name)),
                Some(node),
                attributes,
            )?;
            if let Some(parent) = &config.parent {
                // Fallback when the bus device was not published.
                entry
                    .directory
                    .insert("device", Symlink::new(&format!("../{}", parent)))?;
            }
            entry
        };
        record(&mut ids, entry.id);
        if !render {
            primary = Some(entry.clone());
        }
    }
    for (pipe, info) in device.config.pipes.iter().enumerate() {
        let kind = match info.connector_type as u32 {
            1 => "VGA",
            3 => "DVI-D",
            10 => "DP",
            11 => "HDMI-A",
            14 => "eDP",
            15 => "Virtual",
            _ => "Unknown",
        };
        let weak = Arc::downgrade(device);
        let power = weak.clone();
        let modes = weak.clone();
        let status = weak.clone();
        let edid = weak.clone();
        let mut attributes: Vec<(&str, Arc<dyn Inode>)> = vec![
            (
                "status",
                Attribute::new(0o444, move || {
                    let dev = status.upgrade().ok_or(VfsError::NoDevice)?;
                    Ok(if dev.kms.lock().display(pipe).connected {
                        b"connected\n".to_vec()
                    } else {
                        b"disconnected\n".to_vec()
                    })
                }),
            ),
            (
                "enabled",
                Attribute::new(0o444, move || {
                    let on = weak.upgrade().is_some_and(|d| d.kms.lock().active(pipe));
                    Ok(if on {
                        b"enabled\n".to_vec()
                    } else {
                        b"disabled\n".to_vec()
                    })
                }),
            ),
            (
                "modes",
                Attribute::new(0o444, move || {
                    let dev = modes.upgrade().ok_or(VfsError::NoDevice)?;
                    let info = dev.kms.lock().display(pipe);
                    let mut bytes = Vec::new();
                    for mode in &info.modes {
                        bytes.extend_from_slice(mode.name().as_bytes());
                        bytes.push(b'\n');
                    }
                    Ok(bytes)
                }),
            ),
            (
                "dpms",
                Attribute::new(0o444, move || {
                    let dev = power.upgrade().ok_or(VfsError::NoDevice)?;
                    let dpms = dev.kms.lock().dpms(pipe);
                    Ok(["On\n", "Standby\n", "Suspend\n", "Off\n"][dpms as usize]
                        .as_bytes()
                        .to_vec())
                }),
            ),
        ];
        attributes.push((
            "edid",
            Attribute::new(0o444, move || {
                let dev = edid.upgrade().ok_or(VfsError::NoDevice)?;
                let blob = dev.kms.lock().edid(pipe);
                Ok(blob.map_or_else(Vec::new, |b| b.data.clone()))
            }),
        ));
        let connector = crate::device::register_child(
            primary.as_ref().ok_or(VfsError::NoDevice)?,
            &format!("{}-{}-{}", name, kind, pipe + 1),
            "drm",
            None,
            None,
            attributes,
        )?;
        record(&mut ids, connector.id);
    }
    Ok(())
}

/// An active KMS resource lease created via `DRM_IOCTL_MODE_CREATE_LEASE`.
pub(crate) struct LeaseEntry {
    pub id: u32,
    pub lessor: u64,
    pub objects: Vec<u32>,
    pub revoked: bool,
}

pub struct File {
    device: Arc<Device>,
    id: u64,
    render: bool,
    lessee_id: Option<u32>,
    handles: SpinLock<gem::Handles>,
    syncobjs: SpinLock<syncobj::Table>,
    events: SpinLock<VecDeque<Vec<u8>>>,
    /// Events queued ever.
    queued: AtomicU64,
    wait: WaitQueue,
    atomic: AtomicBool,
    universal_planes: AtomicBool,
    nonblock: AtomicBool,
    driver: SpinLock<Option<Arc<dyn DriverFile>>>,
}

/// Queue an event for `file` and wake its readers and pollers.
pub fn deliver(device: &Device, file: u64, event: &[u8]) {
    let target = device
        .files
        .lock()
        .iter()
        .filter_map(Weak::upgrade)
        .find(|f| f.id == file);
    if let Some(target) = target {
        {
            let mut events = target.events.lock();
            if events.len() >= MAX_EVENTS {
                return;
            }
            events.push_back(event.to_vec());
            target.queued.fetch_add(1, Ordering::AcqRel);
        }
        target.wait.wake_all();
        crate::ipc::wake_object(Arc::as_ptr(&target));
    }
}

/// Wake every reader (device removal).
pub(crate) fn wake_all(device: &Device) {
    for file in device.files.lock().iter().filter_map(Weak::upgrade) {
        file.wait.wake_all();
        crate::ipc::wake_object(Arc::as_ptr(&file));
    }
}

/// A dma-buf: a GEM object shared through PRIME.
pub struct DmaBuf {
    object: Arc<GemObject>,
}

impl Inode for DmaBuf {
    fn metadata(&self) -> Result<Stat, VfsError> {
        Ok(Stat::simple(
            0x9100_0000 + self.object.id,
            InodeKind::Regular,
            0o600,
            self.object.size,
        ))
    }

    fn mmap(
        &self,
        space: &mut UserAddressSpace,
        address: u64,
        length: u64,
        offset: u64,
        prot: u32,
    ) -> Result<(), VfsError> {
        self.object.map_user(space, address, length, offset, prot)
    }

    fn poll(&self) -> u32 {
        self.object.backing.poll()
    }
}

impl File {
    // ---- interface for drivers ------------------------------------------------

    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn device(&self) -> &Arc<Device> {
        &self.device
    }

    pub fn is_render(&self) -> bool {
        self.render
    }

    /// The object named by `handle`.
    pub fn object(&self, handle: u32) -> Result<Arc<GemObject>, VfsError> {
        self.handles.lock().get(handle)
    }

    /// Wrap driver storage in a GEM object visible to this file; returns
    /// the new handle and the object.
    pub fn add_object(
        &self,
        backing: Arc<dyn GemBacking>,
    ) -> Result<(u32, Arc<GemObject>), VfsError> {
        let object = GemObject::new(backing);
        let handle = self.insert_object(object.clone())?;
        Ok((handle, object))
    }

    pub(super) fn remove_handle(&self, handle: u32) -> Result<(), VfsError> {
        self.handles.lock().remove(handle)
    }

    pub(super) fn insert_object(&self, object: Arc<GemObject>) -> Result<u32, VfsError> {
        let mut handles = self.handles.lock();
        if handles.len() >= 4096 {
            return Err(VfsError::NoSpace);
        }
        self.device.gem.insert(&object);
        Ok(handles.insert(object))
    }

    pub fn syncobjs(&self) -> Guard<'_, syncobj::Table> {
        self.syncobjs.lock()
    }

    /// Queue a driver event (any `struct drm_event` length).
    pub fn event(&self, bytes: &[u8]) -> Result<(), VfsError> {
        {
            let mut events = self.events.lock();
            if events.len() >= MAX_EVENTS {
                return Err(VfsError::NoSpace);
            }
            events.push_back(bytes.to_vec());
            self.queued.fetch_add(1, Ordering::AcqRel);
        }
        self.wait.wake_all();
        crate::ipc::wake_object(self as *const Self);
        Ok(())
    }

    pub fn pending_events(&self) -> usize {
        self.events.lock().len()
    }

    fn driver_file(&self) -> Option<Arc<dyn DriverFile>> {
        self.driver.lock().clone()
    }

    // ---- core ioctls ---------------------------------------------------------

    fn is_master(&self) -> bool {
        let master = self.device.master.load(Ordering::Acquire);
        if master == self.id {
            return true;
        }
        if let Some(lessee_id) = self.lessee_id {
            let leases = self.device.leases.lock();
            return leases
                .iter()
                .any(|l| l.id == lessee_id && !l.revoked && l.lessor == master);
        }
        false
    }

    fn create_lease(&self, arg: &mut Ioctl) -> Result<(), VfsError> {
        let object_ptr = arg.u64(0);
        let object_count = arg.u32(8) as usize;
        let flags = arg.u32(12);
        if flags & !(abi::O_CLOEXEC | abi::O_NONBLOCK) != 0 || object_count > 1024 {
            return Err(VfsError::InvalidArgument);
        }
        let objects = if object_count == 0 {
            Vec::new()
        } else {
            ioctl::read_u32s(object_ptr, object_count)?
        };
        // Reject invalid/non-leasable objects or duplicates.
        for (index, &obj) in objects.iter().enumerate() {
            if !kms::is_leasable_object(&self.device, obj) || objects[..index].contains(&obj) {
                return Err(VfsError::InvalidArgument);
            }
        }
        let lessee_id = {
            let mut leases = self.device.leases.lock();
            // If caller is itself a lessee, only allow sub-leasing its own objects.
            if let Some(my_lid) = self.lessee_id {
                let mine = leases
                    .iter()
                    .find(|l| l.id == my_lid && !l.revoked)
                    .ok_or(VfsError::PermissionDenied)?;
                if !objects.iter().all(|o| mine.objects.contains(o)) {
                    return Err(VfsError::PermissionDenied);
                }
            }
            // Reject objects already leased out by this lessor.
            for lease in leases.iter().filter(|l| !l.revoked && l.lessor == self.id) {
                if objects.iter().any(|o| lease.objects.contains(o)) {
                    return Err(VfsError::Busy);
                }
            }
            let lid = self.device.next_lease.fetch_add(1, Ordering::Relaxed);
            if lid == 0 {
                return Err(VfsError::NoSpace);
            }
            leases.push(LeaseEntry {
                id: lid,
                lessor: self.id,
                objects,
                revoked: false,
            });
            lid
        };
        let id = self.device.next_file.fetch_add(1, Ordering::Relaxed);
        let leased = Arc::new(File {
            device: self.device.clone(),
            id,
            render: false,
            lessee_id: Some(lessee_id),
            handles: SpinLock::new(gem::Handles::new()),
            syncobjs: SpinLock::new(syncobj::Table::new()),
            events: SpinLock::new(VecDeque::new()),
            queued: AtomicU64::new(0),
            wait: WaitQueue::new(),
            atomic: AtomicBool::new(false),
            universal_planes: AtomicBool::new(false),
            nonblock: AtomicBool::new(flags & abi::O_NONBLOCK != 0),
            driver: SpinLock::new(None),
        });
        {
            let mut files = self.device.files.lock();
            files.retain(|f| f.strong_count() != 0);
            files.push(Arc::downgrade(&leased));
        }
        let private = match self.device.driver.open(&leased) {
            Ok(p) => p,
            Err(err) => {
                self.device.leases.lock().retain(|l| l.id != lessee_id);
                return Err(err);
            }
        };
        *leased.driver.lock() = private;
        let fd = match syncobj::install_fd(leased, (flags & abi::O_CLOEXEC) | abi::O_RDWR) {
            Ok(fd) => fd,
            Err(err) => {
                self.device.leases.lock().retain(|l| l.id != lessee_id);
                return Err(err);
            }
        };
        arg.set_u32(16, lessee_id);
        arg.set_u32(20, fd);
        Ok(())
    }

    fn list_lessees(&self, arg: &mut Ioctl) -> Result<(), VfsError> {
        let lessees: Vec<u32> = self
            .device
            .leases
            .lock()
            .iter()
            .filter(|l| !l.revoked && l.lessor == self.id)
            .map(|l| l.id)
            .collect();
        ioctl::copy_out_u32(arg.u64(8), arg.u32(0), &lessees)?;
        arg.set_u32(0, lessees.len() as u32);
        Ok(())
    }

    fn get_lease(&self, arg: &mut Ioctl) -> Result<(), VfsError> {
        let objects: Vec<u32> = {
            let leases = self.device.leases.lock();
            if let Some(lid) = self.lessee_id {
                leases
                    .iter()
                    .find(|l| l.id == lid && !l.revoked)
                    .map(|l| l.objects.clone())
                    .unwrap_or_default()
            } else {
                let mut all = kms::all_leasable_objects(&self.device);
                for lease in leases.iter().filter(|l| !l.revoked && l.lessor == self.id) {
                    all.retain(|o| !lease.objects.contains(o));
                }
                all
            }
        };
        ioctl::copy_out_u32(arg.u64(8), arg.u32(0), &objects)?;
        arg.set_u32(0, objects.len() as u32);
        Ok(())
    }

    fn revoke_lease(&self, arg: &mut Ioctl) -> Result<(), VfsError> {
        let lid = arg.u32(0);
        let mut leases = self.device.leases.lock();
        let lease = leases
            .iter_mut()
            .find(|l| l.id == lid && l.lessor == self.id && !l.revoked)
            .ok_or(VfsError::NotFound)?;
        lease.revoked = true;
        Ok(())
    }

    fn caller(&self) -> Caller<'_> {
        Caller {
            device: &self.device,
            file: self.id,
            atomic: self.atomic.load(Ordering::Acquire),
            universal_planes: self.universal_planes.load(Ordering::Acquire),
            handles: &self.handles,
        }
    }

    fn version(&self, arg: &mut Ioctl) -> Result<(), VfsError> {
        let config = &self.device.config;
        arg.set_u32(0, config.version.0 as u32);
        arg.set_u32(4, config.version.1 as u32);
        arg.set_u32(8, config.version.2 as u32);
        for (length_at, pointer_at, text) in [
            (16, 24, config.name.as_bytes()),
            (32, 40, config.date.as_bytes()),
            (48, 56, config.description.as_bytes()),
        ] {
            let capacity = arg.u64(length_at) as usize;
            let pointer = arg.u64(pointer_at);
            if pointer != 0 && capacity != 0 {
                crate::user::uaccess::write(pointer, &text[..capacity.min(text.len())])?;
            }
            arg.set_u64(length_at, text.len() as u64);
        }
        Ok(())
    }

    fn get_cap(&self, arg: &mut Ioctl) -> Result<(), VfsError> {
        let config = &self.device.config;
        let cursor = config.pipes[0].cursor.unwrap_or((64, 64));
        let value = match arg.u64(0) {
            0x1 => 1,                           // DUMB_BUFFER
            0x2 => 1,                           // VBLANK_HIGH_CRTC
            0x3 => 24,                          // DUMB_PREFERRED_DEPTH
            0x4 => config.prefer_shadow as u64, // DUMB_PREFER_SHADOW
            0x5 => {
                if config.prime {
                    3
                } else {
                    0
                }
            } // PRIME import | export
            0x6 => 1,                           // TIMESTAMP_MONOTONIC
            0x7 => 0,                           // ASYNC_PAGE_FLIP
            0x8 => cursor.0 as u64,             // CURSOR_WIDTH
            0x9 => cursor.1 as u64,             // CURSOR_HEIGHT
            0x10 => 1,                          // ADDFB2_MODIFIERS (linear)
            0x11 => 0,                          // PAGE_FLIP_TARGET
            0x12 => 1,                          // CRTC_IN_VBLANK_EVENT
            0x13 | 0x14 => config.syncobj as u64, // SYNCOBJ, SYNCOBJ_TIMELINE
            0x15 => 0,                          // ATOMIC_ASYNC_PAGE_FLIP
            _ => return Err(VfsError::InvalidArgument),
        };
        arg.set_u64(8, value);
        Ok(())
    }

    fn set_client_cap(&self, arg: &mut Ioctl) -> Result<(), VfsError> {
        let value = arg.u64(8);
        if value > 1 {
            return Err(VfsError::InvalidArgument);
        }
        match arg.u64(0) {
            1 | 4 | 6 => {} // STEREO_3D, ASPECT_RATIO, CURSOR_PLANE_HOTSPOT
            2 => self.universal_planes.store(value == 1, Ordering::Release),
            3 => {
                self.atomic.store(value == 1, Ordering::Release);
                if value == 1 {
                    self.universal_planes.store(true, Ordering::Release);
                }
            }
            5 if value == 0 => {} // no writeback connectors
            _ => return Err(VfsError::InvalidArgument),
        }
        Ok(())
    }

    fn create_dumb(&self, arg: &mut Ioctl) -> Result<(), VfsError> {
        let (height, width, bpp) = (arg.u32(0), arg.u32(4), arg.u32(8));
        let max = self.device.config.max_size;
        if width == 0
            || height == 0
            || width > max.0
            || height > max.1
            || !matches!(bpp, 8 | 16 | 24 | 32)
            || arg.u32(12) != 0
        {
            return Err(VfsError::InvalidArgument);
        }
        let (backing, pitch) = self.device.driver.create_dumb(width, height, bpp)?;
        let (handle, object) = self.add_object(backing)?;
        let size = object.size;
        arg.set_u32(16, handle);
        arg.set_u32(20, pitch);
        arg.set_u64(24, size);
        Ok(())
    }

    fn dispatch(&self, arg: &mut Ioctl) -> Result<(), VfsError> {
        use ioctl::*;
        if self.device.gone.load(Ordering::Acquire) {
            return Err(VfsError::NoDevice);
        }
        let master_only = matches!(
            arg.nr,
            MODE_SETCRTC
                | MODE_CURSOR
                | MODE_CURSOR2
                | MODE_SETGAMMA
                | MODE_SETPROPERTY
                | MODE_PAGE_FLIP
                | MODE_DIRTYFB
                | MODE_SETPLANE
                | MODE_OBJ_SETPROPERTY
                | MODE_ATOMIC
                | MODE_CREATE_LEASE
                | MODE_LIST_LESSEES
                | MODE_GET_LEASE
                | MODE_REVOKE_LEASE
                | AUTH_MAGIC
        );
        if master_only && !self.is_master() {
            return Err(VfsError::PermissionDenied);
        }
        // Render nodes: no modesetting, dumb buffers, master or auth.
        let modeset = (MODE_GETRESOURCES..=MODE_DESTROYPROPBLOB).contains(&arg.nr)
            || matches!(
                arg.nr,
                MODE_GETFB2
                    | MODE_CREATE_LEASE
                    | MODE_LIST_LESSEES
                    | MODE_GET_LEASE
                    | MODE_REVOKE_LEASE
            );
        if self.render
            && (modeset || matches!(arg.nr, SET_MASTER | DROP_MASTER | GET_MAGIC | AUTH_MAGIC))
        {
            return Err(VfsError::PermissionDenied);
        }
        let config = &self.device.config;
        let is_syncobj = (SYNCOBJ_CREATE..=SYNCOBJ_SIGNAL).contains(&arg.nr)
            || (SYNCOBJ_TIMELINE_WAIT..=SYNCOBJ_TIMELINE_SIGNAL).contains(&arg.nr);
        if (matches!(arg.nr, PRIME_HANDLE_TO_FD | PRIME_FD_TO_HANDLE) && !config.prime)
            || (is_syncobj && !config.syncobj)
        {
            return Err(VfsError::InvalidArgument);
        }
        if (COMMAND_BASE..COMMAND_END).contains(&arg.nr) {
            let driver = self.driver_file().ok_or(VfsError::InvalidArgument)?;
            return driver.ioctl(self, arg);
        }
        let c = self.caller();
        match arg.nr {
            VERSION => self.version(arg),
            GET_UNIQUE => {
                let unique = format!("drm:card{}", self.device.minor);
                let capacity = arg.u64(0) as usize;
                if arg.u64(8) != 0 && capacity != 0 {
                    crate::user::uaccess::write(
                        arg.u64(8),
                        &unique.as_bytes()[..capacity.min(unique.len())],
                    )?;
                }
                arg.set_u64(0, unique.len() as u64);
                Ok(())
            }
            GET_MAGIC => {
                arg.set_u32(0, self.id as u32);
                Ok(())
            }
            AUTH_MAGIC => Ok(()),
            SET_VERSION => {
                if arg.i32(0) == -1 {
                    arg.set_u32(0, 1);
                    arg.set_u32(4, 4);
                }
                if arg.i32(8) == -1 {
                    arg.set_u32(8, self.device.config.version.0 as u32);
                    arg.set_u32(12, self.device.config.version.1 as u32);
                }
                Ok(())
            }
            GET_CAP => self.get_cap(arg),
            SET_CLIENT_CAP => self.set_client_cap(arg),
            SET_MASTER => self
                .device
                .master
                .compare_exchange(0, self.id, Ordering::AcqRel, Ordering::Acquire)
                .map(|_| ())
                .or_else(|holder| {
                    if holder == self.id {
                        Ok(())
                    } else {
                        Err(VfsError::Busy)
                    }
                }),
            DROP_MASTER => self
                .device
                .master
                .compare_exchange(self.id, 0, Ordering::AcqRel, Ordering::Acquire)
                .map(|_| ())
                .map_err(|_| VfsError::InvalidArgument),
            GEM_CLOSE | MODE_DESTROY_DUMB => match self.driver_file() {
                Some(driver) => driver.close_handle(self, arg.u32(0)),
                None => self.remove_handle(arg.u32(0)),
            },
            PRIME_HANDLE_TO_FD => {
                let object = self.object(arg.u32(0))?;
                let flags = arg.u32(4);
                if flags & !(abi::O_CLOEXEC | abi::O_RDWR) != 0 {
                    return Err(VfsError::InvalidArgument);
                }
                let fd = syncobj::install_fd(Arc::new(DmaBuf { object }), flags)?;
                arg.set_u32(8, fd);
                Ok(())
            }
            PRIME_FD_TO_HANDLE => {
                let inode: Arc<dyn core::any::Any + Send + Sync> = syncobj::fd_inode(arg.u32(8))?;
                let buffer = inode
                    .downcast::<DmaBuf>()
                    .map_err(|_| VfsError::InvalidArgument)?;
                // Only buffers of this device (no cross-device import).
                if !self.device.gem.contains(&buffer.object) {
                    return Err(VfsError::NotSupported);
                }
                let handle = match self.driver_file() {
                    Some(driver) => driver.import_handle(self, buffer.object.clone())?,
                    None => self.insert_object(buffer.object.clone())?,
                };
                arg.set_u32(0, handle);
                Ok(())
            }
            SYNCOBJ_CREATE..=SYNCOBJ_SIGNAL | SYNCOBJ_TIMELINE_WAIT..=SYNCOBJ_TIMELINE_SIGNAL => {
                syncobj::ioctl(self, arg)
            }
            MODE_CREATE_DUMB => self.create_dumb(arg),
            MODE_MAP_DUMB => {
                let object = self.handles.lock().get(arg.u32(0))?;
                arg.set_u64(8, object.mmap_offset());
                Ok(())
            }
            WAIT_VBLANK => super::vblank::wait_vblank(&self.device, self.id, arg),
            CRTC_GET_SEQUENCE => super::vblank::get_sequence(&self.device, arg),
            CRTC_QUEUE_SEQUENCE => super::vblank::queue_sequence(&self.device, self.id, arg),
            MODE_GETRESOURCES => kms::get_resources(&c, arg),
            MODE_GETCRTC => kms::get_crtc(&c, arg),
            MODE_SETCRTC => kms::set_crtc(&c, arg),
            MODE_CURSOR => kms::cursor(&c, arg, false),
            MODE_CURSOR2 => kms::cursor(&c, arg, true),
            // No gamma LUT: Linux returns EINVAL for gamma_size 0.
            MODE_GETGAMMA | MODE_SETGAMMA => Err(VfsError::InvalidArgument),
            MODE_GETENCODER => kms::get_encoder(&c, arg),
            MODE_GETCONNECTOR => kms::get_connector(&c, arg),
            MODE_GETPROPERTY => kms::get_property(&c, arg),
            MODE_SETPROPERTY => kms::set_property(&c, arg.u32(12), arg.u32(8), arg.u64(0)),
            MODE_GETPROPBLOB => kms::get_blob(&c, arg),
            MODE_GETFB => kms::get_fb(&c, arg, false),
            MODE_GETFB2 => kms::get_fb(&c, arg, true),
            MODE_ADDFB => kms::addfb(&c, arg),
            MODE_ADDFB2 => kms::addfb2(&c, arg),
            MODE_RMFB => kms::rmfb(&c, arg),
            MODE_PAGE_FLIP => kms::page_flip(&c, arg),
            MODE_DIRTYFB => kms::dirty_fb(&c, arg),
            MODE_GETPLANERESOURCES => kms::get_plane_resources(&c, arg),
            MODE_GETPLANE => kms::get_plane(&c, arg),
            MODE_SETPLANE => self.set_plane(&c, arg),
            MODE_OBJ_GETPROPERTIES => kms::obj_get_properties(&c, arg),
            MODE_OBJ_SETPROPERTY => kms::set_property(&c, arg.u32(12), arg.u32(8), arg.u64(0)),
            MODE_ATOMIC => kms::atomic(&c, arg),
            MODE_CREATEPROPBLOB => kms::create_blob(&c, arg),
            MODE_DESTROYPROPBLOB => kms::destroy_blob(&c, arg),
            MODE_CREATE_LEASE => self.create_lease(arg),
            MODE_LIST_LESSEES => self.list_lessees(arg),
            MODE_GET_LEASE => self.get_lease(arg),
            MODE_REVOKE_LEASE => self.revoke_lease(arg),
            _ => Err(VfsError::InvalidArgument),
        }
    }

    /// Legacy SETPLANE as an atomic commit on the plane alone.
    fn set_plane(&self, c: &Caller, arg: &mut Ioctl) -> Result<(), VfsError> {
        use kms::Change;
        let plane = arg.u32(0);
        let fb = arg.u32(8);
        // Property ids of FB_ID, CRTC_ID, SRC_*, CRTC_* (kms::Prop order).
        let (fb_id, crtc_id, src_x, src_y, src_w, src_h, crtc_x, crtc_y, crtc_w, crtc_h) =
            (8, 9, 10, 11, 12, 13, 14, 15, 16, 17);
        let mut changes = vec![
            Change {
                object: plane,
                prop: fb_id,
                value: fb as u64,
            },
            Change {
                object: plane,
                prop: crtc_id,
                value: if fb == 0 { 0 } else { arg.u32(4) as u64 },
            },
        ];
        if fb != 0 {
            changes.extend([
                Change {
                    object: plane,
                    prop: crtc_x,
                    value: arg.i32(16) as i64 as u64,
                },
                Change {
                    object: plane,
                    prop: crtc_y,
                    value: arg.i32(20) as i64 as u64,
                },
                Change {
                    object: plane,
                    prop: crtc_w,
                    value: arg.u32(24) as u64,
                },
                Change {
                    object: plane,
                    prop: crtc_h,
                    value: arg.u32(28) as u64,
                },
                Change {
                    object: plane,
                    prop: src_x,
                    value: arg.u32(32) as u64,
                },
                Change {
                    object: plane,
                    prop: src_y,
                    value: arg.u32(36) as u64,
                },
                Change {
                    object: plane,
                    prop: src_h,
                    value: arg.u32(40) as u64,
                },
                Change {
                    object: plane,
                    prop: src_w,
                    value: arg.u32(44) as u64,
                },
            ]);
        }
        kms::commit(c.device, c.file, &changes, 0, 0)
    }
}

impl Inode for File {
    fn metadata(&self) -> Result<Stat, VfsError> {
        let minor = node_minor(&self.device, self.render);
        let mut stat = Stat::simple(0x900000 + minor, InodeKind::CharDevice, 0o660, 0);
        stat.rdev = (DRM_MAJOR << 8) | minor;
        Ok(stat)
    }

    fn ioctl(&self, cmd: u64, address: u64) -> Result<u64, VfsError> {
        let driver = &self.device.driver;
        let mut arg = Ioctl::new(cmd, address, |nr| driver.ioctl_descriptor(nr))?;
        let trace = TRACE.load(Ordering::Relaxed);
        if trace {
            crate::kinfo!(
                "drm: card{} file {} enter nr={:#04x}",
                self.device.minor,
                self.id,
                arg.nr
            );
        }
        let result = self.dispatch(&mut arg);
        if trace {
            crate::kinfo!(
                "drm: file {} exit nr={:#04x} -> {:?}",
                self.id,
                arg.nr,
                result
            );
        }
        result?;
        arg.finish()?;
        Ok(0)
    }

    fn read_at(&self, _offset: u64, buffer: &mut [u8]) -> Result<usize, VfsError> {
        loop {
            if let Some(driver) = self.driver_file() {
                driver.poll(self);
            }
            {
                let mut events = self.events.lock();
                if let Some(first) = events.front() {
                    if buffer.len() < first.len() {
                        return Err(VfsError::InvalidArgument);
                    }
                    let mut written = 0;
                    while let Some(event) = events.front() {
                        if written + event.len() > buffer.len() {
                            break;
                        }
                        buffer[written..written + event.len()].copy_from_slice(event);
                        written += event.len();
                        events.pop_front();
                    }
                    return Ok(written);
                }
            }
            if self.device.gone.load(Ordering::Acquire) {
                return Err(VfsError::NoDevice);
            }
            if self.nonblock.load(Ordering::Acquire) {
                return Err(VfsError::WouldBlock);
            }
            let ready =
                || !self.events.lock().is_empty() || self.device.gone.load(Ordering::Acquire);
            if self.wait.wait_interruptible(ready) == crate::sched::WaitResult::Interrupted {
                return Err(VfsError::Interrupted);
            }
        }
    }

    fn poll_sources(&self, sources: &mut crate::ipc::pollwait::PollSources) {
        sources.object(self as *const Self);
        // Driver work that completes without an event wake-up (fences
        // polled by the device) needs pollers to re-check.
        if self.driver_file().is_some_and(|d| d.needs_tick()) {
            sources.tick();
        }
    }

    fn poll_read_generation(&self) -> u64 {
        self.queued.load(Ordering::Acquire)
    }

    fn poll(&self) -> u32 {
        const POLLIN: u32 = 1;
        const POLLOUT: u32 = 4;
        const POLLERR: u32 = 8;
        if self.device.gone.load(Ordering::Acquire) {
            return POLLERR;
        }
        if let Some(driver) = self.driver_file() {
            driver.poll(self);
        }
        let readable = if self.events.lock().is_empty() {
            0
        } else {
            POLLIN
        };
        readable | POLLOUT
    }

    fn set_nonblock(&self, nonblock: bool) -> Result<(), VfsError> {
        self.nonblock.store(nonblock, Ordering::Release);
        Ok(())
    }

    fn mmap(
        &self,
        space: &mut UserAddressSpace,
        address: u64,
        length: u64,
        offset: u64,
        prot: u32,
    ) -> Result<(), VfsError> {
        let (object, relative) = self
            .device
            .gem
            .by_offset(offset)
            .ok_or(VfsError::InvalidArgument)?;
        // Like drm_vma_node_is_allowed: only files holding a handle may map.
        if !self.handles.lock().contains(&object) {
            return Err(VfsError::PermissionDenied);
        }
        object.map_user(space, address, length, relative, prot)
    }
}

impl Drop for File {
    fn drop(&mut self) {
        let device = self.device.clone();
        if let Some(lid) = self.lessee_id {
            device.leases.lock().retain(|l| l.id != lid);
        } else {
            device.leases.lock().retain(|l| l.lessor != self.id);
        }
        kms::close_file(&device, self.id);
        let _ = device
            .master
            .compare_exchange(self.id, 0, Ordering::AcqRel, Ordering::Acquire);
        let others = {
            let mut files = device.files.lock();
            files.retain(|f| f.strong_count() != 0);
            !files.is_empty()
        };
        if !others && !device.gone.load(Ordering::Acquire) {
            lastclose(&device);
        }
    }
}

/// Turn every pipe off and give the display back to the console.
fn lastclose(device: &Arc<Device>) {
    device.modeset(|| {
        let active = device.kms.lock().reset_scanout();
        for pipe in active {
            let _ = device.driver.set_mode(pipe, None);
            super::vblank::crtc_off(device, pipe);
        }
    });
    device.driver.lastclose();
    if device.config.takes_over_console {
        crate::tty::vt::release_scanout();
    }
}
