//! `SumTree`-guided HTML analysis over [`crate::doc_tree::DocumentTree`].
//!
//! Each [`crate::doc_tree::DocumentTree`] snapshot lazily builds at most one
//! [`CachedHtml`] on demand by walking the `SumTree` and skipping subtrees
//! without [`ContentFlags::MAY_HAVE_HTML`] in `O(log N)` whenever no HTML
//! comment or CDATA section is open across block boundaries.
//!
//! Reasonable-document assumptions:
//! - Documents contain a normal amount of HTML (not 200k nested `<div>`s or
//!   unclosed comments spanning thousands of paragraphs), so a single lazy
//!   per-snapshot [`HtmlDocument`] plus prefix-max overlap slicing handles
//!   viewport queries (`html_in_range`) cleanly with zero source reads after
//!   warmup.
//! - Active HTML suppression (`<!-- ... -->`, `<![CDATA[ ... ]]>`, `<script>`,
//!   `<style>`, `<iframe>`, `<textarea>`, `<title>`) does not close inside
//!   Markdown code blocks, link definitions, or heading attribute blocks
//!   (`{#id}`).
//! - `<summary>` labels contain normal prose/inline HTML/Markdown rather than
//!   fenced code blocks, Markdown tables, or words split across a blank line by
//!   an HTML comment (multi-block `<summary>` labels join adjacent blocks with
//!   a single space).

use std::sync::Arc;

use super::HtmlBreakPlacement;
use super::HtmlContainer;
use super::HtmlDetailsBlock;
use super::HtmlDocument;
use super::HtmlScanner;
use super::ScanScope;
use super::analyze::finalize_html_block_elements;
use super::analyze::finalize_html_block_headings;
use super::analyze::finalize_text_block_elements;
use super::analyze::is_clean_lf_line;
use super::analyze::range_ends_text_line;
use super::analyze::standalone_html_line;
use super::analyze::standalone_text_line;
use super::analyze::visit_inline_html_region;
use super::details::build_details_blocks_in_bounds;
use super::lexer::LexMode;
use super::mapping::SourceMap;
use super::mapping::normalize_html_lines;
use super::mapping::normalize_text_lines;
use super::text::append_html_plain_text;
use super::text::append_inline_texts_for_targets;
use super::text::collapse_plain_text;
use super::text::extract_inline_texts;
use super::text::for_each_unsuppressed_subrange;
use crate::ast::HtmlLine;
use crate::ast::TextLine;
use crate::doc_tree::ContentFlags;
use crate::doc_tree::InlineList;
use crate::doc_tree::InlineNode;
use crate::doc_tree::InlineNodeKind;
use crate::doc_tree::SyntaxKind;
use crate::doc_tree::SyntaxNode;
use crate::doc_tree::green::ChildSlot;
use crate::doc_tree::green::GreenKind;
use crate::doc_tree::green::GreenNode;
use crate::source::TextSource;
use crate::source::is_grapheme_bounded;
use crate::span::TextRange;
use crate::sum_tree::SumTree;

/// Lazily cached document-wide HTML analysis with prefix-max end offsets on
/// nestable collections (`inline_styles`, `containers`, `details`) for fast
/// zero-read viewport slicing.
pub(crate) struct CachedHtml {
    pub(crate) doc: Arc<HtmlDocument>,
    pub(crate) details: Arc<[HtmlDetailsBlock]>,
    inline_styles_max_end: Vec<usize>,
    containers_max_end: Vec<usize>,
    details_max_end: Vec<usize>,
    standalone_container_line_starts: Vec<usize>,
    leading_container_bounds: Option<(usize, usize)>,
}

impl CachedHtml {
    pub(crate) fn empty() -> Self {
        Self {
            doc: Arc::new(HtmlDocument::default()),
            details: Arc::from([]),
            inline_styles_max_end: Vec::new(),
            containers_max_end: Vec::new(),
            details_max_end: Vec::new(),
            standalone_container_line_starts: Vec::new(),
            leading_container_bounds: None,
        }
    }

