// Fonts through DirectWrite: cell metrics, and glyphs rasterized once into
// 8-bit grayscale coverage masks that the CPU renderer blends from.
use std::collections::HashMap;
use std::mem::ManuallyDrop;
use windows::Win32::Graphics::DirectWrite::*;
use windows::core::*;

// The old app's font stack.
const FAMILIES: [&str; 3] = ["CaskaydiaMono NFM", "Cascadia Mono", "Consolas"];
// For characters the main font lacks (CJK, symbols, emoji as outlines for
// now), tried in order; each is loaded on first use.
const FALLBACKS: [&str; 7] = ["Segoe UI Symbol", "Yu Gothic", "Microsoft YaHei", "Malgun Gothic", "Segoe UI Emoji", "Segoe UI", "Nirmala UI"];
// xterm.js's default font size (CSS px) at 1x.
const FONT_PX: f32 = 15.0;

/// Characters below U+1F000 whose default presentation is emoji (Unicode's
/// Emoji_Presentation property), e.g. ✅ ⭐ ⚡ ⌚. From U+1F000 up nearly all
/// pictographs are.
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
    cp >= 0x1F000 || RANGES.iter().any(|&(a, b)| cp >= a && cp <= b)
}

/// One coverage mask; a color glyph (emoji) is several, drawn in order.
pub struct Layer {
    pub left: i32, // offset from the cell's left edge
    pub top: i32,  // offset from the cell's top edge
    pub w: i32,
    pub h: i32,
    pub mask: Vec<u8>,
    /// The layer's own color (0xRRGGBB), or None for the text color.
    pub color: Option<u32>,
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

pub struct Fonts {
    factory: IDWriteFactory2,
    regular: IDWriteFontFace,
    bold: IDWriteFontFace,
    fallbacks: Vec<Fallback>,
    em: f32,
    pub cell_w: i32,
    pub cell_h: i32,
    baseline: f32,
    cache: HashMap<(u32, bool, bool, u8), Option<Glyph>>,
}

unsafe fn face(family: &IDWriteFontFamily, weight: i32) -> Result<IDWriteFontFace> {
    unsafe { family.GetFirstMatchingFont(DWRITE_FONT_WEIGHT(weight), DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL)?.CreateFontFace() }
}

impl Fonts {
    pub fn new(dpi: u32) -> Result<Fonts> {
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
                    family = Some(coll.GetFontFamily(index)?);
                    break;
                }
            }
            let family = family.ok_or_else(|| Error::new(HRESULT(-1), "no monospace font found"))?;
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
            Ok(Fonts { factory, regular, bold, fallbacks, em, cell_w, cell_h, baseline, cache: HashMap::new() })
        }
    }

    /// `emoji`: emoji presentation (an emoji codepoint, or text followed by
    /// U+FE0F), which prefers the color emoji font.
    /// `span` is the number of cells the character occupies: an emoji
    /// wider than that (a one-cell ❤️) is shrunk to fit, as Ghostty does,
    /// instead of being cut off.
    pub fn glyph(&mut self, cp: u32, bold: bool, emoji: bool, span: u8) -> Option<&Glyph> {
        let key = (cp, bold, emoji, span);
        if !self.cache.contains_key(&key) {
            let mut g = unsafe { self.rasterize(cp, bold, emoji, 1.0).ok().flatten() };
            if emoji {
                if let Some(width) = g.as_ref().map(|g| g.width()) {
                    let room = (self.cell_w * span as i32) as f32;
                    if width as f32 > room * 1.05 {
                        g = unsafe { self.rasterize(cp, bold, emoji, room / width as f32).ok().flatten() };
                    }
                }
            }
            self.cache.insert(key, g);
        }
        self.cache.get(&key).unwrap().as_ref()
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
            let idx = [glyph];
            let advance = [0f32];
            let run = DWRITE_GLYPH_RUN {
                fontFace: ManuallyDrop::new(Some(face.clone())),
                fontEmSize: self.em * scale,
                glyphCount: 1,
                glyphIndices: idx.as_ptr(),
                glyphAdvances: advance.as_ptr(),
                glyphOffsets: std::ptr::null(),
                isSideways: false.into(),
                bidiLevel: 0,
            };
            let mut layers = Vec::new();
            // Color fonts (COLR): one run per colored layer.
            if let Ok(color_runs) = self.factory.TranslateColorGlyphRun(0.0, self.baseline, &run, None, DWRITE_MEASURING_MODE_NATURAL, None, 0) {
                while color_runs.MoveNext().is_ok_and(|more| more.as_bool()) {
                    let Ok(cr) = color_runs.GetCurrentRun() else { break };
                    let cr = &*cr;
                    let color = (cr.paletteIndex != 0xffff).then(|| {
                        let c = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u32;
                        c(cr.runColor.r) << 16 | c(cr.runColor.g) << 8 | c(cr.runColor.b)
                    });
                    if let Some(mut layer) = self.layer(&cr.glyphRun, cr.baselineOriginX, cr.baselineOriginY)? {
                        layer.color = color;
                        layers.push(layer);
                    }
                }
            }
            if layers.is_empty() {
                if let Some(layer) = self.layer(&run, 0.0, self.baseline)? {
                    layers.push(layer);
                }
            }
            let _ = ManuallyDrop::into_inner(run.fontFace);
            Ok((!layers.is_empty()).then_some(Glyph { layers }))
        }
    }

    // One glyph run as a grayscale coverage mask; None if it has no pixels.
    unsafe fn layer(&self, run: &DWRITE_GLYPH_RUN, x: f32, y: f32) -> Result<Option<Layer>> {
        unsafe {
            let analysis = self.factory.CreateGlyphRunAnalysis(
                run,
                None,
                DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC,
                DWRITE_MEASURING_MODE_NATURAL,
                DWRITE_GRID_FIT_MODE_DEFAULT,
                DWRITE_TEXT_ANTIALIAS_MODE_GRAYSCALE,
                x,
                y,
            )?;
            let b = analysis.GetAlphaTextureBounds(DWRITE_TEXTURE_ALIASED_1x1)?;
            let (w, h) = (b.right - b.left, b.bottom - b.top);
            if w <= 0 || h <= 0 {
                return Ok(None); // blank (a space)
            }
            let mut mask = vec![0u8; (w * h) as usize];
            analysis.CreateAlphaTexture(DWRITE_TEXTURE_ALIASED_1x1, &b, &mut mask)?;
            Ok(Some(Layer { left: b.left, top: b.top, w, h, mask, color: None }))
        }
    }
}
