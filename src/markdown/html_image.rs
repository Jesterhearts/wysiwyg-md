use std::ops::Range;

use super::HtmlDimension;
use super::Image;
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

pub(super) struct ScannedImage {
    pub image: Image,
    pub link_target: Option<Target>,
}

#[derive(Default)]
pub(super) struct ScannedHtml {
    pub images: Vec<ScannedImage>,
    pub details_tags: Vec<DetailsTag>,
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
}

impl HtmlScanState {
    pub(super) fn suppresses_images(&self) -> bool {
        self.raw_text_tag.is_some() || self.in_comment || self.in_cdata
    }

    pub(super) fn has_open_state(&self) -> bool {
        self.raw_text_tag.is_some()
            || self.in_comment
            || self.in_cdata
            || self.html_link.is_some()
            || self.details_depth > 0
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
        if self.html_link.is_some() {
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
                    if name_len == 1
                        && after[..1].eq_ignore_ascii_case(b"a")
                        && after
                            .get(1)
                            .is_some_and(|b| b.is_ascii_whitespace() || *b == b'/' || *b == b'>')
                    {
                        self.html_link = None;
                        break;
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
            } else if close_name.eq_ignore_ascii_case(b"details") {
                state.details_depth = state.details_depth.saturating_sub(1);
                return ScannedHtml {
                    images: Vec::new(),
                    details_tags: vec![DetailsTag::CloseDetails {
                        range: source_range,
                    }],
                };
            } else if close_name.eq_ignore_ascii_case(b"summary") {
                return ScannedHtml {
                    images: Vec::new(),
                    details_tags: vec![DetailsTag::CloseSummary {
                        range: source_range,
                    }],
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
            };
        }
        return ScannedHtml::default();
    }
    if name.eq_ignore_ascii_case(b"summary") {
        if !tag.self_closing {
            return ScannedHtml {
                images: Vec::new(),
                details_tags: vec![DetailsTag::OpenSummary {
                    range: source_range,
                }],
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
        };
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
            i += 1;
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
                } else if close_name.eq_ignore_ascii_case(b"details") {
                    state.details_depth = state.details_depth.saturating_sub(1);
                    out.details_tags.push(DetailsTag::CloseDetails {
                        range: base + i..base + end,
                    });
                } else if close_name.eq_ignore_ascii_case(b"summary") {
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
        src,
        alt,
        size,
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
        assert_eq!(found[0].src, "a&b.png");
        assert_eq!(found[0].alt, "Hello \"World\"");
        assert_eq!(found[0].size.width, Some(HtmlDimension::Pixels(320)));
        assert_eq!(found[0].size.height, Some(HtmlDimension::Percent(50)));
        assert_eq!(
            &html[found[0].range.start - 10..found[0].range.end - 10],
            "<img src=\"a&amp;b.png\" alt='Hello &quot;World&quot;' width=\"320px\" \
             height=\"50%\">"
        );

        assert_eq!(found[1].src, "plain.jpg");
        assert_eq!(found[1].alt, "");
        assert_eq!(found[1].size.width, None);
        assert_eq!(found[1].size.height, Some(HtmlDimension::Pixels(200)));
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
        assert_eq!(found[0].src, "real.png");
        assert_eq!(found[0].alt, "界");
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
        assert_eq!(found[0].src, "ok.png");
        assert_eq!(found[0].range, 2..20);

        // An unclosed `<img ...` tag must not swallow the following `<img ...>`
        // tag when a `<` appears outside quoted attribute values, while `<`
        // inside a quoted attribute value remains allowed.
        let unclosed = "<div>\n<img src=\"x.png\"\n<img src=\"y.png\">\n</div>";
        let found = scan_images(unclosed, 0);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].src, "y.png");
        assert_eq!(&unclosed[found[0].range.clone()], "<img src=\"y.png\">");

        let quoted_lt = "<img alt=\"a < b\" src=\"quoted.png\">";
        let found = scan_images(quoted_lt, 0);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].src, "quoted.png");
        assert_eq!(found[0].alt, "a < b");
    }
}
