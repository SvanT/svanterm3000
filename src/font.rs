// Fonts through DirectWrite: cell metrics, and glyphs rasterized once into
// 8-bit grayscale coverage masks that the CPU renderer blends from.
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::mem::ManuallyDrop;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::UI::WindowsAndMessaging::{FE_FONTSMOOTHINGCLEARTYPE, SPI_GETFONTSMOOTHINGTYPE, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW};
use windows::core::*;

// The old app's font stack.
const FAMILIES: [&str; 3] = ["CaskaydiaMono NFM", "Cascadia Mono", "Consolas"];
// For characters the main font lacks (CJK, symbols, emoji as outlines for
// now), tried in order; each is loaded on first use.
const FALLBACKS: [&str; 7] = ["Segoe UI Symbol", "Yu Gothic", "Microsoft YaHei", "Malgun Gothic", "Segoe UI Emoji", "Segoe UI", "Nirmala UI"];
// xterm.js's default font size (CSS px) at 1x.
const FONT_PX: f32 = 15.0;

/// Default emoji presentation. Approximate the supplementary pictographs
/// without including supplementary CJK or private-use font icons.
pub fn emoji_presentation(cp: u32) -> bool {
    const RANGES: &[(u32, u32)] = &[
        (0x231A, 0x231B), (0x23E9, 0x23EC), (0x23F0, 0x23F0), (0x23F3, 0x23F3), (0x25FD, 0x25FE),
        (0x2614, 0x2615), (0x2648, 0x2653), (0x267F, 0x267F), (0x2693, 0x2693), (0x26A1, 0x26A1),
        (0x26AA, 0x26AB), (0x26BD, 0x26BE), (0x26C4, 0x26C5), (0x26CE, 0x26CE), (0x26D4, 0x26D4),
        (0x26EA, 0x26EA), (0x26F2, 0x26F3), (0x26F5, 0x26F5), (0x26FA, 0x26FA), (0x26FD, 0x26FD),
        (0x2705, 0x2705), (0x270A, 0x270B), (0x2728, 0x2728), (0x274C, 0x274C), (0x274E, 0x274E),
        (0x2753, 0x2755), (0x2757, 0x2757), (0x2795, 0x2797), (0x27B0, 0x27B0), (0x27BF, 0x27BF),
        (0x2B1B, 0x2B1C), (0x2B50, 0x2B50), (0x2B55, 0x2B55),
    ];
    (0x1F000..=0x1FAFF).contains(&cp) || (cp >= RANGES[0].0 && cp <= 0x2B55 && RANGES.iter().any(|&(a, b)| cp >= a && cp <= b))
}

/// One coverage mask; a color glyph (emoji) is several, drawn in order.
pub struct Layer {
    pub left: i32, // offset from the cell's left edge
    pub top: i32,  // offset from the cell's top edge
    pub w: i32,
    pub h: i32,
    /// One byte of coverage per pixel, or three (R, G, B) for ClearType.
    pub mask: Vec<u8>,
    pub cleartype: bool,
    /// Blend without DirectWrite's gamma correction: drawn shapes (box
    /// drawing), which the old app's canvas also blended linearly.
    pub linear: bool,
    /// The layer's own color (0xRRGGBB), or None for the text color.
    pub color: Option<u32>,
}

/// How DirectWrite itself blends text (and so Notepad, Windows Terminal and
/// Chromium, which the old app used): from the system's ClearType settings.
#[derive(Clone, Copy, PartialEq)]
pub struct BlendParams {
    ratios: [f32; 4],
    cleartype_contrast: f32,
    grayscale_contrast: f32,
}

/// Coverage-to-alpha tables for one text color: DirectWrite's enhanced
/// contrast and gamma correction, which make light text on a dark
/// background heavier than a plain linear blend. Ported from Windows
/// Terminal's dwrite_helpers.hlsl (MIT).
pub struct Lut {
    pub cleartype: [[u8; 256]; 3],
    pub grayscale: [u8; 256],
}

impl Lut {
    /// No correction: alpha is the coverage.
    pub fn linear() -> Lut {
        let mut lut = Lut { cleartype: [[0; 256]; 3], grayscale: [0; 256] };
        for i in 0..256 {
            lut.grayscale[i] = i as u8;
            for ch in 0..3 {
                lut.cleartype[ch][i] = i as u8;
            }
        }
        lut
    }

