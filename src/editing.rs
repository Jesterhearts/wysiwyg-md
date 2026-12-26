use std::ops::Range;

use crop::Rope;

use crate::markdown::BlockContext;
use crate::selection::Selection;

#[derive(Clone, Debug, PartialEq)]
pub struct EditOp {
    pub range: Range<usize>,
    pub replacement: String,
    pub selection: Selection,
}

pub fn toggle_inline(
    source: &str,
    selection: Selection,
    marker: &str,
) -> EditOp {
    let range = selection.range();
    let m = marker.len();
    if !range.is_empty() {
        let trimmed = trim_range(source, &range);
        if trimmed.is_empty() {
            return EditOp {
                range: range.start..range.start,
                replacement: String::new(),
                selection,
            };
        }
        // CommonMark emphasis cannot cross blank-line paragraph boundaries, so
        // format or unwrap each non-empty paragraph block separately.
        if let Some(op) = toggle_inline_across_paragraphs(source, &trimmed, marker) {
            return op;
        }
        let selected = &source[range.clone()];
        if has_enclosed_marker(selected, marker) {
            let inner = &selected[m..selected.len() - m];
            return EditOp {
                range: range.clone(),
                replacement: inner.to_owned(),
                selection: Selection {
                    anchor: range.start,
                    cursor: range.start + inner.len(),
                    drag_reveal: None,
                },
            };
        }
        if has_surrounding_marker(source, &range, marker) {
            let outer = range.start - m..range.end + m;
            return EditOp {
                range: outer,
                replacement: selected.to_owned(),
                selection: Selection {
                    anchor: range.start - m,
                    cursor: range.end - m,
                    drag_reveal: None,
                },
            };
        }
        let inner = &source[trimmed.clone()];
        if has_enclosed_marker(inner, marker) {
            let unwrapped = &inner[m..inner.len() - m];
            return EditOp {
                range: trimmed.clone(),
                replacement: unwrapped.to_owned(),
                selection: Selection {
                    anchor: trimmed.start,
                    cursor: trimmed.start + unwrapped.len(),
                    drag_reveal: None,
                },
            };
        }
        if has_surrounding_marker(source, &trimmed, marker) {
            let outer = trimmed.start - m..trimmed.end + m;
            return EditOp {
                range: outer,
                replacement: inner.to_owned(),
                selection: Selection {
                    anchor: trimmed.start - m,
                    cursor: trimmed.end - m,
                    drag_reveal: None,
                },
            };
        }
        let replacement = format!("{marker}{inner}{marker}");
        return EditOp {
            range: trimmed.clone(),
            replacement,
            selection: Selection {
                anchor: trimmed.start + m,
                cursor: trimmed.end + m,
                drag_reveal: None,
            },
        };
    }

    let cursor = range.start;
    if has_surrounding_marker(source, &(cursor..cursor), marker) {
        return EditOp {
            range: cursor - m..cursor + m,
            replacement: String::new(),
            selection: Selection::at(cursor - m),
        };
    }
    EditOp {
        range: cursor..cursor,
        replacement: format!("{marker}{marker}"),
        selection: Selection::at(cursor + m),
    }
}

