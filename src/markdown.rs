use std::ops::Range;

use pulldown_cmark::CodeBlockKind;
use pulldown_cmark::Event;
use pulldown_cmark::LinkType;
use pulldown_cmark::Options;
use pulldown_cmark::Parser;
use pulldown_cmark::Tag;
use pulldown_cmark::TagEnd;
use ratatui::style::Color;
use ratatui::style::Modifier;

mod preview;
mod syntax;
pub use preview::Preview;
pub use syntax::SyntaxCache;

#[derive(Clone)]
pub struct Link {
    pub range: Range<usize>,
    pub target: Target,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    Url(String),
    Definition(String),
    Reference(String),
}

fn options() -> Options {
    Options::ENABLE_STRIKETHROUGH | Options::ENABLE_FOOTNOTES | Options::ENABLE_TABLES
}

fn events(text: &str) -> impl Iterator<Item = (Event<'_>, Range<usize>)> {
    Parser::new_ext(text, options()).into_offset_iter()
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
    pub heading: Option<usize>,
    pub modifiers: Modifier,
    pub foreground: Color,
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
    pub tables: Vec<Range<usize>>,
}

#[derive(Clone, Copy)]
enum Style {
    Link(usize),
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

#[derive(Default)]
pub struct Index {
    spans: Vec<Span>,
    links: Vec<Link>,
    pub tables: Vec<Range<usize>>,
    checkpoints: Vec<Range<usize>>,
    unresolved_link: bool,
}

impl Index {
    fn link(
        &mut self,
        link: Link,
    ) {
        self.push(link.range.clone(), Style::Link(self.links.len()));
        self.links.push(link);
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
    let mut current = SyntaxCache::default();
    let mut tables = Vec::new();
    let mut result = Index::default();
    // Bullet lists also need a stack entry so they pause the enclosing counter.
    let mut lists = Vec::new();
    let mut depth = 0;
    let mut checkpoints = Vec::new();
    // Let the parser distinguish inline links from reference syntax, including
    // shortcut links such as [label] that may resolve outside a local parse.
    let mut unresolved_link = false;
    let missing = |_: pulldown_cmark::BrokenLink<'_>| {
        unresolved_link = true;
        None
    };
    let parser = Parser::new_with_broken_link_callback(text, options(), Some(missing));
    // Observe the end of a fence even when the syntax highlighter consumes it.
    let mut input = parser
        .into_offset_iter()
        .inspect(|(event, range)| match event {
            Event::Start(tag) => {
                if depth == 0
                    && matches!(tag, Tag::Paragraph | Tag::Heading { .. })
                    && (range.start == 0
                        || text[..range.start].ends_with("\n\n")
                        || text[..range.start].ends_with("\n\r\n"))
                {
                    checkpoints.push(range.clone());
                }
                depth += 1;
            }
            Event::End(_) => depth -= 1,
            _ => {}
        });
    while let Some((event, range)) = input.next() {
        let source = &text[range.clone()];
        let (width, style) = match event {
            Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(info))) => {
                let body = input
                    .by_ref()
                    .take_while(|(event, _)| !matches!(event, Event::End(TagEnd::CodeBlock)));
                syntax::highlight(&info, body, &mut result, cache, &mut current);
                continue;
            }
            Event::Start(Tag::Table(_)) => {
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
            Event::Start(Tag::Link {
                link_type,
                dest_url,
                ..
            }) => {
                let url = if link_type == LinkType::Email {
                    format!("mailto:{dest_url}")
                } else {
                    dest_url.into_string()
                };
                result.link(Link {
                    range,
                    target: Target::Url(url),
                });
                continue;
            }
            Event::FootnoteReference(name) => {
                result.link(Link {
                    range,
                    target: Target::Definition(name.into_string()),
                });
                continue;
            }
            Event::Start(Tag::FootnoteDefinition(name)) => {
                if let Some(end) = source.find("]:") {
                    result.link(Link {
                        range: range.start..range.start + end + 2,
                        target: Target::Reference(name.into_string()),
                    });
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
            Event::Start(Tag::Item) => {
                if let Some(Some(next)) = lists.last_mut() {
                    result.push(range, Style::Number(*next));
                    *next += 1;
                }
                continue;
            }
            Event::Start(Tag::Heading { level, .. }) => {
                result.push(range, Style::Heading(level as usize));
                continue;
            }
            Event::Start(Tag::Emphasis) => (1, Modifier::ITALIC),
            Event::Start(Tag::Strong) => (2, Modifier::BOLD),
            Event::Start(Tag::Strikethrough) => (
                source.bytes().take_while(|&b| b == b'~').count().min(2),
                Modifier::CROSSED_OUT,
            ),
            Event::Code(_) => (
                source.bytes().take_while(|&b| b == b'`').count(),
                Modifier::REVERSED,
            ),
            _ => continue,
        };
        result.push(range, Style::Inline(width, style));
    }
    *cache = current;
    result.tables = tables;
    result.checkpoints = checkpoints;
    result.unresolved_link = unresolved_link;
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
                    links.push(self.links[i].clone());
                    for format in &mut result[local(range.start)..local(range.end)] {
                        format.modifiers |= Modifier::UNDERLINED;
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
            // Reveal the whole nested expression, including both pairs in
            // _**x**_.
            if range.start < revealed
                || (range.start < cursor && cursor < range.end)
                || (width > 0
                    && range.len() > 2 * width
                    && active_match.is_some_and(|m| {
                        overlaps(m, range.start..range.start + width)
                            || overlaps(m, range.end - width..range.end)
                    }))
            {
                revealed = revealed.max(range.end);
                continue;
            }
            if width == 0 || range.len() <= 2 * width {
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
            for format in &mut result[local(range.start)..local(range.end)] {
                format.modifiers |= style;
            }
        }
        let first = self.tables.partition_point(|r| r.start < base);
        let tables = self.tables[first..]
            .iter()
            .take_while(|r| r.start < window.end)
            .cloned()
            .collect();
        Markdown {
            formats: Formats {
                start: base,
                bytes: result,
            },
            links,
            tables,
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