    pub(crate) fn new(
        doc: HtmlDocument,
        source: &dyn TextSource,
    ) -> Self {
        let details: Arc<[HtmlDetailsBlock]> = Arc::from(doc.details.as_slice());
        let inline_styles_max_end = build_prefix_max_end(doc.inline_styles.iter().map(|s| s.range));
        let containers_max_end = build_prefix_max_end(doc.containers.iter().map(|c| c.range));
        let details_max_end = build_prefix_max_end(details.iter().map(|d| d.range));
        let mut standalone_container_line_starts = Vec::new();
        for c in &doc.containers {
            if c.open_tag.end() >= c.close_tag.start() || c.tags_have_line_break {
                continue;
            }
            let open_line = c
                .open_standalone_line
                .filter(|&l| is_clean_lf_line(source, l))
                .and_then(|l| clean_lf_line_end(source, l.end()).map(|full| (l, full)));
            let close_line = c
                .close_standalone_line
                .filter(|&l| is_clean_lf_line(source, l))
                .and_then(|l| clean_lf_line_end(source, l.end()).map(|full| (l, full)));
            match (open_line, close_line) {
                (Some((ol, open_full_end)), Some((cl, _))) if open_full_end < cl.start() => {
                    standalone_container_line_starts.push(ol.start());
                    standalone_container_line_starts.push(cl.start());
                }
                (Some((ol, open_full_end)), None) if open_full_end < c.close_tag.start() => {
                    standalone_container_line_starts.push(ol.start());
                }
                (None, Some((cl, _)))
                    if trim_trailing_line_end(source, c.open_tag.end(), cl.start())
                        > c.open_tag.end() =>
                {
                    standalone_container_line_starts.push(cl.start());
                }
                _ => {}
            }
        }
        standalone_container_line_starts.sort_unstable();
        standalone_container_line_starts.dedup();
        let leading_container_bounds = compute_leading_container_bounds(&doc.containers, source);
        Self {
            doc: Arc::new(doc),
            details,
            inline_styles_max_end,
            containers_max_end,
            details_max_end,
            standalone_container_line_starts,
            leading_container_bounds,
        }
    }

    pub(crate) fn leading_container_bounds(&self) -> Option<(usize, usize)> {
        self.leading_container_bounds
    }

    pub(crate) fn standalone_container_line_starts_in(
        &self,
        range: TextRange,
    ) -> &[usize] {
        if range.is_empty() || self.standalone_container_line_starts.is_empty() {
            return &[];
        }
        let lo = self
            .standalone_container_line_starts
            .partition_point(|&start| start < range.start());
        let hi = self
            .standalone_container_line_starts
            .partition_point(|&start| start < range.end());
        &self.standalone_container_line_starts[lo..hi]
    }

    /// Returns every HTML element and interval overlapping `viewport` without
    /// reading from the document source.
    pub(crate) fn slice_overlapping(
        &self,
        viewport: TextRange,
    ) -> HtmlDocument {
        let mut out = HtmlDocument::default();
        if viewport.is_empty() {
            return out;
        }
        extend_disjoint(&self.doc.images, viewport, |x| x.range, &mut out.images);
        extend_nested(
            &self.details,
            &self.details_max_end,
            viewport,
            |x| x.range,
            &mut out.details,
        );
        extend_nested(
            &self.doc.inline_styles,
            &self.inline_styles_max_end,
            viewport,
            |x| x.range,
            &mut out.inline_styles,
        );
        extend_nested(
            &self.doc.containers,
            &self.containers_max_end,
            viewport,
            |x| x.range,
            &mut out.containers,
        );
        extend_disjoint(&self.doc.breaks, viewport, |x| x.range, &mut out.breaks);
        extend_disjoint(&self.doc.links, viewport, |x| x.range, &mut out.links);
        extend_disjoint(&self.doc.headings, viewport, |x| x.range, &mut out.headings);
        extend_disjoint(&self.doc.rules, viewport, |x| x.range, &mut out.rules);
        extend_disjoint(&self.doc.entities, viewport, |x| x.range, &mut out.entities);
        extend_disjoint(
            &self.doc.summary_text,
            viewport,
            |&r| r,
            &mut out.summary_text,
        );
        extend_disjoint(
            &self.doc.suppressed_images,
            viewport,
            |&r| r,
            &mut out.suppressed_images,
        );
        extend_disjoint(
            &self.doc.suppressed_spell,
            viewport,
            |&r| r,
            &mut out.suppressed_spell,
        );
        extend_disjoint(
            &self.doc.link_wraps,
            viewport,
            |(r, _)| *r,
            &mut out.link_wraps,
        );
        out
    }
}

