use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::Line;
use super::Span;
use super::grapheme_cell_width;
use super::text_cell_width;
use crate::find::FindMode;
use crate::find::FindView;
use crate::layout::printable;
use crate::save_as::PromptMode;
use crate::save_as::SavePromptView;
use crate::style::Style;
use crate::tabs::Tab;
#[cfg(test)]
use crate::theme::DEFAULT_THEME;
use crate::theme::Theme;

#[derive(Default)]
pub(crate) struct TabBar {
    pub first: usize,
    left_arrow: bool,
    pub(super) line: Line,
    pub(super) right_arrow: Option<u16>,
}

impl TabBar {
    #[cfg(test)]
    pub fn new(
        tabs: &[Tab],
        active: usize,
        first_visible: Option<usize>,
        width: u16,
        height: u16,
    ) -> Self {
        Self::new_with_theme(tabs, active, first_visible, width, height, &DEFAULT_THEME)
    }

    pub fn new_with_theme(
        tabs: &[Tab],
        active: usize,
        first_visible: Option<usize>,
        width: u16,
        height: u16,
        theme: &Theme,
    ) -> Self {
        if tabs.len() < 2 || height < 3 || width == 0 {
            return Self::default();
        }
        let bar_style = theme.tab_bar_style();
        let inactive_style = theme.tab_inactive_style();
        let active_style = theme.ui.tab_active.layer_over(inactive_style);
        // Manual scrolling pins the first label. Otherwise keep the active file
        // visible.
        let anchor = first_visible.unwrap_or(active);
        let arrow = usize::from(width >= 3);
        let right = if anchor + 1 < tabs.len() { arrow } else { 0 };
        let left = if anchor > 0 { arrow } else { 0 };
        let width = usize::from(width);
        let limit = if width < 12 {
            width - left - right
        } else {
            (width / 2).min(32)
        };
        let current = tab_label(&tabs[anchor], limit, inactive_style);
        let mut remaining = width - current.width();
        let mut labels = vec![current];
        let mut first = anchor;
        for index in (first_visible.unwrap_or(0)..anchor).rev() {
            let label = tab_label(&tabs[index], limit, inactive_style);
            let reserve = right + if index > 0 { arrow } else { 0 };
            if label.width() + reserve > remaining {
                break;
            }
            remaining -= label.width();
            labels.push(label);
            first = index;
        }
        let left_arrow = first > 0 && arrow != 0;
        if left_arrow {
            labels.push(Span::styled("<", bar_style.bold()));
            remaining -= 1;
        }
        labels.reverse();
        let mut right_arrow = None;
        for (index, tab) in tabs.iter().enumerate().skip(anchor + 1) {
            let label = tab_label(tab, limit, inactive_style);
            let reserve = if index + 1 < tabs.len() { arrow } else { 0 };
            if label.width() + reserve > remaining {
                right_arrow = (arrow != 0).then_some((width - 1) as u16);
                break;
            }
            remaining -= label.width();
            labels.push(label);
        }
        if active >= first
            && let Some(label) = labels.get_mut(active - first + usize::from(left_arrow))
        {
            label.style = active_style;
        }
        Self {
            first,
            left_arrow,
            line: Line::from(labels),
            right_arrow,
        }
    }

    pub fn height(&self) -> u16 {
        u16::from(!self.line.spans.is_empty())
    }

    pub fn scroll_target(
        &self,
        column: u16,
    ) -> Option<usize> {
        if self.left_arrow && column == 0 {
            return Some(self.first - 1);
        }
        (self.right_arrow == Some(column)).then_some(self.first + 1)
    }

    pub fn hit(
        &self,
        column: u16,
    ) -> Option<usize> {
        let start = usize::from(self.left_arrow);
        let mut x = usize::from(column).checked_sub(start)?;
        for (offset, span) in self.line.spans[start..].iter().enumerate() {
            if x < span.width() {
                return Some(self.first + offset);
            }
            x -= span.width();
        }
        None
    }
}

