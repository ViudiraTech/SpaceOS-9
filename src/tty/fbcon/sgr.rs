/*
 *
 *       src/tty/fbcon/sgr.rs
 *       ECMA-48 SGR foreground color selection shared by fbcon and the splash
 *
 *       2026/12/19 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Select Graphic Rendition parameters that set or reset the foreground:
//! `0` reset, `1`/`22` intensity, `30`-`37`/`90`-`97` the 16 ANSI colors,
//! `39` default, and the extended forms `38;5;n` (xterm 256 colors) and
//! `38;2;r;g;b` (direct color), whose sub-parameters may also be separated
//! by `:` as ITU T.416 writes them (systemd emits `38:5:185` for warnings).
//! Background parameters are consumed with their arguments and ignored.

/// The 16 ANSI colors indexed 0-7 normal and 8-15 bright.
pub type Palette = [u32; 16];

/// xterm's 256-color table: the 16 ANSI colors, a 6x6x6 cube, 24 grays.
pub fn xterm_256(index: u16, palette: &Palette) -> u32 {
    match index {
        0..=15 => palette[usize::from(index)],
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

/// Foreground color state. `color: None` is the default foreground.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Foreground {
    pub color: Option<u32>,
    /// ANSI color index 0-7 set by 30-37, so intensity can brighten it.
    pub ansi: Option<u8>,
    pub bold: bool,
}

impl Foreground {
    pub const DEFAULT: Self = Self {
        color: None,
        ansi: None,
        bold: false,
    };

    /// The RGB to draw with; bold brightens the eight base ANSI colors as
    /// the Linux console and xterm do.
    pub fn rgb(&self, default: u32, palette: &Palette) -> u32 {
        match (self.ansi, self.bold) {
            (Some(index), true) => palette[usize::from(index) + 8],
            _ => self.color.unwrap_or(default),
        }
    }

    /// Apply one SGR parameter list.
    pub fn apply(&mut self, values: &[u16], palette: &Palette) {
        if values.is_empty() {
            *self = Self::DEFAULT;
            return;
        }
        let mut params = values.iter().copied();
        while let Some(value) = params.next() {
            match value {
                0 => *self = Self::DEFAULT,
                1 => self.bold = true,
                22 => self.bold = false,
                30..=37 => {
                    let index = (value - 30) as u8;
                    self.ansi = Some(index);
                    self.color = Some(palette[usize::from(index)]);
                }
                90..=97 => {
                    self.ansi = None;
                    self.color = Some(palette[usize::from(value - 90 + 8)]);
                }
                39 => {
                    self.ansi = None;
                    self.color = None;
                }
                38 | 48 => {
                    let color = match params.next() {
                        Some(5) => params.next().map(|n| xterm_256(n, palette)),
                        Some(2) => match (params.next(), params.next(), params.next()) {
                            (Some(r), Some(g), Some(b)) => Some(
                                (u32::from(r.min(255)) << 16)
                                    | (u32::from(g.min(255)) << 8)
                                    | u32::from(b.min(255)),
                            ),
                            _ => None,
                        },
                        _ => None,
                    };
                    if value == 38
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

/// Collects the numeric parameters of one CSI sequence, accepting both `;`
/// and `:` as separators.
#[derive(Clone, Copy, Debug)]
pub struct Params {
    values: [u16; 16],
    count: usize,
}

impl Params {
    pub const fn new() -> Self {
        Self {
            values: [0; 16],
            count: 1,
        }
    }

    /// Feed a parameter byte; returns false for bytes that are not digits
    /// or separators.
    pub fn push(&mut self, byte: u8) -> bool {
        match byte {
            b'0'..=b'9' => {
                let slot = &mut self.values[self.count - 1];
                *slot = slot
                    .saturating_mul(10)
                    .saturating_add(u16::from(byte - b'0'));
                true
            }
            b';' | b':' => {
                if self.count < self.values.len() {
                    self.count += 1;
                }
                true
            }
            _ => false,
        }
    }

    pub fn values(&self) -> &[u16] {
        &self.values[..self.count]
    }
}
