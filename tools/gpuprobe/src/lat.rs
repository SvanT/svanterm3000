// gpuprobe lat <variant> <monitor> [samples]: how long a change takes from
// being drawn to being in a compositor frame, for one way of showing it.
// No keyboard and no network: the probe waits for the monitor's vblank,
// waits a set delay (swept across the frame), changes a block of the window
// and reads the screen with GDI until the new color is there, which happens
// when DWM composes a frame with it. The delay at which the latency jumps a
// whole frame is the last moment an update still makes the next
// composition. Comparing that deadline between variants shows what each
// way of presenting costs.
//   variant: gdi | d3d11 | dcomp, plus options joined with '-':
//     seq   flip-sequential swap chain, Present1 with a dirty rect (the
//           terminal's GPU path) instead of flip-discard and Present
//     prio  IDXGIDevice::SetGPUThreadPriority(7)
//     tear  ALLOW_TEARING swap chain and Present flag
//     fs    a borderless window covering the whole monitor
//     redir keep the window's GDI redirection bitmap (no
//           WS_EX_NOREDIRECTIONBITMAP), as a window that may fall back to GDI
//     warmN a second thread keeps the GPU busy with a tiny job every N µs
//           (0: back to back), to see what an idle GPU costs
//     idleN N ms without presents before each sample (like a terminal at rest)
//     burstK K unchanged presents, one per vblank, before each sample
//     prepN re-present the unchanged frame N µs before each sample
//     kickN one tiny GPU job N µs before each draw (instead of syncing the
//           draw to vblank): how long one job keeps the GPU awake
use super::*;
use windows::Win32::Graphics::DirectComposition::*;
use windows::Win32::System::Performance::*;

const GRAYS: [u32; 2] = [0x20, 0x40];
const BLOCK: i32 = 64;

pub(crate) fn qpc() -> i64 {
    let mut t = 0;
    unsafe {
        let _ = QueryPerformanceCounter(&mut t);
    }
    t
}

fn qpc_ms(t: i64) -> f64 {
    let mut f = 0;
    unsafe {
        let _ = QueryPerformanceFrequency(&mut f);
    }
    t as f64 * 1000.0 / f as f64
}

// gpuprobe scantrace <monitor> <seconds> <file>: the monitor's scanline
// (D3DKMTGetScanLine) polled for that long, written as tearscan's .scan
// trace ("<qpc> <scanline> <in vblank>" per line), to join with another
// program's QPC-stamped log (tools/latency/vrrtype.ps1).
pub fn scantrace(monitor: &str, seconds: f64, path: &str) {
    use windows::Wdk::Graphics::Direct3D::*;
    unsafe {
        let (_, output) = output_for(monitor);
        let od = output.GetDesc().unwrap();
        let mut open = D3DKMT_OPENADAPTERFROMGDIDISPLAYNAME { DeviceName: od.DeviceName, ..Default::default() };
        assert!(D3DKMTOpenAdapterFromGdiDisplayName(&mut open).is_ok(), "D3DKMTOpenAdapterFromGdiDisplayName");
        let mut f = 0;
        let _ = QueryPerformanceFrequency(&mut f);
        let end = qpc() + (seconds * f as f64) as i64;
        let mut v: Vec<(i64, u32, u8)> = Vec::with_capacity(4_000_000);
        while qpc() < end {
            let mut s = D3DKMT_GETSCANLINE { hAdapter: open.hAdapter, VidPnSourceId: open.VidPnSourceId, ..Default::default() };
            let t0 = qpc();
            let _ = D3DKMTGetScanLine(&mut s);
            let t1 = qpc();
            // Keep blanking changes (exact to a poll, ~15 us) and otherwise a
            // reading every 0.25 ms, to bound the file over minutes.
            let t = (t0 + t1) / 2;
            if v.last().is_none_or(|&(lt, _, b)| b != s.InVerticalBlank.0 || (t - lt) as f64 > f as f64 / 4000.0) {
                v.push(((t0 + t1) / 2, s.ScanLine, s.InVerticalBlank.0));
            }
        }
        use std::io::Write;
        let mut w = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
        for (t, l, b) in &v {
            writeln!(w, "{t} {l} {b}").unwrap();
        }
        println!("{} readings over {seconds} s -> {path}", v.len());
    }
}

// The whole monitor and its work area.
pub(crate) fn monitor_rects(name: &str) -> (RECT, RECT) {
    unsafe extern "system" fn each(m: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
        unsafe {
            let (name, out) = &mut *(data.0 as *mut (&str, Option<(RECT, RECT)>));
            let mut info = MONITORINFOEXW::default();
            info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
            if GetMonitorInfoW(m, &mut info.monitorInfo as *mut MONITORINFO).as_bool() {
                let dev = String::from_utf16_lossy(&info.szDevice);
                if dev.trim_end_matches(char::from(0)).ends_with(*name) {
                    *out = Some((info.monitorInfo.rcMonitor, info.monitorInfo.rcWork));
                    return BOOL(0);
                }
            }
            BOOL(1)
        }
    }
    let mut data: (&str, Option<(RECT, RECT)>) = (name, None);
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(each), LPARAM(&mut data as *mut _ as isize));
    }
    data.1.expect("no such monitor")
}

// The DXGI output (and its adapter) showing a monitor.
// gpuprobe vblank <monitor> [count]: the vblank period WaitForVBlank sees,
// and the refresh rate of the monitor's current mode.
pub fn vblank(monitor: &str, count: usize) {
    unsafe {
        let (_, output) = output_for(monitor);
        let name = output.GetDesc().unwrap().DeviceName;
        let mut mode = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
        let _ = EnumDisplaySettingsW(PCWSTR(name.as_ptr()), ENUM_CURRENT_SETTINGS, &mut mode);
        let _ = output.WaitForVBlank();
        let mut last = qpc();
        let mut gaps = Vec::with_capacity(count);
        for _ in 0..count {
            let _ = output.WaitForVBlank();
            let t = qpc();
            gaps.push(qpc_ms(t - last));
            last = t;
        }
        let mean = gaps.iter().sum::<f64>() / gaps.len() as f64;
        gaps.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let p = |q: f64| gaps[((gaps.len() - 1) as f64 * q) as usize];
        println!("{monitor}: mode {}x{} at {} Hz; vblank period mean {mean:.3} ms ({:.1} Hz), min {:.3} p50 {:.3} max {:.3}", mode.dmPelsWidth, mode.dmPelsHeight, mode.dmDisplayFrequency, 1000.0 / mean, p(0.0), p(0.5), p(1.0));
    }
}

pub(crate) fn output_for(name: &str) -> (IDXGIAdapter1, IDXGIOutput) {
    unsafe {
        let f: IDXGIFactory1 = CreateDXGIFactory1().unwrap();
        let mut i = 0;
        while let Ok(a) = f.EnumAdapters1(i) {
            let mut j = 0;
            while let Ok(o) = a.EnumOutputs(j) {
                let d = o.GetDesc().unwrap();
                if String::from_utf16_lossy(&d.DeviceName).trim_end_matches(char::from(0)).ends_with(name) {
                    return (a, o);
                }
                j += 1;
            }
            i += 1;
        }
    }
    panic!("no output for {name}")
}

// gpuprobe formats <monitor>: which formats and color spaces the monitor's
// output says it can scan out from an overlay plane.
pub fn formats(monitor: &str) {
    unsafe {
        let (adapter, output) = output_for(monitor);
        let mut dev = None;
        D3D11CreateDevice(&adapter, D3D_DRIVER_TYPE_UNKNOWN, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut dev), None, None).unwrap();
        let dev: ID3D11Device = dev.unwrap();
        let o2: IDXGIOutput2 = output.cast().unwrap();
        let o4: IDXGIOutput4 = output.cast().unwrap();
        let o6: IDXGIOutput6 = output.cast().unwrap();
        println!("{monitor}: SupportsOverlays {}, hardware composition flags {:?} (1 fullscreen, 2 windowed, 4 cursor stretched)", o2.SupportsOverlays().as_bool(), o6.CheckHardwareCompositionSupport());
        println!("  overlay support flags: 1 direct, 2 scaling");
        for (name, f) in [
            ("B8G8R8A8_UNORM", DXGI_FORMAT_B8G8R8A8_UNORM),
            ("B8G8R8A8_UNORM_SRGB", DXGI_FORMAT_B8G8R8A8_UNORM_SRGB),
            ("R8G8B8A8_UNORM", DXGI_FORMAT_R8G8B8A8_UNORM),
            ("R10G10B10A2_UNORM", DXGI_FORMAT_R10G10B10A2_UNORM),
            ("R16G16B16A16_FLOAT", DXGI_FORMAT_R16G16B16A16_FLOAT),
            ("NV12", DXGI_FORMAT_NV12),
            ("YUY2", DXGI_FORMAT_YUY2),
            ("AYUV", DXGI_FORMAT_AYUV),
        ] {
            let flags = o4.CheckOverlaySupport(f, &dev);
            let cs = o4.CheckOverlayColorSpaceSupport(f, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, &dev);
            println!("  {name:<20} {flags:?}  sRGB color space {cs:?}");
        }
    }
}

