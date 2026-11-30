#![allow(non_upper_case_globals)]
// CPU renderer: draws the rows that changed into a 32-bit DIB and copies
// them to the window with GDI. Measured on this machine: lower
// keypress-to-pixels latency than a vsynced swap chain and no GPU driver load
// at startup (~170 ms and ~50 MB on NVIDIA). At 4K (3840x2054, 295x76 cells,
// --bench-render): a full screen of code ~3.8 ms, a scroll ~0.9 ms, a
// scrolling tmux pane ~0.6 ms, typing ~0.05 ms; see draw() for how.
use crate::font::{Fonts, Glyph, Layer, Lut};
use crate::pool::Pool;
use crate::ghostty::bindings::*;
use crate::ghostty::{RenderState, Terminal};
use std::collections::HashMap;
use std::ffi::c_void;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::ScrollDC;

pub struct Renderer {
    mem: HDC,
    bmp: HBITMAP,
    bits: *mut u32,
    pub w: i32,
    pub h: i32,
    prev_cursor: Option<(u16, u16)>,
    pub focused: bool,
    // The rows of the frame being drawn (kept for their allocations).
    frame: Vec<RowData>,
    // The fingerprint of what each row of the window shows, if known, and
    // of what each row of the DIB holds (they differ after a scroll, which
    // moves rows on the window only).
    on_screen: Vec<Option<u64>>,
    in_dib: Vec<Option<u64>>,
    // Fingerprint to the row showing it, built per frame.
    at: HashMap<u64, u16>,
    // Blend tables per text color (a terminal uses a handful).
    luts: HashMap<u32, Box<Lut>>,
    // Coverage as is, for drawn shapes (box drawing).
    linear_lut: Box<Lut>,
    // Threads for drawing and showing big updates.
    pool: Pool,
    #[cfg(feature = "bench")]
    pub stats: Stats,
}

/// Time spent in each stage of draw(), summed until reset (bench builds).
#[cfg(feature = "bench")]
#[derive(Default, Clone, Copy, Debug)]
pub struct Stats {
    /// Snapshotting the terminal (render_state_update) and frame setup.
    pub update: std::time::Duration,
    /// Reading cells and filling backgrounds.
    pub cells: std::time::Duration,
    /// Glyph lookup and blending, underlines, cursor.
    pub text: std::time::Duration,
    /// Moving rows whose pixels are already on screen elsewhere.
    pub moves: std::time::Duration,
    /// Copying the changed rows to the window (or scrolling it).
    pub blit: std::time::Duration,
    /// Rows drawn, and rows moved instead of drawn.
    pub rows: u32,
    pub moved: u32,
}

// Stage timers that compile to nothing outside bench builds.
#[cfg(feature = "bench")]
macro_rules! mark {
    ($t:ident) => {
        let $t = std::time::Instant::now();
    };
}
#[cfg(not(feature = "bench"))]
macro_rules! mark {
    ($t:ident) => {};
}
#[cfg(feature = "bench")]
macro_rules! add {
    ($self:ident . $field:ident, $t:ident) => {
        $self.stats.$field += $t.elapsed();
    };
}
#[cfg(not(feature = "bench"))]
macro_rules! add {
    ($self:ident . $field:ident, $t:ident) => {};
}

