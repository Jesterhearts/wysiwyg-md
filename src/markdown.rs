use std::cell::Cell;
use std::ops::Range;
use std::sync::Arc;

use pulldown_cmark::BlockQuoteKind;
use pulldown_cmark::CodeBlockKind;
use pulldown_cmark::Event;
use pulldown_cmark::LinkType;
use pulldown_cmark::Options;
use pulldown_cmark::Parser;
use pulldown_cmark::Tag;
use pulldown_cmark::TagEnd;
use ratatui::style::Color;
use ratatui::style::Modifier;

mod details;
mod html_image;
mod preview;
mod syntax;
pub use details::DetailsBlock;
pub use details::is_details_open;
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
pub struct Image {
    pub range: Range<usize>,
    pub src: String,
    pub alt: String,
    pub size: ImageSizeHint,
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

fn options() -> Options {
    Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_TABLES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_GFM
}

fn events(text: &str) -> impl Iterator<Item = (Event<'_>, Range<usize>)> {
    let body_start = leading_yaml_frontmatter(text).map_or(0, |fm| fm.full_end);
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
            Event::Text(s) | Event::Code(s) if start.is_some() => title.push_str(&s),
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

pub fn parse(
    text: &str,
    cache: &mut SyntaxCache,
) -> Index {
    parse_fragment(text, cache, true)
}

pub(super) fn parse_fragment(
    text: &str,
    cache: &mut SyntaxCache,
    allow_frontmatter: bool,
) -> Index {
    let mut current = SyntaxCache::default();
    let mut tables = Vec::new();
    let mut frontmatter: Option<DetailsBlock> = None;
    let mut result = Index::default();
    // Parse leading YAML frontmatter directly instead of enabling
    // ENABLE_YAML_STYLE_METADATA_BLOCKS globally, because pulldown-cmark also
    // accepts metadata blocks mid-document between ordinary horizontal rules.
    let body_start = if allow_frontmatter && let Some(fm) = leading_yaml_frontmatter(text) {
        result.suppressed_blocks.push(BlockSpan {
            start: 0,
            body_start: Some(0),
            end: fm.close_line_end,
        });
        result.no_image(0..fm.full_end);
        if fm.yaml_body.start < fm.yaml_body.end {
            let yaml_slice = &text[fm.yaml_body.clone()];
            let body_events =
                std::iter::once((Event::Text(yaml_slice.into()), fm.yaml_body.clone()));
            syntax::highlight("yaml", body_events, &mut result, cache, &mut current);
        }
        frontmatter = Some(DetailsBlock {
            range: 0..fm.close_line_end,
            open_tag: 0..fm.open_line_end,
            header: Some(0..fm.open_line_end),
            footer: Some(fm.close_line_start..fm.close_line_end),
            summary: "Frontmatter".into(),
            default_open: false,
        });
        fm.full_end
    } else {
        0
    };
    // Bullet lists also need a stack entry so they pause the enclosing counter.
    let mut lists = Vec::new();
    let mut image_stack: Vec<usize> = Vec::new();
    let mut link_stack: Vec<ActiveLink> = Vec::new();
    let mut heading_depth = 0usize;
    let mut table_depth = 0usize;
    let mut footnote_depth = 0usize;
    let mut quote_depth = 0u8;
    let mut html_state = html_image::HtmlScanState::default();
    let mut details_tags: Vec<details::DetailsTag> = Vec::new();
    let mut has_cross_block_html = false;
    let mut scanned_end = body_start;
    let depth = Cell::new(0usize);
    let mut checkpoints = Vec::new();
    // Let the parser distinguish inline links from reference syntax, including
    // shortcut links such as [label] that may resolve outside a local parse.
    let mut unresolved_link = false;
    let missing = |_: pulldown_cmark::BrokenLink<'_>| {
        unresolved_link = true;
        None
    };
    let parser =
        Parser::new_with_broken_link_callback(&text[body_start..], options(), Some(missing));
    // Observe the end of a fence even when the syntax highlighter consumes it.
    let mut input = parser
        .into_offset_iter()
        .map(|(event, range)| (event, range.start + body_start..range.end + body_start))
        .inspect(|(event, range)| match event {
            Event::Start(tag) => {
                if depth.get() == 0
                    && matches!(tag, Tag::Paragraph | Tag::Heading { .. })
                    && (range.start == 0
                        || text[..range.start].ends_with("\n\n")
                        || text[..range.start].ends_with("\n\r\n"))
                {
                    checkpoints.push(range.clone());
                }
                depth.set(depth.get() + 1);
            }
            Event::End(_) => depth.set(depth.get() - 1),
            _ => {}
        });
    while let Some((event, range)) = input.next() {
        // Reconcile source gaps consumed by pulldown-cmark without emitting
        // events (such as link reference definitions `[hidden]:\n-->` or
        // `</textarea>`) so closing HTML delimiters cannot disappear while
        // cross-block HTML state is active.
        if range.start > scanned_end && html_state.has_open_state() {
            html_state.break_delimiter_run();
            html_state.reconcile_closing_only(&text[scanned_end..range.start]);
            html_state.break_delimiter_run();
        }
        let advances_to_end = matches!(
            event,
            Event::Start(Tag::CodeBlock(_) | Tag::HtmlBlock | Tag::MetadataBlock(_))
        ) || !matches!(event, Event::Start(_));
        scanned_end = scanned_end.max(if advances_to_end {
            range.end
        } else {
            range.start
        });
        let source = &text[range.clone()];
        if matches!(
            event,
            Event::Start(_) | Event::End(_) | Event::SoftBreak | Event::HardBreak | Event::Rule
        ) {
            html_state.break_delimiter_run();
        }
        // Only disable incremental parsing when HTML state (raw-text element,
        // comment, or wrapping anchor) actually remains open across a top-level
        // block boundary, so self-contained comments like `<!-- toc -->` keep
        // fast local reparsing.
        if matches!(event, Event::End(_)) && depth.get() == 0 && html_state.has_open_state() {
            has_cross_block_html = true;
        }
        if let Some(active) = link_stack.last_mut()
            && !matches!(
                event,
                Event::Start(Tag::Link { .. }) | Event::End(TagEnd::Link)
            )
        {
            let mut end = range.end;
            if let Event::Start(Tag::Image { link_type, .. }) = &event
                && matches!(link_type, LinkType::Collapsed | LinkType::CollapsedUnknown)
                && text[end..].starts_with("[]")
            {
                end += 2;
            }
            active.child_end = active.child_end.max(end);
        }
        let (width, style) = match event {
            Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(info))) => {
                let without_lf = source.strip_suffix('\n').unwrap_or(source);
                let trimmed = without_lf.strip_suffix('\r').unwrap_or(without_lf);
                let end = range.start + trimmed.len();
                let body_start = source
                    .find('\n')
                    .map(|rel| range.start + rel + 1)
                    .filter(|&bs| bs <= end);
                result.suppressed_blocks.push(BlockSpan {
                    start: range.start,
                    body_start,
                    end,
                });
                result.no_image(range);
                html_state.advance_suppression_text(source);
                let body = input
                    .by_ref()
                    .take_while(|(event, _)| !matches!(event, Event::End(TagEnd::CodeBlock)));
                syntax::highlight(&info, body, &mut result, cache, &mut current);
                html_state.break_delimiter_run();
                if depth.get() == 0 && html_state.has_open_state() {
                    has_cross_block_html = true;
                }
                continue;
            }
            Event::Start(Tag::CodeBlock(CodeBlockKind::Indented)) => {
                let indent_start = leading_horizontal_ws_start(text, range.start);
                let without_lf = source.strip_suffix('\n').unwrap_or(source);
                let trimmed = without_lf.strip_suffix('\r').unwrap_or(without_lf);
                result.suppressed_blocks.push(BlockSpan {
                    start: indent_start,
                    body_start: Some(indent_start),
                    end: range.start + trimmed.len(),
                });
                result.no_image(range);
                let track_close = html_state.has_open_state();
                let mut body = String::new();
                for (inner, _) in input.by_ref() {
                    if matches!(inner, Event::End(TagEnd::CodeBlock)) {
                        break;
                    }
                    if track_close && let Event::Text(chunk) = inner {
                        body.push_str(&chunk);
                    }
                }
                if track_close && !body.is_empty() {
                    html_state.reconcile_closing_only(&body);
                }
                html_state.break_delimiter_run();
                if depth.get() == 0 && html_state.has_open_state() {
                    has_cross_block_html = true;
                }
                continue;
            }
            Event::Start(Tag::Table(_)) => {
                table_depth += 1;
                result.no_image(range.clone());
                // Leave the final line break to the normal page layout.
                let start = text[..range.start].rfind('\n').map_or(0, |i| i + 1);
                // A quote, list or footnote prefix belongs to the enclosing
                // block. Keep its source layout until we can lay it out
                // separately.
                if !text[start..range.start].trim().is_empty()
                    || source
                        .split_inclusive('\n')
                        .any(|line| line.trim_end_matches("\r\n").contains('\r'))
                {
                    continue;
                }
                let end = range.start + source.trim_end_matches(['\r', '\n']).len();
                tables.push(start..end);
                continue;
            }
            Event::End(TagEnd::Table) => {
                table_depth = table_depth.saturating_sub(1);
                continue;
            }
            Event::Start(Tag::Link {
                link_type,
                dest_url,
                ..
            }) => {
                let mut link_range = range;
                // pulldown-cmark excludes the trailing `[]` from collapsed
                // reference link ranges (`[docs][]`).
                if matches!(link_type, LinkType::Collapsed | LinkType::CollapsedUnknown)
                    && text[link_range.end..].starts_with("[]")
                {
                    link_range.end += 2;
                }
                let url = if link_type == LinkType::Email {
                    format!("mailto:{dest_url}")
                } else {
                    dest_url.into_string()
                };
                let (label, needs_label) = match link_type {
                    LinkType::Autolink | LinkType::Email => (
                        fixed_link_label(
                            &text[link_range.clone()],
                            link_range.start,
                            b'<',
                            b'>',
                            1,
                        ),
                        false,
                    ),
                    LinkType::Shortcut | LinkType::ShortcutUnknown => (
                        fixed_link_label(
                            &text[link_range.clone()],
                            link_range.start,
                            b'[',
                            b']',
                            1,
                        ),
                        false,
                    ),
                    LinkType::Collapsed | LinkType::CollapsedUnknown => (
                        collapsed_link_label(&text[link_range.clone()], link_range.start),
                        false,
                    ),
                    LinkType::Inline | LinkType::Reference | LinkType::ReferenceUnknown => {
                        (None, true)
                    }
                    _ => (None, false),
                };
                let idx = result.links.len();
                result.link(Link {
                    range: link_range.clone(),
                    label,
                    target: Target::Url(url.into()),
                });
                link_stack.push(ActiveLink {
                    idx,
                    range: link_range.clone(),
                    child_end: link_range.start.saturating_add(1),
                    needs_label,
                });
                continue;
            }
            Event::End(TagEnd::Link) => {
                if let Some(active) = link_stack.pop()
                    && active.needs_label
                    && let Some(close) =
                        find_link_label_close(text, &active.range, active.child_end)
                    && close > active.range.start + 1
                {
                    result.links[active.idx].label = Some(active.range.start + 1..close);
                }
                if image_stack.is_empty() && html_state.suppresses_images() {
                    html_state.reconcile_closing_only(source);
                }
                continue;
            }
            Event::FootnoteReference(name) => {
                result.link(Link {
                    range,
                    label: None,
                    target: Target::Definition(name.into_string()),
                });
                continue;
            }
            Event::Start(Tag::FootnoteDefinition(name)) => {
                footnote_depth += 1;
                if let Some(end) = source.find("]:") {
                    result.link(Link {
                        range: range.start..range.start + end + 2,
                        label: None,
                        target: Target::Reference(name.into_string()),
                    });
                }
                continue;
            }
            Event::End(TagEnd::FootnoteDefinition) => {
                footnote_depth = footnote_depth.saturating_sub(1);
                continue;
            }
            Event::Start(Tag::Image {
                link_type,
                dest_url,
                ..
            }) => {
                if heading_depth > 0 || table_depth > 0 || html_state.suppresses_images() {
                    // Track excluded images on `image_stack` so any HTML tags
                    // inside their alt descriptions cannot mutate document-wide
                    // HTML scanner state (such as opening `<title>` or `<a>`).
                    image_stack.push(usize::MAX);
                    continue;
                }
                // Keep outer image spans authoritative; ignore nested images in
                // alt text.
                if image_stack.is_empty() {
                    let mut img_range = range;
                    // pulldown-cmark excludes the trailing `[]` from collapsed
                    // reference image ranges (`![photo][]`).
                    if matches!(link_type, LinkType::Collapsed | LinkType::CollapsedUnknown)
                        && text[img_range.end..].starts_with("[]")
                    {
                        img_range.end += 2;
                    }
                    if let Some(target) = html_state.html_link.clone() {
                        result.link(Link {
                            range: img_range.clone(),
                            label: None,
                            target,
                        });
                    }
                    let idx = result.image(Image {
                        range: img_range,
                        src: dest_url.into_string(),
                        alt: String::new(),
                        size: ImageSizeHint::default(),
                    });
                    image_stack.push(idx);
                } else {
                    image_stack.push(usize::MAX);
                }
                continue;
            }
            Event::End(TagEnd::Image) => {
                if let Some(popped) = image_stack.pop()
                    && popped == usize::MAX
                    && image_stack.is_empty()
                    && html_state.suppresses_images()
                {
                    // Reconcile closing HTML delimiters against the full raw
                    // source of a suppressed image (including destination and
                    // title) so `![x](x.png "-->")` or `![x](-->)` closes the
                    // active HTML comment/CDATA/raw-text section.
                    html_state.reconcile_closing_only(source);
                }
                continue;
            }
            Event::Text(s) | Event::Code(s) if !image_stack.is_empty() => {
                // Scan raw source bytes so character references such as
                // `--&gt;` or `]]&gt;` cannot prematurely close an open HTML
                // comment or CDATA section.
                html_state.advance_suppression_text(source);
                if let Some(&idx) = image_stack.first()
                    && idx != usize::MAX
                {
                    result.images[idx].alt.push_str(&s);
                }
                continue;
            }
            Event::SoftBreak | Event::HardBreak if !image_stack.is_empty() => {
                if let Some(&idx) = image_stack.first()
                    && idx != usize::MAX
                {
                    result.images[idx].alt.push(' ');
                }
                continue;
            }
            _ if !image_stack.is_empty() => continue,
            Event::Start(Tag::HtmlBlock) => {
                let html_start = leading_horizontal_ws_start(text, range.start);
                let without_lf = source.strip_suffix('\n').unwrap_or(source);
                let trimmed = without_lf.strip_suffix('\r').unwrap_or(without_lf);
                result.suppressed_blocks.push(BlockSpan {
                    start: html_start,
                    body_start: Some(html_start),
                    end: range.start + trimmed.len(),
                });
                let collect = heading_depth == 0 && table_depth == 0;
                let mut normalized = String::new();
                let mut segments: Vec<(usize, Range<usize>)> = Vec::new();
                for (inner, inner_range) in input.by_ref() {
                    if matches!(inner, Event::End(TagEnd::HtmlBlock)) {
                        break;
                    }
                    if !collect {
                        continue;
                    }
                    match inner {
                        Event::Html(chunk) | Event::Text(chunk) if !chunk.is_empty() => {
                            let norm_start = normalized.len();
                            normalized.push_str(&chunk);
                            segments.push((norm_start, inner_range));
                        }
                        _ => {}
                    }
                }
                if collect && !normalized.is_empty() {
                    let scanned =
                        html_image::scan_images_with_state(&normalized, 0, &mut html_state);
                    // Insert each linked image's link and image spans together
                    // in ascending source order so Index::spans stays ordered.
                    for html_image::ScannedImage {
                        mut image,
                        link_target,
                    } in scanned.images
                    {
                        if let Some(mapped) = map_html_block_range(&segments, image.range) {
                            if let Some(target) = link_target {
                                result.link(Link {
                                    range: mapped.clone(),
                                    label: None,
                                    target,
                                });
                            }
                            image.range = mapped;
                            result.image(image);
                        }
                    }
                    for tag in scanned.details_tags {
                        if let Some(mapped) = map_details_tag(&segments, tag) {
                            details_tags.push(mapped);
                        }
                    }
                    if html_state.has_open_state() {
                        has_cross_block_html = true;
                    }
                }
                continue;
            }
            Event::InlineHtml(html) => {
                let scanned = html_image::scan_inline_html(&html, source, range, &mut html_state);
                if heading_depth == 0 && table_depth == 0 {
                    for html_image::ScannedImage { image, link_target } in scanned.images {
                        if let Some(target) = link_target {
                            result.link(Link {
                                range: image.range.clone(),
                                label: None,
                                target,
                            });
                        }
                        result.image(image);
                    }
                    details_tags.extend(scanned.details_tags);
                }
                continue;
            }
            Event::Start(Tag::List(start)) => {
                lists.push(start);
                continue;
            }
            Event::End(TagEnd::List(_)) => {
                lists.pop();
                continue;
            }
            Event::Start(Tag::BlockQuote(kind)) => {
                let container_col = if lists.is_empty() && footnote_depth == 0 {
                    0
                } else {
                    quote_container_col(text, range.start)
                };
                result.push(
                    range,
                    Style::BlockQuote {
                        depth: quote_depth,
                        container_col,
                        callout: kind.map(Callout::from_kind),
                    },
                );
                quote_depth = quote_depth.saturating_add(1);
                continue;
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                quote_depth = quote_depth.saturating_sub(1);
                continue;
            }
            Event::Rule => {
                let without_lf = source.strip_suffix('\n').unwrap_or(source);
                let trimmed = without_lf.strip_suffix('\r').unwrap_or(without_lf);
                result.suppressed_blocks.push(BlockSpan {
                    start: range.start,
                    body_start: Some(range.start),
                    end: range.start + trimmed.len(),
                });
                result.push(range, Style::Rule);
                continue;
            }
            Event::Start(Tag::Item) => {
                if let Some(Some(next)) = lists.last_mut() {
                    result.push(range, Style::Number(*next));
                    *next += 1;
                } else if matches!(lists.last(), Some(None)) {
                    let depth = lists
                        .iter()
                        .filter(|l| l.is_none())
                        .count()
                        .saturating_sub(1)
                        .min(2) as u8;
                    result.push(range, Style::Bullet(depth));
                }
                continue;
            }
            Event::TaskListMarker(checked) => {
                if range.len() == 3 && source.starts_with('[') && source.ends_with(']') {
                    result.push(range, Style::Task(checked));
                }
                continue;
            }
            Event::Start(Tag::Heading { level, .. }) => {
                heading_depth += 1;
                result.no_image(range.clone());
                result.push(range, Style::Heading(level as usize));
                continue;
            }
            Event::End(TagEnd::Heading(_)) => {
                heading_depth = heading_depth.saturating_sub(1);
                continue;
            }
            Event::Start(Tag::Emphasis) => (1, Modifier::ITALIC),
            Event::Start(Tag::Strong) => (2, Modifier::BOLD),
            Event::Start(Tag::Strikethrough) => (
                source.bytes().take_while(|&b| b == b'~').count().min(2),
                Modifier::CROSSED_OUT,
            ),
            Event::Code(_) => {
                html_state.advance_suppression_text(source);
                let ticks = source.bytes().take_while(|&b| b == b'`').count();
                if source.contains('\n') && range.len() >= 2 * ticks {
                    let start = range.start + ticks;
                    let line_end = text[range.end..]
                        .find('\n')
                        .map_or(text.len(), |i| range.end + i);
                    let end = text[range.end..line_end].trim_end_matches('\r').len() + range.end;
                    if let Some(prev) = result.suppressed_blocks.last_mut()
                        && prev.end >= start
                    {
                        prev.end = prev.end.max(end);
                    } else {
                        result.suppressed_blocks.push(BlockSpan {
                            start,
                            body_start: Some(start),
                            end,
                        });
                    }
                }
                (ticks, Modifier::REVERSED)
            }
            Event::Text(_) => {
                html_state.advance_suppression_text(source);
                continue;
            }
            _ => continue,
        };
        result.push(range, Style::Inline(width, style));
    }
    if scanned_end < text.len() && html_state.has_open_state() {
        html_state.break_delimiter_run();
        html_state.reconcile_closing_only(&text[scanned_end..]);
    }
    if html_state.has_open_state() {
        has_cross_block_html = true;
    }
    *cache = current;
    result.tables = tables;
    let mut blocks = details::build_blocks(text, details_tags);
    if let Some(fm) = frontmatter {
        blocks.insert(0, fm);
    }
    result.details = blocks;
    result.checkpoints = checkpoints;
    result.unresolved_link = unresolved_link;
    result.has_cross_block_html = has_cross_block_html;
    result
}

