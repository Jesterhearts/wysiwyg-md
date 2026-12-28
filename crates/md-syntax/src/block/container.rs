use crate::ast::Alert;
use crate::ast::AlertKind;
use crate::ast::Block;
use crate::ast::BlockKind;
use crate::ast::ListKind;
use crate::ast::TaskMarker;
use crate::span::TextRange;
use crate::text::advance_columns;
use crate::text::replace_nul;

/// Tracks a position within a single source line while consuming container
/// prefixes and indentation, including partially consumed tab stops.
#[derive(Clone, Copy)]
pub(crate) struct LineCursor<'a> {
    pub source: &'a str,
    pub line_start: usize,
    pub byte: usize,
    pub content_end: usize,
    pub full_end: usize,
    pub col: usize,
    pub virtual_spaces: usize,
}

impl<'a> LineCursor<'a> {
    pub(crate) fn new(
        source: &'a str,
        start: usize,
        content_end: usize,
        full_end: usize,
    ) -> Self {
        Self {
            source,
            line_start: start,
            byte: start,
            content_end,
            full_end,
            col: 0,
            virtual_spaces: 0,
        }
    }

    pub(crate) fn rest(&self) -> &'a str {
        &self.source[self.byte..self.content_end]
    }

    pub(crate) fn is_blank(&self) -> bool {
        self.rest().bytes().all(|b| matches!(b, b' ' | b'\t'))
    }

    /// Inspects leading whitespace (virtual spaces + ASCII spaces/tabs) without
    /// advancing the cursor.
    ///
    /// Returns `(next_non_ws_byte, total_indent_cols)`.
    pub(crate) fn peek_indent(&self) -> (usize, usize) {
        let mut col = self.col + self.virtual_spaces;
        let mut i = self.byte;
        let bytes = self.source.as_bytes();
        while i < self.content_end {
            match bytes[i] {
                b' ' => {
                    col += 1;
                    i += 1;
                }
                b'\t' => {
                    col = (col / 4 + 1) * 4;
                    i += 1;
                }
                _ => break,
            }
        }
        (i, col - self.col)
    }

    /// Consumes up to `max_cols` columns of leading spaces/tabs (including any
    /// pending `virtual_spaces`). Returns the actual number of columns
    /// consumed.
    pub(crate) fn consume_columns(
        &mut self,
        max_cols: usize,
    ) -> usize {
        let mut consumed = 0;
        if self.virtual_spaces > 0 {
            let take = self.virtual_spaces.min(max_cols);
            self.virtual_spaces -= take;
            self.col += take;
            consumed += take;
        }
        let bytes = self.source.as_bytes();
        while self.byte < self.content_end && consumed < max_cols {
            match bytes[self.byte] {
                b' ' => {
                    self.byte += 1;
                    self.col += 1;
                    consumed += 1;
                }
                b'\t' => {
                    let tab_width = 4 - (self.col % 4);
                    let remaining = max_cols - consumed;
                    if tab_width <= remaining {
                        self.byte += 1;
                        self.col += tab_width;
                        consumed += tab_width;
                    } else {
                        self.byte += 1;
                        self.col += remaining;
                        self.virtual_spaces = tab_width - remaining;
                        return max_cols;
                    }
                }
                _ => break,
            }
        }
        consumed
    }

    /// Advances past all leading whitespace (virtual spaces + spaces/tabs).
    pub(crate) fn skip_ws(&mut self) {
        self.col += self.virtual_spaces;
        self.virtual_spaces = 0;
        let bytes = self.source.as_bytes();
        while self.byte < self.content_end {
            match bytes[self.byte] {
                b' ' => {
                    self.byte += 1;
                    self.col += 1;
                }
                b'\t' => {
                    self.byte += 1;
                    self.col = (self.col / 4 + 1) * 4;
                }
                _ => break,
            }
        }
    }
}

/// Attempts to consume a blockquote `>` marker (with 0..=3 columns leading
/// indent and optional single space or partial tab after `>`).
pub(crate) fn try_consume_blockquote(cursor: &mut LineCursor<'_>) -> Option<TextRange> {
    let (non_ws, indent) = cursor.peek_indent();
    if indent > 3 || cursor.source.as_bytes().get(non_ws) != Some(&b'>') {
        return None;
    }
    cursor.skip_ws();
    let marker = TextRange::new(cursor.byte, cursor.byte + 1);
    cursor.byte += 1;
    cursor.col += 1;
    // Consume optional single space (or 1 column of a tab) after `>`.
    cursor.consume_columns(1);
    Some(marker)
}

