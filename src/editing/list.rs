use std::ops::Range;

use crop::Rope;

use super::EditDelta;
use super::EditOp;
use super::doc::list_marker_width;
use super::doc::task_marker_len;
use crate::markdown;
use crate::markdown::BlockContext;
use crate::markdown::Preview;
use crate::markdown::advance_columns;
use crate::selection::Selection;

pub fn smart_enter(
    text: &Rope,
    selection: Selection,
    newline: &str,
    preview: &Preview,
) -> Option<EditOp> {
    if !selection.range().is_empty() {
        return None;
    }
    let cursor = selection.cursor.min(text.byte_len());
    let context = preview.block_context_at(cursor);
    if context == BlockContext::Suppressed {
        return None;
    }
    let line_idx = text.line_of_byte(cursor);
    let line_start = text.byte_of_line(line_idx);
    let raw_line = if line_idx < text.line_len() {
        text.line(line_idx).to_string()
    } else {
        String::new()
    };
    let line = raw_line.trim_end_matches('\r');
    let line_content_end = line_start + line.len();
    let has_list_item = preview.has_list_item_in(line_start..line_content_end);
    let quote_cols = preview.quote_cols_in(line_start..line_content_end);
    let prefix = parse_line_prefix(line, &quote_cols)?;
    if prefix.is_list && !has_list_item {
        // CommonMark does not parse lines such as `2. ` or empty `- ` directly
        // after a paragraph as list items. Fall back to plain blockquote
        // continuation if inside a quote, otherwise let normal Enter run.
        if prefix.quote_len == 0 {
            return None;
        }
        let quote_end = line_start + prefix.quote_len;
        if cursor < quote_end {
            return None;
        }
        let mut quote = line[..prefix.quote_len].to_owned();
        if !quote.ends_with([' ', '\t']) {
            quote.push(' ');
        }
        let inserted = format!("{newline}{quote}");
        let next_cursor = cursor + inserted.len();
        return Some(EditOp {
            range: cursor..cursor,
            replacement: inserted,
            selection: Selection::at(next_cursor),
            deltas: None,
        });
    }
    let prefix_end = line_start + prefix.len;
    if cursor < prefix_end {
        return None;
    }
    if line[prefix.len..].trim().is_empty() {
        return Some(EditOp {
            range: line_start..line_content_end,
            replacement: prefix.empty_keep.clone(),
            selection: Selection::at(line_start + prefix.empty_keep.len()),
            deltas: None,
        });
    }
    // On an actual parsed fenced-code opener inside a list (e.g. "- ~~~",
    // "> - ~~~"), continue only an enclosing top-level blockquote prefix
    // instead of repeating a list marker into the code block.
    if context == BlockContext::FencedCodeOpening && prefix.innermost_is_list {
        if prefix.quote_len == 0 {
            return None;
        }
        let mut quote = line[..prefix.quote_len].to_owned();
        if !quote.ends_with([' ', '\t']) {
            quote.push(' ');
        }
        let inserted = format!("{newline}{quote}");
        let next_cursor = cursor + inserted.len();
        return Some(EditOp {
            range: cursor..cursor,
            replacement: inserted,
            selection: Selection::at(next_cursor),
            deltas: None,
        });
    }
    let inserted = format!("{newline}{}", prefix.continuation);
    let next_cursor = cursor + inserted.len();
    Some(EditOp {
        range: cursor..cursor,
        replacement: inserted,
        selection: Selection::at(next_cursor),
        deltas: None,
    })
}

