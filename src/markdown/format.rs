use std::ops::Range;

use ratatui::style::Color;
use ratatui::style::Modifier;

use super::Callout;
use super::Format;
use super::Formats;
use super::Index;
use super::Markdown;
use super::Style;
use super::Task;
use super::Visibility;
use super::step_quote_marker;

impl Index {
    pub fn formats(
        &self,
        text: &str,
        window: Range<usize>,
        cursor: usize,
        active_match: Option<&Range<usize>>,
    ) -> Markdown {
        let base = window.start;
        let mut result = vec![Format::default(); window.len() + 1];
        let mut revealed = 0;
        let mut links = Vec::new();
        let mut tasks = Vec::new();
        let mut images = Vec::new();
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
                        format.modifiers |= Modifier::UNDERLINED;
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
                        format.foreground = Color::Cyan;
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
                            result[start].foreground =
                                if checked { Color::Green } else { Color::Cyan };
                            hide(&mut result, start + 1..end, Visibility::HiddenClosing);
                        }
                    }
                    continue;
                }
                Style::Bullet(depth) => {
                    if range.start >= base {
                        bullet_item(
                            text,
                            base,
                            range.start..range.end.min(window.end),
                            depth,
                            cursor,
                            active_match,
                            &mut result,
                        );
                    }
                    continue;
                }
                Style::BlockQuote {
                    depth,
                    container_col,
                    callout,
                } => {
                    blockquote(
                        text,
                        base,
                        range,
                        depth,
                        container_col,
                        callout,
                        cursor,
                        active_match,
                        &mut result,
                    );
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
                Style::Heading(level) => {
                    if range.start >= base {
                        heading(text, range.start - base, level, local_cursor, &mut result);
                    }
                    continue;
                }
                Style::Number(number) => {
                    if range.start >= base {
                        number_item(
                            &mut result,
                            &text[local(range.start)..local(range.end)],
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
                        format.foreground = color;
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
    source: &str,
    offset: usize,
    number: u64,
    cursor: usize,
    active_match: Option<&Range<usize>>,
) {
    // The parser includes optional indentation in the item range.
    let marker = source.trim_start_matches([' ', '\t']);
    let start = offset + (source.len() - marker.len());
    let digits = marker.bytes().take_while(u8::is_ascii_digit).count();
    let end = start + digits;
    // Keep the original digits editable, even when the preview is shorter.
    if digits == 0
        || (start..=end).contains(&cursor)
        || active_match.is_some_and(|m| m.start < end && start < m.end)
    {
        return;
    }
    // Preserve individual click targets when the source is already correct.
    if marker[..digits] == number.to_string() {
        return;
    }
    formats[start].list_number = Some(number);
    hide(formats, start + 1..end, Visibility::HiddenClosing);
}

fn bullet_item(
    text: &str,
    base: usize,
    range: Range<usize>,
    depth: u8,
    cursor: usize,
    active_match: Option<&Range<usize>>,
    formats: &mut [Format],
) {
    let source = &text[range.start - base..range.end - base];
    let ws = source.len() - source.trim_start_matches([' ', '\t']).len();
    let rest = &source[ws..];
    let Some(marker) = rest.as_bytes().first().copied() else {
        return;
    };
    if !matches!(marker, b'-' | b'*' | b'+') {
        return;
    }
    if rest
        .as_bytes()
        .get(1)
        .is_some_and(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
    {
        return;
    }
    let pos = range.start + ws;
    if (pos..=pos + 1).contains(&cursor) || active_match.is_some_and(|m| overlaps(m, pos..pos + 1))
    {
        return;
    }
    let local = pos - base;
    formats[local].replacement = Some(match depth {
        0 => "\u{2022}",
        1 => "\u{25E6}",
        _ => "\u{25AA}",
    });
    formats[local].foreground = Color::Cyan;
}

#[allow(clippy::too_many_arguments)]
fn blockquote(
    text: &str,
    base: usize,
    range: &Range<usize>,
    depth: u8,
    container_col: u16,
    callout: Option<Callout>,
    cursor: usize,
    active_match: Option<&Range<usize>>,
    formats: &mut [Format],
) {
    let color = callout.map_or(Color::DarkGray, Callout::color);
    let win_end = base + text.len();
    let scan_end = range.end.min(win_end) - base;
    let first_line_start = if range.start >= base {
        text[..range.start - base].rfind('\n').map_or(0, |i| i + 1)
    } else {
        0
    };
    let mut line_start = first_line_start;
    while line_start < scan_end {
        let line_end = text[line_start..scan_end]
            .find('\n')
            .map_or(scan_end, |i| line_start + i);
        let raw_line = text[line_start..line_end].trim_end_matches('\r');
        let line_len = raw_line.len();
        let is_first_line =
            base + line_start <= range.start && range.start < base + line_start + line_len;
        let bar_rel = if is_first_line {
            let rel = range.start - (base + line_start);
            (raw_line.as_bytes().get(rel) == Some(&b'>'))
                .then_some(rel)
                .or_else(|| nth_quote_marker(raw_line, depth, container_col))
        } else {
            nth_quote_marker(raw_line, depth, container_col)
        };
        if let Some(bar_rel) = bar_rel {
            let bar_local = line_start + bar_rel;
            let bar_global = base + bar_local;
            if bar_global >= range.start && bar_global < range.end {
                let revealed = (bar_global..=bar_global + 1).contains(&cursor)
                    || active_match.is_some_and(|m| overlaps(m, bar_global..bar_global + 1));
                if !revealed {
                    formats[bar_local].replacement = Some("\u{2502}");
                    formats[bar_local].foreground = color;
                }
            }
            if let Some(kind) = callout
                && is_first_line
            {
                style_callout_header(
                    raw_line,
                    bar_rel + 1,
                    base + line_start,
                    line_start,
                    kind,
                    cursor,
                    active_match,
                    formats,
                );
            }
        }
        line_start = if line_end < scan_end {
            line_end + 1
        } else {
            scan_end
        };
    }
}

fn nth_quote_marker(
    line: &str,
    depth: u8,
    container_col: u16,
) -> Option<usize> {
    let min_base = usize::from(container_col);
    let mut pos = 0;
    let mut col = 0;
    let mut base_col = min_base;
    for seen in 0..=depth {
        let step = step_quote_marker(line, pos, col, base_col)?;
        if seen == depth {
            return Some(step.marker_byte);
        }
        pos = step.next_byte;
        col = step.next_col;
        base_col = step.next_base_col.max(min_base);
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn style_callout_header(
    line: &str,
    after_bar: usize,
    line_global: usize,
    line_local: usize,
    kind: Callout,
    cursor: usize,
    active_match: Option<&Range<usize>>,
    formats: &mut [Format],
) {
    let rest = &line[after_bar..];
    let ws = rest.len() - rest.trim_start_matches([' ', '\t']).len();
    let trimmed = &rest[ws..];
    let tag = kind.tag();
    if trimmed.len() < tag.len() || !trimmed[..tag.len()].eq_ignore_ascii_case(tag) {
        return;
    }
    if !trimmed[tag.len()..].trim().is_empty() {
        return;
    }
    let tag_local_start = line_local + after_bar + ws;
    let tag_local_end = tag_local_start + tag.len();
    let tag_global_start = line_global + after_bar + ws;
    let tag_global_end = tag_global_start + tag.len();
    let color = kind.color();
    for format in &mut formats[tag_local_start..tag_local_end] {
        format.modifiers |= Modifier::BOLD;
        format.foreground = color;
    }
    let revealed = (tag_global_start..=tag_global_end).contains(&cursor)
        || active_match.is_some_and(|m| overlaps(m, tag_global_start..tag_global_end));
    if !revealed {
        hide(
            formats,
            tag_local_start..tag_local_start + 2,
            Visibility::HiddenOpening,
        );
        hide(
            formats,
            tag_local_end - 1..tag_local_end,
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
    let local_start = range.start - base;
    let raw = text[local_start..range.end - base].trim_end_matches(['\r', '\n']);
    if raw.is_empty() {
        return;
    }
    let ws = raw.len() - raw.trim_start_matches([' ', '\t']).len();
    if ws >= raw.len() {
        return;
    }
    let full_line_start = text[..local_start].rfind('\n').map_or(0, |i| i + 1);
    let local_end = local_start + raw.len();
    let global_line_start = base + full_line_start;
    let global_line_end = base + local_end;
    if (global_line_start..=global_line_end).contains(&cursor)
        || active_match.is_some_and(|m| overlaps(m, global_line_start..global_line_end))
    {
        return;
    }
    let marker = local_start + ws;
    formats[marker].rule = true;
    formats[marker].foreground = Color::DarkGray;
    if marker + 1 < local_end {
        hide(formats, marker + 1..local_end, Visibility::HiddenClosing);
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

fn heading(
    text: &str,
    start: usize,
    level: usize,
    cursor: usize,
    formats: &mut [Format],
) {
    let line = text[start..]
        .split('\n')
        .next()
        .unwrap()
        .trim_end_matches('\r');
    // CommonMark also accepts bare hashes and Setext headings.
    if !line.starts_with(&"#".repeat(level))
        || !matches!(line.as_bytes().get(level), Some(b' ' | b'\t'))
    {
        return;
    }
    let first = text[..start].rfind('\n').map_or(0, |i| i + 1);
    let end = start + line.len();
    for format in &mut formats[first..=end] {
        format.heading = Some(level);
        format.modifiers |= Modifier::BOLD;
    }
    if !(first..=end).contains(&cursor) {
        let body = line[level..].trim_start_matches([' ', '\t']);
        hide(formats, start..end - body.len(), Visibility::HiddenOpening);
        let trimmed = line.trim_end();
        let body = trimmed.trim_end_matches('#');
        if body.len() > level && body.ends_with([' ', '\t']) && body != trimmed {
            hide(
                formats,
                start + body.trim_end().len()..end,
                Visibility::HiddenClosing,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;
    use std::time::Instant;

    use crossterm::event::KeyCode;
    use crossterm::event::KeyModifiers;
    use ratatui::style::Modifier;

    use crate::document::Document;
    use crate::editor::Action;
    use crate::editor::key_action;
    use crate::layout::test_layout as layout;
    use crate::layout::test_preview as preview;
    use crate::markdown::Target;
    use crate::render::scaled;
    use crate::selection::Selection;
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
                    glyph.modifiers.contains(Modifier::UNDERLINED),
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
        assert_eq!(glyphs[0].modifiers, Modifier::ITALIC | Modifier::BOLD);
        assert_eq!(glyphs[5].modifiers, Modifier::ITALIC);
        assert_eq!(glyphs[9].modifiers, Modifier::BOLD);
        assert_eq!(preview(text, 0), "both one two");
        for i in 1..10 {
            assert_eq!(preview(text, i), "_**both**_ one two");
            let revealed = layout(text, i, 80, 24, true);
            let glyphs = &revealed.rows[0].glyphs;
            assert_eq!(glyphs[0].modifiers, Modifier::ITALIC);
            assert_eq!(glyphs[9].modifiers, Modifier::ITALIC);
            for g in &glyphs[1..9] {
                assert_eq!(g.modifiers, Modifier::ITALIC | Modifier::BOLD);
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
            ("`some code`", Modifier::REVERSED),
            ("``a ` b``", Modifier::REVERSED),
            ("**bold**", Modifier::BOLD),
            ("*italic*", Modifier::ITALIC),
            ("~~strike~~", Modifier::CROSSED_OUT),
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

        // Live editing inside `some code` keeps REVERSED styling on the text
        // and both backticks until a surrounding backtick is removed, and
        // restores it once surrounded again.
        let mut doc = Document::new("`some code`".into());
        let mut cursor = doc.source().find("code").unwrap();
        let check_all_modifiers = |source: &str, cursor: usize, expected: Modifier| {
            let page = layout(source, cursor, 80, 24, false);
            assert!(
                page.rows[0].glyphs.iter().all(|g| g.modifiers == expected),
                "expected {expected:?} for {source:?} at cursor {cursor}"
            );
        };
        check_all_modifiers(doc.source(), cursor, Modifier::REVERSED);
        cursor = doc.replace(Selection::at(cursor), cursor..cursor, "my ", None);
        assert_eq!(doc.source(), "`some my code`");
        check_all_modifiers(doc.source(), cursor, Modifier::REVERSED);

        // Delete the closing backtick: styling disappears.
        let end = doc.source().len();
        cursor = doc.replace(Selection::at(end), end - 1..end, "", None);
        assert_eq!(doc.source(), "`some my code");
        check_all_modifiers(doc.source(), cursor, Modifier::empty());

        // Restore the closing backtick and move back inside: styling returns,
        // including both backticks.
        cursor = doc.replace(Selection::at(cursor), cursor..cursor, "`", None);
        assert_eq!(doc.source(), "`some my code`");
        check_all_modifiers(doc.source(), cursor - 1, Modifier::REVERSED);

        // Delete the opening backtick: styling disappears.
        cursor = doc.replace(Selection::at(1), 0..1, "", None);
        assert_eq!(doc.source(), "some my code`");
        check_all_modifiers(doc.source(), cursor, Modifier::empty());

        // Nested bold + inline code keeps BOLD on outer markers and
        // BOLD|REVERSED on the inner backticks and code while editing inside.
        let nested = "**`code`**";
        let page = layout(nested, 4, 80, 24, false);
        assert_eq!(preview(nested, 4), nested);
        for (idx, g) in page.rows[0].glyphs.iter().enumerate() {
            let expected = if (2..8).contains(&idx) {
                Modifier::BOLD | Modifier::REVERSED
            } else {
                Modifier::BOLD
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
                .all(|g| g.modifiers.contains(Modifier::REVERSED))
        );

        let heading = "# `xy`";
        let heading_page = layout(heading, 3, 40, 10, true);
        assert_eq!(preview(heading, 3), "# `xy`");
        for (idx, g) in heading_page.rows[0].glyphs.iter().enumerate() {
            let expected = if idx >= 2 {
                Modifier::BOLD | Modifier::REVERSED
            } else {
                Modifier::BOLD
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
        use ratatui::style::Color;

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
            ("NOTE", Color::Blue),
            ("TIP", Color::Green),
            ("IMPORTANT", Color::Magenta),
            ("WARNING", Color::Yellow),
            ("CAUTION", Color::Red),
        ] {
            let doc = format!("> [!{tag}]\n> Body text\n");
            let page = layout(&doc, doc.len(), 40, 10, false);
            let row0: String = page.rows[0].glyphs.iter().map(|g| g.text).collect();
            let row1: String = page.rows[1].glyphs.iter().map(|g| g.text).collect();
            assert_eq!(row0, format!("\u{2502} {tag}"));
            assert_eq!(row1, "\u{2502} Body text");
            assert_eq!(page.rows[0].glyphs[0].foreground, expected_color);
            assert_eq!(page.rows[1].glyphs[0].foreground, expected_color);
            assert_eq!(page.rows[0].glyphs[2].foreground, expected_color);
            assert!(page.rows[0].glyphs[2].modifiers.contains(Modifier::BOLD));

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
        assert_eq!(page.rows[2].glyphs[0].foreground, Color::DarkGray);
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
        use ratatui::style::Color;

        // 7. Blockquotes and callouts inside lists render vertical bars and
        //    callout styling on line 1.
        let lq = "- > [!NOTE]\n  > body\n";
        let page = layout(lq, lq.len(), 40, 10, false);
        let row0: String = page.rows[0].glyphs.iter().map(|g| g.text).collect();
        let row1: String = page.rows[1].glyphs.iter().map(|g| g.text).collect();
        assert_eq!(row0, "\u{2022} \u{2502} NOTE");
        assert_eq!(row1, "  \u{2502} body");
        assert_eq!(page.rows[0].glyphs[2].foreground, Color::Blue);
        assert_eq!(page.rows[1].glyphs[2].foreground, Color::Blue);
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
}
