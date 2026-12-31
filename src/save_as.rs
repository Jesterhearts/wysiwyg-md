use std::fs;
use std::ops::Range;
use std::path::Path;
use std::path::PathBuf;

use unicode_segmentation::UnicodeSegmentation;

use crate::selection::word_delete_range;
use crate::selection::word_jump;
use crate::terminal::event::KeyCode;
use crate::terminal::event::KeyEvent;
use crate::terminal::event::KeyModifiers;

const DEFAULT_PATH: &str = "untitled.md";
const MAX_PATH_BYTES: usize = 4096;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PromptMode {
    #[default]
    SaveAs,
    Open,
}

#[derive(Debug, PartialEq)]
pub enum SavePromptOutcome {
    Stay,
    Closed,
    Submit(PathBuf),
    SubmitOpen(PathBuf),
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
    pub mode: PromptMode,
    pub path: &'a str,
    pub cursor: usize,
    pub selected: Range<usize>,
}

#[derive(Default)]
pub struct SavePrompt {
    open: bool,
    mode: PromptMode,
    path: String,
    anchor: usize,
    cursor: usize,
    completions: Vec<String>,
    completion_index: usize,
}

impl SavePrompt {
    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn view(&self) -> SavePromptView<'_> {
        SavePromptView {
            mode: self.mode,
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
        self.mode = PromptMode::SaveAs;
        self.clear_completions();
        if self.path.is_empty() {
            self.path = DEFAULT_PATH.into();
        }
        self.select_all();
    }

    pub fn open_save_as(
        &mut self,
        current: Option<&Path>,
    ) {
        self.open = true;
        self.mode = PromptMode::SaveAs;
        self.clear_completions();
        if let Some(path) = current {
            self.path = path.display().to_string();
        } else if self.path.is_empty() {
            self.path = DEFAULT_PATH.into();
        }
        self.select_all();
    }

    pub fn open_file(
        &mut self,
        dir: Option<&Path>,
    ) {
        self.open = true;
        self.mode = PromptMode::Open;
        self.clear_completions();
        self.path = match dir {
            Some(p) if !p.as_os_str().is_empty() && p != Path::new(".") => {
                let mut s = p.display().to_string();
                if !s.ends_with(std::path::MAIN_SEPARATOR) && !s.ends_with('/') {
                    s.push('/');
                }
                s
            }
            _ => String::new(),
        };
        self.cursor = self.path.len();
        self.anchor = self.cursor;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.clear_completions();
    }

    pub fn reset(&mut self) {
        self.open = false;
        self.mode = PromptMode::SaveAs;
        self.path.clear();
        self.anchor = 0;
        self.cursor = 0;
        self.clear_completions();
    }

    fn clear_completions(&mut self) {
        self.completions.clear();
        self.completion_index = 0;
    }

    fn complete_tab(&mut self) {
        if !self.completions.is_empty() {
            self.completion_index = (self.completion_index + 1) % self.completions.len();
            self.path = self.completions[self.completion_index].clone();
            self.cursor = self.path.len();
            self.anchor = self.cursor;
            return;
        }
        let candidates = path_candidates(&self.path);
        if candidates.is_empty() {
            return;
        }
        if candidates.len() == 1 {
            self.path = candidates[0].clone();
            self.cursor = self.path.len();
            self.anchor = self.cursor;
            return;
        }
        let lcp = longest_common_prefix(&candidates);
        if lcp.len() > self.path.len() {
            self.path = lcp;
            self.cursor = self.path.len();
            self.anchor = self.cursor;
            return;
        }
        self.completions = candidates;
        self.completion_index = 0;
        self.path = self.completions[0].clone();
        self.cursor = self.path.len();
        self.anchor = self.cursor;
    }

