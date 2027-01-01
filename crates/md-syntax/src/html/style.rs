use std::str::FromStr;

use palette::Srgb;

use super::lexer::TagAttr;

/// Horizontal alignment parsed from HTML `align` attributes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HtmlAlign {
    Left,
    Center,
    Right,
}

/// 24-bit sRGB color parsed from an HTML `color` attribute.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HtmlColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl HtmlColor {
    pub const fn new(
        r: u8,
        g: u8,
        b: u8,
    ) -> Self {
        Self { r, g, b }
    }
}

/// Presentation attributes extracted from an HTML opening tag's `align` and
/// `color` attributes.
///
/// Inline CSS `style` declarations and `bgcolor` attributes are not parsed
/// because GitHub's HTML sanitization filter strips them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct HtmlStyleAttrs {
    pub align: Option<HtmlAlign>,
    pub color: Option<HtmlColor>,
}

impl HtmlStyleAttrs {
    pub const fn is_empty(self) -> bool {
        self.align.is_none() && self.color.is_none()
    }
}

fn trim_html_ascii_ws(s: &str) -> &str {
    s.trim_matches(|c: char| matches!(c, '\t' | '\n' | '\x0C' | '\r' | ' '))
}

/// Parses an HTML `align` attribute keyword (`left`, `center`, `right`).
pub fn parse_html_align(raw: &str) -> Option<HtmlAlign> {
    let trimmed = trim_html_ascii_ws(raw);
    if trimmed.eq_ignore_ascii_case("left") {
        Some(HtmlAlign::Left)
    } else if trimmed.eq_ignore_ascii_case("center") {
        Some(HtmlAlign::Center)
    } else if trimmed.eq_ignore_ascii_case("right") {
        Some(HtmlAlign::Right)
    } else {
        None
    }
}

/// Parses an HTML color attribute value into an [`HtmlColor`] using `palette`.
///
/// Supports `#rgb`, `#rrggbb`, and CSS named colors.
pub fn parse_html_color(raw: &str) -> Option<HtmlColor> {
    let trimmed = trim_html_ascii_ws(raw);
    if trimmed.is_empty() {
        return None;
    }
    if let Some(hex) = trimmed.strip_prefix('#') {
        if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let srgb = Srgb::<u8>::from_str(trimmed).ok()?;
        return Some(HtmlColor::new(srgb.red, srgb.green, srgb.blue));
    }
    parse_named_color(trimmed)
}

pub(super) fn extract_style_attrs(attrs: &[TagAttr]) -> HtmlStyleAttrs {
    let mut out = HtmlStyleAttrs::default();
    for attr in attrs {
        let Some(val) = attr.value.as_deref() else {
            continue;
        };
        if attr.name == b"align" {
            if let Some(align) = parse_html_align(val) {
                out.align = Some(align);
            }
        } else if attr.name == b"color"
            && let Some(color) = parse_html_color(val)
        {
            out.color = Some(color);
        }
    }
    out
}

fn parse_named_color(name: &str) -> Option<HtmlColor> {
    if name.len() > 32 || !name.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    let mut lower = [0u8; 32];
    for (dst, &src) in lower.iter_mut().zip(name.as_bytes()) {
        *dst = src.to_ascii_lowercase();
    }
    let key = std::str::from_utf8(&lower[..name.len()]).ok()?;
    let srgb = palette::named::from_str(key)?;
    Some(HtmlColor::new(srgb.red, srgb.green, srgb.blue))
}
