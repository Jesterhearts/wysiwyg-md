use std::ops::Range;

use md_syntax::DocumentTree;
use md_syntax::InlineList;
use md_syntax::InlineNodeKind;
use md_syntax::SyntaxKind;
use md_syntax::TextRange;

use super::EditDelta;
use super::EditOp;
use super::doc::BlockSlice;
use super::doc::EditableBlock;
use super::doc::RefDefsIndex;
use super::doc::any_overlapping_inline;
use super::doc::body_start;
use super::doc::collect_editable_blocks;
use super::doc::crosses_inline_span;
use super::doc::cursor_in_atomic_inline;
use super::doc::cursor_in_code_span;
use super::doc::cursor_in_parsed_delimiter;
use super::doc::cursor_leaf_inlines;
use super::doc::enclosing_open_bracket;
use super::doc::exact_inline_match;
use super::doc::find_enclosing_shortcut_label;
use super::doc::in_frontmatter;
use super::doc::inline_matches_marker;
use super::doc::innermost_enclosing_inline;
use super::doc::is_escaped_at;
use super::doc::is_excluded_at_cursor;
use super::doc::is_inline_span_node;
use super::doc::local_block_context;
use super::doc::needs_leading_backslash_escape;
use super::doc::neighbor_style_signature;
use super::doc::neighbor_styles_preserved;
use super::doc::noop_edit;
use super::doc::overlapping_marker_spans;
use super::doc::overlapping_ref_links;
use super::doc::overlaps_atomic_interior;
use super::doc::overlaps_code_interior;
use super::doc::overlaps_inline_delimiter;
use super::doc::preserve_ref_link;
use super::doc::range_overlaps_parsed_delimiter;
use super::doc::surrounding_code_span;
use super::doc::trim_range;
use super::doc::would_create_frontmatter;
use crate::markdown;
use crate::selection::Selection;

fn is_emphasis_marker(marker: &str) -> bool {
    matches!(marker, "*" | "**")
}

fn is_styled_marker(marker: &str) -> bool {
    matches!(marker, "*" | "**" | "~~" | "++" | "==")
}

pub fn toggle_inline(
    source: &str,
    tree: &DocumentTree,
    selection: Selection,
    marker: &str,
) -> EditOp {
    let range = selection.range();
    let m = marker.len();
    let body_start = body_start(tree);
    if !range.is_empty() {
        if range.end <= body_start {
            return EditOp {
                range: range.start..range.start,
                replacement: String::new(),
                selection,
                deltas: None,
            };
        }
        let clipped = range.start.max(body_start)..range.end;
        let trimmed = trim_range(source, &clipped);
        if trimmed.is_empty() {
            return EditOp {
                range: range.start..range.start,
                replacement: String::new(),
                selection,
                deltas: None,
            };
        }
        let blocks = collect_editable_blocks(tree, source, &clipped);
        if blocks.is_empty() {
            return EditOp {
                range: range.start..range.start,
                replacement: String::new(),
                selection,
                deltas: None,
            };
        }
        let ref_defs = RefDefsIndex::from_tree(tree);
        if blocks.len() >= 2 {
            return toggle_inline_blocks(source, body_start, selection, &blocks, &ref_defs, marker);
        }
        let block = &blocks[0];
        let ctx = BlockSlice {
            source,
            body_start,
            span: &block.full_span,
            table_cell: block.table_cell,
            inlines: &block.inlines,
            ref_defs: &ref_defs,
        };
        if block.target != trimmed {
            return toggle_inline_single(ctx, &block.target, &block.target, marker);
        }
        return toggle_inline_single(ctx, &clipped, &trimmed, marker);
    }

    let cursor = range.start;
    if in_frontmatter(source, body_start, cursor) {
        return EditOp {
            range: cursor..cursor,
            replacement: String::new(),
            selection,
            deltas: None,
        };
    }
    let leaf_inlines = cursor_leaf_inlines(tree, cursor);
    if is_excluded_at_cursor(tree, source, body_start, cursor)
        || is_escaped_at(source, cursor)
        || leaf_inlines.as_ref().is_some_and(|inlines| {
            cursor_in_parsed_delimiter(cursor, inlines)
                || cursor_in_atomic_inline(cursor, inlines)
                || (is_styled_marker(marker) && cursor_in_code_span(cursor, inlines))
        })
    {
        return EditOp {
            range: cursor..cursor,
            replacement: String::new(),
            selection,
            deltas: None,
        };
    }
    let op = if has_surrounding_marker(source, &(cursor..cursor), leaf_inlines.as_ref(), marker)
        .is_some()
    {
        EditOp {
            range: cursor - m..cursor + m,
            replacement: String::new(),
            selection: Selection::at(cursor - m),
            deltas: None,
        }
    } else {
        let lead_bs = usize::from(needs_leading_backslash_escape(source, cursor));
        let lead = if lead_bs > 0 { "\\" } else { "" };
        EditOp {
            range: cursor..cursor,
            replacement: format!("{lead}{marker}{marker}"),
            selection: Selection::at(cursor + lead_bs + m),
            deltas: None,
        }
    };
    let op = preserve_ref_link(source, op, leaf_inlines.as_ref());
    if would_create_frontmatter(source, body_start, &op.range, &op.replacement) {
        return EditOp {
            range: cursor..cursor,
            replacement: String::new(),
            selection,
            deltas: None,
        };
    }
    op
}

fn toggle_inline_single(
    ctx: BlockSlice<'_>,
    range: &Range<usize>,
    trimmed: &Range<usize>,
    marker: &str,
) -> EditOp {
    let op = toggle_inline_single_inner(ctx, range, trimmed, marker);
    preserve_ref_link(ctx.source, op, Some(ctx.inlines))
}

fn toggle_inline_single_inner(
    ctx: BlockSlice<'_>,
    range: &Range<usize>,
    trimmed: &Range<usize>,
    marker: &str,
) -> EditOp {
    let source = ctx.source;
    let m = marker.len();
    if overlaps_atomic_interior(trimmed, ctx.inlines)
        || overlaps_atomic_interior(range, ctx.inlines)
    {
        return noop_edit(range);
    }
    if is_styled_marker(marker) {
        // Avoid treating literal markers inside a code span as style
        // delimiters or injecting markers inside backticks. If the selection
        // matches a code span's full inner content, expand to wrap/unwrap the
        // entire code span instead.
        if let Some((code_outer, _)) = surrounding_code_span(source, trimmed, ctx.inlines) {
            return toggle_inline_single_inner(ctx, &code_outer, &code_outer, marker);
        }
        if overlaps_code_interior(trimmed, ctx.inlines)
            || overlaps_code_interior(range, ctx.inlines)
        {
            return noop_edit(range);
        }
    }
    if has_enclosed_marker(source, range, ctx.inlines, marker) {
        let inner_range = range.start + m..range.end - m;
        return unwrap_emphasis(ctx, range, range, &inner_range, marker);
    }
    if let Some(outer) = has_surrounding_marker(source, range, Some(ctx.inlines), marker) {
        return unwrap_emphasis(ctx, range, &outer, range, marker);
    }
    if has_enclosed_marker(source, trimmed, ctx.inlines, marker) {
        let inner_range = trimmed.start + m..trimmed.end - m;
        return unwrap_emphasis(ctx, range, trimmed, &inner_range, marker);
    }
    if let Some(outer) = has_surrounding_marker(source, trimmed, Some(ctx.inlines), marker) {
        return unwrap_emphasis(ctx, range, &outer, trimmed, marker);
    }
    if is_styled_marker(marker) {
        if let Some(enclosing) = enclosing_emphasis_span(source, trimmed, ctx.inlines, marker) {
            return split_enclosing_emphasis(ctx, range, trimmed, &enclosing, marker);
        }
        if let Some(op) = merge_adjacent_emphasis(ctx, trimmed, marker) {
            return op;
        }
        if crosses_inline_span(trimmed, ctx.inlines)
            || overlaps_inline_delimiter(trimmed, ctx.inlines)
            || overlaps_inline_delimiter(range, ctx.inlines)
        {
            return noop_edit(range);
        }
    }
    let Some((replacement, delim_len, inner_sel)) = wrap_emphasis(ctx, trimmed, marker) else {
        return noop_edit(range);
    };
    EditOp {
        range: trimmed.clone(),
        replacement,
        selection: Selection {
            anchor: trimmed.start + delim_len + inner_sel.start,
            cursor: trimmed.start + delim_len + inner_sel.end,
            drag_reveal: None,
        },
        deltas: None,
    }
}

