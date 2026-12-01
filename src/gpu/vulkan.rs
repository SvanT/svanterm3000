// The grid pass on Vulkan (grid.vert/grid.frag, compiled to SPIR-V with naga
// at startup). Like D3D12: uploads through one persistently mapped staging
// buffer, push constants for the frame, a fence for one frame in flight.
// Images stay in GENERAL layout (copied into and read by the shader).
// Present mode: MAILBOX (the newest frame replaces a queued one) when the
// driver has it, else FIFO; SVVKMODE=fifo|mailbox|immediate overrides.
// Like D3D, a frame redraws only rows that changed: each swapchain image
// remembers the frame it last showed, and gets the rows changed since then
// (the presentation engine keeps an image's pixels between uses). With
// VK_KHR_incremental_present the changed rows are passed on, like Present1's
// dirty rects (NVIDIA's Windows driver doesn't offer it). With
// VK_KHR_present_id and present_wait, presents are numbered and a thread
// waits for each to be shown: a frame is drawn only once the last one is
// on screen (one frame queued, like D3D's frame latency 1), the next image
// is taken without waiting (ready), and the time from present to shown
// says whether the window is on an overlay (direct). The cells live in
// host-visible memory the shader reads directly (no copy per frame). SVVKFULL=1 goes back
// to redrawing everything each frame.
use super::{ATLAS, Backend, Frame, MAX_LAYERS, MAX_LUTS};
use ash::vk;
use std::collections::VecDeque;
use windows::Win32::Foundation::HWND;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;

const RING: u64 = 32 << 20;
// Frames of change history kept; an image older than this redraws in full.
const HISTORY: usize = 8;

struct Buffer {
    buf: vk::Buffer,
    mem: vk::DeviceMemory,
}

struct Image {
    img: vk::Image,
    mem: vk::DeviceMemory,
    view: vk::ImageView,
}

pub struct Vulkan {
    _entry: ash::Entry,
    inst: ash::Instance,
    surf_i: ash::khr::surface::Instance,
    surface: vk::SurfaceKHR,
    pd: vk::PhysicalDevice,
    mem_props: vk::PhysicalDeviceMemoryProperties,
    dev: ash::Device,
    queue: vk::Queue,
    sw: ash::khr::swapchain::Device,
    swapchain: vk::SwapchainKHR,
    format: vk::Format,
    mode: vk::PresentModeKHR,
    images: Vec<vk::Image>,
    views: Vec<vk::ImageView>,
    // Per image: the frame it last showed (None: nothing yet).
    shown: Vec<Option<u64>>,
    // The rows each recent frame changed (None: everything), newest last.
    history: VecDeque<(u64, Option<Vec<(u32, u32)>>)>,
    frame: u64,
    incremental: bool,
    capture: bool,
    captured: Option<Vec<u32>>,
    // Present ids, and the thread waiting for each to be shown (presentlog).
    present_id: Option<u64>,
    waiter: Option<std::sync::mpsc::Sender<(vk::SwapchainKHR, u64, i64)>>,
    // The last present the waiter saw shown (or gave up on), and its
    // present -> shown time in ms (negative: not shown in time).
    screen: std::sync::Arc<std::sync::Mutex<(u64, f64)>>,
    // An image taken by ready() and not drawn yet, and whether keep-alive
    // presents are being drawn (they skip rather than wait).
    ticket: Option<usize>,
    cells_ptr: *mut u8,
    framebuffers: Vec<vk::Framebuffer>,
    render_done: Vec<vk::Semaphore>,
    acquired: vk::Semaphore,
    // Keeps the image's pixels (LOAD); pass_fresh is for an image's first use.
    pass: vk::RenderPass,
    pass_fresh: vk::RenderPass,
    pass_offscreen: vk::RenderPass,
    layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    set_layout: vk::DescriptorSetLayout,
    pool: vk::DescriptorPool,
    set: vk::DescriptorSet,
    sampler: vk::Sampler,
    cmd_pool: vk::CommandPool,
    cmd: vk::CommandBuffer,
    fence: vk::Fence,
    in_flight: bool,
    open: bool,
    ring: Buffer,
    ring_ptr: *mut u8,
    ring_used: u64,
    cells: Option<Buffer>,
    layers: Buffer,
    atlas: Image,
    luts: Image,
    w: u32,
    h: u32,
}

fn spirv(src: &str, stage: naga::ShaderStage) -> Vec<u32> {
    let module = naga::front::glsl::Frontend::default().parse(&naga::front::glsl::Options::from(stage), src).expect("grid shader parses");
    let info = naga::valid::Validator::new(naga::valid::ValidationFlags::all(), naga::valid::Capabilities::all()).validate(&module).expect("grid shader validates");
    let pipeline = naga::back::spv::PipelineOptions { shader_stage: stage, entry_point: "main".into() };
    naga::back::spv::write_vec(&module, &info, &naga::back::spv::Options::default(), Some(&pipeline)).expect("grid shader to SPIR-V")
}

impl Vulkan {
    fn has_memory(&self, flags: vk::MemoryPropertyFlags) -> bool {
        (0..self.mem_props.memory_type_count).any(|i| self.mem_props.memory_types[i as usize].property_flags.contains(flags))
    }

    fn memory_type(&self, bits: u32, flags: vk::MemoryPropertyFlags) -> u32 {
        (0..self.mem_props.memory_type_count)
            .find(|&i| bits & (1 << i) != 0 && self.mem_props.memory_types[i as usize].property_flags.contains(flags))
            .expect("a memory type")
    }

