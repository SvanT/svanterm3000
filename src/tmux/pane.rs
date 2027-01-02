// Pane terminals: made, resized and dropped with the layouts, and seeded
// from tmux's own copy of each pane (capture-pane), history included
// when copy mode needs it.
use crate::ghostty::{self, RenderState, Terminal};
use crate::panes::Panes;
use std::collections::HashSet;
use super::{Client, Pane, Req, Seed, SeedPart, clipboard_set, reply_lines};

impl Pane {
    pub(super) fn copy_cursor(&self) -> Option<(u16, u16)> {
        let m = &self.copy.as_ref()?.mode;
        Some((m.cx.min(self.size.0.saturating_sub(1) as u32) as u16, m.cy as u16))
    }
}

impl Client {
    // Make, resize or drop pane terminals to match the windows' layouts.
    pub(super) fn sync_panes(&mut self, updates: Option<&super::Updates>) {
        let mut alive = HashSet::new();
        let mut todo = Vec::new();
        for (&w, win) in &self.windows {
            for &(id, r) in win.layout.iter().flat_map(|l| l.panes.iter()) {
                alive.insert(id);
                todo.push((Some(w) != self.current, id, r));
            }
        }
        self.panes.retain(|id, _| alive.contains(id));
        // tmux replies in order. Put every visible split ahead of hidden panes.
        todo.sort_by_key(|&(hidden, _, _)| hidden);
        self.deferred.clear();
        for (hidden, id, r) in todo {
            let size = (r.w.max(1), r.h.max(1));
            match self.panes.get_mut(&id) {
                Some(p) if p.size == size && !updates.is_some_and(|u| u.resized.contains(&id)) => {}
                Some(p) => {
                    p.size = size;
                    p.term.resize(size.0, size.1, self.cell.0, self.cell.1);
                    if let Some(copy) = p.copy.as_mut() {
                        // Keep the frozen view and its history locally during a
                        // drag. Reconcile with tmux once, on leaving copy mode.
                        copy.stale = true;
                        copy.pending.clear();
                        p.regrid_copy();
                    } else if !self.paused.contains_key(&id) {
                        // Keep following output locally. Reconcile rewrap once
                        // per pane after a burst, even if it ends at the old size.
                        // A capture restoring missed output must still run now.
                        if p.seeding.is_some() && !p.seed.keep_pen {
                            self.seed_with(id, false, true);
                        } else {
                            p.seeding = None;
                            p.seed = Seed::default();
                            self.resize_seeds.insert(id);
                        }
                    }
                }
                None if hidden => {
                    self.deferred.insert(id, size);
                }
                None => self.open_pane(id, size),
            }
        }
        self.resume_visible();
        if updates.is_some_and(|u| !u.visible) { return; }
        // The titles now, not at the subscription's next check (up to a
        // second): a new pane has none, a pane moved between windows is
        // made anew (tmux sends a subscription only when its value
        // changes), and pane numbers in them change with the layout.
        self.request_titles(None);
        self.changed = true;
    }

    // A Size reply can send the next size in the same read. Wait until
    // the whole read is handled, then capture visible panes first.
    pub(super) fn flush_resize_seeds(&mut self) {
        if self.resize_seeds.is_empty() || self.size_pending() { return; }
        let mut ids: Vec<_> = self.resize_seeds.drain().collect();
        ids.sort_by_key(|&id| !self.pane_shown(id));
        for id in ids {
            if self.paused.contains_key(&id) { continue; }
            if let Some(copy) = self.panes.get_mut(&id).and_then(|p| p.copy.as_mut()) {
                copy.stale = true;
            } else {
                self.seed_with(id, false, true);
            }
        }
    }

    pub(super) fn restore_deferred(&mut self, id: u32) {
        if let Some(size) = self.deferred.remove(&id) {
            self.open_pane(id, size);
        }
    }

    fn open_pane(&mut self, id: u32, size: (u16, u16)) {
        self.panes.insert(id, self.new_pane(size));
        self.seed_with(id, false, true);
        // A control client has no outer PTY to answer tmux's color queries.
        // Match the defaults in set_xterm_js_colors.
        for (code, rgb) in [(10, "ffff/ffff/ffff"), (11, "0000/0000/0000")] {
            self.send(&format!(r#"refresh-client -r "%{id}:\033]{code};rgb:{rgb}\007""#), Req::Ignore);
        }
    }

    pub(super) fn restore_window(&mut self, window: u32) {
        if self.deferred.is_empty() { return; }
        if let Some(layout) = self.windows.get(&window).and_then(|w| w.layout.as_ref()) {
            let ids: Vec<_> = layout.panes.iter().map(|&(id, _)| id).collect();
            for id in ids {
                self.restore_deferred(id);
            }
        }
    }

    pub(super) fn new_pane(&self, size: (u16, u16)) -> Pane {
        let h = self.hwnd;
        let on_hold = self.on_hold.clone();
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
                render_hold: Box::new(move |on| on_hold(on)),
                title_changed: Box::new(move || title_set.set(true)),
            },
        );
        term.resize(size.0, size.1, self.cell.0, self.cell.1);
        Pane {
            term,
            rs: RenderState::new(),
            size,
            seeding: None,
            after_capture: false,
            recent: 0,
            pausing: false,
            seed: Seed::default(),
            title: String::new(),
            gesture: ghostty::SelectionGesture::new(),
            history: false,
            last_search: None,
            copy: None,
        }
    }

    // Ask for a pane's screen (and the normal screen behind an alternate
    // one) with its cursor and modes, in one go: no output in between.
    pub(super) fn seed(&mut self, id: u32) {
        self.seed_with(id, false, false);
    }

    // A seed, and with `history` all of tmux's history (for copy mode, as
    // tmux's reaches all of it: 100,000 lines of 195 columns came in ~155 ms
    // and take ~160 MB here; 10,000 ~40 ms and ~16 MB). Until then a pane's
    // terminal keeps no scrollback: it would go unused, and costs memory
    // and ~25% more parsing time in a flood. Capture history and screen
    // together: a line can wrap across the boundary between the two.
    pub(super) fn seed_with(&mut self, id: u32, history: bool, keep_pen: bool) {
        self.resize_seeds.remove(&id);
        let Some(p) = self.panes.get_mut(&id) else { return };
        self.seed_serial += 1;
        let keep_pen = keep_pen && (p.seeding.is_none() || p.seed.keep_pen);
        p.seeding = Some(self.seed_serial);
        p.seed = Seed { keep_pen, ..Seed::default() };
        // -F marks wrapped rows and lets -N retain coloured empty cells.
        // Older tmux can join the lines itself (-J implies trimming).
        let flags = self.capture_flags;
        let opts = if flags { "-N -F" } else { "-J" };
        let start = if history { "-S - " } else { "" };
        let line = format!(
            "capture-pane -p -e {opts} -a -q -t %{id} ; capture-pane -p -e {opts} {start}-t %{id} ; capture-pane -pPC -t %{id} ; display-message -p -t %{id} '#{{alternate_on}} #{{cursor_x}} #{{cursor_y}} #{{cursor_flag}} #{{pane_width}} #{{pane_height}} #{{history_limit}} #{{pane_private_modes}} #{{cursor_shape}} #{{cursor_blinking}} #{{cursor-style}} #{{scroll_region_upper}} #{{scroll_region_lower}} #{{alternate_saved_x}} #{{alternate_saved_y}} #{{pane_tabs}} #{{insert_flag}} #{{cursor_colour}} #{{pane_fg}} #{{pane_bg}}'"
        );
        self.send(&line, Req::Seed { id, serial: self.seed_serial, history, flags, part: SeedPart::Alternate });
    }

