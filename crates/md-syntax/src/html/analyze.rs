use std::sync::Arc;

use super::HtmlDetailsBlock;
use super::HtmlImage;
use super::HtmlScanner;
use super::details::build_details_blocks_in_bounds;
use super::mapping::SourceMap;
use super::mapping::normalize_code_lines;
use super::mapping::normalize_fenced_code_block;
use super::mapping::normalize_html_lines;
use super::mapping::normalize_text_lines;
use crate::ast::Block;
use crate::ast::BlockKind;
use crate::ast::CodeBlockKind;
use crate::ast::Inline;
use crate::ast::InlineKind;
use crate::ast::ListItem;
use crate::ast::TextLine;
use crate::source::TextSource;
use crate::span::TextRange;

/// Document-level HTML analysis produced by [`analyze_html`].
///
/// Gives Markdown renderers and editors all HTML-derived images, `<details>`
/// blocks, spellcheckable `<summary>` text, image/spell suppression intervals,
/// and `<a href="...">` link intervals without driving HTML lexing manually.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HtmlDocument {
    /// `<img ...>` tags discovered in HTML blocks and inline HTML outside
    /// headings and tables, in source order.
    pub images: Vec<HtmlImage>,
    /// Matched collapsible `<details>` blocks, ordered outer-before-inner.
    pub details: Vec<HtmlDetailsBlock>,
    /// Spellcheckable `<summary>` text ranges inside HTML blocks and inline
    /// HTML remainders outside headings and tables, in source order.
    pub summary_text: Vec<TextRange>,
    /// Sorted, non-overlapping source intervals where HTML comments, CDATA
    /// sections, or raw-text elements suppress Markdown images and math.
    pub suppressed_images: Vec<TextRange>,
    /// Sorted, non-overlapping source intervals where HTML comments, CDATA
    /// sections, raw-text elements, or `<code>`/`<pre>` wrappers suppress
    /// spellchecking.
    pub suppressed_spell: Vec<TextRange>,
    /// Sorted, non-overlapping source intervals wrapped by an enclosing
    /// `<a href="...">` tag, sharing the anchor's `Arc<str>` URL target.
    pub link_wraps: Vec<(TextRange, Arc<str>)>,
    /// True when HTML state stays open across any top-level block boundary
    /// (including top-level list item boundaries) or remains open at the end
    /// of the analyzed blocks.
    pub has_cross_block_html: bool,
}

impl HtmlDocument {
    /// Returns true when `offset` lies inside a range where HTML comments,
    /// CDATA sections, or raw-text elements suppress images and math.
    pub fn is_image_suppressed(
        &self,
        offset: usize,
    ) -> bool {
        contains_offset(&self.suppressed_images, offset)
    }

    /// Returns true when `offset` lies inside a range where HTML comments,
    /// CDATA sections, raw-text elements, or `<code>`/`<pre>` wrappers suppress
    /// spellchecking.
    pub fn is_spell_suppressed(
        &self,
        offset: usize,
    ) -> bool {
        contains_offset(&self.suppressed_spell, offset)
    }

    /// Returns the enclosing `<a href="...">` URL wrapping `offset`, if any,
    /// returning `None` while `offset` is suppressed by an HTML comment, CDATA
    /// section, or raw-text element.
    pub fn link_href_at(
        &self,
        offset: usize,
    ) -> Option<&Arc<str>> {
        if self.is_image_suppressed(offset) {
            return None;
        }
        let idx = self.link_wraps.partition_point(|(r, _)| r.end() <= offset);
        self.link_wraps
            .get(idx)
            .filter(|(r, _)| r.start() <= offset)
            .map(|(_, href)| href)
    }
}

