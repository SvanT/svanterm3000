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

fn qpc() -> i64 {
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

// The whole monitor and its work area.
fn monitor_rects(name: &str) -> (RECT, RECT) {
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
fn output_for(name: &str) -> (IDXGIAdapter1, IDXGIOutput) {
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
        extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
            unsafe { DefWindowProcW(h, m, w, l) }
        }
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(proc), hInstance: hinst, lpszClassName: w!("gpuprobe-lat"), ..Default::default() });
        let (whole, work) = monitor_rects(monitor);
        let (r, style) = if has("fs") { (whole, WS_POPUP) } else { (work, WS_OVERLAPPEDWINDOW) };
        let ex = if base == "gdi" || has("redir") { WINDOW_EX_STYLE(0) } else { WS_EX_NOREDIRECTIONBITMAP };
        let hwnd = CreateWindowExW(ex, w!("gpuprobe-lat"), w!("SVTEST-gpuprobe-lat"), style, r.left, r.top, r.right - r.left, r.bottom - r.top, None, None, hinst, None).unwrap();
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        pump();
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
// directly and how many were.
pub fn promote(monitor: &str, phases: &str) {
    unsafe {
        let (hwnd, show, output) = setup("d3d11-seq", monitor);
        let Show::Swap { sc, .. } = &show else { unreachable!() };
        let start = qpc();
        let mut n = 0u32;
        let mut total = 0usize;
        for phase in phases.split(',') {
            let (a, b) = phase.split_once(':').unwrap();
            let count: f64 = b.parse().unwrap();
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
                    if ok && s.PresentCount == last && qpc_ms(s.SyncQPCTime - at) < 5.0 {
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
        let _ = output;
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
