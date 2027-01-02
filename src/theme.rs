//! Color themes for Markdown rendering, syntax highlighting, and UI chrome.
//!
//! # Design Policy
//!
//! - **Trust Helix themes as authored**: Explicitly configured Helix scopes are
//!   rendered as written, matching Helix itself. Missing scopes fall back to
//!   `md-edit`'s built-in ANSI defaults, and `md-edit` does not rewrite colors
//!   with contrast or collision-avoidance heuristics across selections, search
//!   matches, inline code, or popups.
//! - **Scope fidelity**: UI chrome (`ui.selection`, `ui.cursor.match`,
//!   `ui.statusline`, `ui.bufferline`, `ui.bufferline.background`,
//!   `ui.bufferline.active`, `ui.menu.selected`), inline code
//!   (`markup.raw.inline` / `markup.raw`), and fenced-code/frontmatter syntax
//!   tokens preserve full [`ThemeStyle`] attributes (`fg`, `bg`,
//!   `underline_color`, and `effects`, including explicit `"default"` resets).
//!   Structural Markdown elements (headings, links, quote bars, rules,
//!   list/task markers, callouts, and math text) intentionally apply foreground
//!   colors only (preserving explicit `"default"` resets) so `md-edit`'s
//!   structural typography (bold headings, underlined links, bold callout tags)
//!   stays consistent.
//! - **Helix theme directory lookup**: Theme names resolve to `<name>.toml` in
//!   `<config_dir>/md-edit/themes` first, then `<config_dir>/helix/themes`,
//!   with `"default"` selecting the built-in 16-color ANSI theme.
//! - **Math ink**: Rendered LaTeX equations use the theme's `ui.text` RGB
//!   foreground when available, and otherwise fall back to the startup terminal
//!   dark/light default.

use std::borrow::Cow;

use crate::style::AnsiColor;
use crate::style::Color;
use crate::style::Effects;
use crate::style::MATCH_STYLE;
use crate::style::SELECTION_STYLE;
use crate::style::Style;
use crate::terminal::TerminalTheme;

mod helix;
mod load;

#[cfg(test)]
pub(crate) use helix::parse_helix_theme;
pub use load::DEFAULT_THEME_NAME;
pub use load::load_theme;

/// Default math equation ink color on dark terminals (matches 0.90 linear
/// gray).
pub const DEFAULT_DARK_MATH_INK: [u8; 3] = [230, 230, 230];

/// Default math equation ink color on light terminals (matches 0.10 linear
/// gray).
pub const DEFAULT_LIGHT_MATH_INK: [u8; 3] = [26, 26, 26];

/// Runtime theme selection settings loaded from `config.toml` and CLI flags.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThemeConfig {
    pub theme: Option<String>,
    pub theme_dark: Option<String>,
    pub theme_light: Option<String>,
    pub theme_background: bool,
}

impl Default for ThemeConfig {
    fn default() -> Self {
        Self {
            theme: None,
            theme_dark: None,
            theme_light: None,
            theme_background: true,
        }
    }
}

impl ThemeConfig {
    /// Selects the configured theme name for `terminal`, returning `None` when
    /// the built-in default ANSI theme should be used.
    pub fn resolve_name(
        &self,
        terminal: TerminalTheme,
    ) -> Option<&str> {
        let candidate = match terminal {
            TerminalTheme::Dark => self.theme_dark.as_deref().or(self.theme.as_deref()),
            TerminalTheme::Light => self.theme_light.as_deref().or(self.theme.as_deref()),
        };
        candidate.filter(|name| !name.eq_ignore_ascii_case(DEFAULT_THEME_NAME))
    }

    /// Returns true when dark and light terminals resolve to different theme
    /// selections, so startup should detect the terminal's theme even in plain
    /// mode.
    pub fn needs_terminal_theme_probe(&self) -> bool {
        self.resolve_name(TerminalTheme::Dark) != self.resolve_name(TerminalTheme::Light)
    }
}

