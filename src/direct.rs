// Normal mode: one terminal covering the window, its bytes straight to and
// from the connection (ssh into tmux, or a shell). One pane, id 0.
use crate::ghostty::bindings::*;
use crate::ghostty::{KeyEncoder, RenderState, SelectionGesture, Terminal};
use crate::panes::{Hover, Panes, Place, Rect};
use crate::render::{PaneView, Scene};
use windows::Win32::UI::Input::KeyboardAndMouse::*;

pub struct Direct {
    term: Terminal,
    rs: RenderState,
    gesture: SelectionGesture,
    keys: KeyEncoder,
    cols: u16,
    rows: u16,
    cell: (u32, u32),
    out: Vec<u8>,
    changed: bool,
    hover: Option<Hover>,
}

impl Direct {
    pub fn new(mut term: Terminal, cols: u16, rows: u16, cell: (u32, u32)) -> Direct {
        term.resize(cols, rows, cell.0, cell.1);
        Direct { term, rs: RenderState::new(), gesture: SelectionGesture::new(), keys: KeyEncoder::new(), cols, rows, cell, out: Vec::new(), changed: true, hover: None }
    }

    fn place(&self) -> Place {
        Place { w: self.cols, h: self.rows, x: 0, y: 0, view: Rect { x: 0, y: 0, w: self.cols, h: self.rows } }
    }
}

impl Drop for Direct {
    fn drop(&mut self) {
        self.gesture.free(&self.term);
    }
}

impl Panes for Direct {
    fn feed(&mut self, data: &[u8]) {
        #[cfg(feature = "bench")]
        crate::trace::output(data);
        self.changed |= self.term.write_output(data, &mut self.rs);
    }

    fn expire_holds(&mut self, now: std::time::Instant) -> (bool, Option<std::time::Instant>) {
        Terminal::expire_holds(std::iter::once(&mut self.term), now)
    }

    fn started(&mut self) {
        // A new PTY starts from terminal defaults. On a broken connection
        // the previous program never got a chance to undo its modes.
        self.gesture.reset(&self.term);
        self.term.reset();
        self.hover = None;
        self.changed = true;
    }

    fn ended(&mut self, reason: &str) {
        // A new shell must opt in before it can receive focus reports.
        self.feed(format!("\x1b[?1004l\r\n\x1b[33m[{reason}, reconnecting in 1s...]\x1b[0m\r\n").as_bytes());
    }

    fn take_out(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.out)
    }

    fn changed(&self) -> bool {
        self.changed
    }

    fn resize(&mut self, cols: u16, rows: u16, cell: (u32, u32)) {
        if (cols, rows, cell) != (self.cols, self.rows, self.cell) {
            (self.cols, self.rows, self.cell) = (cols, rows, cell);
            self.term.resize(cols, rows, cell.0, cell.1);
        }
    }

    fn scene_with_mouse(&mut self, cell: Option<(u16, u16)>) -> Scene<'_> {
        self.update_hover(cell);
        self.changed = false;
        let hover = self.hover.map(|(_, row, a, b)| (row, a, b));
        let view = PaneView { term: &self.term, rs: &mut self.rs, x: 0, y: 0, w: self.cols, h: self.rows, sx: 0, sy: 0, fg: None, bg: None, cursor: true, hover, marks: Vec::new() };
        Scene { cols: self.cols, rows: self.rows, panes: vec![view], decor: &[], decor_dirty: &mut [], cursor: None, fill: None }
    }

    fn cursor(&self) -> (u16, u16) {
        self.term.display_cursor(&self.rs)
    }

    fn pane_at(&self, col: u16, row: u16) -> Option<(u32, Place)> {
        (col < self.cols && row < self.rows).then(|| (0, self.place()))
    }

    fn pane_rect(&self, id: u32) -> Option<Place> {
        (id == 0).then(|| self.place())
    }

    fn shown(&self) -> Vec<u32> {
        vec![0]
    }

    fn term(&self, id: u32) -> Option<&Terminal> {
        (id == 0).then_some(&self.term)
    }

    fn pane(&mut self, id: u32) -> Option<(&mut Terminal, &mut SelectionGesture)> {
        (id == 0).then_some((&mut self.term, &mut self.gesture))
    }

    fn active_pane(&self) -> Option<u32> {
        Some(0)
    }

    fn select(&mut self, _id: u32) {}

    fn send_bytes(&mut self, _id: u32, bytes: &[u8]) {
        self.out.extend_from_slice(bytes);
    }

    fn arrows(&mut self, _id: u32, up: bool, n: usize) {
        // As xterm.js scrolls an alternate screen without mouse tracking.
        let key = if up { GhosttyKey_GHOSTTY_KEY_ARROW_UP } else { GhosttyKey_GHOSTTY_KEY_ARROW_DOWN };
        for _ in 0..n {
            let bytes = self.keys.encode(&self.term, key, 0);
            self.out.extend_from_slice(&bytes);
        }
    }

    // tmux keeps the history; this terminal keeps none (like the old app's
    // scrollback: 0), so Shift+PgUp/PgDn go to the program.
    fn can_scroll(&self, _id: u32) -> bool {
        false
    }

    fn scroll(&mut self, _id: u32, rows: isize) {
        self.term.scroll(rows);
        self.changed = true;
    }

    fn focus_target(&self, focused: bool) -> Option<(u32, bool)> {
        self.term.mode(1004).then_some((0, focused))
    }

    fn key(&mut self, vk: u16, mods: GhosttyMods) -> Option<bool> {
        let (ctrl, shift) = (mods as u32 & GHOSTTY_MODS_CTRL != 0, mods as u32 & GHOSTTY_MODS_SHIFT != 0);
        if vk == VK_TAB.0 && ctrl {
            // tmux reads modified BackTab as C-S-Tab, but CSI 9;6u
            // as C-BTab, which is a different binding.
            self.out.extend_from_slice(if shift { b"\x1b[1;5Z" } else { b"\x1b[9;5u" });
            return Some(true);
        }
        if vk == VK_RETURN.0 && (ctrl || shift) {
            // CSI u, so they survive ssh + tmux to the application; the
            // user's tmux binds these (bind-key -n C-Enter / S-Enter).
            self.out.extend_from_slice(if ctrl { b"\x1b[13;5u" } else { b"\x1b[13;2u" });
            return Some(true);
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
            _ => return None,
        };
        let bytes = self.keys.encode(&self.term, key, mods);
        self.out.extend_from_slice(&bytes);
        // Backspace and Shift+Tab also produce a WM_CHAR.
        Some(vk == VK_BACK.0 || vk == VK_TAB.0)
    }

    fn text(&mut self, text: &str, alt: bool) {
        if alt {
            self.out.push(0x1b); // Alt as Meta, like xterm.js
        }
        self.out.extend_from_slice(text.as_bytes());
    }

    fn paste(&mut self, text: &str) {
        // Normalize CRLF and LF to CR in the scratch space the encoder needs.
        let mut data = text.as_bytes().to_vec();
        if data.contains(&b'\n') {
            let mut cr = false;
            data.retain_mut(|ch| {
                let skip = cr && *ch == b'\n';
                cr = *ch == b'\r';
                if *ch == b'\n' { *ch = b'\r'; }
                !skip
            });
        }
        self.term.encode_paste(&mut data, &mut self.out);
    }

    fn upload_target(&mut self, start: Box<dyn FnOnce(u32)>) {
        start(0);
    }

    fn paste_uploaded(&mut self, _pane: u32, paths: &str) {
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
