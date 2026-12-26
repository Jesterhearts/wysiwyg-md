use std::ops::Range;
use std::path::PathBuf;

use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;
use unicode_segmentation::UnicodeSegmentation;

use crate::selection::word_jump;

const DEFAULT_PATH: &str = "untitled.md";
const MAX_PATH_BYTES: usize = 4096;

#[derive(Debug, PartialEq)]
pub enum SavePromptOutcome {
    Stay,
    Closed,
    Submit(PathBuf),
    Copy,
    Cut,
    Paste,
}

#[derive(Debug, PartialEq)]
pub enum SavePromptKey {
    Handled(SavePromptOutcome),
    PassThrough,
}

pub struct SavePromptView<'a> {
    pub path: &'a str,
    pub cursor: usize,
    pub selected: Range<usize>,
}

#[derive(Default)]
pub struct SavePrompt {
    open: bool,
    path: String,
    anchor: usize,
    cursor: usize,
}

impl SavePrompt {
    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn view(&self) -> SavePromptView<'_> {
        SavePromptView {
            path: &self.path,
            cursor: self.cursor,
            selected: self.selected_range(),
        }
    }

    pub fn selected_text(&self) -> Option<&str> {
        let range = self.selected_range();
        (!range.is_empty()).then(|| &self.path[range])
    }

    pub fn open(&mut self) {
        self.open = true;
        if self.path.is_empty() {
            self.path = DEFAULT_PATH.into();
        }
        self.select_all();
    }

    pub fn close(&mut self) {
        self.open = false;
    }

    pub fn reset(&mut self) {
        self.open = false;
        self.path.clear();
        self.anchor = 0;
        self.cursor = 0;
    }

    pub fn handle_key(
        &mut self,
        key: KeyEvent,
    ) -> SavePromptKey {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        match key.code {
            KeyCode::Esc => {
                self.close();
                SavePromptKey::Handled(SavePromptOutcome::Closed)
            }
            KeyCode::Char('q' | 'w' | 'n' | 'N' | 'p' | 'P' | 'f' | 'F' | 'r' | 'R')
            | KeyCode::Tab
            | KeyCode::BackTab
                if ctrl =>
            {
                self.close();
                SavePromptKey::PassThrough
            }
            KeyCode::Char('c' | 'C') if ctrl => SavePromptKey::Handled(SavePromptOutcome::Copy),
            KeyCode::Char('x' | 'X') if ctrl => SavePromptKey::Handled(SavePromptOutcome::Cut),
            KeyCode::Char('v' | 'V') if ctrl => SavePromptKey::Handled(SavePromptOutcome::Paste),
            KeyCode::Char('s' | 'S' | 'a' | 'A') if ctrl => {
                self.select_all();
                SavePromptKey::Handled(SavePromptOutcome::Stay)
            }
            KeyCode::Char('u' | 'U') if ctrl => {
                self.path.clear();
                self.anchor = 0;
                self.cursor = 0;
                SavePromptKey::Handled(SavePromptOutcome::Stay)
            }
            KeyCode::Enter if !ctrl => {
                if self.path.is_empty() {
                    return SavePromptKey::Handled(SavePromptOutcome::Stay);
                }
                let target = PathBuf::from(&self.path);
                self.close();
                SavePromptKey::Handled(SavePromptOutcome::Submit(target))
            }
            KeyCode::Left if ctrl => {
                self.move_to(word_jump(&self.path, self.cursor, false), shift);
                SavePromptKey::Handled(SavePromptOutcome::Stay)
            }
            KeyCode::Right if ctrl => {
                self.move_to(word_jump(&self.path, self.cursor, true), shift);
                SavePromptKey::Handled(SavePromptOutcome::Stay)
            }
            KeyCode::Left if !ctrl => {
                let range = self.selected_range();
                let target = if !shift && !range.is_empty() {
                    range.start
                } else {
                    self.previous_grapheme()
                };
                self.move_to(target, shift);
                SavePromptKey::Handled(SavePromptOutcome::Stay)
            }
            KeyCode::Right if !ctrl => {
                let range = self.selected_range();
                let target = if !shift && !range.is_empty() {
                    range.end
                } else {
                    self.next_grapheme()
                };
                self.move_to(target, shift);
                SavePromptKey::Handled(SavePromptOutcome::Stay)
            }
            KeyCode::Home => {
                self.move_to(0, shift);
                SavePromptKey::Handled(SavePromptOutcome::Stay)
            }
            KeyCode::End => {
                self.move_to(self.path.len(), shift);
                SavePromptKey::Handled(SavePromptOutcome::Stay)
            }
            KeyCode::Backspace if !ctrl => {
                let range = self.selected_range();
                if !range.is_empty() {
                    self.replace_path(range, "");
                } else if self.cursor > 0 {
                    let prev = self.previous_grapheme();
                    self.replace_path(prev..self.cursor, "");
                }
                SavePromptKey::Handled(SavePromptOutcome::Stay)
            }
            KeyCode::Delete if !ctrl => {
                let range = self.selected_range();
                if !range.is_empty() {
                    self.replace_path(range, "");
                } else if self.cursor < self.path.len() {
                    let next = self.next_grapheme();
                    self.replace_path(self.cursor..next, "");
                }
                SavePromptKey::Handled(SavePromptOutcome::Stay)
            }
            KeyCode::Char(c) if !ctrl && !c.is_control() => {
                let mut buf = [0u8; 4];
                let s = c.encode_utf8(&mut buf);
                self.replace_path(self.selected_range(), s);
                SavePromptKey::Handled(SavePromptOutcome::Stay)
            }
            _ => SavePromptKey::Handled(SavePromptOutcome::Stay),
        }
    }

    pub fn cut_selected(&mut self) -> Option<String> {
        let range = self.selected_range();
        if range.is_empty() {
            return None;
        }
        let cut = self.path[range.clone()].to_owned();
        self.replace_path(range, "");
        Some(cut)
    }

    pub fn paste(
        &mut self,
        value: &str,
    ) {
        let sanitized = sanitize_path_paste(value);
        if sanitized.is_empty() && self.selected_range().is_empty() {
            return;
        }
        self.replace_path(self.selected_range(), &sanitized);
    }

    fn selected_range(&self) -> Range<usize> {
        self.anchor.min(self.cursor)..self.anchor.max(self.cursor)
    }

    fn select_all(&mut self) {
        self.anchor = 0;
        self.cursor = self.path.len();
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
        self.path[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(i, _)| i)
    }

    fn next_grapheme(&self) -> usize {
        self.cursor
            + self.path[self.cursor..]
                .graphemes(true)
                .next()
                .map_or(0, str::len)
    }

    fn replace_path(
        &mut self,
        range: Range<usize>,
        insert: &str,
    ) {
        let budget = MAX_PATH_BYTES.saturating_sub(self.path.len() - range.len());
        let insert = truncate_graphemes(insert, budget);
        self.path.replace_range(range.clone(), insert);
        let end = range.start + insert.len();
        self.cursor = snap_cursor(&self.path, end);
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

fn sanitize_path_paste(value: &str) -> String {
    let mut result = String::with_capacity(value.len().min(MAX_PATH_BYTES));
    for grapheme in value.graphemes(true) {
        if grapheme.chars().any(char::is_control) {
            let clean: String = grapheme.chars().filter(|c| !c.is_control()).collect();
            if result.len() + clean.len() > MAX_PATH_BYTES {
                break;
            }
            result.push_str(&clean);
            continue;
        }
        if result.len() + grapheme.len() > MAX_PATH_BYTES {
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
    let mut cursor = unicode_segmentation::GraphemeCursor::new(offset, text.len(), true);
    if cursor.is_boundary(text, 0).expect("complete path") {
        offset
    } else {
        cursor
            .next_boundary(text, 0)
            .expect("complete path")
            .unwrap_or(text.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(
        code: KeyCode,
        modifiers: KeyModifiers,
    ) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn open_prefills_and_selects_default_and_reopen_remembers_last_path() {
        let mut prompt = SavePrompt::default();
        prompt.open();
        assert!(prompt.is_open());
        assert_eq!(prompt.view().path, "untitled.md");
        assert_eq!(prompt.view().selected, 0.."untitled.md".len());

        // Typing replaces the selected default.
        assert_eq!(
            prompt.handle_key(key(KeyCode::Char('n'), KeyModifiers::NONE)),
            SavePromptKey::Handled(SavePromptOutcome::Stay)
        );
        prompt.paste("otes.md\r\n");
        assert_eq!(prompt.view().path, "notes.md");

        // Esc closes without discarding the typed path.
        assert_eq!(
            prompt.handle_key(key(KeyCode::Esc, KeyModifiers::NONE)),
            SavePromptKey::Handled(SavePromptOutcome::Closed)
        );
        assert!(!prompt.is_open());

        prompt.open();
        assert_eq!(prompt.view().path, "notes.md");
        assert_eq!(prompt.view().selected, 0.."notes.md".len());
        assert_eq!(
            prompt.handle_key(key(KeyCode::Enter, KeyModifiers::NONE)),
            SavePromptKey::Handled(SavePromptOutcome::Submit(PathBuf::from("notes.md")))
        );
        assert!(!prompt.is_open());

        prompt.reset();
        prompt.open();
        assert_eq!(prompt.view().path, "untitled.md");
    }

    #[test]
    fn empty_submit_stays_open_and_editing_and_passthrough_keys_work() {
        let mut prompt = SavePrompt::default();
        prompt.open();
        assert_eq!(
            prompt.handle_key(key(KeyCode::Char('u'), KeyModifiers::CONTROL)),
            SavePromptKey::Handled(SavePromptOutcome::Stay)
        );
        assert_eq!(prompt.view().path, "");
        assert_eq!(
            prompt.handle_key(key(KeyCode::Enter, KeyModifiers::NONE)),
            SavePromptKey::Handled(SavePromptOutcome::Stay)
        );
        assert!(prompt.is_open());

        prompt.paste("dir/my\x00file\n.md");
        assert_eq!(prompt.view().path, "dir/myfile.md");

        assert_eq!(
            prompt.handle_key(key(KeyCode::Left, KeyModifiers::CONTROL)),
            SavePromptKey::Handled(SavePromptOutcome::Stay)
        );
        assert_eq!(
            prompt.handle_key(key(KeyCode::Backspace, KeyModifiers::NONE)),
            SavePromptKey::Handled(SavePromptOutcome::Stay)
        );
        assert_eq!(prompt.view().path, "dirmyfile.md");

        for code in [
            KeyCode::Char('q'),
            KeyCode::Char('w'),
            KeyCode::Char('n'),
            KeyCode::Char('p'),
            KeyCode::Char('f'),
            KeyCode::Char('r'),
            KeyCode::Tab,
            KeyCode::BackTab,
        ] {
            prompt.open();
            assert_eq!(
                prompt.handle_key(key(code, KeyModifiers::CONTROL)),
                SavePromptKey::PassThrough
            );
            assert!(!prompt.is_open());
        }
    }

    #[test]
    fn paste_and_typing_cap_path_length_on_grapheme_boundary() {
        let mut prompt = SavePrompt::default();
        prompt.open();
        let long = "界".repeat(MAX_PATH_BYTES);
        prompt.paste(&long);
        assert!(prompt.view().path.len() <= MAX_PATH_BYTES);
        assert!(prompt.view().path.len() >= MAX_PATH_BYTES - 3);
        assert_eq!(
            prompt.handle_key(key(KeyCode::Char('x'), KeyModifiers::NONE)),
            SavePromptKey::Handled(SavePromptOutcome::Stay)
        );
        assert!(prompt.view().path.len() <= MAX_PATH_BYTES);
    }
}
