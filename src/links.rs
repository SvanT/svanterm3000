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

/// Search in terminal columns. Only build a string for the link we hit.
pub fn url_at(row: &Row, col: u16) -> Option<(String, u16, u16)> {
    let col = u32::from(col);
    let mut i = 0;
    while i <= col && i < row.cellsize() {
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
                Text::Str(s) => s.chars().next()?,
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
        if let Some(end) = end.filter(|&e| col < e) {
            let mut url = String::new();
            for x in start..end {
                row.push_text(x, &mut url);
            }
            return Some((url, start as u16, (end - 1) as u16));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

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
