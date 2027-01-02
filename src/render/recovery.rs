use unicode_width::UnicodeWidthStr;

use super::Screen;
use super::popup;
use crate::cache::MIN_DIALOG_HEIGHT;
use crate::cache::MIN_DIALOG_WIDTH;
use crate::cache::RecoveryDialogView;
use crate::cache::RecoveryOptionView;
use crate::style::Style;
use crate::theme::Theme;

const DIALOG_TITLE: &str = "Cached Changes Found";
const PROMPT_TEXT: &str = "Unsaved cached changes exist for:";
const FOOTER_HINT: &str = "Up/Down, Enter, R/C/D, or click";

pub(crate) fn draw_recovery_dialog(
    screen: &mut Screen,
    dialog: &RecoveryDialogView,
    theme: &Theme,
) {
    let area_width = screen.width();
    let area_height = screen.height();
    let rect = dialog.rect;
    if rect.x >= area_width || rect.y >= area_height {
        return;
    }
    let width = rect.width.min(area_width.saturating_sub(rect.x));
    let height = rect.height.min(area_height.saturating_sub(rect.y));
    if width < MIN_DIALOG_WIDTH || height < MIN_DIALOG_HEIGHT {
        return;
    }

    let base_style = theme.popup_base_style();
    let border_style = theme.on_popup(theme.ui.popup_border);
    let title_style = theme.on_popup(theme.ui.popup_title);
    let dim_style = theme.on_popup(theme.semantic.dim);
    let selected_row_style = theme.ui.popup_selected.layer_over(base_style);
    let selected_label_style = selected_row_style.bold();

    screen.clear_rect_with_style(rect.x, rect.y, width, height, base_style);

    popup::draw_top_border(
        screen,
        rect.x,
        rect.y,
        width,
        DIALOG_TITLE,
        dialog.badge.as_deref(),
        false,
        border_style,
        title_style,
        dim_style,
    );

    let sanitized_path = popup::sanitize_single_line(&dialog.display_path);
    popup::draw_blank_row(screen, rect.x, rect.y + 1, width, border_style, base_style);
    draw_text_row(
        screen,
        rect.x,
        rect.y + 2,
        width,
        PROMPT_TEXT,
        border_style,
        base_style,
        false,
    );
    draw_text_row(
        screen,
        rect.x,
        rect.y + 3,
        width,
        &sanitized_path,
        border_style,
        base_style.bold(),
        true,
    );
    popup::draw_blank_row(screen, rect.x, rect.y + 4, width, border_style, base_style);
    popup::draw_separator(screen, rect.x, rect.y + 5, width, border_style);

    for (idx, option) in dialog.options.iter().enumerate() {
        let y = dialog.options_top_y + idx as u16;
        if y >= rect.y + height - 1 {
            break;
        }
        let is_selected = idx == dialog.selected;
        let (fill_style, label_style, shortcut_style) = if is_selected {
            (selected_row_style, selected_label_style, selected_row_style)
        } else {
            (base_style, base_style, dim_style)
        };
        draw_option_row(
            screen,
            rect.x,
            y,
            width,
            option,
            border_style,
            fill_style,
            label_style,
            shortcut_style,
        );
    }

    popup::draw_bottom_border(
        screen,
        rect.x,
        rect.y + height - 1,
        width,
        FOOTER_HINT,
        None,
        false,
        border_style,
        dim_style,
        dim_style,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_text_row(
    screen: &mut Screen,
    x: u16,
    y: u16,
    width: u16,
    text: &str,
    border_style: Style,
    text_style: Style,
    truncate_left: bool,
) {
    popup::draw_blank_row(screen, x, y, width, border_style, text_style);
    let label_budget = usize::from(width - 2).saturating_sub(2);
    if label_budget == 0 {
        return;
    }
    let display = if truncate_left {
        popup::clip_left_with_ellipsis(text, label_budget)
    } else {
        popup::clip_to_width(text, label_budget)
    };
    let display_width = display.width();
    screen.set_stringn(x + 2, y, &display, display_width, text_style);
}

#[allow(clippy::too_many_arguments)]
fn draw_option_row(
    screen: &mut Screen,
    x: u16,
    y: u16,
    width: u16,
    option: &RecoveryOptionView,
    border_style: Style,
    fill_style: Style,
    label_style: Style,
    shortcut_style: Style,
) {
    popup::draw_blank_row(screen, x, y, width, border_style, fill_style);
    let label_budget = usize::from(width - 2).saturating_sub(2);
    if label_budget == 0 {
        return;
    }
    let clipped = popup::clip_to_width(option.label, label_budget);
    let label_width = clipped.width();
    screen.set_stringn(x + 2, y, &clipped, label_width, label_style);

    let shortcut_width = option.shortcut.width();
    if shortcut_width > 0
        && label_width.saturating_add(2).saturating_add(shortcut_width) <= label_budget
    {
        let shortcut_x = x + 2 + (label_budget - shortcut_width) as u16;
        screen.set_stringn(
            shortcut_x,
            y,
            option.shortcut,
            shortcut_width,
            shortcut_style,
        );
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::Screen;
    use super::draw_recovery_dialog;
    use crate::cache::PendingRecovery;
    use crate::cache::RecoveryDialog;
    use crate::style::Effects;
    use crate::tabs::TabId;
    use crate::theme::Theme;

    #[test]
    fn renders_dialog_with_title_path_selected_option_and_click_alignment() {
        let mut dialog = RecoveryDialog::default();
        dialog.enqueue(
            PendingRecovery {
                tab_id: TabId::for_test(1),
                path: PathBuf::from("/very/long/nested/directory/structure/for/testing/notes.md"),
                cached_text: "draft".into(),
            },
            None,
        );
        dialog.select_index(1);
        let view = dialog.view(80, 24).unwrap();
        let mut screen = Screen::new(80, 24);
        draw_recovery_dialog(&mut screen, &view, &Theme::default_ansi());

        let row_text = |y: u16| -> String {
            (view.rect.x..view.rect.x + view.rect.width)
                .map(|x| screen[(x, y)].symbol())
                .collect()
        };

        assert!(row_text(view.rect.y).contains("Cached Changes Found"));
        assert!(row_text(view.rect.y + 3).contains("notes.md"));
        assert!(row_text(view.options_top_y).contains("(R)estore cached document"));
        assert!(row_text(view.options_top_y + 1).contains("(C)ontinue without caching"));
        assert!(row_text(view.options_top_y + 2).contains("(D)elete cached document and continue"));

        assert!(
            screen[(view.rect.x + 2, view.options_top_y + 1)]
                .style
                .get_effects()
                .contains(Effects::INVERT)
        );
        assert!(
            !screen[(view.rect.x + 2, view.options_top_y)]
                .style
                .get_effects()
                .contains(Effects::INVERT)
        );
    }
}