/// Theme-independent syntax token class produced by `syntect` scope matching.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum SyntaxToken {
    Comment = 0,
    String = 1,
    ConstantNumeric = 2,
    ConstantBoolean = 3,
    ConstantEscape = 4,
    Constant = 5,
    KeywordControl = 6,
    KeywordOperator = 7,
    Keyword = 8,
    StorageType = 9,
    StorageModifier = 10,
    Storage = 11,
    Function = 12,
    Type = 13,
    Tag = 14,
    Namespace = 15,
    EntityName = 16,
    VariableBuiltin = 17,
    Attribute = 18,
    VariableParameter = 19,
    VariableMember = 20,
    PunctuationBracket = 21,
    PunctuationDelimiter = 22,
}

impl SyntaxToken {
    pub const COUNT: usize = 23;

    pub const fn index(self) -> usize {
        self as usize
    }
}

/// Foreground, background, underline, and modifier table for fenced code blocks
/// and frontmatter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyntaxTheme {
    styles: [ThemeStyle; SyntaxToken::COUNT],
}

impl SyntaxTheme {
    pub const fn default_ansi() -> Self {
        let mut styles = [ThemeStyle::inherit(); SyntaxToken::COUNT];
        styles[SyntaxToken::Comment.index()] = ThemeStyle::fg(Color::Ansi(AnsiColor::BrightBlack));
        styles[SyntaxToken::String.index()] = ThemeStyle::fg(Color::Ansi(AnsiColor::Green));
        styles[SyntaxToken::ConstantNumeric.index()] =
            ThemeStyle::fg(Color::Ansi(AnsiColor::Yellow));
        styles[SyntaxToken::ConstantBoolean.index()] =
            ThemeStyle::fg(Color::Ansi(AnsiColor::Yellow));
        styles[SyntaxToken::ConstantEscape.index()] =
            ThemeStyle::fg(Color::Ansi(AnsiColor::Yellow));
        styles[SyntaxToken::Constant.index()] = ThemeStyle::fg(Color::Ansi(AnsiColor::Yellow));
        styles[SyntaxToken::KeywordControl.index()] =
            ThemeStyle::fg(Color::Ansi(AnsiColor::Magenta));
        styles[SyntaxToken::KeywordOperator.index()] =
            ThemeStyle::fg(Color::Ansi(AnsiColor::Magenta));
        styles[SyntaxToken::Keyword.index()] = ThemeStyle::fg(Color::Ansi(AnsiColor::Magenta));
        styles[SyntaxToken::StorageType.index()] = ThemeStyle::fg(Color::Ansi(AnsiColor::Magenta));
        styles[SyntaxToken::StorageModifier.index()] =
            ThemeStyle::fg(Color::Ansi(AnsiColor::Magenta));
        styles[SyntaxToken::Storage.index()] = ThemeStyle::fg(Color::Ansi(AnsiColor::Magenta));
        styles[SyntaxToken::Function.index()] = ThemeStyle::fg(Color::Ansi(AnsiColor::Cyan));
        styles[SyntaxToken::Type.index()] = ThemeStyle::fg(Color::Ansi(AnsiColor::Cyan));
        styles[SyntaxToken::Tag.index()] = ThemeStyle::fg(Color::Ansi(AnsiColor::Cyan));
        styles[SyntaxToken::Namespace.index()] = ThemeStyle::fg(Color::Ansi(AnsiColor::Cyan));
        styles[SyntaxToken::EntityName.index()] = ThemeStyle::fg(Color::Ansi(AnsiColor::Cyan));
        styles[SyntaxToken::VariableBuiltin.index()] = ThemeStyle::fg(Color::Ansi(AnsiColor::Red));
        Self { styles }
    }

    pub const fn from_array(styles: [ThemeStyle; SyntaxToken::COUNT]) -> Self {
        Self { styles }
    }

    pub const fn style(
        &self,
        token: SyntaxToken,
    ) -> ThemeStyle {
        self.styles[token.index()]
    }
}

