// The left button on what's around the panes: the status line's tabs, pane
// borders and pane titles. tmux does this for a normal client (its default
// mouse bindings), but a control client sends it no mouse, so the app works
// out what a press and drag mean and sends the commands:
//
//   click a tab        select-window
//   drag a tab         onto another: it moves there and the tabs between
//                      shift over (swap-window, a step at a time)
//   drag a border      the layout tmux's resize-pane -M would make,
//                      sent whole (select-layout)
//   drag a pane title  onto a side of another pane (tinted while over it):
//                      join-pane there. Over a tab, that window shows, so
//                      the pane can go into one of its panes; let go on the
//                      tab, it joins that window; on the empty status
//                      line, break-pane (a window of its own).
use super::layout::{self, Node, Titles};
use super::{Client, Req};
use crate::panes::{ChromeCursor, ChromeMouse, Panes};

/// Where a dragged pane would go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Drop {
    /// Beside a pane of the window shown: that side of it.
    Split(u32, Side),
    /// Into a window (by index): a split of its active pane.
    Window(u32),
    /// A window of its own.
    Break,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Side {
    Left,
    Right,
    Top,
    Bottom,
}

pub(super) enum Drag {
    /// A tab (window index), and the one it's over.
    Tab { index: u32, over: Option<u32> },
    /// A border: the window and its layout when pressed, the cells whose
    /// borders move (path, side by side), the layout cell pressed and the
    /// layout last sent.
    Border { window: u32, root: Node, cells: Vec<(Vec<usize>, bool)>, at: (i32, i32), sent: String },
    /// A pane by its title, and where it would go.
    Pane { id: u32, drop: Option<Drop> },
}

enum Hit {
    Tab(u32),
    Status,
    Title(u32),
    Border(Vec<(Vec<usize>, bool)>),
}

/// The tint where a dragged pane or tab would go.
pub(super) const TINT: u32 = 0x729fcf;

/// A tint mixed into a background (as the renderer's marks).
pub(super) fn tinted(bg: u32) -> u32 {
    let mix = |s: u32| ((bg >> s & 255) * 13 + (TINT >> s & 255) * 7) / 20;
    mix(16) << 16 | mix(8) << 8 | mix(0)
}

impl Client {
    /// A window cell in the layout's cells (None: the status line).
    fn layout_cell(&self, col: u16, row: u16) -> Option<(i32, i32)> {
        let top = self.top();
        (row >= top && row < top + self.pane_rows()).then(|| (col as i32 + self.offset.0 as i32, (row - top) as i32 + self.offset.1 as i32))
    }

    fn on_status(&self, row: u16) -> bool {
        self.status_on && row as usize == self.status_row() && self.prompt.is_none() && self.message.is_none()
    }

    fn hit(&self, col: u16, row: u16) -> Option<Hit> {
        if self.on_status(row) {
            return Some(match self.tabs.get(col as usize).copied().flatten() {
                Some(i) => Hit::Tab(i),
                None => Hit::Status,
            });
        }
        if let Some(&(id, ..)) = self.title_spans.iter().find(|&&(_, y, a, b)| y == row && col >= a && col <= b) {
            return Some(Hit::Title(id));
        }
        let (lx, ly) = self.layout_cell(col, row)?;
        let (l, _) = self.current_layout()?;
        // As tmux's mouse resize: the borders at the cell and next to it
        // (two at a corner).
        let mut cells = Vec::new();
        for (dx, dy) in [(0, 0), (0, 1), (1, 0), (0, -1), (-1, 0)] {
            let (x, y) = (lx + dx, ly + dy);
            if x < 0 || y < 0 {
                continue;
            }
            if let Some(c) = l.root.border_at(x as u16, y as u16) {
                if !cells.contains(&c) {
                    cells.push(c);
                }
            }
        }
        if !cells.is_empty() {
            return Some(Hit::Border(cells));
        }
        // The title line of a pane along the window's top (or bottom) edge,
        // which isn't a border: all of it moves the pane.
        let title_y = |r: &layout::Rect| match self.titles {
            Titles::Top => r.y.checked_sub(1),
            Titles::Bottom => Some(r.y + r.h),
            Titles::Off => None,
        };
        l.panes.iter().find(|(_, r)| title_y(r) == Some(ly as u16) && lx >= r.x as i32 && lx < (r.x + r.w) as i32).map(|(id, _)| Hit::Title(*id))
    }

