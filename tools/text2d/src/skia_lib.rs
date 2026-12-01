// Skia (Ganesh) on D3D12, the NVIDIA GPU, text with subpixel (LCD)
// antialiasing and hinting, as glyph IDs at fixed positions.
use crate::{BG, CH, CROP, CW, Draw, EM, FG, FONT, H, Lib, Screen, W};
use skia_safe::gpu::{self, d3d::BackendContext, DirectContext, Protected, SyncCpu};
use skia_safe::{font, AlphaType, Color, ColorType, Data, Font, FontHinting, FontMgr, ImageInfo, Paint, PixelGeometry, Point, Rect, Surface, SurfaceProps, SurfacePropsFlags};
use windows62::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
use windows62::Win32::Graphics::Direct3D12::{D3D12CreateDevice, ID3D12CommandQueue, ID3D12Device};
use windows62::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory4};

pub struct Skia {
    ctx: DirectContext,
    surface: Surface,
    font: Font,
    bg: Paint,
    fg: Vec<Paint>,
    _keep: (IDXGIAdapter1, ID3D12Device, ID3D12CommandQueue),
}

fn rgb(c: u32) -> Color {
    Color::from_rgb((c >> 16) as u8, (c >> 8) as u8, c as u8)
}

impl Skia {
    pub fn new() -> Skia {
        unsafe {
            let factory: IDXGIFactory4 = CreateDXGIFactory1().unwrap();
            let mut i = 0;
            let adapter = loop {
                let a = factory.EnumAdapters1(i).expect("no NVIDIA adapter");
                if a.GetDesc1().unwrap().VendorId == 0x10de {
                    break a;
                }
                i += 1;
            };
            let mut device: Option<ID3D12Device> = None;
            D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut device).unwrap();
            let device = device.unwrap();
            let queue: ID3D12CommandQueue = device.CreateCommandQueue(&Default::default()).unwrap();
            let backend = BackendContext { adapter: adapter.clone(), device: device.clone(), queue: queue.clone(), memory_allocator: None, protected_context: Protected::No };
            let mut ctx = gpu::direct_contexts::make_d3d(&backend, None).expect("Skia D3D context");
            let info = ImageInfo::new((W as i32, H as i32), ColorType::BGRA8888, AlphaType::Premul, None);
            let props = SurfaceProps::new(SurfacePropsFlags::default(), PixelGeometry::RGBH);
            let surface = gpu::surfaces::render_target(&mut ctx, gpu::Budgeted::Yes, &info, None, gpu::SurfaceOrigin::TopLeft, Some(&props), false, None).expect("Skia surface");
            let typeface = FontMgr::new().new_from_data(Data::new_copy(&std::fs::read(FONT).unwrap()), None).unwrap();
            let mut font = Font::new(typeface, EM);
            font.set_edging(font::Edging::SubpixelAntiAlias);
            font.set_hinting(FontHinting::Normal);
            let paint = |c: u32| {
                let mut p = Paint::default();
                p.set_color(rgb(c));
                p.set_anti_alias(true);
                p
            };
            Skia { ctx, surface, font, bg: paint(BG), fg: FG.iter().map(|&c| paint(c)).collect(), _keep: (adapter, device, queue) }
        }
    }
}

impl Lib for Skia {
    fn draw(&mut self, s: &Screen, what: Draw) {
        let canvas = self.surface.canvas();
        let rows = match what {
            Draw::Full => {
                canvas.clear(rgb(BG));
                0..s.rows.len()
            }
            Draw::Row(y) => {
                let r = Rect::from_xywh(0.0, y as f32 * CH, W as f32, CH);
                canvas.save();
                canvas.clip_rect(r, None, false);
                canvas.draw_rect(r, &self.bg);
                y..y + 1
            }
        };
        for y in rows {
            for run in &s.rows[y] {
                let pos: Vec<Point> = (0..run.glyphs.len()).map(|i| Point::new((run.col + i) as f32 * CW, 0.0)).collect();
                canvas.draw_glyphs_at(&run.glyphs, &pos[..], (0.0, y as f32 * CH + s.baseline), &self.font, &self.fg[run.color]);
            }
        }
        if let Draw::Row(_) = what {
            canvas.restore();
        }
    }

    fn wait(&mut self) {
        let _ = self.ctx.flush_and_submit_surface(&mut self.surface, SyncCpu::Yes);
    }

    fn crop(&mut self) -> Vec<u8> {
        let info = ImageInfo::new((CROP.0 as i32, CROP.1 as i32), ColorType::BGRA8888, AlphaType::Premul, None);
        let mut out = vec![0u8; (CROP.0 * CROP.1 * 4) as usize];
        self.surface.read_pixels(&info, &mut out, CROP.0 as usize * 4, (0, 0));
        out
    }
}
