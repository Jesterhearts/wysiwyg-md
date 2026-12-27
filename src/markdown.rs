use std::ops::Range;
use std::sync::Arc;

use pulldown_cmark::BlockQuoteKind;
use pulldown_cmark::Event;
use pulldown_cmark::Parser;
use pulldown_cmark::Tag;
use pulldown_cmark::TagEnd;
use ratatui::style::Color;
use ratatui::style::Modifier;

mod common;
mod details;
mod format;
mod html_image;
mod parser;
mod preview;
mod syntax;

pub(crate) use common::advance_columns;
pub(crate) use common::collapsed_ref_end;
pub(crate) use common::find_bracket_label_close;
pub(crate) use common::leading_horizontal_ws_start;
pub(crate) use common::options;
pub(crate) use common::step_quote_marker;
pub use details::DetailsBlock;
pub use details::is_details_open;
pub(crate) use parser::frontmatter_end;
pub use parser::parse;
use parser::parse_fragment;
pub use preview::Preview;
pub use syntax::SyntaxCache;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HtmlDimension {
    Pixels(u32),
    Percent(u16),
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Hash)]
pub struct ImageSizeHint {
    pub width: Option<HtmlDimension>,
    pub height: Option<HtmlDimension>,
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

    #[cfg(test)]
    pub(crate) fn file_size(&self) -> ImageSizeHint {
        match &self.kind {
            ImageKind::File { size, .. } => *size,
            ImageKind::Math { .. } => panic!("expected file image, got math"),
        }
    }
}

#[derive(Clone)]
pub struct Link {
    pub range: Range<usize>,
    pub label: Option<Range<usize>>,
    pub target: Target,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Task {
    pub range: Range<usize>,
    pub checked: bool,
    pub revealed: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    Url(Arc<str>),
    Definition(String),
    Reference(String),
}

fn events(text: &str) -> impl Iterator<Item = (Event<'_>, Range<usize>)> {
    let body_start = frontmatter_end(text);
    Parser::new_ext(&text[body_start..], options())
        .into_offset_iter()
        .map(move |(event, range)| (event, range.start + body_start..range.end + body_start))
}

pub fn footnote(
    text: &str,
    target: &Target,
) -> Option<usize> {
    events(text).find_map(|(event, range)| {
        let (name, label) = match (event, target) {
            (Event::Start(Tag::FootnoteDefinition(name)), Target::Definition(label))
            | (Event::FootnoteReference(name), Target::Reference(label)) => (name, label),
            _ => return None,
        };
        (name.to_lowercase() == label.to_lowercase()).then_some(range.start)
    })
}

pub fn anchor(
    text: &str,
    fragment: &str,
) -> Option<usize> {
    if fragment.is_empty() {
        return Some(0);
    }
    let mut title = String::new();
    let mut start = None;
    let fragment = fragment.to_lowercase();
    for (event, range) in events(text) {
        match event {
            Event::Start(Tag::Heading { .. }) => {
                start = Some(range.start);
                title.clear();
            }
            Event::Text(s) | Event::Code(s) | Event::InlineMath(s) | Event::DisplayMath(s)
                if start.is_some() =>
            {
                title.push_str(&s);
            }
            Event::End(TagEnd::Heading(_)) => {
                let lowercase = title.to_lowercase();
                let slug: String = lowercase
                    .chars()
                    .filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_'))
                    .map(|c| if c == ' ' { '-' } else { c })
                    .collect();
                if slug == fragment || lowercase == fragment {
                    return start;
                }
                start = None;
            }
            _ => {}
        }
    }
    None
}

#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub enum Visibility {
    #[default]
    Visible,
    HiddenOpening,
    HiddenClosing,
}

#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Format {
    pub visibility: Visibility,
    pub list_number: Option<u64>,
    pub replacement: Option<&'static str>,
    pub rule: bool,
    pub heading: Option<usize>,
    pub modifiers: Modifier,
    pub foreground: Color,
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
    pub details: Vec<DetailsBlock>,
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
    fn from_kind(kind: BlockQuoteKind) -> Self {
        match kind {
            BlockQuoteKind::Note => Self::Note,
            BlockQuoteKind::Tip => Self::Tip,
            BlockQuoteKind::Important => Self::Important,
            BlockQuoteKind::Warning => Self::Warning,
            BlockQuoteKind::Caution => Self::Caution,
        }
    }

    fn color(self) -> Color {
        match self {
            Self::Note => Color::Blue,
            Self::Tip => Color::Green,
            Self::Important => Color::Magenta,
            Self::Warning => Color::Yellow,
            Self::Caution => Color::Red,
        }
    }

    fn tag(self) -> &'static str {
        match self {
            Self::Note => "[!note]",
            Self::Tip => "[!tip]",
            Self::Important => "[!important]",
            Self::Warning => "[!warning]",
            Self::Caution => "[!caution]",
        }
    }
}

#[derive(Clone, Copy)]
enum Style {
    Link(usize),
    Image(usize),
    Math {
        display: bool,
    },
    Task(bool),
    Bullet(u8),
    BlockQuote {
        depth: u8,
        container_col: u16,
        callout: Option<Callout>,
    },
    Rule,
    Heading(usize),
    Number(u64),
    Inline(usize, Modifier),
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BlockSpan {
    pub start: usize,
    pub body_start: Option<usize>,
    pub end: usize,
}

#[derive(Default)]
pub struct Index {
    spans: Vec<Span>,
    links: Vec<Link>,
    images: Vec<Image>,
    no_images: Vec<Range<usize>>,
    no_spell: Vec<Range<usize>>,
    pub(crate) suppressed_blocks: Vec<BlockSpan>,
    pub tables: Vec<Range<usize>>,
    pub details: Vec<DetailsBlock>,
    checkpoints: Vec<Range<usize>>,
    unresolved_link: bool,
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
        if let Some(last) = self.no_images.last_mut()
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
        if self.no_spell.len() <= 1 {
            return;
        }
        self.no_spell.sort_unstable_by_key(|r| (r.start, r.end));
        let mut merged: Vec<Range<usize>> = Vec::with_capacity(self.no_spell.len());
        for range in self.no_spell.drain(..) {
            if let Some(last) = merged.last_mut()
                && range.start <= last.end
            {
                last.end = last.end.max(range.end);
            } else {
                merged.push(range);
            }
        }
        self.no_spell = merged;
    }

    /// Sets `no_spell` to the complement of `spellable` within `0..total_len`.
    pub(super) fn set_no_spell_from_spellable(
        &mut self,
        total_len: usize,
        mut spellable: Vec<Range<usize>>,
    ) {
        self.no_spell.clear();
        if total_len == 0 {
            return;
        }
        if spellable.is_empty() {
            self.no_spell.push(0..total_len);
            return;
        }
        spellable.sort_unstable_by_key(|r| (r.start, r.end));
        let mut covered = 0usize;
        for range in spellable {
            let start = range.start.min(total_len);
            let end = range.end.min(total_len);
            if start >= end {
                continue;
            }
            if start > covered {
                self.no_spell.push(covered..start);
            }
            covered = covered.max(end);
        }
        if covered < total_len {
            self.no_spell.push(covered..total_len);
        }
    }

    fn link(
        &mut self,
        link: Link,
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
