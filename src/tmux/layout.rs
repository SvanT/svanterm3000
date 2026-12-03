// tmux layout strings ("77dd,100x30,0,0{50x30,0,0,0,49x30,51,0[...]}"):
// the window's split tree, as cells of WxH at X,Y; a leaf ends with its
// pane number, {...} splits left/right, [...] top/bottom.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    /// The window's size.
    pub w: u16,
    pub h: u16,
    /// Each pane and the cells it fills.
    pub panes: Vec<(u32, Rect)>,
    /// The split tree as tmux sent it (titles not taken out): for resizing
    /// with the mouse (select-layout).
    pub root: Node,
}

/// A layout cell: a pane, or cells side by side ({...}) or stacked ([...]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Node {
    pub r: Rect,
    pub kind: Kind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    Pane(u32),
    /// Left to right: {...}.
    Row(Vec<Node>),
    /// Top to bottom: [...].
    Column(Vec<Node>),
}

/// Where pane titles go (pane-border-status).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Titles {
    Off,
    Top,
    Bottom,
}

/// Parses a layout. With pane titles, each pane on the window's top (or
/// bottom) edge gives that row to its title line, as tmux does
/// (layout_fix_panes): the others have a border there for it.
pub fn parse(s: &str, titles: Titles) -> Option<Layout> {
    // The checksum, then the root cell.
    let (_, rest) = s.split_once(',')?;
    let mut p = Parser { s: rest.as_bytes(), i: 0 };
    let tree = p.cell()?;
    let root = tree.r;
    let mut panes = Vec::new();
    tree.panes(&mut panes);
    for (_, r) in panes.iter_mut() {
        match titles {
            Titles::Top if r.y == root.y && r.h > 1 => {
                r.y += 1;
                r.h -= 1;
            }
            Titles::Bottom if r.y + r.h == root.y + root.h && r.h > 1 => r.h -= 1,
            _ => {}
        }
    }
    Some(Layout { w: root.w, h: root.h, panes, root: tree })
}

/// The layout string for a tree (its checksum first), for select-layout:
/// tmux's layout_dump in its old format, which a %layout-change carries.
pub fn dump(root: &Node) -> String {
    fn cell(n: &Node, out: &mut String) {
        let r = n.r;
        out.push_str(&format!("{}x{},{},{}", r.w, r.h, r.x, r.y));
        let (open, close, cells) = match &n.kind {
            Kind::Pane(id) => {
                out.push_str(&format!(",{id}"));
                return;
            }
            Kind::Row(c) => ('{', '}', c),
            Kind::Column(c) => ('[', ']', c),
        };
        out.push(open);
        for (i, c) in cells.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            cell(c, out);
        }
        out.push(close);
    }
    let mut s = String::new();
    cell(root, &mut s);
    // tmux's layout_checksum.
    let mut csum: u16 = 0;
    for b in s.bytes() {
        csum = (csum >> 1) + ((csum & 1) << 15);
        csum = csum.wrapping_add(b as u16);
    }
    format!("{csum:04x},{s}")
}

impl Node {
    fn panes(&self, out: &mut Vec<(u32, Rect)>) {
        match &self.kind {
            Kind::Pane(id) => out.push((*id, self.r)),
            Kind::Row(c) | Kind::Column(c) => c.iter().for_each(|n| n.panes(out)),
        }
    }

    fn children(&self) -> Option<(&Vec<Node>, bool)> {
        match &self.kind {
            Kind::Pane(_) => None,
            Kind::Row(c) => Some((c, true)),
            Kind::Column(c) => Some((c, false)),
        }
    }

    fn children_mut(&mut self) -> Option<(&mut Vec<Node>, bool)> {
        match &mut self.kind {
            Kind::Pane(_) => None,
            Kind::Row(c) => Some((c, true)),
            Kind::Column(c) => Some((c, false)),
        }
    }

    fn contains(&self, x: u16, y: u16) -> bool {
        x >= self.r.x && x < self.r.x + self.r.w && y >= self.r.y && y < self.r.y + self.r.h
    }

