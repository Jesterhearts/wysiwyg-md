//! Limited HTML analyzer for Markdown editors and renderers.
//!
//! CommonMark leaves HTML blocks and inline HTML as raw text spans. This module
//! extracts the subset of HTML structure needed for rich Markdown rendering and
//! editing via [`crate::DocumentTree::html_document`],
//! [`crate::DocumentTree::details_blocks`], and
//! [`crate::DocumentTree::html_in_range`]:
//! - `<img ...>` tags (source URL, alt text, pixel/percent dimensions,
//!   alignment, and any enclosing `<a href="...">` destination).
//! - `<details>` / `<summary>` collapsible regions and spellcheckable
//!   `<summary>` text ranges.
//! - GitHub-allowed block containers (`<p>`, `<div>`, `<figure>`,
//!   `<figcaption>`), inline phrasing/styling tags (`<b>`, `<strong>`, `<i>`,
//!   `<em>`, `<s>`, `<del>`, `<strike>`, `<ins>`, `<mark>`, `<code>`, `<kbd>`,
//!   `<tt>`, `<samp>`, `<sup>`, `<sub>`, `<span>`, `<small>`), headings
//!   (`<h1>`-`<h6>`), links (`<a href="...">`), horizontal rules (`<hr>`), and
//!   line breaks (`<br>`), along with `align` and `color` presentation
//!   attributes. Tags and attributes that GitHub's sanitizer strips (such as
//!   `<center>`, `<font>`, `<u>`, `<section>`, `<article>`, `<header>`,
//!   `<footer>`, `<main>`, `<aside>`, `bgcolor`, and inline CSS `style`) are
//!   intentionally not parsed so editors display them as plain text.
//! - Cross-block HTML suppression and wrapper intervals (`<!-- ... -->`,
//!   `<![CDATA[ ... ]]>`, raw-text elements like `<script>` / `<style>`,
//!   `<code>`, `<pre>`, `<a href="...">`, block containers, and `<details>` /
//!   `<summary>`).
//!
//! Reasonable-document assumptions and scoping boundaries:
//! 1. Reasonable documents contain normal Markdown with modest embedded HTML
//!    (not adversarial inputs such as 200k nested `<div>`s or unclosed comments
//!    spanning thousands of paragraphs). HTML analysis is computed lazily once
//!    per [`crate::DocumentTree`] snapshot (skipping non-HTML subtrees via
//!    `SumTree` capability flags) and sliced in memory for viewport queries.
//! 2. Closing HTML tags (`</a>`, `</details>`, `</script>`, etc.) and
//!    suppression closers (`-->`, `]]>`) complete within a single HTML block or
//!    inline HTML span rather than splitting across blank lines. Normal
//!    multiline tags inside one block (`</details\n  >`) remain supported.
//! 3. Only HTML-capable AST blocks (`HtmlBlock`, `Paragraph`, `Heading`, and
//!    `TableRow`) are scanned. Code blocks, link definitions, heading attribute
//!    blocks (`{#id}`), and inter-block markers never close HTML suppression or
//!    outer HTML wrappers.
//! 4. Standard HTML5 raw-text/RCDATA tags (`<script>`, `<style>`, `<iframe>`,
//!    `<textarea>`, `<title>`) suppress content until their closing tag;
//!    obsolete tags (`<xmp>`, `<noembed>`, `<noframes>`, `<noscript>`,
//!    `<plaintext>`) are treated as ordinary tags. Cross-block comments close
//!    on `-->` (not `--!>`), and cross-block raw-text closing matches the first
//!    `</tag...>` end tag (within a single HTML block, `html5gum` still handles
//!    full `<script>` escape states).
//! 5. `<summary>` and HTML heading plain-text extraction covers prose, HTML
//!    blocks, and inline Markdown (excluding Markdown code blocks and tables
//!    inside `<summary>`, and treating Markdown code/math spans as atomic
//!    rather than slicing mid-span suppression tails). Multi-block `<summary>`
//!    labels separate adjacent blocks with a single space (words are assumed
//!    not to be split across a blank line by an HTML comment), and `<summary>`
//!    tags inside `<code>`, `<kbd>`, or `<pre>` are assumed to be balanced or
//!    entity-escaped rather than unwound when a code wrapper closes.
//! 6. Processing instructions (`<? ... ?>`) stay opaque through `?>` within a
//!    single HTML block or inline HTML span (which includes CommonMark Type 3
//!    `<? ... ?>` HTML blocks across blank lines). Short `<?>` and unmatched
//!    `<?` without `?>` in the same block (such as `<pre>List<?> names;</pre>`)
//!    fall back to HTML5 bogus-comment termination at `>`.

mod analyze;
mod attrs;
mod details;
pub(crate) mod doc_tree;
mod lexer;
mod mapping;
mod style;
mod text;

use std::cmp::Reverse;
use std::sync::Arc;

pub use analyze::HtmlBreak;
pub use analyze::HtmlBreakPlacement;
pub use analyze::HtmlContainer;
pub use analyze::HtmlContainerKind;
pub use analyze::HtmlDocument;
pub use analyze::HtmlEntity;
pub use analyze::HtmlHeading;
pub use analyze::HtmlInlineKind;
pub use analyze::HtmlInlineStyle;
pub use analyze::HtmlLink;
pub use analyze::HtmlRule;
pub use attrs::HtmlDimension;
pub use attrs::HtmlImage;
pub use attrs::HtmlImageSize;
pub use details::HtmlDetailsBlock;
pub use style::HtmlAlign;
pub use style::HtmlColor;
pub use style::HtmlStyleAttrs;
pub use style::parse_html_align;
pub use style::parse_html_color;

use self::analyze::container_open_line_start;
use self::analyze::range_ends_html_line;
use self::analyze::standalone_container_line;
use self::analyze::standalone_html_line;
use self::attrs::build_image;
use self::attrs::extract_href;
use self::attrs::extract_id;
use self::attrs::has_boolean_attr;
use self::details::HtmlDetailsTag;
use self::lexer::HtmlToken;
use self::lexer::LexMode;
use self::lexer::SuppressKind;
use self::lexer::tokenize;
use self::mapping::NormalizedHtml;
use self::mapping::SourceMap;
use self::style::extract_style_attrs;
use crate::ast::HeadingLevel;
use crate::ast::HtmlLine;
use crate::source::TextSource;
use crate::span::TextRange;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum InlineTagName {
    B = 0,
    Strong = 1,
    I = 2,
    Em = 3,
    S = 4,
    Del = 5,
    Strike = 6,
    Ins = 7,
    Mark = 8,
    Code = 9,
    Kbd = 10,
    Tt = 11,
    Samp = 12,
    Sup = 13,
    Sub = 14,
    Span = 15,
    Small = 16,
}

impl InlineTagName {
    const COUNT: usize = 17;

    fn index(self) -> usize {
        usize::from(self as u8)
    }

    fn from_lowercase_name(name: &[u8]) -> Option<Self> {
        match name {
            b"b" => Some(Self::B),
            b"strong" => Some(Self::Strong),
            b"i" => Some(Self::I),
            b"em" => Some(Self::Em),
            b"s" => Some(Self::S),
            b"del" => Some(Self::Del),
            b"strike" => Some(Self::Strike),
            b"ins" => Some(Self::Ins),
            b"mark" => Some(Self::Mark),
            b"code" => Some(Self::Code),
            b"kbd" => Some(Self::Kbd),
            b"tt" => Some(Self::Tt),
            b"samp" => Some(Self::Samp),
            b"sup" => Some(Self::Sup),
            b"sub" => Some(Self::Sub),
            b"span" => Some(Self::Span),
            b"small" => Some(Self::Small),
            _ => None,
        }
    }

    fn kind(self) -> HtmlInlineKind {
        match self {
            Self::B | Self::Strong => HtmlInlineKind::Bold,
            Self::I | Self::Em => HtmlInlineKind::Italic,
            Self::S | Self::Del | Self::Strike => HtmlInlineKind::Strikethrough,
            Self::Ins => HtmlInlineKind::Underline,
            Self::Mark => HtmlInlineKind::Highlight,
            Self::Code | Self::Kbd | Self::Tt | Self::Samp => HtmlInlineKind::Code,
            Self::Sup => HtmlInlineKind::Superscript,
            Self::Sub => HtmlInlineKind::Subscript,
            Self::Span => HtmlInlineKind::Span,
            Self::Small => HtmlInlineKind::Small,
        }
    }
}

fn heading_level_from_lowercase_name(name: &[u8]) -> Option<HeadingLevel> {
    match name {
        b"h1" => Some(HeadingLevel::H1),
        b"h2" => Some(HeadingLevel::H2),
        b"h3" => Some(HeadingLevel::H3),
        b"h4" => Some(HeadingLevel::H4),
        b"h5" => Some(HeadingLevel::H5),
        b"h6" => Some(HeadingLevel::H6),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug)]
struct OpenInlineTag {
    tag: InlineTagName,
    open_tag: TextRange,
    style: HtmlStyleAttrs,
}

#[derive(Clone, Copy, Debug)]
struct OpenContainer {
    kind: HtmlContainerKind,
    open_tag: TextRange,
    open_standalone_line: Option<TextRange>,
    open_line_start: Option<usize>,
    open_has_line_break: bool,
    style: HtmlStyleAttrs,
}

#[derive(Clone, Debug)]
struct OpenHeading {
    level: HeadingLevel,
    open_tag: TextRange,
    id: Option<String>,
    style: HtmlStyleAttrs,
}

/// Which HTML constructs a scan pass collects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScanScope {
    /// Raw `BlockKind::HtmlBlock` body: collects content (`<img>`, `<hr>`,
    /// headings, `<summary>` text) as well as HTML block character entities.
    HtmlBlock,
    /// `InlineHtml` inside a top-level/nested `Paragraph` outside headings and
    /// tables: collects content (`<img>`, `<hr>`, headings, `<summary>` text)
    /// while leaving entities to `InlineKind::Entity`.
    InlineContent,
    /// `InlineHtml` inside Markdown headings or tables: updates wrapper, link,
    /// and inline-style state without emitting block-level images, headings,
    /// rules, or `<summary>` text.
    StateOnly,
}

impl ScanScope {
    fn collects_content(self) -> bool {
        matches!(self, Self::HtmlBlock | Self::InlineContent)
    }

    fn collects_entities(self) -> bool {
        matches!(self, Self::HtmlBlock)
    }
}

