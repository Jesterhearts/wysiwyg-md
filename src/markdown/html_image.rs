use std::ops::Range;

use super::HtmlDimension;
use super::Image;
use super::ImageKind;
use super::ImageSizeHint;
use super::Target;
use super::details::DetailsTag;
use super::details::has_boolean_attr;

const RAW_TEXT_TAGS: &[&[u8]] = &[
    b"script",
    b"style",
    b"textarea",
    b"title",
    b"xmp",
    b"iframe",
    b"noembed",
    b"noframes",
    b"noscript",
    b"plaintext",
];

fn is_code_tag(name: &[u8]) -> bool {
    name.eq_ignore_ascii_case(b"code") || name.eq_ignore_ascii_case(b"pre")
}

pub(super) struct ScannedImage {
    pub image: Image,
    pub link_target: Option<Target>,
}

#[derive(Default)]
pub(super) struct ScannedHtml {
    pub images: Vec<ScannedImage>,
    pub details_tags: Vec<DetailsTag>,
    pub summary_text: Vec<Range<usize>>,
}

/// Cross-block HTML state preserved across `pulldown-cmark` events so raw-text
/// elements (`<script>`, `<style>`), HTML comments (`<!-- ... -->`), CDATA
/// sections (`<![CDATA[ ... ]]>`), wrapping anchors (`<a href="...">`), and
/// `<details>` blocks survive blank lines between blocks.
#[derive(Default)]
pub(super) struct HtmlScanState {
    pub raw_text_tag: Option<String>,
    pub html_link: Option<Target>,
    pub in_comment: bool,
    comment_dashes: u8,
    pub in_cdata: bool,
    cdata_brackets: u8,
    pub details_depth: usize,
    pub code_depth: usize,
    pub summary_depth: usize,
}

impl HtmlScanState {
    pub(super) fn suppresses_images(&self) -> bool {
        self.raw_text_tag.is_some() || self.in_comment || self.in_cdata
    }

    pub(super) fn suppresses_spell(&self) -> bool {
        self.suppresses_images() || self.code_depth > 0
    }

    pub(super) fn has_open_state(&self) -> bool {
        self.raw_text_tag.is_some()
            || self.in_comment
            || self.in_cdata
            || self.html_link.is_some()
            || self.details_depth > 0
            || self.code_depth > 0
            || self.summary_depth > 0
    }

    pub(super) fn advance_suppression_text(
        &mut self,
        text: &str,
    ) {
        let bytes = text.as_bytes();
        if self.in_comment {
            if let Some(consumed) =
                advance_html_comment(bytes, &mut self.in_comment, &mut self.comment_dashes)
                && consumed < bytes.len()
                && self.has_open_state()
            {
                self.reconcile_closing_only(&text[consumed..]);
            }
        } else if self.in_cdata {
            if let Some(consumed) =
                advance_html_cdata(bytes, &mut self.in_cdata, &mut self.cdata_brackets)
                && consumed < bytes.len()
                && self.has_open_state()
            {
                self.reconcile_closing_only(&text[consumed..]);
            }
        } else if let Some(expected) = self.raw_text_tag.as_deref() {
            let (next, closed) = skip_raw_text_element(bytes, 0, expected.as_bytes());
            if closed {
                self.raw_text_tag = None;
                if next < bytes.len() && self.has_open_state() {
                    self.reconcile_closing_only(&text[next..]);
                }
            }
        }
    }

    /// Reconcile only closing delimiters/tags for already-open cross-block
    /// HTML wrappers (such as an indented `</a>` emitted as an indented code
    /// block after a blank line) without opening new wrappers or collecting
    /// images from code.
    pub(super) fn reconcile_closing_only(
        &mut self,
        text: &str,
    ) {
        if !self.has_open_state() {
            return;
        }
        let bytes = text.as_bytes();
        let mut i = 0;
        if self.in_comment {
            let Some(consumed) =
                advance_html_comment(bytes, &mut self.in_comment, &mut self.comment_dashes)
            else {
                return;
            };
            i = consumed;
        }
        if self.in_cdata {
            let Some(consumed) =
                advance_html_cdata(&bytes[i..], &mut self.in_cdata, &mut self.cdata_brackets)
            else {
                return;
            };
            i += consumed;
        }
        if let Some(expected) = self.raw_text_tag.as_deref() {
            let (next, closed) = skip_raw_text_element(bytes, i, expected.as_bytes());
            if !closed {
                return;
            }
            self.raw_text_tag = None;
            i = next;
        }
        if self.html_link.is_some() || self.code_depth > 0 || self.summary_depth > 0 {
            let mut no_comment_end = false;
            let mut no_cdata_end = false;
            while i < bytes.len() {
                if bytes[i] != b'<' {
                    i += 1;
                    continue;
                }
                if bytes[i..].starts_with(b"<!--") {
                    if no_comment_end {
                        i += 4;
                    } else if let Some(n) = skip_closed_html_comment(&bytes[i..]) {
                        i += n;
                    } else {
                        no_comment_end = true;
                        i += 4;
                    }
                    continue;
                }
                if bytes[i..].starts_with(b"<![CDATA[") {
                    if no_cdata_end {
                        i += 9;
                    } else if let Some(end) = find_bytes(&bytes[i + 9..], b"]]>") {
                        i += 9 + end + 3;
                    } else {
                        no_cdata_end = true;
                        i += 9;
                    }
                    continue;
                }
                if bytes.get(i + 1) == Some(&b'/') {
                    let after = &bytes[i + 2..];
                    let name_len = after
                        .iter()
                        .take_while(|b| b.is_ascii_alphanumeric() || **b == b'-' || **b == b':')
                        .count();
                    if name_len > 0
                        && after
                            .get(name_len)
                            .is_some_and(|b| b.is_ascii_whitespace() || *b == b'/' || *b == b'>')
                    {
                        let close_name = &after[..name_len];
                        if close_name.eq_ignore_ascii_case(b"a") {
                            self.html_link = None;
                        } else if is_code_tag(close_name) {
                            self.code_depth = self.code_depth.saturating_sub(1);
                        } else if close_name.eq_ignore_ascii_case(b"summary") {
                            self.summary_depth = self.summary_depth.saturating_sub(1);
                        }
                        if self.html_link.is_none()
                            && self.code_depth == 0
                            && self.summary_depth == 0
                        {
                            break;
                        }
                    }
                    i = skip_tag_end(bytes, i + 2);
                    continue;
                }
                match parse_open_tag(bytes, i) {
                    OpenTagParse::Tag(tag) => i = tag.end,
                    OpenTagParse::InvalidStart(next) => i = next,
                    OpenTagParse::Unterminated => break,
                }
            }
        }
    }

    pub(super) fn break_delimiter_run(&mut self) {
        self.comment_dashes = 0;
        self.cdata_brackets = 0;
    }
}

