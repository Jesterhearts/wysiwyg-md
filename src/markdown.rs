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

mod syntax;
pub use syntax::SyntaxCache;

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

fn events(text: &str) -> impl Iterator<Item = (Event<'_>, Range<usize>)> {
    Parser::new_ext(
        text,
        Options::ENABLE_STRIKETHROUGH | Options::ENABLE_FOOTNOTES | Options::ENABLE_TABLES,
    )
    .into_offset_iter()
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

#[derive(Clone, Copy, Default)]
pub struct Format {
    pub hidden: bool,
    pub list_number: Option<u64>,
    pub heading: Option<usize>,
    pub modifiers: Modifier,
    pub foreground: Color,
}

pub struct Markdown {
    pub formats: Vec<Format>,
    pub links: Vec<Link>,
    pub tables: Vec<Range<usize>>,
}

// Byte offsets are shared by the parser, the edit buffer and hit testing.
pub fn formats(
    text: &str,
    cursor: usize,
    cache: &mut SyntaxCache,
) -> Markdown {
    let mut current = SyntaxCache::default();
    let mut tables = Vec::new();
    let mut links = Vec::new();
    let mut result = vec![Format::default(); text.len() + 1];
    let mut revealed = 0;
    // Bullet lists also need a stack entry so they pause the enclosing counter.
    let mut lists = Vec::new();
    let mut input = events(text);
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
                links.push(Link {
                    range,
                    target: Target::Url(url),
                });
                continue;
            }
            Event::FootnoteReference(name) => {
                links.push(Link {
                    range,
                    target: Target::Definition(name.into_string()),
                });
                continue;
            }
            Event::Start(Tag::FootnoteDefinition(name)) => {
                if let Some(end) = source.find("]:") {
                    links.push(Link {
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
                    number_item(&mut result, source, range.start, *next, cursor);
                    *next += 1;
                }
                continue;
            }
            Event::Start(Tag::Heading { level, .. }) => {
                heading(text, range.start, level as usize, cursor, &mut result);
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
        // Reveal the whole nested expression, including both pairs in _**x**_.
        if range.start < revealed || (range.start < cursor && cursor < range.end) {
            revealed = revealed.max(range.end);
            continue;
        }
        if width == 0 || source.len() <= 2 * width {
            continue;
        }
        hide(&mut result, range.start..range.start + width);
        hide(&mut result, range.end - width..range.end);
        for format in &mut result[range.start..range.end] {
            format.modifiers |= style;
        }
    }
    for link in &links {
        for format in &mut result[link.range.clone()] {
            format.modifiers |= Modifier::UNDERLINED;
        }
    }
    *cache = current;
    Markdown {
        formats: result,
        links,
        tables,
    }
}

fn number_item(
    formats: &mut [Format],
    source: &str,
    offset: usize,
    number: u64,
    cursor: usize,
) {
    // The parser includes optional indentation in the item range.
    let marker = source.trim_start_matches([' ', '\t']);
    let start = offset + (source.len() - marker.len());
    let digits = marker.bytes().take_while(u8::is_ascii_digit).count();
    let end = start + digits;
    // Keep the original digits editable, even when the preview is shorter.
    if digits == 0 || (start..=end).contains(&cursor) {
        return;
    }
    // Preserve individual click targets when the source is already correct.
    if marker[..digits] == number.to_string() {
        return;
    }
    formats[start].list_number = Some(number);
    hide(formats, start + 1..end);
}

fn hide(
    formats: &mut [Format],
    range: Range<usize>,
) {
    for format in &mut formats[range] {
        format.hidden = true;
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
        hide(formats, start..end - body.len());
        let trimmed = line.trim_end();
        let body = trimmed.trim_end_matches('#');
        if body.len() > level && body.ends_with([' ', '\t']) && body != trimmed {
            hide(formats, start + body.trim_end().len()..end);
        }
    }
}