/// Base editor canvas colors (accessed through [`Theme`] methods so
/// `theme_background` is always honored).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SurfaceTheme {
    pub(crate) fg: Option<Color>,
    pub(crate) bg: Option<Color>,
}

/// Shared semantic colors reused across UI chrome and Markdown elements.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SemanticColors {
    pub accent: ThemeColor,
    pub info: ThemeColor,
    pub success: ThemeColor,
    pub warning: ThemeColor,
    pub error: ThemeColor,
    pub important: ThemeColor,
    pub dim: ThemeStyle,
}

impl SemanticColors {
    pub const fn default_ansi() -> Self {
        Self {
            accent: ThemeColor::Color(Color::Ansi(AnsiColor::Cyan)),
            info: ThemeColor::Color(Color::Ansi(AnsiColor::Blue)),
            success: ThemeColor::Color(Color::Ansi(AnsiColor::Green)),
            warning: ThemeColor::Color(Color::Ansi(AnsiColor::Yellow)),
            error: ThemeColor::Color(Color::Ansi(AnsiColor::Red)),
            important: ThemeColor::Color(Color::Ansi(AnsiColor::Magenta)),
            dim: ThemeStyle::from_style(Style::new().dimmed()),
        }
    }
}

/// Builds a foreground-only [`ThemeStyle`] from `color`.
pub const fn fg_style(color: ThemeColor) -> ThemeStyle {
    ThemeStyle {
        fg: color,
        ..ThemeStyle::inherit()
    }
}

/// Styles for Markdown document elements.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MarkdownTheme {
    pub headings: [ThemeColor; 6],
    pub link: ThemeColor,
    pub inline_code: ThemeStyle,
    pub quote_bar: ThemeColor,
    pub rule: ThemeColor,
    pub bullet: ThemeColor,
    pub number: ThemeColor,
    pub task_unchecked: ThemeColor,
    pub task_checked: ThemeColor,
    pub math_text: ThemeColor,
    pub spell_underline: ThemeColor,
}

impl MarkdownTheme {
    pub const fn default_ansi() -> Self {
        Self {
            headings: [ThemeColor::Inherit; 6],
            link: ThemeColor::Inherit,
            inline_code: ThemeStyle::from_style(Style::new().invert()),
            quote_bar: ThemeColor::Color(Color::Ansi(AnsiColor::BrightBlack)),
            rule: ThemeColor::Color(Color::Ansi(AnsiColor::BrightBlack)),
            bullet: ThemeColor::Color(Color::Ansi(AnsiColor::Cyan)),
            number: ThemeColor::Inherit,
            task_unchecked: ThemeColor::Color(Color::Ansi(AnsiColor::Cyan)),
            task_checked: ThemeColor::Color(Color::Ansi(AnsiColor::Green)),
            math_text: ThemeColor::Color(Color::Ansi(AnsiColor::Cyan)),
            spell_underline: ThemeColor::Color(Color::Ansi(AnsiColor::Red)),
        }
    }

    pub const fn heading_color(
        &self,
        level: usize,
    ) -> ThemeColor {
        match level {
            1..=6 => self.headings[level - 1],
            _ => ThemeColor::Inherit,
        }
    }
}

/// Theme color slot distinguishing omitted inheritance from an explicit
/// terminal `"default"` reset.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ThemeColor {
    #[default]
    Inherit,
    Default,
    Color(Color),
}

impl ThemeColor {
    pub const fn resolve(
        self,
        base: Option<Color>,
    ) -> Option<Color> {
        match self {
            Self::Inherit => base,
            Self::Default => None,
            Self::Color(c) => Some(c),
        }
    }

    pub const fn explicit(self) -> Option<Color> {
        match self {
            Self::Color(c) => Some(c),
            Self::Inherit | Self::Default => None,
        }
    }