fn unwrap_emphasis(
    ctx: BlockSlice<'_>,
    orig_range: &Range<usize>,
    outer: &Range<usize>,
    inner_range: &Range<usize>,
    marker: &str,
) -> EditOp {
    let source = ctx.source;
    let inner = &source[inner_range.clone()];
    if !is_styled_marker(marker) {
        return EditOp {
            range: outer.clone(),
            replacement: inner.to_owned(),
            selection: Selection {
                anchor: outer.start,
                cursor: outer.start + inner.len(),
                drag_reveal: None,
            },
            deltas: None,
        };
    }

    let check = outer.start..outer.start + inner.len();
    if edit_valid_in_context(ctx, outer, inner, marker, &check, false) {
        return EditOp {
            range: outer.clone(),
            replacement: inner.to_owned(),
            selection: Selection {
                anchor: outer.start,
                cursor: outer.start + inner.len(),
                drag_reveal: None,
            },
            deltas: None,
        };
    }

    if is_emphasis_marker(marker)
        && let Some(op) = unwrap_converting_adjacent_underscores(ctx, outer, inner_range, marker)
    {
        return op;
    }

    // Removing emphasis immediately before a table cell pipe (`**x\\**|ok`)
    // would expose a trailing backslash that escapes `|` under GFM section
    // 4.10. Encode the final backslash as `&#92;` so the table column split
    // and rendered backslash stay intact.
    if ctx.in_table() && inner.ends_with('\\') && source.as_bytes().get(outer.end) == Some(&b'|') {
        let encoded = if let Some(head) = inner.strip_suffix("\\\\") {
            format!("{head}&#92;")
        } else {
            format!("{}&#92;", &inner[..inner.len() - 1])
        };
        let check = outer.start..outer.start + encoded.len();
        if edit_valid_in_context(ctx, outer, &encoded, marker, &check, false) {
            return EditOp {
                range: outer.clone(),
                replacement: encoded,
                selection: Selection {
                    anchor: check.start,
                    cursor: check.end,
                    drag_reveal: None,
                },
                deltas: None,
            };
        }
    }

    // Removing emphasis inside literal brackets (such as `[**foo**]` when
    // `[foo]: target.md` exists) can turn literal text into a reference link.
    // Escape the enclosing `[` so literal brackets stay intact.
    if !ctx.ref_defs.is_empty()
        && let Some(open) = enclosing_open_bracket(ctx, outer.start)
    {
        let edit_range = open..outer.end;
        let prefix_inner = &source[open + 1..outer.start];
        let replacement = format!("\\[{prefix_inner}{inner}");
        let check_start = open + 2 + prefix_inner.len();
        let check = check_start..check_start + inner.len();
        if edit_valid_in_context(ctx, &edit_range, &replacement, marker, &check, false) {
            return EditOp {
                range: edit_range,
                replacement,
                selection: Selection {
                    anchor: check.start,
                    cursor: check.end,
                    drag_reveal: None,
                },
                deltas: None,
            };
        }
    }

    // Removing emphasis at the start of a block (such as `**# title**` or
    // `**- item**`) can turn literal punctuation into block syntax. Escape
    // the leading block marker so the paragraph keeps its visible content.
    if let Some(escaped) = escape_leading_block_marker(inner) {
        let check = outer.start..outer.start + escaped.len();
        if edit_valid_in_context(ctx, outer, &escaped, marker, &check, false) {
            return EditOp {
                range: outer.clone(),
                replacement: escaped,
                selection: Selection {
                    anchor: check.start,
                    cursor: check.end,
                    drag_reveal: None,
                },
                deltas: None,
            };
        }
    }
    noop_edit(orig_range)
}

fn escape_leading_block_marker(inner: &str) -> Option<String> {
    let first = inner.as_bytes().first().copied()?;
    if matches!(first, b'#' | b'-' | b'+' | b'*' | b'>' | b'`' | b'~') {
        return Some(format!("\\{inner}"));
    }
    let digits = inner.bytes().take_while(u8::is_ascii_digit).count();
    if (1..=9).contains(&digits)
        && inner
            .as_bytes()
            .get(digits)
            .is_some_and(|&b| b == b'.' || b == b')')
    {
        return Some(format!("{}\\{}", &inner[..digits], &inner[digits..]));
    }
    None
}

fn underscore_span_star_candidates(
    source: &str,
    span: &Range<usize>,
) -> Vec<String> {
    let raw = &source[span.clone()];
    let left_run = raw.bytes().take_while(|&b| b == b'_').count();
    let right_run = raw.bytes().rev().take_while(|&b| b == b'_').count();
    let run = left_run.min(right_run);
    if run == 0 || raw.len() <= 2 * run {
        return Vec::new();
    }
    let inner = &raw[run..raw.len() - run];
    let mut out = Vec::with_capacity(2);
    let stars = "*".repeat(run);
    out.push(format!("{stars}{inner}{stars}"));
    // If `inner` already has matching `*` delimiters of the same emphasis
    // parity (such as `_*second*_` or `__**second**__`), replacing `_` with `*`
    // would merge them into a different formatting kind. Offer dropping the
    // redundant outer underscores so the neighbor keeps its original style.
    let inner_left = inner.bytes().take_while(|&b| b == b'*').count();
    let inner_right = inner.bytes().rev().take_while(|&b| b == b'*').count();
    let inner_run = inner_left.min(inner_right);
    if inner_run > 0 && inner.len() > 2 * inner_run && ((run == 1) == (inner_run % 2 == 1)) {
        out.push(inner.to_owned());
    }
    out
}

fn unwrap_converting_adjacent_underscores(
    ctx: BlockSlice<'_>,
    outer: &Range<usize>,
    inner_range: &Range<usize>,
    marker: &str,
) -> Option<EditOp> {
    let source = ctx.source;
    let bytes = source.as_bytes();
    let left_probe = outer.start..outer.start;
    let right_probe = outer.end..outer.end;
    let left = overlapping_marker_spans(ctx.inlines, &left_probe, "*", true)
        .into_iter()
        .chain(overlapping_marker_spans(
            ctx.inlines,
            &left_probe,
            "**",
            true,
        ))
        .filter(|s| {
            s.end == outer.start
                && s.start < s.end
                && bytes[s.start] == b'_'
                && bytes[s.end - 1] == b'_'
        })
        .min_by_key(|s| s.start);
    let right = overlapping_marker_spans(ctx.inlines, &right_probe, "*", true)
        .into_iter()
        .chain(overlapping_marker_spans(
            ctx.inlines,
            &right_probe,
            "**",
            true,
        ))
        .filter(|s| {
            s.start == outer.end
                && s.start < s.end
                && bytes[s.start] == b'_'
                && bytes[s.end - 1] == b'_'
        })
        .max_by_key(|s| s.end);

    let inner_is_underscore = left.is_none()
        && right.is_none()
        && exact_inline_match(ctx.inlines, inner_range, |n| {
            matches!(
                n.kind(),
                InlineNodeKind::Emphasis { .. } | InlineNodeKind::Strong { .. }
            )
        })
        .is_some()
        && bytes.get(inner_range.start) == Some(&b'_')
        && inner_range.end > inner_range.start
        && bytes.get(inner_range.end - 1) == Some(&b'_');

    if left.is_none() && right.is_none() && !inner_is_underscore {
        return None;
    }

    let edit_start = left.as_ref().map_or(outer.start, |s| s.start);
    let edit_end = right.as_ref().map_or(outer.end, |s| s.end);
    let left_cands = match &left {
        Some(l) => underscore_span_star_candidates(source, l),
        None => vec![String::new()],
    };
    let inner_cands = if inner_is_underscore {
        underscore_span_star_candidates(source, inner_range)
    } else {
        vec![source[inner_range.clone()].to_owned()]
    };
    let right_cands = match &right {
        Some(r) => underscore_span_star_candidates(source, r),
        None => vec![String::new()],
    };

    let edit_range = edit_start..edit_end;
    for l_str in &left_cands {
        for inner_text in &inner_cands {
            for r_str in &right_cands {
                let mut repl = String::with_capacity(l_str.len() + inner_text.len() + r_str.len());
                repl.push_str(l_str);
                let inner_offset = repl.len();
                repl.push_str(inner_text);
                repl.push_str(r_str);
                let check = edit_start + inner_offset..edit_start + inner_offset + inner_text.len();
                if edit_valid_in_context(ctx, &edit_range, &repl, marker, &check, false)
                    && neighbor_styles_preserved(ctx, outer, &edit_range, &repl, &check)
                {
                    return Some(EditOp {
                        range: edit_range,
                        replacement: repl,
                        selection: Selection {
                            anchor: check.start,
                            cursor: check.end,
                            drag_reveal: None,
                        },
                        deltas: None,
                    });
                }
            }
        }
    }
    None
}

struct EnclosingEmphasis {
    outer: Range<usize>,
    inner: Range<usize>,
    delim: &'static str,
    keep_outer: Option<&'static str>,
}

fn delim_str(
    byte: u8,
    len: usize,
) -> Option<&'static str> {
    match (byte, len) {
        (b'*', 1) => Some("*"),
        (b'*', 2) => Some("**"),
        (b'_', 1) => Some("_"),
        (b'_', 2) => Some("__"),
        (b'~', 2) => Some("~~"),
        (b'+', 2) => Some("++"),
        (b'=', 2) => Some("=="),
        _ => None,
    }
}

fn enclosing_emphasis_span(
    source: &str,
    range: &Range<usize>,
    inlines: &InlineList,
    marker: &str,
) -> Option<EnclosingEmphasis> {
    let m = marker.len();
    let ev_node = innermost_enclosing_inline(inlines, range, 2 * m, |n| {
        inline_matches_marker(n.kind(), marker)
    })?;
    let ev = ev_node.range().start()..ev_node.range().end();
    let bytes = source.as_bytes();
    let delim_byte = bytes[ev.start];
    if bytes[ev.end - 1] != delim_byte {
        return None;
    }
    let delim = delim_str(delim_byte, m)?;
    if is_emphasis_marker(marker) {
        let other_marker = if marker == "*" { "**" } else { "*" };
        let other_m = other_marker.len();
        let companion_target = ev.start + m..ev.end - m;
        let companion = exact_inline_match(inlines, &companion_target, |n| {
            inline_matches_marker(n.kind(), other_marker)
        })
        .map(|n| n.range().start()..n.range().end())
        .filter(|o| o.len() >= 2 * other_m);
        if let Some(other) = companion
            && bytes[other.start] == bytes[other.end - 1]
            && let Some(keep) = delim_str(bytes[other.start], other_m)
        {
            return Some(EnclosingEmphasis {
                outer: ev,
                inner: other.start + other_m..other.end - other_m,
                delim,
                keep_outer: Some(keep),
            });
        }
    }
    Some(EnclosingEmphasis {
        outer: ev.clone(),
        inner: ev.start + m..ev.end - m,
        delim,
        keep_outer: None,
    })
}

