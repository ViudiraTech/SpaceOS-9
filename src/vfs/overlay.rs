/*
 *
 *       src/vfs/overlay.rs
 *       Linux OverlayFS union filesystem (mount -t overlay)
 *
 *       2026/12/18 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Linux OverlayFS (`fs_type = "overlay"`): stacked lower layers, writable
//! upper layer, transparent copy-up on mutation, whiteouts (char 0:0 or
//! `.wh.<name>`), opaque directories (`trusted.overlay.opaque = "y"` /
//! `.wh..wh..opq`), and deduplicated merged `readdir`.

use alloc::{
    collections::BTreeSet,
    format,
    string::String,
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use core::sync::atomic::{AtomicU64, Ordering};

use super::{
    abi,
    inode::{CacheMode, DirEntry, FileSystem, Inode, InodeKind, Stat, StatFs, VfsError},
    lookup_abs,
    ramfs::RamFs,
};
use crate::sync::SpinLock;

/// Linux `OVERLAYFS_SUPER_MAGIC`.
pub const OVERLAYFS_SUPER_MAGIC: u64 = 0x794c_7630;

/// Extended attribute marking an upper directory opaque to lower layers.
pub const XATTR_OVERLAY_OPAQUE: &str = "trusted.overlay.opaque";

/// Fallback whiteout filename prefix when the upper fs lacks `mknod_device`.
pub const WHITEOUT_PREFIX: &str = ".wh.";

/// Fallback opaque-directory marker file when the upper fs lacks xattrs.
pub const OPAQUE_MARKER: &str = ".wh..wh..opq";

static NEXT_OVERLAY_INO: AtomicU64 = AtomicU64::new(0x5000_0000);

fn alloc_ino() -> u64 {
    NEXT_OVERLAY_INO.fetch_add(1, Ordering::Relaxed)
}

/// Mount configuration for [`OverlayFs`].
#[derive(Clone)]
pub struct OverlayOptions {
    /// Lower read-only layers in priority order (`lowerdirs[0]` has highest priority).
    pub lowerdirs: Vec<Arc<dyn Inode>>,
    /// Optional writable upper layer. If `None`, the overlay is read-only.
    pub upperdir: Option<Arc<dyn Inode>>,
    /// Optional workdir on the same filesystem as `upperdir`.
    pub workdir: Option<Arc<dyn Inode>>,
}

struct OverlayState {
    upperdir: Option<Arc<dyn Inode>>,
    workdir: Option<Arc<dyn Inode>>,
    /// Serializes copy-up operations (never acquired recursively).
    copy_up_lock: SpinLock<()>,
}

struct OverlayInner {
    upper: Option<Arc<dyn Inode>>,
    lowers: Vec<Arc<dyn Inode>>,
    opaque: bool,
}

/// An inode belonging to an [`OverlayFs`] mount.
pub struct OverlayInode {
    ino: u64,
    me: Weak<OverlayInode>,
    state: Arc<OverlayState>,
    parent: Option<Arc<OverlayInode>>,
    name: String,
    inner: SpinLock<OverlayInner>,
}

// ------------------------------------------------------------------ Whiteout & opaque helpers

fn valid_entry_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name.len() <= 255
        && !name.contains('/')
        && !name.as_bytes().contains(&0)
}

fn is_whiteout_marker_name(name: &str) -> bool {
    name.starts_with(WHITEOUT_PREFIX)
}

fn whiteout_file_name(name: &str) -> String {
    format!("{}{}", WHITEOUT_PREFIX, name)
}

fn is_whiteout_inode(inode: &Arc<dyn Inode>) -> bool {
    inode
        .metadata()
        .is_ok_and(|meta| meta.kind == InodeKind::CharDevice && meta.rdev == 0)
}

fn has_whiteout(dir: &Arc<dyn Inode>, name: &str) -> bool {
    if let Ok(entry) = dir.lookup(name)
        && is_whiteout_inode(&entry)
    {
        return true;
    }
    dir.lookup(&whiteout_file_name(name)).is_ok()
}

fn create_whiteout(upper_dir: &Arc<dyn Inode>, name: &str) -> Result<(), VfsError> {
    match upper_dir.mknod_device(name, InodeKind::CharDevice, 0, 0) {
        Ok(_) | Err(VfsError::AlreadyExists) => Ok(()),
        Err(VfsError::NotSupported) => {
            let wh_name = whiteout_file_name(name);
            match upper_dir.create(&wh_name, InodeKind::Regular, 0o600) {
                Ok(_) | Err(VfsError::AlreadyExists) => Ok(()),
                Err(err) => Err(err),
            }
        }
        Err(err) => Err(err),
    }
}

fn remove_whiteout(upper_dir: &Arc<dyn Inode>, name: &str) -> bool {
    let mut removed = false;
    if let Ok(entry) = upper_dir.lookup(name)
        && is_whiteout_inode(&entry)
        && upper_dir.unlink(name).is_ok()
    {
        removed = true;
    }
    let wh_name = whiteout_file_name(name);
    if upper_dir.lookup(&wh_name).is_ok() && upper_dir.unlink(&wh_name).is_ok() {
        removed = true;
    }
    removed
}

fn is_opaque_dir(dir: &Arc<dyn Inode>) -> bool {
    if let Ok(val) = dir.getxattr(XATTR_OVERLAY_OPAQUE)
        && (val.as_slice() == b"y" || val.as_slice() == b"Y")
    {
        return true;
    }
    dir.lookup(OPAQUE_MARKER).is_ok()
}

fn mark_opaque_dir(dir: &Arc<dyn Inode>) -> Result<(), VfsError> {
    match dir.setxattr(XATTR_OVERLAY_OPAQUE, b"y", 0) {
        Ok(()) | Err(VfsError::NotSupported) => {}
        Err(err) => return Err(err),
    }
    match dir.create(OPAQUE_MARKER, InodeKind::Regular, 0o600) {
        Ok(_) | Err(VfsError::AlreadyExists) => Ok(()),
        Err(err) => Err(err),
    }
}

fn strip_whiteouts_in_dir(dir: &Arc<dyn Inode>) -> Result<(), VfsError> {
    let entries = dir.readdir()?;
    for entry in entries {
        if entry.name == "." || entry.name == ".." {
            continue;
        }
        if is_whiteout_marker_name(&entry.name) {
            let _ = dir.unlink(&entry.name);
            continue;
        }
        if entry.kind == InodeKind::CharDevice
            && let Ok(child) = dir.lookup(&entry.name)
            && is_whiteout_inode(&child)
        {
            let _ = dir.unlink(&entry.name);
        }
    }
    Ok(())
}

fn copy_xattrs(src: &Arc<dyn Inode>, dst: &Arc<dyn Inode>) {
    let Ok(names) = src.listxattr() else {
        return;
    };
    for name in names {
        if name == XATTR_OVERLAY_OPAQUE {
            continue;
        }
        if let Ok(val) = src.getxattr(&name) {
            let _ = dst.setxattr(&name, &val, 0);
        }
    }
}

fn copy_metadata_and_xattrs(src: &Arc<dyn Inode>, dst: &Arc<dyn Inode>, meta: &Stat) {
    let _ = dst.chmod(meta.mode);
    let _ = dst.chown(meta.uid, meta.gid);
    let _ = dst.set_times(
        Some((meta.atime, meta.atime_nsec)),
        Some((meta.mtime, meta.mtime_nsec)),
    );
    copy_xattrs(src, dst);
}

fn copy_file_data(src: &Arc<dyn Inode>, dst: &Arc<dyn Inode>) -> Result<(), VfsError> {
    let mut offset = 0u64;
    let mut buf = vec![0u8; 4096];
    loop {
        let n = src.read_at(offset, &mut buf)?;
        if n == 0 {
            break;
        }
        let mut written = 0usize;
        while written < n {
            let w = dst.write_at(offset + written as u64, &buf[written..n])?;
            if w == 0 {
                return Err(VfsError::IoError);
            }
            written += w;
        }
        offset += n as u64;
    }
    Ok(())
}

fn copy_inode_into(
    parent_upper: &Arc<dyn Inode>,
    name: &str,
    lower: &Arc<dyn Inode>,
) -> Result<Arc<dyn Inode>, VfsError> {
    let meta = lower.metadata()?;
    let created = match meta.kind {
        InodeKind::Regular => {
            let file = parent_upper.create(name, InodeKind::Regular, meta.mode)?;
            copy_file_data(lower, &file)?;
            file
        }
        InodeKind::Directory => parent_upper.mkdir(name, meta.mode)?,
        InodeKind::Symlink => {
            let target = lower.readlink()?;
            parent_upper.symlink(name, &target)?
        }
        InodeKind::CharDevice | InodeKind::BlockDevice => {
            parent_upper.mknod_device(name, meta.kind, meta.mode, meta.rdev)?
        }
        InodeKind::Fifo | InodeKind::Socket => parent_upper.create(name, meta.kind, meta.mode)?,
    };
    copy_metadata_and_xattrs(lower, &created, &meta);
    Ok(created)
}

// ------------------------------------------------------------------ OverlayInode methods

impl OverlayInode {
    fn new_node(
        state: Arc<OverlayState>,
        parent: Option<Arc<OverlayInode>>,
        name: String,
        upper: Option<Arc<dyn Inode>>,
        lowers: Vec<Arc<dyn Inode>>,
        opaque: bool,
    ) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            ino: alloc_ino(),
            me: me.clone(),
            state,
            parent,
            name,
            inner: SpinLock::new(OverlayInner {
                upper,
                lowers,
                opaque,
            }),
        })
    }

    /// Refresh `self.inner.upper` if another handle already copied this path up.
    fn sync_upper(&self) -> Option<Arc<dyn Inode>> {
        if let Some(u) = self.inner.lock().upper.clone() {
            return Some(u);
        }
        let parent = self.parent.as_ref()?;
        let parent_upper = parent.sync_upper()?;
        if let Ok(found) = parent_upper.lookup(&self.name)
            && !is_whiteout_inode(&found)
        {
            self.inner.lock().upper = Some(found.clone());
            return Some(found);
        }
        None
    }

    fn active_inode(&self) -> Result<Arc<dyn Inode>, VfsError> {
        if let Some(u) = self.sync_upper() {
            return Ok(u);
        }
        self.inner
            .lock()
            .lowers
            .first()
            .cloned()
            .ok_or(VfsError::NotFound)
    }

    fn visible_lowers(&self) -> Vec<Arc<dyn Inode>> {
        if let Some(ref u) = self.sync_upper()
            && is_opaque_dir(u)
        {
            return Vec::new();
        }
        let inner = self.inner.lock();
        if inner.opaque {
            Vec::new()
        } else {
            inner.lowers.clone()
        }
    }

    fn exists_in_lowers(&self, name: &str) -> bool {
        for lower_dir in self.visible_lowers() {
            if has_whiteout(&lower_dir, name) {
                return false;
            }
            if lower_dir.lookup(name).is_ok() {
                return true;
            }
            if is_opaque_dir(&lower_dir) {
                return false;
            }
        }
        false
    }

    /// Ensure this inode (and all ancestor directories) exist in `upperdir`.
    /// Leaves all lower layers untouched.
    fn ensure_copied_up(&self) -> Result<Arc<dyn Inode>, VfsError> {
        if let Some(u) = self.sync_upper() {
            return Ok(u);
        }
        if self.state.upperdir.is_none() {
            return Err(VfsError::ReadOnlyFs);
        }
        let Some(ref parent) = self.parent else {
            return self.state.upperdir.clone().ok_or(VfsError::ReadOnlyFs);
        };

        // Copy up parent chain BEFORE acquiring copy_up_lock (no re-entrant lock).
        let parent_upper = parent.ensure_copied_up()?;

        let _guard = self.state.copy_up_lock.lock();
        if let Some(u) = self.inner.lock().upper.clone() {
            return Ok(u);
        }
        if let Ok(existing) = parent_upper.lookup(&self.name)
            && !is_whiteout_inode(&existing)
        {
            self.inner.lock().upper = Some(existing.clone());
            return Ok(existing);
        }
        let lower = self
            .inner
            .lock()
            .lowers
            .first()
            .cloned()
            .ok_or(VfsError::NotFound)?;
        let _ = remove_whiteout(&parent_upper, &self.name);
        let created = copy_inode_into(&parent_upper, &self.name, &lower)?;
        self.inner.lock().upper = Some(created.clone());
        Ok(created)
    }

    fn lookup_overlay(&self, name: &str) -> Result<Arc<OverlayInode>, VfsError> {
        if self.active_inode()?.metadata()?.kind != InodeKind::Directory {
            return Err(VfsError::NotADirectory);
        }
        if is_whiteout_marker_name(name) {
            return Err(VfsError::NotFound);
        }

        let upper_dir = self.sync_upper();
        let mut upper_child: Option<Arc<dyn Inode>> = None;
        let mut upper_is_opaque_parent = self.inner.lock().opaque;

        if let Some(ref u_dir) = upper_dir {
            if is_opaque_dir(u_dir) {
                upper_is_opaque_parent = true;
            }
            if has_whiteout(u_dir, name) {
                return Err(VfsError::NotFound);
            }
            match u_dir.lookup(name) {
                Ok(child) => {
                    let meta = child.metadata()?;
                    if meta.kind != InodeKind::Directory {
                        return Ok(Self::new_node(
                            self.state.clone(),
                            self.me.upgrade(),
                            String::from(name),
                            Some(child),
                            Vec::new(),
                            false,
                        ));
                    }
                    if is_opaque_dir(&child) || upper_is_opaque_parent {
                        return Ok(Self::new_node(
                            self.state.clone(),
                            self.me.upgrade(),
                            String::from(name),
                            Some(child),
                            Vec::new(),
                            true,
                        ));
                    }
                    upper_child = Some(child);
                }
                Err(VfsError::NotFound) => {
                    if upper_is_opaque_parent {
                        return Err(VfsError::NotFound);
                    }
                }
                Err(err) => return Err(err),
            }
        }

        // Search visible lower layers in priority order.
        let lowers = if upper_is_opaque_parent {
            Vec::new()
        } else {
            self.inner.lock().lowers.clone()
        };

        let mut found_lower_dirs = Vec::new();
        for lower_dir in &lowers {
            if has_whiteout(lower_dir, name) {
                break;
            }
            match lower_dir.lookup(name) {
                Ok(child) => {
                    let meta = child.metadata()?;
                    if meta.kind == InodeKind::Directory {
                        let opq = is_opaque_dir(&child);
                        found_lower_dirs.push(child);
                        if opq {
                            break;
                        }
                    } else if upper_child.is_none() && found_lower_dirs.is_empty() {
                        return Ok(Self::new_node(
                            self.state.clone(),
                            self.me.upgrade(),
                            String::from(name),
                            None,
                            vec![child],
                            false,
                        ));
                    } else {
                        // A higher layer already matched a directory; stop merging below non-dir.
                        break;
                    }
                }
                Err(VfsError::NotFound) => {
                    if is_opaque_dir(lower_dir) {
                        break;
                    }
                }
                Err(err) => return Err(err),
            }
        }

        if upper_child.is_some() || !found_lower_dirs.is_empty() {
            Ok(Self::new_node(
                self.state.clone(),
                self.me.upgrade(),
                String::from(name),
                upper_child,
                found_lower_dirs,
                false,
            ))
        } else {
            Err(VfsError::NotFound)
        }
    }

    fn mkdir_inner(
        &self,
        upper_dir: &Arc<dyn Inode>,
        name: &str,
        mode: u32,
        had_whiteout: bool,
    ) -> Result<Arc<dyn Inode>, VfsError> {
        let lower_exists = self.exists_in_lowers(name);
        let created = upper_dir.mkdir(name, mode)?;
        let make_opaque = had_whiteout || lower_exists;
        if make_opaque {
            mark_opaque_dir(&created)?;
        }
        Ok(Self::new_node(
            self.state.clone(),
            self.me.upgrade(),
            String::from(name),
            Some(created),
            Vec::new(),
            make_opaque,
        ))
    }
}

fn process_layer_readdir(
    dir: &Arc<dyn Inode>,
    seen: &mut BTreeSet<String>,
    whiteouts: &mut BTreeSet<String>,
    out: &mut Vec<DirEntry>,
) -> Result<(), VfsError> {
    let entries = dir.readdir()?;

    // Pass 1: record all whiteouts present in this layer.
    for entry in &entries {
        if entry.name == "." || entry.name == ".." || entry.name == OPAQUE_MARKER {
            continue;
        }
        if let Some(target) = entry.name.strip_prefix(WHITEOUT_PREFIX) {
            if !seen.contains(target) {
                whiteouts.insert(String::from(target));
            }
            continue;
        }
        if entry.kind == InodeKind::CharDevice
            && let Ok(child) = dir.lookup(&entry.name)
            && is_whiteout_inode(&child)
            && !seen.contains(&entry.name)
        {
            whiteouts.insert(entry.name.clone());
        }
    }

    // Pass 2: emit non-hidden, non-whited-out, non-duplicate entries.
    for entry in entries {
        if entry.name == "." || entry.name == ".." || is_whiteout_marker_name(&entry.name) {
            continue;
        }
        if whiteouts.contains(&entry.name) || seen.contains(&entry.name) {
            continue;
        }
        seen.insert(entry.name.clone());
        out.push(entry);
    }
    Ok(())
}

impl Inode for OverlayInode {
    fn metadata(&self) -> Result<Stat, VfsError> {
        let mut stat = self.active_inode()?.metadata()?;
        stat.ino = self.ino;
        Ok(stat)
    }

    fn open(&self, flags: u32) -> Result<Option<Arc<dyn Inode>>, VfsError> {
        let acc = flags & abi::O_ACCMODE;
        if (acc == abi::O_WRONLY || acc == abi::O_RDWR)
            && self.active_inode()?.metadata()?.kind != InodeKind::Directory
        {
            let _ = self.ensure_copied_up()?;
        }
        Ok(None)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, VfsError> {
        self.active_inode()?.read_at(offset, buf)
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<usize, VfsError> {
        let upper = self.ensure_copied_up()?;
        upper.write_at(offset, buf)
    }

    fn truncate(&self, size: u64) -> Result<(), VfsError> {
        let upper = self.ensure_copied_up()?;
        upper.truncate(size)
    }

    fn chmod(&self, mode: u32) -> Result<(), VfsError> {
        let upper = self.ensure_copied_up()?;
        upper.chmod(mode)
    }

    fn chown(&self, uid: u32, gid: u32) -> Result<(), VfsError> {
        let upper = self.ensure_copied_up()?;
        upper.chown(uid, gid)
    }

    fn set_times(
        &self,
        atime: Option<(i64, i64)>,
        mtime: Option<(i64, i64)>,
    ) -> Result<(), VfsError> {
        let upper = self.ensure_copied_up()?;
        upper.set_times(atime, mtime)
    }

    fn readlink(&self) -> Result<String, VfsError> {
        self.active_inode()?.readlink()
    }

    fn lookup(&self, name: &str) -> Result<Arc<dyn Inode>, VfsError> {
        Ok(self.lookup_overlay(name)?)
    }

    fn readdir(&self) -> Result<Vec<DirEntry>, VfsError> {
        if self.active_inode()?.metadata()?.kind != InodeKind::Directory {
            return Err(VfsError::NotADirectory);
        }
        let parent_ino = self.parent.as_ref().map_or(self.ino, |p| p.ino);
        let mut out = vec![
            DirEntry {
                ino: self.ino,
                name: String::from("."),
                kind: InodeKind::Directory,
            },
            DirEntry {
                ino: parent_ino,
                name: String::from(".."),
                kind: InodeKind::Directory,
            },
        ];

        let mut seen = BTreeSet::new();
        let mut whiteouts = BTreeSet::new();

        if let Some(ref upper_dir) = self.sync_upper() {
            process_layer_readdir(upper_dir, &mut seen, &mut whiteouts, &mut out)?;
            if is_opaque_dir(upper_dir) {
                return Ok(out);
            }
        }

        let lowers = {
            let inner = self.inner.lock();
            if inner.opaque {
                Vec::new()
            } else {
                inner.lowers.clone()
            }
        };
        for lower_dir in &lowers {
            process_layer_readdir(lower_dir, &mut seen, &mut whiteouts, &mut out)?;
            if is_opaque_dir(lower_dir) {
                break;
            }
        }
        Ok(out)
    }

    fn create(&self, name: &str, kind: InodeKind, mode: u32) -> Result<Arc<dyn Inode>, VfsError> {
        if !valid_entry_name(name) || is_whiteout_marker_name(name) {
            return Err(VfsError::InvalidArgument);
        }
        if self.lookup_overlay(name).is_ok() {
            return Err(VfsError::AlreadyExists);
        }
        let upper_dir = self.ensure_copied_up()?;
        let had_wh = remove_whiteout(&upper_dir, name);
        if kind == InodeKind::Directory {
            return self.mkdir_inner(&upper_dir, name, mode, had_wh);
        }
        let created = upper_dir.create(name, kind, mode)?;
        Ok(Self::new_node(
            self.state.clone(),
            self.me.upgrade(),
            String::from(name),
            Some(created),
            Vec::new(),
            false,
        ))
    }

    fn mkdir(&self, name: &str, mode: u32) -> Result<Arc<dyn Inode>, VfsError> {
        if !valid_entry_name(name) || is_whiteout_marker_name(name) {
            return Err(VfsError::InvalidArgument);
        }
        if self.lookup_overlay(name).is_ok() {
            return Err(VfsError::AlreadyExists);
        }
        let upper_dir = self.ensure_copied_up()?;
        let had_wh = remove_whiteout(&upper_dir, name);
        self.mkdir_inner(&upper_dir, name, mode, had_wh)
    }

    fn symlink(&self, name: &str, target: &str) -> Result<Arc<dyn Inode>, VfsError> {
        if !valid_entry_name(name) || is_whiteout_marker_name(name) {
            return Err(VfsError::InvalidArgument);
        }
        if self.lookup_overlay(name).is_ok() {
            return Err(VfsError::AlreadyExists);
        }
        let upper_dir = self.ensure_copied_up()?;
        let _ = remove_whiteout(&upper_dir, name);
        let created = upper_dir.symlink(name, target)?;
        Ok(Self::new_node(
            self.state.clone(),
            self.me.upgrade(),
            String::from(name),
            Some(created),
            Vec::new(),
            false,
        ))
    }

    fn mknod_device(
        &self,
        name: &str,
        kind: InodeKind,
        mode: u32,
        rdev: u64,
    ) -> Result<Arc<dyn Inode>, VfsError> {
        if !valid_entry_name(name) || is_whiteout_marker_name(name) {
            return Err(VfsError::InvalidArgument);
        }
        if kind == InodeKind::CharDevice && rdev == 0 {
            return Err(VfsError::NotPermitted);
        }
        if self.lookup_overlay(name).is_ok() {
            return Err(VfsError::AlreadyExists);
        }
        let upper_dir = self.ensure_copied_up()?;
        let _ = remove_whiteout(&upper_dir, name);
        let created = upper_dir.mknod_device(name, kind, mode, rdev)?;
        Ok(Self::new_node(
            self.state.clone(),
            self.me.upgrade(),
            String::from(name),
            Some(created),
            Vec::new(),
            false,
        ))
    }

    fn unlink(&self, name: &str) -> Result<(), VfsError> {
        let target = self.lookup_overlay(name)?;
        if target.metadata()?.kind == InodeKind::Directory {
            return Err(VfsError::IsADirectory);
        }
        let upper_dir = self.ensure_copied_up()?;
        if let Ok(u_entry) = upper_dir.lookup(name)
            && !is_whiteout_inode(&u_entry)
        {
            upper_dir.unlink(name)?;
        }
        if self.exists_in_lowers(name) {
            create_whiteout(&upper_dir, name)?;
        }
        Ok(())
    }

    fn rmdir(&self, name: &str) -> Result<(), VfsError> {
        let target = self.lookup_overlay(name)?;
        if target.metadata()?.kind != InodeKind::Directory {
            return Err(VfsError::NotADirectory);
        }
        let entries = target.readdir()?;
        if entries.iter().any(|e| e.name != "." && e.name != "..") {
            return Err(VfsError::NotEmpty);
        }
        let upper_dir = self.ensure_copied_up()?;
        if let Ok(u_child) = upper_dir.lookup(name)
            && !is_whiteout_inode(&u_child)
        {
            strip_whiteouts_in_dir(&u_child)?;
            upper_dir.rmdir(name)?;
        }
        if self.exists_in_lowers(name) {
            create_whiteout(&upper_dir, name)?;
        }
        Ok(())
    }

    fn rename(
        &self,
        old_name: &str,
        new_parent: &Arc<dyn Inode>,
        new_name: &str,
        no_replace: bool,
    ) -> Result<(), VfsError> {
        if !valid_entry_name(new_name) || is_whiteout_marker_name(new_name) {
            return Err(VfsError::InvalidArgument);
        }
        let any: Arc<dyn core::any::Any + Send + Sync> = new_parent.clone();
        let dst_parent = any
            .downcast::<OverlayInode>()
            .map_err(|_| VfsError::CrossDevice)?;
        if !Arc::ptr_eq(&self.state, &dst_parent.state) {
            return Err(VfsError::CrossDevice);
        }

        let src_node = self.lookup_overlay(old_name)?;
        let src_is_dir = src_node.metadata()?.kind == InodeKind::Directory;
        let same_dir = core::ptr::eq(self, dst_parent.as_ref());
        if same_dir && old_name == new_name {
            return Ok(());
        }

        if let Ok(existing) = dst_parent.lookup_overlay(new_name) {
            if no_replace {
                return Err(VfsError::AlreadyExists);
            }
            let existing_is_dir = existing.metadata()?.kind == InodeKind::Directory;
            if src_is_dir && !existing_is_dir {
                return Err(VfsError::NotADirectory);
            }
            if !src_is_dir && existing_is_dir {
                return Err(VfsError::IsADirectory);
            }
            if existing_is_dir
                && existing
                    .readdir()?
                    .iter()
                    .any(|e| e.name != "." && e.name != "..")
            {
                return Err(VfsError::NotEmpty);
            }
        }

        // Renaming a lower/merged directory without redirect_dir returns EXDEV (Linux default).
        if src_is_dir && self.exists_in_lowers(old_name) {
            return Err(VfsError::CrossDevice);
        }

        let src_upper_dir = self.ensure_copied_up()?;
        let dst_upper_dir = dst_parent.ensure_copied_up()?;
        let _ = src_node.ensure_copied_up()?;

        let _ = remove_whiteout(&dst_upper_dir, new_name);
        if let Ok(dst_existing) = dst_upper_dir.lookup(new_name)
            && dst_existing.metadata()?.kind == InodeKind::Directory
        {
            strip_whiteouts_in_dir(&dst_existing)?;
        }

        src_upper_dir.rename(old_name, &dst_upper_dir, new_name, no_replace)?;

        if src_is_dir
            && dst_parent.exists_in_lowers(new_name)
            && let Ok(moved) = dst_upper_dir.lookup(new_name)
        {
            mark_opaque_dir(&moved)?;
        }

        if self.exists_in_lowers(old_name) {
            create_whiteout(&src_upper_dir, old_name)?;
        }
        Ok(())
    }

    fn getxattr(&self, name: &str) -> Result<Vec<u8>, VfsError> {
        self.active_inode()?.getxattr(name)
    }

    fn setxattr(&self, name: &str, value: &[u8], flags: u32) -> Result<(), VfsError> {
        let upper = self.ensure_copied_up()?;
        upper.setxattr(name, value, flags)
    }

    fn listxattr(&self) -> Result<Vec<String>, VfsError> {
        self.active_inode()?.listxattr()
    }

    fn removexattr(&self, name: &str) -> Result<(), VfsError> {
        let upper = self.ensure_copied_up()?;
        upper.removexattr(name)
    }

    fn sync_file_range(&self, start: u64, end: u64, flags: u32) -> Result<(), VfsError> {
        if let Some(upper) = self.sync_upper() {
            upper.sync_file_range(start, end, flags)?;
        }
        Ok(())
    }

    fn sync(&self) -> Result<(), VfsError> {
        if let Some(upper) = self.sync_upper() {
            upper.sync()?;
        }
        Ok(())
    }
}

// ------------------------------------------------------------------ OverlayFs

/// Linux OverlayFS filesystem (`mount -t overlay overlay -o lowerdir=...,upperdir=...,workdir=...`).
pub struct OverlayFs {
    root: Arc<OverlayInode>,
    options: OverlayOptions,
}

impl OverlayFs {
    /// Construct an [`OverlayFs`] directly from resolved lower/upper/work directory inodes.
    pub fn new(options: OverlayOptions) -> Result<Arc<Self>, VfsError> {
        if options.lowerdirs.is_empty() {
            return Err(VfsError::InvalidArgument);
        }
        for lower in &options.lowerdirs {
            if lower.metadata()?.kind != InodeKind::Directory {
                return Err(VfsError::NotADirectory);
            }
        }
        if let Some(ref upper) = options.upperdir
            && upper.metadata()?.kind != InodeKind::Directory
        {
            return Err(VfsError::NotADirectory);
        }
        if let Some(ref work) = options.workdir {
            if options.upperdir.is_none() {
                return Err(VfsError::InvalidArgument);
            }
            if work.metadata()?.kind != InodeKind::Directory {
                return Err(VfsError::NotADirectory);
            }
        }

        let state = Arc::new(OverlayState {
            upperdir: options.upperdir.clone(),
            workdir: options.workdir.clone(),
            copy_up_lock: SpinLock::new(()),
        });
        let root_opaque = options.upperdir.as_ref().is_some_and(is_opaque_dir);
        let root_lowers = if root_opaque {
            Vec::new()
        } else {
            options.lowerdirs.clone()
        };
        let root = OverlayInode::new_node(
            state,
            None,
            String::from("/"),
            options.upperdir.clone(),
            root_lowers,
            root_opaque,
        );

        Ok(Arc::new(Self { root, options }))
    }

    /// Parse standard Linux overlay mount data (`"lowerdir=/a:/b,upperdir=/u,workdir=/w"`)
    /// and resolve each directory path through the current VFS namespace.
    pub fn parse_options_and_mount(data: &str) -> Result<Arc<Self>, VfsError> {
        let mut lower_paths: Vec<&str> = Vec::new();
        let mut upper_path: Option<&str> = None;
        let mut work_path: Option<&str> = None;

        for token in data.split(',') {
            let opt = token.trim();
            if opt.is_empty() {
                continue;
            }
            if let Some(val) = opt.strip_prefix("lowerdir=") {
                for dir in val.split(':') {
                    let trimmed = dir.trim();
                    if !trimmed.is_empty() {
                        lower_paths.push(trimmed);
                    }
                }
            } else if let Some(val) = opt.strip_prefix("upperdir=") {
                let trimmed = val.trim();
                if trimmed.is_empty() {
                    return Err(VfsError::InvalidArgument);
                }
                upper_path = Some(trimmed);
            } else if let Some(val) = opt.strip_prefix("workdir=") {
                let trimmed = val.trim();
                if trimmed.is_empty() {
                    return Err(VfsError::InvalidArgument);
                }
                work_path = Some(trimmed);
            }
            // Standard optional flags (index=off, metacopy=off, xino=off, userxattr, etc.) are accepted.
        }

        if lower_paths.is_empty() {
            return Err(VfsError::InvalidArgument);
        }

        let mut lowerdirs = Vec::with_capacity(lower_paths.len());
        for path in lower_paths {
            let (inode, _) = lookup_abs(path, true)?;
            lowerdirs.push(inode);
        }
        let upperdir = match upper_path {
            Some(path) => Some(lookup_abs(path, true)?.0),
            None => None,
        };
        let workdir = match work_path {
            Some(path) => Some(lookup_abs(path, true)?.0),
            None => None,
        };

        Self::new(OverlayOptions {
            lowerdirs,
            upperdir,
            workdir,
        })
    }

    pub fn options(&self) -> &OverlayOptions {
        &self.options
    }
}

impl FileSystem for OverlayFs {
    fn fs_type(&self) -> &'static str {
        "overlay"
    }

    fn root_inode(&self) -> Arc<dyn Inode> {
        self.root.clone()
    }

    fn statfs(&self) -> Result<StatFs, VfsError> {
        Ok(StatFs {
            magic: OVERLAYFS_SUPER_MAGIC,
            block_size: 4096,
            total_blocks: 0,
            free_blocks: 0,
            total_files: 0,
            free_files: 0,
            max_name_len: 255,
        })
    }

    fn cache_mode(&self) -> CacheMode {
        CacheMode::Revalidate
    }
}

// ------------------------------------------------------------------ Self-test

fn read_all(inode: &Arc<dyn Inode>) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 256];
    let mut off = 0u64;
    loop {
        let n = inode.read_at(off, &mut buf).expect("overlay read_at");
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
        off += n as u64;
    }
    out
}

pub fn self_test() {
    // Prepare stacked RamFs lower1 (high priority), lower2 (low priority), upper, work.
    let lower1_fs = RamFs::new();
    let lower2_fs = RamFs::new();
    let upper_fs = RamFs::new();
    let work_fs = RamFs::new();

    let lower1 = lower1_fs.root_inode();
    let lower2 = lower2_fs.root_inode();
    let upper = upper_fs.root_inode();
    let work = work_fs.root_inode();

    // Populate lower2.
    let f_l2 = lower2
        .create("base.txt", InodeKind::Regular, 0o644)
        .expect("l2 base.txt");
    f_l2.write_at(0, b"from-lower2").expect("write l2 base");
    let f_shadow_l2 = lower2
        .create("shared.txt", InodeKind::Regular, 0o644)
        .expect("l2 shared.txt");
    f_shadow_l2
        .write_at(0, b"lower2-version")
        .expect("write l2 shared");

    // Populate lower1 (shadows shared.txt, adds sub/nested.txt and dir/old.txt).
    let f_shadow_l1 = lower1
        .create("shared.txt", InodeKind::Regular, 0o644)
        .expect("l1 shared.txt");
    f_shadow_l1
        .write_at(0, b"lower1-version")
        .expect("write l1 shared");
    let l1_sub = lower1.mkdir("sub", 0o755).expect("l1 sub");
    let l1_nested = l1_sub
        .create("nested.txt", InodeKind::Regular, 0o644)
        .expect("l1 nested.txt");
    l1_nested
        .write_at(0, b"original-nested")
        .expect("write l1 nested");
    let l1_dir = lower1.mkdir("dir", 0o755).expect("l1 dir");
    let l1_old = l1_dir
        .create("old.txt", InodeKind::Regular, 0o644)
        .expect("l1 dir/old.txt");
    l1_old.write_at(0, b"stale-data").expect("write l1 old");

    // Populate upper with an extra file.
    let u_only = upper
        .create("upper_only.txt", InodeKind::Regular, 0o644)
        .expect("upper_only.txt");
    u_only
        .write_at(0, b"upper-initial")
        .expect("write upper_only");

    // Mount OverlayFs.
    let overlay = OverlayFs::new(OverlayOptions {
        lowerdirs: vec![lower1.clone(), lower2.clone()],
        upperdir: Some(upper.clone()),
        workdir: Some(work),
    })
    .expect("mount overlay");
    assert_eq!(overlay.fs_type(), "overlay");
    assert_eq!(overlay.cache_mode(), CacheMode::Revalidate);
    assert_eq!(
        overlay.statfs().expect("statfs").magic,
        OVERLAYFS_SUPER_MAGIC
    );

    let root = overlay.root_inode();

    // 1. Reading lower files & priority resolution.
    assert_eq!(
        read_all(&root.lookup("base.txt").expect("base.txt")),
        b"from-lower2"
    );
    assert_eq!(
        read_all(&root.lookup("shared.txt").expect("shared.txt")),
        b"lower1-version"
    );
    assert_eq!(
        read_all(&root.lookup("upper_only.txt").expect("upper_only.txt")),
        b"upper-initial"
    );

    // 2. Copy-up on write leaves lower completely untouched.
    let sub = root.lookup("sub").expect("overlay sub");
    let nested = sub.lookup("nested.txt").expect("overlay nested.txt");
    nested
        .write_at(0, b"copied-up-value")
        .expect("copy-up write");
    assert_eq!(read_all(&nested), b"copied-up-value");
    // Re-lookup through overlay sees copied-up contents.
    assert_eq!(
        read_all(
            &root
                .lookup("sub")
                .expect("sub")
                .lookup("nested.txt")
                .expect("nested")
        ),
        b"copied-up-value"
    );
    // Lower file must remain untouched!
    assert_eq!(read_all(&l1_nested), b"original-nested");
    // Upper now contains copied-up file.
    assert_eq!(
        read_all(
            &upper
                .lookup("sub")
                .expect("upper sub")
                .lookup("nested.txt")
                .expect("upper nested")
        ),
        b"copied-up-value"
    );

    // 3. Unlink creates whiteout hiding lower file without mutating lower.
    root.unlink("base.txt").expect("unlink base.txt");
    assert_eq!(root.lookup("base.txt").err(), Some(VfsError::NotFound));
    assert_eq!(read_all(&f_l2), b"from-lower2");

    // 4. Merged readdir deduplicates shared.txt and hides whiteout / .wh.* markers.
    let entries = root.readdir().expect("overlay readdir");
    let names: Vec<String> = entries
        .into_iter()
        .filter(|e| e.name != "." && e.name != "..")
        .map(|e| e.name)
        .collect();
    assert!(names.contains(&String::from("shared.txt")));
    assert!(names.contains(&String::from("upper_only.txt")));
    assert!(names.contains(&String::from("sub")));
    assert!(names.contains(&String::from("dir")));
    assert!(!names.contains(&String::from("base.txt")));
    assert!(!names.iter().any(|n| n.starts_with(WHITEOUT_PREFIX)));
    assert_eq!(
        names.iter().filter(|n| n.as_str() == "shared.txt").count(),
        1
    );

    // 5. Removing lower dir contents + rmdir creates whiteout; mkdir over whiteout creates opaque dir.
    let dir = root.lookup("dir").expect("overlay dir");
    assert!(dir.lookup("old.txt").is_ok());
    assert_eq!(root.rmdir("dir"), Err(VfsError::NotEmpty));
    dir.unlink("old.txt").expect("unlink dir/old.txt");
    assert_eq!(dir.lookup("old.txt").err(), Some(VfsError::NotFound));
    root.rmdir("dir").expect("rmdir dir");
    assert_eq!(root.lookup("dir").err(), Some(VfsError::NotFound));
    // Lower dir/old.txt still untouched!
    assert_eq!(read_all(&l1_old), b"stale-data");

    // Recreate dir over whiteout -> opaque directory must NOT expose lower's old.txt!
    let new_dir = root.mkdir("dir", 0o755).expect("mkdir opaque dir");
    assert_eq!(new_dir.lookup("old.txt").err(), Some(VfsError::NotFound));
    let new_dir_entries: Vec<String> = new_dir
        .readdir()
        .expect("opaque readdir")
        .into_iter()
        .filter(|e| e.name != "." && e.name != "..")
        .map(|e| e.name)
        .collect();
    assert!(new_dir_entries.is_empty());

    // Re-lookup from root still sees opaque dir with no old.txt!
    let relookup_dir = root.lookup("dir").expect("relookup opaque dir");
    assert_eq!(
        relookup_dir.lookup("old.txt").err(),
        Some(VfsError::NotFound)
    );
}