pub fn indent_list(
    text: &Rope,
    selection: Selection,
    outdent: bool,
    preview: &Preview,
) -> Option<EditOp> {
    let range = selection.range();
    let len = text.byte_len();
    let start = range.start.min(len);
    let end = range.end.min(len);
    if preview.block_context_at(start) == BlockContext::Suppressed {
        return None;
    }
    let first_line_idx = text.line_of_byte(start);
    let first_line_start = text.byte_of_line(first_line_idx);
    let effective_end = if end > start && text.byte(end - 1) == b'\n' {
        end - 1
    } else {
        end
    };
    let last_line_idx = text.line_of_byte(effective_end);
    let last_line_end = if last_line_idx < text.line_len() {
        text.byte_of_line(last_line_idx) + text.line(last_line_idx).byte_len()
    } else {
        len
    };
    let has_parsed_list_item = preview.has_list_item_in(first_line_start..last_line_end);

    let block = text.byte_slice(first_line_start..last_line_end).to_string();
    let first_line = block
        .split('\n')
        .next()
        .unwrap_or("")
        .trim_end_matches('\r');
    let mut has_list_line = false;
    let mut scan_offset = first_line_start;
    for raw_line in block.split('\n') {
        let line = raw_line.trim_end_matches('\r');
        let quote_cols = preview.quote_cols_in(scan_offset..scan_offset + line.len());
        if parse_line_prefix(line, &quote_cols).is_some_and(|p| p.is_list) {
            has_list_line = true;
            break;
        }
        scan_offset += raw_line.len() + 1;
    }
    if !outdent && (!has_list_line || !has_parsed_list_item) {
        return None;
    }

    let step = list_indent_step(text, first_line_idx, first_line, outdent, preview);
    let spaces = " ".repeat(step);

    let mut out = String::with_capacity(block.len() + step * 2);
    let mut deltas = Vec::new();
    let mut new_anchor = selection.anchor;
    let mut new_cursor = selection.cursor;
    let mut changed = false;
    let mut line_offset = first_line_start;
    let mut delta: isize = 0;

    for (idx, raw_line) in block.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let line = raw_line.trim_end_matches('\r');
        let quote_cols = preview.quote_cols_in(line_offset..line_offset + line.len());
        let quote_len = quote_prefix_len(line, &quote_cols);
        let insert_pos = line_offset + quote_len;
        if !outdent {
            out.push_str(&raw_line[..quote_len]);
            out.push_str(&spaces);
            out.push_str(&raw_line[quote_len..]);
            changed = true;
            deltas.push(EditDelta {
                start: insert_pos,
                removed_len: 0,
                inserted_len: step,
            });
            if selection.anchor >= insert_pos {
                new_anchor = new_anchor.saturating_add(step);
            }
            if selection.cursor >= insert_pos {
                new_cursor = new_cursor.saturating_add(step);
            }
            delta += step as isize;
        } else {
            let after_quote = &raw_line[quote_len..];
            let base_col = advance_columns(0, &raw_line[..quote_len]);
            let (remove, pad_spaces) = outdent_leading_ws(after_quote, base_col, step);
            out.push_str(&raw_line[..quote_len]);
            for _ in 0..pad_spaces {
                out.push(' ');
            }
            out.push_str(&after_quote[remove..]);
            if remove > 0 {
                changed = true;
                deltas.push(EditDelta {
                    start: insert_pos,
                    removed_len: remove,
                    inserted_len: pad_spaces,
                });
                let remove_range = insert_pos..insert_pos + remove;
                new_anchor = shift_after_replace(
                    selection.anchor,
                    new_anchor,
                    &remove_range,
                    pad_spaces,
                    delta,
                );
                new_cursor = shift_after_replace(
                    selection.cursor,
                    new_cursor,
                    &remove_range,
                    pad_spaces,
                    delta,
                );
                delta += pad_spaces as isize - remove as isize;
            }
        }
        line_offset += raw_line.len() + 1;
    }

    if !changed {
        return None;
    }
    Some(EditOp {
        range: first_line_start..last_line_end,
        replacement: out,
        selection: Selection {
            anchor: new_anchor,
            cursor: new_cursor,
            drag_reveal: None,
        },
        deltas: Some(deltas),
    })
}

