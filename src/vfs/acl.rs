/*
 *
 *       src/vfs/acl.rs
 *       POSIX access control lists
 *
 *       2026/12/26 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! POSIX access control lists (Linux `fs/posix_acl.c`).
//!
//! An ACL reaches user space as the value of an extended attribute, and that
//! is how filesystems keep it here too. ext4 has a denser format of its own on
//! disk.

use super::VfsError;
use alloc::vec::Vec;

pub const ACCESS: &str = "system.posix_acl_access";
pub const DEFAULT: &str = "system.posix_acl_default";

const USER_OBJ: u16 = 0x01;
const USER: u16 = 0x02;
const GROUP_OBJ: u16 = 0x04;
const GROUP: u16 = 0x08;
const MASK: u16 = 0x10;
const OTHER: u16 = 0x20;

/// `POSIX_ACL_XATTR_VERSION`, and `EXT4_ACL_VERSION` on disk.
const XATTR_VERSION: u32 = 2;
const EXT4_VERSION: u32 = 1;
/// `ACL_UNDEFINED_ID`, of entries that do not name anyone.
const NOBODY: u32 = u32::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Entry {
    tag: u16,
    perm: u16,
    id: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Acl(Vec<Entry>);

fn u16_at(bytes: &[u8], offset: usize) -> Option<u16> {
    let bytes = bytes.get(offset..offset + 2)?;
    Some(u16::from_le_bytes(bytes.try_into().ok()?))
}

fn u32_at(bytes: &[u8], offset: usize) -> Option<u32> {
    let bytes = bytes.get(offset..offset + 4)?;
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

impl Acl {
    /// Parse and validate the value of an extended attribute. `None` is an ACL
    /// without entries, which stands for no ACL.
    pub fn from_xattr(value: &[u8]) -> Result<Option<Self>, VfsError> {
        match u32_at(value, 0) {
            None => return Err(VfsError::InvalidArgument),
            Some(XATTR_VERSION) => {}
            Some(_) => return Err(VfsError::NotSupported),
        }
        let entries = &value[4..];
        if !entries.len().is_multiple_of(8) {
            return Err(VfsError::InvalidArgument);
        }
        let entry = |bytes: &[u8]| {
            Some(Entry {
                tag: u16_at(bytes, 0)?,
                perm: u16_at(bytes, 2)?,
                id: u32_at(bytes, 4)?,
            })
        };
        Self(entries.chunks_exact(8).filter_map(entry).collect()).validated()
    }

    pub fn to_xattr(&self) -> Vec<u8> {
        let mut value = XATTR_VERSION.to_le_bytes().to_vec();
        for entry in &self.0 {
            value.extend_from_slice(&entry.tag.to_le_bytes());
            value.extend_from_slice(&entry.perm.to_le_bytes());
            value.extend_from_slice(&entry.id.to_le_bytes());
        }
        value
    }

    /// Replace the IDs of named users and groups. `None` if one has no
    /// counterpart.
    pub fn map_ids(
        mut self,
        user: impl Fn(u32) -> Option<u32>,
        group: impl Fn(u32) -> Option<u32>,
    ) -> Option<Self> {
        for entry in &mut self.0 {
            match entry.tag {
                USER => entry.id = user(entry.id)?,
                GROUP => entry.id = group(entry.id)?,
                _ => {}
            }
        }
        Some(self)
    }

    /// `ext4_acl_from_disk`: only entries for a named user or group have an ID.
    pub fn from_ext4(value: &[u8]) -> Result<Option<Self>, VfsError> {
        if u32_at(value, 0) != Some(EXT4_VERSION) {
            return Err(VfsError::InvalidArgument);
        }
        let mut entries = Vec::new();
        let mut offset = 4;
        while offset < value.len() {
            let (Some(tag), Some(perm)) = (u16_at(value, offset), u16_at(value, offset + 2)) else {
                return Err(VfsError::InvalidArgument);
            };
            offset += 4;
            let mut id = NOBODY;
            if matches!(tag, USER | GROUP) {
                id = u32_at(value, offset).ok_or(VfsError::InvalidArgument)?;
                offset += 4;
            }
            entries.push(Entry { tag, perm, id });
        }
        Self(entries).validated()
    }

    pub fn to_ext4(&self) -> Vec<u8> {
        let mut value = EXT4_VERSION.to_le_bytes().to_vec();
        for entry in &self.0 {
            value.extend_from_slice(&entry.tag.to_le_bytes());
            value.extend_from_slice(&entry.perm.to_le_bytes());
            if matches!(entry.tag, USER | GROUP) {
                value.extend_from_slice(&entry.id.to_le_bytes());
            }
        }
        value
    }

    /// `posix_acl_valid`: owner, named users, group, named groups, mask, others,
    /// in this order; the mask is required once anyone is named.
    fn validated(self) -> Result<Option<Self>, VfsError> {
        if self.0.is_empty() {
            return Ok(None);
        }
        let mut last = 0;
        let mut named = false;
        for entry in &self.0 {
            let ordered = match entry.tag {
                USER_OBJ => last == 0,
                USER => matches!(last, USER_OBJ | USER),
                GROUP_OBJ => matches!(last, USER_OBJ | USER),
                GROUP => matches!(last, GROUP_OBJ | GROUP),
                MASK => matches!(last, GROUP_OBJ | GROUP),
                OTHER => last == MASK || (last == GROUP_OBJ && !named),
                _ => false,
            };
            let names = matches!(entry.tag, USER | GROUP);
            if !ordered || entry.perm & !7 != 0 || (names && entry.id == NOBODY) {
                return Err(VfsError::InvalidArgument);
            }
            named |= names;
            last = entry.tag;
        }
        if last != OTHER {
            return Err(VfsError::InvalidArgument);
        }
        Ok(Some(self))
    }

    /// `posix_acl_permission`: whether the ACL grants all of `want` (`MAY_*`)
    /// to someone who does not own the file.
    pub fn permits(
        &self,
        user: u32,
        owning_group: u32,
        in_group: impl Fn(u32) -> bool,
        want: u32,
    ) -> bool {
        let grants = |entry: &Entry| u32::from(entry.perm) & want == want;
        let mask = self.0.iter().find(|entry| entry.tag == MASK);
        let masked = |entry: &Entry| grants(entry) && mask.is_none_or(grants);
        let mut member = false;
        for entry in &self.0 {
            match entry.tag {
                USER if entry.id == user => return masked(entry),
                GROUP_OBJ if in_group(owning_group) => member = true,
                GROUP if in_group(entry.id) => member = true,
                OTHER => return !member && grants(entry),
                _ => continue,
            }
            // Any of the matching groups will do.
            if grants(entry) {
                return masked(entry);
            }
        }
        false
    }

    /// `posix_acl_equiv_mode`: the permission bits that describe the ACL, and
    /// whether they do so completely.
    pub fn mode(&self) -> (u32, bool) {
        let mut mode = 0;
        let mut complete = true;
        for entry in &self.0 {
            let perm = u32::from(entry.perm);
            match entry.tag {
                USER_OBJ => mode |= perm << 6,
                GROUP_OBJ => mode |= perm << 3,
                OTHER => mode |= perm,
                MASK => {
                    mode = mode & !0o070 | perm << 3;
                    complete = false;
                }
                _ => complete = false,
            }
        }
        (mode, complete)
    }

    /// The entry that the group bits of the mode stand for.
    fn group_class(&mut self) -> Option<&mut Entry> {
        let tag = if self.0.iter().any(|entry| entry.tag == MASK) {
            MASK
        } else {
            GROUP_OBJ
        };
        self.0.iter_mut().find(|entry| entry.tag == tag)
    }

    /// `__posix_acl_chmod_masq`: follow a change of the mode.
    pub fn set_mode(&mut self, mode: u32) {
        for entry in &mut self.0 {
            match entry.tag {
                USER_OBJ => entry.perm = (mode >> 6 & 7) as u16,
                OTHER => entry.perm = (mode & 7) as u16,
                _ => {}
            }
        }
        if let Some(entry) = self.group_class() {
            entry.perm = (mode >> 3 & 7) as u16;
        }
    }

    /// `posix_acl_create_masq`: turn the default ACL of a directory into the
    /// access ACL of something created in it with `mode`. Returns the mode it
    /// gets, and whether that says it all.
    pub fn inherit(&mut self, mode: u32) -> (u32, bool) {
        for entry in &mut self.0 {
            match entry.tag {
                USER_OBJ => entry.perm &= (mode >> 6) as u16,
                OTHER => entry.perm &= mode as u16,
                _ => {}
            }
        }
        if let Some(entry) = self.group_class() {
            entry.perm &= (mode >> 3) as u16;
        }
        let (permissions, complete) = self.mode();
        (mode & !0o777 | permissions, complete)
    }
}

#[cfg(feature = "boot-self-test")]
pub fn self_test() {
    let entry = |tag, perm, id| Entry { tag, perm, id };
    // u::rwx u:1000:rw- g::r-x g:50:rwx m::rw- o::---
    let acl = Acl(alloc::vec![
        entry(USER_OBJ, 7, NOBODY),
        entry(USER, 6, 1000),
        entry(GROUP_OBJ, 5, NOBODY),
        entry(GROUP, 7, 50),
        entry(MASK, 6, NOBODY),
        entry(OTHER, 0, NOBODY),
    ]);
    assert_eq!(Acl::from_xattr(&acl.to_xattr()), Ok(Some(acl.clone())));
    assert_eq!(Acl::from_ext4(&acl.to_ext4()), Ok(Some(acl.clone())));
    // Four short entries of 4 bytes and two long ones of 8.
    assert_eq!(acl.to_ext4().len(), 4 + 4 * 4 + 2 * 8);
    let groups = |of: &'static [u32]| move |gid: u32| of.contains(&gid);
    // The mask limits named users and every group.
    assert!(acl.permits(1000, 10, groups(&[]), 6));
    assert!(!acl.permits(1000, 10, groups(&[50]), 1));
    assert!(acl.permits(1001, 10, groups(&[50]), 6));
    assert!(!acl.permits(1001, 10, groups(&[50]), 1));
    assert!(acl.permits(1001, 10, groups(&[10]), 4));
    assert!(!acl.permits(1001, 10, groups(&[10]), 2));
    // One group has to grant everything, but it may be any of them.
    assert!(acl.permits(1001, 10, groups(&[10, 50]), 6));
    assert!(!acl.permits(1001, 10, groups(&[]), 4));
    assert_eq!(acl.mode(), (0o760, false));
    let mut changed = acl.clone();
    changed.set_mode(0o640);
    assert_eq!(changed.mode(), (0o640, false));
    assert!(changed.permits(1000, 10, groups(&[]), 4));
    assert!(!changed.permits(1000, 10, groups(&[]), 2));
    let mut child = acl.clone();
    assert_eq!(child.inherit(0o2664), (0o2660, false));
    let mut plain = Acl(alloc::vec![
        entry(USER_OBJ, 7, NOBODY),
        entry(GROUP_OBJ, 5, NOBODY),
        entry(OTHER, 5, NOBODY),
    ]);
    assert_eq!(plain.inherit(0o666), (0o644, true));
    // Named entries need a mask, and entries have an order.
    let mut bad = acl.clone();
    bad.0.remove(4);
    assert!(Acl::from_xattr(&bad.to_xattr()).is_err());
    let mut bad = acl.clone();
    bad.0.swap(0, 1);
    assert!(Acl::from_xattr(&bad.to_xattr()).is_err());
    assert!(Acl::from_xattr(&acl.to_xattr()[..9]).is_err());
    assert_eq!(Acl::from_xattr(&XATTR_VERSION.to_le_bytes()), Ok(None));
}
