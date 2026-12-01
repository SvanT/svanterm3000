// The grid pass on D3D12. Same shader and swap chain as D3D11; what's
// explicit here: the cells live in an upload heap the CPU writes and the
// shader reads directly, other uploads go through one persistently mapped
// buffer and are copied on the GPU, the frame constants are root constants,
// and a fence keeps at most one frame in flight. Like D3D11, the swap chain
// is flip-sequential (a frame draws only the rows that changed in it or the
// frame before) and waitable with one frame queued (see ready).
use super::d3d11::{adapter_for, bytes, shaders};
use super::{ATLAS, Backend, Frame, MAX_LAYERS, MAX_LUTS};
use std::mem::ManuallyDrop;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows::core::*;

const RING: u64 = 32 << 20;
const PITCH: u64 = D3D12_TEXTURE_DATA_PITCH_ALIGNMENT as u64;

pub struct D3d12 {
    dev: ID3D12Device,
    queue: ID3D12CommandQueue,
    sc: IDXGISwapChain3,
    alloc: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    open: bool,
    fence: ID3D12Fence,
    fence_value: u64,
    event: HANDLE,
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
    rtv_heap: ID3D12DescriptorHeap,
    rtv_size: usize,
    srv_heap: ID3D12DescriptorHeap,
    back: Vec<ID3D12Resource>,
    ring: ID3D12Resource,
    ring_ptr: *mut u8,
    ring_used: u64,
    cells: Option<ID3D12Resource>,
    // The cells live in an upload heap the CPU writes straight into (no copy
    // command or barrier per frame; the GPU caches them in L2), unless
    // SVD3D12COPY=1 copies them to a default heap as before.
    cells_ptr: *mut u8,
    cells_copy: bool,
    layers: ID3D12Resource,
    atlas: ID3D12Resource,
    luts: ID3D12Resource,
    // Written by copies in the open command list (need a barrier to read).
    written: [bool; 4],
    // What changed in the last frame (None: everything).
    prev: Option<Vec<(u32, u32)>>,
    capture: bool,
    captured: Option<Vec<u32>>,
    // Signalled when a buffer is free; ticket: one taken and not yet used.
    waitable: HANDLE,
    ticket: bool,
    // Present without waiting (keep-alive presents).
    no_wait: bool,
    // The device is gone (see Backend::lost).
    lost: bool,
    // Bench: the present log's watch of the swap chain (ends when dropped).
    _watch: crate::presentlog::Watch,
    // The last present's DXGI count and QPC time (see direct).
    last_present: (u32, i64),
    // A 1x1 target (RTV 3) to clear in kick().
    kick: Option<ID3D12Resource>,
    w: u32,
    h: u32,
}

fn heap(kind: D3D12_HEAP_TYPE) -> D3D12_HEAP_PROPERTIES {
    D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() }
}

fn buffer_desc(size: u64) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    }
}

fn tex_desc(w: u32, h: u32, format: DXGI_FORMAT, flags: D3D12_RESOURCE_FLAGS) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: w as u64,
        Height: h,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Flags: flags,
        ..Default::default()
    }
}

fn committed(dev: &ID3D12Device, kind: D3D12_HEAP_TYPE, desc: &D3D12_RESOURCE_DESC, state: D3D12_RESOURCE_STATES) -> Result<ID3D12Resource> {
    let mut r: Option<ID3D12Resource> = None;
    unsafe { dev.CreateCommittedResource(&heap(kind), D3D12_HEAP_FLAG_NONE, desc, state, None, &mut r)? };
    Ok(r.unwrap())
}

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
        // Release the reference the barrier held.
        let t = ManuallyDrop::into_inner(b.Anonymous.Transition);
        drop(ManuallyDrop::into_inner(t.pResource));
    }
}

