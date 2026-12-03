// tmux control mode (tmux -C): tmux sends each pane's output separately and
// says how the window is laid out; the app keeps a terminal per pane and
// draws the panes, their borders and titles and the status line itself, as
// tmux describes them. Keys go back as tmux key names (send-keys -K), so
// tmux runs its key bindings exactly as if they were typed in a normal
// client. See docs/control-mode-plan.md.
//
// tmux UI that a control client doesn't get drawn: copy mode is the app's
// own (src/copymode.rs, a port of tmux's, run by the user's copy-mode-vi
// bindings); the command prompt and confirm-before get a minimal prompt in
// the status line, since tmux would otherwise wait for typing in a prompt
// nobody can see; choose-tree, menus and popups aren't shown yet.
mod drag;
pub mod layout;
pub mod proto;
pub mod style;

use crate::copymode::{self, CopyMode, TermGrid};
use crate::ghostty::bindings::{GHOSTTY_MODS_ALT, GHOSTTY_MODS_CTRL, GHOSTTY_MODS_SHIFT, GhosttyMods};
use crate::ghostty::{self, RenderState, Terminal};
use crate::panes::{ChromeCursor, ChromeMouse, CopyMouse, Hover, Panes, Place};
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_BACK, VK_RETURN, VK_TAB};
use crate::render::{DecorCell, PaneView, Scene};
use layout::{Layout, Rect, Titles};
use proto::{Line, quote, quote_text};
use std::cell::{Cell as StdCell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::time::{Duration, Instant};
use style::{Color, Style};

/// A pane's program holding its screen (synchronized output) longer than
/// this is drawn anyway.
const HOLD_TIMEOUT: Duration = Duration::from_millis(1000);

fn clipboard_set(hwnd: isize, text: &str) {
    crate::clipboard::set_text(windows::Win32::Foundation::HWND(hwnd as *mut _), text);
}

fn clipboard_get(hwnd: isize) -> Option<String> {
    crate::clipboard::get_text(windows::Win32::Foundation::HWND(hwnd as *mut _))
}

pub struct Pane {
    pub term: Terminal,
    pub rs: RenderState,
    // The size of the terminal.
    size: (u16, u16),
    // Captures asked for and not back yet: output is dropped meanwhile (the
    // capture shows it).
    seeding: u32,
    seed: Seed,
    // Since when its program holds the screen (mode 2026).
    held: Rc<StdCell<Option<Instant>>>,
    // Its pane-border-format, expanded.
    title: String,
    pub gesture: ghostty::SelectionGesture,
    // tmux's history is in the terminal's scrollback (loaded on the first
    // scroll back; a new seed drops it).
    history: bool,
    // Rows to scroll once the history is in (up is negative).
    scroll_wanted: isize,
    // The last search in copy mode, for the next one (as tmux's).
    last_search: Option<String>,
    // Copy mode, if the pane is in it.
    copy: Option<Box<Copy>>,
}

// A pane in copy mode: tmux's copy mode state, the rows read from the
// terminal, and the output that came meanwhile (the terminal is left as it
// was, as tmux's copy mode shows a copy of the pane).
struct Copy {
    mode: CopyMode,
    cache: RefCell<HashMap<u32, Rc<copymode::Row>>>,
    pending: Vec<u8>,
    // More output came than PENDING_MAX: the pane's screen is captured again
    // when copy mode ends.
    overflow: bool,
    // The terminal's rows of history when last read (a reload adds some).
    hsize: u32,
    // A double or triple click selected: copy and leave then (as tmux's
    // binding waits 0.3 s, for another click).
    deadline: Option<Instant>,
    // A drag scrolled at the view's top or bottom: scroll on then, while
    // the mouse stays (every 50 ms, as tmux's drag timer).
    drag_at: Option<Instant>,
    // The history is on its way; scrolls asked for meanwhile wait for it.
    loading: bool,
    queue: Vec<(&'static str, u32)>,
}

const PENDING_MAX: usize = 8 << 20;

impl Drop for Pane {
    fn drop(&mut self) {
        self.gesture.free(&self.term);
    }
}

#[derive(Default)]
struct Seed {
    history: Option<Vec<Vec<u8>>>,
    alt: Vec<Vec<u8>>,
    screen: Vec<Vec<u8>>,
}

#[derive(Default)]
struct Window {
    // The visible layout as tmux sent it, and as panes (see reparse).
    raw: String,
    layout: Option<Layout>,
    active: Option<u32>,
}

// What a reply block answers.
enum Req {
    Ignore,
    // A command the user typed (a prompt): errors are shown.
    User,
    Styles,
    Keys,
    Windows,
    Status,
    Titles,
    SeedHistory(u32),
    SeedAlt(u32),
    SeedScreen(u32),
    SeedState(u32),
    PromptLabel,
    PromptInput,
    CopyOptions,
    ClipToken,
    ClipOption,
    // A buffer for the Windows clipboard (load-buffer -w).
    ClipCopy,
}

#[derive(Clone, Default)]
struct Styles {
    window: Style,
    window_active: Style,
    border: Style,
    border_active: Style,
    status: Style,
    message: Style,
    prefix: String,
    prefix2: String,
    focus_events: bool,
}

enum PromptKind {
    Command { template: Option<String>, copy: Option<CopyPrompt> },
    Confirm { command: String, key: String },
}

struct Prompt {
    label: String,
    input: String,
    kind: PromptKind,
    // command-prompt -P: shown over this pane's last row (its first with
    // the status line on top) rather than in the status line.
    pane: Option<u32>,
}

// A prompt opened from copy mode: its commands run there.
#[derive(Clone, Copy)]
struct CopyPrompt {
    pane: u32,
    // -N: digits only; another key ends it and then runs as a key.
    numeric: bool,
    // -1: one key.
    single: bool,
    // A search (down or up): previewed as it's typed.
    search: Option<bool>,
}

// copy-mode-*-style.
#[derive(Clone, Default)]
struct CopyStyles {
    selection: Style,
    matched: Style,
    current: Style,
    mark: Style,
    position: Style,
}

pub struct Client {
    hwnd: isize,
    lines: proto::Lines,
    // The reply block being read: its number, whether it answers this
    // client, its lines.
    block: Option<(u64, bool, Vec<Vec<u8>>)>,
    reqs: VecDeque<Req>,
    out: Vec<u8>,
    panes: HashMap<u32, Pane>,
    windows: HashMap<u32, Window>,
    current: Option<u32>,
    styles: Styles,
    styles_raw: String,
    // pane-border-status; the status line (status, status-position).
    titles: Titles,
    status_on: bool,
    status_top: bool,
    status: String,
    message: Option<String>,
    prompt: Option<Prompt>,
    // (table, key) -> command, from list-keys.
    bindings: HashMap<(String, String), String>,
    session: Option<String>,
    // The key table tmux has this client in, as far as the keys sent tell.
    table: String,
    cols: u16,
    rows: u16,
    cell: (u32, u32),
    decor: Vec<Option<DecorCell>>,
    decor_dirty: Vec<bool>,
    prompt_cursor: Option<(u16, u16)>,
    palette: [u32; 256],
    // The link under the mouse: its pane, row and columns (inclusive).
    hover: Option<Hover>,
    // Each copy-mode pane's position, as shown at its top right.
    positions: Vec<(u32, String)>,
    copy_opts: copymode::Options,
    copy_styles: CopyStyles,
    copy_raw: String,
    // Something shown changed: draw. Panes moved: read every row again.
    changed: bool,
    pub moved: bool,
    on_hold: Rc<dyn Fn(bool)>,
    // The layout cell at the window's top left of the panes: (0, 0) unless
    // the layout is bigger than the window (see view_offset).
    offset: (u16, u16),
    // The clipboard (see CLIP_HOOKS): the server's token, the buffer that
    // changed last, and whether a program's OSC 52 copy is taken
    // (set-clipboard on).
    clip_token: Option<String>,
    last_buffer: Option<String>,
    osc_copy: Rc<StdCell<bool>>,
    // The status line's cells' windows (by index), and each pane title's
    // text (pane, window row, first and last column): for the mouse.
    tabs: Vec<Option<u32>>,
    title_spans: Vec<(u32, u16, u16, u16)>,
    // A tab, border or pane title being dragged (drag.rs).
    drag: Option<drag::Drag>,
    // A pane's program set its title: the titles are asked for again.
    title_set: Rc<StdCell<bool>>,
}

// The clipboard as tmux gives it to a normal client, for this control
// client. tmux sends a terminal's clipboard what's loaded with
// load-buffer -w or set-buffer -w (nvim's copy), and refresh-client -l asks
// the terminal for it (nvim's paste, which then reads the newest buffer),
// but neither reaches a control client. These hooks tell it with a message;
// they do nothing for a normal client, and stay in the server (the same
// each time, at index 3000). The message carries a token kept in the
// server, so other text shown with display-message isn't taken for one.
const CLIP_HOOKS: [&str; 3] = [
    "set-hook -g after-refresh-client[3000] { if -F '#{&&:#{hook_flag_l},#{client_control_mode}}' { display-message 'svclip #{@svanterm-clip} read #{pane_id}' } }",
    "set-hook -g after-load-buffer[3000] { if -F '#{&&:#{hook_flag_w},#{client_control_mode}}' { display-message 'svclip #{@svanterm-clip} write #{pane_id} #{hook_flag_b}' } }",
    "set-hook -g after-set-buffer[3000] { if -F '#{&&:#{hook_flag_w},#{client_control_mode}}' { display-message 'svclip #{@svanterm-clip} write #{pane_id} #{hook_flag_b}' } }",
];

// A random token for CLIP_HOOKS (kept if the server has one: set -o).
fn new_clip_token() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
    h.write_u32(std::process::id());
    let a = h.finish();
    h.write_u64(a);
    format!("{a:016x}{:016x}", h.finish())
}

// The options shown, in one format; message-style last: it can hold
// formats with | in them.
const STYLES: &str = "#{window-style}|#{window-active-style}|#{pane-border-style}|#{pane-active-border-style}|#{status-style}|#{prefix}|#{prefix2}|#{pane-border-status}|#{status}|#{status-position}|#{focus-events}|#{message-style}";
const STYLE_FIELDS: usize = 12;

// Copy mode's options; word-separators last: it can hold a |.
const COPY_OPTIONS: &str = "#{mode-keys}|#{wrap-search}|#{E:copy-mode-selection-style}|#{E:copy-mode-match-style}|#{E:copy-mode-current-match-style}|#{E:copy-mode-mark-style}|#{E:copy-mode-position-style}|#{word-separators}";
const COPY_FIELDS: usize = 8;

impl Client {
    /// `on_hold` hears of a pane's program starting to hold its screen.
    pub fn new(hwnd: isize, cols: u16, rows: u16, cell: (u32, u32), on_hold: Rc<dyn Fn(bool)>) -> Client {
        let mut c = Client {
            hwnd,
            lines: proto::Lines::default(),
            block: None,
            reqs: VecDeque::new(),
            out: Vec::new(),
            panes: HashMap::new(),
            windows: HashMap::new(),
            current: None,
            styles: Styles::default(),
            styles_raw: String::new(),
            titles: Titles::Off,
            status_on: true,
            status_top: false,
            status: String::new(),
            message: Some("connecting...".into()),
            prompt: None,
            bindings: HashMap::new(),
            session: None,
            table: "root".into(),
            cols,
            rows,
            cell,
            decor: Vec::new(),
            decor_dirty: Vec::new(),
            prompt_cursor: None,
            palette: ghostty::xterm_palette(),
            hover: None,
            positions: Vec::new(),
            copy_opts: copymode::Options::default(),
            copy_styles: CopyStyles::default(),
            copy_raw: String::new(),
            changed: true,
            moved: true,
            on_hold,
            offset: (0, 0),
            clip_token: None,
            last_buffer: None,
            osc_copy: Rc::new(StdCell::new(false)),
            tabs: Vec::new(),
            title_spans: Vec::new(),
            drag: None,
            title_set: Rc::new(StdCell::new(false)),
        };
        c.rebuild_decor();
        c
    }

    fn send(&mut self, line: &str, req: Req) {
        self.out.extend_from_slice(line.as_bytes());
        self.out.push(b'\n');
        self.reqs.push_back(req);
    }

    // Ask for everything shown: styles, key bindings, windows and layouts
    // (then each pane's screen), the status line and pane titles.
    fn sync(&mut self) {
        // Now, and when they change (tmux checks once a second).
        self.send(&format!("display-message -p '{STYLES}'"), Req::Styles);
        self.send(&format!("refresh-client -B 'svstyles::{STYLES}'"), Req::Ignore);
        self.send(&format!("display-message -p '{COPY_OPTIONS}'"), Req::CopyOptions);
        self.send(&format!("refresh-client -B 'svcopy::{COPY_OPTIONS}'"), Req::Ignore);
        self.send("list-keys", Req::Keys);
        self.send("list-windows -F '#{window_id} #{window_active} #{pane_id} #{window_visible_layout}'", Req::Windows);
        self.send("refresh-client -B 'svstatus::#{T:status-format[0]}'", Req::Ignore);
        self.send("refresh-client -B 'svtitle:%*:#{T:pane-border-format}'", Req::Ignore);
        self.send("display-message -p '#{T:status-format[0]}'", Req::Status);
        self.send("list-panes -s -F '#{pane_id} #{T:pane-border-format}'", Req::Titles);
        self.send(&format!("set -go @svanterm-clip {}", new_clip_token()), Req::Ignore);
        self.send("display-message -p '#{@svanterm-clip}'", Req::ClipToken);
        for hook in CLIP_HOOKS {
            self.send(hook, Req::Ignore);
        }
        self.send("display-message -p '#{set-clipboard}'", Req::ClipOption);
        self.send("refresh-client -B 'svclip::#{set-clipboard}'", Req::Ignore);
        self.rebuild_decor();
    }

    // A CLIP_HOOKS message: "svclip TOKEN read|write PANE [BUFFER]".
    fn clip_message(&mut self, args: &str) {
        let mut w = args.split(' ');
        let (Some(token), Some(what)) = (w.nth(1), w.next()) else { return };
        if self.clip_token.as_deref() != Some(token) {
            return;
        }
        let _pane = w.next();
        match what {
            "read" => {
                // As a terminal answers tmux: the clipboard in a new buffer.
                if let Some(text) = clipboard_get(self.hwnd) {
                    self.new_buffer(&text, false);
                }
            }
            "write" => {
                // load-buffer -w without -b: the buffer it made, which
                // %paste-buffer-changed named just before.
                let name = w.next().filter(|n| !n.is_empty()).map(str::to_string).or_else(|| self.last_buffer.clone());
                if let Some(name) = name {
                    self.send(&format!("show-buffer -b {}", quote(&name)), Req::ClipCopy);
                }
            }
            _ => {}
        }
    }

    fn line(&mut self, l: &[u8]) {
        log(b"< ", l);
        if let Some((number, _, body)) = self.block.as_mut() {
            match proto::parse(l) {
                Line::End { number: n, error } if n == *number => {
                    let (_, ours, body) = self.block.take().unwrap();
                    if ours {
                        let req = self.reqs.pop_front().unwrap_or(Req::Ignore);
                        self.reply(req, error, body);
                    }
                }
                _ => body.push(l.to_vec()),
            }
            return;
        }
        match proto::parse(l) {
            Line::Begin { number, ours } => self.block = Some((number, ours, Vec::new())),
            Line::Output { pane, data } => self.output(pane, &data),
            Line::Notice { name, args } => {
                let (name, args) = (name.to_string(), args.to_string());
                self.notice(&name, &args);
            }
            Line::End { .. } | Line::Text(_) => {}
        }
    }

    fn output(&mut self, pane: u32, data: &[u8]) {
        if let Some(p) = self.panes.get_mut(&pane) {
            if let Some(c) = p.copy.as_mut() {
                // Copy mode shows the pane as it was: the output waits.
                if p.seeding == 0 && !c.overflow {
                    if c.pending.len() + data.len() > PENDING_MAX {
                        c.overflow = true;
                        c.pending = Vec::new();
                    } else {
                        c.pending.extend_from_slice(data);
                    }
                }
                return;
            }
            if p.seeding == 0 {
                p.term.write(data);
                self.changed = true;
            }
        }
        // tmux has taken the title in by now (it parses output before
        // passing it on): its pane-border-format shows it, as tmux redraws
        // a normal client's borders when a title is set.
        if self.title_set.replace(false) {
            self.request_titles();
        }
    }

    fn request_titles(&mut self) {
        self.send("list-panes -s -F '#{pane_id} #{T:pane-border-format}'", Req::Titles);
    }

    fn notice(&mut self, name: &str, args: &str) {
        let mut words = args.split(' ');
        match name {
            "layout-change" => {
                let (Some(w), _, Some(visible)) = (words.next().and_then(proto::window_id), words.next(), words.next()) else { return };
                self.windows.entry(w).or_default().raw = visible.to_string();
                self.reparse(w);
                self.sync_panes();
                if self.current == Some(w) {
                    self.moved = true;
                    self.rebuild_decor();
                }
            }
            "window-add" => {
                self.send("list-windows -F '#{window_id} #{window_active} #{pane_id} #{window_visible_layout}'", Req::Windows);
            }
            "window-close" | "unlinked-window-close" => {
                if let Some(w) = words.next().and_then(proto::window_id) {
                    self.windows.remove(&w);
                    self.sync_panes();
                    if self.current == Some(w) {
                        self.current = None;
                    }
                    self.refresh_status();
                }
            }
            "window-pane-changed" => {
                if let (Some(w), Some(p)) = (words.next().and_then(proto::window_id), words.next().and_then(proto::pane_id)) {
                    self.windows.entry(w).or_default().active = Some(p);
                    if self.current == Some(w) {
                        self.moved = true;
                        self.rebuild_decor();
                    }
                }
            }
            "session-window-changed" => {
                let _session = words.next();
                if let Some(w) = words.next().and_then(proto::window_id) {
                    self.current = Some(w);
                    self.drop_hidden_history();
                    self.moved = true;
                    self.refresh_status();
                    self.rebuild_decor();
                }
            }
            "session-changed" => {
                // Attaching says which session first; a later one is another
                // session (switch-client): everything is new.
                let id = words.next().map(str::to_string);
                if self.session.is_some() && self.session != id {
                    self.panes.clear();
                    self.windows.clear();
                    self.current = None;
                    self.sync();
                }
                self.session = id;
            }
            "window-renamed" | "session-renamed" | "session-window-renamed" => self.refresh_status(),
            "subscription-changed" => {
                let Some((head, value)) = args.split_once(" : ") else { return };
                let mut h = head.split(' ');
                match h.next() {
                    Some("svstatus") => {
                        if self.status != value {
                            self.status = value.to_string();
                            self.rebuild_decor();
                        }
                    }
                    Some("svstyles") => {
                        let value = value.to_string();
                        self.apply_styles(&value);
                    }
                    Some("svcopy") => {
                        let value = value.to_string();
                        self.apply_copy_options(&value);
                    }
                    Some("svclip") => self.osc_copy.set(value == "on"),
                    Some("svtitle") => {
                        let pane = h.nth(3).and_then(proto::pane_id);
                        if let Some(p) = pane.and_then(|p| self.panes.get_mut(&p)) {
                            if p.title != value {
                                p.title = value.to_string();
                                self.rebuild_decor();
                            }
                        }
                    }
                    _ => {}
                }
            }
            "pause" => {
                if let Some(p) = words.next().and_then(proto::pane_id) {
                    self.send(&format!("refresh-client -A '%{p}:continue'"), Req::Ignore);
                    self.seed(p);
                }
            }
            "paste-buffer-changed" => self.last_buffer = Some(args.to_string()),
            "message" if args.starts_with("svclip ") => self.clip_message(args),
            "message" => {
                self.message = Some(args.to_string());
                self.rebuild_decor();
            }
            "exit" => {
                self.message = Some(if args.is_empty() { "tmux: detached".into() } else { format!("tmux: {args}") });
                self.rebuild_decor();
            }
            _ => {}
        }
    }

    fn reply(&mut self, req: Req, error: bool, body: Vec<Vec<u8>>) {
        let text = |i: usize| body.get(i).map(|l| String::from_utf8_lossy(l).into_owned()).unwrap_or_default();
        match req {
            Req::Ignore => {}
            Req::User => {
                if error && !body.is_empty() {
                    self.message = Some(text(0));
                    self.rebuild_decor();
                }
            }
            Req::Styles => {
                let line = text(0);
                self.apply_styles(&line);
            }
            Req::CopyOptions => {
                let line = text(0);
                self.apply_copy_options(&line);
            }
            Req::ClipToken => {
                let token = text(0);
                self.clip_token = (!error && !token.is_empty()).then_some(token);
            }
            Req::ClipOption => self.osc_copy.set(text(0) == "on"),
            Req::ClipCopy => {
                // show-buffer: the buffer's lines (tmux ends it with one
                // newline more).
                let lines: Vec<String> = body.iter().map(|l| String::from_utf8_lossy(l).into_owned()).collect();
                let text = lines.join("\n");
                if !error && !text.is_empty() {
                    clipboard_set(self.hwnd, &text);
                }
            }
            Req::Keys => {
                self.bindings.clear();
                for l in &body {
                    if let Some((table, key, cmd)) = parse_binding(&String::from_utf8_lossy(l)) {
                        self.bindings.insert((table, key), cmd);
                    }
                }
            }
            Req::Windows => {
                for l in &body {
                    let l = String::from_utf8_lossy(l);
                    let mut w = l.split(' ');
                    let (Some(id), Some(active), Some(pane), Some(layout)) = (w.next().and_then(proto::window_id), w.next(), w.next().and_then(proto::pane_id), w.next()) else { continue };
                    let win = self.windows.entry(id).or_default();
                    win.raw = layout.to_string();
                    win.active = Some(pane);
                    self.reparse(id);
                    if active == "1" {
                        self.current = Some(id);
                    }
                }
                self.sync_panes();
                self.drop_hidden_history();
                self.moved = true;
                self.rebuild_decor();
            }
            Req::Status => {
                self.status = text(0);
                self.rebuild_decor();
            }
            Req::Titles => {
                for l in &body {
                    let l = String::from_utf8_lossy(l);
                    if let Some((id, title)) = l.split_once(' ') {
                        if let Some(p) = proto::pane_id(id).and_then(|id| self.panes.get_mut(&id)) {
                            p.title = title.to_string();
                        }
                    }
                }
                self.rebuild_decor();
            }
            Req::SeedHistory(id) => {
                if let Some(p) = self.panes.get_mut(&id) {
                    p.seed.history = Some(if error { Vec::new() } else { body });
                }
            }
            Req::SeedAlt(id) => {
                if let Some(p) = self.panes.get_mut(&id) {
                    p.seed.alt = if error { Vec::new() } else { body };
                }
            }
            Req::SeedScreen(id) => {
                if let Some(p) = self.panes.get_mut(&id) {
                    p.seed.screen = body;
                }
            }
            Req::SeedState(id) => {
                let state = text(0);
                let cell = self.cell;
                let mut queued = Vec::new();
                if let Some(p) = self.panes.get_mut(&id) {
                    p.seeding = p.seeding.saturating_sub(1);
                    apply_seed(p, &state, cell);
                    if let Some(c) = p.copy.as_mut() {
                        // The pane's history came in (or it was captured
                        // again): the same text, with more above.
                        c.cache.borrow_mut().clear();
                        let g = TermGrid::new(&p.term, &c.cache);
                        let hsize = copymode::Grid::hsize(&g);
                        c.mode.regrid(&g, hsize as i64 - c.hsize as i64);
                        c.hsize = hsize;
                        c.pending.clear();
                        c.overflow = false;
                        if p.seeding == 0 && c.loading {
                            c.loading = false;
                            queued = std::mem::take(&mut c.queue);
                        }
                        p.term.set_scrolled(c.mode.oy as u64);
                        p.scroll_wanted = 0;
                    } else if p.history && p.seeding == 0 {
                        p.term.scroll(std::mem::take(&mut p.scroll_wanted));
                    }
                    self.changed = true;
                    self.moved = true;
                    self.update_positions();
                }
                for (cmd, n) in queued {
                    self.copy_command(id, cmd, &[], false, Some(n));
                }
            }
            Req::PromptLabel => {
                if let Some(p) = self.prompt.as_mut() {
                    p.label = text(0);
                    self.rebuild_decor();
                }
            }
            Req::PromptInput => {
                if let Some(p) = self.prompt.as_mut() {
                    p.input = text(0);
                    self.rebuild_decor();
                }
            }
        }
    }

    // The options shown (the STYLES format's fields).
    fn apply_styles(&mut self, line: &str) {
        if line == self.styles_raw {
            return;
        }
        self.styles_raw = line.to_string();
        let f: Vec<&str> = line.splitn(STYLE_FIELDS, '|').collect();
        if f.len() >= STYLE_FIELDS {
            let st = |s: &str, base: Style| {
                let mut v = base;
                style::apply(&mut v, s, &base);
                v
            };
            let status = st(f[4], Style::default());
            self.styles = Styles {
                window: st(f[0], Style::default()),
                window_active: st(f[1], Style::default()),
                border: st(f[2], Style::default()),
                border_active: st(f[3], Style::default()),
                status,
                message: st(f[11], Style::default()),
                prefix: f[5].to_string(),
                prefix2: f[6].to_string(),
                // A flag option: 1 in a format.
                focus_events: f[10] == "1" || f[10] == "on",
            };
            let titles = match f[7] {
                "top" => Titles::Top,
                "bottom" => Titles::Bottom,
                _ => Titles::Off,
            };
            if titles != self.titles {
                self.titles = titles;
                let ids: Vec<u32> = self.windows.keys().copied().collect();
                for w in ids {
                    self.reparse(w);
                }
                self.sync_panes();
            }
            // One status line (status 2-5 show only the first).
            let (on, top) = (f[8] != "off", f[9] == "top");
            if (on, top) != (self.status_on, self.status_top) {
                let resize = on != self.status_on;
                (self.status_on, self.status_top) = (on, top);
                if resize {
                    self.send_size();
                }
            }
            self.moved = true;
            self.rebuild_decor();
        }
    }

    // Copy mode's options (the COPY_OPTIONS format's fields).
    fn apply_copy_options(&mut self, line: &str) {
        if line == self.copy_raw {
            return;
        }
        self.copy_raw = line.to_string();
        let f: Vec<&str> = line.splitn(COPY_FIELDS, '|').collect();
        if f.len() < COPY_FIELDS {
            return;
        }
        let st = |s: &str| {
            let mut v = Style::default();
            style::apply(&mut v, s, &Style::default());
            v
        };
        self.copy_opts = copymode::Options { vi: f[0] != "emacs", wrap_search: f[1] == "1" || f[1] == "on", word_separators: f[7].to_string() };
        self.copy_styles = CopyStyles { selection: st(f[2]), matched: st(f[3]), current: st(f[4]), mark: st(f[5]), position: st(f[6]) };
        for p in self.panes.values_mut() {
            if let Some(c) = p.copy.as_mut() {
                c.mode.opts = self.copy_opts.clone();
            }
        }
        self.changed = true;
        self.moved = true;
        self.rebuild_decor();
    }

    fn refresh_status(&mut self) {
        self.send("display-message -p '#{T:status-format[0]}'", Req::Status);
    }

    fn reparse(&mut self, w: u32) {
        let titles = self.titles;
        if let Some(win) = self.windows.get_mut(&w) {
            win.layout = layout::parse(&win.raw, titles);
        }
    }

    // Make, resize or drop pane terminals to match the windows' layouts.
    fn sync_panes(&mut self) {
        let mut alive = HashSet::new();
        let mut todo: Vec<(u32, Rect)> = Vec::new();
        for win in self.windows.values() {
            for &(id, r) in win.layout.iter().flat_map(|l| l.panes.iter()) {
                alive.insert(id);
                todo.push((id, r));
            }
        }
        self.panes.retain(|id, _| alive.contains(id));
        for (id, r) in todo {
            let size = (r.w.max(1), r.h.max(1));
            match self.panes.get_mut(&id) {
                Some(p) if p.size == size => {}
                Some(p) => {
                    p.size = size;
                    p.term.resize(size.0, size.1, self.cell.0, self.cell.1);
                    // tmux and the terminal may rewrap differently: take
                    // tmux's screen.
                    self.seed(id);
                }
                None => {
                    let pane = self.new_pane(size);
                    self.panes.insert(id, pane);
                    self.seed(id);
                }
            }
        }
        // The titles now, not at the subscription's next check (up to a
        // second): a new pane has none, a pane moved between windows is
        // made anew (tmux sends a subscription only when its value
        // changes), and pane numbers in them change with the layout.
        self.request_titles();
        self.changed = true;
    }

    fn new_pane(&self, size: (u16, u16)) -> Pane {
        let h = self.hwnd;
        let held: Rc<StdCell<Option<Instant>>> = Rc::new(StdCell::new(None));
        let (held_cb, on_hold) = (held.clone(), self.on_hold.clone());
        let osc_copy = self.osc_copy.clone();
        let title_set = self.title_set.clone();
        let mut term = Terminal::new(
            size.0,
            size.1,
            ghostty::Effects {
                // tmux is the pane's terminal and answers its queries
                // (OSC 52 reads too, with set-clipboard on).
                reply: Box::new(|_| {}),
                // A program's OSC 52 copy: tmux passes it to a control
                // client whatever set-clipboard says, but a normal client
                // only gets it with set-clipboard on.
                clipboard_write: Box::new(move |text: &str| {
                    if osc_copy.get() {
                        clipboard_set(h, text);
                    }
                }),
                clipboard_read: Box::new(|| None),
                render_hold: Box::new(move |on: bool| {
                    held_cb.set(on.then(Instant::now));
                    on_hold(on);
                }),
                title_changed: Box::new(move || title_set.set(true)),
            },
        );
        term.resize(size.0, size.1, self.cell.0, self.cell.1);
        Pane {
            term,
            rs: RenderState::new(),
            size,
            seeding: 0,
            seed: Seed::default(),
            held,
            title: String::new(),
            gesture: ghostty::SelectionGesture::new(),
            history: false,
            scroll_wanted: 0,
            last_search: None,
            copy: None,
        }
    }

    // Ask for a pane's screen (and the normal screen behind an alternate
    // one) with its cursor and modes, in one go: no output in between.
    fn seed(&mut self, id: u32) {
        self.seed_with(id, false);
    }

    // A seed, and with `history` all of tmux's history (for copy mode, as
    // tmux's reaches all of it: 100,000 lines of 195 columns came in ~155 ms
    // and take ~160 MB here; 10,000 ~40 ms and ~16 MB). Until then a pane's
    // terminal keeps no scrollback: it would go unused, and costs memory
    // and ~25% more parsing time in a flood. Wrapped lines come joined:
    // the terminal wraps them again.
    fn seed_with(&mut self, id: u32, history: bool) {
        let Some(p) = self.panes.get_mut(&id) else { return };
        p.seeding += 1;
        let mut line = String::new();
        if history {
            line.push_str(&format!("capture-pane -p -e -J -S - -E -1 -t %{id} ; "));
            self.reqs.push_back(Req::SeedHistory(id));
        }
        line.push_str(&format!(
            "capture-pane -p -e -N -a -q -t %{id} ; capture-pane -p -e -N -t %{id} ; display-message -p -t %{id} '#{{alternate_on}} #{{cursor_x}} #{{cursor_y}} #{{cursor_flag}} #{{pane_width}} #{{pane_height}} #{{history_limit}} #{{pane_private_modes}}'\n"
        ));
        self.out.extend_from_slice(line.as_bytes());
        self.reqs.extend([Req::SeedAlt(id), Req::SeedScreen(id), Req::SeedState(id)]);
    }

    // The size tmux lays the window out in: the window less the status line
    // (a control client has none of its own).
    fn send_size(&mut self) {
        self.send(&format!("refresh-client -C {}x{}", self.cols, self.pane_rows()), Req::Ignore);
    }

    /// Rows for panes.
    fn pane_rows(&self) -> u16 {
        self.rows.saturating_sub(self.status_on as u16).max(1)
    }

    /// The window row of the panes' first row.
    fn top(&self) -> u16 {
        (self.status_on && self.status_top) as u16
    }

    /// Where the view of a layout bigger than the window starts: centred
    /// on the active pane's cursor, kept inside the layout, as tmux pans a
    /// normal client smaller than the window (tty_window_offset1). tmux
    /// sizes a window for the client used last (window-size latest), so
    /// another, smaller app window on the session shows part of it.
    fn view_offset(&self) -> (u16, u16) {
        let Some((l, active)) = self.current_layout() else { return (0, 0) };
        let (cx, cy) = active
            .and_then(|a| {
                let r = l.panes.iter().find(|(id, _)| *id == a)?.1;
                let (x, y) = self.panes.get(&a).map_or((0, 0), |p| p.term.cursor());
                Some((r.x + x, r.y + y))
            })
            .unwrap_or((0, 0));
        let off = |c: u16, size: u16, view: u16| {
            if size <= view || c < view / 2 {
                0
            } else if c > size - view / 2 {
                size - view
            } else {
                c - view / 2
            }
        };
        (off(cx, l.w, self.cols), off(cy, l.h, self.pane_rows()))
    }

    /// Where a pane at `r` in the layout is in the window, if in view.
    fn place(&self, r: Rect) -> Option<Place> {
        place(r, self.offset, self.top(), self.cols, self.pane_rows())
    }

    /// The row messages and prompts show in: the status line's, or the last.
    fn status_row(&self) -> usize {
        if self.status_on && self.status_top { 0 } else { (self.rows as usize).saturating_sub(1) }
    }

    fn current_layout(&self) -> Option<(&Layout, Option<u32>)> {
        let w = self.windows.get(&self.current?)?;
        Some((w.layout.as_ref()?, w.active))
    }

    // Borders, pane titles and the status line, as tmux draws them for a
    // normal client; rows that changed are marked.
    fn rebuild_decor(&mut self) {
        let (cols, rows) = (self.cols as usize, self.rows as usize);
        let mut d: Vec<Option<DecorCell>> = vec![None; cols * rows];
        let pal = self.palette;
        let cell = |c: &style::Cell| -> DecorCell {
            let (mut fg, mut bg) = (resolve(c.style.fg, &pal, 0xffffff), resolve(c.style.bg, &pal, 0));
            if c.style.reverse {
                std::mem::swap(&mut fg, &mut bg);
            }
            if c.style.dim {
                fg = ((fg & 0xfefefe) >> 1) + ((bg & 0xfefefe) >> 1);
            }
            let ch = c.ch.map_or(0, |ch| ch as u32);
            DecorCell { ch, fg, bg, bold: c.style.bold, underline: c.style.underline, wide: c.ch.is_some_and(|ch| style::char_width(ch) == 2) }
        };
        let (top, pane_rows) = (self.top() as usize, self.pane_rows() as usize);
        let mut title_spans = Vec::new();
        // Borders: every cell of the window no pane covers.
        if let Some((l, active)) = self.current_layout() {
            let (lw, lh) = (l.w as usize, l.h as usize);
            let inside = |x: usize, y: usize| l.panes.iter().any(|(_, r)| x >= r.x as usize && x < (r.x + r.w) as usize && y >= r.y as usize && y < (r.y + r.h) as usize);
            let border = |x: isize, y: isize| -> bool {
                // Off the right or bottom edge counts as a border (tmux's
                // screen_redraw_type_of_cell), so lines run to the edges.
                if x < 0 || y < 0 {
                    return false;
                }
                let (x, y) = (x as usize, y as usize);
                if x >= lw || y >= lh {
                    return true;
                }
                !inside(x, y)
            };
            let active_rect = active.and_then(|a| l.panes.iter().find(|(id, _)| *id == a)).map(|(_, r)| *r);
            let on_active = |x: usize, y: usize| {
                active_rect.is_some_and(|r| {
                    let (x, y) = (x as isize, y as isize);
                    let (x0, y0, x1, y1) = (r.x as isize - 1, r.y as isize - 1, (r.x + r.w) as isize, (r.y + r.h) as isize);
                    x >= x0 && x <= x1 && y >= y0 && y <= y1
                })
            };
            let (ox, oy) = (self.offset.0 as usize, self.offset.1 as usize);
            for y in oy..lh.min(oy + pane_rows) {
                for x in ox..lw.min(ox + cols) {
                    if inside(x, y) {
                        continue;
                    }
                    let (xi, yi) = (x as isize, y as isize);
                    let mut m = 0;
                    if x == 0 || border(xi - 1, yi) {
                        m |= 8;
                    }
                    if border(xi + 1, yi) {
                        m |= 4;
                    }
                    // The window's top edge counts as a border, except
                    // above top titles; with bottom titles the last row
                    // has nothing below (as tmux 3.8 draws them).
                    if (y == 0 && self.titles != Titles::Top) || (y > 0 && border(xi, yi - 1)) {
                        m |= 2;
                    }
                    if !(self.titles == Titles::Bottom && y + 1 == lh) && border(xi, yi + 1) {
                        m |= 1;
                    }
                    let ch = match m {
                        15 => '┼',
                        14 => '┴',
                        13 => '┬',
                        12 => '─',
                        11 => '┤',
                        10 => '┘',
                        9 => '┐',
                        7 => '├',
                        6 => '└',
                        5 => '┌',
                        3 => '│',
                        _ => ' ',
                    };
                    let st = if on_active(x, y) { self.styles.border_active } else { self.styles.border };
                    d[(y - oy + top) * cols + x - ox] = Some(cell(&style::Cell { ch: Some(ch), style: st }));
                }
            }
            // Pane titles on the border above (or below) each pane, from
            // its third column, in its border style (tmux's pane status).
            if self.titles != Titles::Off {
                for (id, r) in &l.panes {
                    let (x, w) = (r.x as usize, r.w as usize);
                    let row = match self.titles {
                        Titles::Top => (r.y as usize).checked_sub(1),
                        _ => Some((r.y + r.h) as usize),
                    };
                    let Some(row) = row.filter(|&y| y >= oy && y < lh.min(oy + pane_rows)) else { continue };
                    if w < 4 {
                        continue;
                    }
                    let y = row - oy + top;
                    let st = if Some(*id) == active { self.styles.border_active } else { self.styles.border };
                    let title = self.panes.get(id).map_or("", |p| p.title.as_str());
                    let cells = style::draw(title, st, w - 4);
                    if let Some(n) = cells.iter().rposition(|c| c.is_some()) {
                        let a = (x + 2).saturating_sub(ox);
                        let b = (x + 2 + n).checked_sub(ox).map(|b| b.min(cols.saturating_sub(1)));
                        if let Some(b) = b.filter(|&b| b >= a && a < cols) {
                            title_spans.push((*id, y as u16, a as u16, b as u16));
                        }
                    }
                    for (i, c) in cells.iter().enumerate() {
                        let Some(cx) = (x + 2 + i).checked_sub(ox) else { continue };
                        if cx >= cols {
                            break;
                        }
                        let at = y * cols + cx;
                        match (c, d[at]) {
                            (Some(c), _) => d[at] = Some(cell(c)),
                            // Border characters under the title get its style.
                            (None, Some(b)) => d[at] = Some(cell(&style::Cell { ch: char::from_u32(b.ch), style: st })),
                            _ => {}
                        }
                    }
                }
            }
        }
        // Copy-mode panes' positions, at their top right (none for a pane
        // panned off its top: its first row is out of view).
        for (id, text) in &self.positions {
            let Some(p) = self.pane_rect(*id) else { continue };
            let r = p.view;
            let n = text.chars().count();
            if p.y != r.y as i32 || (p.w as usize) < n || (r.y as usize) >= rows {
                continue;
            }
            let x0 = p.x + p.w as i32 - n as i32;
            for (i, ch) in text.chars().enumerate() {
                let x = x0 + i as i32;
                if x >= r.x as i32 && x < (r.x + r.w) as i32 {
                    d[r.y as usize * cols + x as usize] = Some(cell(&style::Cell { ch: Some(ch), style: self.copy_styles.position }));
                }
            }
        }
        // The status line, or a prompt or message (over the last row when
        // the status line is off, as tmux shows them).
        self.prompt_cursor = None;
        let y = self.status_row();
        // A pane's prompt (-P), over its last row (first, status on top).
        let pane_prompt = self.prompt.as_ref().and_then(|p| Some((p, self.pane_rect(p.pane?)?)));
        if let Some((p, place)) = pane_prompt {
            let r = place.view;
            let py = if self.status_on && self.status_top { place.y } else { place.y + place.h as i32 - 1 };
            if py >= r.y as i32 && py < (r.y + r.h) as i32 && (py as usize) < rows {
                let text = format!("{}{}", p.label, p.input).replace('#', "##");
                let w: usize = p.label.chars().chain(p.input.chars()).map(style::char_width).sum();
                let line = style::draw(&text, self.styles.message, place.w as usize);
                let blank = style::Cell { ch: Some(' '), style: self.styles.message };
                for i in 0..place.w as usize {
                    let x = place.x + i as i32;
                    if x >= r.x as i32 && x < (r.x + r.w) as i32 {
                        d[py as usize * cols + x as usize] = Some(cell(line[i].as_ref().unwrap_or(&blank)));
                    }
                }
                let cx = (place.x + w.min(place.w.saturating_sub(1) as usize) as i32).clamp(r.x as i32, (r.x + r.w).saturating_sub(1) as i32);
                self.prompt_cursor = Some((cx as u16, py as u16));
            }
        }
        let status_prompt = self.prompt.as_ref().filter(|p| p.pane.is_none());
        self.tabs.clear();
        if rows > 0 && (self.status_on || status_prompt.is_some() || self.message.is_some()) {
            let (line, base) = if let Some(p) = status_prompt {
                let text = format!("{}{}", p.label, p.input).replace('#', "##");
                let w: usize = p.label.chars().chain(p.input.chars()).map(style::char_width).sum();
                self.prompt_cursor = Some((w.min(cols.saturating_sub(1)) as u16, y as u16));
                (style::draw(&text, self.styles.message, cols), self.styles.message)
            } else if let Some(m) = &self.message {
                (style::draw(&m.replace('#', "##"), self.styles.message, cols), self.styles.message)
            } else {
                let (line, tabs) = style::draw_ranges(&self.status, self.styles.status, cols);
                self.tabs = tabs;
                (line, self.styles.status)
            };
            let blank = style::Cell { ch: Some(' '), style: base };
            let tint = self.drop_tabs();
            for x in 0..cols {
                let mut c = cell(line[x].as_ref().unwrap_or(&blank));
                if tint.is_some_and(|t| self.tabs.get(x).copied().flatten() == t) {
                    c.bg = drag::tinted(c.bg);
                }
                d[y * cols + x] = Some(c);
            }
        }
        self.title_spans = title_spans;
        if self.decor_dirty.len() != rows || self.decor.len() != d.len() {
            self.decor_dirty = vec![true; rows];
        } else {
            for y in 0..rows {
                if self.decor[y * cols..(y + 1) * cols] != d[y * cols..(y + 1) * cols] {
                    self.decor_dirty[y] = true;
                }
            }
        }
        self.decor = d;
        self.changed = true;
    }

    // Loaded history (~5.5 MB per 10,000 lines of a 64-column pane) is
    // kept only for the panes shown: a pane whose window goes out of view
    // drops it, and loads it again (~30 ms in tmux) if scrolled back later.
    fn drop_hidden_history(&mut self) {
        let shown = self.shown();
        for (id, p) in self.panes.iter_mut() {
            if p.history && p.seeding == 0 && p.copy.is_none() && !shown.contains(id) {
                p.term.scroll_to_bottom();
                p.term.set_scrollback(0);
                p.history = false;
                p.scroll_wanted = 0;
            }
        }
        self.update_positions();
    }

    /// Back to the bottom (typing into the active pane).
    fn scroll_to_bottom(&mut self) {
        let Some(id) = self.active_pane() else { return };
        if let Some(p) = self.panes.get_mut(&id) {
            p.scroll_wanted = 0;
            if p.copy.is_none() && p.term.scrolled().0 > 0 {
                p.term.scroll_to_bottom();
                self.changed = true;
                self.update_positions();
            }
        }
    }

    // Each copy-mode pane's position: drawn at its top right, as tmux's
    // copy mode shows it.
    fn update_positions(&mut self) {
        let rects: Vec<u32> = self.current_layout().map_or(Vec::new(), |(l, _)| l.panes.iter().map(|(id, _)| *id).collect());
        let mut positions: Vec<(u32, String)> = Vec::new();
        for id in rects {
            if let Some(p) = self.panes.get(&id) {
                if let Some(c) = p.copy.as_ref() {
                    if let Some(text) = c.mode.position(&TermGrid::new(&p.term, &c.cache)) {
                        positions.push((id, text));
                    }
                }
            }
        }
        if positions != self.positions {
            self.positions = positions;
            self.rebuild_decor();
        }
    }

    /// A key typed, by its tmux name ("a", "C-a", "M-Enter", "F1").
    fn key_name(&mut self, name: &str) {
        if self.message.take().is_some() {
            self.rebuild_decor();
        }
        if self.prompt.is_some() {
            self.prompt_key(name);
            return;
        }
        let copy = self.active_pane().filter(|id| self.panes.get(id).is_some_and(|p| p.copy.is_some()));
        if copy.is_none() {
            self.scroll_to_bottom();
        }
        let table = std::mem::replace(&mut self.table, "root".into());
        // A pane in copy mode takes keys by copy mode's table (as tmux puts
        // its client in the pane mode's table), the prefix aside; keys it
        // doesn't bind do nothing.
        if let (Some(id), "root") = (copy, table.as_str()) {
            if name == self.styles.prefix || name == self.styles.prefix2 {
                self.table = "prefix".into();
                self.send(&format!("send-keys -K {}", quote(name)), Req::Ignore);
                return;
            }
            let t = if self.copy_opts.vi { "copy-mode-vi" } else { "copy-mode" };
            if let Some(cmd) = self.bindings.get(&(t.to_string(), name.to_string())).cloned() {
                self.run_commands(&cmd, Some(id));
            }
            return;
        }
        let binding = self.bindings.get(&(table.clone(), name.to_string())).cloned();
        let is_prefix = name == self.styles.prefix || name == self.styles.prefix2;
        if table == "root" && binding.is_none() && is_prefix {
            self.table = "prefix".into();
        }
        // tmux 3.8 drops a special key (an arrow, PageUp, F5) sent with
        // send-keys -K: it looks the key up for the pane with -K's flag
        // still on it (fixed after 3.8). With no binding tmux would only
        // pass it to the pane, so it goes there without -K.
        let unbound = table == "root" && binding.is_none() && !is_prefix && !self.bindings.contains_key(&("root".to_string(), "Any".to_string()));
        if unbound && is_special_key(name) {
            if let Some(id) = self.active_pane() {
                self.send(&format!("send-keys -t %{id} {}", quote(name)), Req::Ignore);
                return;
            }
        }
        if let Some(cmd) = binding {
            let (word, rest) = cmd.split_once(' ').unwrap_or((cmd.as_str(), ""));
            let leave_table = |c: &mut Client| {
                if table != "root" {
                    c.send("switch-client -T root", Req::Ignore);
                }
            };
            match word {
                "command-prompt" => {
                    leave_table(self);
                    self.open_command_prompt(&tokens(rest), None);
                    return;
                }
                "copy-mode" => {
                    leave_table(self);
                    if let Some(id) = self.active_pane() {
                        self.copy_mode_command(id, &tokens(rest));
                    }
                    return;
                }
                "confirm-before" => {
                    leave_table(self);
                    self.open_confirm(rest);
                    return;
                }
                "choose-tree" | "choose-window" | "choose-session" | "choose-client" | "choose-buffer" | "display-menu" | "display-popup" | "display-panes" | "customize-mode"
                | "clock-mode" | "find-window" => {
                    leave_table(self);
                    self.message = Some(format!("{word}: not shown in control mode yet"));
                    self.rebuild_decor();
                    return;
                }
                "switch-client" => {
                    let words = tokens(rest);
                    if let Some(i) = words.iter().position(|w| w == "-T") {
                        if let Some(t) = words.get(i + 1) {
                            self.table = t.clone();
                        }
                    }
                }
                _ => {}
            }
        }
        self.send(&format!("send-keys -K {}", quote(name)), Req::Ignore);
    }

    // command-prompt's arguments; from copy mode (`copy`: its pane), the
    // commands it runs run there.
    fn open_command_prompt(&mut self, words: &[String], copy: Option<u32>) {
        let (mut label, mut input, mut template) = (None, None, None);
        let mut flags = String::new();
        let mut i = 0;
        while i < words.len() {
            match words[i].as_str() {
                "-I" => {
                    input = words.get(i + 1).cloned();
                    i += 1;
                }
                "-p" => {
                    label = words.get(i + 1).cloned();
                    i += 1;
                }
                "-t" | "-T" => i += 1,
                w if w.starts_with('-') && w.len() > 1 && template.is_none() => flags.push_str(&w[1..]),
                w => template = Some(w.to_string()),
            }
            i += 1;
        }
        let copy = copy.map(|pane| {
            let t = template.as_deref().unwrap_or("");
            let search = if t.contains("search-forward") {
                Some(true)
            } else if t.contains("search-backward") {
                Some(false)
            } else {
                None
            };
            CopyPrompt { pane, numeric: flags.contains('N'), single: flags.contains('1'), search }
        });
        let first = |s: String| s.split(',').next().unwrap_or("").to_string();
        let label = label.map(first).unwrap_or_else(|| match &template {
            Some(t) => format!("({}) ", t.split_whitespace().next().unwrap_or("")),
            None => ":".into(),
        });
        let input = input.map(first).unwrap_or_default();
        let pane = flags.contains('P').then(|| copy.map(|c| c.pane).or(self.active_pane())).flatten();
        self.open_prompt(label, input, PromptKind::Command { template, copy });
        if let Some(p) = self.prompt.as_mut() {
            p.pane = pane;
            self.rebuild_decor();
        }
    }

    fn open_confirm(&mut self, args: &str) {
        let words = tokens(args);
        let (mut label, mut key, mut command) = (None, "y".to_string(), None);
        let mut i = 0;
        while i < words.len() {
            match words[i].as_str() {
                "-p" => {
                    label = words.get(i + 1).cloned();
                    i += 1;
                }
                "-c" => {
                    key = words.get(i + 1).cloned().unwrap_or(key);
                    i += 1;
                }
                "-t" => i += 1,
                w if w.starts_with('-') && w.len() > 1 && command.is_none() => {}
                w => command = Some(w.to_string()),
            }
            i += 1;
        }
        let Some(command) = command else { return };
        let label = label.unwrap_or_else(|| format!("Confirm '{command}'? ({key}/n) "));
        self.open_prompt(label, String::new(), PromptKind::Confirm { command, key });
    }

    fn open_prompt(&mut self, label: String, input: String, kind: PromptKind) {
        // Formats in them (#W, #P) are expanded by tmux.
        if label.contains('#') {
            self.send(&format!("display-message -p {}", quote(&label)), Req::PromptLabel);
        }
        if input.contains('#') {
            self.send(&format!("display-message -p {}", quote(&input)), Req::PromptInput);
        }
        self.prompt = Some(Prompt { label, input, kind, pane: None });
        self.rebuild_decor();
    }

    fn prompt_key(&mut self, name: &str) {
        let Some(p) = self.prompt.as_mut() else { return };
        if let PromptKind::Command { copy: Some(cp), template } = &p.kind {
            let (cp, template) = (*cp, template.clone().unwrap_or_default());
            // -1: the next key is the answer.
            if cp.single {
                self.prompt = None;
                let ch = match name {
                    "Space" => Some(" ".to_string()),
                    n if n.chars().count() == 1 => Some(n.to_string()),
                    _ => None,
                };
                if let Some(ch) = ch.filter(|_| !matches!(name, "Escape" | "C-c" | "C-g")) {
                    self.run_template(&template, &ch, Some(cp.pane));
                }
                self.rebuild_decor();
                return;
            }
            // -N: digits; any other key ends it (the count is set) and then
            // goes on as a key.
            if cp.numeric && !(name.len() == 1 && name.as_bytes()[0].is_ascii_digit()) {
                let input = self.prompt.take().map(|p| p.input).unwrap_or_default();
                self.run_template(&template, &input, Some(cp.pane));
                self.rebuild_decor();
                self.key_name(name);
                return;
            }
        }
        if let PromptKind::Confirm { command, key } = &p.kind {
            let yes = name == key;
            let command = command.clone();
            self.prompt = None;
            if yes {
                self.send(&command, Req::User);
            }
            self.rebuild_decor();
            return;
        }
        let search = match &p.kind {
            PromptKind::Command { copy: Some(CopyPrompt { pane, search: Some(down), .. }), .. } => Some((*pane, *down)),
            _ => None,
        };
        match name {
            "Enter" => {
                let p = self.prompt.take().unwrap();
                if let PromptKind::Command { template, copy } = p.kind {
                    if let Some((pane, _)) = search {
                        self.with_copy(pane, |m, _| m.end_preview());
                    }
                    match template {
                        Some(t) => self.run_template(&t, &p.input, copy.map(|c| c.pane)),
                        None if !p.input.trim().is_empty() => self.send(&p.input, Req::User),
                        None => {}
                    }
                }
                if let Some((pane, _)) = search {
                    self.copy_changed(pane);
                }
            }
            "Escape" | "C-c" | "C-g" => {
                self.prompt = None;
                if let Some((pane, down)) = search {
                    self.with_copy(pane, |m, g| m.search_preview(g, down, None));
                    self.copy_changed(pane);
                }
            }
            "BSpace" | "C-h" => {
                p.input.pop();
            }
            "C-u" => p.input.clear(),
            "Space" => p.input.push(' '),
            n if n.chars().count() == 1 => p.input.push_str(n),
            _ => {}
        }
        // A search shows where it would go as it's typed.
        if let (Some((pane, down)), Some(p)) = (search, self.prompt.as_ref()) {
            let text = p.input.clone();
            self.with_copy(pane, |m, g| m.search_preview(g, down, Some(&text)));
            self.copy_changed(pane);
        }
        self.rebuild_decor();
    }

    // A prompt's command with its input put in: from copy mode, its words
    // are filled in one by one (no quoting needed) and run there.
    fn run_template(&mut self, template: &str, input: &str, copy: Option<u32>) {
        let fill = |s: &str| s.replace("%%%", input).replace("%%", input).replace("%1", input);
        if copy.is_some() {
            let words: Vec<String> = tokens(template).iter().map(|w| fill(w)).collect();
            for c in words.split(|w| w == ";") {
                if !c.is_empty() {
                    self.run_command(c, copy);
                }
            }
        } else {
            let line = fill(template);
            if !line.trim().is_empty() {
                self.send(&line, Req::User);
            }
        }
    }

    /// Run a key binding's commands for a pane in copy mode: copy mode's
    /// own (send-keys -X, command-prompt, copy-mode) here, the rest in tmux.
    fn run_commands(&mut self, cmd: &str, copy: Option<u32>) {
        let words = tokens(cmd);
        for c in words.split(|w| w == ";") {
            if !c.is_empty() {
                self.run_command(c, copy);
            }
        }
    }

    fn run_command(&mut self, w: &[String], copy: Option<u32>) {
        let in_copy = copy.filter(|id| self.panes.get(id).is_some_and(|p| p.copy.is_some()));
        match w[0].as_str() {
            "send-keys" | "send" => {
                let (mut x, mut f, mut n) = (false, false, None);
                let mut i = 1;
                while i < w.len() && w[i].starts_with('-') && w[i].len() > 1 && w[i] != "--" {
                    let fl = &w[i][1..];
                    for (j, ch) in fl.char_indices() {
                        match ch {
                            'X' => x = true,
                            'F' => f = true,
                            'N' | 't' | 'c' => {
                                let v = if j + 1 < fl.len() {
                                    fl[j + 1..].to_string()
                                } else {
                                    i += 1;
                                    w.get(i).cloned().unwrap_or_default()
                                };
                                if ch == 'N' {
                                    n = v.parse::<u32>().ok();
                                }
                                break;
                            }
                            _ => {}
                        }
                    }
                    i += 1;
                }
                if w.get(i).is_some_and(|a| a == "--") {
                    i += 1;
                }
                let args = &w[i.min(w.len())..];
                if let Some(id) = in_copy {
                    if x {
                        if let Some((cmd, rest)) = args.split_first() {
                            self.copy_command(id, cmd, rest, f, n);
                        }
                        return;
                    }
                    if args.is_empty() {
                        // send-keys -N: the count for the next command.
                        if let Some(n) = n {
                            self.with_copy(id, |m, _| m.prefix = n.max(1));
                        }
                        return;
                    }
                }
                if x {
                    return; // not in a mode: tmux would refuse it
                }
                self.send(&join_words(w), Req::User);
            }
            "command-prompt" => self.open_command_prompt(&w[1..], in_copy),
            "copy-mode" => {
                if let Some(id) = copy.or(self.active_pane()) {
                    self.copy_mode_command(id, &w[1..]);
                }
            }
            _ => self.send(&join_words(w), Req::User),
        }
    }

    // copy-mode [-deHMqu]: enter (or with -q leave) copy mode.
    fn copy_mode_command(&mut self, id: u32, args: &[String]) {
        let flags: String = args.iter().filter(|a| a.starts_with('-')).flat_map(|a| a[1..].chars()).collect();
        if flags.contains('q') {
            self.exit_copy(id);
            return;
        }
        self.enter_copy(id, &flags);
    }

    /// Put a pane in copy mode (as copy-mode with `flags`: e leaves at the
    /// bottom, u pages up, d down, H hides the position). Its history is
    /// loaded if it isn't yet.
    fn enter_copy(&mut self, id: u32, flags: &str) {
        let opts = self.copy_opts.clone();
        let Some(p) = self.panes.get_mut(&id) else { return };
        let mut load = false;
        if p.copy.is_none() {
            p.scroll_wanted = 0;
            p.term.scroll_to_bottom();
            let (cx, cy) = p.term.cursor();
            let cache = RefCell::new(HashMap::new());
            let g = TermGrid::new(&p.term, &cache);
            let hsize = copymode::Grid::hsize(&g);
            let mut mode = CopyMode::new(&g, opts, cx as u32, cy as u32);
            if let Some(s) = p.last_search.clone() {
                mode.set_search_string(s);
            }
            mode.scroll_exit = flags.contains('e');
            mode.hide_position = flags.contains('H');
            load = !p.history && p.seeding == 0 && !p.term.alt_screen();
            p.copy = Some(Box::new(Copy { mode, cache, pending: Vec::new(), overflow: false, hsize, deadline: None, drag_at: None, loading: load, queue: Vec::new() }));
        }
        if load {
            self.seed_with(id, true);
        }
        for (f, cmd) in [('u', "page-up"), ('d', "page-down")] {
            if flags.contains(f) {
                self.copy_scroll(id, cmd, 1);
            }
        }
        self.copy_changed(id);
    }

    // A scroll in copy mode, or once the history is in if it's loading.
    fn copy_scroll(&mut self, id: u32, cmd: &'static str, n: u32) {
        if let Some(c) = self.panes.get_mut(&id).and_then(|p| p.copy.as_mut()) {
            if c.loading {
                c.queue.push((cmd, n));
                return;
            }
        }
        self.copy_command(id, cmd, &[], false, Some(n));
    }

    /// Leave copy mode: the pane shows what came meanwhile.
    fn exit_copy(&mut self, id: u32) {
        let Some(p) = self.panes.get_mut(&id) else { return };
        let Some(c) = p.copy.take() else { return };
        if let Some(s) = c.mode.search_string() {
            p.last_search = Some(s.to_string());
        }
        p.term.scroll_to_bottom();
        if c.overflow {
            let history = p.history;
            self.seed_with(id, history);
        } else if !c.pending.is_empty() {
            p.term.write(&c.pending);
        }
        self.changed = true;
        self.update_positions();
    }

    // f with the pane's copy mode and its grid.
    fn with_copy<R>(&mut self, id: u32, f: impl FnOnce(&mut CopyMode, &TermGrid) -> R) -> Option<R> {
        let p = self.panes.get_mut(&id)?;
        let c = p.copy.as_mut()?;
        let Copy { mode, cache, .. } = &mut **c;
        let g = TermGrid::new(&p.term, cache);
        Some(f(mode, &g))
    }

    /// Run a copy-mode command (send-keys -X `name` `args`, with -F
    /// `format` and -N `count`) on a pane in copy mode.
    fn copy_command(&mut self, id: u32, name: &str, args: &[String], format: bool, count: Option<u32>) {
        // tmux parses a command's arguments: -- ends its (no) flags, as in
        // the default search bindings' search-forward -- "%%".
        let args = match args.split_first() {
            Some((first, rest)) if first == "--" => rest,
            _ => args,
        };
        let out = self.with_copy(id, |m, g| {
            if let Some(n) = count {
                m.prefix = n.max(1);
            }
            let args: Vec<String> = if format { args.iter().map(|a| m.expand(g, a)).collect() } else { args.to_vec() };
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            m.command(g, name, &refs)
        });
        let Some(out) = out else { return };
        if let Some(text) = out.copy.as_deref() {
            self.copy_out(text, out.append);
        }
        if out.refresh {
            self.copy_refresh(id);
        }
        if out.cancel {
            self.exit_copy(id);
        } else {
            self.copy_changed(id);
        }
    }

    // Copy mode moved or changed: show it.
    fn copy_changed(&mut self, id: u32) {
        if let Some(p) = self.panes.get_mut(&id) {
            if let Some(c) = p.copy.as_ref() {
                p.term.set_scrolled(c.mode.oy as u64);
            }
        }
        self.changed = true;
        self.update_positions();
    }

    /// Copied text: to the clipboard and a new tmux buffer (or the newest
    /// one, appended), as tmux's copy commands with set-clipboard.
    fn copy_out(&mut self, text: &str, append: bool) {
        if text.is_empty() {
            return;
        }
        clipboard_set(self.hwnd, text);
        self.new_buffer(text, append);
    }

    // The text in a new tmux buffer (or appended to the newest).
    fn new_buffer(&mut self, text: &str, append: bool) {
        let chars: Vec<char> = text.chars().collect();
        for (i, chunk) in chars.chunks(4096).enumerate() {
            let s: String = chunk.iter().collect();
            let a = if append || i > 0 { "-a " } else { "" };
            self.send(&format!("set-buffer {a}-- {}", quote_text(&s)), Req::Ignore);
        }
    }

    // refresh-now: what the pane printed since copy mode began comes in
    // below; the view stays on its text (or at the bottom, if there).
    fn copy_refresh(&mut self, id: u32) {
        let Some(p) = self.panes.get_mut(&id) else { return };
        let Some(c) = p.copy.as_mut() else { return };
        if c.overflow {
            let history = p.history;
            c.loading = true;
            self.seed_with(id, history);
            return;
        }
        let pending = std::mem::take(&mut c.pending);
        p.term.scroll_to_bottom();
        p.term.write(&pending);
        c.cache.borrow_mut().clear();
        let g = TermGrid::new(&p.term, &c.cache);
        let hsize = copymode::Grid::hsize(&g);
        c.mode.grew_below(&g, hsize as i64 - c.hsize as i64);
        c.hsize = hsize;
    }
}

// Words as a tmux command line.
fn join_words(w: &[String]) -> String {
    w.iter().map(|s| quote(s)).collect::<Vec<_>>().join(" ")
}

impl Panes for Client {
    fn feed(&mut self, data: &[u8]) {
        let mut lines = std::mem::take(&mut self.lines);
        lines.feed(data, |l| self.line(l));
        self.lines = lines;
    }

    /// A control client started (the connection is new or back): start over.
    fn started(&mut self) {
        self.lines.clear();
        self.block = None;
        self.reqs.clear();
        self.out.clear();
        self.panes.clear();
        self.windows.clear();
        self.current = None;
        self.prompt = None;
        self.message = None;
        self.styles_raw.clear();
        self.table = "root".into();
        self.session = None;
        self.changed = true;
        self.moved = true;
        self.send_size();
        // A pane that floods pauses instead of holding up the others (its
        // screen is captured again when it continues).
        self.send("refresh-client -f pause-after=1", Req::Ignore);
        self.sync();
    }

    /// The connection ended; it's tried again shortly.
    fn ended(&mut self, reason: &str) {
        self.message = Some(format!("{reason}, reconnecting..."));
        self.prompt = None;
        self.rebuild_decor();
    }

    /// Commands to send to tmux.
    fn take_out(&mut self) -> Vec<u8> {
        if !self.out.is_empty() {
            log(b"> ", &self.out);
        }
        std::mem::take(&mut self.out)
    }

    fn changed(&self) -> bool {
        self.changed
    }

    /// The window is now `cols` x `rows` cells (the status line included).
    fn resize(&mut self, cols: u16, rows: u16, cell: (u32, u32)) {
        self.cell = cell;
        if (cols, rows) == (self.cols, self.rows) {
            return;
        }
        self.cols = cols;
        self.rows = rows;
        self.send_size();
        self.refresh_status();
        self.moved = true;
        self.rebuild_decor();
    }

    /// What to draw: the current window's panes, the decoration.
    fn scene(&mut self) -> Scene<'_> {
        // Scroll positions move with output (and switching windows).
        self.update_positions();
        // A layout bigger than the window follows the cursor.
        let offset = self.view_offset();
        if offset != self.offset {
            self.offset = offset;
            self.moved = true;
            self.rebuild_decor();
        }
        let (window, window_active) = (self.styles.window, self.styles.window_active);
        let resolve_bg = |s: &Style| match s.bg {
            Color::Default => None,
            c => Some(resolve(c, &self.palette, 0)),
        };
        let resolve_fg = |s: &Style| match s.fg {
            Color::Default => None,
            c => Some(resolve(c, &self.palette, 0xffffff)),
        };
        let (bg_in, bg_act, fg_in, fg_act) = (resolve_bg(&window), resolve_bg(&window_active), resolve_fg(&window), resolve_fg(&window_active));
        let mut views = Vec::new();
        let (rects, active): (Vec<(u32, Rect)>, Option<u32>) = match self.current.and_then(|w| self.windows.get(&w)) {
            Some(Window { layout: Some(l), active, .. }) => (l.panes.clone(), *active),
            _ => (Vec::new(), None),
        };
        let (top, cols, pane_rows) = (self.top(), self.cols, self.pane_rows());
        let prompt = self.prompt_cursor.is_some();
        // Where a dragged pane would go, tinted.
        let previews: Vec<(u32, (std::ops::Range<u16>, u16, u16))> = rects.iter().filter_map(|(id, _)| Some((*id, self.drop_preview(*id, self.panes.get(id)?.size)?))).collect();
        let mut panes: Vec<(&u32, &mut Pane)> = self.panes.iter_mut().filter(|(id, _)| rects.iter().any(|(r, _)| r == *id)).collect();
        panes.sort_by_key(|(id, _)| rects.iter().position(|(r, _)| r == *id));
        let hover = self.hover;
        let mut copy_cursor = None;
        let cs = self.copy_styles.clone();
        let pal = self.palette;
        let color = |c: Color| match c {
            Color::Default => None,
            c => Some(resolve(c, &pal, 0)),
        };
        for (id, p) in panes {
            let r = rects.iter().find(|(i, _)| i == id).unwrap().1;
            let Some(pl) = place(r, offset, top, cols, pane_rows) else { continue };
            let (sx, sy) = pl.first();
            let is_active = active == Some(*id);
            let hover = hover.filter(|h| h.0 == *id && h.1 >= sy && h.1 - sy < pl.view.h).map(|(_, row, a, b)| (pl.view.y + row - sy, a, b));
            let frozen = p.held.get().is_some_and(|t| t.elapsed() < HOLD_TIMEOUT);
            let mut marks = Vec::new();
            if let Some(c) = p.copy.as_ref() {
                let g = TermGrid::new(&p.term, &c.cache);
                for s in c.mode.spans(&g) {
                    let st = match s.kind {
                        copymode::SpanKind::Selection => &cs.selection,
                        copymode::SpanKind::Mark => &cs.mark,
                        copymode::SpanKind::CurrentMatch => &cs.current,
                        copymode::SpanKind::Match => &cs.matched,
                    };
                    let (mut fg, mut bg) = (color(st.fg), color(st.bg));
                    if st.reverse {
                        std::mem::swap(&mut fg, &mut bg);
                    }
                    marks.push(ghostty::Mark { row: s.row as u16, a: s.a as u16, b: s.b as u16, fg, bg, tint: None });
                }
                let (x, y) = (c.mode.cx.min(p.size.0.saturating_sub(1) as u32) as u16, c.mode.cy as u16);
                if is_active && !prompt && x >= sx && y >= sy && x - sx < pl.view.w && y - sy < pl.view.h {
                    copy_cursor = Some((pl.view.x + x - sx, pl.view.y + y - sy));
                }
            }
            if let Some((_, (rows, a, b))) = previews.iter().find(|(p, _)| p == id) {
                marks.extend(rows.clone().map(|row| ghostty::Mark { row, a: *a, b: *b, fg: None, bg: None, tint: Some(drag::TINT) }));
                marks.sort_by_key(|m| m.row);
            }
            let in_copy = p.copy.is_some();
            views.push(PaneView {
                term: &p.term,
                rs: &mut p.rs,
                x: pl.view.x,
                y: pl.view.y,
                w: pl.view.w,
                h: pl.view.h,
                sx,
                sy,
                fg: if is_active { fg_act } else { fg_in },
                bg: if is_active { bg_act } else { bg_in },
                cursor: is_active && !prompt && !in_copy,
                frozen,
                hover,
                marks,
            });
        }
        if std::mem::take(&mut self.moved) {
            self.decor_dirty.iter_mut().for_each(|d| *d = true);
        }
        self.changed = false;
        Scene { cols: self.cols, rows: self.rows, panes: views, decor: &self.decor, decor_dirty: &mut self.decor_dirty, cursor: self.prompt_cursor.or(copy_cursor), fill: Some(0) }
    }

    /// Where the window's cursor is (the active pane's), to tell an echo.
    fn cursor(&self) -> (u16, u16) {
        if let Some(c) = self.prompt_cursor {
            return c;
        }
        let Some(active) = self.active_pane() else { return (0, 0) };
        let Some(pl) = self.pane_rect(active) else { return (0, 0) };
        let (x, y) = self.panes.get(&active).map_or((0, 0), |p| p.term.cursor());
        ((pl.x + x as i32).max(0) as u16, (pl.y + y as i32).max(0) as u16)
    }

    /// The current window's pane at a window cell: its id and where it is.
    fn pane_at(&self, col: u16, row: u16) -> Option<(u32, Place)> {
        let (l, _) = self.current_layout()?;
        l.panes.iter().find_map(|(id, r)| {
            let p = self.place(*r)?;
            let v = p.view;
            (col >= v.x && col < v.x + v.w && row >= v.y && row < v.y + v.h).then_some((*id, p))
        })
    }

    fn chrome_cursor(&self, col: u16, row: u16) -> Option<ChromeCursor> {
        self.drag_cursor(col, row)
    }

    fn chrome_mouse(&mut self, ev: ChromeMouse, col: u16, row: u16) -> bool {
        self.drag_mouse(ev, col, row)
    }

    /// Where a pane of the current window is, if in view.
    fn pane_rect(&self, id: u32) -> Option<Place> {
        let (l, _) = self.current_layout()?;
        l.panes.iter().find(|(i, _)| *i == id).and_then(|(_, r)| self.place(*r))
    }

    fn shown(&self) -> Vec<u32> {
        self.current_layout().map_or(Vec::new(), |(l, _)| l.panes.iter().map(|(id, _)| *id).collect())
    }

    fn term(&self, id: u32) -> Option<&Terminal> {
        self.panes.get(&id).map(|p| &p.term)
    }

    fn pane(&mut self, id: u32) -> Option<(&mut Terminal, &mut ghostty::SelectionGesture)> {
        self.panes.get_mut(&id).map(|p| (&mut p.term, &mut p.gesture))
    }

    fn active_pane(&self) -> Option<u32> {
        self.current_layout().and_then(|(_, a)| a)
    }

    /// Make a pane the active one (a click in it).
    fn select(&mut self, id: u32) {
        if self.active_pane() != Some(id) {
            self.send(&format!("select-pane -t %{id}"), Req::Ignore);
        }
    }

    /// Bytes straight to a pane's program (mouse reports), past tmux's
    /// key bindings.
    fn send_bytes(&mut self, id: u32, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let hex: Vec<String> = bytes.iter().map(|b| format!("{b:02x}")).collect();
        self.send(&format!("send-keys -t %{id} -H {}", hex.join(" ")), Req::Ignore);
    }

    /// Up or Down by name: tmux encodes them for the pane (send-keys
    /// without -K: past the key bindings).
    fn arrows(&mut self, id: u32, up: bool, n: usize) {
        if n > 0 {
            let names = vec![if up { "Up" } else { "Down" }; n];
            self.send(&format!("send-keys -t %{id} {}", names.join(" ")), Req::Ignore);
        }
    }

    fn held_panes(&self) -> bool {
        self.panes.values().any(|p| p.held.get().is_some())
    }

    fn can_scroll(&self, id: u32) -> bool {
        self.panes.get(&id).is_some_and(|p| !p.term.alt_screen())
    }

    /// Scroll a pane through its history by `rows` (up is negative), in
    /// copy mode: scrolling back enters it (leaving again at the bottom, as
    /// copy-mode -e).
    fn scroll(&mut self, id: u32, rows: isize) {
        let Some(p) = self.panes.get(&id) else { return };
        if p.copy.is_none() {
            if rows >= 0 || p.term.alt_screen() {
                return;
            }
            self.enter_copy(id, "e");
        }
        let (cmd, n) = if rows < 0 { ("scroll-up", -rows) } else { ("scroll-down", rows) };
        self.copy_scroll(id, cmd, n as u32);
    }

    fn has_copy_mode(&self) -> bool {
        true
    }

    fn in_copy(&self, id: u32) -> bool {
        self.panes.get(&id).is_some_and(|p| p.copy.is_some())
    }

    /// The left button, as tmux's default bindings: a drag enters copy mode
    /// (copy-mode -M) and selects, copying on release; a double or triple
    /// click selects a word or line (entering with -H) and copies 0.3 s
    /// later; a single click does nothing.
    fn copy_mouse(&mut self, id: u32, ev: CopyMouse, col: u16, row: u16) {
        let (x, y) = (col as u32, row as u32);
        let in_copy = self.in_copy(id);
        let set = |s: &mut Self, f: &dyn Fn(&mut Copy)| {
            if let Some(c) = s.panes.get_mut(&id).and_then(|p| p.copy.as_mut()) {
                f(c);
            }
        };
        match ev {
            CopyMouse::Down => {}
            CopyMouse::Double | CopyMouse::Triple => {
                if !in_copy {
                    self.enter_copy(id, "H");
                }
                self.with_copy(id, |m, g| m.move_mouse(g, x, y));
                self.copy_command(id, if ev == CopyMouse::Double { "select-word" } else { "select-line" }, &[], false, None);
                let at = Instant::now() + Duration::from_millis(300);
                set(self, &|c| c.deadline = Some(at));
            }
            CopyMouse::DragStart => {
                if !in_copy {
                    self.enter_copy(id, "");
                }
                set(self, &|c| c.deadline = None);
                self.with_copy(id, |m, g| m.start_drag(g, x, y));
                self.copy_changed(id);
            }
            CopyMouse::Drag => {
                let scrolled = self.with_copy(id, |m, g| m.drag_update(g, x, y)).unwrap_or(false);
                let at = scrolled.then(|| Instant::now() + Duration::from_millis(50));
                set(self, &|c| c.drag_at = at);
                self.copy_changed(id);
            }
            CopyMouse::DragEnd => {
                self.with_copy(id, |m, _| m.drag_release());
                set(self, &|c| c.drag_at = None);
                self.copy_command(id, "copy-pipe-and-cancel", &[], false, None);
            }
        }
    }

    /// The wheel: in copy mode 5 rows a notch; up in a pane whose program
    /// has neither the mouse nor the alternate screen, into copy mode
    /// (copy-mode -e: that notch only enters, as in tmux).
    fn copy_wheel(&mut self, id: u32, notches: i32) -> bool {
        let Some(p) = self.panes.get(&id) else { return false };
        let mut n = notches.unsigned_abs();
        if p.copy.is_none() {
            if notches <= 0 || p.term.alt_screen() || p.term.mouse_tracking() {
                return false;
            }
            self.enter_copy(id, "e");
            n -= 1;
        }
        if n > 0 {
            self.copy_scroll(id, if notches > 0 { "scroll-up" } else { "scroll-down" }, 5 * n);
        }
        true
    }

    fn copy_tick(&mut self) -> Option<Instant> {
        let now = Instant::now();
        let ids: Vec<u32> = self.panes.iter().filter(|(_, p)| p.copy.is_some()).map(|(id, _)| *id).collect();
        let mut next: Option<Instant> = None;
        for id in ids {
            let Some(c) = self.panes.get(&id).and_then(|p| p.copy.as_ref()) else { continue };
            let (deadline, mut drag_at) = (c.deadline, c.drag_at);
            if deadline.is_some_and(|d| d <= now) {
                self.copy_command(id, "copy-pipe-and-cancel", &[], false, None);
                continue;
            }
            if drag_at.is_some_and(|d| d <= now) {
                let more = self.with_copy(id, |m, g| m.drag_tick(g)).unwrap_or(false);
                drag_at = more.then(|| now + Duration::from_millis(50));
                if let Some(c) = self.panes.get_mut(&id).and_then(|p| p.copy.as_mut()) {
                    c.drag_at = drag_at;
                }
                self.copy_changed(id);
            }
            for t in [deadline, drag_at].into_iter().flatten() {
                next = Some(next.map_or(t, |n| n.min(t)));
            }
        }
        next
    }

    /// The window got or lost the keyboard: tell the active pane, if its
    /// program asked (tmux itself only does so when panes change, as it
    /// counts a control client as always focused).
    fn focus(&mut self, gained: bool) {
        if !self.styles.focus_events {
            return;
        }
        let Some(id) = self.active_pane() else { return };
        if self.panes.get(&id).is_some_and(|p| p.term.mode(1004)) {
            self.send_bytes(id, if gained { b"\x1b[I" } else { b"\x1b[O" });
        }
    }

    /// Keys by their tmux names (tmux runs its bindings and encodes them
    /// for the pane).
    fn key(&mut self, vk: u16, mods: GhosttyMods) -> Option<bool> {
        let m = mods as u32;
        let name = special_key(vk, m & GHOSTTY_MODS_SHIFT != 0, m & GHOSTTY_MODS_CTRL != 0, m & GHOSTTY_MODS_ALT != 0)?;
        self.key_name(&name);
        // These also make a WM_CHAR.
        Some(vk == VK_BACK.0 || vk == VK_TAB.0 || vk == VK_RETURN.0)
    }

    fn text(&mut self, text: &str, alt: bool) {
        for c in text.chars() {
            self.key_name(&char_key(c, alt));
        }
    }

    /// Text into the active pane, as tmux pastes (bracketed if the pane
    /// asked for it; newlines as carriage returns).
    fn paste(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n");
        if text.is_empty() {
            return;
        }
        self.scroll_to_bottom();
        let chars: Vec<char> = text.chars().collect();
        for (i, chunk) in chars.chunks(4096).enumerate() {
            let s: String = chunk.iter().collect();
            let append = if i > 0 { "-a " } else { "" };
            self.send(&format!("set-buffer {append}-b svpaste -- {}", quote_text(&s)), Req::Ignore);
        }
        self.send("paste-buffer -p -d -b svpaste", Req::Ignore);
    }

    // tmux brackets it if the pane asked for that.
    fn paste_uploaded(&mut self, paths: &str) {
        self.paste(paths);
    }

    fn set_hover(&mut self, hover: Option<Hover>) {
        if hover != self.hover {
            self.hover = hover;
            self.changed = true;
        }
    }

    fn hover(&self) -> bool {
        self.hover.is_some()
    }
}