struct Grab {
    screen: HDC,
    mem: HDC,
    x: i32,
    y: i32,
}

impl Grab {
    unsafe fn new(hwnd: HWND) -> Self {
        unsafe {
            let screen = GetDC(None);
            let mem = CreateCompatibleDC(screen);
            let bmp = CreateCompatibleBitmap(screen, 1, 1);
            SelectObject(mem, bmp);
            let mut p = POINT { x: BLOCK / 2, y: BLOCK / 2 };
            let _ = ClientToScreen(hwnd, &mut p);
            Grab { screen, mem, x: p.x, y: p.y }
        }
    }

    fn gray(&self) -> u32 {
        unsafe {
            let _ = BitBlt(self.mem, 0, 0, 1, 1, self.screen, self.x, self.y, SRCCOPY);
            GetPixel(self.mem, 0, 0).0 & 0xff
        }
    }
}

enum Show {
    Gdi(HWND),
    Swap {
        ctx: ID3D11DeviceContext1,
        rtv: ID3D11RenderTargetView,
        sc: IDXGISwapChain1,
        seq: bool,
        tear: bool,
        query: ID3D11Query,
        _dcomp: Option<(IDCompositionDevice, IDCompositionTarget, IDCompositionVisual)>,
    },
}

impl Show {
    unsafe fn draw(&self, g: u32) {
        unsafe {
            match self {
                Show::Gdi(hwnd) => {
                    let px = vec![g | g << 8 | g << 16; (BLOCK * BLOCK) as usize];
                    let bi = BITMAPINFO {
                        bmiHeader: BITMAPINFOHEADER {
                            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                            biWidth: BLOCK,
                            biHeight: -BLOCK,
                            biPlanes: 1,
                            biBitCount: 32,
                            ..Default::default()
                        },
                        ..Default::default()
                    };
                    let dc = GetDC(*hwnd);
                    SetDIBitsToDevice(dc, 0, 0, BLOCK as u32, BLOCK as u32, 0, 0, 0, BLOCK as u32, px.as_ptr() as *const _, &bi, DIB_RGB_COLORS);
                    ReleaseDC(*hwnd, dc);
                }
                Show::Swap { ctx, rtv, sc, seq, tear, .. } => {
                    let c = g as f32 / 255.0;
                    let color = [c, c, c, 1.0];
                    let r = RECT { left: 0, top: 0, right: BLOCK, bottom: BLOCK };
                    let flags = if *tear { DXGI_PRESENT_ALLOW_TEARING } else { DXGI_PRESENT(0) };
                    if *seq {
                        ctx.ClearView(rtv, &color, Some(&[r]));
                        let mut rects = [r];
                        let params = DXGI_PRESENT_PARAMETERS { DirtyRectsCount: 1, pDirtyRects: rects.as_mut_ptr(), pScrollRect: std::ptr::null_mut(), pScrollOffset: std::ptr::null_mut() };
                        let _ = sc.Present1(0, flags, &params);
                    } else {
                        ctx.ClearRenderTargetView(rtv, &color);
                        let _ = sc.Present(0, flags);
                    }
                }
            }
        }
    }

    // When the GPU has run everything drawn so far (None for GDI).
    fn gpu_done(&self) -> Option<i64> {
        match self {
            Show::Gdi(_) => None,
            Show::Swap { ctx, query, .. } => unsafe {
                ctx.End(query);
                let mut done = BOOL(0);
                while ctx.GetData(query, Some(&mut done as *mut _ as *mut _), 4, 0).is_err() || !done.as_bool() {}
                Some(qpc())
            },
        }
    }

    // When DXGI says the last present reached the screen (the vblank it was
    // shown at), waiting up to 50 ms for the statistics to catch up.
    fn shown_at(&self) -> Option<i64> {
        let Show::Swap { sc, .. } = self else { return None };
        unsafe {
            let last = sc.GetLastPresentCount().ok()?;
            let until = qpc() + (50.0 / qpc_ms(1)) as i64;
            while qpc() < until {
                let mut s = DXGI_FRAME_STATISTICS::default();
                if sc.GetFrameStatistics(&mut s).is_ok() && s.PresentCount >= last {
                    return (s.PresentCount == last).then_some(s.SyncQPCTime);
                }
                std::thread::sleep(std::time::Duration::from_micros(500));
            }
            None
        }
    }

    // How DXGI says the last frame was shown: composed, overlay, ...
    fn mode(&self) -> Option<i32> {
        match self {
            Show::Gdi(_) => None,
            Show::Swap { sc, .. } => unsafe {
                let m: IDXGISwapChainMedia = sc.cast().ok()?;
                let mut s = DXGI_FRAME_STATISTICS_MEDIA::default();
                m.GetFrameStatisticsMedia(&mut s).ok()?;
                Some(s.CompositionMode.0)
            },
        }
    }
}

unsafe fn setup(variant: &str, monitor: &str) -> (HWND, Show, IDXGIOutput) {
    let mut parts = variant.split('-');
    let base = parts.next().unwrap();
    let opts: Vec<&str> = parts.collect();
    let has = |o: &str| opts.contains(&o);
    let (adapter, output) = output_for(monitor);
    unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None).unwrap().into();
        // nc: a normal (captioned, resizable) window whose frame is all
        // client area, like a custom title bar.
        static NC: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
            if m == WM_NCCALCSIZE && w.0 != 0 && NC.load(std::sync::atomic::Ordering::Relaxed) {
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(h, m, w, l) }
        }
        NC.store(has("nc"), std::sync::atomic::Ordering::Relaxed);
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(proc), hInstance: hinst, lpszClassName: w!("gpuprobe-lat"), ..Default::default() });
        let (whole, work) = monitor_rects(monitor);
        let (r, style) = if has("fs") { (whole, if has("nc") { WS_OVERLAPPEDWINDOW } else { WS_POPUP }) } else { (work, WS_OVERLAPPEDWINDOW) };
        let ex = if base == "gdi" || has("redir") { WINDOW_EX_STYLE(0) } else { WS_EX_NOREDIRECTIONBITMAP };
        // noact: maximized but not brought to the foreground (G-SYNC follows
        // the foreground window: measured 2026-12-04).
        let style = if has("noact") { style | WS_MAXIMIZE } else { style };
        let hwnd = CreateWindowExW(ex, w!("gpuprobe-lat"), w!("SVTEST-gpuprobe-lat"), style, r.left, r.top, r.right - r.left, r.bottom - r.top, None, None, hinst, None).unwrap();
        // max: a real maximized window, which ShowWindow also brings to the
        // foreground; act: brought to the foreground (Windows treats only a
        // foreground window covering the monitor as fullscreen, and may put
        // the taskbar behind it).
        let _ = ShowWindow(hwnd, if has("noact") { SW_SHOWNA } else if has("max") { SW_SHOWMAXIMIZED } else { SW_SHOWNOACTIVATE });
        if has("act") {
            SwitchToThisWindow(hwnd, true);
            let _ = SetForegroundWindow(hwnd);
        }
        // mark: tell the taskbar this window isn't fullscreen.
        if has("mark") {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
            let tl: windows::Win32::UI::Shell::ITaskbarList2 = windows::Win32::System::Com::CoCreateInstance(&windows::Win32::UI::Shell::TaskbarList, None, windows::Win32::System::Com::CLSCTX_INPROC_SERVER).unwrap();
            tl.HrInit().unwrap();
            tl.MarkFullscreenWindow(hwnd, false).unwrap();
        }
        // tbtop: put the taskbar back on top (it is a topmost window).
        if has("tbtop") {
            if let Ok(tray) = FindWindowW(w!("Shell_TrayWnd"), None) {
                let _ = SetWindowPos(tray, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
            }
        }
        for _ in 0..30 {
            pump();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let (w, h) = (rc.right as u32, rc.bottom as u32);
        if base == "gdi" {
            return (hwnd, Show::Gdi(hwnd), output);
        }
        let (mut dev, mut ctx) = (None, None);
        D3D11CreateDevice(&adapter, D3D_DRIVER_TYPE_UNKNOWN, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut dev), None, Some(&mut ctx)).unwrap();
        let dev: ID3D11Device = dev.unwrap();
        let ctx: ID3D11DeviceContext1 = ctx.unwrap().cast().unwrap();
        let dxgi: IDXGIDevice1 = dev.cast().unwrap();
        dxgi.SetMaximumFrameLatency(1).unwrap();
        if has("prio") {
            dxgi.SetGPUThreadPriority(7).unwrap();
        }
        let o3: IDXGIOutput3 = output.cast().unwrap();
        let o6: IDXGIOutput6 = output.cast().unwrap();
        println!(
            "overlays: {}, overlay support flags {:?}, hardware composition flags {:?}",
            o3.cast::<IDXGIOutput2>().unwrap().SupportsOverlays().as_bool(),
            o3.CheckOverlaySupport(DXGI_FORMAT_B8G8R8A8_UNORM, &dev),
            o6.CheckHardwareCompositionSupport()
        );
        let mut desc = swap_desc(w, h);
        let seq = has("seq");
        let tear = has("tear");
        if seq {
            desc.SwapEffect = DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL;
        }
        if tear {
            desc.Flags = DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32;
        }
        let f: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).unwrap();
        // r10: a 10-bit swap chain (R10G10B10A2) instead of B8G8R8A8.
        if has("r10") {
            desc.Format = DXGI_FORMAT_R10G10B10A2_UNORM;
        }
        let (sc, dcomp) = if base == "dcomp" {
            desc.Scaling = DXGI_SCALING_STRETCH;
            let sc = f.CreateSwapChainForComposition(&dev, &desc, None).unwrap();
            let d: IDCompositionDevice = DCompositionCreateDevice(&dxgi).unwrap();
            let target = d.CreateTargetForHwnd(hwnd, true).unwrap();
            let visual = d.CreateVisual().unwrap();
            visual.SetContent(&sc).unwrap();
            target.SetRoot(&visual).unwrap();
            d.Commit().unwrap();
            (sc, Some((d, target, visual)))
        } else {
            (f.CreateSwapChainForHwnd(&dev, hwnd, &desc, None, None).unwrap(), None)
        };
        let _ = f.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
        // excl: exclusive fullscreen on the monitor, as many games ask for
        // (does the driver lift its battery refresh cap for one?). Windows
        // restores the desktop mode when the process exits.
        if has("excl") {
            let r = sc.SetFullscreenState(true, &output);
            println!("SetFullscreenState(true): {r:?}");
            sc.ResizeBuffers(0, 0, 0, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(desc.Flags as i32)).unwrap();
        }
        let bb: ID3D11Texture2D = sc.GetBuffer(0).unwrap();
        let mut rtv = None;
        dev.CreateRenderTargetView(&bb, None, Some(&mut rtv)).unwrap();
        let rtv = rtv.unwrap();
        // Fill the whole buffer once: flip-sequential keeps it.
        ctx.ClearRenderTargetView(&rtv, &CLEAR);
        let _ = sc.Present(0, DXGI_PRESENT(0));
        let mut query = None;
        dev.CreateQuery(&D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 }, Some(&mut query)).unwrap();
        (hwnd, Show::Swap { ctx, rtv, sc, seq, tear, query: query.unwrap(), _dcomp: dcomp }, output)
    }
}