    /// The mouse cursor over a window cell, or for the drag going on.
    pub(super) fn drag_cursor(&self, col: u16, row: u16) -> Option<ChromeCursor> {
        let border = |cells: &[(Vec<usize>, bool)]| {
            if cells.iter().all(|c| c.1) {
                ChromeCursor::SizeWE
            } else if cells.iter().all(|c| !c.1) {
                ChromeCursor::SizeNS
            } else {
                ChromeCursor::SizeAll
            }
        };
        if let Some(d) = &self.drag {
            return Some(match d {
                Drag::Tab { .. } => ChromeCursor::Hand,
                Drag::Border { cells, .. } => border(cells),
                Drag::Pane { .. } => ChromeCursor::SizeAll,
            });
        }
        match self.hit(col, row)? {
            Hit::Tab(_) => Some(ChromeCursor::Hand),
            Hit::Status => None,
            Hit::Title(_) => Some(ChromeCursor::SizeAll),
            Hit::Border(cells) => Some(border(&cells)),
        }
    }

    pub(super) fn drag_mouse(&mut self, ev: ChromeMouse, col: u16, row: u16) -> bool {
        match ev {
            ChromeMouse::Down => self.press(col, row),
            ChromeMouse::Move => {
                self.drag_to(col, row);
                true
            }
            ChromeMouse::Up => {
                self.release();
                true
            }
            ChromeMouse::Cancel => {
                self.drag = None;
                self.changed = true;
                self.moved = true;
                self.rebuild_decor();
                true
            }
        }
    }

    fn press(&mut self, col: u16, row: u16) -> bool {
        let Some(hit) = self.hit(col, row) else { return false };
        self.drag = match hit {
            Hit::Tab(index) => {
                self.send(&format!("select-window -t :{index}"), Req::MaySwitch);
                Some(Drag::Tab { index, over: None })
            }
            Hit::Status => return false,
            Hit::Title(id) => {
                self.select(id);
                Some(Drag::Pane { id, drop: None })
            }
            Hit::Border(cells) => {
                let (Some(window), Some(at)) = (self.current, self.layout_cell(col, row)) else { return false };
                let Some((l, _)) = self.current_layout() else { return false };
                Some(Drag::Border { window, root: l.root.clone(), cells, at, sent: String::new() })
            }
        };
        true
    }

    fn drag_to(&mut self, col: u16, row: u16) {
        let Some(drag) = self.drag.take() else { return };
        self.drag = Some(match drag {
            Drag::Tab { index, over } => {
                let now = match self.hit(col, row) {
                    Some(Hit::Tab(j)) if j != index => Some(j),
                    _ => None,
                };
                self.drag = Some(Drag::Tab { index, over: now });
                if now != over {
                    self.rebuild_decor();
                }
                return;
            }
            Drag::Border { window, root, cells, at, mut sent } => {
                // From the layout pressed on, each time: the border follows
                // the mouse, as far as the cells allow.
                let top = self.top() as i32;
                let (lx, ly) = (col as i32 + self.offset.0 as i32, row as i32 - top + self.offset.1 as i32);
                let mut new = root.clone();
                for (path, lr) in &cells {
                    let change = if *lr { lx - at.0 } else { ly - at.1 };
                    if change != 0 {
                        new.resize(path, change, self.titles);
                    }
                }
                let s = layout::dump(&new);
                let last = if sent.is_empty() { layout::dump(&root) } else { sent.clone() };
                if s != last {
                    self.send(&format!("select-layout -t @{window} '{s}'"), Req::User);
                    sent = s;
                }
                Drag::Border { window, root, cells, at, sent }
            }
            Drag::Pane { id, drop } => {
                let now = self.drop_at(id, col, row);
                // Over a tab: that window shows, to drop into its panes.
                if let Some(Drop::Window(j)) = now {
                    if drop != now {
                        self.send(&format!("select-window -t :{j}"), Req::MaySwitch);
                    }
                }
                if now != drop {
                    self.changed = true;
                    self.moved = true;
                    self.drag = Some(Drag::Pane { id, drop: now });
                    self.rebuild_decor();
                    return;
                }
                Drag::Pane { id, drop }
            }
        });
    }

