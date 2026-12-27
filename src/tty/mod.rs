/*
 *
 *       src/tty/mod.rs
 *       Terminal subsystem public interfaces
 *
 *       2026/9/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Kernel terminal devices and console routing.

pub mod bootlog;
mod console;
mod fbcon;
pub(crate) use fbcon::splash::{PanelImage, panel_image, panel_version};
mod line;
pub mod pty;
pub mod vt;

pub use console::{
    DIRTY as GRAPHICS_DIRTY, TtyDevice, end_splash, init, input_generation, install_gpu_console,
    log_overlay, poll_serial, read, readable, receive, release_session, repaint, scrollback,
    session_info, set_log_overlay, set_splash_mode, set_termios, splash_mode, start_splash, status,
    switch_to, termios, write, write_boot_console, write_kernel,
};
pub use fbcon::splash::{
    Step as BootStep, begin as boot_step_begin, done as boot_step_done, fail as boot_step_fail,
};
pub use line::{InputEvent, LineDiscipline, ReadError, Termios};

use crate::{signal, vfs::VfsError};

pub(crate) fn check_background(
    reading: bool,
    ignored: bool,
    orphaned: impl FnOnce() -> bool,
) -> Result<(), VfsError> {
    if ignored {
        return if reading {
            Err(VfsError::IoError)
        } else {
            Ok(())
        };
    }
    if orphaned() {
        return Err(VfsError::IoError);
    }
    Err(VfsError::RestartSys)
}

/// Check job control without holding a terminal lock across signal delivery.
pub(crate) fn tty_check_change(
    (sid, foreground): (u64, u64),
    reading: bool,
) -> Result<(), VfsError> {
    let Some(task) = crate::sched::current() else {
        return Ok(());
    };
    let stats = task.stats();
    if sid == 0 || stats.sid != sid || foreground == 0 || foreground == stats.pgid {
        return Ok(());
    }
    let sig = if reading {
        signal::SIGTTIN
    } else {
        signal::SIGTTOU
    };
    let result = check_background(reading, signal::signal_ignored(&task, sig), || {
        signal::pgrp_orphaned(stats.pgid, sid)
    });
    if matches!(result, Err(VfsError::RestartSys)) {
        signal::send_to_pgrp(stats.pgid, sig);
    }
    result
}

pub(crate) fn tiocspgrp(job: (u64, u64), arg: u64) -> Result<u64, VfsError> {
    tty_check_change(job, false).map_err(|e| match e {
        VfsError::IoError => VfsError::NotATty,
        _ => e,
    })?;
    let group = u64::try_from(crate::user::uaccess::read_value::<i32>(arg)?)
        .map_err(|_| VfsError::InvalidArgument)?;
    if job.0 == 0 || crate::sched::current().is_none_or(|task| task.stats().sid != job.0) {
        return Err(VfsError::NotATty);
    }
    let group = crate::sched::ns::current_ns_proxy()
        .pid
        .vpid_to_global(group)
        .ok_or(VfsError::NoSuchProcess)?;
    let tasks = crate::sched::tasks();
    let owner = tasks
        .iter()
        .map(|t| t.stats())
        .find(|s| s.user && s.pgid == group)
        .or_else(|| {
            tasks
                .iter()
                .map(|t| t.stats())
                .find(|s| s.user && s.ltid == group)
        })
        .ok_or(VfsError::NoSuchProcess)?;
    if owner.sid != job.0 {
        return Err(VfsError::NotPermitted);
    }
    Ok(group)
}

pub(crate) fn stat(sid: u64) -> (i32, i32) {
    session_info(sid)
        .or_else(|| pty::session_info(sid))
        .map_or((0, -1), |(dev, group)| (dev as i32, group as i32))
}
