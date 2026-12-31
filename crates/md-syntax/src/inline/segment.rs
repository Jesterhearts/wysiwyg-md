use std::borrow::Cow;

use crate::ast::TextLine;
use crate::doc_tree::green::InlineNodeKind;
use crate::span::TextRange;
use crate::text::unescape_and_decode;

/// One contiguous source slice inside a logical inline buffer.
#[derive(Clone, Copy)]
struct LineSeg {
    buf_start: usize,
    virtual_spaces: usize,
    src_start: usize,
    src_len: usize,
    /// True when this table-cell segment begins at a `|` whose preceding `\`
    /// (at `src_start - 1`) was stripped per GFM Section 4.10.
    escaped_pipe_before: bool,
}

/// Logical inline input buffer constructed from paragraph/heading `TextLine`s
/// or a single GFM table cell `TextRange`, with O(1)/O(log S) source offset
/// mapping.
///
/// For GFM table cells containing `\|`, table pipe escapes are unescaped once
/// upfront while retaining exact segment boundaries so every inline construct
/// sees the logical cell text and plain `Text` spans remain exact source
/// substrings.
pub(crate) struct SegmentInput<'a> {
    source: &'a str,
    buf: Cow<'a, str>,
    lines: Vec<LineSeg>,
    in_table_cell: bool,
    has_escaped_pipes: bool,
}

impl<'a> SegmentInput<'a> {
    /// Builds an inline buffer from paragraph or heading lines.
    pub(crate) fn from_lines(
        source: &'a str,
        text_lines: &[TextLine],
    ) -> Self {
        if text_lines.is_empty() {
            return Self {
                source,
                buf: Cow::Borrowed(""),
                lines: Vec::new(),
                in_table_cell: false,
                has_escaped_pipes: false,
            };
        }
        if text_lines.len() == 1 && text_lines[0].synthesized_spaces == 0 {
            let r = text_lines[0].range;
            return Self {
                source,
                buf: Cow::Borrowed(r.slice(source)),
                lines: vec![LineSeg {
                    buf_start: 0,
                    virtual_spaces: 0,
                    src_start: r.start(),
                    src_len: r.len(),
                    escaped_pipe_before: false,
                }],
                in_table_cell: false,
                has_escaped_pipes: false,
            };
        }

        let total_len: usize = text_lines
            .iter()
            .map(|l| l.synthesized_spaces + l.range.len())
            .sum::<usize>()
            + text_lines.len().saturating_sub(1);
        let mut buf = String::with_capacity(total_len);
        let mut lines = Vec::with_capacity(text_lines.len());
        for (idx, &line) in text_lines.iter().enumerate() {
            if idx > 0 {
                buf.push('\n');
            }
            lines.push(LineSeg {
                buf_start: buf.len(),
                virtual_spaces: line.synthesized_spaces,
                src_start: line.range.start(),
                src_len: line.range.len(),
                escaped_pipe_before: false,
            });
            for _ in 0..line.synthesized_spaces {
                buf.push(' ');
            }
            buf.push_str(line.range.slice(source));
        }
        Self {
            source,
            buf: Cow::Owned(buf),
            lines,
            in_table_cell: false,
            has_escaped_pipes: false,
        }
    }