    /// The cell whose right (side by side) or bottom (stacked) border is at
    /// a layout cell, as tmux's layout_search_by_border: its path from the
    /// root (child indices), and whether its border is a vertical line
    /// (cells side by side).
    pub fn border_at(&self, x: u16, y: u16) -> Option<(Vec<usize>, bool)> {
        let (cells, lr) = self.children()?;
        for (i, c) in cells.iter().enumerate() {
            if c.contains(x, y) {
                let (mut path, lr) = c.border_at(x, y)?;
                path.insert(0, i);
                return Some((path, lr));
            }
            if i > 0 {
                let last = &cells[i - 1];
                let between = if lr { x < c.r.x && x >= last.r.x + last.r.w } else { y < c.r.y && y >= last.r.y + last.r.h };
                if between {
                    return Some((vec![i - 1], lr));
                }
            }
        }
        None
    }

    /// Move the border after the cell at `path` by `change` cells (right or
    /// down when positive), as tmux's layout_resize_layout does for its
    /// mouse: growing takes from the cells after it, shrinking from it or
    /// those before it. With pane titles, the panes along the window's top
    /// (or bottom) edge keep a row more for theirs.
    pub fn resize(&mut self, path: &[usize], change: i32, titles: Titles) {
        let root = self.r;
        let Some((&i, parent)) = path.split_last() else { return };
        let mut node = &mut *self;
        for &p in parent {
            match node.children_mut() {
                Some((c, _)) if p < c.len() => node = &mut c[p],
                _ => return,
            }
        }
        let Some((cells, lr)) = node.children_mut() else { return };
        if i + 1 >= cells.len() {
            return;
        }
        let min = |n: &Node| -> u16 {
            let edge = match titles {
                Titles::Top => n.r.y == root.y,
                Titles::Bottom => n.r.y + n.r.h == root.y + root.h,
                Titles::Off => false,
            };
            1 + (!lr && edge) as u16
        };
        let mut needed = change;
        while needed != 0 {
            let size = if needed > 0 {
                let Some(j) = (i + 1..cells.len()).find(|&j| check(&cells[j], lr, &min) > 0) else { break };
                let size = check(&cells[j], lr, &min).min(needed as u16);
                adjust(&mut cells[i], lr, size as i32, &min);
                adjust(&mut cells[j], lr, -(size as i32), &min);
                size as i32
            } else {
                let Some(j) = (0..=i).rev().find(|&j| check(&cells[j], lr, &min) > 0) else { break };
                let size = check(&cells[j], lr, &min).min((-needed) as u16);
                adjust(&mut cells[i + 1], lr, size as i32, &min);
                adjust(&mut cells[j], lr, -(size as i32), &min);
                -(size as i32)
            };
            if size == 0 {
                break;
            }
            needed -= size;
        }
        self.fix_offsets(root.x, root.y);
    }

    // tmux's layout_fix_offsets.
    fn fix_offsets(&mut self, x: u16, y: u16) {
        self.r.x = x;
        self.r.y = y;
        let Some((cells, lr)) = self.children_mut() else { return };
        let (mut x, mut y) = (x, y);
        for c in cells.iter_mut() {
            c.fix_offsets(x, y);
            if lr {
                x += c.r.w + 1;
            } else {
                y += c.r.h + 1;
            }
        }
    }
}

// How much a cell can shrink across (lr) or down (tmux's layout_resize_check).
fn check(n: &Node, lr: bool, min: &dyn Fn(&Node) -> u16) -> u16 {
    match n.children() {
        None => {
            let size = if lr { n.r.w } else { n.r.h };
            size.saturating_sub(if lr { 1 } else { min(n) })
        }
        Some((cells, same)) if same == lr => cells.iter().map(|c| check(c, lr, min)).sum(),
        Some((cells, _)) => cells.iter().map(|c| check(c, lr, min)).min().unwrap_or(0),
    }
}

