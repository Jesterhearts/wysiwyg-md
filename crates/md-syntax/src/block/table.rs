use std::sync::Arc;
use std::sync::Mutex;

use crate::ast::Alignment;
use crate::doc_tree::green::GreenKind;
use crate::doc_tree::green::GreenNode;
use crate::doc_tree::green::GreenTableCell;
use crate::doc_tree::green::NodeId;
use crate::doc_tree::green::ParsedSlot;
use crate::doc_tree::green::scan_html_flags;
use crate::span::TextRange;

/// Parses a GFM table delimiter row (e.g. `| :--- | :---: | ---: |`).
///
/// Returns `None` when the line is not a valid delimiter row or when it has a
/// single column with no pipes (which is a Setext H2 underline or thematic
/// break).
pub(crate) fn parse_delimiter_row(rest: &str) -> Option<Vec<Alignment>> {
    let trimmed = rest.trim_matches([' ', '\t']);
    if trimmed.is_empty() || !trimmed.as_bytes().contains(&b'|') {
        return None;
    }
    let mut slice = trimmed;
    if let Some(s) = slice.strip_prefix('|') {
        slice = s;
    }
    if let Some(s) = slice.strip_suffix('|') {
        slice = s;
    }
    if slice.is_empty() {
        return None;
    }

    let mut alignments = Vec::new();
    for raw_cell in slice.split('|') {
        let cell = raw_cell.trim_matches([' ', '\t']);
        if cell.is_empty() {
            return None;
        }
        let left = cell.starts_with(':');
        let right = cell.ends_with(':');
        let dashes = cell
            .strip_prefix(':')
            .unwrap_or(cell)
            .strip_suffix(':')
            .unwrap_or(cell.strip_prefix(':').unwrap_or(cell));
        if dashes.is_empty() || !dashes.bytes().all(|b| b == b'-') {
            return None;
        }
        let align = match (left, right) {
            (true, true) => Alignment::Center,
            (true, false) => Alignment::Left,
            (false, true) => Alignment::Right,
            (false, false) => Alignment::None,
        };
        alignments.push(align);
    }
    Some(alignments)
}

/// Counts the number of cells in a candidate table header row without
/// allocating.
pub(crate) fn count_row_cells(rest: &str) -> usize {
    let bounds = find_row_bounds(rest);
    let bytes = rest.as_bytes();
    let mut count = 0usize;
    let mut cell_start = bounds.start;
    let mut i = bounds.start;
    while i < bounds.end {
        if bytes[i] == b'|' && !is_escaped_pipe(bytes, i) {
            count += 1;
            cell_start = i + 1;
        }
        i += 1;
    }
    if cell_start < bounds.end || count > 0 || (bounds.had_leading_pipe && bounds.had_trailing_pipe)
    {
        count += 1;
    }
    count
}

/// Parses a GFM table row directly into a `GreenKind::TableRow` [`ParsedSlot`],
/// stopping once `expected_cols` cells have been collected per GFM Section
/// 4.10.
///
/// Returns `None` when the line contains no cells (for example a lone `|`).
/// Short rows keep only their present source cells; missing trailing cells are
/// implicitly empty so memory stays bounded by the table's column count.
pub(crate) fn try_parse_table_row(
    rest: &str,
    base: usize,
    expected_cols: usize,
    is_header: bool,
) -> Option<ParsedSlot> {
    if expected_cols == 0 {
        return None;
    }
    let bounds = find_row_bounds(rest);
    let bytes = rest.as_bytes();
    let mut cells = Vec::new();
    let mut cell_start = bounds.start;
    let mut i = bounds.start;
    while i < bounds.end {
        if bytes[i] == b'|' && !is_escaped_pipe(bytes, i) {
            cells.push(make_cell(rest, cell_start, i));
            cell_start = i + 1;
            if cells.len() == expected_cols {
                break;
            }
        }
        i += 1;
    }
    if cells.len() < expected_cols
        && (cell_start < bounds.end
            || !cells.is_empty()
            || (bounds.had_leading_pipe && bounds.had_trailing_pipe))
    {
        cells.push(make_cell(rest, cell_start, bounds.end));
    }
    if cells.is_empty() {
        return None;
    }
    Some(ParsedSlot {
        start: base,
        node: Arc::new(GreenNode {
            id: NodeId::fresh(),
            byte_len: rest.len(),
            flags: scan_html_flags(rest.as_bytes(), false),
            kind: GreenKind::TableRow {
                is_header,
                has_leading_pipe: bounds.had_leading_pipe,
                cells: Arc::from(cells),
                cell_inlines: Mutex::new(None),
            },
        }),
    })
}

