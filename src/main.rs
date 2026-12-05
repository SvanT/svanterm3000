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
// Ctrl+Shift+M: every window to the other mode (normal / tmux control).
const WM_APP_TOGGLE_MODE: u32 = WM_APP + 4;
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
// Copy mode's timers (control mode: a drag held at the top or bottom, a
// double click's copy; see Panes::copy_tick).
const COPY_TIMER: usize = 6;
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
// Longer than the pauses between keys: under G-SYNC on battery the panel
// drops back to its ~103 Hz timing once presents stop, and the next direct
// echo then waits 15-37 ms for it to switch to VRR (3 s: isolated keys'
// echo presented -> scan 8.8-9.1 ms; 10 s: 2.7-3.7; docs/240hz-vrr-notes.md).
const KEEP_FOR: std::time::Duration = std::time::Duration::from_secs(10);
// When the window isn't on an overlay, Windows puts it (back) there after
// ~60-100 presents in a row: so present every PROMOTE_GAP, up to this many
// times, until it is (~0.4 s).
const PROMOTE_PRESENTS: u32 = 150;

// Bench: SVPROMOTEN=<presents> changes PROMOTE_PRESENTS.
fn promote_presents() -> u32 {
    bench_ms("SVPROMOTEN").unwrap_or(PROMOTE_PRESENTS)
}
// Coming back to the front: this many of them go out regardless.
const PROMOTE_SURE: u32 = 120;

// Bench builds: SVKEEPALIVE=0, SVPROMOTE=0, SVKICK=0 and SVRETURN=0 turn the GPU
// renderer's keep-alive, refresh-rate presents, GPU wake and promotion on\n// coming back to the front off, to compare.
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

// Bench builds, SVKEEPALIVE=promote: no keep-alive presents while the
// window is on the direct path (echoes alone keep it there?), only to get
// it there. Under G-SYNC keep-alives slower than the panel's VRR minimum
// make it scan on its own, and echoes wait (docs/240hz-vrr-notes.md).
fn keep_until_direct() -> bool {
    cfg!(feature = "bench") && std::env::var_os("SVKEEPALIVE").is_some_and(|v| v == "promote")
}

// Promotion presents this often. Windows counts presents, not time: a
// window back after 3 s minimized went direct after ~63 presents, after
// 10 s after ~103, at any pace from 2.7 to 5 ms; not within 1.5 s at 1.7 ms
// or 21 ms (measured 2026-12-05, battery). Asked for 2 ms the presents
// come every ~2.7 ms: direct 0.23-0.39 s after a restore instead of
// 0.37-0.58 at the refresh rate. Bench: SVPROMOTEGAP=<ms, fractions too>.
const PROMOTE_GAP: std::time::Duration = std::time::Duration::from_millis(2);

fn promote_gap() -> std::time::Duration {
    #[cfg(feature = "bench")]
    if let Some(ms) = std::env::var("SVPROMOTEGAP").ok().and_then(|v| v.parse::<f64>().ok()) {
        return std::time::Duration::from_secs_f64(ms / 1000.0);
    }
    PROMOTE_GAP
}

