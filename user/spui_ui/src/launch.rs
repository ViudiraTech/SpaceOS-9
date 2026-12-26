/*
 *
 *       user/spui_ui/src/launch.rs
 *       Locate and start other programs
 *
 *       2026/12/25 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Applications start one another as separate programs, by name. Nothing here
//! knows which applications exist.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Start `program` with `args` and return without waiting for it.
pub fn open<S: AsRef<OsStr>>(program: &str, args: &[S]) -> io::Result<()> {
    let path = resolve_binary(program)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("{program} 未安装")))?;
    Command::new(path).args(args).spawn().map(drop)
}

pub fn resolve_binary(program: &str) -> Option<PathBuf> {
    let trimmed = program.trim();
    if trimmed.is_empty() {
        return None;
    }
    let candidate = Path::new(trimmed);
    if candidate.is_absolute() || trimmed.contains('/') {
        if is_executable_file(candidate) {
            return Some(candidate.to_path_buf());
        }
        if candidate.is_absolute() {
            if let Ok(root) = std::env::var("SPUI_SYSROOT") {
                let rt = root.trim();
                if !rt.is_empty() {
                    let mapped =
                        Path::new(rt.trim_end_matches('/')).join(trimmed.trim_start_matches('/'));
                    if is_executable_file(&mapped) {
                        return Some(mapped);
                    }
                }
            }
        }
        return None;
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join(trimmed);
            if is_executable_file(&sibling) {
                return Some(sibling);
            }
        }
    }
    for dir in ["/usr/bin", "/bin", "/usr/local/bin"] {
        let p = Path::new(dir).join(trimmed);
        if is_executable_file(&p) {
            return Some(p);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}
