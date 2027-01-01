// The grid pass on D3D11, shown through the composition swapchain API
// (present11.rs) where the system can show it directly; elsewhere GDI draws.
//
// One device for all windows on a GPU (Device, below): each window has its
// own presenter, cells, atlas and blend tables on it. All windows run on one
// thread, so the device is never used by two threads at once.
//
// Only changed rows are drawn: each buffer keeps its pixels, and the
// presenter says how many frames ago the one to draw was drawn; a frame
// draws the rows that changed since then (scissored) and tells the
// presenter which rows changed in it.
use super::present11::{Comp, Presenter};
use super::{ATLAS, Backend, Frame, MAX_LAYERS, MAX_LUTS};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::Fxc::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
use windows::core::*;
use std::rc::{Rc, Weak};

const SHADER: &str = include_str!("grid.hlsl");

// Frames of change history kept: enough for buffers drawn this long ago.
const HISTORY: usize = 8;

pub struct D3d11 {
    // Keeps the shared device alive (dev, ctx, vs, ps and raster are its).
    device: Rc<Device>,
    dev: ID3D11Device,
    ctx: ID3D11DeviceContext,
    out: Box<dyn Presenter>,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    cb: ID3D11Buffer,
    cells: Option<(ID3D11Buffer, ID3D11ShaderResourceView)>,
    layers: (ID3D11Buffer, ID3D11ShaderResourceView),
    atlas: (ID3D11Texture2D, ID3D11ShaderResourceView),
    luts: (ID3D11Texture2D, ID3D11ShaderResourceView),
    raster: ID3D11RasterizerState,
    // The rows that changed in each of the last frames, oldest first
    // (None: everything), for buffers drawn a few frames ago.
    history: std::collections::VecDeque<Option<Vec<(u32, u32)>>>,
    capture: bool,
    captured: Option<Vec<u32>>,
    // The device is gone (see Backend::lost).
    lost: bool,
    w: u32,
    h: u32,
}

/// A D3D11 device and what every window's pass on it shares.
pub struct Device {
    dev: ID3D11Device,
    ctx: ID3D11DeviceContext,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    raster: ID3D11RasterizerState,
    // The GPU (None: Microsoft's software adapter, never shared).
    luid: Option<i64>,
    // Bench: lost on purpose (SVLOSE), for every window on it.
    gone: std::cell::Cell<bool>,
}

thread_local! {
    // The device new windows use, while some window holds it.
    static SHARED: std::cell::RefCell<Weak<Device>> = const { std::cell::RefCell::new(Weak::new()) };
}

impl Device {
    /// On the GPU driving the window's monitor. Takes ~0.2 s: made on
    /// another thread (Grid::start). (D3D11 on the CPU, WARP, can't present
    /// through the composition swapchain: E_NOTIMPL, measured 2026-12-06.)
    pub fn new(hwnd: HWND) -> Result<Device> {
        unsafe {
            let adapter = adapter_for(hwnd);
            let driver = if adapter.is_some() { D3D_DRIVER_TYPE_UNKNOWN } else { D3D_DRIVER_TYPE_HARDWARE };
            let (mut dev, mut ctx) = (None, None);
            // The composition swapchain API asks for a device without the
            // driver's internal threading (measured: frames reach the screen
            // ~1 ms sooner, less CPU).
            let flags = D3D11_CREATE_DEVICE_SINGLETHREADED | D3D11_CREATE_DEVICE_PREVENT_INTERNAL_THREADING_OPTIMIZATIONS;
            D3D11CreateDevice(adapter.as_ref(), driver, HMODULE::default(), flags, None, D3D11_SDK_VERSION, Some(&mut dev), None, Some(&mut ctx))?;
            let (dev, ctx): (ID3D11Device, ID3D11DeviceContext) = (dev.unwrap(), ctx.unwrap());
            let rd = D3D11_RASTERIZER_DESC { FillMode: D3D11_FILL_SOLID, CullMode: D3D11_CULL_NONE, DepthClipEnable: true.into(), ScissorEnable: true.into(), ..Default::default() };
            let mut raster = None;
            dev.CreateRasterizerState(&rd, Some(&mut raster))?;
            let (vsb, psb) = shaders()?;
            let (mut vs, mut ps) = (None, None);
            dev.CreateVertexShader(&vsb, None, Some(&mut vs))?;
            dev.CreatePixelShader(&psb, None, Some(&mut ps))?;
            let luid = dev.cast::<IDXGIDevice>()?.GetAdapter()?.GetDesc().ok().filter(|a| a.VendorId != 0x1414).map(|a| super::luid(a.AdapterLuid));
            Ok(Device { dev, ctx, vs: vs.unwrap(), ps: ps.unwrap(), raster: raster.unwrap(), luid, gone: std::cell::Cell::new(false) })
        }
    }

