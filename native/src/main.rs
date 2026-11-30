#![windows_subsystem = "windows"]
// svanterm, native: Win32 window, CPU rendering (render.rs), libghostty-vt
// terminal core (ghostty/), russh connection (ssh.rs).
//
//   svanterm.exe                   login shell on config.json's sshHost
//   svanterm.exe --exec "<cmd>"    run a command instead of a login shell
//                                  (testing: never touches the user's tmux)
//   svanterm.exe --title "<text>"  window title (testing: a unique title)
mod font;
mod ghostty;
mod known_hosts;
mod render;
mod ssh;

use ghostty::bindings::*;
use std::cell::RefCell;
use std::sync::mpsc::{Receiver, channel};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

const WM_APP_OUTPUT: u32 = WM_APP + 1;

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Config {
    ssh_host: String,
}

fn load_config() -> std::result::Result<Config, String> {
    let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf()));
    let candidates = [exe_dir.map(|d| d.join("config.json")), Some("config.json".into())];
    for path in candidates.into_iter().flatten() {
        if let Ok(text) = std::fs::read_to_string(&path) {
            return serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()));
        }
    }
    Err("config.json not found next to svanterm.exe or in the working directory".into())
}

struct App {
    hwnd: HWND,
    term: ghostty::Terminal,
    rs: ghostty::RenderState,
    keys: ghostty::KeyEncoder,
    fonts: font::Fonts,
    renderer: render::Renderer,
    ssh: ssh::Ssh,
    output: Receiver<Vec<u8>>,
    cols: u16,
    rows: u16,
    high_surrogate: Option<u16>,
    suppress_char: bool,
}

thread_local! { static APP: RefCell<Option<App>> = const { RefCell::new(None) }; }

impl App {
    fn send(&self, data: &[u8]) {
        if !data.is_empty() {
            let _ = self.ssh.tx.send(ssh::Command::Data(data.to_vec()));
        }
    }

    fn draw(&mut self, full: bool) {
        self.renderer.draw(self.hwnd, &self.term, &mut self.rs, &mut self.fonts, full);
    }

    fn on_output(&mut self) {
        let mut any = false;
        while let Ok(chunk) = self.output.try_recv() {
            self.term.write(&chunk);
            any = true;
        }
        if any {
            self.draw(false);
        }
    }

    fn on_size(&mut self, w: i32, h: i32) {
        if w <= 0 || h <= 0 {
            return;
        }
        self.renderer.resize(w, h);
        let cols = (w / self.fonts.cell_w).clamp(1, u16::MAX as i32) as u16;
        let rows = (h / self.fonts.cell_h).clamp(1, u16::MAX as i32) as u16;
        if (cols, rows) != (self.cols, self.rows) {
            self.cols = cols;
            self.rows = rows;
            self.term.resize(cols, rows, self.fonts.cell_w as u32, self.fonts.cell_h as u32);
            let _ = self.ssh.tx.send(ssh::Command::Resize(cols, rows));
        }
        self.draw(true);
    }

    fn mods() -> GhosttyMods {
        let down = |vk: VIRTUAL_KEY| unsafe { GetKeyState(vk.0 as i32) } < 0;
        let mut m = 0;
        if down(VK_SHIFT) {
            m |= GHOSTTY_MODS_SHIFT;
        }
        if down(VK_CONTROL) {
            m |= GHOSTTY_MODS_CTRL;
        }
        if down(VK_MENU) {
            m |= GHOSTTY_MODS_ALT;
        }
        m as GhosttyMods
    }

    // Keys that don't come through WM_CHAR, or must not be sent as their
    // WM_CHAR. Returns true when handled.
    fn on_keydown(&mut self, vk: u16) -> bool {
        let mods = Self::mods();
        let ctrl = mods as u32 & GHOSTTY_MODS_CTRL != 0;
        let shift = mods as u32 & GHOSTTY_MODS_SHIFT != 0;
        if vk == VK_RETURN.0 && (ctrl || shift) {
            // CSI u, so they survive ssh + tmux to the application; the
            // user's tmux binds these (bind-key -n C-Enter / S-Enter).
            self.send(if ctrl { b"\x1b[13;5u" } else { b"\x1b[13;2u" });
            self.suppress_char = true;
            return true;
        }
        if vk == b'V' as u16 && ctrl && shift {
            self.send(b"\x16"); // literal ^V
            self.suppress_char = true;
            return true;
        }
        let key = match VIRTUAL_KEY(vk) {
            VK_UP => GhosttyKey_GHOSTTY_KEY_ARROW_UP,
            VK_DOWN => GhosttyKey_GHOSTTY_KEY_ARROW_DOWN,
            VK_LEFT => GhosttyKey_GHOSTTY_KEY_ARROW_LEFT,
            VK_RIGHT => GhosttyKey_GHOSTTY_KEY_ARROW_RIGHT,
            VK_HOME => GhosttyKey_GHOSTTY_KEY_HOME,
            VK_END => GhosttyKey_GHOSTTY_KEY_END,
            VK_PRIOR => GhosttyKey_GHOSTTY_KEY_PAGE_UP,
            VK_NEXT => GhosttyKey_GHOSTTY_KEY_PAGE_DOWN,
            VK_INSERT => GhosttyKey_GHOSTTY_KEY_INSERT,
            VK_DELETE => GhosttyKey_GHOSTTY_KEY_DELETE,
            VK_BACK => GhosttyKey_GHOSTTY_KEY_BACKSPACE,
            VK_TAB if shift => GhosttyKey_GHOSTTY_KEY_TAB,
            v if (VK_F1.0..=VK_F12.0).contains(&v.0) => GhosttyKey_GHOSTTY_KEY_F1 + (v.0 - VK_F1.0) as GhosttyKey,
            _ => return false,
        };
        let bytes = self.keys.encode(&self.term, key, mods);
        self.send(&bytes);
        // Backspace and Shift+Tab also produce a WM_CHAR.
        self.suppress_char = vk == VK_BACK.0 || vk == VK_TAB.0;
        true
    }