fn texture_copy(list: &ID3D12GraphicsCommandList, dst: &ID3D12Resource, x: u32, y: u32, src: &ID3D12Resource, offset: u64, format: DXGI_FORMAT, w: u32, h: u32, pitch: u32) {
    unsafe {
        let d = D3D12_TEXTURE_COPY_LOCATION {
            pResource: ManuallyDrop::new(Some(dst.clone())),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
        };
        let s = D3D12_TEXTURE_COPY_LOCATION {
            pResource: ManuallyDrop::new(Some(src.clone())),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: offset,
                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT { Format: format, Width: w, Height: h, Depth: 1, RowPitch: pitch },
                },
            },
        };
        list.CopyTextureRegion(&d, x, y, 0, &s, None);
        drop(ManuallyDrop::into_inner(d.pResource));
        drop(ManuallyDrop::into_inner(s.pResource));
    }
}

impl D3d12 {
    pub fn new(hwnd: HWND) -> Result<D3d12> {
        unsafe {
            let adapter: Option<IUnknown> = adapter_for(hwnd).map(|a| a.cast()).transpose()?;
            let mut dev: Option<ID3D12Device> = None;
            D3D12CreateDevice(adapter.as_ref(), D3D_FEATURE_LEVEL_11_0, &mut dev)?;
            let dev = dev.unwrap();
            let queue: ID3D12CommandQueue = dev.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })?;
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
            let sc: IDXGISwapChain3 = f.CreateSwapChainForHwnd(&queue, hwnd, &desc, None, None)?.cast()?;
            // At most one frame queued (D3D12 otherwise allows three: under a
            // flood frames queued behind each other), and a handle that says
            // when a buffer is free (see ready), as in D3D11.
            sc.SetMaximumFrameLatency(1)?;
            let waitable = sc.GetFrameLatencyWaitableObject();
            f.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER)?;
            let watch = crate::presentlog::watch(&sc.cast()?);
            let alloc: ID3D12CommandAllocator = dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
            let list: ID3D12GraphicsCommandList = dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None)?;
            list.Close()?;
            let fence: ID3D12Fence = dev.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
            let event = CreateEventW(None, false, false, None)?;

            // Root: frame constants (b0), cells (t0), layers (t1), table of atlas and blend tables (t2, t3).
            let range = D3D12_DESCRIPTOR_RANGE { RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV, NumDescriptors: 2, BaseShaderRegister: 2, RegisterSpace: 0, OffsetInDescriptorsFromTableStart: 0 };
            let params = [
                D3D12_ROOT_PARAMETER {
                    ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                    Anonymous: D3D12_ROOT_PARAMETER_0 { Constants: D3D12_ROOT_CONSTANTS { ShaderRegister: 0, RegisterSpace: 0, Num32BitValues: (std::mem::size_of::<Frame>() / 4) as u32 } },
                    ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
                },
                D3D12_ROOT_PARAMETER {
                    ParameterType: D3D12_ROOT_PARAMETER_TYPE_SRV,
                    Anonymous: D3D12_ROOT_PARAMETER_0 { Descriptor: D3D12_ROOT_DESCRIPTOR { ShaderRegister: 0, RegisterSpace: 0 } },
                    ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
                },
                D3D12_ROOT_PARAMETER {
                    ParameterType: D3D12_ROOT_PARAMETER_TYPE_SRV,
                    Anonymous: D3D12_ROOT_PARAMETER_0 { Descriptor: D3D12_ROOT_DESCRIPTOR { ShaderRegister: 1, RegisterSpace: 0 } },
                    ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
                },
                D3D12_ROOT_PARAMETER {
                    ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                    Anonymous: D3D12_ROOT_PARAMETER_0 { DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE { NumDescriptorRanges: 1, pDescriptorRanges: &range } },
                    ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
                },
            ];
            let rsd = D3D12_ROOT_SIGNATURE_DESC { NumParameters: params.len() as u32, pParameters: params.as_ptr(), ..Default::default() };
            let mut blob = None;
            D3D12SerializeRootSignature(&rsd, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None)?;
            let root: ID3D12RootSignature = dev.CreateRootSignature(0, bytes(blob.as_ref().unwrap()))?;

            let (vsb, psb) = shaders()?;
            let mut pd = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                pRootSignature: ManuallyDrop::new(Some(root.clone())),
                VS: D3D12_SHADER_BYTECODE { pShaderBytecode: vsb.as_ptr() as *const _, BytecodeLength: vsb.len() },
                PS: D3D12_SHADER_BYTECODE { pShaderBytecode: psb.as_ptr() as *const _, BytecodeLength: psb.len() },
                SampleMask: u32::MAX,
                RasterizerState: D3D12_RASTERIZER_DESC { FillMode: D3D12_FILL_MODE_SOLID, CullMode: D3D12_CULL_MODE_NONE, DepthClipEnable: true.into(), ..Default::default() },
                PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                NumRenderTargets: 1,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                ..Default::default()
            };
            pd.BlendState.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8;
            pd.RTVFormats[0] = DXGI_FORMAT_B8G8R8A8_UNORM;
            let pso: ID3D12PipelineState = dev.CreateGraphicsPipelineState(&pd)?;
            drop(ManuallyDrop::into_inner(pd.pRootSignature));

            // Two back buffers and one off-screen target (bench reads).
            let rtv_heap: ID3D12DescriptorHeap = dev.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV, NumDescriptors: 4, ..Default::default() })?;
            let rtv_size = dev.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV) as usize;
            let srv_heap: ID3D12DescriptorHeap =
                dev.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, NumDescriptors: 2, Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, ..Default::default() })?;
            let srv_size = dev.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;

            let ring = committed(&dev, D3D12_HEAP_TYPE_UPLOAD, &buffer_desc(RING), D3D12_RESOURCE_STATE_GENERIC_READ)?;
            let mut ring_ptr = std::ptr::null_mut();
            ring.Map(0, None, Some(&mut ring_ptr))?;
            let layers = committed(&dev, D3D12_HEAP_TYPE_DEFAULT, &buffer_desc(MAX_LAYERS as u64 * 32), D3D12_RESOURCE_STATE_COMMON)?;
            let atlas = committed(&dev, D3D12_HEAP_TYPE_DEFAULT, &tex_desc(ATLAS, ATLAS, DXGI_FORMAT_R8G8B8A8_UINT, D3D12_RESOURCE_FLAG_NONE), D3D12_RESOURCE_STATE_COMMON)?;
            let luts = committed(&dev, D3D12_HEAP_TYPE_DEFAULT, &tex_desc(256, MAX_LUTS * 4, DXGI_FORMAT_R8_UINT, D3D12_RESOURCE_FLAG_NONE), D3D12_RESOURCE_STATE_COMMON)?;
            let start = srv_heap.GetCPUDescriptorHandleForHeapStart();
            dev.CreateShaderResourceView(&atlas, None, start);
            dev.CreateShaderResourceView(&luts, None, D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start.ptr + srv_size });

            Ok(D3d12 {
                dev,
                queue,
                sc,
                alloc,
                list,
                open: false,
                fence,
                fence_value: 0,
                event,
                root,
                pso,
                rtv_heap,
                rtv_size,
                srv_heap,
                back: Vec::new(),
                ring,
                ring_ptr: ring_ptr as *mut u8,
                ring_used: 0,
                cells: None,
                cells_ptr: std::ptr::null_mut(),
                cells_copy: std::env::var_os("SVD3D12COPY").is_some_and(|v| v == "1"),
                layers,
                atlas,
                luts,
                written: [false; 4],
                prev: None,
                capture: false,
                captured: None,
                kick: None,
                last_present: (0, 0),
                waitable,
                ticket: false,
                no_wait: false,
                lost: false,
                _watch: watch,
                w: 0,
                h: 0,
            })
        }
    }

    fn wait_idle(&mut self) {
        unsafe {
            self.fence_value += 1;
            let _ = self.queue.Signal(&self.fence, self.fence_value);
            if self.fence.GetCompletedValue() < self.fence_value {
                let _ = self.fence.SetEventOnCompletion(self.fence_value, self.event);
                WaitForSingleObject(self.event, INFINITE);
            }
        }
    }

    // Start recording, once the previous frame is done with the ring.
    fn begin(&mut self) {
        if self.open {
            return;
        }
        unsafe {
            if self.fence.GetCompletedValue() < self.fence_value {
                let _ = self.fence.SetEventOnCompletion(self.fence_value, self.event);
                WaitForSingleObject(self.event, INFINITE);
            }
            let _ = self.alloc.Reset();
            let _ = self.list.Reset(&self.alloc, None);
        }
        self.ring_used = 0;
        self.open = true;
    }

    fn submit(&mut self) {
        if !self.open {
            return;
        }
        unsafe {
            let _ = self.list.Close();
            crate::presentlog::mark("closed");
            self.queue.ExecuteCommandLists(&[Some(self.list.cast().unwrap())]);
            crate::presentlog::mark("executed");
            self.fence_value += 1;
            let _ = self.queue.Signal(&self.fence, self.fence_value);
        }
        self.open = false;
        self.written = [false; 4];
    }

    // Room in the ring: (offset, pointer). Submits and waits when full.
    fn ring(&mut self, size: u64, align: u64) -> (u64, *mut u8) {
        self.begin();
        let mut at = self.ring_used.div_ceil(align) * align;
        if at + size > RING {
            self.submit();
            self.wait_idle();
            self.begin();
            at = 0;
        }
        self.ring_used = at + size;
        (at, unsafe { self.ring_ptr.add(at as usize) })
    }

    fn rtv(&self, i: usize) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        D3D12_CPU_DESCRIPTOR_HANDLE { ptr: unsafe { self.rtv_heap.GetCPUDescriptorHandleForHeapStart() }.ptr + i * self.rtv_size }
    }

    // Record the pass into `rtv` (in RENDER_TARGET state).
    fn record(&mut self, rtv: D3D12_CPU_DESCRIPTOR_HANDLE, f: &Frame, spans: &[(u32, u32)]) -> bool {
        let Some(cells) = self.cells.clone() else { return false };
        self.begin();
        let list = &self.list;
        unsafe {
            let resources: [(&ID3D12Resource, D3D12_RESOURCE_STATES); 4] = [
                (&cells, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE),
                (&self.layers, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE),
                (&self.atlas, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE),
                (&self.luts, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE),
            ];
            for (i, (r, s)) in resources.iter().enumerate() {
                if self.written[i] {
                    transition(list, r, D3D12_RESOURCE_STATE_COPY_DEST, *s);
                    self.written[i] = false;
                }
            }
            list.SetGraphicsRootSignature(&self.root);
            list.SetPipelineState(&self.pso);
            list.SetGraphicsRoot32BitConstants(0, (std::mem::size_of::<Frame>() / 4) as u32, f as *const Frame as *const _, 0);
            list.SetGraphicsRootShaderResourceView(1, cells.GetGPUVirtualAddress());
            list.SetGraphicsRootShaderResourceView(2, self.layers.GetGPUVirtualAddress());
            list.SetDescriptorHeaps(&[Some(self.srv_heap.clone())]);
            list.SetGraphicsRootDescriptorTable(3, self.srv_heap.GetGPUDescriptorHandleForHeapStart());
            list.RSSetViewports(&[D3D12_VIEWPORT { Width: f.width as f32, Height: f.height as f32, MaxDepth: 1.0, ..Default::default() }]);
            list.OMSetRenderTargets(1, Some(&rtv), false, None);
            list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            for &(top, bottom) in spans {
                list.RSSetScissorRects(&[RECT { left: 0, top: top as i32, right: f.width as i32, bottom: bottom.min(f.height) as i32 }]);
                list.DrawInstanced(3, 1, 0, 0);
            }
        }
        true
    }

    // Record copying `tex` (in `state`, left in `after`) to a readback
    // buffer; fetch() it once the list has run.
    fn record_readback(&mut self, tex: &ID3D12Resource, state: D3D12_RESOURCE_STATES, after: D3D12_RESOURCE_STATES, w: u32, h: u32) -> (ID3D12Resource, u64) {
        let pitch = (w as u64 * 4).div_ceil(PITCH) * PITCH;
        let readback = committed(&self.dev, D3D12_HEAP_TYPE_READBACK, &buffer_desc(pitch * h as u64), D3D12_RESOURCE_STATE_COPY_DEST).unwrap();
        self.begin();
        transition(&self.list, tex, state, D3D12_RESOURCE_STATE_COPY_SOURCE);
        unsafe {
            let d = D3D12_TEXTURE_COPY_LOCATION {
                pResource: ManuallyDrop::new(Some(readback.clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT { Format: DXGI_FORMAT_B8G8R8A8_UNORM, Width: w, Height: h, Depth: 1, RowPitch: pitch as u32 },
                    },
                },
            };
            let s = D3D12_TEXTURE_COPY_LOCATION { pResource: ManuallyDrop::new(Some(tex.clone())), Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX, Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 } };
            let bx = D3D12_BOX { left: 0, top: 0, front: 0, right: w, bottom: h, back: 1 };
            self.list.CopyTextureRegion(&d, 0, 0, 0, &s, Some(&bx));
            drop(ManuallyDrop::into_inner(d.pResource));
            drop(ManuallyDrop::into_inner(s.pResource));
        }
        transition(&self.list, tex, D3D12_RESOURCE_STATE_COPY_SOURCE, after);
        (readback, pitch)
    }

    fn fetch(readback: &ID3D12Resource, pitch: u64, w: u32, h: u32) -> Vec<u32> {
        let mut v = Vec::with_capacity((w * h) as usize);
        unsafe {
            let mut p = std::ptr::null_mut();
            readback.Map(0, None, Some(&mut p)).unwrap();
            for y in 0..h as usize {
                let row = std::slice::from_raw_parts((p as *const u8).add(y * pitch as usize) as *const u32, w as usize);
                v.extend(row.iter().map(|p| p & 0xffffff));
            }
            readback.Unmap(0, None);
        }
        v
    }
}

