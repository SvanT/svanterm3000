// GPU grid renderer (D3D11; SVRENDERER=gdi for none): the CPU only
// says what each cell holds; one full-screen pass on the GPU (grid.hlsl)
// draws every pixel, in the same order and with the same integer blend as
// render.rs's draw_row, so the two match pixel for pixel.
//
// What the GPU gets:
// - cells: 4 x u32 per cell, row by row (only changed rows are uploaded):
//   glyph (first layer | layer count << 24), text color | flags << 24
//   (underline 1, strike 2, hollow cursor 4, two cells wide 8), background,
//   blend table of the text color.
// - layers: 8 x u32 per glyph layer: left and top from the cell's origin
//   (i16 each), size, place in the atlas, flags (ClearType 1, linear 2, own
//   color 4) | blend table << 16, own color.
// - atlas: every layer's coverage mask (R, G, B for ClearType; R otherwise).
// - blend tables: 4 rows of 256 per color (ClearType R, G, B, grayscale);
//   table 0 is linear (drawn shapes).
//
// Backends (one per graphics API) only move these to the GPU, draw, and
// present: see Backend.
use crate::font::{Fonts, Glyph, Lut};
use std::collections::HashMap;

pub mod d3d11;
mod present11;

/// The atlas: always this wide, and as tall as its glyphs need, up to this
/// (the full 4096x4096 is 64 MB of GPU memory per window; a session's
/// glyphs usually fit in the first rows).
pub const ATLAS: u32 = 4096;
const ATLAS_FIRST_ROWS: u32 = 256;
pub const MAX_LAYERS: usize = 1 << 16;
pub const MAX_LUTS: u32 = 1024;

/// What the pass needs besides the buffers (a constant buffer).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Frame {
    pub cols: u32,
    pub rows: u32,
    pub cw: u32,
    pub ch: u32,
    pub def_bg: u32,
    pub def_fg: u32,
    /// How many cells a glyph can reach to its left and right.
    pub reach_left: u32,
    pub reach_right: u32,
    pub width: u32,
    pub height: u32,
    pub _pad: [u32; 2],
}

/// One graphics API. Calls per frame: a few uploads and one draw.
pub trait Backend {
    fn resize(&mut self, w: u32, h: u32);
    /// Make room for `count` cells (contents may be lost).
    fn cells_capacity(&mut self, count: usize);
    fn write_cells(&mut self, first: usize, cells: &[[u32; 4]]);
    fn write_layers(&mut self, first: usize, layers: &[[u32; 8]]);
    /// Make the atlas `rows` tall (ATLAS wide), keeping the pixels of the
    /// rows the old and new atlas share. False when it couldn't (out of GPU
    /// memory): the old one stays.
    fn atlas_rows(&mut self, rows: u32) -> bool;
    /// A rectangle of the atlas, 4 bytes per pixel.
    fn write_atlas(&mut self, x: u32, y: u32, w: u32, h: u32, rgba: &[u8]);
    /// Blend table rows (4 per table) from `first_row`.
    fn write_luts(&mut self, first_row: u32, rows: &[[u8; 256]]);
    /// Draw the frame and present it. `changed`: the pixel lines
    /// [top, bottom) that changed since the last frame, or None for all.
    fn draw(&mut self, f: &Frame, changed: Option<&[(u32, u32)]>);
    /// Wake the GPU with a tiny job, presenting nothing: an idle GPU takes
    /// ~0.15 ms longer to finish a frame, and a keypress's echo arrives a few
    /// ms after it (measured with gpuprobe lat ...-kickN).
    fn kick(&mut self) {}
    /// The device is gone (a driver update or reset, the GPU removed): the
    /// renderer must be made again (see Renderer::draw).
    fn lost(&mut self) -> bool {
        false
    }
    /// Offer this backend's device to windows made later (see
    /// d3d11::Device). Called on the windows' thread.
    fn share(&self) {}
    /// The GPU the device runs on (None: unknown, or WARP).
    fn adapter(&mut self) -> Option<i64> {
        None
    }
    /// Bench: make the device go away (SVLOSE), to test recovering.
    #[cfg_attr(not(feature = "bench"), allow(dead_code))]
    fn lose(&mut self) {}
    /// Whether a frame can be presented now without waiting for a buffer.
    /// A backend that says so keeps that buffer for the next present.
    fn ready(&mut self) -> bool {
        true
    }
    /// Present the frame again, unchanged (see Grid::keep_alive). A backend
    /// whose Present can block may skip it rather than wait.
    fn keep_alive(&mut self, f: &Frame) {
        self.draw(f, Some(&[]));
    }
    /// Whether the last present went straight to the screen (a hardware
    /// overlay) rather than through the compositor: Some(true) when DXGI
    /// says it was scanned out within a frame of presenting, Some(false)
    /// when it came later or not at all, None when it can't tell (yet).
    fn direct(&mut self, _frame_ms: f64) -> Option<bool> {
        None
    }
    /// Whether the window needs keep-alive presents and promotion bursts to
    /// stay on the direct path (a DXGI swap chain does; the composition
    /// swapchain doesn't: measured, plan step 2).
    fn latency_aids(&self) -> bool {
        true
    }
    /// Whether GDI can draw the window again once this renderer is gone (a
    /// composition swapchain's visual can be taken off the window; after a
    /// DXGI swap chain GDI never shows again: measured, gpuprobe handoff).
    fn gdi_can_return(&self) -> bool {
        false
    }
    // The rest is for the bench (--bench-render): checking and timing frames.
    /// Bench: keep a copy of each presented frame (see presented).
    #[cfg_attr(not(feature = "bench"), allow(dead_code))]
    fn capture(&mut self, _on: bool) {}
    /// Bench: the last frame presented while capturing, as it was shown.
    #[cfg_attr(not(feature = "bench"), allow(dead_code))]
    fn presented(&mut self) -> Option<Vec<u32>> {
        None
    }
    /// Bench: wait for the GPU.
    #[cfg_attr(not(feature = "bench"), allow(dead_code))]
    fn sync(&mut self);
    /// Bench: the frame's pixels (0x00RRGGBB), drawn again off screen.
    #[cfg_attr(not(feature = "bench"), allow(dead_code))]
    fn read(&mut self, f: &Frame) -> Vec<u32>;
}

