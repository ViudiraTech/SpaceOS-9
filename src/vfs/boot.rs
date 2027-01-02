//! Initial root selection, device publication and background services.

use super::*;

/// Honor CONFIG_DEVTMPFS_MOUNT. Device registration is independent of
/// exposing the tree in the initial mount namespace.
fn mount_boot_devices() {
    let mut enabled = cfg!(feature = "devtmpfs-mount");
    for word in crate::boot::cmdline().split_ascii_whitespace() {
        match word {
            "devtmpfs.mount=0" => enabled = false,
            "devtmpfs.mount=1" => enabled = true,
            _ => {}
        }
    }
    if enabled && let Err(error) = mount_fs("devtmpfs", "/dev", Arc::new(devtmpfs::DevTmpFs)) {
        crate::kwarn!("devtmpfs: failed to mount /dev: {error:?}");
    }
}

/// Mount the bootloader-provided FAT32 root.
fn init_module_root() {
    let disk = rootfs::module_disk().expect("rootfs module disappeared");
    block::register_device(disk);
    let (dev_id, device) = block::find_device("rootfs").expect("rootfs device not registered");
    let filesystem = fat32::Fat32Fs::mount(dev_id, device).expect("FAT32 rootfs mount failed");
    rootfs::publish_data_modules();
    mount_fs("rootfs", "/", filesystem).expect("failed to mount FAT32 rootfs");

    crate::device::init();
    for directory in ["/dev", "/proc", "/sys", "/tmp", "/run"] {
        let _ = mkdir_abs(directory, 0o755);
    }
    mount_boot_devices();
    let _ = mount_fs("tmpfs", "/tmp", Arc::new(ramfs::RamFs::new()));
    let _ = mount_fs("tmpfs", "/run", Arc::new(ramfs::RamFs::new()));
    kinfo!(
        "vfs: FAT32 rootfs module mounted on / ({} filesystems mounted)",
        list_mounts().len()
    );
}

/// Mount the ext4 volume named by `root=` on the kernel command line.
fn init_disk_root() -> bool {
    let Some(source) = crate::boot::cmdline()
        .split_ascii_whitespace()
        .find_map(|word| word.strip_prefix("root="))
    else {
        return false;
    };
    let found = if source == "limine-boot-disk" {
        block::limine_root_partition()
    } else {
        block::find_device(source.strip_prefix("/dev/").unwrap_or(source))
    };
    let Some((index, device)) = found else {
        kwarn!("vfs: root device {} not found", source);
        return false;
    };
    let selected;
    let source = if source == "limine-boot-disk" {
        selected = format!("/dev/{}", device.info().name);
        &selected
    } else {
        source
    };
    let filesystem = match ext4_superblock(index, device) {
        Ok(filesystem) => filesystem,
        Err(error) => {
            kwarn!("vfs: ext4 mount of {} failed: {:?}", source, error);
            return false;
        }
    };
    ROOT_EXT4.lock().replace(filesystem.clone());
    if mount_fs(source, "/", filesystem).is_err() {
        return false;
    }
    crate::device::init();
    for directory in ["/dev", "/proc", "/sys", "/tmp", "/run"] {
        let _ = mkdir_abs(directory, 0o755);
    }
    mount_boot_devices();
    let _ = mount_fs("tmpfs", "/tmp", Arc::new(ramfs::RamFs::new_tmpfs()));
    if let Ok(run) = ramfs::RamFs::mount_tmpfs("mode=0755") {
        let _ = mount_fs("tmpfs", "/run", Arc::new(run));
    }
    if crate::boot::init_path().is_none() && lookup_abs("/dev/console", true).is_ok() {
        let _ = mkdir_abs("/dev/pts", 0o755);
        let _ = mount_fs("devpts", "/dev/pts", Arc::new(crate::tty::pty::DevPts));
        let _ = mkdir_abs("/dev/shm", 0o1777);
        let _ = mount_fs("tmpfs", "/dev/shm", Arc::new(ramfs::RamFs::new_tmpfs()));
    }
    kinfo!("vfs: ext4 root {} mounted on /", source);
    true
}

static ROOT_EXT4: SpinLock<Option<Arc<ext4::Ext4Fs>>> = SpinLock::new(None);

/// ext4 superblocks by block-device index. Mounting a device that is already
/// mounted reuses its superblock, as Linux `sget()` does, so two mounts never
/// drive one journal through independent in-memory states.
static EXT4_SUPERS: SpinLock<Vec<(usize, alloc::sync::Weak<ext4::Ext4Fs>)>> =
    SpinLock::new(Vec::new());