    fn buffer(&self, size: u64, usage: vk::BufferUsageFlags, flags: vk::MemoryPropertyFlags) -> Buffer {
        unsafe {
            let buf = self.dev.create_buffer(&vk::BufferCreateInfo::default().size(size).usage(usage), None).unwrap();
            let req = self.dev.get_buffer_memory_requirements(buf);
            let mem = self.dev.allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(self.memory_type(req.memory_type_bits, flags)), None).unwrap();
            self.dev.bind_buffer_memory(buf, mem, 0).unwrap();
            Buffer { buf, mem }
        }
    }

    fn image(&self, w: u32, h: u32, format: vk::Format, usage: vk::ImageUsageFlags) -> Image {
        unsafe {
            let img = self
                .dev
                .create_image(
                    &vk::ImageCreateInfo::default()
                        .image_type(vk::ImageType::TYPE_2D)
                        .format(format)
                        .extent(vk::Extent3D { width: w, height: h, depth: 1 })
                        .mip_levels(1)
                        .array_layers(1)
                        .samples(vk::SampleCountFlags::TYPE_1)
                        .tiling(vk::ImageTiling::OPTIMAL)
                        .usage(usage),
                    None,
                )
                .unwrap();
            let req = self.dev.get_image_memory_requirements(img);
            let mem = self
                .dev
                .allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(self.memory_type(req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)), None)
                .unwrap();
            self.dev.bind_image_memory(img, mem, 0).unwrap();
            let view = self
                .dev
                .create_image_view(&vk::ImageViewCreateInfo::default().image(img).view_type(vk::ImageViewType::TYPE_2D).format(format).subresource_range(color_range()), None)
                .unwrap();
            Image { img, mem, view }
        }
    }

    fn free_buffer(&self, b: Buffer) {
        unsafe {
            self.dev.destroy_buffer(b.buf, None);
            self.dev.free_memory(b.mem, None);
        }
    }

    fn free_image(&self, i: Image) {
        unsafe {
            self.dev.destroy_image_view(i.view, None);
            self.dev.destroy_image(i.img, None);
            self.dev.free_memory(i.mem, None);
        }
    }

    // Record one-off commands and wait for them.
    fn one_off(&mut self, f: impl FnOnce(&ash::Device, vk::CommandBuffer)) {
        self.begin();
        f(&self.dev, self.cmd);
        self.submit(&[], &[]);
        self.wait();
    }

    fn wait(&mut self) {
        if self.in_flight {
            unsafe {
                let _ = self.dev.wait_for_fences(&[self.fence], true, u64::MAX);
                let _ = self.dev.reset_fences(&[self.fence]);
            }
            self.in_flight = false;
        }
    }

    fn begin(&mut self) {
        if self.open {
            return;
        }
        self.wait();
        unsafe {
            let _ = self.dev.reset_command_buffer(self.cmd, vk::CommandBufferResetFlags::empty());
            let _ = self.dev.begin_command_buffer(self.cmd, &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT));
        }
        self.ring_used = 0;
        self.open = true;
    }

    fn submit(&mut self, wait: &[vk::Semaphore], signal: &[vk::Semaphore]) {
        if !self.open {
            return;
        }
        unsafe {
            let _ = self.dev.end_command_buffer(self.cmd);
            let stages = [vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT];
            let cmds = [self.cmd];
            let info = vk::SubmitInfo::default().wait_semaphores(wait).wait_dst_stage_mask(&stages[..wait.len()]).command_buffers(&cmds).signal_semaphores(signal);
            let _ = self.dev.queue_submit(self.queue, &[info], self.fence);
        }
        self.in_flight = true;
        self.open = false;
    }

    fn ring(&mut self, size: u64, align: u64) -> (u64, *mut u8) {
        self.begin();
        let mut at = self.ring_used.div_ceil(align) * align;
        if at + size > RING {
            self.submit(&[], &[]);
            self.wait();
            self.begin();
            at = 0;
        }
        self.ring_used = at + size;
        (at, unsafe { self.ring_ptr.add(at as usize) })
    }

    fn copy_to_image(&mut self, img: vk::Image, x: u32, y: u32, w: u32, h: u32, bytes: &[u8]) {
        let (at, ptr) = self.ring(bytes.len() as u64, 16);
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
            let region = vk::BufferImageCopy::default()
                .buffer_offset(at)
                .image_subresource(vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1))
                .image_offset(vk::Offset3D { x: x as i32, y: y as i32, z: 0 })
                .image_extent(vk::Extent3D { width: w, height: h, depth: 1 });
            self.dev.cmd_copy_buffer_to_image(self.cmd, self.ring.buf, img, vk::ImageLayout::GENERAL, &[region]);
        }
    }

    fn make_swapchain(&mut self, w: u32, h: u32) {
        unsafe {
            let _ = self.dev.device_wait_idle();
            // An image taken but not drawn leaves `acquired` signalled: a
            // fresh semaphore for the new swapchain.
            if self.ticket.take().is_some() {
                self.dev.destroy_semaphore(self.acquired, None);
                self.acquired = self.dev.create_semaphore(&vk::SemaphoreCreateInfo::default(), None).unwrap();
            }
            for fb in self.framebuffers.drain(..) {
                self.dev.destroy_framebuffer(fb, None);
            }
            for v in self.views.drain(..) {
                self.dev.destroy_image_view(v, None);
            }
            for s in self.render_done.drain(..) {
                self.dev.destroy_semaphore(s, None);
            }
            let caps = self.surf_i.get_physical_device_surface_capabilities(self.pd, self.surface).unwrap();
            let extent = if caps.current_extent.width != u32::MAX { caps.current_extent } else { vk::Extent2D { width: w, height: h } };
            let old = self.swapchain;
            self.swapchain = self
                .sw
                .create_swapchain(
                    &vk::SwapchainCreateInfoKHR::default()
                        .surface(self.surface)
                        .min_image_count(std::env::var("SVVKIMAGES").ok().and_then(|v| v.parse().ok()).unwrap_or(2).max(caps.min_image_count))
                        .image_format(self.format)
                        .image_color_space(vk::ColorSpaceKHR::SRGB_NONLINEAR)
                        .image_extent(extent)
                        .image_array_layers(1)
                        .image_usage(vk::ImageUsageFlags::COLOR_ATTACHMENT | (caps.supported_usage_flags & vk::ImageUsageFlags::TRANSFER_SRC))
                        .image_sharing_mode(vk::SharingMode::EXCLUSIVE)
                        .pre_transform(caps.current_transform)
                        .composite_alpha(vk::CompositeAlphaFlagsKHR::OPAQUE)
                        .present_mode(self.mode)
                        .clipped(true)
                        .old_swapchain(old),
                    None,
                )
                .unwrap();
            if old != vk::SwapchainKHR::null() {
                self.sw.destroy_swapchain(old, None);
            }
            self.images = self.sw.get_swapchain_images(self.swapchain).unwrap();
            self.shown = vec![None; self.images.len()];
            self.history.clear();
            for &img in &self.images {
                let view = self
                    .dev
                    .create_image_view(&vk::ImageViewCreateInfo::default().image(img).view_type(vk::ImageViewType::TYPE_2D).format(self.format).subresource_range(color_range()), None)
                    .unwrap();
                let views = [view];
                let fb = self
                    .dev
                    .create_framebuffer(&vk::FramebufferCreateInfo::default().render_pass(self.pass).attachments(&views).width(extent.width).height(extent.height).layers(1), None)
                    .unwrap();
                self.views.push(view);
                self.framebuffers.push(fb);
                self.render_done.push(self.dev.create_semaphore(&vk::SemaphoreCreateInfo::default(), None).unwrap());
            }
            (self.w, self.h) = (extent.width, extent.height);
        }
    }

    fn record_pass(&mut self, pass: vk::RenderPass, fb: vk::Framebuffer, f: &Frame, spans: &[(u32, u32)]) {
        unsafe {
            let d = &self.dev;
            // Copies before reads.
            let barrier = vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::TRANSFER_WRITE).dst_access_mask(vk::AccessFlags::SHADER_READ);
            d.cmd_pipeline_barrier(self.cmd, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::FRAGMENT_SHADER, vk::DependencyFlags::empty(), &[barrier], &[], &[]);
            let area = vk::Rect2D { offset: vk::Offset2D::default(), extent: vk::Extent2D { width: f.width, height: f.height } };
            d.cmd_begin_render_pass(self.cmd, &vk::RenderPassBeginInfo::default().render_pass(pass).framebuffer(fb).render_area(area), vk::SubpassContents::INLINE);
            d.cmd_bind_pipeline(self.cmd, vk::PipelineBindPoint::GRAPHICS, self.pipeline);
            d.cmd_set_viewport(self.cmd, 0, &[vk::Viewport { x: 0.0, y: 0.0, width: f.width as f32, height: f.height as f32, min_depth: 0.0, max_depth: 1.0 }]);
            d.cmd_bind_descriptor_sets(self.cmd, vk::PipelineBindPoint::GRAPHICS, self.layout, 0, &[self.set], &[]);
            let bytes = std::slice::from_raw_parts(f as *const Frame as *const u8, std::mem::size_of::<Frame>());
            d.cmd_push_constants(self.cmd, self.layout, vk::ShaderStageFlags::FRAGMENT, 0, bytes);
            for &(top, bottom) in spans {
                let bottom = bottom.min(f.height);
                if bottom <= top {
                    continue;
                }
                d.cmd_set_scissor(self.cmd, 0, &[vk::Rect2D { offset: vk::Offset2D { x: 0, y: top as i32 }, extent: vk::Extent2D { width: f.width, height: bottom - top } }]);
                d.cmd_draw(self.cmd, 3, 1, 0, 0);
            }
            d.cmd_end_render_pass(self.cmd);
        }
    }

    // Bench: record copying swapchain image `index` (just rendered, in
    // PRESENT_SRC) to a host-visible buffer, leaving it ready to present.
    fn record_readback(&mut self, index: usize, w: u32, h: u32) -> Buffer {
        let out = self.buffer(w as u64 * h as u64 * 4, vk::BufferUsageFlags::TRANSFER_DST, vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT);
        let img = self.images[index];
        let barrier = |old, new, src, dst| vk::ImageMemoryBarrier::default().old_layout(old).new_layout(new).src_access_mask(src).dst_access_mask(dst).image(img).subresource_range(color_range());
        unsafe {
            let d = &self.dev;
            let to_copy = barrier(vk::ImageLayout::PRESENT_SRC_KHR, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, vk::AccessFlags::COLOR_ATTACHMENT_WRITE, vk::AccessFlags::TRANSFER_READ);
            d.cmd_pipeline_barrier(self.cmd, vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT, vk::PipelineStageFlags::TRANSFER, vk::DependencyFlags::empty(), &[], &[], &[to_copy]);
            let region = vk::BufferImageCopy::default()
                .image_subresource(vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1))
                .image_extent(vk::Extent3D { width: w, height: h, depth: 1 });
            d.cmd_copy_image_to_buffer(self.cmd, img, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, out.buf, &[region]);
            let back = barrier(vk::ImageLayout::TRANSFER_SRC_OPTIMAL, vk::ImageLayout::PRESENT_SRC_KHR, vk::AccessFlags::TRANSFER_READ, vk::AccessFlags::empty());
            d.cmd_pipeline_barrier(self.cmd, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::BOTTOM_OF_PIPE, vk::DependencyFlags::empty(), &[], &[], &[back]);
        }
        out
    }

    fn update_set(&self) {
        let Some(cells) = &self.cells else { return };
        unsafe {
            let b0 = [vk::DescriptorBufferInfo { buffer: cells.buf, offset: 0, range: vk::WHOLE_SIZE }];
            let b1 = [vk::DescriptorBufferInfo { buffer: self.layers.buf, offset: 0, range: vk::WHOLE_SIZE }];
            let i2 = [vk::DescriptorImageInfo { sampler: vk::Sampler::null(), image_view: self.atlas.view, image_layout: vk::ImageLayout::GENERAL }];
            let i3 = [vk::DescriptorImageInfo { sampler: vk::Sampler::null(), image_view: self.luts.view, image_layout: vk::ImageLayout::GENERAL }];
            let i4 = [vk::DescriptorImageInfo { sampler: self.sampler, image_view: vk::ImageView::null(), image_layout: vk::ImageLayout::UNDEFINED }];
            let writes = [
                vk::WriteDescriptorSet::default().dst_set(self.set).dst_binding(0).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).buffer_info(&b0),
                vk::WriteDescriptorSet::default().dst_set(self.set).dst_binding(1).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).buffer_info(&b1),
                vk::WriteDescriptorSet::default().dst_set(self.set).dst_binding(2).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).image_info(&i2),
                vk::WriteDescriptorSet::default().dst_set(self.set).dst_binding(3).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).image_info(&i3),
                vk::WriteDescriptorSet::default().dst_set(self.set).dst_binding(4).descriptor_type(vk::DescriptorType::SAMPLER).image_info(&i4),
            ];
            self.dev.update_descriptor_sets(&writes, &[]);
        }
    }

    pub fn new(hwnd: HWND) -> Result<Vulkan, String> {
        unsafe {
            let entry = ash::Entry::load().map_err(|e| e.to_string())?;
            let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_1);
            let exts = [ash::khr::surface::NAME.as_ptr(), ash::khr::win32_surface::NAME.as_ptr()];
            let inst = entry.create_instance(&vk::InstanceCreateInfo::default().application_info(&app).enabled_extension_names(&exts), None).map_err(|e| e.to_string())?;
            let surf_i = ash::khr::surface::Instance::new(&entry, &inst);
            let w32 = ash::khr::win32_surface::Instance::new(&entry, &inst);
            let hinst = GetModuleHandleW(None).map_err(|e| e.to_string())?;
            let surface = w32.create_win32_surface(&vk::Win32SurfaceCreateInfoKHR::default().hinstance(hinst.0 as isize).hwnd(hwnd.0 as isize), None).map_err(|e| e.to_string())?;
            // The device that can present to the window, discrete first.
            let mut candidates = Vec::new();
            for pd in inst.enumerate_physical_devices().map_err(|e| e.to_string())? {
                let props = inst.get_physical_device_properties(pd);
                for (i, q) in inst.get_physical_device_queue_family_properties(pd).iter().enumerate() {
                    if q.queue_flags.contains(vk::QueueFlags::GRAPHICS) && surf_i.get_physical_device_surface_support(pd, i as u32, surface).unwrap_or(false) {
                        candidates.push((props.device_type != vk::PhysicalDeviceType::DISCRETE_GPU, pd, i as u32));
                        break;
                    }
                }
            }
            candidates.sort_by_key(|c| c.0);
            let &(_, pd, qf) = candidates.first().ok_or("no Vulkan device can present to the window")?;
            let qci = [vk::DeviceQueueCreateInfo::default().queue_family_index(qf).queue_priorities(&[1.0])];
            let incremental = inst
                .enumerate_device_extension_properties(pd)
                .unwrap_or_default()
                .iter()
                .any(|e| e.extension_name_as_c_str() == Ok(ash::khr::incremental_present::NAME));
            eprintln!("vulkan: VK_KHR_incremental_present {}", if incremental { "yes" } else { "no" });
            for e in inst.enumerate_device_extension_properties(pd).unwrap_or_default() {
                let n = e.extension_name_as_c_str().unwrap_or_default().to_string_lossy();
                if n.contains("present") || n.contains("display_timing") || n.contains("timing") {
                    eprintln!("vulkan: has {n}");
                }
            }
            let mut dev_exts = vec![ash::khr::swapchain::NAME.as_ptr()];
            if incremental {
                dev_exts.push(ash::khr::incremental_present::NAME.as_ptr());
            }
            let has = |name: &std::ffi::CStr| inst.enumerate_device_extension_properties(pd).unwrap_or_default().iter().any(|e| e.extension_name_as_c_str() == Ok(name));
            let wait = has(ash::khr::present_id::NAME) && has(ash::khr::present_wait::NAME);
            if wait {
                dev_exts.push(ash::khr::present_id::NAME.as_ptr());
                dev_exts.push(ash::khr::present_wait::NAME.as_ptr());
            }
            let mut id_features = vk::PhysicalDevicePresentIdFeaturesKHR::default().present_id(true);
            let mut wait_features = vk::PhysicalDevicePresentWaitFeaturesKHR::default().present_wait(true);
            let mut dci = vk::DeviceCreateInfo::default().queue_create_infos(&qci).enabled_extension_names(&dev_exts);
            if wait {
                dci = dci.push_next(&mut id_features).push_next(&mut wait_features);
            }
            let dev = inst.create_device(pd, &dci, None).map_err(|e| e.to_string())?;
            let screen = std::sync::Arc::new(std::sync::Mutex::new((0u64, 0.0f64)));
            let waiter = wait.then(|| {
                let pw = ash::khr::present_wait::Device::new(&inst, &dev);
                let (tx, rx) = std::sync::mpsc::channel::<(vk::SwapchainKHR, u64, i64)>();
                let screen = screen.clone();
                std::thread::spawn(move || {
                    for (sc, id, at) in rx {
                        // Given up after 200 ms (a hidden window), so the
                        // app never waits on a present that won't be shown.
                        let ok = pw.wait_for_present(sc, id, 200_000_000).is_ok();
                        let now = super::qpc();
                        if ok && crate::presentlog::enabled() {
                            crate::presentlog::shown(id, now);
                        }
                        *screen.lock().unwrap() = (id, if ok { super::qpc_ms(now - at) } else { -1.0 });
                    }
                });
                tx
            });
            let queue = dev.get_device_queue(qf, 0);
            let sw = ash::khr::swapchain::Device::new(&inst, &dev);
            let mem_props = inst.get_physical_device_memory_properties(pd);

            let format = vk::Format::B8G8R8A8_UNORM;
            let modes = surf_i.get_physical_device_surface_present_modes(pd, surface).unwrap_or_default();
            let mode = match std::env::var("SVVKMODE").as_deref() {
                Ok("fifo") => vk::PresentModeKHR::FIFO,
                Ok("immediate") => vk::PresentModeKHR::IMMEDIATE,
                _ if modes.contains(&vk::PresentModeKHR::MAILBOX) => vk::PresentModeKHR::MAILBOX,
                _ => vk::PresentModeKHR::FIFO,
            };

            let attachment = |load, initial_layout, final_layout| {
                [vk::AttachmentDescription::default()
                    .format(format)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .load_op(load)
                    .store_op(vk::AttachmentStoreOp::STORE)
                    .initial_layout(initial_layout)
                    .final_layout(final_layout)]
            };
            let refs = [vk::AttachmentReference { attachment: 0, layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL }];
            let subpass = [vk::SubpassDescription::default().pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS).color_attachments(&refs)];
            let dep = [vk::SubpassDependency::default()
                .src_subpass(vk::SUBPASS_EXTERNAL)
                .dst_subpass(0)
                .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
                .dst_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
                .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)];
            let a = attachment(vk::AttachmentLoadOp::LOAD, vk::ImageLayout::PRESENT_SRC_KHR, vk::ImageLayout::PRESENT_SRC_KHR);
            let pass = dev.create_render_pass(&vk::RenderPassCreateInfo::default().attachments(&a).subpasses(&subpass).dependencies(&dep), None).unwrap();
            let a = attachment(vk::AttachmentLoadOp::DONT_CARE, vk::ImageLayout::UNDEFINED, vk::ImageLayout::PRESENT_SRC_KHR);
            let pass_fresh = dev.create_render_pass(&vk::RenderPassCreateInfo::default().attachments(&a).subpasses(&subpass).dependencies(&dep), None).unwrap();
            let a = attachment(vk::AttachmentLoadOp::DONT_CARE, vk::ImageLayout::UNDEFINED, vk::ImageLayout::TRANSFER_SRC_OPTIMAL);
            let pass_offscreen = dev.create_render_pass(&vk::RenderPassCreateInfo::default().attachments(&a).subpasses(&subpass).dependencies(&dep), None).unwrap();

            let binding = |b: u32, t| vk::DescriptorSetLayoutBinding::default().binding(b).descriptor_type(t).descriptor_count(1).stage_flags(vk::ShaderStageFlags::FRAGMENT);
            let bindings = [
                binding(0, vk::DescriptorType::STORAGE_BUFFER),
                binding(1, vk::DescriptorType::STORAGE_BUFFER),
                binding(2, vk::DescriptorType::SAMPLED_IMAGE),
                binding(3, vk::DescriptorType::SAMPLED_IMAGE),
                binding(4, vk::DescriptorType::SAMPLER),
            ];
            let set_layout = dev.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings), None).unwrap();
            let push = [vk::PushConstantRange { stage_flags: vk::ShaderStageFlags::FRAGMENT, offset: 0, size: std::mem::size_of::<Frame>() as u32 }];
            let set_layouts = [set_layout];
            let layout = dev.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&set_layouts).push_constant_ranges(&push), None).unwrap();
            let sizes = [vk::DescriptorPoolSize { ty: vk::DescriptorType::STORAGE_BUFFER, descriptor_count: 2 }, vk::DescriptorPoolSize { ty: vk::DescriptorType::SAMPLED_IMAGE, descriptor_count: 2 },
                vk::DescriptorPoolSize { ty: vk::DescriptorType::SAMPLER, descriptor_count: 1 },
            ];
            let pool = dev.create_descriptor_pool(&vk::DescriptorPoolCreateInfo::default().max_sets(1).pool_sizes(&sizes), None).unwrap();
            let set = dev.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(pool).set_layouts(&set_layouts)).unwrap()[0];
            let sampler = dev.create_sampler(&vk::SamplerCreateInfo::default(), None).unwrap();

            let vs_code = spirv(include_str!("grid.vert"), naga::ShaderStage::Vertex);
            let fs_code = spirv(include_str!("grid.frag"), naga::ShaderStage::Fragment);
            let vs = dev.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&vs_code), None).unwrap();
            let fs = dev.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&fs_code), None).unwrap();
            let stages = [
                vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::VERTEX).module(vs).name(c"main"),
                vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::FRAGMENT).module(fs).name(c"main"),
            ];
            let vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
            let assembly = vk::PipelineInputAssemblyStateCreateInfo::default().topology(vk::PrimitiveTopology::TRIANGLE_LIST);
            let viewport = vk::PipelineViewportStateCreateInfo::default().viewport_count(1).scissor_count(1);
            let raster = vk::PipelineRasterizationStateCreateInfo::default().polygon_mode(vk::PolygonMode::FILL).cull_mode(vk::CullModeFlags::NONE).line_width(1.0);
            let ms = vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(vk::SampleCountFlags::TYPE_1);
            let blend_att = [vk::PipelineColorBlendAttachmentState::default().color_write_mask(vk::ColorComponentFlags::RGBA)];
            let blend = vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend_att);
            let dynamic = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
            let dynamic = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic);
            let info = vk::GraphicsPipelineCreateInfo::default()
                .stages(&stages)
                .vertex_input_state(&vertex_input)
                .input_assembly_state(&assembly)
                .viewport_state(&viewport)
                .rasterization_state(&raster)
                .multisample_state(&ms)
                .color_blend_state(&blend)
                .dynamic_state(&dynamic)
                .layout(layout)
                .render_pass(pass);
            let pipeline = dev.create_graphics_pipelines(vk::PipelineCache::null(), &[info], None).map_err(|e| e.1.to_string())?[0];
            dev.destroy_shader_module(vs, None);
            dev.destroy_shader_module(fs, None);

            let cmd_pool = dev.create_command_pool(&vk::CommandPoolCreateInfo::default().queue_family_index(qf).flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER), None).unwrap();
            let cmd = dev.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(cmd_pool).level(vk::CommandBufferLevel::PRIMARY).command_buffer_count(1)).unwrap()[0];
            let fence = dev.create_fence(&vk::FenceCreateInfo::default(), None).unwrap();
            let acquired = dev.create_semaphore(&vk::SemaphoreCreateInfo::default(), None).unwrap();

            let mut v = Vulkan {
                _entry: entry,
                inst,
                surf_i,
                surface,
                pd,
                mem_props,
                dev,
                queue,
                sw,
                swapchain: vk::SwapchainKHR::null(),
                format,
                mode,
                images: Vec::new(),
                views: Vec::new(),
                shown: Vec::new(),
                history: VecDeque::new(),
                frame: 0,
                incremental,
                capture: false,
                captured: None,
                present_id: wait.then_some(0),
                waiter,
                screen,
                ticket: None,
                cells_ptr: std::ptr::null_mut(),
                framebuffers: Vec::new(),
                render_done: Vec::new(),
                acquired,
                pass,
                pass_fresh,
                pass_offscreen,
                layout,
                pipeline,
                set_layout,
                pool,
                set,
                sampler,
                cmd_pool,
                cmd,
                fence,
                in_flight: false,
                open: false,
                ring: Buffer { buf: vk::Buffer::null(), mem: vk::DeviceMemory::null() },
                ring_ptr: std::ptr::null_mut(),
                ring_used: 0,
                cells: None,
                layers: Buffer { buf: vk::Buffer::null(), mem: vk::DeviceMemory::null() },
                atlas: Image { img: vk::Image::null(), mem: vk::DeviceMemory::null(), view: vk::ImageView::null() },
                luts: Image { img: vk::Image::null(), mem: vk::DeviceMemory::null(), view: vk::ImageView::null() },
                w: 0,
                h: 0,
            };
            v.ring = v.buffer(RING, vk::BufferUsageFlags::TRANSFER_SRC, vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT);
            v.ring_ptr = v.dev.map_memory(v.ring.mem, 0, RING, vk::MemoryMapFlags::empty()).unwrap() as *mut u8;
            v.layers = v.buffer(MAX_LAYERS as u64 * 32, vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_DST, vk::MemoryPropertyFlags::DEVICE_LOCAL);
            let usage = vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST;
            v.atlas = v.image(ATLAS, ATLAS, vk::Format::R8G8B8A8_UINT, usage);
            v.luts = v.image(256, MAX_LUTS * 4, vk::Format::R8_UINT, usage);
            let (atlas, luts) = (v.atlas.img, v.luts.img);
            v.one_off(|d, cmd| {
                let to_general = |img| {
                    vk::ImageMemoryBarrier::default()
                        .old_layout(vk::ImageLayout::UNDEFINED)
                        .new_layout(vk::ImageLayout::GENERAL)
                        .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE | vk::AccessFlags::SHADER_READ)
                        .image(img)
                        .subresource_range(color_range())
                };
                d.cmd_pipeline_barrier(cmd, vk::PipelineStageFlags::TOP_OF_PIPE, vk::PipelineStageFlags::TRANSFER, vk::DependencyFlags::empty(), &[], &[], &[to_general(atlas), to_general(luts)]);
            });
            Ok(v)
        }
    }
}

