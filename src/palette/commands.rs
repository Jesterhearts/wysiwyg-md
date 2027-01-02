use std::num::NonZeroU16;

use nucleo_matcher::Config as MatcherConfig;
use nucleo_matcher::Matcher;
use nucleo_matcher::Utf32Str;
use nucleo_matcher::pattern::CaseMatching;
use nucleo_matcher::pattern::Normalization;
use nucleo_matcher::pattern::Pattern;

use crate::config::KittyMode;

/// Snapshot of runtime session settings shown in the command palette.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigSnapshot {
    pub centered: bool,
    pub line_wrap: NonZeroU16,
    pub spellcheck: bool,
    pub spell_lang: Option<String>,
    pub kitty_mode: KittyMode,
    pub has_auto_kitty: bool,
    pub format_on_save: bool,
    pub format_width: NonZeroU16,
    pub theme_name: String,
    pub theme_background: bool,
    pub sidebar: bool,
    pub sidebar_line_numbers: bool,
    pub sidebar_diff: bool,
    pub scrollbar: bool,
}

/// Directly executable editor action surfaced in the command palette.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditorCommand {
    // Session configuration
    ToggleCentered,
    ToggleSpellcheck,
    SetKittyMode(KittyMode),
    ToggleFormatOnSave,
    ToggleThemeBackground,
    ToggleSidebar,
    ToggleSidebarLineNumbers,
    ToggleSidebarDiff,
    ToggleScrollbar,
    // Files and tabs
    OpenFile,
    Save,
    SaveAs,
    Reload,
    DiffAgainstDisk,
    NewTab,
    NextTab,
    PrevTab,
    CloseTab,
    Quit,
    // Editing and search
    Find,
    FindAndReplace,
    Undo,
    Redo,
    SelectAll,
    SpellingSuggestions,
    // Markdown formatting
    FormatDocument,
    Bold,
    Italic,
    InlineCode,
    InsertLink,
    Heading(u8),
    // Navigation and help
    NavigateBack,
    NavigateForward,
    ShowHelp,
}

/// Configuration option or parameterized command that prompts for a typed text
/// value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValuePromptKind {
    LineWrap,
    FormatWidth,
    FormatToWidth,
    SpellLang,
    Theme,
}

impl ValuePromptKind {
    pub fn title(self) -> &'static str {
        match self {
            Self::LineWrap => "Set Line Wrap Width",
            Self::FormatWidth => "Set Default Format Width",
            Self::FormatToWidth => "Format Document to Width",
            Self::SpellLang => "Set Spellcheck Language",
            Self::Theme => "Set Helix Theme",
        }
    }

    pub fn prompt(self) -> &'static str {
        match self {
            Self::LineWrap | Self::FormatWidth | Self::FormatToWidth => "Cols: ",
            Self::SpellLang => "Lang: ",
            Self::Theme => "Theme: ",
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            Self::LineWrap => "Whole number from 1 to 65535 (used in centered mode)",
            Self::FormatWidth => "Whole number from 1 to 65535 (default: 100)",
            Self::FormatToWidth => "Whole number from 1 to 65535 (formats once)",
            Self::SpellLang => "Language code such as en_US, or leave blank for auto",
            Self::Theme => "Helix theme name, or leave blank for default",
        }
    }

    pub fn initial_value(
        self,
        config: &ConfigSnapshot,
    ) -> String {
        match self {
            Self::LineWrap => config.line_wrap.get().to_string(),
            Self::FormatWidth | Self::FormatToWidth => config.format_width.get().to_string(),
            Self::SpellLang => config.spell_lang.clone().unwrap_or_default(),
            Self::Theme => {
                if config
                    .theme_name
                    .eq_ignore_ascii_case(crate::theme::DEFAULT_THEME_NAME)
                {
                    String::new()
                } else {
                    config.theme_name.clone()
                }
            }
        }
    }
}

/// Discriminated action behind a palette list entry so commands that prompt for
/// values cannot accidentally reach direct command execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaletteEntry {
    Command(EditorCommand),
    Prompt(ValuePromptKind),
}

/// Static metadata for a single command palette entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommandSpec {
    pub entry: PaletteEntry,
    pub title: &'static str,
    pub shortcut: &'static str,
    pub keywords: &'static str,
}

