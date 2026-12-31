use super::lexer::TagAttr;

/// Horizontal alignment parsed from HTML `align` attributes or `<center>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HtmlAlign {
    Left,
    Center,
    Right,
}

/// 24-bit sRGB color parsed from an HTML `color` or `bgcolor` attribute.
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

/// Presentation attributes extracted from an HTML opening tag's `align`,
/// `color`, and `bgcolor` attributes.
///
/// Design note: inline CSS `style="..."` declarations are deliberately not
/// parsed. GitHub-flavored Markdown strips `style` attributes and relies on
/// HTML presentation attributes (`align`, `color`, `bgcolor`) instead, keeping
/// HTML support simple and predictable for a Markdown editor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct HtmlStyleAttrs {
    pub align: Option<HtmlAlign>,
    pub color: Option<HtmlColor>,
    pub background: Option<HtmlColor>,
}

impl HtmlStyleAttrs {
    pub const fn is_empty(self) -> bool {
        self.align.is_none() && self.color.is_none() && self.background.is_none()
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

/// Parses an HTML color attribute value into an [`HtmlColor`].
///
/// Supports `#rgb`, `#rrggbb`, and CSS named colors via `palette`.
pub fn parse_html_color(raw: &str) -> Option<HtmlColor> {
    let trimmed = trim_html_ascii_ws(raw);
    if trimmed.is_empty() {
        return None;
    }
    if let Some(hex) = trimmed.strip_prefix('#') {
        return parse_hex_color(hex);
    }
    parse_named_color(trimmed)
}

pub(super) fn extract_style_attrs(
    attrs: &[TagAttr],
    default_align: Option<HtmlAlign>,
) -> HtmlStyleAttrs {
    let mut out = HtmlStyleAttrs {
        align: default_align,
        color: None,
        background: None,
    };
    for attr in attrs {
        let Some(val) = attr.value.as_deref() else {
            continue;
        };
        if attr.name == b"align" {
            if let Some(align) = parse_html_align(val) {
                out.align = Some(align);
            }
        } else if attr.name == b"color" {
            if let Some(color) = parse_html_color(val) {
                out.color = Some(color);
            }
        } else if attr.name == b"bgcolor"
            && let Some(bg) = parse_html_color(val)
        {
            out.background = Some(bg);
        }
    }
    out
}

fn parse_hex_color(hex: &str) -> Option<HtmlColor> {
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    match hex.len() {
        3 => {
            let r = u8::from_str_radix(&hex[0..1], 16).ok()?;
            let g = u8::from_str_radix(&hex[1..2], 16).ok()?;
            let b = u8::from_str_radix(&hex[2..3], 16).ok()?;
            Some(HtmlColor::new(r * 17, g * 17, b * 17))
        }
        6 => {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            Some(HtmlColor::new(r, g, b))
        }
        _ => None,
    }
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
