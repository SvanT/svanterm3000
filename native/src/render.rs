#![allow(non_upper_case_globals)]
// CPU renderer: draws the rows libghostty-vt reports as changed into a
// 32-bit DIB, then BitBlts just that band to the window. Measured on this
// machine: lower keypress-to-pixels latency than a vsynced swap chain, no GPU
// driver load at startup (~170 ms and ~50 MB on NVIDIA), and a full-screen
// redraw at 2560x1440 in ~2 ms.
use crate::font::{Fonts, Layer, Lut};
use crate::ghostty::bindings::*;
use crate::ghostty::{RenderState, Terminal};
use std::collections::HashMap;
use std::ffi::c_void;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;

pub struct Renderer {
    mem: HDC,
    bmp: HBITMAP,
    bits: *mut u32,
    pub w: i32,
    pub h: i32,
    prev_cursor: Option<(u16, u16)>,
    pub focused: bool,
    // The current row's text, drawn after all of its backgrounds.
    row: Vec<CellDraw>,
    // Blend tables per text color (a terminal uses a handful).
    luts: HashMap<u32, Box<Lut>>,
    // Coverage as is, for drawn shapes (box drawing).
    linear_lut: Box<Lut>,
}

struct CellDraw {
    px: i32,
    span: i32,
    fg: Rgb,
    cp: Option<u32>,
    bold: bool,
    emoji: bool,
    underline: bool,
    strike: bool,
    hollow_cursor: bool,
}

#[derive(Clone, Copy)]
struct Rgb(u32);

fn selection_bg(bg: Rgb) -> Rgb {
    let mix = |v: u32| (v * 7 + 255 * 3) / 10;
    Rgb(mix(bg.0 >> 16 & 255) << 16 | mix(bg.0 >> 8 & 255) << 8 | mix(bg.0 & 255))
}

fn rgb(c: GhosttyColorRgb) -> Rgb {
    Rgb((c.r as u32) << 16 | (c.g as u32) << 8 | c.b as u32)
}

impl Renderer {
    pub fn new(hwnd: HWND) -> Renderer {
        unsafe {
            let dc = GetDC(hwnd);
            let mem = CreateCompatibleDC(dc);
            ReleaseDC(hwnd, dc);
            Renderer { mem, bmp: HBITMAP::default(), bits: std::ptr::null_mut(), w: 0, h: 0, prev_cursor: None, focused: true, row: Vec::new(), luts: HashMap::new(), linear_lut: Box::new(Lut::linear()) }
        }
    }

    pub fn resize(&mut self, w: i32, h: i32) {
        if w == self.w && h == self.h || w <= 0 || h <= 0 {
            return;
        }
        unsafe {
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER { biSize: 40, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, ..Default::default() },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let bmp = CreateDIBSection(self.mem, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).expect("CreateDIBSection");
            SelectObject(self.mem, bmp);
            if !self.bmp.is_invalid() {
                let _ = DeleteObject(self.bmp);
            }
            self.bmp = bmp;
            self.bits = bits as *mut u32;
            self.w = w;
            self.h = h;
            std::slice::from_raw_parts_mut(self.bits, (w * h) as usize).fill(0);
        }
    }

    fn px(&mut self) -> &mut [u32] {
        unsafe { std::slice::from_raw_parts_mut(self.bits, (self.w * self.h) as usize) }
    }

    fn fill(&mut self, x: i32, y: i32, w: i32, h: i32, c: Rgb) {
        let (x0, y0) = (x.max(0), y.max(0));
        let (x1, y1) = ((x + w).min(self.w), (y + h).min(self.h));
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let stride = self.w as usize;
        let px = self.px();
        for yy in y0..y1 {
            px[yy as usize * stride + x0 as usize..yy as usize * stride + x1 as usize].fill(c.0);
        }
    }

