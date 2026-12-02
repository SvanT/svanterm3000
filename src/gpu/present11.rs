// Where the D3D11 backend's frames go (docs/composition-swapchain-plan.md):
// the backend draws into the buffer a presenter hands it and gives it back
// to show. A presenter also says how old that buffer's pixels are, so only
// the rows changed since then are drawn again.
//
// Comp (below): the composition swapchain API.
//
// Dxgi: a flip-sequential DXGI swap chain with two buffers (each keeps its
// pixels, and the one being drawn is two frames old), presented with
// Present1 and the changed rows as dirty rects, Present(0): the app paces
// frames itself (DXGI's vsync wait follows the primary monitor's refresh,
// 60 Hz here, even on the 240 Hz panel). The swap chain is waitable: the
// app asks ready() before drawing and postpones the draw if no buffer is
// free, instead of blocking in Present until the next vblank (measured:
// 2-7 ms, on ~0.5% of frames in a flood).
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::CompositionSwapchain::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectComposition::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Threading::{WaitForMultipleObjects, WaitForSingleObject};
use windows::core::*;

// COMPOSITIONOBJECT_ALL_ACCESS (read | write).
const COMPOSITION_ALL_ACCESS: u32 = 3;

pub(super) trait Presenter {
    /// Buffers of a new size. False if they couldn't be made.
    fn resize(&mut self, w: u32, h: u32) -> bool;
    /// The buffer to draw the next frame into, and how many frames ago it
    /// was drawn (None: its pixels can't be used; draw it whole).
    fn target(&mut self) -> Option<(ID3D11RenderTargetView, Option<u32>)>;
    /// Bench: that buffer's texture, to read the frame as it will be shown.
    fn texture(&mut self) -> Option<ID3D11Texture2D>;
    /// Show the buffer drawn since target(). `rects`: the rows that changed
    /// (never empty). `no_wait`: skip it rather than wait for a buffer.
    /// False when the device is gone.
    fn present(&mut self, rects: &mut [RECT], no_wait: bool) -> bool;
    /// A buffer is free now: a frame can be drawn and shown without waiting.
    fn ready(&mut self) -> bool;
    /// Whether the last present went straight to the screen (None: unknown).
    fn direct(&mut self, frame_ms: f64) -> Option<bool>;
    /// The presenter can't show anything any more (make it again).
    fn lost(&mut self) -> bool {
        false
    }
    /// See Backend::latency_aids.
    fn latency_aids(&self) -> bool {
        true
    }
    /// See Backend::gdi_can_return.
    fn gdi_can_return(&self) -> bool {
        false
    }
    /// Let go of the views into the buffers (before the context's state is
    /// cleared, on resize and when the backend goes away).
    fn release(&mut self);
}

pub(super) struct Dxgi {
    dev: ID3D11Device,
    sc: IDXGISwapChain1,
    rtv: Option<ID3D11RenderTargetView>,
    // Signalled when a buffer is free; ticket: one taken and not yet used.
    waitable: HANDLE,
    ticket: bool,
    // The last present's DXGI count and QPC time (see direct).
    last_present: (u32, i64),
    // Presents since the buffers were made: the first two draw them whole.
    since_resize: u32,
    // Bench: the present log's watch of the swap chain (ends when dropped).
    _watch: crate::presentlog::Watch,
}

impl Dxgi {
    pub(super) fn new(dev: &ID3D11Device, hwnd: HWND) -> Result<Dxgi> {
        unsafe {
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
            let sc = f.CreateSwapChainForHwnd(dev, hwnd, &desc, None, None)?;
            let sc2: IDXGISwapChain2 = sc.cast()?;
            sc2.SetMaximumFrameLatency(1)?;
            let waitable = sc2.GetFrameLatencyWaitableObject();
            f.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER)?;
            let watch = crate::presentlog::watch(&sc.cast()?);
            Ok(Dxgi { dev: dev.clone(), sc, rtv: None, waitable, ticket: false, last_present: (0, 0), since_resize: 0, _watch: watch })
        }
    }
}

impl Presenter for Dxgi {
    fn resize(&mut self, w: u32, h: u32) -> bool {
        unsafe {
            self.rtv = None;
            if self.sc.ResizeBuffers(0, w, h, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT).is_err() {
                return false;
            }
            if let Ok(back) = self.sc.GetBuffer::<ID3D11Texture2D>(0) {
                let mut rtv = None;
                let _ = self.dev.CreateRenderTargetView(&back, None, Some(&mut rtv));
                self.rtv = rtv;
            }
        }
        self.since_resize = 0;
        self.rtv.is_some()
    }

