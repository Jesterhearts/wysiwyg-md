use std::ops::Range;
use std::sync::Arc;

use md_syntax::AlertKind;
use md_syntax::ContentFlags;
use md_syntax::DocumentTree;
use md_syntax::InlineList;
use md_syntax::InlineNodeKind;
use md_syntax::SyntaxKind;
use md_syntax::SyntaxNode;

use crate::style::Effects;
use crate::style::RgbColor;
use crate::theme::SemanticColors;
use crate::theme::SyntaxToken;
use crate::theme::ThemeColor;

mod common;
mod details;
mod format;
mod html;
mod index;
mod list_selection;
mod query;
mod selection;
mod syntax;

pub(crate) use common::OwnedRopeSource;
pub(crate) use common::frontmatter_end;
pub(crate) use common::md_syntax_options;
pub(crate) use common::md_syntax_options_no_frontmatter;
pub use details::DetailsBlock;
pub use details::is_details_open;
#[cfg(test)]
pub(crate) use index::parse;
#[cfg(test)]
pub(crate) fn test_tree(text: &str) -> DocumentTree {
    DocumentTree::from_str(text, md_syntax_options())
}
pub use list_selection::list_item_selection_bounds_at;
pub use md_syntax::TaskState;
pub use md_syntax::html::HtmlAlign;
pub use query::code_block_width;
pub use query::details_at;
pub use query::details_blocks;
pub use query::extra_container_lines_in;
pub use query::extra_details_lines_ending_in;
pub use query::extra_details_lines_starting_in;
pub use query::extra_image_lines_ending_in;
pub use query::extra_image_lines_starting_in;
pub use query::image_at;
pub use query::rendered_word_range;
pub use query::resolve_hidden_selection;
pub use query::table_at;
pub use query::table_cell_selection_range_at;
pub use query::viewport_markdown;
pub use syntax::SyntaxCache;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HtmlDimension {
    Pixels(u32),
    Percent(u16),
}

impl From<md_syntax::html::HtmlDimension> for HtmlDimension {
    fn from(dim: md_syntax::html::HtmlDimension) -> Self {
        match dim {
            md_syntax::html::HtmlDimension::Pixels(px) => Self::Pixels(px),
            md_syntax::html::HtmlDimension::Percent(pct) => Self::Percent(pct),
        }
    }
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Hash)]
pub struct ImageSizeHint {
    pub width: Option<HtmlDimension>,
    pub height: Option<HtmlDimension>,
}

