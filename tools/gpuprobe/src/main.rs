// gpuprobe <api> [adapter] [monitor]
//
// Opens a window filling a monitor's work area (without taking focus),
// brings up one graphics API, clears the window once and shows it, and
// prints one tab-separated line: how long each stage took from process
// creation, and the memory and threads it left behind. Run it in a fresh
// process per sample (run.ps1 does): what's measured is mostly loading
// drivers.
//
//   api:     none | gdi | d3d11 | d2d | d3d12 | gl | vulkan
//   adapter: default | nvidia | amd | warp (d3d11 and d2d only)
//   monitor: the end of a monitor's device name (DISPLAY1); default primary
use ash::vk;
mod cs12;
mod hold;
mod lat;
mod nvprofile;

use std::ffi::CStr;
use std::mem::ManuallyDrop;
use std::time::Instant;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Graphics::OpenGL::*;
use windows::Win32::System::Diagnostics::ToolHelp::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::ProcessStatus::*;
use windows::Win32::System::SystemInformation::GetSystemTimePreciseAsFileTime;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

const CLEAR: [f32; 4] = [0.1, 0.1, 0.1, 1.0];

fn ft(f: FILETIME) -> u64 {
    (f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64
}

// Milliseconds since the process was created.
fn since_start() -> f64 {
    unsafe {
        let (mut c, mut e, mut k, mut u) = Default::default();
        let _ = GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u);
        (ft(GetSystemTimePreciseAsFileTime()) - ft(c)) as f64 / 10_000.0
    }
}

fn pump() {
    unsafe {
        let mut m = MSG::default();
        while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&m);
            DispatchMessageW(&m);
        }
    }
}

fn monitor_work_area(name: &str) -> Option<RECT> {
    unsafe extern "system" fn each(m: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
        unsafe {
            let (name, out) = &mut *(data.0 as *mut (&str, Option<RECT>));
            let mut info = MONITORINFOEXW::default();
            info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
            if GetMonitorInfoW(m, &mut info.monitorInfo as *mut MONITORINFO).as_bool() {
                let dev = String::from_utf16_lossy(&info.szDevice);
                if dev.trim_end_matches(char::from(0)).ends_with(*name) {
                    *out = Some(info.monitorInfo.rcWork);
                    return BOOL(0);
                }
            }
            BOOL(1)
        }
    }
    let mut data: (&str, Option<RECT>) = (name, None);
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(each), LPARAM(&mut data as *mut _ as isize));
    }
    data.1
}

fn window(monitor: Option<&str>) -> (HWND, u32, u32) {
    unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None).unwrap().into();
        extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
            unsafe { DefWindowProcW(h, m, w, l) }
        }
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(proc), hInstance: hinst, lpszClassName: w!("gpuprobe"), style: CS_OWNDC, ..Default::default() });
        let r = monitor.and_then(monitor_work_area).unwrap_or(RECT { left: 0, top: 0, right: 1600, bottom: 1000 });
        let hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), w!("gpuprobe"), w!("SVTEST-gpuprobe"), WS_OVERLAPPEDWINDOW, r.left, r.top, r.right - r.left, r.bottom - r.top, None, None, Some(hinst), None).unwrap();
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        pump();
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        (hwnd, rc.right as u32, rc.bottom as u32)
    }
}

fn threads() -> usize {
    unsafe {
        let pid = GetCurrentProcessId();
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0).unwrap();
        let mut e = THREADENTRY32 { dwSize: std::mem::size_of::<THREADENTRY32>() as u32, ..Default::default() };
        let mut n = 0;
        let mut ok = Thread32First(snap, &mut e).is_ok();
        while ok {
            n += (e.th32OwnerProcessID == pid) as usize;
            ok = Thread32Next(snap, &mut e).is_ok();
        }
        let _ = CloseHandle(snap);
        n
    }
}

fn memory() -> (f64, f64) {
    unsafe {
        let mut c = PROCESS_MEMORY_COUNTERS_EX::default();
        c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        let _ = GetProcessMemoryInfo(GetCurrentProcess(), &mut c as *mut _ as *mut PROCESS_MEMORY_COUNTERS, c.cb);
        let mb = |b: usize| b as f64 / 1048576.0;
        (mb(c.WorkingSetSize), mb(c.PrivateUsage))
    }
}