pub(crate) struct ListMatch {
    pub kind: ListKind,
    pub marker: TextRange,
    /// Starting column of the item's content area on its opening line.
    pub content_col: usize,
    /// Required indentation relative to the enclosing container for
    /// continuation lines of this list item.
    pub indent_cols: usize,
}

/// Attempts to consume a bullet or ordered list item marker at `cursor`.
///
/// When `interrupting_paragraph` is true, CommonMark 5.2 paragraph interruption
/// restrictions apply (ordered lists must start at 1 and empty items cannot
/// interrupt).
pub(crate) fn try_consume_list_marker(
    cursor: &mut LineCursor<'_>,
    interrupting_paragraph: bool,
) -> Option<ListMatch> {
    let (non_ws, indent) = cursor.peek_indent();
    if indent > 3 || non_ws >= cursor.content_end {
        return None;
    }
    let rest = &cursor.source[non_ws..cursor.content_end];
    let bytes = rest.as_bytes();
    let (kind, marker_len) = match bytes[0] {
        b'-' | b'*' | b'+' => (ListKind::Bullet { marker: bytes[0] }, 1),
        b'0'..=b'9' => {
            let digits = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
            if digits == 0 || digits > 9 {
                return None;
            }
            let delim = *bytes.get(digits)?;
            if delim != b'.' && delim != b')' {
                return None;
            }
            let start = rest[..digits].parse::<u64>().ok()?;
            if interrupting_paragraph && start != 1 {
                return None;
            }
            (
                ListKind::Ordered {
                    start,
                    delimiter: delim,
                },
                digits + 1,
            )
        }
        _ => return None,
    };

    // Marker must be followed by space, tab, or end of line.
    if let Some(&after) = bytes.get(marker_len)
        && !matches!(after, b' ' | b'\t')
    {
        return None;
    }

    let after_marker = &rest[marker_len..];
    let is_empty_item = after_marker.bytes().all(|b| matches!(b, b' ' | b'\t'));
    // Empty list items cannot interrupt a paragraph (CommonMark 5.2).
    if interrupting_paragraph && is_empty_item {
        return None;
    }

    let marker_start_col = cursor.col + indent;
    cursor.skip_ws();
    let marker = TextRange::new(cursor.byte, cursor.byte + marker_len);
    cursor.byte += marker_len;
    cursor.col = marker_start_col + marker_len;

    let after_col = cursor.col;
    let (_next_non_ws, pad_cols) = cursor.peek_indent();
    // CommonMark 5.2: if the item starts with an empty line or has >= 5 columns
    // of spaces after the marker (indented code), the required indentation is
    // 1 column past the marker.
    let effective_pad = if is_empty_item || pad_cols >= 5 {
        1
    } else {
        pad_cols.max(1)
    };
    let content_col = after_col + effective_pad;
    let indent_cols = indent + marker_len + effective_pad;
    if !is_empty_item {
        cursor.consume_columns(effective_pad);
    } else {
        cursor.consume_columns(1);
    }

    Some(ListMatch {
        kind,
        marker,
        content_col,
        indent_cols,
    })
}

pub(crate) fn lists_compatible(
    a: ListKind,
    b: ListKind,
) -> bool {
    match (a, b) {
        (ListKind::Bullet { marker: m1 }, ListKind::Bullet { marker: m2 }) => m1 == m2,
        (ListKind::Ordered { delimiter: d1, .. }, ListKind::Ordered { delimiter: d2, .. }) => {
            d1 == d2
        }
        _ => false,
    }
}

pub(crate) struct FootnoteMatch {
    pub label: String,
    pub label_range: TextRange,
    pub marker_range: TextRange,
    pub indent_cols: usize,
}

