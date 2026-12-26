/*
 *
 *       user/apps/term/src/main.rs
 *       PTY (/dev/ptmx) VT100/ANSI terminal emulator for SPUI 4.0
 *
 *       2026/10/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Interactive pseudo-terminal emulator backed by `/dev/ptmx` and `/dev/pts/<n>`.
//! Multiplexes X11 events and non-blocking PTY output via `poll(2)` with zero
//! polling delay, supporting VT100/ANSI cursor addressing, SGR 16/256/truecolor
//! attributes, alternate screen buffer, UTF-8/CJK wide cells and scrollback.

use spui_ui::app::{App, UiEvent};
use spui_ui::draw::{Canvas, Rect};
use spui_ui::icons::Icon;
use spui_ui::text::{Face, TextRenderer};
use spui_ui::theme::Theme;
use spui_ui::ui;
use spui_ui::x11::{CursorKind, Key, Result};
use std::collections::VecDeque;
use std::ffi::CString;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use uxconf::{CursorStyle, TerminalPalette};

const PAD_X: i32 = 10;
const PAD_Y: i32 = 8;
const SCROLLBAR_W: i32 = ui::SCROLLBAR_HIT_W;

const TIOCSWINSZ_REQ: u64 = 0x5414;
const TIOCSCTTY_REQ: u64 = 0x540e;
const TIOCGPTN_REQ: u64 = 0x8004_5430;
const TIOCSPTLCK_REQ: u64 = 0x4004_5431;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ColorSpec {
    DefaultFg,
    DefaultBg,
    Ansi(u8),
    Rgb(u32),
}

struct Colors {
    theme: Theme,
    ansi: [u32; 16],
}

impl Colors {
    fn new(mut theme: Theme, palette: TerminalPalette) -> Self {
        let (bg, fg, accent, ansi) = match palette {
            TerminalPalette::Desktop => (
                theme.input_bg,
                theme.text,
                theme.accent,
                std::array::from_fn(|i| ansi_256_color(i as u8, theme.is_dark())),
            ),
            TerminalPalette::Graphite => (
                0x1b2225,
                0xe6e5dd,
                0x6cd7bc,
                [
                    0x323c41, 0xf38b86, 0x90c886, 0xe6c083, 0x82b5e5, 0xc7a3da, 0x70c8c5, 0xd2d3c9,
                    0x87959c, 0xffa79e, 0xb1e6a7, 0xfbdd9d, 0xaccfff, 0xdfbdea, 0x97e5dd, 0xfff9ed,
                ],
            ),
            TerminalPalette::Paper => (
                0xf9f5e9,
                0x292821,
                0x285f97,
                [
                    0x302d29, 0x992f31, 0x326335, 0x87490d, 0x244d88, 0x763c73, 0x006165, 0x59544c,
                    0x716961, 0xb93230, 0x327842, 0x955706, 0x2765ac, 0x974092, 0x00777b, 0x191814,
                ],
            ),
            TerminalPalette::Classic => (
                0,
                0xffffff,
                0xffffff,
                [
                    0x000000, 0xcc0000, 0x00bb00, 0xbbbb00, 0x4466ee, 0xbb00bb, 0x00bbbb, 0xbbbbbb,
                    0x808080, 0xff5555, 0x55ff55, 0xffff55, 0x7799ff, 0xff55ff, 0x55ffff, 0xffffff,
                ],
            ),
        };
        if palette != TerminalPalette::Desktop {
            theme.titlebar = spui_ui::draw::mix(bg, accent, 0.12);
            theme.titlebar_hi = spui_ui::draw::mix(bg, accent, 0.2);
            theme.titlebar_inactive = bg;
            theme.titlebar_inactive_hi = bg;
            theme.titlebar_text = fg;
            theme.titlebar_inactive_text = spui_ui::draw::mix(fg, bg, 0.3);
            theme.scrollbar_track = bg;
            theme.scrollbar_thumb = spui_ui::draw::mix(bg, fg, 0.38);
            theme.selection_bg = spui_ui::draw::mix(bg, accent, 0.38);
            theme.selection_text = fg;
        }
        theme.input_bg = bg;
        theme.text = fg;
        theme.accent = accent;
        Self { theme, ansi }
    }
}

impl ColorSpec {
    fn resolve(self, colors: &Colors, bold_bright: bool) -> u32 {
        match self {
            Self::DefaultFg => colors.theme.text,
            Self::DefaultBg => colors.theme.input_bg,
            Self::Ansi(mut idx) => {
                if bold_bright && idx < 8 {
                    idx += 8;
                }
                colors
                    .ansi
                    .get(idx as usize)
                    .copied()
                    .unwrap_or_else(|| ansi_256_color(idx, colors.theme.is_dark()))
            }
            Self::Rgb(rgb) => rgb & 0x00ff_ffff,
        }
    }
}

fn ansi_256_color(idx: u8, dark: bool) -> u32 {
    const DARK_16: [u32; 16] = [
        0x27272a, // 0 black
        0xef4444, // 1 red
        0x22c55e, // 2 green
        0xeab308, // 3 yellow
        0x3b82f6, // 4 blue
        0xa855f7, // 5 magenta
        0x06b6d4, // 6 cyan
        0xd4d4d8, // 7 white
        0x71717a, // 8 bright black
        0xf87171, // 9 bright red
        0x4ade80, // 10 bright green
        0xfacc15, // 11 bright yellow
        0x60a5fa, // 12 bright blue
        0xc084fc, // 13 bright magenta
        0x22d3ee, // 14 bright cyan
        0xfafafa, // 15 bright white
    ];
    const LIGHT_16: [u32; 16] = [
        0x18181b, // 0 black
        0xdc2626, // 1 red
        0x16a34a, // 2 green
        0xb45309, // 3 yellow
        0x2563eb, // 4 blue
        0x9333ea, // 5 magenta
        0x0891b2, // 6 cyan
        0x52525b, // 7 white
        0x71717a, // 8 bright black
        0xef4444, // 9 bright red
        0x22c55e, // 10 bright green
        0xd97706, // 11 bright yellow
        0x3b82f6, // 12 bright blue
        0xa855f7, // 13 bright magenta
        0x06b6d4, // 14 bright cyan
        0x09090b, // 15 bright white
    ];
    match idx {
        0..=15 => {
            if dark {
                DARK_16[idx as usize]
            } else {
                LIGHT_16[idx as usize]
            }
        }
        16..=231 => {
            let n = idx - 16;
            let r = n / 36;
            let g = (n % 36) / 6;
            let b = n % 6;
            let comp = |v: u8| if v == 0 { 0u32 } else { 55 + v as u32 * 40 };
            (comp(r) << 16) | (comp(g) << 8) | comp(b)
        }
        232..=255 => {
            let v = 8 + (idx - 232) as u32 * 10;
            (v << 16) | (v << 8) | v
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Cell {
    ch: char,
    fg: ColorSpec,
    bg: ColorSpec,
    bold: bool,
    dim: bool,
    inverse: bool,
    wide_cont: bool,
}

impl Default for Cell {
    fn default() -> Self {
        Self {
            ch: ' ',
            fg: ColorSpec::DefaultFg,
            bg: ColorSpec::DefaultBg,
            bold: false,
            dim: false,
            inverse: false,
            wide_cont: false,
        }
    }
}

impl Cell {
    fn blank_with_bg(bg: ColorSpec) -> Self {
        Self {
            bg,
            ..Self::default()
        }
    }
}

fn char_display_width(ch: char) -> usize {
    let u = ch as u32;
    if (0x1100..=0x115f).contains(&u)
        || (0x2e80..=0x303e).contains(&u)
        || (0x3040..=0xa4cf).contains(&u)
        || (0xac00..=0xd7a3).contains(&u)
        || (0xf900..=0xfaff).contains(&u)
        || (0xfe10..=0xfe6f).contains(&u)
        || (0xff01..=0xff60).contains(&u)
        || (0xffe0..=0xffe6).contains(&u)
        || (0x1f300..=0x1faff).contains(&u)
        || (0x20000..=0x3ffff).contains(&u)
    {
        2
    } else {
        1
    }
}

enum ParseState {
    Ground,
    Esc,
    EscCharset,
    Csi {
        private: u8,
        params: Vec<u16>,
        cur: Option<u16>,
    },
    Osc {
        buf: Vec<u8>,
        esc_seen: bool,
    },
}

struct VtTerm {
    cols: usize,
    rows: usize,
    screen: Vec<Vec<Cell>>,
    alt_saved: Option<(Vec<Vec<Cell>>, usize, usize)>,
    scrollback: VecDeque<Vec<Cell>>,
    max_scrollback: usize,
    scroll_offset: usize,
    cur_row: usize,
    cur_col: usize,
    saved_cursor: (usize, usize),
    wrap_pending: bool,
    scroll_top: usize,
    scroll_bottom: usize,
    cursor_visible: bool,
    app_cursor_keys: bool,
    autowrap: bool,
    fg: ColorSpec,
    bg: ColorSpec,
    bold: bool,
    dim: bool,
    inverse: bool,
    state: ParseState,
    utf8_buf: [u8; 4],
    utf8_len: usize,
    utf8_need: usize,
    pending_reply: Vec<u8>,
    title_change: Option<String>,
    bell: bool,
}

impl VtTerm {
    fn new(cols: usize, rows: usize, max_scrollback: usize) -> Self {
        let cols = cols.max(4);
        let rows = rows.max(2);
        Self {
            cols,
            rows,
            screen: vec![vec![Cell::default(); cols]; rows],
            alt_saved: None,
            scrollback: VecDeque::with_capacity(256),
            max_scrollback: max_scrollback.clamp(100, 10_000),
            scroll_offset: 0,
            cur_row: 0,
            cur_col: 0,
            saved_cursor: (0, 0),
            wrap_pending: false,
            scroll_top: 0,
            scroll_bottom: rows - 1,
            cursor_visible: true,
            app_cursor_keys: false,
            autowrap: true,
            fg: ColorSpec::DefaultFg,
            bg: ColorSpec::DefaultBg,
            bold: false,
            dim: false,
            inverse: false,
            state: ParseState::Ground,
            utf8_buf: [0; 4],
            utf8_len: 0,
            utf8_need: 0,
            pending_reply: Vec::new(),
            title_change: None,
            bell: false,
        }
    }

    fn blank_row(&self) -> Vec<Cell> {
        vec![Cell::blank_with_bg(self.bg); self.cols]
    }

    fn resize(&mut self, new_cols: usize, new_rows: usize) {
        let new_cols = new_cols.max(4);
        let new_rows = new_rows.max(2);
        if new_cols == self.cols && new_rows == self.rows {
            return;
        }
        for row in &mut self.screen {
            row.resize(new_cols, Cell::default());
        }
        if new_rows < self.rows {
            let excess = self.rows - new_rows;
            let push_count = excess.min(self.cur_row);
            for _ in 0..push_count {
                let top = self.screen.remove(0);
                if self.alt_saved.is_none() {
                    self.push_scrollback(top);
                }
            }
            self.cur_row = self.cur_row.saturating_sub(push_count);
            self.screen.truncate(new_rows);
        } else if new_rows > self.rows {
            let mut needed = new_rows - self.rows;
            while needed > 0 && self.alt_saved.is_none() {
                let Some(mut prev) = self.scrollback.pop_back() else {
                    break;
                };
                prev.resize(new_cols, Cell::default());
                self.screen.insert(0, prev);
                self.cur_row += 1;
                needed -= 1;
            }
            while self.screen.len() < new_rows {
                self.screen.push(vec![Cell::default(); new_cols]);
            }
        }
        self.cols = new_cols;
        self.rows = new_rows;
        self.cur_row = self.cur_row.min(self.rows - 1);
        self.cur_col = self.cur_col.min(self.cols - 1);
        self.scroll_top = 0;
        self.scroll_bottom = self.rows - 1;
        self.wrap_pending = false;
        self.scroll_offset = self.scroll_offset.min(self.scrollback.len());
    }

    fn set_max_scrollback(&mut self, limit: usize) {
        self.max_scrollback = limit.clamp(100, 10_000);
        while self.scrollback.len() > self.max_scrollback {
            self.scrollback.pop_front();
        }
        self.scroll_offset = self.scroll_offset.min(self.scrollback.len());
    }

    fn push_scrollback(&mut self, row: Vec<Cell>) {
        if self.scrollback.len() >= self.max_scrollback {
            self.scrollback.pop_front();
        }
        self.scrollback.push_back(row);
    }

    fn scroll_up_region(&mut self, top: usize, bottom: usize, count: usize) {
        let top = top.min(self.rows - 1);
        let bottom = bottom.min(self.rows - 1).max(top);
        for _ in 0..count {
            let removed = self.screen.remove(top);
            if top == 0 && bottom + 1 == self.rows && self.alt_saved.is_none() {
                self.push_scrollback(removed);
            }
            let blank = self.blank_row();
            self.screen.insert(bottom, blank);
        }
    }

    fn scroll_down_region(&mut self, top: usize, bottom: usize, count: usize) {
        let top = top.min(self.rows - 1);
        let bottom = bottom.min(self.rows - 1).max(top);
        for _ in 0..count {
            self.screen.remove(bottom);
            let blank = self.blank_row();
            self.screen.insert(top, blank);
        }
    }

    fn linefeed(&mut self) {
        self.wrap_pending = false;
        if self.cur_row == self.scroll_bottom {
            self.scroll_up_region(self.scroll_top, self.scroll_bottom, 1);
        } else if self.cur_row + 1 < self.rows {
            self.cur_row += 1;
        }
    }

    fn reverse_index(&mut self) {
        self.wrap_pending = false;
        if self.cur_row == self.scroll_top {
            self.scroll_down_region(self.scroll_top, self.scroll_bottom, 1);
        } else if self.cur_row > 0 {
            self.cur_row -= 1;
        }
    }

    fn put_char(&mut self, ch: char) {
        let width = char_display_width(ch).min(self.cols);
        if self.wrap_pending {
            self.cur_col = 0;
            self.linefeed();
        }
        if width == 2 && self.cur_col + 1 >= self.cols {
            if self.autowrap {
                self.screen[self.cur_row][self.cur_col] = Cell::blank_with_bg(self.bg);
                self.cur_col = 0;
                self.linefeed();
            } else {
                self.cur_col = self.cols.saturating_sub(2);
            }
        }

        // Clear broken wide-character halves when overwriting.
        let r = self.cur_row;
        let c = self.cur_col;
        if self.screen[r][c].wide_cont && c > 0 {
            self.screen[r][c - 1] = Cell::blank_with_bg(self.bg);
        }
        if c + 1 < self.cols && self.screen[r][c + 1].wide_cont {
            self.screen[r][c + 1] = Cell::blank_with_bg(self.bg);
        }

        self.screen[r][c] = Cell {
            ch,
            fg: self.fg,
            bg: self.bg,
            bold: self.bold,
            dim: self.dim,
            inverse: self.inverse,
            wide_cont: false,
        };
        if width == 2 && c + 1 < self.cols {
            if c + 2 < self.cols && self.screen[r][c + 2].wide_cont {
                self.screen[r][c + 2] = Cell::blank_with_bg(self.bg);
            }
            self.screen[r][c + 1] = Cell {
                ch: ' ',
                fg: self.fg,
                bg: self.bg,
                bold: self.bold,
                dim: self.dim,
                inverse: self.inverse,
                wide_cont: true,
            };
        }

        if c + width >= self.cols {
            self.cur_col = self.cols - 1;
            self.wrap_pending = self.autowrap;
        } else {
            self.cur_col = c + width;
            self.wrap_pending = false;
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if self.utf8_need > 0 {
                if (b & 0xc0) == 0x80 {
                    self.utf8_buf[self.utf8_len] = b;
                    self.utf8_len += 1;
                    if self.utf8_len == self.utf8_need {
                        let ch = std::str::from_utf8(&self.utf8_buf[..self.utf8_len])
                            .ok()
                            .and_then(|s| s.chars().next())
                            .unwrap_or('\u{fffd}');
                        self.utf8_len = 0;
                        self.utf8_need = 0;
                        self.put_char(ch);
                    }
                    continue;
                } else {
                    self.utf8_len = 0;
                    self.utf8_need = 0;
                }
            }
            self.step_byte(b);
        }
    }

    fn step_byte(&mut self, b: u8) {
        // Handle C0 controls even inside escape/CSI sequences (except OSC payload).
        if !matches!(self.state, ParseState::Osc { .. }) {
            match b {
                0x1b => {
                    self.state = ParseState::Esc;
                    return;
                }
                b'\r' => {
                    self.cur_col = 0;
                    self.wrap_pending = false;
                    return;
                }
                b'\n' | 0x0b | 0x0c => {
                    self.linefeed();
                    return;
                }
                0x08 => {
                    self.wrap_pending = false;
                    self.cur_col = self.cur_col.saturating_sub(1);
                    return;
                }
                b'\t' => {
                    self.wrap_pending = false;
                    let next = ((self.cur_col / 8) + 1) * 8;
                    self.cur_col = next.min(self.cols - 1);
                    return;
                }
                0x07 => {
                    self.bell = true;
                    return;
                }
                0x00..=0x06 | 0x0e..=0x1a | 0x1c..=0x1f => return,
                _ => {}
            }
        }

        let prev = std::mem::replace(&mut self.state, ParseState::Ground);
        match prev {
            ParseState::Ground => {
                if b < 0x80 {
                    if b >= 0x20 && b != 0x7f {
                        self.put_char(b as char);
                    }
                } else if (b & 0xe0) == 0xc0 {
                    self.utf8_buf[0] = b;
                    self.utf8_len = 1;
                    self.utf8_need = 2;
                } else if (b & 0xf0) == 0xe0 {
                    self.utf8_buf[0] = b;
                    self.utf8_len = 1;
                    self.utf8_need = 3;
                } else if (b & 0xf8) == 0xf0 {
                    self.utf8_buf[0] = b;
                    self.utf8_len = 1;
                    self.utf8_need = 4;
                }
            }
            ParseState::Esc => match b {
                b'[' => {
                    self.state = ParseState::Csi {
                        private: 0,
                        params: Vec::with_capacity(4),
                        cur: None,
                    };
                }
                b']' => {
                    self.state = ParseState::Osc {
                        buf: Vec::with_capacity(32),
                        esc_seen: false,
                    };
                }
                b'(' | b')' | b'*' | b'+' | b'#' => {
                    self.state = ParseState::EscCharset;
                }
                b'7' => {
                    self.saved_cursor = (self.cur_row, self.cur_col);
                }
                b'8' => {
                    self.cur_row = self.saved_cursor.0.min(self.rows - 1);
                    self.cur_col = self.saved_cursor.1.min(self.cols - 1);
                    self.wrap_pending = false;
                }
                b'D' => self.linefeed(),
                b'E' => {
                    self.cur_col = 0;
                    self.linefeed();
                }
                b'M' => self.reverse_index(),
                b'c' => self.full_reset(),
                _ => {}
            },
            ParseState::EscCharset => {}
            ParseState::Csi {
                mut private,
                mut params,
                mut cur,
            } => match b {
                b'?' | b'>' | b'!' if params.is_empty() && cur.is_none() => {
                    private = b;
                    self.state = ParseState::Csi {
                        private,
                        params,
                        cur,
                    };
                }
                b'0'..=b'9' => {
                    let v = cur
                        .unwrap_or(0)
                        .saturating_mul(10)
                        .saturating_add((b - b'0') as u16);
                    self.state = ParseState::Csi {
                        private,
                        params,
                        cur: Some(v),
                    };
                }
                b';' | b':' => {
                    params.push(cur.unwrap_or(0));
                    cur = None;
                    self.state = ParseState::Csi {
                        private,
                        params,
                        cur,
                    };
                }
                0x20..=0x2f => {
                    self.state = ParseState::Csi {
                        private,
                        params,
                        cur,
                    };
                }
                0x40..=0x7e => {
                    if let Some(v) = cur {
                        params.push(v);
                    }
                    self.dispatch_csi(private, &params, b);
                }
                _ => {}
            },
            ParseState::Osc { mut buf, esc_seen } => {
                if b == 0x07 || (esc_seen && b == b'\\') {
                    if esc_seen && buf.last() == Some(&0x1b) {
                        buf.pop();
                    }
                    self.dispatch_osc(&buf);
                } else if b == 0x1b {
                    buf.push(b);
                    self.state = ParseState::Osc {
                        buf,
                        esc_seen: true,
                    };
                } else {
                    if buf.len() < 512 {
                        buf.push(b);
                    }
                    self.state = ParseState::Osc {
                        buf,
                        esc_seen: false,
                    };
                }
            }
        }
    }

    fn full_reset(&mut self) {
        self.screen = vec![vec![Cell::default(); self.cols]; self.rows];
        self.alt_saved = None;
        self.cur_row = 0;
        self.cur_col = 0;
        self.wrap_pending = false;
        self.scroll_top = 0;
        self.scroll_bottom = self.rows - 1;
        self.cursor_visible = true;
        self.app_cursor_keys = false;
        self.autowrap = true;
        self.reset_sgr();
    }

    fn reset_sgr(&mut self) {
        self.fg = ColorSpec::DefaultFg;
        self.bg = ColorSpec::DefaultBg;
        self.bold = false;
        self.dim = false;
        self.inverse = false;
    }

    fn dispatch_osc(&mut self, raw: &[u8]) {
        let s = String::from_utf8_lossy(raw);
        if let Some((code, rest)) = s.split_once(';') {
            if matches!(code, "0" | "2") {
                let trimmed = rest.trim();
                if !trimmed.is_empty() {
                    self.title_change = Some(trimmed.to_string());
                }
            }
        }
    }

    fn dispatch_csi(&mut self, private: u8, params: &[u16], final_byte: u8) {
        let p0 = params.first().copied().unwrap_or(0) as usize;
        let n1 = p0.max(1);

        if private == b'?' {
            let set = final_byte == b'h';
            if !set && final_byte != b'l' {
                return;
            }
            for &mode in params {
                match mode {
                    1 => self.app_cursor_keys = set,
                    7 => self.autowrap = set,
                    25 => self.cursor_visible = set,
                    47 | 1047 | 1049 => {
                        if set && self.alt_saved.is_none() {
                            let saved = std::mem::replace(
                                &mut self.screen,
                                vec![vec![Cell::default(); self.cols]; self.rows],
                            );
                            self.alt_saved = Some((saved, self.cur_row, self.cur_col));
                            self.cur_row = 0;
                            self.cur_col = 0;
                            self.wrap_pending = false;
                        } else if !set {
                            if let Some((mut saved, sr, sc)) = self.alt_saved.take() {
                                saved.resize(self.rows, vec![Cell::default(); self.cols]);
                                for row in &mut saved {
                                    row.resize(self.cols, Cell::default());
                                }
                                self.screen = saved;
                                self.cur_row = sr.min(self.rows - 1);
                                self.cur_col = sc.min(self.cols - 1);
                                self.wrap_pending = false;
                            }
                        }
                    }
                    _ => {}
                }
            }
            return;
        }

        match final_byte {
            b'A' => {
                self.wrap_pending = false;
                self.cur_row = self.cur_row.saturating_sub(n1);
            }
            b'B' => {
                self.wrap_pending = false;
                self.cur_row = (self.cur_row + n1).min(self.rows - 1);
            }
            b'C' => {
                self.wrap_pending = false;
                self.cur_col = (self.cur_col + n1).min(self.cols - 1);
            }
            b'D' => {
                self.wrap_pending = false;
                self.cur_col = self.cur_col.saturating_sub(n1);
            }
            b'E' => {
                self.wrap_pending = false;
                self.cur_col = 0;
                self.cur_row = (self.cur_row + n1).min(self.rows - 1);
            }
            b'F' => {
                self.wrap_pending = false;
                self.cur_col = 0;
                self.cur_row = self.cur_row.saturating_sub(n1);
            }
            b'G' | b'`' => {
                self.wrap_pending = false;
                self.cur_col = n1.saturating_sub(1).min(self.cols - 1);
            }
            b'd' => {
                self.wrap_pending = false;
                self.cur_row = n1.saturating_sub(1).min(self.rows - 1);
            }
            b'H' | b'f' => {
                let row = params.first().copied().unwrap_or(1).max(1) as usize - 1;
                let col = params.get(1).copied().unwrap_or(1).max(1) as usize - 1;
                self.cur_row = row.min(self.rows - 1);
                self.cur_col = col.min(self.cols - 1);
                self.wrap_pending = false;
            }
            b'J' => {
                let blank = Cell::blank_with_bg(self.bg);
                match p0 {
                    0 => {
                        for c in self.cur_col..self.cols {
                            self.screen[self.cur_row][c] = blank;
                        }
                        for r in (self.cur_row + 1)..self.rows {
                            self.screen[r].fill(blank);
                        }
                    }
                    1 => {
                        for r in 0..self.cur_row {
                            self.screen[r].fill(blank);
                        }
                        for c in 0..=self.cur_col.min(self.cols - 1) {
                            self.screen[self.cur_row][c] = blank;
                        }
                    }
                    2 => {
                        for r in 0..self.rows {
                            self.screen[r].fill(blank);
                        }
                    }
                    3 => {
                        self.scrollback.clear();
                        self.scroll_offset = 0;
                        for r in 0..self.rows {
                            self.screen[r].fill(blank);
                        }
                    }
                    _ => {}
                }
            }
            b'K' => {
                let blank = Cell::blank_with_bg(self.bg);
                let row = &mut self.screen[self.cur_row];
                match p0 {
                    0 => row[self.cur_col..].fill(blank),
                    1 => row[..=self.cur_col.min(self.cols - 1)].fill(blank),
                    2 => row.fill(blank),
                    _ => {}
                }
            }
            b'L' => {
                if self.cur_row >= self.scroll_top && self.cur_row <= self.scroll_bottom {
                    let count = n1.min(self.scroll_bottom - self.cur_row + 1);
                    self.scroll_down_region(self.cur_row, self.scroll_bottom, count);
                }
            }
            b'M' => {
                if self.cur_row >= self.scroll_top && self.cur_row <= self.scroll_bottom {
                    let count = n1.min(self.scroll_bottom - self.cur_row + 1);
                    self.scroll_up_region(self.cur_row, self.scroll_bottom, count);
                }
            }
            b'P' => {
                let blank = Cell::blank_with_bg(self.bg);
                let row = &mut self.screen[self.cur_row];
                let count = n1.min(self.cols - self.cur_col);
                for _ in 0..count {
                    row.remove(self.cur_col);
                    row.push(blank);
                }
            }
            b'@' => {
                let blank = Cell::blank_with_bg(self.bg);
                let row = &mut self.screen[self.cur_row];
                let count = n1.min(self.cols - self.cur_col);
                for _ in 0..count {
                    row.insert(self.cur_col, blank);
                    row.pop();
                }
            }
            b'X' => {
                let blank = Cell::blank_with_bg(self.bg);
                let end = (self.cur_col + n1).min(self.cols);
                self.screen[self.cur_row][self.cur_col..end].fill(blank);
            }
            b'S' => self.scroll_up_region(self.scroll_top, self.scroll_bottom, n1),
            b'T' => self.scroll_down_region(self.scroll_top, self.scroll_bottom, n1),
            b'r' => {
                let top = params.first().copied().unwrap_or(1).max(1) as usize - 1;
                let bot = params
                    .get(1)
                    .copied()
                    .filter(|&v| v > 0)
                    .map_or(self.rows - 1, |v| (v as usize - 1).min(self.rows - 1));
                if top < bot {
                    self.scroll_top = top;
                    self.scroll_bottom = bot;
                    self.cur_row = 0;
                    self.cur_col = 0;
                    self.wrap_pending = false;
                }
            }
            b's' => {
                self.saved_cursor = (self.cur_row, self.cur_col);
            }
            b'u' => {
                self.cur_row = self.saved_cursor.0.min(self.rows - 1);
                self.cur_col = self.saved_cursor.1.min(self.cols - 1);
                self.wrap_pending = false;
            }
            b'n' => {
                if p0 == 6 {
                    let reply = format!("\x1b[{};{}R", self.cur_row + 1, self.cur_col + 1);
                    self.pending_reply.extend_from_slice(reply.as_bytes());
                } else if p0 == 5 {
                    self.pending_reply.extend_from_slice(b"\x1b[0n");
                }
            }
            b'c' if private == 0 => {
                self.pending_reply.extend_from_slice(b"\x1b[?6c");
            }
            b'm' => self.apply_sgr(params),
            _ => {}
        }
    }

    fn apply_sgr(&mut self, params: &[u16]) {
        if params.is_empty() {
            self.reset_sgr();
            return;
        }
        let mut i = 0;
        while i < params.len() {
            match params[i] {
                0 => self.reset_sgr(),
                1 => {
                    self.bold = true;
                    self.dim = false;
                }
                2 => {
                    self.dim = true;
                    self.bold = false;
                }
                7 => self.inverse = true,
                22 => {
                    self.bold = false;
                    self.dim = false;
                }
                27 => self.inverse = false,
                30..=37 => self.fg = ColorSpec::Ansi((params[i] - 30) as u8),
                39 => self.fg = ColorSpec::DefaultFg,
                40..=47 => self.bg = ColorSpec::Ansi((params[i] - 40) as u8),
                49 => self.bg = ColorSpec::DefaultBg,
                90..=97 => self.fg = ColorSpec::Ansi((params[i] - 90 + 8) as u8),
                100..=107 => self.bg = ColorSpec::Ansi((params[i] - 100 + 8) as u8),
                38 | 48 => {
                    let is_fg = params[i] == 38;
                    if let Some(&mode) = params.get(i + 1) {
                        if mode == 5 {
                            if let Some(&idx) = params.get(i + 2) {
                                let spec = ColorSpec::Ansi((idx & 0xff) as u8);
                                if is_fg {
                                    self.fg = spec;
                                } else {
                                    self.bg = spec;
                                }
                            }
                            i += 3;
                            continue;
                        } else if mode == 2 {
                            let r = params.get(i + 2).copied().unwrap_or(0).min(255) as u32;
                            let g = params.get(i + 3).copied().unwrap_or(0).min(255) as u32;
                            let b = params.get(i + 4).copied().unwrap_or(0).min(255) as u32;
                            let spec = ColorSpec::Rgb((r << 16) | (g << 8) | b);
                            if is_fg {
                                self.fg = spec;
                            } else {
                                self.bg = spec;
                            }
                            i += 5;
                            continue;
                        }
                    }
                }
                _ => {}
            }
            i += 1;
        }
    }

    #[allow(dead_code)]
    fn view_row(&self, vis_row: usize) -> &[Cell] {
        let total_sb = self.scrollback.len();
        let top_global = total_sb.saturating_sub(self.scroll_offset);
        let idx = top_global + vis_row;
        self.global_row(idx)
    }

    fn global_row(&self, idx: usize) -> &[Cell] {
        let total_sb = self.scrollback.len();
        if idx < total_sb {
            &self.scrollback[idx]
        } else {
            &self.screen[(idx - total_sb).min(self.rows - 1)]
        }
    }
}

struct Pty {
    master_fd: i32,
    child_pid: i32,
}

fn shell_environment(shell: &str, workdir: &Path) -> Vec<CString> {
    use std::os::unix::ffi::OsStrExt;
    // Build before fork, retaining non-UTF8 entries and all session variables.
    let mut env: std::collections::BTreeMap<_, _> = std::env::vars_os().collect();
    env.insert("SHELL".into(), shell.into());
    env.insert("PWD".into(), workdir.into());
    env.insert("TERM".into(), "xterm-256color".into());
    env.insert("COLORTERM".into(), "truecolor".into());
    let prompt = match shell.rsplit('/').next() {
        Some("bash") => r"\u@\h:\w\$ ",
        Some("zsh") => "%n@%m:%~%# ",
        Some("sh" | "dash" | "ash") => {
            if unsafe { libc::geteuid() } == 0 {
                "${USER}@${HOSTNAME}:${PWD}# "
            } else {
                "${USER}@${HOSTNAME}:${PWD}$ "
            }
        }
        _ => "",
    };
    if !prompt.is_empty() {
        env.entry("PS1".into()).or_insert_with(|| prompt.into());
        env.entry("PS2".into()).or_insert_with(|| "> ".into());
    }
    env.into_iter()
        .map(|(mut name, value)| {
            name.push("=");
            name.push(value);
            CString::new(name.as_bytes()).expect("environment cannot contain NUL")
        })
        .collect()
}

/// Login shell of `name`, provided the account really belongs to `uid`.
fn account_shell(name: &str, uid: u32) -> Option<String> {
    let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
    passwd.lines().find_map(|line| {
        let fields: Vec<&str> = line.split(':').collect();
        (fields.len() == 7
            && fields[0] == name
            && fields[2].parse() == Ok(uid)
            && !fields[6].is_empty())
        .then(|| fields[6].to_string())
    })
}

impl Pty {
    fn spawn(
        workdir: &Path,
        rows: u16,
        cols: u16,
        xpixel: u16,
        ypixel: u16,
    ) -> std::result::Result<Self, String> {
        let uid = unsafe { libc::getuid() };
        let shell = std::env::var("USER")
            .ok()
            .and_then(|name| account_shell(&name, uid))
            .or_else(|| std::env::var("SHELL").ok().filter(|s| !s.is_empty()))
            .unwrap_or_else(|| "/bin/sh".into());
        let path = Path::new(&shell);
        if !path.is_absolute() || !path.is_file() {
            return Err(format!("账户的 Shell 无效：{shell}"));
        }
        let sh_path = CString::new(shell.as_bytes()).map_err(|e| e.to_string())?;
        let sh_arg0 = CString::new(path.file_name().unwrap().as_encoded_bytes())
            .map_err(|e| e.to_string())?;
        let ptmx = CString::new("/dev/ptmx").unwrap();
        let master_fd = unsafe {
            libc::open(
                ptmx.as_ptr(),
                libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
            )
        };
        if master_fd < 0 {
            return Err(format!("open(/dev/ptmx): {}", io::Error::last_os_error()));
        }

        let unlock: libc::c_int = 0;
        if unsafe { libc::ioctl(master_fd, TIOCSPTLCK_REQ as _, &unlock) } < 0 {
            let err = io::Error::last_os_error();
            unsafe { libc::close(master_fd) };
            return Err(format!("TIOCSPTLCK: {err}"));
        }

        let mut ptn: u32 = 0;
        if unsafe { libc::ioctl(master_fd, TIOCGPTN_REQ as _, &mut ptn) } < 0 {
            let err = io::Error::last_os_error();
            unsafe { libc::close(master_fd) };
            return Err(format!("TIOCGPTN: {err}"));
        }

        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: xpixel,
            ws_ypixel: ypixel,
        };
        unsafe {
            libc::ioctl(master_fd, TIOCSWINSZ_REQ as _, &ws);
        }

        let slave_c =
            CString::new(format!("/dev/pts/{ptn}")).map_err(|e| format!("pts path: {e}"))?;
        let dir_str = if workdir.is_dir() {
            workdir.to_string_lossy().into_owned()
        } else {
            std::env::var("HOME").unwrap_or_else(|_| "/".to_string())
        };
        let env_strings = shell_environment(&shell, Path::new(&dir_str));
        let workdir_c = CString::new(dir_str).unwrap_or_else(|_| CString::new("/").unwrap());
        let mut env_ptrs: Vec<*const libc::c_char> =
            env_strings.iter().map(|s| s.as_ptr()).collect();
        env_ptrs.push(std::ptr::null());
        let argv_ptrs: [*const libc::c_char; 2] = [sh_arg0.as_ptr(), std::ptr::null()];

        let pid = unsafe { libc::fork() };
        if pid < 0 {
            let err = io::Error::last_os_error();
            unsafe { libc::close(master_fd) };
            return Err(format!("fork: {err}"));
        }

        if pid == 0 {
            unsafe {
                libc::setsid();
                let slave_fd = libc::open(slave_c.as_ptr(), libc::O_RDWR | libc::O_NOCTTY);
                if slave_fd < 0 {
                    libc::_exit(127);
                }
                if libc::ioctl(slave_fd, TIOCSCTTY_REQ as _, 0 as libc::c_int) < 0 {
                    libc::ioctl(slave_fd, TIOCSCTTY_REQ as _, 1 as libc::c_int);
                }
                libc::dup2(slave_fd, 0);
                libc::dup2(slave_fd, 1);
                libc::dup2(slave_fd, 2);
                if slave_fd > 2 {
                    libc::close(slave_fd);
                }
                libc::close(master_fd);
                for fd in 3..64 {
                    libc::close(fd);
                }
                for sig in [
                    libc::SIGINT,
                    libc::SIGQUIT,
                    libc::SIGTSTP,
                    libc::SIGTTIN,
                    libc::SIGTTOU,
                    libc::SIGCHLD,
                    libc::SIGPIPE,
                ] {
                    libc::signal(sig, libc::SIG_DFL);
                }
                libc::chdir(workdir_c.as_ptr());
                libc::execve(sh_path.as_ptr(), argv_ptrs.as_ptr(), env_ptrs.as_ptr());
                libc::_exit(127);
            }
        }

        unsafe {
            let flags = libc::fcntl(master_fd, libc::F_GETFL);
            if flags >= 0 {
                libc::fcntl(master_fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
        }

        Ok(Self {
            master_fd,
            child_pid: pid,
        })
    }

    fn resize(&self, rows: u16, cols: u16, xpixel: u16, ypixel: u16) {
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: xpixel,
            ws_ypixel: ypixel,
        };
        unsafe {
            libc::ioctl(self.master_fd, TIOCSWINSZ_REQ as _, &ws);
        }
    }

    fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        let rc = unsafe {
            libc::read(
                self.master_fd,
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
            )
        };
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(rc as usize)
        }
    }

    fn write_all(&self, mut data: &[u8]) {
        while !data.is_empty() {
            let rc = unsafe {
                libc::write(
                    self.master_fd,
                    data.as_ptr() as *const libc::c_void,
                    data.len(),
                )
            };
            if rc > 0 {
                data = &data[rc as usize..];
            } else {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
        }
    }

    fn child_exited(&mut self) -> bool {
        if self.child_pid <= 0 {
            return true;
        }
        let mut status: libc::c_int = 0;
        let rc = unsafe { libc::waitpid(self.child_pid, &mut status, libc::WNOHANG) };
        if rc == self.child_pid {
            self.child_pid = -1;
            true
        } else {
            false
        }
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        if self.master_fd >= 0 {
            unsafe {
                libc::close(self.master_fd);
            }
            self.master_fd = -1;
        }
        if self.child_pid > 0 {
            unsafe {
                libc::kill(self.child_pid, libc::SIGHUP);
                let mut status: libc::c_int = 0;
                libc::waitpid(self.child_pid, &mut status, libc::WNOHANG);
            }
            self.child_pid = -1;
        }
    }
}

fn key_to_pty_bytes(key: &Key, app_cursor: bool) -> Option<Vec<u8>> {
    if key.is_modifier() {
        return None;
    }
    if let Some(ctrl) = key.ctrl_byte() {
        return Some(vec![ctrl]);
    }
    if key.is_escape() {
        return Some(vec![0x1b]);
    }
    if key.is_enter() {
        return Some(vec![b'\r']);
    }
    if key.is_backspace() {
        return Some(vec![0x7f]);
    }
    if key.is_tab() {
        return Some(if key.shift() {
            b"\x1b[Z".to_vec()
        } else {
            vec![b'\t']
        });
    }
    if key.is_delete() {
        return Some(b"\x1b[3~".to_vec());
    }
    if key.is_home() {
        return Some(if app_cursor {
            b"\x1bOH".to_vec()
        } else {
            b"\x1b[H".to_vec()
        });
    }
    if key.is_end() {
        return Some(if app_cursor {
            b"\x1bOF".to_vec()
        } else {
            b"\x1b[F".to_vec()
        });
    }
    if key.is_page_up() {
        return Some(b"\x1b[5~".to_vec());
    }
    if key.is_page_down() {
        return Some(b"\x1b[6~".to_vec());
    }
    if let Some(dir) = key.arrow() {
        let seq: &[u8] = match (dir, app_cursor) {
            (0, false) => b"\x1b[D",
            (0, true) => b"\x1bOD",
            (1, false) => b"\x1b[A",
            (1, true) => b"\x1bOA",
            (2, false) => b"\x1b[C",
            (2, true) => b"\x1bOC",
            (_, false) => b"\x1b[B",
            (_, true) => b"\x1bOB",
        };
        return Some(seq.to_vec());
    }
    if let Some(ch) = key.text() {
        let mut out = Vec::with_capacity(5);
        if key.alt() {
            out.push(0x1b);
        }
        let mut buf = [0u8; 4];
        out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
        return Some(out);
    }
    None
}

#[derive(Clone, Copy)]
struct TermMetrics {
    font_px: f32,
    cell_w: i32,
    cell_h: i32,
    baseline_off: f32,
}

fn compute_metrics(text: &mut TextRenderer, font_size: i32) -> TermMetrics {
    // Whole pixel sizes keep stems on the pixel grid. DejaVu Sans Mono spans
    // 0.928em above and 0.236em below the baseline; centre that box in a
    // row with a little leading so Han glyphs from the CJK fallback fit too.
    let font_px = font_size.clamp(11, 20) as f32;
    let cell_h = ((font_px * 1.3).round() as i32).max(15);
    let baseline_off = (cell_h as f32 * 0.5 + font_px * 0.346).round();
    let cell_w = text.mono_advance(font_px).round().max(7.0) as i32;
    TermMetrics {
        font_px,
        cell_w,
        cell_h,
        baseline_off,
    }
}

fn content_rect(theme: &Theme, win_w: i32, win_h: i32) -> Rect {
    let bw = theme.window_border_width();
    let th = theme.titlebar_height();
    Rect::new(bw, th, (win_w - bw * 2).max(1), (win_h - th - bw).max(1))
}

fn calc_grid(content: Rect, cell_w: i32, cell_h: i32) -> (usize, usize) {
    let usable_w = (content.w - PAD_X * 2 - SCROLLBAR_W).max(cell_w * 10);
    let usable_h = (content.h - PAD_Y * 2).max(cell_h * 3);
    let cols = (usable_w / cell_w).max(10) as usize;
    let rows = (usable_h / cell_h).max(3) as usize;
    (cols, rows)
}

fn term_scrollbar_track(content: Rect) -> Rect {
    Rect::new(
        content.right() - SCROLLBAR_W - 2,
        content.y + 2,
        SCROLLBAR_W,
        (content.h - 4).max(8),
    )
}

fn term_is_at_bottom(vt: &VtTerm, scroll: &ui::SmoothScroll, cell_h: i32) -> bool {
    let max_off = (vt.scrollback.len() as i32 * cell_h) as f32;
    max_off <= 0.0 || scroll.target() >= max_off - 2.0
}

fn sync_term_scroll(
    vt: &mut VtTerm,
    scroll: &mut ui::SmoothScroll,
    content: Rect,
    cell_h: i32,
    snap_bottom: bool,
) {
    let ch = cell_h.max(1);
    let vp_h = (vt.rows as i32 * ch).max(ch) as f32;
    let total_h = ((vt.scrollback.len() + vt.rows) as i32 * ch) as f32;
    let max_off = (total_h - vp_h).max(0.0);
    scroll.set_bounds(vp_h, total_h, term_scrollbar_track(content));
    if snap_bottom {
        scroll.snap_to(max_off);
        vt.scroll_offset = 0;
    } else {
        vt.scroll_offset = ((max_off - scroll.offset()).max(0.0) / ch as f32).round() as usize;
    }
}

fn run(argument: Option<&str>) -> Result<()> {
    let mut app = App::new("终端", Icon::Terminal, 820, 520)?;
    app.min_width = 420;
    app.min_height = 240;
    app.set_content_cursor(CursorKind::Text);
    app.set_ime_focus(true);

    let mut metrics = compute_metrics(&mut app.text, app.config.term_font_size);
    let (init_cols, init_rows) = calc_grid(app.content(), metrics.cell_w, metrics.cell_h);
    let mut vt = VtTerm::new(init_cols, init_rows, app.config.term_scrollback_lines);
    let mut term_scroll = ui::SmoothScroll::new("term_scroll");
    let mut selection: Option<(usize, usize)> = None;
    let mut selecting = false;
    let mut last_bell = Instant::now() - Duration::from_secs(1);

    let workdir = argument
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("/"));

    let mut pty = match Pty::spawn(
        &workdir,
        init_rows as u16,
        init_cols as u16,
        (init_cols as i32 * metrics.cell_w) as u16,
        (init_rows as i32 * metrics.cell_h) as u16,
    ) {
        Ok(pty) => Some(pty),
        Err(err) => {
            vt.feed(format!("\x1b[1;31m无法打开 /dev/ptmx：{err}\x1b[0m\r\n").as_bytes());
            None
        }
    };
    sync_term_scroll(
        &mut vt,
        &mut term_scroll,
        app.content(),
        metrics.cell_h,
        true,
    );

    let mut read_buf = [0u8; 8192];
    loop {
        if app.close {
            break;
        }

        let extra_fd = pty.as_ref().map(|p| p.master_fd);
        let (events, pty_ready) = app.pump_with_fd(extra_fd, 60)?;

        if pty_ready || pty.is_some() {
            let was_at_bottom = term_is_at_bottom(&vt, &term_scroll, metrics.cell_h);
            let mut fed_bytes = false;
            let mut eof = false;
            if let Some(p) = &pty {
                loop {
                    match p.read(&mut read_buf) {
                        Ok(0) => {
                            eof = true;
                            break;
                        }
                        Ok(n) => {
                            selection = None;
                            selecting = false;
                            vt.feed(&read_buf[..n]);
                            fed_bytes = true;
                            if !vt.pending_reply.is_empty() {
                                p.write_all(&vt.pending_reply);
                                vt.pending_reply.clear();
                            }
                            app.needs_redraw = true;
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => {
                            eof = true;
                            break;
                        }
                    }
                }
            }
            if fed_bytes {
                sync_term_scroll(
                    &mut vt,
                    &mut term_scroll,
                    app.content(),
                    metrics.cell_h,
                    was_at_bottom,
                );
            }
            if std::mem::take(&mut vt.bell) && last_bell.elapsed() >= Duration::from_millis(250) {
                last_bell = Instant::now();
                spui_ui::sound::play(&app.config, spui_ui::sound::SystemSound::Alert);
            }
            if let Some(new_title) = vt.title_change.take() {
                app.title = new_title;
                let _ = app.x.set_title(app.win, &app.title);
                app.needs_redraw = true;
            }
            if eof || pty.as_mut().is_some_and(Pty::child_exited) {
                app.request_close();
                break;
            }
        }

        for event in events {
            let content = app.content();
            match event {
                UiEvent::Close => app.request_close(),
                UiEvent::Expose => app.needs_redraw = true,
                UiEvent::ConfigChanged => {
                    let was_at_bottom = term_is_at_bottom(&vt, &term_scroll, metrics.cell_h);
                    metrics = compute_metrics(&mut app.text, app.config.term_font_size);
                    vt.set_max_scrollback(app.config.term_scrollback_lines);
                    let (cols, rows) = calc_grid(content, metrics.cell_w, metrics.cell_h);
                    if cols != vt.cols || rows != vt.rows {
                        vt.resize(cols, rows);
                        if let Some(p) = &pty {
                            p.resize(
                                rows as u16,
                                cols as u16,
                                (cols as i32 * metrics.cell_w) as u16,
                                (rows as i32 * metrics.cell_h) as u16,
                            );
                        }
                    }
                    sync_term_scroll(
                        &mut vt,
                        &mut term_scroll,
                        content,
                        metrics.cell_h,
                        was_at_bottom,
                    );
                    app.needs_redraw = true;
                }
                UiEvent::Configure { .. } => {
                    selection = None;
                    selecting = false;
                    let was_at_bottom = term_is_at_bottom(&vt, &term_scroll, metrics.cell_h);
                    let (cols, rows) = calc_grid(content, metrics.cell_w, metrics.cell_h);
                    if cols != vt.cols || rows != vt.rows {
                        vt.resize(cols, rows);
                        if let Some(p) = &pty {
                            p.resize(
                                rows as u16,
                                cols as u16,
                                (cols as i32 * metrics.cell_w) as u16,
                                (rows as i32 * metrics.cell_h) as u16,
                            );
                        }
                    }
                    sync_term_scroll(
                        &mut vt,
                        &mut term_scroll,
                        content,
                        metrics.cell_h,
                        was_at_bottom,
                    );
                    app.needs_redraw = true;
                }
                UiEvent::Motion { x, y, .. } => {
                    if selecting && let Some((_, end)) = &mut selection {
                        *end = cell_index(&vt, content, &term_scroll, metrics, x, y);
                        app.needs_redraw = true;
                    }
                    if term_scroll.handle_motion(x, y) {
                        app.needs_redraw = true;
                    }
                    app.set_content_cursor(
                        if term_scroll.is_hovered() || term_scroll.is_dragging() {
                            CursorKind::Pointer
                        } else {
                            CursorKind::Text
                        },
                    );
                }
                UiEvent::Button {
                    x, y, button, down, ..
                } => {
                    if term_scroll.handle_button(x, y, button, down) {
                        app.set_content_cursor(
                            if term_scroll.is_hovered() || term_scroll.is_dragging() {
                                CursorKind::Pointer
                            } else {
                                CursorKind::Text
                            },
                        );
                        app.needs_redraw = true;
                    } else if button == 1 {
                        selecting = down && content.contains(x, y);
                        if selecting {
                            let at = cell_index(&vt, content, &term_scroll, metrics, x, y);
                            selection = Some((at, at));
                        } else if let Some((a, b)) = selection
                            && a != b
                        {
                            app.offer_selection(selected_text(&vt, a, b), false)?;
                        }
                        app.needs_redraw = true;
                    }
                }
                UiEvent::Wheel { delta, .. } => {
                    sync_term_scroll(&mut vt, &mut term_scroll, content, metrics.cell_h, false);
                    if term_scroll.wheel(delta as f32 * metrics.cell_h as f32) {
                        app.needs_redraw = true;
                    }
                }
                UiEvent::CommitText(s) => {
                    if !s.is_empty() {
                        if !term_is_at_bottom(&vt, &term_scroll, metrics.cell_h)
                            || vt.scroll_offset != 0
                        {
                            sync_term_scroll(
                                &mut vt,
                                &mut term_scroll,
                                content,
                                metrics.cell_h,
                                true,
                            );
                            app.needs_redraw = true;
                        }
                        if let Some(p) = &pty {
                            p.write_all(s.as_bytes());
                        }
                    }
                }
                UiEvent::Preedit(_) => app.needs_redraw = true,
                UiEvent::Key(key) => {
                    if key.control()
                        && key.shift()
                        && matches!(key.sym, 67 | 99)
                        && let Some((a, b)) = selection
                        && a != b
                    {
                        app.offer_selection(selected_text(&vt, a, b), true)?;
                        continue;
                    }
                    if key.shift() && key.is_page_up() {
                        sync_term_scroll(&mut vt, &mut term_scroll, content, metrics.cell_h, false);
                        let step =
                            (vt.rows.saturating_sub(2).max(1) as i32 * metrics.cell_h) as f32;
                        term_scroll.animate_to(term_scroll.target() - step, ui::MOTION_SCROLL);
                        app.needs_redraw = true;
                    } else if key.shift() && key.is_page_down() {
                        sync_term_scroll(&mut vt, &mut term_scroll, content, metrics.cell_h, false);
                        let step =
                            (vt.rows.saturating_sub(2).max(1) as i32 * metrics.cell_h) as f32;
                        term_scroll.animate_to(term_scroll.target() + step, ui::MOTION_SCROLL);
                        app.needs_redraw = true;
                    } else if let Some(bytes) = key_to_pty_bytes(&key, vt.app_cursor_keys) {
                        if !term_is_at_bottom(&vt, &term_scroll, metrics.cell_h)
                            || vt.scroll_offset != 0
                        {
                            sync_term_scroll(
                                &mut vt,
                                &mut term_scroll,
                                content,
                                metrics.cell_h,
                                true,
                            );
                            app.needs_redraw = true;
                        }
                        if let Some(p) = &pty {
                            p.write_all(&bytes);
                        }
                    }
                }
            }
        }

        if app.needs_redraw {
            let colors = Colors::new(app.theme, app.config.term_palette);
            let caret = draw_terminal(
                &mut app.canvas,
                &mut app.text,
                &colors,
                selection
                    .filter(|(a, b)| a != b)
                    .map(|(a, b)| a.min(b)..=a.max(b)),
                &vt,
                &mut term_scroll,
                metrics,
                app.config.term_cursor_style,
                app.active,
                &app.ime_preedit,
            );
            if let Some(c) = caret {
                app.set_ime_spot(c);
            }
            app.draw_chrome_with(&colors.theme);
            app.present()?;
        }
    }
    Ok(())
}

fn cell_index(
    vt: &VtTerm,
    body: Rect,
    scroll: &ui::SmoothScroll,
    m: TermMetrics,
    x: i32,
    y: i32,
) -> usize {
    let row = ((y - body.y - PAD_Y + scroll.offset_i32()) / m.cell_h)
        .clamp(0, (vt.scrollback.len() + vt.rows - 1) as i32) as usize;
    let col = ((x - body.x - PAD_X) / m.cell_w).clamp(0, vt.cols as i32 - 1) as usize;
    let cont = vt.global_row(row).get(col).is_some_and(|c| c.wide_cont);
    row * vt.cols + col.saturating_sub(usize::from(cont))
}

fn selected_text(vt: &VtTerm, a: usize, b: usize) -> String {
    let (start, end) = (a.min(b), a.max(b));
    let mut out = String::new();
    for row in start / vt.cols..=end / vt.cols {
        if row != start / vt.cols {
            out.push('\n');
        }
        for (i, c) in vt.global_row(row).iter().take(vt.cols).enumerate() {
            if (start..=end).contains(&(row * vt.cols + i)) && !c.wide_cont {
                out.push(c.ch);
            }
        }
        out.truncate(out.trim_end_matches(' ').len());
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn draw_terminal(
    canvas: &mut Canvas,
    text: &mut TextRenderer,
    colors: &Colors,
    selection: Option<std::ops::RangeInclusive<usize>>,
    vt: &VtTerm,
    scroll: &mut ui::SmoothScroll,
    metrics: TermMetrics,
    cursor_style: CursorStyle,
    window_active: bool,
    ime_preedit: &str,
) -> Option<Rect> {
    let cell_w = metrics.cell_w;
    let cell_h = metrics.cell_h;
    let font_px = metrics.font_px;
    let w = canvas.width as i32;
    let h = canvas.height as i32;
    let theme = &colors.theme;
    let default_bg = theme.input_bg;
    let body = content_rect(theme, w, h);
    canvas.fill(body, default_bg);
    if theme.is_win98() {
        ui::sunken_bevel(canvas, theme, body);
    } else if theme.is_vortexglass() {
        canvas.fill_alpha(
            Rect::new(body.x, body.y, body.w, 1),
            spui_ui::draw::mix(default_bg, 0xffffff, 0.24),
            if window_active { 0.55 } else { 0.28 },
        );
        canvas.border_1px(body, theme.panel_border);
    }

    let origin_x = body.x + PAD_X;
    let origin_y = body.y + PAD_Y;
    let total_sb = vt.scrollback.len();
    let total_rows = total_sb + vt.rows;
    let vp_h = (vt.rows as i32 * cell_h).max(cell_h) as f32;
    let total_h = (total_rows as i32 * cell_h) as f32;
    let track = term_scrollbar_track(body);
    scroll.set_bounds(vp_h, total_h, track);

    let scroll_px = scroll
        .offset_i32()
        .clamp(0, (total_sb as i32 * cell_h).max(0));
    let first_row = (scroll_px / cell_h).clamp(0, total_rows.saturating_sub(1) as i32) as usize;
    let content_clip = Rect::new(body.x, body.y, (body.w - SCROLLBAR_W - 2).max(1), body.h);
    let vis_span = ((content_clip.h + cell_h - 1) / cell_h + 2).max(2) as usize;

    let mut caret_rect = None;
    canvas.with_clip(content_clip, |c| {
        for row_idx in first_row..(first_row + vis_span).min(total_rows) {
            let line = vt.global_row(row_idx);
            let row_y = origin_y + row_idx as i32 * cell_h - scroll_px;
            if row_y >= body.bottom() {
                break;
            }

            // Coalesce contiguous non-default background runs per row.
            let mut col = 0;
            while col < vt.cols && col < line.len() {
                let cell = line[col];
                let cell_bg = if cell.inverse {
                    cell.fg.resolve(colors, cell.bold)
                } else {
                    cell.bg.resolve(colors, false)
                };
                if cell_bg != default_bg {
                    let start = col;
                    col += 1;
                    while col < vt.cols && col < line.len() {
                        let next = line[col];
                        let next_bg = if next.inverse {
                            next.fg.resolve(colors, next.bold)
                        } else {
                            next.bg.resolve(colors, false)
                        };
                        if next_bg != cell_bg {
                            break;
                        }
                        col += 1;
                    }
                    c.fill(
                        Rect::new(
                            origin_x + start as i32 * cell_w,
                            row_y,
                            (col - start) as i32 * cell_w,
                            cell_h,
                        ),
                        cell_bg,
                    );
                } else {
                    col += 1;
                }
            }

            // Draw foreground glyphs.
            let baseline = row_y as f32 + metrics.baseline_off;
            let mut buf = [0u8; 4];
            for (c_idx, cell) in line.iter().take(vt.cols).enumerate() {
                let selected = selection
                    .as_ref()
                    .is_some_and(|s| s.contains(&(row_idx * vt.cols + c_idx)));
                if selected && !cell.wide_cont {
                    c.fill(
                        Rect::new(
                            origin_x + c_idx as i32 * cell_w,
                            row_y,
                            cell_w * char_display_width(cell.ch) as i32,
                            cell_h,
                        ),
                        theme.selection_bg,
                    );
                }
                if cell.wide_cont || cell.ch == ' ' {
                    continue;
                }
                let mut fg = if selected {
                    theme.selection_text
                } else if cell.inverse {
                    cell.bg.resolve(colors, false)
                } else {
                    cell.fg.resolve(colors, cell.bold)
                };
                if cell.dim {
                    fg = spui_ui::draw::mix(fg, default_bg, 0.38);
                }
                let face = if cell.bold {
                    Face::MonoBold
                } else {
                    Face::Mono
                };
                let s = cell.ch.encode_utf8(&mut buf);
                // A fallback glyph rarely matches the cell pitch: centre it
                // in the cells it owns, as VTE and Konsole do.
                let span = cell_w * char_display_width(cell.ch).max(1) as i32;
                let advance = text.glyph(face, cell.ch, font_px).advance;
                let pad = ((span as f32 - advance) * 0.5).max(0.0).round();
                text.draw(
                    c,
                    s,
                    (origin_x + c_idx as i32 * cell_w) as f32 + pad,
                    baseline,
                    font_px,
                    fg,
                    face,
                );
            }
        }

        // Draw cursor relative to live screen rows.
        if vt.cur_row < vt.rows && vt.cur_col < vt.cols {
            let cur_cell = vt.screen[vt.cur_row][vt.cur_col];
            let cur_w = if !cur_cell.wide_cont && char_display_width(cur_cell.ch) == 2 {
                cell_w * 2
            } else {
                cell_w
            };
            let cx = origin_x + vt.cur_col as i32 * cell_w;
            let cy = origin_y + (total_sb + vt.cur_row) as i32 * cell_h - scroll_px;
            caret_rect = Some(Rect::new(cx, cy, cur_w, cell_h));
            if vt.cursor_visible && cy + cell_h > body.y && cy < body.bottom() {
                let cursor_color = theme.accent;
                match cursor_style {
                    CursorStyle::Beam => {
                        let thickness = if window_active { 2 } else { 1 };
                        c.fill(Rect::new(cx, cy + 2, thickness, cell_h - 4), cursor_color);
                    }
                    CursorStyle::Underline => {
                        let thickness = if window_active { 2 } else { 1 };
                        c.fill(
                            Rect::new(cx, cy + cell_h - 3, cur_w, thickness),
                            cursor_color,
                        );
                    }
                    CursorStyle::Block => {
                        let cursor_rect = Rect::new(cx, cy + 1, cur_w, cell_h - 2);
                        if window_active {
                            c.fill(cursor_rect, cursor_color);
                            if cur_cell.ch != ' ' && !cur_cell.wide_cont {
                                let mut buf = [0u8; 4];
                                let s = cur_cell.ch.encode_utf8(&mut buf);
                                text.draw(
                                    c,
                                    s,
                                    cx as f32,
                                    cy as f32 + metrics.baseline_off,
                                    font_px,
                                    default_bg,
                                    Face::Mono,
                                );
                            }
                        } else {
                            c.border_1px(cursor_rect, cursor_color);
                        }
                    }
                }
            }
            if window_active
                && !ime_preedit.is_empty()
                && cy + cell_h > body.y
                && cy < body.bottom()
            {
                let pre_w = text
                    .measure(ime_preedit, font_px, Face::Mono)
                    .ceil()
                    .max(4.0) as i32;
                let pill_w = (pre_w + 6).min((content_clip.w - 4).max(16));
                let pill_x = cx.clamp(
                    body.x + 2,
                    (content_clip.right() - pill_w - 2).max(body.x + 2),
                );
                let pill_r = Rect::new(pill_x, cy, pill_w, cell_h);
                c.fill(pill_r, theme.input_bg);
                c.fill(
                    Rect::new(pill_r.x, pill_r.bottom() - 2, pill_r.w, 2),
                    theme.accent,
                );
                text.draw(
                    c,
                    ime_preedit,
                    (pill_r.x + 3) as f32,
                    cy as f32 + metrics.baseline_off,
                    font_px,
                    theme.text,
                    Face::Mono,
                );
                caret_rect = Some(Rect::new(pill_r.right(), cy, 2, cell_h));
            }
        }
    });

    scroll.draw_v(canvas, theme, track, vp_h, total_h);
    caret_rect
}

fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().collect();
    match run(args.get(1).map(String::as_str)) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("spui-term: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_switch_preserves_extended_colors_and_wide_selection() {
        for palette in TerminalPalette::ALL {
            let colors = Colors::new(Theme::dark(), palette);
            assert_ne!(colors.theme.text, colors.theme.input_bg);
            assert_eq!(ColorSpec::Ansi(196).resolve(&colors, false), 0xff0000);
            assert_eq!(ColorSpec::Rgb(0x123456).resolve(&colors, true), 0x123456);
        }
        let mut vt = VtTerm::new(40, 10, 100);
        vt.feed("Hi世界\r\nnext".as_bytes());
        assert_eq!(selected_text(&vt, 43, 2), "世界\nnext");
    }

    #[test]
    fn vt_ansi_colors_cursor_and_split_utf8() {
        let mut vt = VtTerm::new(40, 10, 1000);
        // Feed split UTF-8 ("中文") and SGR colors + cursor motion.
        let payload = "\x1b[1;32mroot@spaceos\x1b[0m:~$ echo 中文\r\nOK";
        for chunk in payload.as_bytes().chunks(3) {
            vt.feed(chunk);
        }
        assert_eq!(vt.screen[0][0].ch, 'r');
        assert!(vt.screen[0][0].bold);
        assert_eq!(vt.screen[0][0].fg, ColorSpec::Ansi(2));
        // Wide CJK cells occupy 2 columns with wide_cont on the trailing half.
        let zhong_col = vt.screen[0].iter().position(|c| c.ch == '中').unwrap();
        assert!(vt.screen[0][zhong_col + 1].wide_cont);
        assert_eq!(vt.screen[0][zhong_col + 2].ch, '文');
        assert_eq!(vt.screen[1][0].ch, 'O');
        assert_eq!(vt.screen[1][1].ch, 'K');
    }

    #[test]
    fn escape_and_shift_translate_cleanly_to_pty() {
        let esc = Key {
            code: 9,
            state: 0,
            sym: 0xff1b,
        };
        assert_eq!(key_to_pty_bytes(&esc, false), Some(vec![0x1b]));

        let shift_l = Key {
            code: 50,
            state: 0,
            sym: 0xffe1,
        };
        assert_eq!(key_to_pty_bytes(&shift_l, false), None);

        let ctrl_c = Key {
            code: 54,
            state: 4,
            sym: b'c' as u32,
        };
        assert_eq!(key_to_pty_bytes(&ctrl_c, false), Some(vec![0x03]));
    }
}
