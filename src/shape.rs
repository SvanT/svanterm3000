// Shaping a grapheme of several codepoints (a letter with combining marks,
// an emoji ZWJ sequence, a skin tone, a flag) the way the old app's browser
// did: DirectWrite's system font fallback picks the font, its shaper turns
// the codepoints into positioned glyphs. Single codepoints don't come here.
use std::sync::Mutex;
use windows::Win32::Graphics::DirectWrite::*;
use windows::core::*;

// The grapheme as DirectWrite's analysis callbacks see it, which also
// collects the script analysis.
#[implement(IDWriteTextAnalysisSource, IDWriteTextAnalysisSink)]
struct Analysis {
    text: Vec<u16>,
    locale: Vec<u16>,
    // A Mutex, not a Cell: windows-rs wants COM objects Send + Sync (only
    // ever used on one thread here).
    script: Mutex<Option<DWRITE_SCRIPT_ANALYSIS>>,
}

impl IDWriteTextAnalysisSource_Impl for Analysis_Impl {
    fn GetTextAtPosition(&self, pos: u32, text: *mut *mut u16, len: *mut u32) -> Result<()> {
        let pos = pos as usize;
        unsafe {
            if pos < self.text.len() {
                *text = self.text.as_ptr().add(pos) as *mut u16;
                *len = (self.text.len() - pos) as u32;
            } else {
                *text = std::ptr::null_mut();
                *len = 0;
            }
        }
        Ok(())
    }

    fn GetTextBeforePosition(&self, pos: u32, text: *mut *mut u16, len: *mut u32) -> Result<()> {
        let pos = pos as usize;
        unsafe {
            if pos > 0 && pos <= self.text.len() {
                *text = self.text.as_ptr() as *mut u16;
                *len = pos as u32;
            } else {
                *text = std::ptr::null_mut();
                *len = 0;
            }
        }
        Ok(())
    }

    fn GetParagraphReadingDirection(&self) -> DWRITE_READING_DIRECTION {
        DWRITE_READING_DIRECTION_LEFT_TO_RIGHT
    }

    fn GetLocaleName(&self, pos: u32, len: *mut u32, name: *mut *mut u16) -> Result<()> {
        unsafe {
            *len = (self.text.len() as u32).saturating_sub(pos);
            *name = self.locale.as_ptr() as *mut u16;
        }
        Ok(())
    }

    fn GetNumberSubstitution(&self, pos: u32, len: *mut u32, sub: OutRef<'_, IDWriteNumberSubstitution>) -> Result<()> {
        unsafe {
            *len = (self.text.len() as u32).saturating_sub(pos);
        }
        sub.write(None)
    }
}

impl IDWriteTextAnalysisSink_Impl for Analysis_Impl {
    fn SetScriptAnalysis(&self, _pos: u32, _len: u32, analysis: *const DWRITE_SCRIPT_ANALYSIS) -> Result<()> {
        let mut script = self.script.lock().unwrap();
        if script.is_none() {
            *script = Some(unsafe { *analysis });
        }
        Ok(())
    }
    fn SetLineBreakpoints(&self, _: u32, _: u32, _: *const DWRITE_LINE_BREAKPOINT) -> Result<()> {
        Ok(())
    }
    fn SetBidiLevel(&self, _: u32, _: u32, _: u8, _: u8) -> Result<()> {
        Ok(())
    }
    fn SetNumberSubstitution(&self, _: u32, _: u32, _: InRef<'_, IDWriteNumberSubstitution>) -> Result<()> {
        Ok(())
    }
}

/// A shaped grapheme: its font, size scale (fallback fonts can be scaled to
/// match), and positioned glyphs.
pub struct Shaped {
    pub face: IDWriteFontFace,
    pub scale: f32,
    pub indices: Vec<u16>,
    pub advances: Vec<f32>,
    pub offsets: Vec<DWRITE_GLYPH_OFFSET>,
}

pub struct Shaper {
    fallback: IDWriteFontFallback,
    analyzer: IDWriteTextAnalyzer,
    collection: IDWriteFontCollection,
    family: HSTRING,
}

