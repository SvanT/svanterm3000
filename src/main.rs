#![windows_subsystem = "windows"]
// svanterm, native: Win32 window, CPU rendering (render.rs), libghostty-vt
// terminal core (ghostty/), russh connection (ssh.rs).
//
//   svanterm3000.exe                   login shell on config.json's sshHost
//   svanterm3000.exe --exec "<cmd>"    run a command instead of a login shell
//                                  (testing: never touches the user's tmux)
//   svanterm3000.exe --title "<text>"  window title (testing: a unique title)
//   svanterm3000.exe --control         attach to the configured tmux session
//                                  in control mode or run a custom --exec
//                                  command that starts a tmux -C client
//   svanterm3000.exe --exec-other "<cmd>"  with --exec: the other mode's
//                                  command, for Ctrl+Shift+M (testing)
//   svanterm3000.exe --startup-check   load config, fonts and libghostty-vt, then
//                                  exit 0 (build.ps1 runs it before installing)
#[cfg(feature = "bench")]
mod bench;
mod boxdraw;
mod clipboard;
mod copymode;
mod direct;
mod font;
mod gpu;
mod presentlog;
mod ghostty;
mod known_hosts;
mod links;
mod panes;
#[cfg(feature = "bench")]
mod panedump;
mod pool;
mod present;
mod render;
mod shape;
mod ssh;
mod tmux;
#[cfg(feature = "bench")]
mod trace;
mod videohold;
#[cfg(feature = "bench")]
mod sampler;

use ghostty::bindings::*;
use ssh::Shell;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use tokio::sync::mpsc::{Receiver, channel};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, INFINITE, SetWaitableTimer, TIMER_ALL_ACCESS};
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

const WM_APP_OUTPUT: u32 = WM_APP + 1;
// Return to the input and frame checks between batches, even if output
// keeps arriving faster than we can parse it.
const OUTPUT_SLICE: std::time::Duration = std::time::Duration::from_millis(2);
const WM_APP_SEARCH: u32 = WM_APP + 6;
const WM_APP_NEW_WINDOW: u32 = WM_APP + 2;
// Ctrl+Shift+M: every window to the other mode (normal / tmux control).
const WM_APP_TOGGLE_MODE: u32 = WM_APP + 4;
// Bench builds: the shown panes' screens to SVPANEDUMP (tools/ctlcheck).
#[cfg(feature = "bench")]
const WM_APP_DUMP_PANES: u32 = WM_APP + 5;
// tools/ctlcheck can send keys with explicit modifiers without using
// the user's keyboard or clipboard.
#[cfg(feature = "bench")]
const WM_APP_TEST_KEY: u32 = WM_APP + 7;
#[cfg(feature = "bench")]
const WM_APP_TRANSLATE_KEY: u32 = WM_APP + 8;
#[cfg(feature = "bench")]
const WM_APP_TEST_FRAME: u32 = WM_APP + 9;
// Not in the windows crate's WindowsAndMessaging module.
const WM_MOUSELEAVE: u32 = 0x02A3;
const MOUSE_BUTTONS: [GhosttyMouseButton; 3] = [
    GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_LEFT,
    GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_MIDDLE,
    GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_RIGHT,
];
// Fires if a program holds the screen (synchronized output) for too long.
const HOLD_TIMER: usize = 1;
const HOLD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);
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
// Copy mode's timers (control mode: a drag held at the top or bottom, a
// double click's copy; see Panes::copy_tick).
const COPY_TIMER: usize = 6;
// A resume or display change can precede Windows moving a maximized
// window off a disconnected monitor. Check again once things settle.
const DISPLAY_TIMER: usize = 7;
const DISPLAY_SETTLE_MS: u32 = 500;
const CURSOR_TIMER: usize = 8;
const UPLOAD_ERROR_TIMER: usize = 9;
const CLIP_COPY_TIMER: usize = 10;
const PASTE_TIMER: usize = 11;
const RESIZE_TIMER: usize = 12;
const UNCLOAK_AFTER_MS: u32 = 500;
const PREWARM_FIRST_MS: u32 = 1;
const PREWARM_EVERY_MS: u32 = 10;
const PREWARM_BATCH: u32 = 48;
const PREWARM_ORDER: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789 !\"#$%&'()*+,-./:;<=>?@[\\]^_`{|}~";
const PREWARM_GLYPHS: u32 = PREWARM_ORDER.len() as u32 * 2;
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

// The left button pressed for copy mode (control mode, see on_button).
struct CopyPress {
    pane: u32,
    // The pane's cell pressed, and the last one dragged to.
    at: (u16, u16),
    last: (u16, u16),
    // 1, 2 or 3: a single, double or triple click.
    clicks: u8,
    dragging: bool,
}

impl CopyPress {
    // The button-up may be farther along than the last motion message.
    fn drag_to(&mut self, panes: &mut dyn panes::Panes, x: u16, y: u16) -> bool {
        if self.last == (x, y) {
            return false;
        }
        if !self.dragging {
            panes.copy_mouse(self.pane, panes::CopyMouse::DragStart, self.at.0, self.at.1);
            self.dragging = true;
        }
        self.last = (x, y);
        panes.copy_mouse(self.pane, panes::CopyMouse::Drag, x, y);
        true
    }
}

enum DeferredKey {
    Down(u16, GhosttyMods, u16),
    Char(u16, bool, u16),
}

struct PendingPaste {
    retry: clipboard::Retry,
    generation: u64,
    keys: Vec<DeferredKey>,
}

struct App {
    id: ssh::WindowId,
    hwnd: HWND,
    // Not shown yet: uncloaked after the first frame (see before_showing).
    cloaked: bool,
    // What the window shows: one terminal covering it (normal mode) or
    // tmux's panes (control mode), behind one interface (panes.rs).
    panes: Box<dyn panes::Panes>,
    fonts: font::Fonts,
    renderer: render::Renderer,
    blurred_pane: Option<u32>,
    ssh: ssh::Ssh,
    events: Receiver<ssh::Event>,
    generation: Rc<Cell<ssh::Generation>>,
    pty: Option<ssh::PtySize>,
    cols: u16,
    rows: u16,
    high_surrogate: Option<u16>,
    suppress_char: bool,
    pending_paste: Option<PendingPaste>,
    mouse: ghostty::MouseEncoder,
    // Fractional wheel deltas belong to one pane and one Shift state.
    wheel: Option<(u32, bool, i32)>,
    mouse_inside: bool,
    mouse_point: (i32, i32),
    // Mouse buttons down: bit 0 left, 1 middle, 2 right.
    buttons: u8,
    // Whether the current press goes to the program (mouse tracking) rather
    // than to local selection.
    reporting: bool,
    // One timer across panes for synchronized output (mode 2026). The
    // timer stays armed across holds and checks the hold's age when it
    // fires: arming and killing it for every hold was two system calls per
    // tmux redraw (~6% of the UI thread's samples in a flood).
    hold_armed: Rc<Cell<bool>>,
    // A WM_APP_OUTPUT is queued: the ssh thread posts at most one.
    wake_pending: Arc<AtomicBool>,
    search_posted: bool,
    // Frame pacing: see request_draw.
    last_draw: Instant,
    draw_at: Option<Instant>,
    was_restored: bool,
    resize_pending: bool,
    // A draw waiting for a GPU buffer, and whether it needs the whole frame.
    waiting_for_buffer: Option<bool>,
    minimized: bool,
    frame: std::time::Duration,
    monitor: isize,
    last_input: Instant,
    // The next glyph to make ahead of use (see PREWARM_TIMER).
    prewarm: u32,
    // Where the cursor was at the last key press, until its echo is drawn.
    echo_from: Option<(u16, u16)>,
    // Where the cursor was when output last ended outside a synchronized
    // update: tmux moves it around mid-update (measured in a side-by-side
    // split, where it redraws every row), and puts it back at the end.
    settled: (u16, u16),
    started: Instant,
    // A click must end on the same cell and destination it started on.
    pressed_link: Option<(u16, u16, String)>,
    // Control mode: the left button's press for copy mode, and the last
    // press (when, the pane, its cell, the click count) to count clicks.
    copy_press: Option<CopyPress>,
    last_click: Option<(Instant, u32, (u16, u16), u8)>,
    // The left button went down outside the panes and was taken there (a
    // tab, border or pane title: Panes::chrome_mouse).
    chrome_drag: bool,
    last_chrome: Option<(u16, u16)>,
    // The pane the mouse buttons went down in (drags and releases go to
    // it), and the last motion reported (pane, cell or pixel, buttons).
    // Keep the press geometry for the release if the pane is hidden mid-drag.
    mouse_pane: Option<(u32, panes::Place)>,
    last_motion: Option<(u32, i32, i32, u8)>,
    // Bench builds: when the mode was switched, until a frame shows the
    // active pane's content (its cursor off the top left), for the trace.
    #[cfg(feature = "bench")]
    switched: Option<Instant>,
}

// A window pixel in a pane, clamped to its part in view: the pane's cell
// and pixel.
fn pane_point(p: panes::Place, x: i32, y: i32, cw: i32, ch: i32) -> (u16, u16, i32, i32) {
    let v = p.view;
    let x = x.clamp(v.x as i32 * cw, ((v.x + v.w) as i32 * cw - 1).max(v.x as i32 * cw));
    let y = y.clamp(v.y as i32 * ch, ((v.y + v.h) as i32 * ch - 1).max(v.y as i32 * ch));
    let (px, py) = (x - p.x * cw, y - p.y * ch);
    ((px / cw) as u16, (py / ch) as u16, px, py)
}

#[cfg(test)]
thread_local! { static OPENED_LINKS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) }; }

fn open_link(uri: &str) {
    if !links::web_url(uri) { return; }
    #[cfg(test)]
    OPENED_LINKS.with(|links| links.borrow_mut().push(uri.to_owned()));
    #[cfg(not(test))]
    unsafe {
        windows::Win32::UI::Shell::ShellExecuteW(None, w!("open"), &HSTRING::from(uri), None, None, SW_SHOWNORMAL);
    }
}

// A custom command can only switch modes if its counterpart is known.
fn shells(tmux: Option<&TmuxConfig>, control: bool, exec: Option<String>, other: Option<String>) -> (Shell, Option<Shell>) {
    let control = control || tmux.is_some_and(|t| t.mode == "control");
    if let Some(cmd) = exec {
        return if control {
            (Shell::Control(cmd), other.map(|cmd| Shell::Direct(Some(cmd))))
        } else {
            (Shell::Direct(Some(cmd)), other.map(Shell::Control))
        };
    }
    let session = tmux.map_or_else(default_session, |t| t.session.clone()).replace('\'', "");
    let normal = Shell::Direct(None);
    let client = Shell::Control(format!("tmux -C new-session -A -s '{session}'"));
    if control { (client, Some(normal)) } else { (normal, Some(client)) }
}

#[test]
fn control_mode_always_has_a_control_command() {
    let tmux = TmuxConfig { mode: "normal".into(), session: "work".into() };
    let client = Shell::Control("tmux -C new-session -A -s 'work'".into());
    assert_eq!(shells(Some(&tmux), true, None, None), (client.clone(), Some(Shell::Direct(None))));
    assert_eq!(shells(Some(&tmux), false, None, None), (Shell::Direct(None), Some(client)));
    let custom = Shell::Control("custom -C".into());
    assert_eq!(shells(None, true, Some("custom -C".into()), None), (custom.clone(), None));
    assert_eq!(shells(None, false, Some("custom".into()), Some("custom -C".into())), (Shell::Direct(Some("custom".into())), Some(custom)));
}

struct Shared {
    ssh: ssh::Ssh,
    title: HSTRING,
    next_id: ssh::WindowId,
    shell: Shell,
    other: Option<Shell>,
    // Switched since starting: the title says which mode is on.
    toggled: bool,
}

impl Shared {
    fn window_title(&self) -> HSTRING {
        if !self.toggled {
            return self.title.clone();
        }
        HSTRING::from(format!("{} ({})", self.title.display(), if self.shell.control() { "control" } else { "normal" }))
    }
}

// Ctrl+Shift+M: switch every window to the other mode. The connection is
// made again with the mode's channel window (see ssh::Flow) and each
// window attaches to the same tmux session the other way; tmux keeps all
// the state, so this is like a reconnect.
fn toggle_mode() {
    let Some((ssh, shell, title)) = SHARED.with(|s| {
        let mut s = s.borrow_mut();
        let s = s.as_mut()?;
        std::mem::swap(&mut s.shell, s.other.as_mut()?);
        s.toggled = true;
        Some((s.ssh.clone(), s.shell.clone(), s.window_title()))
    }) else {
        return;
    };
    trace!(mark(format!("mode {}", if shell.control() { "control" } else { "normal" })));
    APPS.with(|a| {
        let mut a = a.borrow_mut();
        // Retire pending attaches before the new mode can start connecting.
        for app in a.values_mut() {
            app.events.close();
        }
        ssh.send(ssh::Command::Reconnect);
        for app in a.values_mut() {
            app.switch_mode(shell.clone(), &title);
        }
    });
}

thread_local! {
    static APPS: RefCell<HashMap<isize, App>> = RefCell::new(HashMap::new());
    static SHARED: RefCell<Option<Shared>> = const { RefCell::new(None) };
}