/// Scan a single `Event::InlineHtml` construct from `pulldown-cmark` while
/// maintaining raw-text element, HTML comment, CDATA, and wrapping
/// `<a href="...">` state across adjacent inline events. Parses the normalized
/// event string (which has blockquote continuation prefixes removed) while
/// mapping any discovered image ranges back into `source_range`.
pub(super) fn scan_inline_html(
    html: &str,
    raw_source: &str,
    source_range: Range<usize>,
    state: &mut HtmlScanState,
) -> ScannedHtml {
    let bytes = html.as_bytes();
    if state.in_comment {
        if let Some(consumed) =
            advance_html_comment(bytes, &mut state.in_comment, &mut state.comment_dashes)
            && consumed < bytes.len()
        {
            return scan_inline_remainder(html, raw_source, source_range, consumed, state);
        }
        return ScannedHtml::default();
    }
    if state.in_cdata {
        if let Some(consumed) =
            advance_html_cdata(bytes, &mut state.in_cdata, &mut state.cdata_brackets)
            && consumed < bytes.len()
        {
            return scan_inline_remainder(html, raw_source, source_range, consumed, state);
        }
        return ScannedHtml::default();
    }
    let trimmed_start = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    let rest = &bytes[trimmed_start..];
    if let Some(expected) = state.raw_text_tag.as_deref() {
        let (next, closed) = skip_raw_text_element(bytes, 0, expected.as_bytes());
        if closed {
            state.raw_text_tag = None;
            if next < bytes.len() {
                return scan_inline_remainder(html, raw_source, source_range, next, state);
            }
        }
        return ScannedHtml::default();
    }
    if rest.starts_with(b"<!--") {
        let _ = consume_html_comment_start(rest, state);
        return ScannedHtml::default();
    }
    if rest.starts_with(b"<![CDATA[") {
        state.in_cdata = true;
        state.cdata_brackets = 0;
        let _ = advance_html_cdata(&rest[9..], &mut state.in_cdata, &mut state.cdata_brackets);
        return ScannedHtml::default();
    }
    if rest.starts_with(b"</") {
        let after = &rest[2..];
        let name_len = after
            .iter()
            .take_while(|b| b.is_ascii_alphanumeric() || **b == b'-' || **b == b':')
            .count();
        if name_len > 0
            && after
                .get(name_len)
                .is_some_and(|b| b.is_ascii_whitespace() || *b == b'/' || *b == b'>')
        {
            let close_name = &after[..name_len];
            if close_name.eq_ignore_ascii_case(b"a") {
                state.html_link = None;
            } else if is_code_tag(close_name) {
                state.code_depth = state.code_depth.saturating_sub(1);
            } else if close_name.eq_ignore_ascii_case(b"details") {
                state.details_depth = state.details_depth.saturating_sub(1);
                return ScannedHtml {
                    images: Vec::new(),
                    details_tags: vec![DetailsTag::CloseDetails {
                        range: source_range,
                    }],
                    summary_text: Vec::new(),
                };
            } else if close_name.eq_ignore_ascii_case(b"summary") {
                state.summary_depth = state.summary_depth.saturating_sub(1);
                return ScannedHtml {
                    images: Vec::new(),
                    details_tags: vec![DetailsTag::CloseSummary {
                        range: source_range,
                    }],
                    summary_text: Vec::new(),
                };
            }
        }
        return ScannedHtml::default();
    }
    if !rest.starts_with(b"<") || rest.starts_with(b"<?") || rest.starts_with(b"<!") {
        return ScannedHtml::default();
    }
    let OpenTagParse::Tag(tag) = parse_open_tag(bytes, trimmed_start) else {
        return ScannedHtml::default();
    };
    let name = &bytes[tag.name_start..tag.name_end];
    if name.eq_ignore_ascii_case(b"a") {
        if !tag.self_closing
            && let Some(href) = extract_href(&html[tag.attrs_start..tag.attrs_end])
        {
            state.html_link = Some(Target::Url(href.into()));
        }
        return ScannedHtml::default();
    }
    if name.eq_ignore_ascii_case(b"details") {
        if !tag.self_closing {
            state.details_depth += 1;
            let default_open = has_boolean_attr(&html[tag.attrs_start..tag.attrs_end], "open");
            return ScannedHtml {
                images: Vec::new(),
                details_tags: vec![DetailsTag::OpenDetails {
                    range: source_range,
                    default_open,
                }],
                summary_text: Vec::new(),
            };
        }
        return ScannedHtml::default();
    }
    if name.eq_ignore_ascii_case(b"summary") {
        if !tag.self_closing {
            if !state.suppresses_spell() {
                state.summary_depth = state.summary_depth.saturating_add(1);
            }
            return ScannedHtml {
                images: Vec::new(),
                details_tags: vec![DetailsTag::OpenSummary {
                    range: source_range,
                }],
                summary_text: Vec::new(),
            };
        }
        return ScannedHtml::default();
    }
    if name.eq_ignore_ascii_case(b"img") {
        let Some(image) = build_image(&html[tag.attrs_start..tag.attrs_end], source_range) else {
            return ScannedHtml::default();
        };
        return ScannedHtml {
            images: vec![ScannedImage {
                image,
                link_target: state.html_link.clone(),
            }],
            details_tags: Vec::new(),
            summary_text: Vec::new(),
        };
    }
    if !tag.self_closing && is_code_tag(name) {
        state.code_depth = state.code_depth.saturating_add(1);
        return ScannedHtml::default();
    }
    if !tag.self_closing && is_raw_text_tag(name) {
        let lower = std::str::from_utf8(name)
            .unwrap_or_default()
            .to_ascii_lowercase();
        state.raw_text_tag = Some(lower);
    }
    ScannedHtml::default()
}

fn scan_inline_remainder(
    html: &str,
    raw_source: &str,
    source_range: Range<usize>,
    offset: usize,
    state: &mut HtmlScanState,
) -> ScannedHtml {
    let mut scanned = scan_images_with_state(&html[offset..], offset, state);
    if scanned.images.is_empty() && scanned.details_tags.is_empty() {
        return scanned;
    }
    if html.len() == raw_source.len() {
        for item in &mut scanned.images {
            item.image.range = (source_range.start + item.image.range.start)
                ..(source_range.start + item.image.range.end);
        }
        for tag in &mut scanned.details_tags {
            let range = tag_range_mut(tag);
            *range = (source_range.start + range.start)..(source_range.start + range.end);
        }
        return scanned;
    }
    // Map normalized line offsets back into `raw_source` when multiline inline
    // HTML inside a blockquote had continuation prefixes stripped.
    let mut segments: Vec<(usize, Range<usize>)> = Vec::new();
    let mut norm_pos = 0usize;
    let mut raw_pos = 0usize;
    for line in html.split_inclusive('\n') {
        if let Some(found) = raw_source[raw_pos..].find(line) {
            let start = raw_pos + found;
            let end = start + line.len();
            segments.push((
                norm_pos,
                (source_range.start + start)..(source_range.start + end),
            ));
            raw_pos = end;
        }
        norm_pos += line.len();
    }
    scanned.images.retain_mut(|item| {
        let start = map_inline_offset(&segments, item.image.range.start, false);
        let end = map_inline_offset(&segments, item.image.range.end, true);
        if let (Some(s), Some(e)) = (start, end)
            && s < e
        {
            item.image.range = s..e;
            true
        } else {
            false
        }
    });
    scanned.details_tags.retain_mut(|tag| {
        let range = tag_range_mut(tag);
        let start = map_inline_offset(&segments, range.start, false);
        let end = map_inline_offset(&segments, range.end, true);
        if let (Some(s), Some(e)) = (start, end)
            && s < e
        {
            *range = s..e;
            true
        } else {
            false
        }
    });
    scanned
}

fn tag_range_mut(tag: &mut DetailsTag) -> &mut Range<usize> {
    match tag {
        DetailsTag::OpenDetails { range, .. }
        | DetailsTag::CloseDetails { range }
        | DetailsTag::OpenSummary { range }
        | DetailsTag::CloseSummary { range } => range,
    }
}

fn map_inline_offset(
    segments: &[(usize, Range<usize>)],
    norm_offset: usize,
    is_end: bool,
) -> Option<usize> {
    for (norm_start, raw) in segments {
        let norm_end = norm_start + raw.len();
        let in_seg = if is_end {
            norm_offset > *norm_start && norm_offset <= norm_end
        } else {
            norm_offset >= *norm_start && norm_offset < norm_end
        };
        if in_seg {
            return Some(raw.start + (norm_offset - norm_start));
        }
    }
    None
}

