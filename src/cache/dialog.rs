//! Modal recovery dialog shown when opening a document with cached changes.
//!
//! Accepts both keyboard (`R`/`C`/`D`, `Up`/`Down`, `Tab`/`Shift-Tab`, `Home`,
//! `End`, `Enter`/`Space`) and mouse (hover and left-click) inputs.
//!
//! Intentional design policy:
//! - Uses a single fixed-height layout (`MIN_DIALOG_WIDTH` x
//!   `MIN_DIALOG_HEIGHT`) matching the command palette's simplicity; smaller
//!   terminals block recovery choices while allowing safe `Ctrl-Q` exit.
//! - Confirming keys require `KeyEventKind::Press` so terminals reporting key
//!   repeat event kinds are guarded. `md-edit` stays on its base Kitty keyboard
//!   mode (`CSI > 1 u`) without dynamically pushing `CSI > 11 u`,
//!   repeat-cooldown timers, or secondary confirmation prompts; holding a key
//!   or double-clicking across multiple queued dialogs is an accepted tradeoff
//!   matching `Ctrl-Q`/`Ctrl-W` prompts and non-Kitty terminals.

use std::collections::VecDeque;
use std::path::PathBuf;

use unicode_width::UnicodeWidthStr;

use crate::style::Rect;
use crate::tabs::TabId;
use crate::terminal::event::KeyCode;
use crate::terminal::event::KeyEvent;
use crate::terminal::event::KeyEventKind;
use crate::terminal::event::KeyModifiers;

const MAX_DIALOG_WIDTH: u16 = 68;
const PREFERRED_MIN_WIDTH: u16 = 48;
/// Minimum terminal dimensions required to render the recovery dialog cleanly.
pub const MIN_DIALOG_WIDTH: u16 = 44;
pub const MIN_DIALOG_HEIGHT: u16 = 10;
const OPTION_COUNT: usize = 3;
const OPTIONS_TOP_OFFSET: u16 = 6;

/// User decision for a document that has cached changes on disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryChoice {
    Restore,
    ContinueWithoutCaching,
    DeleteAndContinue,
}

/// Option row rendered inside [`RecoveryDialogView`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecoveryOptionView {
    pub choice: RecoveryChoice,
    pub label: &'static str,
    pub shortcut: &'static str,
}

pub const RECOVERY_OPTIONS: [RecoveryOptionView; OPTION_COUNT] = [
    RecoveryOptionView {
        choice: RecoveryChoice::Restore,
        label: "(R)estore cached document",
        shortcut: "R",
    },
    RecoveryOptionView {
        choice: RecoveryChoice::ContinueWithoutCaching,
        label: "(C)ontinue without caching",
        shortcut: "C",
    },
    RecoveryOptionView {
        choice: RecoveryChoice::DeleteAndContinue,
        label: "(D)elete cached document and continue",
        shortcut: "D",
    },
];

/// A single pending recovery decision for an opened tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingRecovery {
    pub tab_id: TabId,
    pub path: PathBuf,
    pub cached_text: String,
}

/// Result of handling a keyboard event while the recovery dialog is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryKeyOutcome {
    Stay,
    Choose(RecoveryChoice),
}

/// Renderable snapshot of the active recovery dialog, shared by rendering and
/// mouse hit-testing so coordinates cannot diverge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveryDialogView {
    pub rect: Rect,
    pub display_path: String,
    pub badge: Option<String>,
    pub options_top_y: u16,
    pub options: [RecoveryOptionView; OPTION_COUNT],
    pub selected: usize,
}

impl RecoveryDialogView {
    /// Returns the option index (`0..3`) at screen coordinates `(column, row)`,
    /// if the point lies inside one of the three selectable rows.
    pub fn option_at(
        &self,
        column: u16,
        row: u16,
    ) -> Option<usize> {
        if self.rect.width < MIN_DIALOG_WIDTH || self.rect.height < MIN_DIALOG_HEIGHT {
            return None;
        }
        let inner_left = self.rect.x + 1;
        let inner_right = self.rect.x + self.rect.width - 1;
        if column < inner_left || column >= inner_right {
            return None;
        }
        let rel = row.checked_sub(self.options_top_y)?;
        let index = usize::from(rel);
        (index < OPTION_COUNT).then_some(index)
    }

    /// Returns the option index at `(column, row)` if hovering it would change
    /// the highlighted row.
    pub fn hover_target(
        &self,
        column: u16,
        row: u16,
    ) -> Option<usize> {
        self.option_at(column, row)
            .filter(|&index| index != self.selected)
    }
}

/// Queue-backed state machine for the cached-changes recovery dialog.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecoveryDialog {
    queue: VecDeque<PendingRecovery>,
    completed: usize,
    total: usize,
    selected: usize,
    return_to_tab: Option<TabId>,
    deferred_warnings: Vec<String>,
}

impl RecoveryDialog {
    /// Returns whether a recovery dialog is currently active.
    pub fn is_open(&self) -> bool {
        !self.queue.is_empty()
    }