struct CellDraw {
    // Looked up just before drawing (null: nothing to draw).
    glyph: *const Glyph,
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

// The glyph pointer is only read while drawing, from boxed cache entries.
unsafe impl Send for CellDraw {}
unsafe impl Sync for CellDraw {}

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
            Renderer { mem, bmp: HBITMAP::default(), bits: std::ptr::null_mut(), w: 0, h: 0, prev_cursor: None, focused: true,
                frame: Vec::new(),
                on_screen: Vec::new(),
                in_dib: Vec::new(),
                at: HashMap::new(),
                luts: HashMap::new(),
                linear_lut: Box::new(Lut::linear()),
                // Half the logical processors (one per core with SMT), the
                // caller included.
                pool: Pool::new((std::thread::available_parallelism().map_or(2, |n| n.get()) / 2).clamp(1, 8) - 1),
                #[cfg(feature = "bench")]
                stats: Stats::default(),
            }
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
            self.on_screen.clear();
            self.in_dib.clear();
            std::slice::from_raw_parts_mut(self.bits, (w * h) as usize).fill(0);
        }
    }

    /// The DIB's pixels (bench builds, to check the window against).
    #[cfg(feature = "bench")]
    pub fn pixels(&self) -> &[u32] {
        unsafe { std::slice::from_raw_parts(self.bits, (self.w * self.h) as usize) }
    }

    fn canvas(&self) -> Canvas {
        Canvas { bits: self.bits, w: self.w, h: self.h }
    }

    /// Draw what changed since the last frame and show it. `full` forces a
    /// complete redraw (after a resize or WM_PAINT).
    ///
    /// libghostty marks every row dirty when the screen scrolls (even the
    /// untouched pane of a tmux split), so each dirty row is fingerprinted
    /// from everything that decides its pixels. A row whose fingerprint is
    /// already on screen at the same place is left alone; one that is on
    /// screen at another row is moved (in the DIB, and on the window by
    /// scrolling its surface, ~0.2 ms against ~3-4 ms to copy a 4K frame);
    /// only the rest are drawn.
    pub fn draw(&mut self, hwnd: HWND, term: &Terminal, rs: &mut RenderState, fonts: &mut Fonts, full: bool) {
        if self.bits.is_null() {
            return;
        }
        unsafe {
            mark!(t_update);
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
            if full {
                // Nothing on screen or in the DIB can be trusted.
                self.on_screen.clear();
                self.in_dib.clear();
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
            add!(self.update, t_update);

            // 1. Read the rows that may have changed.
            mark!(t_cells);
            let mut frame = std::mem::take(&mut self.frame);
            let mut y: u16 = 0;
            while ghostty_render_state_row_iterator_next(rs.rows) {
                let yi = y as usize;
                if frame.len() <= yi {
                    frame.push(RowData::default());
                }
                if self.on_screen.len() <= yi {
                    self.on_screen.push(None);
                }
                if self.in_dib.len() <= yi {
                    self.in_dib.push(None);
                }
                let rd = &mut frame[yi];
                rd.action = Action::Keep;
                let mut row_dirty = false;
                ghostty_render_state_row_get(rs.rows, GhosttyRenderStateRowData_GHOSTTY_RENDER_STATE_ROW_DATA_DIRTY, &mut row_dirty as *mut bool as *mut c_void);
                let cursor_row = cur.map(|c| c.1) == Some(y) || self.prev_cursor.map(|c| c.1) == Some(y);
                if !(full || row_dirty || cursor_row) {
                    y += 1;
                    continue;
                }
                rd.cells.clear();
                rd.runs.clear();

                // Selected cells in this row, inclusive.
                let mut row_sel: GhosttyRenderStateRowSelection = std::mem::zeroed();
                row_sel.size = std::mem::size_of::<GhosttyRenderStateRowSelection>();
                let selected = (ghostty_render_state_row_get(rs.rows, GhosttyRenderStateRowData_GHOSTTY_RENDER_STATE_ROW_DATA_SELECTION, &mut row_sel as *mut _ as *mut c_void)
                    == GhosttyResult_GHOSTTY_SUCCESS)
                    .then_some((row_sel.start_x, row_sel.end_x));
                ghostty_render_state_row_get(rs.rows, GhosttyRenderStateRowData_GHOSTTY_RENDER_STATE_ROW_DATA_CELLS, &mut rs.cells as *mut _ as *mut c_void);
                let mut x: u16 = 0;
                let mut shade = false;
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
                    // Backgrounds as runs of one color, each starting where
                    // the last ended (skipped cells can't leave a gap), filled
                    // a pixel line at a time: long memsets instead of a
                    // 13-pixel write per cell and line.
                    match rd.runs.last_mut() {
                        Some(run) if run.2 == bg.0 => run.1 = px + cw * span,
                        last => {
                            let start = last.map_or(0, |r| r.1);
                            rd.runs.push((start, px + cw * span, bg.0));
                        }
                    }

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
                        shade |= crate::boxdraw::is_shade(cps[0]);
                    }
                    let underline = (style.flags >> 8) & 7 != 0;
                    let strike = flags & (1 << 6) != 0;
                    let hollow_cursor = is_cursor && !self.focused;
                    if cp.is_some() || underline || strike || hollow_cursor {
                        rd.cells.push(CellDraw { glyph: std::ptr::null(), px, span, fg, cp, bold, emoji, underline, strike, hollow_cursor });
                    }
                    x += span as u16;
                }
                // The right-hand margin past the last column.
                let end = rd.runs.last().map_or(0, |r| r.1);
                if end < self.w {
                    rd.runs.push((end, self.w, def_bg.0));
                }
                // Shades are pixel patterns in phase with the screen, so
                // their pixels depend on the row's position.
                rd.fp = fingerprint(rd, shade.then_some(y as i32 * ch & 1));
                rd.action = if self.on_screen[yi] == Some(rd.fp) { Action::Keep } else { Action::Render };
                y += 1;
            }
            let rows = y as usize;
            self.on_screen.truncate(rows);
            self.in_dib.truncate(rows);
            add!(self.cells, t_cells);

            // 2. Rows whose pixels are on screen at another row. The longest
            // block moved by one distance (a scroll) moves on the window
            // only, by scrolling its surface in step 4, and the DIB keeps its
            // old rows there (`in_dib` says what each DIB row holds). Other
            // moved rows are copied within the DIB, each source read before
            // it is overwritten (upward moves top-down, then downward moves
            // bottom-up), and from there to the window.
            mark!(t_moves);
            let mut block = None;
            if frame[..rows].iter().any(|r| r.action == Action::Render) {
                self.at.clear();
                for (sy, fp) in self.on_screen.iter().enumerate() {
                    if let Some(fp) = fp {
                        self.at.entry(*fp).or_insert(sy as u16);
                    }
                }
                for (yi, rd) in frame[..rows].iter_mut().enumerate() {
                    if rd.action == Action::Render {
                        if let Some(&src) = self.at.get(&rd.fp) {
                            if src as usize != yi {
                                rd.action = Action::Move(src);
                            }
                        }
                    }
                }
                block = scroll_block(&frame[..rows]).filter(|&(start, end, delta)| {
                    // The rows the scroll uncovers are copied from the DIB:
                    // any unchanged one there must be current in the DIB.
                    let (top, bottom) = (start.min(start + delta), end.max(end + delta));
                    (top..bottom).filter(|y| *y < start || *y >= end).all(|y| {
                        let y = y as usize;
                        frame[y].action != Action::Keep || self.in_dib[y] == self.on_screen[y]
                    })
                });
                if let Some((start, end, _)) = block {
                    for rd in &mut frame[start as usize..end as usize] {
                        rd.action = Action::Scrolled;
                    }
                }
                let order: Vec<usize> = (0..rows).chain((0..rows).rev()).collect();
                for (pass, &yi) in order.iter().enumerate() {
                    let up = pass < rows;
                    if let Action::Move(src) = frame[yi].action {
                        let src = src as usize;
                        if (src > yi) != up {
                            continue;
                        }
                        if self.in_dib[src] == Some(frame[yi].fp) {
                            self.copy_row(src as i32 * ch, yi as i32 * ch, ch);
                            self.in_dib[yi] = Some(frame[yi].fp);
                        } else {
                            frame[yi].action = Action::Render; // its source was overwritten
                        }
                    }
                }
                #[cfg(feature = "bench")]
                {
                    self.stats.moved += frame[..rows].iter().filter(|r| matches!(r.action, Action::Move(_) | Action::Scrolled)).count() as u32;
                }
            }
            add!(self.moves, t_moves);

            // 3. Draw the rest: backgrounds, then the text over them (a glyph
            // wider than its cell, ➜ from a fallback font, overflows into the
            // next one, as in xterm.js, instead of being cut off). Glyphs and
            // blend tables are looked up (and made) here; the rows are then
            // drawn on the pool's threads when there are enough of them.
            mark!(t_text);
            let mut todo: Vec<usize> = Vec::new();
            for (yi, rd) in frame[..rows].iter_mut().enumerate() {
                if rd.action != Action::Render {
                    continue;
                }
                todo.push(yi);
                let py = yi as i32 * ch;
                for d in rd.cells.iter_mut() {
                    let variant = (d.px & 1 | (py & 1) << 1) as u8;
                    d.glyph = d.cp.and_then(|cp| fonts.glyph(cp, d.bold, d.emoji, d.span as u8, variant)).map_or(std::ptr::null(), |g| g as *const Glyph);
                    if let Some(g) = d.glyph.as_ref() {
                        for l in g.layers.iter().filter(|l| !l.linear) {
                            let color = l.color.unwrap_or(d.fg.0);
                            self.luts.entry(color).or_insert_with(|| Box::new(Lut::new(color, &blend_params)));
                        }
                    }
                }
            }
            #[cfg(feature = "bench")]
            {
                self.stats.rows += todo.len() as u32;
            }
            let ctx = RowCtx { canvas: self.canvas(), cw, ch, def_fg, luts: &self.luts, linear: &self.linear_lut };
            if todo.len() >= PARALLEL_ROWS {
                let tasks = (self.pool.size() * 2).min(todo.len());
                let per = todo.len().div_ceil(tasks);
                let (todo, frame) = (&todo, &frame);
                self.pool.run(tasks, &|t| {
                    for &yi in todo.iter().skip(t * per).take(per) {
                        draw_row(&ctx, &frame[yi], yi as i32 * ch);
                    }
                });
            } else {
                for &yi in &todo {
                    draw_row(&ctx, &frame[yi], yi as i32 * ch);
                }
            }
            for &yi in &todo {
                self.on_screen[yi] = Some(frame[yi].fp);
                self.in_dib[yi] = Some(frame[yi].fp);
            }
            // Below the last row, after a resize.
            let rows_bottom = rows as i32 * ch;
            if full && rows_bottom < self.h {
                self.canvas().fill(0, rows_bottom, self.w, self.h - rows_bottom, def_bg);
            }
            ghostty_render_state_clean(rs.raw);
            self.prev_cursor = cur;
            add!(self.text, t_text);

            // 4. Show it: scroll the window's surface for the largest block
            // of rows moved by the same distance, then copy the other
            // changed rows from the DIB in contiguous bands.
            mark!(t_blit);
            let mut show: Vec<bool> = frame[..rows].iter().map(|r| full || matches!(r.action, Action::Render | Action::Move(_))).collect();
            if !full {
                if let Some((start, end, delta)) = block {
                    // Window rows [start + delta, end + delta) move to [start, end).
                    let (top, bottom) = (start.min(start + delta), end.max(end + delta));
                    let r = RECT { left: 0, top: top * ch, right: self.w, bottom: bottom * ch };
                    let dc = GetDC(hwnd);
                    let _ = ScrollDC(dc, 0, -delta * ch, Some(&r), Some(&r), None, None);
                    ReleaseDC(hwnd, dc);
                    for yi in top..bottom {
                        // The moved rows are now right; the rows it uncovered
                        // need copying even if they didn't change.
                        show[yi as usize] = !(yi >= start && yi < end);
                    }
                    for (yi, rd) in frame[start as usize..end as usize].iter().enumerate() {
                        self.on_screen[start as usize + yi] = Some(rd.fp);
                    }
                }
            }
            let mut bands = Vec::new();
            let mut yi = 0;
            while yi < rows {
                if !show[yi] {
                    yi += 1;
                    continue;
                }
                let first = yi;
                while yi < rows && show[yi] {
                    yi += 1;
                }
                let bottom = if full && yi == rows { self.h } else { yi as i32 * ch };
                bands.push((first as i32 * ch, bottom));
            }
            self.present(hwnd, &bands);
            for (yi, rd) in frame[..rows].iter().enumerate() {
                if matches!(rd.action, Action::Move(_)) {
                    self.on_screen[yi] = Some(rd.fp);
                }
            }
            self.frame = frame;
            add!(self.blit, t_blit);
        }
    }

    // Copy pixel lines [top, bottom) of each band to the window. A big
    // update (a 4K frame is 31 MB) is split across threads: one thread's
    // copy is limited by memory bandwidth, measured 2.5-4.3 ms against
    // 0.9-1.8 ms on 4 threads.
    fn present(&self, hwnd: HWND, bands: &[(i32, i32)]) {
        let total: i32 = bands.iter().map(|b| b.1 - b.0).sum();
        unsafe {
            if total < self.h / 4 {
                let dc = GetDC(hwnd);
                for &(top, bottom) in bands {
                    let _ = BitBlt(dc, 0, top, self.w, bottom - top, self.mem, 0, top, SRCCOPY);
                }
                ReleaseDC(hwnd, dc);
                // GDI batches calls per thread; send this frame's (and a
                // ScrollDC before it) now rather than with the thread's next
                // GDI call. No latency change measured, but nothing waits.
                let _ = GdiFlush();
                return;
            }
            // Cut the bands into PRESENT_THREADS pieces of about equal height.
            let share = (total + PRESENT_THREADS as i32 - 1) / PRESENT_THREADS as i32;
            let mut pieces: Vec<Vec<(i32, i32)>> = vec![Vec::new()];
            let mut left = share;
            for &(mut top, bottom) in bands {
                while top < bottom {
                    let take = left.min(bottom - top);
                    pieces.last_mut().unwrap().push((top, top + take));
                    top += take;
                    left -= take;
                    if left == 0 {
                        pieces.push(Vec::new());
                        left = share;
                    }
                }
            }
            let (canvas, h) = (self.canvas(), hwnd.0 as usize);
            self.pool.run(pieces.len(), &|i| {
                let hwnd = HWND(h as *mut c_void);
                let dc = GetDC(hwnd);
                for &(top, bottom) in &pieces[i] {
                    canvas.to_window(dc, top, bottom);
                }
                ReleaseDC(hwnd, dc);
                let _ = GdiFlush();
            });
            let _ = GdiFlush(); // this thread's ScrollDC, if any
        }
    }

    // Copy h pixel lines from y0 to y1 within the DIB.
    fn copy_row(&mut self, y0: i32, y1: i32, h: i32) {
        let (stride, n) = (self.w as usize, (self.w * h) as usize);
        if y0.max(y1) + h > self.h {
            return;
        }
        let px = unsafe { std::slice::from_raw_parts_mut(self.bits, (self.w * self.h) as usize) };
        px.copy_within(y0 as usize * stride..y0 as usize * stride + n, y1 as usize * stride);
    }
}

