/*
 *
 *       src/tty/console/mod.rs
 *       Kernel console selection and device ownership
 *
 *       2026/9/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Kernel console selection and synchronized output routing.

mod device;

pub use device::{
    TtyDevice, input_generation, poll_serial, read, readable, receive, set_termios, termios, write,
};

use super::{
    fbcon::{FbConsole, VT_COUNT},
    line::LineDiscipline,
};
use crate::{arch, boot, sync::SpinLock};

pub static DIRTY: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static CONSOLE: SpinLock<State> = SpinLock::new(State::new());

struct State {
    initialized: bool,
    serial: bool,
    framebuffer: Option<FbConsole>,
    framebuffer_owner: Option<alloc::sync::Arc<dyn crate::vfs::Inode>>,
    active_vt: usize,
    invalid_argument: bool,
    framebuffer_unavailable: bool,
    serial_line: LineDiscipline,
    virtual_lines: [LineDiscipline; VT_COUNT],
    jobs: [(u64, u64); VT_COUNT + 1],
}

impl State {
    const fn new() -> Self {
        Self {
            initialized: false,
            serial: false,
            framebuffer: None,
            framebuffer_owner: None,
            active_vt: 1,
            invalid_argument: false,
            framebuffer_unavailable: false,
            serial_line: LineDiscipline::new(),
            virtual_lines: [const { LineDiscipline::new() }; VT_COUNT],
            jobs: [(0, 0); VT_COUNT + 1],
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ConsoleStatus {
    pub serial: bool,
    pub framebuffer: bool,
    pub active_vt: usize,
    pub invalid_argument: bool,
    pub framebuffer_unavailable: bool,
    pub columns: usize,
    pub rows: usize,
}

pub fn init() {
    let mut serial = false;
    let mut vt = None;
    let mut found = false;
    let mut invalid = false;
    for word in boot::cmdline().split_ascii_whitespace() {
        let Some(value) = word.strip_prefix("console=") else {
            continue;
        };
        found = true;
        match value {
            "ttyS0" => serial = true,
            "tty0" => vt = Some(1),
            _ => {
                if let Some(number) = value
                    .strip_prefix("tty")
                    .and_then(|n| n.parse::<usize>().ok())
                {
                    if (1..=VT_COUNT).contains(&number) {
                        vt = Some(number);
                    } else {
                        invalid = true;
                    }
                } else {
                    invalid = true;
                }
            }
        }
    }
    if !found || (vt.is_none() && !serial) {
        serial = true;
    }

    // `splash` (the parameter distributions pass for a graphical boot)
    // replaces the scrolling text with the boot splash and its log panel.
    // Enable it before the framebuffer console exists: its first redraw then
    // paints the whole splash (logo included) instead of the text console.
    // The framebuffer may still be missing here: a GPU driver installs its
    // console later (`install_gpu_console`) and then paints the splash.
    if vt.is_some()
        && boot::cmdline()
            .split_ascii_whitespace()
            .any(|w| w == "splash")
    {
        super::fbcon::splash::enable();
    }
    // A kernel panic goes to the screen even if the console does not.
    if let Some(framebuffer) = boot::framebuffer() {
        crate::panic::screen::use_boot_framebuffer(framebuffer);
    }
    // Allocate terminal buffers before taking the console lock. Nothing in
    // the allocator may call printk while a terminal lock is held.
    let framebuffer = vt
        .and_then(|_| boot::framebuffer())
        .and_then(|framebuffer| FbConsole::new(framebuffer).ok());
    let unavailable = vt.is_some() && framebuffer.is_none();
    if unavailable {
        serial = true;
    }
    let mut state = CONSOLE.lock();
    assert!(!state.initialized, "TTY initialized twice");
    state.initialized = true;
    state.serial = serial;
    state.active_vt = vt.unwrap_or(1);
    state.invalid_argument = invalid;
    state.framebuffer_unavailable = unavailable;
    state.framebuffer = framebuffer;
    let active = state.active_vt;
    if let Some(framebuffer) = state.framebuffer.as_mut() {
        framebuffer.switch_to(active);
    }
}

impl TtyDevice {
    fn index(self, state: &State) -> usize {
        match self {
            Self::Serial0 => 0,
            Self::Foreground => state.active_vt,
            Self::Virtual(n) => n,
        }
    }
    pub fn job(self) -> (u64, u64) {
        let state = CONSOLE.lock();
        state
            .jobs
            .get(self.index(&state))
            .copied()
            .unwrap_or_default()
    }
    pub fn assign(self, sid: u64, group: u64, steal: bool) -> bool {
        let mut state = CONSOLE.lock();
        let i = self.index(&state);
        if sid == 0
            || state
                .jobs
                .iter()
                .enumerate()
                .any(|(other, j)| other != i && j.0 == sid)
        {
            return false;
        }
        let Some(job) = state.jobs.get_mut(i) else {
            return false;
        };
        if job.0 == sid {
            return true;
        }
        if job.0 != 0 && !steal {
            return false;
        }
        *job = (sid, group);
        true
    }
    pub fn set_group(self, sid: u64, group: u64) -> bool {
        let mut state = CONSOLE.lock();
        let i = self.index(&state);
        let Some(job) = state.jobs.get_mut(i) else {
            return false;
        };
        if sid == 0 || job.0 != sid {
            return false;
        }
        job.1 = group;
        true
    }
    pub fn input_key(self) -> *const u8 {
        static KEYS: [u8; VT_COUNT + 2] = [0; VT_COUNT + 2];
        &KEYS[match self {
            Self::Serial0 => 0,
            Self::Foreground => VT_COUNT + 1,
            Self::Virtual(n) => n.min(VT_COUNT),
        }]
    }
    pub fn flush(self) {
        let mut state = CONSOLE.lock();
        match self.index(&state) {
            0 => state.serial_line.flush(),
            n if n <= VT_COUNT => state.virtual_lines[n - 1].flush(),
            _ => {}
        }
    }
}

pub fn session_info(sid: u64) -> Option<(u64, u64)> {
    if sid == 0 {
        return None;
    }
    CONSOLE
        .lock()
        .jobs
        .iter()
        .enumerate()
        .find(|(_, job)| job.0 == sid)
        .map(|(i, job)| {
            (
                crate::vfs::abi::makedev(4, if i == 0 { 64 } else { i as u64 }),
                job.1,
            )
        })
}

pub fn release_session(sid: u64) {
    for job in &mut CONSOLE.lock().jobs {
        if job.0 == sid {
            *job = (0, 0)
        }
    }
}

pub fn status() -> ConsoleStatus {
    let state = CONSOLE.lock();
    let (columns, rows) = state
        .framebuffer
        .as_ref()
        .map_or((0, 0), FbConsole::dimensions);
    ConsoleStatus {
        serial: state.serial,
        framebuffer: state.framebuffer.is_some(),
        active_vt: state.active_vt,
        invalid_argument: state.invalid_argument,
        framebuffer_unavailable: state.framebuffer_unavailable,
        columns,
        rows,
    }
}

/// Console writes serialize each complete log record with terminal output.
/// Serial and framebuffer are never written under the printk ring lock.
pub fn write_boot_console(bytes: &[u8]) {
    super::bootlog::record(bytes);
    write_kernel(bytes);
}

pub fn write_kernel(bytes: &[u8]) {
    DIRTY.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    let mut state = CONSOLE.lock();
    if !state.initialized || state.serial {
        write_serial(bytes);
    }
    let active = state.active_vt;
    if let Some(framebuffer) = state.framebuffer.as_mut() {
        framebuffer.write(active, bytes);
    }
}

pub fn switch_to(tty_number: usize) -> bool {
    DIRTY.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    let mut state = CONSOLE.lock();
    if state
        .framebuffer
        .as_mut()
        .is_some_and(|fb| fb.switch_to(tty_number))
    {
        state.active_vt = tty_number;
        true
    } else {
        false
    }
}

/// Redraw a VT after a display server gave the screen back.
pub fn repaint(tty_number: usize) -> bool {
    DIRTY.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    CONSOLE
        .lock()
        .framebuffer
        .as_mut()
        .is_some_and(|fb| fb.switch_to(tty_number))
}

pub fn scrollback(tty_number: usize, delta: isize) -> bool {
    DIRTY.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    CONSOLE
        .lock()
        .framebuffer
        .as_mut()
        .is_some_and(|fb| fb.scrollback(tty_number, delta))
}

static SPLASH_THREAD: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Animate the splash while it shows. At boot it ends when a display server
/// takes the screen; a shutdown splash waits for the display server to exit
/// and then takes the screen back. Call once the scheduler runs.
pub fn start_splash() {
    use super::fbcon::splash;
    use core::sync::atomic::Ordering;
    if !splash::active() || SPLASH_THREAD.swap(true, Ordering::AcqRel) {
        return;
    }
    let result = crate::sched::spawn(
        || loop {
            let mut graphics = false;
            while splash::active() {
                if super::vt::graphics_active() {
                    if splash::mode() == splash::Mode::Boot {
                        // The display server owns the scanout: leave it alone.
                        splash::finish();
                        break;
                    }
                    graphics = true;
                } else if let Some(framebuffer) = CONSOLE.lock().framebuffer.as_mut() {
                    if graphics {
                        // The display server just left: repaint everything.
                        framebuffer.redraw_splash();
                        graphics = false;
                    } else {
                        framebuffer.splash_frame();
                    }
                }
                DIRTY.fetch_add(1, Ordering::Release);
                crate::sched::sleep_micros(splash::FRAME_MICROS);
            }
            SPLASH_THREAD.store(false, Ordering::Release);
            // A shutdown splash may have begun while this loop was ending.
            if !splash::active() || SPLASH_THREAD.swap(true, Ordering::AcqRel) {
                break;
            }
        },
        0,
    );
    if result.is_err() {
        SPLASH_THREAD.store(false, Ordering::Release);
        // Without the animation, fall back to the text console at once.
        end_splash();
    }
}

/// `/sys/kernel/splash`: the splash mode, or "off".
pub fn splash_mode() -> &'static str {
    if super::fbcon::splash::active() {
        super::fbcon::splash::mode().name()
    } else {
        "off"
    }
}

/// Written to `/sys/kernel/splash` by the shutdown transaction: show the
/// power-off, reboot or halt splash; "off" returns to the text console.
pub fn set_splash_mode(word: &str) -> Result<(), crate::vfs::VfsError> {
    use super::fbcon::splash;
    if word == "off" {
        end_splash();
        return Ok(());
    }
    let mode = splash::Mode::parse(word).ok_or(crate::vfs::VfsError::InvalidArgument)?;
    splash::begin_shutdown(mode);
    if !super::vt::graphics_active()
        && let Some(framebuffer) = CONSOLE.lock().framebuffer.as_mut()
    {
        framebuffer.redraw_splash();
    }
    DIRTY.fetch_add(1, core::sync::atomic::Ordering::Release);
    start_splash();
    Ok(())
}

/// `/sys/kernel/log_overlay`: whether the log panel is shown outside the
/// splash ("1" or "0").
pub fn log_overlay() -> bool {
    super::fbcon::splash::overlay_enabled()
}

/// Switch the log overlay from userspace ("1"/"on" or "0"/"off").
pub fn set_log_overlay(word: &str) -> Result<(), crate::vfs::VfsError> {
    let enabled = match word {
        "1" | "on" | "yes" => true,
        "0" | "off" | "no" => false,
        _ => return Err(crate::vfs::VfsError::InvalidArgument),
    };
    if super::fbcon::splash::set_overlay(enabled)
        && let Some(framebuffer) = CONSOLE.lock().framebuffer.as_mut()
    {
        framebuffer.overlay_changed();
    }
    DIRTY.fetch_add(1, core::sync::atomic::Ordering::Release);
    Ok(())
}

/// Show the text console instead of the splash (a VT is being read from).
pub fn end_splash() {
    if !super::fbcon::splash::active() {
        return;
    }
    DIRTY.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    let mut state = CONSOLE.lock();
    match state.framebuffer.as_mut() {
        Some(framebuffer) => framebuffer.end_splash(),
        None => {
            super::fbcon::splash::finish();
        }
    }
}

fn write_serial(bytes: &[u8]) {
    for &byte in bytes {
        if byte == b'\n' {
            arch::serial_write(b'\r');
        }
        arch::serial_write(byte);
    }
}

/// # Safety
/// `owner` must retain the contiguous virtual buffer until its final reference is dropped.
pub unsafe fn install_gpu_console(
    address: usize,
    width: u32,
    height: u32,
    owner: alloc::sync::Arc<dyn crate::vfs::Inode>,
) -> Result<(), super::fbcon::FbError> {
    let framebuffer = unsafe { FbConsole::linear(address, width, height)? };
    let (old, old_owner) = {
        let mut state = CONSOLE.lock();
        state.framebuffer_unavailable = false;
        (
            state.framebuffer.replace(framebuffer),
            state.framebuffer_owner.replace(owner),
        )
    };
    drop(old);
    drop(old_owner);
    DIRTY.fetch_add(1, core::sync::atomic::Ordering::Release);
    Ok(())
}
