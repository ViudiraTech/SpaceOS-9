//! Path arguments, scoped traversal, symlink handling and directory enumeration.

use super::*;

/// An absolute path, and the directory from which it is walked: that of the
/// working directory or `dirfd` for a relative pathname. What leads to that
/// directory was settled when it was opened, and need not be accessible any
/// more.
#[derive(Clone)]
pub struct AtPath {
    pub(super) path: String,
    pub(super) origin: Option<String>,
    pub(super) detached: Option<Arc<MountEntry>>,
}

impl From<&str> for AtPath {
    fn from(path: &str) -> Self {
        Self {
            path: String::from(path),
            origin: None,
            detached: None,
        }
    }
}

impl AtPath {
    /// Another path that is walked from the same place.
    pub fn with<'a>(&'a self, path: &'a str) -> PathRef<'a> {
        PathRef::from(self).with(path)
    }
}

impl core::ops::Deref for AtPath {
    type Target = str;

    fn deref(&self) -> &str {
        &self.path
    }
}

/// Borrowed form of [`AtPath`]. A plain string is walked from the root.
#[derive(Clone, Copy)]
pub struct PathRef<'a> {
    pub(super) path: &'a str,
    pub(super) origin: Option<&'a str>,
    pub(super) detached: Option<&'a Arc<MountEntry>>,
}

impl<'a> From<&'a AtPath> for PathRef<'a> {
    fn from(at: &'a AtPath) -> Self {
        Self {
            path: &at.path,
            origin: at.origin.as_deref(),
            detached: at.detached.as_ref(),
        }
    }
}

impl<'a> From<&'a str> for PathRef<'a> {
    fn from(path: &'a str) -> Self {
        Self {
            path,
            origin: None,
            detached: None,
        }
    }
}

impl<'a> From<&'a String> for PathRef<'a> {
    fn from(path: &'a String) -> Self {
        Self::from(path.as_str())
    }
}

impl<'a> PathRef<'a> {
    /// Another path that is walked from the same place.
    pub(super) fn with<'b>(&self, path: &'b str) -> PathRef<'b>
    where
        'a: 'b,
    {
        PathRef {
            path,
            origin: self.origin,
            detached: self.detached,
        }
    }
}

/// Resolve `dirfd` and user `path` into a normalized absolute path.
pub fn resolve_at_path(dirfd: i32, user_path: &str) -> Result<AtPath, VfsError> {
    let (mut resolved, origin, detached) = resolve_at_path_lexical(dirfd, user_path)?;
    // POSIX/Linux: a pathname that ends in '/' (or "/.") names a directory
    // and its last component is followed even by lstat(2), readlink(2) or
    // O_NOFOLLOW. Keep the slash so `lookup_abs_opts` can apply that rule.
    if trailing_slash(user_path) && !resolved.ends_with('/') {
        resolved.push('/');
    }
    Ok(AtPath {
        path: resolved,
        origin,
        detached,
    })
}

/// Whether a user pathname requires a directory: it ends in '/', "/." or is
/// ".", which Linux resolves with LOOKUP_FOLLOW | LOOKUP_DIRECTORY.
pub fn trailing_slash(user_path: &str) -> bool {
    user_path.ends_with('/') || user_path.ends_with("/.") || user_path == "."
}

fn resolve_at_path_lexical(
    dirfd: i32,
    user_path: &str,
) -> Result<(String, Option<String>, Option<Arc<MountEntry>>), VfsError> {
    if user_path.is_empty() {
        return Err(VfsError::NotFound);
    }
    let root = current_root();
    if user_path.starts_with('/') {
        return Ok((normalize_rooted(user_path, &root), None, None));
    }
    if dirfd == abi::AT_FDCWD {
        let scoped = LookupOptions {
            root: root.clone(),
            ..LookupOptions::default()
        };
        let cwd = current_cwd();
        let resolved = normalize_scoped(&cwd, user_path, &scoped)?;
        return Ok((resolved, Some(cwd), None));
    }
    if dirfd < 0 {
        return Err(VfsError::BadFileDescriptor);
    }
    let file = current_fd_table()
        .read()
        .get(dirfd as usize)
        .ok_or(VfsError::BadFileDescriptor)?
        .file;
    if file.kind()? != InodeKind::Directory {
        return Err(VfsError::NotADirectory);
    }
    let mut origin = file.abs_path.clone();
    let mut detached = None;
    if let Some(saved) = &file.mount {
        let ns = current_mount_namespace();
        let ns = ns.read();
        if let Some(mount) = ns.mounts.iter().find(|mount| mount.id == saved.id) {
            origin = rebase(&origin, &saved.mount_point, &mount.mount_point);
        } else {
            detached = Some(saved.clone());
        }
    }
    let floor = detached.as_ref().map_or(&root, |m| &m.mount_point).clone();
    let scoped = LookupOptions {
        anchor: detached.as_ref().map(|_| floor.clone()),
        in_root: detached.is_some(),
        root: floor,
        ..LookupOptions::default()
    };
    let resolved = normalize_scoped(&origin, user_path, &scoped)?;
    Ok((resolved, Some(origin), detached))
}