/// Analyzes HTML blocks, inline HTML, cross-block suppression, `<details>`
/// regions, and `<a href="...">` wrappers across the supplied `blocks` slice.
///
/// Scans strictly within the source ranges covered by `blocks` (never reading
/// outside `blocks.first().range.start()..blocks.last().range.end()`), so
/// callers may pass either a full [`crate::SyntaxTree::blocks`] slice or a
/// windowed slice returned by [`crate::IncrementalParser::blocks_in_range`].
///
/// See [`crate::html`] module docs for the deliberate scoping boundaries.
pub fn analyze_html(
    source: &dyn TextSource,
    blocks: &[Block],
) -> HtmlDocument {
    enum Action<'a> {
        Enter(&'a Block, usize),
        EnterItem(&'a ListItem, usize),
        ExitTopBlock,
        ExitBlockQuote,
        ExitHeading,
        ExitTable,
    }

    let Some(first_block) = blocks.first() else {
        return HtmlDocument::default();
    };
    let bounds = TextRange::new(
        blocks
            .iter()
            .map(|b| b.range.start())
            .min()
            .unwrap_or(first_block.range.start()),
        blocks
            .iter()
            .map(|b| b.range.end())
            .max()
            .unwrap_or(first_block.range.end()),
    );

    let mut scanner = HtmlScanner::new();
    let mut quote_depth = 0usize;
    let mut heading_depth = 0usize;
    let mut table_depth = 0usize;
    let mut has_cross_block_html = false;
    let mut html_spans_buf: Vec<TextRange> = Vec::new();

    let mut stack: Vec<Action<'_>> = Vec::with_capacity(blocks.len() * 2);
    for block in blocks.iter().rev() {
        stack.push(Action::ExitTopBlock);
        stack.push(Action::Enter(block, 0));
    }

    while let Some(action) = stack.pop() {
        match action {
            Action::ExitTopBlock => {
                scanner.break_delimiter_run();
                if scanner.has_open_state() {
                    has_cross_block_html = true;
                }
            }
            Action::ExitBlockQuote => {
                quote_depth = quote_depth.saturating_sub(1);
                scanner.set_quote_depth(quote_depth);
                scanner.break_delimiter_run();
            }
            Action::ExitHeading => {
                heading_depth = heading_depth.saturating_sub(1);
                scanner.break_delimiter_run();
            }
            Action::ExitTable => {
                table_depth = table_depth.saturating_sub(1);
                scanner.break_delimiter_run();
            }
            Action::EnterItem(item, depth) => {
                scanner.break_delimiter_run();
                for child in item.children.iter().rev() {
                    stack.push(Action::Enter(child, depth + 1));
                }
            }
            Action::Enter(block, depth) => {
                scanner.break_delimiter_run();
                match &block.kind {
                    BlockKind::Frontmatter { .. } | BlockKind::ThematicBreak { .. } => {}
                    BlockKind::CodeBlock { kind, lines } => {
                        match kind {
                            CodeBlockKind::Fenced {
                                open_fence,
                                close_fence,
                                ..
                            } => {
                                // Active suppression can close inside a fenced
                                // code block (including multiline raw-text
                                // closers spanning the fence opener and first
                                // code line), but once suppression ends the
                                // fenced code body is not treated as live
                                // closing HTML wrappers.
                                if scanner.suppresses_images() {
                                    let norm = normalize_fenced_code_block(
                                        source,
                                        *open_fence,
                                        lines,
                                        *close_fence,
                                    );
                                    let _ = scanner.advance_suppression_normalized(&norm);
                                }
                            }
                            CodeBlockKind::Indented => {
                                if scanner.suppresses_images() && !lines.is_empty() {
                                    let norm = normalize_code_lines(source, lines);
                                    let _ = scanner.advance_suppression_normalized(&norm);
                                }
                            }
                        }
                        scanner.break_delimiter_run();
                    }
                    BlockKind::HtmlBlock { lines, .. } => {
                        if heading_depth == 0 && table_depth == 0 {
                            let norm = normalize_html_lines(source, lines);
                            scanner.scan_normalized(&norm, true);
                        }
                    }
                    BlockKind::Table { header, rows, .. } => {
                        table_depth += 1;
                        stack.push(Action::ExitTable);
                        for row in std::iter::once(header).chain(rows.iter()) {
                            visit_table_row(source, row, &mut scanner, &mut html_spans_buf);
                        }
                    }
                    BlockKind::Heading {
                        lines,
                        attributes,
                        inlines,
                        ..
                    } => {
                        heading_depth += 1;
                        stack.push(Action::ExitHeading);
                        visit_text_block(
                            source,
                            lines,
                            inlines,
                            false,
                            &mut scanner,
                            &mut html_spans_buf,
                        );
                        if scanner.suppresses_images()
                            && let Some(attrs) = attributes
                        {
                            let raw = source.slice_range(attrs.range);
                            let _ = scanner.advance_suppression_raw(&raw, attrs.range.start());
                            scanner.break_delimiter_run();
                        }
                    }
                    BlockKind::Paragraph { lines, inlines } => {
                        visit_text_block(
                            source,
                            lines,
                            inlines,
                            heading_depth == 0 && table_depth == 0,
                            &mut scanner,
                            &mut html_spans_buf,
                        );
                    }
                    BlockKind::BlockQuote { children, .. } => {
                        quote_depth += 1;
                        scanner.set_quote_depth(quote_depth);
                        stack.push(Action::ExitBlockQuote);
                        for child in children.iter().rev() {
                            stack.push(Action::Enter(child, depth + 1));
                        }
                    }
                    BlockKind::FootnoteDefinition { children, .. } => {
                        for child in children.iter().rev() {
                            stack.push(Action::Enter(child, depth + 1));
                        }
                    }
                    BlockKind::List { items, .. } => {
                        for item in items.iter().rev() {
                            if depth == 0 {
                                stack.push(Action::ExitTopBlock);
                            }
                            stack.push(Action::EnterItem(item, depth));
                        }
                    }
                    BlockKind::LinkDefinition(def) => {
                        if scanner.suppresses_images() {
                            let raw = source.slice_range(def.range);
                            let _ = scanner.advance_suppression_raw(&raw, def.range.start());
                            scanner.break_delimiter_run();
                        }
                    }
                }
            }
        }
    }

    if scanner.has_open_state() {
        has_cross_block_html = true;
    }
    let (mut doc, details_tags, comment_ranges) =
        scanner.finish(bounds.end(), has_cross_block_html);
    doc.details = build_details_blocks_in_bounds(
        source,
        blocks,
        &details_tags,
        &doc.suppressed_images,
        &comment_ranges,
        bounds,
    );
    doc
}

fn visit_text_block(
    source: &dyn TextSource,
    lines: &[TextLine],
    inlines: &[Inline],
    collect_content: bool,
    scanner: &mut HtmlScanner,
    html_spans_buf: &mut Vec<TextRange>,
) {
    html_spans_buf.clear();
    collect_inline_html_spans(inlines, html_spans_buf);
    if !scanner.suppresses_images() && html_spans_buf.is_empty() {
        return;
    }
    let (Some(first_line), Some(last_line)) = (lines.first(), lines.last()) else {
        return;
    };
    let block_norm = normalize_text_lines(source, lines);
    visit_inline_html_region(
        block_norm.as_str(),
        block_norm.source_map(),
        first_line.range.start(),
        last_line.range.end(),
        html_spans_buf,
        collect_content,
        scanner,
    );
}

fn visit_table_row(
    source: &dyn TextSource,
    row: &crate::ast::TableRow,
    scanner: &mut HtmlScanner,
    html_spans_buf: &mut Vec<TextRange>,
) {
    html_spans_buf.clear();
    for cell in &row.cells {
        collect_inline_html_spans(&cell.inlines, html_spans_buf);
    }
    if !scanner.suppresses_images() && html_spans_buf.is_empty() {
        return;
    }
    let row_raw = source.slice_range(row.range);
    visit_inline_html_region(
        row_raw.as_ref(),
        SourceMap::Direct(row.range.start()),
        row.range.start(),
        row.range.end(),
        html_spans_buf,
        false,
        scanner,
    );
}

/// Shared two-mode scan over a single normalized paragraph, heading, or table
/// row buffer:
/// - While suppressed, advances across `full_text` directly so closing
///   delimiters across inline boundaries (`[^ref]]>`, `<https://...-->`,
///   `![[x](-->)](a)`) work automatically.
/// - While not suppressed, scans only `InlineHtml` nodes outside `Image` alt
///   text.
fn visit_inline_html_region(
    full_text: &str,
    full_map: SourceMap<'_>,
    region_start: usize,
    region_end: usize,
    html_spans: &[TextRange],
    collect_content: bool,
    scanner: &mut HtmlScanner,
) {
    let mut norm_cursor = 0usize;
    let mut src_cursor = region_start;
    let mut span_idx = 0usize;
    loop {
        if scanner.suppresses_images() {
            if norm_cursor >= full_text.len() {
                break;
            }
            let Some(consumed) = scanner
                .advance_suppression_slice(&full_text[norm_cursor..], full_map.shift(norm_cursor))
            else {
                break;
            };
            if consumed == 0 {
                break;
            }
            norm_cursor += consumed;
            src_cursor = full_map.map_byte_end(norm_cursor).unwrap_or(region_end);
        } else {
            while span_idx < html_spans.len() && html_spans[span_idx].end() <= src_cursor {
                span_idx += 1;
            }
            let Some(&span) = html_spans.get(span_idx) else {
                break;
            };
            span_idx += 1;
            let span_norm = full_map.src_to_norm_range(span, full_text.len());
            let clamped_start = span_norm.start.max(norm_cursor);
            let clamped_end = span_norm.end.min(full_text.len());
            if clamped_start >= clamped_end {
                src_cursor = span.end();
                continue;
            }
            let slice = &full_text[clamped_start..clamped_end];
            scanner.scan_with_map(slice, full_map.shift(clamped_start), collect_content);
            norm_cursor = clamped_end;
            src_cursor = span.end();
        }
    }
    scanner.break_delimiter_run();
}

/// Collects `InlineKind::InlineHtml` spans in source order while skipping
/// `InlineKind::Image` subtrees so HTML inside image alt text cannot open
/// wrappers or emit images.
fn collect_inline_html_spans(
    inlines: &[Inline],
    out: &mut Vec<TextRange>,
) {
    let mut stack: Vec<&Inline> = inlines.iter().rev().collect();
    while let Some(inl) = stack.pop() {
        match &inl.kind {
            InlineKind::InlineHtml => out.push(inl.range),
            InlineKind::Image { .. } => {}
            InlineKind::Emphasis { children, .. }
            | InlineKind::Strong { children, .. }
            | InlineKind::Strikethrough { children, .. }
            | InlineKind::Insert { children }
            | InlineKind::Highlight { children }
            | InlineKind::Superscript { children }
            | InlineKind::Subscript { children }
            | InlineKind::Link { children, .. } => {
                for child in children.iter().rev() {
                    stack.push(child);
                }
            }
            InlineKind::Text
            | InlineKind::Escape { .. }
            | InlineKind::Entity { .. }
            | InlineKind::SoftBreak
            | InlineKind::HardBreak { .. }
            | InlineKind::CodeSpan { .. }
            | InlineKind::InlineMath { .. }
            | InlineKind::DisplayMath { .. }
            | InlineKind::FootnoteReference { .. } => {}
        }
    }
}

fn contains_offset(
    ranges: &[TextRange],
    offset: usize,
) -> bool {
    let idx = ranges.partition_point(|r| r.end() <= offset);
    ranges.get(idx).is_some_and(|r| r.start() <= offset)
}
