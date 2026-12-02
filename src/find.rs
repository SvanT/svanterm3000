// Find: a search bar over the window's top right (Ctrl+Shift+F) that
// looks through one pane's screen and history as the query is typed. Every
// match in view is highlighted (render.rs), the selected one in another
// color; Enter / F3 go to older matches, Shift with them to newer ones.
use crate::ghostty::{Mark, Search, Terminal};
use crate::render::DecorCell;
use crate::tmux::style::char_width;

/// The bar's widest.
const WIDTH: usize = 48;
const BG: u32 = 0x3c3c3c;
const FG: u32 = 0xf0f0f0;
const DIM: u32 = 0xa0a0a0;

pub struct Find {
    /// The pane searched (the active one when the bar opened).
    pub pane: u32,
    query: String,
    search: Search,
}

impl Find {
    pub fn new(pane: u32, term: &Terminal) -> Option<Find> {
        Some(Find { pane, query: String::new(), search: Search::new(term)? })
    }

    /// Typed text, or pasted (its first line).
    pub fn type_text(&mut self, text: &str) {
        let text = text.split(['\r', '\n']).next().unwrap_or("");
        let n = self.query.len();
        self.query.extend(text.chars().filter(|c| !c.is_control()));
        if self.query.len() != n {
            self.query_changed();
        }
    }

    /// Backspace: a character, or with Ctrl the word before the end.
    pub fn backspace(&mut self, word: bool) {
        if word {
            let kept = self.query.trim_end().rfind(' ').map_or(0, |i| i + 1);
            self.query.truncate(kept);
        } else {
            self.query.pop();
        }
        self.query_changed();
    }

    // Search for the new query and select its newest match.
    fn query_changed(&mut self) {
        self.search.set_needle(&self.query);
        self.search.run();
        self.search.select(true);
    }

    /// Enter / F3: the next match toward older output, or newer.
    pub fn step(&mut self, older: bool) {
        self.search.run();
        self.search.select(older);
    }

    /// Catch up with the pane's terminal (output, a reload of its history)
    /// and return the matches in view (its size `cols` x `rows`), sorted by
    /// row. A selection lost (the terminal was reset) goes to the newest.
    pub fn marks(&mut self, term: &Terminal, cols: u16, rows: u16) -> Vec<Mark> {
        self.search.run();
        let (total, index) = self.search.count();
        if total > 0 && index.is_none() {
            self.search.select(true);
        }
        let mut m = self.search.marks(term, cols, rows);
        m.sort_by_key(|m| (m.row, m.a));
        m
    }

    /// The bar for a window `cols` wide: its cells from its first column,
    /// that column, and the column of the text cursor.
    pub fn bar(&self, cols: u16) -> (Vec<Option<DecorCell>>, u16, u16) {
        let width = WIDTH.min(cols as usize);
        let (total, index) = self.search.count();
        let count = match (self.query.is_empty(), total, index) {
            (true, _, _) => String::new(),
            (false, 0, _) => "no matches".to_string(),
            (false, n, Some(i)) => format!("{}/{n}", i + 1),
            (false, n, None) => format!("{n}"),
        };
        let label = " Find: ";
        // The query's end, as much as fits before the count.
        let room = width.saturating_sub(label.len() + count.len() + 3);
        let mut shown: Vec<char> = Vec::new();
        let mut used = 0;
        for c in self.query.chars().rev() {
            let w = char_width(c);
            if used + w > room {
                break;
            }
            used += w;
            shown.push(c);
        }
        shown.reverse();
        let mut cells: Vec<Option<DecorCell>> = vec![Some(DecorCell { ch: ' ' as u32, fg: FG, bg: BG, bold: false, underline: false, wide: false }); width];
        let put = |x: usize, c: char, fg: u32, cells: &mut Vec<Option<DecorCell>>| -> usize {
            let w = char_width(c);
            if x + w > width {
                return x;
            }
            cells[x] = Some(DecorCell { ch: c as u32, fg, bg: BG, bold: false, underline: false, wide: w == 2 });
            if w == 2 {
                cells[x + 1] = Some(DecorCell { ch: 0, fg, bg: BG, bold: false, underline: false, wide: false });
            }
            x + w
        };
        let mut x = 0;
        for c in label.chars() {
            x = put(x, c, DIM, &mut cells);
        }
        for &c in &shown {
            x = put(x, c, FG, &mut cells);
        }
        let cursor = x;
        let mut cx = width.saturating_sub(count.len() + 1);
        for c in count.chars() {
            cx = put(cx, c, DIM, &mut cells);
        }
        let x0 = cols as usize - width;
        (cells, x0 as u16, (x0 + cursor.min(width - 1)) as u16)
    }
}