impl Backend for D3d12 {
    fn resize(&mut self, w: u32, h: u32) {
        if (w, h) == (self.w, self.h) || w == 0 || h == 0 {
            return;
        }
        self.submit();
        self.wait_idle();
        self.back.clear();
        unsafe {
            if self.sc.ResizeBuffers(0, w, h, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT).is_err() {
                return;
            }
            for i in 0..2 {
                let Ok(b) = self.sc.GetBuffer::<ID3D12Resource>(i) else { return };
                self.dev.CreateRenderTargetView(&b, None, self.rtv(i as usize));
                self.back.push(b);
            }
        }
        (self.w, self.h) = (w, h);
        self.prev = None;
    }

    fn cells_capacity(&mut self, count: usize) {
        self.submit();
        self.wait_idle();
        self.cells_ptr = std::ptr::null_mut();
        if self.cells_copy {
            self.cells = committed(&self.dev, D3D12_HEAP_TYPE_DEFAULT, &buffer_desc(count as u64 * 16), D3D12_RESOURCE_STATE_COMMON).ok();
            return;
        }
        self.cells = committed(&self.dev, D3D12_HEAP_TYPE_UPLOAD, &buffer_desc(count as u64 * 16), D3D12_RESOURCE_STATE_GENERIC_READ).ok();
        if let Some(c) = &self.cells {
            let mut p = std::ptr::null_mut();
            if unsafe { c.Map(0, None, Some(&mut p)) }.is_ok() {
                self.cells_ptr = p as *mut u8;
            } else {
                self.cells = None;
            }
        }
    }

