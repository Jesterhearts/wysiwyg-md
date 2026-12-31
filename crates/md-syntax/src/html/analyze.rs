use std::sync::Arc;

use super::HtmlDetailsBlock;
use super::HtmlImage;
use super::HtmlScanner;
use super::HtmlStyleAttrs;
use super::ScanScope;
use super::details::build_details_blocks_in_bounds;
use super::mapping::NormalizedHtml;
use super::mapping::SourceMap;
use super::mapping::normalize_code_lines;
use super::mapping::normalize_fenced_code_block;
use super::mapping::normalize_html_lines;
use super::mapping::normalize_text_lines;
use super::text::append_html_plain_text;
use super::text::collapse_plain_text;
use super::text::extract_inline_texts;
use super::text::for_each_unsuppressed_subrange;
use crate::ast::Block;
use crate::ast::BlockKind;
use crate::ast::CodeBlockKind;
use crate::ast::HeadingLevel;
use crate::ast::HtmlLine;
use crate::ast::Inline;
use crate::ast::InlineKind;
use crate::ast::ListItem;
use crate::ast::TextLine;
use crate::source::TextSource;
use crate::span::TextRange;

/// Inline HTML formatting style matched from an opening and closing tag pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HtmlInlineKind {
    /// `<b>` or `<strong>`
    Bold,
    /// `<i>` or `<em>`
    Italic,
    /// `<s>`, `<del>`, or `<strike>`
    Strikethrough,
    /// `<u>` or `<ins>`
    Underline,
    /// `<mark>`
    Highlight,
    /// `<code>` or `<kbd>`
    Code,
    /// `<sup>`
    Superscript,
    /// `<sub>`
    Subscript,
    /// `<span>` or `<font>`
    Span,
    /// `<small>`
    Small,
}

/// Matched inline HTML formatting element with exact opening and closing tag
/// byte ranges and optional color/alignment style attributes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HtmlInlineStyle {
    pub kind: HtmlInlineKind,
    pub range: TextRange,
    pub open_tag: TextRange,
    pub close_tag: TextRange,
    pub style: HtmlStyleAttrs,
    /// True when the element's inner span (`open_tag.end()..close_tag.start()`)
    /// spans a line break (`\n` or `\r`).
    pub inner_has_line_break: bool,
    /// True when either `open_tag` or `close_tag` spans a line break.
    pub tags_have_line_break: bool,
    /// True when the element's inner span contains a rendered HTML `<img>`,
    /// Markdown image, or non-empty Markdown math span (outside headings and
    /// tables).
    pub inner_has_image_or_math: bool,
}

/// Common HTML block container tag recognized by [`analyze_html`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum HtmlContainerKind {
    Paragraph = 0,
    Div = 1,
    Center = 2,
    Section = 3,
    Article = 4,
    Header = 5,
    Footer = 6,
    Main = 7,
    Aside = 8,
    Figure = 9,
    Figcaption = 10,
}

impl HtmlContainerKind {
    pub(super) const COUNT: usize = 11;

    pub(super) fn index(self) -> usize {
        usize::from(self as u8)
    }

    pub(super) fn from_lowercase_name(name: &[u8]) -> Option<Self> {
        match name {
            b"p" => Some(Self::Paragraph),
            b"div" => Some(Self::Div),
            b"center" => Some(Self::Center),
            b"section" => Some(Self::Section),
            b"article" => Some(Self::Article),
            b"header" => Some(Self::Header),
            b"footer" => Some(Self::Footer),
            b"main" => Some(Self::Main),
            b"aside" => Some(Self::Aside),
            b"figure" => Some(Self::Figure),
            b"figcaption" => Some(Self::Figcaption),
            _ => None,
        }
    }
}

