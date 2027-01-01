use std::iter::Peekable;
use std::ops::Range;

use unicode_segmentation::GraphemeIndices;
use unicode_segmentation::UnicodeSegmentation;

use super::BreakKind;
use super::Glyph;
use super::GlyphText;
use super::LineGlyph;
use super::details::PlannedDetailsSpan;
use super::has_match;
use super::image::PlannedBlockImage;
use super::image::PlannedInlineImage;
use super::image::build_inline_item;
use super::is_breakable_whitespace;
use super::printable;
use super::table;
use super::width::measure_glyph;
use crate::markdown::Format;
use crate::markdown::FormatText;
use crate::markdown::Formats;
use crate::markdown::HiddenLine;
use crate::markdown::HiddenLineKind;
use crate::markdown::HtmlAlign;
use crate::markdown::Visibility;
use crate::selection::Selection;

/// One physical source line inside a layout window (extending across any
/// embedded newline inside a multiline inline image so the image remains a
/// single inline item).
pub(super) struct SourceLine<'a> {
    /// Source byte range of the line content (excluding any trailing `\r\n` or
    /// `\n`).
    pub(super) content: Range<usize>,
    /// Exact source byte range of the trailing `\r\n` or `\n`, or `None` at
    /// EOF.
    pub(super) newline: Option<Range<usize>>,
    /// Window slice corresponding to `content`.
    pub(super) text: &'a str,
    /// Planned inline images whose source ranges start inside `content`.
    pub(super) inline_images: Vec<PlannedInlineImage>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum WideBlockKind {
    CodeBlock { index: usize, range: Range<usize> },
    DisplayMath { index: usize },
    FallbackTable,
}

/// Disjoint, typed layout block produced by Stage 1 partitioning of a viewport
/// window. Each variant owns its exact source range and lays out independently
/// without leaking prose behavior into fallback tables, code blocks, or
/// collapsed previews.
pub(super) enum LayoutBlock<'a> {
    /// Preview-only `<details>` twisty row inserted before an expanded
    /// single-line `<details>` block without consuming source bytes.
    DetailsPreview { offset: usize, row: super::Row<'a> },
    /// Collapsed `<details>` block, header, or footer row replacing its source
    /// byte range (and optional trailing newline).
    Details {
        range: Range<usize>,
        row: super::Row<'a>,
        newline: Option<Range<usize>>,
    },
    /// Hidden physical line (such as a collapsed Setext heading underline or
    /// standalone HTML container tag) that produces no visual rows.
    HiddenLine {
        range: Range<usize>,
        kind: HiddenLineKind,
        ends_with_newline: bool,
        at_eof: bool,
    },
    /// GFM table successfully reflowed by `table::reflow`.
    ReflowedTable {
        range: Range<usize>,
        table: table::Table<'a>,
        newline: Option<Range<usize>>,
    },
    /// Collapsed block image or display math preview replacing its source
    /// lines.
    CollapsedBlockImage {
        line_range: Range<usize>,
        align: Option<HtmlAlign>,
        rows: Vec<super::Row<'a>>,
        newline: Option<Range<usize>>,
    },
    /// Revealed block image or display math: editable prose source lines
    /// followed immediately by its live preview rows.
    RevealedBlockImage {
        line_range: Range<usize>,
        align: Option<HtmlAlign>,
        lines: Vec<SourceLine<'a>>,
        preview_rows: Vec<super::Row<'a>>,
    },
    /// Multi-line wide source block (code block, plain-text display math, or a
    /// table that fell back from reflow) laid out at full terminal width and
    /// centered as one unit in centered prose mode.
    WideBlock {
        kind: WideBlockKind,
        lines: Vec<SourceLine<'a>>,
    },
    /// Standard prose line wrapped to the prose column width.
    ProseLine(SourceLine<'a>),
}

/// Read-only parameters used by [`partition_blocks`] when deciding whether a
/// table reflows or falls back to a wide source block.
pub(super) struct TableReflowInput<'a> {
    pub(super) formats: &'a Formats,
    pub(super) selection: Selection,
    pub(super) window_matches: &'a [Range<usize>],
    pub(super) misspellings: &'a [Range<usize>],
    pub(super) active_match: Option<&'a Range<usize>>,
    pub(super) full_limit: u16,
    pub(super) explicit_width: bool,
}

