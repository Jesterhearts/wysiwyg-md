use std::ops::Range;

use unicode_segmentation::GraphemeCursor;
use unicode_segmentation::UnicodeSegmentation;

use crate::selection::word_delete_range;
use crate::selection::word_jump;
use crate::terminal::event::KeyCode;
use crate::terminal::event::KeyEvent;
use crate::terminal::event::KeyModifiers;

/// Single-line text field with grapheme-aware cursor, selection, word edits,
/// and a byte-length cap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LineInput {
    text: String,
    anchor: usize,
    cursor: usize,
    max_bytes: usize,
}

impl LineInput {
    pub(crate) fn new(max_bytes: usize) -> Self {
        Self {
            text: String::new(),
            anchor: 0,
            cursor: 0,
            max_bytes,
        }
    }

    pub(crate) fn with_text(
        max_bytes: usize,
        initial: &str,
        select_all: bool,
    ) -> Self {
        let text = sanitize_input(initial, max_bytes);
        let cursor = text.len();
        let anchor = if select_all { 0 } else { cursor };
        Self {
            text,
            anchor,
            cursor,
            max_bytes,
        }
    }

    pub(crate) fn text(&self) -> &str {
        &self.text
    }

    pub(crate) fn cursor(&self) -> usize {
        self.cursor
    }

    pub(crate) fn selected_range(&self) -> Range<usize> {
        self.anchor.min(self.cursor)..self.anchor.max(self.cursor)
    }

    pub(crate) fn selected_text(&self) -> Option<&str> {
        let range = self.selected_range();
        (!range.is_empty()).then(|| &self.text[range])
    }

    pub(crate) fn set_raw_text(
        &mut self,
        value: String,
    ) {
        self.text = truncate_graphemes(&value, self.max_bytes).to_owned();
        self.cursor = self.text.len();
        self.anchor = self.cursor;
    }

    pub(crate) fn select_all(&mut self) {
        self.anchor = 0;
        self.cursor = self.text.len();
    }

    pub(crate) fn clear(&mut self) -> bool {
        if self.text.is_empty() {
            return false;
        }
        self.text.clear();
        self.anchor = 0;
        self.cursor = 0;
        true
    }

    pub(crate) fn cut_selected(&mut self) -> Option<String> {
        let range = self.selected_range();
        if range.is_empty() {
            return None;
        }
        let cut = self.text[range.clone()].to_owned();
        self.replace(range, "");
        Some(cut)
    }

    /// Pastes sanitized text (stripping control characters; preserves tabs when
    /// `allow_tabs` is true). Returns `true` if the field contents changed.
    pub(crate) fn paste(
        &mut self,
        value: &str,
        allow_tabs: bool,
    ) -> bool {
        let sanitized = sanitize_paste(value, self.max_bytes, allow_tabs);
        let range = self.selected_range();
        if sanitized.is_empty() && range.is_empty() {
            return false;
        }
        let before_len = self.text.len();
        let unchanged = range.len() == sanitized.len() && self.text[range.clone()] == sanitized;
        self.replace(range, &sanitized);
        !unchanged || self.text.len() != before_len
    }