/// Path-resolution policy used by `openat(2)`, `openat2(2)` and the security
/// helpers. `anchor` is the directory used as `/` for `RESOLVE_IN_ROOT` and as
/// the containment root for `RESOLVE_BENEATH`.
#[derive(Clone, Debug)]
pub struct LookupOptions {
    pub root: String,
    pub follow_final: bool,
    pub no_symlinks: bool,
    pub no_xdev: bool,
    pub no_magiclinks: bool,
    pub anchor: Option<String>,
    pub in_root: bool,
    pub beneath: bool,
    pub xdev_start: Option<u64>,
    pub allow_final_symlink: bool,
    /// Check permissions with the real instead of the filesystem IDs.
    pub real_ids: bool,
}

impl Default for LookupOptions {
    fn default() -> Self {
        Self {
            root: String::from("/"),
            follow_final: true,
            no_symlinks: false,
            no_xdev: false,
            no_magiclinks: false,
            anchor: None,
            in_root: false,
            beneath: false,
            xdev_start: None,
            allow_final_symlink: false,
            real_ids: false,
        }
    }
}

pub(super) fn path_is_under(path: &str, root: &str) -> bool {
    if root == "/" {
        return path.starts_with('/');
    }
    path == root
        || path
            .strip_prefix(root)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Normalize `path` relative to the containing directory `parent`. When
/// `opts.in_root` is set, `opts.anchor` acts as `/` and `..` is clamped there;
/// when `opts.beneath` is set, escaping the anchor is EXDEV (Linux
/// RESOLVE_BENEATH). Normal relative paths may still climb to the real `/`.
pub fn normalize_scoped(
    parent: &str,
    path: &str,
    opts: &LookupOptions,
) -> Result<String, VfsError> {
    if path.is_empty() {
        return Err(VfsError::NotFound);
    }
    if path.starts_with('/') && opts.beneath {
        return Err(VfsError::CrossDevice);
    }
    if path.starts_with('/') && !opts.in_root {
        return Ok(normalize_rooted(path, &opts.root));
    }

    let scoped = opts.in_root || opts.beneath;
    let anchor = opts.anchor.as_deref().unwrap_or("/");
    let chroot = normalize_path("/", &opts.root);
    let clamp = if scoped {
        anchor.split('/').filter(|part| !part.is_empty()).count()
    } else if path_is_under(parent, &chroot) && chroot != "/" {
        chroot.split('/').filter(|part| !part.is_empty()).count()
    } else {
        0
    };
    let base = if path.starts_with('/') && opts.in_root {
        anchor
    } else {
        parent
    };
    let mut stack: Vec<&str> = base.split('/').filter(|part| !part.is_empty()).collect();
    if stack.len() < clamp {
        return Err(VfsError::CrossDevice);
    }
    let mut pieces = path.split('/');
    if path.starts_with('/') {
        pieces.next();
    }
    for part in pieces {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            if stack.len() > clamp {
                stack.pop();
            } else if opts.beneath {
                return Err(VfsError::CrossDevice);
            }
            continue;
        }
        stack.push(part);
    }
    let mut out = String::from("/");
    for (index, segment) in stack.iter().enumerate() {
        if index > 0 {
            out.push('/');
        }
        out.push_str(segment);
    }
    if opts.beneath && !path_is_under(&out, anchor) {
        return Err(VfsError::CrossDevice);
    }
    Ok(out)
}

