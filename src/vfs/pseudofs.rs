/*
 *       src/vfs/pseudofs.rs
 *       securityfs, pstore and bpf pseudo filesystems
 *       2026/12/18 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 */

//! Small kernel-API filesystems that Linux user space mounts at boot:
//!
//! * `securityfs` (`/sys/kernel/security`) publishes the active LSM list.
//!   SpaceKernel enforces POSIX capabilities only, so `lsm` reads
//!   `capability`, matching a Linux kernel built with no other LSM.
//! * `pstore` (`/sys/fs/pstore`) lists records saved by a persistent-storage
//!   backend. No backend (ERST/EFI/ramoops) is registered, so the tree is
//!   empty, exactly as Linux shows it without a backend.
//! * `bpf` (`/sys/fs/bpf`) is the BPF object namespace. Users may build the
//!   directory hierarchy; objects are inserted only by the kernel.

use super::{
    FileSystem, Inode, StatFs, VfsError,
    tree::{Attribute, Directory},
};
use alloc::sync::Arc;

pub const SECURITYFS_MAGIC: u64 = 0x7363_6673;
pub const PSTOREFS_MAGIC: u64 = 0x6165_676c;
pub const BPF_FS_MAGIC: u64 = 0xcafe_4a11;

pub struct PseudoFs {
    name: &'static str,
    magic: u64,
    root: Arc<Directory>,
}

impl PseudoFs {
    pub fn securityfs() -> Arc<Self> {
        static ROOT: crate::sync::SpinLock<Option<Arc<Directory>>> =
            crate::sync::SpinLock::new(None);
        // securityfs is a single superblock shared by every mount.
        let root = ROOT
            .lock()
            .get_or_insert_with(|| {
                let root = Directory::new(0o755, false);
                let _ = root.insert("lsm", Attribute::text("capability,bpf"));
                root
            })
            .clone();
        Arc::new(Self {
            name: "securityfs",
            magic: SECURITYFS_MAGIC,
            root,
        })
    }

    pub fn pstore() -> Arc<Self> {
        static ROOT: crate::sync::SpinLock<Option<Arc<Directory>>> =
            crate::sync::SpinLock::new(None);
        let root = ROOT
            .lock()
            .get_or_insert_with(|| Directory::new(0o750, false))
            .clone();
        Arc::new(Self {
            name: "pstore",
            magic: PSTOREFS_MAGIC,
            root,
        })
    }

    /// Every bpf mount is a fresh instance (Linux `bpf_fill_super`).
    pub fn bpf(options: &str) -> Result<Arc<Self>, VfsError> {
        let mut mode = 0o1777;
        for option in options.split(',').filter(|o| !o.is_empty()) {
            if let Some(value) = option.strip_prefix("mode=") {
                mode =
                    u32::from_str_radix(value, 8).map_err(|_| VfsError::InvalidArgument)? & 0o7777;
            } else if !matches!(
                option.split('=').next(),
                Some(
                    "uid"
                        | "gid"
                        | "delegate_cmds"
                        | "delegate_maps"
                        | "delegate_progs"
                        | "delegate_attachs"
                )
            ) {
                return Err(VfsError::InvalidArgument);
            }
        }
        Ok(Arc::new(Self {
            name: "bpf",
            magic: BPF_FS_MAGIC,
            root: Directory::new_dirs_only(mode),
        }))
    }
}

impl FileSystem for PseudoFs {
    fn fs_type(&self) -> &'static str {
        self.name
    }
    fn root_inode(&self) -> Arc<dyn Inode> {
        self.root.clone()
    }
    fn statfs(&self) -> Result<StatFs, VfsError> {
        Ok(StatFs {
            magic: self.magic,
            block_size: 4096,
            total_blocks: 0,
            free_blocks: 0,
            total_files: 0,
            free_files: 0,
            max_name_len: 255,
        })
    }
    fn cache_mode(&self) -> super::CacheMode {
        super::CacheMode::Revalidate
    }
}
