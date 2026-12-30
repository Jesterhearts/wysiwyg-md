use std::ops::Range;

use unicode_segmentation::GraphemeCursor;

/// Source byte boundaries for a Markdown element whose delimiters are currently
/// collapsed on screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct HiddenSyntaxSpan {
    pub(super) outer: Range<usize>,
    pub(super) inner: Range<usize>,
}

fn is_grapheme_boundary(
    text: &str,
    offset: usize,
) -> bool {
    if offset == 0 || offset == text.len() {
        return true;
    }
    if !text.is_char_boundary(offset) {
        return false;
    }
    let bytes = text.as_bytes();
    if bytes[offset - 1].is_ascii()
        && bytes[offset].is_ascii()
        && !(bytes[offset - 1] == b'\r' && bytes[offset] == b'\n')
    {
        return true;
    }
    let mut cursor = GraphemeCursor::new(offset, text.len(), true);
    matches!(cursor.is_boundary(text, 0), Ok(true))
}

fn snap_grapheme_forward(
    text: &str,
    offset: usize,
) -> usize {
    if offset >= text.len() || !text.is_char_boundary(offset) || is_grapheme_boundary(text, offset)
    {
        return offset;
    }
    let mut cursor = GraphemeCursor::new(offset, text.len(), true);
    cursor
        .next_boundary(text, 0)
        .ok()
        .flatten()
        .unwrap_or(text.len())
}

/// Aligns hidden span boundaries to Unicode grapheme boundaries so
/// delimiter-aware selection never splits a combining sequence (such as
/// `[\u{301}abc](url)` or `[abc](url)\u{301}`), then sorts and deduplicates
/// the spans.
pub(super) fn normalize_hidden_spans(
    text: &str,
    spans: &mut Vec<HiddenSyntaxSpan>,
) {
    spans.retain_mut(|span| {
        let mut outer_start = span.outer.start;
        let outer_end = snap_grapheme_forward(text, span.outer.end);
        let inner_start = snap_grapheme_forward(text, span.inner.start).min(outer_end);
        let inner_end = snap_grapheme_forward(text, span.inner.end)
            .max(inner_start)
            .min(outer_end);
        if outer_start <= text.len() && !is_grapheme_boundary(text, outer_start) {
            outer_start = inner_start;
        }
        span.outer = outer_start..outer_end;
        span.inner = inner_start..inner_end;
        outer_start <= inner_start
            && inner_start <= inner_end
            && inner_end <= outer_end
            && (outer_start < inner_start || inner_end < outer_end)
    });
    spans.sort_unstable_by_key(|s| (s.outer.start, s.outer.end, s.inner.start, s.inner.end));
    spans.dedup();
}

/// Coalesces touching or overlapping zero-visible-text spans (such as
/// backslash hard breaks or links whose label merged into `[`) into disjoint
/// sorted ranges for O(log N) boundary stepping.
fn merge_empty_spans(spans: &[HiddenSyntaxSpan]) -> Vec<Range<usize>> {
    let mut ranges: Vec<Range<usize>> = spans
        .iter()
        .filter(|s| s.inner.is_empty() && s.outer.start < s.outer.end)
        .map(|s| s.outer.clone())
        .collect();
    ranges.sort_unstable_by_key(|r| (r.start, r.end));
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
    for r in ranges {
        if let Some(last) = merged.last_mut()
            && r.start <= last.end
        {
            last.end = last.end.max(r.end);
        } else {
            merged.push(r);
        }
    }
    merged
}

fn strip_empty_left(
    merged_empty: &[Range<usize>],
    pos: usize,
) -> usize {
    let idx = merged_empty.partition_point(|r| r.start < pos);
    if idx > 0 && pos <= merged_empty[idx - 1].end {
        merged_empty[idx - 1].start
    } else {
        pos
    }
}

fn strip_empty_right(
    merged_empty: &[Range<usize>],
    pos: usize,
) -> usize {
    let idx = merged_empty.partition_point(|r| r.end <= pos);
    if idx < merged_empty.len() && merged_empty[idx].start <= pos {
        merged_empty[idx].end
    } else {
        pos
    }
}

