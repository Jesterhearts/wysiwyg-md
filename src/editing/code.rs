use std::ops::Range;

use super::EditDelta;
use super::EditOp;
use super::doc::BlockSlice;
use super::doc::ParsedDoc;
use super::doc::SpanIndex;
use super::doc::crosses_inline_span;
use super::doc::enclosing_open_bracket;
use super::doc::is_escaped_at;
use super::doc::local_block_context;
use super::doc::needs_leading_backslash_escape;
use super::doc::neighbor_style_signature;
use super::doc::noop_edit;
use super::doc::overlaps_atomic_interior;
use super::doc::preserve_ref_link;
use super::doc::surrounding_code_span;
use super::doc::trim_range;
use super::inline::toggle_inline;
use crate::markdown;
use crate::markdown::frontmatter_end;
use crate::selection::Selection;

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
        all_ref_defs: &parsed.all_ref_defs,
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

fn code_wrap_valid_in_context(
    block: BlockSlice<'_>,
    edit_range: &Range<usize>,
    replacement: &str,
    code_range: &Range<usize>,
) -> bool {
    use pulldown_cmark::Event;
    use pulldown_cmark::Parser;
    use pulldown_cmark::Tag;

    let source = block.source;
    let (ctx, prefix) = local_block_context(block, edit_range);
    let ref_defs = block.all_ref_defs;
    let mut after =
        String::with_capacity(prefix.len() + ctx.len() + replacement.len() + ref_defs.len());
    after.push_str(prefix);
    after.push_str(&source[ctx.start..edit_range.start]);
    after.push_str(replacement);
    after.push_str(&source[edit_range.end..ctx.end]);
    after.push_str(ref_defs);

    let local_code =
        code_range.start - ctx.start + prefix.len()..code_range.end - ctx.start + prefix.len();
    let opts = markdown::options();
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
    use pulldown_cmark::Parser;
    use pulldown_cmark::Tag;
    use pulldown_cmark::TagEnd;

    let opts = markdown::options();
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
            Event::Start(Tag::Link { .. }) => 42,
            Event::End(TagEnd::Link) => 43,
            Event::Start(Tag::Image { .. }) => 44,
            Event::End(TagEnd::Image) => 45,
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
    use pulldown_cmark::Parser;
    use pulldown_cmark::Tag;

    if block.in_table && has_unescaped_pipe(&replacement[mid_rel.clone()]) {
        return false;
    }

    let source = block.source;
    let (ctx, prefix) = local_block_context(block, edit_range);
    let ref_defs = block.all_ref_defs;
    let mut before = String::with_capacity(prefix.len() + ctx.len() + ref_defs.len());
    before.push_str(prefix);
    before.push_str(&source[ctx.clone()]);
    before.push_str(ref_defs);

    let mut after =
        String::with_capacity(prefix.len() + ctx.len() + replacement.len() + ref_defs.len());
    after.push_str(prefix);
    after.push_str(&source[ctx.start..edit_range.start]);
    after.push_str(replacement);
    after.push_str(&source[edit_range.end..ctx.end]);
    after.push_str(ref_defs);

    if block_skeleton(&before) != block_skeleton(&after) {
        return false;
    }

    let local_edit_start = edit_range.start - ctx.start + prefix.len();
    let local_before_edit = local_edit_start..edit_range.end - ctx.start + prefix.len();
    let local_after_edit = local_edit_start..local_edit_start + replacement.len();
    let local_check = local_edit_start + mid_rel.start..local_edit_start + mid_rel.end;

    let opts = markdown::options();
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
            | Event::InlineMath(_)
            | Event::DisplayMath(_)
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
    // Removing inline code inside literal brackets (such as `[`foo`]` when
    // `[foo]: target.md` exists) can turn literal text into a reference link.
    // Retry escaping the enclosing `[` so literal brackets stay intact.
    if !ctx.all_ref_defs.is_empty()
        && let Some(open) = enclosing_open_bracket(ctx, outer.start)
    {
        let edit_range = open..outer.end;
        let prefix_inner = &ctx.source[open + 1..outer.start];
        let retry = [
            raw.to_owned(),
            escape_markdown_literal(raw, ctx.in_table, false),
            escape_markdown_literal(raw, ctx.in_table, true),
        ];
        for cand in retry {
            let replacement = format!("\\[{prefix_inner}{cand}");
            let mid_start = 2 + prefix_inner.len();
            let mid_rel = mid_start..mid_start + cand.len();
            if code_unwrap_valid_in_context(ctx, &edit_range, &replacement, &mid_rel, &expected) {
                return EditOp {
                    range: edit_range,
                    replacement,
                    selection: Selection {
                        anchor: open + mid_rel.start,
                        cursor: open + mid_rel.end,
                        drag_reveal: None,
                    },
                    deltas: None,
                };
            }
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
            all_ref_defs: &parsed.all_ref_defs,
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

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use crossterm::event::KeyCode;
    use crossterm::event::KeyModifiers;

    use crate::document::Document;
    use crate::markdown::Target;
    use crate::selection::Selection;
    use crate::tabs::Tab;

    #[test]
    fn ctrl_e_chooses_longer_backtick_delimiter_for_embedded_backticks() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 5. Ctrl-E chooses a longer backtick delimiter when selection contains
        //    backticks.
        let raw = "code with `ticks` inside";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("ticks.md".into(), Document::new(raw.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 0,
            cursor: raw.len(),
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert_eq!(
            editor.tabs[0].document.source(),
            "``code with `ticks` inside``"
        );
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert_eq!(
            editor.tabs[0].document.source(),
            "code with \\`ticks\\` inside"
        );
    }

    #[test]
    fn ctrl_e_on_separator_between_code_spans_does_not_fuse_them() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 2. Ctrl-E on separator between two separate code spans does not fuse
        //    them.
        let sep_code = "`one` and `two`";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("sc.md".into(), Document::new(sep_code.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 5,
            cursor: 10,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "`one` `and` `two`");
    }

    #[test]
    fn ctrl_e_across_paragraphs_formats_each_paragraph_separately() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 3. Ctrl-E across paragraphs formats each paragraph as its own code
        //    span and unwraps back.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "pc.md".into(),
                Document::new("first\n\nsecond".into()),
            )],
            false,
        );
        press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "`first`\n\n`second`");
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "first\n\nsecond");
    }

    #[test]
    fn multiblock_ctrl_e_preserves_existing_code_span_boundaries() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 1. Multi-block Ctrl-E preserves existing code-span boundaries.
        let multi_code = "`hello world`\n\nsecond";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("mc.md".into(), Document::new(multi_code.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 7,
            cursor: multi_code.len(),
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert_eq!(
            editor.tabs[0].document.source(),
            "`hello world`\n\n`second`"
        );

        let straddle_code = "`hello` world\n\nsecond";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "sc.md".into(),
                Document::new(straddle_code.into()),
            )],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 4,
            cursor: straddle_code.len(),
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert_eq!(
            editor.tabs[0].document.source(),
            "`hello world`\n\n`second`"
        );

        let both_code = "`hello world`\n\n`foo bar`";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("bc.md".into(), Document::new(both_code.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 7,
            cursor: 19,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert_eq!(
            editor.tabs[0].document.source(),
            "`hello` world\n\nfoo `bar`"
        );
    }

    #[test]
    fn literal_backticks_inside_multi_backtick_code_span_not_unwrapped() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 2. Literal backticks inside a multi-backtick code span are not
        //    unwrapped as a separate code span.
        let nested = "``a `hi` b``";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("nc.md".into(), Document::new(nested.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 4,
            cursor: 8,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        let after_code = editor.tabs[0].document.source().to_owned();
        assert_eq!(after_code, "`a` \\`hi\\` `b`");
        let mut visible = String::new();
        let mut codes = Vec::new();
        for ev in pulldown_cmark::Parser::new(&after_code) {
            match ev {
                pulldown_cmark::Event::Code(c) => {
                    visible.push_str(&c);
                    codes.push(c.into_string());
                }
                pulldown_cmark::Event::Text(t) => visible.push_str(&t),
                _ => {}
            }
        }
        assert_eq!(visible, "a `hi` b");
        assert_eq!(codes, vec!["a", "b"]);
    }

    #[test]
    fn ctrl_e_does_not_break_inline_link_boundaries_on_partial_selection() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 4. Ctrl-E does not break inline link boundaries on partial
        //    selections.
        let link = "[docs](url)";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("cl.md".into(), Document::new(link.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 0,
            cursor: 3,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), link);
    }

    #[test]
    fn merging_existing_code_span_does_not_cross_into_adjacent_link() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 1. Merging an existing code span does not cross into an adjacent
        //    link.
        let code_link = "`abc` [docs](target.md)";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("clm.md".into(), Document::new(code_link.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 2,
            cursor: 9,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), code_link);

        // Multi-block selection ending inside a link after an existing code
        // span keeps the link intact while formatting the first block.
        let multi_cl = "first\n\n`abc` [docs](target.md)";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("mcl.md".into(), Document::new(multi_cl.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 0,
            cursor: 16,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        let src = editor.tabs[0].document.source().to_owned();
        assert_eq!(src, "`first`\n\n`abc` [docs](target.md)");
        let md = crate::markdown::parse(&src, &mut Default::default()).formats(
            &src,
            0..src.len(),
            0,
            None,
        );
        assert_eq!(md.links.len(), 1);
        assert_eq!(md.links[0].target, Target::Url("target.md".into()));
    }

    #[test]
    fn multiline_inline_code_wrapping_guards_triple_backtick_fence() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 1. Multi-line inline code wrapping that would form a triple-backtick
        //    fenced code block leaves the paragraph unchanged instead of
        //    swallowing following content.
        let fence_risk = "first\nsecond with ``ticks``\n\nafter";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("fr.md".into(), Document::new(fence_risk.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 0,
            cursor: 27,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), fence_risk);
    }

    #[test]
    fn merging_leading_plain_prefix_with_bold_or_code_span() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 2. Merging a leading plain-text prefix with an existing bold or code
        //    span keeps the full merged text selected and toggles cleanly back
        //    off.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "mp1.md".into(),
                Document::new("hello **world**".into()),
            )],
            false,
        );
        press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "**hello world**");
        assert_eq!(editor.tabs[0].selection.range(), 2..13);
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "hello world");

        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "mp2.md".into(),
                Document::new("hello `world`".into()),
            )],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 0,
            cursor: 10,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "`hello world`");
        assert_eq!(editor.tabs[0].selection.range(), 1..10);
    }

    #[test]
    fn removing_inline_code_escapes_syntax_triggering_content() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;
        use pulldown_cmark::Event as MdEvent;
        use pulldown_cmark::Options;
        use pulldown_cmark::Parser;
        use pulldown_cmark::Tag;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };
        let opts = Options::ENABLE_STRIKETHROUGH
            | Options::ENABLE_TABLES
            | Options::ENABLE_TASKLISTS
            | Options::ENABLE_FOOTNOTES
            | Options::ENABLE_GFM;

        // 1. Removing inline code escapes syntax-triggering content so the
        //    visible literal text and block structure stay intact, while
        //    keeping ordinary plain text clean.
        for (initial, start, end, expected_src, expected_text) in [
            ("`a &amp; b`", 0, 11, "a \\&amp; b", "a &amp; b"),
            ("`a &amp; b`", 1, 10, "a \\&amp; b", "a &amp; b"),
            ("`*bold*`", 0, 8, "\\*bold\\*", "*bold*"),
            ("`[docs](url)`", 0, 13, "\\[docs\\](url)", "[docs](url)"),
            ("`# title`", 0, 9, "\\# title", "# title"),
            ("`- item`", 0, 8, "\\- item", "- item"),
            ("`1. item`", 0, 9, "1\\. item", "1. item"),
            ("`---`", 0, 5, "\\---", "---"),
            ("`<b>hi</b>`", 0, 11, "\\<b>hi\\</b>", "<b>hi</b>"),
            ("`hello`", 0, 7, "hello", "hello"),
            ("`foo_bar`", 0, 9, "foo_bar", "foo_bar"),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("cu.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection {
                anchor: start,
                cursor: end,
                drag_reveal: None,
            };
            press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
            let src = editor.tabs[0].document.source().to_owned();
            assert_eq!(src, expected_src, "{initial:?}");
            let mut rendered = String::new();
            let mut saw_non_para = false;
            for ev in Parser::new_ext(&src, opts) {
                match ev {
                    MdEvent::Text(t) => rendered.push_str(&t),
                    MdEvent::Start(Tag::Paragraph)
                    | MdEvent::End(pulldown_cmark::TagEnd::Paragraph) => {}
                    _ => saw_non_para = true,
                }
            }
            assert!(!saw_non_para, "unexpected syntax in {src:?}");
            assert_eq!(rendered, expected_text, "literal mismatch in {src:?}");
        }

        // Splitting a code span around an HTML entity also preserves literal
        // text.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "cs.md".into(),
                Document::new("`a &amp; c`".into()),
            )],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 3,
            cursor: 8,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        let split_src = editor.tabs[0].document.source().to_owned();
        assert_eq!(split_src, "`a` \\&amp; `c`");
    }
}
