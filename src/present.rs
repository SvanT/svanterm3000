// Getting drawn pixels onto the window. The renderer draws rows on the CPU
// and hands them here a frame at a time: scroll a block of the window, copy
// runs of drawn lines, then finish the frame.
//
// GDI (the default): the window's own surface holds the screen. ScrollDC
// moves blocks, SetDIBitsToDevice copies lines. Fast and light, but DWM can
// pick up a frame while it's being copied (one torn line, see tear.ps1).
//
// DXGI (bench builds, SVPRESENT=dxgi or dxgi-vsync): a D3D11 flip-model
// swap chain. The screen lives in a texture (the canvas); lines are uploaded
// into it, scrolls are GPU copies, and each frame copies the canvas to the
// back buffer and presents it whole, so DWM only ever sees whole frames.
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::ScrollDC;

pub enum Target {
    Gdi(HWND),
    #[cfg(feature = "bench")]
    Dxgi(Box<dxgi::Dxgi>),
    /// Bench: the screen in memory (pixels, width), to compare renderers.
    #[cfg(feature = "bench")]
    Memory(Vec<u32>, i32),
}

/// Lines [top, top + h) of the window, w pixels wide, at `bits`.
pub struct Lines {
    pub top: i32,
    pub h: i32,
    pub bits: *const u32,
}

impl Target {
    pub fn new(hwnd: HWND) -> Target {
        #[cfg(feature = "bench")]
        if let Some(mode) = dxgi::mode().filter(|_| !hwnd.0.is_null()) {
            match dxgi::Dxgi::new(hwnd, mode) {
                Ok(d) => return Target::Dxgi(Box::new(d)),
                Err(e) => eprintln!("DXGI unavailable, using GDI: {e}"),
            }
        }
        Target::Gdi(hwnd)
    }

    pub fn resize(&mut self, w: i32, h: i32) {
        match self {
            Target::Gdi(_) => {}
            #[cfg(feature = "bench")]
            Target::Dxgi(d) => d.resize(w, h),
            #[cfg(feature = "bench")]
            Target::Memory(px, mw) => {
                px.resize((w * h).max(0) as usize, 0);
                *mw = w;
            }
        }
        let _ = (w, h);
    }

    /// Move window lines [top, bottom) by dy (negative: up), clipped to them.
    pub fn scroll(&mut self, w: i32, top: i32, bottom: i32, dy: i32) {
        match self {
            Target::Gdi(hwnd) => unsafe {
                let r = RECT { left: 0, top, right: w, bottom };
                let dc = GetDC(*hwnd);
                let _ = ScrollDC(dc, 0, dy, Some(&r), Some(&r), None, None);
                ReleaseDC(*hwnd, dc);
                let _ = GdiFlush();
            },
            #[cfg(feature = "bench")]
            Target::Dxgi(d) => d.scroll(top, bottom, dy),
            #[cfg(feature = "bench")]
            Target::Memory(px, mw) => {
                let (src_top, src_bottom) = ((top - dy).max(top), (bottom - dy).min(bottom));
                if src_top < src_bottom {
                    let mw = *mw as usize;
                    px.copy_within(src_top as usize * mw..src_bottom as usize * mw, (src_top + dy) as usize * mw);
                }
            }
        }
    }

    /// Copy drawn lines to the window, all in one batch.
    pub fn copy(&mut self, w: i32, runs: &[Lines]) {
        match self {
            Target::Gdi(hwnd) => unsafe {
                let dc = GetDC(*hwnd);
                for r in runs {
                    let bmi = BITMAPINFO {
                        bmiHeader: BITMAPINFOHEADER { biSize: 40, biWidth: w, biHeight: -r.h, biPlanes: 1, biBitCount: 32, ..Default::default() },
                        ..Default::default()
                    };
                    SetDIBitsToDevice(dc, 0, r.top, w as u32, r.h as u32, 0, 0, 0, r.h as u32, r.bits as *const _, &bmi, DIB_RGB_COLORS);
                }
                ReleaseDC(*hwnd, dc);
                let _ = GdiFlush();
            },
            #[cfg(feature = "bench")]
            Target::Dxgi(d) => d.copy(w, runs),
            #[cfg(feature = "bench")]
            Target::Memory(px, _) => {
                for r in runs {
                    let n = (r.h * w) as usize;
                    let src = unsafe { std::slice::from_raw_parts(r.bits, n) };
                    let at = (r.top * w) as usize;
                    px[at..at + n].copy_from_slice(src);
                }
            }
        }
    }