pub fn toggle_code(
    source: &str,
    selection: Selection,
) -> EditOp {
    let range = selection.range();
    if range.is_empty() {
        return toggle_inline(source, selection, "`");
    }
    let selected = &source[range.clone()];

    // Unwrap if the selection itself is a valid backtick code span.
    if let Some(unwrapped) = unwrap_code_span(selected) {
        return EditOp {
            range: range.clone(),
            replacement: unwrapped.to_owned(),
            selection: Selection {
                anchor: range.start,
                cursor: range.start + unwrapped.len(),
                drag_reveal: None,
            },
        };
    }

    // Unwrap if matching backtick delimiters immediately surround the selection
    // (including optional single-space code-span padding).
    if let Some((outer, inner_len)) = surrounding_code_span(source, &range) {
        let replacement = selected.to_owned();
        return EditOp {
            range: outer.clone(),
            replacement,
            selection: Selection {
                anchor: outer.start,
                cursor: outer.start + inner_len,
                drag_reveal: None,
            },
        };
    }

    // Wrap with a backtick run longer than any run inside the selection, and
    // add single-space padding when required by CommonMark code-span rules.
    let fence_len = max_backtick_run(selected) + 1;
    let fence = "`".repeat(fence_len);
    let needs_pad = selected.starts_with('`')
        || selected.ends_with('`')
        || (selected.starts_with(' ')
            && selected.ends_with(' ')
            && selected.bytes().any(|b| b != b' '));
    let pad = usize::from(needs_pad);
    let replacement = if needs_pad {
        format!("{fence} {selected} {fence}")
    } else {
        format!("{fence}{selected}{fence}")
    };
    EditOp {
        range: range.clone(),
        replacement,
        selection: Selection {
            anchor: range.start + fence_len + pad,
            cursor: range.end + fence_len + pad,
            drag_reveal: None,
        },
    }
}

pub fn insert_link(
    source: &str,
    selection: Selection,
) -> EditOp {
    let range = selection.range();
    if range.is_empty() {
        let start = range.start;
        return EditOp {
            range,
            replacement: "[text](url)".into(),
            selection: Selection {
                anchor: start + 1,
                cursor: start + 5,
                drag_reveal: None,
            },
        };
    }
    let selected = &source[range.clone()];
    let is_url = selected.starts_with("http://")
        || selected.starts_with("https://")
        || selected.starts_with("mailto:");
    if is_url {
        let start = range.start;
        return EditOp {
            range,
            replacement: format!("[]({selected})"),
            selection: Selection::at(start + 1),
        };
    }
    let start = range.start;
    let url_start = start + 1 + selected.len() + 2;
    EditOp {
        range,
        replacement: format!("[{selected}](url)"),
        selection: Selection {
            anchor: url_start,
            cursor: url_start + 3,
            drag_reveal: None,
        },
    }
}

pub fn set_heading(
    source: &str,
    selection: Selection,
    level: usize,
) -> EditOp {
    let level = level.clamp(1, 6);
    let cursor = selection.cursor.min(source.len());
    let line_start = source[..cursor].rfind('\n').map_or(0, |i| i + 1);
    let line_end = source[line_start..]
        .find('\n')
        .map_or(source.len(), |i| line_start + i);
    let line = source[line_start..line_end].trim_end_matches('\r');
    let (edit_start, prefix_len, replacement) = match existing_heading_prefix(line) {
        Some((indent, old_level, len)) if old_level == level => {
            (line_start + indent, len, String::new())
        }
        Some((indent, _, len)) => (line_start + indent, len, format!("{} ", "#".repeat(level))),
        None => {
            let lead_spaces = line.bytes().take_while(|&b| b == b' ').count();
            let indent = if lead_spaces <= 3 { lead_spaces } else { 0 };
            (line_start + indent, 0, format!("{} ", "#".repeat(level)))
        }
    };
    let edit_range = edit_start..edit_start + prefix_len;
    let new_anchor = adjust_offset(selection.anchor, &edit_range, replacement.len());
    let new_cursor = adjust_offset(selection.cursor, &edit_range, replacement.len());
    EditOp {
        range: edit_range,
        replacement,
        selection: Selection {
            anchor: new_anchor,
            cursor: new_cursor,
            drag_reveal: None,
        },
    }
}

