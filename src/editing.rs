use std::ops::Range;

use crop::Rope;

use crate::markdown::BlockContext;
use crate::markdown::Preview;
use crate::markdown::frontmatter_end;
use crate::selection::Selection;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditDelta {
    pub start: usize,
    pub removed_len: usize,
    pub inserted_len: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct EditOp {
    pub range: Range<usize>,
    pub replacement: String,
    pub selection: Selection,
    pub deltas: Option<Vec<EditDelta>>,
}

impl EditOp {
    fn single(
        range: Range<usize>,
        replacement: String,
        selection: Selection,
    ) -> Self {
        Self {
            range,
            replacement,
            selection,
            deltas: None,
        }
    }
}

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

#[derive(Clone, Copy)]
struct BlockSlice<'a> {
    source: &'a str,
    body_start: usize,
    span: &'a Range<usize>,
    in_table: bool,
    ref_links: &'a RefLinkIndex,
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

fn overlaps_atomic_interior(
    range: &Range<usize>,
    atomics: &SpanIndex,
) -> bool {
    atomics.any_overlapping(range, false, |a| {
        !(range.start <= a.start && a.end <= range.end)
    })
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

fn neighbor_style_signature(
    markdown: &str,
    excluded: &Range<usize>,
) -> String {
    use pulldown_cmark::Event;
    use pulldown_cmark::Options;
    use pulldown_cmark::Parser;
    use pulldown_cmark::Tag;
    use pulldown_cmark::TagEnd;

    let opts = Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TABLES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_GFM;
    let mut sig = String::with_capacity(markdown.len());
    let mut em = 0usize;
    let mut strong = 0usize;
    let mut strike = 0usize;
    let mut link = 0usize;
    for (event, r) in Parser::new_ext(markdown, opts).into_offset_iter() {
        match event {
            Event::Start(Tag::Emphasis) => em += 1,
            Event::End(TagEnd::Emphasis) => em = em.saturating_sub(1),
            Event::Start(Tag::Strong) => strong += 1,
            Event::End(TagEnd::Strong) => strong = strong.saturating_sub(1),
            Event::Start(Tag::Strikethrough) => strike += 1,
            Event::End(TagEnd::Strikethrough) => strike = strike.saturating_sub(1),
            Event::Start(Tag::Link { .. }) => link += 1,
            Event::End(TagEnd::Link) => link = link.saturating_sub(1),
            Event::Text(t) => {
                let flags = u8::from(em > 0)
                    | (u8::from(strong > 0) << 1)
                    | (u8::from(strike > 0) << 2)
                    | (u8::from(link > 0) << 3);
                let tag = char::from(b'a' + flags);
                if r.end <= excluded.start || r.start >= excluded.end {
                    for ch in t.chars() {
                        sig.push(tag);
                        sig.push(ch);
                    }
                } else if t.len() == r.len() {
                    for (rel, ch) in t.char_indices() {
                        let abs = r.start + rel;
                        if abs < excluded.start || abs >= excluded.end {
                            sig.push(tag);
                            sig.push(ch);
                        }
                    }
                }
            }
            Event::Code(t) if r.end <= excluded.start || r.start >= excluded.end => {
                let flags = u8::from(em > 0)
                    | (u8::from(strong > 0) << 1)
                    | (u8::from(strike > 0) << 2)
                    | (u8::from(link > 0) << 3);
                let tag = char::from(b'a' + flags);
                for ch in t.chars() {
                    sig.push(tag);
                    sig.push(ch);
                }
            }
            _ => {}
        }
    }
    sig
}

fn neighbor_styles_preserved(
    block: BlockSlice<'_>,
    before_excl: &Range<usize>,
    edit_range: &Range<usize>,
    replacement: &str,
    after_excl: &Range<usize>,
) -> bool {
    let source = block.source;
    let (ctx, prefix) = local_block_context(block, edit_range);
    let mut ref_defs = String::new();
    for rl in block.ref_links.overlapping(&ctx) {
        ref_defs.push_str("\n\n[");
        ref_defs.push_str(&source[rl.key.clone()]);
        ref_defs.push_str("]: u");
    }
    let mut before = String::with_capacity(prefix.len() + ctx.len() + ref_defs.len());
    before.push_str(prefix);
    before.push_str(&source[ctx.clone()]);
    before.push_str(&ref_defs);

    let mut after =
        String::with_capacity(prefix.len() + ctx.len() + replacement.len() + ref_defs.len());
    after.push_str(prefix);
    after.push_str(&source[ctx.start..edit_range.start]);
    after.push_str(replacement);
    after.push_str(&source[edit_range.end..ctx.end]);
    after.push_str(&ref_defs);

    let local_before = before_excl.start.saturating_sub(ctx.start) + prefix.len()
        ..before_excl.end.saturating_sub(ctx.start) + prefix.len();
    let local_after = after_excl.start.saturating_sub(ctx.start) + prefix.len()
        ..after_excl.end.saturating_sub(ctx.start) + prefix.len();
    neighbor_style_signature(&before, &local_before)
        == neighbor_style_signature(&after, &local_after)
}

fn preserve_ref_link(
    source: &str,
    op: EditOp,
    ref_links: &RefLinkIndex,
) -> EditOp {
    if op.range.is_empty() && op.replacement.is_empty() {
        return op;
    }
    let Some(rl) = ref_links.find_enclosing_shortcut_label(&op.range) else {
        return op;
    };
    let key = &source[rl.key.clone()];
    let tail = &source[op.range.end..rl.close_bracket];
    let replacement = format!("{}{tail}][{key}]", op.replacement);
    EditOp {
        range: op.range.start..rl.full.end,
        replacement,
        selection: op.selection,
        deltas: None,
    }
}

fn crosses_inline_span(
    range: &Range<usize>,
    inlines: &SpanIndex,
) -> bool {
    inlines.any_overlapping(range, false, |s| {
        !(range.start <= s.start && s.end <= range.end)
            && !(s.start < range.start && range.end < s.end)
    })
}

fn noop_edit(range: &Range<usize>) -> EditOp {
    EditOp {
        range: range.start..range.start,
        replacement: String::new(),
        selection: Selection {
            anchor: range.start,
            cursor: range.end,
            drag_reveal: None,
        },
        deltas: None,
    }
}

fn overlaps_code_interior(
    range: &Range<usize>,
    code_spans: &SpanIndex,
) -> bool {
    code_spans.any_overlapping(range, false, |c| {
        !(range.start <= c.start && c.end <= range.end)
    })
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

fn local_block_context(
    ctx: BlockSlice<'_>,
    edit_range: &Range<usize>,
) -> (Range<usize>, &'static str) {
    let source = ctx.source;
    let body_start = ctx.body_start;
    let span = ctx.span.start.min(edit_range.start)..ctx.span.end.max(edit_range.end);
    if ctx.in_table {
        // Table cell text cannot trigger block-level syntax such as headings
        // or lists; prefix with `"x "` so the isolated cell stays inline.
        return (span, "x ");
    }
    let line_start = source[body_start..span.start]
        .rfind('\n')
        .map_or(body_start, |i| body_start + i + 1);
    let line_end = source[span.end..]
        .find('\n')
        .map_or(source.len(), |i| span.end + i);
    // Drop excess 4+ space indentation on line 0 (for example a nested list
    // item or continuation paragraph inside a list) so the isolated block does
    // not turn into an indented code block while still catching real block
    // markers such as `# `, `- `, or `> `.
    let lead_spaces = source[line_start..span.start]
        .bytes()
        .take_while(|&b| b == b' ')
        .count();
    let ctx_start = if lead_spaces >= 4 {
        line_start + lead_spaces
    } else {
        line_start
    };
    (ctx_start..line_end, "")
}

fn visible_signature(markdown: &str) -> String {
    use pulldown_cmark::Event;
    use pulldown_cmark::Options;
    use pulldown_cmark::Parser;

    let opts = Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TABLES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_GFM;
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
    use pulldown_cmark::Options;
    use pulldown_cmark::Parser;
    use pulldown_cmark::Tag;

    let source = block.source;
    let (ctx, prefix) = local_block_context(block, edit_range);
    let mut ref_defs = String::new();
    for rl in block.ref_links.overlapping(&ctx) {
        ref_defs.push_str("\n\n[");
        ref_defs.push_str(&source[rl.key.clone()]);
        ref_defs.push_str("]: u");
    }
    let mut before = String::with_capacity(prefix.len() + ctx.len() + ref_defs.len());
    before.push_str(prefix);
    before.push_str(&source[ctx.clone()]);
    before.push_str(&ref_defs);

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
    after.push_str(&ref_defs);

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
    let opts = Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TABLES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_GFM;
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
    use pulldown_cmark::Options;
    use pulldown_cmark::Parser;
    use pulldown_cmark::Tag;

    let opts = Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS;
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

pub fn toggle_code(
    source: &str,
    selection: Selection,
) -> EditOp {
    let range = selection.range();
    let body_start = frontmatter_end(source);
    if range.is_empty() {
        return toggle_inline(source, selection, "`");
    }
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

    // Format each inline block separately when selection spans multiple
    // paragraphs, list items, or footnote definitions.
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
        return toggle_code_blocks(source, body_start, &parsed);
    }
    let (ref span, in_table) = parsed.block_contexts[0];
    let ctx = BlockSlice {
        source,
        body_start,
        span,
        in_table,
        ref_links: &parsed.ref_links,
    };
    if let Some(block) = parsed.blocks.first()
        && *block != trimmed
    {
        if is_escaped_at(source, trimmed.start)
            && block.start + 1 == trimmed.start
            && block.end == trimmed.end
        {
            return toggle_code_single(ctx, block, &trimmed, &parsed);
        }
        return toggle_code_single(ctx, block, block, &parsed);
    }
    toggle_code_single(ctx, &clipped, &trimmed, &parsed)
}

fn toggle_code_single(
    ctx: BlockSlice<'_>,
    range: &Range<usize>,
    trimmed: &Range<usize>,
    parsed: &ParsedDoc,
) -> EditOp {
    let op = toggle_code_single_inner(ctx, range, trimmed, parsed);
    preserve_ref_link(ctx.source, op, &parsed.ref_links)
}

fn is_parsed_code_span(
    range: &Range<usize>,
    code_spans: &SpanIndex,
) -> bool {
    code_spans.exact_match(range).is_some()
}

fn toggle_code_single_inner(
    ctx: BlockSlice<'_>,
    range: &Range<usize>,
    trimmed: &Range<usize>,
    parsed: &ParsedDoc,
) -> EditOp {
    let source = ctx.source;
    let selected = &source[range.clone()];

    // Unwrap only if the selection is an actual parsed code span in `source`,
    // not literal backticks inside a larger multi-backtick code span.
    if is_parsed_code_span(range, &parsed.code)
        && let Some(unwrapped) = unwrap_code_span(selected)
    {
        return unwrap_code_span_in_context(ctx, range, range, unwrapped);
    }

    // Unwrap if a single parsed code span in `source` encloses this selection.
    if let Some((outer, _)) = surrounding_code_span(source, range, &parsed.code) {
        return unwrap_code_span_in_context(ctx, range, &outer, selected);
    }

    let inner = &source[trimmed.clone()];
    if is_parsed_code_span(trimmed, &parsed.code)
        && let Some(unwrapped) = unwrap_code_span(inner)
    {
        return unwrap_code_span_in_context(ctx, range, trimmed, unwrapped);
    }
    if let Some((outer, _)) = surrounding_code_span(source, trimmed, &parsed.code) {
        return unwrap_code_span_in_context(ctx, range, &outer, inner);
    }

    if let Some(op) = split_or_merge_code_span(ctx, range, trimmed, parsed) {
        return op;
    }
    if overlaps_atomic_interior(trimmed, &parsed.atomic_inlines)
        || overlaps_atomic_interior(range, &parsed.atomic_inlines)
        || crosses_inline_span(trimmed, &parsed.inlines)
    {
        return noop_edit(range);
    }

    let edit_target = if is_escaped_at(source, trimmed.start)
        && range.start + 1 == trimmed.start
        && range.end == trimmed.end
    {
        range
    } else {
        trimmed
    };
    let Some((replacement, prefix_len, pad)) = wrap_code_in_context(ctx, edit_target, inner) else {
        return noop_edit(range);
    };
    EditOp::single(
        edit_target.clone(),
        replacement,
        Selection {
            anchor: edit_target.start + prefix_len + pad,
            cursor: edit_target.start + prefix_len + pad + inner.len(),
            drag_reveal: None,
        },
    )
}

fn needs_leading_backslash_escape(
    source: &str,
    offset: usize,
) -> bool {
    if offset == 0 || is_escaped_at(source, offset) {
        return false;
    }
    let bs = source[..offset]
        .bytes()
        .rev()
        .take_while(|&b| b == b'\\')
        .count();
    bs % 2 == 1
}

fn code_wrap_valid_in_context(
    block: BlockSlice<'_>,
    edit_range: &Range<usize>,
    replacement: &str,
    code_range: &Range<usize>,
) -> bool {
    use pulldown_cmark::Event;
    use pulldown_cmark::Options;
    use pulldown_cmark::Parser;
    use pulldown_cmark::Tag;

    let source = block.source;
    let (ctx, prefix) = local_block_context(block, edit_range);
    let mut after = String::with_capacity(prefix.len() + ctx.len() + replacement.len());
    after.push_str(prefix);
    after.push_str(&source[ctx.start..edit_range.start]);
    after.push_str(replacement);
    after.push_str(&source[edit_range.end..ctx.end]);

    let local_code =
        code_range.start - ctx.start + prefix.len()..code_range.end - ctx.start + prefix.len();
    let opts = Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TABLES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_GFM;
    let mut saw_code = false;
    for (event, r) in Parser::new_ext(&after, opts).into_offset_iter() {
        if matches!(event, Event::Start(Tag::CodeBlock(_))) {
            return false;
        }
        if matches!(event, Event::Code(_)) && r == local_code {
            saw_code = true;
        }
    }
    saw_code
}

fn wrap_code_in_context(
    ctx: BlockSlice<'_>,
    range: &Range<usize>,
    inner: &str,
) -> Option<(String, usize, usize)> {
    let lead_bs = usize::from(needs_leading_backslash_escape(ctx.source, range.start));
    let (wrapped, fence_len, pad) = wrap_code_span(inner);
    let replacement = if lead_bs > 0 {
        format!("\\{wrapped}")
    } else {
        wrapped
    };
    let code_range = range.start + lead_bs..range.start + replacement.len();
    if code_wrap_valid_in_context(ctx, range, &replacement, &code_range) {
        Some((replacement, lead_bs + fence_len, pad))
    } else {
        None
    }
}

fn code_span_literal_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push(' ');
        } else if ch == '\n' {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}

fn looks_like_html_entity(s: &str) -> bool {
    let Some(rest) = s.strip_prefix('&') else {
        return false;
    };
    let Some(semi) = rest.bytes().take(33).position(|b| b == b';') else {
        return false;
    };
    let body = &rest[..semi];
    if let Some(num) = body.strip_prefix('#') {
        if let Some(hex) = num.strip_prefix(['x', 'X']) {
            !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit())
        } else {
            !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit())
        }
    } else {
        body.len() >= 2
            && body.as_bytes()[0].is_ascii_alphabetic()
            && body.bytes().all(|b| b.is_ascii_alphanumeric())
    }
}