/// Active HTML wrapper depths tracked by [`HtmlScanner`].
///
/// Under the reasonable-document assumptions documented at the module level,
/// only `</details>` unwinds an unclosed `<summary>` opened inside it; raw
/// `<summary>` tags inside `<code>`, `<kbd>`, or `<pre>` are assumed balanced
/// (or entity-escaped as `&lt;summary&gt;`).
#[derive(Clone, Debug, Default)]
struct WrapperDepths {
    code: usize,
    kbd: usize,
    tt: usize,
    samp: usize,
    pre: usize,
    details: usize,
    /// Enclosing `details` depth for each open `<summary>` element so closing
    /// `</details>` unwinds any unclosed `<summary>` opened inside it.
    summary_depths: Vec<usize>,
}

impl WrapperDepths {
    fn open_summary(&mut self) {
        self.summary_depths.push(self.details);
    }

    fn close_summary(&mut self) -> bool {
        self.summary_depths.pop().is_some()
    }

    fn close_details(&mut self) -> bool {
        let was_open = self.details > 0;
        self.details = self.details.saturating_sub(1);
        while self
            .summary_depths
            .last()
            .is_some_and(|&depth| depth > self.details)
        {
            self.summary_depths.pop();
        }
        was_open
    }

    fn has_code_wrapper(&self) -> bool {
        self.code > 0 || self.kbd > 0 || self.tt > 0 || self.samp > 0 || self.pre > 0
    }

    fn close_code(&mut self) {
        self.code = self.code.saturating_sub(1);
    }

    fn close_kbd(&mut self) {
        self.kbd = self.kbd.saturating_sub(1);
    }

    fn close_tt(&mut self) {
        self.tt = self.tt.saturating_sub(1);
    }

    fn close_samp(&mut self) {
        self.samp = self.samp.saturating_sub(1);
    }