/// Attempts to consume a footnote definition marker (`[^label]:`) at `cursor`.
pub(crate) fn try_consume_footnote_def(cursor: &mut LineCursor<'_>) -> Option<FootnoteMatch> {
    let (non_ws, indent) = cursor.peek_indent();
    if indent > 3 || non_ws >= cursor.content_end {
        return None;
    }
    let rest = &cursor.source[non_ws..cursor.content_end];
    let bytes = rest.as_bytes();
    if !bytes.starts_with(b"[^") {
        return None;
    }
    let mut i = 2;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_punctuation() {
            i += 2;
            continue;
        }
        if b == b']' {
            break;
        }
        if matches!(b, b' ' | b'\t' | b'[' | b'\r' | b'\n') {
            return None;
        }
        i += 1;
    }
    if i == 2 || bytes.get(i) != Some(&b']') || bytes.get(i + 1) != Some(&b':') {
        return None;
    }
    let marker_len = i + 2;
    cursor.skip_ws();
    let label_range = TextRange::new(cursor.byte + 2, cursor.byte + i);
    let marker_range = TextRange::new(cursor.byte, cursor.byte + marker_len);
    let label = replace_nul(label_range.slice(cursor.source));
    cursor.byte += marker_len;
    cursor.col = advance_columns(cursor.col, &rest[..marker_len]);
    // Consume optional leading spaces/tabs on the first line after `[^label]:`.
    cursor.skip_ws();
    Some(FootnoteMatch {
        label,
        label_range,
        marker_range,
        indent_cols: 4,
    })
}

fn is_task_ascii_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\x0B' | b'\x0C')
}

/// Extracts a 3-byte GFM task list marker (`[ ]`, `[\t]`, `[\x0B]`, `[\x0C]`,
/// `[x]`, `[X]`) from the start of a list item's first paragraph, updating or
/// removing the paragraph when only the checkbox occupied the first line.
pub(crate) fn extract_task_marker(
    source: &str,
    children: &mut Vec<Block>,
) -> Option<TaskMarker> {
    let first_idx = children
        .iter()
        .position(|b| !matches!(b.kind, BlockKind::LinkDefinition(_)))?;
    let first = &mut children[first_idx];
    let BlockKind::Paragraph { lines, .. } = &mut first.kind else {
        return None;
    };
    let first_line = lines.first_mut()?;
    let slice = first_line.range.slice(source);
    let bytes = slice.as_bytes();
    if bytes.len() < 3 || bytes[0] != b'[' || bytes[2] != b']' {
        return None;
    }
    let checked = if matches!(bytes[1], b'x' | b'X') {
        true
    } else if is_task_ascii_ws(bytes[1]) {
        false
    } else {
        return None;
    };
    if let Some(&after) = bytes.get(3)
        && !is_task_ascii_ws(after)
    {
        return None;
    }
    let task_range = TextRange::new(first_line.range.start(), first_line.range.start() + 3);
    let mut new_start = first_line.range.start() + 3;
    while new_start < first_line.range.end() && is_task_ascii_ws(source.as_bytes()[new_start]) {
        new_start += 1;
    }
    if new_start < first_line.range.end() {
        first_line.range = TextRange::new(new_start, first_line.range.end());
        let new_para_end = first.range.end().max(new_start);
        first.range = TextRange::new(new_start, new_para_end);
    } else {
        lines.remove(0);
        if lines.is_empty() {
            children.remove(first_idx);
        } else if let Some(next_first) = lines.first_mut() {
            let trimmed_start = next_first.range.start()
                + next_first
                    .range
                    .slice(source)
                    .bytes()
                    .take_while(|&b| matches!(b, b' ' | b'\t'))
                    .count();
            next_first.range = TextRange::new(
                trimmed_start.min(next_first.range.end()),
                next_first.range.end(),
            );
            next_first.synthesized_spaces = 0;
            first.range = TextRange::new(
                next_first.range.start(),
                first.range.end().max(next_first.range.start()),
            );
        }
    }
    Some(TaskMarker {
        range: task_range,
        checked,
    })
}

/// Checks whether the opening line of a blockquote contains a standalone GitHub
/// alert marker (`[!NOTE]`, `[!TIP]`, `[!IMPORTANT]`, `[!WARNING]`,
/// `[!CAUTION]`) with 0..=3 columns of indentation.
pub(crate) fn try_parse_blockquote_alert(cursor: &LineCursor<'_>) -> Option<Alert> {
    let (non_ws, indent) = cursor.peek_indent();
    if indent > 3 || non_ws >= cursor.content_end {
        return None;
    }
    let rest = &cursor.source[non_ws..cursor.content_end];
    let trimmed = rest.trim_end_matches([' ', '\t']);
    let kind = AlertKind::from_tag(trimmed)?;
    let marker = TextRange::new(non_ws, non_ws + trimmed.len());
    Some(Alert { kind, marker })
}

