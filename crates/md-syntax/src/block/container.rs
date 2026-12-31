use crate::ast::Alert;
use crate::ast::AlertKind;
use crate::ast::Block;
use crate::ast::BlockKind;
use crate::ast::ListKind;
use crate::ast::TaskMarker;
use crate::ast::TaskState;
use crate::doc_tree::SyntaxNode;
use crate::doc_tree::green::GreenKind;
use crate::source::TextSource;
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

/// Parsed bullet or ordered list item marker at the start of a line slice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParsedListMarker {
    pub kind: ListKind,
    /// Leading horizontal whitespace bytes before the marker token.
    pub indent_bytes: usize,
    /// Leading indentation in columns (using CommonMark 4-column tab stops).
    pub indent_cols: usize,
    /// Byte length of the marker token itself (e.g. `1` for `-`, `2` for `1.`).
    pub marker_bytes: usize,
    /// Byte length of horizontal whitespace immediately after the marker.
    pub ws_bytes: usize,
    /// Visual column width of the horizontal whitespace after the marker.
    pub pad_cols: usize,
    /// Effective column width of the marker plus its CommonMark 5.2 separating
    /// padding (`1` for empty items or `>= 5` padding columns).
    pub marker_width: usize,
    /// True when no non-whitespace content follows the marker on this line.
    pub is_empty_item: bool,
}

/// Parses a bullet (`-`, `*`, `+`) or ordered (`1.`, `1)`) list item marker at
/// the start of `line`, starting at visual column `start_col`.
///
/// Any trailing `\r` or `\n` inside `line` ends the scanned line. When
/// `max_indent` is `Some(limit)`, leading indentation exceeding `limit` columns
/// returns `None` (CommonMark uses `Some(3)`).
pub fn parse_list_marker(
    line: &str,
    start_col: usize,
    max_indent: Option<usize>,
) -> Option<ParsedListMarker> {
    let content = strip_at_line_end(line);
    let indent_bytes = content
        .bytes()
        .take_while(|&b| matches!(b, b' ' | b'\t'))
        .count();
    let indent_cols = advance_columns(start_col, &content[..indent_bytes]) - start_col;
    if max_indent.is_some_and(|limit| indent_cols > limit) || indent_bytes >= content.len() {
        return None;
    }
    let token = scan_list_marker_token(&content[indent_bytes..], start_col + indent_cols)?;
    Some(ParsedListMarker {
        kind: token.kind,
        indent_bytes,
        indent_cols,
        marker_bytes: token.marker_bytes,
        ws_bytes: token.ws_bytes,
        pad_cols: token.pad_cols,
        marker_width: token.marker_bytes + token.effective_pad,
        is_empty_item: token.is_empty_item,
    })
}

struct ListMarkerToken {
    kind: ListKind,
    marker_bytes: usize,
    ws_bytes: usize,
    pad_cols: usize,
    effective_pad: usize,
    is_empty_item: bool,
}

