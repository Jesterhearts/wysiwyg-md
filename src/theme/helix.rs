//! Helix TOML theme parser and scope mapper.
//!
//! # Design Policy
//!
//! - **Trust authored styles**: Explicitly configured Helix scopes (selection,
//!   search matches, status line, active tab, popup selection, and inline code)
//!   are rendered as written without contrast-rewriting or collision-avoidance
//!   heuristics. Missing scopes fall back to `md-edit`'s built-in defaults.
//! - **Direct `[palette]` values**: Entries in `[palette]` must be literal
//!   colors (`#rgb`, `#rrggbb`, built-in ANSI names, `"default"`, or `0..=255`
//!   ANSI-256 indices), matching Helix's own `[palette]` format rather than
//!   resolving palette-to-palette alias chains.

use std::borrow::Cow;
use std::collections::HashMap;
use std::io;

use super::MarkdownTheme;
use super::SemanticColors;
use super::SurfaceTheme;
use super::SyntaxTheme;
use super::SyntaxToken;
use super::Theme;
use super::ThemeColor;
use super::ThemeStyle;
use super::UiTheme;
use crate::style::Ansi256Color;
use crate::style::AnsiColor;
use crate::style::Color;
use crate::style::Effects;
use crate::style::MATCH_STYLE;
use crate::style::RgbColor;
use crate::style::SELECTION_STYLE;
use crate::style::Style;

/// Raw parsed Helix TOML theme before inheritance merging and palette lookup.
#[derive(Clone, Debug, Default)]
pub(crate) struct RawHelixTheme {
    pub(crate) inherits: Option<String>,
    pub(crate) palette: HashMap<String, toml::Value>,
    pub(crate) styles: HashMap<String, toml::Value>,
}

/// Resolved Helix style for a single scope key.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct HelixStyle {
    fg: ThemeColor,
    bg: ThemeColor,
    underline_color: ThemeColor,
    effects: Effects,
}

impl HelixStyle {
    fn to_theme_style(self) -> ThemeStyle {
        ThemeStyle {
            fg: self.fg,
            bg: self.bg,
            underline_color: self.underline_color,
            effects: self.effects,
        }
    }

    fn is_empty(self) -> bool {
        self.fg == ThemeColor::Inherit
            && self.bg == ThemeColor::Inherit
            && self.underline_color == ThemeColor::Inherit
            && self.effects == Effects::new()
    }
}

/// Parses a standalone Helix TOML theme string (without external `inherits`)
/// into a resolved [`Theme`].
#[cfg(test)]
pub fn parse_helix_theme(
    name: &str,
    input: &str,
) -> io::Result<Theme> {
    let raw = parse_raw_helix_theme(input)?;
    match raw.inherits.as_deref() {
        None => {}
        Some(parent) if parent.eq_ignore_ascii_case(super::DEFAULT_THEME_NAME) => {}
        Some(parent) => {
            return Err(invalid_data(format!(
                "theme inherits '{parent}', which requires loading from disk"
            )));
        }
    }
    build_theme_from_raw(name, &raw)
}

pub(crate) fn parse_raw_helix_theme(input: &str) -> io::Result<RawHelixTheme> {
    let table: toml::Table = toml::from_str(input).map_err(invalid_data)?;
    let mut raw = RawHelixTheme::default();
    for (key, value) in table {
        if key == "inherits" {
            let parent = value
                .as_str()
                .ok_or_else(|| invalid_data("inherits must be a string"))?
                .trim();
            if parent.is_empty() {
                return Err(invalid_data("inherits must not be empty"));
            }
            raw.inherits = Some(parent.to_owned());
        } else if key == "palette" {
            let palette_table = value
                .as_table()
                .ok_or_else(|| invalid_data("palette must be a table"))?;
            for (color_name, color_value) in palette_table {
                raw.palette.insert(color_name.clone(), color_value.clone());
            }
        } else {
            flatten_style_entry(&key, value, &mut raw.styles);
        }
    }
    Ok(raw)
}

/// Merges `child` on top of `parent` before palette lookup, matching Helix's
/// inheritance rules so palette overrides recolor inherited scopes.
pub(crate) fn merge_raw_themes(
    mut parent: RawHelixTheme,
    child: RawHelixTheme,
) -> RawHelixTheme {
    parent.inherits = None;
    parent.palette.extend(child.palette);
    parent.styles.extend(child.styles);
    parent
}

pub(crate) fn build_theme_from_raw(
    name: &str,
    raw: &RawHelixTheme,
) -> io::Result<Theme> {
    let palette = resolve_palette(&raw.palette)?;
    let mut scopes = HashMap::with_capacity(raw.styles.len());
    for (scope, value) in &raw.styles {
        let style = parse_helix_style(scope, value, &palette)?;
        scopes.insert(scope.clone(), style);
    }
    Ok(map_helix_scopes(name, &scopes))
}

fn is_style_table_key(key: &str) -> bool {
    matches!(key, "fg" | "bg" | "underline" | "modifiers")
}

fn flatten_style_entry(
    prefix: &str,
    value: toml::Value,
    out: &mut HashMap<String, toml::Value>,
) {
    match value {
        toml::Value::Table(table) => {
            if table.is_empty() {
                out.insert(prefix.to_owned(), toml::Value::Table(table));
                return;
            }
            let mut style_fields = toml::Table::new();
            let mut child_scopes = Vec::new();
            for (child_key, child_val) in table {
                if is_style_table_key(&child_key) {
                    style_fields.insert(child_key, child_val);
                } else {
                    child_scopes.push((child_key, child_val));
                }
            }
            if !style_fields.is_empty() {
                out.insert(prefix.to_owned(), toml::Value::Table(style_fields));
            }
            for (child_key, child_val) in child_scopes {
                let full = format!("{prefix}.{child_key}");
                flatten_style_entry(&full, child_val, out);
            }
        }
        other => {
            out.insert(prefix.to_owned(), other);
        }
    }
}

