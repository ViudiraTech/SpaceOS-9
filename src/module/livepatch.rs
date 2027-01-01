//! Opt-in livepatch slots, installed through the Linux module-loading ABI.
//! No instruction rewriting: only named, versioned, stateless call sites may
//! be patched. The slot lock also acts as the unload barrier.

use super::elf::{Class, PendingModule};
use crate::{sync::SpinLock, vfs::abi};

pub const MODULE_NAME: &str = "spk_livepatch";
const SYMBOL: &str = "spk_patch_uts_version_v1";
type Callback = unsafe extern "C" fn(*const u8, usize, *mut u8, usize) -> usize;
static SLOT: SpinLock<Option<Callback>> = SpinLock::new(None);

pub fn validate(module: &PendingModule, params: &str) -> Result<Option<Callback>, i32> {
    if module.name != MODULE_NAME {
        return if params == "spk_livepatch=1" {
            Err(-(abi::ENOEXEC as i32))
        } else {
            Ok(None)
        };
    }
    if params != "spk_livepatch=1" || module.version != crate::spk::base_uts_version() {
        return Err(-(abi::ENOEXEC as i32));
    }
    let mut matches = module
        .symbols
        .iter()
        .filter(|s| s.name == SYMBOL && s.kind == b'T');
    let sym = matches.next().ok_or(-(abi::ENOEXEC as i32))?;
    if matches.next().is_some()
        || !module.sections.iter().any(|s| {
            s.class == Class::Text && sym.address >= s.va && sym.address - s.va < s.size as u64
        })
    {
        return Err(-(abi::ENOEXEC as i32));
    }
    // SAFETY: this is a trusted native module, validated against the exact
    // target build and required to export the versioned callback ABI.
    Ok(Some(unsafe {
        core::mem::transmute::<usize, Callback>(sym.address as usize)
    }))
}

pub fn activate(callback: Callback) {
    SLOT.lock().replace(callback);
}

pub fn deactivate() {
    // Once acquired, no CPU is executing the old callback; subsequent calls
    // fall back to the built-in implementation before module text is freed.
    SLOT.lock().take();
}

pub fn uts_version(base: &str) -> Option<alloc::string::String> {
    let mut output = [0u8; crate::spk::UTS_FIELD_LEN - 1];
    let len = {
        let slot = SLOT.lock();
        let callback = (*slot)?;
        // SAFETY: ops must be pure, bounded, nonblocking and nonrecursive.
        unsafe { callback(base.as_ptr(), base.len(), output.as_mut_ptr(), output.len()) }
    };
    let out = output.get(..len)?;
    if out.is_empty() || out.iter().any(|b| !(b' '..=b'~').contains(b)) {
        return None;
    }
    core::str::from_utf8(out)
        .ok()
        .map(alloc::string::String::from)
}
