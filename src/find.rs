use std::ops::Range;

use crop::Rope;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;
use unicode_segmentation::UnicodeSegmentation;

use crate::selection::Selection;
use crate::selection::word_jump;

const MAX_PREFILL_BYTES: usize = 1024;
const MAX_QUERY_BYTES: usize = 4096;

#[derive(Clone, Debug, PartialEq)]
pub struct MatchReveal {
    pub exact: Range<usize>,
    pub selection: Range<usize>,
}

#[derive(Clone, Copy, Default)]
pub struct Highlights<'a> {
    pub matches: &'a [Range<usize>],
    pub active: Option<&'a Range<usize>>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FindMode {
    #[default]
    Find,
    ReplaceQuery,
    ReplaceValue,
}

#[derive(Debug, PartialEq)]
pub enum FindOutcome {
    Stay,
    Jump(Range<usize>),
    RestoreOrigin {
        selection: Selection,
        reveal: Option<Range<usize>>,
    },
    Closed,
    NextTab,
    PrevTab,
    Copy,
    Cut,
    Paste,
    ReplaceOne {
        range: Range<usize>,
        replacement: String,
    },
    ReplaceAll {
        matches: Vec<Range<usize>>,
        replacement: String,
    },
}

#[derive(Debug, PartialEq)]
pub enum FindKey {
    Handled(FindOutcome),
    PassThrough,
}

pub struct FindView<'a> {
    pub query: &'a str,
    pub cursor: usize,
    pub selected: Range<usize>,
    pub replace: Option<ReplaceFieldView<'a>>,
    pub mode: FindMode,
    pub case_sensitive: bool,
    pub current: Option<usize>,
    pub total: usize,
}

pub struct ReplaceFieldView<'a> {
    pub value: &'a str,
    pub cursor: usize,
    pub selected: Range<usize>,
}

#[derive(Default)]
struct TextField {
    text: String,
    anchor: usize,
    cursor: usize,
}

impl TextField {
    fn selected_range(&self) -> Range<usize> {
        self.anchor.min(self.cursor)..self.anchor.max(self.cursor)
    }

    fn selected_text(&self) -> Option<&str> {
        let range = self.selected_range();
        (!range.is_empty()).then(|| &self.text[range])
    }

    fn select_all(&mut self) {
        self.anchor = 0;
        self.cursor = self.text.len();
    }

    fn clear(&mut self) -> bool {
        if self.text.is_empty() {
            return false;
        }
        self.text.clear();
        self.anchor = 0;
        self.cursor = 0;
        true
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
        let budget = MAX_QUERY_BYTES.saturating_sub(self.text.len() - range.len());
        let insert = truncate_graphemes(insert, budget);
        self.text.replace_range(range.clone(), insert);
        let end = range.start + insert.len();
        self.cursor = snap_query_cursor(&self.text, end);
        self.anchor = self.cursor;
    }

