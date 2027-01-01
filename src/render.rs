#![allow(non_upper_case_globals)]
// CPU renderer: draws the rows that changed, a row at a time, and copies
// each to the window with GDI; the window's own surface is the only full
// copy of the screen. Measured on this machine: lower
// keypress-to-pixels latency than a vsynced swap chain and no GPU driver load
// at startup (~170 ms and ~50 MB on NVIDIA). At 4K (3840x2054, 295x76 cells,
// --bench-render): a full screen of code ~3.8 ms, a scroll ~0.9 ms, a
// scrolling tmux pane ~0.6 ms, typing ~0.05 ms; see draw() for how.
use crate::font::{Fonts, Glyph, Layer, Lut};
use crate::pool::Pool;
use crate::ghostty::bindings::*;
use crate::ghostty::{Mark, RenderState, Terminal};
use std::collections::HashMap;
use std::ffi::c_void;
use windows::Win32::Foundation::*;
use crate::present::{Lines, Target};

pub struct Renderer {
    pub w: i32,
    pub h: i32,
    prev_cursor: Option<Cursor>,
    blinking: Option<Cursor>,
    blink_off: bool,
    pub focused: bool,
    // The link underlined in the last frame: window row, first and last
    // window column.
    prev_hover: Option<(u16, u16, u16)>,
    // The marked cells in the last frame: window row, first and last
    // window column, colors.
    prev_marks: Vec<(u16, u16, u16, Option<u32>, Option<u32>, Option<u32>)>,
    // The rows of the frame being drawn (kept for their allocations).
    frame: Vec<RowData>,
    // The fingerprint of what each row of the window shows, if known.
    on_screen: Vec<Option<u64>>,
    // Fingerprint to the row showing it, built per frame.
    at: HashMap<u64, u16>,
    // Blend tables per text color (a terminal uses a handful).
    luts: HashMap<u32, Box<Lut>>,
    // Coverage as is, for drawn shapes (box drawing).
    linear_lut: Box<Lut>,
    // Threads for drawing and showing big updates.
    pool: Pool,
    // The lines drawn in a frame, from the first to the last (see draw).
    band: Vec<u32>,
    // Where finished lines go: the window (GDI) or a swap chain.
    target: Target,
    // The GPU renderer (D3D11 unless SVRENDERER says otherwise, src/gpu):
    // it draws the cells instead.
    gpu: Option<crate::gpu::Grid>,
    // The GPU renderer while it's made on another thread (GDI draws, unless
    // the GPU renderer has drawn the window: then it shows that last frame).
    pending: Option<crate::gpu::Pending>,
    // The window, the GPU renderer asked for, whether it has drawn the
    // window, and devices lost in a row (see recover).
    hwnd: isize,
    backend: Option<String>,
    swapped: bool,
    losses: u32,
    gpu_since: Option<std::time::Instant>,
    // Bench: SVLOSE=<ms>, when to make the device go away.
    #[cfg(feature = "bench")]
    lose_at: Option<std::time::Instant>,
    last_frame: crate::gpu::Frame,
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
    /// Copying the changed rows to the window, or GPU draw and present.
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

// A block is drawn by changing the cell colours. The other shapes are
// drawn over the text. The overlay values also go to grid.hlsl.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CursorOverlay {
    None = 0,
    Hollow = 1,
    Bar = 2,
    Underline = 3,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Cursor {
    x: u16,
    y: u16,
    overlay: CursorOverlay,
    color: Option<u32>,
}

impl Cursor {
    fn new(x: u16, y: u16, style: GhosttyCursorStyle, focused: bool) -> Self {
        let overlay = match style {
            _ if !focused => CursorOverlay::Hollow,
            GhosttyCursorStyle_GHOSTTY_CURSOR_STYLE_BAR => CursorOverlay::Bar,
            GhosttyCursorStyle_GHOSTTY_CURSOR_STYLE_UNDERLINE => CursorOverlay::Underline,
            GhosttyCursorStyle_GHOSTTY_CURSOR_STYLE_BLOCK_HOLLOW => CursorOverlay::Hollow,
            _ => CursorOverlay::None,
        };
        Self { x, y, overlay, color: None }
    }
}

struct CellDraw {
    // Looked up just before drawing (null: nothing to draw).
    glyph: *const Glyph,
    // Range in the row's codepoints for graphemes that need shaping.
    cluster: std::ops::Range<usize>,
    px: i32,
    span: i32,
    fg: Rgb,
    cp: Option<u32>,
    bold: bool,
    emoji: bool,
    underline: bool,
    strike: bool,
    overline: bool,
    cursor: CursorOverlay,
}

// The glyph pointer is only read while drawing, from boxed cache entries.
unsafe impl Send for CellDraw {}
unsafe impl Sync for CellDraw {}

impl CellDraw {
    fn lookup<'a>(&self, fonts: &'a mut Fonts, codepoints: &[u32], variant: u8) -> Option<&'a Glyph> {
        if self.cluster.is_empty() {
            fonts.glyph(self.cp?, self.bold, self.emoji, self.span as u8, variant)
        } else {
            fonts.cluster(&codepoints[self.cluster.clone()], self.bold, self.emoji, self.span as u8)
        }
    }
}

#[derive(Clone, Copy)]
struct Rgb(u32);

// A tint at 35% over the background.
fn tint_bg(bg: Rgb, tint: Rgb) -> Rgb {
    let mix = |s: u32| ((bg.0 >> s & 255) * 13 + (tint.0 >> s & 255) * 7) / 20;
    Rgb(mix(16) << 16 | mix(8) << 8 | mix(0))
}

fn selection_bg(bg: Rgb) -> Rgb {
    let mix = |v: u32| (v * 7 + 255 * 3) / 10;
    Rgb(mix(bg.0 >> 16 & 255) << 16 | mix(bg.0 >> 8 & 255) << 8 | mix(bg.0 & 255))
}

fn rgb(c: GhosttyColorRgb) -> Rgb {
    Rgb((c.r as u32) << 16 | (c.g as u32) << 8 | c.b as u32)
}

impl Renderer {
    pub fn new(hwnd: HWND) -> Renderer {
        #[cfg(feature = "bench")]
        if !hwnd.0.is_null() {
            crate::presentlog::start(hwnd);
        }
        {
            Renderer {
                w: 0,
                h: 0,
                prev_cursor: None,
                blinking: None,
                blink_off: false,
                focused: true,
                prev_hover: None,
                prev_marks: Vec::new(),
                frame: Vec::new(),
                on_screen: Vec::new(),
                at: HashMap::new(),
                luts: HashMap::new(),
                linear_lut: Box::new(Lut::linear()),
                // Half the logical processors (one per core with SMT), the
                // caller included.
                pool: Pool::new((std::thread::available_parallelism().map_or(2, |n| n.get()) / 2).clamp(1, 8) - 1),
                band: Vec::new(),
                target: Target::new(hwnd),
                gpu: None,
                pending: crate::gpu::backend_name().filter(|_| !hwnd.0.is_null()).map(|name| crate::gpu::Grid::start(hwnd, name)),
                hwnd: hwnd.0 as isize,
                backend: crate::gpu::backend_name(),
                swapped: false,
                losses: 0,
                gpu_since: None,
                #[cfg(feature = "bench")]
                lose_at: None,
                last_frame: Default::default(),
                #[cfg(feature = "bench")]
                stats: Stats::default(),
            }
        }
    }

