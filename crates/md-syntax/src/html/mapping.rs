use std::borrow::Cow;
use std::ops::Range;

use crate::ast::CodeLines;
use crate::ast::HtmlLine;
use crate::ast::TextLine;
use crate::source::TextSource;
use crate::span::TextRange;

/// One contiguous normalized slice mapped back to its exact `TextRange` in the
/// original document.
#[derive(Clone, Copy)]
pub(super) struct MappedSegment {
    norm_start: usize,
    norm_len: usize,
    src: TextRange,
}

/// Maps offsets in a normalized HTML buffer back to exact document
/// [`TextRange`]s without ever mixing coordinate spaces.
#[derive(Clone, Copy)]
pub(super) enum SourceMap<'a> {
    /// 1:1 offset mapping starting at document byte offset `base`.
    Direct(usize),
    /// Piecewise mapping through container-stripped segments starting at
    /// `offset` within the normalized buffer.
    Segmented {
        segments: &'a [MappedSegment],
        offset: usize,
    },
}

impl<'a> SourceMap<'a> {
    pub(super) fn shift(
        self,
        delta: usize,
    ) -> Self {
        match self {
            Self::Direct(base) => Self::Direct(base + delta),
            Self::Segmented { segments, offset } => Self::Segmented {
                segments,
                offset: offset + delta,
            },
        }
    }

    /// Maps an inclusive start offset in normalized coordinates to a valid
    /// UTF-8 document byte offset.
    pub(super) fn map_byte_start(
        &self,
        pos: usize,
    ) -> Option<usize> {
        match *self {
            Self::Direct(base) => Some(base + pos),
            Self::Segmented { segments, offset } => map_byte(segments, offset + pos, false),
        }
    }

    /// Maps an exclusive end offset in normalized coordinates to a valid UTF-8
    /// document byte offset.
    pub(super) fn map_byte_end(
        &self,
        pos: usize,
    ) -> Option<usize> {
        match *self {
            Self::Direct(base) => Some(base + pos),
            Self::Segmented { segments, offset } => {
                if pos == 0 {
                    map_byte(segments, offset, false)
                } else {
                    map_byte(segments, offset + pos - 1, true)
                }
            }
        }
    }

    pub(super) fn map_range(
        &self,
        local: Range<usize>,
    ) -> Option<TextRange> {
        if local.is_empty() {
            return None;
        }
        match *self {
            Self::Direct(base) => Some(TextRange::new(base + local.start, base + local.end)),
            Self::Segmented { segments, offset } => {
                let start = map_byte(segments, offset + local.start, false)?;
                let end = map_byte(segments, offset + local.end - 1, true)?;
                (start < end).then_some(TextRange::new(start, end))
            }
        }
    }

    /// Maps a source byte range inside this normalized buffer back to its
    /// corresponding normalized byte range in `O(log segments)`.
    pub(super) fn src_to_norm_range(
        &self,
        range: TextRange,
        norm_len: usize,
    ) -> Range<usize> {
        match *self {
            Self::Direct(base) => {
                let start = range.start().saturating_sub(base).min(norm_len);
                let end = range.end().saturating_sub(base).min(norm_len).max(start);
                start..end
            }
            Self::Segmented { segments, offset } => {
                let start = map_src_start(segments, range.start(), offset + norm_len)
                    .saturating_sub(offset)
                    .min(norm_len);
                let end = map_src_end(segments, range.end())
                    .saturating_sub(offset)
                    .min(norm_len)
                    .max(start);
                start..end
            }
        }
    }

    pub(super) fn push_ranges(
        &self,
        local: Range<usize>,
        out: &mut Vec<TextRange>,
    ) {
        if local.is_empty() {
            return;
        }
        match *self {
            Self::Direct(base) => out.push(TextRange::new(base + local.start, base + local.end)),
            Self::Segmented { segments, offset } => {
                push_segmented_ranges(segments, offset + local.start..offset + local.end, out)
            }
        }
    }
}

/// Normalized HTML text paired with its [`SourceMap`].
pub(super) enum NormalizedHtml<'a> {
    Direct {
        text: Cow<'a, str>,
        base: usize,
    },
    Segmented {
        text: String,
        segments: Vec<MappedSegment>,
    },
}

impl NormalizedHtml<'_> {
    pub(super) fn as_str(&self) -> &str {
        match self {
            Self::Direct { text, .. } => text.as_ref(),
            Self::Segmented { text, .. } => text.as_str(),
        }
    }

    pub(super) fn source_map(&self) -> SourceMap<'_> {
        match self {
            Self::Direct { base, .. } => SourceMap::Direct(*base),
            Self::Segmented { segments, .. } => SourceMap::Segmented {
                segments,
                offset: 0,
            },
        }
    }
}

