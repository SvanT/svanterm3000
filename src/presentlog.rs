// Bench: SVPRESENTLOG=<file> logs when frames really reach the screen, so a
// keypress probe (tools/latency/screen.ps1) can measure keypress -> screen
// instead of keypress -> compositor. One line per event, QPC ticks:
//   F <qpc>             the app handed a frame over (after Present / GDI copy)
//   P <qpc> <id>        a composition swapchain present and its present id
//   S <id> <qpc>        that present was shown directly (independent flip)
//                       from the vblank at <qpc>, as Windows reported it
//   V <qpc>             a vblank of the window's monitor
//   M <name> <qpc> [n]  a named step (see mark)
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

    // The pacing test can queue a frame for a future display time.
    thread_local! { pub static TARGET_TIME: std::cell::Cell<u64> = const { std::cell::Cell::new(0) }; }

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

    /// SSH can start before there's a window to monitor.
    pub fn open() {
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
    }

    pub fn start(hwnd: HWND) {
        static START: std::sync::Once = std::sync::Once::new();
        START.call_once(|| {
            open();
            if enabled() {
                vblanks(hwnd);
            }
        });
    }

    fn vblanks(hwnd: HWND) {
        let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) }.0 as usize;
        std::thread::spawn(move || unsafe {
            let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else { return };
            let mut i = 0;
            while let Ok(a) = factory.EnumAdapters1(i) {
                let mut j = 0;
                while let Ok(o) = a.EnumOutputs(j) {
                    if o.GetDesc().is_ok_and(|d| d.Monitor.0 as usize == monitor) {
                        // On an inactive output DXGI can report success in
                        // microseconds. Don't spin or log those as refreshes.
                        loop {
                            let start = std::time::Instant::now();
                            if o.WaitForVBlank().is_err() { return; }
                            if start.elapsed().as_micros() < 500 {
                                std::thread::sleep(std::time::Duration::from_millis(10));
                            } else {
                                line(format_args!("V {}", qpc()));
                            }
                        }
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

    /// A present numbered `n` (the composition swapchain's present id) at `t`.
    pub fn present_numbered(t: i64, n: u64) {
        line(format_args!("P {t} {n}"));
    }

    /// Present `n` reached the screen at `t` (an S line).
    pub fn shown(n: u64, t: i64) {
        line(format_args!("S {n} {t}"));
    }

    pub fn now() -> i64 {
        qpc()
    }
}

// Outside bench builds: nothing is logged.
#[cfg(not(feature = "bench"))]
mod imp {
    pub fn mark(_: &str) {}
    pub fn mark_n(_: &str, _: u64) {}
    pub fn enabled() -> bool {
        false
    }
    pub fn frame() {}
    pub fn present_numbered(_: i64, _: u64) {}
    pub fn shown(_: u64, _: i64) {}
    pub fn now() -> i64 {
        0
    }
}
