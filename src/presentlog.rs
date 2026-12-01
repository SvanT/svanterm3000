// Bench: SVPRESENTLOG=<file> logs when frames really reach the screen, so a
// keypress probe (tools/latency/screen.ps1) can measure keypress -> screen
// instead of keypress -> compositor. One line per event, QPC ticks:
//   F <qpc>             the app handed a frame over (after Present / GDI copy)
//   P <qpc> <count>     a swap-chain present and its DXGI present count
//   S <count> <qpc>     DXGI frame statistics: that present was scanned out
//                       from the vblank at <qpc> (polled every ~0.5 ms)
//   V <qpc>             a vblank of the window's monitor
//   K <qpc> <count>     a keep-alive present (the frame again, unchanged)
//   Q <ticks per second>
pub use imp::*;

#[cfg(feature = "bench")]
mod imp {
    use std::io::Write;
    use std::sync::Mutex;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Dxgi::*;
    use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

    static LOG: Mutex<Option<std::fs::File>> = Mutex::new(None);
    static KEEP_ALIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    /// Presents until keep_alive(false) are keep-alives.
    pub fn keep_alive(on: bool) {
        KEEP_ALIVE.store(on, std::sync::atomic::Ordering::Relaxed);
    }

    fn qpc() -> i64 {
        let mut t = 0;
        unsafe {
            let _ = QueryPerformanceCounter(&mut t);
        }
        t
    }

    pub fn line(s: std::fmt::Arguments) {
        if let Some(f) = LOG.lock().unwrap().as_mut() {
            let _ = writeln!(f, "{s}");
        }
    }

    pub fn enabled() -> bool {
        LOG.lock().unwrap().is_some()
    }

    /// Opens the log if SVPRESENTLOG is set and starts logging the vblanks of
    /// the window's monitor.
    pub fn start(hwnd: HWND) {
        // Once per process: a second window logs into the same file.
        if enabled() {
            return;
        }
        let Some(path) = std::env::var_os("SVPRESENTLOG") else { return };
        let Ok(f) = std::fs::File::create(path) else { return };
        *LOG.lock().unwrap() = Some(f);
        let mut freq = 0;
        unsafe {
            let _ = QueryPerformanceFrequency(&mut freq);
        }
        line(format_args!("Q {freq}"));
        let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) }.0 as usize;
        std::thread::spawn(move || unsafe {
            let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else { return };
            let mut i = 0;
            while let Ok(a) = factory.EnumAdapters1(i) {
                let mut j = 0;
                while let Ok(o) = a.EnumOutputs(j) {
                    if o.GetDesc().is_ok_and(|d| d.Monitor.0 as usize == monitor) {
                        while o.WaitForVBlank().is_ok() {
                            line(format_args!("V {}", qpc()));
                        }
                        return;
                    }
                    j += 1;
                }
                i += 1;
            }
        });
    }

    /// M <name> <qpc>: a named step, to time a frame's parts.
    pub fn mark(name: &str) {
        if enabled() {
            line(format_args!("M {name} {}", qpc()));
        }
    }

    /// M <name> <qpc> <n>: a named step about present `n`.
    pub fn mark_n(name: &str, n: u64) {
        if enabled() {
            line(format_args!("M {name} {} {n}", qpc()));
        }
    }

    /// A frame was handed over.
    pub fn frame() {
        if enabled() {
            line(format_args!("F {}", qpc()));
        }
    }

    /// A swap chain was just presented.
    pub fn presented(sc: &IDXGISwapChain) {
        if enabled() {
            let t = qpc();
            let n = unsafe { sc.GetLastPresentCount() }.unwrap_or(0);
            present_numbered(t, n as u64);
        }
    }

    /// A present numbered `n` (DXGI's present count, Vulkan's present id) at `t`.
    pub fn present_numbered(t: i64, n: u64) {
        let tag = if KEEP_ALIVE.load(std::sync::atomic::Ordering::Relaxed) { 'K' } else { 'P' };
        line(format_args!("{tag} {t} {n}"));
    }

    /// Present `n` reached the screen at `t` (an S line, like DXGI's statistics).
    pub fn shown(n: u64, t: i64) {
        line(format_args!("S {n} {t}"));
    }

    pub fn now() -> i64 {
        qpc()
    }

    struct Sendable(IDXGISwapChain);
    unsafe impl Send for Sendable {}

    /// Stops watching (and lets go of the swap chain) when dropped: a new
    /// swap chain for the same window can only be made once it's gone.
    pub struct Watch(Option<std::sync::Arc<std::sync::atomic::AtomicBool>>);

    impl Drop for Watch {
        fn drop(&mut self) {
            if let Some(stop) = &self.0 {
                stop.store(true, std::sync::atomic::Ordering::Release);
            }
        }
    }

    /// Polls a swap chain's frame statistics while the log is open, until
    /// the returned Watch is dropped.
    pub fn watch(sc: &IDXGISwapChain) -> Watch {
        if !enabled() {
            return Watch(None);
        }
        let sc = Sendable(sc.clone());
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stopped = stop.clone();
        std::thread::spawn(move || {
            let sc = sc;
            let mut last = 0;
            while !stopped.load(std::sync::atomic::Ordering::Acquire) {
                let mut s = DXGI_FRAME_STATISTICS::default();
                if unsafe { sc.0.GetFrameStatistics(&mut s) }.is_ok() && s.PresentCount != last {
                    last = s.PresentCount;
                    line(format_args!("S {} {}", s.PresentCount, s.SyncQPCTime));
                }
                std::thread::sleep(std::time::Duration::from_micros(500));
            }
        });
        Watch(Some(stop))
    }
}

// Outside bench builds: nothing is logged.
#[cfg(not(feature = "bench"))]
mod imp {
    use windows::Win32::Graphics::Dxgi::IDXGISwapChain;
    pub fn keep_alive(_: bool) {}
    pub fn mark(_: &str) {}
    pub fn mark_n(_: &str, _: u64) {}
    pub fn enabled() -> bool {
        false
    }
    pub fn frame() {}
    pub fn presented(_: &IDXGISwapChain) {}
    pub fn present_numbered(_: i64, _: u64) {}
    pub fn shown(_: u64, _: i64) {}
    pub fn now() -> i64 {
        0
    }
    pub struct Watch;
    pub fn watch(_: &IDXGISwapChain) -> Watch {
        Watch
    }
}
