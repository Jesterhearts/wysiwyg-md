use std::ops::Range;
use std::sync::Arc;

use md_syntax::AlertKind;
use md_syntax::BlockKind;
use md_syntax::InlineKind;
use md_syntax::ListKind;

use crate::style::AnsiColor;
use crate::style::Color;
use crate::style::Effects;

mod common;
mod details;
mod format;
mod html;
mod index;
mod list_selection;
mod preview;
mod syntax;

pub(crate) use common::RopeSource;
pub(crate) use common::md_syntax_options;
pub(crate) use common::md_syntax_options_no_frontmatter;
pub use details::DetailsBlock;
pub use details::is_details_open;
pub(crate) use index::frontmatter_end;
#[cfg(test)]
pub use index::parse;
pub use md_syntax::TaskState;
pub use preview::Preview;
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
    text: &str,
    target: &Target,
) -> Option<usize> {
    let tree = md_syntax::parse(text, md_syntax_options());
    let mut found = None;
    match target {
        Target::Definition(wanted) => {
            let wanted_lower = wanted.to_lowercase();
            md_syntax::walk_blocks(&tree.blocks, |block| {
                if found.is_none()
                    && let BlockKind::FootnoteDefinition { label, .. } = &block.kind
                    && label.to_lowercase() == wanted_lower
                {
                    found = Some(block.range.start());
                }
            });
        }
        Target::Reference(wanted) => {
            let wanted_lower = wanted.to_lowercase();
            let visit = |inlines: &[md_syntax::Inline], found: &mut Option<usize>| {
                md_syntax::walk_inlines(inlines, |inl| {
                    if found.is_none()
                        && let InlineKind::FootnoteReference { label } = &inl.kind
                        && label.to_lowercase() == wanted_lower
                    {
                        *found = Some(inl.range.start());
                    }
                });
            };
            md_syntax::walk_blocks(&tree.blocks, |block| {
                if found.is_some() {
                    return;
                }
                match &block.kind {
                    BlockKind::Paragraph { inlines, .. } | BlockKind::Heading { inlines, .. } => {
                        visit(inlines, &mut found);
                    }
                    BlockKind::Table { header, rows, .. } => {
                        for row in std::iter::once(header).chain(rows.iter()) {
                            for cell in &row.cells {
                                visit(&cell.inlines, &mut found);
                            }
                        }
                    }
                    _ => {}
                }
            });
        }
        Target::Url(_) => {}
    }
    found
}

pub fn anchor(
    text: &str,
    fragment: &str,
) -> Option<usize> {
    if fragment.is_empty() {
        return Some(0);
    }
    let tree = md_syntax::parse(text, md_syntax_options());
    let fragment_lower = fragment.to_lowercase();
    let mut exact_id = None;
    let mut ci_id = None;
    let mut slug_match = None;
    md_syntax::walk_blocks(&tree.blocks, |block| {
        if let BlockKind::Heading {
            attributes,
            inlines,
            ..
        } = &block.kind
        {
            if let Some(id) = attributes.as_ref().and_then(|a| a.id.as_deref()) {
                if exact_id.is_none() && id == fragment {
                    exact_id = Some(block.range.start());
                } else if ci_id.is_none() && id.to_lowercase() == fragment_lower {
                    ci_id = Some(block.range.start());
                }
            }
            if slug_match.is_none() {
                let slug = md_syntax::heading_anchor(text, inlines);
                if slug == fragment_lower
                    || md_syntax::plain_text(text, inlines).to_lowercase() == fragment_lower
                {
                    slug_match = Some(block.range.start());
                }
            }
        }
    });
    if text.contains('<') {
        let html_doc = md_syntax::html::analyze_html(&text, &tree.blocks);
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
    Rule,
}

#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Format {
    pub visibility: Visibility,
    pub text: FormatText,
    pub heading: Option<usize>,
    pub modifiers: Effects,
    pub script: Option<Script>,
    pub foreground: Option<Color>,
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

pub struct Markdown {
    pub formats: Formats,
    pub links: Vec<Link>,
    pub tasks: Vec<Task>,
    pub images: Vec<Image>,
    pub tables: Vec<Range<usize>>,
    pub code_blocks: Vec<Range<usize>>,
    pub details: Vec<DetailsBlock>,
    pub hidden_lines: Vec<Range<usize>>,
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

    fn color(self) -> Color {
        match self {
            Self::Note => AnsiColor::Blue.into(),
            Self::Tip => AnsiColor::Green.into(),
            Self::Important => AnsiColor::Magenta.into(),
            Self::Warning => AnsiColor::Yellow.into(),
            Self::Caution => AnsiColor::Red.into(),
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
    QuoteBar(Color),
    AlertTag(Callout),
    Rule,
    Heading {
        level: usize,
        open_end: usize,
        close: Option<(usize, usize)>,
    },
    SetextHeading {
        level: usize,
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
    /// Applies text effects without hiding delimiters, used for merged HTML
    /// formatting runs (and container-clipped multiline HTML formatting) so
    /// deeply nested HTML tags stay O(N) and skip blockquote prefixes.
    Effect(Effects),
    Script {
        open: usize,
        close: usize,
        hide_delimiters: bool,
        kind: Option<Script>,
    },
    ScriptRun(Script),
    Color(Color),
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnclosingContainer {
    /// Blockquote with its `>` marker byte position on the list item's marker
    /// line, when present on that line.
    BlockQuote { marker_on_line: Option<usize> },
    /// Enclosing list item requiring `indent_cols` continuation columns.
    ListItem { indent_cols: usize, same_line: bool },
    /// Enclosing footnote definition requiring 4 continuation columns.
    FootnoteDefinition { same_line: bool },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnclosingListItem {
    /// Byte range of the list item's marker token (e.g. `-`, `1.`, `10)`).
    pub marker: Range<usize>,
    /// Bullet or ordered list kind for this list.
    pub kind: ListKind,
    /// True when the item has a parsed GFM task checkbox.
    pub is_task: bool,
    /// Enclosing containers wrapping this list item, from outermost to
    /// innermost.
    pub ancestors: Vec<EnclosingContainer>,
}

impl EnclosingListItem {
    pub fn enclosing_quote_depth(&self) -> usize {
        self.ancestors
            .iter()
            .filter(|a| matches!(a, EnclosingContainer::BlockQuote { .. }))
            .count()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BlockSpan {
    pub start: usize,
    pub body_start: Option<usize>,
    pub end: usize,
}

#[derive(Default)]
pub struct Index {
    spans: Vec<Span>,
    links: Vec<IndexLink>,
    images: Vec<Image>,
    no_images: Vec<Range<usize>>,
    no_spell: Vec<Range<usize>>,
    pub(crate) suppressed_blocks: Vec<BlockSpan>,
    pub(crate) setext_underlines: Vec<usize>,
    pub tables: Vec<Range<usize>>,
    pub code_blocks: Vec<Range<usize>>,
    pub details: Vec<DetailsBlock>,
    pub(crate) has_cross_block_html: bool,
}

impl Index {
    #[cfg(test)]
    pub fn span_count(&self) -> usize {
        self.spans.len()
    }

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

    fn push_no_spell(
        &mut self,
        range: Range<usize>,
    ) {
        if range.is_empty() {
            return;
        }
        if let Some(last) = self.no_spell.last_mut()
            && range.start >= last.start
            && range.start <= last.end
        {
            last.end = last.end.max(range.end);
        } else {
            self.no_spell.push(range);
        }
    }

    fn finalize_no_spell(&mut self) {
        merge_ranges(&mut self.no_spell);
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
