// The grid pass on D3D11: a flip-model swap chain presented with Present(0)
// (DXGI's own vsync wait follows the primary monitor's refresh, 60 Hz here,
// even on the 240 Hz panel; the app paces frames itself).
//
// Only changed rows are drawn: the swap chain is flip-sequential, so each
// back buffer keeps its pixels, and with two of them the one being drawn is
// two frames old. A frame draws the rows that changed in it or the frame
// before (scissored), and tells DWM which rows changed (Present1). The swap
// chain is waitable: the app asks ready() before drawing and postpones the
// draw if no buffer is free, instead of blocking in Present until the next
// vblank (measured: 2-7 ms, on ~0.5% of frames in a flood).
use super::{ATLAS, Backend, Frame, MAX_LAYERS, MAX_LUTS};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::Fxc::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
use windows::core::*;

const SHADER: &str = include_str!("grid.hlsl");

pub struct D3d11 {
    dev: ID3D11Device,
    ctx: ID3D11DeviceContext,
    sc: IDXGISwapChain1,
    rtv: Option<ID3D11RenderTargetView>,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    cb: ID3D11Buffer,
    cells: Option<(ID3D11Buffer, ID3D11ShaderResourceView)>,
    layers: (ID3D11Buffer, ID3D11ShaderResourceView),
    atlas: (ID3D11Texture2D, ID3D11ShaderResourceView),
    luts: (ID3D11Texture2D, ID3D11ShaderResourceView),
    raster: ID3D11RasterizerState,
    // What changed in the last frame (None: everything), which the back
    // buffer about to be drawn hasn't got yet.
    prev: Option<Vec<(u32, u32)>>,
    capture: bool,
    captured: Option<Vec<u32>>,
    // Present without waiting for a free buffer (keep-alive presents).
    no_wait: bool,
    // The device is gone (see Backend::lost).
    lost: bool,
    // Bench: the present log's watch of the swap chain (ends when dropped).
    _watch: crate::presentlog::Watch,
    // Signalled when a buffer is free; ticket: one taken and not yet used.
    waitable: HANDLE,
    ticket: bool,
    // The last present's DXGI count and QPC time (see direct).
    last_present: (u32, i64),
    // A 1x1 target to clear in kick().
    kick: Option<ID3D11RenderTargetView>,
    w: u32,
    h: u32,
}

// The adapter that drives the window's monitor.
pub(super) fn adapter_for(hwnd: HWND) -> Option<IDXGIAdapter> {
    unsafe {
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let f: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let mut i = 0;
        while let Ok(a) = f.EnumAdapters1(i) {
            let mut j = 0;
            while let Ok(o) = a.EnumOutputs(j) {
                if o.GetDesc().is_ok_and(|d| d.Monitor == mon) {
                    return a.cast().ok();
                }
                j += 1;
            }
            i += 1;
        }
        None
    }
}

// grid.hlsl compiled at build time (build.rs, fxc.exe); empty when the
// build had no fxc.exe, and then compiled here at startup.
const VS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/grid_vs.cso"));
const PS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/grid_ps.cso"));

/// The vertex and pixel shader bytecode.
pub(super) fn shaders() -> Result<(std::borrow::Cow<'static, [u8]>, std::borrow::Cow<'static, [u8]>)> {
    if !VS.is_empty() && !PS.is_empty() {
        return Ok((VS.into(), PS.into()));
    }
    let (vs, ps) = (compile(s!("vs"), s!("vs_5_0"))?, compile(s!("ps"), s!("ps_5_0"))?);
    Ok((bytes(&vs).to_vec().into(), bytes(&ps).to_vec().into()))
}

fn compile(entry: PCSTR, target: PCSTR) -> Result<ID3DBlob> {
    unsafe {
        let mut blob = None;
        let mut errors = None;
        let r = D3DCompile(SHADER.as_ptr() as *const _, SHADER.len(), s!("grid.hlsl"), None, None, entry, target, D3DCOMPILE_OPTIMIZATION_LEVEL3, 0, &mut blob, Some(&mut errors));
        if let Some(e) = errors {
            let msg = std::slice::from_raw_parts(e.GetBufferPointer() as *const u8, e.GetBufferSize());
            eprintln!("grid.hlsl: {}", String::from_utf8_lossy(msg));
        }
        r?;
        Ok(blob.unwrap())
    }
}