/// Matched HTML block container element (`<p>`, `<div>`, `<center>`,
/// `<section>`, `<article>`, `<header>`, `<footer>`, `<main>`, `<aside>`,
/// `<figure>`, `<figcaption>`) with exact opening and closing tag byte ranges,
/// optional standalone line ranges, and presentation attributes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HtmlContainer {
    pub kind: HtmlContainerKind,
    pub range: TextRange,
    pub open_tag: TextRange,
    pub close_tag: TextRange,
    /// Full physical line content range within the analyzed block bounds
    /// (excluding trailing line ending) when the opening tag is the sole
    /// non-whitespace content on a single HTML block line with only horizontal
    /// whitespace or parser-verified blockquote prefixes.
    pub open_standalone_line: Option<TextRange>,
    /// Full physical line content range within the analyzed block bounds
    /// (excluding trailing line ending) when the closing tag is the sole
    /// non-whitespace content on a single HTML block line with only horizontal
    /// whitespace or parser-verified blockquote prefixes.
    pub close_standalone_line: Option<TextRange>,
    pub style: HtmlStyleAttrs,
}

/// HTML `<br>` line-break void tag with exact source byte range and optional
/// standalone HTML block line range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HtmlBreak {
    pub range: TextRange,
    /// Full container-stripped `HtmlBlock` line range when this `<br>` is the
    /// sole non-whitespace content on a single HTML block line.
    pub standalone_line: Option<TextRange>,
}

/// Matched HTML `<a href="...">...</a>` anchor with exact opening and closing
/// tag byte ranges and optional presentation attributes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HtmlLink {
    pub range: TextRange,
    pub open_tag: TextRange,
    pub close_tag: TextRange,
    pub href: Arc<str>,
    pub style: HtmlStyleAttrs,
    /// True when `range` spans a line break (`\n` or `\r`).
    pub is_multiline: bool,
    /// True when either `open_tag` or `close_tag` spans a line break.
    pub tags_have_line_break: bool,
    /// True when at least one of `open_tag` or `close_tag` is standalone on a
    /// clean LF content line and the inner content consists exclusively of
    /// rendered images/math and ASCII whitespace (with at least one image or
    /// math element).
    pub is_standalone_image_wrapper: bool,
}

/// Matched HTML `<h1>...</h1>` through `<h6>...</h6>` heading with exact
/// opening and closing tag byte ranges, optional `id` attribute, presentation
/// attributes, extracted plain text, and optional standalone HTML block line
/// range.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HtmlHeading {
    pub level: HeadingLevel,
    pub range: TextRange,
    pub open_tag: TextRange,
    pub close_tag: TextRange,
    pub id: Option<String>,
    pub style: HtmlStyleAttrs,
    /// Whitespace-normalized plain heading text (HTML tags stripped and
    /// entities decoded; Markdown delimiters are preserved literally for
    /// `HtmlBlock` headings and interpreted for inline paragraph headings).
    pub text: String,
    /// Full container-stripped `HtmlBlock` line range when this heading is the
    /// sole non-whitespace content on a single HTML block line.
    pub standalone_line: Option<TextRange>,
    /// True when `range` spans a line break (`\n` or `\r`).
    pub is_multiline: bool,
    /// True when either `open_tag` or `close_tag` spans a line break.
    pub tags_have_line_break: bool,
}

/// HTML `<hr>` horizontal rule void tag with exact source byte range and
/// optional standalone HTML block line range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HtmlRule {
    pub range: TextRange,
    /// Full container-stripped `HtmlBlock` line range when this `<hr>` is the
    /// sole non-whitespace content on a single HTML block line.
    pub standalone_line: Option<TextRange>,
}

/// Decoded HTML character reference inside unsuppressed `HtmlBlock` text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HtmlEntity {
    pub range: TextRange,
    pub decoded: String,
}

