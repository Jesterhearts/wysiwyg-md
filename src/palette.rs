use std::num::NonZeroU16;
use std::ops::Range;

use crate::line_input::LineInput;
use crate::style::Rect;
use crate::terminal::event::KeyCode;
use crate::terminal::event::KeyEvent;
use crate::terminal::event::KeyModifiers;

mod commands;

#[cfg(test)]
pub use commands::COMMANDS;
pub use commands::ConfigSnapshot;
pub use commands::EditorCommand;
pub use commands::FilteredCommand;
pub use commands::PaletteEntry;
pub use commands::ValuePromptKind;
use commands::filter_commands;
use commands::visible_command_count;

const MAX_INPUT_BYTES: usize = 256;
const MAX_VISIBLE_COMMANDS: usize = 12;
const MAX_PALETTE_WIDTH: u16 = 68;
const MIN_PALETTE_WIDTH: u16 = 24;
const MIN_PALETTE_HEIGHT: u16 = 5;

/// Result of handling an input event while the command palette is open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaletteOutcome {
    Stay,
    Closed,
    Run(EditorCommand),
    SetLineWrap(NonZeroU16),
    SetFormatWidth(NonZeroU16),
    FormatToWidth(NonZeroU16),
    /// Submitted a spellcheck language value. The editor validates and loads
    /// the dictionary before either closing the palette or showing an inline
    /// error via [`CommandPalette::set_error`].
    SubmitSpellLang(Option<String>),
    /// Submitted a Helix theme name or path. The editor validates and loads
    /// the theme before either closing the palette or showing an inline error
    /// via [`CommandPalette::set_error`].
    SubmitTheme(Option<String>),
    Copy,
    Cut,
    Paste,
}

/// Key dispatch result for [`CommandPalette::handle_key`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaletteKey {
    Handled(PaletteOutcome),
    PassThrough,
}

/// Renderable snapshot of an active text input inside the command palette.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaletteInputView {
    pub prompt: &'static str,
    pub text: String,
    pub cursor: usize,
    pub selected: Range<usize>,
}

/// Renderable body of the active command palette mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaletteBodyView {
    Commands {
        input: PaletteInputView,
        items: Vec<FilteredCommand>,
        scroll: usize,
        selected: usize,
        total: usize,
        all_count: usize,
    },
    ValuePrompt {
        input: PaletteInputView,
        hint: &'static str,
        error: Option<String>,
    },
}

/// Renderable snapshot of an open command palette popup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaletteView {
    pub rect: Rect,
    pub title: &'static str,
    pub footer_hint: &'static str,
    pub footer_error: Option<String>,
    pub body: PaletteBodyView,
}

impl PaletteView {
    /// Returns the absolute item index at `(column, row)` inside the palette
    /// list, if the point lands on a selectable row.
    pub fn item_at(
        &self,
        column: u16,
        row: u16,
    ) -> Option<usize> {
        if self.rect.width < 3 || self.rect.height < 5 {
            return None;
        }
        let inner_left = self.rect.x + 1;
        let inner_right = self.rect.x + self.rect.width - 1;
        let inner_bottom = self.rect.y + self.rect.height - 1;
        if column < inner_left || column >= inner_right || row >= inner_bottom {
            return None;
        }
        let PaletteBodyView::Commands { items, scroll, .. } = &self.body else {
            return None;
        };
        // Layout: y+0 top border, y+1 input, y+2 separator, y+3.. list.
        let list_top = self.rect.y.saturating_add(3);
        if row < list_top {
            return None;
        }
        let rel = usize::from(row - list_top);
        (rel < items.len()).then_some(scroll + rel)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum PaletteState {
    #[default]
    Closed,
    Commands {
        input: LineInput,
        items: Vec<FilteredCommand>,
        selected: usize,
        scroll: usize,
        error: Option<String>,
        config: ConfigSnapshot,
    },
    ValuePrompt {
        kind: ValuePromptKind,
        input: LineInput,
        error: Option<String>,
        config: ConfigSnapshot,
    },
}

/// Concrete state machine for the Ctrl-P command palette.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommandPalette {
    state: PaletteState,
}

impl CommandPalette {
    pub fn can_display(
        screen_width: u16,
        screen_height: u16,
    ) -> bool {
        screen_width >= MIN_PALETTE_WIDTH && screen_height >= MIN_PALETTE_HEIGHT
    }

    pub fn is_open(&self) -> bool {
        !matches!(self.state, PaletteState::Closed)
    }

    pub fn open(
        &mut self,
        config: ConfigSnapshot,
    ) {
        let items = filter_commands("", &config);
        self.state = PaletteState::Commands {
            input: LineInput::new(MAX_INPUT_BYTES),
            items,
            selected: 0,
            scroll: 0,
            error: None,
            config,
        };
    }

    pub fn close(&mut self) {
        self.state = PaletteState::Closed;
    }

    /// Surfaces an inline error message inside the palette so failures remain
    /// visible even when the popup covers the bottom status row on 5-row
    /// terminals.
    pub fn set_error(
        &mut self,
        message: String,
    ) {
        match &mut self.state {
            PaletteState::Commands { error, .. } | PaletteState::ValuePrompt { error, .. } => {
                *error = Some(message);
            }
            PaletteState::Closed => {}
        }
    }

    pub fn selected_text(&self) -> Option<&str> {
        match &self.state {
            PaletteState::Commands { input, .. } | PaletteState::ValuePrompt { input, .. } => {
                input.selected_text()
            }
            PaletteState::Closed => None,
        }
    }

    pub fn cut_selected(&mut self) -> Option<String> {
        match &mut self.state {
            PaletteState::Commands {
                input,
                items,
                selected,
                scroll,
                error,
                config,
            } => {
                let cut = input.cut_selected()?;
                *items = filter_commands(input.text(), config);
                *selected = 0;
                *scroll = 0;
                *error = None;
                Some(cut)
            }
            PaletteState::ValuePrompt { input, error, .. } => {
                let cut = input.cut_selected()?;
                *error = None;
                Some(cut)
            }
            PaletteState::Closed => None,
        }
    }

    pub fn paste(
        &mut self,
        value: &str,
    ) {
        match &mut self.state {
            PaletteState::Commands {
                input,
                items,
                selected,
                scroll,
                error,
                config,
            } => {
                *error = None;
                if input.paste(value, false) {
                    *items = filter_commands(input.text(), config);
                    *selected = 0;
                    *scroll = 0;
                }
            }
            PaletteState::ValuePrompt { input, error, .. } => {
                if input.paste(value, false) {
                    *error = None;
                }
            }
            PaletteState::Closed => {}
        }
    }