    fn target(&mut self) -> Option<(ID3D11RenderTargetView, Option<u32>)> {
        // D3D11 hands out the current back buffer as buffer 0: with two of
        // them, it holds the frame before last.
        Some((self.rtv.clone()?, (self.since_resize >= 2).then_some(2)))
    }

    fn texture(&mut self) -> Option<ID3D11Texture2D> {
        unsafe { self.sc.GetBuffer(0) }.ok()
    }

    fn present(&mut self, rects: &mut [RECT], no_wait: bool) -> bool {
        let mut alive = true;
        unsafe {
            let params = DXGI_PRESENT_PARAMETERS { DirtyRectsCount: rects.len() as u32, pDirtyRects: rects.as_mut_ptr(), pScrollRect: std::ptr::null_mut(), pScrollOffset: std::ptr::null_mut() };
            crate::presentlog::mark("present-call");
            // A keep-alive present that would wait is skipped (it fails
            // with DXGI_ERROR_WAS_STILL_DRAWING); the back buffer then
            // already holds this frame, which the next draw builds on.
            let flags = if no_wait { DXGI_PRESENT_DO_NOT_WAIT } else { DXGI_PRESENT(0) };
            // Callers that didn't ask ready() (the bench, a full redraw)
            // wait here for the buffer.
            if !self.ticket {
                let _ = WaitForSingleObject(self.waitable, 1000);
            }
            // A skipped keep-alive keeps its ticket.
            match self.sc.Present1(0, flags, &params).ok() {
                Ok(()) => {
                    self.ticket = false;
                    self.since_resize = self.since_resize.saturating_add(1);
                }
                Err(e) if e.code() == DXGI_ERROR_DEVICE_REMOVED || e.code() == DXGI_ERROR_DEVICE_RESET => alive = false,
                Err(_) => {}
            }
            crate::presentlog::mark("present-done");
            crate::presentlog::presented(&self.sc.cast().unwrap());
            self.last_present = (self.sc.GetLastPresentCount().unwrap_or(0), super::qpc());
        }
        alive
    }

    fn ready(&mut self) -> bool {
        if !self.ticket {
            self.ticket = unsafe { WaitForSingleObject(self.waitable, 0) } == WAIT_OBJECT_0;
        }
        self.ticket
    }

    fn direct(&mut self, frame_ms: f64) -> Option<bool> {
        super::dxgi_direct(&self.sc.cast().ok()?, self.last_present, frame_ms)
    }

    fn release(&mut self) {
        self.rtv = None;
    }
}

// Comp: the composition swapchain API (presentation.h). Our own buffers,
// shown through a DirectComposition visual on the window; Windows keeps a
// maximized window on the direct path after it was covered or idle, which
// a DXGI swap chain doesn't (docs/composition-swapchain-plan.md). The D3D11
// device should be made without driver threads (see d3d11.rs).
pub(super) struct Comp {
    dev: ID3D11Device,
    ctx: ID3D11DeviceContext,
    mgr: IPresentationManager,
    surf: IPresentationSurface,
    // The visual on the window, kept while the presenter lives.
    dcomp: Option<(IDCompositionDevice, IDCompositionTarget, IDCompositionVisual)>,
    // The composition surface's handle (closed when dropped).
    handle: HANDLE,
    bufs: Vec<CompBuf>,
    // The buffer target() handed out, to present next.
    current: Option<usize>,
    // Frames presented (the next frame is frames + 1).
    frames: u64,
    lost_event: HANDLE,
    // The newest present Windows reported on: shown directly or composed.
    last_seen: Option<(u64, bool)>,
}

struct CompBuf {
    tex: ID3D11Texture2D,
    rtv: ID3D11RenderTargetView,
    buf: IPresentationBuffer,
    // Signalled while the buffer is free (ours to close).
    available: HANDLE,
    // The frame it holds (None: never drawn).
    frame: Option<u64>,
}

impl Drop for CompBuf {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.available);
        }
    }
}

// Buffers per window: one shown, one queued, one to draw into. Bench:
// SVCOMPBUFS=<n> for another count.
fn comp_buffers() -> usize {
    #[cfg(feature = "bench")]
    if let Some(n) = std::env::var("SVCOMPBUFS").ok().and_then(|v| v.parse::<usize>().ok()) {
        return n.clamp(2, 8);
    }
    3
}