impl App {
    // Send what the panes queued: input, replies, control mode's commands.
    fn flush(&mut self) {
        let out = self.panes.take_out();
        if !out.is_empty() {
            crate::presentlog::mark("send");
            self.ssh.send(ssh::Command::Data(self.id, self.generation.get(), out));
        }
    }

    // One queued slice at a time, even if a key changes the query or a
    // new snapshot arrives before the previous slice runs.
    fn advance_search(&mut self) {
        if !self.search_posted && self.panes.search_step() {
            self.search_posted = unsafe { PostMessageW(Some(self.hwnd), WM_APP_SEARCH, WPARAM(0), LPARAM(0)) }.is_ok();
        }
    }

    // After input: send it, and draw what it changed here (a selection, a
    // link's underline; in control mode a prompt or a message), which the
    // connection won't answer with.
    fn after_input(&mut self) {
        self.flush();
        self.advance_search();
        if self.panes.changed() {
            self.request_draw();
        }
    }

    fn draw(&mut self, full: bool) {
        let full = full || self.resize_pending;
        if self.resize_pending {
            self.sync_window(false);
        }
        if self.minimized {
            return;
        }
        // Even a full redraw mustn't block input to the other windows.
        // While busy, check once a frame. When idle, wait for the buffer.
        let full = self.waiting_for_buffer.take().unwrap_or(false) || full;
        if !self.renderer.ready() {
            self.waiting_for_buffer = Some(full);
            let retry = Instant::now() + self.frame;
            self.draw_at = Some(retry);
            pacer_schedule(retry);
            return;
        }
        #[cfg(feature = "bench")]
        crate::presentlog::mark_n("app-draw", self.hwnd.0 as u64);
        self.last_draw = Instant::now();
        self.draw_at = None;
        #[cfg(feature = "bench")]
        let t0 = Instant::now();
        #[cfg(feature = "bench")]
        let (s0, m0) = (self.renderer.stats, self.fonts.misses);
        let hand = self.panes.hover();
        let mut scene = self.panes.scene_with_mouse(self.hover_cell());
        let blinking = self.renderer.blinking();
        self.renderer.draw_scene(&mut scene, &mut self.fonts, full);
        trace!(drawn());
        drop(scene);
        self.refresh_link_cursor(hand);
        // Only a visible, focused cursor that requested blinking needs a timer.
        if self.renderer.blinking() != blinking {
            unsafe {
                let interval = GetCaretBlinkTime();
                if self.renderer.blinking() && interval != 0 && interval != INFINITE {
                    SetTimer(Some(self.hwnd), CURSOR_TIMER, interval, None);
                } else {
                    let _ = KillTimer(Some(self.hwnd), CURSOR_TIMER);
                }
            }
        }
        #[cfg(feature = "bench")]
        if let Some(t) = self.switched {
            if self.panes.active_pane().and_then(|id| self.panes.term(id)).is_some_and(|t| t.cursor() != (0, 0)) {
                trace!(mark(format!("switched: content drawn after {} ms", t.elapsed().as_millis())));
                self.switched = None;
            }
        }
        if self.cloaked {
            self.cloaked = false;
            uncloak(self.hwnd);
        }
        // SVPRESENTLOG: a draw over 2.5 ms logs its stages (µs) and the
        // glyphs it had to make (see tools: slow draws).
        #[cfg(feature = "bench")]
        static ALL_DRAWS: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| std::env::var_os("SVALLDRAWS").is_some());
        #[cfg(feature = "bench")]
        if *ALL_DRAWS {
            let s = self.renderer.stats;
            crate::presentlog::line(format_args!("DRAW {} {} {} {} {} {} {}",
                t0.elapsed().as_micros(), s.rows - s0.rows, (s.update - s0.update).as_micros(),
                (s.cells - s0.cells).as_micros(), (s.text - s0.text).as_micros(),
                (s.blit - s0.blit).as_micros(), self.fonts.misses.0 - m0.0));
        }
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
            unsafe { SetTimer(Some(self.hwnd), TRIM_TIMER, TRIM_AFTER_MS, None) };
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
        if self.minimized || self.waiting_for_buffer.is_some() {
            return;
        }
        let now = Instant::now();
        let next = self.last_draw + self.frame;
        let echo = match self.echo_from {
            Some(from) if now.duration_since(self.last_input) < ECHO_WINDOW => self.panes.cursor() != from,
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
        } else if self.draw_at.is_none() {
            trace!(count(trace::DRAW_LATER));
            self.draw_at = Some(next);
            pacer_schedule(next);
        }
    }

    // WM_SIZE, WM_DPICHANGED and the monitor change can arrive in any
    // order, or while wndproc is already borrowing APPS. Use the current
    // client area and DPI together, including when only the font changed.
    // Returns whether the window needs repainting.
    fn sync_window(&mut self, settings_changed: bool) -> bool {
        self.resize_pending = false;
        let mut rc = RECT::default();
        let (monitor, dpi) = unsafe {
            // Only suspend this window's drawing. Keep consuming output,
            // and leave the process-wide video decoder running on battery.
            if IsIconic(self.hwnd).as_bool() {
                self.minimized = true;
                self.draw_at = None;
                self.waiting_for_buffer = None;
                if self.renderer.blinking() {
                    let _ = KillTimer(Some(self.hwnd), CURSOR_TIMER);
                    self.renderer.stop_blinking();
                }
                return false;
            }
            if GetClientRect(self.hwnd, &mut rc).is_err() || rc.right <= 0 || rc.bottom <= 0 {
                return false;
            }
            (MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST), GetDpiForWindow(self.hwnd))
        };
        let restored = std::mem::take(&mut self.minimized);
        let moved = monitor.0 as isize != self.monitor;
        if moved {
            self.monitor = monitor.0 as isize;
            self.frame = refresh_interval(monitor);
            self.renderer.monitor_changed();
        }
        let fonts_changed = (moved || settings_changed || dpi != self.fonts.dpi) && dpi != 0 && self.refresh_fonts(dpi, monitor);
        let (w, h) = (rc.right, rc.bottom);
        let (cols, rows) = self.fonts.grid_size(w, h);
        if !fonts_changed && (w, h) == (self.renderer.w, self.renderer.h) && (cols, rows) == (self.cols, self.rows) {
            return restored; // output may have changed without a resize
        }
        self.renderer.resize(w, h);
        (self.cols, self.rows) = (cols, rows);
        let cell = (self.fonts.cell_w as u32, self.fonts.cell_h as u32);
        if let Some(size) = &mut self.pty {
            let next = ssh::PtySize::new(cols, rows, cell);
            if *size != next {
                *size = next;
                self.ssh.send(ssh::Command::Resize(self.id, next));
            }
        }
        self.panes.resize(cols, rows, cell);
        self.flush();
        true
    }

    // The monitor's ClearType settings or the system's text settings may
    // have changed: rebuild the fonts, and repaint if text would look
    // different. Cheap when nothing changed (no glyphs are made).
    fn refresh_fonts(&mut self, dpi: u32, monitor: HMONITOR) -> bool {
        let Ok(fonts) = font::Fonts::new(dpi, Some(monitor)) else { return false };
        if !fonts.same_rendering(&self.fonts) {
            self.fonts = fonts;
            self.renderer.fonts_changed();
            self.prewarm = 0;
            unsafe { SetTimer(Some(self.hwnd), PREWARM_TIMER, PREWARM_FIRST_MS, None) };
            #[cfg(feature = "bench")]
            crate::presentlog::mark("fonts-rebuilt");
            return true;
        }
        false
    }

    fn on_output(&mut self, budget: std::time::Duration) {
        #[cfg(feature = "bench")]
        crate::presentlog::mark("output");
        // Output arriving from here on posts a new wake-up.
        self.wake_pending.store(false, Ordering::Release);
        #[cfg(feature = "bench")]
        let waiting = self.events.len();
        let started = Instant::now();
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
                    #[cfg(feature = "bench")]
                    let t0 = Instant::now();
                    self.panes.feed(&chunk);
                    if self.buttons != 0 && self.mouse_pane.is_some_and(|(id, _)| self.panes.pane_rect(id).is_none()) {
                        self.cancel_mouse();
                    }
                    trace!(parsed(chunk.len(), t0.elapsed()));
                    any = true;
                }
                ssh::Event::Started(generation) => {
                    trace!(mark("started".into()));
                    self.cancel_paste(); // discard anything queued while disconnected
                    self.generation.set(generation);
                    self.blurred_pane = None;
                    self.panes.started();
                    any = true;
                }
                ssh::Event::Ended(reason) => {
                    self.reset_input();
                    crate::presentlog::mark("shell-ended");
                    trace!(mark(format!("message {reason}")));
                    self.generation.set(0);
                    self.panes.ended(&reason);
                    any = true;
                }
                ssh::Event::Uploaded(target, result) => {
                    if target.generation != self.generation.get() {
                        self.upload_error("session changed, paths not pasted");
                    } else {
                        match result {
                            Ok(paths) => self.panes.paste_uploaded(target.pane, &format!("{} ", paths.join(" "))),
                            Err(reason) => self.upload_error(&reason),
                        }
                    }
                }
            }
            if started.elapsed() >= budget && !self.events.is_empty() {
                wake_output(self.hwnd.0 as isize, &self.wake_pending);
                break;
            }
        }
        trace!(batch(waiting, started.elapsed()));
        if any {
            // A background window can attach or change panes without
            // another Windows focus event.
            if !self.renderer.focused {
                self.sync_focus();
            }
            trace!(count(if self.panes.active_pane().and_then(|id| self.panes.term(id)).is_some_and(|t| t.held()) { trace::BATCH_HELD } else { trace::BATCH_FREE }));
        }
        #[cfg(feature = "bench")]
        crate::presentlog::mark("parsed");
        self.flush();
        self.advance_search();
        if self.panes.changed() {
            self.request_draw();
            self.settled = self.panes.cursor();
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
    fn on_keydown(&mut self, vk: u16, mods: GhosttyMods, repeat: u16) -> bool {
        // Some shortcuts (Ctrl+Tab) never generate WM_CHAR. Suppression
        // belongs only to the keydown that requested it.
        self.suppress_char = false;
        if let Some(paste) = self.current_paste() {
            paste.keys.push(DeferredKey::Down(vk, mods, repeat));
            return true;
        }
        let ctrl = mods as u32 & GHOSTTY_MODS_CTRL != 0;
        let shift = mods as u32 & GHOSTTY_MODS_SHIFT != 0;
        let alt = mods as u32 & GHOSTTY_MODS_ALT != 0;
        if vk == b'M' as u16 && ctrl && shift {
            // Every window switches, outside this handler (see toggle_mode).
            unsafe {
                let _ = PostMessageW(Some(self.hwnd), WM_APP_TOGGLE_MODE, WPARAM(0), LPARAM(0));
            }
        } else if vk == b'N' as u16 && ctrl && shift {
            // A new window, created outside this handler (see WM_APP_NEW_WINDOW).
            unsafe {
                let _ = PostMessageW(Some(self.hwnd), WM_APP_NEW_WINDOW, WPARAM(0), LPARAM(0));
            }
        } else if vk == VK_SPACE.0 && ctrl && !alt {
            // Windows translates Ctrl+Space to a space. Terminals send NUL.
            self.on_char(0, false, repeat);
        } else if vk == b'V' as u16 && ctrl && shift {
            self.on_char(0x16, false, repeat); // literal ^V
        } else if vk == b'V' as u16 && ctrl {
            self.paste();
        } else if vk == b'C' as u16 && ctrl && !shift && self.panes.has_selection() {
            // Copy instead of sending ^C, like the old app.
            if let Some(text) = self.panes.selection_text() {
                clipboard::set_text(self.hwnd, &text);
            }
            self.panes.clear_selection(None);
            self.draw(true);
        } else if shift && !ctrl && !alt && (vk == VK_PRIOR.0 || vk == VK_NEXT.0) && self.page(vk == VK_PRIOR.0) {
            return true;
        } else {
            let Some(suppress) = self.panes.key(vk, mods) else { return false };
            for _ in 1..repeat {
                self.panes.key(vk, mods);
            }
            self.after_input();
            self.suppress_char = suppress;
            return true;
        }
        self.suppress_char = true;
        true
    }

    // A non-modal notice, without writing into a running terminal program.
    fn upload_error(&self, reason: &str) {
        unsafe {
            let _ = SetWindowTextW(self.hwnd, &HSTRING::from(format!("SvanTerm upload: {reason}")));
            SetTimer(Some(self.hwnd), UPLOAD_ERROR_TIMER, 6000, None);
        }
    }

    fn upload(&mut self, upload: ssh::Upload) {
        let generation = self.generation.get();
        if generation == 0 {
            self.upload_error("not connected to a pane");
            return;
        }
        let (ssh, id) = (self.ssh.clone(), self.id);
        self.panes.upload_target(Box::new(move |pane| {
            ssh.send(ssh::Command::Upload(id, ssh::UploadTarget { generation, pane }, upload));
        }));
        self.flush();
    }

    // The following keys belong to the same target as the paste. Drop
    // both before replay or before a fresh key can join a stale queue.
    fn current_paste(&mut self) -> &mut Option<PendingPaste> {
        if self.pending_paste.as_ref().is_some_and(|p| p.generation != self.panes.input_generation()) {
            self.cancel_paste();
        }
        &mut self.pending_paste
    }

    fn cancel_paste(&mut self) {
        if self.pending_paste.take().is_some() {
            unsafe { let _ = KillTimer(Some(self.hwnd), PASTE_TIMER); }
        }
    }

    fn paste(&mut self) {
        let content = clipboard::paste(self.hwnd);
        if matches!(content, clipboard::Paste::Busy) && unsafe { SetTimer(Some(self.hwnd), PASTE_TIMER, 10, None) } != 0 {
            self.pending_paste = Some(PendingPaste {
                retry: clipboard::Retry::new(),
                generation: self.panes.input_generation(),
                keys: Vec::new(),
            });
        } else {
            self.apply_paste(content);
        }
    }

    // Keep following keys in order while waiting for the clipboard. A click
    // can change the target, so give the paste one last try before it.
    fn retry_paste(&mut self, last_try: bool) {
        let Some(pending) = self.current_paste().take() else { return };
        if pending.retry.valid() {
            let content = clipboard::paste(self.hwnd);
            if matches!(content, clipboard::Paste::Busy) && !last_try {
                self.pending_paste = Some(pending);
                return;
            }
            self.apply_paste(content);
        }
        unsafe { let _ = KillTimer(Some(self.hwnd), PASTE_TIMER); }
        for key in pending.keys {
            match key {
                DeferredKey::Down(vk, mods, repeat) => { self.on_keydown(vk, mods, repeat); }
                DeferredKey::Char(unit, alt, repeat) => self.on_char(unit, alt, repeat),
            }
        }
    }

    fn apply_paste(&mut self, content: clipboard::Paste) {
        match content {
            clipboard::Paste::Empty | clipboard::Paste::Busy => {}
            clipboard::Paste::Files(files) => self.upload(ssh::Upload::Files(files)),
            clipboard::Paste::Image(image) => self.upload(ssh::Upload::Image(image)),
            clipboard::Paste::Text(text) => {
                self.panes.paste(&text);
                self.after_input();
            }
        }
    }

    // tmux assumes a control client is focused on attach and pane switches.
    // Correct that once, then only report changes to the pane that opted in.
    fn sync_focus(&mut self) {
        let Some((id, focused)) = self.panes.focus_target(self.renderer.focused) else {
            self.blurred_pane = None;
            return;
        };
        let was_focused = self.blurred_pane != Some(id);
        self.blurred_pane = (!focused).then_some(id);
        if focused != was_focused {
            self.panes.send_bytes(id, &ghostty::focus_report(focused));
        }
    }

    fn on_focus(&mut self, gained: bool) {
        if gained {
            self.sync_window(false);
        } else {
            self.cancel_mouse();
            self.high_surrogate = None;
            self.suppress_char = false;
        }
        self.renderer.focused = gained;
        self.sync_focus();
        self.flush();
        self.draw(true);
    }

    fn cell_at(&self, x: i32, y: i32) -> (u16, u16) {
        let col = (x.max(0) / self.fonts.cell_w).min(self.cols as i32 - 1).max(0);
        let row = (y.max(0) / self.fonts.cell_h).min(self.rows as i32 - 1).max(0);
        (col as u16, row as u16)
    }

    // The mouse, per pane (normal mode: the one terminal). A program that
    // asked for the mouse gets its events (in control mode straight from
    // here, as tmux's default mouse bindings pass them on); otherwise the
    // left button selects, a click opens a link and the wheel scrolls.
    // bit: 0 left, 1 middle, 2 right.
    fn on_button(&mut self, bit: u8, down: bool, x: i32, y: i32, shift: bool) {
        if down {
            self.retry_paste(true);
        }
        if !down && self.buttons & (1 << bit) == 0 {
            return; // already released on capture loss
        }
        // Windows may coalesce the last move into button-up. Ghostty
        // extends a local selection on drag, not on release.
        if !down && bit == 0 && !self.reporting && !self.chrome_drag && self.copy_press.is_none()
            && self.mouse_pane.is_some() && self.mouse_point != (x, y)
        {
            self.on_move(x, y);
        }
        self.track_mouse(x, y);
        let (col, row) = self.cell_at(x, y);
        let (cw, ch) = (self.fonts.cell_w, self.fonts.cell_h);
        // Outside the panes (control mode: tabs, borders, pane titles).
        if self.chrome_drag
            || (down && bit == 0 && self.buttons == 0 && !shift && self.panes.pane_at(col, row).is_none() && self.panes.chrome_mouse(panes::ChromeMouse::Down, col, row))
        {
            if down {
                if self.buttons == 0 {
                    unsafe { SetCapture(self.hwnd) };
                }
                self.buttons |= 1 << bit;
                self.chrome_drag = true;
                self.last_chrome = Some((col, row));
                self.mouse_pane = None;
            } else {
                self.buttons &= !(1 << bit);
                if bit == 0 && self.chrome_drag {
                    self.chrome_drag = false;
                    // Windows can coalesce mouse moves. The release cell
                    // may be the first event at the final destination.
                    if self.last_chrome != Some((col, row)) {
                        self.panes.chrome_mouse(panes::ChromeMouse::Move, col, row);
                    }
                    self.panes.chrome_mouse(panes::ChromeMouse::Up, col, row);
                }
                if self.buttons == 0 {
                    let _ = unsafe { ReleaseCapture() };
                }
            }
            self.after_input();
            return;
        }
        if down {
            if self.buttons == 0 {
                self.mouse_pane = self.panes.pane_at(col, row);
                let hit = self.mouse_pane.map(|(id, _)| id);
                // Shift forces local selection, as in xterm.js.
                self.reporting = !shift && hit.is_some_and(|id| !self.panes.in_copy(id) && self.panes.term(id).is_some_and(|t| t.mouse_tracking()));
                if let Some(id) = hit {
                    self.panes.select(id);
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
        self.update_hover();
        let Some((id, _)) = self.mouse_pane else {
            self.after_input();
            return;
        };
        if self.reporting {
            let button = MOUSE_BUTTONS[bit as usize];
            let action = if down { GhosttyMouseAction_GHOSTTY_MOUSE_ACTION_PRESS } else { GhosttyMouseAction_GHOSTTY_MOUSE_ACTION_RELEASE };
            self.pane_report(id, action, Some(button), x, y);
            self.last_motion = self.motion_at(id, x, y);
            self.after_input();
            return;
        }
        if bit != 0 {
            self.after_input();
            return;
        }
        let Some(r) = self.panes.pane_rect(id) else {
            self.copy_press = None;
            return;
        };
        let (pc, pr, px, py) = pane_point(r, x, y, cw, ch);
        let clicked = if down {
            self.pressed_link = self.link_under_mouse(id);
            None
        } else {
            self.pressed_link.take().filter(|link| self.link_under_mouse(id).as_ref() == Some(link)).map(|l| l.2)
        };
        // Control mode: the left button works tmux's copy mode, as tmux's
        // default mouse bindings (Shift: the local selection, as always).
        if down && self.buttons == 1 && !shift && self.panes.has_copy_mode() {
            if self.panes.clear_selection(None) {
                self.request_draw();
            }
            let double = std::time::Duration::from_millis(unsafe { GetDoubleClickTime() } as u64);
            let clicks = match self.last_click {
                Some((t, pane, at, n)) if pane == id && at == (pc, pr) && t.elapsed() < double && n < 3 => n + 1,
                _ => 1,
            };
            self.last_click = Some((Instant::now(), id, (pc, pr), clicks));
            self.copy_press = Some(CopyPress { pane: id, at: (pc, pr), last: (pc, pr), clicks, dragging: false });
            let ev = match clicks {
                2 => panes::CopyMouse::Double,
                3 => panes::CopyMouse::Triple,
                _ => panes::CopyMouse::Down,
            };
            self.panes.copy_mouse(id, ev, pc, pr);
            self.copy_timer();
            self.after_input();
            return;
        }
        if !down {
            if let Some(mut cp) = self.copy_press.take() {
                cp.drag_to(self.panes.as_mut(), pc, pr);
                if cp.dragging {
                    self.panes.copy_mouse(cp.pane, panes::CopyMouse::DragEnd, pc, pr);
                    self.copy_timer();
                } else if cp.clicks == 1 {
                    // A plain click on a link opens it, as without copy mode.
                    if let Some(uri) = clicked {
                        open_link(&uri);
                    }
                }
                self.after_input();
                return;
            }
        }
        let now = self.started.elapsed().as_nanos() as u64;
        let repeat = unsafe { GetDoubleClickTime() } as u64 * 1_000_000;
        let geo = (r.w as u32, cw as u32, r.h as u32 * ch as u32);
        if down {
            self.panes.clear_selection(Some(id));
        }
        let mut redraw = false;
        if let Some((term, gesture)) = self.panes.pane(id) {
            let kind = if down { ghostty::GestureKind::Press } else { ghostty::GestureKind::Release };
            let sel = gesture.event(term, kind, pc, pr, px as f64, py as f64, now, repeat, geo);
            if down {
                // A single click clears; a double or triple click selects.
                if sel.is_some() {
                    self.pressed_link = None;
                }
                term.set_selection(sel.as_ref());
                redraw = true;
            } else if !term.has_selection() {
                // A plain click on a link opens it, like xterm.js.
                if let Some(uri) = clicked {
                    open_link(&uri);
                }
            }
        }
        if redraw {
            self.flush();
            self.request_draw();
        } else {
            self.after_input();
        }
    }

    // Capture can move to another window without a button-up. Release
    // reported buttons, but don't open a link, copy text or drop a pane.
    fn cancel_mouse(&mut self) {
        let held = std::mem::take(&mut self.buttons);
        if held == 0 {
            return;
        }
        if unsafe { GetCapture() } == self.hwnd {
            let _ = unsafe { ReleaseCapture() };
        }
        if self.chrome_drag {
            self.panes.chrome_mouse(panes::ChromeMouse::Cancel, 0, 0);
            self.chrome_drag = false;
        } else if let Some((id, _)) = self.mouse_pane {
            if self.reporting {
                let (x, y) = self.mouse_point;
                for (i, button) in MOUSE_BUTTONS.into_iter().enumerate() {
                    if held & (1 << i) != 0 {
                        self.pane_report(id, GhosttyMouseAction_GHOSTTY_MOUSE_ACTION_RELEASE, Some(button), x, y);
                    }
                }
            } else if let Some(cp) = self.copy_press.take() {
                if cp.dragging || cp.clicks > 1 {
                    self.panes.copy_mouse(id, panes::CopyMouse::Cancel, 0, 0);
                    self.copy_timer();
                }
            } else if let Some((term, gesture)) = self.panes.pane(id) {
                gesture.reset(term);
            }
        }
        self.reporting = false;
        self.mouse_pane = None;
        self.last_motion = None;
        self.last_click = None;
        self.pressed_link = None;
        self.update_hover();
        self.after_input();
    }

    // Where a motion report would be: its pane, cell (or pixel, when the
    // program asked for pixels: mode 1016) and the buttons held.
    fn motion_at(&self, id: u32, x: i32, y: i32) -> Option<(u32, i32, i32, u8)> {
        let r = self.panes.pane_rect(id)?;
        let (pc, pr, px, py) = pane_point(r, x, y, self.fonts.cell_w, self.fonts.cell_h);
        let pixels = self.panes.term(id).is_some_and(|t| t.mode(1016));
        Some(if pixels { (id, px, py, self.buttons) } else { (id, pc as i32, pr as i32, self.buttons) })
    }

    // A mouse report to a pane's program, at a window pixel.
    fn pane_report(&mut self, id: u32, action: GhosttyMouseAction, button: Option<GhosttyMouseButton>, x: i32, y: i32) {
        let (cw, ch) = (self.fonts.cell_w, self.fonts.cell_h);
        let Some(r) = self.panes.pane_rect(id).or_else(|| {
            self.mouse_pane.filter(|(p, _)| *p == id && action == GhosttyMouseAction_GHOSTTY_MOUSE_ACTION_RELEASE).map(|(_, r)| r)
        }) else { return };
        let (_, _, px, py) = pane_point(r, x, y, cw, ch);
        let g = ghostty::MouseGeometry { width: r.w as u32 * cw as u32, height: r.h as u32 * ch as u32, cell_w: cw as u32, cell_h: ch as u32 };
        let Some(term) = self.panes.term(id) else { return };
        let bytes = self.mouse.encode(term, action, button, self.buttons != 0, px as f32, py as f32, Self::mods(), &g);
        self.panes.send_bytes(id, &bytes);
    }

    fn grid_cell(&self) -> Option<(u16, u16)> {
        let (x, y) = self.mouse_point;
        (x >= 0 && y >= 0 && x < self.cols as i32 * self.fonts.cell_w && y < self.rows as i32 * self.fonts.cell_h)
            .then(|| self.cell_at(x, y))
    }

    fn hover_cell(&self) -> Option<(u16, u16)> {
        if self.mouse_inside && self.buttons == 0 { self.grid_cell() } else { None }
    }

    fn track_mouse(&mut self, x: i32, y: i32) {
        self.mouse_point = (x, y);
        if !self.mouse_inside {
            let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: self.hwnd, dwHoverTime: 0 };
            let _ = unsafe { TrackMouseEvent(&mut tme) };
            self.mouse_inside = true;
        }
    }

    // Selection clamps to the pane edge. Link clicks must actually hit it.
    fn link_under_mouse(&self, pane: u32) -> Option<(u16, u16, String)> {
        let (col, row) = self.grid_cell()?;
        let (id, r) = self.panes.pane_at(col, row)?;
        if id != pane { return None; }
        let (pc, pr) = r.cell(col, row);
        Some((pc, pr, self.panes.term(id)?.link_at(pc, pr, r.w)?))
    }

    // WM_SETCURSOR precedes mouse motion and doesn't fire on output.
    fn refresh_link_cursor(&self, was_hand: bool) {
        if was_hand != self.panes.hover() && self.mouse_inside && self.buttons == 0 {
            self.set_mouse_cursor(true);
        }
    }

    fn set_mouse_cursor(&self, check_window: bool) {
        unsafe {
            let mut pt = POINT::default();
            if GetCursorPos(&mut pt).is_err() || (check_window && WindowFromPoint(pt) != self.hwnd)
                || !ScreenToClient(self.hwnd, &mut pt).as_bool() { return; }
            let (col, row) = self.cell_at(pt.x, pt.y);
            let cursor = if self.chrome_drag || self.panes.pane_at(col, row).is_none() {
                match self.panes.chrome_cursor(col, row) {
                    Some(panes::ChromeCursor::Hand) => IDC_HAND,
                    Some(panes::ChromeCursor::SizeWE) => IDC_SIZEWE,
                    Some(panes::ChromeCursor::SizeNS) => IDC_SIZENS,
                    Some(panes::ChromeCursor::SizeAll) => IDC_SIZEALL,
                    None => IDC_IBEAM,
                }
            } else if self.panes.hover() { IDC_HAND } else { IDC_IBEAM };
            SetCursor(Some(LoadCursorW(None, cursor).unwrap_or_default()));
        }
    }

    fn update_hover(&mut self) {
        let hand = self.panes.hover();
        self.panes.update_hover(self.hover_cell());
        self.refresh_link_cursor(hand);
        if self.panes.changed() {
            self.request_draw();
        }
    }

    fn on_move(&mut self, x: i32, y: i32) {
        let old = self.hover_cell();
        self.track_mouse(x, y);
        if self.hover_cell() != old {
            self.update_hover();
        }
        let (col, row) = self.cell_at(x, y);
        if self.chrome_drag {
            if self.last_chrome != Some((col, row)) {
                self.last_chrome = Some((col, row));
                self.panes.chrome_mouse(panes::ChromeMouse::Move, col, row);
                self.after_input();
            }
            return;
        }
        let (cw, ch) = (self.fonts.cell_w, self.fonts.cell_h);
        // The pane a held button went down in, or the one under the mouse.
        let (id, r) = match self.mouse_pane.filter(|_| self.buttons != 0) {
            Some((id, _)) => match self.panes.pane_rect(id) {
                Some(r) => (id, r),
                None => return,
            },
            None => match self.panes.pane_at(col, row) {
                Some(h) => h,
                None => return,
            },
        };
        let tracking = !self.panes.in_copy(id) && self.panes.term(id).is_some_and(|t| t.mouse_tracking());
        let shift = Self::mods() as u32 & GHOSTTY_MODS_SHIFT != 0;
        if tracking && (self.reporting || self.buttons == 0) && !(self.buttons == 0 && shift) {
            // One report per cell moved into, as xterm and tmux report (per
            // pixel in pixel mode).
            let at = self.motion_at(id, x, y);
            if at == self.last_motion {
                return;
            }
            self.last_motion = at;
            let held = MOUSE_BUTTONS
                .into_iter()
                .enumerate()
                .find(|(i, _)| self.buttons & (1 << i) != 0)
                .map(|(_, b)| b);
            self.pane_report(id, GhosttyMouseAction_GHOSTTY_MOUSE_ACTION_MOTION, held, x, y);
            self.after_input();
        } else if let Some(cp) = self.copy_press.as_mut().filter(|_| !self.reporting && self.buttons & 1 != 0) {
            // Copy mode: dragging selects (once off the cell pressed).
            let (pc, pr, _, _) = pane_point(r, x, y, cw, ch);
            if cp.drag_to(self.panes.as_mut(), pc, pr) {
                self.copy_timer();
                self.after_input();
            }
        } else if !self.reporting && self.buttons & 1 != 0 {
            let (pc, pr, px, py) = pane_point(r, x, y, cw, ch);
            let now = self.started.elapsed().as_nanos() as u64;
            let geo = (r.w as u32, cw as u32, r.h as u32 * ch as u32);
            let mut redraw = false;
            if let Some((term, gesture)) = self.panes.pane(id) {
                if let Some(sel) = gesture.event(term, ghostty::GestureKind::Drag, pc, pr, px as f64, py as f64, now, 0, geo) {
                    term.set_selection(Some(&sel));
                    redraw = true;
                }
            }
            if redraw {
                self.request_draw();
            }
        }
    }

    fn on_wheel(&mut self, delta: i32, x: i32, y: i32) {
        let shift = Self::mods() as u32 & GHOSTTY_MODS_SHIFT != 0;
        let (col, row) = self.cell_at(x, y);
        let Some((id, _)) = self.panes.pane_at(col, row) else { return };
        let total = delta + match self.wheel {
            Some((pane, shifted, rest)) if pane == id && shift == shifted => rest,
            _ => 0,
        };
        self.wheel = Some((id, shift, total % WHEEL_DELTA as i32));
        let notches = total / WHEEL_DELTA as i32;
        if notches == 0 {
            return;
        }
        if !shift && self.panes.copy_wheel(id, notches) {
            self.after_input();
            return;
        }
        let Some(t) = self.panes.term(id) else { return };
        let (tracking, alt_screen) = (t.mouse_tracking(), t.alt_screen());
        if tracking && !shift {
            let button = if notches > 0 { GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_FOUR } else { GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_FIVE };
            for _ in 0..notches.abs() {
                self.pane_report(id, GhosttyMouseAction_GHOSTTY_MOUSE_ACTION_PRESS, Some(button), x, y);
            }
        } else if alt_screen {
            // Like xterm.js: in the alternate screen without mouse tracking,
            // the wheel scrolls by sending arrow keys (3 lines a notch).
            self.panes.arrows(id, notches > 0, notches.unsigned_abs() as usize * 3);
        } else if self.panes.can_scroll(id) {
            self.panes.scroll(id, -(notches as isize) * 3);
        }
        self.after_input();
    }

    // Copy mode's timers (see Panes::copy_tick): run what's due, and set
    // COPY_TIMER for the next one.
    fn copy_timer(&mut self) {
        match self.panes.copy_tick() {
            Some(t) => unsafe {
                SetTimer(Some(self.hwnd), COPY_TIMER, (t.saturating_duration_since(Instant::now()).as_millis() as u32).max(1), None);
            },
            None => unsafe {
                let _ = KillTimer(Some(self.hwnd), COPY_TIMER);
            },
        }
    }

    // Shift+PgUp/PgDn: a page of history in the pane under the mouse (or
    // the active one), if it keeps history (control mode) and its program
    // hasn't the alternate screen up; otherwise the keys go to the program.
    fn page(&mut self, up: bool) -> bool {
        let mut pt = POINT::default();
        let under = unsafe { GetCursorPos(&mut pt).is_ok() && ScreenToClient(self.hwnd, &mut pt).as_bool() && pt.x >= 0 && pt.y >= 0 && pt.x < self.renderer.w && pt.y < self.renderer.h };
        let (col, row) = self.cell_at(pt.x, pt.y);
        let Some(id) = under.then(|| self.panes.pane_at(col, row).map(|h| h.0)).flatten().or(self.panes.active_pane()) else { return false };
        if !self.panes.can_scroll(id) {
            return false;
        }
        let Some(r) = self.panes.pane_rect(id) else { return false };
        let page = r.view.h.saturating_sub(1).max(1) as isize;
        self.panes.scroll(id, if up { -page } else { page });
        self.after_input();
        true
    }

    fn on_char(&mut self, unit: u16, alt: bool, repeat: u16) {
        if std::mem::take(&mut self.suppress_char) {
            return;
        }
        if let Some(paste) = self.current_paste() {
            paste.keys.push(DeferredKey::Char(unit, alt, repeat));
            return;
        }
        if (0xD800..0xDC00).contains(&unit) {
            self.high_surrogate = Some(unit);
            return;
        }
        let high = self.high_surrogate.take();
        let Some(ch) = char::from_u32(unit as u32).or_else(|| {
            char::decode_utf16([high?, unit]).next()?.ok()
        }) else { return };
        let mut buf = [0; 4];
        let text = ch.encode_utf8(&mut buf);
        for _ in 0..repeat {
            self.panes.text(text, alt);
        }
        self.after_input();
    }

    // A drag, partial wheel step or deferred paste belongs to the old PTY.
    fn reset_input(&mut self) {
        self.cancel_paste();
        if self.buttons != 0 && unsafe { GetCapture() } == self.hwnd {
            let _ = unsafe { ReleaseCapture() };
        }
        self.chrome_drag = false;
        self.wheel = None;
        self.high_surrogate = None;
        self.suppress_char = false;
        self.buttons = 0;
        self.reporting = false;
        self.mouse_pane = None;
        self.last_motion = None;
        self.pressed_link = None;
        self.copy_press = None;
        self.last_click = None;
        self.echo_from = None;
    }

    fn switch_mode(&mut self, shell: Shell, title: &HSTRING) {
        self.reset_input();
        let cell = (self.fonts.cell_w as u32, self.fonts.cell_h as u32);
        let at = unsafe { attach(&self.ssh, self.id, self.hwnd.0 as isize, shell, self.cols, self.rows, cell) };
        self.panes = at.panes;
        self.events = at.events;
        self.generation = at.generation;
        self.pty = at.pty;
        self.wake_pending = at.wake_pending;
        self.hold_armed = at.hold_armed;
        #[cfg(feature = "bench")]
        {
            self.switched = Some(Instant::now());
        }
        unsafe {
            let _ = SetWindowTextW(self.hwnd, title);
        }
        self.draw(true);
    }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let with_app = |f: &mut dyn FnMut(&mut App)| {
        APPS.with(|a| {
            if let Ok(mut a) = a.try_borrow_mut() {
                if let Some(app) = a.get_mut(&(hwnd.0 as isize)) {
                    f(app);
                }
            } else if matches!(msg, WM_MOVE | WM_SIZE | WM_DPICHANGED | WM_SETTINGCHANGE) || (msg == WM_TIMER && wp.0 == DISPLAY_TIMER) {
                // A nested resize must not disappear while another window
                // handler has the borrow. Re-read the geometry outside it.
                unsafe { SetTimer(Some(hwnd), DISPLAY_TIMER, DISPLAY_SETTLE_MS, None) };
            }
        })
    };
    unsafe {
        if matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN | WM_CHAR | WM_SYSCHAR | WM_MOUSEWHEEL | WM_LBUTTONDOWN | WM_MBUTTONDOWN | WM_RBUTTONDOWN) {
            with_app(&mut |app| {
                app.last_input = Instant::now();
                app.echo_from = Some(app.settled);
            });
        }
        match msg {
            WM_SIZE | WM_MOVE | WM_SETTINGCHANGE | WM_DISPLAYCHANGE => {
                if msg == WM_DISPLAYCHANGE {
                    SetTimer(Some(hwnd), DISPLAY_TIMER, DISPLAY_SETTLE_MS, None);
                }
                with_app(&mut |app| {
                    if msg == WM_SIZE {
                        // Collapse a burst of normal-window sizes into the next
                        // frame. Keep maximize, minimize and restore immediate.
                        let normal = wp.0 == SIZE_RESTORED as usize;
                        let was_normal = std::mem::replace(&mut app.was_restored, normal);
                        if normal && was_normal && !app.minimized && app.waiting_for_buffer.is_none()
                            && app.last_draw.elapsed() < app.frame
                        {
                            // During a drag Windows runs its own message loop.
                            // Wake it if the mouse stops before our next frame.
                            if !app.resize_pending {
                                SetTimer(Some(hwnd), RESIZE_TIMER, app.frame.as_millis() as u32, None);
                            }
                            app.resize_pending = true;
                            app.request_draw();
                            return;
                        }
                    } else if msg == WM_MOVE && app.resize_pending {
                        return;
                    }
                    if msg == WM_DISPLAYCHANGE {
                        app.monitor = 0; // the same monitor may have a new rate
                    }
                    if app.sync_window(msg == WM_SETTINGCHANGE) {
                        app.draw(true);
                    }
                });
                DefWindowProcW(hwnd, msg, wp, lp)
            }
            WM_TIMER if wp.0 == RESIZE_TIMER => {
                let _ = KillTimer(Some(hwnd), RESIZE_TIMER);
                with_app(&mut |app| {
                    if app.resize_pending { app.draw(true); }
                });
                LRESULT(0)
            }
            WM_POWERBROADCAST if matches!(wp.0 as u32, PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND | PBT_APMRESUMECRITICAL) => {
                SetTimer(Some(hwnd), DISPLAY_TIMER, DISPLAY_SETTLE_MS, None);
                LRESULT(1)
            }
            WM_TIMER if wp.0 == DISPLAY_TIMER => {
                let _ = KillTimer(Some(hwnd), DISPLAY_TIMER);
                with_app(&mut |app| {
                    app.monitor = 0;
                    app.sync_window(false);
                    // A resume can invalidate the device without moving or
                    // resizing the window. An idle shell won't trigger a draw.
                    app.draw(true);
                });
                LRESULT(0)
            }
            WM_APP_OUTPUT => {
                with_app(&mut |app| app.on_output(OUTPUT_SLICE));
                LRESULT(0)
            }
            WM_APP_SEARCH => {
                with_app(&mut |app| {
                    app.search_posted = false;
                    app.after_input();
                });
                LRESULT(0)
            }
            WM_PAINT => {
                crate::presentlog::mark("paint");
                let mut ps = PAINTSTRUCT::default();
                BeginPaint(hwnd, &mut ps);
                let _ = EndPaint(hwnd, &ps);
                with_app(&mut |app| {
                    if !app.resize_pending && (app.sync_window(false) || app.renderer.needs_paint()) {
                        app.draw(true);
                    }
                });
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                let mut handled = false;
                // Windows can combine held keys. Handle the repeat count
                // once, on the keydown or its translated character.
                with_app(&mut |app| handled = app.on_keydown(wp.0 as u16, App::mods(), (lp.0 as u16).max(1)));
                if handled { LRESULT(0) } else { DefWindowProcW(hwnd, msg, wp, lp) }
            }
            WM_CHAR | WM_SYSCHAR => {
                if msg == WM_CHAR && wp.0 == b',' as usize {
                    trace!(key());
                }
                with_app(&mut |app| app.on_char(wp.0 as u16, msg == WM_SYSCHAR, (lp.0 as u16).max(1)));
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
                // Use Shift as it was at the press, even if released by the next move.
                with_app(&mut |app| app.on_button(bit, down, x, y, wp.0 & 4 != 0)); // MK_SHIFT
                LRESULT(0)
            }
            WM_CANCELMODE | WM_CAPTURECHANGED => {
                with_app(&mut |app| app.cancel_mouse());
                DefWindowProcW(hwnd, msg, wp, lp)
            }
            WM_MOUSELEAVE => {
                with_app(&mut |app| {
                    app.mouse_inside = false;
                    app.update_hover();
                });
                LRESULT(0)
            }
            WM_SETCURSOR if (lp.0 & 0xffff) as u32 == HTCLIENT => {
                with_app(&mut |app| app.set_mouse_cursor(false));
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
                let delta = (wp.0 >> 16) as i16 as i32;
                with_app(&mut |app| app.on_wheel(delta, pt.x, pt.y));
                LRESULT(0)
            }
            WM_DROPFILES => {
                let drop = windows::Win32::UI::Shell::HDROP(wp.0 as *mut _);
                let mut paths = clipboard::dropped_files(drop);
                windows::Win32::UI::Shell::DragFinish(drop);
                if !paths.is_empty() {
                    with_app(&mut |app| app.upload(ssh::Upload::Files(std::mem::take(&mut paths))));
                }
                LRESULT(0)
            }
            WM_TIMER if wp.0 == CURSOR_TIMER => {
                with_app(&mut |app| {
                    if app.renderer.blinking() {
                        app.renderer.blink_tick();
                        app.request_draw();
                    }
                });
                LRESULT(0)
            }
            WM_TIMER if wp.0 == CLIP_COPY_TIMER => {
                clipboard::retry_copy(hwnd, false);
                LRESULT(0)
            }
            WM_TIMER if wp.0 == PASTE_TIMER => {
                with_app(&mut |app| app.retry_paste(false));
                LRESULT(0)
            }
            WM_TIMER if wp.0 == UPLOAD_ERROR_TIMER => {
                let _ = KillTimer(Some(hwnd), UPLOAD_ERROR_TIMER);
                SHARED.with(|s| {
                    if let Some(shared) = s.borrow().as_ref() {
                        let _ = SetWindowTextW(hwnd, &shared.window_title());
                    }
                });
                LRESULT(0)
            }
            WM_TIMER if wp.0 == HOLD_TIMER => {
                with_app(&mut |app| {
                    let now = Instant::now();
                    let (expired, next) = app.panes.expire_holds(now);
                    if let Some(at) = next {
                        // Another pane started later, or Windows woke us early.
                        let ms = (at - now).as_millis().max(1) as u32;
                        SetTimer(Some(hwnd), HOLD_TIMER, ms, None);
                    } else {
                        let _ = KillTimer(Some(hwnd), HOLD_TIMER);
                        app.hold_armed.set(false);
                    }
                    if expired {
                        app.draw(false);
                    }
                });
                LRESULT(0)
            }
            WM_TIMER if wp.0 == COPY_TIMER => {
                with_app(&mut |app| {
                    app.copy_timer();
                    app.after_input();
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
                        let _ = KillTimer(Some(hwnd), PREWARM_TIMER);
                    } else {
                        SetTimer(Some(hwnd), PREWARM_TIMER, PREWARM_EVERY_MS, None);
                    }
                });
                LRESULT(0)
            }
            WM_TIMER if wp.0 == TRIM_TIMER => {
                let _ = KillTimer(Some(hwnd), TRIM_TIMER);
                with_app(&mut |app| app.renderer.trim());
                LRESULT(0)
            }
            WM_APP_NEW_WINDOW => {
                open_window();
                LRESULT(0)
            }
            WM_APP_TOGGLE_MODE => {
                toggle_mode();
                LRESULT(0)
            }
            #[cfg(feature = "bench")]
            WM_APP_TEST_FRAME if std::env::var_os("SVNOCLIPBOARD").is_some() => {
                with_app(&mut |app| {
                    crate::presentlog::TARGET_TIME.set(wp.0 as u64);
                    app.draw(true);
                    crate::presentlog::TARGET_TIME.set(0);
                });
                LRESULT(0)
            }
            #[cfg(feature = "bench")]
            WM_APP_TEST_KEY if std::env::var_os("SVNOCLIPBOARD").is_some() => {
                with_app(&mut |app| {
                    app.on_keydown(wp.0 as u16, lp.0 as GhosttyMods, 1);
                });
                LRESULT(0)
            }
            #[cfg(feature = "bench")]
            WM_APP_TRANSLATE_KEY if std::env::var_os("SVNOCLIPBOARD").is_some() => {
                // Use this test thread's layout and Windows' dead-key state.
                // No global input or changes to the foreground window.
                let mut old = [0; 256];
                if wp.0 > 255 || GetKeyboardState(&mut old).is_err() { return LRESULT(0); }
                let mut state = [0; 256];
                state[wp.0] = 128;
                let mods = lp.0 as u32 & 7;
                let sys = mods & (GHOSTTY_MODS_CTRL | GHOSTTY_MODS_ALT) == GHOSTTY_MODS_ALT;
                for (bit, vk, side) in [(1, VK_SHIFT, VK_LSHIFT), (2, VK_CONTROL, VK_LCONTROL),
                    (4, VK_MENU, if sys { VK_LMENU } else { VK_RMENU })] {
                    if mods & bit != 0 {
                        state[vk.0 as usize] = 128;
                        state[side.0 as usize] = 128;
                    }
                }
                if SetKeyboardState(&state).is_err() { return LRESULT(0); }
                let scan = MapVirtualKeyW(wp.0 as u32, MAPVK_VK_TO_VSC);
                let repeat = ((lp.0 >> 8) & 255).max(1);
                let msg = MSG { hwnd, message: if sys { WM_SYSKEYDOWN } else { WM_KEYDOWN }, wParam: wp,
                    lParam: LPARAM(repeat | (scan as isize) << 16 | (sys as isize) << 29), ..Default::default() };
                crate::presentlog::mark("key");
                dispatch_input(&msg);
                return LRESULT(SetKeyboardState(&old).is_ok() as isize);
            }
            #[cfg(feature = "bench")]
            WM_APP_DUMP_PANES => {
                if let Ok(path) = std::env::var("SVPANEDUMP") {
                    with_app(&mut |app| panedump::write(app, &path));
                }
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
                let r = &*(lp.0 as *const RECT);
                let _ = SetWindowPos(hwnd, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
                // SetWindowPos need not send WM_SIZE if only the DPI changed.
                with_app(&mut |app| {
                    if app.sync_window(false) {
                        app.draw(true);
                    }
                });
                LRESULT(0)
            }
            WM_DESTROY => {
                clipboard::retry_copy(hwnd, true);
                // End this window's shell; quit with the last window.
                let left = APPS.with(|a| {
                    let mut a = a.borrow_mut();
                    if let Some(app) = a.remove(&(hwnd.0 as isize)) {
                        app.ssh.send(ssh::Command::Close(app.id));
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
        if p.deadline.get().is_none_or(|d| at < d) {
            p.deadline.set(Some(at));
        }
    });
}

// No queued messages. Borrow buffer events only for this wait: a resize
// or device change can replace them on the next message.
fn pacer_wait(handles: &mut Vec<HANDLE>) {
    handles.truncate(1); // the pacing timer
    // Windows leaves one of the 64 wait slots for the message queue.
    let mut owners = [0isize; 63];
    let mut next = None;
    APPS.with(|apps| {
        for (&id, app) in apps.borrow().iter() {
            let Some(at) = app.draw_at else { continue };
            if app.waiting_for_buffer.is_some() {
                let before = handles.len();
                app.renderer.wait_handles(handles);
                if handles.len() > before && handles.len() <= owners.len() {
                    owners[before..handles.len()].fill(id);
                    continue;
                }
                // Too many windows waiting: use this one's frame deadline.
                handles.truncate(before);
            }
            next = Some(at.min(next.unwrap_or(at)));
        }
    });
    unsafe {
        if let Some(at) = next {
            let due = -((at.saturating_duration_since(Instant::now()).as_nanos() / 100).max(1) as i64);
            let _ = SetWaitableTimer(handles[0], &due, 0, None, None, false);
        }
        let index = MsgWaitForMultipleObjectsEx(Some(handles), INFINITE, QS_ALLINPUT, MWMO_INPUTAVAILABLE).0 as usize;
        if (1..handles.len()).contains(&index) {
            APPS.with(|apps| {
                if let Some(app) = apps.borrow_mut().get_mut(&owners[index]) {
                    app.draw(false);
                }
            });
        }
    }
}

// Draw every window whose paced draw is due.
fn pacer_fire() {
    PACER.with(|p| p.deadline.set(None));
    APPS.with(|a| {
        if let Ok(mut a) = a.try_borrow_mut() {
            for app in a.values_mut() {
                let Some(at) = app.draw_at else { continue };
                if at > Instant::now() {
                    pacer_schedule(at);
                } else {
                    app.draw(false);
                }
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
    #[cfg(feature = "bench")]
    let ex = if std::env::var_os("SVHIDDEN").is_some() { WS_EX_TOOLWINDOW } else { ex };
    unsafe {
        // SVWHOLE=1: a borderless window over the whole monitor, taskbar
        // included; SVWHOLE=mark: also marked not fullscreen (the taskbar
        // stays on top). To see whether it needs the overlay plane (it
        // does, and keeps it while silent behind another window).
        #[cfg(feature = "bench")]
        let whole = std::env::var("SVWHOLE").ok();
        #[cfg(feature = "bench")]
        if let Some(mut r) = std::env::var("SVMONITOR").ok().and_then(|m| monitor_rect(&m, whole.is_some())) {
            // SVSIZE=<w>x<h>: that window size instead, from the monitor's
            // top right corner leftwards (a 4K window off a smaller screen's
            // left edge, to time 4K frames on it).
            if let Some((w, h)) = std::env::var("SVSIZE").ok().and_then(|s| s.split_once('x').and_then(|(w, h)| Some((w.parse::<i32>().ok()?, h.parse::<i32>().ok()?)))) {
                r = RECT { left: r.right - w, top: r.top, right: r.right, bottom: r.top + h };
            }
            let style = if whole.is_some() { WS_POPUP } else { WS_OVERLAPPEDWINDOW };
            let hwnd = CreateWindowExW(ex, class, title, style, r.left, r.top, r.right - r.left, r.bottom - r.top, None, None, Some(hinst), None)?;
            before_showing(hwnd);
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            if whole.as_deref() == Some("mark") {
                use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx};
                use windows::Win32::UI::Shell::{ITaskbarList2, TaskbarList};
                let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                let tl: ITaskbarList2 = CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER)?;
                tl.HrInit()?;
                tl.MarkFullscreenWindow(hwnd, false)?;
            }
            return Ok(hwnd);
        }
        // Made maximized and the size of the screen it opens on (the work
        // area of the monitor with the foreground window, the taskbar when it
        // was clicked): maximizing a window made at its default size left it
        // visible at that size for ~50 ms (filmed). It restores to 1200x800.
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(MonitorFromWindow(GetForegroundWindow(), MONITOR_DEFAULTTOPRIMARY), &mut mi);
        let r = mi.rcWork;
        let hwnd = CreateWindowExW(ex, class, title, WS_OVERLAPPEDWINDOW | WS_MAXIMIZE, r.left, r.top, r.right - r.left, r.bottom - r.top, None, None, Some(hinst), None)?;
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
    // Keep secondary test windows hidden too. STARTUPINFO only affects the first.
    #[cfg(feature = "bench")]
    if std::env::var_os("SVHIDDEN").is_some() {
        unsafe { let _ = KillTimer(Some(hwnd), UNCLOAK_TIMER); }
        return;
    }
    let off = BOOL(0);
    unsafe {
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_CLOAK, &off as *const BOOL as *const _, std::mem::size_of::<BOOL>() as u32);
        let _ = KillTimer(Some(hwnd), UNCLOAK_TIMER);
    }
}

// The work area of the monitor whose device name ends with `name`.
#[cfg(feature = "bench")]
// A monitor's work area, or (whole) all of it.
#[cfg(feature = "bench")]
fn monitor_rect(name: &str, whole: bool) -> Option<RECT> {
    unsafe extern "system" fn each(m: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
        unsafe {
            let (name, whole, out) = &mut *(data.0 as *mut (&str, bool, Option<RECT>));
            let mut info = MONITORINFOEXW::default();
            info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
            if GetMonitorInfoW(m, &mut info.monitorInfo as *mut MONITORINFO).as_bool() {
                let dev = String::from_utf16_lossy(&info.szDevice);
                if dev.trim_end_matches(char::from(0)).ends_with(*name) {
                    *out = Some(if *whole { info.monitorInfo.rcMonitor } else { info.monitorInfo.rcWork });
                    return BOOL(0);
                }
            }
            BOOL(1)
        }
    }
    let mut data: (&str, bool, Option<RECT>) = (name, whole, None);
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(each), LPARAM(&mut data as *mut _ as isize));
    }
    data.2
}

// What a window needs to show a mode: its panes, and the output for them
// from its shell, opened here on the connection.
struct Attached {
    generation: Rc<Cell<ssh::Generation>>,
    pty: Option<ssh::PtySize>,
    panes: Box<dyn panes::Panes>,
    events: Receiver<ssh::Event>,
    wake_pending: Arc<AtomicBool>,
    hold_armed: Rc<Cell<bool>>,
}

// Share one queued wake-up between the SSH producer and the UI resuming
// a partial batch. Posted messages can otherwise crowd out user input.
fn wake_output(h: isize, pending: &AtomicBool) {
    if !pending.swap(true, Ordering::AcqRel) {
        let _ = unsafe { PostMessageW(Some(HWND(h as *mut _)), WM_APP_OUTPUT, WPARAM(0), LPARAM(0)) };
    }
}

unsafe fn attach(ssh: &ssh::Ssh, id: ssh::WindowId, h: isize, shell: Shell, cols: u16, rows: u16, cell: (u32, u32)) -> Attached {
    let (ev_tx, ev_rx) = channel(ssh::EVENT_CAPACITY);
    let wake_pending = Arc::new(AtomicBool::new(false));
    let wake_flag = wake_pending.clone();
    let control = shell.control();
    let size = ssh::PtySize::new(cols, rows, cell);
    let generation = Rc::new(Cell::new(0));
    ssh.send(ssh::Command::Open {
        id,
        size,
        shell,
        events: ev_tx,
        wake: Box::new(move || wake_output(h, &wake_flag)),
    });
    let reply_ssh = ssh.clone();
    let hold_armed = Rc::new(Cell::new(false));
    let armed_cb = hold_armed.clone();
    let on_hold = move |on: bool| {
        if on && !armed_cb.replace(true) {
            unsafe { SetTimer(Some(HWND(h as *mut _)), HOLD_TIMER, HOLD_TIMEOUT.as_millis() as u32, None) };
        }
    };
    let panes: Box<dyn panes::Panes> = if control {
        Box::new(tmux::Client::new(h, cols, rows, cell, Rc::new(on_hold)))
    } else {
        let replies = generation.clone();
        let term = ghostty::Terminal::new(
            cols,
            rows,
            ghostty::Effects {
                // A reply belongs only to the PTY that asked for it.
                reply: Box::new(move |d: &[u8]| {
                    let g = replies.get();
                    if g != 0 {
                        reply_ssh.send(ssh::Command::Data(id, g, d.to_vec()));
                    }
                }),
                clipboard_write: Box::new(move |text: &str| clipboard::set_text(HWND(h as *mut _), text)),
                clipboard_read: Box::new(move || clipboard::get_text(HWND(h as *mut _))),
                render_hold: Box::new(on_hold),
                // tmux shows titles in its own pane borders.
                title_changed: Box::new(|| {}),
            },
        );
        Box::new(direct::Direct::new(term, cols, rows, cell))
    };
    Attached { generation, pty: (!control).then_some(size), panes, events: ev_rx, wake_pending, hold_armed }
}

// A maximized window with its own terminal and shell on the shared connection.
fn open_window() -> bool {
    let Some((ssh, title, id, shell)) = SHARED.with(|s| {
        let mut s = s.borrow_mut();
        let s = s.as_mut()?;
        s.next_id += 1;
        Some((s.ssh.clone(), s.window_title(), s.next_id, s.shell.clone()))
    }) else {
        return false;
    };
    unsafe {
        let Ok(hinst) = GetModuleHandleW(None) else { return false };
        let Ok(hwnd) = create_window(w!("svanterm"), PCWSTR(title.as_ptr()), hinst.into()) else {
            return false;
        };
        init_window(hwnd, ssh, id, shell)
    }
}

unsafe fn init_window(hwnd: HWND, ssh: ssh::Ssh, id: ssh::WindowId, shell: Shell) -> bool {
    unsafe {
        #[cfg(feature = "bench")]
        crate::presentlog::start(hwnd);
        crate::presentlog::mark("fonts-start");
        let Ok(fonts) = font::Fonts::new(GetDpiForWindow(hwnd), Some(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST))) else {
            let _ = DestroyWindow(hwnd);
            return false;
        };
        crate::presentlog::mark("fonts-ready");
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let (cols, rows) = fonts.grid_size(rc.right, rc.bottom);
        windows::Win32::UI::Shell::DragAcceptFiles(hwnd, true);

        let h = hwnd.0 as isize;
        let cell = (fonts.cell_w as u32, fonts.cell_h as u32);
        let at = attach(&ssh, id, h, shell, cols, rows, cell);
        let mut renderer = render::Renderer::new(hwnd);
        // ShowWindow can deliver WM_SETFOCUS before the app is registered.
        renderer.focused = GetFocus() == hwnd;
        renderer.resize(rc.right, rc.bottom);
        APPS.with(|a| {
            a.borrow_mut().insert(
                h,
                App {
                    id,
                    hwnd,
                    panes: at.panes,
                    fonts,
                    renderer,
                    blurred_pane: None,
                    ssh,
                    events: at.events,
                    generation: at.generation,
                    pty: at.pty,
                    cols,
                    rows,
                    high_surrogate: None,
                    suppress_char: false,
                    pending_paste: None,
                    mouse: ghostty::MouseEncoder::new(),
                    wheel: None,
                    mouse_inside: false,
                    mouse_point: (0, 0),
                    buttons: 0,
                    reporting: false,
                    hold_armed: at.hold_armed,
                    wake_pending: at.wake_pending,
                    search_posted: false,
                    last_draw: Instant::now(),
                    draw_at: None,
                    was_restored: false,
                    resize_pending: false,
                    waiting_for_buffer: None,
                    minimized: IsIconic(hwnd).as_bool(),
                    frame: refresh_interval(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST)),
                    monitor: MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST).0 as isize,
                    last_input: Instant::now(),
                    prewarm: 0,
                    echo_from: None,
                    settled: (0, 0),
                    started: Instant::now(),
                    pressed_link: None,
                    mouse_pane: None,
                    last_motion: None,
                    #[cfg(feature = "bench")]
                    switched: None,
                    copy_press: None,
                    last_click: None,
                    chrome_drag: false,
                    last_chrome: None,
                    cloaked: true,
                },
            )
        });
        let _ = InvalidateRect(Some(hwnd), None, false);
        SetTimer(Some(hwnd), PREWARM_TIMER, PREWARM_FIRST_MS, None);
        SetTimer(Some(hwnd), UNCLOAK_TIMER, UNCLOAK_AFTER_MS, None);
    }
    true
}

#[test]
fn link_clicks_follow_the_visible_destination() {
    for shell in [Shell::Direct(None), Shell::Control("tmux -C".into())] {
        unsafe {
            let hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), w!("STATIC"), w!("SVTEST-links"), WS_POPUP, 0, 0, 800, 600, None, None, None, None).unwrap();
            let (ssh, _commands) = ssh::Ssh::test_channel();
            assert!(init_window(hwnd, ssh, 1, shell));
            let mut app = APPS.with(|apps| apps.borrow_mut().remove(&(hwnd.0 as isize)).unwrap());
            app.minimized = true;
            if app.panes.has_copy_mode() {
                app.panes.feed(b"%session-changed $0 cc\n%layout-change @0 - abcd,40x6,0,0,1 *\n%session-window-changed $0 @0\n%window-pane-changed @0 %1\n");
            }
            let id = app.panes.active_pane().unwrap();
            let r = app.panes.pane_rect(id).unwrap();
            let (x, y) = (r.x * app.fonts.cell_w + 1, r.y * app.fonts.cell_h + 1);
            let write = |app: &mut App, s: &[u8]| app.panes.pane(id).unwrap().0.write(s);
            let hovered = |app: &mut App| app.panes.scene_with_mouse(app.hover_cell()).panes.iter().any(|p| p.hover.is_some());
            app.on_move(x, y);
            assert!(!hovered(&mut app));
            write(&mut app, b"\x1b]8;;https://a.org\x1b\\label\x1b]8;;\x1b\\");
            assert!(hovered(&mut app));
            app.on_button(0, true, x, y, false);
            app.on_button(0, false, x, y, false);
            assert_eq!(OPENED_LINKS.take(), ["https://a.org"]);
            let x2 = x + app.fonts.cell_w;
            app.on_button(0, true, x2, y, false);
            write(&mut app, b"\r\x1b[2Khttps://b.org");
            app.on_button(0, false, x2, y, false);
            assert!(OPENED_LINKS.take().is_empty());
            assert!(hovered(&mut app));
            write(&mut app, b"\r\x1b[2Kno link");
            assert!(!hovered(&mut app));
            write(&mut app, b"\rhttps://c.org");
            app.on_button(0, true, x, y, false);
            app.on_button(0, false, x - 2, y, false);
            assert!(OPENED_LINKS.take().is_empty());
            app.mouse_inside = false;
            assert!(!hovered(&mut app));
            drop(app);
            DestroyWindow(hwnd).unwrap();
        }
    }
}

