/*
 *
 *       tools/quota_tree_test.rs
 *       The quota file format against a plain map
 *
 *       2026/12/27 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */
extern crate alloc;
#[path = "../src/vfs/quota/tree.rs"]
mod tree;
use std::collections::BTreeMap;
use tree::{Corrupt, Format, Storage, Tree, Usage};

struct Memory {
    bytes: Vec<u8>,
    limit: usize,
}

#[derive(Debug, PartialEq)]
enum Error {
    Corrupt(&'static str),
    Full,
}

impl From<Corrupt> for Error {
    fn from(corrupt: Corrupt) -> Self {
        Self::Corrupt(corrupt.0)
    }
}

impl Storage for Memory {
    type Error = Error;
    fn size(&mut self) -> Result<u64, Error> {
        Ok(self.bytes.len() as u64)
    }
    fn read(&mut self, offset: u64, buffer: &mut [u8]) -> Result<(), Error> {
        for (index, byte) in buffer.iter_mut().enumerate() {
            *byte = self.bytes.get(offset as usize + index).copied().unwrap_or(0);
        }
        Ok(())
    }
    fn write(&mut self, offset: u64, data: &[u8]) -> Result<(), Error> {
        let (start, end) = (offset as usize, offset as usize + data.len());
        assert!(start / 1024 == (end - 1) / 1024, "a write crosses a block");
        if end > self.limit {
            return Err(Error::Full);
        }
        if end > self.bytes.len() {
            self.bytes.resize(end.next_multiple_of(1024), 0);
        }
        self.bytes[start..end].copy_from_slice(data);
        Ok(())
    }
}

fn empty(kind: usize, version: u32) -> Memory {
    let magic = [0xd9c0_1f11u32, 0xd9c0_1927, 0xd9c0_3f14][kind];
    let mut bytes = vec![0u8; 2048];
    for (index, word) in [magic, version, 604800, 604800, 0, 2, 0, 0].iter().enumerate() {
        bytes[index * 4..index * 4 + 4].copy_from_slice(&word.to_le_bytes());
    }
    Memory { bytes, limit: usize::MAX }
}

fn random(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

#[test]
fn behaves_like_a_map() {
    for (format, version) in [(Format::V0, 0), (Format::V1, 1)] {
        let mut file = empty(0, version);
        let mut tree = Tree::open(&mut file, 0, format).unwrap().unwrap();
        let mut model: BTreeMap<u32, (u64, Usage)> = BTreeMap::new();
        let mut seed = 0x9E37_79B9_7F4A_7C15;
        for step in 0..20_000 {
            // Few IDs that lie together, and some from all over the range.
            let id = match random(&mut seed) % 4 {
                0 => random(&mut seed) as u32,
                1 => u32::MAX - (random(&mut seed) % 40) as u32,
                _ => (random(&mut seed) % 600) as u32,
            };
            let usage = Usage {
                space: random(&mut seed) % 1_000_000,
                space_hard: (random(&mut seed) % 1000) * 1024,
                inodes: random(&mut seed) % 1000,
                space_time: (random(&mut seed) % 2_000_000_000) as i64,
                ..Usage::default()
            };
            let shrinking = step / 4000 % 2 == 1;
            match model.get(&id).copied() {
                Some((offset, _)) if shrinking || random(&mut seed) % 3 == 0 => {
                    tree.remove(&mut file, id, offset).unwrap();
                    model.remove(&id);
                }
                Some((offset, _)) => {
                    tree.write(&mut file, offset, id, &usage).unwrap();
                    model.insert(id, (offset, usage));
                }
                None if shrinking => {
                    let Some((&id, &(offset, _))) = model.range(id..).next() else {
                        continue;
                    };
                    tree.remove(&mut file, id, offset).unwrap();
                    model.remove(&id);
                }
                None => {
                    assert_eq!(tree.find(&mut file, id).unwrap(), None);
                    let offset = tree.insert(&mut file, id, &usage).unwrap();
                    model.insert(id, (offset, usage));
                }
            }
            if step % 997 == 0 {
                // What a later mount sees.
                tree.write_info(&mut file).unwrap();
                tree = Tree::open(&mut file, 0, format).unwrap().unwrap();
                for (&id, &(offset, usage)) in &model {
                    assert_eq!(tree.find(&mut file, id).unwrap(), Some(offset));
                    assert_eq!(tree.read(&mut file, offset).unwrap(), usage);
                }
                let mut seen = Vec::new();
                let mut from = Some(0);
                while let Some(id) = from.and_then(|from| tree.next(&mut file, from).unwrap()) {
                    seen.push(id);
                    from = id.checked_add(1);
                }
                assert!(seen.iter().eq(model.keys()));
            }
        }
        // Freed blocks are used again.
        let size = file.bytes.len();
        for (id, (offset, _)) in core::mem::take(&mut model) {
            tree.remove(&mut file, id, offset).unwrap();
        }
        for id in 0..200 {
            tree.insert(&mut file, id, &Usage::default()).unwrap();
        }
        assert_eq!(file.bytes.len(), size);
    }
}

#[test]
fn an_entry_without_usage_stays() {
    let mut file = empty(1, 1);
    let mut tree = Tree::open(&mut file, 1, Format::V1).unwrap().unwrap();
    let offset = tree.insert(&mut file, 0, &Usage::default()).unwrap();
    assert_eq!(tree.find(&mut file, 0).unwrap(), Some(offset));
    assert_eq!(tree.read(&mut file, offset).unwrap(), Usage::default());
}

#[test]
fn a_full_disk_leaves_the_tree_usable() {
    let mut file = empty(2, 1);
    file.limit = 5 * 1024;
    let mut tree = Tree::open(&mut file, 2, Format::V1).unwrap().unwrap();
    assert_eq!(tree.insert(&mut file, 7, &Usage::default()), Err(Error::Full));
    assert_eq!(tree.find(&mut file, 7).unwrap(), None);
    file.limit = usize::MAX;
    let offset = tree.insert(&mut file, 7, &Usage::default()).unwrap();
    assert_eq!(tree.find(&mut file, 7).unwrap(), Some(offset));
}

#[test]
fn damage_is_an_error() {
    let mut file = empty(0, 1);
    assert!(Tree::open(&mut file, 1, Format::V1).unwrap().is_none());
    assert!(Tree::open(&mut file, 0, Format::V0).unwrap().is_none());
    let mut tree = Tree::open(&mut file, 0, Format::V1).unwrap().unwrap();
    tree.insert(&mut file, 5, &Usage::default()).unwrap();
    tree.write_info(&mut file).unwrap();
    let good = file.bytes.clone();
    // Whatever a block number is replaced with, nothing panics or loops.
    let mut seed = 77;
    for at in (0..good.len()).step_by(4) {
        for value in [0, 1, 2, 3, u32::MAX, random(&mut seed) as u32 % 8] {
            file.bytes = good.clone();
            file.bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
            let Ok(Some(mut tree)) = Tree::open(&mut file, 0, Format::V1) else {
                continue;
            };
            let _ = tree.next(&mut file, 0);
            if let Ok(Some(offset)) = tree.find(&mut file, 5) {
                let _ = tree.remove(&mut file, 5, offset);
            }
            let _ = tree.insert(&mut file, 6, &Usage::default());
        }
    }
}