fn split_enclosing_emphasis(
    ctx: BlockSlice<'_>,
    orig_range: &Range<usize>,
    trimmed: &Range<usize>,
    enclosing: &EnclosingEmphasis,
    marker: &str,
) -> EditOp {
    let source = ctx.source;
    let clamped_start = trimmed.start.max(enclosing.inner.start);
    let clamped_end = trimmed.end.min(enclosing.inner.end);
    if clamped_start >= clamped_end {
        return noop_edit(orig_range);
    }
    let sel = trim_range(source, &(clamped_start..clamped_end));
    if sel.is_empty() {
        return noop_edit(orig_range);
    }
    if sel == enclosing.inner {
        if enclosing.keep_outer.is_none() {
            return unwrap_emphasis(ctx, orig_range, &enclosing.outer, &enclosing.inner, marker);
        }
        let content = &source[enclosing.inner.clone()];
        let mut keep_candidates = Vec::with_capacity(2);
        if let Some(k) = enclosing.keep_outer {
            keep_candidates.push(k);
            let fallback = match k {
                "_" => Some("*"),
                "__" => Some("**"),
                _ => None,
            };
            if let Some(fb) = fallback {
                keep_candidates.push(fb);
            }
        }
        for k in keep_candidates {
            let replacement = format!("{k}{content}{k}");
            let check =
                enclosing.outer.start + k.len()..enclosing.outer.start + k.len() + content.len();
            if edit_valid_in_context(ctx, &enclosing.outer, &replacement, marker, &check, false) {
                return EditOp {
                    range: enclosing.outer.clone(),
                    replacement,
                    selection: Selection {
                        anchor: check.start,
                        cursor: check.end,
                        drag_reveal: None,
                    },
                    deltas: None,
                };
            }
        }
        return noop_edit(orig_range);
    }

    // Reject splits that would bisect an inner link, image, code span, or
    // nested inline construct inside `enclosing.inner` (including reference
    // links whose definitions live in another paragraph).
    let crosses_inner = any_overlapping_inline(ctx.inlines, &sel, false, |node| {
        if !is_inline_span_node(node.kind()) {
            return false;
        }
        let s = node.range();
        s.start() >= enclosing.inner.start
            && s.end() <= enclosing.inner.end
            && ((s.start() < sel.start && sel.start < s.end())
                || (s.start() < sel.end && sel.end < s.end()))
    });
    if crosses_inner {
        return noop_edit(orig_range);
    }

    let left_raw = &source[enclosing.inner.start..sel.start];
    let mid = &source[sel.clone()];
    let right_raw = &source[sel.end..enclosing.inner.end];
    let left_core = left_raw.trim_end();
    let left_ws = &left_raw[left_core.len()..];
    let right_core = right_raw.trim_start();
    let right_ws = &right_raw[..right_raw.len() - right_core.len()];

    let mut candidates = Vec::with_capacity(2);
    candidates.push(enclosing.delim);
    if enclosing.delim != marker {
        candidates.push(marker);
    }

    let mut keep_candidates = Vec::with_capacity(2);
    match enclosing.keep_outer {
        Some(k) => {
            keep_candidates.push(Some(k));
            let fallback = match k {
                "_" => Some("*"),
                "__" => Some("**"),
                _ => None,
            };
            if let Some(fb) = fallback {
                keep_candidates.push(Some(fb));
            }
        }
        None => keep_candidates.push(None),
    }

    for keep in keep_candidates {
        for &use_delim in &candidates {
            let mut body = String::with_capacity(enclosing.inner.len() + 4 * use_delim.len());
            if !left_core.is_empty() {
                let esc = escape_trailing_backslash(left_core);
                body.push_str(use_delim);
                body.push_str(&esc);
                body.push_str(use_delim);
            }
            body.push_str(left_ws);
            let mid_in_body = body.len();
            body.push_str(mid);
            body.push_str(right_ws);
            if !right_core.is_empty() {
                let esc = escape_trailing_backslash(right_core);
                body.push_str(use_delim);
                body.push_str(&esc);
                body.push_str(use_delim);
            }
            let (replacement, mid_offset) = match keep {
                Some(k) => (format!("{k}{body}{k}"), k.len() + mid_in_body),
                None => (body, mid_in_body),
            };
            let mid_after =
                enclosing.outer.start + mid_offset..enclosing.outer.start + mid_offset + mid.len();
            if edit_valid_in_context(
                ctx,
                &enclosing.outer,
                &replacement,
                marker,
                &mid_after,
                false,
            ) {
                return EditOp {
                    range: enclosing.outer.clone(),
                    replacement,
                    selection: Selection {
                        anchor: mid_after.start,
                        cursor: mid_after.end,
                        drag_reveal: None,
                    },
                    deltas: None,
                };
            }
        }
    }
    noop_edit(orig_range)
}

fn merge_adjacent_emphasis(
    ctx: BlockSlice<'_>,
    trimmed: &Range<usize>,
    marker: &str,
) -> Option<EditOp> {
    let source = ctx.source;
    let m = marker.len();
    let mut overlapping: Vec<Range<usize>> = Vec::new();
    for s in overlapping_marker_spans(ctx.inlines, trimmed, marker, true) {
        if overlapping.last().is_some_and(|prev| s.end <= prev.end) {
            continue;
        }
        if s.len() >= 2 * m {
            overlapping.push(s);
        }
    }
    if overlapping.is_empty() {
        return None;
    }

    let union_start = trimmed.start.min(overlapping[0].start);
    let union_end = trimmed.end.max(overlapping[overlapping.len() - 1].end);
    let union = union_start..union_end;

    if crosses_inline_span(&union, ctx.inlines) {
        return Some(noop_edit(trimmed));
    }

    // Build the combined inner text while stripping the opening/closing
    // delimiters of every overlapping same-kind span, preserving any shortcut
    // or collapsed reference link keys whose labels are rewritten, and mapping
    // the original selection endpoints into the merged inner string.
    let mut patches: Vec<(Range<usize>, String)> = Vec::with_capacity(overlapping.len() * 2 + 2);
    for s in &overlapping {
        patches.push((s.start..s.start + m, String::new()));
        patches.push((s.end - m..s.end, String::new()));
    }
    for rl in overlapping_ref_links(ctx.inlines, &union) {
        if !rl.explicit_key
            && union.start <= rl.full.start
            && rl.full.end <= union.end
            && overlapping
                .iter()
                .any(|s| rl.label.start <= s.start && s.end <= rl.label.end)
        {
            patches.push((
                rl.close_bracket + 1..rl.full.end,
                format!("[{}]", &source[rl.key.clone()]),
            ));
        }
    }
    patches.sort_by_key(|(r, _)| r.start);

    let mut merged = String::with_capacity(union.len() + 16);
    let mut pos = union.start;
    let mut sel_start = None;
    let mut sel_end = None;
    let record_sel =
        |at: usize, out_len: usize, sel_start: &mut Option<usize>, sel_end: &mut Option<usize>| {
            if sel_start.is_none() && at >= trimmed.start {
                *sel_start = Some(out_len);
            }
            if sel_end.is_none() && at >= trimmed.end {
                *sel_end = Some(out_len);
            }
        };
    for (sk, repl) in &patches {
        if sk.start > pos {
            if sel_start.is_none() && pos <= trimmed.start && trimmed.start < sk.start {
                sel_start = Some(merged.len() + (trimmed.start - pos));
            }
            if sel_end.is_none() && pos <= trimmed.end && trimmed.end < sk.start {
                sel_end = Some(merged.len() + (trimmed.end - pos));
            }
            merged.push_str(&source[pos..sk.start]);
        }
        record_sel(sk.start, merged.len(), &mut sel_start, &mut sel_end);
        merged.push_str(repl);
        pos = pos.max(sk.end);
        record_sel(pos, merged.len(), &mut sel_start, &mut sel_end);
    }
    if pos < union.end {
        if pos <= trimmed.start && trimmed.start <= union.end && sel_start.is_none() {
            sel_start = Some(merged.len() + (trimmed.start - pos));
        }
        if pos <= trimmed.end && trimmed.end <= union.end && sel_end.is_none() {
            sel_end = Some(merged.len() + (trimmed.end - pos));
        }
        merged.push_str(&source[pos..union.end]);
    }
    let mapped_start = sel_start.unwrap_or(0);
    let mapped_end = sel_end.unwrap_or(merged.len()).max(mapped_start);

    let Some((replacement, delim_len, inner_sel)) =
        wrap_emphasis_text(ctx, &union, &merged, mapped_start..mapped_end, marker)
    else {
        return Some(noop_edit(trimmed));
    };
    Some(EditOp {
        range: union,
        replacement,
        selection: Selection {
            anchor: union_start + delim_len + inner_sel.start,
            cursor: union_start + delim_len + inner_sel.end,
            drag_reveal: None,
        },
        deltas: None,
    })
}

fn visible_signature(
    markdown_src: &str,
    tree: &DocumentTree,
) -> String {
    let mut sig = String::with_capacity(markdown_src.len());
    let record_inlines = |inlines: &InlineList, sig: &mut String| {
        for inl in inlines.walk() {
            match inl.kind() {
                InlineNodeKind::Text => sig.push_str(inl.range().slice(markdown_src)),
                InlineNodeKind::Escape { ch } => sig.push(*ch),
                InlineNodeKind::Entity { decoded } => sig.push_str(decoded),
                InlineNodeKind::CodeSpan { value, .. } => {
                    sig.push('\0');
                    sig.push('C');
                    sig.push_str(value);
                    sig.push('\0');
                }
                InlineNodeKind::InlineHtml => {
                    sig.push('\0');
                    sig.push('H');
                    sig.push_str(inl.range().slice(markdown_src));
                    sig.push('\0');
                }
                InlineNodeKind::InlineMath { latex } => {
                    sig.push('\0');
                    sig.push('M');
                    sig.push_str(latex);
                    sig.push('\0');
                }
                InlineNodeKind::DisplayMath { latex } => {
                    sig.push('\0');
                    sig.push('D');
                    sig.push_str(latex);
                    sig.push('\0');
                }
                InlineNodeKind::Link { destination, .. } => {
                    sig.push('\0');
                    sig.push('L');
                    sig.push_str(destination);
                    sig.push('\0');
                }
                InlineNodeKind::Image { destination, .. } => {
                    sig.push('\0');
                    sig.push('I');
                    sig.push_str(destination);
                    sig.push('\0');
                }
                InlineNodeKind::FootnoteReference { label } => {
                    sig.push('\0');
                    sig.push('F');
                    sig.push_str(label);
                    sig.push('\0');
                }
                InlineNodeKind::Superscript => sig.push_str("\0^"),
                InlineNodeKind::Subscript => sig.push_str("\0~"),
                InlineNodeKind::SoftBreak => sig.push_str("\0S"),
                InlineNodeKind::HardBreak { .. } => sig.push_str("\0B"),
                _ => {}
            }
        }
    };
    for block in tree.root().walk() {
        match block.kind() {
            SyntaxKind::Paragraph => {
                if let Some(inlines) = block.inlines() {
                    record_inlines(&inlines, &mut sig);
                }
            }
            SyntaxKind::Heading => {
                let level = block.heading_info().map_or(1, |h| h.level.as_u8());
                sig.push('\0');
                sig.push('#');
                sig.push(char::from(b'0' + level));
                if let Some(inlines) = block.inlines() {
                    record_inlines(&inlines, &mut sig);
                }
            }
            SyntaxKind::TableRow => {
                let cell_count = block.table_row_info().map_or(0, |info| info.cell_count);
                for col in 0..cell_count {
                    if let Some(inlines) = block.table_cell_inlines(col) {
                        record_inlines(&inlines, &mut sig);
                    }
                }
            }
            SyntaxKind::CodeBlock => {
                sig.push_str("\0K");
                if let Some(lines) = block.code_lines() {
                    for line in &lines {
                        sig.push_str(line.range.slice(markdown_src));
                    }
                }
                sig.push('\0');
            }
            SyntaxKind::HtmlBlock => {
                sig.push_str("\0X");
                if let Some(lines) = block.html_lines() {
                    for line in &lines {
                        sig.push_str(line.range.slice(markdown_src));
                    }
                }
                sig.push('\0');
            }
            _ => {}
        }
    }
    sig
}

