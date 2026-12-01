// The grid pass on OpenGL 4.5 (WGL on the window), grid.vert/grid.frag
// adjusted for GL at startup. For comparison only, so kept simple: every
// frame redraws the whole window (a window's back buffer isn't kept between
// SwapBuffers), presented with SwapBuffers and swap interval 0 (like
// Present(0)). How NVIDIA shows GL frames depends on its "Vulkan/OpenGL
// present method" setting.
use super::{ATLAS, Backend, Frame, MAX_LAYERS, MAX_LUTS};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Gdi::{GetDC, HDC};
use windows::Win32::Graphics::OpenGL::*;
use windows::core::PCSTR;

const FRAGMENT_SHADER: u32 = 0x8B30;
const VERTEX_SHADER: u32 = 0x8B31;
const COMPILE_STATUS: u32 = 0x8B81;
const LINK_STATUS: u32 = 0x8B82;
const SHADER_STORAGE_BUFFER: u32 = 0x90D2;
const UNIFORM_BUFFER: u32 = 0x8A11;
const DYNAMIC_DRAW: u32 = 0x88E8;
const RGBA8UI: u32 = 0x8D7C;
const R8UI: u32 = 0x8232;
const RGBA_INTEGER: u32 = 0x8D99;
const RED_INTEGER: u32 = 0x8D94;
const TEXTURE0: u32 = 0x84C0;
const BGRA: u32 = 0x80E1;

#[allow(clippy::type_complexity)]
struct Fns {
    create_shader: extern "system" fn(u32) -> u32,
    shader_source: extern "system" fn(u32, i32, *const *const u8, *const i32),
    compile_shader: extern "system" fn(u32),
    get_shaderiv: extern "system" fn(u32, u32, *mut i32),
    get_shader_info_log: extern "system" fn(u32, i32, *mut i32, *mut u8),
    create_program: extern "system" fn() -> u32,
    attach_shader: extern "system" fn(u32, u32),
    link_program: extern "system" fn(u32),
    get_programiv: extern "system" fn(u32, u32, *mut i32),
    get_program_info_log: extern "system" fn(u32, i32, *mut i32, *mut u8),
    use_program: extern "system" fn(u32),
    gen_buffers: extern "system" fn(i32, *mut u32),
    delete_buffers: extern "system" fn(i32, *const u32),
    bind_buffer: extern "system" fn(u32, u32),
    buffer_data: extern "system" fn(u32, isize, *const u8, u32),
    buffer_sub_data: extern "system" fn(u32, isize, isize, *const u8),
    bind_buffer_base: extern "system" fn(u32, u32, u32),
    gen_vertex_arrays: extern "system" fn(i32, *mut u32),
    bind_vertex_array: extern "system" fn(u32),
    active_texture: extern "system" fn(u32),
    tex_storage_2d: extern "system" fn(u32, i32, u32, i32, i32),
}

unsafe fn proc(name: &str) -> *const () {
    let c = std::ffi::CString::new(name).unwrap();
    match unsafe { wglGetProcAddress(PCSTR(c.as_ptr() as *const u8)) } {
        Some(f) => f as *const (),
        None => panic!("OpenGL function {name} missing"),
    }
}

macro_rules! load {
    ($($field:ident = $name:literal),* $(,)?) => {
        Fns { $($field: std::mem::transmute::<*const (), _>(proc($name))),* }
    };
}

pub struct Gl {
    hdc: HDC,
    _ctx: HGLRC,
    f: Fns,
    program: u32,
    cells: u32,
    layers: u32,
    ubo: u32,
    atlas: u32,
    luts: u32,
    w: u32,
    h: u32,
    capture: bool,
    captured: Option<Vec<u32>>,
}

fn shader_sources() -> (String, String) {
    let frag = include_str!("grid.frag")
        .replacen("#version 450\n", "#version 450\nlayout(origin_upper_left) in vec4 gl_FragCoord;\n", 1)
        .replace("layout(push_constant) uniform Frame {", "layout(std140, binding = 0) uniform Frame {")
        .replace("set = 0, ", "")
        .replace("uniform utexture2D", "uniform usampler2D")
        .replace("layout(set = 0, binding = 4) uniform sampler unused; // texelFetch ignores it\n", "")
        .replace("layout(binding = 4) uniform sampler unused; // texelFetch ignores it\n", "")
        .replace("usampler2D(atlas, unused)", "atlas")
        .replace("usampler2D(luts, unused)", "luts");
    let vert = include_str!("grid.vert").replace("gl_VertexIndex", "gl_VertexID");
    (vert, frag)
}

