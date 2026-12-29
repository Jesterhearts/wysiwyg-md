use std::ops::Range;

use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;
use unicode_width::UnicodeWidthStr;

/// Concrete action carried by a selectable item in the spellcheck menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpellMenuItem {
    Replace(String),
    AddToDictionary,
    IgnoreSession,
}

/// Visual row inside the spellcheck context menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpellMenuRow {
    Item { item: SpellMenuItem, label: String },
    Empty(String),
    Separator,
}

impl SpellMenuRow {
    pub fn is_selectable(&self) -> bool {
        matches!(self, Self::Item { .. })
    }

    fn display_width(&self) -> usize {
        match self {
            Self::Item { label, .. } | Self::Empty(label) => label.width(),
            Self::Separator => 0,
        }
    }
}

/// Screen rectangle occupied by the rendered spellcheck popup menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MenuRect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

impl MenuRect {
    pub fn contains(
        self,
        column: u16,
        row: u16,
    ) -> bool {
        column >= self.x
            && column < self.x.saturating_add(self.width)
            && row >= self.y
            && row < self.y.saturating_add(self.height)
    }

    pub fn intersects(
        self,
        x: u16,
        y: u16,
        width: u16,
        height: u16,
    ) -> bool {
        let a_right = self.x.saturating_add(self.width);
        let a_bottom = self.y.saturating_add(self.height);
        let b_right = x.saturating_add(width);
        let b_bottom = y.saturating_add(height);
        self.x < b_right && x < a_right && self.y < b_bottom && y < a_bottom
    }
}

/// Result of handling an input event while the spellcheck menu is open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpellMenuAction {
    Stay,
    Closed,
    Replace {
        range: Range<usize>,
        replacement: String,
    },
    AddToDictionary {
        word: String,
    },
    IgnoreSession {
        word: String,
    },
}

/// Key dispatch result for [`SpellMenu::handle_key`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpellMenuKey {
    Handled(SpellMenuAction),
    PassThrough,
}

/// Renderable snapshot of an open spellcheck context menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpellMenuView {
    pub rect: MenuRect,
    pub rows: Vec<SpellMenuRow>,
    pub scroll: usize,
    pub selected_row: usize,
    pub total_rows: usize,
}

impl SpellMenuView {
    /// Returns the absolute row index into the full menu at `(column, row)`.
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
        let rel_index = usize::from(row - inner_top);
        self.rows
            .get(rel_index)
            .filter(|r| r.is_selectable())
            .map(|_| self.scroll + rel_index)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum MenuState {
    #[default]
    Closed,
    /// Left mouse button dismissed or activated the menu; absorb its trailing
    /// drag and release events so they do not leak into document dispatch.
    AwaitingRelease,
    Open {
        range: Range<usize>,
        word: String,
        anchor: (u16, u16),
        rows: Vec<SpellMenuRow>,
        selected_row: usize,
        scroll: usize,
    },
}

/// Concrete state machine for the misspelled-word context menu.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SpellMenu {
    state: MenuState,
}

impl SpellMenu {
    pub fn is_open(&self) -> bool {
        matches!(self.state, MenuState::Open { .. })
    }

    pub fn is_absorbing_release(&self) -> bool {
        matches!(self.state, MenuState::AwaitingRelease)
    }

    pub fn close(&mut self) {
        self.state = MenuState::Closed;
    }

    /// Transitions from a completed left-click on or outside the menu so the
    /// matching mouse release is absorbed without resetting scroll state.
    pub fn mark_awaiting_release(&mut self) {
        self.state = MenuState::AwaitingRelease;
    }

    pub fn open(
        &mut self,
        range: Range<usize>,
        word: String,
        suggestions: Vec<String>,
        anchor: (u16, u16),
    ) {
        let mut rows = Vec::new();
        if suggestions.is_empty() {
            rows.push(SpellMenuRow::Empty("(No suggestions)".into()));
        } else {
            for suggestion in suggestions {
                rows.push(SpellMenuRow::Item {
                    label: suggestion.clone(),
                    item: SpellMenuItem::Replace(suggestion),
                });
            }
        }
        rows.push(SpellMenuRow::Separator);
        rows.push(SpellMenuRow::Item {
            item: SpellMenuItem::AddToDictionary,
            label: "Add to dictionary".into(),
        });
        rows.push(SpellMenuRow::Item {
            item: SpellMenuItem::IgnoreSession,
            label: "Ignore in session".into(),
        });
        let selected_row = rows
            .iter()
            .position(SpellMenuRow::is_selectable)
            .expect("menu always contains dictionary actions");
        self.state = MenuState::Open {
            range,
            word,
            anchor,
            rows,
            selected_row,
            scroll: 0,
        };
    }