// The DXGI adapter by vendor, and its name.
fn adapter(which: &str) -> (Option<IDXGIAdapter>, String) {
    let vendor = match which {
        "nvidia" => 0x10de,
        "amd" => 0x1002,
        _ => return (None, which.into()),
    };
    unsafe {
        let f: IDXGIFactory1 = CreateDXGIFactory1().unwrap();
        let mut i = 0;
        while let Ok(a) = f.EnumAdapters1(i) {
            let d = a.GetDesc1().unwrap();
            if d.VendorId == vendor {
                let name = String::from_utf16_lossy(&d.Description).trim_end_matches(char::from(0)).to_string();
                return (Some(a.cast().unwrap()), name);
            }
            i += 1;
        }
    }
    panic!("no {which} adapter")
}

fn swap_desc(w: u32, h: u32) -> DXGI_SWAP_CHAIN_DESC1 {
    DXGI_SWAP_CHAIN_DESC1 {
        Width: w,
        Height: h,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 2,
        Scaling: DXGI_SCALING_NONE,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
        AlphaMode: DXGI_ALPHA_MODE_IGNORE,
        ..Default::default()
    }
}

// Stage times (ms since process start) as each one ends.
struct Times {
    device: f64,
    swap: f64,
    frame: f64,
}

fn d3d11_device(which: &str, flags: D3D11_CREATE_DEVICE_FLAG) -> (ID3D11Device, ID3D11DeviceContext, String) {
    let (a, mut name) = adapter(which);
    let driver = match (&a, which) {
        (Some(_), _) => D3D_DRIVER_TYPE_UNKNOWN,
        (None, "warp") => D3D_DRIVER_TYPE_WARP,
        _ => D3D_DRIVER_TYPE_HARDWARE,
    };
    let (mut dev, mut ctx) = (None, None);
    unsafe {
        D3D11CreateDevice(a.as_ref(), driver, HMODULE::default(), flags, None, D3D11_SDK_VERSION, Some(&mut dev), None, Some(&mut ctx)).unwrap();
        let dev: ID3D11Device = dev.unwrap();
        if a.is_none() {
            let d = dev.cast::<IDXGIDevice>().unwrap().GetAdapter().unwrap().GetDesc().unwrap();
            name = String::from_utf16_lossy(&d.Description).trim_end_matches(char::from(0)).to_string();
        }
        (dev, ctx.unwrap(), name)
    }
}

fn d3d11(hwnd: HWND, w: u32, h: u32, which: &str) -> (Times, String) {
    unsafe {
        let (dev, ctx, name) = d3d11_device(which, D3D11_CREATE_DEVICE_FLAG(0));
        let device = since_start();
        let f: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).unwrap();
        let sc = f.CreateSwapChainForHwnd(&dev, hwnd, &swap_desc(w, h), None, None).unwrap();
        let swap = since_start();
        let bb: ID3D11Texture2D = sc.GetBuffer(0).unwrap();
        let mut rtv = None;
        dev.CreateRenderTargetView(&bb, None, Some(&mut rtv)).unwrap();
        ctx.ClearRenderTargetView(rtv.as_ref().unwrap(), &CLEAR);
        sc.Present(1, DXGI_PRESENT(0)).ok().unwrap();
        (Times { device, swap, frame: since_start() }, name)
    }
}

