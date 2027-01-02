use std::fs;
use std::io;
use std::num::NonZeroU16;
use std::path::Path;
use std::path::PathBuf;

use serde::Deserialize;

use crate::layout::ProseMode;
use crate::theme::ThemeConfig;

/// Application subdirectory name inside the platform configuration directory.
pub const APP_DIR_NAME: &str = "md-edit";

/// Configuration filename inside the application configuration directory.
pub const CONFIG_FILE_NAME: &str = "config.toml";

/// Default prose line wrap width in terminal columns when centered mode is on.
pub const DEFAULT_LINE_WRAP: NonZeroU16 = NonZeroU16::new(80).expect("80 is non-zero");

/// Default Markdown formatting wrap width in characters.
pub const DEFAULT_FORMAT_WIDTH: NonZeroU16 = NonZeroU16::new(100).expect("100 is non-zero");

/// Editor startup configuration loaded from `config.toml` and merged with CLI
/// flags.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub centered: bool,
    pub line_wrap: NonZeroU16,
    pub spellcheck: bool,
    pub lang: Option<String>,
    pub kitty: Option<bool>,
    pub format_on_save: bool,
    pub format_width: NonZeroU16,
    pub theme: Option<String>,
    pub theme_dark: Option<String>,
    pub theme_light: Option<String>,
    pub theme_background: bool,
    pub sidebar: bool,
    pub sidebar_line_numbers: bool,
    pub sidebar_diff: bool,
    pub scrollbar: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            centered: false,
            line_wrap: DEFAULT_LINE_WRAP,
            spellcheck: true,
            lang: None,
            kitty: None,
            format_on_save: false,
            format_width: DEFAULT_FORMAT_WIDTH,
            theme: None,
            theme_dark: None,
            theme_light: None,
            theme_background: true,
            sidebar: true,
            sidebar_line_numbers: true,
            sidebar_diff: true,
            scrollbar: true,
        }
    }
}

/// Runtime sidebar gutter settings stored by the editor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SidebarConfig {
    pub enabled: bool,
    pub line_numbers: bool,
    pub diff: bool,
}

impl Default for SidebarConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            line_numbers: true,
            diff: true,
        }
    }
}

impl SidebarConfig {
    #[cfg(test)]
    pub const fn disabled() -> Self {
        Self {
            enabled: false,
            line_numbers: true,
            diff: true,
        }
    }

    pub fn toggle(&mut self) -> bool {
        self.enabled = !self.enabled;
        self.enabled
    }

    pub fn toggle_line_numbers(&mut self) -> bool {
        self.line_numbers = !self.line_numbers;
        self.line_numbers
    }

    pub fn toggle_diff(&mut self) -> bool {
        self.diff = !self.diff;
        self.diff
    }
}

/// Runtime centered prose settings stored by the editor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProseConfig {
    pub centered: bool,
    pub line_wrap: NonZeroU16,
}

/// Runtime Markdown formatting settings stored by the editor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FormatConfig {
    pub on_save: bool,
    pub width: NonZeroU16,
}

impl Default for FormatConfig {
    fn default() -> Self {
        Self {
            on_save: false,
            width: DEFAULT_FORMAT_WIDTH,
        }
    }
}

/// Session-level mode for Kitty terminal features.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum KittyMode {
    /// Use terminal capabilities detected at startup.
    #[default]
    Auto,
    /// Enable Kitty text sizing, explicit width, graphics, and curly
    /// underlines.
    On,
    /// Disable all Kitty terminal extensions (plain rendering).
    Off,
}

impl KittyMode {
    pub fn from_override(kitty: Option<bool>) -> Self {
        match kitty {
            None => Self::Auto,
            Some(true) => Self::On,
            Some(false) => Self::Off,
        }
    }
}

impl Default for ProseConfig {
    fn default() -> Self {
        Self {
            centered: false,
            line_wrap: DEFAULT_LINE_WRAP,
        }
    }
}

