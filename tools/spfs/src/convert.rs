//! Offline migration from an immutable image of a clean ext4 filesystem.
//! Requires Linux mount namespaces, e2fsck and util-linux mount/umount.

use std::collections::BTreeMap;
use std::ffi::{CString, OsStr};
use std::fs::{self, File, Metadata};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileExt, FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use spfs_tools::{
    Image, Result, error,
    format::BLOCK_SIZE,
    namespace::{self, NewInode},
    now,
    objects::{Kind, ROOT_INO, Timestamp},
    publish, size, uuid,
};

unsafe extern "C" {
    fn unshare(flags: i32) -> i32;
    fn flock(fd: i32, op: i32) -> i32;
    fn lseek(fd: i32, offset: i64, whence: i32) -> i64;
    fn ioctl(fd: i32, request: usize, ...) -> i32;
    fn llistxattr(path: *const std::ffi::c_char, out: *mut u8, len: usize) -> isize;
    fn lgetxattr(
        path: *const std::ffi::c_char,
        name: *const std::ffi::c_char,
        out: *mut u8,
        len: usize,
    ) -> isize;
}

fn command(name: &str, args: &[&OsStr]) -> Result<()> {
    let status = Command::new(name).args(args).status()?;
    if !status.success() {
        return Err(format!("{name} failed: {status}").into());
    }
    Ok(())
}

fn source(path: &Path) -> Result<(File, u64)> {
    // The operator must keep the image offline. The advisory lock also
    // prevents cooperating writers; both e2fsck and mount use the open fd.
    let mut file = File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err("expected an immutable ext4 image".into());
    }
    if unsafe { flock(file.as_raw_fd(), 2 | 4) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    let mut sb = [0; 1024];
    file.seek(SeekFrom::Start(1024))?;
    file.read_exact(&mut sb)?;
    let le16 = |n| u16::from_le_bytes(sb[n..n + 2].try_into().unwrap());
    let le32 = |n| u32::from_le_bytes(sb[n..n + 4].try_into().unwrap());
    let incompat = le32(0x60);
    let ro_compat = le32(0x64);
    let compat = le32(0x5c);
    if le16(0x38) != 0xef53 || le16(0x3a) != 1 || le32(0xe8) != 0 || incompat & 4 != 0 {
        return Err("ext4 source is not a clean, fully checkpointed volume; unmount it and run e2fsck first".into());
    }
    // Refuse global flags for encrypted/casefolded namespaces, verity,
    // quotas, snapshots, shared blocks, external journals and unknown features.
    // An empty orphan file is layout only. ORPHAN_PRESENT remains rejected
    // by RO_COMPAT, and e2fsck checks the orphan file before we mount.
    const COMPAT: u32 = 0x0000_003f | 0x0000_0200 | 0x0000_1000;
    const INCOMPAT: u32 = 0x0000_0002
        | 0x0000_0040
        | 0x0000_0080
        | 0x0000_0200
        | 0x0000_0400
        | 0x0000_2000
        | 0x0000_4000;
    const RO_COMPAT: u32 = 0x0000_0001
        | 0x0000_0002
        | 0x0000_0008
        | 0x0000_0010
        | 0x0000_0020
        | 0x0000_0040
        | 0x0000_0400;
    if compat & !COMPAT != 0 || incompat & !INCOMPAT != 0 || ro_compat & !RO_COMPAT != 0 {
        return Err(format!(
            "unsupported ext4 features: compat={:#x}, incompat={:#x}, ro_compat={:#x}",
            compat & !COMPAT,
            incompat & !INCOMPAT,
            ro_compat & !RO_COMPAT
        )
        .into());
    }
    let shift = le32(0x18);
    if shift > 6 {
        return Err("invalid ext4 block size".into());
    }
    let high = if incompat & 0x80 != 0 {
        u64::from(le32(0x150)) << 32
    } else {
        0
    };
    let volume = (high | u64::from(le32(4)))
        .checked_mul(1024 << shift)
        .ok_or("invalid ext4 size")?;
    if volume > file.metadata()?.len() {
        return Err("truncated ext4 source image".into());
    }
    let fd = format!("/proc/{}/fd/{}", std::process::id(), file.as_raw_fd());
    command("e2fsck", &[OsStr::new("-fn"), OsStr::new(&fd)])?;
    Ok((file, volume))
}

