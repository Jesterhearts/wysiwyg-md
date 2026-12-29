use super::lexer::HtmlToken;
use super::lexer::LexMode;
use super::lexer::tokenize;
use super::mapping::NormalizedHtml;
use super::mapping::normalize_html_lines;
use super::mapping::normalize_text_lines;
use crate::ast::Block;
use crate::ast::BlockKind;
use crate::ast::Inline;
use crate::ast::InlineKind;
use crate::ast::TextLine;
use crate::source::TextSource;
use crate::span::TextRange;

/// Raw `<details>` or `<summary>` tag discovered while scanning HTML.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HtmlDetailsTag {
    OpenDetails {
        range: TextRange,
        default_open: bool,
        quote_depth: usize,
    },
    CloseDetails {
        range: TextRange,
    },
    OpenSummary {
        range: TextRange,
    },
    CloseSummary {
        range: TextRange,
    },
}

/// Matched collapsible HTML `<details>` block with exact source byte ranges.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HtmlDetailsBlock {
    /// Full source range from the start of the opening `<details>` line to the
    /// end of the closing `</details>` line (excluding trailing line ending).
    pub range: TextRange,
    /// Exact source byte range of the `<details ...>` opening tag.
    pub open_tag: TextRange,
    /// Collapsible header line range (`<details>` through `</summary>`), when
    /// cleanly separated onto its own line(s) before the closing line.
    pub header: Option<TextRange>,
    /// Closing `</details>` line range, when cleanly on its own line after the
    /// header.
    pub footer: Option<TextRange>,
    /// Plain-text summary label (defaults to `"Details"` when absent or empty).
    pub summary: String,
    /// Whether the opening `<details>` tag included the `open` boolean
    /// attribute.
    pub default_open: bool,
}

enum SummaryState {
    Awaiting,
    Rejected,
    Open {
        open_tag: TextRange,
        nested: usize,
    },
    Closed {
        open_tag: TextRange,
        close_tag: TextRange,
    },
}

struct OpenDetails {
    open_tag: TextRange,
    default_open: bool,
    quote_depth: usize,
    summary: SummaryState,
}

/// Matches `<details>` and `<summary>` tags within `bounds`, returning
/// collapsible [`HtmlDetailsBlock`] entries ordered outer-before-inner.
pub(super) fn build_details_blocks_in_bounds(
    source: &dyn TextSource,
    blocks: &[Block],
    tags: &[HtmlDetailsTag],
    suppressed: &[TextRange],
    comments: &[TextRange],
    bounds: TextRange,
) -> Vec<HtmlDetailsBlock> {
    let bounds = TextRange::new(
        bounds.start().min(source.byte_len()),
        bounds.end().min(source.byte_len()),
    );
    let mut stack: Vec<OpenDetails> = Vec::new();
    let mut out: Vec<HtmlDetailsBlock> = Vec::new();

    for &tag in tags {
        match tag {
            HtmlDetailsTag::OpenDetails {
                range,
                default_open,
                quote_depth,
            } => {
                // Reject an enclosing `<summary>` (or awaiting parent) if a
                // nested `<details>` opens before it closes, keeping all
                // completed summary ranges disjoint and preventing late
                // whitespace scans across nested descendants.
                if let Some(parent) = stack.last_mut()
                    && matches!(
                        parent.summary,
                        SummaryState::Awaiting | SummaryState::Open { .. }
                    )
                {
                    parent.summary = SummaryState::Rejected;
                }
                stack.push(OpenDetails {
                    open_tag: range,
                    default_open,
                    quote_depth,
                    summary: SummaryState::Awaiting,
                });
            }
            HtmlDetailsTag::OpenSummary { range } => {
                if let Some(open) = stack.last_mut() {
                    match &mut open.summary {
                        SummaryState::Awaiting => {
                            if open.open_tag.start() >= bounds.start()
                                && range.start() >= open.open_tag.end()
                                && range.end() <= bounds.end()
                                && is_ws_or_html_comments(
                                    source,
                                    blocks,
                                    TextRange::new(open.open_tag.end(), range.start()),
                                    comments,
                                    open.quote_depth,
                                )
                            {
                                open.summary = SummaryState::Open {
                                    open_tag: range,
                                    nested: 0,
                                };
                            } else {
                                open.summary = SummaryState::Rejected;
                            }
                        }
                        SummaryState::Open { nested, .. } => {
                            *nested = nested.saturating_add(1);
                        }
                        SummaryState::Rejected | SummaryState::Closed { .. } => {}
                    }
                }
            }
            HtmlDetailsTag::CloseSummary { range } => {
                if let Some(open) = stack.last_mut()
                    && let SummaryState::Open { open_tag, nested } = &mut open.summary
                {
                    if *nested > 0 {
                        *nested -= 1;
                    } else {
                        open.summary = SummaryState::Closed {
                            open_tag: *open_tag,
                            close_tag: range,
                        };
                    }
                }
            }
            HtmlDetailsTag::CloseDetails { range: close_tag } => {
                let Some(open) = stack.pop() else {
                    continue;
                };
                if let Some(block) =
                    finish_block(source, blocks, suppressed, open, close_tag, bounds)
                {
                    out.push(block);
                }
            }
        }
    }

    // Order outer blocks before nested inner blocks so layout can skip inner
    // blocks in one step when an outer block is collapsed.
    out.sort_by(|a, b| {
        a.range
            .start()
            .cmp(&b.range.start())
            .then_with(|| b.range.end().cmp(&a.range.end()))
    });
    out
}

