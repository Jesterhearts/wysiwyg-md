use std::ops::Range;

use crate::markdown::FencedCodeState;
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
        let replacement = format!("{marker}{selected}{marker}");
        return EditOp {
            range: range.clone(),
            replacement,
            selection: Selection {
                anchor: range.start + m,
                cursor: range.end + m,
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
    let existing = existing_heading_prefix(line);
    let (prefix_len, replacement) = match existing {
        Some((old_level, len)) if old_level == level => (len, String::new()),
        Some((_, len)) => (len, format!("{} ", "#".repeat(level))),
        None => (0, format!("{} ", "#".repeat(level))),
    };
    let edit_range = line_start..line_start + prefix_len;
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

fn has_enclosed_marker(
    selected: &str,
    marker: &str,
) -> bool {
    let m = marker.len();
    if selected.len() < 2 * m || !selected.starts_with(marker) || !selected.ends_with(marker) {
        return false;
    }
    // Avoid stripping one star from a fully selected **bold** span when
    // toggling *italic*.
    if marker == "*" {
        let left_stars = selected.bytes().take_while(|&b| b == b'*').count();
        let right_stars = selected.bytes().rev().take_while(|&b| b == b'*').count();
        if left_stars == selected.len() {
            return left_stars == 2;
        }
        return left_stars % 2 == 1 && right_stars % 2 == 1;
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
        return left_stars % 2 == 1 && right_stars % 2 == 1;
    }
    true
}

fn existing_heading_prefix(line: &str) -> Option<(usize, usize)> {
    let hashes = line.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let after = &line[hashes..];
    let ws = after
        .bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .count();
    if ws == 0 {
        return None;
    }
    Some((hashes, hashes + ws))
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
    source: &str,
    selection: Selection,
    newline: &str,
    fence_state: FencedCodeState,
) -> Option<EditOp> {
    if fence_state == FencedCodeState::Body || !selection.range().is_empty() {
        return None;
    }
    let cursor = selection.cursor.min(source.len());
    let line_start = source[..cursor].rfind('\n').map_or(0, |i| i + 1);
    let line_end = source[line_start..]
        .find('\n')
        .map_or(source.len(), |i| line_start + i);
    let line = source[line_start..line_end].trim_end_matches('\r');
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
    if fence_state == FencedCodeState::OpeningLine && prefix.is_list {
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
    source: &str,
    selection: Selection,
    outdent: bool,
    fence_state: FencedCodeState,
) -> Option<EditOp> {
    if fence_state == FencedCodeState::Body {
        return None;
    }
    let range = selection.range();
    let first_line_start = source[..range.start].rfind('\n').map_or(0, |i| i + 1);
    let effective_end = if !range.is_empty()
        && range.end > range.start
        && source.as_bytes()[range.end - 1] == b'\n'
    {
        range.end - 1
    } else {
        range.end
    };
    let last_line_end = source[effective_end..]
        .find('\n')
        .map_or(source.len(), |i| effective_end + i);

    let block = &source[first_line_start..last_line_end];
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

    let step = list_indent_step(source, first_line_start, first_line, outdent);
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
    source: &str,
    first_line_start: usize,
    first_line: &str,
    outdent: bool,
) -> usize {
    let quote_len = quote_prefix_len(first_line);
    let quote = &first_line[..quote_len];
    let after_quote = &first_line[quote_len..];
    let cur_indent = after_quote.bytes().take_while(|&b| b == b' ').count();

    // Look upward for the enclosing list item at the same quote nesting so
    // ordered items (e.g. "1. " -> 3 columns, "10. " -> 4 columns) nest cleanly
    // under CommonMark rules.
    let mut min_nonlist_indent = usize::MAX;
    for raw in source[..first_line_start].rsplit('\n') {
        let prev = raw.trim_end_matches('\r');
        if prev.trim().is_empty() {
            continue;
        }
        let prev_quote_len = quote_prefix_len(prev);
        if &prev[..prev_quote_len] != quote {
            break;
        }
        let prev_indent = prev[prev_quote_len..]
            .bytes()
            .take_while(|&b| b == b' ')
            .count();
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
                return (content_col - cur_indent).clamp(2, 12);
            }
        } else if prev_indent < cur_indent {
            return (cur_indent - prev_indent).clamp(1, 12);
        }
    }

    if let Some(prefix) = parse_line_prefix(first_line)
        && prefix.is_list
    {
        return prefix.marker_width.clamp(2, 12);
    }
    2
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

    // Unordered list or task list: "- ", "* ", "+ ", "- [ ] ", "- [x] ".
    let bytes = after_indent.as_bytes();
    if let Some(&marker @ (b'-' | b'*' | b'+')) = bytes.first()
        && let Some(&ws @ (b' ' | b'\t')) = bytes.get(1)
    {
        let marker_char = marker as char;
        let ws_char = ws as char;
        let after_bullet = &after_indent[2..];
        let task_bytes = after_bullet.as_bytes();
        if task_bytes.len() >= 4
            && task_bytes[0] == b'['
            && matches!(task_bytes[1], b' ' | b'x' | b'X')
            && task_bytes[2] == b']'
            && matches!(task_bytes[3], b' ' | b'\t')
        {
            return Some(LinePrefix {
                len: quote_len + indent_len + 6,
                quote_len,
                marker_width: 2,
                is_list: true,
                continuation: format!("{quote}{indent}{marker_char}{ws_char}[ ] "),
            });
        }
        return Some(LinePrefix {
            len: quote_len + indent_len + 2,
            quote_len,
            marker_width: 2,
            is_list: true,
            continuation: format!("{quote}{indent}{marker_char}{ws_char}"),
        });
    }

    // Ordered list: "1. " or "1) ".
    let digits = after_indent.bytes().take_while(u8::is_ascii_digit).count();
    if (1..=9).contains(&digits)
        && let Some(&delim @ (b'.' | b')')) = bytes.get(digits)
        && let Some(&ws @ (b' ' | b'\t')) = bytes.get(digits + 1)
        && let Ok(num) = after_indent[..digits].parse::<u64>()
    {
        let next_num = num.saturating_add(1);
        let delim_char = delim as char;
        let ws_char = ws as char;
        return Some(LinePrefix {
            len: quote_len + indent_len + digits + 2,
            quote_len,
            marker_width: digits + 2,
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