#[derive(Clone, Copy, PartialEq, Default)]
enum Action {
    #[default]
    Keep, // unchanged, or not looked at
    Render,
    Move(u16), // its pixels are in the DIB at this row: copied
    Scrolled,  // moved on the window by scrolling it
}

// One row of the frame being drawn.
#[derive(Default)]
struct RowData {
    cells: Vec<CellDraw>,
    runs: Vec<(i32, i32, u32)>,
    fp: u64,
    action: Action,
}

// Everything that decides a row's pixels, hashed (FxHash's mixing).
fn fingerprint(rd: &RowData, phase: Option<i32>) -> u64 {
    let mix = |h: u64, v: u64| (h.rotate_left(5) ^ v).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    let mut h = mix(0, phase.map_or(2, |p| p as u64));
    for &(x0, x1, c) in &rd.runs {
        h = mix(h, (x0 as u64) << 48 | (x1 as u64) << 32 | c as u64);
    }
    for d in &rd.cells {
        let flags = d.span as u64 | (d.bold as u64) << 2 | (d.emoji as u64) << 3 | (d.underline as u64) << 4 | (d.strike as u64) << 5 | (d.hollow_cursor as u64) << 6;
        h = mix(h, (d.px as u64) << 40 | flags << 32 | d.fg.0 as u64);
        h = mix(h, d.cp.map_or(u64::MAX, |c| c as u64));
    }
    h
}