fn toggle_inline_across_paragraphs(
    source: &str,
    range: &Range<usize>,
    marker: &str,
) -> Option<EditOp> {
    let slice = &source[range.clone()];
    let mut paragraphs: Vec<Range<usize>> = Vec::new();
    let mut para_start: Option<usize> = None;
    let mut offset = 0usize;
    for raw_line in slice.split_inclusive('\n') {
        let is_blank = raw_line.trim().is_empty();
        if is_blank {
            if let Some(start) = para_start.take() {
                let end = offset;
                let trimmed = trim_range(slice, &(start..end));
                if !trimmed.is_empty() {
                    paragraphs.push(trimmed);
                }
            }
        } else if para_start.is_none() {
            para_start = Some(offset);
        }
        offset += raw_line.len();
    }
    if let Some(start) = para_start {
        let trimmed = trim_range(slice, &(start..slice.len()));
        if !trimmed.is_empty() {
            paragraphs.push(trimmed);
        }
    }
    if paragraphs.len() < 2 {
        return None;
    }

    let m = marker.len();
    let unwrap_all = paragraphs
        .iter()
        .all(|p| has_enclosed_marker(&slice[p.clone()], marker));
    let mut out = String::with_capacity(slice.len() + paragraphs.len() * 2 * m);
    let mut cursor = 0usize;
    for p in &paragraphs {
        out.push_str(&slice[cursor..p.start]);
        let chunk = &slice[p.clone()];
        if unwrap_all {
            out.push_str(&chunk[m..chunk.len() - m]);
        } else {
            out.push_str(marker);
            out.push_str(chunk);
            out.push_str(marker);
        }
        cursor = p.end;
    }
    out.push_str(&slice[cursor..]);
    let next_end = range.start + out.len();
    Some(EditOp {
        range: range.clone(),
        replacement: out,
        selection: Selection {
            anchor: range.start,
            cursor: next_end,
            drag_reveal: None,
        },
    })
}

fn trim_range(
    source: &str,
    range: &Range<usize>,
) -> Range<usize> {
    let slice = &source[range.clone()];
    let lead = slice.len() - slice.trim_start().len();
    let trimmed = slice[lead..].trim_end();
    range.start + lead..range.start + lead + trimmed.len()
}

fn max_backtick_run(text: &str) -> usize {
    let mut best = 0;
    let mut current = 0;
    for b in text.bytes() {
        if b == b'`' {
            current += 1;
            best = best.max(current);
        } else {
            current = 0;
        }
    }
    best
}

fn contains_exact_backtick_run(
    text: &str,
    target: usize,
) -> bool {
    let mut current = 0;
    for b in text.bytes() {
        if b == b'`' {
            current += 1;
        } else {
            if current == target {
                return true;
            }
            current = 0;
        }
    }
    current == target
}

fn unwrap_code_span(selected: &str) -> Option<&str> {
    let left = selected.bytes().take_while(|&b| b == b'`').count();
    let right = selected.bytes().rev().take_while(|&b| b == b'`').count();
    if left == 0 || left != right || selected.len() < 2 * left {
        return None;
    }
    if left == selected.len() {
        return (left == 2).then_some("");
    }
    let inner = &selected[left..selected.len() - right];
    if contains_exact_backtick_run(inner, left) {
        return None;
    }
    if inner.len() >= 2
        && inner.starts_with(' ')
        && inner.ends_with(' ')
        && inner.bytes().any(|b| b != b' ')
    {
        Some(&inner[1..inner.len() - 1])
    } else {
        Some(inner)
    }
}

fn surrounding_code_span(
    source: &str,
    range: &Range<usize>,
) -> Option<(Range<usize>, usize)> {
    let before = &source[..range.start];
    let after = &source[range.end..];
    for pad in [0usize, 1usize] {
        if pad == 1 && (!before.ends_with(' ') || !after.starts_with(' ')) {
            continue;
        }
        let b_end = range.start - pad;
        let a_start = range.end + pad;
        let left = source[..b_end]
            .bytes()
            .rev()
            .take_while(|&b| b == b'`')
            .count();
        let right = source[a_start..].bytes().take_while(|&b| b == b'`').count();
        if left > 0 && left == right && !contains_exact_backtick_run(&source[b_end..a_start], left)
        {
            return Some((b_end - left..a_start + right, range.len()));
        }
    }
    None
}