/// Balances selection endpoints against collapsed Markdown AST spans.
///
/// Visual drags already pass interior glyph boundaries from `Row::hit` /
/// `Row::hit_end` (for example `7..19` for `Example Site` inside
/// `[Example Site](url)`). The core rule expands any collapsed span whose full
/// visible interior (`inner`) is covered to its full AST `outer` range,
/// innermost to outermost. The boundary steps before and after expansion
/// handle single-offset caret Shift-extensions (such as `Home` + Shift-click
/// or clicking after a link + Shift-click) and endpoints inside multiline
/// hidden delimiters.
///
/// Design note: this function is intentionally stateless and operates only on
/// spans that are currently collapsed on screen. Within one continuous drag
/// gesture, `DragMode::Character` remembers the anchor cell's interior
/// `(anchor_start, anchor_end)` pair so dragging between partial and full
/// selection stays reversible. Once a gesture finishes and reveals a span,
/// subsequent separate Shift commands extend from the now-visible anchor.
pub(super) fn resolve_hidden_selection(
    spans: &[HiddenSyntaxSpan],
    raw_anchor: usize,
    raw_cursor: usize,
) -> (usize, usize) {
    if raw_anchor == raw_cursor || spans.is_empty() {
        return (raw_anchor, raw_cursor);
    }
    let forward = raw_anchor < raw_cursor;
    let (mut lo, mut hi) = if forward {
        (raw_anchor, raw_cursor)
    } else {
        (raw_cursor, raw_anchor)
    };

    let merged_empty = merge_empty_spans(spans);
    let mut by_start: Vec<&HiddenSyntaxSpan> =
        spans.iter().filter(|s| !s.inner.is_empty()).collect();
    by_start.sort_unstable_by(|a, b| {
        a.outer
            .start
            .cmp(&b.outer.start)
            .then_with(|| b.outer.end.cmp(&a.outer.end))
    });

    // Step 1: Stop the exclusive right edge before any contiguous hidden
    // opening delimiters or zero-visible-text spans.
    let prev_empty = strip_empty_left(&merged_empty, hi);
    if prev_empty >= lo {
        hi = prev_empty;
    }
    for s in by_start.iter().rev() {
        if s.outer.start < lo {
            break;
        }
        if s.outer.start < hi && hi <= s.inner.start {
            hi = s.outer.start;
            let prev_empty = strip_empty_left(&merged_empty, hi);
            if prev_empty >= lo {
                hi = prev_empty;
            }
        }
    }
    if lo == hi {
        return (lo, hi);
    }

    // Step 2: Shrink the right edge inside a collapsed closing delimiter when
    // the selection starts strictly inside that element (for example,
    // Shift-clicking backward from `outer.end` into the middle of a link).
    let mut lo_outside = lo;
    let mut probe = strip_empty_left(&merged_empty, lo_outside);
    for s in by_start.iter().rev() {
        if s.outer.start < probe && probe <= s.inner.start {
            lo_outside = s.outer.start;
            probe = strip_empty_left(&merged_empty, lo_outside);
        }
    }
    let mut shrink_hi: Vec<&HiddenSyntaxSpan> = by_start
        .iter()
        .copied()
        .filter(|s| s.inner.end < s.outer.end && s.outer.start < lo_outside && s.inner.end >= lo)
        .collect();
    shrink_hi.sort_unstable_by_key(|s| s.inner.end);
    for s in shrink_hi.iter().rev() {
        if s.inner.end < hi && hi <= s.outer.end {
            hi = s.inner.end;
            let prev_empty = strip_empty_left(&merged_empty, hi);
            if prev_empty >= lo {
                hi = prev_empty;
            }
        }
    }

    // Step 3: Core AST expansion -- whenever `lo..hi` covers all visible
    // interior text of a collapsed span, expand to its full `outer` range,
    // innermost to outermost.
    let mut by_len = by_start.clone();
    by_len.sort_unstable_by_key(|s| s.outer.len());
    for s in &by_len {
        let lo_eff = strip_empty_left(&merged_empty, lo);
        let hi_eff = strip_empty_right(&merged_empty, hi);
        if lo_eff <= s.inner.start && s.inner.end <= hi_eff {
            lo = lo.min(s.outer.start);
            hi = hi.max(s.outer.end);
        }
    }

    // Step 4: Advance the left edge past a collapsed opening delimiter when
    // ending strictly inside that element (for example after `Home`), past
    // contiguous zero-visible-text spans at the left edge, or past a multiline
    // closing delimiter when `lo` landed inside it.
    let mut advance_lo: Vec<(usize, usize)> = Vec::new();
    for s in &by_start {
        if s.outer.start < s.inner.start && s.inner.start < hi && hi < s.outer.end {
            advance_lo.push((s.outer.start, s.inner.start));
        }
        if s.inner.end < s.outer.end {
            let target = s.outer.end.min(hi);
            if s.inner.end < target {
                advance_lo.push((s.inner.end + 1, target));
            }
        }
    }
    for r in &merged_empty {
        if r.end < hi {
            advance_lo.push((r.start, r.end));
        }
    }
    advance_lo.sort_unstable_by_key(|&(_, target)| target);
    for &(min_lo, target) in &advance_lo {
        if target <= lo {
            continue;
        }
        if min_lo <= lo {
            lo = target;
        }
    }

    if forward { (lo, hi) } else { (hi, lo) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_hidden_selection_balances_collapsed_delimiters_in_both_directions() {
        // `Visit [Example Site](url) today`
        let link = [HiddenSyntaxSpan {
            outer: 6..25,
            inner: 7..19,
        }];
        // Interior hits (`7..19`) and outer-end Shift-clicks (`7..25`) both
        // expand to the full link `6..25` in both directions.
        assert_eq!(resolve_hidden_selection(&link, 7, 19), (6, 25));
        assert_eq!(resolve_hidden_selection(&link, 19, 7), (25, 6));
        assert_eq!(resolve_hidden_selection(&link, 7, 25), (6, 25));
        assert_eq!(resolve_hidden_selection(&link, 25, 7), (25, 6));
        assert_eq!(resolve_hidden_selection(&link, 7, 14), (7, 14));
        assert_eq!(resolve_hidden_selection(&link, 14, 7), (14, 7));
        assert_eq!(resolve_hidden_selection(&link, 15, 19), (15, 19));
        assert_eq!(resolve_hidden_selection(&link, 19, 15), (19, 15));
        assert_eq!(resolve_hidden_selection(&link, 15, 25), (15, 19));
        assert_eq!(resolve_hidden_selection(&link, 25, 15), (19, 15));
        assert_eq!(resolve_hidden_selection(&link, 0, 7), (0, 6));
        assert_eq!(resolve_hidden_selection(&link, 7, 0), (6, 0));
        assert_eq!(resolve_hidden_selection(&link, 6, 14), (7, 14));
        assert_eq!(resolve_hidden_selection(&link, 14, 6), (14, 7));

        // Nested `[**bold** tail](url)`
        let nested = [
            HiddenSyntaxSpan {
                outer: 0..20,
                inner: 1..14,
            },
            HiddenSyntaxSpan {
                outer: 1..9,
                inner: 3..7,
            },
        ];
        assert_eq!(resolve_hidden_selection(&nested, 3, 14), (0, 20));
        assert_eq!(resolve_hidden_selection(&nested, 14, 3), (20, 0));
        assert_eq!(resolve_hidden_selection(&nested, 3, 20), (0, 20));
        assert_eq!(resolve_hidden_selection(&nested, 20, 3), (20, 0));
        assert_eq!(resolve_hidden_selection(&nested, 3, 7), (1, 9));
        assert_eq!(resolve_hidden_selection(&nested, 7, 3), (9, 1));
        assert_eq!(resolve_hidden_selection(&nested, 3, 9), (1, 9));
        assert_eq!(resolve_hidden_selection(&nested, 9, 3), (9, 1));
        assert_eq!(resolve_hidden_selection(&nested, 3, 6), (3, 6));
        assert_eq!(resolve_hidden_selection(&nested, 0, 7), (1, 9));
        assert_eq!(resolve_hidden_selection(&nested, 0, 5), (3, 5));

        // Nested at the end: `[head **bold**](url)`
        let nested_end = [
            HiddenSyntaxSpan {
                outer: 0..20,
                inner: 1..14,
            },
            HiddenSyntaxSpan {
                outer: 6..14,
                inner: 8..12,
            },
        ];
        assert_eq!(resolve_hidden_selection(&nested_end, 8, 12), (6, 14));
        assert_eq!(resolve_hidden_selection(&nested_end, 12, 8), (14, 6));
        assert_eq!(resolve_hidden_selection(&nested_end, 8, 20), (6, 14));
        assert_eq!(resolve_hidden_selection(&nested_end, 20, 8), (14, 6));
        assert_eq!(resolve_hidden_selection(&nested_end, 1, 12), (0, 20));
        assert_eq!(resolve_hidden_selection(&nested_end, 12, 1), (20, 0));
        assert_eq!(resolve_hidden_selection(&nested_end, 1, 20), (0, 20));
        assert_eq!(resolve_hidden_selection(&nested_end, 20, 1), (20, 0));

        // Adjacent spans: `**foo**[bar](url)` -> strong 0..7 (2..5), link 7..17 (8..11).
        let adjacent = [
            HiddenSyntaxSpan {
                outer: 0..7,
                inner: 2..5,
            },
            HiddenSyntaxSpan {
                outer: 7..17,
                inner: 8..11,
            },
        ];
        assert_eq!(resolve_hidden_selection(&adjacent, 2, 5), (0, 7));
        assert_eq!(resolve_hidden_selection(&adjacent, 5, 2), (7, 0));
        assert_eq!(resolve_hidden_selection(&adjacent, 8, 11), (7, 17));
        assert_eq!(resolve_hidden_selection(&adjacent, 11, 8), (17, 7));
        assert_eq!(resolve_hidden_selection(&adjacent, 3, 5), (3, 5));
        assert_eq!(resolve_hidden_selection(&adjacent, 3, 8), (3, 5));
        assert_eq!(resolve_hidden_selection(&adjacent, 8, 3), (5, 3));

        // Empty hidden span nested after an opening delimiter: `**[\u{301}](x)bar**`.
        let empty_nested = [
            HiddenSyntaxSpan {
                outer: 0..15,
                inner: 2..13,
            },
            HiddenSyntaxSpan {
                outer: 2..10,
                inner: 5..5,
            },
        ];
        assert_eq!(resolve_hidden_selection(&empty_nested, 0, 11), (10, 11));
        assert_eq!(resolve_hidden_selection(&empty_nested, 11, 0), (11, 10));
        assert_eq!(resolve_hidden_selection(&empty_nested, 10, 13), (0, 15));
        assert_eq!(resolve_hidden_selection(&empty_nested, 13, 10), (15, 0));
        assert_eq!(resolve_hidden_selection(&empty_nested, 0, 10), (0, 0));

        // Multiline link closing delimiter: `[abc](url\n "title") rest`
        // (outer 0..20, inner 1..4, row 0 ends at 9 inside closing 4..20).
        let multiline_link = [HiddenSyntaxSpan {
            outer: 0..20,
            inner: 1..4,
        }];
        assert_eq!(resolve_hidden_selection(&multiline_link, 1, 4), (0, 20));
        assert_eq!(resolve_hidden_selection(&multiline_link, 4, 1), (20, 0));
        assert_eq!(resolve_hidden_selection(&multiline_link, 2, 4), (2, 4));
        assert_eq!(resolve_hidden_selection(&multiline_link, 4, 2), (4, 2));
        assert_eq!(resolve_hidden_selection(&multiline_link, 9, 25), (20, 25));
        assert_eq!(resolve_hidden_selection(&multiline_link, 25, 9), (25, 20));
    }

    #[test]
    fn resolve_hidden_selection_handles_many_adjacent_empty_spans_linearly() {
        let count = 5_000usize;
        let mut spans = Vec::with_capacity(count + 1);
        let empty_end = 2 + count * 5;
        let total_end = empty_end + 5;
        spans.push(HiddenSyntaxSpan {
            outer: 0..total_end,
            inner: 2..(empty_end + 3),
        });
        for i in 0..count {
            let start = 2 + i * 5;
            spans.push(HiddenSyntaxSpan {
                outer: start..(start + 5),
                inner: (start + 1)..(start + 1),
            });
        }
        assert_eq!(
            resolve_hidden_selection(&spans, empty_end, empty_end + 3),
            (0, total_end)
        );
        assert_eq!(
            resolve_hidden_selection(&spans, 0, empty_end + 1),
            (empty_end, empty_end + 1)
        );
    }
}