impl Shaper {
    pub fn new(factory: &IDWriteFactory2, collection: &IDWriteFontCollection, family: &str) -> Result<Shaper> {
        unsafe {
            Ok(Shaper {
                fallback: factory.GetSystemFontFallback()?,
                analyzer: factory.CreateTextAnalyzer()?,
                collection: collection.clone(),
                family: HSTRING::from(family),
            })
        }
    }

    /// Shape `cps` at `em` pixels, a segment per font the system
    /// fallback picks (starting from the terminal's font): a mark the font
    /// lacks comes from another font instead of showing as a box.
    pub fn shape(&self, cps: &[u32], bold: bool, em: f32) -> Result<Vec<Shaped>> {
        let text: Vec<u16> = cps.iter().filter_map(|&c| char::from_u32(c)).collect::<String>().encode_utf16().collect();
        let len = text.len() as u32;
        let analysis = Analysis { text: text.clone(), locale: "en-us\0".encode_utf16().collect(), script: Mutex::new(None) };
        let source: IDWriteTextAnalysisSource = analysis.into();
        let sink: IDWriteTextAnalysisSink = source.cast()?;
        let mut out = Vec::new();
        unsafe {
            self.analyzer.AnalyzeScript(&source, 0, len, &sink)?;
            // The Analysis object behind `source` collected the script.
            let script = source.as_impl().script.lock().unwrap().unwrap_or_default();
            let weight = DWRITE_FONT_WEIGHT(if bold { 700 } else { 400 });
            let mut pos = 0u32;
            while pos < len {
                let (mut mapped, mut font, mut scale) = (0u32, None, 1.0f32);
                self.fallback.MapCharacters(&source, pos, len - pos, &self.collection, &self.family, weight, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, &mut mapped, &mut font, &mut scale)?;
                let mapped = mapped.clamp(1, len - pos);
                let font: IDWriteFont = match font {
                    Some(f) => f,
                    None => {
                        // Nothing has it: the terminal's font (its .notdef box).
                        let (mut index, mut exists) = (0u32, Default::default());
                        self.collection.FindFamilyName(&self.family, &mut index, &mut exists)?;
                        self.collection.GetFontFamily(index)?.GetFirstMatchingFont(weight, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL)?
                    }
                };
                let face = font.CreateFontFace()?;
                out.push(self.glyphs(&text[pos as usize..(pos + mapped) as usize], &face, scale, &script, em)?);
                pos += mapped;
            }
        }
        Ok(out)
    }

    unsafe fn glyphs(&self, text: &[u16], face: &IDWriteFontFace, scale: f32, script: &DWRITE_SCRIPT_ANALYSIS, em: f32) -> Result<Shaped> {
        let len = text.len() as u32;
        let max = len * 3 + 16;
        let mut clusters = vec![0u16; len as usize];
        let mut text_props = vec![DWRITE_SHAPING_TEXT_PROPERTIES::default(); len as usize];
        let mut indices = vec![0u16; max as usize];
        let mut glyph_props = vec![DWRITE_SHAPING_GLYPH_PROPERTIES::default(); max as usize];
        let mut count = 0u32;
        let locale = w!("en-us");
        unsafe {
            self.analyzer.GetGlyphs(
                PCWSTR(text.as_ptr()),
                len,
                face,
                false,
                false,
                script,
                locale,
                None,
                None,
                None,
                0,
                max,
                clusters.as_mut_ptr(),
                text_props.as_mut_ptr(),
                indices.as_mut_ptr(),
                glyph_props.as_mut_ptr(),
                &mut count,
            )?;
            indices.truncate(count as usize);
            let mut advances = vec![0f32; count as usize];
            let mut offsets = vec![DWRITE_GLYPH_OFFSET::default(); count as usize];
            self.analyzer.GetGlyphPlacements(
                PCWSTR(text.as_ptr()),
                clusters.as_ptr(),
                text_props.as_mut_ptr(),
                len,
                indices.as_ptr(),
                glyph_props.as_ptr(),
                count,
                face,
                em * scale,
                false,
                false,
                script,
                locale,
                None,
                None,
                0,
                advances.as_mut_ptr(),
                offsets.as_mut_ptr(),
            )?;
            Ok(Shaped { face: face.clone(), scale, indices, advances, offsets })
        }
    }
}
