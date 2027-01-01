//! Floating right-click context menus (spelling suggestions, selection actions,
//! and general document actions).
//!
//! Layout design: `md-edit` assumes a minimum terminal size of 80x24. Every
//! context menu is at most 13 rows tall including borders (8 spelling
//! suggestions + separator + 2 dictionary actions + 2 borders; 12 rows for the
//! selection menu; 7 rows for the general menu), so all menus fit vertically
//! without internal menu scrolling. If a viewport is too small to fit every
//! row of a menu, the menu refuses to open rather than hiding actions.

use std::ops::Range;

use unicode_width::UnicodeWidthStr;

use crate::merge::HunkChoice;
use crate::merge::HunkDecision;
use crate::terminal::event::KeyCode;
use crate::terminal::event::KeyEvent;
use crate::terminal::event::KeyModifiers;

/// Inline formatting style toggled from the selection right-click menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InlineStyle {
    Bold,
    Italic,
    InlineCode,
    Strikethrough,
    Underline,
    Highlight,
}

/// Concrete editor command executed when a context menu item is activated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContextMenuCommand {
    SpellReplace {
        range: Range<usize>,
        replacement: String,
    },
    SpellAddToDictionary {
        word: String,
    },
    SpellIgnoreSession {
        word: String,
    },
    Copy,
    Cut,
    Paste,
    ToggleStyle(InlineStyle),
    Save,
    Undo,
    Redo,
    MergeHunk {
        hunk_index: usize,
        choice: HunkChoice,
    },
}

/// Visual row inside a floating right-click context menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContextMenuRow {
    Item {
        command: ContextMenuCommand,
        label: String,
        shortcut: &'static str,
        enabled: bool,
    },
    Empty(String),
    Separator,
}

impl ContextMenuRow {
    pub fn is_selectable(&self) -> bool {
        matches!(self, Self::Item { enabled: true, .. })
    }

    fn display_width(&self) -> usize {
        match self {
            Self::Item {
                label, shortcut, ..
            } => {
                if shortcut.is_empty() {
                    label.width()
                } else {
                    label
                        .width()
                        .saturating_add(2)
                        .saturating_add(shortcut.width())
                }
            }
            Self::Empty(label) => label.width(),
            Self::Separator => 0,
        }
    }
}

/// Screen rectangle occupied by the rendered popup context menu.
pub type MenuRect = crate::style::Rect;

/// Result of handling an input event while a context menu is open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContextMenuAction {
    Stay,
    Closed,
    Run(ContextMenuCommand),
}

/// Key dispatch result for [`ContextMenu::handle_key`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContextMenuKey {
    Handled(ContextMenuAction),
    PassThrough,
}

/// Renderable snapshot of an open context menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextMenuView {
    pub rect: MenuRect,
    pub rows: Vec<ContextMenuRow>,
    pub selected_row: usize,
}

impl ContextMenuView {
    /// Returns the row index at screen coordinates `(column, row)` if it is
    /// enabled and selectable.
    pub fn item_at(
        &self,
        column: u16,
        row: u16,
    ) -> Option<usize> {
        if self.rect.width < 3 || self.rect.height < 3 {
            return None;
        }
        let inner_left = self.rect.x + 1;
        let inner_right = self.rect.x + self.rect.width - 1;
        let inner_top = self.rect.y + 1;
        let inner_bottom = self.rect.y + self.rect.height - 1;
        if column < inner_left || column >= inner_right || row < inner_top || row >= inner_bottom {
            return None;
        }
        let index = usize::from(row - inner_top);
        self.rows
            .get(index)
            .filter(|r| r.is_selectable())
            .map(|_| index)
    }

