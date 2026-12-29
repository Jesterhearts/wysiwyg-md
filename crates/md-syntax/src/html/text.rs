use super::lexer::HtmlToken;
use super::lexer::LexMode;
use super::lexer::tokenize;
use super::mapping::NormalizedHtml;
use super::mapping::normalize_text_lines;
use crate::ast::Inline;
use crate::ast::InlineKind;
use crate::ast::TextLine;
use crate::source::TextSource;
use crate::span::TextRange;

/// Collapses runs of Unicode whitespace and control characters into single
/// ASCII spaces and strips leading and trailing whitespace.
pub(super) fn collapse_plain_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut pending_space = false;
    for ch in raw.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
        }
    }
    out
}

/// Calls `visit` for every sub-range of `range` not covered by `suppressed`
/// (sorted, non-overlapping ranges).
pub(super) fn for_each_unsuppressed_subrange(
    range: TextRange,
    suppressed: &[TextRange],
    mut visit: impl FnMut(TextRange),
) {
    let mut cur = range.start();
    let idx = suppressed.partition_point(|s| s.end() <= cur);
    for sup in &suppressed[idx..] {
        if sup.start() >= range.end() {
            break;
        }
        if sup.start() > cur {
            visit(TextRange::new(cur, sup.start()));
        }
        cur = cur.max(sup.end());
        if cur >= range.end() {
            return;
        }
    }
    if cur < range.end() {
        visit(TextRange::new(cur, range.end()));
    }
}

pub(super) fn is_offset_suppressed(
    suppressed: &[TextRange],
    offset: usize,
) -> bool {
    let idx = suppressed.partition_point(|r| r.end() <= offset);
    suppressed.get(idx).is_some_and(|r| r.start() <= offset)
}

fn overlaps_any(
    suppressed: &[TextRange],
    range: TextRange,
) -> bool {
    let idx = suppressed.partition_point(|r| r.end() <= range.start());
    suppressed.get(idx).is_some_and(|r| r.start() < range.end())
}

/// Appends plain text decoded from raw HTML (`<br>` becomes a space; other
/// tags, comments, and raw-text elements are omitted).
pub(super) fn append_html_plain_text(
    raw: &str,
    joined: &mut String,
) {
    let mut mode = LexMode::Normal;
    tokenize(raw, &mut mode, |token| {
        match token {
            HtmlToken::Text { decoded, .. } => {
                joined.push_str(decoded);
            }
            HtmlToken::OpenTag { name, .. } if name == b"br" => {
                joined.push(' ');
            }
            HtmlToken::OpenTag { .. }
            | HtmlToken::CloseTag { .. }
            | HtmlToken::SuppressStart { .. }
            | HtmlToken::SuppressEnd { .. } => {}
        }
        true
    });
}

/// Extracts whitespace-collapsed plain text for a sorted, disjoint slice of
/// `targets` inside `inlines` in a single O(inlines + targets) pre-order
/// traversal.
pub(super) fn extract_inline_texts(
    source: &dyn TextSource,
    block_lines: &[TextLine],
    inlines: &[Inline],
    suppressed: &[TextRange],
    targets: &[TextRange],
) -> Vec<String> {
    let mut out: Vec<String> = targets
        .iter()
        .map(|r| String::with_capacity(r.len()))
        .collect();
    let mut cached_norm = None;
    append_inline_texts_for_targets(
        source,
        block_lines,
        inlines,
        suppressed,
        targets,
        &mut cached_norm,
        &mut out,
    );
    for text in &mut out {
        *text = collapse_plain_text(text);
    }
    out
}