#[test]
fn mouse_modifiers_and_capture_loss() {
    unsafe {
        let hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), w!("STATIC"), w!("SVTEST-selection"), WS_POPUP, 0, 0, 800, 600, None, None, None, None).unwrap();
        let (ssh, mut commands) = ssh::Ssh::test_channel();
        assert!(init_window(hwnd, ssh, 1, Shell::Direct(None)));
        commands.try_recv().unwrap();
        let mut app = APPS.with(|apps| apps.borrow_mut().remove(&(hwnd.0 as isize)).unwrap());
        app.cloaked = false;
        app.minimized = true;
        app.panes.feed("漢字abc\x1b[?1002h\x1b[?1006h".as_bytes());
        // Change only this test thread's keyboard state.
        let mut saved = [0; 256];
        GetKeyboardState(&mut saved).unwrap();
        let mut keys = [0; 256];
        SetKeyboardState(&keys).unwrap();
        // Shift at press, released before the final (coalesced) move.
        app.on_button(0, true, 0, 1, true);
        app.on_move(2 * app.fonts.cell_w - 1, 1);
        app.on_button(0, false, 4 * app.fonts.cell_w - 1, 1, false);
        let selected = app.panes.selection_text();
        let local = commands.try_recv().is_err();
        keys[VK_CONTROL.0 as usize] = 128;
        SetKeyboardState(&keys).unwrap();
        app.on_button(0, true, 1, 1, false);
        let _ = ReleaseCapture();
        app.cancel_mouse();
        app.on_button(0, false, 1, 1, false);
        SetKeyboardState(&saved).unwrap();
        DestroyWindow(hwnd).unwrap();
        assert!(local);
        assert_eq!(selected.as_deref(), Some("漢字"));
        for expected in [b"\x1b[<16;1;1M", b"\x1b[<16;1;1m"] {
            let ssh::Command::Data(_, _, data) = commands.try_recv().unwrap() else { panic!("missing mouse report") };
            assert_eq!(data, expected);
        }
        assert!(commands.try_recv().is_err());
    }
}

