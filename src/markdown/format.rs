use std::ops::Range;

use super::Callout;
use super::Format;
use super::Formats;
use super::Index;
use super::Markdown;
use super::Style;
use super::Task;
use super::Visibility;
use crate::style::AnsiColor;
use crate::style::Effects;

impl Index {
    #[cfg(test)]
    pub fn formats(
        &self,
        text: &str,
        window: Range<usize>,
        cursor: usize,
        active_match: Option<&Range<usize>>,
    ) -> Markdown {
        self.formats_with_text_sizing(text, window, cursor, active_match, false)
    }

    pub fn formats_with_text_sizing(
        &self,
        text: &str,
        window: Range<usize>,
        cursor: usize,
        active_match: Option<&Range<usize>>,
        text_sizing: bool,
    ) -> Markdown {
        let base = window.start;
        let mut result = vec![Format::default(); window.len() + 1];
        let mut revealed = 0;
        let mut links = Vec::new();
        let mut tasks = Vec::new();
        let mut images = Vec::new();
        let mut hidden_lines = Vec::new();
        let local_cursor = cursor.checked_sub(base).unwrap_or(usize::MAX);
        let first = self.spans.partition_point(|s| s.furthest_end <= base);
        let local = |i: usize| i.clamp(base, window.end) - base;
        let local_active = active_match
            .filter(|m| m.start < window.end && m.end > base)
            .map(|m| local(m.start)..local(m.end));
        for span in self.spans[first..]
            .iter()
            .take_while(|s| s.range.start < window.end)
        {
            let range = &span.range;
            if range.end <= base {
                continue;
            }
            let (width, style) = match span.style {
                Style::Link(i) => {
                    let link = &self.links[i];
                    links.push(link.clone());
                    for format in &mut result[local(range.start)..local(range.end)] {
                        format.modifiers |= Effects::UNDERLINE;
                    }
                    if let Some(label) = &link.label {
                        let open = range.start..label.start;
                        let close = label.end..range.end;
                        let cursor_inside = range.start < cursor && cursor < range.end;
                        let match_in_syntax = active_match.is_some_and(|m| {
                            overlaps(m, open.clone()) || overlaps(m, close.clone())
                        });
                        if !cursor_inside && !match_in_syntax {
                            hide(
                                &mut result,
                                local(open.start)..local(open.end),
                                Visibility::HiddenOpening,
                            );
                            hide(
                                &mut result,
                                local(close.start)..local(close.end),
                                Visibility::HiddenClosing,
                            );
                        }
                    }
                    continue;
                }
                Style::Image(i) => {
                    images.push(self.images[i].clone());
                    continue;
                }
                Style::Math { display } => {
                    let width = if display { 2 } else { 1 };
                    if range.len() <= 2 * width {
                        continue;
                    }
                    for format in &mut result[local(range.start)..local(range.end)] {
                        format.foreground = Some(AnsiColor::Cyan.into());
                    }
                    let (reveal_start, reveal_end) = if display {
                        math_line_bounds(text, base, range)
                    } else {
                        (range.start, range.end)
                    };
                    if range.start < revealed
                        || (reveal_start..=reveal_end).contains(&cursor)
                        || active_match.is_some_and(|m| overlaps(m, range.clone()))
                    {
                        revealed = revealed.max(range.end);
                        continue;
                    }
                    hide(
                        &mut result,
                        local(range.start)..local(range.start + width),
                        Visibility::HiddenOpening,
                    );
                    hide(
                        &mut result,
                        local(range.end - width)..local(range.end),
                        Visibility::HiddenClosing,
                    );
                    continue;
                }
                Style::Task(checked) => {
                    if range.start >= base && range.end <= window.end {
                        let start = range.start - base;
                        let end = range.end - base;
                        let is_revealed = (range.start + 1..range.end).contains(&cursor)
                            || active_match.is_some_and(|m| overlaps(m, range.clone()));
                        tasks.push(Task {
                            range: range.clone(),
                            checked,
                            revealed: is_revealed,
                        });
                        if !is_revealed {
                            result[start].replacement =
                                Some(if checked { "\u{2611}" } else { "\u{2610}" });
                            result[start].foreground = Some(
                                if checked {
                                    AnsiColor::Green
                                } else {
                                    AnsiColor::Cyan
                                }
                                .into(),
                            );
                            hide(&mut result, start + 1..end, Visibility::HiddenClosing);
                        }
                    }
                    continue;
                }
                Style::Bullet(depth) => {
                    if range.start >= base && range.end <= window.end {
                        bullet_item(range, base, depth, cursor, active_match, &mut result);
                    }
                    continue;
                }
                Style::QuoteBar(color) => {
                    if range.start >= base && range.end <= window.end {
                        let revealed = (range.start..=range.end).contains(&cursor)
                            || active_match.is_some_and(|m| overlaps(m, range.clone()));
                        if !revealed {
                            let local_bar = range.start - base;
                            result[local_bar].replacement = Some("\u{2502}");
                            result[local_bar].foreground = Some(color);
                        }
                    }
                    continue;
                }
                Style::AlertTag(callout) => {
                    alert_tag(range, base, callout, cursor, active_match, &mut result);
                    continue;
                }
                Style::Rule => {
                    if range.start >= base {
                        horizontal_rule(
                            text,
                            base,
                            range.start..range.end.min(window.end),
                            cursor,
                            active_match,
                            &mut result,
                        );
                    }
                    continue;
                }
                Style::Heading {
                    level,
                    open_end,
                    close,
                } => {
                    if range.start >= base {
                        heading(
                            text,
                            base,
                            range.start..range.end.min(window.end),
                            level,
                            open_end.min(window.end),
                            close,
                            local_cursor,
                            active_match,
                            &mut result,
                        );
                    }
                    continue;
                }
                Style::SetextHeading {
                    level,
                    content_end,
                    underline_start,
                    underline_full_end,
                } => {
                    setext_heading(
                        base..window.end,
                        range,
                        level,
                        content_end,
                        underline_start..underline_full_end,
                        cursor,
                        active_match,
                        &mut result,
                        &mut hidden_lines,
                    );
                    continue;
                }
                Style::Number(number) => {
                    if range.start >= base && range.end <= window.end {
                        number_item(
                            &mut result,
                            &text[range.start - base..range.end - base],
                            range.start - base,
                            number,
                            local_cursor,
                            local_active.as_ref(),
                        );
                    }
                    continue;
                }
                Style::Color(color) => {
                    for format in &mut result[local(range.start)..local(range.end)] {
                        format.foreground = Some(color);
                    }
                    continue;
                }
                Style::Script {
                    open,
                    close,
                    hide_delimiters,
                    kind,
                } => {
                    // Plain terminals cannot raise or lower text with OSC 66,
                    // so keep script delimiters visible unless text sizing is
                    // active.
                    if !text_sizing {
                        continue;
                    }
                    let inner_start = range.start + open;
                    let inner_end = range.end - close;
                    if let Some(script) = kind {
                        for format in &mut result[local(inner_start)..local(inner_end)] {
                            format.script = Some(script);
                        }
                    }
                    if range.start < revealed
                        || (range.start < cursor && cursor < range.end)
                        || active_match.is_some_and(|m| {
                            overlaps(m, range.start..inner_start)
                                || overlaps(m, inner_end..range.end)
                        })
                    {
                        revealed = revealed.max(range.end);
                        continue;
                    }
                    if !hide_delimiters {
                        continue;
                    }
                    hide(
                        &mut result,
                        local(range.start)..local(inner_start),
                        Visibility::HiddenOpening,
                    );
                    hide(
                        &mut result,
                        local(inner_end)..local(range.end),
                        Visibility::HiddenClosing,
                    );
                    continue;
                }
                Style::ScriptRun(kind) => {
                    if text_sizing {
                        for format in &mut result[local(range.start)..local(range.end)] {
                            format.script = Some(kind);
                        }
                    }
                    continue;
                }
                Style::Inline(width, style) => (width, style),
            };
            if width == 0 || range.len() <= 2 * width {
                continue;
            }
            for format in &mut result[local(range.start)..local(range.end)] {
                format.modifiers |= style;
            }
            // Reveal the whole nested expression, including both pairs in
            // _**x**_.
            if range.start < revealed
                || (range.start < cursor && cursor < range.end)
                || active_match.is_some_and(|m| {
                    overlaps(m, range.start..range.start + width)
                        || overlaps(m, range.end - width..range.end)
                })
            {
                revealed = revealed.max(range.end);
                continue;
            }
            hide(
                &mut result,
                local(range.start)..local(range.start + width),
                Visibility::HiddenOpening,
            );
            hide(
                &mut result,
                local(range.end - width)..local(range.end),
                Visibility::HiddenClosing,
            );
        }
        let first_no_img = self.no_images.partition_point(|r| r.end <= base);
        for range in self.no_images[first_no_img..]
            .iter()
            .take_while(|r| r.start < window.end)
        {
            for format in &mut result[local(range.start)..local(range.end)] {
                format.no_image = true;
            }
        }
        let first = self.tables.partition_point(|r| r.start < base);
        let tables = self.tables[first..]
            .iter()
            .take_while(|r| r.start < window.end)
            .cloned()
            .collect();
        let details = self
            .details
            .iter()
            .filter(|d| d.range.end > base && d.range.start < window.end)
            .cloned()
            .collect();
        Markdown {
            formats: Formats {
                start: base,
                bytes: result,
            },
            links,
            tasks,
            images,
            tables,
            details,
            hidden_lines,
        }
    }
}