    pub const fn or(
        self,
        fallback: Self,
    ) -> Self {
        match self {
            Self::Inherit => fallback,
            Self::Default | Self::Color(_) => self,
        }
    }

    pub const fn or_color(
        self,
        fallback: Color,
    ) -> Self {
        self.or(Self::Color(fallback))
    }
}

/// All underline style effect bits supported by `anstyle`.
pub(crate) const UNDERLINE_EFFECTS: Effects = Effects::UNDERLINE
    .insert(Effects::DOUBLE_UNDERLINE)
    .insert(Effects::CURLY_UNDERLINE)
    .insert(Effects::DOTTED_UNDERLINE)
    .insert(Effects::DASHED_UNDERLINE);

/// Returns true when `effects` specifies any underline style variant.
pub(crate) const fn has_underline_effect(effects: Effects) -> bool {
    effects.contains(Effects::UNDERLINE)
        || effects.contains(Effects::DOUBLE_UNDERLINE)
        || effects.contains(Effects::CURLY_UNDERLINE)
        || effects.contains(Effects::DOTTED_UNDERLINE)
        || effects.contains(Effects::DASHED_UNDERLINE)
}

/// Style carrying [`ThemeColor`] slots so layering over a canvas, tab bar, or
/// popup base preserves explicit `"default"` resets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ThemeStyle {
    pub fg: ThemeColor,
    pub bg: ThemeColor,
    pub underline_color: ThemeColor,
    pub effects: Effects,
}

impl ThemeStyle {
    pub const fn inherit() -> Self {
        Self {
            fg: ThemeColor::Inherit,
            bg: ThemeColor::Inherit,
            underline_color: ThemeColor::Inherit,
            effects: Effects::new(),
        }
    }

    pub const fn fg(color: Color) -> Self {
        Self {
            fg: ThemeColor::Color(color),
            ..Self::inherit()
        }
    }

    pub const fn from_style(style: Style) -> Self {
        let fg = match style.get_fg_color() {
            Some(c) => ThemeColor::Color(c),
            None => ThemeColor::Inherit,
        };
        let bg = match style.get_bg_color() {
            Some(c) => ThemeColor::Color(c),
            None => ThemeColor::Inherit,
        };
        let underline_color = match style.get_underline_color() {
            Some(c) => ThemeColor::Color(c),
            None => ThemeColor::Inherit,
        };
        Self {
            fg,
            bg,
            underline_color,
            effects: style.get_effects(),
        }
    }

    pub const fn layer_over(
        self,
        base: Style,
    ) -> Style {
        Style::new()
            .fg_color(self.fg.resolve(base.get_fg_color()))
            .bg_color(self.bg.resolve(base.get_bg_color()))
            .underline_color(self.underline_color.resolve(base.get_underline_color()))
            .effects(self.effects)
    }
}

/// Styles for editor bars, overlays, and highlights.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UiTheme {
    pub selection: ThemeStyle,
    pub search_match: ThemeStyle,
    pub status_bar: ThemeStyle,
    pub(crate) tab_bar: ThemeStyle,
    pub(crate) tab_inactive: ThemeStyle,
    pub tab_active: ThemeStyle,
    pub(crate) popup_fg: Option<Color>,
    pub(crate) popup_bg: Option<Color>,
    pub popup_border: ThemeStyle,
    pub popup_title: ThemeStyle,
    pub popup_selected: ThemeStyle,
    pub heading: ThemeStyle,
    pub(crate) gutter_bg: Option<Color>,
    pub line_number: ThemeStyle,
    pub line_number_selected: ThemeStyle,
    pub sidebar_border: ThemeStyle,
    pub scrollbar_track: ThemeStyle,
    pub scrollbar_thumb: ThemeStyle,
    pub diff_added: ThemeColor,
    pub diff_removed: ThemeColor,
    pub diff_modified: ThemeColor,
}