/// The GPU renderer to use: SVRENDERER=d3d11 (the default: it presents
/// through the composition swapchain, see present11.rs), warp (D3D11 on
/// the CPU, as after lost devices) or gdi (none; also any value it doesn't
/// know). None: GDI draws. Remote desktop sessions default
/// to GDI: there's no local screen for a swap chain to reach directly, and
/// the GPU path is untested there.
pub fn backend_name() -> Option<String> {
    let m = std::env::var("SVRENDERER").ok();
    let remote = || unsafe { windows::Win32::UI::WindowsAndMessaging::GetSystemMetrics(windows::Win32::UI::WindowsAndMessaging::SM_REMOTESESSION) != 0 };
    let m = m.unwrap_or_else(|| if remote() { "gdi" } else { "d3d11" }.into());
    let known = matches!(m.as_str(), "d3d11" | "warp");
    known.then_some(m)
}

pub struct Grid {
    backend: Box<dyn Backend>,
    // Bench: which renderer was made (SVRENDERER's names).
    #[cfg_attr(not(feature = "bench"), allow(dead_code))]
    pub name: String,
    // Each glyph's layers, as the cell's glyph word.
    glyphs: HashMap<*const Glyph, u32>,
    layers: usize,
    // Shelf packing of the atlas, and its height now.
    shelf: (u32, u32, u32), // x, y, height of the current shelf
    atlas_rows: u32,
    luts: HashMap<u32, u32>,
    lut_count: u32,
    // When the atlas (its height in use), the layers or the blend tables
    // reach these, everything is cleared and drawn again (see nearly_full).
    limits: (u32, usize, u32),
    reach: (u32, u32),
    cols: u32,
    rows: u32,
    row_cells: Vec<[u32; 4]>,
    // Rows written since the last draw.
    dirty: Vec<u32>,
}