/// Stage 1: partitions `text` (covering `window`) into an ordered list of
/// disjoint [`LayoutBlock`]s so Stage 2 can lay out each block kind with its
/// own dedicated function.
#[allow(clippy::too_many_arguments)]
pub(super) fn partition_blocks<'a>(
    text: &'a str,
    window: Range<usize>,
    tables: Vec<Range<usize>>,
    code_blocks: &[Range<usize>],
    plain_display_math: &[Range<usize>],
    hidden_lines: Vec<HiddenLine>,
    details_spans: Vec<PlannedDetailsSpan<'a>>,
    block_images: Vec<PlannedBlockImage<'a>>,
    inline_images: Vec<PlannedInlineImage>,
    table_input: &TableReflowInput<'_>,
) -> Vec<LayoutBlock<'a>> {
    let mut blocks: Vec<LayoutBlock<'a>> = Vec::new();
    let mut details_iter = details_spans.into_iter().peekable();
    let mut hidden_iter = hidden_lines.into_iter().peekable();
    let mut tables_iter = tables.into_iter().peekable();
    let mut block_images = block_images;
    block_images.retain(|b| !b.rows.is_empty());
    let mut block_img_iter = block_images.into_iter().peekable();
    let mut inline_img_iter = inline_images.into_iter().peekable();

    let mut pos = window.start;
    let mut need_trailing_empty_line = true;

    while pos < window.end {
        while hidden_iter.next_if(|h| h.range.start < pos).is_some() {}
        while details_iter
            .next_if(|span| span.range.start < pos)
            .is_some()
        {}
        while let Some(span) =
            details_iter.next_if(|span| span.preview_only && span.range.start == pos)
        {
            blocks.push(LayoutBlock::DetailsPreview {
                offset: span.range.start,
                row: span.row,
            });
        }
        if let Some(span) =
            details_iter.next_if(|span| !span.preview_only && span.range.start == pos)
        {
            let end = span.range.end.min(window.end);
            let newline = next_line_ending_at(text, window.start, end);
            pos = newline.as_ref().map_or(end, |nl| nl.end);
            need_trailing_empty_line = newline.is_some();
            blocks.push(LayoutBlock::Details {
                range: span.range,
                row: span.row,
                newline,
            });
            continue;
        }
        if let Some(hidden) = hidden_iter.next_if(|h| h.range.start == pos) {
            let end = hidden.range.end.min(window.end);
            let slice = &text[hidden.range.start - window.start..end - window.start];
            let ends_with_newline = slice.ends_with('\n');
            let at_eof = end >= window.end;
            pos = end;
            need_trailing_empty_line = ends_with_newline;
            blocks.push(LayoutBlock::HiddenLine {
                range: hidden.range.start..end,
                kind: hidden.kind,
                ends_with_newline,
                at_eof,
            });
            continue;
        }
        while tables_iter.next_if(|r| r.start < pos).is_some() {}
        if let Some(range) = tables_iter.next_if(|r| r.start == pos) {
            let table_end = range.end.min(window.end);
            if let Some(reflowed) = table::reflow(
                &text[range.start - window.start..table_end - window.start],
                range.start,
                table_input.formats,
                table_input.selection,
                table_input.window_matches,
                table_input.misspellings,
                table_input.active_match,
                table_input.full_limit,
                table_input.explicit_width,
            ) {
                let newline = next_line_ending_at(text, window.start, table_end);
                pos = newline.as_ref().map_or(table_end, |nl| nl.end);
                need_trailing_empty_line = newline.is_some();
                blocks.push(LayoutBlock::ReflowedTable {
                    range: range.start..table_end,
                    table: reflowed,
                    newline,
                });
                continue;
            }
            // Keep fallback table source grouped at full terminal width instead
            // of wrapping it into the narrower prose column.
            let mut lines = Vec::new();
            loop {
                let stop_at = next_planned_block_start(
                    &mut details_iter,
                    &mut hidden_iter,
                    &mut tables_iter,
                    &mut block_img_iter,
                    pos,
                    window.end,
                );
                let (line, next_pos) =
                    read_source_line(text, window.start, pos, stop_at, &mut inline_img_iter);
                let done = line.content.end >= table_end || next_pos >= window.end;
                need_trailing_empty_line = line.newline.is_some();
                pos = next_pos;
                lines.push(line);
                if done {
                    break;
                }
            }
            blocks.push(LayoutBlock::WideBlock {
                kind: WideBlockKind::FallbackTable,
                lines,
            });
            continue;
        }
        while block_img_iter
            .next_if(|b| b.line_range.start < pos)
            .is_some()
        {}
        if let Some(block) = block_img_iter.next_if(|b| b.line_range.start == pos)
            && !block.rows.is_empty()
        {
            let img_end = block.line_range.end.min(window.end);
            if !block.revealed {
                let newline = next_line_ending_at(text, window.start, img_end);
                pos = newline.as_ref().map_or(img_end, |nl| nl.end);
                need_trailing_empty_line = newline.is_some();
                blocks.push(LayoutBlock::CollapsedBlockImage {
                    line_range: block.line_range,
                    align: block.align,
                    rows: block.rows,
                    newline,
                });
                continue;
            }
            let mut lines = Vec::new();
            loop {
                let stop_at = next_planned_block_start(
                    &mut details_iter,
                    &mut hidden_iter,
                    &mut tables_iter,
                    &mut block_img_iter,
                    pos,
                    window.end,
                );
                let (line, next_pos) =
                    read_source_line(text, window.start, pos, stop_at, &mut inline_img_iter);
                let done = line.content.end >= img_end || next_pos >= window.end;
                need_trailing_empty_line = line.newline.is_some();
                pos = next_pos;
                lines.push(line);
                if done {
                    break;
                }
            }
            blocks.push(LayoutBlock::RevealedBlockImage {
                line_range: block.line_range,
                align: block.align,
                lines,
                preview_rows: block.rows,
            });
            continue;
        }

        let stop_at = next_planned_block_start(
            &mut details_iter,
            &mut hidden_iter,
            &mut tables_iter,
            &mut block_img_iter,
            pos,
            window.end,
        );
        let (line, next_pos) =
            read_source_line(text, window.start, pos, stop_at, &mut inline_img_iter);
        need_trailing_empty_line = line.newline.is_some();
        pos = next_pos;
        push_source_line(&mut blocks, line, code_blocks, plain_display_math);
    }

    if need_trailing_empty_line {
        let trailing = SourceLine {
            content: window.end..window.end,
            newline: None,
            text: "",
            inline_images: Vec::new(),
        };
        push_source_line(&mut blocks, trailing, code_blocks, plain_display_math);
    }

    blocks
}