    /// Computes screen geometry and visible rows for the menu.
    pub fn view(
        &self,
        screen_width: u16,
        screen_height: u16,
    ) -> Option<SpellMenuView> {
        let MenuState::Open {
            anchor,
            rows,
            selected_row,
            scroll,
            ..
        } = &self.state
        else {
            return None;
        };
        if screen_width < 4 || screen_height < 3 {
            return None;
        }
        let content_width = rows
            .iter()
            .map(SpellMenuRow::display_width)
            .max()
            .unwrap_or(0)
            .max(17);
        // 2 border columns + 1 left pad + 1 right pad.
        let desired_width = u16::try_from(content_width.saturating_add(4)).unwrap_or(u16::MAX);
        let width = desired_width.min(screen_width);
        let desired_height = u16::try_from(rows.len().saturating_add(2)).unwrap_or(u16::MAX);
        let height = desired_height.min(screen_height);
        let visible_rows = usize::from(height.saturating_sub(2));
        let scroll = clamp_scroll(*scroll, *selected_row, rows.len(), visible_rows);

        let (anchor_x, anchor_y) = *anchor;
        let x = anchor_x.min(screen_width.saturating_sub(width));
        let below_y = anchor_y.saturating_add(1);
        let y = if below_y.saturating_add(height) <= screen_height {
            below_y
        } else if anchor_y >= height {
            anchor_y - height
        } else {
            screen_height.saturating_sub(height)
        };

        let end = scroll.saturating_add(visible_rows).min(rows.len());
        Some(SpellMenuView {
            rect: MenuRect {
                x,
                y,
                width,
                height,
            },
            rows: rows[scroll..end].to_vec(),
            scroll,
            selected_row: selected_row.saturating_sub(scroll),
            total_rows: rows.len(),
        })
    }

    pub fn handle_key(
        &mut self,
        key: KeyEvent,
        screen_height: u16,
    ) -> SpellMenuKey {
        if !self.is_open() {
            return SpellMenuKey::PassThrough;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Esc => {
                self.close();
                SpellMenuKey::Handled(SpellMenuAction::Closed)
            }
            KeyCode::Char('q' | 'Q') if ctrl && !alt => {
                self.close();
                SpellMenuKey::PassThrough
            }
            KeyCode::F(1) | KeyCode::F(7) | KeyCode::F(8) if !ctrl && !alt => {
                self.close();
                SpellMenuKey::PassThrough
            }
            KeyCode::Up | KeyCode::Char('k') if !ctrl && !alt => {
                self.step_selection(-1, screen_height);
                SpellMenuKey::Handled(SpellMenuAction::Stay)
            }
            KeyCode::Down | KeyCode::Char('j') if !ctrl && !alt => {
                self.step_selection(1, screen_height);
                SpellMenuKey::Handled(SpellMenuAction::Stay)
            }
            KeyCode::Home if !ctrl && !alt => {
                self.select_edge(false, screen_height);
                SpellMenuKey::Handled(SpellMenuAction::Stay)
            }
            KeyCode::End if !ctrl && !alt => {
                self.select_edge(true, screen_height);
                SpellMenuKey::Handled(SpellMenuAction::Stay)
            }
            KeyCode::Enter | KeyCode::Char(' ') if !ctrl && !alt => {
                let action = self.activate_selected();
                SpellMenuKey::Handled(action)
            }
            _ => SpellMenuKey::Handled(SpellMenuAction::Stay),
        }
    }

    /// Scrolls the visible rows when the menu overflows `screen_height`.
    /// Returns `true` if the menu is scrollable and handled the wheel step.
    pub fn scroll_by(
        &mut self,
        delta: i32,
        screen_height: u16,
    ) -> bool {
        let MenuState::Open {
            rows,
            selected_row,
            scroll,
            ..
        } = &mut self.state
        else {
            return false;
        };
        let visible_rows = visible_row_capacity(rows.len(), screen_height);
        if rows.len() <= visible_rows || visible_rows == 0 {
            return false;
        }
        let max_scroll = rows.len().saturating_sub(visible_rows);
        let current = clamp_scroll(*scroll, *selected_row, rows.len(), visible_rows);
        let step = usize::try_from(delta.unsigned_abs()).unwrap_or(usize::MAX);
        let mut next = if delta < 0 {
            current.saturating_sub(step)
        } else {
            current.saturating_add(step).min(max_scroll)
        };
        let mut end = next.saturating_add(visible_rows).min(rows.len());
        if !(next..end).any(|i| rows[i].is_selectable()) {
            if delta < 0 {
                if let Some(idx) = (0..next).rev().find(|&i| rows[i].is_selectable()) {
                    next = idx;
                }
            } else if let Some(idx) = (end..rows.len()).find(|&i| rows[i].is_selectable()) {
                next = idx + 1 - visible_rows;
            }
            end = next.saturating_add(visible_rows).min(rows.len());
        }
        *scroll = next;
        if *selected_row < next || *selected_row >= end {
            if delta < 0 {
                if let Some(idx) = (next..end).rev().find(|&i| rows[i].is_selectable()) {
                    *selected_row = idx;
                }
            } else if let Some(idx) = (next..end).find(|&i| rows[i].is_selectable()) {
                *selected_row = idx;
            }
        }
        true
    }