fn edit_valid_in_context(
    block: BlockSlice<'_>,
    edit_range: &Range<usize>,
    replacement: &str,
    marker: &str,
    check_range: &Range<usize>,
    expect_formatted: bool,
) -> bool {
    let source = block.source;
    if block.in_table()
        && replacement.ends_with('\\')
        && source.as_bytes().get(edit_range.end) == Some(&b'|')
    {
        return false;
    }
    if would_create_frontmatter(source, block.body_start, edit_range, replacement) {
        return false;
    }
    let (ctx, prefix) = local_block_context(block, edit_range);
    let mut before = String::with_capacity(prefix.len() + ctx.len());
    before.push_str(prefix);
    before.push_str(&source[ctx.clone()]);

    let enclosing_rl = find_enclosing_shortcut_label(block.inlines, edit_range);
    let mut after = String::with_capacity(prefix.len() + ctx.len() + replacement.len() + 16);
    after.push_str(prefix);
    after.push_str(&source[ctx.start..edit_range.start]);
    after.push_str(replacement);
    if let Some(rl) = enclosing_rl {
        after.push_str(&source[edit_range.end..rl.close_bracket]);
        after.push_str("][");
        after.push_str(&source[rl.key.clone()]);
        after.push(']');
        after.push_str(&source[rl.full.end..ctx.end]);
    } else {
        after.push_str(&source[edit_range.end..ctx.end]);
    }

    let before_tree = block.ref_defs.parse(&before);
    let after_tree = block.ref_defs.parse(&after);
    if visible_signature(&before, &before_tree) != visible_signature(&after, &after_tree) {
        return false;
    }
    let local_edit_start = edit_range.start - ctx.start + prefix.len();
    let local_before_edit = local_edit_start..edit_range.end - ctx.start + prefix.len();
    let lead_bs = usize::from(
        replacement.starts_with('\\') && needs_leading_backslash_escape(source, edit_range.start),
    );
    let local_after_edit = local_edit_start + lead_bs..local_edit_start + replacement.len();
    if neighbor_style_signature(&before, &before_tree, &local_before_edit)
        != neighbor_style_signature(&after, &after_tree, &local_after_edit)
    {
        return false;
    }
    let local_check =
        check_range.start - ctx.start + prefix.len()..check_range.end - ctx.start + prefix.len();
    let mut has_covering = false;
    let scan_inlines = |inlines: &InlineList, has_covering: &mut bool| {
        for inl in inlines.walk() {
            if *has_covering {
                return;
            }
            let matches_kind = matches!(
                (inl.kind(), marker),
                (InlineNodeKind::Emphasis { .. }, "*")
                    | (InlineNodeKind::Strong { .. }, "**")
                    | (InlineNodeKind::Strikethrough { marker_len: 2 }, "~~")
                    | (InlineNodeKind::Insert, "++")
                    | (InlineNodeKind::Highlight, "==")
            );
            if matches_kind
                && inl.range().start() <= local_check.start
                && inl.range().end() >= local_check.end
            {
                *has_covering = true;
            }
        }
    };
    for b in after_tree.root().walk() {
        if has_covering {
            break;
        }
        match b.kind() {
            SyntaxKind::Paragraph | SyntaxKind::Heading => {
                if let Some(inlines) = b.inlines() {
                    scan_inlines(&inlines, &mut has_covering);
                }
            }
            SyntaxKind::TableRow => {
                let cell_count = b.table_row_info().map_or(0, |info| info.cell_count);
                for col in 0..cell_count {
                    if let Some(inlines) = b.table_cell_inlines(col) {
                        scan_inlines(&inlines, &mut has_covering);
                    }
                }
            }
            _ => {}
        }
    }
    has_covering == expect_formatted
}

fn wrap_emphasis(
    ctx: BlockSlice<'_>,
    range: &Range<usize>,
    marker: &str,
) -> Option<(String, usize, Range<usize>)> {
    let inner = &ctx.source[range.clone()];
    wrap_emphasis_text(ctx, range, inner, 0..inner.len(), marker)
}

fn wrap_emphasis_text(
    ctx: BlockSlice<'_>,
    range: &Range<usize>,
    inner: &str,
    sel: Range<usize>,
    marker: &str,
) -> Option<(String, usize, Range<usize>)> {
    let m = marker.len();
    let lead_bs = usize::from(needs_leading_backslash_escape(ctx.source, range.start));
    let lead = if lead_bs > 0 { "\\" } else { "" };
    let base_body = escape_trailing_backslash(inner);
    let base_sel = sel.start.min(base_body.len())..if sel.end == inner.len() {
        base_body.len()
    } else {
        sel.end.min(base_body.len())
    };
    let primary = format!("{lead}{marker}{base_body}{marker}");
    if !is_styled_marker(marker) {
        return Some((primary, lead_bs + m, base_sel));
    }

    let valid = |candidate: &str| {
        let check = range.start + lead_bs..range.start + candidate.len();
        edit_valid_in_context(ctx, range, candidate, marker, &check, true)
    };

    if valid(&primary) {
        return Some((primary, lead_bs + m, base_sel));
    }

    // Try the alternate delimiter (_ / __) when `*` / `**` conflicts with
    // surrounding or inner delimiters (such as literal asterisks).
    let alt = match marker {
        "*" => Some("_"),
        "**" => Some("__"),
        _ => None,
    };
    if let Some(alt_marker) = alt {
        let candidate = format!("{lead}{alt_marker}{base_body}{alt_marker}");
        if valid(&candidate) {
            return Some((candidate, lead_bs + alt_marker.len(), base_sel));
        }
    }

    // Fall back to escaping literal delimiter characters that are outside
    // parsed inline spans in `inner`, remapping selection offsets cleanly
    // through any inserted escape backslashes.
    let target_ch = marker.chars().next().unwrap_or('*');
    let (escaped, escaped_sel) = escape_literal_delimiters_mapped(&base_body, base_sel, target_ch);
    let replacement = format!("{lead}{marker}{escaped}{marker}");
    if valid(&replacement) {
        return Some((replacement, lead_bs + m, escaped_sel));
    }
    None
}

fn escape_trailing_backslash(inner: &str) -> String {
    let trailing_bs = inner.bytes().rev().take_while(|&b| b == b'\\').count();
    if trailing_bs % 2 == 1 {
        format!("{inner}\\")
    } else {
        inner.to_owned()
    }
}

fn escape_literal_delimiters_mapped(
    inner: &str,
    sel: Range<usize>,
    target_ch: char,
) -> (String, Range<usize>) {
    let tree = DocumentTree::from_str(inner, markdown::md_syntax_options_no_frontmatter());
    let mut protected = vec![false; inner.len()];
    let mut mark_inlines = |inlines: &InlineList| {
        for inl in inlines.walk() {
            if matches!(
                inl.kind(),
                InlineNodeKind::CodeSpan { .. }
                    | InlineNodeKind::InlineMath { .. }
                    | InlineNodeKind::DisplayMath { .. }
            ) {
                let s = inl.range().start().min(inner.len());
                let e = inl.range().end().min(inner.len());
                for flag in &mut protected[s..e] {
                    *flag = true;
                }
            } else if matches!(
                inl.kind(),
                InlineNodeKind::Emphasis { .. }
                    | InlineNodeKind::Strong { .. }
                    | InlineNodeKind::Strikethrough { .. }
                    | InlineNodeKind::Insert
                    | InlineNodeKind::Highlight
                    | InlineNodeKind::Superscript
                    | InlineNodeKind::Subscript
            ) && let Some((open, close)) = inl.delimiter_ranges()
            {
                for r in [open, close] {
                    let s = r.start().min(inner.len());
                    let e = r.end().min(inner.len());
                    for flag in &mut protected[s..e] {
                        *flag = true;
                    }
                }
            }
        }
    };
    for b in tree.root().walk() {
        match b.kind() {
            SyntaxKind::Paragraph | SyntaxKind::Heading => {
                if let Some(inlines) = b.inlines() {
                    mark_inlines(&inlines);
                }
            }
            SyntaxKind::TableRow => {
                let cell_count = b.table_row_info().map_or(0, |info| info.cell_count);
                for col in 0..cell_count {
                    if let Some(inlines) = b.table_cell_inlines(col) {
                        mark_inlines(&inlines);
                    }
                }
            }
            _ => {}
        }
    }
    let mut out = String::with_capacity(inner.len() + 4);
    let mut new_start = None;
    let mut new_end = None;
    for (i, ch) in inner.char_indices() {
        if new_start.is_none() && i >= sel.start {
            new_start = Some(out.len());
        }
        if new_end.is_none() && i >= sel.end {
            new_end = Some(out.len());
        }
        if ch == target_ch && !protected[i] && !is_escaped_at(inner, i) {
            out.push('\\');
        }
        out.push(ch);
    }
    let mapped_start = new_start.unwrap_or(out.len());
    let mapped_end = new_end.unwrap_or(out.len()).max(mapped_start);
    (out, mapped_start..mapped_end)
}