    fn write_cells(&mut self, first: usize, cells: &[[u32; 4]]) {
        let size = std::mem::size_of_val(cells) as u64;
        if size == 0 || self.cells.is_none() {
            return;
        }
        if !self.cells_ptr.is_null() {
            // Once the last frame is done with them (begin waits for it).
            self.begin();
            unsafe { std::ptr::copy_nonoverlapping(cells.as_ptr() as *const u8, self.cells_ptr.add(first * 16), size as usize) };
            return;
        }
        let (at, ptr) = self.ring(size, 16);
        unsafe {
            std::ptr::copy_nonoverlapping(cells.as_ptr() as *const u8, ptr, size as usize);
            self.list.CopyBufferRegion(self.cells.as_ref().unwrap(), first as u64 * 16, &self.ring, at, size);
        }
        self.written[0] = true;
    }

    fn write_layers(&mut self, first: usize, layers: &[[u32; 8]]) {
        let size = std::mem::size_of_val(layers) as u64;
        if size == 0 {
            return;
        }
        let (at, ptr) = self.ring(size, 16);
        unsafe {
            std::ptr::copy_nonoverlapping(layers.as_ptr() as *const u8, ptr, size as usize);
            self.list.CopyBufferRegion(&self.layers, first as u64 * 32, &self.ring, at, size);
        }
        self.written[1] = true;
    }