fn compute_leading_container_bounds(
    containers: &[HtmlContainer],
    source: &dyn TextSource,
) -> Option<(usize, usize)> {
    let mut pos = 0usize;
    let mut has_leading = false;
    for c in containers {
        if let Some(open_line) = c.open_standalone_line
            && open_line.start() == pos
            && is_clean_lf_line(source, open_line)
            && let Some(full_end) = clean_lf_line_end(source, open_line.end())
            && full_end > pos
        {
            if !c.tags_have_line_break && c.open_tag.end() < c.close_tag.start() {
                let valid = if let Some(close_line) = c.close_standalone_line
                    && is_clean_lf_line(source, close_line)
                    && clean_lf_line_end(source, close_line.end()).is_some()
                {
                    full_end < close_line.start()
                } else {
                    full_end < c.close_tag.start() && is_grapheme_bounded(source, c.close_tag)
                };
                if valid {
                    pos = full_end;
                    has_leading = true;
                    continue;
                }
            }
            break;
        }
        if c.range.start() >= pos
            && (pos..c.range.start()).all(|i| matches!(source.byte_at(i), Some(b' ' | b'\t')))
        {
            if !c.tags_have_line_break
                && c.open_tag.end() < c.close_tag.start()
                && c.open_standalone_line.is_none()
                && let Some(close_line) = c.close_standalone_line
                && is_clean_lf_line(source, close_line)
                && clean_lf_line_end(source, close_line.end()).is_some()
                && trim_trailing_line_end(source, c.open_tag.end(), close_line.start())
                    > c.open_tag.end()
                && is_grapheme_bounded(source, c.open_tag)
            {
                has_leading = true;
            }
            continue;
        }
        break;
    }
    has_leading.then(|| (pos, line_content_end(source, pos)))
}

fn line_content_end(
    source: &dyn TextSource,
    start: usize,
) -> usize {
    let len = source.byte_len();
    let mut i = start.min(len);
    while i < len {
        if source.byte_at(i) == Some(b'\n') {
            return if i > start && source.byte_at(i - 1) == Some(b'\r') {
                i - 1
            } else {
                i
            };
        }
        i += 1;
    }
    len
}

fn build_prefix_max_end(ranges: impl ExactSizeIterator<Item = TextRange>) -> Vec<usize> {
    let mut out = Vec::with_capacity(ranges.len());
    let mut max_end = 0usize;
    for r in ranges {
        max_end = max_end.max(r.end());
        out.push(max_end);
    }
    out
}

fn extend_disjoint<T: Clone>(
    items: &[T],
    viewport: TextRange,
    range_of: impl Fn(&T) -> TextRange,
    out: &mut Vec<T>,
) {
    let lo = items.partition_point(|x| range_of(x).end() <= viewport.start());
    let hi = items[lo..].partition_point(|x| range_of(x).start() < viewport.end());
    out.extend_from_slice(&items[lo..lo + hi]);
}

fn extend_nested<T: Clone>(
    items: &[T],
    prefix_max_end: &[usize],
    viewport: TextRange,
    range_of: impl Fn(&T) -> TextRange,
    out: &mut Vec<T>,
) {
    let hi = items.partition_point(|x| range_of(x).start() < viewport.end());
    let lo = prefix_max_end[..hi].partition_point(|&m| m <= viewport.start());
    for item in &items[lo..hi] {
        if range_of(item).overlaps(viewport) {
            out.push(item.clone());
        }
    }
}

fn trim_trailing_line_end(
    source: &dyn TextSource,
    min_start: usize,
    end: usize,
) -> usize {
    if end > min_start && source.byte_at(end - 1) == Some(b'\n') {
        if end >= min_start + 2 && source.byte_at(end - 2) == Some(b'\r') {
            end - 2
        } else {
            end - 1
        }
    } else {
        end
    }
}

fn clean_lf_line_end(
    source: &dyn TextSource,
    line_end: usize,
) -> Option<usize> {
    match source.byte_at(line_end) {
        Some(b'\n') => Some(line_end + 1),
        Some(b'\r') if source.byte_at(line_end + 1) == Some(b'\n') => Some(line_end + 2),
        None => Some(line_end),
        _ => None,
    }
}

/// Builds a complete [`CachedHtml`] for `root`, skipping non-HTML subtrees in
/// `O(log N)` whenever no comment or CDATA section is open across blocks.
pub(crate) fn analyze_tree_html(root: &SyntaxNode) -> CachedHtml {
    CachedHtml::new(scan_tree_html(root), root.ctx().source.as_ref())
}