    /// Builds an inline buffer from a single GFM table cell content range,
    /// normalizing `\|` to `|` once upfront per GFM Section 4.10.
    pub(crate) fn from_table_cell(
        source: &'a str,
        content: TextRange,
    ) -> Self {
        if content.is_empty() {
            return Self {
                source,
                buf: Cow::Borrowed(""),
                lines: Vec::new(),
                in_table_cell: true,
                has_escaped_pipes: false,
            };
        }
        let raw = content.slice(source);
        if !raw.contains("\\|") {
            return Self {
                source,
                buf: Cow::Borrowed(raw),
                lines: vec![LineSeg {
                    buf_start: 0,
                    virtual_spaces: 0,
                    src_start: content.start(),
                    src_len: content.len(),
                    escaped_pipe_before: false,
                }],
                in_table_cell: true,
                has_escaped_pipes: false,
            };
        }

        let bytes = raw.as_bytes();
        let base = content.start();
        let mut buf = String::with_capacity(raw.len());
        let mut segs = Vec::new();
        let mut seg_start = 0usize;
        let mut escaped_pipe_before = false;
        let mut i = 0usize;

        while i < bytes.len() {
            if bytes[i] == b'\\' && bytes.get(i + 1) == Some(&b'|') {
                if i > seg_start || escaped_pipe_before {
                    segs.push(LineSeg {
                        buf_start: buf.len(),
                        virtual_spaces: 0,
                        src_start: base + seg_start,
                        src_len: i - seg_start,
                        escaped_pipe_before,
                    });
                    buf.push_str(&raw[seg_start..i]);
                }
                // Skip the `\` byte; the next segment starts at `|`.
                seg_start = i + 1;
                escaped_pipe_before = true;
                i += 2;
                continue;
            }
            i += 1;
        }
        if seg_start < bytes.len() || escaped_pipe_before {
            segs.push(LineSeg {
                buf_start: buf.len(),
                virtual_spaces: 0,
                src_start: base + seg_start,
                src_len: bytes.len() - seg_start,
                escaped_pipe_before,
            });
            buf.push_str(&raw[seg_start..]);
        }

        Self {
            source,
            buf: Cow::Owned(buf),
            lines: segs,
            in_table_cell: true,
            has_escaped_pipes: true,
        }
    }