fn list_indent_step(
    text: &Rope,
    first_line_idx: usize,
    first_line: &str,
    outdent: bool,
    preview: &Preview,
) -> usize {
    let first_start = text.byte_of_line(first_line_idx);
    let first_quote_cols = preview.quote_cols_in(first_start..first_start + first_line.len());
    let quote_len = quote_prefix_len(first_line, &first_quote_cols);
    let quote = &first_line[..quote_len];
    let cur_indent = leading_indent_cols(first_line, quote_len);

    // Look upward line-by-line for the enclosing list item at the same quote
    // nesting so ordered items and padded markers nest cleanly without
    // materializing the whole document.
    let mut min_nonlist_indent = usize::MAX;
    for line_idx in (0..first_line_idx).rev() {
        let raw = text.line(line_idx).to_string();
        let prev = raw.trim_end_matches('\r');
        if prev.trim().is_empty() {
            continue;
        }
        let prev_start = text.byte_of_line(line_idx);
        let prev_quote_cols = preview.quote_cols_in(prev_start..prev_start + prev.len());
        let prev_quote_len = quote_prefix_len(prev, &prev_quote_cols);
        if &prev[..prev_quote_len] != quote {
            break;
        }
        let prev_indent = leading_indent_cols(prev, prev_quote_len);
        let Some(prefix) = parse_line_prefix(prev, &prev_quote_cols) else {
            // Skip indented continuation lines that could belong to an
            // enclosing list item; record their minimum indent so unrelated
            // less-indented paragraphs stop the scan.
            if prev_indent > 0 {
                min_nonlist_indent = min_nonlist_indent.min(prev_indent);
                continue;
            }
            break;
        };
        if !prefix.is_list {
            if prev_indent > 0 {
                min_nonlist_indent = min_nonlist_indent.min(prev_indent);
                continue;
            }
            break;
        }
        let content_col = prev_indent + prefix.marker_width;
        if min_nonlist_indent < content_col {
            break;
        }
        if !outdent {
            if prev_indent <= cur_indent && content_col > cur_indent {
                return (content_col - cur_indent).clamp(2, 16);
            }
        } else if prev_indent < cur_indent {
            return (cur_indent - prev_indent).clamp(1, 16);
        }
    }

    if let Some(prefix) = parse_line_prefix(first_line, &first_quote_cols)
        && prefix.is_list
    {
        return prefix.marker_width.clamp(2, 16);
    }
    2
}

fn leading_indent_cols(
    line: &str,
    quote_len: usize,
) -> usize {
    let base_col = advance_columns(0, &line[..quote_len]);
    let rest = &line[quote_len..];
    let ws_bytes = rest.len() - rest.trim_start_matches([' ', '\t']).len();
    advance_columns(base_col, &rest[..ws_bytes]) - base_col
}

fn outdent_leading_ws(
    after_quote: &str,
    base_col: usize,
    remove_cols: usize,
) -> (usize, usize) {
    let bytes = after_quote.as_bytes();
    let mut i = 0;
    let mut col = base_col;
    let mut removed = 0;
    while i < bytes.len() && removed < remove_cols {
        match bytes[i] {
            b' ' => {
                i += 1;
                col += 1;
                removed += 1;
            }
            b'\t' => {
                let next_col = (col / 4 + 1) * 4;
                let width = next_col - col;
                i += 1;
                if removed + width <= remove_cols {
                    col = next_col;
                    removed += width;
                } else {
                    let leftover_spaces = removed + width - remove_cols;
                    return (i, leftover_spaces);
                }
            }
            _ => break,
        }
    }
    (i, 0)
}

fn shift_after_replace(
    original: usize,
    current: usize,
    replaced: &Range<usize>,
    inserted: usize,
    prior_delta: isize,
) -> usize {
    if original <= replaced.start {
        current
    } else if original >= replaced.end {
        current.saturating_add_signed(inserted as isize - replaced.len() as isize)
    } else {
        replaced
            .start
            .saturating_add_signed(prior_delta)
            .saturating_add(inserted)
    }
}

struct LinePrefix {
    len: usize,
    quote_len: usize,
    marker_width: usize,
    is_list: bool,
    innermost_is_list: bool,
    empty_keep: String,
    continuation: String,
}