pub(super) fn bytes(b: &ID3DBlob) -> &[u8] {
    unsafe { std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()) }
}

fn structured(dev: &ID3D11Device, count: usize, stride: u32) -> Result<(ID3D11Buffer, ID3D11ShaderResourceView)> {
    unsafe {
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: count as u32 * stride,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            MiscFlags: D3D11_RESOURCE_MISC_BUFFER_STRUCTURED.0 as u32,
            StructureByteStride: stride,
            ..Default::default()
        };
        let mut b = None;
        dev.CreateBuffer(&desc, None, Some(&mut b))?;
        let b = b.unwrap();
        let mut v = None;
        dev.CreateShaderResourceView(&b, None, Some(&mut v))?;
        Ok((b, v.unwrap()))
    }
}

fn texture(dev: &ID3D11Device, w: u32, h: u32, format: DXGI_FORMAT) -> Result<(ID3D11Texture2D, ID3D11ShaderResourceView)> {
    unsafe {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..Default::default()
        };
        let mut t = None;
        dev.CreateTexture2D(&desc, None, Some(&mut t))?;
        let t = t.unwrap();
        let mut v = None;
        dev.CreateShaderResourceView(&t, None, Some(&mut v))?;
        Ok((t, v.unwrap()))
    }
}

impl D3d11 {
    /// On the GPU driving the window's monitor, or on the CPU (WARP).
    pub fn new_on(hwnd: HWND, warp: bool) -> Result<D3d11> {
        unsafe {
            let adapter = if warp { None } else { adapter_for(hwnd) };
            let driver = match (warp, adapter.is_some()) {
                (true, _) => D3D_DRIVER_TYPE_WARP,
                (false, true) => D3D_DRIVER_TYPE_UNKNOWN,
                (false, false) => D3D_DRIVER_TYPE_HARDWARE,
            };
            let (mut dev, mut ctx) = (None, None);
            // Bench: SVD3D11NOTHREADS=1 also turns off the driver's internal
            // threading, as the composition swapchain API asks for.
            let mut flags = D3D11_CREATE_DEVICE_SINGLETHREADED;
            if cfg!(feature = "bench") && std::env::var_os("SVD3D11NOTHREADS").is_some_and(|v| v == "1") {
                flags |= D3D11_CREATE_DEVICE_PREVENT_INTERNAL_THREADING_OPTIMIZATIONS;
            }
            D3D11CreateDevice(adapter.as_ref(), driver, HMODULE::default(), flags, None, D3D11_SDK_VERSION, Some(&mut dev), None, Some(&mut ctx))?;
            let (dev, ctx): (ID3D11Device, ID3D11DeviceContext) = (dev.unwrap(), ctx.unwrap());
            dev.cast::<IDXGIDevice1>()?.SetMaximumFrameLatency(1)?;
            let f: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_NONE,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                Flags: DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32,
                ..Default::default()
            };
            let sc = f.CreateSwapChainForHwnd(&dev, hwnd, &desc, None, None)?;
            let sc2: IDXGISwapChain2 = sc.cast()?;
            sc2.SetMaximumFrameLatency(1)?;
            let waitable = sc2.GetFrameLatencyWaitableObject();
            let rd = D3D11_RASTERIZER_DESC { FillMode: D3D11_FILL_SOLID, CullMode: D3D11_CULL_NONE, DepthClipEnable: true.into(), ScissorEnable: true.into(), ..Default::default() };
            let mut raster = None;
            dev.CreateRasterizerState(&rd, Some(&mut raster))?;
            f.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER)?;
            let watch = crate::presentlog::watch(&sc.cast()?);
            let (vsb, psb) = shaders()?;
            let (mut vs, mut ps) = (None, None);
            dev.CreateVertexShader(&vsb, None, Some(&mut vs))?;
            dev.CreatePixelShader(&psb, None, Some(&mut ps))?;
            let cbd = D3D11_BUFFER_DESC { ByteWidth: std::mem::size_of::<Frame>() as u32, Usage: D3D11_USAGE_DEFAULT, BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32, ..Default::default() };
            let mut cb = None;
            dev.CreateBuffer(&cbd, None, Some(&mut cb))?;
            let layers = structured(&dev, MAX_LAYERS * 2, 16)?;
            let atlas = texture(&dev, ATLAS, ATLAS, DXGI_FORMAT_R8G8B8A8_UINT)?;
            let luts = texture(&dev, 256, MAX_LUTS * 4, DXGI_FORMAT_R8_UINT)?;
            Ok(D3d11 {
                dev,
                ctx,
                sc,
                rtv: None,
                vs: vs.unwrap(),
                ps: ps.unwrap(),
                cb: cb.unwrap(),
                raster: raster.unwrap(),
                cells: None,
                layers,
                atlas,
                luts,
                prev: None,
                capture: false,
                captured: None,
                kick: None,
                last_present: (0, 0),
                no_wait: false,
                lost: false,
                _watch: watch,
                waitable,
                ticket: false,
                w: 0,
                h: 0,
            })
        }
    }

    // Draw the lines `spans` of the frame into `rtv` (w x h).
    fn render(&self, rtv: &ID3D11RenderTargetView, f: &Frame, spans: &[(u32, u32)]) {
        let Some((_, cells)) = &self.cells else { return };
        unsafe {
            self.ctx.UpdateSubresource(&self.cb, 0, None, f as *const Frame as *const _, 0, 0);
            self.ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            self.ctx.RSSetViewports(Some(&[D3D11_VIEWPORT { Width: f.width as f32, Height: f.height as f32, MaxDepth: 1.0, ..Default::default() }]));
            self.ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            self.ctx.VSSetShader(&self.vs, None);
            self.ctx.PSSetShader(&self.ps, None);
            self.ctx.PSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            self.ctx.PSSetShaderResources(0, Some(&[Some(cells.clone()), Some(self.layers.1.clone()), Some(self.atlas.1.clone()), Some(self.luts.1.clone())]));
            self.ctx.RSSetState(&self.raster);
            for &(top, bottom) in spans {
                self.ctx.RSSetScissorRects(Some(&[RECT { left: 0, top: top as i32, right: f.width as i32, bottom: bottom.min(f.height) as i32 }]));
                self.ctx.Draw(3, 0);
            }
        }
    }

    // Bench: the back buffer as it's about to be presented.
    fn copy_back(&self, f: &Frame) -> Option<Vec<u32>> {
        let back: ID3D11Texture2D = unsafe { self.sc.GetBuffer(0) }.ok()?;
        Some(self.read_texture(&back, f.width, f.height))
    }

    fn read_texture(&self, tex: &ID3D11Texture2D, w: u32, h: u32) -> Vec<u32> {
        unsafe {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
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
            self.ctx.CopySubresourceRegion(&st, 0, 0, 0, 0, tex, 0, Some(&D3D11_BOX { left: 0, top: 0, front: 0, right: w, bottom: h, back: 1 }));
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m)).unwrap();
            let mut v = Vec::with_capacity((w * h) as usize);
            for y in 0..h {
                let row = std::slice::from_raw_parts((m.pData as *const u8).add(y as usize * m.RowPitch as usize) as *const u32, w as usize);
                v.extend(row.iter().map(|p| p & 0xffffff));
            }
            self.ctx.Unmap(&st, 0);
            v
        }
    }
}