// One tiny GPU job, waited for, on a device of its own.
struct Kick {
    ctx: ID3D11DeviceContext,
    rtv: ID3D11RenderTargetView,
    q: ID3D11Query,
}

impl Kick {
    fn new(adapter: &IDXGIAdapter1) -> Self {
        unsafe {
            let (mut dev, mut ctx) = (None, None);
            D3D11CreateDevice(adapter, D3D_DRIVER_TYPE_UNKNOWN, HMODULE::default(), D3D11_CREATE_DEVICE_FLAG(0), None, D3D11_SDK_VERSION, Some(&mut dev), None, Some(&mut ctx)).unwrap();
            let (dev, ctx): (ID3D11Device, ID3D11DeviceContext) = (dev.unwrap(), ctx.unwrap());
            let desc = D3D11_TEXTURE2D_DESC { Width: 16, Height: 16, MipLevels: 1, ArraySize: 1, Format: DXGI_FORMAT_B8G8R8A8_UNORM, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Usage: D3D11_USAGE_DEFAULT, BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32, ..Default::default() };
            let mut tex = None;
            dev.CreateTexture2D(&desc, None, Some(&mut tex)).unwrap();
            let mut rtv = None;
            dev.CreateRenderTargetView(&tex.unwrap(), None, Some(&mut rtv)).unwrap();
            let mut q = None;
            dev.CreateQuery(&D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 }, Some(&mut q)).unwrap();
            Kick { ctx, rtv: rtv.unwrap(), q: q.unwrap() }
        }
    }

    fn run(&self) {
        unsafe {
            self.ctx.ClearRenderTargetView(&self.rtv, &CLEAR);
            self.ctx.End(&self.q);
            let mut done = BOOL(0);
            while self.ctx.GetData(&self.q, Some(&mut done as *mut _ as *mut _), 4, 0).is_err() || !done.as_bool() {}
        }
    }
}

// Keeps the GPU from idling: a tiny clear every `gap_us`, waited for.
fn warm(adapter: IDXGIAdapter1, gap_us: f64, stop: std::sync::Arc<std::sync::atomic::AtomicBool>) {
    unsafe {
        let (mut dev, mut ctx) = (None, None);
        D3D11CreateDevice(&adapter, D3D_DRIVER_TYPE_UNKNOWN, HMODULE::default(), D3D11_CREATE_DEVICE_FLAG(0), None, D3D11_SDK_VERSION, Some(&mut dev), None, Some(&mut ctx)).unwrap();
        let (dev, ctx): (ID3D11Device, ID3D11DeviceContext) = (dev.unwrap(), ctx.unwrap());
        let desc = D3D11_TEXTURE2D_DESC { Width: 16, Height: 16, MipLevels: 1, ArraySize: 1, Format: DXGI_FORMAT_B8G8R8A8_UNORM, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Usage: D3D11_USAGE_DEFAULT, BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32, ..Default::default() };
        let mut tex = None;
        dev.CreateTexture2D(&desc, None, Some(&mut tex)).unwrap();
        let mut rtv = None;
        dev.CreateRenderTargetView(&tex.unwrap(), None, Some(&mut rtv)).unwrap();
        let rtv = rtv.unwrap();
        let mut q = None;
        dev.CreateQuery(&D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 }, Some(&mut q)).unwrap();
        let q = q.unwrap();
        while !stop.load(std::sync::atomic::Ordering::Relaxed) {
            ctx.ClearRenderTargetView(&rtv, &CLEAR);
            ctx.End(&q);
            let mut done = BOOL(0);
            while ctx.GetData(&q, Some(&mut done as *mut _ as *mut _), 4, 0).is_err() || !done.as_bool() {}
            let until = qpc() + (gap_us / 1000.0 / qpc_ms(1)) as i64;
            while qpc() < until {}
        }
    }
}

