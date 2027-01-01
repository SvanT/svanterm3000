// tmux control mode's wire format (tmux -C): lines from the server, either
// a reply block (%begin .. %end/%error, one per command sent, in order) or a
// notification (%output, %layout-change, ...). Commands go the other way as
// lines of tmux command syntax.

use memchr::memchr;
use std::borrow::Cow;

/// One line from the server, as far as framing is concerned.
#[derive(Debug, PartialEq)]
pub enum Line<'a> {
    /// %begin <time> <number> <flags>: flags 1 = a command this client sent.
    Begin { number: u64, ours: bool },
    /// %end / %error with the same number as its %begin.
    End { number: u64, error: bool },
    /// %output %<pane> <data>, or %extended-output %<pane> <age> ... : <data>
    /// with how long (ms) tmux held the output before sending it.
    Output { pane: u32, age: Option<u32>, data: Cow<'a, [u8]> },
    /// Any other notification: its name (without %) and the rest of the line.
    Notice { name: &'a str, args: &'a str },
    /// Not a % line: the body of a reply block.
    Text(&'a [u8]),
}

pub fn parse(line: &[u8]) -> Line<'_> {
    if line.first() != Some(&b'%') {
        return Line::Text(line);
    }
    // %output's data is the pane's bytes as tmux read them, cut wherever a
    // read ended: one line can end inside a UTF-8 character and the next one
    // start there. So only the header has to be text, never the data.
    if let Some(args) = line.strip_prefix(b"%output ") {
        let (p, data) = match args.iter().position(|&b| b == b' ') {
            Some(n) => (&args[..n], &args[n + 1..]),
            None => (args, &b""[..]), // output of nothing
        };
        return match std::str::from_utf8(p).ok().and_then(pane_id) {
            Some(pane) => Line::Output { pane, age: None, data: unescape(data) },
            None => Line::Text(line),
        };
    }
    if let Some(args) = line.strip_prefix(b"%extended-output ") {
        let mut words = args.split(|&b| b == b' ');
        let p = words.next().unwrap_or(b"");
        let age = words.next().and_then(|a| std::str::from_utf8(a).ok()).and_then(|a| a.parse().ok());
        let data = args.windows(3).position(|w| w == b" : ").map_or(&b""[..], |n| &args[n + 3..]);
        return match std::str::from_utf8(p).ok().and_then(pane_id) {
            Some(pane) => Line::Output { pane, age, data: unescape(data) },
            None => Line::Text(line),
        };
    }
    let Ok(text) = std::str::from_utf8(line) else {
        // Notifications are ASCII up to their arguments. A body line can be
        // anything.
        return Line::Text(line);
    };
    let (name, args) = text[1..].split_once(' ').unwrap_or((&text[1..], ""));
    let block = |args: &str| -> Option<(u64, u64)> {
        let mut it = args.split(' ');
        let _time = it.next()?;
        let number = it.next()?.parse().ok()?;
        let flags = it.next().and_then(|f| f.parse().ok()).unwrap_or(0);
        Some((number, flags))
    };
    match name {
        "begin" => match block(args) {
            Some((number, flags)) => Line::Begin { number, ours: flags & 1 != 0 },
            None => Line::Text(line),
        },
        "end" | "error" => match block(args) {
            Some((number, _)) => Line::End { number, error: name == "error" },
            None => Line::Text(line),
        },
        _ => Line::Notice { name, args },
    }
}

/// "%12" -> 12 (also "@3" and "$0" for windows and sessions).
pub fn pane_id(s: &str) -> Option<u32> {
    id(s, '%')
}

pub fn window_id(s: &str) -> Option<u32> {
    id(s, '@')
}

fn id(s: &str, sigil: char) -> Option<u32> {
    s.strip_prefix(sigil)?.parse().ok()
}

/// %output and capture-pane -C escape control bytes and backslashes as \ooo.
pub(super) fn unescape(s: &[u8]) -> Cow<'_, [u8]> {
    let Some(mut i) = memchr(b'\\', s) else { return Cow::Borrowed(s) };
    let mut out = Vec::with_capacity(s.len());
    // Most output is literal, with a pair of escapes at each line break.
    out.extend_from_slice(&s[..i]);
    while i < s.len() {
        if s[i] != b'\\' {
            let n = memchr(b'\\', &s[i..]).unwrap_or(s.len() - i);
            out.extend_from_slice(&s[i..i + n]);
            i += n;
        } else if i + 4 <= s.len() && s[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c)) {
            out.push((s[i + 1] - b'0') << 6 | (s[i + 2] - b'0') << 3 | (s[i + 3] - b'0'));
            i += 4;
        } else {
            out.push(s[i]);
            i += 1;
        }
    }
    Cow::Owned(out)
}