/// Parses `[palette]` entries directly as literal colors (hex, ANSI names,
/// `"default"`, or 0..=255 indices), matching Helix's own palette semantics.
fn resolve_palette(raw: &HashMap<String, toml::Value>) -> io::Result<HashMap<String, ThemeColor>> {
    let mut resolved = HashMap::with_capacity(raw.len());
    for (key, value) in raw {
        let context = format!("palette.{key}");
        let color = parse_literal_or_builtin_value(&context, value)?;
        resolved.insert(key.clone(), color);
    }
    Ok(resolved)
}

fn parse_literal_or_builtin_value(
    context: &str,
    value: &toml::Value,
) -> io::Result<ThemeColor> {
    match value {
        toml::Value::Integer(idx) => parse_ansi256_int(*idx, context),
        toml::Value::String(s) => {
            let trimmed = s.trim();
            parse_literal_color(trimmed)
                .or_else(|| parse_builtin_color(trimmed))
                .ok_or_else(|| invalid_data(format!("{context}: unknown color '{trimmed}'")))
        }
        _ => Err(invalid_data(format!(
            "{context}: expected color string or 0..=255 integer"
        ))),
    }
}

fn parse_color_value(
    context: &str,
    value: &toml::Value,
    palette: &HashMap<String, ThemeColor>,
) -> io::Result<ThemeColor> {
    if let toml::Value::String(s) = value
        && let Some(&color) = palette.get(s.trim())
    {
        return Ok(color);
    }
    parse_literal_or_builtin_value(context, value)
}

fn parse_ansi256_int(
    idx: i64,
    context: &str,
) -> io::Result<ThemeColor> {
    let byte = u8::try_from(idx).map_err(|_| {
        invalid_data(format!(
            "{context}: ANSI 256 color index {idx} out of range 0..=255"
        ))
    })?;
    Ok(ThemeColor::Color(Color::Ansi256(Ansi256Color(byte))))
}

fn parse_literal_color(text: &str) -> Option<ThemeColor> {
    if let Some(hex) = text.strip_prefix('#') {
        return parse_hex_rgb(hex).map(|rgb| ThemeColor::Color(Color::Rgb(rgb)));
    }
    if !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) {
        return text
            .parse::<u8>()
            .ok()
            .map(|n| ThemeColor::Color(Color::Ansi256(Ansi256Color(n))));
    }
    None
}

fn parse_hex_rgb(hex: &str) -> Option<RgbColor> {
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    match hex.len() {
        3 => {
            let r = u8::from_str_radix(&hex[0..1], 16).ok()?;
            let g = u8::from_str_radix(&hex[1..2], 16).ok()?;
            let b = u8::from_str_radix(&hex[2..3], 16).ok()?;
            Some(RgbColor(r * 17, g * 17, b * 17))
        }
        6 => {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            Some(RgbColor(r, g, b))
        }
        _ => None,
    }
}

fn parse_builtin_color(name: &str) -> Option<ThemeColor> {
    let color = match name {
        "default" => return Some(ThemeColor::Default),
        "black" => AnsiColor::Black,
        "red" => AnsiColor::Red,
        "green" => AnsiColor::Green,
        "yellow" => AnsiColor::Yellow,
        "blue" => AnsiColor::Blue,
        "magenta" => AnsiColor::Magenta,
        "cyan" => AnsiColor::Cyan,
        "light-gray" => AnsiColor::White,
        "gray" | "light-black" => AnsiColor::BrightBlack,
        "light-red" => AnsiColor::BrightRed,
        "light-green" => AnsiColor::BrightGreen,
        "light-yellow" => AnsiColor::BrightYellow,
        "light-blue" => AnsiColor::BrightBlue,
        "light-magenta" => AnsiColor::BrightMagenta,
        "light-cyan" => AnsiColor::BrightCyan,
        "white" => AnsiColor::BrightWhite,
        _ => return None,
    };
    Some(ThemeColor::Color(Color::Ansi(color)))
}

fn parse_helix_style(
    scope: &str,
    value: &toml::Value,
    palette: &HashMap<String, ThemeColor>,
) -> io::Result<HelixStyle> {
    match value {
        toml::Value::String(_) | toml::Value::Integer(_) => {
            let fg = parse_color_value(scope, value, palette)?;
            Ok(HelixStyle {
                fg,
                ..HelixStyle::default()
            })
        }
        toml::Value::Table(table) => {
            let mut style = HelixStyle::default();
            if let Some(fg_val) = table.get("fg") {
                style.fg = parse_color_value(&format!("{scope}.fg"), fg_val, palette)?;
            }
            if let Some(bg_val) = table.get("bg") {
                style.bg = parse_color_value(&format!("{scope}.bg"), bg_val, palette)?;
            }
            if let Some(mods_val) = table.get("modifiers") {
                let mods = mods_val
                    .as_array()
                    .ok_or_else(|| invalid_data(format!("{scope}.modifiers: expected array")))?;
                for item in mods {
                    let mod_name = item.as_str().ok_or_else(|| {
                        invalid_data(format!("{scope}.modifiers: expected string"))
                    })?;
                    style.effects |= parse_modifier(scope, mod_name)?;
                }
            }
            if let Some(ul_val) = table.get("underline") {
                let ul = ul_val
                    .as_table()
                    .ok_or_else(|| invalid_data(format!("{scope}.underline: expected table")))?;
                if let Some(color_val) = ul.get("color") {
                    style.underline_color =
                        parse_color_value(&format!("{scope}.underline.color"), color_val, palette)?;
                }
                if let Some(ul_style_val) = ul.get("style") {
                    let ul_style = ul_style_val.as_str().ok_or_else(|| {
                        invalid_data(format!("{scope}.underline.style: expected string"))
                    })?;
                    style.effects |= parse_underline_style(scope, ul_style)?;
                }
            }
            Ok(style)
        }
        _ => Err(invalid_data(format!(
            "{scope}: expected color string or style table"
        ))),
    }
}

