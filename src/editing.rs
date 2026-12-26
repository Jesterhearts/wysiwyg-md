use std::ops::Range;

use crop::Rope;

use crate::markdown::BlockContext;
use crate::markdown::frontmatter_end;
use crate::selection::Selection;

#[derive(Clone, Debug, PartialEq)]
pub struct EditOp {
    pub range: Range<usize>,
    pub replacement: String,
    pub selection: Selection,
}

pub fn toggle_inline(
    source: &str,
    selection: Selection,
    marker: &str,
) -> EditOp {
    let range = selection.range();
    let m = marker.len();
    let body_start = frontmatter_end(source);
    if !range.is_empty() {
        if range.end <= body_start {
            return EditOp {
                range: range.start..range.start,
                replacement: String::new(),
                selection,
            };
        }
        let clipped = range.start.max(body_start)..range.end;
        let trimmed = trim_range(source, &clipped);
        if trimmed.is_empty() {
            return EditOp {
                range: range.start..range.start,
                replacement: String::new(),
                selection,
            };
        }
        // Parse the document body once to find editable inline spans and
        // existing emphasis/strong ranges in O(N) total time.
        let parsed = ParsedDoc::parse(source, body_start, &clipped);
        if parsed.blocks.is_empty() {
            return EditOp {
                range: range.start..range.start,
                replacement: String::new(),
                selection,
            };
        }
        if parsed.blocks.len() >= 2 {
            return toggle_inline_blocks(source, &parsed, marker);
        }
        if let Some(block) = parsed.blocks.first()
            && *block != trimmed
        {
            return toggle_inline_single(source, block, block, &parsed, marker);
        }
        return toggle_inline_single(source, &clipped, &trimmed, &parsed, marker);
    }

    let cursor = range.start;
    if cursor < body_start {
        return EditOp {
            range: cursor..cursor,
            replacement: String::new(),
            selection,
        };
    }
    let parsed = ParsedDoc::parse(source, body_start, &(cursor..cursor));
    if has_surrounding_marker(source, &(cursor..cursor), &parsed, marker).is_some() {
        return EditOp {
            range: cursor - m..cursor + m,
            replacement: String::new(),
            selection: Selection::at(cursor - m),
        };
    }
    EditOp {
        range: cursor..cursor,
        replacement: format!("{marker}{marker}"),
        selection: Selection::at(cursor + m),
    }
}

fn toggle_inline_single(
    source: &str,
    range: &Range<usize>,
    trimmed: &Range<usize>,
    parsed: &ParsedDoc,
    marker: &str,
) -> EditOp {
    let m = marker.len();
    let selected = &source[range.clone()];
    if has_enclosed_marker(source, range, parsed, marker) {
        let inner = &selected[m..selected.len() - m];
        return EditOp {
            range: range.clone(),
            replacement: inner.to_owned(),
            selection: Selection {
                anchor: range.start,
                cursor: range.start + inner.len(),
                drag_reveal: None,
            },
        };
    }
    if let Some(outer) = has_surrounding_marker(source, range, parsed, marker) {
        return EditOp {
            range: outer.clone(),
            replacement: selected.to_owned(),
            selection: Selection {
                anchor: outer.start,
                cursor: outer.start + selected.len(),
                drag_reveal: None,
            },
        };
    }
    let inner = &source[trimmed.clone()];
    if has_enclosed_marker(source, trimmed, parsed, marker) {
        let unwrapped = &inner[m..inner.len() - m];
        return EditOp {
            range: trimmed.clone(),
            replacement: unwrapped.to_owned(),
            selection: Selection {
                anchor: trimmed.start,
                cursor: trimmed.start + unwrapped.len(),
                drag_reveal: None,
            },
        };
    }
    if let Some(outer) = has_surrounding_marker(source, trimmed, parsed, marker) {
        return EditOp {
            range: outer.clone(),
            replacement: inner.to_owned(),
            selection: Selection {
                anchor: outer.start,
                cursor: outer.start + inner.len(),
                drag_reveal: None,
            },
        };
    }
    let (replacement, delim_len, inner_len) = wrap_emphasis(source, trimmed, marker);
    EditOp {
        range: trimmed.clone(),
        replacement,
        selection: Selection {
            anchor: trimmed.start + delim_len,
            cursor: trimmed.start + delim_len + inner_len,
            drag_reveal: None,
        },
    }
}

fn wrap_emphasis(
    source: &str,
    range: &Range<usize>,
    marker: &str,
) -> (String, usize, usize) {
    let inner = &source[range.clone()];
    let m = marker.len();
    let base_body = escape_trailing_backslash(inner);
    let primary = format!("{marker}{base_body}{marker}");
    if wraps_emphasis_cleanly(inner, &primary, marker) {
        return (primary, m, base_body.len());
    }

    // Try the alternate delimiter (_ / __) when literal asterisks inside
    // `inner` would pair with * / **, provided it is not intraword.
    let alt = match marker {
        "*" => Some("_"),
        "**" => Some("__"),
        _ => None,
    };
    if let Some(alt_marker) = alt {
        let before_alnum = source[..range.start]
            .chars()
            .next_back()
            .is_some_and(char::is_alphanumeric);
        let after_alnum = source[range.end..]
            .chars()
            .next()
            .is_some_and(char::is_alphanumeric);
        if !before_alnum && !after_alnum {
            let candidate = format!("{alt_marker}{base_body}{alt_marker}");
            if wraps_emphasis_cleanly(inner, &candidate, marker) {
                return (candidate, alt_marker.len(), base_body.len());
            }
        }
    }

    // Fall back to escaping literal marker characters that are outside parsed
    // emphasis/code spans in `inner`.
    let escaped = escape_literal_asterisks(&base_body);
    let replacement = format!("{marker}{escaped}{marker}");
    (replacement, m, escaped.len())
}