    pub fn new(color: u32, p: &BlendParams) -> Lut {
        let c = [(color >> 16 & 255) as f32 / 255.0, (color >> 8 & 255) as f32 / 255.0, (color & 255) as f32 / 255.0];
        // Light text gets less contrast enhancement.
        let light = (4.0 * (0.75 - (0.30 * c[0] + 0.59 * c[1] + 0.11 * c[2]))).clamp(0.0, 1.0);
        let intensity = 0.25 * c[0] + 0.5 * c[1] + 0.25 * c[2];
        let g = p.ratios;
        let correct = |a: f32, k: f32, f: f32| {
            let a = a * (k + 1.0) / (a * k + 1.0);
            let a = a + a * (1.0 - a) * ((g[0] * f + g[1]) * a + (g[2] * f + g[3]));
            (a.clamp(0.0, 1.0) * 255.0).round() as u8
        };
        let mut lut = Lut { cleartype: [[0; 256]; 3], grayscale: [0; 256] };
        for i in 0..256 {
            let a = i as f32 / 255.0;
            for ch in 0..3 {
                lut.cleartype[ch][i] = correct(a, p.cleartype_contrast * light, c[ch]);
            }
            lut.grayscale[i] = correct(a, p.grayscale_contrast * light, intensity);
        }
        lut
    }
}

// DirectWrite's gamma ratios for gamma 1.0 to 2.2 (dwrite_helpers.cpp).
fn gamma_ratios(gamma: f32) -> [f32; 4] {
    const RATIOS: [[f32; 4]; 13] = [
        [0.0000, 0.0000, 0.0000, 0.0000],
        [0.0166, -0.0807, 0.2227, -0.0751],
        [0.0350, -0.1760, 0.4325, -0.1370],
        [0.0543, -0.2821, 0.6302, -0.1876],
        [0.0739, -0.3963, 0.8167, -0.2287],
        [0.0933, -0.5161, 0.9926, -0.2616],
        [0.1121, -0.6395, 1.1588, -0.2877],
        [0.1300, -0.7649, 1.3159, -0.3080],
        [0.1469, -0.8911, 1.4644, -0.3234],
        [0.1627, -1.0170, 1.6051, -0.3347],
        [0.1773, -1.1420, 1.7385, -0.3426],
        [0.1908, -1.2652, 1.8650, -0.3476],
        [0.2031, -1.3864, 1.9851, -0.3501],
    ];
    let norm13 = (0x10000 as f64 / (255.0 * 255.0) * 4.0) as f32;
    let norm24 = (0x100 as f64 / 255.0 * 4.0) as f32;
    let r = RATIOS[((gamma * 10.0 + 0.5) as i32).clamp(10, 22) as usize - 10];
    [norm13 * r[0] / 4.0, norm24 * r[1] / 4.0, norm13 * r[2] / 4.0, norm24 * r[3] / 4.0]
}

pub struct Glyph {
    pub layers: Vec<Layer>,
}

impl Glyph {
    fn width(&self) -> i32 {
        let l = self.layers.iter().map(|l| l.left).min().unwrap_or(0);
        let r = self.layers.iter().map(|l| l.left + l.w).max().unwrap_or(0);
        r - l
    }
}

struct Fallback {
    name: &'static str,
    family: IDWriteFontFamily,
    faces: Option<(IDWriteFontFace, IDWriteFontFace)>,
}

const CACHE_BUDGET: usize = 64 * 1024 * 1024;
type ClusterCache = HashMap<Box<[u32]>, Option<Box<Glyph>>>;

// Approximate retained bytes, counting a map entry even for blank glyphs.
fn glyph_bytes(g: Option<&Glyph>) -> usize {
    let mut bytes = 32;
    if let Some(g) = g {
        bytes += size_of::<Glyph>() + g.layers.capacity() * size_of::<Layer>();
        bytes += g.layers.iter().map(|l| l.mask.capacity()).sum::<usize>();
    }
    bytes
}

