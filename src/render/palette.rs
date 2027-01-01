use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::Screen;
use super::bars::InputGlyph;
use super::bars::InputGlyphs;
use crate::palette::FilteredCommand;
use crate::palette::PaletteBodyView;
use crate::palette::PaletteInputView;
use crate::palette::PaletteView;
use crate::style::Style;
use crate::theme::Theme;
use crate::theme::fg_style;

/// Draws the floating command palette onto `screen` and returns the terminal
/// cursor position inside the input field, if one is active.
pub(crate) fn draw_palette(
    screen: &mut Screen,
    view: &PaletteView,
    theme: &Theme,
) -> Option<(u16, u16)> {
    let area_width = screen.width();
    let area_height = screen.height();
    let rect = view.rect;
    if rect.width < 6 || rect.height < 4 || rect.x >= area_width || rect.y >= area_height {
        return None;
    }
    let width = rect.width.min(area_width.saturating_sub(rect.x));
    let height = rect.height.min(area_height.saturating_sub(rect.y));
    if width < 6 || height < 4 {
        return None;
    }

    let inner_width = usize::from(width - 2);
    let popup_base = theme.popup_base_style();
    let border_style = theme.on_popup(theme.ui.popup_border);
    let title_style = theme.on_popup(theme.ui.popup_title);
    let dim_style = theme.on_popup(theme.semantic.dim);
    let error_style = theme.on_popup(fg_style(theme.semantic.error));

    screen.clear_rect_with_style(rect.x, rect.y, width, height, popup_base);

    let (top_right, has_more_above, has_more_below) = match &view.body {
        PaletteBodyView::Commands {
            items,
            scroll,
            total,
            all_count,
            ..
        } => {
            let count = if *total == *all_count {
                format!("{total}")
            } else {
                format!("{total}/{all_count}")
            };
            let visible = usize::from(height.saturating_sub(4));
            let more_above = *scroll > 0;
            let more_below = scroll.saturating_add(items.len().min(visible)) < *total;
            (Some(count), more_above, more_below)
        }
        PaletteBodyView::ValuePrompt { .. } => (None, false, false),
    };

    draw_top_border(
        screen,
        rect.x,
        rect.y,
        width,
        view.title,
        top_right.as_deref(),
        has_more_above,
        border_style,
        title_style,
        dim_style,
    );

    let cursor = match &view.body {
        PaletteBodyView::Commands {
            input,
            items,
            selected,
            ..
        } => {
            let cursor = draw_input_row(
                screen,
                rect.x,
                rect.y + 1,
                width,
                input,
                border_style,
                theme,
            );
            draw_separator(screen, rect.x, rect.y + 2, width, border_style);
            let list_rows = usize::from(height.saturating_sub(4));
            draw_command_rows(
                screen,
                rect.x,
                rect.y + 3,
                width,
                list_rows,
                items,
                *selected,
                border_style,
                theme,
            );
            cursor
        }
        PaletteBodyView::ValuePrompt { input, hint, error } => {
            let cursor = draw_input_row(
                screen,
                rect.x,
                rect.y + 1,
                width,
                input,
                border_style,
                theme,
            );
            draw_separator(screen, rect.x, rect.y + 2, width, border_style);
            let body_rows = usize::from(height.saturating_sub(4));
            if body_rows == 1 {
                let (text, style) = match error.as_deref() {
                    Some(err) => (err, error_style),
                    None => (*hint, dim_style),
                };
                draw_padded_row(screen, rect.x, rect.y + 3, width, text, style, border_style);
            } else if body_rows >= 2 {
                draw_padded_row(
                    screen,
                    rect.x,
                    rect.y + 3,
                    width,
                    hint,
                    dim_style,
                    border_style,
                );
                if let Some(err) = error.as_deref() {
                    draw_padded_row(
                        screen,
                        rect.x,
                        rect.y + 4,
                        width,
                        err,
                        error_style,
                        border_style,
                    );
                }
            }
            cursor
        }
    };

    draw_bottom_border(
        screen,
        rect.x,
        rect.y + height - 1,
        width,
        inner_width,
        view.footer_hint,
        view.footer_error.as_deref(),
        has_more_below,
        border_style,
        dim_style,
        error_style,
    );

    cursor
}

