// Where the D3D11 backend's frames go: the composition swapchain API
// (presentation.h; docs/composition-swapchain-plan.md). The backend draws
// into the buffer the presenter hands it and gives it back to show. The
// presenter also says how old that buffer's pixels are, so only the rows
// changed since then are drawn again.
//
// The only presenter since 2026-12-06. A DXGI swap chain (with keep-alive
// presents and promotion bursts to stay on the direct path, and the default
// 2026-12-05 for G-SYNC) was removed then: see git history and
// docs/240hz-vrr-notes.md.
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::CompositionSwapchain::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectComposition::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::Threading::WaitForSingleObject;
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
    /// Show the buffer drawn since target(). False when it can't be shown
    /// any more (make the presenter again).
    fn present(&mut self) -> bool;
    /// A buffer is free now: a frame can be drawn and shown without waiting.
    fn ready(&mut self) -> bool;
    fn wait_handles(&self, out: &mut Vec<HANDLE>);
    /// The presenter can't show anything any more (make it again).
    fn lost(&mut self) -> bool;
    /// Let go of the views into the buffers (before the context's state is
    /// cleared, on resize and when the backend goes away).
    fn release(&mut self);
}

// Comp: our own buffers, shown through a DirectComposition visual on the
// window. Windows keeps the window on the direct path (independent flip)
// after it was covered or idle, with no presents to keep it there
// (docs/composition-swapchain-plan.md). The D3D11 device is made without
// driver threads (see d3d11.rs).
pub(super) struct Comp {
    dev: ID3D11Device,
    ctx: ID3D11DeviceContext,
    mgr: IPresentationManager,
    surf: IPresentationSurface,
    // The visual on the window, kept while the presenter lives.
    dcomp: Option<(IDCompositionDevice, IDCompositionTarget, IDCompositionVisual)>,
    // The composition surface's handle (closed when dropped).
    _handle: Owned<HANDLE>,
    bufs: Vec<CompBuf>,
    size: (u32, u32),
    // The buffer target() handed out, to present next.
    current: Option<usize>,
    // Frames presented (the next frame is frames + 1).
    frames: u64,
    lost_event: Owned<HANDLE>,
}

struct CompBuf {
    tex: ID3D11Texture2D,
    rtv: ID3D11RenderTargetView,
    buf: IPresentationBuffer,
    // Signalled while the buffer is free (ours to close).
    available: Owned<HANDLE>,
    // The frame it holds (None: never drawn).
    frame: Option<u64>,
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
    /// Windows): then GDI draws the window.
    pub(super) fn new(dev: &ID3D11Device, hwnd: HWND) -> Option<Comp> {
        unsafe {
            let factory: IPresentationFactory = CreatePresentationFactory(dev).ok()?;
            if factory.IsPresentationSupportedWithIndependentFlip() == 0 {
                return None;
            }
            let mgr = factory.CreatePresentationManager().ok()?;
            let handle = Owned::new(DCompositionCreateSurfaceHandle(COMPOSITION_ALL_ACCESS, None).ok()?);
            let surf = mgr.CreatePresentationSurface(*handle).ok()?;
            surf.SetAlphaMode(DXGI_ALPHA_MODE_IGNORE).ok()?;
            surf.SetColorSpace(DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709).ok()?;
            // Only the bench log consumes these reports. Buffer availability
            // and device loss have their own signals.
            if crate::presentlog::enabled() {
                mgr.EnablePresentStatisticsKind(PresentStatisticsKind_IndependentFlipFrame, 1).ok()?;
                mgr.EnablePresentStatisticsKind(PresentStatisticsKind_CompositionFrame, 1).ok()?;
                mgr.EnablePresentStatisticsKind(PresentStatisticsKind_PresentStatus, 1).ok()?;
            }
            let lost_event = Owned::new(mgr.GetLostEvent().ok()?);
            let ctx = dev.GetImmediateContext().ok()?;
            // Attach the visual only after all other setup has succeeded.
            let dc: IDCompositionDevice = DCompositionCreateDevice(&dev.cast::<IDXGIDevice>().ok()?).ok()?;
            let target = dc.CreateTargetForHwnd(hwnd, true).ok()?;
            let visual = dc.CreateVisual().ok()?;
            visual.SetContent(&dc.CreateSurfaceFromHandle(*handle).ok()?).ok()?;
            target.SetRoot(&visual).ok()?;
            dc.Commit().ok()?;
            let dcomp = (dc, target, visual);
            Some(Comp { dev: dev.clone(), ctx, mgr, surf, dcomp: Some(dcomp), _handle: handle, bufs: Vec::new(), size: (0, 0), current: None, frames: 0, lost_event })
        }
    }