fn color_range() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR).level_count(1).layer_count(1)
}

impl Backend for Vulkan {
    fn resize(&mut self, w: u32, h: u32) {
        if (w, h) == (self.w, self.h) || w == 0 || h == 0 {
            return;
        }
        self.submit(&[], &[]);
        self.wait();
        self.make_swapchain(w, h);
    }

    fn cells_capacity(&mut self, count: usize) {
        self.submit(&[], &[]);
        self.wait();
        if let Some(old) = self.cells.take() {
            self.free_buffer(old);
        }
        // Host-visible (and device-local where the GPU allows: resizable
        // BAR), mapped for good: write_cells writes the cells in place.
        let usage = vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_DST;
        let size = count as u64 * 16;
        let host = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
        let flags = if self.has_memory(host | vk::MemoryPropertyFlags::DEVICE_LOCAL) { host | vk::MemoryPropertyFlags::DEVICE_LOCAL } else { host };
        let b = self.buffer(size, usage, flags);
        self.cells_ptr = unsafe { self.dev.map_memory(b.mem, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty()) }.map_or(std::ptr::null_mut(), |p| p as *mut u8);
        self.cells = Some(b);
        self.update_set();
    }

    fn write_cells(&mut self, first: usize, cells: &[[u32; 4]]) {
        let size = std::mem::size_of_val(cells) as u64;
        let Some(dst) = self.cells.as_ref().map(|b| b.buf) else { return };
        if size == 0 {
            return;
        }
        if !self.cells_ptr.is_null() {
            // Once the last frame is done reading them (begin waits for it);
            // a submit makes host writes visible to the GPU.
            self.begin();
            unsafe { std::ptr::copy_nonoverlapping(cells.as_ptr() as *const u8, self.cells_ptr.add(first * 16), size as usize) };
            return;
        }
        let (at, ptr) = self.ring(size, 16);
        unsafe {
            std::ptr::copy_nonoverlapping(cells.as_ptr() as *const u8, ptr, size as usize);
            self.dev.cmd_copy_buffer(self.cmd, self.ring.buf, dst, &[vk::BufferCopy { src_offset: at, dst_offset: first as u64 * 16, size }]);
        }
    }