    /// Returns the tab ID for the currently displayed recovery prompt, if any.
    pub fn current_tab_id(&self) -> Option<TabId> {
        self.queue.front().map(|entry| entry.tab_id)
    }

    /// Enqueues a newly opened tab with cached changes. If the queue was empty,
    /// resets selection and optional post-dialog return tab.
    pub fn enqueue(
        &mut self,
        entry: PendingRecovery,
        return_to_tab: Option<TabId>,
    ) {
        if self.queue.is_empty() {
            self.completed = 0;
            self.total = 0;
            self.selected = 0;
            self.return_to_tab = return_to_tab;
        }
        self.queue.push_back(entry);
        self.total += 1;
    }

    /// Pops the currently displayed recovery entry after the user makes a
    /// decision and resets selection to the first option for any remaining
    /// entry.
    pub fn pop_current(&mut self) -> Option<PendingRecovery> {
        let current = self.queue.pop_front()?;
        self.selected = 0;
        if self.queue.is_empty() {
            self.completed = 0;
            self.total = 0;
        } else {
            self.completed += 1;
        }
        Some(current)
    }

    /// Takes the tab ID that should regain focus once all queued startup
    /// recovery dialogs finish.
    pub fn take_return_tab(&mut self) -> Option<TabId> {
        self.return_to_tab.take()
    }

    /// Stores a cache warning (such as an unreadable startup cache or a failed
    /// recovery deletion) to surface once queued recovery dialogs close.
    pub fn push_deferred_warning(
        &mut self,
        warning: String,
    ) {
        self.deferred_warnings.push(warning);
    }

