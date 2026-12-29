use unicode_width::UnicodeWidthStr;

/// Laid-out unscaled cell width and optional OSC 66 explicit width (`w=`)
/// override for a single grapheme cluster.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct GlyphWidth {
    /// Unscaled terminal cell width before multiplying by `row.scale`.
    pub(crate) base_width: u8,
    /// When `Some(w)`, the renderer emits OSC 66 with `w=<w>` so the terminal
    /// allocates `w * scale` cells for the glyph instead of its default width.
    pub(crate) explicit_width: Option<u8>,
}

/// Returns whether `ch` is in the permitlist of single-width Unicode symbols
/// that commonly render across two cells and should request OSC 66 `w=2`.
///
/// Box Drawing (`U+2500..=U+257F`), Block Elements (`U+2580..=U+259F`), and
/// small UI shapes (bullets, triangles, twisties, arrows, and en-dashes) are
/// intentionally excluded so borders, rules, and chrome remain single-cell.
pub(crate) fn is_explicit_double_width_char(ch: char) -> bool {
    matches!(
        ch,
        // Wide dashes (em-dash, horizontal bar, two-em dash, three-em dash).
        '\u{2014}'..='\u{2015}'
            | '\u{2E3A}'..='\u{2E3B}'
            // Miscellaneous Symbols (includes ballot boxes U+2610..=U+2612).
            | '\u{2600}'..='\u{26FF}'
            // Dingbats.
            | '\u{2700}'..='\u{27BF}'
            // Large Geometric Shapes (squares, circles, diamonds, quadrants).
            | '\u{25A0}'..='\u{25A9}'
            | '\u{25C6}'..='\u{25C9}'
            | '\u{25CB}'
            | '\u{25CD}'..='\u{25D5}'
            | '\u{25E7}'..='\u{25EB}'
            | '\u{25EF}'
            | '\u{25F0}'..='\u{25F7}'
            | '\u{25FB}'..='\u{25FC}'
    )
}

/// Measures a single printable grapheme cluster.
///
/// Only upgrades a grapheme to 2 cells with `explicit_width: Some(2)` when:
/// - the terminal supports OSC 66 explicit width (`explicit_width_enabled`),
/// - `unicode-width` reports width 1 (already-wide emoji and CJK need no
///   override),
/// - the grapheme does not carry Variation Selector-15 (`U+FE0E`) forcing text
///   presentation, and
/// - the leading scalar is in [`is_explicit_double_width_char`].
pub(crate) fn measure_glyph(
    symbol: &str,
    explicit_width_enabled: bool,
) -> GlyphWidth {
    let base = symbol.width().min(usize::from(u8::MAX)) as u8;
    if explicit_width_enabled
        && base == 1
        && !symbol.contains('\u{FE0E}')
        && symbol
            .chars()
            .next()
            .is_some_and(is_explicit_double_width_char)
    {
        GlyphWidth {
            base_width: 2,
            explicit_width: Some(2),
        }
    } else {
        GlyphWidth {
            base_width: base,
            explicit_width: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::GlyphWidth;
    use super::measure_glyph;

    #[test]
    fn permitlist_widens_only_when_enabled_and_single_width() {
        for symbol in [
            "\u{2014}", // em-dash
            "\u{2015}", // horizontal bar
            "\u{2E3A}", // two-em dash
            "\u{2E3B}", // three-em dash
            "\u{2610}", // ballot box
            "\u{2611}", // ballot box with check
            "\u{2612}", // ballot box with X
            "\u{2600}", // black sun with rays
            "\u{26FF}", // end of Miscellaneous Symbols
            "\u{2700}", // start of Dingbats
            "\u{2713}", // check mark
            "\u{27BE}", // open-outlined rightwards arrow (Dingbats)
            "\u{25A0}", // black square
            "\u{25C6}", // black diamond
            "\u{25CB}", // white circle
            "\u{25CF}", // black circle
            "\u{25E9}", // square with upper left diagonal half black
            "\u{25EF}", // large circle
            "\u{25F0}", // white square with upper left quadrant
            "\u{25FB}", // white medium square
            "\u{25FC}", // black medium square
        ] {
            assert_eq!(
                measure_glyph(symbol, true),
                GlyphWidth {
                    base_width: 2,
                    explicit_width: Some(2),
                },
                "expected explicit width 2 for {symbol:?}"
            );
            assert_eq!(
                measure_glyph(symbol, false),
                GlyphWidth {
                    base_width: 1,
                    explicit_width: None,
                },
                "expected plain width 1 when disabled for {symbol:?}"
            );
        }
    }

    #[test]
    fn excluded_ranges_vs15_and_already_wide_glyphs_do_not_override() {
        // Excluded single-width symbols stay 1 cell without OSC 66.
        for symbol in [
            "a",
            "-",
            "\u{2013}",         // en-dash
            "\u{2022}",         // bullet
            "\u{2192}",         // rightwards arrow
            "\u{2500}",         // box drawing horizontal
            "\u{2502}",         // box drawing vertical
            "\u{2588}",         // block element full block
            "\u{258C}",         // left half block
            "\u{25AA}",         // black small square
            "\u{25AB}",         // white small square
            "\u{25B2}",         // up triangle
            "\u{25B8}",         // right twisty
            "\u{25BE}",         // down twisty
            "\u{25E6}",         // white bullet
            "\u{2600}\u{FE0E}", // sun with VS15 text presentation
            "\u{2611}\u{FE0E}", // checked box with VS15 text presentation
            "\u{2714}\u{FE0E}", // heavy check mark with VS15
        ] {
            assert_eq!(
                measure_glyph(symbol, true),
                GlyphWidth {
                    base_width: 1,
                    explicit_width: None,
                },
                "expected no override for {symbol:?}"
            );
        }

        // Already-wide glyphs keep width 2 with explicit_width: None.
        for symbol in [
            "\u{754C}",         // CJK ideograph
            "\u{2611}\u{FE0F}", // ballot box with check + VS16 emoji
            "\u{2705}",         // white heavy check mark (emoji presentation)
            "\u{27BF}",         // double curly loop (emoji presentation)
        ] {
            assert_eq!(
                measure_glyph(symbol, true),
                GlyphWidth {
                    base_width: 2,
                    explicit_width: None,
                },
                "expected native width 2 without override for {symbol:?}"
            );
        }

        // Expanded tab keeps width 4 without override.
        assert_eq!(
            measure_glyph("    ", true),
            GlyphWidth {
                base_width: 4,
                explicit_width: None,
            }
        );
    }
}
