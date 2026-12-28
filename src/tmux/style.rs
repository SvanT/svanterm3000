// tmux styles ("bg=#2d2d2d,fg=#808080") and the style markup in expanded
// formats ("#[fg=..]text#[align=right]..."), as tmux's format_draw lays
// them out: the status line and pane titles.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Color {
    Default,
    Palette(u8),
    Rgb(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Style {
    pub fg: Color,
    pub bg: Color,
    pub bold: bool,
    pub dim: bool,
    pub underline: bool,
    pub italic: bool,
    pub reverse: bool,
    pub strike: bool,
}

impl Default for Style {
    fn default() -> Style {
        Style { fg: Color::Default, bg: Color::Default, bold: false, dim: false, underline: false, italic: false, reverse: false, strike: false }
    }
}

pub fn color(s: &str) -> Option<Color> {
    let s = s.to_ascii_lowercase();
    // tmux 3.8's theme colours (themeyellow): the plain ones here.
    let s = s.strip_prefix("theme").map(str::to_string).unwrap_or(s);
    if let Some(hex) = s.strip_prefix('#') {
        return (hex.len() == 6).then(|| u32::from_str_radix(hex, 16).ok().map(Color::Rgb)).flatten();
    }
    if let Some(n) = s.strip_prefix("colour").or_else(|| s.strip_prefix("color")) {
        return n.parse().ok().map(Color::Palette);
    }
    const NAMES: [&str; 8] = ["black", "red", "green", "yellow", "blue", "magenta", "cyan", "white"];
    if let Some(i) = NAMES.iter().position(|&n| n == s) {
        return Some(Color::Palette(i as u8));
    }
    if let Some(i) = s.strip_prefix("bright").and_then(|b| NAMES.iter().position(|&n| n == b)) {
        return Some(Color::Palette(i as u8 + 8));
    }
    // 90-97: the bright colours by their SGR numbers.
    if let Ok(n) = s.parse::<u8>() {
        if (90..=97).contains(&n) {
            return Some(Color::Palette(n - 82));
        }
    }
    match s.as_str() {
        "default" | "terminal" => Some(Color::Default),
        _ => None,
    }
}

/// What a #[...] block or a style option says, besides colours and
/// attributes (applied to the style directly).
#[derive(Debug, Default)]
pub struct Directives {
    pub default: bool,
    pub align: Option<Align>,
    pub list: Option<List>,
    pub push_default: bool,
    pub pop_default: bool,
    pub fill: Option<Color>,
    /// range=window|N (Some(Some(N))), another range or norange (Some(None)).
    pub range: Option<Option<u32>>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Align {
    #[default]
    Left,
    Centre,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum List {
    On,
    Focus,
    LeftMarker,
    RightMarker,
    Off,
}

/// Applies a style string ("bg=red,bold" or "fg=x bold") to `st`. "default"
/// resets to `base`.
pub fn apply(st: &mut Style, spec: &str, base: &Style) -> Directives {
    let mut d = Directives::default();
    for word in spec.split([',', ' ']).filter(|w| !w.is_empty()) {
        let (key, value) = word.split_once('=').unwrap_or((word, ""));
        match key {
            "fg" => st.fg = color(value).unwrap_or(st.fg),
            "bg" => st.bg = color(value).unwrap_or(st.bg),
            "fill" => d.fill = color(value),
            "default" => {
                *st = *base;
                d.default = true;
            }
            "none" => {
                let (fg, bg) = (st.fg, st.bg);
                *st = Style { fg, bg, ..Style::default() };
            }
            "bold" | "bright" => st.bold = true,
            "nobold" | "nobright" => st.bold = false,
            "dim" => st.dim = true,
            "nodim" => st.dim = false,
            "underscore" | "underline" | "double-underscore" | "curly-underscore" | "dotted-underscore" | "dashed-underscore" => st.underline = true,
            "nounderscore" | "nounderline" => st.underline = false,
            "italics" => st.italic = true,
            "noitalics" => st.italic = false,
            "reverse" => st.reverse = true,
            "noreverse" => st.reverse = false,
            "strikethrough" => st.strike = true,
            "nostrikethrough" => st.strike = false,
            "align" => {
                d.align = match value {
                    "left" => Some(Align::Left),
                    "centre" | "center" | "absolute-centre" => Some(Align::Centre),
                    "right" => Some(Align::Right),
                    _ => None,
                }
            }
            "list" => {
                d.list = match value {
                    "on" => Some(List::On),
                    "focus" => Some(List::Focus),
                    "left-marker" => Some(List::LeftMarker),
                    "right-marker" => Some(List::RightMarker),
                    _ => None,
                }
            }
            "nolist" => d.list = Some(List::Off),
            "range" => d.range = Some(value.strip_prefix("window|").and_then(|n| n.parse().ok())),
            "norange" => d.range = Some(None),
            "push-default" => d.push_default = true,
            "pop-default" => d.pop_default = true,
            _ => {} // ignore, blink, hidden, ...
        }
    }
    d
}

/// The width of a character in cells: 2 for East Asian wide characters
/// and emoji shown as emoji, as tmux counts them.
pub fn char_width(c: char) -> usize {
    let u = c as u32;
    if u < 0x1100 {
        return 1;
    }
    let wide = matches!(u,
        0x1100..=0x115F | 0x2E80..=0x303E | 0x3041..=0x33FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF
        | 0xA000..=0xA4CF | 0xAC00..=0xD7A3 | 0xF900..=0xFAFF | 0xFE30..=0xFE4F | 0xFF00..=0xFF60
        | 0xFFE0..=0xFFE6 | 0x20000..=0x3FFFD)
        || crate::font::emoji_presentation(u);
    if wide { 2 } else { 1 }
}

/// One drawn cell: its character (None: the right half of a wide one).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cell {
    pub ch: Option<char>,
    pub style: Style,
}

/// Lays out expanded format markup in `width` cells, as tmux's
/// format_draw. Cells nothing is drawn in are None.
pub fn draw(markup: &str, base: Style, width: usize) -> Vec<Option<Cell>> {
    draw_ranges(markup, base, width).0
}

type Item = (Cell, Option<u32>);

// Keep the tab targets with their cells as the window list scrolls.
#[derive(Default)]
struct WindowList {
    cells: Vec<Item>,
    left: Vec<Item>,
    right: Vec<Item>,
    focus: std::ops::Range<usize>,
    align: Align,
}

impl WindowList {
    fn draw(&self, x: usize, width: usize, mut put: impl FnMut(usize, &[Item])) {
        let len = self.cells.len();
        if len <= width {
            let offset = match self.align {
                Align::Left => 0,
                Align::Centre => width / 2 - len / 2,
                Align::Right => width - len,
            };
            put(x + offset, &self.cells);
            return;
        }
        let left = self.left.len().min(width);
        let right = self.right.len().min(width - left);
        let centre = (self.focus.start + self.focus.end) / 2;
        let start = centre.saturating_sub(width / 2);
        if start == 0 {
            put(x, &self.cells[..width - right]);
            put(x + width - right, &self.right[..right]);
        } else if start + width >= len {
            put(x, &self.left[..left]);
            put(x + left, &self.cells[len - width + left..]);
        } else {
            put(x, &self.left[..left]);
            put(x + left, &self.cells[start + left..start + width - right]);
            put(x + width - right, &self.right[..right]);
        }
    }
}

/// draw, and each cell's window (range=window|N: the window index), for
/// clicks in the status line.
pub fn draw_ranges(markup: &str, base: Style, width: usize) -> (Vec<Option<Cell>>, Vec<Option<u32>>) {
    let mut parts: [Vec<Item>; 3] = Default::default();
    let mut list = WindowList::default();
    let mut range: Option<u32> = None;
    let mut part = Align::Left;
    let mut defaults = vec![base];
    let mut st = base;
    let mut mode = List::Off;
    let mut fill: Option<Color> = None;
    let mut chars = markup.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '#' {
            match chars.peek() {
                Some('#') => {
                    chars.next();
                }
                Some('[') => {
                    chars.next();
                    let mut spec = String::new();
                    for c in chars.by_ref() {
                        if c == ']' {
                            break;
                        }
                        spec.push(c);
                    }
                    let cur_base = *defaults.last().unwrap();
                    let d = apply(&mut st, &spec, &cur_base);
                    if d.push_default {
                        defaults.push(st);
                    }
                    if d.pop_default && defaults.len() > 1 {
                        defaults.pop();
                        st = *defaults.last().unwrap();
                    }
                    if let Some(a) = d.align {
                        part = a;
                    }
                    if let Some(l) = d.list {
                        mode = l;
                        if l == List::On {
                            list.align = part;
                        } else if l == List::Focus {
                            list.focus.start = list.cells.len();
                        }
                    }
                    if d.fill.is_some() {
                        fill = d.fill;
                    }
                    if let Some(r) = d.range {
                        range = r;
                    }
                    continue;
                }
                _ => {}
            }
        }
        if c < ' ' {
            continue;
        }
        let target = match mode {
            List::Off => &mut parts[part as usize],
            List::LeftMarker => &mut list.left,
            List::RightMarker => &mut list.right,
            List::On | List::Focus => &mut list.cells,
        };
        target.push((Cell { ch: Some(c), style: st }, range));
        if char_width(c) == 2 {
            target.push((Cell { ch: None, style: st }, range));
        }
        if mode == List::Focus {
            list.focus.end = target.len();
        }
    }
    let mut out: Vec<Option<Cell>> = vec![None; width];
    let mut ranges: Vec<Option<u32>> = vec![None; width];
    if let Some(f) = fill {
        for c in out.iter_mut() {
            *c = Some(Cell { ch: Some(' '), style: Style { bg: f, ..base } });
        }
    }
    let mut put = |at: usize, cells: &[Item]| {
        let len = cells.len().min(width.saturating_sub(at));
        for (i, (c, r)) in cells[..len].iter().enumerate() {
            // Don't draw half a wide glyph over an overflow marker.
            if (i == 0 && c.ch.is_none()) || (i + 1 == len && c.ch.is_some_and(|c| char_width(c) == 2)) {
                continue;
            }
            out[at + i] = Some(*c);
            ranges[at + i] = *r;
        }
    };
    let [left, centre, right] = &parts;
    if !list.cells.is_empty() {
        list.draw(left.len(), width.saturating_sub(left.len() + right.len() + centre.len()), &mut put);
    }
    put(width.saturating_sub(right.len()), right);
    put(width.saturating_sub(centre.len()) / 2, centre);
    put(0, left);
    (out, ranges)
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATUS: &str = "#[align=left range=left default]#[push-default]#[pop-default]#[norange default]#[list=on align=left]#[list=left-marker]<#[list=right-marker]>#[list=on]#[range=window|0 list=focus bg=#1e1e1e,fg=#ffffff]#[push-default] 0:dev* #[pop-default]#[norange list=on default] #[range=window|1 bg=#2d2d2d,fg=#808080]#[push-default] 1:mytitle- #[pop-default]#[norange default]#[nolist align=right range=right default]#[push-default]#[pop-default]#[norange default]";

    fn text(cells: &[Option<Cell>]) -> String {
        cells.iter().map(|c| c.and_then(|c| c.ch).unwrap_or('.')).collect()
    }

    #[test]
    fn status_line() {
        let base = Style { bg: Color::Rgb(0x252526), ..Style::default() };
        let cells = draw(STATUS, base, 30);
        assert_eq!(text(&cells), " 0:dev*   1:mytitle- .........");
        let at = |i: usize| cells[i].unwrap().style;
        assert_eq!(at(1).bg, Color::Rgb(0x1e1e1e));
        assert_eq!(at(1).fg, Color::Rgb(0xffffff));
        assert_eq!(at(8).bg, Color::Rgb(0x252526)); // the space between
        assert_eq!(at(10).fg, Color::Rgb(0x808080));
    }

    #[test]
    fn window_ranges() {
        let (_, ranges) = draw_ranges(STATUS, Style::default(), 30);
        let r = |i: usize| ranges[i];
        assert_eq!((r(0), r(1), r(7)), (Some(0), Some(0), Some(0)));
        assert_eq!(r(8), None); // the space between
        assert_eq!((r(9), r(20)), (Some(1), Some(1)));
        assert_eq!(r(21), None);
    }

    #[test]
    fn clipped_tabs_keep_their_targets() {
        let markup = "L#[list=on]#[list=left-marker]<#[list=right-marker]>#[list=on]\
            #[range=window|1]abcdef#[list=focus range=window|2]漢字#[list=on range=window|3]ghijkl\
            #[norange nolist align=right]R";
        let (cells, ranges) = draw_ranges(markup, Style::default(), 10);
        assert_eq!(text(&cells), "L<f漢.字.g>R");
        assert_eq!(ranges, [None, None, Some(1), Some(2), Some(2), Some(2), Some(2), Some(3), None, None]);
        let (cells, ranges) = draw_ranges(markup, Style::default(), 6);
        assert_eq!(text(&cells), "L<..>R");
        assert_eq!(ranges, [None; 6]);
        assert_eq!(text(&draw(markup, Style::default(), 3)), "L<R");
        assert!(draw(markup, Style::default(), 0).is_empty());
    }

    #[test]
    fn window_list_uses_space_between_fixed_labels() {
        let markup = "L:#[list=on align=centre]abc#[nolist align=right]R";
        assert_eq!(text(&draw(markup, Style::default(), 9)), "L:..abc.R");
    }

    #[test]
    fn aligned() {
        let cells = draw("ab#[align=right]yz#[align=centre]mm", Style::default(), 10);
        assert_eq!(text(&cells), "ab..mm..yz");
        assert_eq!(text(&draw("a##b", Style::default(), 4)), "a#b.");
    }

    #[test]
    fn styles() {
        let mut st = Style::default();
        apply(&mut st, "bg=#000000,fg=#808080", &Style::default());
        assert_eq!((st.fg, st.bg), (Color::Rgb(0x808080), Color::Rgb(0)));
        apply(&mut st, "fg=colour238 bold", &Style::default());
        assert_eq!(st.fg, Color::Palette(238));
        assert!(st.bold);
        assert_eq!(color("brightred"), Some(Color::Palette(9)));
        assert_eq!(color("default"), Some(Color::Default));
    }
}