    fn write_atlas(&mut self, x: u32, y: u32, w: u32, h: u32, rgba: &[u8]) {
        let pitch = (w as u64 * 4).div_ceil(PITCH) * PITCH;
        let (at, ptr) = self.ring(pitch * h as u64, D3D12_TEXTURE_DATA_PLACEMENT_ALIGNMENT as u64);
        for row in 0..h as usize {
            unsafe { std::ptr::copy_nonoverlapping(rgba.as_ptr().add(row * w as usize * 4), ptr.add(row * pitch as usize), w as usize * 4) };
        }
        texture_copy(&self.list, &self.atlas, x, y, &self.ring, at, DXGI_FORMAT_R8G8B8A8_UINT, w, h, pitch as u32);
        self.written[2] = true;
    }

    fn write_luts(&mut self, first_row: u32, rows: &[[u8; 256]]) {
        let size = std::mem::size_of_val(rows) as u64;
        let (at, ptr) = self.ring(size, D3D12_TEXTURE_DATA_PLACEMENT_ALIGNMENT as u64);
        unsafe { std::ptr::copy_nonoverlapping(rows.as_ptr() as *const u8, ptr, size as usize) };
        texture_copy(&self.list, &self.luts, 0, first_row, &self.ring, at, DXGI_FORMAT_R8_UINT, 256, rows.len() as u32, 256);
        self.written[3] = true;
    }