fn push_source_line<'a>(
    blocks: &mut Vec<LayoutBlock<'a>>,
    line: SourceLine<'a>,
    code_blocks: &[Range<usize>],
    plain_display_math: &[Range<usize>],
) {
    let offset = line.content.start;
    let wide_kind = range_index(code_blocks, offset)
        .map(|index| WideBlockKind::CodeBlock {
            index,
            range: code_blocks[index].clone(),
        })
        .or_else(|| {
            range_index(plain_display_math, offset)
                .map(|index| WideBlockKind::DisplayMath { index })
        });
    if let Some(kind) = wide_kind {
        if let Some(LayoutBlock::WideBlock {
            kind: prev_kind,
            lines,
        }) = blocks.last_mut()
            && *prev_kind == kind
        {
            lines.push(line);
            return;
        }
        blocks.push(LayoutBlock::WideBlock {
            kind,
            lines: vec![line],
        });
    } else {
        blocks.push(LayoutBlock::ProseLine(line));
    }
}

fn range_index(
    ranges: &[Range<usize>],
    offset: usize,
) -> Option<usize> {
    let idx = ranges.partition_point(|r| r.end < offset);
    ranges
        .get(idx)
        .filter(|r| r.start <= offset && offset <= r.end)
        .map(|_| idx)
}

fn next_line_ending_at(
    text: &str,
    window_start: usize,
    offset: usize,
) -> Option<Range<usize>> {
    let rel = offset.checked_sub(window_start)?;
    let bytes = text.as_bytes();
    match bytes.get(rel) {
        Some(b'\r') if bytes.get(rel + 1) == Some(&b'\n') => Some(offset..offset + 2),
        Some(b'\n' | b'\r') => Some(offset..offset + 1),
        _ => None,
    }
}

