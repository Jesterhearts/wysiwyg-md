//! Helix theme discovery and inheritance loading.
//!
//! # Design Policy
//!
//! Matching Helix itself, theme settings accept bare theme names (such as
//! `"catppuccin_mocha"`), plus `"default"` for the built-in 16-color ANSI
//! theme. Names are resolved to `<name>.toml` under
//! `<config_dir>/md-edit/themes` first, then `<config_dir>/helix/themes`.
//! Arbitrary file paths, `~/` expansion, working-directory `.toml` probing,
//! and shadowing built-in `"default"` with a `default.toml` file are
//! intentionally unsupported.

use std::fs;
use std::io;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use super::Theme;
use super::helix::RawHelixTheme;
use super::helix::build_theme_from_raw;
use super::helix::merge_raw_themes;
use super::helix::parse_raw_helix_theme;
use crate::config;

/// Built-in default theme name that uses the terminal's native ANSI colors.
pub const DEFAULT_THEME_NAME: &str = "default";

const MAX_INHERIT_DEPTH: usize = 16;

/// Returns the ordered list of directories searched for Helix theme names:
/// `<config_dir>/md-edit/themes` first, then `<config_dir>/helix/themes`.
pub fn theme_search_dirs() -> Vec<PathBuf> {
    theme_search_dirs_from(dirs::config_dir())
}

fn theme_search_dirs_from(base: Option<PathBuf>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(app_dir) = base.as_ref().map(|dir| dir.join(config::APP_DIR_NAME)) {
        dirs.push(app_dir.join("themes"));
    }
    if let Some(base_dir) = base {
        dirs.push(base_dir.join("helix").join("themes"));
    }
    dirs
}

/// Loads a Helix theme by name from the platform theme search directories.
pub fn load_theme(
    name: &str,
    use_background: bool,
) -> io::Result<Theme> {
    let dirs = theme_search_dirs();
    load_theme_from_dirs(name, &dirs, use_background)
}

/// Loads a Helix theme by name, searching `search_dirs` in order.
pub fn load_theme_from_dirs(
    name: &str,
    search_dirs: &[PathBuf],
    use_background: bool,
) -> io::Result<Theme> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "theme name must not be empty",
        ));
    }
    let stem = strip_toml_extension(trimmed).unwrap_or(trimmed);
    if stem.eq_ignore_ascii_case(DEFAULT_THEME_NAME) {
        return Ok(Theme::default_ansi().with_background(use_background));
    }

    let (stem, path) = resolve_theme_file(trimmed, search_dirs, &[])?
        .ok_or_else(|| not_found_error(trimmed, search_dirs))?;
    let mut stack = Vec::new();
    let merged = load_raw_recursive(&path, search_dirs, &mut stack)?;
    let theme = build_theme_from_raw(&stem, &merged).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("invalid theme '{stem}': {e} ({})", path.display()),
        )
    })?;
    Ok(theme.with_background(use_background))
}

fn load_raw_recursive(
    path: &Path,
    search_dirs: &[PathBuf],
    stack: &mut Vec<PathBuf>,
) -> io::Result<RawHelixTheme> {
    let label = path.file_stem().and_then(|s| s.to_str()).unwrap_or("theme");
    if stack.len() >= MAX_INHERIT_DEPTH {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "theme inheritance exceeds maximum depth ({MAX_INHERIT_DEPTH}) in '{label}' ({})",
                path.display()
            ),
        ));
    }
    let key = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if stack.iter().any(|seen| seen == &key) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "cyclic theme inheritance detected in '{label}' ({})",
                path.display()
            ),
        ));
    }

    let text = fs::read_to_string(path).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("cannot read theme '{label}': {e} ({})", path.display()),
        )
    })?;
    let raw = parse_raw_helix_theme(&text).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("invalid theme '{label}': {e} ({})", path.display()),
        )
    })?;

    let Some(parent_name) = raw.inherits.clone() else {
        return Ok(raw);
    };
    let parent_stem = strip_toml_extension(parent_name.trim()).unwrap_or(parent_name.trim());
    // Keep `"default"` reserved for the built-in ANSI base so a physical
    // `default.toml` file in either theme directory never shadows it.
    if parent_stem.eq_ignore_ascii_case(DEFAULT_THEME_NAME) {
        return Ok(raw);
    }
    let current_stem = path.file_stem().and_then(|s| s.to_str());
    let same_name = current_stem.is_some_and(|stem| stem == parent_stem);
    stack.push(key);
    let skip = if same_name { stack.as_slice() } else { &[] };
    let result = match resolve_theme_file(&parent_name, search_dirs, skip) {
        Ok(Some((_, parent_path))) => {
            let parent_raw = load_raw_recursive(&parent_path, search_dirs, stack)?;
            Ok(merge_raw_themes(parent_raw, raw))
        }
        Ok(None) => Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "theme '{label}' inherits '{parent_name}': {} ({})",
                not_found_error(&parent_name, search_dirs),
                path.display()
            ),
        )),
        Err(err) => Err(io::Error::new(
            err.kind(),
            format!("theme '{label}' inherits '{parent_name}': {err}"),
        )),
    };
    stack.pop();
    result
}