    /// The frame is complete: show it.
    pub fn finish(&mut self) {
        match self {
            Target::Gdi(_) => {}
            #[cfg(feature = "bench")]
            Target::Dxgi(d) => d.present(),
            #[cfg(feature = "bench")]
            Target::Memory(..) => {}
        }
    }

    /// Bench: wait until the GPU has done the frame's work.
    #[cfg(feature = "bench")]
    pub fn sync(&mut self) {
        if let Target::Dxgi(d) = self {
            d.sync();
        }
    }

    /// Bench: the screen as last finished, when it isn't the window's own
    /// surface (which GDI can read back).
    #[cfg(feature = "bench")]
    pub fn read(&mut self) -> Option<Vec<u32>> {
        match self {
            Target::Gdi(_) => None,
            Target::Dxgi(d) => Some(d.read()),
            Target::Memory(px, _) => Some(px.iter().map(|p| p & 0xffffff).collect()),
        }
    }
}

#[cfg(feature = "bench")]
pub mod dxgi {
    use super::Lines;
    use windows::Win32::Foundation::*;
    use windows::Win32::Graphics::Direct3D::*;
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dxgi::Common::*;
    use windows::Win32::Graphics::Dxgi::*;
    use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
    use windows::core::*;

    #[derive(Clone, Copy, PartialEq)]
    pub enum Mode {
        /// Present(0): DWM shows the newest frame at its next composition.
        Immediate,
        /// Present(1): each frame waits for a vblank first.
        Vsync,
    }

    pub fn mode() -> Option<Mode> {
        match std::env::var("SVPRESENT").ok()?.as_str() {
            "dxgi" => Some(Mode::Immediate),
            "dxgi-vsync" => Some(Mode::Vsync),
            _ => None,
        }
    }

    pub struct Dxgi {
        mode: Mode,
        dev: ID3D11Device,
        ctx: ID3D11DeviceContext,
        sc: IDXGISwapChain1,
        back: Option<ID3D11Texture2D>,
        // The screen, and room for the source of a scroll (copies within
        // one texture can't overlap).
        canvas: Option<ID3D11Texture2D>,
        scratch: Option<ID3D11Texture2D>,
        w: i32,
        h: i32,
        dirty: bool,
    }

    // The adapter that drives the window's monitor: presenting from another
    // one adds a copy between them.
    fn adapter_for(hwnd: HWND) -> Option<IDXGIAdapter1> {
        unsafe {
            let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let f: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
            let mut i = 0;
            while let Ok(a) = f.EnumAdapters1(i) {
                let mut j = 0;
                while let Ok(o) = a.EnumOutputs(j) {
                    if o.GetDesc().is_ok_and(|d| d.Monitor == mon) {
                        return Some(a);
                    }
                    j += 1;
                }
                i += 1;
            }
            None
        }
    }

