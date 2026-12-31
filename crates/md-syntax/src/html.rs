//! Limited HTML analyzer for Markdown editors and renderers.
//!
//! CommonMark leaves HTML blocks and inline HTML as raw text spans. This module
//! extracts the subset of HTML structure needed for rich Markdown rendering and
//! editing via [`analyze_html`]:
//! - `<img ...>` tags (source URL, alt text, pixel/percent dimensions,
//!   alignment, and any enclosing `<a href="...">` destination).
//! - `<details>` / `<summary>` collapsible regions and spellcheckable
//!   `<summary>` text ranges.
//! - Common block containers (`<p>`, `<div>`, `<center>`, `<section>`,
//!   `<article>`, `<header>`, `<footer>`, `<main>`, `<aside>`, `<figure>`,
//!   `<figcaption>`), inline phrasing/styling tags (`<b>`, `<strong>`, `<i>`,
//!   `<em>`, `<s>`, `<del>`, `<strike>`, `<u>`, `<ins>`, `<mark>`, `<code>`,
//!   `<kbd>`, `<sup>`, `<sub>`, `<span>`, `<font>`, `<small>`), headings
//!   (`<h1>`-`<h6>`), links (`<a href="...">`), horizontal rules (`<hr>`), and
//!   line breaks (`<br>`), along with color and alignment presentation
//!   attributes (`align`, `color`, and `bgcolor`). Inline CSS `style`
//!   attributes are intentionally not parsed.
//! - Cross-block HTML suppression and wrapper intervals (`<!-- ... -->`,
//!   `<![CDATA[ ... ]]>`, raw-text elements like `<script>` / `<style>`,
//!   `<code>`, `<pre>`, `<a href="...">`, block containers, and `<details>` /
//!   `<summary>`).
//!
//! Deliberate scoping boundaries:
//! 1. Closing HTML tags (`</a>`, `</details>`, `</script>`, etc.) must complete
//!    within a single HTML block or inline HTML span. Malformed closing tags
//!    split across a blank line (`</details\n\n    >`) are not reassembled,
//!    matching split opening tags (`<img\n\n    src=x>`). Normal multiline
//!    closing tags inside one block (`</details\n  >`) remain supported.
//! 2. Only AST blocks (`HtmlBlock`, `Paragraph`, `Heading`, `Table`,
//!    `CodeBlock`, `LinkDefinition`) are inspected, not inter-block markers
//!    such as footnote definition labels (`[^label]:`).
//! 3. Strict CommonMark wrapper boundaries: active comments, CDATA sections,
//!    and raw-text elements can close inside fenced/indented code blocks and
//!    link definitions, but once suppression ends, code blocks (including
//!    4-space indented `    </a>` / `    </details>` after a blank line) and
//!    link definitions are never treated as live closing tags for outer HTML
//!    wrappers.
//! 4. When suppression ends inside a paragraph or heading, normal scanning
//!    resumes on `InlineHtml` nodes only; closing tags inside non-HTML Markdown
//!    syntax (such as link destinations or code spans) right after suppression
//!    ends do not close outer wrappers.
//! 5. Table-cell HTML attributes do not unescape GFM `\|` (images in tables are
//!    already excluded), and `LinkDefinition` suppression closing scans the raw
//!    definition range without stripping blockquote `>` prefixes.
//! 6. `<summary>` and HTML heading text extraction relies on normal HTML lexing
//!    for declarations inside HTML blocks; when HTML suppression ends mid-way
//!    inside a Markdown code or math span, the unsuppressed inner tail is
//!    sliced directly from the container-stripped source (without GFM table
//!    `\|` unescaping).
//! 7. Cross-block raw-text closing matches the first HTML5 `</tag>` end tag
//!    (matching CommonMark HTML Block Type 1) rather than preserving WHATWG
//!    `<script>` escaped/double-escaped comment sub-states (`<!--<script>`)
//!    across Markdown blocks. Within a single HTML block, `html5gum` still
//!    handles full `<script>` escape states.
//! 8. Processing instructions (`<? ... ?>`) stay opaque through `?>` within a
//!    single HTML block or inline HTML span (which includes CommonMark Type 3
//!    `<? ... ?>` HTML blocks across blank lines). Short `<?>` and unmatched
//!    `<?` without `?>` in the same block (such as `<pre>List<?> names;</pre>`
//!    or `<?` inside a blank-line-terminated Type 6 HTML block) fall back to
//!    HTML5 bogus-comment termination at `>` so generic syntax does not
//!    suppress the rest of the document.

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
pub use analyze::HtmlContainer;
pub use analyze::HtmlContainerKind;
pub use analyze::HtmlDocument;
pub use analyze::HtmlEntity;
pub use analyze::HtmlHeading;
pub use analyze::HtmlInlineKind;
pub use analyze::HtmlInlineStyle;
pub use analyze::HtmlLink;
pub use analyze::HtmlRule;
pub use analyze::analyze_html;
pub use attrs::HtmlDimension;
pub use attrs::HtmlImage;
pub use attrs::HtmlImageSize;
pub use details::HtmlDetailsBlock;
pub use style::HtmlAlign;
pub use style::HtmlColor;
pub use style::HtmlStyleAttrs;
pub use style::parse_html_align;
pub use style::parse_html_color;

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
    U = 7,
    Ins = 8,
    Mark = 9,
    Code = 10,
    Kbd = 11,
    Sup = 12,
    Sub = 13,
    Span = 14,
    Font = 15,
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
            b"u" => Some(Self::U),
            b"ins" => Some(Self::Ins),
            b"mark" => Some(Self::Mark),
            b"code" => Some(Self::Code),
            b"kbd" => Some(Self::Kbd),
            b"sup" => Some(Self::Sup),
            b"sub" => Some(Self::Sub),
            b"span" => Some(Self::Span),
            b"font" => Some(Self::Font),
            b"small" => Some(Self::Small),
            _ => None,
        }
    }

    fn kind(self) -> HtmlInlineKind {
        match self {
            Self::B | Self::Strong => HtmlInlineKind::Bold,
            Self::I | Self::Em => HtmlInlineKind::Italic,
            Self::S | Self::Del | Self::Strike => HtmlInlineKind::Strikethrough,
            Self::U | Self::Ins => HtmlInlineKind::Underline,
            Self::Mark => HtmlInlineKind::Highlight,
            Self::Code | Self::Kbd => HtmlInlineKind::Code,
            Self::Sup => HtmlInlineKind::Superscript,
            Self::Sub => HtmlInlineKind::Subscript,
            Self::Span | Self::Font => HtmlInlineKind::Span,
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
    open_epoch: usize,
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

#[derive(Clone, Copy, Debug)]
struct OpenSummaryFrame {
    details: usize,
    code: usize,
    kbd: usize,
    pre: usize,
}

/// Active HTML wrapper depths tracked by [`HtmlScanner`].
#[derive(Clone, Debug, Default)]
struct WrapperDepths {
    code: usize,
    kbd: usize,
    pre: usize,
    details: usize,
    /// Enclosing `(details, code, kbd, pre)` depths for each open `<summary>`
    /// element so closing `</details>`, `</code>`, `</kbd>`, or `</pre>`
    /// unwinds any unclosed `<summary>` opened inside it.
    summary_depths: Vec<OpenSummaryFrame>,
}

impl WrapperDepths {
    fn open_summary(&mut self) {
        self.summary_depths.push(OpenSummaryFrame {
            details: self.details,
            code: self.code,
            kbd: self.kbd,
            pre: self.pre,
        });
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
            .is_some_and(|frame| frame.details > self.details)
        {
            self.summary_depths.pop();
        }
        was_open
    }

    fn close_code(&mut self) {
        self.code = self.code.saturating_sub(1);
        while self
            .summary_depths
            .last()
            .is_some_and(|frame| frame.code > self.code)
        {
            self.summary_depths.pop();
        }
    }

    fn close_kbd(&mut self) {
        self.kbd = self.kbd.saturating_sub(1);
        while self
            .summary_depths
            .last()
            .is_some_and(|frame| frame.kbd > self.kbd)
        {
            self.summary_depths.pop();
        }
    }

    fn close_pre(&mut self) {
        self.pre = self.pre.saturating_sub(1);
        while self
            .summary_depths
            .last()
            .is_some_and(|frame| frame.pre > self.pre)
        {
            self.summary_depths.pop();
        }
    }

    fn has_open(&self) -> bool {
        self.code > 0
            || self.kbd > 0
            || self.pre > 0
            || self.details > 0
            || !self.summary_depths.is_empty()
    }
}

/// Returns true when `raw_name` (case-insensitive ASCII tag name) can open or
/// close cross-block HTML state (raw-text elements, block containers, `<a>`,
/// `<code>`, `<kbd>`, `<pre>`, `<details>`, or `<summary>`).
///
/// Single source of truth shared between `html/` and `doc_tree/green.rs`.
pub(crate) fn is_cross_block_tag_name(raw_name: &[u8]) -> bool {
    if raw_name.is_empty() || raw_name.len() > 10 {
        return false;
    }
    let mut lower = [0u8; 10];
    for (dst, &src) in lower.iter_mut().zip(raw_name.iter()) {
        *dst = src.to_ascii_lowercase();
    }
    let name = &lower[..raw_name.len()];
    matches!(
        name,
        b"a" | b"code" | b"kbd" | b"pre" | b"details" | b"summary"
    ) || HtmlContainerKind::from_lowercase_name(name).is_some()
        || lexer::RawTextTag::from_lowercase_name(name).is_some()
}

/// Compact cross-block state needed when scanning a purely local (Set B) HTML
/// leaf that contains no cross-block openers, closers, or suppression tokens.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct LocalEntryState {
    suppressed: bool,
    emit_summary_text: bool,
    active_link: Option<Arc<str>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CodeWrapper {
    Code,
    Kbd,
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
    top_block_epoch: usize,
    matched_cross_block_container: bool,
    saw_unmatched_container: bool,
    open_link: Option<(TextRange, Arc<str>, HtmlStyleAttrs)>,
    open_heading: Option<OpenHeading>,
    doc: HtmlDocument,
    details_tags: Vec<HtmlDetailsTag>,
    comment_ranges: Vec<TextRange>,
    /// External summary-text flag seeded when scanning a Set B leaf in
    /// isolation.
    external_summary_open: bool,
    /// External enclosing `<a href>` URL seeded when scanning a Set B leaf in
    /// isolation.
    external_link: Option<Arc<str>>,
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

    fn advance_top_block(&mut self) {
        self.top_block_epoch = self.top_block_epoch.saturating_add(1);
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
        self.sup_start.is_some()
            || self.wrappers.code > 0
            || self.wrappers.kbd > 0
            || self.wrappers.pre > 0
    }

    fn has_open_state(&self) -> bool {
        self.mode.is_suppressed() || self.active_link.is_some() || self.wrappers.has_open()
    }

    fn lex_mode(&self) -> LexMode {
        self.mode
    }

    fn local_entry_state(&self) -> LocalEntryState {
        if self.mode.is_suppressed() {
            return LocalEntryState {
                suppressed: true,
                emit_summary_text: false,
                active_link: None,
            };
        }
        LocalEntryState {
            suppressed: false,
            emit_summary_text: !self.wrappers.summary_depths.is_empty()
                && self.wrappers.code == 0
                && self.wrappers.kbd == 0
                && self.wrappers.pre == 0,
            active_link: self.active_link.as_ref().map(|(_, href)| Arc::clone(href)),
        }
    }

    fn set_local_entry_state(
        &mut self,
        state: &LocalEntryState,
    ) {
        self.external_summary_open = state.emit_summary_text;
        self.external_link = state.active_link.as_ref().map(Arc::clone);
    }

    fn clear_local_elements(&mut self) {
        self.inline_stack.clear();
        self.inline_counts = [0; InlineTagName::COUNT];
        self.open_link = None;
        self.open_heading = None;
    }

    fn break_delimiter_run(&mut self) {
        self.mode.break_delimiter_run();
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

    fn advance_suppression_raw(
        &mut self,
        text: &str,
        base: usize,
    ) -> Option<usize> {
        let consumed = self.advance_suppression_slice(text, SourceMap::Direct(base))?;
        Some(base + consumed)
    }

    fn advance_suppression_normalized(
        &mut self,
        norm: &NormalizedHtml<'_>,
    ) -> Option<usize> {
        let map = norm.source_map();
        let consumed = self.advance_suppression_slice(norm.as_str(), map)?;
        map.map_byte_end(consumed)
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
                        && (self.external_summary_open
                            || (!self.wrappers.summary_depths.is_empty()
                                && self.wrappers.code == 0
                                && self.wrappers.kbd == 0
                                && self.wrappers.pre == 0))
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
                                let style = extract_style_attrs(attrs, None);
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
                                self.active_link
                                    .as_ref()
                                    .map(|(_, href)| Arc::clone(href))
                                    .or_else(|| self.external_link.as_ref().map(Arc::clone)),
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
                        if let Some(mapped) = map.map_range(range) {
                            let standalone_line = html_lines
                                .and_then(|(src, lines)| standalone_html_line(src, lines, mapped));
                            self.doc.breaks.push(HtmlBreak {
                                range: mapped,
                                standalone_line,
                            });
                        }
                    } else if name == b"pre" {
                        self.on_code_wrapper_open(CodeWrapper::Pre, map.map_byte_end(range.end));
                    } else if let Some(container_kind) =
                        HtmlContainerKind::from_lowercase_name(name)
                    {
                        if collect_content && let Some(mapped) = map.map_range(range) {
                            let default_align = (container_kind == HtmlContainerKind::Center)
                                .then_some(HtmlAlign::Center);
                            let style = extract_style_attrs(attrs, default_align);
                            let open_standalone_line = html_lines.and_then(|(src, lines)| {
                                standalone_container_line(
                                    src,
                                    lines,
                                    mapped,
                                    self.quote_depth,
                                    self.bounds,
                                )
                            });
                            self.container_counts[container_kind.index()] += 1;
                            self.container_stack.push(OpenContainer {
                                kind: container_kind,
                                open_tag: mapped,
                                open_standalone_line,
                                open_epoch: self.top_block_epoch,
                                style,
                            });
                        }
                    } else if let Some(inline_tag) = InlineTagName::from_lowercase_name(name) {
                        if inline_tag == InlineTagName::Code {
                            self.on_code_wrapper_open(
                                CodeWrapper::Code,
                                map.map_byte_end(range.end),
                            );
                        } else if inline_tag == InlineTagName::Kbd {
                            self.on_code_wrapper_open(
                                CodeWrapper::Kbd,
                                map.map_byte_end(range.end),
                            );
                        }
                        if let Some(mapped) = map.map_range(range) {
                            let style = extract_style_attrs(attrs, None);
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
                            style: extract_style_attrs(attrs, None),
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
                        if collect_content {
                            if self.container_counts[container_kind.index()] > 0 {
                                while let Some(open) = self.container_stack.pop() {
                                    self.container_counts[open.kind.index()] -= 1;
                                    if open.kind == container_kind {
                                        if let Some(close_tag) = map.map_range(range)
                                            && open.open_tag.end() <= close_tag.start()
                                        {
                                            if open.open_epoch != self.top_block_epoch {
                                                self.matched_cross_block_container = true;
                                            }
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
                                                style: open.style,
                                            });
                                        }
                                        break;
                                    } else {
                                        self.saw_unmatched_container = true;
                                    }
                                }
                            } else {
                                self.saw_unmatched_container = true;
                            }
                        }
                    } else if let Some(inline_tag) = InlineTagName::from_lowercase_name(name) {
                        if inline_tag == InlineTagName::Code {
                            self.on_code_wrapper_close(
                                CodeWrapper::Code,
                                map.map_byte_start(range.start),
                            );
                        } else if inline_tag == InlineTagName::Kbd {
                            self.on_code_wrapper_close(
                                CodeWrapper::Kbd,
                                map.map_byte_start(range.start),
                            );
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
                                            inner_has_image_or_math: false,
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
        has_cross_block_html: bool,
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
        self.doc.has_cross_block_html = has_cross_block_html;
        self.doc.has_cross_block_container = self.matched_cross_block_container;
        self.doc.has_unmatched_container_tag =
            !self.container_stack.is_empty() || self.saw_unmatched_container;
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
    use std::borrow::Cow;

    use super::*;
    use crate::options::Options;
    use crate::source::TextSource;
    use crate::tree::parse;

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
        let tree = parse(src, Options::extended());
        let doc = analyze_html(&src, &tree.blocks);
        assert!(!doc.has_cross_block_html);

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
            let tree = parse(src, Options::extended());
            let doc = analyze_html(&src, &tree.blocks);
            assert_eq!(doc.images.len(), 1, "src: {src:?}");
            assert_eq!(doc.images[0].src, "pic.png");
            assert_eq!(doc.images[0].alt, "Quoted");
            assert!(doc.images[0].range.slice(src).starts_with("<img"));
            assert!(doc.images[0].range.slice(src).ends_with("alt=\"Quoted\">"));
        }

        // Multiline inline HTML inside a blockquote with raw-text close +
        // trailing `<img>` maps exact source range.
        let quoted_inline = "> text <textarea><!--</textarea>\n> <img src=\"b.png\"> -->";
        let tree = parse(quoted_inline, Options::extended());
        let doc = analyze_html(&quoted_inline, &tree.blocks);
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
        let tree = parse(three_space_close, Options::extended());
        let doc = analyze_html(&three_space_close, &tree.blocks);
        assert_eq!(doc.details.len(), 1);
        assert_eq!(doc.details[0].summary, "Foo");

        let four_space_code = "<details>\n<summary>Foo</summary>\n\n    </details>";
        let tree = parse(four_space_code, Options::extended());
        let doc = analyze_html(&four_space_code, &tree.blocks);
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
        let tree = parse(rich, Options::extended());
        let doc = analyze_html(&rich, &tree.blocks);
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
        let tree = parse(md_summary, Options::extended());
        let doc = analyze_html(&md_summary, &tree.blocks);
        assert_eq!(doc.details.len(), 1);
        assert_eq!(doc.details[0].summary, "Using <script> for local pages");

        // Literal `<` followed by whitespace inside `<summary>` preserves
        // spellcheck text and summary label.
        let lt_sum = "<details>\n<summary>count < limiit</summary>\nbody\n</details>";
        let tree = parse(lt_sum, Options::extended());
        let doc = analyze_html(&lt_sum, &tree.blocks);
        assert_eq!(doc.details.len(), 1);
        assert_eq!(doc.details[0].summary, "count < limiit");
        let combined_spell: String = doc.summary_text.iter().map(|r| r.slice(lt_sum)).collect();
        assert_eq!(combined_spell, "count < limiit");

        // Literal indented code `<!-- example -->` between `<details>` and
        // `<summary>` is not treated as an HTML comment in the header.
        let code_comment =
            "<details>\n\n    <!-- example -->\n\n<summary>Late</summary>\n</details>";
        let tree = parse(code_comment, Options::extended());
        let doc = analyze_html(&code_comment, &tree.blocks);
        assert_eq!(doc.details.len(), 1);
        assert_eq!(doc.details[0].summary, "Details");

        // Closing `</details>` unwinds unclosed `<summary>`, and nested
        // `<details>` inside unclosed `<summary>` keeps summaries disjoint.
        let unclosed_sum = "<details>\n<summary>Missing close\n</details>\n\n<div>Unrelated</div>";
        let tree = parse(unclosed_sum, Options::extended());
        let doc = analyze_html(&unclosed_sum, &tree.blocks);
        assert!(
            doc.summary_text
                .iter()
                .all(|r| !r.slice(unclosed_sum).contains("Unrelated"))
        );

        let nested_sum = "<details>\n<summary>\n<details>\n<summary>Inner</summary>\nbody\n</\
                          details>\n</summary>\n</details>";
        let tree = parse(nested_sum, Options::extended());
        let doc = analyze_html(&nested_sum, &tree.blocks);
        assert_eq!(doc.details.len(), 2);
        assert_eq!(doc.details[0].summary, "Details");
        assert_eq!(doc.details[1].summary, "Inner");

        // Details tags inside headings keep outer `<details>` balanced.
        let heading_det =
            "<details>\n\n# Title <details>\n\nFirst\n\n</details>\n\nSecond\n\n</details>";
        let tree = parse(heading_det, Options::extended());
        let doc = analyze_html(&heading_det, &tree.blocks);
        assert_eq!(doc.details.len(), 1);
        assert_eq!(doc.details[0].range, TextRange::new(0, heading_det.len()));
    }

    #[test]
    fn tracks_cross_block_suppression_wrappers_reconciliation_and_declarations() {
        // Cross-block comment suppresses images and text until `-->`, then
        // re-enables both afterward.
        let doc_src = "<div>\n<!--\n\n![hidden](a.png)\n\nfoo --> bar ![ok](b.png)";
        let tree = parse(doc_src, Options::extended());
        let doc = analyze_html(&doc_src, &tree.blocks);
        assert!(doc.has_cross_block_html);
        assert!(doc.is_image_suppressed(doc_src.find("![hidden]").unwrap()));
        assert!(doc.is_spell_suppressed(doc_src.find("foo").unwrap()));
        assert!(!doc.is_spell_suppressed(doc_src.find("bar").unwrap()));
        assert!(!doc.is_image_suppressed(doc_src.find("![ok]").unwrap()));

        // Strict CommonMark wrapper boundaries: cross-block `<a href="...">`
        // and `<pre>` close on live HTML closing tags, while indented code
        // blocks and link definitions never act as closing HTML wrappers (even
        // though active suppression can still close inside them).
        let strict_indent = "<a href=\"outer.md\"><pre>\n\n    </a></pre>\n\n![keep](a.png) \
                             text\n\n</pre></a>\n\n![after](b.png) plain";
        let tree = parse(strict_indent, Options::extended());
        let doc = analyze_html(&strict_indent, &tree.blocks);
        assert!(doc.has_cross_block_html);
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
        let tree = parse(strict_link_def, Options::extended());
        let doc = analyze_html(&strict_link_def, &tree.blocks);
        assert_eq!(
            doc.link_href_at(strict_link_def.find("![still]").unwrap())
                .map(Arc::as_ref),
            Some("#title")
        );
        assert!(
            doc.link_href_at(strict_link_def.find("![after]").unwrap())
                .is_none()
        );

        // Active suppression still closes inside indented code blocks and link
        // definitions without treating subsequent code as live closing HTML.
        for src in [
            "<div>\n<!--\n\n    -->\n\n![ok](a.png)",
            "<div>\n<!--\n\n[def]: /u \"-->\"\n\n![ok](a.png)",
        ] {
            let tree = parse(src, Options::extended());
            let doc = analyze_html(&src, &tree.blocks);
            assert!(
                !doc.is_image_suppressed(src.find("![ok]").unwrap()),
                "src: {src:?}"
            );
        }

        // `</code>` does not close `<pre>`.
        let code_vs_pre = "<div>\n<pre>\n\n</code>\n\nstill\n\n</pre>\n\nafter";
        let tree = parse(code_vs_pre, Options::extended());
        let doc = analyze_html(&code_vs_pre, &tree.blocks);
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
            let tree = parse(src, Options::extended());
            let doc = analyze_html(&src, &tree.blocks);
            let ok_pos = src.find("![ok]").unwrap();
            assert!(!doc.is_image_suppressed(ok_pos), "src: {src:?}");
        }

        // Visible text after closing suppression inside image alt or table cell
        // is not spell-suppressed.
        for src in [
            "before <textarea>![</textarea> visible](pic)",
            "<div>\n<!--\n\n![[x](-->) visible](a)",
            "<div>\n<!--\n\n| a\\|b --> visible |\n| --- |",
        ] {
            let tree = parse(src, Options::extended());
            let doc = analyze_html(&src, &tree.blocks);
            assert!(
                !doc.is_spell_suppressed(src.find("visible").unwrap()),
                "src: {src:?}"
            );
        }

        // HTML inside Markdown image alt text cannot open wrappers or suppress
        // later images.
        let isolated = "# ![<title> card](logo.png)\n\n![ok](real.png)";
        let tree = parse(isolated, Options::extended());
        let doc = analyze_html(&isolated, &tree.blocks);
        assert!(!doc.has_cross_block_html);
        assert!(!doc.is_image_suppressed(isolated.find("![ok]").unwrap()));

        // Parser-confirmed HTML declarations (`<!FOO <script>`) stay opaque
        // both standalone and inside larger HTML blocks, and short processing
        // instructions (`<?>`) do not swallow subsequent closing tags.
        for decl in [
            "pre <!FOO <script>\n\n![ok](x)",
            "<!FOO <script>\n\n![ok](x)",
            "<div>\n<!NOTE <script>\n</div>\n\n<img src=\"ok.png\">",
        ] {
            let tree = parse(decl, Options::extended());
            let doc = analyze_html(&decl, &tree.blocks);
            assert!(!doc.has_cross_block_html, "decl: {decl:?}");
            if let Some(pos) = decl.find("![ok]") {
                assert!(!doc.is_image_suppressed(pos), "decl: {decl:?}");
            } else {
                assert_eq!(doc.images.len(), 1, "decl: {decl:?}");
                assert_eq!(doc.images[0].src, "ok.png");
            }
        }

        let short_pi = "<pre>List<?> names;</pre>\n\nplain text";
        let tree = parse(short_pi, Options::extended());
        let doc = analyze_html(&short_pi, &tree.blocks);
        assert!(!doc.has_cross_block_html);
        assert!(!doc.is_spell_suppressed(short_pi.find("plain").unwrap()));

        // Multiple short `<?>` sequences in one block terminate immediately at
        // `>` without matching a later `<?>`'s `?>`.
        let multi_short_pi =
            "<pre>List<?> names;</pre><img src=x><pre>List<?> other;</pre>\n\nvisible";
        let tree = parse(multi_short_pi, Options::extended());
        let doc = analyze_html(&multi_short_pi, &tree.blocks);
        assert_eq!(doc.images.len(), 1);
        assert_eq!(doc.images[0].src, "x");
        assert!(!doc.is_spell_suppressed(multi_short_pi.find("visible").unwrap()));

        let multi_short_pi_details = concat!(
            "<details>\n<summary>List<?> A</summary>\n</details>\n",
            "<details>\n<summary>List<?> B</summary>\n</details>"
        );
        let tree = parse(multi_short_pi_details, Options::extended());
        let doc = analyze_html(&multi_short_pi_details, &tree.blocks);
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
            let tree = parse(quoted, Options::extended());
            let doc = analyze_html(&quoted, &tree.blocks);
            assert!(
                doc.is_image_suppressed(quoted.find("![hidden]").unwrap()),
                "quoted: {quoted:?}"
            );
        }

        // Unterminated `</details` at EOF does not close `<details>`, and
        // self-contained blockquoted wrappers do not set
        // `has_cross_block_html`.
        let unterm = "<details>\n</details";
        let tree = parse(unterm, Options::extended());
        let doc = analyze_html(&unterm, &tree.blocks);
        assert!(doc.details.is_empty());
        assert!(doc.has_cross_block_html);

        let self_contained = "> <a href='x'>\n>\n> ![yes](yes)\n>\n> </a>";
        let tree = parse(self_contained, Options::extended());
        let doc = analyze_html(&self_contained, &tree.blocks);
        assert!(!doc.has_cross_block_html);
        assert_eq!(
            doc.link_href_at(self_contained.find("![yes]").unwrap())
                .map(Arc::as_ref),
            Some("x")
        );
    }

    #[test]
    fn analyze_html_never_reads_outside_supplied_block_window() {
        struct BoundedSource<'a> {
            full: &'a str,
            bounds: TextRange,
        }

        impl TextSource for BoundedSource<'_> {
            fn byte_len(&self) -> usize {
                self.full.len()
            }

            fn byte_at(
                &self,
                index: usize,
            ) -> Option<u8> {
                assert!(
                    index >= self.bounds.start() && index < self.bounds.end(),
                    "byte_at({index}) escaped bounds {:?}",
                    self.bounds
                );
                self.full.as_bytes().get(index).copied()
            }

            fn slice_range(
                &self,
                range: TextRange,
            ) -> Cow<'_, str> {
                assert!(
                    range.start() >= self.bounds.start() && range.end() <= self.bounds.end(),
                    "slice_range({range:?}) escaped bounds {:?}",
                    self.bounds
                );
                Cow::Borrowed(range.slice(self.full))
            }
        }

        let summary_win = "<summary>text\n\nnext";
        let tree = parse(summary_win, Options::extended());
        let first_only = &tree.blocks[..1];
        let bounded = BoundedSource {
            full: summary_win,
            bounds: first_only[0].range,
        };
        let doc = analyze_html(&bounded, first_only);
        assert_eq!(doc.summary_text, vec![TextRange::new(9, 13)]);

        let det_win = "before\n\n<details>\n<summary>Hi</summary>\nbody\n</details>\n\nafter";
        let tree = parse(det_win, Options::extended());
        let det_slice = &tree.blocks[1..tree.blocks.len() - 1];
        let det_bounds = TextRange::new(
            det_slice.first().unwrap().range.start(),
            det_slice.last().unwrap().range.end(),
        );
        let bounded_det = BoundedSource {
            full: det_win,
            bounds: det_bounds,
        };
        let doc = analyze_html(&bounded_det, det_slice);
        assert_eq!(doc.details.len(), 1);
        assert_eq!(doc.details[0].summary, "Hi");
        assert!(doc.details[0].range.start() >= det_bounds.start());
        assert!(doc.details[0].range.end() <= det_bounds.end());

        // Standalone container blocks on non-initial lines must stay strictly
        // inside the supplied block bounds (including indented blockquotes and
        // list items).
        let div_win = "before\n\n<div>\nhi\n</div>\n\nafter";
        let div_tree = parse(div_win, Options::extended());
        let div_slice = &div_tree.blocks[1..2];
        let div_bounds = div_slice[0].range;
        let bounded_div = BoundedSource {
            full: div_win,
            bounds: div_bounds,
        };
        let div_doc = analyze_html(&bounded_div, div_slice);
        assert_eq!(div_doc.containers.len(), 1);
        assert_eq!(
            div_doc.containers[0].open_standalone_line,
            Some(TextRange::new(8, 13))
        );
        assert_eq!(
            div_doc.containers[0].close_standalone_line,
            Some(TextRange::new(17, 23))
        );

        let quoted_div = "before\n\n  > <div>\n  > hi\n  > </div>\n\nafter";
        let q_tree = parse(quoted_div, Options::extended());
        let q_slice = &q_tree.blocks[1..2];
        let q_bounds = q_slice[0].range;
        let bounded_q = BoundedSource {
            full: quoted_div,
            bounds: q_bounds,
        };
        let q_doc = analyze_html(&bounded_q, q_slice);
        assert_eq!(q_doc.containers.len(), 1);
        assert!(q_doc.containers[0].open_standalone_line.is_some());
        assert!(q_doc.containers[0].close_standalone_line.is_some());

        let list_div = "before\n\n- <div>\n  hi\n  </div>\n\nafter";
        let l_tree = parse(list_div, Options::extended());
        let l_slice = &l_tree.blocks[1..2];
        let l_bounds = l_slice[0].range;
        let bounded_l = BoundedSource {
            full: list_div,
            bounds: l_bounds,
        };
        let l_doc = analyze_html(&bounded_l, l_slice);
        assert_eq!(l_doc.containers.len(), 1);
        assert!(l_doc.containers[0].open_standalone_line.is_none());
        assert!(l_doc.containers[0].close_standalone_line.is_some());
    }

    #[test]
    fn handles_heading_attrs_summary_consistency_and_c1_entities() {
        // Heading attributes close active suppression without acting as live
        // HTML tags.
        let heading_attr = "<div>\n<!--\n\n# Heading {title=\"-->\"}\n\n![visible](x)";
        let tree = parse(heading_attr, Options::extended());
        let doc = analyze_html(&heading_attr, &tree.blocks);
        assert!(!doc.is_image_suppressed(heading_attr.find("![visible]").unwrap()));

        let attr_only = "<div>\n<!--\n\n# {title=\"-->\"}\n\n![visible](x)";
        let tree = parse(attr_only, Options::extended());
        let doc = analyze_html(&attr_only, &tree.blocks);
        assert!(!doc.is_image_suppressed(attr_only.find("![visible]").unwrap()));

        // Indented `</summary>` / `</details>` after a blank line is a
        // CommonMark indented code block, not a closing HTML tag, while live
        // closing tags after an indented code block still close the details
        // region and include the indented code line inside `<summary>`.
        let indented_only = "<details>\n<summary>Label\n\n    </summary>\n    Body\n    </details>";
        let tree = parse(indented_only, Options::extended());
        let doc = analyze_html(&indented_only, &tree.blocks);
        assert!(doc.details.is_empty());

        let indented_code_in_summary =
            "<details>\n<summary>Label\n\n    code\n\n</summary>\nBody\n</details>";
        let tree = parse(indented_code_in_summary, Options::extended());
        let doc = analyze_html(&indented_code_in_summary, &tree.blocks);
        assert_eq!(doc.details.len(), 1);
        assert_eq!(doc.details[0].summary, "Label code");

        // Summary labels reuse document suppression intervals: comments closed
        // inside link destinations expose trailing text, entities never join
        // non-contiguous delimiter fragments, line breaks around comments
        // preserve word boundaries while mid-word comments (including across a
        // blank line) do not add spaces, and HTML inside image descriptions
        // stays isolated.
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
                "<details>\n<summary>Al<!--\n\n-->pha</summary>\n</details>",
                "Alpha",
            ),
            (
                "<details>\n<summary>Alpha\n\n<!-- note -->Beta</summary>\n</details>",
                "Alpha Beta",
            ),
            (
                "<details>\n<summary>\n\n![<title> card](logo.png) \
                 visible\n\n</summary>\n</details>",
                "card visible",
            ),
            (
                "<details>\n<details>\n<summary>Inner</summary>\n</details>\n<summary>Late</\
                 summary>\n</details>",
                "Details",
            ),
        ] {
            let tree = parse(src, Options::extended());
            let doc = analyze_html(&src, &tree.blocks);
            assert!(!doc.details.is_empty(), "src: {src:?}");
            assert_eq!(doc.details[0].summary, expected, "src: {src:?}");
        }

        // Processing instructions (`<? ... ?>`) stay opaque through `?>` even
        // when containing `>` comparisons in inline HTML, HTML blocks, and
        // CommonMark Type 3 blocks spanning blank lines.
        let inline_pi = "before <?php if ($x > 0) echo \"<img src=x>\"; ?> after";
        let tree = parse(inline_pi, Options::extended());
        let doc = analyze_html(&inline_pi, &tree.blocks);
        assert!(doc.images.is_empty());

        let pi_with_script = "x <?foo > <script> ?> y <img src=ok>";
        let tree = parse(pi_with_script, Options::extended());
        let doc = analyze_html(&pi_with_script, &tree.blocks);
        assert_eq!(doc.images.len(), 1);
        assert_eq!(doc.images[0].src, "ok");
        assert!(!doc.has_cross_block_html);

        let block_pi = "<div>\n<?php if ($x > 0) echo \"<img src=x>\"; ?>\n<img src=y>";
        let tree = parse(block_pi, Options::extended());
        let doc = analyze_html(&block_pi, &tree.blocks);
        assert_eq!(doc.images.len(), 1);
        assert_eq!(doc.images[0].src, "y");

        let summary_pi =
            "<details>\n<summary>Hi <?php if ($x > 0) echo \"yes\"; ?> Bye</summary>\n</details>";
        let tree = parse(summary_pi, Options::extended());
        let doc = analyze_html(&summary_pi, &tree.blocks);
        assert_eq!(doc.details.len(), 1);
        assert_eq!(doc.details[0].summary, "Hi Bye");

        let type3_pi = "<?php if (x > 0)\n\n<img src=hidden>\n\n?>\n\n<img src=shown>";
        let tree = parse(type3_pi, Options::extended());
        let doc = analyze_html(&type3_pi, &tree.blocks);
        assert_eq!(doc.images.len(), 1);
        assert_eq!(doc.images[0].src, "shown");
        assert!(doc.is_image_suppressed(type3_pi.find("hidden").unwrap()));
        assert!(!doc.is_image_suppressed(type3_pi.find("shown").unwrap()));

        // Self-closing syntax on non-void HTML wrappers (`<a/>`, `<code/>`)
        // follows HTML semantics and still opens the wrapper.
        let self_closing_anchor = "<div><a href=\"target\" /><img src=x></a></div>";
        let tree = parse(self_closing_anchor, Options::extended());
        let doc = analyze_html(&self_closing_anchor, &tree.blocks);
        assert_eq!(doc.images.len(), 1);
        assert_eq!(doc.images[0].link_href.as_deref(), Some("target"));

        let self_closing_code = "<details><summary><code/>hello</code></summary></details>";
        let tree = parse(self_closing_code, Options::extended());
        let doc = analyze_html(&self_closing_code, &tree.blocks);
        assert!(doc.summary_text.is_empty());
        assert!(doc.is_spell_suppressed(self_closing_code.find("hello").unwrap()));

        // Closing `</pre>` or `</code>` unwinds any unclosed `<summary>` opened
        // inside it so subsequent non-summary HTML does not leak into
        // `summary_text`.
        let unclosed_summary_in_pre = "<pre><summary>unclosed</pre><p>afterpre</p>\n\n<details>\\
                                       n<summary>keep</summary>\nbody\n</details>";
        let tree = parse(unclosed_summary_in_pre, Options::extended());
        let doc = analyze_html(&unclosed_summary_in_pre, &tree.blocks);
        let summary_slices: Vec<&str> = doc
            .summary_text
            .iter()
            .map(|r| r.slice(unclosed_summary_in_pre))
            .collect();
        assert_eq!(summary_slices, vec!["keep"]);

        // Multiline raw-text closers spanning a fenced code opener and first
        // body line close active suppression cleanly.
        let fence_split = "pre <script>\n\n~~~ </script\n>\n~~~\n\n![ok](ok.png)";
        let tree = parse(fence_split, Options::extended());
        let doc = analyze_html(&fence_split, &tree.blocks);
        assert!(!doc.is_image_suppressed(fence_split.find("![ok]").unwrap()));

        // A new non-self-closing `<a>` without `href` ends any previous open
        // anchor, mixed-case `Px` dimensions parse cleanly, and footnote
        // references are omitted from Markdown summary labels.
        let reset_a = "<a href=\"one\">text<a id=\"two\"><img src=\"pic.png\" width=\"320Px\"></a>";
        let tree = parse(reset_a, Options::extended());
        let doc = analyze_html(&reset_a, &tree.blocks);
        assert_eq!(doc.images.len(), 1);
        assert!(doc.images[0].link_href.is_none());
        assert_eq!(doc.images[0].size.width, Some(HtmlDimension::Pixels(320)));

        let fn_sum =
            "<details>\n<summary>\n\nTitle[^a]\n\n</summary>\n</details>\n\n[^a]: Explanation";
        let tree = parse(fn_sum, Options::extended());
        let doc = analyze_html(&fn_sum, &tree.blocks);
        assert_eq!(doc.details.len(), 1);
        assert_eq!(doc.details[0].summary, "Title");

        // HTML5 C1 control numeric character reference remapping
        // (Windows-1252).
        let c1 = "<a href='&#128;'><img src='&#128;.png' \
                  alt='&#x91;hi&#x92;'></a>\n<details><summary>&#128; \
                  &#x91;ok&#x92;</summary></details>";
        let tree = parse(c1, Options::extended());
        let doc = analyze_html(&c1, &tree.blocks);
        assert_eq!(doc.images.len(), 1);
        assert_eq!(doc.images[0].src, "\u{20AC}.png");
        assert_eq!(doc.images[0].alt, "\u{2018}hi\u{2019}");
        assert_eq!(doc.images[0].link_href.as_deref(), Some("\u{20AC}"));
        assert_eq!(doc.details.len(), 1);
        assert_eq!(doc.details[0].summary, "\u{20AC} \u{2018}ok\u{2019}");

        // Repeated inline raw-text tags in blockquoted paragraphs and table
        // rows close cleanly without leaking suppression.
        let quoted_raw = "> x <script>y</script>\n> x <script>y</script>\n\n![ok](a.png)";
        let tree = parse(quoted_raw, Options::extended());
        let doc = analyze_html(&quoted_raw, &tree.blocks);
        assert!(!doc.has_cross_block_html);
        assert!(!doc.is_image_suppressed(quoted_raw.find("![ok]").unwrap()));

        let table_raw = "| <script>y</script> <script>z</script> |\n| --- |\n\n![ok](a.png)";
        let tree = parse(table_raw, Options::gfm());
        let doc = analyze_html(&table_raw, &tree.blocks);
        assert!(!doc.has_cross_block_html);
        assert!(!doc.is_image_suppressed(table_raw.find("![ok]").unwrap()));
    }

    #[test]
    fn html5_comment_bang_script_escape_dup_attrs_and_header_comments() {
        // Comment recovery closer `--!>` closes active comments across blocks,
        // while `--!->` stays inside the comment until `--!-->`.
        let bang_close = "<div>\n<!--x\n\ny--!> visible <img src=x>";
        let tree = parse(bang_close, Options::extended());
        let doc = analyze_html(&bang_close, &tree.blocks);
        assert_eq!(doc.images.len(), 1);
        assert_eq!(doc.images[0].src, "x");
        assert!(!doc.is_image_suppressed(bang_close.find("visible").unwrap()));

        let bang_dash = "<div>\n<!--x\n\ny--!-> <img src=hidden> --!--> <img src=shown>";
        let tree = parse(bang_dash, Options::extended());
        let doc = analyze_html(&bang_dash, &tree.blocks);
        assert_eq!(doc.images.len(), 1);
        assert_eq!(doc.images[0].src, "shown");

        // Single-block `<script>` escape states still work via `html5gum`,
        // while cross-block `<script>` closes on the first `</script>` per
        // scoping boundary 7.
        let single_block_script =
            "<div>\n<script><!--<script>\n</script> <img src=hidden>\n</script>\n<img src=shown>";
        let tree = parse(single_block_script, Options::extended());
        let doc = analyze_html(&single_block_script, &tree.blocks);
        assert_eq!(doc.images.len(), 1);
        assert_eq!(doc.images[0].src, "shown");

        // Self-closing raw-text start tags still suppress following content.
        let self_closing_script = "<div><script/><img src=hidden></script><img src=shown>";
        let tree = parse(self_closing_script, Options::extended());
        let doc = analyze_html(&self_closing_script, &tree.blocks);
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
        let tree = parse(dup_attrs, Options::extended());
        let doc = analyze_html(&dup_attrs, &tree.blocks);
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
        let tree = parse(quoted_details, Options::extended());
        let doc = analyze_html(&quoted_details, &tree.blocks);
        assert_eq!(doc.details.len(), 1);
        assert_eq!(doc.details[0].summary, "Foo");
        assert!(doc.details[0].header.is_some());
        assert!(doc.details[0].footer.is_some());

        let nested_quoted_details =
            "> > <details>\n> > <summary>Bar</summary>\n> > body\n> > </details>";
        let tree = parse(nested_quoted_details, Options::extended());
        let doc = analyze_html(&nested_quoted_details, &tree.blocks);
        assert_eq!(doc.details.len(), 1);
        assert_eq!(doc.details[0].summary, "Bar");
        assert!(doc.details[0].header.is_some());
        assert!(doc.details[0].footer.is_some());

        let literal_gt_details =
            "<div>\n> <details>\n> <summary>No</summary>\n> </details>\n</div>";
        let tree = parse(literal_gt_details, Options::extended());
        let doc = analyze_html(&literal_gt_details, &tree.blocks);
        assert!(doc.details.is_empty());

        let literal_gt_between = "<details>\n>\n<summary>Late</summary>\n</details>";
        let tree = parse(literal_gt_between, Options::extended());
        let doc = analyze_html(&literal_gt_between, &tree.blocks);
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
            let tree = parse(src, Options::extended());
            let doc = analyze_html(&src, &tree.blocks);
            assert_eq!(doc.details.len(), 1, "src: {src:?}");
            assert_eq!(doc.details[0].summary, expected_summary, "src: {src:?}");
            assert!(doc.details[0].header.is_some(), "src: {src:?}");
            assert!(doc.details[0].footer.is_some(), "src: {src:?}");
        }

        // Adjacent comments and raw-text elements before `<summary>` are not
        // merged into a single comment range, while adjacent real comments and
        // `--!>` comments are accepted.
        let comment_plus_textarea = concat!(
            "<details>\n",
            "<!--note--><textarea>important</textarea>\n",
            "<summary>Late</summary>\n",
            "body\n",
            "</details>"
        );
        let tree = parse(comment_plus_textarea, Options::extended());
        let doc = analyze_html(&comment_plus_textarea, &tree.blocks);
        assert_eq!(doc.details.len(), 1);
        assert_eq!(doc.details[0].summary, "Details");

        let two_comments = "<details>\n<!--a--><!--b--!>\n<summary>Ok</summary>\n</details>";
        let tree = parse(two_comments, Options::extended());
        let doc = analyze_html(&two_comments, &tree.blocks);
        assert_eq!(doc.details.len(), 1);
        assert_eq!(doc.details[0].summary, "Ok");

        // Nested `<summary>` inside `<code>` stays balanced so the inner
        // `</summary>` does not prematurely terminate the outer summary or
        // drop trailing spellcheckable summary text.
        let nested_summary =
            "<details><summary>One <code><summary>nested</summary></code> Two</summary></details>";
        let tree = parse(nested_summary, Options::extended());
        let doc = analyze_html(&nested_summary, &tree.blocks);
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
            "<mark>m</mark> <code>c</code> <kbd>Ctrl</kbd> <SUP>2</SuP> <sub>i</sub> ",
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
        let tree = parse(src, Options::extended());
        let doc = analyze_html(&src, &tree.blocks);
        assert!(!doc.has_cross_block_html);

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

        // Inline styles: all 14 tag kinds, outer-before-inner order, table cell
        // isolation, mismatched close unwinding, and unclosed tags excluded.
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
                (HtmlInlineKind::Underline, "<u>u</u>"),
                (HtmlInlineKind::Underline, "<ins>n</ins>"),
                (HtmlInlineKind::Highlight, "<mark>m</mark>"),
                (HtmlInlineKind::Code, "<code>c</code>"),
                (HtmlInlineKind::Code, "<kbd>Ctrl</kbd>"),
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

        // `<kbd>` suppresses spellchecking just like `<code>`.
        assert!(doc.is_spell_suppressed(src.find("Ctrl").unwrap()));
        assert!(!doc.is_spell_suppressed(src.find("Inline").unwrap()));

        // Cross-block unclosed `<kbd>` suppresses spellcheck across blocks and
        // sets `has_cross_block_html`, while `</code>` does not close `<kbd>`.
        let cross_kbd = "<kbd>start\n\n</code>\n\nstill\n\n</kbd>\n\nafter";
        let ktree = parse(cross_kbd, Options::extended());
        let kdoc = analyze_html(&cross_kbd, &ktree.blocks);
        assert!(kdoc.has_cross_block_html);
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
        let mtree = parse(&many_unmatched, Options::extended());
        let mdoc = analyze_html(&many_unmatched, &mtree.blocks);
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
        let tree = parse(src, Options::extended());
        let doc = analyze_html(&src, &tree.blocks);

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
        let h5_tree = parse(html5_refs, Options::extended());
        let h5_doc = analyze_html(&html5_refs, &h5_tree.blocks);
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
            let stree = parse(&sample, Options::extended());
            let sdoc = analyze_html(&sample, &stree.blocks);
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
        let mh_tree = parse(&many_headings, Options::extended());
        let mh_doc = analyze_html(&many_headings, &mh_tree.blocks);
        assert_eq!(mh_doc.headings.len(), depth);
        assert_eq!(mh_doc.headings[0].text, "x");
        assert_eq!(mh_doc.headings[depth - 1].text, "x");

        // Form-feed whitespace around standalone headings and `<hr>` is
        // accepted as ASCII HTML whitespace.
        let ff_doc_src = "<div>\n\x0C<h1>Title</h1>\n<hr>\x0C\n</div>\n";
        let ff_tree = parse(ff_doc_src, Options::extended());
        let ff_doc = analyze_html(&ff_doc_src, &ff_tree.blocks);
        assert_eq!(ff_doc.headings.len(), 1);
        assert!(ff_doc.headings[0].standalone_line.is_some());
        assert_eq!(ff_doc.rules.len(), 1);
        assert!(ff_doc.rules[0].standalone_line.is_some());

        // Many `<hr>` tags on one HTML block line reject standalone status in
        // O(1) per element without rescanning the full line.
        let many_hr = format!("{}{}", "   ", "<hr>".repeat(4_000));
        let hr_tree = parse(&many_hr, Options::extended());
        let hr_doc = analyze_html(&many_hr, &hr_tree.blocks);
        assert_eq!(hr_doc.rules.len(), 4_000);
        assert!(hr_doc.rules.iter().all(|r| r.standalone_line.is_none()));

        // Suppression ending mid-way inside Markdown code and math spans
        // preserves visible tails (and strips blockquote prefixes) without
        // leaking closing delimiters.
        let mid_code = "prefix <h1>a<script>hidden `</script>shown` tail</h1>\n\nprefix \
                        <h1>a<script>hidden `</script>` tail</h1>\n\nprefix <h1>x<script>hidden ` \
                        </script>tail `suffix</h1>\n\nprefix <h1>x<script>hidden ` </script> \
                        `suffix</h1>\n\nprefix <h1>a<script>hidden $</script>x+1$ \
                        tail</h1>\n\nprefix <h1>a<script>hidden $$</script>y+2$$ tail</h1>\n\n> \
                        prefix <h1>a<script>hidden `\n> line1</script>\n> shown` \
                        tail</h1>\n\n<details><summary>\n\na<script>hidden `</script>shown` \
                        tail</summary>\n\nbody\n</details>\n";
        let mc_tree = parse(mid_code, Options::extended());
        let mc_doc = analyze_html(&mid_code, &mc_tree.blocks);
        let mc_texts: Vec<&str> = mc_doc.headings.iter().map(|h| h.text.as_str()).collect();
        assert_eq!(
            mc_texts,
            vec![
                "ashown tail",
                "a tail",
                "xtailsuffix",
                "xsuffix",
                "ax+1 tail",
                "ay+2 tail",
                "a shown tail",
            ]
        );
        assert_eq!(mc_doc.details.len(), 1);
        assert_eq!(mc_doc.details[0].summary, "ashown tail");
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
        assert_eq!(parse_html_color("#12345"), None);

        // Alignment parser.
        assert_eq!(parse_html_align("left"), Some(HtmlAlign::Left));
        assert_eq!(parse_html_align(" Center "), Some(HtmlAlign::Center));
        assert_eq!(parse_html_align("RIGHT"), Some(HtmlAlign::Right));
        assert_eq!(parse_html_align("justify"), None);

        // Containers, <center>, headings, links, images, inline phrasing, and
        // <br> across HTML blocks, paragraphs, and tables. Inline CSS `style`
        // attributes are ignored.
        let src = concat!(
            "<p align=\"center\" color=\"#89b4fa\" bgcolor=\"#1e1e2e\">\n",
            "  <h1 align=\"right\" color=\"red\">Title</h1>\n",
            "  <img src=\"logo.png\" align=\"center\" />\n",
            "  <br>\n",
            "  <font color=\"gold\">Gold</font> and <small>Note</small>\n",
            "</p>\n\n",
            "<center>Centered</center>\n",
            "<center align=\"left\">Override</center>\n\n",
            "<div align=\"center\">\n\n",
            "# Markdown Heading\n\n",
            "Para <span color=\"#0a141e\" bgcolor=\"yellow\" style=\"color: red\">hi</span>",
            "<br/>next\n\n",
            "| A<br>B | <a href=\"https://example.com\" color=\"cyan\">link</a> |\n",
            "| --- | --- |\n",
            "| 1 | 2 |\n\n",
            "</div>\n",
            "<!-- <br> <div align=\"center\">ignored</div> -->\n",
        );
        let tree = parse(src, Options::extended());
        let doc = analyze_html(&src, &tree.blocks);
        assert!(!doc.has_cross_block_html);
        assert!(doc.has_cross_block_container);

        assert_eq!(doc.containers.len(), 4);
        assert_eq!(doc.containers[0].kind, HtmlContainerKind::Paragraph);
        assert_eq!(doc.containers[0].style.align, Some(HtmlAlign::Center));
        assert_eq!(
            doc.containers[0].style.color,
            Some(HtmlColor::new(0x89, 0xb4, 0xfa))
        );
        assert_eq!(
            doc.containers[0].style.background,
            Some(HtmlColor::new(0x1e, 0x1e, 0x2e))
        );
        assert!(doc.containers[0].open_standalone_line.is_some());
        assert!(doc.containers[0].close_standalone_line.is_some());

        assert_eq!(doc.containers[1].kind, HtmlContainerKind::Center);
        assert_eq!(doc.containers[1].style.align, Some(HtmlAlign::Center));
        assert!(doc.containers[1].open_standalone_line.is_none());

        assert_eq!(doc.containers[2].kind, HtmlContainerKind::Center);
        assert_eq!(doc.containers[2].style.align, Some(HtmlAlign::Left));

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

        // Three unsuppressed <br> tags: standalone in HtmlBlock, inline in
        // Paragraph, and inside a GFM table cell (commented <br> excluded).
        assert_eq!(doc.breaks.len(), 3);
        assert!(doc.breaks[0].standalone_line.is_some());
        assert!(doc.breaks[1].standalone_line.is_none());
        assert!(doc.breaks[2].standalone_line.is_none());

        let styled: Vec<(HtmlInlineKind, HtmlStyleAttrs)> = doc
            .inline_styles
            .iter()
            .map(|s| (s.kind, s.style))
            .collect();
        assert_eq!(
            styled,
            vec![
                (
                    HtmlInlineKind::Span,
                    HtmlStyleAttrs {
                        align: None,
                        color: Some(HtmlColor::new(255, 215, 0)),
                        background: None,
                    }
                ),
                (HtmlInlineKind::Small, HtmlStyleAttrs::default()),
                (
                    HtmlInlineKind::Span,
                    HtmlStyleAttrs {
                        align: None,
                        color: Some(HtmlColor::new(10, 20, 30)),
                        background: Some(HtmlColor::new(255, 255, 0)),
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
            unmatched.push_str("</section>");
        }
        unmatched.push_str("</div>");
        let utree = parse(&unmatched, Options::extended());
        let udoc = analyze_html(&unmatched, &utree.blocks);
        assert_eq!(udoc.containers.len(), 1);
        assert_eq!(udoc.containers[0].kind, HtmlContainerKind::Div);

        // Unmatched container tags do not set `has_cross_block_html` or
        // `has_cross_block_container` on their own, while still flagging
        // `has_unmatched_container_tag` for local incremental edits.
        let unclosed_p = "<p>\n\nParagraph 1\n\nParagraph 2\n";
        let up_tree = parse(unclosed_p, Options::extended());
        let up_doc = analyze_html(&unclosed_p, &up_tree.blocks);
        assert!(!up_doc.has_cross_block_html);
        assert!(!up_doc.has_cross_block_container);
        assert!(up_doc.has_unmatched_container_tag);

        let stray_close = "Paragraph\n\n</div>\n";
        let sc_tree = parse(stray_close, Options::extended());
        let sc_doc = analyze_html(&stray_close, &sc_tree.blocks);
        assert!(!sc_doc.has_cross_block_html);
        assert!(!sc_doc.has_cross_block_container);
        assert!(sc_doc.has_unmatched_container_tag);

        let mismatched = "<div><section>text</div>\n";
        let mm_tree = parse(mismatched, Options::extended());
        let mm_doc = analyze_html(&mismatched, &mm_tree.blocks);
        assert_eq!(mm_doc.containers.len(), 1);
        assert!(!mm_doc.has_cross_block_container);
        assert!(mm_doc.has_unmatched_container_tag);
    }
}
