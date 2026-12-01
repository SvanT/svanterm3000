// gpuprobe cs12present <monitor> <a|b> [copies] [frames] [interval ms]:
// can D3D12 present through the composition swapchain API (presentation.h)
// without a frame being shown before the GPU has finished drawing it?
//
// Each frame copies a noisy full-window texture into the buffer `copies`
// times (slow, real GPU work), clears it to its final color, signals a
// fence and presents at once, without waiting on the CPU. A thread notes
// when the GPU finished each frame (fence event, interrupt time); the API's
// independent-flip statistics say when each present was shown. A frame
// shown before its GPU work finished would have been shown half drawn.
//   a: the presentation factory on the D3D12 device, D3D12 textures as
//      buffers, nothing else.
//   b: the factory on a D3D11 device; the D3D12 textures opened in D3D11;
//      before each present the D3D11 context waits on D3D12's fence (shared).
use super::lat::{monitor_rects, output_for, qpc};
use super::*;
use windows::Win32::Graphics::CompositionSwapchain::*;
use windows::Win32::Graphics::DirectComposition::*;
use windows::Win32::System::WindowsProgramming::QueryInterruptTimePrecise;

fn transition(list: &ID3D12GraphicsCommandList, r: &ID3D12Resource, before: D3D12_RESOURCE_STATES, after: D3D12_RESOURCE_STATES) {
    let b = D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                pResource: ManuallyDrop::new(Some(r.clone())),
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    };
    unsafe {
        list.ResourceBarrier(&[b.clone()]);
        let t = ManuallyDrop::into_inner(b.Anonymous.Transition);
        drop(ManuallyDrop::into_inner(t.pResource));
    }
}

fn tex_desc(w: u32, h: u32, flags: D3D12_RESOURCE_FLAGS) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: w as u64,
        Height: h,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Flags: flags,
        ..Default::default()
    }
}

fn committed(dev: &ID3D12Device, kind: D3D12_HEAP_TYPE, flags: D3D12_HEAP_FLAGS, desc: &D3D12_RESOURCE_DESC, state: D3D12_RESOURCE_STATES) -> ID3D12Resource {
    let mut r: Option<ID3D12Resource> = None;
    unsafe { dev.CreateCommittedResource(&D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() }, flags, desc, state, None, &mut r).unwrap() };
    r.unwrap()
}