fn next_planned_block_start(
    details_iter: &mut Peekable<std::vec::IntoIter<PlannedDetailsSpan<'_>>>,
    hidden_iter: &mut Peekable<std::vec::IntoIter<HiddenLine>>,
    tables_iter: &mut Peekable<std::vec::IntoIter<Range<usize>>>,
    block_img_iter: &mut Peekable<std::vec::IntoIter<PlannedBlockImage<'_>>>,
    pos: usize,
    window_end: usize,
) -> usize {
    let mut stop = window_end;
    if let Some(span) = details_iter.peek()
        && span.range.start > pos
    {
        stop = stop.min(span.range.start);
    }
    if let Some(hidden) = hidden_iter.peek()
        && hidden.range.start > pos
    {
        stop = stop.min(hidden.range.start);
    }
    if let Some(table) = tables_iter.peek()
        && table.start > pos
    {
        stop = stop.min(table.start);
    }
    if let Some(img) = block_img_iter.peek()
        && img.line_range.start > pos
    {
        stop = stop.min(img.line_range.start);
    }
    stop
}

fn read_source_line<'a>(
    text: &'a str,
    window_start: usize,
    pos: usize,
    stop_at: usize,
    inline_images: &mut Peekable<std::vec::IntoIter<PlannedInlineImage>>,
) -> (SourceLine<'a>, usize) {
    let window_end = window_start + text.len();
    let bytes = text.as_bytes();
    while inline_images.next_if(|img| img.range.start < pos).is_some() {}
    let mut line_inlines = Vec::new();
    let mut scan_from = pos;
    let mut limit = stop_at.min(window_end);

    let (content_end, newline, next_pos) = loop {
        let rel = scan_from - window_start;
        let limit_rel = limit - window_start;
        let found = bytes[rel..limit_rel].iter().position(|&b| b == b'\n');
        let (candidate_end, candidate_nl, candidate_next) = match found {
            Some(nl_off) => {
                let nl_rel = rel + nl_off;
                let nl_start_rel = if nl_rel > pos - window_start && bytes[nl_rel - 1] == b'\r' {
                    nl_rel - 1
                } else {
                    nl_rel
                };
                let nl_start = window_start + nl_start_rel;
                let nl_end = window_start + nl_rel + 1;
                (nl_start, Some(nl_start..nl_end), nl_end)
            }
            None => (limit, None, limit),
        };

        // Keep any multiline inline image (whose source spans an embedded `\n`)
        // on the same logical line so Stage 2 emits it as one inline item.
        let mut extended_to: Option<usize> = None;
        while let Some(img) = inline_images.next_if(|img| img.range.start < candidate_end) {
            if img.range.end > candidate_end {
                extended_to = Some(
                    extended_to
                        .map_or(img.range.end, |prev| prev.max(img.range.end))
                        .min(window_end),
                );
            }
            line_inlines.push(img);
        }

        if let Some(ext) = extended_to {
            scan_from = ext;
            limit = limit.max(ext);
            continue;
        }
        break (candidate_end, candidate_nl, candidate_next);
    };

    let line = SourceLine {
        content: pos..content_end,
        newline,
        text: &text[pos - window_start..content_end - window_start],
        inline_images: line_inlines,
    };
    (line, next_pos)
}

/// Typed inline item produced by [`LineTokenizer`] before soft word-wrapping.
pub(super) enum InlineItem<'a> {
    /// Visible glyph (text, entity, replacement symbol, list digit, or inline
    /// image badge/slice).
    Glyph(LineGlyph<'a>),
    /// Horizontal rule expanding across the remaining cells on the current row.
    Rule {
        offset: usize,
        end_offset: usize,
        format: Format,
        is_caret: bool,
        selected: bool,
        matched: bool,
    },
    /// Mid-line HTML `<br>` that forces a visual row break without a physical
    /// newline.
    LineBreak {
        offset: usize,
        end_offset: usize,
        is_caret: bool,
        selected: bool,
        matched: bool,
    },
    /// Hidden delimiter or trailing hard-break byte span.
    Hidden {
        offset: usize,
        end_offset: usize,
        visibility: Visibility,
        is_caret: bool,
        hard_break_matched: bool,
    },
}

#[derive(Clone, Copy)]
struct PendingDigits {
    buf: [u8; 20],
    len: u8,
    pos: u8,
    offset: usize,
    end_offset: usize,
    format: Format,
    selected: bool,
    matched: bool,
    is_caret: bool,
}

