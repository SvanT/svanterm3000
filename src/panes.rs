// What the window shows, behind one interface for drawing and input: one
// terminal covering the window (direct.rs: ssh into tmux or a shell), or
// tmux's panes drawn by the app (tmux/: control mode). The window's input
// handling (main.rs) only deals in panes: the pane under the mouse, its
// terminal, bytes or keys to it.
use crate::ghostty::{SelectionGesture, Terminal};
use crate::render::Scene;

pub use crate::tmux::layout::Rect;

/// Where a pane is in the window. Normally all of it at its place; when
/// the window shows part of a layout bigger than itself (tmux sized the
/// window for another, bigger client), the part in view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Place {
    /// The pane's size, in cells.
    pub w: u16,
    pub h: u16,
    /// The window cell its top-left cell is at (negative: off the window's
    /// left or top edge).
    pub x: i32,
    pub y: i32,
    /// Its part in view, in window cells.
    pub view: Rect,
}

impl Place {
    /// The pane's first column and row in view.
    pub fn first(&self) -> (u16, u16) {
        ((self.view.x as i32 - self.x) as u16, (self.view.y as i32 - self.y) as u16)
    }

    /// A window cell in the view, as the pane's cell.
    pub fn cell(&self, col: u16, row: u16) -> (u16, u16) {
        ((col as i32 - self.x) as u16, (row as i32 - self.y) as u16)
    }
}

/// The left button in a pane, for tmux's copy mode (control mode): as
/// tmux's default mouse bindings have it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CopyMouse {
    Down,
    Double,
    Triple,
    /// Dragging began (at the cell pressed).
    DragStart,
    Drag,
    DragEnd,
    Cancel,
}

/// A link under the mouse: its pane, the pane's row and columns (inclusive).
pub type Hover = (u32, u16, u16, u16);

/// The left button on what's around the panes (control mode: the status
/// line's tabs, borders, pane titles).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ChromeMouse {
    Down,
    Move,
    Up,
    Cancel,
}

/// The mouse cursor there.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ChromeCursor {
    Hand,
    SizeWE,
    SizeNS,
    SizeAll,
}

pub trait Panes {
    #[cfg(feature = "bench")]
    fn status_line(&self) -> Option<String> { None }
    #[cfg(feature = "bench")]
    fn pane_title(&self, _id: u32) -> Option<&str> { None }
    #[cfg(feature = "bench")]
    fn cursor_shape(&self, _id: u32) -> Option<&str> { None }