    /// New fonts or ClearType settings: the blend tables and everything on
    /// screen are stale.
    pub fn fonts_changed(&mut self) {
        self.luts.clear();
        if let Some(g) = self.gpu.as_mut() {
            g.fonts_changed();
        }
        self.on_screen.clear();
    }

    /// Whether the frame buffer is big enough to be worth giving back when
    /// idle (a full 4K frame is 31.5 MB; a typed line's ~0.4 MB isn't).
    pub fn holds_big_buffer(&self) -> bool {
        self.band.capacity() > 4 << 20
    }

    /// Give the frame buffer back; the next big frame allocates it again.
    pub fn trim(&mut self) {
        self.band = Vec::new();
    }

    pub fn resize(&mut self, w: i32, h: i32) {
        if w == self.w && h == self.h || w <= 0 || h <= 0 {
            return;
        }
        self.w = w;
        self.h = h;
        self.target.resize(w, h);
        if let Some(g) = self.gpu.as_mut() {
            g.resize(w, h);
        }
        self.on_screen.clear();
    }

    /// Bench: a CPU renderer that draws into memory (read() returns it), to
    /// check other renderers against.
    #[cfg(any(test, feature = "bench"))]
    pub fn in_memory() -> Renderer {
        let mut r = Renderer::new(HWND::default());
        r.target = Target::Memory(Vec::new(), 0);
        r.gpu = None;
        r.pending = None;
        r
    }

    /// Bench: wait until the frame is fully drawn (a swap chain finishes
    /// on the GPU after draw returns).
    #[cfg(feature = "bench")]
    pub fn sync(&mut self) {
        self.target.sync();
        if let Some(g) = self.gpu.as_mut() {
            g.sync();
        }
    }

    /// The GPU renderer is made (gpu::READY was posted): switch to it.
    /// True when the window needs a full redraw, including a return to GDI.
    pub fn gpu_ready(&mut self) -> bool {
        let Some(made) = self.pending.as_ref().and_then(|p| p.take()) else { return false };
        self.pending = None;
        #[cfg(feature = "bench")]
        let made = if self.swapped && std::env::var_os("SVFAILRECREATE").is_some() {
            drop(made);
            Err(windows::Win32::Foundation::E_FAIL.into())
        } else {
            made
        };
        match made {
            Ok(mut g) => {
                if self.w > 0 && self.h > 0 {
                    g.resize(self.w, self.h);
                }
                self.gpu = Some(g);
                self.swapped = true;
                self.gpu_since = Some(std::time::Instant::now());
                self.on_screen.clear();
                crate::presentlog::mark_n("gpu-ready", self.hwnd as u64);
                #[cfg(feature = "bench")]
                {
                    let hwnd = HWND(self.hwnd as *mut _);
                    let wrong = self.gpu.as_mut().is_some_and(|g| g.wrong_gpu(hwnd));
                    let name = self.gpu.as_ref().map_or("", |g| g.name.as_str());
                    crate::presentlog::line(format_args!("G {} {name}", if wrong { "wrong-gpu" } else { "same-gpu" }));
                    self.lose_at = std::env::var("SVLOSE").ok().and_then(|v| v.parse().ok()).map(|ms| std::time::Instant::now() + std::time::Duration::from_millis(ms));
                }
                true
            }
            // Before the GPU renderer drew GDI keeps drawing; after, try again.
            Err(e) if self.swapped => {
                eprintln!("GPU renderer unavailable: {e}");
                #[cfg(feature = "bench")]
                crate::presentlog::line(format_args!("E {e}"));
                self.recover();
                !self.swapped
            }
            Err(e) => {
                eprintln!("GPU renderer unavailable, drawing with GDI: {e}");
                false
            }
        }
    }

    /// The window moved to another monitor: if another GPU drives it (hybrid
    /// graphics), make the renderer again on that GPU (drawing on one GPU
    /// for another's monitor copies every frame across).
    pub fn monitor_changed(&mut self) {
        let hwnd = HWND(self.hwnd as *mut _);
        if self.gpu.as_mut().is_some_and(|g| g.wrong_gpu(hwnd)) {
            self.gpu = None;
            crate::presentlog::mark("gpu-moved");
            let name = self.backend.clone().unwrap_or_else(|| "d3d11".into());
            self.pending = Some(crate::gpu::Grid::start(hwnd, name));
        }
    }

    /// The GPU device is gone: make the renderer again for this window, on
    /// another thread (~0.2 s; the window shows its last frame meanwhile).
    /// After three devices lost or not made within 30 s of each other: GDI
    /// (it can draw the window again once the composition swapchain's
    /// visual is off it).
    fn recover(&mut self) {
        self.gpu = None;
        // Losses count when they come close together: a device that ran a
        // while (until a driver update, say) starts the count again.
        if self.gpu_since.take().is_some_and(|t| t.elapsed() > std::time::Duration::from_secs(30)) {
            self.losses = 0;
        }
        self.losses += 1;
        crate::presentlog::mark_n("gpu-lost", self.hwnd as u64);
        // Lost again and again: GDI.
        if self.losses >= 3 {
            self.swapped = false;
            self.on_screen.clear();
            crate::presentlog::mark("gdi-back");
            return;
        }
        let name = self.backend.clone().unwrap_or_else(|| "d3d11".into());
        self.pending = Some(crate::gpu::Grid::start(HWND(self.hwnd as *mut _), name));
    }

    /// Bench: wait for the GPU renderer, if one is being made.
    #[cfg(feature = "bench")]
    pub fn wait_gpu(&mut self) {
        if let Some(made) = self.pending.take().and_then(|p| p.wait()) {
            match made {
                Ok(mut g) => {
                    if self.w > 0 && self.h > 0 {
                        g.resize(self.w, self.h);
                    }
                    self.gpu = Some(g);
                    self.on_screen.clear();
                }
                Err(e) => eprintln!("GPU renderer unavailable, drawing with GDI: {e}"),
            }
        }
    }

    /// DirectComposition retains the frame already drawn on WM_SIZE.
    /// GDI needs the exposed area painted, and a failed present uses
    /// WM_PAINT to recover the device even if there's no more output.
    pub fn needs_paint(&mut self) -> bool {
        self.on_screen.is_empty() || self.gpu.as_mut().is_none_or(|g| g.lost())
    }

    /// Whether a frame can be shown now without waiting for a free buffer
    /// (GPU renderer; GDI always can).
    pub fn ready(&mut self) -> bool {
        // A lost presenter may never free another buffer. Let prepare()
        // recover it instead of scheduling more availability checks.
        self.gpu.as_mut().is_none_or(|g| g.ready() || g.lost())
    }

    pub fn wait_handles(&self, out: &mut Vec<HANDLE>) {
        if let Some(g) = &self.gpu {
            g.wait_handles(out);
        }
    }

    /// Bench: keep a copy of each frame the GPU presents.
    #[cfg(feature = "bench")]
    pub fn capture(&mut self, on: bool) {
        if let Some(g) = self.gpu.as_mut() {
            g.capture(on);
        }
    }

    /// Bench: the frame as presented (when captured), else as read().
    #[cfg(feature = "bench")]
    pub fn read_presented(&mut self) -> Option<Vec<u32>> {
        self.gpu.as_mut().and_then(|g| g.presented()).or_else(|| self.read())
    }

