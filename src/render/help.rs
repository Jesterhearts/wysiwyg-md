use unicode_width::UnicodeWidthStr;

use super::Screen;
use crate::help::HelpRow;
use crate::help::HelpView;
use crate::help::SpanKind;
use crate::style::Style;
use crate::theme::Theme;

pub(crate) fn draw_help_pane(
    screen: &mut Screen,
    view: &HelpView,
    theme: &Theme,
) {
    let width = screen.width();
    let height = screen.height();
    if width == 0 || height == 0 {
        return;
    }
    if height == 1 {
        draw_single_row_bar(screen, 0, width, theme);
        return;
    }

    draw_header(screen, 0, width, view, theme);

    let body_rows = height.saturating_sub(2);
    for (offset, row) in view.rows.iter().take(usize::from(body_rows)).enumerate() {
        draw_help_row(screen, 1 + offset as u16, width, row, theme);
    }

    draw_footer(screen, height - 1, width, theme);
}

fn draw_single_row_bar(
    screen: &mut Screen,
    y: u16,
    width: u16,
    theme: &Theme,
) {
    let label = if width >= 36 {
        " Keyboard Shortcuts  |  F1/Esc Close"
    } else if width >= 14 {
        " F1/Esc Close"
    } else {
        " F1"
    };
    draw_reversed_bar(screen, y, width, label, None, true, theme);
}

fn draw_header(
    screen: &mut Screen,
    y: u16,
    width: u16,
    view: &HelpView,
    theme: &Theme,
) {
    let title = if width >= 20 {
        " Keyboard Shortcuts"
    } else if width >= 6 {
        " Help"
    } else {
        " ?"
    };
    let indicator = scroll_indicator(view);
    draw_reversed_bar(screen, y, width, title, indicator.as_deref(), true, theme);
}

fn draw_footer(
    screen: &mut Screen,
    y: u16,
    width: u16,
    theme: &Theme,
) {
    let hints = if width >= 64 {
        " Up/Down Scroll  PgUp/PgDn Page  Home/End Jump  F1/Esc/q Close"
    } else if width >= 30 {
        " Up/Down Scroll  F1/Esc Close"
    } else if width >= 14 {
        " F1/Esc Close"
    } else {
        " F1"
    };
    draw_reversed_bar(screen, y, width, hints, None, false, theme);
}

fn scroll_indicator(view: &HelpView) -> Option<String> {
    if view.total_rows == 0 || view.visible_rows == 0 {
        return None;
    }
    if view.total_rows <= view.visible_rows {
        return Some(" All ".into());
    }
    let first = view.scroll + 1;
    let last = view
        .scroll
        .saturating_add(view.rows.len())
        .min(view.total_rows);
    Some(format!(" {first}-{last} / {} ", view.total_rows))
}

fn draw_reversed_bar(
    screen: &mut Screen,
    y: u16,
    width: u16,
    left: &str,
    right: Option<&str>,
    bold_left: bool,
    theme: &Theme,
) {
    let width_usize = usize::from(width);
    let base = theme.status_bar_style();
    let left_style = if bold_left { base.bold() } else { base };
    screen.fill_row(y, base);
    screen.set_stringn(0, y, left, width_usize, left_style);

    if let Some(right_text) = right {
        let left_w = left.width();
        let right_w = right_text.width();
        if left_w + 1 + right_w <= width_usize {
            let right_x = (width_usize - right_w) as u16;
            screen.set_stringn(right_x, y, right_text, right_w, base);
        }
    }
}

fn draw_help_row(
    screen: &mut Screen,
    y: u16,
    max_width: u16,
    row: &HelpRow,
    theme: &Theme,
) {
    let mut x = 0u16;
    for span in &row.spans {
        if x >= max_width {
            break;
        }
        let avail = usize::from(max_width - x);
        let style = span_style(span.kind, theme);
        x = screen.set_stringn(x, y, &span.text, avail, style);
    }
}

fn span_style(
    kind: SpanKind,
    theme: &Theme,
) -> Style {
    let base = theme.base_style();
    match kind {
        SpanKind::Plain | SpanKind::Description => base,
        SpanKind::Heading => theme.on_canvas(theme.ui.heading),
        SpanKind::Rule | SpanKind::Separator => theme.on_canvas(theme.semantic.dim),
        SpanKind::Key => base.bold(),
    }
}

#[cfg(test)]
mod tests {
    use super::Screen;
    use crate::help::HelpPane;
    use crate::style::AnsiColor;
    use crate::style::Effects;

    #[test]
    fn help_pane_renders_header_sections_footer_and_handles_tiny_sizes() {
        let mut pane = HelpPane::default();
        pane.open();

        // Standard 80x24 rendering: header, section headings, shortcut keys,
        // and footer render cleanly.
        let theme = crate::theme::Theme::default_ansi();
        let view = pane.view(80, 24);
        let mut buf = Screen::new(80, 24);
        super::draw_help_pane(&mut buf, &view, &theme);
        let header: String = (0..80).map(|x| buf[(x, 0)].symbol()).collect();
        let footer: String = (0..80).map(|x| buf[(x, 23)].symbol()).collect();
        assert!(header.starts_with(" Keyboard Shortcuts"));
        assert!(header.contains("1-22 /"));
        assert!(buf[(0, 0)].style.get_effects().contains(Effects::INVERT));
        assert!(footer.contains("F1/Esc/q Close"));
        assert!(buf[(0, 23)].style.get_effects().contains(Effects::INVERT));

        let first_heading: String = (0..80).map(|x| buf[(x, 1)].symbol()).collect();
        assert!(first_heading.contains("Files and Tabs"));
        assert_eq!(
            buf[(1, 1)].style.get_fg_color(),
            Some(AnsiColor::Cyan.into())
        );
        assert!(buf[(1, 1)].style.get_effects().contains(Effects::BOLD));

        // Wide 120x64 terminal renders two-column separator and "All"
        // indicator.
        let wide_view = pane.view(120, 64);
        let mut wide_buf = Screen::new(120, 64);
        super::draw_help_pane(&mut wide_buf, &wide_view, &theme);
        let wide_header: String = (0..120).map(|x| wide_buf[(x, 0)].symbol()).collect();
        assert!(wide_header.contains("All"));
        let row1: String = (0..120).map(|x| wide_buf[(x, 1)].symbol()).collect();
        assert!(row1.contains("Files and Tabs"));
        assert!(row1.contains("│"));
        assert!(row1.contains("Navigation"));

        // Tiny widths and heights never panic.
        for (w, h) in [(0, 0), (1, 1), (5, 1), (10, 2), (20, 3), (35, 8)] {
            let tiny_view = pane.view(w, h);
            let mut buf = Screen::new(w, h);
            super::draw_help_pane(&mut buf, &tiny_view, &theme);
        }
    }
}