fn finish_block(
    source: &dyn TextSource,
    blocks: &[Block],
    suppressed: &[TextRange],
    open: OpenDetails,
    close_tag: TextRange,
    bounds: TextRange,
) -> Option<HtmlDetailsBlock> {
    if open.open_tag.start() < bounds.start()
        || open.open_tag.end() > close_tag.start()
        || close_tag.end() > bounds.end()
    {
        return None;
    }
    let open_line_start = leading_ws_or_quote_line_start(
        source,
        blocks,
        open.open_tag.start(),
        bounds.start(),
        open.quote_depth,
    )?;
    let close_line_end = trailing_ws_line_end(source, close_tag.end(), bounds.end())?;
    let close_line_start = line_start(source, close_tag.start(), bounds.start());
    let (summary, summary_close) = match open.summary {
        SummaryState::Closed {
            open_tag: s_open,
            close_tag: s_close,
        } if s_open.end() <= s_close.start() && s_close.end() <= close_tag.start() => (
            extract_summary_label(
                source,
                blocks,
                suppressed,
                TextRange::new(s_open.end(), s_close.start()),
            ),
            Some(s_close),
        ),
        _ => ("Details".into(), None),
    };
    let header_tag_end = summary_close.map_or(open.open_tag.end(), |s| s.end());
    let header_line_end = line_end(source, header_tag_end, bounds.end());
    let header_clean = header_line_end < close_line_start
        && trailing_ws_line_end(source, header_tag_end, bounds.end()) == Some(header_line_end);
    let header = header_clean.then_some(TextRange::new(open_line_start, header_line_end));
    let footer_clean = close_line_start > header_line_end
        && leading_ws_or_quote_line_start(
            source,
            blocks,
            close_tag.start(),
            bounds.start(),
            open.quote_depth,
        ) == Some(close_line_start);
    let footer = footer_clean.then_some(TextRange::new(close_line_start, close_line_end));
    Some(HtmlDetailsBlock {
        range: TextRange::new(open_line_start, close_line_end),
        open_tag: open.open_tag,
        header,
        footer,
        summary,
        default_open: open.default_open,
    })
}

fn leading_ws_or_quote_line_start(
    source: &dyn TextSource,
    blocks: &[Block],
    offset: usize,
    min_start: usize,
    max_quotes: usize,
) -> Option<usize> {
    let end = offset.clamp(min_start, source.byte_len());
    let mut i = end;
    let mut quotes = 0usize;
    let start = loop {
        if i == min_start {
            break min_start;
        }
        i -= 1;
        match source.byte_at(i) {
            Some(b'\n' | b'\r') => break i + 1,
            Some(b' ' | b'\t') => {}
            Some(b'>') if quotes < max_quotes => {
                quotes += 1;
            }
            _ => return None,
        }
    };
    if quotes == 0 {
        return Some(start);
    }
    // Verify via the parsed AST that every `>` on this line belongs to an
    // enclosing blockquote container prefix (including blockquotes nested
    // inside indented list items) rather than literal content.
    let content_start = leaf_line_content_start_on_line(blocks, start, end)?;
    if content_start < start || content_start > end {
        return None;
    }
    let after_prefix = source.slice_range(TextRange::new(content_start, end));
    after_prefix
        .bytes()
        .all(|b| matches!(b, b' ' | b'\t'))
        .then_some(start)
}

