/*
 *
 *       src/panic/screen.rs
 *       The panic screen, drawn straight into the framebuffer
 *
 *       2026/12/26 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! The left half is for whoever sits in front of the machine: what happened,
//! and a QR code that opens a filled-in bug report. The right half has what a
//! developer needs. Narrow screens get only the left one.
//!
//! Pixels are written to the framebuffer directly, not through the console or
//! a display driver. A driver whose device shows a copy of its memory
//! (virtio-gpu) prepares a hook that hands over the finished picture.
//!
//! The layout is made for 1920x1080 and scaled. All arithmetic is in integers:
//! the FPU state may belong to a user program.

use super::{Report, Text, qr, trace};
use crate::spk;
use core::{
    cell::UnsafeCell,
    fmt::Write,
    sync::atomic::{AtomicPtr, AtomicU64, AtomicUsize, Ordering},
};

/// Bitmaps of the fixed texts, in the order of `Phrase`
/// (tools/build_panic_font.py).
static PHRASES: &[u8] = include_bytes!("assets/phrases.a4");
const MONO_WIDTH: usize = 12;
const MONO_HEIGHT: usize = 26;
static MONO: &[u8; 95 * MONO_WIDTH / 2 * MONO_HEIGHT] = include_bytes!("assets/mono.a4");

#[derive(Clone, Copy)]
enum Phrase {
    Face,
    RanInto,
    HasTo,
    NotYou,
    Scan,
    Filled,
    Restart,
    Where,
    CallTrace,
    Registers,
}

const BACKGROUND: u32 = 0x43198a;
const BRIGHT: u32 = 0xffffff;
const SOFT: u32 = 0xd3c2f5;
const FAINT: u32 = 0x9d7dd6;
const LINE: u32 = 0x6a45b0;

/// Size the layout is made for, and the part of it that is the left half.
const WIDTH: usize = 1920;
const HEIGHT: usize = 1080;
const LEFT_WIDTH: usize = 1000;
const MARGIN: usize = 130;
/// Fractional bits of the scale.
const ONE: usize = 1 << 12;

/// The framebuffer that is on the screen, or that `Present` puts there.
/// Written by whoever installs it, long before a panic reads it.
struct Target {
    address: AtomicUsize,
    /// Width and height.
    size: AtomicU64,
    /// Pitch and bytes of a pixel.
    layout: AtomicU64,
    /// Shift and size of red, green and blue, a byte each.
    format: AtomicU64,
}

static TARGET: Target = Target {
    address: AtomicUsize::new(0),
    size: AtomicU64::new(0),
    layout: AtomicU64::new(0),
    format: AtomicU64::new(0),
};

/// Shows what was drawn. Must neither allocate nor wait for a lock.
pub trait Present: Sync {
    fn present(&self);
}

/// Points to a leaked `&'static dyn Present`.
static PRESENT: AtomicPtr<&'static dyn Present> = AtomicPtr::new(core::ptr::null_mut());

/// Draw on the framebuffer that the firmware set up.
pub fn use_boot_framebuffer(framebuffer: &limine::framebuffer::Framebuffer) {
    const RGB: u8 = 1;
    if framebuffer.memory_model != RGB || !matches!(framebuffer.bpp, 24 | 32) {
        return;
    }
    let format = [
        framebuffer.red_mask_shift,
        framebuffer.red_mask_size,
        framebuffer.green_mask_shift,
        framebuffer.green_mask_size,
        framebuffer.blue_mask_shift,
        framebuffer.blue_mask_size,
        0,
        0,
    ];
    set_target(
        framebuffer.address() as usize,
        (framebuffer.width as usize, framebuffer.height as usize),
        framebuffer.pitch as usize,
        usize::from(framebuffer.bpp) / 8,
        format,
    );
}

/// Draw on 32-bit XRGB memory of a display driver, and let `present` show it.
///
/// # Safety
/// `address` must stay mapped and writable for `width * height` pixels.
pub unsafe fn use_driver_framebuffer(
    address: usize,
    width: usize,
    height: usize,
    present: &'static dyn Present,
) {
    set_target(
        address,
        (width, height),
        width * 4,
        4,
        [16, 8, 8, 8, 0, 8, 0, 0],
    );
    let hook = alloc::boxed::Box::leak(alloc::boxed::Box::new(present));
    PRESENT.store(hook, Ordering::Release);
}

fn set_target(
    address: usize,
    (width, height): (usize, usize),
    pitch: usize,
    bytes: usize,
    format: [u8; 8],
) {
    TARGET.address.store(0, Ordering::Release);
    TARGET
        .size
        .store((width as u64) << 32 | height as u64, Ordering::Relaxed);
    TARGET
        .layout
        .store((pitch as u64) << 32 | bytes as u64, Ordering::Relaxed);
    TARGET
        .format
        .store(u64::from_le_bytes(format), Ordering::Relaxed);
    TARGET.address.store(address, Ordering::Release);
}

/// The drawing surface: positions and sizes are those of the layout.
struct Canvas {
    address: usize,
    width: usize,
    height: usize,
    pitch: usize,
    bytes: usize,
    format: [u8; 8],
    /// Pixels for each unit of the layout, times `ONE`.
    scale: usize,
    left: usize,
    top: usize,
}

fn mix(back: u32, front: u32, coverage: usize) -> u32 {
    let channel = |shift: u32| {
        let (back, front) = (
            (back >> shift & 255) as usize,
            (front >> shift & 255) as usize,
        );
        (((back * (255 - coverage) + front * coverage + 127) / 255) as u32) << shift
    };
    channel(16) | channel(8) | channel(0)
}

impl Canvas {
    fn put(&self, x: usize, y: usize, color: u32) {
        if x >= self.width || y >= self.height {
            return;
        }
        let mut value = 0;
        for (index, shift) in [16, 8, 0].into_iter().enumerate() {
            let size = u32::from(self.format[index * 2 + 1]).min(8);
            value |= (color >> shift & 255) >> (8 - size) << self.format[index * 2];
        }
        let at = (self.address + y * self.pitch + x * self.bytes) as *mut u8;
        // SAFETY: the position is inside the framebuffer that was installed.
        unsafe {
            if self.bytes == 4 {
                at.cast::<u32>().write_volatile(value);
            } else {
                for (index, byte) in value.to_le_bytes().into_iter().take(3).enumerate() {
                    at.add(index).write_volatile(byte);
                }
            }
        }
    }

    /// From a length in the layout to pixels.
    fn pixels(&self, units: usize) -> usize {
        units * self.scale / ONE
    }

    fn rectangle(&self, x: usize, y: usize, width: usize, height: usize, color: u32) {
        let (x, y) = (self.left + self.pixels(x), self.top + self.pixels(y));
        for row in 0..self.pixels(height).max(1) {
            for column in 0..self.pixels(width).max(1) {
                self.put(x + column, y + row, color);
            }
        }
    }

    /// Draw a bitmap of 4-bit coverage. Each pixel averages the part of the
    /// bitmap it stands for, so small screens stay readable.
    fn bitmap(&self, data: &[u8], (width, height): (usize, usize), x: usize, y: usize, color: u32) {
        let stride = width.div_ceil(2);
        let sample = |x: usize, y: usize| usize::from(data[y * stride + x / 2] >> (x % 2 * 4) & 15);
        let (left, top) = (self.left + self.pixels(x), self.top + self.pixels(y));
        let range = |pixel: usize, limit: usize| {
            let from = pixel * ONE * ONE / self.scale;
            let to = ((pixel + 1) * ONE * ONE / self.scale).min(limit * ONE);
            (from, to.max(from + 1))
        };
        // The overlap of a source pixel with a range.
        let weight = |index: usize, (from, to): (usize, usize)| {
            ((index + 1) * ONE).min(to) - (index * ONE).max(from)
        };
        for row in 0..(height * self.scale).div_ceil(ONE) {
            let rows = range(row, height);
            if rows.0 >= height * ONE {
                break;
            }
            for column in 0..(width * self.scale).div_ceil(ONE) {
                let columns = range(column, width);
                if columns.0 >= width * ONE {
                    break;
                }
                let mut sum = 0;
                for sy in rows.0 / ONE..rows.1.div_ceil(ONE) {
                    for sx in columns.0 / ONE..columns.1.div_ceil(ONE) {
                        sum += sample(sx, sy) * (weight(sy, rows) * weight(sx, columns) / ONE);
                    }
                }
                let area = ((rows.1 - rows.0) * (columns.1 - columns.0) / ONE).max(1);
                let coverage = (sum * 17 / area).min(255);
                if coverage != 0 {
                    self.put(left + column, top + row, mix(BACKGROUND, color, coverage));
                }
            }
        }
    }

    fn phrase(&self, phrase: Phrase, x: usize, y: usize, color: u32) {
        let mut data = PHRASES;
        let read =
            |data: &[u8], at: usize| usize::from(u16::from_le_bytes([data[at], data[at + 1]]));
        for _ in 0..phrase as usize {
            data = &data[4 + read(data, 0).div_ceil(2) * read(data, 2)..];
        }
        self.bitmap(&data[4..], (read(data, 0), read(data, 2)), x, y, color);
    }

    fn text(&self, text: &str, x: usize, y: usize, color: u32) {
        for (index, character) in text.chars().enumerate() {
            let code = match character {
                ' '..='~' => character as usize - 32,
                _ => '?' as usize - 32,
            };
            let size = MONO_WIDTH / 2 * MONO_HEIGHT;
            let glyph = &MONO[code * size..][..size];
            self.bitmap(
                glyph,
                (MONO_WIDTH, MONO_HEIGHT),
                x + index * MONO_WIDTH,
                y,
                color,
            );
        }
    }
}

struct Shared<T>(UnsafeCell<T>);
// SAFETY: only the CPU that owns the panic touches it, in one step.
unsafe impl<T> Sync for Shared<T> {}
static CODE: Shared<qr::Code> = Shared(UnsafeCell::new(qr::Code::new()));

/// Longest text of each line on the right.
const COLUMNS: usize = 64;

pub(super) fn show(report: &Report) {
    let address = TARGET.address.load(Ordering::Acquire);
    if address == 0 {
        return;
    }
    let size = TARGET.size.load(Ordering::Relaxed);
    let layout = TARGET.layout.load(Ordering::Relaxed);
    let (width, height) = ((size >> 32) as usize, size as u32 as usize);
    // Below this the right half could not be read anyway.
    let wide = width >= 1200 && width * HEIGHT * 10 >= height * WIDTH * 8;
    let used = if wide { WIDTH } else { LEFT_WIDTH };
    let scale = (width * ONE / used).min(height * ONE / HEIGHT);
    let canvas = Canvas {
        address,
        width,
        height,
        pitch: (layout >> 32) as usize,
        bytes: layout as u32 as usize,
        format: TARGET.format.load(Ordering::Relaxed).to_le_bytes(),
        scale,
        left: (width - used * scale / ONE) / 2,
        top: (height - HEIGHT * scale / ONE) / 2,
    };
    if scale == 0 {
        return;
    }
    for y in 0..height {
        for x in 0..width {
            canvas.put(x, y, BACKGROUND);
        }
    }
    let first = trace::machinery(&report.trace);
    draw_left(&canvas, report, first);
    if wide {
        draw_right(&canvas, report, first);
    }
    let present = PRESENT.load(Ordering::Acquire);
    if !present.is_null() {
        // SAFETY: only ever set to a leaked reference.
        unsafe { (*present).present() };
    }
}

/// `text` in lines of `width` characters, at most `lines` of them.
fn wrap(text: &str, width: usize, lines: usize) -> impl Iterator<Item = &str> {
    let mut rest = text;
    core::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let end = rest
            .char_indices()
            .nth(width)
            .map_or(rest.len(), |(at, _)| at);
        // Break at a space if one is near.
        let end = match rest[..end].rfind(' ') {
            Some(space) if end < rest.len() && space > end / 2 => space,
            _ => end,
        };
        let line = &rest[..end];
        rest = rest[end..].trim_start();
        Some(line)
    })
    .take(lines)
}

fn draw_left(canvas: &Canvas, report: &Report, first: usize) {
    canvas.phrase(Phrase::Face, MARGIN, 120, BRIGHT);
    canvas.phrase(Phrase::RanInto, MARGIN, 408, BRIGHT);
    canvas.phrase(Phrase::HasTo, MARGIN, 486, BRIGHT);
    canvas.phrase(Phrase::NotYou, MARGIN, 582, SOFT);
    let mut side = 0;
    // SAFETY: this step runs once, on the CPU that owns the panic.
    let code = unsafe { &mut *CODE.0.get() };
    let mut link = Text::<{ qr::CAPACITY }>::new();
    // Leave out calls until the link fits.
    let fits = (0..=8).rev().any(|calls| {
        link.clear();
        write_link(report, first, calls, &mut link).is_ok() && !link.is_full()
    });
    if fits && code.encode(link.as_str().as_bytes()) {
        // Whole pixels for each module, or scanners have a hard time.
        const QUIET: usize = 4;
        let modules = code.size() + 2 * QUIET;
        let module = (canvas.pixels(320) / modules).max(2);
        let (left, top) = (
            canvas.left + canvas.pixels(MARGIN),
            canvas.top + canvas.pixels(660),
        );
        for y in 0..modules * module {
            for x in 0..modules * module {
                let (column, row) = (
                    (x / module).wrapping_sub(QUIET),
                    (y / module).wrapping_sub(QUIET),
                );
                let dark = column < code.size() && row < code.size() && code.dark(column, row);
                canvas.put(left + x, top + y, if dark { BACKGROUND } else { BRIGHT });
            }
        }
        side = modules * module * ONE / canvas.scale + 36;
        canvas.phrase(Phrase::Scan, MARGIN + side, 664, BRIGHT);
        canvas.phrase(Phrase::Filled, MARGIN + side, 706, SOFT);
    }
    let x = MARGIN + side;
    let columns = (LEFT_WIDTH - 20 - x) / MONO_WIDTH;
    let mut y = 766;
    for line in wrap(report.message.as_str(), columns, 5) {
        canvas.text(line, x, y, BRIGHT);
        y += 29;
    }
    if let Some(at) = report.location {
        let mut place = Text::<128>::new();
        let _ = write!(place, "{}:{}", at.file(), at.line());
        for line in wrap(place.as_str(), columns, 2) {
            canvas.text(line, x, y, SOFT);
            y += 29;
        }
    }
    canvas.phrase(Phrase::Restart, x, y.max(912) + 20, SOFT);
}

fn draw_right(canvas: &Canvas, report: &Report, first: usize) {
    const X: usize = 1090;
    const ROW: usize = 28;
    canvas.rectangle(X - 60, 130, 2, 820, LINE);
    let mut y = 130;
    let mut line = Text::<COLUMNS>::new();
    canvas.phrase(Phrase::Where, X, y, BRIGHT);
    y += 34;
    let _ = write!(
        line,
        "{} {} ({}) {}",
        spk::NAME,
        spk::VERSION,
        spk::BUILD_COMMIT,
        spk::UTS_MACHINE
    );
    canvas.text(line.as_str(), X, y, SOFT);
    y += ROW;
    line.clear();
    let _ = write!(line, "CPU {} of {}, ", report.cpu, crate::boot::cpu_count());
    let _ = match report.running {
        1 => line.write_str("others stopped"),
        more => write!(line, "{} did not stop", more - 1),
    };
    canvas.text(line.as_str(), X, y, SOFT);
    y += ROW;
    line.clear();
    let seconds = report.uptime_seconds;
    let _ = write!(
        line,
        "{}, up {}:{:02}:{:02}",
        report.task.as_str(),
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    );
    canvas.text(line.as_str(), X, y, SOFT);
    y += ROW + 22;

    let count = report.registers.iter().count();
    // Two columns, or three where there are many registers.
    let (columns, spacing) = if count > 24 { (3, 268) } else { (2, 300) };
    let rows = count.div_ceil(columns);
    // Without calls, as when gathering them failed, there is no heading.
    if report.trace.iter().nth(first).is_some() {
        canvas.phrase(Phrase::CallTrace, X, y, BRIGHT);
        y += 34;
    }
    // The registers end where the line on the left does.
    let calls = 950usize.saturating_sub(y + 22 + 34 + rows * ROW) / ROW;
    for (index, address) in report.trace.iter().skip(first).take(calls).enumerate() {
        let mut name = Text::<160>::new();
        trace::describe(address, &mut name);
        line.clear();
        let _ = write!(line, "{index:<2} {}", name.as_str());
        canvas.text(line.as_str(), X, y, SOFT);
        y += ROW;
    }
    if report.trace.iter().nth(first).is_some() {
        y += 22;
    }
    canvas.phrase(Phrase::Registers, X, y, BRIGHT);
    y += 34;
    for (index, (name, value)) in report.registers.iter().enumerate() {
        let (x, y) = (X + index % columns * spacing, y + index / columns * ROW);
        canvas.text(name, x, y, FAINT);
        line.clear();
        let _ = write!(line, "{value:016x}");
        canvas.text(line.as_str(), x + 4 * MONO_WIDTH, y, SOFT);
    }
}

/// Percent-encodes what is written through it.
struct Encoded<'a, const N: usize>(&'a mut Text<N>);

impl<const N: usize> Write for Encoded<'_, N> {
    fn write_str(&mut self, text: &str) -> core::fmt::Result {
        for byte in text.bytes() {
            match byte {
                b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z' | b'-' | b'.' | b'_' | b':' | b'/' => {
                    self.0.write_char(byte.into())?;
                }
                b' ' => self.0.write_char('+')?,
                _ => write!(self.0, "%{byte:02X}")?,
            }
        }
        Ok(())
    }
}

/// The address of a new issue with the error and the first `calls` calls. It
/// says nothing about the user or what they were running.
fn write_link<const N: usize>(
    report: &Report,
    first: usize,
    calls: usize,
    link: &mut Text<N>,
) -> core::fmt::Result {
    write!(link, "{}/issues/new?title=", spk::DISTRO_HOME_URL)?;
    let message = report.message.as_str();
    let short = message
        .char_indices()
        .nth(120)
        .map_or(message.len(), |(at, _)| at);
    write!(Encoded(link), "panic: {}", &message[..short])?;
    link.write_str("&body=")?;
    let mut body = Encoded(link);
    if let Some(at) = report.location {
        writeln!(body, "{}:{}", at.file(), at.line())?;
    }
    writeln!(
        body,
        "{} {} {}",
        spk::VERSION,
        spk::BUILD_COMMIT,
        spk::UTS_MACHINE
    )?;
    for address in report.trace.iter().skip(first).take(calls) {
        let mut name = Text::<160>::new();
        trace::describe(address, &mut name);
        writeln!(body, "{}", name.as_str())?;
    }
    Ok(())
}