    fn write_layers(&mut self, first: usize, layers: &[[u32; 8]]) {
        let size = std::mem::size_of_val(layers) as u64;
        if size == 0 {
            return;
        }
        let (at, ptr) = self.ring(size, 16);
        unsafe {
            std::ptr::copy_nonoverlapping(layers.as_ptr() as *const u8, ptr, size as usize);
            self.dev.cmd_copy_buffer(self.cmd, self.ring.buf, self.layers.buf, &[vk::BufferCopy { src_offset: at, dst_offset: first as u64 * 32, size }]);
        }
    }

    fn write_atlas(&mut self, x: u32, y: u32, w: u32, h: u32, rgba: &[u8]) {
        let img = self.atlas.img;
        self.copy_to_image(img, x, y, w, h, rgba);
    }

    fn write_luts(&mut self, first_row: u32, rows: &[[u8; 256]]) {
        let img = self.luts.img;
        let bytes = unsafe { std::slice::from_raw_parts(rows.as_ptr() as *const u8, rows.len() * 256) };
        self.copy_to_image(img, 0, first_row, 256, rows.len() as u32, bytes);
    }

    fn draw(&mut self, f: &Frame, changed: Option<&[(u32, u32)]>) {
        if self.framebuffers.is_empty() || self.cells.is_none() {
            return;
        }
        self.begin();
        let taken = match self.ticket.take() {
            Some(i) => Ok((i as u32, false)),
            None => unsafe { self.sw.acquire_next_image(self.swapchain, u64::MAX, self.acquired, vk::Fence::null()) },
        };
        let index = match taken {
            Ok((i, _)) => i as usize,
            Err(_) => {
                // Out of date: make it again and skip this frame.
                self.submit(&[], &[]);
                self.wait();
                let (w, h) = (self.w, self.h);
                self.make_swapchain(w, h);
                return;
            }
        };
        let mut f = *f;
        (f.width, f.height) = (f.width.min(self.w), f.height.min(self.h));
        self.frame += 1;
        self.history.push_back((self.frame, changed.map(|c| c.to_vec())));
        if self.history.len() > HISTORY {
            self.history.pop_front();
        }
        // Rows changed since this image last showed a frame, if known.
        let since = self.shown[index].and_then(|last| {
            if self.history.front().is_none_or(|h| h.0 > last + 1) {
                return None; // older than the history
            }
            let mut spans = Vec::new();
            for (_, c) in self.history.iter().filter(|h| h.0 > last) {
                spans.extend_from_slice(c.as_deref()?);
            }
            Some(super::merge(spans))
        });
        let all = [(0, f.height)];
        // SVVKFULL: discard and redraw everything each frame (to compare).
        let full = std::env::var_os("SVVKFULL").is_some();
        let since = if full { None } else { since };
        let fresh = full || self.shown[index].is_none();
        let (pass, spans) = match &since {
            Some(s) => (self.pass, s.as_slice()),
            None if !fresh => (self.pass, &all[..]),
            None => (self.pass_fresh, &all[..]),
        };
        self.record_pass(pass, self.framebuffers[index], &f, spans);
        self.shown[index] = Some(self.frame);
        let readback = self.capture.then(|| self.record_readback(index, f.width, f.height));
        let done = self.render_done[index];
        self.submit(&[self.acquired], &[done]);
        unsafe {
            let (waits, chains, indices) = ([done], [self.swapchain], [index as u32]);
            let mut info = vk::PresentInfoKHR::default().wait_semaphores(&waits).swapchains(&chains).image_indices(&indices);
            let rects: Vec<vk::RectLayerKHR> = changed
                .unwrap_or(&all)
                .iter()
                .map(|&(t, b)| vk::RectLayerKHR { offset: vk::Offset2D { x: 0, y: t as i32 }, extent: vk::Extent2D { width: f.width, height: b.min(f.height).saturating_sub(t) }, layer: 0 })
                .collect();
            let region = [vk::PresentRegionKHR::default().rectangles(&rects)];
            let mut regions = vk::PresentRegionsKHR::default().regions(&region);
            if self.incremental {
                info = info.push_next(&mut regions);
            }
            let id = self.present_id.as_mut().map(|n| {
                *n += 1;
                [*n]
            });
            let mut present_id = vk::PresentIdKHR::default().present_ids(id.as_ref().map_or(&[][..], |a| &a[..]));
            if id.is_some() {
                info = info.push_next(&mut present_id);
            }
            let t = crate::presentlog::now();
            let _ = self.sw.queue_present(self.queue, &info);
            if let (Some([n]), Some(w)) = (id, &self.waiter) {
                crate::presentlog::present_numbered(t, n);
                let _ = w.send((self.swapchain, n, t));
            }
        }
        if let Some(out) = readback {
            self.wait();
            unsafe {
                let p = self.dev.map_memory(out.mem, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty()).unwrap() as *const u32;
                self.captured = Some(std::slice::from_raw_parts(p, (f.width * f.height) as usize).iter().map(|p| p & 0xffffff).collect());
                self.dev.unmap_memory(out.mem);
            }
            self.free_buffer(out);
        }
    }