/// Appends plain text from `inlines` into `outs` for each corresponding target
/// range in `targets` (which must be sorted and non-overlapping, with
/// `targets.len() == outs.len()`) in a single pre-order traversal.
#[allow(clippy::too_many_arguments)]
pub(super) fn append_inline_texts_for_targets<'a>(
    source: &'a dyn TextSource,
    block_lines: &[TextLine],
    inlines: &[Inline],
    suppressed: &[TextRange],
    targets: &[TextRange],
    cached_norm: &mut Option<NormalizedHtml<'a>>,
    outs: &mut [String],
) {
    debug_assert_eq!(targets.len(), outs.len());
    let Some(first_start) = targets.first().map(|r| r.start()) else {
        return;
    };
    let last_end = targets.last().map_or(first_start, |r| r.end());
    let first = inlines.partition_point(|inl| inl.range.end() <= first_start);
    let count = inlines[first..].partition_point(|inl| inl.range.start() < last_end);
    let mut stack: Vec<&Inline> = inlines[first..first + count].iter().rev().collect();
    let mut target_idx = 0usize;

    while let Some(inl) = stack.pop() {
        while target_idx < targets.len() && targets[target_idx].end() <= inl.range.start() {
            target_idx += 1;
        }
        if target_idx >= targets.len() {
            break;
        }
        let cur_start = targets[target_idx].start();
        if inl.range.end() <= cur_start || inl.range.start() >= last_end {
            continue;
        }
        if let Some(children) = inline_children(inl) {
            let c_first = children.partition_point(|child| child.range.end() <= cur_start);
            let c_count =
                children[c_first..].partition_point(|child| child.range.start() < last_end);
            for child in children[c_first..c_first + c_count].iter().rev() {
                stack.push(child);
            }
            continue;
        }
        let mut idx = target_idx;
        while idx < targets.len() && targets[idx].start() < inl.range.end() {
            let target = targets[idx];
            if !target.is_empty() && inl.range.end() > target.start() {
                let overlap = TextRange::new(
                    inl.range.start().max(target.start()),
                    inl.range.end().min(target.end()),
                );
                if !overlap.is_empty() {
                    append_inline_leaf_text(
                        source,
                        block_lines,
                        inl,
                        suppressed,
                        overlap,
                        cached_norm,
                        &mut outs[idx],
                    );
                }
            }
            if target.end() <= inl.range.end() {
                idx += 1;
            } else {
                break;
            }
        }
        target_idx = idx;
    }
}

fn inline_children(inl: &Inline) -> Option<&[Inline]> {
    match &inl.kind {
        InlineKind::Emphasis { children, .. }
        | InlineKind::Strong { children, .. }
        | InlineKind::Strikethrough { children, .. }
        | InlineKind::Insert { children }
        | InlineKind::Highlight { children }
        | InlineKind::Superscript { children }
        | InlineKind::Subscript { children }
        | InlineKind::Link { children, .. }
        | InlineKind::Image { children, .. } => Some(children),
        _ => None,
    }
}

fn append_inline_leaf_text<'a>(
    source: &'a dyn TextSource,
    block_lines: &[TextLine],
    inl: &Inline,
    suppressed: &[TextRange],
    overlap: TextRange,
    cached_norm: &mut Option<NormalizedHtml<'a>>,
    joined: &mut String,
) {
    match &inl.kind {
        InlineKind::InlineHtml => {
            for_each_unsuppressed_subrange(overlap, suppressed, |sub| {
                let raw_piece;
                let text = if block_lines.is_empty() {
                    raw_piece = source.slice_range(sub);
                    raw_piece.as_ref()
                } else {
                    let norm = cached_norm
                        .get_or_insert_with(|| normalize_text_lines(source, block_lines));
                    let range = norm
                        .source_map()
                        .src_to_norm_range(sub, norm.as_str().len());
                    &norm.as_str()[range]
                };
                // Each unsuppressed inline HTML span uses a fresh local lexer
                // so HTML inside image descriptions cannot suppress subsequent
                // label text.
                append_html_plain_text(text, joined);
            });
        }
        InlineKind::CodeSpan { value, .. } => {
            append_suppressed_raw_inline(
                source,
                block_lines,
                inl,
                value,
                suppressed,
                overlap,
                cached_norm,
                joined,
            );
        }
        InlineKind::InlineMath { latex } | InlineKind::DisplayMath { latex } => {
            append_suppressed_raw_inline(
                source,
                block_lines,
                inl,
                latex,
                suppressed,
                overlap,
                cached_norm,
                joined,
            );
        }
        InlineKind::Text => {
            for_each_unsuppressed_subrange(overlap, suppressed, |sub| {
                joined.push_str(&crate::text::replace_nul(&source.slice_range(sub)));
            });
        }
        InlineKind::Escape { ch } => {
            if !is_offset_suppressed(suppressed, overlap.start()) {
                joined.push(*ch);
            }
        }
        InlineKind::Entity { decoded } => {
            if !is_offset_suppressed(suppressed, overlap.start()) {
                joined.push_str(decoded);
            }
        }
        InlineKind::SoftBreak | InlineKind::HardBreak { .. } => {
            if !is_offset_suppressed(suppressed, overlap.start()) {
                joined.push(' ');
            }
        }
        InlineKind::FootnoteReference { .. }
        | InlineKind::Emphasis { .. }
        | InlineKind::Strong { .. }
        | InlineKind::Strikethrough { .. }
        | InlineKind::Insert { .. }
        | InlineKind::Highlight { .. }
        | InlineKind::Superscript { .. }
        | InlineKind::Subscript { .. }
        | InlineKind::Link { .. }
        | InlineKind::Image { .. } => {}
    }
}