    #[cfg(any(test, feature = "bench"))]
    pub fn read(&mut self) -> Option<Vec<u32>> {
        #[cfg(feature = "bench")]
        if let Some(g) = self.gpu.as_mut() {
            return Some(g.read(self.last_frame));
        }
        self.target.read()
    }

    /// Draw one terminal covering the window (the benchmarks); see
    /// draw_scene.
    #[cfg(any(test, feature = "bench"))]
    pub fn draw(&mut self, term: &Terminal, rs: &mut RenderState, fonts: &mut Fonts, hover: Option<(u16, u16, u16)>, full: bool) {
        let (cols, rows) = term.size();
        let view = PaneView { term, rs, x: 0, y: 0, w: cols, h: rows, sx: 0, sy: 0, fg: None, bg: None, cursor: true, hover, marks: Vec::new() };
        let mut scene = Scene { cols, rows, panes: vec![view], decor: &[], decor_dirty: &mut [], cursor: None, fill: None };
        self.draw_scene(&mut scene, fonts, full);
    }

    pub fn blinking(&self) -> bool {
        self.blinking.is_some()
    }

    pub fn blink_tick(&mut self) {
        self.blink_off = !self.blink_off;
    }

    pub fn stop_blinking(&mut self) {
        self.blinking = None;
        self.blink_off = false;
    }