    /// Computes centered popup geometry and visible rows for the current state.
    pub fn view(
        &self,
        screen_width: u16,
        screen_height: u16,
    ) -> Option<PaletteView> {
        if !self.is_open() || !Self::can_display(screen_width, screen_height) {
            return None;
        }
        let width = screen_width
            .saturating_sub(4)
            .clamp(MIN_PALETTE_WIDTH.min(screen_width), MAX_PALETTE_WIDTH)
            .min(screen_width);
        let max_height = screen_height
            .saturating_sub(2)
            .max(MIN_PALETTE_HEIGHT)
            .min(screen_height);
        // Anchor vertical placement using the full palette height so typing to
        // narrow results does not jump the input row up and down.
        let anchor_height = u16::try_from(MAX_VISIBLE_COMMANDS + 4)
            .unwrap_or(max_height)
            .min(max_height);

        match &self.state {
            PaletteState::Commands {
                input,
                items,
                selected,
                scroll,
                error,
                config,
            } => {
                let max_list_rows = usize::from(max_height.saturating_sub(4)).max(1);
                let visible_rows = items
                    .len()
                    .clamp(1, MAX_VISIBLE_COMMANDS)
                    .min(max_list_rows);
                let height = u16::try_from(visible_rows + 4)
                    .unwrap_or(max_height)
                    .min(screen_height);
                let rect = anchored_rect(screen_width, screen_height, width, height, anchor_height);
                let actual_visible = usize::from(height.saturating_sub(4)).max(1);
                let clamped_selected = if items.is_empty() {
                    0
                } else {
                    (*selected).min(items.len() - 1)
                };
                let clamped_scroll =
                    clamp_scroll(*scroll, clamped_selected, items.len(), actual_visible);
                let end = clamped_scroll
                    .saturating_add(actual_visible)
                    .min(items.len());
                Some(PaletteView {
                    rect,
                    title: "Command Palette",
                    footer_hint: "Enter Run  Up/Down Move  Esc Close",
                    footer_error: error.clone(),
                    body: PaletteBodyView::Commands {
                        input: PaletteInputView {
                            prompt: "> ",
                            text: input.text().to_owned(),
                            cursor: input.cursor(),
                            selected: input.selected_range(),
                        },
                        items: items[clamped_scroll..end].to_vec(),
                        scroll: clamped_scroll,
                        selected: clamped_selected.saturating_sub(clamped_scroll),
                        total: items.len(),
                        all_count: visible_command_count(config),
                    },
                })
            }
            PaletteState::ValuePrompt {
                kind, input, error, ..
            } => {
                let desired_height: u16 = if error.is_some() { 6 } else { 5 };
                let height = desired_height.min(screen_height);
                let rect = anchored_rect(screen_width, screen_height, width, height, anchor_height);
                Some(PaletteView {
                    rect,
                    title: kind.title(),
                    footer_hint: "Enter Apply  Esc Back",
                    footer_error: None,
                    body: PaletteBodyView::ValuePrompt {
                        input: PaletteInputView {
                            prompt: kind.prompt(),
                            text: input.text().to_owned(),
                            cursor: input.cursor(),
                            selected: input.selected_range(),
                        },
                        hint: kind.hint(),
                        error: error.clone(),
                    },
                })
            }
            PaletteState::Closed => None,
        }
    }

    pub fn handle_key(
        &mut self,
        key: KeyEvent,
        screen_height: u16,
    ) -> PaletteKey {
        if !self.is_open() {
            return PaletteKey::PassThrough;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);

        if ctrl && !alt && matches!(key.code, KeyCode::Char('q' | 'Q')) {
            self.close();
            return PaletteKey::PassThrough;
        }
        if !ctrl && !alt && key.code == KeyCode::F(1) {
            self.close();
            return PaletteKey::PassThrough;
        }
        if ctrl && !alt && matches!(key.code, KeyCode::Char('p' | 'P')) {
            self.close();
            return PaletteKey::Handled(PaletteOutcome::Closed);
        }

        match &self.state {
            PaletteState::Commands { .. } => self.handle_commands_key(key, screen_height),
            PaletteState::ValuePrompt { .. } => self.handle_value_key(key),
            PaletteState::Closed => PaletteKey::PassThrough,
        }
    }

    /// Moves the palette selection by `delta` rows in response to mouse wheel
    /// input and keeps the selected row visible.
    pub fn scroll_by(
        &mut self,
        delta: i32,
        screen_height: u16,
    ) -> bool {
        let step = usize::try_from(delta.unsigned_abs()).unwrap_or(usize::MAX);
        let PaletteState::Commands {
            items,
            selected,
            scroll,
            error,
            ..
        } = &mut self.state
        else {
            return false;
        };
        *error = None;
        if items.is_empty() || step == 0 {
            return false;
        }
        let last = items.len() - 1;
        *selected = if delta < 0 {
            selected.saturating_sub(step)
        } else {
            selected.saturating_add(step).min(last)
        };
        let visible = command_visible_capacity(items.len(), screen_height);
        *scroll = clamp_scroll(*scroll, *selected, items.len(), visible);
        true
    }

    /// Activates the row at `index` (from [`PaletteView::item_at`]).
    pub fn activate_index(
        &mut self,
        index: usize,
    ) -> PaletteOutcome {
        let PaletteState::Commands {
            items, selected, ..
        } = &mut self.state
        else {
            return PaletteOutcome::Stay;
        };
        if index >= items.len() {
            return PaletteOutcome::Stay;
        }
        *selected = index;
        self.activate_selected_command()
    }