/// Streaming O(1)-memory tokenizer turning a single [`SourceLine`] into typed
/// [`InlineItem`]s for `LineWrapper`.
pub(super) struct LineTokenizer<'a, 'b> {
    content_start: usize,
    input: Peekable<GraphemeIndices<'a>>,
    inline_images: Peekable<std::vec::IntoIter<PlannedInlineImage>>,
    pending_digits: Option<PendingDigits>,
    formats: &'b Formats,
    cursor: usize,
    selected: &'b Range<usize>,
    window_matches: &'b [Range<usize>],
    misspellings: &'b [Range<usize>],
    line_limit: u16,
    scale: u16,
    explicit_width: bool,
    allow_line_breaks: bool,
    literal_break_until: usize,
}

impl<'a, 'b> LineTokenizer<'a, 'b> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        line: SourceLine<'a>,
        formats: &'b Formats,
        cursor: usize,
        selected: &'b Range<usize>,
        window_matches: &'b [Range<usize>],
        misspellings: &'b [Range<usize>],
        line_limit: u16,
        scale: u16,
        explicit_width: bool,
        allow_line_breaks: bool,
    ) -> Self {
        Self {
            content_start: line.content.start,
            input: line.text.grapheme_indices(true).peekable(),
            inline_images: line.inline_images.into_iter().peekable(),
            pending_digits: None,
            formats,
            cursor,
            selected,
            window_matches,
            misspellings,
            line_limit,
            scale,
            explicit_width,
            allow_line_breaks,
            literal_break_until: 0,
        }
    }

    fn next_digit_glyph(&mut self) -> Option<InlineItem<'a>> {
        let state = self.pending_digits.as_mut()?;
        let position = state.pos;
        let digit = usize::from(state.buf[usize::from(position)] - b'0');
        state.pos += 1;
        let mut text = GlyphText::Borrowed(&"0123456789"[digit..=digit]);
        let cells = self.scale;
        if cells > self.line_limit {
            text = GlyphText::Borrowed("?");
        }
        let item = LineGlyph {
            glyph: Glyph {
                text,
                x: 0,
                width: cells,
                explicit_width: None,
                offset: state.offset,
                source_end: state.end_offset,
                modifiers: state.format.modifiers,
                script: None,
                foreground: state.format.foreground,
                background: state.format.background,
                underline_color: state.format.underline_color,
                selected: state.selected,
                matched: state.matched,
                misspelled: false,
            },
            end_offset: state.end_offset,
            cells,
            is_caret: state.is_caret && position == 0,
            is_replacement: true,
            break_kind: BreakKind::None,
            inline_image: None,
        };
        if state.pos >= state.len {
            self.pending_digits = None;
        }
        Some(InlineItem::Glyph(item))
    }
}