    fn make_buffer(&self, w: u32, h: u32) -> Result<CompBuf> {
        crate::presentlog::mark("gpu-buffer");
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
            let available = Owned::new(buf.GetAvailableEvent()?);
            Ok(CompBuf { tex, rtv: rtv.unwrap(), buf, available, frame: None })
        }
    }

    fn available(&self, i: usize) -> bool {
        unsafe { self.bufs[i].buf.IsAvailable() }.is_ok_and(|a| a != 0)
    }

    // The free buffer to draw next: the one drawn most recently (fewest
    // rows to bring up to date).
    fn free(&mut self) -> Option<usize> {
        let n = self.bufs.len();
        let free = (0..n).filter(|&i| self.available(i)).max_by_key(|&i| self.bufs[i].frame);
        // Most intermediate sizes during a drag are presented only once.
        // Add another buffer only when Windows still holds all of ours.
        if free.is_none() && n > 0 && n < comp_buffers() {
            let Ok(buf) = self.make_buffer(self.size.0, self.size.1) else {
                // Windows may keep the only buffer on screen indefinitely.
                // Let the renderer recover instead of polling a busy buffer.
                self.bufs.clear();
                return None;
            };
            self.bufs.push(buf);
            return Some(n);
        }
        free
    }

    // What Windows reported about the presents so far: S lines and marks
    // for the present log.
    fn statistics(&mut self) {
        if !crate::presentlog::enabled() {
            return;
        }
        unsafe {
            while let Ok(st) = self.mgr.GetNextPresentStatistics() {
                let id = st.GetPresentId();
                let kind = st.GetKind();
                if kind == PresentStatisticsKind_IndependentFlipFrame {
                    if let Ok(s) = st.cast::<IIndependentFlipFramePresentStatistics>() {
                        // In QPC ticks (measured), like the present log.
                        crate::presentlog::shown(id, s.GetDisplayedTime().value as i64);
                    }
                } else if kind == PresentStatisticsKind_CompositionFrame {
                    crate::presentlog::mark_n("composed", id);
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
        self.size = (w, h);
        let Ok(first) = self.make_buffer(w, h) else { return false };
        self.bufs.push(first);
        unsafe { self.surf.SetSourceRect(&RECT { left: 0, top: 0, right: w as i32, bottom: h as i32 }) }.is_ok()
    }

    fn target(&mut self) -> Option<(ID3D11RenderTargetView, Option<u32>)> {
        // Only the synchronous renderer benchmarks bypass ready().
        let i = self.free();
        #[cfg(feature = "bench")]
        let i = if i.is_none() && !self.bufs.is_empty() {
            let mut events = Vec::new();
            self.wait_handles(&mut events);
            unsafe { windows::Win32::System::Threading::WaitForMultipleObjects(&events, false, 1000) };
            if self.lost() {
                return None;
            }
            self.free()
        } else { i };
        let i = i?;
        self.current = Some(i);
        let age = self.bufs[i].frame.map(|f| (self.frames + 1 - f) as u32);
        Some((self.bufs[i].rtv.clone(), age))
    }

    fn texture(&mut self) -> Option<ID3D11Texture2D> {
        Some(self.bufs[self.current?].tex.clone())
    }

    fn present(&mut self) -> bool {
        let Some(i) = self.current.take() else { return true };
        crate::presentlog::mark("present-call");
        let ok = unsafe {
            // The buffer can't be shown while it's still bound as the render
            // target; and a present is shown once the GPU work before it is
            // done, which this doesn't send to the GPU itself.
            self.ctx.OMSetRenderTargets(None, None);
            self.ctx.Flush();
            let id = crate::presentlog::enabled().then(|| self.mgr.GetNextPresentId());
            #[cfg(feature = "bench")]
            if let target @ 1.. = crate::presentlog::TARGET_TIME.get() {
                let _ = self.mgr.SetTargetTime(SystemInterruptTime { value: target });
            }
            // Present submits the frame to the driver right here (~0.5 ms).
            let r = self.surf.SetBuffer(&self.bufs[i].buf).and_then(|_| self.mgr.Present());
            if let Some(id) = id && r.is_ok() {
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

    fn wait_handles(&self, out: &mut Vec<HANDLE>) {
        out.push(*self.lost_event);
        out.extend(self.bufs.iter().map(|b| *b.available));
    }

    fn lost(&mut self) -> bool {
        self.bufs.is_empty() || unsafe { WaitForSingleObject(*self.lost_event, 0) == WAIT_OBJECT_0 }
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
        self.statistics();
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
    }
}
