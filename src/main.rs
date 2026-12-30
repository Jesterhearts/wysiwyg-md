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
use terminal::TerminalCapabilities;
use terminal::TerminalSession;
use terminal::detect_kitty_capabilities;
use terminal::detect_theme_capabilities;

fn run_editor(
    tabs: Vec<Tab>,
    kitty: Option<bool>,
    spell: SpellChecker,
    prose: ProseConfig,
    format: FormatConfig,
) -> io::Result<()> {
    let _session = TerminalSession::enter()?;
    let kitty_mode = KittyMode::from_override(kitty);
    let (caps, late_probe_filter, auto_caps) = match kitty {
        Some(true) => {
            let (theme, filter) = detect_theme_capabilities();
            (
                TerminalCapabilities {
                    sizing: true,
                    explicit_width: true,
                    graphics: true,
                    curly_underlines: true,
                    theme,
                },
                filter,
                None,
            )
        }
        Some(false) => (TerminalCapabilities::PLAIN, None, None),
        None => {
            let (detected, filter) = detect_kitty_capabilities();
            (detected, filter, Some(detected))
        }
    };
    edit(
        tabs,
        caps,
        kitty_mode,
        auto_caps,
        late_probe_filter,
        spell,
        prose,
        format,
    )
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