pub const COMMANDS: &[CommandSpec] = &[
    // Session configuration options
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::ToggleCentered),
        title: "Config: Centered Prose Mode",
        shortcut: "F8",
        keywords: "setting option center wrap prose full width toggle",
    },
    CommandSpec {
        entry: PaletteEntry::Prompt(ValuePromptKind::LineWrap),
        title: "Config: Line Wrap Width",
        shortcut: "",
        keywords: "setting option line_wrap columns width centered prose",
    },
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::ToggleFormatOnSave),
        title: "Config: Format on Save",
        shortcut: "",
        keywords: "setting option format_on_save mdformat auto save toggle",
    },
    CommandSpec {
        entry: PaletteEntry::Prompt(ValuePromptKind::FormatWidth),
        title: "Config: Format Width",
        shortcut: "",
        keywords: "setting option format_width columns default mdformat wrap",
    },
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::ToggleSpellcheck),
        title: "Config: Spellcheck",
        shortcut: "F7",
        keywords: "setting option spelling dictionary underline toggle",
    },
    CommandSpec {
        entry: PaletteEntry::Prompt(ValuePromptKind::SpellLang),
        title: "Config: Spellcheck Language",
        shortcut: "",
        keywords: "setting option lang locale hunspell dictionary",
    },
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::SetKittyMode(KittyMode::Auto)),
        title: "Config: Kitty Mode: Auto",
        shortcut: "",
        keywords: "setting option detect terminal graphics sizing images curly",
    },
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::SetKittyMode(KittyMode::On)),
        title: "Config: Kitty Mode: On",
        shortcut: "",
        keywords: "setting option enable graphics sizing images curly underlines terminal",
    },
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::SetKittyMode(KittyMode::Off)),
        title: "Config: Kitty Mode: Off (Plain)",
        shortcut: "",
        keywords: "setting option disable plain graphics sizing images terminal",
    },
    CommandSpec {
        entry: PaletteEntry::Prompt(ValuePromptKind::Theme),
        title: "Config: Theme",
        shortcut: "",
        keywords: "setting option color scheme helix palette appearance dark light",
    },
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::ToggleThemeBackground),
        title: "Config: Theme Background",
        shortcut: "",
        keywords: "setting option theme_background transparent canvas bg toggle",
    },
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::ToggleSidebar),
        title: "Config: Sidebar",
        shortcut: "F6",
        keywords: "setting option sidebar gutter margin line numbers toggle",
    },
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::ToggleSidebarLineNumbers),
        title: "Config: Sidebar Line Numbers",
        shortcut: "",
        keywords: "setting option sidebar_line_numbers linenr gutter numbers toggle",
    },
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::ToggleSidebarDiff),
        title: "Config: Sidebar Diff Indicators",
        shortcut: "",
        keywords: "setting option sidebar_diff git gutter changes plus minus tilde toggle",
    },
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::ToggleScrollbar),
        title: "Config: Scrollbar",
        shortcut: "",
        keywords: "setting option scrollbar scroll thumb track right edge toggle",
    },
    // Files and tabs
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::OpenFile),
        title: "File: Open",
        shortcut: "Ctrl-O",
        keywords: "load path disk",
    },
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::Save),
        title: "File: Save",
        shortcut: "Ctrl-S",
        keywords: "write disk",
    },
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::SaveAs),
        title: "File: Save As",
        shortcut: "Ctrl-Shift-S",
        keywords: "rename path write",
    },
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::Reload),
        title: "File: Reload and Refresh Images",
        shortcut: "Ctrl-R",
        keywords: "revert refresh disk",
    },
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::DiffAgainstDisk),
        title: "File: Diff Against Disk",
        shortcut: "",
        keywords: "merge compare conflict changes side by side disk",
    },
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::NewTab),
        title: "Tab: New Untitled",
        shortcut: "Ctrl-T",
        keywords: "create blank document",
    },
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::NextTab),
        title: "Tab: Switch to Next Tab",
        shortcut: "Ctrl-PgDn",
        keywords: "cycle forward",
    },
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::PrevTab),
        title: "Tab: Switch to Previous Tab",
        shortcut: "Ctrl-PgUp",
        keywords: "cycle back previous",
    },
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::CloseTab),
        title: "Tab: Close Current Tab",
        shortcut: "Ctrl-W",
        keywords: "exit dismiss",
    },
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::Quit),
        title: "App: Quit Editor",
        shortcut: "Ctrl-Q",
        keywords: "exit close",
    },
    // Editing and search
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::Find),
        title: "Edit: Find",
        shortcut: "Ctrl-F",
        keywords: "search query",
    },
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::FindAndReplace),
        title: "Edit: Find and Replace",
        shortcut: "Ctrl-H",
        keywords: "search substitute",
    },
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::Undo),
        title: "Edit: Undo",
        shortcut: "Ctrl-Z",
        keywords: "revert history",
    },
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::Redo),
        title: "Edit: Redo",
        shortcut: "Ctrl-Y",
        keywords: "repeat history",
    },
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::SelectAll),
        title: "Edit: Select All",
        shortcut: "Ctrl-A",
        keywords: "highlight document",
    },
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::SpellingSuggestions),
        title: "Edit: Spelling Suggestions",
        shortcut: "Alt-.",
        keywords: "spellcheck fix typo dictionary",
    },
    // Markdown formatting
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::FormatDocument),
        title: "Format: Format Document",
        shortcut: "",
        keywords: "mdformat prettify reflow wrap markdown buffer",
    },
    CommandSpec {
        entry: PaletteEntry::Prompt(ValuePromptKind::FormatToWidth),
        title: "Format: Format Document to Width",
        shortcut: "",
        keywords: "mdformat prettify reflow wrap columns custom width",
    },
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::Bold),
        title: "Format: Toggle Bold",
        shortcut: "Ctrl-B",
        keywords: "strong markdown emphasis",
    },
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::Italic),
        title: "Format: Toggle Italic",
        shortcut: "Ctrl-I",
        keywords: "markdown emphasis",
    },
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::InlineCode),
        title: "Format: Toggle Inline Code",
        shortcut: "Ctrl-E",
        keywords: "backtick monospace markdown",
    },
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::InsertLink),
        title: "Format: Insert Link",
        shortcut: "Ctrl-K",
        keywords: "url hyperlink markdown",
    },
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::Heading(1)),
        title: "Format: Heading 1",
        shortcut: "Ctrl-1",
        keywords: "h1 title markdown",
    },
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::Heading(2)),
        title: "Format: Heading 2",
        shortcut: "Ctrl-2",
        keywords: "h2 subtitle markdown",
    },
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::Heading(3)),
        title: "Format: Heading 3",
        shortcut: "Ctrl-3",
        keywords: "h3 markdown",
    },
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::Heading(4)),
        title: "Format: Heading 4",
        shortcut: "Ctrl-4",
        keywords: "h4 markdown",
    },
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::Heading(5)),
        title: "Format: Heading 5",
        shortcut: "Ctrl-5",
        keywords: "h5 markdown",
    },
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::Heading(6)),
        title: "Format: Heading 6",
        shortcut: "Ctrl-6",
        keywords: "h6 markdown",
    },
    // Navigation and help
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::NavigateBack),
        title: "Navigate: Back in Jump History",
        shortcut: "Alt-Left",
        keywords: "previous cursor location",
    },
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::NavigateForward),
        title: "Navigate: Forward in Jump History",
        shortcut: "Alt-Right",
        keywords: "next cursor location",
    },
    CommandSpec {
        entry: PaletteEntry::Command(EditorCommand::ShowHelp),
        title: "Help: Keyboard Shortcuts",
        shortcut: "F1",
        keywords: "cheat sheet keys reference",
    },
];