    fn removed(&self) -> bool {
        self.gone.get() || unsafe { self.dev.GetDeviceRemovedReason() }.is_err()
    }

    /// The shared device, if there is one for the GPU driving the window's
    /// monitor and it isn't lost. Bench: SVSHAREDEVICE=0 never shares.
    pub fn shared_for(hwnd: HWND) -> Option<Rc<Device>> {
        if cfg!(feature = "bench") && std::env::var_os("SVSHAREDEVICE").is_some_and(|v| v == "0") {
            return None;
        }
        let d = SHARED.with(|s| s.borrow().upgrade())?;
        let theirs = adapter_for(hwnd).and_then(|a| unsafe { a.GetDesc() }.ok()).map(|d| super::luid(d.AdapterLuid));
        (!d.removed() && d.luid.is_some() && d.luid == theirs).then_some(d)
    }

    /// Offer the device to windows made from now on (on the windows'
    /// thread), unless they have a working one already.
    fn offer(d: &Rc<Device>) {
        if d.luid.is_none() || d.removed() {
            return;
        }
        SHARED.with(|s| {
            let mut s = s.borrow_mut();
            if s.upgrade().is_none_or(|old| old.removed()) {
                *s = Rc::downgrade(d);
            }
        });
    }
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
    /// The window's pass on `device`: its presenter, cells, atlas and blend
    /// tables (a few ms; the device is what takes long to make).
    pub fn on(device: Rc<Device>, hwnd: HWND) -> Result<D3d11> {
        unsafe {
            let (dev, ctx) = (device.dev.clone(), device.ctx.clone());
            // Without it (no direct path here): GDI draws the window.
            let out: Box<dyn Presenter> = Box::new(Comp::new(&dev, hwnd).ok_or_else(|| Error::new(E_NOTIMPL, "the composition swapchain can't show this window directly"))?);
            crate::presentlog::mark("presenter-comp");
            let cbd = D3D11_BUFFER_DESC { ByteWidth: std::mem::size_of::<Frame>() as u32, Usage: D3D11_USAGE_DEFAULT, BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32, ..Default::default() };
            let mut cb = None;
            dev.CreateBuffer(&cbd, None, Some(&mut cb))?;
            let layers = structured(&dev, MAX_LAYERS * 2, 16)?;
            // One row until the grid sizes it (Backend::atlas_rows).
            let atlas = texture(&dev, ATLAS, 1, DXGI_FORMAT_R8G8B8A8_UINT)?;
            let luts = texture(&dev, 256, MAX_LUTS * 4, DXGI_FORMAT_R8_UINT)?;
            Ok(D3d11 {
                vs: device.vs.clone(),
                ps: device.ps.clone(),
                raster: device.raster.clone(),
                device,
                dev,
                ctx,
                out,
                cb: cb.unwrap(),
                cells: None,
                layers,
                atlas,
                luts,
                history: std::collections::VecDeque::new(),
                capture: false,
                captured: None,
                lost: false,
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

    // Bench: the buffer as it's about to be presented.
    fn copy_back(&mut self, f: &Frame) -> Option<Vec<u32>> {
        let back = self.out.texture()?;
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
        crate::presentlog::mark("gpu-resize");
        self.out.release();
        unsafe {
            self.ctx.ClearState();
            self.ctx.Flush();
        }
        if !self.out.resize(w, h) {
            self.lost = true;
            return;
        }
        (self.w, self.h) = (w, h);
        crate::presentlog::mark("gpu-resized");
        self.history.clear(); // new buffers: drawn whole
    }

    fn cells_capacity(&mut self, count: usize) {
        crate::presentlog::mark("gpu-cells");
        self.cells = structured(&self.dev, count, 16).ok();
        if self.cells.is_none() {
            self.lost = true;
        }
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

    fn atlas_rows(&mut self, rows: u32) -> bool {
        let mut old = D3D11_TEXTURE2D_DESC::default();
        unsafe { self.atlas.0.GetDesc(&mut old) };
        let Ok(new) = texture(&self.dev, ATLAS, rows, DXGI_FORMAT_R8G8B8A8_UINT) else { return false };
        let keep = D3D11_BOX { left: 0, right: ATLAS, top: 0, bottom: old.Height.min(rows), front: 0, back: 1 };
        unsafe { self.ctx.CopySubresourceRegion(&new.0, 0, 0, 0, 0, &self.atlas.0, 0, Some(&keep)) };
        self.atlas = new;
        true
    }

    fn write_atlas(&mut self, x: u32, y: u32, w: u32, h: u32, rgba: &[u8]) {
        let bx = D3D11_BOX { left: x, right: x + w, top: y, bottom: y + h, front: 0, back: 1 };
        unsafe { self.ctx.UpdateSubresource(&self.atlas.0, 0, Some(&bx), rgba.as_ptr() as *const _, w * 4, 0) };
    }

    fn write_luts(&mut self, first_row: u32, rows: &[[u8; 256]]) {
        let bx = D3D11_BOX { left: 0, right: 256, top: first_row, bottom: first_row + rows.len() as u32, front: 0, back: 1 };
        unsafe { self.ctx.UpdateSubresource(&self.luts.0, 0, Some(&bx), rows.as_ptr() as *const _, 256, 0) };
    }

    fn draw(&mut self, f: &Frame, changed: Option<&[(u32, u32)]>) -> bool {
        crate::presentlog::mark("draw");
        if self.lost {
            return false;
        }
        let Some((rtv, age)) = self.out.target() else {
            // A buffer was available before drawing. The presenter failed.
            self.lost = true;
            return false;
        };
        let all = [(0, f.height)];
        // This frame's changes, plus those of the frames the buffer missed.
        let spans = match (changed, age) {
            (Some(now), Some(age)) if age >= 1 && (age as usize - 1) <= self.history.len() => {
                let missed: Option<Vec<Vec<(u32, u32)>>> = self.history.iter().rev().take(age as usize - 1).cloned().collect();
                match missed {
                    Some(past) => super::merge(now.iter().copied().chain(past.into_iter().flatten()).collect()),
                    None => all.to_vec(),
                }
            }
            _ => all.to_vec(),
        };
        self.render(&rtv, f, &spans);
        if self.capture {
            self.captured = self.copy_back(f);
        }
        if !self.out.present() {
            self.lost = true;
            return false;
        }
        self.history.push_back(changed.map(|c| c.to_vec()));
        if self.history.len() > HISTORY {
            self.history.pop_front();
        }
        true
    }

    fn capture(&mut self, on: bool) {
        self.capture = on;
    }

    fn presented(&mut self) -> Option<Vec<u32>> {
        self.captured.take()
    }

    fn ready(&mut self) -> bool {
        self.out.ready()
    }

    fn wait_handles(&self, out: &mut Vec<HANDLE>) {
        self.out.wait_handles(out);
    }

    fn lost(&mut self) -> bool {
        self.lost |= self.device.removed() || self.out.lost();
        self.lost
    }

    fn share(&self) {
        Device::offer(&self.device);
    }

    fn adapter(&mut self) -> Option<i64> {
        let a = unsafe { self.dev.cast::<IDXGIDevice>().ok()?.GetAdapter().ok()?.GetDesc().ok()? };
        // Microsoft's software adapter isn't tied to a monitor's GPU.
        (a.VendorId != 0x1414).then(|| super::luid(a.AdapterLuid))
    }

    fn lose(&mut self) {
        // D3D11 has no way to remove its device: only the app's side of it,
        // for every window on it (as when a GPU really goes).
        self.lost = true;
        self.device.gone.set(true);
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
        self.out.release();
        unsafe {
            self.ctx.ClearState();
            self.ctx.Flush();
        }
    }
}