pub struct Fonts {
    factory: IDWriteFactory2,
    regular: IDWriteFontFace,
    bold: IDWriteFontFace,
    fallbacks: Vec<Fallback>,
    pub dpi: u32,
    em: f32,
    /// None: grayscale. Some(bgr): ClearType, for a panel with BGR subpixels.
    cleartype: Option<bool>,
    pub blend: BlendParams,
    pub cell_w: i32,
    pub cell_h: i32,
    baseline: f32,
    // Boxed so a glyph never moves: the renderer keeps pointers to them
    // while drawing rows on several threads.
    cache: IdMap<Option<Box<Glyph>>>,
    // Separate by style so a hit can borrow the row's slice as the key.
    clusters: [ClusterCache; 8],
    cache_bytes: usize,
    collection: IDWriteFontCollection,
    family_name: &'static str,
    /// Bench: glyphs made on first use (cache misses), and the time spent.
    #[cfg(feature = "bench")]
    pub misses: (u32, std::time::Duration),
    shaper: Option<crate::shape::Shaper>,
}

// The font and GPU caches use integer IDs. Spread the high bits down
// too: glyph addresses are aligned, and colors often end in zero bytes.
pub(crate) type IdMap<V> = HashMap<u64, V, BuildHasherDefault<IdHasher>>;

#[derive(Default)]
pub(crate) struct IdHasher(u64);

impl Hasher for IdHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, _: &[u8]) {
        unreachable!("only u64 keys")
    }
    fn write_u64(&mut self, v: u64) {
        self.0 = v.wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_right(24);
    }
}

unsafe fn face(family: &IDWriteFontFamily, weight: i32) -> Result<IDWriteFontFace> {
    unsafe { family.GetFirstMatchingFont(DWRITE_FONT_WEIGHT(weight), DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL)?.CreateFontFace() }
}