fn escape_trailing_backslash(inner: &str) -> String {
    let trailing_bs = inner.bytes().rev().take_while(|&b| b == b'\\').count();
    if trailing_bs % 2 == 1 {
        format!("{inner}\\")
    } else {
        inner.to_owned()
    }
}

fn wraps_emphasis_cleanly(
    original: &str,
    wrapped: &str,
    marker: &str,
) -> bool {
    use pulldown_cmark::Event;
    use pulldown_cmark::Options;
    use pulldown_cmark::Parser;
    use pulldown_cmark::Tag;

    let opts = Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS;
    let mut covers_all = false;
    let mut wrapped_text = String::new();
    for (event, range) in Parser::new_ext(wrapped, opts).into_offset_iter() {
        match event {
            Event::Start(Tag::Emphasis) if marker == "*" && range == (0..wrapped.len()) => {
                covers_all = true;
            }
            Event::Start(Tag::Strong) if marker == "**" && range == (0..wrapped.len()) => {
                covers_all = true;
            }
            Event::Text(t) | Event::Code(t) => wrapped_text.push_str(&t),
            _ => {}
        }
    }
    if !covers_all {
        return false;
    }
    let mut original_text = String::new();
    for event in Parser::new_ext(original, opts) {
        if let Event::Text(t) | Event::Code(t) = event {
            original_text.push_str(&t);
        }
    }
    wrapped_text == original_text
}