pub fn run(variant: &str, monitor: &str, samples: usize) {
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    if let Some(gap) = variant.split('-').find_map(|o| o.strip_prefix("warm")) {
        let gap: f64 = gap.parse().unwrap();
        let (adapter, _) = output_for(monitor);
        let stop = stop.clone();
        std::thread::spawn(move || warm(adapter, gap, stop));
    }
    let _stop = Stop(stop);
    unsafe {
        let (hwnd, show, output) = setup(variant, monitor);
        let grab = Grab::new(hwnd);
        // Let the window settle, then learn the refresh period.
        for i in 0..60 {
            show.draw(GRAYS[i % 2]);
            let _ = DwmFlush();
            pump();
        }
        let _ = output.WaitForVBlank();
        let t = qpc();
        for _ in 0..60 {
            let _ = output.WaitForVBlank();
        }
        let period = (qpc() - t) / 60;
        const STEPS: usize = 16;
        let mut by_step: Vec<Vec<f64>> = vec![Vec::new(); STEPS];
        let mut all = Vec::new();
        let mut draw_ms = Vec::new();
        let mut gpu_ms = Vec::new();
        let mut shown_ms = Vec::new();
        let mut shown_step: Vec<Vec<f64>> = vec![Vec::new(); STEPS];
        let mut modes = std::collections::BTreeMap::new();
        let mut lost = 0;
        let kick = variant.split('-').find_map(|o| o.strip_prefix("kick")).map(|n| {
            let (adapter, _) = output_for(monitor);
            (Kick::new(&adapter), n.parse::<f64>().unwrap())
        });
        let mut cur = 0;
        for i in 0..samples + 32 {
            let step = i % STEPS;
            if let Some(ms) = variant.split('-').find_map(|o| o.strip_prefix("idle")) {
                // idleN: N ms with no presents before each sample.
                std::thread::sleep(std::time::Duration::from_millis(ms.parse().unwrap()));
                pump();
            }
            if let Some(k) = variant.split('-').find_map(|o| o.strip_prefix("burst")) {
                // burstK: K unchanged presents, one per vblank, before the sample.
                for _ in 0..k.parse::<u32>().unwrap() {
                    show.draw(GRAYS[cur ^ 1]);
                    let _ = output.WaitForVBlank();
                }
            }
            if let Some(us) = variant.split('-').find_map(|o| o.strip_prefix("prep")) {
                // prepN: present the unchanged frame N µs before the sample,
                // as a terminal could on a keypress while the echo is on its way.
                show.draw(GRAYS[cur ^ 1]);
                let at = qpc() + (us.parse::<f64>().unwrap() / 1000.0 / qpc_ms(1)) as i64;
                while qpc() < at {}
            }
            cur ^= 1;
            let g = GRAYS[cur];
            if let Some((k, us)) = &kick {
                k.run();
                let at = qpc() + (us / 1000.0 / qpc_ms(1)) as i64;
                while qpc() < at {}
            } else {
                let _ = output.WaitForVBlank();
                let vb = qpc();
                let at = vb + period * step as i64 / STEPS as i64;
                while qpc() < at {}
            }
            let t0 = qpc();
            show.draw(g);
            let t1 = qpc();
            let gpu = show.gpu_done();
            let mut seen = None;
            while qpc_ms(qpc() - t0) < 200.0 {
                if grab.gray() == g {
                    seen = Some(qpc());
                    break;
                }
            }
            let shown = show.shown_at();
            pump();
            if let Some(m) = show.mode() {
                *modes.entry(m).or_insert(0) += 1;
            }
            if i < 32 {
                continue; // warm-up
            }
            let Some(t2) = seen else {
                lost += 1;
                continue;
            };
            let ms = qpc_ms(t2 - t0);
            by_step[step].push(ms);
            all.push(ms);
            draw_ms.push(qpc_ms(t1 - t0));
            if let Some(t) = shown {
                shown_ms.push(qpc_ms(t - t0));
                shown_step[step].push(qpc_ms(t - t0));
            }
            if let Some(t) = gpu {
                gpu_ms.push(qpc_ms(t - t0));
            }
        }
        let med = |v: &mut Vec<f64>| {
            v.sort_by(|a, b| a.partial_cmp(b).unwrap());
            if v.is_empty() { f64::NAN } else { v[v.len() / 2] }
        };
        let period_ms = qpc_ms(period);
        let mean = all.iter().sum::<f64>() / all.len() as f64;
        let p90 = {
            let mut v = all.clone();
            v.sort_by(|a, b| a.partial_cmp(b).unwrap());
            v[v.len() * 9 / 10]
        };
        println!(
            "{variant}: frame {period_ms:.3} ms, {} samples ({lost} lost); draw call p50 {:.3} ms, GPU done p50 {:.3} p90 {:.3}; drawn -> composed mean {mean:.2}, p50 {:.2}, p90 {p90:.2} ms; modes {modes:?}",
            all.len(),
            med(&mut draw_ms),
            med(&mut gpu_ms),
            gpu_ms.get(gpu_ms.len() * 9 / 10).copied().unwrap_or(f64::NAN),
            med(&mut all.clone()),
        );
        // Per delay after vblank: median latency, and the time from vblank
        // to the composition that showed it.
        let mut line = String::from("  after vblank (ms) -> drawn->composed p50:");
        for (s, v) in by_step.iter_mut().enumerate() {
            line += &format!(" {:.2}:{:.2}", period_ms * s as f64 / STEPS as f64, med(v));
        }
        println!("{line}");
        if !shown_ms.is_empty() {
            let n = shown_ms.len();
            let mean = shown_ms.iter().sum::<f64>() / n as f64;
            println!("  DXGI statistics, drawn -> on screen: {n} samples, mean {mean:.2}, p50 {:.2} ms", med(&mut shown_ms));
            let mut line = String::from("  after vblank (ms) -> drawn->on screen p50:");
            for (s, v) in shown_step.iter_mut().enumerate() {
                line += &format!(" {:.2}:{:.2}", period_ms * s as f64 / STEPS as f64, med(v));
            }
            println!("{line}");
        }
        let _ = DestroyWindow(hwnd);
    }
}