/// Returns true when `bytes` consists solely of horizontal ASCII whitespace
/// and at most `max_quotes` `>` blockquote markers.
fn is_ws_and_at_most_quotes(
    bytes: &[u8],
    max_quotes: usize,
) -> bool {
    let mut quotes = 0usize;
    for &b in bytes {
        match b {
            b' ' | b'\t' => {}
            b'>' if quotes < max_quotes => quotes += 1,
            _ => return false,
        }
    }
    true
}

/// Returns the container-stripped content start byte offset for the leaf AST
/// line overlapping `line_start..=line_end`, or `None` if
/// `line_start..line_end` is a blank or container-only line between leaf
/// blocks.
fn leaf_line_content_start_on_line(
    mut blocks: &[Block],
    line_start: usize,
    line_end: usize,
) -> Option<usize> {
    loop {
        let idx = blocks.partition_point(|b| b.range.end() <= line_start);
        let block = blocks.get(idx)?;
        if block.range.start() > line_end {
            return None;
        }
        match &block.kind {
            BlockKind::BlockQuote { children, .. }
            | BlockKind::FootnoteDefinition { children, .. } => {
                blocks = children;
            }
            BlockKind::List { items, .. } => {
                let item_idx = items.partition_point(|it| it.range.end() <= line_start);
                let item = items.get(item_idx)?;
                if item.range.start() > line_end {
                    return None;
                }
                blocks = &item.children;
            }
            BlockKind::HtmlBlock { lines, .. } => {
                let li = lines.partition_point(|l| l.range.end() <= line_start);
                let line = lines.get(li)?;
                return (line.range.start() <= line_end).then_some(line.range.start());
            }
            BlockKind::Paragraph { lines, .. } | BlockKind::Heading { lines, .. } => {
                let li = lines.partition_point(|l| l.range.end() <= line_start);
                let line = lines.get(li)?;
                return (line.range.start() <= line_end).then_some(line.range.start());
            }
            BlockKind::CodeBlock { .. }
            | BlockKind::LinkDefinition(_)
            | BlockKind::Table { .. }
            | BlockKind::Frontmatter { .. }
            | BlockKind::ThematicBreak { .. } => return None,
        }
    }
}

fn trailing_ws_line_end(
    source: &dyn TextSource,
    offset: usize,
    max_end: usize,
) -> Option<usize> {
    let limit = max_end.min(source.byte_len());
    let mut i = offset.min(limit);
    while i < limit {
        match source.byte_at(i) {
            Some(b'\n' | b'\r') => return Some(i),
            Some(b' ' | b'\t') => i += 1,
            _ => return None,
        }
    }
    Some(limit)
}

fn line_start(
    source: &dyn TextSource,
    offset: usize,
    min_start: usize,
) -> usize {
    let mut i = offset.clamp(min_start, source.byte_len());
    while i > min_start {
        i -= 1;
        if matches!(source.byte_at(i), Some(b'\n' | b'\r')) {
            return i + 1;
        }
    }
    min_start
}

fn line_end(
    source: &dyn TextSource,
    offset: usize,
    max_end: usize,
) -> usize {
    let limit = max_end.min(source.byte_len());
    let mut i = offset.min(limit);
    while i < limit {
        if matches!(source.byte_at(i), Some(b'\n' | b'\r')) {
            break;
        }
        i += 1;
    }
    i
}