impl ProseConfig {
    pub fn mode(self) -> ProseMode {
        if self.centered {
            ProseMode::Centered {
                wrap_width: self.line_wrap,
            }
        } else {
            ProseMode::FullWidth
        }
    }

    pub fn toggle(&mut self) -> ProseMode {
        self.centered = !self.centered;
        self.mode()
    }
}

/// Command-line overrides applied on top of [`Config`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CliOverrides {
    pub kitty: Option<bool>,
    pub centered: Option<bool>,
    pub line_wrap: Option<NonZeroU16>,
    pub spellcheck: Option<bool>,
    pub lang: Option<String>,
    pub format_on_save: Option<bool>,
    pub format_width: Option<NonZeroU16>,
    pub theme: Option<String>,
    pub theme_background: Option<bool>,
    pub sidebar: Option<bool>,
    pub sidebar_line_numbers: Option<bool>,
    pub sidebar_diff: Option<bool>,
    pub scrollbar: Option<bool>,
}

impl Config {
    /// Returns a new [`Config`] with any specified CLI flags overriding the
    /// values from `config.toml`.
    pub fn with_overrides(
        self,
        overrides: CliOverrides,
    ) -> Self {
        let (theme, theme_dark, theme_light) = match overrides.theme {
            Some(explicit) => (Some(explicit), None, None),
            None => (self.theme, self.theme_dark, self.theme_light),
        };
        Self {
            centered: overrides.centered.unwrap_or(self.centered),
            line_wrap: overrides.line_wrap.unwrap_or(self.line_wrap),
            spellcheck: overrides.spellcheck.unwrap_or(self.spellcheck),
            lang: overrides.lang.or(self.lang),
            kitty: overrides.kitty.or(self.kitty),
            format_on_save: overrides.format_on_save.unwrap_or(self.format_on_save),
            format_width: overrides.format_width.unwrap_or(self.format_width),
            theme,
            theme_dark,
            theme_light,
            theme_background: overrides.theme_background.unwrap_or(self.theme_background),
            sidebar: overrides.sidebar.unwrap_or(self.sidebar),
            sidebar_line_numbers: overrides
                .sidebar_line_numbers
                .unwrap_or(self.sidebar_line_numbers),
            sidebar_diff: overrides.sidebar_diff.unwrap_or(self.sidebar_diff),
            scrollbar: overrides.scrollbar.unwrap_or(self.scrollbar),
        }
    }

    pub fn prose_config(&self) -> ProseConfig {
        ProseConfig {
            centered: self.centered,
            line_wrap: self.line_wrap,
        }
    }

    pub fn format_config(&self) -> FormatConfig {
        FormatConfig {
            on_save: self.format_on_save,
            width: self.format_width,
        }
    }

    pub fn theme_config(&self) -> ThemeConfig {
        ThemeConfig {
            theme: self.theme.clone(),
            theme_dark: self.theme_dark.clone(),
            theme_light: self.theme_light.clone(),
            theme_background: self.theme_background,
        }
    }

