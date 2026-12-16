//! Display-width aware text helpers shared by UI and app helpers.

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::db::Cell;

pub fn display_width(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

pub fn char_width(c: char) -> usize {
    UnicodeWidthChar::width(c).unwrap_or(0)
}

/// Truncate to at most `max` terminal cells, appending `…` when shortened.
pub fn fit(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if display_width(s) <= max {
        return s.to_string();
    }
    let mut out = String::new();
    let mut w = 0usize;
    for ch in s.chars() {
        let cw = char_width(ch);
        if w + cw + 1 > max {
            break;
        }
        out.push(ch);
        w += cw;
    }
    out.push('…');
    out
}

/// Like `fit`, but without an ellipsis (used when a hard cut is wanted).
pub fn clamp_width(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut w = 0usize;
    for ch in s.chars() {
        let cw = char_width(ch);
        if w + cw > max {
            break;
        }
        out.push(ch);
        w += cw;
    }
    out
}

/// Make arbitrary cell text safe for single-line grid rendering.
pub fn clean_inline(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\n' => out.push('↵'),
            '\r' => {}
            '\t' => out.push(' '),
            c if c.is_control() => out.push('·'),
            c => out.push(c),
        }
    }
    out
}

/// Single-line, fitted cell representation (`NULL` for SQL NULL).
pub fn cell_inline(cell: &Cell) -> String {
    if cell.is_null() {
        return "NULL".to_string();
    }
    clean_inline(&cell.text)
}

/// Wrap prose to display width. Breaks at whitespace when possible, preserves
/// leading indentation, keeps explicit blank lines, and hard-breaks long words
/// (URLs, hashes, long identifiers) by character. Wide characters count 2.
pub fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = Vec::new();
    for paragraph in text.split('\n') {
        if paragraph.trim().is_empty() {
            out.push(String::new());
            continue;
        }
        let trimmed = paragraph.trim_start_matches([' ', '\t']);
        let indent_raw = &paragraph[..paragraph.len() - trimmed.len()];
        let mut indent = String::new();
        for ch in indent_raw.chars() {
            if ch == '\t' {
                indent.push_str("  ");
            } else {
                indent.push(ch);
            }
        }
        let indent_w = display_width(&indent);
        let prefix = if indent_w + 2 > width {
            String::new()
        } else {
            indent
        };
        let pref_w = display_width(&prefix);
        let body = trimmed.trim_end();
        let mut line = prefix.clone();
        let mut line_w = pref_w;
        let mut has_word = false;

        for word in body.split_whitespace() {
            let ww = display_width(word);
            if has_word {
                if line_w + 1 + ww <= width {
                    line.push(' ');
                    line.push_str(word);
                    line_w += 1 + ww;
                    continue;
                }
                // Flush the current line and start a fresh one.
                out.push(std::mem::take(&mut line));
                line = prefix.clone();
                line_w = pref_w;
                has_word = false;
            }
            if line_w + ww <= width {
                line.push_str(word);
                line_w += ww;
                has_word = true;
                continue;
            }
            // Word longer than a full line: hard-break it by character.
            for ch in word.chars() {
                let cw = char_width(ch);
                if line_w + cw > width && (has_word || line_w > pref_w) {
                    out.push(std::mem::take(&mut line));
                    line = prefix.clone();
                    line_w = pref_w;
                }
                line.push(ch);
                line_w += cw;
                has_word = true;
            }
        }
        if has_word || line_w > pref_w {
            out.push(line);
        }
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

/// Counts with thousands separators: 1234567 → "1,234,567".
pub fn format_count(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    let len = digits.len();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (len - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

pub fn format_duration_ms(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms} ms")
    } else if ms < 60_000 {
        format!("{:.2} s", ms as f64 / 1000.0)
    } else {
        format!("{}m {:02}s", ms / 60_000, (ms % 60_000) / 1000)
    }
}

pub fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.2} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_and_clamp_respect_display_width() {
        assert_eq!(fit("hello", 10), "hello");
        assert_eq!(fit("hello world", 6), "hello…");
        assert_eq!(fit("名字测试", 5), "名字…");
        assert_eq!(fit("abc", 1), "…");
        assert_eq!(fit("abc", 0), "");
        assert_eq!(clamp_width("名字", 3), "名");
        assert_eq!(display_width("a名"), 3);
    }

    #[test]
    fn wrap_handles_newlines_words_and_wide_chars() {
        assert_eq!(wrap_text("hello world", 7), vec!["hello", "world"]);
        assert_eq!(wrap_text("a\n\nb", 5), vec!["a", "", "b"]);
        assert_eq!(wrap_text("名字名字", 4), vec!["名字", "名字"]);
        assert_eq!(wrap_text("abcdef", 3), vec!["abc", "def"]);
        assert_eq!(wrap_text("", 3), vec![""]);
    }

    #[test]
    fn wrap_prefers_word_boundaries_and_keeps_indent() {
        assert_eq!(wrap_text("one two three", 7), vec!["one two", "three"]);
        assert_eq!(
            wrap_text("  alpha beta gamma", 12),
            vec!["  alpha beta", "  gamma"]
        );
        // Long words still break by character when they cannot fit.
        assert_eq!(
            wrap_text("short abcdefghij", 8),
            vec!["short", "abcdefgh", "ij"]
        );
    }

    #[test]
    fn formatting_helpers() {
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(1_234_567), "1,234,567");
        assert_eq!(format_duration_ms(42), "42 ms");
        assert_eq!(format_duration_ms(1500), "1.50 s");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2048), "2.0 KB");
    }

    #[test]
    fn cell_inline_escapes_controls() {
        assert_eq!(cell_inline(&Cell::null()), "NULL");
        assert_eq!(cell_inline(&Cell::text("a\nb\tc")), "a↵b c");
        assert_eq!(cell_inline(&Cell::text("x\u{0}y")), "x·y");
    }
}