    /// Takes any deferred cache warnings once recovery finishes.
    pub fn take_deferred_warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.deferred_warnings)
    }

    /// Moves the highlighted option to `index` if in range.
    pub fn select_index(
        &mut self,
        index: usize,
    ) {
        if index < OPTION_COUNT {
            self.selected = index;
        }
    }

    /// Activates option `index` from a mouse click and updates selection.
    pub fn activate_index(
        &mut self,
        index: usize,
    ) -> RecoveryChoice {
        let clamped = index.min(OPTION_COUNT - 1);
        self.selected = clamped;
        RECOVERY_OPTIONS[clamped].choice
    }

    /// Handles a keyboard event while the recovery dialog is open.
    pub fn handle_key(
        &mut self,
        key: KeyEvent,
    ) -> RecoveryKeyOutcome {
        if !self.is_open() {
            return RecoveryKeyOutcome::Stay;
        }
        let ctrl_or_alt = key.modifiers.contains(KeyModifiers::CONTROL)
            || key.modifiers.contains(KeyModifiers::ALT);
        if ctrl_or_alt {
            return RecoveryKeyOutcome::Stay;
        }
        let is_fresh_press = key.kind == KeyEventKind::Press;
        match key.code {
            KeyCode::Char('r' | 'R') if is_fresh_press => {
                RecoveryKeyOutcome::Choose(RecoveryChoice::Restore)
            }
            KeyCode::Char('c' | 'C') if is_fresh_press => {
                RecoveryKeyOutcome::Choose(RecoveryChoice::ContinueWithoutCaching)
            }
            KeyCode::Char('d' | 'D') if is_fresh_press => {
                RecoveryKeyOutcome::Choose(RecoveryChoice::DeleteAndContinue)
            }
            KeyCode::Up | KeyCode::Char('k' | 'K') | KeyCode::BackTab => {
                self.selected = (self.selected + OPTION_COUNT - 1) % OPTION_COUNT;
                RecoveryKeyOutcome::Stay
            }
            KeyCode::Down | KeyCode::Char('j' | 'J') | KeyCode::Tab => {
                self.selected = (self.selected + 1) % OPTION_COUNT;
                RecoveryKeyOutcome::Stay
            }
            KeyCode::Home => {
                self.selected = 0;
                RecoveryKeyOutcome::Stay
            }
            KeyCode::End => {
                self.selected = OPTION_COUNT - 1;
                RecoveryKeyOutcome::Stay
            }
            KeyCode::Enter | KeyCode::Char(' ') if is_fresh_press => {
                RecoveryKeyOutcome::Choose(RECOVERY_OPTIONS[self.selected].choice)
            }
            _ => RecoveryKeyOutcome::Stay,
        }
    }

    /// Builds a renderable and hit-testable snapshot for the current terminal
    /// dimensions. Returns `None` if no dialog is open or the screen is smaller
    /// than `MIN_DIALOG_WIDTH` x `MIN_DIALOG_HEIGHT`.
    pub fn view(
        &self,
        screen_width: u16,
        screen_height: u16,
    ) -> Option<RecoveryDialogView> {
        let entry = self.queue.front()?;
        if screen_width < MIN_DIALOG_WIDTH || screen_height < MIN_DIALOG_HEIGHT {
            return None;
        }
        let display_path = entry.path.display().to_string();
        let badge = (self.total > 1).then(|| format!("{}/{}", self.completed + 1, self.total));

        let longest_option = RECOVERY_OPTIONS
            .iter()
            .map(|opt| opt.label.width() + 2 + opt.shortcut.width())
            .max()
            .unwrap_or(0);
        let content_width = longest_option
            .max(display_path.width())
            .max("Unsaved cached changes exist for:".width());
        let width = u16::try_from(content_width.saturating_add(4))
            .unwrap_or(MAX_DIALOG_WIDTH)
            .clamp(PREFERRED_MIN_WIDTH, MAX_DIALOG_WIDTH)
            .min(screen_width);
        let height = MIN_DIALOG_HEIGHT;
        let x = screen_width.saturating_sub(width) / 2;
        let y = screen_height.saturating_sub(height) / 2;

        Some(RecoveryDialogView {
            rect: Rect {
                x,
                y,
                width,
                height,
            },
            display_path,
            badge,
            options_top_y: y + OPTIONS_TOP_OFFSET,
            options: RECOVERY_OPTIONS,
            selected: self.selected,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::PendingRecovery;
    use super::RecoveryChoice;
    use super::RecoveryDialog;
    use super::RecoveryKeyOutcome;
    use crate::tabs::TabId;
    use crate::terminal::event::KeyCode;
    use crate::terminal::event::KeyEvent;
    use crate::terminal::event::KeyEventKind;
    use crate::terminal::event::KeyModifiers;

    fn sample_entry(name: &str) -> PendingRecovery {
        PendingRecovery {
            tab_id: TabId::for_test(1),
            path: PathBuf::from(name),
            cached_text: "cached".into(),
        }
    }

    #[test]
    fn keyboard_shortcuts_and_arrow_navigation_select_all_choices() {
        let mut dialog = RecoveryDialog::default();
        dialog.enqueue(sample_entry("notes.md"), None);

        assert_eq!(
            dialog.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE)),
            RecoveryKeyOutcome::Choose(RecoveryChoice::Restore)
        );
        assert_eq!(
            dialog.handle_key(KeyEvent::new(KeyCode::Char('C'), KeyModifiers::SHIFT)),
            RecoveryKeyOutcome::Choose(RecoveryChoice::ContinueWithoutCaching)
        );
        assert_eq!(
            dialog.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE)),
            RecoveryKeyOutcome::Choose(RecoveryChoice::DeleteAndContinue)
        );
        assert_eq!(
            dialog.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            RecoveryKeyOutcome::Stay
        );
        assert_eq!(
            dialog.handle_key(KeyEvent {
                code: KeyCode::Char('d'),
                modifiers: KeyModifiers::NONE,
                kind: KeyEventKind::Repeat,
            }),
            RecoveryKeyOutcome::Stay
        );

        assert_eq!(
            dialog.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
            RecoveryKeyOutcome::Stay
        );
        assert_eq!(
            dialog.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            RecoveryKeyOutcome::Choose(RecoveryChoice::ContinueWithoutCaching)
        );
        assert_eq!(
            dialog.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
            RecoveryKeyOutcome::Stay
        );
        assert_eq!(
            dialog.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE)),
            RecoveryKeyOutcome::Choose(RecoveryChoice::DeleteAndContinue)
        );
        assert_eq!(
            dialog.handle_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE)),
            RecoveryKeyOutcome::Stay
        );
        assert_eq!(
            dialog.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            RecoveryKeyOutcome::Choose(RecoveryChoice::Restore)
        );
    }

    #[test]
    fn view_hit_tests_options_and_enforces_minimum_dimensions() {
        let mut dialog = RecoveryDialog::default();
        dialog.enqueue(sample_entry("notes.md"), None);
        dialog.enqueue(
            PendingRecovery {
                tab_id: TabId::for_test(2),
                path: PathBuf::from("second.md"),
                cached_text: "two".into(),
            },
            None,
        );

        assert_eq!(dialog.view(43, 10), None);
        assert_eq!(dialog.view(80, 9), None);

        let view = dialog.view(80, 24).unwrap();
        assert_eq!(view.badge.as_deref(), Some("1/2"));
        assert_eq!(view.option_at(view.rect.x, view.options_top_y), None);
        assert_eq!(view.option_at(view.rect.x + 1, view.options_top_y), Some(0));
        assert_eq!(
            view.option_at(view.rect.x + 2, view.options_top_y + 1),
            Some(1)
        );
        assert_eq!(
            view.option_at(view.rect.x + 2, view.options_top_y + 2),
            Some(2)
        );
        assert_eq!(
            view.option_at(view.rect.x + 2, view.options_top_y + 3),
            None
        );
        assert_eq!(view.hover_target(view.rect.x + 2, view.options_top_y), None);
        assert_eq!(
            view.hover_target(view.rect.x + 2, view.options_top_y + 1),
            Some(1)
        );

        let _ = dialog.pop_current();
        let second = dialog.view(80, 24).unwrap();
        assert_eq!(second.badge.as_deref(), Some("2/2"));
        assert_eq!(second.display_path, "second.md");
    }
}