impl Fonts {
    /// Fonts at `dpi`, rendered with the ClearType settings of `monitor`
    /// (the "Adjust ClearType text" tuner keeps them per display), or the
    /// system's defaults.
    pub fn new(dpi: u32, monitor: Option<windows::Win32::Graphics::Gdi::HMONITOR>) -> Result<Fonts> {
        unsafe {
            let factory: IDWriteFactory2 = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let mut coll = None;
            factory.GetSystemFontCollection(&mut coll, false)?;
            let coll = coll.unwrap();
            let mut family = None;
            for name in FAMILIES {
                let (mut index, mut exists) = (0u32, Default::default());
                coll.FindFamilyName(&HSTRING::from(name), &mut index, &mut exists)?;
                if exists.as_bool() {
                    family = Some((coll.GetFontFamily(index)?, name));
                    break;
                }
            }
            let (family, family_name) = family.ok_or_else(|| Error::new(HRESULT(-1), "no monospace font found"))?;
            let regular = face(&family, 400)?;
            let bold = face(&family, 700)?;
            let mut fallbacks = Vec::new();
            for name in FALLBACKS {
                let (mut index, mut exists) = (0u32, Default::default());
                if coll.FindFamilyName(&HSTRING::from(name), &mut index, &mut exists).is_ok() && exists.as_bool() {
                    fallbacks.push(Fallback { name, family: coll.GetFontFamily(index)?, faces: None });
                }
            }

            let em = FONT_PX * dpi as f32 / 96.0;
            let mut m = DWRITE_FONT_METRICS::default();
            regular.GetMetrics(&mut m);
            let scale = em / m.designUnitsPerEm as f32;
            let mut idx = [0u16];
            regular.GetGlyphIndices([b'W' as u32].as_ptr(), 1, idx.as_mut_ptr())?;
            let mut gm = [DWRITE_GLYPH_METRICS::default()];
            regular.GetDesignGlyphMetrics(idx.as_ptr(), 1, gm.as_mut_ptr(), false)?;
            let cell_w = (gm[0].advanceWidth as f32 * scale).round().max(1.0) as i32;
            let cell_h = ((m.ascent + m.descent) as f32 * scale).ceil() as i32;
            // Center the font's ascent+descent in the cell.
            let baseline = m.ascent as f32 * scale + ((cell_h as f32 - (m.ascent + m.descent) as f32 * scale) / 2.0);

            // The system's text settings ("Adjust ClearType text"), as
            // Chromium reads them: ClearType only when font smoothing is
            // ClearType and the panel has RGB or BGR subpixels.
            let params = match monitor {
                Some(m) => factory.CreateMonitorRenderingParams(m)?,
                None => factory.CreateRenderingParams()?,
            };
            let grayscale_contrast = params.cast::<IDWriteRenderingParams1>().map_or(1.0, |p| p.GetGrayscaleEnhancedContrast());
            let blend = BlendParams { ratios: gamma_ratios(params.GetGamma()), cleartype_contrast: params.GetEnhancedContrast(), grayscale_contrast };
            let mut smoothing = 0u32;
            let _ = SystemParametersInfoW(SPI_GETFONTSMOOTHINGTYPE, 0, Some(&mut smoothing as *mut u32 as *mut std::ffi::c_void), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0));
            let geometry = params.GetPixelGeometry();
            let cleartype = (smoothing == FE_FONTSMOOTHINGCLEARTYPE && params.GetClearTypeLevel() > 0.0 && geometry != DWRITE_PIXEL_GEOMETRY_FLAT)
                .then_some(geometry == DWRITE_PIXEL_GEOMETRY_BGR);
            Ok(Fonts {
                factory,
                regular,
                bold,
                fallbacks,
                dpi,
                em,
                cleartype,
                blend,
                cell_w,
                cell_h,
                baseline,
                cache: HashMap::default(),
                clusters: Default::default(),
                cache_bytes: 0,
                #[cfg(feature = "bench")]
                misses: (0, std::time::Duration::ZERO),
                collection: coll,
                family_name,
                shaper: None,
            })
        }
    }

    /// `emoji`: emoji presentation (an emoji codepoint, or text followed by
    /// U+FE0F), which prefers the color emoji font.
    /// `span` is the number of cells the character occupies: an emoji
    /// wider than that (a one-cell ❤️) is shrunk to fit, as Ghostty does,
    /// instead of being cut off.
    /// `variant` is the cell's pixel parity (bit 0 x, bit 1 y), which only
    /// the shade characters use.
    pub fn glyph(&mut self, cp: u32, bold: bool, emoji: bool, span: u8, variant: u8) -> Option<&Glyph> {
        if crate::boxdraw::is_custom(cp) {
            // Drawn, not from the font: the same for bold, as in xterm.js.
            let variant = if crate::boxdraw::is_shade(cp) { variant & 3 } else { 0 };
            let key = cp as u64 | (span as u64) << 40 | (variant as u64) << 48;
            let (w, h) = (self.cell_w * span as i32, self.cell_h);
            let scale = self.em / FONT_PX;
            return self
                .cache
                .entry(key)
                .or_insert_with(|| {
                    let mask = crate::boxdraw::mask(cp, w, h, scale, variant);
                    let g = Glyph { layers: vec![Layer { left: 0, top: 0, w, h, mask, cleartype: false, linear: true, color: None }] };
                    self.cache_bytes += glyph_bytes(Some(&g));
                    Some(Box::new(g))
                })
                .as_deref();
        }
        let key = cp as u64 | (bold as u64) << 32 | (emoji as u64) << 33 | (span as u64) << 40;
        if !self.cache.contains_key(&key) {
            #[cfg(feature = "bench")]
            let t = std::time::Instant::now();
            let mut g = unsafe { self.rasterize(cp, bold, emoji, 1.0).ok().flatten() };
            if emoji {
                if let Some(width) = g.as_ref().map(|g| g.width()) {
                    let room = (self.cell_w * span as i32) as f32;
                    if width as f32 > room * 1.05 {
                        g = unsafe { self.rasterize(cp, bold, emoji, room / width as f32).ok().flatten() };
                    }
                }
            }
            self.cache_bytes += glyph_bytes(g.as_ref());
            self.cache.insert(key, g.map(Box::new));
            #[cfg(feature = "bench")]
            {
                self.misses.0 += 1;
                self.misses.1 += t.elapsed();
            }
        }
        self.cache.get(&key).unwrap().as_deref()
    }

    /// Bench: text rendering forced to grayscale (None) or ClearType with
    /// RGB (Some(false)) or BGR (Some(true)) subpixels; every glyph is made
    /// again.
    #[cfg(feature = "bench")]
    pub fn force_cleartype(&mut self, cleartype: Option<bool>) {
        self.cleartype = cleartype;
        self.clear_cache();
    }

    #[cfg(feature = "bench")]
    pub fn force_cache_reset(&mut self) {
        self.cache_bytes = CACHE_BUDGET;
    }

    fn clear_cache(&mut self) {
        self.cache = Default::default();
        self.clusters = Default::default();
        self.cache_bytes = 0;
    }

    /// Only between frames. The renderer must discard GPU glyph pointers too.
    pub fn trim_cache(&mut self) -> bool {
        if self.cache_bytes < CACHE_BUDGET {
            return false;
        }
        self.clear_cache();
        true
    }

    pub fn grid_size(&self, w: i32, h: i32) -> (u16, u16) {
        let cells = |pixels: i32, cell: i32| (pixels / cell).clamp(1, u16::MAX as i32) as u16;
        (cells(w, self.cell_w), cells(h, self.cell_h))
    }

    /// Whether `other` draws text the same: same size, same ClearType
    /// settings.
    pub fn same_rendering(&self, other: &Fonts) -> bool {
        self.em == other.em && self.cleartype == other.cleartype && self.blend == other.blend
    }

    /// A grapheme of several codepoints (a letter and combining marks, an
    /// emoji ZWJ sequence or skin tone, a flag), shaped as one: see shape.rs.
    pub fn cluster(&mut self, cps: &[u32], bold: bool, emoji: bool, span: u8) -> Option<&Glyph> {
        debug_assert!(matches!(span, 1 | 2));
        let style = bold as usize | (emoji as usize) << 1 | ((span == 2) as usize) << 2;
        if !self.clusters[style].contains_key(cps) {
            #[cfg(feature = "bench")]
            let t = std::time::Instant::now();
            let mut g = unsafe { self.shaped(cps, bold, 1.0).ok().flatten() };
            // An emoji wider than its cells is shrunk to fit, as single
            // emoji are; text overflows, as in xterm.js.
            if let Some(width) = g.as_ref().filter(|_| emoji).map(|g| g.width()) {
                let room = (self.cell_w * span as i32) as f32;
                if width as f32 > room * 1.05 {
                    g = unsafe { self.shaped(cps, bold, room / width as f32).ok().flatten() };
                }
            }
            self.cache_bytes += size_of_val(cps) + glyph_bytes(g.as_ref());
            self.clusters[style].insert(cps.into(), g.map(Box::new));
            #[cfg(feature = "bench")]
            {
                self.misses.0 += 1;
                self.misses.1 += t.elapsed();
            }
        }
        self.clusters[style].get(cps).unwrap().as_deref()
    }

    unsafe fn shaped(&mut self, cps: &[u32], bold: bool, scale: f32) -> Result<Option<Glyph>> {
        if self.shaper.is_none() {
            self.shaper = Some(crate::shape::Shaper::new(&self.factory, &self.collection, self.family_name)?);
        }
        let segments = self.shaper.as_ref().unwrap().shape(cps, bold, self.em * scale)?;
        // Each font's segment after the one before.
        let (mut layers, mut x) = (Vec::new(), 0.0f32);
        for s in &segments {
            if let Some(g) = unsafe { self.run_layers(&s.face, &s.indices, &s.advances, Some(&s.offsets), self.em * scale * s.scale, x)? } {
                if layers.is_empty() {
                    layers = g.layers;
                } else {
                    layers.extend(g.layers);
                }
            }
            x += s.advances.iter().sum::<f32>();
        }
        Ok((!layers.is_empty()).then_some(Glyph { layers }))
    }

    // The first font in the chain that has the character.
    unsafe fn face_for(&mut self, cp: u32, bold: bool, emoji: bool) -> Result<(IDWriteFontFace, u16)> {
        unsafe {
            let mut idx = [0u16];
            let main = if bold { &self.bold } else { &self.regular };
            main.GetGlyphIndices([cp].as_ptr(), 1, idx.as_mut_ptr())?;
            if idx[0] != 0 && !emoji {
                return Ok((main.clone(), idx[0]));
            }
            // Emoji presentation: the emoji font first (as Chromium does),
            // not Segoe UI Symbol's monochrome versions.
            let mut order: Vec<usize> = (0..self.fallbacks.len()).collect();
            if emoji {
                order.sort_by_key(|&i| self.fallbacks[i].name != "Segoe UI Emoji");
            }
            for i in order {
                let fb = &mut self.fallbacks[i];
                if fb.faces.is_none() {
                    fb.faces = Some((face(&fb.family, 400)?, face(&fb.family, 700)?));
                }
                let (r, b) = fb.faces.as_ref().unwrap();
                let f = if bold { b } else { r };
                f.GetGlyphIndices([cp].as_ptr(), 1, idx.as_mut_ptr())?;
                if idx[0] != 0 {
                    return Ok((f.clone(), idx[0]));
                }
            }
            main.GetGlyphIndices([cp].as_ptr(), 1, idx.as_mut_ptr())?;
            Ok((main.clone(), idx[0])) // the main font's glyph, or .notdef
        }
    }

    unsafe fn rasterize(&mut self, cp: u32, bold: bool, emoji: bool, scale: f32) -> Result<Option<Glyph>> {
        unsafe {
            let (face, glyph) = self.face_for(cp, bold, emoji)?;
            self.run_layers(&face, &[glyph], &[0.0], None, self.em * scale, 0.0)
        }
    }

    // A glyph run starting at the cell's origin, as layers: one coverage
    // mask, or one per color layer for a color (COLR) glyph.
    unsafe fn run_layers(&self, face: &IDWriteFontFace, indices: &[u16], advances: &[f32], offsets: Option<&[DWRITE_GLYPH_OFFSET]>, em: f32, x: f32) -> Result<Option<Glyph>> {
        unsafe {
            let run = DWRITE_GLYPH_RUN {
                fontFace: ManuallyDrop::new(Some(face.clone())),
                fontEmSize: em,
                glyphCount: indices.len() as u32,
                glyphIndices: indices.as_ptr(),
                glyphAdvances: advances.as_ptr(),
                glyphOffsets: offsets.map_or(std::ptr::null(), |o| o.as_ptr()),
                isSideways: false.into(),
                bidiLevel: 0,
            };
            // Most glyphs need just one layer, retained for the cache lifetime.
            let mut layers = Vec::with_capacity(1);
            // Color fonts (COLR): one run per colored layer.
            if let Ok(color_runs) = self.factory.TranslateColorGlyphRun(x, self.baseline, &run, None, DWRITE_MEASURING_MODE_NATURAL, None, 0) {
                while color_runs.MoveNext().is_ok_and(|more| more.as_bool()) {
                    let Ok(cr) = color_runs.GetCurrentRun() else { break };
                    let cr = &*cr;
                    let color = (cr.paletteIndex != 0xffff).then(|| {
                        let c = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u32;
                        c(cr.runColor.r) << 16 | c(cr.runColor.g) << 8 | c(cr.runColor.b)
                    });
                    // Color layers stay grayscale, as DirectWrite draws them.
                    if let Some(mut layer) = self.layer(&cr.glyphRun, cr.baselineOriginX, cr.baselineOriginY, None)? {
                        layer.color = color;
                        layers.push(layer);
                    }
                }
            }
            if layers.is_empty() {
                if let Some(layer) = self.layer(&run, x, self.baseline, self.cleartype)? {
                    layers.push(layer);
                }
            }
            let _ = ManuallyDrop::into_inner(run.fontFace);
            Ok((!layers.is_empty()).then_some(Glyph { layers }))
        }
    }

    // One glyph run as a coverage mask (ClearType when `cleartype` is
    // Some(bgr)); None if it has no pixels. The coverage is linear: the
    // gamma and contrast correction happen when blending (Lut).
    unsafe fn layer(&self, run: &DWRITE_GLYPH_RUN, x: f32, y: f32, cleartype: Option<bool>) -> Result<Option<Layer>> {
        unsafe {
            let (aa, texture, bpp) = match cleartype {
                Some(_) => (DWRITE_TEXT_ANTIALIAS_MODE_CLEARTYPE, DWRITE_TEXTURE_CLEARTYPE_3x1, 3),
                None => (DWRITE_TEXT_ANTIALIAS_MODE_GRAYSCALE, DWRITE_TEXTURE_ALIASED_1x1, 1),
            };
            let analysis = self.factory.CreateGlyphRunAnalysis(
                run,
                None,
                DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC,
                DWRITE_MEASURING_MODE_NATURAL,
                DWRITE_GRID_FIT_MODE_DEFAULT,
                aa,
                x,
                y,
            )?;
            let b = analysis.GetAlphaTextureBounds(texture)?;
            let (w, h) = (b.right - b.left, b.bottom - b.top);
            if w <= 0 || h <= 0 {
                return Ok(None); // blank (a space)
            }
            let mut mask = vec![0u8; (w * h) as usize * bpp];
            analysis.CreateAlphaTexture(texture, &b, &mut mask)?;
            if cleartype == Some(true) {
                for px in mask.chunks_exact_mut(3) {
                    px.swap(0, 2); // BGR panel: the texture's first subpixel is blue
                }
            }
            Ok(Some(Layer { left: b.left, top: b.top, w, h, mask, cleartype: cleartype.is_some(), linear: false, color: None }))
        }
    }
}