    pub fn sidebar_config(&self) -> SidebarConfig {
        SidebarConfig {
            enabled: self.sidebar,
            line_numbers: self.sidebar_line_numbers,
            diff: self.sidebar_diff,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    centered: Option<bool>,
    line_wrap: Option<u16>,
    spellcheck: Option<bool>,
    lang: Option<String>,
    kitty: Option<bool>,
    format_on_save: Option<bool>,
    format_width: Option<u16>,
    theme: Option<String>,
    theme_dark: Option<String>,
    theme_light: Option<String>,
    theme_background: Option<bool>,
    sidebar: Option<bool>,
    sidebar_line_numbers: Option<bool>,
    sidebar_diff: Option<bool>,
    scrollbar: Option<bool>,
}

/// Returns the platform-appropriate configuration directory for `md-edit`
/// (for example `~/.config/md-edit` on Linux).
pub fn app_config_dir() -> Option<PathBuf> {
    app_config_dir_from(dirs::config_dir())
}

fn app_config_dir_from(base: Option<PathBuf>) -> Option<PathBuf> {
    base.map(|dir| dir.join(APP_DIR_NAME))
}

/// Returns the platform-appropriate cache directory for `md-edit`
/// (for example `~/.cache/md-edit` on Linux).
pub fn app_cache_dir() -> Option<PathBuf> {
    app_cache_dir_from(dirs::cache_dir())
}

fn app_cache_dir_from(base: Option<PathBuf>) -> Option<PathBuf> {
    base.map(|dir| dir.join(APP_DIR_NAME))
}

/// Returns the platform-appropriate path to `config.toml`.
pub fn default_config_path() -> Option<PathBuf> {
    config_path_from(dirs::config_dir())
}

fn config_path_from(base: Option<PathBuf>) -> Option<PathBuf> {
    app_config_dir_from(base).map(|dir| dir.join(CONFIG_FILE_NAME))
}

/// Parses and validates TOML configuration text.
pub fn parse_str(input: &str) -> io::Result<Config> {
    let raw: RawConfig =
        toml::from_str(input).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let defaults = Config::default();
    let line_wrap = match raw.line_wrap {
        Some(width) => NonZeroU16::new(width).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "line_wrap must be at least 1")
        })?,
        None => defaults.line_wrap,
    };
    let lang = parse_optional_non_empty("lang", raw.lang)?;
    let theme = parse_optional_non_empty("theme", raw.theme)?;
    let theme_dark = parse_optional_non_empty("theme_dark", raw.theme_dark)?;
    let theme_light = parse_optional_non_empty("theme_light", raw.theme_light)?;
    let format_width = match raw.format_width {
        Some(width) => NonZeroU16::new(width).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "format_width must be at least 1",
            )
        })?,
        None => defaults.format_width,
    };
    Ok(Config {
        centered: raw.centered.unwrap_or(defaults.centered),
        line_wrap,
        spellcheck: raw.spellcheck.unwrap_or(defaults.spellcheck),
        lang,
        kitty: raw.kitty.or(defaults.kitty),
        format_on_save: raw.format_on_save.unwrap_or(defaults.format_on_save),
        format_width,
        theme,
        theme_dark,
        theme_light,
        theme_background: raw.theme_background.unwrap_or(defaults.theme_background),
        sidebar: raw.sidebar.unwrap_or(defaults.sidebar),
        sidebar_line_numbers: raw
            .sidebar_line_numbers
            .unwrap_or(defaults.sidebar_line_numbers),
        sidebar_diff: raw.sidebar_diff.unwrap_or(defaults.sidebar_diff),
        scrollbar: raw.scrollbar.unwrap_or(defaults.scrollbar),
    })
}

fn parse_optional_non_empty(
    field: &str,
    value: Option<String>,
) -> io::Result<Option<String>> {
    match value {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{field} must not be empty"),
                ));
            }
            Ok(Some(trimmed.to_owned()))
        }
        None => Ok(None),
    }
}

/// Loads configuration from `path`. Returns [`Config::default`] if the file
/// does not exist.
pub fn load_from_path(path: &Path) -> io::Result<Config> {
    match fs::read_to_string(path) {
        Ok(text) => parse_str(&text)
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Config::default()),
        Err(e) => Err(io::Error::new(e.kind(), format!("{}: {e}", path.display()))),
    }
}