fn d2d(hwnd: HWND, w: u32, h: u32, which: &str) -> (Times, String) {
    unsafe {
        let (dev, _ctx, name) = d3d11_device(which, D3D11_CREATE_DEVICE_BGRA_SUPPORT);
        let f: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).unwrap();
        let d2dev = f.CreateDevice(&dev.cast::<IDXGIDevice>().unwrap()).unwrap();
        let dc = d2dev.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE).unwrap();
        let device = since_start();
        let xf: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).unwrap();
        let sc = xf.CreateSwapChainForHwnd(&dev, hwnd, &swap_desc(w, h), None, None).unwrap();
        let surf: IDXGISurface = sc.GetBuffer(0).unwrap();
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_IGNORE },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
            colorContext: ManuallyDrop::new(None),
        };
        let bmp = dc.CreateBitmapFromDxgiSurface(&surf, Some(&props)).unwrap();
        dc.SetTarget(&bmp);
        let swap = since_start();
        let dw: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).unwrap();
        let tf = dw.CreateTextFormat(w!("Consolas"), None, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, 20.0, w!("en-us")).unwrap();
        let brush = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 0.9, g: 0.9, b: 0.9, a: 1.0 }, None).unwrap();
        dc.BeginDraw();
        dc.Clear(Some(&D2D1_COLOR_F { r: CLEAR[0], g: CLEAR[1], b: CLEAR[2], a: 1.0 }));
        let text: Vec<u16> = "gpuprobe: Direct2D".encode_utf16().collect();
        dc.DrawText(&text, &tf, &D2D_RECT_F { left: 10.0, top: 10.0, right: 600.0, bottom: 60.0 }, &brush, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
        dc.EndDraw(None, None).unwrap();
        sc.Present(1, DXGI_PRESENT(0)).ok().unwrap();
        (Times { device, swap, frame: since_start() }, name)
    }
}

fn d3d12(hwnd: HWND, w: u32, h: u32, which: &str) -> (Times, String) {
    unsafe {
        let (a, name) = adapter(which);
        let mut dev: Option<ID3D12Device> = None;
        D3D12CreateDevice(a.as_ref().map(|a| a.cast::<IUnknown>().unwrap()).as_ref(), D3D_FEATURE_LEVEL_11_0, &mut dev).unwrap();
        let dev = dev.unwrap();
        let q: ID3D12CommandQueue = dev.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() }).unwrap();
        let device = since_start();
        let f: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).unwrap();
        let sc: IDXGISwapChain3 = f.CreateSwapChainForHwnd(&q, hwnd, &swap_desc(w, h), None, None).unwrap().cast().unwrap();
        let swap = since_start();
        let heap: ID3D12DescriptorHeap = dev.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV, NumDescriptors: 1, ..Default::default() }).unwrap();
        let rtv = heap.GetCPUDescriptorHandleForHeapStart();
        let buf: ID3D12Resource = sc.GetBuffer(sc.GetCurrentBackBufferIndex()).unwrap();
        dev.CreateRenderTargetView(&buf, None, rtv);
        let alloc: ID3D12CommandAllocator = dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
        let list: ID3D12GraphicsCommandList = dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None).unwrap();
        let barrier = |before, after| D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    pResource: ManuallyDrop::new(Some(buf.clone())),
                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    StateBefore: before,
                    StateAfter: after,
                }),
            },
        };
        list.ResourceBarrier(&[barrier(D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_RENDER_TARGET)]);
        list.ClearRenderTargetView(rtv, &CLEAR, None);
        list.ResourceBarrier(&[barrier(D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_PRESENT)]);
        list.Close().unwrap();
        q.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
        sc.Present(1, DXGI_PRESENT(0)).ok().unwrap();
        let fence: ID3D12Fence = dev.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        q.Signal(&fence, 1).unwrap();
        let ev = CreateEventW(None, false, false, None).unwrap();
        fence.SetEventOnCompletion(1, ev).unwrap();
        WaitForSingleObject(ev, INFINITE);
        (Times { device, swap, frame: since_start() }, name)
    }
}

