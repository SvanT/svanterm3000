// URL detection in a row of text, matching xterm.js's WebLinksAddon:
//   (https?|HTTPS?)://[^\s"'!*(){}|\\^<>`]*[^\s"':,.!?{}|\\^~\[\]`()<>]
// i.e. a run of URL characters after the scheme, minus trailing punctuation.

fn body_char(c: char) -> bool {
    !c.is_whitespace() && !"\"'!*(){}|\\^<>`".contains(c)
}

fn end_char(c: char) -> bool {
    !c.is_whitespace() && !"\"':,.!?{}|\\^~[]`()<>".contains(c)
}

use crate::copymode::{Row, Text};

// OSC 8 destinations come from the remote program. Never pass paths or
// arbitrary protocol handlers to the Windows shell.
pub fn web_url(uri: &str) -> bool {
    let Some((scheme, rest)) = uri.split_once("://") else { return false };
    if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") {
        return false;
    }
    let host = rest.split(['/', '?', '#']).next().unwrap().rsplit('@').next().unwrap();
    !host.is_empty() && !host.starts_with(':')
        && !uri.chars().any(|c| c.is_whitespace() || c.is_control() || matches!(c, '\\' | '"'))
}

pub type Link = (String, u16, u16);

/// Find the URLs on one physical row of a soft-wrapped line. Clip the
/// inclusive underline columns to that row, keeping the whole destination.
pub fn urls(row: &Row, span: std::ops::Range<u16>) -> Vec<Link> {
    let mut links = Vec::new();
    let mut i = 0;
    while i < u32::from(span.end) && i < row.cellsize() {
        let schemes = match row.text(i) {
            Text::Char('h') => ["https://", "http://"],
            Text::Char('H') => ["HTTPS://", "HTTP://"],
            _ => {
                i += 1;
                continue;
            }
        };
        let Some(scheme) = schemes.iter().find(|s| s.chars().enumerate().all(|(n, c)| row.text(i + n as u32) == Text::Char(c))) else {
            i += 1;
            continue;
        };
        let start = i;
        i += scheme.len() as u32;
        let mut end = None;
        while i < row.cellsize() {
            let c = match row.text(i) {
                Text::Char(c) => c,
                Text::Str(s) => s.chars().next().unwrap_or(' '),
                Text::Pad => {
                    i += 1;
                    continue;
                }
            };
            if !body_char(c) {
                break;
            }
            i += 1 + u32::from(row.padding(i + 1));
            if end_char(c) {
                end = Some(i);
            }
        }
        if let Some(end) = end.filter(|&e| u32::from(span.start) < e) {
            let mut url = String::new();
            for x in start..end {
                row.push_text(x, &mut url);
            }
            if web_url(&url) {
                links.push((url, (start as u16).saturating_sub(span.start), (end as u16).min(span.end) - span.start - 1));
            }
        }
    }
    links
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url_at(row: &Row, col: u16) -> Option<Link> {
        urls(row, 0..row.cellsize() as u16).into_iter().find(|&(_, a, b)| a <= col && col <= b)
    }

    #[test]
    fn web_targets() {
        for uri in ["http://localhost:3000", "HTTPS://[::1]:8000/", "https://例.org/a%20b"] {
            assert!(web_url(uri), "{uri}");
        }
        for uri in ["https://?q", "http://:80", "https://x@/a", "https://a\0b", "http://a\r\nb", r"https://a\b", "https://a\"b"] {
            assert!(!web_url(uri), "{uri:?}");
        }
    }

    fn cells(s: &str) -> Row {
        let mut row = Row::new(false);
        for c in s.chars() {
            row.push(c);
        }
        row
    }

    #[test]
    fn finds_url_under_column() {
        let row = cells("see https://example.com/a?b=c. next");
        assert_eq!(url_at(&row, 10).map(|u| u.0), Some("https://example.com/a?b=c".into()));
        assert_eq!(url_at(&row, 2), None);
        assert_eq!(url_at(&row, 31), None); // the trailing '.' is not part of it
    }

    #[test]
    fn trailing_punctuation_and_parens() {
        let row = cells("(http://x.org/p), and");
        assert_eq!(url_at(&row, 5).map(|u| u.0), Some("http://x.org/p".into()));
    }

    #[test]
    fn scheme_case() {
        assert!(url_at(&cells("HTTPS://X.ORG"), 3).is_some());
        assert!(url_at(&cells("Https://x.org"), 3).is_none());
    }

    #[test]
    fn wide_characters_keep_columns() {
        // "漢" takes two columns, so the URL starts at column 3.
        let mut row = cells("漢");
        row.push_pad();
        for c in " http://a.b".chars() {
            row.push(c);
        }
        let (url, start, end) = url_at(&row, 5).unwrap();
        assert_eq!((url.as_str(), start, end), ("http://a.b", 3, 12));
    }
}
