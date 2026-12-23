// Copy mode's glue: a pane's tmux copy mode (src/copymode.rs) entered,
// run, shown and left; copied text to the clipboard and a tmux buffer.
use crate::copymode::{self, CopyMode, TermGrid};
use crate::panes::{CopyMouse, Panes};
use std::cell::RefCell;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use super::proto::quote_text;
use super::{Client, Copy, Pane, Req, clipboard_set};

impl Pane {
    pub(super) fn regrid_copy(&mut self) {
        let Some(c) = self.copy.as_mut() else { return };
        c.cache.borrow_mut().clear();
        let g = TermGrid::new(&self.term, &c.cache);
        let hsize = copymode::Grid::hsize(&g);
        c.mode.regrid(&g, hsize as i64 - c.hsize as i64);
        c.hsize = hsize;
        self.term.set_scrolled(c.mode.oy as u64);
    }
}

impl Client {
    // Each copy-mode pane's position: drawn at its top right, as tmux's
    // copy mode shows it.
    pub(super) fn update_positions(&mut self) {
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

    // copy-mode [-deHMqu]: enter (or with -q leave) copy mode.
    pub(super) fn copy_mode_command(&mut self, id: u32, args: &[String]) {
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
    pub(super) fn enter_copy(&mut self, id: u32, flags: &str) {
        let opts = self.copy_opts.clone();
        let Some(p) = self.panes.get_mut(&id) else { return };
        let mut load = false;
        if p.copy.is_none() {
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
            load = !p.history && !p.term.alt_screen();
            p.copy = Some(Box::new(Copy { mode, cache, pending: Vec::new(), stale: false, hsize, deadline: None, drag_at: None, loading: load, queue: Vec::new() }));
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
    pub(super) fn copy_scroll(&mut self, id: u32, cmd: &'static str, n: u32) {
        if let Some(c) = self.panes.get_mut(&id).and_then(|p| p.copy.as_mut()) {
            if c.loading {
                c.queue.push((cmd, n));
                return;
            }
        }
        self.copy_command(id, cmd, &[], false, Some(n));
    }

    /// Leave copy mode: the pane shows what came meanwhile.
    pub(super) fn exit_copy(&mut self, id: u32) {
        let Some(p) = self.panes.get_mut(&id) else { return };
        let Some(c) = p.copy.take() else { return };
        if let Some(s) = c.mode.search_string() {
            p.last_search = Some(s.to_string());
        }
        p.term.scroll_to_bottom();
        if c.stale {
            self.seed(id);
        } else if !c.pending.is_empty() {
            p.term.write(&c.pending);
        }
        self.changed = true;
        self.update_positions();
    }

    // f with the pane's copy mode and its grid.
    pub(super) fn with_copy<R>(&mut self, id: u32, f: impl FnOnce(&mut CopyMode, &TermGrid) -> R) -> Option<R> {
        let p = self.panes.get_mut(&id)?;
        let c = p.copy.as_mut()?;
        let Copy { mode, cache, .. } = &mut **c;
        let g = TermGrid::new(&p.term, cache);
        Some(f(mode, &g))
    }

    /// Run a copy-mode command (send-keys -X `name` `args`, with -F
    /// `format` and -N `count`) on a pane in copy mode.
    pub(super) fn copy_command(&mut self, id: u32, name: &str, args: &[String], format: bool, count: Option<u32>) {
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
    pub(super) fn copy_changed(&mut self, id: u32) {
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
    pub(super) fn copy_out(&mut self, text: &str, append: bool) {
        if text.is_empty() {
            return;
        }
        clipboard_set(self.hwnd, text);
        self.new_buffer(text, append);
    }

    // The text in a new tmux buffer (or appended to the newest).
    pub(super) fn new_buffer(&mut self, text: &str, append: bool) {
        let chars: Vec<char> = text.chars().collect();
        for (i, chunk) in chars.chunks(4096).enumerate() {
            let s: String = chunk.iter().collect();
            let a = if append || i > 0 { "-a " } else { "" };
            self.send(&format!("set-buffer {a}-- {}", quote_text(&s)), Req::Ignore);
        }
    }

    // refresh-now: what the pane printed since copy mode began comes in
    // below; the view stays on its text (or at the bottom, if there).
    pub(super) fn copy_refresh(&mut self, id: u32) {
        let Some(p) = self.panes.get_mut(&id) else { return };
        let Some(c) = p.copy.as_mut() else { return };
        if c.stale {
            let history = p.history;
            c.loading = true;
            c.stale = false;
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

    /// The left button, as tmux's default bindings: a drag enters copy mode
    /// (copy-mode -M) and selects, copying on release; a double or triple
    /// click selects a word or line (entering with -H) and copies 0.3 s
    /// later; a single click does nothing.
    pub(super) fn mouse_in_copy(&mut self, id: u32, ev: CopyMouse, col: u16, row: u16) {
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
    pub(super) fn wheel_in_copy(&mut self, id: u32, notches: i32) -> bool {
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

    pub(super) fn copy_timers(&mut self) -> Option<Instant> {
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
}