impl Backend for D3d11 {
    fn resize(&mut self, w: u32, h: u32) {
        if (w, h) == (self.w, self.h) || w == 0 || h == 0 {
            return;
        }
        unsafe {
            self.rtv = None;
            self.ctx.ClearState();
            self.ctx.Flush();
            if self.sc.ResizeBuffers(0, w, h, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT).is_err() {
                return;
            }
            if let Ok(back) = self.sc.GetBuffer::<ID3D11Texture2D>(0) {
                let mut rtv = None;
                let _ = self.dev.CreateRenderTargetView(&back, None, Some(&mut rtv));
                self.rtv = rtv;
            }
        }
        (self.w, self.h) = (w, h);
        self.prev = None; // new buffers: draw them whole
    }

    fn cells_capacity(&mut self, count: usize) {
        self.cells = structured(&self.dev, count, 16).ok();
    }

    fn write_cells(&mut self, first: usize, cells: &[[u32; 4]]) {
        let Some((b, _)) = &self.cells else { return };
        let bx = D3D11_BOX { left: first as u32 * 16, right: (first + cells.len()) as u32 * 16, top: 0, bottom: 1, front: 0, back: 1 };
        unsafe { self.ctx.UpdateSubresource(b, 0, Some(&bx), cells.as_ptr() as *const _, 0, 0) };
    }