// Bench builds, SVKEEPBEHIND=1: keep-alive presents go on while another
// window has the focus (as before 2026-12-05), to compare.
fn keep_behind() -> bool {
    cfg!(feature = "bench") && std::env::var_os("SVKEEPBEHIND").is_some_and(|v| v == "1")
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

// The left button pressed for copy mode (control mode, see on_button).
#[derive(Clone, Copy)]
struct CopyPress {
    pane: u32,
    // The pane's cell pressed, and the last one dragged to.
    at: (u16, u16),
    last: (u16, u16),
    // 1, 2 or 3: a single, double or triple click.
    clicks: u8,
    dragging: bool,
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
    ssh: ssh::Ssh,
    events: Receiver<ssh::Event>,
    cols: u16,
    rows: u16,
    high_surrogate: Option<u16>,
    suppress_char: bool,
    mouse: ghostty::MouseEncoder,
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
    // GPU renderer: keep-alive presents run until KEEP_FOR after this (the
    // last input, or the window coming back to the front).
    keep_from: Instant,
    // Minimized (WM_SIZE): coming back from it is a return to the front.
    iconic: bool,
    // GPU renderer: the last present (drawn or kept alive), and how many
    // refresh-rate presents are left to get onto an overlay.
    last_present: Instant,
    promote: u32,
    // Of those, how many go out before the window's "direct" is believed:
    // right after a switch back it can read direct and then not be (under
    // G-SYNC a composed frame shows about as soon), see back_in_front.
    promote_sure: u32,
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
    mouse_pane: Option<u32>,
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
    // Each mode's command (normal, control; None: a login shell), if both
    // are known: Ctrl+Shift+M switches between them.
    execs: Option<[Option<String>; 2]>,
    exec: Option<String>,
    // Switched since starting: the title says which mode is on.
    toggled: bool,
}

impl Shared {
    fn window_title(&self) -> HSTRING {
        if !self.toggled {
            return self.title.clone();
        }
        HSTRING::from(format!("{} ({})", self.title, if self.control { "control" } else { "normal" }))
    }
}

// Ctrl+Shift+M: switch every window to the other mode. The connection is
// made again with the mode's channel window (see ssh::WINDOW) and each
// window attaches to the same tmux session the other way; tmux keeps all
// the state, so this is like a reconnect.
fn toggle_mode() {
    let Some((ssh, control, exec, title)) = SHARED.with(|s| {
        let mut s = s.borrow_mut();
        let s = s.as_mut()?;
        let execs = s.execs.clone()?;
        s.control = !s.control;
        s.toggled = true;
        s.exec = execs[s.control as usize].clone();
        Some((s.ssh.clone(), s.control, s.exec.clone(), s.window_title()))
    }) else {
        return;
    };
    trace!(mark(format!("mode {}", if control { "control" } else { "normal" })));
    APPS.with(|a| {
        let mut a = a.borrow_mut();
        // Every shell closes before the connection does.
        for app in a.values() {
            ssh.send(ssh::Command::Close(app.id));
        }
        ssh.send(ssh::Command::Reconnect(if control { ssh::WINDOW_CONTROL } else { ssh::WINDOW }));
        for app in a.values_mut() {
            app.switch_mode(control, exec.clone(), &title);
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
            self.ssh.send(ssh::Command::Data(self.id, out));
        }
    }

    // After input: send it, and draw what it changed here (a selection, a
    // link's underline; in control mode a prompt or a message), which the
    // connection won't answer with.
    fn after_input(&mut self) {
        self.flush();
        if self.panes.changed() && !self.held.get() {
            self.request_draw();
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
        let mut scene = self.panes.scene();
        self.renderer.draw_scene(&mut scene, &mut self.fonts, full);
        drop(scene);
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

    // GPU renderer: present every PROMOTE_GAP until the window is on an
    // overlay (see PROMOTE_PRESENTS). Whether it is promoting now (not after
    // a recent failure).
    fn start_promote(&mut self) -> bool {
        if self.promote_failed.is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(30)) {
            return false;
        }
        if self.promote == 0 {
            self.promote = promote_presents();
            self.promote_sure = 0;
            crate::presentlog::mark("promote");
            pacer_schedule(Instant::now());
        }
        true
    }

    fn promote_step(&mut self) {
        if self.promote == 0 {
            return;
        }
        if self.minimized() {
            self.promote = 0; // not a failure: back_in_front tries again
            return;
        }
        if self.promote_sure == 0 && self.renderer.direct(self.frame) == Some(true) {
            crate::presentlog::mark("promoted");
            self.promote = 0;
            self.promote_failed = None;
            return;
        }
        // Never just before an echo: it would queue behind this present
        // and show a frame later.
        let gap = promote_gap();
        if self.last_present.elapsed() >= gap && !self.echo_pending() {
            if !self.renderer.keep_alive() {
                self.promote = 0;
                return;
            }
            self.last_present = Instant::now();
            self.promote -= 1;
            self.promote_sure = self.promote_sure.saturating_sub(1);
            if self.promote == 0 {
                crate::presentlog::mark("promote-failed");
                self.promote_failed = Some(Instant::now());
            }
        }
        if self.promote > 0 {
            pacer_schedule((self.last_present + gap).max(Instant::now() + std::time::Duration::from_micros(500)));
        }
    }

    fn minimized(&self) -> bool {
        unsafe { IsIconic(self.hwnd) }.as_bool()
    }

    // GPU renderer, the window back in front (switched back to, or
    // restored): get it onto an overlay again before the first key, and
    // keep it there as after input. Windows takes a minimized window off
    // the overlay, and a covered one once its keep-alive has stopped: the
    // first echoes after that were all composed (measured 2026-12-05,
    // 11-15 ms instead of 6-14). Promotion takes ~0.4 s at 240 Hz, usually
    // before the first key. Bench: SVRETURN=0 turns it off, to compare.
    fn back_in_front(&mut self) {
        if !self.renderer.latency_aids() || !latency_aid("SVKEEPALIVE") || !latency_aid("SVRETURN") || self.minimized() {
            return;
        }
        crate::presentlog::mark("back");
        self.keep_from = Instant::now();
        unsafe { SetTimer(self.hwnd, KEEP_TIMER, keep_every_ms(), None) };
        if latency_aid("SVPROMOTE") {
            // The whole burst Windows wants (~60-110 presents, ~0.3 s),
            // whatever direct() says: after a 3 s cover it read direct after
            // one present and the first keys were composed (2 of 2 rounds).
            self.promote_failed = None;
            if self.start_promote() {
                self.promote = promote_presents();
                // Bench: SVPROMOTESURE=0 believes direct() from the start.
                self.promote_sure = if latency_aid("SVPROMOTESURE") { PROMOTE_SURE } else { 0 };
            }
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
                    self.panes.feed(&chunk);
                    trace!(parsed(chunk.len(), t0.elapsed()));
                    any = true;
                }
                ssh::Event::Started => {
                    trace!(mark("started".into()));
                    self.panes.started();
                    any = true;
                }
                ssh::Event::Ended(reason) => {
                    trace!(mark(format!("message {reason}")));
                    self.panes.ended(&reason);
                    any = true;
                }
                ssh::Event::Uploaded(Ok(paths)) => {
                    let quoted: Vec<String> = paths.iter().map(|p| if p.contains(' ') { format!("\"{p}\"") } else { p.clone() }).collect();
                    self.panes.paste_uploaded(&format!("{} ", quoted.join(" ")));
                }
                ssh::Event::Uploaded(Err(_)) => {}
            }
        }
        if any {
            trace!(count(if self.held.get() { trace::BATCH_HELD } else { trace::BATCH_FREE }));
        }
        #[cfg(feature = "bench")]
        crate::presentlog::mark("parsed");
        self.flush();
        if self.panes.changed() && !self.held.get() {
            self.request_draw();
            self.settled = self.panes.cursor();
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
            self.ssh.send(ssh::Command::Resize(self.id, cols, rows));
        }
        self.panes.resize(cols, rows, (self.fonts.cell_w as u32, self.fonts.cell_h as u32));
        self.flush();
        self.draw(true);
    }

    // Moved to a monitor with a different DPI: new font sizes; the resize
    // that follows recomputes columns and rows.
    fn on_dpi(&mut self, dpi: u32) {
        let monitor = unsafe { MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST) };
        if let Ok(fonts) = font::Fonts::new(dpi, Some(monitor)) {
            self.fonts = fonts;
            self.renderer.fonts_changed();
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
        let alt = mods as u32 & GHOSTTY_MODS_ALT != 0;
        if vk == b'M' as u16 && ctrl && shift {
            // Every window switches, outside this handler (see toggle_mode).
            unsafe {
                let _ = PostMessageW(self.hwnd, WM_APP_TOGGLE_MODE, WPARAM(0), LPARAM(0));
            }
        } else if vk == b'N' as u16 && ctrl && shift {
            // A new window, created outside this handler (see WM_APP_NEW_WINDOW).
            unsafe {
                let _ = PostMessageW(self.hwnd, WM_APP_NEW_WINDOW, WPARAM(0), LPARAM(0));
            }
        } else if vk == b'V' as u16 && ctrl && shift {
            self.panes.text("\x16", false); // literal ^V
            self.after_input();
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
            self.after_input();
            self.suppress_char = suppress;
            return true;
        }
        self.suppress_char = true;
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
        self.panes.paste(&text);
        self.after_input();
    }

    fn on_focus(&mut self, gained: bool) {
        self.renderer.focused = gained;
        self.panes.focus(gained);
        self.flush();
        self.draw(true);
        if gained {
            self.back_in_front();
        } else if !keep_behind() {
            // Another window has the keyboard: no keep-alive or promotion
            // presents until this one is back in front (back_in_front gets
            // it onto the overlay again before the first key).
            unsafe {
                let _ = KillTimer(self.hwnd, KEEP_TIMER);
            }
            self.promote = 0;
        }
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
    fn on_button(&mut self, bit: u8, down: bool, x: i32, y: i32) {
        let shift = Self::mods() as u32 & GHOSTTY_MODS_SHIFT != 0;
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
                self.mouse_pane = None;
            } else {
                self.buttons &= !(1 << bit);
                if bit == 0 && self.chrome_drag {
                    self.chrome_drag = false;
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
                let hit = self.panes.pane_at(col, row).map(|h| h.0);
                self.mouse_pane = hit;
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
        let Some(id) = self.mouse_pane else {
            self.after_input();
            return;
        };
        if self.reporting {
            let button = [GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_LEFT, GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_MIDDLE, GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_RIGHT][bit as usize];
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
        let Some(r) = self.panes.pane_rect(id) else { return };
        let (pc, pr, px, py) = pane_point(r, x, y, cw, ch);
        // Control mode: the left button works tmux's copy mode, as tmux's
        // default mouse bindings (Shift: the local selection, as always).
        if down && self.buttons == 1 && !shift && self.panes.has_copy_mode() {
            self.panes.clear_selection(None);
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
            if let Some(cp) = self.copy_press.take() {
                if cp.dragging {
                    self.panes.copy_mouse(cp.pane, panes::CopyMouse::DragEnd, cp.last.0, cp.last.1);
                    self.copy_timer();
                } else if cp.clicks == 1 && cp.at == (pc, pr) {
                    // A plain click on a link opens it, as without copy mode.
                    if let Some(uri) = self.panes.term(id).and_then(|t| t.link_at(pc, pr, r.w)) {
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
                self.press_cell = Some((pc, pr));
                self.press_selected = sel.is_some();
                term.set_selection(sel.as_ref());
                redraw = true;
            } else if self.press_cell == Some((pc, pr)) && !self.press_selected && !term.has_selection() {
                // A plain click on a link opens it, like xterm.js.
                if let Some(uri) = term.link_at(pc, pr, r.w) {
                    open_link(&uri);
                }
            }
        }
        if redraw {
            self.flush();
            self.draw(true);
        } else {
            self.after_input();
        }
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
        let Some(r) = self.panes.pane_rect(id) else { return };
        let (_, _, px, py) = pane_point(r, x, y, cw, ch);
        let g = ghostty::MouseGeometry { width: r.w as u32 * cw as u32, height: r.h as u32 * ch as u32, cell_w: cw as u32, cell_h: ch as u32 };
        let Some(term) = self.panes.term(id) else { return };
        let bytes = self.mouse.encode(term, action, button, self.buttons != 0, px as f32, py as f32, Self::mods(), &g);
        self.panes.send_bytes(id, &bytes);
    }

    // Underline the link under the mouse, as xterm.js does, when a click
    // would open it (not while a program has the mouse, not mid-drag).
    fn update_hover(&mut self, x: i32, y: i32) {
        let (col, row) = self.cell_at(x, y);
        let hover = if self.buttons == 0 && x >= 0 && y >= 0 {
            self.panes.pane_at(col, row).and_then(|(id, r)| {
                let t = self.panes.term(id)?;
                if t.mouse_tracking() {
                    return None;
                }
                let (pc, pr) = r.cell(col, row);
                t.link_span(pc, pr, r.w).map(|(_, a, b)| (id, pr, a, b))
            })
        } else {
            None
        };
        self.panes.set_hover(hover);
        if self.panes.changed() && !self.held.get() {
            self.request_draw();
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
        self.update_hover(x, y);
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
            Some(id) => match self.panes.pane_rect(id) {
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
            let held = [GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_LEFT, GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_MIDDLE, GhosttyMouseButton_GHOSTTY_MOUSE_BUTTON_RIGHT]
                .into_iter()
                .enumerate()
                .find(|(i, _)| self.buttons & (1 << i) != 0)
                .map(|(_, b)| b);
            self.pane_report(id, GhosttyMouseAction_GHOSTTY_MOUSE_ACTION_MOTION, held, x, y);
            self.after_input();
        } else if let Some(mut cp) = self.copy_press.filter(|_| !self.reporting && self.buttons & 1 != 0) {
            // Copy mode: dragging selects (once off the cell pressed).
            let (pc, pr, _, _) = pane_point(r, x, y, cw, ch);
            if (pc, pr) == cp.last {
                return;
            }
            if !cp.dragging {
                self.panes.copy_mouse(cp.pane, panes::CopyMouse::DragStart, cp.at.0, cp.at.1);
                cp.dragging = true;
            }
            cp.last = (pc, pr);
            self.copy_press = Some(cp);
            self.panes.copy_mouse(cp.pane, panes::CopyMouse::Drag, pc, pr);
            self.copy_timer();
            self.after_input();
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
                self.draw(true);
            }
        }
    }

    // notches > 0 is up.
    fn on_wheel(&mut self, notches: i32, x: i32, y: i32) {
        let shift = Self::mods() as u32 & GHOSTTY_MODS_SHIFT != 0;
        let (col, row) = self.cell_at(x, y);
        let Some((id, _)) = self.panes.pane_at(col, row) else { return };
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
                SetTimer(self.hwnd, COPY_TIMER, (t.saturating_duration_since(Instant::now()).as_millis() as u32).max(1), None);
            },
            None => unsafe {
                let _ = KillTimer(self.hwnd, COPY_TIMER);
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
        self.panes.text(&text, alt);
        self.after_input();
    }

    // The other mode (toggle_mode): new panes, and a shell for them on the
    // new connection; what the old mode had going (a press, a hold)
    // is dropped.
    fn switch_mode(&mut self, control: bool, exec: Option<String>, title: &HSTRING) {
        let cell = (self.fonts.cell_w as u32, self.fonts.cell_h as u32);
        let at = unsafe { attach(&self.ssh, self.id, self.hwnd.0 as isize, control, exec, self.cols, self.rows, cell) };
        self.panes = at.panes;
        self.events = at.events;
        self.wake_pending = at.wake_pending;
        self.held = at.held;
        self.hold_since = at.hold_since;
        self.hold_armed = at.hold_armed;
        self.buttons = 0;
        self.reporting = false;
        self.mouse_pane = None;
        self.last_motion = None;
        self.press_cell = None;
        self.press_selected = false;
        self.copy_press = None;
        self.last_click = None;
        self.echo_from = None;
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
            }
        })
    };
    unsafe {
        if matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN | WM_CHAR | WM_SYSCHAR | WM_MOUSEWHEEL | WM_LBUTTONDOWN | WM_MBUTTONDOWN | WM_RBUTTONDOWN) {
            with_app(&mut |app| {
                app.last_input = Instant::now();
                app.keep_from = app.last_input;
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
                with_app(&mut |app| {
                    app.on_size(w, h);
                    // Restored: focus may have come while still minimized.
                    let iconic = wp.0 == SIZE_MINIMIZED as usize;
                    if app.iconic && !iconic {
                        app.iconic = false;
                        app.back_in_front();
                    }
                    app.iconic |= iconic;
                });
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
                let mut cursor = IDC_IBEAM;
                with_app(&mut |app| {
                    // Outside the panes: what a click or drag there does.
                    let mut pt = POINT::default();
                    let chrome = if GetCursorPos(&mut pt).is_ok() && ScreenToClient(app.hwnd, &mut pt).as_bool() {
                        let (col, row) = app.cell_at(pt.x, pt.y);
                        if app.chrome_drag || app.panes.pane_at(col, row).is_none() { app.panes.chrome_cursor(col, row) } else { None }
                    } else {
                        None
                    };
                    cursor = match chrome {
                        Some(panes::ChromeCursor::Hand) => IDC_HAND,
                        Some(panes::ChromeCursor::SizeWE) => IDC_SIZEWE,
                        Some(panes::ChromeCursor::SizeNS) => IDC_SIZENS,
                        Some(panes::ChromeCursor::SizeAll) => IDC_SIZEALL,
                        None if app.panes.hover() => IDC_HAND,
                        None => IDC_IBEAM,
                    };
                });
                SetCursor(LoadCursorW(None, cursor).unwrap_or_default());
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
                    if app.panes.held_panes() {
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
                    if (app.keep_from.elapsed() > keep_for() && !always) || app.minimized() || (!app.renderer.focused && !keep_behind() && !always) {
                        // Minimized: presents are composed and promotion
                        // fails (measured: ~1000 wasted presents in 43 s).
                        let _ = KillTimer(hwnd, KEEP_TIMER);
                    } else if app.promote > 0 || app.echo_pending() {
                        // Presenting at the refresh rate already, or an echo
                        // is on its way (it would queue behind a keep-alive).
                    } else if app.last_present.elapsed().as_millis() as u32 >= keep_every_ms() / 2 {
                        // Off the direct path: promote, or (after a failed
                        // promotion) keep presenting anyway.
                        let direct = app.renderer.direct(app.frame);
                        let promoting = direct == Some(false) && latency_aid("SVPROMOTE") && app.start_promote();
                        if promoting || (direct == Some(true) && keep_until_direct()) {
                        } else if app.renderer.keep_alive() {
                            app.last_present = Instant::now();
                        } else {
                            let _ = KillTimer(hwnd, KEEP_TIMER);
                        }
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
            WM_APP_TOGGLE_MODE => {
                toggle_mode();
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
            let hwnd = CreateWindowExW(ex, class, title, style, r.left, r.top, r.right - r.left, r.bottom - r.top, None, None, hinst, None)?;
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
    panes: Box<dyn panes::Panes>,
    events: Receiver<ssh::Event>,
    wake_pending: Arc<AtomicBool>,
    held: Rc<Cell<bool>>,
    hold_since: Rc<Cell<Option<Instant>>>,
    hold_armed: Rc<Cell<bool>>,
}

#[allow(clippy::too_many_arguments)]
unsafe fn attach(ssh: &ssh::Ssh, id: ssh::WindowId, h: isize, control: bool, exec: Option<String>, cols: u16, rows: u16, cell: (u32, u32)) -> Attached {
    let (ev_tx, ev_rx) = channel();
    let wake_pending = Arc::new(AtomicBool::new(false));
    let wake_flag = wake_pending.clone();
    ssh.send(ssh::Command::Open {
        id,
        size: (cols, rows),
        control,
        exec,
        events: ev_tx,
        // One queued wake-up at a time, not one per packet: a flood would
        // otherwise fill the queue, and posted messages are handed out
        // before keyboard input.
        wake: Box::new(move || {
            if wake_flag.swap(true, Ordering::AcqRel) {
                return;
            }
            let _ = unsafe { PostMessageW(HWND(h as *mut _), WM_APP_OUTPUT, WPARAM(0), LPARAM(0)) };
        }),
    });
    let reply_ssh = ssh.clone();
    let held = Rc::new(Cell::new(false));
    let held_cb = held.clone();
    let hold_since = Rc::new(Cell::new(None));
    let hold_armed = Rc::new(Cell::new(false));
    let (since_cb, armed_cb) = (hold_since.clone(), hold_armed.clone());
    let panes: Box<dyn panes::Panes> = if control {
        let on_hold: Rc<dyn Fn(bool)> = Rc::new(move |on: bool| {
            if on {
                unsafe { SetTimer(HWND(h as *mut _), HOLD_TIMER, HOLD_TIMEOUT_MS, None) };
            }
        });
        Box::new(tmux::Client::new(h, cols, rows, cell, on_hold))
    } else {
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
                        unsafe { SetTimer(HWND(h as *mut _), HOLD_TIMER, HOLD_TIMEOUT_MS, None) };
                    }
                }),
                // tmux shows titles in its own pane borders.
                title_changed: Box::new(|| {}),
            },
        );
        Box::new(direct::Direct::new(term, cols, rows, cell))
    };
    Attached { panes, events: ev_rx, wake_pending, held, hold_since, hold_armed }
}

// A maximized window with its own terminal and shell on the shared connection.
fn open_window() -> bool {
    let Some((ssh, title, id, control, exec)) = SHARED.with(|s| {
        let mut s = s.borrow_mut();
        let s = s.as_mut()?;
        s.next_id += 1;
        Some((s.ssh.clone(), s.window_title(), s.next_id, s.control, s.exec.clone()))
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

        let h = hwnd.0 as isize;
        let cell = (fonts.cell_w as u32, fonts.cell_h as u32);
        let at = attach(&ssh, id, h, control, exec, cols, rows, cell);
        let mut renderer = render::Renderer::new(hwnd);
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
                    ssh,
                    events: at.events,
                    cols,
                    rows,
                    high_surrogate: None,
                    suppress_char: false,
                    mouse: ghostty::MouseEncoder::new(),
                    buttons: 0,
                    reporting: false,
                    held: at.held,
                    hold_since: at.hold_since,
                    hold_armed: at.hold_armed,
                    wake_pending: at.wake_pending,
                    last_draw: Instant::now(),
                    draw_due: false,
                    frame: refresh_interval(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST)),
                    monitor: MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST).0 as isize,
                    last_input: Instant::now(),
                    keep_from: Instant::now(),
                    iconic: false,
                    prewarm: 0,
                    last_present: Instant::now(),
                    promote: 0,
                    promote_sure: 0,
                    promote_failed: None,
                    echo_from: None,
                    settled: (0, 0),
                    started: Instant::now(),
                    press_cell: None,
                    mouse_pane: None,
                    last_motion: None,
                    #[cfg(feature = "bench")]
                    switched: None,
                    press_selected: false,
                    copy_press: None,
                    last_click: None,
                    chrome_drag: false,
                    last_chrome: None,
                    cloaked: true,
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
                title_changed: Box::new(|| {}),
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
    // The command each mode runs, if both are known (for Ctrl+Shift+M):
    // without --exec, a login shell (which attaches tmux) or a control
    // client of the config's session (default "main"); with --exec, that
    // and --exec-other.
    let session = config.tmux.as_ref().map_or_else(default_session, |t| t.session.clone()).replace('\'', "");
    let execs: Option<[Option<String>; 2]> = match (&exec, arg("--exec-other")) {
        (None, _) => Some([None, Some(format!("tmux -C new-session -A -s '{session}'"))]),
        (Some(e), Some(other)) => Some(if control { [Some(other), Some(e.clone())] } else { [Some(e.clone()), Some(other)] }),
        (Some(_), None) => None,
    };
    let exec = match (exec, tmux) {
        (None, Some(_)) => execs.as_ref().and_then(|e| e[1].clone()),
        (exec, _) => exec,
    };
    let forwards = ssh::Forwards { local: config.forward_ports.clone(), remote: config.reverse_forward_ports.clone() };

    // The panel's full refresh on battery (src/videohold.rs), on its own thread.
    videohold::start();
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
        let ssh = ssh::spawn(target, forwards, if control { ssh::WINDOW_CONTROL } else { ssh::WINDOW });
        SHARED.with(|s| *s.borrow_mut() = Some(Shared { ssh, title, next_id: 0, control, execs, exec, toggled: false }));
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
            // The characters TranslateMessage just posted for a keystroke go
            // now: they're posted messages, so the input peek above would
            // take a key typed after them first (a Backspace before the
            // letters it should delete, while the app is busy).
            if matches!(msg.message, WM_KEYDOWN | WM_SYSKEYDOWN) {
                let mut ch = MSG::default();
                while PeekMessageW(&mut ch, msg.hwnd, WM_CHAR, WM_DEADCHAR, PM_REMOVE).as_bool()
                    || PeekMessageW(&mut ch, msg.hwnd, WM_SYSCHAR, WM_SYSDEADCHAR, PM_REMOVE).as_bool()
                {
                    DispatchMessageW(&ch);
                }
            }
        }
        // Dropping the shared sender ends the ssh thread.
        SHARED.with(|s| s.borrow_mut().take());
    }
}
