// Pane terminals: made, resized and dropped with the layouts, and seeded
// from tmux's own copy of each pane (capture-pane), history included
// when copy mode needs it.
use crate::ghostty::{self, RenderState, Terminal};
use crate::panes::Panes;
use std::cell::Cell as StdCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::time::Instant;
use super::layout::Rect;
use super::{Client, Pane, Req, Seed, clipboard_set};

impl Client {
    // Make, resize or drop pane terminals to match the windows' layouts.
    pub(super) fn sync_panes(&mut self) {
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

    pub(super) fn new_pane(&self, size: (u16, u16)) -> Pane {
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
            recent: 0,
            pausing: false,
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
    pub(super) fn seed(&mut self, id: u32) {
        self.seed_with(id, false);
    }

    // A seed, and with `history` all of tmux's history (for copy mode, as
    // tmux's reaches all of it: 100,000 lines of 195 columns came in ~155 ms
    // and take ~160 MB here; 10,000 ~40 ms and ~16 MB). Until then a pane's
    // terminal keeps no scrollback: it would go unused, and costs memory
    // and ~25% more parsing time in a flood. Wrapped lines come joined:
    // the terminal wraps them again.
    pub(super) fn seed_with(&mut self, id: u32, history: bool) {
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

    // Loaded history (~5.5 MB per 10,000 lines of a 64-column pane) is
    // kept only for the panes shown: a pane whose window goes out of view
    // drops it, and loads it again (~30 ms in tmux) if scrolled back later.
    pub(super) fn drop_hidden_history(&mut self) {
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
    pub(super) fn scroll_to_bottom(&mut self) {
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
}

// A seed's replies are in: reset the pane's terminal to the captured
// screen (the normal one first if an alternate one is up), cursor and modes;
// the history, if asked for, goes into the scrollback first.
pub(super) fn apply_seed(p: &mut Pane, state: &str, cell: (u32, u32)) {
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