    // Loaded history (~5.5 MB per 10,000 lines of a 64-column pane) is
    // kept only for the panes shown: a pane whose window goes out of view
    // drops it, and loads it again (~30 ms in tmux) if scrolled back later.
    pub(super) fn drop_hidden_history(&mut self) {
        let shown = self.shown();
        for (id, p) in self.panes.iter_mut() {
            if p.history && p.seeding.is_none() && p.copy.is_none() && !shown.contains(id) {
                p.term.scroll_to_bottom();
                p.term.set_scrollback(0);
                p.history = false;
            }
        }
        self.update_positions();
    }

    /// Back to the bottom (typing into the active pane).
    pub(super) fn scroll_to_bottom(&mut self) {
        let Some(id) = self.active_pane() else { return };
        if let Some(p) = self.panes.get_mut(&id) {
            if p.copy.is_none() && p.term.scrolled().0 > 0 {
                p.term.scroll_to_bottom();
                self.changed = true;
                self.update_positions();
            }
        }
    }
}

// A cursor move to each row would turn every soft wrap into a hard break.
// Let the terminal wrap naturally. tmux's SGR state also spans rows.
fn replay(v: &mut Vec<u8>, lines: &[u8], flags: bool, width: u16, pending: Option<usize>) -> Option<std::ops::Range<usize>> {
    let mut wrapped = false;
    let mut last = None;
    for (i, line) in reply_lines(lines).enumerate() {
        if i > 0 && !wrapped {
            v.extend_from_slice(b"\r\n");
        }
        let mut text = line;
        if flags && let Some(n) = line.iter().position(|&b| b == b' ') {
            wrapped = line[..n].contains(&b'W');
            text = &line[n + 1..];
        } else {
            wrapped = false;
        }
        if pending == Some(i) {
            // Save the pen at the start of the row for its final replay.
            v.extend_from_slice(b"\x1b7");
        }
        let start = v.len();
        // A resize resets tmux's tab stops but old tabs keep their widths.
        // A full row with one tab and otherwise plain ASCII tells us exactly
        // how many columns the tab occupied, even after the stops changed.
        if wrapped && text.len() <= width as usize
            && let Some(tab) = memchr::memchr(b'\t', text)
            && text[..tab].iter().chain(&text[tab + 1..]).all(|b| matches!(b, b' '..=b'~'))
        {
            v.extend_from_slice(&text[..tab]);
            v.resize(v.len() + (width as usize - text.len() + 1), b' ');
            v.extend_from_slice(&text[tab + 1..]);
        } else {
            v.extend_from_slice(text);
        }
        if pending == Some(i) {
            last = Some(start..v.len());
        }
    }
    v.extend_from_slice(b"\x1b[0m");
    if last.is_some() {
        v.extend_from_slice(b"\x1b8");
    }
    last
}

// tmux 3.8 emits overline as 5:3 at the end of a capture's SGR list.
// Use the standard 53, zero-padded to keep row offsets intact. Leave
// literal text, links and other colon parameters alone.
fn capture_overlines(mut data: &mut [u8]) {
    while let Some(i) = memchr::memmem::find(data, b"5:3m") {
        let start = data[..i].iter().rposition(|b| !matches!(b, b'0'..=b'9' | b';' | b':'));
        if matches!(data[..i].last(), Some(b'[' | b';'))
            && start.is_some_and(|j| j > 0 && &data[j-1..=j] == b"\x1b[")
        {
            data[i..i+3].copy_from_slice(b"053");
        }
        data = &mut data[i+4..];
    }
}