/// Byte offset and column state after stripping active enclosing container
/// prefixes (`>`, list markers, `[^label]:`, and continuation indentation) on a
/// single source line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineContainerPrefix {
    /// Byte offset in `source` immediately after all matched container prefixes
    /// on this line.
    pub content_start: usize,
    /// Visual column at `content_start` using CommonMark 4-column tab stops.
    pub content_col: usize,
    /// Remaining virtual spaces from a partially consumed tab stop at
    /// `content_start`.
    pub virtual_spaces: usize,
    /// Number of active blockquote `>` markers consumed on this line.
    pub quote_depth: usize,
}

/// Resolves the active enclosing container prefixes on a single line `line`
/// using the parsed `blocks` AST and CommonMark container continuation rules.
///
/// `line` should begin at the first byte of a line in `source`. Any trailing
/// `\r` or `\n` inside `line` is ignored.
///
/// # Panics
///
/// Panics if `line` is out of bounds or not on UTF-8 char boundaries of
/// `source`.
pub fn line_container_prefix(
    source: &str,
    blocks: &[Block],
    line: TextRange,
) -> LineContainerPrefix {
    let raw = line.slice(source);
    let line_start = line.start();
    let content_end = raw
        .bytes()
        .position(|b| b == b'\n' || b == b'\r')
        .map_or(line.end(), |rel| line_start + rel);
    let mut cursor = LineCursor::new(source, line_start, content_end, content_end);
    let mut quote_depth = 0usize;
    let mut cur_blocks = blocks;

    loop {
        let idx = cur_blocks.partition_point(|b| b.range.start() <= content_end);
        let Some(block) = idx.checked_sub(1).map(|i| &cur_blocks[i]).filter(|b| {
            b.range.end() > line_start
                && (b.range.start() < content_end || b.range.start() < line_start)
        }) else {
            break;
        };
        match &block.kind {
            BlockKind::BlockQuote {
                marker_ranges,
                children,
                ..
            } => {
                let saved = cursor;
                let Some(consumed) = try_consume_blockquote(&mut cursor) else {
                    break;
                };
                if marker_ranges
                    .binary_search_by_key(&consumed.start(), |m| m.start())
                    .is_err()
                {
                    cursor = saved;
                    break;
                }
                quote_depth += 1;
                cur_blocks = children;
            }
            BlockKind::List { items, .. } => {
                let item_idx = items.partition_point(|it| it.range.start() <= content_end);
                let Some(item) = item_idx.checked_sub(1).map(|i| &items[i]).filter(|it| {
                    it.range.end() > line_start
                        && (it.range.start() < content_end || it.range.start() < line_start)
                }) else {
                    break;
                };
                if item.marker.start() >= cursor.byte && item.marker.end() <= content_end {
                    cursor.col += cursor.virtual_spaces;
                    cursor.virtual_spaces = 0;
                    cursor.col =
                        advance_columns(cursor.col, &source[cursor.byte..item.marker.end()]);
                    cursor.byte = item.marker.end();
                    let pad = item.content_col.saturating_sub(cursor.col);
                    cursor.consume_columns(pad);
                } else if item.marker.start() < line_start {
                    if cursor.is_blank() || cursor.peek_indent().1 >= item.indent_cols {
                        cursor.consume_columns(item.indent_cols);
                    } else {
                        break;
                    }
                } else {
                    break;
                }
                cur_blocks = &item.children;
            }
            BlockKind::FootnoteDefinition {
                marker_range,
                children,
                ..
            } => {
                if marker_range.start() >= cursor.byte && marker_range.end() <= content_end {
                    cursor.col += cursor.virtual_spaces;
                    cursor.virtual_spaces = 0;
                    cursor.col =
                        advance_columns(cursor.col, &source[cursor.byte..marker_range.end()]);
                    cursor.byte = marker_range.end();
                    cursor.skip_ws();
                } else if marker_range.start() < line_start {
                    if cursor.is_blank() || cursor.peek_indent().1 >= 4 {
                        cursor.consume_columns(4);
                    } else {
                        break;
                    }
                } else {
                    break;
                }
                cur_blocks = children;
            }
            _ => break,
        }
    }

    LineContainerPrefix {
        content_start: cursor.byte,
        content_col: cursor.col,
        virtual_spaces: cursor.virtual_spaces,
        quote_depth,
    }
}