#[test]
#[ignore]
fn mouse_pipeline_cost() {
    unsafe {
        let hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), w!("STATIC"), w!("SVTEST-mouse"), WS_POPUP, 0, 0, 2400, 1080, None, None, None, None).unwrap();
        let (ssh, _commands) = ssh::Ssh::test_channel();
        assert!(init_window(hwnd, ssh, 1, Shell::Direct(None)));
        let mut app = APPS.with(|apps| apps.borrow_mut().remove(&(hwnd.0 as isize)).unwrap());
        app.minimized = true; // time input alone
        let cw = app.fonts.cell_w;
        println!("{}x{} cells, {} pixels per column", app.cols, app.rows, cw);
        for line in ["plain text with no link", "see https://example.com/abc for details"] {
            app.panes.feed(format!("\r{line}\x1b[K").as_bytes());
            drop(app.panes.scene_with_mouse(app.hover_cell()));
            for step in [1, cw] {
                let start = Instant::now();
                for i in 0..20000 {
                    app.on_move(i * step % (app.cols as i32 * cw), 1);
                    if app.panes.changed() {
                        drop(app.panes.scene_with_mouse(app.hover_cell()));
                    }
                }
                println!("{line}, step {step}px: {:?} per move", start.elapsed() / 20000);
            }
        }
        drop(app);
        DestroyWindow(hwnd).unwrap();
    }
}

