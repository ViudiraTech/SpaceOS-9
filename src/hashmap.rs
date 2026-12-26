/*
 *
 *       src/hashmap.rs
 *       Open-addressing hash map for kernel indexes
 *
 *       2026/12/22 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Linear probing with backward-shift deletion, so lookups never step over
//! tombstones. Keys are small kernel identifiers, not attacker-chosen strings;
//! their hash only has to spread them.
//!
//! Slots have stable positions between insertions and removals, which lets a
//! clock algorithm sweep the table with nothing but an index.

use alloc::vec::Vec;

pub trait Key: Copy + Eq {
    fn hash(&self) -> u64;
}

/// Finalizer of MurmurHash3: every input bit affects every output bit.
#[inline]
pub const fn mix(mut value: u64) -> u64 {
    value ^= value >> 33;
    value = value.wrapping_mul(0xFF51_AFD7_ED55_8CCD);
    value ^= value >> 33;
    value = value.wrapping_mul(0xC4CE_B9FE_1A85_EC53);
    value ^ (value >> 33)
}

impl Key for u64 {
    #[inline]
    fn hash(&self) -> u64 {
        mix(*self)
    }
}

impl Key for u32 {
    #[inline]
    fn hash(&self) -> u64 {
        mix(u64::from(*self))
    }
}

const MIN_SLOTS: usize = 16;

pub struct HashMap<K, V> {
    /// Empty, or a power of two of at least `MIN_SLOTS`.
    slots: Vec<Option<(K, V)>>,
    len: usize,
}

impl<K: Key, V> HashMap<K, V> {
    pub const fn new() -> Self {
        Self {
            slots: Vec::new(),
            len: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    fn home(&self, key: &K) -> usize {
        key.hash() as usize & (self.slots.len() - 1)
    }

    #[inline]
    fn find(&self, key: &K) -> Option<usize> {
        if self.len == 0 {
            return None;
        }
        let mask = self.slots.len() - 1;
        let mut position = self.home(key);
        // At most three quarters of the slots are used, so this ends.
        while let Some((candidate, _)) = &self.slots[position] {
            if candidate == key {
                return Some(position);
            }
            position = (position + 1) & mask;
        }
        None
    }

    #[inline]
    pub fn get(&self, key: &K) -> Option<&V> {
        let position = self.find(key)?;
        self.slots[position].as_ref().map(|(_, value)| value)
    }

    #[inline]
    pub fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        let position = self.find(key)?;
        self.slots[position].as_mut().map(|(_, value)| value)
    }

    pub fn contains(&self, key: &K) -> bool {
        self.find(key).is_some()
    }

    /// Returns the value this one replaces.
    pub fn insert(&mut self, key: K, value: V) -> Option<V> {
        if let Some(present) = self.get_mut(&key) {
            return Some(core::mem::replace(present, value));
        }
        if (self.len + 1) * 4 > self.slots.len() * 3 {
            self.resize((self.slots.len() * 2).max(MIN_SLOTS));
        }
        self.place(key, value);
        self.len += 1;
        None
    }

    /// Store an absent key where there is room.
    fn place(&mut self, key: K, value: V) {
        let mask = self.slots.len() - 1;
        let mut position = self.home(&key);
        while self.slots[position].is_some() {
            position = (position + 1) & mask;
        }
        self.slots[position] = Some((key, value));
    }

    fn resize(&mut self, slots: usize) {
        let mut fresh = Vec::new();
        fresh.resize_with(slots, || None);
        for (key, value) in core::mem::replace(&mut self.slots, fresh)
            .into_iter()
            .flatten()
        {
            self.place(key, value);
        }
    }

    pub fn remove(&mut self, key: &K) -> Option<V> {
        let value = self.take(self.find(key)?);
        // Give memory back once the table is mostly air.
        if self.slots.len() > MIN_SLOTS && self.len * 8 < self.slots.len() {
            self.resize(self.slots.len() / 2);
        }
        Some(value)
    }

    fn take(&mut self, position: usize) -> V {
        let (_, value) = self.slots[position].take().expect("occupied slot");
        self.len -= 1;
        // Close the gap: move back every follower that may live closer to home.
        let mask = self.slots.len() - 1;
        let mut gap = position;
        let mut next = (position + 1) & mask;
        while let Some((key, _)) = &self.slots[next] {
            let home = self.home(key);
            if (next.wrapping_sub(home) & mask) >= (next.wrapping_sub(gap) & mask) {
                self.slots[gap] = self.slots[next].take();
                gap = next;
            }
            next = (next + 1) & mask;
        }
        value
    }

    /// Number of slot positions, for `at`.
    pub fn slots(&self) -> usize {
        self.slots.len()
    }

    /// The entry at a slot position, if it is occupied.
    #[inline]
    pub fn at(&self, position: usize) -> Option<(&K, &V)> {
        self.slots
            .get(position)?
            .as_ref()
            .map(|(key, value)| (key, value))
    }

    #[inline]
    pub fn at_mut(&mut self, position: usize) -> Option<(&K, &mut V)> {
        self.slots
            .get_mut(position)?
            .as_mut()
            .map(|(key, value)| (&*key, value))
    }

    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.slots.iter().flatten().map(|(key, value)| (key, value))
    }

    pub fn retain(&mut self, mut keep: impl FnMut(&K, &mut V) -> bool) {
        let mut kept = 0;
        for slot in &mut self.slots {
            if let Some((key, value)) = slot {
                if keep(key, value) {
                    kept += 1;
                } else {
                    *slot = None;
                }
            }
        }
        if kept != self.len {
            // Holes would end probe sequences early.
            self.len = kept;
            let slots = (kept * 2).next_power_of_two().max(MIN_SLOTS);
            self.resize(slots);
        }
    }
}

impl<K: Key, V> Default for HashMap<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "boot-self-test")]
pub fn self_test() {
    let mut map: HashMap<u64, u64> = HashMap::new();
    let mut model = alloc::collections::BTreeMap::new();
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    for _ in 0..20_000 {
        state = mix(state.wrapping_add(1));
        let key = state % 700;
        if state >> 63 == 0 {
            assert_eq!(map.insert(key, state), model.insert(key, state));
        } else {
            assert_eq!(map.remove(&key), model.remove(&key));
        }
        assert_eq!(map.len(), model.len());
    }
    for key in 0..700 {
        assert_eq!(map.get(&key), model.get(&key), "hashmap: key {key}");
    }
    map.retain(|key, _| key % 3 == 0);
    model.retain(|key, _| key % 3 == 0);
    for key in 0..700 {
        assert_eq!(map.get(&key), model.get(&key), "hashmap: retained {key}");
    }
    assert_eq!(map.iter().count(), model.len());
}