/// Document-level HTML analysis produced by [`analyze_html`].
///
/// Gives Markdown renderers and editors all HTML-derived images, `<details>`
/// blocks, inline formatting spans, matched links, headings, horizontal rules,
/// HTML block character entities, spellcheckable `<summary>` text, image/spell
/// suppression intervals, and `<a href="...">` link intervals without driving
/// HTML lexing manually.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HtmlDocument {
    /// `<img ...>` tags discovered in HTML blocks and inline HTML outside
    /// headings and tables, in source order.
    pub images: Vec<HtmlImage>,
    /// Matched collapsible `<details>` blocks, ordered outer-before-inner.
    pub details: Vec<HtmlDetailsBlock>,
    /// Matched inline HTML formatting elements (`<b>`, `<strong>`, `<i>`,
    /// `<em>`, `<s>`, `<del>`, `<strike>`, `<u>`, `<ins>`, `<mark>`, `<code>`,
    /// `<kbd>`, `<sup>`, `<sub>`, `<span>`, `<font>`, `<small>`), ordered
    /// outer-before-inner in source order.
    pub inline_styles: Vec<HtmlInlineStyle>,
    /// Matched HTML block containers (`<p>`, `<div>`, `<center>`, `<section>`,
    /// `<article>`, `<header>`, `<footer>`, `<main>`, `<aside>`, `<figure>`,
    /// `<figcaption>`) outside Markdown headings and tables, ordered
    /// outer-before-inner in source order.
    pub containers: Vec<HtmlContainer>,
    /// HTML `<br>` line-break void tags outside suppressed HTML regions, in
    /// source order.
    pub breaks: Vec<HtmlBreak>,
    /// Matched single-block/single-cell `<a href="...">...</a>` anchors, in
    /// source order.
    pub links: Vec<HtmlLink>,
    /// Matched `<h1>...</h1>` through `<h6>...</h6>` headings outside Markdown
    /// headings and tables, in source order.
    pub headings: Vec<HtmlHeading>,
    /// `<hr>` horizontal rule void tags outside Markdown headings and tables,
    /// in source order.
    pub rules: Vec<HtmlRule>,
    /// Semicolon-terminated HTML character references inside unsuppressed
    /// `HtmlBlock` text (outside tags, attributes, comments, CDATA, and
    /// raw-text elements), in source order.
    pub entities: Vec<HtmlEntity>,
    /// Spellcheckable `<summary>` text ranges inside HTML blocks and inline
    /// HTML remainders outside headings and tables, in source order.
    pub summary_text: Vec<TextRange>,
    /// Sorted, non-overlapping source intervals where HTML comments, CDATA
    /// sections, or raw-text elements suppress Markdown images and math.
    pub suppressed_images: Vec<TextRange>,
    /// Sorted, non-overlapping source intervals where HTML comments, CDATA
    /// sections, raw-text elements, or `<code>`/`<kbd>`/`<pre>` wrappers
    /// suppress spellchecking.
    pub suppressed_spell: Vec<TextRange>,
    /// Sorted, non-overlapping source intervals wrapped by an enclosing
    /// `<a href="...">` tag, sharing the anchor's `Arc<str>` URL target.
    pub link_wraps: Vec<(TextRange, Arc<str>)>,
    /// True when HTML state (`<!--`, CDATA, raw-text elements, `<code>`,
    /// `<kbd>`, `<pre>`, `<a href=...>`, `<details>`, or `<summary>`) stays
    /// open across any top-level block boundary (including top-level list item
    /// boundaries) or remains open at the end of the analyzed blocks.
    pub has_cross_block_html: bool,
    /// True when a matched HTML block container (`<p>`, `<div>`, `<center>`,
    /// etc.) spans multiple top-level blocks. Kept separate from
    /// [`Self::has_cross_block_html`] so callers that do not render containers
    /// do not fall back to full-document mode on cross-block containers.
    pub has_cross_block_container: bool,
    /// True when any container tag (`<p>`, `<div>`, `<center>`, etc.) remained
    /// unclosed at the end of the analyzed blocks or had an unmatched closing
    /// tag, allowing incremental callers to detect newly paired cross-block
    /// containers without forcing full-document mode on unmatched tags.
    pub has_unmatched_container_tag: bool,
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

    let mut scanner = HtmlScanner::new(bounds);
    let mut quote_depth = 0usize;
    let mut heading_depth = 0usize;
    let mut table_depth = 0usize;
    let mut has_cross_block_html = false;
    let mut html_spans_buf: Vec<(TextRange, usize)> = Vec::new();

    let mut stack: Vec<Action<'_>> = Vec::with_capacity(blocks.len() * 2);
    for block in blocks.iter().rev() {
        stack.push(Action::ExitTopBlock);
        stack.push(Action::Enter(block, 0));
    }

    while let Some(action) = stack.pop() {
        match action {
            Action::ExitTopBlock => {
                scanner.break_delimiter_run();
                scanner.advance_top_block();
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
                            let images_before = scanner.doc.images.len();
                            let styles_before = scanner.doc.inline_styles.len();
                            let links_before = scanner.doc.links.len();
                            let headings_before = scanner.doc.headings.len();
                            let rules_before = scanner.doc.rules.len();
                            let norm = normalize_html_lines(source, lines);
                            scanner.scan_html_block(source, lines, &norm);
                            scanner.clear_local_elements();
                            finalize_html_block_headings(
                                source,
                                lines,
                                &norm,
                                &scanner.doc.suppressed_images,
                                &mut scanner.doc.headings[headings_before..],
                            );
                            for rule in &mut scanner.doc.rules[rules_before..] {
                                rule.standalone_line =
                                    standalone_html_line(source, lines, rule.range);
                            }
                            finalize_html_block_elements(
                                source,
                                lines,
                                &scanner.doc.images[images_before..],
                                &mut scanner.doc.inline_styles[styles_before..],
                                &mut scanner.doc.links[links_before..],
                                &mut scanner.doc.headings[headings_before..],
                            );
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
                        let styles_before = scanner.doc.inline_styles.len();
                        let links_before = scanner.doc.links.len();
                        visit_text_block(
                            source,
                            lines,
                            inlines,
                            ScanScope::StateOnly,
                            &mut scanner,
                            &mut html_spans_buf,
                        );
                        finalize_text_block_elements(
                            source,
                            lines,
                            &[],
                            false,
                            &mut scanner.doc.inline_styles[styles_before..],
                            &mut scanner.doc.links[links_before..],
                            &mut [],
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
                        let scope = if heading_depth == 0 && table_depth == 0 {
                            ScanScope::InlineContent
                        } else {
                            ScanScope::StateOnly
                        };
                        let images_before = scanner.doc.images.len();
                        let styles_before = scanner.doc.inline_styles.len();
                        let links_before = scanner.doc.links.len();
                        let headings_before = scanner.doc.headings.len();
                        let breaks_before = scanner.doc.breaks.len();
                        visit_text_block(
                            source,
                            lines,
                            inlines,
                            scope,
                            &mut scanner,
                            &mut html_spans_buf,
                        );
                        if scope.collects_content() {
                            for br in &mut scanner.doc.breaks[breaks_before..] {
                                if br.standalone_line.is_none() {
                                    br.standalone_line =
                                        standalone_text_line(source, lines, br.range);
                                }
                            }
                        }
                        if scope.collects_content() && scanner.doc.headings.len() > headings_before
                        {
                            let new_headings = &mut scanner.doc.headings[headings_before..];
                            let targets: Vec<TextRange> = new_headings
                                .iter()
                                .map(|h| TextRange::new(h.open_tag.end(), h.close_tag.start()))
                                .collect();
                            let texts = extract_inline_texts(
                                source,
                                lines,
                                inlines,
                                &scanner.doc.suppressed_images,
                                &targets,
                            );
                            for (heading, text) in new_headings.iter_mut().zip(texts) {
                                heading.text = text;
                            }
                        }
                        let need_images = scope.collects_content()
                            && (scanner.doc.inline_styles.len() > styles_before
                                || scanner.doc.links.len() > links_before);
                        let block_images = if need_images {
                            collect_ast_paragraph_images(
                                &scanner,
                                &scanner.doc.images[images_before..],
                                inlines,
                            )
                        } else {
                            Vec::new()
                        };
                        finalize_text_block_elements(
                            source,
                            lines,
                            &block_images,
                            scope.collects_content(),
                            &mut scanner.doc.inline_styles[styles_before..],
                            &mut scanner.doc.links[links_before..],
                            &mut scanner.doc.headings[headings_before..],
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
    scope: ScanScope,
    scanner: &mut HtmlScanner,
    html_spans_buf: &mut Vec<(TextRange, usize)>,
) {
    html_spans_buf.clear();
    collect_inline_html_spans(inlines, 0, html_spans_buf);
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

fn visit_table_row(
    source: &dyn TextSource,
    row: &crate::ast::TableRow,
    scanner: &mut HtmlScanner,
    html_spans_buf: &mut Vec<(TextRange, usize)>,
) {
    html_spans_buf.clear();
    for (cell_idx, cell) in row.cells.iter().enumerate() {
        collect_inline_html_spans(&cell.inlines, cell_idx, html_spans_buf);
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
        ScanScope::StateOnly,
        scanner,
    );
}

/// Shared two-mode scan over a single normalized paragraph, heading, or table
/// row buffer:
/// - While suppressed, advances across `full_text` directly so closing
///   delimiters across inline boundaries (`[^ref]]>`, `<https://...-->`,
///   `![[x](-->)](a)`) work automatically.
/// - While not suppressed, scans only `InlineHtml` nodes outside `Image` alt
///   text, clearing local inline/link/heading stacks whenever moving across
///   table cell groups or finishing the region.
#[allow(clippy::too_many_arguments)]
pub(super) fn visit_inline_html_region(
    full_text: &str,
    full_map: SourceMap<'_>,
    region_start: usize,
    region_end: usize,
    html_spans: &[(TextRange, usize)],
    scope: ScanScope,
    scanner: &mut HtmlScanner,
) {
    let mut norm_cursor = 0usize;
    let mut src_cursor = region_start;
    let mut span_idx = 0usize;
    let mut active_group: Option<usize> = None;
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
            while span_idx < html_spans.len() && html_spans[span_idx].0.end() <= src_cursor {
                span_idx += 1;
            }
            let Some(&(span, group)) = html_spans.get(span_idx) else {
                break;
            };
            span_idx += 1;
            if active_group.is_some_and(|prev| prev != group) {
                scanner.clear_local_elements();
            }
            active_group = Some(group);
            let span_norm = full_map.src_to_norm_range(span, full_text.len());
            let clamped_start = span_norm.start.max(norm_cursor);
            let clamped_end = span_norm.end.min(full_text.len());
            if clamped_start >= clamped_end {
                src_cursor = span.end();
                continue;
            }
            let slice = &full_text[clamped_start..clamped_end];
            scanner.scan_with_map(slice, full_map.shift(clamped_start), scope, None);
            norm_cursor = clamped_end;
            src_cursor = span.end();
        }
    }
    scanner.clear_local_elements();
    scanner.break_delimiter_run();
}

/// Collects `InlineKind::InlineHtml` spans tagged with `group` in source order
/// while skipping `InlineKind::Image` subtrees so HTML inside image alt text
/// cannot open wrappers or emit elements.
fn collect_inline_html_spans(
    inlines: &[Inline],
    group: usize,
    out: &mut Vec<(TextRange, usize)>,
) {
    let mut stack: Vec<&Inline> = inlines.iter().rev().collect();
    while let Some(inl) = stack.pop() {
        match &inl.kind {
            InlineKind::InlineHtml => out.push((inl.range, group)),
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

pub(super) fn finalize_html_block_headings(
    source: &dyn TextSource,
    lines: &[HtmlLine],
    norm: &NormalizedHtml<'_>,
    suppressed: &[TextRange],
    headings: &mut [HtmlHeading],
) {
    let full_text = norm.as_str();
    let full_map = norm.source_map();
    for heading in headings {
        heading.standalone_line = standalone_html_line(source, lines, heading.range);
        let inner = TextRange::new(heading.open_tag.end(), heading.close_tag.start());
        if inner.is_empty() {
            continue;
        }
        let mut raw = String::with_capacity(inner.len());
        for_each_unsuppressed_subrange(inner, suppressed, |sub| {
            let norm_range = full_map.src_to_norm_range(sub, full_text.len());
            append_html_plain_text(&full_text[norm_range], &mut raw);
        });
        heading.text = collapse_plain_text(&raw);
    }
}

pub(super) fn standalone_container_line(
    source: &dyn TextSource,
    lines: &[HtmlLine],
    range: TextRange,
    quote_depth: usize,
    bounds: TextRange,
) -> Option<TextRange> {
    let line = standalone_html_line(source, lines, range)?;
    let min_start = bounds.start().min(source.byte_len());
    let max_end = bounds.end().min(source.byte_len());
    if line.start() < min_start || line.end() > max_end {
        return None;
    }
    let mut i = line.start();
    let mut quotes = 0usize;
    let start = loop {
        if i == min_start {
            break min_start;
        }
        i -= 1;
        match source.byte_at(i) {
            Some(b'\n' | b'\r') => break i + 1,
            Some(b' ' | b'\t') => {}
            Some(b'>') if quotes < quote_depth => quotes += 1,
            _ => return None,
        }
    };
    (start < line.end()).then_some(TextRange::new(start, line.end()))
}

pub(super) fn standalone_html_line(
    source: &dyn TextSource,
    lines: &[HtmlLine],
    range: TextRange,
) -> Option<TextRange> {
    let idx = lines.partition_point(|line| line.range.end() <= range.start());
    let line = lines.get(idx)?.range;
    standalone_line_in(source, line, range)
}

pub(super) fn standalone_text_line(
    source: &dyn TextSource,
    lines: &[TextLine],
    range: TextRange,
) -> Option<TextRange> {
    let idx = lines.partition_point(|line| line.range.end() <= range.start());
    let line = lines.get(idx)?.range;
    standalone_line_in(source, line, range)
}

fn standalone_line_in(
    source: &dyn TextSource,
    line: TextRange,
    range: TextRange,
) -> Option<TextRange> {
    if line.start() > range.start() || range.end() > line.end() {
        return None;
    }
    // Scan outward from `range` so sibling elements on the same line reject in
    // O(1) without slicing the whole line. At most one element per line can
    // pass both whitespace checks.
    for i in range.end()..line.end() {
        if !matches!(source.byte_at(i), Some(b' ' | b'\t' | b'\x0C')) {
            return None;
        }
    }
    for i in (line.start()..range.start()).rev() {
        if !matches!(source.byte_at(i), Some(b' ' | b'\t' | b'\x0C')) {
            return None;
        }
    }
    if source.slice_range(range).contains(['\n', '\r']) {
        return None;
    }
    Some(line)
}

pub(super) fn finalize_html_block_elements(
    source: &dyn TextSource,
    lines: &[HtmlLine],
    html_images: &[HtmlImage],
    styles: &mut [HtmlInlineStyle],
    links: &mut [HtmlLink],
    headings: &mut [HtmlHeading],
) {
    if styles.is_empty() && links.is_empty() && headings.is_empty() {
        return;
    }
    let image_ranges: Vec<TextRange> = html_images.iter().map(|img| img.range).collect();
    let line_at = |i: usize| lines[i].range;
    finalize_elements_in_lines(
        source,
        lines.len(),
        line_at,
        &image_ranges,
        true,
        styles,
        links,
        headings,
    );
}

pub(super) fn finalize_text_block_elements(
    source: &dyn TextSource,
    lines: &[TextLine],
    block_images: &[TextRange],
    collect_images: bool,
    styles: &mut [HtmlInlineStyle],
    links: &mut [HtmlLink],
    headings: &mut [HtmlHeading],
) {
    if styles.is_empty() && links.is_empty() && headings.is_empty() {
        return;
    }
    let line_at = |i: usize| lines[i].range;
    finalize_elements_in_lines(
        source,
        lines.len(),
        line_at,
        block_images,
        collect_images,
        styles,
        links,
        headings,
    );
}

#[allow(clippy::too_many_arguments)]
fn finalize_elements_in_lines(
    source: &dyn TextSource,
    line_count: usize,
    line_at: impl Fn(usize) -> TextRange,
    block_images: &[TextRange],
    collect_images: bool,
    styles: &mut [HtmlInlineStyle],
    links: &mut [HtmlLink],
    headings: &mut [HtmlHeading],
) {
    for style in styles {
        let inner = TextRange::new(style.open_tag.end(), style.close_tag.start());
        style.inner_has_line_break = range_has_line_break_in_lines(line_count, &line_at, inner);
        style.tags_have_line_break =
            range_has_line_break_in_lines(line_count, &line_at, style.open_tag)
                || range_has_line_break_in_lines(line_count, &line_at, style.close_tag);
        style.inner_has_image_or_math = collect_images && any_range_overlaps(block_images, inner);
    }
    for heading in headings {
        heading.is_multiline = range_has_line_break_in_lines(line_count, &line_at, heading.range);
        heading.tags_have_line_break =
            range_has_line_break_in_lines(line_count, &line_at, heading.open_tag)
                || range_has_line_break_in_lines(line_count, &line_at, heading.close_tag);
    }
    for link in links {
        link.is_multiline = range_has_line_break_in_lines(line_count, &line_at, link.range);
        link.tags_have_line_break =
            range_has_line_break_in_lines(line_count, &line_at, link.open_tag)
                || range_has_line_break_in_lines(line_count, &line_at, link.close_tag);
        link.is_standalone_image_wrapper = collect_images
            && check_standalone_image_wrapper(source, line_count, &line_at, block_images, link);
    }
}

fn collect_ast_paragraph_images(
    scanner: &HtmlScanner,
    html_images: &[HtmlImage],
    inlines: &[Inline],
) -> Vec<TextRange> {
    let mut ranges: Vec<TextRange> = html_images.iter().map(|img| img.range).collect();
    let had_html = !ranges.is_empty();
    let mut stack: Vec<&Inline> = inlines.iter().rev().collect();
    let mut added_md = false;
    while let Some(inl) = stack.pop() {
        let r = inl.range;
        match &inl.kind {
            InlineKind::Image { .. } => {
                if !scanner.is_offset_image_suppressed(r.start()) {
                    ranges.push(r);
                    added_md = true;
                }
            }
            InlineKind::InlineMath { latex } => {
                if !scanner.is_offset_image_suppressed(r.start())
                    && !latex.trim().is_empty()
                    && r.len() > 2
                {
                    ranges.push(r);
                    added_md = true;
                }
            }
            InlineKind::DisplayMath { latex } => {
                if !scanner.is_offset_image_suppressed(r.start())
                    && !latex.trim().is_empty()
                    && r.len() > 4
                {
                    ranges.push(r);
                    added_md = true;
                }
            }
            InlineKind::Emphasis { children, .. }
            | InlineKind::Strong { children, .. }
            | InlineKind::Strikethrough { children, .. }
            | InlineKind::Superscript { children }
            | InlineKind::Subscript { children }
            | InlineKind::Insert { children }
            | InlineKind::Highlight { children }
            | InlineKind::Link { children, .. } => {
                for child in children.iter().rev() {
                    stack.push(child);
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

fn find_first_line_ending_after(
    line_count: usize,
    line_at: &impl Fn(usize) -> TextRange,
    offset: usize,
) -> usize {
    let mut lo = 0usize;
    let mut hi = line_count;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if line_at(mid).end() <= offset {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

fn find_first_line_ending_at_or_after(
    line_count: usize,
    line_at: &impl Fn(usize) -> TextRange,
    offset: usize,
) -> usize {
    let mut lo = 0usize;
    let mut hi = line_count;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if line_at(mid).end() < offset {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

fn range_has_line_break_in_lines(
    line_count: usize,
    line_at: &impl Fn(usize) -> TextRange,
    range: TextRange,
) -> bool {
    if range.is_empty() {
        return false;
    }
    let idx = find_first_line_ending_after(line_count, line_at, range.start());
    if idx >= line_count {
        return true;
    }
    let line = line_at(idx);
    !(line.start() <= range.start() && range.end() <= line.end())
}

fn any_range_overlaps(
    ranges: &[TextRange],
    target: TextRange,
) -> bool {
    if target.is_empty() || ranges.is_empty() {
        return false;
    }
    let idx = ranges.partition_point(|r| r.end() <= target.start());
    ranges.get(idx).is_some_and(|r| r.start() < target.end())
}

fn is_standalone_tag_in_lines(
    source: &dyn TextSource,
    line_count: usize,
    line_at: &impl Fn(usize) -> TextRange,
    tag: TextRange,
) -> bool {
    let first = find_first_line_ending_after(line_count, line_at, tag.start());
    if first >= line_count {
        return false;
    }
    let start_line = line_at(first);
    if tag.start() < start_line.start() {
        return false;
    }
    let last = if tag.end() <= start_line.end() {
        first
    } else {
        find_first_line_ending_at_or_after(line_count, line_at, tag.end())
    };
    if last >= line_count {
        return false;
    }
    let end_line = line_at(last);
    if tag.end() < end_line.start() || tag.end() > end_line.end() {
        return false;
    }
    if !is_ascii_ws_rev(source, start_line.start(), tag.start())
        || !is_ascii_ws(source, tag.end(), end_line.end())
    {
        return false;
    }
    is_clean_lf_line(source, start_line) && (last == first || is_clean_lf_line(source, end_line))
}

fn check_standalone_image_wrapper(
    source: &dyn TextSource,
    line_count: usize,
    line_at: &impl Fn(usize) -> TextRange,
    images: &[TextRange],
    link: &HtmlLink,
) -> bool {
    let inner = TextRange::new(link.open_tag.end(), link.close_tag.start());
    if !any_range_overlaps(images, inner) {
        return false;
    }
    if !is_standalone_tag_in_lines(source, line_count, line_at, link.open_tag)
        && !is_standalone_tag_in_lines(source, line_count, line_at, link.close_tag)
    {
        return false;
    }
    let first_line = find_first_line_ending_after(line_count, line_at, inner.start());
    let mut img_idx = images.partition_point(|img| img.end() <= inner.start());
    let mut saw_image = false;
    for line_idx in first_line..line_count {
        let line = line_at(line_idx);
        if line.start() >= inner.end() {
            break;
        }
        let seg_start = line.start().max(inner.start());
        let seg_end = line.end().min(inner.end());
        if seg_start >= seg_end {
            continue;
        }
        while images
            .get(img_idx)
            .is_some_and(|img| img.end() <= seg_start)
        {
            img_idx += 1;
        }
        let mut pos = seg_start;
        while let Some(&img) = images.get(img_idx) {
            if img.start() >= seg_end {
                break;
            }
            saw_image = true;
            if img.start() > pos && !is_ascii_ws(source, pos, img.start()) {
                return false;
            }
            pos = pos.max(img.end().min(seg_end));
            if img.end() <= seg_end {
                img_idx += 1;
            } else {
                break;
            }
        }
        if pos < seg_end && !is_ascii_ws(source, pos, seg_end) {
            return false;
        }
    }
    saw_image
}

fn is_ascii_ws(
    source: &dyn TextSource,
    start: usize,
    end: usize,
) -> bool {
    (start..end).all(|i| source.byte_at(i).is_some_and(|b| b.is_ascii_whitespace()))
}

fn is_ascii_ws_rev(
    source: &dyn TextSource,
    start: usize,
    end: usize,
) -> bool {
    (start..end)
        .rev()
        .all(|i| source.byte_at(i).is_some_and(|b| b.is_ascii_whitespace()))
}

fn is_clean_lf_line(
    source: &dyn TextSource,
    line: TextRange,
) -> bool {
    let mut i = line.start().min(source.byte_len());
    while i > 0 {
        i -= 1;
        match source.byte_at(i) {
            Some(b'\n') => break,
            Some(b'\r') => return false,
            _ => {}
        }
    }
    let len = source.byte_len();
    let mut j = line.end().min(len);
    while j < len {
        match source.byte_at(j) {
            Some(b'\n') => return true,
            Some(b'\r') => return source.byte_at(j + 1) == Some(b'\n'),
            _ => j += 1,
        }
    }
    true
}