impl Gl {
    pub fn new(hwnd: HWND) -> Result<Gl, String> {
        unsafe {
            let hdc = GetDC(hwnd);
            let pfd = PIXELFORMATDESCRIPTOR {
                nSize: std::mem::size_of::<PIXELFORMATDESCRIPTOR>() as u16,
                nVersion: 1,
                dwFlags: PFD_DRAW_TO_WINDOW | PFD_SUPPORT_OPENGL | PFD_DOUBLEBUFFER,
                iPixelType: PFD_TYPE_RGBA,
                cColorBits: 32,
                ..Default::default()
            };
            let pf = ChoosePixelFormat(hdc, &pfd);
            SetPixelFormat(hdc, pf, &pfd).map_err(|e| e.to_string())?;
            let ctx = wglCreateContext(hdc).map_err(|e| e.to_string())?;
            wglMakeCurrent(hdc, ctx).map_err(|e| e.to_string())?;
            let f = load!(
                create_shader = "glCreateShader",
                shader_source = "glShaderSource",
                compile_shader = "glCompileShader",
                get_shaderiv = "glGetShaderiv",
                get_shader_info_log = "glGetShaderInfoLog",
                create_program = "glCreateProgram",
                attach_shader = "glAttachShader",
                link_program = "glLinkProgram",
                get_programiv = "glGetProgramiv",
                get_program_info_log = "glGetProgramInfoLog",
                use_program = "glUseProgram",
                gen_buffers = "glGenBuffers",
                delete_buffers = "glDeleteBuffers",
                bind_buffer = "glBindBuffer",
                buffer_data = "glBufferData",
                buffer_sub_data = "glBufferSubData",
                bind_buffer_base = "glBindBufferBase",
                gen_vertex_arrays = "glGenVertexArrays",
                bind_vertex_array = "glBindVertexArray",
                active_texture = "glActiveTexture",
                tex_storage_2d = "glTexStorage2D",
            );
            // No vsync wait in SwapBuffers, like Present(0).
            let interval = std::ffi::CString::new("wglSwapIntervalEXT").unwrap();
            if let Some(si) = wglGetProcAddress(PCSTR(interval.as_ptr() as *const u8)) {
                let si: extern "system" fn(i32) -> i32 = std::mem::transmute(si);
                si(0);
            }
            let (vs, fs) = shader_sources();
            let compile = |kind: u32, src: &str| -> Result<u32, String> {
                let s = (f.create_shader)(kind);
                let (ptr, len) = (src.as_ptr(), src.len() as i32);
                (f.shader_source)(s, 1, &ptr, &len);
                (f.compile_shader)(s);
                let mut ok = 0;
                (f.get_shaderiv)(s, COMPILE_STATUS, &mut ok);
                if ok == 0 {
                    let mut log = vec![0u8; 4096];
                    let mut n = 0;
                    (f.get_shader_info_log)(s, 4096, &mut n, log.as_mut_ptr());
                    return Err(String::from_utf8_lossy(&log[..n as usize]).into_owned());
                }
                Ok(s)
            };
            let program = (f.create_program)();
            (f.attach_shader)(program, compile(VERTEX_SHADER, &vs)?);
            (f.attach_shader)(program, compile(FRAGMENT_SHADER, &fs)?);
            (f.link_program)(program);
            let mut ok = 0;
            (f.get_programiv)(program, LINK_STATUS, &mut ok);
            if ok == 0 {
                let mut log = vec![0u8; 4096];
                let mut n = 0;
                (f.get_program_info_log)(program, 4096, &mut n, log.as_mut_ptr());
                return Err(String::from_utf8_lossy(&log[..n as usize]).into_owned());
            }
            let mut vao = 0;
            (f.gen_vertex_arrays)(1, &mut vao);
            (f.bind_vertex_array)(vao);
            let mut bufs = [0u32; 2];
            (f.gen_buffers)(2, bufs.as_mut_ptr());
            let [layers, ubo] = bufs;
            (f.bind_buffer)(SHADER_STORAGE_BUFFER, layers);
            (f.buffer_data)(SHADER_STORAGE_BUFFER, MAX_LAYERS as isize * 32, std::ptr::null(), DYNAMIC_DRAW);
            (f.bind_buffer)(UNIFORM_BUFFER, ubo);
            (f.buffer_data)(UNIFORM_BUFFER, std::mem::size_of::<Frame>() as isize, std::ptr::null(), DYNAMIC_DRAW);
            let mut tex = [0u32; 2];
            glGenTextures(2, tex.as_mut_ptr());
            for (&t, (format, w, h)) in tex.iter().zip([(RGBA8UI, ATLAS, ATLAS), (R8UI, 256, MAX_LUTS * 4)]) {
                glBindTexture(GL_TEXTURE_2D, t);
                (f.tex_storage_2d)(GL_TEXTURE_2D, 1, format, w as i32, h as i32);
                glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST as i32);
                glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST as i32);
            }
            glPixelStorei(GL_UNPACK_ALIGNMENT, 1);
            glPixelStorei(GL_PACK_ALIGNMENT, 4);
            Ok(Gl { hdc, _ctx: ctx, f, program, cells: 0, layers, ubo, atlas: tex[0], luts: tex[1], w: 0, h: 0, capture: false, captured: None })
        }
    }

    // Draw the whole frame into the back buffer.
    fn render(&mut self, f: &Frame) {
        unsafe {
            glViewport(0, 0, self.w as i32, self.h as i32);
            (self.f.bind_buffer)(UNIFORM_BUFFER, self.ubo);
            (self.f.buffer_sub_data)(UNIFORM_BUFFER, 0, std::mem::size_of::<Frame>() as isize, f as *const Frame as *const u8);
            (self.f.bind_buffer_base)(UNIFORM_BUFFER, 0, self.ubo);
            (self.f.bind_buffer_base)(SHADER_STORAGE_BUFFER, 0, self.cells);
            (self.f.bind_buffer_base)(SHADER_STORAGE_BUFFER, 1, self.layers);
            (self.f.active_texture)(TEXTURE0 + 2);
            glBindTexture(GL_TEXTURE_2D, self.atlas);
            (self.f.active_texture)(TEXTURE0 + 3);
            glBindTexture(GL_TEXTURE_2D, self.luts);
            (self.f.use_program)(self.program);
            glDrawArrays(GL_TRIANGLES, 0, 3);
        }
    }

    // The back buffer, top row first, as 0xRRGGBB.
    fn read_back(&self, w: u32, h: u32) -> Vec<u32> {
        let mut px = vec![0u32; (w * h) as usize];
        unsafe {
            glReadBuffer(GL_BACK);
            glReadPixels(0, (self.h - h) as i32, w as i32, h as i32, BGRA, GL_UNSIGNED_BYTE, px.as_mut_ptr() as *mut _);
        }
        let mut out = Vec::with_capacity(px.len());
        for row in px.chunks(w as usize).rev() {
            out.extend(row.iter().map(|p| p & 0xffffff));
        }
        out
    }
}