/// Resolve `path` (relative to `anchor`, or absolute for IN_ROOT) under an
/// explicit scope and look it up. Used by openat2(2).
pub fn lookup_at(
    anchor: &str,
    path: &str,
    opts: &LookupOptions,
) -> Result<(Arc<dyn Inode>, String), VfsError> {
    if path.is_empty() {
        return Err(VfsError::NotFound);
    }
    let mut scoped = opts.clone();
    if scoped.root.is_empty() {
        scoped.root = current_root();
    }
    let anchor = normalize_path("/", anchor);
    scoped.anchor = Some(anchor.clone());
    if opts.no_xdev && scoped.xdev_start.is_none() {
        scoped.xdev_start = Some(find_mount(&anchor)?.0.id);
    }
    let mut real = normalize_scoped(&anchor, path, &scoped)?;
    if let Some(root) = scoped.anchor.as_deref()
        && (scoped.in_root || scoped.beneath)
        && !path_is_under(&real, root)
    {
        return Err(VfsError::CrossDevice);
    }
    if trailing_slash(path) && !real.ends_with('/') {
        real.push('/');
    }
    // An absolute path starts at the root, which is the anchor for IN_ROOT.
    let origin = (scoped.in_root || !path.starts_with('/')).then_some(&*anchor);
    lookup_abs_opts(
        PathRef {
            path: &real,
            origin,
            detached: None,
        },
        &scoped,
    )
}

/// Look up an inode by normalized absolute path, crossing mount points and resolving symlinks.
///
/// Every directory on the way has to be searchable for the current task.
pub fn lookup_abs<'a>(
    abs_path: impl Into<PathRef<'a>>,
    follow_final_symlink: bool,
) -> Result<(Arc<dyn Inode>, String), VfsError> {
    lookup_abs_opts(
        abs_path,
        &LookupOptions {
            root: current_root(),
            follow_final: follow_final_symlink,
            ..LookupOptions::default()
        },
    )
}

/// Look up an absolute path with explicit resolution policy.
pub fn lookup_abs_opts<'a>(
    abs_path: impl Into<PathRef<'a>>,
    opts: &LookupOptions,
) -> Result<(Arc<dyn Inode>, String), VfsError> {
    lookup_with_mount(abs_path.into(), opts).map(|(inode, path, _)| (inode, path))
}

pub(super) type LocatedInode = (Arc<dyn Inode>, String, Arc<MountEntry>);

// Linux namei path_init starts relative lookups at the actual directory FD
// (or cwd), even if it was acquired before chroot. Absolute name lookups
// still use the process root, and explicit openat2 scopes retain their checks.
pub(super) fn walk_root<'a>(opts: &'a LookupOptions, origin: Option<&str>, path: &str) -> &'a str {
    // Explicit openat2 scopes already resolved against `opts.anchor`, not `opts.root`.
    if opts.in_root || opts.beneath {
        return "/";
    }
    if path_is_under(path, &opts.root) || origin.is_none_or(|base| path_is_under(base, &opts.root))
    {
        &opts.root
    } else {
        "/"
    }
}

pub(super) fn lookup_with_mount(
    at: PathRef<'_>,
    opts: &LookupOptions,
) -> Result<LocatedInode, VfsError> {
    let norm = rooted(
        at.path,
        at.detached
            .map_or_else(|| walk_root(opts, at.origin, at.path), |m| &m.mount_point),
    );
    let xdev_start = if opts.no_xdev {
        Some(opts.xdev_start.unwrap_or(find_mount(&norm)?.0.id))
    } else {
        None
    };
    let subject = if opts.real_ids {
        Subject::real()
    } else {
        Subject::current()
    };
    let subject = subject.filter(|subject| !subject.searches_all());
    let walk = Walk {
        opts,
        subject: subject.as_ref(),
        xdev_start,
        detached: at.detached,
    };
    let origin = at.origin.unwrap_or(&opts.root);
    // A trailing slash (kept by `resolve_at_path`) follows the final symlink
    // and requires a directory, as Linux LOOKUP_FOLLOW | LOOKUP_DIRECTORY.
    if at.path.len() > 1 && at.path.ends_with('/') && norm != "/" {
        let mut directory = opts.clone();
        directory.follow_final = true;
        let walk = Walk {
            opts: &directory,
            ..walk
        };
        let found = walk.run(&norm, origin, 0)?;
        if found.0.metadata()?.kind != InodeKind::Directory {
            return Err(VfsError::NotADirectory);
        }
        return Ok(found);
    }
    walk.run(&norm, origin, 0)
}

/// Length of the path of the deepest directory that contains, or is, both
/// paths; zero for the root.
fn common_directory(a: &str, b: &str) -> usize {
    let mut length = 0;
    for (a, b) in a.split('/').zip(b.split('/')).skip(1) {
        if a != b || a.is_empty() {
            break;
        }
        length += 1 + a.len();
    }
    length
}