// Bench builds: SVTMUXLOG=<file> logs what goes to and comes from tmux, in
// ms since the first line; SVTMUXLOG_PANES="%0 %3" logs only those panes'
// output (a flood's would slow the app down).
#[cfg(feature = "bench")]
fn log(dir: &[u8], data: &[u8]) {
    use std::io::Write;
    use std::sync::{Mutex, OnceLock};
    static LOG: OnceLock<Option<(Mutex<std::io::BufWriter<std::fs::File>>, Instant, Option<String>)>> = OnceLock::new();
    let Some((f, start, panes)) = LOG
        .get_or_init(|| {
            let f = std::fs::OpenOptions::new().create(true).append(true).open(std::env::var_os("SVTMUXLOG")?).ok()?;
            Some((Mutex::new(std::io::BufWriter::new(f)), Instant::now(), std::env::var("SVTMUXLOG_PANES").ok()))
        })
        .as_ref()
    else {
        return;
    };
    if let (Some(panes), Line::Output { pane, .. }) = (panes, proto::parse(data)) {
        if !panes.split(' ').any(|p| p == format!("%{pane}")) {
            return;
        }
    }
    let mut f = f.lock().unwrap();
    let _ = write!(f, "{:9.3} ", start.elapsed().as_secs_f64() * 1000.0);
    let _ = f.write_all(dir);
    let _ = f.write_all(&data[..data.len().min(300)]);
    let _ = f.write_all(b"
");
    let _ = f.flush();
}

#[cfg(not(feature = "bench"))]
fn log(_: &[u8], _: &[u8]) {}

fn resolve(c: Color, palette: &[u32; 256], default: u32) -> u32 {
    match c {
        Color::Default => default,
        Color::Palette(i) => palette[i as usize],
        Color::Rgb(v) => v,
    }
}

// A seed's replies are in: reset the pane's terminal to the captured
// screen (the normal one first if an alternate one is up), cursor and modes;
// the history, if asked for, goes into the scrollback first.
fn apply_seed(p: &mut Pane, state: &str, cell: (u32, u32)) {
    let f: Vec<&str> = state.splitn(8, ' ').collect();
    if f.len() < 7 {
        return;
    }
    let num = |i: usize| f[i].parse::<u32>().unwrap_or(0);
    let (alt, cx, cy, cursor, w, h) = (num(0) == 1, num(1), num(2), num(3) == 1, num(4) as u16, num(5) as u16);
    let modes: Vec<u32> = f.get(7).map_or(Vec::new(), |m| m.split(',').filter_map(|v| v.trim().parse().ok()).collect());
    if (w, h) != p.size && w > 0 && h > 0 {
        p.size = (w, h);
        p.term.resize(w, h, cell.0, cell.1);
    }
    let seed = std::mem::take(&mut p.seed);
    p.term.write(b"\x1bc");
    // The history (not behind an alternate screen: tmux can't capture
    // it there), written from the top line by line, then scrolled off.
    p.history = false;
    let history = seed.history.filter(|_| !alt);
    // As much as tmux keeps (its history-limit), as output adds more.
    p.term.set_scrollback(if history.is_some() { (num(6) as usize).max(1) } else { 0 });
    if let Some(lines) = history {
        let mut v = Vec::new();
        for l in &lines {
            v.extend_from_slice(b"\x1b[0m");
            v.extend_from_slice(l);
            v.extend_from_slice(b"\x1b[0m\r\n");
        }
        p.term.write(&v);
        let row = p.term.cursor().1;
        p.term.write(format!("\x1b[{};1H{}", h.max(1), "\n".repeat(row as usize)).as_bytes());
        p.history = true;
    }
    let mut v: Vec<u8> = Vec::new();
    let put = |v: &mut Vec<u8>, lines: &[Vec<u8>]| {
        for (i, l) in lines.iter().enumerate().take(h as usize) {
            v.extend_from_slice(format!("\x1b[{};1H\x1b[0m", i + 1).as_bytes());
            v.extend_from_slice(l);
        }
        v.extend_from_slice(b"\x1b[0m");
    };
    if alt {
        put(&mut v, &seed.alt);
        v.extend_from_slice(b"\x1b[?1049h");
    }
    put(&mut v, &seed.screen);
    v.extend_from_slice(format!("\x1b[{};{}H", cy + 1, cx + 1).as_bytes());
    if !cursor {
        v.extend_from_slice(b"\x1b[?25l");
    }
    // The pane's DEC private modes (mouse, focus, bracketed paste, cursor
    // keys...); autowrap is on after a reset, so it's turned off if unlisted.
    for m in &modes {
        if !matches!(m, 25 | 47 | 1047 | 1048 | 1049) {
            v.extend_from_slice(format!("\x1b[?{m}h").as_bytes());
        }
    }
    if !modes.contains(&7) {
        v.extend_from_slice(b"\x1b[?7l");
    }
    p.term.write(&v);
}

// tmux command-line words: quotes and backslashes resolved, {...} blocks
// as one word (their inside).
fn tokens(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut it = s.chars().peekable();
    loop {
        while it.peek().is_some_and(|c| c.is_whitespace()) {
            it.next();
        }
        let Some(&c) = it.peek() else { break };
        let mut w = String::new();
        if c == '{' {
            it.next();
            let mut depth = 1;
            for c in it.by_ref() {
                match c {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
                w.push(c);
            }
            out.push(w.trim().to_string());
            continue;
        }
        while let Some(&c) = it.peek() {
            if c.is_whitespace() {
                break;
            }
            it.next();
            match c {
                '\'' => {
                    for c in it.by_ref() {
                        if c == '\'' {
                            break;
                        }
                        w.push(c);
                    }
                }
                '"' => {
                    while let Some(c) = it.next() {
                        match c {
                            '"' => break,
                            '\\' => {
                                if let Some(n) = it.next() {
                                    w.push(n);
                                }
                            }
                            c => w.push(c),
                        }
                    }
                }
                '\\' => {
                    if let Some(n) = it.next() {
                        w.push(n);
                    }
                }
                c => w.push(c),
            }
        }
        out.push(w);
    }
    out
}

// "bind-key [-r] [-N note] -T table key command..." -> (table, key, command).
fn parse_binding(line: &str) -> Option<(String, String, String)> {
    let line = line.trim();
    let rest = line.strip_prefix("bind-key")?;
    // Walk words by hand: the command keeps its own quoting.
    let mut s = rest.trim_start();
    let mut table = "prefix".to_string();
    loop {
        let (word, after) = next_word(s)?;
        match word.as_str() {
            "-r" | "-n" => {
                if word == "-n" {
                    table = "root".into();
                }
                s = after;
            }
            "-N" => {
                let (_, after) = next_word(after)?;
                s = after;
            }
            "-T" => {
                let (t, after) = next_word(after)?;
                table = t;
                s = after;
            }
            _ => {
                return Some((table, word, after.trim().to_string()));
            }
        }
    }
}

// One word (unquoted) and the rest after it.
fn next_word(s: &str) -> Option<(String, &str)> {
    let s = s.trim_start();
    if s.is_empty() {
        return None;
    }
    let mut end = 0;
    let bytes = s.as_bytes();
    let mut quote: Option<u8> = None;
    while end < bytes.len() {
        let b = bytes[end];
        match quote {
            Some(q) if b == q => quote = None,
            Some(b'"') if b == b'\\' => end += 1,
            Some(_) => {}
            None if b == b' ' || b == b'\t' => break,
            None if b == b'\'' || b == b'"' => quote = Some(b),
            None if b == b'\\' => end += 1,
            None => {}
        }
        end += 1;
    }
    let end = end.min(s.len());
    let word = tokens(&s[..end]).into_iter().next().unwrap_or_default();
    Some((word, &s[end..]))
}

/// A key press as a tmux key name, for keys that don't type a character
/// (or not one tmux would see as that key). `vk` is the virtual key.
pub fn special_key(vk: u16, shift: bool, ctrl: bool, alt: bool) -> Option<String> {
    use windows::Win32::UI::Input::KeyboardAndMouse::*;
    let base = match VIRTUAL_KEY(vk) {
        VK_UP => "Up",
        VK_DOWN => "Down",
        VK_LEFT => "Left",
        VK_RIGHT => "Right",
        VK_HOME => "Home",
        VK_END => "End",
        VK_PRIOR => "PPage",
        VK_NEXT => "NPage",
        VK_INSERT => "IC",
        VK_DELETE => "DC",
        VK_BACK => "BSpace",
        VK_TAB if shift && !ctrl && !alt => return Some("BTab".into()),
        VK_TAB if ctrl => "Tab",
        VK_RETURN if ctrl || shift => "Enter",
        v if (VK_F1.0..=VK_F12.0).contains(&v.0) => return Some(with_mods(&format!("F{}", v.0 - VK_F1.0 + 1), shift, ctrl, alt)),
        _ => return None,
    };
    Some(with_mods(base, shift, ctrl, alt))
}

/// Whether a key name (from special_key) is one of tmux's special keys
/// that send-keys -K loses in tmux 3.8: arrows, Home, End, PPage, NPage,
/// IC, DC, BTab, F1-F12, with any modifiers. (BSpace, Tab and Enter
/// arrive.)
fn is_special_key(name: &str) -> bool {
    let mut base = name;
    while let Some(rest) = base.strip_prefix("C-").or_else(|| base.strip_prefix("M-")).or_else(|| base.strip_prefix("S-")) {
        base = rest;
    }
    matches!(base, "Up" | "Down" | "Left" | "Right" | "Home" | "End" | "PPage" | "NPage" | "IC" | "DC" | "BTab")
        || base.strip_prefix('F').is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
}

fn with_mods(base: &str, shift: bool, ctrl: bool, alt: bool) -> String {
    let mut s = String::new();
    if ctrl {
        s.push_str("C-");
    }
    if alt {
        s.push_str("M-");
    }
    if shift {
        s.push_str("S-");
    }
    s.push_str(base);
    s
}

/// A typed character (WM_CHAR) as a tmux key name; `alt` adds Meta.
/// Where a pane at `r` in the layout is in the window, if in view: the
/// layout seen from `offset`, below `top` (the status line), in a window of
/// `cols` x `pane_rows` cells for panes.
fn place(r: Rect, offset: (u16, u16), top: u16, cols: u16, pane_rows: u16) -> Option<Place> {
    let (x, y) = (r.x as i32 - offset.0 as i32, r.y as i32 - offset.1 as i32 + top as i32);
    let (x0, x1) = (x.max(0), (x + r.w as i32).min(cols as i32));
    let (y0, y1) = (y.max(top as i32), (y + r.h as i32).min((top + pane_rows) as i32));
    (x0 < x1 && y0 < y1).then(|| Place { w: r.w, h: r.h, x, y, view: Rect { x: x0 as u16, y: y0 as u16, w: (x1 - x0) as u16, h: (y1 - y0) as u16 } })
}

pub fn char_key(c: char, alt: bool) -> String {
    let base = match c {
        // Enter is CR; Ctrl+J comes as LF, which tmux calls C-j (a pane
        // binding for many: C-hjkl).
        '\r' => "Enter".to_string(),
        '\t' => "Tab".to_string(),
        '\x1b' => "Escape".to_string(),
        ' ' => "Space".to_string(),
        '\x7f' => "BSpace".to_string(),
        '\0' => "C-Space".to_string(),
        c if (c as u32) < 0x1b => format!("C-{}", (b'a' + c as u8 - 1) as char),
        '\x1c' => "C-\\".to_string(),
        '\x1d' => "C-]".to_string(),
        '\x1e' => "C-^".to_string(),
        '\x1f' => "C-_".to_string(),
        c => c.to_string(),
    };
    if alt { format!("M-{base}") } else { base }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_keys() {
        assert_eq!(char_key('\r', false), "Enter");
        assert_eq!(char_key('\n', false), "C-j");
        assert_eq!(char_key('\x08', false), "C-h");
        assert_eq!(char_key('\x0b', false), "C-k");
        assert_eq!(char_key('\x0c', false), "C-l");
        assert_eq!(char_key('\t', false), "Tab");
        assert_eq!(char_key('a', true), "M-a");
    }

    #[test]
    fn places() {
        let r = |x, y, w, h| Rect { x, y, w, h };
        // Not panned: all of it, below a top status line.
        assert_eq!(place(r(101, 0, 99, 24), (0, 0), 1, 200, 50), Some(Place { w: 99, h: 24, x: 101, y: 1, view: r(101, 1, 99, 24) }));
        // Cut by the window's right edge.
        assert_eq!(place(r(101, 0, 99, 24), (0, 0), 0, 150, 50).map(|p| p.view), Some(r(101, 0, 49, 24)));
        // Panned 60 right and 10 down: the left pane's right part, from
        // its column 60 and row 10.
        let p = place(r(0, 0, 100, 49), (60, 10), 1, 90, 26).unwrap();
        assert_eq!((p.x, p.y, p.view), (-60, -9, r(0, 1, 40, 26)));
        assert_eq!(p.first(), (60, 10));
        assert_eq!(p.cell(5, 3), (65, 12));
        // Out of view.
        assert_eq!(place(r(0, 0, 50, 49), (60, 0), 0, 90, 26), None);
    }

    #[test]
    fn bindings() {
        assert_eq!(parse_binding("bind-key    -T root         M-.                    command-prompt"), Some(("root".into(), "M-.".into(), "command-prompt".into())));
        assert_eq!(
            parse_binding("bind-key    -T prefix       ,                      command-prompt -I \"#W\" { rename-window -- \"%%\" }"),
            Some(("prefix".into(), ",".into(), "command-prompt -I \"#W\" { rename-window -- \"%%\" }".into()))
        );
        assert_eq!(parse_binding("bind-key    -T prefix       \\;                     last-pane"), Some(("prefix".into(), ";".into(), "last-pane".into())));
        assert_eq!(parse_binding("bind-key    -T prefix       '\"'                    split-window"), Some(("prefix".into(), "\"".into(), "split-window".into())));
        assert_eq!(parse_binding("bind-key -r -T prefix       Up                     select-pane -U"), Some(("prefix".into(), "Up".into(), "select-pane -U".into())));
    }

    #[test]
    fn special_keys() {
        for k in ["PPage", "NPage", "Up", "C-Left", "M-S-Home", "DC", "IC", "BTab", "F5", "C-F12"] {
            assert!(is_special_key(k), "{k}");
        }
        for k in ["a", "C-f", "Enter", "S-Enter", "BSpace", "Tab", "C-Tab", "F", "Fx", "M-."] {
            assert!(!is_special_key(k), "{k}");
        }
    }

    #[test]
    fn words() {
        assert_eq!(tokens("-I \"#W\" { rename-window -- \"%%\" }"), vec!["-I", "#W", "rename-window -- \"%%\""]);
        assert_eq!(tokens("-p \"kill-pane #P? (y/n)\" kill-pane"), vec!["-p", "kill-pane #P? (y/n)", "kill-pane"]);
    }

    #[test]
    fn keys() {
        assert_eq!(char_key('\x08', false), "C-h");
        assert_eq!(char_key('\r', true), "M-Enter");
        assert_eq!(char_key('.', true), "M-.");
        assert_eq!(char_key('å', false), "å");
        assert_eq!(with_mods("Enter", false, true, false), "C-Enter");
    }
}
