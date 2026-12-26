use std::ops::Range;

use pulldown_cmark::LinkType;
use pulldown_cmark::Options;

pub(crate) fn options() -> Options {
    Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_TABLES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_GFM
        | Options::ENABLE_MATH
}

pub(crate) fn advance_columns(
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

pub(crate) fn leading_horizontal_ws_start(
    text: &str,
    min_start: usize,
    offset: usize,
) -> usize {
    let bytes = text.as_bytes();
    let mut start = offset.min(bytes.len());
    while start > min_start && matches!(bytes[start - 1], b' ' | b'\t') {
        start -= 1;
    }
    start
}

pub(crate) fn collapsed_ref_end(
    source: &str,
    end: usize,
    link_type: LinkType,
) -> usize {
    // pulldown-cmark omits the trailing `[]` from collapsed reference link and
    // image ranges (`[docs][]`, `![photo][]`).
    if matches!(link_type, LinkType::Collapsed | LinkType::CollapsedUnknown)
        && source.get(end..).is_some_and(|rest| rest.starts_with("[]"))
    {
        end + 2
    } else {
        end
    }
}

pub(crate) fn find_bracket_label_close(
    text: &str,
    full: &Range<usize>,
    label_start: usize,
    child_end: usize,
) -> Option<usize> {
    let bytes = text.as_bytes();
    if label_start == 0 || bytes.get(label_start - 1) != Some(&b'[') {
        return None;
    }
    let mut i = child_end.clamp(label_start, full.end);
    while i < full.end {
        match bytes[i] {
            b'\\' => i += 2,
            b']' => return Some(i),
            _ => i += 1,
        }
    }
    None
}

pub(crate) struct QuoteStep {
    pub marker_byte: usize,
    pub next_byte: usize,
    pub next_col: usize,
    pub next_base_col: usize,
}

pub(crate) fn step_quote_marker(
    line: &str,
    pos: usize,
    col: usize,
    allowed_base: usize,
) -> Option<QuoteStep> {
    let bytes = line.as_bytes();
    let mut i = pos;
    let mut c = col;
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
        if bytes[i] == b'\t' {
            c = (c / 4 + 1) * 4;
        } else {
            c += 1;
        }
        i += 1;
    }
    // CommonMark allows at most 3 columns of indentation past the enclosing
    // container before a '>' marker; deeper indentation is lazy paragraph
    // text or indented code rather than a quote marker.
    if c > allowed_base + 3 || bytes.get(i) != Some(&b'>') {
        return None;
    }
    let marker_byte = i;
    i += 1;
    c += 1;
    let next_base_col = if bytes.get(i) == Some(&b' ') {
        i += 1;
        c += 1;
        c
    } else if bytes.get(i) == Some(&b'\t') {
        let next_tab = (c / 4 + 1) * 4;
        i += 1;
        if next_tab - c == 1 {
            c = next_tab;
            c
        } else {
            // Tab expands to multiple spaces; one space belongs to '>' and the
            // remaining columns count toward the next marker's indentation.
            let base = c + 1;
            c = next_tab;
            base
        }
    } else {
        c
    };
    Some(QuoteStep {
        marker_byte,
        next_byte: i,
        next_col: c,
        next_base_col,
    })
}
