//! Image tooling uses the exact kernel codecs, allocator and redo protocol.
extern crate alloc;

#[path = "../../../modules/spfs/src/allocator.rs"]
mod allocator;
#[path = "../../../modules/spfs/src/commit.rs"]
pub mod commit;
#[path = "../../../modules/spfs/src/directory.rs"]
mod directory;
#[path = "../../../modules/spfs/src/format.rs"]
pub mod format;
#[path = "../../../modules/spfs/src/journal.rs"]
mod journal;
#[path = "../../../modules/spfs/src/namespace.rs"]
pub mod namespace;
#[path = "../../../modules/spfs/src/objects.rs"]
pub mod objects;
#[path = "../../../modules/spfs/src/tree.rs"]
mod tree;
#[path = "../../../modules/spfs/src/volume.rs"]
mod volume;
#[path = "../../../modules/spfs/src/window_io.rs"]
mod window_io;
#[path = "../../../modules/spfs/src/xattr.rs"]
mod xattr;

use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{FileExt, FileTypeExt, OpenOptionsExt};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use commit::Device;
use format::{BLOCK_SIZE, Block, Error, valid_volume_size};
use objects::Timestamp;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub struct Image {
    file: File,
    blocks: u64,
    writable: bool,
}

impl Image {
    pub fn open(path: &Path) -> Result<Self> {
        let file = File::open(path)?;
        Self::new(file, false)
    }

    pub fn create(path: &Path, bytes: u64) -> Result<Self> {
        if !bytes.is_multiple_of(BLOCK_SIZE as u64) || !valid_volume_size(bytes / BLOCK_SIZE as u64)
        {
            return Err("image size must be a supported multiple of 4096 bytes".into());
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        if let Err(err) = file.set_len(bytes) {
            let _ = std::fs::remove_file(path);
            return Err(err.into());
        }
        Self::new(file, true)
    }

    fn new(file: File, writable: bool) -> Result<Self> {
        let meta = file.metadata()?;
        let bytes = if meta.file_type().is_block_device() {
            device_bytes(&file)?
        } else if meta.is_file() {
            meta.len()
        } else {
            return Err("not an image or block device".into());
        };
        let blocks = bytes / BLOCK_SIZE as u64;
        if !valid_volume_size(blocks) {
            return Err("unsupported image size".into());
        }
        Ok(Self {
            file,
            blocks,
            writable,
        })
    }

    fn offset(&self, at: u64) -> std::result::Result<u64, Error> {
        if at >= self.blocks {
            return Err(Error::Invalid);
        }
        Ok(at * BLOCK_SIZE as u64)
    }
}

fn device_bytes(file: &File) -> io::Result<u64> {
    use std::os::fd::AsRawFd;
    unsafe extern "C" {
        fn ioctl(fd: i32, request: usize, ...) -> i32;
    }
    let mut bytes = 0u64;
    let request = if usize::BITS == 64 {
        0x8008_1272
    } else {
        0x8004_1272
    };
    if unsafe { ioctl(file.as_raw_fd(), request, &mut bytes as *mut u64) } < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(bytes)
    }
}

impl Device for Image {
    fn blocks(&self) -> u64 {
        self.blocks
    }
    fn read(&self, at: u64, raw: &mut Block) -> std::result::Result<(), Error> {
        self.file
            .read_exact_at(raw, self.offset(at)?)
            .map_err(|_| Error::Io)
    }
    fn write(&self, at: u64, raw: &Block) -> std::result::Result<(), Error> {
        if !self.writable {
            return Err(Error::ReadOnly);
        }
        self.file
            .write_all_at(raw, self.offset(at)?)
            .map_err(|_| Error::Io)
    }
    fn read_run(&self, at: u64, raw: &mut [u8]) -> std::result::Result<(), Error> {
        let offset = self.offset(at)?;
        if raw.len() as u64 > self.blocks * BLOCK_SIZE as u64 - offset {
            return Err(Error::Invalid);
        }
        self.file.read_exact_at(raw, offset).map_err(|_| Error::Io)
    }
    fn write_run(&self, at: u64, raw: &[u8]) -> std::result::Result<(), Error> {
        if !self.writable {
            return Err(Error::ReadOnly);
        }
        let offset = self.offset(at)?;
        if raw.len() as u64 > self.blocks * BLOCK_SIZE as u64 - offset {
            return Err(Error::Invalid);
        }
        self.file.write_all_at(raw, offset).map_err(|_| Error::Io)
    }
    fn flush(&self) -> std::result::Result<(), Error> {
        self.file.sync_all().map_err(|_| Error::Io)
    }
}

pub fn uuid() -> Result<[u8; 16]> {
    let mut uuid = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut uuid)?;
    uuid[6] = (uuid[6] & 15) | 0x40;
    uuid[8] = (uuid[8] & 63) | 0x80;
    Ok(uuid)
}

pub fn now() -> Result<Timestamp> {
    let at = SystemTime::now().duration_since(UNIX_EPOCH)?;
    Ok(Timestamp {
        seconds: at.as_secs().try_into()?,
        nanos: at.subsec_nanos(),
    })
}

pub fn size(text: &str) -> Result<u64> {
    let (text, factor) = match text.as_bytes().last() {
        Some(b'K' | b'k') => (&text[..text.len() - 1], 1 << 10),
        Some(b'M' | b'm') => (&text[..text.len() - 1], 1 << 20),
        Some(b'G' | b'g') => (&text[..text.len() - 1], 1 << 30),
        Some(b'T' | b't') => (&text[..text.len() - 1], 1 << 40),
        _ => (text, 1),
    };
    text.parse::<u64>()?
        .checked_mul(factor)
        .ok_or_else(|| "size overflow".into())
}

pub fn error(error: namespace::FsError) -> Box<dyn std::error::Error> {
    format!("SPFS: {error:?}").into()
}

/// Write into a fresh temporary file, then link to the requested name without
/// replacing anything. A failed format, migration or check never publishes it.
pub fn publish(out: &Path, bytes: u64, write: impl FnOnce(Image) -> Result<()>) -> Result<()> {
    let parent = out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let suffix = u128::from_le_bytes(uuid()?);
    let temp = parent.join(format!(".spfs-{suffix:032x}.tmp"));
    let image = Image::create(&temp, bytes)?;
    let result = (|| {
        write(image)?;
        let (inodes, pages) = namespace::Fs::open(Image::open(&temp)?, false)
            .map_err(error)?
            .check()
            .map_err(error)?;
        std::fs::hard_link(&temp, out)?;
        File::open(parent)?.sync_all()?;
        println!(
            "{}: checked {inodes} inodes and {pages} data pages",
            out.display()
        );
        Ok(())
    })();
    let cleanup = std::fs::remove_file(&temp);
    result.and_then(|()| Ok(cleanup?))
}
