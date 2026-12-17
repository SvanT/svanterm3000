// Getting drawn pixels onto the window. The renderer draws rows on the CPU
// and hands them here a frame at a time: scroll a block of the window, copy
// runs of drawn lines, then finish the frame.
//
// GDI (the default): the window's own surface holds the screen. ScrollDC
// moves blocks, SetDIBitsToDevice copies lines. Fast and light, but DWM can
// pick up a frame while it's being copied (one torn line, see tear.ps1).
//
// (The GPU renderer, src/gpu, draws without these.)
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::ScrollDC;

pub enum Target {
    Gdi(HWND),
    /// Bench: the screen in memory (pixels, width), to compare renderers.
    #[cfg(any(test, feature = "bench"))]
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
        Target::Gdi(hwnd)
    }

    pub fn resize(&mut self, w: i32, h: i32) {
        match self {
            Target::Gdi(_) => {}
            #[cfg(any(test, feature = "bench"))]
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
                let dc = GetDC(Some(*hwnd));
                let _ = ScrollDC(dc, 0, dy, Some(&r), Some(&r), None, None);
                ReleaseDC(Some(*hwnd), dc);
                let _ = GdiFlush();
            },
            #[cfg(any(test, feature = "bench"))]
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
                let dc = GetDC(Some(*hwnd));
                for r in runs {
                    let bmi = BITMAPINFO {
                        bmiHeader: BITMAPINFOHEADER { biSize: 40, biWidth: w, biHeight: -r.h, biPlanes: 1, biBitCount: 32, ..Default::default() },
                        ..Default::default()
                    };
                    SetDIBitsToDevice(dc, 0, r.top, w as u32, r.h as u32, 0, 0, 0, r.h as u32, r.bits as *const _, &bmi, DIB_RGB_COLORS);
                }
                ReleaseDC(Some(*hwnd), dc);
                let _ = GdiFlush();
            },
            #[cfg(any(test, feature = "bench"))]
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
            #[cfg(any(test, feature = "bench"))]
            Target::Memory(..) => {}
        }
    }

    /// Bench: wait until the GPU has done the frame's work.
    #[cfg(feature = "bench")]
    pub fn sync(&mut self) {
    }

    /// Bench: the screen as last finished, when it isn't the window's own
    /// surface (which GDI can read back).
    #[cfg(any(test, feature = "bench"))]
    pub fn read(&mut self) -> Option<Vec<u32>> {
        match self {
            Target::Gdi(_) => None,
            Target::Memory(px, _) => Some(px.iter().map(|p| p & 0xffffff).collect()),
        }
    }
}
