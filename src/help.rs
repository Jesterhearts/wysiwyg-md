use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::terminal::event::KeyCode;
use crate::terminal::event::KeyEvent;
use crate::terminal::event::KeyModifiers;

/// Minimum terminal width to lay out the shortcut sections in two columns.
const TWO_COLUMN_MIN_WIDTH: u16 = 100;

/// Minimum column width to place key labels beside descriptions instead of
/// stacking them vertically.
const SIDE_BY_SIDE_MIN_WIDTH: usize = 36;

/// Number of lines scrolled by a single mouse wheel step.
pub const WHEEL_SCROLL_LINES: i32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shortcut {
    pub keys: &'static str,
    pub action: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Section {
    pub title: &'static str,
    pub items: &'static [Shortcut],
}

pub const SECTIONS: &[Section] = &[
    Section {
        title: "Files and Tabs",
        items: &[
            Shortcut {
                keys: "Ctrl-T",
                action: "Open a new untitled tab",
            },
            Shortcut {
                keys: "Ctrl-O",
                action: "Open a file, or confirm overwrite",
            },
            Shortcut {
                keys: "Ctrl-S",
                action: "Save current file (prompts if unnamed)",
            },
            Shortcut {
                keys: "Ctrl-Shift-S",
                action: "Save as (fallback: Alt-S or F12)",
            },
            Shortcut {
                keys: "Ctrl-R",
                action: "Reload file and refresh images",
            },
            Shortcut {
                keys: "Ctrl-D (conflict)",
                action: "Open interactive diff and merge view",
            },
            Shortcut {
                keys: "Ctrl-N / Ctrl-Tab",
                action: "Next tab (or Ctrl-PgDn)",
            },
            Shortcut {
                keys: "Ctrl-Shift-Tab",
                action: "Previous tab (or Ctrl-PgUp)",
            },
            Shortcut {
                keys: "Ctrl-W",
                action: "Close tab (repeat to discard edits)",
            },
            Shortcut {
                keys: "Ctrl-Q",
                action: "Quit editor (repeat to discard edits)",
            },
        ],
    },
    Section {
        title: "Editing and Clipboard",
        items: &[
            Shortcut {
                keys: "Ctrl-Z",
                action: "Undo",
            },
            Shortcut {
                keys: "Ctrl-Y / Ctrl-Shift-Z",
                action: "Redo",
            },
            Shortcut {
                keys: "Ctrl-C",
                action: "Copy selection (also works in bars)",
            },
            Shortcut {
                keys: "Ctrl-X",
                action: "Cut selection (also works in bars)",
            },
            Shortcut {
                keys: "Ctrl-V",
                action: "Paste (also works in bars)",
            },
            Shortcut {
                keys: "Ctrl-A",
                action: "Select all text",
            },
            Shortcut {
                keys: "Esc",
                action: "Clear selection, or close bar/palette/help",
            },
            Shortcut {
                keys: "Ctrl-Backspace / Del",
                action: "Delete word backward or forward",
            },
            Shortcut {
                keys: "Enter",
                action: "New line (continues lists and quotes)",
            },
            Shortcut {
                keys: "Tab / Shift-Tab",
                action: "Indent or outdent list items",
            },
            Shortcut {
                keys: "F6",
                action: "Toggle sidebar",
            },
            Shortcut {
                keys: "F7",
                action: "Toggle spellcheck",
            },
            Shortcut {
                keys: "F8",
                action: "Toggle centered prose mode",
            },
            Shortcut {
                keys: "Alt-.",
                action: "Spelling suggestions at cursor",
            },
        ],
    },
    Section {
        title: "Markdown Formatting",
        items: &[
            Shortcut {
                keys: "Ctrl-B",
                action: "Toggle bold (**text**)",
            },
            Shortcut {
                keys: "Ctrl-I / Alt-I",
                action: "Toggle italic (*text*)",
            },
            Shortcut {
                keys: "Ctrl-E",
                action: "Toggle inline code (`code`)",
            },
            Shortcut {
                keys: "Ctrl-K",
                action: "Insert or wrap a link",
            },
            Shortcut {
                keys: "Ctrl-1..6 / Alt-1..6",
                action: "Toggle heading level 1 to 6",
            },
            Shortcut {
                keys: "Space",
                action: "Toggle task checkbox or section",
            },
            Shortcut {
                keys: "Enter",
                action: "Toggle collapsible section on header",
            },
            Shortcut {
                keys: "Right",
                action: "Edit raw tags on open section header",
            },
        ],
    },
    Section {
        title: "Navigation",
        items: &[
            Shortcut {
                keys: "Arrows",
                action: "Move cursor (hold Shift to select)",
            },
            Shortcut {
                keys: "Ctrl-Left / Right",
                action: "Jump by word (hold Shift to select)",
            },
            Shortcut {
                keys: "Home / End",
                action: "Start or end of displayed row",
            },
            Shortcut {
                keys: "PgUp / PgDn",
                action: "Move up or down one page",
            },
            Shortcut {
                keys: "Ctrl-Home / End",
                action: "Jump to start or end of file",
            },
            Shortcut {
                keys: "Alt-Left / Right",
                action: "Go back or forward in jump history",
            },
        ],
    },
    Section {
        title: "Find, Replace, and Prompts",
        items: &[
            Shortcut {
                keys: "Ctrl-P",
                action: "Open command palette",
            },
            Shortcut {
                keys: "Ctrl-F",
                action: "Open Find bar",
            },
            Shortcut {
                keys: "Ctrl-H",
                action: "Open Find and Replace bar",
            },
            Shortcut {
                keys: "Enter / Down / F3",
                action: "Jump to next match (F3 works closed)",
            },
            Shortcut {
                keys: "Up / Shift-Enter / Shift-F3",
                action: "Jump to previous match",
            },
            Shortcut {
                keys: "Tab",
                action: "Switch Find/Replace, or complete path",
            },
            Shortcut {
                keys: "Enter (Replace)",
                action: "Replace current match",
            },
            Shortcut {
                keys: "Ctrl-L",
                action: "Replace all matches",
            },
            Shortcut {
                keys: "Ctrl-T (Find)",
                action: "Toggle case-sensitive search",
            },
            Shortcut {
                keys: "Ctrl-U (Bar)",
                action: "Clear active input field",
            },
        ],
    },
    Section {
        title: "Mouse",
        items: &[
            Shortcut {
                keys: "Click",
                action: "Place cursor, follow link, toggle item",
            },
            Shortcut {
                keys: "Right-Click",
                action: "Context menu (selection, spelling, or general)",
            },
            Shortcut {
                keys: "Shift-Click",
                action: "Select between cursor and clicked cell",
            },
            Shortcut {
                keys: "Alt-Click",
                action: "Edit link, checkbox, or section tags",
            },
            Shortcut {
                keys: "Ctrl-Click",
                action: "Open link in new tab, or open image",
            },
            Shortcut {
                keys: "Double / Triple-Click",
                action: "Select word or image / paragraph, list item, or cell",
            },
            Shortcut {
                keys: "Drag",
                action: "Select text (by word after double-click; edge-drag scrolls)",
            },
            Shortcut {
                keys: "Scroll wheel",
                action: "Scroll document or help pane",
            },
            Shortcut {
                keys: "Back / Forward",
                action: "Go back or forward in jump history",
            },
        ],
    },
    Section {
        title: "Help Pane",
        items: &[
            Shortcut {
                keys: "F1",
                action: "Open or close this help pane",
            },
            Shortcut {
                keys: "Esc / q",
                action: "Close this help pane",
            },
            Shortcut {
                keys: "Up / Down / j / k",
                action: "Scroll up or down one line",
            },
            Shortcut {
                keys: "PgUp / PgDn / Space",
                action: "Scroll up or down one page",
            },
            Shortcut {
                keys: "Home / End / g / G",
                action: "Jump to top or bottom",
            },
        ],
    },
    Section {
        title: "Diff and Merge View",
        items: &[
            Shortcut {
                keys: "Tab / n / Shift-Tab / p",
                action: "Next or previous diff hunk",
            },
            Shortcut {
                keys: "1-4 / ! / @",
                action: "Pick Buffer, Disk, or Both (all: ! / @)",
            },
            Shortcut {
                keys: "Click / Right-Click",
                action: "Pick side or open 4-option hunk menu",
            },
            Shortcut {
                keys: "[ / ] / f / F",
                action: "Select or toggle collapsed folds",
            },
            Shortcut {
                keys: "Enter / P / B / Esc",
                action: "Preview, back to diff, or cancel",
            },
            Shortcut {
                keys: "Ctrl-S / A",
                action: "Apply and save, or apply to buffer",
            },
        ],
    },
];

/// Section indices placed in the left and right columns in two-column mode.
const LEFT_COLUMN_SECTIONS: &[usize] = &[0, 1, 2];
const RIGHT_COLUMN_SECTIONS: &[usize] = &[3, 4, 5, 6, 7];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum HelpState {
    #[default]
    Closed,
    Open {
        scroll: usize,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HelpKey {
    Handled,
    PassThrough,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpanKind {
    Plain,
    Heading,
    Rule,
    Key,
    Description,
    Separator,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelpSpan {
    pub text: String,
    pub kind: SpanKind,
}

impl HelpSpan {
    fn new(
        text: impl Into<String>,
        kind: SpanKind,
    ) -> Self {
        Self {
            text: text.into(),
            kind,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelpRow {
    pub spans: Vec<HelpSpan>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelpView {
    pub rows: Vec<HelpRow>,
    pub scroll: usize,
    pub visible_rows: usize,
    pub total_rows: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HelpPane {
    state: HelpState,
}

impl HelpPane {
    pub fn is_open(&self) -> bool {
        matches!(self.state, HelpState::Open { .. })
    }

    pub fn open(&mut self) {
        self.state = HelpState::Open { scroll: 0 };
    }

    pub fn close(&mut self) {
        self.state = HelpState::Closed;
    }

    #[cfg(test)]
    pub fn scroll(&self) -> usize {
        match self.state {
            HelpState::Closed => 0,
            HelpState::Open { scroll } => scroll,
        }
    }

    pub fn handle_key(
        &mut self,
        key: KeyEvent,
        width: u16,
        height: u16,
    ) -> HelpKey {
        if !self.is_open() {
            return HelpKey::PassThrough;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::F(1) if !ctrl && !alt => {
                self.close();
                HelpKey::Handled
            }
            KeyCode::Esc => {
                self.close();
                HelpKey::Handled
            }
            KeyCode::Char('q' | 'Q') if !ctrl && !alt => {
                self.close();
                HelpKey::Handled
            }
            KeyCode::Char('q' | 'Q' | 'p' | 'P') if ctrl && !alt => {
                self.close();
                HelpKey::PassThrough
            }
            KeyCode::Up | KeyCode::Char('k') if !ctrl && !alt => {
                self.scroll_by(-1, width, height);
                HelpKey::Handled
            }
            KeyCode::Down | KeyCode::Char('j') if !ctrl && !alt => {
                self.scroll_by(1, width, height);
                HelpKey::Handled
            }
            KeyCode::PageUp if !ctrl && !alt => {
                self.scroll_by(-page_step(height), width, height);
                HelpKey::Handled
            }
            KeyCode::PageDown if !ctrl && !alt => {
                self.scroll_by(page_step(height), width, height);
                HelpKey::Handled
            }
            KeyCode::Char('b') if !ctrl && !alt => {
                self.scroll_by(-page_step(height), width, height);
                HelpKey::Handled
            }
            KeyCode::Char(' ') if !ctrl && !alt => {
                self.scroll_by(page_step(height), width, height);
                HelpKey::Handled
            }
            KeyCode::Char('u' | 'U') if ctrl && !alt => {
                self.scroll_by(-page_step(height), width, height);
                HelpKey::Handled
            }
            KeyCode::Char('d' | 'D') if ctrl && !alt => {
                self.scroll_by(page_step(height), width, height);
                HelpKey::Handled
            }
            KeyCode::Home if !alt => {
                self.scroll_to(0, width, height);
                HelpKey::Handled
            }
            KeyCode::End if !alt => {
                let max = max_scroll(width, height);
                self.scroll_to(max, width, height);
                HelpKey::Handled
            }
            KeyCode::Char('g') if !ctrl && !alt => {
                self.scroll_to(0, width, height);
                HelpKey::Handled
            }
            KeyCode::Char('G') if !ctrl && !alt => {
                let max = max_scroll(width, height);
                self.scroll_to(max, width, height);
                HelpKey::Handled
            }
            _ => HelpKey::Handled,
        }
    }

    pub fn scroll_by(
        &mut self,
        delta: i32,
        width: u16,
        height: u16,
    ) {
        let HelpState::Open { scroll } = &mut self.state else {
            return;
        };
        let max = max_scroll(width, height);
        // Clamp before stepping so scrolling up after a resize moves right
        // away.
        let current = (*scroll).min(max);
        let step = usize::try_from(delta.unsigned_abs()).unwrap_or(usize::MAX);
        *scroll = if delta < 0 {
            current.saturating_sub(step)
        } else {
            current.saturating_add(step).min(max)
        };
    }

    fn scroll_to(
        &mut self,
        target: usize,
        width: u16,
        height: u16,
    ) {
        let HelpState::Open { scroll } = &mut self.state else {
            return;
        };
        *scroll = target.min(max_scroll(width, height));
    }

    pub fn view(
        &self,
        width: u16,
        height: u16,
    ) -> HelpView {
        let all_rows = layout_rows(width);
        let total_rows = all_rows.len();
        let visible_rows = usize::from(body_height(height));
        let max = total_rows.saturating_sub(visible_rows);
        let scroll = match self.state {
            HelpState::Closed => 0,
            HelpState::Open { scroll } => scroll.min(max),
        };
        let end = scroll.saturating_add(visible_rows).min(total_rows);
        HelpView {
            rows: all_rows[scroll..end].to_vec(),
            scroll,
            visible_rows,
            total_rows,
        }
    }
}

pub fn body_height(screen_height: u16) -> u16 {
    screen_height.saturating_sub(2)
}

fn page_step(screen_height: u16) -> i32 {
    i32::from(body_height(screen_height).saturating_sub(1).max(1))
}

fn max_scroll(
    width: u16,
    height: u16,
) -> usize {
    let total = layout_rows(width).len();
    total.saturating_sub(usize::from(body_height(height)))
}

struct ColumnLine {
    spans: Vec<HelpSpan>,
    width: usize,
}

impl ColumnLine {
    fn empty() -> Self {
        Self {
            spans: Vec::new(),
            width: 0,
        }
    }
}

pub fn layout_rows(width: u16) -> Vec<HelpRow> {
    let total_width = usize::from(width);
    if total_width == 0 {
        return Vec::new();
    }
    if width >= TWO_COLUMN_MIN_WIDTH {
        layout_two_columns(total_width)
    } else {
        layout_single_column(total_width)
    }
}

fn layout_two_columns(total_width: usize) -> Vec<HelpRow> {
    let pad = 1;
    let gutter = 3; // " │ "
    let inner = total_width.saturating_sub(pad * 2 + gutter);
    let left_width = inner / 2;
    let right_width = inner - left_width;

    let left_sections: Vec<&Section> = LEFT_COLUMN_SECTIONS
        .iter()
        .map(|&index| &SECTIONS[index])
        .collect();
    let right_sections: Vec<&Section> = RIGHT_COLUMN_SECTIONS
        .iter()
        .map(|&index| &SECTIONS[index])
        .collect();

    let left = layout_column(&left_sections, left_width);
    let right = layout_column(&right_sections, right_width);
    let line_count = left.len().max(right.len());

    let mut rows = Vec::with_capacity(line_count);
    for i in 0..line_count {
        let mut spans = Vec::new();
        spans.push(HelpSpan::new(" ", SpanKind::Plain));
        if let Some(line) = left.get(i) {
            spans.extend(line.spans.iter().cloned());
            let gap = left_width.saturating_sub(line.width);
            if gap > 0 {
                spans.push(HelpSpan::new(" ".repeat(gap), SpanKind::Plain));
            }
        } else {
            spans.push(HelpSpan::new(" ".repeat(left_width), SpanKind::Plain));
        }
        spans.push(HelpSpan::new(" ", SpanKind::Plain));
        spans.push(HelpSpan::new("│", SpanKind::Separator));
        spans.push(HelpSpan::new(" ", SpanKind::Plain));
        if let Some(line) = right.get(i) {
            spans.extend(line.spans.iter().cloned());
        }
        rows.push(HelpRow { spans });
    }
    rows
}

fn layout_single_column(total_width: usize) -> Vec<HelpRow> {
    let pad = usize::from(total_width >= 10);
    let col_width = total_width.saturating_sub(pad * 2).max(1);
    let sections: Vec<&Section> = SECTIONS.iter().collect();
    let lines = layout_column(&sections, col_width);
    lines
        .into_iter()
        .map(|line| {
            let mut spans = Vec::new();
            if pad > 0 && !line.spans.is_empty() {
                spans.push(HelpSpan::new(" ".repeat(pad), SpanKind::Plain));
            }
            spans.extend(line.spans);
            HelpRow { spans }
        })
        .collect()
}

fn layout_column(
    sections: &[&Section],
    col_width: usize,
) -> Vec<ColumnLine> {
    if col_width == 0 {
        return Vec::new();
    }

    let mut lines = Vec::new();
    for (index, section) in sections.iter().enumerate() {
        if index > 0 {
            lines.push(ColumnLine::empty());
        }
        let key_col_width = if col_width >= SIDE_BY_SIDE_MIN_WIDTH {
            let longest_key = section
                .items
                .iter()
                .map(|item| item.keys.width())
                .max()
                .unwrap_or(0);
            longest_key.min(col_width / 2).max(12)
        } else {
            0
        };
        for title_line in wrap_text(section.title, col_width) {
            let width = title_line.width();
            lines.push(ColumnLine {
                spans: vec![HelpSpan::new(title_line, SpanKind::Heading)],
                width,
            });
        }
        lines.push(ColumnLine {
            spans: vec![HelpSpan::new("─".repeat(col_width), SpanKind::Rule)],
            width: col_width,
        });
        for item in section.items {
            append_shortcut(&mut lines, item, col_width, key_col_width);
        }
    }
    lines
}

fn append_shortcut(
    lines: &mut Vec<ColumnLine>,
    item: &Shortcut,
    col_width: usize,
    key_col_width: usize,
) {
    let key_width = item.keys.width();
    let gap = 2;
    if key_col_width > 0 && key_width <= key_col_width && key_col_width + gap < col_width {
        let desc_width = col_width - key_col_width - gap;
        let desc_lines = wrap_text(item.action, desc_width);
        let padding = " ".repeat(key_col_width - key_width + gap);
        let indent = " ".repeat(key_col_width + gap);
        for (idx, desc) in desc_lines.into_iter().enumerate() {
            let desc_w = desc.width();
            if idx == 0 {
                lines.push(ColumnLine {
                    spans: vec![
                        HelpSpan::new(item.keys, SpanKind::Key),
                        HelpSpan::new(padding.clone(), SpanKind::Plain),
                        HelpSpan::new(desc, SpanKind::Description),
                    ],
                    width: key_col_width + gap + desc_w,
                });
            } else {
                lines.push(ColumnLine {
                    spans: vec![
                        HelpSpan::new(indent.clone(), SpanKind::Plain),
                        HelpSpan::new(desc, SpanKind::Description),
                    ],
                    width: key_col_width + gap + desc_w,
                });
            }
        }
        return;
    }

    for key_line in wrap_text(item.keys, col_width) {
        let width = key_line.width();
        lines.push(ColumnLine {
            spans: vec![HelpSpan::new(key_line, SpanKind::Key)],
            width,
        });
    }
    let indent_width = if col_width >= 6 { 2 } else { 0 };
    let desc_width = col_width.saturating_sub(indent_width).max(1);
    let indent = " ".repeat(indent_width);
    for desc in wrap_text(item.action, desc_width) {
        let desc_w = desc.width();
        let mut spans = Vec::new();
        if indent_width > 0 {
            spans.push(HelpSpan::new(indent.clone(), SpanKind::Plain));
        }
        spans.push(HelpSpan::new(desc, SpanKind::Description));
        lines.push(ColumnLine {
            spans,
            width: indent_width + desc_w,
        });
    }
}

fn wrap_text(
    text: &str,
    max_width: usize,
) -> Vec<String> {
    if max_width == 0 {
        return Vec::new();
    }
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut current_width = 0;

    for word in text.split_whitespace() {
        let word_width = word.width();
        if current.is_empty() {
            if word_width <= max_width {
                current.push_str(word);
                current_width = word_width;
            } else {
                push_split_word(
                    &mut lines,
                    &mut current,
                    &mut current_width,
                    word,
                    max_width,
                );
            }
        } else if current_width + 1 + word_width <= max_width {
            current.push(' ');
            current.push_str(word);
            current_width += 1 + word_width;
        } else {
            lines.push(std::mem::take(&mut current));
            current_width = 0;
            if word_width <= max_width {
                current.push_str(word);
                current_width = word_width;
            } else {
                push_split_word(
                    &mut lines,
                    &mut current,
                    &mut current_width,
                    word,
                    max_width,
                );
            }
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

fn push_split_word(
    lines: &mut Vec<String>,
    current: &mut String,
    current_width: &mut usize,
    word: &str,
    max_width: usize,
) {
    for grapheme in word.graphemes(true) {
        let w = grapheme.width();
        if *current_width > 0 && *current_width + w > max_width {
            lines.push(std::mem::take(current));
            *current_width = 0;
        }
        current.push_str(grapheme);
        *current_width += w;
    }
}

#[cfg(test)]
mod tests {
    use unicode_width::UnicodeWidthStr;

    use super::HelpKey;
    use super::HelpPane;
    use super::LEFT_COLUMN_SECTIONS;
    use super::RIGHT_COLUMN_SECTIONS;
    use super::SECTIONS;
    use super::TWO_COLUMN_MIN_WIDTH;
    use super::layout_rows;
    use crate::terminal::event::KeyCode;
    use crate::terminal::event::KeyEvent;
    use crate::terminal::event::KeyModifiers;

    fn key(
        code: KeyCode,
        modifiers: KeyModifiers,
    ) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn sections_cover_all_two_column_indices_and_use_ascii_text() {
        let mut seen = vec![false; SECTIONS.len()];
        for &idx in LEFT_COLUMN_SECTIONS.iter().chain(RIGHT_COLUMN_SECTIONS) {
            assert!(!seen[idx], "duplicate section index {idx}");
            seen[idx] = true;
        }
        assert!(
            seen.into_iter().all(|present| present),
            "every section must appear in two-column layout"
        );
        for section in SECTIONS {
            assert!(section.title.is_ascii());
            assert!(!section.items.is_empty());
            for item in section.items {
                assert!(item.keys.is_ascii());
                assert!(item.action.is_ascii());
            }
        }
    }

    #[test]
    fn layout_rows_respect_width_bounds_from_zero_to_wide() {
        assert!(layout_rows(0).is_empty());
        for width in 1..=140 {
            let rows = layout_rows(width);
            assert!(!rows.is_empty(), "expected rows for width {width}");
            for row in &rows {
                let row_width: usize = row.spans.iter().map(|s| s.text.width()).sum();
                assert!(
                    row_width <= usize::from(width),
                    "row width {row_width} exceeds {width}"
                );
            }
        }
        let single_len = layout_rows(TWO_COLUMN_MIN_WIDTH - 1).len();
        let double_len = layout_rows(TWO_COLUMN_MIN_WIDTH).len();
        assert!(
            double_len < single_len,
            "two-column layout ({double_len}) should be shorter than single-column ({single_len})"
        );
    }

    #[test]
    fn help_pane_scrolls_clamps_on_resize_and_closes_on_f1_esc_q_or_ctrl_q() {
        let mut pane = HelpPane::default();
        assert!(!pane.is_open());
        pane.open();
        assert!(pane.is_open());
        assert_eq!(pane.scroll(), 0);

        // Down/Up/PageDown/PageUp/End/Home navigate within clamped bounds.
        assert_eq!(
            pane.handle_key(key(KeyCode::Down, KeyModifiers::NONE), 80, 12),
            HelpKey::Handled
        );
        assert_eq!(pane.scroll(), 1);
        assert_eq!(
            pane.handle_key(key(KeyCode::Up, KeyModifiers::NONE), 80, 12),
            HelpKey::Handled
        );
        assert_eq!(pane.scroll(), 0);
        assert_eq!(
            pane.handle_key(key(KeyCode::PageDown, KeyModifiers::NONE), 80, 12),
            HelpKey::Handled
        );
        assert_eq!(pane.scroll(), 9);
        assert_eq!(
            pane.handle_key(key(KeyCode::End, KeyModifiers::NONE), 80, 12),
            HelpKey::Handled
        );
        let bottom = pane.scroll();
        assert!(bottom > 9);

        // Shrinking the scrollable range via resize clamps the rendered view,
        // and pressing Up steps up immediately from the clamped bottom.
        let taller_view = pane.view(120, 30);
        let taller_max = taller_view
            .total_rows
            .saturating_sub(taller_view.visible_rows);
        assert_eq!(taller_view.scroll, taller_max);
        pane.handle_key(key(KeyCode::Up, KeyModifiers::NONE), 120, 30);
        assert_eq!(pane.scroll(), taller_max.saturating_sub(1));

        // Unrelated editing keys stay modal and do not pass through.
        assert_eq!(
            pane.handle_key(key(KeyCode::Char('b'), KeyModifiers::CONTROL), 80, 12),
            HelpKey::Handled
        );
        assert!(pane.is_open());

        // F1, Esc, and q close the pane; reopening resets scroll to 0.
        for close_key in [
            key(KeyCode::F(1), KeyModifiers::NONE),
            key(KeyCode::Esc, KeyModifiers::NONE),
            key(KeyCode::Char('q'), KeyModifiers::NONE),
        ] {
            pane.open();
            pane.handle_key(key(KeyCode::Down, KeyModifiers::NONE), 80, 12);
            assert_eq!(pane.scroll(), 1);
            assert_eq!(pane.handle_key(close_key, 80, 12), HelpKey::Handled);
            assert!(!pane.is_open());
            pane.open();
            assert_eq!(pane.scroll(), 0);
        }

        // Ctrl-Q closes the help pane and passes through so quit runs normally.
        assert_eq!(
            pane.handle_key(key(KeyCode::Char('q'), KeyModifiers::CONTROL), 80, 12),
            HelpKey::PassThrough
        );
        assert!(!pane.is_open());
    }
}