impl<'a> Iterator for LineTokenizer<'a, '_> {
    type Item = InlineItem<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(digit) = self.next_digit_glyph() {
            return Some(digit);
        }
        let (rel_i, raw) = self.input.next()?;
        let i = self.content_start + rel_i;
        let end_offset = i + raw.len();

        while self
            .inline_images
            .next_if(|img| img.range.start < i)
            .is_some()
        {}
        if let Some(inline) = self.inline_images.next_if(|img| img.range.start == i) {
            // Keep end_offset on the full consumed grapheme boundary so
            // trailing combining marks are never split by wraps or End/Home.
            let mut consumed_end = end_offset;
            while let Some((off, seg)) = self
                .input
                .next_if(|(offset, _)| self.content_start + *offset < inline.range.end)
            {
                consumed_end = self.content_start + off + seg.len();
            }
            return Some(InlineItem::Glyph(build_inline_item(
                &inline,
                consumed_end,
                self.cursor,
                self.line_limit,
            )));
        }

        let format = self.formats[i];
        let literal_break = i < self.literal_break_until;
        if format.is_hidden() && !literal_break {
            let hard_break_matched = format.visibility == Visibility::HiddenHardBreak
                && has_match(self.window_matches, i..end_offset);
            return Some(InlineItem::Hidden {
                offset: i,
                end_offset,
                visibility: format.visibility,
                is_caret: self.cursor == i,
                hard_break_matched,
            });
        }

        match format.text {
            FormatText::LineBreak(source_len) if self.allow_line_breaks => {
                let break_end = i + usize::from(source_len);
                let mut consumed = end_offset;
                while let Some((off, seg)) = self
                    .input
                    .next_if(|(offset, _)| self.content_start + *offset < break_end)
                {
                    consumed = self.content_start + off + seg.len();
                }
                return Some(InlineItem::LineBreak {
                    offset: i,
                    end_offset: consumed,
                    is_caret: self.cursor == i,
                    selected: self.selected.start < consumed && i < self.selected.end,
                    matched: has_match(self.window_matches, i..consumed),
                });
            }
            FormatText::LineBreak(source_len) => {
                self.literal_break_until =
                    self.literal_break_until.max(i + usize::from(source_len));
            }
            FormatText::Rule => {
                return Some(InlineItem::Rule {
                    offset: i,
                    end_offset,
                    format,
                    is_caret: self.cursor == i,
                    selected: self.selected.contains(&i),
                    matched: has_match(self.window_matches, i..end_offset),
                });
            }
            FormatText::ListNumber(n) => {
                let mut buf = [0u8; 20];
                let mut len = 0usize;
                let mut value = n;
                if value == 0 {
                    buf[0] = b'0';
                    len = 1;
                } else {
                    while value > 0 {
                        buf[len] = b'0' + (value % 10) as u8;
                        value /= 10;
                        len += 1;
                    }
                    buf[..len].reverse();
                }
                self.pending_digits = Some(PendingDigits {
                    buf,
                    len: len as u8,
                    pos: 0,
                    offset: i,
                    end_offset,
                    format,
                    selected: self.selected.contains(&i),
                    matched: has_match(self.window_matches, i..end_offset),
                    is_caret: self.cursor == i,
                });
                return self.next_digit_glyph();
            }
            _ => {}
        }

        let (glyph_offset, glyph_text, consumed_end, match_range, is_source_text) =
            match format.text {
                FormatText::Source | FormatText::LineBreak(_) => (
                    i,
                    GlyphText::Borrowed(printable(raw)),
                    end_offset,
                    i..end_offset,
                    true,
                ),
                FormatText::Escaped { prefix_len } => {
                    let escape_start = i.saturating_sub(usize::from(prefix_len));
                    (
                        escape_start,
                        GlyphText::Borrowed(printable(raw)),
                        end_offset,
                        escape_start..end_offset,
                        true,
                    )
                }
                FormatText::Static(s) => (
                    i,
                    GlyphText::Borrowed(printable(s)),
                    end_offset,
                    i..end_offset,
                    false,
                ),
                FormatText::Entity(entity) => {
                    let entity_end = i + usize::from(entity.source_len);
                    let mut consumed = end_offset;
                    while let Some((off, seg)) = self
                        .input
                        .next_if(|(offset, _)| self.content_start + *offset < entity_end)
                    {
                        consumed = self.content_start + off + seg.len();
                    }
                    (
                        i,
                        GlyphText::Inline(entity.text),
                        consumed,
                        i..consumed,
                        true,
                    )
                }
                FormatText::Rule | FormatText::ListNumber(_) => {
                    unreachable!()
                }
            };

        let mut text = glyph_text;
        let measured = measure_glyph(text.as_str(), self.explicit_width);
        let mut explicit_width = measured.explicit_width;
        let mut cells = u16::from(measured.base_width) * self.scale;
        if cells > self.line_limit {
            text = GlyphText::Borrowed("?");
            explicit_width = None;
            cells = self.scale;
        }
        let break_kind = if is_source_text {
            let source_raw = if matches!(format.text, FormatText::Entity(_)) {
                text.as_str()
            } else {
                raw
            };
            break_kind_for(source_raw, text.as_str())
        } else {
            BreakKind::None
        };
        Some(InlineItem::Glyph(LineGlyph {
            glyph: Glyph {
                text,
                x: 0,
                width: cells,
                explicit_width,
                offset: glyph_offset,
                source_end: consumed_end,
                modifiers: format.modifiers,
                script: is_source_text.then_some(format.script).flatten(),
                foreground: format.foreground,
                background: format.background,
                underline_color: format.underline_color,
                selected: self.selected.start < consumed_end && glyph_offset < self.selected.end,
                matched: has_match(self.window_matches, match_range),
                misspelled: is_source_text
                    && has_match(self.misspellings, glyph_offset..consumed_end),
            },
            end_offset: consumed_end,
            cells,
            is_caret: self.cursor == glyph_offset,
            is_replacement: matches!(format.text, FormatText::Static(_)),
            break_kind,
            inline_image: None,
        }))
    }
}