    fn ready(&mut self) -> bool {
        if self.ticket.is_some() {
            return true;
        }
        // One frame queued: the last present must be on screen first.
        if let Some(n) = self.present_id {
            if self.screen.lock().unwrap().0 < n {
                return false;
            }
        }
        match unsafe { self.sw.acquire_next_image(self.swapchain, 0, self.acquired, vk::Fence::null()) } {
            Ok((i, _)) => {
                self.ticket = Some(i as usize);
                true
            }
            Err(vk::Result::NOT_READY | vk::Result::TIMEOUT) => false,
            Err(_) => true, // out of date: draw remakes the swapchain
        }
    }

    fn keep_alive(&mut self, f: &Frame) {
        if self.ready() {
            self.draw(f, Some(&[]));
        }
    }

    fn direct(&mut self, frame_ms: f64) -> Option<bool> {
        let n = self.present_id?;
        let (id, ms) = *self.screen.lock().unwrap();
        if n == 0 || id < n {
            return None; // not shown yet
        }
        Some(ms >= 0.0 && ms < frame_ms + 1.0)
    }

    fn capture(&mut self, on: bool) {
        self.capture = on;
    }

    fn presented(&mut self) -> Option<Vec<u32>> {
        self.captured.take()
    }

    fn sync(&mut self) {
        self.submit(&[], &[]);
        self.wait();
    }

