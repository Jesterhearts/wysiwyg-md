use std::collections::HashMap;
use std::ops::Range;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetailsBlock {
    pub range: Range<usize>,
    pub open_tag: Range<usize>,
    pub header: Option<Range<usize>>,
    pub footer: Option<Range<usize>>,
    pub summary: String,
    pub default_open: bool,
}

pub fn is_details_open(
    overrides: &HashMap<usize, bool>,
    block: &DetailsBlock,
) -> bool {
    overrides
        .get(&block.open_tag.start)
        .copied()
        .unwrap_or(block.default_open)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum DetailsTag {
    OpenDetails {
        range: Range<usize>,
        default_open: bool,
    },
    CloseDetails {
        range: Range<usize>,
    },
    OpenSummary {
        range: Range<usize>,
    },
    CloseSummary {
        range: Range<usize>,
    },
}

struct OpenDetails {
    open_tag: Range<usize>,
    default_open: bool,
    summary_open: Option<Range<usize>>,
    summary_close: Option<Range<usize>>,
}

pub(super) fn has_boolean_attr(
    attrs: &str,
    target: &str,
) -> bool {
    let bytes = attrs.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
        {
            i += 1;
        }
        if name_start == i {
            i += 1;
            continue;
        }
        let name = &attrs[name_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let quote = bytes[i];
                i += 1;
                while i < bytes.len() && bytes[i] != quote {
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
            } else {
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
            }
        }
        if name.eq_ignore_ascii_case(target) {
            return true;
        }
    }
    false
}

pub(super) fn build_blocks(
    text: &str,
    tags: Vec<DetailsTag>,
) -> Vec<DetailsBlock> {
    let mut stack: Vec<OpenDetails> = Vec::new();
    let mut blocks: Vec<DetailsBlock> = Vec::new();

    for tag in tags {
        match tag {
            DetailsTag::OpenDetails {
                range,
                default_open,
            } => {
                stack.push(OpenDetails {
                    open_tag: range,
                    default_open,
                    summary_open: None,
                    summary_close: None,
                });
            }
            DetailsTag::OpenSummary { range } => {
                if let Some(open) = stack.last_mut()
                    && open.summary_open.is_none()
                    && open.summary_close.is_none()
                    && range.start >= open.open_tag.end
                    && text[open.open_tag.end..range.start]
                        .bytes()
                        .all(|b| b.is_ascii_whitespace())
                {
                    open.summary_open = Some(range);
                }
            }
            DetailsTag::CloseSummary { range } => {
                if let Some(open) = stack.last_mut()
                    && open.summary_open.is_some()
                    && open.summary_close.is_none()
                {
                    open.summary_close = Some(range);
                }
            }
            DetailsTag::CloseDetails { range: close_tag } => {
                let Some(open) = stack.pop() else {
                    continue;
                };
                if let Some(block) = finish_block(text, open, close_tag) {
                    blocks.push(block);
                }
            }
        }
    }

    // Order outer blocks before nested inner blocks so layout skips inner
    // blocks in one step when an outer block is collapsed.
    blocks.sort_by(|a, b| {
        a.range
            .start
            .cmp(&b.range.start)
            .then_with(|| b.range.end.cmp(&a.range.end))
    });
    blocks
}

fn finish_block(
    text: &str,
    open: OpenDetails,
    close_tag: Range<usize>,
) -> Option<DetailsBlock> {
    if open.open_tag.end > close_tag.start || close_tag.end > text.len() {
        return None;
    }
    let open_line_start = line_start(text, open.open_tag.start);
    if !is_horizontal_ws(&text[open_line_start..open.open_tag.start]) {
        return None;
    }
    let close_line_start = line_start(text, close_tag.start);
    let close_line_end = line_end(text, close_tag.end);
    if !is_horizontal_ws(&text[close_tag.end..close_line_end]) {
        return None;
    }
    let summary = match (&open.summary_open, &open.summary_close) {
        (Some(s_open), Some(s_close)) if s_open.end <= s_close.start => {
            extract_summary_label(&text[s_open.end..s_close.start])
        }
        _ => "Details".into(),
    };
    let header_tag_end = open
        .summary_close
        .as_ref()
        .map_or(open.open_tag.end, |s| s.end);
    let header_line_end = line_end(text, header_tag_end);
    let header_clean = header_line_end < close_line_start
        && is_horizontal_ws(&text[header_tag_end..header_line_end]);
    let header = header_clean.then_some(open_line_start..header_line_end);
    let footer_clean = close_line_start > header_line_end
        && is_horizontal_ws(&text[close_line_start..close_tag.start]);
    let footer = footer_clean.then_some(close_line_start..close_line_end);
    Some(DetailsBlock {
        range: open_line_start..close_line_end,
        open_tag: open.open_tag,
        header,
        footer,
        summary,
        default_open: open.default_open,
    })
}

fn line_start(
    text: &str,
    offset: usize,
) -> usize {
    text[..offset].rfind('\n').map_or(0, |i| i + 1)
}

fn line_end(
    text: &str,
    offset: usize,
) -> usize {
    let end = text[offset..].find('\n').map_or(text.len(), |i| offset + i);
    if end > offset && text.as_bytes()[end - 1] == b'\r' {
        end - 1
    } else {
        end
    }
}

fn is_horizontal_ws(s: &str) -> bool {
    s.bytes().all(|b| matches!(b, b' ' | b'\t'))
}

fn extract_summary_label(raw: &str) -> String {
    let stripped = strip_html_tags(raw);
    let decoded = if stripped.contains('&') {
        html_escape::decode_html_entities(&stripped).into_owned()
    } else {
        stripped
    };
    let clean: String = decoded
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if clean.is_empty() {
        "Details".into()
    } else {
        clean
    }
}

fn strip_html_tags(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_tag = false;
    let mut quote: Option<char> = None;
    for ch in raw.chars() {
        if in_tag {
            match quote {
                Some(q) if ch == q => quote = None,
                Some(_) => {}
                None if ch == '"' || ch == '\'' => quote = Some(ch),
                None if ch == '>' => in_tag = false,
                None => {}
            }
        } else if ch == '<' {
            in_tag = true;
        } else {
            out.push(ch);
        }
    }
    out
}