/// Returns true if `range` contains only ASCII whitespace, AST-confirmed
/// blockquote line prefixes up to `max_quotes`, and scanner-confirmed HTML
/// comments (present in `comments`), so raw-text elements, CDATA sections, and
/// literal comments inside indented code blocks are never mistaken for HTML
/// header comments.
fn is_ws_or_html_comments(
    source: &dyn TextSource,
    blocks: &[Block],
    range: TextRange,
    comments: &[TextRange],
    max_quotes: usize,
) -> bool {
    if range.is_empty() {
        return true;
    }
    let slice = source.slice_range(range);
    let bytes = slice.as_bytes();
    let mut i = 0;
    let mut at_line_start = false;
    while i < bytes.len() {
        if at_line_start {
            at_line_start = false;
            if max_quotes > 0 {
                let line_rel_end = bytes[i..]
                    .iter()
                    .position(|&b| matches!(b, b'\n' | b'\r'))
                    .map_or(bytes.len(), |rel| i + rel);
                let abs_start = range.start() + i;
                let abs_end = range.start() + line_rel_end;
                let prefix_end = if let Some(content_start) =
                    leaf_line_content_start_on_line(blocks, abs_start, abs_end)
                {
                    content_start.clamp(abs_start, abs_end) - range.start()
                } else {
                    line_rel_end
                };
                if !is_ws_and_at_most_quotes(&bytes[i..prefix_end], max_quotes) {
                    return false;
                }
                i = prefix_end;
                if i >= bytes.len() {
                    break;
                }
            }
        }
        if bytes[i] == b'\r' {
            i += 1;
            if bytes.get(i) == Some(&b'\n') {
                i += 1;
            }
            at_line_start = true;
        } else if bytes[i] == b'\n' {
            i += 1;
            at_line_start = true;
        } else if bytes[i].is_ascii_whitespace() {
            i += 1;
        } else if bytes[i..].starts_with(b"<!--") {
            let abs = range.start() + i;
            let idx = comments.partition_point(|r| r.end() <= abs);
            if let Some(comment) = comments.get(idx)
                && comment.start() == abs
                && comment.end() <= range.end()
            {
                i = comment.end() - range.start();
            } else {
                return false;
            }
        } else {
            return false;
        }
    }
    true
}

/// Extracts a plain-text `<summary>` label from the parsed Markdown `blocks`
/// overlapping `content_range`.
///
/// Reuses `suppressed` from [`super::analyze_html`] so comment/CDATA/raw-text
/// suppression matches document scanning, and preserves Markdown code spans
/// and math in blank-line summaries as literal text. Deliberate scoping
/// boundary: code and math spans are checked as whole nodes at their start
/// offset rather than split when suppression closes mid-span, and HTML
/// declarations inside `<summary>` rely on normal HTML lexing.
fn extract_summary_label(
    source: &dyn TextSource,
    blocks: &[Block],
    suppressed: &[TextRange],
    content_range: TextRange,
) -> String {
    if content_range.is_empty() {
        return "Details".into();
    }
    let mut stack: Vec<&Block> = Vec::new();
    push_overlapping_blocks(blocks, content_range, &mut stack);

    let mut joined = String::with_capacity(content_range.len());
    let mut prev_block_end: Option<usize> = None;
    while let Some(block) = stack.pop() {
        if block.range.end() <= content_range.start() || block.range.start() >= content_range.end()
        {
            continue;
        }
        let block_sep_visible = !joined.is_empty()
            && !is_separator_suppressed(suppressed, prev_block_end, block.range.start());
        match &block.kind {
            BlockKind::HtmlBlock { lines, .. } => {
                if block_sep_visible {
                    joined.push(' ');
                }
                let block_overlap = TextRange::new(
                    block.range.start().max(content_range.start()),
                    block.range.end().min(content_range.end()),
                );
                let first = lines.partition_point(|l| l.range.end() <= block_overlap.start());
                let count =
                    lines[first..].partition_point(|l| l.range.start() < block_overlap.end());
                let norm = normalize_html_lines(source, &lines[first..first + count]);
                let full_text = norm.as_str();
                let full_map = norm.source_map();
                for_each_unsuppressed_subrange(block_overlap, suppressed, |sub| {
                    let norm_range = full_map.src_to_norm_range(sub, full_text.len());
                    append_html_summary_text(&full_text[norm_range], &mut joined);
                });
                prev_block_end = Some(block_overlap.end());
            }
            BlockKind::Paragraph { lines, inlines } | BlockKind::Heading { lines, inlines, .. } => {
                if block_sep_visible {
                    joined.push(' ');
                }
                let first = lines.partition_point(|l| l.range.end() <= content_range.start());
                let count =
                    lines[first..].partition_point(|l| l.range.start() < content_range.end());
                append_inline_summary_text(
                    source,
                    &lines[first..first + count],
                    inlines,
                    suppressed,
                    content_range,
                    &mut joined,
                );
                prev_block_end = Some(block.range.end().min(content_range.end()));
            }
            BlockKind::CodeBlock { lines, .. } => {
                let mut pushed_sep = false;
                for line in lines.lines_in_range(content_range) {
                    let overlap = TextRange::new(
                        line.range.start().max(content_range.start()),
                        line.range.end().min(content_range.end()),
                    );
                    for_each_unsuppressed_subrange(overlap, suppressed, |sub| {
                        if !pushed_sep && block_sep_visible {
                            joined.push(' ');
                            pushed_sep = true;
                        }
                        joined.push_str(&crate::text::replace_nul(&source.slice_range(sub)));
                    });
                }
                prev_block_end = Some(block.range.end().min(content_range.end()));
            }
            BlockKind::Table { header, rows, .. } => {
                if header.range.start() < content_range.end()
                    && header.range.end() > content_range.start()
                {
                    append_table_row_summary(
                        source,
                        header,
                        suppressed,
                        content_range,
                        &mut prev_block_end,
                        &mut joined,
                    );
                }
                let first = rows.partition_point(|r| r.range.end() <= content_range.start());
                for row in &rows[first..] {
                    if row.range.start() >= content_range.end() {
                        break;
                    }
                    append_table_row_summary(
                        source,
                        row,
                        suppressed,
                        content_range,
                        &mut prev_block_end,
                        &mut joined,
                    );
                }
            }
            BlockKind::BlockQuote { children, .. }
            | BlockKind::FootnoteDefinition { children, .. } => {
                push_overlapping_blocks(children, content_range, &mut stack);
            }
            BlockKind::List { items, .. } => {
                let first = items.partition_point(|it| it.range.end() <= content_range.start());
                let count =
                    items[first..].partition_point(|it| it.range.start() < content_range.end());
                for item in items[first..first + count].iter().rev() {
                    push_overlapping_blocks(&item.children, content_range, &mut stack);
                }
            }
            BlockKind::Frontmatter { .. }
            | BlockKind::LinkDefinition(_)
            | BlockKind::ThematicBreak { .. } => {}
        }
    }

    let clean: String = joined
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if clean.is_empty() {
        "Details".into()
    } else {
        clean
    }
}