struct Mount(PathBuf);
impl Drop for Mount {
    fn drop(&mut self) {
        let _ = Command::new("umount").arg(&self.0).status();
        let _ = fs::remove_dir(&self.0);
    }
}

fn mount_source(file: &File) -> Result<Mount> {
    if unsafe { unshare(0x0002_0000) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    command("mount", &[OsStr::new("--make-rprivate"), OsStr::new("/")])?;
    let temp =
        std::env::temp_dir().join(format!("spfs-ext4-{:032x}", u128::from_le_bytes(uuid()?)));
    fs::DirBuilder::new().mode(0o700).create(&temp)?;
    let fd = format!("/proc/{}/fd/{}", std::process::id(), file.as_raw_fd());
    let opts = "ro,noload,noatime,nodev,nosuid,noexec,loop";
    if let Err(err) = command(
        "mount",
        &[
            OsStr::new("-t"),
            OsStr::new("ext4"),
            OsStr::new("-o"),
            OsStr::new(opts),
            OsStr::new(&fd),
            temp.as_os_str(),
        ],
    ) {
        let _ = fs::remove_dir(&temp);
        return Err(err);
    }
    Ok(Mount(temp))
}

fn cpath(path: &Path) -> Result<CString> {
    Ok(CString::new(path.as_os_str().as_bytes())?)
}

fn value(read: impl Fn(*mut u8, usize) -> isize) -> Result<Vec<u8>> {
    let len = read(std::ptr::null_mut(), 0);
    if len < 0 {
        return Err(io::Error::last_os_error().into());
    }
    let mut out = vec![0; len as usize];
    if len != 0 && read(out.as_mut_ptr(), out.len()) != len {
        return Err("xattr changed or could not be read".into());
    }
    Ok(out)
}

fn attrs(path: &Path) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let path = cpath(path)?;
    let names = value(|out, len| unsafe { llistxattr(path.as_ptr(), out, len) })?;
    let mut values = Vec::new();
    for key in names.split(|&byte| byte == 0).filter(|key| !key.is_empty()) {
        if key.len() > 255 || std::str::from_utf8(key).is_err() {
            return Err("xattr name is not representable".into());
        }
        let name = CString::new(key)?;
        let data = value(|out, len| unsafe { lgetxattr(path.as_ptr(), name.as_ptr(), out, len) })?;
        if data.len() > 65_536 {
            return Err("unsupported xattr value larger than 64 KiB".into());
        }
        values.push((key.to_vec(), data));
    }
    Ok(values)
}