/// Filtered command entry ready for display in the palette list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilteredCommand {
    pub entry: PaletteEntry,
    pub title: &'static str,
    pub shortcut: &'static str,
    pub badge: Option<String>,
    /// Character indices within `title` matched by the fuzzy query.
    pub match_indices: Vec<usize>,
}

pub(crate) fn visible_command_count(config: &ConfigSnapshot) -> usize {
    COMMANDS
        .iter()
        .filter(|spec| is_command_available(spec.entry, config))
        .count()
}

fn is_command_available(
    entry: PaletteEntry,
    config: &ConfigSnapshot,
) -> bool {
    !matches!(
        entry,
        PaletteEntry::Command(EditorCommand::SetKittyMode(KittyMode::Auto))
            if !config.has_auto_kitty
    )
}

pub(crate) fn command_badge(
    entry: PaletteEntry,
    config: &ConfigSnapshot,
) -> Option<String> {
    match entry {
        PaletteEntry::Command(EditorCommand::ToggleCentered) => {
            Some(if config.centered { "on" } else { "off" }.into())
        }
        PaletteEntry::Prompt(ValuePromptKind::LineWrap) => {
            Some(format!("{} cols", config.line_wrap))
        }
        PaletteEntry::Command(EditorCommand::ToggleFormatOnSave) => {
            Some(if config.format_on_save { "on" } else { "off" }.into())
        }
        PaletteEntry::Prompt(ValuePromptKind::FormatWidth)
        | PaletteEntry::Command(EditorCommand::FormatDocument) => {
            Some(format!("{} cols", config.format_width))
        }
        PaletteEntry::Command(EditorCommand::ToggleSpellcheck) => {
            Some(if config.spellcheck { "on" } else { "off" }.into())
        }
        PaletteEntry::Prompt(ValuePromptKind::SpellLang) => Some(
            config
                .spell_lang
                .clone()
                .unwrap_or_else(|| "auto".to_owned()),
        ),
        PaletteEntry::Command(EditorCommand::SetKittyMode(mode)) => {
            (config.kitty_mode == mode).then(|| "current".into())
        }
        PaletteEntry::Prompt(ValuePromptKind::Theme) => Some(config.theme_name.clone()),
        PaletteEntry::Command(EditorCommand::ToggleThemeBackground) => {
            Some(if config.theme_background { "on" } else { "off" }.into())
        }
        PaletteEntry::Command(EditorCommand::ToggleSidebar) => {
            Some(if config.sidebar { "on" } else { "off" }.into())
        }
        PaletteEntry::Command(EditorCommand::ToggleSidebarLineNumbers) => Some(
            if config.sidebar_line_numbers {
                "on"
            } else {
                "off"
            }
            .into(),
        ),
        PaletteEntry::Command(EditorCommand::ToggleSidebarDiff) => {
            Some(if config.sidebar_diff { "on" } else { "off" }.into())
        }
        PaletteEntry::Command(EditorCommand::ToggleScrollbar) => {
            Some(if config.scrollbar { "on" } else { "off" }.into())
        }
        _ => None,
    }
}