    /// Returns the selectable row index at `(column, row)` if hovering it
    /// would change the currently highlighted row.
    pub fn hover_target(
        &self,
        column: u16,
        row: u16,
    ) -> Option<usize> {
        self.item_at(column, row)
            .filter(|&index| index != self.selected_row)
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MenuKind {
    Spell,
    Selection,
    General,
    MergeHunk,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct OpenMenu {
    #[cfg(test)]
    kind: MenuKind,
    anchor: (u16, u16),
    rows: Vec<ContextMenuRow>,
    selected_row: usize,
}

/// Concrete state for right-click context menus (spelling suggestions,
/// selection actions, and general document actions).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContextMenu {
    open: Option<OpenMenu>,
}

impl ContextMenu {
    pub const MIN_HEIGHT: u16 = 3;
    // 2 border columns + 1 left pad + 1 right pad + at least 1 label column.
    pub const MIN_WIDTH: u16 = 5;

    pub fn fits(
        &self,
        screen_width: u16,
        screen_height: u16,
    ) -> bool {
        self.open.as_ref().is_some_and(|menu| {
            let required_height =
                u16::try_from(menu.rows.len().saturating_add(2)).unwrap_or(u16::MAX);
            screen_width >= Self::MIN_WIDTH && screen_height >= required_height
        })
    }

    pub fn is_open(&self) -> bool {
        self.open.is_some()
    }

    #[cfg(test)]
    pub fn is_spell_menu(&self) -> bool {
        self.open
            .as_ref()
            .is_some_and(|m| m.kind == MenuKind::Spell)
    }

    #[cfg(test)]
    pub fn is_selection_menu(&self) -> bool {
        self.open
            .as_ref()
            .is_some_and(|m| m.kind == MenuKind::Selection)
    }

    #[cfg(test)]
    pub fn is_general_menu(&self) -> bool {
        self.open
            .as_ref()
            .is_some_and(|m| m.kind == MenuKind::General)
    }

    #[cfg(test)]
    pub fn is_merge_hunk_menu(&self) -> bool {
        self.open
            .as_ref()
            .is_some_and(|m| m.kind == MenuKind::MergeHunk)
    }

    pub fn close(&mut self) {
        self.open = None;
    }

    pub fn has_enabled_paste(&self) -> bool {
        self.open.as_ref().is_some_and(|menu| {
            menu.rows.iter().any(|row| {
                matches!(
                    row,
                    ContextMenuRow::Item {
                        command: ContextMenuCommand::Paste,
                        enabled: true,
                        ..
                    }
                )
            })
        })
    }

    pub fn open_spell(
        &mut self,
        range: Range<usize>,
        word: String,
        suggestions: Vec<String>,
        anchor: (u16, u16),
    ) {
        let mut rows = Vec::new();
        if suggestions.is_empty() {
            rows.push(ContextMenuRow::Empty("(No suggestions)".into()));
        } else {
            for suggestion in suggestions {
                rows.push(enabled_item(
                    ContextMenuCommand::SpellReplace {
                        range: range.clone(),
                        replacement: suggestion.clone(),
                    },
                    &suggestion,
                    "",
                ));
            }
        }
        rows.push(ContextMenuRow::Separator);
        rows.push(enabled_item(
            ContextMenuCommand::SpellAddToDictionary { word: word.clone() },
            "Add to dictionary",
            "",
        ));
        rows.push(enabled_item(
            ContextMenuCommand::SpellIgnoreSession { word },
            "Ignore in session",
            "",
        ));
        self.open_rows(
            #[cfg(test)]
            MenuKind::Spell,
            rows,
            anchor,
        );
    }

    pub fn open_selection(
        &mut self,
        anchor: (u16, u16),
    ) {
        let rows = vec![
            enabled_item(ContextMenuCommand::Copy, "Copy", "Ctrl-C"),
            enabled_item(ContextMenuCommand::Cut, "Cut", "Ctrl-X"),
            enabled_item(ContextMenuCommand::Paste, "Paste", "Ctrl-V"),
            ContextMenuRow::Separator,
            enabled_item(
                ContextMenuCommand::ToggleStyle(InlineStyle::Bold),
                "Bold",
                "Ctrl-B",
            ),
            enabled_item(
                ContextMenuCommand::ToggleStyle(InlineStyle::Italic),
                "Italic",
                "Ctrl-I",
            ),
            enabled_item(
                ContextMenuCommand::ToggleStyle(InlineStyle::InlineCode),
                "Inline code",
                "Ctrl-E",
            ),
            enabled_item(
                ContextMenuCommand::ToggleStyle(InlineStyle::Strikethrough),
                "Strikethrough",
                "",
            ),
            enabled_item(
                ContextMenuCommand::ToggleStyle(InlineStyle::Underline),
                "Underline",
                "",
            ),
            enabled_item(
                ContextMenuCommand::ToggleStyle(InlineStyle::Highlight),
                "Highlight",
                "",
            ),
        ];
        self.open_rows(
            #[cfg(test)]
            MenuKind::Selection,
            rows,
            anchor,
        );
    }

    pub fn open_general(
        &mut self,
        can_undo: bool,
        can_redo: bool,
        anchor: (u16, u16),
    ) {
        let rows = vec![
            enabled_item(ContextMenuCommand::Paste, "Paste", "Ctrl-V"),
            enabled_item(ContextMenuCommand::Save, "Save", "Ctrl-S"),
            ContextMenuRow::Separator,
            ContextMenuRow::Item {
                command: ContextMenuCommand::Undo,
                label: "Undo".into(),
                shortcut: "Ctrl-Z",
                enabled: can_undo,
            },
            ContextMenuRow::Item {
                command: ContextMenuCommand::Redo,
                label: "Redo".into(),
                shortcut: "Ctrl-Y",
                enabled: can_redo,
            },
        ];
        self.open_rows(
            #[cfg(test)]
            MenuKind::General,
            rows,
            anchor,
        );
    }

    pub fn open_merge_hunk(
        &mut self,
        hunk_index: usize,
        current: HunkDecision,
        anchor: (u16, u16),
    ) {
        let items = [
            (HunkChoice::Buffer, "Buffer", "1"),
            (HunkChoice::Disk, "Disk", "2"),
            (HunkChoice::BothBufferFirst, "Both (Buffer First)", "3"),
            (HunkChoice::BothDiskFirst, "Both (Disk First)", "4"),
        ];
        let active_choice = current.choice();
        let rows: Vec<ContextMenuRow> = items
            .into_iter()
            .map(|(choice, title, shortcut)| {
                let label = match active_choice {
                    Some(selected) if selected == choice => format!("* {title}"),
                    Some(_) => format!("  {title}"),
                    None => title.to_owned(),
                };
                ContextMenuRow::Item {
                    command: ContextMenuCommand::MergeHunk { hunk_index, choice },
                    label,
                    shortcut,
                    enabled: true,
                }
            })
            .collect();
        let selected_row = active_choice
            .map(|choice| match choice {
                HunkChoice::Buffer => 0,
                HunkChoice::Disk => 1,
                HunkChoice::BothBufferFirst => 2,
                HunkChoice::BothDiskFirst => 3,
            })
            .unwrap_or(0);
        self.open = Some(OpenMenu {
            #[cfg(test)]
            kind: MenuKind::MergeHunk,
            anchor,
            rows,
            selected_row,
        });
    }

    fn open_rows(
        &mut self,
        #[cfg(test)] kind: MenuKind,
        rows: Vec<ContextMenuRow>,
        anchor: (u16, u16),
    ) {
        let selected_row = rows
            .iter()
            .position(ContextMenuRow::is_selectable)
            .expect("context menu always contains at least one enabled action");
        self.open = Some(OpenMenu {
            #[cfg(test)]
            kind,
            anchor,
            rows,
            selected_row,
        });
    }

    /// Computes screen geometry and visible rows for the menu.
    pub fn view(
        &self,
        screen_width: u16,
        screen_height: u16,
    ) -> Option<ContextMenuView> {
        if !self.fits(screen_width, screen_height) {
            return None;
        }
        let menu = self.open.as_ref()?;
        let content_width = menu
            .rows
            .iter()
            .map(ContextMenuRow::display_width)
            .max()
            .unwrap_or(0)
            .max(17);
        // 2 border columns + 1 left pad + 1 right pad.
        let desired_width = u16::try_from(content_width.saturating_add(4)).unwrap_or(u16::MAX);
        let width = desired_width.min(screen_width);
        let height = u16::try_from(menu.rows.len().saturating_add(2)).unwrap_or(u16::MAX);

        let (anchor_x, anchor_y) = menu.anchor;
        let x = anchor_x.min(screen_width.saturating_sub(width));
        let below_y = anchor_y.saturating_add(1);
        let y = if below_y.saturating_add(height) <= screen_height {
            below_y
        } else if anchor_y >= height {
            anchor_y - height
        } else {
            screen_height.saturating_sub(height)
        };

        Some(ContextMenuView {
            rect: MenuRect {
                x,
                y,
                width,
                height,
            },
            rows: menu.rows.clone(),
            selected_row: menu.selected_row,
        })
    }

    pub fn handle_key(
        &mut self,
        key: KeyEvent,
    ) -> ContextMenuKey {
        if !self.is_open() {
            return ContextMenuKey::PassThrough;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if !ctrl
            && !alt
            && let Some(choice) = match key.code {
                KeyCode::Char('1') => Some(HunkChoice::Buffer),
                KeyCode::Char('2') => Some(HunkChoice::Disk),
                KeyCode::Char('3') => Some(HunkChoice::BothBufferFirst),
                KeyCode::Char('4') => Some(HunkChoice::BothDiskFirst),
                _ => None,
            }
            && let Some(menu) = self.open.as_ref()
            && let Some(index) = menu.rows.iter().position(|row| {
                matches!(
                    row,
                    ContextMenuRow::Item {
                        command: ContextMenuCommand::MergeHunk { choice: c, .. },
                        enabled: true,
                        ..
                    } if *c == choice
                )
            })
        {
            let action = self.activate_row(index);
            return ContextMenuKey::Handled(action);
        }
        if let Some(target) = shortcut_command(key) {
            let Some(menu) = self.open.as_ref() else {
                return ContextMenuKey::PassThrough;
            };
            if let Some(index) = menu.rows.iter().position(|row| {
                matches!(
                    row,
                    ContextMenuRow::Item {
                        command,
                        enabled: true,
                        ..
                    } if *command == target
                )
            }) {
                let action = self.activate_row(index);
                return ContextMenuKey::Handled(action);
            }
            return ContextMenuKey::Handled(ContextMenuAction::Stay);
        }
        match key.code {
            KeyCode::Esc => {
                self.close();
                ContextMenuKey::Handled(ContextMenuAction::Closed)
            }
            KeyCode::Char('q' | 'Q' | 'p' | 'P') if ctrl && !alt => {
                self.close();
                ContextMenuKey::PassThrough
            }
            KeyCode::F(1) | KeyCode::F(6) | KeyCode::F(7) | KeyCode::F(8) if !ctrl && !alt => {
                self.close();
                ContextMenuKey::PassThrough
            }
            KeyCode::Up | KeyCode::Char('k') if !ctrl && !alt => {
                self.step_selection(-1);
                ContextMenuKey::Handled(ContextMenuAction::Stay)
            }
            KeyCode::Down | KeyCode::Char('j') if !ctrl && !alt => {
                self.step_selection(1);
                ContextMenuKey::Handled(ContextMenuAction::Stay)
            }
            KeyCode::Home if !ctrl && !alt => {
                self.select_edge(false);
                ContextMenuKey::Handled(ContextMenuAction::Stay)
            }
            KeyCode::End if !ctrl && !alt => {
                self.select_edge(true);
                ContextMenuKey::Handled(ContextMenuAction::Stay)
            }
            KeyCode::Enter | KeyCode::Char(' ') if !ctrl && !alt => {
                let action = self.activate_selected();
                ContextMenuKey::Handled(action)
            }
            _ => ContextMenuKey::Handled(ContextMenuAction::Stay),
        }
    }

    /// Moves the highlight to `row_index` (from [`ContextMenuView::item_at`])
    /// if the menu is open and that row is selectable. Returns `true` when the
    /// selected row changed.
    pub fn select_row(
        &mut self,
        row_index: usize,
    ) -> bool {
        let Some(menu) = self.open.as_mut() else {
            return false;
        };
        if !menu
            .rows
            .get(row_index)
            .is_some_and(ContextMenuRow::is_selectable)
            || menu.selected_row == row_index
        {
            return false;
        }
        menu.selected_row = row_index;
        true
    }

    /// Executes the item at `row_index` (from [`ContextMenuView::item_at`]) and
    /// closes the menu.
    pub fn activate_row(
        &mut self,
        row_index: usize,
    ) -> ContextMenuAction {
        let Some(menu) = self.open.as_mut() else {
            return ContextMenuAction::Closed;
        };
        if !menu
            .rows
            .get(row_index)
            .is_some_and(ContextMenuRow::is_selectable)
        {
            return ContextMenuAction::Stay;
        }
        menu.selected_row = row_index;
        self.activate_selected()
    }

    fn step_selection(
        &mut self,
        delta: i32,
    ) {
        let Some(menu) = self.open.as_mut() else {
            return;
        };
        let selectable: Vec<usize> = menu
            .rows
            .iter()
            .enumerate()
            .filter_map(|(i, r)| r.is_selectable().then_some(i))
            .collect();
        if selectable.is_empty() {
            return;
        }
        let pos = selectable
            .iter()
            .position(|&i| i == menu.selected_row)
            .unwrap_or(0);
        let next = if delta < 0 {
            if pos == 0 {
                selectable.len() - 1
            } else {
                pos - 1
            }
        } else {
            (pos + 1) % selectable.len()
        };
        menu.selected_row = selectable[next];
    }

    fn select_edge(
        &mut self,
        last: bool,
    ) {
        let Some(menu) = self.open.as_mut() else {
            return;
        };
        let target = if last {
            menu.rows.iter().rposition(ContextMenuRow::is_selectable)
        } else {
            menu.rows.iter().position(ContextMenuRow::is_selectable)
        };
        if let Some(index) = target {
            menu.selected_row = index;
        }
    }

    fn activate_selected(&mut self) -> ContextMenuAction {
        let Some(mut menu) = self.open.take() else {
            return ContextMenuAction::Closed;
        };
        if menu.selected_row >= menu.rows.len() {
            return ContextMenuAction::Closed;
        }
        match menu.rows.swap_remove(menu.selected_row) {
            ContextMenuRow::Item {
                command,
                enabled: true,
                ..
            } => ContextMenuAction::Run(command),
            _ => ContextMenuAction::Closed,
        }
    }
}

fn shortcut_command(key: KeyEvent) -> Option<ContextMenuCommand> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    if ctrl && !alt {
        return match key.code {
            KeyCode::Char('c' | 'C') if !shift => Some(ContextMenuCommand::Copy),
            KeyCode::Char('x' | 'X') if !shift => Some(ContextMenuCommand::Cut),
            KeyCode::Char('v' | 'V') if !shift => Some(ContextMenuCommand::Paste),
            KeyCode::Char('b' | 'B') if !shift => {
                Some(ContextMenuCommand::ToggleStyle(InlineStyle::Bold))
            }
            KeyCode::Char('i' | 'I') if !shift => {
                Some(ContextMenuCommand::ToggleStyle(InlineStyle::Italic))
            }
            KeyCode::Char('e' | 'E') if !shift => {
                Some(ContextMenuCommand::ToggleStyle(InlineStyle::InlineCode))
            }
            KeyCode::Char('s') if !shift => Some(ContextMenuCommand::Save),
            KeyCode::Char('z') if !shift => Some(ContextMenuCommand::Undo),
            KeyCode::Char('y' | 'Y' | 'Z') => Some(ContextMenuCommand::Redo),
            KeyCode::Char('z') if shift => Some(ContextMenuCommand::Redo),
            _ => None,
        };
    }
    if alt && !ctrl && !shift && matches!(key.code, KeyCode::Char('i' | 'I')) {
        return Some(ContextMenuCommand::ToggleStyle(InlineStyle::Italic));
    }
    None
}

fn enabled_item(
    command: ContextMenuCommand,
    label: &str,
    shortcut: &'static str,
) -> ContextMenuRow {
    ContextMenuRow::Item {
        command,
        label: label.into(),
        shortcut,
        enabled: true,
    }
}

#[cfg(test)]
mod tests {
    use super::ContextMenu;
    use super::ContextMenuAction;
    use super::ContextMenuCommand;
    use super::ContextMenuKey;
    use super::InlineStyle;
    use crate::terminal::event::KeyCode;
    use crate::terminal::event::KeyEvent;
    use crate::terminal::event::KeyModifiers;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn spell_navigation_skips_separator_and_activates_expected_action() {
        let mut menu = ContextMenu::default();
        menu.open_spell(4..9, "teh".into(), vec!["the".into(), "ten".into()], (5, 2));
        assert!(menu.is_open());
        assert!(menu.is_spell_menu());

        let view = menu.view(80, 24).unwrap();
        assert_eq!(view.selected_row, 0);
        assert_eq!(view.rect.x, 5);
        assert_eq!(view.rect.y, 3);

        // Down -> "ten" (row 1), Down -> skips separator (row 2) to "Add to
        // dictionary" (row 3).
        assert_eq!(
            menu.handle_key(key(KeyCode::Down)),
            ContextMenuKey::Handled(ContextMenuAction::Stay)
        );
        assert_eq!(
            menu.handle_key(key(KeyCode::Down)),
            ContextMenuKey::Handled(ContextMenuAction::Stay)
        );
        assert_eq!(menu.view(80, 24).unwrap().selected_row, 3);

        assert_eq!(
            menu.handle_key(key(KeyCode::Enter)),
            ContextMenuKey::Handled(ContextMenuAction::Run(
                ContextMenuCommand::SpellAddToDictionary { word: "teh".into() }
            ))
        );
        assert!(!menu.is_open());
    }

    #[test]
    fn empty_suggestions_selects_add_to_dictionary_and_flips_near_bottom() {
        let mut menu = ContextMenu::default();
        menu.open_spell(0..6, "zzqxx".into(), Vec::new(), (75, 22));
        let view = menu.view(80, 24).unwrap();
        assert_eq!(view.selected_row, 2);
        assert!(view.rect.x + view.rect.width <= 80);
        assert!(view.rect.y + view.rect.height <= 22);
        assert_eq!(view.item_at(view.rect.x + 1, view.rect.y + 1), None);
        assert_eq!(view.item_at(view.rect.x + 1, view.rect.y + 3), Some(2));
        assert_eq!(
            menu.activate_row(3),
            ContextMenuAction::Run(ContextMenuCommand::SpellIgnoreSession {
                word: "zzqxx".into()
            })
        );
        assert!(!menu.is_open());
    }

    #[test]
    fn selection_menu_exposes_clipboard_and_style_actions() {
        let mut menu = ContextMenu::default();
        menu.open_selection((4, 2));
        assert!(menu.is_selection_menu());
        let view = menu.view(80, 24).unwrap();
        assert_eq!(view.selected_row, 0);
        assert_eq!(view.rows.len(), 10);
        assert_eq!(view.item_at(view.rect.x + 2, view.rect.y + 1 + 3), None);
        assert_eq!(
            menu.activate_row(0),
            ContextMenuAction::Run(ContextMenuCommand::Copy)
        );

        menu.open_selection((4, 2));
        assert_eq!(
            menu.activate_row(4),
            ContextMenuAction::Run(ContextMenuCommand::ToggleStyle(InlineStyle::Bold))
        );

        menu.open_selection((4, 2));
        assert_eq!(
            menu.activate_row(9),
            ContextMenuAction::Run(ContextMenuCommand::ToggleStyle(InlineStyle::Highlight))
        );
    }

    #[test]
    fn general_menu_skips_disabled_undo_and_redo() {
        let mut menu = ContextMenu::default();
        menu.open_general(false, false, (2, 1));
        assert!(menu.is_general_menu());
        let view = menu.view(80, 24).unwrap();
        // Rows: 0=Paste, 1=Save, 2=Separator, 3=Undo(disabled),
        // 4=Redo(disabled)
        assert_eq!(view.selected_row, 0);
        assert_eq!(view.item_at(view.rect.x + 2, view.rect.y + 1 + 3), None);
        assert_eq!(view.item_at(view.rect.x + 2, view.rect.y + 1 + 4), None);
        assert_eq!(menu.activate_row(3), ContextMenuAction::Stay);
        assert!(menu.is_open());

        // Down goes from Paste (0) to Save (1), then wraps back to Paste (0).
        menu.handle_key(key(KeyCode::Down));
        assert_eq!(menu.view(80, 24).unwrap().selected_row, 1);
        menu.handle_key(key(KeyCode::Down));
        assert_eq!(menu.view(80, 24).unwrap().selected_row, 0);

        // End selects last enabled item (Save, row 1).
        menu.handle_key(key(KeyCode::End));
        assert_eq!(menu.view(80, 24).unwrap().selected_row, 1);
        assert_eq!(
            menu.handle_key(key(KeyCode::Enter)),
            ContextMenuKey::Handled(ContextMenuAction::Run(ContextMenuCommand::Save))
        );

        // With Undo enabled and Redo disabled, End lands on Undo (row 3).
        menu.open_general(true, false, (2, 1));
        menu.handle_key(key(KeyCode::End));
        assert_eq!(menu.view(80, 24).unwrap().selected_row, 3);
        assert_eq!(
            menu.handle_key(key(KeyCode::Enter)),
            ContextMenuKey::Handled(ContextMenuAction::Run(ContextMenuCommand::Undo))
        );
    }

    #[test]
    fn f1_and_f7_close_menu_and_pass_through_to_editor() {
        let mut menu = ContextMenu::default();
        menu.open_spell(0..3, "teh".into(), vec!["the".into()], (0, 0));
        assert_eq!(
            menu.handle_key(key(KeyCode::F(1))),
            ContextMenuKey::PassThrough
        );
        assert!(!menu.is_open());

        menu.open_general(true, true, (0, 0));
        assert_eq!(
            menu.handle_key(key(KeyCode::F(7))),
            ContextMenuKey::PassThrough
        );
        assert!(!menu.is_open());
    }

    #[test]
    fn selection_right_click_menu_runs_copy_cut_paste_and_all_style_toggles() {
        use std::time::Instant;

        use crate::document::Document;
        use crate::editor::Editor;
        use crate::selection::Selection;
        use crate::spell::SpellChecker;
        use crate::tabs::Tab;
        use crate::terminal::TerminalCapabilities;
        use crate::terminal::event::Event;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let now = Instant::now();
        let right_click = |column: u16, row: u16| {
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Right),
                column,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };
        let left_click = |column: u16, row: u16| {
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };
        let left_up = |column: u16, row: u16| {
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };

        let mut ed = Editor::with_spell(
            vec![Tab::new(
                "note.md".into(),
                Document::new("Helo world".into()),
            )],
            TerminalCapabilities::PLAIN,
            SpellChecker::with_test_words(["hello", "world"], None),
        );
        // Select misspelled "Helo" (0..4): right-clicking inside the selection
        // opens the selection menu instead of the spelling menu.
        ed.tabs[0].selection = Selection {
            anchor: 0,
            cursor: 4,
            drag_reveal: None,
        };
        ed.send(right_click(1, 0), 80, 24, now);
        assert!(ed.context_menu.is_selection_menu());

        // Row 0 is Copy.
        let view = ed.context_menu.view(80, 24).unwrap();
        let copy_x = view.rect.x + 2;
        let copy_y = view.rect.y + 1;
        ed.send(left_click(copy_x, copy_y), 80, 24, now);
        ed.send(left_up(copy_x, copy_y), 80, 24, now);
        assert!(!ed.context_menu.is_open());
        assert_eq!(ed.tabs[0].document.source(), "Helo world");
        assert_eq!(ed.tabs[0].selection.range(), 0..4);
        assert_eq!(ed.clipboard.paste().unwrap(), "Helo");

        // Toggle every style on the selection and back off via the selection
        // menu.
        for (row_idx, expected) in [
            (4u16, "**Helo** world"),
            (5u16, "*Helo* world"),
            (6u16, "`Helo` world"),
            (7u16, "~~Helo~~ world"),
            (8u16, "++Helo++ world"),
            (9u16, "==Helo== world"),
        ] {
            ed.send(right_click(1, 0), 80, 24, now);
            assert!(ed.context_menu.is_selection_menu());
            let v = ed.context_menu.view(80, 24).unwrap();
            let x = v.rect.x + 2;
            let y = v.rect.y + 1 + row_idx;
            ed.send(left_click(x, y), 80, 24, now);
            ed.send(left_up(x, y), 80, 24, now);
            assert_eq!(ed.tabs[0].document.source(), expected);

            // Toggling the same style again removes it.
            let sel_col = ed.tabs[0].selection.range().start as u16;
            ed.send(right_click(sel_col, 0), 80, 24, now);
            assert!(ed.context_menu.is_selection_menu());
            let v2 = ed.context_menu.view(80, 24).unwrap();
            let x2 = v2.rect.x + 2;
            let y2 = v2.rect.y + 1 + row_idx;
            ed.send(left_click(x2, y2), 80, 24, now);
            ed.send(left_up(x2, y2), 80, 24, now);
            assert_eq!(ed.tabs[0].document.source(), "Helo world");
        }

        // Right-clicking outside the selection on valid "world" opens the
        // selection menu without clearing the selection, anchored at the click.
        ed.send(right_click(7, 0), 80, 24, now);
        assert!(ed.context_menu.is_selection_menu());
        assert_eq!(ed.tabs[0].selection.range(), 0..4);
        let outside_view = ed.context_menu.view(80, 24).unwrap();
        assert_eq!(outside_view.rect.x, 7);

        // Right-clicking empty body space below EOF while the menu is open
        // re-anchors the same selection menu without clearing the selection.
        ed.send(right_click(15, 8), 80, 24, now);
        assert!(ed.context_menu.is_selection_menu());
        assert_eq!(ed.tabs[0].selection.range(), 0..4);
        let eof_view = ed.context_menu.view(80, 24).unwrap();
        assert_eq!(eof_view.rect.x, 15);

        // Cut via the selection menu opened outside the selection removes
        // "Helo" and copies it.
        ed.send(
            left_click(eof_view.rect.x + 2, eof_view.rect.y + 1 + 1),
            80,
            24,
            now,
        );
        ed.send(
            left_up(eof_view.rect.x + 2, eof_view.rect.y + 1 + 1),
            80,
            24,
            now,
        );
        assert_eq!(ed.tabs[0].document.source(), " world");
        assert_eq!(ed.clipboard.paste().unwrap(), "Helo");

        // Select "world" (1..6) and Paste via selection menu replaces it with
        // "Helo".
        ed.tabs[0].selection = Selection {
            anchor: 1,
            cursor: 6,
            drag_reveal: None,
        };
        ed.send(right_click(2, 0), 80, 24, now);
        assert!(ed.context_menu.is_selection_menu());
        let paste_view = ed.context_menu.view(80, 24).unwrap();
        ed.send(
            left_click(paste_view.rect.x + 2, paste_view.rect.y + 1 + 2),
            80,
            24,
            now,
        );
        ed.send(
            left_up(paste_view.rect.x + 2, paste_view.rect.y + 1 + 2),
            80,
            24,
            now,
        );
        assert_eq!(ed.tabs[0].document.source(), " Helo");
    }

    #[test]
    fn selection_right_click_opens_anywhere_in_body_including_misspellings_and_offscreen() {
        use std::time::Instant;

        use crate::document::Document;
        use crate::editor::Editor;
        use crate::selection::Selection;
        use crate::spell::SpellChecker;
        use crate::tabs::Tab;
        use crate::terminal::TerminalCapabilities;
        use crate::terminal::event::Event;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let now = Instant::now();
        let right_click = |column: u16, row: u16| {
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Right),
                column,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };

        let mut text = String::from("hello wrld\n");
        for i in 0..40 {
            text.push_str(&format!("line {i}\n"));
        }
        let mut ed = Editor::with_spell(
            vec![
                Tab::new("note.md".into(), Document::new(text)),
                Tab::untitled(Document::untitled()),
            ],
            TerminalCapabilities::PLAIN,
            SpellChecker::with_test_words(["hello", "world", "line"], None),
        );
        // Select "hello" (0..5) on line 0; body starts on row 1 because of the
        // 2-tab bar, and status bar is row 23.
        ed.tabs[0].selection = Selection {
            anchor: 0,
            cursor: 5,
            drag_reveal: None,
        };

        // Right-clicking tab bar or status bar still does not open any menu.
        ed.send(right_click(2, 0), 80, 24, now);
        assert!(!ed.context_menu.is_open());
        ed.send(right_click(2, 23), 80, 24, now);
        assert!(!ed.context_menu.is_open());
        assert_eq!(ed.tabs[0].selection.range(), 0..5);

        // Right-clicking misspelled "wrld" outside the selection opens the
        // selection menu instead of the spelling menu.
        ed.send(right_click(7, 1), 80, 24, now);
        assert!(ed.context_menu.is_selection_menu());
        assert_eq!(ed.tabs[0].selection.range(), 0..5);
        ed.send(Event::Key(key(KeyCode::Esc)), 80, 24, now);
        assert!(!ed.context_menu.is_open());

        // Scroll away so the selected line 0 is off-screen, then right-click in
        // the body: the selection menu still opens and Copy copies "hello"
        // without snapping scroll back to line 0.
        for _ in 0..10 {
            ed.send(
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::ScrollDown,
                    column: 0,
                    row: 1,
                    modifiers: KeyModifiers::NONE,
                }),
                80,
                24,
                now,
            );
        }
        let scrolled_top = ed.tabs[0].top;
        assert!(scrolled_top.offset > 5);
        assert!(ed.scrolled);

        ed.send(right_click(12, 10), 80, 24, now);
        assert!(ed.context_menu.is_selection_menu());
        ed.send(Event::Key(key(KeyCode::Enter)), 80, 24, now);
        assert!(!ed.context_menu.is_open());
        assert_eq!(ed.clipboard.paste().unwrap(), "hello");
        assert_eq!(ed.tabs[0].top, scrolled_top);
        assert!(ed.scrolled);
    }

    #[test]
    fn general_right_click_menu_runs_paste_save_undo_redo_and_respects_boundaries() {
        use std::time::Instant;

        use crate::document::Document;
        use crate::editor::Editor;
        use crate::tabs::Tab;
        use crate::terminal::event::Event;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let now = Instant::now();
        let right_click = |column: u16, row: u16| {
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Right),
                column,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };
        let left_click = |column: u16, row: u16| {
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };
        let left_up = |column: u16, row: u16| {
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("doc.md");
        std::fs::write(&path, "hello").unwrap();
        let mut ed = Editor::new(
            vec![
                Tab::new(path.clone(), Document::new("hello".into())),
                Tab::untitled(Document::untitled()),
            ],
            false,
        );
        ed.clipboard.copy("!").unwrap();

        // Tab bar is row 0 (2 tabs), body is rows 1..23, status bar is row 23.
        // Right-clicking tab bar or status bar does not open any menu.
        ed.send(right_click(2, 0), 80, 24, now);
        assert!(!ed.context_menu.is_open());
        ed.send(right_click(2, 23), 80, 24, now);
        assert!(!ed.context_menu.is_open());

        // Right-clicking empty body space below EOF opens the general menu.
        ed.send(right_click(10, 8), 80, 24, now);
        assert!(ed.context_menu.is_general_menu());
        let view = ed.context_menu.view(80, 24).unwrap();
        // Undo (row 3) is disabled before any edit; clicking it stays open.
        ed.send(
            left_click(view.rect.x + 2, view.rect.y + 1 + 3),
            80,
            24,
            now,
        );
        assert!(ed.context_menu.is_general_menu());

        // Click Paste (row 0) -> inserts "!" at cursor (offset 0).
        ed.send(left_click(view.rect.x + 2, view.rect.y + 1), 80, 24, now);
        ed.send(left_up(view.rect.x + 2, view.rect.y + 1), 80, 24, now);
        assert!(!ed.context_menu.is_open());
        assert_eq!(ed.tabs[0].document.source(), "!hello");

        // Right-click -> Save (row 1) writes the file to disk.
        ed.send(right_click(2, 1), 80, 24, now);
        assert!(ed.context_menu.is_general_menu());
        let save_view = ed.context_menu.view(80, 24).unwrap();
        ed.send(
            left_click(save_view.rect.x + 2, save_view.rect.y + 1 + 1),
            80,
            24,
            now,
        );
        ed.send(
            left_up(save_view.rect.x + 2, save_view.rect.y + 1 + 1),
            80,
            24,
            now,
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "!hello");
        assert!(!ed.tabs[0].document.dirty());

        // Right-click -> Undo (row 3) reverts "!hello" to "hello".
        ed.send(right_click(2, 1), 80, 24, now);
        let undo_view = ed.context_menu.view(80, 24).unwrap();
        ed.send(
            left_click(undo_view.rect.x + 2, undo_view.rect.y + 1 + 3),
            80,
            24,
            now,
        );
        ed.send(
            left_up(undo_view.rect.x + 2, undo_view.rect.y + 1 + 3),
            80,
            24,
            now,
        );
        assert_eq!(ed.tabs[0].document.source(), "hello");

        // Right-click -> Redo (row 4) restores "!hello".
        ed.send(right_click(2, 1), 80, 24, now);
        let redo_view = ed.context_menu.view(80, 24).unwrap();
        ed.send(
            left_click(redo_view.rect.x + 2, redo_view.rect.y + 1 + 4),
            80,
            24,
            now,
        );
        ed.send(
            left_up(redo_view.rect.x + 2, redo_view.rect.y + 1 + 4),
            80,
            24,
            now,
        );
        assert_eq!(ed.tabs[0].document.source(), "!hello");

        // On an unnamed tab, clicking Save opens the Save As prompt and the
        // matching Left mouse-up release keeps follow=false and Save As open.
        ed.active = 1;
        ed.send(right_click(2, 1), 80, 24, now);
        assert!(ed.context_menu.is_general_menu());
        let untitled_view = ed.context_menu.view(80, 24).unwrap();
        let sx = untitled_view.rect.x + 2;
        let sy = untitled_view.rect.y + 1 + 1;
        ed.send(left_click(sx, sy), 80, 24, now);
        ed.send(left_up(sx, sy), 80, 24, now);
        assert!(ed.save_as.is_open());
        assert!(!ed.follow);
    }

    #[test]
    fn advertised_shortcuts_activate_enabled_menu_items_and_ignore_disabled_ones() {
        let mut menu = ContextMenu::default();
        menu.open_selection((2, 1));
        assert_eq!(
            menu.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            ContextMenuKey::Handled(ContextMenuAction::Run(ContextMenuCommand::Copy))
        );
        assert!(!menu.is_open());

        menu.open_selection((2, 1));
        assert_eq!(
            menu.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL)),
            ContextMenuKey::Handled(ContextMenuAction::Run(ContextMenuCommand::ToggleStyle(
                InlineStyle::Bold
            )))
        );
        assert!(!menu.is_open());

        menu.open_selection((2, 1));
        assert_eq!(
            menu.handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::ALT)),
            ContextMenuKey::Handled(ContextMenuAction::Run(ContextMenuCommand::ToggleStyle(
                InlineStyle::Italic
            )))
        );
        assert!(!menu.is_open());

        menu.open_general(false, true, (2, 1));
        // Undo is disabled so Ctrl-Z keeps the menu open instead of firing.
        assert_eq!(
            menu.handle_key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL)),
            ContextMenuKey::Handled(ContextMenuAction::Stay)
        );
        assert!(menu.is_open());
        // Redo is enabled so Ctrl-Shift-Z activates Redo and closes the menu.
        assert_eq!(
            menu.handle_key(KeyEvent::new(
                KeyCode::Char('Z'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT
            )),
            ContextMenuKey::Handled(ContextMenuAction::Run(ContextMenuCommand::Redo))
        );
        assert!(!menu.is_open());

        menu.open_general(true, false, (2, 1));
        assert_eq!(
            menu.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)),
            ContextMenuKey::Handled(ContextMenuAction::Run(ContextMenuCommand::Save))
        );
        assert!(!menu.is_open());
    }

    #[test]
    fn right_click_during_active_edge_drag_stops_drag_and_cancels_scroll_timer() {
        use std::time::Instant;

        use crate::document::Document;
        use crate::editor::Editor;
        use crate::tabs::Tab;
        use crate::terminal::event::Event;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let now = Instant::now();
        let text = (0..40)
            .map(|i| format!("line {i} content"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut ed = Editor::new(vec![Tab::new("drag.md".into(), Document::new(text))], false);

        // Start a left-button drag and move onto the bottom status bar to arm
        // automatic drag-scrolling.
        ed.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            80,
            24,
            now,
        );
        ed.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 5,
                row: 23,
                modifiers: KeyModifiers::NONE,
            }),
            80,
            24,
            now,
        );
        assert!(ed.is_dragging());
        assert!(ed.drag_scroll_deadline().is_some());

        // Right-clicking on the selected text opens the selection menu and
        // stops both the active drag and its scroll timer.
        ed.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Right),
                column: 2,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            80,
            24,
            now,
        );
        assert!(ed.context_menu.is_selection_menu());
        assert!(!ed.is_dragging());
        assert!(ed.drag_scroll_deadline().is_none());
    }

    #[test]
    fn undersized_viewport_refuses_to_open_truncated_context_menu() {
        use std::time::Instant;

        use crate::document::Document;
        use crate::editor::Editor;
        use crate::selection::Selection;
        use crate::tabs::Tab;
        use crate::terminal::event::Event;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let now = Instant::now();
        let mut ed = Editor::new(
            vec![Tab::new("note.md".into(), Document::new("hello".into()))],
            false,
        );
        ed.tabs[0].selection = Selection {
            anchor: 0,
            cursor: 5,
            drag_reveal: None,
        };
        // Selection menu needs 12 rows; a 40x10 viewport cannot display every
        // action, so right-clicking does not open a truncated menu.
        ed.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Right),
                column: 1,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            40,
            10,
            now,
        );
        assert!(!ed.context_menu.is_open());

        // On an 80x24 viewport the full selection menu fits and opens.
        ed.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Right),
                column: 1,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            80,
            24,
            now,
        );
        assert!(ed.context_menu.is_selection_menu());
        assert_eq!(ed.context_menu.view(80, 24).unwrap().rows.len(), 10);
    }

    #[test]
    fn bracketed_paste_applies_in_menus_with_paste_and_dismisses_spell_menu() {
        use std::time::Instant;

        use crate::document::Document;
        use crate::editor::Editor;
        use crate::selection::Selection;
        use crate::spell::SpellChecker;
        use crate::tabs::Tab;
        use crate::terminal::TerminalCapabilities;
        use crate::terminal::event::Event;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let now = Instant::now();
        let right_click = |column: u16, row: u16| {
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Right),
                column,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };

        let mut ed = Editor::with_spell(
            vec![Tab::new(
                "note.md".into(),
                Document::new("Helo world".into()),
            )],
            TerminalCapabilities::PLAIN,
            SpellChecker::with_test_words(["hello", "world"], None),
        );

        // Spell menu does not offer Paste: bracketed paste dismisses it without
        // modifying the document.
        ed.send(right_click(1, 0), 80, 24, now);
        assert!(ed.context_menu.is_spell_menu());
        ed.send(Event::Paste("IGNORED".into()), 80, 24, now);
        assert!(!ed.context_menu.is_open());
        assert_eq!(ed.tabs[0].document.source(), "Helo world");

        // General menu offers Paste: bracketed paste inserts at cursor.
        ed.send(right_click(7, 0), 80, 24, now);
        assert!(ed.context_menu.is_general_menu());
        ed.send(Event::Paste("Say ".into()), 80, 24, now);
        assert!(!ed.context_menu.is_open());
        assert_eq!(ed.tabs[0].document.source(), "Say Helo world");

        // Selection menu offers Paste: bracketed paste replaces the selection.
        ed.tabs[0].selection = Selection {
            anchor: 4,
            cursor: 8,
            drag_reveal: None,
        };
        ed.send(right_click(5, 0), 80, 24, now);
        assert!(ed.context_menu.is_selection_menu());
        ed.send(Event::Paste("Hello".into()), 80, 24, now);
        assert!(!ed.context_menu.is_open());
        assert_eq!(ed.tabs[0].document.source(), "Say Hello world");
    }

    #[test]
    fn select_row_and_hover_target_respect_enabled_items() {
        let mut menu = ContextMenu::default();
        assert!(!menu.select_row(0));

        // General menu rows: 0=Paste, 1=Save, 2=Separator, 3=Undo(disabled),
        // 4=Redo(enabled).
        menu.open_general(false, true, (4, 2));
        let view = menu.view(80, 24).unwrap();
        assert_eq!(view.selected_row, 0);

        // Already-selected row, separator, disabled row, border, and outside
        // return None from hover_target.
        assert_eq!(view.hover_target(view.rect.x + 2, view.rect.y + 1), None);
        assert_eq!(
            view.hover_target(view.rect.x + 2, view.rect.y + 1 + 2),
            None
        );
        assert_eq!(
            view.hover_target(view.rect.x + 2, view.rect.y + 1 + 3),
            None
        );
        assert_eq!(view.hover_target(view.rect.x, view.rect.y + 1 + 1), None);
        assert_eq!(
            view.hover_target(view.rect.x + view.rect.width, view.rect.y + 1 + 1),
            None
        );

        // Different enabled rows return their indices.
        assert_eq!(
            view.hover_target(view.rect.x + 2, view.rect.y + 1 + 1),
            Some(1)
        );
        assert_eq!(
            view.hover_target(view.rect.x + 2, view.rect.y + 1 + 4),
            Some(4)
        );

        assert!(!menu.select_row(0));
        assert!(!menu.select_row(2));
        assert!(!menu.select_row(3));
        assert!(!menu.select_row(99));
        assert!(menu.select_row(4));
        assert!(!menu.select_row(4));
        assert_eq!(menu.view(80, 24).unwrap().selected_row, 4);
    }

    #[test]
    fn mouse_movement_updates_context_menu_highlight_and_cooperates_with_keyboard() {
        use std::cell::RefCell;
        use std::collections::VecDeque;
        use std::time::Instant;

        use crate::document::Document;
        use crate::editor::Editor;
        use crate::selection::Selection;
        use crate::tabs::Tab;
        use crate::terminal::event::Event;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let now = Instant::now();
        let mouse = |kind: MouseEventKind, column: u16, row: u16| {
            Event::Mouse(MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };

        let mut ed = Editor::new(
            vec![Tab::new(
                "note.md".into(),
                Document::new("hello world".into()),
            )],
            false,
        );
        ed.tabs[0].selection = Selection {
            anchor: 0,
            cursor: 5,
            drag_reveal: None,
        };
        ed.scrolled = true;
        ed.follow = false;

        // Open selection menu via right-click (0=Copy, 1=Cut, 2=Paste,
        // 3=Separator, 4=Bold, 5=Italic, ...).
        ed.send(
            mouse(MouseEventKind::Down(MouseButton::Right), 1, 0),
            80,
            24,
            now,
        );
        assert!(ed.context_menu.is_selection_menu());
        let view = ed.context_menu.view(80, 24).unwrap();
        assert_eq!(view.selected_row, 0);

        // Moving onto Italic (row 5) highlights row 5 without disturbing
        // scroll.
        ed.send(
            mouse(MouseEventKind::Moved, view.rect.x + 2, view.rect.y + 1 + 5),
            80,
            24,
            now,
        );
        assert_eq!(ed.context_menu.view(80, 24).unwrap().selected_row, 5);
        assert!(ed.scrolled);
        assert!(!ed.follow);

        // Moving over the separator (row 3), the border, or outside keeps row
        // 5.
        for (x, y) in [
            (view.rect.x + 2, view.rect.y + 1 + 3),
            (view.rect.x, view.rect.y + 1 + 1),
            (view.rect.x + view.rect.width + 5, view.rect.y + 1),
        ] {
            ed.send(mouse(MouseEventKind::Moved, x, y), 80, 24, now);
            assert_eq!(ed.context_menu.view(80, 24).unwrap().selected_row, 5);
        }

        // Right-dragging onto Bold (row 4) also moves the highlight.
        ed.send(
            mouse(
                MouseEventKind::Drag(MouseButton::Right),
                view.rect.x + 2,
                view.rect.y + 1 + 4,
            ),
            80,
            24,
            now,
        );
        assert_eq!(ed.context_menu.view(80, 24).unwrap().selected_row, 4);

        // Pressing Down continues from the mouse-hovered row (4 -> 5) and Enter
        // activates Italic.
        ed.send(Event::Key(key(KeyCode::Down)), 80, 24, now);
        assert_eq!(ed.context_menu.view(80, 24).unwrap().selected_row, 5);
        ed.send(Event::Key(key(KeyCode::Enter)), 80, 24, now);
        assert!(!ed.context_menu.is_open());
        assert_eq!(ed.tabs[0].document.source(), "*hello* world");

        // Moving the mouse when no menu is open leaves messages, scroll, and
        // absorb_left_release intact.
        ed.set_message(" Saved");
        ed.scrolled = true;
        ed.follow = false;
        ed.absorb_left_release = true;
        ed.send(mouse(MouseEventKind::Moved, 10, 5), 80, 24, now);
        assert_eq!(ed.message(), " Saved");
        assert!(ed.scrolled);
        assert!(!ed.follow);
        assert!(ed.absorb_left_release);

        // End-to-end through `step_editor`: no-op moves (outside, same row,
        // separator at row 3 in the selection menu) are skipped before the
        // first move that changes selection.
        ed.absorb_left_release = false;
        ed.send(
            mouse(MouseEventKind::Down(MouseButton::Right), 1, 0),
            80,
            24,
            now,
        );
        assert!(ed.context_menu.is_selection_menu());
        let step_view = ed.context_menu.view(80, 24).unwrap();
        assert_eq!(step_view.selected_row, 0);
        let events = RefCell::new(VecDeque::from([
            mouse(
                MouseEventKind::Moved,
                step_view.rect.x + step_view.rect.width + 2,
                step_view.rect.y,
            ),
            mouse(
                MouseEventKind::Moved,
                step_view.rect.x + 2,
                step_view.rect.y + 1,
            ),
            mouse(
                MouseEventKind::Moved,
                step_view.rect.x + 2,
                step_view.rect.y + 1 + 3,
            ),
            mouse(
                MouseEventKind::Moved,
                step_view.rect.x + 2,
                step_view.rect.y + 1 + 1,
            ),
        ]));
        let quit = crate::editor::step_editor(
            &mut ed,
            crate::style::Size::new(80, 24),
            |_ed, _page, _top, _w, _h, _bar| Ok(()),
            |_timeout| Ok(!events.borrow().is_empty()),
            || Ok(events.borrow_mut().pop_front().expect("queued event")),
            || now,
        )
        .unwrap();
        assert!(!quit);
        assert!(events.borrow().is_empty());
        assert_eq!(ed.context_menu.view(80, 24).unwrap().selected_row, 1);
    }

    #[test]
    fn merge_hunk_menu_marks_active_choice_and_runs_digit_shortcuts() {
        use crate::merge::HunkChoice;
        use crate::merge::HunkDecision;

        let mut menu = ContextMenu::default();
        menu.open_merge_hunk(2, HunkDecision::Decided(HunkChoice::Disk), (10, 5));
        assert!(menu.is_merge_hunk_menu());
        let view = menu.view(80, 24).expect("fits");
        assert_eq!(view.rows.len(), 4);
        assert_eq!(view.selected_row, 1);
        assert!(matches!(
            &view.rows[1],
            super::ContextMenuRow::Item { label, .. } if label == "* Disk"
        ));
        assert!(matches!(
            &view.rows[2],
            super::ContextMenuRow::Item { label, .. } if label == "  Both (Buffer First)"
        ));

        // Pressing `3` activates Both (Buffer First) for hunk 2 and closes
        // menu.
        let outcome = menu.handle_key(key(KeyCode::Char('3')));
        assert_eq!(
            outcome,
            ContextMenuKey::Handled(ContextMenuAction::Run(ContextMenuCommand::MergeHunk {
                hunk_index: 2,
                choice: HunkChoice::BothBufferFirst,
            }))
        );
        assert!(!menu.is_open());
    }
}
