//! VFS boot tests.

use super::*;

pub fn run_self_test() {
    assert_eq!(rebase("/tmp/newroot/usr", "/tmp/newroot", "/"), "/usr");
    assert_eq!(rebase("/dev/pts", "/", "/oldroot"), "/oldroot/dev/pts");
    assert_eq!(rebase("/tmp/newroot", "/tmp/newroot", "/"), "/");
    let runtime = create_fs("tmpfs", "tmpfs", "mode=0700,uid=1000,gid=1001,size=1M").unwrap();
    let stat = runtime.root_inode().metadata().unwrap();
    assert_eq!(
        (stat.mode & 0o7777, stat.uid, stat.gid),
        (0o700, 1000, 1001)
    );
    for invalid in ["mode=0780", "uid=-1", "gid=4294967295"] {
        assert!(matches!(
            create_fs("tmpfs", "tmpfs", invalid),
            Err(VfsError::InvalidArgument)
        ));
    }

    // 1. Test RamFS create, write, read, symlink, readlink, unlink
    // systemd recursively chowns runtime directories via O_PATH, even
    // when they already contain socket activation endpoints.
    let socket = "/tmp/vfs_path_socket";
    create_socket_abs(socket).unwrap();
    assert!(matches!(
        open_abs(socket, abi::O_RDONLY, 0),
        Err(VfsError::NoSuchDeviceOrAddress)
    ));
    let pinned = open_abs(socket, abi::O_PATH | abi::O_NOFOLLOW | abi::O_CLOEXEC, 0).unwrap();
    unlink_abs(socket, false).unwrap();
    assert_eq!(pinned.inode.metadata().unwrap().kind, InodeKind::Socket);

    write_file("/tmp/vfs_test.txt", b"hello-vfs-ramfs").expect("VFS ramfs write failed");
    let data = read_file("/tmp/vfs_test.txt").expect("VFS ramfs read failed");
    assert_eq!(&data, b"hello-vfs-ramfs");

    symlink_abs("/tmp/vfs_test.txt", "/tmp/vfs_link.txt").expect("VFS symlink failed");
    assert_eq!(
        readlink_abs("/tmp/vfs_link.txt").expect("VFS readlink failed"),
        "/tmp/vfs_test.txt"
    );
    let link_data = read_file("/tmp/vfs_link.txt").expect("VFS symlink read failed");
    assert_eq!(&link_data, b"hello-vfs-ramfs");
    unlink_abs("/tmp/vfs_link.txt", false).expect("VFS unlink symlink failed");
    unlink_abs("/tmp/vfs_test.txt", false).expect("VFS unlink file failed");

    // 2. Test DevFS (/dev/zero, /dev/null, /dev/urandom, /dev/ram0)
    let f_zero = open_abs("/dev/zero", abi::O_RDONLY, 0).expect("open /dev/zero failed");
    let mut zbuf = [0xAAu8; 32];
    assert_eq!(f_zero.read(&mut zbuf).unwrap(), 32);
    assert!(zbuf.iter().all(|&b| b == 0));

    let f_null = open_abs("/dev/null", abi::O_RDWR, 0).expect("open /dev/null failed");
    assert_eq!(f_null.write(b"discarded").unwrap(), 9);
    assert_eq!(f_null.read(&mut zbuf).unwrap(), 0);

    let f_blk = open_abs("/dev/ram0", abi::O_RDONLY, 0).expect("open /dev/ram0 failed");
    let mut mbr_sig = [0u8; 2];
    assert_eq!(f_blk.pread(510, &mut mbr_sig).unwrap(), 2);
    assert_eq!(mbr_sig, [0x55, 0xAA]);

    // 3. Test ProcFS (/proc/version, /proc/mounts, /proc/partitions)
    let ver = read_file("/proc/version").expect("read /proc/version failed");
    assert!(ver.starts_with(b"SpaceKernel version "));
    let release = crate::spk::release();
    assert!(
        ver.windows(release.len())
            .any(|window| window == release.as_bytes()),
        "/proc/version lacks UTS release"
    );
    let mounts = read_file("/proc/mounts").expect("read /proc/mounts failed");
    assert!(!mounts.is_empty());

    // 4. Test FAT32 (/mnt) create, LFN support, write, read, mkdir, unlink, rmdir
    if let Err(error) = mkdir_abs("/mnt/testdir", 0o755) {
        panic!("FAT32 mkdir failed: {:?}", error);
    }
    write_file("/mnt/testdir/long_file_name_test.txt", b"FAT32-LFN-OK")
        .expect("FAT32 LFN write failed");
    let fat_read =
        read_file("/mnt/testdir/long_file_name_test.txt").expect("FAT32 LFN read failed");
    assert_eq!(&fat_read, b"FAT32-LFN-OK");
    unlink_abs("/mnt/testdir/long_file_name_test.txt", false).expect("FAT32 unlink failed");
    unlink_abs("/mnt/testdir", true).expect("FAT32 rmdir failed");
    sync_all();

    crate::verbose::log(format_args!(
        "VFS (RamFS/DevFS/ProcFS/FAT32) self-test passed"
    ));
}