fn parse_modifier(
    scope: &str,
    name: &str,
) -> io::Result<Effects> {
    match name {
        "bold" => Ok(Effects::BOLD),
        "dim" => Ok(Effects::DIMMED),
        "italic" => Ok(Effects::ITALIC),
        "underlined" => Ok(Effects::UNDERLINE),
        "slow_blink" | "rapid_blink" => Ok(Effects::BLINK),
        "reversed" => Ok(Effects::INVERT),
        "hidden" => Ok(Effects::HIDDEN),
        "crossed_out" => Ok(Effects::STRIKETHROUGH),
        other => Err(invalid_data(format!(
            "{scope}.modifiers: unknown modifier '{other}'"
        ))),
    }
}

fn parse_underline_style(
    scope: &str,
    name: &str,
) -> io::Result<Effects> {
    match name {
        "line" => Ok(Effects::UNDERLINE),
        "curl" => Ok(Effects::UNDERLINE | Effects::CURLY_UNDERLINE),
        "dashed" => Ok(Effects::UNDERLINE | Effects::DASHED_UNDERLINE),
        "dotted" => Ok(Effects::UNDERLINE | Effects::DOTTED_UNDERLINE),
        "double_line" => Ok(Effects::UNDERLINE | Effects::DOUBLE_UNDERLINE),
        other => Err(invalid_data(format!(
            "{scope}.underline.style: unknown underline style '{other}'"
        ))),
    }
}

/// Walks dotted Helix scope prefixes from most specific to least specific
/// (`"markup.heading.1"` -> `"markup.heading"` -> `"markup"`).
fn scope_prefixes(scope: &str) -> impl Iterator<Item = &str> {
    let mut current = Some(scope);
    std::iter::from_fn(move || {
        let out = current?;
        current = out.rsplit_once('.').map(|(parent, _)| parent);
        Some(out)
    })
}

fn lookup_exact_style(
    scopes: &HashMap<String, HelixStyle>,
    scope: &str,
) -> Option<HelixStyle> {
    scopes.get(scope).copied()
}

fn lookup_field<T>(
    scopes: &HashMap<String, HelixStyle>,
    candidates: &[&str],
    extract: impl Fn(HelixStyle) -> Option<T>,
) -> Option<T> {
    for &candidate in candidates {
        for prefix in scope_prefixes(candidate) {
            if let Some(&style) = scopes.get(prefix)
                && let Some(value) = extract(style)
            {
                return Some(value);
            }
        }
    }
    None
}

fn lookup_exact_color(
    scopes: &HashMap<String, HelixStyle>,
    scope: &str,
    extract: impl Fn(HelixStyle) -> ThemeColor,
) -> Option<ThemeColor> {
    let style = *scopes.get(scope)?;
    let color = extract(style);
    if color != ThemeColor::Inherit {
        Some(color)
    } else if style.is_empty() {
        Some(ThemeColor::Inherit)
    } else {
        None
    }
}

fn lookup_color(
    scopes: &HashMap<String, HelixStyle>,
    candidates: &[&str],
    extract: impl Fn(HelixStyle) -> ThemeColor,
) -> ThemeColor {
    lookup_field(scopes, candidates, |s| {
        let color = extract(s);
        if color != ThemeColor::Inherit {
            Some(color)
        } else if s.is_empty() {
            // An explicitly empty table `{}` clears any parent scope styling
            // instead of continuing the prefix walk.
            Some(ThemeColor::Inherit)
        } else {
            None
        }
    })
    .unwrap_or(ThemeColor::Inherit)
}

fn lookup_style(
    scopes: &HashMap<String, HelixStyle>,
    candidates: &[&str],
) -> Option<HelixStyle> {
    lookup_field(scopes, candidates, Some)
}

