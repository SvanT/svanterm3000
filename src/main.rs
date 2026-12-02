#![windows_subsystem = "windows"]
// svanterm, native: Win32 window, CPU rendering (render.rs), libghostty-vt
// terminal core (ghostty/), russh connection (ssh.rs).
//
//   svanterm3000.exe                   login shell on config.json's sshHost
//   svanterm3000.exe --exec "<cmd>"    run a command instead of a login shell
//                                  (testing: never touches the user's tmux)
//   svanterm3000.exe --title "<text>"  window title (testing: a unique title)
//   svanterm3000.exe --control         tmux control mode: the --exec command is
//                                  a tmux -C client (testing: a throwaway server);
//                                  config.json's "tmux": {"mode": "control"} turns
//                                  it on for the configured session
//   svanterm3000.exe --startup-check   load config, fonts and libghostty-vt, then
//                                  exit 0 (build.ps1 runs it before installing)
#[cfg(feature = "bench")]
mod bench;
mod boxdraw;
mod clipboard;
mod font;
mod gpu;
mod presentlog;
mod ghostty;
mod known_hosts;
mod links;
mod pool;
mod present;
mod render;
mod shape;
mod ssh;
mod tmux;
#[cfg(feature = "bench")]
mod trace;
#[cfg(feature = "bench")]
mod sampler;

use ghostty::bindings::*;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use std::sync::mpsc::{Receiver, channel};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, INFINITE, SetWaitableTimer, TIMER_ALL_ACCESS};
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

const WM_APP_OUTPUT: u32 = WM_APP + 1;
const WM_APP_NEW_WINDOW: u32 = WM_APP + 2;
// Not in the windows crate's WindowsAndMessaging module.
const WM_MOUSELEAVE: u32 = 0x02A3;
// Fires if a program holds the screen (synchronized output) for too long.
const HOLD_TIMER: usize = 1;
const HOLD_TIMEOUT_MS: u32 = 1000;
// Gives the renderer's frame buffer back when no big frame came for a while.
const TRIM_TIMER: usize = 2;
// Make the glyphs of printable ASCII, letters and digits first, regular then
// bold, in batches right after the window first draws, while it connects
// (output arrived ~175 ms after the window opened): a glyph takes ~0.1 ms
// to make (DirectWrite), and the first frame showing a new set of
// characters (base64's alphabet, a first screen of code) made 47-71 of them
// at once, a 6.5-11 ms draw (measured with SVPRESENTLOG's SLOW lines).
const PREWARM_TIMER: usize = 4;
// A new window stays cloaked (invisible) until its first frame is drawn; at
// the latest this long after it was made.
const UNCLOAK_TIMER: usize = 5;
const UNCLOAK_AFTER_MS: u32 = 500;
const PREWARM_FIRST_MS: u32 = 1;
const PREWARM_EVERY_MS: u32 = 10;
const PREWARM_BATCH: u32 = 48;
const PREWARM_ORDER: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789 !\"#$%&'()*+,-./:;<=>?@[\\]^_`{|}~";
const PREWARM_GLYPHS: u32 = PREWARM_ORDER.len() as u32 * 2;
// GPU renderer: while typing, present at least this often so Windows keeps
// the window on a hardware overlay (Renderer::keep_alive): a frame sooner
// than through the compositor.
const KEEP_TIMER: usize = 3;
const KEEP_EVERY_MS: u32 = 40;
const KEEP_FOR: std::time::Duration = std::time::Duration::from_secs(3);
// When the window isn't on an overlay, Windows puts it (back) there after
// ~100 presents in a row (measured: gpuprobe promote): so present at the
// refresh rate, up to this many times, until it is (~0.4 s at 240 Hz).
const PROMOTE_PRESENTS: u32 = 150;

// Bench builds: SVKEEPALIVE=0, SVPROMOTE=0 and SVKICK=0 turn the GPU
// renderer's keep-alive, refresh-rate presents and GPU wake off, to compare.
fn latency_aid(var: &str) -> bool {
    #[cfg(feature = "bench")]
    {
        std::env::var_os(var).is_none_or(|v| v != "0")
    }
    #[cfg(not(feature = "bench"))]
    {
        let _ = var;
        true
    }
}

// Bench builds: SVKEEPEVERY=<ms> and SVKEEPFOR=<ms> change KEEP_EVERY_MS and
// KEEP_FOR, to compare.
fn bench_ms(var: &str) -> Option<u32> {
    #[cfg(feature = "bench")]
    {
        std::env::var(var).ok()?.parse().ok()
    }
    #[cfg(not(feature = "bench"))]
    {
        let _ = var;
        None
    }
}

fn keep_every_ms() -> u32 {
    bench_ms("SVKEEPEVERY").unwrap_or(KEEP_EVERY_MS)
}

fn keep_for() -> std::time::Duration {
    bench_ms("SVKEEPFOR").map_or(KEEP_FOR, |ms| std::time::Duration::from_millis(ms as u64))
}

const TRIM_AFTER_MS: u32 = 1000;

// trace!(f(..)) calls trace::f(..) in bench builds (echo timing, trace.rs)
// and is nothing otherwise.
macro_rules! trace {
    ($($t:tt)*) => {
        #[cfg(feature = "bench")]
        trace::$($t)*;
    };
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Config {
    ssh_host: String,
    #[serde(default)]
    forward_ports: Vec<u16>,
    #[serde(default)]
    reverse_forward_ports: Vec<u16>,
    #[serde(default)]
    tmux: Option<TmuxConfig>,
}

// "tmux": {"mode": "control", "session": "main"}: each window is a tmux
// control client of that session (see src/tmux); otherwise a login shell.
#[derive(serde::Deserialize)]
struct TmuxConfig {
    #[serde(default)]
    mode: String,
    #[serde(default = "default_session")]
    session: String,
}

fn default_session() -> String {
    "main".into()
}

fn load_config() -> std::result::Result<Config, String> {
    let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf()));
    let candidates = [exe_dir.map(|d| d.join("config.json")), Some("config.json".into())];
    for path in candidates.into_iter().flatten() {
        if let Ok(text) = std::fs::read_to_string(&path) {
            return serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()));
        }
    }
    Err("config.json not found next to svanterm3000.exe or in the working directory".into())
}

struct App {
    id: ssh::WindowId,
    hwnd: HWND,
    // Not shown yet: uncloaked after the first frame (see before_showing).
    cloaked: bool,
    term: ghostty::Terminal,
    rs: ghostty::RenderState,
    keys: ghostty::KeyEncoder,
    fonts: font::Fonts,
    renderer: render::Renderer,
    ssh: ssh::Ssh,
    events: Receiver<ssh::Event>,
    cols: u16,
    rows: u16,
    high_surrogate: Option<u16>,
    suppress_char: bool,
    mouse: ghostty::MouseEncoder,
    gesture: ghostty::SelectionGesture,
    // Mouse buttons down: bit 0 left, 1 middle, 2 right.
    buttons: u8,
    // Whether the current press goes to the program (mouse tracking) rather
    // than to local selection.
    reporting: bool,
    // A program holds the screen (mode 2026): don't draw half a frame.
    held: Rc<Cell<bool>>,
    // When the current hold began, and whether HOLD_TIMER is running. The
    // timer stays armed across holds and checks the hold's age when it
    // fires: arming and killing it for every hold was two system calls per
    // tmux redraw (~6% of the UI thread's samples in a flood).
    hold_since: Rc<Cell<Option<Instant>>>,
    hold_armed: Rc<Cell<bool>>,
    // A WM_APP_OUTPUT is queued: the ssh thread posts at most one.
    wake_pending: Arc<AtomicBool>,
    // Frame pacing: see request_draw.
    last_draw: Instant,
    draw_due: bool,
    frame: std::time::Duration,
    monitor: isize,
    last_input: Instant,
    // GPU renderer: the last present (drawn or kept alive), and how many
    // refresh-rate presents are left to get onto an overlay.
    last_present: Instant,
    promote: u32,
    // When refresh-rate presents last ran out without the window going on an
    // overlay (no overlay there, or WARP): don't try again for a while.
    promote_failed: Option<Instant>,
    // The next glyph to make ahead of use (see PREWARM_TIMER).
    prewarm: u32,
    // Where the cursor was at the last key press, until its echo is drawn.
    echo_from: Option<(u16, u16)>,
    // Where the cursor was when output last ended outside a synchronized
    // update: tmux moves it around mid-update (measured in a side-by-side
    // split, where it redraws every row), and puts it back at the end.
    settled: (u16, u16),
    started: Instant,
    // Where the left button went down, and whether a double/triple click
    // made a selection there: a plain click opens a link on release.
    press_cell: Option<(u16, u16)>,
    press_selected: bool,
    // Control mode: the pane the mouse buttons went down in (drags and
    // releases go to it), and the last motion reported (pane, cell, buttons).
    mouse_pane: Option<u32>,
    last_motion: Option<(u32, u16, u16, u8)>,
    // tmux control mode: the panes, layout and status line (then `term`
    // isn't used).
    tmux: Option<tmux::Client>,
}