#[test]
#[ignore]
fn glyph_cache_cost() {
    use std::time::Instant;
    for dpi in [96, 144, 192] {
        let mut f = Fonts::new(dpi, None).unwrap();
        println!("{dpi} dpi, {}, {}x{} cells", f.family_name, f.cell_w, f.cell_h);
        for ch in ['漢', '한', '⚡', '❤', '😀', '\u{e0b0}', '\u{f07b}', '\u{f0004}'] {
            let cp = ch as u32;
            for emoji in [false, true] {
                if emoji && !matches!(ch, '⚡' | '❤' | '😀') {
                    continue;
                }
                let (face, idx) = unsafe { f.face_for(cp, false, emoji).unwrap() };
                let name = f.fallbacks.iter().find(|fb| fb.faces.as_ref().is_some_and(|(r, _)| *r == face)).map_or(f.family_name, |fb| fb.name);
                let span = if emoji || matches!(ch, '漢' | '한') { 2 } else { 1 };
                let room = f.cell_w * span as i32;
                let g = f.glyph(cp, false, emoji, span, 0);
                println!("U+{cp:04X} emoji={emoji} {name} index={idx}, width={}/{room} color={}",
                    g.map_or(0, Glyph::width), g.is_some_and(|g| g.layers.iter().any(|l| l.color.is_some())));
            }
        }
        let samples: Vec<Vec<u32>> = ["e\u{301}", "n\u{303}", "👩‍💻", "👍🏽", "🇸🇪", "👨‍👩‍👧‍👦"]
            .iter().map(|s| s.chars().map(u32::from).collect()).collect();
        for _ in 0..3 {
            let start = Instant::now();
            for i in 0..1_000_000 {
                let c = &samples[i % samples.len()];
                let emoji = emoji_presentation(c[0]);
                std::hint::black_box(f.cluster(c, false, emoji, if emoji { 2 } else { 1 }));
            }
            println!("{dpi} dpi, 1M cluster lookups {:?}", start.elapsed());
        }
        for pass in 1..=2 {
            let start = Instant::now();
            for i in 0..20000 {
                f.glyph(0x4e00 + i, false, false, 2, 0);
                f.cluster(&[0x61 + i % 26, 0x300 + i / 26 % 32, 0x300 + i / 832], false, false, 1);
            }
            let elapsed = start.elapsed();
            let bytes: usize = f.cache.values().chain(f.clusters.iter().flat_map(|m| m.values())).flatten()
                .flat_map(|g| &g.layers).map(|l| l.mask.capacity()).sum();
            println!("{dpi} dpi, pass {pass} {elapsed:?}, {} singles, {} clusters, {:.1} MiB masks, {:.1} MiB estimated cache",
                f.cache.len(), f.clusters.iter().map(HashMap::len).sum::<usize>(), bytes as f64 / 1048576.0, f.cache_bytes as f64 / 1048576.0);
        }
        println!("{dpi} dpi, reset before next frame: {}", f.trim_cache());
    }
}
