/*
 *
 *       src/tty/fbcon/render.rs
 *       Pixel format conversion, glyph blitting and display scrolling
 *
 *       2026/9/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Pixel format conversion, glyph blitting and display scrolling.
use super::{Cell, DEFAULT_BACKGROUND, FbConsole, GLYPH_HEIGHT, GLYPH_WIDTH};
const CHARS: &str = include_str!("assets/glyphs.txt");
const GLYPHS: &[u8] = include_bytes!("assets/glyphs.a8");
const KLOGO: &[u8; 56 * 56] = include_bytes!("assets/klogo.a8");
const WORDMARK: &[u8; 160 * 32] = include_bytes!("assets/wordmark.a8");

impl FbConsole {
    pub(super) fn redraw(&mut self) {
        if super::splash::active() {
            self.paint_splash(true);
            return;
        }
        self.clear_screen();
        self.draw_header();
        for row in 0..self.rows {
            for column in 0..self.columns {
                let terminal = &self.terminals[self.active];
                let cell = terminal.cells[terminal.displayed_index(row, column, self.columns)];
                if cell.character != ' ' || cell.background != DEFAULT_BACKGROUND {
                    self.draw_cell(column, row, cell);
                }
            }
        }
        self.paint_log_overlay();
    }

    pub(super) fn clear_screen(&mut self) {
        let background = self.pack(DEFAULT_BACKGROUND);
        let dst = self.address as *mut u8;
        let is_stride_contiguous = self.pitch == self.width * self.bytes_per_pixel;

        #[cfg(target_arch = "x86_64")]
        if self.bytes_per_pixel == 4 {
            if let Some(scratch) = self.fpu_scratch.as_mut() {
                // Must be executed inside the explicit `with_kernel` section
                let success = unsafe {
                    crate::fpu::with_kernel(scratch, || {
                        if is_stride_contiguous {
                            super::simd::spacekernel_fpsimd_fb_clear(
                                dst,
                                self.height * self.pitch,
                                background,
                            );
                        } else {
                            let line_bytes = self.width * self.bytes_per_pixel;
                            for y in 0..self.height {
                                super::simd::spacekernel_fpsimd_fb_clear(
                                    dst.add(y * self.pitch),
                                    line_bytes,
                                    background,
                                );
                            }
                        }
                    })
                };
                if success.is_ok() {
                    return;
                }
            }
        }

        // Fast 64-bit integer path (fallback for non-x86_64 or when FPU scratch borrow is inactive)
        if self.bytes_per_pixel == 4 {
            unsafe {
                if is_stride_contiguous {
                    super::simd::fast_clear(dst, self.height * self.pitch, background);
                } else {
                    let line_bytes = self.width * self.bytes_per_pixel;
                    for y in 0..self.height {
                        super::simd::fast_clear(dst.add(y * self.pitch), line_bytes, background);
                    }
                }
            }
            return;
        }

        // Byte-by-byte fallback for 24bpp
        for y in 0..self.height {
            for x in 0..self.width {
                self.draw_packed_pixel(x, y, background);
            }
        }
    }

    pub(super) fn scroll_pixels(&mut self) {
        if super::splash::active() {
            return;
        }
        let bytes = (self.rows - 1) * GLYPH_HEIGHT * self.pitch;
        let dst = (self.address + self.header * self.pitch) as *mut u8;
        let src = (self.address + (self.header + GLYPH_HEIGHT) * self.pitch) as *const u8;

        #[cfg(target_arch = "x86_64")]
        if let Some(scratch) = self.fpu_scratch.as_mut() {
            // Must be executed inside the explicit `with_kernel` section
            let success = unsafe {
                crate::fpu::with_kernel(scratch, || {
                    super::simd::spacekernel_fpsimd_fb_copy(dst, src, bytes);
                })
            };
            if success.is_ok() {
                return;
            }
        }

        // Fast 64-bit integer copy (fallback for non-x86_64 or when FPU scratch borrow is inactive)
        unsafe {
            super::simd::fast_copy(dst, src, bytes);
        }
    }

    pub(super) fn draw_cell(&self, column: usize, row: usize, cell: Cell) {
        if super::splash::active() {
            return;
        }
        self.draw_char(
            self.inset + column * GLYPH_WIDTH,
            self.header + row * GLYPH_HEIGHT,
            cell,
        );
    }

    fn draw_char(&self, x: usize, y: usize, cell: Cell) {
        let n = if (' '..='~').contains(&cell.character) {
            cell.character as usize - 32
        } else {
            CHARS
                .chars()
                .position(|c| c == cell.character)
                .unwrap_or('?' as usize - 32)
        };
        let size = GLYPH_WIDTH * GLYPH_HEIGHT;
        self.draw_mask(
            x,
            y,
            GLYPH_WIDTH,
            &GLYPHS[n * size..(n + 1) * size],
            cell.foreground,
            cell.background,
        );
    }

    pub(super) fn draw_mask(
        &self,
        x: usize,
        y: usize,
        width: usize,
        mask: &[u8],
        fg: u32,
        bg: u32,
    ) {
        // All assets use one-byte coverage. Blend in integer RGB before
        // packing into the framebuffer's negotiated pixel format.
        let colors = [self.pack(bg), self.pack(fg)];
        for (dy, row) in mask.chunks_exact(width).enumerate() {
            for (dx, &a) in row.iter().enumerate() {
                let value = match a {
                    0 => colors[0],
                    255 => colors[1],
                    _ => {
                        let alpha = u32::from(a);
                        let channel = |shift: u32| {
                            (((fg >> shift) & 255) * alpha
                                + ((bg >> shift) & 255) * (255 - alpha)
                                + 127)
                                / 255
                        };
                        self.pack((channel(16) << 16) | (channel(8) << 8) | channel(0))
                    }
                };
                self.draw_packed_pixel(x + dx, y + dy, value);
            }
        }
    }

    fn draw_header(&self) {
        if self.header == 0 {
            return;
        }
        let bg = DEFAULT_BACKGROUND;
        self.draw_mask(self.inset, 14, 56, KLOGO, 0xa5e7dc, bg);
        self.draw_mask(self.inset + 72, 15, 160, WORDMARK, 0xf0f5fa, bg);
        let label = alloc::format!(
            "{}-spk   /   {}",
            crate::spk::VERSION,
            crate::spk::UTS_MACHINE
        );
        for (i, c) in label.chars().enumerate() {
            self.draw_char(
                self.inset + 72 + i * GLYPH_WIDTH,
                48,
                Cell {
                    character: c,
                    foreground: 0x92a4b9,
                    background: bg,
                },
            );
        }
        for x in self.inset..self.width - self.inset {
            self.draw_packed_pixel(x, 80, self.pack(0x35414e));
        }
    }

    #[inline]
    pub(super) fn pack(&self, rgb: u32) -> u32 {
        let scaled = |component: u32, bits: u8| component >> (8 - bits);
        (scaled((rgb >> 16) & 0xff, self.red_size) << self.red_shift)
            | (scaled((rgb >> 8) & 0xff, self.green_size) << self.green_shift)
            | (scaled(rgb & 0xff, self.blue_size) << self.blue_shift)
    }

    #[inline]
    pub(super) fn draw_packed_pixel(&self, x: usize, y: usize, value: u32) {
        let offset = y * self.pitch + x * self.bytes_per_pixel;
        if self.bytes_per_pixel == 4 && (self.address + offset).is_multiple_of(4) {
            // SAFETY: the address and pitch were validated; this branch also
            // proves 32-bit alignment and the framebuffer remains mapped.
            unsafe { ((self.address + offset) as *mut u32).write_volatile(value) }
            return;
        }
        for byte in 0..self.bytes_per_pixel {
            // SAFETY: constructor checked pitch, geometry, format and address;
            // the TTY lock is the sole writer of this Limine framebuffer.
            unsafe {
                (self.address as *mut u8)
                    .add(offset + byte)
                    .write_volatile((value >> (byte * 8)) as u8)
            }
        }
    }
}