fn escape_markdown_literal(
    raw: &str,
    in_table: bool,
    escape_all_punct: bool,
) -> String {
    let mut out = String::with_capacity(raw.len() + 8);
    if escape_all_punct {
        for ch in raw.chars() {
            if ch.is_ascii_punctuation() {
                out.push('\\');
            }
            out.push(ch);
        }
        return out;
    }

    let bytes = raw.as_bytes();
    let mut at_line_start = true;
    let mut order_delim_at: Option<usize> = None;
    for (i, ch) in raw.char_indices() {
        if ch == '\n' || ch == '\r' {
            out.push(ch);
            at_line_start = true;
            order_delim_at = None;
            continue;
        }
        if at_line_start && matches!(ch, ' ' | '\t') {
            out.push(ch);
            continue;
        }
        if at_line_start {
            at_line_start = false;
            let rest = &raw[i..];
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            if (1..=9).contains(&digits)
                && rest
                    .as_bytes()
                    .get(digits)
                    .is_some_and(|&b| b == b'.' || b == b')')
            {
                order_delim_at = Some(i + digits);
            }
            if matches!(ch, '#' | '-' | '+' | '=' | '>') {
                out.push('\\');
                out.push(ch);
                continue;
            }
        }
        if order_delim_at == Some(i) {
            order_delim_at = None;
            out.push('\\');
            out.push(ch);
            continue;
        }
        let needs_escape = match ch {
            '\\' | '*' | '_' | '~' | '`' | '[' | ']' | '<' => true,
            '&' => looks_like_html_entity(&raw[i..]),
            '!' => bytes.get(i + 1) == Some(&b'['),
            '|' => in_table,
            '#' => {
                let tail = &raw[i..];
                let line_tail = tail.split(['\r', '\n']).next().unwrap_or(tail);
                line_tail
                    .trim_end_matches([' ', '\t'])
                    .bytes()
                    .all(|b| b == b'#')
            }
            _ => false,
        };
        if needs_escape {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn block_skeleton(markdown: &str) -> Vec<u8> {
    use pulldown_cmark::Event;
    use pulldown_cmark::HeadingLevel;
    use pulldown_cmark::Options;
    use pulldown_cmark::Parser;
    use pulldown_cmark::Tag;
    use pulldown_cmark::TagEnd;

    let opts = Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TABLES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_GFM;
    let mut out = Vec::new();
    for event in Parser::new_ext(markdown, opts) {
        let code = match event {
            Event::Start(Tag::Paragraph) => 1,
            Event::End(TagEnd::Paragraph) => 2,
            Event::Start(Tag::Heading { level, .. }) => match level {
                HeadingLevel::H1 => 11,
                HeadingLevel::H2 => 12,
                HeadingLevel::H3 => 13,
                HeadingLevel::H4 => 14,
                HeadingLevel::H5 => 15,
                HeadingLevel::H6 => 16,
            },
            Event::End(TagEnd::Heading(_)) => 19,
            Event::Start(Tag::BlockQuote(_)) => 20,
            Event::End(TagEnd::BlockQuote(_)) => 21,
            Event::Start(Tag::CodeBlock(_)) => 22,
            Event::End(TagEnd::CodeBlock) => 23,
            Event::Start(Tag::HtmlBlock) => 24,
            Event::End(TagEnd::HtmlBlock) => 25,
            Event::Start(Tag::List(_)) => 26,
            Event::End(TagEnd::List(_)) => 27,
            Event::Start(Tag::Item) => 28,
            Event::End(TagEnd::Item) => 29,
            Event::Start(Tag::FootnoteDefinition(_)) => 30,
            Event::End(TagEnd::FootnoteDefinition) => 31,
            Event::Start(Tag::Table(_)) => 32,
            Event::End(TagEnd::Table) => 33,
            Event::Start(Tag::TableHead) => 34,
            Event::End(TagEnd::TableHead) => 35,
            Event::Start(Tag::TableRow) => 36,
            Event::End(TagEnd::TableRow) => 37,
            Event::Start(Tag::TableCell) => 38,
            Event::End(TagEnd::TableCell) => 39,
            Event::Rule => 40,
            Event::TaskListMarker(_) => 41,
            _ => continue,
        };
        out.push(code);
    }
    out
}

fn has_unescaped_pipe(s: &str) -> bool {
    for (i, ch) in s.char_indices() {
        if ch == '|' && !is_escaped_at(s, i) {
            return true;
        }
    }
    false
}

fn code_unwrap_valid_in_context(
    block: BlockSlice<'_>,
    edit_range: &Range<usize>,
    replacement: &str,
    mid_rel: &Range<usize>,
    expected_literal: &str,
) -> bool {
    use pulldown_cmark::Event;
    use pulldown_cmark::Options;
    use pulldown_cmark::Parser;
    use pulldown_cmark::Tag;

    if block.in_table && has_unescaped_pipe(&replacement[mid_rel.clone()]) {
        return false;
    }

    let source = block.source;
    let (ctx, prefix) = local_block_context(block, edit_range);
    let mut ref_defs = String::new();
    for rl in block.ref_links.overlapping(&ctx) {
        ref_defs.push_str("\n\n[");
        ref_defs.push_str(&source[rl.key.clone()]);
        ref_defs.push_str("]: u");
    }
    let mut before = String::with_capacity(prefix.len() + ctx.len() + ref_defs.len());
    before.push_str(prefix);
    before.push_str(&source[ctx.clone()]);
    before.push_str(&ref_defs);

    let mut after =
        String::with_capacity(prefix.len() + ctx.len() + replacement.len() + ref_defs.len());
    after.push_str(prefix);
    after.push_str(&source[ctx.start..edit_range.start]);
    after.push_str(replacement);
    after.push_str(&source[edit_range.end..ctx.end]);
    after.push_str(&ref_defs);

    if block_skeleton(&before) != block_skeleton(&after) {
        return false;
    }

    let local_edit_start = edit_range.start - ctx.start + prefix.len();
    let local_before_edit = local_edit_start..edit_range.end - ctx.start + prefix.len();
    let local_after_edit = local_edit_start..local_edit_start + replacement.len();
    let local_check = local_edit_start + mid_rel.start..local_edit_start + mid_rel.end;

    let opts = Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TABLES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_GFM;
    let mut rendered = String::with_capacity(expected_literal.len());
    for (event, r) in Parser::new_ext(&after, opts).into_offset_iter() {
        let overlaps = r.start < local_check.end && r.end > local_check.start;
        if !overlaps {
            continue;
        }
        let strictly_encloses = r.start < local_check.start && r.end > local_check.end;
        match event {
            Event::Start(
                Tag::Emphasis
                | Tag::Strong
                | Tag::Strikethrough
                | Tag::Link { .. }
                | Tag::Image { .. },
            ) => {
                if !strictly_encloses {
                    return false;
                }
            }
            Event::Code(_)
            | Event::InlineHtml(_)
            | Event::Html(_)
            | Event::FootnoteReference(_)
            | Event::HardBreak => return false,
            Event::Text(t) => {
                if r.start >= local_check.start && r.end <= local_check.end {
                    rendered.push_str(&t);
                } else if t.len() == r.len() {
                    let s = local_check.start.saturating_sub(r.start);
                    let e = local_check.end.min(r.end) - r.start;
                    rendered.push_str(&t[s..e]);
                } else {
                    return false;
                }
            }
            Event::SoftBreak if r.start >= local_check.start && r.end <= local_check.end => {
                rendered.push(' ');
            }
            _ => {}
        }
    }
    if rendered != expected_literal {
        return false;
    }
    neighbor_style_signature(&before, &local_before_edit)
        == neighbor_style_signature(&after, &local_after_edit)
}

fn unwrap_code_span_in_context(
    ctx: BlockSlice<'_>,
    orig_range: &Range<usize>,
    outer: &Range<usize>,
    raw: &str,
) -> EditOp {
    let expected = code_span_literal_text(raw);
    let may_resolve_ref = raw.contains('[') && raw.contains(']') && ctx.source.contains("]:");
    let candidates = [
        (!may_resolve_ref).then(|| raw.to_owned()),
        Some(escape_markdown_literal(raw, ctx.in_table, false)),
        Some(escape_markdown_literal(raw, ctx.in_table, true)),
    ];
    for candidate in candidates.into_iter().flatten() {
        let rel = 0..candidate.len();
        if code_unwrap_valid_in_context(ctx, outer, &candidate, &rel, &expected) {
            return EditOp {
                range: outer.clone(),
                replacement: candidate.clone(),
                selection: Selection {
                    anchor: outer.start,
                    cursor: outer.start + candidate.len(),
                    drag_reveal: None,
                },
                deltas: None,
            };
        }
    }
    noop_edit(orig_range)
}

fn split_or_merge_code_span(
    ctx: BlockSlice<'_>,
    orig_range: &Range<usize>,
    trimmed: &Range<usize>,
    parsed: &ParsedDoc,
) -> Option<EditOp> {
    let source = ctx.source;
    let code_spans = &parsed.code;
    // Check if `trimmed` is inside a single existing code span.
    if let Some(code_range) = code_spans.innermost_enclosing(trimmed, 2) {
        let raw = &source[code_range.clone()];
        let ticks = raw.bytes().take_while(|&b| b == b'`').count();
        if ticks == 0 || raw.len() < 2 * ticks {
            return Some(noop_edit(orig_range));
        }
        let inner_start = code_range.start + ticks;
        let inner_end = code_range.end - ticks;
        let has_pad = inner_end >= inner_start + 2
            && source.as_bytes()[inner_start] == b' '
            && source.as_bytes()[inner_end - 1] == b' '
            && source[inner_start..inner_end].bytes().any(|b| b != b' ');
        let pad = usize::from(has_pad);
        let content_start = inner_start + pad;
        let content_end = inner_end - pad;
        let sel_start = trimmed.start.max(content_start);
        let sel_end = trimmed.end.min(content_end);
        if sel_start >= sel_end {
            return Some(noop_edit(orig_range));
        }
        if sel_start == content_start && sel_end == content_end {
            let content = &source[content_start..content_end];
            return Some(unwrap_code_span_in_context(
                ctx, orig_range, code_range, content,
            ));
        }
        let left_raw = &source[content_start..sel_start];
        let mid = &source[sel_start..sel_end];
        let right_raw = &source[sel_end..content_end];
        let left_core = left_raw.trim_end();
        let left_ws = &left_raw[left_core.len()..];
        let right_core = right_raw.trim_start();
        let right_ws = &right_raw[..right_raw.len() - right_core.len()];
        let mut prefix_part = String::new();
        if !left_core.is_empty() {
            let (w, _, _) = wrap_code_span(left_core);
            prefix_part.push_str(&w);
        }
        prefix_part.push_str(left_ws);
        let mut suffix_part = String::new();
        suffix_part.push_str(right_ws);
        if !right_core.is_empty() {
            let (w, _, _) = wrap_code_span(right_core);
            suffix_part.push_str(&w);
        }
        let expected = code_span_literal_text(mid);
        let may_resolve_ref = mid.contains('[') && mid.contains(']') && source.contains("]:");
        let candidates = [
            (!may_resolve_ref).then(|| mid.to_owned()),
            Some(escape_markdown_literal(mid, ctx.in_table, false)),
            Some(escape_markdown_literal(mid, ctx.in_table, true)),
        ];
        for mid_cand in candidates.into_iter().flatten() {
            let mut out =
                String::with_capacity(prefix_part.len() + mid_cand.len() + suffix_part.len());
            out.push_str(&prefix_part);
            let mid_rel_start = out.len();
            out.push_str(&mid_cand);
            let mid_rel_end = out.len();
            out.push_str(&suffix_part);
            if code_unwrap_valid_in_context(
                ctx,
                code_range,
                &out,
                &(mid_rel_start..mid_rel_end),
                &expected,
            ) {
                let mid_start = code_range.start + mid_rel_start;
                return Some(EditOp {
                    range: code_range.clone(),
                    replacement: out,
                    selection: Selection {
                        anchor: mid_start,
                        cursor: mid_start + mid_cand.len(),
                        drag_reveal: None,
                    },
                    deltas: None,
                });
            }
        }
        return Some(noop_edit(orig_range));
    }

    // Check if `trimmed` touches or partially straddles existing code spans at
    // its endpoints. Leave code spans strictly contained inside `trimmed`
    // alone so wrapping `"code with `ticks` inside"` keeps the inner backticks.
    let overlapping: Vec<&Range<usize>> = code_spans
        .overlapping(trimmed, true)
        .into_iter()
        .filter(|c| {
            (c.start < trimmed.start && c.end >= trimmed.start)
                || (c.start <= trimmed.end && c.end > trimmed.end)
        })
        .collect();
    if overlapping.is_empty() {
        return None;
    }
    let union_start = trimmed.start.min(overlapping[0].start);
    let union_end = trimmed.end.max(overlapping[overlapping.len() - 1].end);
    let union = union_start..union_end;
    if overlaps_atomic_interior(&union, &parsed.atomic_inlines)
        || crosses_inline_span(&union, &parsed.inlines)
    {
        return Some(noop_edit(orig_range));
    }
    let mut merged = String::with_capacity(union_end - union_start);
    let mut pos = union_start;
    let mut sel_start = None;
    let mut sel_end = None;
    for c in &overlapping {
        if c.start > pos {
            if sel_start.is_none() && pos <= trimmed.start && trimmed.start < c.start {
                sel_start = Some(merged.len() + (trimmed.start - pos));
            }
            if sel_end.is_none() && pos <= trimmed.end && trimmed.end < c.start {
                sel_end = Some(merged.len() + (trimmed.end - pos));
            }
            merged.push_str(&source[pos..c.start]);
        }
        let raw = &source[c.start..c.end];
        let ticks = raw.bytes().take_while(|&b| b == b'`').count();
        let inner_start = c.start + ticks;
        let inner_end = c.end.saturating_sub(ticks);
        let has_pad = ticks > 0
            && inner_end >= inner_start + 2
            && source.as_bytes()[inner_start] == b' '
            && source.as_bytes()[inner_end - 1] == b' '
            && source[inner_start..inner_end].bytes().any(|b| b != b' ');
        let pad = usize::from(has_pad);
        let (content_start, content_end) = if ticks > 0 && inner_start + pad <= inner_end - pad {
            (inner_start + pad, inner_end - pad)
        } else {
            (c.start, c.end)
        };
        let unwrapped = &source[content_start..content_end];
        if sel_start.is_none() && trimmed.start <= c.end {
            let clamped = trimmed.start.clamp(content_start, content_end);
            sel_start = Some(merged.len() + (clamped - content_start));
        }
        if sel_end.is_none() && trimmed.end <= c.end {
            let clamped = trimmed.end.clamp(content_start, content_end);
            sel_end = Some(merged.len() + (clamped - content_start));
        }
        merged.push_str(unwrapped);
        pos = c.end;
    }
    if pos < union_end {
        if sel_start.is_none() && trimmed.start >= pos {
            sel_start = Some(merged.len() + (trimmed.start - pos));
        }
        if sel_end.is_none() && trimmed.end >= pos {
            sel_end = Some(merged.len() + (trimmed.end - pos));
        }
        merged.push_str(&source[pos..union_end]);
    }
    let Some((replacement, prefix_len, pad)) = wrap_code_in_context(ctx, &union, &merged) else {
        return Some(noop_edit(orig_range));
    };
    let mapped_start = sel_start.unwrap_or(0);
    let mapped_end = sel_end.unwrap_or(merged.len()).max(mapped_start);
    Some(EditOp {
        range: union,
        replacement,
        selection: Selection {
            anchor: union_start + prefix_len + pad + mapped_start,
            cursor: union_start + prefix_len + pad + mapped_end,
            drag_reveal: None,
        },
        deltas: None,
    })
}

fn wrap_code_span(text: &str) -> (String, usize, usize) {
    let fence_len = max_backtick_run(text) + 1;
    let fence = "`".repeat(fence_len);
    let needs_pad = text.starts_with('`')
        || text.ends_with('`')
        || (text.starts_with(' ') && text.ends_with(' ') && text.bytes().any(|b| b != b' '));
    let pad = usize::from(needs_pad);
    let wrapped = if needs_pad {
        format!("{fence} {text} {fence}")
    } else {
        format!("{fence}{text}{fence}")
    };
    (wrapped, fence_len, pad)
}

pub fn insert_link(
    source: &str,
    selection: Selection,
) -> EditOp {
    let range = selection.range();
    let body_start = frontmatter_end(source);
    if range.is_empty() {
        let start = range.start;
        if in_frontmatter(source, body_start, start) {
            return noop_edit(&range);
        }
        let parsed = ParsedDoc::parse(source, body_start, &(start..start));
        let start_probe = start..start;
        if parsed
            .excluded_blocks
            .any_overlapping(&start_probe, true, |_| true)
            || is_escaped_at(source, start)
            || cursor_in_parsed_delimiter(start, source, &parsed)
            || parsed
                .links
                .any_overlapping(&start_probe, true, |l| l.start < start && start < l.end)
            || parsed.images.any_overlapping(&start_probe, true, |img| {
                img.start < start && start < img.end
            })
            || parsed
                .code
                .any_overlapping(&start_probe, true, |c| c.start < start && start < c.end)
            || parsed
                .atomic_inlines
                .any_overlapping(&start_probe, true, |a| a.start < start && start < a.end)
        {
            return noop_edit(&range);
        }
        let (edit_start, prefix) = link_boundary_prefix(source, start);
        let link_origin = edit_start + prefix.len();
        return EditOp {
            range: edit_start..start,
            replacement: format!("{prefix}[text](url)"),
            selection: Selection {
                anchor: link_origin + 1,
                cursor: link_origin + 5,
                drag_reveal: None,
            },
            deltas: None,
        };
    }
    if range.end <= body_start {
        return noop_edit(&range);
    }
    let clipped = range.start.max(body_start)..range.end;
    let parsed = ParsedDoc::parse(source, body_start, &clipped);
    // Links cannot span multiple Markdown blocks (such as paragraphs separated
    // by a blank line), wrap fenced/indented code blocks, or nest inside or
    // around another link.
    if parsed.blocks.len() != 1 {
        return noop_edit(&range);
    }
    let mut target = parsed.blocks[0].clone();
    // If the selection is the full alt label of an enclosing image (such as
    // `alt` in `![alt]` or `![alt](photo.png)`), expand to wrap the entire
    // image so its reference key and image markup stay intact.
    if let Some(img_outer) = parsed.image_for_label(&target) {
        target = img_outer.clone();
    }
    // If the selection is the full inner content of a code span, expand to
    // wrap the entire code span rather than injecting link syntax inside ticks.
    if let Some((code_outer, _)) = surrounding_code_span(source, &target, &parsed.code) {
        target = code_outer;
    } else if overlaps_code_interior(&target, &parsed.code) {
        return noop_edit(&range);
    }
    if parsed.links.any_overlapping(&target, false, |_| true)
        || parsed.images.any_overlapping(&target, false, |img| {
            !(target.start <= img.start && img.end <= target.end)
        })
        || overlaps_inline_delimiter(&target, source, &parsed)
        || overlaps_atomic_interior(&target, &parsed.atomic_inlines)
        || crosses_inline_span(&target, &parsed.inlines)
    {
        return noop_edit(&range);
    }
    let (edit_start, prefix) = link_boundary_prefix(source, target.start);
    let link_origin = edit_start + prefix.len();
    let selected = &source[target.clone()];
    let is_url = selected.starts_with("http://")
        || selected.starts_with("https://")
        || selected.starts_with("mailto:");
    if is_url {
        let dest = escape_link_destination(selected);
        return EditOp {
            range: edit_start..target.end,
            replacement: format!("{prefix}[]({dest})"),
            selection: Selection::at(link_origin + 1),
            deltas: None,
        };
    }
    let label = escape_link_label(selected, &parsed.images, target.start);
    let url_start = link_origin + 1 + label.len() + 2;
    EditOp {
        range: edit_start..target.end,
        replacement: format!("{prefix}[{label}](url)"),
        selection: Selection {
            anchor: url_start,
            cursor: url_start + 3,
            drag_reveal: None,
        },
        deltas: None,
    }
}

fn link_boundary_prefix(
    source: &str,
    offset: usize,
) -> (usize, &'static str) {
    if offset > 0 && source.as_bytes()[offset - 1] == b'!' && !is_escaped_at(source, offset - 1) {
        return (offset - 1, "\\!");
    }
    if needs_leading_backslash_escape(source, offset) {
        return (offset, "\\");
    }
    (offset, "")
}

fn escape_link_destination(dest: &str) -> String {
    let has_ws_or_ctrl = dest.chars().any(|c| c.is_whitespace() || c.is_control());
    if has_ws_or_ctrl {
        let mut out = String::with_capacity(dest.len() + 4);
        out.push('<');
        for ch in dest.chars() {
            match ch {
                '\r' | '\n' => out.push(' '),
                '\\' | '<' | '>' => {
                    out.push('\\');
                    out.push(ch);
                }
                _ => out.push(ch),
            }
        }
        out.push('>');
        return out;
    }
    let mut out = String::with_capacity(dest.len() + 2);
    for ch in dest.chars() {
        match ch {
            '\\' | '(' | ')' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

fn escape_link_label(
    label: &str,
    parsed_images: &SpanIndex,
    label_offset: usize,
) -> String {
    use pulldown_cmark::Event;
    use pulldown_cmark::LinkType;
    use pulldown_cmark::Options;
    use pulldown_cmark::Parser;
    use pulldown_cmark::Tag;

    // Prefix with a dummy letter so `label` is always parsed in inline context
    // (never as an indented code block, heading, list, or blockquote). Code
    // spans, images, autolinks, and inline HTML take precedence over or belong
    // inside link labels in CommonMark, so preserve their brackets intact.
    let probe = format!("x{label}");
    let opts = Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS;
    let mut protected = vec![false; label.len()];
    let label_span = label_offset..label_offset + label.len();
    for img in parsed_images.overlapping(&label_span, false) {
        if label_span.start <= img.start && img.end <= label_span.end {
            for flag in &mut protected[img.start - label_offset..img.end - label_offset] {
                *flag = true;
            }
        }
    }
    for (event, range) in Parser::new_ext(&probe, opts).into_offset_iter() {
        let is_protected = matches!(
            event,
            Event::Code(_)
                | Event::InlineHtml(_)
                | Event::Start(Tag::Image { .. })
                | Event::Start(Tag::Link {
                    link_type: LinkType::Autolink | LinkType::Email,
                    ..
                })
        );
        if is_protected && range.start >= 1 {
            let start = (range.start - 1).min(label.len());
            let mut end = (range.end - 1).min(label.len());
            if let Event::Start(Tag::Image { link_type, .. }) = event
                && matches!(link_type, LinkType::Collapsed | LinkType::CollapsedUnknown)
                && label[end..].starts_with("[]")
            {
                end += 2;
            }
            for flag in &mut protected[start..end] {
                *flag = true;
            }
        }
    }
    let mut out = String::with_capacity(label.len() + 4);
    for (i, ch) in label.char_indices() {
        if matches!(ch, '[' | ']') && !protected[i] && !is_escaped_at(label, i) {
            out.push('\\');
        }
        out.push(ch);
    }
    let trailing_bs = out.bytes().rev().take_while(|&b| b == b'\\').count();
    if trailing_bs % 2 == 1 {
        out.push('\\');
    }
    out
}

pub fn set_heading(
    source: &str,
    selection: Selection,
    level: usize,
) -> EditOp {
    let level = level.clamp(1, 6);
    let cursor = selection.cursor.min(source.len());
    let line_start = source[..cursor].rfind('\n').map_or(0, |i| i + 1);
    let line_end = source[line_start..]
        .find('\n')
        .map_or(source.len(), |i| line_start + i);
    let line = source[line_start..line_end].trim_end_matches('\r');
    let line_text_end = line_start + line.len();
    let body_start = frontmatter_end(source);
    if line_start < body_start {
        return EditOp {
            range: cursor..cursor,
            replacement: String::new(),
            selection,
            deltas: None,
        };
    }
    if let Some(op) = set_setext_heading(source, selection, level, line_start, line_text_end) {
        return op;
    }
    let Some(content_origin) = heading_content_origin(source, line_start, line_text_end) else {
        return EditOp {
            range: cursor..cursor,
            replacement: String::new(),
            selection,
            deltas: None,
        };
    };
    let content_line = &source[content_origin..line_text_end];
    let (edit_start, prefix_len, replacement) = match existing_heading_prefix(content_line) {
        Some((indent, old_level, len)) if old_level == level => {
            let prefix_start = content_origin + indent;
            let content_start = prefix_start + len;
            let closing_len = atx_closing_len(&content_line[indent + len..]);
            let content_end = line_text_end - closing_len;
            let content = &source[content_start..content_end];
            let has_following_line = line_end < source.len();
            let nl = if source[line_text_end..].starts_with("\r\n") {
                "\r\n"
            } else {
                "\n"
            };
            let sep_line = format!(
                "{nl}{}",
                blank_quote_prefix(&source[line_start..prefix_start])
            );
            let esc_candidate = leading_block_escape_pos(content);
            let before_sum = heading_removal_summary(&source[body_start..]);

            let try_plan = |esc_pos: Option<usize>, add_sep: bool| -> Option<EditOp> {
                if add_sep && !has_following_line {
                    return None;
                }
                let sep = if add_sep { sep_line.as_str() } else { "" };
                let mut replacement = String::with_capacity(
                    content.len() + usize::from(esc_pos.is_some()) + sep.len(),
                );
                if let Some(pos) = esc_pos {
                    replacement.push_str(&content[..pos]);
                    replacement.push('\\');
                    replacement.push_str(&content[pos..]);
                } else {
                    replacement.push_str(content);
                }
                replacement.push_str(sep);
                let edit_range = prefix_start..line_text_end;
                if !heading_removal_valid(
                    source,
                    body_start,
                    &before_sum,
                    &edit_range,
                    &replacement,
                ) {
                    return None;
                }
                let new_anchor = adjust_heading_toggle_off(
                    selection.anchor,
                    prefix_start,
                    content_start,
                    content_end,
                    line_text_end,
                    esc_pos,
                    sep.len(),
                );
                let new_cursor = adjust_heading_toggle_off(
                    selection.cursor,
                    prefix_start,
                    content_start,
                    content_end,
                    line_text_end,
                    esc_pos,
                    sep.len(),
                );
                Some(EditOp {
                    range: edit_range,
                    replacement,
                    selection: Selection {
                        anchor: new_anchor,
                        cursor: new_cursor,
                        drag_reveal: None,
                    },
                    deltas: None,
                })
            };

            if let Some(op) = try_plan(None, false)
                .or_else(|| esc_candidate.and_then(|pos| try_plan(Some(pos), false)))
                .or_else(|| try_plan(None, true))
                .or_else(|| esc_candidate.and_then(|pos| try_plan(Some(pos), true)))
            {
                return op;
            }
            return EditOp {
                range: cursor..cursor,
                replacement: String::new(),
                selection,
                deltas: None,
            };
        }
        Some((indent, _, len)) => (
            content_origin + indent,
            len,
            format!("{} ", "#".repeat(level)),
        ),
        None => {
            let lead_spaces = content_line.bytes().take_while(|&b| b == b' ').count();
            let indent = if lead_spaces <= 3 { lead_spaces } else { 0 };
            let edit_start = content_origin + indent;
            let sep = if indent == 0 && source[line_start..content_origin].ends_with("]:") {
                " "
            } else {
                ""
            };
            let prefix = format!("{sep}{} ", "#".repeat(level));
            let body = &source[edit_start..line_text_end];
            if atx_closing_len(body) > 0 {
                let mut replacement = String::with_capacity(prefix.len() + body.len() + 1);
                replacement.push_str(&prefix);
                replacement.push_str(body);
                if let Some(esc_pos) = escape_trailing_atx_hashes(&mut replacement, prefix.len()) {
                    let prefix_len = prefix.len();
                    let src_hash_pos = edit_start + (esc_pos - prefix_len);
                    let adjust = |offset: usize| {
                        if offset < edit_start {
                            offset
                        } else if offset <= src_hash_pos {
                            offset + prefix_len
                        } else {
                            offset + prefix_len + 1
                        }
                    };
                    return EditOp {
                        range: edit_start..line_text_end,
                        replacement,
                        selection: Selection {
                            anchor: adjust(selection.anchor),
                            cursor: adjust(selection.cursor),
                            drag_reveal: None,
                        },
                        deltas: None,
                    };
                }
            }
            (edit_start, 0, prefix)
        }
    };
    let edit_range = edit_start..edit_start + prefix_len;
    let new_anchor = adjust_offset(selection.anchor, &edit_range, replacement.len());
    let new_cursor = adjust_offset(selection.cursor, &edit_range, replacement.len());
    EditOp {
        range: edit_range,
        replacement,
        selection: Selection {
            anchor: new_anchor,
            cursor: new_cursor,
            drag_reveal: None,
        },
        deltas: None,
    }
}

fn atx_closing_len(rest: &str) -> usize {
    let without_trail_ws = rest.trim_end_matches([' ', '\t']);
    let hashes = without_trail_ws
        .bytes()
        .rev()
        .take_while(|&b| b == b'#')
        .count();
    if hashes == 0 {
        return 0;
    }
    let before_hashes = &without_trail_ws[..without_trail_ws.len() - hashes];
    if before_hashes.is_empty() {
        return rest.len();
    }
    let ws_before = before_hashes
        .bytes()
        .rev()
        .take_while(|&b| b == b' ' || b == b'\t')
        .count();
    if ws_before == 0 {
        return 0;
    }
    rest.len() - (before_hashes.len() - ws_before)
}

fn leading_block_escape_pos(content: &str) -> Option<usize> {
    if content.trim().is_empty() {
        return None;
    }
    let lead = content.len() - content.trim_start_matches([' ', '\t']).len();
    let trimmed = &content[lead..];
    let first = trimmed.as_bytes().first().copied()?;
    if matches!(
        first,
        b'#' | b'-' | b'+' | b'*' | b'>' | b'`' | b'~' | b'_' | b'<' | b'[' | b'=' | b'|'
    ) {
        return Some(lead);
    }
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if (1..=9).contains(&digits)
        && trimmed
            .as_bytes()
            .get(digits)
            .is_some_and(|&b| b == b'.' || b == b')')
    {
        return Some(lead + digits);
    }
    None
}

fn blank_quote_prefix(prefix: &str) -> String {
    let Some(last_gt) = prefix.rfind('>') else {
        return String::new();
    };
    let mut out = String::with_capacity(last_gt + 1);
    for ch in prefix[..=last_gt].chars() {
        if matches!(ch, '>' | ' ' | '\t') {
            out.push(ch);
        } else {
            out.push(' ');
        }
    }
    out
}

#[derive(PartialEq, Eq)]
struct HeadingRemovalSummary {
    headings: usize,
    non_para_blocks: [usize; 10],
    visible: String,
}

fn heading_removal_summary(markdown: &str) -> HeadingRemovalSummary {
    use pulldown_cmark::Event;
    use pulldown_cmark::Options;
    use pulldown_cmark::Parser;
    use pulldown_cmark::Tag;

    let opts = Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TABLES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_GFM;
    let mut headings = 0usize;
    let mut non_para_blocks = [0usize; 10];
    let mut visible = String::with_capacity(markdown.len());
    for event in Parser::new_ext(markdown, opts) {
        match event {
            Event::Start(Tag::Heading { .. }) => headings += 1,
            Event::Start(Tag::List(_)) => non_para_blocks[0] += 1,
            Event::Start(Tag::Item) => non_para_blocks[1] += 1,
            Event::Start(Tag::BlockQuote(_)) => non_para_blocks[2] += 1,
            Event::Start(Tag::CodeBlock(_)) => non_para_blocks[3] += 1,
            Event::Start(Tag::HtmlBlock) => non_para_blocks[4] += 1,
            Event::Start(Tag::Table(_)) => non_para_blocks[5] += 1,
            Event::Start(Tag::FootnoteDefinition(_)) => non_para_blocks[6] += 1,
            Event::Rule => non_para_blocks[7] += 1,
            Event::Start(Tag::Link { .. }) => non_para_blocks[8] += 1,
            Event::Start(Tag::Image { .. }) => non_para_blocks[9] += 1,
            Event::Text(t) | Event::Code(t) | Event::InlineHtml(t) => visible.push_str(&t),
            _ => {}
        }
    }
    HeadingRemovalSummary {
        headings,
        non_para_blocks,
        visible,
    }
}

fn heading_removal_valid(
    source: &str,
    body_start: usize,
    before_sum: &HeadingRemovalSummary,
    edit_range: &Range<usize>,
    replacement: &str,
) -> bool {
    let mut after = String::with_capacity(source.len() - body_start + replacement.len());
    after.push_str(&source[body_start..edit_range.start]);
    after.push_str(replacement);
    after.push_str(&source[edit_range.end..]);

    let after_sum = heading_removal_summary(&after);
    after_sum.headings + 1 == before_sum.headings
        && after_sum.non_para_blocks == before_sum.non_para_blocks
        && after_sum.visible == before_sum.visible
}

fn adjust_heading_toggle_off(
    offset: usize,
    prefix_start: usize,
    content_start: usize,
    content_end: usize,
    line_end: usize,
    escape_rel: Option<usize>,
    trailing_extra: usize,
) -> usize {
    let prefix_len = content_start - prefix_start;
    let extra = usize::from(escape_rel.is_some());
    let removed = prefix_len + (line_end - content_end);
    if offset <= prefix_start {
        offset
    } else if offset < content_start {
        prefix_start
    } else if offset <= content_end {
        let bump = usize::from(escape_rel.is_some_and(|rel| offset > content_start + rel));
        offset - prefix_len + bump
    } else if offset <= line_end {
        prefix_start + (content_end - content_start) + extra
    } else {
        offset - removed + extra + trailing_extra
    }
}

fn set_setext_heading(
    source: &str,
    selection: Selection,
    level: usize,
    line_start: usize,
    line_text_end: usize,
) -> Option<EditOp> {
    use pulldown_cmark::Event;
    use pulldown_cmark::HeadingLevel;
    use pulldown_cmark::Options;
    use pulldown_cmark::Parser;
    use pulldown_cmark::Tag;
    use pulldown_cmark::TagEnd;

    let body_start = frontmatter_end(source);
    if line_start < body_start {
        return None;
    }
    let opts = Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TABLES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_GFM;
    let mut in_code_block = false;
    let mut containers: Vec<ActiveContainer> = Vec::new();
    for (event, raw_range) in Parser::new_ext(&source[body_start..], opts).into_offset_iter() {
        let range = raw_range.start + body_start..raw_range.end + body_start;
        if range.start > line_text_end {
            break;
        }
        match event {
            Event::Start(Tag::CodeBlock(_)) => in_code_block = true,
            Event::End(TagEnd::CodeBlock) => in_code_block = false,
            _ if in_code_block => {}
            Event::Start(Tag::Item) => {
                containers.push(active_item_container(
                    source,
                    body_start,
                    range.start,
                    &containers,
                ));
            }
            Event::Start(Tag::BlockQuote(_)) => {
                containers.push(active_quote_container(source, body_start, range.start));
            }
            Event::Start(Tag::FootnoteDefinition(_)) => {
                containers.push(active_footnote_container(source, body_start, range.start));
            }
            Event::End(TagEnd::Item | TagEnd::BlockQuote(_) | TagEnd::FootnoteDefinition) => {
                containers.pop();
            }
            Event::Start(Tag::Heading { level: h_level, .. }) => {
                let trimmed = source[range.clone()].trim_end_matches(['\r', '\n']);
                let h_end = range.start + trimmed.len();
                if line_start > h_end || line_text_end < range.start {
                    continue;
                }
                let first_nl = source[range.start..h_end]
                    .find('\n')
                    .map_or(h_end, |i| range.start + i);
                let first_line = source[range.start..first_nl].trim_end_matches('\r');
                if existing_heading_prefix(first_line).is_some() {
                    return None;
                }
                // Setext heading: find the underline line (`===` or `---`) and
                // the newline immediately before it.
                let last_nl = source[range.start..h_end].rfind('\n')?;
                let prev_nl_end = range.start + last_nl;
                let prev_nl_start =
                    if prev_nl_end > range.start && source.as_bytes()[prev_nl_end - 1] == b'\r' {
                        prev_nl_end - 1
                    } else {
                        prev_nl_end
                    };
                let old_level = match h_level {
                    HeadingLevel::H1 => 1,
                    HeadingLevel::H2 => 2,
                    HeadingLevel::H3 => 3,
                    HeadingLevel::H4 => 4,
                    HeadingLevel::H5 => 5,
                    HeadingLevel::H6 => 6,
                };
                if old_level == level {
                    let remove = prev_nl_start..h_end;
                    let before_sum = heading_removal_summary(&source[body_start..]);
                    let replacement =
                        if heading_removal_valid(source, body_start, &before_sum, &remove, "") {
                            Some(String::new())
                        } else {
                            let nl = &source[prev_nl_start..=prev_nl_end];
                            let underline_line = &source[prev_nl_end + 1..h_end];
                            let sep = format!("{nl}{}", blank_quote_prefix(underline_line));
                            heading_removal_valid(source, body_start, &before_sum, &remove, &sep)
                                .then_some(sep)
                        };
                    let Some(replacement) = replacement else {
                        let cursor = selection.cursor.min(source.len());
                        return Some(EditOp {
                            range: cursor..cursor,
                            replacement: String::new(),
                            selection,
                            deltas: None,
                        });
                    };
                    let sep_len = replacement.len();
                    let remove_len = remove.len();
                    let adjust = |offset: usize| {
                        if offset <= prev_nl_start {
                            offset
                        } else if offset <= h_end {
                            prev_nl_start
                        } else {
                            offset - remove_len + sep_len
                        }
                    };
                    return Some(EditOp {
                        range: remove,
                        replacement,
                        selection: Selection {
                            anchor: adjust(selection.anchor),
                            cursor: adjust(selection.cursor),
                            drag_reveal: None,
                        },
                        deltas: None,
                    });
                }
                let body = &source[range.start..prev_nl_start];
                // Keep multiline Setext headings in Setext syntax when
                // converting between H1 (`===`) and H2 (`---`) so the full
                // multi-line heading body and line breaks stay intact.
                if body.contains('\n') && level <= 2 {
                    let underline_start = prev_nl_end + 1;
                    let underline = &source[underline_start..h_end];
                    let trimmed_ul = underline.trim_end_matches([' ', '\t']);
                    let old_byte = if old_level == 1 { b'=' } else { b'-' };
                    let new_ch = if level == 1 { '=' } else { '-' };
                    let run_len = trimmed_ul
                        .bytes()
                        .rev()
                        .take_while(|&b| b == old_byte)
                        .count();
                    if run_len > 0 {
                        let run_end = underline_start + trimmed_ul.len();
                        let run_start = run_end - run_len;
                        let repl = std::iter::repeat_n(new_ch, run_len).collect::<String>();
                        return Some(EditOp {
                            range: run_start..run_end,
                            replacement: repl,
                            selection: Selection {
                                anchor: selection.anchor,
                                cursor: selection.cursor,
                                drag_reveal: None,
                            },
                            deltas: None,
                        });
                    }
                }
                let prefix = format!("{} ", "#".repeat(level));
                let mut replacement = String::with_capacity(prefix.len() + body.len() + 2);
                replacement.push_str(&prefix);
                let mut parts: Vec<(Range<usize>, usize)> = Vec::new();
                if body.contains('\n') {
                    let lines: Vec<&str> = body.split('\n').collect();
                    let last_idx = lines.len().saturating_sub(1);
                    let mut seg_start = range.start;
                    for (idx, raw_line) in lines.into_iter().enumerate() {
                        let clean = raw_line.trim_end_matches('\r');
                        let (lead_skip, mut content) = if idx == 0 {
                            (0, clean.trim_end_matches([' ', '\t']))
                        } else {
                            let (stripped, _) =
                                apply_active_containers(clean, seg_start, &containers);
                            let after_prefix = &clean[stripped..];
                            let lead_ws = after_prefix.len()
                                - after_prefix.trim_start_matches([' ', '\t']).len();
                            (
                                stripped + lead_ws,
                                after_prefix[lead_ws..].trim_end_matches([' ', '\t']),
                            )
                        };
                        if idx < last_idx {
                            let trailing_bs =
                                content.bytes().rev().take_while(|&b| b == b'\\').count();
                            if trailing_bs % 2 == 1 {
                                content = &content[..content.len() - 1];
                            }
                        }
                        if !content.is_empty() {
                            if !parts.is_empty() {
                                replacement.push(' ');
                            }
                            let dst_start = replacement.len();
                            replacement.push_str(content);
                            let src_start = seg_start + lead_skip;
                            parts.push((src_start..src_start + content.len(), dst_start));
                        }
                        seg_start += raw_line.len() + 1;
                    }
                } else {
                    let dst_start = replacement.len();
                    replacement.push_str(body);
                    parts.push((range.start..prev_nl_start, dst_start));
                }
                let escaped_at = escape_trailing_atx_hashes(&mut replacement, prefix.len());
                let repl_len = replacement.len();
                let adjust = |offset: usize| {
                    if offset < range.start {
                        return offset;
                    }
                    if offset > h_end {
                        return offset - (h_end - range.start) + repl_len;
                    }
                    if offset > prev_nl_start {
                        return range.start + repl_len;
                    }
                    let mut mapped_rel = prefix.len();
                    for (src, dst) in &parts {
                        if offset < src.start {
                            mapped_rel = *dst;
                            break;
                        }
                        if offset <= src.end {
                            mapped_rel = dst + (offset - src.start);
                            break;
                        }
                        mapped_rel = dst + src.len();
                    }
                    if let Some(esc) = escaped_at
                        && mapped_rel > esc
                    {
                        mapped_rel += 1;
                    }
                    range.start + mapped_rel
                };
                return Some(EditOp {
                    range: range.start..h_end,
                    replacement,
                    selection: Selection {
                        anchor: adjust(selection.anchor),
                        cursor: adjust(selection.cursor),
                        drag_reveal: None,
                    },
                    deltas: None,
                });
            }
            _ => {}
        }
    }
    None
}

fn escape_trailing_atx_hashes(
    replacement: &mut String,
    content_start: usize,
) -> Option<usize> {
    let closing = atx_closing_len(&replacement[content_start..]);
    if closing == 0 {
        return None;
    }
    let tail_start = replacement.len() - closing;
    let ws = replacement[tail_start..]
        .bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .count();
    let hash_pos = tail_start + ws;
    replacement.insert(hash_pos, '\\');
    Some(hash_pos)
}

#[derive(Clone, Copy)]
enum ContainerKind {
    Quote,
    Indent(usize),
}

#[derive(Clone, Copy)]
struct ActiveContainer {
    kind: ContainerKind,
    open_line_start: usize,
    open_end_byte: usize,
    open_end_col: usize,
}

fn active_item_container(
    source: &str,
    body_start: usize,
    range_start: usize,
    containers: &[ActiveContainer],
) -> ActiveContainer {
    let line_start = source[body_start..range_start]
        .rfind('\n')
        .map_or(body_start, |i| body_start + i + 1);
    let line_end = source[range_start..]
        .find('\n')
        .map_or(source.len(), |i| range_start + i);
    let item_line = source[line_start..line_end].trim_end_matches('\r');
    let (_, base_col) = apply_active_containers(item_line, line_start, containers);
    let item_col = advance_columns(0, &source[line_start..range_start]);
    let rest = source[range_start..line_end].trim_end_matches('\r');
    let width = list_item_marker_width_at(item_col, rest).unwrap_or(2);
    let marker_bytes = single_list_marker_len(rest);
    let end_byte = range_start + marker_bytes;
    let end_col = advance_columns(0, &source[line_start..end_byte]);
    ActiveContainer {
        kind: ContainerKind::Indent(item_col.saturating_sub(base_col) + width),
        open_line_start: line_start,
        open_end_byte: end_byte,
        open_end_col: end_col,
    }
}

fn active_quote_container(
    source: &str,
    body_start: usize,
    range_start: usize,
) -> ActiveContainer {
    let line_start = source[body_start..range_start]
        .rfind('\n')
        .map_or(body_start, |i| body_start + i + 1);
    let line_end = source[range_start..]
        .find('\n')
        .map_or(source.len(), |i| range_start + i);
    let start_col = advance_columns(0, &source[line_start..range_start]);
    let rest = source[range_start..line_end].trim_end_matches('\r');
    let (consumed, end_col) = consume_quote_marker(rest, start_col).unwrap_or((0, start_col));
    ActiveContainer {
        kind: ContainerKind::Quote,
        open_line_start: line_start,
        open_end_byte: range_start + consumed,
        open_end_col: end_col,
    }
}

fn active_footnote_container(
    source: &str,
    body_start: usize,
    range_start: usize,
) -> ActiveContainer {
    let line_start = source[body_start..range_start]
        .rfind('\n')
        .map_or(body_start, |i| body_start + i + 1);
    let line_end = source[range_start..]
        .find('\n')
        .map_or(source.len(), |i| range_start + i);
    let rest = source[range_start..line_end].trim_end_matches('\r');
    let consumed = single_footnote_prefix_len(rest).unwrap_or(0);
    let end_byte = range_start + consumed;
    let end_col = advance_columns(0, &source[line_start..end_byte]);
    ActiveContainer {
        kind: ContainerKind::Indent(4),
        open_line_start: line_start,
        open_end_byte: end_byte,
        open_end_col: end_col,
    }
}

fn consume_quote_marker(
    rest: &str,
    start_col: usize,
) -> Option<(usize, usize)> {
    let bytes = rest.as_bytes();
    let mut i = 0;
    let mut col = start_col;
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
        if bytes[i] == b'\t' {
            col = (col / 4 + 1) * 4;
        } else {
            col += 1;
        }
        i += 1;
    }
    if col > start_col + 3 || bytes.get(i) != Some(&b'>') {
        return None;
    }
    i += 1;
    col += 1;
    if bytes.get(i) == Some(&b' ') {
        i += 1;
        col += 1;
    } else if bytes.get(i) == Some(&b'\t') {
        let next_tab = (col / 4 + 1) * 4;
        i += 1;
        col = next_tab;
    }
    Some((i, col))
}

fn apply_active_containers(
    line: &str,
    line_start: usize,
    containers: &[ActiveContainer],
) -> (usize, usize) {
    let bytes = line.as_bytes();
    let mut pos = 0;
    let mut col = 0;
    for &container in containers {
        if container.open_line_start == line_start {
            pos = container
                .open_end_byte
                .saturating_sub(line_start)
                .min(line.len());
            col = container.open_end_col;
            continue;
        }
        match container.kind {
            ContainerKind::Quote => {
                let Some((consumed, next_col)) = consume_quote_marker(&line[pos..], col) else {
                    break;
                };
                pos += consumed;
                col = next_col;
            }
            ContainerKind::Indent(required) => {
                let target_col = col + required;
                while pos < bytes.len() && col < target_col {
                    match bytes[pos] {
                        b' ' => {
                            pos += 1;
                            col += 1;
                        }
                        b'\t' => {
                            let next_col = (col / 4 + 1) * 4;
                            if next_col > target_col {
                                break;
                            }
                            pos += 1;
                            col = next_col;
                        }
                        _ => break,
                    }
                }
                if col < target_col {
                    break;
                }
            }
        }
    }
    (pos, col)
}

fn single_list_marker_len(rest: &str) -> usize {
    let lead_spaces = rest.bytes().take_while(|&b| b == b' ').count();
    if lead_spaces > 3 {
        return 0;
    }
    let after_indent = &rest[lead_spaces..];
    if let Some(&first) = after_indent.as_bytes().first()
        && matches!(first, b'-' | b'+' | b'*')
        && after_indent
            .as_bytes()
            .get(1)
            .is_some_and(|&b| b == b' ' || b == b'\t')
    {
        if task_marker_len(&after_indent[2..]).is_some() {
            return 0;
        }
        return lead_spaces + 2;
    }
    let digits = after_indent.bytes().take_while(u8::is_ascii_digit).count();
    if (1..=9).contains(&digits)
        && after_indent
            .as_bytes()
            .get(digits)
            .is_some_and(|&b| b == b'.' || b == b')')
        && after_indent
            .as_bytes()
            .get(digits + 1)
            .is_some_and(|&b| b == b' ' || b == b'\t')
    {
        if task_marker_len(&after_indent[digits + 2..]).is_some() {
            return 0;
        }
        return lead_spaces + digits + 2;
    }
    0
}

fn single_footnote_prefix_len(rest: &str) -> Option<usize> {
    let lead_spaces = rest.bytes().take_while(|&b| b == b' ').count();
    if lead_spaces > 3 {
        return None;
    }
    let after = &rest[lead_spaces..];
    if !after.starts_with("[^") {
        return None;
    }
    let end = after.find("]:")?;
    let mut len = lead_spaces + end + 2;
    if matches!(rest.as_bytes().get(len), Some(b' ' | b'\t')) {
        len += 1;
    }
    Some(len)
}

fn heading_content_origin(
    source: &str,
    line_start: usize,
    line_text_end: usize,
) -> Option<usize> {
    use pulldown_cmark::CodeBlockKind;
    use pulldown_cmark::Event;
    use pulldown_cmark::LinkType;
    use pulldown_cmark::Options;
    use pulldown_cmark::Parser;
    use pulldown_cmark::Tag;
    use pulldown_cmark::TagEnd;

    let body_start = frontmatter_end(source);
    let line = &source[line_start..line_text_end];
    if line_start < body_start {
        return None;
    }
    let opts = Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TABLES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_GFM;
    let mut in_code_block = false;
    let mut best_container: Option<usize> = None;
    let mut containers: Vec<ActiveContainer> = Vec::new();
    let mut active_containers: Option<Vec<ActiveContainer>> = None;

    for (event, raw_range) in Parser::new_ext(&source[body_start..], opts).into_offset_iter() {
        let range = raw_range.start + body_start..raw_range.end + body_start;
        if range.start > line_text_end {
            break;
        }
        match event {
            Event::Start(Tag::CodeBlock(kind)) => {
                if matches!(kind, CodeBlockKind::Fenced(_)) {
                    let trimmed_end =
                        range.start + source[range.clone()].trim_end_matches(['\r', '\n']).len();
                    if line_start <= trimmed_end && line_text_end >= range.start {
                        return None;
                    }
                }
                in_code_block = true;
            }
            Event::End(TagEnd::CodeBlock) => in_code_block = false,
            _ if in_code_block => {}
            Event::Start(Tag::Heading { .. })
                if range.start >= line_start && range.start <= line_text_end =>
            {
                if existing_heading_prefix(&source[range.start..line_text_end]).is_some() {
                    return Some(range.start);
                }
            }
            Event::Start(Tag::Item) => {
                let container = active_item_container(source, body_start, range.start, &containers);
                if range.start >= line_start && range.start <= line_text_end {
                    let after = container.open_end_byte.min(line_text_end);
                    best_container = Some(best_container.map_or(after, |prev| prev.max(after)));
                }
                containers.push(container);
            }
            Event::Start(Tag::BlockQuote(_)) => {
                let container = active_quote_container(source, body_start, range.start);
                if range.start >= line_start && range.start <= line_text_end {
                    let after = container.open_end_byte.min(line_text_end);
                    best_container = Some(best_container.map_or(after, |prev| prev.max(after)));
                }
                containers.push(container);
            }
            Event::Start(Tag::FootnoteDefinition(_)) => {
                let container = active_footnote_container(source, body_start, range.start);
                if range.start >= line_start && range.start <= line_text_end {
                    let after = container.open_end_byte.min(line_text_end);
                    best_container = Some(best_container.map_or(after, |prev| prev.max(after)));
                }
                containers.push(container);
            }
            Event::End(TagEnd::Item | TagEnd::BlockQuote(_) | TagEnd::FootnoteDefinition) => {
                if range.end > line_start && active_containers.is_none() {
                    active_containers = Some(containers.clone());
                }
                containers.pop();
            }
            Event::Start(
                Tag::Emphasis
                | Tag::Strong
                | Tag::Strikethrough
                | Tag::Link { .. }
                | Tag::Image { .. },
            )
            | Event::Code(_)
            | Event::InlineHtml(_) => {
                let mut end = range.end;
                if let Event::Start(Tag::Link { link_type, .. } | Tag::Image { link_type, .. }) =
                    &event
                    && matches!(link_type, LinkType::Collapsed | LinkType::CollapsedUnknown)
                    && source[end..].starts_with("[]")
                {
                    end += 2;
                }
                let crosses_start = range.start < line_start && end > line_start;
                let crosses_end = range.start < line_text_end && end > line_text_end;
                if crosses_start || crosses_end {
                    return None;
                }
                if range.start >= line_start
                    && range.start <= line_text_end
                    && active_containers.is_none()
                {
                    active_containers = Some(containers.clone());
                }
            }
            _ => {
                if range.start >= line_start
                    && range.start <= line_text_end
                    && active_containers.is_none()
                {
                    active_containers = Some(containers.clone());
                }
            }
        }
    }

    if let Some(after) = best_container {
        return Some(after);
    }
    let active = active_containers.as_deref().unwrap_or(&containers);
    let (consumed, _) = apply_active_containers(line, line_start, active);
    Some(line_start + consumed)
}

fn list_item_marker_width_at(
    marker_start_col: usize,
    rest: &str,
) -> Option<usize> {
    let bytes = rest.as_bytes();
    if let Some(&b'-' | &b'*' | &b'+') = bytes.first()
        && bytes.get(1).is_some_and(|&b| b == b' ' || b == b'\t')
    {
        let (_, width) = list_marker_width(marker_start_col, 1, &rest[1..]);
        return Some(width);
    }
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if (1..=9).contains(&digits)
        && bytes.get(digits).is_some_and(|&b| b == b'.' || b == b')')
        && bytes
            .get(digits + 1)
            .is_some_and(|&b| b == b' ' || b == b'\t')
    {
        let marker_len = digits + 1;
        let (_, width) = list_marker_width(marker_start_col, marker_len, &rest[marker_len..]);
        return Some(width);
    }
    None
}

struct SpanIndex {
    spans: Vec<Range<usize>>,
    max_end: Vec<usize>,
}

impl SpanIndex {
    fn empty() -> Self {
        Self {
            spans: Vec::new(),
            max_end: Vec::new(),
        }
    }

    fn new(mut spans: Vec<Range<usize>>) -> Self {
        spans.sort_by_key(|r| (r.start, r.end));
        let mut max_end = Vec::with_capacity(spans.len());
        let mut best = 0;
        for r in &spans {
            best = best.max(r.end);
            max_end.push(best);
        }
        Self { spans, max_end }
    }

    fn as_slice(&self) -> &[Range<usize>] {
        &self.spans
    }

    fn exact_match(
        &self,
        target: &Range<usize>,
    ) -> Option<&Range<usize>> {
        let mut i = self.spans.partition_point(|s| s.start < target.start);
        while i < self.spans.len() && self.spans[i].start == target.start {
            if self.spans[i].end == target.end {
                return Some(&self.spans[i]);
            }
            i += 1;
        }
        None
    }

    fn innermost_enclosing(
        &self,
        range: &Range<usize>,
        min_len: usize,
    ) -> Option<&Range<usize>> {
        let mut i = self.spans.partition_point(|s| s.start <= range.start);
        while i > 0 {
            i -= 1;
            if self.max_end[i] < range.end {
                break;
            }
            let s = &self.spans[i];
            if s.end >= range.end && s.len() >= min_len {
                return Some(s);
            }
        }
        None
    }

    fn overlapping(
        &self,
        query: &Range<usize>,
        inclusive: bool,
    ) -> Vec<&Range<usize>> {
        let upper = if inclusive {
            self.spans.partition_point(|s| s.start <= query.end)
        } else {
            self.spans.partition_point(|s| s.start < query.end)
        };
        let mut out = Vec::new();
        let mut i = upper;
        while i > 0 {
            i -= 1;
            let reached = if inclusive {
                self.max_end[i] >= query.start
            } else {
                self.max_end[i] > query.start
            };
            if !reached {
                break;
            }
            let s = &self.spans[i];
            let hits = if inclusive {
                s.end >= query.start
            } else {
                s.end > query.start
            };
            if hits {
                out.push(s);
            }
        }
        out.reverse();
        out
    }

    fn any_overlapping(
        &self,
        query: &Range<usize>,
        inclusive: bool,
        mut pred: impl FnMut(&Range<usize>) -> bool,
    ) -> bool {
        let upper = if inclusive {
            self.spans.partition_point(|s| s.start <= query.end)
        } else {
            self.spans.partition_point(|s| s.start < query.end)
        };
        let mut i = upper;
        while i > 0 {
            i -= 1;
            let reached = if inclusive {
                self.max_end[i] >= query.start
            } else {
                self.max_end[i] > query.start
            };
            if !reached {
                break;
            }
            let s = &self.spans[i];
            let hits = if inclusive {
                s.end >= query.start
            } else {
                s.end > query.start
            };
            if hits && pred(s) {
                return true;
            }
        }
        false
    }
}

struct RefLinkIndex {
    links: Vec<RefLink>,
    max_end: Vec<usize>,
}

impl RefLinkIndex {
    fn new(mut links: Vec<RefLink>) -> Self {
        links.sort_by_key(|rl| (rl.full.start, rl.full.end));
        let mut max_end = Vec::with_capacity(links.len());
        let mut best = 0;
        for rl in &links {
            best = best.max(rl.full.end);
            max_end.push(best);
        }
        Self { links, max_end }
    }

    fn overlapping(
        &self,
        query: &Range<usize>,
    ) -> Vec<&RefLink> {
        let upper = self.links.partition_point(|rl| rl.full.start < query.end);
        let mut out = Vec::new();
        let mut i = upper;
        while i > 0 {
            i -= 1;
            if self.max_end[i] <= query.start {
                break;
            }
            let rl = &self.links[i];
            if rl.full.end > query.start {
                out.push(rl);
            }
        }
        out.reverse();
        out
    }

    fn find_enclosing_shortcut_label(
        &self,
        range: &Range<usize>,
    ) -> Option<&RefLink> {
        let mut i = self
            .links
            .partition_point(|rl| rl.full.start <= range.start);
        while i > 0 {
            i -= 1;
            if self.max_end[i] < range.end {
                break;
            }
            let rl = &self.links[i];
            if !rl.explicit_key && rl.label.start <= range.start && range.end <= rl.label.end {
                return Some(rl);
            }
        }
        None
    }
}

struct RefLink {
    full: Range<usize>,
    label: Range<usize>,
    key: Range<usize>,
    close_bracket: usize,
    explicit_key: bool,
}

struct ParsedDoc {
    blocks: Vec<Range<usize>>,
    block_contexts: Vec<(Range<usize>, bool)>,
    excluded_blocks: SpanIndex,
    emphasis: SpanIndex,
    strong: SpanIndex,
    strikethrough: SpanIndex,
    code: SpanIndex,
    links: SpanIndex,
    images: SpanIndex,
    image_labels: Vec<(Range<usize>, Range<usize>)>,
    inlines: SpanIndex,
    atomic_inlines: SpanIndex,
    ref_links: RefLinkIndex,
    empty_spans: SpanIndex,
}

fn in_frontmatter(
    source: &str,
    body_start: usize,
    offset: usize,
) -> bool {
    body_start > 0
        && (offset < body_start || (offset == body_start && !source[..body_start].ends_with('\n')))
}

fn leading_ws_start(
    source: &str,
    min_start: usize,
    offset: usize,
) -> usize {
    let bytes = source.as_bytes();
    let mut start = offset.min(bytes.len());
    while start > min_start && matches!(bytes[start - 1], b' ' | b'\t') {
        start -= 1;
    }
    start
}

impl ParsedDoc {
    fn parse(
        source: &str,
        body_start: usize,
        selection: &Range<usize>,
    ) -> Self {
        use pulldown_cmark::Event;
        use pulldown_cmark::LinkType;
        use pulldown_cmark::Options;
        use pulldown_cmark::Parser;
        use pulldown_cmark::Tag;
        use pulldown_cmark::TagEnd;

        let opts = Options::ENABLE_STRIKETHROUGH
            | Options::ENABLE_TABLES
            | Options::ENABLE_TASKLISTS
            | Options::ENABLE_FOOTNOTES
            | Options::ENABLE_GFM;
        let mut blocks: Vec<Range<usize>> = Vec::new();
        let mut block_contexts: Vec<(Range<usize>, bool)> = Vec::new();
        let mut excluded_blocks: Vec<Range<usize>> = Vec::new();
        let mut emphasis: Vec<Range<usize>> = Vec::new();
        let mut strong: Vec<Range<usize>> = Vec::new();
        let mut strikethrough: Vec<Range<usize>> = Vec::new();
        let mut code: Vec<Range<usize>> = Vec::new();
        let mut links: Vec<Range<usize>> = Vec::new();
        let mut images: Vec<Range<usize>> = Vec::new();
        let mut image_labels: Vec<(Range<usize>, Range<usize>)> = Vec::new();
        let mut inlines: Vec<Range<usize>> = Vec::new();
        let mut atomic_inlines: Vec<Range<usize>> = Vec::new();
        let mut ref_links: Vec<RefLink> = Vec::new();
        let mut link_stack: Vec<(Range<usize>, usize, LinkType, usize)> = Vec::new();
        let mut current: Option<Range<usize>> = None;
        let mut in_code_block = false;
        let mut in_table_cell = false;

        let flush = |current: &mut Option<Range<usize>>,
                     blocks: &mut Vec<Range<usize>>,
                     block_contexts: &mut Vec<(Range<usize>, bool)>,
                     in_table_cell: bool| {
            if let Some(span) = current.take() {
                let mut start = span.start.max(selection.start);
                if is_escaped_at(source, start) && start > span.start {
                    start -= 1;
                }
                let end = span.end.min(selection.end);
                if start < end {
                    let trimmed = trim_range(source, &(start..end));
                    if !trimmed.is_empty() {
                        blocks.push(trimmed);
                        block_contexts.push((span, in_table_cell));
                    }
                }
            }
        };

        for (event, raw_range) in Parser::new_ext(&source[body_start..], opts).into_offset_iter() {
            let range = raw_range.start + body_start..raw_range.end + body_start;
            if let Some(active) = link_stack.last_mut()
                && !matches!(
                    event,
                    Event::Start(Tag::Link { .. } | Tag::Image { .. })
                        | Event::End(TagEnd::Link | TagEnd::Image)
                )
            {
                active.3 = active.3.max(range.end);
            }
            match event {
                Event::Start(Tag::CodeBlock(_)) => {
                    flush(
                        &mut current,
                        &mut blocks,
                        &mut block_contexts,
                        in_table_cell,
                    );
                    let start = leading_ws_start(source, body_start, range.start);
                    let trimmed_end =
                        range.start + source[range.clone()].trim_end_matches(['\r', '\n']).len();
                    excluded_blocks.push(start..trimmed_end);
                    in_code_block = true;
                }
                Event::End(TagEnd::CodeBlock) => {
                    in_code_block = false;
                }
                _ if in_code_block => {}
                Event::Start(Tag::HtmlBlock) => {
                    flush(
                        &mut current,
                        &mut blocks,
                        &mut block_contexts,
                        in_table_cell,
                    );
                    let start = leading_ws_start(source, body_start, range.start);
                    let trimmed_end =
                        range.start + source[range.clone()].trim_end_matches(['\r', '\n']).len();
                    excluded_blocks.push(start..trimmed_end);
                }
                Event::Start(Tag::TableCell) => {
                    flush(
                        &mut current,
                        &mut blocks,
                        &mut block_contexts,
                        in_table_cell,
                    );
                    in_table_cell = true;
                }
                Event::End(TagEnd::TableCell) => {
                    flush(
                        &mut current,
                        &mut blocks,
                        &mut block_contexts,
                        in_table_cell,
                    );
                    in_table_cell = false;
                }
                Event::Start(
                    Tag::Paragraph
                    | Tag::Heading { .. }
                    | Tag::Item
                    | Tag::BlockQuote(_)
                    | Tag::List(_)
                    | Tag::Table(_)
                    | Tag::TableHead
                    | Tag::TableRow
                    | Tag::FootnoteDefinition(_),
                )
                | Event::End(
                    TagEnd::Paragraph
                    | TagEnd::Heading(_)
                    | TagEnd::Item
                    | TagEnd::BlockQuote(_)
                    | TagEnd::List(_)
                    | TagEnd::Table
                    | TagEnd::TableHead
                    | TagEnd::TableRow
                    | TagEnd::FootnoteDefinition
                    | TagEnd::HtmlBlock,
                )
                | Event::Rule => {
                    flush(
                        &mut current,
                        &mut blocks,
                        &mut block_contexts,
                        in_table_cell,
                    );
                }
                Event::TaskListMarker(_) => {
                    flush(
                        &mut current,
                        &mut blocks,
                        &mut block_contexts,
                        in_table_cell,
                    );
                    if range.start < range.end {
                        excluded_blocks.push(range.clone());
                        atomic_inlines.push(range.clone());
                    }
                }
                Event::Start(Tag::Emphasis) => {
                    if range.start < range.end {
                        emphasis.push(range.clone());
                        inlines.push(range.clone());
                        let start = expand_leading_escape(source, range.start);
                        extend_span(&mut current, start..range.end);
                    }
                }
                Event::Start(Tag::Strong) => {
                    if range.start < range.end {
                        strong.push(range.clone());
                        inlines.push(range.clone());
                        let start = expand_leading_escape(source, range.start);
                        extend_span(&mut current, start..range.end);
                    }
                }
                Event::Code(_) => {
                    if range.start < range.end {
                        code.push(range.clone());
                        inlines.push(range.clone());
                        let start = expand_leading_escape(source, range.start);
                        extend_span(&mut current, start..range.end);
                    }
                }
                Event::Start(
                    ref tag @ (Tag::Link { link_type, .. } | Tag::Image { link_type, .. }),
                ) if range.start < range.end => {
                    let is_image = matches!(tag, Tag::Image { .. });
                    let mut end = range.end;
                    if matches!(link_type, LinkType::Collapsed | LinkType::CollapsedUnknown)
                        && source[end..].starts_with("[]")
                    {
                        end += 2;
                    }
                    if is_image {
                        images.push(range.start..end);
                    } else {
                        links.push(range.start..end);
                    }
                    if let Some(parent) = link_stack.last_mut() {
                        parent.3 = parent.3.max(end);
                    }
                    let label_start = range.start + if is_image { 2 } else { 1 };
                    link_stack.push((range.start..end, label_start, link_type, label_start));
                    match link_type {
                        LinkType::Shortcut
                            if end > label_start + 1
                                && source.as_bytes().get(end - 1) == Some(&b']') =>
                        {
                            if is_image {
                                image_labels.push((label_start..end - 1, range.start..end));
                            }
                            ref_links.push(RefLink {
                                full: range.start..end,
                                label: label_start..end - 1,
                                key: label_start..end - 1,
                                close_bracket: end - 1,
                                explicit_key: false,
                            });
                        }
                        LinkType::Collapsed
                            if end > label_start + 3 && source.get(end - 3..end) == Some("][]") =>
                        {
                            if is_image {
                                image_labels.push((label_start..end - 3, range.start..end));
                            }
                            atomic_inlines.push(end - 3..end);
                            ref_links.push(RefLink {
                                full: range.start..end,
                                label: label_start..end - 3,
                                key: label_start..end - 3,
                                close_bracket: end - 3,
                                explicit_key: false,
                            });
                        }
                        LinkType::Autolink | LinkType::Email => {
                            atomic_inlines.push(range.start..end);
                        }
                        _ => {}
                    }
                    inlines.push(range.start..end);
                    let start = expand_leading_escape(source, range.start);
                    extend_span(&mut current, start..end);
                }
                Event::End(end_tag @ (TagEnd::Link | TagEnd::Image)) => {
                    let is_image = matches!(end_tag, TagEnd::Image);
                    if let Some((full, label_start, link_type, child_end)) = link_stack.pop()
                        && matches!(
                            link_type,
                            LinkType::Inline | LinkType::Reference | LinkType::ReferenceUnknown
                        )
                    {
                        let bytes = source.as_bytes();
                        let mut i = child_end.clamp(label_start, full.end);
                        let mut close = None;
                        while i < full.end {
                            match bytes[i] {
                                b'\\' => i += 2,
                                b']' => {
                                    close = Some(i);
                                    break;
                                }
                                _ => i += 1,
                            }
                        }
                        if let Some(close) = close
                            && close < full.end
                        {
                            if is_image && close > label_start {
                                image_labels.push((label_start..close, full.clone()));
                            }
                            // Protect the link/image destination or reference
                            // key tail (`](url)` / `][id]`) from inline edits.
                            atomic_inlines.push(close..full.end);
                            if link_type == LinkType::Reference
                                && full.end > close + 3
                                && bytes.get(close + 1) == Some(&b'[')
                                && bytes.get(full.end - 1) == Some(&b']')
                            {
                                ref_links.push(RefLink {
                                    full: full.clone(),
                                    label: label_start..close,
                                    key: close + 2..full.end - 1,
                                    close_bracket: close,
                                    explicit_key: true,
                                });
                            }
                        }
                    }
                }
                Event::Start(Tag::Strikethrough) if range.start < range.end => {
                    strikethrough.push(range.clone());
                    inlines.push(range.clone());
                    let start = expand_leading_escape(source, range.start);
                    extend_span(&mut current, start..range.end);
                }
                Event::InlineHtml(_) | Event::FootnoteReference(_) if range.start < range.end => {
                    atomic_inlines.push(range.clone());
                    inlines.push(range.clone());
                    let start = expand_leading_escape(source, range.start);
                    extend_span(&mut current, start..range.end);
                }
                Event::Text(_) | Event::SoftBreak | Event::HardBreak if range.start < range.end => {
                    // Include a leading backslash escape prefix so escaped text
                    // like `\# title` or `\**` stays intact inside the span.
                    let start = expand_leading_escape(source, range.start);
                    extend_span(&mut current, start..range.end);
                }
                _ => {}
            }
        }
        flush(
            &mut current,
            &mut blocks,
            &mut block_contexts,
            in_table_cell,
        );
        Self {
            blocks,
            block_contexts,
            excluded_blocks: SpanIndex::new(excluded_blocks),
            emphasis: SpanIndex::new(emphasis),
            strong: SpanIndex::new(strong),
            strikethrough: SpanIndex::new(strikethrough),
            code: SpanIndex::new(code),
            links: SpanIndex::new(links),
            images: SpanIndex::new(images),
            image_labels,
            inlines: SpanIndex::new(inlines),
            atomic_inlines: SpanIndex::new(atomic_inlines),
            ref_links: RefLinkIndex::new(ref_links),
            empty_spans: SpanIndex::empty(),
        }
    }

    fn image_for_label(
        &self,
        target: &Range<usize>,
    ) -> Option<&Range<usize>> {
        self.image_labels
            .iter()
            .find(|(label, _)| label == target)
            .map(|(_, full)| full)
    }

    fn spans_for(
        &self,
        marker: &str,
    ) -> &SpanIndex {
        match marker {
            "*" => &self.emphasis,
            "**" => &self.strong,
            _ => &self.empty_spans,
        }
    }
}

fn extend_span(
    current: &mut Option<Range<usize>>,
    range: Range<usize>,
) {
    match current {
        Some(span) => {
            span.start = span.start.min(range.start);
            span.end = span.end.max(range.end);
        }
        None => *current = Some(range),
    }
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

fn toggle_code_blocks(
    source: &str,
    body_start: usize,
    parsed: &ParsedDoc,
) -> EditOp {
    let blocks = &parsed.blocks;
    let all_code = blocks.iter().all(|b| {
        is_parsed_code_span(b, &parsed.code)
            || surrounding_code_span(source, b, &parsed.code).is_some()
            || parsed.code.innermost_enclosing(b, 2).is_some()
    });

    let mut edits: Vec<(Range<usize>, String)> = Vec::with_capacity(blocks.len());
    for (b, (block_ctx, in_table)) in blocks.iter().zip(&parsed.block_contexts) {
        let ctx = BlockSlice {
            source,
            body_start,
            span: block_ctx,
            in_table: *in_table,
            ref_links: &parsed.ref_links,
        };
        if all_code {
            let op = toggle_code_single(ctx, b, b, parsed);
            edits.push((op.range, op.replacement));
        } else if is_parsed_code_span(b, &parsed.code)
            || parsed.code.innermost_enclosing(b, 2).is_some()
        {
            // Already formatted inside an existing code span.
            edits.push((b.clone(), source[b.clone()].to_owned()));
        } else if let Some(op) = split_or_merge_code_span(ctx, b, b, parsed) {
            let op = preserve_ref_link(source, op, &parsed.ref_links);
            edits.push((op.range, op.replacement));
        } else if overlaps_atomic_interior(b, &parsed.atomic_inlines)
            || crosses_inline_span(b, &parsed.inlines)
        {
            edits.push((b.clone(), source[b.clone()].to_owned()));
        } else if let Some((wrapped, _, _)) = wrap_code_in_context(ctx, b, &source[b.clone()]) {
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
    let mut out = String::with_capacity(span.len() + blocks.len() * 4);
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

fn trim_range(
    source: &str,
    range: &Range<usize>,
) -> Range<usize> {
    let slice = &source[range.clone()];
    let lead = slice.len() - slice.trim_start().len();
    let trimmed = slice[lead..].trim_end();
    range.start + lead..range.start + lead + trimmed.len()
}

fn max_backtick_run(text: &str) -> usize {
    let mut best = 0;
    let mut current = 0;
    for b in text.bytes() {
        if b == b'`' {
            current += 1;
            best = best.max(current);
        } else {
            current = 0;
        }
    }
    best
}

fn contains_exact_backtick_run(
    text: &str,
    target: usize,
) -> bool {
    let mut current = 0;
    for b in text.bytes() {
        if b == b'`' {
            current += 1;
        } else {
            if current == target {
                return true;
            }
            current = 0;
        }
    }
    current == target
}

fn unwrap_code_span(selected: &str) -> Option<&str> {
    let left = selected.bytes().take_while(|&b| b == b'`').count();
    let right = selected.bytes().rev().take_while(|&b| b == b'`').count();
    if left == 0 || left != right || selected.len() < 2 * left {
        return None;
    }
    if left == selected.len() {
        return (left == 2).then_some("");
    }
    let inner = &selected[left..selected.len() - right];
    if contains_exact_backtick_run(inner, left) {
        return None;
    }
    if inner.len() >= 2
        && inner.starts_with(' ')
        && inner.ends_with(' ')
        && inner.bytes().any(|b| b != b' ')
    {
        Some(&inner[1..inner.len() - 1])
    } else {
        Some(inner)
    }
}

fn surrounding_code_span(
    source: &str,
    range: &Range<usize>,
    code_spans: &SpanIndex,
) -> Option<(Range<usize>, usize)> {
    let spans = code_spans.as_slice();
    let start_idx = spans.partition_point(|r| r.end <= range.start);
    for code_range in &spans[start_idx..] {
        if code_range.start >= range.start {
            break;
        }
        if code_range.end <= range.end {
            continue;
        }
        let raw = &source[code_range.clone()];
        let ticks = raw.bytes().take_while(|&b| b == b'`').count();
        if ticks == 0 || raw.len() < 2 * ticks {
            continue;
        }
        let inner_start = code_range.start + ticks;
        let inner_end = code_range.end - ticks;
        let has_pad = inner_end >= inner_start + 2
            && source.as_bytes()[inner_start] == b' '
            && source.as_bytes()[inner_end - 1] == b' '
            && source[inner_start..inner_end].bytes().any(|b| b != b' ');
        let pad = usize::from(has_pad);
        if range.start == inner_start + pad && range.end == inner_end - pad {
            return Some((code_range.clone(), range.len()));
        }
    }
    None
}

fn is_escaped_at(
    source: &str,
    offset: usize,
) -> bool {
    let bytes = source.as_bytes();
    if offset == 0 || offset >= bytes.len() || !bytes[offset].is_ascii_punctuation() {
        return false;
    }
    let backslashes = bytes[..offset]
        .iter()
        .rev()
        .take_while(|&&b| b == b'\\')
        .count();
    backslashes % 2 == 1
}

fn expand_leading_escape(
    source: &str,
    start: usize,
) -> usize {
    if is_escaped_at(source, start) {
        start - 1
    } else {
        start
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

fn cursor_in_parsed_delimiter(
    cursor: usize,
    source: &str,
    parsed: &ParsedDoc,
) -> bool {
    let probe = cursor..cursor;
    let strictly_inside = |start: usize, end: usize| start < cursor && cursor < end;
    if parsed.strong.any_overlapping(&probe, true, |s| {
        s.len() >= 4 && (strictly_inside(s.start, s.start + 2) || strictly_inside(s.end - 2, s.end))
    }) {
        return true;
    }
    if parsed.strikethrough.any_overlapping(&probe, true, |s| {
        let d = source[s.clone()]
            .bytes()
            .take_while(|&b| b == b'~')
            .count()
            .min(2);
        d >= 2
            && s.len() >= 2 * d
            && (strictly_inside(s.start, s.start + d) || strictly_inside(s.end - d, s.end))
    }) {
        return true;
    }
    parsed.code.any_overlapping(&probe, true, |c| {
        let ticks = source[c.clone()].bytes().take_while(|&b| b == b'`').count();
        ticks >= 2
            && c.len() >= 2 * ticks
            && (strictly_inside(c.start, c.start + ticks) || strictly_inside(c.end - ticks, c.end))
    })
}

fn overlaps_inline_delimiter(
    target: &Range<usize>,
    source: &str,
    parsed: &ParsedDoc,
) -> bool {
    let check = |spans: &SpanIndex, delim_len: usize| {
        spans.any_overlapping(target, false, |s| {
            if target.start <= s.start && s.end <= target.end {
                return false;
            }
            s.len() < 2 * delim_len
                || target.start < s.start + delim_len
                || target.end > s.end - delim_len
        })
    };
    if check(&parsed.emphasis, 1) || check(&parsed.strong, 2) {
        return true;
    }
    parsed.strikethrough.any_overlapping(target, false, |s| {
        if target.start <= s.start && s.end <= target.end {
            return false;
        }
        let d = source[s.clone()]
            .bytes()
            .take_while(|&b| b == b'~')
            .count()
            .min(2);
        s.len() < 2 * d || target.start < s.start + d || target.end > s.end - d
    })
}

fn range_overlaps_parsed_delimiter(
    outer: &Range<usize>,
    parsed: &ParsedDoc,
) -> bool {
    let overlaps = |a: usize, b: usize| a < outer.end && outer.start < b;
    if parsed.emphasis.any_overlapping(outer, false, |s| {
        s.len() >= 2 && (overlaps(s.start, s.start + 1) || overlaps(s.end - 1, s.end))
    }) {
        return true;
    }
    if parsed.strong.any_overlapping(outer, false, |s| {
        s.len() >= 4 && (overlaps(s.start, s.start + 2) || overlaps(s.end - 2, s.end))
    }) {
        return true;
    }
    parsed.code.any_overlapping(outer, false, |_| true)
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

fn existing_heading_prefix(line: &str) -> Option<(usize, usize, usize)> {
    let indent = line.bytes().take_while(|&b| b == b' ').count();
    if indent > 3 {
        return None;
    }
    let rest = &line[indent..];
    let hashes = rest.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let after = &rest[hashes..];
    if after.is_empty() {
        return Some((indent, hashes, hashes));
    }
    let ws = after
        .bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .count();
    if ws == 0 {
        return None;
    }
    Some((indent, hashes, hashes + ws))
}

fn adjust_offset(
    offset: usize,
    edit: &Range<usize>,
    inserted: usize,
) -> usize {
    if offset < edit.start {
        offset
    } else if offset >= edit.end {
        offset - edit.len() + inserted
    } else {
        edit.start + inserted
    }
}

pub fn smart_enter(
    text: &Rope,
    selection: Selection,
    newline: &str,
    preview: &Preview,
) -> Option<EditOp> {
    if !selection.range().is_empty() {
        return None;
    }
    let cursor = selection.cursor.min(text.byte_len());
    let context = preview.block_context_at(cursor);
    if context == BlockContext::Suppressed {
        return None;
    }
    let line_idx = text.line_of_byte(cursor);
    let line_start = text.byte_of_line(line_idx);
    let raw_line = if line_idx < text.line_len() {
        text.line(line_idx).to_string()
    } else {
        String::new()
    };
    let line = raw_line.trim_end_matches('\r');
    let line_content_end = line_start + line.len();
    let has_list_item = preview.has_list_item_in(line_start..line_content_end);
    let quote_cols = preview.quote_cols_in(line_start..line_content_end);
    let prefix = parse_line_prefix(line, &quote_cols)?;
    if prefix.is_list && !has_list_item {
        // CommonMark does not parse lines such as `2. ` or empty `- ` directly
        // after a paragraph as list items. Fall back to plain blockquote
        // continuation if inside a quote, otherwise let normal Enter run.
        if prefix.quote_len == 0 {
            return None;
        }
        let quote_end = line_start + prefix.quote_len;
        if cursor < quote_end {
            return None;
        }
        let mut quote = line[..prefix.quote_len].to_owned();
        if !quote.ends_with([' ', '\t']) {
            quote.push(' ');
        }
        let inserted = format!("{newline}{quote}");
        let next_cursor = cursor + inserted.len();
        return Some(EditOp {
            range: cursor..cursor,
            replacement: inserted,
            selection: Selection::at(next_cursor),
            deltas: None,
        });
    }
    let prefix_end = line_start + prefix.len;
    if cursor < prefix_end {
        return None;
    }
    if line[prefix.len..].trim().is_empty() {
        return Some(EditOp {
            range: line_start..line_content_end,
            replacement: prefix.empty_keep.clone(),
            selection: Selection::at(line_start + prefix.empty_keep.len()),
            deltas: None,
        });
    }
    // On an actual parsed fenced-code opener inside a list (e.g. "- ~~~",
    // "> - ~~~"), continue only an enclosing top-level blockquote prefix
    // instead of repeating a list marker into the code block.
    if context == BlockContext::FencedCodeOpening && prefix.innermost_is_list {
        if prefix.quote_len == 0 {
            return None;
        }
        let mut quote = line[..prefix.quote_len].to_owned();
        if !quote.ends_with([' ', '\t']) {
            quote.push(' ');
        }
        let inserted = format!("{newline}{quote}");
        let next_cursor = cursor + inserted.len();
        return Some(EditOp {
            range: cursor..cursor,
            replacement: inserted,
            selection: Selection::at(next_cursor),
            deltas: None,
        });
    }
    let inserted = format!("{newline}{}", prefix.continuation);
    let next_cursor = cursor + inserted.len();
    Some(EditOp {
        range: cursor..cursor,
        replacement: inserted,
        selection: Selection::at(next_cursor),
        deltas: None,
    })
}

pub fn indent_list(
    text: &Rope,
    selection: Selection,
    outdent: bool,
    preview: &Preview,
) -> Option<EditOp> {
    let range = selection.range();
    let len = text.byte_len();
    let start = range.start.min(len);
    let end = range.end.min(len);
    if preview.block_context_at(start) == BlockContext::Suppressed {
        return None;
    }
    let first_line_idx = text.line_of_byte(start);
    let first_line_start = text.byte_of_line(first_line_idx);
    let effective_end = if end > start && text.byte(end - 1) == b'\n' {
        end - 1
    } else {
        end
    };
    let last_line_idx = text.line_of_byte(effective_end);
    let last_line_end = if last_line_idx < text.line_len() {
        text.byte_of_line(last_line_idx) + text.line(last_line_idx).byte_len()
    } else {
        len
    };
    let has_parsed_list_item = preview.has_list_item_in(first_line_start..last_line_end);

    let block = text.byte_slice(first_line_start..last_line_end).to_string();
    let first_line = block
        .split('\n')
        .next()
        .unwrap_or("")
        .trim_end_matches('\r');
    let mut has_list_line = false;
    let mut scan_offset = first_line_start;
    for raw_line in block.split('\n') {
        let line = raw_line.trim_end_matches('\r');
        let quote_cols = preview.quote_cols_in(scan_offset..scan_offset + line.len());
        if parse_line_prefix(line, &quote_cols).is_some_and(|p| p.is_list) {
            has_list_line = true;
            break;
        }
        scan_offset += raw_line.len() + 1;
    }
    if !outdent && (!has_list_line || !has_parsed_list_item) {
        return None;
    }

    let step = list_indent_step(text, first_line_idx, first_line, outdent, preview);
    let spaces = " ".repeat(step);

    let mut out = String::with_capacity(block.len() + step * 2);
    let mut deltas = Vec::new();
    let mut new_anchor = selection.anchor;
    let mut new_cursor = selection.cursor;
    let mut changed = false;
    let mut line_offset = first_line_start;
    let mut delta: isize = 0;

    for (idx, raw_line) in block.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let line = raw_line.trim_end_matches('\r');
        let quote_cols = preview.quote_cols_in(line_offset..line_offset + line.len());
        let quote_len = quote_prefix_len(line, &quote_cols);
        let insert_pos = line_offset + quote_len;
        if !outdent {
            out.push_str(&raw_line[..quote_len]);
            out.push_str(&spaces);
            out.push_str(&raw_line[quote_len..]);
            changed = true;
            deltas.push(EditDelta {
                start: insert_pos,
                removed_len: 0,
                inserted_len: step,
            });
            if selection.anchor >= insert_pos {
                new_anchor = new_anchor.saturating_add(step);
            }
            if selection.cursor >= insert_pos {
                new_cursor = new_cursor.saturating_add(step);
            }
            delta += step as isize;
        } else {
            let after_quote = &raw_line[quote_len..];
            let base_col = advance_columns(0, &raw_line[..quote_len]);
            let (remove, pad_spaces) = outdent_leading_ws(after_quote, base_col, step);
            out.push_str(&raw_line[..quote_len]);
            for _ in 0..pad_spaces {
                out.push(' ');
            }
            out.push_str(&after_quote[remove..]);
            if remove > 0 {
                changed = true;
                deltas.push(EditDelta {
                    start: insert_pos,
                    removed_len: remove,
                    inserted_len: pad_spaces,
                });
                let remove_range = insert_pos..insert_pos + remove;
                new_anchor = shift_after_replace(
                    selection.anchor,
                    new_anchor,
                    &remove_range,
                    pad_spaces,
                    delta,
                );
                new_cursor = shift_after_replace(
                    selection.cursor,
                    new_cursor,
                    &remove_range,
                    pad_spaces,
                    delta,
                );
                delta += pad_spaces as isize - remove as isize;
            }
        }
        line_offset += raw_line.len() + 1;
    }

    if !changed {
        return None;
    }
    Some(EditOp {
        range: first_line_start..last_line_end,
        replacement: out,
        selection: Selection {
            anchor: new_anchor,
            cursor: new_cursor,
            drag_reveal: None,
        },
        deltas: Some(deltas),
    })
}

fn list_indent_step(
    text: &Rope,
    first_line_idx: usize,
    first_line: &str,
    outdent: bool,
    preview: &Preview,
) -> usize {
    let first_start = text.byte_of_line(first_line_idx);
    let first_quote_cols = preview.quote_cols_in(first_start..first_start + first_line.len());
    let quote_len = quote_prefix_len(first_line, &first_quote_cols);
    let quote = &first_line[..quote_len];
    let cur_indent = leading_indent_cols(first_line, quote_len);

    // Look upward line-by-line for the enclosing list item at the same quote
    // nesting so ordered items and padded markers nest cleanly without
    // materializing the whole document.
    let mut min_nonlist_indent = usize::MAX;
    for line_idx in (0..first_line_idx).rev() {
        let raw = text.line(line_idx).to_string();
        let prev = raw.trim_end_matches('\r');
        if prev.trim().is_empty() {
            continue;
        }
        let prev_start = text.byte_of_line(line_idx);
        let prev_quote_cols = preview.quote_cols_in(prev_start..prev_start + prev.len());
        let prev_quote_len = quote_prefix_len(prev, &prev_quote_cols);
        if &prev[..prev_quote_len] != quote {
            break;
        }
        let prev_indent = leading_indent_cols(prev, prev_quote_len);
        let Some(prefix) = parse_line_prefix(prev, &prev_quote_cols) else {
            // Skip indented continuation lines that could belong to an
            // enclosing list item; record their minimum indent so unrelated
            // less-indented paragraphs stop the scan.
            if prev_indent > 0 {
                min_nonlist_indent = min_nonlist_indent.min(prev_indent);
                continue;
            }
            break;
        };
        if !prefix.is_list {
            if prev_indent > 0 {
                min_nonlist_indent = min_nonlist_indent.min(prev_indent);
                continue;
            }
            break;
        }
        let content_col = prev_indent + prefix.marker_width;
        if min_nonlist_indent < content_col {
            break;
        }
        if !outdent {
            if prev_indent <= cur_indent && content_col > cur_indent {
                return (content_col - cur_indent).clamp(2, 16);
            }
        } else if prev_indent < cur_indent {
            return (cur_indent - prev_indent).clamp(1, 16);
        }
    }

    if let Some(prefix) = parse_line_prefix(first_line, &first_quote_cols)
        && prefix.is_list
    {
        return prefix.marker_width.clamp(2, 16);
    }
    2
}

fn advance_columns(
    start_col: usize,
    text: &str,
) -> usize {
    let mut col = start_col;
    for b in text.bytes() {
        if b == b'\t' {
            col = (col / 4 + 1) * 4;
        } else {
            col += 1;
        }
    }
    col
}

fn leading_indent_cols(
    line: &str,
    quote_len: usize,
) -> usize {
    let base_col = advance_columns(0, &line[..quote_len]);
    let rest = &line[quote_len..];
    let ws_bytes = rest.len() - rest.trim_start_matches([' ', '\t']).len();
    advance_columns(base_col, &rest[..ws_bytes]) - base_col
}

fn list_marker_width(
    marker_start_col: usize,
    marker_len: usize,
    after_marker: &str,
) -> (usize, usize) {
    let ws_bytes = after_marker.len() - after_marker.trim_start_matches([' ', '\t']).len();
    let after_marker_col = marker_start_col + marker_len;
    let content_col = advance_columns(after_marker_col, &after_marker[..ws_bytes]);
    let pad_cols = content_col - after_marker_col;
    // CommonMark Spec 5.2: an empty item or >= 5 spaces of padding after the
    // marker uses a 1-column content offset after the marker.
    let effective_pad = if after_marker[ws_bytes..].is_empty() || pad_cols >= 5 {
        1
    } else {
        pad_cols.max(1)
    };
    (ws_bytes, marker_len + effective_pad)
}

fn task_marker_len(rest: &str) -> Option<usize> {
    let bytes = rest.as_bytes();
    if bytes.len() >= 3
        && bytes[0] == b'['
        && matches!(bytes[1], b' ' | b'x' | b'X')
        && bytes[2] == b']'
    {
        if bytes.len() == 3 {
            Some(3)
        } else if matches!(bytes[3], b' ' | b'\t') {
            Some(4)
        } else {
            None
        }
    } else {
        None
    }
}

fn outdent_leading_ws(
    after_quote: &str,
    base_col: usize,
    remove_cols: usize,
) -> (usize, usize) {
    let bytes = after_quote.as_bytes();
    let mut i = 0;
    let mut col = base_col;
    let mut removed = 0;
    while i < bytes.len() && removed < remove_cols {
        match bytes[i] {
            b' ' => {
                i += 1;
                col += 1;
                removed += 1;
            }
            b'\t' => {
                let next_col = (col / 4 + 1) * 4;
                let width = next_col - col;
                i += 1;
                if removed + width <= remove_cols {
                    col = next_col;
                    removed += width;
                } else {
                    let leftover_spaces = removed + width - remove_cols;
                    return (i, leftover_spaces);
                }
            }
            _ => break,
        }
    }
    (i, 0)
}

fn shift_after_replace(
    original: usize,
    current: usize,
    replaced: &Range<usize>,
    inserted: usize,
    prior_delta: isize,
) -> usize {
    if original <= replaced.start {
        current
    } else if original >= replaced.end {
        current.saturating_add_signed(inserted as isize - replaced.len() as isize)
    } else {
        replaced
            .start
            .saturating_add_signed(prior_delta)
            .saturating_add(inserted)
    }
}

struct LinePrefix {
    len: usize,
    quote_len: usize,
    marker_width: usize,
    is_list: bool,
    innermost_is_list: bool,
    empty_keep: String,
    continuation: String,
}

enum PrefixSegment<'a> {
    Quote {
        raw: &'a str,
    },
    List {
        indent: &'a str,
        outer_spaces: usize,
        next_marker: String,
    },
}

fn parse_list_marker_at(
    line: &str,
    pos: usize,
    allow_any_indent: bool,
) -> Option<(usize, usize, usize, String, bool, bool)> {
    let rest = &line[pos..];
    let indent_len = rest.len() - rest.trim_start_matches([' ', '\t']).len();
    if !allow_any_indent {
        let base_col = advance_columns(0, &line[..pos]);
        let indent_cols = advance_columns(base_col, &rest[..indent_len]) - base_col;
        if indent_cols > 3 {
            return None;
        }
    }
    let after_indent = &rest[indent_len..];
    let marker_pos = pos + indent_len;
    let marker_start_col = advance_columns(0, &line[..marker_pos]);
    let bytes = after_indent.as_bytes();

    // Unordered list or task list: "- ", "* ", "+ ", "- [ ] ", "- [x] ".
    if let Some(&marker @ (b'-' | b'*' | b'+')) = bytes.first()
        && let Some(&ws @ (b' ' | b'\t')) = bytes.get(1)
    {
        let marker_char = marker as char;
        let ws_char = ws as char;
        let (ws_bytes, marker_width) = list_marker_width(marker_start_col, 1, &after_indent[1..]);
        let after_marker_col = marker_start_col + 1;
        let pad_cols =
            advance_columns(after_marker_col, &after_indent[1..1 + ws_bytes]) - after_marker_col;
        let after_bullet = &after_indent[1 + ws_bytes..];
        if let Some(task_len) = task_marker_len(after_bullet) {
            return Some((
                indent_len,
                1 + ws_bytes + task_len,
                marker_width,
                format!("{marker_char}{ws_char}[ ] "),
                true,
                false,
            ));
        }
        return Some((
            indent_len,
            1 + ws_bytes,
            marker_width,
            format!("{marker_char}{ws_char}"),
            false,
            pad_cols >= 5,
        ));
    }

    // Ordered list or ordered task list: "1. ", "1) ", "1. [ ] ", "1. [x] ".
    let digits = after_indent.bytes().take_while(u8::is_ascii_digit).count();
    if (1..=9).contains(&digits)
        && let Some(&delim @ (b'.' | b')')) = bytes.get(digits)
        && let Some(&ws @ (b' ' | b'\t')) = bytes.get(digits + 1)
        && let Ok(num) = after_indent[..digits].parse::<u64>()
    {
        let next_num = num.saturating_add(1);
        let delim_char = delim as char;
        let ws_char = ws as char;
        let marker_len = digits + 1;
        let (ws_bytes, marker_width) =
            list_marker_width(marker_start_col, marker_len, &after_indent[marker_len..]);
        let after_marker_col = marker_start_col + marker_len;
        let pad_cols = advance_columns(
            after_marker_col,
            &after_indent[marker_len..marker_len + ws_bytes],
        ) - after_marker_col;
        let after_num = &after_indent[marker_len + ws_bytes..];
        if let Some(task_len) = task_marker_len(after_num) {
            return Some((
                indent_len,
                marker_len + ws_bytes + task_len,
                marker_width,
                format!("{next_num}{delim_char}{ws_char}[ ] "),
                true,
                false,
            ));
        }
        return Some((
            indent_len,
            marker_len + ws_bytes,
            marker_width,
            format!("{next_num}{delim_char}{ws_char}"),
            false,
            pad_cols >= 5,
        ));
    }

    None
}

fn parse_line_prefix(
    line: &str,
    quote_cols: &[usize],
) -> Option<LinePrefix> {
    let quote_len = quote_prefix_len(line, quote_cols);
    let mut segments: Vec<PrefixSegment<'_>> = Vec::new();
    let mut pos = 0;
    let mut first_list_marker_width = 0usize;
    let mut has_list = false;
    let mut last_seg_start = 0usize;

    if quote_len > 0 {
        segments.push(PrefixSegment::Quote {
            raw: &line[..quote_len],
        });
        pos = quote_len;
    }

    loop {
        if pos > quote_len {
            let nested_quote = quote_prefix_len(&line[pos..], &[]);
            if nested_quote > 0 {
                last_seg_start = pos;
                segments.push(PrefixSegment::Quote {
                    raw: &line[pos..pos + nested_quote],
                });
                pos += nested_quote;
                continue;
            }
        }
        let allow_any_indent = !has_list;
        if let Some((indent_len, full_marker_bytes, marker_width, next_marker, is_task, is_code)) =
            parse_list_marker_at(line, pos, allow_any_indent)
        {
            if !has_list {
                first_list_marker_width = marker_width;
                has_list = true;
            }
            last_seg_start = pos;
            let indent = &line[pos..pos + indent_len];
            let marker_pos = pos + indent_len;
            let next_pos = marker_pos + full_marker_bytes;
            let has_nested = !is_task
                && !is_code
                && (quote_prefix_len(&line[next_pos..], &[]) > 0
                    || parse_list_marker_at(line, next_pos, false).is_some());
            if has_nested {
                let start_col = advance_columns(0, &line[..marker_pos]);
                let end_col = advance_columns(start_col, &line[marker_pos..next_pos]);
                segments.push(PrefixSegment::List {
                    indent,
                    outer_spaces: end_col - start_col,
                    next_marker,
                });
                pos = next_pos;
                continue;
            }
            // For the innermost non-task list marker, consume just the marker
            // plus its single separating whitespace byte (preserving existing
            // cursor/empty-line semantics).
            let consumed = if is_task {
                full_marker_bytes
            } else {
                let after_indent = &line[marker_pos..];
                let marker_len = if matches!(after_indent.as_bytes()[0], b'-' | b'*' | b'+') {
                    1
                } else {
                    after_indent.bytes().take_while(u8::is_ascii_digit).count() + 1
                };
                marker_len + 1
            };
            segments.push(PrefixSegment::List {
                indent,
                outer_spaces: marker_width,
                next_marker,
            });
            pos = marker_pos + consumed;
            break;
        }
        break;
    }

    if segments.is_empty() {
        return None;
    }

    let innermost_is_list = matches!(segments.last(), Some(PrefixSegment::List { .. }));
    let empty_keep = if !has_list || segments.len() == 1 {
        String::new()
    } else if segments.len() == 2 && quote_len > 0 && innermost_is_list {
        line[..quote_len].to_owned()
    } else {
        line[..last_seg_start].to_owned()
    };

    let mut continuation = String::with_capacity(pos + 4);
    for (idx, seg) in segments.iter().enumerate() {
        let is_last = idx + 1 == segments.len();
        match seg {
            PrefixSegment::Quote { raw } => {
                continuation.push_str(raw);
                if is_last && !continuation.ends_with([' ', '\t']) {
                    continuation.push(' ');
                }
            }
            PrefixSegment::List {
                indent,
                outer_spaces,
                next_marker,
            } => {
                continuation.push_str(indent);
                if is_last {
                    continuation.push_str(next_marker);
                } else {
                    for _ in 0..*outer_spaces {
                        continuation.push(' ');
                    }
                }
            }
        }
    }

    Some(LinePrefix {
        len: pos,
        quote_len,
        marker_width: first_list_marker_width,
        is_list: has_list,
        innermost_is_list,
        empty_keep,
        continuation,
    })
}

fn quote_prefix_len(
    line: &str,
    quote_cols: &[usize],
) -> usize {
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut col = 0usize;
    let mut base_col = 0usize;
    let mut depth = 0usize;
    let mut end = 0;
    while i < bytes.len() {
        let mut ws_col = col;
        let mut j = i;
        while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
            if bytes[j] == b'\t' {
                ws_col = (ws_col / 4 + 1) * 4;
            } else {
                ws_col += 1;
            }
            j += 1;
        }
        let allowed_base = base_col.max(quote_cols.get(depth).copied().unwrap_or(0));
        if ws_col > allowed_base + 3 {
            break;
        }
        if j < bytes.len() && bytes[j] == b'>' {
            i = j + 1;
            col = ws_col + 1;
            if i < bytes.len() && bytes[i] == b' ' {
                i += 1;
                col += 1;
                base_col = col;
            } else if i < bytes.len() && bytes[i] == b'\t' {
                let next_tab = (col / 4 + 1) * 4;
                i += 1;
                if next_tab - col == 1 {
                    col = next_tab;
                    base_col = col;
                } else {
                    // Tab expands to multiple spaces; one space belongs to '>'
                    // and the rest count toward the next marker's indentation.
                    base_col = col + 1;
                    col = next_tab;
                }
            } else {
                base_col = col;
            }
            end = i;
            depth += 1;
        } else {
            break;
        }
    }
    end
}