/// Builds normalized HTML text and exact source segments from
/// [`crate::BlockKind::HtmlBlock`] lines without reading past the last line.
pub(super) fn normalize_html_lines<'a>(
    source: &'a dyn TextSource,
    lines: &[HtmlLine],
) -> NormalizedHtml<'a> {
    normalize_lines(
        source,
        lines.iter().map(|l| (l.range, l.synthesized_spaces)),
        lines.len(),
        true,
    )
}

/// Builds normalized text and exact source segments from paragraph or heading
/// [`TextLine`]s without reading past the last line.
pub(super) fn normalize_text_lines<'a>(
    source: &'a dyn TextSource,
    lines: &[TextLine],
) -> NormalizedHtml<'a> {
    normalize_lines(
        source,
        lines.iter().map(|l| (l.range, l.synthesized_spaces)),
        lines.len(),
        true,
    )
}

/// Builds normalized text and exact source segments from [`CodeLines`] (whose
/// ranges already include trailing line endings when present).
pub(super) fn normalize_code_lines<'a>(
    source: &'a dyn TextSource,
    lines: &CodeLines,
) -> NormalizedHtml<'a> {
    normalize_lines(
        source,
        lines.iter().map(|l| (l.range, l.synthesized_spaces)),
        lines.len(),
        false,
    )
}

/// Builds one normalized buffer spanning a fenced code block's opening fence,
/// container-stripped body lines, and optional closing fence so multiline
/// raw-text closing tags (such as `~~~ </script\n>`) remain intact across the
/// fence opener boundary.
pub(super) fn normalize_fenced_code_block<'a>(
    source: &'a dyn TextSource,
    open_fence: TextRange,
    lines: &CodeLines,
    close_fence: Option<TextRange>,
) -> NormalizedHtml<'a> {
    let max_end = close_fence
        .map(|c| c.end())
        .or_else(|| lines.last().map(|l| l.range.end()))
        .unwrap_or(open_fence.end());

    let mut normalized = String::new();
    let mut segments = Vec::with_capacity(lines.len() + 3);

    push_segment(source, open_fence, &mut normalized, &mut segments);
    if !lines.is_empty() || close_fence.is_some() {
        let after = line_full_end_after(source, open_fence.end(), max_end);
        if after > open_fence.end() {
            let norm_start = normalized.len();
            normalized.push('\n');
            segments.push(MappedSegment {
                norm_start,
                norm_len: 1,
                src: TextRange::new(open_fence.end(), after),
            });
        } else {
            normalized.push('\n');
        }
    }
    for line in lines {
        for _ in 0..line.synthesized_spaces {
            normalized.push(' ');
        }
        push_segment(source, line.range, &mut normalized, &mut segments);
    }
    if let Some(close) = close_fence {
        push_segment(source, close, &mut normalized, &mut segments);
    }
    NormalizedHtml::Segmented {
        text: normalized,
        segments,
    }
}

fn push_segment(
    source: &dyn TextSource,
    range: TextRange,
    normalized: &mut String,
    segments: &mut Vec<MappedSegment>,
) {
    let raw = source.slice_range(range);
    if !raw.is_empty() {
        let norm_start = normalized.len();
        normalized.push_str(&raw);
        segments.push(MappedSegment {
            norm_start,
            norm_len: raw.len(),
            src: range,
        });
    }
}

fn normalize_lines<'a>(
    source: &'a dyn TextSource,
    lines: impl Iterator<Item = (TextRange, usize)> + Clone,
    line_count: usize,
    separated: bool,
) -> NormalizedHtml<'a> {
    if line_count == 0 {
        return NormalizedHtml::Direct {
            text: Cow::Borrowed(""),
            base: 0,
        };
    }
    let max_end = lines.clone().last().map_or(0, |(r, _)| r.end());
    if let Some((start, end)) =
        contiguous_span(source, lines.clone(), line_count, max_end, separated)
    {
        return NormalizedHtml::Direct {
            text: source.slice_range(TextRange::new(start, end)),
            base: start,
        };
    }

    let mut normalized = String::new();
    let mut segments = Vec::with_capacity(if separated {
        line_count * 2
    } else {
        line_count
    });
    for (idx, (range, synth)) in lines.enumerate() {
        for _ in 0..synth {
            normalized.push(' ');
        }
        push_segment(source, range, &mut normalized, &mut segments);
        if separated && idx + 1 < line_count {
            let after = line_full_end_after(source, range.end(), max_end);
            if after > range.end() {
                let norm_start = normalized.len();
                normalized.push('\n');
                segments.push(MappedSegment {
                    norm_start,
                    norm_len: 1,
                    src: TextRange::new(range.end(), after),
                });
            } else {
                normalized.push('\n');
            }
        }
    }
    NormalizedHtml::Segmented {
        text: normalized,
        segments,
    }
}