fn escape_literal_asterisks(inner: &str) -> String {
    use pulldown_cmark::Event;
    use pulldown_cmark::Options;
    use pulldown_cmark::Parser;
    use pulldown_cmark::Tag;

    let opts = Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS;
    let mut protected = vec![false; inner.len()];
    for (event, range) in Parser::new_ext(inner, opts).into_offset_iter() {
        if matches!(
            event,
            Event::Code(_) | Event::Start(Tag::Emphasis | Tag::Strong)
        ) {
            for flag in &mut protected[range.start.min(inner.len())..range.end.min(inner.len())] {
                *flag = true;
            }
        }
    }
    let mut out = String::with_capacity(inner.len() + 4);
    for (i, ch) in inner.char_indices() {
        if ch == '*' && !protected[i] && !is_escaped_at(inner, i) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

pub fn toggle_code(
    source: &str,
    selection: Selection,
) -> EditOp {
    let range = selection.range();
    let body_start = frontmatter_end(source);
    if range.is_empty() {
        return toggle_inline(source, selection, "`");
    }
    if range.end <= body_start {
        return EditOp {
            range: range.start..range.start,
            replacement: String::new(),
            selection,
        };
    }
    let clipped = range.start.max(body_start)..range.end;
    let trimmed = trim_range(source, &clipped);
    if trimmed.is_empty() {
        return EditOp {
            range: range.start..range.start,
            replacement: String::new(),
            selection,
        };
    }

    // Format each inline block separately when selection spans multiple
    // paragraphs, list items, or footnote definitions.
    let parsed = ParsedDoc::parse(source, body_start, &clipped);
    if parsed.blocks.is_empty() {
        return EditOp {
            range: range.start..range.start,
            replacement: String::new(),
            selection,
        };
    }
    if parsed.blocks.len() >= 2 {
        return toggle_code_blocks(source, &parsed.blocks);
    }
    if let Some(block) = parsed.blocks.first()
        && *block != trimmed
    {
        return toggle_code_single(source, block, block, &parsed);
    }
    toggle_code_single(source, &clipped, &trimmed, &parsed)
}

fn toggle_code_single(
    source: &str,
    range: &Range<usize>,
    trimmed: &Range<usize>,
    parsed: &ParsedDoc,
) -> EditOp {
    let selected = &source[range.clone()];

    // Unwrap if the selection itself is a valid backtick code span.
    if let Some(unwrapped) = unwrap_code_span(selected) {
        return EditOp {
            range: range.clone(),
            replacement: unwrapped.to_owned(),
            selection: Selection {
                anchor: range.start,
                cursor: range.start + unwrapped.len(),
                drag_reveal: None,
            },
        };
    }

    // Unwrap if a single parsed code span in `source` encloses this selection.
    if let Some((outer, inner_len)) = surrounding_code_span(source, range, &parsed.code) {
        return EditOp {
            range: outer.clone(),
            replacement: selected.to_owned(),
            selection: Selection {
                anchor: outer.start,
                cursor: outer.start + inner_len,
                drag_reveal: None,
            },
        };
    }

    let inner = &source[trimmed.clone()];
    if let Some(unwrapped) = unwrap_code_span(inner) {
        return EditOp {
            range: trimmed.clone(),
            replacement: unwrapped.to_owned(),
            selection: Selection {
                anchor: trimmed.start,
                cursor: trimmed.start + unwrapped.len(),
                drag_reveal: None,
            },
        };
    }
    if let Some((outer, inner_len)) = surrounding_code_span(source, trimmed, &parsed.code) {
        return EditOp {
            range: outer.clone(),
            replacement: inner.to_owned(),
            selection: Selection {
                anchor: outer.start,
                cursor: outer.start + inner_len,
                drag_reveal: None,
            },
        };
    }

    let (replacement, fence_len, pad) = wrap_code_span(inner);
    EditOp {
        range: trimmed.clone(),
        replacement,
        selection: Selection {
            anchor: trimmed.start + fence_len + pad,
            cursor: trimmed.end + fence_len + pad,
            drag_reveal: None,
        },
    }
}

fn wrap_code_span(text: &str) -> (String, usize, usize) {
    let fence_len = max_backtick_run(text) + 1;
    let fence = "`".repeat(fence_len);
    let needs_pad = text.starts_with('`')
        || text.ends_with('`')
        || (text.starts_with(' ') && text.ends_with(' ') && text.bytes().any(|b| b != b' '));
    let pad = usize::from(needs_pad);
    let wrapped = if needs_pad {
        format!("{fence} {text} {fence}")
    } else {
        format!("{fence}{text}{fence}")
    };
    (wrapped, fence_len, pad)
}

pub fn insert_link(
    source: &str,
    selection: Selection,
) -> EditOp {
    let range = selection.range();
    if range.is_empty() {
        let start = range.start;
        return EditOp {
            range,
            replacement: "[text](url)".into(),
            selection: Selection {
                anchor: start + 1,
                cursor: start + 5,
                drag_reveal: None,
            },
        };
    }
    let selected = &source[range.clone()];
    let is_url = selected.starts_with("http://")
        || selected.starts_with("https://")
        || selected.starts_with("mailto:");
    if is_url {
        let start = range.start;
        let dest = escape_link_destination(selected);
        return EditOp {
            range,
            replacement: format!("[]({dest})"),
            selection: Selection::at(start + 1),
        };
    }
    let start = range.start;
    let label = escape_link_label(selected);
    let url_start = start + 1 + label.len() + 2;
    EditOp {
        range,
        replacement: format!("[{label}](url)"),
        selection: Selection {
            anchor: url_start,
            cursor: url_start + 3,
            drag_reveal: None,
        },
    }
}

fn escape_link_destination(dest: &str) -> String {
    let has_ws_or_ctrl = dest.chars().any(|c| c.is_whitespace() || c.is_control());
    if has_ws_or_ctrl {
        let mut out = String::with_capacity(dest.len() + 4);
        out.push('<');
        for ch in dest.chars() {
            match ch {
                '\r' | '\n' => out.push(' '),
                '\\' | '<' | '>' => {
                    out.push('\\');
                    out.push(ch);
                }
                _ => out.push(ch),
            }
        }
        out.push('>');
        return out;
    }
    let mut out = String::with_capacity(dest.len() + 2);
    for ch in dest.chars() {
        match ch {
            '\\' | '(' | ')' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

fn escape_link_label(label: &str) -> String {
    let mut out = String::with_capacity(label.len() + 4);
    for (i, ch) in label.char_indices() {
        if matches!(ch, '[' | ']') && !is_escaped_at(label, i) {
            out.push('\\');
        }
        out.push(ch);
    }
    let trailing_bs = out.bytes().rev().take_while(|&b| b == b'\\').count();
    if trailing_bs % 2 == 1 {
        out.push('\\');
    }
    out
}

pub fn set_heading(
    source: &str,
    selection: Selection,
    level: usize,
) -> EditOp {
    let level = level.clamp(1, 6);
    let cursor = selection.cursor.min(source.len());
    let line_start = source[..cursor].rfind('\n').map_or(0, |i| i + 1);
    let line_end = source[line_start..]
        .find('\n')
        .map_or(source.len(), |i| line_start + i);
    let line = source[line_start..line_end].trim_end_matches('\r');
    let (edit_start, prefix_len, replacement) = match existing_heading_prefix(line) {
        Some((indent, old_level, len)) if old_level == level => {
            (line_start + indent, len, String::new())
        }
        Some((indent, _, len)) => (line_start + indent, len, format!("{} ", "#".repeat(level))),
        None => {
            let lead_spaces = line.bytes().take_while(|&b| b == b' ').count();
            let indent = if lead_spaces <= 3 { lead_spaces } else { 0 };
            (line_start + indent, 0, format!("{} ", "#".repeat(level)))
        }
    };
    let edit_range = edit_start..edit_start + prefix_len;
    let new_anchor = adjust_offset(selection.anchor, &edit_range, replacement.len());
    let new_cursor = adjust_offset(selection.cursor, &edit_range, replacement.len());
    EditOp {
        range: edit_range,
        replacement,
        selection: Selection {
            anchor: new_anchor,
            cursor: new_cursor,
            drag_reveal: None,
        },
    }
}

struct ParsedDoc {
    blocks: Vec<Range<usize>>,
    emphasis: Vec<Range<usize>>,
    strong: Vec<Range<usize>>,
    code: Vec<Range<usize>>,
}

impl ParsedDoc {
    fn parse(
        source: &str,
        body_start: usize,
        selection: &Range<usize>,
    ) -> Self {
        use pulldown_cmark::Event;
        use pulldown_cmark::Options;
        use pulldown_cmark::Parser;
        use pulldown_cmark::Tag;
        use pulldown_cmark::TagEnd;

        let opts = Options::ENABLE_STRIKETHROUGH
            | Options::ENABLE_TABLES
            | Options::ENABLE_TASKLISTS
            | Options::ENABLE_FOOTNOTES
            | Options::ENABLE_GFM;
        let mut blocks: Vec<Range<usize>> = Vec::new();
        let mut emphasis: Vec<Range<usize>> = Vec::new();
        let mut strong: Vec<Range<usize>> = Vec::new();
        let mut code: Vec<Range<usize>> = Vec::new();
        let mut current: Option<Range<usize>> = None;
        let mut in_code_block = false;

        let flush = |current: &mut Option<Range<usize>>, blocks: &mut Vec<Range<usize>>| {
            if let Some(span) = current.take() {
                let start = span.start.max(selection.start);
                let end = span.end.min(selection.end);
                if start < end {
                    let trimmed = trim_range(source, &(start..end));
                    if !trimmed.is_empty() {
                        blocks.push(trimmed);
                    }
                }
            }
        };

        for (event, raw_range) in Parser::new_ext(&source[body_start..], opts).into_offset_iter() {
            let range = raw_range.start + body_start..raw_range.end + body_start;
            match event {
                Event::Start(Tag::CodeBlock(_)) => {
                    flush(&mut current, &mut blocks);
                    in_code_block = true;
                }
                Event::End(TagEnd::CodeBlock) => {
                    in_code_block = false;
                }
                _ if in_code_block => {}
                Event::Start(
                    Tag::Paragraph
                    | Tag::Heading { .. }
                    | Tag::Item
                    | Tag::BlockQuote(_)
                    | Tag::List(_)
                    | Tag::Table(_)
                    | Tag::TableHead
                    | Tag::TableRow
                    | Tag::TableCell
                    | Tag::FootnoteDefinition(_)
                    | Tag::HtmlBlock,
                )
                | Event::End(
                    TagEnd::Paragraph
                    | TagEnd::Heading(_)
                    | TagEnd::Item
                    | TagEnd::BlockQuote(_)
                    | TagEnd::List(_)
                    | TagEnd::Table
                    | TagEnd::TableHead
                    | TagEnd::TableRow
                    | TagEnd::TableCell
                    | TagEnd::FootnoteDefinition
                    | TagEnd::HtmlBlock,
                )
                | Event::Rule
                | Event::TaskListMarker(_) => {
                    flush(&mut current, &mut blocks);
                }
                Event::Start(Tag::Emphasis) => {
                    if range.start < range.end {
                        emphasis.push(range.clone());
                        let start = expand_leading_escape(source, range.start);
                        extend_span(&mut current, start..range.end);
                    }
                }
                Event::Start(Tag::Strong) => {
                    if range.start < range.end {
                        strong.push(range.clone());
                        let start = expand_leading_escape(source, range.start);
                        extend_span(&mut current, start..range.end);
                    }
                }
                Event::Code(_) => {
                    if range.start < range.end {
                        code.push(range.clone());
                        let start = expand_leading_escape(source, range.start);
                        extend_span(&mut current, start..range.end);
                    }
                }
                Event::Start(Tag::Link { link_type, .. } | Tag::Image { link_type, .. })
                    if range.start < range.end =>
                {
                    let mut end = range.end;
                    if matches!(
                        link_type,
                        pulldown_cmark::LinkType::Collapsed
                            | pulldown_cmark::LinkType::CollapsedUnknown
                    ) && source[end..].starts_with("[]")
                    {
                        end += 2;
                    }
                    let start = expand_leading_escape(source, range.start);
                    extend_span(&mut current, start..end);
                }
                Event::Text(_)
                | Event::InlineHtml(_)
                | Event::SoftBreak
                | Event::HardBreak
                | Event::FootnoteReference(_)
                | Event::Start(Tag::Strikethrough)
                    if range.start < range.end =>
                {
                    // Include a leading backslash escape prefix so escaped text
                    // like `\# title` or `\**` stays intact inside the span.
                    let start = expand_leading_escape(source, range.start);
                    extend_span(&mut current, start..range.end);
                }
                _ => {}
            }
        }
        flush(&mut current, &mut blocks);
        Self {
            blocks,
            emphasis,
            strong,
            code,
        }
    }

    fn spans_for(
        &self,
        marker: &str,
    ) -> &[Range<usize>] {
        match marker {
            "*" => &self.emphasis,
            "**" => &self.strong,
            _ => &[],
        }
    }
}

fn extend_span(
    current: &mut Option<Range<usize>>,
    range: Range<usize>,
) {
    match current {
        Some(span) => {
            span.start = span.start.min(range.start);
            span.end = span.end.max(range.end);
        }
        None => *current = Some(range),
    }
}

fn toggle_inline_blocks(
    source: &str,
    parsed: &ParsedDoc,
    marker: &str,
) -> EditOp {
    let blocks = &parsed.blocks;
    let first = blocks.first().expect("non-empty blocks");
    let last = blocks.last().expect("non-empty blocks");
    let span = first.start..last.end;
    let m = marker.len();
    let unwrap_all = blocks
        .iter()
        .all(|b| has_enclosed_marker(source, b, parsed, marker));
    let mut out = String::with_capacity(span.len() + blocks.len() * 2 * m);
    let mut cursor = span.start;
    for b in blocks {
        out.push_str(&source[cursor..b.start]);
        let chunk = &source[b.clone()];
        if unwrap_all {
            out.push_str(&chunk[m..chunk.len() - m]);
        } else {
            let (wrapped, _, _) = wrap_emphasis(source, b, marker);
            out.push_str(&wrapped);
        }
        cursor = b.end;
    }
    out.push_str(&source[cursor..span.end]);
    let next_end = span.start + out.len();
    EditOp {
        range: span.clone(),
        replacement: out,
        selection: Selection {
            anchor: span.start,
            cursor: next_end,
            drag_reveal: None,
        },
    }
}

fn toggle_code_blocks(
    source: &str,
    blocks: &[Range<usize>],
) -> EditOp {
    let first = blocks.first().expect("non-empty blocks");
    let last = blocks.last().expect("non-empty blocks");
    let span = first.start..last.end;
    let unwrap_all = blocks
        .iter()
        .all(|b| unwrap_code_span(&source[b.clone()]).is_some());
    let mut out = String::with_capacity(span.len() + blocks.len() * 4);
    let mut cursor = span.start;
    for b in blocks {
        out.push_str(&source[cursor..b.start]);
        let chunk = &source[b.clone()];
        if unwrap_all {
            out.push_str(unwrap_code_span(chunk).expect("verified code span"));
        } else {
            let (wrapped, _, _) = wrap_code_span(chunk);
            out.push_str(&wrapped);
        }
        cursor = b.end;
    }
    out.push_str(&source[cursor..span.end]);
    let next_end = span.start + out.len();
    EditOp {
        range: span.clone(),
        replacement: out,
        selection: Selection {
            anchor: span.start,
            cursor: next_end,
            drag_reveal: None,
        },
    }
}

fn trim_range(
    source: &str,
    range: &Range<usize>,
) -> Range<usize> {
    let slice = &source[range.clone()];
    let lead = slice.len() - slice.trim_start().len();
    let trimmed = slice[lead..].trim_end();
    range.start + lead..range.start + lead + trimmed.len()
}

fn max_backtick_run(text: &str) -> usize {
    let mut best = 0;
    let mut current = 0;
    for b in text.bytes() {
        if b == b'`' {
            current += 1;
            best = best.max(current);
        } else {
            current = 0;
        }
    }
    best
}

fn contains_exact_backtick_run(
    text: &str,
    target: usize,
) -> bool {
    let mut current = 0;
    for b in text.bytes() {
        if b == b'`' {
            current += 1;
        } else {
            if current == target {
                return true;
            }
            current = 0;
        }
    }
    current == target
}

fn unwrap_code_span(selected: &str) -> Option<&str> {
    let left = selected.bytes().take_while(|&b| b == b'`').count();
    let right = selected.bytes().rev().take_while(|&b| b == b'`').count();
    if left == 0 || left != right || selected.len() < 2 * left {
        return None;
    }
    if left == selected.len() {
        return (left == 2).then_some("");
    }
    let inner = &selected[left..selected.len() - right];
    if contains_exact_backtick_run(inner, left) {
        return None;
    }
    if inner.len() >= 2
        && inner.starts_with(' ')
        && inner.ends_with(' ')
        && inner.bytes().any(|b| b != b' ')
    {
        Some(&inner[1..inner.len() - 1])
    } else {
        Some(inner)
    }
}

fn surrounding_code_span(
    source: &str,
    range: &Range<usize>,
    code_spans: &[Range<usize>],
) -> Option<(Range<usize>, usize)> {
    let start_idx = code_spans.partition_point(|r| r.end <= range.start);
    for code_range in &code_spans[start_idx..] {
        if code_range.start >= range.start {
            break;
        }
        if code_range.end <= range.end {
            continue;
        }
        let raw = &source[code_range.clone()];
        let ticks = raw.bytes().take_while(|&b| b == b'`').count();
        if ticks == 0 || raw.len() < 2 * ticks {
            continue;
        }
        let inner_start = code_range.start + ticks;
        let inner_end = code_range.end - ticks;
        let has_pad = inner_end >= inner_start + 2
            && source.as_bytes()[inner_start] == b' '
            && source.as_bytes()[inner_end - 1] == b' '
            && source[inner_start..inner_end].bytes().any(|b| b != b' ');
        let pad = usize::from(has_pad);
        if range.start == inner_start + pad && range.end == inner_end - pad {
            return Some((code_range.clone(), range.len()));
        }
    }
    None
}

fn is_escaped_at(
    source: &str,
    offset: usize,
) -> bool {
    let bytes = source.as_bytes();
    if offset == 0 || offset >= bytes.len() || !bytes[offset].is_ascii_punctuation() {
        return false;
    }
    let backslashes = bytes[..offset]
        .iter()
        .rev()
        .take_while(|&&b| b == b'\\')
        .count();
    backslashes % 2 == 1
}

fn expand_leading_escape(
    source: &str,
    start: usize,
) -> usize {
    if is_escaped_at(source, start) {
        start - 1
    } else {
        start
    }
}

fn matching_emphasis_delim(
    selected: &str,
    marker: &str,
) -> Option<u8> {
    let m = marker.len();
    if selected.len() < 2 * m {
        return None;
    }
    if marker == "*" || marker == "**" {
        for delim in *b"*_" {
            let pat = match (delim, m) {
                (b'*', 1) => "*",
                (b'*', 2) => "**",
                (b'_', 1) => "_",
                (b'_', 2) => "__",
                _ => continue,
            };
            if selected.starts_with(pat) && selected.ends_with(pat) {
                return Some(delim);
            }
        }
        return None;
    }
    (selected.starts_with(marker) && selected.ends_with(marker)).then(|| marker.as_bytes()[0])
}

fn has_enclosed_marker(
    source: &str,
    range: &Range<usize>,
    parsed: &ParsedDoc,
    marker: &str,
) -> bool {
    let selected = &source[range.clone()];
    let m = marker.len();
    let Some(delim) = matching_emphasis_delim(selected, marker) else {
        return false;
    };
    if marker == "*" || marker == "**" {
        if is_escaped_at(source, range.start) {
            return false;
        }
        let left_run = selected.bytes().take_while(|&b| b == delim).count();
        let right_run = selected.bytes().rev().take_while(|&b| b == delim).count();
        if left_run == selected.len() {
            return left_run == 2 * m;
        }
        if marker == "*" && (left_run % 2 == 0 || right_run % 2 == 0) {
            return false;
        }
        // Expand across any shared contiguous delimiter run on both sides
        // (for example `***hello***` or `___hello___`) and validate in O(log N)
        // against the pre-parsed emphasis/strong spans.
        let extra_left = source[..range.start]
            .bytes()
            .rev()
            .take_while(|&b| b == delim)
            .count();
        let extra_right = source[range.end..]
            .bytes()
            .take_while(|&b| b == delim)
            .count();
        let extra = extra_left.min(extra_right);
        let full_start = range.start - extra;
        let full_end = range.end + extra;
        let inner_start = range.start + m;
        let inner_end = range.end - m;
        let spans = parsed.spans_for(marker);
        let first = spans.partition_point(|r| r.start < full_start);
        for ev_range in &spans[first..] {
            if ev_range.start >= inner_start {
                break;
            }
            if ev_range.end <= full_end && ev_range.end > inner_end {
                return true;
            }
        }
        return false;
    }
    true
}

fn has_surrounding_marker(
    source: &str,
    range: &Range<usize>,
    parsed: &ParsedDoc,
    marker: &str,
) -> Option<Range<usize>> {
    let before = &source[..range.start];
    let after = &source[range.end..];
    let m = marker.len();
    let candidates: &[(&str, u8)] = match marker {
        "*" => &[("*", b'*'), ("_", b'_')],
        "**" => &[("**", b'*'), ("__", b'_')],
        other => &[(other, other.as_bytes()[0])],
    };
    for &(pat, delim) in candidates {
        if !before.ends_with(pat) || !after.starts_with(pat) {
            continue;
        }
        if marker == "*" {
            let left_run = before.bytes().rev().take_while(|&b| b == delim).count();
            let right_run = after.bytes().take_while(|&b| b == delim).count();
            if left_run % 2 == 0 || right_run % 2 == 0 {
                continue;
            }
        }
        if is_escaped_at(source, range.start - m) {
            continue;
        }
        let outer = range.start - m..range.end + m;
        if range.is_empty() || has_enclosed_marker(source, &outer, parsed, marker) {
            return Some(outer);
        }
    }
    None
}

fn existing_heading_prefix(line: &str) -> Option<(usize, usize, usize)> {
    let indent = line.bytes().take_while(|&b| b == b' ').count();
    if indent > 3 {
        return None;
    }
    let rest = &line[indent..];
    let hashes = rest.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let after = &rest[hashes..];
    let ws = after
        .bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .count();
    if ws == 0 {
        return None;
    }
    Some((indent, hashes, hashes + ws))
}

fn adjust_offset(
    offset: usize,
    edit: &Range<usize>,
    inserted: usize,
) -> usize {
    if offset < edit.start {
        offset
    } else if offset >= edit.end {
        offset - edit.len() + inserted
    } else {
        edit.start + inserted
    }
}

pub fn smart_enter(
    text: &Rope,
    selection: Selection,
    newline: &str,
    context: BlockContext,
) -> Option<EditOp> {
    if context == BlockContext::Suppressed || !selection.range().is_empty() {
        return None;
    }
    let cursor = selection.cursor.min(text.byte_len());
    let line_idx = text.line_of_byte(cursor);
    let line_start = text.byte_of_line(line_idx);
    let raw_line = if line_idx < text.line_len() {
        text.line(line_idx).to_string()
    } else {
        String::new()
    };
    let line = raw_line.trim_end_matches('\r');
    let line_content_end = line_start + line.len();
    let prefix = parse_line_prefix(line)?;
    let prefix_end = line_start + prefix.len;
    if cursor < prefix_end {
        return None;
    }
    if line[prefix.len..].trim().is_empty() {
        let keep = if prefix.is_list {
            &line[..prefix.quote_len]
        } else {
            ""
        };
        return Some(EditOp {
            range: line_start..line_content_end,
            replacement: keep.to_owned(),
            selection: Selection::at(line_start + keep.len()),
        });
    }
    // On an actual parsed fenced-code opener (e.g. "> ~~~", "- ~~~", "- >
    // ~~~"), continue only an enclosing top-level blockquote prefix instead of
    // repeating any list marker into the code block.
    if context == BlockContext::FencedCodeOpening && prefix.is_list {
        if prefix.quote_len == 0 {
            return None;
        }
        let mut quote = line[..prefix.quote_len].to_owned();
        if !quote.ends_with([' ', '\t']) {
            quote.push(' ');
        }
        let inserted = format!("{newline}{quote}");
        let next_cursor = cursor + inserted.len();
        return Some(EditOp {
            range: cursor..cursor,
            replacement: inserted,
            selection: Selection::at(next_cursor),
        });
    }
    let inserted = format!("{newline}{}", prefix.continuation);
    let next_cursor = cursor + inserted.len();
    Some(EditOp {
        range: cursor..cursor,
        replacement: inserted,
        selection: Selection::at(next_cursor),
    })
}

pub fn indent_list(
    text: &Rope,
    selection: Selection,
    outdent: bool,
    context: BlockContext,
) -> Option<EditOp> {
    if context == BlockContext::Suppressed {
        return None;
    }
    let range = selection.range();
    let len = text.byte_len();
    let start = range.start.min(len);
    let end = range.end.min(len);
    let first_line_idx = text.line_of_byte(start);
    let first_line_start = text.byte_of_line(first_line_idx);
    let effective_end = if end > start && text.byte(end - 1) == b'\n' {
        end - 1
    } else {
        end
    };
    let last_line_idx = text.line_of_byte(effective_end);
    let last_line_end = if last_line_idx < text.line_len() {
        text.byte_of_line(last_line_idx) + text.line(last_line_idx).byte_len()
    } else {
        len
    };

    let block = text.byte_slice(first_line_start..last_line_end).to_string();
    let first_line = block
        .split('\n')
        .next()
        .unwrap_or("")
        .trim_end_matches('\r');
    let mut has_list_line = false;
    for raw_line in block.split('\n') {
        let line = raw_line.trim_end_matches('\r');
        if parse_line_prefix(line).is_some_and(|p| p.is_list) {
            has_list_line = true;
            break;
        }
    }
    if !outdent && !has_list_line {
        return None;
    }

    let step = list_indent_step(text, first_line_idx, first_line, outdent);
    let spaces = " ".repeat(step);

    let mut out = String::with_capacity(block.len() + step * 2);
    let mut new_anchor = selection.anchor;
    let mut new_cursor = selection.cursor;
    let mut changed = false;
    let mut line_offset = first_line_start;
    let mut delta: isize = 0;

    for (idx, raw_line) in block.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let line = raw_line.trim_end_matches('\r');
        let quote_len = quote_prefix_len(line);
        let insert_pos = line_offset + quote_len;
        if !outdent {
            out.push_str(&raw_line[..quote_len]);
            out.push_str(&spaces);
            out.push_str(&raw_line[quote_len..]);
            changed = true;
            if selection.anchor >= insert_pos {
                new_anchor = new_anchor.saturating_add(step);
            }
            if selection.cursor >= insert_pos {
                new_cursor = new_cursor.saturating_add(step);
            }
            delta += step as isize;
        } else {
            let after_quote = &raw_line[quote_len..];
            let base_col = advance_columns(0, &raw_line[..quote_len]);
            let (remove, pad_spaces) = outdent_leading_ws(after_quote, base_col, step);
            out.push_str(&raw_line[..quote_len]);
            for _ in 0..pad_spaces {
                out.push(' ');
            }
            out.push_str(&after_quote[remove..]);
            if remove > 0 {
                changed = true;
                let remove_range = insert_pos..insert_pos + remove;
                new_anchor = shift_after_replace(
                    selection.anchor,
                    new_anchor,
                    &remove_range,
                    pad_spaces,
                    delta,
                );
                new_cursor = shift_after_replace(
                    selection.cursor,
                    new_cursor,
                    &remove_range,
                    pad_spaces,
                    delta,
                );
                delta += pad_spaces as isize - remove as isize;
            }
        }
        line_offset += raw_line.len() + 1;
    }

    if !changed {
        return None;
    }
    Some(EditOp {
        range: first_line_start..last_line_end,
        replacement: out,
        selection: Selection {
            anchor: new_anchor,
            cursor: new_cursor,
            drag_reveal: None,
        },
    })
}

fn list_indent_step(
    text: &Rope,
    first_line_idx: usize,
    first_line: &str,
    outdent: bool,
) -> usize {
    let quote_len = quote_prefix_len(first_line);
    let quote = &first_line[..quote_len];
    let cur_indent = leading_indent_cols(first_line, quote_len);

    // Look upward line-by-line for the enclosing list item at the same quote
    // nesting so ordered items and padded markers nest cleanly without
    // materializing the whole document.
    let mut min_nonlist_indent = usize::MAX;
    for line_idx in (0..first_line_idx).rev() {
        let raw = text.line(line_idx).to_string();
        let prev = raw.trim_end_matches('\r');
        if prev.trim().is_empty() {
            continue;
        }
        let prev_quote_len = quote_prefix_len(prev);
        if &prev[..prev_quote_len] != quote {
            break;
        }
        let prev_indent = leading_indent_cols(prev, prev_quote_len);
        let Some(prefix) = parse_line_prefix(prev) else {
            // Skip indented continuation lines that could belong to an
            // enclosing list item; record their minimum indent so unrelated
            // less-indented paragraphs stop the scan.
            if prev_indent > 0 {
                min_nonlist_indent = min_nonlist_indent.min(prev_indent);
                continue;
            }
            break;
        };
        if !prefix.is_list {
            if prev_indent > 0 {
                min_nonlist_indent = min_nonlist_indent.min(prev_indent);
                continue;
            }
            break;
        }
        let content_col = prev_indent + prefix.marker_width;
        if min_nonlist_indent < content_col {
            break;
        }
        if !outdent {
            if prev_indent <= cur_indent && content_col > cur_indent {
                return (content_col - cur_indent).clamp(2, 16);
            }
        } else if prev_indent < cur_indent {
            return (cur_indent - prev_indent).clamp(1, 16);
        }
    }

    if let Some(prefix) = parse_line_prefix(first_line)
        && prefix.is_list
    {
        return prefix.marker_width.clamp(2, 16);
    }
    2
}

fn advance_columns(
    start_col: usize,
    text: &str,
) -> usize {
    let mut col = start_col;
    for b in text.bytes() {
        if b == b'\t' {
            col = (col / 4 + 1) * 4;
        } else {
            col += 1;
        }
    }
    col
}

fn leading_indent_cols(
    line: &str,
    quote_len: usize,
) -> usize {
    let base_col = advance_columns(0, &line[..quote_len]);
    let rest = &line[quote_len..];
    let ws_bytes = rest.len() - rest.trim_start_matches([' ', '\t']).len();
    advance_columns(base_col, &rest[..ws_bytes]) - base_col
}

fn list_marker_width(
    marker_start_col: usize,
    marker_len: usize,
    after_marker: &str,
) -> (usize, usize) {
    let ws_bytes = after_marker.len() - after_marker.trim_start_matches([' ', '\t']).len();
    let after_marker_col = marker_start_col + marker_len;
    let content_col = advance_columns(after_marker_col, &after_marker[..ws_bytes]);
    let pad_cols = content_col - after_marker_col;
    // CommonMark Spec 5.2: an empty item or >= 5 spaces of padding after the
    // marker uses a 1-column content offset after the marker.
    let effective_pad = if after_marker[ws_bytes..].is_empty() || pad_cols >= 5 {
        1
    } else {
        pad_cols.max(1)
    };
    (ws_bytes, marker_len + effective_pad)
}

fn task_marker_len(rest: &str) -> Option<usize> {
    let bytes = rest.as_bytes();
    if bytes.len() >= 3
        && bytes[0] == b'['
        && matches!(bytes[1], b' ' | b'x' | b'X')
        && bytes[2] == b']'
    {
        if bytes.len() == 3 {
            Some(3)
        } else if matches!(bytes[3], b' ' | b'\t') {
            Some(4)
        } else {
            None
        }
    } else {
        None
    }
}

fn outdent_leading_ws(
    after_quote: &str,
    base_col: usize,
    remove_cols: usize,
) -> (usize, usize) {
    let bytes = after_quote.as_bytes();
    let mut i = 0;
    let mut col = base_col;
    let mut removed = 0;
    while i < bytes.len() && removed < remove_cols {
        match bytes[i] {
            b' ' => {
                i += 1;
                col += 1;
                removed += 1;
            }
            b'\t' => {
                let next_col = (col / 4 + 1) * 4;
                let width = next_col - col;
                i += 1;
                if removed + width <= remove_cols {
                    col = next_col;
                    removed += width;
                } else {
                    let leftover_spaces = removed + width - remove_cols;
                    return (i, leftover_spaces);
                }
            }
            _ => break,
        }
    }
    (i, 0)
}

fn shift_after_replace(
    original: usize,
    current: usize,
    replaced: &Range<usize>,
    inserted: usize,
    prior_delta: isize,
) -> usize {
    if original <= replaced.start {
        current
    } else if original >= replaced.end {
        current.saturating_add_signed(inserted as isize - replaced.len() as isize)
    } else {
        replaced
            .start
            .saturating_add_signed(prior_delta)
            .saturating_add(inserted)
    }
}

struct LinePrefix {
    len: usize,
    quote_len: usize,
    marker_width: usize,
    is_list: bool,
    continuation: String,
}

fn parse_line_prefix(line: &str) -> Option<LinePrefix> {
    let quote_len = quote_prefix_len(line);
    let quote = &line[..quote_len];
    let rest = &line[quote_len..];

    let indent_len = rest.len() - rest.trim_start_matches([' ', '\t']).len();
    let indent = &rest[..indent_len];
    let after_indent = &rest[indent_len..];
    let marker_start_col = advance_columns(0, &line[..quote_len + indent_len]);

    // Unordered list or task list: "- ", "* ", "+ ", "- [ ] ", "- [x] ".
    let bytes = after_indent.as_bytes();
    if let Some(&marker @ (b'-' | b'*' | b'+')) = bytes.first()
        && let Some(&ws @ (b' ' | b'\t')) = bytes.get(1)
    {
        let marker_char = marker as char;
        let ws_char = ws as char;
        let (ws_bytes, marker_width) = list_marker_width(marker_start_col, 1, &after_indent[1..]);
        let after_bullet = &after_indent[1 + ws_bytes..];
        if let Some(task_len) = task_marker_len(after_bullet) {
            return Some(LinePrefix {
                len: quote_len + indent_len + 1 + ws_bytes + task_len,
                quote_len,
                marker_width,
                is_list: true,
                continuation: format!("{quote}{indent}{marker_char}{ws_char}[ ] "),
            });
        }
        return Some(LinePrefix {
            len: quote_len + indent_len + 2,
            quote_len,
            marker_width,
            is_list: true,
            continuation: format!("{quote}{indent}{marker_char}{ws_char}"),
        });
    }

    // Ordered list or ordered task list: "1. ", "1) ", "1. [ ] ", "1. [x] ".
    let digits = after_indent.bytes().take_while(u8::is_ascii_digit).count();
    if (1..=9).contains(&digits)
        && let Some(&delim @ (b'.' | b')')) = bytes.get(digits)
        && let Some(&ws @ (b' ' | b'\t')) = bytes.get(digits + 1)
        && let Ok(num) = after_indent[..digits].parse::<u64>()
    {
        let next_num = num.saturating_add(1);
        let delim_char = delim as char;
        let ws_char = ws as char;
        let marker_len = digits + 1;
        let (ws_bytes, marker_width) =
            list_marker_width(marker_start_col, marker_len, &after_indent[marker_len..]);
        let after_num = &after_indent[marker_len + ws_bytes..];
        if let Some(task_len) = task_marker_len(after_num) {
            return Some(LinePrefix {
                len: quote_len + indent_len + marker_len + ws_bytes + task_len,
                quote_len,
                marker_width,
                is_list: true,
                continuation: format!("{quote}{indent}{next_num}{delim_char}{ws_char}[ ] "),
            });
        }
        return Some(LinePrefix {
            len: quote_len + indent_len + marker_len + 1,
            quote_len,
            marker_width,
            is_list: true,
            continuation: format!("{quote}{indent}{next_num}{delim_char}{ws_char}"),
        });
    }

    // Plain blockquote line (not a list).
    if quote_len > 0 {
        let mut continuation = quote.to_owned();
        if !continuation.ends_with([' ', '\t']) {
            continuation.push(' ');
        }
        return Some(LinePrefix {
            len: quote_len,
            quote_len,
            marker_width: 0,
            is_list: false,
            continuation,
        });
    }

    None
}

fn quote_prefix_len(line: &str) -> usize {
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut end = 0;
    while i < bytes.len() {
        let ws_start = i;
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') && i - ws_start < 3 {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'>' {
            i += 1;
            if i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
                i += 1;
            }
            end = i;
        } else {
            break;
        }
    }
    end
}