fn flags(path: &Path, kind: Kind) -> Result<()> {
    if !matches!(kind, Kind::Regular | Kind::Directory) {
        return Ok(());
    }
    let file = File::open(path)?;
    let mut got = 0i32;
    let request = if usize::BITS == 64 {
        0x8008_6601
    } else {
        0x8004_6601
    };
    if unsafe { ioctl(file.as_raw_fd(), request, &mut got as *mut i32) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    // Extents and indexed directories are layout, not inode semantics.
    if got & !(0x0008_0000 | 0x0000_1000) != 0 {
        return Err(format!("unsupported ext4 inode flags {got:#x}: {}", path.display()).into());
    }
    Ok(())
}

fn kind(meta: &Metadata) -> Result<Kind> {
    let ty = meta.file_type();
    Ok(if ty.is_dir() {
        Kind::Directory
    } else if ty.is_file() {
        Kind::Regular
    } else if ty.is_symlink() {
        Kind::Symlink
    } else if ty.is_char_device() {
        Kind::Character
    } else if ty.is_block_device() {
        Kind::Block
    } else if ty.is_fifo() {
        Kind::Fifo
    } else if ty.is_socket() {
        return Err("refusing to migrate an ext4 socket inode".into());
    } else {
        return Err("unsupported inode type".into());
    })
}

fn seek(file: &File, at: u64, whence: i32) -> Result<Option<u64>> {
    let result = unsafe { lseek(file.as_raw_fd(), at.try_into()?, whence) };
    if result >= 0 {
        return Ok(Some(result as u64));
    }
    let error = io::Error::last_os_error();
    if whence == 3 && error.raw_os_error() == Some(6) {
        Ok(None)
    } else {
        Err(error.into())
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Extent {
    logical: u64,
    physical: u64,
    len: u64,
    reserved64: [u64; 2],
    flags: u32,
    reserved: [u32; 3],
}

#[repr(C)]
struct Fiemap {
    start: u64,
    len: u64,
    flags: u32,
    mapped: u32,
    count: u32,
    reserved: u32,
    extents: [Extent; 32],
}

fn preflight_file(path: &Path, len: u64) -> Result<()> {
    let file = File::open(path)?;
    let mut map = Fiemap {
        start: 0,
        len: u64::MAX,
        flags: 0,
        mapped: 0,
        count: 32,
        reserved: 0,
        extents: [Extent::default(); 32],
    };
    // Unlike SEEK_DATA, FIEMAP reports unwritten allocations, including
    // reservations beyond EOF. SPFS v1 has no equivalent to these extents.
    let mut last = false;
    while !last {
        map.len = u64::MAX - map.start;
        map.mapped = 0;
        if unsafe { ioctl(file.as_raw_fd(), 0xc020_660b_usize, &mut map as *mut Fiemap) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        if map.mapped == 0 {
            break;
        }
        let extents = map
            .extents
            .get(..map.mapped as usize)
            .ok_or("invalid FIEMAP count")?;
        for e in extents {
            if e.logical < map.start || e.len == 0 {
                return Err("invalid ext4 extent order".into());
            }
            if e.flags & !1 != 0 || e.logical >= len {
                return Err(format!(
                    "unsupported ext4 allocation at {} in {} (FIEMAP flags {:#x})",
                    e.logical,
                    path.display(),
                    e.flags
                )
                .into());
            }
            map.start = e.logical.checked_add(e.len).ok_or("ext4 extent overflow")?;
            last = e.flags & 1 != 0;
        }
    }
    sparse(&file, path, len, |_, _| Ok(()), false)
}

fn sparse(
    file: &File,
    path: &Path,
    len: u64,
    mut data: impl FnMut(u64, &[u8]) -> Result<()>,
    copy: bool,
) -> Result<()> {
    let mut at = 0;
    let mut buffer = if copy {
        vec![0; 256 * 1024]
    } else {
        Vec::new()
    };
    while at < len {
        let Some(start) = seek(file, at, 3)? else {
            break;
        }; // SEEK_DATA
        let end = seek(file, start, 4)?
            .ok_or("SEEK_HOLE returned no end")?
            .min(len);
        if start < at || end <= start {
            return Err("invalid ext4 sparse extent".into());
        }
        // A sub-page hole cannot be represented by SPFS. Report this instead
        // of silently turning it into allocated zeros during migration.
        if start % BLOCK_SIZE as u64 != 0 || end != len && end % BLOCK_SIZE as u64 != 0 {
            return Err(format!(
                "sub-4KiB sparse extent cannot be represented: {}",
                path.display()
            )
            .into());
        }
        let mut pos = start;
        while copy && pos < end {
            let n = (end - pos).min(buffer.len() as u64) as usize;
            file.read_exact_at(&mut buffer[..n], pos)?;
            data(pos, &buffer[..n])?;
            pos += n as u64;
        }
        at = end;
    }
    Ok(())
}

fn stamp(s: i64, ns: i64) -> Timestamp {
    Timestamp {
        seconds: s,
        nanos: ns as u32,
    }
}
fn times(meta: &Metadata) -> [Timestamp; 4] {
    // created() probes statx where supported. Ext4 without birthtime gives
    // an explicit zero rather than confusing it with a real change time.
    let birth = meta
        .created()
        .ok()
        .map(|t| match t.duration_since(std::time::UNIX_EPOCH) {
            Ok(at) => stamp(at.as_secs() as i64, i64::from(at.subsec_nanos())),
            Err(err) => {
                let at = err.duration();
                let nanos = i64::from(at.subsec_nanos());
                stamp(
                    -(at.as_secs() as i64) - i64::from(nanos != 0),
                    (1_000_000_000 - nanos) % 1_000_000_000,
                )
            }
        })
        .unwrap_or_default();
    [
        stamp(meta.atime(), meta.atime_nsec()),
        stamp(meta.mtime(), meta.mtime_nsec()),
        stamp(meta.ctime(), meta.ctime_nsec()),
        birth,
    ]
}

fn names(path: &Path) -> Result<Vec<PathBuf>> {
    let mut entries = fs::read_dir(path)?
        .map(|res| res.map(|d| d.path()))
        .collect::<io::Result<Vec<_>>>()?;
    entries.sort();
    for entry in &entries {
        let name = entry.file_name().unwrap().as_bytes();
        if name.len() > 255 || std::str::from_utf8(name).is_err() {
            return Err(format!(
                "name is not representable by the SpaceOS VFS: {}",
                entry.display()
            )
            .into());
        }
    }
    Ok(entries)
}

fn preflight(root: &Path) -> Result<()> {
    let mut todo = vec![root.to_owned()];
    while let Some(path) = todo.pop() {
        let st = fs::symlink_metadata(&path)?;
        let ty = kind(&st)?;
        flags(&path, ty)?;
        attrs(&path)?;
        match ty {
            Kind::Directory => todo.extend(names(&path)?),
            Kind::Regular => preflight_file(&path, st.size())?,
            Kind::Symlink => {
                let target = fs::read_link(&path)?;
                if target.as_os_str().len() >= BLOCK_SIZE || target.to_str().is_none() {
                    return Err("symlink target not representable by SpaceOS VFS".into());
                }
            }
            _ => (),
        }
    }
    Ok(())
}

fn migrate(root: &Path, image: Image) -> Result<()> {
    let mut fs = namespace::format(image, uuid()?, now()?).map_err(error)?;
    let mut links = BTreeMap::new();
    let mut all = BTreeMap::new();
    let mut todo = vec![(root.to_owned(), ROOT_INO, true)];
    while let Some((path, parent, is_root)) = todo.pop() {
        let st = fs::symlink_metadata(&path)?;
        let ty = kind(&st)?;
        let now = times(&st)[2];
        let name = path.file_name().unwrap_or(OsStr::new(".")).as_bytes();
        let key = (st.dev(), st.ino());
        if ty != Kind::Directory
            && let Some(&old) = links.get(&key)
        {
            fs.link(parent, name, old, now).map_err(error)?;
            continue;
        }
        let id = if is_root {
            ROOT_INO
        } else {
            let link = if ty == Kind::Symlink {
                Some(fs::read_link(&path)?)
            } else {
                None
            };
            fs.create(
                parent,
                name,
                NewInode {
                    kind: ty,
                    mode: (st.mode() & 0o7777) as u16,
                    uid: st.uid(),
                    gid: st.gid(),
                    rdev: st.rdev(),
                    now,
                },
                link.as_ref().map(|target| target.as_os_str().as_bytes()),
            )
            .map_err(error)?
            .id
        };
        all.insert(id, (path.clone(), st));
        let st = &all[&id].1;
        if ty == Kind::Directory {
            todo.extend(
                names(&path)?
                    .into_iter()
                    .rev()
                    .map(|child| (child, id, false)),
            );
        } else {
            links.insert(key, id);
            if ty == Kind::Regular {
                sparse(
                    &File::open(&path)?,
                    &path,
                    st.size(),
                    |offset, bytes| {
                        if fs.write(id, offset, bytes, now).map_err(error)? != bytes.len() {
                            return Err("short SPFS image write".into());
                        }
                        Ok(())
                    },
                    true,
                )?;
                fs.truncate(id, st.size(), now).map_err(error)?;
            }
        }
        for (key, data) in attrs(&path)? {
            fs.setxattr(id, &key, Some(&data), 1, now).map_err(error)?;
        }
    }
    // Restore timestamps after creating children and links; those operations
    // intentionally modify directory mtime and inode ctime.
    for (&id, (path, st)) in &all {
        let times = times(st);
        fs.attributes(id, |node| {
            node.times = times;
            node.mode = (st.mode() & 0o7777) as u16;
            node.uid = st.uid();
            node.gid = st.gid();
        })
        .map_err(error)?;
        let node = fs.stat(id).map_err(error)?;
        let ty = kind(st)?;
        if node.nlink as u64 != st.nlink()
            || node.times != times
            || node.rdev != st.rdev()
            || node.mode != (st.mode() & 0o7777) as u16
            || node.uid != st.uid()
            || node.gid != st.gid()
            || node.kind != ty
        {
            return Err(format!("metadata mismatch: {}", path.display()).into());
        }
        for (key, data) in attrs(path)? {
            if fs.getxattr(id, &key).map_err(error)? != data {
                return Err("xattr verification failed".into());
            }
        }
        if ty == Kind::Symlink {
            let link = fs::read_link(path)?;
            let source = link.as_os_str().as_bytes();
            let mut result = vec![0; source.len()];
            if node.size != source.len() as u64
                || fs.read(id, 0, &mut result).map_err(error)? != source.len()
                || result != source
            {
                return Err(format!("symlink verification failed: {}", path.display()).into());
            }
        }
        if ty == Kind::Regular {
            let mut pages = 0;
            sparse(
                &File::open(path)?,
                path,
                st.size(),
                |offset, source| {
                    let mut target = vec![0; source.len()];
                    if fs.read(id, offset, &mut target).map_err(error)? != source.len()
                        || target != source
                    {
                        return Err(format!(
                            "data verification failed: {} at {offset}",
                            path.display()
                        )
                        .into());
                    }
                    pages += source.len().div_ceil(BLOCK_SIZE) as u64;
                    Ok(())
                },
                true,
            )?;
            if node.blocks != pages || node.size != st.size() {
                return Err(format!("sparse layout or length mismatch: {}", path.display()).into());
            }
        }
    }
    fs.checkpoint().map_err(error)
}

fn run() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if !(2..=3).contains(&args.len()) {
        return Err(
            "usage: spfs-convert CLEAN_EXT4_IMAGE NEW_SPFS_IMAGE [SIZE] (Linux, offline)".into(),
        );
    }
    if !fs::metadata(&args[0])?.is_file() {
        return Err("make a read-only image of the unmounted ext4 partition first; direct device conversion is not supported".into());
    }
    let (file, capacity) = source(Path::new(&args[0]))?;
    let bytes = if let Some(arg) = args.get(2) {
        size(arg.to_str().ok_or("invalid size")?)?
    } else {
        capacity.next_multiple_of(BLOCK_SIZE as u64)
    };
    let mount = mount_source(&file)?;
    preflight(&mount.0)?;
    publish(Path::new(&args[1]), bytes, |image| migrate(&mount.0, image))
}

fn main() {
    if let Err(err) = run() {
        eprintln!("spfs-convert: {err}");
        std::process::exit(1);
    }
}