struct Stop(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Drop for Stop {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

// gpuprobe promote <monitor> <phases>: when Windows starts showing a windowed
// swap chain directly (DXGI frame statistics keep up with it). Phases, comma
// separated: "<interval ms>:<presents>" presents a changing frame that often,
// "idle:<ms>" presents nothing. Prints, per phase, the first present shown
// directly and how many were. [variant]: the window, as for lat (default
// d3d11-seq; d3d11-seq-fs covers the whole monitor, borderless).
pub fn promote(monitor: &str, phases: &str, variant: &str) {
    unsafe {
        let (hwnd, show, output) = setup(variant, monitor);
        let Show::Swap { sc, .. } = &show else { unreachable!() };
        // Shown at the next vblank: within a refresh interval (+ a bit) of
        // the present. GPUPROBE_DIRECT_MS for other rates (default 5: 240 Hz).
        let direct_ms: f64 = std::env::var("GPUPROBE_DIRECT_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(5.0);
        println!("  {}", taskbar(hwnd));
        let start = qpc();
        let mut n = 0u32;
        let mut total = 0usize;
        for phase in phases.split(',') {
            let (a, b) = phase.split_once(':').unwrap();
            let count: f64 = b.parse().unwrap();
            if a == "cover" {
                // cover:<ms>: another window (a full-size one that keeps
                // repainting, like an app at work) covers this one, then
                // this one comes back on top, as when switching back to it.
                let occ = occluder(monitor);
                let until = qpc() + (count / qpc_ms(1)) as i64;
                while qpc() < until {
                    let _ = InvalidateRect(occ, None, true);
                    for _ in 0..10 {
                        pump();
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                }
                let _ = SetWindowPos(hwnd, HWND_TOP, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                pump();
                println!("  covered {count} ms, then back on top: {}", taskbar(hwnd));
                continue;
            }
            if a == "idle" {
                let until = qpc() + (count / qpc_ms(1)) as i64;
                while qpc() < until {
                    pump();
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                println!("  idle {count} ms");
                continue;
            }
            let interval: f64 = a.parse().unwrap();
            let (mut first, mut direct) = (None, 0);
            let mut prev: Option<(usize, u32, i64)> = None;
            let mut pattern = String::new();
            for i in 0..=count as usize {
                let t = qpc();
                // Was the previous present shown directly? Its statistics
                // have caught up with it by now (an interval later) only then.
                // D: on screen within 5 ms (the next vblank: direct);
                // c: statistics for it, but later (composed); .: none.
                if let Some((pi, last, at)) = prev.take() {
                    let mut s = DXGI_FRAME_STATISTICS::default();
                    let ok = sc.GetFrameStatistics(&mut s).is_ok();
                    if ok && s.PresentCount == last && qpc_ms(s.SyncQPCTime - at) < direct_ms {
                        direct += 1;
                        first.get_or_insert((pi, qpc_ms(qpc() - start)));
                        pattern.push('D');
                    } else if ok && s.PresentCount == last {
                        pattern.push('c');
                    } else {
                        pattern.push('.');
                    }
                }
                if i == count as usize {
                    break;
                }
                n += 1;
                show.draw(GRAYS[(n % 2) as usize]);
                total += 1;
                prev = Some((i, sc.GetLastPresentCount().unwrap_or(0), qpc()));
                let next = t + (interval / qpc_ms(1)) as i64;
                while qpc() < next {}
                pump();
            }
            println!("    {pattern}");
            match first {
                Some((i, at)) => println!("  every {interval} ms x{count}: first direct at present {i} of the phase ({total} in all, {at:.0} ms after start), {direct} direct"),
                None => println!("  every {interval} ms x{count}: none direct ({total} in all)"),
            }
        }
        println!("  {}", taskbar(hwnd));
        let _ = output;
        let _ = DestroyWindow(hwnd);
    }
}

// gpuprobe compswap <monitor> <phases> [variant]: the phases of promote,
// presented through the composition swapchain API (presentation.h) instead
// of a DXGI swap chain. Per present, what Windows reports about it: H shown
// by independent flip, C composed, . nothing reported. Variant: max (a
// maximized window, the default) or fs-mark (borderless over the whole
// monitor, the taskbar told it isn't fullscreen).
pub fn compswap(monitor: &str, phases: &str, variant: &str) {
    use windows::Win32::Graphics::CompositionSwapchain::*;
    unsafe {
        // Kept whole: its composition tree must live as long as the window.
        let cw = comp_window(monitor, variant);
        let Comp { hwnd, ctx, bufs, surf, mgr, .. } = &cw;
        let hwnd = *hwnd;
        let mut seen: std::collections::HashMap<u64, char> = std::collections::HashMap::new();
        let drain = |seen: &mut std::collections::HashMap<u64, char>| {
            while let Ok(st) = mgr.GetNextPresentStatistics() {
                let id = st.GetPresentId();
                let k = st.GetKind();
                if k == PresentStatisticsKind_IndependentFlipFrame {
                    seen.insert(id, 'H');
                } else if k == PresentStatisticsKind_CompositionFrame {
                    seen.entry(id).or_insert('C');
                }
            }
        };
        let mut n = 0u32;
        let mut present = || -> u64 {
            n += 1;
            let g = GRAYS[(n % 2) as usize] as f32 / 255.0;
            comp_present(ctx, bufs, surf, mgr, None, g)
        };
        compswap_phases(monitor, phases, hwnd, &mut present, &mut seen, &drain);
        let _ = DestroyWindow(hwnd);
    }
}

// A composition swapchain (presentation.h) in a window: maximized over the
// work area, or with "fs" in the variant borderless over the whole monitor
// ("mark": the taskbar told it isn't fullscreen). Three displayable buffers.
pub(crate) struct Comp {
    pub hwnd: HWND,
    pub output: IDXGIOutput,
    pub ctx: ID3D11DeviceContext1,
    pub bufs: Vec<(ID3D11Texture2D, ID3D11RenderTargetView, windows::Win32::Graphics::CompositionSwapchain::IPresentationBuffer)>,
    pub surf: windows::Win32::Graphics::CompositionSwapchain::IPresentationSurface,
    pub mgr: windows::Win32::Graphics::CompositionSwapchain::IPresentationManager,
    // The composition tree showing the surface: must outlive the window's use.
    _keep: (IDCompositionDevice, IDCompositionTarget, IDCompositionVisual, windows::core::IUnknown),
}

// Fill a free buffer (all of it, or just `rect`) with gray `g` and present
// it; returns the present id (0 if no buffer came free within 100 ms).
pub(crate) fn comp_present(ctx: &ID3D11DeviceContext1, bufs: &[(ID3D11Texture2D, ID3D11RenderTargetView, windows::Win32::Graphics::CompositionSwapchain::IPresentationBuffer)], surf: &windows::Win32::Graphics::CompositionSwapchain::IPresentationSurface, mgr: &windows::Win32::Graphics::CompositionSwapchain::IPresentationManager, rect: Option<RECT>, g: f32) -> u64 {
    unsafe {
        let start = qpc();
        loop {
            if let Some((_, rtv, pb)) = bufs.iter().find(|b| b.2.IsAvailable().unwrap_or(0) != 0) {
                match rect {
                    Some(r) => ctx.ClearView(rtv, &[g, g, g, 1.0], Some(&[r])),
                    None => ctx.ClearRenderTargetView(rtv, &[g, g, g, 1.0]),
                }
                ctx.Flush();
                surf.SetBuffer(pb).unwrap();
                let id = mgr.GetNextPresentId();
                mgr.Present().unwrap();
                return id;
            }
            if qpc_ms(qpc() - start) > 100.0 {
                println!("  no buffer free for 100 ms");
                return 0;
            }
            std::thread::sleep(std::time::Duration::from_micros(200));
        }
    }
}

pub(crate) fn comp_window(monitor: &str, variant: &str) -> Comp {
    use windows::Win32::Graphics::CompositionSwapchain::*;
    unsafe {
        let (adapter, output) = output_for(monitor);
        let hinst: HINSTANCE = GetModuleHandleW(None).unwrap().into();
        extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
            unsafe { DefWindowProcW(h, m, w, l) }
        }
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(proc), hInstance: hinst, lpszClassName: w!("gpuprobe-cs"), ..Default::default() });
        let (whole, work) = monitor_rects(monitor);
        let fs = variant.contains("fs");
        let r = if fs { whole } else { work };
        let hwnd = CreateWindowExW(WS_EX_NOREDIRECTIONBITMAP, w!("gpuprobe-cs"), w!("SVTEST-gpuprobe-compswap"), if fs { WS_POPUP } else { WS_OVERLAPPEDWINDOW }, r.left, r.top, r.right - r.left, r.bottom - r.top, None, None, hinst, None).unwrap();
        let _ = ShowWindow(hwnd, if fs { SW_SHOWNOACTIVATE } else { SW_SHOWMAXIMIZED });
        if variant.contains("mark") {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
            let tl: windows::Win32::UI::Shell::ITaskbarList2 = windows::Win32::System::Com::CoCreateInstance(&windows::Win32::UI::Shell::TaskbarList, None, windows::Win32::System::Com::CLSCTX_INPROC_SERVER).unwrap();
            tl.HrInit().unwrap();
            tl.MarkFullscreenWindow(hwnd, false).unwrap();
        }
        for _ in 0..30 {
            pump();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let (w, h) = (rc.right as u32, rc.bottom as u32);
        let (mut dev, mut ctx) = (None, None);
        D3D11CreateDevice(&adapter, D3D_DRIVER_TYPE_UNKNOWN, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut dev), None, Some(&mut ctx)).unwrap();
        let dev: ID3D11Device = dev.unwrap();
        let ctx: ID3D11DeviceContext = ctx.unwrap();
        let mut ptr = std::ptr::null_mut();
        CreatePresentationFactory(&dev, &IPresentationFactory::IID, &mut ptr).unwrap();
        let factory = IPresentationFactory::from_raw(ptr);
        println!("  presentation supported {}, with independent flip {}", factory.IsPresentationSupported(), factory.IsPresentationSupportedWithIndependentFlip());
        let mgr = factory.CreatePresentationManager().unwrap();
        let handle = DCompositionCreateSurfaceHandle(3, None).unwrap(); // COMPOSITIONOBJECT_ALL_ACCESS
        let surf = mgr.CreatePresentationSurface(handle).unwrap();
        let dxgi: IDXGIDevice = dev.cast().unwrap();
        let dc: IDCompositionDevice = DCompositionCreateDevice(&dxgi).unwrap();
        let target = dc.CreateTargetForHwnd(hwnd, true).unwrap();
        let visual = dc.CreateVisual().unwrap();
        let content = dc.CreateSurfaceFromHandle(handle).unwrap();
        visual.SetContent(&content).unwrap();
        target.SetRoot(&visual).unwrap();
        dc.Commit().unwrap();
        surf.SetAlphaMode(DXGI_ALPHA_MODE_IGNORE).unwrap();
        surf.SetColorSpace(DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709).unwrap();
        surf.SetSourceRect(&RECT { left: 0, top: 0, right: w as i32, bottom: h as i32 }).unwrap();
        mgr.EnablePresentStatisticsKind(PresentStatisticsKind_IndependentFlipFrame, 1).unwrap();
        mgr.EnablePresentStatisticsKind(PresentStatisticsKind_CompositionFrame, 1).unwrap();
        // "-dur<µs>[-tol<µs>]": the present-duration hint (a video player's way to
        // ask for a matching refresh; does it bring VRR to this path?).
        let opt = |k: &str| variant.split('-').find_map(|o| o.strip_prefix(k)).and_then(|n| n.parse::<u64>().ok());
        if let Some(d) = opt("dur") {
            let tol = opt("tol").unwrap_or(d / 10);
            let r = mgr.SetPreferredPresentDuration(SystemInterruptTime { value: d * 10 }, SystemInterruptTime { value: tol * 10 });
            println!("SetPreferredPresentDuration({d} us, tolerance {tol} us): {r:?}");
        }
        let mut bufs = Vec::new();
        for _ in 0..3 {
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
                MiscFlags: (D3D11_RESOURCE_MISC_SHARED.0 | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0 | D3D11_RESOURCE_MISC_SHARED_DISPLAYABLE.0) as u32,
            };
            let mut tex = None;
            dev.CreateTexture2D(&desc, None, Some(&mut tex)).unwrap();
            let tex = tex.unwrap();
            let mut rtv = None;
            dev.CreateRenderTargetView(&tex, None, Some(&mut rtv)).unwrap();
            let pb = mgr.AddBufferFromResource(&tex).unwrap();
            bufs.push((tex, rtv.unwrap(), pb));
        }
        Comp { hwnd, output, ctx: ctx.cast().unwrap(), bufs, surf, mgr, _keep: (dc, target, visual, content) }
    }
}

// compswap's phases (see there).
unsafe fn compswap_phases(monitor: &str, phases: &str, hwnd: HWND, present: &mut dyn FnMut() -> u64, seen: &mut std::collections::HashMap<u64, char>, drain: impl Fn(&mut std::collections::HashMap<u64, char>)) {
    unsafe {
        present();
        for phase in phases.split(',') {
            let (a, b) = phase.split_once(':').unwrap();
            let count: f64 = b.parse().unwrap();
            if a == "idle" || a == "cover" {
                let occ = (a == "cover").then(|| occluder(monitor));
                let until = qpc() + (count / qpc_ms(1)) as i64;
                while qpc() < until {
                    if let Some(o) = occ {
                        let _ = InvalidateRect(o, None, true);
                    }
                    pump();
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                if occ.is_some() {
                    let _ = SetWindowPos(hwnd, HWND_TOP, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                    pump();
                }
                drain(seen);
                println!("  {a} {count} ms");
                continue;
            }
            let interval: f64 = a.parse().unwrap();
            let mut ids = Vec::new();
            for _ in 0..count as usize {
                let t = qpc();
                ids.push(present());
                let next = t + (interval / qpc_ms(1)) as i64;
                while qpc() < next {
                    drain(seen);
                    pump();
                    std::thread::sleep(std::time::Duration::from_micros(500));
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
            drain(seen);
            let pattern: String = ids.iter().map(|id| *seen.get(id).unwrap_or(&'.')).collect();
            println!("    {pattern}");
        }
    }
}

// gpuprobe cs12 <monitor>: can the composition swapchain API take a D3D12
// device or command queue, and a D3D12 texture as a buffer?
pub fn cs12(monitor: &str) {
    use windows::Win32::Graphics::CompositionSwapchain::*;
    use windows::Win32::Graphics::Direct3D12::*;
    unsafe {
        let (adapter, _output) = output_for(monitor);
        let mut dev: Option<ID3D12Device> = None;
        D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut dev).unwrap();
        let dev = dev.unwrap();
        let queue: ID3D12CommandQueue = dev.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() }).unwrap();
        for (name, unk) in [("device", windows::core::IUnknown::from(dev.clone())), ("command queue", windows::core::IUnknown::from(queue.clone()))] {
            let mut ptr = std::ptr::null_mut();
            match CreatePresentationFactory(&unk, &IPresentationFactory::IID, &mut ptr) {
                Ok(()) => {
                    let f = IPresentationFactory::from_raw(ptr);
                    println!("D3D12 {name}: factory made, supported {}, with independent flip {}", f.IsPresentationSupported(), f.IsPresentationSupportedWithIndependentFlip());
                    let mgr = f.CreatePresentationManager();
                    println!("  manager: {:?}", mgr.as_ref().map(|_| "ok"));
                    if let Ok(mgr) = mgr {
                        let desc = D3D12_RESOURCE_DESC { Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D, Width: 256, Height: 256, DepthOrArraySize: 1, MipLevels: 1, Format: DXGI_FORMAT_B8G8R8A8_UNORM, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, ..Default::default() };
                        for (hname, hflags) in [("shared", D3D12_HEAP_FLAG_SHARED), ("shared + allow display", D3D12_HEAP_FLAG_SHARED | D3D12_HEAP_FLAG_ALLOW_DISPLAY)] {
                            let mut res: Option<ID3D12Resource> = None;
                            let made = dev.CreateCommittedResource(&D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() }, hflags, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut res);
                            match made {
                                Ok(()) => println!("  buffer from a D3D12 texture ({hname}): {:?}", mgr.AddBufferFromResource(&res.unwrap()).map(|_| "ok")),
                                Err(e) => println!("  D3D12 texture ({hname}) not made: {e}"),
                            }
                        }
                    }
                }
                Err(e) => println!("D3D12 {name}: {e}"),
            }
        }
    }
}

// A window over the monitor's work area that paints a changing color on
// every WM_PAINT (one per process, made on first use and shown on top).
// gpuprobe occlude <monitor> <ms>: the full-size, repainting window of the
// cover phase on its own, for another program's test (vrrtype.ps1 brings it
// to the front, then back to the window under test). Prints its handle,
// repaints ~10 times a second for <ms>, then closes.
pub fn occlude(monitor: &str, ms: u64) {
    unsafe {
        let occ = occluder(monitor);
        println!("{}", occ.0 as isize);
        let until = std::time::Instant::now() + std::time::Duration::from_millis(ms);
        while std::time::Instant::now() < until {
            let _ = InvalidateRect(occ, None, true);
            for _ in 0..10 {
                pump();
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        let _ = DestroyWindow(occ);
        pump();
    }
}

unsafe fn occluder(monitor: &str) -> HWND {
    static OCC: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
    unsafe {
        let mut h = HWND(OCC.load(std::sync::atomic::Ordering::Relaxed) as *mut _);
        if h.0.is_null() {
            extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
                unsafe {
                    if m == WM_PAINT {
                        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let mut ps = PAINTSTRUCT::default();
                        let dc = BeginPaint(h, &mut ps);
                        let b = CreateSolidBrush(COLORREF(0x202020 + (n % 8) * 0x080808));
                        FillRect(dc, &ps.rcPaint, b);
                        let _ = DeleteObject(b);
                        let _ = EndPaint(h, &ps);
                        return LRESULT(0);
                    }
                    DefWindowProcW(h, m, w, l)
                }
            }
            let hinst: HINSTANCE = GetModuleHandleW(None).unwrap().into();
            RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(proc), hInstance: hinst, lpszClassName: w!("gpuprobe-occluder"), ..Default::default() });
            let (_, work) = monitor_rects(monitor);
            h = CreateWindowExW(WINDOW_EX_STYLE(0), w!("gpuprobe-occluder"), w!("SVTEST-gpuprobe-occluder"), WS_OVERLAPPEDWINDOW, work.left, work.top, work.right - work.left, work.bottom - work.top, None, None, hinst, None).unwrap();
            OCC.store(h.0 as isize, std::sync::atomic::Ordering::Relaxed);
        }
        let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
        let _ = SetWindowPos(h, HWND_TOP, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        h
    }
}

// Where the taskbar is: above or below the window in z-order, and whether
// the window is the foreground window.
unsafe fn taskbar(hwnd: HWND) -> String {
    unsafe {
        let Ok(tray) = FindWindowW(w!("Shell_TrayWnd"), None) else { return "no taskbar".into() };
        let mut above = false;
        let mut h = GetWindow(hwnd, GW_HWNDPREV).unwrap_or_default();
        while !h.0.is_null() {
            if h == tray {
                above = true;
                break;
            }
            h = GetWindow(h, GW_HWNDPREV).unwrap_or_default();
        }
        let mut r = RECT::default();
        let _ = GetWindowRect(tray, &mut r);
        let mut wr = RECT::default();
        let _ = GetWindowRect(hwnd, &mut wr);
        format!(
            "window {}x{} at {},{}; foreground {}; main taskbar {} the window, visible {}, at {},{} {}x{}",
            wr.right - wr.left, wr.bottom - wr.top, wr.left, wr.top,
            GetForegroundWindow() == hwnd,
            if above { "above" } else { "below" },
            IsWindowVisible(tray).as_bool(),
            r.left, r.top, r.right - r.left, r.bottom - r.top
        )
    }
}

// gpuprobe handoff2 <monitor>: like handoff, with a composition swapchain
// surface (presentation.h, through a DirectComposition visual) instead of
// a DXGI swap chain: GDI paints the window first, then the surface is
// shown on top; and after the surface is taken away again, can GDI show?
pub fn handoff2(monitor: &str) {
    use windows::Win32::Graphics::CompositionSwapchain::*;
    unsafe {
        let (whole, work) = monitor_rects(monitor);
        let _ = whole;
        let hinst: HINSTANCE = GetModuleHandleW(None).unwrap().into();
        extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
            unsafe { DefWindowProcW(h, m, w, l) }
        }
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(proc), hInstance: hinst, lpszClassName: w!("gpuprobe-handoff2"), ..Default::default() });
        let r = work;
        let hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), w!("gpuprobe-handoff2"), w!("SVTEST-gpuprobe-handoff2"), WS_OVERLAPPEDWINDOW, r.left, r.top, r.right - r.left, r.bottom - r.top, None, None, hinst, None).unwrap();
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        for _ in 0..50 {
            pump();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let grab = Grab::new(hwnd);
        let settle = || {
            for _ in 0..6 {
                let _ = DwmFlush();
                pump();
            }
        };
        let gdi = Show::Gdi(hwnd);
        let step = |name: &str, want: u32| {
            settle();
            let got = grab.gray();
            println!("  {name:<60} screen shows 0x{got:02X} (expected 0x{want:02X}) {}", if got == want { "ok" } else { "DIFFERENT" });
        };
        gdi.draw(0x20);
        step("1. GDI paints", 0x20);
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let (w, h) = (rc.right as u32, rc.bottom as u32);
        let (adapter, _) = output_for(monitor);
        let (mut dev, mut ctx) = (None, None);
        D3D11CreateDevice(&adapter, D3D_DRIVER_TYPE_UNKNOWN, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_SINGLETHREADED | D3D11_CREATE_DEVICE_PREVENT_INTERNAL_THREADING_OPTIMIZATIONS, None, D3D11_SDK_VERSION, Some(&mut dev), None, Some(&mut ctx)).unwrap();
        let (dev, ctx): (ID3D11Device, ID3D11DeviceContext) = (dev.unwrap(), ctx.unwrap());
        let mut ptr = std::ptr::null_mut();
        CreatePresentationFactory(&dev, &IPresentationFactory::IID, &mut ptr).unwrap();
        let factory = IPresentationFactory::from_raw(ptr);
        let mgr = factory.CreatePresentationManager().unwrap();
        let handle = DCompositionCreateSurfaceHandle(3, None).unwrap();
        let surf = mgr.CreatePresentationSurface(handle).unwrap();
        let dc: IDCompositionDevice = DCompositionCreateDevice(&dev.cast::<IDXGIDevice>().unwrap()).unwrap();
        let target = dc.CreateTargetForHwnd(hwnd, true).unwrap();
        let visual = dc.CreateVisual().unwrap();
        visual.SetContent(&dc.CreateSurfaceFromHandle(handle).unwrap()).unwrap();
        target.SetRoot(&visual).unwrap();
        dc.Commit().unwrap();
        surf.SetAlphaMode(DXGI_ALPHA_MODE_IGNORE).unwrap();
        surf.SetColorSpace(DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709).unwrap();
        surf.SetSourceRect(&RECT { left: 0, top: 0, right: w as i32, bottom: h as i32 }).unwrap();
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
            MiscFlags: (D3D11_RESOURCE_MISC_SHARED.0 | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0 | D3D11_RESOURCE_MISC_SHARED_DISPLAYABLE.0) as u32,
        };
        let mut tex = None;
        dev.CreateTexture2D(&desc, None, Some(&mut tex)).unwrap();
        let tex = tex.unwrap();
        let mut rtv = None;
        dev.CreateRenderTargetView(&tex, None, Some(&mut rtv)).unwrap();
        let rtv = rtv.unwrap();
        let pb = mgr.AddBufferFromResource(&tex).unwrap();
        let c = 0x40 as f32 / 255.0;
        ctx.ClearRenderTargetView(&rtv, &[c, c, c, 1.0]);
        surf.SetBuffer(&pb).unwrap();
        mgr.Present().unwrap();
        step("2. composition surface presented over GDI's frame", 0x40);
        gdi.draw(0x60);
        step("3. GDI paints while the surface is shown", 0x40);
        target.SetRoot(None).unwrap();
        dc.Commit().unwrap();
        step("4. visual taken off the window (no GDI paint yet)", 0x60);
        gdi.draw(0x80);
        step("5. GDI paints after that", 0x80);
        drop(pb);
        drop(surf);
        drop(mgr);
        drop(visual);
        drop(target);
        drop(dc);
        gdi.draw(0x90);
        step("6. GDI paints after everything is released", 0x90);
        let _ = DestroyWindow(hwnd);
    }
}

