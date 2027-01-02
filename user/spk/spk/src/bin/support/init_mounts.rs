use std::io;

pub fn setup() -> io::Result<()> {
    if std::process::id() != 1 {
        return Ok(());
    }
    use std::os::unix::fs::MetadataExt;
    let dev = std::fs::metadata("/dev")?.dev();
    for (fs, path) in [
        (c"devtmpfs", c"/dev"),
        (c"proc", c"/proc"),
        (c"sysfs", c"/sys"),
    ] {
        let flags = if path == c"/dev" {
            if std::fs::metadata("/")?.dev() != dev {
                continue;
            }
            libc::MS_NOSUID
        } else {
            libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC
        };
        // SAFETY: all strings are static and NUL terminated.
        let result = unsafe {
            libc::mount(
                fs.as_ptr(),
                path.as_ptr(),
                fs.as_ptr(),
                flags,
                std::ptr::null(),
            )
        };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}