enum WalkItem {
    Container { node: SyntaxNode, next_idx: usize },
    ExitBlockQuote,
}

fn root_bounds(root: &SyntaxNode) -> Option<TextRange> {
    let count = root.child_count();
    if count == 0 {
        return None;
    }
    let first = root.child(0)?;
    let last = root.child(count - 1)?;
    Some(TextRange::new(first.range().start(), last.range().end()))
}

fn scan_tree_html(root: &SyntaxNode) -> HtmlDocument {
    let Some(bounds) = root_bounds(root) else {
        return HtmlDocument::default();
    };
    let source: &dyn TextSource = root.ctx().source.as_ref();

    let mut scanner = HtmlScanner::new(bounds);
    let mut quote_depth = 0usize;
    let mut html_spans_buf: Vec<(TextRange, usize)> = Vec::new();
    let mut stack: Vec<WalkItem> = vec![WalkItem::Container {
        node: root.clone(),
        next_idx: 0,
    }];

    while let Some(item) = stack.pop() {
        match item {
            WalkItem::ExitBlockQuote => {
                quote_depth = quote_depth.saturating_sub(1);
                scanner.set_quote_depth(quote_depth);
            }
            WalkItem::Container { node, next_idx } => {
                let Some(tree) = node.green().child_tree() else {
                    continue;
                };
                let total = tree.len();
                if next_idx >= total {
                    continue;
                }

                let mode = scanner.lex_mode();
                let container_base = node.base();
                let found = match mode {
                    LexMode::Normal | LexMode::RawText(_) => tree.find_first_with_prefix_from(
                        next_idx,
                        |_, summary| summary.flags.contains(ContentFlags::MAY_HAVE_HTML),
                        |_, slot| slot.node.flags.contains(ContentFlags::MAY_HAVE_HTML),
                    ),
                    // Closing `-->` or `]]>` contains no `<`, so while an
                    // inline comment or CDATA section is open across blocks,
                    // inspect text-bearing blocks and table rows until it
                    // closes.
                    LexMode::Comment | LexMode::Cdata => {
                        if matches!(node.green().kind, GreenKind::Table(_)) {
                            tree.find_first_with_prefix_from(next_idx, |_, _| true, |_, _| true)
                        } else {
                            let text_flags = ContentFlags::HTML_BLOCK
                                .union(ContentFlags::PARAGRAPH)
                                .union(ContentFlags::HEADING)
                                .union(ContentFlags::TABLE);
                            tree.find_first_with_prefix_from(
                                next_idx,
                                |_, summary| summary.flags.intersects(text_flags),
                                |_, slot| slot.node.flags.intersects(text_flags),
                            )
                        }
                    }
                };

                let Some((found_idx, prefix, slot)) = found else {
                    continue;
                };

                let child_base = container_base + prefix.byte_len + slot.lead_gap;
                let child = node.make_child(found_idx, child_base, Arc::clone(&slot.node));

                if found_idx + 1 < total {
                    stack.push(WalkItem::Container {
                        node,
                        next_idx: found_idx + 1,
                    });
                }

                match &child.green().kind {
                    GreenKind::BlockQuote { .. } => {
                        quote_depth += 1;
                        scanner.set_quote_depth(quote_depth);
                        stack.push(WalkItem::ExitBlockQuote);
                        stack.push(WalkItem::Container {
                            node: child,
                            next_idx: 0,
                        });
                    }
                    GreenKind::List { .. }
                    | GreenKind::ListItem(_)
                    | GreenKind::FootnoteDefinition(_)
                    | GreenKind::Table(_) => {
                        stack.push(WalkItem::Container {
                            node: child,
                            next_idx: 0,
                        });
                    }
                    GreenKind::TableRow { .. }
                    | GreenKind::HtmlBlock { .. }
                    | GreenKind::Paragraph { .. }
                    | GreenKind::Heading(_) => {
                        visit_leaf_node(source, &child, &mut scanner, &mut html_spans_buf);
                    }
                    GreenKind::Document { .. }
                    | GreenKind::Frontmatter(_)
                    | GreenKind::CodeBlock(_)
                    | GreenKind::LinkDefinition(_)
                    | GreenKind::ThematicBreak { .. } => {}
                }
            }
        }
    }

    let (mut doc, details_tags, comment_ranges) = scanner.finish(bounds.end());
    doc.details = build_details_blocks_in_bounds(
        source,
        root,
        &details_tags,
        &doc.suppressed_images,
        &comment_ranges,
        bounds,
    );
    doc
}