    /// Output from the connection.
    fn feed(&mut self, data: &[u8]);
    /// The connection (re)started or ended.
    fn started(&mut self) {}
    fn ended(&mut self, _reason: &str) {}
    /// Bytes for the connection: input, and commands (control mode).
    fn take_out(&mut self) -> Vec<u8>;
    /// Something shown changed since the last scene.
    fn changed(&self) -> bool;
    /// The window is now `cols` x `rows` cells of `cell` pixels.
    fn resize(&mut self, cols: u16, rows: u16, cell: (u32, u32));
    /// What to draw.
    fn scene_with_mouse(&mut self, cell: Option<(u16, u16)>) -> Scene<'_>;
    #[cfg(test)]
    fn scene(&mut self) -> Scene<'_> {
        self.scene_with_mouse(None)
    }
    /// The window's cursor (the active pane's), in window cells.
    fn cursor(&self) -> (u16, u16);

    /// The pane at a window cell, and where it is.
    fn pane_at(&self, col: u16, row: u16) -> Option<(u32, Place)>;
    /// Where a pane is, if it's in view.
    fn pane_rect(&self, id: u32) -> Option<Place>;
    /// The panes shown.
    fn shown(&self) -> Vec<u32>;
    fn term(&self, id: u32) -> Option<&Terminal>;
    fn pane(&mut self, id: u32) -> Option<(&mut Terminal, &mut SelectionGesture)>;
    fn active_pane(&self) -> Option<u32>;
    /// Changes when deferred input would go to a different target, even
    /// if tmux switches away and back in a single read.
    fn input_generation(&self) -> u64 { 0 }
    /// Make a pane the active one (a click in it).
    fn select(&mut self, id: u32);

    /// Bytes straight to a pane's program (mouse reports).
    fn send_bytes(&mut self, id: u32, bytes: &[u8]);
    /// Up or Down `n` times to a pane, encoded for it (the wheel in an
    /// alternate screen).
    fn arrows(&mut self, id: u32, up: bool, n: usize);
    /// Whether a pane has history to scroll through (not in an alternate
    /// screen; a direct terminal keeps none: tmux has it).
    fn can_scroll(&self, id: u32) -> bool;
    /// Scroll a pane's view by `rows` (up is negative).
    fn scroll(&mut self, id: u32, rows: isize);
    /// Whether panes have tmux's copy mode (control mode), which the mouse
    /// then works (see CopyMouse).
    fn has_copy_mode(&self) -> bool {
        false
    }
    /// Whether a pane is in copy mode.
    fn in_copy(&self, _id: u32) -> bool {
        false
    }
    /// The left button at a pane's cell, for copy mode.
    fn copy_mouse(&mut self, _id: u32, _ev: CopyMouse, _col: u16, _row: u16) {}
    /// The wheel (`notches` > 0: up) in copy mode, or into it: whether
    /// copy mode took it.
    fn copy_wheel(&mut self, _id: u32, _notches: i32) -> bool {
        false
    }
    /// Copy mode's timers (a drag held at the top or bottom, a double
    /// click's copy): run what's due; when the next one is.
    fn copy_tick(&mut self) -> Option<std::time::Instant> {
        None
    }
    /// Run one slice of a search preview. True if it needs another turn.
    fn search_step(&mut self) -> bool {
        false
    }
    /// The mouse cursor at a window cell outside the panes (or during a
    /// drag there), if it's something to click or drag.
    fn chrome_cursor(&self, _col: u16, _row: u16) -> Option<ChromeCursor> {
        None
    }
    /// The left button at a window cell outside the panes: Down says
    /// whether it's taken (then Move and Up follow, wherever the mouse goes).
    fn chrome_mouse(&mut self, _ev: ChromeMouse, _col: u16, _row: u16) -> bool {
        false
    }
    /// The pane requesting keyboard focus reports and its effective focus.
    fn focus_target(&self, focused: bool) -> Option<(u32, bool)>;
    /// A key the WM_CHAR path doesn't cover: Some(whether its WM_CHAR is to
    /// be dropped) if handled.
    fn key(&mut self, vk: u16, mods: crate::ghostty::bindings::GhosttyMods) -> Option<bool>;
    /// Typed text (Alt held: as Meta).
    fn text(&mut self, text: &str, alt: bool);
    /// Clipboard text into the active pane.
    fn paste(&mut self, text: &str);
    /// Resolve the destination in input order before starting the transfer.
    fn upload_target(&mut self, start: Box<dyn FnOnce(u32)>);
    /// Uploaded paths go to the pane that requested them.
    fn paste_uploaded(&mut self, pane: u32, paths: &str);

    /// Release overdue synchronized updates and return the next deadline.
    fn expire_holds(&mut self, now: std::time::Instant) -> (bool, Option<std::time::Instant>);

    /// The link under the mouse, to underline.
    fn update_hover(&mut self, cell: Option<(u16, u16)>) {
        let hover = cell.and_then(|(col, row)| {
            let (id, r) = self.pane_at(col, row)?;
            let t = self.term(id)?;
            if t.mouse_tracking() && !self.in_copy(id) {
                return None;
            }
            let (pc, pr) = r.cell(col, row);
            t.link_span(pc, pr, r.w).map(|(_, a, b)| (id, pr, a, b))
        });
        self.set_hover(hover);
    }

    fn set_hover(&mut self, hover: Option<Hover>);
    fn hover(&self) -> bool;

    /// The selected text, in whichever pane has a selection.
    fn selection_text(&self) -> Option<String> {
        self.shown().into_iter().filter_map(|id| self.term(id)).find(|t| t.has_selection()).and_then(|t| t.selection_text())
    }

    fn has_selection(&self) -> bool {
        self.shown().into_iter().filter_map(|id| self.term(id)).any(|t| t.has_selection())
    }

    /// Clear the selection in every pane but `keep`; whether any was cleared.
    fn clear_selection(&mut self, keep: Option<u32>) -> bool {
        let mut cleared = false;
        for id in self.shown() {
            if Some(id) == keep {
                continue;
            }
            if let Some((t, _)) = self.pane(id) {
                if t.has_selection() {
                    t.set_selection(None);
                    cleared = true;
                }
            }
        }
        cleared
    }
}