pub fn present(monitor: &str, mode: &str, copies: u32, frames: u32, interval_ms: u64) {
    unsafe {
        let (adapter, _output) = output_for(monitor);
        let hinst: HINSTANCE = GetModuleHandleW(None).unwrap().into();
        extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
            unsafe { DefWindowProcW(h, m, w, l) }
        }
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(proc), hInstance: hinst, lpszClassName: w!("gpuprobe-cs12"), ..Default::default() });
        let (_, work) = monitor_rects(monitor);
        let hwnd = CreateWindowExW(WS_EX_NOREDIRECTIONBITMAP, w!("gpuprobe-cs12"), w!("SVTEST-gpuprobe-cs12"), WS_OVERLAPPEDWINDOW, work.left, work.top, work.right - work.left, work.bottom - work.top, None, None, hinst, None).unwrap();
        let _ = ShowWindow(hwnd, SW_SHOWMAXIMIZED);
        for _ in 0..30 {
            pump();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let (w, h) = (rc.right as u32, rc.bottom as u32);

        let mut d12: Option<ID3D12Device> = None;
        D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut d12).unwrap();
        let d12 = d12.unwrap();
        let queue: ID3D12CommandQueue = d12.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() }).unwrap();
        let fence: ID3D12Fence = d12.CreateFence(0, D3D12_FENCE_FLAG_SHARED).unwrap();
        let (mut d11, mut c11) = (None, None);
        // GPUPROBE_D11FLAGS=docs: the flags Microsoft's example uses (single
        // threaded, no internal driver threading optimizations).
        let docs = std::env::var("GPUPROBE_D11FLAGS").is_ok_and(|v| v == "docs");
        let flags = if docs { D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_SINGLETHREADED | D3D11_CREATE_DEVICE_PREVENT_INTERNAL_THREADING_OPTIMIZATIONS } else { D3D11_CREATE_DEVICE_BGRA_SUPPORT };
        D3D11CreateDevice(&adapter, D3D_DRIVER_TYPE_UNKNOWN, HMODULE::default(), flags, None, D3D11_SDK_VERSION, Some(&mut d11), None, Some(&mut c11)).unwrap();
        let d11: ID3D11Device = d11.unwrap();
        let c11: ID3D11DeviceContext = c11.unwrap();

        let factory_dev: windows::core::IUnknown = if mode == "a" { d12.cast().unwrap() } else { d11.cast().unwrap() };
        let mut ptr = std::ptr::null_mut();
        CreatePresentationFactory(&factory_dev, &IPresentationFactory::IID, &mut ptr).unwrap();
        let factory = IPresentationFactory::from_raw(ptr);
        println!("mode {mode}: presentation supported {}, with independent flip {}; {w}x{h}, {copies} copies a frame", factory.IsPresentationSupported(), factory.IsPresentationSupportedWithIndependentFlip());
        let mgr = factory.CreatePresentationManager().unwrap();
        let handle = DCompositionCreateSurfaceHandle(3, None).unwrap();
        let surf = mgr.CreatePresentationSurface(handle).unwrap();
        let dc: IDCompositionDevice = DCompositionCreateDevice(&d11.cast::<IDXGIDevice>().unwrap()).unwrap();
        let target = dc.CreateTargetForHwnd(hwnd, true).unwrap();
        let visual = dc.CreateVisual().unwrap();
        visual.SetContent(&dc.CreateSurfaceFromHandle(handle).unwrap()).unwrap();
        target.SetRoot(&visual).unwrap();
        dc.Commit().unwrap();
        surf.SetAlphaMode(DXGI_ALPHA_MODE_IGNORE).unwrap();
        surf.SetColorSpace(DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709).unwrap();
        surf.SetSourceRect(&RECT { left: 0, top: 0, right: w as i32, bottom: h as i32 }).unwrap();
        mgr.EnablePresentStatisticsKind(PresentStatisticsKind_IndependentFlipFrame, 1).unwrap();
        mgr.EnablePresentStatisticsKind(PresentStatisticsKind_CompositionFrame, 1).unwrap();
        mgr.EnablePresentStatisticsKind(PresentStatisticsKind_PresentStatus, 1).unwrap();

        // Two noisy textures to copy from (noise: no compression shortcut).
        let pitch = (w * 4 + 255) & !255;
        let upload = committed(&d12, D3D12_HEAP_TYPE_UPLOAD, D3D12_HEAP_FLAG_NONE, &D3D12_RESOURCE_DESC { Dimension: D3D12_RESOURCE_DIMENSION_BUFFER, Width: (pitch * h) as u64, Height: 1, DepthOrArraySize: 1, MipLevels: 1, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR, ..Default::default() }, D3D12_RESOURCE_STATE_GENERIC_READ);
        let mut p = std::ptr::null_mut();
        upload.Map(0, None, Some(&mut p)).unwrap();
        let mut x = 0x9E3779B97F4A7C15u64;
        for i in 0..(pitch * h / 8) as usize {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *(p as *mut u64).add(i) = x;
        }
        upload.Unmap(0, None);
        let scratch: Vec<ID3D12Resource> = (0..2).map(|_| committed(&d12, D3D12_HEAP_TYPE_DEFAULT, D3D12_HEAP_FLAG_NONE, &tex_desc(w, h, D3D12_RESOURCE_FLAG_NONE), D3D12_RESOURCE_STATE_COPY_DEST)).collect();
        let allocs: Vec<ID3D12CommandAllocator> = (0..4).map(|_| d12.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap()).collect();
        let list: ID3D12GraphicsCommandList = d12.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocs[0], None).unwrap();
        for s in &scratch {
            let d = D3D12_TEXTURE_COPY_LOCATION { pResource: ManuallyDrop::new(Some(s.clone())), Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX, Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 } };
            let src = D3D12_TEXTURE_COPY_LOCATION {
                pResource: ManuallyDrop::new(Some(upload.clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT { Offset: 0, Footprint: D3D12_SUBRESOURCE_FOOTPRINT { Format: DXGI_FORMAT_B8G8R8A8_UNORM, Width: w, Height: h, Depth: 1, RowPitch: pitch } } },
            };
            list.CopyTextureRegion(&d, 0, 0, 0, &src, None);
            drop(ManuallyDrop::into_inner(d.pResource));
            drop(ManuallyDrop::into_inner(src.pResource));
            transition(&list, s, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE);
        }
        list.Close().unwrap();
        queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
        let mut value = 1u64;
        queue.Signal(&fence, value).unwrap();
        let ev = CreateEventW(None, false, false, None).unwrap();
        fence.SetEventOnCompletion(value, ev).unwrap();
        WaitForSingleObject(ev, 5000);

        // The buffers: displayable, shared D3D12 textures.
        let heap = D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV, NumDescriptors: 3, ..Default::default() };
        let rtvs: ID3D12DescriptorHeap = d12.CreateDescriptorHeap(&heap).unwrap();
        let rtv_size = d12.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV) as usize;
        let mut bufs = Vec::new();
        let fence11 = if mode == "b" || mode == "d11" {
            let fh = d12.CreateSharedHandle(&fence, None, 0x10000000, None).unwrap(); // GENERIC_ALL
            let mut f11: Option<ID3D11Fence> = None;
            d11.cast::<ID3D11Device5>().unwrap().OpenSharedFence(fh, &mut f11).unwrap();
            f11
        } else {
            None
        };
        for i in 0..3 {
            let tex = committed(&d12, D3D12_HEAP_TYPE_DEFAULT, D3D12_HEAP_FLAG_SHARED | D3D12_HEAP_FLAG_ALLOW_DISPLAY, &tex_desc(w, h, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET), D3D12_RESOURCE_STATE_COMMON);
            let rtv = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: rtvs.GetCPUDescriptorHandleForHeapStart().ptr + i * rtv_size };
            d12.CreateRenderTargetView(&tex, None, rtv);
            let (pb, t11) = if mode == "a" {
                (mgr.AddBufferFromResource(&tex).unwrap(), None)
            } else {
                let th = d12.CreateSharedHandle(&tex, None, 0x10000000, None).unwrap();
                let t11: ID3D11Texture2D = d11.cast::<ID3D11Device1>().unwrap().OpenSharedResource1(th).unwrap();
                (mgr.AddBufferFromResource(&t11).unwrap(), Some(t11))
            };
            let rtv11 = t11.as_ref().map(|t| {
                let mut v = None;
                d11.CreateRenderTargetView(t, None, Some(&mut v)).unwrap();
                v.unwrap()
            });
            bufs.push((tex, rtv, pb, t11, rtv11));
        }

        // d11: the same work drawn by D3D11 itself (noisy D3D11 textures).
        let scratch11: Vec<ID3D11Texture2D> = if mode == "d11" {
            let mut x = 0x2545F4914F6CDD1Du64;
            let noise: Vec<u32> = (0..(w * h) as usize).map(|_| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x as u32 }).collect();
            (0..2).map(|_| {
                let desc = D3D11_TEXTURE2D_DESC { Width: w, Height: h, MipLevels: 1, ArraySize: 1, Format: DXGI_FORMAT_B8G8R8A8_UNORM, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Usage: D3D11_USAGE_DEFAULT, BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32, CPUAccessFlags: 0, MiscFlags: 0 };
                let data = D3D11_SUBRESOURCE_DATA { pSysMem: noise.as_ptr() as *const _, SysMemPitch: w * 4, SysMemSlicePitch: 0 };
                let mut t = None;
                d11.CreateTexture2D(&desc, Some(&data), Some(&mut t)).unwrap();
                t.unwrap()
            }).collect()
        } else {
            Vec::new()
        };
        // When the GPU finished each frame's work (QPC: the API's displayed times
        // are QPC ticks too; 10 MHz here, checked below).
        let done = std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::<u64, u64>::new()));
        let watcher = {
            let (fence, done) = (fence.clone(), done.clone());
            let first = value + 1;
            let last = value + frames as u64;
            std::thread::spawn(move || {
                let ev = CreateEventW(None, false, false, None).unwrap();
                for v in first..=last {
                    fence.SetEventOnCompletion(v, ev).unwrap();
                    if WaitForSingleObject(ev, 10000) != WAIT_OBJECT_0 {
                        break;
                    }
                    done.lock().unwrap().insert(v, qpc() as u64);
                }
            })
        };
        let mut shown: std::collections::HashMap<u64, (char, u64)> = std::collections::HashMap::new();
        let mut status: std::collections::HashMap<u64, i32> = std::collections::HashMap::new();
        let drain = |shown: &mut std::collections::HashMap<u64, (char, u64)>, status: &mut std::collections::HashMap<u64, i32>| {
            while let Ok(st) = mgr.GetNextPresentStatistics() {
                let id = st.GetPresentId();
                let k = st.GetKind();
                if k == PresentStatisticsKind_IndependentFlipFrame {
                    let s: IIndependentFlipFramePresentStatistics = st.cast().unwrap();
                    shown.insert(id, ('H', s.GetDisplayedTime().value));
                } else if k == PresentStatisticsKind_CompositionFrame {
                    shown.entry(id).or_insert(('C', 0));
                } else if k == PresentStatisticsKind_PresentStatus {
                    let s: IPresentStatusPresentStatistics = st.cast().unwrap();
                    status.insert(id, s.GetPresentStatus().0);
                }
            }
        };
        // (present id, fence value, interrupt time of the Present call, CPU µs in SetBuffer + Present)
        let mut sent: Vec<(u64, u64, u64, f64)> = Vec::new();
        let mut waits = 0u32;
        for i in 0..frames {
            let t = std::time::Instant::now();
            let bi = loop {
                if let Some(bi) = (0..bufs.len()).find(|&b| bufs[b].2.IsAvailable().unwrap_or(0) != 0) {
                    break bi;
                }
                waits += 1;
                std::thread::sleep(std::time::Duration::from_micros(200));
            };
            let (tex, rtv, pb, t11, rtv11) = &bufs[bi];
            let g = [0.125, 0.25][(i % 2) as usize];
            if mode == "d11" {
                for k in 0..copies {
                    c11.CopyResource(t11.as_ref().unwrap(), &scratch11[(k % 2) as usize]);
                }
                c11.ClearRenderTargetView(rtv11.as_ref().unwrap(), &[g, g, g, 1.0]);
                value += 1;
                c11.cast::<ID3D11DeviceContext4>().unwrap().Signal(fence11.as_ref().unwrap(), value).unwrap();
                let c0 = std::time::Instant::now();
                surf.SetBuffer(pb).unwrap();
                let id = mgr.GetNextPresentId();
                let at = qpc() as u64;
                mgr.Present().unwrap();
                sent.push((id, value, at, c0.elapsed().as_secs_f64() * 1e6));
                while t.elapsed() < std::time::Duration::from_millis(interval_ms) {
                    drain(&mut shown, &mut status);
                    pump();
                    std::thread::sleep(std::time::Duration::from_micros(500));
                }
                continue;
            }
            let a = &allocs[(i % 4) as usize];
            // The allocator was last used 4 frames ago: make sure that's done.
            if value >= 4 && fence.GetCompletedValue() < value - 3 {
                fence.SetEventOnCompletion(value - 3, ev).unwrap();
                WaitForSingleObject(ev, 5000);
            }
            a.Reset().unwrap();
            list.Reset(a, None).unwrap();
            transition(&list, tex, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST);
            for k in 0..copies {
                list.CopyResource(tex, &scratch[(k % 2) as usize]);
            }
            transition(&list, tex, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_RENDER_TARGET);
            list.ClearRenderTargetView(*rtv, &[g, g, g, 1.0], None);
            transition(&list, tex, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COMMON);
            list.Close().unwrap();
            queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
            value += 1;
            queue.Signal(&fence, value).unwrap();
            let c0 = std::time::Instant::now();
            if let Some(f11) = &fence11 {
                c11.cast::<ID3D11DeviceContext4>().unwrap().Wait(f11, value).unwrap();
            }
            surf.SetBuffer(pb).unwrap();
            let id = mgr.GetNextPresentId();
            let at = qpc() as u64;
            mgr.Present().unwrap();
            sent.push((id, value, at, c0.elapsed().as_secs_f64() * 1e6));
            while t.elapsed() < std::time::Duration::from_millis(interval_ms) {
                drain(&mut shown, &mut status);
                pump();
                std::thread::sleep(std::time::Duration::from_micros(500));
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
        drain(&mut shown, &mut status);
        let _ = watcher.join();
        let done = done.lock().unwrap();
        let (mut early, mut hflip, mut comp, mut none) = (0, 0, 0, 0);
        let mut gpu_ms = Vec::new();
        let mut after_done = Vec::new();
        let mut pattern = String::new();
        for &(id, v, at, _) in &sent {
            let d = done.get(&v).copied();
            if let Some(d) = d {
                gpu_ms.push((d as f64 - at as f64) / 1e4);
            }
            match shown.get(&id) {
                Some(&('H', disp)) => {
                    hflip += 1;
                    match d {
                        Some(d) if disp < d => {
                            early += 1;
                            pattern.push('!');
                        }
                        Some(d) => {
                            after_done.push((disp as f64 - d as f64) / 1e4);
                            pattern.push('H');
                        }
                        None => pattern.push('?'),
                    }
                }
                Some(_) => {
                    comp += 1;
                    pattern.push('C');
                }
                None => {
                    none += 1;
                    pattern.push(match status.get(&id) {
                        Some(1) => 's', // skipped
                        Some(2) => 'x', // canceled
                        _ => '.',
                    });
                }
            }
        }
        let med = |v: &mut Vec<f64>| -> f64 {
            v.sort_by(|a, b| a.partial_cmp(b).unwrap());
            if v.is_empty() { f64::NAN } else { v[v.len() / 2] }
        };
        let mut cpu: Vec<f64> = sent.iter().map(|s| s.3).collect();
        let mut from_present: Vec<f64> = sent.iter().filter_map(|&(id, _, at, _)| match shown.get(&id) {
            Some(&('H', disp)) => Some((disp as f64 - at as f64) / 1e4),
            _ => None,
        }).collect();
        let raw: Vec<String> = sent.iter().take(8).map(|&(id, _, at, _)| format!("{at}->{:?}", shown.get(&id).map(|s| s.1))).collect();
        let bi = QueryInterruptTimePrecise();
        let ub = windows::Win32::System::WindowsProgramming::QueryUnbiasedInterruptTimePrecise();
        let mut qpc_now = 0i64;
        let _ = windows::Win32::System::Performance::QueryPerformanceCounter(&mut qpc_now);
        println!("  QPC frequency {} Hz (must be 10 MHz for these ms figures)", { let mut f = 0i64; let _ = windows::Win32::System::Performance::QueryPerformanceFrequency(&mut f); f });
        println!("  clocks now: interrupt {bi}, unbiased {ub} (diff {:.2} ms), QPC {qpc_now}", (bi as f64 - ub as f64) / 1e4);
        println!("  present call -> shown p50 {:.2} ms (interrupt time; first: {})", med(&mut from_present), raw.join(" "));
        println!("  {pattern}");
        println!(
            "  {} frames: {hflip} independent flip, {comp} composed, {none} without statistics; SHOWN BEFORE THE GPU FINISHED: {early}",
            sent.len()
        );
        println!(
            "  GPU work after the Present call p50 {:.2} ms; shown after the GPU finished p50 {:.2} ms, max {:.2}; SetBuffer+Present CPU p50 {:.0} us; waits for a free buffer {waits}",
            med(&mut gpu_ms),
            med(&mut after_done.clone()),
            after_done.iter().cloned().fold(f64::NAN, f64::max),
            med(&mut cpu)
        );
        let _ = DestroyWindow(hwnd);
    }
}

