use std::collections::HashSet;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::io::Read;
use std::num::NonZeroU16;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use crate::config::CliOverrides;
use crate::document::Document;
use crate::tabs::Tab;

pub const USAGE: &str = concat!(
    env!("CARGO_PKG_NAME"),
    " [--kitty|--plain] [--centered|--no-centered] [--line-wrap COLS] [--sidebar|--no-sidebar] \
     [--sidebar-line-numbers|--no-sidebar-line-numbers] [--sidebar-diff|--no-sidebar-diff] \
     [--scrollbar|--no-scrollbar] [--format-on-save|--no-format-on-save] [--format-width COLS] \
     [--spell|--no-spell] [--lang LANG] [--theme NAME] [--theme-background|--no-theme-background] \
     [FILE|- ...]"
);

#[derive(Debug, PartialEq)]
pub enum Input {
    File(PathBuf),
    Stdin,
}

#[derive(Debug, PartialEq)]
pub enum CliAction {
    Help,
    Open {
        overrides: CliOverrides,
        inputs: Vec<Input>,
    },
}

fn parse_width_flag(
    flag: &str,
    raw: &str,
) -> io::Result<NonZeroU16> {
    raw.parse::<NonZeroU16>().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "Invalid {flag} value '{raw}': expected an integer from 1 to {}\nUsage: {USAGE}",
                u16::MAX
            ),
        )
    })
}

pub fn parse_args(args: impl IntoIterator<Item = OsString>) -> io::Result<CliAction> {
    let mut overrides = CliOverrides::default();
    let mut inputs = Vec::new();
    let mut literal = false;
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        if literal {
            inputs.push(Input::File(PathBuf::from(arg)));
            continue;
        }
        match arg.to_str() {
            Some("--") => literal = true,
            Some("-") => inputs.push(Input::Stdin),
            Some("--kitty") => overrides.kitty = Some(true),
            Some("--plain") => overrides.kitty = Some(false),
            Some("--centered") => overrides.centered = Some(true),
            Some("--no-centered") => overrides.centered = Some(false),
            Some("--line-wrap") => {
                let value = iter
                    .next()
                    .and_then(|v| v.into_string().ok())
                    .filter(|v| !v.is_empty() && !v.starts_with('-'))
                    .ok_or_else(|| io::Error::other(format!("Usage: {USAGE}")))?;
                overrides.line_wrap = Some(parse_width_flag("--line-wrap", &value)?);
            }
            Some(s) if s.starts_with("--line-wrap=") => {
                let value = &s["--line-wrap=".len()..];
                if value.is_empty() {
                    return Err(io::Error::other(format!("Usage: {USAGE}")));
                }
                overrides.line_wrap = Some(parse_width_flag("--line-wrap", value)?);
            }
            Some("--format-on-save") => overrides.format_on_save = Some(true),
            Some("--no-format-on-save") => overrides.format_on_save = Some(false),
            Some("--format-width") => {
                let value = iter
                    .next()
                    .and_then(|v| v.into_string().ok())
                    .filter(|v| !v.is_empty() && !v.starts_with('-'))
                    .ok_or_else(|| io::Error::other(format!("Usage: {USAGE}")))?;
                overrides.format_width = Some(parse_width_flag("--format-width", &value)?);
            }
            Some(s) if s.starts_with("--format-width=") => {
                let value = &s["--format-width=".len()..];
                if value.is_empty() {
                    return Err(io::Error::other(format!("Usage: {USAGE}")));
                }
                overrides.format_width = Some(parse_width_flag("--format-width", value)?);
            }
            Some("--spell") => overrides.spellcheck = Some(true),
            Some("--no-spell") => overrides.spellcheck = Some(false),
            Some("--lang") => {
                let value = iter
                    .next()
                    .and_then(|v| v.into_string().ok())
                    .filter(|v| !v.trim().is_empty() && !v.starts_with('-'))
                    .ok_or_else(|| io::Error::other(format!("Usage: {USAGE}")))?;
                overrides.lang = Some(value.trim().to_string());
            }
            Some(s) if s.starts_with("--lang=") => {
                let value = s["--lang=".len()..].trim();
                if value.is_empty() {
                    return Err(io::Error::other(format!("Usage: {USAGE}")));
                }
                overrides.lang = Some(value.to_string());
            }
            Some("--theme") => {
                let value = iter
                    .next()
                    .and_then(|v| v.into_string().ok())
                    .filter(|v| !v.trim().is_empty() && !v.starts_with('-'))
                    .ok_or_else(|| io::Error::other(format!("Usage: {USAGE}")))?;
                overrides.theme = Some(value.trim().to_string());
            }
            Some(s) if s.starts_with("--theme=") => {
                let value = s["--theme=".len()..].trim();
                if value.is_empty() {
                    return Err(io::Error::other(format!("Usage: {USAGE}")));
                }
                overrides.theme = Some(value.to_string());
            }
            Some("--theme-background") => overrides.theme_background = Some(true),
            Some("--no-theme-background") => overrides.theme_background = Some(false),
            Some("--sidebar") => overrides.sidebar = Some(true),
            Some("--no-sidebar") => overrides.sidebar = Some(false),
            Some("--sidebar-line-numbers") => overrides.sidebar_line_numbers = Some(true),
            Some("--no-sidebar-line-numbers") => overrides.sidebar_line_numbers = Some(false),
            Some("--sidebar-diff") => overrides.sidebar_diff = Some(true),
            Some("--no-sidebar-diff") => overrides.sidebar_diff = Some(false),
            Some("--scrollbar") => overrides.scrollbar = Some(true),
            Some("--no-scrollbar") => overrides.scrollbar = Some(false),
            Some("-h" | "--help") => return Ok(CliAction::Help),
            _ if arg.to_string_lossy().starts_with('-') => {
                return Err(io::Error::other(format!("Usage: {USAGE}")));
            }
            _ => inputs.push(Input::File(PathBuf::from(arg))),
        }
    }
    Ok(CliAction::Open { overrides, inputs })
}

