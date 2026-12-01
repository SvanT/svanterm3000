// Vello (compute-shader 2D renderer) on wgpu, D3D12 or Vulkan, on the
// high-performance GPU. Text: the same glyph IDs and positions, drawn from
// the font's outlines (Vello has no ClearType and no hinting). A row redraw
// renders that row's scene into a row-sized target, as an app would.
use crate::{BG, CH, CROP, CW, Draw, EM, FG, FONT, H, Lib, Screen, W};
use std::sync::Arc;
use vello::kurbo::{Affine, Rect};
use vello::peniko::{Blob, Color, Fill, FontData};
use vello::{AaConfig, AaSupport, Glyph, RenderParams, Renderer, RendererOptions, Scene, wgpu};

pub struct Vello {
    device: wgpu::Device,
    queue: wgpu::Queue,
    renderer: Renderer,
    full: (wgpu::Texture, wgpu::TextureView),
    row: (wgpu::Texture, wgpu::TextureView),
    font: FontData,
    scene: Scene,
}

fn rgb(c: u32) -> Color {
    Color::from_rgb8((c >> 16) as u8, (c >> 8) as u8, c as u8)
}

fn target(device: &wgpu::Device, w: u32, h: u32) -> (wgpu::Texture, wgpu::TextureView) {
    let t = device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let v = t.create_view(&wgpu::TextureViewDescriptor::default());
    (t, v)
}

impl Vello {
    pub fn new(vulkan: bool) -> Vello {
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
        desc.backends = if vulkan { wgpu::Backends::VULKAN } else { wgpu::Backends::DX12 };
        let instance = wgpu::Instance::new(desc);
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            force_fallback_adapter: false,
            compatible_surface: None,
            apply_limit_buckets: false,
        }))
        .unwrap();
        eprintln!("vello on {:?}: {}", adapter.get_info().backend, adapter.get_info().name);
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor { required_limits: adapter.limits(), ..Default::default() })).unwrap();
        let renderer = Renderer::new(&device, RendererOptions { use_cpu: false, antialiasing_support: AaSupport::area_only(), num_init_threads: None, pipeline_cache: None }).unwrap();
        let full = target(&device, W, H);
        let row = target(&device, W, CH as u32);
        let font = FontData::new(Blob::new(Arc::new(std::fs::read(FONT).unwrap())), 0);
        Vello { device, queue, renderer, full, row, font, scene: Scene::new() }
    }
}

impl Lib for Vello {
    fn draw(&mut self, s: &Screen, what: Draw) {
        self.scene.reset();
        let (rows, top, view, h) = match what {
            Draw::Full => (0..s.rows.len(), 0, &self.full.1, H),
            Draw::Row(y) => (y..y + 1, y, &self.row.1, CH as u32),
        };
        self.scene.fill(Fill::NonZero, Affine::IDENTITY, rgb(BG), None, &Rect::new(0.0, 0.0, W as f64, h as f64));
        for y in rows {
            let base = (y - top) as f32 * CH + s.baseline;
            for run in &s.rows[y] {
                let glyphs = run.glyphs.iter().enumerate().map(|(i, &g)| Glyph { id: g as u32, x: (run.col + i) as f32 * CW, y: base });
                self.scene.draw_glyphs(&self.font).font_size(EM).brush(rgb(FG[run.color])).draw(Fill::NonZero, glyphs);
            }
        }
        self.renderer
            .render_to_texture(&self.device, &self.queue, &self.scene, view, &RenderParams { base_color: rgb(BG), width: W, height: h, antialiasing_method: AaConfig::Area })
            .unwrap();
    }

    fn wait(&mut self) {
        let _ = self.device.poll(wgpu::PollType::wait_indefinitely());
    }

    fn crop(&mut self) -> Vec<u8> {
        let pitch = (CROP.0 * 4).div_ceil(256) * 256;
        let buf = self.device.create_buffer(&wgpu::BufferDescriptor { label: None, size: (pitch * CROP.1) as u64, usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ, mapped_at_creation: false });
        let mut enc = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        enc.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo { texture: &self.full.0, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
            wgpu::TexelCopyBufferInfo { buffer: &buf, layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(pitch), rows_per_image: None } },
            wgpu::Extent3d { width: CROP.0, height: CROP.1, depth_or_array_layers: 1 },
        );
        self.queue.submit([enc.finish()]);
        buf.slice(..).map_async(wgpu::MapMode::Read, |_| {});
        let _ = self.device.poll(wgpu::PollType::wait_indefinitely());
        let data = buf.slice(..).get_mapped_range().unwrap();
        let mut out = Vec::new();
        for y in 0..CROP.1 as usize {
            for px in data[y * pitch as usize..][..CROP.0 as usize * 4].chunks(4) {
                out.extend_from_slice(&[px[2], px[1], px[0], 255]);
            }
        }
        out
    }
}
