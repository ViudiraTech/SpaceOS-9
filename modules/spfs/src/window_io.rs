//! Fixed-window I/O against a transactional block store. A store must keep
//! pending allocations private until its commit record is durable.

use alloc::{vec, vec::Vec};

use super::format::{
    BLOCK_SIZE, Block, Error, PageRef, WINDOW_PAGES, Window, checksum, split_page,
};
use super::tree::{Store, Tree};

pub fn read_page(
    tree: Tree,
    store: &impl Store,
    page: u64,
    scratch: &mut Block,
    output: &mut Block,
) -> Result<(), Error> {
    let (index, slot) = split_page(page);
    read_reference(
        store,
        tree.get(store, index, scratch)?.and_then(|w| w.get(slot)),
        output,
    )
}

fn read_reference(
    store: &impl Store,
    reference: Option<PageRef>,
    output: &mut Block,
) -> Result<(), Error> {
    if let Some(reference) = reference {
        store.read(reference.block, output)?;
        if checksum(output) != reference.checksum {
            return Err(Error::Corrupt);
        }
    } else {
        output.fill(0);
    }
    Ok(())
}

/// Read a byte range in one logical window, coalescing physically contiguous
/// full pages. Holes are filled without I/O; every data page is verified.
pub fn read_window(
    store: &impl Store,
    window: &Window,
    mut at: usize,
    mut out: &mut [u8],
    scratch: &mut Block,
) -> Result<(), Error> {
    while !out.is_empty() {
        let slot = at / BLOCK_SIZE;
        let inside = at % BLOCK_SIZE;
        let Some(first) = window.get(slot) else {
            let n = (BLOCK_SIZE - inside).min(out.len());
            out[..n].fill(0);
            out = &mut out[n..];
            at += n;
            continue;
        };
        if inside != 0 || out.len() < BLOCK_SIZE {
            let n = (BLOCK_SIZE - inside).min(out.len());
            read_reference(store, Some(first), scratch)?;
            out[..n].copy_from_slice(&scratch[inside..inside + n]);
            out = &mut out[n..];
            at += n;
            continue;
        }
        let limit = (out.len() / BLOCK_SIZE).min(WINDOW_PAGES - slot).min(32);
        let pages = (1..limit)
            .take_while(|&i| {
                window
                    .get(slot + i)
                    .is_some_and(|page| page.block == first.block + i as u64)
            })
            .count()
            + 1;
        let (run, rest) = out.split_at_mut(pages * BLOCK_SIZE);
        store.read_run(first.block, run)?;
        for (i, page) in run.chunks_exact(BLOCK_SIZE).enumerate() {
            if checksum(page) != window.get(slot + i).unwrap().checksum {
                return Err(Error::Corrupt);
            }
        }
        out = rest;
        at += pages * BLOCK_SIZE;
    }
    Ok(())
}

/// Apply changes belonging to one logical window in a single index update.
/// `None` punches a hole. The caller must roll back the backing transaction on
/// error; the index handle only advances after all allocations succeed.
pub fn write_window<'a>(
    tree: &mut Tree,
    store: &mut impl Store,
    index: u64,
    changes: impl IntoIterator<Item = (usize, Option<&'a Block>)>,
    scratch: &mut Block,
    updated: &mut Block,
) -> Result<(), Error> {
    let mut window = tree.get(store, index, scratch)?.unwrap_or_else(Window::new);
    let changes: Vec<_> = changes.into_iter().collect();
    let mut seen = 0u64;
    for &(slot, _) in &changes {
        let bit = 1u64
            .checked_shl(u32::try_from(slot).map_err(|_| Error::Invalid)?)
            .ok_or(Error::Invalid)?;
        if seen & bit != 0 {
            return Err(Error::Invalid);
        }
        seen |= bit;
    }
    let data: Vec<_> = changes.iter().filter_map(|&(_, page)| page).collect();
    let mut blocks = vec![0; data.len()];
    store.allocate_pages(&data, &mut blocks)?;
    let mut blocks = blocks.into_iter();
    let mut changed = false;
    for (slot, data) in changes {
        let old = window.get(slot);
        if data.is_none() && old.is_none() {
            continue;
        }
        let reference = if let Some(data) = data {
            Some(PageRef {
                block: blocks.next().unwrap(),
                checksum: checksum(data),
            })
        } else {
            None
        };
        window.replace(slot, reference, store.blocks())?;
        if let Some(old) = old {
            store.retire(old.block)?;
        }
        changed = true;
    }
    if changed {
        let replacement = (!window.is_empty()).then_some(&window);
        tree.set(store, index, replacement, scratch, updated)?;
    }
    Ok(())
}