impl UiTheme {
    pub const fn default_ansi() -> Self {
        let cyan_bold = ThemeStyle::from_style(
            Style::new()
                .fg_color(Some(Color::Ansi(AnsiColor::Cyan)))
                .bold(),
        );
        let dim = ThemeStyle::from_style(Style::new().dimmed());
        Self {
            selection: ThemeStyle::from_style(SELECTION_STYLE),
            search_match: ThemeStyle::from_style(MATCH_STYLE),
            status_bar: ThemeStyle::from_style(Style::new().invert()),
            tab_bar: ThemeStyle::inherit(),
            tab_inactive: ThemeStyle::inherit(),
            tab_active: ThemeStyle::from_style(Style::new().bold().invert()),
            popup_fg: None,
            popup_bg: None,
            popup_border: ThemeStyle::fg(Color::Ansi(AnsiColor::Cyan)),
            popup_title: cyan_bold,
            popup_selected: ThemeStyle::from_style(Style::new().invert()),
            heading: cyan_bold,
            gutter_bg: None,
            line_number: dim,
            line_number_selected: ThemeStyle::from_style(Style::new().bold()),
            sidebar_border: dim,
            scrollbar_track: dim,
            scrollbar_thumb: ThemeStyle::inherit(),
            diff_added: ThemeColor::Color(Color::Ansi(AnsiColor::Green)),
            diff_removed: ThemeColor::Color(Color::Ansi(AnsiColor::Red)),
            diff_modified: ThemeColor::Color(Color::Ansi(AnsiColor::Yellow)),
        }
    }

    pub const fn selection_marker_fg(&self) -> Color {
        match self.selection.bg.explicit() {
            Some(c) => c,
            None => match self.selection.fg.explicit() {
                Some(c) => c,
                None => Color::Ansi(AnsiColor::Blue),
            },
        }
    }

    pub const fn match_marker_fg(&self) -> Color {
        match self.search_match.bg.explicit() {
            Some(c) => c,
            None => match self.search_match.fg.explicit() {
                Some(c) => c,
                None => Color::Ansi(AnsiColor::Yellow),
            },
        }
    }
}

/// Static built-in default ANSI theme for zero-allocation fallback references.
pub static DEFAULT_THEME: Theme = Theme::default_ansi();

/// Complete resolved theme applied across document rendering and UI chrome.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Theme {
    pub name: Cow<'static, str>,
    pub(crate) surface: SurfaceTheme,
    pub semantic: SemanticColors,
    pub ui: UiTheme,
    pub markdown: MarkdownTheme,
    pub syntax: SyntaxTheme,
    use_background: bool,
}

impl Default for Theme {
    fn default() -> Self {
        Self::default_ansi()
    }
}

impl Theme {
    /// Built-in 16-color ANSI theme matching the editor's historical defaults.
    pub const fn default_ansi() -> Self {
        Self {
            name: Cow::Borrowed(DEFAULT_THEME_NAME),
            surface: SurfaceTheme { fg: None, bg: None },
            semantic: SemanticColors::default_ansi(),
            ui: UiTheme::default_ansi(),
            markdown: MarkdownTheme::default_ansi(),
            syntax: SyntaxTheme::default_ansi(),
            use_background: true,
        }
    }

    pub fn with_background(
        mut self,
        enabled: bool,
    ) -> Self {
        self.use_background = enabled;
        self
    }

    pub fn set_background(
        &mut self,
        enabled: bool,
    ) {
        self.use_background = enabled;
    }

    pub const fn use_background(&self) -> bool {
        self.use_background
    }

    /// Effective canvas background color after applying `theme_background`.
    pub const fn canvas_bg(&self) -> Option<Color> {
        if self.use_background {
            self.surface.bg
        } else {
            None
        }
    }

    /// Effective base style for normal document and help cells.
    pub const fn base_style(&self) -> Style {
        Style::new()
            .fg_color(self.surface.fg)
            .bg_color(self.canvas_bg())
    }

    /// Layers `style` over the editor canvas base style.
    pub const fn on_canvas(
        &self,
        style: ThemeStyle,
    ) -> Style {
        style.layer_over(self.base_style())
    }