// gpuprobe handoff <monitor>: can one window switch between GDI and a swap
// chain (GDI first frames while the GPU starts; back to GDI if the device
// is lost)? The window keeps its redirection bitmap. Each step paints a
// gray and reads the screen back after the next composition.
pub fn handoff(monitor: &str) {
    unsafe {
        let (hwnd, show, _output) = setup("d3d11-seq-redir", monitor);
        drop(show); // setup made a swap chain: start over without one
        let _ = DestroyWindow(hwnd);
        let (whole, work) = monitor_rects(monitor);
        let _ = whole;
        let hinst: HINSTANCE = GetModuleHandleW(None).unwrap().into();
        let r = work;
        let hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), w!("gpuprobe-lat"), w!("SVTEST-gpuprobe-handoff"), WS_OVERLAPPEDWINDOW, r.left, r.top, r.right - r.left, r.bottom - r.top, None, None, hinst, None).unwrap();
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        // Past the window's show animation.
        for _ in 0..50 {
            pump();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let grab = Grab::new(hwnd);
        let settle = || {
            for _ in 0..6 {
                let _ = DwmFlush();
                pump();
            }
        };
        let gdi = Show::Gdi(hwnd);
        let step = |name: &str, want: u32| {
            settle();
            let got = grab.gray();
            println!("  {name:<52} screen shows 0x{got:02X} (expected 0x{want:02X}) {}", if got == want { "ok" } else { "DIFFERENT" });
        };
        gdi.draw(0x20);
        step("1. GDI paints", 0x20);
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let (adapter, _) = output_for(monitor);
        let (mut dev, mut ctx) = (None, None);
        D3D11CreateDevice(&adapter, D3D_DRIVER_TYPE_UNKNOWN, HMODULE::default(), D3D11_CREATE_DEVICE_FLAG(0), None, D3D11_SDK_VERSION, Some(&mut dev), None, Some(&mut ctx)).unwrap();
        let (dev, ctx): (ID3D11Device, ID3D11DeviceContext) = (dev.unwrap(), ctx.unwrap());
        let mut desc = swap_desc(rc.right as u32, rc.bottom as u32);
        desc.SwapEffect = DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL;
        let f: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).unwrap();
        let sc = f.CreateSwapChainForHwnd(&dev, hwnd, &desc, None, None).unwrap();
        let bb: ID3D11Texture2D = sc.GetBuffer(0).unwrap();
        let mut rtv = None;
        dev.CreateRenderTargetView(&bb, None, Some(&mut rtv)).unwrap();
        let rtv = rtv.unwrap();
        let c = 0x40 as f32 / 255.0;
        ctx.ClearRenderTargetView(&rtv, &[c, c, c, 1.0]);
        let _ = sc.Present(0, DXGI_PRESENT(0));
        step("2. swap chain created and presented", 0x40);
        gdi.draw(0x60);
        step("3. GDI paints while the swap chain exists", 0x40);
        drop(rtv);
        drop(bb);
        ctx.ClearState();
        ctx.Flush();
        drop(sc);
        drop(ctx);
        drop(dev);
        drop(f);
        step("4. swap chain and device released (no GDI paint yet)", 0x60);
        gdi.draw(0x80);
        step("5. GDI paints after the release", 0x80);
        std::thread::sleep(std::time::Duration::from_millis(500));
        gdi.draw(0x90);
        step("6. ... again, 0.5 s later", 0x90);
        use windows::Win32::Graphics::Gdi::{RDW_ERASE, RDW_FRAME, RDW_INVALIDATE, RDW_UPDATENOW, RedrawWindow};
        let _ = RedrawWindow(hwnd, None, None, RDW_INVALIDATE | RDW_FRAME | RDW_ERASE | RDW_UPDATENOW);
        gdi.draw(0xA0);
        step("7. ... after RedrawWindow (frame, erase)", 0xA0);
        let _ = SetWindowPos(hwnd, None, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED);
        gdi.draw(0xB0);
        step("8. ... after SetWindowPos(FRAMECHANGED)", 0xB0);
        let _ = SetWindowPos(hwnd, None, r.left, r.top, r.right - r.left - 2, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
        let _ = SetWindowPos(hwnd, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
        gdi.draw(0xC0);
        step("9. ... after a resize and back", 0xC0);
        let _ = DestroyWindow(hwnd);
    }
}