    fn handle_commands_key(
        &mut self,
        key: KeyEvent,
        screen_height: u16,
    ) -> PaletteKey {
        if let PaletteState::Commands { error, .. } = &mut self.state {
            *error = None;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if alt {
            return PaletteKey::Handled(PaletteOutcome::Stay);
        }
        match key.code {
            KeyCode::Esc => {
                self.close();
                PaletteKey::Handled(PaletteOutcome::Closed)
            }
            KeyCode::Char('c' | 'C') if ctrl => PaletteKey::Handled(PaletteOutcome::Copy),
            KeyCode::Char('x' | 'X') if ctrl => PaletteKey::Handled(PaletteOutcome::Cut),
            KeyCode::Char('v' | 'V') if ctrl => PaletteKey::Handled(PaletteOutcome::Paste),
            KeyCode::Up if !ctrl => {
                self.step_command(-1, screen_height);
                PaletteKey::Handled(PaletteOutcome::Stay)
            }
            KeyCode::Down if !ctrl => {
                self.step_command(1, screen_height);
                PaletteKey::Handled(PaletteOutcome::Stay)
            }
            KeyCode::Tab if !ctrl => {
                let delta = if shift { -1 } else { 1 };
                self.step_command(delta, screen_height);
                PaletteKey::Handled(PaletteOutcome::Stay)
            }
            KeyCode::BackTab if !ctrl => {
                self.step_command(-1, screen_height);
                PaletteKey::Handled(PaletteOutcome::Stay)
            }
            KeyCode::PageUp if !ctrl => {
                let step = self.command_page_step(screen_height);
                self.step_command(-step, screen_height);
                PaletteKey::Handled(PaletteOutcome::Stay)
            }
            KeyCode::PageDown if !ctrl => {
                let step = self.command_page_step(screen_height);
                self.step_command(step, screen_height);
                PaletteKey::Handled(PaletteOutcome::Stay)
            }
            KeyCode::Enter if !ctrl => {
                let outcome = self.activate_selected_command();
                PaletteKey::Handled(outcome)
            }
            _ => {
                if let PaletteState::Commands {
                    input,
                    items,
                    selected,
                    scroll,
                    config,
                    ..
                } = &mut self.state
                    && let Some(true) = input.handle_edit_key(key)
                {
                    *items = filter_commands(input.text(), config);
                    *selected = 0;
                    *scroll = 0;
                }
                PaletteKey::Handled(PaletteOutcome::Stay)
            }
        }
    }

    fn handle_value_key(
        &mut self,
        key: KeyEvent,
    ) -> PaletteKey {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if alt {
            return PaletteKey::Handled(PaletteOutcome::Stay);
        }
        match key.code {
            KeyCode::Esc => {
                self.return_to_commands();
                PaletteKey::Handled(PaletteOutcome::Stay)
            }
            KeyCode::Char('c' | 'C') if ctrl => {
                if let PaletteState::ValuePrompt { error, .. } = &mut self.state {
                    *error = None;
                }
                PaletteKey::Handled(PaletteOutcome::Copy)
            }
            KeyCode::Char('x' | 'X') if ctrl => {
                if let PaletteState::ValuePrompt { error, .. } = &mut self.state {
                    *error = None;
                }
                PaletteKey::Handled(PaletteOutcome::Cut)
            }
            KeyCode::Char('v' | 'V') if ctrl => {
                if let PaletteState::ValuePrompt { error, .. } = &mut self.state {
                    *error = None;
                }
                PaletteKey::Handled(PaletteOutcome::Paste)
            }
            KeyCode::Enter if !ctrl => {
                let outcome = self.submit_value();
                PaletteKey::Handled(outcome)
            }
            _ => {
                if let PaletteState::ValuePrompt { input, error, .. } = &mut self.state
                    && let Some(true) = input.handle_edit_key(key)
                {
                    *error = None;
                }
                PaletteKey::Handled(PaletteOutcome::Stay)
            }
        }
    }

    fn return_to_commands(&mut self) {
        let config = match std::mem::take(&mut self.state) {
            PaletteState::ValuePrompt { config, .. } => config,
            other => {
                self.state = other;
                return;
            }
        };
        self.open(config);
    }

    fn command_page_step(
        &self,
        screen_height: u16,
    ) -> isize {
        let PaletteState::Commands { items, .. } = &self.state else {
            return 1;
        };
        let visible = command_visible_capacity(items.len(), screen_height);
        isize::try_from(visible.saturating_sub(1).max(1)).unwrap_or(1)
    }

    fn step_command(
        &mut self,
        delta: isize,
        screen_height: u16,
    ) {
        let PaletteState::Commands {
            items,
            selected,
            scroll,
            ..
        } = &mut self.state
        else {
            return;
        };
        if items.is_empty() {
            return;
        }
        let len = items.len();
        if delta == -1 {
            *selected = if *selected == 0 {
                len - 1
            } else {
                *selected - 1
            };
        } else if delta == 1 {
            *selected = (*selected + 1) % len;
        } else if delta < 0 {
            let step = delta.unsigned_abs();
            *selected = selected.saturating_sub(step);
        } else {
            let step = delta as usize;
            *selected = selected.saturating_add(step).min(len - 1);
        }
        let visible = command_visible_capacity(len, screen_height);
        *scroll = clamp_scroll(*scroll, *selected, len, visible);
    }

    fn activate_selected_command(&mut self) -> PaletteOutcome {
        let PaletteState::Commands {
            items,
            selected,
            config,
            ..
        } = &self.state
        else {
            return PaletteOutcome::Closed;
        };
        let Some(item) = items.get(*selected) else {
            return PaletteOutcome::Stay;
        };
        let entry = item.entry;
        let config = config.clone();
        match entry {
            PaletteEntry::Prompt(kind) => {
                let initial = kind.initial_value(&config);
                self.state = PaletteState::ValuePrompt {
                    kind,
                    input: LineInput::with_text(MAX_INPUT_BYTES, &initial, true),
                    error: None,
                    config,
                };
                PaletteOutcome::Stay
            }
            PaletteEntry::Command(cmd) => {
                self.close();
                PaletteOutcome::Run(cmd)
            }
        }
    }

    fn submit_value(&mut self) -> PaletteOutcome {
        let PaletteState::ValuePrompt {
            kind, input, error, ..
        } = &mut self.state
        else {
            return PaletteOutcome::Closed;
        };
        let raw = input.text().trim();
        match *kind {
            ValuePromptKind::LineWrap => match raw.parse::<NonZeroU16>() {
                Ok(width) => {
                    self.close();
                    PaletteOutcome::SetLineWrap(width)
                }
                Err(_) => {
                    *error = Some(format!(
                        "Invalid width '{raw}': enter an integer from 1 to {}",
                        u16::MAX
                    ));
                    PaletteOutcome::Stay
                }
            },
            ValuePromptKind::FormatWidth => match raw.parse::<NonZeroU16>() {
                Ok(width) => {
                    self.close();
                    PaletteOutcome::SetFormatWidth(width)
                }
                Err(_) => {
                    *error = Some(format!(
                        "Invalid width '{raw}': enter an integer from 1 to {}",
                        u16::MAX
                    ));
                    PaletteOutcome::Stay
                }
            },
            ValuePromptKind::FormatToWidth => match raw.parse::<NonZeroU16>() {
                Ok(width) => {
                    self.close();
                    PaletteOutcome::FormatToWidth(width)
                }
                Err(_) => {
                    *error = Some(format!(
                        "Invalid width '{raw}': enter an integer from 1 to {}",
                        u16::MAX
                    ));
                    PaletteOutcome::Stay
                }
            },
            ValuePromptKind::SpellLang => {
                let lang = (!raw.is_empty()).then(|| raw.to_owned());
                PaletteOutcome::SubmitSpellLang(lang)
            }
            ValuePromptKind::Theme => {
                let spec = (!raw.is_empty()).then(|| raw.to_owned());
                PaletteOutcome::SubmitTheme(spec)
            }
        }
    }
}

fn anchored_rect(
    screen_width: u16,
    screen_height: u16,
    width: u16,
    height: u16,
    anchor_height: u16,
) -> Rect {
    let x = screen_width.saturating_sub(width) / 2;
    let preferred_y = if screen_height > anchor_height + 2 {
        (screen_height.saturating_sub(anchor_height) / 4).max(1)
    } else {
        screen_height.saturating_sub(anchor_height) / 2
    };
    let y = preferred_y.min(screen_height.saturating_sub(height));
    Rect::new(x, y, width, height)
}

fn command_visible_capacity(
    total_items: usize,
    screen_height: u16,
) -> usize {
    let max_height = screen_height
        .saturating_sub(2)
        .max(MIN_PALETTE_HEIGHT)
        .min(screen_height);
    let max_list_rows = usize::from(max_height.saturating_sub(4)).max(1);
    total_items
        .clamp(1, MAX_VISIBLE_COMMANDS)
        .min(max_list_rows)
}

fn clamp_scroll(
    scroll: usize,
    selected: usize,
    total: usize,
    visible: usize,
) -> usize {
    if visible == 0 || total <= visible {
        return 0;
    }
    let max_scroll = total - visible;
    let mut clamped = scroll.min(max_scroll);
    if selected < clamped {
        clamped = selected;
    } else if selected >= clamped + visible {
        clamped = selected + 1 - visible;
    }
    clamped.min(max_scroll)
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU16;

    use super::CommandPalette;
    use super::ConfigSnapshot;
    use super::EditorCommand;
    use super::PaletteBodyView;
    use super::PaletteEntry;
    use super::PaletteKey;
    use super::PaletteOutcome;
    use super::ValuePromptKind;
    use crate::config::KittyMode;
    use crate::terminal::event::KeyCode;
    use crate::terminal::event::KeyEvent;
    use crate::terminal::event::KeyModifiers;

    fn sample_config() -> ConfigSnapshot {
        ConfigSnapshot {
            centered: false,
            line_wrap: NonZeroU16::new(80).unwrap(),
            spellcheck: true,
            spell_lang: None,
            kitty_mode: KittyMode::Auto,
            has_auto_kitty: true,
            format_on_save: false,
            format_width: NonZeroU16::new(100).unwrap(),
            theme_name: "default".into(),
            theme_background: true,
            sidebar: true,
            sidebar_line_numbers: true,
            sidebar_diff: true,
            scrollbar: true,
        }
    }

    fn key(
        code: KeyCode,
        modifiers: KeyModifiers,
    ) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn fuzzy_filtering_matches_titles_and_keywords_and_executes_commands() {
        let mut palette = CommandPalette::default();
        palette.open(sample_config());
        assert!(palette.is_open());

        let initial_y = palette.view(80, 24).unwrap().rect.y;

        // Type "wrp" -> fuzzy matches "Config: Line Wrap Width" while keeping
        // the popup top edge stationary.
        for ch in "wrp".chars() {
            assert_eq!(
                palette.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE), 24),
                PaletteKey::Handled(PaletteOutcome::Stay)
            );
        }
        let view = palette.view(80, 24).unwrap();
        assert_eq!(view.rect.y, initial_y);
        let PaletteBodyView::Commands { items, .. } = &view.body else {
            panic!("expected commands body");
        };
        assert_eq!(
            items[0].entry,
            PaletteEntry::Prompt(ValuePromptKind::LineWrap)
        );
        assert!(!items[0].match_indices.is_empty());