// A window shown through a composition swapchain surface, drawn by a D3D11
// device made with the flags Microsoft's example uses.
struct CompWin {
    hwnd: HWND,
    dev: ID3D11Device,
    ctx: ID3D11DeviceContext,
    mgr: IPresentationManager,
    surf: IPresentationSurface,
    _dc: (IDCompositionDevice, IDCompositionTarget, IDCompositionVisual),
    bufs: Vec<(ID3D11Texture2D, ID3D11RenderTargetView, IPresentationBuffer)>,
    size: (u32, u32),
    shown: std::collections::HashMap<u64, char>,
}

impl CompWin {
    unsafe fn new(r: RECT, adapter: &IDXGIAdapter1) -> CompWin {
        unsafe {
            let hinst: HINSTANCE = GetModuleHandleW(None).unwrap().into();
            extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
                unsafe { DefWindowProcW(h, m, w, l) }
            }
            RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(proc), hInstance: hinst, lpszClassName: w!("gpuprobe-csmulti"), ..Default::default() });
            let hwnd = CreateWindowExW(WS_EX_NOREDIRECTIONBITMAP, w!("gpuprobe-csmulti"), w!("SVTEST-gpuprobe-csmulti"), WS_OVERLAPPEDWINDOW, r.left, r.top, r.right - r.left, r.bottom - r.top, None, None, hinst, None).unwrap();
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let (mut dev, mut ctx) = (None, None);
            D3D11CreateDevice(adapter, D3D_DRIVER_TYPE_UNKNOWN, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_SINGLETHREADED | D3D11_CREATE_DEVICE_PREVENT_INTERNAL_THREADING_OPTIMIZATIONS, None, D3D11_SDK_VERSION, Some(&mut dev), None, Some(&mut ctx)).unwrap();
            let (dev, ctx): (ID3D11Device, ID3D11DeviceContext) = (dev.unwrap(), ctx.unwrap());
            let mut ptr = std::ptr::null_mut();
            CreatePresentationFactory(&dev, &IPresentationFactory::IID, &mut ptr).unwrap();
            let mgr = IPresentationFactory::from_raw(ptr).CreatePresentationManager().unwrap();
            mgr.EnablePresentStatisticsKind(PresentStatisticsKind_IndependentFlipFrame, 1).unwrap();
            mgr.EnablePresentStatisticsKind(PresentStatisticsKind_CompositionFrame, 1).unwrap();
            let handle = DCompositionCreateSurfaceHandle(3, None).unwrap();
            let surf = mgr.CreatePresentationSurface(handle).unwrap();
            surf.SetAlphaMode(DXGI_ALPHA_MODE_IGNORE).unwrap();
            surf.SetColorSpace(DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709).unwrap();
            let dc: IDCompositionDevice = DCompositionCreateDevice(&dev.cast::<IDXGIDevice>().unwrap()).unwrap();
            let target = dc.CreateTargetForHwnd(hwnd, true).unwrap();
            let visual = dc.CreateVisual().unwrap();
            visual.SetContent(&dc.CreateSurfaceFromHandle(handle).unwrap()).unwrap();
            target.SetRoot(&visual).unwrap();
            dc.Commit().unwrap();
            let mut w = CompWin { hwnd, dev, ctx, mgr, surf, _dc: (dc, target, visual), bufs: Vec::new(), size: (0, 0), shown: Default::default() };
            w.fit();
            w
        }
    }

    // Buffers the size of the client area (made again when it changed).
    // Returns the ms it took, if it had to.
    unsafe fn fit(&mut self) -> Option<f64> {
        unsafe {
            let mut rc = RECT::default();
            let _ = GetClientRect(self.hwnd, &mut rc);
            let size = (rc.right.max(1) as u32, rc.bottom.max(1) as u32);
            if size == self.size {
                return None;
            }
            let t = std::time::Instant::now();
            self.bufs.clear();
            for _ in 0..3 {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: size.0,
                    Height: size.1,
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
                self.dev.CreateTexture2D(&desc, None, Some(&mut tex)).unwrap();
                let tex = tex.unwrap();
                let mut rtv = None;
                self.dev.CreateRenderTargetView(&tex, None, Some(&mut rtv)).unwrap();
                let pb = self.mgr.AddBufferFromResource(&tex).unwrap();
                self.bufs.push((tex, rtv.unwrap(), pb));
            }
            self.surf.SetSourceRect(&RECT { left: 0, top: 0, right: size.0 as i32, bottom: size.1 as i32 }).unwrap();
            self.size = size;
            Some(t.elapsed().as_secs_f64() * 1000.0)
        }
    }

    // Draws the whole buffer one gray and presents it (waits up to 50 ms for
    // a free buffer); the present ID, 0 if none was free.
    unsafe fn present(&mut self, g: u32) -> u64 {
        unsafe {
            let t = std::time::Instant::now();
            while t.elapsed() < std::time::Duration::from_millis(50) {
                if let Some(b) = self.bufs.iter().find(|b| b.2.IsAvailable().unwrap_or(0) != 0) {
                    let c = g as f32 / 255.0;
                    self.ctx.ClearRenderTargetView(&b.1, &[c, c, c, 1.0]);
                    self.surf.SetBuffer(&b.2).unwrap();
                    let id = self.mgr.GetNextPresentId();
                    self.mgr.Present().unwrap();
                    return id;
                }
                std::thread::sleep(std::time::Duration::from_micros(200));
            }
            0
        }
    }

    unsafe fn drain(&mut self) {
        unsafe {
            while let Ok(st) = self.mgr.GetNextPresentStatistics() {
                let id = st.GetPresentId();
                let k = st.GetKind();
                if k == PresentStatisticsKind_IndependentFlipFrame {
                    self.shown.insert(id, 'H');
                } else if k == PresentStatisticsKind_CompositionFrame {
                    self.shown.entry(id).or_insert('C');
                }
            }
        }
    }

    // The screen's gray at a point of the client area.
    unsafe fn screen_gray(&self, x: i32, y: i32) -> u32 {
        unsafe {
            let mut p = POINT { x, y };
            let _ = ClientToScreen(self.hwnd, &mut p);
            let dc = GetDC(None);
            let c = GetPixel(dc, p.x, p.y).0 & 0xff;
            ReleaseDC(None, dc);
            c
        }
    }
}

