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
mod line;
pub mod pty;
pub mod vt;

pub use console::{
    DIRTY as GRAPHICS_DIRTY, TtyDevice, assign_session, controlling_session, foreground_pgrp, init,
    install_gpu_console, poll_serial, read, readable, receive, release_session, repaint,
    end_splash, scrollback, set_foreground_pgrp, set_splash_mode, set_termios, splash_mode,
    start_splash, status, switch_to, termios, write, write_boot_console, write_kernel,
};
pub use fbcon::splash::{Step as BootStep, begin as boot_step_begin, done as boot_step_done, fail as boot_step_fail};
pub use line::{InputEvent, LineDiscipline, ReadError, Termios};