fn tab_label(
    tab: &Tab,
    limit: usize,
    style: Style,
) -> Span {
    let name = tab.label();
    let name: String = name.chars().filter(|c| !c.is_control()).collect();
    let mut label = String::new();
    if tab.document.dirty() {
        label.push('*');
    } else if limit >= 4 {
        label.push(' ');
    }
    let padding = usize::from(limit >= 4);
    let available = limit - label.len() - padding;
    if text_cell_width(&name) <= available {
        label.push_str(&name);
    } else if available > 0 {
        let mut remaining = available - 1;
        for glyph in name.graphemes(true) {
            let w = usize::from(grapheme_cell_width(glyph));
            if w > remaining {
                break;
            }
            label.push_str(glyph);
            remaining -= w;
        }
        label.push('…');
    }
    if padding > 0 {
        label.push(' ');
    }
    Span::styled(label, style)
}

pub(crate) struct FindBar {
    pub(super) line: Line,
    pub(super) replace_line: Option<Line>,
    pub cursor_x: Option<u16>,
    pub(super) cursor_on_replace: bool,
}

impl FindBar {
    #[cfg(test)]
    pub fn new(
        view: &FindView<'_>,
        width: u16,
        max_rows: u16,
    ) -> Self {
        Self::new_with_theme(view, width, max_rows, &DEFAULT_THEME)
    }

    pub fn new_with_theme(
        view: &FindView<'_>,
        width: u16,
        max_rows: u16,
        theme: &Theme,
    ) -> Self {
        let total_width = usize::from(width);
        let full_prefix = if view.case_sensitive {
            " Find [Aa]: "
        } else {
            " Find: "
        };
        let prefix = if total_width >= full_prefix.width() + 5 {
            full_prefix
        } else if view.case_sensitive && total_width >= 8 {
            "[Aa]/"
        } else if total_width >= 3 {
            "/"
        } else {
            ""
        };
        let hints = if view.replace.is_some() {
            "  |  Tab Replace  ^T Case  Esc Close"
        } else {
            "  |  Enter Next  Up/Down Match  ^T Case  Esc Close"
        };
        let query_focused = view.mode != FindMode::ReplaceValue;
        let query_selected = if query_focused {
            view.selected.clone()
        } else {
            0..0
        };
        let (query_line, query_cursor_x) = build_input_bar(
            prefix,
            view.query,
            view.cursor,
            query_selected,
            |avail, total_query_width| {
                if view.query.is_empty() {
                    String::new()
                } else if view.total == 0 {
                    let long = "  No matches";
                    if avail >= long.width() + 4 || total_query_width + 1 + long.width() <= avail {
                        long.into()
                    } else if avail >= 5 + 4 {
                        "  0/0".into()
                    } else {
                        String::new()
                    }
                } else {
                    let label = format!("  {}/{}", view.current.map_or(0, |i| i + 1), view.total);
                    if avail >= label.width() + 4 || total_query_width + 1 + label.width() <= avail
                    {
                        label
                    } else {
                        String::new()
                    }
                }
            },
            hints,
            width,
            theme,
        );
        let replace_parts = view.replace.as_ref().map(|rep| {
            let rep_prefix = if total_width >= 15 {
                " Replace: "
            } else if total_width >= 6 {
                "Rep: "
            } else if total_width >= 3 {
                "> "
            } else {
                ""
            };
            let rep_selected = if view.mode == FindMode::ReplaceValue {
                rep.selected.clone()
            } else {
                0..0
            };
            build_input_bar(
                rep_prefix,
                rep.value,
                rep.cursor,
                rep_selected,
                |_, _| String::new(),
                "  |  Enter Replace  ^L All  Tab Find  Esc Close",
                width,
                theme,
            )
        });
        if max_rows < 2 {
            return if view.mode == FindMode::ReplaceValue
                && let Some((rline, rx)) = replace_parts
            {
                Self {
                    line: rline,
                    replace_line: None,
                    cursor_x: rx,
                    cursor_on_replace: false,
                }
            } else {
                Self {
                    line: query_line,
                    replace_line: None,
                    cursor_x: query_cursor_x,
                    cursor_on_replace: false,
                }
            };
        }
        let (replace_line, replace_cursor_x) = match replace_parts {
            Some((rline, rx)) => (Some(rline), rx),
            None => (None, None),
        };
        let cursor_on_replace = view.mode == FindMode::ReplaceValue && replace_line.is_some();
        let cursor_x = if cursor_on_replace {
            replace_cursor_x
        } else {
            query_cursor_x
        };
        Self {
            line: query_line,
            replace_line,
            cursor_x,
            cursor_on_replace,
        }
    }