    fn texture(dev: &ID3D11Device, w: i32, h: i32) -> Result<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w as u32,
            Height: h as u32,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            ..Default::default()
        };
        let mut t = None;
        unsafe { dev.CreateTexture2D(&desc, None, Some(&mut t))? };
        Ok(t.unwrap())
    }

    fn whole(w: i32, top: i32, bottom: i32) -> D3D11_BOX {
        D3D11_BOX { left: 0, top: top as u32, front: 0, right: w as u32, bottom: bottom as u32, back: 1 }
    }

    impl Dxgi {
        pub fn new(hwnd: HWND, mode: Mode) -> Result<Dxgi> {
            unsafe {
                let adapter: Option<IDXGIAdapter> = adapter_for(hwnd).map(|a| a.cast()).transpose()?;
                let driver = if adapter.is_some() { D3D_DRIVER_TYPE_UNKNOWN } else { D3D_DRIVER_TYPE_HARDWARE };
                let (mut dev, mut ctx) = (None, None);
                D3D11CreateDevice(adapter.as_ref(), driver, HMODULE::default(), D3D11_CREATE_DEVICE_SINGLETHREADED, None, D3D11_SDK_VERSION, Some(&mut dev), None, Some(&mut ctx))?;
                let (dev, ctx): (ID3D11Device, ID3D11DeviceContext) = (dev.unwrap(), ctx.unwrap());
                // At most one frame queued: a key's echo never waits behind
                // older frames.
                dev.cast::<IDXGIDevice1>()?.SetMaximumFrameLatency(1)?;
                let f: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
                let desc = DXGI_SWAP_CHAIN_DESC1 {
                    Width: 0,
                    Height: 0, // the window's size
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                    BufferCount: 2,
                    Scaling: DXGI_SCALING_NONE,
                    SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                    AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                    ..Default::default()
                };
                let sc = f.CreateSwapChainForHwnd(&dev, hwnd, &desc, None, None)?;
                // Alt+Enter belongs to the terminal, not fullscreen switching.
                f.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER)?;
                Ok(Dxgi { mode, dev, ctx, sc, back: None, canvas: None, scratch: None, w: 0, h: 0, dirty: false })
            }
        }

        pub fn resize(&mut self, w: i32, h: i32) {
            if (w, h) == (self.w, self.h) || w <= 0 || h <= 0 {
                return;
            }
            unsafe {
                self.back = None;
                self.ctx.ClearState();
                self.ctx.Flush();
                if self.sc.ResizeBuffers(0, w as u32, h as u32, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0)).is_err() {
                    return;
                }
                self.back = self.sc.GetBuffer(0).ok();
                self.canvas = texture(&self.dev, w, h).ok();
                self.scratch = texture(&self.dev, w, h).ok();
            }
            (self.w, self.h) = (w, h);
        }

        pub fn scroll(&mut self, top: i32, bottom: i32, dy: i32) {
            let (Some(canvas), Some(scratch)) = (&self.canvas, &self.scratch) else { return };
            let (src_top, src_bottom) = ((top - dy).max(top), (bottom - dy).min(bottom));
            if src_top >= src_bottom {
                return;
            }
            unsafe {
                let b = whole(self.w, src_top, src_bottom);
                self.ctx.CopySubresourceRegion(scratch, 0, 0, src_top as u32, 0, canvas, 0, Some(&b));
                self.ctx.CopySubresourceRegion(canvas, 0, 0, (src_top + dy) as u32, 0, scratch, 0, Some(&b));
            }
            self.dirty = true;
        }

        pub fn copy(&mut self, w: i32, runs: &[Lines]) {
            let Some(canvas) = &self.canvas else { return };
            for r in runs {
                let bottom = (r.top + r.h).min(self.h);
                if r.top >= bottom || w != self.w {
                    continue;
                }
                unsafe { self.ctx.UpdateSubresource(canvas, 0, Some(&whole(w, r.top, bottom)), r.bits as *const _, (w * 4) as u32, 0) };
            }
            self.dirty = true;
        }

        pub fn present(&mut self) {
            if !std::mem::take(&mut self.dirty) {
                return;
            }
            let (Some(back), Some(canvas)) = (&self.back, &self.canvas) else { return };
            unsafe {
                self.ctx.CopyResource(back, canvas);
                let sync = if self.mode == Mode::Vsync { 1 } else { 0 };
                let _ = self.sc.Present(sync, DXGI_PRESENT(0));
            }
        }

        pub fn sync(&mut self) {
            unsafe {
                let desc = D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 };
                let mut q = None;
                if self.dev.CreateQuery(&desc, Some(&mut q)).is_err() {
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

        pub fn read(&mut self) -> Vec<u32> {
            let (w, h) = (self.w, self.h);
            let Some(canvas) = &self.canvas else { return Vec::new() };
            unsafe {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: w as u32,
                    Height: h as u32,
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
                self.ctx.CopyResource(&st, canvas);
                let mut m = D3D11_MAPPED_SUBRESOURCE::default();
                self.ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m)).unwrap();
                let mut v = Vec::with_capacity((w * h) as usize);
                for y in 0..h {
                    let row = std::slice::from_raw_parts((m.pData as *const u8).add(y as usize * m.RowPitch as usize) as *const u32, w as usize);
                    v.extend_from_slice(row);
                }
                self.ctx.Unmap(&st, 0);
                v
            }
        }
    }
}
