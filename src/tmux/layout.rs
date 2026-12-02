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
    let mut p = Parser { s: rest.as_bytes(), i: 0, panes: Vec::new() };
    let root = p.cell()?;
    let mut panes = p.panes;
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
    Some(Layout { w: root.w, h: root.h, panes })
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
    panes: Vec<(u32, Rect)>,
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
    fn cell(&mut self) -> Option<Rect> {
        let w = self.number()? as u16;
        self.eat(b'x').then_some(())?;
        let h = self.number()? as u16;
        self.eat(b',').then_some(())?;
        let x = self.number()? as u16;
        self.eat(b',').then_some(())?;
        let y = self.number()? as u16;
        let r = Rect { x, y, w, h };
        if self.eat(b',') {
            let id = self.number()?;
            self.panes.push((id, r));
        } else if self.eat(b'{') || self.eat(b'[') {
            loop {
                self.cell()?;
                if self.eat(b'}') || self.eat(b']') {
                    break;
                }
                self.eat(b',').then_some(())?;
            }
        } else {
            return None;
        }
        Some(r)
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

    #[test]
    fn single() {
        let l = parse("a25d,80x20,0,0,0", Titles::Top).unwrap();
        assert_eq!(l.panes, vec![(0, Rect { x: 0, y: 1, w: 80, h: 19 })]);
        assert!(parse("garbage", Titles::Off).is_none());
        assert!(parse("a25d,80x20,0,0{", Titles::Off).is_none());
    }
}