fn has_enclosed_marker(
    selected: &str,
    marker: &str,
) -> bool {
    let m = marker.len();
    if selected.len() < 2 * m || !selected.starts_with(marker) || !selected.ends_with(marker) {
        return false;
    }
    if marker == "*" || marker == "**" {
        let left_stars = selected.bytes().take_while(|&b| b == b'*').count();
        let right_stars = selected.bytes().rev().take_while(|&b| b == b'*').count();
        if left_stars == selected.len() {
            return left_stars == 2 * m;
        }
        if marker == "*" && (left_stars % 2 == 0 || right_stars % 2 == 0) {
            return false;
        }
        // Verify that the opening delimiter matches the closing delimiter at
        // the end of `selected` rather than closing earlier (as in
        // "**first** and **second**").
        let mut saw_target = false;
        for (event, range) in pulldown_cmark::Parser::new(selected).into_offset_iter() {
            let is_target = matches!(
                (marker, event),
                (
                    "*",
                    pulldown_cmark::Event::Start(pulldown_cmark::Tag::Emphasis)
                ) | (
                    "**",
                    pulldown_cmark::Event::Start(pulldown_cmark::Tag::Strong)
                )
            );
            if is_target {
                let covers_whole = range.start == 0 && range.end == selected.len();
                let covers_inside_triple = marker == "**"
                    && left_stars >= 3
                    && right_stars >= 3
                    && range.start == 1
                    && range.end + 1 == selected.len();
                if covers_whole || covers_inside_triple {
                    saw_target = true;
                    break;
                }
            }
        }
        return saw_target;
    }
    true
}

fn has_surrounding_marker(
    source: &str,
    range: &Range<usize>,
    marker: &str,
) -> bool {
    let before = &source[..range.start];
    let after = &source[range.end..];
    if !before.ends_with(marker) || !after.starts_with(marker) {
        return false;
    }
    // Avoid stripping one star from a **bold** wrapper when toggling *italic*.
    if marker == "*" {
        let left_stars = before.bytes().rev().take_while(|&b| b == b'*').count();
        let right_stars = after.bytes().take_while(|&b| b == b'*').count();
        if left_stars % 2 == 0 || right_stars % 2 == 0 {
            return false;
        }
    }
    if !range.is_empty() {
        let m = marker.len();
        return has_enclosed_marker(&source[range.start - m..range.end + m], marker);
    }
    true
}

fn existing_heading_prefix(line: &str) -> Option<(usize, usize, usize)> {
    let indent = line.bytes().take_while(|&b| b == b' ').count();
    if indent > 3 {
        return None;
    }
    let rest = &line[indent..];
    let hashes = rest.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let after = &rest[hashes..];
    let ws = after
        .bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .count();
    if ws == 0 {
        return None;
    }
    Some((indent, hashes, hashes + ws))
}

fn adjust_offset(
    offset: usize,
    edit: &Range<usize>,
    inserted: usize,
) -> usize {
    if offset < edit.start {
        offset
    } else if offset >= edit.end {
        offset - edit.len() + inserted
    } else {
        edit.start + inserted
    }
}

pub fn smart_enter(
    text: &Rope,
    selection: Selection,
    newline: &str,
    context: BlockContext,
) -> Option<EditOp> {
    if context == BlockContext::Suppressed || !selection.range().is_empty() {
        return None;
    }
    let cursor = selection.cursor.min(text.byte_len());
    let line_idx = text.line_of_byte(cursor);
    let line_start = text.byte_of_line(line_idx);
    let raw_line = if line_idx < text.line_len() {
        text.line(line_idx).to_string()
    } else {
        String::new()
    };
    let line = raw_line.trim_end_matches('\r');
    let line_content_end = line_start + line.len();
    let prefix = parse_line_prefix(line)?;
    let prefix_end = line_start + prefix.len;
    if cursor < prefix_end {
        return None;
    }
    if line[prefix.len..].trim().is_empty() {
        let keep = if prefix.is_list {
            &line[..prefix.quote_len]
        } else {
            ""
        };
        return Some(EditOp {
            range: line_start..line_content_end,
            replacement: keep.to_owned(),
            selection: Selection::at(line_start + keep.len()),
        });
    }
    // On an actual parsed fenced-code opener (e.g. "> ~~~", "- ~~~", "- >
    // ~~~"), continue only an enclosing top-level blockquote prefix instead of
    // repeating any list marker into the code block.
    if context == BlockContext::FencedCodeOpening && prefix.is_list {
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
        });
    }
    let inserted = format!("{newline}{}", prefix.continuation);
    let next_cursor = cursor + inserted.len();
    Some(EditOp {
        range: cursor..cursor,
        replacement: inserted,
        selection: Selection::at(next_cursor),
    })
}