        // Enter transitions into the line-wrap value prompt with "80" selected.
        assert_eq!(
            palette.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), 24),
            PaletteKey::Handled(PaletteOutcome::Stay)
        );
        let prompt_view = palette.view(80, 24).unwrap();
        let PaletteBodyView::ValuePrompt { input, error, .. } = &prompt_view.body else {
            panic!("expected value prompt");
        };
        assert_eq!(input.text, "80");
        assert_eq!(input.selected, 0..2);
        assert_eq!(error, &None);

        // Invalid input ("0") keeps the prompt open with an error message.
        palette.handle_key(key(KeyCode::Char('0'), KeyModifiers::NONE), 24);
        assert_eq!(
            palette.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), 24),
            PaletteKey::Handled(PaletteOutcome::Stay)
        );
        let err_view = palette.view(80, 24).unwrap();
        let PaletteBodyView::ValuePrompt { error, .. } = &err_view.body else {
            panic!("expected value prompt");
        };
        assert!(
            error
                .as_deref()
                .is_some_and(|e| e.contains("Invalid width"))
        );

        // Typing a valid width clears the error and submits cleanly.
        palette.handle_key(key(KeyCode::Backspace, KeyModifiers::NONE), 24);
        palette.paste("72");
        assert_eq!(
            palette.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), 24),
            PaletteKey::Handled(PaletteOutcome::SetLineWrap(NonZeroU16::new(72).unwrap()))
        );
        assert!(!palette.is_open());
    }

    #[test]
    fn kitty_mode_commands_hide_auto_when_unprobed_and_apply_in_one_step() {
        let mut cfg = sample_config();
        cfg.has_auto_kitty = false;
        cfg.kitty_mode = KittyMode::Off;

        let mut palette = CommandPalette::default();
        palette.open(cfg);
        palette.paste("kitty mode");
        let view = palette.view(80, 24).unwrap();
        let PaletteBodyView::Commands { items, .. } = &view.body else {
            panic!("expected commands body");
        };
        assert!(items.iter().all(|item| {
            item.entry != PaletteEntry::Command(EditorCommand::SetKittyMode(KittyMode::Auto))
        }));

        // Searching "plain" selects Off (Plain) and runs directly in one step.
        palette.handle_key(key(KeyCode::Char('u'), KeyModifiers::CONTROL), 24);
        palette.paste("plain");
        let plain_view = palette.view(80, 24).unwrap();
        let PaletteBodyView::Commands { items, .. } = &plain_view.body else {
            panic!("expected commands body");
        };
        assert_eq!(
            items[0].entry,
            PaletteEntry::Command(EditorCommand::SetKittyMode(KittyMode::Off))
        );
        assert_eq!(items[0].badge.as_deref(), Some("current"));
        assert_eq!(
            palette.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), 24),
            PaletteKey::Handled(PaletteOutcome::Run(EditorCommand::SetKittyMode(
                KittyMode::Off
            )))
        );
        assert!(!palette.is_open());
    }

    #[test]
    fn esc_in_subprompt_returns_to_commands_and_ctrl_p_or_ctrl_q_closes() {
        let mut palette = CommandPalette::default();
        palette.open(sample_config());
        palette.paste("spellcheck lang");
        palette.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), 24);
        assert!(matches!(
            palette.view(80, 24).unwrap().body,
            PaletteBodyView::ValuePrompt { .. }
        ));

        // Esc in value prompt returns to the command list.
        assert_eq!(
            palette.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), 24),
            PaletteKey::Handled(PaletteOutcome::Stay)
        );
        assert!(matches!(
            palette.view(80, 24).unwrap().body,
            PaletteBodyView::Commands { .. }
        ));

        // Ctrl-P closes immediately.
        assert_eq!(
            palette.handle_key(key(KeyCode::Char('p'), KeyModifiers::CONTROL), 24),
            PaletteKey::Handled(PaletteOutcome::Closed)
        );
        assert!(!palette.is_open());

        // F1 from either command list or value prompt closes palette and
        // passes through to open help.
        palette.open(sample_config());
        assert_eq!(
            palette.handle_key(key(KeyCode::F(1), KeyModifiers::NONE), 24),
            PaletteKey::PassThrough
        );
        assert!(!palette.is_open());

        palette.open(sample_config());
        palette.paste("line wrap");
        palette.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), 24);
        assert!(matches!(
            palette.view(80, 24).unwrap().body,
            PaletteBodyView::ValuePrompt { .. }
        ));
        assert_eq!(
            palette.handle_key(key(KeyCode::F(1), KeyModifiers::NONE), 24),
            PaletteKey::PassThrough
        );
        assert!(!palette.is_open());

        // Ctrl-Q closes and passes through to the editor.
        palette.open(sample_config());
        assert_eq!(
            palette.handle_key(key(KeyCode::Char('q'), KeyModifiers::CONTROL), 24),
            PaletteKey::PassThrough
        );
        assert!(!palette.is_open());
    }

    #[test]
    fn editor_ctrl_p_updates_session_config_runs_commands_and_preserves_scroll() {
        use std::time::Instant;

        use crate::config::ProseConfig;
        use crate::document::Document;
        use crate::editor::Editor;
        use crate::spell::SpellChecker;
        use crate::spell::SpellConfig;
        use crate::tabs::Tab;
        use crate::terminal::TerminalCapabilities;
        use crate::terminal::TerminalTheme;
        use crate::terminal::event::Event;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let now = Instant::now();
        let body = (0..30)
            .map(|i| format!("Paragraph line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let auto_caps = TerminalCapabilities {
            sizing: true,
            explicit_width: true,
            graphics: false,
            curly_underlines: true,
            theme: TerminalTheme::Light,
        };
        let spell = SpellChecker::lazy(SpellConfig {
            enabled: false,
            lang: None,
            personal_dict_path: None,
        });
        let mut editor = Editor::with_session_config(
            vec![
                Tab::new("one.md".into(), Document::new(body)),
                Tab::new("two.md".into(), Document::new("second file".into())),
            ],
            auto_caps,
            KittyMode::Auto,
            Some(auto_caps),
            spell,
            ProseConfig::default(),
            crate::config::FormatConfig::default(),
            crate::config::SidebarConfig::disabled(),
            false,
            crate::theme::Theme::default_ansi(),
            crate::cache::CacheStore::disabled(),
        );
        assert!(editor.status().contains("^P Commands"));

        // Scroll down so follow is false.
        for _ in 0..3 {
            editor.send(
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::ScrollDown,
                    column: 0,
                    row: 2,
                    modifiers: KeyModifiers::NONE,
                }),
                80,
                14,
                now,
            );
        }
        assert!(editor.scrolled);
        assert!(!editor.follow);
        let top_before = editor.tabs[0].top;

        // Ctrl-P opens the command palette without snapping scroll.
        assert!(!editor.send(
            Event::Key(key(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            80,
            14,
            now,
        ));
        assert!(editor.palette.is_open());
        assert!(editor.scrolled);
        assert!(!editor.follow);

        // Resize while palette is open keeps palette open and preserves scroll.
        editor.send(Event::resize(90, 18), 80, 14, now);
        assert!(editor.palette.is_open());
        assert!(editor.scrolled);

        // Clicking outside dismisses palette and absorbs release without
        // moving cursor or scroll.
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            80,
            14,
            now,
        );
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            80,
            14,
            now,
        );
        assert!(!editor.palette.is_open());
        assert!(editor.scrolled);
        assert!(!editor.follow);
        assert_eq!(editor.tabs[0].top, top_before);

        // Toggle centered mode via Ctrl-P -> "centered" -> Enter.
        editor.send(
            Event::Key(key(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            80,
            14,
            now,
        );
        editor.send(Event::Paste("centered".into()), 80, 14, now);
        editor.send(
            Event::Key(key(KeyCode::Enter, KeyModifiers::NONE)),
            80,
            14,
            now,
        );
        assert!(!editor.palette.is_open());
        assert!(editor.prose.centered);
        assert!(editor.scrolled);

        // Set line_wrap to 64 via Ctrl-P -> "line wrap" -> Enter -> "64" ->
        // Enter.
        editor.send(
            Event::Key(key(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            80,
            14,
            now,
        );
        editor.send(Event::Paste("line wrap".into()), 80, 14, now);
        editor.send(
            Event::Key(key(KeyCode::Enter, KeyModifiers::NONE)),
            80,
            14,
            now,
        );
        editor.send(Event::Paste("64".into()), 80, 14, now);
        editor.send(
            Event::Key(key(KeyCode::Enter, KeyModifiers::NONE)),
            80,
            14,
            now,
        );
        assert!(!editor.palette.is_open());
        assert_eq!(editor.prose.line_wrap.get(), 64);
        assert!(editor.status().contains("64"));

        // Invalid spellcheck language shows an inline error inside the prompt
        // instead of closing the palette.
        editor.send(
            Event::Key(key(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            80,
            14,
            now,
        );
        editor.send(Event::Paste("spellcheck lang".into()), 80, 14, now);
        editor.send(
            Event::Key(key(KeyCode::Enter, KeyModifiers::NONE)),
            80,
            14,
            now,
        );
        editor.send(Event::Paste("zz_NONEXISTENT_99".into()), 80, 14, now);
        editor.send(
            Event::Key(key(KeyCode::Enter, KeyModifiers::NONE)),
            80,
            14,
            now,
        );
        assert!(editor.palette.is_open());
        let PaletteBodyView::ValuePrompt { error, .. } = editor.palette.view(80, 14).unwrap().body
        else {
            panic!("expected value prompt with inline error");
        };
        assert!(error.as_deref().is_some_and(|e| e.contains("not found")));

        // Clearing to blank resets language to auto and closes the palette.
        editor.send(
            Event::Key(key(KeyCode::Char('u'), KeyModifiers::CONTROL)),
            80,
            14,
            now,
        );
        editor.send(
            Event::Key(key(KeyCode::Enter, KeyModifiers::NONE)),
            80,
            14,
            now,
        );
        assert!(!editor.palette.is_open());
        assert_eq!(editor.spell.requested_lang(), None);

        // Set Kitty mode directly in one step: On, then Off (Plain), then Auto.
        editor.send(
            Event::Key(key(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            80,
            14,
            now,
        );
        editor.send(Event::Paste("kitty mode: on".into()), 80, 14, now);
        editor.send(
            Event::Key(key(KeyCode::Enter, KeyModifiers::NONE)),
            80,
            14,
            now,
        );
        assert_eq!(editor.kitty_mode, KittyMode::On);
        assert!(editor.kitty_graphics);
        assert_eq!(editor.theme, TerminalTheme::Light);

        editor.send(
            Event::Key(key(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            80,
            14,
            now,
        );
        editor.send(Event::Paste("plain".into()), 80, 14, now);
        editor.send(
            Event::Key(key(KeyCode::Enter, KeyModifiers::NONE)),
            80,
            14,
            now,
        );
        assert_eq!(editor.kitty_mode, KittyMode::Off);
        assert!(!editor.kitty);
        assert!(!editor.kitty_graphics);
        assert!(editor.pending_kitty_cleanup);

        editor.send(
            Event::Key(key(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            80,
            14,
            now,
        );
        editor.send(Event::Paste("kitty mode: auto".into()), 80, 14, now);
        editor.send(
            Event::Key(key(KeyCode::Enter, KeyModifiers::NONE)),
            80,
            14,
            now,
        );
        assert_eq!(editor.kitty_mode, KittyMode::Auto);
        assert!(editor.kitty);
        assert!(!editor.kitty_graphics);
        assert!(editor.curly_underlines);
        assert_eq!(editor.theme, TerminalTheme::Light);

        // Ctrl-PageDown and Ctrl-PageUp switch tabs cleanly.
        assert_eq!(editor.active, 0);
        editor.send(
            Event::Key(key(KeyCode::PageDown, KeyModifiers::CONTROL)),
            80,
            14,
            now,
        );
        assert_eq!(editor.active, 1);
        editor.send(
            Event::Key(key(KeyCode::PageUp, KeyModifiers::CONTROL)),
            80,
            14,
            now,
        );
        assert_eq!(editor.active, 0);

        // Ctrl-P from Find, Save As, and Help closes them and opens the
        // command palette.
        editor.send(
            Event::Key(key(KeyCode::Char('f'), KeyModifiers::CONTROL)),
            80,
            14,
            now,
        );
        assert!(editor.find.is_open());
        editor.send(
            Event::Key(key(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            80,
            14,
            now,
        );
        assert!(!editor.find.is_open());
        assert!(editor.palette.is_open());
        editor.send(
            Event::Key(key(KeyCode::Esc, KeyModifiers::NONE)),
            80,
            14,
            now,
        );

        editor.send(
            Event::Key(key(KeyCode::F(1), KeyModifiers::NONE)),
            80,
            14,
            now,
        );
        assert!(editor.help.is_open());
        editor.send(
            Event::Key(key(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            80,
            14,
            now,
        );
        assert!(!editor.help.is_open());
        assert!(editor.palette.is_open());

        // F1 while the palette is open closes the palette and opens help.
        editor.send(
            Event::Key(key(KeyCode::F(1), KeyModifiers::NONE)),
            80,
            14,
            now,
        );
        assert!(!editor.palette.is_open());
        assert!(editor.help.is_open());
        editor.send(
            Event::Key(key(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            80,
            14,
            now,
        );
        assert!(!editor.help.is_open());
        assert!(editor.palette.is_open());

        // Running a formatting command ("Format: Heading 2") edits the active
        // document.
        editor.send(Event::Paste("heading 2".into()), 80, 14, now);
        editor.send(
            Event::Key(key(KeyCode::Enter, KeyModifiers::NONE)),
            80,
            14,
            now,
        );
        assert!(!editor.palette.is_open());
        assert!(
            editor.tabs[0]
                .document
                .source()
                .starts_with("## Paragraph line 0")
        );

        // Running "App: Quit Editor" on a dirty document triggers quit
        // confirmation instead of exiting immediately.
        editor.send(
            Event::Key(key(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            80,
            14,
            now,
        );
        editor.send(Event::Paste("quit".into()), 80, 14, now);
        let quit = editor.send(
            Event::Key(key(KeyCode::Enter, KeyModifiers::NONE)),
            80,
            14,
            now,
        );
        assert!(!quit);
        assert_eq!(
            editor.confirm(),
            Some(crate::editor::ConfirmAction::QuitAll)
        );
    }

    #[test]
    fn palette_history_navigation_spelling_from_scrolled_view_and_tiny_terminal_guard() {
        use std::time::Instant;

        use crate::document::Document;
        use crate::editor::Editor;
        use crate::spell::SpellChecker;
        use crate::tabs::Tab;
        use crate::terminal::TerminalCapabilities;
        use crate::terminal::event::Event;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let now = Instant::now();

        // 1. Navigate Back from the command palette while scrolled restores
        //    cursor following so the jump destination stays visible.
        let long_doc = format!(
            "Helo world\n{}",
            (1..=400)
                .map(|i| format!("Line {i} ok"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let spell = SpellChecker::with_test_words(["hello", "world", "line", "ok"], None);
        let mut editor = Editor::with_spell(
            vec![Tab::new("long.md".into(), Document::new(long_doc))],
            TerminalCapabilities::PLAIN,
            spell,
        );
        editor.send(
            Event::Key(key(KeyCode::End, KeyModifiers::CONTROL)),
            80,
            14,
            now,
        );
        let eof = editor.tabs[0].selection.cursor;
        assert!(eof > 0);
        for _ in 0..3 {
            editor.send(
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::ScrollUp,
                    column: 0,
                    row: 1,
                    modifiers: KeyModifiers::NONE,
                }),
                80,
                14,
                now,
            );
        }
        assert!(editor.scrolled);
        assert!(!editor.follow);

        editor.send(
            Event::Key(key(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            80,
            14,
            now,
        );
        editor.send(Event::Paste("navigate back".into()), 80, 14, now);
        editor.send(
            Event::Key(key(KeyCode::Enter, KeyModifiers::NONE)),
            80,
            14,
            now,
        );
        assert!(!editor.palette.is_open());
        assert_eq!(editor.tabs[0].selection.cursor, 0);
        assert!(editor.follow);
        assert!(!editor.scrolled);

        // 2. Scroll far away from the caret at byte 0 ("Helo"), then run "Edit:
        //    Spelling Suggestions" via Ctrl-P.
        editor.tabs[0].top.offset = eof.saturating_sub(40);
        editor.follow = false;
        editor.scrolled = true;
        editor.send(
            Event::Key(key(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            80,
            14,
            now,
        );
        editor.send(Event::Paste("spelling suggestions".into()), 80, 14, now);
        editor.send(
            Event::Key(key(KeyCode::Enter, KeyModifiers::NONE)),
            80,
            14,
            now,
        );
        assert!(!editor.palette.is_open());
        assert!(editor.context_menu.is_spell_menu());
        assert!(editor.follow);
        assert!(!editor.scrolled);
        editor.send(
            Event::Key(key(KeyCode::Enter, KeyModifiers::NONE)),
            80,
            14,
            now,
        );
        assert!(editor.tabs[0].document.source().starts_with("Hello world"));

        // 3. Tiny terminals (< 24x5) refuse to open an invisible palette:
        //    Ctrl-P closes any active Open/Find/Help overlay and reports the
        //    size requirement in the regular status bar, and shrinking an
        //    already-open palette below 24x5 closes it while preserving manual
        //    scroll.
        editor.send(
            Event::Key(key(KeyCode::Char('o'), KeyModifiers::CONTROL)),
            20,
            4,
            now,
        );
        editor.send(Event::Paste("draft/notes".into()), 20, 4, now);
        assert!(editor.save_as.is_open());
        editor.send(
            Event::Key(key(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            20,
            4,
            now,
        );
        assert!(!editor.palette.is_open());
        assert!(!editor.save_as.is_open());
        assert!(editor.status().contains("24x5"));

        editor.follow = false;
        editor.scrolled = true;
        editor.send(
            Event::Key(key(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            80,
            14,
            now,
        );
        assert!(editor.palette.is_open());
        editor.send(Event::resize(20, 14), 80, 14, now);
        assert!(!editor.palette.is_open());
        assert!(editor.status().contains("24x5"));
        assert!(editor.scrolled);
        assert!(!editor.follow);

        // 4. Closing a clean manually scrolled tab via the palette resets
        //    scroll state so the newly active tab follows its cursor.
        let mut multi = Editor::with_spell(
            vec![
                Tab::new("a.md".into(), Document::new("first\n".repeat(40))),
                Tab::new("b.md".into(), Document::new("second\n".repeat(40))),
            ],
            TerminalCapabilities::PLAIN,
            SpellChecker::with_test_words(["first", "second"], None),
        );
        multi.follow = false;
        multi.scrolled = true;
        multi.send(
            Event::Key(key(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            80,
            14,
            now,
        );
        multi.send(Event::Paste("close current tab".into()), 80, 14, now);
        assert!(!multi.send(
            Event::Key(key(KeyCode::Enter, KeyModifiers::NONE)),
            80,
            14,
            now,
        ));
        assert_eq!(multi.tabs.len(), 1);
        assert!(multi.follow);
        assert!(!multi.scrolled);
    }

    #[test]
    fn mouse_wheel_reaches_every_command_in_both_short_and_overflowing_lists() {
        let mut palette = CommandPalette::default();
        palette.open(sample_config());

        let total = super::commands::COMMANDS.len();
        for _ in 0..total + 2 {
            assert!(palette.scroll_by(1, 14));
        }
        let view = palette.view(80, 14).unwrap();
        let PaletteBodyView::Commands {
            items,
            scroll,
            selected,
            ..
        } = &view.body
        else {
            panic!("expected commands body");
        };
        assert_eq!(scroll + selected, total - 1);
        assert_eq!(
            items[*selected].entry,
            super::commands::COMMANDS[total - 1].entry
        );

        for _ in 0..total + 2 {
            assert!(palette.scroll_by(-1, 14));
        }
        let top_view = palette.view(80, 14).unwrap();
        let PaletteBodyView::Commands {
            scroll, selected, ..
        } = &top_view.body
        else {
            panic!("expected commands body");
        };
        assert_eq!(*scroll, 0);
        assert_eq!(*selected, 0);

        palette.paste("file");
        let filtered_view = palette.view(80, 24).unwrap();
        let PaletteBodyView::Commands { total, .. } = filtered_view.body else {
            panic!("expected commands body");
        };
        assert!(total >= 2);
        assert!(palette.scroll_by(1, 24));
        let next_view = palette.view(80, 24).unwrap();
        let PaletteBodyView::Commands { selected, .. } = next_view.body else {
            panic!("expected commands body");
        };
        assert_eq!(selected, 1);
    }

    #[test]
    fn clipboard_errors_surface_inside_palette_in_both_commands_and_value_prompt() {
        use std::time::Instant;

        use crate::clipboard::Clipboard;
        use crate::document::Document;
        use crate::editor::Editor;
        use crate::tabs::Tab;
        use crate::terminal::event::Event;

        let now = Instant::now();
        let mut editor = Editor::new(
            vec![Tab::new("a.md".into(), Document::new("hi".into()))],
            false,
        );
        editor.clipboard = Clipboard::failing("unavailable");

        // Open on a 5-row terminal where the palette covers the bottom status
        // row.
        editor.send(
            Event::Key(key(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            40,
            5,
            now,
        );
        editor.send(
            Event::Key(key(KeyCode::Char('v'), KeyModifiers::CONTROL)),
            40,
            5,
            now,
        );
        let view = editor.palette.view(40, 5).unwrap();
        assert_eq!(
            view.footer_error.as_deref(),
            Some("Paste failed: unavailable")
        );

        // Next input clears the error.
        editor.send(Event::Paste("wrap".into()), 40, 5, now);
        assert!(editor.palette.view(40, 5).unwrap().footer_error.is_none());

        // Copy failure with a selection surfaces in Commands mode too.
        editor.send(
            Event::Key(key(KeyCode::Char('a'), KeyModifiers::CONTROL)),
            40,
            5,
            now,
        );
        editor.send(
            Event::Key(key(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            40,
            5,
            now,
        );
        assert_eq!(
            editor.palette.view(40, 5).unwrap().footer_error.as_deref(),
            Some("Copy failed: unavailable")
        );

        // Open Line Wrap value prompt (initial text is selected) and trigger
        // Cut failure.
        editor.send(
            Event::Key(key(KeyCode::Enter, KeyModifiers::NONE)),
            40,
            5,
            now,
        );
        editor.send(
            Event::Key(key(KeyCode::Char('x'), KeyModifiers::CONTROL)),
            40,
            5,
            now,
        );
        let value_view = editor.palette.view(40, 5).unwrap();
        let PaletteBodyView::ValuePrompt { input, error, .. } = value_view.body else {
            panic!("expected value prompt");
        };
        assert_eq!(input.text, "80");
        assert_eq!(error.as_deref(), Some("Copy failed: unavailable"));
    }

    #[test]
    fn palette_format_commands_and_config_prompts_work_end_to_end() {
        use std::time::Instant;

        use crate::document::Document;
        use crate::editor::Editor;
        use crate::tabs::Tab;
        use crate::terminal::event::Event;

        let now = Instant::now();
        let raw = "Title\n===\n\nalpha beta gamma delta epsilon zeta eta theta iota kappa\n";
        let mut editor = Editor::new(
            vec![Tab::new("doc.md".into(), Document::new(raw.into()))],
            false,
        );
        // Place cursor on "epsilon".
        let eps = raw.find("epsilon").unwrap();
        editor.tabs[0].selection = crate::selection::Selection::at(eps);

        // Default format width is 100 and format_on_save is false.
        assert_eq!(editor.format.width.get(), 100);
        assert!(!editor.format.on_save);

        // Run "Format: Format Document to Width" with invalid then valid width
        // (25).
        editor.send(
            Event::Key(key(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            80,
            24,
            now,
        );
        editor.send(Event::Paste("format document to width".into()), 80, 24, now);
        editor.send(
            Event::Key(key(KeyCode::Enter, KeyModifiers::NONE)),
            80,
            24,
            now,
        );
        let prompt_view = editor.palette.view(80, 24).unwrap();
        assert_eq!(prompt_view.title, "Format Document to Width");
        let PaletteBodyView::ValuePrompt { input, .. } = &prompt_view.body else {
            panic!("expected value prompt");
        };
        assert_eq!(input.text, "100");
        assert_eq!(input.selected, 0..3);

        // Reject invalid width "0".
        editor.send(
            Event::Key(key(KeyCode::Char('0'), KeyModifiers::NONE)),
            80,
            24,
            now,
        );
        editor.send(
            Event::Key(key(KeyCode::Enter, KeyModifiers::NONE)),
            80,
            24,
            now,
        );
        assert!(editor.palette.is_open());

        // Enter valid width "25" and run.
        editor.send(
            Event::Key(key(KeyCode::Backspace, KeyModifiers::NONE)),
            80,
            24,
            now,
        );
        editor.send(Event::Paste("25".into()), 80, 24, now);
        editor.send(
            Event::Key(key(KeyCode::Enter, KeyModifiers::NONE)),
            80,
            24,
            now,
        );
        assert!(!editor.palette.is_open());
        // Configured default width must remain 100.
        assert_eq!(editor.format.width.get(), 100);
        assert_eq!(
            editor.tabs[0].document.source(),
            "# Title\n\nalpha beta gamma delta\nepsilon zeta eta theta\niota kappa\n"
        );
        assert!(editor.status().contains("Formatted document (width: 25)"));
        // Cursor remains positioned on "epsilon".
        let cur = editor.tabs[0].selection.cursor;
        assert!(editor.tabs[0].document.source()[cur..].starts_with("epsilon"));

        // Undo restores original source in a single step.
        editor.send(
            Event::Key(key(KeyCode::Char('z'), KeyModifiers::CONTROL)),
            80,
            24,
            now,
        );
        assert_eq!(editor.tabs[0].document.source(), raw);

        // Update configured default format width to 40 via palette.
        editor.send(
            Event::Key(key(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            80,
            24,
            now,
        );
        editor.send(Event::Paste("config format width".into()), 80, 24, now);
        editor.send(
            Event::Key(key(KeyCode::Enter, KeyModifiers::NONE)),
            80,
            24,
            now,
        );
        editor.send(Event::Paste("40".into()), 80, 24, now);
        editor.send(
            Event::Key(key(KeyCode::Enter, KeyModifiers::NONE)),
            80,
            24,
            now,
        );
        assert_eq!(editor.format.width.get(), 40);
        assert!(editor.status().contains("Format width set to 40"));

        // Run "Format: Format Document" which now uses configured width 40.
        editor.send(
            Event::Key(key(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            80,
            24,
            now,
        );
        editor.send(Event::Paste("format document".into()), 80, 24, now);
        let view = editor.palette.view(80, 24).unwrap();
        let PaletteBodyView::Commands { items, .. } = &view.body else {
            panic!("expected commands body");
        };
        assert_eq!(
            items[0].entry,
            PaletteEntry::Command(EditorCommand::FormatDocument)
        );
        assert_eq!(items[0].badge.as_deref(), Some("40 cols"));
        editor.send(
            Event::Key(key(KeyCode::Enter, KeyModifiers::NONE)),
            80,
            24,
            now,
        );
        assert_eq!(
            editor.tabs[0].document.source(),
            "# Title\n\nalpha beta gamma delta epsilon zeta eta\ntheta iota kappa\n"
        );

        // Running Format Document again reports "Already formatted" without
        // pushing a redundant undo entry.
        editor.send(
            Event::Key(key(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            80,
            24,
            now,
        );
        editor.send(Event::Paste("format document".into()), 80, 24, now);
        editor.send(
            Event::Key(key(KeyCode::Enter, KeyModifiers::NONE)),
            80,
            24,
            now,
        );
        assert!(editor.status().contains("Already formatted"));

        // Toggle Config: Format on Save on and off via palette.
        editor.send(
            Event::Key(key(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            80,
            24,
            now,
        );
        editor.send(Event::Paste("format on save".into()), 80, 24, now);
        editor.send(
            Event::Key(key(KeyCode::Enter, KeyModifiers::NONE)),
            80,
            24,
            now,
        );
        assert!(editor.format.on_save);
        assert!(editor.status().contains("Format on save on"));
    }

    #[test]
    fn format_on_save_formats_transactionally_and_preserves_conflicts_and_undo() {
        use std::fs;
        use std::time::Instant;

        use crate::document::Document;
        use crate::editor::Editor;
        use crate::tabs::Tab;
        use crate::terminal::event::Event;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        let initial = "Heading\n===\n\nhello    world\n";
        fs::write(&path, initial).unwrap();

        let now = Instant::now();
        let mut editor = Editor::new(
            vec![Tab::new(path.clone(), Document::new(initial.into()))],
            false,
        );
        editor.format.on_save = true;
        editor.format.width = NonZeroU16::new(80).unwrap();

        // Save formats and writes cleanly.
        editor.send(
            Event::Key(key(KeyCode::Char('s'), KeyModifiers::CONTROL)),
            80,
            24,
            now,
        );
        let expected = "# Heading\n\nhello world\n";
        assert_eq!(editor.tabs[0].document.source(), expected);
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);
        assert!(!editor.tabs[0].document.dirty());
        assert!(editor.status().contains("Formatted and saved"));

        // Undo reverts the format edit and marks the tab dirty.
        editor.send(
            Event::Key(key(KeyCode::Char('z'), KeyModifiers::CONTROL)),
            80,
            24,
            now,
        );
        assert_eq!(editor.tabs[0].document.source(), initial);
        assert!(editor.tabs[0].document.dirty());

        // External disk change causes Conflict without mutating the buffer.
        fs::write(&path, "# External change\n").unwrap();
        editor.send(
            Event::Key(key(KeyCode::Char('s'), KeyModifiers::CONTROL)),
            80,
            24,
            now,
        );
        assert!(editor.has_conflict());
        assert_eq!(editor.tabs[0].document.source(), initial);

        // Confirm overwrite with Ctrl-O formats and writes cleanly.
        editor.send(
            Event::Key(key(KeyCode::Char('o'), KeyModifiers::CONTROL)),
            80,
            24,
            now,
        );
        assert!(!editor.has_conflict());
        assert_eq!(editor.tabs[0].document.source(), expected);
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);
        assert!(!editor.tabs[0].document.dirty());

        // Saving again when already formatted reports "Saved" (not "Formatted
        // and saved").
        editor.send(
            Event::Key(key(KeyCode::Char('s'), KeyModifiers::CONTROL)),
            80,
            24,
            now,
        );
        assert!(editor.status().starts_with(" Saved "));

        // Save As on an unnamed tab formats and writes to the new file.
        let new_path = dir.path().join("saved_as.md");
        editor.tabs[0] = Tab::untitled(Document::from_stdin("Sub\n---\n\nfoo   bar\n".into()));
        editor.send(
            Event::Key(key(KeyCode::Char('s'), KeyModifiers::CONTROL)),
            80,
            24,
            now,
        );
        editor.send(
            Event::Paste(new_path.to_string_lossy().into_owned()),
            80,
            24,
            now,
        );
        editor.send(
            Event::Key(key(KeyCode::Enter, KeyModifiers::NONE)),
            80,
            24,
            now,
        );
        assert_eq!(
            fs::read_to_string(&new_path).unwrap(),
            "## Sub\n\nfoo bar\n"
        );
        assert_eq!(editor.tabs[0].document.source(), "## Sub\n\nfoo bar\n");
        assert!(!editor.tabs[0].document.dirty());
    }

    #[test]
    fn format_preserves_navigation_anchors_and_open_details_across_reflow() {
        use std::num::NonZeroU16;
        use std::time::Instant;

        use crate::document::Document;
        use crate::editor::Editor;
        use crate::navigation::Location;
        use crate::selection::Selection;
        use crate::tabs::Tab;
        use crate::terminal::event::Event;

        let initial = "First   very   long   paragraph   that   wraps   onto   multiple   \
                       lines.\n\n<details>\n<summary>Info</summary>\n\nInterior anchor \
                       word.\n\n</details>\n\nSecond   very   long   paragraph   that   also   \
                       wraps   onto   multiple   lines.\n";
        let mut editor = Editor::new(
            vec![Tab::untitled(Document::from_stdin(initial.into()))],
            false,
        );
        editor.format.width = NonZeroU16::new(30).unwrap();
        let details_offset = initial.find("<details>").unwrap();
        let anchor_offset = initial.find("anchor").unwrap();
        editor.tabs[0].details_open.insert(details_offset, true);
        let tab_id = editor.tabs[0].id;
        editor.history.record_jump(
            Location {
                tab_id,
                path: None,
                offset: anchor_offset,
            },
            Location {
                tab_id,
                path: None,
                offset: 0,
            },
            |_, _| 20,
        );
        editor.tabs[0].selection = Selection::at(0);

        let now = Instant::now();
        editor.send(
            Event::Key(key(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            80,
            24,
            now,
        );
        editor.send(Event::Paste("Format: Format Document".into()), 80, 24, now);
        editor.send(
            Event::Key(key(KeyCode::Enter, KeyModifiers::NONE)),
            80,
            24,
            now,
        );

        let formatted = editor.tabs[0].document.source().to_owned();
        let new_details_offset = formatted.find("<details>").unwrap();
        assert_eq!(
            editor.tabs[0].details_open.get(&new_details_offset),
            Some(&true),
            "open <details> section must stay open at its shifted offset after reflow"
        );

        // Navigating back (Alt-Left) jumps to the shifted interior anchor word.
        editor.send(
            Event::Key(key(KeyCode::Left, KeyModifiers::ALT)),
            80,
            24,
            now,
        );
        let cursor = editor.tabs[0].selection.cursor;
        assert_eq!(&formatted[cursor..cursor + 6], "anchor");

        // Active selections (including backward selections) survive both manual
        // formatting and format-on-save.
        let dir = tempfile::tempdir().unwrap();
        let sel_path = dir.path().join("selection.md");
        let sel_initial = "first   paragraph\n\nKeep this selected phrase.\n";
        std::fs::write(&sel_path, sel_initial).unwrap();
        let mut sel_editor = Editor::new(
            vec![Tab::new(
                sel_path.clone(),
                Document::new(sel_initial.into()),
            )],
            false,
        );
        sel_editor.format.on_save = true;
        let sel_start = sel_initial.find("selected phrase").unwrap();
        let sel_end = sel_start + "selected phrase".len();
        sel_editor.tabs[0].selection = Selection {
            anchor: sel_end,
            cursor: sel_start,
            drag_reveal: None,
        };
        sel_editor.send(
            Event::Key(key(KeyCode::Char('s'), KeyModifiers::CONTROL)),
            80,
            24,
            now,
        );
        let saved = sel_editor.tabs[0].document.source();
        assert_eq!(saved, "first paragraph\n\nKeep this selected phrase.\n");
        let sel_after = sel_editor.tabs[0].selection;
        assert!(sel_after.anchor > sel_after.cursor);
        assert_eq!(
            &saved[sel_after.cursor..sel_after.anchor],
            "selected phrase"
        );
    }
}
