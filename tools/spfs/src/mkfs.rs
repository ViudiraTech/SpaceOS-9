use spfs_tools::{Result, error, namespace, now, publish, size, uuid};
use std::path::Path;

fn run() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.len() != 2 {
        return Err("usage: mkfs.spfs NEW_IMAGE SIZE (e.g. 1G)".into());
    }
    let bytes = size(args[1].to_str().ok_or("invalid size")?)?;
    publish(Path::new(&args[0]), bytes, |image| {
        namespace::format(image, uuid()?, now()?)
            .map_err(error)?
            .checkpoint()
            .map_err(error)
    })
}

fn main() {
    if let Err(err) = run() {
        eprintln!("mkfs.spfs: {err}");
        std::process::exit(1);
    }
}
