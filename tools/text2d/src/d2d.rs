// Direct2D on D3D11 (the NVIDIA GPU), text as DirectWrite glyph runs with
// ClearType, the fastest way Direct2D draws text. Also loads the font for
// everyone: glyph IDs and the baseline.
use crate::{BG, CH, CROP, CW, Draw, EM, FG, FONT, H, Lib, Screen, W};
use std::mem::ManuallyDrop;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::*;

pub struct Fonts {
    pub face: IDWriteFontFace,
    ascent: f32,
    descent: f32,
}

impl Fonts {
    pub fn new() -> Fonts {
        unsafe {
            let f: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).unwrap();
            let file = f.CreateFontFileReference(&HSTRING::from(FONT), None).unwrap();
            let face = f.CreateFontFace(DWRITE_FONT_FACE_TYPE_TRUETYPE, &[Some(file)], 0, DWRITE_FONT_SIMULATIONS_NONE).unwrap();
            let mut m = DWRITE_FONT_METRICS::default();
            face.GetMetrics(&mut m);
            let px = EM / m.designUnitsPerEm as f32;
            Fonts { face, ascent: m.ascent as f32 * px, descent: m.descent as f32 * px }
        }
    }

    pub fn glyph(&self, c: char) -> u16 {
        let mut g = 0u16;
        unsafe { self.face.GetGlyphIndices(&(c as u32), 1, &mut g).unwrap() };
        g
    }

    /// Baseline below a row's top: the font's height centred in the cell.
    pub fn baseline(&self) -> f32 {
        ((CH - self.ascent - self.descent) / 2.0 + self.ascent).round()
    }
}

/// The NVIDIA adapter, if there is one.
pub fn nvidia() -> Option<IDXGIAdapter1> {
    unsafe {
        let f: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let mut i = 0;
        while let Ok(a) = f.EnumAdapters1(i) {
            if a.GetDesc1().ok()?.VendorId == 0x10de {
                return Some(a);
            }
            i += 1;
        }
        None
    }
}

fn color(c: u32) -> D2D1_COLOR_F {
    let f = |s: u32| ((c >> s) & 255) as f32 / 255.0;
    D2D1_COLOR_F { r: f(16), g: f(8), b: f(0), a: 1.0 }
}

pub struct D2d {
    dev: ID3D11Device,
    ctx3: ID3D11DeviceContext,
    tex: ID3D11Texture2D,
    ctx: ID2D1DeviceContext,
    face: IDWriteFontFace,
    bg: ID2D1SolidColorBrush,
    fg: Vec<ID2D1SolidColorBrush>,
    query: ID3D11Query,
    advances: Vec<f32>,
}

impl D2d {
    pub fn new(fonts: &Fonts) -> D2d {
        unsafe {
            let a = nvidia().map(|a| a.cast::<IDXGIAdapter>().unwrap());
            let driver = if a.is_some() { D3D_DRIVER_TYPE_UNKNOWN } else { D3D_DRIVER_TYPE_HARDWARE };
            let (mut dev, mut ctx3) = (None, None);
            D3D11CreateDevice(a.as_ref(), driver, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut dev), None, Some(&mut ctx3)).unwrap();
            let (dev, ctx3): (ID3D11Device, ID3D11DeviceContext) = (dev.unwrap(), ctx3.unwrap());
            let desc = D3D11_TEXTURE2D_DESC {
                Width: W,
                Height: H,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                ..Default::default()
            };
            let mut tex = None;
            dev.CreateTexture2D(&desc, None, Some(&mut tex)).unwrap();
            let tex = tex.unwrap();
            let factory: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).unwrap();
            let d2dev = factory.CreateDevice(&dev.cast::<IDXGIDevice>().unwrap()).unwrap();
            let ctx = d2dev.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE).unwrap();
            let props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_IGNORE },
                dpiX: 96.0,
                dpiY: 96.0,
                bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET,
                ..Default::default()
            };
            let bitmap = ctx.CreateBitmapFromDxgiSurface(&tex.cast::<IDXGISurface>().unwrap(), Some(&props)).unwrap();
            ctx.SetTarget(&bitmap);
            ctx.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_CLEARTYPE);
            let bg = ctx.CreateSolidColorBrush(&color(BG), None).unwrap();
            let fg = FG.iter().map(|&c| ctx.CreateSolidColorBrush(&color(c), None).unwrap()).collect();
            let mut query = None;
            dev.CreateQuery(&D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 }, Some(&mut query)).unwrap();
            D2d { dev, ctx3, tex, ctx, face: fonts.face.clone(), bg, fg, query: query.unwrap(), advances: vec![CW; crate::COLS] }
        }
    }
}

impl Lib for D2d {
    fn draw(&mut self, s: &Screen, what: Draw) {
        unsafe {
            self.ctx.BeginDraw();
            let rows = match what {
                Draw::Full => {
                    self.ctx.Clear(Some(&color(BG)));
                    0..s.rows.len()
                }
                Draw::Row(y) => {
                    let r = D2D_RECT_F { left: 0.0, top: y as f32 * CH, right: W as f32, bottom: (y + 1) as f32 * CH };
                    self.ctx.PushAxisAlignedClip(&r, D2D1_ANTIALIAS_MODE_ALIASED);
                    self.ctx.FillRectangle(&r, &self.bg);
                    y..y + 1
                }
            };
            for y in rows {
                for run in &s.rows[y] {
                    let g = DWRITE_GLYPH_RUN {
                        fontFace: ManuallyDrop::new(Some(self.face.clone())),
                        fontEmSize: EM,
                        glyphCount: run.glyphs.len() as u32,
                        glyphIndices: run.glyphs.as_ptr(),
                        glyphAdvances: self.advances.as_ptr(),
                        glyphOffsets: std::ptr::null(),
                        isSideways: false.into(),
                        bidiLevel: 0,
                    };
                    let at = windows_numerics::Vector2 { x: run.col as f32 * CW, y: y as f32 * CH + s.baseline };
                    self.ctx.DrawGlyphRun(at, &g, None, &self.fg[run.color], DWRITE_MEASURING_MODE_NATURAL);
                    drop(ManuallyDrop::into_inner(g.fontFace));
                }
            }
            if let Draw::Row(_) = what {
                self.ctx.PopAxisAlignedClip();
            }
            self.ctx.EndDraw(None, None).unwrap();
        }
    }

    fn wait(&mut self) {
        unsafe {
            self.ctx3.End(&self.query);
            let mut done = BOOL(0);
            while self.ctx3.GetData(&self.query, Some(&mut done as *mut _ as *mut _), 4, 0).is_err() || !done.as_bool() {}
        }
    }

    fn crop(&mut self) -> Vec<u8> {
        unsafe {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: CROP.0,
                Height: CROP.1,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ..Default::default()
            };
            let mut st = None;
            self.dev.CreateTexture2D(&desc, None, Some(&mut st)).unwrap();
            let st = st.unwrap();
            let bx = D3D11_BOX { left: 0, top: 0, front: 0, right: CROP.0, bottom: CROP.1, back: 1 };
            self.ctx3.CopySubresourceRegion(&st, 0, 0, 0, 0, &self.tex, 0, Some(&bx));
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx3.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m)).unwrap();
            let mut out = Vec::new();
            for y in 0..CROP.1 as usize {
                out.extend_from_slice(std::slice::from_raw_parts((m.pData as *const u8).add(y * m.RowPitch as usize), CROP.0 as usize * 4));
            }
            self.ctx3.Unmap(&st, 0);
            out
        }
    }
}