#[test]
fn shortcut_without_wm_char_keeps_the_next_letter() {
    unsafe {
        let hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), w!("STATIC"), w!("SVTEST-keys"), WS_POPUP, 0, 0, 800, 600, None, None, None, None).unwrap();
        let (ssh, mut commands) = ssh::Ssh::test_channel();
        assert!(init_window(hwnd, ssh, 1, Shell::Control("tmux -C".into())));
        commands.try_recv().unwrap();
        let key = hwnd.0 as isize;
        APPS.with(|apps| {
            let mut apps = apps.borrow_mut();
            let app = apps.get_mut(&key).unwrap();
            app.minimized = true;
            assert!(app.on_keydown(VK_TAB.0, GHOSTTY_MODS_CTRL as GhosttyMods, 1));
            // Ctrl+Tab produces no WM_CHAR on Windows.
            assert!(!app.on_keydown(b'A' as u16, 0, 1));
            app.on_char(b'a' as u16, false, 1);
            assert!(app.on_keydown(VK_BACK.0, 0, 1));
            app.on_char(8, false, 1);
            apps.remove(&key);
        });
        for expected in ["C-Tab", "a", "BSpace"] {
            let ssh::Command::Data(_, _, data) = commands.try_recv().unwrap() else { panic!("missing key") };
            assert_eq!(data, format!("send-keys -K '{expected}'\n").as_bytes());
        }
        assert!(commands.try_recv().is_err());
        DestroyWindow(hwnd).unwrap();
    }
}