fn map_helix_scopes(
    name: &str,
    scopes: &HashMap<String, HelixStyle>,
) -> Theme {
    let surface_fg = lookup_color(scopes, &["ui.text", "ui.background"], |s| s.fg).explicit();
    let surface_bg = match scopes.get("ui.background") {
        Some(s) => s.bg.explicit(),
        None => lookup_color(scopes, &["ui.text"], |s| s.bg).explicit(),
    };
    let surface = SurfaceTheme {
        fg: surface_fg,
        bg: surface_bg,
    };

    let accent = lookup_exact_color(scopes, "ui.text.focus", |s| s.fg)
        .unwrap_or_else(|| lookup_color(scopes, &["markup.heading", "info", "keyword"], |s| s.fg))
        .or_color(Color::Ansi(AnsiColor::Cyan));
    let info_fg = lookup_color(
        scopes,
        &["info", "diagnostic.info", "markup.link.url"],
        |s| s.fg,
    )
    .or_color(Color::Ansi(AnsiColor::Blue));
    let success_fg = lookup_color(scopes, &["diff.plus", "string", "hint"], |s| s.fg)
        .or_color(Color::Ansi(AnsiColor::Green));
    let warning_fg = lookup_color(
        scopes,
        &["warning", "diagnostic.warning", "constant"],
        |s| s.fg,
    )
    .or_color(Color::Ansi(AnsiColor::Yellow));
    let error_fg = lookup_color(scopes, &["error", "diagnostic.error", "diff.minus"], |s| {
        s.fg
    })
    .or_color(Color::Ansi(AnsiColor::Red));
    let important_fg = lookup_color(scopes, &["keyword", "special", "markup.heading"], |s| s.fg)
        .or_color(Color::Ansi(AnsiColor::Magenta));
    let dim_style = match lookup_exact_color(scopes, "ui.text.inactive", |s| s.fg)
        .unwrap_or_else(|| lookup_color(scopes, &["ui.linenr", "comment"], |s| s.fg))
    {
        ThemeColor::Inherit => ThemeStyle::from_style(Style::new().dimmed()),
        fg => ThemeStyle {
            fg,
            ..ThemeStyle::inherit()
        },
    };

    let semantic = SemanticColors {
        accent,
        info: info_fg,
        success: success_fg,
        warning: warning_fg,
        error: error_fg,
        important: important_fg,
        dim: dim_style,
    };

    // Trust authored selection and search-match styles as written, falling back
    // to built-in defaults only when those scopes are absent. Look up
    // `ui.cursor.match` exactly so `ui.cursor` does not hijack search matches.
    let selection = lookup_style(scopes, &["ui.selection.primary", "ui.selection"]).map_or(
        ThemeStyle::from_style(SELECTION_STYLE),
        HelixStyle::to_theme_style,
    );
    let search_match = lookup_exact_style(scopes, "ui.cursor.match").map_or(
        ThemeStyle::from_style(MATCH_STYLE),
        HelixStyle::to_theme_style,
    );

    let status_bar = lookup_style(scopes, &["ui.statusline"]).map_or(
        ThemeStyle::from_style(Style::new().invert()),
        HelixStyle::to_theme_style,
    );
    // Look up inactive tab bar scopes directly so an absent
    // `ui.statusline.inactive` does not walk up to `ui.statusline` and collide
    // with `tab_active`. Keep `ui.bufferline.background` separate from
    // `ui.bufferline` so the empty strip background stays distinct from
    // inactive tab labels when both are authored.
    let tab_inactive = lookup_exact_style(scopes, "ui.bufferline")
        .or_else(|| lookup_exact_style(scopes, "ui.statusline.inactive"))
        .map_or(ThemeStyle::inherit(), HelixStyle::to_theme_style);
    let tab_bar = lookup_exact_style(scopes, "ui.bufferline.background")
        .map_or(tab_inactive, HelixStyle::to_theme_style);
    let tab_active = match lookup_exact_style(scopes, "ui.bufferline.active")
        .or_else(|| lookup_exact_style(scopes, "ui.statusline"))
    {
        Some(s) => {
            let mut style = s.to_theme_style();
            style.effects |= Effects::BOLD;
            style
        }
        None => ThemeStyle::from_style(Style::new().bold().invert()),
    };

    let popup_fg = lookup_color(scopes, &["ui.popup", "ui.menu"], |s| s.fg).resolve(surface_fg);
    let popup_bg = lookup_color(scopes, &["ui.popup", "ui.menu"], |s| s.bg).resolve(surface_bg);
    let popup_border_fg =
        lookup_color(scopes, &["ui.window", "ui.popup", "info"], |s| s.fg).or(accent);
    let popup_title_fg = lookup_exact_color(scopes, "ui.text.focus", |s| s.fg)
        .unwrap_or_else(|| lookup_color(scopes, &["markup.heading"], |s| s.fg))
        .or(popup_border_fg);
    // Check `ui.menu.selected` directly before `ui.selection` so parent
    // `ui.menu` styling does not mask the selected row.
    let popup_selected = lookup_exact_style(scopes, "ui.menu.selected")
        .or_else(|| lookup_style(scopes, &["ui.selection.primary", "ui.selection"]))
        .map_or(
            ThemeStyle::from_style(Style::new().invert()),
            HelixStyle::to_theme_style,
        );
    let heading_fg = lookup_color(
        scopes,
        &["markup.heading.1", "markup.heading", "info"],
        |s| s.fg,
    )
    .or(accent);

    let gutter_bg = lookup_color(scopes, &["ui.gutter"], |s| s.bg).explicit();
    let line_number =
        lookup_exact_style(scopes, "ui.linenr").map_or(dim_style, HelixStyle::to_theme_style);
    let line_number_selected = lookup_exact_style(scopes, "ui.linenr.selected").map_or(
        ThemeStyle {
            effects: Effects::BOLD,
            ..ThemeStyle::inherit()
        },
        HelixStyle::to_theme_style,
    );
    let sidebar_border_fg = lookup_color(scopes, &["ui.window", "ui.gutter"], |s| s.fg);
    let sidebar_border = if sidebar_border_fg != ThemeColor::Inherit {
        ThemeStyle {
            fg: sidebar_border_fg,
            ..ThemeStyle::inherit()
        }
    } else {
        dim_style
    };
    let scroll_scope = lookup_exact_style(scopes, "ui.menu.scroll");
    let scrollbar_track = ThemeStyle {
        bg: scroll_scope.map_or(ThemeColor::Inherit, |s| s.bg),
        ..dim_style
    };
    let scrollbar_thumb_fg = scroll_scope
        .and_then(|s| (s.fg != ThemeColor::Inherit).then_some(s.fg))
        .unwrap_or(sidebar_border_fg);
    let scrollbar_thumb = ThemeStyle {
        fg: scrollbar_thumb_fg,
        ..ThemeStyle::inherit()
    };

    let diff_added = lookup_color(scopes, &["diff.plus.gutter", "diff.plus"], |s| s.fg)
        .or_color(Color::Ansi(AnsiColor::Green));
    let diff_removed = lookup_color(scopes, &["diff.minus.gutter", "diff.minus"], |s| s.fg)
        .or_color(Color::Ansi(AnsiColor::Red));
    let diff_modified = lookup_color(scopes, &["diff.delta.gutter", "diff.delta"], |s| s.fg)
        .or_color(Color::Ansi(AnsiColor::Yellow));

    let ui = UiTheme {
        selection,
        search_match,
        status_bar,
        tab_bar,
        tab_inactive,
        tab_active,
        popup_fg,
        popup_bg,
        popup_border: ThemeStyle {
            fg: popup_border_fg,
            ..ThemeStyle::inherit()
        },
        popup_title: ThemeStyle {
            fg: popup_title_fg,
            effects: Effects::BOLD,
            ..ThemeStyle::inherit()
        },
        popup_selected,
        heading: ThemeStyle {
            fg: heading_fg,
            effects: Effects::BOLD,
            ..ThemeStyle::inherit()
        },
        gutter_bg,
        line_number,
        line_number_selected,
        sidebar_border,
        scrollbar_track,
        scrollbar_thumb,
        diff_added,
        diff_removed,
        diff_modified,
    };

    let headings = [
        lookup_color(scopes, &["markup.heading.1"], |s| s.fg),
        lookup_color(scopes, &["markup.heading.2"], |s| s.fg),
        lookup_color(scopes, &["markup.heading.3"], |s| s.fg),
        lookup_color(scopes, &["markup.heading.4"], |s| s.fg),
        lookup_color(scopes, &["markup.heading.5"], |s| s.fg),
        lookup_color(scopes, &["markup.heading.6"], |s| s.fg),
    ];
    let link_fg = lookup_color(
        scopes,
        &["markup.link.text", "markup.link.url", "markup.link"],
        |s| s.fg,
    );
    let inline_code = lookup_style(scopes, &["markup.raw.inline", "markup.raw"]).map_or(
        ThemeStyle::from_style(Style::new().invert()),
        HelixStyle::to_theme_style,
    );
    let quote_bar = lookup_color(
        scopes,
        &["markup.quote", "ui.virtual.indent-guide", "comment"],
        |s| s.fg,
    )
    .or_color(Color::Ansi(AnsiColor::BrightBlack));
    let rule = lookup_color(
        scopes,
        &["ui.virtual.indent-guide", "ui.window", "comment"],
        |s| s.fg,
    )
    .or(lookup_color(scopes, &["ui.virtual.ruler"], |s| s.bg))
    .or_color(Color::Ansi(AnsiColor::BrightBlack));
    let bullet = lookup_color(
        scopes,
        &[
            "markup.list.unnumbered",
            "markup.list",
            "punctuation.special",
            "info",
        ],
        |s| s.fg,
    )
    .or(accent);
    let number = lookup_color(scopes, &["markup.list.numbered", "markup.list"], |s| s.fg);
    let task_unchecked = lookup_color(
        scopes,
        &["markup.list.unchecked", "markup.list", "info"],
        |s| s.fg,
    )
    .or(accent);
    let task_checked = lookup_exact_color(scopes, "markup.list.checked", |s| s.fg)
        .unwrap_or_else(|| lookup_color(scopes, &["diff.plus", "string"], |s| s.fg))
        .or(success_fg);
    let math_text = lookup_color(scopes, &["markup.raw.inline", "constant", "special"], |s| {
        s.fg
    })
    .or(accent);
    let spell_underline = lookup_color(scopes, &["diagnostic.error", "error"], |s| {
        s.underline_color
    })
    .or(error_fg);

    let markdown = MarkdownTheme {
        headings,
        link: link_fg,
        inline_code,
        quote_bar,
        rule,
        bullet,
        number,
        task_unchecked,
        task_checked,
        math_text,
        spell_underline,
    };

    let syntax = build_syntax_theme(scopes);

    Theme {
        name: Cow::Owned(name.to_owned()),
        surface,
        semantic,
        ui,
        markdown,
        syntax,
        use_background: true,
    }
}