fn visit_leaf_node(
    source: &dyn TextSource,
    child: &SyntaxNode,
    scanner: &mut HtmlScanner,
    html_spans_buf: &mut Vec<(TextRange, usize)>,
) {
    match &child.green().kind {
        GreenKind::TableRow { .. } => {
            visit_table_row_node(source, child, scanner, html_spans_buf);
        }
        GreenKind::HtmlBlock { .. } => {
            visit_html_block_node(source, child, scanner);
        }
        GreenKind::Paragraph { .. } => {
            visit_paragraph_node(source, child, scanner, html_spans_buf);
        }
        GreenKind::Heading(_) => {
            visit_heading_node(source, child, scanner, html_spans_buf);
        }
        _ => {}
    }
}

fn visit_html_block_node(
    source: &dyn TextSource,
    node: &SyntaxNode,
    scanner: &mut HtmlScanner,
) {
    let Some(lines) = node.html_lines() else {
        return;
    };
    let images_before = scanner.doc.images.len();
    let styles_before = scanner.doc.inline_styles.len();
    let links_before = scanner.doc.links.len();
    let headings_before = scanner.doc.headings.len();
    let rules_before = scanner.doc.rules.len();
    let norm = normalize_html_lines(source, &lines);
    scanner.scan_html_block(source, &lines, &norm);
    scanner.clear_local_elements();
    finalize_html_block_headings(
        source,
        &lines,
        &norm,
        &scanner.doc.suppressed_images,
        &mut scanner.doc.headings[headings_before..],
    );
    for rule in &mut scanner.doc.rules[rules_before..] {
        rule.standalone_line = standalone_html_line(source, &lines, rule.range);
    }
    finalize_html_block_elements(
        source,
        &lines,
        &scanner.doc.images[images_before..],
        &mut scanner.doc.inline_styles[styles_before..],
        &mut scanner.doc.links[links_before..],
        &mut scanner.doc.headings[headings_before..],
    );
}

fn visit_heading_node(
    source: &dyn TextSource,
    node: &SyntaxNode,
    scanner: &mut HtmlScanner,
    html_spans_buf: &mut Vec<(TextRange, usize)>,
) {
    let Some(lines) = node.text_lines() else {
        return;
    };
    let styles_before = scanner.doc.inline_styles.len();
    let links_before = scanner.doc.links.len();
    let breaks_before = scanner.doc.breaks.len();
    if let Some(inlines) = node.inlines() {
        visit_text_node_inlines(
            source,
            &lines,
            &inlines,
            ScanScope::StateOnly,
            scanner,
            html_spans_buf,
        );
    }
    for br in &mut scanner.doc.breaks[breaks_before..] {
        if br.placement == HtmlBreakPlacement::Inline
            && range_ends_text_line(source, &lines, br.range)
        {
            br.placement = HtmlBreakPlacement::LineEnd;
        }
    }
    finalize_text_block_elements(
        source,
        &lines,
        &[],
        false,
        &mut scanner.doc.inline_styles[styles_before..],
        &mut scanner.doc.links[links_before..],
        &mut [],
    );
}