    fn write_layers(&mut self, first: usize, layers: &[[u32; 8]]) {
        if layers.is_empty() {
            return;
        }
        let bx = D3D11_BOX { left: first as u32 * 32, right: (first + layers.len()) as u32 * 32, top: 0, bottom: 1, front: 0, back: 1 };
        unsafe { self.ctx.UpdateSubresource(&self.layers.0, 0, Some(&bx), layers.as_ptr() as *const _, 0, 0) };
    }

    fn write_atlas(&mut self, x: u32, y: u32, w: u32, h: u32, rgba: &[u8]) {
        let bx = D3D11_BOX { left: x, right: x + w, top: y, bottom: y + h, front: 0, back: 1 };
        unsafe { self.ctx.UpdateSubresource(&self.atlas.0, 0, Some(&bx), rgba.as_ptr() as *const _, w * 4, 0) };
    }

    fn write_luts(&mut self, first_row: u32, rows: &[[u8; 256]]) {
        let bx = D3D11_BOX { left: 0, right: 256, top: first_row, bottom: first_row + rows.len() as u32, front: 0, back: 1 };
        unsafe { self.ctx.UpdateSubresource(&self.luts.0, 0, Some(&bx), rows.as_ptr() as *const _, 256, 0) };
    }

    fn draw(&mut self, f: &Frame, changed: Option<&[(u32, u32)]>) {
        crate::presentlog::mark("draw");
        let Some(rtv) = self.rtv.clone() else { return };
        let all = [(0, f.height)];
        // This frame's changes, plus last frame's (this buffer missed them).
        let spans = match (changed, &self.prev) {
            (Some(now), Some(prev)) => super::merge(now.iter().chain(prev.iter()).copied().collect()),
            _ => all.to_vec(),
        };
        self.render(&rtv, f, &spans);
        if self.capture {
            self.captured = self.copy_back(f);
        }
        let mut rects: Vec<RECT> = changed.unwrap_or(&all).iter().map(|&(t, b)| RECT { left: 0, top: t as i32, right: f.width as i32, bottom: b.min(f.height) as i32 }).collect();
        if rects.is_empty() {
            // Nothing changed (a keep-alive present): no rects would mean all.
            rects.push(RECT { left: 0, top: 0, right: 1, bottom: 1 });
        }
        unsafe {
            let params = DXGI_PRESENT_PARAMETERS { DirtyRectsCount: rects.len() as u32, pDirtyRects: rects.as_mut_ptr(), pScrollRect: std::ptr::null_mut(), pScrollOffset: std::ptr::null_mut() };
            crate::presentlog::mark("present-call");
            // A keep-alive present that would wait is skipped (it fails
            // with DXGI_ERROR_WAS_STILL_DRAWING); the back buffer then
            // already holds this frame, which the next draw builds on.
            let flags = if self.no_wait { DXGI_PRESENT_DO_NOT_WAIT } else { DXGI_PRESENT(0) };
            // Callers that didn't ask ready() (the bench, a full redraw)
            // wait here for the buffer.
            if !self.ticket {
                let _ = windows::Win32::System::Threading::WaitForSingleObject(self.waitable, 1000);
            }
            // A skipped keep-alive keeps its ticket.
            match self.sc.Present1(0, flags, &params).ok() {
                Ok(()) => self.ticket = false,
                Err(e) if e.code() == DXGI_ERROR_DEVICE_REMOVED || e.code() == DXGI_ERROR_DEVICE_RESET => self.lost = true,
                Err(_) => {}
            }
            crate::presentlog::mark("present-done");
            crate::presentlog::presented(&self.sc.cast().unwrap());
            self.last_present = (self.sc.GetLastPresentCount().unwrap_or(0), super::qpc());
        }
        self.prev = changed.map(|c| c.to_vec());
    }

    fn capture(&mut self, on: bool) {
        self.capture = on;
    }