// A seed's replies are in: reset the pane's terminal to the captured
// screen (the normal one first if an alternate one is up), cursor and modes.
pub(super) fn apply_seed(p: &mut Pane, state: &str, cell: (u32, u32), history: bool, flags: bool, styles: &super::Styles) {
    let f: Vec<&str> = state.split(' ').collect();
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
    // tmux exposes cell styles but not the pen for subsequent writes.
    // Carry it across the snapshot if we followed the output continuously.
    let pen = seed.keep_pen.then(|| p.term.pen_sgr());
    p.term.reset();
    // tmux doesn't expose history behind an alternate screen.
    p.history = history && !alt;
    p.term.set_scrollback(if p.history { (num(6) as usize).max(1) } else { 0 });
    let mut v = Vec::with_capacity(seed.screen.len() + seed.alt.len() + 128);
    // pane_fg/bg include window styles. Those are painted separately and
    // can change on focus, so don't bake them into the terminal.
    use super::style::{Color, color};
    for (osc, index, active, inactive) in [
        (12, 17, Color::Default, Color::Default),
        (10, 18, styles.window_active.fg, styles.window.fg),
        (11, 19, styles.window_active.bg, styles.window.bg),
    ] {
        if let Some(c) = f.get(index).and_then(|s| color(s))
            && c != Color::Default && c != active && c != inactive
        {
            let rgb = super::resolve(c, &ghostty::xterm_palette(), 0);
            v.extend_from_slice(format!("\x1b]{osc};#{rgb:06x}\x07").as_bytes());
        }
    }
    // capture-pane can contain literal tabs. Install custom stops first.
    if let Some(tabs) = f.get(15) {
        let stops = tabs.split(',').filter_map(|s| s.parse::<u16>().ok()).filter(|&x| x < w);
        if !stops.clone().eq((8..w).step_by(8)) {
            v.extend_from_slice(b"\x1b[3g");
            for x in stops {
                v.extend_from_slice(format!("\x1b[{}G\x1bH", x + 1).as_bytes());
            }
            v.push(b'\r');
        }
    }
    if alt {
        // capture-pane -a keeps the shell's old height. On shrinking, tmux
        // removes rows below its saved cursor first, then scrolls just far
        // enough to keep that cursor on screen when the editor exits.
        let saved_x = f.get(13).and_then(|s| s.parse::<u16>().ok());
        let saved_y = f.get(14).and_then(|s| s.parse::<u16>().ok());
        let mut normal = seed.alt.as_slice();
        // Only -F preserves physical rows. Older tmux joins wrapped lines.
        if flags && let Some(y) = saved_y {
            let last = y.max(h.saturating_sub(1)) as usize;
            if let Some(end) = memchr::memchr_iter(b'\n', normal).nth(last) {
                normal = &normal[..=end];
            }
        }
        replay(&mut v, normal, flags, w, None);
        if let (Some(x), Some(y)) = (saved_x, saved_y) {
            v.extend_from_slice(format!("\x1b[{};{}H", y.saturating_add(1).min(h), x.saturating_add(1).min(w)).as_bytes());
        }
        v.extend_from_slice(b"\x1b[?1049h\x1b[H");
    }
    // With -F each captured line is a physical row, including any history.
    let pending = (flags && cx == w as u32 && cy < h as u32)
        .then(|| memchr::memchr_iter(b'\n', &seed.screen).count().saturating_sub(h as usize) + cy as usize);
    let wrap_row = replay(&mut v, &seed.screen, flags, w, pending);
    capture_overlines(&mut v);
    // tmux reports zero-based margins and an absolute cursor. Both DECSTBM
    // and origin mode home the cursor, so position it after restoring them.
    let mut row = cy;
    if let (Some(top), Some(bottom)) = (f.get(11).and_then(|s| s.parse::<u32>().ok()), f.get(12).and_then(|s| s.parse::<u32>().ok()))
        && top < bottom && bottom < h as u32
    {
        v.extend_from_slice(format!("\x1b[{};{}r", top + 1, bottom + 1).as_bytes());
        if modes.contains(&6) {
            row = cy.saturating_sub(top);
        }
    }
    // capture-pane only supplies cells. Restore DECSCUSR even if the
    // editor hasn't changed mode since we attached or resized the pane.
    let mut shape = f.get(8).copied().unwrap_or("default");
    let mut blink = f.get(9) == Some(&"1");
    if shape == "default" {
        let style = f.get(10).copied().unwrap_or("default");
        blink |= style.starts_with("blinking-");
        shape = style.trim_start_matches("blinking-");
    }
    let steady = match shape {
        "bar" => 6,
        "underline" => 4,
        _ => 2,
    };
    v.extend_from_slice(format!("\x1b[{} q", steady - i32::from(blink)).as_bytes());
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
    if let Some(text) = wrap_row {
        // CUP clamps to the last cell and clears pending wrap. Printing the
        // full row leaves the next character ready to wrap naturally.
        v.extend_from_slice(format!("\x1b[{};1H", row + 1).as_bytes());
        v.extend_from_within(text);
        v.extend_from_slice(b"\x1b[0m");
    } else {
        v.extend_from_slice(format!("\x1b[{};{}H", row + 1, cx + 1).as_bytes());
    }
    if f.get(16) == Some(&"1") {
        v.extend_from_slice(b"\x1b[4h");
    }
    if let Some(pen) = pen {
        v.extend_from_slice(pen.as_bytes());
    }
    // Restore the unfinished escape last, so the next live bytes finish it.
    // -C keeps embedded newlines out of the control protocol's framing.
    let pending = seed.pending.strip_suffix(b"\n").unwrap_or(&seed.pending);
    p.after_capture = pending.is_empty();
    v.extend_from_slice(&super::proto::unescape(pending));
    // Free the capture before the terminal allocates scrollback.
    drop(seed);
    p.term.write(&v);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::panes::CopyMouse;
    use std::rc::Rc;
    use std::time::Instant;

    fn client() -> Client {
        let mut c = Client::new(0, 10, 7, (8, 16), Rc::new(|_| {}));
        c.reply(Req::CaptureOptions, false, b"capture-pane (capturep) [-aCeFHIJLMNpPqRT]\n".to_vec());
        let p = c.new_pane((10, 6));
        c.panes.insert(1, p);
        c
    }

    fn block(c: &mut Client, body: &str) {
        c.feed(format!("%begin 1 1 1\n{body}%end 1 1 1\n").as_bytes());
    }

    fn finish_seed(c: &mut Client, state: &str) {
        block(c, "\n"); // No incomplete escape.
        block(c, state);
    }

    #[test]
    fn pane_cell_pixels_change_without_a_layout_change() {
        let mut c = client();
        c.panes.get_mut(&1).unwrap().term.write(b"1234567890");
        c.resize(10, 7, (12, 24));
        assert!(c.take_out().is_empty());
        let t = &mut c.panes.get_mut(&1).unwrap().term;
        assert_eq!(t.pixels(), (120, 144));
        t.write(b"X");
        assert_eq!(t.cursor(), (1, 1)); // wrap still pending after the DPI change
    }

    #[test]
    fn resize_sends_latest_grid_after_reply_or_reconnect() {
        let mut c = client();
        c.resize(20, 10, (8, 16));
        assert!(c.take_out().starts_with(b"refresh-client -C 20x9\n"));
        c.resize(30, 12, (8, 16));
        c.resize(40, 14, (8, 16));
        assert!(c.take_out().is_empty());
        block(&mut c, "");
        assert!(c.take_out().starts_with(b"refresh-client -C 40x13\n"));
        block(&mut c, "status\n");
        c.resize(50, 16, (8, 16));
        c.resize(40, 14, (8, 16));
        block(&mut c, "");
        assert!(c.take_out().is_empty());
        c.resize(60, 18, (8, 16));
        c.resize(70, 20, (8, 16));
        c.started();
        assert!(c.take_out().starts_with(b"refresh-client -C 70x19\n"));
    }

    #[test]
    fn resize_captures_after_the_last_size_reply_even_without_another_layout() {
        let mut c = client();
        c.reply(Req::Windows, false, b"@0 1 %1 abcd,10x6,0,0,1\n".to_vec());
        c.resize(20, 7, (8, 16));
        c.resize(30, 7, (8, 16));
        c.take_out();
        block(&mut c, ""); // first size acknowledged, second sent
        assert!(c.take_out().starts_with(b"refresh-client -C 30x6"));
        block(&mut c, "status\n");
        c.feed(b"%layout-change @0 a,20x6,0,0,1 a,20x6,0,0,1 *\n%output %1 \\033[31mhello\n");
        c.feed(b"%layout-change @0 b,30x6,0,0,1 b,30x6,0,0,1 *\n");
        assert!(c.take_out().is_empty());
        assert_eq!(c.panes[&1].term.cursor(), (5, 0));
        block(&mut c, "");
        let sent = String::from_utf8(c.take_out()).unwrap();
        assert!(sent.starts_with("capture-pane") && sent.lines().count() == 1);
        block(&mut c, "status\n");
        block(&mut c, "");
        block(&mut c, "- final\n");
        finish_seed(&mut c, "0 5 0 1 30 6 2000 7,25\n");
        let term = &c.panes[&1].term;
        assert_eq!(term.read_row(0, 30).text(0), crate::copymode::Text::Char('f'));
        assert!(!term.pen_sgr().is_empty());
        assert!(c.reqs.is_empty());
    }

    #[test]
    fn history_load_supersedes_a_deferred_resize_capture() {
        let mut c = client();
        c.reply(Req::Windows, false, b"@0 1 %1 abcd,10x6,0,0,1\n".to_vec());
        c.resize(20, 7, (8, 16));
        c.take_out();
        c.feed(b"%layout-change @0 a,20x6,0,0,1 a,20x6,0,0,1 *\n");
        assert!(c.take_out().is_empty());
        c.enter_copy(1, "");
        assert!(String::from_utf8(c.take_out()).unwrap().contains("-S - "));
        block(&mut c, "");
        assert!(c.take_out().is_empty());
        assert!(c.resize_seeds.is_empty());
    }

    #[test]
    fn window_burst_refreshes_once_per_read() {
        let mut c = client();
        c.feed(b"%window-add @1\n%window-add @2\n%window-close @1\n%window-renamed @2 final\n");
        let sent = String::from_utf8(c.take_out()).unwrap();
        assert_eq!(sent.lines().count(), 2);
        assert!(sent.starts_with("list-windows ") && sent.contains("status-format"));
        // A later read can postdate the query even with its reply in flight.
        c.feed(b"%window-close @2\n");
        assert_eq!(c.take_out(), sent.as_bytes());
    }

    #[test]
    fn layout_burst_recaptures_once_even_at_original_size() {
        let mut c = client();
        c.reply(Req::Windows, false, b"@0 1 %1 abcd,10x6,0,0,1\n".to_vec());
        let narrow = "%layout-change @0 a,8x6,0,0,1 a,8x6,0,0,1 *\n";
        let original = "%layout-change @0 abcd,10x6,0,0,1 abcd,10x6,0,0,1 *\n";
        c.feed(format!("{narrow}{narrow}{original}").as_bytes());
        assert_eq!(c.panes[&1].size, (10, 6));
        let sent = String::from_utf8(c.take_out()).unwrap();
        assert_eq!(sent.lines().count(), 1);
        assert!(sent.starts_with("capture-pane"));
        c.feed(original.as_bytes());
        assert!(c.take_out().is_empty());
    }

    #[test]
    fn layout_burst_stops_at_output_and_ignores_reply_text() {
        let mut c = client();
        c.reply(Req::Windows, false, b"@0 1 %1 abcd,10x6,0,0,1\n".to_vec());
        c.feed(b"%layout-change @0 a,8x6,0,0,1 a,8x6,0,0,1 *\n%output %1 new\n\
                 %layout-change @0 b,9x6,0,0,1 b,9x6,0,0,1 *\n");
        assert_eq!(String::from_utf8(c.take_out()).unwrap().lines().count(), 1);
        assert!(c.panes[&1].seed.keep_pen);
        assert_eq!(c.panes[&1].term.cursor(), (3, 0));
        block(&mut c, "%layout-change @0 c,5x6,0,0,1 c,5x6,0,0,1 *\n");
        assert_eq!(c.panes[&1].size, (9, 6));
        assert!(c.take_out().is_empty());
    }

    #[test]
    fn attach_waits_for_capture_flags_and_seeds_visible_window_first() {
        let mut c = Client::new(0, 10, 7, (8, 16), Rc::new(|_| {}));
        c.started();
        let initial = String::from_utf8(c.take_out()).unwrap();
        c.feed(b"%session-changed $0 cc\n%window-add @0\n%window-renamed @0 a\n%window-renamed @1 b\n");
        c.feed(b"%layout-change @0 abcd,10x6,0,0,1 abcd,10x6,0,0,1 *\n%window-pane-changed @1 %2\n");
        assert!(c.take_out().is_empty());
        while !matches!(c.reqs.front(), Some(Req::Windows)) {
            let reply = match c.reqs.front().unwrap() {
                Req::CaptureOptions => "capture-pane (capturep) [-aCeFHIJLMNpPqRT]\n",
                _ => "",
            };
            block(&mut c, reply);
        }
        block(&mut c, "@0 0 %1 abcd,10x6,0,0,1\n@1 1 %2 abcd,10x6,0,0,2\n");
        let out = String::from_utf8(c.take_out()).unwrap();
        let seeds: Vec<_> = out.lines().filter(|l| l.starts_with("capture-pane")).collect();
        assert_eq!(seeds.len(), 2);
        assert!(seeds[0].starts_with("capture-pane -p -e -N -F -a -q -t %2 "));
        assert!(seeds[1].starts_with("capture-pane -p -e -N -F -a -q -t %1 "));
        assert!(!(initial + &out).contains("pane-border-format")); // titles disabled
    }

    #[test]
    fn attach_defers_distant_panes_until_output_or_selection() {
        let mut c = client();
        c.feed(b"%session-changed $0 cc\n");
        // Sparse indices in tab order, with the current window at the end.
        c.reply(Req::Windows, false, b"@9 0 %1 abcd,10x6,0,0,1\n@2 0 %2 abcd,10x6,0,0,2\n\
            @8 0 %3 abcd,10x6,0,0,3\n@5 0 %4 abcd,10x6,0,0,4\n@0 1 %5 abcd,10x6,0,0,5\n".to_vec());
        assert_eq!(c.panes.len(), 3);
        assert!(c.panes.contains_key(&1) && c.panes.contains_key(&4) && c.panes.contains_key(&5));
        c.take_out();
        c.feed(b"%layout-change @2 abcd,11x6,0,0,2 abcd,11x6,0,0,2 *\n");
        assert!(c.take_out().is_empty());
        c.feed(b"%extended-output %3 0 : background\n%extended-output %3 0 : more\n");
        let out = String::from_utf8(c.take_out()).unwrap();
        assert_eq!(out.lines().filter(|l| l.starts_with("capture-pane ")).count(), 1);
        assert!(out.contains("-t %3"));
        c.feed(b"%session-window-changed $0 @2\n");
        assert_eq!(c.panes[&2].size, (11, 6));
        assert!(c.take_out().starts_with(b"capture-pane"));
        assert!(c.deferred.is_empty());
        c.feed(b"%session-window-changed $0 @8\n");
        assert!(!String::from_utf8(c.take_out()).unwrap().contains("capture-pane"));
    }

    #[test]
    fn hidden_seed_updates_terminal_without_a_draw() {
        let mut c = client();
        c.seed(1);
        drop(c.scene());
        block(&mut c, "");
        block(&mut c, "- ready\n");
        finish_seed(&mut c, "0 5 0 1 10 6 1000\n");
        assert_eq!(c.panes[&1].term.cursor(), (5, 0));
        assert!(!c.changed());
    }

    #[test]
    fn interrupted_escape_resumes_after_the_capture() {
        let mut c = client();
        c.seed(1);
        assert!(String::from_utf8(c.take_out()).unwrap().contains("capture-pane -pPC -t %1"));
        block(&mut c, "");
        block(&mut c, "- \n");
        block(&mut c, "\\033]8;;https://example.com/\n");
        block(&mut c, "0 0 0 1 10 6 2000 7,25\n");
        c.feed(b"%output %1 a\\033\\134link\\033]8;;\\007\n");
        let t = &c.panes[&1].term;
        assert_eq!(t.link_at(0, 0, 10).as_deref(), Some("https://example.com/a"));
        assert_eq!(t.cursor(), (4, 0));
    }

    #[test]
    fn only_a_split_at_the_capture_boundary_needs_another_snapshot() {
        let mut c = client();
        c.seed(1);
        c.take_out();
        block(&mut c, "");
        block(&mut c, "- \n");
        finish_seed(&mut c, "0 0 0 1 10 6 2000 7,25\n");
        c.feed(b"%output %1 \x8c\x8d\n");
        assert!(c.take_out().starts_with(b"capture-pane"));
        block(&mut c, "");
        block(&mut c, "X 🌍\n");
        finish_seed(&mut c, "0 2 0 1 10 6 2000 7,25\n");
        c.feed(b"%output %1 \xf0\x9f\n%output %1 \x8c\x8d\n");
        assert!(c.take_out().is_empty());
        assert_eq!(c.panes[&1].term.cursor(), (4, 0));
    }

    #[test]
    fn title_changes_during_a_request_refresh_once_more() {
        let mut c = client();
        c.reply(Req::Windows, false, b"@0 1 %1 abcd,10x6,0,0,1\n".to_vec());
        c.feed(b"%output %1 \\033]2;off\\007\n");
        assert!(c.take_out().is_empty());
        c.titles = super::super::Titles::Top;
        c.feed(b"%output %1 \\033]2;first\\007\n");
        assert!(c.take_out().starts_with(b"display-message -p -t %1 "));
        c.feed(b"%output %1 \\033]2;second\\007\n%output %1 \\033]2;third\\007\n");
        assert!(c.take_out().is_empty());
        block(&mut c, "%1 first\n");
        assert!(c.take_out().starts_with(b"list-panes -F "));
        block(&mut c, "%1 third\n");
        assert_eq!(c.panes[&1].title, "third");
        assert!(c.reqs.is_empty());
    }

    #[test]
    fn failed_capture_leaves_next_reply_aligned() {
        for stage in 0..4 {
            for gone in [false, true] {
                let mut c = client();
                c.seed(1);
                c.refresh_status();
                if gone {
                    c.panes.remove(&1);
                }
                for _ in 0..stage {
                    block(&mut c, "- partial\n");
                }
                c.feed(b"%begin 1 2 1\ncan't find pane: %1\n%error 1 2 1\n");
                block(&mut c, "ready\n");
                assert_eq!(c.status, "ready");
                assert!(c.reqs.is_empty());
                if let Some(p) = c.panes.get(&1) {
                    assert_eq!(p.seeding, None);
                    assert!(p.seed.alt.is_empty() && p.seed.screen.is_empty());
                }
            }
        }
    }

    #[test]
    fn old_capture_cannot_finish_new_history_load() {
        let mut c = client();
        c.seed(1);
        // Zoom hides the pane and unzoom creates it again with the same id.
        c.panes.insert(1, c.new_pane((10, 6)));
        c.seed(1);
        c.enter_copy(1, "e");
        c.copy_scroll(1, "scroll-up", 5);
        for _ in 0..2 {
            block(&mut c, "");
            block(&mut c, "- old\n");
            finish_seed(&mut c, "0 3 0 1 10 6 2000 7,25\n");
        }
        assert!(c.panes[&1].copy.as_ref().unwrap().loading);
        block(&mut c, "");
        block(&mut c, &"- history\n".repeat(26));
        finish_seed(&mut c, "0 0 5 1 10 6 2000 7,25\n");
        assert_eq!(c.panes[&1].term.scrolled(), (5, 20));
        assert!(c.reqs.is_empty());
    }

    #[test]
    fn leaving_before_history_arrives_does_not_cache_it_offscreen() {
        for leave in [false, true] {
            let mut c = client();
            c.feed(b"%session-changed $0 cc\n%layout-change @1 abcd,10x6,0,0,1 abcd,10x6,0,0,1 *\n%session-window-changed $0 @1\n");
            block(&mut c, "status\n");
            assert!(c.pane_shown(1));
            c.enter_copy(1, "");
            if leave {
                c.exit_copy(1);
            }
            c.feed(b"%session-window-changed $0 @2\n");
            block(&mut c, "");
            block(&mut c, &"- history\n".repeat(106));
            finish_seed(&mut c, "0 0 5 1 10 6 2000 7,25\n");
            let p = &c.panes[&1];
            assert_eq!(p.history, !leave);
            assert_eq!(p.term.scrolled().1, if leave { 0 } else { 100 });
            assert_eq!(p.term.read_row(p.term.scrolled().1 as u32, 10).text(0), crate::copymode::Text::Char('h'));
        }
    }

    #[test]
    fn hidden_flood_waits_for_visibility_and_resumes_once() {
        let mut c = client();
        c.feed(b"%session-changed $0 cc\n");
        c.panes.insert(2, c.new_pane((10, 6)));
        c.reply(Req::Windows, false, b"@0 1 %1 abcd,10x6,0,0,1\n@1 0 %2 abcd,10x6,0,0,2\n".to_vec());
        c.feed(b"%extended-output %2 0 : quiet\n");
        assert!(c.take_out().is_empty());
        c.panes.get_mut(&2).unwrap().recent = super::super::HIDDEN_FLOOD_BYTES;
        c.lagging(2, 0);
        c.lagging(2, 100);
        assert_eq!(c.take_out(), b"refresh-client -A '%2:pause'\n");
        block(&mut c, "");
        c.feed(b"%pause %2\n");
        assert!(c.take_out().starts_with(b"refresh-client -B 'svpaused2:"));
        block(&mut c, "");
        c.feed(b"%layout-change @1 abcd,11x6,0,0,2 abcd,11x6,0,0,2 *\n");
        assert!(c.take_out().is_empty());
        c.feed(b"%session-window-changed $0 @1\n");
        let sent = String::from_utf8(c.take_out()).unwrap();
        assert!(sent.starts_with("refresh-client -B svpaused2\nrefresh-client -A '%2:continue'\ncapture-pane"));
        assert!(c.paused.is_empty());
        block(&mut c, "");
        block(&mut c, "");
        block(&mut c, "");
        block(&mut c, "- ready\n");
        finish_seed(&mut c, "0 5 0 1 11 6 2000 7,25\n");
        c.feed(b"%extended-output %2 90 : !\n");
        assert_eq!(c.panes[&2].term.cursor(), (6, 0));
        assert!(c.take_out().is_empty());
    }

    #[test]
    fn hidden_flood_resumes_after_a_quiet_interval() {
        let mut c = client();
        c.feed(b"%session-changed $0 cc\n%session-window-changed $0 @0\n");
        c.take_out();
        c.feed(b"%pause %1\n");
        assert!(c.take_out().starts_with(b"refresh-client -B 'svpaused1:"));
        c.feed(b"%subscription-changed svpaused1 $0 @1 1 %1 : 90 1000\n");
        c.feed(b"%subscription-changed svpaused1 $0 @1 1 %1 : 91 1001\n");
        assert!(c.take_out().is_empty());
        c.feed(b"%subscription-changed svpaused1 $0 @1 1 %1 : 91 1002\n");
        assert!(c.take_out().starts_with(b"refresh-client -B svpaused1\nrefresh-client -A '%1:continue'\ncapture-pane"));
        assert!(c.paused.is_empty());
        c.feed(b"%subscription-changed svpaused1 $0 @1 1 %1 : 91 1003\n");
        assert!(c.take_out().is_empty());
    }

    #[test]
    fn old_burst_does_not_pause_the_first_echo_after_idle() {
        let mut c = client();
        c.panes.get_mut(&1).unwrap().recent = 1 << 20;
        c.decayed -= std::time::Duration::from_secs(10);
        c.feed(b"%extended-output %1 90 : x\n");
        assert!(c.take_out().is_empty());
    }

    #[test]
    fn delayed_output_only_pauses_its_own_busy_pane() {
        let mut c = client();
        c.panes.insert(2, c.new_pane((10, 6)));
        c.panes.get_mut(&1).unwrap().recent = 1 << 20;
        c.lagging(2, 100);
        assert!(c.take_out().is_empty());
        c.panes.get_mut(&2).unwrap().recent = 1 << 17;
        c.lagging(2, 100);
        assert_eq!(c.take_out(), b"refresh-client -A '%2:pause'\n");
    }

    #[test]
    fn resize_and_pause_keep_copy_history() {
        for resize_early in [false, true] {
            let mut c = client();
            c.enter_copy(1, "");
            c.take_out();
            let resize = b"%layout-change @0 abcd,11x6,0,0,1 abcd,11x6,0,0,1 *\n";
            if resize_early {
                c.feed(resize);
            }
            block(&mut c, "");
            block(&mut c, &"- history\n".repeat(106));
            finish_seed(&mut c, "0 0 5 1 10 6 2000 7,25\n");
            c.copy_scroll(1, "scroll-up", 40);
            if !resize_early {
                c.feed(resize);
            }
            c.feed(b"%pause %1\n");
            let p = &c.panes[&1];
            assert_eq!(p.size, (11, 6));
            assert_eq!(p.term.scrolled(), (40, 100));
            assert_eq!(p.copy.as_ref().unwrap().hsize, 100);
            let sent = String::from_utf8(c.take_out()).unwrap();
            assert!(!sent.contains("capture-pane"));
            assert!(sent.contains("%1:continue"));
            c.exit_copy(1);
            let sent = String::from_utf8(c.take_out()).unwrap();
            assert!(sent.starts_with("capture-pane"));
            assert!(!sent.contains("-S -"));
        }
    }

    #[test]
    fn window_changes_only_follow_the_attached_session() {
        let mut c = client();
        c.feed(b"%session-changed $0 cc\n%session-window-changed $0 @1\n");
        assert_eq!(c.current, Some(1));
        c.feed(b"%session-window-changed $1 @2\n%unlinked-window-add @2\n");
        assert_eq!(c.current, Some(1));
        c.feed(b"%session-changed $1 other\n%session-window-changed $1 @2\n");
        assert_eq!(c.current, Some(2));
    }

    #[test]
    fn exit_captured_alternate_screen_allows_scrollback() {
        for mode in [47, 1047, 1049] {
            let mut c = client();
            c.seed(1);
            block(&mut c, "- normal\n");
            block(&mut c, "- editor\n");
            finish_seed(&mut c, "1 0 0 1 10 6 2000 7,25 bar 0 default\n");
            assert!(!c.can_scroll(1));
            c.feed(format!("%output %1 \\033[?{mode}l\n").as_bytes());
            assert!(c.can_scroll(1), "exit mode {mode}");
        }
    }

    #[test]
    fn captured_overlines_only_change_sgr() {
        let mut bytes = *b"\x1b[5:3m[5:3m ;5:3m\x1b[1;4:3;5:3m\x1b[38:5:3m";
        capture_overlines(&mut bytes);
        assert_eq!(&bytes, b"\x1b[053m[5:3m ;5:3m\x1b[1;4:3;053m\x1b[38:5:3m");
    }

    #[test]
    fn capture_restores_cursor_behind_alternate_screen() {
        let mut c = client();
        c.seed(1);
        block(&mut c, "- normal\n- \n- \n- \n- \n- \n");
        block(&mut c, "- editor\n- \n- \n- \n- \n- \n");
        finish_seed(&mut c, "1 6 0 1 10 6 2000 7,25 block 0 default 0 5 5 2 8\n");
        c.feed(b"%output %1 \\033[?1049l!\n");
        assert_eq!(c.panes[&1].term.cursor(), (6, 2));
    }

    #[test]
    fn smaller_editor_keeps_the_saved_shell_cursor_and_surrounding_rows() {
        for (saved, top, row) in [(0, '0', 0), (3, '0', 3), (7, '4', 3), (9, '6', 3)] {
            let mut c = client();
            c.seed(1);
            block(&mut c, "- 0\n- 1\n- 2\n- 3\n- 4\n- 5\n- 6\n- 7\n- 8\n- 9\n");
            block(&mut c, "- editor\n- \n- \n- \n");
            finish_seed(&mut c, &format!("1 6 0 1 10 4 2000 7,25 block 0 default 0 3 1 {saved} 8\n"));
            c.feed(b"%output %1 \\033[?1049l!\n");
            let term = &c.panes[&1].term;
            assert_eq!(term.read_row(0, 10).text(0), crate::copymode::Text::Char(top));
            assert_eq!(term.cursor(), (2, row));
        }
    }

    #[test]
    fn resize_keeps_the_latest_pen_including_a_reset() {
        for interrupted in [false, true] {
            let mut c = client();
            c.feed(b"%output %1 \\033[1;3;4:3;38;2;12;23;34;48;5;99;58;5;2m\n");
            let before = c.panes[&1].term.pen_sgr();
            assert!(!before.is_empty());
            c.seed_with(1, false, true);
            if interrupted {
                c.feed(b"%output %1 \\033[0m\n");
            }
            block(&mut c, "");
            block(&mut c, "- ABD\n");
            finish_seed(&mut c, "0 2 0 1 10 6 2000 7,25 block 0 default 0 5 0 0 8 1 none default default\n");
            c.feed(b"%output %1 C\n");
            let term = &c.panes[&1].term;
            assert_eq!(term.read_row(0, 10).text(3), crate::copymode::Text::Char('D'));
            assert_eq!(term.pen_sgr(), if interrupted { String::new() } else { before });
        }
    }

    #[test]
    fn editor_redraw_during_attach_sets_the_style_for_the_next_write() {
        let mut c = client();
        c.reply(Req::Windows, false, b"@0 1 %2 abcd,10x6,0,0,2\n".to_vec());
        c.feed(b"%output %2 \\033[?1049h\\033[48;2;20;22;27mhello\n");
        let pen = c.panes[&2].term.pen_sgr();
        assert!(!pen.is_empty());
        block(&mut c, "- shell\n");
        block(&mut c, "- hello\n");
        finish_seed(&mut c, "1 5 0 1 10 6 2000 7,25\n");
        c.feed(b"%output %2 i\n");
        let term = &c.panes[&2].term;
        assert_eq!(term.pen_sgr(), pen);
        assert_eq!(term.cursor(), (6, 0));
        assert_eq!(term.read_row(0, 10).text(5), crate::copymode::Text::Char('i'));
    }

    #[test]
    fn cursor_color_after_attach_change_and_reset() {
        let mut c = client();
        c.seed(1);
        block(&mut c, "");
        block(&mut c, "- \n");
        finish_seed(&mut c, "0 0 0 1 10 6 2000 7,25 bar 0 default 0 5 0 0 8 0 #fa8500 default default\n");
        let p = c.panes.get_mut(&1).unwrap();
        let mut fonts = crate::font::Fonts::new(144, None).unwrap();
        let mut r = crate::render::Renderer::in_memory();
        r.resize(10 * fonts.cell_w, 6 * fonts.cell_h);
        for (bytes, color) in [
            (b"".as_slice(), 0xfa8500),
            (b"\x1b]12;#123456\x07", 0x123456),
            (b"\x1b[2 q", 0x123456),
            (b"\x1b]112\x07", 0xffffff),
        ] {
            p.term.write(bytes);
            r.draw(&p.term, &mut p.rs, &mut fonts, None, false);
            assert_eq!(r.read().unwrap()[0], color);
        }
    }

    #[test]
    fn capture_restores_tab_stops() {
        for (tabs, x) in [("4,7", 4), ("", 9), ("8", 8)] {
            let mut c = client();
            c.seed(1);
            block(&mut c, "");
            block(&mut c, "- \n");
            finish_seed(&mut c, &format!("0 0 0 1 10 6 2000 7,25 block 0 default 0 5 0 0 {tabs}\n"));
            c.feed(b"%output %1 \\011\n");
            assert_eq!(c.panes[&1].term.cursor(), (x, 0));
        }
    }

    #[test]
    fn captured_links_only_join_soft_wraps() {
        let mut c = client();
        c.seed(1);
        block(&mut c, "");
        block(&mut c, "W https://ex\nW ample.org/\n- path\n- /next\n- \n- \n");
        finish_seed(&mut c, "0 5 3 1 10 6 2000 7,25 block 0 default 0 5 0 0 8\n");
        let t = &c.panes[&1].term;
        for row in 0..3 {
            assert_eq!(t.link_at(1, row, 10).as_deref(), Some("https://example.org/path"));
        }
        assert_eq!(t.link_at(1, 3, 10), None);
    }

    #[test]
    fn wrapped_tab_keeps_its_width_after_resize() {
        let mut c = client();
        c.seed(1);
        block(&mut c, "");
        block(&mut c, "WX \tabcdef\n- ghi\n- \n- \n- \n- \n");
        finish_seed(&mut c, "0 3 1 1 10 6 2000 7,25 block 0 default 0 5 0 0 8\n");
        let t = &c.panes[&1].term;
        assert_eq!(t.read_row(0, 10).text(4), crate::copymode::Text::Char('a'));
        assert_eq!(t.read_row(1, 10).text(0), crate::copymode::Text::Char('g'));
        assert!(t.read_row(0, 10).wrapped);
        assert!(!t.read_row(1, 10).wrapped);
    }

    #[test]
    fn capture_restores_pending_wrap() {
        let mut c = client();
        c.seed(1);
        block(&mut c, "");
        block(&mut c, "- 1234567890\n- \n- \n- \n- \n- \n");
        finish_seed(&mut c, "0 10 0 1 10 6 2000 7,25 block 0 default 0 5 0 0 8\n");
        c.feed(b"%output %1 X\n");
        assert_eq!(c.panes[&1].term.cursor(), (1, 1));
    }

    #[test]
    fn capture_restores_margins_and_cursor() {
        let mut c = client();
        for (modes, origin) in [("7,25", false), ("6,7,25", true)] {
            c.seed(1);
            assert!(String::from_utf8(c.take_out()).unwrap().contains("#{scroll_region_upper} #{scroll_region_lower}"));
            block(&mut c, "");
            block(&mut c, "- a\n- b\n- c\n- d\n- e\n- f\n");
            finish_seed(&mut c, &format!("0 2 3 1 10 6 2000 {modes} block 0 default 1 3\n"));
            assert_eq!(c.panes[&1].term.cursor(), (2, 3));
            c.feed(b"%output %1 \\012\n");
            assert_eq!(c.panes[&1].term.cursor(), (2, 3));
            c.feed(b"%output %1 \\033[H\n");
            assert_eq!(c.panes[&1].term.cursor(), (0, u16::from(origin)));
        }
    }

    #[test]
    fn link_hover_follows_panning_and_window_switches() {
        let mut c = client();
        c.resize(5, 4, (8, 16));
        c.feed(b"%session-changed $0 cc\n%layout-change @0 - abcd,10x6,0,0,1 *\n%session-window-changed $0 @0\n%window-pane-changed @0 %1\n");
        c.feed(b"%output %1 \\033[6;1Hhttp://abc\\033[H\n");
        let mouse = Some((1, 2));
        assert_eq!(c.scene_with_mouse(mouse).panes[0].hover, None);
        c.feed(b"%output %1 \\033[6;9H\n");
        assert_eq!(c.scene_with_mouse(mouse).panes[0].hover, Some((2, 0, 9)));
        c.feed(b"%layout-change @1 - abcd,10x6,0,0,2 *\n%session-window-changed $0 @1\n%window-pane-changed @1 %2\n");
        assert_eq!(c.scene_with_mouse(mouse).panes[0].hover, None);
        c.feed(b"%session-window-changed $0 @0\n");
        assert_eq!(c.scene_with_mouse(mouse).panes[0].hover, Some((2, 0, 9)));
    }

    #[test]
    fn smaller_client_pans_to_cursor_without_exposing_blank_edges() {
        let mut c = client();
        c.resize(5, 4, (8, 16)); // 5x3 cells plus the status line
        c.reply(Req::Windows, false, b"@0 1 %1 abcd,10x6,0,0,1\n".to_vec());
        c.panes.get_mut(&1).unwrap().term.write(b"\x1b[6;1H12345678");
        drop(c.scene());
        let r = c.pane_rect(1).unwrap();
        assert_eq!(r.first(), (5, 3));
        assert_eq!(r.cell(4, 2), (9, 5));
        assert!(c.pane_at(4, 2).is_some());

        c.feed(b"%output %1 \\033[?2026h\\033[H\n");
        drop(c.scene());
        assert_eq!(c.pane_rect(1).unwrap().first(), (5, 3));
        c.feed(b"%output %1 \\033[?2026l\n");
        drop(c.scene());
        assert_eq!(c.pane_rect(1).unwrap().first(), (0, 0));
        c.feed(b"%output %1 \\033[6;9H\n");
        drop(c.scene());

        c.panes.get_mut(&1).unwrap().history = true;
        c.enter_copy(1, "");
        c.copy_command(1, "cursor-left", &[], false, Some(2));
        assert_eq!(c.scene().cursor, Some((1, 2))); // stay put while in view
        c.copy_command(1, "start-of-line", &[], false, None);
        assert_eq!(c.scene().cursor, Some((0, 2)));
        c.exit_copy(1);
        drop(c.scene());
        assert_eq!(c.pane_rect(1).unwrap().first(), (5, 3));
    }

    #[test]
    fn synchronized_frames_survive_split_reads_and_back_to_back_updates() {
        let mut c = client();
        c.resize(21, 7, (8, 16));
        c.panes.insert(2, c.new_pane((10, 6)));
        c.reply(Req::Windows, false, b"@0 1 %1 abcd,21x6,0,0{10x6,0,0,1,10x6,11,0,2}\n".to_vec());
        let mut fonts = crate::font::Fonts::new(144, None).unwrap();
        let mut r = crate::render::Renderer::in_memory();
        r.resize(21 * fonts.cell_w, 7 * fonts.cell_h);
        let mut draw = |c: &mut Client, full| {
            r.draw_scene(&mut c.scene(), &mut fonts, full);
            r.read().unwrap()
        };
        // Reference frames with the cursor hidden so only text changes.
        c.feed(b"%output %1 \\033[?25l\n%output %2 X\n");
        let x = draw(&mut c, true);
        c.feed(b"%output %1 A\n");
        let a = draw(&mut c, true);
        c.feed(b"%output %1 \\033[2;1HB\\033[3;1HC\n");
        let abc = draw(&mut c, true);
        assert!(x != a && a != abc);
        c.feed(b"%output %1 \\033[2J\\033[H\n%output %2 \\033[2J\\033[H\n");
        draw(&mut c, true);
        for byte in b"%output %1 \\033[?20\n%output %1 26hA\n" {
            c.feed(std::slice::from_ref(byte));
        }
        c.feed(b"%output %2 X\n");
        assert!(draw(&mut c, false) == x);
        c.feed(b"%output %1 \\033[2;1H\n");
        assert!(!c.changed());
        assert!(draw(&mut c, true) == x);
        c.feed(b"%output %1 \\033[?2026l\\033[?2026hB\n");
        assert!(c.changed());
        assert!(draw(&mut c, false) == a);
        c.feed(b"%output %1 \\033[?2026l\n%output %1 \\033[?2026h\\033[3;1HC\\033[?2026l\n");
        assert!(draw(&mut c, false) == abc);
    }

    #[test]
    fn synchronized_panes_expire_independently() {
        let mut c = client();
        c.panes.insert(2, c.new_pane((10, 6)));
        c.feed(b"%output %1 \\033[?2026hA\n");
        let (expired, first) = c.expire_holds(Instant::now());
        assert!(!expired);
        let first = first.unwrap();
        c.feed(b"%output %2 \\033[?2026hB\n");
        assert_eq!(c.expire_holds(first - std::time::Duration::from_millis(1)), (false, Some(first)));
        let (expired, second) = c.expire_holds(first);
        assert!(expired && !c.panes[&1].term.held() && c.panes[&2].term.held());
        assert_eq!(c.expire_holds(second.unwrap()), (true, None));
        assert!(!c.panes[&2].term.held());
    }

    #[test]
    fn clipped_split_tracks_output_without_redrawing_until_selected() {
        let mut c = client();
        c.panes.insert(2, c.new_pane((10, 6)));
        c.reply(Req::Windows, false, b"@0 1 %1 abcd,21x6,0,0{10x6,0,0,1,10x6,11,0,2}\n".to_vec());
        drop(c.scene());
        assert!(c.pane_rect(2).is_none());
        c.feed(b"%output %2 hello\n");
        assert!(!c.changed());
        c.feed(b"%window-pane-changed @0 %2\n");
        assert!(c.changed());
        drop(c.scene());
        assert_eq!(c.pane_at(0, 0).unwrap().0, 2);
        assert_eq!(c.cursor(), (5, 0));
    }

    #[test]
    fn hidden_output_updates_terminal_without_a_draw() {
        let mut c = client();
        c.feed(b"%session-changed $0 cc\n");
        drop(c.scene());
        c.feed(b"%output %1 abc\n");
        assert_eq!(c.panes[&1].term.cursor(), (3, 0));
        assert!(!c.changed());
        c.feed(b"%layout-change @0 abcd,10x6,0,0,1 abcd,10x6,0,0,1 *\n%session-window-changed $0 @0\n");
        drop(c.scene());
        c.feed(b"%output %1 d\n");
        assert!(c.changed());
    }

    #[test]
    #[ignore]
    fn mouse_pipeline_cost() {
        let mut c = client();
        c.panes.insert(1, c.new_pane((195, 40)));
        c.enter_copy(1, "");
        let data: String = (0..10040).map(|i| format!("- {i:060}\n")).collect();
        block(&mut c, "");
        block(&mut c, &data);
        finish_seed(&mut c, "0 5 0 1 195 40 10000 7,25\n");
        assert_eq!(c.panes[&1].copy.as_ref().unwrap().hsize, 10000);
        c.resize(195, 41, (13, 27));
        c.feed(b"%session-changed $0 cc\n%layout-change @0 abcd,195x40,0,0,1 abcd,195x40,0,0,1 *\n%session-window-changed $0 @0\n");
        let mut fonts = crate::font::Fonts::new(144, None).unwrap();
        let mut r = crate::render::Renderer::in_memory();
        r.resize(195 * fonts.cell_w, 41 * fonts.cell_h);
        assert_eq!(c.scene().panes.len(), 1);
        r.draw_scene(&mut c.scene(), &mut fonts, true);
        for _ in 0..3 {
            let mut input = std::time::Duration::ZERO;
            let mut draw = Vec::new();
            for _ in 0..200 {
                let start = Instant::now();
                assert!(c.copy_wheel(1, 1));
                input += start.elapsed();
                let start = Instant::now();
                r.draw_scene(&mut c.scene(), &mut fonts, false);
                draw.push(start.elapsed());
            }
            draw.sort();
            println!("copy wheel {:?} per notch, CPU draw p50 {:?} p95 {:?}", input / 200, draw[100], draw[190]);
        }
        assert_eq!(c.panes[&1].term.scrolled().0, 3000);
    }

    #[test]
    #[ignore]
    fn history_load_cost() {
        for (cols, rows, history) in [(140, 18, 10000), (140, 18, 100000), (195, 40, 100000)] {
            let data: String = (0..history + rows).map(|i| format!("- {i:060}\n")).collect();
            for _ in 0..5 {
                let mut c = client();
                c.panes.insert(1, c.new_pane((cols, rows as u16)));
                c.enter_copy(1, "");
                block(&mut c, "");
                c.feed(b"%begin 1 1 1\n");
                let start = Instant::now();
                for chunk in data.as_bytes().chunks(128 * 1024) {
                    c.feed(chunk);
                }
                c.feed(b"%end 1 1 1\n");
                let receive = start.elapsed();
                let p = c.panes.get_mut(&1).unwrap();
                let seed = std::mem::take(&mut p.seed);
                let mut v = Vec::with_capacity(seed.screen.len() + 128);
                let t = Instant::now();
                replay(&mut v, &seed.screen, true, cols, None);
                let prepare = t.elapsed();
                let t = Instant::now();
                drop(seed);
                let free = t.elapsed();
                let t = Instant::now();
                p.term.write(b"\x1bc");
                p.term.set_scrollback(history);
                p.term.write(&v);
                let write = t.elapsed();
                assert_eq!(p.term.scrolled().1, history as u64);
                println!("{cols}x{rows} {history} receive {receive:?} prepare {prepare:?} free {free:?} write {write:?} total {:?}", start.elapsed());
            }
        }
    }

    #[test]
    #[ignore]
    fn search_preview_cost() {
        let mut c = client();
        c.panes.insert(1, c.new_pane((195, 40)));
        c.enter_copy(1, "");
        let data: String = (0..100040).map(|i| {
            let word = if i % 1000 == 0 { "needle" } else { "done" };
            format!("- build {i} completed for a test project {word}\n")
        }).collect();
        block(&mut c, "");
        block(&mut c, &data);
        finish_seed(&mut c, "0 5 0 1 195 40 100000 7,25\n");
        assert_eq!(c.panes[&1].copy.as_ref().unwrap().hsize, 100000);
        for needle in ["n", "ne", "nee", "need", "needl", "needle", "needle-absent"] {
            let start = Instant::now();
            c.with_copy(1, |m, g| m.search_preview(g, false, Some(needle)));
            let local = start.elapsed();
            let mut longest = std::time::Duration::ZERO;
            loop {
                let t = Instant::now();
                let more = c.with_copy(1, |m, g| m.preview_step(g)).flatten();
                longest = longest.max(t.elapsed());
                if more != Some(true) {
                    break;
                }
            }
            println!("{needle} local {local:?}, longest slice {longest:?}, total {:?}", start.elapsed());
        }
    }

    #[test]
    fn cursor_shape_on_attach_and_mode_change() {
        let mut c = client();
        let p = c.panes.get_mut(&1).unwrap();
        let mut fonts = crate::font::Fonts::new(144, None).unwrap();
        let (w, h) = (fonts.cell_w, fonts.cell_h);
        let mut r = crate::render::Renderer::in_memory();
        r.resize(10 * w, 6 * h);
        // Attach to an editor already in insert mode. Then change only
        // the cursor, without moving it or touching the row's text.
        apply_seed(p, "1 0 0 1 10 6 2000 7,25 bar 0 default", (w as u32, h as u32), false, true, &Default::default());
        let mut draw = |r: &mut crate::render::Renderer, bytes: &[u8]| {
            p.term.write(bytes);
            r.draw(&p.term, &mut p.rs, &mut fonts, None, false);
            let px = r.read().unwrap();
            let lit = |x: i32, y: i32| px[(y * 10 * w + x) as usize] == 0xffffff;
            [lit(0, 0), lit(w / 2, h / 2), lit(w - 1, h - 1)]
        };
        let bar = [true, false, false];
        let block = [true; 3];
        let underline = [false, false, true];
        assert_eq!(draw(&mut r, b""), bar);
        assert!(!r.blinking());
        assert_eq!(draw(&mut r, b"\x1b[2 q"), block);
        assert_eq!(draw(&mut r, b"\x1b[6 q"), bar);
        assert_eq!(draw(&mut r, b"\x1b[4 q"), underline);
        assert_eq!(draw(&mut r, b"\x1b[5 q"), bar);
        assert!(r.blinking());
        r.blink_tick();
        assert_eq!(draw(&mut r, b""), [false; 3]);
        assert_eq!(draw(&mut r, b"\x1b[0 q"), block);
        assert!(!r.blinking());
        r.focused = false;
        assert_eq!(draw(&mut r, b"\x1b[5 q"), [true, false, true]);
        assert!(!r.blinking());
        assert_eq!(draw(&mut r, b"\x1b[?25l"), [false; 3]);
    }

    // Let the history arrive mid-drag, then run the release command
    // without writing the test selection to the system clipboard.
    #[test]
    fn drag_across_wrapped_rows() {
        let mut c = client();
        c.panes.get_mut(&1).unwrap().term.write(b"top\r\n6a9036727bbb9010c596d9d0\r\n0123456789\r\nlast");
        c.mouse_in_copy(1, CopyMouse::DragStart, 0, 1);
        let request = String::from_utf8(c.take_out()).unwrap();
        assert!(request.contains("capture-pane -p -e -N -F -S - -t %1"));
        c.feed(b"%begin 1 1 1\n\n%end 1 1 1\n%begin 1 2 1\nW 0123456789\n- top\nW 6a9036727b\nW bb9010c596\n- d9d0 \n- 0123456789\n- last \n%end 1 2 1\n%begin 1 3 1\n\n%end 1 3 1\n%begin 1 4 1\n0 4 5 1 10 6 2000 7,25\n%end 1 4 1\n");
        c.mouse_in_copy(1, CopyMouse::Drag, 3, 3);
        let text = c.with_copy(1, |m, g| {
            m.drag_release();
            m.command(g, "copy-pipe-and-cancel", &[]).copy
        });
        assert_eq!(text.flatten().as_deref(), Some("6a9036727bbb9010c596d9d0"));
        let term = &c.panes[&1].term;
        assert_eq!(term.scrolled().1, 1);
        assert!(term.read_row(0, 10).wrapped); // history into the visible screen
        assert!(!term.read_row(5, 10).wrapped); // exactly full, then a real newline
    }

    #[test]
    fn hard_breaks_and_backslashes_survive_capture() {
        let mut c = client();
        let p = c.panes.get_mut(&1).unwrap();
        p.seed.screen = b"- \n- 123456789\\\n- next\nWX abcdefghi\\\n- jkl\n- \n".to_vec();
        apply_seed(p, "0 0 5 1 10 6 2000 7,25", (8, 16), true, true, &Default::default());
        c.enter_copy(1, "");
        let text = c.with_copy(1, |m, g| {
            m.start_drag(g, 0, 1);
            m.drag_update(g, 2, 4);
            m.drag_release();
            m.command(g, "copy-pipe-and-cancel", &[]).copy
        });
        assert_eq!(text.flatten().as_deref(), Some("123456789\\\nnext\nabcdefghi\\jkl"));
    }
}