/// Scan an HTML fragment starting at `base` in the document for `<img ...>`
/// tags, `<details>`/`<summary>` tags, and any enclosing `<a href="...">`
/// targets while preserving cross-block raw-text element, comment, CDATA,
/// anchor, and details state.
pub(super) fn scan_images_with_state(
    html: &str,
    base: usize,
    state: &mut HtmlScanState,
) -> ScannedHtml {
    let bytes = html.as_bytes();
    let mut out = ScannedHtml::default();
    let mut i = 0;
    if state.in_comment {
        let Some(consumed) =
            advance_html_comment(bytes, &mut state.in_comment, &mut state.comment_dashes)
        else {
            return out;
        };
        i = consumed;
    }
    if state.in_cdata {
        let Some(consumed) =
            advance_html_cdata(&bytes[i..], &mut state.in_cdata, &mut state.cdata_brackets)
        else {
            return out;
        };
        i += consumed;
    }
    if let Some(expected) = state.raw_text_tag.as_deref() {
        let (next, closed) = skip_raw_text_element(bytes, i, expected.as_bytes());
        if !closed {
            return out;
        }
        state.raw_text_tag = None;
        i = next;
    }
    while i < bytes.len() {
        if bytes[i] != b'<' {
            let text_start = i;
            while i < bytes.len() && bytes[i] != b'<' {
                i += 1;
            }
            if state.summary_depth > 0 && !state.suppresses_spell() {
                out.summary_text.push(base + text_start..base + i);
            }
            continue;
        }
        if bytes[i..].starts_with(b"<!--") {
            if let Some(consumed) = consume_html_comment_start(&bytes[i..], state) {
                i += consumed;
                continue;
            }
            break;
        }
        if bytes[i..].starts_with(b"<![CDATA[") {
            state.in_cdata = true;
            state.cdata_brackets = 0;
            if let Some(consumed) = advance_html_cdata(
                &bytes[i + 9..],
                &mut state.in_cdata,
                &mut state.cdata_brackets,
            ) {
                i += 9 + consumed;
                continue;
            }
            break;
        }
        if bytes[i..].starts_with(b"<?") {
            i = find_bytes(&bytes[i + 2..], b"?>").map_or(bytes.len(), |end| i + 2 + end + 2);
            continue;
        }
        if bytes.get(i + 1) == Some(&b'!') {
            i = skip_tag_end(bytes, i + 2);
            continue;
        }
        if bytes.get(i + 1) == Some(&b'/') {
            let after = &bytes[i + 2..];
            let name_len = after
                .iter()
                .take_while(|b| b.is_ascii_alphanumeric() || **b == b'-' || **b == b':')
                .count();
            let end = skip_tag_end(bytes, i + 2);
            if name_len > 0
                && after
                    .get(name_len)
                    .is_some_and(|b| b.is_ascii_whitespace() || *b == b'/' || *b == b'>')
            {
                let close_name = &after[..name_len];
                if close_name.eq_ignore_ascii_case(b"a") {
                    state.html_link = None;
                } else if is_code_tag(close_name) {
                    state.code_depth = state.code_depth.saturating_sub(1);
                } else if close_name.eq_ignore_ascii_case(b"details") {
                    state.details_depth = state.details_depth.saturating_sub(1);
                    out.details_tags.push(DetailsTag::CloseDetails {
                        range: base + i..base + end,
                    });
                } else if close_name.eq_ignore_ascii_case(b"summary") {
                    state.summary_depth = state.summary_depth.saturating_sub(1);
                    out.details_tags.push(DetailsTag::CloseSummary {
                        range: base + i..base + end,
                    });
                }
            }
            i = end;
            continue;
        }
        let tag = match parse_open_tag(bytes, i) {
            OpenTagParse::Tag(tag) => tag,
            OpenTagParse::InvalidStart(next) => {
                i = next;
                continue;
            }
            OpenTagParse::Unterminated => break,
        };
        let name = &bytes[tag.name_start..tag.name_end];
        if name.eq_ignore_ascii_case(b"a") {
            if !tag.self_closing
                && let Some(href) = extract_href(&html[tag.attrs_start..tag.attrs_end])
            {
                state.html_link = Some(Target::Url(href.into()));
            }
            i = tag.end;
        } else if name.eq_ignore_ascii_case(b"details") {
            if !tag.self_closing {
                state.details_depth += 1;
                let default_open = has_boolean_attr(&html[tag.attrs_start..tag.attrs_end], "open");
                out.details_tags.push(DetailsTag::OpenDetails {
                    range: base + i..base + tag.end,
                    default_open,
                });
            }
            i = tag.end;
        } else if name.eq_ignore_ascii_case(b"summary") {
            if !tag.self_closing {
                if !state.suppresses_spell() {
                    state.summary_depth = state.summary_depth.saturating_add(1);
                }
                out.details_tags.push(DetailsTag::OpenSummary {
                    range: base + i..base + tag.end,
                });
            }
            i = tag.end;
        } else if name.eq_ignore_ascii_case(b"img") {
            let img_range = base + i..base + tag.end;
            if let Some(image) = build_image(&html[tag.attrs_start..tag.attrs_end], img_range) {
                out.images.push(ScannedImage {
                    image,
                    link_target: state.html_link.clone(),
                });
            }
            i = tag.end;
        } else if !tag.self_closing && is_code_tag(name) {
            state.code_depth = state.code_depth.saturating_add(1);
            i = tag.end;
        } else if !tag.self_closing && is_raw_text_tag(name) {
            let (next, closed) = skip_raw_text_element(bytes, tag.end, name);
            if !closed {
                let lower = std::str::from_utf8(name)
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                state.raw_text_tag = Some(lower);
                break;
            }
            i = next;
        } else {
            i = tag.end;
        }
    }
    out
}

fn skip_closed_html_comment(bytes: &[u8]) -> Option<usize> {
    debug_assert!(bytes.starts_with(b"<!--"));
    let after = &bytes[4..];
    if after.starts_with(b">") {
        return Some(5);
    }
    if after.starts_with(b"->") {
        return Some(6);
    }
    find_bytes(after, b"-->").map(|end| 4 + end + 3)
}

/// Advance past an HTML comment starting at `bytes` (which must begin with
/// `<!--`). Recognizes the empty short forms `<!-->` and `<!--->` as complete
/// comments so they do not leave `in_comment` active.
fn consume_html_comment_start(
    bytes: &[u8],
    state: &mut HtmlScanState,
) -> Option<usize> {
    debug_assert!(bytes.starts_with(b"<!--"));
    let after = &bytes[4..];
    if after.starts_with(b">") {
        return Some(5);
    }
    if after.starts_with(b"->") {
        return Some(6);
    }
    state.in_comment = true;
    state.comment_dashes = 0;
    advance_html_comment(after, &mut state.in_comment, &mut state.comment_dashes)
        .map(|consumed| 4 + consumed)
}

fn advance_html_comment(
    bytes: &[u8],
    in_comment: &mut bool,
    dash_run: &mut u8,
) -> Option<usize> {
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'-' {
            *dash_run = (*dash_run).saturating_add(1).min(2);
        } else if b == b'>' && *dash_run >= 2 {
            *in_comment = false;
            *dash_run = 0;
            return Some(idx + 1);
        } else {
            *dash_run = 0;
        }
    }
    None
}

fn advance_html_cdata(
    bytes: &[u8],
    in_cdata: &mut bool,
    bracket_run: &mut u8,
) -> Option<usize> {
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b']' {
            *bracket_run = (*bracket_run).saturating_add(1).min(2);
        } else if b == b'>' && *bracket_run >= 2 {
            *in_cdata = false;
            *bracket_run = 0;
            return Some(idx + 1);
        } else {
            *bracket_run = 0;
        }
    }
    None
}

#[cfg(test)]
pub(super) fn scan_images(
    html: &str,
    base: usize,
) -> Vec<Image> {
    let mut state = HtmlScanState::default();
    scan_images_with_state(html, base, &mut state)
        .images
        .into_iter()
        .map(|item| item.image)
        .collect()
}

struct OpenTag {
    name_start: usize,
    name_end: usize,
    attrs_start: usize,
    attrs_end: usize,
    end: usize,
    self_closing: bool,
}

enum OpenTagParse {
    Tag(OpenTag),
    InvalidStart(usize),
    Unterminated,
}