    fn presented(&mut self) -> Option<Vec<u32>> {
        self.captured.take()
    }

    fn ready(&mut self) -> bool {
        if !self.ticket {
            self.ticket = unsafe { windows::Win32::System::Threading::WaitForSingleObject(self.waitable, 0) } == WAIT_OBJECT_0;
        }
        self.ticket
    }

    fn lost(&mut self) -> bool {
        self.lost |= unsafe { self.dev.GetDeviceRemovedReason() }.is_err();
        self.lost
    }

    fn adapter(&mut self) -> Option<i64> {
        let a = unsafe { self.dev.cast::<IDXGIDevice>().ok()?.GetAdapter().ok()?.GetDesc().ok()? };
        // WARP isn't tied to a monitor's GPU.
        (a.VendorId != 0x1414).then(|| super::luid(a.AdapterLuid))
    }

    fn lose(&mut self) {
        // D3D11 has no way to remove its device: only the app's side of it.
        self.lost = true;
    }

    fn keep_alive(&mut self, f: &Frame) {
        if !self.ready() {
            return; // no buffer free: a keep-alive isn't worth waiting for
        }
        self.no_wait = true;
        self.draw(f, Some(&[]));
        self.no_wait = false;
    }

    fn direct(&mut self, frame_ms: f64) -> Option<bool> {
        super::dxgi_direct(&self.sc.cast().ok()?, self.last_present, frame_ms)
    }

    fn kick(&mut self) {
        unsafe {
            if self.kick.is_none() {
                let desc = D3D11_TEXTURE2D_DESC { Width: 1, Height: 1, MipLevels: 1, ArraySize: 1, Format: DXGI_FORMAT_B8G8R8A8_UNORM, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Usage: D3D11_USAGE_DEFAULT, BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32, ..Default::default() };
                let mut tex = None;
                if self.dev.CreateTexture2D(&desc, None, Some(&mut tex)).is_err() {
                    return;
                }
                let mut rtv = None;
                let _ = self.dev.CreateRenderTargetView(&tex.unwrap(), None, Some(&mut rtv));
                self.kick = rtv;
            }
            if let Some(rtv) = &self.kick {
                self.ctx.ClearRenderTargetView(rtv, &[0.0; 4]);
                self.ctx.Flush();
            }
        }
    }

    fn sync(&mut self) {
        unsafe {
            let mut q = None;
            if self.dev.CreateQuery(&D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 }, Some(&mut q)).is_err() {
                return;
            }
            let q = q.unwrap();
            self.ctx.End(&q);
            let mut done = BOOL(0);
            while self.ctx.GetData(&q, Some(&mut done as *mut _ as *mut _), 4, 0).is_err() || !done.as_bool() {
                std::hint::spin_loop();
            }
        }
    }

    fn read(&mut self, f: &Frame) -> Vec<u32> {
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC {
                Width: f.width,
                Height: f.height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                ..Default::default()
            };
            let mut target = None;
            self.dev.CreateTexture2D(&desc, None, Some(&mut target)).unwrap();
            let target = target.unwrap();
            let mut rtv = None;
            self.dev.CreateRenderTargetView(&target, None, Some(&mut rtv)).unwrap();
            self.render(&rtv.unwrap(), f, &[(0, f.height)]);
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            let mut st = None;
            self.dev.CreateTexture2D(&desc, None, Some(&mut st)).unwrap();
            let st = st.unwrap();
            self.ctx.CopyResource(&st, &target);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m)).unwrap();
            let mut v = Vec::with_capacity((f.width * f.height) as usize);
            for y in 0..f.height {
                let row = std::slice::from_raw_parts((m.pData as *const u8).add(y as usize * m.RowPitch as usize) as *const u32, f.width as usize);
                v.extend(row.iter().map(|p| p & 0xffffff));
            }
            self.ctx.Unmap(&st, 0);
            v
        }
    }
}

// Release the swap chain for good when dropped (a new renderer for the same
// window can only make its swap chain once the old one is gone): D3D11
// destroys objects lazily, after the context lets go of them.
impl Drop for D3d11 {
    fn drop(&mut self) {
        unsafe {
            self.rtv = None;
            self.ctx.ClearState();
            self.ctx.Flush();
        }
    }
}