pub(super) fn ext4_superblock(
    index: usize,
    device: Arc<dyn block::BlockDevice>,
) -> Result<Arc<ext4::Ext4Fs>, VfsError> {
    let mut supers = EXT4_SUPERS.lock();
    supers.retain(|(_, weak)| weak.strong_count() > 0);
    if let Some(fs) = supers
        .iter()
        .find(|(i, _)| *i == index)
        .and_then(|(_, weak)| weak.upgrade())
    {
        return Ok(fs);
    }
    let fs = ext4::Ext4Fs::mount(device)?;
    supers.push((index, Arc::downgrade(&fs)));
    Ok(fs)
}

/// Start background services that need the scheduler, such as journal commit.
pub fn start_services() {
    if let Some(filesystem) = ROOT_EXT4.lock().clone() {
        filesystem.start_flusher();
    }
}

pub fn init() {
    fd::init_file_max();
    if init_disk_root() {
        return;
    }
    // When a FAT32 root module is attached, it becomes `/`; the kernel's
    // RamFS remains only for /tmp and /run.
    if rootfs::module_disk().is_some() {
        init_module_root();
        return;
    }

    // 1. Mount RamFS on `/`
    let root_fs = Arc::new(ramfs::RamFs::new());
    mount_fs("ramfs", "/", root_fs).expect("vfs: failed to mount rootfs");

    for dir in [
        "/dev", "/proc", "/sys", "/tmp", "/mnt", "/etc", "/var", "/home",
    ] {
        let _ = mkdir_abs(dir, 0o755);
    }

    // Populate standard /etc configuration files
    let _ = write_file(
        "/etc/hostname",
        format!("{}\n", crate::spk::hostname()).as_bytes(),
    );
    let _ = write_file(
        "/etc/os-release",
        format!(
            "NAME=\"{}\"\nVERSION=\"{}\"\nID={}\nVERSION_ID=\"{}\"\nPRETTY_NAME=\"{}\"\nHOME_URL=\"{}\"\n",
            crate::spk::DISTRO_NAME,
            crate::spk::DISTRO_VERSION,
            crate::spk::DISTRO_ID,
            crate::spk::DISTRO_VERSION,
            crate::spk::DISTRO_PRETTY_NAME,
            crate::spk::DISTRO_HOME_URL
        )
        .as_bytes(),
    );
    let _ = write_file(
        "/etc/motd",
        b"Welcome to SpaceKernel (Linux ABI VFS + IDE/AHCI/NVMe Storage Subsystem)\n",
    );
    let _ = write_file(
        "/etc/fstab",
        b"ramfs   /      ramfs  defaults 0 0\ndevtmpfs /dev devtmpfs nosuid 0 0\nproc /proc proc nosuid,nodev,noexec 0 0\nsysfs /sys sysfs nosuid,nodev,noexec 0 0\n",
    );

    // 2. Publish devices before handing over to PID 1.
    crate::device::init();
    mount_boot_devices();

    // 3. Mount the preferred FAT32 partition on `/mnt`
    // Prefer hardware NVMe/AHCI/IDE partitions first if available, falling back to `ram0p1`.
    let candidates = ["nvme0n1p1", "sda1", "hda1", "ram0p1"];
    let mut mounted_fat = false;
    for cand in candidates {
        if let Some((dev_id, dev)) = block::find_device(cand)
            && let Ok(fat_fs) = fat32::Fat32Fs::mount(dev_id, dev)
        {
            let dev_path = format!("/dev/{}", cand);
            if mount_fs(&dev_path, "/mnt", fat_fs).is_ok() {
                kinfo!("vfs: mounted FAT32 ({}) on /mnt", dev_path);
                mounted_fat = true;
                break;
            }
        }
    }

    if mounted_fat {
        let _ = write_file(
            "/mnt/README.TXT",
            b"SpaceKernel FAT32 Volume\r\nBacked by unified block cache and storage driver.\r\n",
        );
        let _ = write_file(
            "/mnt/KERNEL.INI",
            b"[spacekernel]\r\nvfs=linux-abi\r\nstorage=ide,ahci,nvme,ramdisk\r\n",
        );
    }

    kinfo!(
        "vfs: initialized ({} filesystems mounted)",
        list_mounts().len()
    );
}