    pub fn handle_key(
        &mut self,
        key: KeyEvent,
    ) -> SavePromptKey {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if (alt && !ctrl && matches!(key.code, KeyCode::Char('s' | 'S')))
            || (!alt && !ctrl && key.code == KeyCode::F(12))
        {
            if self.mode == PromptMode::Open {
                self.close();
                return SavePromptKey::PassThrough;
            }
            self.select_all();
            return SavePromptKey::Handled(SavePromptOutcome::Stay);
        }
        if alt {
            return SavePromptKey::Handled(SavePromptOutcome::Stay);
        }
        match key.code {
            KeyCode::Esc => {
                self.close();
                SavePromptKey::Handled(SavePromptOutcome::Closed)
            }
            KeyCode::Char(
                'q' | 'w' | 'n' | 'N' | 'p' | 'P' | 'f' | 'F' | 'r' | 'R' | 't' | 'T',
            )
            | KeyCode::Tab
            | KeyCode::BackTab
            | KeyCode::PageUp
            | KeyCode::PageDown
                if ctrl =>
            {
                self.close();
                SavePromptKey::PassThrough
            }
            KeyCode::Char('o' | 'O') if ctrl && self.mode == PromptMode::SaveAs => {
                self.close();
                SavePromptKey::PassThrough
            }
            KeyCode::Char('s' | 'S') if ctrl && self.mode == PromptMode::Open => {
                self.close();
                SavePromptKey::PassThrough
            }
            KeyCode::Char('c' | 'C') if ctrl => SavePromptKey::Handled(SavePromptOutcome::Copy),
            KeyCode::Char('x' | 'X') if ctrl => SavePromptKey::Handled(SavePromptOutcome::Cut),
            KeyCode::Char('v' | 'V') if ctrl => SavePromptKey::Handled(SavePromptOutcome::Paste),
            KeyCode::Char('s' | 'S' | 'o' | 'O' | 'a' | 'A') if ctrl => {
                self.select_all();
                SavePromptKey::Handled(SavePromptOutcome::Stay)
            }
            KeyCode::Char('u' | 'U') if ctrl => {
                self.path.clear();
                self.anchor = 0;
                self.cursor = 0;
                self.clear_completions();
                SavePromptKey::Handled(SavePromptOutcome::Stay)
            }
            KeyCode::Tab if !ctrl => {
                self.complete_tab();
                SavePromptKey::Handled(SavePromptOutcome::Stay)
            }
            KeyCode::Enter if !ctrl => {
                if self.path.is_empty() {
                    return SavePromptKey::Handled(SavePromptOutcome::Stay);
                }
                let target = PathBuf::from(&self.path);
                let mode = self.mode;
                self.close();
                let outcome = match mode {
                    PromptMode::SaveAs => SavePromptOutcome::Submit(target),
                    PromptMode::Open => SavePromptOutcome::SubmitOpen(target),
                };
                SavePromptKey::Handled(outcome)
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
            KeyCode::Backspace => {
                let range = self.selected_range();
                if !range.is_empty() {
                    self.replace_path(range, "");
                } else if ctrl {
                    let delete = word_delete_range(&self.path, self.cursor, false);
                    if !delete.is_empty() {
                        self.replace_path(delete, "");
                    }
                } else if self.cursor > 0 {
                    let prev = self.previous_grapheme();
                    self.replace_path(prev..self.cursor, "");
                }
                SavePromptKey::Handled(SavePromptOutcome::Stay)
            }
            KeyCode::Delete => {
                let range = self.selected_range();
                if !range.is_empty() {
                    self.replace_path(range, "");
                } else if ctrl {
                    let delete = word_delete_range(&self.path, self.cursor, true);
                    if !delete.is_empty() {
                        self.replace_path(delete, "");
                    }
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
        self.clear_completions();
        let budget = MAX_PATH_BYTES.saturating_sub(self.path.len() - range.len());
        let insert = truncate_graphemes(insert, budget);
        self.path.replace_range(range.clone(), insert);
        let end = range.start + insert.len();
        self.cursor = snap_cursor(&self.path, end);
        self.anchor = self.cursor;
    }
}

fn path_candidates(input: &str) -> Vec<String> {
    let (dir_prefix, file_prefix) = match input.rfind(['/', '\\']) {
        Some(idx) => (&input[..=idx], &input[idx + 1..]),
        None => ("", input),
    };
    let dir = if dir_prefix.is_empty() {
        Path::new(".")
    } else {
        Path::new(dir_prefix)
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let show_hidden = file_prefix.starts_with('.');
    let mut matches = Vec::new();
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !show_hidden && name.starts_with('.') {
            continue;
        }
        if !name.starts_with(file_prefix) {
            continue;
        }
        let mut candidate = format!("{dir_prefix}{name}");
        if entry
            .file_type()
            .is_ok_and(|ft| ft.is_dir() || (ft.is_symlink() && entry.path().is_dir()))
        {
            candidate.push('/');
        }
        matches.push(candidate);
    }
    matches.sort();
    matches
}

fn longest_common_prefix(items: &[String]) -> String {
    let Some(first) = items.first() else {
        return String::new();
    };
    let mut end = first.len();
    for item in &items[1..] {
        end = first
            .char_indices()
            .zip(item.chars())
            .take_while(|&((_, a), b)| a == b)
            .last()
            .map_or(0, |((idx, ch), _)| idx + ch.len_utf8())
            .min(end);
    }
    first[..end].to_owned()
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

        // Ctrl-Backspace and Ctrl-Delete remove whole path words and respect
        // selections.
        prompt.handle_key(key(KeyCode::Char('u'), KeyModifiers::CONTROL));
        prompt.paste("notes/draft/report.md");
        assert_eq!(
            prompt.handle_key(key(KeyCode::Backspace, KeyModifiers::CONTROL)),
            SavePromptKey::Handled(SavePromptOutcome::Stay)
        );
        assert_eq!(prompt.view().path, "notes/draft/");
        assert_eq!(
            prompt.handle_key(key(KeyCode::Home, KeyModifiers::NONE)),
            SavePromptKey::Handled(SavePromptOutcome::Stay)
        );
        assert_eq!(
            prompt.handle_key(key(KeyCode::Delete, KeyModifiers::CONTROL)),
            SavePromptKey::Handled(SavePromptOutcome::Stay)
        );
        assert_eq!(prompt.view().path, "/draft/");
        assert_eq!(
            prompt.handle_key(key(KeyCode::Char('a'), KeyModifiers::CONTROL)),
            SavePromptKey::Handled(SavePromptOutcome::Stay)
        );
        assert_eq!(
            prompt.handle_key(key(KeyCode::Backspace, KeyModifiers::CONTROL)),
            SavePromptKey::Handled(SavePromptOutcome::Stay)
        );
        assert_eq!(prompt.view().path, "");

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

    #[cfg(unix)]
    #[test]
    fn path_completion_follows_directory_symlinks_and_appends_slash() {
        use crate::terminal::event::KeyEvent;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real_dir");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("note.md"), "hi").unwrap();
        let link = dir.path().join("link_dir");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let mut prompt = crate::save_as::SavePrompt::default();
        prompt.open_file(Some(dir.path()));
        prompt.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE));
        prompt.handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE));
        prompt.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        let expected_dir = format!("{}/", link.display());
        assert_eq!(prompt.view().path, expected_dir);
        prompt.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(prompt.view().path, format!("{expected_dir}note.md"));
    }
}
