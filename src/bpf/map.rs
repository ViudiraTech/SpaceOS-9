/*
 *
 *       src/bpf/map.rs
 *       BPF maps: ARRAY, HASH and LPM_TRIE (kernel/bpf/arraymap.c,
 *       hashtab.c, lpm_trie.c)
 *
 *       2026/12/19 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Map storage shared by the `bpf(2)` commands and by running programs.
//!
//! A map value lives in a [`Value`]: a reference-counted block of 64-bit
//! atomic words. Programs and user space may touch the same value at the same
//! time (Linux gives no ordering guarantee either), so every byte access goes
//! through an atomic word operation and there is no data race in the Rust
//! sense. A program that obtained a value pointer from `map_lookup_elem`
//! holds an `Arc` to it for the rest of its run, which is the role RCU plays
//! in Linux: a concurrent delete or replace cannot free memory the program
//! still addresses. Array values are updated in place; hash and trie updates
//! install a new value, exactly as the Linux implementations do.

use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use crate::{sync::SpinLock, vfs::abi};

pub type Errno = i64;

pub const BPF_MAP_TYPE_HASH: u32 = 1;
pub const BPF_MAP_TYPE_ARRAY: u32 = 2;
pub const BPF_MAP_TYPE_LPM_TRIE: u32 = 11;
pub const BPF_MAP_TYPE_ARRAY_OF_MAPS: u32 = 12;
pub const BPF_MAP_TYPE_HASH_OF_MAPS: u32 = 13;

pub const BPF_F_NO_PREALLOC: u32 = 1 << 0;
pub const BPF_F_NO_COMMON_LRU: u32 = 1 << 1;
pub const BPF_F_NUMA_NODE: u32 = 1 << 2;
pub const BPF_F_RDONLY: u32 = 1 << 3;
pub const BPF_F_WRONLY: u32 = 1 << 4;
pub const BPF_F_ZERO_SEED: u32 = 1 << 6;
pub const BPF_F_RDONLY_PROG: u32 = 1 << 7;
pub const BPF_F_WRONLY_PROG: u32 = 1 << 8;
pub const BPF_F_MMAPABLE: u32 = 1 << 10;
pub const BPF_F_PRESERVE_ELEMS: u32 = 1 << 11;
pub const BPF_F_INNER_MAP: u32 = 1 << 12;
pub const BPF_F_ACCESS_MASK: u32 =
    BPF_F_RDONLY | BPF_F_WRONLY | BPF_F_RDONLY_PROG | BPF_F_WRONLY_PROG;

// `map_update_elem` flags.
pub const BPF_ANY: u64 = 0;
pub const BPF_NOEXIST: u64 = 1;
pub const BPF_EXIST: u64 = 2;
pub const BPF_F_LOCK: u64 = 4;

/// Largest key or value accepted. Linux bounds these by `KMALLOC_MAX_SIZE`;
/// SpaceKernel bounds them by what one syscall copies and one stack frame of
/// a program can address.
const MAX_KEY_SIZE: u32 = 512;
const MAX_VALUE_SIZE: u32 = 1 << 20;
/// Total value bytes one map may preallocate (an ARRAY is fully allocated at
/// creation, as `array_map_alloc` does).
const MAX_ARRAY_BYTES: u64 = 64 << 20;
const LPM_DATA_SIZE_MIN: u32 = 1;
const LPM_DATA_SIZE_MAX: u32 = 256;
const LPM_KEY_PREFIX: u32 = 4;

static NEXT_MAP_ID: AtomicU32 = AtomicU32::new(1);

/// One map value: `size` bytes held in atomic 64-bit words.
pub struct Value {
    words: alloc::boxed::Box<[AtomicU64]>,
    size: usize,
}

impl Value {
    pub fn zeroed(size: usize) -> Result<Arc<Self>, Errno> {
        let count = size.div_ceil(8);
        let mut words = Vec::new();
        words.try_reserve_exact(count).map_err(|_| abi::ENOMEM)?;
        words.resize_with(count, || AtomicU64::new(0));
        Ok(Arc::new(Self {
            words: words.into_boxed_slice(),
            size,
        }))
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Arc<Self>, Errno> {
        let value = Self::zeroed(bytes.len())?;
        value.write(0, bytes);
        Ok(value)
    }

    pub fn len(&self) -> usize {
        self.size
    }

    pub fn is_empty(&self) -> bool {
        self.size == 0
    }

    /// Copy `out.len()` bytes starting at `offset`. Callers bound the range.
    pub fn read(&self, offset: usize, out: &mut [u8]) {
        for (i, byte) in out.iter_mut().enumerate() {
            let at = offset + i;
            let word = self.words[at / 8].load(Ordering::Relaxed);
            *byte = (word >> ((at % 8) * 8)) as u8;
        }
    }

    pub fn to_vec(&self) -> Vec<u8> {
        let mut out = alloc::vec![0u8; self.size];
        self.read(0, &mut out);
        out
    }

    /// Store `bytes` at `offset`, one word update at a time.
    pub fn write(&self, offset: usize, bytes: &[u8]) {
        let mut at = offset;
        let end = offset + bytes.len();
        while at < end {
            let word_index = at / 8;
            let word_start = word_index * 8;
            let chunk_end = end.min(word_start + 8);
            let mut mask = 0u64;
            let mut bits = 0u64;
            for position in at..chunk_end {
                let shift = (position - word_start) * 8;
                mask |= 0xff << shift;
                bits |= (bytes[position - offset] as u64) << shift;
            }
            let cell = &self.words[word_index];
            if mask == u64::MAX {
                cell.store(bits, Ordering::Relaxed);
            } else {
                let _ = cell.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |old| {
                    Some((old & !mask) | bits)
                });
            }
            at = chunk_end;
        }
    }

    /// Little-endian load of 1, 2, 4 or 8 bytes.
    pub fn load(&self, offset: usize, width: usize) -> u64 {
        let mut bytes = [0u8; 8];
        self.read(offset, &mut bytes[..width]);
        u64::from_le_bytes(bytes)
    }

    pub fn store(&self, offset: usize, width: usize, value: u64) {
        self.write(offset, &value.to_le_bytes()[..width]);
    }

    /// Atomic read-modify-write of a naturally aligned 4- or 8-byte field.
    /// `apply` receives the old field value and returns the new one, or
    /// `None` to leave it unchanged (a failed compare-and-exchange). Returns
    /// the old value.
    pub fn atomic_update(
        &self,
        offset: usize,
        width: usize,
        mut apply: impl FnMut(u64) -> Option<u64>,
    ) -> u64 {
        let cell = &self.words[offset / 8];
        let shift = (offset % 8) * 8;
        let field_mask = if width == 8 {
            u64::MAX
        } else {
            ((1u64 << (width * 8)) - 1) << shift
        };
        let mut old_field = 0;
        let _ = cell.fetch_update(Ordering::AcqRel, Ordering::Acquire, |word| {
            old_field = (word & field_mask) >> shift;
            apply(old_field).map(|new| (word & !field_mask) | ((new << shift) & field_mask))
        });
        old_field
    }
}

/// Fixed attributes common to every map (`struct bpf_map` header fields).
pub struct MapAttr {
    pub map_type: u32,
    pub key_size: u32,
    pub value_size: u32,
    pub max_entries: u32,
    pub map_flags: u32,
    pub numa_node: i32,
    pub name: [u8; 16],
}

struct LpmEntry {
    prefixlen: u32,
    data: Vec<u8>,
    value: Arc<Value>,
}

enum Storage {
    Array(Vec<Arc<Value>>),
    Hash(SpinLock<BTreeMap<Vec<u8>, Arc<Value>>>),
    /// Kept in the post-order of the Linux trie, so `get_next_key` walks
    /// the same sequence: more specific prefixes before less specific ones,
    /// the 0-branch before the 1-branch.
    Lpm(SpinLock<Vec<LpmEntry>>),
    HashOfMaps(SpinLock<BTreeMap<Vec<u8>, Arc<BpfMap>>>),
    ArrayOfMaps(Vec<SpinLock<Option<Arc<BpfMap>>>>),
}

#[derive(Clone, Debug)]
pub struct InnerMeta {
    pub map_type: u32,
    pub key_size: u32,
    pub value_size: u32,
    pub max_entries: u32,
    pub map_flags: u32,
}

impl InnerMeta {
    fn from_map(map: &BpfMap) -> Self {
        Self {
            map_type: map.attr.map_type,
            key_size: map.attr.key_size,
            value_size: map.attr.value_size,
            max_entries: map.attr.max_entries,
            map_flags: map.attr.map_flags,
        }
    }

    fn matches(&self, map: &BpfMap) -> bool {
        if self.map_type != map.attr.map_type
            || self.key_size != map.attr.key_size
            || self.value_size != map.attr.value_size
            || self.map_flags != map.attr.map_flags
        {
            return false;
        }
        // Matches Linux `array_map_meta_equal`: arrays require matching
        // `max_entries` unless the template carries `BPF_F_INNER_MAP`.
        if self.map_type == BPF_MAP_TYPE_ARRAY && self.map_flags & BPF_F_INNER_MAP == 0 {
            return self.max_entries == map.attr.max_entries;
        }
        true
    }

    pub fn prog_can_read(&self) -> bool {
        self.map_flags & BPF_F_WRONLY_PROG == 0
    }

    pub fn prog_can_write(&self) -> bool {
        self.map_flags & BPF_F_RDONLY_PROG == 0
    }
}

pub struct BpfMap {
    pub id: u32,
    pub attr: MapAttr,
    pub inner_meta: Option<InnerMeta>,
    pub(super) frozen: SpinLock<bool>,
    pub(super) btf: SpinLock<Option<Arc<super::btf::BpfBtf>>>,
    pub btf_id: AtomicU32,
    pub btf_key_type_id: AtomicU32,
    pub btf_value_type_id: AtomicU32,
    storage: Storage,
}

/// `bpf_map_flags_access_ok`.
fn access_flags_ok(flags: u32) -> bool {
    (flags & (BPF_F_RDONLY_PROG | BPF_F_WRONLY_PROG)) != (BPF_F_RDONLY_PROG | BPF_F_WRONLY_PROG)
        && (flags & (BPF_F_RDONLY | BPF_F_WRONLY)) != (BPF_F_RDONLY | BPF_F_WRONLY)
}

/// `bpf_map_attr_numa_node`: a node is only selected with `BPF_F_NUMA_NODE`.
fn numa_ok(attr: &MapAttr) -> bool {
    // Every page belongs to the single online node 0 (`nr_node_ids == 1`).
    attr.map_flags & BPF_F_NUMA_NODE == 0 || attr.numa_node == 0
}

impl BpfMap {
    /// `map_create` type checks and allocation (`*_map_alloc_check`,
    /// `*_map_alloc`).
    pub fn create(attr: MapAttr) -> Result<Arc<Self>, Errno> {
        Self::create_inner(attr, None)
    }

    pub fn create_with_inner(attr: MapAttr, inner: &BpfMap) -> Result<Arc<Self>, Errno> {
        Self::create_inner(attr, Some(inner))
    }

    fn create_inner(attr: MapAttr, inner: Option<&BpfMap>) -> Result<Arc<Self>, Errno> {
        let mut inner_meta = None;
        let storage = match attr.map_type {
            BPF_MAP_TYPE_ARRAY => {
                // array_map_alloc_check(). Memory-mapped arrays need
                // mmap() of a map fd, which this kernel does not provide.
                const MASK: u32 = BPF_F_NUMA_NODE | BPF_F_ACCESS_MASK | BPF_F_INNER_MAP;
                if attr.max_entries == 0
                    || attr.key_size != 4
                    || attr.value_size == 0
                    || attr.map_flags & !MASK != 0
                    || !access_flags_ok(attr.map_flags)
                    || !numa_ok(&attr)
                {
                    return Err(abi::EINVAL);
                }
                if attr.value_size > MAX_VALUE_SIZE
                    || attr.value_size.next_multiple_of(8) as u64 * attr.max_entries as u64
                        > MAX_ARRAY_BYTES
                {
                    return Err(abi::E2BIG);
                }
                let mut values = Vec::new();
                values
                    .try_reserve_exact(attr.max_entries as usize)
                    .map_err(|_| abi::ENOMEM)?;
                for _ in 0..attr.max_entries {
                    values.push(Value::zeroed(attr.value_size as usize)?);
                }
                Storage::Array(values)
            }
            BPF_MAP_TYPE_HASH => {
                // htab_map_alloc_check().
                const MASK: u32 = BPF_F_NO_PREALLOC
                    | BPF_F_NO_COMMON_LRU
                    | BPF_F_NUMA_NODE
                    | BPF_F_ACCESS_MASK
                    | BPF_F_ZERO_SEED;
                if attr.map_flags & BPF_F_ZERO_SEED != 0
                    && !crate::sched::cap::current_capable(crate::sched::cap::CAP_SYS_ADMIN)
                {
                    return Err(abi::EPERM);
                }
                if attr.map_flags & !MASK != 0 || !access_flags_ok(attr.map_flags) {
                    return Err(abi::EINVAL);
                }
                // BPF_F_NO_COMMON_LRU is only meaningful for LRU hashes.
                if attr.map_flags & BPF_F_NO_COMMON_LRU != 0 || !numa_ok(&attr) {
                    return Err(abi::EINVAL);
                }
                if attr.max_entries == 0 || attr.key_size == 0 || attr.value_size == 0 {
                    return Err(abi::EINVAL);
                }
                if attr.key_size > MAX_KEY_SIZE || attr.value_size > MAX_VALUE_SIZE {
                    return Err(abi::E2BIG);
                }
                Storage::Hash(SpinLock::new(BTreeMap::new()))
            }
            BPF_MAP_TYPE_LPM_TRIE => {
                // trie_alloc(): BPF_F_NO_PREALLOC is mandatory.
                const MASK: u32 = BPF_F_NO_PREALLOC | BPF_F_NUMA_NODE | BPF_F_ACCESS_MASK;
                if attr.max_entries == 0
                    || attr.map_flags & BPF_F_NO_PREALLOC == 0
                    || attr.map_flags & !MASK != 0
                    || !access_flags_ok(attr.map_flags)
                    || !numa_ok(&attr)
                    || attr.key_size < LPM_KEY_PREFIX + LPM_DATA_SIZE_MIN
                    || attr.key_size > LPM_KEY_PREFIX + LPM_DATA_SIZE_MAX
                    || attr.value_size == 0
                    || attr.value_size > MAX_VALUE_SIZE
                {
                    return Err(abi::EINVAL);
                }
                Storage::Lpm(SpinLock::new(Vec::new()))
            }
            BPF_MAP_TYPE_ARRAY_OF_MAPS => {
                const MASK: u32 = BPF_F_NUMA_NODE | BPF_F_ACCESS_MASK;
                let inner = inner.ok_or(abi::EINVAL)?;
                if matches!(
                    inner.attr.map_type,
                    BPF_MAP_TYPE_ARRAY_OF_MAPS | BPF_MAP_TYPE_HASH_OF_MAPS
                ) {
                    return Err(abi::EINVAL);
                }
                if attr.map_flags & !MASK != 0
                    || !access_flags_ok(attr.map_flags)
                    || !numa_ok(&attr)
                    || attr.max_entries == 0
                    || attr.key_size != 4
                    || attr.value_size != 4
                {
                    return Err(abi::EINVAL);
                }
                if (attr.max_entries as u64) * 8 > MAX_ARRAY_BYTES {
                    return Err(abi::E2BIG);
                }
                let mut slots = Vec::new();
                slots
                    .try_reserve_exact(attr.max_entries as usize)
                    .map_err(|_| abi::ENOMEM)?;
                slots.resize_with(attr.max_entries as usize, || SpinLock::new(None));
                inner_meta = Some(InnerMeta::from_map(inner));
                Storage::ArrayOfMaps(slots)
            }
            BPF_MAP_TYPE_HASH_OF_MAPS => {
                const MASK: u32 =
                    BPF_F_NO_PREALLOC | BPF_F_NUMA_NODE | BPF_F_ACCESS_MASK | BPF_F_ZERO_SEED;
                if attr.map_flags & BPF_F_ZERO_SEED != 0
                    && !crate::sched::cap::current_capable(crate::sched::cap::CAP_SYS_ADMIN)
                {
                    return Err(abi::EPERM);
                }
                let inner = inner.ok_or(abi::EINVAL)?;
                if matches!(
                    inner.attr.map_type,
                    BPF_MAP_TYPE_ARRAY_OF_MAPS | BPF_MAP_TYPE_HASH_OF_MAPS
                ) {
                    return Err(abi::EINVAL);
                }
                if attr.map_flags & !MASK != 0
                    || !access_flags_ok(attr.map_flags)
                    || !numa_ok(&attr)
                    || attr.max_entries == 0
                    || attr.key_size == 0
                    || attr.value_size != 4
                {
                    return Err(abi::EINVAL);
                }
                if attr.key_size > MAX_KEY_SIZE {
                    return Err(abi::E2BIG);
                }
                inner_meta = Some(InnerMeta::from_map(inner));
                Storage::HashOfMaps(SpinLock::new(BTreeMap::new()))
            }
            _ => return Err(abi::EINVAL),
        };
        // RDONLY/WRONLY describe the creating fd, not permanent map flags.
        let mut attr = attr;
        attr.map_flags &= !(BPF_F_RDONLY | BPF_F_WRONLY);
        Ok(Arc::new(Self {
            id: NEXT_MAP_ID.fetch_add(1, Ordering::Relaxed),
            frozen: SpinLock::new(false),
            btf: SpinLock::new(None),
            attr,
            inner_meta,
            btf_id: AtomicU32::new(0),
            btf_key_type_id: AtomicU32::new(0),
            btf_value_type_id: AtomicU32::new(0),
            storage,
        }))
    }

    pub fn set_btf_ids(&self, btf_id: u32, key_type_id: u32, value_type_id: u32) {
        self.btf_id.store(btf_id, Ordering::Release);
        self.btf_key_type_id.store(key_type_id, Ordering::Release);
        self.btf_value_type_id
            .store(value_type_id, Ordering::Release);
    }

    pub fn key_size(&self) -> usize {
        self.attr.key_size as usize
    }

    pub fn value_size(&self) -> usize {
        self.attr.value_size as usize
    }

    /// Element lookup shared by the syscall and the `map_lookup_elem`
    /// helper. `key` is exactly `key_size` bytes.
    pub fn lookup(&self, key: &[u8]) -> Option<Arc<Value>> {
        match &self.storage {
            Storage::Array(values) => {
                let index = u32::from_le_bytes(key[..4].try_into().ok()?);
                values.get(index as usize).cloned()
            }
            Storage::Hash(table) => table.lock().get(key).cloned(),
            Storage::Lpm(entries) => {
                let (prefixlen, data) = lpm_split(key);
                if prefixlen > self.lpm_max_prefixlen() {
                    return None;
                }
                entries
                    .lock()
                    .iter()
                    .filter(|entry| {
                        entry.prefixlen <= prefixlen
                            && prefix_equal(&entry.data, data, entry.prefixlen)
                    })
                    .max_by_key(|entry| entry.prefixlen)
                    .map(|entry| entry.value.clone())
            }
            Storage::HashOfMaps(_) | Storage::ArrayOfMaps(_) => None,
        }
    }

    pub fn is_map_of_maps(&self) -> bool {
        matches!(
            self.storage,
            Storage::HashOfMaps(_) | Storage::ArrayOfMaps(_)
        )
    }

    pub fn lookup_inner(&self, key: &[u8]) -> Option<Arc<BpfMap>> {
        match &self.storage {
            Storage::HashOfMaps(table) => table.lock().get(key).cloned(),
            Storage::ArrayOfMaps(slots) => {
                let index = u32::from_le_bytes(key[..4].try_into().ok()?);
                slots.get(index as usize)?.lock().clone()
            }
            _ => None,
        }
    }

    pub fn update_inner(&self, key: &[u8], inner: Arc<BpfMap>, flags: u64) -> Result<(), Errno> {
        let Some(meta) = &self.inner_meta else {
            return Err(abi::EINVAL);
        };
        if !meta.matches(&inner) {
            return Err(abi::EINVAL);
        }
        match &self.storage {
            Storage::HashOfMaps(table) => {
                if flags > BPF_EXIST {
                    return Err(abi::EINVAL);
                }
                let mut table = table.lock();
                let exists = table.contains_key(key);
                if exists && flags == BPF_NOEXIST {
                    return Err(abi::EEXIST);
                }
                if !exists && flags == BPF_EXIST {
                    return Err(abi::ENOENT);
                }
                if !exists && table.len() >= self.attr.max_entries as usize {
                    return Err(abi::E2BIG);
                }
                table.insert(key.to_vec(), inner);
                Ok(())
            }
            Storage::ArrayOfMaps(slots) => {
                if flags != BPF_ANY {
                    return Err(abi::EINVAL);
                }
                let index = u32::from_le_bytes(key[..4].try_into().map_err(|_| abi::EINVAL)?);
                let Some(slot) = slots.get(index as usize) else {
                    return Err(abi::E2BIG);
                };
                *slot.lock() = Some(inner);
                Ok(())
            }
            _ => Err(abi::EINVAL),
        }
    }

    /// `map_update_elem`. `value` is exactly `value_size` bytes.
    pub fn update(&self, key: &[u8], value: &[u8], flags: u64) -> Result<(), Errno> {
        match &self.storage {
            Storage::Array(values) => {
                // array_map_update_elem(). No value of this kernel's maps
                // carries a bpf_spin_lock (that needs BTF), so BPF_F_LOCK
                // is refused as Linux refuses it for such maps.
                if (flags & !BPF_F_LOCK) > BPF_EXIST {
                    return Err(abi::EINVAL);
                }
                let index = u32::from_le_bytes(key[..4].try_into().unwrap());
                let Some(slot) = values.get(index as usize) else {
                    return Err(abi::E2BIG);
                };
                if flags & BPF_NOEXIST != 0 {
                    return Err(abi::EEXIST);
                }
                if flags & BPF_F_LOCK != 0 {
                    return Err(abi::EINVAL);
                }
                slot.write(0, value);
                Ok(())
            }
            Storage::Hash(table) => {
                // htab_map_update_elem() / check_flags().
                if (flags & !BPF_F_LOCK) > BPF_EXIST {
                    return Err(abi::EINVAL);
                }
                if flags & BPF_F_LOCK != 0 {
                    return Err(abi::EINVAL);
                }
                let new_value = Value::from_bytes(value)?;
                let mut table = table.lock();
                let exists = table.contains_key(key);
                if exists && flags == BPF_NOEXIST {
                    return Err(abi::EEXIST);
                }
                if !exists && flags == BPF_EXIST {
                    return Err(abi::ENOENT);
                }
                if !exists && table.len() >= self.attr.max_entries as usize {
                    return Err(abi::E2BIG);
                }
                table.insert(key.to_vec(), new_value);
                Ok(())
            }
            Storage::Lpm(entries) => {
                // trie_update_elem().
                if flags > BPF_EXIST {
                    return Err(abi::EINVAL);
                }
                let (prefixlen, data) = lpm_split(key);
                if prefixlen > self.lpm_max_prefixlen() {
                    return Err(abi::EINVAL);
                }
                let new_value = Value::from_bytes(value)?;
                let mut entries = entries.lock();
                if let Some(entry) = entries.iter_mut().find(|entry| {
                    entry.prefixlen == prefixlen && prefix_equal(&entry.data, data, prefixlen)
                }) {
                    if flags == BPF_NOEXIST {
                        return Err(abi::EEXIST);
                    }
                    entry.data = data.to_vec();
                    entry.value = new_value;
                    return Ok(());
                }
                // trie_check_add_elem().
                if flags == BPF_EXIST {
                    return Err(abi::ENOENT);
                }
                if entries.len() >= self.attr.max_entries as usize {
                    return Err(abi::ENOSPC);
                }
                let entry = LpmEntry {
                    prefixlen,
                    data: data.to_vec(),
                    value: new_value,
                };
                let at = entries
                    .iter()
                    .position(|other| lpm_postorder_before(&entry, other))
                    .unwrap_or(entries.len());
                entries.try_reserve(1).map_err(|_| abi::ENOMEM)?;
                entries.insert(at, entry);
                Ok(())
            }
            Storage::HashOfMaps(_) | Storage::ArrayOfMaps(_) => Err(abi::EINVAL),
        }
    }

    /// `map_delete_elem`.
    pub fn delete(&self, key: &[u8]) -> Result<(), Errno> {
        match &self.storage {
            // array_map_delete_elem(): array elements cannot be removed.
            Storage::Array(_) => Err(abi::EINVAL),
            Storage::ArrayOfMaps(slots) => {
                let index = u32::from_le_bytes(key.try_into().map_err(|_| abi::EINVAL)?);
                let slot = slots.get(index as usize).ok_or(abi::E2BIG)?;
                let old = slot.lock().take();
                old.map(|_| ()).ok_or(abi::ENOENT)
            }
            Storage::Hash(table) => table.lock().remove(key).map(|_| ()).ok_or(abi::ENOENT),
            Storage::Lpm(entries) => {
                let (prefixlen, data) = lpm_split(key);
                if prefixlen > self.lpm_max_prefixlen() {
                    return Err(abi::EINVAL);
                }
                let mut entries = entries.lock();
                let at = entries
                    .iter()
                    .position(|entry| {
                        entry.prefixlen == prefixlen && prefix_equal(&entry.data, data, prefixlen)
                    })
                    .ok_or(abi::ENOENT)?;
                entries.remove(at);
                Ok(())
            }
            Storage::HashOfMaps(table) => table.lock().remove(key).map(|_| ()).ok_or(abi::ENOENT),
        }
    }

    /// `map_get_next_key`: the key after `key`, or the first key when `key`
    /// is absent or not present in the map.
    pub fn next_key(&self, key: Option<&[u8]>) -> Result<Vec<u8>, Errno> {
        match &self.storage {
            Storage::Array(_) | Storage::ArrayOfMaps(_) => {
                // bpf_array_get_next_key().
                let index = key
                    .map(|key| u32::from_le_bytes(key[..4].try_into().unwrap()))
                    .unwrap_or(u32::MAX);
                let next = if index >= self.attr.max_entries {
                    0
                } else if index == self.attr.max_entries - 1 {
                    return Err(abi::ENOENT);
                } else {
                    index + 1
                };
                Ok(next.to_le_bytes().to_vec())
            }
            Storage::Hash(table) => {
                let table = table.lock();
                let next = match key {
                    Some(key) if table.contains_key(key) => {
                        use core::ops::Bound;
                        table
                            .range::<[u8], _>((Bound::Excluded(key), Bound::Unbounded))
                            .next()
                    }
                    _ => table.iter().next(),
                };
                next.map(|(key, _)| key.clone()).ok_or(abi::ENOENT)
            }
            Storage::Lpm(entries) => {
                let entries = entries.lock();
                if entries.is_empty() {
                    return Err(abi::ENOENT);
                }
                let position = key.and_then(|key| {
                    let (prefixlen, data) = lpm_split(key);
                    if prefixlen > self.lpm_max_prefixlen() {
                        return None;
                    }
                    entries.iter().position(|entry| {
                        entry.prefixlen == prefixlen && prefix_equal(&entry.data, data, prefixlen)
                    })
                });
                let next = match position {
                    Some(at) => entries.get(at + 1).ok_or(abi::ENOENT)?,
                    None => &entries[0],
                };
                let mut out = Vec::with_capacity(self.key_size());
                out.extend_from_slice(&next.prefixlen.to_le_bytes());
                out.extend_from_slice(&next.data);
                Ok(out)
            }
            Storage::HashOfMaps(table) => {
                let table = table.lock();
                let next = match key {
                    Some(key) if table.contains_key(key) => {
                        use core::ops::Bound;
                        table
                            .range::<[u8], _>((Bound::Excluded(key), Bound::Unbounded))
                            .next()
                    }
                    _ => table.iter().next(),
                };
                next.map(|(key, _)| key.clone()).ok_or(abi::ENOENT)
            }
        }
    }

    fn lpm_max_prefixlen(&self) -> u32 {
        (self.attr.key_size - LPM_KEY_PREFIX) * 8
    }

    /// Whether a running program may store into this map's values
    /// (`BPF_F_RDONLY_PROG`), and read them (`BPF_F_WRONLY_PROG`).
    pub fn prog_can_write(&self) -> bool {
        self.attr.map_flags & BPF_F_RDONLY_PROG == 0
    }

    pub fn prog_can_read(&self) -> bool {
        self.attr.map_flags & BPF_F_WRONLY_PROG == 0
    }
}

/// `struct bpf_lpm_trie_key_u8`: host-endian `prefixlen`, then the data.
fn lpm_split(key: &[u8]) -> (u32, &[u8]) {
    (
        u32::from_le_bytes(key[..4].try_into().unwrap()),
        &key[LPM_KEY_PREFIX as usize..],
    )
}

/// Bit `index` counting from the most significant bit of `data[0]`
/// (`extract_bit` in lpm_trie.c).
fn bit(data: &[u8], index: u32) -> u8 {
    (data[(index / 8) as usize] >> (7 - (index % 8))) & 1
}

fn prefix_equal(a: &[u8], b: &[u8], bits: u32) -> bool {
    let whole = (bits / 8) as usize;
    if a[..whole] != b[..whole] {
        return false;
    }
    let rest = bits % 8;
    if rest == 0 {
        return true;
    }
    let mask = 0xffu8 << (8 - rest);
    (a[whole] & mask) == (b[whole] & mask)
}

/// Post-order of the binary trie Linux builds: at the first differing bit
/// the 0-branch comes first; when one prefix contains the other, the longer
/// (more specific, deeper) prefix comes first.
fn lpm_postorder_before(a: &LpmEntry, b: &LpmEntry) -> bool {
    let common = a.prefixlen.min(b.prefixlen);
    for index in 0..common {
        let (x, y) = (bit(&a.data, index), bit(&b.data, index));
        if x != y {
            return x < y;
        }
    }
    a.prefixlen > b.prefixlen
}