pub fn read_stdin() -> io::Result<String> {
    let mut text = String::new();
    io::stdin().read_to_string(&mut text)?;
    Ok(text)
}

pub fn initial_tabs(
    mut inputs: Vec<Input>,
    stdin_is_terminal: bool,
    read_stdin: impl FnOnce() -> io::Result<String>,
) -> io::Result<Vec<Tab>> {
    if inputs.is_empty() {
        if stdin_is_terminal {
            inputs.push(Input::File(PathBuf::from("untitled.md")));
        } else {
            inputs.push(Input::Stdin);
        }
    }
    let mut seen_paths = HashSet::new();
    let mut seen_stdin = false;
    let mut read_stdin = Some(read_stdin);
    let mut tabs = Vec::new();
    for input in inputs {
        match input {
            Input::Stdin => {
                if seen_stdin {
                    continue;
                }
                seen_stdin = true;
                let text = read_stdin.take().expect("stdin is read at most once")()
                    .map_err(|e| io::Error::new(e.kind(), format!("stdin: {e}")))?;
                tabs.push(Tab::from_stdin(Document::from_stdin(text)));
            }
            Input::File(path) => {
                // Keep the first spelling for display and relative links.
                let key = startup_path_key(&path);
                if !seen_paths.insert(key) {
                    continue;
                }
                let document = match fs::read_to_string(&path) {
                    Ok(text) => Document::new(text),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => Document::untitled(),
                    Err(e) => {
                        return Err(io::Error::new(e.kind(), format!("{}: {e}", path.display())));
                    }
                };
                tabs.push(Tab::new(path, document));
            }
        }
    }
    Ok(tabs)
}

/// Resolves a canonical, normalized path key for a document whether or not the
/// file already exists on disk.
///
/// Resolves existing symlink components left to right before traversing `..`
/// segments so paths such as `/work/link/../draft.md` map to the same canonical
/// directory before and after `draft.md` is created. Unverified `..` segments
/// after a nonexistent directory are kept verbatim so nonexistent paths like
/// `missing/../notes.md` never alias an existing `notes.md`.
pub fn startup_path_key(path: &Path) -> PathBuf {
    if let Ok(existing) = path.canonicalize() {
        return existing;
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };

    let mut resolved = PathBuf::new();
    for component in abs.components() {
        match component {
            Component::CurDir => {}
            Component::Prefix(_) | Component::RootDir => {
                resolved.push(component.as_os_str());
            }
            Component::Normal(part) => {
                resolved.push(part);
                if let Ok(canon) = resolved.canonicalize() {
                    resolved = canon;
                }
            }
            Component::ParentDir => {
                resolved.push(component.as_os_str());
                if let Ok(canon) = resolved.canonicalize() {
                    resolved = canon;
                }
            }
        }
    }
    resolved
}

#[cfg(test)]
mod tests {

