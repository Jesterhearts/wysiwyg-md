use std::sync::Arc;

use super::lexer::TagAttr;
use super::style::HtmlAlign;
use super::style::extract_style_attrs;
use crate::span::TextRange;

/// Parsed HTML `width` or `height` attribute dimension.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HtmlDimension {
    Pixels(u32),
    Percent(u16),
}

/// Optional HTML image size hints from `width` and `height` attributes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HtmlImageSize {
    pub width: Option<HtmlDimension>,
    pub height: Option<HtmlDimension>,
}

/// Parsed `<img ...>` tag with exact source byte range and optional enclosing
/// `<a href="...">` link target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HtmlImage {
    pub range: TextRange,
    pub src: String,
    pub alt: String,
    pub size: HtmlImageSize,
    pub align: Option<HtmlAlign>,
    pub link_href: Option<Arc<str>>,
}

/// Returns true when `attrs` contains an attribute matching `target` (already
/// ASCII-lowercased by `html5gum`).
pub(super) fn has_boolean_attr(
    attrs: &[TagAttr],
    target: &[u8],
) -> bool {
    attrs.iter().any(|attr| attr.name == target)
}

fn trim_html_ascii_ws(s: &str) -> &str {
    s.trim_matches(|c: char| matches!(c, '\t' | '\n' | '\x0C' | '\r' | ' '))
}

pub(super) fn extract_href(attrs: &[TagAttr]) -> Option<String> {
    for attr in attrs {
        if attr.name == b"href"
            && let Some(val) = attr.value.as_deref()
        {
            let trimmed = trim_html_ascii_ws(val);
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

pub(super) fn extract_id(attrs: &[TagAttr]) -> Option<String> {
    for attr in attrs {
        if attr.name == b"id"
            && let Some(val) = attr.value.as_deref()
            && !val.is_empty()
        {
            return Some(val.to_owned());
        }
    }
    None
}

pub(super) fn build_image(
    attrs: &[TagAttr],
    range: TextRange,
    link_href: Option<Arc<str>>,
) -> Option<HtmlImage> {
    let mut src: Option<String> = None;
    let mut alt: Option<String> = None;
    let mut size = HtmlImageSize::default();
    for attr in attrs {
        let Some(val) = attr.value.as_deref() else {
            continue;
        };
        if attr.name == b"src" && src.is_none() {
            // Strip leading and trailing HTML ASCII whitespace per HTML URL
            // attribute rules while preserving non-ASCII whitespace and
            // angle-bracket paths. Reject empty trimmed URLs.
            let trimmed = trim_html_ascii_ws(val);
            if !trimmed.is_empty() {
                src = Some(trimmed.to_owned());
            }
        } else if attr.name == b"alt" && alt.is_none() {
            alt = Some(val.to_owned());
        } else if attr.name == b"width" && size.width.is_none() {
            size.width = parse_dimension(val);
        } else if attr.name == b"height" && size.height.is_none() {
            size.height = parse_dimension(val);
        }
    }
    let align = extract_style_attrs(attrs, None).align;
    Some(HtmlImage {
        range,
        src: src?,
        alt: alt.unwrap_or_default(),
        size,
        align,
        link_href,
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
    let bytes = trimmed.as_bytes();
    let px = if bytes.len() >= 2 && bytes[bytes.len() - 2..].eq_ignore_ascii_case(b"px") {
        &trimmed[..bytes.len() - 2]
    } else {
        trimmed
    }
    .trim();
    let value: u32 = px.parse().ok()?;
    (value > 0).then_some(HtmlDimension::Pixels(value))
}
