// Where the D3D11 backend's frames go (docs/composition-swapchain-plan.md):
// the backend draws into the buffer a presenter hands it and gives it back
// to show. A presenter also says how old that buffer's pixels are, so only
// the rows changed since then are drawn again.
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
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::*;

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
                let _ = windows::Win32::System::Threading::WaitForSingleObject(self.waitable, 1000);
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
            self.ticket = unsafe { windows::Win32::System::Threading::WaitForSingleObject(self.waitable, 0) } == WAIT_OBJECT_0;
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
