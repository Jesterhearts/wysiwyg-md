use super::Screen;
use crate::scrollbar::ScrollbarView;
use crate::theme::Theme;

/// Shaded track glyph (LIGHT SHADE) for unfilled scrollbar rows.
pub(crate) const TRACK_GLYPH: &str = "\u{2591}";

/// Solid thumb glyph (FULL BLOCK) for the active viewport position.
pub(crate) const THUMB_GLYPH: &str = "\u{2588}";

/// Paints the right-edge vertical scrollbar (shaded track with solid thumb)
/// across body rows `y_offset..y_offset + body_height`.
///
/// Leaves the reserved column blank when the document fits on screen
/// (`scrollbar.thumb.is_none()`) so short files stay uncluttered while
/// avoiding text reflow when content grows past one screen.
pub(super) fn draw_scrollbar(
    screen: &mut Screen,
    y_offset: u16,
    body_height: u16,
    scrollbar: &ScrollbarView,
    theme: &Theme,
) {
    let Some(col) = scrollbar.layout.column else {
        return;
    };
    let Some(thumb) = scrollbar.thumb else {
        return;
    };
    if col >= screen.width() || body_height == 0 {
        return;
    }

    let area_height = screen.height();
    let track_style = theme.scrollbar_track_style();
    let thumb_style = theme.scrollbar_thumb_style();
    let thumb_end = thumb.top.saturating_add(thumb.height);

    for rel_y in 0..body_height {
        let y = y_offset.saturating_add(rel_y);
        if y >= area_height {
            break;
        }
        let in_thumb = rel_y >= thumb.top && rel_y < thumb_end;
        let (glyph, style) = if in_thumb {
            (THUMB_GLYPH, thumb_style)
        } else {
            (TRACK_GLYPH, track_style)
        };
        screen.set_string(col, y, glyph, style);
    }
}
