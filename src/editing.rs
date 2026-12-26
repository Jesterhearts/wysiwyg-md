use std::ops::Range;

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
        if selected.len() >= 2 * m && selected.starts_with(marker) && selected.ends_with(marker) {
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
    if offset <= edit.start {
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
) -> Option<EditOp> {
    if !selection.range().is_empty() {
        return None;
    }
    let cursor = selection.cursor.min(source.len());
    let line_start = source[..cursor].rfind('\n').map_or(0, |i| i + 1);
    if in_fenced_code(source, line_start) {
        return None;
    }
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
) -> Option<EditOp> {
    let range = selection.range();
    let first_line_start = source[..range.start].rfind('\n').map_or(0, |i| i + 1);
    if in_fenced_code(source, first_line_start) {
        return None;
    }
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

    let mut out = String::with_capacity(block.len() + 8);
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
            out.push_str("  ");
            out.push_str(&raw_line[quote_len..]);
            changed = true;
            if selection.anchor >= insert_pos {
                new_anchor = new_anchor.saturating_add_signed(2);
            }
            if selection.cursor >= insert_pos {
                new_cursor = new_cursor.saturating_add_signed(2);
            }
            delta += 2;
        } else {
            let after_quote = &raw_line[quote_len..];
            let remove = if after_quote.starts_with("  ") {
                2
            } else if after_quote.starts_with(' ') || after_quote.starts_with('\t') {
                1
            } else {
                0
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
                is_list: true,
                continuation: format!("{quote}{indent}{marker_char}{ws_char}[ ] "),
            });
        }
        return Some(LinePrefix {
            len: quote_len + indent_len + 2,
            quote_len,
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

fn in_fenced_code(
    source: &str,
    line_start: usize,
) -> bool {
    let mut active: Option<(u8, usize)> = None;
    for raw in source[..line_start].split('\n') {
        let line = raw.trim_end_matches('\r');
        let quote_len = quote_prefix_len(line);
        let trimmed = line[quote_len..].trim_start_matches(' ');
        let bytes = trimmed.as_bytes();
        let Some(&ch @ (b'`' | b'~')) = bytes.first() else {
            continue;
        };
        let count = bytes.iter().take_while(|&&b| b == ch).count();
        if count < 3 {
            continue;
        }
        match active {
            None => {
                if ch != b'`' || !trimmed[count..].contains('`') {
                    active = Some((ch, count));
                }
            }
            Some((open_ch, open_count)) => {
                if ch == open_ch && count >= open_count && trimmed[count..].trim().is_empty() {
                    active = None;
                }
            }
        }
    }
    active.is_some()
}