fn toggle_inline_blocks(
    source: &str,
    body_start: usize,
    selection: Selection,
    blocks: &[EditableBlock],
    ref_defs: &RefDefsIndex,
    marker: &str,
) -> EditOp {
    let m = marker.len();
    let all_formatted = blocks.iter().all(|block| {
        let b = &block.target;
        has_enclosed_marker(source, b, &block.inlines, marker)
            || has_surrounding_marker(source, b, Some(&block.inlines), marker).is_some()
            || (is_styled_marker(marker)
                && enclosing_emphasis_span(source, b, &block.inlines, marker).is_some())
    });

    let mut edits: Vec<(Range<usize>, String)> = Vec::with_capacity(blocks.len());
    for block in blocks {
        let b = &block.target;
        let ctx = BlockSlice {
            source,
            body_start,
            span: &block.full_span,
            table_cell: block.table_cell,
            inlines: &block.inlines,
            ref_defs,
        };
        if all_formatted {
            let op = toggle_inline_single(ctx, b, b, marker);
            edits.push((op.range, op.replacement));
        } else if is_styled_marker(marker)
            && enclosing_emphasis_span(source, b, &block.inlines, marker).is_some()
        {
            // Already formatted inside an enclosing span of the same kind.
            edits.push((b.clone(), source[b.clone()].to_owned()));
        } else if is_styled_marker(marker)
            && let Some(op) = merge_adjacent_emphasis(ctx, b, marker)
        {
            let op = preserve_ref_link(source, op, Some(&block.inlines));
            edits.push((op.range, op.replacement));
        } else if overlaps_code_interior(b, &block.inlines)
            || overlaps_atomic_interior(b, &block.inlines)
            || overlaps_inline_delimiter(b, &block.inlines)
            || crosses_inline_span(b, &block.inlines)
        {
            edits.push((b.clone(), source[b.clone()].to_owned()));
        } else if let Some((wrapped, _, _)) = wrap_emphasis(ctx, b, marker) {
            let op = preserve_ref_link(
                source,
                EditOp {
                    range: b.clone(),
                    replacement: wrapped,
                    selection: Selection::at(b.start),
                    deltas: None,
                },
                Some(&block.inlines),
            );
            edits.push((op.range, op.replacement));
        } else {
            edits.push((b.clone(), source[b.clone()].to_owned()));
        }
    }

    let first_block = &blocks.first().expect("non-empty blocks").target;
    let last_block = &blocks.last().expect("non-empty blocks").target;
    let span_start = edits
        .iter()
        .map(|(r, _)| r.start)
        .min()
        .unwrap_or(first_block.start)
        .min(first_block.start);
    let span_end = edits
        .iter()
        .map(|(r, _)| r.end)
        .max()
        .unwrap_or(last_block.end)
        .max(last_block.end);
    let span = span_start..span_end;
    let mut out = String::with_capacity(span.len() + blocks.len() * 2 * m);
    let mut deltas = Vec::with_capacity(edits.len());
    let mut cursor = span.start;
    for (r, repl) in edits {
        if r.start < cursor {
            continue;
        }
        out.push_str(&source[cursor..r.start]);
        out.push_str(&repl);
        if repl != source[r.clone()] {
            deltas.push(EditDelta {
                start: r.start,
                removed_len: r.len(),
                inserted_len: repl.len(),
            });
        }
        cursor = r.end;
    }
    out.push_str(&source[cursor..span.end]);
    if would_create_frontmatter(source, body_start, &span, &out) {
        let r = selection.range();
        return EditOp {
            range: r.start..r.start,
            replacement: String::new(),
            selection,
            deltas: None,
        };
    }
    let next_end = span.start + out.len();
    EditOp {
        range: span.clone(),
        replacement: out,
        selection: Selection {
            anchor: span.start,
            cursor: next_end,
            drag_reveal: None,
        },
        deltas: Some(deltas),
    }
}

fn matching_emphasis_delim(
    selected: &str,
    marker: &str,
) -> Option<u8> {
    let m = marker.len();
    if selected.len() < 2 * m {
        return None;
    }
    if marker == "*" || marker == "**" {
        for delim in *b"*_" {
            let pat = match (delim, m) {
                (b'*', 1) => "*",
                (b'*', 2) => "**",
                (b'_', 1) => "_",
                (b'_', 2) => "__",
                _ => continue,
            };
            if selected.starts_with(pat) && selected.ends_with(pat) {
                return Some(delim);
            }
        }
        return None;
    }
    (selected.starts_with(marker) && selected.ends_with(marker)).then(|| marker.as_bytes()[0])
}

fn has_enclosed_marker(
    source: &str,
    range: &Range<usize>,
    inlines: &InlineList,
    marker: &str,
) -> bool {
    let selected = &source[range.clone()];
    let m = marker.len();
    let Some(delim) = matching_emphasis_delim(selected, marker) else {
        return false;
    };
    if is_styled_marker(marker) {
        if overlaps_code_interior(range, inlines) || is_escaped_at(source, range.start) {
            return false;
        }
        let left_run = selected.bytes().take_while(|&b| b == delim).count();
        let right_run = selected.bytes().rev().take_while(|&b| b == delim).count();
        if left_run == selected.len() {
            return false;
        }
        if marker == "*" && (left_run % 2 == 0 || right_run % 2 == 0) {
            return false;
        }
        // Expand across any shared contiguous delimiter run on both sides
        // (for example `***hello***` or `___hello___`) for emphasis markers and
        // validate in O(log M + depth) against the cached inline tree.
        let extra = if is_emphasis_marker(marker) {
            let extra_left = source[..range.start]
                .bytes()
                .rev()
                .take_while(|&b| b == delim)
                .count();
            let extra_right = source[range.end..]
                .bytes()
                .take_while(|&b| b == delim)
                .count();
            extra_left.min(extra_right)
        } else {
            0
        };
        let full_start = range.start - extra;
        let full_end = range.end + extra;
        let inner_start = range.start + m;
        let inner_end = range.end - m;
        let Some(cover) = inlines.covering_inline(TextRange::new(inner_start, inner_end)) else {
            return false;
        };
        return cover.ancestors().any(|node| {
            let r = node.range();
            inline_matches_marker(node.kind(), marker)
                && full_start <= r.start()
                && r.start() < inner_start
                && inner_end < r.end()
                && r.end() <= full_end
        });
    }
    true
}

