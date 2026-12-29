//! Limited HTML analyzer for Markdown editors and renderers.
//!
//! CommonMark leaves HTML blocks and inline HTML as raw text spans. This module
//! extracts the subset of HTML structure needed for rich Markdown rendering and
//! editing via [`analyze_html`]:
//! - `<img ...>` tags (source URL, alt text, pixel/percent dimensions, and any
//!   enclosing `<a href="...">` destination).
//! - `<details>` / `<summary>` collapsible regions and spellcheckable
//!   `<summary>` text ranges.
//! - Cross-block HTML suppression and wrapper intervals (`<!-- ... -->`,
//!   `<![CDATA[ ... ]]>`, raw-text elements like `<script>` / `<style>`,
//!   `<code>`, `<pre>`, `<a href="...">`, and `<details>` / `<summary>`).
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
//! 6. `<summary>` label extraction skips Markdown code and math spans whose
//!    start lies inside a suppressed HTML interval rather than splitting a
//!    single span when suppression closes mid-span, and relies on normal HTML
//!    lexing for declarations inside `<summary>` HTML blocks.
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
mod lexer;
mod mapping;

use std::sync::Arc;

pub use analyze::HtmlDocument;
pub use analyze::analyze_html;
pub use attrs::HtmlDimension;
pub use attrs::HtmlImage;
pub use attrs::HtmlImageSize;
pub use details::HtmlDetailsBlock;

use self::attrs::build_image;
use self::attrs::extract_href;
use self::attrs::has_boolean_attr;
use self::details::HtmlDetailsTag;
use self::lexer::HtmlToken;
use self::lexer::LexMode;
use self::lexer::SuppressKind;
use self::lexer::tokenize;
use self::mapping::NormalizedHtml;
use self::mapping::SourceMap;
use crate::span::TextRange;

#[derive(Clone, Copy, Debug)]
struct OpenSummaryFrame {
    details: usize,
    code: usize,
    pre: usize,
}

/// Active HTML wrapper depths tracked by [`HtmlScanner`].
#[derive(Clone, Debug, Default)]
struct WrapperDepths {
    code: usize,
    pre: usize,
    details: usize,
    /// Enclosing `(details, code, pre)` depths for each open `<summary>`
    /// element so closing `</details>`, `</code>`, or `</pre>` unwinds any
    /// unclosed `<summary>` opened inside it.
    summary_depths: Vec<OpenSummaryFrame>,
}

impl WrapperDepths {
    fn open_summary(&mut self) {
        self.summary_depths.push(OpenSummaryFrame {
            details: self.details,
            code: self.code,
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
        self.code > 0 || self.pre > 0 || self.details > 0 || !self.summary_depths.is_empty()
    }
}

/// Internal stateful HTML scanner tracking cross-block comments, CDATA
/// sections, raw-text elements, `<code>` / `<pre>` tags, `<details>` /
/// `<summary>`, and wrapping `<a href="...">` anchors as monotonic source
/// intervals.
#[derive(Default)]
struct HtmlScanner {
    mode: LexMode,
    wrappers: WrapperDepths,
    quote_depth: usize,
    sup_start: Option<usize>,
    comment_start: Option<usize>,
    spell_start: Option<usize>,
    active_link: Option<(usize, Arc<str>)>,
    doc: HtmlDocument,
    details_tags: Vec<HtmlDetailsTag>,
    comment_ranges: Vec<TextRange>,
}

impl HtmlScanner {
    fn new() -> Self {
        Self::default()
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

    fn suppresses_spell(&self) -> bool {
        self.sup_start.is_some() || self.wrappers.code > 0 || self.wrappers.pre > 0
    }

    fn has_open_state(&self) -> bool {
        self.mode.is_suppressed() || self.active_link.is_some() || self.wrappers.has_open()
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

    fn on_code_or_pre_open(
        &mut self,
        is_code: bool,
        after_tag: Option<usize>,
    ) {
        let was_suppressed = self.suppresses_spell();
        if is_code {
            self.wrappers.code = self.wrappers.code.saturating_add(1);
        } else {
            self.wrappers.pre = self.wrappers.pre.saturating_add(1);
        }
        if !was_suppressed && self.spell_start.is_none() {
            self.spell_start = after_tag;
        }
    }

    fn on_code_or_pre_close(
        &mut self,
        is_code: bool,
        before_tag: Option<usize>,
    ) {
        if is_code {
            self.wrappers.close_code();
        } else {
            self.wrappers.close_pre();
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

    fn scan_normalized(
        &mut self,
        norm: &NormalizedHtml<'_>,
        collect_content: bool,
    ) {
        if norm.as_str().is_empty() {
            return;
        }
        self.scan_with_map(norm.as_str(), norm.source_map(), collect_content);
    }

    fn scan_with_map(
        &mut self,
        html: &str,
        map: SourceMap<'_>,
        collect_content: bool,
    ) {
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
                    if collect_content
                        && !self.wrappers.summary_depths.is_empty()
                        && self.wrappers.code == 0
                        && self.wrappers.pre == 0
                    {
                        map.push_ranges(range, &mut self.doc.summary_text);
                    }
                }
                HtmlToken::OpenTag { range, name, attrs } => {
                    // HTML ignores trailing `/` on non-void elements (`<a/>`,
                    // `<details/>`, `<summary/>`, `<code/>`, `<pre/>`), so all
                    // wrapper elements open regardless of trailing slash.
                    if name == b"a" {
                        self.close_link(map.map_byte_start(range.start));
                        if let Some(href) = extract_href(attrs)
                            && let Some(after) = map.map_byte_end(range.end)
                        {
                            self.active_link = Some((after, href.into()));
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
                    } else if name == b"code" {
                        self.on_code_or_pre_open(true, map.map_byte_end(range.end));
                    } else if name == b"pre" {
                        self.on_code_or_pre_open(false, map.map_byte_end(range.end));
                    }
                }
                HtmlToken::CloseTag { range, name } => {
                    if name == b"a" {
                        self.close_link(map.map_byte_start(range.start));
                    } else if name == b"code" {
                        self.on_code_or_pre_close(true, map.map_byte_start(range.start));
                    } else if name == b"pre" {
                        self.on_code_or_pre_close(false, map.map_byte_start(range.start));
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
        self.doc.has_cross_block_html = has_cross_block_html;
        (self.doc, self.details_tags, self.comment_ranges)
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
}