/// Filters and ranks available commands against `query` using `nucleo-matcher`.
pub(crate) fn filter_commands(
    query: &str,
    config: &ConfigSnapshot,
) -> Vec<FilteredCommand> {
    let available = COMMANDS
        .iter()
        .enumerate()
        .filter(|(_, spec)| is_command_available(spec.entry, config));
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return available
            .map(|(_, spec)| FilteredCommand {
                entry: spec.entry,
                title: spec.title,
                shortcut: spec.shortcut,
                badge: command_badge(spec.entry, config),
                match_indices: Vec::new(),
            })
            .collect();
    }

    let mut matcher = Matcher::new(MatcherConfig::DEFAULT);
    let pattern = Pattern::parse(trimmed, CaseMatching::Smart, Normalization::Smart);
    let mut title_buf = Vec::new();
    let mut search_buf = Vec::new();
    let mut raw_indices = Vec::new();
    let mut scored: Vec<(u32, usize, FilteredCommand)> = Vec::new();

    for (order, spec) in available {
        let badge = command_badge(spec.entry, config);
        title_buf.clear();
        raw_indices.clear();
        let title_haystack = Utf32Str::new(spec.title, &mut title_buf);
        if let Some(score) = pattern.indices(title_haystack, &mut matcher, &mut raw_indices) {
            let match_indices = normalize_indices(&raw_indices, spec.title.chars().count());
            // Prefer direct matches against the visible command title over
            // keyword-only matches.
            scored.push((
                score.saturating_add(100),
                order,
                FilteredCommand {
                    entry: spec.entry,
                    title: spec.title,
                    shortcut: spec.shortcut,
                    badge,
                    match_indices,
                },
            ));
            continue;
        }

        let badge_text = badge.as_deref().unwrap_or("");
        let combined = format!(
            "{} {} {} {}",
            spec.title, spec.keywords, spec.shortcut, badge_text
        );
        search_buf.clear();
        raw_indices.clear();
        let combined_haystack = Utf32Str::new(&combined, &mut search_buf);
        if let Some(score) = pattern.indices(combined_haystack, &mut matcher, &mut raw_indices) {
            let match_indices = normalize_indices(&raw_indices, spec.title.chars().count());
            scored.push((
                score,
                order,
                FilteredCommand {
                    entry: spec.entry,
                    title: spec.title,
                    shortcut: spec.shortcut,
                    badge,
                    match_indices,
                },
            ));
        }
    }

    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, _, item)| item).collect()
}

fn normalize_indices(
    raw: &[u32],
    title_char_len: usize,
) -> Vec<usize> {
    let mut out: Vec<usize> = raw
        .iter()
        .filter_map(|&idx| usize::try_from(idx).ok())
        .filter(|&idx| idx < title_char_len)
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::COMMANDS;
    use super::EditorCommand;
    use super::PaletteEntry;

    #[test]
    fn next_and_prev_tab_shortcuts_use_ctrl_pgdn_and_ctrl_pgup() {
        let next = COMMANDS
            .iter()
            .find(|spec| spec.entry == PaletteEntry::Command(EditorCommand::NextTab))
            .expect("NextTab command");
        let prev = COMMANDS
            .iter()
            .find(|spec| spec.entry == PaletteEntry::Command(EditorCommand::PrevTab))
            .expect("PrevTab command");
        assert_eq!(next.shortcut, "Ctrl-PgDn");
        assert_eq!(prev.shortcut, "Ctrl-PgUp");
    }
}