    /// Draw what changed since the last frame and show it: the panes (one
    /// terminal covering the window, or tmux's panes) and decoration
    /// (borders, titles, the status line). `full` forces a complete redraw
    /// (after a resize or WM_PAINT).
    ///
    /// A window row is read again when a pane row in it changed, its
    /// decoration changed, or the cursor or the underlined link came or
    /// went. libghostty marks every row dirty when a screen scrolls (even the
    /// untouched pane of a tmux split), so each row read is fingerprinted
    /// from everything that decides its pixels: a row whose fingerprint is
    /// already on screen at the same place is left alone, a scrolled block
    /// is moved on the window (see finish), only the rest are drawn.
    pub fn draw_scene(&mut self, scene: &mut Scene, fonts: &mut Fonts, full: bool) {
        if !self.prepare() {
            return;
        }
        let (cols, rows) = (scene.cols as usize, scene.rows as usize);
        let (cw, ch) = (fonts.cell_w, fonts.cell_h);
        unsafe {
            mark!(t_update);
            let mut full = full;
            if fonts.trim_cache() {
                self.fonts_changed();
                full = true;
            }
            if let Some(g) = self.gpu.as_mut() {
                full |= g.set_size(cols as u32, rows as u32); // a new size loses the cells
                if g.nearly_full() {
                    g.fonts_changed();
                    full = true;
                    crate::presentlog::mark("atlas-reset");
                }
            }
            // A held pane already has a snapshot from the start of the hold.
            // Its completed rows may still be waiting for this draw.
            let mut infos: Vec<(GhosttyRenderStateDirty, GhosttyRenderStateColors)> = Vec::with_capacity(scene.panes.len());
            let mut cur = scene.cursor.map(|(x, y)| Cursor::new(x, y, GhosttyCursorStyle_GHOSTTY_CURSOR_STYLE_BLOCK, self.focused));
            let mut blinking = None;
            for p in scene.panes.iter_mut() {
                if !p.term.held() && ghostty_render_state_update(p.rs.raw, p.term.raw()) != GhosttyResult_GHOSTTY_SUCCESS {
                    infos.push((GhosttyRenderStateDirty_GHOSTTY_RENDER_STATE_DIRTY_FALSE, std::mem::zeroed()));
                    continue;
                }
                let mut dirty: GhosttyRenderStateDirty = 0;
                p.rs.get(GhosttyRenderStateData_GHOSTTY_RENDER_STATE_DATA_DIRTY, &mut dirty);
                let mut colors: GhosttyRenderStateColors = std::mem::zeroed();
                colors.size = std::mem::size_of::<GhosttyRenderStateColors>();
                p.rs.get(GhosttyRenderStateData_GHOSTTY_RENDER_STATE_DATA_COLORS, &mut colors);
                if p.cursor && cur.is_none() {
                    let cursor = p.rs.cursor();
                    if cursor.visible && cursor.viewport_has_value {
                        let x = cursor.viewport_x.saturating_sub(cursor.wide_tail as u16);
                        let y = cursor.viewport_y;
                        if x >= p.sx && y >= p.sy && x - p.sx < p.w && y - p.sy < p.h {
                            let mut c = Cursor::new(p.x + (x - p.sx), p.y + (y - p.sy), cursor.visual_style, self.focused);
                            c.color = colors.cursor_has_value.then(|| rgb(colors.cursor).0);
                            cur = Some(c);
                            if self.focused && cursor.blinking {
                                blinking = cur;
                            }
                        }
                    }
                }
                // A whole window changed: nothing on screen can be trusted.
                if dirty == GhosttyRenderStateDirty_GHOSTTY_RENDER_STATE_DIRTY_FULL && p.x == 0 && p.y == 0 && p.w as usize >= cols && p.h as usize >= rows {
                    full = true;
                }
                infos.push((dirty, colors));
            }
            // A moved cursor or a new shape starts visible.
            if blinking != self.blinking {
                self.blinking = blinking;
                self.blink_off = false;
            }
            if self.blink_off {
                cur = None;
            }
            // The text color for a cursor overlay and the color of what no
            // pane covers: the scene's, or the (first) terminal's.
            let (def_fg, fill) = match (scene.fill, infos.first()) {
                (Some(f), _) => (Rgb(0xffffff), Rgb(f)),
                (None, Some((_, c))) => (scene.panes[0].fg.map_or_else(|| rgb(c.foreground), Rgb), scene.panes[0].bg.map_or_else(|| rgb(c.background), Rgb)),
                (None, None) => (Rgb(0xffffff), Rgb(0)),
            };
            let overlay_color = cur.and_then(|c| c.color).map_or(def_fg, Rgb);
            let hover = scene.panes.iter().find_map(|p| p.hover.map(|(r, a, b)| (r, p.x + a.saturating_sub(p.sx), p.x + b.saturating_sub(p.sx))));
            // The window rows to read again.
            let mut need = vec![full; rows];
            for (y, d) in scene.decor_dirty.iter().enumerate().take(rows) {
                need[y] |= *d;
            }
            for (p, (dirty, _)) in scene.panes.iter_mut().zip(&infos) {
                let (top, bottom) = (p.y as usize, (p.y as usize + p.h as usize).min(rows));
                if *dirty == GhosttyRenderStateDirty_GHOSTTY_RENDER_STATE_DIRTY_FULL {
                    need[top..bottom.max(top)].iter_mut().for_each(|n| *n = true);
                } else if *dirty != GhosttyRenderStateDirty_GHOSTTY_RENDER_STATE_DIRTY_FALSE {
                    ghostty_render_state_get(p.rs.raw, GhosttyRenderStateData_GHOSTTY_RENDER_STATE_DATA_ROW_ITERATOR, &mut p.rs.rows as *mut _ as *mut c_void);
                    skip_rows(p.rs.rows, p.sy);
                    let mut y = top;
                    while y < bottom && ghostty_render_state_row_iterator_next(p.rs.rows) {
                        let mut row_dirty = false;
                        ghostty_render_state_row_get(p.rs.rows, GhosttyRenderStateRowData_GHOSTTY_RENDER_STATE_ROW_DATA_DIRTY, &mut row_dirty as *mut bool as *mut c_void);
                        need[y] |= row_dirty;
                        y += 1;
                    }
                }
            }
            if cur != self.prev_cursor {
                for c in [cur, self.prev_cursor].into_iter().flatten() {
                    if (c.y as usize) < rows {
                        need[c.y as usize] = true;
                    }
                }
            }
            if hover != self.prev_hover {
                for h in [hover, self.prev_hover].into_iter().flatten() {
                    if (h.0 as usize) < rows {
                        need[h.0 as usize] = true;
                    }
                }
            }
            // Marked cells (copy mode), in window cells: rows where they
            // came, went or changed color.
            let mut marks: Vec<(u16, u16, u16, Option<u32>, Option<u32>, Option<u32>)> = Vec::new();
            for p in scene.panes.iter() {
                for m in &p.marks {
                    if m.row < p.sy || m.row - p.sy >= p.h || m.b < p.sx || m.a - m.a.min(p.sx) >= p.w {
                        continue;
                    }
                    let (a, b) = (m.a.max(p.sx) - p.sx, (m.b - p.sx).min(p.w - 1));
                    marks.push((p.y + m.row - p.sy, p.x + a, p.x + b, m.fg, m.bg, m.tint));
                }
            }
            if marks != self.prev_marks {
                for m in marks.iter().chain(self.prev_marks.iter()) {
                    if (m.0 as usize) < rows {
                        need[m.0 as usize] = true;
                    }
                }
            }
            if self.on_screen.len() != rows {
                need.iter_mut().for_each(|n| *n = true);
            }
            if !need.iter().any(|&n| n) {
                return;
            }
            if full {
                self.on_screen.clear();
            }
            add!(self.update, t_update);

            // 1. Read the rows: each pane's part (in a fixed order, so the
            // same pixels give the same fingerprint), then the decoration,
            // then a fill where neither is. Each pixel gets one background.
            mark!(t_cells);
            let mut frame = std::mem::take(&mut self.frame);
            frame.resize_with(frame.len().max(rows), RowData::default);
            self.on_screen.resize(rows, None);
            for (yi, rd) in frame[..rows].iter_mut().enumerate() {
                rd.action = Action::Keep;
                if need[yi] {
                    rd.cells.clear();
                    rd.codepoints.clear();
                    rd.runs.clear();
                }
            }
            let mut shade = vec![false; rows];
            for (p, (_, colors)) in scene.panes.iter_mut().zip(&infos) {
                let def_fg = p.fg.map_or_else(|| rgb(colors.foreground), Rgb);
                let def_bg = p.bg.map_or_else(|| rgb(colors.background), Rgb);
                let ctx = CellCtx { palette: &colors.palette, def_fg, def_bg, cw, cur, hover: p.hover };
                let (top, bottom) = (p.y as usize, (p.y as usize + p.h as usize).min(rows));
                let (x0, x1) = (p.x as i32 * cw, (p.x as i32 + p.w as i32) * cw);
                ghostty_render_state_get(p.rs.raw, GhosttyRenderStateData_GHOSTTY_RENDER_STATE_DATA_ROW_ITERATOR, &mut p.rs.rows as *mut _ as *mut c_void);
                skip_rows(p.rs.rows, p.sy);
                let mut y = top;
                while y < bottom && ghostty_render_state_row_iterator_next(p.rs.rows) {
                    if need[y] {
                        let rd = &mut frame[y];
                        // Selected cells in this row, inclusive.
                        let mut row_sel: GhosttyRenderStateRowSelection = std::mem::zeroed();
                        row_sel.size = std::mem::size_of::<GhosttyRenderStateRowSelection>();
                        let selected = (ghostty_render_state_row_get(p.rs.rows, GhosttyRenderStateRowData_GHOSTTY_RENDER_STATE_ROW_DATA_SELECTION, &mut row_sel as *mut _ as *mut c_void)
                            == GhosttyResult_GHOSTTY_SUCCESS)
                            .then_some((row_sel.start_x, row_sel.end_x));
                        ghostty_render_state_row_get(p.rs.rows, GhosttyRenderStateRowData_GHOSTTY_RENDER_STATE_ROW_DATA_CELLS, &mut p.rs.cells as *mut _ as *mut c_void);
                        let n0 = rd.runs.len();
                        // This row's marked cells (marks are sorted by row).
                        let row = (y - top) as u16 + p.sy;
                        let first = p.marks.partition_point(|m| m.row < row);
                        let last = p.marks.partition_point(|m| m.row <= row);
                        shade[y] |= read_cells(p.rs.cells, rd, &ctx, p.x, y as u16, selected, &p.marks[first..last], p.sx, p.w);
                        // Past the terminal's columns, if it's narrower.
                        let end = if rd.runs.len() > n0 { rd.runs.last().map_or(x0, |r| r.1) } else { x0 };
                        if end < x1 {
                            rd.runs.push((end, x1, def_bg.0));
                        }
                    }
                    y += 1;
                }
                // Past the terminal's rows, if it's shorter.
                for yi in y..bottom.max(y) {
                    if need[yi] {
                        frame[yi].runs.push((x0, x1, def_bg.0));
                    }
                }
            }
            let mut covered = vec![false; cols];
            for (yi, rd) in frame[..rows].iter_mut().enumerate() {
                if !need[yi] {
                    continue;
                }
                covered.iter_mut().for_each(|c| *c = false);
                for p in scene.panes.iter() {
                    if yi >= p.y as usize && yi < (p.y + p.h) as usize {
                        covered[(p.x as usize).min(cols)..((p.x + p.w) as usize).min(cols)].iter_mut().for_each(|c| *c = true);
                    }
                }
                if !scene.decor.is_empty() {
                    let line = &scene.decor[yi * cols..(yi + 1) * cols];
                    // Decoration over a pane (a message over its last row, a
                    // scroll position) hides the pane's text there.
                    rd.cells.retain(|c| line.get((c.px / cw) as usize).is_none_or(|d| d.is_none()));
                    for (x, d) in line.iter().enumerate() {
                        let Some(d) = d else { continue };
                        let span = if d.wide { 2 } else { 1 };
                        covered[x..(x + span).min(cols)].iter_mut().for_each(|c| *c = true);
                        let px = x as i32 * cw;
                        let (mut fg, mut bg) = (Rgb(d.fg), Rgb(d.bg));
                        let at = cur.filter(|c| (c.x, c.y) == (x as u16, yi as u16));
                        let cursor = at.map_or(CursorOverlay::None, |c| c.overlay);
                        if at.is_some() && cursor == CursorOverlay::None {
                            (fg, bg) = (bg, fg);
                        }
                        match rd.runs.last_mut() {
                            Some(run) if run.2 == bg.0 && run.1 == px => run.1 = px + cw * span as i32,
                            _ => rd.runs.push((px, px + cw * span as i32, bg.0)),
                        }
                        let cp = (d.ch > ' ' as u32).then_some(d.ch);
                        if cp.is_some() || d.underline || cursor != CursorOverlay::None {
                            shade[yi] |= cp.is_some_and(crate::boxdraw::is_shade);
                            let emoji = cp.is_some_and(crate::font::emoji_presentation);
                            rd.cells.push(CellDraw { glyph: std::ptr::null(), cluster: 0..0, px, span: span as i32, fg, cp, bold: d.bold, emoji, underline: d.underline, strike: false, overline: false, cursor });
                        }
                    }
                }
                // The fill: cells nothing covers, and the margin past the
                // last column.
                let mut x = 0;
                while x < cols {
                    if covered[x] {
                        x += 1;
                        continue;
                    }
                    let a = x;
                    while x < cols && !covered[x] {
                        x += 1;
                    }
                    rd.runs.push((a as i32 * cw, x as i32 * cw, fill.0));
                }
                if (cols as i32 * cw) < self.w {
                    rd.runs.push((cols as i32 * cw, self.w, fill.0));
                }
                // Shades are pixel patterns in phase with the screen, so
                // their pixels depend on the row's position.
                rd.fp = fingerprint(rd, shade[yi].then_some(yi as i32 * ch & 1));
                // Overlay color is a frame constant, absent from the cell data.
                if cur.is_some_and(|c| c.y as usize == yi && c.overlay != CursorOverlay::None) {
                    rd.fp ^= overlay_color.0 as u64;
                }
                rd.action = if self.on_screen[yi] == Some(rd.fp) { Action::Keep } else { Action::Render };
            }
            add!(self.cells, t_cells);

            self.finish(frame, rows, fonts, full, overlay_color, fill);
            for p in scene.panes.iter() {
                ghostty_render_state_clean(p.rs.raw);
            }
            scene.decor_dirty.iter_mut().for_each(|d| *d = false);
            self.prev_cursor = cur;
            self.prev_hover = hover;
            self.prev_marks = marks;
        }
    }
}