#[derive(Clone, Copy)]
struct Walk<'a> {
    opts: &'a LookupOptions,
    /// Whose permission to search directories matters, if anyone's.
    subject: Option<&'a Subject>,
    xdev_start: Option<u64>,
    detached: Option<&'a Arc<MountEntry>>,
}

impl Walk<'_> {
    fn may_search(&self, directory: &Arc<dyn Inode>) -> Result<(), VfsError> {
        match self.subject {
            Some(subject) => {
                subject.check(&**directory, &directory.metadata()?, permission::MAY_EXEC)
            }
            None => Ok(()),
        }
    }

    /// Check the directories that lead from `origin` to a mount point. They
    /// belong to other mounts, and `run` does not come by them.
    fn may_reach(&self, mount: &MountEntry, origin: usize, depth: usize) -> Result<(), VfsError> {
        if self.subject.is_none() || mount.mount_point.len() <= origin || mount.mount_point == "/" {
            return Ok(());
        }
        let (parent, _) = split_parent_name(&mount.mount_point).ok_or(VfsError::NotFound)?;
        let plain = LookupOptions {
            root: self.opts.root.clone(),
            ..LookupOptions::default()
        };
        let walk = Walk {
            opts: &plain,
            subject: self.subject,
            xdev_start: None,
            detached: None,
        };
        let (directory, _, _) = walk.run(&parent, &mount.mount_point[..origin], depth + 1)?;
        self.may_search(&directory)
    }

    /// Look up `abs_path`, starting in `origin` as far as permissions go.
    fn run(&self, abs_path: &str, origin: &str, depth: usize) -> Result<LocatedInode, VfsError> {
        let Self {
            opts, xdev_start, ..
        } = *self;
        if depth > MAX_SYMLINK_DEPTH {
            return Err(VfsError::TooManySymlinks);
        }
        let norm = rooted(
            abs_path,
            self.detached.map_or_else(
                || walk_root(opts, Some(origin), abs_path),
                |m| &m.mount_point,
            ),
        );
        let (mount, rel) = if let Some(mount) = self.detached {
            let rel = norm[mount.mount_point.len()..].trim_start_matches('/');
            ((*mount).clone(), rel)
        } else {
            find_mount(&norm)?
        };
        if let Some(start) = xdev_start
            && mount.id != start
        {
            return Err(VfsError::CrossDevice);
        }
        let origin = common_directory(origin, &norm);
        if self.detached.is_none() {
            self.may_reach(&mount, origin, depth)?;
        }
        if (mount.fs_type == "autofs" || mount.fs_type == "autofs4")
            && (!rel.is_empty() || opts.follow_final)
            && autofs::maybe_trigger_direct(&mount)?
        {
            let (re_mount, _) = find_mount(&norm)?;
            if re_mount.id != mount.id {
                return self.run(&norm, &norm[..origin], depth + 1);
            }
        }
        if rel.is_empty() {
            let root = match &mount.root_dir {
                Some((root, _)) => root.clone(),
                None => mount.fs.root_inode(),
            };
            return Ok((root, norm.into_owned(), mount));
        }

        // Dentries belong to the superblock, not to this mount.
        let sb = mount.sb.id;
        let (mut current, mut current_ino) = match &mount.root_dir {
            Some((root, ino)) => (root.clone(), *ino),
            None => (mount.fs.root_inode(), 0),
        };
        // `norm` has no empty components, so its slashes delimit the names.
        let mut start = norm.len() - rel.len();
        loop {
            let end = norm[start..]
                .find('/')
                .map_or(norm.len(), |length| start + length);
            let name = &norm[start..end];
            let is_last = end == norm.len();
            // `current` is the directory in front of the slash.
            if start > origin {
                self.may_search(&current)?;
            }
            let next = if mount.root_dir.is_some() {
                walk_cached(sb, &current, current_ino, name)?
            } else {
                // Procfs/sysfs/devtmpfs generate entries from live kernel state;
                // never serve a stale namespace object from the cache.
                let inode = current.lookup(name)?;
                let meta = inode.metadata()?;
                dcache::Entry {
                    inode,
                    ino: meta.ino,
                    kind: meta.kind,
                }
            };
            if next.kind == InodeKind::Symlink {
                if opts.no_symlinks && !(is_last && !opts.follow_final && opts.allow_final_symlink)
                {
                    return Err(VfsError::TooManySymlinks);
                }
                if opts.no_magiclinks && mount.fs_type == "proc" {
                    return Err(VfsError::TooManySymlinks);
                }
                if is_last && !opts.follow_final {
                    return Ok((next.inode, norm.into_owned(), mount));
                }
                if procfs::SYMLINKS.get() != 0
                    && let Some(task) = sched::current()
                {
                    let owner = next.inode.metadata()?.uid;
                    if task.credentials().fsuid != owner {
                        let dir = current.metadata()?;
                        if dir.mode & 0o1002 == 0o1002 && dir.uid != owner {
                            return Err(VfsError::PermissionDenied);
                        }
                    }
                }
                let rest = if is_last { "" } else { &norm[end + 1..] };
                if let Some((magic_inode, magic_path)) = next.inode.magic_target()? {
                    if is_last {
                        let target_mount = find_mount(&magic_path).map_or(mount, |(m, _)| m);
                        return Ok((magic_inode, magic_path, target_mount));
                    }
                    let combined = format!("{}/{}", magic_path.trim_end_matches('/'), rest);
                    return Walk {
                        detached: None,
                        ..*self
                    }
                    .run(&combined, &magic_path, depth + 1);
                }
                let target = next.inode.readlink()?;
                // An absolute target starts over, others go on from here.
                let mut from = if start == 1 { "/" } else { &norm[..start - 1] };
                let mut resolved = if target.starts_with('/') {
                    if opts.beneath {
                        return Err(VfsError::CrossDevice);
                    }
                    if opts.in_root {
                        from = opts.anchor.as_deref().unwrap_or("/");
                        normalize_scoped(from, &target, opts)?
                    } else {
                        from = &opts.root;
                        normalize_rooted(&target, &opts.root)
                    }
                } else {
                    normalize_scoped(from, &target, opts)?
                };
                if let Some(root) = opts.anchor.as_deref()
                    && (opts.in_root || opts.beneath)
                    && !path_is_under(&resolved, root)
                {
                    return Err(VfsError::CrossDevice);
                }
                if !rest.is_empty() {
                    resolved = normalize_scoped(&resolved, rest, opts)?;
                }
                let detached = self.detached.filter(|mount| {
                    !target.starts_with('/') && path_is_under(&resolved, &mount.mount_point)
                });
                return Walk { detached, ..*self }.run(&resolved, from, depth + 1);
            }
            if is_last {
                return Ok((next.inode, norm.into_owned(), mount));
            }
            (current, current_ino) = (next.inode, next.ino);
            start = end + 1;
        }
    }
}

