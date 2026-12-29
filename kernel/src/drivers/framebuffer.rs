use core::fmt;

use limine::framebuffer::Framebuffer;

use crate::drivers::DisplayConsole;
use crate::drivers::font::{GLYPH_HEIGHT, GLYPH_WIDTH, glyph};

const SCALE: usize = 2;
const LINE_GAP: usize = 4;
const CELL_W: usize = GLYPH_WIDTH * SCALE;
const CELL_H: usize = GLYPH_HEIGHT * SCALE + LINE_GAP;
const PAD_X: usize = 16;
const PAD_Y: usize = 16;

pub struct FramebufferConsole {
    addr: *mut u8,
    width: usize,
    height: usize,
    pitch: usize,
    red_shift: u8,
    green_shift: u8,
    blue_shift: u8,
    cols: usize,
    rows: usize,
    col: usize,
    row: usize,
    fg: u32,
    bg: u32,
}

impl FramebufferConsole {
    pub fn new(fb: &Framebuffer<'_>) -> Option<Self> {
        if fb.bpp() != 32 {
            return None;
        }
        let width = fb.width() as usize;
        let height = fb.height() as usize;
        let pitch = fb.pitch() as usize;
        let min_pitch = width.checked_mul(4)?;
        if pitch < min_pitch || !pitch.is_multiple_of(4) {
            return None;
        }
        let _ = height.checked_mul(pitch)?;
        let red_shift = fb.red_mask_shift();
        let green_shift = fb.green_mask_shift();
        let blue_shift = fb.blue_mask_shift();
        if red_shift >= 32 || green_shift >= 32 || blue_shift >= 32 {
            return None;
        }
        let cols = width.saturating_sub(PAD_X * 2) / CELL_W;
        let rows = height.saturating_sub(PAD_Y * 2) / CELL_H;
        if cols == 0 || rows == 0 {
            return None;
        }
        let mut console = Self {
            addr: fb.addr(),
            width,
            height,
            pitch,
            red_shift,
            green_shift,
            blue_shift,
            cols,
            rows,
            col: 0,
            row: 0,
            fg: 0,
            bg: 0,
        };
        console.bg = console.pack_rgb(0x12, 0x15, 0x1c);
        console.fg = console.pack_rgb(0xe6, 0xe9, 0xf0);
        console.clear();
        Some(console)
    }

    pub fn set_fg(&mut self, r: u8, g: u8, b: u8) {
        self.fg = self.pack_rgb(r, g, b);
    }

    fn pack_rgb(&self, r: u8, g: u8, b: u8) -> u32 {
        ((r as u32) << self.red_shift)
            | ((g as u32) << self.green_shift)
            | ((b as u32) << self.blue_shift)
    }

    fn write_pixel(&self, x: usize, y: usize, color: u32) {
        unsafe {
            let row = self.addr.add(y * self.pitch) as *mut u32;
            row.add(x).write_volatile(color);
        }
    }

    fn draw_cell(&self, col: usize, row: usize, ch: char, fg: u32, bg: u32) {
        let px0 = PAD_X + col * CELL_W;
        let py0 = PAD_Y + row * CELL_H;
        let bits = glyph(ch);

        for gy in 0..GLYPH_HEIGHT {
            let mask = bits[gy];
            for gx in 0..GLYPH_WIDTH {
                let color = if (mask & (0x80 >> gx)) != 0 { fg } else { bg };
                for sy in 0..SCALE {
                    for sx in 0..SCALE {
                        self.write_pixel(px0 + gx * SCALE + sx, py0 + gy * SCALE + sy, color);
                    }
                }
            }
        }
        for gap_y in (GLYPH_HEIGHT * SCALE)..CELL_H {
            for px in 0..CELL_W {
                self.write_pixel(px0 + px, py0 + gap_y, bg);
            }
        }
    }

    fn scroll_up(&mut self) {
        let row_pixels = self.rows.saturating_sub(1) * CELL_H;
        let src_start_y = PAD_Y + CELL_H;
        let dst_start_y = PAD_Y;
        let copy_width = self.cols * CELL_W;

        for y in 0..row_pixels {
            unsafe {
                let src = self.addr.add((src_start_y + y) * self.pitch) as *const u32;
                let dst = self.addr.add((dst_start_y + y) * self.pitch) as *mut u32;
                for x in PAD_X..(PAD_X + copy_width) {
                    dst.add(x).write_volatile(src.add(x).read_volatile());
                }
            }
        }

        let clear_y = PAD_Y + row_pixels;
        for y in clear_y..(clear_y + CELL_H) {
            for x in PAD_X..(PAD_X + copy_width) {
                self.write_pixel(x, y, self.bg);
            }
        }
    }

    fn newline(&mut self) {
        self.col = 0;
        if self.row + 1 < self.rows {
            self.row += 1;
        } else {
            self.scroll_up();
        }
    }
}

impl DisplayConsole for FramebufferConsole {
    fn clear(&mut self) {
        for y in 0..self.height {
            for x in 0..self.width {
                self.write_pixel(x, y, self.bg);
            }
        }
        self.col = 0;
        self.row = 0;
    }

    fn put_char(&mut self, ch: char) {
        match ch {
            '\n' => self.newline(),
            '\r' => self.col = 0,
            '\t' => {
                if self.col >= self.cols {
                    self.newline();
                }
                let next = ((self.col + 4) & !3).min(self.cols);
                while self.col < next {
                    self.put_char(' ');
                }
            }
            '\x08' => {
                if self.col > 0 {
                    self.col -= 1;
                    self.draw_cell(self.col, self.row, ' ', self.fg, self.bg);
                }
            }
            _ => {
                if self.col >= self.cols {
                    self.newline();
                }
                self.draw_cell(self.col, self.row, ch, self.fg, self.bg);
                self.col += 1;
            }
        }
    }
}

impl fmt::Write for FramebufferConsole {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for ch in s.chars() {
            self.put_char(ch);
        }
        Ok(())
    }
}