#[allow(clippy::too_many_arguments)]
fn draw_top_border(
    screen: &mut Screen,
    x: u16,
    y: u16,
    width: u16,
    title: &str,
    right_badge: Option<&str>,
    has_more_above: bool,
    border_style: Style,
    title_style: Style,
    badge_style: Style,
) {
    let inner_width = usize::from(width - 2);
    let base_line = format!("┌{}┐", "─".repeat(inner_width));
    screen.set_stringn(x, y, &base_line, usize::from(width), border_style);

    let arrow_reserve = usize::from(has_more_above && inner_width >= 2);
    let badge_text = right_badge.map(|b| format!(" {b} "));
    let badge_width = badge_text.as_deref().map_or(0, UnicodeWidthStr::width);

    let title_budget = inner_width.saturating_sub(2 + arrow_reserve);
    let mut title_used = 0usize;
    if title_budget >= 3 {
        let label = format!(" {} ", clip_to_width(title, title_budget.saturating_sub(2)));
        title_used = label.width();
        screen.set_stringn(x + 2, y, &label, title_used, title_style);
    }

    if let Some(badge) = badge_text.as_deref() {
        let right_offset = 1 + arrow_reserve + badge_width;
        if title_used + 2 + right_offset <= inner_width {
            let badge_x = x + width - 1 - (arrow_reserve as u16) - (badge_width as u16) - 1;
            screen.set_stringn(badge_x, y, badge, badge_width, badge_style);
        }
    }

    if has_more_above && inner_width >= 2 {
        screen.set_string(x + width - 2, y, "▲", border_style);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_bottom_border(
    screen: &mut Screen,
    x: u16,
    y: u16,
    width: u16,
    inner_width: usize,
    hint: &str,
    error: Option<&str>,
    has_more_below: bool,
    border_style: Style,
    hint_style: Style,
    error_style: Style,
) {
    let base_line = if has_more_below && inner_width >= 2 {
        format!("└{}▼┘", "─".repeat(inner_width - 1))
    } else {
        format!("└{}┘", "─".repeat(inner_width))
    };
    screen.set_stringn(x, y, &base_line, usize::from(width), border_style);

    let arrow_reserve = usize::from(has_more_below && inner_width >= 2);
    let budget = inner_width.saturating_sub(2 + arrow_reserve);
    if let Some(err) = error.filter(|e| !e.is_empty()) {
        if budget >= 3 {
            let safe: String = err
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect();
            let label = format!(" {} ", clip_to_width(&safe, budget - 2));
            let label_width = label.width();
            screen.set_stringn(x + 2, y, &label, label_width, error_style);
        }
        return;
    }
    let hint_label = format!(" {hint} ");
    let hint_width = hint_label.width();
    if hint_width <= budget {
        screen.set_stringn(x + 2, y, &hint_label, hint_width, hint_style);
    }
}

fn draw_separator(
    screen: &mut Screen,
    x: u16,
    y: u16,
    width: u16,
    border_style: Style,
) {
    let inner_width = usize::from(width - 2);
    let line = format!("├{}┤", "─".repeat(inner_width));
    screen.set_stringn(x, y, &line, usize::from(width), border_style);
}

fn draw_padded_row(
    screen: &mut Screen,
    x: u16,
    y: u16,
    width: u16,
    text: &str,
    text_style: Style,
    border_style: Style,
) {
    let inner_width = usize::from(width - 2);
    let content_budget = inner_width.saturating_sub(2);
    let clipped = clip_to_width(text, content_budget);
    screen.set_string(x, y, "│", border_style);
    if content_budget > 0 {
        screen.set_stringn(x + 2, y, &clipped, content_budget, text_style);
    }
    screen.set_string(x + width - 1, y, "│", border_style);
}

fn draw_input_row(
    screen: &mut Screen,
    x: u16,
    y: u16,
    width: u16,
    input: &PaletteInputView,
    border_style: Style,
    theme: &Theme,
) -> Option<(u16, u16)> {
    let inner_width = usize::from(width - 2);
    screen.set_string(x, y, "│", border_style);
    screen.set_string(x + width - 1, y, "│", border_style);

    let left_pad = usize::from(inner_width >= 4);
    let right_pad = usize::from(inner_width >= 4);
    let avail = inner_width.saturating_sub(left_pad + right_pad);
    if avail == 0 {
        return None;
    }

    let popup_base = theme.popup_base_style();
    let start_x = x + 1 + (left_pad as u16);
    let prompt_style = theme.on_popup(theme.ui.popup_title);
    let prompt_w = input.prompt.width();
    let (prefix_w, input_budget) = if prompt_w < avail {
        screen.set_stringn(start_x, y, input.prompt, prompt_w, prompt_style);
        (prompt_w, avail - prompt_w)
    } else {
        (0, avail)
    };

    let measured = InputGlyphs::measure(&input.text, input.cursor, &input.selected);
    let visible = measured.window(input_budget);
    let field_x = start_x + (prefix_w as u16);
    // Apply authored selection directly per the trust-as-authored theme policy.
    let selected_style = theme.ui.selection.layer_over(popup_base);
    draw_input_glyphs(
        screen,
        field_x,
        y,
        visible.glyphs,
        popup_base,
        selected_style,
    );

    let cursor_x = (field_x + (visible.cursor_offset as u16)).min(x + width - 2);
    Some((cursor_x, y))
}

fn draw_input_glyphs(
    screen: &mut Screen,
    start_x: u16,
    y: u16,
    glyphs: &[InputGlyph<'_>],
    base_style: Style,
    selected_style: Style,
) {
    let mut col = start_x;
    for glyph in glyphs {
        let style = if glyph.selected {
            selected_style
        } else {
            base_style
        };
        screen.set_stringn(col, y, glyph.text, glyph.width, style);
        col = col.saturating_add(glyph.width as u16);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_command_rows(
    screen: &mut Screen,
    x: u16,
    start_y: u16,
    width: u16,
    visible_rows: usize,
    items: &[FilteredCommand],
    selected: usize,
    border_style: Style,
    theme: &Theme,
) {
    let popup_base = theme.popup_base_style();
    let inner_width = usize::from(width - 2);
    let content_budget = inner_width.saturating_sub(2);
    if items.is_empty() {
        if visible_rows > 0 {
            draw_padded_row(
                screen,
                x,
                start_y,
                width,
                "(No matching commands)",
                theme.on_popup(theme.semantic.dim).italic(),
                border_style,
            );
        }
        for row_idx in 1..visible_rows {
            let y = start_y + row_idx as u16;
            screen.set_string(x, y, "│", border_style);
            screen.set_string(x + width - 1, y, "│", border_style);
        }
        return;
    }

    let selected_row_style = theme.ui.popup_selected.layer_over(popup_base);
    let match_unselected = theme.on_popup(theme.ui.popup_title);

    for row_idx in 0..visible_rows {
        let y = start_y + row_idx as u16;
        screen.set_string(x, y, "│", border_style);
        screen.set_string(x + width - 1, y, "│", border_style);
        let Some(item) = items.get(row_idx) else {
            continue;
        };
        let is_selected = row_idx == selected;
        let row_style = if is_selected {
            selected_row_style
        } else {
            popup_base
        };
        if is_selected {
            screen.set_stringn(x + 1, y, " ".repeat(inner_width), inner_width, row_style);
        }
        if content_budget == 0 {
            continue;
        }

        let (display_title, title_char_offset) = fit_title_for_budget(item.title, content_budget);
        let title_w = display_title.width();
        let (shown_badge, shown_shortcut, meta_width) = select_command_meta(
            title_w,
            content_budget,
            item.badge.as_deref(),
            item.shortcut,
        );
        let title_budget = if meta_width > 0 {
            content_budget.saturating_sub(meta_width + 2)
        } else {
            content_budget
        };

        let title_style = if is_selected {
            row_style.bold()
        } else {
            popup_base
        };
        let match_style = if is_selected {
            row_style.bold().underline()
        } else {
            match_unselected
        };
        draw_highlighted_title(
            screen,
            x + 2,
            y,
            display_title,
            title_char_offset,
            &item.match_indices,
            title_budget,
            title_style,
            match_style,
        );

        if meta_width > 0 {
            let meta_x = x + 2 + (content_budget - meta_width) as u16;
            draw_command_meta(
                screen,
                meta_x,
                y,
                shown_badge,
                shown_shortcut,
                is_selected,
                row_style,
                theme,
            );
        }
    }
}

/// Chooses which right-aligned metadata fits without clipping the command name.
fn select_command_meta<'a>(
    title_width: usize,
    content_budget: usize,
    badge: Option<&'a str>,
    shortcut: &'a str,
) -> (Option<&'a str>, &'a str, usize) {
    let full_w = format_command_meta(badge, shortcut).width();
    if full_w > 0 && title_width + full_w + 2 <= content_budget {
        return (badge, shortcut, full_w);
    }
    if let Some(b) = badge {
        let badge_w = b.width() + 2;
        if title_width + badge_w + 2 <= content_budget {
            return (Some(b), "", badge_w);
        }
    }
    (None, "", 0)
}

fn format_command_meta(
    badge: Option<&str>,
    shortcut: &str,
) -> String {
    match (badge, shortcut.is_empty()) {
        (Some(b), true) => format!("[{b}]"),
        (Some(b), false) => format!("[{b}]  {shortcut}"),
        (None, true) => String::new(),
        (None, false) => shortcut.to_owned(),
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_command_meta(
    screen: &mut Screen,
    mut x: u16,
    y: u16,
    badge: Option<&str>,
    shortcut: &str,
    is_selected: bool,
    selected_style: Style,
    theme: &Theme,
) {
    if let Some(badge) = badge {
        let label = format!("[{badge}]");
        let w = label.width();
        let style = if is_selected {
            selected_style
        } else if badge == "on" || badge == "current" {
            theme.on_popup(fg_style(theme.semantic.success))
        } else if badge == "off" {
            theme.on_popup(fg_style(theme.semantic.warning))
        } else {
            theme.on_popup(fg_style(theme.semantic.accent))
        };
        screen.set_stringn(x, y, &label, w, style);
        x = x.saturating_add(w as u16);
        if !shortcut.is_empty() {
            x = x.saturating_add(2);
        }
    }
    if !shortcut.is_empty() {
        let w = shortcut.width();
        let style = if is_selected {
            selected_style
        } else {
            theme.on_popup(theme.semantic.dim)
        };
        screen.set_stringn(x, y, shortcut, w, style);
    }
}

/// Drops the leading `"Category: "` prefix when the full title would clip in a
/// narrow popup, preserving the distinguishing action name and returning the
/// dropped character offset so fuzzy match highlights stay aligned.
fn fit_title_for_budget(
    title: &str,
    budget: usize,
) -> (&str, usize) {
    if title.width() <= budget {
        return (title, 0);
    }
    if let Some((prefix, rest)) = title.split_once(": ") {
        let offset = prefix.chars().count() + 2;
        return (rest, offset);
    }
    (title, 0)
}

#[allow(clippy::too_many_arguments)]
fn draw_highlighted_title(
    screen: &mut Screen,
    start_x: u16,
    y: u16,
    title: &str,
    char_offset: usize,
    match_indices: &[usize],
    budget: usize,
    base_style: Style,
    match_style: Style,
) {
    let mut col = start_x;
    let mut used = 0usize;
    let mut char_idx = char_offset;
    for grapheme in title.graphemes(true) {
        let char_count = grapheme.chars().count();
        let w = grapheme.width();
        if used + w > budget {
            break;
        }
        let matched =
            (char_idx..char_idx + char_count).any(|idx| match_indices.binary_search(&idx).is_ok());
        let style = if matched { match_style } else { base_style };
        screen.set_stringn(col, y, grapheme, w, style);
        col = col.saturating_add(w as u16);
        used += w;
        char_idx += char_count;
    }
}

fn clip_to_width(
    text: &str,
    budget: usize,
) -> String {
    let mut out = String::new();
    let mut used = 0usize;
    for grapheme in text.graphemes(true) {
        let w = grapheme.width();
        if used + w > budget {
            break;
        }
        out.push_str(grapheme);
        used += w;
    }
    out
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU16;

    use super::Screen;
    use super::draw_palette;
    use crate::config::KittyMode;
    use crate::palette::CommandPalette;
    use crate::palette::ConfigSnapshot;
    use crate::style::AnsiColor;
    use crate::style::Effects;
    use crate::terminal::event::KeyCode;
    use crate::terminal::event::KeyEvent;
    use crate::terminal::event::KeyModifiers;

    fn sample_config() -> ConfigSnapshot {
        ConfigSnapshot {
            centered: true,
            line_wrap: NonZeroU16::new(80).unwrap(),
            spellcheck: true,
            spell_lang: Some("en_US".into()),
            kitty_mode: KittyMode::On,
            has_auto_kitty: true,
            format_on_save: false,
            format_width: NonZeroU16::new(100).unwrap(),
            theme_name: "default".into(),
            theme_background: true,
            sidebar: true,
            sidebar_line_numbers: true,
            sidebar_diff: true,
        }
    }

    #[test]
    fn palette_renders_commands_badges_highlights_and_handles_tiny_screens() {
        let mut palette = CommandPalette::default();
        palette.open(sample_config());
        palette.paste("wrap");
        let view = palette.view(80, 24).unwrap();
        let mut screen = Screen::new(80, 24);
        let default_theme = crate::theme::Theme::default_ansi();
        let cursor = draw_palette(&mut screen, &view, &default_theme);
        assert!(cursor.is_some());

        let top_row: String = (view.rect.x..view.rect.x + view.rect.width)
            .map(|x| screen[(x, view.rect.y)].symbol())
            .collect();
        assert!(top_row.starts_with('┌'));
        assert!(top_row.contains("Command Palette"));

        let input_row: String = (view.rect.x..view.rect.x + view.rect.width)
            .map(|x| screen[(x, view.rect.y + 1)].symbol())
            .collect();
        assert!(input_row.contains("> wrap"));

        let first_item_row: String = (view.rect.x..view.rect.x + view.rect.width)
            .map(|x| screen[(x, view.rect.y + 3)].symbol())
            .collect();
        assert!(first_item_row.contains("Config: Line Wrap Width"));
        assert!(first_item_row.contains("[80 cols]"));
        assert!(
            screen[(view.rect.x + 1, view.rect.y + 3)]
                .style
                .get_effects()
                .contains(Effects::INVERT)
        );

        // Open Line Wrap value prompt and trigger validation error.
        palette.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), 24);
        palette.handle_key(KeyEvent::new(KeyCode::Char('0'), KeyModifiers::NONE), 24);
        palette.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), 24);
        let err_view = palette.view(80, 24).unwrap();
        let mut err_screen = Screen::new(80, 24);
        let err_cursor = draw_palette(&mut err_screen, &err_view, &default_theme);
        assert!(err_cursor.is_some());
        let err_row: String = (err_view.rect.x..err_view.rect.x + err_view.rect.width)
            .map(|x| err_screen[(x, err_view.rect.y + 4)].symbol())
            .collect();
        assert!(err_row.contains("Invalid width"));
        assert_eq!(
            err_screen[(err_view.rect.x + 2, err_view.rect.y + 4)]
                .style
                .get_fg_color(),
            Some(AnsiColor::Red.into())
        );

        // On a 5-row terminal (1 body row), validation error takes precedence
        // over the hint so the user still sees why input was rejected.
        let five_row_view = palette.view(40, 5).unwrap();
        let mut five_row_screen = Screen::new(40, 5);
        let _ = draw_palette(&mut five_row_screen, &five_row_view, &default_theme);
        let five_row_body: String = (five_row_view.rect.x
            ..five_row_view.rect.x + five_row_view.rect.width)
            .map(|x| five_row_screen[(x, five_row_view.rect.y + 3)].symbol())
            .collect();
        assert!(five_row_body.contains("Invalid width"));
        assert_eq!(
            five_row_screen[(five_row_view.rect.x + 2, five_row_view.rect.y + 3)]
                .style
                .get_fg_color(),
            Some(AnsiColor::Red.into())
        );

        // At minimum supported width (24 cols), command titles drop their
        // category prefix when needed so every command (including all three
        // Kitty mode commands) stays distinguishable.
        let mut narrow_palette = CommandPalette::default();
        narrow_palette.open(sample_config());
        narrow_palette.paste("kitty mode");
        let narrow_view = narrow_palette.view(24, 12).unwrap();
        let mut narrow_screen = Screen::new(24, 12);
        let _ = draw_palette(&mut narrow_screen, &narrow_view, &default_theme);
        let kitty_rows: Vec<String> = (0..3)
            .map(|i| {
                (narrow_view.rect.x + 2..narrow_view.rect.x + narrow_view.rect.width - 2)
                    .map(|x| narrow_screen[(x, narrow_view.rect.y + 3 + i)].symbol())
                    .collect::<String>()
                    .trim()
                    .to_owned()
            })
            .collect();
        assert!(kitty_rows.iter().any(|r| r.contains("Kitty Mode: Auto")));
        assert!(kitty_rows.iter().any(|r| r.contains("Kitty Mode: On")));
        assert!(kitty_rows.iter().any(|r| r.contains("Kitty Mode: Off")));

        // Verify every command in the palette renders to a unique label at
        // minimum supported width (24 cols -> 20-cell title budget).
        let rendered_labels: std::collections::HashSet<String> = crate::palette::COMMANDS
            .iter()
            .map(|spec| {
                let (title, _) = super::fit_title_for_budget(spec.title, 20);
                super::clip_to_width(title, 20)
            })
            .collect();
        assert_eq!(rendered_labels.len(), crate::palette::COMMANDS.len());

        // On a minimum 24x5 terminal in Commands mode, clipboard errors render
        // in red on the bottom border so they remain visible when the palette
        // covers the status bar.
        narrow_palette.set_error("Paste failed: no clipboard".into());
        let err_border_view = narrow_palette.view(24, 5).unwrap();
        let mut err_border_screen = Screen::new(24, 5);
        let _ = draw_palette(&mut err_border_screen, &err_border_view, &default_theme);
        let bottom_y = err_border_view.rect.y + err_border_view.rect.height - 1;
        let bottom_row: String = (0..24)
            .map(|x| err_border_screen[(x, bottom_y)].symbol())
            .collect();
        assert!(bottom_row.contains("Paste failed"));
        assert_eq!(
            err_border_screen[(err_border_view.rect.x + 3, bottom_y)]
                .style
                .get_fg_color(),
            Some(AnsiColor::Red.into())
        );

        // Tiny screen sizes never panic.
        for (w, h) in [(0, 0), (5, 3), (10, 5), (24, 5), (30, 10)] {
            if let Some(v) = palette.view(w, h) {
                let mut tiny = Screen::new(w, h);
                let _ = draw_palette(&mut tiny, &v, &default_theme);
            }
        }
    }

    #[test]
    fn palette_excludes_kitty_headings_and_images_and_emits_cleanup_when_disabling_kitty() {
        use crate::images::ImageStore;
        use crate::images::write_test_png;
        use crate::layout::View;
        use crate::markdown;
        use crate::render::DrawOptions;
        use crate::render::Footer;
        use crate::render::TabBar;
        use crate::render::draw_frame_with_options;
        use crate::selection::Selection;
        use crate::style::Size;

        let dir = tempfile::tempdir().unwrap();
        write_test_png(&dir.path().join("pic.png"), 200, 100, [40, 120, 200, 255]);
        let text = "# Heading\n\n![Pic](pic.png)\n";
        let preview = markdown::test_tree(text);
        let rope = crop::Rope::from(text);
        let mut store = ImageStore::synchronous();
        let view = View {
            width: 60,
            height: 16,
            kitty: true,
            explicit_width: true,
            prose: crate::layout::ProseMode::FullWidth,
        };
        let window = view.window(&rope, &preview, text.len());
        let mut img_ctx = crate::layout::ImageContext {
            store: &mut store,
            base_dir: Some(dir.path()),
            cell: crate::images::CellSize::default(),
            revealed_inline: None,
            stable_preview: None,
            kitty_graphics: true,
            theme: crate::terminal::TerminalTheme::Dark,
        };
        let page = view.page_with_state(
            &window,
            &preview,
            Selection::at(text.len()),
            Default::default(),
            Some(&mut img_ctx),
            None,
            None,
        );
        page.prepare_visible_images(&mut store, 0, 16);

        let mut palette = CommandPalette::default();
        palette.open(sample_config());
        let palette_view = palette.view(60, 17).unwrap();
        let bar = TabBar::default();
        let mut screen = Screen::new(0, 0);
        let mut out = Vec::new();
        draw_frame_with_options(
            &mut screen,
            &mut out,
            Size::new(60, 17),
            &page,
            0,
            16,
            Footer::Status(""),
            &bar,
            DrawOptions {
                kitty_graphics: true,
                clear_kitty_graphics: false,
                curly_underlines: true,
                context_menu: None,
                palette: Some(&palette_view),
                ..DrawOptions::default()
            },
            Some(&mut store),
        )
        .unwrap();
        let wire = String::from_utf8(out).unwrap();
        assert!(wire.contains("Command Palette"));
        // Image placement overlaps the centered palette rect and is excluded.
        assert_eq!(wire.matches("a=p,").count(), 0);
        // Hardware cursor is shown inside the palette input row.
        assert!(wire.contains("\x1b[?25h"));

        // Turning Kitty graphics off emits write_delete_all (a=d,d=A).
        let mut plain_out = Vec::new();
        draw_frame_with_options(
            &mut screen,
            &mut plain_out,
            Size::new(60, 17),
            &page,
            0,
            16,
            Footer::Status(""),
            &bar,
            DrawOptions {
                kitty_graphics: false,
                clear_kitty_graphics: true,
                curly_underlines: false,
                context_menu: None,
                palette: None,
                ..DrawOptions::default()
            },
            None,
        )
        .unwrap();
        let plain_wire = String::from_utf8(plain_out).unwrap();
        assert!(plain_wire.contains("\x1b_Ga=d,d=A,q=2\x1b\\"));
    }
}