    fn handle_edit_key(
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
            KeyCode::Backspace if !ctrl => {
                let range = self.selected_range();
                if !range.is_empty() {
                    self.replace(range, "");
                    Some(true)
                } else if self.cursor > 0 {
                    let prev = self.previous_grapheme();
                    self.replace(prev..self.cursor, "");
                    Some(true)
                } else {
                    Some(false)
                }
            }
            KeyCode::Delete if !ctrl => {
                let range = self.selected_range();
                if !range.is_empty() {
                    self.replace(range, "");
                    Some(true)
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
}

#[derive(Default)]
pub struct Find {
    open: bool,
    mode: FindMode,
    query: TextField,
    replacement: TextField,
    case_sensitive: bool,
    origin: Selection,
    origin_reveal: Option<Range<usize>>,
    matches: Vec<Range<usize>>,
    current: Option<usize>,
}

impl Find {
    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn is_replace(&self) -> bool {
        self.open && self.mode != FindMode::Find
    }

    pub fn has_query(&self) -> bool {
        !self.query.text.is_empty()
    }

    pub fn highlights(&self) -> Highlights<'_> {
        if !self.open {
            return Highlights::default();
        }
        Highlights {
            matches: &self.matches,
            active: self.current.and_then(|i| self.matches.get(i)),
        }
    }

    pub fn view(&self) -> FindView<'_> {
        let replace = (self.mode != FindMode::Find).then(|| ReplaceFieldView {
            value: &self.replacement.text,
            cursor: self.replacement.cursor,
            selected: self.replacement.selected_range(),
        });
        FindView {
            query: &self.query.text,
            cursor: self.query.cursor,
            selected: self.query.selected_range(),
            replace,
            mode: self.mode,
            case_sensitive: self.case_sensitive,
            current: self.current,
            total: self.matches.len(),
        }
    }

    pub fn selected_text(&self) -> Option<&str> {
        self.active_field().selected_text()
    }

    fn active_field(&self) -> &TextField {
        match self.mode {
            FindMode::ReplaceValue => &self.replacement,
            FindMode::Find | FindMode::ReplaceQuery => &self.query,
        }
    }

    fn active_field_mut(&mut self) -> &mut TextField {
        match self.mode {
            FindMode::ReplaceValue => &mut self.replacement,
            FindMode::Find | FindMode::ReplaceQuery => &mut self.query,
        }
    }

    pub fn open(
        &mut self,
        text: &Rope,
        selection: Selection,
        reveal: Option<Range<usize>>,
    ) -> FindOutcome {
        self.open_with_mode(text, selection, reveal, false)
    }

    pub fn open_replace(
        &mut self,
        text: &Rope,
        selection: Selection,
        reveal: Option<Range<usize>>,
    ) -> FindOutcome {
        self.open_with_mode(text, selection, reveal, true)
    }

    fn open_with_mode(
        &mut self,
        text: &Rope,
        selection: Selection,
        reveal: Option<Range<usize>>,
        replace: bool,
    ) -> FindOutcome {
        self.open = true;
        self.origin = selection;
        self.origin_reveal = reveal;
        let prefilled = prefill_selection(text, selection.range());
        if let Some(prefill) = prefilled {
            self.query.text = prefill;
            self.query.select_all();
            self.mode = if replace {
                self.replacement.select_all();
                FindMode::ReplaceValue
            } else {
                FindMode::Find
            };
            return self.refresh(text, self.origin.range().start);
        }
        self.query.select_all();
        self.mode = if replace {
            if self.query.text.is_empty() {
                FindMode::ReplaceQuery
            } else {
                self.replacement.select_all();
                FindMode::ReplaceValue
            }
        } else {
            FindMode::Find
        };
        if self.query.text.is_empty() {
            self.matches.clear();
            self.current = None;
            return FindOutcome::Stay;
        }
        self.refresh(text, self.origin_start())
    }

    pub fn close(&mut self) {
        self.open = false;
        self.mode = FindMode::Find;
        self.matches.clear();
        self.current = None;
    }

    pub fn switch_tab(
        &mut self,
        text: &Rope,
        selection: Selection,
        reveal: Option<Range<usize>>,
    ) -> FindOutcome {
        self.origin = selection;
        self.origin_reveal = reveal;
        if self.query.text.is_empty() {
            self.matches.clear();
            self.current = None;
            return FindOutcome::Stay;
        }
        self.refresh(text, self.origin_start())
    }

    pub fn cut_selected(
        &mut self,
        text: &Rope,
    ) -> Option<(String, FindOutcome)> {
        let field = self.active_field_mut();
        let range = field.selected_range();
        if range.is_empty() {
            return None;
        }
        let cut = field.text[range.clone()].to_owned();
        field.replace(range, "");
        let outcome = if self.mode == FindMode::ReplaceValue {
            FindOutcome::Stay
        } else {
            self.refresh(text, self.origin_start())
        };
        Some((cut, outcome))
    }

    pub fn after_replace(
        &mut self,
        text: &Rope,
        from: usize,
        origin_caret: usize,
    ) -> FindOutcome {
        self.matches = search(text, &self.query.text, self.case_sensitive);
        if self.matches.is_empty() {
            self.current = None;
            self.origin = Selection::at(origin_caret.min(text.byte_len()));
            self.origin_reveal = None;
            return FindOutcome::Stay;
        }
        let index = self.matches.partition_point(|m| m.start < from) % self.matches.len();
        self.current = Some(index);
        let range = self.matches[index].clone();
        self.origin = Selection {
            anchor: range.start,
            cursor: range.end,
            drag_reveal: None,
        };
        self.origin_reveal = Some(range.clone());
        FindOutcome::Jump(range)
    }

    pub fn handle_key(
        &mut self,
        key: KeyEvent,
        text: &Rope,
    ) -> FindKey {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if (alt && !ctrl && matches!(key.code, KeyCode::Char('s' | 'S')))
            || (!alt && !ctrl && key.code == KeyCode::F(12))
        {
            self.close();
            return FindKey::PassThrough;
        }
        if alt {
            return FindKey::Handled(FindOutcome::Stay);
        }
        match key.code {
            KeyCode::Esc => {
                self.close();
                FindKey::Handled(FindOutcome::Closed)
            }
            KeyCode::Char('q' | 'w' | 's' | 'S' | 'r' | 'R' | 'o' | 'O') if ctrl => {
                self.close();
                FindKey::PassThrough
            }
            KeyCode::Char('c' | 'C') if ctrl => FindKey::Handled(FindOutcome::Copy),
            KeyCode::Char('x' | 'X') if ctrl => FindKey::Handled(FindOutcome::Cut),
            KeyCode::Char('v' | 'V') if ctrl => FindKey::Handled(FindOutcome::Paste),
            KeyCode::Char('n' | 'N') | KeyCode::Tab if ctrl => {
                FindKey::Handled(FindOutcome::NextTab)
            }
            KeyCode::Char('p' | 'P') | KeyCode::BackTab if ctrl => {
                FindKey::Handled(FindOutcome::PrevTab)
            }
            KeyCode::Char('f' | 'F') if ctrl => {
                self.mode = FindMode::Find;
                self.query.select_all();
                FindKey::Handled(FindOutcome::Stay)
            }
            KeyCode::Char('h' | 'H') if ctrl => {
                self.mode = match self.mode {
                    FindMode::Find | FindMode::ReplaceQuery => {
                        self.replacement.select_all();
                        FindMode::ReplaceValue
                    }
                    FindMode::ReplaceValue => {
                        self.query.select_all();
                        FindMode::ReplaceQuery
                    }
                };
                FindKey::Handled(FindOutcome::Stay)
            }
            KeyCode::Tab | KeyCode::BackTab if !ctrl && self.mode != FindMode::Find => {
                self.mode = match self.mode {
                    FindMode::ReplaceQuery => {
                        self.replacement.select_all();
                        FindMode::ReplaceValue
                    }
                    FindMode::ReplaceValue => {
                        self.query.select_all();
                        FindMode::ReplaceQuery
                    }
                    FindMode::Find => FindMode::Find,
                };
                FindKey::Handled(FindOutcome::Stay)
            }
            KeyCode::Char('t' | 'T') if ctrl => {
                self.case_sensitive = !self.case_sensitive;
                let from = self
                    .current
                    .and_then(|i| self.matches.get(i))
                    .map_or(self.origin_start(), |m| m.start);
                FindKey::Handled(self.refresh(text, from))
            }
            KeyCode::Char('l' | 'L') if ctrl && self.mode != FindMode::Find => {
                if self.matches.is_empty() {
                    return FindKey::Handled(FindOutcome::Stay);
                }
                FindKey::Handled(FindOutcome::ReplaceAll {
                    matches: self.matches.clone(),
                    replacement: self.replacement.text.clone(),
                })
            }
            KeyCode::Enter if !ctrl && !shift && self.mode == FindMode::ReplaceValue => {
                if let Some(range) = self.current.and_then(|i| self.matches.get(i)).cloned() {
                    FindKey::Handled(FindOutcome::ReplaceOne {
                        range,
                        replacement: self.replacement.text.clone(),
                    })
                } else {
                    FindKey::Handled(FindOutcome::Stay)
                }
            }
            KeyCode::Enter if !ctrl => FindKey::Handled(self.step(!shift)),
            KeyCode::Down if !ctrl => FindKey::Handled(self.step(true)),
            KeyCode::Up if !ctrl => FindKey::Handled(self.step(false)),
            KeyCode::F(3) if !ctrl => FindKey::Handled(self.step(!shift)),
            _ => {
                let is_replace_value = self.mode == FindMode::ReplaceValue;
                if let Some(true) = self.active_field_mut().handle_edit_key(key)
                    && !is_replace_value
                {
                    return FindKey::Handled(self.refresh(text, self.origin_start()));
                }
                FindKey::Handled(FindOutcome::Stay)
            }
        }
    }

    pub fn paste(
        &mut self,
        value: &str,
        text: &Rope,
    ) -> FindOutcome {
        let sanitized = sanitize_paste(value);
        let is_replace_value = self.mode == FindMode::ReplaceValue;
        let field = self.active_field_mut();
        if sanitized.is_empty() && field.selected_range().is_empty() {
            return FindOutcome::Stay;
        }
        field.replace(field.selected_range(), &sanitized);
        if is_replace_value {
            FindOutcome::Stay
        } else {
            self.refresh(text, self.origin_start())
        }
    }

    pub fn step_closed(
        &self,
        text: &Rope,
        selection: Selection,
        current_match: Option<&Range<usize>>,
        forward: bool,
    ) -> Option<(Range<usize>, usize, usize)> {
        if self.query.text.is_empty() {
            return None;
        }
        let matches = search(text, &self.query.text, self.case_sensitive);
        if matches.is_empty() {
            return None;
        }
        let range = selection.range();
        let index = if forward {
            let next = if let Some(exact) = current_match {
                matches.partition_point(|m| m.start <= exact.start)
            } else if range.is_empty() {
                matches.partition_point(|m| m.start < range.start)
            } else {
                // Use range.end because grapheme snapping can shift range.start
                // before the current match's start byte.
                matches.partition_point(|m| m.start < range.end)
            };
            next % matches.len()
        } else {
            let anchor = current_match.map_or(range.start, |m| m.start);
            let before = matches.partition_point(|m| m.start < anchor);
            if before == 0 {
                matches.len() - 1
            } else {
                before - 1
            }
        };
        Some((matches[index].clone(), index + 1, matches.len()))
    }

    fn origin_start(&self) -> usize {
        self.origin_reveal
            .as_ref()
            .map_or(self.origin.range().start, |m| m.start)
    }

    fn refresh(
        &mut self,
        text: &Rope,
        from: usize,
    ) -> FindOutcome {
        self.matches = search(text, &self.query.text, self.case_sensitive);
        if self.matches.is_empty() {
            self.current = None;
            return FindOutcome::RestoreOrigin {
                selection: self.origin,
                reveal: self.origin_reveal.clone(),
            };
        }
        let index = self.matches.partition_point(|m| m.start < from) % self.matches.len();
        self.current = Some(index);
        FindOutcome::Jump(self.matches[index].clone())
    }

    fn step(
        &mut self,
        forward: bool,
    ) -> FindOutcome {
        let len = self.matches.len();
        if len == 0 {
            return FindOutcome::Stay;
        }
        let index = match self.current {
            Some(i) if forward => (i + 1) % len,
            Some(i) => (i + len - 1) % len,
            None => 0,
        };
        self.current = Some(index);
        let range = self.matches[index].clone();
        self.origin = Selection {
            anchor: range.start,
            cursor: range.end,
            drag_reveal: None,
        };
        self.origin_reveal = Some(range.clone());
        FindOutcome::Jump(range)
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

fn prefill_selection(
    text: &Rope,
    range: Range<usize>,
) -> Option<String> {
    if range.is_empty() || range.len() > MAX_PREFILL_BYTES {
        return None;
    }
    let slice = text.byte_slice(range);
    if slice.chunks().any(|c| c.contains(['\r', '\n'])) {
        return None;
    }
    Some(slice.to_string())
}

fn sanitize_paste(value: &str) -> String {
    let trimmed = value.trim_end_matches(['\r', '\n']);
    let mut result = String::with_capacity(trimmed.len().min(MAX_QUERY_BYTES));
    for grapheme in trimmed.graphemes(true) {
        if matches!(grapheme, "\r\n" | "\r" | "\n") {
            if result.len() + 1 > MAX_QUERY_BYTES {
                break;
            }
            result.push(' ');
            continue;
        }
        if grapheme != "\t" && grapheme.chars().any(char::is_control) {
            let clean: String = grapheme
                .chars()
                .filter(|&c| c == '\t' || !c.is_control())
                .collect();
            if result.len() + clean.len() > MAX_QUERY_BYTES {
                break;
            }
            result.push_str(&clean);
            continue;
        }
        if result.len() + grapheme.len() > MAX_QUERY_BYTES {
            break;
        }
        result.push_str(grapheme);
    }
    result
}

fn snap_query_cursor(
    query: &str,
    offset: usize,
) -> usize {
    let mut cursor = unicode_segmentation::GraphemeCursor::new(offset, query.len(), true);
    if cursor.is_boundary(query, 0).expect("complete query") {
        offset
    } else {
        cursor
            .next_boundary(query, 0)
            .expect("complete query")
            .unwrap_or(query.len())
    }
}

fn fold_char(ch: char) -> std::char::ToLowercase {
    // Normalize Greek final sigma (U+03C2) to lowercase sigma (U+03C3) so the
    // query and document fold identically regardless of word position.
    let ch = if ch == '\u{03C2}' { '\u{03C3}' } else { ch };
    ch.to_lowercase()
}

fn fold_string(s: &str) -> String {
    s.chars().flat_map(fold_char).collect()
}

fn kmp_table(needle: &[u8]) -> Vec<usize> {
    let mut lps = vec![0; needle.len()];
    let mut len = 0;
    for i in 1..needle.len() {
        while len > 0 && needle[i] != needle[len] {
            len = lps[len - 1];
        }
        if needle[i] == needle[len] {
            len += 1;
            lps[i] = len;
        }
    }
    lps
}

pub fn search(
    text: &Rope,
    query: &str,
    case_sensitive: bool,
) -> Vec<Range<usize>> {
    if query.is_empty() {
        return Vec::new();
    }
    let lower_query = (!case_sensitive).then(|| fold_string(query));
    let ascii_lps = lower_query
        .as_deref()
        .filter(|q| q.is_ascii())
        .map(|q| kmp_table(q.as_bytes()));
    let mut matches = Vec::new();
    let mut line_buf = String::new();
    let mut lower_buf = String::new();
    let mut boundaries = Vec::new();
    let mut base = 0;
    for raw in text.raw_lines() {
        let raw_len = raw.byte_len();
        let line: &str = {
            let mut chunks = raw.chunks();
            match (chunks.next(), chunks.next()) {
                (Some(only), None) => only,
                _ => {
                    line_buf.clear();
                    for chunk in raw.chunks() {
                        line_buf.push_str(chunk);
                    }
                    line_buf.as_str()
                }
            }
        };
        let body = line.trim_end_matches(['\r', '\n']);
        if case_sensitive {
            for (offset, matched) in body.match_indices(query) {
                matches.push(base + offset..base + offset + matched.len());
            }
        } else {
            let needle = lower_query.as_deref().expect("case-insensitive needle");
            find_case_insensitive(
                body,
                base,
                needle,
                ascii_lps.as_deref(),
                &mut lower_buf,
                &mut boundaries,
                &mut matches,
            );
        }
        base += raw_len;
    }
    matches
}

fn find_case_insensitive(
    line: &str,
    base: usize,
    lower_query: &str,
    ascii_lps: Option<&[usize]>,
    lower_buf: &mut String,
    boundaries: &mut Vec<Option<usize>>,
    matches: &mut Vec<Range<usize>>,
) {
    if line.is_ascii() {
        let Some(lps) = ascii_lps else {
            return;
        };
        let haystack = line.as_bytes();
        let needle = lower_query.as_bytes();
        let len = needle.len();
        if len > haystack.len() {
            return;
        }
        let mut j = 0;
        for (i, &byte) in haystack.iter().enumerate() {
            let b = byte.to_ascii_lowercase();
            while j > 0 && b != needle[j] {
                j = lps[j - 1];
            }
            if b == needle[j] {
                j += 1;
                if j == len {
                    let start = i + 1 - len;
                    matches.push(base + start..base + i + 1);
                    j = 0;
                }
            }
        }
        return;
    }

    // Unicode case folding can change byte lengths (for example, U+0130 expands
    // to "i\u{307}"). Map each lowered character boundary back to the original
    // line so every returned range is a valid slice of the source text.
    lower_buf.clear();
    boundaries.clear();
    for (orig_start, ch) in line.char_indices() {
        boundaries.resize(lower_buf.len() + 1, None);
        boundaries[lower_buf.len()] = Some(orig_start);
        for lc in fold_char(ch) {
            lower_buf.push(lc);
        }
    }
    boundaries.resize(lower_buf.len() + 1, None);
    boundaries[lower_buf.len()] = Some(line.len());

    let mut search_from = 0;
    while let Some(pos) = lower_buf[search_from..].find(lower_query) {
        let start = search_from + pos;
        let end = start + lower_query.len();
        if let (Some(orig_start), Some(orig_end)) = (boundaries[start], boundaries[end]) {
            matches.push(base + orig_start..base + orig_end);
            search_from = end;
        } else {
            let step = lower_buf[start..].chars().next().map_or(1, char::len_utf8);
            search_from = start + step;
        }
    }
}

#[cfg(test)]
mod tests {
    use crop::Rope;
    use crossterm::event::KeyCode;
    use crossterm::event::KeyEvent;
    use crossterm::event::KeyModifiers;

    use super::Find;
    use super::FindKey;
    use super::FindOutcome;
    use super::search;
    use crate::selection::Selection;

    fn key(
        code: KeyCode,
        modifiers: KeyModifiers,
    ) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn search_handles_ascii_crlf_and_non_overlapping_matches() {
        let text = "Alpha alpha\r\naaaa\nALPHA";
        let rope = Rope::from(text);
        assert_eq!(search(&rope, "alpha", false), [0..5, 6..11, 18..23]);
        assert_eq!(search(&rope, "alpha", true), vec![6..11]);
        assert_eq!(search(&rope, "aa", false), [13..15, 15..17]);
        assert!(search(&rope, "", false).is_empty());
        assert!(search(&Rope::from(""), "a", false).is_empty());
    }

    #[test]
    fn search_maps_unicode_case_folding_to_exact_source_offsets() {
        // U+0130 (2 bytes) lowercases to "i\u{307}" (3 bytes), U+212A (3 bytes)
        // lowercases to 'k' (1 byte), and Greek final sigma (U+03C2) folds to
        // lowercase sigma (U+03C3).
        let text = "İstanbul i\nCafé CAFÉ\nKelvin kelvin\nΟΣ ος οσ\n界";
        let rope = Rope::from(text);

        let ist = search(&rope, "İst", false);
        assert_eq!(ist.len(), 1);
        assert_eq!(&text[ist[0].clone()], "İst");

        // Searching "i" must not half-match the expanded U+0130 and must find
        // the standalone 'i' and the 'i' in "elvin".
        let i_matches = search(&rope, "i", false);
        let i_slices: Vec<_> = i_matches.iter().map(|r| &text[r.clone()]).collect();
        assert_eq!(i_slices, ["i", "i", "i"]);

        let cafe = search(&rope, "café", false);
        assert_eq!(
            cafe.iter().map(|r| &text[r.clone()]).collect::<Vec<_>>(),
            ["Café", "CAFÉ"]
        );
        assert_eq!(
            search(&rope, "CAFÉ", true)
                .iter()
                .map(|r| &text[r.clone()])
                .collect::<Vec<_>>(),
            ["CAFÉ"]
        );

        let kelvin = search(&rope, "kelvin", false);
        assert_eq!(
            kelvin.iter().map(|r| &text[r.clone()]).collect::<Vec<_>>(),
            ["Kelvin", "kelvin"]
        );

        for query in ["ΟΣ", "ος", "οσ"] {
            let greek = search(&rope, query, false);
            assert_eq!(
                greek.iter().map(|r| &text[r.clone()]).collect::<Vec<_>>(),
                ["ΟΣ", "ος", "οσ"],
                "{query}"
            );
        }

        let cjk = search(&rope, "界", false);
        assert_eq!(cjk.len(), 1);
        assert_eq!(&text[cjk[0].clone()], "界");
    }

    #[test]
    fn search_handles_bare_cr_chunk_boundaries_and_pathological_ascii() {
        // Bare CR inside a line does not break search offsets.
        let bare = "foo\rbar\rfoo";
        assert_eq!(search(&Rope::from(bare), "foo", false), [0..3, 8..11]);
        assert_eq!(search(&Rope::from(bare), "bar", false), vec![4..7]);

        // Place a match directly across a rope chunk boundary.
        let mut rope = Rope::from("x".repeat(5000));
        let split = rope.chunks().next().unwrap().len();
        assert!(split > 3 && split < rope.byte_len() - 3);
        rope.replace(split - 3..split + 3, "NEEDLE");
        assert!(rope.chunks().count() > 1);
        let found = search(&rope, "needle", false);
        assert_eq!(found, vec![split - 3..split + 3]);

        // Linear-time KMP avoids quadratic slowdown on repeated characters.
        let line = format!("{}B", "a".repeat(20_000));
        let query = format!("{}b", "a".repeat(2_000));
        let matches = search(&Rope::from(line.as_str()), &query, false);
        assert_eq!(matches, vec![18_000..20_001]);
    }

    #[test]
    fn paste_and_typing_cap_total_query_length_on_a_grapheme_boundary() {
        let rope = Rope::from("abc");
        let mut find = Find::default();
        find.open(&rope, Selection::at(0), None);
        // End right at the cap with a combining sequence so truncation does not
        // split the grapheme cluster.
        let huge = format!("{}e\u{301}tail", "a".repeat(super::MAX_QUERY_BYTES - 1));
        find.paste(&huge, &rope);
        assert!(find.view().query.len() <= super::MAX_QUERY_BYTES);
        assert_eq!(find.view().query.len(), super::MAX_QUERY_BYTES - 1);
        // Repeated paste and typing cannot exceed MAX_QUERY_BYTES either.
        find.paste("xyz", &rope);
        assert_eq!(find.view().query.len(), super::MAX_QUERY_BYTES);
        find.handle_key(key(KeyCode::Char('q'), KeyModifiers::NONE), &rope);
        assert_eq!(find.view().query.len(), super::MAX_QUERY_BYTES);
    }

    #[test]
    fn search_spans_multi_chunk_rope_lines() {
        let prefix = "x".repeat(4000);
        let text = format!("{prefix}needle{prefix}\r\nsecond NEEDLE");
        let rope = Rope::from(text.as_str());
        assert!(rope.chunks().count() > 1);
        let found = search(&rope, "needle", false);
        assert_eq!(found.len(), 2);
        assert_eq!(&text[found[0].clone()], "needle");
        assert_eq!(&text[found[1].clone()], "NEEDLE");
    }

    #[test]
    fn incremental_find_anchors_to_origin_wraps_and_restores_on_miss() {
        let text = "cat dog cat bird cat";
        let rope = Rope::from(text);
        let mut find = Find::default();

        // Open at "dog" (offset 4): empty query stays put.
        assert_eq!(find.open(&rope, Selection::at(4), None), FindOutcome::Stay);
        assert!(find.is_open());

        // Typing 'c' jumps to the second "cat" (offset 8), first match >= 4.
        assert_eq!(
            find.handle_key(key(KeyCode::Char('c'), KeyModifiers::NONE), &rope),
            FindKey::Handled(FindOutcome::Jump(8..9))
        );
        // Typing 'a' stays anchored to origin (4), widening to "ca" at 8..10.
        assert_eq!(
            find.handle_key(key(KeyCode::Char('a'), KeyModifiers::NONE), &rope),
            FindKey::Handled(FindOutcome::Jump(8..10))
        );
        // Enter steps forward to third "ca" (17..19), then wraps to first
        // (0..2).
        assert_eq!(
            find.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &rope),
            FindKey::Handled(FindOutcome::Jump(17..19))
        );
        assert_eq!(
            find.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &rope),
            FindKey::Handled(FindOutcome::Jump(0..2))
        );
        // Up / Shift-Enter steps backward, wrapping to 17..19.
        assert_eq!(
            find.handle_key(key(KeyCode::Up, KeyModifiers::NONE), &rope),
            FindKey::Handled(FindOutcome::Jump(17..19))
        );
        // Typing a non-matching char restores the stepped origin (17..19) and
        // its reveal.
        assert_eq!(
            find.handle_key(key(KeyCode::Char('z'), KeyModifiers::NONE), &rope),
            FindKey::Handled(FindOutcome::RestoreOrigin {
                selection: Selection {
                    anchor: 17,
                    cursor: 19,
                    drag_reveal: None,
                },
                reveal: Some(17..19),
            })
        );
        assert_eq!(find.view().total, 0);
        assert_eq!(find.view().current, None);

        // Backspace recovers "ca" from origin (17..19).
        assert_eq!(
            find.handle_key(key(KeyCode::Backspace, KeyModifiers::NONE), &rope),
            FindKey::Handled(FindOutcome::Jump(17..19))
        );
        assert_eq!(find.view().total, 3);
        assert_eq!(find.view().current, Some(2));

        // Esc closes Find and keeps the query for later F3 navigation.
        assert_eq!(
            find.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &rope),
            FindKey::Handled(FindOutcome::Closed)
        );
        assert!(!find.is_open());
        assert!(find.has_query());
    }

