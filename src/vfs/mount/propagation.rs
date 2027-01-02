//! Peer groups, one-way downstream propagation and mount namespace membership.
use super::*;

static NEXT_GROUP: AtomicU64 = AtomicU64::new(1);
pub(super) static NAMESPACES: SpinLock<Vec<Weak<RwLock<MountNamespace>>>> =
    SpinLock::new(Vec::new());

fn group() -> u64 {
    NEXT_GROUP.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone, Copy, Default)]
pub struct Propagation {
    pub shared: Option<u64>,
    pub master: Option<u64>,
    pub unbindable: bool,
}

impl Propagation {
    pub fn change(&mut self, kind: u64) {
        match kind {
            abi::MS_SHARED => {
                self.unbindable = false;
                self.shared.get_or_insert_with(group);
            }
            abi::MS_SLAVE => {
                self.master = self.shared.take().or(self.master);
                self.unbindable = false;
            }
            abi::MS_PRIVATE | abi::MS_UNBINDABLE => {
                *self = Self {
                    unbindable: kind == abi::MS_UNBINDABLE,
                    ..Self::default()
                };
            }
            _ => {}
        }
    }
}

pub(super) fn register(ns: &SharedMountNamespace) {
    let mut registry = NAMESPACES.lock();
    registry.retain(|n| n.strong_count() != 0);
    registry.push(Arc::downgrade(ns));
}

fn parent<'a>(ns: &'a MountNamespace, path: &str) -> Option<&'a MountEntry> {
    ns.mounts
        .iter()
        .find(|m| m.mount_point != path && path_is_under(path, &m.mount_point))
        .map(AsRef::as_ref)
}

/// Changing the last peer to a slave reattaches downstream receivers
/// to the previous upstream master. A lone shared mount becomes private.
pub(super) fn set_attributes(
    path: &str,
    prefix: &str,
    set: u64,
    clear: u64,
    recursive: bool,
    kind: u64,
) -> Result<(), VfsError> {
    let local = current_mount_namespace();
    let registry = NAMESPACES.lock();
    let namespaces: Vec<_> = registry.iter().filter_map(Weak::upgrade).collect();
    let here = namespaces
        .iter()
        .position(|n| Arc::ptr_eq(n, &local))
        .ok_or(VfsError::InvalidArgument)?;
    let mut tables: Vec<_> = namespaces.iter().map(|n| n.write()).collect();
    let ns = &mut tables[here];
    if !ns.mounts.iter().any(|m| m.mount_point == path) {
        return Err(VfsError::InvalidArgument);
    }
    if (set | clear) & abi::MS_RDONLY != 0 {
        let mut top = false;
        for m in &ns.mounts {
            if m.mount_point == path {
                if core::mem::replace(&mut top, true) {
                    continue;
                }
            } else if !recursive || !m.mount_point.starts_with(prefix) {
                continue;
            }
            let readonly = ((m.flags & !clear) | set) & abi::MS_RDONLY != 0;
            if m.fs.fixed_readonly().is_some_and(|fixed| fixed != readonly) {
                return Err(VfsError::NotSupported);
            }
        }
    }
    let mut former = Vec::new();
    let mut top = false;
    for entry in &mut ns.mounts {
        if entry.mount_point == path {
            if top {
                continue;
            }
            top = true;
        } else if !recursive || !entry.mount_point.starts_with(prefix) {
            continue;
        }
        let m = Arc::make_mut(entry);
        m.flags = (m.flags & !clear) | set;
        let old = m.propagation;
        m.propagation.change(kind);
        if let Some(group) = old.shared
            && m.propagation.shared.is_none()
        {
            former.push((group, old.master));
        }
    }
    let mut notify = alloc::vec![false;tables.len()];
    notify[here] = true;
    for (group, upstream) in former {
        if tables.iter().any(|ns| {
            ns.mounts
                .iter()
                .any(|m| m.propagation.shared == Some(group))
        }) {
            continue;
        }
        for (i, ns) in tables.iter_mut().enumerate() {
            for m in &mut ns.mounts {
                if m.propagation.master == Some(group) {
                    Arc::make_mut(m).propagation.master = upstream;
                    notify[i] = true;
                }
            }
        }
    }
    for (i, ns) in tables.iter_mut().enumerate() {
        if notify[i] {
            ns.event = ns.event.wrapping_add(1);
        }
    }
    drop(tables);
    drop(registry);
    MOUNT_GENERATION.fetch_add(1, Ordering::AcqRel);
    for (i, ns) in namespaces.iter().enumerate() {
        if notify[i] {
            crate::ipc::wake_object(Arc::as_ptr(ns));
        }
    }
    Ok(())
}

