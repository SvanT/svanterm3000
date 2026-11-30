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

pub struct Glyph {
    pub left: i32, // offset from the cell's left edge
    pub top: i32,  // offset from the cell's top edge
    pub w: i32,
    pub h: i32,
    pub mask: Vec<u8>,
}

struct Fallback {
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
    cache: HashMap<(u32, bool), Option<Glyph>>,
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
                    fallbacks.push(Fallback { family: coll.GetFontFamily(index)?, faces: None });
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

    pub fn glyph(&mut self, cp: u32, bold: bool) -> Option<&Glyph> {
        if !self.cache.contains_key(&(cp, bold)) {
            let g = unsafe { self.rasterize(cp, bold).ok().flatten() };
            self.cache.insert((cp, bold), g);
        }
        self.cache.get(&(cp, bold)).unwrap().as_ref()
    }

    // The first font in the chain that has the character.
    unsafe fn face_for(&mut self, cp: u32, bold: bool) -> Result<(IDWriteFontFace, u16)> {
        unsafe {
            let mut idx = [0u16];
            let main = if bold { &self.bold } else { &self.regular };
            main.GetGlyphIndices([cp].as_ptr(), 1, idx.as_mut_ptr())?;
            if idx[0] != 0 {
                return Ok((main.clone(), idx[0]));
            }
            for fb in &mut self.fallbacks {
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
            Ok((main.clone(), 0)) // .notdef box
        }
    }

    unsafe fn rasterize(&mut self, cp: u32, bold: bool) -> Result<Option<Glyph>> {
        unsafe {
            let (face, glyph) = self.face_for(cp, bold)?;
            let face = &face;
            let idx = [glyph];
            let advance = [0f32];
            let run = DWRITE_GLYPH_RUN {
                fontFace: ManuallyDrop::new(Some(face.clone())),
                fontEmSize: self.em,
                glyphCount: 1,
                glyphIndices: idx.as_ptr(),
                glyphAdvances: advance.as_ptr(),
                glyphOffsets: std::ptr::null(),
                isSideways: false.into(),
                bidiLevel: 0,
            };
            let analysis = self.factory.CreateGlyphRunAnalysis(
                &run,
                None,
                DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC,
                DWRITE_MEASURING_MODE_NATURAL,
                DWRITE_GRID_FIT_MODE_DEFAULT,
                DWRITE_TEXT_ANTIALIAS_MODE_GRAYSCALE,
                0.0,
                self.baseline,
            );
            let _ = ManuallyDrop::into_inner(run.fontFace);
            let analysis = analysis?;
            let b = analysis.GetAlphaTextureBounds(DWRITE_TEXTURE_ALIASED_1x1)?;
            let (w, h) = (b.right - b.left, b.bottom - b.top);
            if w <= 0 || h <= 0 {
                return Ok(None); // blank glyph (space)
            }
            let mut mask = vec![0u8; (w * h) as usize];
            analysis.CreateAlphaTexture(DWRITE_TEXTURE_ALIASED_1x1, &b, &mut mask)?;
            Ok(Some(Glyph { left: b.left, top: b.top, w, h, mask }))
        }
    }
}
