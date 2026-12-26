// Where things are in the window (the status line, a layout bigger than
// the window panned) and what's drawn around the panes: borders, pane
// titles, copy-mode positions, the status line, prompts and messages.
use crate::panes::{Panes, Place};
use crate::render::DecorCell;
use super::layout::{Layout, Rect, Titles};
use super::style::{self, Color};
use super::{Client, Req, drag};

impl Client {
    // The size tmux lays the window out in: the window less the status line
    // (a control client has none of its own).
    pub(super) fn send_size(&mut self) -> bool {
        // A drag can change the grid many times per round trip. The reply
        // checks the latest dimensions, so skip intermediate layouts.
        if self.reqs.iter().any(|r| matches!(r, Req::Size(..))) {
            return false;
        }
        let (cols, rows) = (self.cols, self.pane_rows());
        self.send(&format!("refresh-client -C {cols}x{rows}"), Req::Size(cols, rows));
        true
    }

    /// Rows for panes.
    pub(super) fn pane_rows(&self) -> u16 {
        self.rows.saturating_sub(self.status_on as u16).max(1)
    }

    /// The window row of the panes' first row.
    pub(super) fn top(&self) -> u16 {
        (self.status_on && self.status_top) as u16
    }

    /// Where the view of a layout bigger than the window starts: centred
    /// on the active pane's cursor, kept inside the layout, as tmux pans a
    /// normal client smaller than the window (tty_window_offset1). tmux
    /// sizes a window for the client used last (window-size latest), so
    /// another, smaller app window on the session shows part of it.
    pub(super) fn view_offset(&self) -> (u16, u16) {
        let Some((l, active)) = self.current_layout() else { return (0, 0) };
        let Some((id, r)) = l.panes.iter().find(|(id, _)| Some(*id) == active) else { return (0, 0) };
        let Some(p) = self.panes.get(id) else { return (0, 0) };
        let (x, y) = p.copy_cursor().unwrap_or_else(|| p.term.display_cursor(&p.rs));
        let off = |c: u16, size: u16, view: u16, old: u16| {
            // Keep a mouse selection steady. In copy mode only pan when
            // the cursor would leave the view.
            let start = if p.copy.is_some() && c >= old && c - old < view { old } else { c.saturating_sub(view / 2) };
            start.min(size.saturating_sub(view))
        };
        (off(r.x + x, l.w, self.cols, self.offset.0), off(r.y + y, l.h, self.pane_rows(), self.offset.1))
    }

    /// Where a pane at `r` in the layout is in the window, if in view.
    pub(super) fn place(&self, r: Rect) -> Option<Place> {
        place(r, self.offset, self.top(), self.cols, self.pane_rows())
    }

    /// The row messages and prompts show in: the status line's, or the last.
    pub(super) fn status_row(&self) -> usize {
        if self.status_on && self.status_top { 0 } else { (self.rows as usize).saturating_sub(1) }
    }

    pub(super) fn current_layout(&self) -> Option<(&Layout, Option<u32>)> {
        let w = self.windows.get(&self.current?)?;
        Some((w.layout.as_ref()?, w.active))
    }

    // Borders, pane titles and the status line, as tmux draws them for a
    // normal client; rows that changed are marked.
    pub(super) fn rebuild_decor(&mut self) {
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
}

pub(super) fn resolve(c: Color, palette: &[u32; 256], default: u32) -> u32 {
    match c {
        Color::Default => default,
        Color::Palette(i) => palette[i as usize],
        Color::Rgb(v) => v,
    }
}

/// Where a pane at `r` in the layout is in the window, if in view: the
/// layout seen from `offset`, below `top` (the status line), in a window of
/// `cols` x `pane_rows` cells for panes.
pub(super) fn place(r: Rect, offset: (u16, u16), top: u16, cols: u16, pane_rows: u16) -> Option<Place> {
    let (x, y) = (r.x as i32 - offset.0 as i32, r.y as i32 - offset.1 as i32 + top as i32);
    let (x0, x1) = (x.max(0), (x + r.w as i32).min(cols as i32));
    let (y0, y1) = (y.max(top as i32), (y + r.h as i32).min((top + pane_rows) as i32));
    (x0 < x1 && y0 < y1).then(|| Place { w: r.w, h: r.h, x, y, view: Rect { x: x0 as u16, y: y0 as u16, w: (x1 - x0) as u16, h: (y1 - y0) as u16 } })
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