    #[test]
    fn startup_opens_distinct_files_in_order_and_defers_creation() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("notes.md");
        let new = dir.path().join("new file.md");
        let last = dir.path().join("last.md");
        std::fs::write(&first, "first\r\n").unwrap();
        std::fs::write(&last, "last").unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let tabs = crate::cli::initial_tabs(
            vec![
                crate::cli::Input::File(first.clone()),
                crate::cli::Input::File(new.clone()),
                crate::cli::Input::File(first.clone()),
                crate::cli::Input::File(last.clone()),
                crate::cli::Input::File(dir.path().join("sub/../new file.md")),
            ],
            true,
            || panic!("stdin should not be read when files are given"),
        )
        .unwrap();
        assert_eq!(tabs.len(), 3);
        assert_eq!(tabs[0].path.as_deref(), Some(first.as_path()));
        assert_eq!(tabs[0].document.source(), "first\r\n");
        assert_eq!(tabs[0].newline, "\r\n");
        assert_eq!(tabs[1].path.as_deref(), Some(new.as_path()));
        assert!(tabs[1].document.saved.is_none());
        assert!(!new.exists());
        assert_eq!(tabs[2].path.as_deref(), Some(last.as_path()));
        assert_eq!(tabs[2].document.source(), "last");

        // Unverified `..` after a missing directory must not alias an existing
        // file in the parent directory.
        let missing_parent = dir.path().join("missing/../notes.md");
        assert_ne!(
            crate::cli::startup_path_key(&missing_parent),
            crate::cli::startup_path_key(&first)
        );
        let with_missing = crate::cli::initial_tabs(
            vec![
                crate::cli::Input::File(missing_parent),
                crate::cli::Input::File(first.clone()),
            ],
            true,
            || panic!("stdin should not be read"),
        )
        .unwrap();
        assert_eq!(with_missing.len(), 2);
        assert_eq!(with_missing[1].document.source(), "first\r\n");
    }

    #[test]
    fn startup_identifies_the_unreadable_file() {
        let dir = tempfile::tempdir().unwrap();
        let invalid = dir.path().join("invalid.md");
        std::fs::write(&invalid, [0xff]).unwrap();
        let result = crate::cli::initial_tabs(
            vec![
                crate::cli::Input::File(dir.path().join("new.md")),
                crate::cli::Input::File(invalid),
            ],
            true,
            || panic!("stdin should not be read"),
        );
        let error = result.err().expect("invalid UTF-8 should stop startup");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("invalid.md"));
    }

    #[test]
    fn parse_args_handles_stdin_dash_double_dash_and_options() {
        use std::ffi::OsString;
        use std::num::NonZeroU16;
        use std::path::PathBuf;

        use crate::cli::CliAction;
        use crate::cli::Input;
        use crate::config::CliOverrides;

        let parse = |args: &[&str]| crate::cli::parse_args(args.iter().map(OsString::from));

        assert_eq!(parse(&["-h"]).unwrap(), CliAction::Help);
        assert_eq!(parse(&["--help"]).unwrap(), CliAction::Help);
        assert_eq!(
            parse(&[]).unwrap(),
            CliAction::Open {
                overrides: CliOverrides::default(),
                inputs: vec![],
            }
        );
        assert_eq!(
            parse(&["--kitty", "-", "notes.md"]).unwrap(),
            CliAction::Open {
                overrides: CliOverrides {
                    kitty: Some(true),
                    ..CliOverrides::default()
                },
                inputs: vec![Input::Stdin, Input::File(PathBuf::from("notes.md"))],
            }
        );
        assert_eq!(
            parse(&[
                "--centered",
                "--line-wrap",
                "72",
                "--format-on-save",
                "--format-width",
                "80",
                "--no-spell",
                "--lang",
                "en_GB",
                "--theme",
                "catppuccin_mocha",
                "--no-theme-background",
                "--no-sidebar",
                "--no-sidebar-line-numbers",
                "--no-sidebar-diff",
                "--no-scrollbar",
                "notes.md"
            ])
            .unwrap(),
            CliAction::Open {
                overrides: CliOverrides {
                    kitty: None,
                    centered: Some(true),
                    line_wrap: Some(NonZeroU16::new(72).unwrap()),
                    spellcheck: Some(false),
                    lang: Some("en_GB".into()),
                    format_on_save: Some(true),
                    format_width: Some(NonZeroU16::new(80).unwrap()),
                    theme: Some("catppuccin_mocha".into()),
                    theme_background: Some(false),
                    sidebar: Some(false),
                    sidebar_line_numbers: Some(false),
                    sidebar_diff: Some(false),
                    scrollbar: Some(false),
                },
                inputs: vec![Input::File(PathBuf::from("notes.md"))],
            }
        );
        assert_eq!(
            parse(&[
                "--no-centered",
                "--line-wrap=90",
                "--no-format-on-save",
                "--format-width=120",
                "--spell",
                "--lang=de_DE",
                "--theme=gruvbox",
                "--theme-background",
                "--sidebar",
                "--sidebar-line-numbers",
                "--sidebar-diff",
                "--scrollbar"
            ])
            .unwrap(),
            CliAction::Open {
                overrides: CliOverrides {
                    kitty: None,
                    centered: Some(false),
                    line_wrap: Some(NonZeroU16::new(90).unwrap()),
                    spellcheck: Some(true),
                    lang: Some("de_DE".into()),
                    format_on_save: Some(false),
                    format_width: Some(NonZeroU16::new(120).unwrap()),
                    theme: Some("gruvbox".into()),
                    theme_background: Some(true),
                    sidebar: Some(true),
                    sidebar_line_numbers: Some(true),
                    sidebar_diff: Some(true),
                    scrollbar: Some(true),
                },
                inputs: vec![],
            }
        );
        assert_eq!(
            parse(&["--plain", "--", "-", "--kitty"]).unwrap(),
            CliAction::Open {
                overrides: CliOverrides {
                    kitty: Some(false),
                    ..CliOverrides::default()
                },
                inputs: vec![
                    Input::File(PathBuf::from("-")),
                    Input::File(PathBuf::from("--kitty")),
                ],
            }
        );
        assert!(parse(&["--lang"]).is_err());
        assert!(parse(&["--lang="]).is_err());
        assert!(parse(&["--theme"]).is_err());
        assert!(parse(&["--theme="]).is_err());
        assert!(parse(&["--line-wrap"]).is_err());
        assert!(parse(&["--line-wrap="]).is_err());
        assert!(parse(&["--line-wrap", "0"]).is_err());
        assert!(parse(&["--line-wrap=0"]).is_err());
        assert!(parse(&["--line-wrap=abc"]).is_err());
        assert!(parse(&["--line-wrap=70000"]).is_err());
        assert!(parse(&["--format-width"]).is_err());
        assert!(parse(&["--format-width="]).is_err());
        assert!(parse(&["--format-width", "0"]).is_err());
        assert!(parse(&["--format-width=0"]).is_err());
        assert!(parse(&["--format-width=abc"]).is_err());
        assert!(parse(&["--format-width=70000"]).is_err());
        assert!(parse(&["--unknown"]).is_err());
    }

    #[test]
    fn startup_reads_piped_stdin_explicit_dash_and_deduplicates_stdin() {
        use std::path::Path;

        use crate::cli::Input;

        // Terminal stdin with no arguments opens untitled.md.
        let tabs =
            crate::cli::initial_tabs(vec![], true, || panic!("should not read terminal stdin"))
                .unwrap();
        assert_eq!(tabs.len(), 1);
        assert_eq!(tabs[0].path.as_deref(), Some(Path::new("untitled.md")));
        assert!(!tabs[0].document.dirty());

        // Piped stdin with no arguments opens a single clean [stdin] tab.
        let tabs =
            crate::cli::initial_tabs(vec![], false, || Ok("# Piped\r\n**hi**".into())).unwrap();
        assert_eq!(tabs.len(), 1);
        assert_eq!(tabs[0].path, None);
        assert_eq!(tabs[0].label(), "[stdin]");
        assert_eq!(tabs[0].display_path(), "[stdin]");
        assert_eq!(tabs[0].document.source(), "# Piped\r\n**hi**");
        assert_eq!(tabs[0].newline, "\r\n");
        assert!(!tabs[0].document.dirty());
        assert!(tabs[0].document.saved.is_none());

        // Empty piped stdin is clean and empty.
        let empty = crate::cli::initial_tabs(vec![], false, || Ok(String::new())).unwrap();
        assert_eq!(empty.len(), 1);
        assert_eq!(empty[0].path, None);
        assert!(!empty[0].document.dirty());

        // Explicit `-` opens alongside files and deduplicates repeated `-`.
        let dir = tempfile::tempdir().unwrap();
        let note = dir.path().join("note.md");
        std::fs::write(&note, "file body").unwrap();
        let mut calls = 0;
        let tabs = crate::cli::initial_tabs(
            vec![Input::File(note.clone()), Input::Stdin, Input::Stdin],
            true,
            || {
                calls += 1;
                Ok("stdin body".into())
            },
        )
        .unwrap();
        assert_eq!(calls, 1);
        assert_eq!(tabs.len(), 2);
        assert_eq!(tabs[0].path.as_deref(), Some(note.as_path()));
        assert_eq!(tabs[1].path, None);
        assert_eq!(tabs[1].document.source(), "stdin body");

        // Passing file arguments with piped stdin does NOT read stdin unless
        // `-` is given.
        let tabs = crate::cli::initial_tabs(vec![Input::File(note.clone())], false, || {
            panic!("stdin should not be read when paths are given without -")
        })
        .unwrap();
        assert_eq!(tabs.len(), 1);
        assert_eq!(tabs[0].path.as_deref(), Some(note.as_path()));

        // Non-UTF-8 or I/O error on stdin reports "stdin" context.
        let err = crate::cli::initial_tabs(vec![], false, || {
            Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid utf-8",
            ))
        })
        .err()
        .expect("stdin error should fail startup");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("stdin:"));
    }
}