// Grow or shrink a cell, its children with it (tmux's layout_resize_adjust).
fn adjust(n: &mut Node, lr: bool, change: i32, min: &dyn Fn(&Node) -> u16) {
    if lr {
        n.r.w = (n.r.w as i32 + change) as u16;
    } else {
        n.r.h = (n.r.h as i32 + change) as u16;
    }
    let Some((cells, same)) = n.children_mut() else { return };
    if same != lr {
        for c in cells.iter_mut() {
            adjust(c, lr, change, min);
        }
        return;
    }
    // The same direction: a cell at a time, round the children.
    let mut change = change;
    while change != 0 {
        let mut changed = false;
        for c in cells.iter_mut() {
            if change == 0 {
                break;
            }
            if change > 0 {
                adjust(c, lr, 1, min);
                change -= 1;
                changed = true;
            } else if check(c, lr, min) > 0 {
                adjust(c, lr, -1, min);
                change += 1;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
}

impl Parser<'_> {
    fn number(&mut self) -> Option<u32> {
        let start = self.i;
        while self.i < self.s.len() && self.s[self.i].is_ascii_digit() {
            self.i += 1;
        }
        std::str::from_utf8(&self.s[start..self.i]).ok()?.parse().ok()
    }

    fn eat(&mut self, c: u8) -> bool {
        if self.s.get(self.i) == Some(&c) {
            self.i += 1;
            true
        } else {
            false
        }
    }

    // WxH,X,Y then ,pane | {cells} | [cells]
    fn cell(&mut self) -> Option<Node> {
        let w = self.number()? as u16;
        self.eat(b'x').then_some(())?;
        let h = self.number()? as u16;
        self.eat(b',').then_some(())?;
        let x = self.number()? as u16;
        self.eat(b',').then_some(())?;
        let y = self.number()? as u16;
        let r = Rect { x, y, w, h };
        let kind = if self.eat(b',') {
            Kind::Pane(self.number()?)
        } else if self.eat(b'{') || self.eat(b'[') {
            let row = self.s[self.i - 1] == b'{';
            let mut cells = Vec::new();
            loop {
                cells.push(self.cell()?);
                if self.eat(if row { b'}' } else { b']' }) {
                    break;
                }
                self.eat(b',').then_some(())?;
            }
            if row { Kind::Row(cells) } else { Kind::Column(cells) }
        } else {
            return None;
        };
        Some(Node { r, kind })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_panes() {
        let l = parse("77dd,100x30,0,0{50x30,0,0,0,49x30,51,0[49x15,51,0,1,49x14,51,16,2]}", Titles::Off).unwrap();
        assert_eq!((l.w, l.h), (100, 30));
        assert_eq!(
            l.panes,
            vec![
                (0, Rect { x: 0, y: 0, w: 50, h: 30 }),
                (1, Rect { x: 51, y: 0, w: 49, h: 15 }),
                (2, Rect { x: 51, y: 16, w: 49, h: 14 }),
            ]
        );
    }

    // As list-panes reported them with pane-border-status top (tmux 3.8):
    // %0 0,1 50x29, %1 51,1 49x14, %2 51,16 49x14.
    #[test]
    fn top_status() {
        let l = parse("77dd,100x30,0,0{50x30,0,0,0,49x30,51,0[49x15,51,0,1,49x14,51,16,2]}", Titles::Top).unwrap();
        assert_eq!(
            l.panes,
            vec![
                (0, Rect { x: 0, y: 1, w: 50, h: 29 }),
                (1, Rect { x: 51, y: 1, w: 49, h: 14 }),
                (2, Rect { x: 51, y: 16, w: 49, h: 14 }),
            ]
        );
    }

    // As list-panes reported them with pane-border-status bottom (tmux 3.8):
    // %0 0,0 50x29, %1 51,0 49x15, %2 51,16 49x13.
    #[test]
    fn bottom_status() {
        let l = parse("77dd,100x30,0,0{50x30,0,0,0,49x30,51,0[49x15,51,0,1,49x14,51,16,2]}", Titles::Bottom).unwrap();
        assert_eq!(
            l.panes,
            vec![
                (0, Rect { x: 0, y: 0, w: 50, h: 29 }),
                (1, Rect { x: 51, y: 0, w: 49, h: 15 }),
                (2, Rect { x: 51, y: 16, w: 49, h: 13 }),
            ]
        );
    }

    // tmux 3.8 (a control client's list-windows and %layout-change): the
    // checksums are tmux's.
    const L0: &str = "6940,120x30,0,0{60x30,0,0,0,59x30,61,0[59x15,61,0,1,59x14,61,16{29x14,61,16,2,29x14,91,16,3}]}";

    #[test]
    fn dump_checksum() {
        assert_eq!(dump(&parse(L0, Titles::Off).unwrap().root), L0);
        let s = "0b2d,120x30,0,0{67x30,0,0,0,52x30,68,0[52x15,68,0,1,52x14,68,16{25x14,68,16,2,26x14,94,16,3}]}";
        assert_eq!(dump(&parse(s, Titles::Off).unwrap().root), s);
    }

    #[test]
    fn borders() {
        let root = parse(L0, Titles::Off).unwrap().root;
        assert_eq!(root.border_at(60, 5), Some((vec![0], true)));
        assert_eq!(root.border_at(70, 15), Some((vec![1, 0], false)));
        assert_eq!(root.border_at(90, 20), Some((vec![1, 1, 0], true)));
        assert_eq!(root.border_at(10, 10), None); // in a pane
    }

    // Each step as tmux's resize-pane made it (on the layout before it),
    // which moves the same border as its mouse here.
    #[test]
    fn resizes() {
        let steps: [(&[usize], i32, Titles, &str); 6] = [
            (&[0], 7, Titles::Off, "120x30,0,0{67x30,0,0,0,52x30,68,0[52x15,68,0,1,52x14,68,16{25x14,68,16,2,26x14,94,16,3}]}"),
            (&[1, 0], 4, Titles::Off, "120x30,0,0{67x30,0,0,0,52x30,68,0[52x19,68,0,1,52x10,68,20{25x10,68,20,2,26x10,94,20,3}]}"),
            (&[0], -30, Titles::Off, "120x30,0,0{37x30,0,0,0,82x30,38,0[82x19,38,0,1,82x10,38,20{40x10,38,20,2,41x10,79,20,3}]}"),
            (&[1, 1, 0], 20, Titles::Off, "120x30,0,0{37x30,0,0,0,82x30,38,0[82x19,38,0,1,82x10,38,20{60x10,38,20,2,21x10,99,20,3}]}"),
            (&[1, 0], -50, Titles::Off, "120x30,0,0{37x30,0,0,0,82x30,38,0[82x1,38,0,1,82x28,38,2{60x28,38,2,2,21x28,99,2,3}]}"),
            (&[1, 0], 60, Titles::Top, "120x30,0,0{37x30,0,0,0,82x30,38,0[82x28,38,0,1,82x1,38,29{60x1,38,29,2,21x1,99,29,3}]}"),
        ];
        let mut root = parse(L0, Titles::Off).unwrap().root;
        for (path, change, titles, want) in steps {
            root.resize(path, change, titles);
            let got = dump(&root);
            assert_eq!(got.split_once(',').unwrap().1, want, "{path:?} {change}");
        }
    }

    // With pane titles on top, a pane along the top keeps a row for its
    // title (as tmux's layout_resize_check).
    #[test]
    fn title_row_kept() {
        let mut root = parse(L0, Titles::Top).unwrap().root;
        root.resize(&[1, 0], -50, Titles::Top);
        assert_eq!(dump(&root).split_once(',').unwrap().1, "120x30,0,0{60x30,0,0,0,59x30,61,0[59x2,61,0,1,59x27,61,3{29x27,61,3,2,29x27,91,3,3}]}");
    }

    #[test]
    fn single() {
        let l = parse("a25d,80x20,0,0,0", Titles::Top).unwrap();
        assert_eq!(l.panes, vec![(0, Rect { x: 0, y: 1, w: 80, h: 19 })]);
        assert!(parse("garbage", Titles::Off).is_none());
        assert!(parse("a25d,80x20,0,0{", Titles::Off).is_none());
    }
}