fn build_syntax_theme(scopes: &HashMap<String, HelixStyle>) -> SyntaxTheme {
    let defaults = SyntaxTheme::default_ansi();
    let mut styles = [ThemeStyle::inherit(); SyntaxToken::COUNT];
    let mappings: [(SyntaxToken, &[&str]); SyntaxToken::COUNT] = [
        (SyntaxToken::Comment, &["comment"]),
        (SyntaxToken::String, &["string"]),
        (
            SyntaxToken::ConstantNumeric,
            &["constant.numeric", "constant"],
        ),
        (
            SyntaxToken::ConstantBoolean,
            &["constant.builtin.boolean", "constant.builtin", "constant"],
        ),
        (
            SyntaxToken::ConstantEscape,
            &[
                "constant.character.escape",
                "constant.character",
                "constant",
            ],
        ),
        (SyntaxToken::Constant, &["constant"]),
        (SyntaxToken::KeywordControl, &["keyword.control", "keyword"]),
        (SyntaxToken::KeywordOperator, &["operator", "keyword"]),
        (SyntaxToken::Keyword, &["keyword"]),
        (
            SyntaxToken::StorageType,
            &["keyword.storage.type", "keyword.storage", "keyword"],
        ),
        (
            SyntaxToken::StorageModifier,
            &["keyword.storage.modifier", "keyword.storage", "keyword"],
        ),
        (SyntaxToken::Storage, &["keyword.storage", "keyword"]),
        (SyntaxToken::Function, &["function"]),
        (SyntaxToken::Type, &["type"]),
        (SyntaxToken::Tag, &["tag"]),
        (SyntaxToken::Namespace, &["namespace"]),
        (SyntaxToken::EntityName, &["type", "function"]),
        (SyntaxToken::VariableBuiltin, &["variable.builtin"]),
        (SyntaxToken::Attribute, &["attribute"]),
        (
            SyntaxToken::VariableParameter,
            &["variable.parameter", "variable"],
        ),
        (
            SyntaxToken::VariableMember,
            &["variable.other.member", "variable"],
        ),
        (
            SyntaxToken::PunctuationBracket,
            &["punctuation.bracket", "punctuation"],
        ),
        (
            SyntaxToken::PunctuationDelimiter,
            &["punctuation.delimiter", "punctuation"],
        ),
    ];
    for (token, candidates) in mappings {
        let resolved = if token == SyntaxToken::KeywordOperator {
            lookup_exact_style(scopes, "keyword.operator")
                .or_else(|| lookup_style(scopes, candidates))
        } else {
            lookup_style(scopes, candidates)
        };
        styles[token.index()] = match resolved {
            Some(s) => s.to_theme_style(),
            None => defaults.style(token),
        };
    }
    SyntaxTheme::from_array(styles)
}

