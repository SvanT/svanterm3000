// tmux's copy mode, drawn by the app in control mode (where tmux doesn't
// draw it for us). A port of tmux's window-copy.c and grid-reader.c (tmux
// master, December 2026): the same state, the same motions, selections,
// searches and copies, so the user's copy-mode bindings behave as in a
// normal tmux client. Function names follow tmux's (window_copy_ dropped).
//
// Coordinates are tmux's: the grid holds `hsize` rows of history and then
// the `sy` rows of the screen; py is a row in it (0: the oldest), `oy` how
// far the view is scrolled back, and (cx, cy) the cursor in the view, so
// the cursor's row is hsize + cy - oy.
//
// Differences from tmux, all small: searches are literal (tmux uses a regex
// when the text has one of ^$*+()?[].\ in it), the search count is always
// exact (tmux gives up counting after a while), line numbers and
// copy-mode-position-format's time aren't shown, and copy-pipe commands
// aren't run (the text goes to the clipboard and a tmux buffer).

use std::rc::Rc;

/// tmux's WHITESPACE.
const WHITESPACE: &str = "\t ";

/// A row of the grid: its cells and whether it wraps onto the next.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Row {
    // A codepoint per cell; PAD for the cell a wide character's right half
    // takes; GRAPHEME | i for a cluster of several codepoints (extra[i]).
    // Past the end the cells are spaces (tmux's cellsize).
    cells: Vec<u32>,
    extra: Vec<String>,
    pub wrapped: bool,
}

const PAD: u32 = u32::MAX;
const GRAPHEME: u32 = 0x8000_0000;

/// A cell's text.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Text<'a> {
    Pad,
    Char(char),
    Str(&'a str),
}

impl Row {
    pub fn new(wrapped: bool) -> Row {
        Row { cells: Vec::new(), extra: Vec::new(), wrapped }
    }

    pub fn push(&mut self, c: char) {
        self.cells.push(c as u32);
    }

    pub fn push_pad(&mut self) {
        self.cells.push(PAD);
    }

    pub fn push_cluster(&mut self, s: &str) {
        let mut it = s.chars();
        match (it.next(), it.next()) {
            (Some(c), None) => self.push(c),
            (None, _) => self.push(' '),
            _ => {
                self.cells.push(GRAPHEME | self.extra.len() as u32);
                self.extra.push(s.to_string());
            }
        }
    }

    /// Drop trailing spaces (unwritten cells), as tmux's cellsize leaves
    /// them out.
    pub fn trim(&mut self) {
        while self.cells.last() == Some(&(' ' as u32)) {
            self.cells.pop();
        }
    }

    pub fn cellsize(&self) -> u32 {
        self.cells.len() as u32
    }

    pub fn text(&self, x: u32) -> Text<'_> {
        match self.cells.get(x as usize) {
            None => Text::Char(' '),
            Some(&PAD) => Text::Pad,
            Some(&c) if c & GRAPHEME != 0 => Text::Str(&self.extra[(c & !GRAPHEME) as usize]),
            Some(&c) => Text::Char(char::from_u32(c).unwrap_or(' ')),
        }
    }

    pub fn padding(&self, x: u32) -> bool {
        self.cells.get(x as usize) == Some(&PAD)
    }

    fn is_space(&self, x: u32) -> bool {
        self.text(x) == Text::Char(' ')
    }

    // The cell's width: 2 for a wide character, 0 for padding.
    fn width(&self, x: u32) -> u32 {
        if self.padding(x) {
            0
        } else if self.padding(x + 1) {
            2
        } else {
            1
        }
    }

    pub(crate) fn push_text(&self, x: u32, out: &mut String) {
        match self.text(x) {
            Text::Pad => {}
            Text::Char(c) => out.push(c),
            Text::Str(s) => out.push_str(s),
        }
    }
}

/// What copy mode reads: a pane's history and screen.
pub trait Grid {
    /// Columns.
    fn sx(&self) -> u32;
    /// Screen rows.
    fn sy(&self) -> u32;
    /// Rows of history above the screen.
    fn hsize(&self) -> u32;
    /// Row `py`, 0 being the oldest (hsize + sy rows in all).
    fn row(&self, py: u32) -> Rc<Row>;
}

// grid.c

fn line_length(g: &dyn Grid, py: u32) -> u32 {
    let r = g.row(py);
    let mut px = r.cellsize().min(g.sx());
    while px > 0 && !r.padding(px - 1) && r.is_space(px - 1) {
        px -= 1;
    }
    px
}

fn line_limit(g: &dyn Grid, py: u32) -> u32 {
    let mut px = line_length(g, py);
    if px == 0 {
        return 0;
    }
    px -= 1;
    let r = g.row(py);
    while px > 0 && r.padding(px) {
        px -= 1;
    }
    px
}

fn has_whitespace(t: Text) -> bool {
    match t {
        Text::Char(c) => c == ' ' || c == '\t' || (c as u32 > 127 && c.is_whitespace()),
        _ => false,
    }
}

fn cstrhas(set: &str, t: Text) -> bool {
    match t {
        Text::Char(c) => set.contains(c),
        Text::Str(s) => set.contains(s),
        Text::Pad => false,
    }
}

// The width of the character at px if it's in `set` (whitespace: any
// space), 0 if not.
fn in_set(g: &dyn Grid, px: u32, py: u32, set: &str) -> u32 {
    let r = g.row(py);
    let has_space = set.contains(' ');
    let has_tab = set.contains('\t');
    if r.padding(px) {
        if !has_tab && !has_space {
            return 0;
        }
        let mut pxx = px;
        loop {
            pxx -= 1;
            if !(pxx > 0 && r.padding(pxx)) {
                break;
            }
        }
        if has_space && has_whitespace(r.text(pxx)) {
            return r.width(pxx).saturating_sub(px - pxx);
        }
        return 0;
    }
    if has_space && has_whitespace(r.text(px)) {
        return r.width(px).max(1);
    }
    cstrhas(set, r.text(px)) as u32
}

// grid-reader.c

struct Reader {
    cx: u32,
    cy: u32,
}

impl Reader {
    fn last(g: &dyn Grid) -> u32 {
        g.hsize() + g.sy() - 1
    }

    fn line_length(&self, g: &dyn Grid) -> u32 {
        line_length(g, self.cy)
    }

    fn in_set(&self, g: &dyn Grid, set: &str) -> u32 {
        in_set(g, self.cx, self.cy, set)
    }

    fn cursor_right(&mut self, g: &dyn Grid, wrap: bool, all: bool, onemore: bool) {
        let px = if all {
            g.sx()
        } else if onemore {
            self.line_length(g)
        } else {
            line_limit(g, self.cy)
        };
        if wrap && self.cx >= px && self.cy < Self::last(g) {
            self.start_of_line(g, false);
            self.cursor_down(g);
        } else if self.cx < px {
            self.cx += 1;
            let r = g.row(self.cy);
            while self.cx < px && r.padding(self.cx) {
                self.cx += 1;
            }
        }
    }

    fn cursor_left(&mut self, g: &dyn Grid, wrap: bool) {
        let r = g.row(self.cy);
        while self.cx > 0 && r.padding(self.cx) {
            self.cx -= 1;
        }
        if self.cx == 0 && self.cy > 0 && (wrap || g.row(self.cy - 1).wrapped) {
            self.cursor_up(g);
            self.end_of_line(g, false, false);
        } else if self.cx > 0 {
            self.cx -= 1;
        }
    }

    fn cursor_down(&mut self, g: &dyn Grid) {
        if self.cy < Self::last(g) {
            self.cy += 1;
        }
        let r = g.row(self.cy);
        while self.cx > 0 && r.padding(self.cx) {
            self.cx -= 1;
        }
    }

    fn cursor_up(&mut self, g: &dyn Grid) {
        if self.cy > 0 {
            self.cy -= 1;
        }
        let r = g.row(self.cy);
        while self.cx > 0 && r.padding(self.cx) {
            self.cx -= 1;
        }
    }

    fn start_of_line(&mut self, g: &dyn Grid, wrap: bool) {
        if wrap {
            while self.cy > 0 && g.row(self.cy - 1).wrapped {
                self.cy -= 1;
            }
        }
        self.cx = 0;
    }

    fn end_of_line(&mut self, g: &dyn Grid, wrap: bool, all: bool) {
        if wrap {
            let yy = Self::last(g);
            while self.cy < yy && g.row(self.cy).wrapped {
                self.cy += 1;
            }
        }
        self.cx = if all { g.sx() } else { self.line_length(g) };
    }

    fn handle_wrap(&mut self, g: &dyn Grid, xx: &mut u32, yy: u32) -> bool {
        while self.cx > *xx {
            if self.cy == yy {
                return false;
            }
            self.start_of_line(g, false);
            self.cursor_down(g);
            *xx = if g.row(self.cy).wrapped { g.sx() - 1 } else { self.line_length(g) };
        }
        true
    }

    fn next_word(&mut self, g: &dyn Grid, separators: &str) {
        let mut xx = if g.row(self.cy).wrapped { g.sx() - 1 } else { self.line_length(g) };
        let yy = Self::last(g);
        if !self.handle_wrap(g, &mut xx, yy) {
            return;
        }
        if self.in_set(g, WHITESPACE) == 0 {
            if self.in_set(g, separators) != 0 {
                loop {
                    self.cx += 1;
                    if !(self.handle_wrap(g, &mut xx, yy) && self.in_set(g, separators) != 0 && self.in_set(g, WHITESPACE) == 0) {
                        break;
                    }
                }
            } else {
                loop {
                    self.cx += 1;
                    if !(self.handle_wrap(g, &mut xx, yy) && !(self.in_set(g, separators) != 0 || self.in_set(g, WHITESPACE) != 0)) {
                        break;
                    }
                }
            }
        }
        while self.handle_wrap(g, &mut xx, yy) {
            let width = self.in_set(g, WHITESPACE);
            if width == 0 {
                break;
            }
            self.cx += width;
        }
    }

    fn next_word_end(&mut self, g: &dyn Grid, separators: &str) {
        let mut xx = if g.row(self.cy).wrapped { g.sx() - 1 } else { self.line_length(g) };
        let yy = Self::last(g);
        while self.handle_wrap(g, &mut xx, yy) {
            if self.in_set(g, WHITESPACE) != 0 {
                self.cx += 1;
            } else if self.in_set(g, separators) != 0 {
                loop {
                    self.cx += 1;
                    if !(self.handle_wrap(g, &mut xx, yy) && self.in_set(g, separators) != 0 && self.in_set(g, WHITESPACE) == 0) {
                        break;
                    }
                }
                return;
            } else {
                loop {
                    self.cx += 1;
                    if !(self.handle_wrap(g, &mut xx, yy) && !(self.in_set(g, WHITESPACE) != 0 || self.in_set(g, separators) != 0)) {
                        break;
                    }
                }
                return;
            }
        }
    }

    fn previous_word(&mut self, g: &dyn Grid, separators: &str, already: bool, stop_at_eol: bool) {
        let word_is_letters;
        if already || self.in_set(g, WHITESPACE) != 0 {
            loop {
                if self.cx > 0 {
                    self.cx -= 1;
                    if self.in_set(g, WHITESPACE) == 0 {
                        word_is_letters = self.in_set(g, separators) == 0;
                        break;
                    }
                } else {
                    if self.cy == 0 {
                        return;
                    }
                    self.cursor_up(g);
                    self.end_of_line(g, false, false);
                    if stop_at_eol && self.cx > 0 {
                        let oldx = self.cx;
                        self.cx -= 1;
                        let at_eol = self.in_set(g, WHITESPACE) != 0;
                        self.cx = oldx;
                        if at_eol {
                            word_is_letters = false;
                            break;
                        }
                    }
                }
            }
        } else {
            word_is_letters = self.in_set(g, separators) == 0;
        }
        let (mut oldx, mut oldy);
        loop {
            oldx = self.cx;
            oldy = self.cy;
            if self.cx == 0 {
                if self.cy == 0 || !g.row(self.cy - 1).wrapped {
                    break;
                }
                self.cursor_up(g);
                self.end_of_line(g, false, true);
            }
            if self.cx > 0 {
                self.cx -= 1;
            }
            if !(self.in_set(g, WHITESPACE) == 0 && word_is_letters != (self.in_set(g, separators) != 0)) {
                break;
            }
        }
        self.cx = oldx;
        self.cy = oldy;
    }

    fn cell_equals(r: &Row, px: u32, jc: &str) -> bool {
        match r.text(px) {
            Text::Pad => false,
            Text::Char(c) => jc.chars().eq(std::iter::once(c)),
            Text::Str(s) => s == jc,
        }
    }

    fn jump(&mut self, g: &dyn Grid, jc: &str) -> bool {
        let mut px = self.cx;
        let yy = Self::last(g);
        let mut py = self.cy;
        while py <= yy {
            let xx = line_length(g, py);
            let r = g.row(py);
            while px < xx {
                if Self::cell_equals(&r, px, jc) {
                    self.cx = px;
                    self.cy = py;
                    return true;
                }
                px += 1;
            }
            if py == yy || !r.wrapped {
                return false;
            }
            px = 0;
            py += 1;
        }
        false
    }

    fn jump_back(&mut self, g: &dyn Grid, jc: &str) -> bool {
        let mut xx = self.cx + 1;
        let mut py = self.cy + 1;
        while py > 0 {
            let r = g.row(py - 1);
            let mut px = xx;
            while px > 0 {
                if Self::cell_equals(&r, px - 1, jc) {
                    self.cx = px - 1;
                    self.cy = py - 1;
                    return true;
                }
                px -= 1;
            }
            if py == 1 || !g.row(py - 2).wrapped {
                return false;
            }
            xx = line_length(g, py - 2);
            py -= 1;
        }
        false
    }

