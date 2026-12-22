use std::ops::Range;

use pulldown_cmark::Event;
use pulldown_cmark::Options;
use pulldown_cmark::Parser;
use pulldown_cmark::Tag;
use pulldown_cmark::TagEnd;
use ratatui::style::Modifier;

#[derive(Clone, Copy, Default)]
pub struct Format {
    pub hidden: bool,
    pub list_number: Option<u64>,
    pub heading: Option<usize>,
    pub modifiers: Modifier,
}

// Byte offsets are shared by the parser, the edit buffer and hit testing.
pub fn formats(
    text: &str,
    cursor: usize,
) -> Vec<Format> {
    let mut result = vec![Format::default(); text.len() + 1];
    let mut revealed = 0;
    // Bullet lists also need a stack entry so they pause the enclosing counter.
    let mut lists = Vec::new();
    for (event, range) in Parser::new_ext(text, Options::ENABLE_STRIKETHROUGH).into_offset_iter() {
        let source = &text[range.clone()];
        let (width, style) = match event {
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
    result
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