pub fn indent_list(
    text: &Rope,
    selection: Selection,
    outdent: bool,
    context: BlockContext,
) -> Option<EditOp> {
    if context == BlockContext::Suppressed {
        return None;
    }
    let range = selection.range();
    let len = text.byte_len();
    let start = range.start.min(len);
    let end = range.end.min(len);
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

    let block = text.byte_slice(first_line_start..last_line_end).to_string();
    let first_line = block
        .split('\n')
        .next()
        .unwrap_or("")
        .trim_end_matches('\r');
    let mut has_list_line = false;
    for raw_line in block.split('\n') {
        let line = raw_line.trim_end_matches('\r');
        if parse_line_prefix(line).is_some_and(|p| p.is_list) {
            has_list_line = true;
            break;
        }
    }
    if !outdent && !has_list_line {
        return None;
    }

    let step = list_indent_step(text, first_line_idx, first_line, outdent);
    let spaces = " ".repeat(step);

    let mut out = String::with_capacity(block.len() + step * 2);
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
        let quote_len = quote_prefix_len(line);
        let insert_pos = line_offset + quote_len;
        if !outdent {
            out.push_str(&raw_line[..quote_len]);
            out.push_str(&spaces);
            out.push_str(&raw_line[quote_len..]);
            changed = true;
            if selection.anchor >= insert_pos {
                new_anchor = new_anchor.saturating_add(step);
            }
            if selection.cursor >= insert_pos {
                new_cursor = new_cursor.saturating_add(step);
            }
            delta += step as isize;
        } else {
            let after_quote = &raw_line[quote_len..];
            let remove = if after_quote.starts_with('\t') {
                1
            } else {
                after_quote
                    .bytes()
                    .take_while(|&b| b == b' ')
                    .count()
                    .min(step)
            };
            out.push_str(&raw_line[..quote_len]);
            out.push_str(&after_quote[remove..]);
            if remove > 0 {
                changed = true;
                let remove_range = insert_pos..insert_pos + remove;
                new_anchor =
                    shift_after_removal(selection.anchor, new_anchor, &remove_range, delta);
                new_cursor =
                    shift_after_removal(selection.cursor, new_cursor, &remove_range, delta);
                delta -= remove as isize;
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
    })
}