    #[test]
    fn prefill_uses_single_line_selection_and_reopen_selects_previous_query() {
        let text = "one two\nthree two";
        let rope = Rope::from(text);
        let mut find = Find::default();

        // Single-line selection prefills and selects the query.
        let sel = Selection {
            anchor: 4,
            cursor: 7,
            drag_reveal: None,
        };
        assert_eq!(find.open(&rope, sel, None), FindOutcome::Jump(4..7));
        assert_eq!(find.view().query, "two");
        assert_eq!(find.view().selected, 0..3);

        // Closing and reopening without a selection keeps "two" selected.
        find.close();
        assert_eq!(
            find.open(&rope, Selection::at(0), None),
            FindOutcome::Jump(4..7)
        );
        assert_eq!(find.view().query, "two");
        assert_eq!(find.view().selected, 0..3);

        // Typing immediately replaces the selected previous query.
        assert_eq!(
            find.handle_key(key(KeyCode::Char('o'), KeyModifiers::NONE), &rope),
            FindKey::Handled(FindOutcome::Jump(0..1))
        );
        assert_eq!(find.view().query, "o");
        assert_eq!(find.view().selected, 1..1);

        // Multiline selection does not overwrite the existing query.
        find.close();
        let multiline = Selection {
            anchor: 0,
            cursor: text.len(),
            drag_reveal: None,
        };
        assert_eq!(find.open(&rope, multiline, None), FindOutcome::Jump(0..1));
        assert_eq!(find.view().query, "o");

        // Reopening Find on a snapped combining-grapheme selection prefills the
        // full grapheme and matches it at offset 0 instead of skipping ahead.
        let combining = Rope::from("a\u{301} a\u{301}");
        let mut find_comb = Find::default();
        find_comb.open(&combining, Selection::at(0), None);
        find_comb.paste("\u{301}", &combining);
        find_comb.close();
        let snapped = Selection {
            anchor: 0,
            cursor: 3,
            drag_reveal: None,
        };
        assert_eq!(
            find_comb.open(&combining, snapped, Some(1..3)),
            FindOutcome::Jump(0..3)
        );
        assert_eq!(find_comb.view().query, "a\u{301}");
        assert_eq!(find_comb.view().current, Some(0));
    }