    fn close_pre(&mut self) {
        self.pre = self.pre.saturating_sub(1);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CodeWrapper {
    Code,
    Kbd,
    Tt,
    Samp,
    Pre,
}

/// Internal stateful HTML scanner tracking cross-block comments, CDATA
/// sections, raw-text elements, `<code>` / `<kbd>` / `<pre>` tags,
/// `<details>` / `<summary>`, wrapping `<a href="...">` anchors, and
/// block-local inline formatting, links, headings, and rules.
#[derive(Default)]
struct HtmlScanner {
    bounds: TextRange,
    mode: LexMode,
    wrappers: WrapperDepths,
    quote_depth: usize,
    sup_start: Option<usize>,
    comment_start: Option<usize>,
    spell_start: Option<usize>,
    active_link: Option<(usize, Arc<str>)>,
    inline_stack: Vec<OpenInlineTag>,
    inline_counts: [usize; InlineTagName::COUNT],
    container_stack: Vec<OpenContainer>,
    container_counts: [usize; HtmlContainerKind::COUNT],
    open_link: Option<(TextRange, Arc<str>, HtmlStyleAttrs)>,
    open_heading: Option<OpenHeading>,
    doc: HtmlDocument,
    details_tags: Vec<HtmlDetailsTag>,
    comment_ranges: Vec<TextRange>,
}

impl HtmlScanner {
    fn new(bounds: TextRange) -> Self {
        Self {
            bounds,
            ..Self::default()
        }
    }

    fn set_quote_depth(
        &mut self,
        depth: usize,
    ) {
        self.quote_depth = depth;
    }

    fn suppresses_images(&self) -> bool {
        self.mode.is_suppressed()
    }

    /// Returns true when `offset` is suppressed by either an already-closed
    /// HTML suppression interval or an active unclosed comment/CDATA/raw-text
    /// region.
    pub(super) fn is_offset_image_suppressed(
        &self,
        offset: usize,
    ) -> bool {
        if self.sup_start.is_some_and(|start| offset >= start) {
            return true;
        }
        self.doc.is_image_suppressed(offset)
    }

    fn suppresses_spell(&self) -> bool {
        self.sup_start.is_some() || self.wrappers.has_code_wrapper()
    }

    fn lex_mode(&self) -> LexMode {
        self.mode
    }

    fn clear_local_elements(&mut self) {
        self.inline_stack.clear();
        self.inline_counts = [0; InlineTagName::COUNT];
        self.open_link = None;
        self.open_heading = None;
    }

    fn on_suppress_start(
        &mut self,
        pos: Option<usize>,
        kind: SuppressKind,
    ) {
        let Some(pos) = pos else {
            return;
        };
        if self.sup_start.is_none() {
            self.sup_start = Some(pos);
        }
        if kind == SuppressKind::Comment && self.comment_start.is_none() {
            self.comment_start = Some(pos);
        }
        if self.spell_start.is_none() {
            self.spell_start = Some(pos);
        }
    }

    fn on_suppress_end(
        &mut self,
        pos: Option<usize>,
        kind: SuppressKind,
    ) {
        if let Some(start) = self.sup_start.take()
            && let Some(end) = pos
            && start < end
        {
            push_merged_range(&mut self.doc.suppressed_images, TextRange::new(start, end));
        }
        if kind == SuppressKind::Comment
            && let Some(start) = self.comment_start.take()
            && let Some(end) = pos
            && start < end
        {
            self.comment_ranges.push(TextRange::new(start, end));
        }
        if !self.suppresses_spell()
            && let Some(start) = self.spell_start.take()
            && let Some(end) = pos
            && start < end
        {
            push_merged_range(&mut self.doc.suppressed_spell, TextRange::new(start, end));
        }
    }

    fn on_code_wrapper_open(
        &mut self,
        wrapper: CodeWrapper,
        after_tag: Option<usize>,
    ) {
        let was_suppressed = self.suppresses_spell();
        match wrapper {
            CodeWrapper::Code => self.wrappers.code = self.wrappers.code.saturating_add(1),
            CodeWrapper::Kbd => self.wrappers.kbd = self.wrappers.kbd.saturating_add(1),
            CodeWrapper::Tt => self.wrappers.tt = self.wrappers.tt.saturating_add(1),
            CodeWrapper::Samp => self.wrappers.samp = self.wrappers.samp.saturating_add(1),
            CodeWrapper::Pre => self.wrappers.pre = self.wrappers.pre.saturating_add(1),
        }
        if !was_suppressed && self.spell_start.is_none() {
            self.spell_start = after_tag;
        }
    }

    fn on_code_wrapper_close(
        &mut self,
        wrapper: CodeWrapper,
        before_tag: Option<usize>,
    ) {
        match wrapper {
            CodeWrapper::Code => self.wrappers.close_code(),
            CodeWrapper::Kbd => self.wrappers.close_kbd(),
            CodeWrapper::Tt => self.wrappers.close_tt(),
            CodeWrapper::Samp => self.wrappers.close_samp(),
            CodeWrapper::Pre => self.wrappers.close_pre(),
        }
        if !self.suppresses_spell()
            && let Some(start) = self.spell_start.take()
            && let Some(end) = before_tag
            && start < end
        {
            push_merged_range(&mut self.doc.suppressed_spell, TextRange::new(start, end));
        }
    }

    fn close_link(
        &mut self,
        end: Option<usize>,
    ) {
        if let Some((start, href)) = self.active_link.take()
            && let Some(end) = end
            && start < end
        {
            push_merged_link(&mut self.doc.link_wraps, TextRange::new(start, end), &href);
        }
    }

    /// Advances active suppression across `text` and returns the number of
    /// normalized bytes consumed when suppression ends.
    fn advance_suppression_slice(
        &mut self,
        text: &str,
        map: SourceMap<'_>,
    ) -> Option<usize> {
        if !self.mode.is_suppressed() {
            return None;
        }
        let kind = self.mode.suppress_kind();
        let consumed = self.mode.advance_suppression(text.as_bytes())?;
        self.on_suppress_end(map.map_byte_end(consumed), kind);
        Some(consumed)
    }

    fn scan_html_block(
        &mut self,
        source: &dyn TextSource,
        lines: &[HtmlLine],
        norm: &NormalizedHtml<'_>,
    ) {
        if norm.as_str().is_empty() {
            return;
        }
        self.scan_with_map(
            norm.as_str(),
            norm.source_map(),
            ScanScope::HtmlBlock,
            Some((source, lines)),
        );
    }

    fn scan_with_map(
        &mut self,
        html: &str,
        map: SourceMap<'_>,
        scope: ScanScope,
        html_lines: Option<(&dyn TextSource, &[HtmlLine])>,
    ) {
        let collect_content = scope.collects_content();
        let in_html_block = scope.collects_entities();
        let mut mode = self.mode;
        tokenize(html, &mut mode, |token| {
            match token {
                HtmlToken::SuppressStart { pos, kind } => {
                    self.on_suppress_start(map.map_byte_start(pos), kind);
                }
                HtmlToken::SuppressEnd { pos, kind } => {
                    self.on_suppress_end(map.map_byte_end(pos), kind);
                }
                HtmlToken::Text { range, .. } => {
                    if in_html_block {
                        collect_html_block_entities(
                            html,
                            range.clone(),
                            map,
                            &mut self.doc.entities,
                        );
                    }
                    if collect_content
                        && !self.wrappers.summary_depths.is_empty()
                        && !self.wrappers.has_code_wrapper()
                    {
                        map.push_ranges(range, &mut self.doc.summary_text);
                    }
                }
                HtmlToken::OpenTag { range, name, attrs } => {
                    // HTML ignores trailing `/` on non-void elements (`<a/>`,
                    // `<details/>`, `<summary/>`, `<code/>`, `<kbd/>`,
                    // `<pre/>`, `<b/>`, `<div/>`, `<p/>`), so all wrapper
                    // elements open regardless of trailing slash.
                    if name == b"a" {
                        self.close_link(map.map_byte_start(range.start));
                        self.open_link = None;
                        if let Some(href) = extract_href(attrs) {
                            let href: Arc<str> = href.into();
                            if let Some(after) = map.map_byte_end(range.end) {
                                self.active_link = Some((after, Arc::clone(&href)));
                            }
                            if let Some(mapped) = map.map_range(range) {
                                let style = extract_style_attrs(attrs);
                                self.open_link = Some((mapped, href, style));
                            }
                        }
                    } else if name == b"details" {
                        self.wrappers.details += 1;
                        let default_open = has_boolean_attr(attrs, b"open");
                        if let Some(mapped) = map.map_range(range) {
                            self.details_tags.push(HtmlDetailsTag::OpenDetails {
                                range: mapped,
                                default_open,
                                quote_depth: self.quote_depth,
                            });
                        }
                    } else if name == b"summary" {
                        self.wrappers.open_summary();
                        if let Some(mapped) = map.map_range(range) {
                            self.details_tags
                                .push(HtmlDetailsTag::OpenSummary { range: mapped });
                        }
                    } else if name == b"img" {
                        if collect_content
                            && let Some(mapped) = map.map_range(range)
                            && let Some(image) = build_image(
                                attrs,
                                mapped,
                                self.active_link.as_ref().map(|(_, href)| Arc::clone(href)),
                            )
                        {
                            self.doc.images.push(image);
                        }
                    } else if name == b"hr" {
                        if collect_content && let Some(mapped) = map.map_range(range) {
                            self.doc.rules.push(HtmlRule {
                                range: mapped,
                                standalone_line: None,
                            });
                        }
                    } else if name == b"br" {
                        if let Some(mapped) = map.map_range(range.clone()) {
                            let has_line_break = html[range]
                                .as_bytes()
                                .iter()
                                .any(|&b| matches!(b, b'\n' | b'\r'));
                            let placement = if let Some(line) = html_lines
                                .and_then(|(src, lines)| standalone_html_line(src, lines, mapped))
                            {
                                HtmlBreakPlacement::StandaloneLine(line)
                            } else if html_lines.is_some_and(|(src, lines)| {
                                range_ends_html_line(src, lines, mapped)
                            }) {
                                HtmlBreakPlacement::LineEnd
                            } else {
                                HtmlBreakPlacement::Inline
                            };
                            self.doc.breaks.push(HtmlBreak {
                                range: mapped,
                                placement,
                                has_line_break,
                            });
                        }
                    } else if name == b"pre" {
                        self.on_code_wrapper_open(CodeWrapper::Pre, map.map_byte_end(range.end));
                    } else if let Some(container_kind) =
                        HtmlContainerKind::from_lowercase_name(name)
                    {
                        if collect_content && let Some(mapped) = map.map_range(range.clone()) {
                            let style = extract_style_attrs(attrs);
                            let open_has_line_break = html[range]
                                .as_bytes()
                                .iter()
                                .any(|&b| matches!(b, b'\n' | b'\r'));
                            let open_standalone_line = html_lines.and_then(|(src, lines)| {
                                standalone_container_line(
                                    src,
                                    lines,
                                    mapped,
                                    self.quote_depth,
                                    self.bounds,
                                )
                            });
                            let open_line_start =
                                open_standalone_line.map(|l| l.start()).or_else(|| {
                                    html_lines.and_then(|(src, lines)| {
                                        container_open_line_start(
                                            src,
                                            lines,
                                            mapped,
                                            self.quote_depth,
                                            self.bounds,
                                        )
                                    })
                                });
                            self.container_counts[container_kind.index()] += 1;
                            self.container_stack.push(OpenContainer {
                                kind: container_kind,
                                open_tag: mapped,
                                open_standalone_line,
                                open_line_start,
                                open_has_line_break,
                                style,
                            });
                        }
                    } else if let Some(inline_tag) = InlineTagName::from_lowercase_name(name) {
                        match inline_tag {
                            InlineTagName::Code => self.on_code_wrapper_open(
                                CodeWrapper::Code,
                                map.map_byte_end(range.end),
                            ),
                            InlineTagName::Kbd => self.on_code_wrapper_open(
                                CodeWrapper::Kbd,
                                map.map_byte_end(range.end),
                            ),
                            InlineTagName::Tt => self
                                .on_code_wrapper_open(CodeWrapper::Tt, map.map_byte_end(range.end)),
                            InlineTagName::Samp => self.on_code_wrapper_open(
                                CodeWrapper::Samp,
                                map.map_byte_end(range.end),
                            ),
                            _ => {}
                        }
                        if let Some(mapped) = map.map_range(range) {
                            let style = extract_style_attrs(attrs);
                            self.inline_counts[inline_tag.index()] += 1;
                            self.inline_stack.push(OpenInlineTag {
                                tag: inline_tag,
                                open_tag: mapped,
                                style,
                            });
                        }
                    } else if let Some(level) = heading_level_from_lowercase_name(name)
                        && collect_content
                    {
                        self.open_heading = map.map_range(range).map(|mapped| OpenHeading {
                            level,
                            open_tag: mapped,
                            id: extract_id(attrs),
                            style: extract_style_attrs(attrs),
                        });
                    }
                }
                HtmlToken::CloseTag { range, name } => {
                    if name == b"a" {
                        self.close_link(map.map_byte_start(range.start));
                        if let Some((open_tag, href, style)) = self.open_link.take()
                            && let Some(close_tag) = map.map_range(range)
                            && open_tag.end() <= close_tag.start()
                        {
                            self.doc.links.push(HtmlLink {
                                range: TextRange::new(open_tag.start(), close_tag.end()),
                                open_tag,
                                close_tag,
                                href,
                                style,
                                is_multiline: false,
                                tags_have_line_break: false,
                                is_standalone_image_wrapper: false,
                            });
                        }
                    } else if name == b"pre" {
                        self.on_code_wrapper_close(
                            CodeWrapper::Pre,
                            map.map_byte_start(range.start),
                        );
                    } else if name == b"details" {
                        let _ = self.wrappers.close_details();
                        if let Some(mapped) = map.map_range(range) {
                            self.details_tags
                                .push(HtmlDetailsTag::CloseDetails { range: mapped });
                        }
                    } else if name == b"summary" {
                        let _ = self.wrappers.close_summary();
                        if let Some(mapped) = map.map_range(range) {
                            self.details_tags
                                .push(HtmlDetailsTag::CloseSummary { range: mapped });
                        }
                    } else if let Some(container_kind) =
                        HtmlContainerKind::from_lowercase_name(name)
                    {
                        if collect_content && self.container_counts[container_kind.index()] > 0 {
                            while let Some(open) = self.container_stack.pop() {
                                self.container_counts[open.kind.index()] -= 1;
                                if open.kind == container_kind {
                                    if let Some(close_tag) = map.map_range(range.clone())
                                        && open.open_tag.end() <= close_tag.start()
                                    {
                                        let close_has_line_break = html[range]
                                            .as_bytes()
                                            .iter()
                                            .any(|&b| matches!(b, b'\n' | b'\r'));
                                        let close_standalone_line =
                                            html_lines.and_then(|(src, lines)| {
                                                standalone_container_line(
                                                    src,
                                                    lines,
                                                    close_tag,
                                                    self.quote_depth,
                                                    self.bounds,
                                                )
                                            });
                                        let open_align_start = open
                                            .open_standalone_line
                                            .map(|l| l.end())
                                            .or(open.open_line_start);
                                        let close_align_end = close_standalone_line
                                            .map(|l| l.start())
                                            .or_else(|| {
                                                html_lines
                                                    .is_some_and(|(src, lines)| {
                                                        range_ends_html_line(src, lines, close_tag)
                                                    })
                                                    .then_some(close_tag.end())
                                            });
                                        let align_range = open_align_start
                                            .zip(close_align_end)
                                            .filter(|(s, e)| s < e)
                                            .map(|(s, e)| TextRange::new(s, e));
                                        self.doc.containers.push(HtmlContainer {
                                            kind: open.kind,
                                            range: TextRange::new(
                                                open.open_tag.start(),
                                                close_tag.end(),
                                            ),
                                            open_tag: open.open_tag,
                                            close_tag,
                                            open_standalone_line: open.open_standalone_line,
                                            close_standalone_line,
                                            align_range,
                                            open_align_start,
                                            tags_have_line_break: open.open_has_line_break
                                                || close_has_line_break,
                                            style: open.style,
                                        });
                                    }
                                    break;
                                }
                            }
                        }
                    } else if let Some(inline_tag) = InlineTagName::from_lowercase_name(name) {
                        match inline_tag {
                            InlineTagName::Code => self.on_code_wrapper_close(
                                CodeWrapper::Code,
                                map.map_byte_start(range.start),
                            ),
                            InlineTagName::Kbd => self.on_code_wrapper_close(
                                CodeWrapper::Kbd,
                                map.map_byte_start(range.start),
                            ),
                            InlineTagName::Tt => self.on_code_wrapper_close(
                                CodeWrapper::Tt,
                                map.map_byte_start(range.start),
                            ),
                            InlineTagName::Samp => self.on_code_wrapper_close(
                                CodeWrapper::Samp,
                                map.map_byte_start(range.start),
                            ),
                            _ => {}
                        }
                        if self.inline_counts[inline_tag.index()] > 0 {
                            // Unwind any unclosed inner inline tags in O(1)
                            // amortized time so emitted spans stay properly
                            // nested or disjoint and unmatched closers never
                            // scan the stack.
                            while let Some(open) = self.inline_stack.pop() {
                                self.inline_counts[open.tag.index()] -= 1;
                                if open.tag == inline_tag {
                                    if let Some(close_tag) = map.map_range(range)
                                        && open.open_tag.end() <= close_tag.start()
                                    {
                                        self.doc.inline_styles.push(HtmlInlineStyle {
                                            kind: inline_tag.kind(),
                                            range: TextRange::new(
                                                open.open_tag.start(),
                                                close_tag.end(),
                                            ),
                                            open_tag: open.open_tag,
                                            close_tag,
                                            style: open.style,
                                            inner_has_line_break: false,
                                            tags_have_line_break: false,
                                        });
                                    }
                                    break;
                                }
                            }
                        }
                    } else if let Some(level) = heading_level_from_lowercase_name(name)
                        && collect_content
                        && self
                            .open_heading
                            .as_ref()
                            .is_some_and(|open| open.level == level)
                        && let Some(open) = self.open_heading.take()
                        && let Some(close_tag) = map.map_range(range)
                        && open.open_tag.end() <= close_tag.start()
                    {
                        self.doc.headings.push(HtmlHeading {
                            level: open.level,
                            range: TextRange::new(open.open_tag.start(), close_tag.end()),
                            open_tag: open.open_tag,
                            close_tag,
                            id: open.id,
                            style: open.style,
                            text: String::new(),
                            standalone_line: None,
                            is_multiline: false,
                            tags_have_line_break: false,
                        });
                    }
                }
            }
            true
        });
        self.mode = mode;
    }

    fn finish(
        mut self,
        bounds_end: usize,
    ) -> (HtmlDocument, Vec<HtmlDetailsTag>, Vec<TextRange>) {
        if let Some(start) = self.sup_start.take()
            && start < bounds_end
        {
            push_merged_range(
                &mut self.doc.suppressed_images,
                TextRange::new(start, bounds_end),
            );
        }
        if let Some(start) = self.spell_start.take()
            && start < bounds_end
        {
            push_merged_range(
                &mut self.doc.suppressed_spell,
                TextRange::new(start, bounds_end),
            );
        }
        self.close_link(Some(bounds_end));
        self.doc
            .inline_styles
            .sort_by_key(|s| (s.range.start(), Reverse(s.range.end())));
        self.doc
            .containers
            .sort_by_key(|c| (c.range.start(), Reverse(c.range.end())));
        self.doc
            .links
            .sort_by_key(|l| (l.range.start(), Reverse(l.range.end())));
        self.doc
            .headings
            .sort_by_key(|h| (h.range.start(), Reverse(h.range.end())));
        (self.doc, self.details_tags, self.comment_ranges)
    }
}

/// Decodes a semicolon-terminated HTML5 character reference at the start of
/// `input`.
///
/// Numeric references delegate directly to the `html5gum` tokenizer so leading
/// zeros, Windows-1252 C1 remapping, and NUL/surrogate/overflow replacement
/// stay identical to HTML5 text extraction without maintaining a separate
/// table. Named references use `html_escape` so invalid names with a legacy
/// semicolon-less prefix (such as `&notanentity;`) are rejected cleanly.
fn decode_html5_entity(input: &str) -> Option<(String, usize)> {
    let bytes = input.as_bytes();
    if bytes.first() != Some(&b'&') {
        return None;
    }
    if bytes.get(1) == Some(&b'#') {
        let (is_hex, start) = match bytes.get(2) {
            Some(b'x' | b'X') => (true, 3usize),
            _ => (false, 2usize),
        };
        let mut i = start;
        while let Some(&b) = bytes.get(i) {
            let valid = if is_hex {
                b.is_ascii_hexdigit()
            } else {
                b.is_ascii_digit()
            };
            if !valid {
                break;
            }
            i += 1;
        }
        if i == start || bytes.get(i) != Some(&b';') {
            return None;
        }
        let raw = &input[..=i];
        let mut decoded = String::new();
        let mut mode = LexMode::Normal;
        tokenize(raw, &mut mode, |token| {
            if let HtmlToken::Text { decoded: text, .. } = token {
                decoded.push_str(text);
            }
            true
        });
        return (!decoded.is_empty()).then_some((decoded, i + 1));
    }
    crate::text::decode_named_entity(input)
}

fn collect_html_block_entities(
    html: &str,
    range: std::ops::Range<usize>,
    map: SourceMap<'_>,
    out: &mut Vec<HtmlEntity>,
) {
    let text = &html[range.clone()];
    let bytes = text.as_bytes();
    if !bytes.contains(&b'&') {
        return;
    }
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&'
            && let Some((decoded, len)) = decode_html5_entity(&text[i..])
        {
            if let Some(mapped) = map.map_range(range.start + i..range.start + i + len)
                && mapped.len() == len
            {
                out.push(HtmlEntity {
                    range: mapped,
                    decoded,
                });
            }
            i += len;
        } else {
            i += 1;
        }
    }
}

fn push_merged_range(
    ranges: &mut Vec<TextRange>,
    range: TextRange,
) {
    if range.is_empty() {
        return;
    }
    if let Some(last) = ranges.last_mut()
        && last.end() >= range.start()
    {
        *last = TextRange::new(last.start(), last.end().max(range.end()));
    } else {
        ranges.push(range);
    }
}

fn push_merged_link(
    links: &mut Vec<(TextRange, Arc<str>)>,
    range: TextRange,
    href: &Arc<str>,
) {
    if range.is_empty() {
        return;
    }
    if let Some((last_range, last_href)) = links.last_mut()
        && Arc::ptr_eq(last_href, href)
        && last_range.end() >= range.start()
    {
        *last_range = TextRange::new(last_range.start(), last_range.end().max(range.end()));
    } else {
        links.push((range, Arc::clone(href)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doc_tree::DocumentTree;
    use crate::options::Options;

    fn analyze(src: &str) -> Arc<HtmlDocument> {
        DocumentTree::from_str(src, Options::extended()).html_document()
    }

    fn analyze_with_options(
        src: &str,
        options: Options,
    ) -> Arc<HtmlDocument> {
        DocumentTree::from_str(src, options).html_document()
    }

    #[test]
    fn scans_images_attributes_entities_utf8_and_recovery() {
        let src = concat!(
            "<div>\n",
            "<!-- <img src=\"ignored.png\" /> -->\n",
            "<p><img src=\"a&amp;b.png\" alt='Hello &quot;World&quot;' width=\"320px\" \
             height=\"50%\"></p>\n",
            "<IMG\n  src=plain.jpg\n  height=200\n/>\n",
            "<img alt=\"no src\" />\n",
            "<p>\u{754C}</p>\n",
            "<div title=\"<img src='attr.png'>\" data-x='<img src=\"single.png\">'>ok</div>\n",
            "<script>const s = '<img src=\"script.png\">';</script>\n",
            "<style>/* <img src=\"style.png\"> */</style>\n",
            "<![CDATA[<img src=\"cdata.png\">]]>\n",
            "<!--><img src=\"after_short1.png\"><!---><img src=\"after_short2.png\" \
             alt=\"\u{754C}\" />\n",
            "<my-card_v2 title=\"<script>\"></my-card_v2><img src=\"custom.png\">\n",
            "<img src=\"first.png\" src=\"dup.png\">\n",
            "<img alt=\"a < b\" src=\"quoted.png\">\n",
            "<a href='&nbsp;photo&#x0000002E;jpg'><img src='&nbsp;photo&#x0000002E;jpg'></a>\n",
            "<a href='ab\0cd&#0;'><img alt='ab\0cd&#xD800;' src='ab\0cd'></a>\n",
            "</div>"
        );
        let doc = analyze(src);

        let srcs: Vec<&str> = doc.images.iter().map(|img| img.src.as_str()).collect();
        assert_eq!(
            srcs,
            vec![
                "a&b.png",
                "plain.jpg",
                "after_short1.png",
                "after_short2.png",
                "custom.png",
                "first.png",
                "quoted.png",
                "\u{A0}photo.jpg",
                "ab\u{FFFD}cd",
            ]
        );
        assert_eq!(doc.images[0].alt, "Hello \"World\"");
        assert_eq!(doc.images[0].size.width, Some(HtmlDimension::Pixels(320)));
        assert_eq!(doc.images[0].size.height, Some(HtmlDimension::Percent(50)));
        assert_eq!(doc.images[1].size.height, Some(HtmlDimension::Pixels(200)));
        assert_eq!(doc.images[3].alt, "\u{754C}");
        assert_eq!(doc.images[6].alt, "a < b");
        assert_eq!(doc.images[7].link_href.as_deref(), Some("\u{A0}photo.jpg"));
        assert_eq!(doc.images[8].alt, "ab\u{FFFD}cd\u{FFFD}");
        assert_eq!(
            doc.images[8].link_href.as_deref(),
            Some("ab\u{FFFD}cd\u{FFFD}")
        );
        for img in &doc.images {
            let raw = img.range.slice(src);
            assert!(raw.starts_with("<img") || raw.starts_with("<IMG"));
            assert!(raw.ends_with('>'));
        }
    }

    #[test]
    fn maps_blockquoted_html_multiline_inline_and_details_regions() {
        for src in [
            "> <div>\n> <img\n> src=\"pic.png\" alt=\"Quoted\">\n> </div>",
            "> <div>\r\n> <img\r\n> src=\"pic.png\" alt=\"Quoted\">\r\n> </div>",
        ] {
            let doc = analyze(src);
            assert_eq!(doc.images.len(), 1, "src: {src:?}");
            assert_eq!(doc.images[0].src, "pic.png");
            assert_eq!(doc.images[0].alt, "Quoted");
            assert!(doc.images[0].range.slice(src).starts_with("<img"));
            assert!(doc.images[0].range.slice(src).ends_with("alt=\"Quoted\">"));
        }

        // Multiline inline HTML inside a blockquote with raw-text close +
        // trailing `<img>` maps exact source range, and `<textarea>` isolates
        // literal `<!--` from later blocks.
        let quoted_inline = "> text <textarea><!--</textarea>\n> <img src=\"b.png\"> -->";
        let doc = analyze(quoted_inline);
        assert_eq!(doc.images.len(), 1);
        assert_eq!(doc.images[0].src, "b.png");
        assert_eq!(
            doc.images[0].range.slice(quoted_inline),
            "<img src=\"b.png\">"
        );

        // 3-space indented `</details>` after a blank line is a live HTML block
        // that closes `<details>`, whereas 4-space indented `    </details>` is
        // a CommonMark indented code block and does not close `<details>`.
        let three_space_close = "<details>\n<summary>Foo</summary>\n\n   </details>";
        let doc = analyze(three_space_close);
        assert_eq!(doc.details.len(), 1);
        assert_eq!(doc.details[0].summary, "Foo");

        let four_space_code = "<details>\n<summary>Foo</summary>\n\n    </details>";
        let doc = analyze(four_space_code);
        assert!(doc.details.is_empty());

        // Rich `<summary>` with entities, `<br>`, comments, raw-text, CR line
        // endings, and NUL/numeric references.
        let rich = concat!(
            "before\r",
            "<details>\r",
            "<!-- note -->\r",
            "<summary>&<em>lt;</em> First<br>Second <!-- don't > show -->",
            "<script>const a=5;</script> Size < 10 ab\0&#0; &#xD800;</summary>\r",
            "body\r",
            "</details>\rafter"
        );
        let doc = analyze(rich);
        assert_eq!(doc.details.len(), 1);
        assert_eq!(
            doc.details[0].summary,
            "&lt; First Second Size < 10 ab\u{FFFD}\u{FFFD} \u{FFFD}"
        );
        assert!(doc.details[0].header.is_some());
        assert!(doc.details[0].footer.is_some());

        // Blank-line Markdown `<summary>` preserves code spans as literal text.
        let md_summary = "<details>\n<summary>\n\nUsing `<script>` for local \
                          pages\n\n</summary>\n\nbody\n</details>";
        let doc = analyze(md_summary);
        assert_eq!(doc.details.len(), 1);
        assert_eq!(doc.details[0].summary, "Using <script> for local pages");

        // Literal `<` followed by whitespace inside `<summary>` preserves
        // spellcheck text and summary label.
        let lt_sum = "<details>\n<summary>count < limiit</summary>\nbody\n</details>";
        let doc = analyze(lt_sum);
        assert_eq!(doc.details.len(), 1);
        assert_eq!(doc.details[0].summary, "count < limiit");
        let combined_spell: String = doc.summary_text.iter().map(|r| r.slice(lt_sum)).collect();
        assert_eq!(combined_spell, "count < limiit");

        // Literal indented code `<!-- example -->` between `<details>` and
        // `<summary>` is not treated as an HTML comment in the header.
        let code_comment =
            "<details>\n\n    <!-- example -->\n\n<summary>Late</summary>\n</details>";
        let doc = analyze(code_comment);
        assert_eq!(doc.details.len(), 1);
        assert_eq!(doc.details[0].summary, "Details");

        // Closing `</details>` unwinds unclosed `<summary>`, and nested
        // `<details>` inside unclosed `<summary>` keeps summaries disjoint.
        let unclosed_sum = "<details>\n<summary>Missing close\n</details>\n\n<div>Unrelated</div>";
        let doc = analyze(unclosed_sum);
        assert!(
            doc.summary_text
                .iter()
                .all(|r| !r.slice(unclosed_sum).contains("Unrelated"))
        );

        let nested_sum = "<details>\n<summary>\n<details>\n<summary>Inner</summary>\nbody\n</\
                          details>\n</summary>\n</details>";
        let doc = analyze(nested_sum);
        assert_eq!(doc.details.len(), 2);
        assert_eq!(doc.details[0].summary, "Details");
        assert_eq!(doc.details[1].summary, "Inner");

        // Details tags inside headings keep outer `<details>` balanced.
        let heading_det =
            "<details>\n\n# Title <details>\n\nFirst\n\n</details>\n\nSecond\n\n</details>";
        let doc = analyze(heading_det);
        assert_eq!(doc.details.len(), 1);
        assert_eq!(doc.details[0].range, TextRange::new(0, heading_det.len()));
    }

    #[test]
    fn tracks_cross_block_suppression_wrappers_reconciliation_and_declarations() {
        // Cross-block comment suppresses images and text until `-->`, then
        // re-enables both afterward.
        let doc_src = "<div>\n<!--\n\n![hidden](a.png)\n\nfoo --> bar ![ok](b.png)";
        let doc = analyze(doc_src);
        assert!(doc.is_image_suppressed(doc_src.find("![hidden]").unwrap()));
        assert!(doc.is_spell_suppressed(doc_src.find("foo").unwrap()));
        assert!(!doc.is_spell_suppressed(doc_src.find("bar").unwrap()));
        assert!(!doc.is_image_suppressed(doc_src.find("![ok]").unwrap()));

        // Strict CommonMark wrapper boundaries: cross-block `<a href="...">`
        // and `<pre>` close on live HTML closing tags, while indented code
        // blocks and link definitions never act as closing HTML wrappers.
        let strict_indent = "<a href=\"outer.md\"><pre>\n\n    </a></pre>\n\n![keep](a.png) \
                             text\n\n</pre></a>\n\n![after](b.png) plain";
        let doc = analyze(strict_indent);
        assert_eq!(
            doc.link_href_at(strict_indent.find("![keep]").unwrap())
                .map(Arc::as_ref),
            Some("outer.md")
        );
        assert!(doc.is_spell_suppressed(strict_indent.find("text").unwrap()));
        assert!(
            doc.link_href_at(strict_indent.find("![after]").unwrap())
                .is_none()
        );
        assert!(!doc.is_spell_suppressed(strict_indent.find("plain").unwrap()));

        let strict_link_def =
            "<a href=\"#title\">\n\n[hidden]:\n</a>\n\n![still](a.png)\n\n</a>\n\n![after](b.png)";
        let doc = analyze(strict_link_def);
        assert_eq!(
            doc.link_href_at(strict_link_def.find("![still]").unwrap())
                .map(Arc::as_ref),
            Some("#title")
        );
        assert!(
            doc.link_href_at(strict_link_def.find("![after]").unwrap())
                .is_none()
        );

        // `</code>` does not close `<pre>`.
        let code_vs_pre = "<div>\n<pre>\n\n</code>\n\nstill\n\n</pre>\n\nafter";
        let doc = analyze(code_vs_pre);
        assert!(doc.is_spell_suppressed(code_vs_pre.find("still").unwrap()));
        assert!(!doc.is_spell_suppressed(code_vs_pre.find("after").unwrap()));

        // Suppression closes across inline boundaries: nested link/image tails,
        // angle autolinks, shortcut refs, footnote refs, discarded table cells,
        // and image descriptions.
        for src in [
            "<div>\n<!--\n\n![[x](-->)](a) ![ok](b)",
            "<div>\n<!--\n\n![![x](-->)](a) ![ok](b)",
            "<div>\n<!--\n\n![<https://example.org/-->](a) ![ok](b)",
            "<div>\n<!--\n\n<https://example.org/--> ![ok](pic)",
            "<div>\n<![CDATA[\n\n<https://example.org/]]> ![ok](pic)",
            "<div>\n<![CDATA[\n\n[x]]> ![ok](pic)\n\n[x]: https://example.org",
            "<div>\n<![CDATA[\n\nExample [^ref]]> after ![ok](pic)\n\n[^ref]: Footnote",
            "<div>\n<!--\n\n| h |\n| - |\n| a | --> |\n| b |\n\n![ok](ok.png)",
        ] {
            let doc = analyze(src);
            let ok_pos = src.find("![ok]").unwrap();
            assert!(!doc.is_image_suppressed(ok_pos), "src: {src:?}");
        }

        // Visible text after closing suppression inside image alt or table cell
        // is not spell-suppressed.
        for src in [
            "before <style>![</style> visible](pic)",
            "<div>\n<!--\n\n![[x](-->) visible](a)",
            "<div>\n<!--\n\n| a\\|b --> visible |\n| --- |",
        ] {
            let doc = analyze(src);
            assert!(
                !doc.is_spell_suppressed(src.find("visible").unwrap()),
                "src: {src:?}"
            );
        }

        // HTML inside Markdown image alt text cannot open wrappers or suppress
        // later images.
        let isolated = "# ![<script> card](logo.png)\n\n![ok](real.png)";
        let doc = analyze(isolated);
        assert!(!doc.is_image_suppressed(isolated.find("![ok]").unwrap()));

        // Parser-confirmed HTML declarations (`<!FOO <script>`) stay opaque
        // both standalone and inside larger HTML blocks, and short processing
        // instructions (`<?>`) do not swallow subsequent closing tags.
        for decl in [
            "pre <!FOO <script>\n\n![ok](x)",
            "<!FOO <script>\n\n![ok](x)",
            "<div>\n<!NOTE <script>\n</div>\n\n<img src=\"ok.png\">",
        ] {
            let doc = analyze(decl);
            if let Some(pos) = decl.find("![ok]") {
                assert!(!doc.is_image_suppressed(pos), "decl: {decl:?}");
            } else {
                assert_eq!(doc.images.len(), 1, "decl: {decl:?}");
                assert_eq!(doc.images[0].src, "ok.png");
            }
        }

        let short_pi = "<pre>List<?> names;</pre>\n\nplain text";
        let doc = analyze(short_pi);
        assert!(!doc.is_spell_suppressed(short_pi.find("plain").unwrap()));

        // Multiple short `<?>` sequences in one block terminate immediately at
        // `>` without matching a later `<?>`'s `?>`.
        let multi_short_pi =
            "<pre>List<?> names;</pre><img src=x><pre>List<?> other;</pre>\n\nvisible";
        let doc = analyze(multi_short_pi);
        assert_eq!(doc.images.len(), 1);
        assert_eq!(doc.images[0].src, "x");
        assert!(!doc.is_spell_suppressed(multi_short_pi.find("visible").unwrap()));

        let multi_short_pi_details = concat!(
            "<details>\n<summary>List<?> A</summary>\n</details>\n",
            "<details>\n<summary>List<?> B</summary>\n</details>"
        );
        let doc = analyze(multi_short_pi_details);
        assert_eq!(doc.details.len(), 2);
        assert_eq!(doc.details[0].summary, "List A");
        assert_eq!(doc.details[1].summary, "List B");

        // Blockquote `>` in multiline code spans and fenced code blocks is
        // stripped so it never falsely closes `<script>`.
        for quoted in [
            "> before <script>`</script\n> x` ![hidden](x)</script>",
            "> before <script>\n>\n> ```\n> `</script\n> x\n> ```\n>\n> ![hidden](x)\n>\n> \
             </script>",
        ] {
            let doc = analyze(quoted);
            assert!(
                doc.is_image_suppressed(quoted.find("![hidden]").unwrap()),
                "quoted: {quoted:?}"
            );
        }

        // Unterminated `</details` at EOF does not close `<details>`, and
        // blockquoted wrappers wrap their inner images.
        let unterm = "<details>\n</details";
        let doc = analyze(unterm);
        assert!(doc.details.is_empty());

        let self_contained = "> <a href='x'>\n>\n> ![yes](yes)\n>\n> </a>";
        let doc = analyze(self_contained);
        assert_eq!(
            doc.link_href_at(self_contained.find("![yes]").unwrap())
                .map(Arc::as_ref),
            Some("x")
        );
    }

    #[test]
    fn handles_summary_consistency_and_c1_entities() {
        // Indented `</summary>` / `</details>` after a blank line is a
        // CommonMark indented code block, not a closing HTML tag.
        let indented_only = "<details>\n<summary>Label\n\n    </summary>\n    Body\n    </details>";
        let doc = analyze(indented_only);
        assert!(doc.details.is_empty());

        // Summary labels reuse document suppression intervals: comments closed
        // inside link destinations expose trailing text, line breaks around
        // comments preserve word boundaries while inline mid-word comments do
        // not add spaces, and HTML inside image descriptions stays isolated.
        for (src, expected) in [
            (
                "<details>\n<summary>Label <!--\n\n[foo](-->) visible\n\n</summary>\n</details>",
                "Label visible",
            ),
            (
                "<details>\n<summary>Label <!--\n\ntext --&amp;> hidden --> \
                 visible\n\n</summary>\n</details>",
                "Label visible",
            ),
            (
                "<details>\n<summary>Alpha\n<!-- omitted -->\nBeta</summary>\n</details>",
                "Alpha Beta",
            ),
            (
                "<details>\n<summary>Al<!-- omitted -->pha</summary>\n</details>",
                "Alpha",
            ),
            (
                "<details>\n<summary>Alpha\n\n<!-- note -->Beta</summary>\n</details>",
                "Alpha Beta",
            ),
            (
                "<details>\n<summary>\n\n![<script> card](logo.png) \
                 visible\n\n</summary>\n</details>",
                "card visible",
            ),
            (
                "<details>\n<details>\n<summary>Inner</summary>\n</details>\n<summary>Late</\
                 summary>\n</details>",
                "Details",
            ),
        ] {
            let doc = analyze(src);
            assert!(!doc.details.is_empty(), "src: {src:?}");
            assert_eq!(doc.details[0].summary, expected, "src: {src:?}");
        }

        // Processing instructions (`<? ... ?>`) stay opaque through `?>` even
        // when containing `>` comparisons in inline HTML, HTML blocks, and
        // CommonMark Type 3 blocks spanning blank lines.
        let inline_pi = "before <?php if ($x > 0) echo \"<img src=x>\"; ?> after";
        let doc = analyze(inline_pi);
        assert!(doc.images.is_empty());

        let pi_with_script = "x <?foo > <script> ?> y <img src=ok>";
        let doc = analyze(pi_with_script);
        assert_eq!(doc.images.len(), 1);
        assert_eq!(doc.images[0].src, "ok");

        let block_pi = "<div>\n<?php if ($x > 0) echo \"<img src=x>\"; ?>\n<img src=y>";
        let doc = analyze(block_pi);
        assert_eq!(doc.images.len(), 1);
        assert_eq!(doc.images[0].src, "y");

        let summary_pi =
            "<details>\n<summary>Hi <?php if ($x > 0) echo \"yes\"; ?> Bye</summary>\n</details>";
        let doc = analyze(summary_pi);
        assert_eq!(doc.details.len(), 1);
        assert_eq!(doc.details[0].summary, "Hi Bye");

        let type3_pi = "<?php if (x > 0)\n\n<img src=hidden>\n\n?>\n\n<img src=shown>";
        let doc = analyze(type3_pi);
        assert_eq!(doc.images.len(), 1);
        assert_eq!(doc.images[0].src, "shown");
        assert!(doc.is_image_suppressed(type3_pi.find("hidden").unwrap()));
        assert!(!doc.is_image_suppressed(type3_pi.find("shown").unwrap()));

        // Self-closing syntax on non-void HTML wrappers (`<a/>`, `<code/>`)
        // follows HTML semantics and still opens the wrapper.
        let self_closing_anchor = "<div><a href=\"target\" /><img src=x></a></div>";
        let doc = analyze(self_closing_anchor);
        assert_eq!(doc.images.len(), 1);
        assert_eq!(doc.images[0].link_href.as_deref(), Some("target"));

        let self_closing_code = "<details><summary><code/>hello</code></summary></details>";
        let doc = analyze(self_closing_code);
        assert!(doc.summary_text.is_empty());
        assert!(doc.is_spell_suppressed(self_closing_code.find("hello").unwrap()));

        // A new non-self-closing `<a>` without `href` ends any previous open
        // anchor, mixed-case `Px` dimensions parse cleanly, and footnote
        // references are omitted from Markdown summary labels.
        let reset_a = "<a href=\"one\">text<a id=\"two\"><img src=\"pic.png\" width=\"320Px\"></a>";
        let doc = analyze(reset_a);
        assert_eq!(doc.images.len(), 1);
        assert!(doc.images[0].link_href.is_none());
        assert_eq!(doc.images[0].size.width, Some(HtmlDimension::Pixels(320)));

        let fn_sum =
            "<details>\n<summary>\n\nTitle[^a]\n\n</summary>\n</details>\n\n[^a]: Explanation";
        let doc = analyze(fn_sum);
        assert_eq!(doc.details.len(), 1);
        assert_eq!(doc.details[0].summary, "Title");

        // HTML5 C1 control numeric character reference remapping
        // (Windows-1252).
        let c1 = "<a href='&#128;'><img src='&#128;.png' \
                  alt='&#x91;hi&#x92;'></a>\n<details><summary>&#128; \
                  &#x91;ok&#x92;</summary></details>";
        let doc = analyze(c1);
        assert_eq!(doc.images.len(), 1);
        assert_eq!(doc.images[0].src, "\u{20AC}.png");
        assert_eq!(doc.images[0].alt, "\u{2018}hi\u{2019}");
        assert_eq!(doc.images[0].link_href.as_deref(), Some("\u{20AC}"));
        assert_eq!(doc.details.len(), 1);
        assert_eq!(doc.details[0].summary, "\u{20AC} \u{2018}ok\u{2019}");

        // Repeated inline raw-text tags in blockquoted paragraphs and table
        // rows close cleanly without leaking suppression.
        let quoted_raw = "> x <script>y</script>\n> x <script>y</script>\n\n![ok](a.png)";
        let doc = analyze(quoted_raw);
        assert!(!doc.is_image_suppressed(quoted_raw.find("![ok]").unwrap()));

        let table_raw = "| <script>y</script> <script>z</script> |\n| --- |\n\n![ok](a.png)";
        let doc = analyze_with_options(table_raw, Options::gfm());
        assert!(!doc.is_image_suppressed(table_raw.find("![ok]").unwrap()));
    }

    #[test]
    fn html5_script_escape_dup_attrs_and_header_comments() {
        // Single-block `<script>` escape states still work via `html5gum`,
        // while cross-block `<script>` closes on the first `</script>`.
        let single_block_script =
            "<div>\n<script><!--<script>\n</script> <img src=hidden>\n</script>\n<img src=shown>";
        let doc = analyze(single_block_script);
        assert_eq!(doc.images.len(), 1);
        assert_eq!(doc.images[0].src, "shown");

        // Self-closing raw-text start tags still suppress following content.
        let self_closing_script = "<div><script/><img src=hidden></script><img src=shown>";
        let doc = analyze(self_closing_script);
        assert_eq!(doc.images.len(), 1);
        assert_eq!(doc.images[0].src, "shown");
        assert!(doc.is_image_suppressed(self_closing_script.find("hidden").unwrap()));

        // Duplicate HTML attributes are discarded even when the first
        // occurrence has no value, an empty value, or an invalid dimension;
        // empty/whitespace-only `src` values produce no image.
        let dup_attrs = concat!(
            "<div>\n",
            "<a href=\"\" href=\"y\"><img src=x></a>\n",
            "<img src src=ignored>\n",
            "<img src=\"\">\n",
            "<img src=\"  \">\n",
            "<img src=\"\" src=\"ignored.png\">\n",
            "<img width=\"bad\" width=\"100\" alt alt=\"second\" src=\"ok.png\">\n",
            "</div>"
        );
        let doc = analyze(dup_attrs);
        assert_eq!(doc.images.len(), 2);
        assert_eq!(doc.images[0].src, "x");
        assert!(doc.images[0].link_href.is_none());
        assert_eq!(doc.images[1].src, "ok.png");
        assert_eq!(doc.images[1].size.width, None);
        assert_eq!(doc.images[1].alt, "");

        // Blockquoted `<details>` blocks (including nested blockquotes and
        // header comments) are preserved while literal `>` lines at depth 0
        // remain rejected.
        let quoted_details =
            "> <details>\n> <!-- note -->\n> <summary>Foo</summary>\n> body\n> </details>";
        let doc = analyze(quoted_details);
        assert_eq!(doc.details.len(), 1);
        assert_eq!(doc.details[0].summary, "Foo");
        assert!(doc.details[0].header.is_some());
        assert!(doc.details[0].footer.is_some());

        let nested_quoted_details =
            "> > <details>\n> > <summary>Bar</summary>\n> > body\n> > </details>";
        let doc = analyze(nested_quoted_details);
        assert_eq!(doc.details.len(), 1);
        assert_eq!(doc.details[0].summary, "Bar");
        assert!(doc.details[0].header.is_some());
        assert!(doc.details[0].footer.is_some());

        let literal_gt_details =
            "<div>\n> <details>\n> <summary>No</summary>\n> </details>\n</div>";
        let doc = analyze(literal_gt_details);
        assert!(doc.details.is_empty());

        let literal_gt_between = "<details>\n>\n<summary>Late</summary>\n</details>";
        let doc = analyze(literal_gt_between);
        assert_eq!(doc.details.len(), 1);
        assert_eq!(doc.details[0].summary, "Details");

        // Blockquotes nested inside indented list items (including nested
        // quote-in-list-in-quote and blank quoted lines before `<summary>`)
        // preserve collapsible `<details>` blocks, while extra literal `>`
        // inside a blockquote stays rejected.
        for (src, expected_summary) in
            [
                (
                    "10. item\n\n    > <details>\n    > <summary>Label</summary>\n    > body\n    \
                     > </details>",
                    "Label",
                ),
                (
                    "> 10. item\n>\n>     > <details>\n>     > <!-- note -->\n>     > \
                     <summary>Nested</summary>\n>     > body\n>     > </details>",
                    "Nested",
                ),
                (
                    "10. item\n\n    > <details>\n    >\n    > <summary>Blank</summary>\n    > \
                     body\n    > </details>",
                    "Blank",
                ),
                (
                    "> <details>\n> >\n> <summary>Late</summary>\n> </details>",
                    "Details",
                ),
            ]
        {
            let doc = analyze(src);
            assert_eq!(doc.details.len(), 1, "src: {src:?}");
            assert_eq!(doc.details[0].summary, expected_summary, "src: {src:?}");
            assert!(doc.details[0].header.is_some(), "src: {src:?}");
            assert!(doc.details[0].footer.is_some(), "src: {src:?}");
        }

        // Adjacent comments and raw-text elements before `<summary>` are not
        // merged into a single comment range, while adjacent real comments are
        // accepted.
        let comment_plus_style = concat!(
            "<details>\n",
            "<!--note--><style>important</style>\n",
            "<summary>Late</summary>\n",
            "body\n",
            "</details>"
        );
        let doc = analyze(comment_plus_style);
        assert_eq!(doc.details.len(), 1);
        assert_eq!(doc.details[0].summary, "Details");

        let two_comments = "<details>\n<!--a--><!--b-->\n<summary>Ok</summary>\n</details>";
        let doc = analyze(two_comments);
        assert_eq!(doc.details.len(), 1);
        assert_eq!(doc.details[0].summary, "Ok");

        // Nested `<summary>` inside `<code>` stays balanced so the inner
        // `</summary>` does not prematurely terminate the outer summary or
        // drop trailing spellcheckable summary text.
        let nested_summary =
            "<details><summary>One <code><summary>nested</summary></code> Two</summary></details>";
        let doc = analyze(nested_summary);
        assert_eq!(doc.details.len(), 1);
        assert_eq!(doc.details[0].summary, "One nested Two");
        let summary_pieces: Vec<&str> = doc
            .summary_text
            .iter()
            .map(|r| r.slice(nested_summary))
            .collect();
        assert_eq!(summary_pieces, vec!["One ", " Two"]);
    }

    #[test]
    fn analyzes_inline_styles_links_headings_rules_and_kbd_spell_suppression() {
        let src = concat!(
            "<h1 id=\"intro\">Title <b>bold</b></h1>\n\n",
            "Inline <b class=\"x\">b</b> <strong>s</strong> <i>i</i> <em>e</em> ",
            "<s>s</s> <del>d</del> <strike>k</strike> <u>u</u> <ins>n</ins> ",
            "<mark>m</mark> <code>c</code> <kbd>Ctrl</kbd> <tt>t</tt> <samp>out</samp> ",
            "<SUP>2</SuP> <sub>i</sub> ",
            "<a href=\"https://example.com?a=1&amp;b=2\">link</a>\n\n",
            "<hr class=\"sep\">\n\n",
            "> <h2 id=\" spaced \">Quoted</h2>\n\n",
            "| <b>cell1</b> | <a href=\"#intro\">cell2</a> | <b>open | close</b> |\n",
            "| --- | --- | --- | --- |\n",
            "| <i>bad</strong> | <b><i>cross</b></i> | <sup>a<sup>b</sup></sup> | <kbd>x</kbd> \
             |\n\n",
            "# Heading <sup>2</sup> <h1>ignored</h1> <hr>\n\n",
            "<!-- <b>commented</b> <hr> <h3>no</h3> -->\n",
            "<script><b>raw</b> <hr></script>\n",
            "![<b>alt</b>](a.png)\n",
            "<a href=\"outer\"><a>inner</a></a>\n",
            "<a href=\"first\"><a href=\"second\">ok</a></a>\n",
            "<b>unclosed"
        );
        let doc = analyze(src);

        // Headings: h1 with id and quoted h2 (excluding heading inside `# ...`
        // and inside comments).
        assert_eq!(doc.headings.len(), 2);
        assert_eq!(doc.headings[0].level, HeadingLevel::H1);
        assert_eq!(doc.headings[0].id.as_deref(), Some("intro"));
        assert_eq!(doc.headings[0].open_tag.slice(src), "<h1 id=\"intro\">");
        assert_eq!(doc.headings[0].close_tag.slice(src), "</h1>");
        assert_eq!(doc.headings[1].level, HeadingLevel::H2);
        assert_eq!(doc.headings[1].id.as_deref(), Some(" spaced "));
        assert_eq!(
            doc.headings[1].range.slice(src),
            "<h2 id=\" spaced \">Quoted</h2>"
        );

        // Rules: only the top-level `<hr class="sep">` (not inside `# ...`,
        // comments, or `<script>`).
        assert_eq!(doc.rules.len(), 1);
        assert_eq!(doc.rules[0].range.slice(src), "<hr class=\"sep\">");

        // Links: paragraph link, table cell link, and innermost `<a
        // href="second">` (excluding `<a href="outer"><a>inner</a></a>`).
        let links: Vec<(&str, &str)> = doc
            .links
            .iter()
            .map(|l| (l.range.slice(src), l.href.as_ref()))
            .collect();
        assert_eq!(
            links,
            vec![
                (
                    "<a href=\"https://example.com?a=1&amp;b=2\">link</a>",
                    "https://example.com?a=1&b=2"
                ),
                ("<a href=\"#intro\">cell2</a>", "#intro"),
                ("<a href=\"second\">ok</a>", "second"),
            ]
        );

        // Inline styles: GitHub-allowed tag kinds (excluding sanitized `<u>`),
        // outer-before-inner order, table cell isolation, mismatched close
        // unwinding, and unclosed tags excluded.
        let styles: Vec<(HtmlInlineKind, &str)> = doc
            .inline_styles
            .iter()
            .map(|s| (s.kind, s.range.slice(src)))
            .collect();
        assert_eq!(
            styles,
            vec![
                (HtmlInlineKind::Bold, "<b>bold</b>"),
                (HtmlInlineKind::Bold, "<b class=\"x\">b</b>"),
                (HtmlInlineKind::Bold, "<strong>s</strong>"),
                (HtmlInlineKind::Italic, "<i>i</i>"),
                (HtmlInlineKind::Italic, "<em>e</em>"),
                (HtmlInlineKind::Strikethrough, "<s>s</s>"),
                (HtmlInlineKind::Strikethrough, "<del>d</del>"),
                (HtmlInlineKind::Strikethrough, "<strike>k</strike>"),
                (HtmlInlineKind::Underline, "<ins>n</ins>"),
                (HtmlInlineKind::Highlight, "<mark>m</mark>"),
                (HtmlInlineKind::Code, "<code>c</code>"),
                (HtmlInlineKind::Code, "<kbd>Ctrl</kbd>"),
                (HtmlInlineKind::Code, "<tt>t</tt>"),
                (HtmlInlineKind::Code, "<samp>out</samp>"),
                (HtmlInlineKind::Superscript, "<SUP>2</SuP>"),
                (HtmlInlineKind::Subscript, "<sub>i</sub>"),
                (HtmlInlineKind::Bold, "<b>cell1</b>"),
                (HtmlInlineKind::Bold, "<b><i>cross</b>"),
                (HtmlInlineKind::Superscript, "<sup>a<sup>b</sup></sup>"),
                (HtmlInlineKind::Superscript, "<sup>b</sup>"),
                (HtmlInlineKind::Code, "<kbd>x</kbd>"),
                (HtmlInlineKind::Superscript, "<sup>2</sup>"),
            ]
        );

        // `<kbd>`, `<tt>`, and `<samp>` suppress spellchecking just like
        // `<code>`.
        assert!(doc.is_spell_suppressed(src.find("Ctrl").unwrap()));
        assert!(doc.is_spell_suppressed(src.find("<tt>t</tt>").unwrap() + 4));
        assert!(doc.is_spell_suppressed(src.find("out").unwrap()));
        assert!(!doc.is_spell_suppressed(src.find("Inline").unwrap()));

        // Cross-block unclosed `<kbd>` suppresses spellcheck across blocks,
        // while `</code>` does not close `<kbd>`.
        let cross_kbd = "<kbd>start\n\n</code>\n\nstill\n\n</kbd>\n\nafter";
        let kdoc = analyze(cross_kbd);
        assert!(kdoc.is_spell_suppressed(cross_kbd.find("still").unwrap()));
        assert!(!kdoc.is_spell_suppressed(cross_kbd.find("after").unwrap()));

        // Pathological unmatched closing tags reject in O(1) without quadratic
        // stack scans.
        let mut many_unmatched = String::with_capacity(7 * 2_000);
        for _ in 0..2_000 {
            many_unmatched.push_str("<b>");
        }
        for _ in 0..2_000 {
            many_unmatched.push_str("</i>");
        }
        many_unmatched.push_str("</b>");
        let mdoc = analyze(&many_unmatched);
        assert_eq!(mdoc.inline_styles.len(), 1);
        assert_eq!(mdoc.inline_styles[0].kind, HtmlInlineKind::Bold);
    }

    #[test]
    fn extracts_html_block_entities_heading_text_and_standalone_lines() {
        let src = concat!(
            "<h2>_config_</h2>\n",
            "<h2>Research &amp; Development</h2>\n",
            "<h3>Hello<!-- c --> &amp; <br>World</h3>\n",
            "<p>Caf&eacute; <a href=\"https://example.com?a=1&amp;b=2\">link &lt;ok&gt;</a></p>\n",
            "<!-- &amp; in comment -->\n",
            "<script>let x = '&amp;';</script>\n",
            "<hr class=\"s\">\n",
            "\n",
            "> <h2>First\n",
            "> Second</h2>\n",
            "\n",
            "> <h1>Quoted</h1>\n",
            "\n",
            "> <hr>\n",
            "\n",
            "prefix <h2>**bold** &amp; <i>ital</i></h2> &amp;\n",
            "<div>inline <hr> tail</div>\n",
        );
        let doc = analyze(src);

        // Heading text: literal Markdown preserved in HtmlBlock, interpreted in
        // Paragraph; comments stripped, `<br>` -> space, entities decoded,
        // blockquote prefixes stripped, standalone_line set only for full
        // single-line HtmlBlock headings.
        let heading_summary: Vec<(&str, bool)> = doc
            .headings
            .iter()
            .map(|h| (h.text.as_str(), h.standalone_line.is_some()))
            .collect();
        assert_eq!(
            heading_summary,
            vec![
                ("_config_", true),
                ("Research & Development", true),
                ("Hello & World", true),
                ("First Second", false),
                ("Quoted", true),
                ("bold & ital", false),
            ]
        );
        assert_eq!(
            crate::heading_anchor_from_text(&doc.headings[0].text),
            "_config_"
        );
        assert_eq!(
            crate::heading_anchor_from_text(&doc.headings[1].text),
            "research--development"
        );

        // Rules: standalone in top-level and blockquote, None when sharing a
        // line with sibling content.
        let rule_standalone: Vec<(&str, bool)> = doc
            .rules
            .iter()
            .map(|r| (r.range.slice(src), r.standalone_line.is_some()))
            .collect();
        assert_eq!(
            rule_standalone,
            vec![("<hr class=\"s\">", true), ("<hr>", true), ("<hr>", false),]
        );

        // Entities: only unsuppressed HtmlBlock text entities (never
        // attributes, comments, script bodies, or paragraph text handled by
        // InlineKind::Entity).
        let entities: Vec<(&str, &str)> = doc
            .entities
            .iter()
            .map(|e| (e.range.slice(src), e.decoded.as_str()))
            .collect();
        assert_eq!(
            entities,
            vec![
                ("&amp;", "&"),
                ("&amp;", "&"),
                ("&eacute;", "\u{00E9}"),
                ("&lt;", "<"),
                ("&gt;", ">"),
            ]
        );

        // HTML5 numeric character references match html5gum heading text:
        // Windows-1252 C1 remapping, leading zeros, NUL/surrogate/overflow ->
        // U+FFFD, and rejection of unknown names with legacy prefixes.
        let html5_refs = "<h2>&#128; &#00000065; &#x0; &#xD800; &#9999999999; &notanentity;</h2>";
        let h5_doc = analyze(html5_refs);
        assert_eq!(
            h5_doc.headings[0].text,
            "\u{20AC} A \u{FFFD} \u{FFFD} \u{FFFD} \u{00AC}anentity;"
        );
        let h5_ents: Vec<(&str, &str)> = h5_doc
            .entities
            .iter()
            .map(|e| (e.range.slice(html5_refs), e.decoded.as_str()))
            .collect();
        assert_eq!(
            h5_ents,
            vec![
                ("&#128;", "\u{20AC}"),
                ("&#00000065;", "A"),
                ("&#x0;", "\u{FFFD}"),
                ("&#xD800;", "\u{FFFD}"),
                ("&#9999999999;", "\u{FFFD}"),
            ]
        );
        // Verify full C1 range matches html5gum directly.
        for cp in 0u32..=0xA0 {
            let sample = format!("<h1>&#{cp};</h1>");
            let sdoc = analyze(&sample);
            assert_eq!(sdoc.entities.len(), 1);
            if !sdoc.entities[0]
                .decoded
                .chars()
                .all(|c| c.is_control() || c.is_whitespace())
            {
                assert_eq!(sdoc.headings[0].text, sdoc.entities[0].decoded);
            }
        }

        // Many inline HTML headings nested inside deep Markdown emphasis scale
        // linearly in a single traversal.
        let depth = 1_000;
        let mut many_headings = String::from("prefix ");
        for _ in 0..depth {
            many_headings.push_str("*a ");
        }
        for _ in 0..depth {
            many_headings.push_str("<h1><i>x</i></h1>");
        }
        for _ in 0..depth {
            many_headings.push_str(" a*");
        }
        let mh_doc = analyze(&many_headings);
        assert_eq!(mh_doc.headings.len(), depth);
        assert_eq!(mh_doc.headings[0].text, "x");
        assert_eq!(mh_doc.headings[depth - 1].text, "x");

        // Form-feed whitespace around standalone headings and `<hr>` is
        // accepted as ASCII HTML whitespace.
        let ff_doc_src = "<div>\n\x0C<h1>Title</h1>\n<hr>\x0C\n</div>\n";
        let ff_doc = analyze(ff_doc_src);
        assert_eq!(ff_doc.headings.len(), 1);
        assert!(ff_doc.headings[0].standalone_line.is_some());
        assert_eq!(ff_doc.rules.len(), 1);
        assert!(ff_doc.rules[0].standalone_line.is_some());

        // Many `<hr>` tags on one HTML block line reject standalone status in
        // O(1) per element without rescanning the full line.
        let many_hr = format!("{}{}", "   ", "<hr>".repeat(4_000));
        let hr_doc = analyze(&many_hr);
        assert_eq!(hr_doc.rules.len(), 4_000);
        assert!(hr_doc.rules.iter().all(|r| r.standalone_line.is_none()));
    }

    #[test]
    fn parses_html_colors_alignment_containers_breaks_and_inline_styles() {
        // Color parser: #rgb, #rrggbb, and CSS named colors via palette.
        assert_eq!(parse_html_color("#f0a"), Some(HtmlColor::new(255, 0, 170)));
        assert_eq!(
            parse_html_color("#1e1e2e"),
            Some(HtmlColor::new(0x1e, 0x1e, 0x2e))
        );
        assert_eq!(parse_html_color("red"), Some(HtmlColor::new(255, 0, 0)));
        assert_eq!(
            parse_html_color("RebeccaPurple"),
            Some(HtmlColor::new(102, 51, 153))
        );
        assert_eq!(
            parse_html_color("CornflowerBlue"),
            Some(HtmlColor::new(100, 149, 237))
        );
        assert_eq!(
            parse_html_color("lightgray"),
            Some(HtmlColor::new(211, 211, 211))
        );
        assert_eq!(
            parse_html_color("lightgrey"),
            Some(HtmlColor::new(211, 211, 211))
        );
        assert_eq!(parse_html_color("transparent"), None);
        assert_eq!(parse_html_color("not-a-color"), None);
        assert_eq!(parse_html_color("ff0000"), None);
        assert_eq!(parse_html_color("#éa"), None);
        assert_eq!(parse_html_color("#ééé"), None);
        assert_eq!(parse_html_color("#1234"), None);
        assert_eq!(parse_html_color("#12345"), None);
        assert_eq!(parse_html_color("#12345678"), None);

        // Alignment parser.
        assert_eq!(parse_html_align("left"), Some(HtmlAlign::Left));
        assert_eq!(parse_html_align(" Center "), Some(HtmlAlign::Center));
        assert_eq!(parse_html_align("RIGHT"), Some(HtmlAlign::Right));
        assert_eq!(parse_html_align("justify"), None);

        // GitHub-allowed containers, headings, links, images, inline phrasing,
        // and <br> across HTML blocks, paragraphs, and tables. Tags and
        // attributes that GitHub sanitizes (<center>, <font>, <u>, <section>,
        // <article>, <header>, <footer>, <main>, <aside>, bgcolor, style) are
        // ignored so they remain plain text.
        let src = concat!(
            "<p align=\"center\" color=\"#89b4fa\" bgcolor=\"#1e1e2e\">\n",
            "  <h1 align=\"right\" color=\"red\">Title</h1>\n",
            "  <img src=\"logo.png\" align=\"center\" />\n",
            "  <br>\n",
            "  <font color=\"gold\">Gold</font> and <small color=\"gold\">Note</small>\n",
            "</p>\n\n",
            "<center>Centered</center>\n",
            "<section align=\"center\">Ignored section</section>\n",
            "<article>Ignored</article><header>H</header><footer>F</footer>",
            "<main>M</main><aside>A</aside>\n\n",
            "<figure align=\"center\">\n",
            "  <figcaption align=\"right\">Caption</figcaption>\n",
            "</figure>\n\n",
            "<div align=\"center\">\n\n",
            "# Markdown Heading\n\n",
            "Para <span color=\"#0a141e\" bgcolor=\"yellow\" style=\"color: red\">hi</span>",
            "<br/>next\n",
            "Trail<br>\n\n",
            "| A<br>B | <a href=\"https://example.com\" color=\"cyan\">link</a> |\n",
            "| --- | --- |\n",
            "| 1 | 2 |\n\n",
            "</div>\n",
            "<!-- <br> <div align=\"center\">ignored</div> -->\n",
        );
        let doc = analyze(src);

        assert_eq!(doc.containers.len(), 4);
        assert_eq!(doc.containers[0].kind, HtmlContainerKind::Paragraph);
        assert_eq!(doc.containers[0].style.align, Some(HtmlAlign::Center));
        assert_eq!(
            doc.containers[0].style.color,
            Some(HtmlColor::new(0x89, 0xb4, 0xfa))
        );
        assert!(doc.containers[0].open_standalone_line.is_some());
        assert!(doc.containers[0].close_standalone_line.is_some());
        assert!(doc.containers[0].align_range.is_some());
        assert!(!doc.containers[0].tags_have_line_break);

        assert_eq!(doc.containers[1].kind, HtmlContainerKind::Figure);
        assert_eq!(doc.containers[1].style.align, Some(HtmlAlign::Center));
        assert!(doc.containers[1].open_standalone_line.is_some());
        assert!(doc.containers[1].close_standalone_line.is_some());

        assert_eq!(doc.containers[2].kind, HtmlContainerKind::Figcaption);
        assert_eq!(doc.containers[2].style.align, Some(HtmlAlign::Right));
        assert!(doc.containers[2].open_standalone_line.is_none());
        assert!(doc.containers[2].align_range.is_some());

        assert_eq!(doc.containers[3].kind, HtmlContainerKind::Div);
        assert_eq!(doc.containers[3].style.align, Some(HtmlAlign::Center));
        assert!(doc.containers[3].open_standalone_line.is_some());
        assert!(doc.containers[3].close_standalone_line.is_some());

        assert_eq!(doc.headings.len(), 1);
        assert_eq!(doc.headings[0].style.align, Some(HtmlAlign::Right));
        assert_eq!(doc.headings[0].style.color, Some(HtmlColor::new(255, 0, 0)));

        assert_eq!(doc.images.len(), 1);
        assert_eq!(doc.images[0].align, Some(HtmlAlign::Center));

        assert_eq!(doc.links.len(), 1);
        assert_eq!(doc.links[0].style.color, Some(HtmlColor::new(0, 255, 255)));

        // Four unsuppressed <br> tags: standalone in HtmlBlock, mid-line in
        // Paragraph, trailing at line end in Paragraph, and inside a GFM table
        // cell (commented <br> excluded).
        assert_eq!(doc.breaks.len(), 4);
        assert!(matches!(
            doc.breaks[0].placement,
            HtmlBreakPlacement::StandaloneLine(_)
        ));
        assert_eq!(doc.breaks[1].placement, HtmlBreakPlacement::Inline);
        assert_eq!(doc.breaks[2].placement, HtmlBreakPlacement::LineEnd);
        assert_eq!(doc.breaks[3].placement, HtmlBreakPlacement::Inline);

        // `<font>` is ignored; only `<small>` and `<span>` are parsed.
        let styled: Vec<(HtmlInlineKind, HtmlStyleAttrs)> = doc
            .inline_styles
            .iter()
            .map(|s| (s.kind, s.style))
            .collect();
        assert_eq!(
            styled,
            vec![
                (
                    HtmlInlineKind::Small,
                    HtmlStyleAttrs {
                        align: None,
                        color: Some(HtmlColor::new(255, 215, 0)),
                    }
                ),
                (
                    HtmlInlineKind::Span,
                    HtmlStyleAttrs {
                        align: None,
                        color: Some(HtmlColor::new(10, 20, 30)),
                    }
                ),
            ]
        );

        // Pathological unmatched closing container tags stay O(N).
        let mut unmatched = String::with_capacity(10 * 2_000);
        for _ in 0..2_000 {
            unmatched.push_str("<div>");
        }
        for _ in 0..2_000 {
            unmatched.push_str("</figure>");
        }
        unmatched.push_str("</div>");
        let udoc = analyze(&unmatched);
        assert_eq!(udoc.containers.len(), 1);
        assert_eq!(udoc.containers[0].kind, HtmlContainerKind::Div);

        // `DocumentTree::leading_html_container_bounds` returns the byte range
        // of the first visible source line when the document starts with
        // hideable containers (nested standalone tags and/or indented
        // mixed-line containers) and stays `None` otherwise.
        let opts = crate::Options::default();
        let plain_tree = crate::DocumentTree::from_str("before\n<div>\nHi\n</div>", opts);
        assert_eq!(plain_tree.leading_html_container_bounds(), None);

        let empty_top = crate::DocumentTree::from_str("<div>\n</div>\n<p>\nHi\n</p>", opts);
        assert_eq!(empty_top.leading_html_container_bounds(), None);

        let inline_only = crate::DocumentTree::from_str("  <p>Hi</p>\nafter", opts);
        assert_eq!(inline_only.leading_html_container_bounds(), None);

        let nested_src = "<div>\n<p>\n  <figure>Hi\n</figure>\n</p>\n</div>\n<div>\nlater\n</div>";
        let nested_top = crate::DocumentTree::from_str(nested_src, opts);
        let (content_start, first_line_end) = nested_top
            .leading_html_container_bounds()
            .expect("nested leading containers");
        assert_eq!(&nested_src[content_start..first_line_end], "  <figure>Hi");

        let indented_src = "  <p>Hi\n</p>\nafter";
        let indented_top = crate::DocumentTree::from_str(indented_src, opts);
        let (ind_start, ind_end) = indented_top
            .leading_html_container_bounds()
            .expect("indented leading mixed-line container");
        assert_eq!(&indented_src[ind_start..ind_end], "  <p>Hi");

        // A combining mark attached to the closing tag prevents hiding `<p>`,
        // so `<p>` itself becomes the first visible source line under `<div>`.
        let combining_src = "<div>\n<p>\nx</p>\u{0301}\n</div>";
        let combining_top = crate::DocumentTree::from_str(combining_src, opts);
        let (comb_start, comb_end) = combining_top
            .leading_html_container_bounds()
            .expect("outer leading container above rejected inner container");
        assert_eq!(&combining_src[comb_start..comb_end], "<p>");
    }
}