fn visit_paragraph_node(
    source: &dyn TextSource,
    node: &SyntaxNode,
    scanner: &mut HtmlScanner,
    html_spans_buf: &mut Vec<(TextRange, usize)>,
) {
    let Some(lines) = node.text_lines() else {
        return;
    };
    let Some(inlines) = node.inlines() else {
        return;
    };
    let images_before = scanner.doc.images.len();
    let styles_before = scanner.doc.inline_styles.len();
    let containers_before = scanner.doc.containers.len();
    let links_before = scanner.doc.links.len();
    let headings_before = scanner.doc.headings.len();
    let breaks_before = scanner.doc.breaks.len();
    visit_text_node_inlines(
        source,
        &lines,
        &inlines,
        ScanScope::InlineContent,
        scanner,
        html_spans_buf,
    );
    for container in &mut scanner.doc.containers[containers_before..] {
        if container.align_range.is_none()
            && let Some(start) = container.open_align_start
            && range_ends_text_line(source, &lines, container.close_tag)
            && start < container.range.end()
        {
            container.align_range = Some(TextRange::new(start, container.range.end()));
        }
    }
    for br in &mut scanner.doc.breaks[breaks_before..] {
        if br.placement == HtmlBreakPlacement::Inline {
            if let Some(line) = standalone_text_line(source, &lines, br.range) {
                br.placement = HtmlBreakPlacement::StandaloneLine(line);
            } else if range_ends_text_line(source, &lines, br.range) {
                br.placement = HtmlBreakPlacement::LineEnd;
            }
        }
    }
    if scanner.doc.headings.len() > headings_before {
        let new_headings = &mut scanner.doc.headings[headings_before..];
        let targets: Vec<TextRange> = new_headings
            .iter()
            .map(|h| TextRange::new(h.open_tag.end(), h.close_tag.start()))
            .collect();
        let texts = extract_inline_texts(
            source,
            &lines,
            &inlines,
            &scanner.doc.suppressed_images,
            &targets,
        );
        for (heading, text) in new_headings.iter_mut().zip(texts) {
            heading.text = text;
        }
    }
    let block_images = if scanner.doc.links.len() > links_before {
        collect_inline_list_paragraph_images(
            scanner,
            &scanner.doc.images[images_before..],
            &inlines,
        )
    } else {
        Vec::new()
    };
    finalize_text_block_elements(
        source,
        &lines,
        &block_images,
        true,
        &mut scanner.doc.inline_styles[styles_before..],
        &mut scanner.doc.links[links_before..],
        &mut scanner.doc.headings[headings_before..],
    );
}

fn collect_inline_list_paragraph_images(
    scanner: &HtmlScanner,
    html_images: &[super::HtmlImage],
    inlines: &InlineList,
) -> Vec<TextRange> {
    let mut ranges: Vec<TextRange> = html_images.iter().map(|img| img.range).collect();
    if !inlines.has_image_or_math() {
        return ranges;
    }
    let had_html = !ranges.is_empty();
    let mut added_md = false;
    let mut stack: Vec<InlineNode> = (0..inlines.len())
        .rev()
        .filter_map(|i| {
            let n = inlines.get(i)?;
            n.has_image_or_math().then_some(n)
        })
        .collect();
    while let Some(inl) = stack.pop() {
        let r = inl.range();
        match inl.kind() {
            InlineNodeKind::Image { .. } => {
                if !scanner.is_offset_image_suppressed(r.start()) {
                    ranges.push(r);
                    added_md = true;
                }
            }
            InlineNodeKind::InlineMath { latex } => {
                if !scanner.is_offset_image_suppressed(r.start())
                    && !latex.trim().is_empty()
                    && r.len() > 2
                {
                    ranges.push(r);
                    added_md = true;
                }
            }
            InlineNodeKind::DisplayMath { latex } => {
                if !scanner.is_offset_image_suppressed(r.start())
                    && !latex.trim().is_empty()
                    && r.len() > 4
                {
                    ranges.push(r);
                    added_md = true;
                }
            }
            InlineNodeKind::Emphasis { .. }
            | InlineNodeKind::Strong { .. }
            | InlineNodeKind::Strikethrough { .. }
            | InlineNodeKind::Superscript
            | InlineNodeKind::Subscript
            | InlineNodeKind::Insert
            | InlineNodeKind::Highlight
            | InlineNodeKind::Link { .. } => {
                for i in (0..inl.child_count()).rev() {
                    if let Some(child) = inl.child(i)
                        && child.has_image_or_math()
                    {
                        stack.push(child);
                    }
                }
            }
            _ => {}
        }
    }
    if had_html && added_md {
        ranges.sort_by_key(|r| r.start());
    }
    ranges
}

fn visit_text_node_inlines(
    source: &dyn TextSource,
    lines: &[TextLine],
    inlines: &InlineList,
    scope: ScanScope,
    scanner: &mut HtmlScanner,
    html_spans_buf: &mut Vec<(TextRange, usize)>,
) {
    html_spans_buf.clear();
    collect_inline_html_spans_list(inlines, 0, html_spans_buf);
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
        scope,
        scanner,
    );
}

fn visit_table_row_node(
    source: &dyn TextSource,
    row: &SyntaxNode,
    scanner: &mut HtmlScanner,
    html_spans_buf: &mut Vec<(TextRange, usize)>,
) {
    let Some(info) = row.table_row_info() else {
        return;
    };
    html_spans_buf.clear();
    for cell_idx in 0..info.cell_count {
        if let Some(inlines) = row.table_cell_inlines(cell_idx) {
            collect_inline_html_spans_list(&inlines, cell_idx, html_spans_buf);
        }
    }
    if !scanner.suppresses_images() && html_spans_buf.is_empty() {
        return;
    }
    let row_range = row.range();
    let row_raw = source.slice_range(row_range);
    visit_inline_html_region(
        row_raw.as_ref(),
        SourceMap::Direct(row_range.start()),
        row_range.start(),
        row_range.end(),
        html_spans_buf,
        ScanScope::StateOnly,
        scanner,
    );
}