/// A terminal shown in part of the window (a tmux pane).
pub struct PaneView<'a> {
    pub term: &'a Terminal,
    pub rs: &'a mut RenderState,
    /// Where, in window cells: the part of the pane in view.
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
    /// The pane's column and row shown at (x, y): 0 unless the window
    /// shows only part of a layout bigger than itself (panned).
    pub sx: u16,
    pub sy: u16,
    /// Default colors instead of the terminal's (tmux window styles).
    pub fg: Option<u32>,
    pub bg: Option<u32>,
    /// Its cursor is the window's (the active pane).
    pub cursor: bool,
    /// The link under the mouse: window row, pane columns (inclusive).
    pub hover: Option<(u16, u16, u16)>,
    /// Cells in other colors (copy mode), in the terminal's view, sorted by row.
    pub marks: Vec<Mark>,
}

/// One cell of decoration: borders, titles, the status line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecorCell {
    /// The character (a space or 0 draws only the background).
    pub ch: u32,
    pub fg: u32,
    pub bg: u32,
    pub bold: bool,
    pub underline: bool,
    /// Takes this cell and the next.
    pub wide: bool,
}

pub struct Scene<'a> {
    pub cols: u16,
    pub rows: u16,
    pub panes: Vec<PaneView<'a>>,
    /// cols x rows; None where a pane (or nothing) is.
    pub decor: &'a [Option<DecorCell>],
    /// Rows whose decoration changed; cleared once drawn.
    pub decor_dirty: &'a mut [bool],
    /// The cursor's cell when it's in the decoration (a prompt).
    pub cursor: Option<(u16, u16)>,
    /// Anything not covered by a pane or decoration; None: the first
    /// pane's background.
    pub fill: Option<u32>,
}

// What reading a terminal row needs to know.
struct CellCtx<'a> {
    palette: &'a [GhosttyColorRgb; 256],
    def_fg: Rgb,
    def_bg: Rgb,
    cw: i32,
    // The cursor and the hovered link, in window cells.
    cur: Option<Cursor>,
    hover: Option<(u16, u16, u16)>,
}

fn resolve(ctx: &CellCtx, c: &GhosttyStyleColor, fallback: Rgb, bright: bool) -> Rgb {
    unsafe {
        match c.tag as GhosttyStyleColorTag {
            GhosttyStyleColorTag_GHOSTTY_STYLE_COLOR_PALETTE => {
                let mut i = c.value.palette as usize;
                if bright && i < 8 {
                    i += 8; // xterm.js drawBoldTextInBrightColors
                }
                rgb(ctx.palette[i])
            }
            GhosttyStyleColorTag_GHOSTTY_STYLE_COLOR_RGB => rgb(c.value.rgb),
            _ => fallback,
        }
    }
}