// The longest run of consecutive rows moved by the same distance, as
// (start, end, delta): rows [start, end) came from [start + delta, end + delta).
fn scroll_block(frame: &[RowData]) -> Option<(i32, i32, i32)> {
    let mut best: Option<(i32, i32, i32)> = None;
    let mut cur: Option<(i32, i32, i32)> = None;
    for (yi, rd) in frame.iter().enumerate() {
        let yi = yi as i32;
        let delta = match rd.action {
            Action::Move(src) => Some(src as i32 - yi),
            _ => None,
        };
        cur = match (cur, delta) {
            (Some((s, e, d)), Some(dd)) if dd == d && e == yi => Some((s, yi + 1, d)),
            (_, Some(dd)) => Some((yi, yi + 1, dd)),
            (_, None) => None,
        };
        if let Some(c) = cur {
            if best.is_none_or(|b| c.1 - c.0 > b.1 - b.0) {
                best = Some(c);
            }
        }
    }
    // A few rows are cheaper to copy than to scroll the whole band.
    best.filter(|b| b.1 - b.0 >= 4)
}

// The DIB as worker threads see it: each draws its own rows.
#[derive(Clone, Copy)]
struct Canvas {
    bits: *mut u32,
    w: i32,
    h: i32,
}

unsafe impl Send for Canvas {}
unsafe impl Sync for Canvas {}