    #[test]
    fn query_editing_paste_case_toggle_and_passthrough_keys() {
        let text = "Alpha alpha ALPHA";
        let rope = Rope::from(text);
        let mut find = Find::default();
        find.open(&rope, Selection::at(0), None);

        // Paste strips trailing newlines and normalizes internal line breaks.
        assert_eq!(
            find.paste("alpha\r\nalpha\r\n", &rope),
            FindOutcome::Jump(0..11)
        );
        assert_eq!(find.view().query, "alpha alpha");

        // Move left by word, delete to start, edit query.
        find.handle_key(key(KeyCode::Left, KeyModifiers::CONTROL), &rope);
        assert_eq!(find.view().cursor, 6);
        find.handle_key(key(KeyCode::Home, KeyModifiers::SHIFT), &rope);
        assert_eq!(find.view().selected, 0..6);
        assert_eq!(
            find.handle_key(key(KeyCode::Backspace, KeyModifiers::NONE), &rope),
            FindKey::Handled(FindOutcome::Jump(0..5))
        );
        assert_eq!(find.view().query, "alpha");
        assert_eq!(find.view().total, 3);

        // Ctrl-T toggles case sensitivity and advances to the exact match.
        assert_eq!(
            find.handle_key(key(KeyCode::Char('t'), KeyModifiers::CONTROL), &rope),
            FindKey::Handled(FindOutcome::Jump(6..11))
        );
        assert!(find.view().case_sensitive);
        assert_eq!(find.view().total, 1);

        // Ctrl-U clears the query and restores origin.
        assert_eq!(
            find.handle_key(key(KeyCode::Char('u'), KeyModifiers::CONTROL), &rope),
            FindKey::Handled(FindOutcome::RestoreOrigin {
                selection: Selection::at(0),
                reveal: None,
            })
        );
        assert_eq!(find.view().query, "");

        // Ctrl-S closes Find and passes through to the main loop.
        assert_eq!(
            find.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL), &rope),
            FindKey::PassThrough
        );
        assert!(!find.is_open());
    }

    #[test]
    fn closed_f3_steps_forward_and_backward_from_selection() {
        let text = "foo bar foo baz foo";
        let rope = Rope::from(text);
        let mut find = Find::default();
        find.open(&rope, Selection::at(0), None);
        find.paste("foo", &rope);
        find.close();

        // Cursor at 0 (empty selection) hits match at 0..3 first.
        assert_eq!(
            find.step_closed(&rope, Selection::at(0), None, true),
            Some((0..3, 1, 3))
        );
        // Non-empty selection on 0..3 advances to 8..11.
        let first = Selection {
            anchor: 0,
            cursor: 3,
            drag_reveal: None,
        };
        assert_eq!(
            find.step_closed(&rope, first, Some(&(0..3)), true),
            Some((8..11, 2, 3))
        );
        // Backward from 0..3 wraps to 16..19.
        assert_eq!(
            find.step_closed(&rope, first, Some(&(0..3)), false),
            Some((16..19, 3, 3))
        );
        // Backward from 8..11 goes to 0..3.
        let second = Selection {
            anchor: 8,
            cursor: 11,
            drag_reveal: None,
        };
        assert_eq!(
            find.step_closed(&rope, second, Some(&(8..11)), false),
            Some((0..3, 1, 3))
        );
    }

    #[test]
    fn closed_f3_visits_multiple_matches_inside_one_grapheme() {
        let text = "a\u{301}\u{301} b\u{301}";
        let rope = Rope::from(text);
        let mut find = Find::default();
        find.open(&rope, Selection::at(0), None);
        find.paste("\u{301}", &rope);
        find.close();

        // Three matches: 1..3, 3..5 (both snap to 0..5), and 7..9 (snaps to
        // 6..9).
        let snapped_first = Selection {
            anchor: 0,
            cursor: 5,
            drag_reveal: None,
        };
        assert_eq!(
            find.step_closed(&rope, Selection::at(0), None, true),
            Some((1..3, 1, 3))
        );
        assert_eq!(
            find.step_closed(&rope, snapped_first, Some(&(1..3)), true),
            Some((3..5, 2, 3))
        );
        assert_eq!(
            find.step_closed(&rope, snapped_first, Some(&(3..5)), true),
            Some((7..9, 3, 3))
        );
        assert_eq!(
            find.step_closed(&rope, snapped_first, Some(&(3..5)), false),
            Some((1..3, 1, 3))
        );
        let snapped_last = Selection {
            anchor: 6,
            cursor: 9,
            drag_reveal: None,
        };
        assert_eq!(
            find.step_closed(&rope, snapped_last, Some(&(7..9)), true),
            Some((1..3, 1, 3))
        );
        assert_eq!(
            find.step_closed(&rope, snapped_last, Some(&(7..9)), false),
            Some((3..5, 2, 3))
        );
    }
}