struct RowBounds {
    start: usize,
    end: usize,
    had_leading_pipe: bool,
    had_trailing_pipe: bool,
}

/// Locates the inner byte span of a table row after stripping optional outer
/// pipes while preserving leading/trailing whitespace on unbounded outer cells.
fn find_row_bounds(rest: &str) -> RowBounds {
    let bytes = rest.as_bytes();
    let mut trim_start = 0;
    while trim_start < bytes.len() && matches!(bytes[trim_start], b' ' | b'\t') {
        trim_start += 1;
    }
    let mut trim_end = bytes.len();
    while trim_end > trim_start && matches!(bytes[trim_end - 1], b' ' | b'\t') {
        trim_end -= 1;
    }
    if trim_start == trim_end {
        return RowBounds {
            start: 0,
            end: 0,
            had_leading_pipe: false,
            had_trailing_pipe: false,
        };
    }

    let (start, had_leading_pipe) = if bytes[trim_start] == b'|' {
        (trim_start + 1, true)
    } else {
        (0, false)
    };
    let (end, had_trailing_pipe) = if trim_end <= start {
        (start, false)
    } else if bytes[trim_end - 1] == b'|' && !is_escaped_pipe(bytes, trim_end - 1) {
        (trim_end - 1, true)
    } else {
        (bytes.len(), false)
    };
    RowBounds {
        start,
        end,
        had_leading_pipe,
        had_trailing_pipe,
    }
}

fn make_cell(
    rest: &str,
    start: usize,
    end: usize,
) -> GreenTableCell {
    let bytes = rest.as_bytes();
    let mut trim_start = start;
    while trim_start < end && matches!(bytes[trim_start], b' ' | b'\t') {
        trim_start += 1;
    }
    let mut trim_end = end;
    while trim_end > trim_start && matches!(bytes[trim_end - 1], b' ' | b'\t') {
        trim_end -= 1;
    }
    let range = TextRange::new(start, end);
    let content = if trim_start < trim_end {
        TextRange::new(trim_start, trim_end)
    } else {
        TextRange::empty(trim_start)
    };
    GreenTableCell { range, content }
}

fn is_escaped_pipe(
    bytes: &[u8],
    pipe_idx: usize,
) -> bool {
    // GFM section 4.10 processes `\|` during table cell splitting before inline
    // backslash unescaping, so any pipe immediately preceded by `\` is escaped.
    pipe_idx > 0 && bytes[pipe_idx - 1] == b'\\'
}

/// Locates the GFM table cell covering `rel_offset` within a single table row
/// or delimiter row slice, including any extra cells beyond the header column
/// count.
///
/// Matches across each cell's closed range `[cell.range.start(),
/// cell.range.end()]` and returns `None` when `rel_offset` lies outside the
/// row's outer pipe bounds or the line has no cells.
pub(crate) fn find_cell_in_row(
    rest: &str,
    rel_offset: usize,
) -> Option<GreenTableCell> {
    let bounds = find_row_bounds(rest);
    if rel_offset < bounds.start || rel_offset > bounds.end {
        return None;
    }
    let bytes = rest.as_bytes();
    let mut cell_start = bounds.start;
    let mut had_pipe = false;
    let mut i = bounds.start;
    while i < bounds.end {
        if bytes[i] == b'|' && !is_escaped_pipe(bytes, i) {
            if rel_offset <= i {
                return Some(make_cell(rest, cell_start, i));
            }
            had_pipe = true;
            cell_start = i + 1;
        }
        i += 1;
    }
    if (cell_start < bounds.end
        || had_pipe
        || (bounds.had_leading_pipe && bounds.had_trailing_pipe))
        && rel_offset >= cell_start
    {
        return Some(make_cell(rest, cell_start, bounds.end));
    }
    None
}