// A window pixel in a pane (control mode), clamped to it: the pane's cell
// and pixel.
fn pane_point(r: tmux::layout::Rect, x: i32, y: i32, cw: i32, ch: i32) -> (u16, u16, i32, i32) {
    let px = (x - r.x as i32 * cw).clamp(0, (r.w as i32 * cw - 1).max(0));
    let py = (y - r.y as i32 * ch).clamp(0, (r.h as i32 * ch - 1).max(0));
    ((px / cw) as u16, (py / ch) as u16, px, py)
}

// Names as the old app made them: screenshots get pasted-<ms>-<n>.<ext>,
// files keep their name, both sanitized for the remote shell.
fn safe_name(name: &str) -> String {
    let s: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' }).collect();
    if s.chars().all(|c| c == '.') { "file".into() } else { s }
}

fn open_link(uri: &str) {
    unsafe {
        windows::Win32::UI::Shell::ShellExecuteW(None, w!("open"), &HSTRING::from(uri), None, None, SW_SHOWNORMAL);
    }
}

// What every window shares: the one SSH connection thread, and the title.
struct Shared {
    ssh: ssh::Ssh,
    title: HSTRING,
    next_id: ssh::WindowId,
    control: bool,
}

thread_local! {
    static APPS: RefCell<HashMap<isize, App>> = RefCell::new(HashMap::new());
    static SHARED: RefCell<Option<Shared>> = const { RefCell::new(None) };
}

impl App {
    fn send(&self, data: &[u8]) {
        if !data.is_empty() {
            crate::presentlog::mark("send");
            self.ssh.send(ssh::Command::Data(self.id, data.to_vec()));
        }
    }

    // Control mode: send the commands the tmux client has queued.
    fn flush_tmux(&mut self) {
        if let Some(out) = self.tmux.as_mut().map(|t| t.take_out()) {
            self.send(&out);
        }
    }

    // Control mode, after input: send what it queued, and draw what it
    // changed itself (a prompt, a message), which tmux won't answer with.
    fn tmux_input(&mut self) {
        self.flush_tmux();
        if self.tmux.as_ref().is_some_and(|t| t.changed) {
            self.request_draw();
        }
    }

    // Where the cursor is (in control mode, the active pane's, in the window).
    fn cursor_pos(&self) -> (u16, u16) {
        match &self.tmux {
            Some(t) => t.cursor(),
            None => self.term.cursor(),
        }
    }

    fn draw(&mut self, full: bool) {
        // GPU renderer: no buffer free yet (the last frame waits for its
        // vblank): try again shortly rather than block in Present, so input
        // and output keep being handled. Shown at the same vblank either way.
        if !full && !self.renderer.ready() {
            self.draw_due = true;
            pacer_schedule(Instant::now() + std::time::Duration::from_micros(500));
            return;
        }
        #[cfg(feature = "bench")]
        crate::presentlog::mark("app-draw");
        self.last_draw = Instant::now();
        self.last_present = self.last_draw;
        self.draw_due = false;
        trace!(drawn());
        #[cfg(feature = "bench")]
        let t0 = Instant::now();
        #[cfg(feature = "bench")]
        let (s0, m0) = (self.renderer.stats, self.fonts.misses);
        match self.tmux.as_mut() {
            Some(t) => {
                let mut scene = t.scene();
                self.renderer.draw_scene(&mut scene, &mut self.fonts, full);
            }
            None => self.renderer.draw(&self.term, &mut self.rs, &mut self.fonts, full),
        }
        if self.cloaked {
            self.cloaked = false;
            uncloak(self.hwnd);
        }
        // SVPRESENTLOG: a draw over 2.5 ms logs its stages (µs) and the
        // glyphs it had to make (see tools: slow draws).
        #[cfg(feature = "bench")]
        if t0.elapsed().as_micros() > 2500 {
            let (s, m) = (self.renderer.stats, self.fonts.misses);
            let us = |a: std::time::Duration, b: std::time::Duration| (a - b).as_micros();
            crate::presentlog::line(format_args!(
                "SLOW {} update {} cells {} moves {} text {} blit {} rows {} moved {} new-glyphs {} new-glyph-us {} full {}",
                t0.elapsed().as_micros(), us(s.update, s0.update), us(s.cells, s0.cells), us(s.moves, s0.moves), us(s.text, s0.text), us(s.blit, s0.blit),
                s.rows - s0.rows, s.moved - s0.moved, m.0 - m0.0, us(m.1, m0.1), full
            ));
        }
        trace!(drew(t0.elapsed(), self.renderer.stats));
        // A big frame (a full redraw: 31.5 MB at 4K) leaves a big buffer:
        // give it back after a second without one, restarting the timer.
        if self.renderer.holds_big_buffer() {
            unsafe { SetTimer(self.hwnd, TRIM_TIMER, TRIM_AFTER_MS, None) };
        }
    }

    // Draw new output, at most once per display refresh: a flood would
    // otherwise draw far more frames than the screen shows (measured: a
    // pane flooding in a tmux split kept 1-2.4 cores busy). Drawn at once
    // when nothing was drawn for a frame, or when output after a key press
    // moved the cursor (its echo, once), so typing latency is untouched;
    // otherwise at the next frame. Drawing all output at once for a while
    // after each key press instead kept a core busy while typing beside a
    // flood, for the same latency (measured on a 60 Hz monitor, where
    // waiting for the next frame would add up to 16.7 ms).
    fn request_draw(&mut self) {
        let now = Instant::now();
        let next = self.last_draw + self.frame;
        let echo = match self.echo_from {
            Some(from) if now.duration_since(self.last_input) < ECHO_WINDOW => self.cursor_pos() != from,
            _ => false,
        };
        if now >= next || echo {
            if echo {
                self.echo_from = None;
                trace!(count(trace::ECHO));
                #[cfg(feature = "bench")]
                crate::presentlog::mark("echo");
            }
            trace!(count(trace::DRAW_NOW));
            self.draw(false); // also does any draw already scheduled
        } else if !self.draw_due {
            trace!(count(trace::DRAW_LATER));
            self.draw_due = true;
            pacer_schedule(next);
        }
    }

    // A key was pressed and its echo isn't drawn yet.
    fn echo_pending(&self) -> bool {
        self.echo_from.is_some() && self.last_input.elapsed() < ECHO_WINDOW
    }