fn gl(hwnd: HWND) -> (Times, String) {
    unsafe {
        let hdc = GetDC(Some(hwnd));
        let pfd = PIXELFORMATDESCRIPTOR {
            nSize: std::mem::size_of::<PIXELFORMATDESCRIPTOR>() as u16,
            nVersion: 1,
            dwFlags: PFD_DRAW_TO_WINDOW | PFD_SUPPORT_OPENGL | PFD_DOUBLEBUFFER,
            iPixelType: PFD_TYPE_RGBA,
            cColorBits: 32,
            ..Default::default()
        };
        let pf = ChoosePixelFormat(hdc, &pfd);
        SetPixelFormat(hdc, pf, &pfd).unwrap();
        let ctx = wglCreateContext(hdc).unwrap();
        wglMakeCurrent(hdc, ctx).unwrap();
        let device = since_start();
        let name = CStr::from_ptr(glGetString(GL_RENDERER) as *const _).to_string_lossy().into_owned();
        glClearColor(CLEAR[0], CLEAR[1], CLEAR[2], 1.0);
        glClear(GL_COLOR_BUFFER_BIT);
        let swap = since_start();
        SwapBuffers(hdc).unwrap();
        glFinish();
        (Times { device, swap, frame: since_start() }, name)
    }
}

fn vulkan(hwnd: HWND, which: &str) -> (Times, String) {
    unsafe {
        let entry = ash::Entry::load().unwrap();
        let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_1);
        let exts = [ash::khr::surface::NAME.as_ptr(), ash::khr::win32_surface::NAME.as_ptr()];
        let inst = entry.create_instance(&vk::InstanceCreateInfo::default().application_info(&app).enabled_extension_names(&exts), None).unwrap();
        let vendor = match which {
            "nvidia" => Some(0x10de),
            "amd" => Some(0x1002),
            _ => None,
        };
        let pd = inst
            .enumerate_physical_devices()
            .unwrap()
            .into_iter()
            .find(|&pd| vendor.is_none_or(|v| inst.get_physical_device_properties(pd).vendor_id == v))
            .expect("no such Vulkan device");
        let props = inst.get_physical_device_properties(pd);
        let name = props.device_name_as_c_str().unwrap().to_string_lossy().into_owned();
        let surf_i = ash::khr::surface::Instance::new(&entry, &inst);
        let w32 = ash::khr::win32_surface::Instance::new(&entry, &inst);
        let hinst = GetModuleHandleW(None).unwrap();
        let surface = w32.create_win32_surface(&vk::Win32SurfaceCreateInfoKHR::default().hinstance(hinst.0 as isize).hwnd(hwnd.0 as isize), None).unwrap();
        let qf = inst
            .get_physical_device_queue_family_properties(pd)
            .iter()
            .enumerate()
            .position(|(i, p)| p.queue_flags.contains(vk::QueueFlags::GRAPHICS) && surf_i.get_physical_device_surface_support(pd, i as u32, surface).unwrap_or(false))
            .expect("no queue for the surface") as u32;
        let dev_exts = [ash::khr::swapchain::NAME.as_ptr()];
        let qci = [vk::DeviceQueueCreateInfo::default().queue_family_index(qf).queue_priorities(&[1.0])];
        let dev = inst.create_device(pd, &vk::DeviceCreateInfo::default().queue_create_infos(&qci).enabled_extension_names(&dev_exts), None).unwrap();
        let q = dev.get_device_queue(qf, 0);
        let device = since_start();
        let sw = ash::khr::swapchain::Device::new(&inst, &dev);
        let caps = surf_i.get_physical_device_surface_capabilities(pd, surface).unwrap();
        let fmt = surf_i.get_physical_device_surface_formats(pd, surface).unwrap()[0];
        let sc = sw
            .create_swapchain(
                &vk::SwapchainCreateInfoKHR::default()
                    .surface(surface)
                    .min_image_count(2.max(caps.min_image_count))
                    .image_format(fmt.format)
                    .image_color_space(fmt.color_space)
                    .image_extent(caps.current_extent)
                    .image_array_layers(1)
                    .image_usage(vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_DST)
                    .image_sharing_mode(vk::SharingMode::EXCLUSIVE)
                    .pre_transform(caps.current_transform)
                    .composite_alpha(vk::CompositeAlphaFlagsKHR::OPAQUE)
                    .present_mode(vk::PresentModeKHR::FIFO)
                    .clipped(true),
                None,
            )
            .unwrap();
        let images = sw.get_swapchain_images(sc).unwrap();
        let swap = since_start();
        let acquired = dev.create_semaphore(&vk::SemaphoreCreateInfo::default(), None).unwrap();
        let done = dev.create_semaphore(&vk::SemaphoreCreateInfo::default(), None).unwrap();
        let fence = dev.create_fence(&vk::FenceCreateInfo::default(), None).unwrap();
        let (idx, _) = sw.acquire_next_image(sc, u64::MAX, acquired, vk::Fence::null()).unwrap();
        let pool = dev.create_command_pool(&vk::CommandPoolCreateInfo::default().queue_family_index(qf), None).unwrap();
        let cb = dev.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(pool).level(vk::CommandBufferLevel::PRIMARY).command_buffer_count(1)).unwrap()[0];
        dev.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default()).unwrap();
        let range = vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR).level_count(1).layer_count(1);
        let img = images[idx as usize];
        let to_dst = vk::ImageMemoryBarrier::default()
            .old_layout(vk::ImageLayout::UNDEFINED)
            .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .image(img)
            .subresource_range(range);
        dev.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::TRANSFER, vk::DependencyFlags::empty(), &[], &[], &[to_dst]);
        dev.cmd_clear_color_image(cb, img, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &vk::ClearColorValue { float32: CLEAR }, &[range]);
        let to_present = vk::ImageMemoryBarrier::default()
            .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .new_layout(vk::ImageLayout::PRESENT_SRC_KHR)
            .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .image(img)
            .subresource_range(range);
        dev.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::BOTTOM_OF_PIPE, vk::DependencyFlags::empty(), &[], &[], &[to_present]);
        dev.end_command_buffer(cb).unwrap();
        let wait_stage = [vk::PipelineStageFlags::TRANSFER];
        let (wait, cbs, signal) = ([acquired], [cb], [done]);
        dev.queue_submit(q, &[vk::SubmitInfo::default().wait_semaphores(&wait).wait_dst_stage_mask(&wait_stage).command_buffers(&cbs).signal_semaphores(&signal)], fence).unwrap();
        let (scs, idxs) = ([sc], [idx]);
        sw.queue_present(q, &vk::PresentInfoKHR::default().wait_semaphores(&signal).swapchains(&scs).image_indices(&idxs)).unwrap();
        dev.wait_for_fences(&[fence], true, u64::MAX).unwrap();
        (Times { device, swap, frame: since_start() }, name)
    }
}