fn invalid_data(msg: impl ToString) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

#[cfg(test)]
mod tests {
    use super::build_theme_from_raw;
    use super::merge_raw_themes;
    use super::parse_helix_theme;
    use super::parse_raw_helix_theme;
    use crate::style::Ansi256Color;
    use crate::style::AnsiColor;
    use crate::style::Color;
    use crate::style::Effects;
    use crate::style::RgbColor;
    use crate::theme::SyntaxToken;

    #[test]
    fn parses_helix_palette_scopes_nested_tables_and_modifiers() {
        let toml = r##"
            "ui.background" = { bg = "base" }
            "ui.text" = "text"
            "ui.selection" = { bg = "surface1" }
            "ui.statusline" = { fg = "text", bg = "mantle" }
            "ui.popup" = { fg = "text", bg = "mantle" }
            "ui.window" = "overlay0"
            "ui.text.focus" = { fg = "lavender", modifiers = ["bold"] }

            "markup.heading" = "blue"
            "markup.heading.1" = { fg = "red", modifiers = ["bold"] }
            "markup.raw.inline" = { fg = "green", bg = "surface0" }
            "diagnostic.error" = { underline = { color = "red", style = "curl" } }

            "keyword" = "mauve"
            "comment" = { fg = "overlay0", modifiers = ["italic"] }
            "function" = "blue"

            [markup.heading]
            2 = "peach"

            [palette]
            base = "#1e1e2e"
            mantle = "#181825"
            surface0 = "#313244"
            surface1 = "#45475a"
            overlay0 = "#6c7086"
            text = "#cdd6f4"
            lavender = "#b4befe"
            blue = "#89b4fa"
            red = "#f38ba8"
            green = "#a6e3a1"
            mauve = "#cba6f7"
            peach = "#fab387"
        "##;

        let theme = parse_helix_theme("catppuccin_mocha", toml).unwrap();
        assert_eq!(
            theme.canvas_bg(),
            Some(Color::Rgb(RgbColor(0x1e, 0x1e, 0x2e)))
        );
        assert_eq!(
            theme.base_style().get_fg_color(),
            Some(Color::Rgb(RgbColor(0xcd, 0xd6, 0xf4)))
        );
        assert_eq!(
            theme.markdown.heading_color(1),
            super::ThemeColor::Color(Color::Rgb(RgbColor(0xf3, 0x8b, 0xa8)))
        );
        assert_eq!(
            theme.markdown.heading_color(2),
            super::ThemeColor::Color(Color::Rgb(RgbColor(0xfa, 0xb3, 0x87)))
        );
        assert_eq!(
            theme.markdown.heading_color(3),
            super::ThemeColor::Color(Color::Rgb(RgbColor(0x89, 0xb4, 0xfa)))
        );
        assert_eq!(
            theme.markdown.inline_code.fg,
            super::ThemeColor::Color(Color::Rgb(RgbColor(0xa6, 0xe3, 0xa1)))
        );
        assert_eq!(
            theme.markdown.inline_code.bg,
            super::ThemeColor::Color(Color::Rgb(RgbColor(0x31, 0x32, 0x44)))
        );
        assert!(!theme.markdown.inline_code.effects.contains(Effects::INVERT));
        assert_eq!(
            theme.markdown.spell_underline,
            super::ThemeColor::Color(Color::Rgb(RgbColor(0xf3, 0x8b, 0xa8)))
        );
        assert_eq!(
            theme.syntax.style(SyntaxToken::Keyword).fg,
            super::ThemeColor::Color(Color::Rgb(RgbColor(0xcb, 0xa6, 0xf7)))
        );
        assert_eq!(
            theme.syntax.style(SyntaxToken::Comment).fg,
            super::ThemeColor::Color(Color::Rgb(RgbColor(0x6c, 0x70, 0x86)))
        );
        assert!(
            theme
                .syntax
                .style(SyntaxToken::Comment)
                .effects
                .contains(Effects::ITALIC)
        );
        assert_eq!(
            theme.syntax.style(SyntaxToken::Function).fg,
            super::ThemeColor::Color(Color::Rgb(RgbColor(0x89, 0xb4, 0xfa)))
        );
        assert_eq!(
            theme.ui.selection.bg.explicit(),
            Some(Color::Rgb(RgbColor(0x45, 0x47, 0x5a)))
        );
    }

