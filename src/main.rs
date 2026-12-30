//! Terminal WYSIWYG Markdown editor (`md-edit`).
//!
//! Architectural rule: all Markdown and embedded HTML parsing must be
//! implemented in the `md-syntax` subcrate. The editor crate should be pure
//! handling of `md-syntax`-produced ASTs, with no custom parsing logic of its
//! own. See `ARCHITECTURE.md` for the high-level crate architecture.

mod cli;
mod clipboard;
mod config;
mod document;
mod editing;
mod editor;
mod find;
mod format;
mod help;
mod images;
mod layout;
mod line_input;
mod markdown;
mod navigation;
mod palette;
mod render;
mod save_as;
mod selection;
mod spell;
mod style;
mod tabs;
mod terminal;

use std::env;
use std::io;
use std::io::IsTerminal;

use cli::CliAction;
use cli::USAGE;
use cli::initial_tabs;
use cli::parse_args;
use cli::read_stdin;
use config::FormatConfig;
use config::KittyMode;
use config::ProseConfig;
use editor::edit;
use spell::SpellChecker;
use spell::SpellConfig;
use tabs::Tab;
use terminal::ProbeOutcome;
use terminal::TerminalCapabilities;
use terminal::TerminalSession;
use terminal::TerminalTheme;
use terminal::detect_kitty_capabilities;
use terminal::detect_theme_capabilities;

fn resolve_startup_capabilities(
    kitty: Option<bool>,
    probe_theme: impl FnOnce() -> ProbeOutcome<TerminalTheme>,
    probe_full: impl FnOnce() -> ProbeOutcome<TerminalCapabilities>,
) -> io::Result<(TerminalCapabilities, Option<TerminalCapabilities>)> {
    let interrupted = || io::Error::new(io::ErrorKind::Interrupted, "terminal probe interrupted");
    match kitty {
        Some(true) => {
            let ProbeOutcome::Ready(theme) = probe_theme() else {
                return Err(interrupted());
            };
            Ok((
                TerminalCapabilities {
                    sizing: true,
                    explicit_width: true,
                    graphics: true,
                    curly_underlines: true,
                    theme,
                },
                None,
            ))
        }
        Some(false) => Ok((TerminalCapabilities::PLAIN, None)),
        None => {
            let ProbeOutcome::Ready(detected) = probe_full() else {
                return Err(interrupted());
            };
            Ok((detected, Some(detected)))
        }
    }
}

fn run_editor(
    tabs: Vec<Tab>,
    kitty: Option<bool>,
    spell: SpellChecker,
    prose: ProseConfig,
    format: FormatConfig,
) -> io::Result<()> {
    let _session = TerminalSession::enter()?;
    let kitty_mode = KittyMode::from_override(kitty);
    let (caps, auto_caps) =
        resolve_startup_capabilities(kitty, detect_theme_capabilities, detect_kitty_capabilities)?;
    edit(tabs, caps, kitty_mode, auto_caps, spell, prose, format)
}

fn main() -> io::Result<()> {
    let CliAction::Open { overrides, inputs } = parse_args(env::args_os().skip(1))? else {
        println!(
            "{USAGE}\nOpen each file in a tab, or read piped stdin. Use - to read stdin \
             explicitly.\nDefault file: untitled.md\nConfiguration: md-edit/config.toml in your \
             platform config directory.\nCtrl-P opens the command palette for commands and \
             session settings.\nCtrl-T opens a new tab. Ctrl-O opens a file. Ctrl-N / Ctrl-PgDn \
             and Ctrl-Shift-Tab / Ctrl-PgUp switch tabs. Ctrl-W closes a tab.\nAlt-Left and \
             Alt-Right move back and forward in navigation history.\nCtrl-C copies. Ctrl-X cuts. \
             Ctrl-V pastes. Ctrl-R reloads. Ctrl-F finds. Ctrl-H replaces.\nCtrl-B bolds. Ctrl-I \
             italicizes. Ctrl-E codes. Ctrl-K links. Ctrl-1..6 set headings.\nCtrl-Z undoes. \
             Ctrl-Y redoes. Ctrl-S saves. Ctrl-Shift-S saves as. Ctrl-Q quits.\nF7 toggles \
             spellcheck. Right-click or Alt-. opens spelling suggestions.\nF8 toggles centered \
             prose mode. F1 opens the keyboard shortcuts help pane."
        );
        return Ok(());
    };
    let config = config::load()?.with_overrides(overrides);
    let spell = SpellChecker::from_config(SpellConfig {
        enabled: config.spellcheck,
        lang: config.lang.clone(),
        personal_dict_path: spell::default_personal_dict_path(),
    })?;
    let tabs = initial_tabs(inputs, io::stdin().is_terminal(), read_stdin)?;
    run_editor(
        tabs,
        config.kitty,
        spell,
        config.prose_config(),
        config.format_config(),
    )
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::resolve_startup_capabilities;
    use crate::terminal::ProbeOutcome;
    use crate::terminal::TerminalCapabilities;
    use crate::terminal::TerminalTheme;

    #[test]
    fn interrupted_startup_probe_propagates_interrupted_error() {
        let err_theme = resolve_startup_capabilities(
            Some(true),
            || ProbeOutcome::Interrupted,
            || panic!("full probe must not run under --kitty"),
        )
        .unwrap_err();
        assert_eq!(err_theme.kind(), io::ErrorKind::Interrupted);

        let err_full = resolve_startup_capabilities(
            None,
            || panic!("theme-only probe must not run in auto mode"),
            || ProbeOutcome::Interrupted,
        )
        .unwrap_err();
        assert_eq!(err_full.kind(), io::ErrorKind::Interrupted);

        let (plain_caps, auto_caps) = resolve_startup_capabilities(
            Some(false),
            || panic!("plain mode must not probe"),
            || panic!("plain mode must not probe"),
        )
        .unwrap();
        assert_eq!(plain_caps, TerminalCapabilities::PLAIN);
        assert_eq!(auto_caps, None);

        let (forced_caps, forced_auto) = resolve_startup_capabilities(
            Some(true),
            || ProbeOutcome::Ready(TerminalTheme::Light),
            || panic!("full probe must not run under --kitty"),
        )
        .unwrap();
        assert!(forced_caps.sizing && forced_caps.graphics && forced_caps.explicit_width);
        assert_eq!(forced_caps.theme, TerminalTheme::Light);
        assert_eq!(forced_auto, None);
    }
}
