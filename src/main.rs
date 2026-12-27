mod cli;
mod clipboard;
mod document;
mod editing;
mod editor;
mod find;
mod help;
mod images;
mod layout;
mod markdown;
mod navigation;
mod render;
mod save_as;
mod selection;
mod spell;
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
use editor::edit;
use spell::SpellChecker;
use spell::SpellConfig;
use tabs::Tab;
use terminal::TerminalCapabilities;
use terminal::detect_kitty_capabilities;
use terminal::detect_theme_capabilities;

fn run_editor(
    tabs: Vec<Tab>,
    kitty: Option<bool>,
    spell: SpellChecker,
) -> io::Result<()> {
    let mut terminal = match ratatui::try_init() {
        Ok(terminal) => terminal,
        Err(err) => {
            let _ = ratatui::try_restore();
            return Err(err);
        }
    };
    let (caps, late_probe_filter) = match kitty {
        Some(true) => {
            let (theme, filter) = detect_theme_capabilities();
            (
                TerminalCapabilities {
                    sizing: true,
                    graphics: true,
                    curly_underlines: true,
                    theme,
                },
                filter,
            )
        }
        Some(false) => (TerminalCapabilities::PLAIN, None),
        None => detect_kitty_capabilities(),
    };
    let result = edit(&mut terminal, tabs, caps, late_probe_filter, spell);
    ratatui::restore();
    result
}

fn main() -> io::Result<()> {
    let CliAction::Open {
        kitty,
        no_spell,
        lang,
        inputs,
    } = parse_args(env::args_os().skip(1))?
    else {
        println!(
            "{USAGE}\nOpen each file in a tab, or read piped stdin. Use - to read stdin \
             explicitly.\nDefault file: untitled.md\nCtrl-T opens a new tab. Ctrl-O opens a file. \
             Ctrl-N and Ctrl-P switch tabs. Ctrl-W closes a tab.\nAlt-Left and Alt-Right move \
             back and forward in navigation history.\nCtrl-C copies. Ctrl-X cuts. Ctrl-V pastes. \
             Ctrl-R reloads. Ctrl-F finds. Ctrl-H replaces.\nCtrl-B bolds. Ctrl-I italicizes. \
             Ctrl-E codes. Ctrl-K links. Ctrl-1..6 set headings.\nCtrl-Z undoes. Ctrl-Y redoes. \
             Ctrl-S saves. Ctrl-Shift-S saves as. Ctrl-Q quits.\nF7 toggles spellcheck. \
             Right-click or Alt-. opens spelling suggestions.\nF1 opens the keyboard shortcuts \
             help pane."
        );
        return Ok(());
    };
    let spell = SpellChecker::from_config(SpellConfig {
        enabled: !no_spell,
        lang,
        personal_dict_path: spell::default_personal_dict_path(),
    })?;
    let tabs = initial_tabs(inputs, io::stdin().is_terminal(), read_stdin)?;
    run_editor(tabs, kitty, spell)
}
