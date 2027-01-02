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
//
// Here: the types, the protocol (lines, notices, replies, options) and
// the window's side (Panes). Client's other methods are by topic: pane.rs
// (pane terminals, seeding), decor.rs (geometry, borders, titles, status
// line), keys.rs (keys, bindings, command words), prompt.rs, copy.rs (copy
// mode's glue) and drag.rs (the mouse on tabs, borders and titles).
mod copy;
mod decor;
mod drag;
mod keys;
pub mod layout;
mod pane;
mod prompt;
pub mod proto;
pub mod style;
use crate::copymode::{self, CopyMode, TermGrid};
use crate::ghostty::bindings::{GHOSTTY_MODS_ALT, GHOSTTY_MODS_CTRL, GHOSTTY_MODS_SHIFT, GhosttyMods};
use crate::ghostty::{self, RenderState, Terminal};
use crate::panes::{ChromeCursor, ChromeMouse, CopyMouse, Hover, Panes, Place};
use crate::render::{DecorCell, PaneView, Scene};
use std::cell::{Cell as StdCell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::time::{Duration, Instant};
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_BACK, VK_RETURN, VK_TAB};
use layout::{Layout, Rect, Titles};
use proto::{Line, quote, quote_text};
use style::{Color, Style};
use decor::{place, resolve};
use keys::{char_key, parse_binding, special_key};
use pane::apply_seed;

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
    // Drop output until the latest capture (which includes it) comes back.
    seeding: Option<u64>,
    seed: Seed,
    after_capture: bool,
    // Its pane-border-format, expanded.
    title: String,
    pub gesture: ghostty::SelectionGesture,
    // tmux's history is in the terminal's scrollback (loaded on the first
    // scroll back; a new seed drops it).
    history: bool,
    // The last search in copy mode, for the next one (as tmux's).
    last_search: Option<String>,
    // Copy mode, if the pane is in it.
    copy: Option<Box<Copy>>,
    // Output lately (bytes, halved every LAG_DECAY), and whether a pause
    // was asked for and its %pause isn't back yet (see Client::lagging).
    recent: u64,
    pausing: bool,
}

// A pane in copy mode: tmux's copy mode state, the rows read from the
// terminal, and the output that came meanwhile (the terminal is left as it
// was, as tmux's copy mode shows a copy of the pane).
struct Copy {
    mode: CopyMode,
    cache: RefCell<HashMap<u32, Rc<copymode::Row>>>,
    pending: Vec<u8>,
    // A resize, pause or overflow means pending bytes can't restore the
    // live screen. Take a fresh capture when leaving the frozen view.
    stale: bool,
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
// Pause a busy pane if its output is this late (ms, as tmux counts it).
const LAG_MS: u32 = 50;
const LAG_MIN_BYTES: u64 = 64 * 1024;
const HIDDEN_FLOOD_BYTES: u64 = 256 * 1024;
const LAG_DECAY: Duration = Duration::from_millis(250);

impl Drop for Pane {
    fn drop(&mut self) {
        self.gesture.free(&self.term);
    }
}

#[derive(Default)]
struct Seed {
    alt: Vec<u8>,
    screen: Vec<u8>,
    pending: Vec<u8>,
    keep_pen: bool,
}

// Keep each reply in one buffer. A history capture can have 100,000
// rows, and allocating and freeing each row stalls the window thread.
fn reply_lines(body: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut start = 0;
    memchr::memchr_iter(b'\n', body).map(move |end| {
        let line = &body[start..end];
        start = end + 1;
        line
    })
}

#[derive(Default)]
struct Window {
    // The visible layout as tmux sent it, and as panes (see reparse).
    raw: String,
    layout: Option<Layout>,
    active: Option<u32>,
}

// Work shared by notifications in one read. Apply layouts before any
// intervening output or reply, and never wait for the next read.
#[derive(Default)]
struct Updates {
    windows: bool,
    status: bool,
    layouts: bool,
    visible: bool,
    resized: HashSet<u32>,
}

enum SeedPart {
    Alternate,
    Screen,
    Pending,
    State,
}

// What a reply block answers.
enum Req {
    Ignore,
    // A command the user typed (a prompt): errors are shown.
    User,
    Styles,
    Keys,
    Windows,
    TabCommands(usize),
    Size(u16, u16),
    Status,
    Titles { again: bool },
    CaptureOptions,
    Seed { id: u32, serial: u64, history: bool, flags: bool, part: SeedPart },
    PromptLabel,
    PromptInput,
    CopyOptions,
    ClipToken,
    ClipOption,
    // A buffer for the Windows clipboard (load-buffer -w).
    ClipCopy,
    MaySwitch,
    ResumeKeys,
    UploadTarget(Box<dyn FnOnce(u32)>),
    Repeat,
    SetPaste(String),
    Paste(String),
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
    shared: bool,
}

enum PromptKind {
    Command { template: Option<String>, copy: Option<CopyPrompt> },
    Confirm { command: String, key: String },
}

struct Prompt {
    label: String,
    input: String,
    cursor: usize, // byte offset at a character boundary
    pending: Option<Vec<prompt::Input>>,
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
    // When the panes' `recent` were last halved.
    decayed: Instant,
    lines: proto::Lines,
    // The reply block being read: its number, whether it answers this
    // client, its lines.
    block: Option<(u64, bool, Vec<u8>)>,
    reqs: VecDeque<Req>,
    // A zoom can drop and recreate a pane with the same id mid-capture.
    seed_serial: u64,
    // Resized panes to reconcile once tmux has the latest client size.
    resize_seeds: HashSet<u32>,
    out: Vec<u8>,
    panes: HashMap<u32, Pane>,
    // Hidden panes with no output since attach need only their layout size.
    deferred: HashMap<u32, (u16, u16)>,
    // Paused background panes and their last sampled output generation.
    paused: HashMap<u32, Option<u64>>,
    windows: HashMap<u32, Window>,
    current: Option<u32>,
    input_generation: u64,
    after_switch: Vec<prompt::Input>,
    styles: Styles,
    styles_raw: String,
    // pane-border-status; the status line (status, status-position).
    titles: Titles,
    status_on: bool,
    status_top: bool,
    status: String,
    message: Option<String>,
    prompt: Option<Prompt>,
    bindings: HashMap<(String, String), keys::Binding>,
    session: Option<String>,
    // The key table tmux has this client in, as far as the keys sent tell.
    table: String,
    // tmux may still be repeating a binding in this table.
    repeating: Option<String>,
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
    capture_flags: bool,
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
    tab_ids: String,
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

// Random names for temporary paste buffers and the CLIP_HOOKS token.
fn random_token() -> String {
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
const STYLES: &str = "#{window-style}|#{window-active-style}|#{pane-border-style}|#{pane-active-border-style}|#{status-style}|#{prefix}|#{prefix2}|#{pane-border-status}|#{status}|#{status-position}|#{focus-events}|#{session_attached}|#{message-style}";
const STYLE_FIELDS: usize = 13;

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
            seed_serial: 0,
            resize_seeds: HashSet::new(),
            out: Vec::new(),
            panes: HashMap::new(),
            deferred: HashMap::new(),
            paused: HashMap::new(),
            windows: HashMap::new(),
            current: None,
            input_generation: 0,
            after_switch: Vec::new(),
            styles: Styles::default(),
            styles_raw: String::new(),
            titles: Titles::Off,
            status_on: true,
            status_top: false,
            status: String::new(),
            message: Some("connecting...".into()),
            decayed: Instant::now(),
            prompt: None,
            bindings: HashMap::new(),
            session: None,
            table: "root".into(),
            repeating: None,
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
            capture_flags: false,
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
            tab_ids: String::new(),
            title_spans: Vec::new(),
            drag: None,
            title_set: Rc::new(StdCell::new(false)),
        };
        c.rebuild_decor();
        c
    }