fn push_overlapping_blocks<'a>(
    blocks: &'a [Block],
    content_range: TextRange,
    stack: &mut Vec<&'a Block>,
) {
    let first = blocks.partition_point(|b| b.range.end() <= content_range.start());
    let count = blocks[first..].partition_point(|b| b.range.start() < content_range.end());
    for block in blocks[first..first + count].iter().rev() {
        stack.push(block);
    }
}

fn append_table_row_summary(
    source: &dyn TextSource,
    row: &crate::ast::TableRow,
    suppressed: &[TextRange],
    content_range: TextRange,
    prev_end: &mut Option<usize>,
    joined: &mut String,
) {
    let first = row
        .cells
        .partition_point(|c| c.range.end() <= content_range.start());
    for cell in &row.cells[first..] {
        if cell.range.start() >= content_range.end() {
            break;
        }
        if !joined.is_empty() && !is_separator_suppressed(suppressed, *prev_end, cell.range.start())
        {
            joined.push(' ');
        }
        append_inline_summary_text(
            source,
            &[],
            &cell.inlines,
            suppressed,
            content_range,
            joined,
        );
        *prev_end = Some(cell.range.end().min(content_range.end()));
    }
}

fn append_inline_summary_text(
    source: &dyn TextSource,
    block_lines: &[TextLine],
    inlines: &[Inline],
    suppressed: &[TextRange],
    content_range: TextRange,
    joined: &mut String,
) {
    let mut cached_norm: Option<NormalizedHtml<'_>> = None;
    let mut stack: Vec<&Inline> = inlines.iter().rev().collect();
    while let Some(inl) = stack.pop() {
        if inl.range.end() <= content_range.start() || inl.range.start() >= content_range.end() {
            continue;
        }
        let overlap = TextRange::new(
            inl.range.start().max(content_range.start()),
            inl.range.end().min(content_range.end()),
        );
        match &inl.kind {
            InlineKind::InlineHtml => {
                for_each_unsuppressed_subrange(overlap, suppressed, |sub| {
                    let raw_piece;
                    let text = if block_lines.is_empty() {
                        raw_piece = source.slice_range(sub);
                        raw_piece.as_ref()
                    } else {
                        let norm = cached_norm
                            .get_or_insert_with(|| normalize_text_lines(source, block_lines));
                        let range = norm
                            .source_map()
                            .src_to_norm_range(sub, norm.as_str().len());
                        &norm.as_str()[range]
                    };
                    // Each unsuppressed inline HTML span uses a fresh local
                    // lexer so HTML inside image descriptions cannot suppress
                    // subsequent label text.
                    append_html_summary_text(text, joined);
                });
            }
            InlineKind::CodeSpan { value, .. } => {
                if !is_offset_suppressed(suppressed, overlap.start()) {
                    joined.push_str(&crate::text::replace_nul(value));
                }
            }
            InlineKind::InlineMath { latex } | InlineKind::DisplayMath { latex } => {
                if !is_offset_suppressed(suppressed, overlap.start()) {
                    joined.push_str(&crate::text::replace_nul(latex));
                }
            }
            InlineKind::Text => {
                for_each_unsuppressed_subrange(overlap, suppressed, |sub| {
                    joined.push_str(&crate::text::replace_nul(&source.slice_range(sub)));
                });
            }
            InlineKind::FootnoteReference { .. } => {}
            InlineKind::Escape { ch } => {
                if !is_offset_suppressed(suppressed, overlap.start()) {
                    joined.push(*ch);
                }
            }
            InlineKind::Entity { decoded } => {
                if !is_offset_suppressed(suppressed, overlap.start()) {
                    joined.push_str(decoded);
                }
            }
            InlineKind::SoftBreak | InlineKind::HardBreak { .. } => {
                if !is_offset_suppressed(suppressed, overlap.start()) {
                    joined.push(' ');
                }
            }
            InlineKind::Emphasis { children, .. }
            | InlineKind::Strong { children, .. }
            | InlineKind::Strikethrough { children, .. }
            | InlineKind::Insert { children }
            | InlineKind::Highlight { children }
            | InlineKind::Superscript { children }
            | InlineKind::Subscript { children }
            | InlineKind::Link { children, .. }
            | InlineKind::Image { children, .. } => {
                for child in children.iter().rev() {
                    stack.push(child);
                }
            }
        }
    }
}