fn parse_open_tag(
    bytes: &[u8],
    start: usize,
) -> OpenTagParse {
    let name_start = start + 1;
    let Some(&first) = bytes.get(name_start) else {
        return OpenTagParse::Unterminated;
    };
    if !first.is_ascii_alphabetic() {
        return OpenTagParse::InvalidStart(name_start);
    }
    let mut name_end = name_start + 1;
    while name_end < bytes.len()
        && (bytes[name_end].is_ascii_alphanumeric()
            || bytes[name_end] == b'-'
            || bytes[name_end] == b':')
    {
        name_end += 1;
    }
    let Some(&next) = bytes.get(name_end) else {
        return OpenTagParse::Unterminated;
    };
    if !next.is_ascii_whitespace() && next != b'/' && next != b'>' {
        return OpenTagParse::InvalidStart(name_end);
    }
    #[derive(Clone, Copy)]
    enum AttrState {
        BeforeName,
        SelfClosingSlash,
        Name,
        AfterName,
        BeforeValue,
        QuotedValue(u8),
        UnquotedValue,
    }

    let mut i = name_end;
    let mut state = AttrState::BeforeName;
    while i < bytes.len() {
        let b = bytes[i];
        // A new `<` outside quoted attribute values means this tag is
        // incomplete; stop before it so subsequent tags are scanned cleanly.
        if !matches!(state, AttrState::QuotedValue(_)) && b == b'<' {
            return OpenTagParse::InvalidStart(i);
        }
        match state {
            AttrState::BeforeName => {
                if b == b'>' {
                    return OpenTagParse::Tag(OpenTag {
                        name_start,
                        name_end,
                        attrs_start: name_end,
                        attrs_end: i,
                        end: i + 1,
                        self_closing: false,
                    });
                } else if b == b'/' {
                    state = AttrState::SelfClosingSlash;
                } else if !b.is_ascii_whitespace() {
                    state = AttrState::Name;
                }
            }
            AttrState::SelfClosingSlash => {
                if b == b'>' {
                    return OpenTagParse::Tag(OpenTag {
                        name_start,
                        name_end,
                        attrs_start: name_end,
                        attrs_end: i - 1,
                        end: i + 1,
                        self_closing: true,
                    });
                } else if b.is_ascii_whitespace() {
                    state = AttrState::BeforeName;
                } else if b != b'/' {
                    state = AttrState::Name;
                }
            }
            AttrState::Name => {
                if b == b'>' {
                    return OpenTagParse::Tag(OpenTag {
                        name_start,
                        name_end,
                        attrs_start: name_end,
                        attrs_end: i,
                        end: i + 1,
                        self_closing: false,
                    });
                } else if b == b'=' {
                    state = AttrState::BeforeValue;
                } else if b.is_ascii_whitespace() {
                    state = AttrState::AfterName;
                } else if b == b'/' {
                    state = AttrState::SelfClosingSlash;
                }
            }
            AttrState::AfterName => {
                if b == b'>' {
                    return OpenTagParse::Tag(OpenTag {
                        name_start,
                        name_end,
                        attrs_start: name_end,
                        attrs_end: i,
                        end: i + 1,
                        self_closing: false,
                    });
                } else if b == b'=' {
                    state = AttrState::BeforeValue;
                } else if b == b'/' {
                    state = AttrState::SelfClosingSlash;
                } else if !b.is_ascii_whitespace() {
                    state = AttrState::Name;
                }
            }
            AttrState::BeforeValue => {
                if b == b'>' {
                    return OpenTagParse::Tag(OpenTag {
                        name_start,
                        name_end,
                        attrs_start: name_end,
                        attrs_end: i,
                        end: i + 1,
                        self_closing: false,
                    });
                } else if b == b'"' || b == b'\'' {
                    state = AttrState::QuotedValue(b);
                } else if !b.is_ascii_whitespace() {
                    state = AttrState::UnquotedValue;
                }
            }
            AttrState::QuotedValue(q) => {
                if b == q {
                    state = AttrState::BeforeName;
                }
            }
            AttrState::UnquotedValue => {
                if b == b'>' {
                    // Per HTML5, `/` immediately before `>` inside an unquoted
                    // attribute value is part of that value, not self-closing.
                    return OpenTagParse::Tag(OpenTag {
                        name_start,
                        name_end,
                        attrs_start: name_end,
                        attrs_end: i,
                        end: i + 1,
                        self_closing: false,
                    });
                } else if b.is_ascii_whitespace() {
                    state = AttrState::BeforeName;
                }
            }
        }
        i += 1;
    }
    OpenTagParse::Unterminated
}

fn skip_tag_end(
    bytes: &[u8],
    mut i: usize,
) -> usize {
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return i + 1,
            None => {}
        }
        i += 1;
    }
    bytes.len()
}

fn is_raw_text_tag(name: &[u8]) -> bool {
    RAW_TEXT_TAGS
        .iter()
        .any(|&raw| name.eq_ignore_ascii_case(raw))
}

fn skip_raw_text_element(
    bytes: &[u8],
    mut i: usize,
    name: &[u8],
) -> (usize, bool) {
    if name.eq_ignore_ascii_case(b"plaintext") {
        return (bytes.len(), false);
    }
    while i < bytes.len() {
        if bytes[i] == b'<'
            && bytes.get(i + 1) == Some(&b'/')
            && bytes.len().saturating_sub(i + 2) >= name.len()
            && bytes[i + 2..i + 2 + name.len()].eq_ignore_ascii_case(name)
        {
            let after = i + 2 + name.len();
            if bytes
                .get(after)
                .is_some_and(|&b| b.is_ascii_whitespace() || b == b'/' || b == b'>')
            {
                return (skip_tag_end(bytes, after), true);
            }
        }
        i += 1;
    }
    (bytes.len(), false)
}

fn find_bytes(
    haystack: &[u8],
    needle: &[u8],
) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn extract_href(attrs: &str) -> Option<String> {
    let mut i = 0;
    let bytes = attrs.as_bytes();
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
        let value = if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let q = bytes[i];
                i += 1;
                let val_start = i;
                while i < bytes.len() && bytes[i] != q {
                    i += 1;
                }
                let raw = &attrs[val_start..i];
                if i < bytes.len() {
                    i += 1;
                }
                Some(decode_entities(raw))
            } else {
                let val_start = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                Some(decode_entities(&attrs[val_start..i]))
            }
        } else {
            None
        };
        if name.eq_ignore_ascii_case("href")
            && let Some(href) = value
        {
            let trimmed = href.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

fn build_image(
    attrs: &str,
    range: Range<usize>,
) -> Option<Image> {
    let mut src: Option<String> = None;
    let mut alt = String::new();
    let mut size = ImageSizeHint::default();
    let mut i = 0;
    let bytes = attrs.as_bytes();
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
        let value = if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let q = bytes[i];
                i += 1;
                let val_start = i;
                while i < bytes.len() && bytes[i] != q {
                    i += 1;
                }
                let raw = &attrs[val_start..i];
                if i < bytes.len() {
                    i += 1;
                }
                Some(decode_entities(raw))
            } else {
                let val_start = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                Some(decode_entities(&attrs[val_start..i]))
            }
        } else {
            None
        };
        let Some(value) = value else {
            continue;
        };
        if name.eq_ignore_ascii_case("src") && src.is_none() {
            // Strip leading and trailing HTML ASCII whitespace per HTML URL
            // attribute rules while leaving Markdown angle-bracket paths
            // intact.
            src = Some(
                value
                    .trim_matches(|c: char| matches!(c, '\t' | '\n' | '\x0C' | '\r' | ' '))
                    .to_owned(),
            );
        } else if name.eq_ignore_ascii_case("alt") && alt.is_empty() {
            alt = value;
        } else if name.eq_ignore_ascii_case("width") && size.width.is_none() {
            size.width = parse_dimension(&value);
        } else if name.eq_ignore_ascii_case("height") && size.height.is_none() {
            size.height = parse_dimension(&value);
        }
    }
    let src = src?;
    Some(Image {
        range,
        kind: ImageKind::File { src, alt, size },
    })
}

fn parse_dimension(raw: &str) -> Option<HtmlDimension> {
    let trimmed = raw.trim();
    if let Some(pct) = trimmed.strip_suffix('%') {
        let value: u16 = pct.trim().parse().ok()?;
        return (1..=100)
            .contains(&value)
            .then_some(HtmlDimension::Percent(value));
    }
    let px = trimmed
        .strip_suffix("px")
        .or_else(|| trimmed.strip_suffix("PX"))
        .unwrap_or(trimmed)
        .trim();
    let value: u32 = px.parse().ok()?;
    (value > 0).then_some(HtmlDimension::Pixels(value))
}