    fn read(&mut self, f: &Frame) -> Vec<u32> {
        let (w, h) = (f.width, f.height);
        let target = self.image(w, h, self.format, vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC);
        let out = self.buffer(w as u64 * h as u64 * 4, vk::BufferUsageFlags::TRANSFER_DST, vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT);
        unsafe {
            let views = [target.view];
            let fb = self.dev.create_framebuffer(&vk::FramebufferCreateInfo::default().render_pass(self.pass_offscreen).attachments(&views).width(w).height(h).layers(1), None).unwrap();
            self.begin();
            self.record_pass(self.pass_offscreen, fb, f, &[(0, h)]);
            let region = vk::BufferImageCopy::default()
                .image_subresource(vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1))
                .image_extent(vk::Extent3D { width: w, height: h, depth: 1 });
            self.dev.cmd_copy_image_to_buffer(self.cmd, target.img, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, out.buf, &[region]);
            self.submit(&[], &[]);
            self.wait();
            let p = self.dev.map_memory(out.mem, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty()).unwrap() as *const u32;
            let v = std::slice::from_raw_parts(p, (w * h) as usize).iter().map(|p| p & 0xffffff).collect();
            self.dev.unmap_memory(out.mem);
            self.dev.destroy_framebuffer(fb, None);
            self.free_buffer(out);
            self.free_image(target);
            v
        }
    }
}