#[test]
fn keyboard_repeats_and_incomplete_utf16() {
    unsafe {
        let hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), w!("STATIC"), w!("SVTEST-repeat"), WS_POPUP, 0, 0, 800, 600, None, None, None, None).unwrap();
        let (ssh, mut commands) = ssh::Ssh::test_channel();
        assert!(init_window(hwnd, ssh, 1, Shell::Direct(None)));
        commands.try_recv().unwrap();
        let mut app = APPS.with(|apps| apps.borrow_mut().remove(&(hwnd.0 as isize)).unwrap());
        app.minimized = true;
        app.on_keydown(VK_BACK.0, 0, 3);
        app.on_char(8, false, 3); // already handled in the keydown
        app.on_keydown(VK_SPACE.0, GHOSTTY_MODS_CTRL as GhosttyMods, 2);
        app.on_char(32, false, 2);
        app.on_char(0xd83c, false, 1);
        app.on_char(b'a' as u16, true, 2);
        app.on_char(0xdf0d, false, 1); // interrupted by the letter
        app.on_char(0xd83c, false, 1);
        app.on_focus(false);
        app.on_char(0xdf0d, false, 1); // interrupted by the focus change
        app.on_char(0xd83c, false, 2);
        app.on_char(0xdf0d, false, 2);
        let mut bytes = Vec::new();
        while let Ok(ssh::Command::Data(_, _, data)) = commands.try_recv() {
            bytes.extend(data);
        }
        assert_eq!(bytes, "\x7f\x7f\x7f\0\0\x1ba\x1ba🌍🌍".as_bytes());
        drop(app);
        DestroyWindow(hwnd).unwrap();
    }
}