enum PrefixSegment<'a> {
    Quote {
        raw: &'a str,
    },
    List {
        indent: &'a str,
        outer_spaces: usize,
        next_marker: String,
    },
}

fn parse_list_marker_at(
    line: &str,
    pos: usize,
    allow_any_indent: bool,
) -> Option<(usize, usize, usize, String, bool, bool)> {
    let rest = &line[pos..];
    let indent_len = rest.len() - rest.trim_start_matches([' ', '\t']).len();
    if !allow_any_indent {
        let base_col = advance_columns(0, &line[..pos]);
        let indent_cols = advance_columns(base_col, &rest[..indent_len]) - base_col;
        if indent_cols > 3 {
            return None;
        }
    }
    let after_indent = &rest[indent_len..];
    let marker_pos = pos + indent_len;
    let marker_start_col = advance_columns(0, &line[..marker_pos]);
    let bytes = after_indent.as_bytes();

    // Unordered list or task list: "- ", "* ", "+ ", "- [ ] ", "- [x] ".
    if let Some(&marker @ (b'-' | b'*' | b'+')) = bytes.first()
        && let Some(&ws @ (b' ' | b'\t')) = bytes.get(1)
    {
        let marker_char = marker as char;
        let ws_char = ws as char;
        let (ws_bytes, marker_width) = list_marker_width(marker_start_col, 1, &after_indent[1..]);
        let after_marker_col = marker_start_col + 1;
        let pad_cols =
            advance_columns(after_marker_col, &after_indent[1..1 + ws_bytes]) - after_marker_col;
        let after_bullet = &after_indent[1 + ws_bytes..];
        if let Some(task_len) = task_marker_len(after_bullet) {
            return Some((
                indent_len,
                1 + ws_bytes + task_len,
                marker_width,
                format!("{marker_char}{ws_char}[ ] "),
                true,
                false,
            ));
        }
        return Some((
            indent_len,
            1 + ws_bytes,
            marker_width,
            format!("{marker_char}{ws_char}"),
            false,
            pad_cols >= 5,
        ));
    }

    // Ordered list or ordered task list: "1. ", "1) ", "1. [ ] ", "1. [x] ".
    let digits = after_indent.bytes().take_while(u8::is_ascii_digit).count();
    if (1..=9).contains(&digits)
        && let Some(&delim @ (b'.' | b')')) = bytes.get(digits)
        && let Some(&ws @ (b' ' | b'\t')) = bytes.get(digits + 1)
        && let Ok(num) = after_indent[..digits].parse::<u64>()
    {
        let next_num = num.saturating_add(1);
        let delim_char = delim as char;
        let ws_char = ws as char;
        let marker_len = digits + 1;
        let (ws_bytes, marker_width) =
            list_marker_width(marker_start_col, marker_len, &after_indent[marker_len..]);
        let after_marker_col = marker_start_col + marker_len;
        let pad_cols = advance_columns(
            after_marker_col,
            &after_indent[marker_len..marker_len + ws_bytes],
        ) - after_marker_col;
        let after_num = &after_indent[marker_len + ws_bytes..];
        if let Some(task_len) = task_marker_len(after_num) {
            return Some((
                indent_len,
                marker_len + ws_bytes + task_len,
                marker_width,
                format!("{next_num}{delim_char}{ws_char}[ ] "),
                true,
                false,
            ));
        }
        return Some((
            indent_len,
            marker_len + ws_bytes,
            marker_width,
            format!("{next_num}{delim_char}{ws_char}"),
            false,
            pad_cols >= 5,
        ));
    }

    None
}