    pub fn height(&self) -> u16 {
        if self.replace_line.is_some() { 2 } else { 1 }
    }
}

pub(crate) struct SaveBar {
    pub(super) line: Line,
    pub cursor_x: Option<u16>,
}

impl SaveBar {
    #[cfg(test)]
    pub fn new(
        view: &SavePromptView<'_>,
        width: u16,
    ) -> Self {
        Self::new_with_theme(view, width, &DEFAULT_THEME)
    }

    pub fn new_with_theme(
        view: &SavePromptView<'_>,
        width: u16,
        theme: &Theme,
    ) -> Self {
        let total_width = usize::from(width);
        let (full_prefix, short_prefix, hints) = match view.mode {
            PromptMode::SaveAs => (
                " Save as: ",
                "Save: ",
                "  |  Enter Save  Tab Complete  Esc Cancel",
            ),
            PromptMode::Open => (
                " Open: ",
                "Open: ",
                "  |  Enter Open  Tab Complete  Esc Cancel",
            ),
        };
        let prefix = if total_width >= full_prefix.width() + 5 {
            full_prefix
        } else if total_width >= 8 {
            short_prefix
        } else if total_width >= 3 {
            "> "
        } else {
            ""
        };
        let (line, cursor_x) = build_input_bar(
            prefix,
            view.path,
            view.cursor,
            view.selected.clone(),
            |_, _| String::new(),
            hints,
            width,
            theme,
        );
        Self { line, cursor_x }
    }
}

pub(super) struct InputGlyph<'a> {
    pub(super) text: &'a str,
    col: usize,
    pub(super) width: usize,
    pub(super) selected: bool,
}

pub(super) struct InputWindow<'a> {
    pub(super) glyphs: &'a [InputGlyph<'a>],
    pub(super) emitted: usize,
    pub(super) cursor_offset: usize,
}

pub(super) struct InputGlyphs<'a> {
    glyphs: Vec<InputGlyph<'a>>,
    pub(super) total_width: usize,
    cursor_col: usize,
    cursor_cell_width: usize,
}

impl<'a> InputGlyphs<'a> {
    pub(super) fn measure(
        input: &'a str,
        cursor: usize,
        selected: &Range<usize>,
    ) -> Self {
        let mut glyphs = Vec::new();
        let mut total_width = 0;
        let mut cursor_col = 0;
        let mut cursor_cell_width = 1;
        for (offset, raw) in input.grapheme_indices(true) {
            let text = printable(raw);
            let width = text.width();
            if offset < cursor {
                cursor_col += width;
            } else if offset == cursor {
                cursor_cell_width = width;
            }
            glyphs.push(InputGlyph {
                text,
                col: total_width,
                width,
                selected: selected.contains(&offset),
            });
            total_width += width;
        }
        Self {
            glyphs,
            total_width,
            cursor_col,
            cursor_cell_width,
        }
    }