/// Look up `name` in a directory whose filesystem allows caching names.
fn walk_cached(
    sb: u64,
    directory: &Arc<dyn Inode>,
    directory_ino: u64,
    name: &str,
) -> Result<dcache::Entry, VfsError> {
    let key = dcache::DentryKey::new(sb, directory_ino, name);
    let snapshot = match dcache::lookup(&key) {
        dcache::Lookup::Positive(entry) => return Ok(entry),
        dcache::Lookup::Negative => return Err(VfsError::NotFound),
        dcache::Lookup::Miss(snapshot) => snapshot,
    };
    let fresh = match directory.lookup(name) {
        Ok(inode) => inode,
        Err(error) => {
            if error == VfsError::NotFound {
                dcache::insert_negative(&key, snapshot);
            }
            return Err(error);
        }
    };
    let meta = fresh.metadata()?;
    let entry = dcache::Entry {
        inode: dcache::icache_intern(sb, meta.ino, fresh),
        ino: meta.ino,
        kind: meta.kind,
    };
    dcache::insert_positive(&key, entry.clone(), snapshot);
    Ok(entry)
}

/// Read directory entries and merge any child mount points directly under `abs_path`.
pub fn readdir_with_mounts(
    abs_path: &str,
    inode: &Arc<dyn Inode>,
) -> Result<Vec<DirEntry>, VfsError> {
    let mut entries = inode.readdir()?;
    let norm = normalize_path("/", abs_path);
    let prefix = if norm == "/" {
        String::from("/")
    } else {
        format!("{}/", norm)
    };

    for m in list_mounts() {
        if m.mount_point == "/" || m.mount_point == norm {
            continue;
        }
        if let Some(rest) = m.mount_point.strip_prefix(prefix.as_str())
            && !rest.is_empty()
            && !rest.contains('/')
            && !entries.iter().any(|e| e.name == rest)
        {
            entries.push(DirEntry {
                ino: 9999,
                name: String::from(rest),
                kind: InodeKind::Directory,
            });
        }
    }

    Ok(entries)
}