fn has_surrounding_marker(
    source: &str,
    range: &Range<usize>,
    inlines: Option<&InlineList>,
    marker: &str,
) -> Option<Range<usize>> {
    if is_styled_marker(marker)
        && let Some(inlines) = inlines
        && any_overlapping_inline(inlines, range, true, |node| {
            matches!(node.kind(), InlineNodeKind::CodeSpan { .. })
                && node.range().start() < range.start
                && range.end < node.range().end()
        })
    {
        return None;
    }
    let before = &source[..range.start];
    let after = &source[range.end..];
    let m = marker.len();
    let candidates: &[(&str, u8)] = match marker {
        "*" => &[("*", b'*'), ("_", b'_')],
        "**" => &[("**", b'*'), ("__", b'_')],
        other => &[(other, other.as_bytes()[0])],
    };
    for &(pat, delim) in candidates {
        if !before.ends_with(pat) || !after.starts_with(pat) {
            continue;
        }
        let left_run = before.bytes().rev().take_while(|&b| b == delim).count();
        let right_run = after.bytes().take_while(|&b| b == delim).count();
        if marker == "*" && (left_run % 2 == 0 || right_run % 2 == 0) {
            continue;
        }
        if is_escaped_at(source, range.start - m) {
            continue;
        }
        let outer = range.start - m..range.end + m;
        if range.is_empty() {
            let overlaps_delim =
                inlines.is_some_and(|i| range_overlaps_parsed_delimiter(&outer, i));
            if left_run == m && right_run == m && !overlaps_delim {
                return Some(outer);
            }
        } else if let Some(inlines) = inlines
            && has_enclosed_marker(source, &outer, inlines, marker)
        {
            return Some(outer);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use md_syntax::InlineNodeKind;
    use md_syntax::SyntaxKind;

    use crate::document::Document;
    use crate::markdown::Target;
    use crate::selection::Selection;
    use crate::tabs::Tab;
    use crate::terminal::event::KeyCode;
    use crate::terminal::event::KeyModifiers;

    #[test]
    fn toggling_italic_on_fully_selected_bold_wraps_to_triple_stars() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 3. Toggling italic on fully selected **bold** wraps it to ***bold***.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("b.md".into(), Document::new("**hello**".into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 0,
            cursor: 9,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('i'), KeyModifiers::ALT);
        assert_eq!(editor.tabs[0].document.source(), "***hello***");
        assert_eq!(editor.tabs[0].selection.range(), 1..10);
    }

    #[test]
    fn boundary_whitespace_stays_outside_emphasis_delimiters() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 1. Boundary whitespace stays outside emphasis delimiters (Ctrl-A +
        //    Ctrl-B).
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("ws.md".into(), Document::new("hello\n".into()))],
            false,
        );
        press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "**hello**\n");
        assert_eq!(editor.tabs[0].selection.range(), 2..7);
    }

    #[test]
    fn cross_paragraph_emphasis_formats_and_unwraps_each_paragraph() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 1. Cross-paragraph emphasis formats each paragraph separately and
        //    unwraps back.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "para.md".into(),
                Document::new("first\n\nsecond\n".into()),
            )],
            false,
        );
        press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(
            editor.tabs[0].document.source(),
            "**first**\n\n**second**\n"
        );
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "first\n\nsecond\n");
    }

    #[test]
    fn selecting_across_two_bold_spans_does_not_unwrap_outer_delims() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 3. Selecting across two separate bold spans does not unwrap their
        //    outer markers.
        let split = "**one** and **two**";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("s.md".into(), Document::new(split.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 2,
            cursor: 17,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_ne!(editor.tabs[0].document.source(), "one** and **two");
    }

    #[test]
    fn ctrl_b_across_adjacent_list_items_preserves_list_markers() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 1. Ctrl-B across adjacent list items preserves list markers and bolds
        //    each item.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "lb.md".into(),
                Document::new("- one\n- two".into()),
            )],
            false,
        );
        press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "- **one**\n- **two**");
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "- one\n- two");
    }

    #[test]
    fn escaped_leading_punctuation_stays_inside_formatted_span() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 5. Escaped leading punctuation stays inside the formatted span
        //    instead of being dropped.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("esc1.md".into(), Document::new("\\**".into()))],
            false,
        );
        press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
        press(&mut editor, KeyCode::Char('i'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "_\\**_");
        press(&mut editor, KeyCode::Char('i'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "\\**");

        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "esc2.md".into(),
                Document::new("\\# title".into()),
            )],
            false,
        );
        press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "**\\# title**");
    }

    #[test]
    fn multiline_blockquote_emphasis_toggles_cleanly() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 6. Multiline blockquote emphasis toggles on and off cleanly in block
        //    context.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "bq.md".into(),
                Document::new("> one\n> two".into()),
            )],
            false,
        );
        press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "> **one\n> two**");
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "> one\n> two");
        press(&mut editor, KeyCode::Char('i'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "> *one\n> two*");
        press(&mut editor, KeyCode::Char('i'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "> one\n> two");
    }

    #[test]
    fn ctrl_a_ctrl_b_leaves_yaml_frontmatter_untouched() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 1. Ctrl-A + Ctrl-B leaves YAML frontmatter untouched and formats only
        //    body.
        let fm_doc = "---\ntitle: foo\n---\nbody";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("fm.md".into(), Document::new(fm_doc.into()))],
            false,
        );
        press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(
            editor.tabs[0].document.source(),
            "---\ntitle: foo\n---\n**body**"
        );
    }

    #[test]
    fn footnote_definition_marker_stays_outside_bold_and_code() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 2. Footnote definition marker stays outside bold and code delimiters.
        let fn_doc = "[^note]: footnote";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("fn.md".into(), Document::new(fn_doc.into()))],
            false,
        );
        press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "[^note]: **footnote**");
    }

    #[test]
    fn trailing_backslash_in_selection_is_escaped_on_emphasis() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 3. Trailing backslash in selection is escaped so it does not break
        //    closing marker.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("bs.md".into(), Document::new("hello\\".into()))],
            false,
        );
        press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "**hello\\\\**");
    }

    #[test]
    fn underscore_bold_and_italic_delimiters_toggle_off_cleanly() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 4. Underscore bold/italic delimiters toggle off cleanly.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("u1.md".into(), Document::new("__hello__".into()))],
            false,
        );
        press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "hello");

        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("u2.md".into(), Document::new("_hello_".into()))],
            false,
        );
        press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
        press(&mut editor, KeyCode::Char('i'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "hello");
    }

    #[test]
    fn ctrl_b_preserves_literal_asterisks_and_toggles_cleanly() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 3. Ctrl-B preserves literal asterisks inside the selection and
        //    toggles cleanly back off.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "lit.md".into(),
                Document::new("foo *literal".into()),
            )],
            false,
        );
        press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        let bolded = editor.tabs[0].document.source().to_owned();
        let tree = md_syntax::DocumentTree::from_str(&bolded, crate::markdown::md_syntax_options());
        let mut text_out = String::new();
        let mut saw_strong = false;
        for b in tree.root().walk() {
            if b.kind() == SyntaxKind::Paragraph
                && let Some(inlines) = b.inlines()
            {
                for inl in inlines.walk() {
                    match inl.kind() {
                        InlineNodeKind::Strong { .. } => saw_strong = true,
                        InlineNodeKind::Text => text_out.push_str(inl.range().slice(&bolded)),
                        InlineNodeKind::Escape { ch } => text_out.push(*ch),
                        _ => {}
                    }
                }
            }
        }
        assert!(saw_strong, "expected strong span in {bolded}");
        assert_eq!(text_out, "foo *literal");
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "foo *literal");
    }

    #[test]
    fn collapsed_reference_link_suffix_stays_inside_bold() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 4. Collapsed reference link suffix `[]` stays inside the formatted
        //    bold span.
        let cref = "See [docs][]\n\n[docs]: https://example.org";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("cr.md".into(), Document::new(cref.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 0,
            cursor: 12,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(
            editor.tabs[0].document.source(),
            "**See [docs][]**\n\n[docs]: https://example.org"
        );
    }

    #[test]
    fn partial_selection_inside_emphasis_splits_and_reformats_cleanly() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 1. Partial selection inside an existing emphasis/strong span splits
        //    cleanly and round-trips back on a second toggle without literal
        //    delimiters.
        for (initial, start, end, key, after_first, after_second) in [
            ("**hello**", 5, 7, 'b', "**hel**lo", "**hello**"),
            ("**hello**", 2, 4, 'b', "he**llo**", "**hello**"),
            ("**hello**", 3, 6, 'b', "**h**ell**o**", "**hello**"),
            (
                "**hello world**",
                8,
                13,
                'b',
                "**hello** world",
                "**hello** **world**",
            ),
            (
                "**hello world**",
                2,
                7,
                'b',
                "hello **world**",
                "**hello** **world**",
            ),
            ("__hello__", 5, 7, 'b', "**hel**lo", "**hello**"),
            ("*hello*", 4, 6, 'i', "*hel*lo", "*hello*"),
            ("***hello***", 6, 8, 'b', "***hel**lo*", "***hello***"),
            ("***hello***", 6, 8, 'i', "***hel*lo**", "***hello***"),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("part.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection {
                anchor: start,
                cursor: end,
                drag_reveal: None,
            };
            press(&mut editor, KeyCode::Char(key), KeyModifiers::CONTROL);
            assert_eq!(
                editor.tabs[0].document.source(),
                after_first,
                "first toggle for {initial:?} [{start}..{end}] Ctrl-{key}"
            );
            press(&mut editor, KeyCode::Char(key), KeyModifiers::CONTROL);
            assert_eq!(
                editor.tabs[0].document.source(),
                after_second,
                "second toggle for {initial:?} [{start}..{end}] Ctrl-{key}"
            );
        }

        // Partial overlap extending outside an existing strong span merges
        // cleanly.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "ov.md".into(),
                Document::new("**hello** world".into()),
            )],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 2,
            cursor: 15,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "**hello world**");

        // Unsplittable punctuation-flanking or code-span interior selections do
        // not corrupt visible text.
        for (initial, start, end) in [
            ("**foo(bar)**", 6, 9),
            ("**`hello`**", 6, 8),
            ("`hello`", 4, 6),
            ("**[hello][ref]**\n\n[ref]: https://example.com", 6, 8),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("noop.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection {
                anchor: start,
                cursor: end,
                drag_reveal: None,
            };
            press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
            assert_eq!(editor.tabs[0].document.source(), initial);
        }

        // Partial code-span toggle splits and round-trips cleanly.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("code.md".into(), Document::new("`hello`".into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 4,
            cursor: 6,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "`hel`lo");
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "`hello`");

        // Multi-block selection starting inside an existing bold span keeps
        // that block bold instead of nesting literal asterisks.
        let multi = "**hello world**\n\nsecond";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("mb.md".into(), Document::new(multi.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 8,
            cursor: multi.len(),
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(
            editor.tabs[0].document.source(),
            "**hello world**\n\n**second**"
        );
    }

    #[test]
    fn emphasis_wrapping_validates_in_surrounding_paragraph_context() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 3. Emphasis wrapping validates in the surrounding paragraph context.
        for key in ['b', 'i'] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new(
                    "ctx.md".into(),
                    Document::new("foo(bar)baz".into()),
                )],
                false,
            );
            editor.tabs[0].selection = Selection {
                anchor: 3,
                cursor: 8,
                drag_reveal: None,
            };
            press(&mut editor, KeyCode::Char(key), KeyModifiers::CONTROL);
            assert_eq!(editor.tabs[0].document.source(), "foo(bar)baz");
        }

        // With surrounding spaces, `(bar)` wraps cleanly.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "ctx2.md".into(),
                Document::new("foo (bar) baz".into()),
            )],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 4,
            cursor: 9,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "foo **(bar)** baz");

        // Adjacent literal asterisk falls back to `_` and round-trips cleanly.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("adj.md".into(), Document::new("a*b".into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 2,
            cursor: 3,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('i'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "a*_b_");
        press(&mut editor, KeyCode::Char('i'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "a*b");
    }

    #[test]
    fn literal_marker_runs_in_code_or_text_are_never_deleted() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 1. Literal marker runs inside code spans or plain text are never
        //    deleted as empty emphasis spans.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("c1.md".into(), Document::new("`****`".into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 1,
            cursor: 5,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "**`****`**");

        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("c2.md".into(), Document::new("`a **** b`".into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 3,
            cursor: 7,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "`a **** b`");

        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("c3.md".into(), Document::new("`****`".into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(3);
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "`****`");
    }

    #[test]
    fn formatting_shortcut_or_collapsed_ref_link_label_preserves_target() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 3. Formatting the label of a shortcut or collapsed reference link
        //    converts it to a full reference link so resolution stays intact.
        for (initial, key, expected) in [
            (
                "[docs]\n\n[docs]: https://example.com",
                'b',
                "[**docs**][docs]\n\n[docs]: https://example.com",
            ),
            (
                "[docs][]\n\n[docs]: https://example.com",
                'b',
                "[**docs**][docs]\n\n[docs]: https://example.com",
            ),
            (
                "[docs]\n\n[docs]: https://example.com",
                'e',
                "[`docs`][docs]\n\n[docs]: https://example.com",
            ),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("rl.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection {
                anchor: 1,
                cursor: 5,
                drag_reveal: None,
            };
            press(&mut editor, KeyCode::Char(key), KeyModifiers::CONTROL);
            let src = editor.tabs[0].document.source().to_owned();
            assert_eq!(src, expected);
            let md = crate::markdown::parse(&src, &mut Default::default()).formats(
                &src,
                0..src.len(),
                0,
                None,
            );
            assert_eq!(md.links.len(), 1);
            assert_eq!(
                md.links[0].target,
                Target::Url("https://example.com".into())
            );
        }
    }

    #[test]
    fn collapsed_cursor_formatting_inside_shortcut_ref_link() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 1. Collapsed cursor formatting inside a shortcut/collapsed reference
        //    link preserves its reference target.
        for (initial, key, expected) in [
            (
                "[docs]\n\n[docs]: target.md",
                'b',
                "[do****cs][docs]\n\n[docs]: target.md",
            ),
            (
                "[docs][]\n\n[docs]: target.md",
                'b',
                "[do****cs][docs]\n\n[docs]: target.md",
            ),
            (
                "[docs]\n\n[docs]: target.md",
                'e',
                "[do``cs][docs]\n\n[docs]: target.md",
            ),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("cr.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(3);
            press(&mut editor, KeyCode::Char(key), KeyModifiers::CONTROL);
            let src = editor.tabs[0].document.source().to_owned();
            assert_eq!(src, expected);
            let md = crate::markdown::parse(&src, &mut Default::default()).formats(
                &src,
                0..src.len(),
                0,
                None,
            );
            assert_eq!(md.links.len(), 1);
            assert_eq!(md.links[0].target, Target::Url("target.md".into()));
        }
    }

    #[test]
    fn partial_selections_sharing_inline_boundary_do_not_corrupt() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 2. Partial selections sharing an opening or closing inline boundary
        //    do not break the inline construct.
        let ref_doc = "[docs]\n\n[docs]: target.md";
        for (start, end) in [(0, 3), (3, 6)] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("bd.md".into(), Document::new(ref_doc.into()))],
                false,
            );
            editor.tabs[0].selection = Selection {
                anchor: start,
                cursor: end,
                drag_reveal: None,
            };
            press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
            assert_eq!(editor.tabs[0].document.source(), ref_doc);
        }
    }

    #[test]
    fn unwrapping_bold_adjacent_to_underscore_emphasis_preserves_neighbor() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 3. Unwrapping bold adjacent to underscore emphasis preserves
        //    neighboring formatting and visible text instead of leaving literal
        //    underscores.
        for (initial, start, end, expected) in [
            ("**foo**_bar_", 2, 5, "foo*bar*"),
            ("**foo**_bar_", 0, 7, "foo*bar*"),
            ("_bar_**foo**", 7, 10, "*bar*foo"),
            ("_a_**foo**_b_", 5, 8, "*a*foo*b*"),
            ("**foo**__bar__", 2, 5, "foo**bar**"),
            ("**foo**___bar___", 2, 5, "foo***bar***"),
            ("x**foo**_bar_", 3, 6, "xfoo*bar*"),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("ae.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection {
                anchor: start,
                cursor: end,
                drag_reveal: None,
            };
            press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
            assert_eq!(editor.tabs[0].document.source(), expected, "{initial:?}");
        }
    }

    #[test]
    fn caret_inside_bold_or_multi_backtick_delims_does_not_corrupt() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 1. Caret inside existing bold or multi-backtick delimiters does not
        //    remove half of the delimiter pair.
        for (initial, cursor, key) in [
            ("**hello**", 1, 'i'),
            ("**hello**", 8, 'i'),
            ("**hello**", 1, 'b'),
            ("``code``", 1, 'e'),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("ed.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(cursor);
            press(&mut editor, KeyCode::Char(key), KeyModifiers::CONTROL);
            assert_eq!(
                editor.tabs[0].document.source(),
                initial,
                "{initial:?} at {cursor} Ctrl-{key}"
            );
        }

        // Freshly inserted empty pairs still toggle off cleanly.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("ep.md".into(), Document::new(String::new()))],
            false,
        );
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "****");
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "");
    }

    #[test]
    fn formatting_whole_shortcut_ref_link_preserves_reference_key() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 2. Formatting a whole shortcut reference link whose inner emphasis is
        //    merged preserves its original reference key.
        let ref_em = "[a *b*]\n\n[a *b*]: target.md";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("rk.md".into(), Document::new(ref_em.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 0,
            cursor: 7,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('i'), KeyModifiers::CONTROL);
        let after_rk = editor.tabs[0].document.source().to_owned();
        let md = crate::markdown::parse(&after_rk, &mut Default::default()).formats(
            &after_rk,
            0..after_rk.len(),
            0,
            None,
        );
        assert_eq!(md.links.len(), 1, "link broke in {after_rk:?}");
        assert_eq!(md.links[0].target, Target::Url("target.md".into()));
    }

    #[test]
    fn footnote_references_are_treated_as_atomic_ranges() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 3. Footnote references are treated as atomic ranges; partial
        //    selections inside `[^foo]` do not insert formatting into the
        //    identifier.
        let fn_doc = "a[^foo]\n\n[^foo]: note";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("fn.md".into(), Document::new(fn_doc.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 2,
            cursor: 6,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), fn_doc);
    }

    #[test]
    fn clamped_full_content_unwrap_preserves_adjacent_emphasis() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 4. Selecting `**foo` (clamped full-content branch) next to `_bar_`
        //    preserves neighboring underscore emphasis just like full unwrap.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "cu.md".into(),
                Document::new("**foo**_bar_".into()),
            )],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 0,
            cursor: 5,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "foo*bar*");
    }

    #[test]
    fn removing_emphasis_escapes_exposed_block_triggering_punctuation() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 5. Removing emphasis from leading block-triggering punctuation
        //    escapes the marker so the line stays a paragraph with the same
        //    visible text.
        for (initial, start, end, expected) in [
            ("**# title**", 2, 9, "\\# title"),
            ("**# title**", 0, 11, "\\# title"),
            ("**- item**", 2, 8, "\\- item"),
            ("**> quote**", 2, 9, "\\> quote"),
            ("**1. item**", 2, 9, "1\\. item"),
            ("**---**", 2, 5, "\\---"),
            ("- **# title**", 4, 11, "- \\# title"),
            ("> **# title**", 4, 11, "> \\# title"),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("bm.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection {
                anchor: start,
                cursor: end,
                drag_reveal: None,
            };
            press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
            assert_eq!(editor.tabs[0].document.source(), expected, "{initial:?}");
        }
    }

    #[test]
    fn full_ref_link_keys_and_inline_destinations_are_protected() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 2. Full reference link keys and inline link destinations are
        //    protected from formatting while labels remain formattable.
        let full_ref = "[docs][id]\n\n[id]: target.md";
        for key in ['b', 'i', 'e'] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("fr.md".into(), Document::new(full_ref.into()))],
                false,
            );
            editor.tabs[0].selection = Selection {
                anchor: 7,
                cursor: 9,
                drag_reveal: None,
            };
            press(&mut editor, KeyCode::Char(key), KeyModifiers::CONTROL);
            assert_eq!(editor.tabs[0].document.source(), full_ref, "Ctrl-{key}");
        }

        // Formatting the label of a full reference link still works and
        // preserves link resolution.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("frl.md".into(), Document::new(full_ref.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 1,
            cursor: 5,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(
            editor.tabs[0].document.source(),
            "[**docs**][id]\n\n[id]: target.md"
        );

        // Inline link destination `(target.md)` is also protected from
        // formatting.
        let inline_link = "[docs](target.md)";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("il.md".into(), Document::new(inline_link.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 7,
            cursor: 13,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), inline_link);
    }

    #[test]
    fn unwrapping_italic_adjacent_to_nested_underscore_star_emphasis() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 4. Unwrapping italic adjacent to nested underscore-star emphasis
        //    keeps the neighbor italic instead of turning it bold.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "ne.md".into(),
                Document::new("*first*_*second*_".into()),
            )],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 1,
            cursor: 6,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('i'), KeyModifiers::CONTROL);
        let after_ne = editor.tabs[0].document.source().to_owned();
        assert_eq!(after_ne, "first*second*");
        let tree =
            md_syntax::DocumentTree::from_str(&after_ne, crate::markdown::md_syntax_options());
        let mut saw_strong = false;
        let mut saw_em = false;
        for b in tree.root().walk() {
            if b.kind() == SyntaxKind::Paragraph
                && let Some(inlines) = b.inlines()
            {
                for inl in inlines.walk() {
                    match inl.kind() {
                        InlineNodeKind::Strong { .. } => saw_strong = true,
                        InlineNodeKind::Emphasis { .. } => saw_em = true,
                        _ => {}
                    }
                }
            }
        }
        assert!(saw_em && !saw_strong, "unexpected styles in {after_ne:?}");
    }

    #[test]
    fn literal_backslashes_before_selection_are_doubled_on_wrap() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 2. Literal backslashes immediately before a selection are doubled so
        //    the inserted code or emphasis delimiter is not escaped.
        let bs_doc = "foo\\bar";
        for (key, expected) in [
            ('e', "foo\\\\`bar`"),
            ('b', "foo\\\\**bar**"),
            ('i', "foo\\\\*bar*"),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("bs.md".into(), Document::new(bs_doc.into()))],
                false,
            );
            editor.tabs[0].selection = Selection {
                anchor: 4,
                cursor: 7,
                drag_reveal: None,
            };
            press(&mut editor, KeyCode::Char(key), KeyModifiers::CONTROL);
            assert_eq!(editor.tabs[0].document.source(), expected, "Ctrl-{key}");
        }
    }

    #[test]
    fn escaping_literal_asterisks_during_merged_emphasis_remaps_utf8_selection() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 1. Escaping literal asterisks during merged emphasis remaps selection
        //    endpoints onto valid UTF-8 boundaries without panicking.
        let cjk = "a*b**\u{754c}*\u{754c}**";
        let second_cjk_start = cjk.rfind('\u{754c}').unwrap();
        let second_cjk_end = second_cjk_start + '\u{754c}'.len_utf8();
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("utf8.md".into(), Document::new(cjk.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: second_cjk_start,
            cursor: second_cjk_end,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('i'), KeyModifiers::CONTROL);
        let src = editor.tabs[0].document.source().to_owned();
        let sel = editor.tabs[0].selection.range();
        assert!(src.is_char_boundary(sel.start));
        assert!(src.is_char_boundary(sel.end));
    }

    #[test]
    fn toggling_italic_rejects_edit_that_removes_neighbor_bold() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 1. Toggling italic does not accept an edit that silently removes bold
        //    from unselected neighboring text (`and` in `**_one_**and**two**`).
        let tricky = "**_one_**and**two**";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("ns.md".into(), Document::new(tricky.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 3,
            cursor: 6,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('i'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), tricky);
    }

    #[test]
    fn inserting_empty_inline_markers_after_literal_backslash_escapes_it() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 3. Inserting empty inline markers immediately after a literal
        //    backslash doubles the backslash so typed text gets the requested
        //    formatting.
        for (key, expected) in [
            ('b', "foo\\\\**bar**"),
            ('i', "foo\\\\*bar*"),
            ('e', "foo\\\\`bar`"),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("cbs.md".into(), Document::new("foo\\".into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(4);
            press(&mut editor, KeyCode::Char(key), KeyModifiers::CONTROL);
            for ch in "bar".chars() {
                press(&mut editor, KeyCode::Char(ch), KeyModifiers::NONE);
            }
            assert_eq!(editor.tabs[0].document.source(), expected, "Ctrl-{key}");
        }
    }

    #[test]
    fn selecting_escaped_punctuation_preserves_literal_character() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 3. Selecting escaped punctuation (`*literal` in `x \*literal`) keeps
        //    the escape pair intact while leaving inserted link/formatting
        //    delimiters unescaped.
        let esc_src = "x \\*literal";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("le.md".into(), Document::new(esc_src.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 3,
            cursor: 11,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('k'), KeyModifiers::CONTROL);
        let after_k = editor.tabs[0].document.source().to_owned();
        assert_eq!(after_k, "x [\\*literal](url)");
        let tree =
            md_syntax::DocumentTree::from_str(&after_k, crate::markdown::md_syntax_options());
        let mut link_text = String::new();
        for b in tree.root().walk() {
            if b.kind() == SyntaxKind::Paragraph
                && let Some(inlines) = b.inlines()
            {
                for inl in inlines.walk() {
                    if let InlineNodeKind::Link { destination, .. } = inl.kind()
                        && destination.as_ref() == "url"
                    {
                        for child in inl.children_list().walk() {
                            match child.kind() {
                                InlineNodeKind::Text => {
                                    link_text.push_str(child.range().slice(&after_k))
                                }
                                InlineNodeKind::Escape { ch } => link_text.push(*ch),
                                _ => {}
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(link_text, "*literal", "expected parsed link in {after_k:?}");

        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("le_b.md".into(), Document::new(esc_src.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 3,
            cursor: 11,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "x **\\*literal**");

        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("le_e.md".into(), Document::new(esc_src.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 3,
            cursor: 11,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "x `*literal`");
    }

    #[test]
    fn removing_emphasis_or_code_in_literal_brackets_validates_all_ref_defs() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 1. Removing emphasis or code inside literal brackets `[**foo**]` /
        //    `[`foo`]` when `[foo]: target.md` exists escapes `[` so literal
        //    brackets stay visible and do not turn into a link.
        for (initial, start, end, key, expected) in [
            (
                "[**foo**]\n\n[foo]: target.md",
                3,
                6,
                'b',
                "\\[foo]\n\n[foo]: target.md",
            ),
            (
                "[`foo`]\n\n[foo]: target.md",
                2,
                5,
                'e',
                "\\[foo]\n\n[foo]: target.md",
            ),
            (
                "[a **foo** b]\n\n[a foo b]: target.md",
                5,
                8,
                'b',
                "\\[a foo b]\n\n[a foo b]: target.md",
            ),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("ard.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection {
                anchor: start,
                cursor: end,
                drag_reveal: None,
            };
            press(&mut editor, KeyCode::Char(key), KeyModifiers::CONTROL);
            let src = editor.tabs[0].document.source().to_owned();
            assert_eq!(src, expected, "{initial:?} Ctrl-{key}");
            let tree =
                md_syntax::DocumentTree::from_str(&src, crate::markdown::md_syntax_options());
            let mut saw_link = false;
            let mut text = String::new();
            for b in tree.root().walk() {
                if b.kind() == SyntaxKind::Paragraph
                    && let Some(inlines) = b.inlines()
                {
                    for inl in inlines.walk() {
                        match inl.kind() {
                            InlineNodeKind::Link { .. } => saw_link = true,
                            InlineNodeKind::Text => text.push_str(inl.range().slice(&src)),
                            InlineNodeKind::Escape { ch } => text.push(*ch),
                            _ => {}
                        }
                    }
                }
            }
            assert!(!saw_link, "unexpected link created in {src:?}");
            assert!(
                text.starts_with('[') && text.ends_with(']'),
                "lost brackets in {text:?}"
            );
        }
    }

    #[test]
    fn formatting_shortcuts_reject_splitting_strikethrough_delimiters() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        let strike = "~~foo~~";
        for key in ['b', 'i', 'e'] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("st.md".into(), Document::new(strike.into()))],
                false,
            );
            editor.tabs[0].selection = Selection {
                anchor: 1,
                cursor: 6,
                drag_reveal: None,
            };
            press(&mut editor, KeyCode::Char(key), KeyModifiers::CONTROL);
            assert_eq!(
                editor.tabs[0].document.source(),
                strike,
                "Ctrl-{key} split strikethrough delimiters"
            );
        }
    }

    #[test]
    fn toggle_inline_supports_strikethrough_underline_and_highlight() {
        let toggle = |src: &str, sel: Selection, marker: &str| {
            let tree = md_syntax::DocumentTree::from_str(src, crate::markdown::md_syntax_options());
            super::toggle_inline(src, &tree, sel, marker)
        };
        for (marker, literal) in [("~~", "a~~b"), ("++", "a++b"), ("==", "a==b")] {
            // Wrap and unwrap a simple selection.
            let src = "hello world";
            let sel = Selection {
                anchor: 0,
                cursor: 5,
                drag_reveal: None,
            };
            let wrapped = toggle(src, sel, marker);
            let mut after = src.to_owned();
            after.replace_range(wrapped.range.clone(), &wrapped.replacement);
            assert_eq!(after, format!("{marker}hello{marker} world"));
            assert_eq!(wrapped.selection.range(), 2..7);

            let unwrapped = toggle(&after, wrapped.selection, marker);
            let mut back = after.clone();
            back.replace_range(unwrapped.range.clone(), &unwrapped.replacement);
            assert_eq!(back, src);
            assert_eq!(unwrapped.selection.range(), 0..5);

            // Split an enclosing styled span when selecting an interior word.
            let enclosed = format!("{marker}one two three{marker}");
            let two_start = enclosed.find("two").unwrap();
            let split = toggle(
                &enclosed,
                Selection {
                    anchor: two_start,
                    cursor: two_start + 3,
                    drag_reveal: None,
                },
                marker,
            );
            let mut split_text = enclosed.clone();
            split_text.replace_range(split.range.clone(), &split.replacement);
            assert_eq!(
                split_text,
                format!("{marker}one{marker} two {marker}three{marker}")
            );

            // Merge an adjacent styled span with trailing plain text.
            let adjacent = format!("{marker}one{marker} two");
            let merge = toggle(
                &adjacent,
                Selection {
                    anchor: 2,
                    cursor: adjacent.len(),
                    drag_reveal: None,
                },
                marker,
            );
            let mut merged = adjacent.clone();
            merged.replace_range(merge.range.clone(), &merge.replacement);
            assert_eq!(merged, format!("{marker}one two{marker}"));

            // Multi-paragraph wrap and unwrap.
            let multi = "first\n\nsecond";
            let multi_sel = Selection {
                anchor: 0,
                cursor: multi.len(),
                drag_reveal: None,
            };
            let multi_wrapped = toggle(multi, multi_sel, marker);
            let mut multi_after = multi.to_owned();
            multi_after.replace_range(multi_wrapped.range.clone(), &multi_wrapped.replacement);
            assert_eq!(
                multi_after,
                format!("{marker}first{marker}\n\n{marker}second{marker}")
            );
            let multi_unwrapped = toggle(&multi_after, multi_wrapped.selection, marker);
            let mut multi_back = multi_after.clone();
            multi_back.replace_range(multi_unwrapped.range.clone(), &multi_unwrapped.replacement);
            assert_eq!(multi_back, multi);

            // Literal delimiter characters inside the selection are escaped so
            // the wrapped span parses cleanly without losing visible text.
            let lit_op = toggle(
                literal,
                Selection {
                    anchor: 0,
                    cursor: literal.len(),
                    drag_reveal: None,
                },
                marker,
            );
            let mut lit_after = literal.to_owned();
            lit_after.replace_range(lit_op.range.clone(), &lit_op.replacement);
            assert!(lit_after.starts_with(marker) && lit_after.ends_with(marker));
            assert!(lit_after.contains('\\'));

            // Wrapping inside a code span interior is rejected as a no-op.
            let code = "`hello world`";
            let code_op = toggle(
                code,
                Selection {
                    anchor: 1,
                    cursor: 6,
                    drag_reveal: None,
                },
                marker,
            );
            assert!(code_op.range.is_empty() && code_op.replacement.is_empty());
        }

        // Literal delimiter characters nested inside another styled span are
        // escaped while keeping the nested span's own delimiters intact.
        for (src, marker, expected) in [
            ("**a==b**", "==", "==**a\\=\\=b**=="),
            ("==a* b_ c==", "*", "*==a\\* b_ c==*"),
            ("**a++b**", "++", "++**a\\+\\+b**++"),
        ] {
            let op = toggle(
                src,
                Selection {
                    anchor: 0,
                    cursor: src.len(),
                    drag_reveal: None,
                },
                marker,
            );
            let mut out = src.to_owned();
            out.replace_range(op.range.clone(), &op.replacement);
            assert_eq!(out, expected);
        }
    }
}