/// Resolves a bare Helix theme name to `<name>.toml` across `search_dirs`.
/// Returns `Ok(None)` when no matching file exists, and `Err(InvalidData)` for
/// invalid names or when only already-visited same-name files exist (cycle).
fn resolve_theme_file(
    raw_name: &str,
    search_dirs: &[PathBuf],
    skip_canonical: &[PathBuf],
) -> io::Result<Option<(String, PathBuf)>> {
    let trimmed = raw_name.trim();
    let stem = strip_toml_extension(trimmed).unwrap_or(trimmed);
    if stem.is_empty() || !is_safe_theme_name(stem) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "invalid theme name '{raw_name}': expected a theme name from md-edit/themes or \
                 helix/themes"
            ),
        ));
    }
    let filename = format!("{stem}.toml");
    let mut skipped_self = false;
    for dir in search_dirs {
        let candidate = dir.join(&filename);
        if candidate.is_file() {
            if !skip_canonical.is_empty() {
                let cand_key = candidate
                    .canonicalize()
                    .unwrap_or_else(|_| candidate.clone());
                if skip_canonical.iter().any(|skip| skip == &cand_key) {
                    skipped_self = true;
                    continue;
                }
            }
            return Ok(Some((stem.to_owned(), candidate)));
        }
    }
    if skipped_self {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("cyclic theme inheritance detected for '{stem}'"),
        ));
    }
    Ok(None)
}

fn strip_toml_extension(spec: &str) -> Option<&str> {
    const SUFFIX: &[u8] = b".toml";
    let bytes = spec.as_bytes();
    if bytes.len() > SUFFIX.len()
        && bytes[bytes.len() - SUFFIX.len()..].eq_ignore_ascii_case(SUFFIX)
    {
        // `SUFFIX` is pure ASCII, so `bytes.len() - SUFFIX.len()` is always a
        // UTF-8 character boundary.
        Some(&spec[..bytes.len() - SUFFIX.len()])
    } else {
        None
    }
}