    /// Effective background color for the sidebar gutter after applying
    /// `theme_background`. Falls back to the canvas background when the theme
    /// does not author `ui.gutter`.
    pub const fn gutter_bg(&self) -> Option<Color> {
        if self.use_background {
            match self.ui.gutter_bg {
                Some(bg) => Some(bg),
                None => self.surface.bg,
            }
        } else {
            None
        }
    }

    /// Effective base style for sidebar gutter cells.
    pub const fn gutter_base_style(&self) -> Style {
        Style::new()
            .fg_color(self.surface.fg)
            .bg_color(self.gutter_bg())
    }

    /// Layers `style` over the sidebar gutter base style.
    pub const fn on_gutter(
        &self,
        style: ThemeStyle,
    ) -> Style {
        let resolved = style.layer_over(self.gutter_base_style());
        if self.use_background {
            resolved
        } else {
            resolved.bg_color(None)
        }
    }

    /// Effective style for the shaded scrollbar track cells.
    pub const fn scrollbar_track_style(&self) -> Style {
        let resolved = self.on_canvas(self.ui.scrollbar_track);
        if self.use_background {
            resolved
        } else {
            resolved.bg_color(None)
        }
    }

    /// Effective style for the solid scrollbar thumb cells.
    pub const fn scrollbar_thumb_style(&self) -> Style {
        let resolved = self.on_canvas(self.ui.scrollbar_thumb);
        if self.use_background {
            resolved
        } else {
            resolved.bg_color(None)
        }
    }

    /// Effective background color for floating popups (command palette and
    /// spellcheck menu) after applying `theme_background`.
    pub const fn popup_bg(&self) -> Option<Color> {
        if self.use_background {
            self.ui.popup_bg
        } else {
            None
        }
    }

    /// Effective base style for floating popup cells.
    pub const fn popup_base_style(&self) -> Style {
        Style::new()
            .fg_color(self.ui.popup_fg)
            .bg_color(self.popup_bg())
    }

    /// Layers `style` over the floating popup base style.
    pub const fn on_popup(
        &self,
        style: ThemeStyle,
    ) -> Style {
        style.layer_over(self.popup_base_style())
    }

    /// Effective style for status and prompt bars.
    pub const fn status_bar_style(&self) -> Style {
        self.on_canvas(self.ui.status_bar)
    }

    /// Effective style for the tab bar strip background and scroll arrows.
    pub const fn tab_bar_style(&self) -> Style {
        let style = self.on_canvas(self.ui.tab_bar);
        if self.use_background {
            style
        } else {
            style.bg_color(None)
        }
    }

    /// Effective style for inactive tab labels.
    pub const fn tab_inactive_style(&self) -> Style {
        let style = self.ui.tab_inactive.layer_over(self.tab_bar_style());
        if self.use_background {
            style
        } else {
            style.bg_color(None)
        }
    }

    /// Resolves the RGB ink color for rendered LaTeX math equations.
    ///
    /// Uses `ui.text` directly when it is an RGB color; otherwise falls back to
    /// the startup terminal dark/light default.
    pub const fn math_ink(
        &self,
        terminal: TerminalTheme,
    ) -> [u8; 3] {
        match self.surface.fg {
            Some(Color::Rgb(rgb)) => [rgb.r(), rgb.g(), rgb.b()],
            _ => default_math_ink(terminal),
        }
    }
}

/// Default RGB math ink color for a terminal dark/light theme.
pub const fn default_math_ink(terminal: TerminalTheme) -> [u8; 3] {
    match terminal {
        TerminalTheme::Dark => DEFAULT_DARK_MATH_INK,
        TerminalTheme::Light => DEFAULT_LIGHT_MATH_INK,
    }
}