    #[test]
    fn parses_ansi_names_256_colors_shorthand_hex_and_mixed_nested_tables() {
        let toml = r##"
            "ui.background" = {}
            "comment" = "light-gray"
            "markup.heading" = "#f0a"
            "markup.quote" = 244
            "ui.statusline" = { fg = "red", modifiers = ["bold"] }

            [ui.text]
            fg = "#cccccc"
            modifiers = ["bold"]

            [ui.text.focus]
            fg = "#00ff88"
        "##;
        let theme = parse_helix_theme("mixed", toml).unwrap();
        assert_eq!(theme.canvas_bg(), None);
        assert_eq!(
            theme.base_style().get_fg_color(),
            Some(Color::Rgb(RgbColor(0xcc, 0xcc, 0xcc)))
        );
        assert_eq!(
            theme.syntax.style(SyntaxToken::Comment).fg,
            super::ThemeColor::Color(Color::Ansi(AnsiColor::White))
        );
        assert_eq!(
            theme.ui.popup_title.fg.explicit(),
            Some(Color::Rgb(RgbColor(0x00, 0xff, 0x88)))
        );
        assert_eq!(
            theme.markdown.heading_color(1),
            super::ThemeColor::Color(Color::Rgb(RgbColor(0xff, 0x00, 0xaa)))
        );
        assert_eq!(
            theme.markdown.quote_bar,
            super::ThemeColor::Color(Color::Ansi256(Ansi256Color(244)))
        );
        // Foreground-only `ui.statusline` is preserved as authored, and an
        // absent `ui.statusline.inactive` does not reuse `ui.statusline` for
        // inactive tabs.
        assert_eq!(
            theme.status_bar_style().get_fg_color(),
            Some(Color::Ansi(AnsiColor::Red))
        );
        assert!(
            theme
                .status_bar_style()
                .get_effects()
                .contains(Effects::BOLD)
        );
        assert!(
            !theme
                .status_bar_style()
                .get_effects()
                .contains(Effects::INVERT)
        );
        assert_ne!(
            theme.tab_bar_style(),
            theme.ui.tab_active.layer_over(theme.tab_bar_style())
        );
    }

    #[test]
    fn explicit_default_colors_stop_fallback_and_clear_inherited_styles() {
        let toml = r##"
            inherits = "default"
            "ui.background" = { fg = "#cdd6f4", bg = "#101020" }
            "ui.statusline" = { bg = "default" }
            "ui.popup" = { bg = "default" }
            "ui.bufferline" = { bg = "default" }
            "ui.menu" = { fg = "#cccccc", bg = "#202030" }
            "ui.selection" = { bg = "#404060" }
            "markup.heading" = "red"
            "markup.heading.1" = "default"
            "markup.quote" = "default"
            "markup.list" = "default"
            "markup.raw.inline" = "default"
            "keyword" = "#ff00ff"
            "keyword.control" = "default"
            "operator" = "#00ffcc"
        "##;
        let theme = parse_helix_theme("default_override", toml).unwrap();
        assert_eq!(
            theme.canvas_bg(),
            Some(Color::Rgb(RgbColor(0x10, 0x10, 0x20)))
        );
        assert_eq!(theme.status_bar_style().get_bg_color(), None);
        assert_eq!(
            theme.status_bar_style().get_fg_color(),
            Some(Color::Rgb(RgbColor(0xcd, 0xd6, 0xf4)))
        );
        assert_eq!(theme.popup_bg(), None);
        assert_eq!(theme.tab_bar_style().get_bg_color(), None);
        assert_eq!(theme.markdown.heading_color(1), super::ThemeColor::Default);
        assert_eq!(
            theme.markdown.heading_color(2),
            super::ThemeColor::Color(Color::Ansi(AnsiColor::Red))
        );
        assert_eq!(theme.markdown.quote_bar, super::ThemeColor::Default);
        assert_eq!(theme.markdown.bullet, super::ThemeColor::Default);
        assert_eq!(theme.markdown.number, super::ThemeColor::Default);
        assert_eq!(theme.markdown.task_unchecked, super::ThemeColor::Default);
        assert_eq!(theme.markdown.inline_code.fg, super::ThemeColor::Default);
        assert_eq!(theme.markdown.inline_code.bg, super::ThemeColor::Inherit);
        assert_eq!(theme.markdown.inline_code.effects, Effects::new());
        assert_eq!(
            theme.syntax.style(SyntaxToken::KeywordControl).fg,
            super::ThemeColor::Default
        );
        assert_eq!(
            theme.syntax.style(SyntaxToken::Keyword).fg,
            super::ThemeColor::Color(Color::Rgb(RgbColor(0xff, 0x00, 0xff)))
        );
        // `operator` takes precedence over generic `keyword` when
        // `keyword.operator` is unset.
        assert_eq!(
            theme.syntax.style(SyntaxToken::KeywordOperator).fg,
            super::ThemeColor::Color(Color::Rgb(RgbColor(0x00, 0xff, 0xcc)))
        );
        // Built-in default syntax tokens remain available under `inherits =
        // "default"`.
        assert_eq!(
            theme.syntax.style(SyntaxToken::String).fg,
            super::ThemeColor::Color(Color::Ansi(AnsiColor::Green))
        );
        // Without `ui.menu.selected`, popup selection uses `ui.selection`.
        assert_eq!(
            theme.ui.popup_selected.bg.explicit(),
            Some(Color::Rgb(RgbColor(0x40, 0x40, 0x60)))
        );
    }