impl Canvas {
    // One pixel line. SAFETY: callers on different threads touch
    // different lines.
    #[allow(clippy::mut_from_ref)]
    fn line(&self, y: i32) -> &mut [u32] {
        unsafe { std::slice::from_raw_parts_mut(self.bits.add((y * self.w) as usize), self.w as usize) }
    }

    fn fill(&self, x: i32, y: i32, w: i32, h: i32, c: Rgb) {
        let (x0, y0) = (x.max(0), y.max(0));
        let (x1, y1) = ((x + w).min(self.w), (y + h).min(self.h));
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        for yy in y0..y1 {
            self.line(yy)[x0 as usize..x1 as usize].fill(c.0);
        }
    }

    // Fill pixel lines y..y+h with runs of (x0, x1, color), clipped.
    fn fill_runs(&self, y: i32, h: i32, runs: &[(i32, i32, u32)]) {
        let (w, bottom) = (self.w, (y + h).min(self.h));
        for line in y.max(0)..bottom {
            let row = self.line(line);
            for &(x0, x1, c) in runs {
                let (x0, x1) = (x0.clamp(0, w) as usize, x1.clamp(0, w) as usize);
                row[x0..x1].fill(c);
            }
        }
    }

    // Blend a glyph layer at (gx, gy) in fg over what is already drawn,
    // clipped to rows y0..y1. Blending over the existing pixel (not a fixed
    // background) lets a color glyph's layers stack, and lets ClearType mix
    // per subpixel with the real background.
    fn blend(&self, gx: i32, gy: i32, l: &Layer, fg: Rgb, lut: &Lut, rows: (i32, i32)) {
        let x0 = gx.max(0);
        let y0 = gy.max(rows.0).max(0);
        let x1 = (gx + l.w).min(self.w);
        let y1 = (gy + l.h).min(rows.1).min(self.h);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let (cols, skip) = ((x1 - x0) as usize, (x0 - gx) as usize);
        if l.cleartype {
            let f = [fg.0 >> 16 & 255, fg.0 >> 8 & 255, fg.0 & 255];
            let [lr, lg, lb] = &lut.cleartype;
            for y in y0..y1 {
                let m0 = ((y - gy) * l.w) as usize * 3 + skip * 3;
                let line = &mut self.line(y)[x0 as usize..x0 as usize + cols];
                for (p, m) in line.iter_mut().zip(l.mask[m0..m0 + cols * 3].chunks_exact(3)) {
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
            let line = &mut self.line(y)[x0 as usize..x0 as usize + cols];
            for (p, &m) in line.iter_mut().zip(&l.mask[m0..m0 + cols]) {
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
}

// Rows at least this many are drawn on the pool.
const PARALLEL_ROWS: usize = 8;
// Threads copying a big update to the window: 4 measured fastest (8 were
// slower again, contending for memory bandwidth).
const PRESENT_THREADS: usize = 4;

// What drawing a row needs, shared by the threads.
struct RowCtx<'a> {
    canvas: Canvas,
    cw: i32,
    ch: i32,
    def_fg: Rgb,
    luts: &'a HashMap<u32, Box<Lut>>,
    linear: &'a Lut,
}

fn draw_row(ctx: &RowCtx, rd: &RowData, py: i32) {
    let (c, cw, ch) = (ctx.canvas, ctx.cw, ctx.ch);
    c.fill_runs(py, ch, &rd.runs);
    let mut last: Option<(u32, &Lut)> = None;
    for d in &rd.cells {
        let (px, span) = (d.px, d.span);
        // SAFETY: glyphs are boxed in the font cache, which isn't touched
        // while rows are drawn.
        if let Some(g) = unsafe { d.glyph.as_ref() } {
            for l in &g.layers {
                let color = l.color.map_or(d.fg, Rgb);
                // Neighbouring cells mostly share a color.
                let lut = match last {
                    _ if l.linear => ctx.linear,
                    Some((c, lut)) if c == color.0 => lut,
                    _ => {
                        let lut = &**ctx.luts.get(&color.0).expect("made before drawing");
                        last = Some((color.0, lut));
                        lut
                    }
                };
                c.blend(px + l.left, py + l.top, l, color, lut, (py, py + ch));
            }
        }
        if d.underline {
            c.fill(px, py + ch - 2, cw * span, 1, d.fg);
        }
        if d.strike {
            c.fill(px, py + ch / 2, cw * span, 1, d.fg);
        }
        if d.hollow_cursor {
            c.fill(px, py, cw, 1, ctx.def_fg);
            c.fill(px, py + ch - 1, cw, 1, ctx.def_fg);
            c.fill(px, py, 1, ch, ctx.def_fg);
            c.fill(px + cw - 1, py, 1, ch, ctx.def_fg);
        }
    }
}

impl Canvas {
    // Copy pixel lines [top, bottom) to a window DC, straight from the
    // bits (a memory DC can't be shared between threads).
    unsafe fn to_window(&self, dc: HDC, top: i32, bottom: i32) {
        let h = bottom - top;
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER { biSize: 40, biWidth: self.w, biHeight: -h, biPlanes: 1, biBitCount: 32, ..Default::default() },
            ..Default::default()
        };
        unsafe {
            let bits = self.bits.add((top * self.w) as usize) as *const c_void;
            SetDIBitsToDevice(dc, 0, top, self.w as u32, h as u32, 0, 0, 0, h as u32, bits, &bmi, DIB_RGB_COLORS);
        }
    }
}