fn is_safe_theme_name(name: &str) -> bool {
    if name.contains(['/', '\\', '\0']) {
        return false;
    }
    let mut components = Path::new(name).components();
    matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

fn not_found_error(
    raw_name: &str,
    search_dirs: &[PathBuf],
) -> io::Error {
    let trimmed = raw_name.trim();
    let stem = strip_toml_extension(trimmed).unwrap_or(trimmed);
    let searched = if search_dirs.is_empty() {
        "no theme directories available".to_owned()
    } else {
        search_dirs
            .iter()
            .map(|d| d.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };
    io::Error::new(
        io::ErrorKind::NotFound,
        format!("theme '{stem}' not found (searched: {searched})"),
    )
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io;
    use std::path::PathBuf;

    use super::DEFAULT_THEME_NAME;
    use super::load_theme_from_dirs;
    use super::theme_search_dirs_from;
    use crate::style::AnsiColor;
    use crate::style::Color;
    use crate::style::RgbColor;
    use crate::theme::SyntaxToken;
    use crate::theme::Theme;

    #[test]
    fn search_dirs_prioritize_md_edit_themes_before_helix_themes() {
        let dirs = theme_search_dirs_from(Some(PathBuf::from("/cfg")));
        assert_eq!(
            dirs,
            vec![
                PathBuf::from("/cfg/md-edit/themes"),
                PathBuf::from("/cfg/helix/themes"),
            ]
        );
        assert!(theme_search_dirs_from(None).is_empty());
    }

    #[test]
    fn loads_by_name_with_priority_and_inherits_across_dirs() {
        let md_dir = tempfile::tempdir().unwrap();
        let helix_dir = tempfile::tempdir().unwrap();

        fs::write(
            helix_dir.path().join("base.toml"),
            r##"
            "ui.background" = { bg = "bg" }
            "ui.text" = "fg"
            "keyword" = "accent"
            [palette]
            bg = "#101010"
            fg = "#e0e0e0"
            accent = "#ff0000"
            "##,
        )
        .unwrap();
        fs::write(
            helix_dir.path().join("nord.toml"),
            r##"
            "ui.text" = "#d8dee9"
            "keyword" = "#81a1c1"
            "##,
        )
        .unwrap();
        fs::write(
            md_dir.path().join("nord.toml"),
            r##"
            inherits = "nord"
            "keyword" = "#bf616a"
            "##,
        )
        .unwrap();
        fs::write(
            md_dir.path().join("my_theme.toml"),
            r##"
            inherits = "base"
            [palette]
            accent = "#00aaff"
            "##,
        )
        .unwrap();

        let search_dirs = vec![md_dir.path().to_path_buf(), helix_dir.path().to_path_buf()];

        // Child in md-edit/themes inherits parent in helix/themes and overrides
        // palette.
        let derived = load_theme_from_dirs("my_theme", &search_dirs, true).unwrap();
        assert_eq!(derived.name, "my_theme");
        assert_eq!(
            derived.canvas_bg(),
            Some(Color::Rgb(RgbColor(0x10, 0x10, 0x10)))
        );
        assert_eq!(
            derived.syntax.style(SyntaxToken::Keyword).fg.explicit(),
            Some(Color::Rgb(RgbColor(0x00, 0xaa, 0xff)))
        );

        // Same-name override in md-edit/themes inherits lower-priority
        // helix/themes/nord.toml.
        let nord = load_theme_from_dirs("nord", &search_dirs, true).unwrap();
        assert_eq!(
            nord.base_style().get_fg_color(),
            Some(Color::Rgb(RgbColor(0xd8, 0xde, 0xe9)))
        );
        assert_eq!(
            nord.syntax.style(SyntaxToken::Keyword).fg.explicit(),
            Some(Color::Rgb(RgbColor(0xbf, 0x61, 0x6a)))
        );

        // `theme_background = false` strips canvas bg while keeping foreground.
        let transparent = load_theme_from_dirs("my_theme", &search_dirs, false).unwrap();
        assert_eq!(transparent.canvas_bg(), None);
        assert_eq!(
            transparent.base_style().get_fg_color(),
            Some(Color::Rgb(RgbColor(0xe0, 0xe0, 0xe0)))
        );

        // Built-in `default` theme works without any files.
        let default = load_theme_from_dirs(DEFAULT_THEME_NAME, &[], false).unwrap();
        assert_eq!(default, Theme::default_ansi().with_background(false));
    }

    #[test]
    fn inherits_default_always_uses_builtin_ansi_even_if_default_toml_exists() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("default.toml"), r##""string" = "#ff0000""##).unwrap();
        fs::write(
            dir.path().join("custom.toml"),
            r##"
            inherits = "default"
            "keyword" = "#123456"
            "##,
        )
        .unwrap();

        let loaded = load_theme_from_dirs("custom", &[dir.path().to_path_buf()], true).unwrap();
        assert_eq!(
            loaded.syntax.style(SyntaxToken::Keyword).fg.explicit(),
            Some(Color::Rgb(RgbColor(0x12, 0x34, 0x56)))
        );
        assert_eq!(
            loaded.syntax.style(SyntaxToken::String).fg.explicit(),
            Some(Color::Ansi(AnsiColor::Green))
        );
    }

    #[test]
    fn rejects_cycles_paths_traversal_and_handles_multibyte_names() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.toml"), "inherits = \"b\"\n").unwrap();
        fs::write(dir.path().join("b.toml"), "inherits = \"a\"\n").unwrap();
        fs::write(
            dir.path().join("self_loop.toml"),
            "inherits = \"self_loop\"\n",
        )
        .unwrap();

        let dirs = vec![dir.path().to_path_buf()];
        let err = load_theme_from_dirs("a", &dirs, true).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("cyclic"));

        let self_err = load_theme_from_dirs("self_loop", &dirs, true).unwrap_err();
        assert_eq!(self_err.kind(), io::ErrorKind::InvalidData);

        // Paths and traversal attempts are rejected.
        for bad in ["../secret", "sub/theme", "~/custom.toml", "/etc/passwd"] {
            let err = load_theme_from_dirs(bad, &dirs, true).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "input: {bad}");
        }

        // Multibyte names near `.toml` length do not panic.
        let missing = load_theme_from_dirs("éabcd", &dirs, true).unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);

        // Parse diagnostics lead with the failure reason before the full path
        // so narrow command palette error rows still show what went wrong.
        let bad_path = dir.path().join("broken.toml");
        fs::write(&bad_path, r#""keyword" = "unknown_color""#).unwrap();
        let bad_err = load_theme_from_dirs("broken", &dirs, true)
            .unwrap_err()
            .to_string();
        let reason_pos = bad_err.find("unknown color").expect("diagnostic reason");
        let path_pos = bad_err
            .find(bad_path.to_str().unwrap())
            .expect("full path retained");
        assert!(reason_pos < path_pos);
    }
}