// Reads one terminal row's cells into `rd`, from window column `x0` (at
// most `max_cols` of them), as window row `y`. Returns whether the row has
// shade characters.
// A row's cells from column `sx` (the first in view), `max_cols` of them,
// at window column `x0`.
#[allow(clippy::too_many_arguments)]
unsafe fn read_cells(cells: GhosttyRenderStateRowCells, rd: &mut RowData, ctx: &CellCtx, x0: u16, y: u16, selected: Option<(u16, u16)>, marks: &[Mark], sx: u16, max_cols: u16) -> bool {
    let cw = ctx.cw;
    let seg_px = x0 as i32 * cw;
    let mut x: u16 = 0;
    let mut shade = false;
    unsafe {
        while x < sx.saturating_add(max_cols) && ghostty_render_state_row_cells_next(cells) {
            if x < sx {
                // Left of the view (a wide character across its edge
                // leaves its background to the run below).
                x += 1;
                continue;
            }
            let wx = x0 + x - sx;
            let px = wx as i32 * cw;
            let mut raw: GhosttyCell = 0;
            ghostty_render_state_row_cells_get(cells, GhosttyRenderStateRowCellsData_GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_RAW, &mut raw as *mut _ as *mut c_void);
            let mut wide: GhosttyCellWide = 0;
            ghostty_cell_get(raw, GhosttyCellData_GHOSTTY_CELL_DATA_WIDE, &mut wide as *mut _ as *mut c_void);
            if wide == GhosttyCellWide_GHOSTTY_CELL_WIDE_SPACER_TAIL || wide == GhosttyCellWide_GHOSTTY_CELL_WIDE_SPACER_HEAD {
                x += 1;
                continue; // drawn by the wide cell before it
            }
            let span = if wide == GhosttyCellWide_GHOSTTY_CELL_WIDE_WIDE { 2 } else { 1 };
            let mut style: GhosttyStyle = std::mem::zeroed();
            ghostty_render_state_row_cells_get(cells, GhosttyRenderStateRowCellsData_GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_STYLE, &mut style as *mut _ as *mut c_void);
            let flags = style.flags as u32;
            let bold = flags & 1 != 0;
            let mut fg = resolve(ctx, &style.fg_color, ctx.def_fg, bold);
            // Not style.bg_color: a cell erased with a background set
            // (tmux pane fills, vim's background) has no text and keeps
            // that color in the cell itself. BG_COLOR resolves both.
            let mut bg_rgb: GhosttyColorRgb = std::mem::zeroed();
            let mut bg = if ghostty_render_state_row_cells_get(cells, GhosttyRenderStateRowCellsData_GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_BG_COLOR, &mut bg_rgb as *mut _ as *mut c_void)
                == GhosttyResult_GHOSTTY_SUCCESS
            {
                rgb(bg_rgb)
            } else {
                ctx.def_bg
            };
            if flags & (1 << 4) != 0 {
                std::mem::swap(&mut fg, &mut bg); // inverse
            }
            if let Some(m) = marks.iter().find(|m| x >= m.a && x <= m.b) {
                match m.tint {
                    Some(t) => bg = tint_bg(bg, Rgb(t)),
                    None => (fg, bg) = (m.fg.map_or(ctx.def_fg, Rgb), m.bg.map_or(ctx.def_bg, Rgb)),
                }
            }
            let at = ctx.cur.filter(|c| (c.x, c.y) == (wx, y));
            let cursor = at.map_or(CursorOverlay::None, |c| c.overlay);
            if let Some(c) = at && cursor == CursorOverlay::None {
                (fg, bg) = (ctx.def_bg, c.color.map_or(ctx.def_fg, Rgb));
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
                Some(run) if run.2 == bg.0 && run.1 >= seg_px && run.1 <= px => run.1 = px + cw * span,
                last => {
                    let start = last.map_or(0, |r| r.1).clamp(seg_px, px);
                    rd.runs.push((start, px + cw * span, bg.0));
                }
            }

            let mut len: u32 = 0;
            ghostty_render_state_row_cells_get(cells, GhosttyRenderStateRowCellsData_GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_GRAPHEMES_LEN, &mut len as *mut _ as *mut c_void);
            let mut cp = None;
            let mut cluster = 0..0;
            let mut emoji = false;
            if len == 1 && flags & (1 << 5) == 0 {
                // The raw cell already holds a single codepoint. Only a
                // grapheme cluster needs a separate buffer.
                let mut c = 0u32;
                ghostty_cell_get(raw, GhosttyCellData_GHOSTTY_CELL_DATA_CODEPOINT, &mut c as *mut _ as *mut c_void);
                // Editors paint long runs of spaces. Their background is
                // already in the run above, and decorations are added below.
                if c != b' ' as u32 {
                    cp = Some(c);
                    emoji = crate::font::emoji_presentation(c);
                    shade |= crate::boxdraw::is_shade(c);
                }
            } else if len > 1 && flags & (1 << 5) == 0 {
                let start = rd.codepoints.len();
                rd.codepoints.resize(start + len as usize, 0);
                let cps = &mut rd.codepoints[start..];
                let mut buf = GhosttyCodepointBuffer { ptr: cps.as_mut_ptr(), cap: cps.len(), len: 0 };
                let rc = ghostty_render_state_row_cells_get(cells, GhosttyRenderStateRowCellsData_GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_GRAPHEMES_BUF, &mut buf as *mut _ as *mut c_void);
                if rc == GhosttyResult_GHOSTTY_SUCCESS && buf.len == cps.len() {
                    cp = Some(cps[0]);
                    emoji = match cps[1] {
                        0xFE0E => false,
                        0xFE0F => true,
                        _ => crate::font::emoji_presentation(cps[0]),
                    };
                    if cps[1..].iter().any(|&c| c != 0xFE0E && c != 0xFE0F) {
                        cluster = start..start + cps.len();
                    }
                    shade |= crate::boxdraw::is_shade(cps[0]);
                }
            }
            let hovered = ctx.hover.is_some_and(|(r, a, b)| r == y && x >= a && x <= b);
            let underline = (style.flags >> 8) & 7 != 0 || hovered;
            let strike = flags & (1 << 6) != 0;
            let overline = flags & (1 << 7) != 0;
            if cp.is_some() || underline || strike || overline || cursor != CursorOverlay::None {
                rd.cells.push(CellDraw { glyph: std::ptr::null(), cluster, px, span, fg, cp, bold, emoji, underline, strike, overline, cursor });
            }
            // The iterator visits the spacer after a wide glyph separately.
            x += 1;
        }
    }
    shade
}

// Step a row iterator past `n` rows (a pane's rows above the view).
unsafe fn skip_rows(rows: GhosttyRenderStateRowIterator, n: u16) {
    for _ in 0..n {
        if !unsafe { ghostty_render_state_row_iterator_next(rows) } {
            break;
        }
    }
}

impl Renderer {
    // Before reading a frame: whether there's a window to draw (and a
    // renderer that can draw it).
    fn prepare(&mut self) -> bool {
        if self.w <= 0 || self.h <= 0 {
            return false;
        }
        if self.gpu.as_mut().is_some_and(|g| g.lost()) {
            self.recover();
        }
        // A new GPU renderer is being made: the window keeps its last frame.
        !(self.gpu.is_none() && self.swapped)
    }