#[cfg(test)]
mod tests {
    use super::DEFAULT_DARK_MATH_INK;
    use super::DEFAULT_LIGHT_MATH_INK;
    use super::Theme;
    use super::ThemeConfig;
    use crate::style::Ansi256Color;
    use crate::style::Color;
    use crate::style::RgbColor;
    use crate::terminal::TerminalTheme;

    #[test]
    fn theme_config_resolves_dark_light_and_fallback_names() {
        let none = ThemeConfig::default();
        assert_eq!(none.resolve_name(TerminalTheme::Dark), None);
        assert_eq!(none.resolve_name(TerminalTheme::Light), None);
        assert!(!none.needs_terminal_theme_probe());

        let single = ThemeConfig {
            theme: Some("catppuccin_mocha".into()),
            ..ThemeConfig::default()
        };
        assert_eq!(
            single.resolve_name(TerminalTheme::Dark),
            Some("catppuccin_mocha")
        );
        assert_eq!(
            single.resolve_name(TerminalTheme::Light),
            Some("catppuccin_mocha")
        );
        assert!(!single.needs_terminal_theme_probe());

        let paired = ThemeConfig {
            theme: Some("fallback".into()),
            theme_dark: Some("catppuccin_mocha".into()),
            theme_light: Some("catppuccin_latte".into()),
            theme_background: true,
        };
        assert_eq!(
            paired.resolve_name(TerminalTheme::Dark),
            Some("catppuccin_mocha")
        );
        assert_eq!(
            paired.resolve_name(TerminalTheme::Light),
            Some("catppuccin_latte")
        );
        assert!(paired.needs_terminal_theme_probe());

        let explicit_default = ThemeConfig {
            theme: Some("catppuccin_mocha".into()),
            theme_dark: None,
            theme_light: Some("default".into()),
            theme_background: true,
        };
        assert_eq!(
            explicit_default.resolve_name(TerminalTheme::Dark),
            Some("catppuccin_mocha")
        );
        assert_eq!(explicit_default.resolve_name(TerminalTheme::Light), None);
        assert!(explicit_default.needs_terminal_theme_probe());
    }

    #[test]
    fn theme_background_toggle_controls_canvas_and_popup_bg_without_losing_values() {
        let mut theme = Theme::default_ansi();
        let bg = Color::Rgb(RgbColor(0x1e, 0x1e, 0x2e));
        let fg = Color::Rgb(RgbColor(0xcd, 0xd6, 0xf4));
        let popup_bg = Color::Rgb(RgbColor(0x18, 0x18, 0x25));
        theme.surface.bg = Some(bg);
        theme.surface.fg = Some(fg);
        theme.ui.popup_bg = Some(popup_bg);

        assert_eq!(theme.canvas_bg(), Some(bg));
        assert_eq!(theme.popup_bg(), Some(popup_bg));
        assert_eq!(theme.math_ink(TerminalTheme::Light), [0xcd, 0xd6, 0xf4]);

        theme.set_background(false);
        assert_eq!(theme.canvas_bg(), None);
        assert_eq!(theme.popup_bg(), None);
        assert_eq!(theme.base_style().get_fg_color(), Some(fg));
        assert_eq!(theme.base_style().get_bg_color(), None);

        theme.set_background(true);
        assert_eq!(theme.canvas_bg(), Some(bg));
        assert_eq!(theme.popup_bg(), Some(popup_bg));

        let default = Theme::default_ansi();
        assert_eq!(default.math_ink(TerminalTheme::Dark), DEFAULT_DARK_MATH_INK);
        assert_eq!(
            default.math_ink(TerminalTheme::Light),
            DEFAULT_LIGHT_MATH_INK
        );

        let mut ansi256 = Theme::default_ansi();
        ansi256.surface.fg = Some(Color::Ansi256(Ansi256Color(231)));
        assert_eq!(ansi256.math_ink(TerminalTheme::Dark), DEFAULT_DARK_MATH_INK);
        assert_eq!(
            ansi256.math_ink(TerminalTheme::Light),
            DEFAULT_LIGHT_MATH_INK
        );
    }
}