pub(super) fn relocate(src: &MountEntry, target: &str) -> Result<(), VfsError> {
    transact(target, Some(src.clone()), false, Some(src))?;
    Ok(())
}
pub(super) fn publish(
    path: &str,
    entry: Option<MountEntry>,
    detach: bool,
) -> Result<Vec<Arc<MountEntry>>, VfsError> {
    transact(path, entry, detach, None)
}

/// One transaction for all receivers. Keep namespace locks in registration
/// order. Drop replaced filesystems and wake pollers only after unlocking.
fn transact(
    path: &str,
    entry: Option<MountEntry>,
    detach: bool,
    moving: Option<&MountEntry>,
) -> Result<Vec<Arc<MountEntry>>, VfsError> {
    let local = current_mount_namespace();
    let mut removed = Vec::new();
    let mut changed = Vec::new();
    let registry = NAMESPACES.lock();
    let namespaces: Vec<_> = registry.iter().filter_map(Weak::upgrade).collect();
    let here = namespaces
        .iter()
        .position(|ns| Arc::ptr_eq(ns, &local))
        .ok_or(VfsError::InvalidArgument)?;
    let mut tables: Vec<_> = namespaces.iter().map(|ns| ns.write()).collect();
    let source = &tables[here];
    let old = source
        .mounts
        .iter()
        .find(|m| m.mount_point == path)
        .cloned();
    if entry.is_none() && old.is_none() {
        return Err(VfsError::InvalidArgument);
    }
    let base = parent(source, path);
    let shared = base.and_then(|p| p.propagation.shared);
    let mut descendants = Vec::new();
    if let Some(src) = moving {
        if !source
            .mounts
            .iter()
            .any(|m| m.id == src.id && m.mount_point == src.mount_point)
            || parent(source, &src.mount_point).is_some_and(|p| p.propagation.shared.is_some())
        {
            return Err(VfsError::InvalidArgument);
        }
        for m in &source.mounts {
            if m.mount_point != src.mount_point && path_is_under(&m.mount_point, &src.mount_point) {
                let mut child = (**m).clone();
                if shared.is_some() {
                    if child.propagation.unbindable {
                        return Err(VfsError::InvalidArgument);
                    }
                    child.propagation.change(abi::MS_SHARED);
                }
                descendants.push(child);
            }
        }
    }
    let mut origin = entry
        .as_ref()
        .map_or(Propagation::default(), |e| e.propagation);
    let mut targets = Vec::new();
    if let Some(peer) = shared {
        if origin.unbindable {
            return Err(VfsError::InvalidArgument);
        }
        if entry.is_some() {
            origin.change(abi::MS_SHARED);
        }
        // Traverse downstream edges once. Peers of a shared slave receive
        // the same new group, whose master is the upstream child group.
        let base = base.unwrap();
        let mut groups = alloc::vec![(peer, origin)];
        let mut cursor = 0;
        while cursor < groups.len() {
            let (id, child) = groups[cursor];
            cursor += 1;
            for (idx, table) in tables.iter().enumerate() {
                for m in &table.mounts {
                    let prop = m.propagation;
                    let role = if prop.shared == Some(id) {
                        child
                    } else if prop.master == Some(id) {
                        if let Some(next) = prop.shared {
                            if !groups.iter().any(|(g, _)| *g == next) {
                                groups.push((
                                    next,
                                    Propagation {
                                        shared: Some(group()),
                                        master: child.shared,
                                        unbindable: false,
                                    },
                                ));
                            }
                            continue;
                        }
                        Propagation {
                            master: child.shared,
                            ..Default::default()
                        }
                    } else {
                        continue;
                    };
                    let inside = rebase(path, &base.mount_point, &base.root);
                    if !path_is_under(&inside, &m.root) {
                        continue;
                    }
                    let target = rebase(&inside, &m.root, &m.mount_point);
                    if parent(table, &target).is_none_or(|p| p.id != m.id) {
                        continue;
                    }
                    if !targets.iter().any(|(i, p, _)| *i == idx && *p == target) {
                        targets.push((idx, target, role));
                    }
                }
            }
        }
    } else {
        targets.push((here, String::from(path), origin));
    }
    if !targets.iter().any(|(i, p, _)| *i == here && p == path) {
        return Err(VfsError::InvalidArgument);
    }
    if entry.is_none()
        && !detach
        && targets.iter().any(|(i, p, _)| {
            tables[*i]
                .mounts
                .iter()
                .any(|m| m.mount_point != *p && path_is_under(&m.mount_point, p))
        })
    {
        return Err(VfsError::Busy);
    }
    if let Some(src) = moving {
        let ns = &mut tables[here];
        ns.mounts
            .retain(|m| !path_is_under(&m.mount_point, &src.mount_point));
        ns.mounts.extend(src.covered.iter().cloned());
    }
    for (i, point, prop) in targets {
        let ns = &mut tables[i];
        let found = ns.mounts.iter().position(|m| m.mount_point == point);
        if let Some(e) = &entry {
            let mut child = e.clone();
            child.mount_point = point.clone();
            child.propagation = prop;
            let original = moving.is_some() && i == here && point == path;
            if !original {
                child.id = NEXT_MOUNT_ID.fetch_add(1, Ordering::Relaxed);
            }
            child.covered.clear();
            for m in core::mem::take(&mut ns.mounts) {
                if path_is_under(&m.mount_point, &point)
                    && !matches!(m.fs_type, "autofs" | "autofs4")
                {
                    child.covered.push(m);
                } else {
                    ns.mounts.push(m);
                }
            }
            if let Some(src) = moving {
                for desc in &descendants {
                    let mut copy = desc.clone();
                    copy.mount_point = rebase(&copy.mount_point, &src.mount_point, &point);
                    if !original {
                        copy.id = NEXT_MOUNT_ID.fetch_add(1, Ordering::Relaxed);
                    }
                    ns.mounts.push(Arc::new(copy));
                }
            }
            ns.mounts.insert(0, Arc::new(child));
            ns.mounts
                .sort_by_key(|m| core::cmp::Reverse(m.mount_point.len()));
        } else if let Some(index) = found {
            if !Arc::ptr_eq(&ns.mounts[index].sb, &old.as_ref().unwrap().sb) {
                continue;
            }
            let detached = ns.mounts.remove(index);
            if detach {
                let mut j = 0;
                while j < ns.mounts.len() {
                    let p = &ns.mounts[j].mount_point;
                    if *p != point && path_is_under(p, &point) {
                        removed.push(ns.mounts.remove(j));
                    } else {
                        j += 1;
                    }
                }
            }
            ns.mounts.extend(detached.covered.iter().cloned());
            ns.mounts
                .sort_by_key(|m| core::cmp::Reverse(m.mount_point.len()));
            removed.push(detached);
        } else {
            continue;
        }
        ns.event = ns.event.wrapping_add(1);
        changed.push(i);
    }
    drop(tables);
    drop(registry);
    MOUNT_GENERATION.fetch_add(1, Ordering::AcqRel);
    for i in changed {
        crate::ipc::wake_object(Arc::as_ptr(&namespaces[i]));
    }
    Ok(removed)
}