/// A word for a tmux command line, taken literally.
pub fn quote(s: &str) -> String {
    if !s.contains('\'') {
        return format!("'{s}'");
    }
    // Double quotes: backslash escapes; $ would expand a variable.
    let mut q = String::with_capacity(s.len() + 2);
    q.push('"');
    for c in s.chars() {
        match c {
            '"' | '\\' | '$' => {
                q.push('\\');
                q.push(c);
            }
            '\n' => q.push_str("\\n"),
            '\r' => q.push_str("\\r"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => q.push_str(&format!("\\{:03o}", c as u32)),
            c => q.push(c),
        }
    }
    q.push('"');
    q
}

/// Any text (newlines, control characters, quotes) as one double-quoted
/// tmux word.
pub fn quote_text(q: &mut Vec<u8>, s: &str, normalize_crlf: bool) {
    // Leave room for escapes and the paste command after the text.
    // Otherwise even a plain paste doubles its allocation at the last byte.
    let plain = s.bytes().all(|c| !matches!(c, 0..=31 | 127 | b'"' | b'\\' | b'$'));
    q.reserve(s.len() + 512 + if plain { 0 } else { s.len() / 4 });
    q.push(b'"');
    if plain {
        q.extend_from_slice(s.as_bytes());
        q.push(b'"');
        return;
    }
    for (i, c) in s.bytes().enumerate() {
        match c {
            b'"' | b'\\' | b'$' => {
                q.push(b'\\');
                q.push(c);
            }
            b'\n' => q.extend_from_slice(b"\\n"),
            b'\r' if normalize_crlf && s.as_bytes().get(i + 1) == Some(&b'\n') => {}
            b'\r' => q.extend_from_slice(b"\\r"),
            b'\t' => q.extend_from_slice(b"\\t"),
            0..=31 | 127 => q.extend_from_slice(&[b'\\', b'0' + (c >> 6), b'0' + ((c >> 3) & 7), b'0' + (c & 7)]),
            c => q.push(c),
        }
    }
    q.push(b'"');
}

/// Splits a byte stream into lines, keeping a partial last line for later.
#[derive(Default)]
pub struct Lines {
    partial: Vec<u8>,
}

impl Lines {
    /// Calls `f` with each complete line of `data` (without its newline).
    pub fn feed(&mut self, data: &[u8], mut f: impl FnMut(&[u8])) {
        let mut rest = data;
        if !self.partial.is_empty() {
            match memchr(b'\n', rest) {
                Some(n) => {
                    self.partial.extend_from_slice(&rest[..n]);
                    f(strip_cr(&self.partial));
                    self.partial.clear();
                    rest = &rest[n + 1..];
                }
                None => {
                    self.partial.extend_from_slice(rest);
                    return;
                }
            }
        }
        while let Some(n) = memchr(b'\n', rest) {
            f(strip_cr(&rest[..n]));
            rest = &rest[n + 1..];
        }
        self.partial.extend_from_slice(rest);
    }

    pub fn clear(&mut self) {
        self.partial.clear();
    }
}

fn strip_cr(l: &[u8]) -> &[u8] {
    l.strip_suffix(b"\r").unwrap_or(l)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn framing() {
        assert_eq!(parse(b"%begin 1796224804 375 1"), Line::Begin { number: 375, ours: true });
        assert_eq!(parse(b"%begin 1796224803 373 0"), Line::Begin { number: 373, ours: false });
        assert_eq!(parse(b"%end 1796224804 375 1"), Line::End { number: 375, error: false });
        assert_eq!(parse(b"%error 1796224804 383 1"), Line::End { number: 383, error: true });
        assert_eq!(parse(b"%session-changed $0 cc"), Line::Notice { name: "session-changed", args: "$0 cc" });
        assert_eq!(parse(b"%exit"), Line::Notice { name: "exit", args: "" });
        assert_eq!(parse(b"plain text"), Line::Text(b"plain text"));
    }

    #[test]
    fn output() {
        assert_eq!(
            parse(br"%output %2 ;#$'~{\134a-^^A\015\012$ "),
            Line::Output { pane: 2, age: None, data: Cow::Borrowed(b";#$'~{\\a-^^A\r\n$ ") }
        );
        assert_eq!(parse(b"%extended-output %7 12 : hi\\033[0m"), Line::Output { pane: 7, age: Some(12), data: Cow::Borrowed(b"hi\x1b[0m") });
        // UTF-8 passes through.
        assert_eq!(parse("%output %0 å✓".as_bytes()), Line::Output { pane: 0, age: None, data: Cow::Borrowed("å✓".as_bytes()) });
        assert!(matches!(parse(b"%extended-output %7 1 : text"), Line::Output { data: Cow::Borrowed(b"text"), .. }));
        assert_eq!(parse(b"%output %3"), Line::Output { pane: 3, age: None, data: Cow::Borrowed(b"") });
        assert_eq!(parse(b"%output x y"), Line::Text(b"%output x y"));
    }

    #[test]
    fn output_split_inside_a_character() {
        // tmux cuts %output wherever its read of the pane ended, so a line
        // can end inside a UTF-8 character and the next start there. Those
        // halves were taken for reply text and dropped: a fast table lost
        // whole stretches (newlines included) until a redraw.
        let row = "│ 12 │ ───┼─── │ å ✓ │".as_bytes();
        for cut in 0..=row.len() {
            let mut got = Vec::new();
            for (n, half) in [&row[..cut], &row[cut..]].into_iter().enumerate() {
                let mut line = b"%output %4 ".to_vec();
                line.extend_from_slice(half);
                match parse(&line) {
                    Line::Output { pane: 4, data, .. } => got.extend_from_slice(&data),
                    other => panic!("cut {cut}, half {n}: {other:?}"),
                }
                let mut line = b"%extended-output %4 7 : ".to_vec();
                line.extend_from_slice(half);
                assert!(matches!(parse(&line), Line::Output { pane: 4, .. }), "extended, cut {cut}");
            }
            assert_eq!(got, row, "cut {cut}");
        }
    }

    #[test]
    fn unescape_edges() {
        assert_eq!(unescape(br"\\"), br"\\".to_vec()); // not an escape
        assert_eq!(unescape(br"\01"), br"\01".to_vec()); // too short
        assert_eq!(unescape(br"x\033"), b"x\x1b".to_vec());
        assert_eq!(unescape(br"\015\012a\134\bad\033[0m\"), b"\r\na\\\\bad\x1b[0m\\".to_vec());
    }

    #[test]
    fn output_across_chunks() {
        let text = "plain text ".repeat(512);
        let wire = format!("%extended-output %2 1 : {text}\\015\\012\r\n%output %2 \\033[0m{text}\n");
        for size in [1, 17, 4096, wire.len()] {
            let mut lines = Lines::default();
            let mut got = Vec::new();
            for chunk in wire.as_bytes().chunks(size) {
                lines.feed(chunk, |line| match parse(line) {
                    Line::Output { pane: 2, data, .. } => got.extend_from_slice(&data),
                    other => panic!("unexpected line: {other:?}"),
                });
            }
            assert_eq!(got, format!("{text}\r\n\x1b[0m{text}").as_bytes());
        }
    }

    #[test]
    fn quoting() {
        assert_eq!(quote(";"), "';'");
        assert_eq!(quote("'"), "\"'\"");
        assert_eq!(quote("M-'"), "\"M-'\"");
        let mut out = Vec::new();
        quote_text(&mut out, "a\"b$c\\d\ne\x01", false);
        assert_eq!(out, b"\"a\\\"b\\$c\\\\d\\ne\\001\"");
        out.clear();
        quote_text(&mut out, "a\r\nb\r\r\n\n", true);
        assert_eq!(out, b"\"a\\nb\\r\\n\\n\"");
    }

    #[test]
    fn lines() {
        let mut l = Lines::default();
        let mut got = Vec::new();
        l.feed(b"%beg", |x| got.push(x.to_vec()));
        l.feed(b"in 1 2 1\nbody\r\n%end", |x| got.push(x.to_vec()));
        l.feed(b" 1 2 1\n", |x| got.push(x.to_vec()));
        assert_eq!(got, vec![b"%begin 1 2 1".to_vec(), b"body".to_vec(), b"%end 1 2 1".to_vec()]);
    }
}