    // Blend a glyph layer at (gx, gy) in fg over what is already drawn,
    // clipped to rows y0..y1. Blending over the existing pixel (not a fixed
    // background) lets a color glyph's layers stack, and lets ClearType mix
    // per subpixel with the real background.
    fn blend(&mut self, gx: i32, gy: i32, l: &Layer, fg: Rgb, lut: &Lut, rows: (i32, i32)) {
        let x0 = gx.max(0);
        let y0 = gy.max(rows.0).max(0);
        let x1 = (gx + l.w).min(self.w);
        let y1 = (gy + l.h).min(rows.1).min(self.h);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let stride = self.w as usize;
        let px = self.px();
        let (cols, skip) = ((x1 - x0) as usize, (x0 - gx) as usize);
        if l.cleartype {
            let f = [fg.0 >> 16 & 255, fg.0 >> 8 & 255, fg.0 & 255];
            let [lr, lg, lb] = &lut.cleartype;
            for y in y0..y1 {
                let m0 = ((y - gy) * l.w) as usize * 3 + skip * 3;
                let p0 = y as usize * stride + x0 as usize;
                for (p, m) in px[p0..p0 + cols].iter_mut().zip(l.mask[m0..m0 + cols * 3].chunks_exact(3)) {
                    if m[0] | m[1] | m[2] == 0 {
                        continue;
                    }
                    let a = [lr[m[0] as usize] as u32, lg[m[1] as usize] as u32, lb[m[2] as usize] as u32];
                    if a[0] & a[1] & a[2] == 255 {
                        *p = fg.0; // inside a stroke
                        continue;
                    }
                    let under = *p;
                    let mut out = 0;
                    for ch in 0..3 {
                        let shift = 16 - 8 * ch as u32;
                        let v = f[ch] * a[ch] + (under >> shift & 255) * (255 - a[ch]) + 128;
                        out |= ((v + (v >> 8)) >> 8) << shift; // v / 255, rounded
                    }
                    *p = out;
                }
            }
            return;
        }
        let (fg_rb, fg_g) = (fg.0 & 0xff00ff, fg.0 & 0x00ff00);
        for y in y0..y1 {
            let m0 = ((y - gy) * l.w) as usize + skip;
            let p0 = y as usize * stride + x0 as usize;
            for (p, &m) in px[p0..p0 + cols].iter_mut().zip(&l.mask[m0..m0 + cols]) {
                if m == 0 {
                    continue;
                }
                let a = lut.grayscale[m as usize] as u32;
                let a = a + (a >> 7); // 0..=256
                let ia = 256 - a;
                let under = *p;
                let rb = ((fg_rb * a + (under & 0xff00ff) * ia) >> 8) & 0xff00ff;
                let g = ((fg_g * a + (under & 0x00ff00) * ia) >> 8) & 0x00ff00;
                *p = rb | g;
            }
        }
    }