    fn draw(&mut self, f: &Frame, changed: Option<&[(u32, u32)]>) {
        if self.back.is_empty() {
            return;
        }
        let all = [(0, f.height)];
        let spans = match (changed, &self.prev) {
            (Some(now), Some(prev)) => super::merge(now.iter().chain(prev.iter()).copied().collect()),
            _ => all.to_vec(),
        };
        let i = unsafe { self.sc.GetCurrentBackBufferIndex() } as usize;
        crate::presentlog::mark("draw");
        self.begin();
        crate::presentlog::mark("begun");
        let back = self.back[i].clone();
        transition(&self.list, &back, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_RENDER_TARGET);
        self.record(self.rtv(i), f, &spans);
        crate::presentlog::mark("recorded");
        if self.capture {
            let (rb, pitch) = self.record_readback(&back, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_PRESENT, f.width, f.height);
            self.submit();
            self.wait_idle();
            self.captured = Some(Self::fetch(&rb, pitch, f.width, f.height));
        } else {
            transition(&self.list, &back, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_PRESENT);
            self.submit();
        }
        let mut rects: Vec<RECT> = changed.unwrap_or(&all).iter().map(|&(t, b)| RECT { left: 0, top: t as i32, right: f.width as i32, bottom: b.min(f.height) as i32 }).collect();
        if rects.is_empty() {
            // Nothing changed (a keep-alive present): no rects would mean all.
            rects.push(RECT { left: 0, top: 0, right: 1, bottom: 1 });
        }
        unsafe {
            let params = DXGI_PRESENT_PARAMETERS { DirtyRectsCount: rects.len() as u32, pDirtyRects: rects.as_mut_ptr(), pScrollRect: std::ptr::null_mut(), pScrollOffset: std::ptr::null_mut() };
            crate::presentlog::mark("present-call");
            if !self.ticket {
                let _ = WaitForSingleObject(self.waitable, 1000);
            }
            let flags = if self.no_wait { DXGI_PRESENT_DO_NOT_WAIT } else { DXGI_PRESENT(0) };
            // A skipped keep-alive keeps its ticket.
            match self.sc.Present1(0, flags, &params).ok() {
                Ok(()) => self.ticket = false,
                Err(e) if e.code() == DXGI_ERROR_DEVICE_REMOVED || e.code() == DXGI_ERROR_DEVICE_RESET => self.lost = true,
                Err(_) => {}
            }
            crate::presentlog::mark("present-done");
            crate::presentlog::presented(&self.sc.cast().unwrap());
            self.last_present = (self.sc.GetLastPresentCount().unwrap_or(0), super::qpc());
        }
        self.prev = changed.map(|c| c.to_vec());
    }