fn overlaps(
    a: &Range<usize>,
    b: Range<usize>,
) -> bool {
    a.start < b.end && b.start < a.end
}

fn math_line_bounds(
    text: &str,
    base: usize,
    range: &Range<usize>,
) -> (usize, usize) {
    let bytes = text.as_bytes();
    let mut start = range.start;
    if start >= base && start <= base + bytes.len() {
        let mut local = start - base;
        while local > 0 && matches!(bytes[local - 1], b' ' | b'\t') {
            local -= 1;
        }
        start = base + local;
    }
    let mut end = range.end;
    if end >= base && end <= base + bytes.len() {
        let mut local = end - base;
        while local < bytes.len() && matches!(bytes[local], b' ' | b'\t') {
            local += 1;
        }
        end = base + local;
    }
    (start, end)
}

fn number_item(
    formats: &mut [Format],
    digits: &str,
    start: usize,
    number: u64,
    cursor: usize,
    active_match: Option<&Range<usize>>,
) {
    let end = start + digits.len();
    // Keep the original digits editable, even when the preview is shorter.
    if digits.is_empty()
        || (start..=end).contains(&cursor)
        || active_match.is_some_and(|m| m.start < end && start < m.end)
    {
        return;
    }
    // Preserve individual click targets when the source is already correct.
    if digits == number.to_string() {
        return;
    }
    formats[start].list_number = Some(number);
    hide(formats, start + 1..end, Visibility::HiddenClosing);
}

fn bullet_item(
    range: &Range<usize>,
    base: usize,
    depth: u8,
    cursor: usize,
    active_match: Option<&Range<usize>>,
    formats: &mut [Format],
) {
    if (range.start..=range.end).contains(&cursor)
        || active_match.is_some_and(|m| overlaps(m, range.clone()))
    {
        return;
    }
    let local = range.start - base;
    formats[local].replacement = Some(match depth {
        0 => "\u{2022}",
        1 => "\u{25E6}",
        _ => "\u{25AA}",
    });
    formats[local].foreground = Some(AnsiColor::Cyan.into());
}

