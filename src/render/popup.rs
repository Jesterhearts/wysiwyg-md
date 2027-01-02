//! Shared floating-popup box drawing and text clipping helpers used by the
//! command palette and cached-changes recovery dialog.

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::Screen;
use crate::style::Style;

#[allow(clippy::too_many_arguments)]
pub(super) fn draw_top_border(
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
pub(super) fn draw_bottom_border(
    screen: &mut Screen,
    x: u16,
    y: u16,
    width: u16,
    hint: &str,
    error: Option<&str>,
    has_more_below: bool,
    border_style: Style,
    hint_style: Style,
    error_style: Style,
) {
    let inner_width = usize::from(width - 2);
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
            let safe = sanitize_single_line(err);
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

pub(super) fn draw_separator(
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

pub(super) fn draw_blank_row(
    screen: &mut Screen,
    x: u16,
    y: u16,
    width: u16,
    border_style: Style,
    fill_style: Style,
) {
    let inner_width = usize::from(width - 2);
    screen.set_string(x, y, "│", border_style);
    screen.set_stringn(x + 1, y, " ".repeat(inner_width), inner_width, fill_style);
    screen.set_string(x + width - 1, y, "│", border_style);
}

pub(super) fn sanitize_single_line(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

pub(super) fn clip_to_width(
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

pub(super) fn clip_left_with_ellipsis(
    text: &str,
    budget: usize,
) -> String {
    if text.width() <= budget {
        return text.to_owned();
    }
    let prefix = "...";
    if budget <= prefix.len() {
        return clip_to_width(prefix, budget);
    }
    let keep = budget - prefix.len();
    let mut kept = Vec::new();
    let mut used = 0usize;
    for grapheme in text.graphemes(true).rev() {
        let w = grapheme.width();
        if used + w > keep {
            break;
        }
        kept.push(grapheme);
        used += w;
    }
    kept.reverse();
    let mut out = String::with_capacity(prefix.len() + kept.iter().map(|g| g.len()).sum::<usize>());
    out.push_str(prefix);
    for grapheme in kept {
        out.push_str(grapheme);
    }
    out
}