/// Spans [top, bottom) sorted and merged; more than a few become one.
pub fn merge(mut spans: Vec<(u32, u32)>) -> Vec<(u32, u32)> {
    spans.sort_unstable();
    let mut out: Vec<(u32, u32)> = Vec::new();
    for (a, b) in spans {
        match out.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    if out.len() > 8 {
        out = vec![(out[0].0, out.last().unwrap().1)];
    }
    out
}

/// One cell for the GPU, built from a row's draw list (see render.rs).
pub struct CellIn {
    pub col: u32,
    pub glyph: *const Glyph,
    pub fg: u32,
    pub flags: u32,
}

/// Posted to a window when its GPU renderer is ready (see Grid::start).
pub const READY: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 3;

/// A renderer being made (Grid::start): with a new device on another
/// thread, or here on a device another window made.
pub enum Pending {
    Thread(std::sync::mpsc::Receiver<windows::core::Result<Made>>),
    Here(windows::Win32::Foundation::HWND, std::cell::Cell<Option<std::rc::Rc<d3d11::Device>>>, String),
}

// Made on the init thread, then used only on the window's thread: the COM
// objects inside are never used by two threads at once.
pub struct Made(Grid);
unsafe impl Send for Made {}

impl Pending {
    /// The renderer, once it's made (or why it couldn't be).
    pub fn take(&self) -> Option<windows::core::Result<Grid>> {
        match self {
            Pending::Thread(rx) => rx.try_recv().ok().map(Self::arrived),
            Pending::Here(hwnd, device, name) => device.take().map(|d| Grid::on(*hwnd, d, name)),
        }
    }

    // A renderer made on another thread, now on the window's: its device is
    // offered to windows made later.
    fn arrived(r: windows::core::Result<Made>) -> windows::core::Result<Grid> {
        r.map(|m| {
            m.0.backend.share();
            m.0
        })
    }

    /// Bench: wait for it.
    #[cfg(feature = "bench")]
    pub fn wait(&self) -> Option<windows::core::Result<Grid>> {
        match self {
            Pending::Thread(rx) => rx.recv().ok().map(Self::arrived),
            Pending::Here(..) => self.take(),
        }
    }
}

impl Grid {
    /// Make the renderer for `hwnd`: on the device another window uses for
    /// that monitor's GPU (made when the window takes it), or else with a new
    /// device on another thread (that takes ~0.2 s, which GDI covers
    /// meanwhile). READY is posted to the window when it can take it.
    pub fn start(hwnd: windows::Win32::Foundation::HWND, name: String) -> Pending {
        crate::presentlog::mark("gpu-start");
        if name != "warp" {
            if let Some(d) = d3d11::Device::shared_for(hwnd) {
                crate::presentlog::mark("device-shared");
                unsafe {
                    let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(hwnd, READY, windows::Win32::Foundation::WPARAM(0), windows::Win32::Foundation::LPARAM(0));
                }
                return Pending::Here(hwnd, std::cell::Cell::new(Some(d)), name);
            }
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let h = hwnd.0 as isize;
        let _ = std::thread::Builder::new().name("gpu init".into()).spawn(move || {
            let hwnd = windows::Win32::Foundation::HWND(h as *mut _);
            // Right after a device was lost, the driver can hand back that
            // same (removed) device until the last reference to it is gone
            // (seen with D3D12): wait a little and try again.
            let mut made = Grid::new(hwnd, &name);
            for _ in 0..5 {
                match &made {
                    Err(e) if e.code() == windows::Win32::Graphics::Dxgi::DXGI_ERROR_DEVICE_REMOVED => {
                        std::thread::sleep(std::time::Duration::from_millis(100));
                        made = Grid::new(hwnd, &name);
                    }
                    _ => break,
                }
            }
            let _ = tx.send(made.map(Made));
            unsafe {
                let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(hwnd, READY, windows::Win32::Foundation::WPARAM(0), windows::Win32::Foundation::LPARAM(0));
            }
        });
        Pending::Thread(rx)
    }

    /// With a new device. "warp": D3D11 on the CPU, when no GPU device can
    /// be made after one was lost and GDI can't draw the window any more (it
    /// had a DXGI swap chain).
    pub fn new(hwnd: windows::Win32::Foundation::HWND, name: &str) -> windows::core::Result<Grid> {
        let device = d3d11::Device::new(hwnd, name == "warp")?;
        Self::on(hwnd, std::rc::Rc::new(device), name)
    }

    fn on(hwnd: windows::Win32::Foundation::HWND, device: std::rc::Rc<d3d11::Device>, name: &str) -> windows::core::Result<Grid> {
        let backend: Box<dyn Backend> = Box::new(d3d11::D3d11::on(device, hwnd)?);
        let mut g = Grid {
            backend,
            name: name.to_string(),
            glyphs: HashMap::new(),
            layers: 0,
            shelf: (0, 0, 0),
            atlas_rows: 0,
            luts: HashMap::new(),
            lut_count: 0,
            limits: Self::limits(),
            reach: (0, 1),
            cols: 0,
            rows: 0,
            row_cells: Vec::new(),
            dirty: Vec::new(),
        };
        g.add_lut_rows(&Lut::linear());
        g.set_atlas_rows(Self::first_atlas_rows());
        Ok(g)
    }

    /// Bench builds: SVATLASROWS=<rows> starts the atlas that tall instead,
    /// to test growing it.
    fn first_atlas_rows() -> u32 {
        #[cfg(feature = "bench")]
        if let Some(r) = std::env::var("SVATLASROWS").ok().and_then(|v| v.parse::<u32>().ok()) {
            return r.clamp(1, ATLAS);
        }
        ATLAS_FIRST_ROWS
    }

    fn set_atlas_rows(&mut self, rows: u32) {
        if rows != self.atlas_rows && self.backend.atlas_rows(rows) {
            self.atlas_rows = rows;
            #[cfg(feature = "bench")]
            crate::presentlog::mark_n("atlas-rows", rows as u64);
        }
    }

    pub fn resize(&mut self, w: i32, h: i32) {
        self.backend.resize(w as u32, h as u32);
    }

    /// New fonts: every glyph and blend table must be made again.
    pub fn fonts_changed(&mut self) {
        self.glyphs.clear();
        self.layers = 0;
        self.shelf = (0, 0, 0);
        // Back to the first size: it grows again with the glyphs in use.
        self.set_atlas_rows(Self::first_atlas_rows());
        self.luts.clear();
        self.lut_count = 0;
        self.reach = (0, 1);
        self.add_lut_rows(&Lut::linear());
    }

    /// ⅞ of the atlas, the layers and the blend tables, so a frame's new
    /// glyphs and colors still fit before the next check. Bench builds:
    /// SVATLASLIMIT=<atlas rows>,<layers>,<blend tables> to test resets.
    fn limits() -> (u32, usize, u32) {
        let default = (ATLAS / 8 * 7, MAX_LAYERS / 8 * 7, MAX_LUTS / 8 * 7);
        #[cfg(feature = "bench")]
        if let Some(l) = std::env::var("SVATLASLIMIT").ok().and_then(|v| {
            let n: Vec<u32> = v.split(',').filter_map(|p| p.parse().ok()).collect();
            (n.len() == 3).then(|| (n[0], n[1] as usize, n[2]))
        }) {
            return l;
        }
        default
    }

    /// Whether the atlas, the glyph layers or the blend tables are nearly
    /// used up: then fonts_changed() clears them all and everything is drawn
    /// again (else new glyphs would be drawn without their pixels, and new
    /// colors without their blend table).
    pub fn nearly_full(&self) -> bool {
        self.shelf.1 + self.shelf.2 >= self.limits.0 || self.layers >= self.limits.1 || self.lut_count >= self.limits.2
    }

    /// The grid's size; a new size loses the cells (the caller redraws all).
    pub fn set_size(&mut self, cols: u32, rows: u32) -> bool {
        if (cols, rows) == (self.cols, self.rows) {
            return false;
        }
        (self.cols, self.rows) = (cols, rows);
        self.backend.cells_capacity((cols * rows).max(1) as usize);
        true
    }

    fn add_lut_rows(&mut self, lut: &Lut) -> u32 {
        let id = self.lut_count;
        let rows = [lut.cleartype[0], lut.cleartype[1], lut.cleartype[2], lut.grayscale];
        self.backend.write_luts(id * 4, &rows);
        self.lut_count += 1;
        id
    }

    fn lut(&mut self, color: u32, fonts: &Fonts) -> u32 {
        if let Some(&id) = self.luts.get(&color) {
            return id;
        }
        let id = if self.lut_count < MAX_LUTS { self.add_lut_rows(&Lut::new(color, &fonts.blend)) } else { 0 };
        self.luts.insert(color, id);
        id
    }

    // The glyph's layers on the GPU (uploaded on first use).
    fn glyph(&mut self, g: &Glyph, span: u32, fonts: &Fonts) -> u32 {
        if let Some(&word) = self.glyphs.get(&(g as *const Glyph)) {
            return word;
        }
        let (cw, first) = (fonts.cell_w, self.layers);
        let mut out = Vec::new();
        for l in &g.layers {
            if self.layers + out.len() >= MAX_LAYERS {
                break;
            }
            let (w, h) = (l.w as u32, l.h as u32);
            // Next shelf when this one is full.
            if self.shelf.0 + w > ATLAS {
                self.shelf = (0, self.shelf.1 + self.shelf.2, 0);
            }
            if self.shelf.1 + h > ATLAS {
                break; // full: the glyph is drawn without its other layers
            }
            // Taller when the glyph doesn't fit: twice as tall (a GPU copy
            // of the rows in use), the places of glyphs already in it kept.
            if self.shelf.1 + h > self.atlas_rows {
                let mut rows = self.atlas_rows.max(1);
                while rows < self.shelf.1 + h {
                    rows *= 2;
                }
                self.set_atlas_rows(rows.min(ATLAS));
                if self.shelf.1 + h > self.atlas_rows {
                    break; // no bigger atlas: as when it's full
                }
            }
            let (ax, ay) = (self.shelf.0, self.shelf.1);
            self.shelf.0 += w;
            self.shelf.2 = self.shelf.2.max(h);
            let mut rgba = vec![0u8; (w * h * 4) as usize];
            let bpp = if l.cleartype { 3 } else { 1 };
            for (i, px) in rgba.chunks_exact_mut(4).enumerate() {
                px[..bpp].copy_from_slice(&l.mask[i * bpp..i * bpp + bpp]);
            }
            self.backend.write_atlas(ax, ay, w, h, &rgba);
            let lut = match l.color {
                Some(c) if !l.linear => self.lut(c, fonts),
                _ => 0,
            };
            let flags = l.cleartype as u32 | (l.linear as u32) << 1 | (l.color.is_some() as u32) << 2;
            out.push([
                (l.left as i16 as u16 as u32) | (l.top as i16 as u16 as u32) << 16,
                w | h << 16,
                ax | ay << 16,
                flags | lut << 16,
                l.color.unwrap_or(0),
                0,
                0,
                0,
            ]);
            // How far into neighbouring cells it reaches.
            if l.left < 0 {
                self.reach.0 = self.reach.0.max((-l.left as u32).div_ceil(cw as u32));
            }
            let right = l.left + l.w;
            if right > cw {
                self.reach.1 = self.reach.1.max(((right - cw) as u32).div_ceil(cw as u32));
            }
        }
        self.reach.1 = self.reach.1.max(span - 1);
        self.backend.write_layers(first, &out);
        self.layers += out.len();
        let word = if out.is_empty() { 0 } else { first as u32 | (out.len() as u32) << 24 };
        self.glyphs.insert(g as *const Glyph, word);
        word
    }

    /// Upload one row: its background runs (x0, x1, color) and its cells.
    pub fn write_row(&mut self, y: u32, runs: &[(i32, i32, u32)], cells: &[CellIn], fonts: &Fonts) {
        if y >= self.rows {
            return;
        }
        let (cols, cw) = (self.cols as usize, fonts.cell_w);
        let mut row = std::mem::take(&mut self.row_cells);
        row.clear();
        row.resize(cols, [0; 4]);
        for &(x0, x1, c) in runs {
            let (a, b) = ((x0 / cw) as usize, ((x1 + cw - 1) / cw) as usize);
            for cell in row.iter_mut().take(b.min(cols)).skip(a) {
                cell[2] = c;
            }
        }
        for c in cells {
            let col = c.col as usize;
            if col >= cols {
                continue;
            }
            let span = if c.flags & 8 != 0 { 2 } else { 1 };
            // SAFETY: glyphs are boxed in the font cache, alive while drawing.
            let glyph = unsafe { c.glyph.as_ref() }.map_or(0, |g| self.glyph(g, span, fonts));
            let lut = if glyph != 0 { self.lut(c.fg, fonts) } else { 0 };
            if span == 2 {
                self.reach.1 = self.reach.1.max(1);
            }
            row[col][0] = glyph;
            row[col][1] = c.fg | c.flags << 24;
            row[col][3] = lut;
        }
        self.backend.write_cells(y as usize * cols, &row);
        self.row_cells = row;
        self.dirty.push(y);
    }

    /// Draw and present: only the rows written since the last draw changed,
    /// unless `full`.
    pub fn draw(&mut self, mut f: Frame, full: bool) {
        (f.cols, f.rows, f.reach_left, f.reach_right) = (self.cols, self.rows, self.reach.0, self.reach.1);
        let spans = merge(self.dirty.drain(..).map(|y| (y * f.ch, (y + 1) * f.ch)).collect());
        self.backend.draw(&f, (!full).then_some(&spans[..]));
    }

    pub fn kick(&mut self) {
        self.backend.kick();
    }

    pub fn lost(&mut self) -> bool {
        self.backend.lost()
    }

    /// Whether the window's monitor is driven by another GPU than the one
    /// this renders on (hybrid graphics): then it should be made again there.
    pub fn wrong_gpu(&mut self, hwnd: windows::Win32::Foundation::HWND) -> bool {
        let Some(mine) = self.backend.adapter() else { return false };
        let theirs = d3d11::adapter_for(hwnd).and_then(|a| unsafe { a.GetDesc() }.ok()).map(|d| luid(d.AdapterLuid));
        theirs.is_some_and(|t| t != mine)
    }

    #[cfg(feature = "bench")]
    pub fn lose(&mut self) {
        self.backend.lose();
    }

    pub fn ready(&mut self) -> bool {
        self.backend.ready()
    }

    pub fn direct(&mut self, frame_ms: f64) -> Option<bool> {
        self.backend.direct(frame_ms)
    }

    pub fn latency_aids(&self) -> bool {
        self.backend.latency_aids()
    }

    pub fn gdi_can_return(&self) -> bool {
        self.backend.gdi_can_return()
    }

    /// Present the frame again unchanged (see Renderer::keep_alive).
    pub fn keep_alive(&mut self, f: Frame) {
        if self.dirty.is_empty() {
            let mut f = f;
            (f.cols, f.rows, f.reach_left, f.reach_right) = (self.cols, self.rows, self.reach.0, self.reach.1);
            crate::presentlog::keep_alive(true);
            self.backend.keep_alive(&f);
            crate::presentlog::keep_alive(false);
        } else {
            // A draw is owed: no keep-alive (the next draw presents).
            crate::presentlog::mark("keep-dirty");
        }
    }

    #[cfg(feature = "bench")]
    pub fn capture(&mut self, on: bool) {
        self.backend.capture(on);
    }

    #[cfg(feature = "bench")]
    pub fn presented(&mut self) -> Option<Vec<u32>> {
        self.backend.presented()
    }

    #[cfg(feature = "bench")]
    pub fn sync(&mut self) {
        self.backend.sync();
    }

    #[cfg(feature = "bench")]
    pub fn read(&mut self, mut f: Frame) -> Vec<u32> {
        (f.cols, f.rows, f.reach_left, f.reach_right) = (self.cols, self.rows, self.reach.0, self.reach.1);
        self.backend.read(&f)
    }
}

/// QPC ticks now, and as milliseconds.
pub(super) fn qpc() -> i64 {
    let mut t = 0;
    unsafe {
        let _ = windows::Win32::System::Performance::QueryPerformanceCounter(&mut t);
    }
    t
}

pub(super) fn qpc_ms(ticks: i64) -> f64 {
    let mut f = 0;
    unsafe {
        let _ = windows::Win32::System::Performance::QueryPerformanceFrequency(&mut f);
    }
    ticks as f64 * 1000.0 / f.max(1) as f64
}

/// Backend::direct for a DXGI swap chain whose last present had `count`
/// and happened at QPC `at`.
pub(super) fn dxgi_direct(sc: &windows::Win32::Graphics::Dxgi::IDXGISwapChain, (count, at): (u32, i64), frame_ms: f64) -> Option<bool> {
    // A present from a while ago says nothing about now: Windows takes a
    // quiet window off the direct path after a few seconds.
    if count == 0 || qpc_ms(qpc() - at) > 1000.0 {
        return None;
    }
    let mut s = windows::Win32::Graphics::Dxgi::DXGI_FRAME_STATISTICS::default();
    if unsafe { sc.GetFrameStatistics(&mut s) }.is_ok() && s.PresentCount == count {
        // Direct: shown at the next vblank. Composed: a frame later.
        return Some(qpc_ms(s.SyncQPCTime - at) < frame_ms + 1.0);
    }
    // DXGI doesn't keep a composed swap chain's statistics up.
    (qpc_ms(qpc() - at) > 3.0 * frame_ms).then_some(false)
}

/// An adapter's LUID as one number.
pub(super) fn luid(l: windows::Win32::Foundation::LUID) -> i64 {
    (l.HighPart as i64) << 32 | l.LowPart as i64
}