    // Where pane `id` would go, let go at a window cell.
    fn drop_at(&self, id: u32, col: u16, row: u16) -> Option<Drop> {
        if self.on_status(row) {
            return match self.tabs.get(col as usize).copied().flatten() {
                Some(j) => Some(Drop::Window(j)),
                // Its own window: not if it's the only pane there.
                None => {
                    let alone = self.windows.values().any(|w| w.layout.as_ref().is_some_and(|l| l.panes.len() == 1 && l.panes[0].0 == id));
                    (!alone).then_some(Drop::Break)
                }
            };
        }
        let (t, place) = self.pane_at(col, row)?;
        if t == id {
            return None;
        }
        // The nearest side.
        let (pc, pr) = place.cell(col, row);
        let fx = (pc as f32 + 0.5) / place.w.max(1) as f32;
        let fy = (pr as f32 + 0.5) / place.h.max(1) as f32;
        let sides = [(fx, Side::Left), (1.0 - fx, Side::Right), (fy, Side::Top), (1.0 - fy, Side::Bottom)];
        let side = sides.iter().fold(sides[0], |a, &b| if b.0 < a.0 { b } else { a }).1;
        Some(Drop::Split(t, side))
    }

    fn release(&mut self) {
        match self.drag.take() {
            Some(Drag::Tab { index, over: Some(to) }) => self.move_tab(index, to),
            Some(Drag::Pane { id, drop: Some(drop) }) => {
                let cmd = match drop {
                    Drop::Split(t, side) => {
                        let flags = match side {
                            Side::Left => "-bh",
                            Side::Right => "-h",
                            Side::Top => "-bv",
                            Side::Bottom => "-v",
                        };
                        format!("join-pane {flags} -s %{id} -t %{t}")
                    }
                    Drop::Window(j) => format!("join-pane -s %{id} -t :{j}"),
                    Drop::Break => format!("break-pane -s %{id}"),
                };
                self.send(&cmd, Req::User);
                self.changed = true;
                self.moved = true;
            }
            _ => {}
        }
        self.rebuild_decor();
    }

    // Window `from` (an index) to where `to` is, the ones between shifting
    // over: swaps of neighbours in the status line's order, then it's
    // selected (swap-window -d leaves the selection at its index).
    fn move_tab(&mut self, from: u32, to: u32) {
        let mut order: Vec<u32> = Vec::new();
        for &i in self.tabs.iter().flatten() {
            if !order.contains(&i) {
                order.push(i);
            }
        }
        let (Some(p), Some(q)) = (order.iter().position(|&i| i == from), order.iter().position(|&i| i == to)) else { return };
        let steps: Vec<(usize, usize)> = if p < q { (p..q).map(|k| (k, k + 1)).collect() } else { (q..p).rev().map(|k| (k + 1, k)).collect() };
        for (a, b) in steps {
            self.send(&format!("swap-window -d -s :{} -t :{}", order[a], order[b]), Req::User);
        }
        self.send(&format!("select-window -t :{}", order[q]), Req::MaySwitch);
        self.refresh_status();
    }

    /// The drop preview for a pane of the window shown: its cells to tint
    /// (rows, first and last column).
    pub(super) fn drop_preview(&self, id: u32, size: (u16, u16)) -> Option<(std::ops::Range<u16>, u16, u16)> {
        let Some(Drag::Pane { drop: Some(Drop::Split(t, side)), .. }) = self.drag else { return None };
        if t != id || size.0 == 0 || size.1 == 0 {
            return None;
        }
        let (w, h) = size;
        Some(match side {
            Side::Left => (0..h, 0, (w / 2).max(1) - 1),
            Side::Right => (0..h, w / 2, w - 1),
            Side::Top => (0..(h / 2).max(1), 0, w - 1),
            Side::Bottom => (h / 2..h, 0, w - 1),
        })
    }

    /// Status line cells to tint: the tab a tab or pane is dragged onto, or
    /// the empty part (a pane breaking out).
    pub(super) fn drop_tabs(&self) -> Option<Option<u32>> {
        match self.drag {
            Some(Drag::Tab { over: Some(j), .. }) | Some(Drag::Pane { drop: Some(Drop::Window(j)), .. }) => Some(Some(j)),
            Some(Drag::Pane { drop: Some(Drop::Break), .. }) => Some(None),
            _ => None,
        }
    }
}