    #[test]
    fn ansi_palette_entries_and_merge_recoloring_work() {
        let ansi = parse_helix_theme(
            "ansi_palette",
            r#"
            "keyword" = "red"
            "string" = "accent"
            [palette]
            red = "red"
            accent = "green"
            "#,
        )
        .unwrap();
        assert_eq!(
            ansi.syntax.style(SyntaxToken::Keyword).fg,
            super::ThemeColor::Color(Color::Ansi(AnsiColor::Red))
        );
        assert_eq!(
            ansi.syntax.style(SyntaxToken::String).fg,
            super::ThemeColor::Color(Color::Ansi(AnsiColor::Green))
        );

        let parent = parse_raw_helix_theme(
            r##"
            "ui.background" = { bg = "base" }
            "keyword" = "accent"
            [palette]
            base = "#101010"
            accent = "#ff0000"
            "##,
        )
        .unwrap();
        let child = parse_raw_helix_theme(
            r##"
            inherits = "parent"
            "ui.background" = {}
            [palette]
            accent = "#00ff00"
            "##,
        )
        .unwrap();
        let merged = merge_raw_themes(parent, child);
        let theme = build_theme_from_raw("child", &merged).unwrap();
        assert_eq!(theme.canvas_bg(), None);
        assert_eq!(
            theme.syntax.style(SyntaxToken::Keyword).fg,
            super::ThemeColor::Color(Color::Rgb(RgbColor(0x00, 0xff, 0x00)))
        );
    }

    #[test]
    fn empty_table_overrides_clear_parent_styles_and_partial_themes_keep_default_syntax() {
        let cleared = parse_helix_theme(
            "cleared",
            r#"
            "markup.raw" = "red"
            "markup.raw.inline" = {}
            "markup.heading" = "blue"
            "markup.heading.1" = {}
            "keyword" = "magenta"
            "keyword.control" = {}
            "#,
        )
        .unwrap();
        assert_eq!(cleared.markdown.inline_code, super::ThemeStyle::inherit());
        assert_eq!(
            cleared.markdown.heading_color(1),
            super::ThemeColor::Inherit
        );
        assert_eq!(
            cleared.markdown.heading_color(2),
            super::ThemeColor::Color(Color::Ansi(AnsiColor::Blue))
        );
        assert_eq!(
            cleared.syntax.style(SyntaxToken::KeywordControl),
            super::ThemeStyle::inherit()
        );
        assert_eq!(
            cleared.syntax.style(SyntaxToken::Keyword).fg,
            super::ThemeColor::Color(Color::Ansi(AnsiColor::Magenta))
        );

        // A standalone UI-only theme retains built-in ANSI syntax colors for
        // unspecified syntax scopes.
        let ui_only =
            parse_helix_theme("ui_only", r##""ui.background" = { bg = "#101020" }"##).unwrap();
        assert_eq!(
            ui_only.syntax.style(SyntaxToken::Keyword).fg,
            super::ThemeColor::Color(Color::Ansi(AnsiColor::Magenta))
        );
        assert_eq!(
            ui_only.syntax.style(SyntaxToken::String).fg,
            super::ThemeColor::Color(Color::Ansi(AnsiColor::Green))
        );
        assert_eq!(ui_only.markdown.number, super::ThemeColor::Inherit);

        let numbered = parse_helix_theme(
            "numbered",
            r##"
            "markup.list" = "#88c0d0"
            "markup.list.numbered" = "#ebcb8b"
            "##,
        )
        .unwrap();
        assert_eq!(
            numbered.markdown.bullet,
            super::ThemeColor::Color(Color::Rgb(RgbColor(0x88, 0xc0, 0xd0)))
        );
        assert_eq!(
            numbered.markdown.number,
            super::ThemeColor::Color(Color::Rgb(RgbColor(0xeb, 0xcb, 0x8b)))
        );

        let shared = parse_helix_theme("shared_list", r##""markup.list" = "#88c0d0""##).unwrap();
        assert_eq!(
            shared.markdown.number,
            super::ThemeColor::Color(Color::Rgb(RgbColor(0x88, 0xc0, 0xd0)))
        );
    }

    #[test]
    fn rejects_invalid_colors_palette_aliases_and_unknown_modifiers() {
        assert!(parse_helix_theme("bad", r#""keyword" = "missing_color""#).is_err());
        assert!(parse_helix_theme("bad", r##""keyword" = "#12345""##).is_err());
        assert!(parse_helix_theme("bad", r#""keyword" = { modifiers = ["sparkles"] }"#).is_err());
        assert!(
            parse_helix_theme("alias", "[palette]\nbase = \"#112233\"\nalias = \"base\"\n")
                .is_err()
        );
    }
}