/// Collects `InlineNodeKind::InlineHtml` spans tagged with `group` in source
/// order while skipping `InlineNodeKind::Image` subtrees so HTML inside image
/// alt text cannot open wrappers or emit elements.
fn collect_inline_html_spans_list(
    inlines: &InlineList,
    group: usize,
    out: &mut Vec<(TextRange, usize)>,
) {
    let mut stack: Vec<InlineNode> = inlines.iter().rev().collect();
    while let Some(inl) = stack.pop() {
        match inl.kind() {
            InlineNodeKind::InlineHtml => out.push((inl.range(), group)),
            InlineNodeKind::Image { .. } => {}
            InlineNodeKind::Emphasis { .. }
            | InlineNodeKind::Strong { .. }
            | InlineNodeKind::Strikethrough { .. }
            | InlineNodeKind::Insert
            | InlineNodeKind::Highlight
            | InlineNodeKind::Superscript
            | InlineNodeKind::Subscript
            | InlineNodeKind::Link { .. } => {
                for child in inl.children().rev() {
                    stack.push(child);
                }
            }
            InlineNodeKind::Text
            | InlineNodeKind::Escape { .. }
            | InlineNodeKind::Entity { .. }
            | InlineNodeKind::SoftBreak
            | InlineNodeKind::HardBreak { .. }
            | InlineNodeKind::CodeSpan { .. }
            | InlineNodeKind::InlineMath { .. }
            | InlineNodeKind::DisplayMath { .. }
            | InlineNodeKind::FootnoteReference { .. } => {}
        }
    }
}

pub(super) fn leaf_line_content_start_on_line_node(
    root: &SyntaxNode,
    line_start: usize,
    line_end: usize,
) -> Option<usize> {
    let mut base = root.base();
    let mut green: &GreenNode = root.green();
    loop {
        match &green.kind {
            GreenKind::Document { children } | GreenKind::BlockQuote { children, .. } => {
                let (child_base, child_green) =
                    find_child_overlapping_line(children, base, line_start, line_end)?;
                base = child_base;
                green = child_green;
            }
            GreenKind::List { items, .. } => {
                let (child_base, child_green) =
                    find_child_overlapping_line(items, base, line_start, line_end)?;
                base = child_base;
                green = child_green;
            }
            GreenKind::ListItem(item) => {
                let (child_base, child_green) =
                    find_child_overlapping_line(&item.children, base, line_start, line_end)?;
                base = child_base;
                green = child_green;
            }
            GreenKind::FootnoteDefinition(fn_def) => {
                let (child_base, child_green) =
                    find_child_overlapping_line(&fn_def.children, base, line_start, line_end)?;
                base = child_base;
                green = child_green;
            }
            GreenKind::HtmlBlock { lines, .. } => {
                let li = lines.partition_point(|l| l.range.end() + base <= line_start);
                let line = lines.get(li)?;
                let start = line.range.start() + base;
                return (start <= line_end).then_some(start);
            }
            GreenKind::Paragraph { lines, .. } => {
                let li = lines.partition_point(|l| l.range.end() + base <= line_start);
                let line = lines.get(li)?;
                let start = line.range.start() + base;
                return (start <= line_end).then_some(start);
            }
            GreenKind::Heading(h) => {
                let li = h
                    .lines
                    .partition_point(|l| l.range.end() + base <= line_start);
                let line = h.lines.get(li)?;
                let start = line.range.start() + base;
                return (start <= line_end).then_some(start);
            }
            GreenKind::CodeBlock(_)
            | GreenKind::LinkDefinition(_)
            | GreenKind::Table(_)
            | GreenKind::TableRow { .. }
            | GreenKind::Frontmatter(_)
            | GreenKind::ThematicBreak { .. } => return None,
        }
    }
}

