use std::ops::Range;

use super::EditDelta;
use super::EditOp;
use super::doc::BlockSlice;
use super::doc::ParsedDoc;
use super::doc::crosses_inline_span;
use super::doc::cursor_in_parsed_delimiter;
use super::doc::enclosing_open_bracket;
use super::doc::in_frontmatter;
use super::doc::is_escaped_at;
use super::doc::local_block_context;
use super::doc::needs_leading_backslash_escape;
use super::doc::neighbor_style_signature;
use super::doc::neighbor_styles_preserved;
use super::doc::noop_edit;
use super::doc::overlaps_atomic_interior;
use super::doc::overlaps_code_interior;
use super::doc::preserve_ref_link;
use super::doc::range_overlaps_parsed_delimiter;
use super::doc::surrounding_code_span;
use super::doc::trim_range;
use crate::markdown;
use crate::markdown::frontmatter_end;
use crate::selection::Selection;

pub fn toggle_inline(
    source: &str,
    selection: Selection,
    marker: &str,
) -> EditOp {
    let range = selection.range();
    let m = marker.len();
    let body_start = frontmatter_end(source);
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
        // Parse the document body once to find editable inline spans and
        // existing emphasis/strong ranges in O(N) total time.
        let parsed = ParsedDoc::parse(source, body_start, &clipped);
        if parsed.blocks.is_empty() {
            return EditOp {
                range: range.start..range.start,
                replacement: String::new(),
                selection,
                deltas: None,
            };
        }
        if parsed.blocks.len() >= 2 {
            return toggle_inline_blocks(source, body_start, &parsed, marker);
        }
        let (ref span, in_table) = parsed.block_contexts[0];
        let ctx = BlockSlice {
            source,
            body_start,
            span,
            in_table,
            ref_links: &parsed.ref_links,
            all_ref_defs: &parsed.all_ref_defs,
        };
        if let Some(block) = parsed.blocks.first()
            && *block != trimmed
        {
            return toggle_inline_single(ctx, block, block, &parsed, marker);
        }
        return toggle_inline_single(ctx, &clipped, &trimmed, &parsed, marker);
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
    let parsed = ParsedDoc::parse(source, body_start, &(cursor..cursor));
    let cursor_probe = cursor..cursor;
    if parsed
        .excluded_blocks
        .any_overlapping(&cursor_probe, true, |_| true)
        || is_escaped_at(source, cursor)
        || cursor_in_parsed_delimiter(cursor, source, &parsed)
        || parsed
            .atomic_inlines
            .any_overlapping(&cursor_probe, true, |a| a.start < cursor && cursor < a.end)
        || ((marker == "*" || marker == "**")
            && parsed
                .code
                .any_overlapping(&cursor_probe, true, |c| c.start < cursor && cursor < c.end))
    {
        return EditOp {
            range: cursor..cursor,
            replacement: String::new(),
            selection,
            deltas: None,
        };
    }
    let op = if has_surrounding_marker(source, &(cursor..cursor), &parsed, marker).is_some() {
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
    preserve_ref_link(source, op, &parsed.ref_links)
}

fn toggle_inline_single(
    ctx: BlockSlice<'_>,
    range: &Range<usize>,
    trimmed: &Range<usize>,
    parsed: &ParsedDoc,
    marker: &str,
) -> EditOp {
    let op = toggle_inline_single_inner(ctx, range, trimmed, parsed, marker);
    preserve_ref_link(ctx.source, op, &parsed.ref_links)
}

fn toggle_inline_single_inner(
    ctx: BlockSlice<'_>,
    range: &Range<usize>,
    trimmed: &Range<usize>,
    parsed: &ParsedDoc,
    marker: &str,
) -> EditOp {
    let source = ctx.source;
    let m = marker.len();
    if overlaps_atomic_interior(trimmed, &parsed.atomic_inlines)
        || overlaps_atomic_interior(range, &parsed.atomic_inlines)
    {
        return noop_edit(range);
    }
    if marker == "*" || marker == "**" {
        // Avoid treating literal markers inside a code span as emphasis
        // delimiters or injecting `*`/`**` inside backticks. If the selection
        // matches a code span's full inner content, expand to wrap/unwrap the
        // entire code span instead.
        if let Some((code_outer, _)) = surrounding_code_span(source, trimmed, &parsed.code) {
            return toggle_inline_single_inner(ctx, &code_outer, &code_outer, parsed, marker);
        }
        if overlaps_code_interior(trimmed, &parsed.code)
            || overlaps_code_interior(range, &parsed.code)
        {
            return noop_edit(range);
        }
    }
    if has_enclosed_marker(source, range, parsed, marker) {
        let inner_range = range.start + m..range.end - m;
        return unwrap_emphasis(ctx, range, range, &inner_range, parsed, marker);
    }
    if let Some(outer) = has_surrounding_marker(source, range, parsed, marker) {
        return unwrap_emphasis(ctx, range, &outer, range, parsed, marker);
    }
    if has_enclosed_marker(source, trimmed, parsed, marker) {
        let inner_range = trimmed.start + m..trimmed.end - m;
        return unwrap_emphasis(ctx, range, trimmed, &inner_range, parsed, marker);
    }
    if let Some(outer) = has_surrounding_marker(source, trimmed, parsed, marker) {
        return unwrap_emphasis(ctx, range, &outer, trimmed, parsed, marker);
    }
    if marker == "*" || marker == "**" {
        if let Some(enclosing) = enclosing_emphasis_span(source, trimmed, parsed, marker) {
            return split_enclosing_emphasis(ctx, range, trimmed, &enclosing, parsed, marker);
        }
        if let Some(op) = merge_adjacent_emphasis(ctx, trimmed, parsed, marker) {
            return op;
        }
        if crosses_inline_span(trimmed, &parsed.inlines) {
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
    parsed: &ParsedDoc,
    marker: &str,
) -> EditOp {
    let source = ctx.source;
    let inner = &source[inner_range.clone()];
    if marker != "*" && marker != "**" {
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

    if let Some(op) =
        unwrap_converting_adjacent_underscores(ctx, outer, inner_range, parsed, marker)
    {
        return op;
    }

    // Removing emphasis inside literal brackets (such as `[**foo**]` when
    // `[foo]: target.md` exists) can turn literal text into a reference link.
    // Escape the enclosing `[` so literal brackets stay intact.
    if !ctx.all_ref_defs.is_empty()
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
    parsed: &ParsedDoc,
    marker: &str,
) -> Option<EditOp> {
    let source = ctx.source;
    let bytes = source.as_bytes();
    let left_probe = outer.start..outer.start;
    let right_probe = outer.end..outer.end;
    let left_em = parsed.emphasis.overlapping(&left_probe, true);
    let left_st = parsed.strong.overlapping(&left_probe, true);
    let left = left_em
        .into_iter()
        .chain(left_st)
        .filter(|s| {
            s.end == outer.start
                && s.start < s.end
                && bytes[s.start] == b'_'
                && bytes[s.end - 1] == b'_'
        })
        .min_by_key(|s| s.start);
    let right_em = parsed.emphasis.overlapping(&right_probe, true);
    let right_st = parsed.strong.overlapping(&right_probe, true);
    let right = right_em
        .into_iter()
        .chain(right_st)
        .filter(|s| {
            s.start == outer.end
                && s.start < s.end
                && bytes[s.start] == b'_'
                && bytes[s.end - 1] == b'_'
        })
        .max_by_key(|s| s.end);

    let inner_is_underscore = left.is_none()
        && right.is_none()
        && (parsed
            .emphasis
            .any_overlapping(inner_range, false, |s| *s == *inner_range)
            || parsed
                .strong
                .any_overlapping(inner_range, false, |s| *s == *inner_range))
        && bytes.get(inner_range.start) == Some(&b'_')
        && inner_range.end > inner_range.start
        && bytes.get(inner_range.end - 1) == Some(&b'_');

    if left.is_none() && right.is_none() && !inner_is_underscore {
        return None;
    }

    let edit_start = left.map_or(outer.start, |s| s.start);
    let edit_end = right.map_or(outer.end, |s| s.end);
    let left_cands = match left {
        Some(l) => underscore_span_star_candidates(source, l),
        None => vec![String::new()],
    };
    let inner_cands = if inner_is_underscore {
        underscore_span_star_candidates(source, inner_range)
    } else {
        vec![source[inner_range.clone()].to_owned()]
    };
    let right_cands = match right {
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
        _ => None,
    }
}

fn enclosing_emphasis_span(
    source: &str,
    range: &Range<usize>,
    parsed: &ParsedDoc,
    marker: &str,
) -> Option<EnclosingEmphasis> {
    let m = marker.len();
    let spans = parsed.spans_for(marker);
    let ev = spans.innermost_enclosing(range, 2 * m)?;
    let bytes = source.as_bytes();
    let delim_byte = bytes[ev.start];
    if bytes[ev.end - 1] != delim_byte {
        return None;
    }
    let delim = delim_str(delim_byte, m)?;
    let other_marker = if marker == "*" { "**" } else { "*" };
    let other_m = other_marker.len();
    let companion_target = ev.start + m..ev.end - m;
    let companion = parsed
        .spans_for(other_marker)
        .exact_match(&companion_target)
        .filter(|o| o.len() >= 2 * other_m);
    if let Some(other) = companion
        && bytes[other.start] == bytes[other.end - 1]
        && let Some(keep) = delim_str(bytes[other.start], other_m)
    {
        return Some(EnclosingEmphasis {
            outer: ev.clone(),
            inner: other.start + other_m..other.end - other_m,
            delim,
            keep_outer: Some(keep),
        });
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
    parsed: &ParsedDoc,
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
            return unwrap_emphasis(
                ctx,
                orig_range,
                &enclosing.outer,
                &enclosing.inner,
                parsed,
                marker,
            );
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
    let crosses_inner = parsed.inlines.any_overlapping(&sel, false, |s| {
        s.start >= enclosing.inner.start
            && s.end <= enclosing.inner.end
            && ((s.start < sel.start && sel.start < s.end)
                || (s.start < sel.end && sel.end < s.end))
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
    parsed: &ParsedDoc,
    marker: &str,
) -> Option<EditOp> {
    let source = ctx.source;
    let m = marker.len();
    let spans = parsed.spans_for(marker);
    let mut overlapping: Vec<&Range<usize>> = Vec::new();
    for s in spans.overlapping(trimmed, true) {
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

    if crosses_inline_span(&union, &parsed.inlines) {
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
    for rl in parsed.ref_links.overlapping(&union) {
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

fn visible_signature(markdown: &str) -> String {
    use pulldown_cmark::Event;
    use pulldown_cmark::Parser;

    let opts = markdown::options();
    let mut sig = String::with_capacity(markdown.len());
    for event in Parser::new_ext(markdown, opts) {
        match event {
            Event::Text(t) => sig.push_str(&t),
            Event::Code(t) => {
                sig.push('\0');
                sig.push('C');
                sig.push_str(&t);
                sig.push('\0');
            }
            Event::InlineHtml(t) => {
                sig.push('\0');
                sig.push('H');
                sig.push_str(&t);
                sig.push('\0');
            }
            Event::SoftBreak => sig.push_str("\0S"),
            Event::HardBreak => sig.push_str("\0B"),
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
    use pulldown_cmark::Event;
    use pulldown_cmark::Parser;
    use pulldown_cmark::Tag;

    let source = block.source;
    let (ctx, prefix) = local_block_context(block, edit_range);
    let ref_defs = block.all_ref_defs;
    let mut before = String::with_capacity(prefix.len() + ctx.len() + ref_defs.len());
    before.push_str(prefix);
    before.push_str(&source[ctx.clone()]);
    before.push_str(ref_defs);

    let enclosing_rl = block.ref_links.find_enclosing_shortcut_label(edit_range);
    let mut after =
        String::with_capacity(prefix.len() + ctx.len() + replacement.len() + ref_defs.len() + 16);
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
    after.push_str(ref_defs);

    if visible_signature(&before) != visible_signature(&after) {
        return false;
    }
    let local_edit_start = edit_range.start - ctx.start + prefix.len();
    let local_before_edit = local_edit_start..edit_range.end - ctx.start + prefix.len();
    let lead_bs = usize::from(
        replacement.starts_with('\\') && needs_leading_backslash_escape(source, edit_range.start),
    );
    let local_after_edit = local_edit_start + lead_bs..local_edit_start + replacement.len();
    if neighbor_style_signature(&before, &local_before_edit)
        != neighbor_style_signature(&after, &local_after_edit)
    {
        return false;
    }
    let local_check =
        check_range.start - ctx.start + prefix.len()..check_range.end - ctx.start + prefix.len();
    let opts = markdown::options();
    let mut has_covering = false;
    for (event, r) in Parser::new_ext(&after, opts).into_offset_iter() {
        let matches_kind = matches!(
            (&event, marker),
            (Event::Start(Tag::Emphasis), "*") | (Event::Start(Tag::Strong), "**")
        );
        if matches_kind && r.start <= local_check.start && r.end >= local_check.end {
            has_covering = true;
            break;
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
    if marker != "*" && marker != "**" {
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

    // Fall back to escaping literal asterisks that are outside parsed
    // emphasis/code spans in `inner`, remapping selection offsets cleanly
    // through any inserted escape backslashes.
    let (escaped, escaped_sel) = escape_literal_asterisks_mapped(&base_body, base_sel);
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

fn escape_literal_asterisks_mapped(
    inner: &str,
    sel: Range<usize>,
) -> (String, Range<usize>) {
    use pulldown_cmark::Event;
    use pulldown_cmark::Parser;
    use pulldown_cmark::Tag;

    let opts = markdown::options();
    let mut protected = vec![false; inner.len()];
    for (event, range) in Parser::new_ext(inner, opts).into_offset_iter() {
        if matches!(
            event,
            Event::Code(_) | Event::Start(Tag::Emphasis | Tag::Strong)
        ) {
            for flag in &mut protected[range.start.min(inner.len())..range.end.min(inner.len())] {
                *flag = true;
            }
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
        if ch == '*' && !protected[i] && !is_escaped_at(inner, i) {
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
    parsed: &ParsedDoc,
    marker: &str,
) -> EditOp {
    let blocks = &parsed.blocks;
    let m = marker.len();
    let all_formatted = blocks.iter().all(|b| {
        has_enclosed_marker(source, b, parsed, marker)
            || has_surrounding_marker(source, b, parsed, marker).is_some()
            || ((marker == "*" || marker == "**")
                && enclosing_emphasis_span(source, b, parsed, marker).is_some())
    });

    let mut edits: Vec<(Range<usize>, String)> = Vec::with_capacity(blocks.len());
    for (b, (block_ctx, in_table)) in blocks.iter().zip(&parsed.block_contexts) {
        let ctx = BlockSlice {
            source,
            body_start,
            span: block_ctx,
            in_table: *in_table,
            ref_links: &parsed.ref_links,
            all_ref_defs: &parsed.all_ref_defs,
        };
        if all_formatted {
            let op = toggle_inline_single(ctx, b, b, parsed, marker);
            edits.push((op.range, op.replacement));
        } else if (marker == "*" || marker == "**")
            && enclosing_emphasis_span(source, b, parsed, marker).is_some()
        {
            // Already formatted inside an enclosing span of the same kind.
            edits.push((b.clone(), source[b.clone()].to_owned()));
        } else if (marker == "*" || marker == "**")
            && let Some(op) = merge_adjacent_emphasis(ctx, b, parsed, marker)
        {
            let op = preserve_ref_link(source, op, &parsed.ref_links);
            edits.push((op.range, op.replacement));
        } else if overlaps_code_interior(b, &parsed.code)
            || overlaps_atomic_interior(b, &parsed.atomic_inlines)
            || crosses_inline_span(b, &parsed.inlines)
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
                &parsed.ref_links,
            );
            edits.push((op.range, op.replacement));
        } else {
            edits.push((b.clone(), source[b.clone()].to_owned()));
        }
    }

    let first_block = blocks.first().expect("non-empty blocks");
    let last_block = blocks.last().expect("non-empty blocks");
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
    parsed: &ParsedDoc,
    marker: &str,
) -> bool {
    let selected = &source[range.clone()];
    let m = marker.len();
    let Some(delim) = matching_emphasis_delim(selected, marker) else {
        return false;
    };
    if marker == "*" || marker == "**" {
        if overlaps_code_interior(range, &parsed.code) || is_escaped_at(source, range.start) {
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
        // (for example `***hello***` or `___hello___`) and validate in O(log N)
        // against the pre-parsed emphasis/strong spans.
        let extra_left = source[..range.start]
            .bytes()
            .rev()
            .take_while(|&b| b == delim)
            .count();
        let extra_right = source[range.end..]
            .bytes()
            .take_while(|&b| b == delim)
            .count();
        let extra = extra_left.min(extra_right);
        let full_start = range.start - extra;
        let full_end = range.end + extra;
        let inner_start = range.start + m;
        let inner_end = range.end - m;
        let spans = parsed.spans_for(marker).as_slice();
        let first = spans.partition_point(|r| r.start < full_start);
        for ev_range in &spans[first..] {
            if ev_range.start >= inner_start {
                break;
            }
            if ev_range.end <= full_end && ev_range.end > inner_end {
                return true;
            }
        }
        return false;
    }
    true
}

fn has_surrounding_marker(
    source: &str,
    range: &Range<usize>,
    parsed: &ParsedDoc,
    marker: &str,
) -> Option<Range<usize>> {
    if (marker == "*" || marker == "**")
        && parsed
            .code
            .any_overlapping(range, true, |c| c.start < range.start && range.end < c.end)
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
            if left_run == m && right_run == m && !range_overlaps_parsed_delimiter(&outer, parsed) {
                return Some(outer);
            }
        } else if has_enclosed_marker(source, &outer, parsed, marker) {
            return Some(outer);
        }
    }
    None
}