/// Appends a code or math inline span, preserving its visible unsuppressed
/// inner content when HTML suppression ends mid-span.
#[allow(clippy::too_many_arguments)]
fn append_suppressed_raw_inline<'a>(
    source: &'a dyn TextSource,
    block_lines: &[TextLine],
    inl: &Inline,
    decoded_value: &str,
    suppressed: &[TextRange],
    overlap: TextRange,
    cached_norm: &mut Option<NormalizedHtml<'a>>,
    joined: &mut String,
) {
    if !overlaps_any(suppressed, overlap) {
        joined.push_str(&crate::text::replace_nul(decoded_value));
        return;
    }
    let Some(mut content) = inl.content_range() else {
        return;
    };
    if matches!(inl.kind, InlineKind::CodeSpan { .. }) {
        content =
            code_span_trimmed_content(source, block_lines, content, decoded_value, cached_norm);
    }
    let clipped = TextRange::new(
        content.start().max(overlap.start()),
        content.end().min(overlap.end()),
    );
    if clipped.is_empty() {
        return;
    }
    for_each_unsuppressed_subrange(clipped, suppressed, |sub| {
        if block_lines.is_empty() {
            joined.push_str(&crate::text::replace_nul(&source.slice_range(sub)));
        } else {
            let norm = cached_norm.get_or_insert_with(|| normalize_text_lines(source, block_lines));
            let range = norm
                .source_map()
                .src_to_norm_range(sub, norm.as_str().len());
            joined.push_str(&crate::text::replace_nul(&norm.as_str()[range]));
        }
    });
}

/// Applies CommonMark 6.1 symmetric single-space/line-ending stripping to a
/// code span's inner range so mid-span suppression tails never retain padding
/// spaces that Markdown would remove.
fn code_span_trimmed_content<'a>(
    source: &'a dyn TextSource,
    block_lines: &[TextLine],
    content: TextRange,
    decoded_value: &str,
    cached_norm: &mut Option<NormalizedHtml<'a>>,
) -> TextRange {
    if content.len() < 2 || !decoded_value.bytes().any(|b| b != b' ') {
        return content;
    }
    if block_lines.is_empty() {
        let lead = match source.byte_at(content.start()) {
            Some(b'\r') if source.byte_at(content.start() + 1) == Some(b'\n') => 2,
            Some(b' ' | b'\n' | b'\r') => 1,
            _ => 0,
        };
        let trail = match source.byte_at(content.end() - 1) {
            Some(b'\n')
                if content.len() >= 2 && source.byte_at(content.end() - 2) == Some(b'\r') =>
            {
                2
            }
            Some(b' ' | b'\n' | b'\r') => 1,
            _ => 0,
        };
        if lead > 0 && trail > 0 && content.start() + lead <= content.end() - trail {
            return TextRange::new(content.start() + lead, content.end() - trail);
        }
        return content;
    }
    let norm = cached_norm.get_or_insert_with(|| normalize_text_lines(source, block_lines));
    let full = norm.as_str();
    let map = norm.source_map();
    let r = map.src_to_norm_range(content, full.len());
    let bytes = &full.as_bytes()[r.clone()];
    if bytes.len() >= 2
        && matches!(bytes.first(), Some(b' ' | b'\n'))
        && matches!(bytes.last(), Some(b' ' | b'\n'))
    {
        return map
            .map_range(r.start + 1..r.end - 1)
            .unwrap_or(TextRange::new(content.end(), content.end()));
    }
    content
}