pub(super) fn extract_summary_label_node(
    root: &SyntaxNode,
    source: &dyn TextSource,
    suppressed: &[TextRange],
    content_range: TextRange,
) -> String {
    if content_range.is_empty() {
        return "Details".into();
    }
    let mut stack: Vec<SyntaxNode> = root
        .children_overlapping(content_range)
        .into_iter()
        .rev()
        .collect();
    let mut joined = String::with_capacity(content_range.len());

    while let Some(node) = stack.pop() {
        let node_range = node.range();
        if node_range.end() <= content_range.start() || node_range.start() >= content_range.end() {
            continue;
        }
        match node.kind() {
            SyntaxKind::HtmlBlock => {
                // Separate adjacent blocks in a multi-block `<summary>` with a
                // single space (reasonable documents do not split one word
                // across a blank line with an HTML comment).
                if !joined.is_empty() {
                    joined.push(' ');
                }
                let block_overlap = TextRange::new(
                    node_range.start().max(content_range.start()),
                    node_range.end().min(content_range.end()),
                );
                if let Some(lines) = html_lines_for_summary(&node, block_overlap) {
                    let norm = normalize_html_lines(source, &lines);
                    let full_text = norm.as_str();
                    let full_map = norm.source_map();
                    for_each_unsuppressed_subrange(block_overlap, suppressed, |sub| {
                        let norm_range = full_map.src_to_norm_range(sub, full_text.len());
                        append_html_plain_text(&full_text[norm_range], &mut joined);
                    });
                }
            }
            SyntaxKind::Paragraph | SyntaxKind::Heading => {
                if !joined.is_empty() {
                    joined.push(' ');
                }
                if let Some(lines) = text_lines_for_summary(&node, content_range)
                    && let Some(inlines) = node.inlines()
                {
                    let mut cached_norm = None;
                    append_inline_texts_for_targets(
                        source,
                        &lines,
                        &inlines,
                        suppressed,
                        &[content_range],
                        &mut cached_norm,
                        std::slice::from_mut(&mut joined),
                    );
                }
            }
            SyntaxKind::BlockQuote
            | SyntaxKind::FootnoteDefinition
            | SyntaxKind::List
            | SyntaxKind::ListItem
            | SyntaxKind::Document => {
                for child in node.children_overlapping(content_range).into_iter().rev() {
                    stack.push(child);
                }
            }
            SyntaxKind::CodeBlock
            | SyntaxKind::Table
            | SyntaxKind::TableRow
            | SyntaxKind::Frontmatter
            | SyntaxKind::LinkDefinition
            | SyntaxKind::ThematicBreak => {}
        }
    }

    let clean = collapse_plain_text(&joined);
    if clean.is_empty() {
        "Details".into()
    } else {
        clean
    }
}

fn find_child_overlapping_line(
    tree: &SumTree<ChildSlot>,
    parent_base: usize,
    line_start: usize,
    line_end: usize,
) -> Option<(usize, &GreenNode)> {
    let rel_start = line_start.saturating_sub(parent_base);
    let (idx, prefix) = tree.partition_point(|s| s.byte_len <= rel_start);
    let slot = tree.get(idx)?;
    let child_base = parent_base + prefix.byte_len + slot.lead_gap;
    (child_base <= line_end).then_some((child_base, slot.node.as_ref()))
}

fn html_lines_for_summary(
    node: &SyntaxNode,
    range: TextRange,
) -> Option<Vec<HtmlLine>> {
    let GreenKind::HtmlBlock { lines, .. } = &node.green().kind else {
        return None;
    };
    let base = node.base();
    let first = lines.partition_point(|l| l.range.end() + base <= range.start());
    let count = lines[first..].partition_point(|l| l.range.start() + base < range.end());
    Some(
        lines[first..first + count]
            .iter()
            .map(|l| HtmlLine {
                range: l.range.offset_by(base),
                synthesized_spaces: l.synthesized_spaces,
            })
            .collect(),
    )
}

fn text_lines_for_summary(
    node: &SyntaxNode,
    range: TextRange,
) -> Option<Vec<TextLine>> {
    let lines = match &node.green().kind {
        GreenKind::Paragraph { lines, .. } => lines.as_ref(),
        GreenKind::Heading(h) => h.lines.as_ref(),
        _ => return None,
    };
    let base = node.base();
    let first = lines.partition_point(|l| l.range.end() + base <= range.start());
    let count = lines[first..].partition_point(|l| l.range.start() + base < range.end());
    Some(
        lines[first..first + count]
            .iter()
            .map(|l| TextLine {
                range: l.range.offset_by(base),
                synthesized_spaces: l.synthesized_spaces,
            })
            .collect(),
    )
}