// gpuprobe tearscan <monitor> <variant> [samples]: where on the screen a
// present lands. A thread polls the monitor's scanline (D3DKMTGetScanLine)
// with QPC times; each sample changes a full-width band of 40 rows at a
// random moment of the refresh and presents it (with DXGI_PRESENT_ALLOW_TEARING
// when the variant has "tear"), recording the scanline around the Present
// call. Run under PresentMon (--qpc_time) for when each flip happened.
// Variant as for lat, e.g. d3d11-seq-tear-max; gapN: N ms without presents
// before each sample (the first key after a pause). GPUPROBE_OUT=<file>:
// the samples go there, and the scanline trace to <file>.scan.
pub fn tearscan(monitor: &str, variant: &str, samples: usize) {
    use std::sync::atomic::{AtomicBool, Ordering};
    use windows::Wdk::Graphics::Direct3D::*;
    unsafe {
        // "comp..." variants present through the composition swapchain
        // (the app's path; it never tears), the rest through DXGI.
        let is_comp = variant.starts_with("comp");
        let swap = (!is_comp).then(|| setup(variant, monitor));
        let compw = is_comp.then(|| comp_window(monitor, variant));
        let (hwnd, output) = match (&swap, &compw) {
            (Some((h, _, o)), _) => (*h, o.clone()),
            (_, Some(c)) => (c.hwnd, c.output.clone()),
            _ => unreachable!(),
        };
        let tear = &match &swap {
            Some((_, Show::Swap { tear, .. }, _)) => *tear,
            _ => false,
        };
        // Fill `r` with gray `c` and present.
        let flip = |r: RECT, c: f32, flags: DXGI_PRESENT| match (&swap, &compw) {
            (Some((_, Show::Swap { ctx, rtv, sc, .. }, _)), _) => {
                ctx.ClearView(rtv, &[c, c, c, 1.0], Some(&[r]));
                let mut rects = [r];
                let params = DXGI_PRESENT_PARAMETERS { DirtyRectsCount: 1, pDirtyRects: rects.as_mut_ptr(), pScrollRect: std::ptr::null_mut(), pScrollOffset: std::ptr::null_mut() };
                let _ = sc.Present1(0, flags, &params);
            }
            (_, Some(cw)) => {
                comp_present(&cw.ctx, &cw.bufs, &cw.surf, &cw.mgr, Some(r), c);
            }
            _ => unreachable!(),
        };
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let mut origin = POINT::default();
        let _ = ClientToScreen(hwnd, &mut origin);
        let (whole, _) = monitor_rects(monitor);
        // The screen line of the client area's first row.
        let top_line = origin.y - whole.top;
        let od = output.GetDesc().unwrap();
        let mut open = D3DKMT_OPENADAPTERFROMGDIDISPLAYNAME { DeviceName: od.DeviceName, ..Default::default() };
        assert!(D3DKMTOpenAdapterFromGdiDisplayName(&mut open).is_ok(), "D3DKMTOpenAdapterFromGdiDisplayName");
        let (ha, src) = (open.hAdapter, open.VidPnSourceId);
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let poller = std::thread::spawn(move || {
            let mut v: Vec<(i64, u32, u8)> = Vec::with_capacity(2_000_000);
            while !stop2.load(Ordering::Relaxed) {
                let mut s = D3DKMT_GETSCANLINE { hAdapter: ha, VidPnSourceId: src, ..Default::default() };
                let t0 = qpc();
                let _ = D3DKMTGetScanLine(&mut s);
                let t1 = qpc();
                v.push(((t0 + t1) / 2, s.ScanLine, s.InVerticalBlank.0));
                let until = t1 + 100; // ~10 µs
                while qpc() < until {
                    std::hint::spin_loop();
                }
            }
            v
        });
        // The refresh period.
        let _ = output.WaitForVBlank();
        let v0 = qpc();
        for _ in 0..60 {
            let _ = output.WaitForVBlank();
        }
        let period = (qpc() - v0) as f64 / 60.0;
        println!("refresh {:.3} ms, client {}x{} from screen line {top_line}, tear {tear}", qpc_ms(period as i64), rc.right, rc.bottom);
        let band = 40;
        let mut seed = qpc() as u64 | 1;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as f64 / (1u64 << 53) as f64
        };
        let present = |y: i32, g: u32, flags: DXGI_PRESENT| -> (i64, u32, i64, u32) {
            let c = g as f32 / 255.0;
            let r = RECT { left: 0, top: y, right: rc.right, bottom: y + band };
            let scan = || {
                let mut s = D3DKMT_GETSCANLINE { hAdapter: ha, VidPnSourceId: src, ..Default::default() };
                let _ = D3DKMTGetScanLine(&mut s);
                s.ScanLine
            };
            let (t0, s0) = (qpc(), scan());
            flip(r, c, flags);
            let (t1, s1) = (qpc(), scan());
            (t0, s0, t1, s1)
        };
        // Onto the direct path: a present at every vblank for 2 s.
        let promote = (2000.0 / qpc_ms(period as i64)) as usize;
        for i in 0..promote {
            let _ = output.WaitForVBlank();
            present(rc.bottom / 2, GRAYS[i % 2], DXGI_PRESENT(0));
            pump();
        }
        let flags = if *tear { DXGI_PRESENT_ALLOW_TEARING } else { DXGI_PRESENT(0) };
        let gap: u64 = variant.split('-').find_map(|o| o.strip_prefix("gap")).and_then(|n| n.parse().ok()).unwrap_or(0);
        let mut out = Vec::new();
        for i in 0..samples {
            let until = std::time::Instant::now() + std::time::Duration::from_millis(gap);
            while std::time::Instant::now() < until {
                pump();
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let _ = output.WaitForVBlank();
            let at = qpc() + (rnd() * period) as i64;
            let y = (rnd() * (rc.bottom - band) as f64) as i32;
            while qpc() < at {
                std::hint::spin_loop();
            }
            let (t0, s0, t1, s1) = present(y, 0x30 + (i as u32 % 2) * 0x30, flags);
            out.push(format!("{i} {t0} {s0} {t1} {s1} {}", y + top_line));
            // Two refreshes apart, presenting in between to stay direct.
            for _ in 0..2 {
                let _ = output.WaitForVBlank();
                pump();
            }
        }
        stop.store(true, Ordering::Relaxed);
        let trace = poller.join().unwrap();
        let max_line = trace.iter().map(|t| t.1).max().unwrap_or(0);
        println!("{} samples, {} scanline readings, highest line {max_line}", out.len(), trace.len());
        if let Ok(path) = std::env::var("GPUPROBE_OUT") {
            let mut f = std::fs::File::create(&path).unwrap();
            use std::io::Write;
            writeln!(f, "# period_qpc {period} top_line {top_line} band {band} tear {tear}").unwrap();
            for l in &out {
                writeln!(f, "{l}").unwrap();
            }
            let mut f = std::io::BufWriter::new(std::fs::File::create(format!("{path}.scan")).unwrap());
            for (t, l, vb) in &trace {
                writeln!(f, "{t} {l} {vb}").unwrap();
            }
        }
        let _ = DestroyWindow(hwnd);
    }
}