    fn capture(&mut self, on: bool) {
        self.capture = on;
    }

    fn presented(&mut self) -> Option<Vec<u32>> {
        self.captured.take()
    }

    fn sync(&mut self) {
        self.submit();
        self.wait_idle();
    }

    fn ready(&mut self) -> bool {
        if !self.ticket {
            self.ticket = unsafe { WaitForSingleObject(self.waitable, 0) } == WAIT_OBJECT_0;
        }
        self.ticket
    }

    fn lost(&mut self) -> bool {
        self.lost |= unsafe { self.dev.GetDeviceRemovedReason() }.is_err();
        self.lost
    }

    fn adapter(&mut self) -> Option<i64> {
        Some(super::luid(unsafe { self.dev.GetAdapterLuid() }))
    }

    fn lose(&mut self) {
        if let Ok(d5) = self.dev.cast::<ID3D12Device5>() {
            unsafe { d5.RemoveDevice() };
        }
    }

    fn keep_alive(&mut self, f: &Frame) {
        if !self.ready() {
            return;
        }
        self.no_wait = true;
        self.draw(f, Some(&[]));
        self.no_wait = false;
    }

    fn direct(&mut self, frame_ms: f64) -> Option<bool> {
        super::dxgi_direct(&self.sc.cast().ok()?, self.last_present, frame_ms)
    }

    fn kick(&mut self) {
        if self.open {
            return; // a frame is being recorded: it wakes the GPU soon anyway
        }
        if self.kick.is_none() {
            let Ok(t) = committed(&self.dev, D3D12_HEAP_TYPE_DEFAULT, &tex_desc(1, 1, DXGI_FORMAT_B8G8R8A8_UNORM, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET), D3D12_RESOURCE_STATE_RENDER_TARGET) else { return };
            unsafe { self.dev.CreateRenderTargetView(&t, None, self.rtv(3)) };
            self.kick = Some(t);
        }
        self.begin();
        unsafe { self.list.ClearRenderTargetView(self.rtv(3), &[0.0; 4], None) };
        self.submit();
    }

    fn read(&mut self, f: &Frame) -> Vec<u32> {
        let (w, h) = (f.width, f.height);
        let target = committed(&self.dev, D3D12_HEAP_TYPE_DEFAULT, &tex_desc(w, h, DXGI_FORMAT_B8G8R8A8_UNORM, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET), D3D12_RESOURCE_STATE_RENDER_TARGET).unwrap();
        unsafe { self.dev.CreateRenderTargetView(&target, None, self.rtv(2)) };
        self.record(self.rtv(2), f, &[(0, h)]);
        let (rb, pitch) = self.record_readback(&target, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_RENDER_TARGET, w, h);
        self.submit();
        self.wait_idle();
        Self::fetch(&rb, pitch, w, h)
    }
}

impl Drop for D3d12 {
    fn drop(&mut self) {
        self.submit();
        self.wait_idle();
        unsafe {
            let _ = CloseHandle(self.event);
        }
    }
}
