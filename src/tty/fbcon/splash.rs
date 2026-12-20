/*
 *
 *       src/tty/fbcon/splash.rs
 *       Boot splash: SpaceOS-9 logo, animated status text and a log panel
 *
 *       2026/12/18 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Graphical boot, enabled by the `splash` kernel parameter (the word Linux
//! distributions pass for Plymouth). The screen shows the SpaceOS-9 logo and
//! wordmark on a dark background, with the kernel release in small type under
//! them and a softly sweeping "Starting..." line below, and a bordered panel
//! in the lower right corner that follows the console output (kernel messages
//! and systemd's status lines) in the HariboteOS hankaku 8x16 font, keeping
//! the SGR colors of the text (systemd's green "OK", yellow warnings, red
//! "FAILED").
//!
//! In the upper left corner a grid of colored cells follows the boot steps
//! (a cell is dim while pending, half bright once started, full when done
//! and red when the step failed), with a progress bar across the screen
//! under it. The first two rows are kernel initialization, the third row the
//! standard systemd targets as their "Reached target" lines arrive.
//!
//! The same screen returns for shutdown: a systemd unit of the power-off or
//! reboot transaction writes the mode to `/sys/kernel/splash`, and the log
//! panel then follows the shutdown messages (the boot grid is not shown).
//!
//! The virtual terminals keep receiving every byte, so ending the splash
//! shows the complete text console. It ends when a display server takes the
//! screen (nothing is repainted then), or when a task reads from a virtual
//! terminal (a getty or an emergency shell wants the keyboard and the text).

use super::{
    FbConsole,
    sgr::{Foreground, Params},
};
use crate::sync::SpinLock;
use alloc::{collections::VecDeque, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};

const HANKAKU: &[u8; 256 * 16] = include_bytes!("assets/hankaku.bin");
/// SpaceOS-9 mark from `docs/SpaceOS9.png` (tools/build_console_font.py):
/// width, height, the source background RGB, then RGB888 rows.
const OS_LOGO: &[u8] = include_bytes!("assets/splash_os_logo.rgb");
const OS_WORD: &[u8; 232 * 40] = include_bytes!("assets/splash_os_word.a8");
const MARK_WIDTH: usize = OS_LOGO[0] as usize;
const MARK_SIZE: usize = OS_LOGO[1] as usize;
const WORD_WIDTH: usize = 232;
const WORD_HEIGHT: usize = 40;
const GAP: usize = 24;
const LOGO_WIDTH: usize = MARK_WIDTH + GAP + WORD_WIDTH;

const BACKGROUND: u32 = 0x0d1324;
const WORD_COLOR: u32 = 0xf0f5fa;
const VERSION_COLOR: u32 = 0x7f8ea3;

const CHAR_WIDTH: usize = 8;
const CHAR_HEIGHT: usize = 16;
/// One animation frame every 1/30 s; the highlight crosses in 1.6 s.
pub const FRAME_MICROS: u64 = 33_333;
const CYCLE_MICROS: u64 = 1_600_000;

const PANEL_MARGIN: usize = 8;
const PANEL_PADDING: usize = 6;
const PANEL_COLUMNS: usize = 48;
const PANEL_ROWS: usize = 10;
const PANEL_BACKGROUND: u32 = 0x121822;
const PANEL_BORDER: u32 = 0x66bbd4;
const PANEL_TEXT: u32 = 0xe8f4fa;
const LOG_BYTES: usize = 2048;
/// Panel colors for SGR 30-37 and 90-97, readable on `PANEL_BACKGROUND`.
const PANEL_PALETTE: super::sgr::Palette = [
    0x5c6370, 0xe5534b, 0x57c26a, 0xe0b341, 0x4c9aff, 0xc678dd, 0x56b6c2, 0xd8dee9, 0x7f8ea3,
    0xff6b62, 0x7ee787, 0xf2cc60, 0x79b8ff, 0xd2a8ff, 0x76e3ea, 0xffffff,
];

const GRID_MARGIN: usize = 8;
const GRID_CELL: usize = 14;
const GRID_GAP: usize = 4;
const GRID_COLUMNS: usize = 8;
const GRID_ROWS: usize = STEP_COUNT / GRID_COLUMNS;
const BAR_HEIGHT: usize = 7;
const BAR_TRACK: u32 = 0xe6e6e6;
const BAR_FILL: u32 = 0x00a2e8;
const CELL_PENDING: u32 = 0x232c3e;
const CELL_FAILED: u32 = 0xed1c24;
/// One hue per grid column.
const CELL_COLORS: [u32; GRID_COLUMNS] = [
    0x00a2e8, 0x22b14c, 0xfff200, 0xff7f27, 0xa349a4, 0x3f8fe8, 0x99d9ea, 0xb5e61d,
];

/// Boot steps shown as grid cells, in grid order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Step {
    Console,
    Interrupts,
    Pci,
    Platform,
    Block,
    Vfs,
    Network,
    Modules,
    Sound,
    Display,
    Input,
    Scheduler,
    Cpus,
    Services,
    Init,
    DisplayStart,
    LocalFs,
    SysInit,
    Sockets,
    Basic,
    NetworkTarget,
    MultiUser,
    Graphical,
    Finished,
}
const STEP_COUNT: usize = 24;
const ALL_STEPS: [Step; STEP_COUNT] = [
    Step::Console,
    Step::Interrupts,
    Step::Pci,
    Step::Platform,
    Step::Block,
    Step::Vfs,
    Step::Network,
    Step::Modules,
    Step::Sound,
    Step::Display,
    Step::Input,
    Step::Scheduler,
    Step::Cpus,
    Step::Services,
    Step::Init,
    Step::DisplayStart,
    Step::LocalFs,
    Step::SysInit,
    Step::Sockets,
    Step::Basic,
    Step::NetworkTarget,
    Step::MultiUser,
    Step::Graphical,
    Step::Finished,
];
/// Kernel steps fill the first part of the progress bar, systemd the rest.
const KERNEL_STEPS: usize = Step::LocalFs as usize;
const KERNEL_SHARE: usize = 40;

const PENDING: u8 = 0;
const STARTED: u8 = 1;
const DONE: u8 = 2;
const FAILED: u8 = 3;
static STEPS: [AtomicU8; STEP_COUNT] = [const { AtomicU8::new(PENDING) }; STEP_COUNT];
static STEP_GENERATION: AtomicU64 = AtomicU64::new(1);

fn set_step(step: Step, state: u8) {
    let slot = &STEPS[step as usize];
    let mut current = slot.load(Ordering::Acquire);
    // A failure stays visible, and nothing moves a step backwards.
    while current != FAILED && (state == FAILED || state > current) {
        match slot.compare_exchange(current, state, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => {
                STEP_GENERATION.fetch_add(1, Ordering::Release);
                return;
            }
            Err(seen) => current = seen,
        }
    }
}

/// A boot step began (its cell turns half bright).
pub fn begin(step: Step) {
    set_step(step, STARTED);
}

/// A boot step completed.
pub fn done(step: Step) {
    set_step(step, DONE);
}

/// A boot step failed (its cell turns red).
pub fn fail(step: Step) {
    set_step(step, FAILED);
}

/// Progress in percent: kernel steps share the first `KERNEL_SHARE`. A target
/// nothing pulled in is never reached, so "Startup finished" completes it.
fn progress() -> usize {
    if STEPS[Step::Finished as usize].load(Ordering::Acquire) == DONE {
        return 100;
    }
    let finished = |range: core::ops::Range<usize>| {
        STEPS[range]
            .iter()
            .filter(|s| matches!(s.load(Ordering::Acquire), DONE | FAILED))
            .count()
    };
    finished(0..KERNEL_STEPS) * KERNEL_SHARE / KERNEL_STEPS
        + finished(KERNEL_STEPS..STEP_COUNT) * (100 - KERNEL_SHARE) / (STEP_COUNT - KERNEL_STEPS)
}

/// systemd's status line for a target this grid follows.
fn systemd_step(line: &[u8]) -> Option<Step> {
    const TARGETS: [(&[u8], Step); 7] = [
        (b"Reached target Local File Systems.", Step::LocalFs),
        (b"Reached target System Initialization.", Step::SysInit),
        (b"Reached target Socket Units.", Step::Sockets),
        (b"Reached target Basic System.", Step::Basic),
        (b"Reached target Network.", Step::NetworkTarget),
        (b"Reached target Multi-User System.", Step::MultiUser),
        (b"Reached target Graphical Interface.", Step::Graphical),
    ];
    if line.windows(17).any(|w| w == b"Startup finished ") {
        return Some(Step::Finished);
    }
    TARGETS
        .iter()
        .find(|(text, _)| line.windows(text.len()).any(|w| w == *text))
        .map(|&(_, step)| step)
}

/// Follow one complete console line: targets reached and failed units.
fn follow_line(line: &[u8]) {
    if let Some(step) = systemd_step(line) {
        done(step);
    } else if line.windows(8).any(|w| w == b"[FAILED]") {
        // Mark the systemd step the failure happened under.
        if let Some(index) =
            (KERNEL_STEPS..STEP_COUNT).find(|&i| STEPS[i].load(Ordering::Acquire) == PENDING)
        {
            set_step(ALL_STEPS[index], FAILED);
        }
    }
}

/// What the splash announces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Mode {
    Boot,
    PowerOff,
    Reboot,
    Halt,
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Mode::Boot => "boot",
            Mode::PowerOff => "poweroff",
            Mode::Reboot => "reboot",
            Mode::Halt => "halt",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        Some(match word {
            "poweroff" => Mode::PowerOff,
            "reboot" => Mode::Reboot,
            "halt" => Mode::Halt,
            _ => return None,
        })
    }

    fn text(self) -> &'static [u8] {
        match self {
            Mode::Boot => b"Starting...",
            Mode::PowerOff => b"Shutting down...",
            Mode::Reboot => b"Restarting...",
            Mode::Halt => b"Halting...",
        }
    }
}

static MODE: AtomicU8 = AtomicU8::new(Mode::Boot as u8);

pub fn mode() -> Mode {
    match MODE.load(Ordering::Acquire) {
        1 => Mode::PowerOff,
        2 => Mode::Reboot,
        3 => Mode::Halt,
        _ => Mode::Boot,
    }
}

/// Show the splash again for a shutdown: the panel starts with an empty log.
pub fn begin_shutdown(mode: Mode) {
    {
        let mut log = LOG.lock();
        log.bytes.clear();
        log.parse = Parse::Text;
        log.foreground = Foreground::DEFAULT;
        log.line_len = 0;
        log.generation = log.generation.wrapping_add(1);
    }
    MODE.store(mode as u8, Ordering::Release);
    STARTED_AT.store(crate::time::uptime_micros(), Ordering::Relaxed);
    ACTIVE.store(true, Ordering::Release);
}

static ACTIVE: AtomicBool = AtomicBool::new(false);
static STARTED_AT: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy)]
enum Parse {
    Text,
    Esc,
    Csi(Params),
    /// A CSI with private or intermediate bytes: skipped to its final byte.
    IgnoreCsi,
    String(bool),
}

const LINE_BYTES: usize = 160;

/// Tail of the console output shown in the panel: each kept byte with the
/// foreground color it was written in.
struct Log {
    bytes: VecDeque<(u8, u32)>,
    parse: Parse,
    foreground: Foreground,
    generation: u64,
    /// The line being received, for following systemd's status lines.
    line: [u8; LINE_BYTES],
    line_len: usize,
}

static LOG: SpinLock<Log> = SpinLock::new(Log {
    bytes: VecDeque::new(),
    parse: Parse::Text,
    foreground: Foreground::DEFAULT,
    generation: 0,
    line: [0; LINE_BYTES],
    line_len: 0,
});

/// The same kernel panel follows the VT onto DRM scanout. Userspace can
/// toggle visibility through `/sys/kernel/log_overlay`.
static OVERLAY: AtomicU8 = AtomicU8::new(OVERLAY_UNSET);
const OVERLAY_UNSET: u8 = 2;

pub fn overlay_enabled() -> bool {
    match OVERLAY.load(Ordering::Acquire) {
        OVERLAY_UNSET => {
            let enabled = !crate::boot::cmdline()
                .split_ascii_whitespace()
                .any(|word| matches!(word, "log_overlay=0" | "log_overlay=off"));
            let _ = OVERLAY.compare_exchange(
                OVERLAY_UNSET,
                u8::from(enabled),
                Ordering::AcqRel,
                Ordering::Acquire,
            );
            OVERLAY.load(Ordering::Acquire) == 1
        }
        value => value == 1,
    }
}

/// Switch the overlay; returns whether the setting changed.
pub fn set_overlay(enabled: bool) -> bool {
    let previous = overlay_enabled();
    OVERLAY.store(u8::from(enabled), Ordering::Release);
    previous != enabled
}

pub fn enable() {
    STARTED_AT.store(crate::time::uptime_micros(), Ordering::Relaxed);
    ACTIVE.store(true, Ordering::Release);
}

pub fn active() -> bool {
    ACTIVE.load(Ordering::Acquire)
}

/// Stop the splash; returns whether it was showing.
pub fn finish() -> bool {
    ACTIVE.swap(false, Ordering::AcqRel)
}

/// Keep the text the panel can show: SGR sequences set the color of the
/// following text, other escape sequences are dropped, and UTF-8 sequences
/// (outside the hankaku ASCII range) become one '.'.
pub fn record(bytes: &[u8]) {
    let mut log = LOG.lock();
    if log.bytes.capacity() == 0 {
        log.bytes.reserve_exact(LOG_BYTES);
    }
    let mut changed = false;
    for &b in bytes {
        let keep = match log.parse {
            Parse::Text if b == 0x1b => {
                log.parse = Parse::Esc;
                None
            }
            Parse::Text => match b {
                b'\n' | b'\r' | b'\t' | 0x20..=0x7e => Some(b),
                0xc0..=0xff => Some(b'.'),
                _ => None,
            },
            Parse::Esc => {
                log.parse = match b {
                    b'[' => Parse::Csi(Params::new()),
                    b']' | b'P' | b'^' | b'_' => Parse::String(false),
                    _ => Parse::Text,
                };
                None
            }
            Parse::Csi(mut params) => {
                if params.push(b) {
                    log.parse = Parse::Csi(params);
                } else if (0x40..=0x7e).contains(&b) {
                    if b == b'm' {
                        log.foreground.apply(params.values(), &PANEL_PALETTE);
                    }
                    log.parse = Parse::Text;
                } else {
                    log.parse = Parse::IgnoreCsi;
                }
                None
            }
            Parse::IgnoreCsi => {
                if (0x40..=0x7e).contains(&b) {
                    log.parse = Parse::Text;
                }
                None
            }
            Parse::String(esc) => {
                log.parse = if b == 7 || (esc && b == b'\\') {
                    Parse::Text
                } else {
                    Parse::String(b == 0x1b)
                };
                None
            }
        };
        if let Some(b) = keep {
            if b == b'\n' {
                let length = log.line_len;
                follow_line(&log.line[..length]);
                log.line_len = 0;
            } else if b != b'\r' && log.line_len < LINE_BYTES {
                let length = log.line_len;
                log.line[length] = b;
                log.line_len += 1;
            }
            if log.bytes.len() == LOG_BYTES {
                log.bytes.pop_front();
            }
            let color = log.foreground.rgb(PANEL_TEXT, &PANEL_PALETTE);
            log.bytes.push_back((b, color));
            changed = true;
        }
    }
    if changed {
        log.generation = log.generation.wrapping_add(1);
    }
}

/// Brightness of status character `index`: a three-character band with a
/// smoothstep edge travels left to right over a dim base (integer only).
fn shade(index: usize, length: usize, elapsed: u64) -> u32 {
    const RADIUS: i64 = 3 * 256;
    let span = (length as i64 + 6) * 256;
    let center = ((elapsed % CYCLE_MICROS) as i64 * span / CYCLE_MICROS as i64) - RADIUS;
    let distance = (index as i64 * 256 - center).abs();
    let gray = if distance >= RADIUS {
        0x78
    } else {
        let t = (RADIUS - distance) * 256 / RADIUS;
        let fade = t * t * (3 * 256 - 2 * t) / (256 * 256);
        0x78 + (0xe8 - 0x78) * fade / 256
    } as u32;
    (gray << 16) | (gray << 8) | gray
}

pub(crate) struct PanelImage {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u32>,
    pub generation: u64,
}

static PANEL_CACHE: SpinLock<Option<Arc<PanelImage>>> = SpinLock::new(None);

pub(crate) fn panel_version() -> Option<u64> {
    overlay_enabled().then(|| LOG.lock().generation)
}

impl FbConsole {
    fn splash_logo_origin(&self) -> Option<(usize, usize)> {
        (self.width >= LOGO_WIDTH + 32 && self.height >= MARK_SIZE + 160).then(|| {
            (
                (self.width - LOGO_WIDTH) / 2,
                ((self.height - MARK_SIZE) / 2).saturating_sub(8),
            )
        })
    }

    fn splash_text_origin(&self) -> (usize, usize) {
        let x = self.width.saturating_sub(mode().text().len() * CHAR_WIDTH) / 2;
        let y = match self.splash_logo_origin() {
            Some((_, logo_y)) => logo_y + MARK_SIZE + 24,
            None => self.height.saturating_sub(CHAR_HEIGHT) / 2,
        };
        (x, y)
    }

    /// Height of the step grid and progress bar band at the top.
    fn splash_band(&self) -> usize {
        GRID_MARGIN + GRID_ROWS * GRID_CELL + (GRID_ROWS - 1) * GRID_GAP + GRID_MARGIN + BAR_HEIGHT
    }

    fn paint_splash_steps(&mut self) {
        let generation = STEP_GENERATION.load(Ordering::Acquire);
        if generation == self.splash_steps_painted {
            return;
        }
        if self.width < GRID_MARGIN * 2 + GRID_COLUMNS * (GRID_CELL + GRID_GAP)
            || self.height < self.splash_band() * 2
        {
            return;
        }
        for (index, state) in STEPS.iter().enumerate() {
            let (row, column) = (index / GRID_COLUMNS, index % GRID_COLUMNS);
            let x = GRID_MARGIN + column * (GRID_CELL + GRID_GAP);
            let y = GRID_MARGIN + row * (GRID_CELL + GRID_GAP);
            let hue = CELL_COLORS[column];
            let color = match state.load(Ordering::Acquire) {
                STARTED => {
                    // Half bright: the hue blended halfway into the background.
                    let mix =
                        |shift: u32| (((hue >> shift) & 255) + ((BACKGROUND >> shift) & 255)) / 2;
                    (mix(16) << 16) | (mix(8) << 8) | mix(0)
                }
                DONE => hue,
                FAILED => CELL_FAILED,
                _ => CELL_PENDING,
            };
            self.splash_fill(x, y, GRID_CELL, GRID_CELL, color);
        }
        let bar_y = self.splash_band() - BAR_HEIGHT;
        let filled = self.width * progress() / 100;
        self.splash_fill(0, bar_y, filled, BAR_HEIGHT, BAR_FILL);
        self.splash_fill(filled, bar_y, self.width - filled, BAR_HEIGHT, BAR_TRACK);
        self.splash_steps_painted = generation;
    }

    /// Draw the full-color SpaceOS-9 mark. Each pixel's difference from the
    /// source background is added to the splash background, which keeps the
    /// antialiased edges without an alpha channel.
    fn draw_os_logo(&self, x: usize, y: usize) {
        let source = [OS_LOGO[2], OS_LOGO[3], OS_LOGO[4]];
        let pixels = &OS_LOGO[5..];
        let target = [
            (BACKGROUND >> 16) as u8,
            (BACKGROUND >> 8) as u8,
            BACKGROUND as u8,
        ];
        for row in 0..MARK_SIZE.min(self.height.saturating_sub(y)) {
            for column in 0..MARK_WIDTH.min(self.width.saturating_sub(x)) {
                let pixel = &pixels[(row * MARK_WIDTH + column) * 3..][..3];
                let channel = |i: usize| {
                    (i32::from(target[i]) + i32::from(pixel[i]) - i32::from(source[i]))
                        .clamp(0, 255) as u32
                };
                let rgb = (channel(0) << 16) | (channel(1) << 8) | channel(2);
                self.draw_packed_pixel(x + column, y + row, self.pack(rgb));
            }
        }
    }

    fn splash_fill(&self, x: usize, y: usize, width: usize, height: usize, rgb: u32) {
        let packed = self.pack(rgb);
        for row in y..(y + height).min(self.height) {
            for column in x..(x + width).min(self.width) {
                self.draw_packed_pixel(column, row, packed);
            }
        }
    }

    /// Draw the set pixels of one hankaku glyph; the background is left as is.
    fn splash_glyph(&self, x: usize, y: usize, byte: u8, rgb: u32) {
        if x + CHAR_WIDTH > self.width || y + CHAR_HEIGHT > self.height {
            return;
        }
        let packed = self.pack(rgb);
        let glyph = &HANKAKU[byte as usize * CHAR_HEIGHT..][..CHAR_HEIGHT];
        for (dy, bits) in glyph.iter().enumerate() {
            for dx in 0..CHAR_WIDTH {
                if bits & (0x80 >> dx) != 0 {
                    self.draw_packed_pixel(x + dx, y + dy, packed);
                }
            }
        }
    }

    /// Paint the splash. `full` repaints everything; otherwise only the
    /// animated text and, when the log changed, the panel.
    pub(super) fn paint_splash(&mut self, full: bool) {
        if crate::tty::vt::graphics_active() {
            return;
        }
        if full {
            self.splash_fill(0, 0, self.width, self.height, BACKGROUND);
            if let Some((x, y)) = self.splash_logo_origin() {
                self.draw_os_logo(x, y);
                let word_x = x + MARK_WIDTH + GAP;
                let word_y = y + (MARK_SIZE - WORD_HEIGHT - CHAR_HEIGHT - 8) / 2;
                self.draw_mask(word_x, word_y, WORD_WIDTH, OS_WORD, WORD_COLOR, BACKGROUND);
                // The kernel underneath the product, in small type.
                let version = alloc::format!(
                    "SpaceKernel {}-spk / {}",
                    crate::spk::VERSION,
                    crate::spk::UTS_MACHINE
                );
                for (i, b) in version.bytes().enumerate() {
                    self.splash_glyph(
                        word_x + 4 + i * CHAR_WIDTH,
                        word_y + WORD_HEIGHT + 8,
                        b,
                        VERSION_COLOR,
                    );
                }
            }
            self.splash_painted = u64::MAX;
            self.splash_steps_painted = 0;
        }
        let mode = mode();
        if mode == Mode::Boot {
            self.paint_splash_steps();
        }
        let elapsed =
            crate::time::uptime_micros().saturating_sub(STARTED_AT.load(Ordering::Relaxed));
        let (x, y) = self.splash_text_origin();
        let text = mode.text();
        for (i, &b) in text.iter().enumerate() {
            self.splash_glyph(x + i * CHAR_WIDTH, y, b, shade(i, text.len(), elapsed));
        }
        self.paint_splash_panel();
    }

    /// Draw the log panel over the text console (the overlay outside the
    /// splash). Terminal output and scrolling paint under it, so every call
    /// repaints it.
    pub(super) fn paint_log_overlay(&mut self) {
        if active() || !overlay_enabled() || crate::tty::vt::graphics_active() {
            return;
        }
        self.splash_painted = u64::MAX;
        self.paint_splash_panel();
    }

    fn paint_splash_panel(&mut self) {
        if LOG.lock().generation == self.splash_painted {
            return;
        }
        let Some(panel) = panel_image(self.width, self.height) else {
            return;
        };
        for (row, line) in panel.pixels.chunks_exact(panel.width).enumerate() {
            for (col, pixel) in line.iter().enumerate() {
                self.draw_packed_pixel(panel.x + col, panel.y + row, self.pack(*pixel & 0xffffff));
            }
        }
        self.splash_painted = panel.generation;
    }
}

/// Render once per console generation. The boot console and scanout driver
/// consume the very same raster, including terminal colors and wrap state.
pub(crate) fn panel_image(sw: usize, sh: usize) -> Option<Arc<PanelImage>> {
    let columns =
        (sw.checked_sub(2 * (PANEL_MARGIN + PANEL_PADDING))? / CHAR_WIDTH).min(PANEL_COLUMNS);
    let rows = (sh.checked_sub(2 * (PANEL_MARGIN + PANEL_PADDING))? / CHAR_HEIGHT).min(PANEL_ROWS);
    if columns == 0 || rows == 0 {
        return None;
    }
    let width = columns * CHAR_WIDTH + 2 * PANEL_PADDING;
    let height = rows * CHAR_HEIGHT + 2 * PANEL_PADDING;
    let x = sw - PANEL_MARGIN - width;
    let y = sh - PANEL_MARGIN - height;
    let generation = LOG.lock().generation;
    if let Some(img) = PANEL_CACHE.lock().as_ref()
        && (img.x, img.y, img.width, img.height, img.generation)
            == (x, y, width, height, generation)
    {
        return Some(img.clone());
    }
    let mut lines = [[(b' ', PANEL_TEXT); PANEL_COLUMNS]; PANEL_ROWS];
    let generation = {
        let log = LOG.lock();

        let (mut line, mut column) = (0usize, 0usize);
        let advance = |lines: &mut [[(u8, u32); PANEL_COLUMNS]; PANEL_ROWS],
                       line: &mut usize,
                       column: &mut usize| {
            if *line + 1 < rows {
                *line += 1;
            } else {
                lines.copy_within(1..rows, 0);
                lines[rows - 1] = [(b' ', PANEL_TEXT); PANEL_COLUMNS];
            }
            *column = 0;
        };
        for &(b, color) in log.bytes.iter() {
            match b {
                b'\n' => advance(&mut lines, &mut line, &mut column),
                b'\r' => column = 0,
                b'\t' => {
                    column = ((column / 4) + 1) * 4;
                    if column >= columns {
                        advance(&mut lines, &mut line, &mut column);
                    }
                }
                _ => {
                    lines[line][column] = (b, color);
                    column += 1;
                    if column == columns {
                        advance(&mut lines, &mut line, &mut column);
                    }
                }
            }
        }
        log.generation
    };
    let mut pixels = alloc::vec![0xff000000|PANEL_BACKGROUND;width*height];
    for (dy, line) in pixels.chunks_exact_mut(width).enumerate() {
        if dy == 0 || dy + 1 == height {
            line.fill(0xff000000 | PANEL_BORDER);
        } else {
            line[0] = 0xff000000 | PANEL_BORDER;
            line[width - 1] = line[0];
        }
    }
    for (row, text) in lines.iter().take(rows).enumerate() {
        for (column, &(b, color)) in text.iter().take(columns).enumerate() {
            if b == b' ' {
                continue;
            }
            let glyph = &HANKAKU[b as usize * CHAR_HEIGHT..][..CHAR_HEIGHT];
            for (dy, bits) in glyph.iter().enumerate() {
                let start = (PANEL_PADDING + row * CHAR_HEIGHT + dy) * width
                    + PANEL_PADDING
                    + column * CHAR_WIDTH;
                for dx in 0..CHAR_WIDTH {
                    if bits & (0x80 >> dx) != 0 {
                        pixels[start + dx] = 0xff000000 | color;
                    }
                }
            }
        }
    }
    let img = Arc::new(PanelImage {
        x,
        y,
        width,
        height,
        pixels,
        generation,
    });
    *PANEL_CACHE.lock() = Some(img.clone());
    Some(img)
}