fn scan_list_marker_token(
    rest: &str,
    marker_start_col: usize,
) -> Option<ListMarkerToken> {
    let bytes = rest.as_bytes();
    let &first = bytes.first()?;
    let (kind, marker_bytes) = match first {
        b'-' | b'*' | b'+' => (ListKind::Bullet { marker: first }, 1),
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
    if let Some(&after) = bytes.get(marker_bytes)
        && !matches!(after, b' ' | b'\t')
    {
        return None;
    }

    let after_marker = &rest[marker_bytes..];
    let ws_bytes = after_marker
        .bytes()
        .take_while(|&b| matches!(b, b' ' | b'\t'))
        .count();
    let is_empty_item = ws_bytes == after_marker.len();
    let after_marker_col = marker_start_col + marker_bytes;
    let pad_cols = advance_columns(after_marker_col, &after_marker[..ws_bytes]) - after_marker_col;
    // CommonMark 5.2: if the item starts with an empty line or has >= 5 columns
    // of spaces after the marker (indented code), the required indentation is
    // 1 column past the marker.
    let effective_pad = if is_empty_item || pad_cols >= 5 {
        1
    } else {
        pad_cols.max(1)
    };
    Some(ListMarkerToken {
        kind,
        marker_bytes,
        ws_bytes,
        pad_cols,
        effective_pad,
        is_empty_item,
    })
}

pub(crate) struct ListMatch {
    pub kind: ListKind,
    pub marker: TextRange,
    /// Starting column of the item's content area on its opening line.
    pub content_col: usize,
    /// Required indentation relative to the enclosing container for
    /// continuation lines of this list item.
    pub indent_cols: usize,
    /// Visual column width of the marker token plus its CommonMark effective
    /// separating padding.
    pub marker_width: usize,
    /// True when at least one horizontal whitespace byte follows `marker` on
    /// its opening line.
    pub has_marker_ws: bool,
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
    let marker_start_col = cursor.col + indent;
    let token = scan_list_marker_token(rest, marker_start_col)?;
    if interrupting_paragraph {
        if token.is_empty_item {
            return None;
        }
        if matches!(token.kind, ListKind::Ordered { start, .. } if start != 1) {
            return None;
        }
    }

    cursor.skip_ws();
    let marker = TextRange::new(cursor.byte, cursor.byte + token.marker_bytes);
    cursor.byte += token.marker_bytes;
    cursor.col = marker_start_col + token.marker_bytes;

    let marker_width = token.marker_bytes + token.effective_pad;
    let content_col = cursor.col + token.effective_pad;
    let indent_cols = indent + marker_width;
    if !token.is_empty_item {
        cursor.consume_columns(token.effective_pad);
    } else {
        cursor.consume_columns(1);
    }

    Some(ListMatch {
        kind: token.kind,
        marker,
        content_col,
        indent_cols,
        marker_width,
        has_marker_ws: token.ws_bytes > 0,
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

/// Scans a footnote definition marker (`[^label]:`) starting at byte 0 of
/// `rest`, returning the byte index of the closing `]` (so the full marker
/// spans `0..label_end + 2`).
fn scan_footnote_def_marker(rest: &str) -> Option<usize> {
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
    Some(i)
}

/// Returns true if `line` (with up to 3 columns of leading indentation,
/// stopping at `\r` or `\n`) starts a footnote definition (`[^label]:`).
pub fn starts_footnote_def(line: &str) -> bool {
    let content = strip_at_line_end(line);
    let indent_bytes = content
        .bytes()
        .take_while(|&b| matches!(b, b' ' | b'\t'))
        .count();
    let indent_cols = advance_columns(0, &content[..indent_bytes]);
    if indent_cols > 3 || indent_bytes >= content.len() {
        return false;
    }
    scan_footnote_def_marker(&content[indent_bytes..]).is_some()
}

/// Attempts to consume a footnote definition marker (`[^label]:`) at `cursor`.
pub(crate) fn try_consume_footnote_def(cursor: &mut LineCursor<'_>) -> Option<FootnoteMatch> {
    let (non_ws, indent) = cursor.peek_indent();
    if indent > 3 || non_ws >= cursor.content_end {
        return None;
    }
    let rest = &cursor.source[non_ws..cursor.content_end];
    let i = scan_footnote_def_marker(rest)?;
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

fn strip_at_line_end(text: &str) -> &str {
    match text.bytes().position(|b| b == b'\n' || b == b'\r') {
        Some(pos) => &text[..pos],
        None => text,
    }
}

/// Parsed task list checkbox at the start of a line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParsedTaskMarker {
    pub state: TaskState,
    /// Byte length of the checkbox token itself (always `3`).
    pub marker_bytes: usize,
    /// Byte length of ASCII task whitespace immediately following the checkbox.
    pub trailing_ws_bytes: usize,
}

/// Parses a task list checkbox at the start of `text` (stopping at `\r` or
/// `\n`).
///
/// Always recognizes GFM checkboxes (`[ ]` / ASCII task whitespace and `[x]` /
/// `[X]`). When `extended` is true, also recognizes `[~]` and `[/]` as
/// [`TaskState::Partial`] and `[-]` as [`TaskState::Canceled`].
pub fn parse_task_marker(
    text: &str,
    extended: bool,
) -> Option<ParsedTaskMarker> {
    let bytes = text.as_bytes();
    if bytes.len() < 3 || bytes[0] != b'[' || bytes[2] != b']' {
        return None;
    }
    let state = match bytes[1] {
        b'x' | b'X' => TaskState::Checked,
        b if is_task_ascii_ws(b) => TaskState::Unchecked,
        b'~' | b'/' if extended => TaskState::Partial,
        b'-' if extended => TaskState::Canceled,
        _ => return None,
    };
    if let Some(&after) = bytes.get(3)
        && !is_task_ascii_ws(after)
        && !matches!(after, b'\r' | b'\n')
    {
        return None;
    }
    let trailing_ws_bytes = bytes[3..]
        .iter()
        .take_while(|&&b| is_task_ascii_ws(b))
        .count();
    Some(ParsedTaskMarker {
        state,
        marker_bytes: 3,
        trailing_ws_bytes,
    })
}

/// Extracts a 3-byte task list marker (`[ ]`, `[\t]`, `[\x0B]`, `[\x0C]`,
/// `[x]`, `[X]`, and when `extended` is true, `[~]`, `[/]`, `[-]`) from the
/// start of a list item's first paragraph, updating or removing the paragraph
/// when only the checkbox occupied the first line.
pub(crate) fn extract_task_marker(
    source: &str,
    children: &mut Vec<Block>,
    extended: bool,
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
    let parsed = parse_task_marker(slice, extended)?;
    let task_range = TextRange::new(
        first_line.range.start(),
        first_line.range.start() + parsed.marker_bytes,
    );
    let new_start = first_line.range.start() + parsed.marker_bytes + parsed.trailing_ws_bytes;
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
        state: parsed.state,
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
/// `\r` or `\n` inside `line` is ignored. Only containers whose parsed range
/// encloses `line` are matched, so windowed queries and full-document queries
/// agree.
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
    resolve_line_container_prefix(source, blocks, line, false)
}

/// Resolves container prefixes on `line` like [`line_container_prefix`], and
/// when `line` is blank (after any active blockquote markers) also continues
/// into an immediately preceding list item or footnote definition whose
/// indentation requirement is satisfied on `line`.
///
/// Respects CommonMark 5.2's single-blank-line rule for empty list items.
/// Because continuation inspects the block preceding `line`, pass the full
/// document's `blocks` (or a prefix containing preceding blocks).
///
/// # Panics
///
/// Panics if `line` is out of bounds or not on UTF-8 char boundaries of
/// `source`.
pub fn line_continuation_prefix(
    source: &str,
    blocks: &[Block],
    line: TextRange,
) -> LineContainerPrefix {
    resolve_line_container_prefix(source, blocks, line, true)
}

pub(crate) fn empty_list_item_allows_next_line_source(
    source: &dyn TextSource,
    item_range: TextRange,
    line_start: usize,
) -> bool {
    let mut p = item_range.end();
    let ended_with_nl =
        p > item_range.start() && matches!(source.byte_at(p - 1), Some(b'\r' | b'\n'));
    if !ended_with_nl {
        while p < line_start && matches!(source.byte_at(p), Some(b' ' | b'\t')) {
            p += 1;
        }
        if source.byte_at(p) == Some(b'\r') && source.byte_at(p + 1) == Some(b'\n') {
            p += 2;
        } else if p < line_start && matches!(source.byte_at(p), Some(b'\n' | b'\r')) {
            p += 1;
        }
    }
    p >= line_start
}

fn empty_list_item_allows_next_line(
    source: &str,
    item_range: TextRange,
    line_start: usize,
) -> bool {
    empty_list_item_allows_next_line_source(&source, item_range, line_start)
}

fn resolve_line_container_prefix(
    source: &str,
    blocks: &[Block],
    line: TextRange,
    continue_trailing_blank: bool,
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
        let Some(block) = idx.checked_sub(1).map(|i| &cur_blocks[i]) else {
            break;
        };
        let covers_line = block.range.end() > line_start
            && (block.range.start() < content_end || block.range.start() < line_start);
        match &block.kind {
            BlockKind::BlockQuote {
                marker_ranges,
                children,
                ..
            } if covers_line => {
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
            BlockKind::List { items, .. }
                if covers_line
                    || (continue_trailing_blank
                        && cursor.is_blank()
                        && block.range.start() < line_start) =>
            {
                let item_idx = items.partition_point(|it| it.range.start() <= content_end);
                let Some(item) = item_idx.checked_sub(1).map(|i| &items[i]) else {
                    break;
                };
                let item_covers_line = item.range.end() > line_start
                    && (item.range.start() < content_end || item.range.start() < line_start);
                if item_covers_line {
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
                } else if continue_trailing_blank
                    && cursor.is_blank()
                    && item.range.start() < line_start
                {
                    if item.children.is_empty()
                        && item.task.is_none()
                        && !empty_list_item_allows_next_line(source, item.range, line_start)
                    {
                        break;
                    }
                    if cursor.peek_indent().1 < item.indent_cols {
                        break;
                    }
                    cursor.consume_columns(item.indent_cols);
                } else {
                    break;
                }
                cur_blocks = &item.children;
            }
            BlockKind::FootnoteDefinition {
                marker_range,
                children,
                ..
            } if covers_line
                || (continue_trailing_blank
                    && cursor.is_blank()
                    && block.range.start() < line_start) =>
            {
                if covers_line {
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
                } else {
                    if cursor.peek_indent().1 < 4 {
                        break;
                    }
                    cursor.consume_columns(4);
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

#[derive(Clone, Copy)]
struct SourceLineCursor<'a> {
    source: &'a dyn TextSource,
    byte: usize,
    content_end: usize,
    col: usize,
    virtual_spaces: usize,
    /// Cached `(ws_end_byte, ws_end_col, is_blank)` for the current contiguous
    /// whitespace run starting at or before `self.byte`, avoiding rescanning
    /// long indentation runs across nested containers.
    ws_cache: Option<(usize, usize, bool)>,
}

impl<'a> SourceLineCursor<'a> {
    fn new(
        source: &'a dyn TextSource,
        line_start: usize,
        content_end: usize,
    ) -> Self {
        Self {
            source,
            byte: line_start,
            content_end,
            col: 0,
            virtual_spaces: 0,
            ws_cache: None,
        }
    }

    fn ensure_ws_cache(&mut self) -> (usize, usize, bool) {
        if let Some(cached) = self.ws_cache
            && self.byte <= cached.0
        {
            return cached;
        }
        let mut col = self.col + self.virtual_spaces;
        let mut i = self.byte;
        let mut is_blank = true;
        while i < self.content_end {
            match self.source.byte_at(i) {
                Some(b' ') => {
                    col += 1;
                    i += 1;
                }
                Some(b'\t') => {
                    col = (col / 4 + 1) * 4;
                    i += 1;
                }
                Some(b'\n' | b'\r') | None => break,
                Some(_) => {
                    is_blank = false;
                    break;
                }
            }
        }
        let cached = (i, col, is_blank);
        self.ws_cache = Some(cached);
        cached
    }

    fn peek_indent(&mut self) -> (usize, usize) {
        let (end_byte, end_col, _) = self.ensure_ws_cache();
        (end_byte, end_col - self.col)
    }

    fn is_blank(&mut self) -> bool {
        self.ensure_ws_cache().2
    }

    fn consume_columns(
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
        while self.byte < self.content_end && consumed < max_cols {
            match self.source.byte_at(self.byte) {
                Some(b' ') => {
                    self.byte += 1;
                    self.col += 1;
                    consumed += 1;
                }
                Some(b'\t') => {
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

    fn skip_ws(&mut self) {
        let (end_byte, end_col, _) = self.ensure_ws_cache();
        self.byte = end_byte;
        self.col = end_col;
        self.virtual_spaces = 0;
    }

    fn advance_to(
        &mut self,
        target: usize,
    ) {
        self.col += self.virtual_spaces;
        self.virtual_spaces = 0;
        if target > self.byte {
            let span = self.source.slice_range(TextRange::new(self.byte, target));
            self.col = advance_columns(self.col, &span);
            self.byte = target;
            self.ws_cache = None;
        }
    }

    fn try_consume_blockquote(&mut self) -> Option<TextRange> {
        let (non_ws, indent) = self.peek_indent();
        if indent > 3 || non_ws >= self.content_end || self.source.byte_at(non_ws) != Some(b'>') {
            return None;
        }
        self.skip_ws();
        let marker = TextRange::new(self.byte, self.byte + 1);
        self.byte += 1;
        self.col += 1;
        self.ws_cache = None;
        self.consume_columns(1);
        Some(marker)
    }
}

pub(crate) fn resolve_tree_line_continuation_prefix(
    root: &SyntaxNode,
    line: TextRange,
) -> LineContainerPrefix {
    let source = root.ctx().source.as_ref();
    let line_start = line.start();
    let mut content_end = line.end().min(source.byte_len());
    while content_end > line_start && matches!(source.byte_at(content_end - 1), Some(b'\n' | b'\r'))
    {
        content_end -= 1;
    }
    let mut cursor = SourceLineCursor::new(source, line_start, content_end);
    let mut quote_depth = 0usize;
    let mut cur = root.clone();

    while let Some(node) = cur.last_child_starting_at_or_before(content_end) {
        let range = node.range();
        let covers_line =
            range.end() > line_start && (range.start() < content_end || range.start() < line_start);
        let base = node.base();
        match &node.green().kind {
            GreenKind::BlockQuote { marker_ranges, .. } if covers_line => {
                let saved = cursor;
                let Some(consumed) = cursor.try_consume_blockquote() else {
                    break;
                };
                if marker_ranges
                    .binary_search_by_key(&consumed.start(), |m| m.start() + base)
                    .is_err()
                {
                    cursor = saved;
                    break;
                }
                quote_depth += 1;
                cur = node;
            }
            GreenKind::List { .. }
                if covers_line || (cursor.is_blank() && range.start() < line_start) =>
            {
                let Some(item_node) = node.last_child_starting_at_or_before(content_end) else {
                    break;
                };
                let GreenKind::ListItem(item) = &item_node.green().kind else {
                    break;
                };
                let item_base = item_node.base();
                let item_range = item_node.range();
                let item_marker = item.marker.offset_by(item_base);
                let item_covers_line = item_range.end() > line_start
                    && (item_range.start() < content_end || item_range.start() < line_start);
                if item_covers_line {
                    if item_marker.start() >= cursor.byte && item_marker.end() <= content_end {
                        cursor.advance_to(item_marker.end());
                        let pad = item.content_col.saturating_sub(cursor.col);
                        cursor.consume_columns(pad);
                    } else if item_marker.start() < line_start {
                        if cursor.is_blank() || cursor.peek_indent().1 >= item.indent_cols {
                            cursor.consume_columns(item.indent_cols);
                        } else {
                            break;
                        }
                    } else {
                        break;
                    }
                } else if cursor.is_blank() && item_range.start() < line_start {
                    if item.children.is_empty()
                        && item.task.is_none()
                        && !empty_list_item_allows_next_line_source(source, item_range, line_start)
                    {
                        break;
                    }
                    if cursor.peek_indent().1 < item.indent_cols {
                        break;
                    }
                    cursor.consume_columns(item.indent_cols);
                } else {
                    break;
                }
                cur = item_node;
            }
            GreenKind::FootnoteDefinition(fd)
                if covers_line || (cursor.is_blank() && range.start() < line_start) =>
            {
                let marker_range = fd.marker_range.offset_by(base);
                if covers_line {
                    if marker_range.start() >= cursor.byte && marker_range.end() <= content_end {
                        cursor.advance_to(marker_range.end());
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
                } else {
                    if cursor.peek_indent().1 < 4 {
                        break;
                    }
                    cursor.consume_columns(4);
                }
                cur = node;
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

/// Leading list item metadata parsed from a Markdown snippet, borrowing the
/// parsed snippet slices so callers cannot pass mismatched text or invalid
/// byte offsets into `rebase_list_item`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LeadingListItem<'a> {
    /// Bullet or ordered list kind for the first line's marker.
    pub kind: ListKind,
    /// True when line 0 contains only the list marker and optional horizontal
    /// whitespace.
    pub is_empty_item: bool,
    first_line_from_marker: &'a str,
    continuation_text: Option<&'a str>,
    pub(crate) marker_start: usize,
    pub(crate) pre_quote_indent_cols: usize,
    pub(crate) quote_depth: usize,
    pub(crate) indent_cols: usize,
}

/// Parses a leading list item from the first line of `text`, allowing
/// arbitrary leading indentation and enclosing blockquote `>` markers (such as
/// a list item copied from a nested or blockquoted list).
///
/// Rejects empty first lines and CommonMark thematic breaks (`---`, `- - -`,
/// `* * *`), which take precedence over bullet markers.
pub fn parse_leading_list_item(text: &str) -> Option<LeadingListItem<'_>> {
    let (first_line, continuation_text) = split_first_raw_line(text);
    if first_line.is_empty() {
        return None;
    }
    let mut cursor = LineCursor::new(first_line, 0, first_line.len(), first_line.len());
    let mut pre_quote_indent_cols = 0;
    let mut quote_depth = 0;

    // Allow arbitrary leading indentation before the first `>` so quoted items
    // copied from inside nested lists (`    > - item`) parse cleanly, then use
    // CommonMark's `<= 3` column rule for nested `>` markers.
    let (non_ws, indent) = cursor.peek_indent();
    if non_ws < cursor.content_end && first_line.as_bytes()[non_ws] == b'>' {
        pre_quote_indent_cols = indent;
        consume_leading_quote(&mut cursor);
        quote_depth = 1;
        while quote_depth < super::MAX_CONTAINER_DEPTH
            && try_consume_blockquote(&mut cursor).is_some()
        {
            quote_depth += 1;
        }
    }

    let (marker_byte, indent_cols) = cursor.peek_indent();
    if marker_byte >= cursor.content_end {
        return None;
    }
    let rest = &first_line[marker_byte..];
    if super::leaf::parse_thematic_break(rest, 0).is_some() {
        return None;
    }
    let marker_col = cursor.col + indent_cols;
    let parsed = parse_list_marker(rest, marker_col, Some(0))?;
    Some(LeadingListItem {
        kind: parsed.kind,
        is_empty_item: parsed.is_empty_item,
        first_line_from_marker: rest,
        continuation_text,
        marker_start: marker_byte,
        pre_quote_indent_cols,
        quote_depth,
        indent_cols,
    })
}

/// Rebases a parsed list item snippet line by line onto `target_prefix`.
///
/// Line 0 begins at the parsed list marker verbatim. Continuation lines strip
/// up to `leading`'s enclosing blockquote markers and indentation columns
/// (clamping outdented lines at column 0 inside the target frame, and emitting
/// remaining spaces if a tab was split across the stripped prefix) and prepend
/// `target_prefix` (or its blank prefix on empty lines).
///
/// Interior `\t` characters after the stripped outer prefix are preserved
/// verbatim rather than rewritten across 4-column tab stops. This matches
/// `indent_list` and ordinary paste in `md-edit` and avoids corrupting literal
/// tabs inside fenced code blocks, indented code blocks, HTML blocks, or
/// inline code spans without coupling rebasing to full block parsing.
pub fn rebase_list_item(
    leading: LeadingListItem<'_>,
    target_prefix: &super::ListContainerPrefix,
    newline: &str,
) -> String {
    let cap = leading.first_line_from_marker.len()
        + leading
            .continuation_text
            .map_or(0, |t| t.len() + newline.len());
    let mut out = String::with_capacity(cap);
    out.push_str(leading.first_line_from_marker);

    if let Some(mut rest_lines) = leading.continuation_text {
        loop {
            let (line, next) = split_first_raw_line(rest_lines);
            out.push_str(newline);
            let stripped = strip_list_container_prefix(
                line,
                leading.pre_quote_indent_cols,
                leading.quote_depth,
                leading.indent_cols,
            );
            if stripped.leading_spaces == 0 && stripped.rest.is_empty() {
                out.push_str(&target_prefix.blank);
            } else {
                out.push_str(&target_prefix.continuation);
                for _ in 0..stripped.leading_spaces {
                    out.push(' ');
                }
                out.push_str(stripped.rest);
            }
            match next {
                Some(tail) => rest_lines = tail,
                None => break,
            }
        }
    }
    out
}

fn split_first_raw_line(text: &str) -> (&str, Option<&str>) {
    match text.bytes().position(|b| matches!(b, b'\n' | b'\r')) {
        Some(pos) => {
            let next =
                if text.as_bytes()[pos] == b'\r' && text.as_bytes().get(pos + 1) == Some(&b'\n') {
                    pos + 2
                } else {
                    pos + 1
                };
            (&text[..pos], Some(&text[next..]))
        }
        None => (text, None),
    }
}

/// Result of stripping leading blockquote markers and indentation columns from
/// a list continuation line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StrippedListPrefix<'a> {
    pub(crate) leading_spaces: usize,
    pub(crate) rest: &'a str,
}

pub(crate) fn strip_list_container_prefix(
    line: &str,
    pre_quote_indent_cols: usize,
    quote_depth: usize,
    indent_cols: usize,
) -> StrippedListPrefix<'_> {
    let mut cursor = LineCursor::new(line, 0, line.len(), line.len());
    let mut stripped_quotes = 0;
    let max_first_quote_indent = pre_quote_indent_cols.saturating_add(3);
    for step in 0..quote_depth {
        if step == 0 {
            let (non_ws, indent) = cursor.peek_indent();
            if indent > max_first_quote_indent
                || non_ws >= cursor.content_end
                || line.as_bytes()[non_ws] != b'>'
            {
                break;
            }
            consume_leading_quote(&mut cursor);
            stripped_quotes += 1;
        } else if try_consume_blockquote(&mut cursor).is_some() {
            stripped_quotes += 1;
        } else {
            break;
        }
    }
    let strip_cols = if stripped_quotes == quote_depth {
        indent_cols
    } else if stripped_quotes == 0 {
        pre_quote_indent_cols
    } else {
        0
    };
    if strip_cols > 0 {
        let (_, available) = cursor.peek_indent();
        let to_consume = available.min(strip_cols);
        if to_consume > 0 {
            cursor.consume_columns(to_consume);
        }
    }
    StrippedListPrefix {
        leading_spaces: cursor.virtual_spaces,
        rest: cursor.rest(),
    }
}

fn consume_leading_quote(cursor: &mut LineCursor<'_>) {
    cursor.skip_ws();
    cursor.byte += 1;
    cursor.col += 1;
    cursor.consume_columns(1);
}