    /// Handles line-editing keys. Returns `Some(true)` if text changed,
    /// `Some(false)` if only cursor or selection changed, and `None` if the key
    /// is not an editing key.
    pub(crate) fn handle_edit_key(
        &mut self,
        key: KeyEvent,
    ) -> Option<bool> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if alt {
            return None;
        }
        match key.code {
            KeyCode::Char('a' | 'A') if ctrl => {
                self.select_all();
                Some(false)
            }
            KeyCode::Char('u' | 'U') if ctrl => Some(self.clear()),
            KeyCode::Left if ctrl => {
                self.move_to(word_jump(&self.text, self.cursor, false), shift);
                Some(false)
            }
            KeyCode::Right if ctrl => {
                self.move_to(word_jump(&self.text, self.cursor, true), shift);
                Some(false)
            }
            KeyCode::Left if !ctrl => {
                let range = self.selected_range();
                let target = if !shift && !range.is_empty() {
                    range.start
                } else {
                    self.previous_grapheme()
                };
                self.move_to(target, shift);
                Some(false)
            }
            KeyCode::Right if !ctrl => {
                let range = self.selected_range();
                let target = if !shift && !range.is_empty() {
                    range.end
                } else {
                    self.next_grapheme()
                };
                self.move_to(target, shift);
                Some(false)
            }
            KeyCode::Home => {
                self.move_to(0, shift);
                Some(false)
            }
            KeyCode::End => {
                self.move_to(self.text.len(), shift);
                Some(false)
            }
            KeyCode::Backspace => {
                let range = self.selected_range();
                if !range.is_empty() {
                    self.replace(range, "");
                    Some(true)
                } else if ctrl {
                    let delete = word_delete_range(&self.text, self.cursor, false);
                    if delete.is_empty() {
                        Some(false)
                    } else {
                        self.replace(delete, "");
                        Some(true)
                    }
                } else if self.cursor > 0 {
                    let prev = self.previous_grapheme();
                    self.replace(prev..self.cursor, "");
                    Some(true)
                } else {
                    Some(false)
                }
            }
            KeyCode::Delete => {
                let range = self.selected_range();
                if !range.is_empty() {
                    self.replace(range, "");
                    Some(true)
                } else if ctrl {
                    let delete = word_delete_range(&self.text, self.cursor, true);
                    if delete.is_empty() {
                        Some(false)
                    } else {
                        self.replace(delete, "");
                        Some(true)
                    }
                } else if self.cursor < self.text.len() {
                    let next = self.next_grapheme();
                    self.replace(self.cursor..next, "");
                    Some(true)
                } else {
                    Some(false)
                }
            }
            KeyCode::Char(c) if !ctrl && !c.is_control() => {
                let mut buf = [0u8; 4];
                let s = c.encode_utf8(&mut buf);
                self.replace(self.selected_range(), s);
                Some(true)
            }
            _ => None,
        }
    }

    fn move_to(
        &mut self,
        offset: usize,
        extend: bool,
    ) {
        self.cursor = offset;
        if !extend {
            self.anchor = offset;
        }
    }

    fn previous_grapheme(&self) -> usize {
        self.text[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(i, _)| i)
    }

    fn next_grapheme(&self) -> usize {
        self.cursor
            + self.text[self.cursor..]
                .graphemes(true)
                .next()
                .map_or(0, str::len)
    }

    fn replace(
        &mut self,
        range: Range<usize>,
        insert: &str,
    ) {
        let budget = self.max_bytes.saturating_sub(self.text.len() - range.len());
        let insert = truncate_graphemes(insert, budget);
        self.text.replace_range(range.clone(), insert);
        let end = range.start + insert.len();
        self.cursor = snap_cursor(&self.text, end);
        self.anchor = self.cursor;
    }
}

fn truncate_graphemes(
    value: &str,
    limit: usize,
) -> &str {
    if value.len() <= limit {
        return value;
    }
    let mut end = 0;
    for grapheme in value.graphemes(true) {
        if end + grapheme.len() > limit {
            break;
        }
        end += grapheme.len();
    }
    &value[..end]
}

fn sanitize_input(
    value: &str,
    max_bytes: usize,
) -> String {
    sanitize_paste(value, max_bytes, false)
}

fn sanitize_paste(
    value: &str,
    max_bytes: usize,
    allow_tabs: bool,
) -> String {
    let source = if allow_tabs {
        value.trim_end_matches(['\r', '\n'])
    } else {
        value
    };
    let mut result = String::with_capacity(source.len().min(max_bytes));
    let is_disallowed = |c: char| c.is_control() && !(allow_tabs && c == '\t');
    for grapheme in source.graphemes(true) {
        if allow_tabs && matches!(grapheme, "\r\n" | "\r" | "\n") {
            if result.len() + 1 > max_bytes {
                break;
            }
            result.push(' ');
            continue;
        }
        if grapheme.chars().any(is_disallowed) {
            let clean: String = grapheme.chars().filter(|&c| !is_disallowed(c)).collect();
            if result.len() + clean.len() > max_bytes {
                break;
            }
            result.push_str(&clean);
            continue;
        }
        if result.len() + grapheme.len() > max_bytes {
            break;
        }
        result.push_str(grapheme);
    }
    result
}

fn snap_cursor(
    text: &str,
    offset: usize,
) -> usize {
    let mut cursor = GraphemeCursor::new(offset, text.len(), true);
    if cursor.is_boundary(text, 0).expect("complete input") {
        offset
    } else {
        cursor
            .next_boundary(text, 0)
            .expect("complete input")
            .unwrap_or(text.len())
    }
}