    pub(crate) fn source(&self) -> &'a str {
        self.source
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.buf
    }

    /// Maps a byte offset inside `self.as_str()` back to the original source
    /// byte offset.
    pub(crate) fn map_offset(
        &self,
        pos: usize,
        is_end: bool,
    ) -> usize {
        if self.lines.is_empty() {
            return self.source.len();
        }
        let idx = if self.lines.len() == 1 {
            0
        } else {
            self.lines
                .partition_point(|seg| seg.buf_start <= pos)
                .saturating_sub(1)
        };
        let seg = self.lines[idx];
        let rel = pos - seg.buf_start;
        if rel < seg.virtual_spaces {
            seg.src_start
        } else if rel < seg.virtual_spaces + seg.src_len {
            let src_rel = rel - seg.virtual_spaces;
            if !is_end && src_rel == 0 && seg.escaped_pipe_before {
                seg.src_start - 1
            } else {
                seg.src_start + src_rel + usize::from(is_end)
            }
        } else if is_end {
            // `pos` points at the synthetic `\n` joining `lines[idx]` and
            // `lines[idx + 1]`. Map the end bound to the end of `lines[idx]`'s
            // newline when contiguous, or to the start of `lines[idx + 1]`.
            if let Some(next) = self.lines.get(idx + 1) {
                let after_line = seg.src_start + seg.src_len;
                let rest = self.source.as_bytes();
                if after_line < next.src_start {
                    if rest.get(after_line) == Some(&b'\r')
                        && rest.get(after_line + 1) == Some(&b'\n')
                    {
                        after_line + 2
                    } else if matches!(rest.get(after_line), Some(b'\n' | b'\r')) {
                        after_line + 1
                    } else {
                        next.src_start
                    }
                } else {
                    after_line
                }
            } else {
                seg.src_start + seg.src_len
            }
        } else {
            seg.src_start + seg.src_len
        }
    }

    /// Maps a half-open byte range `[start, end)` in `self.as_str()` back to
    /// its bounding `TextRange` in the original source.
    pub(crate) fn map_range(
        &self,
        start: usize,
        end: usize,
    ) -> TextRange {
        if start >= end {
            let pos = self.map_offset(start, false);
            return TextRange::empty(pos);
        }
        let src_start = self.map_offset(start, false);
        let src_end = self.map_offset(end - 1, true);
        TextRange::new(src_start, src_end.max(src_start))
    }

    /// Splits a plain text slice `buf[start..end]` into exact lossless
    /// `(TextRange, buf_start, buf_end, InlineNodeKind)` pieces, emitting
    /// `InlineNodeKind::Escape { ch: '|' }` for any table-escaped `\|`
    /// boundary so every `InlineNodeKind::Text` node stays an exact source
    /// substring.
    pub(crate) fn split_text_pieces(
        &self,
        start: usize,
        end: usize,
        out: &mut Vec<(TextRange, usize, usize, InlineNodeKind)>,
    ) {
        if start >= end {
            return;
        }
        if !self.has_escaped_pipes {
            out.push((self.map_range(start, end), start, end, InlineNodeKind::Text));
            return;
        }

        let mut idx = self
            .lines
            .partition_point(|seg| seg.buf_start <= start)
            .saturating_sub(1);
        let mut cursor = start;
        while cursor < end && idx < self.lines.len() {
            let seg = self.lines[idx];
            let seg_end = seg.buf_start + seg.src_len;
            if cursor >= seg_end {
                idx += 1;
                continue;
            }
            if seg.escaped_pipe_before && cursor == seg.buf_start {
                out.push((
                    TextRange::new(seg.src_start - 1, seg.src_start + 1),
                    cursor,
                    cursor + 1,
                    InlineNodeKind::Escape { ch: '|' },
                ));
                cursor += 1;
                if cursor >= seg_end {
                    idx += 1;
                }
                continue;
            }
            let piece_end = end.min(seg_end);
            let rel_start = cursor - seg.buf_start;
            let rel_end = piece_end - seg.buf_start;
            out.push((
                TextRange::new(seg.src_start + rel_start, seg.src_start + rel_end),
                cursor,
                piece_end,
                InlineNodeKind::Text,
            ));
            cursor = piece_end;
            if cursor >= seg_end {
                idx += 1;
            }
        }
    }

    /// Builds lossless leaf children for an autolink slice `buf[start..end]`.
    pub(crate) fn build_autolink_children(
        &self,
        start: usize,
        end: usize,
    ) -> Vec<(TextRange, InlineNodeKind)> {
        let mut pieces = Vec::new();
        self.split_text_pieces(start, end, &mut pieces);
        pieces
            .into_iter()
            .map(|(range, _, _, kind)| (range, kind))
            .collect()
    }

    /// Returns true if `pos` is a synthetic `\n` joining two `TextLine`s.
    pub(crate) fn is_line_break(
        &self,
        pos: usize,
    ) -> bool {
        if self.in_table_cell || self.lines.len() <= 1 {
            return false;
        }
        let idx = self
            .lines
            .partition_point(|seg| seg.buf_start <= pos)
            .saturating_sub(1);
        let seg = self.lines[idx];
        let line_end = seg.buf_start + seg.virtual_spaces + seg.src_len;
        pos == line_end && idx + 1 < self.lines.len()
    }

    /// Decodes an inline link title spanning `title_start..title_end` in
    /// `self.as_str()`, stripping continuation-line indentation (including
    /// partial-tab virtual spaces) so multiline inline titles match link
    /// reference definition titles.
    pub(crate) fn decode_multiline_title(
        &self,
        title_start: usize,
        title_end: usize,
    ) -> String {
        if title_start >= title_end || self.lines.is_empty() {
            return String::new();
        }
        if self.in_table_cell || self.lines.len() == 1 {
            return unescape_and_decode(&self.buf[title_start..title_end]);
        }
        let first_idx = self
            .lines
            .partition_point(|seg| seg.buf_start <= title_start)
            .saturating_sub(1);
        let last_idx = self
            .lines
            .partition_point(|seg| seg.buf_start < title_end)
            .saturating_sub(1);
        if first_idx == last_idx {
            return unescape_and_decode(&self.buf[title_start..title_end]);
        }
        let buf = self.as_str();
        let bytes = buf.as_bytes();
        let mut stripped = String::with_capacity(title_end - title_start);
        for (idx, &seg) in self
            .lines
            .iter()
            .enumerate()
            .take(last_idx + 1)
            .skip(first_idx)
        {
            if idx > first_idx {
                stripped.push('\n');
            }
            let line_end = seg.buf_start + seg.virtual_spaces + seg.src_len;
            let seg_start = if idx == first_idx {
                title_start
            } else {
                let mut s = seg.buf_start + seg.virtual_spaces;
                while s < line_end && matches!(bytes[s], b' ' | b'\t') {
                    s += 1;
                }
                s.min(line_end)
            };
            let seg_end = line_end.min(title_end);
            if seg_start < seg_end {
                stripped.push_str(&buf[seg_start..seg_end]);
            }
            if idx == last_idx && title_end > line_end {
                stripped.push('\n');
            }
        }
        unescape_and_decode(&stripped)
    }
}