fn alert_tag(
    range: &Range<usize>,
    base: usize,
    callout: Callout,
    cursor: usize,
    active_match: Option<&Range<usize>>,
    formats: &mut [Format],
) {
    let win_end = base + formats.len().saturating_sub(1);
    let local = |i: usize| i.clamp(base, win_end) - base;
    let color = callout.color();
    for format in &mut formats[local(range.start)..local(range.end)] {
        format.modifiers |= Effects::BOLD;
        format.foreground = Some(color);
    }
    let revealed = (range.start..=range.end).contains(&cursor)
        || active_match.is_some_and(|m| overlaps(m, range.clone()));
    if !revealed && range.len() >= 3 {
        hide(
            formats,
            local(range.start)..local(range.start + 2),
            Visibility::HiddenOpening,
        );
        hide(
            formats,
            local(range.end - 1)..local(range.end),
            Visibility::HiddenClosing,
        );
    }
}

fn horizontal_rule(
    text: &str,
    base: usize,
    range: Range<usize>,
    cursor: usize,
    active_match: Option<&Range<usize>>,
    formats: &mut [Format],
) {
    if range.is_empty() {
        return;
    }
    let local_start = range.start - base;
    let local_end = range.end - base;
    let full_line_start = text[..local_start].rfind('\n').map_or(0, |i| i + 1);
    if (base + full_line_start..=range.end).contains(&cursor)
        || active_match.is_some_and(|m| overlaps(m, base + full_line_start..range.end))
    {
        return;
    }
    formats[local_start].rule = true;
    formats[local_start].foreground = Some(AnsiColor::BrightBlack.into());
    if local_start + 1 < local_end {
        hide(
            formats,
            local_start + 1..local_end,
            Visibility::HiddenClosing,
        );
    }
}

fn hide(
    formats: &mut [Format],
    range: Range<usize>,
    visibility: Visibility,
) {
    for format in &mut formats[range] {
        format.visibility = visibility;
    }
}

