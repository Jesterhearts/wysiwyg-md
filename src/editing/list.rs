use std::ops::Range;

use crop::Rope;

use super::EditDelta;
use super::EditOp;
use super::doc::advance_columns;
use super::doc::list_marker_width;
use super::doc::task_marker_len;
use crate::markdown::BlockContext;
use crate::markdown::Preview;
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
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut col = 0usize;
    let mut base_col = 0usize;
    let mut depth = 0usize;
    let mut end = 0;
    while i < bytes.len() {
        let mut ws_col = col;
        let mut j = i;
        while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
            if bytes[j] == b'\t' {
                ws_col = (ws_col / 4 + 1) * 4;
            } else {
                ws_col += 1;
            }
            j += 1;
        }
        let allowed_base = base_col.max(quote_cols.get(depth).copied().unwrap_or(0));
        if ws_col > allowed_base + 3 {
            break;
        }
        if j < bytes.len() && bytes[j] == b'>' {
            i = j + 1;
            col = ws_col + 1;
            if i < bytes.len() && bytes[i] == b' ' {
                i += 1;
                col += 1;
                base_col = col;
            } else if i < bytes.len() && bytes[i] == b'\t' {
                let next_tab = (col / 4 + 1) * 4;
                i += 1;
                if next_tab - col == 1 {
                    col = next_tab;
                    base_col = col;
                } else {
                    // Tab expands to multiple spaces; one space belongs to '>'
                    // and the rest count toward the next marker's indentation.
                    base_col = col + 1;
                    col = next_tab;
                }
            } else {
                base_col = col;
            }
            end = i;
            depth += 1;
        } else {
            break;
        }
    }
    end
}