impl Comp {
    /// None when the system can't show it directly (no WDDM 3.0, an older
    /// Windows): then a DXGI swap chain does as well.
    pub(super) fn new(dev: &ID3D11Device, hwnd: HWND) -> Option<Comp> {
        unsafe {
            let mut ptr = std::ptr::null_mut();
            CreatePresentationFactory(dev, &IPresentationFactory::IID, &mut ptr).ok()?;
            let factory = IPresentationFactory::from_raw(ptr);
            if factory.IsPresentationSupportedWithIndependentFlip() == 0 {
                return None;
            }
            let mgr = factory.CreatePresentationManager().ok()?;
            let handle = DCompositionCreateSurfaceHandle(COMPOSITION_ALL_ACCESS, None).ok()?;
            let surf = mgr.CreatePresentationSurface(handle);
            let dcomp = (|| -> Result<_> {
                let dc: IDCompositionDevice = DCompositionCreateDevice(&dev.cast::<IDXGIDevice>()?)?;
                let target = dc.CreateTargetForHwnd(hwnd, true)?;
                let visual = dc.CreateVisual()?;
                visual.SetContent(&dc.CreateSurfaceFromHandle(handle)?)?;
                target.SetRoot(&visual)?;
                dc.Commit()?;
                Ok((dc, target, visual))
            })();
            let (surf, dcomp) = match (surf, dcomp) {
                (Ok(s), Ok(d)) => (s, d),
                _ => {
                    let _ = CloseHandle(handle);
                    return None;
                }
            };
            surf.SetAlphaMode(DXGI_ALPHA_MODE_IGNORE).ok()?;
            surf.SetColorSpace(DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709).ok()?;
            mgr.EnablePresentStatisticsKind(PresentStatisticsKind_IndependentFlipFrame, 1).ok()?;
            mgr.EnablePresentStatisticsKind(PresentStatisticsKind_CompositionFrame, 1).ok()?;
            mgr.EnablePresentStatisticsKind(PresentStatisticsKind_PresentStatus, 1).ok()?;
            let lost_event = mgr.GetLostEvent().ok()?;
            let ctx = dev.GetImmediateContext().ok()?;
            Some(Comp { dev: dev.clone(), ctx, mgr, surf, dcomp: Some(dcomp), handle, bufs: Vec::new(), current: None, frames: 0, lost_event, last_seen: None })
        }
    }

    fn make_buffer(&self, w: u32, h: u32) -> Result<CompBuf> {
        unsafe {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                // Displayable: without it Windows only ever composes it.
                MiscFlags: (D3D11_RESOURCE_MISC_SHARED.0 | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0 | D3D11_RESOURCE_MISC_SHARED_DISPLAYABLE.0) as u32,
            };
            let mut tex = None;
            self.dev.CreateTexture2D(&desc, None, Some(&mut tex))?;
            let tex = tex.unwrap();
            let mut rtv = None;
            self.dev.CreateRenderTargetView(&tex, None, Some(&mut rtv))?;
            let buf = self.mgr.AddBufferFromResource(&tex)?;
            let available = buf.GetAvailableEvent()?;
            Ok(CompBuf { tex, rtv: rtv.unwrap(), buf, available, frame: None })
        }
    }

    fn available(&self, i: usize) -> bool {
        unsafe { self.bufs[i].buf.IsAvailable() }.is_ok_and(|a| a != 0)
    }

    // The free buffer to draw next: the one drawn most recently (fewest
    // rows to bring up to date).
    fn free(&self) -> Option<usize> {
        (0..self.bufs.len()).filter(|&i| self.available(i)).max_by_key(|&i| self.bufs[i].frame.map_or(0, |f| f + 1))
    }

    // What Windows reported about the presents so far: S lines for the
    // present log, and whether the newest one was shown directly.
    fn statistics(&mut self) {
        unsafe {
            while let Ok(st) = self.mgr.GetNextPresentStatistics() {
                let id = st.GetPresentId();
                let kind = st.GetKind();
                if kind == PresentStatisticsKind_IndependentFlipFrame {
                    if let Ok(s) = st.cast::<IIndependentFlipFramePresentStatistics>() {
                        // In QPC ticks (measured), like the present log.
                        crate::presentlog::shown(id, s.GetDisplayedTime().value as i64);
                    }
                    if self.last_seen.is_none_or(|(n, _)| id >= n) {
                        self.last_seen = Some((id, true));
                    }
                } else if kind == PresentStatisticsKind_CompositionFrame {
                    crate::presentlog::mark_n("composed", id);
                    if self.last_seen.is_none_or(|(n, _)| id > n) {
                        self.last_seen = Some((id, false));
                    }
                } else if kind == PresentStatisticsKind_PresentStatus {
                    if let Ok(s) = st.cast::<IPresentStatusPresentStatistics>() {
                        crate::presentlog::mark_n(&format!("status{}", s.GetPresentStatus().0), id);
                    }
                }
            }
        }
    }
}