    fn on_char(&mut self, unit: u16, alt: bool) {
        if std::mem::take(&mut self.suppress_char) {
            return;
        }
        let mut units = Vec::with_capacity(2);
        if (0xD800..0xDC00).contains(&unit) {
            self.high_surrogate = Some(unit);
            return;
        }
        if (0xDC00..0xE000).contains(&unit) {
            match self.high_surrogate.take() {
                Some(h) => units.extend([h, unit]),
                None => return,
            }
        } else {
            units.push(unit);
        }
        let text = String::from_utf16_lossy(&units);
        let mut bytes = Vec::with_capacity(text.len() + 1);
        if alt {
            bytes.push(0x1b); // Alt as Meta, like xterm.js
        }
        bytes.extend_from_slice(text.as_bytes());
        self.send(&bytes);
    }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let with_app = |f: &mut dyn FnMut(&mut App)| {
        APP.with(|a| {
            if let Ok(mut a) = a.try_borrow_mut() {
                if let Some(app) = a.as_mut() {
                    f(app);
                }
            }
        })
    };
    unsafe {
        match msg {
            WM_APP_OUTPUT => {
                with_app(&mut |app| app.on_output());
                LRESULT(0)
            }
            WM_SIZE => {
                let (w, h) = ((lp.0 & 0xffff) as i32, ((lp.0 >> 16) & 0xffff) as i32);
                with_app(&mut |app| app.on_size(w, h));
                LRESULT(0)
            }
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                BeginPaint(hwnd, &mut ps);
                let _ = EndPaint(hwnd, &ps);
                with_app(&mut |app| app.draw(true));
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                let mut handled = false;
                with_app(&mut |app| handled = app.on_keydown(wp.0 as u16));
                if handled { LRESULT(0) } else { DefWindowProcW(hwnd, msg, wp, lp) }
            }
            WM_CHAR => {
                with_app(&mut |app| app.on_char(wp.0 as u16, false));
                LRESULT(0)
            }
            WM_SYSCHAR => {
                with_app(&mut |app| app.on_char(wp.0 as u16, true));
                LRESULT(0)
            }
            WM_SETFOCUS | WM_KILLFOCUS => {
                with_app(&mut |app| {
                    app.renderer.focused = msg == WM_SETFOCUS;
                    app.draw(true);
                });
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

fn fatal(text: &str) -> ! {
    unsafe {
        MessageBoxW(None, &HSTRING::from(text), w!("svanterm"), MB_ICONERROR);
    }
    std::process::exit(1);
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let arg = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1).cloned());
    let exec = arg("--exec");
    let title = HSTRING::from(arg("--title").unwrap_or_else(|| "svanterm".into()));
    let config = load_config().unwrap_or_else(|e| fatal(&e));
    let target = ssh::Target::parse(&config.ssh_host);

    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let hinst: HINSTANCE = GetModuleHandleW(None).unwrap().into();
        let class = w!("svanterm");
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinst,
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_IBEAM).unwrap_or_default(),
            hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
            ..Default::default()
        });
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            &title,
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1200,
            800,
            None,
            None,
            hinst,
            None,
        )
        .unwrap_or_else(|e| fatal(&format!("CreateWindow: {e}")));
        let _ = ShowWindow(hwnd, SW_MAXIMIZE);

        let fonts = font::Fonts::new(GetDpiForWindow(hwnd)).unwrap_or_else(|e| fatal(&format!("fonts: {e}")));
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let cols = (rc.right / fonts.cell_w).max(1) as u16;
        let rows = (rc.bottom / fonts.cell_h).max(1) as u16;

        let (out_tx, out_rx) = channel();
        let h = hwnd.0 as isize;
        let ssh = ssh::spawn(target, exec, (cols, rows), out_tx, move || {
            let _ = PostMessageW(HWND(h as *mut _), WM_APP_OUTPUT, WPARAM(0), LPARAM(0));
        });
        let reply_tx = ssh.tx.clone();
        let term = ghostty::Terminal::new(
            cols,
            rows,
            Box::new(move |d: &[u8]| {
                let _ = reply_tx.send(ssh::Command::Data(d.to_vec()));
            }),
        );
        let mut renderer = render::Renderer::new(hwnd);
        renderer.resize(rc.right, rc.bottom);
        APP.with(|a| {
            *a.borrow_mut() = Some(App {
                hwnd,
                term,
                rs: ghostty::RenderState::new(),
                keys: ghostty::KeyEncoder::new(),
                fonts,
                renderer,
                ssh,
                output: out_rx,
                cols,
                rows,
                high_surrogate: None,
                suppress_char: false,
            })
        });
        let _ = InvalidateRect(hwnd, None, false);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).into() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        // Dropping the app drops the command sender, which ends the ssh thread.
        APP.with(|a| a.borrow_mut().take());
    }
}