    // After the rows that may have changed are read (with their
    // fingerprints and actions): move, draw and show them.
    fn finish(&mut self, mut frame: Vec<RowData>, rows: usize, fonts: &mut Fonts, full: bool, def_fg: Rgb, def_bg: Rgb) {
        let (cw, ch) = (fonts.cell_w, fonts.cell_h);
        let blend_params = fonts.blend;
        if self.gpu.is_some() {
            self.draw_gpu(&mut frame[..rows], fonts, cw, ch, def_fg, def_bg, full);
            self.frame = frame;
            return;
        }

        // 2. Rows whose pixels are on screen at another row. The longest
        // block moved by one distance (a scroll) is moved by scrolling
        // the window's surface (~0.2 ms against ~3-4 ms to copy a 4K
        // frame). It goes first, so it can't move rows drawn below. The
        // rows it uncovers keep their pixels, which are right for any
        // that didn't change. Other moved rows are just drawn again.
        mark!(t_moves);
        if !full && frame[..rows].iter().any(|r| r.action == Action::Render) {
            self.at.clear();
            for (sy, fp) in self.on_screen.iter().enumerate() {
                if let Some(fp) = fp {
                    self.at.entry(*fp).or_insert(sy as u16);
                }
            }
            // The distance most rows moved by: repeated lines (blank,
            // or the same text) are on screen at several rows, and the
            // one at this distance keeps the scrolled block whole.
            let mut votes: HashMap<i32, u32> = HashMap::new();
            for (yi, rd) in frame[..rows].iter().enumerate() {
                if rd.action == Action::Render {
                    if let Some(&src) = self.at.get(&rd.fp) {
                        *votes.entry(src as i32 - yi as i32).or_default() += 1;
                    }
                }
            }
            let delta = votes.into_iter().filter(|v| v.0 != 0).max_by_key(|v| v.1).map(|v| v.0);
            for (yi, rd) in frame[..rows].iter_mut().enumerate() {
                if rd.action != Action::Render {
                    continue;
                }
                let along = delta.map(|d| yi as i32 + d).filter(|&s| s >= 0 && (s as usize) < rows && self.on_screen[s as usize] == Some(rd.fp));
                if let Some(src) = along {
                    rd.action = Action::Move(src as u16);
                } else if let Some(&src) = self.at.get(&rd.fp) {
                    if src as usize != yi {
                        rd.action = Action::Move(src);
                    }
                }
            }
            let block = scroll_block(&frame[..rows]);
            for (yi, rd) in frame[..rows].iter_mut().enumerate() {
                if let Action::Move(_) = rd.action {
                    let scrolled = block.is_some_and(|(s, e, _)| (yi as i32) >= s && (yi as i32) < e);
                    rd.action = if scrolled { Action::Scrolled } else { Action::Render };
                }
            }
            if let Some((start, end, delta)) = block {
                // Window rows [start + delta, end + delta) move to [start, end).
                let (top, bottom) = (start.min(start + delta), end.max(end + delta));
                self.target.scroll(self.w, top * ch, bottom * ch, -delta * ch);
                // The scroll moved what was on screen: rows uncovered by
                // it still show their old pixels, the moved rows theirs.
                let before = self.on_screen.clone();
                for yi in start..end {
                    self.on_screen[yi as usize] = before[(yi + delta) as usize];
                }
            }
            #[cfg(feature = "bench")]
            {
                self.stats.moved += frame[..rows].iter().filter(|r| r.action == Action::Scrolled).count() as u32;
            }
        }
        add!(self.moves, t_moves);

        // 3. Draw the rest into one buffer, on the pool when there are
        // enough rows, then copy it to the window from this thread in one
        // batch: each run of adjacent rows in one copy. Copying rows as
        // each thread finished them let the compositor show a frame
        // half-drawn, in several bands (measured: 55 of 60 full-screen
        // background switches seen torn). Backgrounds first, then the
        // text over them (a glyph wider than its cell, ➜ from a fallback
        // font, overflows into the next one, as in xterm.js, instead of
        // being cut off). Glyphs and blend tables are looked up (and
        // made) here.
        mark!(t_text);
        // Per-color blend tables are 1 KiB each. Rebuild only colors in
        // use if a stream of truecolor output fills the cache.
        if self.luts.len() >= crate::gpu::MAX_LUTS as usize {
            self.luts.clear();
        }
        let mut todo: Vec<usize> = Vec::new();
        for (yi, rd) in frame[..rows].iter_mut().enumerate() {
            if rd.action != Action::Render {
                continue;
            }
            todo.push(yi);
            let py = yi as i32 * ch;
            for d in rd.cells.iter_mut() {
                let variant = (d.px & 1 | (py & 1) << 1) as u8;
                let g = d.lookup(fonts, &rd.codepoints, variant);
                d.glyph = g.map_or(std::ptr::null(), |g| g as *const Glyph);
                if let Some(g) = unsafe { d.glyph.as_ref() } {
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
        // Below the last row (after a resize), as one more "row".
        let rows_bottom = rows as i32 * ch;
        let margin = full && rows_bottom < self.h;
        let jobs = todo.len() + margin as usize;
        // Pixel lines [top, bottom) drawn this frame, top to bottom.
        let mut spans: Vec<(i32, i32)> = todo.iter().map(|&yi| (yi as i32 * ch, (yi as i32 + 1) * ch)).collect();
        if margin {
            spans.push((rows_bottom, self.h));
        }
        if jobs > 0 {
            // Runs of adjacent lines, each copied to the window in one
            // go, packed one after another in the buffer: a frame that
            // draws the top line and a few at the bottom needs only those.
            let mut runs: Vec<(i32, i32, i32)> = Vec::new(); // top, bottom, first buffer line
            let mut used = 0;
            for &(top, bottom) in &spans {
                match runs.last_mut() {
                    Some(r) if r.1 == top => r.1 = bottom,
                    _ => runs.push((top, bottom, used)),
                }
                used += bottom - top;
            }
            let w = self.w;
            let n = (used * w) as usize;
            if self.band.len() < n {
                self.band.resize(n, 0);
            }
            let base = self.band.as_mut_ptr() as usize;
            let runs_ref = &runs;
            // The buffer lines for window lines [top, bottom) (within one run).
            let canvas = move |top: i32, bottom: i32| {
                let r = runs_ref.iter().find(|r| r.0 <= top && top < r.1).expect("drawn lines are in a run");
                Canvas { bits: (base as *mut u32).wrapping_add(((r.2 + top - r.0) * w) as usize), w, top, h: bottom - top }
            };
            let ctx = RowCtx { cw, ch, def_fg, luts: &self.luts, linear: &self.linear_lut };
            let (todo_ref, frame_ref, spans_ref) = (&todo, &frame, &spans);
            // Each job writes only its own lines of the buffer.
            let draw_jobs = |range: std::ops::Range<usize>| {
                for j in range {
                    let (top, bottom) = spans_ref[j];
                    match todo_ref.get(j) {
                        Some(&yi) => draw_row(&ctx, canvas(top, bottom), &frame_ref[yi]),
                        None => canvas(top, bottom).fill(0, top, w, bottom - top, def_bg),
                    }
                }
            };
            if jobs >= PARALLEL_ROWS {
                let tasks = (self.pool.size() * 2).min(jobs);
                let per = jobs.div_ceil(tasks);
                self.pool.run(tasks, &|t| draw_jobs(t * per..((t + 1) * per).min(jobs)));
            } else {
                draw_jobs(0..jobs);
            }
            let lines: Vec<Lines> = runs.iter().map(|&(top, bottom, _)| Lines { top, h: bottom - top, bits: canvas(top, bottom).bits }).collect();
            self.target.copy(w, &lines);
        }
        self.target.finish();
        #[cfg(feature = "bench")]
        crate::presentlog::frame();
        for &yi in &todo {
            self.on_screen[yi] = Some(frame[yi].fp);
        }
        self.frame = frame;
        add!(self.text, t_text);
    }

    // The GPU path: upload the rows that changed, then draw them.
    #[allow(clippy::too_many_arguments)]
    fn draw_gpu(&mut self, frame: &mut [RowData], fonts: &mut Fonts, cw: i32, ch: i32, def_fg: Rgb, def_bg: Rgb, full: bool) {
        mark!(t_text);
        let gpu = self.gpu.as_mut().unwrap();
        let mut cells: Vec<crate::gpu::CellIn> = Vec::new();
        let mut changed = full;
        for (yi, rd) in frame.iter_mut().enumerate() {
            if rd.action != Action::Render {
                continue;
            }
            changed = true;
            cells.clear();
            let py = yi as i32 * ch;
            for d in rd.cells.iter() {
                let variant = (d.px & 1 | (py & 1) << 1) as u8;
                let g = d.lookup(fonts, &rd.codepoints, variant);
                let flags = d.underline as u32 | (d.strike as u32) << 1 | (d.overline as u32) << 2
                    | ((d.span == 2) as u32) << 3 | (d.cursor as u32) << 4;
                cells.push(crate::gpu::CellIn { col: (d.px / cw) as u32, glyph: g.map_or(std::ptr::null(), |g| g as *const Glyph), fg: d.fg.0, flags });
            }
            gpu.write_row(yi as u32, &rd.runs, &cells, fonts);
            self.on_screen[yi] = Some(rd.fp);
            #[cfg(feature = "bench")]
            {
                self.stats.rows += 1;
            }
        }
        gpu.upload_rows();
        self.last_frame = crate::gpu::Frame { cw: cw as u32, ch: ch as u32, def_bg: def_bg.0, def_fg: def_fg.0, width: self.w as u32, height: self.h as u32, ..Default::default() };
        add!(self.text, t_text);
        if changed {
            mark!(t_blit);
            // Exercise loss during submission, after prepare() succeeded.
            #[cfg(feature = "bench")]
            if self.lose_at.is_some_and(|t| std::time::Instant::now() >= t) {
                self.lose_at = None;
                gpu.lose();
            }
            if gpu.draw(self.last_frame, full) {
                crate::presentlog::frame();
            } else {
                // This may be the last output for a while. A full repaint
                // retries the missing frame and checks for device loss.
                unsafe {
                    let _ = windows::Win32::Graphics::Gdi::InvalidateRect(Some(HWND(self.hwnd as *mut _)), None, false);
                }
            }
            add!(self.blit, t_blit);
        }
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
    codepoints: Vec<u32>,
    runs: Vec<(i32, i32, u32)>,
    fp: u64,
    action: Action,
}

#[test]
fn failed_gpu_recreation_requests_the_first_gdi_frame() {
    let mut r = Renderer::in_memory();
    r.swapped = true;
    r.losses = 2;
    r.on_screen.push(Some(42));
    let (tx, rx) = std::sync::mpsc::channel();
    tx.send(Err(windows::Win32::Foundation::E_FAIL.into())).unwrap();
    r.pending = Some(crate::gpu::Pending::Thread(rx));
    assert!(r.gpu_ready(), "idle window needs a redraw on fallback");
    assert!(!r.swapped && r.pending.is_none() && r.on_screen.is_empty());
}

#[test]
fn unicode_cell_positions() {
    let effects = crate::ghostty::Effects {
        reply: Box::new(|_| {}), clipboard_write: Box::new(|_| {}), clipboard_read: Box::new(|| None),
        render_hold: Box::new(|_| {}), title_changed: Box::new(|| {}),
    };
    let mut term = Terminal::new(12, 3, effects);
    term.write(format!("漢A字B\x1b[1;11H界\x1b[2;1H⚡︎⚡️\u{f0004}\x1b[3;1He{}!", "\u{301}".repeat(40)).as_bytes());
    let mut fonts = Fonts::new(96, None).unwrap();
    let mut r = Renderer::in_memory();
    r.resize(12 * fonts.cell_w, 3 * fonts.cell_h);
    r.draw(&term, &mut RenderState::new(), &mut fonts, None, true);
    let cells: Vec<_> = r.frame[0].cells.iter().filter_map(|d| Some((char::from_u32(d.cp?)?, d.px / fonts.cell_w, d.span))).collect();
    assert_eq!(cells, [('漢', 0, 2), ('A', 2, 1), ('字', 3, 2), ('B', 5, 1), ('界', 10, 2)]);
    let presentation: Vec<_> = r.frame[1].cells.iter().filter_map(|d| d.cp.map(|cp| (cp, d.emoji))).collect();
    assert_eq!(presentation, [(0x26a1, false), (0x26a1, true), (0xf0004, false)]);
    let row = &r.frame[2];
    assert_eq!(row.cells[0].cluster.len(), 41);
    assert_eq!(row.cells[1].px, fonts.cell_w);
}

#[test]
fn spaces_keep_background_and_decorations_without_glyphs() {
    let mut term = Terminal::new(12, 1, crate::ghostty::Effects {
        reply: Box::new(|_| {}), clipboard_write: Box::new(|_| {}), clipboard_read: Box::new(|| None),
        render_hold: Box::new(|_| {}), title_changed: Box::new(|| {}),
    });
    term.write(b"\x1b[?25l\x1b[48;2;20;22;27m     \x1b[4m \x1b[24;9m \x1b[0mX\x1b[53m ");
    let mut fonts = Fonts::new(96, None).unwrap();
    let mut r = Renderer::in_memory();
    r.resize(12 * fonts.cell_w, fonts.cell_h);
    r.draw(&term, &mut RenderState::new(), &mut fonts, None, true);
    let row = &r.frame[0];
    assert_eq!(row.runs[0], (0, 7 * fonts.cell_w, 0x14161b));
    assert_eq!(row.cells.len(), 4);
    assert!(row.cells[0].underline && row.cells[0].cp.is_none());
    assert!(row.cells[1].strike && row.cells[1].cp.is_none());
    assert_eq!(row.cells[2].px, 7 * fonts.cell_w);
    assert!(row.cells[3].overline && row.cells[3].cp.is_none());
    let before = row.fp;
    term.write(b"\x1b[1;8H\x1b[53mX");
    r.draw(&term, &mut RenderState::new(), &mut fonts, None, false);
    assert_ne!(before, r.frame[0].fp);
}

// Everything that decides a row's pixels, hashed (FxHash's mixing).
fn fingerprint(rd: &RowData, phase: Option<i32>) -> u64 {
    let mix = |h: u64, v: u64| (h.rotate_left(5) ^ v).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    let mut h = mix(0, phase.map_or(2, |p| p as u64));
    for &(x0, x1, c) in &rd.runs {
        h = mix(h, (x0 as u64) << 48 | (x1 as u64) << 32 | c as u64);
    }
    for d in &rd.cells {
        let flags = d.span as u64 | (d.bold as u64) << 2 | (d.emoji as u64) << 3 | (d.underline as u64) << 4 | (d.strike as u64) << 5 | (d.cursor as u64) << 6;
        h = mix(h, (d.px as u64) << 40 | flags << 32 | (d.overline as u64) << 31 | d.fg.0 as u64);
        h = mix(h, d.cp.map_or(u64::MAX, |c| c as u64));
        for &c in &rd.codepoints[d.cluster.clone()] {
            h = mix(h, c as u64);
        }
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

// Pixel lines [top, top + h) of the window, in a thread's row buffer.
#[derive(Clone, Copy)]
struct Canvas {
    bits: *mut u32,
    w: i32,
    top: i32,
    h: i32,
}

unsafe impl Send for Canvas {}
unsafe impl Sync for Canvas {}

impl Canvas {
    // One pixel line. SAFETY: callers on different threads touch
    // different lines.
    #[allow(clippy::mut_from_ref)]
    fn line(&self, y: i32) -> &mut [u32] {
        unsafe { std::slice::from_raw_parts_mut(self.bits.add(((y - self.top) * self.w) as usize), self.w as usize) }
    }

    fn fill(&self, x: i32, y: i32, w: i32, h: i32, c: Rgb) {
        let (x0, y0) = (x.max(0), y.max(self.top));
        let (x1, y1) = ((x + w).min(self.w), (y + h).min(self.top + self.h));
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        for yy in y0..y1 {
            self.line(yy)[x0 as usize..x1 as usize].fill(c.0);
        }
    }

    // Fill pixel lines y..y+h with runs of (x0, x1, color), clipped.
    fn fill_runs(&self, y: i32, h: i32, runs: &[(i32, i32, u32)]) {
        let (w, bottom) = (self.w, (y + h).min(self.top + self.h));
        for line in y.max(self.top)..bottom {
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
        let y0 = gy.max(rows.0).max(self.top);
        let x1 = (gx + l.w).min(self.w);
        let y1 = (gy + l.h).min(rows.1).min(self.top + self.h);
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

// What drawing a row needs, shared by the threads.
struct RowCtx<'a> {
    cw: i32,
    ch: i32,
    def_fg: Rgb,
    luts: &'a HashMap<u32, Box<Lut>>,
    linear: &'a Lut,
}

fn draw_row(ctx: &RowCtx, c: Canvas, rd: &RowData) {
    let (cw, ch, py) = (ctx.cw, ctx.ch, c.top);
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
        if d.overline {
            c.fill(px, py, cw * span, 1, d.fg);
        }
        match d.cursor {
            CursorOverlay::None => {}
            CursorOverlay::Bar => c.fill(px, py, (cw + 4) / 5, ch, ctx.def_fg),
            CursorOverlay::Underline => {
                let thickness = (ch + 9) / 10;
                c.fill(px, py + ch - thickness, cw * span, thickness, ctx.def_fg);
            }
            CursorOverlay::Hollow => {
                c.fill(px, py, cw, 1, ctx.def_fg);
                c.fill(px, py + ch - 1, cw, 1, ctx.def_fg);
                c.fill(px, py, 1, ch, ctx.def_fg);
                c.fill(px + cw - 1, py, 1, ch, ctx.def_fg);
            }
        }
    }
}
