use super::lexer::HtmlToken;
use super::lexer::LexMode;
use super::lexer::tokenize;
use super::mapping::NormalizedHtml;
use super::mapping::normalize_text_lines;
use crate::ast::TextLine;
use crate::doc_tree::InlineList;
use crate::doc_tree::InlineNode;
use crate::doc_tree::InlineNodeKind;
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
    inlines: &InlineList,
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

fn partition_point_inlines(
    inlines: &InlineList,
    lo_offset: usize,
    mut pred: impl FnMut(TextRange) -> bool,
) -> usize {
    let mut lo = lo_offset;
    let mut hi = inlines.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let range = inlines.get(mid).expect("in-bounds inline").range();
        if pred(range) {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo - lo_offset
}

/// Appends plain text from `inlines` into `outs` for each corresponding target
/// range in `targets` (which must be sorted and non-overlapping, with
/// `targets.len() == outs.len()`) in a single pre-order traversal.
#[allow(clippy::too_many_arguments)]
pub(super) fn append_inline_texts_for_targets<'a>(
    source: &'a dyn TextSource,
    block_lines: &[TextLine],
    inlines: &InlineList,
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
    let first = partition_point_inlines(inlines, 0, |r| r.end() <= first_start);
    let count = partition_point_inlines(inlines, first, |r| r.start() < last_end);
    let mut stack: Vec<InlineNode> = (first..first + count)
        .rev()
        .filter_map(|i| inlines.get(i))
        .collect();
    let mut target_idx = 0usize;

    while let Some(inl) = stack.pop() {
        let inl_range = inl.range();
        while target_idx < targets.len() && targets[target_idx].end() <= inl_range.start() {
            target_idx += 1;
        }
        if target_idx >= targets.len() {
            break;
        }
        let cur_start = targets[target_idx].start();
        if inl_range.end() <= cur_start || inl_range.start() >= last_end {
            continue;
        }
        if has_inline_children(&inl) {
            let children = inl.children_list();
            let c_first = partition_point_inlines(&children, 0, |r| r.end() <= cur_start);
            let c_count = partition_point_inlines(&children, c_first, |r| r.start() < last_end);
            for i in (c_first..c_first + c_count).rev() {
                if let Some(child) = children.get(i) {
                    stack.push(child);
                }
            }
            continue;
        }
        let mut idx = target_idx;
        while idx < targets.len() && targets[idx].start() < inl_range.end() {
            let target = targets[idx];
            if !target.is_empty() && inl_range.end() > target.start() {
                let overlap = TextRange::new(
                    inl_range.start().max(target.start()),
                    inl_range.end().min(target.end()),
                );
                if !overlap.is_empty() {
                    append_inline_leaf_text(
                        source,
                        block_lines,
                        &inl,
                        suppressed,
                        overlap,
                        cached_norm,
                        &mut outs[idx],
                    );
                }
            }
            if target.end() <= inl_range.end() {
                idx += 1;
            } else {
                break;
            }
        }
        target_idx = idx;
    }
}

fn has_inline_children(inl: &InlineNode) -> bool {
    matches!(
        inl.kind(),
        InlineNodeKind::Emphasis { .. }
            | InlineNodeKind::Strong { .. }
            | InlineNodeKind::Strikethrough { .. }
            | InlineNodeKind::Insert
            | InlineNodeKind::Highlight
            | InlineNodeKind::Superscript
            | InlineNodeKind::Subscript
            | InlineNodeKind::Link { .. }
            | InlineNodeKind::Image { .. }
    )
}

fn append_inline_leaf_text<'a>(
    source: &'a dyn TextSource,
    block_lines: &[TextLine],
    inl: &InlineNode,
    suppressed: &[TextRange],
    overlap: TextRange,
    cached_norm: &mut Option<NormalizedHtml<'a>>,
    joined: &mut String,
) {
    match inl.kind() {
        InlineNodeKind::InlineHtml => {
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
        InlineNodeKind::CodeSpan { value, .. } => {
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
        InlineNodeKind::InlineMath { latex } | InlineNodeKind::DisplayMath { latex } => {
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
        InlineNodeKind::Text => {
            for_each_unsuppressed_subrange(overlap, suppressed, |sub| {
                joined.push_str(&crate::text::replace_nul(&source.slice_range(sub)));
            });
        }
        InlineNodeKind::Escape { ch } => {
            if !is_offset_suppressed(suppressed, overlap.start()) {
                joined.push(*ch);
            }
        }
        InlineNodeKind::Entity { decoded } => {
            if !is_offset_suppressed(suppressed, overlap.start()) {
                joined.push_str(decoded);
            }
        }
        InlineNodeKind::SoftBreak | InlineNodeKind::HardBreak { .. } => {
            if !is_offset_suppressed(suppressed, overlap.start()) {
                joined.push(' ');
            }
        }
        InlineNodeKind::FootnoteReference { .. }
        | InlineNodeKind::Emphasis { .. }
        | InlineNodeKind::Strong { .. }
        | InlineNodeKind::Strikethrough { .. }
        | InlineNodeKind::Insert
        | InlineNodeKind::Highlight
        | InlineNodeKind::Superscript
        | InlineNodeKind::Subscript
        | InlineNodeKind::Link { .. }
        | InlineNodeKind::Image { .. } => {}
    }
}

/// Appends a code or math inline span, preserving its visible unsuppressed
/// inner content when HTML suppression ends mid-span.
#[allow(clippy::too_many_arguments)]
fn append_suppressed_raw_inline<'a>(
    source: &'a dyn TextSource,
    block_lines: &[TextLine],
    inl: &InlineNode,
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
    if matches!(inl.kind(), InlineNodeKind::CodeSpan { .. }) {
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