#[test]
fn delayed_input_stays_with_its_tmux_pane() {
    unsafe {
        let hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), w!("STATIC"), w!("SVTEST-paste"), WS_POPUP, 0, 0, 800, 600, None, None, None, None).unwrap();
        let (ssh, mut commands) = ssh::Ssh::test_channel();
        assert!(init_window(hwnd, ssh, 1, Shell::Control("tmux -C".into())));
        let ssh::Command::Open { events, .. } = commands.try_recv().unwrap() else { panic!("missing open") };
        let mut app = APPS.with(|apps| apps.borrow_mut().remove(&(hwnd.0 as isize)).unwrap());
        app.minimized = true;
        app.panes.feed(b"%session-changed $0 cc\n%layout-change @0 - abcd,21x6,0,0{10x6,0,0,1,10x6,11,0,2} *\n%session-window-changed $0 @0\n%window-pane-changed @0 %1\n");
        app.panes.take_out();
        assert_eq!(app.panes.active_pane(), Some(1));
        // Start just after Ctrl+V found the clipboard busy. No real clipboard
        // access or race against the 50 ms retry deadline.
        let defer = |app: &mut App| {
            app.pending_paste = Some(PendingPaste {
                retry: clipboard::Retry::new(), generation: app.panes.input_generation(), keys: Vec::new(),
            });
            app.on_char(b'x' as u16, false, 1);
            app.on_keydown(VK_UP.0, 0, 1);
        };
        defer(&mut app);
        events.try_send(ssh::Event::Output(b"%window-pane-changed @0 %2\n".to_vec())).unwrap();
        app.on_output(OUTPUT_SLICE);
        assert_eq!(app.panes.active_pane(), Some(2));
        app.on_char(b'y' as u16, false, 1);
        app.retry_paste(false);
        let ssh::Command::Data(_, _, data) = commands.try_recv().unwrap() else { panic!("missing fresh key") };
        assert_eq!(data, b"send-keys -K 'y'\n");
        assert!(commands.try_recv().is_err());
        defer(&mut app);
        app.panes.feed(b"%window-pane-changed @1 %3\n%window-pane-changed @0 %2\n");
        assert_eq!(app.current_paste().as_ref().unwrap().keys.len(), 2);
        app.panes.feed(b"%window-pane-changed @0 %1\n%window-pane-changed @0 %2\n");
        assert!(app.current_paste().is_none());
        defer(&mut app);
        events.try_send(ssh::Event::Ended("disconnected".into())).unwrap();
        app.on_output(OUTPUT_SLICE);
        assert!(app.pending_paste.is_none());
        defer(&mut app);
        events.try_send(ssh::Event::Started(2)).unwrap();
        app.on_output(OUTPUT_SLICE);
        assert!(app.pending_paste.is_none());
        DestroyWindow(hwnd).unwrap();
    }
}

#[test]
fn terminal_replies_stay_with_the_querying_shell() {
    unsafe {
        let hwnd = CreateWindowExW(WS_EX_TOOLWINDOW, w!("STATIC"), w!("SVTEST-report"), WS_POPUP, -32000, -32000, 800, 600, None, None, None, None).unwrap();
        let (ssh, mut commands) = ssh::Ssh::test_channel();
        assert!(init_window(hwnd, ssh, 1, Shell::Direct(None)));
        let ssh::Command::Open { events, .. } = commands.try_recv().unwrap() else { panic!("missing open") };
        let mut app = APPS.with(|apps| apps.borrow_mut().remove(&(hwnd.0 as isize)).unwrap());
        app.minimized = true;
        events.try_send(ssh::Event::Started(7)).unwrap();
        events.try_send(ssh::Event::Output(b"\x1b[4;9H\x1b[6n".to_vec())).unwrap();
        events.try_send(ssh::Event::Ended("disconnected".into())).unwrap();
        events.try_send(ssh::Event::Started(8)).unwrap();
        events.try_send(ssh::Event::Output(b"\x1b[6n".to_vec())).unwrap();
        app.on_output(std::time::Duration::from_secs(1));
        assert!(matches!(commands.try_recv(), Ok(ssh::Command::Data(1, 7, b)) if b == b"\x1b[4;9R"));
        assert!(matches!(commands.try_recv(), Ok(ssh::Command::Data(1, 8, b)) if b == b"\x1b[1;1R"));
        assert!(commands.try_recv().is_err());
        DestroyWindow(hwnd).unwrap();
    }
}

#[test]
fn upload_completion_cannot_cross_a_reconnect() {
    unsafe {
        let hwnd = CreateWindowExW(WS_EX_TOOLWINDOW, w!("STATIC"), w!("SVTEST-upload"), WS_POPUP, -32000, -32000, 800, 600, None, None, None, None).unwrap();
        let (ssh, mut commands) = ssh::Ssh::test_channel();
        assert!(init_window(hwnd, ssh, 1, Shell::Direct(None)));
        let ssh::Command::Open { events, .. } = commands.try_recv().unwrap() else { panic!("missing open") };
        let mut app = APPS.with(|apps| apps.borrow_mut().remove(&(hwnd.0 as isize)).unwrap());
        app.minimized = true;
        events.try_send(ssh::Event::Started(1)).unwrap();
        app.on_output(OUTPUT_SLICE);
        app.upload(ssh::Upload::Files(vec!["example.txt".into()]));
        let ssh::Command::Upload(1, target, _) = commands.try_recv().unwrap() else { panic!("missing upload") };
        assert_eq!(target, ssh::UploadTarget { generation: 1, pane: 0 });
        events.try_send(ssh::Event::Ended("disconnected".into())).unwrap();
        events.try_send(ssh::Event::Started(2)).unwrap();
        events.try_send(ssh::Event::Output(b"\x1b[?2004h".to_vec())).unwrap();
        events.try_send(ssh::Event::Uploaded(target, Ok(vec!["/tmp/stale".into()]))).unwrap();
        events.try_send(ssh::Event::Uploaded(ssh::UploadTarget { generation: 2, pane: 0 }, Ok(vec!["/tmp/new".into()]))).unwrap();
        app.on_output(std::time::Duration::from_secs(1));
        let ssh::Command::Data(1, 2, bytes) = commands.try_recv().unwrap() else { panic!("missing paste") };
        assert_eq!(bytes, b"\x1b[200~/tmp/new \x1b[201~");
        assert!(commands.try_recv().is_err());
        DestroyWindow(hwnd).unwrap();
    }
}

#[test]
fn output_yields_and_resumes_in_order() {
    unsafe {
        let hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), w!("STATIC"), w!("SVTEST-output"), WS_POPUP, 0, 0, 800, 600, None, None, None, None).unwrap();
        let (ssh, mut commands) = ssh::Ssh::test_channel();
        assert!(init_window(hwnd, ssh, 1, Shell::Direct(None)));
        let ssh::Command::Open { events, wake, .. } = commands.try_recv().unwrap() else { panic!("missing open") };
        let key = hwnd.0 as isize;
        // A zero budget deterministically yields after one event, even
        // with no further SSH traffic to wake the window.
        for data in [b"abc".as_slice(), b"\r", b"de"] {
            events.try_send(ssh::Event::Output(data.to_vec())).unwrap();
            wake();
        }
        let mut msg = MSG::default();
        for x in [3, 0, 2] {
            assert!(PeekMessageW(&mut msg, Some(hwnd), WM_APP_OUTPUT, WM_APP_OUTPUT, PM_REMOVE).as_bool());
            assert!(!PeekMessageW(&mut msg, Some(hwnd), WM_APP_OUTPUT, WM_APP_OUTPUT, PM_REMOVE).as_bool());
            APPS.with(|apps| {
                let mut apps = apps.borrow_mut();
                let app = apps.get_mut(&key).unwrap();
                app.minimized = true;
                app.on_output(std::time::Duration::ZERO);
                assert_eq!(app.panes.cursor(), (x, 0));
            });
        }
        assert!(!PeekMessageW(&mut msg, Some(hwnd), WM_APP_OUTPUT, WM_APP_OUTPUT, PM_REMOVE).as_bool());
        APPS.with(|apps| apps.borrow_mut().remove(&key));
        assert!(events.is_closed());
        DestroyWindow(hwnd).unwrap();
    }
}

#[test]
fn pacer_respects_each_window_deadline() {
    unsafe {
        let (ssh, _commands) = ssh::Ssh::test_channel();
        let later = Instant::now() + std::time::Duration::from_secs(60);
        let mut windows = Vec::new();
        for id in 1..=2 {
            let hwnd = CreateWindowExW(WS_EX_TOOLWINDOW, w!("STATIC"), w!("SVTEST-pace"), WS_POPUP, -32000, -32000, 800, 600, None, None, None, None).unwrap();
            assert!(init_window(hwnd, ssh.clone(), id, Shell::Direct(None)));
            let before = APPS.with(|apps| {
                let mut apps = apps.borrow_mut();
                let app = apps.get_mut(&(hwnd.0 as isize)).unwrap();
                app.renderer = render::Renderer::in_memory();
                app.renderer.resize(800, 600);
                app.draw_at = Some(if id == 1 { Instant::now() } else { later });
                app.last_draw
            });
            windows.push((hwnd, before));
        }
        pacer_fire();
        assert_eq!(PACER.with(|p| p.deadline.get()), Some(later));
        for (i, (hwnd, before)) in windows.into_iter().enumerate() {
            let app = APPS.with(|apps| apps.borrow_mut().remove(&(hwnd.0 as isize)).unwrap());
            assert_eq!(app.draw_at, (i == 1).then_some(later));
            assert_eq!(app.last_draw > before, i == 0);
            DestroyWindow(hwnd).unwrap();
        }
        PACER.with(|p| p.deadline.set(None));
    }
}

