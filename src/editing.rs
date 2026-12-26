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
