//! Editing primitives: a single-line `Input` used by forms/filters and a
//! multi-line SQL `TextEditor` with undo/redo, selection and Unicode-aware
//! cursor placement.

use std::time::{Duration, Instant};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use unicode_width::UnicodeWidthChar;
use zeroize::Zeroize;

// ---------------------------------------------------------------------------
// Single-line input
// ---------------------------------------------------------------------------

/// Maximum size of any single-line input value (names, filters, prompts).
pub const MAX_INPUT_BYTES: usize = 8192;

#[derive(Clone)]
pub struct Input {
    pub value: String,
    pub cursor: usize, // char index
    pub masked: bool,
    /// Maximum byte length enforced by `insert_str`.
    pub max_bytes: usize,
}

impl Input {
    pub fn new(masked: bool) -> Self {
        Self {
            value: String::new(),
            cursor: 0,
            masked,
            max_bytes: MAX_INPUT_BYTES,
        }
    }

    pub fn with_value(value: impl Into<String>, masked: bool) -> Self {
        let value = value.into();
        let cursor = value.chars().count();
        Self {
            value,
            cursor,
            masked,
            max_bytes: MAX_INPUT_BYTES,
        }
    }

    /// Override the insertion cap (used by the inline cell editor, which allows
    /// larger values than single-line connection/form inputs).
    pub fn with_limit(mut self, max_bytes: usize) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    pub fn set(&mut self, value: impl Into<String>) {
        self.clear();
        self.value = value.into();
        self.cursor = self.value.chars().count();
    }

    pub fn clear(&mut self) {
        self.value.zeroize();
        self.value.clear();
        self.cursor = 0;
    }

    pub fn is_empty(&self) -> bool {
        self.value.is_empty()
    }

    pub fn char_len(&self) -> usize {
        self.value.chars().count()
    }

    fn byte_of(&self, char_idx: usize) -> usize {
        self.value
            .char_indices()
            .nth(char_idx)
            .map(|(b, _)| b)
            .unwrap_or(self.value.len())
    }

    /// Insert text, flattening newlines/tabs to spaces and dropping other
    /// control characters. Single-line inputs are capped (8 KiB by default) so
    /// an accidental huge paste cannot grow a name/filter/prompt without bound.
    /// Returns the number of inserted chars.
    pub fn insert_str(&mut self, text: &str) -> usize {
        let allowed = self.max_bytes.saturating_sub(self.value.len());
        let mut cleaned = String::new();
        for ch in text.chars() {
            let ch = match ch {
                '\n' | '\r' | '\t' => ' ',
                c if c.is_control() => continue,
                c => c,
            };
            if cleaned.len() + ch.len_utf8() > allowed {
                break;
            }
            cleaned.push(ch);
        }
        if cleaned.is_empty() {
            return 0;
        }
        let byte = self.byte_of(self.cursor);
        let added = cleaned.chars().count();
        self.value.insert_str(byte, &cleaned);
        self.cursor += added;
        added
    }

    pub fn backspace(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        let end = self.byte_of(self.cursor);
        let start = self.byte_of(self.cursor - 1);
        self.value.replace_range(start..end, "");
        self.cursor -= 1;
        true
    }

    pub fn delete(&mut self) -> bool {
        if self.cursor >= self.char_len() {
            return false;
        }
        let start = self.byte_of(self.cursor);
        let end = self.byte_of(self.cursor + 1);
        self.value.replace_range(start..end, "");
        true
    }

    pub fn left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn right(&mut self) {
        if self.cursor < self.char_len() {
            self.cursor += 1;
        }
    }

    pub fn home(&mut self) {
        self.cursor = 0;
    }

    pub fn end(&mut self) {
        self.cursor = self.char_len();
    }

    pub fn kill_to_start(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        let end = self.byte_of(self.cursor);
        self.value.replace_range(0..end, "");
        self.cursor = 0;
        true
    }

    pub fn kill_to_end(&mut self) -> bool {
        let len = self.char_len();
        if self.cursor >= len {
            return false;
        }
        let start = self.byte_of(self.cursor);
        self.value.replace_range(start..self.value.len(), "");
        true
    }

    pub fn delete_word_back(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        let chars: Vec<char> = self.value.chars().collect();
        let mut i = self.cursor;
        while i > 0 && chars[i - 1].is_whitespace() {
            i -= 1;
        }
        while i > 0 && !chars[i - 1].is_whitespace() {
            i -= 1;
        }
        let start = self.byte_of(i);
        let end = self.byte_of(self.cursor);
        self.value.replace_range(start..end, "");
        self.cursor = i;
        true
    }

    /// Apply text-editing keys. Returns `true` if the key was consumed; Enter,
    /// Esc, Tab, arrows (outside text) and function keys return `false`.
    pub fn handle_edit_key(&mut self, key: &KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Char(c) => {
                if ctrl && !alt {
                    // Ctrl+Alt+<char> is commonly AltGr on international
                    // keyboards, so only Ctrl without Alt is a shortcut here.
                    match c.to_ascii_lowercase() {
                        'a' => self.home(),
                        'e' => self.end(),
                        'u' => {
                            self.kill_to_start();
                        }
                        'k' => {
                            self.kill_to_end();
                        }
                        'w' => {
                            self.delete_word_back();
                        }
                        _ => return false,
                    }
                    true
                } else if !c.is_control() {
                    // Plain text, plus AltGr (Ctrl+Alt+char) and Option/Alt
                    // composed characters from international layouts.
                    if c == '\n' || c == '\r' || c == '\t' {
                        self.insert_str(" ");
                    } else {
                        self.insert_str(&c.to_string());
                    }
                    true
                } else {
                    false
                }
            }
            KeyCode::Backspace => {
                self.backspace();
                true
            }
            KeyCode::Delete => {
                self.delete();
                true
            }
            KeyCode::Left => {
                if ctrl || alt {
                    self.home();
                } else {
                    self.left();
                }
                true
            }
            KeyCode::Right => {
                if ctrl || alt {
                    self.end();
                } else {
                    self.right();
                }
                true
            }
            KeyCode::Home => {
                self.home();
                true
            }
            KeyCode::End => {
                self.end();
                true
            }
            _ => false,
        }
    }

    /// Text to display, masked with bullets when `masked`.
    pub fn display_text(&self) -> String {
        if self.masked {
            "•".repeat(self.char_len())
        } else {
            self.value.clone()
        }
    }

    /// Cursor column measured in terminal cells over `display_text()`.
    pub fn display_cursor_width(&self) -> usize {
        if self.masked {
            self.cursor
        } else {
            self.value.chars().take(self.cursor).map(char_width).sum()
        }
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        self.value.zeroize();
    }
}