/// Calls `visit` for every sub-range of `range` not covered by `suppressed`
/// (sorted, non-overlapping ranges).
fn for_each_unsuppressed_subrange(
    range: TextRange,
    suppressed: &[TextRange],
    mut visit: impl FnMut(TextRange),
) {
    let mut cur = range.start();
    let idx = suppressed.partition_point(|s| s.end() <= cur);
    for sup in &suppressed[idx..] {
        if sup.start() >= range.end() {
            break;
        }
        if sup.start() > cur {
            visit(TextRange::new(cur, sup.start()));
        }
        cur = cur.max(sup.end());
        if cur >= range.end() {
            return;
        }
    }
    if cur < range.end() {
        visit(TextRange::new(cur, range.end()));
    }
}

/// Returns true when the entire intervening boundary between `prev_end` and
/// `next_start` is covered by one suppressed HTML interval (for example a
/// comment spanning a blank line mid-word), so no synthetic space should be
/// inserted between the two blocks or cells.
fn is_separator_suppressed(
    suppressed: &[TextRange],
    prev_end: Option<usize>,
    next_start: usize,
) -> bool {
    let Some(prev) = prev_end else {
        return false;
    };
    if prev < next_start {
        let idx = suppressed.partition_point(|r| r.end() <= prev);
        suppressed
            .get(idx)
            .is_some_and(|r| r.start() <= prev && r.end() >= next_start)
    } else {
        is_offset_suppressed(suppressed, next_start)
    }
}

fn is_offset_suppressed(
    suppressed: &[TextRange],
    offset: usize,
) -> bool {
    let idx = suppressed.partition_point(|r| r.end() <= offset);
    suppressed.get(idx).is_some_and(|r| r.start() <= offset)
}

fn append_html_summary_text(
    raw: &str,
    joined: &mut String,
) {
    let mut mode = LexMode::Normal;
    tokenize(raw, &mut mode, |token| {
        match token {
            HtmlToken::Text { decoded, .. } => {
                joined.push_str(decoded);
            }
            HtmlToken::OpenTag { name, .. } if name == b"br" => {
                joined.push(' ');
            }
            HtmlToken::OpenTag { .. }
            | HtmlToken::CloseTag { .. }
            | HtmlToken::SuppressStart { .. }
            | HtmlToken::SuppressEnd { .. } => {}
        }
        true
    });
}
