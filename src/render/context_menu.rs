use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::Screen;
use crate::context_menu::ContextMenuRow;
use crate::context_menu::ContextMenuView;
use crate::style::Style;
use crate::theme::Theme;

pub(crate) fn draw_context_menu(
    screen: &mut Screen,
    menu: &ContextMenuView,
    theme: &Theme,
) {
    let area_width = screen.width();
    let area_height = screen.height();
    let rect = menu.rect;
    if rect.x >= area_width || rect.y >= area_height {
        return;
    }
    let width = rect.width.min(area_width.saturating_sub(rect.x));
    let height = rect.height.min(area_height.saturating_sub(rect.y));
    if width < crate::context_menu::ContextMenu::MIN_WIDTH
        || height < crate::context_menu::ContextMenu::MIN_HEIGHT
    {
        return;
    }

    let inner_width = usize::from(width - 2);
    let label_budget = inner_width.saturating_sub(2);
    let base_style = theme.popup_base_style();
    let border_style = theme.on_popup(theme.ui.popup_border);
    let selected_row_style = theme.ui.popup_selected.layer_over(base_style);
    let selected_label_style = selected_row_style.bold();
    let dim_style = theme.on_popup(theme.semantic.dim);
    let empty_style = dim_style.italic();

    screen.clear_rect_with_style(rect.x, rect.y, width, height, base_style);
    let top_border = format!("┌{}┐", "─".repeat(inner_width));
    screen.set_stringn(
        rect.x,
        rect.y,
        &top_border,
        usize::from(width),
        border_style,
    );

    let visible_rows = usize::from(height - 2);
    for (idx, row) in menu.rows.iter().take(visible_rows).enumerate() {
        let y = rect.y + 1 + idx as u16;
        match row {
            ContextMenuRow::Separator => {
                let line = format!("├{}┤", "─".repeat(inner_width));
                screen.set_stringn(rect.x, y, &line, usize::from(width), border_style);
            }
            ContextMenuRow::Empty(label) => {
                let content = pad_label(label, label_budget);
                screen.set_string(rect.x, y, "│", border_style);
                screen.set_stringn(rect.x + 1, y, &content, inner_width, empty_style);
                screen.set_string(rect.x + width - 1, y, "│", border_style);
            }
            ContextMenuRow::Item {
                label,
                shortcut,
                enabled,
                ..
            } => {
                let is_selected = *enabled && idx == menu.selected_row;
                let (fill_style, label_style, shortcut_style) = if is_selected {
                    (selected_row_style, selected_label_style, selected_row_style)
                } else if *enabled {
                    (base_style, base_style, dim_style)
                } else {
                    (base_style, dim_style, dim_style)
                };
                draw_item_row(
                    screen,
                    rect.x,
                    y,
                    width,
                    label,
                    shortcut,
                    border_style,
                    fill_style,
                    label_style,
                    shortcut_style,
                );
            }
        }
    }

    let bottom_y = rect.y + height - 1;
    let bottom_border = format!("└{}┘", "─".repeat(inner_width));
    screen.set_stringn(
        rect.x,
        bottom_y,
        &bottom_border,
        usize::from(width),
        border_style,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_item_row(
    screen: &mut Screen,
    x: u16,
    y: u16,
    width: u16,
    label: &str,
    shortcut: &str,
    border_style: Style,
    fill_style: Style,
    label_style: Style,
    shortcut_style: Style,
) {
    let inner_width = usize::from(width - 2);
    let label_budget = inner_width.saturating_sub(2);
    screen.set_string(x, y, "│", border_style);
    screen.set_stringn(x + 1, y, " ".repeat(inner_width), inner_width, fill_style);
    screen.set_string(x + width - 1, y, "│", border_style);
    if label_budget == 0 {
        return;
    }

    let (clipped, label_w) = clip_label(label, label_budget);
    screen.set_stringn(x + 2, y, &clipped, label_w, label_style);

    let shortcut_w = shortcut.width();
    if shortcut_w > 0 && label_w.saturating_add(2).saturating_add(shortcut_w) <= label_budget {
        let shortcut_x = x + 2 + (label_budget - shortcut_w) as u16;
        screen.set_stringn(shortcut_x, y, shortcut, shortcut_w, shortcut_style);
    }
}

fn clip_label(
    label: &str,
    budget: usize,
) -> (String, usize) {
    let mut clipped = String::new();
    let mut used = 0usize;
    for g in label.graphemes(true) {
        let w = g.width();
        if used + w > budget {
            break;
        }
        clipped.push_str(g);
        used += w;
    }
    (clipped, used)
}

fn pad_label(
    label: &str,
    budget: usize,
) -> String {
    let (clipped, used) = clip_label(label, budget);
    let trailing = budget.saturating_sub(used);
    format!(" {clipped}{} ", " ".repeat(trailing))
}

#[cfg(test)]
mod tests {
    use super::Screen;
    use crate::context_menu::ContextMenu;
    use crate::layout::View;
    use crate::markdown;
    use crate::render::DrawOptions;
    use crate::render::Footer;
    use crate::render::TabBar;
    use crate::render::draw_frame_with_options;
    use crate::selection::Selection;
    use crate::spell::SpellChecker;
    use crate::style::AnsiColor;
    use crate::style::Effects;
    use crate::style::RESET_UNDERLINE_COLOR;
    use crate::style::Size;

    #[test]
    fn misspelled_words_render_red_underline_curly_escapes_and_popup_menu() {
        let text = "# Helo\nwrld ok";
        let mut syntax = markdown::SyntaxCache::default();
        let preview = markdown::Preview::new(text, &mut syntax);
        let rope = crop::Rope::from(text);
        let view = View {
            width: 50,
            height: 12,
            kitty: true,
            explicit_width: true,
            prose: crate::layout::ProseMode::FullWidth,
        };
        let window = view.window(&rope, &preview, text.len());
        let mut checker = SpellChecker::with_test_words(["hello", "world", "ok"], None);
        let page = view.page_with_state(
            &window,
            &preview,
            Selection::at(text.len()),
            Default::default(),
            None,
            None,
            Some(&mut checker),
        );

        let mut buf = Screen::new(50, 13);
        let bar = TabBar::default();
        crate::render::body(&mut buf, &page, 0, 12, &Footer::Status(""), &bar);
        assert!(buf[(0, 3)].style.get_effects().contains(Effects::UNDERLINE));
        assert_eq!(
            buf[(0, 3)].style.get_underline_color(),
            Some(AnsiColor::Red.into())
        );
        assert!(!buf[(5, 3)].style.get_effects().contains(Effects::UNDERLINE));

        let mut menu = ContextMenu::default();
        menu.open_spell(7..11, "wrld".into(), vec!["world".into()], (0, 3));
        let menu_view = menu.view(50, 13).unwrap();

        let mut menu_buf = Screen::new(50, 13);
        crate::render::body(&mut menu_buf, &page, 0, 12, &Footer::Status(""), &bar);
        super::draw_context_menu(
            &mut menu_buf,
            &menu_view,
            &crate::theme::Theme::default_ansi(),
        );
        let menu_row_text = |y: u16| -> String {
            (menu_view.rect.x..menu_view.rect.x + menu_view.rect.width)
                .map(|x| menu_buf[(x, y)].symbol())
                .collect()
        };
        assert!(menu_row_text(menu_view.rect.y).starts_with('┌'));
        assert!(menu_row_text(menu_view.rect.y + 1).contains("world"));
        assert!(
            menu_buf[(menu_view.rect.x + 1, menu_view.rect.y + 1)]
                .style
                .get_effects()
                .contains(Effects::INVERT)
        );
        assert!(menu_row_text(menu_view.rect.y + 2).starts_with('├'));
        assert!(menu_row_text(menu_view.rect.y + 3).contains("Add to dictionary"));
        assert!(menu_row_text(menu_view.rect.y + 4).contains("Ignore in session"));
        assert!(menu_row_text(menu_view.rect.y + 5).starts_with('└'));

        let mut wire_buf = Vec::new();
        let mut wire_screen = Screen::new(0, 0);
        draw_frame_with_options(
            &mut wire_screen,
            &mut wire_buf,
            Size::new(50, 13),
            &page,
            0,
            12,
            Footer::Status(""),
            &bar,
            DrawOptions {
                kitty_graphics: false,
                curly_underlines: true,
                context_menu: Some(&menu_view),
                ..DrawOptions::default()
            },
            None,
        )
        .unwrap();
        let wire = String::from_utf8(wire_buf).unwrap();
        assert!(wire.contains("\x1b[4m\x1b[4:3m"));
        assert!(wire.contains("\x1b[58:5:1m"));
        assert!(!wire.contains("\x1b[58;"));
        assert!(wire.contains(RESET_UNDERLINE_COLOR));
        assert!(wire.contains("world"));
        assert!(wire.contains("dictionary"));
        assert!(wire.contains("session"));

        let mut plain_buf = Vec::new();
        draw_frame_with_options(
            &mut wire_screen,
            &mut plain_buf,
            Size::new(50, 13),
            &page,
            0,
            12,
            Footer::Status(""),
            &bar,
            DrawOptions {
                kitty_graphics: false,
                curly_underlines: false,
                context_menu: None,
                ..DrawOptions::default()
            },
            None,
        )
        .unwrap();
        let plain_wire = String::from_utf8(plain_buf).unwrap();
        assert!(plain_wire.contains("\x1b[4m"));
        assert!(!plain_wire.contains("\x1b[4:3m"));
        assert!(plain_wire.contains("\x1b[58:5:1m"));
        assert!(!plain_wire.contains("\x1b[58;"));
    }

    #[test]
    fn selection_and_general_menus_render_shortcuts_and_disabled_rows() {
        let mut sel_menu = ContextMenu::default();
        sel_menu.open_selection((2, 1));
        let sel_view = sel_menu.view(50, 20).unwrap();
        let mut buf = Screen::new(50, 20);
        super::draw_context_menu(&mut buf, &sel_view, &crate::theme::Theme::default_ansi());
        let row_text = |b: &Screen, rect: crate::context_menu::MenuRect, y: u16| -> String {
            (rect.x..rect.x + rect.width)
                .map(|x| b[(x, y)].symbol())
                .collect()
        };
        assert!(row_text(&buf, sel_view.rect, sel_view.rect.y + 1).contains("Copy"));
        assert!(row_text(&buf, sel_view.rect, sel_view.rect.y + 1).contains("Ctrl-C"));
        assert!(row_text(&buf, sel_view.rect, sel_view.rect.y + 5).contains("Bold"));
        assert!(row_text(&buf, sel_view.rect, sel_view.rect.y + 5).contains("Ctrl-B"));

        let mut gen_menu = ContextMenu::default();
        gen_menu.open_general(false, true, (2, 1));
        let gen_view = gen_menu.view(50, 20).unwrap();
        let mut gen_buf = Screen::new(50, 20);
        super::draw_context_menu(
            &mut gen_buf,
            &gen_view,
            &crate::theme::Theme::default_ansi(),
        );
        // Row 3 is disabled Undo, row 4 is enabled Redo.
        let undo_y = gen_view.rect.y + 1 + 3;
        let redo_y = gen_view.rect.y + 1 + 4;
        assert!(row_text(&gen_buf, gen_view.rect, undo_y).contains("Undo"));
        assert!(row_text(&gen_buf, gen_view.rect, redo_y).contains("Redo"));
        assert!(
            gen_buf[(gen_view.rect.x + 2, undo_y)]
                .style
                .get_effects()
                .contains(Effects::DIMMED)
        );
        assert!(
            !gen_buf[(gen_view.rect.x + 2, redo_y)]
                .style
                .get_effects()
                .contains(Effects::DIMMED)
        );
    }

    #[test]
    fn scaled_heading_exclusion_uses_full_double_width_glyph_span() {
        let text = "# 界a\nbody";
        let mut syntax = markdown::SyntaxCache::default();
        let preview = markdown::Preview::new(text, &mut syntax);
        let rope = crop::Rope::from(text);
        let view = View {
            width: 40,
            height: 10,
            kitty: true,
            explicit_width: true,
            prose: crate::layout::ProseMode::FullWidth,
        };
        let window = view.window(&rope, &preview, text.len());
        let page = view.page_with_state(
            &window,
            &preview,
            Selection::at(text.len()),
            Default::default(),
            None,
            None,
            None,
        );
        let right_half_overlap = crate::context_menu::MenuRect {
            x: 4,
            y: 0,
            width: 4,
            height: 3,
        };
        let default_theme = crate::theme::Theme::default_ansi();
        let mut out = Vec::new();
        crate::render::kitty::scaled_excluding(
            &mut out,
            &page.rows[0],
            0,
            true,
            Some(right_half_overlap),
            &default_theme,
        )
        .unwrap();
        let escaped = String::from_utf8(out).unwrap();
        assert!(
            !escaped.contains('界'),
            "double-width scaled glyph overlapping popup on its right half must be excluded: \
             {escaped:?}"
        );

        let strictly_after = crate::context_menu::MenuRect {
            x: 6,
            y: 0,
            width: 4,
            height: 3,
        };
        let mut out_after = Vec::new();
        crate::render::kitty::scaled_excluding(
            &mut out_after,
            &page.rows[0],
            0,
            true,
            Some(strictly_after),
            &default_theme,
        )
        .unwrap();
        let escaped_after = String::from_utf8(out_after).unwrap();
        assert!(escaped_after.contains('界'));
        assert!(!escaped_after.contains(";a\x1b\\"));
    }

    #[test]
    fn popup_menu_resets_underlying_document_modifiers_and_underline_colors() {
        let text = "line0\n~~wrdx~~ `code` wrdx";
        let mut syntax = markdown::SyntaxCache::default();
        let preview = markdown::Preview::new(text, &mut syntax);
        let rope = crop::Rope::from(text);
        let view = View {
            width: 40,
            height: 10,
            kitty: false,
            explicit_width: false,
            prose: crate::layout::ProseMode::FullWidth,
        };
        let window = view.window(&rope, &preview, 0);
        let mut checker = SpellChecker::with_test_words(["line", "word"], None);
        let page = view.page_with_state(
            &window,
            &preview,
            Selection::at(0),
            Default::default(),
            None,
            None,
            Some(&mut checker),
        );
        let mut menu = ContextMenu::default();
        menu.open_spell(0..4, "wrdx".into(), vec!["word".into()], (0, 0));
        let menu_view = menu.view(40, 10).unwrap();
        let bar = TabBar::default();
        let mut buf = Screen::new(40, 11);
        crate::render::body(&mut buf, &page, 0, 10, &Footer::Status(""), &bar);
        super::draw_context_menu(&mut buf, &menu_view, &crate::theme::Theme::default_ansi());
        for y in menu_view.rect.y..menu_view.rect.y + menu_view.rect.height {
            for x in menu_view.rect.x..menu_view.rect.x + menu_view.rect.width {
                let cell = &buf[(x, y)];
                assert!(
                    !cell.style.get_effects().contains(Effects::UNDERLINE),
                    "cell ({x}, {y}) leaked UNDERLINE"
                );
                assert!(
                    !cell.style.get_effects().contains(Effects::STRIKETHROUGH),
                    "cell ({x}, {y}) leaked STRIKETHROUGH"
                );
                assert_ne!(
                    cell.style.get_underline_color(),
                    Some(AnsiColor::Red.into()),
                    "cell ({x}, {y}) leaked red underline color"
                );
            }
        }
    }

    #[test]
    fn popup_menu_clears_wide_glyph_crossing_left_edge_so_border_renders() {
        let text = "top\n界a";
        let mut syntax = markdown::SyntaxCache::default();
        let preview = markdown::Preview::new(text, &mut syntax);
        let rope = crop::Rope::from(text);
        let view = View {
            width: 30,
            height: 8,
            kitty: false,
            explicit_width: false,
            prose: crate::layout::ProseMode::FullWidth,
        };
        let window = view.window(&rope, &preview, 0);
        let page = view.page_with_state(
            &window,
            &preview,
            Selection::at(0),
            Default::default(),
            None,
            None,
            None,
        );
        let mut menu = ContextMenu::default();
        menu.open_spell(0..3, "top".into(), vec!["tap".into()], (1, 0));
        let menu_view = menu.view(30, 8).unwrap();
        assert_eq!(menu_view.rect.x, 1);
        assert_eq!(menu_view.rect.y, 1);

        let bar = TabBar::default();
        let mut buf = Screen::new(30, 9);
        crate::render::body(&mut buf, &page, 0, 8, &Footer::Status(""), &bar);
        super::draw_context_menu(&mut buf, &menu_view, &crate::theme::Theme::default_ansi());
        assert_eq!(buf[(0, 1)].symbol(), " ");
        assert_eq!(buf[(1, 1)].symbol(), "┌");
    }
}