impl Drop for Vulkan {
    fn drop(&mut self) {
        unsafe {
            let _ = self.dev.device_wait_idle();
            for fb in self.framebuffers.drain(..) {
                self.dev.destroy_framebuffer(fb, None);
            }
            for v in self.views.drain(..) {
                self.dev.destroy_image_view(v, None);
            }
            for s in self.render_done.drain(..) {
                self.dev.destroy_semaphore(s, None);
            }
            self.sw.destroy_swapchain(self.swapchain, None);
            if let Some(c) = self.cells.take() {
                self.free_buffer(c);
            }
            let ring = std::mem::replace(&mut self.ring, Buffer { buf: vk::Buffer::null(), mem: vk::DeviceMemory::null() });
            self.free_buffer(ring);
            let layers = std::mem::replace(&mut self.layers, Buffer { buf: vk::Buffer::null(), mem: vk::DeviceMemory::null() });
            self.free_buffer(layers);
            let null = || Image { img: vk::Image::null(), mem: vk::DeviceMemory::null(), view: vk::ImageView::null() };
            let atlas = std::mem::replace(&mut self.atlas, null());
            self.free_image(atlas);
            let luts = std::mem::replace(&mut self.luts, null());
            self.free_image(luts);
            self.dev.destroy_semaphore(self.acquired, None);
            self.dev.destroy_fence(self.fence, None);
            self.dev.destroy_command_pool(self.cmd_pool, None);
            self.dev.destroy_sampler(self.sampler, None);
            self.dev.destroy_descriptor_pool(self.pool, None);
            self.dev.destroy_pipeline(self.pipeline, None);
            self.dev.destroy_pipeline_layout(self.layout, None);
            self.dev.destroy_descriptor_set_layout(self.set_layout, None);
            self.dev.destroy_render_pass(self.pass, None);
            self.dev.destroy_render_pass(self.pass_fresh, None);
            self.dev.destroy_render_pass(self.pass_offscreen, None);
            self.dev.destroy_device(None);
            self.surf_i.destroy_surface(self.surface, None);
            self.inst.destroy_instance(None);
        }
    }
}