    /// Slices the measured glyphs to fit horizontally within `budget` cells.
    pub(super) fn window(
        &self,
        budget: usize,
    ) -> InputWindow<'_> {
        if self.total_width < budget {
            return InputWindow {
                glyphs: &self.glyphs,
                emitted: self.total_width,
                cursor_offset: self.cursor_col,
            };
        }
        let cell = self.cursor_cell_width.min(budget);
        let scroll_col = (self.cursor_col + cell).saturating_sub(budget);
        let mut start_index = self
            .glyphs
            .iter()
            .position(|g| g.col >= scroll_col)
            .unwrap_or(self.glyphs.len());
        // Keep a preceding wide glyph visible instead of rendering a blank
        // box when the cursor sits just past it in a tight input area.
        if start_index == self.glyphs.len()
            && let Some(prev) = start_index.checked_sub(1)
            && self.glyphs[prev].width <= budget
        {
            start_index = prev;
        }
        let visible_start_col = self
            .glyphs
            .get(start_index)
            .map_or(self.total_width, |g| g.col);
        let mut emitted = 0;
        let mut end_index = start_index;
        for glyph in &self.glyphs[start_index..] {
            if emitted + glyph.width > budget {
                break;
            }
            emitted += glyph.width;
            end_index += 1;
        }
        let cursor_offset = self
            .cursor_col
            .saturating_sub(visible_start_col)
            .min(budget.saturating_sub(1));
        InputWindow {
            glyphs: &self.glyphs[start_index..end_index],
            emitted,
            cursor_offset,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_input_bar(
    prefix: &str,
    input: &str,
    cursor: usize,
    selected: Range<usize>,
    suffix_fn: impl FnOnce(usize, usize) -> String,
    hints: &str,
    width: u16,
    theme: &Theme,
) -> (Line, Option<u16>) {
    let total_width = usize::from(width);
    if total_width == 0 {
        return (Line::default(), None);
    }
    let base = theme.status_bar_style();
    // Apply authored selection directly over the prompt's status bar style per
    // the trust-as-authored theme policy.
    let selected_style = theme.ui.selection.layer_over(base);

    let measured = InputGlyphs::measure(input, cursor, &selected);
    let avail = total_width.saturating_sub(prefix.width());
    let suffix = suffix_fn(avail, measured.total_width);
    let input_budget = avail.saturating_sub(suffix.width());
    let mut spans = Vec::new();
    if !prefix.is_empty() {
        spans.push(Span::styled(prefix.to_owned(), base));
    }
    let visible = measured.window(input_budget);
    push_query_spans(&mut spans, visible.glyphs, base, selected_style);
    let input_used = if measured.total_width < input_budget {
        visible.emitted
    } else {
        if visible.emitted < input_budget {
            spans.push(Span::styled(
                " ".repeat(input_budget - visible.emitted),
                base,
            ));
        }
        input_budget
    };
    let cursor_offset = visible.cursor_offset;

    if !suffix.is_empty() {
        spans.push(Span::styled(suffix.clone(), base));
    }
    let used = prefix.width() + input_used + suffix.width();
    let remaining = total_width.saturating_sub(used);
    if remaining > 0 {
        spans.push(Span::styled(
            hints[..remaining.min(hints.len())].to_owned(),
            base,
        ));
    }

    let cursor_x = (prefix.width() + cursor_offset).min(total_width - 1) as u16;
    (Line::from(spans), Some(cursor_x))
}

fn push_query_spans(
    spans: &mut Vec<Span>,
    glyphs: &[InputGlyph<'_>],
    base: Style,
    selected_style: Style,
) {
    let mut text = String::new();
    let mut current_selected = None;
    for glyph in glyphs {
        if current_selected != Some(glyph.selected) {
            if let Some(was_selected) = current_selected {
                let style = if was_selected { selected_style } else { base };
                spans.push(Span::styled(std::mem::take(&mut text), style));
            }
            current_selected = Some(glyph.selected);
        }
        text.push_str(glyph.text);
    }
    if let Some(was_selected) = current_selected {
        let style = if was_selected { selected_style } else { base };
        spans.push(Span::styled(text, style));
    }
}

pub(crate) enum Footer<'a> {
    Status(&'a str),
    Find(&'a FindBar),
    Save(&'a SaveBar),
}

impl Footer<'_> {
    pub(super) fn height(&self) -> u16 {
        match self {
            Footer::Find(find) => find.height(),
            Footer::Status(_) | Footer::Save(_) => 1,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use crate::document::Document;
    use crate::layout::test_layout as layout;
    use crate::layout::test_selected_layout as selected_layout;
    use crate::render::Screen;
    use crate::selection::Selection;
    use crate::style::AnsiColor;
    use crate::style::Color;
    use crate::style::Effects;
    use crate::tabs::Tab;
    use crate::terminal::event::KeyCode;
    use crate::terminal::event::KeyModifiers;

    #[test]
    fn tab_bar_shows_active_and_unsaved_files_above_the_document() {
        use crate::render::TabBar;
        let mut tabs = vec![
            Tab::new("notes/a.md".into(), Document::untitled()),
            Tab::new("界.md".into(), Document::new("body".into())),
        ];
        tabs[0]
            .document
            .replace(Selection::at(0), 0..0, "edit", None);
        let bar = TabBar::new(&tabs, 1, None, 24, 5);
        let page = selected_layout("body", Selection::default(), 24, 3, false);
        let mut buffer = Screen::new(24, 5);
        crate::render::body(
            &mut buffer,
            &page,
            0,
            3,
            &crate::render::Footer::Status("status"),
            &bar,
        );
        assert_eq!(buffer[(0, 0)].symbol(), "*");
        assert_eq!(buffer[(1, 0)].symbol(), "a");
        assert_eq!(buffer[(7, 0)].symbol(), "界");
        assert!(buffer[(7, 0)].style.get_effects().contains(Effects::INVERT));
        assert!(!buffer[(1, 0)].style.get_effects().contains(Effects::INVERT));
        assert_eq!(buffer[(0, 1)].symbol(), "b");
        assert_eq!(buffer[(0, 4)].symbol(), "s");
        assert_eq!(bar.hit(5), Some(0));
        assert_eq!(bar.hit(6), Some(1));
        assert_eq!(bar.hit(12), Some(1));
        assert_eq!(bar.hit(13), None);
        assert_eq!(TabBar::new(&tabs[..1], 0, None, 24, 5).height(), 0);
        assert_eq!(TabBar::new(&tabs, 0, None, 24, 2).height(), 0);
    }

    #[test]
    fn tab_arrows_scroll_one_label_without_selecting_a_file() {
        use crate::render::TabBar;
        let tabs: Vec<_> = ["a.md", "b.md", "c.md", "d.md"]
            .into_iter()
            .map(|name| Tab::new(name.into(), Document::untitled()))
            .collect();
        let page = selected_layout("body", Selection::default(), 15, 3, false);
        for (first, left, right) in [
            (0, None, Some(1)),
            (1, Some(0), Some(2)),
            (2, Some(1), None),
        ] {
            let bar = TabBar::new(&tabs, 0, Some(first), 15, 5);
            let mut buffer = Screen::new(15, 5);
            crate::render::body(
                &mut buffer,
                &page,
                0,
                3,
                &crate::render::Footer::Status(""),
                &bar,
            );
            assert_eq!(buffer[(0, 0)].symbol() == "<", left.is_some());
            assert_eq!(buffer[(14, 0)].symbol() == ">", right.is_some());
            assert_eq!(bar.scroll_target(0), left);
            assert_eq!(bar.scroll_target(14), right);
            assert_eq!(bar.hit(0), (first == 0).then_some(0));
            assert_eq!(bar.hit(14), None);
            assert_eq!(bar.hit(13), None);
            assert_eq!(bar.hit(1), Some(first));
            assert_eq!(bar.hit(8), Some(first + 1));
            assert_eq!(
                buffer[(2, 0)].style.get_effects().contains(Effects::INVERT),
                first == 0
            );
        }
        let exact = TabBar::new(&tabs, 2, None, 24, 5);
        assert_eq!(exact.hit(0), Some(0));
        assert_eq!(exact.hit(23), Some(3));
    }

    #[test]
    fn narrow_tab_bar_keeps_the_active_tab_clickable() {
        let tabs: Vec<_> = (0..8)
            .map(|i| Tab::new(format!("long filename {i}.md").into(), Document::untitled()))
            .collect();
        for width in 1..50 {
            let bar = crate::render::TabBar::new(&tabs, 5, None, width, 6);
            assert!((0..width).any(|x| bar.hit(x) == Some(5)));
            assert_eq!(bar.hit(width), None);
        }

        // Arabic Lam-Alef pairs measure consistently between fitting and span
        // width on narrow terminals so TabBar::new never underflows.
        let arabic_tabs = vec![
            Tab::new("لالا".into(), Document::untitled()),
            Tab::new("b.md".into(), Document::untitled()),
        ];
        for width in 1..12 {
            let bar = crate::render::TabBar::new(&arabic_tabs, 0, None, width, 5);
            assert!(bar.hit(0).is_some());
        }
    }

    #[test]
    fn find_bar_renders_selection_counts_hints_and_scrolls_wide_queries() {
        let rope = crop::Rope::from("hello world hello");
        let mut find = crate::find::Find::default();
        find.open(&rope, Selection::at(0), None);
        find.paste("hello", &rope);
        // Select entire query with Ctrl-A.
        find.handle_key(
            crate::terminal::event::KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL),
            &rope,
        );

        let bar = crate::render::FindBar::new(&find.view(), 70, 2);
        assert_eq!(bar.cursor_x, Some(12));
        let page = layout("hello world hello", 0, 70, 3, false);
        let mut buffer = Screen::new(70, 4);
        crate::render::body(
            &mut buffer,
            &page,
            0,
            3,
            &crate::render::Footer::Find(&bar),
            &Default::default(),
        );
        let bottom: String = (0..70).map(|x| buffer[(x, 3)].symbol()).collect();
        assert!(bottom.starts_with(" Find: hello  1/2  |  Enter Next"));
        assert_eq!(
            buffer[(7, 3)].style.get_bg_color(),
            Some(AnsiColor::Blue.into())
        );
        assert_eq!(
            buffer[(11, 3)].style.get_bg_color(),
            Some(AnsiColor::Blue.into())
        );
        assert!(buffer[(0, 3)].style.get_effects().contains(Effects::INVERT));

        // Wide CJK query scrolls cleanly across narrow and tiny widths without
        // panicking, keeping typed characters visible even on narrow terminals.
        let mut wide_find = crate::find::Find::default();
        wide_find.open(&rope, Selection::at(0), None);
        wide_find.paste("a界界界bc", &rope);
        for width in 0..40 {
            let bar = crate::render::FindBar::new(&wide_find.view(), width, 2);
            if width == 0 {
                assert_eq!(bar.cursor_x, None);
            } else {
                let x = bar.cursor_x.expect("cursor should be placed");
                assert!(x < width, "cursor {x} out of bounds for width {width}");
            }
        }

        // Verify actual rendered text on narrow bars with wide chars, tabs,
        // reversed selection, and a cursor inside a scrolled query.
        let render_bar =
            |find: &crate::find::Find, width: u16| -> (String, Vec<Option<Color>>, Option<u16>) {
                let bar = crate::render::FindBar::new(&find.view(), width, 2);
                let page = layout("x", 0, width, 1, false);
                let mut buffer = Screen::new(width, 2);
                crate::render::body(
                    &mut buffer,
                    &page,
                    0,
                    1,
                    &crate::render::Footer::Find(&bar),
                    &Default::default(),
                );
                let text: String = (0..width).map(|x| buffer[(x, 1)].symbol()).collect();
                let bgs: Vec<Option<Color>> = (0..width)
                    .map(|x| buffer[(x, 1)].style.get_bg_color())
                    .collect();
                (text, bgs, bar.cursor_x)
            };

        // Width 9 with a single wide CJK character keeps the character visible.
        let mut narrow_cjk = crate::find::Find::default();
        narrow_cjk.open(&rope, Selection::at(0), None);
        narrow_cjk.paste("界", &rope);
        let (text, _, cursor_x) = render_bar(&narrow_cjk, 9);
        assert!(text.contains('界'), "expected CJK glyph in {text:?}");
        assert_eq!(cursor_x, Some(3));

        // Width 5 with a single tab keeps the 4-cell tab visible under "/".
        let mut narrow_tab = crate::find::Find::default();
        narrow_tab.open(&rope, Selection::at(0), None);
        narrow_tab.paste("\t", &rope);
        let (text, _, cursor_x) = render_bar(&narrow_tab, 5);
        assert_eq!(text, "/    ");
        assert_eq!(cursor_x, Some(4));

        // Reversed selection (Shift+Left from end) highlights selected cells in
        // blue.
        let mut rev = crate::find::Find::default();
        rev.open(&rope, Selection::at(0), None);
        rev.paste("abcd", &rope);
        rev.handle_key(
            crate::terminal::event::KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT),
            &rope,
        );
        rev.handle_key(
            crate::terminal::event::KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT),
            &rope,
        );
        let (text, bgs, cursor_x) = render_bar(&rev, 25);
        assert!(text.starts_with(" Find: abcd"));
        assert_eq!(bgs[7], None);
        assert_eq!(bgs[8], None);
        assert_eq!(bgs[9], Some(AnsiColor::Blue.into()));
        assert_eq!(bgs[10], Some(AnsiColor::Blue.into()));
        assert_eq!(cursor_x, Some(9));

        // Cursor inside a horizontally scrolled query stays visible on its
        // char.
        let mut scrolled = crate::find::Find::default();
        scrolled.open(&rope, Selection::at(0), None);
        scrolled.paste("abcdefghijkl", &rope);
        for _ in 0..4 {
            scrolled.handle_key(
                crate::terminal::event::KeyEvent::new(KeyCode::Left, KeyModifiers::NONE),
                &rope,
            );
        }
        let (text, _, cursor_x) = render_bar(&scrolled, 12);
        let x = cursor_x.unwrap() as usize;
        assert_eq!(&text[x..x + 1], "i");

        // A background-only selection in FindBar inherits the status bar's
        // foreground rather than the document canvas foreground.
        let status_theme = crate::theme::parse_helix_theme(
            "status_sel",
            r##"
            "ui.text" = "#111111"
            "ui.statusline" = { fg = "#eeeeee", bg = "#222233" }
            "ui.selection" = { bg = "#445566" }
            "##,
        )
        .unwrap();
        let themed_bar = crate::render::FindBar::new_with_theme(&rev.view(), 25, 2, &status_theme);
        let sel_span = themed_bar
            .line
            .spans
            .iter()
            .find(|s| s.content == "cd")
            .unwrap();
        assert_eq!(
            sel_span.style.get_fg_color(),
            Some(crate::style::Color::Rgb(crate::style::RgbColor(
                0xee, 0xee, 0xee
            )))
        );
        assert_eq!(
            sel_span.style.get_bg_color(),
            Some(crate::style::Color::Rgb(crate::style::RgbColor(
                0x44, 0x55, 0x66
            )))
        );
    }

    #[test]
    fn save_bar_renders_prefix_selection_hints_and_narrow_widths() {
        use crate::render::SaveBar;
        use crate::save_as::SavePrompt;

        let mut prompt = SavePrompt::default();
        prompt.open();
        let bar = SaveBar::new(&prompt.view(), 60);
        assert!(bar.cursor_x.is_some());
        let page = selected_layout("body", Selection::default(), 60, 4, false);
        let mut buffer = Screen::new(60, 5);
        crate::render::body(
            &mut buffer,
            &page,
            0,
            4,
            &crate::render::Footer::Save(&bar),
            &Default::default(),
        );
        let line: String = (0..60)
            .map(|x| buffer[(x, 4)].symbol().to_owned())
            .collect();
        assert!(line.starts_with(" Save as: untitled.md"));
        assert!(line.contains("Enter Save"));
        // "untitled.md" is selected in blue.
        assert_eq!(
            buffer[(10, 4)].style.get_bg_color(),
            Some(AnsiColor::Blue.into())
        );

        // Wide Unicode and very narrow widths never panic and keep cursor in
        // bounds.
        prompt.paste("目录/文档名称很长很长.md");
        for width in 0..30 {
            let bar = SaveBar::new(&prompt.view(), width);
            if width == 0 {
                assert_eq!(bar.cursor_x, None);
            } else {
                assert!(bar.cursor_x.unwrap() < width);
            }
        }
    }

    #[test]
    fn find_bar_respects_one_row_footer_budget_on_short_terminal() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();

        // 8. On a 3-row terminal, FindBar respects the 1-row footer budget
        //    reserved by layout.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "small.md".into(),
                Document::new("line 1\nline 2".into()),
            )],
            false,
        );
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL)),
            40,
            3,
            now,
        );
        let reserved = editor.footer_height(3, 0);
        assert_eq!(reserved, 1);
        let bar = crate::render::FindBar::new(&editor.find.view(), 40, reserved);
        assert_eq!(bar.height(), 1);
    }
}
