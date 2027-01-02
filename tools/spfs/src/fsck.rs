use spfs_tools::{Image, Result, error, namespace::Fs};
use std::path::Path;

fn run() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.len() != 1 {
        return Err("usage: fsck.spfs IMAGE_OR_DEVICE (read-only)".into());
    }
    let image = Image::open(Path::new(&args[0]))?;
    let fs = Fs::open(image, false).map_err(error)?;
    let (inodes, pages) = fs.check().map_err(error)?;
    println!(
        "SPFS consistent: {inodes} inodes, {pages} data pages, {} free blocks",
        fs.free_blocks().map_err(error)?
    );
    Ok(())
}

fn main() {
    if let Err(err) = run() {
        eprintln!("fsck.spfs: {err}");
        std::process::exit(4);
    }
}
