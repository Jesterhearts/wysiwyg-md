use ratatui::Frame;
use ratatui::prelude::*;
use unicode_width::UnicodeWidthStr;

use crate::help::HelpRow;
use crate::help::HelpView;
use crate::help::SpanKind;

pub(crate) fn draw_help_pane(
    frame: &mut Frame,
    view: &HelpView,
) {
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }
    if area.height == 1 {
        draw_single_row_bar(frame, area);
        return;
    }

    draw_header(frame, Rect::new(area.x, area.y, area.width, 1), view);

    let body_top = area.y + 1;
    let body_rows = area.height.saturating_sub(2);
    for (offset, row) in view.rows.iter().take(usize::from(body_rows)).enumerate() {
        draw_help_row(frame, area.x, body_top + offset as u16, area.width, row);
    }

    let footer_y = area.y + area.height - 1;
    draw_footer(frame, Rect::new(area.x, footer_y, area.width, 1));
}

fn draw_single_row_bar(
    frame: &mut Frame,
    area: Rect,
) {
    let width = usize::from(area.width);
    let label = if width >= 36 {
        " Keyboard Shortcuts  |  F1/Esc Close"
    } else if width >= 14 {
        " F1/Esc Close"
    } else {
        " F1"
    };
    draw_reversed_bar(frame, area, label, None, true);
}

fn draw_header(
    frame: &mut Frame,
    area: Rect,
    view: &HelpView,
) {
    let width = usize::from(area.width);
    let title = if width >= 20 {
        " Keyboard Shortcuts"
    } else if width >= 6 {
        " Help"
    } else {
        " ?"
    };
    let indicator = scroll_indicator(view);
    draw_reversed_bar(frame, area, title, indicator.as_deref(), true);
}

fn draw_footer(
    frame: &mut Frame,
    area: Rect,
) {
    let width = usize::from(area.width);
    let hints = if width >= 64 {
        " Up/Down Scroll  PgUp/PgDn Page  Home/End Jump  F1/Esc/q Close"
    } else if width >= 30 {
        " Up/Down Scroll  F1/Esc Close"
    } else if width >= 14 {
        " F1/Esc Close"
    } else {
        " F1"
    };
    draw_reversed_bar(frame, area, hints, None, false);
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
    frame: &mut Frame,
    area: Rect,
    left: &str,
    right: Option<&str>,
    bold_left: bool,
) {
    let width = usize::from(area.width);
    let base = Style::new().add_modifier(Modifier::REVERSED);
    let left_style = if bold_left {
        base.add_modifier(Modifier::BOLD)
    } else {
        base
    };
    let buf = frame.buffer_mut();
    buf.set_stringn(area.x, area.y, " ".repeat(width), width, base);
    buf.set_stringn(area.x, area.y, left, width, left_style);

    if let Some(right_text) = right {
        let left_w = left.width();
        let right_w = right_text.width();
        if left_w + 1 + right_w <= width {
            let right_x = area.x + (width - right_w) as u16;
            buf.set_stringn(right_x, area.y, right_text, right_w, base);
        }
    }
}

fn draw_help_row(
    frame: &mut Frame,
    start_x: u16,
    y: u16,
    max_width: u16,
    row: &HelpRow,
) {
    let buf = frame.buffer_mut();
    let mut x = start_x;
    let limit = start_x.saturating_add(max_width);
    for span in &row.spans {
        if x >= limit {
            break;
        }
        let avail = usize::from(limit - x);
        let style = span_style(span.kind);
        let (end_x, _) = buf.set_stringn(x, y, &span.text, avail, style);
        x = end_x;
    }
}

fn span_style(kind: SpanKind) -> Style {
    match kind {
        SpanKind::Plain | SpanKind::Description => Style::new(),
        SpanKind::Heading => Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        SpanKind::Rule | SpanKind::Separator => Style::new().add_modifier(Modifier::DIM),
        SpanKind::Key => Style::new().add_modifier(Modifier::BOLD),
    }
}

#[cfg(test)]
mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::style::Color;
    use ratatui::style::Modifier;

    use crate::help::HelpPane;

    #[test]
    fn help_pane_renders_header_sections_footer_and_handles_tiny_sizes() {
        let mut pane = HelpPane::default();
        pane.open();

        // Standard 80x24 rendering: header, section headings, shortcut keys,
        // and footer render cleanly.
        let view = pane.view(80, 24);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| super::draw_help_pane(frame, &view))
            .unwrap();
        let buf = terminal.backend().buffer();
        let header: String = (0..80).map(|x| buf[(x, 0)].symbol()).collect();
        let footer: String = (0..80).map(|x| buf[(x, 23)].symbol()).collect();
        assert!(header.starts_with(" Keyboard Shortcuts"));
        assert!(header.contains("1-22 /"));
        assert!(buf[(0, 0)].modifier.contains(Modifier::REVERSED));
        assert!(footer.contains("F1/Esc/q Close"));
        assert!(buf[(0, 23)].modifier.contains(Modifier::REVERSED));

        let first_heading: String = (0..80).map(|x| buf[(x, 1)].symbol()).collect();
        assert!(first_heading.contains("Files and Tabs"));
        assert_eq!(buf[(1, 1)].fg, Color::Cyan);
        assert!(buf[(1, 1)].modifier.contains(Modifier::BOLD));

        // Wide 120x48 terminal renders two-column separator and "All"
        // indicator.
        let wide_view = pane.view(120, 48);
        let mut wide_term = Terminal::new(TestBackend::new(120, 48)).unwrap();
        wide_term
            .draw(|frame| super::draw_help_pane(frame, &wide_view))
            .unwrap();
        let wide_buf = wide_term.backend().buffer();
        let wide_header: String = (0..120).map(|x| wide_buf[(x, 0)].symbol()).collect();
        assert!(wide_header.contains("All"));
        let row1: String = (0..120).map(|x| wide_buf[(x, 1)].symbol()).collect();
        assert!(row1.contains("Files and Tabs"));
        assert!(row1.contains("│"));
        assert!(row1.contains("Navigation"));

        // Tiny widths and heights never panic.
        for (w, h) in [(0, 0), (1, 1), (5, 1), (10, 2), (20, 3), (35, 8)] {
            let tiny_view = pane.view(w, h);
            let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
            term.draw(|frame| super::draw_help_pane(frame, &tiny_view))
                .unwrap();
        }
    }
}