impl Index {
    pub fn formats(
        &self,
        text: &str,
        window: Range<usize>,
        cursor: usize,
        active_match: Option<&Range<usize>>,
    ) -> Markdown {
        let base = window.start;
        let mut result = vec![Format::default(); window.len() + 1];
        let mut revealed = 0;
        let mut links = Vec::new();
        let mut tasks = Vec::new();
        let mut images = Vec::new();
        let local_cursor = cursor.checked_sub(base).unwrap_or(usize::MAX);
        let first = self.spans.partition_point(|s| s.furthest_end <= base);
        let local = |i: usize| i.clamp(base, window.end) - base;
        let local_active = active_match
            .filter(|m| m.start < window.end && m.end > base)
            .map(|m| local(m.start)..local(m.end));
        for span in self.spans[first..]
            .iter()
            .take_while(|s| s.range.start < window.end)
        {
            let range = &span.range;
            if range.end <= base {
                continue;
            }
            let (width, style) = match span.style {
                Style::Link(i) => {
                    let link = &self.links[i];
                    links.push(link.clone());
                    for format in &mut result[local(range.start)..local(range.end)] {
                        format.modifiers |= Modifier::UNDERLINED;
                    }
                    if let Some(label) = &link.label {
                        let open = range.start..label.start;
                        let close = label.end..range.end;
                        let cursor_inside = range.start < cursor && cursor < range.end;
                        let match_in_syntax = active_match.is_some_and(|m| {
                            overlaps(m, open.clone()) || overlaps(m, close.clone())
                        });
                        if !cursor_inside && !match_in_syntax {
                            hide(
                                &mut result,
                                local(open.start)..local(open.end),
                                Visibility::HiddenOpening,
                            );
                            hide(
                                &mut result,
                                local(close.start)..local(close.end),
                                Visibility::HiddenClosing,
                            );
                        }
                    }
                    continue;
                }
                Style::Image(i) => {
                    images.push(self.images[i].clone());
                    continue;
                }
                Style::Task(checked) => {
                    if range.start >= base && range.end <= window.end {
                        let start = range.start - base;
                        let end = range.end - base;
                        let is_revealed = (range.start + 1..range.end).contains(&cursor)
                            || active_match.is_some_and(|m| overlaps(m, range.clone()));
                        tasks.push(Task {
                            range: range.clone(),
                            checked,
                            revealed: is_revealed,
                        });
                        if !is_revealed {
                            result[start].replacement =
                                Some(if checked { "\u{2611}" } else { "\u{2610}" });
                            result[start].foreground =
                                if checked { Color::Green } else { Color::Cyan };
                            hide(&mut result, start + 1..end, Visibility::HiddenClosing);
                        }
                    }
                    continue;
                }
                Style::Bullet(depth) => {
                    if range.start >= base {
                        bullet_item(
                            text,
                            base,
                            range.start..range.end.min(window.end),
                            depth,
                            cursor,
                            active_match,
                            &mut result,
                        );
                    }
                    continue;
                }
                Style::BlockQuote {
                    depth,
                    container_col,
                    callout,
                } => {
                    blockquote(
                        text,
                        base,
                        range,
                        depth,
                        container_col,
                        callout,
                        cursor,
                        active_match,
                        &mut result,
                    );
                    continue;
                }
                Style::Rule => {
                    if range.start >= base {
                        horizontal_rule(
                            text,
                            base,
                            range.start..range.end.min(window.end),
                            cursor,
                            active_match,
                            &mut result,
                        );
                    }
                    continue;
                }
                Style::Heading(level) => {
                    if range.start >= base {
                        heading(text, range.start - base, level, local_cursor, &mut result);
                    }
                    continue;
                }
                Style::Number(number) => {
                    if range.start >= base {
                        number_item(
                            &mut result,
                            &text[local(range.start)..local(range.end)],
                            range.start - base,
                            number,
                            local_cursor,
                            local_active.as_ref(),
                        );
                    }
                    continue;
                }
                Style::Color(color) => {
                    for format in &mut result[local(range.start)..local(range.end)] {
                        format.foreground = color;
                    }
                    continue;
                }
                Style::Inline(width, style) => (width, style),
            };
            if width == 0 || range.len() <= 2 * width {
                continue;
            }
            for format in &mut result[local(range.start)..local(range.end)] {
                format.modifiers |= style;
            }
            // Reveal the whole nested expression, including both pairs in
            // _**x**_.
            if range.start < revealed
                || (range.start < cursor && cursor < range.end)
                || active_match.is_some_and(|m| {
                    overlaps(m, range.start..range.start + width)
                        || overlaps(m, range.end - width..range.end)
                })
            {
                revealed = revealed.max(range.end);
                continue;
            }
            hide(
                &mut result,
                local(range.start)..local(range.start + width),
                Visibility::HiddenOpening,
            );
            hide(
                &mut result,
                local(range.end - width)..local(range.end),
                Visibility::HiddenClosing,
            );
        }
        let first_no_img = self.no_images.partition_point(|r| r.end <= base);
        for range in self.no_images[first_no_img..]
            .iter()
            .take_while(|r| r.start < window.end)
        {
            for format in &mut result[local(range.start)..local(range.end)] {
                format.no_image = true;
            }
        }
        let first = self.tables.partition_point(|r| r.start < base);
        let tables = self.tables[first..]
            .iter()
            .take_while(|r| r.start < window.end)
            .cloned()
            .collect();
        let details = self
            .details
            .iter()
            .filter(|d| d.range.end > base && d.range.start < window.end)
            .cloned()
            .collect();
        Markdown {
            formats: Formats {
                start: base,
                bytes: result,
            },
            links,
            tasks,
            images,
            tables,
            details,
        }
    }
}

