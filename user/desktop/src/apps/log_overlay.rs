/*
 *
 *       user/desktop/src/apps/log_overlay.rs
 *       Desktop copy of the kernel's log panel (`spui log-overlay`)
 *
 *       2026/12/19 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! The kernel draws a log panel in the lower right corner of the boot
//! splash and the text console, but once the X server owns the screen the
//! kernel stops drawing. This client shows the same panel on the desktop:
//! it follows the console record in /proc/bootlog (kernel messages and
//! systemd's status lines), keeps their SGR colors, and is shown while the
//! `display/log-overlay` setting is on (the same switch uxconfd writes to
//! /sys/kernel/log_overlay). The window is override-redirect, never takes
//! focus and lets the pointer through.

use crate::draw::{Canvas, Rect};
use crate::text::{Face, TextRenderer};
use crate::x11::X;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use x11rb::protocol::xproto::EventMask;

const BOOTLOG: &str = "/proc/bootlog";
const COLUMNS: usize = 56;
const ROWS: usize = 10;
const LINE_H: i32 = 16;
const PAD: i32 = 8;
const WIDTH: u16 = (COLUMNS as u16) * 8 + 2 * PAD as u16;
const HEIGHT: u16 = (ROWS as u16) * LINE_H as u16 + 2 * PAD as u16;
/// Room left under the panel for the taskbar.
const BOTTOM_MARGIN: i32 = 56;
const BACKGROUND: u32 = 0x121822;
const BORDER: u32 = 0x66bbd4;
const TEXT: u32 = 0xe8f4fa;
/// Same panel palette as the kernel (src/tty/fbcon/splash.rs).
const PALETTE: [u32; 16] = [
    0x5c6370, 0xe5534b, 0x57c26a, 0xe0b341, 0x4c9aff, 0xc678dd, 0x56b6c2, 0xd8dee9, 0x7f8ea3,
    0xff6b62, 0x7ee787, 0xf2cc60, 0x79b8ff, 0xd2a8ff, 0x76e3ea, 0xffffff,
];

static RUNNING: AtomicBool = AtomicBool::new(true);

extern "C" fn handle_stop_signal(_: libc::c_int) {
    RUNNING.store(false, Ordering::Relaxed);
}

/// One colored run of a line.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Span {
    text: String,
    color: u32,
}

/// Foreground state of an ECMA-48 SGR stream (the subset systemd and the
/// kernel console use; see src/tty/fbcon/sgr.rs).
#[derive(Clone, Copy, Default)]
struct Fg {
    color: Option<u32>,
    ansi: Option<u8>,
    bold: bool,
}

impl Fg {
    fn rgb(&self) -> u32 {
        match (self.ansi, self.bold) {
            (Some(index), true) => PALETTE[usize::from(index) + 8],
            _ => self.color.unwrap_or(TEXT),
        }
    }

    fn apply(&mut self, params: &[u16]) {
        let mut it = params.iter().copied();
        while let Some(p) = it.next() {
            match p {
                0 => *self = Self::default(),
                1 => self.bold = true,
                22 => self.bold = false,
                30..=37 => {
                    self.ansi = Some((p - 30) as u8);
                    self.color = Some(PALETTE[usize::from(p - 30)]);
                }
                90..=97 => {
                    self.ansi = None;
                    self.color = Some(PALETTE[usize::from(p - 90 + 8)]);
                }
                39 => *self = Self { bold: self.bold, ..Self::default() },
                38 | 48 => {
                    let color = match it.next() {
                        Some(5) => it.next().map(xterm_256),
                        Some(2) => match (it.next(), it.next(), it.next()) {
                            (Some(r), Some(g), Some(b)) => Some(
                                (u32::from(r.min(255)) << 16)
                                    | (u32::from(g.min(255)) << 8)
                                    | u32::from(b.min(255)),
                            ),
                            _ => None,
                        },
                        _ => None,
                    };
                    if p == 38
                        && let Some(color) = color
                    {
                        self.ansi = None;
                        self.color = Some(color);
                    }
                }
                _ => {}
            }
        }
    }
}

fn xterm_256(index: u16) -> u32 {
    match index {
        0..=15 => PALETTE[usize::from(index)],
        16..=231 => {
            let n = u32::from(index - 16);
            let level = |v: u32| if v == 0 { 0 } else { 55 + v * 40 };
            (level(n / 36) << 16) | (level(n / 6 % 6) << 8) | level(n % 6)
        }
        _ => {
            let gray = 8 + 10 * u32::from(index.min(255) - 232);
            (gray << 16) | (gray << 8) | gray
        }
    }
}

#[derive(Clone, Copy)]
enum State {
    Text,
    Esc,
    Csi,
    String(bool),
}

/// Turns the console byte stream into colored lines, dropping every escape
/// sequence except SGR.
struct Parser {
    state: State,
    params: Vec<u16>,
    fg: Fg,
    line: Vec<Span>,
    lines: VecDeque<Vec<Span>>,
}

impl Parser {
    fn new() -> Self {
        Self {
            state: State::Text,
            params: Vec::new(),
            fg: Fg::default(),
            line: Vec::new(),
            lines: VecDeque::with_capacity(ROWS + 1),
        }
    }

    fn push_char(&mut self, ch: char) {
        let color = self.fg.rgb();
        match self.line.last_mut() {
            Some(span) if span.color == color => span.text.push(ch),
            _ => self.line.push(Span {
                text: ch.to_string(),
                color,
            }),
        }
    }

    fn end_line(&mut self) {
        let line = std::mem::take(&mut self.line);
        if line.iter().all(|span| span.text.trim().is_empty()) {
            return;
        }
        if self.lines.len() == ROWS {
            self.lines.pop_front();
        }
        self.lines.push_back(line);
    }

    fn feed(&mut self, text: &str) {
        for ch in text.chars() {
            self.state = match (self.state, ch) {
                (State::Text, '\u{1b}') => State::Esc,
                (State::Text, '\n') => {
                    self.end_line();
                    State::Text
                }
                // A carriage return restarts the line (systemd's spinner).
                (State::Text, '\r') => {
                    self.line.clear();
                    State::Text
                }
                (State::Text, c) if c == '\t' || !c.is_control() => {
                    self.push_char(if c == '\t' { ' ' } else { c });
                    State::Text
                }
                (State::Text, _) => State::Text,
                (State::Esc, '[') => {
                    self.params.clear();
                    self.params.push(0);
                    State::Csi
                }
                (State::Esc, ']' | 'P' | '^' | '_') => State::String(false),
                (State::Esc, _) => State::Text,
                (State::Csi, c @ '0'..='9') => {
                    if let Some(last) = self.params.last_mut() {
                        *last = last.saturating_mul(10).saturating_add(c as u16 - '0' as u16);
                    }
                    State::Csi
                }
                (State::Csi, ';' | ':') => {
                    self.params.push(0);
                    State::Csi
                }
                (State::Csi, c) if ('\u{40}'..='\u{7e}').contains(&c) => {
                    if c == 'm' {
                        let params = std::mem::take(&mut self.params);
                        self.fg.apply(&params);
                    }
                    State::Text
                }
                (State::Csi, _) => State::Csi,
                (State::String(esc), c) => {
                    if c == '\u{7}' || (esc && c == '\\') {
                        State::Text
                    } else {
                        State::String(c == '\u{1b}')
                    }
                }
            };
        }
    }
}

fn overlay_enabled() -> bool {
    uxconf::storage::load_desktop_config_readonly().display_log_overlay
}

fn draw(canvas: &mut Canvas, text: &mut TextRenderer, lines: &VecDeque<Vec<Span>>) {
    let (w, h) = (i32::from(WIDTH), i32::from(HEIGHT));
    canvas.fill(Rect::new(0, 0, w, h), BACKGROUND);
    canvas.fill(Rect::new(0, 0, w, 1), BORDER);
    canvas.fill(Rect::new(0, h - 1, w, 1), BORDER);
    canvas.fill(Rect::new(0, 0, 1, h), BORDER);
    canvas.fill(Rect::new(w - 1, 0, 1, h), BORDER);
    let max_x = (w - PAD) as f32;
    for (row, line) in lines.iter().enumerate() {
        let baseline = (PAD + (row as i32 + 1) * LINE_H - 4) as f32;
        let mut x = PAD as f32;
        for span in line {
            if x >= max_x {
                break;
            }
            let fitted = text.truncate(&span.text, max_x - x, 12.0, Face::Mono);
            x += text.draw(canvas, &fitted, x, baseline, 12.0, span.color, Face::Mono);
        }
    }
}

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    // SAFETY: the handler only stores to an atomic flag.
    unsafe {
        libc::signal(libc::SIGTERM, handle_stop_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, handle_stop_signal as *const () as libc::sighandler_t);
    }
    let x = X::connect()?;
    let mut text = TextRenderer::load()?;
    let win = x.generate_id()?;
    let px = i32::from(x.width) - i32::from(WIDTH) - PAD;
    let py = i32::from(x.height) - i32::from(HEIGHT) - BOTTOM_MARGIN;
    x.create_window(
        win,
        x.root,
        px.max(0) as i16,
        py.max(0) as i16,
        WIDTH,
        HEIGHT,
        true,
        EventMask::EXPOSURE | EventMask::STRUCTURE_NOTIFY,
        BACKGROUND,
    )?;
    x.set_title(win, "Kernel log")?;
    x.set_class(win, "spui-log-overlay", "SPUI")?;
    x.set_input_passthrough(win)?;
    let mut canvas = x.create_canvas(usize::from(WIDTH), usize::from(HEIGHT), BACKGROUND);

    let mut parser = Parser::new();
    let mut offset: Option<usize> = None;
    let mut mapped = false;
    let mut dirty = true;
    let mut checked = Instant::now() - Duration::from_secs(5);
    let mut enabled = false;

    while RUNNING.load(Ordering::Relaxed) {
        while let Some(event) = x.poll()? {
            match event {
                x11rb::protocol::Event::Expose(_) => dirty = true,
                x11rb::protocol::Event::DestroyNotify(_) => RUNNING.store(false, Ordering::Relaxed),
                _ => {}
            }
        }
        if checked.elapsed() >= Duration::from_secs(1) {
            checked = Instant::now();
            enabled = overlay_enabled();
        }
        // Follow the console record: a bounded ring, so resume at its end
        // after it wrapped. The first read shows its last lines.
        if let Ok(record) = std::fs::read(BOOTLOG) {
            let start = match offset {
                Some(seen) if seen <= record.len() => seen,
                _ => 0,
            };
            if start < record.len() {
                parser.feed(&String::from_utf8_lossy(&record[start..]));
                dirty = true;
            }
            offset = Some(record.len());
        }
        if enabled && !mapped {
            x.map(win)?;
            mapped = true;
            dirty = true;
        } else if !enabled && mapped {
            x.unmap(win)?;
            mapped = false;
        }
        if mapped {
            // Stay above windows that were raised since.
            let _ = x.raise(win);
            if dirty {
                draw(&mut canvas, &mut text, &parser.lines);
                let _ = x.put_canvas(win, &canvas, canvas.bounds());
                dirty = false;
            }
        }
        let _ = x.flush();
        std::thread::sleep(Duration::from_millis(250));
    }
    x.release_canvas(&canvas);
    let _ = x.destroy(win);
    let _ = x.flush();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn colors(parser: &Parser) -> Vec<Vec<(String, u32)>> {
        parser
            .lines
            .iter()
            .map(|line| line.iter().map(|s| (s.text.clone(), s.color)).collect())
            .collect()
    }

    #[test]
    fn systemd_status_line_keeps_its_colors() {
        let mut parser = Parser::new();
        parser.feed("[\u{1b}[0;32m  OK  \u{1b}[0m] Reached target \u{1b}[0;1;39mBasic System\u{1b}[0m.\n");
        let line = &colors(&parser)[0];
        assert_eq!(line[0], ("[".to_string(), TEXT));
        assert_eq!(line[1], ("  OK  ".to_string(), PALETTE[2]));
        // Bold with the default colour draws like plain text, so the runs merge.
        assert_eq!(line[2], ("] Reached target Basic System.".to_string(), TEXT));
    }

    #[test]
    fn colon_separated_256_color_and_truecolor() {
        let mut parser = Parser::new();
        parser.feed("\u{1b}[0;1;38:5:185mwarn\u{1b}[0m \u{1b}[38;2;23;147;209mArch\u{1b}[0m\n");
        let line = &colors(&parser)[0];
        assert_eq!(line[0], ("warn".to_string(), xterm_256(185)));
        assert_eq!(line[2], ("Arch".to_string(), 0x1793d1));
    }

    #[test]
    fn carriage_return_and_osc_are_dropped() {
        let mut parser = Parser::new();
        parser.feed("spinner 1\rspinner 2\n\u{1b}]3008;start=x\u{1b}\\after\n");
        let lines = colors(&parser);
        assert_eq!(lines[0][0].0, "spinner 2");
        assert_eq!(lines[1][0].0, "after");
    }

    #[test]
    fn keeps_only_the_last_rows() {
        let mut parser = Parser::new();
        for i in 0..(ROWS + 5) {
            parser.feed(&format!("line {i}\n"));
        }
        assert_eq!(parser.lines.len(), ROWS);
        assert_eq!(parser.lines[0][0].text, "line 5");
    }
}