#[test]
fn minimized_output_waits_for_restore_to_draw() {
    unsafe {
        let hwnd = CreateWindowExW(WS_EX_TOOLWINDOW, w!("STATIC"), w!("SVTEST-minimize"), WS_POPUP, -32000, -32000, 800, 600, None, None, None, None).unwrap();
        let (ssh, mut commands) = ssh::Ssh::test_channel();
        assert!(init_window(hwnd, ssh, 1, Shell::Direct(None)));
        let ssh::Command::Open { events, .. } = commands.try_recv().unwrap() else { panic!("missing open") };
        let key = hwnd.0 as isize;
        let before = APPS.with(|apps| {
            let mut apps = apps.borrow_mut();
            let app = apps.get_mut(&key).unwrap();
            app.cloaked = false;
            app.renderer = render::Renderer::in_memory();
            app.renderer.resize(800, 600);
            app.panes.feed(b"\x1b[5 q");
            app.draw(true);
            assert!(app.renderer.blinking());
            app.draw_at = Some(Instant::now());
            app.waiting_for_buffer = Some(true);
            app.last_draw
        });
        let _ = ShowWindow(hwnd, SW_SHOWMINNOACTIVE);
        assert!(IsIconic(hwnd).as_bool());
        wndproc(hwnd, WM_SIZE, WPARAM(SIZE_MINIMIZED as usize), LPARAM(0));
        events.try_send(ssh::Event::Output(b"live".to_vec())).unwrap();
        wndproc(hwnd, WM_APP_OUTPUT, WPARAM(0), LPARAM(0));
        APPS.with(|apps| {
            let mut apps = apps.borrow_mut();
            let app = apps.get_mut(&key).unwrap();
            assert_eq!(app.panes.cursor(), (4, 0));
            assert!(app.draw_at.is_none());
            assert!(app.waiting_for_buffer.is_none());
            app.draw(true);
            assert_eq!(app.last_draw, before);
            assert!(!app.renderer.blinking());
        });
        // Restoring at the original size must redraw even without WM_PAINT.
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        assert!(!IsIconic(hwnd).as_bool());
        let mut rc = RECT::default();
        GetClientRect(hwnd, &mut rc).unwrap();
        assert_eq!((rc.right, rc.bottom), (800, 600));
        wndproc(hwnd, WM_SIZE, WPARAM(SIZE_RESTORED as usize), LPARAM(0));
        let app = APPS.with(|apps| apps.borrow_mut().remove(&key).unwrap());
        assert!(app.last_draw > before);
        assert!(!app.panes.changed());
        assert!(app.renderer.blinking());
        assert!(commands.try_recv().is_err());
        DestroyWindow(hwnd).unwrap();
    }
}

#[test]
fn resize_burst_uses_the_last_client_rect() {
    unsafe {
        let hwnd = CreateWindowExW(WS_EX_TOOLWINDOW, w!("STATIC"), w!("SVTEST-burst"), WS_POPUP, -32000, -32000, 800, 600, None, None, None, None).unwrap();
        let (ssh, mut commands) = ssh::Ssh::test_channel();
        assert!(init_window(hwnd, ssh, 1, Shell::Direct(None)));
        assert!(matches!(commands.try_recv(), Ok(ssh::Command::Open { .. })));
        let key = hwnd.0 as isize;
        wndproc(hwnd, WM_SIZE, WPARAM(SIZE_RESTORED as usize), LPARAM(0));
        APPS.with(|apps| {
            let mut apps = apps.borrow_mut();
            let app = apps.get_mut(&key).unwrap();
            app.last_draw = Instant::now();
            app.frame = std::time::Duration::from_secs(1);
        });
        for w in [900, 1000, 1100] {
            SetWindowPos(hwnd, None, 0, 0, w, 600, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE).unwrap();
            wndproc(hwnd, WM_SIZE, WPARAM(SIZE_RESTORED as usize), LPARAM(0));
            wndproc(hwnd, WM_PAINT, WPARAM(0), LPARAM(0));
        }
        assert!(commands.try_recv().is_err());
        // The user pauses with the mouse still down in the modal sizing loop.
        wndproc(hwnd, WM_TIMER, WPARAM(RESIZE_TIMER), LPARAM(0));
        let app = APPS.with(|apps| apps.borrow_mut().remove(&key).unwrap());
        assert_eq!((app.renderer.w, app.renderer.h), (1100, 600));
        let (cols, rows) = app.fonts.grid_size(1100, 600);
        let size = ssh::PtySize::new(cols, rows, (app.fonts.cell_w as u32, app.fonts.cell_h as u32));
        assert!(matches!(commands.try_recv(), Ok(ssh::Command::Resize(1, s)) if s == size));
        assert!(commands.try_recv().is_err());
        DestroyWindow(hwnd).unwrap();
    }
}

#[test]
fn resize_after_undocking() {
    // A hidden STATIC window lets us change the real client area without
    // delivering WM_SIZE to the app. No network or physical hotplug needed.
    unsafe {
        let hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), w!("STATIC"), w!("SVTEST-resize"), WS_POPUP, 0, 0, 3840, 2070, None, None, None, None).unwrap();
        let (ssh, mut commands) = ssh::Ssh::test_channel();
        assert!(init_window(hwnd, ssh, 1, Shell::Control("tmux -C".into())));
        let ssh::Command::Open { events, .. } = commands.try_recv().unwrap() else { panic!("missing open") };
        events.try_send(ssh::Event::Started(1)).unwrap();
        wndproc(hwnd, WM_APP_OUTPUT, WPARAM(0), LPARAM(0));
        // Acknowledge the initial commands and each resize before the next
        // display transition, as the live control client would.
        let ssh::Command::Data(1, 1, initial) = commands.try_recv().unwrap() else { panic!("missing tmux startup") };
        let key = hwnd.0 as isize;
        let acknowledge = |data: &[u8]| APPS.with(|apps| {
            let mut apps = apps.borrow_mut();
            let app = apps.get_mut(&key).unwrap();
            for _ in data.iter().filter(|&&b| b == b'\n') {
                app.panes.feed(b"%begin 1 1 1\n%end 1 1 1\n");
            }
        });
        acknowledge(&initial);
        let (cw, ch) = APPS.with(|apps| {
            let apps = apps.borrow();
            let fonts = &apps[&key].fonts;
            (fonts.cell_w, fonts.cell_h)
        });
        let mut check = |cols: u16, rows: u16, event: u32, wp: usize| {
            let (w, h) = (i32::from(cols) * cw + 1, i32::from(rows) * ch + 1);
            SetWindowPos(hwnd, None, 0, 0, w, h, SWP_NOZORDER | SWP_NOACTIVATE).unwrap();
            let rect = RECT { left: 0, top: 0, right: w, bottom: h };
            let lp = if event == WM_DPICHANGED { &rect as *const RECT as isize } else { 0 };
            wndproc(hwnd, event, WPARAM(wp), LPARAM(lp));
            APPS.with(|apps| {
                let apps = apps.borrow();
                let app = &apps[&key];
                assert_eq!((app.renderer.w, app.renderer.h), (w, h));
                assert_eq!((app.cols, app.rows), (cols, rows));
                assert_eq!(app.fonts.dpi, GetDpiForWindow(hwnd));
            });
            let ssh::Command::Data(1, 1, data) = commands.try_recv().unwrap() else { panic!("missing tmux resize") };
            assert!(data.starts_with(format!("refresh-client -C {cols}x{}\n", rows - 1).as_bytes()));
            acknowledge(&data);
        };
        check(196, 55, WM_DISPLAYCHANGE, 0);
        KillTimer(Some(hwnd), DISPLAY_TIMER).unwrap();

        // Simulate arriving from a monitor with a different scale. The
        // suggested rectangle is already in place, so there's no WM_SIZE.
        let dpi = GetDpiForWindow(hwnd);
        APPS.with(|apps| {
            let mut apps = apps.borrow_mut();
            let app = apps.get_mut(&key).unwrap();
            assert!(app.refresh_fonts(if dpi == 192 { 96 } else { 192 }, MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST)));
        });
        check(140, 42, WM_DPICHANGED, (dpi | (dpi << 16)) as usize);
        check(190, 53, WM_SIZE, SIZE_MAXIMIZED as usize);
        check(135, 38, WM_SIZE, SIZE_RESTORED as usize);

        // Resume before the desktop settles. The delayed check must pick
        // up the later size, and a stale WM_SIZE must not undo the repair.
        wndproc(hwnd, WM_POWERBROADCAST, WPARAM(PBT_APMRESUMEAUTOMATIC as usize), LPARAM(0));
        KillTimer(Some(hwnd), DISPLAY_TIMER).unwrap();
        check(100, 40, WM_TIMER, DISPLAY_TIMER);
        wndproc(hwnd, WM_SIZE, WPARAM(0), LPARAM(3840 | (2070 << 16)));
        // Even a resume on the same display must repaint a quiet shell.
        let before = APPS.with(|apps| apps.borrow()[&key].last_draw);
        wndproc(hwnd, WM_TIMER, WPARAM(DISPLAY_TIMER), LPARAM(0));
        assert!(APPS.with(|apps| apps.borrow()[&key].last_draw > before));
        assert!(commands.try_recv().is_err());
        // A reconnect sends the latest size again, on the new client.
        events.try_send(ssh::Event::Started(3)).unwrap();
        wndproc(hwnd, WM_APP_OUTPUT, WPARAM(0), LPARAM(0));
        let ssh::Command::Data(1, 3, data) = commands.try_recv().unwrap() else { panic!("missing tmux restart") };
        assert!(data.starts_with(b"refresh-client -C 100x39\n"));
        APPS.with(|apps| apps.borrow_mut().remove(&key));
        DestroyWindow(hwnd).unwrap();
    }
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
                title_changed: Box::new(|| {}),
            },
        );
        term.write(b"startup check \x1b[1mbold\x1b[0m \xe2\x9c\x93\r\n");
        let rs = ghostty::RenderState::new();
        unsafe { ghostty_render_state_update(rs.raw, term.raw()) == GhosttyResult_GHOSTTY_SUCCESS }
    });
    if ok.unwrap_or(false) { 0 } else { 4 }
}

unsafe fn dispatch_input(msg: &MSG) {
    unsafe {
        let _ = TranslateMessage(msg);
        DispatchMessageW(msg);
        // Dispatch translated characters before the next physical key.
        // Otherwise the input peek could take a Backspace before its text.
        if matches!(msg.message, WM_KEYDOWN | WM_SYSKEYDOWN) {
            let mut ch = MSG::default();
            while PeekMessageW(&mut ch, Some(msg.hwnd), WM_CHAR, WM_DEADCHAR, PM_REMOVE).as_bool()
                || PeekMessageW(&mut ch, Some(msg.hwnd), WM_SYSCHAR, WM_SYSDEADCHAR, PM_REMOVE).as_bool()
            {
                DispatchMessageW(&ch);
            }
        }
    }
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
    if let Some(i) = args.iter().position(|a| a == "--bench-vt") {
        let at = |n: usize| args.get(i + n).map_or("", |s| s.as_str());
        panedump::replay(at(1), at(2), at(3));
        return;
    }
    #[cfg(feature = "bench")]
    if args.iter().any(|a| a == "--bench-present") {
        bench::present(&arg("--bench-present").unwrap_or_else(|| "present.txt".into()));
        return;
    }
    let config = load_config().unwrap_or_else(|e| fatal(&e));
    let target = ssh::Target::parse(&config.ssh_host);
    let (shell, other) = shells(config.tmux.as_ref(), args.iter().any(|a| a == "--control"), exec, arg("--exec-other"));
    let forwards = ssh::Forwards { local: config.forward_ports.clone(), remote: config.reverse_forward_ports.clone() };

    // Overlap the first handshake with window creation and font setup.
    #[cfg(feature = "bench")]
    presentlog::open();
    let ssh = ssh::spawn(target, forwards, shell.control());

    // The panel's full refresh on battery (src/videohold.rs), on its own thread.
    videohold::start();
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let hinst: HINSTANCE = GetModuleHandleW(None).unwrap().into();
        // The icon linked in by build.rs (resource 1), at the sizes Windows
        // asks for: title bar and taskbar.
        let icon = |metric_w, metric_h| {
            LoadImageW(Some(hinst), PCWSTR(1 as *const u16), IMAGE_ICON, GetSystemMetrics(metric_w), GetSystemMetrics(metric_h), LR_DEFAULTCOLOR)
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
        SHARED.with(|s| *s.borrow_mut() = Some(Shared { ssh, title, next_id: 0, shell, other, toggled: false }));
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
        let mut handles = vec![PACER.with(|p| p.timer)];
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
                    pacer_wait(&mut handles);
                    continue;
                }
            }
            // PeekMessage returns WM_QUIT whatever its filter, so the input
            // peeks above can be the ones that get it.
            if msg.message == WM_QUIT {
                break;
            }
            dispatch_input(&msg);
        }
        // Dropping the shared sender ends the ssh thread.
        SHARED.with(|s| s.borrow_mut().take());
    }
}