fn parse_line_prefix(
    line: &str,
    quote_cols: &[usize],
) -> Option<LinePrefix> {
    let quote_len = quote_prefix_len(line, quote_cols);
    let mut segments: Vec<PrefixSegment<'_>> = Vec::new();
    let mut pos = 0;
    let mut first_list_marker_width = 0usize;
    let mut has_list = false;
    let mut last_seg_start = 0usize;

    if quote_len > 0 {
        segments.push(PrefixSegment::Quote {
            raw: &line[..quote_len],
        });
        pos = quote_len;
    }

    loop {
        if pos > quote_len {
            let nested_quote = quote_prefix_len(&line[pos..], &[]);
            if nested_quote > 0 {
                last_seg_start = pos;
                segments.push(PrefixSegment::Quote {
                    raw: &line[pos..pos + nested_quote],
                });
                pos += nested_quote;
                continue;
            }
        }
        let allow_any_indent = !has_list;
        if let Some((indent_len, full_marker_bytes, marker_width, next_marker, is_task, is_code)) =
            parse_list_marker_at(line, pos, allow_any_indent)
        {
            if !has_list {
                first_list_marker_width = marker_width;
                has_list = true;
            }
            last_seg_start = pos;
            let indent = &line[pos..pos + indent_len];
            let marker_pos = pos + indent_len;
            let next_pos = marker_pos + full_marker_bytes;
            let has_nested = !is_task
                && !is_code
                && (quote_prefix_len(&line[next_pos..], &[]) > 0
                    || parse_list_marker_at(line, next_pos, false).is_some());
            if has_nested {
                let start_col = advance_columns(0, &line[..marker_pos]);
                let end_col = advance_columns(start_col, &line[marker_pos..next_pos]);
                segments.push(PrefixSegment::List {
                    indent,
                    outer_spaces: end_col - start_col,
                    next_marker,
                });
                pos = next_pos;
                continue;
            }
            // For the innermost non-task list marker, consume just the marker
            // plus its single separating whitespace byte (preserving existing
            // cursor/empty-line semantics).
            let consumed = if is_task {
                full_marker_bytes
            } else {
                let after_indent = &line[marker_pos..];
                let marker_len = if matches!(after_indent.as_bytes()[0], b'-' | b'*' | b'+') {
                    1
                } else {
                    after_indent.bytes().take_while(u8::is_ascii_digit).count() + 1
                };
                marker_len + 1
            };
            segments.push(PrefixSegment::List {
                indent,
                outer_spaces: marker_width,
                next_marker,
            });
            pos = marker_pos + consumed;
            break;
        }
        break;
    }

    if segments.is_empty() {
        return None;
    }

    let innermost_is_list = matches!(segments.last(), Some(PrefixSegment::List { .. }));
    let empty_keep = if !has_list || segments.len() == 1 {
        String::new()
    } else if segments.len() == 2 && quote_len > 0 && innermost_is_list {
        line[..quote_len].to_owned()
    } else {
        line[..last_seg_start].to_owned()
    };

    let mut continuation = String::with_capacity(pos + 4);
    for (idx, seg) in segments.iter().enumerate() {
        let is_last = idx + 1 == segments.len();
        match seg {
            PrefixSegment::Quote { raw } => {
                continuation.push_str(raw);
                if is_last && !continuation.ends_with([' ', '\t']) {
                    continuation.push(' ');
                }
            }
            PrefixSegment::List {
                indent,
                outer_spaces,
                next_marker,
            } => {
                continuation.push_str(indent);
                if is_last {
                    continuation.push_str(next_marker);
                } else {
                    for _ in 0..*outer_spaces {
                        continuation.push(' ');
                    }
                }
            }
        }
    }

    Some(LinePrefix {
        len: pos,
        quote_len,
        marker_width: first_list_marker_width,
        is_list: has_list,
        innermost_is_list,
        empty_keep,
        continuation,
    })
}