pub fn char_width(c: char) -> usize {
    UnicodeWidthChar::width(c).unwrap_or(0)
}

pub fn str_width(s: &str) -> usize {
    s.chars().map(char_width).sum()
}

// ---------------------------------------------------------------------------
// Text editor
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pos {
    pub row: usize,
    pub col: usize, // char index in line
}

#[derive(Clone)]
struct Snapshot {
    lines: Vec<String>,
    row: usize,
    col: usize,
    anchor: Option<Pos>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EditGroup {
    Insert,
    Backspace,
    Delete,
    Other,
}

const UNDO_LIMIT: usize = 256;
const COALESCE_MS: u64 = 800;

pub struct TextEditor {
    pub lines: Vec<String>,
    pub row: usize,
    pub col: usize,
    pub scroll_row: usize,
    pub scroll_col: usize, // visual cells
    /// Selection anchor. The active end is always `(row, col)`.
    pub anchor: Option<Pos>,
    undo_stack: Vec<Snapshot>,
    redo_stack: Vec<Snapshot>,
    last_edit: Option<(Instant, EditGroup)>,
    preferred_col: Option<usize>,
    pub page_rows: usize,
    /// True after a mouse-wheel scroll: keep the viewport where the user put
    /// it until the next cursor movement or edit snaps back to the cursor.
    free_scroll: bool,
}

impl Default for TextEditor {
    fn default() -> Self {
        Self::new()
    }
}

impl TextEditor {
    pub fn new() -> Self {
        Self {
            lines: vec![String::new()],
            row: 0,
            col: 0,
            scroll_row: 0,
            scroll_col: 0,
            anchor: None,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            last_edit: None,
            preferred_col: None,
            page_rows: 10,
            free_scroll: false,
        }
    }

    pub fn text(&self) -> String {
        self.lines.join("\n")
    }

    pub fn is_empty(&self) -> bool {
        self.lines.len() == 1 && self.lines[0].is_empty()
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            lines: self.lines.clone(),
            row: self.row,
            col: self.col,
            anchor: self.anchor,
        }
    }

    fn restore(&mut self, snap: Snapshot) {
        self.lines = snap.lines;
        self.row = snap.row.min(self.lines.len().saturating_sub(1));
        self.col = snap.col.min(self.line_len(self.row));
        self.anchor = snap.anchor;
        self.preferred_col = None;
        self.last_edit = None;
    }

    fn checkpoint(&mut self, group: EditGroup) {
        let now = Instant::now();
        let coalesce = matches!(self.last_edit, Some((t, g)) if g == group && now.duration_since(t) < Duration::from_millis(COALESCE_MS));
        if !coalesce {
            self.undo_stack.push(self.snapshot());
            if self.undo_stack.len() > UNDO_LIMIT {
                self.undo_stack.remove(0);
            }
        }
        self.redo_stack.clear();
        self.last_edit = Some((now, group));
    }

    /// Record an undo boundary that never coalesces with adjacent edits. Used
    /// for whole-buffer replacements (snippet load, AI insert, clear, paste).
    fn checkpoint_always(&mut self) {
        self.undo_stack.push(self.snapshot());
        if self.undo_stack.len() > UNDO_LIMIT {
            self.undo_stack.remove(0);
        }
        self.redo_stack.clear();
        self.last_edit = None;
    }

