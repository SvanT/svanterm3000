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
    // and ~25% more parsing time in a flood. Capture history and screen
    // together: a line can wrap across the boundary between the two.
    pub(super) fn seed_with(&mut self, id: u32, history: bool) {
        let Some(p) = self.panes.get_mut(&id) else { return };
        p.seeding += 1;
        // -F marks wrapped rows and lets -N retain coloured empty cells.
        // Older tmux can join the lines itself (-J implies trimming).
        let flags = self.capture_flags;
        let opts = if flags { "-N -F" } else { "-J" };
        let start = if history { "-S - " } else { "" };
        let line = format!(
            "capture-pane -p -e {opts} -a -q -t %{id} ; capture-pane -p -e {opts} {start}-t %{id} ; display-message -p -t %{id} '#{{alternate_on}} #{{cursor_x}} #{{cursor_y}} #{{cursor_flag}} #{{pane_width}} #{{pane_height}} #{{history_limit}} #{{pane_private_modes}} #{{cursor_shape}} #{{cursor_blinking}} #{{cursor-style}}'\n"
        );
        self.out.extend_from_slice(line.as_bytes());
        self.reqs.extend([Req::SeedAlt(id), Req::SeedScreen(id), Req::SeedState { id, history, flags }]);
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

// A cursor move to each row would turn every soft wrap into a hard break.
// Let the terminal wrap naturally. tmux's SGR state also spans rows.
fn replay(v: &mut Vec<u8>, lines: &[Vec<u8>], flags: bool) {
    let mut wrapped = false;
    for (i, line) in lines.iter().enumerate() {
        if i > 0 && !wrapped {
            v.extend_from_slice(b"\r\n");
        }
        let mut text = line.as_slice();
        if flags && let Some(n) = line.iter().position(|&b| b == b' ') {
            wrapped = line[..n].contains(&b'W');
            text = &line[n + 1..];
        } else {
            wrapped = false;
        }
        v.extend_from_slice(text);
    }
    v.extend_from_slice(b"\x1b[0m");
}

// A seed's replies are in: reset the pane's terminal to the captured
// screen (the normal one first if an alternate one is up), cursor and modes.
pub(super) fn apply_seed(p: &mut Pane, state: &str, cell: (u32, u32), history: bool, flags: bool) {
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
    p.term.write(b"\x1bc");
    // tmux doesn't expose history behind an alternate screen.
    p.history = history && !alt;
    p.term.set_scrollback(if p.history { (num(6) as usize).max(1) } else { 0 });
    let mut v: Vec<u8> = Vec::new();
    if alt {
        replay(&mut v, &seed.alt, flags);
        v.extend_from_slice(b"\x1b[?1049h\x1b[H");
    }
    replay(&mut v, &seed.screen, flags);
    v.extend_from_slice(format!("\x1b[{};{}H", cy + 1, cx + 1).as_bytes());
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
    p.term.write(&v);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::panes::CopyMouse;

    fn client() -> Client {
        let mut c = Client::new(0, 10, 7, (8, 16), Rc::new(|_| {}));
        c.reply(Req::CaptureOptions, false, vec![b"capture-pane (capturep) [-aCeFHIJLMNpPqRT]".to_vec()]);
        let p = c.new_pane((10, 6));
        c.panes.insert(1, p);
        c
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
        apply_seed(p, "1 0 0 1 10 6 2000 7,25 bar 0 default", (w as u32, h as u32), false, true);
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
        c.feed(b"%begin 1 1 1\n\n%end 1 1 1\n%begin 1 2 1\nW 0123456789\n- top\nW 6a9036727b\nW bb9010c596\n- d9d0 \n- 0123456789\n- last \n%end 1 2 1\n%begin 1 3 1\n0 4 5 1 10 6 2000 7,25\n%end 1 3 1\n");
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
        p.seed.screen = ["- ", "- 123456789\\", "- next", "WX abcdefghi\\", "- jkl", "- "].map(|s| s.as_bytes().to_vec()).into();
        apply_seed(p, "0 0 5 1 10 6 2000 7,25", (8, 16), true, true);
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