// gpuprobe vrrrun <monitor> <variant> <seconds> <how>: present continuously
// (a bar sweeping down the window) and trace the panel's scanline, to see
// what refresh VRR really reaches, e.g. 240 Hz on battery (where the fixed
// refresh is 103 Hz). how: sync1 = Present(1) in a loop (capped at the
// panel's maximum under VRR), pace<us> = Present(0) every <us>. The first
// 2 s (getting onto the overlay) aren't counted.
pub fn vrrrun(monitor: &str, variant: &str, seconds: f64, how: &str) {
    use std::sync::atomic::{AtomicBool, Ordering};
    use windows::Wdk::Graphics::Direct3D::*;
    unsafe {
        let (hwnd, show, output) = setup(variant, monitor);
        let Show::Swap { ctx, rtv, sc, .. } = &show else { panic!("needs a swap chain variant") };
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let od = output.GetDesc().unwrap();
        let mut open = D3DKMT_OPENADAPTERFROMGDIDISPLAYNAME { DeviceName: od.DeviceName, ..Default::default() };
        assert!(D3DKMTOpenAdapterFromGdiDisplayName(&mut open).is_ok(), "D3DKMTOpenAdapterFromGdiDisplayName");
        let (ha, src) = (open.hAdapter, open.VidPnSourceId);
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        // Scan starts (leaving vertical blank) and the highest line seen.
        let poller = std::thread::spawn(move || {
            let mut starts = Vec::with_capacity(100_000);
            let (mut was, mut top) = (0u8, 0u32);
            while !stop2.load(Ordering::Relaxed) {
                let mut s = D3DKMT_GETSCANLINE { hAdapter: ha, VidPnSourceId: src, ..Default::default() };
                let t0 = qpc();
                let _ = D3DKMTGetScanLine(&mut s);
                let t1 = qpc();
                let vb = s.InVerticalBlank.0;
                if was == 1 && vb == 0 {
                    starts.push((t0 + t1) / 2);
                }
                was = vb;
                top = top.max(s.ScanLine);
                let until = t1 + 50; // ~5 us
                while qpc() < until {
                    std::hint::spin_loop();
                }
            }
            (starts, top)
        });
        let sync = (how == "sync1") as u32;
        let pace_us: Option<f64> = how.strip_prefix("pace").and_then(|n| n.parse().ok());
        let tick = pace_us.map(|us| (us / 1000.0 / qpc_ms(1)) as i64);
        let t_start = qpc();
        let t_count = t_start + (2000.0 / qpc_ms(1)) as i64;
        let t_end = t_count + (seconds * 1000.0 / qpc_ms(1)) as i64;
        let band = 60;
        let mut presents = Vec::new();
        let mut i: i64 = 0;
        loop {
            if let Some(t) = tick {
                let at = t_start + i * t;
                while qpc() < at {
                    std::hint::spin_loop();
                }
            }
            let now = qpc();
            if now >= t_end {
                break;
            }
            let y = ((i * 12) % (rc.bottom - band) as i64) as i32;
            ctx.ClearRenderTargetView(rtv, &[0.05, 0.05, 0.05, 1.0]);
            ctx.ClearView(rtv, &[0.9, 0.9, 0.9, 1.0], Some(&[RECT { left: 0, top: y, right: rc.right, bottom: y + band }]));
            let _ = sc.Present(sync, DXGI_PRESENT(0));
            if now >= t_count {
                presents.push(qpc());
            }
            i += 1;
            if i % 16 == 0 {
                pump();
            }
        }
        let mode = show.mode();
        stop.store(true, Ordering::Relaxed);
        let (starts, top) = poller.join().unwrap();
        let _ = DestroyWindow(hwnd);
        let starts: Vec<i64> = starts.into_iter().filter(|&t| t >= t_count && t < t_end).collect();
        let gaps = |v: &[i64]| -> Vec<f64> {
            let mut g: Vec<f64> = v.windows(2).map(|w| qpc_ms(w[1] - w[0])).collect();
            g.sort_by(|a, b| a.partial_cmp(b).unwrap());
            g
        };
        let pct = |g: &[f64], q: f64| g[((g.len() - 1) as f64 * q) as usize];
        let pg = gaps(&presents);
        let sg = gaps(&starts);
        let secs = seconds;
        println!("{how}: {} presents in {secs} s ({:.0}/s), interval p10/p50/p90 {:.2}/{:.2}/{:.2} ms; composition mode {mode:?}",
            presents.len(), presents.len() as f64 / secs, pct(&pg, 0.1), pct(&pg, 0.5), pct(&pg, 0.9));
        let n = |lo: f64, hi: f64| sg.iter().filter(|&&g| g >= lo && g < hi).count();
        println!("  panel: {} scans ({:.1} Hz), cycle min/p10/p50/p90/max {:.2}/{:.2}/{:.2}/{:.2}/{:.2} ms, highest line {top}",
            starts.len(), starts.len() as f64 / secs, sg[0], pct(&sg, 0.1), pct(&sg, 0.5), pct(&sg, 0.9), sg[sg.len() - 1]);
        println!("  cycles <4.5 ms (~240 Hz) {}, 4.5-6 {}, 6-9.5 {}, >=9.5 (battery fixed rate) {}", n(0.0, 4.5), n(4.5, 6.0), n(6.0, 9.5), n(9.5, 1e9));
    }
}