    /// Draw what changed since the last frame and show it. `full` forces a
    /// complete redraw (after a resize or WM_PAINT).
    pub fn draw(&mut self, hwnd: HWND, term: &Terminal, rs: &mut RenderState, fonts: &mut Fonts, full: bool) {
        if self.bits.is_null() {
            return;
        }
        unsafe {
            if ghostty_render_state_update(rs.raw, term.raw()) != GhosttyResult_GHOSTTY_SUCCESS {
                return;
            }
            let mut dirty: GhosttyRenderStateDirty = 0;
            rs.get(GhosttyRenderStateData_GHOSTTY_RENDER_STATE_DATA_DIRTY, &mut dirty);
            let mut colors: GhosttyRenderStateColors = std::mem::zeroed();
            colors.size = std::mem::size_of::<GhosttyRenderStateColors>();
            rs.get(GhosttyRenderStateData_GHOSTTY_RENDER_STATE_DATA_COLORS, &mut colors);
            let mut cursor: GhosttyRenderStateCursor = std::mem::zeroed();
            cursor.size = std::mem::size_of::<GhosttyRenderStateCursor>();
            rs.get(GhosttyRenderStateData_GHOSTTY_RENDER_STATE_DATA_CURSOR, &mut cursor);
            let cur = (cursor.visible && cursor.viewport_has_value).then_some((cursor.viewport_x, cursor.viewport_y));
            let full = full || dirty == GhosttyRenderStateDirty_GHOSTTY_RENDER_STATE_DIRTY_FULL;
            if !full && dirty == GhosttyRenderStateDirty_GHOSTTY_RENDER_STATE_DIRTY_FALSE && cur == self.prev_cursor {
                return;
            }

            let (cw, ch) = (fonts.cell_w, fonts.cell_h);
            let blend_params = fonts.blend;
            let def_fg = rgb(colors.foreground);
            let def_bg = rgb(colors.background);
            let resolve = |c: &GhosttyStyleColor, fallback: Rgb, bright: bool| -> Rgb {
                match c.tag as GhosttyStyleColorTag {
                    GhosttyStyleColorTag_GHOSTTY_STYLE_COLOR_PALETTE => {
                        let mut i = c.value.palette as usize;
                        if bright && i < 8 {
                            i += 8; // xterm.js drawBoldTextInBrightColors
                        }
                        rgb(colors.palette[i])
                    }
                    GhosttyStyleColorTag_GHOSTTY_STYLE_COLOR_RGB => rgb(c.value.rgb),
                    _ => fallback,
                }
            };

            ghostty_render_state_get(rs.raw, GhosttyRenderStateData_GHOSTTY_RENDER_STATE_DATA_ROW_ITERATOR, &mut rs.rows as *mut _ as *mut c_void);
            let (mut band_top, mut band_bottom) = (i32::MAX, i32::MIN);
            let mut y: u16 = 0;
            while ghostty_render_state_row_iterator_next(rs.rows) {
                let mut row_dirty = false;
                ghostty_render_state_row_get(rs.rows, GhosttyRenderStateRowData_GHOSTTY_RENDER_STATE_ROW_DATA_DIRTY, &mut row_dirty as *mut bool as *mut c_void);
                let cursor_row = cur.map(|c| c.1) == Some(y) || self.prev_cursor.map(|c| c.1) == Some(y);
                if !(full || row_dirty || cursor_row) {
                    y += 1;
                    continue;
                }
                let py = y as i32 * ch;
                band_top = band_top.min(py);
                band_bottom = band_bottom.max(py + ch);
                // Clear the row first, including the right-hand margin.
                self.fill(0, py, self.w, ch, def_bg);

                // Selected cells in this row, inclusive.
                let mut row_sel: GhosttyRenderStateRowSelection = std::mem::zeroed();
                row_sel.size = std::mem::size_of::<GhosttyRenderStateRowSelection>();
                let selected = (ghostty_render_state_row_get(rs.rows, GhosttyRenderStateRowData_GHOSTTY_RENDER_STATE_ROW_DATA_SELECTION, &mut row_sel as *mut _ as *mut c_void)
                    == GhosttyResult_GHOSTTY_SUCCESS)
                    .then_some((row_sel.start_x, row_sel.end_x));
                ghostty_render_state_row_get(rs.rows, GhosttyRenderStateRowData_GHOSTTY_RENDER_STATE_ROW_DATA_CELLS, &mut rs.cells as *mut _ as *mut c_void);
                let mut x: u16 = 0;
                while ghostty_render_state_row_cells_next(rs.cells) {
                    let px = x as i32 * cw;
                    let mut raw: GhosttyCell = 0;
                    ghostty_render_state_row_cells_get(rs.cells, GhosttyRenderStateRowCellsData_GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_RAW, &mut raw as *mut _ as *mut c_void);
                    let mut wide: GhosttyCellWide = 0;
                    ghostty_cell_get(raw, GhosttyCellData_GHOSTTY_CELL_DATA_WIDE, &mut wide as *mut _ as *mut c_void);
                    if wide == GhosttyCellWide_GHOSTTY_CELL_WIDE_SPACER_TAIL || wide == GhosttyCellWide_GHOSTTY_CELL_WIDE_SPACER_HEAD {
                        x += 1;
                        continue; // drawn by the wide cell before it
                    }
                    let span = if wide == GhosttyCellWide_GHOSTTY_CELL_WIDE_WIDE { 2 } else { 1 };
                    let mut style: GhosttyStyle = std::mem::zeroed();
                    ghostty_render_state_row_cells_get(rs.cells, GhosttyRenderStateRowCellsData_GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_STYLE, &mut style as *mut _ as *mut c_void);
                    let flags = style.flags as u32;
                    let bold = flags & 1 != 0;
                    let mut fg = resolve(&style.fg_color, def_fg, bold);
                    // Not style.bg_color: a cell erased with a background set
                    // (tmux pane fills, vim's background) has no text and keeps
                    // that color in the cell itself. BG_COLOR resolves both.
                    let mut bg_rgb: GhosttyColorRgb = std::mem::zeroed();
                    let mut bg = if ghostty_render_state_row_cells_get(rs.cells, GhosttyRenderStateRowCellsData_GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_BG_COLOR, &mut bg_rgb as *mut _ as *mut c_void)
                        == GhosttyResult_GHOSTTY_SUCCESS
                    {
                        rgb(bg_rgb)
                    } else {
                        def_bg
                    };
                    if flags & (1 << 4) != 0 {
                        std::mem::swap(&mut fg, &mut bg); // inverse
                    }
                    let is_cursor = cur == Some((x, y));
                    if is_cursor && self.focused {
                        (fg, bg) = (def_bg, def_fg);
                    }
                    if flags & (1 << 2) != 0 {
                        fg = Rgb(((fg.0 & 0xfefefe) >> 1) + ((bg.0 & 0xfefefe) >> 1)); // faint
                    }
                    if selected.is_some_and(|(a, b)| x >= a && x <= b) {
                        bg = selection_bg(bg); // xterm.js: white at 30% over the background
                    }
                    self.fill(px, py, cw * span, ch, bg);

                    let mut len: u32 = 0;
                    ghostty_render_state_row_cells_get(rs.cells, GhosttyRenderStateRowCellsData_GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_GRAPHEMES_LEN, &mut len as *mut _ as *mut c_void);
                    let mut cp = None;
                    let mut emoji = false;
                    if len > 0 && flags & (1 << 5) == 0 {
                        let mut cps = [0u32; 16];
                        let mut buf = GhosttyCodepointBuffer { ptr: cps.as_mut_ptr(), cap: cps.len(), len: 0 };
                        ghostty_render_state_row_cells_get(rs.cells, GhosttyRenderStateRowCellsData_GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_GRAPHEMES_BUF, &mut buf as *mut _ as *mut c_void);
                        // First codepoint only for now; combining marks come with shaping.
                        let n = (buf.len as usize).min(cps.len());
                        emoji = crate::font::emoji_presentation(cps[0]) || cps[1..n].contains(&0xFE0F);
                        cp = Some(cps[0]);
                    }
                    let underline = (style.flags >> 8) & 7 != 0;
                    let strike = flags & (1 << 6) != 0;
                    let hollow_cursor = is_cursor && !self.focused;
                    if cp.is_some() || underline || strike || hollow_cursor {
                        self.row.push(CellDraw { px, span, fg, cp, bold, emoji, underline, strike, hollow_cursor });
                    }
                    x += span as u16;
                }

                // Then the text, over all of the row's backgrounds: a glyph
                // wider than its cell (➜ from a fallback font) overflows into
                // the next one, as in xterm.js, instead of being cut off.
                let row = std::mem::take(&mut self.row);
                let mut luts = std::mem::take(&mut self.luts);
                let mut last: Option<(u32, *const Lut)> = None;
                for d in &row {
                    let (px, span) = (d.px, d.span);
                    let variant = (px & 1 | (py & 1) << 1) as u8;
                    if let Some(g) = d.cp.and_then(|cp| fonts.glyph(cp, d.bold, d.emoji, span as u8, variant)) {
                        for l in &g.layers {
                            let color = l.color.map_or(d.fg, Rgb);
                            // Neighbouring cells mostly share a color.
                            let lut = match last {
                                _ if l.linear => &*self.linear_lut as *const Lut,
                                Some((c, lut)) if c == color.0 => lut,
                                _ => {
                                    let lut: *const Lut = &**luts.entry(color.0).or_insert_with(|| Box::new(Lut::new(color.0, &blend_params)));
                                    last = Some((color.0, lut));
                                    lut
                                }
                            };
                            // Boxed, so inserting other colors never moves it.
                            self.blend(px + l.left, py + l.top, l, color, &*lut, (py, py + ch));
                        }
                    }
                    if d.underline {
                        self.fill(px, py + ch - 2, cw * span, 1, d.fg);
                    }
                    if d.strike {
                        self.fill(px, py + ch / 2, cw * span, 1, d.fg);
                    }
                    if d.hollow_cursor {
                        self.fill(px, py, cw, 1, def_fg);
                        self.fill(px, py + ch - 1, cw, 1, def_fg);
                        self.fill(px, py, 1, ch, def_fg);
                        self.fill(px + cw - 1, py, 1, ch, def_fg);
                    }
                }
                self.luts = luts;
                self.row = row;
                self.row.clear();
                y += 1;
            }
            // Below the last row, after a resize.
            if full {
                let rows_bottom = y as i32 * ch;
                if rows_bottom < self.h {
                    self.fill(0, rows_bottom, self.w, self.h - rows_bottom, def_bg);
                    band_bottom = self.h;
                }
            }
            ghostty_render_state_clean(rs.raw);
            self.prev_cursor = cur;

            if band_top < band_bottom {
                let dc = GetDC(hwnd);
                let _ = BitBlt(dc, 0, band_top, self.w, band_bottom - band_top, self.mem, 0, band_top, SRCCOPY);
                ReleaseDC(hwnd, dc);
            }
        }
    }
}