    // GPU renderer: present at the refresh rate until the window is on an
    // overlay (see PROMOTE_PRESENTS). Whether it is promoting now (not after
    // a recent failure).
    fn start_promote(&mut self) -> bool {
        if self.promote_failed.is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(30)) {
            return false;
        }
        if self.promote == 0 {
            self.promote = PROMOTE_PRESENTS;
            crate::presentlog::mark("promote");
            pacer_schedule(Instant::now());
        }
        true
    }

    fn promote_step(&mut self) {
        if self.promote == 0 {
            return;
        }
        if self.renderer.direct(self.frame) == Some(true) {
            crate::presentlog::mark("promoted");
            self.promote = 0;
            self.promote_failed = None;
            return;
        }
        // Never just before an echo: it would queue behind this present
        // and show a frame later.
        if self.last_present.elapsed() >= self.frame.mul_f64(0.9) && !self.echo_pending() {
            if !self.renderer.keep_alive() {
                self.promote = 0;
                return;
            }
            self.last_present = Instant::now();
            self.promote -= 1;
            if self.promote == 0 {
                crate::presentlog::mark("promote-failed");
                self.promote_failed = Some(Instant::now());
            }
        }
        if self.promote > 0 {
            pacer_schedule((self.last_present + self.frame).max(Instant::now() + std::time::Duration::from_millis(1)));
        }
    }

    // The refresh interval of the window's monitor, when it changed monitor.
    fn update_frame_interval(&mut self) {
        unsafe {
            let monitor = MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST);
            if monitor.0 as isize == self.monitor {
                return;
            }
            self.monitor = monitor.0 as isize;
            self.frame = refresh_interval(monitor);
            self.renderer.monitor_changed();
        }
        self.refresh_fonts();
    }

    // The monitor's ClearType settings or the system's text settings may
    // have changed: rebuild the fonts, and repaint if text would look
    // different. Cheap when nothing changed (no glyphs are made).
    fn refresh_fonts(&mut self) {
        let monitor = HMONITOR(self.monitor as *mut _);
        let Ok(fonts) = font::Fonts::new(unsafe { GetDpiForWindow(self.hwnd) }, Some(monitor)) else { return };
        if !fonts.same_rendering(&self.fonts) {
            self.fonts = fonts;
            self.renderer.fonts_changed();
            self.draw(true);
            self.prewarm = 0;
            unsafe { SetTimer(self.hwnd, PREWARM_TIMER, PREWARM_FIRST_MS, None) };
            #[cfg(feature = "bench")]
            crate::presentlog::mark("fonts-rebuilt");
        }
    }

    fn on_output(&mut self) {
        #[cfg(feature = "bench")]
        crate::presentlog::mark("output");
        // Output arriving from here on posts a new wake-up.
        self.wake_pending.store(false, Ordering::Release);
        let mut any = false;
        while let Ok(event) = self.events.try_recv() {
            match event {
                ssh::Event::Output(chunk) => {
                    // Bench builds: SVDUMP=<file> records the raw output.
                    #[cfg(feature = "bench")]
                    if let Ok(path) = std::env::var("SVDUMP") {
                        use std::io::Write;
                        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
                            let _ = f.write_all(&chunk);
                        }
                    }
                    trace!(output(&chunk));
                    #[cfg(feature = "bench")]
                    let t0 = Instant::now();
                    match self.tmux.as_mut() {
                        Some(t) => t.feed(&chunk),
                        None => self.term.write(&chunk),
                    }
                    trace!(parsed(chunk.len(), t0.elapsed()));
                    any = true;
                }
                ssh::Event::Started => {
                    if let Some(t) = self.tmux.as_mut() {
                        t.started();
                    }
                    any = true;
                }
                ssh::Event::Ended(reason) => {
                    if let Some(t) = self.tmux.as_mut() {
                        t.ended(&reason);
                    }
                    any = true;
                }
                // Paste the uploaded paths, bracketed, as the old app did.
                ssh::Event::Uploaded(Ok(paths)) => {
                    let quoted: Vec<String> = paths.iter().map(|p| if p.contains(' ') { format!("\"{p}\"") } else { p.clone() }).collect();
                    match self.tmux.as_mut() {
                        // tmux brackets it if the pane asked for that.
                        Some(t) => t.paste(&format!("{} ", quoted.join(" "))),
                        None => {
                            let text = format!("\x1b[200~{} \x1b[201~", quoted.join(" "));
                            self.send(text.as_bytes());
                        }
                    }
                }
                ssh::Event::Uploaded(Err(_)) => {}
            }
        }
        if any {
            trace!(count(if self.held.get() { trace::BATCH_HELD } else { trace::BATCH_FREE }));
        }
        #[cfg(feature = "bench")]
        crate::presentlog::mark("parsed");
        if let Some(t) = self.tmux.as_ref() {
            any = t.changed;
        }
        self.flush_tmux();
        if any && !self.held.get() {
            self.request_draw();
            self.settled = self.cursor_pos();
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
            self.ssh.send(ssh::Command::Resize(self.id, cols, rows));
        }
        let cell = (self.fonts.cell_w as u32, self.fonts.cell_h as u32);
        if let Some(t) = self.tmux.as_mut() {
            t.resize(cols, rows, cell);
        }
        self.flush_tmux();
        self.draw(true);
    }

    // Moved to a monitor with a different DPI: new font sizes; the resize
    // that follows recomputes columns and rows.
    fn on_dpi(&mut self, dpi: u32) {
        let monitor = unsafe { MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST) };
        if let Ok(fonts) = font::Fonts::new(dpi, Some(monitor)) {
            self.fonts = fonts;
            self.renderer.fonts_changed();
            self.cols = 0; // force the resize below to apply
            let (w, h) = (self.renderer.w, self.renderer.h);
            self.on_size(w, h);
        }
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
        if let Some(t) = self.tmux.as_mut() {
            if vk == b'C' as u16 && ctrl && !shift && t.has_selection() {
                if let Some(text) = t.selection_text() {
                    clipboard::set_text(self.hwnd, &text);
                }
                t.clear_selection(None);
                self.draw(true);
                self.suppress_char = true;
                return true;
            }
            let alt = mods as u32 & GHOSTTY_MODS_ALT != 0;
            if shift && !ctrl && !alt && (vk == VK_PRIOR.0 || vk == VK_NEXT.0) && self.tmux_page(vk == VK_PRIOR.0) {
                return true;
            }
        }
        // Control mode: keys by their tmux names (tmux runs its bindings
        // and encodes them for the pane).
        if self.tmux.is_some() && !(vk == b'N' as u16 && ctrl && shift) && !(vk == b'V' as u16 && ctrl) {
            let alt = mods as u32 & GHOSTTY_MODS_ALT != 0;
            let Some(name) = tmux::special_key(vk, shift, ctrl, alt) else { return false };
            if let Some(t) = self.tmux.as_mut() {
                t.key(&name);
            }
            self.tmux_input();
            // These also make a WM_CHAR.
            self.suppress_char = vk == VK_BACK.0 || vk == VK_TAB.0 || vk == VK_RETURN.0;
            return true;
        }
        if vk == VK_RETURN.0 && (ctrl || shift) {
            // CSI u, so they survive ssh + tmux to the application; the
            // user's tmux binds these (bind-key -n C-Enter / S-Enter).
            self.send(if ctrl { b"\x1b[13;5u" } else { b"\x1b[13;2u" });
            self.suppress_char = true;
            return true;
        }
        if vk == b'N' as u16 && ctrl && shift {
            // A new window, created outside this handler (see WM_APP_NEW_WINDOW).
            unsafe {
                let _ = PostMessageW(self.hwnd, WM_APP_NEW_WINDOW, WPARAM(0), LPARAM(0));
            }
            self.suppress_char = true;
            return true;
        }
        if vk == b'V' as u16 && ctrl && shift {
            match self.tmux.as_mut() {
                Some(t) => t.key("C-v"),
                None => self.send(b"\x16"), // literal ^V
            }
            self.tmux_input();
            self.suppress_char = true;
            return true;
        }
        if vk == b'V' as u16 && ctrl {
            self.paste();
            self.suppress_char = true;
            return true;
        }
        if vk == b'C' as u16 && ctrl && !shift && self.term.has_selection() {
            // Copy instead of sending ^C, like the old app.
            if let Some(text) = self.term.selection_text() {
                clipboard::set_text(self.hwnd, &text);
            }
            self.term.set_selection(None);
            self.draw(true);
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

    fn upload_files(&mut self, paths: Vec<std::path::PathBuf>) {
        let files: Vec<(String, Vec<u8>)> = paths
            .iter()
            .filter_map(|p| Some((safe_name(&p.file_name()?.to_string_lossy()), std::fs::read(p).ok()?)))
            .collect();
        if !files.is_empty() {
            self.ssh.send(ssh::Command::Upload(self.id, files));
        }
    }

    fn paste(&mut self) {
        // Copied files and screenshots are uploaded and their paths pasted.
        let files = clipboard::get_files(self.hwnd);
        if !files.is_empty() {
            self.upload_files(files);
            return;
        }
        if let Some(png) = clipboard::get_image_png(self.hwnd) {
            let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
            self.ssh.send(ssh::Command::Upload(self.id, vec![(format!("pasted-{ms}-0.png"), png)]));
            return;
        }
        let Some(text) = clipboard::get_text(self.hwnd) else { return };
        if let Some(t) = self.tmux.as_mut() {
            t.paste(&text);
            self.tmux_input();
            return;
        }
        // xterm.js sends newlines as carriage returns.
        let text = text.replace("\r\n", "\r").replace('\n', "\r");
        let bytes = self.term.encode_paste(&text);
        self.send(&bytes);
    }

    fn on_focus(&mut self, gained: bool) {
        self.renderer.focused = gained;
        if let Some(t) = self.tmux.as_mut() {
            t.focus(gained);
            self.flush_tmux();
        }
        if self.tmux.is_none() && self.term.mode(1004) {
            self.send(&ghostty::focus_report(gained));
        }
        self.draw(true);
    }

    fn geometry(&self) -> ghostty::MouseGeometry {
        ghostty::MouseGeometry { width: self.renderer.w as u32, height: self.renderer.h as u32, cell_w: self.fonts.cell_w as u32, cell_h: self.fonts.cell_h as u32 }
    }

    fn cell_at(&self, x: i32, y: i32) -> (u16, u16) {
        let col = (x.max(0) / self.fonts.cell_w).min(self.cols as i32 - 1).max(0);
        let row = (y.max(0) / self.fonts.cell_h).min(self.rows as i32 - 1).max(0);
        (col as u16, row as u16)
    }

    fn report(&mut self, action: GhosttyMouseAction, button: Option<GhosttyMouseButton>, x: i32, y: i32) {
        let g = self.geometry();
        let bytes = self.mouse.encode(&self.term, action, button, self.buttons != 0, x as f32, y as f32, Self::mods(), &g);
        self.send(&bytes);
    }

    // bit: 0 left, 1 middle, 2 right
    fn on_button(&mut self, bit: u8, down: bool, x: i32, y: i32) {
        if self.tmux.is_some() {
            self.tmux_button(bit, down, x, y);
            return;
        }
        let button = [GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_LEFT, GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_MIDDLE, GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_RIGHT][bit as usize];
        let shift = Self::mods() as u32 & GHOSTTY_MODS_SHIFT != 0;
        if down {
            if self.buttons == 0 {
                // Shift forces local selection, as in xterm.js.
                self.reporting = self.term.mouse_tracking() && !shift;
                unsafe { SetCapture(self.hwnd) };
            }
            self.buttons |= 1 << bit;
        } else {
            self.buttons &= !(1 << bit);
            if self.buttons == 0 {
                let _ = unsafe { ReleaseCapture() };
            }
        }
        if self.reporting {
            let action = if down { GhosttyMouseAction_GHOSTTY_MOUSE_ACTION_PRESS } else { GhosttyMouseAction_GHOSTTY_MOUSE_ACTION_RELEASE };
            self.report(action, Some(button), x, y);
        } else if bit == 0 {
            let (col, row) = self.cell_at(x, y);
            let t = self.started.elapsed().as_nanos() as u64;
            let repeat = unsafe { GetDoubleClickTime() } as u64 * 1_000_000;
            let geo = (self.cols as u32, self.fonts.cell_w as u32, self.renderer.h as u32);
            let kind = if down { ghostty::GestureKind::Press } else { ghostty::GestureKind::Release };
            let sel = self.gesture.event(&self.term, kind, col, row, x as f64, y as f64, t, repeat, geo);
            if down {
                // A single click clears; a double or triple click selects.
                self.press_cell = Some((col, row));
                self.press_selected = sel.is_some();
                self.term.set_selection(sel.as_ref());
                self.draw(true);
            } else if self.press_cell == Some((col, row)) && !self.press_selected && !self.term.has_selection() {
                // A plain click on a link opens it, like xterm.js.
                if let Some(uri) = self.term.link_at(col, row, self.cols) {
                    open_link(&uri);
                }
            }
        }
    }

    // Underline the link under the mouse, as xterm.js does, when a click
    // would open it (not while a program has the mouse, not mid-drag).
    fn update_hover(&mut self, x: i32, y: i32) {
        if self.tmux.is_some() {
            self.tmux_hover(x, y);
            return;
        }
        let hover = if self.buttons == 0 && !self.term.mouse_tracking() && x >= 0 && y >= 0 {
            let (col, row) = self.cell_at(x, y);
            self.term.link_span(col, row, self.cols).map(|(_, a, b)| (row, a, b))
        } else {
            None
        };
        if hover != self.renderer.hover {
            self.renderer.hover = hover;
            self.draw(false);
        }
        if hover.is_some() {
            self.track_leave();
        }
    }

    // Hear about the mouse leaving, to drop a link's underline.
    fn track_leave(&self) {
        let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: self.hwnd, dwHoverTime: 0 };
        let _ = unsafe { TrackMouseEvent(&mut tme) };
    }

    fn on_move(&mut self, x: i32, y: i32) {
        if self.tmux.is_some() {
            self.tmux_move(x, y);
            return;
        }
        self.update_hover(x, y);
        if self.reporting && self.term.mouse_tracking() {
            let held = [GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_LEFT, GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_MIDDLE, GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_RIGHT]
                .into_iter()
                .enumerate()
                .find(|(i, _)| self.buttons & (1 << i) != 0)
                .map(|(_, b)| b);
            self.report(GhosttyMouseAction_GHOSTTY_MOUSE_ACTION_MOTION, held, x, y);
        } else if !self.reporting && self.buttons & 1 != 0 {
            let (col, row) = self.cell_at(x, y);
            let t = self.started.elapsed().as_nanos() as u64;
            let geo = (self.cols as u32, self.fonts.cell_w as u32, self.renderer.h as u32);
            if let Some(sel) = self.gesture.event(&self.term, ghostty::GestureKind::Drag, col, row, x as f64, y as f64, t, 0, geo) {
                self.term.set_selection(Some(&sel));
                self.draw(true);
            }
        }
    }

    // notches > 0 is up.
    fn on_wheel(&mut self, notches: i32, x: i32, y: i32) {
        if self.tmux.is_some() {
            self.tmux_wheel(notches, x, y);
            return;
        }
        let shift = Self::mods() as u32 & GHOSTTY_MODS_SHIFT != 0;
        if self.term.mouse_tracking() && !shift {
            let button = if notches > 0 { GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_FOUR } else { GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_FIVE };
            for _ in 0..notches.abs() {
                self.report(GhosttyMouseAction_GHOSTTY_MOUSE_ACTION_PRESS, Some(button), x, y);
            }
        } else if self.term.alt_screen() {
            // Like xterm.js: in the alternate screen without mouse tracking,
            // the wheel scrolls by sending arrow keys (3 lines a notch).
            let key = if notches > 0 { GhosttyKey_GHOSTTY_KEY_ARROW_UP } else { GhosttyKey_GHOSTTY_KEY_ARROW_DOWN };
            for _ in 0..notches.abs() * 3 {
                let bytes = self.keys.encode(&self.term, key, 0);
                self.send(&bytes);
            }
        }
    }

    // Control mode's mouse, per pane: like the normal mode's for one
    // terminal, with the pane's cells and pixels. A program that asked for
    // the mouse gets its events (straight from here, as tmux's default
    // mouse bindings pass them on); otherwise the left button selects, a
    // click opens a link and the wheel scrolls the pane's history.
    fn tmux_button(&mut self, bit: u8, down: bool, x: i32, y: i32) {
        let shift = Self::mods() as u32 & GHOSTTY_MODS_SHIFT != 0;
        let (col, row) = self.cell_at(x, y);
        let (cw, ch) = (self.fonts.cell_w, self.fonts.cell_h);
        let Some(t) = self.tmux.as_mut() else { return };
        if down {
            if self.buttons == 0 {
                let hit = t.pane_at(col, row).map(|h| h.0);
                self.mouse_pane = hit;
                // Shift forces local selection, as in normal mode.
                self.reporting = !shift && hit.and_then(|id| t.pane(id)).is_some_and(|p| p.term.mouse_tracking());
                if let Some(id) = hit {
                    t.select(id);
                }
                unsafe { SetCapture(self.hwnd) };
            }
            self.buttons |= 1 << bit;
        } else {
            self.buttons &= !(1 << bit);
            if self.buttons == 0 {
                let _ = unsafe { ReleaseCapture() };
            }
        }
        let Some(id) = self.mouse_pane else {
            self.tmux_input();
            return;
        };
        if self.reporting {
            let button = [GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_LEFT, GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_MIDDLE, GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_RIGHT][bit as usize];
            let action = if down { GhosttyMouseAction_GHOSTTY_MOUSE_ACTION_PRESS } else { GhosttyMouseAction_GHOSTTY_MOUSE_ACTION_RELEASE };
            self.pane_report(id, action, Some(button), x, y);
            if let Some(r) = self.tmux.as_ref().and_then(|t| t.pane_rect(id)) {
                let (pc, pr, _, _) = pane_point(r, x, y, cw, ch);
                self.last_motion = Some((id, pc, pr, self.buttons));
            }
            self.tmux_input();
            return;
        }
        if bit != 0 {
            self.tmux_input();
            return;
        }
        let Some(r) = t.pane_rect(id) else { return };
        let (pc, pr, px, py) = pane_point(r, x, y, cw, ch);
        let now = self.started.elapsed().as_nanos() as u64;
        let repeat = unsafe { GetDoubleClickTime() } as u64 * 1_000_000;
        let geo = (r.w as u32, cw as u32, r.h as u32 * ch as u32);
        if down {
            t.clear_selection(Some(id));
        }
        let mut redraw = false;
        if let Some(p) = t.pane(id) {
            let kind = if down { ghostty::GestureKind::Press } else { ghostty::GestureKind::Release };
            let sel = p.gesture.event(&p.term, kind, pc, pr, px as f64, py as f64, now, repeat, geo);
            if down {
                // A single click clears; a double or triple click selects.
                self.press_cell = Some((pc, pr));
                self.press_selected = sel.is_some();
                p.term.set_selection(sel.as_ref());
                redraw = true;
            } else if self.press_cell == Some((pc, pr)) && !self.press_selected && !p.term.has_selection() {
                if let Some(uri) = p.term.link_at(pc, pr, r.w) {
                    open_link(&uri);
                }
            }
        }
        self.tmux_input();
        if redraw {
            self.draw(true);
        }
    }

    // A mouse report to a pane's program, at a window pixel.
    fn pane_report(&mut self, id: u32, action: GhosttyMouseAction, button: Option<GhosttyMouseButton>, x: i32, y: i32) {
        let (cw, ch) = (self.fonts.cell_w, self.fonts.cell_h);
        let Some(t) = self.tmux.as_mut() else { return };
        let Some(r) = t.pane_rect(id) else { return };
        let (_, _, px, py) = pane_point(r, x, y, cw, ch);
        let g = ghostty::MouseGeometry { width: r.w as u32 * cw as u32, height: r.h as u32 * ch as u32, cell_w: cw as u32, cell_h: ch as u32 };
        let Some(p) = t.pane(id) else { return };
        let bytes = self.mouse.encode(&p.term, action, button, self.buttons != 0, px as f32, py as f32, Self::mods(), &g);
        t.send_bytes(id, &bytes);
    }

    fn tmux_move(&mut self, x: i32, y: i32) {
        self.update_hover(x, y);
        let (col, row) = self.cell_at(x, y);
        let (cw, ch) = (self.fonts.cell_w, self.fonts.cell_h);
        let Some(t) = self.tmux.as_mut() else { return };
        // The pane a held button went down in, or the one under the mouse.
        let (id, r) = match self.mouse_pane.filter(|_| self.buttons != 0) {
            Some(id) => match t.pane_rect(id) {
                Some(r) => (id, r),
                None => return,
            },
            None => match t.pane_at(col, row) {
                Some(h) => h,
                None => return,
            },
        };
        let (pc, pr, px, py) = pane_point(r, x, y, cw, ch);
        let tracking = t.pane(id).is_some_and(|p| p.term.mouse_tracking());
        if tracking && (self.reporting || self.buttons == 0) && !(self.buttons == 0 && Self::mods() as u32 & GHOSTTY_MODS_SHIFT != 0) {
            // One report per cell moved into (tmux reports by cell too).
            let at = Some((id, pc, pr, self.buttons));
            if at == self.last_motion {
                return;
            }
            self.last_motion = at;
            let held = [GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_LEFT, GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_MIDDLE, GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_RIGHT]
                .into_iter()
                .enumerate()
                .find(|(i, _)| self.buttons & (1 << i) != 0)
                .map(|(_, b)| b);
            self.pane_report(id, GhosttyMouseAction_GHOSTTY_MOUSE_ACTION_MOTION, held, x, y);
            self.tmux_input();
        } else if !self.reporting && self.buttons & 1 != 0 {
            let now = self.started.elapsed().as_nanos() as u64;
            let geo = (r.w as u32, cw as u32, r.h as u32 * ch as u32);
            let mut redraw = false;
            if let Some(p) = t.pane(id) {
                if let Some(sel) = p.gesture.event(&p.term, ghostty::GestureKind::Drag, pc, pr, px as f64, py as f64, now, 0, geo) {
                    p.term.set_selection(Some(&sel));
                    redraw = true;
                }
            }
            if redraw {
                self.draw(true);
            }
        }
    }

    // Underline the link under the mouse in a pane, when a click would open
    // it.
    fn tmux_hover(&mut self, x: i32, y: i32) {
        let (col, row) = self.cell_at(x, y);
        let buttons = self.buttons;
        let Some(t) = self.tmux.as_mut() else { return };
        let hover = if buttons == 0 && x >= 0 && y >= 0 {
            t.pane_at(col, row).and_then(|(id, r)| {
                let p = t.pane(id)?;
                if p.term.mouse_tracking() {
                    return None;
                }
                let (pc, pr) = (col - r.x, row - r.y);
                p.term.link_span(pc, pr, r.w).map(|(_, a, b)| (id, pr, a, b))
            })
        } else {
            None
        };
        t.set_hover(hover);
        let changed = t.changed;
        if changed {
            self.request_draw();
        }
        if hover.is_some() {
            self.track_leave();
        }
    }

    // notches > 0 is up.
    fn tmux_wheel(&mut self, notches: i32, x: i32, y: i32) {
        let shift = Self::mods() as u32 & GHOSTTY_MODS_SHIFT != 0;
        let (col, row) = self.cell_at(x, y);
        let Some(t) = self.tmux.as_mut() else { return };
        let Some((id, _)) = t.pane_at(col, row) else { return };
        let Some(p) = t.pane(id) else { return };
        if p.term.mouse_tracking() && !shift {
            let button = if notches > 0 { GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_FOUR } else { GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_FIVE };
            for _ in 0..notches.abs() {
                self.pane_report(id, GhosttyMouseAction_GHOSTTY_MOUSE_ACTION_PRESS, Some(button), x, y);
            }
        } else if p.term.alt_screen() {
            // As in normal mode: arrow keys (3 a notch), here encoded by tmux.
            let key = if notches > 0 { "Up" } else { "Down" };
            t.send_pane_keys(id, &vec![key; notches.unsigned_abs() as usize * 3]);
        } else {
            t.scroll(id, -(notches as isize) * 3);
        }
        self.tmux_input();
    }

    // Shift+PgUp/PgDn: a page of history in the pane under the mouse (or
    // the active one), unless its program has the alternate screen up.
    fn tmux_page(&mut self, up: bool) -> bool {
        let mut pt = POINT::default();
        let under = unsafe { GetCursorPos(&mut pt).is_ok() && ScreenToClient(self.hwnd, &mut pt).as_bool() && pt.x >= 0 && pt.y >= 0 && pt.x < self.renderer.w && pt.y < self.renderer.h };
        let (col, row) = self.cell_at(pt.x, pt.y);
        let Some(t) = self.tmux.as_mut() else { return false };
        let Some(id) = under.then(|| t.pane_at(col, row).map(|h| h.0)).flatten().or(t.active_pane()) else { return false };
        let Some(r) = t.pane_rect(id) else { return false };
        if t.pane(id).is_none_or(|p| p.term.alt_screen()) {
            return false;
        }
        let page = r.h.saturating_sub(1).max(1) as isize;
        t.scroll(id, if up { -page } else { page });
        self.tmux_input();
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
        if let Some(t) = self.tmux.as_mut() {
            for c in text.chars() {
                t.key(&tmux::char_key(c, alt));
            }
            self.tmux_input();
            return;
        }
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
        APPS.with(|a| {
            if let Ok(mut a) = a.try_borrow_mut() {
                if let Some(app) = a.get_mut(&(hwnd.0 as isize)) {
                    f(app);
                }
            }
        })
    };
    unsafe {
        if matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN | WM_CHAR | WM_SYSCHAR | WM_MOUSEWHEEL | WM_LBUTTONDOWN | WM_MBUTTONDOWN | WM_RBUTTONDOWN) {
            with_app(&mut |app| {
                app.last_input = Instant::now();
                app.echo_from = Some(app.settled);
                if app.renderer.latency_aids() && latency_aid("SVKEEPALIVE") {
                    SetTimer(hwnd, KEEP_TIMER, keep_every_ms(), None);
                    // Quiet for a while: Windows will want its ~100 presents.
                    if app.last_present.elapsed() > std::time::Duration::from_secs(2) && latency_aid("SVPROMOTE") {
                        let _ = app.start_promote();
                    }
                }
                // Wake the GPU for the echo (a DXGI swap chain's aid: with the
                // composition swapchain it measured no gain).
                if matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN) && app.renderer.latency_aids() && latency_aid("SVKICK") {
                    app.renderer.kick();
                }
            });
        }
        match msg {
            // Font smoothing or ClearType changed in Windows' settings.
            WM_SETTINGCHANGE => {
                with_app(&mut |app| app.refresh_fonts());
                DefWindowProcW(hwnd, msg, wp, lp)
            }
            WM_MOVE | WM_DISPLAYCHANGE => {
                with_app(&mut |app| {
                    if msg == WM_DISPLAYCHANGE {
                        app.monitor = 0; // the same monitor may have a new rate
                    }
                    app.update_frame_interval();
                });
                DefWindowProcW(hwnd, msg, wp, lp)
            }
            WM_APP_OUTPUT => {
                #[cfg(feature = "bench")]
                if std::env::var_os("SVKEEPALIVE").is_some_and(|v| v == "always") {
                    SetTimer(hwnd, KEEP_TIMER, keep_every_ms(), None);
                }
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
                if wp.0 == b',' as usize {
                    trace!(key());
                }
                with_app(&mut |app| app.on_char(wp.0 as u16, false));
                LRESULT(0)
            }
            WM_SYSCHAR => {
                with_app(&mut |app| app.on_char(wp.0 as u16, true));
                LRESULT(0)
            }
            WM_SETFOCUS | WM_KILLFOCUS => {
                with_app(&mut |app| app.on_focus(msg == WM_SETFOCUS));
                LRESULT(0)
            }
            WM_LBUTTONDOWN | WM_LBUTTONUP | WM_MBUTTONDOWN | WM_MBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP => {
                let (x, y) = (lp.0 as i16 as i32, (lp.0 >> 16) as i16 as i32);
                let (bit, down) = match msg {
                    WM_LBUTTONDOWN => (0, true),
                    WM_LBUTTONUP => (0, false),
                    WM_MBUTTONDOWN => (1, true),
                    WM_MBUTTONUP => (1, false),
                    WM_RBUTTONDOWN => (2, true),
                    _ => (2, false),
                };
                with_app(&mut |app| app.on_button(bit, down, x, y));
                LRESULT(0)
            }
            WM_MOUSELEAVE => {
                with_app(&mut |app| app.update_hover(-1, -1));
                LRESULT(0)
            }
            WM_SETCURSOR if (lp.0 & 0xffff) as u32 == HTCLIENT => {
                let mut on_link = false;
                with_app(&mut |app| on_link = app.renderer.hover.is_some() || app.tmux.as_ref().is_some_and(|t| t.hover()));
                SetCursor(LoadCursorW(None, if on_link { IDC_HAND } else { IDC_IBEAM }).unwrap_or_default());
                LRESULT(1)
            }
            WM_MOUSEMOVE => {
                let (x, y) = (lp.0 as i16 as i32, (lp.0 >> 16) as i16 as i32);
                with_app(&mut |app| app.on_move(x, y));
                LRESULT(0)
            }
            WM_MOUSEWHEEL => {
                let mut pt = POINT { x: lp.0 as i16 as i32, y: (lp.0 >> 16) as i16 as i32 };
                let _ = ScreenToClient(hwnd, &mut pt);
                let notches = ((wp.0 >> 16) as i16 as i32) / WHEEL_DELTA as i32;
                with_app(&mut |app| app.on_wheel(notches, pt.x, pt.y));
                LRESULT(0)
            }
            WM_DROPFILES => {
                let drop = windows::Win32::UI::Shell::HDROP(wp.0 as *mut _);
                let paths = clipboard::dropped_files(drop);
                windows::Win32::UI::Shell::DragFinish(drop);
                with_app(&mut |app| app.upload_files(paths.clone()));
                LRESULT(0)
            }
            WM_TIMER if wp.0 == HOLD_TIMER => {
                with_app(&mut |app| {
                    // Control mode: a pane held too long is drawn anyway.
                    if app.tmux.is_some() {
                        let _ = KillTimer(hwnd, HOLD_TIMER);
                        app.draw(false);
                        return;
                    }
                    // A hold that began later than the timer: wait out the rest.
                    let left = app.hold_since.get().filter(|_| app.held.get()).map(|t| std::time::Duration::from_millis(HOLD_TIMEOUT_MS as u64).saturating_sub(t.elapsed()));
                    match left {
                        Some(left) if !left.is_zero() => {
                            SetTimer(hwnd, HOLD_TIMER, (left.as_millis() as u32).max(1), None);
                        }
                        // The hold lasted the whole timeout: draw anyway.
                        Some(_) => {
                            let _ = KillTimer(hwnd, HOLD_TIMER);
                            app.hold_armed.set(false);
                            app.held.set(false);
                            app.hold_since.set(None);
                            app.draw(false);
                        }
                        None => {
                            let _ = KillTimer(hwnd, HOLD_TIMER);
                            app.hold_armed.set(false);
                        }
                    }
                });
                LRESULT(0)
            }
            WM_TIMER if wp.0 == KEEP_TIMER => {
                // Bench builds, SVKEEPALIVE=always: without input too (tests
                // without typing).
                let always = cfg!(feature = "bench") && std::env::var_os("SVKEEPALIVE").is_some_and(|v| v == "always");
                with_app(&mut |app| {
                    if app.last_input.elapsed() > keep_for() && !always {
                        let _ = KillTimer(hwnd, KEEP_TIMER);
                    } else if app.promote > 0 || app.echo_pending() {
                        // Presenting at the refresh rate already, or an echo
                        // is on its way (it would queue behind a keep-alive).
                    } else if app.last_present.elapsed().as_millis() as u32 >= keep_every_ms() / 2 {
                        // Off the direct path: promote, or (after a failed
                        // promotion) keep presenting anyway.
                        let promoting = app.renderer.direct(app.frame) == Some(false) && latency_aid("SVPROMOTE") && app.start_promote();
                        if promoting {
                        } else if app.renderer.keep_alive() {
                            app.last_present = Instant::now();
                        } else {
                            let _ = KillTimer(hwnd, KEEP_TIMER);
                        }
                    }
                });
                LRESULT(0)
            }
            WM_TIMER if wp.0 == UNCLOAK_TIMER => {
                with_app(&mut |app| app.cloaked = false);
                uncloak(hwnd);
                LRESULT(0)
            }
            WM_TIMER if wp.0 == PREWARM_TIMER => {
                with_app(&mut |app| {
                    for _ in 0..PREWARM_BATCH {
                        if app.prewarm >= PREWARM_GLYPHS {
                            break;
                        }
                        let i = app.prewarm as usize;
                        app.prewarm += 1;
                        let n = PREWARM_ORDER.len();
                        app.fonts.glyph(PREWARM_ORDER[i % n] as u32, i >= n, false, 1, 0);
                    }
                    if app.prewarm >= PREWARM_GLYPHS {
                        #[cfg(feature = "bench")]
                        crate::presentlog::mark("prewarm-done");
                        let _ = KillTimer(hwnd, PREWARM_TIMER);
                    } else {
                        SetTimer(hwnd, PREWARM_TIMER, PREWARM_EVERY_MS, None);
                    }
                });
                LRESULT(0)
            }
            WM_TIMER if wp.0 == TRIM_TIMER => {
                let _ = KillTimer(hwnd, TRIM_TIMER);
                with_app(&mut |app| app.renderer.trim());
                LRESULT(0)
            }
            WM_APP_NEW_WINDOW => {
                open_window();
                LRESULT(0)
            }
            // The GPU renderer, made on another thread, takes over from GDI.
            gpu::READY => {
                with_app(&mut |app| {
                    if app.renderer.gpu_ready() {
                        app.draw(true);
                    }
                });
                LRESULT(0)
            }
            WM_DPICHANGED => {
                let dpi = (wp.0 & 0xffff) as u32;
                with_app(&mut |app| app.on_dpi(dpi));
                let r = &*(lp.0 as *const RECT);
                let _ = SetWindowPos(hwnd, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
                LRESULT(0)
            }
            WM_DESTROY => {
                // End this window's shell; quit with the last window.
                let left = APPS.with(|a| {
                    let mut a = a.borrow_mut();
                    if let Some(mut app) = a.remove(&(hwnd.0 as isize)) {
                        app.ssh.send(ssh::Command::Close(app.id));
                        app.gesture.free(&app.term);
                    }
                    a.len()
                });
                if left == 0 {
                    trace!(dump());
                    #[cfg(feature = "bench")]
                    sampler::dump();
                    PostQuitMessage(0);
                }
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

// A key press makes the next output draw at once for this long: its echo.
const ECHO_WINDOW: std::time::Duration = std::time::Duration::from_millis(100);

// One high-resolution waitable timer for the windows' paced draws (a
// SetTimer is only as fine as the 15.6 ms system tick).
struct Pacer {
    timer: HANDLE,
    deadline: Cell<Option<Instant>>,
}

thread_local! {
    static PACER: Pacer = Pacer {
        timer: unsafe {
            CreateWaitableTimerExW(None, None, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS.0).unwrap_or_default()
        },
        deadline: Cell::new(None),
    };
}

fn pacer_schedule(at: Instant) {
    PACER.with(|p| {
        if p.deadline.get().is_some_and(|d| d <= at) {
            return;
        }
        p.deadline.set(Some(at));
        // Relative due time, in 100 ns units.
        let due = -((at.saturating_duration_since(Instant::now()).as_nanos() / 100).max(1) as i64);
        unsafe {
            let _ = SetWaitableTimer(p.timer, &due, 0, None, None, false);
        }
    });
}

// Draw every window whose paced draw is due.
fn pacer_fire() {
    PACER.with(|p| p.deadline.set(None));
    APPS.with(|a| {
        if let Ok(mut a) = a.try_borrow_mut() {
            for app in a.values_mut() {
                if app.held.get() {
                    // Mid synchronized update: the output that ends it asks
                    // for a draw again (or the hold timer draws).
                    if app.draw_due {
                        trace!(count(trace::FIRE_HELD));
                    }
                    app.draw_due = false;
                } else if app.draw_due {
                    app.draw(false);
                }
                app.promote_step();
            }
        }
    });
}

// The refresh interval of a monitor (60 Hz if it can't be read).
fn refresh_interval(monitor: HMONITOR) -> std::time::Duration {
    unsafe {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        let mut hz = 60;
        if GetMonitorInfoW(monitor, &mut info.monitorInfo as *mut MONITORINFO).as_bool() {
            let mut mode = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
            if EnumDisplaySettingsW(PCWSTR(info.szDevice.as_ptr()), ENUM_CURRENT_SETTINGS, &mut mode).as_bool() && mode.dmDisplayFrequency > 1 {
                hz = mode.dmDisplayFrequency;
            }
        }
        std::time::Duration::from_secs(1) / hz
    }
}

fn fatal(text: &str) -> ! {
    unsafe {
        MessageBoxW(None, &HSTRING::from(text), w!("svanterm3000"), MB_ICONERROR);
    }
    std::process::exit(1);
}

// A top-level window, shown maximized. In bench builds SVMONITOR=<name>
// (DISPLAY1, from GetMonitorInfo's device name) opens it filling that
// monitor's work area instead, without taking focus: tests run on one screen
// while you work on another.
pub unsafe fn create_window(class: PCWSTR, title: PCWSTR, hinst: HINSTANCE) -> Result<HWND> {
    // Windows keep GDI's surface (no WS_EX_NOREDIRECTIONBITMAP) even when a
    // swap chain draws them: it doesn't cost the swap chain the direct path
    // (measured with gpuprobe lat ...-redir), and GDI can draw a window until
    // its swap chain takes over (gpuprobe handoff).
    let ex = WINDOW_EX_STYLE(0);
    unsafe {
        #[cfg(feature = "bench")]
        if let Some(mut r) = std::env::var("SVMONITOR").ok().and_then(|m| monitor_work_area(&m)) {
            // SVSIZE=<w>x<h>: that window size instead, from the monitor's
            // top right corner leftwards (a 4K window off a smaller screen's
            // left edge, to time 4K frames on it).
            if let Some((w, h)) = std::env::var("SVSIZE").ok().and_then(|s| s.split_once('x').and_then(|(w, h)| Some((w.parse::<i32>().ok()?, h.parse::<i32>().ok()?)))) {
                r = RECT { left: r.right - w, top: r.top, right: r.right, bottom: r.top + h };
            }
            let hwnd = CreateWindowExW(ex, class, title, WS_OVERLAPPEDWINDOW, r.left, r.top, r.right - r.left, r.bottom - r.top, None, None, hinst, None)?;
            before_showing(hwnd);
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            return Ok(hwnd);
        }
        // Made maximized and the size of the screen it opens on (the work
        // area of the monitor with the foreground window, the taskbar when it
        // was clicked): maximizing a window made at its default size left it
        // visible at that size for ~50 ms (filmed). It restores to 1200x800.
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(MonitorFromWindow(GetForegroundWindow(), MONITOR_DEFAULTTOPRIMARY), &mut mi);
        let r = mi.rcWork;
        let hwnd = CreateWindowExW(ex, class, title, WS_OVERLAPPEDWINDOW | WS_MAXIMIZE, r.left, r.top, r.right - r.left, r.bottom - r.top, None, None, hinst, None)?;
        before_showing(hwnd);
        let _ = ShowWindow(hwnd, SW_SHOWMAXIMIZED);
        let mut wp = WINDOWPLACEMENT { length: std::mem::size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
        if GetWindowPlacement(hwnd, &mut wp).is_ok() {
            let (x, y) = (r.left + 100, r.top + 100);
            wp.rcNormalPosition = RECT { left: x, top: y, right: x + 1200, bottom: y + 800 };
            let _ = SetWindowPlacement(hwnd, &wp);
        }
        Ok(hwnd)
    }
}

// Opening without a flash (filmed: the window appeared at its default size,
// Windows animated it to maximized, the title bar went from dark to light
// over the black terminal, and the window showed a grey or white surface
// for ~50 ms before its first frame): no open animation, a dark title bar,
// and cloaked (Windows doesn't show it at all) until the first frame.
unsafe fn before_showing(hwnd: HWND) {
    use windows::Win32::Graphics::Dwm::{DWMWA_CLOAK, DWMWA_TRANSITIONS_FORCEDISABLED, DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
    let on = BOOL(1);
    unsafe {
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_TRANSITIONS_FORCEDISABLED, &on as *const BOOL as *const _, std::mem::size_of::<BOOL>() as u32);
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &on as *const BOOL as *const _, std::mem::size_of::<BOOL>() as u32);
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_CLOAK, &on as *const BOOL as *const _, std::mem::size_of::<BOOL>() as u32);
    }
}

/// Show a window made cloaked (see before_showing).
fn uncloak(hwnd: HWND) {
    use windows::Win32::Graphics::Dwm::{DWMWA_CLOAK, DwmSetWindowAttribute};
    let off = BOOL(0);
    unsafe {
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_CLOAK, &off as *const BOOL as *const _, std::mem::size_of::<BOOL>() as u32);
        let _ = KillTimer(hwnd, UNCLOAK_TIMER);
    }
}

// The work area of the monitor whose device name ends with `name`.
#[cfg(feature = "bench")]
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

// A maximized window with its own terminal and shell on the shared connection.
fn open_window() -> bool {
    let Some((ssh, title, id, control)) = SHARED.with(|s| {
        let mut s = s.borrow_mut();
        let s = s.as_mut()?;
        s.next_id += 1;
        Some((s.ssh.clone(), s.title.clone(), s.next_id, s.control))
    }) else {
        return false;
    };
    unsafe {
        let Ok(hinst) = GetModuleHandleW(None) else { return false };
        let Ok(hwnd) = create_window(w!("svanterm"), PCWSTR(title.as_ptr()), hinst.into()) else {
            return false;
        };
        let Ok(fonts) = font::Fonts::new(GetDpiForWindow(hwnd), Some(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST))) else {
            let _ = DestroyWindow(hwnd);
            return false;
        };
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let cols = (rc.right / fonts.cell_w).max(1) as u16;
        let rows = (rc.bottom / fonts.cell_h).max(1) as u16;
        windows::Win32::UI::Shell::DragAcceptFiles(hwnd, true);

        let (ev_tx, ev_rx) = channel();
        let wake_pending = Arc::new(AtomicBool::new(false));
        let wake_flag = wake_pending.clone();
        let h = hwnd.0 as isize;
        ssh.send(ssh::Command::Open {
            id,
            size: (cols, rows),
            control,
            events: ev_tx,
            // One queued wake-up at a time, not one per packet: a flood
            // would otherwise fill the queue, and posted messages are
            // handed out before keyboard input.
            wake: Box::new(move || {
                if wake_flag.swap(true, Ordering::AcqRel) {
                    return;
                }
                let _ = PostMessageW(HWND(h as *mut _), WM_APP_OUTPUT, WPARAM(0), LPARAM(0));
            }),
        });
        let reply_ssh = ssh.clone();
        let held = Rc::new(Cell::new(false));
        let held_cb = held.clone();
        let hold_since = Rc::new(Cell::new(None));
        let hold_armed = Rc::new(Cell::new(false));
        let (since_cb, armed_cb) = (hold_since.clone(), hold_armed.clone());
        let term = ghostty::Terminal::new(
            cols,
            rows,
            ghostty::Effects {
                reply: Box::new(move |d: &[u8]| reply_ssh.send(ssh::Command::Data(id, d.to_vec()))),
                clipboard_write: Box::new(move |text: &str| clipboard::set_text(HWND(h as *mut _), text)),
                clipboard_read: Box::new(move || clipboard::get_text(HWND(h as *mut _))),
                render_hold: Box::new(move |on: bool| {
                    held_cb.set(on);
                    since_cb.set(on.then(Instant::now));
                    if on && !armed_cb.replace(true) {
                        SetTimer(HWND(h as *mut _), HOLD_TIMER, HOLD_TIMEOUT_MS, None);
                    }
                }),
            },
        );
        let mut renderer = render::Renderer::new(hwnd);
        renderer.resize(rc.right, rc.bottom);
        let tmux = control.then(|| {
            let on_hold: Rc<dyn Fn(bool)> = Rc::new(move |on: bool| {
                if on {
                    SetTimer(HWND(h as *mut _), HOLD_TIMER, HOLD_TIMEOUT_MS, None);
                }
            });
            tmux::Client::new(h, cols, rows, (fonts.cell_w as u32, fonts.cell_h as u32), on_hold)
        });
        APPS.with(|a| {
            a.borrow_mut().insert(
                h,
                App {
                    id,
                    hwnd,
                    term,
                    rs: ghostty::RenderState::new(),
                    keys: ghostty::KeyEncoder::new(),
                    fonts,
                    renderer,
                    ssh,
                    events: ev_rx,
                    cols,
                    rows,
                    high_surrogate: None,
                    suppress_char: false,
                    mouse: ghostty::MouseEncoder::new(),
                    gesture: ghostty::SelectionGesture::new(),
                    buttons: 0,
                    reporting: false,
                    held,
                    hold_since,
                    hold_armed,
                    wake_pending,
                    last_draw: Instant::now(),
                    draw_due: false,
                    frame: refresh_interval(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST)),
                    monitor: MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST).0 as isize,
                    last_input: Instant::now(),
                    prewarm: 0,
                    last_present: Instant::now(),
                    promote: 0,
                    promote_failed: None,
                    echo_from: None,
                    settled: (0, 0),
                    started: Instant::now(),
                    press_cell: None,
                    mouse_pane: None,
                    last_motion: None,
                    press_selected: false,
                    cloaked: true,
                    tmux,
                },
            )
        });
        let _ = InvalidateRect(hwnd, None, false);
        SetTimer(hwnd, PREWARM_TIMER, PREWARM_FIRST_MS, None);
        SetTimer(hwnd, UNCLOAK_TIMER, UNCLOAK_AFTER_MS, None);
    }
    true
}