// Presents every window at ~60 Hz for `ms`, gray `g`; per window the
// pattern of what Windows reported (H independent flip, C composed, . none).
unsafe fn run(wins: &mut [&mut CompWin], ms: u64, g: u32) -> Vec<String> {
    unsafe {
        let mut ids: Vec<Vec<u64>> = vec![Vec::new(); wins.len()];
        let t = std::time::Instant::now();
        while t.elapsed() < std::time::Duration::from_millis(ms) {
            let f = std::time::Instant::now();
            for (i, w) in wins.iter_mut().enumerate() {
                ids[i].push(w.present(g));
            }
            while f.elapsed() < std::time::Duration::from_millis(16) {
                for w in wins.iter_mut() {
                    w.drain();
                }
                pump();
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        let mut out = Vec::new();
        for (i, w) in wins.iter_mut().enumerate() {
            w.drain();
            out.push(ids[i].iter().map(|id| *w.shown.get(id).unwrap_or(&'.')).collect());
        }
        out
    }
}

// gpuprobe csmulti <monitor> [other monitor]: a composition swapchain
// window resized through several sizes and a quick drag, two such windows
// side by side, and (with another monitor given) moved there.
pub fn csmulti(monitor: &str, other: Option<&str>) {
    unsafe {
        let (adapter, _) = output_for(monitor);
        let (_, work) = monitor_rects(monitor);
        let mut a = CompWin::new(RECT { left: work.left, top: work.top, right: work.left + 1200, bottom: work.top + 800 }, &adapter);
        let p = run(&mut [&mut a], 600, 0x30);
        println!("  start {}x{}: {}", a.size.0, a.size.1, p[0]);
        let sizes = [(900, 600), (1700, 1100), (640, 480), (work.right - work.left, work.bottom - work.top)];
        for (i, &(w, h)) in sizes.iter().enumerate() {
            let _ = SetWindowPos(a.hwnd, None, work.left, work.top, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
            pump();
            let ms = a.fit();
            let g = 0x40 + 0x10 * i as u32;
            let p = run(&mut [&mut a], 500, g);
            let (cw, ch) = (a.size.0 as i32, a.size.1 as i32);
            println!(
                "  resized to {}x{} (buffers remade in {:.2} ms): {}; screen at the far corner 0x{:02X}, middle 0x{:02X} (want 0x{g:02X})",
                a.size.0, a.size.1, ms.unwrap_or(0.0), p[0], a.screen_gray(cw - 4, ch - 4), a.screen_gray(cw / 2, ch / 2)
            );
        }
        // A drag: 25 sizes 30 ms apart, a frame after each.
        let t = std::time::Instant::now();
        let mut remake = Vec::new();
        for i in 0..25 {
            let _ = SetWindowPos(a.hwnd, None, work.left, work.top, 900 + i * 24, 600 + i * 16, SWP_NOZORDER | SWP_NOACTIVATE);
            pump();
            remake.push(a.fit().unwrap_or(0.0));
            a.present(0x90);
            std::thread::sleep(std::time::Duration::from_millis(30));
            a.drain();
        }
        let p = run(&mut [&mut a], 500, 0xA0);
        let (cw, ch) = (a.size.0 as i32, a.size.1 as i32);
        remake.sort_by(|x, y| x.partial_cmp(y).unwrap());
        println!(
            "  drag of 25 sizes in {:.0} ms (buffers remade p50 {:.2} ms, max {:.2}), then: {}; far corner 0x{:02X} (want 0xA0)",
            t.elapsed().as_secs_f64() * 1000.0, remake[remake.len() / 2], remake[remake.len() - 1], p[0], a.screen_gray(cw - 4, ch - 4)
        );
        // Two windows side by side.
        let half = (work.right - work.left) / 2;
        let _ = SetWindowPos(a.hwnd, None, work.left, work.top, half, work.bottom - work.top, SWP_NOZORDER | SWP_NOACTIVATE);
        pump();
        a.fit();
        let mut b = CompWin::new(RECT { left: work.left + half, top: work.top, right: work.right, bottom: work.bottom }, &adapter);
        let p = run(&mut [&mut a, &mut b], 1500, 0xB0);
        println!("  two windows side by side:\n    {}\n    {}", p[0], p[1]);
        let _ = DestroyWindow(b.hwnd);
        drop(b);
        if let Some(other) = other {
            let (_, w2) = monitor_rects(other);
            let _ = SetWindowPos(a.hwnd, None, w2.left, w2.top, (w2.right - w2.left) * 2 / 3, (w2.bottom - w2.top) * 2 / 3, SWP_NOZORDER | SWP_NOACTIVATE);
            pump();
            let ms = a.fit();
            let p = run(&mut [&mut a], 1000, 0xC0);
            let (cw, ch) = (a.size.0 as i32, a.size.1 as i32);
            println!("  moved to {other} ({}x{}, buffers remade in {:.2} ms): {}; far corner 0x{:02X} (want 0xC0)", a.size.0, a.size.1, ms.unwrap_or(0.0), p[0], a.screen_gray(cw - 4, ch - 4));
            let _ = SetWindowPos(a.hwnd, None, work.left, work.top, 1200, 800, SWP_NOZORDER | SWP_NOACTIVATE);
            pump();
            let ms = a.fit();
            let p = run(&mut [&mut a], 1000, 0xD0);
            println!("  moved back to {monitor} (buffers remade in {:.2} ms): {}", ms.unwrap_or(0.0), p[0]);
        }
        let _ = DestroyWindow(a.hwnd);
    }
}

// gpuprobe cssize <monitor> <w> <h> [seconds]: a composition swapchain
// window of that size (top left of the work area) presenting at ~60 Hz:
// when, if ever, Windows shows it by independent flip.
pub fn cssize(monitor: &str, w: i32, h: i32, secs: u64) {
    unsafe {
        let (adapter, _) = output_for(monitor);
        let (_, work) = monitor_rects(monitor);
        let mut a = CompWin::new(RECT { left: work.left, top: work.top, right: work.left + w, bottom: work.top + h }, &adapter);
        let p = run(&mut [&mut a], secs * 1000, 0x50);
        let first = p[0].find('H');
        let n = p[0].matches('H').count();
        println!("  {}x{} client on {monitor}, {} presents: first direct at {:?}, {} direct; last 40: {}", a.size.0, a.size.1, p[0].len(), first, n, &p[0][p[0].len().saturating_sub(40)..]);
        let _ = DestroyWindow(a.hwnd);
    }
}