impl From<md_syntax::html::HtmlImageSize> for ImageSizeHint {
    fn from(size: md_syntax::html::HtmlImageSize) -> Self {
        Self {
            width: size.width.map(HtmlDimension::from),
            height: size.height.map(HtmlDimension::from),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImageKind {
    File {
        src: String,
        alt: String,
        size: ImageSizeHint,
        align: Option<HtmlAlign>,
    },
    Math {
        latex: String,
        display: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Image {
    pub range: Range<usize>,
    pub kind: ImageKind,
}

impl Image {
    pub fn align(&self) -> Option<HtmlAlign> {
        match &self.kind {
            ImageKind::File { align, .. } => *align,
            ImageKind::Math { .. } => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn file_src(&self) -> &str {
        match &self.kind {
            ImageKind::File { src, .. } => src,
            ImageKind::Math { .. } => panic!("expected file image, got math"),
        }
    }

    #[cfg(test)]
    pub(crate) fn file_alt(&self) -> &str {
        match &self.kind {
            ImageKind::File { alt, .. } => alt,
            ImageKind::Math { .. } => panic!("expected file image, got math"),
        }
    }
}

#[derive(Clone)]
pub(super) enum LinkSyntax {
    /// Single-span link whose opening and closing delimiters around `label`
    /// are hidden in pretty display mode.
    Inline { label: Range<usize> },
    /// Segment of a multiline or suppressed-overlap HTML link whose full
    /// `outer` span hides `open`/`close` tags via `Style::LinkSyntax`.
    Segmented {
        outer: Range<usize>,
        open: usize,
        close: usize,
    },
    /// Link without hidden delimiters (footnotes, empty-label links,
    /// non-hidable HTML anchors, or standalone anchor image wrappers).
    Plain { outer: Range<usize> },
}

/// Cursor-independent link record stored in [`Index`].
#[derive(Clone)]
pub(super) struct IndexLink {
    pub(super) range: Range<usize>,
    pub(super) syntax: LinkSyntax,
    pub(super) target: Target,
    /// Full enclosing link length used to pick the innermost link when nested
    /// Markdown and HTML links overlap, even when a multiline HTML link is
    /// split into per-line segments.
    pub(super) span_len: usize,
}

impl IndexLink {
    pub(super) fn new(
        range: Range<usize>,
        label: Option<Range<usize>>,
        target: Target,
    ) -> Self {
        let span_len = range.len();
        let syntax = match label {
            Some(label) => LinkSyntax::Inline { label },
            None => LinkSyntax::Plain {
                outer: range.clone(),
            },
        };
        Self {
            range,
            syntax,
            target,
            span_len,
        }
    }

    pub(super) fn segment(
        range: Range<usize>,
        syntax: LinkSyntax,
        span_len: usize,
        target: Target,
    ) -> Self {
        Self {
            range,
            syntax,
            target,
            span_len,
        }
    }
}

#[derive(Clone)]
pub struct Link {
    pub range: Range<usize>,
    pub target: Target,
    /// True when the link is currently revealed for editing rather than in
    /// pretty display mode.
    pub revealed: bool,
    /// Full enclosing link length used to pick the innermost link when nested
    /// Markdown and HTML links overlap, even when a multiline HTML link is
    /// split into per-line segments.
    pub(crate) span_len: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Task {
    pub range: Range<usize>,
    pub state: TaskState,
    pub revealed: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    Url(Arc<str>),
    Definition(String),
    Reference(String),
}

pub fn footnote(
    tree: &DocumentTree,
    target: &Target,
) -> Option<usize> {
    match target {
        Target::Definition(wanted) => {
            if !tree
                .root()
                .content_flags()
                .contains(ContentFlags::FOOTNOTE_DEF)
            {
                return None;
            }
            let wanted_lower = wanted.to_lowercase();
            let mut stack = vec![tree.root()];
            while let Some(node) = stack.pop() {
                if node.kind() == SyntaxKind::FootnoteDefinition
                    && let Some(info) = node.footnote_def_info()
                    && info.label.to_lowercase() == wanted_lower
                {
                    return Some(node.range().start());
                }
                if !node.content_flags().contains(ContentFlags::FOOTNOTE_DEF) {
                    continue;
                }
                for child in node.children().into_iter().rev() {
                    if child.content_flags().contains(ContentFlags::FOOTNOTE_DEF) {
                        stack.push(child);
                    }
                }
            }
            None
        }
        Target::Reference(wanted) => {
            let wanted_lower = wanted.to_lowercase();
            let find_in_inlines = |inlines: &InlineList| -> Option<usize> {
                for inl in inlines.walk() {
                    if let InlineNodeKind::FootnoteReference { label } = inl.kind()
                        && label.to_lowercase() == wanted_lower
                    {
                        return Some(inl.range().start());
                    }
                }
                None
            };
            let mut stack: Vec<SyntaxNode> = vec![tree.root()];
            while let Some(node) = stack.pop() {
                match node.kind() {
                    SyntaxKind::Paragraph | SyntaxKind::Heading => {
                        if let Some(inlines) = node.inlines()
                            && let Some(pos) = find_in_inlines(&inlines)
                        {
                            return Some(pos);
                        }
                    }
                    SyntaxKind::TableRow => {
                        if let Some(info) = node.table_row_info() {
                            for cell_idx in 0..info.cell_count {
                                if let Some(inlines) = node.table_cell_inlines(cell_idx)
                                    && let Some(pos) = find_in_inlines(&inlines)
                                {
                                    return Some(pos);
                                }
                            }
                        }
                    }
                    SyntaxKind::Document
                    | SyntaxKind::BlockQuote
                    | SyntaxKind::List
                    | SyntaxKind::ListItem
                    | SyntaxKind::FootnoteDefinition
                    | SyntaxKind::Table => {
                        for child in node.children().into_iter().rev() {
                            stack.push(child);
                        }
                    }
                    SyntaxKind::Frontmatter
                    | SyntaxKind::CodeBlock
                    | SyntaxKind::HtmlBlock
                    | SyntaxKind::LinkDefinition
                    | SyntaxKind::ThematicBreak => {}
                }
            }
            None
        }
        Target::Url(_) => None,
    }
}

pub fn anchor(
    tree: &DocumentTree,
    fragment: &str,
) -> Option<usize> {
    if fragment.is_empty() {
        return Some(0);
    }
    let fragment_lower = fragment.to_lowercase();
    let mut exact_id = None;
    let mut ci_id = None;
    let mut slug_match = None;

    if tree.root().content_flags().contains(ContentFlags::HEADING) {
        let mut stack: Vec<SyntaxNode> = vec![tree.root()];
        while let Some(node) = stack.pop() {
            if node.kind() == SyntaxKind::Heading
                && let Some(info) = node.heading_info()
            {
                let pos = node.range().start();
                if let Some(id) = info.attributes.as_ref().and_then(|a| a.id.as_deref()) {
                    if exact_id.is_none() && id == fragment {
                        exact_id = Some(pos);
                    } else if ci_id.is_none() && id.to_lowercase() == fragment_lower {
                        ci_id = Some(pos);
                    }
                }
                if slug_match.is_none()
                    && let Some(plain) = node.plain_text()
                {
                    let slug = md_syntax::heading_anchor_from_text(&plain);
                    if slug == fragment_lower || plain.to_lowercase() == fragment_lower {
                        slug_match = Some(pos);
                    }
                }
                continue;
            }
            for child in node.children().into_iter().rev() {
                if child.content_flags().contains(ContentFlags::HEADING) {
                    stack.push(child);
                }
            }
        }
    }

    if tree.has_html_syntax() {
        let html_doc = tree.html_document();
        for heading in &html_doc.headings {
            let pos = heading.range.start();
            if let Some(id) = heading.id.as_deref() {
                if id == fragment && exact_id.is_none_or(|prev| pos < prev) {
                    exact_id = Some(pos);
                } else if id.to_lowercase() == fragment_lower && ci_id.is_none_or(|prev| pos < prev)
                {
                    ci_id = Some(pos);
                }
            }
            if !heading.text.is_empty() {
                let slug = md_syntax::heading_anchor_from_text(&heading.text);
                if (slug == fragment_lower || heading.text.to_lowercase() == fragment_lower)
                    && slug_match.is_none_or(|prev| pos < prev)
                {
                    slug_match = Some(pos);
                }
            }
        }
    }
    exact_id.or(ci_id).or(slug_match)
}

#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub enum Visibility {
    #[default]
    Visible,
    HiddenOpening,
    HiddenClosing,
    /// Hidden trailing `\` of a backslash hard line break so non-active search
    /// matches can highlight the line's break cell.
    HiddenHardBreak,
}

impl Visibility {
    pub fn is_closing(self) -> bool {
        matches!(self, Self::HiddenClosing | Self::HiddenHardBreak)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Script {
    Superscript,
    Subscript,
}

/// Inline UTF-8 storage for a single-grapheme decoded HTML character entity.
///
/// Every CommonMark/HTML5 character reference decodes to at most two Unicode
/// scalar values (at most 8 UTF-8 bytes). Storing it inline keeps `Style`,
/// `Format`, and `Glyph` `Copy` with no heap allocations or side tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodedText {
    bytes: [u8; 8],
    len: u8,
}

impl DecodedText {
    pub fn new(text: &str) -> Option<Self> {
        if text.is_empty() || text.len() > 8 {
            return None;
        }
        let mut bytes = [0u8; 8];
        bytes[..text.len()].copy_from_slice(text.as_bytes());
        Some(Self {
            bytes,
            len: text.len() as u8,
        })
    }

    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.bytes[..usize::from(self.len)])
            .expect("DecodedText always stores valid UTF-8")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodedEntity {
    pub text: DecodedText,
    pub source_len: u8,
}

/// How the layout engine renders the visible grapheme starting at a byte.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub enum FormatText {
    #[default]
    Source,
    /// Escaped ASCII punctuation preceded by `prefix_len` hidden `\` bytes
    /// (1 normally, 2 for GFM table `\\|`).
    Escaped {
        prefix_len: u8,
    },
    Static(&'static str),
    ListNumber(u64),
    Entity(DecodedEntity),
    /// Mid-line HTML `<br>` tag that splits the visual row and spans `u16`
    /// source bytes.
    LineBreak(u16),
    Rule,
}

#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Format {
    pub visibility: Visibility,
    pub text: FormatText,
    pub heading: Option<usize>,
    pub align: Option<HtmlAlign>,
    pub modifiers: Effects,
    pub script: Option<Script>,
    pub foreground: ThemeColor,
    pub background: ThemeColor,
    pub underline_color: ThemeColor,
    pub no_image: bool,
}

impl Format {
    pub fn is_hidden(self) -> bool {
        self.visibility != Visibility::Visible
    }
}

pub struct Formats {
    start: usize,
    bytes: Vec<Format>,
}

impl std::ops::Index<usize> for Formats {
    type Output = Format;

    fn index(
        &self,
        offset: usize,
    ) -> &Format {
        &self.bytes[offset - self.start]
    }
}

/// Why a physical source line is hidden from visual layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HiddenLineKind {
    /// Collapsed Setext heading underline (`===` or `---`).
    SetextUnderline,
    /// Collapsed standalone HTML container tag line (`<div>`, `</p>`, etc.)
    /// whose tag content ends at `content_end` (before any trailing newline).
    HtmlContainer { content_end: usize },
}

/// One hidden physical source line inside a viewport window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HiddenLine {
    /// Full source byte range consumed by the hidden line (including any
    /// trailing newline inside the window).
    pub range: Range<usize>,
    pub kind: HiddenLineKind,
}

pub struct Markdown {
    pub formats: Formats,
    pub links: Vec<Link>,
    pub tasks: Vec<Task>,
    pub images: Vec<Image>,
    pub tables: Vec<Range<usize>>,
    pub code_blocks: Vec<Range<usize>>,
    pub details: Vec<DetailsBlock>,
    pub hidden_lines: Vec<HiddenLine>,
    /// Byte offset where the first visible content line starts when a leading
    /// row-0 standalone HTML container was revealed by the cursor resting on
    /// that line (or an inner leading standalone tag), so `Page::follow` can
    /// keep row 0 in view when the caret is on visual row 0.
    pub leading_reveal_content_start: Option<usize>,
    pub no_spell: Vec<Range<usize>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Callout {
    Note,
    Tip,
    Important,
    Warning,
    Caution,
}

impl Callout {
    fn from_alert(kind: AlertKind) -> Self {
        match kind {
            AlertKind::Note => Self::Note,
            AlertKind::Tip => Self::Tip,
            AlertKind::Important => Self::Important,
            AlertKind::Warning => Self::Warning,
            AlertKind::Caution => Self::Caution,
        }
    }

    fn color(
        self,
        colors: &SemanticColors,
    ) -> ThemeColor {
        match self {
            Self::Note => colors.info,
            Self::Tip => colors.success,
            Self::Important => colors.important,
            Self::Warning => colors.warning,
            Self::Caution => colors.error,
        }
    }
}

/// How one side (opening or closing tag) of a `Style::ContainerLines` HTML
/// container hides when collapsed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContainerTagHide {
    /// Hides a full standalone line (`start..full_end` in `hidden_lines`),
    /// revealing while the cursor or anchor sits within `start..=content_end`.
    StandaloneLine {
        start: usize,
        content_end: usize,
        full_end: usize,
    },
    /// Hides an inline tag delimiter (`start..end` via `Visibility`),
    /// revealing while the cursor or anchor sits within `start..=end`.
    InlineTag { start: usize, end: usize },
}

impl ContainerTagHide {
    fn reveal_range(self) -> std::ops::RangeInclusive<usize> {
        match self {
            Self::StandaloneLine {
                start, content_end, ..
            } => start..=content_end,
            Self::InlineTag { start, end } => start..=end,
        }
    }

    fn match_range(self) -> Range<usize> {
        match self {
            Self::StandaloneLine {
                start, content_end, ..
            } => start..content_end,
            Self::InlineTag { start, end } => start..end,
        }
    }

    fn hide_range(self) -> Range<usize> {
        match self {
            Self::StandaloneLine {
                start, full_end, ..
            } => start..full_end,
            Self::InlineTag { start, end } => start..end,
        }
    }
}

#[derive(Clone, Copy)]
enum Style {
    Link(usize),
    /// Hides/reveals the opening and closing tags of a multiline link as a
    /// single unit while per-line `Link` spans handle styling and hit-testing
    /// without crossing container prefixes such as blockquote bars.
    LinkSyntax {
        open: usize,
        close: usize,
    },
    Image(usize),
    Math {
        display: bool,
    },
    Task(TaskState),
    Bullet(u8),
    QuoteBar(Option<Callout>),
    AlertTag(Callout),
    Rule,
    Heading {
        level: usize,
        open_end: usize,
        close: Option<(usize, usize)>,
    },
    SetextHeading {
        level: usize,
        content_start: usize,
        content_end: usize,
        underline_start: usize,
        underline_full_end: usize,
    },
    Number(u64),
    Escape,
    HardBreak,
    Entity(DecodedText),
    Inline {
        open: usize,
        close: usize,
        effects: Effects,
    },
    InlineCode {
        open: usize,
        close: usize,
    },
    InlineCodeRun,
    /// Applies text effects without hiding delimiters, used for merged HTML
    /// formatting runs (and container-clipped multiline HTML formatting) so
    /// deeply nested HTML tags stay O(N) and skip blockquote prefixes.
    Effect(Effects),
    /// Overrides the foreground color with an RGB value from an HTML `color`
    /// attribute.
    Foreground(RgbColor),
    /// Sets horizontal alignment from an HTML `align` attribute.
    Align(HtmlAlign),
    /// Hides the opening and closing tags of an HTML container when at least
    /// one tag sits on its own standalone line, keeping both tags paired for
    /// balanced selection resolution and partial-crossing reveal.
    ContainerLines {
        open: ContainerTagHide,
        inner_end: usize,
        close: ContainerTagHide,
        /// Set for containers starting at the top of the document (row 0,
        /// including nested leading standalone container tags). Holds
        /// `(content_start, first_line_end)` for the first visible source line
        /// after any contiguous leading standalone opening tags.
        leading_reveal: Option<(usize, usize)>,
    },
    /// Standalone HTML `<br>` on its own line, revealed while the cursor or
    /// selection anchor sits anywhere on the line.
    StandaloneBreak {
        reveal_start: usize,
        reveal_end: usize,
    },
    /// Mid-line prose HTML `<br>` that splits the visual row unless edited (or
    /// hides as a hard break when followed only by hidden closing delimiters).
    InlineBreak,
    /// Table-cell HTML `<br>` that always splits the cell row in table reflow
    /// unless edited, even at the end of a pipeless trailing cell.
    TableBreak,
    Script {
        open: usize,
        close: usize,
        hide_delimiters: bool,
        kind: Option<Script>,
    },
    ScriptRun(Script),
    Syntax(SyntaxToken),
}

struct Span {
    range: Range<usize>,
    style: Style,
    // Nested expressions can end before their parents.
    furthest_end: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockContext {
    Normal,
    FencedCodeOpening,
    Suppressed,
}

#[derive(Default)]
pub(crate) struct Index {
    spans: Vec<Span>,
    links: Vec<IndexLink>,
    images: Vec<Image>,
    no_images: Vec<Range<usize>>,
    no_spell: Vec<Range<usize>>,
    pub tables: Vec<Range<usize>>,
    pub code_blocks: Vec<Range<usize>>,
    pub details: Vec<DetailsBlock>,
}

impl Index {
    #[cfg(test)]
    pub fn span_count(&self) -> usize {
        self.spans.len()
    }

    #[cfg(test)]
    pub fn no_spell(&self) -> &[Range<usize>] {
        &self.no_spell
    }

    fn no_image(
        &mut self,
        range: Range<usize>,
    ) {
        if range.is_empty() {
            return;
        }
        if let Some(last) = self.no_images.last_mut()
            && range.start >= last.start
            && range.start <= last.end
        {
            last.end = last.end.max(range.end);
        } else {
            self.no_images.push(range);
        }
    }

    fn finalize_no_images(&mut self) {
        merge_ranges(&mut self.no_images);
    }

    /// Sets `no_spell` to the complement of `spellable` within `scope`.
    pub(super) fn set_no_spell_from_spellable_in_range(
        &mut self,
        scope: Range<usize>,
        mut spellable: Vec<Range<usize>>,
    ) {
        self.no_spell.clear();
        if scope.is_empty() {
            return;
        }
        if spellable.is_empty() {
            self.no_spell.push(scope);
            return;
        }
        spellable.sort_unstable_by_key(|r| (r.start, r.end));
        let mut covered = scope.start;
        for range in spellable {
            let start = range.start.clamp(scope.start, scope.end);
            let end = range.end.clamp(scope.start, scope.end);
            if start >= end {
                continue;
            }
            if start > covered {
                self.no_spell.push(covered..start);
            }
            covered = covered.max(end);
        }
        if covered < scope.end {
            self.no_spell.push(covered..scope.end);
        }
    }

    pub(super) fn sort_spans(&mut self) {
        self.spans.sort_by_key(|s| s.range.start);
        let mut furthest = 0usize;
        for span in &mut self.spans {
            furthest = furthest.max(span.range.end);
            span.furthest_end = furthest;
        }
        self.code_blocks.sort_unstable_by_key(|r| r.start);
        self.finalize_no_images();
    }

    fn link(
        &mut self,
        link: IndexLink,
    ) {
        self.push(link.range.clone(), Style::Link(self.links.len()));
        self.links.push(link);
    }

    fn image(
        &mut self,
        image: Image,
    ) -> usize {
        let idx = self.images.len();
        self.push(image.range.clone(), Style::Image(idx));
        self.images.push(image);
        idx
    }

    fn push(
        &mut self,
        range: Range<usize>,
        style: Style,
    ) {
        let furthest_end = range
            .end
            .max(self.spans.last().map_or(0, |s| s.furthest_end));
        self.spans.push(Span {
            range,
            style,
            furthest_end,
        });
    }
}

pub(super) fn merge_ranges(ranges: &mut Vec<Range<usize>>) {
    if ranges.len() <= 1 {
        return;
    }
    ranges.sort_unstable_by_key(|r| (r.start, r.end));
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
    for range in ranges.drain(..) {
        if let Some(last) = merged.last_mut()
            && range.start <= last.end
        {
            last.end = last.end.max(range.end);
        } else {
            merged.push(range);
        }
    }
    *ranges = merged;
}