// The installed build's dependencies, without a window or a connection.
fn startup_check() -> i32 {
    if load_config().is_err() {
        return 2;
    }
    if font::Fonts::new(96, None).is_err() {
        return 3;
    }
    let ok = std::panic::catch_unwind(|| {
        let mut term = ghostty::Terminal::new(
            80,
            24,
            ghostty::Effects {
                reply: Box::new(|_| {}),
                clipboard_write: Box::new(|_| {}),
                clipboard_read: Box::new(|| None),
                render_hold: Box::new(|_| {}),
            },
        );
        term.write(b"startup check \x1b[1mbold\x1b[0m \xe2\x9c\x93\r\n");
        let rs = ghostty::RenderState::new();
        unsafe { ghostty_render_state_update(rs.raw, term.raw()) == GhosttyResult_GHOSTTY_SUCCESS }
    });
    if ok.unwrap_or(false) { 0 } else { 4 }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let arg = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1).cloned());
    let exec = arg("--exec");
    let title = HSTRING::from(arg("--title").unwrap_or_else(|| "svanterm3000".into()));
    if args.iter().any(|a| a == "--startup-check") {
        std::process::exit(startup_check());
    }
    #[cfg(feature = "bench")]
    if args.iter().any(|a| a == "--bench-render") {
        bench::run(&arg("--bench-render").unwrap_or_else(|| "bench.txt".into()));
        return;
    }
    #[cfg(feature = "bench")]
    if args.iter().any(|a| a == "--bench-features") {
        bench::features_check(&arg("--bench-features").unwrap_or_else(|| "features.txt".into()));
        return;
    }
    #[cfg(feature = "bench")]
    if args.iter().any(|a| a == "--bench-widths") {
        bench::widths(&arg("--bench-widths").unwrap_or_else(|| "widths.txt".into()));
        return;
    }
    #[cfg(feature = "bench")]
    if args.iter().any(|a| a == "--bench-fonts") {
        bench::fonts(&arg("--bench-fonts").unwrap_or_else(|| "fonts.txt".into()));
        return;
    }
    #[cfg(feature = "bench")]
    if args.iter().any(|a| a == "--bench-present") {
        bench::present(&arg("--bench-present").unwrap_or_else(|| "present.txt".into()));
        return;
    }
    let config = load_config().unwrap_or_else(|e| fatal(&e));
    let target = ssh::Target::parse(&config.ssh_host);
    // Control mode: --control (with --exec, a test server's client) or the
    // config's tmux mode (a client of its session, made if it's missing).
    let tmux = config.tmux.as_ref().filter(|t| t.mode == "control");
    let control = args.iter().any(|a| a == "--control") || tmux.is_some();
    let exec = match (exec, tmux) {
        (None, Some(t)) => Some(format!("tmux -C new-session -A -s '{}'", t.session.replace('\'', ""))),
        (exec, _) => exec,
    };
    let forwards = ssh::Forwards { local: config.forward_ports.clone(), remote: config.reverse_forward_ports.clone() };

    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let hinst: HINSTANCE = GetModuleHandleW(None).unwrap().into();
        // The icon linked in by build.rs (resource 1), at the sizes Windows
        // asks for: title bar and taskbar.
        let icon = |metric_w, metric_h| {
            LoadImageW(hinst, PCWSTR(1 as *const u16), IMAGE_ICON, GetSystemMetrics(metric_w), GetSystemMetrics(metric_h), LR_DEFAULTCOLOR)
                .map(|h| HICON(h.0))
                .unwrap_or_default()
        };
        RegisterClassExW(&WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst,
            lpszClassName: w!("svanterm"),
            hCursor: LoadCursorW(None, IDC_IBEAM).unwrap_or_default(),
            hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
            hIcon: icon(SM_CXICON, SM_CYICON),
            hIconSm: icon(SM_CXSMICON, SM_CYSMICON),
            ..Default::default()
        });
        // Connecting starts with the first window's Open, right below.
        // One connection for all windows, so its window suits the mode.
        let ssh = ssh::spawn(target, exec, forwards, if control { ssh::WINDOW_CONTROL } else { ssh::WINDOW });
        SHARED.with(|s| *s.borrow_mut() = Some(Shared { ssh, title, next_id: 0, control }));
        if !open_window() {
            fatal("could not open a window");
        }
        #[cfg(feature = "bench")]
        sampler::register_current_thread("ui");

        // Keyboard and mouse first: GetMessage hands out posted messages
        // (output from the ssh thread) before input, so during a flood a
        // keystroke would wait behind output. The key range also takes the
        // WM_CHAR that TranslateMessage just posted for a keystroke.
        let mut msg = MSG::default();
        let timer = PACER.with(|p| p.timer);
        loop {
            // A flood keeps the queue busy, so a due draw can't wait for the
            // queue to empty: check the deadline every time round.
            if PACER.with(|p| p.deadline.get()).is_some_and(|d| d <= Instant::now()) {
                pacer_fire();
            }
            let input = PeekMessageW(&mut msg, None, 0, 0, PEEK_MESSAGE_REMOVE_TYPE(PM_REMOVE.0 | PM_QS_INPUT.0)).as_bool()
                || PeekMessageW(&mut msg, None, WM_KEYFIRST, WM_KEYLAST, PM_REMOVE).as_bool();
            if !input {
                if !PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    // Nothing queued: sleep until a message or the pacing timer.
                    let r = MsgWaitForMultipleObjectsEx(Some(&[timer]), INFINITE, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
                    if r == WAIT_OBJECT_0 {
                        pacer_fire();
                    }
                    continue;
                }
            }
            // PeekMessage returns WM_QUIT whatever its filter, so the input
            // peeks above can be the ones that get it.
            if msg.message == WM_QUIT {
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        // Dropping the shared sender ends the ssh thread.
        SHARED.with(|s| s.borrow_mut().take());
    }
}