    fn send(&mut self, line: &str, req: Req) {
        let reload = matches!(req, Req::User) && keys::changes_bindings(line);
        #[cfg(feature = "bench")]
        match req {
            Req::Status => crate::presentlog::mark("tmux-status"),
            Req::Titles { .. } => crate::presentlog::mark("tmux-titles"),
            Req::Seed { id, .. } => crate::presentlog::mark_n("tmux-seed", id.into()),
            Req::Size(..) => crate::presentlog::mark("tmux-size"),
            _ => {}
        }
        self.out.extend_from_slice(line.as_bytes());
        self.out.push(b'\n');
        self.reqs.push_back(req);
        if reload {
            self.send("list-keys", Req::Keys);
        }
    }

    // Ask for everything shown: styles, key bindings, windows and layouts
    // (then each pane's screen), the status line and pane titles.
    fn sync(&mut self) {
        // Now, and when they change (tmux checks once a second).
        self.send(&format!("display-message -p '{STYLES}'"), Req::Styles);
        self.send(&format!("refresh-client -B 'svstyles::{STYLES}'"), Req::Ignore);
        self.send(&format!("display-message -p '{COPY_OPTIONS}'"), Req::CopyOptions);
        self.send(&format!("refresh-client -B 'svcopy::{COPY_OPTIONS}'"), Req::Ignore);
        self.send("list-commands capture-pane", Req::CaptureOptions);
        self.refresh_windows();
        self.send("list-keys", Req::Keys);
        self.send(&format!("refresh-client -B 'svstatus::{}|#{{T:status-format[0]}}'", drag::TAB_IDS), Req::Ignore);
        self.refresh_status();
        self.send(&format!("set -go @svanterm-clip {}", random_token()), Req::Ignore);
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
        let mut w = args.splitn(5, ' '); // the buffer name can contain spaces
        let (Some(token), Some(what)) = (w.nth(1), w.next()) else { return };
        if self.clip_token.as_deref() != Some(token) {
            return;
        }
        let _pane = w.next();
        match what {
            "read" => {
                // As a terminal answers tmux: the clipboard in a new buffer.
                if let Some(text) = clipboard_get(self.hwnd) {
                    self.set_buffer(&text, false);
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

    fn set_buffer(&mut self, text: &str, append: bool) {
        if text.is_empty() {
            return;
        }
        self.out.extend_from_slice(if append { b"set-buffer -a -- " } else { b"set-buffer -- " });
        quote_text(&mut self.out, text, false);
        self.out.push(b'\n');
        self.reqs.push_back(Req::Ignore);
    }

    fn paste_buffer(&mut self, text: &str, pane: Option<u32>, from_clipboard: bool) {
        // A control line executes only once complete. Interrupting the write
        // cannot leave a partial buffer, and tmux sends no per-chunk replies
        // that could fill SSH's receive queue while we're still writing.
        let name = format!("svpaste-{}", random_token());
        let target = pane.map(|id| format!(" -t %{id}")).unwrap_or_default();
        self.out.extend_from_slice(format!("set-buffer -b {name} -- ").as_bytes());
        quote_text(&mut self.out, text, from_clipboard);
        if !from_clipboard {
            // An upload belongs only to its original pane.
            self.send(&format!(" ; paste-buffer -p -d -b {name}{target} ; display -p done"), Req::SetPaste(name));
            return;
        }
        // paste-buffer doesn't follow synchronize-panes. Let tmux choose
        // recipients in command order, and bracket separately for each.
        // run -t can fall back to the active pane if its target disappeared.
        let visible_sync = "#{?window_zoomed_flag,0,#{pane_synchronized}}";
        let sync = match pane {
            Some(id) => format!("#{{&&:#{{==:#{{pane_id}},%{id}}},{visible_sync}}}"),
            None => visible_sync.into(),
        };
        let eligible = "#{?#{||:#{pane_in_mode},#{pane_input_off}},0,#{pane_synchronized}}";
        let paste = format!("paste-buffer -p -b {name}");
        let peers = format!("#{{P:#{{?{eligible},{paste} -t #{{pane_id}} ; ,}}}}");
        let recipients = format!("#{{?{sync},{peers},{paste}{target} ; }}");
        self.send(&format!(" ; run -C{target} '{recipients}delete-buffer -b {name} ; display -p done'"), Req::SetPaste(name));
    }

    fn line(&mut self, l: &[u8], updates: &mut Updates) {
        log(b"< ", l);
        if let Some((number, ours, body)) = self.block.as_mut() {
            match proto::parse(l) {
                // A hook triggered by this control client emits its message
                // inside tmux's own reply block. Our replies (show-buffer,
                // capture-pane, etc.) must always be treated as data.
                Line::Notice { name: "message", args } if !*ours && args.starts_with("svclip ") => {
                    self.clip_message(args);
                }
                Line::End { number: n, error } if n == *number => {
                    let (_, ours, body) = self.block.take().unwrap();
                    if ours {
                        let req = self.reqs.pop_front().unwrap_or(Req::Ignore);
                        self.reply(req, error, body);
                    }
                }
                _ => {
                    body.extend_from_slice(l);
                    body.push(b'\n');
                }
            }
            return;
        }
        let line = proto::parse(l);
        if updates.layouts && !matches!(line, Line::Notice { name: "layout-change", .. }) {
            self.apply_layouts(updates);
        }
        match line {
            Line::Begin { number, ours } => self.block = Some((number, ours, Vec::new())),
            Line::Output { pane, age, data } => {
                self.output(pane, &data);
                if let Some(age) = age {
                    crate::ssh::OUTPUT_AGE.fetch_max(age, std::sync::atomic::Ordering::Relaxed);
                    self.lagging(pane, age);
                }
            }
            Line::Notice { name, args } => self.notice(name, args, updates),
            Line::End { .. } | Line::Text(_) => {}
        }
    }

    // tmux sends every pane's output in one queue, in order: behind a pane
    // that writes faster than the link carries, the others' output (an
    // echo) waits, up to pause-after's second before tmux pauses it.
    // Measured through a 12 MB/s, +40 ms relay: echoes p50 400-850 ms while
    // pings (the network's own queue) took 44-53 ms. So output older than
    // LAG_MS pauses the busy pane whose bytes actually arrived late.
    // A hidden flood can be skipped even on a fast link.
    fn lagging(&mut self, id: u32, age: u32) {
        let Some(p) = self.panes.get(&id) else { return };
        if p.pausing || p.recent < LAG_MIN_BYTES {
            return;
        }
        if age >= LAG_MS || (p.recent >= HIDDEN_FLOOD_BYTES && !self.pane_shown(id)) {
            self.panes.get_mut(&id).unwrap().pausing = true;
            self.send(&format!("refresh-client -A '%{id}:pause'"), Req::Ignore);
        }
    }

    fn resume_pane(&mut self, id: u32) {
        if self.paused.remove(&id).is_some() {
            self.send(&format!("refresh-client -B svpaused{id}"), Req::Ignore);
        }
        self.send(&format!("refresh-client -A '%{id}:continue'"), Req::Ignore);
        if self.panes.get(&id).is_some_and(|p| p.copy.is_none()) {
            self.seed(id);
        }
    }

    // A window switch, join or swap can make a paused pane visible.
    // Release dropped panes too: a zoom or unlink may only be temporary.
    fn resume_visible(&mut self) {
        let ready: Vec<_> = self.paused.keys().copied()
            .filter(|id| self.pane_shown(*id) || !self.panes.contains_key(id)).collect();
        for id in ready {
            self.resume_pane(id);
        }
    }

    fn output(&mut self, pane: u32, data: &[u8]) {
        // Count only decoded pane bytes. Layouts and captures contain
        // commas too, and an %extended-output line may span SSH reads.
        #[cfg(feature = "bench")]
        crate::trace::tick(data);
        let now = Instant::now();
        let elapsed = now.duration_since(self.decayed);
        if elapsed >= LAG_DECAY {
            // No output means no calls here. Age past bursts across idle gaps too.
            let periods = (elapsed.as_millis() / LAG_DECAY.as_millis()).min(64) as u32;
            self.decayed = now;
            for p in self.panes.values_mut() {
                p.recent = p.recent.checked_shr(periods).unwrap_or(0);
            }
        }
        if !self.deferred.is_empty() {
            self.restore_deferred(pane);
        }
        if let Some(p) = self.panes.get_mut(&pane) {
            p.recent += data.len() as u64;
            if p.seeding.is_some() {
                // The snapshot includes the text, but not the current SGR
                // or clipboard events. Follow live output until it arrives.
                if p.seed.keep_pen && p.copy.is_none() {
                    p.term.write(data);
                    self.title_set.set(false);
                } else {
                    // A frozen copy must not change under the reader.
                    p.seed.keep_pen = false;
                }
                return;
            }
            // capture-pane -P omits incomplete UTF-8. If the first output
            // starts mid-character, ask tmux for the screen with it completed.
            if !data.is_empty() && std::mem::take(&mut p.after_capture) && data[0] & 0xc0 == 0x80 {
                if let Some(copy) = p.copy.as_mut() {
                    copy.stale = true;
                } else {
                    self.seed(pane);
                }
                return;
            }
            if let Some(c) = p.copy.as_mut() {
                // Copy mode shows the pane as it was: the output waits.
                if !c.stale {
                    if c.pending.len() + data.len() > PENDING_MAX {
                        c.stale = true;
                        c.pending = Vec::new();
                    } else {
                        c.pending.extend_from_slice(data);
                    }
                }
                return;
            }
            let visible = p.term.write_output(data, &mut p.rs);
            // A smaller client may see only some of the splits. The
            // active pane's cursor can pan the view, even from outside.
            if visible && !self.changed {
                self.changed = self.active_pane() == Some(pane) || self.pane_rect(pane).is_some();
            }
        }
        // tmux has taken the title in by now (it parses output before
        // passing it on): its pane-border-format shows it, as tmux redraws
        // a normal client's borders when a title is set.
        if self.title_set.replace(false) && self.pane_shown(pane) {
            self.request_titles(Some(pane));
        }
    }

    fn pane_shown(&self, pane: u32) -> bool {
        self.current_layout().is_some_and(|(l, _)| l.panes.iter().any(|(id, _)| *id == pane))
    }

    fn request_titles(&mut self, pane: Option<u32>) {
        if self.titles == Titles::Off || self.current.is_none() {
            return;
        }
        // Coalesce changes during a round trip, including window switches.
        // The outstanding reply can predate the final change in a burst.
        if let Some(Req::Titles { again }) = self.reqs.iter_mut().find(|r| matches!(r, Req::Titles { .. })) {
            *again = true;
            return;
        }
        const FORMAT: &str = "#{pane_id} #{T:pane-border-format}";
        let cmd = match pane {
            Some(id) => format!("display-message -p -t %{id} '{FORMAT}'"),
            None => format!("list-panes -F '{FORMAT}'"),
        };
        self.send(&cmd, Req::Titles { again: false });
    }

    fn update_title(&mut self, id: u32, title: &str) -> bool {
        if self.titles != Titles::Off && self.pane_shown(id)
            && let Some(p) = self.panes.get_mut(&id) && p.title != title
        {
            title.clone_into(&mut p.title);
            return true;
        }
        false
    }

    fn input_target(&self) -> (Option<u32>, Option<u32>) {
        // A layout can remove a pane before tmux names its replacement.
        (self.current, self.active_pane().filter(|id| self.panes.contains_key(id)))
    }

    fn invalidate_input(&mut self) {
        self.input_generation += 1;
        self.cancel_prompt();
    }

    fn apply_layouts(&mut self, updates: &mut Updates) {
        let previous = self.input_target();
        self.sync_panes(Some(updates));
        if updates.visible {
            self.moved = true;
            self.rebuild_decor();
        }
        if previous != self.input_target() {
            self.invalidate_input();
        }
        updates.layouts = false;
        updates.visible = false;
        updates.resized.clear();
    }

    fn notice(&mut self, name: &str, args: &str, updates: &mut Updates) {
        // The initial resize can announce every layout before capture flags
        // are known. The following list-windows includes them and tells us
        // which window to restore first.
        if self.windows.is_empty() && matches!(name, "layout-change" | "window-add" | "window-pane-changed")
            && self.reqs.iter().any(|r| matches!(r, Req::Windows))
        {
            return;
        }
        let previous = self.input_target();
        let mut words = args.split(' ');
        match name {
            "layout-change" => {
                let (Some(w), _, Some(visible)) = (words.next().and_then(proto::window_id), words.next(), words.next()) else { return };
                let win = self.windows.entry(w).or_default();
                if win.raw == visible { return; }
                visible.clone_into(&mut win.raw);
                win.layout = layout::parse(visible, self.titles);
                updates.layouts = true;
                updates.visible |= self.current == Some(w);
                // Shrinking and growing back can still rewrap the screen.
                for &(id, r) in win.layout.iter().flat_map(|l| &l.panes) {
                    if self.panes.get(&id).is_some_and(|p| p.size != (r.w, r.h)) {
                        updates.resized.insert(id);
                    }
                }
            }
            "window-add" | "window-close" => {
                // Closing one link need not remove the window from this session.
                updates.windows = true;
                updates.status = true;
            }
            "window-pane-changed" => {
                if let (Some(w), Some(p)) = (words.next().and_then(proto::window_id), words.next().and_then(proto::pane_id)) {
                    self.windows.entry(w).or_default().active = Some(p);
                    if self.current == Some(w) {
                        crate::presentlog::mark_n("tmux-focus", p.into());
                        self.moved = true;
                        self.rebuild_decor();
                    }
                }
            }
            "session-window-changed" => {
                // tmux announces window changes in other sessions too.
                if words.next() != self.session.as_deref() {
                    return;
                }
                if let Some(w) = words.next().and_then(proto::window_id) {
                    crate::presentlog::mark_n("tmux-switch", w.into());
                    self.current = Some(w);
                    self.restore_window(w);
                    self.resume_visible();
                    self.drop_hidden_history();
                    self.request_titles(None);
                    self.moved = true;
                    updates.status = true;
                    self.rebuild_decor();
                }
            }
            "session-changed" => {
                // Attaching says which session first; a later one is another
                // session (switch-client): everything is new.
                let id = words.next().map(str::to_string);
                if self.session.is_some() && self.session != id {
                    // A tab index in the new session can refer to an
                    // unrelated window. Never finish the old drag here.
                    self.drag = None;
                    self.after_switch.clear();
                    self.panes.clear();
                    self.resize_seeds.clear();
                    self.deferred.clear();
                    self.windows.clear();
                    self.current = None;
                    self.invalidate_input();
                    self.sync();
                }
                self.session = id;
                return;
            }
            "window-renamed" | "session-renamed" | "session-window-renamed" => {
                // A burst of automatic renames on attach needs one status line.
                if !self.reqs.iter().any(|r| matches!(r, Req::Status)) {
                    updates.status = true;
                }
            }
            "subscription-changed" => {
                let Some((head, value)) = args.split_once(" : ") else { return };
                let mut h = head.split(' ');
                match h.next() {
                    Some("svstatus") => self.apply_status(value),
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
                        if let Some(id) = h.nth(3).and_then(proto::pane_id) && self.update_title(id, value) {
                            self.rebuild_decor();
                        }
                    }
                    Some(name) if name.starts_with("svpaused") => {
                        if let Some(id) = h.nth(3).and_then(proto::pane_id)
                            && let Some(last) = self.paused.get_mut(&id)
                        {
                            let generation = value.split_once(' ').and_then(|(n, _)| n.parse().ok());
                            if *last == generation {
                                self.resume_pane(id);
                            } else {
                                *last = generation;
                            }
                        }
                    }
                    _ => {}
                }
            }
            "pause" => {
                if let Some(p) = words.next().and_then(proto::pane_id) {
                    if let Some(pane) = self.panes.get_mut(&p) {
                        pane.pausing = false;
                        pane.recent = 0;
                        if let Some(copy) = pane.copy.as_mut() {
                            copy.stale = true;
                            copy.pending.clear();
                        }
                    }
                    if self.current.is_some() && self.panes.contains_key(&p) && !self.pane_shown(p) {
                        // tmux checks subscriptions once a second. Include the
                        // time so a quiet interval also produces a notification.
                        // Resume then, or immediately if the pane comes into view.
                        self.paused.insert(p, None);
                        const SAMPLE: &str = "#{pane_output_generation} #{T:#{l:%s}}";
                        self.send(&format!("refresh-client -B 'svpaused{p}:%{p}:{SAMPLE}'"), Req::Ignore);
                    } else {
                        self.resume_pane(p);
                    }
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
        if previous != self.input_target() {
            self.invalidate_input();
        }
    }

    fn reply(&mut self, req: Req, error: bool, body: Vec<u8>) {
        let text = || String::from_utf8_lossy(reply_lines(&body).next().unwrap_or_default()).into_owned();
        match req {
            Req::Ignore | Req::MaySwitch => {}
            Req::ResumeKeys => {
                if error { self.after_switch.clear(); }
            }
            Req::UploadTarget(start) => {
                if !error && let Some(id) = proto::pane_id(&text()) {
                    start(id);
                } else {
                    self.message = Some("Upload failed: no target pane".into());
                    self.rebuild_decor();
                }
            }
            Req::TabCommands(remaining) => {
                // if -F replies first, then either each command (until an
                // error) or a single "stale" reply from the other branch.
                if error {
                    self.message = Some(text());
                    self.rebuild_decor();
                } else if body == b"stale\n" {
                    self.drag = None;
                    self.refresh_status();
                    self.rebuild_decor();
                } else if remaining > 0 {
                    self.reqs.push_front(Req::TabCommands(remaining - 1));
                }
            }
            Req::Repeat => {
                // if -F and the chosen send-keys each produce a reply.
                if !error {
                    self.reqs.push_front(Req::MaySwitch);
                }
            }
            Req::SetPaste(name) => {
                if error {
                    // tmux skips the rest of the command group on failure.
                    self.message = Some(format!("Paste failed: {}", text()));
                    self.rebuild_decor();
                } else {
                    self.reqs.push_front(Req::Paste(name));
                }
            }
            Req::Paste(name) => {
                if error {
                    // -d only removes the temporary buffer on success.
                    self.send(&format!("delete-buffer -b {name}"), Req::Ignore);
                    self.message = Some(format!("Paste failed: {}", text()));
                    self.rebuild_decor();
                } else if body.is_empty() {
                    // A variable number of recipients, followed by display -p done.
                    self.reqs.push_front(Req::Paste(name));
                }
            }
            Req::User => {
                if error && !body.is_empty() {
                    self.message = Some(text());
                    self.rebuild_decor();
                }
            }
            Req::Styles => {
                let line = text();
                self.apply_styles(&line);
            }
            Req::CopyOptions => {
                let line = text();
                self.apply_copy_options(&line);
            }
            Req::ClipToken => {
                let token = text();
                self.clip_token = (!error && !token.is_empty()).then_some(token);
            }
            Req::ClipOption => self.osc_copy.set(text() == "on"),
            Req::ClipCopy => {
                // show-buffer: the buffer's lines (tmux ends it with one
                // newline more).
                let text = String::from_utf8_lossy(body.strip_suffix(b"\n").unwrap_or(&body));
                if !error && !text.is_empty() {
                    clipboard_set(self.hwnd, &text);
                }
            }
            Req::Keys => {
                self.bindings.clear();
                for l in reply_lines(&body) {
                    if let Some((table, key, binding)) = parse_binding(&String::from_utf8_lossy(l)) {
                        self.bindings.insert((table, key), binding);
                    }
                }
            }
            Req::Windows => {
                if error { return; }
                crate::presentlog::mark("tmux-windows");
                let previous = self.input_target();
                self.windows.clear();
                self.current = None;
                let mut order = Vec::new();
                for l in reply_lines(&body) {
                    let l = String::from_utf8_lossy(l);
                    let mut w = l.split(' ');
                    let (Some(id), Some(active), Some(pane), Some(layout)) = (w.next().and_then(proto::window_id), w.next(), w.next().and_then(proto::pane_id), w.next()) else { continue };
                    order.push(id);
                    let win = self.windows.entry(id).or_default();
                    win.raw = layout.to_string();
                    win.active = Some(pane);
                    self.reparse(id);
                    if active == "1" {
                        self.current = Some(id);
                    }
                }
                self.sync_panes(None);
                // list-windows is in tab order. Keep next and previous fast
                // without queuing the whole session ahead of the first key.
                if let Some(i) = order.iter().position(|&w| Some(w) == self.current) {
                    self.restore_window(order[(i + 1) % order.len()]);
                    self.restore_window(order[(i + order.len() - 1) % order.len()]);
                }
                if previous != self.input_target() {
                    self.invalidate_input();
                }
                self.drop_hidden_history();
                self.moved = true;
                self.rebuild_decor();
            }
            Req::Size(cols, rows) => {
                if (cols, rows) != (self.cols, self.pane_rows()) && self.send_size() {
                    self.refresh_status();
                }
            }
            Req::Status => self.apply_status(&text()),
            Req::Titles { again } => {
                let mut changed = false;
                for l in reply_lines(&body) {
                    let l = String::from_utf8_lossy(l);
                    if let Some((id, title)) = l.split_once(' ') && let Some(id) = proto::pane_id(id) {
                        changed |= self.update_title(id, title);
                    }
                }
                if changed { self.rebuild_decor(); }
                if again { self.request_titles(None); }
            }
            Req::CaptureOptions => {
                self.capture_flags = !error && text().split_whitespace().any(|s| s.starts_with("[-") && s.contains('F'));
            }
            Req::Seed { id, serial, history, flags, part } => {
                let shown = self.pane_shown(id);
                let pane = self.panes.get_mut(&id).filter(|p| p.seeding == Some(serial));
                // tmux skips the rest of a command sequence on error. Expect
                // the next part only after success, even if the pane is gone.
                if !error {
                    match part {
                        SeedPart::Alternate => {
                            if let Some(p) = pane {
                                p.seed.alt = body;
                            }
                            self.reqs.push_front(Req::Seed { id, serial, history, flags, part: SeedPart::Screen });
                            return;
                        }
                        SeedPart::Screen => {
                            if let Some(p) = pane {
                                p.seed.screen = body;
                            }
                            self.reqs.push_front(Req::Seed { id, serial, history, flags, part: SeedPart::Pending });
                            return;
                        }
                        SeedPart::Pending => {
                            if let Some(p) = pane {
                                p.seed.pending = body;
                            }
                            self.reqs.push_front(Req::Seed { id, serial, history, flags, part: SeedPart::State });
                            return;
                        }
                        SeedPart::State => {}
                    }
                }
                let state = text();
                let cell = self.cell;
                let mut queued = Vec::new();
                if let Some(p) = pane {
                    p.seeding = None;
                    if error {
                        p.seed = Seed::default();
                        if let Some(c) = p.copy.as_mut() {
                            c.loading = false;
                            c.queue.clear();
                            c.stale = true;
                        }
                        return;
                    }
                    let size = p.size;
                    // Copy mode may have ended and the window gone out of
                    // view before the history arrived. Keep only the screen.
                    apply_seed(p, &state, cell, history && (shown || p.copy.is_some()), flags, &self.styles);
                    crate::presentlog::mark_n("pane-ready", id.into());
                    if p.copy.is_some() && p.size != size {
                        // The layout changed while the snapshot was in flight.
                        p.size = size;
                        p.term.resize(size.0, size.1, cell.0, cell.1);
                    }
                    if let Some(c) = p.copy.as_mut() {
                        c.pending.clear();
                        c.loading = false;
                        queued = std::mem::take(&mut c.queue);
                        p.regrid_copy();
                    }
                    if shown {
                        self.changed = true;
                        self.moved = true;
                        self.update_positions();
                    }
                }
                for (cmd, n) in queued {
                    self.copy_command(id, cmd, &[], false, Some(n));
                }
            }
            Req::PromptLabel => {
                if let Some(p) = self.prompt.as_mut() {
                    p.label = text();
                    self.rebuild_decor();
                }
            }
            Req::PromptInput => self.prompt_initial(text()),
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
                message: st(f[12], Style::default()),
                prefix: f[5].to_string(),
                prefix2: f[6].to_string(),
                // A flag option: 1 in a format.
                focus_events: f[10] == "1" || f[10] == "on",
                shared: f[11] != "1",
            };
            let titles = match f[7] {
                "top" => Titles::Top,
                "bottom" => Titles::Bottom,
                _ => Titles::Off,
            };
            if titles != self.titles {
                if titles == Titles::Off {
                    self.send("refresh-client -B svtitle", Req::Ignore);
                } else if self.titles == Titles::Off {
                    self.send("refresh-client -B 'svtitle:%*:#{?window_active,#{T:pane-border-format},}'", Req::Ignore);
                }
                self.titles = titles;
                let ids: Vec<u32> = self.windows.keys().copied().collect();
                for w in ids {
                    self.reparse(w);
                }
                self.sync_panes(None);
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

    fn refresh_windows(&mut self) {
        self.send("list-windows -F '#{window_id} #{window_active} #{pane_id} #{window_visible_layout}'", Req::Windows);
    }

    fn refresh_status(&mut self) {
        self.send(&format!("display-message -p '{}|#{{T:status-format[0]}}'", drag::TAB_IDS), Req::Status);
    }

    fn reparse(&mut self, w: u32) {
        let titles = self.titles;
        if let Some(win) = self.windows.get_mut(&w) {
            win.layout = layout::parse(&win.raw, titles);
        }
    }
}

impl Panes for Client {
    #[cfg(feature = "bench")]
    fn pane_title(&self, id: u32) -> Option<&str> {
        self.panes.get(&id).map(|p| p.title.as_str())
    }

    #[cfg(feature = "bench")]
    fn cursor_shape(&self, id: u32) -> Option<&str> {
        use crate::ghostty::bindings::*;
        let shape = self.panes.get(&id)?.rs.cursor().visual_style;
        Some(if shape == GhosttyCursorStyle_GHOSTTY_CURSOR_STYLE_BAR { "bar" }
            else if shape == GhosttyCursorStyle_GHOSTTY_CURSOR_STYLE_UNDERLINE { "underline" }
            else { "block" })
    }

    #[cfg(feature = "bench")]
    fn status_line(&self) -> Option<String> {
        let start = self.status_row() * self.cols as usize;
        Some(self.decor.get(start..start + self.cols as usize)?.iter()
            .filter_map(|c| c.as_ref().map(|c| c.ch).filter(|&ch| ch != 0).and_then(char::from_u32))
            .collect())
    }

    fn feed(&mut self, data: &[u8]) {
        crate::presentlog::mark_n("tmux-read", data.len() as u64);
        let mut lines = std::mem::take(&mut self.lines);
        let mut updates = Updates::default();
        lines.feed(data, |l| self.line(l, &mut updates));
        self.lines = lines;
        if updates.layouts { self.apply_layouts(&mut updates); }
        self.flush_resize_seeds();
        if updates.windows { self.refresh_windows(); }
        if updates.status { self.refresh_status(); }
        // A newly created window is selected before its layout is known.
        // Let the window list requested by %window-add catch up as well.
        if !self.after_switch.is_empty() && !self.reqs.iter().any(|r| matches!(r, Req::ResumeKeys | Req::Windows)) {
            let keys = std::mem::take(&mut self.after_switch);
            if self.active_pane().is_some() {
                self.replay_input(keys);
            }
        }
    }

    /// A control client started (the connection is new or back): start over.
    fn started(&mut self) {
        self.lines.clear();
        self.block = None;
        self.reqs.clear();
        self.after_switch.clear();
        self.resize_seeds.clear();
        self.out.clear();
        self.paused.clear();
        self.deferred.clear();
        self.panes.clear();
        self.windows.clear();
        self.current = None;
        self.drag = None;
        self.hover = None;
        self.prompt = None;
        self.message = None;
        self.styles_raw.clear();
        self.titles = Titles::Off;
        self.clip_token = None;
        self.last_buffer = None;
        self.osc_copy.set(false);
        self.table = "root".into();
        self.repeating = None;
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
        if self.cell != cell {
            // A DPI change can leave the grid and tmux layout identical.
            self.cell = cell;
            for p in self.panes.values_mut() {
                p.term.resize(p.size.0, p.size.1, cell.0, cell.1);
            }
        }
        if (cols, rows) == (self.cols, self.rows) {
            return;
        }
        self.cols = cols;
        self.rows = rows;
        if self.send_size() {
            self.refresh_status();
        }
        self.moved = true;
        self.rebuild_decor();
    }

    /// What to draw: the current window's panes, the decoration.
    fn scene_with_mouse(&mut self, cell: Option<(u16, u16)>) -> Scene<'_> {
        // Scroll positions move with output (and switching windows).
        self.update_positions();
        // A layout bigger than the window follows the cursor.
        let offset = self.view_offset();
        if offset != self.offset {
            self.offset = offset;
            self.moved = true;
            self.rebuild_decor();
        }
        // A stationary pointer can now be over different content.
        self.update_hover(cell);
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
                if is_active && !prompt && let Some((x, y)) = p.copy_cursor()
                    && x >= sx && y >= sy && x - sx < pl.view.w && y - sy < pl.view.h
                {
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
        let (x, y) = self.panes.get(&active).map_or((0, 0), |p| p.term.display_cursor(&p.rs));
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

    fn input_generation(&self) -> u64 {
        self.input_generation
    }

    /// Make a pane the active one (a click in it).
    fn select(&mut self, id: u32) {
        if self.active_pane() != Some(id) {
            self.send(&format!("select-pane -t %{id}"), Req::MaySwitch);
        }
    }

    /// Bytes straight to a pane's program (mouse reports), past tmux's
    /// key bindings.
    fn send_bytes(&mut self, id: u32, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        use std::fmt::Write;
        // send-keys would broadcast a mouse or focus report to every
        // synchronized pane. A raw, unbracketed paste targets just one.
        // Pass strings to if -F so tmux parses only the chosen branch.
        // Keep SGR coordinates readable. Escape arbitrary legacy mouse
        // bytes for the inner command, including both kinds of quotes.
        let mut raw = String::with_capacity(bytes.len() + 3);
        for &b in bytes {
            match b {
                b'0'..=b'9' | b'[' | b'<' | b';' | b'M' | b'm' | b'I' | b'O' => raw.push(b as char),
                _ => write!(raw, "\\{b:03o}").unwrap(),
            }
        }
        let name = format!("svreport-{}", &random_token()[..16]);
        self.send(&format!("if -F -t %{id} '#{{pane_synchronized}}' \
            'setb -b {name} -- \"{raw}\" ; pasteb -drS -b {name} -t %{id} ; display -p done' \
            'send -lt %{id} \"{raw}\" ; display -p done'"), Req::Paste(name));
    }

    /// Up or Down by name: tmux encodes them for the pane (send-keys
    /// without -K: past the key bindings).
    fn arrows(&mut self, id: u32, up: bool, n: usize) {
        if n > 0 {
            let names = vec![if up { "Up" } else { "Down" }; n];
            self.send(&format!("send-keys -t %{id} {}", names.join(" ")), Req::Ignore);
        }
    }

    fn expire_holds(&mut self, now: Instant) -> (bool, Option<Instant>) {
        Terminal::expire_holds(self.panes.values_mut().map(|p| &mut p.term), now)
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

    fn copy_mouse(&mut self, id: u32, ev: CopyMouse, col: u16, row: u16) {
        self.mouse_in_copy(id, ev, col, row)
    }

    fn copy_wheel(&mut self, id: u32, notches: i32) -> bool {
        self.wheel_in_copy(id, notches)
    }

    fn copy_tick(&mut self) -> Option<Instant> {
        self.copy_timers()
    }

    fn search_step(&mut self) -> bool {
        let Some((id, _)) = self.prompt.as_ref().and_then(Prompt::search) else { return false };
        match self.with_copy(id, |m, g| m.preview_step(g)).flatten() {
            Some(true) => return true,
            Some(false) => self.copy_changed(id),
            None => {}
        }
        false
    }

    /// A background window shouldn't blur another client using this session.
    fn focus_target(&self, focused: bool) -> Option<(u32, bool)> {
        if !self.styles.focus_events {
            return None;
        }
        let id = self.active_pane()?;
        self.panes.get(&id)?.term.mode(1004).then_some((id, focused || self.styles.shared))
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
        if text.is_empty() {
            return;
        }
        if !self.after_switch.is_empty() {
            self.after_switch.push(prompt::Input::Paste(text.into()));
            return;
        }
        if self.prompt.is_some() {
            self.prompt_paste(text);
            return;
        }
        self.scroll_to_bottom();
        // Pin the destination before a slow transfer. If a preceding binding
        // can still switch panes, let tmux resolve it in command order.
        let pane = if self.switch_pending() {
            None
        } else {
            self.active_pane()
        };
        self.paste_buffer(text, pane, true);
    }

    fn upload_target(&mut self, start: Box<dyn FnOnce(u32)>) {
        if !self.after_switch.is_empty() {
            self.after_switch.push(prompt::Input::Upload(start));
        } else if let Some(id) = self.active_pane() && !self.switch_pending()
            && !self.reqs.iter().any(|r| matches!(r, Req::UploadTarget(_)))
        {
            start(id);
        } else {
            // Ask in command order. A later switch may already be visible
            // by the time we process the reply.
            self.send("display-message -p '#{pane_id}'", Req::UploadTarget(start));
        }
    }

    fn paste_uploaded(&mut self, pane: u32, paths: &str) {
        if self.active_pane() == Some(pane) {
            self.scroll_to_bottom();
        }
        self.paste_buffer(paths, Some(pane), false);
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
    let _ = f.write_all(b"\n");
    let _ = f.flush();
}

#[cfg(not(feature = "bench"))]
fn log(_: &[u8], _: &[u8]) {}