fn gdi(hwnd: HWND, w: u32, h: u32) -> (Times, String) {
    unsafe {
        let device = since_start();
        let px = 0x1a1a1au32;
        let bits = vec![px; (w * h) as usize];
        let swap = since_start();
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER { biSize: 40, biWidth: w as i32, biHeight: -(h as i32), biPlanes: 1, biBitCount: 32, ..Default::default() },
            ..Default::default()
        };
        let dc = GetDC(Some(hwnd));
        SetDIBitsToDevice(dc, 0, 0, w, h, 0, 0, 0, h, bits.as_ptr() as *const _, &bmi, DIB_RGB_COLORS);
        ReleaseDC(Some(hwnd), dc);
        let _ = GdiFlush();
        (Times { device, swap, frame: since_start() }, "GDI".into())
    }
}

// gpuprobe pace <adapter> <monitor>: how often frames can be shown there.
// Times 240 compositor frames (DwmFlush), then 240 vsynced presents of a
// D3D11 swap chain (changing color each frame), and prints the intervals.
fn pace(hwnd: HWND, w: u32, h: u32, which: &str) {
    let stats = |name: &str, mut v: Vec<f64>| {
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let p = |q: f64| v[((v.len() - 1) as f64 * q) as usize];
        println!("{name:<28} p10 {:.2}  p50 {:.2}  p90 {:.2} ms", p(0.1), p(0.5), p(0.9));
    };
    unsafe {
        let (dev, ctx, name) = d3d11_device(which, D3D11_CREATE_DEVICE_FLAG(0));
        println!("{name}, {w}x{h}");
        let f: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).unwrap();
        let sc = f.CreateSwapChainForHwnd(&dev, hwnd, &swap_desc(w, h), None, None).unwrap();
        let bb: ID3D11Texture2D = sc.GetBuffer(0).unwrap();
        let mut rtv = None;
        dev.CreateRenderTargetView(&bb, None, Some(&mut rtv)).unwrap();
        let rtv = rtv.unwrap();
        let mut frame = |i: usize, sync: u32| {
            let c = if i % 2 == 0 { 0.1 } else { 0.0 };
            ctx.ClearRenderTargetView(&rtv, &[c, c, c, 1.0]);
            let _ = sc.Present(sync, DXGI_PRESENT(0));
        };
        for i in 0..30 {
            frame(i, 1);
            pump();
        }
        let mut gaps = Vec::new();
        let mut last = Instant::now();
        for i in 0..240 {
            frame(i, 1);
            let now = Instant::now();
            gaps.push((now - last).as_secs_f64() * 1000.0);
            last = now;
            pump();
        }
        stats("Present(1) while animating", gaps);
        let mut gaps = Vec::new();
        let mut last = Instant::now();
        for i in 0..240 {
            frame(i, 0);
            let _ = DwmFlush();
            let now = Instant::now();
            gaps.push((now - last).as_secs_f64() * 1000.0);
            last = now;
            pump();
        }
        stats("Present(0) + DwmFlush", gaps);
        let mut gaps = Vec::new();
        let mut last = Instant::now();
        for _ in 0..240 {
            let _ = DwmFlush();
            let now = Instant::now();
            gaps.push((now - last).as_secs_f64() * 1000.0);
            last = now;
            pump();
        }
        stats("DwmFlush, nothing changing", gaps);
    }
}

