/*
 *
 *       src/user/exec.rs
 *       Script (#!) interpreter resolution for execve and init
 *
 *       2026/11/11 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 */

//! Linux-compatible shebang handling.  A script is replaced by its
//! interpreter, and argv becomes:
//!
//! `[interpreter, optional-argument?, script-path, original argv[1..]]`
//!
//! Interpreters may themselves be scripts, up to four levels as Linux does
//! with `BINPRM_MAX_RECURSION`.

use alloc::{string::String, sync::Arc, vec::Vec};

use crate::vfs::{self, VfsError};

const MAX_SHEBANG_DEPTH: u32 = 4;
/// Linux `BINPRM_BUF_SIZE`.
const MAX_SHEBANG_LINE: usize = 256;

/// A file that is about to run, and cannot be written to until `busy` is gone.
pub struct Program {
    pub inode: Arc<dyn vfs::Inode>,
    pub meta: vfs::Stat,
    /// Resolved absolute path.
    pub path: String,
    pub busy: Arc<vfs::DenyWrite>,
    /// Closing it is reported to inotify watchers.
    _file: Arc<vfs::OpenFile>,
}

impl Program {
    /// Linux `do_open_execat`.
    pub fn open(path: &str) -> Result<Self, VfsError> {
        Self::from_file(vfs::open_exec(path)?)
    }

    pub(crate) fn from_file(file: Arc<vfs::OpenFile>) -> Result<Self, VfsError> {
        let busy = Arc::new(vfs::DenyWrite::new(&file.inode)?);
        Ok(Self {
            inode: file.inode.clone(),
            meta: file.inode.metadata()?,
            path: file.abs_path.clone(),
            busy,
            _file: file,
        })
    }

    /// Read until `buffer` is full or the file ends.
    pub fn read(&self, offset: u64, buffer: &mut [u8]) -> Result<usize, VfsError> {
        let mut filled = 0;
        while filled < buffer.len() {
            match self
                .inode
                .read_at(offset + filled as u64, &mut buffer[filled..])?
            {
                0 => break,
                count => filled += count,
            }
        }
        Ok(filled)
    }
}

pub struct ResolvedExec {
    /// The ELF image that actually runs: the final interpreter for scripts.
    /// Setuid/setgid bits and mount flags are taken from this file.
    pub program: Program,
    pub argv: Vec<Vec<u8>>,
}

fn shebang_fields(data: &[u8]) -> Option<(&[u8], Option<&[u8]>)> {
    if data.len() < 2 || data[0] != b'#' || data[1] != b'!' {
        return None;
    }
    let limit = data.len().min(MAX_SHEBANG_LINE);
    let mut end = 2;
    while end < limit && data[end] != b'\n' {
        end += 1;
    }
    let mut line = &data[2..end];
    while line.last() == Some(&b'\r') {
        line = &line[..line.len() - 1];
    }
    let mut index = 0;
    while index < line.len() && matches!(line[index], b' ' | b'\t') {
        index += 1;
    }
    let start = index;
    while index < line.len() && !matches!(line[index], b' ' | b'\t') {
        index += 1;
    }
    if index == start {
        return None;
    }
    let interpreter = &line[start..index];
    while index < line.len() && matches!(line[index], b' ' | b'\t') {
        index += 1;
    }
    let mut argument_end = line.len();
    while argument_end > index && matches!(line[argument_end - 1], b' ' | b'\t') {
        argument_end -= 1;
    }
    let argument = if argument_end > index {
        Some(&line[index..argument_end])
    } else {
        None
    };
    Some((interpreter, argument))
}

pub(crate) fn resolve_program(
    program: Program,
    path: &str,
    argv: Vec<Vec<u8>>,
    inaccessible: bool,
) -> Result<ResolvedExec, VfsError> {
    resolve_inner(program, path, argv, inaccessible, MAX_SHEBANG_DEPTH)
}

fn resolve_inner(
    program: Program,
    path: &str,
    argv: Vec<Vec<u8>>,
    inaccessible: bool,
    depth: u32,
) -> Result<ResolvedExec, VfsError> {
    let mut start = [0; MAX_SHEBANG_LINE];
    let length = program.read(0, &mut start)?;
    let Some((interpreter, argument)) = shebang_fields(&start[..length]) else {
        return Ok(ResolvedExec { program, argv });
    };
    if inaccessible {
        // A script interpreter must be able to reopen /dev/fd/N after exec.
        return Err(VfsError::NotFound);
    }
    if depth == 0 {
        return Err(VfsError::ExecFormat);
    }
    let mut next_argv = Vec::with_capacity(argv.len() + 2);
    next_argv.push(interpreter.to_vec());
    if let Some(argument) = argument {
        next_argv.push(argument.to_vec());
    }
    next_argv.push(path.as_bytes().to_vec());
    next_argv.extend(argv.into_iter().skip(1));
    let interpreter = core::str::from_utf8(interpreter).map_err(|_| VfsError::InvalidArgument)?;
    resolve_inner(
        Program::open(interpreter)?,
        interpreter,
        next_argv,
        false,
        depth - 1,
    )
}

/// Resolve `path` to the ELF image that actually runs.  `argv[0]` is replaced
/// by the interpreter for scripts, exactly as Linux does.
pub fn resolve(path: &str, argv: &[String]) -> Result<ResolvedExec, VfsError> {
    let fallback;
    let argv = if argv.is_empty() {
        fallback = [String::from(path)];
        &fallback[..]
    } else {
        argv
    };
    let argv = argv.iter().map(|arg| arg.as_bytes().to_vec()).collect();
    resolve_program(Program::open(path)?, path, argv, false)
}