fn list_indent_step(
    text: &Rope,
    first_line_idx: usize,
    first_line: &str,
    outdent: bool,
) -> usize {
    let quote_len = quote_prefix_len(first_line);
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
        let prev_quote_len = quote_prefix_len(prev);
        if &prev[..prev_quote_len] != quote {
            break;
        }
        let prev_indent = leading_indent_cols(prev, prev_quote_len);
        let Some(prefix) = parse_line_prefix(prev) else {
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

    if let Some(prefix) = parse_line_prefix(first_line)
        && prefix.is_list
    {
        return prefix.marker_width.clamp(2, 16);
    }
    2
}

fn advance_columns(
    start_col: usize,
    text: &str,
) -> usize {
    let mut col = start_col;
    for b in text.bytes() {
        if b == b'\t' {
            col = (col / 4 + 1) * 4;
        } else {
            col += 1;
        }
    }
    col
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

fn list_marker_width(
    marker_start_col: usize,
    marker_len: usize,
    after_marker: &str,
) -> (usize, usize) {
    let ws_bytes = after_marker.len() - after_marker.trim_start_matches([' ', '\t']).len();
    let after_marker_col = marker_start_col + marker_len;
    let content_col = advance_columns(after_marker_col, &after_marker[..ws_bytes]);
    let pad_cols = content_col - after_marker_col;
    // CommonMark Spec 5.2: an empty item or >= 5 spaces of padding after the
    // marker uses a 1-column content offset after the marker.
    let effective_pad = if after_marker[ws_bytes..].is_empty() || pad_cols >= 5 {
        1
    } else {
        pad_cols.max(1)
    };
    (ws_bytes, marker_len + effective_pad)
}

fn task_marker_len(rest: &str) -> Option<usize> {
    let bytes = rest.as_bytes();
    if bytes.len() >= 4
        && bytes[0] == b'['
        && matches!(bytes[1], b' ' | b'x' | b'X')
        && bytes[2] == b']'
        && matches!(bytes[3], b' ' | b'\t')
    {
        Some(4)
    } else {
        None
    }
}

fn shift_after_removal(
    original: usize,
    current: usize,
    removed: &Range<usize>,
    prior_delta: isize,
) -> usize {
    if original <= removed.start {
        current
    } else if original >= removed.end {
        current.saturating_sub(removed.len())
    } else {
        removed.start.saturating_add_signed(prior_delta)
    }
}

struct LinePrefix {
    len: usize,
    quote_len: usize,
    marker_width: usize,
    is_list: bool,
    continuation: String,
}

fn parse_line_prefix(line: &str) -> Option<LinePrefix> {
    let quote_len = quote_prefix_len(line);
    let quote = &line[..quote_len];
    let rest = &line[quote_len..];

    let indent_len = rest.len() - rest.trim_start_matches([' ', '\t']).len();
    let indent = &rest[..indent_len];
    let after_indent = &rest[indent_len..];
    let marker_start_col = advance_columns(0, &line[..quote_len + indent_len]);

    // Unordered list or task list: "- ", "* ", "+ ", "- [ ] ", "- [x] ".
    let bytes = after_indent.as_bytes();
    if let Some(&marker @ (b'-' | b'*' | b'+')) = bytes.first()
        && let Some(&ws @ (b' ' | b'\t')) = bytes.get(1)
    {
        let marker_char = marker as char;
        let ws_char = ws as char;
        let (ws_bytes, marker_width) = list_marker_width(marker_start_col, 1, &after_indent[1..]);
        let after_bullet = &after_indent[1 + ws_bytes..];
        if let Some(task_len) = task_marker_len(after_bullet) {
            return Some(LinePrefix {
                len: quote_len + indent_len + 1 + ws_bytes + task_len,
                quote_len,
                marker_width,
                is_list: true,
                continuation: format!("{quote}{indent}{marker_char}{ws_char}[ ] "),
            });
        }
        return Some(LinePrefix {
            len: quote_len + indent_len + 2,
            quote_len,
            marker_width,
            is_list: true,
            continuation: format!("{quote}{indent}{marker_char}{ws_char}"),
        });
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
        let after_num = &after_indent[marker_len + ws_bytes..];
        if let Some(task_len) = task_marker_len(after_num) {
            return Some(LinePrefix {
                len: quote_len + indent_len + marker_len + ws_bytes + task_len,
                quote_len,
                marker_width,
                is_list: true,
                continuation: format!("{quote}{indent}{next_num}{delim_char}{ws_char}[ ] "),
            });
        }
        return Some(LinePrefix {
            len: quote_len + indent_len + marker_len + 1,
            quote_len,
            marker_width,
            is_list: true,
            continuation: format!("{quote}{indent}{next_num}{delim_char}{ws_char}"),
        });
    }

    // Plain blockquote line (not a list).
    if quote_len > 0 {
        let mut continuation = quote.to_owned();
        if !continuation.ends_with([' ', '\t']) {
            continuation.push(' ');
        }
        return Some(LinePrefix {
            len: quote_len,
            quote_len,
            marker_width: 0,
            is_list: false,
            continuation,
        });
    }

    None
}

fn quote_prefix_len(line: &str) -> usize {
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut end = 0;
    while i < bytes.len() {
        let ws_start = i;
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') && i - ws_start < 3 {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'>' {
            i += 1;
            if i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
                i += 1;
            }
            end = i;
        } else {
            break;
        }
    }
    end
}