impl Backend for Gl {
    fn resize(&mut self, w: u32, h: u32) {
        (self.w, self.h) = (w, h);
    }

    fn cells_capacity(&mut self, count: usize) {
        if self.cells != 0 {
            (self.f.delete_buffers)(1, &self.cells);
        }
        (self.f.gen_buffers)(1, &mut self.cells);
        (self.f.bind_buffer)(SHADER_STORAGE_BUFFER, self.cells);
        (self.f.buffer_data)(SHADER_STORAGE_BUFFER, count as isize * 16, std::ptr::null(), DYNAMIC_DRAW);
    }

    fn write_cells(&mut self, first: usize, cells: &[[u32; 4]]) {
        if cells.is_empty() || self.cells == 0 {
            return;
        }
        (self.f.bind_buffer)(SHADER_STORAGE_BUFFER, self.cells);
        (self.f.buffer_sub_data)(SHADER_STORAGE_BUFFER, first as isize * 16, std::mem::size_of_val(cells) as isize, cells.as_ptr() as *const u8);
    }

    fn write_layers(&mut self, first: usize, layers: &[[u32; 8]]) {
        if layers.is_empty() {
            return;
        }
        (self.f.bind_buffer)(SHADER_STORAGE_BUFFER, self.layers);
        (self.f.buffer_sub_data)(SHADER_STORAGE_BUFFER, first as isize * 32, std::mem::size_of_val(layers) as isize, layers.as_ptr() as *const u8);
    }

    fn write_atlas(&mut self, x: u32, y: u32, w: u32, h: u32, rgba: &[u8]) {
        unsafe {
            glBindTexture(GL_TEXTURE_2D, self.atlas);
            glTexSubImage2D(GL_TEXTURE_2D, 0, x as i32, y as i32, w as i32, h as i32, RGBA_INTEGER, GL_UNSIGNED_BYTE, rgba.as_ptr() as *const _);
        }
    }

    fn write_luts(&mut self, first_row: u32, rows: &[[u8; 256]]) {
        unsafe {
            glBindTexture(GL_TEXTURE_2D, self.luts);
            glTexSubImage2D(GL_TEXTURE_2D, 0, 0, first_row as i32, 256, rows.len() as i32, RED_INTEGER, GL_UNSIGNED_BYTE, rows.as_ptr() as *const _);
        }
    }

    fn draw(&mut self, f: &Frame, _changed: Option<&[(u32, u32)]>) {
        if self.cells == 0 || self.w == 0 {
            return;
        }
        self.render(f);
        if self.capture {
            self.captured = Some(self.read_back(f.width, f.height));
        }
        unsafe {
            let _ = SwapBuffers(self.hdc);
        }
    }

    fn capture(&mut self, on: bool) {
        self.capture = on;
    }

    fn presented(&mut self) -> Option<Vec<u32>> {
        self.captured.take()
    }

    fn sync(&mut self) {
        unsafe { glFinish() };
    }

    fn read(&mut self, f: &Frame) -> Vec<u32> {
        self.render(f);
        unsafe { glFinish() };
        self.read_back(f.width, f.height)
    }
}
