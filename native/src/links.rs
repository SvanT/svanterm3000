// URL detection in a row of text, matching xterm.js's WebLinksAddon:
//   (https?|HTTPS?)://[^\s"'!*(){}|\\^<>`]*[^\s"':,.!?{}|\\^~\[\]`()<>]
// i.e. a run of URL characters after the scheme, minus trailing punctuation.

fn body_char(c: char) -> bool {
    !c.is_whitespace() && !"\"'!*(){}|\\^<>`".contains(c)
}

fn end_char(c: char) -> bool {
    !c.is_whitespace() && !"\"':,.!?{}|\\^~[]`()<>".contains(c)
}

/// The URL covering column `col` in `cells` (one entry per terminal column;
/// a wide character's second column is `None`), as the URL and its column
/// range.
pub fn url_at(cells: &[Option<char>], col: usize) -> Option<(String, usize, usize)> {
    // Columns as text, remembering each character's column.
    let mut text: Vec<(char, usize)> = Vec::with_capacity(cells.len());
    for (i, c) in cells.iter().enumerate() {
        if let Some(c) = c {
            text.push((*c, i));
        }
    }
    let chars: Vec<char> = text.iter().map(|t| t.0).collect();
    let mut i = 0;
    while i < chars.len() {
        let rest: String = chars[i..chars.len().min(i + 8)].iter().collect();
        let lower = rest.to_ascii_lowercase();
        let scheme_len = if lower.starts_with("https://") {
            8
        } else if lower.starts_with("http://") {
            7
        } else {
            i += 1;
            continue;
        };
        // xterm.js only accepts all-lowercase or all-uppercase schemes.
        let scheme: String = chars[i..i + scheme_len - 3].iter().collect();
        if scheme != scheme.to_lowercase() && scheme != scheme.to_uppercase() {
            i += 1;
            continue;
        }
        let mut j = i + scheme_len;
        while j < chars.len() && body_char(chars[j]) {
            j += 1;
        }
        // The last character must be an allowed ending; back off until it is.
        while j > i + scheme_len && !end_char(chars[j - 1]) {
            j -= 1;
        }
        if j > i + scheme_len {
            let (start_col, end_col) = (text[i].1, text[j - 1].1);
            if col >= start_col && col <= end_col {
                return Some((chars[i..j].iter().collect(), start_col, end_col));
            }
        }
        i = j.max(i + 1);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cells(s: &str) -> Vec<Option<char>> {
        s.chars().map(Some).collect()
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
        let row = vec![Some('漢'), None, Some(' '), Some('h'), Some('t'), Some('t'), Some('p'), Some(':'), Some('/'), Some('/'), Some('a'), Some('.'), Some('b')];
        let (url, start, end) = url_at(&row, 5).unwrap();
        assert_eq!((url.as_str(), start, end), ("http://a.b", 3, 12));
    }
}