    /// Executes the item at `row_index` (from [`SpellMenuView::item_at`]) and
    /// closes the menu.
    pub fn activate_row(
        &mut self,
        row_index: usize,
    ) -> SpellMenuAction {
        let MenuState::Open { rows, .. } = &mut self.state else {
            return SpellMenuAction::Closed;
        };
        if !rows.get(row_index).is_some_and(SpellMenuRow::is_selectable) {
            return SpellMenuAction::Stay;
        }
        if let MenuState::Open { selected_row, .. } = &mut self.state {
            *selected_row = row_index;
        }
        self.activate_selected()
    }

    fn step_selection(
        &mut self,
        delta: i32,
        screen_height: u16,
    ) {
        let MenuState::Open {
            rows,
            selected_row,
            scroll,
            ..
        } = &mut self.state
        else {
            return;
        };
        let selectable: Vec<usize> = rows
            .iter()
            .enumerate()
            .filter_map(|(i, r)| r.is_selectable().then_some(i))
            .collect();
        if selectable.is_empty() {
            return;
        }
        let pos = selectable
            .iter()
            .position(|&i| i == *selected_row)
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
        *selected_row = selectable[next];
        let visible_rows = visible_row_capacity(rows.len(), screen_height);
        *scroll = clamp_scroll(*scroll, *selected_row, rows.len(), visible_rows);
    }

    fn select_edge(
        &mut self,
        last: bool,
        screen_height: u16,
    ) {
        let MenuState::Open {
            rows,
            selected_row,
            scroll,
            ..
        } = &mut self.state
        else {
            return;
        };
        let target = if last {
            rows.iter().rposition(SpellMenuRow::is_selectable)
        } else {
            rows.iter().position(SpellMenuRow::is_selectable)
        };
        if let Some(index) = target {
            *selected_row = index;
            let visible_rows = visible_row_capacity(rows.len(), screen_height);
            *scroll = clamp_scroll(*scroll, *selected_row, rows.len(), visible_rows);
        }
    }

    fn activate_selected(&mut self) -> SpellMenuAction {
        let MenuState::Open {
            range,
            word,
            rows,
            selected_row,
            ..
        } = std::mem::take(&mut self.state)
        else {
            return SpellMenuAction::Closed;
        };
        match rows.get(selected_row) {
            Some(SpellMenuRow::Item {
                item: SpellMenuItem::Replace(replacement),
                ..
            }) => SpellMenuAction::Replace {
                range,
                replacement: replacement.clone(),
            },
            Some(SpellMenuRow::Item {
                item: SpellMenuItem::AddToDictionary,
                ..
            }) => SpellMenuAction::AddToDictionary { word },
            Some(SpellMenuRow::Item {
                item: SpellMenuItem::IgnoreSession,
                ..
            }) => SpellMenuAction::IgnoreSession { word },
            _ => SpellMenuAction::Closed,
        }
    }
}

fn visible_row_capacity(
    total_rows: usize,
    screen_height: u16,
) -> usize {
    let desired_height = u16::try_from(total_rows.saturating_add(2)).unwrap_or(u16::MAX);
    usize::from(desired_height.min(screen_height).saturating_sub(2))
}

fn clamp_scroll(
    scroll: usize,
    selected_row: usize,
    total_rows: usize,
    visible_rows: usize,
) -> usize {
    if visible_rows == 0 || total_rows <= visible_rows {
        return 0;
    }
    let max_scroll = total_rows - visible_rows;
    let mut clamped = scroll.min(max_scroll);
    if selected_row < clamped {
        clamped = selected_row;
    } else if selected_row >= clamped + visible_rows {
        clamped = selected_row + 1 - visible_rows;
    }
    clamped.min(max_scroll)
}

#[cfg(test)]
mod tests {
    use crossterm::event::KeyCode;
    use crossterm::event::KeyEvent;
    use crossterm::event::KeyModifiers;