impl Presenter for Comp {
    fn resize(&mut self, w: u32, h: u32) -> bool {
        self.bufs.clear();
        self.current = None;
        for _ in 0..comp_buffers() {
            match self.make_buffer(w, h) {
                Ok(b) => self.bufs.push(b),
                Err(_) => {
                    self.bufs.clear();
                    return false;
                }
            }
        }
        unsafe { self.surf.SetSourceRect(&RECT { left: 0, top: 0, right: w as i32, bottom: h as i32 }) }.is_ok()
    }

    fn target(&mut self) -> Option<(ID3D11RenderTargetView, Option<u32>)> {
        if self.bufs.is_empty() {
            return None;
        }
        // Callers that didn't ask ready() (the bench, a full redraw) wait
        // here for a buffer, as in Present with a swap chain.
        let mut i = self.free();
        if i.is_none() {
            let events: Vec<HANDLE> = self.bufs.iter().map(|b| b.available).collect();
            unsafe { WaitForMultipleObjects(&events, false, 1000) };
            i = self.free();
        }
        let i = i?;
        self.current = Some(i);
        let age = self.bufs[i].frame.map(|f| (self.frames + 1 - f) as u32);
        Some((self.bufs[i].rtv.clone(), age))
    }

    fn texture(&mut self) -> Option<ID3D11Texture2D> {
        Some(self.bufs[self.current?].tex.clone())
    }

    fn present(&mut self, _rects: &mut [RECT], _no_wait: bool) -> bool {
        let Some(i) = self.current.take() else { return true };
        crate::presentlog::mark("present-call");
        let ok = unsafe {
            // The buffer can't be shown while it's still bound as the render
            // target; and a present is shown once the GPU work before it is
            // done, which (unlike a swap chain's Present) this doesn't send to
            // the GPU itself.
            self.ctx.OMSetRenderTargets(None, None);
            self.ctx.Flush();
            let id = self.mgr.GetNextPresentId();
            // Present submits the frame to the driver right here (~0.5 ms;
            // a DXGI swap chain leaves that to a driver thread): measured,
            // the frame still reaches the screen sooner than through DXGI.
            let r = self.surf.SetBuffer(&self.bufs[i].buf).and_then(|_| self.mgr.Present());
            if r.is_ok() {
                crate::presentlog::present_numbered(crate::presentlog::now(), id);
            }
            r
        };
        crate::presentlog::mark("present-done");
        self.frames += 1;
        self.bufs[i].frame = Some(self.frames);
        self.statistics();
        // A lost presentation manager is made again, like a lost device.
        ok.is_ok() && !self.lost()
    }

    fn ready(&mut self) -> bool {
        self.statistics();
        let free = self.free().is_some();
        if !free && crate::presentlog::enabled() {
            let state: Vec<String> = self.bufs.iter().enumerate().map(|(i, b)| format!("{i}:{:?}/{:?}", unsafe { b.buf.IsAvailable() }.ok(), b.frame)).collect();
            crate::presentlog::mark(&format!("no-free-buffer[{}]", state.join(",")));
        }
        free
    }

    fn direct(&mut self, _frame_ms: f64) -> Option<bool> {
        self.statistics();
        self.last_seen.map(|(_, d)| d)
    }

    fn lost(&mut self) -> bool {
        unsafe { WaitForSingleObject(self.lost_event, 0) == WAIT_OBJECT_0 }
    }

    fn latency_aids(&self) -> bool {
        false
    }

    fn gdi_can_return(&self) -> bool {
        true
    }

    fn release(&mut self) {
        self.current = None;
        self.bufs.clear();
    }
}

impl Drop for Comp {
    fn drop(&mut self) {
        // Bench: the last presents' reports into the present log (they're
        // otherwise read at the next present, which won't come).
        if crate::presentlog::enabled() {
            self.statistics();
        }
        // Take the visual off the window: GDI can draw it again.
        if let Some((dc, target, _)) = self.dcomp.take() {
            unsafe {
                let _ = target.SetRoot(None);
                // Wait until the window has really lost the visual: released
                // right after the commit it stayed on (GDI's frames didn't show).
                if dc.Commit().is_ok() {
                    let _ = dc.WaitForCommitCompletion();
                }
            }
        }
        unsafe {
            let _ = CloseHandle(self.lost_event);
            let _ = CloseHandle(self.handle);
        }
    }
}