    fn break_coalesce(&mut self) {
        self.last_edit = None;
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    pub fn undo(&mut self) -> bool {
        let Some(prev) = self.undo_stack.pop() else {
            return false;
        };
        let current = self.snapshot();
        self.redo_stack.push(current);
        self.restore(prev);
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(next) = self.redo_stack.pop() else {
            return false;
        };
        let current = self.snapshot();
        self.undo_stack.push(current);
        self.restore(next);
        true
    }

    pub fn line_len(&self, row: usize) -> usize {
        self.lines.get(row).map(|l| l.chars().count()).unwrap_or(0)
    }

    pub fn cursor_pos(&self) -> Pos {
        Pos {
            row: self.row,
            col: self.col,
        }
    }

    /// Ordered selection bounds, or `None` when the selection is empty.
    pub fn selection_bounds(&self) -> Option<(Pos, Pos)> {
        let anchor = self.anchor?;
        let cursor = self.cursor_pos();
        if anchor == cursor {
            return None;
        }
        let (a, b) =
            if anchor.row < cursor.row || (anchor.row == cursor.row && anchor.col <= cursor.col) {
                (anchor, cursor)
            } else {
                (cursor, anchor)
            };
        Some((a, b))
    }

    pub fn selection_text(&self) -> Option<String> {
        let (start, end) = self.selection_bounds()?;
        Some(self.slice(start, end))
    }

    fn slice(&self, start: Pos, end: Pos) -> String {
        if start == end {
            return String::new();
        }
        if start.row == end.row {
            let chars: Vec<char> = self.lines[start.row].chars().collect();
            return chars[start.col.min(chars.len())..end.col.min(chars.len())]
                .iter()
                .collect();
        }
        let mut out = String::new();
        let first: Vec<char> = self.lines[start.row].chars().collect();
        out.extend(&first[start.col.min(first.len())..]);
        for line in self.lines.iter().take(end.row).skip(start.row + 1) {
            out.push('\n');
            out.push_str(line);
        }
        out.push('\n');
        let last: Vec<char> = self.lines[end.row].chars().collect();
        out.extend(&last[..end.col.min(last.len())]);
        out
    }

    fn byte_of(line: &str, char_idx: usize) -> usize {
        line.char_indices()
            .nth(char_idx)
            .map(|(b, _)| b)
            .unwrap_or(line.len())
    }

    fn normalize_newlines(text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut chars = text.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\r' {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            } else {
                out.push(c);
            }
        }
        out
    }

    /// Replace the entire buffer, keeping the old content in the undo stack.
    pub fn replace_all(&mut self, text: &str) {
        self.checkpoint_always();
        let normalized = Self::normalize_newlines(text);
        self.lines = normalized.split('\n').map(|s| s.to_string()).collect();
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        self.row = 0;
        self.col = 0;
        self.anchor = None;
        self.preferred_col = None;
        self.scroll_row = 0;
        self.scroll_col = 0;
        self.free_scroll = false;
    }

    pub fn clear(&mut self) {
        if self.is_empty() {
            return;
        }
        self.replace_all("");
    }

    fn delete_selection_raw(&mut self) -> bool {
        let Some((start, end)) = self.selection_bounds() else {
            self.anchor = None;
            return false;
        };
        let start_line = &self.lines[start.row];
        let end_line = &self.lines[end.row];
        let start_byte = Self::byte_of(start_line, start.col);
        let end_byte = Self::byte_of(end_line, end.col);
        let new_line = format!("{}{}", &start_line[..start_byte], &end_line[end_byte..]);
        if start.row == end.row {
            self.lines[start.row] = new_line;
        } else {
            self.lines[start.row] = new_line;
            self.lines.drain(start.row + 1..=end.row);
        }
        self.row = start.row;
        self.col = start.col;
        self.anchor = None;
        true
    }

    pub fn delete_selection(&mut self) -> bool {
        if self.selection_bounds().is_none() {
            self.anchor = None;
            return false;
        }
        self.checkpoint(EditGroup::Other);
        self.delete_selection_raw()
    }

    fn insert_text_raw(&mut self, text: &str) -> bool {
        // Caller has already checkpointed.
        if text.is_empty() {
            return false;
        }
        self.delete_selection_raw();
        let parts: Vec<&str> = text.split('\n').collect();
        let line = &self.lines[self.row];
        let byte = Self::byte_of(line, self.col);
        let left = &line[..byte];
        let right = &line[byte..];
        if parts.len() == 1 {
            let mut new_line = String::with_capacity(line.len() + text.len());
            new_line.push_str(left);
            new_line.push_str(text);
            new_line.push_str(right);
            self.col += text.chars().count();
            self.lines[self.row] = new_line;
        } else {
            let mut replacement = Vec::with_capacity(parts.len());
            replacement.push(format!("{}{}", left, parts[0]));
            for mid in &parts[1..parts.len() - 1] {
                replacement.push((*mid).to_string());
            }
            let last = parts[parts.len() - 1];
            replacement.push(format!("{}{}", last, right));
            let new_row = self.row + parts.len() - 1;
            let new_col = last.chars().count();
            self.lines.splice(self.row..=self.row, replacement);
            self.row = new_row;
            self.col = new_col;
        }
        self.anchor = None;
        self.preferred_col = None;
        true
    }

    fn insert_typed(&mut self, text: &str, group: EditGroup) {
        if text.is_empty() {
            return;
        }
        self.checkpoint(group);
        self.insert_text_raw(text);
    }

    /// Insert text (from paste, AI, etc.) as one undo step.
    pub fn insert_str(&mut self, text: &str) {
        self.free_scroll = false;
        let normalized = Self::normalize_newlines(text);
        self.insert_typed(&normalized, EditGroup::Other);
    }

    pub fn insert_paste(&mut self, text: &str) {
        self.insert_str(text);
    }

    fn leading_indent(&self) -> String {
        self.lines[self.row]
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect()
    }

    pub fn insert_newline(&mut self) {
        self.checkpoint(EditGroup::Other);
        let indent = self.leading_indent();
        if indent.is_empty() {
            self.insert_text_raw("\n");
        } else {
            let text = format!("\n{indent}");
            self.insert_text_raw(&text);
        }
    }

    pub fn insert_tab(&mut self) {
        if self.selection_bounds().is_some() {
            self.checkpoint(EditGroup::Other);
            self.delete_selection_raw();
        }
        self.insert_typed("  ", EditGroup::Other);
    }

    pub fn dedent_line(&mut self) {
        let line = &self.lines[self.row];
        let mut chars: Vec<char> = line.chars().collect();
        let remove = if chars.first() == Some(&'\t') {
            1
        } else {
            chars.iter().take(2).take_while(|c| **c == ' ').count()
        };
        if remove == 0 {
            return;
        }
        self.checkpoint(EditGroup::Other);
        chars.drain(0..remove);
        self.lines[self.row] = chars.into_iter().collect();
        self.col = self.col.saturating_sub(remove);
        self.anchor = None;
        self.break_coalesce();
    }

    pub fn backspace(&mut self) {
        if self.selection_bounds().is_some() {
            self.checkpoint(EditGroup::Other);
            self.delete_selection_raw();
            return;
        }
        if self.col > 0 {
            self.checkpoint(EditGroup::Backspace);
            let line = &self.lines[self.row];
            let end = Self::byte_of(line, self.col);
            let start = Self::byte_of(line, self.col - 1);
            self.lines[self.row].replace_range(start..end, "");
            self.col -= 1;
            self.preferred_col = None;
        } else if self.row > 0 {
            self.checkpoint(EditGroup::Other);
            let prev_len = self.line_len(self.row - 1);
            let current = self.lines.remove(self.row);
            self.lines[self.row - 1].push_str(&current);
            self.row -= 1;
            self.col = prev_len;
            self.preferred_col = None;
            self.anchor = None;
        } else {
            self.break_coalesce();
        }
    }

    pub fn delete(&mut self) {
        if self.selection_bounds().is_some() {
            self.checkpoint(EditGroup::Other);
            self.delete_selection_raw();
            return;
        }
        let len = self.line_len(self.row);
        if self.col < len {
            self.checkpoint(EditGroup::Delete);
            let line = &self.lines[self.row];
            let start = Self::byte_of(line, self.col);
            let end = Self::byte_of(line, self.col + 1);
            self.lines[self.row].replace_range(start..end, "");
            self.preferred_col = None;
        } else if self.row + 1 < self.lines.len() {
            self.checkpoint(EditGroup::Other);
            let next = self.lines.remove(self.row + 1);
            self.lines[self.row].push_str(&next);
            self.anchor = None;
            self.preferred_col = None;
        } else {
            self.break_coalesce();
        }
    }

    pub fn delete_word_back(&mut self) {
        if self.selection_bounds().is_some() {
            self.checkpoint(EditGroup::Other);
            self.delete_selection_raw();
            return;
        }
        if self.col == 0 {
            self.backspace();
            return;
        }
        let chars: Vec<char> = self.lines[self.row].chars().collect();
        let mut i = self.col;
        while i > 0 && chars[i - 1].is_whitespace() {
            i -= 1;
        }
        while i > 0 && !chars[i - 1].is_whitespace() {
            i -= 1;
        }
        self.checkpoint(EditGroup::Other);
        let line = &self.lines[self.row];
        let start = Self::byte_of(line, i);
        let end = Self::byte_of(line, self.col);
        self.lines[self.row].replace_range(start..end, "");
        self.col = i;
        self.anchor = None;
    }

    pub fn kill_to_line_start(&mut self) {
        if self.selection_bounds().is_some() {
            self.checkpoint(EditGroup::Other);
            self.delete_selection_raw();
            return;
        }
        if self.col == 0 {
            return;
        }
        self.checkpoint(EditGroup::Other);
        let line = &self.lines[self.row];
        let end = Self::byte_of(line, self.col);
        self.lines[self.row].replace_range(0..end, "");
        self.col = 0;
    }

    pub fn kill_to_line_end(&mut self) {
        if self.selection_bounds().is_some() {
            self.checkpoint(EditGroup::Other);
            self.delete_selection_raw();
            return;
        }
        let len = self.line_len(self.row);
        if self.col < len {
            self.checkpoint(EditGroup::Other);
            let line = &self.lines[self.row];
            let start = Self::byte_of(line, self.col);
            let line_bytes = line.len();
            self.lines[self.row].replace_range(start..line_bytes, "");
        } else if self.row + 1 < self.lines.len() {
            self.checkpoint(EditGroup::Other);
            let next = self.lines.remove(self.row + 1);
            self.lines[self.row].push_str(&next);
        }
    }

    fn apply_move(&mut self, new_row: usize, new_col: usize, extend: bool) {
        let old = self.cursor_pos();
        if extend {
            if self.anchor.is_none() {
                self.anchor = Some(old);
            }
        } else {
            self.anchor = None;
        }
        self.row = new_row.min(self.lines.len().saturating_sub(1));
        self.col = new_col.min(self.line_len(self.row));
    }

    pub fn move_left(&mut self, extend: bool) {
        self.preferred_col = None;
        self.break_coalesce();
        if extend && self.anchor.is_none() {
            self.anchor = Some(self.cursor_pos());
        } else if !extend {
            self.anchor = None;
        }
        if self.col > 0 {
            self.col -= 1;
        } else if self.row > 0 {
            self.row -= 1;
            self.col = self.line_len(self.row);
        }
    }

    pub fn move_right(&mut self, extend: bool) {
        self.preferred_col = None;
        self.break_coalesce();
        if extend && self.anchor.is_none() {
            self.anchor = Some(self.cursor_pos());
        } else if !extend {
            self.anchor = None;
        }
        if self.col < self.line_len(self.row) {
            self.col += 1;
        } else if self.row + 1 < self.lines.len() {
            self.row += 1;
            self.col = 0;
        }
    }

    pub fn move_vertical(&mut self, delta: isize, extend: bool) {
        self.break_coalesce();
        if extend && self.anchor.is_none() {
            self.anchor = Some(self.cursor_pos());
        } else if !extend {
            self.anchor = None;
        }
        let target_col = self.preferred_col.unwrap_or(self.col);
        let last_row = self.lines.len().saturating_sub(1);
        let new_row = if delta < 0 {
            self.row.saturating_sub(delta.unsigned_abs())
        } else {
            (self.row + delta as usize).min(last_row)
        };
        let new_col = target_col.min(self.line_len(new_row));
        self.row = new_row;
        self.col = new_col;
        self.preferred_col = Some(target_col);
    }

    pub fn move_word_left(&mut self, extend: bool) {
        self.preferred_col = None;
        self.break_coalesce();
        if extend && self.anchor.is_none() {
            self.anchor = Some(self.cursor_pos());
        } else if !extend {
            self.anchor = None;
        }
        if self.col == 0 {
            if self.row > 0 {
                self.row -= 1;
                self.col = self.line_len(self.row);
            }
            return;
        }
        let chars: Vec<char> = self.lines[self.row].chars().collect();
        let mut i = self.col;
        while i > 0 && chars[i - 1].is_whitespace() {
            i -= 1;
        }
        while i > 0 && !chars[i - 1].is_whitespace() {
            i -= 1;
        }
        self.col = i;
    }

    pub fn move_word_right(&mut self, extend: bool) {
        self.preferred_col = None;
        self.break_coalesce();
        if extend && self.anchor.is_none() {
            self.anchor = Some(self.cursor_pos());
        } else if !extend {
            self.anchor = None;
        }
        let chars: Vec<char> = self.lines[self.row].chars().collect();
        let len = chars.len();
        if self.col >= len {
            if self.row + 1 < self.lines.len() {
                self.row += 1;
                self.col = 0;
            }
            return;
        }
        let mut i = self.col;
        while i < len && !chars[i].is_whitespace() {
            i += 1;
        }
        while i < len && chars[i].is_whitespace() {
            i += 1;
        }
        self.col = i;
    }

    pub fn move_home(&mut self, extend: bool) {
        self.preferred_col = None;
        self.break_coalesce();
        let target = if self.col == 0 {
            0
        } else {
            let line = &self.lines[self.row];
            let first_non_ws = line.chars().take_while(|c| *c == ' ' || *c == '\t').count();
            if self.col == first_non_ws {
                0
            } else {
                first_non_ws
            }
        };
        self.apply_move(self.row, target, extend);
        self.preferred_col = None;
    }

    pub fn move_end(&mut self, extend: bool) {
        self.preferred_col = None;
        self.break_coalesce();
        let target = self.line_len(self.row);
        self.apply_move(self.row, target, extend);
        self.preferred_col = None;
    }

    pub fn move_doc_start(&mut self, extend: bool) {
        self.preferred_col = None;
        self.break_coalesce();
        self.apply_move(0, 0, extend);
    }

    pub fn move_doc_end(&mut self, extend: bool) {
        self.preferred_col = None;
        self.break_coalesce();
        let last = self.lines.len().saturating_sub(1);
        let col = self.line_len(last);
        self.apply_move(last, col, extend);
    }

    pub fn page_up(&mut self, extend: bool) {
        let n = self.page_rows.max(1);
        self.move_vertical(-(n as isize), extend);
    }

    pub fn page_down(&mut self, extend: bool) {
        let n = self.page_rows.max(1);
        self.move_vertical(n as isize, extend);
    }

    /// Visual width from the start of the line to the cursor.
    pub fn cursor_visual_col(&self) -> usize {
        self.lines[self.row]
            .chars()
            .take(self.col)
            .map(char_width)
            .sum()
    }

    /// Convert a visual column inside a line to a character column.
    pub fn char_col_at_visual(&self, row: usize, target_cells: usize) -> usize {
        let Some(line) = self.lines.get(row) else {
            return 0;
        };
        let mut x = 0usize;
        for (idx, ch) in line.chars().enumerate() {
            let w = char_width(ch);
            if x + w > target_cells {
                return idx;
            }
            x += w;
        }
        line.chars().count()
    }

    /// Keep the cursor inside the viewport. Returns the effective horizontal
    /// scroll (in cells) that should be used for rendering.
    pub fn ensure_visible(&mut self, visible_rows: usize, text_width: usize) {
        let visible_rows = visible_rows.max(1);
        let last_row = self.lines.len().saturating_sub(1);
        self.row = self.row.min(last_row);
        self.col = self.col.min(self.line_len(self.row));
        let max_scroll_row = self.lines.len().saturating_sub(visible_rows);
        if self.free_scroll {
            // The user scrolled with the mouse wheel: keep the viewport where
            // they put it (clamped) until a key press or click moves the cursor.
            self.scroll_row = self.scroll_row.min(max_scroll_row);
            return;
        }
        if self.row < self.scroll_row {
            self.scroll_row = self.row;
        } else if self.row >= self.scroll_row + visible_rows {
            self.scroll_row = self.row + 1 - visible_rows;
        }
        self.scroll_row = self.scroll_row.min(max_scroll_row);

        if text_width > 0 {
            let cx = self.cursor_visual_col();
            let cursor_w = self.lines[self.row]
                .chars()
                .nth(self.col)
                .map(char_width)
                .unwrap_or(1)
                .max(1);
            if cx < self.scroll_col {
                self.scroll_col = cx;
            } else if cx + cursor_w > self.scroll_col + text_width {
                self.scroll_col = (cx + cursor_w).saturating_sub(text_width);
            }
        }
    }

    /// Mouse click/drag: place the cursor at a visual position. Line numbers
    /// are handled by the caller; `text_col` is relative to the text viewport.
    pub fn set_cursor_from_mouse(&mut self, row: usize, visual_col: usize, extend: bool) {
        self.free_scroll = false;
        let row = row.min(self.lines.len().saturating_sub(1));
        let target = self.scroll_col + visual_col;
        let col = self.char_col_at_visual(row, target);
        self.apply_move(row, col, extend);
        self.preferred_col = None;
        self.break_coalesce();
        // Snap horizontal scroll so the cursor stays visible after the click.
        if target < self.scroll_col {
            self.scroll_col = target;
        }
    }

    pub fn begin_mouse_selection(&mut self, row: usize, visual_col: usize) {
        self.free_scroll = false;
        let row = row.min(self.lines.len().saturating_sub(1));
        let target = self.scroll_col + visual_col;
        let col = self.char_col_at_visual(row, target);
        self.row = row;
        self.col = col;
        self.anchor = Some(Pos { row, col });
        self.preferred_col = None;
        self.break_coalesce();
    }

    /// Scroll the text view by `delta_rows` without moving the cursor (mouse
    /// wheel over the editor). The next key press or click snaps back.
    pub fn scroll_view(&mut self, delta_rows: i64, visible_rows: usize) {
        let visible_rows = visible_rows.max(1);
        let max_scroll = self.lines.len().saturating_sub(visible_rows) as i64;
        let next = (self.scroll_row as i64 + delta_rows).clamp(0, max_scroll.max(0));
        self.scroll_row = next as usize;
        self.free_scroll = true;
    }

    /// Leave free (wheel) scrolling so the next draw brings the cursor back
    /// into view.
    pub fn snap_to_cursor(&mut self) {
        self.free_scroll = false;
    }

    /// Double-click: select the word (or single punctuation character) at a
    /// visual mouse position. Clicking just after a word selects that word.
    pub fn select_word_at(&mut self, row: usize, visual_col: usize) {
        self.free_scroll = false;
        let row = row.min(self.lines.len().saturating_sub(1));
        let target = self.scroll_col + visual_col;
        let col = self.char_col_at_visual(row, target);
        let chars: Vec<char> = self.lines[row].chars().collect();
        let is_word = |c: char| c.is_alphanumeric() || c == '_';
        let (start, end) = if col < chars.len() && is_word(chars[col]) {
            let mut start = col;
            while start > 0 && is_word(chars[start - 1]) {
                start -= 1;
            }
            let mut end = col;
            while end < chars.len() && is_word(chars[end]) {
                end += 1;
            }
            (start, end)
        } else if col > 0
            && col <= chars.len()
            && is_word(chars[col - 1])
            && (col == chars.len() || chars[col].is_whitespace())
        {
            // Clicked in whitespace (or just past the end of the line) right
            // after a word: select that word instead of the space.
            let mut start = col - 1;
            while start > 0 && is_word(chars[start - 1]) {
                start -= 1;
            }
            (start, col)
        } else if col < chars.len() {
            (col, col + 1)
        } else {
            (col, col)
        };
        self.row = row;
        self.col = end;
        self.anchor = (start < end).then_some(Pos { row, col: start });
        self.preferred_col = None;
        self.break_coalesce();
    }

    /// Triple-click: select the whole clicked line (excluding the newline).
    pub fn select_line_at(&mut self, row: usize) {
        self.free_scroll = false;
        let row = row.min(self.lines.len().saturating_sub(1));
        let len = self.line_len(row);
        self.row = row;
        self.col = len;
        self.anchor = (len > 0).then_some(Pos { row, col: 0 });
        self.preferred_col = None;
        self.break_coalesce();
    }

    /// Apply an editing/navigation key. Returns `true` when consumed.
    pub fn handle_key(&mut self, key: &KeyEvent) -> bool {
        // Any keyboard interaction returns the viewport to the cursor.
        self.free_scroll = false;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        match key.code {
            KeyCode::Enter => {
                self.insert_newline();
                true
            }
            KeyCode::Tab => {
                self.insert_tab();
                true
            }
            KeyCode::BackTab => {
                self.dedent_line();
                true
            }
            KeyCode::Backspace => {
                if ctrl {
                    self.delete_word_back();
                } else {
                    self.backspace();
                }
                true
            }
            KeyCode::Delete => {
                if ctrl {
                    self.kill_to_line_end();
                } else {
                    self.delete();
                }
                true
            }
            KeyCode::Left => {
                if ctrl || alt {
                    self.move_word_left(shift);
                } else {
                    self.move_left(shift);
                }
                true
            }
            KeyCode::Right => {
                if ctrl || alt {
                    self.move_word_right(shift);
                } else {
                    self.move_right(shift);
                }
                true
            }
            KeyCode::Up => {
                if ctrl {
                    self.scroll_row = self.scroll_row.saturating_sub(1);
                } else {
                    self.move_vertical(-1, shift);
                }
                true
            }
            KeyCode::Down => {
                if ctrl {
                    self.scroll_row += 1;
                } else {
                    self.move_vertical(1, shift);
                }
                true
            }
            KeyCode::Home => {
                if ctrl {
                    self.move_doc_start(shift);
                } else {
                    self.move_home(shift);
                }
                true
            }
            KeyCode::End => {
                if ctrl {
                    self.move_doc_end(shift);
                } else {
                    self.move_end(shift);
                }
                true
            }
            KeyCode::PageUp => {
                self.page_up(shift);
                true
            }
            KeyCode::PageDown => {
                self.page_down(shift);
                true
            }
            KeyCode::Char(c) => {
                if ctrl && !alt {
                    match c.to_ascii_lowercase() {
                        'a' => {
                            self.preferred_col = None;
                            self.break_coalesce();
                            let row = self.row;
                            self.apply_move(row, 0, false);
                            true
                        }
                        'e' => {
                            self.move_end(false);
                            true
                        }
                        'u' => {
                            self.kill_to_line_start();
                            true
                        }
                        'k' => {
                            self.kill_to_line_end();
                            true
                        }
                        'w' => {
                            self.delete_word_back();
                            true
                        }
                        'z' if !shift => {
                            self.undo();
                            true
                        }
                        'y' => {
                            self.redo();
                            true
                        }
                        _ => false,
                    }
                } else if !c.is_control() {
                    // Plain text plus AltGr / Option-composed characters.
                    if c != '\n' && c != '\r' && c != '\t' {
                        self.insert_typed(&c.to_string(), EditGroup::Insert);
                    }
                    true
                } else {
                    false
                }
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::KeyEventState;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent {
            code,
            modifiers,
            kind: ratatui::crossterm::event::KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    fn type_str(ed: &mut TextEditor, s: &str) {
        for ch in s.chars() {
            if ch == '\n' {
                ed.handle_key(&key(KeyCode::Enter, KeyModifiers::NONE));
            } else {
                ed.handle_key(&key(KeyCode::Char(ch), KeyModifiers::NONE));
            }
        }
    }

    #[test]
    fn typing_and_undo_coalesces_groups() {
        let mut ed = TextEditor::new();
        type_str(&mut ed, "select 1");
        assert_eq!(ed.text(), "select 1");
        assert_eq!((ed.row, ed.col), (0, 8));
        // Moving breaks coalescing, so undo removes the last run only.
        ed.handle_key(&key(KeyCode::Left, KeyModifiers::NONE));
        type_str(&mut ed, "2");
        assert_eq!(ed.text(), "select 21");
        assert!(ed.undo());
        assert_eq!(ed.text(), "select 1");
        assert!(ed.undo());
        assert_eq!(ed.text(), "");
        assert!(!ed.undo());
        assert!(ed.redo());
        assert_eq!(ed.text(), "select 1");
    }

    #[test]
    fn multiline_insert_and_selection() {
        let mut ed = TextEditor::new();
        ed.insert_str("SELECT *\nFROM users;\n");
        assert_eq!(ed.lines.len(), 3);
        assert_eq!((ed.row, ed.col), (2, 0));
        ed.move_doc_start(false);
        ed.move_right(true);
        ed.move_right(true);
        ed.move_right(true);
        ed.move_right(true);
        ed.move_right(true);
        ed.move_right(true);
        assert_eq!(ed.selection_text().unwrap(), "SELECT");
        ed.insert_str("UPDATE");
        assert_eq!(ed.lines[0], "UPDATE *");
        assert!(ed.selection_bounds().is_none());
        assert!(ed.undo());
        assert_eq!(ed.lines[0], "SELECT *");
    }

    #[test]
    fn enter_autoindents_and_backspace_joins_lines() {
        let mut ed = TextEditor::new();
        ed.insert_str("  SELECT 1");
        ed.move_end(false);
        ed.handle_key(&key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(ed.lines, vec!["  SELECT 1", "  "]);
        type_str(&mut ed, "FROM t");
        assert_eq!(ed.lines[1], "  FROM t");
        ed.handle_key(&key(KeyCode::Backspace, KeyModifiers::NONE)); // delete 't'
        ed.move_home(false); // first Home goes to first non-whitespace (col 2)
        assert_eq!(ed.col, 2);
        ed.move_home(false); // second Home goes to column 0
        assert_eq!(ed.col, 0);
        ed.handle_key(&key(KeyCode::Backspace, KeyModifiers::NONE)); // join lines
        assert_eq!(ed.lines, vec!["  SELECT 1  FROM "]);
        ed.handle_key(&key(KeyCode::BackTab, KeyModifiers::NONE));
        assert_eq!(ed.lines, vec!["SELECT 1  FROM "]);
    }

    #[test]
    fn unicode_editor_column_mapping() {
        let mut ed = TextEditor::new();
        ed.insert_str("名字 = '张'");
        assert_eq!(ed.col, 8);
        // "名" 2 + "字" 2 + space 1 + "=" 1 + space 1 + "'" 1 + "张" 2 + "'" 1
        assert_eq!(ed.cursor_visual_col(), 11);
        assert_eq!(ed.char_col_at_visual(0, 0), 0);
        assert_eq!(ed.char_col_at_visual(0, 2), 1);
        assert_eq!(ed.char_col_at_visual(0, 4), 2);
        assert_eq!(ed.char_col_at_visual(0, 7), 5);
        ed.move_left(false);
        ed.backspace();
        assert_eq!(ed.text(), "名字 = ''");
    }

    #[test]
    fn word_navigation_and_deletion() {
        let mut ed = TextEditor::new();
        ed.insert_str("select id, name from users");
        ed.move_word_left(false);
        assert_eq!(ed.col, 21);
        ed.move_word_left(false);
        assert_eq!(ed.col, 16);
        ed.delete_word_back();
        // deletes "name " leaving "select id, from users"
        assert_eq!(ed.lines[0], "select id, from users");
        ed.move_end(false);
        ed.kill_to_line_start();
        assert_eq!(ed.lines[0], "");
    }

    #[test]
    fn ensure_visible_scrolls_both_axes() {
        let mut ed = TextEditor::new();
        ed.insert_str("1\n2\n3\n4\n5\n6\n7\n8\n9\n10");
        ed.move_doc_end(false);
        ed.ensure_visible(4, 20);
        assert_eq!(ed.scroll_row, 6);
        ed.move_doc_start(false);
        ed.ensure_visible(4, 20);
        assert_eq!(ed.scroll_row, 0);

        let mut ed = TextEditor::new();
        ed.insert_str(&"x".repeat(50));
        ed.ensure_visible(4, 10);
        assert!(ed.scroll_col > 0);
        ed.move_doc_start(false);
        ed.ensure_visible(4, 10);
        assert_eq!(ed.scroll_col, 0);
    }

    #[test]
    fn input_editing_and_masking() {
        let mut inp = Input::new(true);
        inp.insert_str("s3cret\npass");
        assert_eq!(inp.value, "s3cret pass");
        assert_eq!(inp.display_text().chars().count(), 11);
        assert_eq!(inp.display_cursor_width(), 11);
        inp.home();
        inp.delete();
        assert_eq!(inp.value, "3cret pass");
        inp.end();
        inp.delete_word_back();
        assert_eq!(inp.value, "3cret ");
        inp.insert_str("ok");
        inp.kill_to_start();
        assert!(inp.is_empty());
        inp.insert_str("abc def");
        // Cursor is at the end, so this removes "def".
        assert!(inp.delete_word_back());
        assert_eq!(inp.value, "abc ");
        inp.insert_str("xyz");
        inp.left();
        inp.left();
        inp.left(); // before 'x'
        inp.insert_str(">");
        assert_eq!(inp.value, "abc >xyz");
        assert!(inp.kill_to_end());
        assert_eq!(inp.value, "abc >");
    }

    #[test]
    fn input_caps_huge_pastes_without_splitting_utf8() {
        let mut inp = Input::new(false);
        let huge = "a".repeat(MAX_INPUT_BYTES + 100);
        let added = inp.insert_str(&huge);
        assert_eq!(added, MAX_INPUT_BYTES);
        assert_eq!(inp.value.len(), MAX_INPUT_BYTES);
        inp.clear();
        let more = "界".repeat(MAX_INPUT_BYTES);
        inp.insert_str(&more);
        assert!(inp.value.len() <= MAX_INPUT_BYTES);
        assert!(inp.value.len() > MAX_INPUT_BYTES - 4);
        // Still valid UTF-8 by construction.
        assert!(inp.value.chars().all(|c| c == '界'));
    }

    #[test]
    fn input_with_limit_allows_larger_cell_edits() {
        let mut inp = Input::new(false).with_limit(100_000);
        let chunk = "x".repeat(90_000);
        assert_eq!(inp.insert_str(&chunk), 90_000);
        assert_eq!(inp.value.len(), 90_000);
        assert_eq!(inp.insert_str(&"y".repeat(20_000)), 10_000);
        assert_eq!(inp.value.len(), 100_000);
    }

    #[test]
    fn bounded_cell_text_truncates_huge_values() {
        assert_eq!(crate::db::bounded_text("hello".into()), "hello");
        let big = "x".repeat(crate::db::MAX_CELL_TEXT_BYTES + 10);
        let bounded = crate::db::bounded_text(big);
        assert!(bounded.len() < crate::db::MAX_CELL_TEXT_BYTES + 200);
        assert!(bounded.contains("truncated for display"));
    }

    #[test]
    fn mouse_selection_sets_anchor() {
        let mut ed = TextEditor::new();
        ed.insert_str("hello world");
        ed.begin_mouse_selection(0, 6);
        ed.set_cursor_from_mouse(0, 11, true);
        assert_eq!(ed.selection_text().unwrap(), "world");
    }

    #[test]
    fn double_and_triple_click_select_words_and_lines() {
        let mut ed = TextEditor::new();
        ed.replace_all("SELECT name, 名字 FROM users;");
        // Double-click inside an ASCII word.
        ed.select_word_at(0, 8);
        assert_eq!(ed.selection_text().as_deref(), Some("name"));
        assert_eq!((ed.row, ed.col), (0, 11));
        // Double-click on a CJK word (wide characters).
        ed.select_word_at(0, 14);
        assert_eq!(ed.selection_text().as_deref(), Some("名字"));
        // Clicking the space right after a word selects the word before it.
        ed.select_word_at(0, 17);
        assert_eq!(ed.selection_text().as_deref(), Some("名字"));
        // Clicking just past the end of the line selects the trailing word.
        ed.replace_all("hello world");
        ed.select_word_at(0, 11);
        assert_eq!(ed.selection_text().as_deref(), Some("world"));
        // Typing replaces the selected word.
        ed.insert_str("there");
        assert_eq!(ed.text(), "hello there");
        // Single punctuation characters select just themselves.
        ed.replace_all("a,b");
        ed.select_word_at(0, 1);
        assert_eq!(ed.selection_text().as_deref(), Some(","));

        // Triple-click selects the whole line.
        ed.replace_all("  SELECT 1;\nSELECT 2;");
        ed.select_line_at(1);
        assert_eq!(ed.selection_text().as_deref(), Some("SELECT 2;"));
        assert_eq!((ed.row, ed.col), (1, 9));
        // An empty line selects nothing without panicking.
        ed.replace_all("\n\nx");
        ed.select_line_at(0);
        assert!(ed.selection_text().is_none());
    }

    #[test]
    fn wheel_scroll_is_free_until_the_next_key_or_click() {
        let text = (1..=30)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut ed = TextEditor::new();
        ed.replace_all(&text);
        ed.ensure_visible(10, 40);
        ed.scroll_view(6, 10);
        ed.ensure_visible(10, 40);
        assert_eq!(ed.scroll_row, 6);
        assert_eq!(ed.row, 0, "wheel scrolling must not move the cursor");
        // Clamped at the bottom.
        ed.scroll_view(1000, 10);
        ed.ensure_visible(10, 40);
        assert_eq!(ed.scroll_row, 20);
        // A key press snaps the viewport back to the cursor.
        ed.handle_key(&key(KeyCode::Down, KeyModifiers::NONE));
        ed.ensure_visible(10, 40);
        assert_eq!(ed.row, 1);
        assert_eq!(ed.scroll_row, 1);
        // A mouse click also ends free scrolling.
        ed.scroll_view(6, 10);
        ed.ensure_visible(10, 40);
        assert_eq!(ed.scroll_row, 7);
        ed.set_cursor_from_mouse(8, 0, false);
        assert!(!ed.free_scroll);
        ed.ensure_visible(10, 40);
        assert!(ed.row >= ed.scroll_row && ed.row < ed.scroll_row + 10);
    }
}