fn overlaps(
    a: &Range<usize>,
    b: Range<usize>,
) -> bool {
    a.start < b.end && b.start < a.end
}

fn number_item(
    formats: &mut [Format],
    source: &str,
    offset: usize,
    number: u64,
    cursor: usize,
    active_match: Option<&Range<usize>>,
) {
    // The parser includes optional indentation in the item range.
    let marker = source.trim_start_matches([' ', '\t']);
    let start = offset + (source.len() - marker.len());
    let digits = marker.bytes().take_while(u8::is_ascii_digit).count();
    let end = start + digits;
    // Keep the original digits editable, even when the preview is shorter.
    if digits == 0
        || (start..=end).contains(&cursor)
        || active_match.is_some_and(|m| m.start < end && start < m.end)
    {
        return;
    }
    // Preserve individual click targets when the source is already correct.
    if marker[..digits] == number.to_string() {
        return;
    }
    formats[start].list_number = Some(number);
    hide(formats, start + 1..end, Visibility::HiddenClosing);
}

fn bullet_item(
    text: &str,
    base: usize,
    range: Range<usize>,
    depth: u8,
    cursor: usize,
    active_match: Option<&Range<usize>>,
    formats: &mut [Format],
) {
    let source = &text[range.start - base..range.end - base];
    let ws = source.len() - source.trim_start_matches([' ', '\t']).len();
    let rest = &source[ws..];
    let Some(marker) = rest.as_bytes().first().copied() else {
        return;
    };
    if !matches!(marker, b'-' | b'*' | b'+') {
        return;
    }
    if rest
        .as_bytes()
        .get(1)
        .is_some_and(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
    {
        return;
    }
    let pos = range.start + ws;
    if (pos..=pos + 1).contains(&cursor) || active_match.is_some_and(|m| overlaps(m, pos..pos + 1))
    {
        return;
    }
    let local = pos - base;
    formats[local].replacement = Some(match depth {
        0 => "\u{2022}",
        1 => "\u{25E6}",
        _ => "\u{25AA}",
    });
    formats[local].foreground = Color::Cyan;
}

#[allow(clippy::too_many_arguments)]
fn blockquote(
    text: &str,
    base: usize,
    range: &Range<usize>,
    depth: u8,
    container_col: u16,
    callout: Option<Callout>,
    cursor: usize,
    active_match: Option<&Range<usize>>,
    formats: &mut [Format],
) {
    let color = callout.map_or(Color::DarkGray, Callout::color);
    let win_end = base + text.len();
    let scan_end = range.end.min(win_end) - base;
    let first_line_start = if range.start >= base {
        text[..range.start - base].rfind('\n').map_or(0, |i| i + 1)
    } else {
        0
    };
    let mut line_start = first_line_start;
    while line_start < scan_end {
        let line_end = text[line_start..scan_end]
            .find('\n')
            .map_or(scan_end, |i| line_start + i);
        let raw_line = text[line_start..line_end].trim_end_matches('\r');
        let line_len = raw_line.len();
        let is_first_line =
            base + line_start <= range.start && range.start < base + line_start + line_len;
        let bar_rel = if is_first_line {
            let rel = range.start - (base + line_start);
            (raw_line.as_bytes().get(rel) == Some(&b'>'))
                .then_some(rel)
                .or_else(|| nth_quote_marker(raw_line, depth, container_col))
        } else {
            nth_quote_marker(raw_line, depth, container_col)
        };
        if let Some(bar_rel) = bar_rel {
            let bar_local = line_start + bar_rel;
            let bar_global = base + bar_local;
            if bar_global >= range.start && bar_global < range.end {
                let revealed = (bar_global..=bar_global + 1).contains(&cursor)
                    || active_match.is_some_and(|m| overlaps(m, bar_global..bar_global + 1));
                if !revealed {
                    formats[bar_local].replacement = Some("\u{2502}");
                    formats[bar_local].foreground = color;
                }
            }
            if let Some(kind) = callout
                && is_first_line
            {
                style_callout_header(
                    raw_line,
                    bar_rel + 1,
                    base + line_start,
                    line_start,
                    kind,
                    cursor,
                    active_match,
                    formats,
                );
            }
        }
        line_start = if line_end < scan_end {
            line_end + 1
        } else {
            scan_end
        };
    }
}

fn leading_horizontal_ws_start(
    text: &str,
    offset: usize,
) -> usize {
    let bytes = text.as_bytes();
    let mut start = offset.min(bytes.len());
    while start > 0 && matches!(bytes[start - 1], b' ' | b'\t') {
        start -= 1;
    }
    start
}

fn quote_container_col(
    text: &str,
    quote_start: usize,
) -> u16 {
    let line_start = text[..quote_start].rfind('\n').map_or(0, |i| i + 1);
    let mut col = 0usize;
    for b in text.as_bytes()[line_start..quote_start].iter().copied() {
        if b == b'\t' {
            col = (col / 4 + 1) * 4;
        } else {
            col += 1;
        }
    }
    col.min(u16::MAX as usize) as u16
}

fn nth_quote_marker(
    line: &str,
    depth: u8,
    container_col: u16,
) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut col = 0usize;
    let mut seen = 0u8;
    let mut base_col = usize::from(container_col);
    while i < bytes.len() {
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
            if bytes[i] == b'\t' {
                col = (col / 4 + 1) * 4;
            } else {
                col += 1;
            }
            i += 1;
        }
        // CommonMark allows at most 3 columns of indentation past the enclosing
        // container before a '>' marker; deeper indentation is lazy paragraph
        // text or indented code rather than a quote marker.
        if col > base_col + 3 {
            return None;
        }
        if i < bytes.len() && bytes[i] == b'>' {
            if seen == depth {
                return Some(i);
            }
            seen += 1;
            i += 1;
            col += 1;
            // Consume the single optional space/column after '>' before
            // checking indentation for any nested quote marker.
            let min_base = usize::from(container_col);
            if i < bytes.len() && bytes[i] == b' ' {
                i += 1;
                col += 1;
            } else if i < bytes.len() && bytes[i] == b'\t' {
                let next_tab = (col / 4 + 1) * 4;
                if next_tab - col == 1 {
                    i += 1;
                    col = next_tab;
                } else {
                    // Tab expands to multiple spaces; one space belongs to '>'
                    // and the rest count toward the next marker's indentation.
                    base_col = (col + 1).max(min_base);
                    col = next_tab;
                    i += 1;
                    continue;
                }
            }
            base_col = col.max(min_base);
        } else {
            return None;
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn style_callout_header(
    line: &str,
    after_bar: usize,
    line_global: usize,
    line_local: usize,
    kind: Callout,
    cursor: usize,
    active_match: Option<&Range<usize>>,
    formats: &mut [Format],
) {
    let rest = &line[after_bar..];
    let ws = rest.len() - rest.trim_start_matches([' ', '\t']).len();
    let trimmed = &rest[ws..];
    let tag = kind.tag();
    if trimmed.len() < tag.len() || !trimmed[..tag.len()].eq_ignore_ascii_case(tag) {
        return;
    }
    if !trimmed[tag.len()..].trim().is_empty() {
        return;
    }
    let tag_local_start = line_local + after_bar + ws;
    let tag_local_end = tag_local_start + tag.len();
    let tag_global_start = line_global + after_bar + ws;
    let tag_global_end = tag_global_start + tag.len();
    let color = kind.color();
    for format in &mut formats[tag_local_start..tag_local_end] {
        format.modifiers |= Modifier::BOLD;
        format.foreground = color;
    }
    let revealed = (tag_global_start..=tag_global_end).contains(&cursor)
        || active_match.is_some_and(|m| overlaps(m, tag_global_start..tag_global_end));
    if !revealed {
        hide(
            formats,
            tag_local_start..tag_local_start + 2,
            Visibility::HiddenOpening,
        );
        hide(
            formats,
            tag_local_end - 1..tag_local_end,
            Visibility::HiddenClosing,
        );
    }
}

fn horizontal_rule(
    text: &str,
    base: usize,
    range: Range<usize>,
    cursor: usize,
    active_match: Option<&Range<usize>>,
    formats: &mut [Format],
) {
    let local_start = range.start - base;
    let raw = text[local_start..range.end - base].trim_end_matches(['\r', '\n']);
    if raw.is_empty() {
        return;
    }
    let ws = raw.len() - raw.trim_start_matches([' ', '\t']).len();
    if ws >= raw.len() {
        return;
    }
    let full_line_start = text[..local_start].rfind('\n').map_or(0, |i| i + 1);
    let local_end = local_start + raw.len();
    let global_line_start = base + full_line_start;
    let global_line_end = base + local_end;
    if (global_line_start..=global_line_end).contains(&cursor)
        || active_match.is_some_and(|m| overlaps(m, global_line_start..global_line_end))
    {
        return;
    }
    let marker = local_start + ws;
    formats[marker].rule = true;
    formats[marker].foreground = Color::DarkGray;
    if marker + 1 < local_end {
        hide(formats, marker + 1..local_end, Visibility::HiddenClosing);
    }
}

struct ActiveLink {
    idx: usize,
    range: Range<usize>,
    child_end: usize,
    needs_label: bool,
}

fn fixed_link_label(
    source: &str,
    range_start: usize,
    open: u8,
    close: u8,
    tail_len: usize,
) -> Option<Range<usize>> {
    let bytes = source.as_bytes();
    if bytes.len() <= 1 + tail_len || bytes[0] != open || bytes[bytes.len() - 1] != close {
        return None;
    }
    Some(range_start + 1..range_start + bytes.len() - tail_len)
}

fn collapsed_link_label(
    source: &str,
    range_start: usize,
) -> Option<Range<usize>> {
    if source.starts_with('[') && source.ends_with("][]") && source.len() > 4 {
        Some(range_start + 1..range_start + source.len() - 3)
    } else {
        None
    }
}

fn find_link_label_close(
    text: &str,
    link_range: &Range<usize>,
    child_end: usize,
) -> Option<usize> {
    let bytes = text.as_bytes();
    if bytes.get(link_range.start) != Some(&b'[') {
        return None;
    }
    let start = child_end.clamp(link_range.start + 1, link_range.end);
    if start < link_range.end && bytes[start] == b']' {
        return Some(start);
    }
    let mut i = start;
    while i < link_range.end {
        match bytes[i] {
            b'\\' => i += 2,
            b']' => return Some(i),
            _ => i += 1,
        }
    }
    None
}

pub(crate) fn frontmatter_end(text: &str) -> usize {
    leading_yaml_frontmatter(text).map_or(0, |fm| fm.full_end)
}

struct LeadingFrontmatter {
    open_line_end: usize,
    yaml_body: Range<usize>,
    close_line_start: usize,
    close_line_end: usize,
    full_end: usize,
}

fn leading_yaml_frontmatter(text: &str) -> Option<LeadingFrontmatter> {
    let first_lf = text.find('\n')?;
    let open_line = text[..first_lf].trim_end_matches('\r');
    if open_line.trim_end_matches([' ', '\t']) != "---" {
        return None;
    }
    let open_line_end = open_line.len();
    let body_start = first_lf + 1;
    let mut pos = body_start;
    while pos < text.len() {
        let next_lf = text[pos..].find('\n').map(|i| pos + i);
        let raw_end = next_lf.unwrap_or(text.len());
        let line = text[pos..raw_end].trim_end_matches('\r');
        let trimmed = line.trim_end_matches([' ', '\t']);
        if trimmed == "---" || trimmed == "..." {
            let close_line_end = pos + line.len();
            let full_end = next_lf.map_or(text.len(), |lf| lf + 1);
            return Some(LeadingFrontmatter {
                open_line_end,
                yaml_body: body_start..pos,
                close_line_start: pos,
                close_line_end,
                full_end,
            });
        }
        // A blank line immediately after the opening '---' means it is an
        // ordinary horizontal rule, not a YAML frontmatter block.
        if pos == body_start && trimmed.is_empty() {
            return None;
        }
        pos = next_lf.map_or(text.len(), |lf| lf + 1);
    }
    None
}

fn hide(
    formats: &mut [Format],
    range: Range<usize>,
    visibility: Visibility,
) {
    for format in &mut formats[range] {
        format.visibility = visibility;
    }
}

fn heading(
    text: &str,
    start: usize,
    level: usize,
    cursor: usize,
    formats: &mut [Format],
) {
    let line = text[start..]
        .split('\n')
        .next()
        .unwrap()
        .trim_end_matches('\r');
    // CommonMark also accepts bare hashes and Setext headings.
    if !line.starts_with(&"#".repeat(level))
        || !matches!(line.as_bytes().get(level), Some(b' ' | b'\t'))
    {
        return;
    }
    let first = text[..start].rfind('\n').map_or(0, |i| i + 1);
    let end = start + line.len();
    for format in &mut formats[first..=end] {
        format.heading = Some(level);
        format.modifiers |= Modifier::BOLD;
    }
    if !(first..=end).contains(&cursor) {
        let body = line[level..].trim_start_matches([' ', '\t']);
        hide(formats, start..end - body.len(), Visibility::HiddenOpening);
        let trimmed = line.trim_end();
        let body = trimmed.trim_end_matches('#');
        if body.len() > level && body.ends_with([' ', '\t']) && body != trimmed {
            hide(
                formats,
                start + body.trim_end().len()..end,
                Visibility::HiddenClosing,
            );
        }
    }
}

fn map_details_tag(
    segments: &[(usize, Range<usize>)],
    tag: details::DetailsTag,
) -> Option<details::DetailsTag> {
    match tag {
        details::DetailsTag::OpenDetails {
            range,
            default_open,
        } => Some(details::DetailsTag::OpenDetails {
            range: map_html_block_range(segments, range)?,
            default_open,
        }),
        details::DetailsTag::CloseDetails { range } => Some(details::DetailsTag::CloseDetails {
            range: map_html_block_range(segments, range)?,
        }),
        details::DetailsTag::OpenSummary { range } => Some(details::DetailsTag::OpenSummary {
            range: map_html_block_range(segments, range)?,
        }),
        details::DetailsTag::CloseSummary { range } => Some(details::DetailsTag::CloseSummary {
            range: map_html_block_range(segments, range)?,
        }),
    }
}

fn map_html_block_range(
    segments: &[(usize, Range<usize>)],
    norm_range: Range<usize>,
) -> Option<Range<usize>> {
    if segments.is_empty() || norm_range.is_empty() {
        return None;
    }
    let map_byte = |pos: usize, inclusive_end: bool| -> Option<usize> {
        let idx = segments
            .partition_point(|(norm_start, _)| *norm_start <= pos)
            .checked_sub(1)?;
        let (norm_start, src) = &segments[idx];
        let delta = pos - norm_start;
        let offset = src.start.saturating_add(delta + usize::from(inclusive_end));
        Some(offset.min(src.end))
    };
    let start = map_byte(norm_range.start, false)?;
    let end = map_byte(norm_range.end - 1, true)?;
    (start < end).then_some(start..end)
}