fn break_kind_for(
    raw: &str,
    symbol: &str,
) -> BreakKind {
    if raw == " " {
        BreakKind::Space
    } else if raw == "\t" || (symbol == raw && is_breakable_whitespace(raw)) {
        BreakKind::Whitespace
    } else {
        BreakKind::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::images::FallbackImage;
    use crate::images::FallbackKind;
    use crate::images::PlannedDisplay;
    use crate::markdown::SyntaxCache;
    use crate::markdown::parse;

    fn table_input_for<'a>(
        formats: &'a Formats,
        full_limit: u16,
    ) -> TableReflowInput<'a> {
        TableReflowInput {
            formats,
            selection: Selection::at(0),
            window_matches: &[],
            misspellings: &[],
            active_match: None,
            full_limit,
            explicit_width: false,
        }
    }

    #[test]
    fn partitions_empty_code_fallback_tables_hidden_lines_and_multiline_inline_images() {
        // Empty input produces one trailing empty prose line.
        let empty_md = parse("", &mut SyntaxCache::default()).formats("", 0..0, 0, None);
        let empty_blocks = partition_blocks(
            "",
            0..0,
            Vec::new(),
            &[],
            &[],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            &table_input_for(&empty_md.formats, 80),
        );
        assert_eq!(empty_blocks.len(), 1);
        assert!(matches!(
            &empty_blocks[0],
            LayoutBlock::ProseLine(l) if l.content == (0..0) && l.newline.is_none()
        ));

        // A fenced code block groups its lines into WideBlock::CodeBlock, and
        // a table too narrow to reflow falls back to WideBlock::FallbackTable
        // while a wide-enough limit yields LayoutBlock::ReflowedTable.
        let src = "```\ncode\n```\n| aaaa | bbbb |\n| ---- | ---- |\n| 1111 | 2222 |\n";
        let md =
            parse(src, &mut SyntaxCache::default()).formats(src, 0..src.len(), src.len(), None);
        let blocks = partition_blocks(
            src,
            0..src.len(),
            md.tables.clone(),
            &md.code_blocks,
            &[],
            md.hidden_lines.clone(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            &table_input_for(&md.formats, 4),
        );
        assert!(matches!(
            &blocks[0],
            LayoutBlock::WideBlock {
                kind: WideBlockKind::CodeBlock { .. },
                lines,
            } if lines.len() == 3
        ));
        assert!(matches!(
            &blocks[1],
            LayoutBlock::WideBlock {
                kind: WideBlockKind::FallbackTable,
                lines,
            } if lines.len() == 3
        ));
        assert!(matches!(
            &blocks[2],
            LayoutBlock::ProseLine(l) if l.content == (src.len()..src.len()) && l.newline.is_none()
        ));

        let wide_blocks = partition_blocks(
            src,
            0..src.len(),
            md.tables,
            &md.code_blocks,
            &[],
            md.hidden_lines,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            &table_input_for(&md.formats, 40),
        );
        assert!(matches!(&wide_blocks[1], LayoutBlock::ReflowedTable { .. }));

        // Multiline inline image spanning a newline at EOF (without a trailing
        // newline) stays on one logical SourceLine.
        let img_eof = "hi ![a\nb](x.png)";
        let img_start = img_eof.find("![").unwrap();
        let img_md =
            parse(img_eof, &mut SyntaxCache::default()).formats(img_eof, 0..img_eof.len(), 0, None);
        let inline_img = PlannedInlineImage {
            range: img_start..img_eof.len(),
            display: PlannedDisplay::Fallback(FallbackImage {
                label: "[img]".into(),
                kind: FallbackKind::Missing,
                open_target: None,
            }),
            decode_key: None,
            align: None,
            selected: false,
            matched: false,
        };
        let img_blocks = partition_blocks(
            img_eof,
            0..img_eof.len(),
            Vec::new(),
            &[],
            &[],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            vec![inline_img],
            &table_input_for(&img_md.formats, 80),
        );
        assert_eq!(img_blocks.len(), 1);
        assert!(matches!(
            &img_blocks[0],
            LayoutBlock::ProseLine(l)
                if l.content == (0..img_eof.len())
                    && l.newline.is_none()
                    && l.inline_images.len() == 1
        ));

        // Hidden Setext underline at EOF without a trailing newline does not
        // emit an extra trailing empty prose line.
        let setext = "top\n\nTitle\n===";
        let s_md =
            parse(setext, &mut SyntaxCache::default()).formats(setext, 0..setext.len(), 0, None);
        let s_blocks = partition_blocks(
            setext,
            0..setext.len(),
            Vec::new(),
            &[],
            &[],
            s_md.hidden_lines,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            &table_input_for(&s_md.formats, 80),
        );
        assert_eq!(s_blocks.len(), 4);
        assert!(matches!(&s_blocks[2], LayoutBlock::ProseLine(_)));
        assert!(matches!(
            &s_blocks[3],
            LayoutBlock::HiddenLine {
                ends_with_newline: false,
                at_eof: true,
                ..
            }
        ));

        // Planned details blocks separated by standalone CR line endings must
        // not be swallowed by preceding prose lines, and the trailing CR
        // separator after a details block must be consumed rather than
        // rendered as `?` or a spurious row.
        let cr_details = "intro\r\r<details>\r<summary>X</summary>\rbody\r</details>\rtail";
        let preview = crate::markdown::test_tree(cr_details);
        let view = crate::layout::View {
            width: 80,
            height: 10,
            kitty: false,
            explicit_width: false,
            prose: crate::layout::ProseMode::FullWidth,
        };
        let rope = crop::Rope::from(cr_details);
        let window = view.window(&rope, &preview, 0);
        let page = view.page(&window, &preview, Selection::at(0), Default::default());
        assert_eq!(page.rows.len(), 3);
        assert!(page.rows[1].details_row.is_some());
        assert_eq!(crate::layout::row_texts(&page), vec!["intro??", "", "tail"]);

        let adj_cr_details = concat!(
            "<details>\r<summary>A</summary>\rbody1\r</details>\r",
            "<details>\r<summary>B</summary>\rbody2\r</details>",
        );
        let adj_prev = crate::markdown::test_tree(adj_cr_details);
        let adj_rope = crop::Rope::from(adj_cr_details);
        let adj_win = view.window(&adj_rope, &adj_prev, 0);
        let adj_page = view.page(&adj_win, &adj_prev, Selection::at(0), Default::default());
        assert_eq!(adj_page.rows.len(), 2);
        assert!(adj_page.rows.iter().all(|r| r.details_row.is_some()));
    }

    #[test]
    fn line_tokenizer_streams_multi_digit_numbers_hidden_spans_rules_and_entities() {
        let src = "12. **a** &mdash;\n---\n";
        let md =
            parse(src, &mut SyntaxCache::default()).formats(src, 0..src.len(), src.len(), None);
        let nl = src.find('\n').unwrap();
        let line0 = SourceLine {
            content: 0..nl,
            newline: Some(nl..nl + 1),
            text: &src[..nl],
            inline_images: Vec::new(),
        };
        let items0: Vec<InlineItem<'_>> = LineTokenizer::new(
            line0,
            &md.formats,
            src.len(),
            &(src.len()..src.len()),
            &[],
            &[],
            80,
            1,
            false,
            true,
        )
        .collect();
        let rendered: String = items0
            .iter()
            .filter_map(|it| match it {
                InlineItem::Glyph(g) => Some(g.glyph.text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(rendered, "12. a \u{2014}");
        assert!(
            items0
                .iter()
                .any(|it| matches!(it, InlineItem::Hidden { .. }))
        );

        let line1_start = nl + 1;
        let line1_end = src.len() - 1;
        let line1 = SourceLine {
            content: line1_start..line1_end,
            newline: Some(line1_end..src.len()),
            text: &src[line1_start..line1_end],
            inline_images: Vec::new(),
        };
        let items1: Vec<InlineItem<'_>> = LineTokenizer::new(
            line1,
            &md.formats,
            src.len(),
            &(src.len()..src.len()),
            &[],
            &[],
            80,
            1,
            false,
            true,
        )
        .collect();
        assert!(
            items1
                .iter()
                .any(|it| matches!(it, InlineItem::Rule { .. }))
        );
    }
}