fn decode_entities(raw: &str) -> String {
    if !raw.contains('&') {
        return raw.to_owned();
    }
    html_escape::decode_html_entities(raw).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_single_multiline_and_inline_img_tags() {
        let html = concat!(
            "<!-- <img src=\"ignored.png\" /> -->\n",
            "<p><img src=\"a&amp;b.png\" alt='Hello &quot;World&quot;' width=\"320px\" \
             height=\"50%\"></p>\n",
            "<IMG\n  src=plain.jpg\n  height=200\n/>\n",
            "<img alt=\"no src\" />"
        );
        let found = scan_images(html, 10);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].file_src(), "a&b.png");
        assert_eq!(found[0].file_alt(), "Hello \"World\"");
        assert_eq!(found[0].file_size().width, Some(HtmlDimension::Pixels(320)));
        assert_eq!(
            found[0].file_size().height,
            Some(HtmlDimension::Percent(50))
        );
        assert_eq!(
            &html[found[0].range.start - 10..found[0].range.end - 10],
            "<img src=\"a&amp;b.png\" alt='Hello &quot;World&quot;' width=\"320px\" \
             height=\"50%\">"
        );

        assert_eq!(found[1].file_src(), "plain.jpg");
        assert_eq!(found[1].file_alt(), "");
        assert_eq!(found[1].file_size().width, None);
        assert_eq!(
            found[1].file_size().height,
            Some(HtmlDimension::Pixels(200))
        );
        assert_eq!(
            &html[found[1].range.start - 10..found[1].range.end - 10],
            "<IMG\n  src=plain.jpg\n  height=200\n/>"
        );
    }

    #[test]
    fn handles_utf8_after_short_tags_and_ignores_attributes_and_raw_text() {
        let html = concat!(
            "<p>界</p>\n",
            "<div title=\"<img src='attr.png'>\" data-x='<img src=\"single.png\">'>ok</div>\n",
            "<script>const s = '<img src=\"script.png\">';</script>\n",
            "<style>/* <img src=\"style.png\"> */</style>\n",
            "<![CDATA[<img src=\"cdata.png\">]]>\n",
            "<img src=\"real.png\" alt=\"界\" />"
        );
        let found = scan_images(html, 0);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].file_src(), "real.png");
        assert_eq!(found[0].file_alt(), "界");
    }

    #[test]
    fn unfinished_html_tags_stop_scanning_without_quadratic_rescan() {
        let mut pathological = String::from("<div>\n");
        for _ in 0..20_000 {
            pathological.push_str("<span ");
        }
        assert!(scan_images(&pathological, 0).is_empty());

        // An invalid tag start like `<a<` must still allow scanning the next
        // `<img ...>` tag immediately after it.
        let found = scan_images("<a<img src=\"ok.png\">", 0);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].file_src(), "ok.png");
        assert_eq!(found[0].range, 2..20);

        // An unclosed `<img ...` tag must not swallow the following `<img ...>`
        // tag when a `<` appears outside quoted attribute values, while `<`
        // inside a quoted attribute value remains allowed.
        let unclosed = "<div>\n<img src=\"x.png\"\n<img src=\"y.png\">\n</div>";
        let found = scan_images(unclosed, 0);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].file_src(), "y.png");
        assert_eq!(&unclosed[found[0].range.clone()], "<img src=\"y.png\">");

        let quoted_lt = "<img alt=\"a < b\" src=\"quoted.png\">";
        let found = scan_images(quoted_lt, 0);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].file_src(), "quoted.png");
        assert_eq!(found[0].file_alt(), "a < b");
    }

    use std::time::Instant;

    use crossterm::event::KeyCode;
    use crossterm::event::KeyModifiers;

    use crate::document::Document;
    use crate::markdown::Target;
    use crate::selection::Selection;
    use crate::tabs::Tab;

    #[test]
    fn markdown_parse_preserves_raw_text_html_state_and_handles_quoted_multiline_img() {
        let mut cache = crate::markdown::SyntaxCache::default();
        let script_doc = "Text <script>const x = '<img src=\"pic.png\">'; const y = \
                          '![m](pic.png)';</script> end";
        let parsed_script = crate::markdown::parse(script_doc, &mut cache);
        let md_script = parsed_script.formats(script_doc, 0..script_doc.len(), 0, None);
        assert!(md_script.images.is_empty());

        // Pathological '&'-filled HTML attribute completes cleanly in linear
        // time.
        let amps = "&".repeat(20_000);
        let big_html = format!("<img src=\"a.png\" alt=\"{amps}\" />");
        let parsed_big = crate::markdown::parse(&big_html, &mut cache);
        let md_big = parsed_big.formats(&big_html, 0..big_html.len(), 0, None);
        assert_eq!(md_big.images.len(), 1);
        assert_eq!(md_big.images[0].file_alt().len(), 20_000);

        let quoted = "> Text <img\n> src=\"pic.png\" alt=\"Q\"> tail";
        let parsed_quoted = crate::markdown::parse(quoted, &mut cache);
        let md_quoted = parsed_quoted.formats(quoted, 0..quoted.len(), 0, None);
        assert_eq!(md_quoted.images.len(), 1);
        assert_eq!(md_quoted.images[0].file_src(), "pic.png");
        assert_eq!(md_quoted.images[0].file_alt(), "Q");
        assert_eq!(
            &quoted[md_quoted.images[0].range.clone()],
            "<img\n> src=\"pic.png\" alt=\"Q\">"
        );
    }

    #[test]
    fn blockquoted_html_block_strips_container_prefixes_and_maps_offsets() {
        let mut cache = crate::markdown::SyntaxCache::default();
        let lf = "> <div>\n> <img\n> src=\"pic.png\" alt=\"Quoted\">\n> </div>";
        let index = crate::markdown::parse(lf, &mut cache);
        let md = index.formats(lf, 0..lf.len(), usize::MAX, None);
        assert_eq!(md.images.len(), 1);
        let img = &md.images[0];
        assert_eq!(img.file_src(), "pic.png");
        assert_eq!(img.file_alt(), "Quoted");
        assert_eq!(
            &lf[img.range.clone()],
            "<img\n> src=\"pic.png\" alt=\"Quoted\">"
        );

        let crlf = "> <div>\r\n> <img\r\n> src=\"pic.png\">\r\n> </div>";
        let crlf_index = crate::markdown::parse(crlf, &mut cache);
        let crlf_md = crlf_index.formats(crlf, 0..crlf.len(), usize::MAX, None);
        assert_eq!(crlf_md.images.len(), 1);
        assert_eq!(crlf_md.images[0].file_src(), "pic.png");
        assert_eq!(
            &crlf[crlf_md.images[0].range.clone()],
            "<img\r\n> src=\"pic.png\">"
        );
    }

    #[test]
    fn html_anchor_wrapping_img_exposes_link_target_in_inline_and_block_html() {
        use crossterm::event::Event;
        use crossterm::event::MouseButton;
        use crossterm::event::MouseEvent;
        use crossterm::event::MouseEventKind;

        let mut cache = crate::markdown::SyntaxCache::default();
        let mut store = crate::images::ImageStore::synchronous();

        // 1. Inline HTML `<a href="#title"><img src="pic.png"></a>`.
        let inline_doc = "Click <a href=\"#title\"><img src=\"pic.png\"></a> here\n\n# Title";
        let title_offset = inline_doc.find("# Title").unwrap();
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                std::path::PathBuf::from("note.md"),
                Document::new(inline_doc.into()),
            )],
            false,
        );
        editor.images = crate::images::ImageStore::synchronous();
        editor.tabs[0].selection = Selection::at(0);
        let now = Instant::now();
        // Ctrl-click on the inline image placeholder must follow `#title`
        // instead of trying to open `pic.png`.
        let img_col = "Click <a href=\"#title\">".len() as u16;
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            editor.send(
                Event::Mouse(MouseEvent {
                    kind,
                    column: img_col,
                    row: 0,
                    modifiers: KeyModifiers::CONTROL,
                }),
                80,
                10,
                now,
            );
        }
        assert_eq!(editor.tabs[0].selection, Selection::at(title_offset));

        // 2. Block HTML `<div>\n<a href="#title">\n<img
        //    src="pic.png">\n</a>\n</div>`.
        let block_doc =
            "<div>\n<a href=\"#title\">\n<img src=\"pic.png\">\n</a>\n</div>\n\n# Title";
        let mut ctx = crate::layout::ImageContext {
            store: &mut store,
            base_dir: None,
            cell: crate::images::CellSize::default(),
            revealed_inline: None,
            stable_preview: None,
            kitty_graphics: true,
            theme: crate::terminal::TerminalTheme::Dark,
        };
        let page = crate::layout::layout_with_images(
            block_doc,
            Selection::at(block_doc.len()),
            crate::find::Highlights::default(),
            80,
            15,
            false,
            &mut cache,
            Some(&mut ctx),
        );
        let img_row = page
            .rows
            .iter()
            .position(|r| r.block_image.is_some())
            .expect("block image row");
        let hit = page.hit(1, img_row as u16, 0, 15).expect("hit block image");
        assert_eq!(page.link(1, hit), Some(&Target::Url("#title".into())));
    }

    #[test]
    fn raw_html_script_excludes_images_across_blank_lines_and_incremental_edits() {
        let mut cache = crate::markdown::SyntaxCache::default();
        let doc = concat!(
            "Hello <script>\n\n",
            "const s = '<img src=\"photo.png\">';\n\n",
            "![md](photo.png)\n\n",
            "</script>\n\n",
            "![ok](real.png)"
        );
        let index = crate::markdown::parse(doc, &mut cache);
        let md = index.formats(doc, 0..doc.len(), usize::MAX, None);
        assert_eq!(md.images.len(), 1);
        assert_eq!(md.images[0].file_src(), "real.png");

        // Incremental edit inserting an unclosed `<script>` in an earlier
        // paragraph must force a full reparse and hide images in later
        // paragraphs.
        let mut document = Document::new("Intro\n\n<img src=\"photo.png\">\n\nTail".into());
        let before = document.preview(&mut cache);
        let before_full = document.source().to_owned();
        let before_md = before.window(0..before_full.len()).formats(
            &before_full,
            0..before_full.len(),
            usize::MAX,
            None,
        );
        assert_eq!(before_md.images.len(), 1);

        document.replace(Selection::at(5), 5..5, " <script>", None);
        let after = document.preview(&mut cache);
        let after_full = document.source().to_owned();
        let after_md = after.window(0..after_full.len()).formats(
            &after_full,
            0..after_full.len(),
            usize::MAX,
            None,
        );
        assert!(after_md.images.is_empty());
    }

    #[test]
    fn html_block_linked_images_preserve_source_order_and_share_link_targets() {
        let mut cache = crate::markdown::SyntaxCache::default();
        let mut source = String::from("<div>\n<img src=\"first.png\" alt=\"First\">\n");
        for i in 0..120 {
            source.push_str(&format!("<p>filler line {i}</p>\n"));
        }
        source.push_str(
            "<a href=\"https://example.com/shared-target\"><img src=\"second.png\" \
             alt=\"Second\"><img src=\"third.png\" alt=\"Third\"></a>\n</div>\n",
        );

        let document = Document::new(source.clone());
        let preview = document.preview(&mut cache);
        // Querying only the top slice must still find `first.png` cleanly,
        // which depends on `Index::spans` staying sorted in source order.
        let top_end = source.find("<p>filler line 0").unwrap();
        let top_md = preview
            .window(0..top_end)
            .formats(&source, 0..top_end, usize::MAX, None);
        assert_eq!(top_md.images.len(), 1);
        assert_eq!(top_md.images[0].file_src(), "first.png");

        // Both images wrapped by one `<a>` tag share the same Arc<str> URL
        // target.
        let full_md =
            preview
                .window(0..source.len())
                .formats(&source, 0..source.len(), usize::MAX, None);
        assert_eq!(full_md.images.len(), 3);
        assert_eq!(full_md.links.len(), 2);
        match (&full_md.links[0].target, &full_md.links[1].target) {
            (Target::Url(first), Target::Url(second)) => {
                assert_eq!(first.as_ref(), "https://example.com/shared-target");
                assert!(
                    std::sync::Arc::ptr_eq(first, second),
                    "wrapped HTML images should share one Arc<str> link target"
                );
            }
            other => panic!("expected shared URL targets, got {other:?}"),
        }
    }

    #[test]
    fn cross_block_html_anchor_links_images_across_blank_lines_and_incremental_edits() {
        let mut cache = crate::markdown::SyntaxCache::default();
        let doc = "<a href=\"#title\">\n\n<img src=\"photo.png\">\n\n</a>\n\n# Title";
        let index = crate::markdown::parse(doc, &mut cache);
        let md = index.formats(doc, 0..doc.len(), usize::MAX, None);
        assert_eq!(md.images.len(), 1);
        assert_eq!(md.links.len(), 1);
        assert_eq!(md.links[0].target, Target::Url("#title".into()));

        // Incrementally closing `<a href="#title">` in an earlier block forces
        // a full reparse and removes the inherited link from later blocks.
        let mut document =
            Document::new("<a href=\"#title\">\n\n<img src=\"photo.png\">\n\nTail".into());
        let before = document.preview(&mut cache);
        let before_src = document.source().to_owned();
        let before_md = before.window(0..before_src.len()).formats(
            &before_src,
            0..before_src.len(),
            usize::MAX,
            None,
        );
        assert_eq!(before_md.links.len(), 1);
        assert_eq!(before_md.links[0].target, Target::Url("#title".into()));

        let open_end = "<a href=\"#title\">".len();
        document.replace(Selection::at(open_end), open_end..open_end, "</a>", None);
        let after = document.preview(&mut cache);
        let after_src = document.source().to_owned();
        let after_md = after.window(0..after_src.len()).formats(
            &after_src,
            0..after_src.len(),
            usize::MAX,
            None,
        );
        assert_eq!(after_md.images.len(), 1);
        assert!(after_md.links.is_empty());
    }

    #[test]
    fn html_comments_across_blocks_and_unquoted_trailing_slash_urls() {
        let mut cache = crate::markdown::SyntaxCache::default();

        // 1. HTML comment opened inside an HTML block suppresses images across
        //    blank lines until `-->` closes it.
        let doc = concat!(
            "<div>\n<!--\n\n",
            "<img src='x.png'>\n\n",
            "![md](y.png)\n\n",
            "-->\n</div>\n\n",
            "![ok](real.png)"
        );
        let index = crate::markdown::parse(doc, &mut cache);
        let md = index.formats(doc, 0..doc.len(), usize::MAX, None);
        assert_eq!(md.images.len(), 1);
        assert_eq!(md.images[0].file_src(), "real.png");

        // Incremental edit inserting `<!--` into an earlier HTML block forces a
        // full reparse and hides the later image.
        let mut document = Document::new("<div>\n\n<img src='x.png'>\n\n</div>".into());
        let before = document.preview(&mut cache);
        let before_src = document.source().to_owned();
        let before_md = before.window(0..before_src.len()).formats(
            &before_src,
            0..before_src.len(),
            usize::MAX,
            None,
        );
        assert_eq!(before_md.images.len(), 1);

        document.replace(Selection::at(5), 5..5, "\n<!--", None);
        let after = document.preview(&mut cache);
        let after_src = document.source().to_owned();
        let after_md = after.window(0..after_src.len()).formats(
            &after_src,
            0..after_src.len(),
            usize::MAX,
            None,
        );
        assert!(after_md.images.is_empty());

        // 2. Trailing `/` inside an unquoted HTML attribute belongs to the
        //    value, not a self-closing tag delimiter.
        let linked = "<a href=https://example.com/><img src=\"pic.png\"></a>";
        let linked_index = crate::markdown::parse(linked, &mut cache);
        let linked_md = linked_index.formats(linked, 0..linked.len(), usize::MAX, None);
        assert_eq!(linked_md.images.len(), 1);
        assert_eq!(linked_md.links.len(), 1);
        assert_eq!(
            linked_md.links[0].target,
            Target::Url("https://example.com/".into())
        );

        // Apostrophe inside an unquoted value in an HTML block must not swallow
        // the following href.
        let quoted_in_unquoted = "<div>\n<a title=don't href=https://example.com/path/><img \
                                  src=\"pic.png\"></a>\n</div>";
        let q_index = crate::markdown::parse(quoted_in_unquoted, &mut cache);
        let q_md = q_index.formats(
            quoted_in_unquoted,
            0..quoted_in_unquoted.len(),
            usize::MAX,
            None,
        );
        assert_eq!(q_md.images.len(), 1);
        assert_eq!(q_md.links.len(), 1);
        assert_eq!(
            q_md.links[0].target,
            Target::Url("https://example.com/path/".into())
        );

        // 3. Empty HTML comments (`<!-->` and `<!--->`) are self-contained and
        //    do not suppress subsequent images or disable incremental parsing.
        let empty_inline = "Before <!--> ![a](a.png) and <!---> ![b](b.png)";
        let ei_index = crate::markdown::parse(empty_inline, &mut cache);
        assert!(!ei_index.has_cross_block_html);
        let ei_md = ei_index.formats(empty_inline, 0..empty_inline.len(), usize::MAX, None);
        assert_eq!(ei_md.images.len(), 2);
        assert_eq!(ei_md.images[0].file_src(), "a.png");
        assert_eq!(ei_md.images[1].file_src(), "b.png");

        let empty_block = "<div>\n<!--><img src=\"a.png\"><!---><img src=\"b.png\">\n</div>";
        let eb_index = crate::markdown::parse(empty_block, &mut cache);
        assert!(!eb_index.has_cross_block_html);
        let eb_md = eb_index.formats(empty_block, 0..empty_block.len(), usize::MAX, None);
        assert_eq!(eb_md.images.len(), 2);

        // 4. Self-contained HTML comments (`<!-- toc -->`) preserve incremental
        //    parsing for unrelated edits elsewhere in the document.
        let mut long_doc = String::from("<!-- toc -->\n\n");
        for i in 0..40 {
            long_doc.push_str(&format!("Paragraph {i} body text.\n\n"));
        }
        let mut preview = crate::markdown::Preview::new(&long_doc, &mut cache);
        let before = crop::Rope::from(long_doc.as_str());
        let mut after = before.clone();
        let edit_pos = long_doc.find("Paragraph 35").unwrap();
        after.replace(edit_pos..edit_pos, "Updated ");
        assert!(
            preview.update(&before, &after, edit_pos..edit_pos, "Updated ".len()),
            "self-contained HTML comment must not disable incremental parsing"
        );

        // 5. Standard HTML named character references are decoded in image
        //    `src`, `alt`, and wrapping `<a href>` attributes.
        let named = "<a href=\"https://example.com/caf&eacute;.html?a=1&copy=2\"><img \
                     src=\"caf&eacute;.png\" alt=\"A&nbsp;B &mdash; C\"></a>";
        let named_idx = crate::markdown::parse(named, &mut cache);
        let named_md = named_idx.formats(named, 0..named.len(), usize::MAX, None);
        assert_eq!(named_md.images.len(), 1);
        assert_eq!(named_md.images[0].file_src(), "café.png");
        assert_eq!(named_md.images[0].file_alt(), "A\u{00A0}B \u{2014} C");
        assert_eq!(named_md.links.len(), 1);
        assert_eq!(
            named_md.links[0].target,
            Target::Url("https://example.com/café.html?a=1&copy=2".into())
        );
    }

    #[test]
    fn excluded_image_descriptions_isolate_html_and_trailing_cr_keeps_caret_on_image_row() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

        // 1. HTML tags inside Markdown image alt text in headings or tables
        //    must not leak raw-text or anchor state to subsequent images.
        let mut cache = crate::markdown::SyntaxCache::default();
        let heading_doc = "# ![<title> card](logo.png)\n\n![ok](real.png)";
        let heading_idx = crate::markdown::parse(heading_doc, &mut cache);
        let heading_md = heading_idx.formats(heading_doc, 0..heading_doc.len(), usize::MAX, None);
        assert_eq!(heading_md.images.len(), 1);
        assert_eq!(heading_md.images[0].file_src(), "real.png");

        let table_doc =
            "| ![<a href=\"https://evil.example\">card](logo.png) |\n| --- |\n\n![ok](real.png)";
        let table_idx = crate::markdown::parse(table_doc, &mut cache);
        let table_md = table_idx.formats(table_doc, 0..table_doc.len(), usize::MAX, None);
        assert_eq!(table_md.images.len(), 1);
        assert_eq!(table_md.images[0].file_src(), "real.png");
        assert!(
            table_md.links.is_empty(),
            "anchor inside excluded table image description must not leak to later images"
        );

        // 2. Trailing lone `\r` at EOF keeps the image row and Ctrl-End / Home
        //    caret consistent on the second line instead of falling back to row
        //    0.
        let dir = tempfile::tempdir().unwrap();
        image::RgbaImage::from_pixel(40, 20, image::Rgba([20, 120, 200, 255]))
            .save(dir.path().join("photo.png"))
            .unwrap();
        let source = "first\n![x](photo.png)\r";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                dir.path().join("note.md"),
                Document::new(source.into()),
            )],
            true,
        );
        editor.images = crate::images::ImageStore::synchronous();
        let now = Instant::now();
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL)),
            80,
            10,
            now,
        );
        assert_eq!(editor.tabs[0].selection.cursor, source.len());
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE)),
            80,
            10,
            now,
        );
        assert_eq!(
            editor.tabs[0].selection.cursor,
            "first\n".len(),
            "Home after Ctrl-End on trailing lone CR must land at the start of line 2, not line 1"
        );
    }

    #[test]
    fn html_indented_closing_anchor_and_cross_block_cdata_boundaries() {
        use crop::Rope;

        use crate::markdown::Preview;
        use crate::markdown::SyntaxCache;
        use crate::markdown::Target;
        use crate::markdown::parse;

        // 1. An indented `</a>` after a blank line inside an HTML block
        //    (emitted by pulldown-cmark as an indented code block) must close
        //    the open wrapping anchor so later images do not inherit
        //    `first.md`.
        for src in [
            "<div>\n    <a href='first.md'><img src='first.png'>\n\n    \
             </a>\n</div>\n\n![other](second.png)",
            "<div>\n    <a href='first.md'>\n    <img src='first.png'>\n\n    \
             </a>\n</div>\n\n![other](second.png)",
            "> <div>\n>     <a href='first.md'><img src='first.png'>\n>\n>     </a>\n> \
             </div>\n>\n> ![other](second.png)",
        ] {
            let idx = parse(src, &mut SyntaxCache::default());
            let md = idx.formats(src, 0..src.len(), usize::MAX, None);
            let srcs: Vec<&str> = md.images.iter().map(|i| i.file_src()).collect();
            assert_eq!(srcs, vec!["first.png", "second.png"], "src: {src:?}");
            assert_eq!(
                md.links.len(),
                1,
                "only first.png should be linked: {src:?}"
            );
            assert_eq!(md.links[0].range, md.images[0].range);
            assert_eq!(md.links[0].target, Target::Url("first.md".into()));
        }

        // Indented code blocks must NOT open new links or collect images, and a
        // commented-out `</a>` inside an indented block must NOT close an open
        // anchor early.
        let code_src = "    <a href='code.md'><img src='code.png'>\n\n![real](real.png)";
        let code_idx = parse(code_src, &mut SyntaxCache::default());
        let code_md = code_idx.formats(code_src, 0..code_src.len(), usize::MAX, None);
        assert_eq!(
            code_md
                .images
                .iter()
                .map(|i| i.file_src())
                .collect::<Vec<_>>(),
            vec!["real.png"]
        );
        assert!(code_md.links.is_empty());

        let commented_close = "<div>\n    <a href='still.md'>\n\n    <!-- </a> \
                               -->\n\n![kept](kept.png)\n</a>\n</div>";
        let commented_idx = parse(commented_close, &mut SyntaxCache::default());
        let commented_md =
            commented_idx.formats(commented_close, 0..commented_close.len(), usize::MAX, None);
        assert_eq!(commented_md.images.len(), 1);
        assert_eq!(commented_md.links.len(), 1);
        assert_eq!(commented_md.links[0].target, Target::Url("still.md".into()));

        // 2. Cross-block CDATA sections inside HTML blocks must suppress images
        //    across blank lines, re-enable images after `]]>`, ignore HTML
        //    entity escapes like `]]&gt;`, and mark `has_cross_block_html`.
        let cdata_src = "<svg>\n<![CDATA[\n\n<img \
                         src='hide.png'>\n\n]]&gt;\n\n![also_hidden](hide2.png)\n\n]]>\n</svg>\n\\
                         n![other](second.png)";
        let cdata_idx = parse(cdata_src, &mut SyntaxCache::default());
        let cdata_md = cdata_idx.formats(cdata_src, 0..cdata_src.len(), usize::MAX, None);
        assert_eq!(
            cdata_md
                .images
                .iter()
                .map(|i| i.file_src())
                .collect::<Vec<_>>(),
            vec!["second.png"],
            "images inside a cross-block CDATA section must be ignored"
        );
        assert!(
            cdata_idx.has_cross_block_html,
            "cross-block CDATA must disable unsafe local incremental reparsing"
        );

        // Incremental `Preview::update` must decline local reparsing when
        // cross-block CDATA is present, and a full reparse after editing the
        // trailing paragraph keeps `hide.png` suppressed.
        let mut syntax = SyntaxCache::default();
        let mut preview = Preview::new(cdata_src, &mut syntax);
        let before = Rope::from(cdata_src);
        let edit_pos = cdata_src.find("second.png").unwrap();
        let mut after = before.clone();
        after.replace(edit_pos..edit_pos + "second.png".len(), "third.png");
        assert!(
            !preview.update(
                &before,
                &after,
                edit_pos..edit_pos + "second.png".len(),
                "third.png".len(),
            ),
            "cross-block CDATA must fall back to full reparse on edit"
        );
        let updated_src = after.to_string();
        let updated_idx = parse(&updated_src, &mut syntax);
        let updated_md = updated_idx.formats(&updated_src, 0..updated_src.len(), usize::MAX, None);
        assert_eq!(
            updated_md
                .images
                .iter()
                .map(|i| i.file_src())
                .collect::<Vec<_>>(),
            vec!["third.png"]
        );

        // 3. Closing HTML comment/CDATA/raw-text delimiters inside suppressed
        //    Markdown image or link destinations/titles must close the active
        //    suppression so following images still render, while entity-escaped
        //    `--&gt;` does not close early and new wrappers inside suppressed
        //    syntax are not opened.
        for src in [
            "<div>\n<!--\n\n![x](-->)\n\n![ok](ok.png)",
            "<div>\n<!--\n\n![x](x.png \"-->\")\n\n![ok](ok.png)",
            "<div>\n<!--\n\n![x](x.png \"-->\") ![ok](ok.png)",
            "<div>\n<!--\n\n[x](x.md \"-->\")\n\n![ok](ok.png)",
            "<svg>\n<![CDATA[\n\n![x](x.png \"]]>\")\n\n![ok](ok.png)",
            "<script>\n\n![x](x.png \"</script>\")\n\n![ok](ok.png)",
        ] {
            let idx = parse(src, &mut syntax);
            let md = idx.formats(src, 0..src.len(), usize::MAX, None);
            assert_eq!(
                md.images.iter().map(|i| i.file_src()).collect::<Vec<_>>(),
                vec!["ok.png"],
                "closing delimiter in suppressed element must re-enable ok.png: {src:?}"
            );
        }

        let escaped_title = "<div>\n<!--\n\n![x](x.png \"--&gt;\")\n\n![hidden](hidden.png)";
        let escaped_idx = parse(escaped_title, &mut syntax);
        let escaped_md =
            escaped_idx.formats(escaped_title, 0..escaped_title.len(), usize::MAX, None);
        assert!(
            escaped_md.images.is_empty(),
            "entity-escaped --&gt; in suppressed image title must not close HTML comment"
        );
    }

    #[test]
    fn html_closing_delimiters_in_reference_defs_inline_code_and_raw_text() {
        // HTML closing delimiters inside source ranges consumed by
        // pulldown-cmark without emitting events (such as link reference
        // definitions `[hidden]:\n-->`, `</textarea>`, or `</a>`) must still
        // close active HTML state.
        let mut syntax = crate::markdown::SyntaxCache::default();
        for doc in [
            "<div>\n<!--\n\n[hidden]:\n-->\n\n![ok](ok.png)",
            "<div>\n<textarea>\n\n[hidden]:\n</textarea>\n</div>\n\n![ok](ok.png)",
            "<svg>\n<![CDATA[\n\n[hidden]:\n]]>\n</svg>\n\n![ok](ok.png)",
        ] {
            let idx = crate::markdown::parse(doc, &mut syntax);
            let md = idx.formats(doc, 0..doc.len(), usize::MAX, None);
            assert_eq!(
                md.images.iter().map(|i| i.file_src()).collect::<Vec<_>>(),
                vec!["ok.png"],
                "closing delimiter in consumed reference definition must re-enable ok.png: {doc:?}"
            );
        }

        let ref_anchor = "<div>\n<a href='first.md'><img \
                          src='first.png'>\n\n[hidden]:\n</a>\n</div>\n\n![ok](ok.png)";
        let ref_idx = crate::markdown::parse(ref_anchor, &mut syntax);
        let ref_md = ref_idx.formats(ref_anchor, 0..ref_anchor.len(), usize::MAX, None);
        assert_eq!(ref_md.images.len(), 2);
        assert_eq!(ref_md.links.len(), 1);
        assert_eq!(ref_md.links[0].range, ref_md.images[0].range);

        // Raw-text closing tag inside an inline HTML comment event must end
        // raw-text suppression, process trailing HTML state, and propagate any
        // images discovered in the remainder with accurate source offsets.
        let inline_raw_close = "Use <textarea><!--</textarea> <!-- comment -->\n\n![pic](pic.png)";
        let irc_idx = crate::markdown::parse(inline_raw_close, &mut syntax);
        let irc_md = irc_idx.formats(
            inline_raw_close,
            0..inline_raw_close.len(),
            usize::MAX,
            None,
        );
        assert_eq!(
            irc_md
                .images
                .iter()
                .map(|i| i.file_src())
                .collect::<Vec<_>>(),
            vec!["pic.png"],
            "closing </textarea> inside inline HTML comment event must re-enable later images"
        );

        let inline_raw_then_close_anchor =
            "<a href='leak.md'><textarea><!--</textarea></a><!-- ok -->\n\n![pic](pic.png)";
        let irto_idx = crate::markdown::parse(inline_raw_then_close_anchor, &mut syntax);
        let irto_md = irto_idx.formats(
            inline_raw_then_close_anchor,
            0..inline_raw_then_close_anchor.len(),
            usize::MAX,
            None,
        );
        assert_eq!(
            irto_md
                .images
                .iter()
                .map(|i| i.file_src())
                .collect::<Vec<_>>(),
            vec!["pic.png"]
        );
        assert!(
            irto_md.links.is_empty(),
            "closing </a> after </textarea> in the same inline HTML event must close the open \
             anchor"
        );

        let inline_raw_with_img = "text <textarea><!--</textarea> <img src=\"b.png\"> -->";
        let irwi_idx = crate::markdown::parse(inline_raw_with_img, &mut syntax);
        let irwi_md = irwi_idx.formats(
            inline_raw_with_img,
            0..inline_raw_with_img.len(),
            usize::MAX,
            None,
        );
        assert_eq!(irwi_md.images.len(), 1);
        assert_eq!(irwi_md.images[0].file_src(), "b.png");
        assert_eq!(
            &inline_raw_with_img[irwi_md.images[0].range.clone()],
            "<img src=\"b.png\">"
        );

        let quoted_raw_with_img = "> text <textarea><!--</textarea>\n> <img src=\"b.png\"> -->";
        let qrwi_idx = crate::markdown::parse(quoted_raw_with_img, &mut syntax);
        let qrwi_md = qrwi_idx.formats(
            quoted_raw_with_img,
            0..quoted_raw_with_img.len(),
            usize::MAX,
            None,
        );
        assert_eq!(qrwi_md.images.len(), 1);
        assert_eq!(qrwi_md.images[0].file_src(), "b.png");
        assert_eq!(
            &quoted_raw_with_img[qrwi_md.images[0].range.clone()],
            "<img src=\"b.png\">"
        );

        // Raw-text closing tag inside a Markdown inline code event closes the
        // active raw-text wrapper so subsequent images render normally, while
        // inline code `</a>` without active suppression does not close `<a>`.
        let code_closes_raw = "Example <textarea>`syntax</textarea> and `other`\n\n![ok](ok.png)";
        let ccr_idx = crate::markdown::parse(code_closes_raw, &mut syntax);
        let ccr_md = ccr_idx.formats(code_closes_raw, 0..code_closes_raw.len(), usize::MAX, None);
        assert_eq!(
            ccr_md
                .images
                .iter()
                .map(|i| i.file_src())
                .collect::<Vec<_>>(),
            vec!["ok.png"],
            "closing </textarea> inside a Markdown code event must re-enable later images"
        );

        let code_anchor_stays = "<a href='keep.md'>`</a>` <img src='pic.png'></a>";
        let cas_idx = crate::markdown::parse(code_anchor_stays, &mut syntax);
        let cas_md = cas_idx.formats(
            code_anchor_stays,
            0..code_anchor_stays.len(),
            usize::MAX,
            None,
        );
        assert_eq!(cas_md.images.len(), 1);
        assert_eq!(cas_md.links.len(), 1);

        // Unmatched `<!--` and `<![CDATA[` inside an indented code block under
        // an open anchor scan in linear time and still close the anchor on
        // `</a>`.
        let many_comments = format!(
            "<a href='a.md'>\n\n    {}\n    </a>\n\n![ok](ok.png)",
            "<!-- ".repeat(4000)
        );
        let mc_idx = crate::markdown::parse(&many_comments, &mut syntax);
        let mc_md = mc_idx.formats(&many_comments, 0..many_comments.len(), usize::MAX, None);
        assert_eq!(mc_md.images.len(), 1);
        assert!(mc_md.links.is_empty());

        let many_cdata = format!(
            "<a href='a.md'>\n\n    {}\n    </a>\n\n![ok](ok.png)",
            "<![CDATA[ ".repeat(4000)
        );
        let mcd_idx = crate::markdown::parse(&many_cdata, &mut syntax);
        let mcd_md = mcd_idx.formats(&many_cdata, 0..many_cdata.len(), usize::MAX, None);
        assert_eq!(mcd_md.images.len(), 1);
        assert!(mcd_md.links.is_empty());
    }
}