#[allow(clippy::too_many_arguments)]
fn heading(
    text: &str,
    base: usize,
    range: Range<usize>,
    level: usize,
    open_end: usize,
    close: Option<(usize, usize)>,
    cursor: usize,
    active_match: Option<&Range<usize>>,
    formats: &mut [Format],
) {
    let local_start = range.start - base;
    let local_end = range.end - base;
    let first = text[..local_start].rfind('\n').map_or(0, |i| i + 1);
    for format in &mut formats[first..=local_end] {
        format.heading = Some(level);
        format.modifiers |= Effects::BOLD;
    }
    let syntax_matched = active_match.is_some_and(|m| {
        overlaps(m, range.start..open_end) || close.is_some_and(|(cs, ce)| overlaps(m, cs..ce))
    });
    if !(first..=local_end).contains(&cursor) && !syntax_matched {
        let local_open_end = open_end.clamp(range.start, range.end) - base;
        hide(
            formats,
            local_start..local_open_end,
            Visibility::HiddenOpening,
        );
        if let Some((cs, ce)) = close {
            let local_cs = cs.clamp(range.start, range.end) - base;
            let local_ce = ce.clamp(range.start, range.end) - base;
            if local_cs < local_ce {
                hide(formats, local_cs..local_ce, Visibility::HiddenClosing);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn setext_heading(
    window: Range<usize>,
    range: &Range<usize>,
    level: usize,
    content_end: usize,
    underline: Range<usize>,
    cursor: usize,
    active_match: Option<&Range<usize>>,
    formats: &mut [Format],
    hidden_lines: &mut Vec<Range<usize>>,
) {
    if content_end >= window.start && range.start <= window.end {
        let local_start = range.start.clamp(window.start, window.end) - window.start;
        let local_end = content_end.clamp(window.start, window.end) - window.start;
        for format in &mut formats[local_start..=local_end] {
            format.heading = Some(level);
            format.modifiers |= Effects::BOLD;
        }
    }
    let cursor_inside = (range.start..=range.end).contains(&cursor);
    let underline_matched = active_match.is_some_and(|m| overlaps(m, underline.clone()));
    if !cursor_inside
        && !underline_matched
        && underline.start >= window.start
        && underline.start < window.end
    {
        let end = underline.end.min(window.end);
        if underline.start < end {
            hidden_lines.push(underline.start..end);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;
    use std::time::Instant;

    use crossterm::event::KeyCode;
    use crossterm::event::KeyModifiers;

    use crate::document::Document;
    use crate::editor::Action;
    use crate::editor::key_action;
    use crate::layout::test_layout as layout;
    use crate::layout::test_preview as preview;
    use crate::markdown::Target;
    use crate::render::scaled;
    use crate::selection::Selection;
    use crate::style::AnsiColor;
    use crate::style::Effects;
    use crate::tabs::Tab;

    #[test]
    fn links_use_markdown_ranges_and_visible_cells() {
        let text = "a [**go**][ref] `[x](bad)`\n\n[ref]: next.md\n\n<https://example.org>";
        let page = layout(text, text.len(), 12, 10, false);
        assert_eq!(
            page.link(3, page.hit(3, 0, 0, 10).unwrap()),
            Some(&Target::Url("next.md".into()))
        );
        assert_eq!(page.link(11, page.hit(11, 0, 0, 10).unwrap()), None);
        for (index, row) in page.rows.iter().enumerate() {
            for glyph in &row.glyphs {
                let target = page.link(glyph.x, (index, glyph.offset));
                let expected = match glyph.offset {
                    2..=14 => Some(Target::Url("next.md".into())),
                    i if i >= text.find('<').unwrap() => {
                        Some(Target::Url("https://example.org".into()))
                    }
                    _ => None,
                };
                assert_eq!(target, expected.as_ref());
                assert_eq!(
                    glyph.modifiers.contains(Effects::UNDERLINE),
                    expected.is_some()
                );
            }
        }
    }

    #[test]
    fn extra_heading_whitespace_and_inline_markers() {
        assert_eq!(preview("#  Title\n##\tTitle\n", 18), "Title\nTitle\n");
        let source = "~~old~~ `code`";
        assert_eq!(preview(source, 0), "old code");
        assert_eq!(preview(source, 3), "~~old~~ code");
        assert_eq!(preview(source, 10), "old `code`");
    }

    #[test]
    fn editing_a_heading_updates_source_and_scale() {
        let mut document = Document::new(String::new());
        let mut cursor = 0;
        for (key, expected, scale) in [
            (KeyCode::Char('#'), "#", 1),
            (KeyCode::Char(' '), "# ", 3),
            (KeyCode::Char('a'), "# a", 3),
            (KeyCode::Char('\u{301}'), "# a\u{301}", 3),
            (KeyCode::Backspace, "# ", 3),
            (KeyCode::Char('x'), "# x", 3),
            (KeyCode::Left, "# x", 3),
            (KeyCode::Backspace, "#x", 1),
            (KeyCode::Char('#'), "##x", 1),
            (KeyCode::Char(' '), "## x", 2),
            (KeyCode::Delete, "## ", 2),
        ] {
            let page = layout(document.source(), cursor, 80, 24, true);
            cursor = match key_action(
                key,
                &page,
                || document.source(),
                Selection::at(cursor),
                "\n",
                KeyModifiers::NONE,
            ) {
                Action::Ignore => panic!("unexpected ignored key"),
                Action::Move(i) => i,
                Action::Replace(range, value) => {
                    document.replace(Selection::at(cursor), range, &value, None)
                }
            };
            assert_eq!(document.text, expected);
            assert_eq!(
                layout(document.source(), cursor, 80, 24, true).rows[0].scale,
                scale
            );
        }
    }

    #[test]
    fn ordered_lists_count_siblings_and_leave_code_alone() {
        let text = "1. one\n1. **two**\n\n   3) child\n   1) child\n   - bullet\n1. three";
        assert_eq!(
            preview(text, 0),
            "1. one\n2. two\n\n   3) child\n   4) child\n   \u{2022} bullet\n3. three"
        );
        let text = "1. one\n1. two\n\n```\n1. a\n1. b\n```\n\n8. new\n1. next";
        assert_eq!(
            preview(text, 0),
            "1. one\n2. two\n\n```\n1. a\n1. b\n```\n\n8. new\n9. next"
        );
    }

    #[test]
    fn ordered_lists_preserve_indentation_and_quote_prefixes() {
        assert_eq!(preview("  1. a\n  1. b", 0), "  1. a\n  2. b");
        assert_eq!(preview("> 1. a\n> 1. b", 0), "> 1. a\n\u{2502} 2. b");
    }

    #[test]
    fn correct_list_numbers_keep_individual_click_targets() {
        let page = layout("10. a\n11. b", 0, 80, 24, false);
        assert_eq!(page.rows[1].hit(0), 6);
        assert_eq!(page.rows[1].hit(1), 7);
    }

    #[test]
    fn list_preview_maps_changed_widths_to_source() {
        let text = "9. a\n1. b\n123. c";
        assert_eq!(preview(text, 8), "9. a\n10. b\n11. c");
        let page = layout(text, 8, 80, 24, false);
        assert_eq!(page.caret, (1, 4));
        assert_eq!(page.rows[1].hit(1), 5);
        assert_eq!(page.rows[1].hit(2), 6);
        assert_eq!(page.rows[2].hit(2), 13);
        assert_eq!(preview(text, 11), "9. a\n10. b\n123. c");
        assert_eq!(preview(text, 13), "9. a\n10. b\n123. c");
        assert_eq!(layout(text, 13, 80, 24, false).caret, (2, 3));
    }

    #[test]
    fn nested_delimiters_reveal_as_one_expression() {
        let text = "_**both**_ *one* **two**";
        let page = layout(text, 0, 80, 24, true);
        let glyphs = &page.rows[0].glyphs;
        assert_eq!(glyphs[0].modifiers, Effects::ITALIC | Effects::BOLD);
        assert_eq!(glyphs[5].modifiers, Effects::ITALIC);
        assert_eq!(glyphs[9].modifiers, Effects::BOLD);
        assert_eq!(preview(text, 0), "both one two");
        for i in 1..10 {
            assert_eq!(preview(text, i), "_**both**_ one two");
            let revealed = layout(text, i, 80, 24, true);
            let glyphs = &revealed.rows[0].glyphs;
            assert_eq!(glyphs[0].modifiers, Effects::ITALIC);
            assert_eq!(glyphs[9].modifiers, Effects::ITALIC);
            for g in &glyphs[1..9] {
                assert_eq!(g.modifiers, Effects::ITALIC | Effects::BOLD);
            }
        }
        assert_eq!(preview(text, 10), "both one two");
        assert_eq!(preview(text, 12), "both *one* two");
    }

    #[test]
    fn inline_styles_stay_styled_including_delimiters_while_editing() {
        // Inline code, bold, italic, strikethrough, and double-backtick code
        // all keep their style on both delimiters and content while the cursor
        // is inside.
        for (source, expected) in [
            ("`some code`", Effects::INVERT),
            ("``a ` b``", Effects::INVERT),
            ("**bold**", Effects::BOLD),
            ("*italic*", Effects::ITALIC),
            ("~~strike~~", Effects::STRIKETHROUGH),
        ] {
            for cursor in 1..source.len() {
                let page = layout(source, cursor, 80, 24, false);
                assert_eq!(preview(source, cursor), source);
                assert!(
                    page.rows[0].glyphs.iter().all(|g| g.modifiers == expected),
                    "expected {expected:?} across {source:?} at cursor {cursor}"
                );
            }
        }

        // Live editing inside `some code` keeps INVERT styling on the text
        // and both backticks until a surrounding backtick is removed, and
        // restores it once surrounded again.
        let mut doc = Document::new("`some code`".into());
        let mut cursor = doc.source().find("code").unwrap();
        let check_all_modifiers = |source: &str, cursor: usize, expected: Effects| {
            let page = layout(source, cursor, 80, 24, false);
            assert!(
                page.rows[0].glyphs.iter().all(|g| g.modifiers == expected),
                "expected {expected:?} for {source:?} at cursor {cursor}"
            );
        };
        check_all_modifiers(doc.source(), cursor, Effects::INVERT);
        cursor = doc.replace(Selection::at(cursor), cursor..cursor, "my ", None);
        assert_eq!(doc.source(), "`some my code`");
        check_all_modifiers(doc.source(), cursor, Effects::INVERT);

        // Delete the closing backtick: styling disappears.
        let end = doc.source().len();
        cursor = doc.replace(Selection::at(end), end - 1..end, "", None);
        assert_eq!(doc.source(), "`some my code");
        check_all_modifiers(doc.source(), cursor, Effects::new());

        // Restore the closing backtick and move back inside: styling returns,
        // including both backticks.
        cursor = doc.replace(Selection::at(cursor), cursor..cursor, "`", None);
        assert_eq!(doc.source(), "`some my code`");
        check_all_modifiers(doc.source(), cursor - 1, Effects::INVERT);

        // Delete the opening backtick: styling disappears.
        cursor = doc.replace(Selection::at(1), 0..1, "", None);
        assert_eq!(doc.source(), "some my code`");
        check_all_modifiers(doc.source(), cursor, Effects::new());

        // Nested bold + inline code keeps BOLD on outer markers and
        // BOLD|INVERT on the inner backticks and code while editing inside.
        let nested = "**`code`**";
        let page = layout(nested, 4, 80, 24, false);
        assert_eq!(preview(nested, 4), nested);
        for (idx, g) in page.rows[0].glyphs.iter().enumerate() {
            let expected = if (2..8).contains(&idx) {
                Effects::BOLD | Effects::INVERT
            } else {
                Effects::BOLD
            };
            assert_eq!(g.modifiers, expected, "glyph {idx} ({:?})", g.text);
        }

        // Inline code inside a table cell and inside a scaled heading keeps its
        // style including surrounding backticks while revealed.
        let table = "| a |\n| - |\n| `xy` |";
        let table_cursor = table.find("xy").unwrap();
        let table_page = layout(table, table_cursor, 40, 10, false);
        let code_glyphs: Vec<_> = table_page.rows[2]
            .glyphs
            .iter()
            .filter(|g| matches!(g.text, "`" | "x" | "y"))
            .collect();
        assert_eq!(code_glyphs.len(), 4);
        assert!(
            code_glyphs
                .iter()
                .all(|g| g.modifiers.contains(Effects::INVERT))
        );

        let heading = "# `xy`";
        let heading_page = layout(heading, 3, 40, 10, true);
        assert_eq!(preview(heading, 3), "# `xy`");
        for (idx, g) in heading_page.rows[0].glyphs.iter().enumerate() {
            let expected = if idx >= 2 {
                Effects::BOLD | Effects::INVERT
            } else {
                Effects::BOLD
            };
            assert_eq!(g.modifiers, expected, "heading glyph {idx} ({:?})", g.text);
        }
        let mut osc = Vec::new();
        scaled(&mut osc, &heading_page.rows[0], 0).unwrap();
        let osc = String::from_utf8(osc).unwrap();
        assert!(osc.contains("\x1b[7m"));
    }

    #[test]
    fn heading_changes_on_space_and_stays_large_while_editing() {
        for (text, scale) in [
            ("#", 1),
            ("# ", 3),
            ("# a", 3),
            ("## a", 2),
            ("###### a", 2),
            ("####### a", 1),
            ("#a", 1),
        ] {
            for i in 0..=text.len() {
                let page = layout(text, i, 80, 24, true);
                assert_eq!(page.rows[0].scale, scale, "{text:?}");
                assert_eq!(page.caret, (0, i as u16 * scale));
                assert_eq!(preview(text, i), text);
            }
        }
        assert_eq!(preview("# *title* ##\nnext", 13), "title\nnext");
        assert_eq!(preview("```\n# **no**\n```", 0), "```\n# **no**\n```");
    }

    #[test]
    fn task_lists_render_checkboxes_and_toggle_on_click_and_space() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;
        use crossterm::event::MouseButton;
        use crossterm::event::MouseEvent;
        use crossterm::event::MouseEventKind;

        let text = "- [ ] Todo\n- [x] Done\n";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("tasks.md".into(), Document::new(text.into()))],
            false,
        );
        let view = crate::layout::View {
            width: 40,
            height: 6,
            kitty: false,
            explicit_width: false,
        };
        let rendered_line = |editor: &mut crate::editor::Editor, row_idx: usize| -> String {
            let tab = &mut editor.tabs[0];
            let index = tab.document.preview(&mut editor.syntax);
            let window = view.window(&tab.document.text, index, tab.selection.cursor);
            let page = view.page(&window, index, tab.selection, Default::default());
            page.rows[row_idx]
                .glyphs
                .iter()
                .map(|g| g.text)
                .collect::<String>()
        };
        assert_eq!(rendered_line(&mut editor, 0), "- \u{2610} Todo");
        assert_eq!(rendered_line(&mut editor, 1), "\u{2022} \u{2611} Done");

        // Click column 2 on row 0 (the checkbox) to toggle it on.
        let now = Instant::now();
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            editor.send(
                Event::Mouse(MouseEvent {
                    kind,
                    column: 2,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                }),
                40,
                7,
                now,
            );
        }
        assert_eq!(editor.tabs[0].document.source(), "- [x] Todo\n- [x] Done\n");
        assert_eq!(rendered_line(&mut editor, 0), "\u{2022} \u{2611} Todo");

        // Pressing Space while cursor sits on the checkbox toggles it back off.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE)),
            40,
            7,
            now,
        );
        assert_eq!(editor.tabs[0].document.source(), "- [ ] Todo\n- [x] Done\n");
        assert_eq!(rendered_line(&mut editor, 0), "\u{2022} \u{2610} Todo");

        // Ctrl-Z undoes the toggle.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL)),
            40,
            7,
            now,
        );
        assert_eq!(editor.tabs[0].document.source(), "- [x] Todo\n- [x] Done\n");

        // Shift-click on the checkbox reveals the raw syntax for editing.
        let later = now + Duration::from_secs(1);
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            editor.send(
                Event::Mouse(MouseEvent {
                    kind,
                    column: 2,
                    row: 0,
                    modifiers: KeyModifiers::SHIFT,
                }),
                40,
                7,
                later,
            );
        }
        assert_eq!(rendered_line(&mut editor, 0), "\u{2022} [x] Todo");
    }

    #[test]
    fn blockquotes_callouts_rules_and_nested_bullets_render_and_reveal() {
        // Nested unordered bullets use distinct glyphs by depth and reveal when
        // editing.
        let bullets = "- top\n  * nested\n    + deep\n";
        let end = bullets.len();
        assert_eq!(
            preview(bullets, end),
            "\u{2022} top\n  \u{25E6} nested\n    \u{25AA} deep\n"
        );
        assert_eq!(
            preview(bullets, 0),
            "- top\n  \u{25E6} nested\n    \u{25AA} deep\n"
        );

        // Blockquotes and nested blockquotes replace leading > with vertical
        // bars.
        let quotes = "> outer\n> > inner\n> > line 2\n";
        assert_eq!(
            preview(quotes, quotes.len()),
            "\u{2502} outer\n\u{2502} \u{2502} inner\n\u{2502} \u{2502} line 2\n"
        );
        assert_eq!(
            preview(quotes, 0),
            "> outer\n\u{2502} \u{2502} inner\n\u{2502} \u{2502} line 2\n"
        );

        // GFM callouts style the bar and bold tag, hiding [! and ] while cursor
        // is away.
        for (tag, expected_color) in [
            ("NOTE", AnsiColor::Blue),
            ("TIP", AnsiColor::Green),
            ("IMPORTANT", AnsiColor::Magenta),
            ("WARNING", AnsiColor::Yellow),
            ("CAUTION", AnsiColor::Red),
        ] {
            let doc = format!("> [!{tag}]\n> Body text\n");
            let page = layout(&doc, doc.len(), 40, 10, false);
            let row0: String = page.rows[0].glyphs.iter().map(|g| g.text).collect();
            let row1: String = page.rows[1].glyphs.iter().map(|g| g.text).collect();
            assert_eq!(row0, format!("\u{2502} {tag}"));
            assert_eq!(row1, "\u{2502} Body text");
            assert_eq!(
                page.rows[0].glyphs[0].foreground,
                Some(expected_color.into())
            );
            assert_eq!(
                page.rows[1].glyphs[0].foreground,
                Some(expected_color.into())
            );
            assert_eq!(
                page.rows[0].glyphs[2].foreground,
                Some(expected_color.into())
            );
            assert!(page.rows[0].glyphs[2].modifiers.contains(Effects::BOLD));

            // Moving cursor inside the tag reveals raw [!TAG].
            let inside = doc.find("[!").unwrap() + 2;
            let revealed = layout(&doc, inside, 40, 10, false);
            let raw_row0: String = revealed.rows[0].glyphs.iter().map(|g| g.text).collect();
            assert_eq!(raw_row0, format!("\u{2502} [!{tag}]"));
        }

        // Horizontal rules fill the available row width and reveal raw dashes
        // on cursor entry.
        let rule_doc = "above\n\n---\n\nbelow";
        let page = layout(rule_doc, 0, 12, 10, false);
        let rule_row: String = page.rows[2].glyphs.iter().map(|g| g.text).collect();
        assert_eq!(rule_row, "\u{2500}".repeat(11));
        assert_eq!(
            page.rows[2].glyphs[0].foreground,
            Some(AnsiColor::BrightBlack.into())
        );
        let on_rule = rule_doc.find("---").unwrap();
        let revealed_rule = layout(rule_doc, on_rule, 12, 10, false);
        let raw_rule: String = revealed_rule.rows[2]
            .glyphs
            .iter()
            .map(|g| g.text)
            .collect();
        assert_eq!(raw_rule, "---");
    }

    #[test]
    fn links_hide_syntax_until_edited_and_preview_target_in_status_bar() {
        let text = "See [docs](https://example.org), [**bold**][r], <https://a.test>, [](keep), \
                    and [a `]` b](x.md).\n\n[r]: ref.md\n";
        // Cursor at end hides link syntax except empty-label links.
        assert_eq!(
            preview(text, text.len()),
            "See docs, bold, https://a.test, [](keep), and a ] b.\n\n[r]: ref.md\n"
        );

        // Cursor inside the inline link reveals its raw syntax while staying
        // underlined.
        let inside = text.find("docs").unwrap();
        let page = layout(text, inside, 120, 10, false);
        let line0: String = page.rows[0].glyphs.iter().map(|g| g.text).collect();
        assert!(line0.starts_with("See [docs](https://example.org), bold,"));
        assert_eq!(
            page.link_at_cursor(inside),
            Some(&Target::Url("https://example.org".into()))
        );

        let editor = crate::editor::Editor::new(
            vec![Tab::new("note.md".into(), Document::new(text.into()))],
            false,
        );
        let status = editor.status_for(page.link_at_cursor(inside));
        assert!(
            status.contains("-> https://example.org"),
            "status: {status}"
        );
        let default_status = editor.status_for(page.link_at_cursor(0));
        assert!(!default_status.contains("-> "), "status: {default_status}");
    }

    #[test]
    fn blockquotes_and_callouts_inside_lists_render_bars_and_headers() {
        // 7. Blockquotes and callouts inside lists render vertical bars and
        //    callout styling on line 1.
        let lq = "- > [!NOTE]\n  > body\n";
        let page = layout(lq, lq.len(), 40, 10, false);
        let row0: String = page.rows[0].glyphs.iter().map(|g| g.text).collect();
        let row1: String = page.rows[1].glyphs.iter().map(|g| g.text).collect();
        assert_eq!(row0, "\u{2022} \u{2502} NOTE");
        assert_eq!(row1, "  \u{2502} body");
        assert_eq!(
            page.rows[0].glyphs[2].foreground,
            Some(AnsiColor::Blue.into())
        );
        assert_eq!(
            page.rows[1].glyphs[2].foreground,
            Some(AnsiColor::Blue.into())
        );
    }

    #[test]
    fn lazy_quote_continuation_with_four_spaces_preserves_literal_gt() {
        // 6. Lazy quote continuation with 4+ spaces preserves literal '>'.
        let lazy = "> paragraph\n    > literal\n";
        let page = layout(lazy, lazy.len(), 40, 10, false);
        let row0: String = page.rows[0].glyphs.iter().map(|g| g.text).collect();
        let row1: String = page.rows[1].glyphs.iter().map(|g| g.text).collect();
        assert_eq!(row0, "\u{2502} paragraph");
        assert_eq!(row1, "    > literal");
    }

    #[test]
    fn collapsed_reference_links_hide_trailing_brackets() {
        // 6. Collapsed reference links hide their trailing `[]`.
        let collapsed = "See [docs][].\n\n[docs]: https://example.org\n";
        assert_eq!(
            preview(collapsed, collapsed.len()),
            "See docs.\n\n[docs]: https://example.org\n"
        );
    }

    #[test]
    fn link_labels_with_inline_html_brackets_keep_full_label() {
        // 2. Link labels containing inline HTML brackets keep the full label
        //    visible.
        let html_link = "[<span title=\"]\">hello</span>](url)\n";
        assert_eq!(
            preview(html_link, html_link.len()),
            "<span title=\"]\">hello</span>\n"
        );
        let comment_link = "[<!-- ] -->hi](url)\n";
        assert_eq!(preview(comment_link, comment_link.len()), "<!-- ] -->hi\n");
    }

    #[test]
    fn nested_blockquote_continuation_inside_list_and_outer_quote() {
        // 3. Nested blockquote continuation lines inside a list inside an outer
        //    blockquote render both quote bars cleanly without turning lazy
        //    over-indented lines into quote bars.
        let nested = "> 10. > body\n>     > next\n\nend\n";
        assert_eq!(
            preview(nested, nested.len()),
            "\u{2502} 10. \u{2502} body\n\u{2502}     \u{2502} next\n\nend\n"
        );
        let lazy_nested = "> > body\n>     > lazy\n\nend\n";
        assert_eq!(
            preview(lazy_nested, lazy_nested.len()),
            "\u{2502} \u{2502} body\n\u{2502}     > lazy\n\nend\n"
        );
    }

    #[test]
    fn setext_headings_scale_hide_underline_and_reveal_on_edit() {
        let doc = "Main Title\n===\n\nSub Title\r\n---\r\n\r\nbody\n";
        let page = layout(doc, doc.len(), 60, 20, true);
        assert_eq!(preview(doc, doc.len()), "Main Title\n\nSub Title\n\nbody\n");
        assert_eq!(page.rows[0].heading, Some(1));
        assert_eq!(page.rows[0].scale, 3);
        assert!(page.rows[0].glyphs[0].modifiers.contains(Effects::BOLD));
        assert_eq!(page.rows[2].heading, Some(2));
        assert_eq!(page.rows[2].scale, 2);

        // Moving the cursor onto the title reveals the underline at normal
        // scale while keeping the title scaled.
        let editing = layout(doc, 2, 60, 20, true);
        assert_eq!(preview(doc, 2), "Main Title\n===\n\nSub Title\n\nbody\n");
        assert_eq!(editing.rows[0].scale, 3);
        assert_eq!(editing.rows[1].scale, 1);

        // Setext at EOF without a trailing newline hides the underline without
        // emitting a trailing blank row, keeps right-of-title clicks at the end
        // of the title, and selects to true EOF when dragging below the file.
        let eof = "intro\n\nTail\n---";
        assert_eq!(preview(eof, 0), "intro\n\nTail");
        let eof_page = layout(eof, 0, 60, 20, true);
        assert_eq!(eof_page.rows.len(), 3);
        assert_eq!(eof_page.rows[2].heading, Some(2));
        assert_eq!(eof_page.rows[2].scale, 2);
        assert_eq!(eof_page.hit(50, 2, 0, 20), Some((2, "intro\n\nTail".len())));
        assert_eq!(eof_page.hit(50, 10, 0, 20), Some((2, eof.len())));

        // Dragging from byte 0 to EOF while drag_reveal keeps the underline
        // hidden still places the caret on the last visible row.
        let drag_page = crate::layout::test_selected_layout(
            eof,
            Selection {
                anchor: 0,
                cursor: eof.len(),
                drag_reveal: Some(0),
            },
            60,
            20,
            true,
        );
        assert_eq!(drag_page.caret, (2, drag_page.rows[2].width));

        // Multiline Setext inside a blockquote scales every content line and
        // hides the underline line when the cursor is outside.
        let quoted = "> Line 1\n> Line 2\n> ===\n> body\n";
        assert_eq!(
            preview(quoted, quoted.len()),
            "\u{2502} Line 1\n\u{2502} Line 2\n\u{2502} body\n"
        );
        let qpage = layout(quoted, quoted.len(), 60, 20, true);
        assert_eq!(qpage.rows[0].scale, 3);
        assert_eq!(qpage.rows[1].scale, 3);
        assert_eq!(qpage.rows[2].scale, 1);

        // Window starting on line 2 of a multiline Setext heading keeps its
        // heading styling and hides the underline.
        let line2_start = quoted.find("> Line 2").unwrap();
        let mut cache = crate::markdown::SyntaxCache::default();
        let prev = crate::markdown::Preview::new(quoted, &mut cache);
        let win_md = prev.window(line2_start..quoted.len()).formats(
            &quoted[line2_start..],
            line2_start..quoted.len(),
            quoted.len(),
            None,
        );
        assert_eq!(win_md.formats[line2_start].heading, Some(1));
        assert_eq!(win_md.hidden_lines.len(), 1);

        // Setext underlines with trailing spaces or tabs hide the entire
        // underline line without dropping following content.
        let spaced = "Title\n===  \nSub\n---\t\r\nbody";
        assert_eq!(preview(spaced, spaced.len()), "Title\nSub\nbody");

        // Bare CR after the underline does not swallow following text on the
        // same LF-delimited line, and a trailing lone CR keeps the EOF caret
        // on the last row.
        let bare_cr = "Title\n---\rFollowing\n";
        let cr_preview = preview(bare_cr, bare_cr.len());
        assert!(cr_preview.contains("Following"), "got: {cr_preview:?}");

        let lone_cr_eof = "intro\n\nTitle\n---\r";
        let cr_eof_page = layout(lone_cr_eof, lone_cr_eof.len(), 60, 20, true);
        assert_eq!(cr_eof_page.caret.0, cr_eof_page.rows.len() - 1);
        assert!(cr_eof_page.caret.1 > 0);

        // CR-only documents do not bleed Setext heading styles across earlier
        // content on the same LF-delimited line.
        let cr_only = "plain\rTitle\r===";
        let cr_only_page = layout(cr_only, cr_only.len(), 60, 20, true);
        assert_eq!(cr_only_page.rows[0].heading, None);

        // Repeated Setext headings extend the viewport window whenever either
        // H1 or H2 falls back to normal scale (plain mode or narrow Kitty).
        let many: String = (0..40).map(|i| format!("H{i}\n===\n")).collect();
        let rope = crop::Rope::from(many.as_str());
        let many_prev = crate::markdown::Preview::new(&many, &mut cache);
        for (width, kitty) in [(60, false), (6, true)] {
            let view = crate::layout::View {
                width,
                height: 20,
                kitty,
                explicit_width: false,
            };
            let win = view.window(&rope, &many_prev, 0);
            let win_page = view.page(&win, &many_prev, Selection::at(0), Default::default());
            assert!(
                win_page.rows.len() >= usize::from(view.height),
                "width={width} kitty={kitty}: expected >= {} rows, got {}",
                view.height,
                win_page.rows.len()
            );
        }

        // Setext headings inside a collapsed `<details>` block are not counted
        // twice when sizing the viewport window, and bare-CR Setext headings
        // return identical counts before and after warming the window cache.
        let in_details = "<details><summary>S</summary>\n\nInner\n===\n\n</details>\n";
        let details_prev = crate::markdown::Preview::new(in_details, &mut cache);
        assert_eq!(
            details_prev.extra_setext_lines_in(0..in_details.len(), &Default::default()),
            0
        );
        let bare_cr_setext = "Title\n===\r\n";
        let cr_only_setext = "Title\n===\r";
        let cr_prev = crate::markdown::Preview::new(cr_only_setext, &mut cache);
        assert_eq!(
            cr_prev.extra_setext_lines_in(0..cr_only_setext.len(), &Default::default()),
            0
        );
        let _ = cr_prev.window(0..cr_only_setext.len());
        assert_eq!(
            cr_prev.extra_setext_lines_in(0..cr_only_setext.len(), &Default::default()),
            0
        );
        let crlf_prev = crate::markdown::Preview::new(bare_cr_setext, &mut cache);
        assert_eq!(
            crlf_prev.extra_setext_lines_in(0..bare_cr_setext.len(), &Default::default()),
            1
        );
    }

    #[test]
    fn atx_heading_attributes_hide_until_edited_or_matched() {
        let doc = "# Alpha {#intro .lead}\n## Beta ## {#sec}\n### Gamma {#g} ###  \nend\n";
        assert_eq!(preview(doc, doc.len()), "Alpha\nBeta\nGamma\nend\n");
        // Cursor inside the heading reveals `#` and `{#intro .lead}`.
        assert_eq!(
            preview(doc, 3),
            "# Alpha {#intro .lead}\nBeta\nGamma\nend\n"
        );
        // Active search match inside `{#sec}` reveals that heading's syntax
        // while keeping other headings clean.
        let sec = doc.find("sec").unwrap();
        let mut cache = crate::markdown::SyntaxCache::default();
        let index = crate::markdown::parse(doc, &mut cache);
        let md = index.formats(doc, 0..doc.len(), doc.len(), Some(&(sec..sec + 3)));
        assert!(!md.formats[sec].is_hidden());
        assert!(md.formats[doc.find("intro").unwrap()].is_hidden());
    }
}