    use super::SpellMenu;
    use super::SpellMenuAction;
    use super::SpellMenuKey;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn navigation_skips_separator_and_activates_expected_action() {
        let mut menu = SpellMenu::default();
        menu.open(4..9, "teh".into(), vec!["the".into(), "ten".into()], (5, 2));
        assert!(menu.is_open());

        // Initially selects first suggestion ("the").
        let view = menu.view(80, 24).unwrap();
        assert_eq!(view.selected_row, 0);
        assert_eq!(view.rect.x, 5);
        assert_eq!(view.rect.y, 3);

        // Down -> "ten" (row 1), Down -> skips separator (row 2) to "Add to
        // dictionary" (row 3).
        assert_eq!(
            menu.handle_key(key(KeyCode::Down), 24),
            SpellMenuKey::Handled(SpellMenuAction::Stay)
        );
        assert_eq!(
            menu.handle_key(key(KeyCode::Down), 24),
            SpellMenuKey::Handled(SpellMenuAction::Stay)
        );
        assert_eq!(menu.view(80, 24).unwrap().selected_row, 3);

        assert_eq!(
            menu.handle_key(key(KeyCode::Enter), 24),
            SpellMenuKey::Handled(SpellMenuAction::AddToDictionary { word: "teh".into() })
        );
        assert!(!menu.is_open());
    }

    #[test]
    fn short_terminal_scrolls_to_keep_selected_action_visible_and_clickable() {
        let mut menu = SpellMenu::default();
        let suggestions: Vec<String> = (1..=8).map(|i| format!("word{i}")).collect();
        menu.open(0..4, "wrdx".into(), suggestions, (2, 1));

        // 10-row terminal fits 8 interior rows out of 11 total rows.
        let initial = menu.view(40, 10).unwrap();
        assert_eq!(initial.rows.len(), 8);
        assert_eq!(initial.scroll, 0);
        assert_eq!(initial.selected_row, 0);

        // Pressing End jumps to "Ignore in session" (absolute index 10) and
        // scrolls the viewport so it is the last visible row.
        assert_eq!(
            menu.handle_key(key(KeyCode::End), 10),
            SpellMenuKey::Handled(SpellMenuAction::Stay)
        );
        let scrolled = menu.view(40, 10).unwrap();
        assert_eq!(scrolled.scroll, 3);
        assert_eq!(scrolled.selected_row, 7);
        // Absolute row 9 ("Add to dictionary") sits at relative row 6.
        let add_click_y = scrolled.rect.y + 1 + 6;
        assert_eq!(scrolled.item_at(scrolled.rect.x + 2, add_click_y), Some(9));
        // Absolute row 10 ("Ignore in session") sits at relative row 7.
        let ignore_click_y = scrolled.rect.y + 1 + 7;
        assert_eq!(
            scrolled.item_at(scrolled.rect.x + 2, ignore_click_y),
            Some(10)
        );
        assert_eq!(
            menu.activate_row(9),
            SpellMenuAction::AddToDictionary {
                word: "wrdx".into()
            }
        );
        assert!(!menu.is_open());
    }

    #[test]
    fn empty_suggestions_selects_add_to_dictionary_and_flips_near_bottom() {
        let mut menu = SpellMenu::default();
        menu.open(0..6, "zzqxx".into(), Vec::new(), (75, 22));
        let view = menu.view(80, 24).unwrap();
        // Row 0 is "(No suggestions)", row 1 is separator, row 2 is "Add to
        // dictionary".
        assert_eq!(view.selected_row, 2);
        // Should clamp horizontally and flip above anchor_y=22.
        assert!(view.rect.x + view.rect.width <= 80);
        assert!(view.rect.y + view.rect.height <= 22);
        assert_eq!(view.item_at(view.rect.x + 1, view.rect.y + 1), None);
        assert_eq!(view.item_at(view.rect.x + 1, view.rect.y + 3), Some(2));
        assert_eq!(
            menu.activate_row(3),
            SpellMenuAction::IgnoreSession {
                word: "zzqxx".into()
            }
        );
        assert!(!menu.is_open());
    }

    #[test]
    fn f1_and_f7_close_menu_and_pass_through_to_editor() {
        let mut menu = SpellMenu::default();
        menu.open(0..3, "teh".into(), vec!["the".into()], (0, 0));
        assert_eq!(
            menu.handle_key(key(KeyCode::F(1)), 24),
            SpellMenuKey::PassThrough
        );
        assert!(!menu.is_open());

        menu.open(0..3, "teh".into(), vec!["the".into()], (0, 0));
        assert_eq!(
            menu.handle_key(key(KeyCode::F(7)), 24),
            SpellMenuKey::PassThrough
        );
        assert!(!menu.is_open());
    }
}