/// Loads configuration from the default platform config path. Returns
/// [`Config::default`] when no config directory or config file exists.
pub fn load() -> io::Result<Config> {
    match default_config_path() {
        Some(path) => load_from_path(&path),
        None => Ok(Config::default()),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::ErrorKind;
    use std::num::NonZeroU16;
    use std::path::PathBuf;

    use super::CliOverrides;
    use super::Config;
    use super::DEFAULT_FORMAT_WIDTH;
    use super::DEFAULT_LINE_WRAP;
    use super::FormatConfig;
    use super::ProseConfig;
    use super::app_cache_dir_from;
    use super::app_config_dir_from;
    use super::config_path_from;
    use super::load_from_path;
    use super::parse_str;
    use crate::layout::ProseMode;

    #[test]
    fn config_path_joins_app_dir_and_filename_under_platform_base() {
        let base = PathBuf::from("/tmp/fake-config-base");
        assert_eq!(
            app_config_dir_from(Some(base.clone())),
            Some(PathBuf::from("/tmp/fake-config-base/md-edit"))
        );
        assert_eq!(
            app_cache_dir_from(Some(base.clone())),
            Some(PathBuf::from("/tmp/fake-config-base/md-edit"))
        );
        assert_eq!(app_cache_dir_from(None), None);
        assert_eq!(
            config_path_from(Some(base)),
            Some(PathBuf::from("/tmp/fake-config-base/md-edit/config.toml"))
        );
        assert_eq!(config_path_from(None), None);
    }

    #[test]
    fn parse_str_handles_empty_partial_and_full_configs() {
        assert_eq!(parse_str("").unwrap(), Config::default());

        let partial = parse_str("centered = true\nline_wrap = 72\n").unwrap();
        assert!(partial.centered);
        assert_eq!(partial.line_wrap.get(), 72);
        assert!(partial.spellcheck);
        assert_eq!(partial.lang, None);
        assert_eq!(partial.kitty, None);
        assert!(!partial.format_on_save);
        assert_eq!(partial.format_width, DEFAULT_FORMAT_WIDTH);

        let full = parse_str(
            r#"
            centered = true
            line_wrap = 100
            spellcheck = false
            lang = " en_GB "
            kitty = false
            format_on_save = true
            format_width = 88
            theme = " gruvbox "
            theme_dark = "catppuccin_mocha"
            theme_light = "catppuccin_latte"
            theme_background = false
            sidebar = false
            sidebar_line_numbers = false
            sidebar_diff = false
            scrollbar = false
            "#,
        )
        .unwrap();
        assert_eq!(
            full,
            Config {
                centered: true,
                line_wrap: NonZeroU16::new(100).unwrap(),
                spellcheck: false,
                lang: Some("en_GB".into()),
                kitty: Some(false),
                format_on_save: true,
                format_width: NonZeroU16::new(88).unwrap(),
                theme: Some("gruvbox".into()),
                theme_dark: Some("catppuccin_mocha".into()),
                theme_light: Some("catppuccin_latte".into()),
                theme_background: false,
                sidebar: false,
                sidebar_line_numbers: false,
                sidebar_diff: false,
                scrollbar: false,
            }
        );
        assert_eq!(
            full.format_config(),
            FormatConfig {
                on_save: true,
                width: NonZeroU16::new(88).unwrap(),
            }
        );
    }

    #[test]
    fn parse_str_rejects_invalid_values_and_unknown_keys() {
        let zero = parse_str("line_wrap = 0").unwrap_err();
        assert_eq!(zero.kind(), ErrorKind::InvalidData);
        assert!(zero.to_string().contains("line_wrap"));

        let empty_lang = parse_str("lang = \"   \"").unwrap_err();
        assert_eq!(empty_lang.kind(), ErrorKind::InvalidData);
        assert!(empty_lang.to_string().contains("lang"));

        let unknown = parse_str("unknown_key = true").unwrap_err();
        assert_eq!(unknown.kind(), ErrorKind::InvalidData);

        let bad_syntax = parse_str("centered = [").unwrap_err();
        assert_eq!(bad_syntax.kind(), ErrorKind::InvalidData);

        let zero_format = parse_str("format_width = 0").unwrap_err();
        assert_eq!(zero_format.kind(), ErrorKind::InvalidData);
        assert!(zero_format.to_string().contains("format_width"));

        let overflow = parse_str("line_wrap = 70000").unwrap_err();
        assert_eq!(overflow.kind(), ErrorKind::InvalidData);

        let format_overflow = parse_str("format_width = 70000").unwrap_err();
        assert_eq!(format_overflow.kind(), ErrorKind::InvalidData);

        let empty_theme = parse_str("theme = \"  \"").unwrap_err();
        assert_eq!(empty_theme.kind(), ErrorKind::InvalidData);
        assert!(empty_theme.to_string().contains("theme"));

        let empty_dark = parse_str("theme_dark = \"\"").unwrap_err();
        assert_eq!(empty_dark.kind(), ErrorKind::InvalidData);
        assert!(empty_dark.to_string().contains("theme_dark"));

        let empty_light = parse_str("theme_light = \"\t\"").unwrap_err();
        assert_eq!(empty_light.kind(), ErrorKind::InvalidData);
        assert!(empty_light.to_string().contains("theme_light"));
    }

    #[test]
    fn load_from_path_returns_default_when_missing_and_reports_path_on_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");

        assert_eq!(load_from_path(&path).unwrap(), Config::default());

        fs::write(&path, "centered = true\nline_wrap = 90\n").unwrap();
        let loaded = load_from_path(&path).unwrap();
        assert!(loaded.centered);
        assert_eq!(loaded.line_wrap.get(), 90);

        fs::write(&path, "line_wrap = 0\n").unwrap();
        let err = load_from_path(&path).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(err.to_string().contains("config.toml"));
        assert!(err.to_string().contains("line_wrap"));
    }

    #[test]
    fn cli_overrides_take_precedence_over_config_file() {
        let base = Config {
            centered: true,
            line_wrap: NonZeroU16::new(72).unwrap(),
            spellcheck: false,
            lang: Some("de_DE".into()),
            kitty: Some(true),
            format_on_save: false,
            format_width: NonZeroU16::new(100).unwrap(),
            theme: Some("nord".into()),
            theme_dark: Some("catppuccin_mocha".into()),
            theme_light: Some("catppuccin_latte".into()),
            theme_background: true,
            sidebar: true,
            sidebar_line_numbers: true,
            sidebar_diff: true,
            scrollbar: true,
        };
        let merged = base.clone().with_overrides(CliOverrides {
            kitty: Some(false),
            centered: Some(false),
            line_wrap: Some(NonZeroU16::new(96).unwrap()),
            spellcheck: Some(true),
            lang: Some("en_US".into()),
            format_on_save: Some(true),
            format_width: Some(NonZeroU16::new(80).unwrap()),
            theme: Some("tokyonight".into()),
            theme_background: Some(false),
            sidebar: Some(false),
            sidebar_line_numbers: Some(false),
            sidebar_diff: Some(false),
            scrollbar: Some(false),
        });
        assert_eq!(
            merged,
            Config {
                centered: false,
                line_wrap: NonZeroU16::new(96).unwrap(),
                spellcheck: true,
                lang: Some("en_US".into()),
                kitty: Some(false),
                format_on_save: true,
                format_width: NonZeroU16::new(80).unwrap(),
                theme: Some("tokyonight".into()),
                theme_dark: None,
                theme_light: None,
                theme_background: false,
                sidebar: false,
                sidebar_line_numbers: false,
                sidebar_diff: false,
                scrollbar: false,
            }
        );

        let unchanged = base.clone().with_overrides(CliOverrides::default());
        assert_eq!(unchanged, base);
    }

    #[test]
    fn prose_config_toggle_preserves_configured_line_wrap() {
        let mut prose = ProseConfig {
            centered: false,
            line_wrap: NonZeroU16::new(68).unwrap(),
        };
        assert_eq!(prose.mode(), ProseMode::FullWidth);
        assert_eq!(
            prose.toggle(),
            ProseMode::Centered {
                wrap_width: NonZeroU16::new(68).unwrap(),
            }
        );
        assert_eq!(prose.toggle(), ProseMode::FullWidth);
        assert_eq!(prose.line_wrap.get(), 68);
        assert_eq!(ProseConfig::default().line_wrap, DEFAULT_LINE_WRAP);
    }
}
