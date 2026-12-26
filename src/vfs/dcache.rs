/*
 *
 *       src/vfs/dcache.rs
 *       Dentry and inode cache with Linux-style lookup and invalidation
 *
 *       2026/10/25 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Dentry and inode caches.
//!
//! The cache follows the Linux VFS model at the level this kernel needs:
//! positive and negative dentries keyed by `(superblock, parent inode, name)`,
//! inode identity keyed by `(superblock, inode number)`, and explicit
//! invalidation when namespaces change. Because a dentry names its parent and
//! not a path, renaming a directory leaves everything below it valid.
//!
//! Both caches are hash tables whose buckets have their own reader-writer
//! locks, so lookups of different names do not meet, and a hit neither
//! allocates nor writes anything but a flag. That flag gives an entry a second
//! chance when the clock hand comes by to shrink the cache. Filesystem I/O
//! never runs while a bucket is locked; evicted inodes are dropped after it is
//! released.
//!
//! A lookup that misses asks the filesystem and then fills the cache, and the
//! answer may be out of date by then. `Snapshot` detects that: every
//! invalidation starts a new epoch, and only answers of the current one are
//! cached.

use alloc::{
    boxed::Box,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use super::{Inode, InodeKind};
use crate::sync::RwLock;

/// Bound the caches independently of the physical page allocator.  Linux
/// scales these with available memory and a shrinker; a fixed ceiling keeps
/// this kernel's footprint predictable while remaining reclaimable.
const MAX_DENTRIES: usize = 8192;
const MAX_INODES: usize = 8192;
const BUCKETS: usize = 256;

#[derive(Clone, Copy)]
pub struct DentryKey<'a> {
    mount: u64,
    parent: u64,
    name: &'a str,
}

impl<'a> DentryKey<'a> {
    pub fn new(mount: u64, parent: u64, name: &'a str) -> Self {
        Self {
            mount,
            parent,
            name,
        }
    }

    fn hash(&self) -> u64 {
        let mut hash = mix(mix(seed(), self.mount), self.parent);
        let mut chunks = self.name.as_bytes().chunks_exact(8);
        for chunk in &mut chunks {
            hash = mix(hash, u64::from_le_bytes(chunk.try_into().unwrap()));
        }
        let mut rest = [0; 8];
        rest[..chunks.remainder().len()].copy_from_slice(chunks.remainder());
        mix(
            hash,
            u64::from_le_bytes(rest) ^ (self.name.len() as u64) << 56,
        )
    }
}

fn mix(hash: u64, value: u64) -> u64 {
    // Folded multiplication: every input bit reaches the whole result.
    let product = u128::from(hash ^ value) * 0x9E37_79B9_7F4A_7C15;
    (product as u64) ^ (product >> 64) as u64
}

/// Differs between boots, so that names cannot be chosen to share a bucket.
fn seed() -> u64 {
    static SEED: AtomicU64 = AtomicU64::new(0);
    let seed = SEED.load(Ordering::Relaxed);
    if seed != 0 {
        return seed;
    }
    let mut bytes = [0; 8];
    crate::random::get_random_bytes(&mut bytes);
    let fresh = u64::from_ne_bytes(bytes) | 1;
    match SEED.compare_exchange(0, fresh, Ordering::Relaxed, Ordering::Relaxed) {
        Ok(_) => fresh,
        Err(current) => current,
    }
}

/// What a path walk needs to know about a component.
#[derive(Clone)]
pub struct Entry {
    pub inode: Arc<dyn Inode>,
    pub ino: u64,
    pub kind: InodeKind,
}

pub enum Lookup {
    Positive(Entry),
    Negative,
    /// Not known. The snapshot goes with the answer of the filesystem.
    Miss(Snapshot),
}

/// The state of the namespaces before a filesystem was asked.
#[derive(Clone, Copy)]
pub struct Snapshot(u64);

/// Counts invalidations.
static EPOCH: AtomicU64 = AtomicU64::new(0);

/// Cached answers up to now may be wrong. Call after changing the filesystem
/// and before touching the buckets.
fn new_epoch() {
    EPOCH.fetch_add(1, Ordering::SeqCst);
}

impl Snapshot {
    /// Must be called with the bucket locked: an invalidation that starts later
    /// then finds what is put there.
    fn is_current(self) -> bool {
        EPOCH.load(Ordering::SeqCst) == self.0
    }
}

struct Dentry {
    hash: u64,
    mount: u64,
    parent: u64,
    name: Box<str>,
    entry: Option<Entry>,
    referenced: AtomicBool,
}

impl Dentry {
    fn matches(&self, hash: u64, key: &DentryKey<'_>) -> bool {
        self.hash == hash
            && self.parent == key.parent
            && self.mount == key.mount
            && *self.name == *key.name
    }
}

struct CachedInode {
    mount: u64,
    ino: u64,
    inode: Weak<dyn Inode>,
    referenced: AtomicBool,
}

/// A hash table of `T` that evicts by the clock algorithm.
struct Table<T: 'static> {
    buckets: [RwLock<Vec<T>>; BUCKETS],
    count: AtomicUsize,
    hand: AtomicUsize,
}

impl<T> Table<T> {
    const fn new() -> Self {
        Self {
            buckets: [const { RwLock::new(Vec::new()) }; BUCKETS],
            count: AtomicUsize::new(0),
            hand: AtomicUsize::new(0),
        }
    }

    fn bucket(&self, hash: u64) -> &RwLock<Vec<T>> {
        &self.buckets[(hash >> 32) as usize % BUCKETS]
    }

    /// Remove what `matches` from one bucket.
    fn remove(&self, bucket: &RwLock<Vec<T>>, matches: impl Fn(&T) -> bool) {
        if !bucket.read().iter().any(&matches) {
            return;
        }
        let mut removed = Vec::new();
        let mut entries = bucket.write();
        let mut index = 0;
        while index < entries.len() {
            if matches(&entries[index]) {
                removed.push(entries.swap_remove(index));
            } else {
                index += 1;
            }
        }
        drop(entries);
        self.count.fetch_sub(removed.len(), Ordering::Relaxed);
    }

    fn remove_everywhere(&self, matches: impl Fn(&T) -> bool) {
        for bucket in &self.buckets {
            self.remove(bucket, &matches);
        }
    }

    /// Evict until at most `limit` entries are left, sparing those used since
    /// the hand last came by.
    fn shrink(&self, limit: usize, referenced: impl Fn(&T) -> &AtomicBool) {
        // In the second round nothing is referenced any more.
        for _ in 0..2 * BUCKETS {
            let excess = self.count.load(Ordering::Relaxed).saturating_sub(limit);
            if excess == 0 {
                return;
            }
            let index = self.hand.fetch_add(1, Ordering::Relaxed) % BUCKETS;
            let mut evicted = Vec::new();
            let mut entries = self.buckets[index].write();
            let mut index = 0;
            while index < entries.len() && evicted.len() < excess {
                if referenced(&entries[index]).swap(false, Ordering::Relaxed) {
                    index += 1;
                } else {
                    evicted.push(entries.swap_remove(index));
                }
            }
            drop(entries);
            self.count.fetch_sub(evicted.len(), Ordering::Relaxed);
        }
    }
}

static DENTRIES: Table<Dentry> = Table::new();
static INODES: Table<CachedInode> = Table::new();

/// Set the flag, but do not write to a shared cache line for nothing.
fn touch(referenced: &AtomicBool) {
    if !referenced.load(Ordering::Relaxed) {
        referenced.store(true, Ordering::Relaxed);
    }
}

pub fn lookup(key: &DentryKey<'_>) -> Lookup {
    let hash = key.hash();
    let entries = DENTRIES.bucket(hash).read();
    match entries.iter().find(|dentry| dentry.matches(hash, key)) {
        Some(dentry) => {
            touch(&dentry.referenced);
            match &dentry.entry {
                Some(entry) => Lookup::Positive(entry.clone()),
                None => Lookup::Negative,
            }
        }
        None => Lookup::Miss(Snapshot(EPOCH.load(Ordering::SeqCst))),
    }
}

fn insert(key: &DentryKey<'_>, entry: Option<Entry>, snapshot: Snapshot) {
    let hash = key.hash();
    let dentry = Dentry {
        hash,
        mount: key.mount,
        parent: key.parent,
        name: key.name.into(),
        entry,
        referenced: AtomicBool::new(true),
    };
    let mut entries = DENTRIES.bucket(hash).write();
    if !snapshot.is_current() {
        // Declared before the guard, `dentry` is dropped after it.
        return;
    }
    let replaced = match entries.iter_mut().find(|other| other.matches(hash, key)) {
        Some(other) => Some(core::mem::replace(other, dentry)),
        None => {
            entries.push(dentry);
            None
        }
    };
    drop(entries);
    if replaced.is_none() {
        DENTRIES.count.fetch_add(1, Ordering::Relaxed);
        DENTRIES.shrink(MAX_DENTRIES, |dentry| &dentry.referenced);
    }
}

/// Cache what the filesystem found after a `Miss`.
pub fn insert_positive(key: &DentryKey<'_>, entry: Entry, snapshot: Snapshot) {
    insert(key, Some(entry), snapshot);
}

/// Cache that the filesystem found nothing after a `Miss`.
pub fn insert_negative(key: &DentryKey<'_>, snapshot: Snapshot) {
    insert(key, None, snapshot);
}

/// A new directory entry exists.
pub fn publish(key: &DentryKey<'_>, entry: Entry) {
    // Whoever looked before that must not cache its absence.
    new_epoch();
    // The number may have belonged to a deleted file; never let the previous
    // object win the identity lookup for the new one.
    icache_forget(key.mount, entry.ino);
    icache_insert(key.mount, entry.ino, &entry.inode);
    insert(key, Some(entry), Snapshot(EPOCH.load(Ordering::SeqCst)));
}

/// The name may refer to something else now.
pub fn invalidate(key: &DentryKey<'_>) {
    new_epoch();
    let hash = key.hash();
    DENTRIES.remove(DENTRIES.bucket(hash), |dentry| dentry.matches(hash, key));
}

/// Drop every dentry whose parent is directory `parent` of superblock
/// `mount`: the directory is gone and its inode number may be reused.
pub fn invalidate_children(mount: u64, parent: u64) {
    new_epoch();
    DENTRIES.remove_everywhere(|dentry| dentry.parent == parent && dentry.mount == mount);
}

/// Drop every dentry and inode cached for superblock `mount`.
pub fn invalidate_mount(mount: u64) {
    new_epoch();
    DENTRIES.remove_everywhere(|dentry| dentry.mount == mount);
    INODES.remove_everywhere(|cached| cached.mount == mount);
}

fn inode_bucket(mount: u64, ino: u64) -> &'static RwLock<Vec<CachedInode>> {
    INODES.bucket(mix(mount, ino))
}

/// The inode object for a number, making the one the filesystem just returned
/// the common one if there is none yet.
pub fn icache_intern(mount: u64, ino: u64, fresh: Arc<dyn Inode>) -> Arc<dyn Inode> {
    let known = {
        let entries = inode_bucket(mount, ino).read();
        entries
            .iter()
            .find(|cached| cached.ino == ino && cached.mount == mount)
            .and_then(|cached| {
                touch(&cached.referenced);
                cached.inode.upgrade()
            })
    };
    match known {
        Some(inode) => inode,
        None => icache_insert(mount, ino, &fresh).unwrap_or(fresh),
    }
}

/// Returns the object of another task that came first, if it is still in use.
fn icache_insert(mount: u64, ino: u64, inode: &Arc<dyn Inode>) -> Option<Arc<dyn Inode>> {
    let mut entries = inode_bucket(mount, ino).write();
    if let Some(cached) = entries
        .iter_mut()
        .find(|cached| cached.ino == ino && cached.mount == mount)
    {
        if let Some(first) = cached.inode.upgrade() {
            return Some(first);
        }
        cached.inode = Arc::downgrade(inode);
        return None;
    }
    entries.push(CachedInode {
        mount,
        ino,
        inode: Arc::downgrade(inode),
        referenced: AtomicBool::new(true),
    });
    drop(entries);
    INODES.count.fetch_add(1, Ordering::Relaxed);
    INODES.shrink(MAX_INODES, |cached| &cached.referenced);
    None
}

fn icache_forget(mount: u64, ino: u64) {
    INODES.remove(inode_bucket(mount, ino), |cached| {
        cached.ino == ino && cached.mount == mount
    });
}

pub fn icache_remove(mount: u64, ino: u64) {
    new_epoch();
    icache_forget(mount, ino);
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CacheStats {
    pub dentries: usize,
    pub negative: usize,
    pub unused: usize,
    pub inodes: usize,
}

pub fn stats() -> CacheStats {
    let mut stats = CacheStats {
        inodes: INODES.count.load(Ordering::Relaxed),
        ..CacheStats::default()
    };
    for bucket in &DENTRIES.buckets {
        for dentry in bucket.read().iter() {
            stats.dentries += 1;
            match &dentry.entry {
                None => stats.negative += 1,
                Some(entry) if Arc::strong_count(&entry.inode) == 1 => stats.unused += 1,
                Some(_) => {}
            }
        }
    }
    stats
}

#[cfg(feature = "boot-self-test")]
pub fn self_test() {
    use crate::{kinfo, vfs};
    use alloc::string::String;

    // An answer from before an invalidation must not be cached.
    let key = DentryKey::new(u64::MAX, 1, "stale");
    let Lookup::Miss(snapshot) = lookup(&key) else {
        panic!("unknown name found");
    };
    invalidate(&key);
    insert_negative(&key, snapshot);
    assert!(
        matches!(lookup(&key), Lookup::Miss(_)),
        "stale answer cached"
    );
    let Lookup::Miss(snapshot) = lookup(&key) else {
        unreachable!()
    };
    insert_negative(&key, snapshot);
    assert!(matches!(lookup(&key), Lookup::Negative));
    invalidate_mount(u64::MAX);
    assert!(matches!(lookup(&key), Lookup::Miss(_)));

    let _ = vfs::mkdir_abs("/tmp", 0o755);

    // A repeated lookup on a stable filesystem must return the same inode
    // object.  Dynamic filesystems (procfs/sysfs/devtmpfs) intentionally
    // revalidate instead.
    let stable = String::from("/tmp/spk-dcache-stable");
    let _ = vfs::unlink_abs(&stable, false);
    vfs::write_file(&stable, b"stable").expect("create stable cache file");
    let (first, _) = vfs::lookup_abs(&stable, true).expect("stable lookup");
    let (second, _) = vfs::lookup_abs(&stable, true).expect("stable relookup");
    assert!(
        Arc::ptr_eq(&first, &second),
        "dentry cache did not reuse the inode object"
    );
    vfs::unlink_abs(&stable, false).expect("unlink stable cache file");

    // A miss installs a negative dentry; creation replaces it.
    let path = String::from("/tmp/spk-dcache-negative");
    let _ = vfs::unlink_abs(&path, false);
    assert_eq!(
        vfs::lookup_abs(&path, true).err(),
        Some(vfs::VfsError::NotFound)
    );
    assert!(stats().negative != 0, "negative dentry not installed");
    vfs::write_file(&path, b"dcache").expect("create cached file");
    let (created, _) = vfs::lookup_abs(&path, true).expect("lookup created file");
    let (again, _) = vfs::lookup_abs(&path, true).expect("relookup created file");
    assert!(Arc::ptr_eq(&created, &again), "created dentry not reused");
    vfs::unlink_abs(&path, false).expect("unlink cached file");
    assert_eq!(
        vfs::lookup_abs(&path, true).err(),
        Some(vfs::VfsError::NotFound)
    );

    // Recreating a name must not resurrect the previous inode object even if
    // the filesystem reuses the same inode number.
    vfs::write_file(&path, b"dcache2").expect("recreate cached file");
    let (recreated, _) = vfs::lookup_abs(&path, true).expect("lookup recreated file");
    assert!(
        !Arc::ptr_eq(&created, &recreated),
        "recreated inode reused a stale cached object"
    );
    vfs::unlink_abs(&path, false).expect("unlink recreated file");

    // Removing a directory invalidates the whole cached subtree.
    let directory = String::from("/tmp/spk-dcache-dir");
    let _ = vfs::unlink_abs(&directory, true);
    vfs::mkdir_abs(&directory, 0o755).expect("create cache directory");
    let child = String::from("/tmp/spk-dcache-dir/child");
    vfs::write_file(&child, b"x").expect("create cache child");
    assert!(vfs::lookup_abs(&child, true).is_ok());
    assert_eq!(
        vfs::unlink_abs(&directory, true).err(),
        Some(vfs::VfsError::NotEmpty)
    );
    vfs::unlink_abs(&child, false).expect("unlink cache child");
    vfs::unlink_abs(&directory, true).expect("remove cache directory");
    assert_eq!(
        vfs::lookup_abs(&directory, true).err(),
        Some(vfs::VfsError::NotFound)
    );
    assert_eq!(
        vfs::lookup_abs(&child, true).err(),
        Some(vfs::VfsError::NotFound)
    );

    // The Linux-compatible statistics file must be readable and non-empty.
    let stats_text = vfs::read_file("/proc/sys/fs/dentry-state").expect("dentry-state");
    let first_field = core::str::from_utf8(&stats_text)
        .expect("dentry-state UTF-8")
        .split_ascii_whitespace()
        .next()
        .and_then(|value| value.parse::<u64>().ok())
        .expect("dentry-state number");
    assert!(first_field > 0, "dentry cache reported empty");
    kinfo!("vfs: dentry/inode cache self-test passed");
}