fn contiguous_span(
    source: &dyn TextSource,
    lines: impl Iterator<Item = (TextRange, usize)>,
    line_count: usize,
    max_end: usize,
    separated: bool,
) -> Option<(usize, usize)> {
    let mut first_start = None;
    let mut cursor = 0usize;
    for (idx, (range, synth)) in lines.enumerate() {
        if synth > 0 {
            return None;
        }
        match first_start {
            None => first_start = Some(range.start()),
            Some(_) if range.start() != cursor => return None,
            Some(_) => {}
        }
        if separated && idx + 1 < line_count {
            let after = line_full_end_after(source, range.end(), max_end);
            if after - range.end() != 1 || source.byte_at(range.end()) != Some(b'\n') {
                return None;
            }
            cursor = after;
        } else {
            cursor = range.end();
        }
    }
    first_start.map(|start| (start, cursor))
}

fn line_full_end_after(
    source: &dyn TextSource,
    offset: usize,
    max_end: usize,
) -> usize {
    let limit = max_end.min(source.byte_len());
    if offset >= limit {
        return limit;
    }
    match source.byte_at(offset) {
        Some(b'\r') if offset + 1 < limit && source.byte_at(offset + 1) == Some(b'\n') => {
            offset + 2
        }
        Some(b'\n' | b'\r') => offset + 1,
        _ => offset,
    }
}

fn map_byte(
    segments: &[MappedSegment],
    pos: usize,
    inclusive_end: bool,
) -> Option<usize> {
    if segments.is_empty() {
        return None;
    }
    let idx = segments.partition_point(|seg| seg.norm_start <= pos);
    let Some(prev_idx) = idx.checked_sub(1) else {
        return (!inclusive_end).then(|| segments[0].src.start());
    };
    let seg = segments[prev_idx];
    let seg_norm_end = seg.norm_start + seg.norm_len;
    if pos < seg_norm_end {
        if seg.norm_len == seg.src.len() {
            let delta = pos - seg.norm_start;
            Some(seg.src.start() + delta + usize::from(inclusive_end))
        } else if inclusive_end {
            Some(seg.src.end())
        } else {
            Some(seg.src.start())
        }
    } else if inclusive_end {
        Some(seg.src.end())
    } else {
        segments.get(idx).map(|next| next.src.start())
    }
}

fn map_src_start(
    segments: &[MappedSegment],
    src_pos: usize,
    total_norm_len: usize,
) -> usize {
    let idx = segments.partition_point(|seg| seg.src.end() <= src_pos);
    let Some(seg) = segments.get(idx) else {
        return total_norm_len;
    };
    if src_pos <= seg.src.start() {
        seg.norm_start
    } else if seg.norm_len == seg.src.len() {
        seg.norm_start + (src_pos - seg.src.start())
    } else {
        seg.norm_start
    }
}

fn map_src_end(
    segments: &[MappedSegment],
    src_pos: usize,
) -> usize {
    let idx = segments.partition_point(|seg| seg.src.start() < src_pos);
    let Some(prev) = idx.checked_sub(1).map(|i| segments[i]) else {
        return 0;
    };
    if src_pos >= prev.src.end() {
        prev.norm_start + prev.norm_len
    } else if prev.norm_len == prev.src.len() {
        prev.norm_start + (src_pos - prev.src.start())
    } else {
        prev.norm_start + prev.norm_len
    }
}

fn push_segmented_ranges(
    segments: &[MappedSegment],
    norm_range: Range<usize>,
    out: &mut Vec<TextRange>,
) {
    if segments.is_empty() || norm_range.is_empty() {
        return;
    }
    let first = segments
        .partition_point(|seg| seg.norm_start <= norm_range.start)
        .saturating_sub(1);
    for seg in &segments[first..] {
        if seg.norm_start >= norm_range.end {
            break;
        }
        let seg_norm_end = seg.norm_start + seg.norm_len;
        let overlap_start = norm_range.start.max(seg.norm_start);
        let overlap_end = norm_range.end.min(seg_norm_end);
        if overlap_start < overlap_end {
            if seg.norm_len == seg.src.len() {
                let raw_start = seg.src.start() + (overlap_start - seg.norm_start);
                let raw_end = seg.src.start() + (overlap_end - seg.norm_start);
                out.push(TextRange::new(raw_start, raw_end));
            } else {
                out.push(seg.src);
            }
        }
    }
}