fn main() {
    let start = since_start();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let api = args.first().map_or("none", |s| s.as_str());
    let which = args.get(1).map_or("default", |s| s.as_str());
    let monitor = args.get(2).map(|s| s.as_str());
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    if api == "outputs" {
        // Which adapter drives which monitor.
        unsafe {
            let f: IDXGIFactory1 = CreateDXGIFactory1().unwrap();
            let mut i = 0;
            while let Ok(a) = f.EnumAdapters1(i) {
                let d = a.GetDesc1().unwrap();
                println!("{}", String::from_utf16_lossy(&d.Description).trim_end_matches(char::from(0)));
                let mut j = 0;
                while let Ok(o) = a.EnumOutputs(j) {
                    let od = o.GetDesc().unwrap();
                    let r = od.DesktopCoordinates;
                    println!("    {} at {},{} {}x{}", String::from_utf16_lossy(&od.DeviceName).trim_end_matches(char::from(0)), r.left, r.top, r.right - r.left, r.bottom - r.top);
                    j += 1;
                }
                i += 1;
            }
        }
        return;
    }
    if api == "occlude" {
        lat::occlude(which, args[2].parse().unwrap());
        return;
    }
    if api == "scantrace" {
        lat::scantrace(which, args[2].parse().unwrap(), &args[3]);
        return;
    }
    if api == "vblank" {
        // gpuprobe vblank <monitor> [count]: the monitor's vblank period as
        // IDXGIOutput::WaitForVBlank sees it, against the mode's refresh rate.
        // Real at a fixed refresh (it found the 103 Hz battery rate); under
        // VRR it stays at the nominal rate, so use tearscan's trace there.
        lat::vblank(which, args.get(2).map_or(240, |s| s.parse().unwrap()));
        return;
    }
    if api == "nvprofile" {
        nvprofile::run(&args[1..]);
        return;
    }
    if api == "handoff2" {
        lat::handoff2(which);
        return;
    }
    if api == "handoff" {
        lat::handoff(which);
        return;
    }
    if api == "cssize" {
        let n = |i: usize, d: i64| args.get(i).and_then(|s| s.parse().ok()).unwrap_or(d);
        cs12::cssize(which, n(2, 1200) as i32, n(3, 800) as i32, n(4, 5) as u64);
        return;
    }
    if api == "csmulti" {
        // gpuprobe csmulti <monitor> [other monitor]: see cs12.rs.
        cs12::csmulti(which, monitor);
        return;
    }
    if api == "cs12present" {
        // gpuprobe cs12present <monitor> <a|b> [copies] [frames] [interval ms]: see cs12.rs.
        let n = |i: usize, d: u64| args.get(i).and_then(|s| s.parse().ok()).unwrap_or(d);
        cs12::present(which, monitor.unwrap_or("a"), n(3, 100) as u32, n(4, 60) as u32, n(5, 50));
        return;
    }
    if api == "cs12" {
        lat::cs12(which);
        return;
    }
    if api == "holdmf" {
        // gpuprobe holdmf <step> <file> <seconds>: see hold.rs.
        hold::holdmf(which, monitor.unwrap_or(""), args.get(3).map_or(12.0, |s| s.parse().unwrap()));
        return;
    }
    if api == "holddec" {
        // gpuprobe holddec <vp9|h264|hevc> <seconds>: see hold.rs.
        hold::holddec(which, monitor.map_or(12.0, |s| s.parse().unwrap()));
        return;
    }
    if api == "compswap" {
        // gpuprobe compswap <monitor> <phases> [variant]: see lat.rs.
        lat::compswap(which, monitor.unwrap_or("16:60"), args.get(3).map_or("max", |s| s.as_str()));
        return;
    }
    if api == "formats" {
        // gpuprobe formats <monitor>: see lat.rs.
        lat::formats(which);
        return;
    }
    if api == "vrrrun" {
        // gpuprobe vrrrun <monitor> <variant> <seconds> <sync1|pace<us>>: see lat.rs.
        lat::vrrrun(which, monitor.unwrap_or("d3d11-seq-max"), args.get(3).map_or(10.0, |s| s.parse().unwrap()), args.get(4).map_or("sync1", |s| s.as_str()));
        return;
    }
    if api == "tearscan" {
        // gpuprobe tearscan <monitor> <variant> [samples]: see lat.rs.
        lat::tearscan(which, monitor.unwrap_or("d3d11-seq-tear-max"), args.get(3).and_then(|s| s.parse().ok()).unwrap_or(200));
        return;
    }
    if api == "promote" {
        // gpuprobe promote <monitor> <phases> [variant]: see lat.rs.
        lat::promote(which, monitor.unwrap_or("10:300"), args.get(3).map_or("d3d11-seq", |s| s.as_str()));
        return;
    }
    if api == "lat" {
        // gpuprobe lat <variant> <monitor> [samples]: see lat.rs.
        lat::run(which, monitor.unwrap_or("DISPLAY1"), args.get(3).map_or(480, |s| s.parse().unwrap()));
        return;
    }
    let t = Instant::now();
    let (hwnd, w, h) = window(monitor);
    if api == "pace" {
        pace(hwnd, w, h, which);
        return;
    }
    let window_ms = since_start();
    let (mem0, priv0, thr0) = {
        let (a, b) = memory();
        (a, b, threads())
    };
    // Stage times count from here (the snapshot above takes a while).
    let base = since_start();
    let (times, name) = match api {
        "none" => (Times { device: base, swap: base, frame: base }, "-".into()),
        "gdi" => gdi(hwnd, w, h),
        "d3d11" => d3d11(hwnd, w, h, which),
        "d2d" => d2d(hwnd, w, h, which),
        "d3d12" => d3d12(hwnd, w, h, which),
        "gl" => gl(hwnd),
        "vulkan" => vulkan(hwnd, which),
        other => panic!("unknown api {other}"),
    };
    unsafe {
        let _ = DwmFlush();
    }
    let shown = since_start();
    // Settle: drivers start threads and map memory after the first frame.
    while t.elapsed().as_millis() < 1500 {
        pump();
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let (ws, private) = memory();
    let thr = threads();
    println!(
        "{api}\t{which}\t{name}\t{w}x{h}\t{start:.1}\t{window_ms:.1}\t{:.1}\t{:.1}\t{:.1}\t{:.1}\t{shown:.1}\t{:.1}\t{:.1}\t{}",
        times.device - base,
        times.swap - times.device,
        times.frame - times.swap,
        shown - base,
        ws - mem0,
        private - priv0,
        thr as i64 - thr0 as i64
    );
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
}