    fn back_to_indentation(&mut self, g: &dyn Grid) {
        let yy = Self::last(g);
        let (oldx, oldy) = (self.cx, self.cy);
        self.start_of_line(g, true);
        let mut py = self.cy;
        while py <= yy {
            let xx = line_length(g, py);
            let r = g.row(py);
            for px in 0..xx {
                if !r.is_space(px) && !r.padding(px) {
                    self.cx = px;
                    self.cy = py;
                    return;
                }
            }
            if !r.wrapped {
                break;
            }
            py += 1;
        }
        self.cx = oldx;
        self.cy = oldy;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Drag {
    None,
    EndSel,
    Sel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LineSel {
    None,
    LeftRight,
    RightLeft,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SelMode {
    Char,
    Word,
    Line,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Jump {
    None,
    Forward,
    Backward,
    ToForward,
    ToBackward,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SearchType {
    None,
    Up,
    Down,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RelPos {
    Above,
    OnScreen,
    Below,
}

/// The options copy mode reads.
#[derive(Clone, Debug)]
pub struct Options {
    /// mode-keys vi (else emacs).
    pub vi: bool,
    pub wrap_search: bool,
    pub word_separators: String,
}

impl Default for Options {
    fn default() -> Options {
        Options { vi: true, wrap_search: true, word_separators: "!\"#$%&'()*+,-./:;<=>?@[\\]^`{|}~".into() }
    }
}

/// Where a search found its text: each match's first cell (row * sx +
/// column, so a match continues across wrapped rows) and width, in order.
struct Matches {
    needle: String,
    starts: Vec<u64>,
    widths: Vec<u32>,
    sx: u32,
    // Direction while previewing. Enter can reuse this index for a first
    // search, which starts differently from repeating an existing search.
    preview: Option<bool>,
}

impl Matches {
    fn new(g: &dyn Grid, needle: &str) -> Self {
        Self { needle: needle.to_string(), starts: Vec::new(), widths: Vec::new(), sx: g.sx(), preview: None }
    }

    fn scan(&mut self, g: &dyn Grid, rows: std::ops::Range<u32>) {
        let cis = CopyMode::is_lowercase(&self.needle);
        for py in rows {
            let mut px = 0;
            while let Some((p, w)) = CopyMode::search_lr(g, &self.needle, py, px, self.sx, cis) {
                self.starts.push(py as u64 * self.sx as u64 + p as u64);
                self.widths.push(w.max(1));
                px = p + w.max(1);
            }
        }
    }

    fn at(&self, pos: u64) -> Option<usize> {
        let i = self.starts.partition_point(|&s| s <= pos);
        (i > 0 && pos < self.starts[i - 1] + self.widths[i - 1] as u64).then(|| i - 1)
    }
}

// While typing, show nearby matches immediately. Finish indexing the frozen
// grid between input messages. Another edit replaces this work entirely.
struct Preview {
    down: bool,
    next: u32,
    matches: Matches,
}

/// What a command asks of the caller.
#[derive(Debug, Default, PartialEq)]
pub struct Outcome {
    /// Leave copy mode.
    pub cancel: bool,
    /// Text copied: to the clipboard and a new tmux buffer, or appended to
    /// the newest buffer.
    pub copy: Option<String>,
    pub append: bool,
    /// refresh-now: show what the pane printed since copy mode began.
    pub refresh: bool,
}

/// A highlighted run of cells in the view: row, first and last column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    pub row: u32,
    pub a: u32,
    pub b: u32,
    pub kind: SpanKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpanKind {
    Selection,
    Mark,
    CurrentMatch,
    Match,
}

/// One pane's copy mode (tmux's window_copy_mode_data).
pub struct CopyMode {
    pub opts: Options,
    pub cx: u32,
    pub cy: u32,
    pub oy: u32,
    // The selection's start and end (absolute rows); its anchors for word
    // and line selections; where a word or line selection began.
    selx: u32,
    sely: u32,
    endselx: u32,
    endsely: u32,
    selrx: u32,
    selry: u32,
    endselrx: u32,
    endselry: u32,
    dx: u32,
    dy: u32,
    // A selection is shown (tmux's screen.sel).
    sel: bool,
    cursordrag: Drag,
    lineflag: LineSel,
    pub rectflag: bool,
    selflag: SelMode,
    separators: String,
    keepflag: bool,
    lastcx: u32,
    lastsx: u32,
    pub scroll_exit: bool,
    pub hide_position: bool,
    jumptype: Jump,
    jumpchar: String,
    mx: u32,
    my: u32,
    showmark: bool,
    searchtype: SearchType,
    searchstr: Option<String>,
    // Where an incremental search began (cx, cy, oy).
    search_start: Option<(u32, u32, u32)>,
    preview: Option<Preview>,
    matches: Option<Matches>,
    /// The count (send-keys -N, or typed digits) for the next command.
    pub prefix: u32,
}

impl CopyMode {
    /// Enter copy mode on a pane whose cursor is at (cx, cy) on its screen
    /// (window_copy_init).
    pub fn new(g: &dyn Grid, opts: Options, cx: u32, cy: u32) -> CopyMode {
        let sy = g.sy();
        let mut c = CopyMode {
            opts,
            cx: 0,
            cy: 0,
            oy: 0,
            selx: 0,
            sely: 0,
            endselx: 0,
            endsely: 0,
            selrx: 0,
            selry: 0,
            endselrx: 0,
            endselry: 0,
            dx: 0,
            dy: 0,
            sel: false,
            cursordrag: Drag::None,
            lineflag: LineSel::None,
            rectflag: false,
            selflag: SelMode::Char,
            separators: String::new(),
            keepflag: false,
            lastcx: 0,
            lastsx: 0,
            scroll_exit: false,
            hide_position: false,
            jumptype: Jump::None,
            jumpchar: String::new(),
            mx: 0,
            my: 0,
            showmark: false,
            searchtype: SearchType::None,
            searchstr: None,
            search_start: None,
            preview: None,
            matches: None,
            prefix: 1,
        };
        c.cy = cy.min(sy.saturating_sub(1));
        c.cx = cx;
        let py = g.hsize() + c.cy;
        c.mx = c.cx;
        c.my = py;
        c
    }

    fn py(&self, g: &dyn Grid) -> u32 {
        g.hsize() + self.cy - self.oy
    }

    /// The grid changed under copy mode: `grown` rows of history came in
    /// above (a reload), or the pane was resized. Keep the view where it
    /// was relative to the bottom, and everything else on its text.
    pub fn regrid(&mut self, g: &dyn Grid, grown: i64) {
        let shift = |v: &mut u32| *v = (*v as i64 + grown).max(0) as u32;
        for v in [&mut self.sely, &mut self.endsely, &mut self.selry, &mut self.endselry, &mut self.dy, &mut self.my] {
            shift(v);
        }
        let last = (g.hsize() + g.sy()).saturating_sub(1);
        for v in [&mut self.sely, &mut self.endsely, &mut self.selry, &mut self.endselry, &mut self.dy, &mut self.my] {
            *v = (*v).min(last);
        }
        self.oy = self.oy.min(g.hsize());
        self.cy = self.cy.min(g.sy().saturating_sub(1));
        if let Some((x, y, back)) = self.search_start.as_mut() {
            *x = (*x).min(g.sx() - 1);
            *y = (*y).min(g.sy() - 1);
            *back = (*back).min(g.hsize());
        }
        if let Some(m) = self.matches.take() && let Some(down) = m.preview {
            self.search_preview(g, down, Some(&m.needle));
            return;
        }
        self.preview = None;
        if let Some(s) = self.searchstr.clone().filter(|_| self.searchtype != SearchType::None) {
            self.search_marks(g, &s);
        }
        let limit = self.cursor_limit(g, self.py(g), self.rectflag);
        if self.cx > limit {
            self.cx = limit;
        }
    }

    /// Output came in below (refresh-now): `grown` rows went into the
    /// history. The view stays on its text, or at the bottom if it was.
    pub fn grew_below(&mut self, g: &dyn Grid, grown: i64) {
        let follow = self.oy == 0 && self.cy == g.sy() - 1;
        if !follow {
            self.oy = (self.oy as i64 + grown).clamp(0, g.hsize() as i64) as u32;
        }
        self.regrid(g, 0);
    }

    fn cursor_limit(&self, g: &dyn Grid, py: u32, allow_onemore: bool) -> u32 {
        if allow_onemore || !self.opts.vi {
            line_length(g, py)
        } else {
            line_limit(g, py)
        }
    }

    fn find_length(&self, g: &dyn Grid, py: u32) -> u32 {
        line_length(g, py)
    }

    fn follow_end_of_line(&self, px: u32) -> bool {
        if self.keepflag || self.cx == px {
            return false;
        }
        self.cx >= self.lastsx || self.cx > px
    }

    fn update_cursor(&mut self, g: &dyn Grid, mut cx: u32, cy: u32, keep_column: bool) {
        if !keep_column && !self.rectflag && cy < g.sy() {
            let allow_onemore = self.sel && self.rectflag;
            let py = g.hsize() + cy - self.oy;
            let maxx = self.cursor_limit(g, py, allow_onemore);
            if cx > maxx {
                cx = maxx;
            }
        }
        self.cx = cx;
        self.cy = cy;
    }

    fn start_selection(&mut self, g: &dyn Grid) {
        self.selx = self.cx;
        self.sely = self.py(g);
        self.endselx = self.selx;
        self.endsely = self.sely;
        self.cursordrag = Drag::EndSel;
        self.set_selection(g, false);
    }

    fn synchronize_cursor_end(&mut self, g: &dyn Grid, mut begin: bool, no_reset: bool) {
        let mut xx = self.cx;
        let mut yy = self.py(g);
        match self.selflag {
            SelMode::Word => {
                if no_reset {
                } else {
                    begin = false;
                    if self.dy > yy || (self.dy == yy && self.dx > xx) {
                        let seps = self.separators.clone();
                        (xx, yy) = self.previous_word_pos(g, &seps);
                        begin = true;
                        self.endselx = self.endselrx;
                        self.endsely = self.endselry;
                    } else {
                        if xx >= self.find_length(g, yy) || in_set(g, xx + 1, yy, WHITESPACE) == 0 {
                            let seps = self.separators.clone();
                            (xx, yy) = self.next_word_end_pos(g, &seps);
                        }
                        self.selx = self.selrx;
                        self.sely = self.selry;
                    }
                }
            }
            SelMode::Line => {
                if !no_reset {
                    begin = false;
                    if self.dy > yy {
                        xx = 0;
                        begin = true;
                        self.endselx = self.endselrx;
                        self.endsely = self.endselry;
                    } else {
                        if yy < self.endselry {
                            yy = self.endselry;
                        }
                        xx = self.find_length(g, yy);
                        self.selx = self.selrx;
                        self.sely = self.selry;
                    }
                }
            }
            SelMode::Char => {}
        }
        if begin {
            self.selx = xx;
            self.sely = yy;
        } else {
            self.endselx = xx;
            self.endsely = yy;
        }
    }

    fn synchronize_cursor(&mut self, g: &dyn Grid, no_reset: bool) {
        match self.cursordrag {
            Drag::EndSel => self.synchronize_cursor_end(g, false, no_reset),
            Drag::Sel => self.synchronize_cursor_end(g, true, no_reset),
            Drag::None => {}
        }
    }

    fn adjust_selection(&self, g: &dyn Grid, sx: u32, sy: u32) -> (RelPos, u32, u32) {
        let ty = g.hsize() - self.oy;
        if sy < ty {
            (RelPos::Above, if self.rectflag { sx } else { 0 }, 0)
        } else if sy > ty + g.sy() - 1 {
            (RelPos::Below, if self.rectflag { sx } else { g.sx() - 1 }, g.sy() - 1)
        } else {
            (RelPos::OnScreen, sx, sy - ty)
        }
    }

    fn set_selection(&mut self, g: &dyn Grid, no_reset: bool) -> bool {
        self.synchronize_cursor(g, no_reset);
        let (start, _, _) = self.adjust_selection(g, self.selx, self.sely);
        let (end, _, _) = self.adjust_selection(g, self.endselx, self.endsely);
        if start == end && start != RelPos::OnScreen {
            return false;
        }
        self.sel = true;
        true
    }

    fn update_selection(&mut self, g: &dyn Grid, no_reset: bool) -> bool {
        if !self.sel && self.lineflag == LineSel::None {
            return false;
        }
        self.set_selection(g, no_reset)
    }

    fn update_selection_view(&mut self, g: &dyn Grid, no_reset: bool) -> bool {
        if self.cursordrag != Drag::None {
            return self.update_selection(g, no_reset);
        }
        let saved = (self.selx, self.sely, self.endselx, self.endsely);
        let changed = self.update_selection(g, true);
        (self.selx, self.sely, self.endselx, self.endsely) = saved;
        changed
    }

    fn clear_selection(&mut self, g: &dyn Grid) {
        self.sel = false;
        self.cursordrag = Drag::None;
        self.lineflag = LineSel::None;
        self.selflag = SelMode::Char;
        let py = self.py(g);
        let px = self.cursor_limit(g, py, self.rectflag);
        if self.cx > px {
            self.update_cursor(g, px, self.cy, false);
        }
    }

    fn acquire_cursor_up(&mut self, g: &dyn Grid, hsize: u32, oy: u32, px: u32, py: u32) {
        let yy = hsize - oy;
        let (mut ny, cy) = if py < yy { (yy - py, 0) } else { (0, py - yy) };
        while ny > 0 {
            self.cursor_up(g, true);
            ny -= 1;
        }
        self.update_cursor(g, px, cy, false);
        self.update_selection(g, false);
    }

    fn acquire_cursor_down(&mut self, g: &dyn Grid, hsize: u32, sy: u32, oy: u32, px: u32, py: u32, no_reset: bool) {
        let cy = (py + oy).saturating_sub(hsize);
        let yy = sy - 1;
        let mut ny = cy.saturating_sub(yy);
        while ny > 0 {
            self.cursor_down(g, true);
            ny -= 1;
        }
        self.update_cursor(g, px, cy.min(yy), false);
        self.update_selection(g, no_reset);
    }

    fn reader(&self, g: &dyn Grid) -> Reader {
        Reader { cx: self.cx, cy: self.py(g) }
    }

    fn cursor_start_of_line(&mut self, g: &dyn Grid) {
        let hsize = g.hsize();
        let mut r = self.reader(g);
        r.start_of_line(g, true);
        self.acquire_cursor_up(g, hsize, self.oy, r.cx, r.cy);
    }

    fn cursor_back_to_indentation(&mut self, g: &dyn Grid) {
        let hsize = g.hsize();
        let mut r = self.reader(g);
        r.back_to_indentation(g);
        self.acquire_cursor_up(g, hsize, self.oy, r.cx, r.cy);
    }

    fn cursor_end_of_line(&mut self, g: &dyn Grid) {
        let hsize = g.hsize();
        let mut r = self.reader(g);
        let rect = self.sel && self.rectflag;
        r.end_of_line(g, true, rect);
        let mut px = r.cx;
        if !rect {
            px = self.cursor_limit(g, r.cy, false);
        }
        self.acquire_cursor_down(g, hsize, g.sy(), self.oy, px, r.cy, false);
    }

    fn other_end(&mut self, g: &dyn Grid) {
        if !self.sel && self.lineflag == LineSel::None {
            return;
        }
        self.lineflag = match self.lineflag {
            LineSel::LeftRight => LineSel::RightLeft,
            LineSel::RightLeft => LineSel::LeftRight,
            LineSel::None => LineSel::None,
        };
        self.cursordrag = match self.cursordrag {
            Drag::None | Drag::Sel => Drag::EndSel,
            Drag::EndSel => Drag::Sel,
        };
        let (selx, sely) = if self.cursordrag == Drag::Sel { (self.selx, self.sely) } else { (self.endselx, self.endsely) };
        let cy = self.cy;
        let yy = self.py(g);
        self.cx = selx;
        let hsize = g.hsize();
        let sy = g.sy();
        if sely < hsize - self.oy {
            self.oy = hsize - sely;
            self.cy = 0;
        } else if sely > hsize - self.oy + sy {
            self.oy = (hsize + sy - 1).saturating_sub(sely);
            self.cy = sy - 1;
        } else {
            self.cy = (cy + sely).saturating_sub(yy);
        }
        let yy = self.py(g);
        let limit = self.cursor_limit(g, yy, self.rectflag);
        if !self.keepflag && self.cx > limit {
            self.cx = limit;
        }
        self.update_selection(g, true);
    }

    fn cursor_left(&mut self, g: &dyn Grid) {
        let hsize = g.hsize();
        let mut r = self.reader(g);
        r.cursor_left(g, true);
        self.acquire_cursor_up(g, hsize, self.oy, r.cx, r.cy);
    }

    fn cursor_right(&mut self, g: &dyn Grid, all: bool) {
        let hsize = g.hsize();
        let onemore = !self.opts.vi;
        let mut r = self.reader(g);
        r.cursor_right(g, true, all, onemore);
        self.acquire_cursor_down(g, hsize, g.sy(), self.oy, r.cx, r.cy, false);
    }

    fn cursor_up(&mut self, g: &dyn Grid, scroll_only: bool) {
        let norectsel = !self.sel || !self.rectflag;
        let oy = self.py(g);
        let ox = self.find_length(g, oy);
        if norectsel && (self.keepflag || self.cx != ox) {
            self.lastcx = self.cx;
            self.lastsx = ox;
        }
        if self.lineflag == LineSel::LeftRight && oy == self.sely {
            self.other_end(g);
        }
        let sy = g.sy();
        if scroll_only && self.opts.vi && self.cy < sy - 1 {
            self.update_cursor(g, self.cx, self.cy + 1, self.keepflag);
        }
        if scroll_only || self.cy == 0 {
            if norectsel {
                self.cx = self.lastcx;
            }
            self.scroll_down(g, 1);
        } else {
            if norectsel {
                self.update_cursor(g, self.lastcx, self.cy - 1, self.keepflag);
            } else {
                self.update_cursor(g, self.cx, self.cy - 1, false);
            }
            self.update_selection(g, false);
        }
        self.after_vertical(g, norectsel);
    }

    fn cursor_down(&mut self, g: &dyn Grid, scroll_only: bool) {
        let norectsel = !self.sel || !self.rectflag;
        let oy = self.py(g);
        let ox = self.find_length(g, oy);
        if norectsel && (self.keepflag || self.cx != ox) {
            self.lastcx = self.cx;
            self.lastsx = ox;
        }
        if self.lineflag == LineSel::RightLeft && oy == self.endsely {
            self.other_end(g);
        }
        let sy = g.sy();
        if scroll_only && self.opts.vi && self.cy > 0 {
            self.update_cursor(g, self.cx, self.cy - 1, self.keepflag);
        }
        if scroll_only || self.cy == sy - 1 {
            if norectsel {
                self.cx = self.lastcx;
            }
            self.scroll_up(g, 1);
        } else {
            if norectsel {
                self.update_cursor(g, self.lastcx, self.cy + 1, self.keepflag);
            } else {
                self.update_cursor(g, self.cx, self.cy + 1, false);
            }
            self.update_selection(g, false);
        }
        self.after_vertical(g, norectsel);
    }

    // The end of cursor_up and cursor_down. (In these three: tmux 3.8's
    // find_length where master has cursor_limit, and no drag test.)
    fn after_vertical(&mut self, g: &dyn Grid, norectsel: bool) {
        if norectsel {
            let py = self.py(g);
            let px = self.find_length(g, py);
            if self.follow_end_of_line(px) {
                self.update_cursor(g, px, self.cy, false);
                self.update_selection(g, false);
            }
        }
        match self.lineflag {
            LineSel::LeftRight => {
                let py = self.py(g);
                let px = if self.rectflag { g.sx() } else { self.find_length(g, py) };
                self.update_cursor(g, px, self.cy, false);
                self.update_selection(g, false);
            }
            LineSel::RightLeft => {
                self.update_cursor(g, 0, self.cy, false);
                self.update_selection(g, false);
            }
            LineSel::None => {}
        }
    }

    fn cursor_jump(&mut self, g: &dyn Grid) {
        let hsize = g.hsize();
        let mut r = Reader { cx: self.cx + 1, cy: self.py(g) };
        let jc = self.jumpchar.clone();
        if r.jump(g, &jc) {
            self.acquire_cursor_down(g, hsize, g.sy(), self.oy, r.cx, r.cy, false);
        }
    }

    fn cursor_jump_back(&mut self, g: &dyn Grid) {
        let hsize = g.hsize();
        let mut r = self.reader(g);
        r.cursor_left(g, false);
        let jc = self.jumpchar.clone();
        if r.jump_back(g, &jc) {
            self.acquire_cursor_up(g, hsize, self.oy, r.cx, r.cy);
        }
    }

    fn cursor_jump_to(&mut self, g: &dyn Grid) {
        let hsize = g.hsize();
        let mut r = Reader { cx: self.cx + 2, cy: self.py(g) };
        let jc = self.jumpchar.clone();
        if r.jump(g, &jc) {
            r.cursor_left(g, true);
            self.acquire_cursor_down(g, hsize, g.sy(), self.oy, r.cx, r.cy, false);
        }
    }

    fn cursor_jump_to_back(&mut self, g: &dyn Grid) {
        let hsize = g.hsize();
        let onemore = !self.opts.vi;
        let mut r = self.reader(g);
        r.cursor_left(g, false);
        r.cursor_left(g, false);
        let jc = self.jumpchar.clone();
        if r.jump_back(g, &jc) {
            r.cursor_right(g, true, false, onemore);
            self.acquire_cursor_up(g, hsize, self.oy, r.cx, r.cy);
        }
    }

    fn cursor_next_word(&mut self, g: &dyn Grid, separators: &str) {
        let hsize = g.hsize();
        let mut r = self.reader(g);
        r.next_word(g, separators);
        self.acquire_cursor_down(g, hsize, g.sy(), self.oy, r.cx, r.cy, false);
    }

    fn next_word_end_reader(&self, g: &dyn Grid, separators: &str) -> Reader {
        let mut r = self.reader(g);
        if self.opts.vi {
            if r.in_set(g, WHITESPACE) == 0 {
                r.cursor_right(g, false, false, false);
            }
            r.next_word_end(g, separators);
            r.cursor_left(g, true);
        } else {
            r.next_word_end(g, separators);
        }
        r
    }

    fn next_word_end_pos(&self, g: &dyn Grid, separators: &str) -> (u32, u32) {
        let r = self.next_word_end_reader(g, separators);
        (r.cx, r.cy)
    }

    fn cursor_next_word_end(&mut self, g: &dyn Grid, separators: &str, no_reset: bool) {
        let hsize = g.hsize();
        let r = self.next_word_end_reader(g, separators);
        self.acquire_cursor_down(g, hsize, g.sy(), self.oy, r.cx, r.cy, no_reset);
    }

    fn previous_word_pos(&self, g: &dyn Grid, separators: &str) -> (u32, u32) {
        let mut r = self.reader(g);
        r.previous_word(g, separators, false, true);
        (r.cx, r.cy)
    }

    fn cursor_previous_word(&mut self, g: &dyn Grid, separators: &str, already: bool) {
        let stop_at_eol = !self.opts.vi;
        let hsize = g.hsize();
        let mut r = self.reader(g);
        r.previous_word(g, separators, already, stop_at_eol);
        self.acquire_cursor_up(g, hsize, self.oy, r.cx, r.cy);
    }

    fn scroll_up(&mut self, g: &dyn Grid, mut ny: u32) {
        if self.oy < ny {
            ny = self.oy;
        }
        if ny == 0 {
            return;
        }
        self.oy -= ny;
        self.update_selection_view(g, false);
    }

    fn scroll_down(&mut self, g: &dyn Grid, mut ny: u32) {
        let hsize = g.hsize();
        if ny > hsize {
            return;
        }
        if self.oy > hsize - ny {
            ny = hsize - self.oy;
        }
        if ny == 0 {
            return;
        }
        self.oy += ny;
        self.update_selection_view(g, false);
    }

    fn rectangle_set(&mut self, g: &dyn Grid, rectflag: bool) {
        self.rectflag = rectflag;
        let py = self.py(g);
        let px = self.cursor_limit(g, py, self.rectflag);
        if self.cx > px {
            self.update_cursor(g, px, self.cy, false);
        }
        self.update_selection(g, false);
    }

    fn scroll_to(&mut self, g: &dyn Grid, px: u32, py: u32) {
        let (hsize, sy) = (g.hsize(), g.sy());
        self.cx = px;
        if py >= hsize - self.oy && py < hsize - self.oy + sy {
            self.cy = py - (hsize - self.oy);
        } else {
            let gap = (sy / 4).max(1);
            let offset;
            if py < sy {
                offset = 0;
                self.cy = py;
            } else if py > hsize + sy - gap {
                offset = hsize;
                self.cy = py - hsize;
            } else {
                offset = py + gap - sy;
                self.cy = py - offset;
            }
            self.oy = hsize - offset;
        }
        self.update_selection(g, false);
    }

    fn pageup1(&mut self, g: &dyn Grid, half_page: bool) {
        self.page_setup(g);
        let n = self.page_rows(g, half_page);
        let hsize = g.hsize();
        if self.oy + n > hsize {
            self.oy = hsize;
            self.cy = self.cy.saturating_sub(n);
        } else {
            self.oy += n;
        }
        self.page_follow(g);
        self.update_selection(g, false);
    }

    fn pagedown1(&mut self, g: &dyn Grid, half_page: bool, scroll_exit: bool) -> bool {
        self.page_setup(g);
        let n = self.page_rows(g, half_page);
        let sy = g.sy();
        if self.oy < n {
            self.oy = 0;
            if self.cy + (n - self.oy) >= sy {
                self.cy = sy - 1;
            } else {
                self.cy += n - self.oy;
            }
        } else {
            self.oy -= n;
        }
        self.page_follow(g);
        if scroll_exit && self.oy == 0 && !self.sel {
            return true;
        }
        self.update_selection(g, false);
        false
    }

    fn page_setup(&mut self, g: &dyn Grid) {
        let oy = self.py(g);
        let ox = self.cursor_limit(g, oy, false);
        if self.keepflag || self.cx != ox {
            self.lastcx = self.cx;
            self.lastsx = ox;
        }
        self.cx = self.lastcx;
    }

    fn page_rows(&self, g: &dyn Grid, half_page: bool) -> u32 {
        let sy = g.sy();
        if sy > 2 {
            if half_page { sy / 2 } else { sy - 2 }
        } else {
            1
        }
    }

    fn page_follow(&mut self, g: &dyn Grid) {
        if !self.sel || !self.rectflag {
            let py = self.py(g);
            let px = self.cursor_limit(g, py, false);
            if self.follow_end_of_line(px) {
                self.cursor_end_of_line(g);
            }
        }
    }

    fn previous_paragraph(&mut self, g: &dyn Grid) {
        let mut oy = self.py(g);
        while oy > 0 && self.find_length(g, oy) == 0 {
            oy -= 1;
        }
        while oy > 0 && self.find_length(g, oy) > 0 {
            oy -= 1;
        }
        self.scroll_to(g, 0, oy);
    }

    fn next_paragraph(&mut self, g: &dyn Grid) {
        let mut oy = self.py(g);
        let maxy = g.hsize() + g.sy() - 1;
        while oy < maxy && self.find_length(g, oy) == 0 {
            oy += 1;
        }
        while oy < maxy && self.find_length(g, oy) > 0 {
            oy += 1;
        }
        let ox = self.find_length(g, oy);
        self.scroll_to(g, ox, oy);
    }

    // tmux 3.8's: the mark's row at the top (master scrolls to it as a
    // search does).
    fn jump_to_mark(&mut self, g: &dyn Grid) {
        let (tmx, tmy) = (self.cx, self.py(g));
        let hsize = g.hsize();
        self.cx = self.mx;
        if self.my < hsize {
            self.cy = 0;
            self.oy = hsize - self.my;
        } else {
            self.cy = self.my - hsize;
            self.oy = 0;
        }
        self.mx = tmx;
        self.my = tmy;
        self.showmark = true;
        self.update_selection(g, false);
    }

    fn goto_line(&mut self, g: &dyn Grid, linestr: &str) {
        let Ok(lineno) = linestr.trim().parse::<i64>() else { return };
        let hsize = g.hsize();
        self.oy = if lineno < 0 || lineno > hsize as i64 { hsize } else { lineno as u32 };
        self.update_selection(g, false);
    }

    // Brackets.

    fn bracket_at(g: &dyn Grid, px: u32, py: u32) -> Option<char> {
        match g.row(py).text(px) {
            Text::Char(c) => Some(c),
            _ => None,
        }
    }

    fn previous_matching_bracket(&mut self, g: &dyn Grid) {
        const OPEN: &str = "{[(";
        const CLOSE: &str = "}])";
        let mut px = self.cx;
        let mut py = self.py(g);
        let mut xx = self.find_length(g, py);
        if xx == 0 {
            return;
        }
        let mut tried = false;
        let (found, cp) = loop {
            let c = Self::bracket_at(g, px, py);
            match c.and_then(|c| CLOSE.find(c).map(|i| (c, i))) {
                Some(v) => break v,
                None => {
                    if !self.opts.vi {
                        if !tried && px > 0 {
                            px -= 1;
                            tried = true;
                            continue;
                        }
                        self.cursor_previous_word(g, CLOSE, true);
                    }
                    return;
                }
            }
        };
        let start = OPEN.as_bytes()[cp] as char;
        let mut n = 1;
        loop {
            if px == 0 {
                if py == 0 {
                    return;
                }
                loop {
                    py -= 1;
                    xx = self.find_length(g, py);
                    if !(xx == 0 && py > 0) {
                        break;
                    }
                }
                if xx == 0 && py == 0 {
                    return;
                }
                px = xx - 1;
            } else {
                px -= 1;
            }
            match Self::bracket_at(g, px, py) {
                Some(c) if c == found => n += 1,
                Some(c) if c == start => n -= 1,
                _ => {}
            }
            if n == 0 {
                break;
            }
        }
        self.scroll_to(g, px, py);
    }

    fn next_matching_bracket(&mut self, g: &dyn Grid) {
        const OPEN: &str = "{[(";
        const CLOSE: &str = "}])";
        let mut px = self.cx;
        let mut py = self.py(g);
        let mut xx = self.find_length(g, py);
        let yy = g.hsize() + g.sy() - 1;
        if xx == 0 {
            return;
        }
        let mut tried = false;
        let (found, cp) = loop {
            let c = Self::bracket_at(g, px, py);
            if let Some(c) = c {
                if CLOSE.contains(c) && self.opts.vi {
                    let (sx, sy) = (self.cx, self.py(g));
                    self.scroll_to(g, px, py);
                    self.previous_matching_bracket(g);
                    let (px, py) = (self.cx, self.py(g));
                    if Self::bracket_at(g, px, py).is_some_and(|c| CLOSE.contains(c)) {
                        self.scroll_to(g, sx, sy);
                    }
                    return;
                }
                if let Some(i) = OPEN.find(c) {
                    break (c, i);
                }
            }
            if !self.opts.vi {
                if !tried && px <= xx {
                    px += 1;
                    tried = true;
                    continue;
                }
                self.cursor_next_word_end(g, OPEN, false);
                return;
            }
            // vi: look on to the end of the line.
            if px > xx {
                if py == yy {
                    return;
                }
                let r = g.row(py);
                if !r.wrapped || r.cellsize() > g.sx() {
                    return;
                }
                px = 0;
                py += 1;
                xx = self.find_length(g, py);
            } else {
                px += 1;
            }
        };
        let end = CLOSE.as_bytes()[cp] as char;
        let mut n = 1;
        loop {
            if px > xx {
                if py == yy {
                    return;
                }
                px = 0;
                py += 1;
                xx = self.find_length(g, py);
            } else {
                px += 1;
            }
            match Self::bracket_at(g, px, py) {
                Some(c) if c == found => n += 1,
                Some(c) if c == end => n -= 1,
                _ => {}
            }
            if n == 0 {
                break;
            }
        }
        self.scroll_to(g, px, py);
    }

    // Selections.

    fn select_line(&mut self, g: &dyn Grid) {
        let np = self.prefix;
        self.lineflag = LineSel::LeftRight;
        self.rectflag = false;
        self.selflag = SelMode::Line;
        self.dx = self.cx;
        self.dy = self.py(g);
        self.cursor_start_of_line(g);
        self.selrx = self.cx;
        self.selry = self.py(g);
        self.endselry = self.selry;
        self.start_selection(g);
        self.cursor_end_of_line(g);
        self.endselry = self.py(g);
        self.endselrx = self.find_length(g, self.endselry);
        for _ in 1..np {
            self.cursor_down(g, false);
            self.cursor_end_of_line(g);
        }
    }

    fn select_word(&mut self, g: &dyn Grid) {
        self.lineflag = LineSel::LeftRight;
        self.rectflag = false;
        self.selflag = SelMode::Word;
        self.dx = self.cx;
        self.dy = self.py(g);
        self.separators = self.opts.word_separators.clone();
        let seps = self.separators.clone();
        self.cursor_previous_word(g, &seps, false);
        let px = self.cx;
        let py = self.py(g);
        self.selrx = px;
        self.selry = py;
        self.start_selection(g);
        // Single character words.
        let (mut nextx, mut nexty) = (px + 1, py);
        if g.row(nexty).wrapped && nextx > g.sx() - 1 {
            nextx = 0;
            nexty += 1;
        }
        if px >= self.find_length(g, py) || in_set(g, nextx, nexty, WHITESPACE) == 0 {
            self.cursor_next_word_end(g, &seps, true);
        } else {
            self.update_cursor(g, px, self.cy, false);
            self.update_selection(g, true);
        }
        self.endselrx = self.cx;
        self.endselry = self.py(g);
        if self.dy > self.endselry {
            self.dy = self.endselry;
            self.dx = self.endselrx;
        } else if self.dx > self.endselrx {
            self.dx = self.endselrx;
        }
    }

    // The text from (sx, sy) to (ex, ey) on one row, as tmux copies it.
    fn copy_line_length(&self, g: &dyn Grid, sy: u32) -> (u32, bool) {
        let r = g.row(sy);
        let wrapped = r.wrapped && r.cellsize() <= g.sx();
        if wrapped { (r.cellsize(), true) } else { (self.find_length(g, sy), false) }
    }

    fn copy_line(&self, g: &dyn Grid, buf: &mut String, sy: u32, mut sx: u32, mut ex: u32) {
        if sx > ex {
            return;
        }
        let (xx, wrapped) = self.copy_line_length(g, sy);
        ex = ex.min(xx);
        sx = sx.min(xx);
        let r = g.row(sy);
        for i in sx..ex {
            r.push_text(i, buf);
        }
        if !wrapped || ex != xx {
            buf.push('\n');
        }
    }

    /// The selected text (window_copy_get_selection).
    fn get_selection(&self, g: &dyn Grid) -> Option<String> {
        if !self.sel && self.lineflag == LineSel::None {
            return self.match_at_cursor(g);
        }
        let mut buf = String::new();
        let (sx, sy, mut ex, ey) = if self.endsely < self.sely || (self.endsely == self.sely && self.endselx < self.selx) {
            (self.endselx, self.endsely, self.selx, self.sely)
        } else {
            (self.selx, self.sely, self.endselx, self.endsely)
        };
        let (ey_last, _) = self.copy_line_length(g, ey);
        if ex > ey_last {
            ex = ey_last;
        }
        let xx = g.sx();
        let vi = self.opts.vi;
        let (firstsx, lastex, restsx, restex);
        if self.rectflag {
            let selx = if self.cursordrag == Drag::EndSel { self.selx } else { self.endselx };
            if selx < self.cx {
                let e = if vi { self.cx + 1 } else { self.cx };
                lastex = e;
                restex = e;
                firstsx = selx;
                restsx = selx;
            } else {
                lastex = selx + 1;
                restex = selx + 1;
                firstsx = self.cx;
                restsx = self.cx;
            }
        } else {
            lastex = if vi { ex + 1 } else { ex };
            restex = xx;
            firstsx = sx;
            restsx = 0;
        }
        for i in sy..=ey {
            self.copy_line(g, &mut buf, i, if i == sy { firstsx } else { restsx }, if i == ey { lastex } else { restex });
        }
        if buf.is_empty() {
            return None;
        }
        let (_, wrapped) = self.copy_line_length(g, ey);
        if (!vi || lastex <= ey_last) && (!wrapped || lastex != ey_last) {
            buf.pop();
        }
        Some(buf)
    }

    fn copy_selection(&self, g: &dyn Grid, out: &mut Outcome) {
        if let Some(text) = self.get_selection(g) {
            out.copy = Some(text);
        }
    }

    fn do_copy_end_of_line(&mut self, g: &dyn Grid, cancel: bool, out: &mut Outcome) {
        let np = self.prefix;
        let (ocx, ocy, ooy) = (self.cx, self.cy, self.oy);
        self.start_selection(g);
        for _ in 1..np {
            self.cursor_down(g, false);
        }
        self.cursor_end_of_line(g);
        self.copy_selection(g, out);
        if cancel {
            out.cancel = true;
            return;
        }
        self.clear_selection(g);
        (self.cx, self.cy, self.oy) = (ocx, ocy, ooy);
    }

    fn do_copy_line(&mut self, g: &dyn Grid, cancel: bool, out: &mut Outcome) {
        let np = self.prefix;
        let (ocx, ocy, ooy) = (self.cx, self.cy, self.oy);
        self.selflag = SelMode::Char;
        self.cursor_start_of_line(g);
        self.start_selection(g);
        for _ in 1..np {
            self.cursor_down(g, false);
        }
        self.cursor_end_of_line(g);
        self.copy_selection(g, out);
        if cancel {
            out.cancel = true;
            return;
        }
        self.clear_selection(g);
        (self.cx, self.cy, self.oy) = (ocx, ocy, ooy);
    }

    // Searching.

    fn move_left(g: &dyn Grid, fx: &mut u32, fy: &mut u32, wrapflag: bool) {
        if *fx == 0 {
            if *fy == 0 {
                if wrapflag {
                    *fx = g.sx() - 1;
                    *fy = g.hsize() + g.sy() - 1;
                }
                return;
            }
            *fx = g.sx() - 1;
            *fy -= 1;
        } else {
            *fx -= 1;
        }
    }

    fn move_right(g: &dyn Grid, fx: &mut u32, fy: &mut u32, wrapflag: bool) {
        if *fx == g.sx() - 1 {
            if *fy == g.hsize() + g.sy() - 1 {
                if wrapflag {
                    *fx = 0;
                    *fy = 0;
                }
                return;
            }
            *fx = 0;
            *fy += 1;
        } else {
            *fx += 1;
        }
    }

    // Whether `needle` is at (ax, py), going on across wrapped rows; its
    // width in cells if so (window_copy_search_lr's inner loop).
    fn match_at(g: &dyn Grid, first: &Rc<Row>, needle: &str, ax: u32, py: u32, cis: bool) -> Option<u32> {
        let sx = g.sx();
        let endline = g.hsize() + g.sy() - 1;
        let (mut px, mut y) = (ax, py);
        let mut row = first.clone();
        if row.padding(px) {
            return None;
        }
        let mut rest = needle;
        let mut cells = 0;
        loop {
            if rest.is_empty() {
                while px < sx && row.padding(px) {
                    px += 1;
                    cells += 1;
                }
                return Some(cells);
            }
            if px >= sx {
                if y < endline && row.wrapped {
                    px -= sx;
                    y += 1;
                    row = g.row(y);
                } else {
                    return None;
                }
            }
            match row.text(px) {
                Text::Pad => {}
                Text::Char(c) => {
                    let mut it = rest.chars();
                    let n = it.next()?;
                    let same = if cis && c.is_ascii() { c.to_ascii_lowercase() == n } else { c == n };
                    if !same {
                        return None;
                    }
                    rest = it.as_str();
                }
                Text::Str(s) => rest = rest.strip_prefix(s)?,
            }
            px += 1;
            cells += 1;
        }
    }

    // Whether a match can start at a cell, by its first character only (a
    // quick test before match_at, which a search makes for every cell).
    fn may_start(row: &Row, ax: u32, n0: char, cis: bool) -> bool {
        match row.cells.get(ax as usize) {
            None => n0 == ' ',
            Some(&PAD) => false,
            Some(&c) if c & GRAPHEME != 0 => true,
            Some(&c) => {
                let c = char::from_u32(c).unwrap_or(' ');
                (if cis && c.is_ascii() { c.to_ascii_lowercase() } else { c }) == n0
            }
        }
    }

    fn search_lr(g: &dyn Grid, needle: &str, py: u32, first: u32, last: u32, cis: bool) -> Option<(u32, u32)> {
        let n0 = needle.chars().next()?;
        let row = g.row(py);
        // Past a row's end are only spaces (and a row that goes on is full).
        let last = if n0 == ' ' { last } else { last.min(row.cells.len() as u32) };
        (first..last).filter(|&ax| Self::may_start(&row, ax, n0, cis)).find_map(|ax| Self::match_at(g, &row, needle, ax, py, cis).map(|w| (ax, w)))
    }

    fn search_rl(g: &dyn Grid, needle: &str, py: u32, first: u32, last: u32, cis: bool) -> Option<u32> {
        let n0 = needle.chars().next()?;
        let row = g.row(py);
        let last = if n0 == ' ' { last } else { last.min(row.cells.len() as u32) };
        ((first + 1)..=last).rev().find(|&ax| Self::may_start(&row, ax - 1, n0, cis) && Self::match_at(g, &row, needle, ax - 1, py, cis).is_some()).map(|ax| ax - 1)
    }

    fn is_lowercase(s: &str) -> bool {
        !s.chars().any(|c| c.is_ascii_uppercase())
    }

    // Marks are non-overlapping. Search the starting row normally (and
    // backwards within the destination row) to keep tmux's overlap rules.
    // The index lets us skip any intervening rows, even on a wrap.
    fn search_jump(&mut self, g: &dyn Grid, fx: u32, fy: u32, wrap: bool, down: bool) -> bool {
        let Some(m) = self.matches.as_ref().filter(|m| !m.starts.is_empty()) else { return false };
        let sx = m.sx as u64;
        let cis = Self::is_lowercase(&m.needle);
        let found = if down {
            Self::search_lr(g, &m.needle, fy, fx, m.sx, cis).map(|(x, _)| (x, fy)).or_else(|| {
                let i = m.starts.partition_point(|&p| p < (fy as u64 + 1) * sx);
                let pos = *m.starts.get(i).or_else(|| wrap.then(|| &m.starts[0]))?;
                Some(((pos % sx) as u32, (pos / sx) as u32))
            })
        } else {
            Self::search_rl(g, &m.needle, fy, 0, fx + 1, cis).map(|x| (x, fy)).or_else(|| {
                let i = m.starts.partition_point(|&p| p < fy as u64 * sx);
                let end = if i == 0 && wrap { m.starts.len() } else { i };
                let y = (m.starts[end.checked_sub(1)?] / sx) as u32;
                Self::search_rl(g, &m.needle, y, 0, m.sx, cis).map(|x| (x, y))
            })
        };
        let Some((x, y)) = found else { return false };
        self.scroll_to(g, x, y);
        true
    }

    // The match at a cell in view (tmux marks only the visible cells).
    fn mark_at(&self, g: &dyn Grid, px: u32, py: u32) -> Option<usize> {
        let top = g.hsize() - self.oy;
        if px >= g.sx() || py < top || py >= top + g.sy() {
            return None;
        }
        let m = self.matches.as_ref()?;
        m.at(py as u64 * m.sx as u64 + px as u64)
    }

    fn move_after_search_mark(&self, g: &dyn Grid, fx: &mut u32, fy: &mut u32, wrapflag: bool) {
        let Some(start) = self.mark_at(g, *fx, *fy) else { return };
        let last = (g.sx() - 1, g.hsize() + g.sy() - 1);
        while self.mark_at(g, *fx, *fy) == Some(start) {
            if (*fx, *fy) == last {
                Self::move_right(g, fx, fy, wrapflag);
                break;
            }
            Self::move_right(g, fx, fy, wrapflag);
        }
    }

    // Find every match in the grid.
    fn search_marks(&mut self, g: &dyn Grid, needle: &str) {
        let mut m = Matches::new(g, needle);
        m.scan(g, 0..g.hsize() + g.sy());
        self.matches = Some(m);
    }

    fn clear_marks(&mut self) {
        self.preview = None;
        self.matches = None;
    }

    /// Search for searchstr, down or up (window_copy_search).
    fn search(&mut self, g: &dyn Grid, down: bool) -> bool {
        let Some(needle) = self.searchstr.clone().filter(|s| !s.is_empty()) else { return false };
        if self.matches.as_ref().is_some_and(|m| m.needle != needle) {
            self.clear_marks();
        }
        // Enter before the last slice: finish from where the preview left off.
        if let Some(mut pending) = self.preview.take() {
            pending.matches.scan(g, pending.next..g.hsize() + g.sy());
            pending.matches.preview = Some(pending.down);
            self.matches = Some(pending.matches);
        }
        let repeat = if let Some(m) = self.matches.as_mut() {
            m.preview.take().is_none()
        } else {
            self.search_marks(g, &needle);
            false
        };
        self.find_match(g, down, repeat)
    }

    fn find_match(&mut self, g: &dyn Grid, down: bool, repeat: bool) -> bool {
        let mut fx = self.cx;
        let mut fy = self.py(g);
        let wrapflag = self.opts.wrap_search && self.preview.is_none();
        if down {
            if self.opts.vi {
                if repeat {
                    self.move_after_search_mark(g, &mut fx, &mut fy, wrapflag);
                } else {
                    Self::move_right(g, &mut fx, &mut fy, wrapflag);
                }
            }
        } else {
            Self::move_left(g, &mut fx, &mut fy, wrapflag);
        }
        let found = self.search_jump(g, fx, fy, wrapflag, down);
        if found {
            fx = self.cx;
            fy = self.py(g);
            if down {
                if let Some(at) = self.mark_at(g, fx, fy) {
                    let (mut px, mut py) = (fx, fy);
                    Self::move_left(g, &mut px, &mut py, false);
                    if (px, py) != (fx, fy) && self.mark_at(g, px, py) == Some(at) {
                        self.move_after_search_mark(g, &mut fx, &mut fy, wrapflag);
                        self.search_jump(g, fx, fy, wrapflag, down);
                        fx = self.cx;
                        fy = self.py(g);
                    }
                }
                if !self.opts.vi {
                    self.move_after_search_mark(g, &mut fx, &mut fy, wrapflag);
                    self.cx = fx;
                    self.cy = fy + self.oy - g.hsize();
                }
            } else {
                // Back to the start of the match.
                if let Some(start) = self.mark_at(g, fx, fy) {
                    while self.mark_at(g, fx, fy) == Some(start) {
                        self.cx = fx;
                        self.cy = fy + self.oy - g.hsize();
                        if fx == 0 && fy == 0 {
                            break;
                        }
                        Self::move_left(g, &mut fx, &mut fy, false);
                    }
                }
            }
        }
        found
    }

    fn search_up(&mut self, g: &dyn Grid) -> bool {
        self.search(g, false)
    }

    fn search_down(&mut self, g: &dyn Grid) -> bool {
        self.search(g, true)
    }

    /// The text a search would find under the cursor (search_match).
    fn match_at_cursor(&self, g: &dyn Grid) -> Option<String> {
        let m = self.matches.as_ref()?;
        let sx = g.sx();
        let after = self.cx >= sx;
        let cx = self.cx.min(sx - 1);
        let py = self.py(g);
        let mut i = self.mark_at(g, cx, py);
        if i.is_none() && !after && cx > 0 {
            i = self.mark_at(g, cx - 1, py);
        }
        let i = i?;
        let (start, width) = (m.starts[i], m.widths[i] as u64);
        let mut s = String::new();
        for pos in start..start + width {
            let (y, x) = ((pos / sx as u64) as u32, (pos % sx as u64) as u32);
            g.row(y).push_text(x, &mut s);
        }
        (!s.is_empty()).then_some(s)
    }

    /// The word under the cursor (#{copy_cursor_word}).
    pub fn cursor_word(&self, g: &dyn Grid) -> String {
        let ws = &self.opts.word_separators;
        let stop = |t: Text| cstrhas(ws, t) || t == Text::Char(' ');
        let (mut x, mut y) = (self.cx, self.py(g));
        let mut found = false;
        loop {
            let r = g.row(y);
            let t = r.text(x);
            if t == Text::Pad {
                break;
            }
            if stop(t) {
                found = true;
                break;
            }
            if x == 0 {
                if y == 0 || !g.row(y - 1).wrapped {
                    break;
                }
                y -= 1;
                x = line_length(g, y);
                if x == 0 {
                    break;
                }
            }
            x -= 1;
        }
        let mut out = String::new();
        let last = g.hsize() + g.sy() - 1;
        loop {
            if found {
                let end = line_length(g, y);
                if end == 0 || x == end - 1 {
                    if y == last || !g.row(y).wrapped {
                        break;
                    }
                    y += 1;
                    x = 0;
                } else {
                    x += 1;
                }
            }
            found = true;
            let r = g.row(y);
            let t = r.text(x);
            if t == Text::Pad || stop(t) {
                break;
            }
            r.push_text(x, &mut out);
        }
        out
    }

    /// The cursor's line (#{copy_cursor_line}).
    pub fn cursor_line(&self, g: &dyn Grid) -> String {
        let py = self.py(g);
        let r = g.row(py);
        let mut s = String::new();
        for x in 0..line_length(g, py) {
            r.push_text(x, &mut s);
        }
        s
    }

    /// Incremental search (search-*-incremental): `arg` is the prompt's
    /// text after a prefix: = (search the way the prompt started), + (down)
    /// or - (up). Returns whether it found anything.
    fn search_incremental(&mut self, g: &dyn Grid, down: bool, arg: &str) -> bool {
        let mut chars = arg.chars();
        let Some(prefix) = chars.next() else { return false };
        let arg = chars.as_str();
        match self.search_start {
            None => self.search_start = Some((self.cx, self.cy, self.oy)),
            Some((x, y, o)) => {
                if self.searchstr.as_deref().is_some_and(|ss| ss != arg) {
                    (self.cx, self.cy, self.oy) = (x, y, o);
                    let limit = self.cursor_limit(g, self.py(g), false);
                    if self.cx > limit {
                        self.cx = limit;
                    }
                }
            }
        }
        if arg.is_empty() {
            self.clear_marks();
            return false;
        }
        self.searchtype = match prefix {
            '=' => if down { SearchType::Down } else { SearchType::Up },
            '+' => SearchType::Down,
            '-' => SearchType::Up,
            _ => return false,
        };
        self.searchstr = Some(arg.to_string());
        if self.searchtype == SearchType::Up { self.search_up(g) } else { self.search_down(g) }
    }

    /// Preview a search as its text is typed (the app's addition: tmux's vi
    /// / and ? search only on Enter): from where the prompt opened, as
    /// search-forward/backward would. `None` puts everything back.
    pub fn search_preview(&mut self, g: &dyn Grid, down: bool, text: Option<&str>) {
        match text {
            Some(t) if !t.is_empty() => {
                let start = *self.search_start.get_or_insert((self.cx, self.cy, self.oy));
                (self.cx, self.cy, self.oy) = start;
                self.clear_marks();
                let rows = g.hsize() + g.sy();
                let mut m = Matches::new(g, t);
                if rows > 512 {
                    let top = g.hsize() - self.oy;
                    m.scan(g, top.saturating_sub(128)..rows.min(top + g.sy() + 128));
                    self.preview = Some(Preview { down, next: 0, matches: Matches::new(g, t) });
                } else {
                    m.scan(g, 0..rows);
                }
                m.preview = Some(down);
                self.matches = Some(m);
                self.find_match(g, down, false);
            }
            _ => {
                if let Some((x, y, o)) = self.search_start.take() {
                    (self.cx, self.cy, self.oy) = (x, y, o);
                }
                self.clear_marks();
                if text.is_some() {
                    self.search_start = Some((self.cx, self.cy, self.oy));
                }
            }
        }
        self.update_selection(g, false);
    }

    // Keep input responsive even on a cold grid. The terminal and its row
    // cache stay on their owning thread. Only publish the exact count.
    pub fn preview_step(&mut self, g: &dyn Grid) -> Option<bool> {
        let p = self.preview.as_mut()?;
        let start = std::time::Instant::now();
        let rows = g.hsize() + g.sy();
        while p.next < rows {
            let end = (p.next + 64).min(rows);
            p.matches.scan(g, p.next..end);
            p.next = end;
            if p.next < rows && start.elapsed() >= std::time::Duration::from_millis(1) {
                return Some(true);
            }
        }
        let mut p = self.preview.take().unwrap();
        if let Some(origin) = self.search_start {
            (self.cx, self.cy, self.oy) = origin;
            p.matches.preview = Some(p.down);
            self.matches = Some(p.matches);
            self.find_match(g, p.down, false);
            self.update_selection(g, false);
        }
        Some(false)
    }

    /// Return to the origin for Enter, reusing a complete index.
    pub fn end_preview(&mut self) {
        if let Some((x, y, o)) = self.search_start.take() {
            (self.cx, self.cy, self.oy) = (x, y, o);
        }
    }

    // Mouse.

    /// The mouse pressed and dragged at (x, y) in the view: start (or
    /// adjust) a selection (window_copy_start_drag).
    pub fn start_drag(&mut self, g: &dyn Grid, x: u32, y: u32) {
        let (inside, on_start, on_end) = self.mouse_in_selection(g, x, y);
        let yg = g.hsize() + y - self.oy;
        // tmux 3.8's test (master keeps a word or line selection dragged
        // from its ends too).
        if on_start || on_end || !inside || x < self.selrx || x > self.endselrx || yg != self.selry {
            self.lineflag = LineSel::None;
            self.selflag = SelMode::Char;
        }
        match self.selflag {
            SelMode::Word => {
                self.update_cursor(g, x, y, false);
                let seps = self.separators.clone();
                let (px, py) = self.previous_word_pos(g, &seps);
                self.update_cursor(g, px, py + self.oy - g.hsize(), false);
            }
            SelMode::Line => self.update_cursor(g, 0, y, false),
            SelMode::Char => {
                self.update_cursor(g, x, y, false);
                if !inside {
                    self.start_selection(g);
                } else {
                    if on_start {
                        self.cursordrag = Drag::Sel;
                    } else if on_end {
                        self.cursordrag = Drag::EndSel;
                    }
                    self.update_selection(g, false);
                }
            }
        }
        self.drag_update(g, x, y);
    }

    /// The mouse dragged to (x, y): the selection follows, and scrolls at
    /// the view's top and bottom row. Returns whether it scrolled (tmux
    /// repeats that every 50 ms while the mouse stays there).
    pub fn drag_update(&mut self, g: &dyn Grid, x: u32, y: u32) -> bool {
        let (old_cx, old_cy) = (self.cx, self.cy);
        self.update_cursor(g, x, y, false);
        self.update_selection(g, false);
        if old_cy != self.cy || old_cx == self.cx {
            if y == 0 {
                self.cursor_up(g, true);
                return true;
            } else if y == g.sy() - 1 {
                self.cursor_down(g, true);
                return true;
            }
        }
        false
    }

    /// The mouse held still after a drag that scrolled: scroll on while the
    /// cursor is at the view's top or bottom row (window_copy_drag_timer);
    /// whether it did.
    pub fn drag_tick(&mut self, g: &dyn Grid) -> bool {
        if self.cy == 0 {
            self.cursor_up(g, true);
            true
        } else if self.cy == g.sy() - 1 {
            self.cursor_down(g, true);
            true
        } else {
            false
        }
    }

    pub fn drag_release(&mut self) {
        self.cursordrag = Drag::None;
    }

    /// Move the cursor to the mouse before a command (window_copy_move_mouse).
    pub fn move_mouse(&mut self, g: &dyn Grid, x: u32, y: u32) {
        self.update_cursor(g, x, y, false);
    }

    fn mouse_in_selection(&self, g: &dyn Grid, x: u32, y: u32) -> (bool, bool, bool) {
        if !self.sel {
            return (false, false, false);
        }
        let screeny = g.hsize() - self.oy;
        let sy = g.sy();
        if self.sely >= screeny && self.sely - screeny < sy && x == self.selx && y == self.sely - screeny {
            return (true, true, false);
        }
        if self.endsely >= screeny && self.endsely - screeny < sy && x == self.endselx && y == self.endsely - screeny {
            return (true, false, true);
        }
        if (x != self.cx || y != self.cy) && !self.selected(g, x, y) {
            return (false, false, false);
        }
        let sx = g.sx() as i64;
        let my = (screeny + y) as i64;
        let mpos = my * (sx + 1) + x as i64;
        let spos = self.sely as i64 * (sx + 1) + self.selx as i64;
        let epos = self.endsely as i64 * (sx + 1) + self.endselx as i64;
        if (mpos - spos).abs() <= (mpos - epos).abs() { (true, true, false) } else { (true, false, true) }
    }

    // Drawing.

    /// Whether the cell at (px, y) in view is selected (screen_check_selection).
    fn selected(&self, g: &dyn Grid, px: u32, py: u32) -> bool {
        if !self.sel {
            return false;
        }
        let (s, sx, sy) = self.adjust_selection(g, self.selx, self.sely);
        let (e, ex, ey) = self.adjust_selection(g, self.endselx, self.endsely);
        if s == e && s != RelPos::OnScreen {
            return false; // hidden
        }
        let vi = self.opts.vi;
        if self.rectflag {
            if sy < ey {
                if py < sy || py > ey {
                    return false;
                }
            } else if sy > ey {
                if py > sy || py < ey {
                    return false;
                }
            } else if py != sy {
                return false;
            }
            if ex < sx { px >= ex && px <= sx } else { px >= sx && px <= ex }
        } else if sy < ey {
            if py < sy || py > ey || (py == sy && px < sx) {
                return false;
            }
            let xx = if vi { ex } else { ex.saturating_sub(1) };
            !(py == ey && px > xx)
        } else if sy > ey {
            if py > sy || py < ey || (py == ey && px < ex) {
                return false;
            }
            let xx = if vi { sx } else { sx.wrapping_sub(1) };
            !(py == sy && (sx == 0 || px > xx))
        } else {
            if py != sy {
                return false;
            }
            if ex < sx {
                let xx = if vi { sx } else { sx - 1 };
                !(px > xx || px < ex)
            } else {
                let xx = if vi { ex } else { ex.saturating_sub(1) };
                !(px < sx || px > xx)
            }
        }
    }

    /// The highlighted cells in view, by row: the selection, the mark, the
    /// search matches (the one under the cursor apart).
    pub fn spans(&self, g: &dyn Grid) -> Vec<Span> {
        let (sx, sy) = (g.sx(), g.sy());
        let top = g.hsize() - self.oy;
        let current = self.mark_at(g, self.cx.min(sx - 1), self.py(g));
        let mut out = Vec::new();
        for y in 0..sy {
            let py = top + y;
            let mut run: Option<Span> = None;
            for x in 0..sx {
                let kind = if self.selected(g, x, y) {
                    Some(SpanKind::Selection)
                } else if self.showmark && py == self.my && x == self.mx {
                    Some(SpanKind::Mark)
                } else {
                    self.mark_at(g, x, py).map(|m| if Some(m) == current { SpanKind::CurrentMatch } else { SpanKind::Match })
                };
                match (&mut run, kind) {
                    (Some(r), Some(k)) if r.kind == k && r.b + 1 == x => r.b = x,
                    (_, k) => {
                        out.extend(run.take());
                        run = k.map(|kind| Span { row: y, a: x, b: x, kind });
                    }
                }
            }
            out.extend(run);
        }
        out
    }

    /// The position shown at the view's top right: [lines back/history]
    /// and the search's count, as copy-mode-position-format has them.
    /// The last search, which tmux keeps per pane: the next copy mode's
    /// search-again repeats it (upward).
    pub fn search_string(&self) -> Option<&str> {
        self.searchstr.as_deref()
    }

    pub fn set_search_string(&mut self, s: String) {
        self.searchtype = SearchType::Up;
        self.searchstr = Some(s);
    }

    pub fn position(&self, g: &dyn Grid) -> Option<String> {
        if self.hide_position {
            return None;
        }
        let mut s = format!("[{}/{}]", self.oy, g.hsize());
        if self.preview.is_some() {
            s.push_str(" (searching…)");
        } else if let Some(m) = &self.matches {
            s.push_str(&format!(" ({} results)", m.starts.len()));
        }
        Some(s)
    }

    // Commands.

    /// Run a copy-mode command (send-keys -X): `args` are its arguments.
    /// Unknown commands do nothing, as in tmux.
    pub fn command(&mut self, g: &dyn Grid, cmd: &str, args: &[&str]) -> Outcome {
        let mut out = Outcome::default();
        let np = self.prefix.max(1);
        let arg0 = args.first().copied().unwrap_or("");
        // Commands that clear the search's highlighting (in vi mode; tmux's
        // CLEAR_ALWAYS).
        let clears = matches!(
            cmd,
            "append-selection"
                | "append-selection-and-cancel"
                | "back-to-indentation"
                | "begin-selection"
                | "cancel"
                | "clear-selection"
                | "copy-end-of-line"
                | "copy-end-of-line-and-cancel"
                | "copy-pipe-end-of-line"
                | "copy-pipe-end-of-line-and-cancel"
                | "copy-line"
                | "copy-line-and-cancel"
                | "copy-pipe-line"
                | "copy-pipe-line-and-cancel"
                | "copy-pipe-no-clear"
                | "copy-pipe"
                | "copy-pipe-and-cancel"
                | "copy-selection-no-clear"
                | "copy-selection"
                | "copy-selection-and-cancel"
                | "jump-to-mark"
                | "next-matching-bracket"
                | "previous-matching-bracket"
                | "rectangle-on"
                | "rectangle-off"
                | "rectangle-toggle"
                | "scroll-bottom"
                | "scroll-middle"
                | "scroll-top"
                | "select-line"
                | "select-word"
                | "set-mark"
                | "stop-selection"
        ) || (!self.opts.vi && !cmd.starts_with("search-"));
        match cmd {
            "append-selection" | "append-selection-and-cancel" => {
                self.copy_selection(g, &mut out);
                out.append = true;
                self.clear_selection(g);
                out.cancel = cmd.ends_with("cancel");
            }
            "back-to-indentation" => self.cursor_back_to_indentation(g),
            "begin-selection" => {
                self.lineflag = LineSel::None;
                self.selflag = SelMode::Char;
                self.start_selection(g);
            }
            "stop-selection" => {
                self.cursordrag = Drag::None;
                self.lineflag = LineSel::None;
                self.selflag = SelMode::Char;
            }
            "bottom-line" | "middle-line" | "top-line" => {
                self.cx = 0;
                self.cy = match cmd {
                    "bottom-line" => g.sy() - 1,
                    "middle-line" => (g.sy() - 1) / 2,
                    _ => 0,
                };
                self.update_selection(g, false);
            }
            "cancel" => out.cancel = true,
            "clear-selection" => self.clear_selection(g),
            "copy-end-of-line" | "copy-pipe-end-of-line" => self.do_copy_end_of_line(g, false, &mut out),
            "copy-end-of-line-and-cancel" | "copy-pipe-end-of-line-and-cancel" => self.do_copy_end_of_line(g, true, &mut out),
            "copy-line" | "copy-pipe-line" => self.do_copy_line(g, false, &mut out),
            "copy-line-and-cancel" | "copy-pipe-line-and-cancel" => self.do_copy_line(g, true, &mut out),
            "copy-selection-no-clear" | "copy-pipe-no-clear" => self.copy_selection(g, &mut out),
            "copy-selection" | "copy-pipe" => {
                self.copy_selection(g, &mut out);
                self.clear_selection(g);
            }
            "copy-selection-and-cancel" | "copy-pipe-and-cancel" => {
                self.copy_selection(g, &mut out);
                self.clear_selection(g);
                out.cancel = true;
            }
            "cursor-down" => (0..np).for_each(|_| self.cursor_down(g, false)),
            "cursor-down-and-cancel" => {
                let cy = self.cy;
                (0..np).for_each(|_| self.cursor_down(g, false));
                out.cancel = cy == self.cy && self.oy == 0;
            }
            "cursor-left" => (0..np).for_each(|_| self.cursor_left(g)),
            "cursor-right" => (0..np).for_each(|_| self.cursor_right(g, self.sel && self.rectflag)),
            "cursor-up" => (0..np).for_each(|_| self.cursor_up(g, false)),
            "cursor-centre-vertical" => {
                self.update_cursor(g, self.cx, g.sy() / 2, false);
                self.update_selection(g, false);
            }
            "cursor-centre-horizontal" => {
                self.update_cursor(g, g.sx() / 2, self.cy, false);
                self.update_selection(g, false);
            }
            "scroll-bottom" | "scroll-middle" | "scroll-top" => {
                let to = match cmd {
                    "scroll-bottom" => g.sy() - 1,
                    "scroll-middle" => (g.sy() - 1) / 2,
                    _ => 0,
                };
                let scroll_up = self.cy as i64 - to as i64;
                let delta = scroll_up.unsigned_abs() as u32;
                let oy = g.hsize() - self.oy;
                if scroll_up > 0 && self.oy >= delta {
                    self.scroll_up(g, delta);
                    self.cy -= delta;
                } else if scroll_up < 0 && oy >= delta {
                    self.scroll_down(g, delta);
                    self.cy += delta;
                }
                self.update_selection_view(g, false);
            }
            "end-of-line" => {
                self.cursor_end_of_line(g);
                if !self.sel || !self.rectflag {
                    self.lastcx = self.cx;
                    self.lastsx = self.cx;
                }
            }
            "halfpage-down" | "halfpage-down-and-cancel" | "page-down" | "page-down-and-cancel" => {
                let half = cmd.starts_with("half");
                let exit = cmd.ends_with("cancel") || self.scroll_exit;
                for _ in 0..np {
                    if self.pagedown1(g, half, exit) {
                        out.cancel = true;
                        break;
                    }
                }
            }
            "halfpage-up" => (0..np).for_each(|_| self.pageup1(g, true)),
            "page-up" => (0..np).for_each(|_| self.pageup1(g, false)),
            "toggle-position" => self.hide_position = !self.hide_position,
            "history-bottom" => {
                let oy = self.py(g);
                if self.lineflag == LineSel::RightLeft && oy == self.endsely {
                    self.other_end(g);
                }
                self.cy = g.sy() - 1;
                self.cx = self.cursor_limit(g, g.hsize() + self.cy, false);
                self.oy = 0;
                self.update_selection(g, false);
            }
            "history-top" => {
                let oy = self.py(g);
                if self.lineflag == LineSel::LeftRight && oy == self.sely {
                    self.other_end(g);
                }
                self.cy = 0;
                self.cx = 0;
                self.oy = g.hsize();
                self.update_selection(g, false);
            }
            "jump-again" | "jump-reverse" => {
                let reverse = cmd == "jump-reverse";
                for _ in 0..np {
                    match (self.jumptype, reverse) {
                        (Jump::Forward, false) | (Jump::Backward, true) => self.cursor_jump(g),
                        (Jump::Backward, false) | (Jump::Forward, true) => self.cursor_jump_back(g),
                        (Jump::ToForward, false) | (Jump::ToBackward, true) => self.cursor_jump_to(g),
                        (Jump::ToBackward, false) | (Jump::ToForward, true) => self.cursor_jump_to_back(g),
                        (Jump::None, _) => {}
                    }
                }
            }
            "jump-backward" | "jump-forward" | "jump-to-backward" | "jump-to-forward" => {
                if !arg0.is_empty() {
                    self.jumptype = match cmd {
                        "jump-backward" => Jump::Backward,
                        "jump-forward" => Jump::Forward,
                        "jump-to-backward" => Jump::ToBackward,
                        _ => Jump::ToForward,
                    };
                    self.jumpchar = arg0.to_string();
                    for _ in 0..np {
                        match self.jumptype {
                            Jump::Backward => self.cursor_jump_back(g),
                            Jump::Forward => self.cursor_jump(g),
                            Jump::ToBackward => self.cursor_jump_to_back(g),
                            _ => self.cursor_jump_to(g),
                        }
                    }
                }
            }
            "jump-to-mark" => self.jump_to_mark(g),
            "set-mark" => {
                self.mx = self.cx;
                self.my = self.py(g);
                self.showmark = true;
            }
            "previous-matching-bracket" => (0..np).for_each(|_| self.previous_matching_bracket(g)),
            "next-matching-bracket" => (0..np).for_each(|_| self.next_matching_bracket(g)),
            "next-paragraph" => (0..np).for_each(|_| self.next_paragraph(g)),
            "previous-paragraph" => (0..np).for_each(|_| self.previous_paragraph(g)),
            "next-space" => (0..np).for_each(|_| self.cursor_next_word(g, "")),
            "next-space-end" => (0..np).for_each(|_| self.cursor_next_word_end(g, "", false)),
            "next-word" => {
                let seps = self.opts.word_separators.clone();
                (0..np).for_each(|_| self.cursor_next_word(g, &seps));
            }
            "next-word-end" => {
                let seps = self.opts.word_separators.clone();
                (0..np).for_each(|_| self.cursor_next_word_end(g, &seps, false));
            }
            "previous-space" => (0..np).for_each(|_| self.cursor_previous_word(g, "", true)),
            "previous-word" => {
                let seps = self.opts.word_separators.clone();
                (0..np).for_each(|_| self.cursor_previous_word(g, &seps, true));
            }
            "other-end" => {
                self.selflag = SelMode::Char;
                if np % 2 != 0 {
                    self.other_end(g);
                }
            }
            "rectangle-on" | "rectangle-off" | "rectangle-toggle" => {
                self.lineflag = LineSel::None;
                let on = match cmd {
                    "rectangle-on" => true,
                    "rectangle-off" => false,
                    _ => !self.rectflag,
                };
                self.rectangle_set(g, on);
            }
            "scroll-exit-on" => self.scroll_exit = true,
            "scroll-exit-off" => self.scroll_exit = false,
            "scroll-exit-toggle" => self.scroll_exit = !self.scroll_exit,
            "scroll-down" | "scroll-down-and-cancel" => {
                let and_cancel = cmd.ends_with("cancel");
                if !and_cancel && self.oy == 0 {
                    out.cancel = self.scroll_exit && !self.sel;
                } else if self.sel && self.cursordrag == Drag::None {
                    // With a selection, only the view scrolls.
                    self.lineflag = LineSel::None;
                    self.scroll_up(g, np);
                } else {
                    (0..np).for_each(|_| self.cursor_down(g, true));
                    out.cancel = if and_cancel { self.oy == 0 } else { self.scroll_exit && self.oy == 0 && !self.sel };
                }
            }
            "scroll-up" => {
                if self.oy == g.hsize() {
                } else if self.sel && self.cursordrag == Drag::None {
                    self.lineflag = LineSel::None;
                    self.scroll_down(g, np);
                } else {
                    (0..np).for_each(|_| self.cursor_up(g, true));
                }
            }
            "search-again" | "search-reverse" => {
                let down = match (self.searchtype, cmd == "search-reverse") {
                    (SearchType::Up, false) | (SearchType::Down, true) => Some(false),
                    (SearchType::Down, false) | (SearchType::Up, true) => Some(true),
                    _ => None,
                };
                if let Some(down) = down {
                    (0..np).for_each(|_| {
                        self.search(g, down);
                    });
                }
            }
            "search-backward" | "search-backward-text" | "search-forward" | "search-forward-text" => {
                if !arg0.is_empty() {
                    self.searchstr = Some(arg0.to_string());
                    let down = cmd.starts_with("search-forward");
                    self.searchtype = if down { SearchType::Down } else { SearchType::Up };
                    (0..np).for_each(|_| {
                        self.search(g, down);
                    });
                }
            }
            "search-backward-incremental" | "search-forward-incremental" => {
                self.search_incremental(g, cmd.starts_with("search-forward"), arg0);
            }
            "search-reset" => {
                self.clear_marks();
                self.search_start = None;
            }
            "select-line" => self.select_line(g),
            "select-word" => self.select_word(g),
            "selection-mode" => self.selection_mode(g, arg0),
            "goto-line" => {
                if !arg0.is_empty() {
                    self.goto_line(g, arg0);
                }
            }
            "start-of-line" => self.cursor_start_of_line(g),
            "refresh-now" => out.refresh = true,
            "keep-column-on" | "keep-column-off" | "keep-column-toggle" => {
                let on = match cmd {
                    "keep-column-on" => true,
                    "keep-column-off" => false,
                    _ => !self.keepflag,
                };
                if self.keepflag != on {
                    self.keepflag = on;
                    self.lastcx = self.cx;
                    let py = self.py(g);
                    self.lastsx = self.cursor_limit(g, py, false);
                }
            }
            _ => {}
        }
        if !cmd.starts_with("search-") && self.matches.is_some() && clears {
            self.clear_marks();
            self.search_start = None;
        }
        self.prefix = 1;
        out
    }

    fn selection_mode(&mut self, g: &dyn Grid, s: &str) {
        self.selflag = match s.to_ascii_lowercase().as_str() {
            "" | "char" | "c" => SelMode::Char,
            "word" | "w" => {
                self.separators = self.opts.word_separators.clone();
                SelMode::Word
            }
            "line" | "l" => SelMode::Line,
            _ => return,
        };
        if self.selflag == SelMode::Char || !self.sel {
            return;
        }
        let (fx, fy) = if self.cursordrag == Drag::Sel { (self.endselx, self.endsely) } else { (self.selx, self.sely) };
        let (mut sx, mut sy, mut ex, mut ey) = (self.selx, self.sely, self.endselx, self.endsely);
        if ey < sy || (ey == sy && ex < sx) {
            std::mem::swap(&mut sx, &mut ex);
            std::mem::swap(&mut sy, &mut ey);
        }
        let mut r = Reader { cx: sx, cy: sy };
        if self.selflag == SelMode::Word {
            r.previous_word(g, &self.separators, false, true);
        } else {
            r.start_of_line(g, true);
        }
        (sx, sy) = (r.cx, r.cy);
        let mut r = Reader { cx: ex, cy: ey };
        if self.selflag == SelMode::Word {
            r.next_word_end(g, &self.separators);
            if self.opts.vi {
                r.cursor_left(g, true);
            }
        } else {
            r.end_of_line(g, true, false);
        }
        (ex, ey) = (r.cx, r.cy);
        self.rectflag = false;
        (self.selrx, self.selx) = (sx, sx);
        (self.selry, self.sely) = (sy, sy);
        (self.endselrx, self.endselx) = (ex, ex);
        (self.endselry, self.endsely) = (ey, ey);
        let x = self.cx;
        let y = self.py(g);
        self.dx = fx;
        self.dy = fy;
        if self.cursordrag != Drag::None && (y < fy || (y == fy && x < fx)) {
            self.lineflag = LineSel::RightLeft;
            self.cursordrag = Drag::Sel;
            self.scroll_to(g, sx, sy);
        } else {
            self.lineflag = LineSel::LeftRight;
            if self.cursordrag != Drag::None {
                self.cursordrag = Drag::EndSel;
                let x = if self.selflag == SelMode::Line { self.cursor_limit(g, ey, false) } else { ex };
                self.scroll_to(g, x, ey);
            }
        }
        if self.selflag == SelMode::Word {
            self.set_selection(g, true);
        } else if self.cursordrag == Drag::None {
            self.set_selection(g, false);
        }
    }

    /// Copy mode's formats, for send-keys -F (#{copy_cursor_word} and the
    /// like); other text is left as it is.
    pub fn expand(&self, g: &dyn Grid, s: &str) -> String {
        s.replace("#{copy_cursor_word}", &self.cursor_word(g))
            .replace("#{copy_cursor_line}", &self.cursor_line(g))
            .replace("#{search_match}", &self.match_at_cursor(g).unwrap_or_default())
            .replace("#{copy_cursor_x}", &self.cx.to_string())
            .replace("#{copy_cursor_y}", &self.cy.to_string())
            .replace("#{scroll_position}", &self.oy.to_string())
    }
}

/// A pane's terminal as copy mode's grid. Rows are read once and kept in
/// `cache` (the terminal doesn't change while a pane is in copy mode: its
/// output waits); empty it when the terminal changes.
pub struct TermGrid<'a> {
    pub term: &'a crate::ghostty::Terminal,
    pub cache: &'a std::cell::RefCell<std::collections::HashMap<u32, Rc<Row>>>,
    sx: u32,
    sy: u32,
    hsize: u32,
}

impl<'a> TermGrid<'a> {
    pub fn new(term: &'a crate::ghostty::Terminal, cache: &'a std::cell::RefCell<std::collections::HashMap<u32, Rc<Row>>>) -> TermGrid<'a> {
        let (cols, rows) = term.size();
        let (_, hsize) = term.scrolled();
        TermGrid { term, cache, sx: cols.max(1) as u32, sy: rows.max(1) as u32, hsize: hsize as u32 }
    }
}

impl Grid for TermGrid<'_> {
    fn sx(&self) -> u32 {
        self.sx
    }
    fn sy(&self) -> u32 {
        self.sy
    }
    fn hsize(&self) -> u32 {
        self.hsize
    }
    fn row(&self, py: u32) -> Rc<Row> {
        if let Some(r) = self.cache.borrow().get(&py) {
            return r.clone();
        }
        let r = Rc::new(self.term.read_row(py, self.sx as u16));
        self.cache.borrow_mut().insert(py, r.clone());
        r
    }
}

/// A grid in memory, for the tests.
#[cfg(test)]
pub struct MemGrid {
    pub sx: u32,
    pub sy: u32,
    pub rows: Vec<Rc<Row>>,
}

#[cfg(test)]
impl MemGrid {
    /// Rows from lines of text; a line ending in `\` wraps onto the next
    /// (and is sx wide). Characters in CJK ranges are wide.
    pub fn new(sx: u32, sy: u32, lines: &[&str]) -> MemGrid {
        let mut rows: Vec<Rc<Row>> = lines
            .iter()
            .map(|l| {
                let (text, wrapped) = match l.strip_suffix('\\') {
                    Some(t) => (t, true),
                    None => (*l, false),
                };
                let mut r = Row::new(wrapped);
                for c in text.chars() {
                    r.push(c);
                    if ('\u{1100}'..='\u{115f}').contains(&c) || ('\u{2e80}'..='\u{a4cf}').contains(&c) || ('\u{ac00}'..='\u{d7a3}').contains(&c) || ('\u{ff00}'..='\u{ff60}').contains(&c) {
                        r.push_pad();
                    }
                }
                // As the terminal's rows: a row that goes on keeps its spaces.
                if !wrapped {
                    r.trim();
                }
                Rc::new(r)
            })
            .collect();
        while rows.len() < sy as usize {
            rows.push(Rc::new(Row::new(false)));
        }
        MemGrid { sx, sy, rows }
    }
}

#[cfg(test)]
impl Grid for MemGrid {
    fn sx(&self) -> u32 {
        self.sx
    }
    fn sy(&self) -> u32 {
        self.sy
    }
    fn hsize(&self) -> u32 {
        self.rows.len() as u32 - self.sy
    }
    fn row(&self, py: u32) -> Rc<Row> {
        self.rows.get(py as usize).cloned().unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(c: &mut CopyMode, g: &dyn Grid, cmds: &[&str]) -> Outcome {
        let mut last = Outcome::default();
        for cmd in cmds {
            let mut w = cmd.splitn(2, ' ');
            let name = w.next().unwrap();
            let args: Vec<&str> = w.next().into_iter().collect();
            last = c.command(g, name, &args);
        }
        last
    }

    fn at(c: &CopyMode) -> (u32, u32, u32) {
        (c.cx, c.cy, c.oy)
    }

    #[test]
    fn words_and_lines() {
        let g = MemGrid::new(20, 3, &["foo bar=baz qux", "  indented line", "last"]);
        let mut c = CopyMode::new(&g, Options { word_separators: " =,".into(), ..Default::default() }, 0, 0);
        run(&mut c, &g, &["next-word"]);
        assert_eq!(at(&c), (4, 0, 0));
        run(&mut c, &g, &["next-word"]);
        assert_eq!(at(&c), (7, 0, 0)); // '=' is a separator word
        run(&mut c, &g, &["next-word-end"]);
        assert_eq!(at(&c), (10, 0, 0));
        run(&mut c, &g, &["end-of-line"]);
        assert_eq!(at(&c), (14, 0, 0));
        run(&mut c, &g, &["cursor-down"]);
        assert_eq!(at(&c), (14, 1, 0)); // follows line ends
        run(&mut c, &g, &["back-to-indentation"]);
        assert_eq!(at(&c), (2, 1, 0));
        run(&mut c, &g, &["previous-word"]);
        assert_eq!(at(&c), (12, 0, 0));
        run(&mut c, &g, &["previous-word"]);
        assert_eq!(at(&c), (8, 0, 0));
    }

    #[test]
    fn select_and_copy() {
        let g = MemGrid::new(20, 3, &["hello world", "second line", ""]);
        let mut c = CopyMode::new(&g, Options::default(), 0, 0);
        let o = run(&mut c, &g, &["begin-selection", "next-word-end", "copy-pipe-and-cancel"]);
        assert_eq!(o.copy.as_deref(), Some("hello"));
        assert!(o.cancel);
        let mut c = CopyMode::new(&g, Options::default(), 3, 0);
        let o = run(&mut c, &g, &["select-line", "cursor-down", "copy-selection"]);
        // vi: a line selection keeps the last newline.
        assert_eq!(o.copy.as_deref(), Some("hello world\nsecond line\n"));
        let mut c = CopyMode::new(&g, Options::default(), 1, 0);
        let o = run(&mut c, &g, &["begin-selection", "rectangle-toggle", "cursor-down", "cursor-right", "cursor-right", "copy-selection"]);
        assert_eq!(o.copy.as_deref(), Some("ell\neco"));
    }

    #[test]
    fn wrapped_lines_copy_joined() {
        let g = MemGrid::new(5, 3, &["abcde\\", "fg", "x"]);
        let mut c = CopyMode::new(&g, Options::default(), 0, 0);
        let o = run(&mut c, &g, &["select-line", "copy-selection"]);
        assert_eq!(o.copy.as_deref(), Some("abcdefg
"));
    }

    #[test]
    fn search_wraps_and_counts() {
        let lines: Vec<String> = (0..30).map(|i| if i % 10 == 3 { format!("line {i} Needle") } else { format!("line {i}") }).collect();
        let refs: Vec<&str> = lines.iter().map(|s| s.as_str()).collect();
        let g = MemGrid::new(20, 5, &refs);
        // At the bottom, as copy mode starts.
        let mut c = CopyMode::new(&g, Options::default(), 0, 4);
        run(&mut c, &g, &["search-backward needle"]);
        assert_eq!(c.py(&g), 23);
        assert_eq!(c.cx, 8);
        assert_eq!(c.position(&g).unwrap(), "[6/25] (3 results)");
        run(&mut c, &g, &["search-again"]);
        assert_eq!(c.py(&g), 13);
        run(&mut c, &g, &["search-reverse"]);
        assert_eq!(c.py(&g), 23);
        // Wraps to the top.
        run(&mut c, &g, &["search-reverse"]);
        assert_eq!(c.py(&g), 3);
        // An uppercase letter: case matters.
        run(&mut c, &g, &["search-forward NEEDLE"]);
        assert_eq!(c.position(&g).unwrap(), "[25/25] (0 results)");
        // Motions keep the matches in vi; begin-selection drops them.
        run(&mut c, &g, &["search-forward Needle", "cursor-down"]);
        assert!(c.matches.is_some());
        run(&mut c, &g, &["begin-selection"]);
        assert!(!c.matches.is_some());
    }

    #[test]
    fn jumps_and_brackets() {
        let g = MemGrid::new(30, 2, &["fn f(a, (b)) { x; }", ""]);
        let mut c = CopyMode::new(&g, Options::default(), 0, 0);
        run(&mut c, &g, &["jump-forward ("]);
        assert_eq!(c.cx, 4);
        run(&mut c, &g, &["jump-again"]);
        assert_eq!(c.cx, 8);
        run(&mut c, &g, &["jump-reverse"]);
        assert_eq!(c.cx, 4);
        run(&mut c, &g, &["next-matching-bracket"]);
        assert_eq!(c.cx, 11);
        run(&mut c, &g, &["next-matching-bracket"]);
        assert_eq!(c.cx, 4);
        run(&mut c, &g, &["jump-to-forward ;"]);
        assert_eq!(c.cx, 15);
    }

    #[test]
    fn paging_and_history() {
        let lines: Vec<String> = (0..100).map(|i| format!("{i}")).collect();
        let refs: Vec<&str> = lines.iter().map(|s| s.as_str()).collect();
        let g = MemGrid::new(10, 10, &refs);
        let mut c = CopyMode::new(&g, Options::default(), 0, 9);
        run(&mut c, &g, &["page-up"]);
        assert_eq!(at(&c), (0, 9, 8));
        run(&mut c, &g, &["halfpage-up"]);
        assert_eq!(at(&c), (0, 9, 13));
        run(&mut c, &g, &["history-top"]);
        assert_eq!(at(&c), (0, 0, 90));
        run(&mut c, &g, &["goto-line 5"]);
        assert_eq!(c.oy, 5);
        c.scroll_exit = true;
        let o = run(&mut c, &g, &["history-bottom", "scroll-down"]);
        assert!(o.cancel);
    }

    #[test]
    fn wide_characters() {
        let g = MemGrid::new(10, 2, &["a中文b", ""]);
        let mut c = CopyMode::new(&g, Options::default(), 0, 0);
        run(&mut c, &g, &["cursor-right"]);
        assert_eq!(c.cx, 1);
        run(&mut c, &g, &["cursor-right"]);
        assert_eq!(c.cx, 3);
        run(&mut c, &g, &["end-of-line"]);
        assert_eq!(c.cx, 5);
        run(&mut c, &g, &["search-backward 文"]);
        assert_eq!(c.cx, 3);
        let o = run(&mut c, &g, &["begin-selection", "end-of-line", "copy-selection"]);
        assert_eq!(o.copy.as_deref(), Some("文b"));
    }

    #[test]
    fn selection_spans() {
        let g = MemGrid::new(10, 3, &["abcdef", "ghijkl", "mnopqr"]);
        let mut c = CopyMode::new(&g, Options::default(), 2, 0);
        run(&mut c, &g, &["begin-selection", "cursor-down"]);
        let s = c.spans(&g);
        assert_eq!(s, vec![Span { row: 0, a: 2, b: 9, kind: SpanKind::Selection }, Span { row: 1, a: 0, b: 2, kind: SpanKind::Selection }]);
    }

    #[test]
    fn cursor_word() {
        let g = MemGrid::new(30, 1, &["see foo-bar=baz here"]);
        let mut c = CopyMode::new(&g, Options { word_separators: " =".into(), ..Default::default() }, 6, 0);
        assert_eq!(c.cursor_word(&g), "foo-bar");
        c.cx = 0;
        assert_eq!(c.cursor_word(&g), "see");
    }

    // The cases of tools/copymode/diff.py, which compares what they give
    // with tmux's copy mode: one line each (see there).
    #[test]
    #[ignore]
    fn tmux_differential() {
        let dir = std::env::var("SVCOPYDIFF").expect("SVCOPYDIFF: see tools/copymode/diff.py");
        let read = |f: &str| std::fs::read_to_string(format!("{dir}/{f}")).unwrap();
        let rows = read("rows.txt");
        let lines: Vec<&str> = rows.split('\n').collect();
        let meta = read("meta.txt");
        let (nums, separators) = meta.split_at(meta.match_indices(' ').nth(3).unwrap().0);
        let n: Vec<u32> = nums.split(' ').map(|v| v.parse().unwrap()).collect();
        let g = MemGrid::new(n[0], n[1], &lines);
        let opts = Options { vi: true, wrap_search: true, word_separators: separators[1..].to_string() };
        for (i, case) in read("cases.txt").lines().enumerate() {
            let mut c = CopyMode::new(&g, opts.clone(), n[2], n[3]);
            let mut copy: Option<String> = None;
            let mut live = true;
            for cmd in case.split(" ; ") {
                let (count, rest) = match cmd.split_once('*') {
                    Some((k, r)) if k.chars().all(|d| d.is_ascii_digit()) => (Some(k.parse::<u32>().unwrap()), r),
                    _ => (None, cmd),
                };
                let (name, arg) = match rest.split_once(' ') {
                    Some((a, b)) => (a, Some(b)),
                    None => (rest, None),
                };
                if let Some(k) = count {
                    c.prefix = k;
                }
                let args: Vec<&str> = arg.into_iter().collect();
                let out = c.command(&g, name, &args);
                if let Some(t) = out.copy.filter(|t| !t.is_empty()) {
                    copy = Some(t);
                }
                if out.cancel {
                    live = false;
                    break;
                }
            }
            let state = if live {
                if let Some(t) = c.command(&g, "copy-selection-no-clear", &[]).copy.filter(|t| !t.is_empty()) {
                    copy = Some(t);
                }
                format!("1 {} {} {}", c.cx, c.cy, c.oy)
            } else {
                "0".to_string()
            };
            let copy = copy.map_or("EMPTYMARK".to_string(), |t| t.replace('\\', "\\\\").replace('\n', "\\n"));
            println!("CASE {i}\t{state}\t{copy}");
        }
    }
}
#[cfg(test)]
mod preview_tests {
    use super::*;

    #[test]
    fn large_preview_replaces_cancels_and_wraps() {
        let mut lines = vec!["other"; 2000];
        lines[10] = "distant";
        lines[1998] = "nearby";
        let g = MemGrid::new(10, 10, &lines);
        let mut c = CopyMode::new(&g, Options { vi: true, wrap_search: true, word_separators: " ".into() }, 0, 9);
        c.search_preview(&g, false, Some("near"));
        assert_eq!(c.py(&g), 1998);
        assert!(c.preview.is_some());
        c.search_preview(&g, false, None);
        assert_eq!(c.py(&g), 1999);
        assert_eq!(c.preview_step(&g), None);

        c.search_preview(&g, false, Some("other"));
        c.search_preview(&g, true, Some("distant"));
        assert!(c.position(&g).unwrap().contains("searching"));
        while c.preview_step(&g) == Some(true) {}
        assert_eq!(c.py(&g), 10);
        assert!(c.position(&g).unwrap().contains("(1 results)"));
        c.end_preview();
        c.command(&g, "search-forward", &["distant"]);
        assert_eq!(c.py(&g), 10);
        c.search_preview(&g, true, Some("missing"));
        while c.preview_step(&g) == Some(true) {}
        assert_eq!(c.py(&g), 10);
        assert!(c.position(&g).unwrap().contains("(0 results)"));
    }

    #[test]
    fn confirm_while_indexing_finds_wrapped_match() {
        let mut lines = vec!["abc"; 1000];
        lines[100] = "xxabc\\";
        lines[101] = "def";
        let g = MemGrid::new(5, 6, &lines);
        let mut c = CopyMode::new(&g, Options { vi: true, wrap_search: false, word_separators: " ".into() }, 0, 5);
        c.search_preview(&g, false, Some("abcdef"));
        c.end_preview();
        c.command(&g, "search-backward", &["abcdef"]);
        assert_eq!((c.cx, c.py(&g)), (2, 100));
        assert_eq!(c.preview_step(&g), None);
    }

    // A search typed with its preview, then run (as the prompt's Enter
    // does): it ends where the preview showed.
    #[test]
    fn preview_then_search() {
        let lines: Vec<String> = (1..=300).map(|i| format!("text-line-{i}")).chain(["foo bar=baz,qux done".to_string(), String::new()]).collect();
        let refs: Vec<&str> = lines.iter().map(|s| s.as_str()).collect();
        let g = MemGrid::new(100, 57, &refs);
        let mut c = CopyMode::new(&g, Options { vi: true, wrap_search: true, word_separators: " ".into() }, 0, 56);
        for k in ["cursor-up", "cursor-up", "cursor-up"] {
            c.command(&g, k, &[]);
        }
        assert_eq!((c.cx, c.cy, c.oy), (12, 53, 0));
        let mut s = String::new();
        for ch in "line-29".chars() {
            s.push(ch);
            c.search_preview(&g, false, Some(&s));
        }
        assert_eq!((c.cx, c.cy), (5, 53));
        assert_eq!(c.position(&g).as_deref(), Some("[0/245] (11 results)"));
        c.end_preview();
        assert_eq!((c.cx, c.cy), (12, 53));
        c.command(&g, "search-backward", &["line-29"]);
        assert_eq!((c.cx, c.cy, c.oy), (5, 53, 0));
        assert_eq!(c.position(&g).as_deref(), Some("[0/245] (11 results)"));
    }
}