fn quote_prefix_len(
    line: &str,
    quote_cols: &[usize],
) -> usize {
    let mut pos = 0;
    let mut col = 0;
    let mut base_col = 0;
    let mut depth = 0;
    while let Some(step) = markdown::step_quote_marker(
        line,
        pos,
        col,
        base_col.max(quote_cols.get(depth).copied().unwrap_or(0)),
    ) {
        pos = step.next_byte;
        col = step.next_col;
        base_col = step.next_base_col;
        depth += 1;
    }
    pos
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use crossterm::event::KeyCode;
    use crossterm::event::KeyModifiers;

    use crate::document::Document;
    use crate::selection::Selection;
    use crate::tabs::Tab;

    #[test]
    fn smart_enter_and_tab_continue_exit_and_indent_lists_and_quotes() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // Unordered list continues on Enter and exits on a second Enter.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("list.md".into(), Document::new("- first".into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(7);
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "- first\n- ");
        assert_eq!(editor.tabs[0].selection, Selection::at(10));
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "- first\n");
        assert_eq!(editor.tabs[0].selection, Selection::at(8));

        // Task list continues with an unchecked marker even after a checked
        // item.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "tasks.md".into(),
                Document::new("- [x] done".into()),
            )],
            false,
        );
        editor.tabs[0].selection = Selection::at(10);
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "- [x] done\n- [ ] ");

        // Ordered list increments the number automatically.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("num.md".into(), Document::new("1. one".into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(6);
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "1. one\n2. ");

        // Blockquote continues and exits on empty quote line.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("q.md".into(), Document::new("> quote".into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(7);
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "> quote\n> ");
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "> quote\n");

        // Tab indents list items by two spaces and BackTab outdents them.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "indent.md".into(),
                Document::new("- one\n- two".into()),
            )],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 2,
            cursor: 9,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "  - one\n  - two");
        press(&mut editor, KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(editor.tabs[0].document.source(), "- one\n- two");

        // Inside a fenced code block, Enter does not add list prefixes.
        let code = "```\n- item";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("code.md".into(), Document::new(code.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(code.len());
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "```\n- item\n");
    }

    #[test]
    fn list_contained_fenced_code_blocks_disable_smart_enter_and_tab() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 4. List-contained fenced code blocks disable smart Enter and Tab.
        let fenced_in_list = "- ~~~\n  - code";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "code.md".into(),
                Document::new(fenced_in_list.into()),
            )],
            false,
        );
        editor.tabs[0].selection = Selection::at(fenced_in_list.len());
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "- ~~~\n  - code\n");
    }

    #[test]
    fn tab_on_ordered_list_item_indents_to_nest_under_parent() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 5. Tab on ordered list item indents enough columns to nest under
        //    parent.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "ord.md".into(),
                Document::new("1. one\n1. two".into()),
            )],
            false,
        );
        editor.tabs[0].selection = Selection::at(10);
        press(&mut editor, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "1. one\n   1. two");
        let nested_events: Vec<_> = pulldown_cmark::Parser::new(editor.tabs[0].document.source())
            .filter(|e| {
                matches!(
                    e,
                    pulldown_cmark::Event::Start(pulldown_cmark::Tag::List(_))
                )
            })
            .collect();
        assert_eq!(nested_events.len(), 2);
        press(&mut editor, KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(editor.tabs[0].document.source(), "1. one\n1. two");

        let mut wide_ord = crate::editor::Editor::new(
            vec![Tab::new(
                "wide.md".into(),
                Document::new("10. ten\n1. sub".into()),
            )],
            false,
        );
        wide_ord.tabs[0].selection = Selection::at(11);
        press(&mut wide_ord, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(wide_ord.tabs[0].document.source(), "10. ten\n    1. sub");
        let wide_nested: Vec<_> = pulldown_cmark::Parser::new(wide_ord.tabs[0].document.source())
            .filter(|e| {
                matches!(
                    e,
                    pulldown_cmark::Event::Start(pulldown_cmark::Tag::List(_))
                )
            })
            .collect();
        assert_eq!(wide_nested.len(), 2);
    }

    #[test]
    fn outdent_across_continuation_line_aligns_with_enclosing_parent() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 9. Outdent across a continuation line aligns with the enclosing
        //    parent.
        let cont = "- root\n  - parent\n    continued\n    1. child";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("cont.md".into(), Document::new(cont.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(cont.len());
        press(&mut editor, KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(
            editor.tabs[0].document.source(),
            "- root\n  - parent\n    continued\n  1. child"
        );
    }

    #[test]
    fn enter_on_quoted_and_list_opening_fence_lines() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 10. Enter on the opening fence line of a quoted code block continues
        //     "> ", while list-opened fences do not repeat the list marker.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("qf.md".into(), Document::new("> ~~~".into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(5);
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "> ~~~\n> ");

        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("lf.md".into(), Document::new("- ~~~".into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(5);
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "- ~~~\n");
    }

    #[test]
    fn parsed_fence_context_and_unrelated_paragraph_stop_indent_scan() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 12. Parsed fence context distinguishes task text ("- [x] ~~~") from
        //     real nested fences ("- > ~~~"), and unrelated indented paragraphs
        //     stop the list-indent parent scan.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("tf.md".into(), Document::new("- [x] ~~~".into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(9);
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "- [x] ~~~\n- [ ] ");

        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("nqf.md".into(), Document::new("- > ~~~".into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(7);
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "- > ~~~\n  > ");

        let sep = "10. old\n\n paragraph\n\n- new";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("sep.md".into(), Document::new(sep.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(sep.len());
        press(&mut editor, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(
            editor.tabs[0].document.source(),
            "10. old\n\n paragraph\n\n  - new"
        );
    }

    #[test]
    fn indented_code_and_thematic_breaks_suppress_smart_list_edits() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 2. Indented code and thematic breaks do not trigger smart list
        //    continuation.
        for sample in ["    - code", "- - -"] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("blk.md".into(), Document::new(sample.into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(sample.len());
            press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
            assert_eq!(editor.tabs[0].document.source(), format!("{sample}\n"));
        }
    }

    #[test]
    fn padded_list_markers_compute_actual_content_column() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 3. Padded list markers ("-   parent") compute actual content column
        //    width.
        let padded = "-   parent\n- child";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("pad.md".into(), Document::new(padded.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(padded.len());
        press(&mut editor, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "-   parent\n    - child");
        let list_count = pulldown_cmark::Parser::new(editor.tabs[0].document.source())
            .filter(|e| {
                matches!(
                    e,
                    pulldown_cmark::Event::Start(pulldown_cmark::Tag::List(_))
                )
            })
            .count();
        assert_eq!(list_count, 2);
    }

    #[test]
    fn ordered_task_lists_continue_unchecked_and_exit_when_empty() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 4. Ordered task lists continue with an unchecked marker and exit when
        //    empty.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "otask.md".into(),
                Document::new("1. [x] done".into()),
            )],
            false,
        );
        editor.tabs[0].selection = Selection::at(11);
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "1. [x] done\n2. [ ] ");
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "1. [x] done\n");
    }

    #[test]
    fn indented_code_block_suppresses_tab_list_indentation() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 4. Indented code block suppresses Tab list-indentation even at column
        //    0.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("ic.md".into(), Document::new("    - code".into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(0);
        press(&mut editor, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "\t    - code");
    }

    #[test]
    fn raw_html_blocks_and_yaml_frontmatter_suppress_smart_list_continuation() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 5. Raw HTML blocks and YAML frontmatter suppress smart list
        //    continuation.
        let html = "<pre>\n- code\n</pre>";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("h.md".into(), Document::new(html.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(html.find("\n</pre>").unwrap());
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "<pre>\n- code\n\n</pre>");

        let fm = "---\ntext: |\n  - code\n---\nbody";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("fm.md".into(), Document::new(fm.into()))],
            false,
        );
        editor.tabs[0].details_open.insert(0, true);
        editor.tabs[0].selection = Selection::at(fm.find("\n---").unwrap());
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            editor.tabs[0].document.source(),
            "---\ntext: |\n  - code\n\n---\nbody"
        );
    }

    #[test]
    fn tab_and_shift_tab_on_multibyte_utf8_list_selection() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 1. Tab/Shift-Tab on a list selection ending in a multibyte UTF-8
        //    character does not panic.
        let utf8_list = "- 界";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("u.md".into(), Document::new(utf8_list.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 0,
            cursor: utf8_list.len(),
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "  - 界");
        press(&mut editor, KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(editor.tabs[0].document.source(), "- 界");
    }

    #[test]
    fn outdenting_tab_indented_child_removes_only_parent_columns() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 4. Outdenting a tab-indented child under a 2-space parent removes
        //    only 2 columns.
        let tab_list = "- outer\n  - parent\n\t- child";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("tl.md".into(), Document::new(tab_list.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(tab_list.len());
        press(&mut editor, KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(
            editor.tabs[0].document.source(),
            "- outer\n  - parent\n  - child"
        );
    }

    #[test]
    fn empty_task_marker_without_trailing_space_clears_on_enter() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 5. Empty task marker without trailing space clears cleanly on Enter.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("et.md".into(), Document::new("- [ ]\n".into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(5);
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "\n");
    }

    #[test]
    fn smart_enter_continues_innermost_nested_container() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 3. Smart Enter continues the innermost container when multiple
        //    containers start on the same line, indenting enclosing list
        //    markers cleanly.
        for (initial, expected) in [
            ("- - first", "- - first\n  - "),
            ("- > quote", "- > quote\n  > "),
            ("1. - first", "1. - first\n   - "),
            ("10. - [x] done", "10. - [x] done\n    - [ ] "),
            ("> - - first", "> - - first\n>   - "),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("ne.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(initial.len());
            press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
            assert_eq!(editor.tabs[0].document.source(), expected, "{initial:?}");
        }
    }

    #[test]
    fn smart_enter_and_list_indent_suppressed_in_multiline_inline_code() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 2. Smart Enter and list indentation are suppressed inside multiline
        //    inline code spans (`first\n2. second`).
        let code_doc = "`first\n2. second`";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("mic.md".into(), Document::new(code_doc.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(code_doc.len() - 1);
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "`first\n2. second\n`");

        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("mic2.md".into(), Document::new(code_doc.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(code_doc.len() - 1);
        press(&mut editor, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "`first\n2. second\t`");
    }

    #[test]
    fn non_list_numbered_or_empty_marker_after_paragraph_not_continued() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 1. Non-list numbered or empty marker lines following a paragraph do
        //    not delete literal text or insert list continuations on Enter.
        for (initial, expected) in [
            ("paragraph\n2. ", "paragraph\n2. \n"),
            ("paragraph\n2. text", "paragraph\n2. text\n"),
            ("paragraph\n- ", "paragraph\n- \n"),
            ("> paragraph\n> 2. ", "> paragraph\n> 2. \n> "),
            ("1. first\n2. ", "1. first\n"),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("np.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(initial.len());
            press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
            assert_eq!(editor.tabs[0].document.source(), expected, "{initial:?}");
        }
    }

    #[test]
    fn list_indented_blockquotes_continue_and_exit_cleanly() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 3. List-indented blockquotes (`10. parent\n    > - item`) continue on
        //    Enter and indent/outdent on Tab/Shift-Tab, while lazy non-quote
        //    lines after a paragraph are left untouched.
        let list_quote = "10. parent\n    > - item";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("lq1.md".into(), Document::new(list_quote.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(list_quote.len());
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            editor.tabs[0].document.source(),
            "10. parent\n    > - item\n    > - "
        );

        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("lq2.md".into(), Document::new(list_quote.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(list_quote.len());
        press(&mut editor, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(
            editor.tabs[0].document.source(),
            "10. parent\n    >   - item"
        );
        press(&mut editor, KeyCode::BackTab, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), list_quote);

        let nested_lq = "> 10. parent\n>     > - item";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("lq3.md".into(), Document::new(nested_lq.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(nested_lq.len());
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            editor.tabs[0].document.source(),
            "> 10. parent\n>     > - item\n>     > - "
        );

        let lazy_quote = "paragraph\n    > lazy";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("lq4.md".into(), Document::new(lazy_quote.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(lazy_quote.len());
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "paragraph\n    > lazy\n");
    }
}
