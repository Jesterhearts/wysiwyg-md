//! AST-correspondence caret, selection, and edit-delta mapping across
//! formatting.
//!
//! Architectural rationale:
//! `format_markdown_for_edit` already holds both `original_tree` and
//! `final_tree` after `validate::semantically_equivalent` has proven 1-to-1
//! structural correspondence for all non-`LinkDefinition` blocks. A single flat
//! AST walk collects paired spans (`SpanPair`) covering unchanged blocks,
//! containers, table cells, inline link labels, code lines, and leaf blocks,
//! then reuses that flat slice for both `EditDelta` generation and O(N) caret
//! mapping with zero extra parses and zero duplicated Markdown parsing:
//! - Unchanged blocks (including repeated `<details>` sections, headings, code
//!   blocks, and sibling list items) stay outside all `EditDelta`s.
//! - Carets inside single-line, multiline, or nested `LinkDefinition` blocks
//!   follow their normalized `LabelKey` to the formatted definition.
//! - Carets inside changed spans align via prefix/suffix trimming, single-pass
//!   lexical token matching, and a proportional non-whitespace fallback.
//! - Note: if a single changed leaf paragraph reflows across lines, its delta
//!   covers that paragraph (minus unchanged prefix/suffix) rather than
//!   anchoring individual unchanged interior lines within that same paragraph;
//!   all separate blocks stay anchored outside deltas.
//!
//! Intentional selection preservation contract:
//! - If formatting produces no byte changes, keep the selection untouched.
//! - If the selection covers the entire document (Select All, forward or
//!   backward), preserve Select All and its direction across formatting.
//! - If a non-empty selection lies completely outside all `EditDelta`s (an
//!   unchanged region, such as an untouched paragraph or an unchanged block
//!   that shifted when a reference definition moved), preserve the exact
//!   selected bytes and direction by shifting both endpoints by the cumulative
//!   delta shift before the selection.
//! - If a non-empty selection overlaps any rewritten `EditDelta` (such as added
//!   code fences, added table pipes or padding, reflowed paragraphs, wrapped
//!   container markers, or moved and sorted reference definitions), collapse
//!   the selection to a single caret at the mapped `cursor` endpoint
//!   (`Selection::at(mapped_cursor)`). Preserving arbitrary multi-character
//!   selections across syntactically rewritten blocks risks expanding the
//!   selection over newly generated Markdown syntax so a follow-up edit
//!   destroys it; collapsing overlapping selections keeps behavior simple,
//!   predictable, and safe.

use std::collections::HashMap;
use std::ops::Range;

use md_syntax::CodeBlockKind;
use md_syntax::CodeLines;
use md_syntax::DocumentTree;
use md_syntax::InlineList;
use md_syntax::InlineNodeKind;
use md_syntax::LabelKey;
use md_syntax::SyntaxKind;
use md_syntax::SyntaxNode;
use md_syntax::TextRange;

use crate::editing::EditDelta;
use crate::selection::Selection;

pub(super) struct MapInput<'a> {
    pub old_src: &'a str,
    pub old_shift: usize,
    pub old_tree: &'a DocumentTree,
    pub new_src: &'a str,
    pub new_lf: &'a str,
    pub new_tree: &'a DocumentTree,
    pub has_bom: bool,
    pub newline: &'a str,
}

/// Maps `selection` and computes block-anchored [`EditDelta`]s from
/// `input.old_src` to `input.new_src`.
///
/// Preserves Select All (forward or backward) and non-empty selections in
/// unchanged regions outside all `EditDelta`s. Collapses non-empty selections
/// that overlap any rewritten `EditDelta` to `Selection::at(mapped_cursor)`.
pub(super) fn map_selection_and_deltas(
    input: &MapInput<'_>,
    selection: Selection,
) -> (Selection, Vec<EditDelta>) {
    let clamped_cursor = input
        .old_src
        .floor_char_boundary(selection.cursor.min(input.old_src.len()));
    let clamped_anchor = input
        .old_src
        .floor_char_boundary(selection.anchor.min(input.old_src.len()));

    if input.old_src == input.new_src {
        return (
            Selection {
                anchor: clamped_anchor,
                cursor: clamped_cursor,
                drag_reveal: None,
            },
            Vec::new(),
        );
    }

    let new_map = NewOffsetMap::new(input.new_lf, input.has_bom, input.newline);
    let mut pairs = Vec::new();
    let old_blocks = input.old_tree.root().children();
    let new_blocks = input.new_tree.root().children();
    collect_block_pairs(
        input,
        &new_map,
        &old_blocks,
        &new_blocks,
        input.old_src.len(),
        input.new_src.len(),
        &mut pairs,
    );
    let deltas = compute_block_deltas(input.old_src, input.new_src, &pairs);

    // Explicitly preserve whole-document selections (forward or backward) so
    // moving reference definitions to EOF cannot collapse or reverse Select
    // All.
    if clamped_anchor == 0 && clamped_cursor == input.old_src.len() {
        return (
            Selection {
                anchor: 0,
                cursor: input.new_src.len(),
                drag_reveal: None,
            },
            deltas,
        );
    }
    if clamped_anchor == input.old_src.len() && clamped_cursor == 0 {
        return (
            Selection {
                anchor: input.new_src.len(),
                cursor: 0,
                drag_reveal: None,
            },
            deltas,
        );
    }

    let old_defs = collect_link_defs(input.old_tree, |r| shift_range(r, input.old_shift));
    let new_defs = collect_link_defs(input.new_tree, |r| new_map.range(r));

    // Preserve non-empty selections that lie completely outside all rewritten
    // deltas, changed AST spans, and moved/reordered reference definitions.
    if let Some(shifted) = shift_unchanged_selection(
        &deltas,
        &pairs,
        &old_defs,
        &new_defs,
        clamped_anchor,
        clamped_cursor,
    ) {
        return (shifted, deltas);
    }

    // Collapsed caret or selection overlapping a rewritten delta: map the
    // active caret endpoint and collapse any overlapping selection so
    // follow-up edits cannot accidentally destroy newly generated syntax.
    let mapped_cursor = map_caret_in_link_def(
        input.old_src,
        input.new_src,
        &old_defs,
        &new_defs,
        clamped_cursor,
    )
    .unwrap_or_else(|| map_offset_in_pairs(input, &new_map, &pairs, &new_defs, clamped_cursor));

    (Selection::at(mapped_cursor), deltas)
}

/// Shifts a non-empty selection by the cumulative delta before `sel_start` when
/// no [`EditDelta`], changed [`SpanPair`], or moved/reordered reference
/// definition overlaps `[sel_start, sel_end)`, preserving both endpoints and
/// direction byte-for-byte. Returns `None` if the selection is empty or
/// overlaps rewritten or relocated syntax.
fn shift_unchanged_selection(
    deltas: &[EditDelta],
    pairs: &[SpanPair],
    old_defs: &[LinkDefSpan],
    new_defs: &[LinkDefSpan],
    anchor: usize,
    cursor: usize,
) -> Option<Selection> {
    if anchor == cursor {
        return None;
    }
    let sel_start = anchor.min(cursor);
    let sel_end = anchor.max(cursor);
    let mut shift: isize = 0;
    for delta in deltas {
        let d_start = delta.start;
        let d_end = delta.start + delta.removed_len;
        if d_end <= sel_start {
            shift += delta.inserted_len as isize - delta.removed_len as isize;
        } else if d_start >= sel_end {
            break;
        } else {
            return None;
        }
    }

    // Reject selections overlapping a rewritten AST span even if
    // `push_trimmed_delta` trimmed an identical leading/trailing byte run.
    if pairs
        .iter()
        .any(|p| p.delta_anchor.is_none() && sel_start < p.old.end && sel_end > p.old.start)
    {
        return None;
    }

    // Reject selections overlapping a reference definition unless the exact
    // same definition stayed in place at the shifted range (e.g. prevents
    // `[x]: abc\n\n[x][x]\n` -> `[x]\n\n[x]: abc\n` from keeping `0..3` on the
    // unrelated inline link `[x]`). Both slices are in document order, so a
    // two-pointer scan keeps this check O(N).
    let mut new_idx = 0usize;
    for old_def in old_defs {
        if sel_start < old_def.range.end && sel_end > old_def.range.start {
            let expected_start = old_def.range.start.checked_add_signed(shift)?;
            let expected_end = old_def.range.end.checked_add_signed(shift)?;
            while new_idx < new_defs.len() && new_defs[new_idx].range.start < expected_start {
                new_idx += 1;
            }
            let stayed_in_place = new_defs.get(new_idx).is_some_and(|new_def| {
                new_def.label == old_def.label
                    && new_def.range.start == expected_start
                    && new_def.range.end == expected_end
            });
            if !stayed_in_place {
                return None;
            }
        }
    }

    Some(Selection {
        anchor: anchor.checked_add_signed(shift)?,
        cursor: cursor.checked_add_signed(shift)?,
        drag_reveal: None,
    })
}

/// Converts LF byte offsets from `new_tree` (parsed on `new_lf` without BOM)
/// into exact byte offsets in `new_src` (with optional BOM and `\r\n` endings).
struct NewOffsetMap {
    bom_len: usize,
    extra_per_nl: usize,
    nl_positions: Vec<usize>,
}

impl NewOffsetMap {
    fn new(
        new_lf: &str,
        has_bom: bool,
        newline: &str,
    ) -> Self {
        let bom_len = if has_bom { '\u{FEFF}'.len_utf8() } else { 0 };
        let extra_per_nl = newline.len().saturating_sub(1);
        let nl_positions = if extra_per_nl > 0 {
            new_lf
                .bytes()
                .enumerate()
                .filter_map(|(idx, b)| (b == b'\n').then_some(idx))
                .collect()
        } else {
            Vec::new()
        };
        Self {
            bom_len,
            extra_per_nl,
            nl_positions,
        }
    }

    fn offset(
        &self,
        lf_offset: usize,
    ) -> usize {
        if self.extra_per_nl == 0 {
            return self.bom_len + lf_offset;
        }
        let nls_before = self.nl_positions.partition_point(|&pos| pos < lf_offset);
        self.bom_len + lf_offset + nls_before * self.extra_per_nl
    }

    fn range(
        &self,
        lf_range: TextRange,
    ) -> Range<usize> {
        self.offset(lf_range.start())..self.offset(lf_range.end())
    }
}

fn shift_range(
    range: TextRange,
    shift: usize,
) -> Range<usize> {
    (range.start() + shift)..(range.end() + shift)
}

struct LinkDefSpan {
    range: Range<usize>,
    label: LabelKey,
}

fn collect_link_defs(
    tree: &DocumentTree,
    map_range: impl Fn(TextRange) -> Range<usize>,
) -> Vec<LinkDefSpan> {
    let mut defs = Vec::new();
    for block in tree.root().walk() {
        if let Some(def) = block.link_def() {
            defs.push(LinkDefSpan {
                range: map_range(block.range()),
                label: def.normalized_label,
            });
        }
    }
    defs
}

/// Maps a caret inside a retained `LinkDefinition` (single-line, multiline, or
/// nested) to its matching definition in `new_src` by normalized `LabelKey`.
fn map_caret_in_link_def(
    old_src: &str,
    new_src: &str,
    old_defs: &[LinkDefSpan],
    new_defs: &[LinkDefSpan],
    caret: usize,
) -> Option<usize> {
    let old_def = old_defs.iter().find(|def| {
        let content_end = strip_single_newline_end(old_src, def.range.clone());
        caret >= def.range.start && caret <= content_end
    })?;
    let new_def = new_defs.iter().find(|d| d.label == old_def.label)?;
    let old_content_end = strip_single_newline_end(old_src, old_def.range.clone());
    let new_content_end = strip_single_newline_end(new_src, new_def.range.clone());
    let mapped = map_text_offset(
        &old_src[old_def.range.start..old_content_end],
        &new_src[new_def.range.start..new_content_end],
        caret - old_def.range.start,
    );
    Some(new_def.range.start + mapped)
}

/// One corresponding span between `old_src` and `new_src` produced by a single
/// lockstep AST walk and reused for both `EditDelta`s and caret mapping.
struct SpanPair {
    old: Range<usize>,
    old_line_end: usize,
    old_after: usize,
    new: Range<usize>,
    new_line_end: usize,
    new_after: usize,
    /// Full byte-identical range (including trailing newline when equal) used
    /// as an unchanged anchor for `EditDelta` computation.
    delta_anchor: Option<(Range<usize>, Range<usize>)>,
    /// Start of an indented code block converted to fenced code (set on line 0
    /// so carets inside leading indentation snap inside the generated fences).
    indented_block_start: Option<usize>,
    /// End of an indented code block converted to fenced code (set on the last
    /// body line so carets in trimmed trailing blank lines snap inside fences).
    indented_block_end: Option<usize>,
}

impl SpanPair {
    fn leaf(
        old_src: &str,
        new_src: &str,
        old: Range<usize>,
        new: Range<usize>,
        old_limit: usize,
        new_limit: usize,
        delta_anchor: Option<(Range<usize>, Range<usize>)>,
    ) -> Self {
        let old_line_end = trailing_same_line_ws_end(old_src, old.end, old_limit);
        let new_line_end = trailing_same_line_ws_end(new_src, new.end, new_limit);
        Self {
            old_after: after_single_newline(old_src, old_line_end).min(old_src.len()),
            new_after: after_single_newline(new_src, new_line_end).min(new_src.len()),
            old,
            old_line_end,
            new,
            new_line_end,
            delta_anchor,
            indented_block_start: None,
            indented_block_end: None,
        }
    }

    fn inline(
        old: Range<usize>,
        new: Range<usize>,
    ) -> Self {
        Self {
            old_line_end: old.end,
            old_after: old.end,
            new_line_end: new.end,
            new_after: new.end,
            old,
            new,
            delta_anchor: None,
            indented_block_start: None,
            indented_block_end: None,
        }
    }
}

fn collect_block_pairs(
    input: &MapInput<'_>,
    new_map: &NewOffsetMap,
    old_blocks: &[SyntaxNode],
    new_blocks: &[SyntaxNode],
    old_limit: usize,
    new_limit: usize,
    out: &mut Vec<SpanPair>,
) {
    let old_iter = old_blocks
        .iter()
        .filter(|b| b.kind() != SyntaxKind::LinkDefinition);
    let new_iter = new_blocks
        .iter()
        .filter(|b| b.kind() != SyntaxKind::LinkDefinition);

    for (ob, nb) in old_iter.zip(new_iter) {
        let old_r = shift_range(ob.range(), input.old_shift);
        let new_r = new_map.range(nb.range());
        let old_end = strip_single_newline_end(input.old_src, old_r.clone());
        let new_end = strip_single_newline_end(input.new_src, new_r.clone());
        let old_content = old_r.start..old_end;
        let new_content = new_r.start..new_end;

        if let Some(anchor) = unchanged_range_anchor(input.old_src, input.new_src, old_r, new_r) {
            out.push(SpanPair::leaf(
                input.old_src,
                input.new_src,
                old_content,
                new_content,
                old_limit,
                new_limit,
                Some(anchor),
            ));
            continue;
        }

        let old_line_end = trailing_same_line_ws_end(input.old_src, old_end, old_limit);
        let new_line_end = trailing_same_line_ws_end(input.new_src, new_end, new_limit);
        let before_len = out.len();

        match (ob.kind(), nb.kind()) {
            (SyntaxKind::BlockQuote, SyntaxKind::BlockQuote)
            | (SyntaxKind::FootnoteDefinition, SyntaxKind::FootnoteDefinition) => {
                let oc = ob.children();
                let nc = nb.children();
                collect_block_pairs(input, new_map, &oc, &nc, old_line_end, new_line_end, out);
            }
            (SyntaxKind::List, SyntaxKind::List) => {
                let oi = ob.children();
                let ni = nb.children();
                for (old_item, new_item) in oi.iter().zip(ni.iter()) {
                    let oir = shift_range(old_item.range(), input.old_shift);
                    let nir = new_map.range(new_item.range());
                    let oi_end = strip_single_newline_end(input.old_src, oir.clone());
                    let ni_end = strip_single_newline_end(input.new_src, nir.clone());
                    if let Some(anchor) = unchanged_range_anchor(
                        input.old_src,
                        input.new_src,
                        oir.clone(),
                        nir.clone(),
                    ) {
                        out.push(SpanPair::leaf(
                            input.old_src,
                            input.new_src,
                            oir.start..oi_end,
                            nir.start..ni_end,
                            old_line_end,
                            new_line_end,
                            Some(anchor),
                        ));
                    } else {
                        let oi_line_end =
                            trailing_same_line_ws_end(input.old_src, oi_end, old_line_end);
                        let ni_line_end =
                            trailing_same_line_ws_end(input.new_src, ni_end, new_line_end);
                        let item_before = out.len();
                        let old_children = old_item.children();
                        let new_children = new_item.children();
                        collect_block_pairs(
                            input,
                            new_map,
                            &old_children,
                            &new_children,
                            oi_line_end,
                            ni_line_end,
                            out,
                        );
                        if out.len() == item_before {
                            out.push(SpanPair::leaf(
                                input.old_src,
                                input.new_src,
                                oir.start..oi_end,
                                nir.start..ni_end,
                                old_line_end,
                                new_line_end,
                                None,
                            ));
                        }
                    }
                }
            }
            (SyntaxKind::Paragraph, SyntaxKind::Paragraph)
            | (SyntaxKind::Heading, SyntaxKind::Heading) => {
                if let (Some(oi), Some(ni)) = (ob.inlines(), nb.inlines()) {
                    push_inline_anchored_pairs(
                        input,
                        new_map,
                        &oi,
                        &ni,
                        old_content.clone(),
                        new_content.clone(),
                        Some((old_limit, new_limit)),
                        out,
                    );
                }
            }
            (SyntaxKind::Table, SyntaxKind::Table) => {
                let old_rows = ob.children();
                let new_rows = nb.children();
                if let (Some((oh, orows)), Some((nh, nrows)), Some(odelim), Some(ndelim)) = (
                    old_rows.split_first(),
                    new_rows.split_first(),
                    ob.table_delimiter_range(),
                    nb.table_delimiter_range(),
                ) {
                    collect_table_row_pairs(
                        input,
                        new_map,
                        oh,
                        nh,
                        old_line_end,
                        new_line_end,
                        out,
                    );
                    let od_r = shift_range(odelim, input.old_shift);
                    let nd_r = new_map.range(ndelim);
                    let od_end = strip_single_newline_end(input.old_src, od_r.clone());
                    let nd_end = strip_single_newline_end(input.new_src, nd_r.clone());
                    out.push(SpanPair::leaf(
                        input.old_src,
                        input.new_src,
                        od_r.start..od_end,
                        nd_r.start..nd_end,
                        old_line_end,
                        new_line_end,
                        None,
                    ));
                    for (orow, nrow) in orows.iter().zip(nrows.iter()) {
                        collect_table_row_pairs(
                            input,
                            new_map,
                            orow,
                            nrow,
                            old_line_end,
                            new_line_end,
                            out,
                        );
                    }
                }
            }
            (SyntaxKind::CodeBlock, SyntaxKind::CodeBlock) => {
                if let (Some(old_kind), Some(old_lines), Some(new_lines)) =
                    (ob.code_block_kind(), ob.code_lines(), nb.code_lines())
                {
                    collect_code_block_pairs(
                        input,
                        new_map,
                        &old_kind,
                        &old_lines,
                        &new_lines,
                        old_content.clone(),
                        new_content.clone(),
                        old_line_end,
                        new_line_end,
                        out,
                    );
                }
            }
            _ => {}
        }

        if out.len() == before_len {
            out.push(SpanPair::leaf(
                input.old_src,
                input.new_src,
                old_content,
                new_content,
                old_limit,
                new_limit,
                None,
            ));
        }
    }
}

fn collect_table_row_pairs(
    input: &MapInput<'_>,
    new_map: &NewOffsetMap,
    orow: &SyntaxNode,
    nrow: &SyntaxNode,
    old_limit: usize,
    new_limit: usize,
    out: &mut Vec<SpanPair>,
) {
    let orow_r = shift_range(orow.range(), input.old_shift);
    let nrow_r = new_map.range(nrow.range());
    let orow_end = strip_single_newline_end(input.old_src, orow_r.clone());
    let nrow_end = strip_single_newline_end(input.new_src, nrow_r.clone());

    let old_cells = orow.table_cells().unwrap_or_default();
    let new_cells = nrow.table_cells().unwrap_or_default();
    let mut last_old = orow_r.start;
    let mut last_new = nrow_r.start;
    for (col, (oc, nc)) in old_cells.iter().zip(new_cells.iter()).enumerate() {
        let oc_r = shift_range(oc.content, input.old_shift);
        let nc_r = new_map.range(nc.content);
        if oc_r.start < last_old || nc_r.start < last_new {
            continue;
        }
        let (Some(oi), Some(ni)) = (orow.table_cell_inlines(col), nrow.table_cell_inlines(col))
        else {
            continue;
        };
        push_inline_anchored_pairs(
            input,
            new_map,
            &oi,
            &ni,
            oc_r.clone(),
            nc_r.clone(),
            None,
            out,
        );
        last_old = oc_r.end;
        last_new = nc_r.end;
    }

    // Emit the row's trailing delimiter tail (e.g. `|` -> ` |`) so the next
    // inter-row or inter-block gap starts cleanly after this row's line break.
    out.push(SpanPair::leaf(
        input.old_src,
        input.new_src,
        last_old..orow_end.max(last_old),
        last_new..nrow_end.max(last_new),
        old_limit,
        new_limit,
        None,
    ));
}

#[allow(clippy::too_many_arguments)]
fn collect_code_block_pairs(
    input: &MapInput<'_>,
    new_map: &NewOffsetMap,
    old_kind: &CodeBlockKind,
    old_lines: &CodeLines,
    new_lines: &CodeLines,
    old_content: Range<usize>,
    new_content: Range<usize>,
    old_line_end: usize,
    new_line_end: usize,
    out: &mut Vec<SpanPair>,
) {
    let old_body: Vec<Range<usize>> = old_lines
        .iter()
        .map(|l| shift_range(l.range, input.old_shift))
        .collect();
    let new_body: Vec<Range<usize>> = new_lines.iter().map(|l| new_map.range(l.range)).collect();
    if old_body.is_empty() || new_body.is_empty() {
        return;
    }

    let is_indented = matches!(old_kind, CodeBlockKind::Indented);
    if !is_indented
        && old_content.start < old_body[0].start
        && new_content.start < new_body[0].start
    {
        let old_open_end =
            strip_single_newline_end(input.old_src, old_content.start..old_body[0].start);
        let new_open_end =
            strip_single_newline_end(input.new_src, new_content.start..new_body[0].start);
        out.push(SpanPair::leaf(
            input.old_src,
            input.new_src,
            old_content.start..old_open_end,
            new_content.start..new_open_end,
            old_body[0].start,
            new_body[0].start,
            None,
        ));
    }

    let body_count = old_body.len().min(new_body.len());
    for idx in 0..body_count {
        let ol = &old_body[idx];
        let nl = &new_body[idx];
        let ol_end = strip_single_newline_end(input.old_src, ol.clone());
        let nl_end = strip_single_newline_end(input.new_src, nl.clone());
        let mut pair = SpanPair::leaf(
            input.old_src,
            input.new_src,
            ol.start..ol_end,
            nl.start..nl_end,
            old_line_end,
            new_line_end,
            None,
        );
        if is_indented && idx == 0 {
            pair.indented_block_start = Some(old_content.start);
        }
        if is_indented && idx + 1 == body_count {
            pair.indented_block_end = Some(old_line_end);
            pair.old_after =
                after_single_newline(input.old_src, old_line_end).min(input.old_src.len());
            pair.new_after =
                after_single_newline(input.new_src, new_line_end).min(input.new_src.len());
        }
        out.push(pair);
    }

    if !is_indented {
        let old_last_end =
            strip_single_newline_end(input.old_src, old_body.last().unwrap().clone());
        let new_last_end =
            strip_single_newline_end(input.new_src, new_body.last().unwrap().clone());
        let old_close_start =
            after_single_newline(input.old_src, old_last_end).min(old_content.end);
        let new_close_start =
            after_single_newline(input.new_src, new_last_end).min(new_content.end);
        if old_close_start < old_content.end || new_close_start < new_content.end {
            out.push(SpanPair::leaf(
                input.old_src,
                input.new_src,
                old_close_start..old_content.end,
                new_close_start..new_content.end,
                old_line_end,
                new_line_end,
                None,
            ));
        }
    }
}

struct InlineAnchor {
    range: Range<usize>,
    label_range: Option<Range<usize>>,
}

/// Collects non-overlapping `Link` and `Image` spans so carets inside
/// shortened reference links (such as `[foo][foo]` -> `[foo]`) stay pinned to
/// their surviving visible label spans.
fn collect_inline_anchors(
    inlines: &InlineList,
    map_range: &impl Fn(TextRange) -> Range<usize>,
    out: &mut Vec<InlineAnchor>,
) {
    for inline in inlines.iter() {
        match inline.kind() {
            InlineNodeKind::Link { .. } | InlineNodeKind::Image { .. } => {
                out.push(InlineAnchor {
                    range: map_range(inline.range()),
                    label_range: inline.link_label_range().map(map_range),
                });
            }
            InlineNodeKind::Emphasis { .. }
            | InlineNodeKind::Strong { .. }
            | InlineNodeKind::Strikethrough { .. }
            | InlineNodeKind::Superscript
            | InlineNodeKind::Subscript
            | InlineNodeKind::Insert
            | InlineNodeKind::Highlight => {
                let children = inline.children_list();
                collect_inline_anchors(&children, map_range, out);
            }
            _ => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn push_inline_anchored_pairs(
    input: &MapInput<'_>,
    new_map: &NewOffsetMap,
    old_inlines: &InlineList,
    new_inlines: &InlineList,
    old_content: Range<usize>,
    new_content: Range<usize>,
    leaf_limits: Option<(usize, usize)>,
    out: &mut Vec<SpanPair>,
) {
    let mut old_links = Vec::new();
    let mut new_links = Vec::new();
    collect_inline_anchors(
        old_inlines,
        &|r| shift_range(r, input.old_shift),
        &mut old_links,
    );
    collect_inline_anchors(new_inlines, &|r| new_map.range(r), &mut new_links);

    let push_final = |old_r: Range<usize>, new_r: Range<usize>, out: &mut Vec<SpanPair>| {
        if let Some((old_limit, new_limit)) = leaf_limits {
            out.push(SpanPair::leaf(
                input.old_src,
                input.new_src,
                old_r,
                new_r,
                old_limit,
                new_limit,
                None,
            ));
        } else {
            out.push(SpanPair::inline(old_r, new_r));
        }
    };

    if old_links.is_empty() || old_links.len() != new_links.len() {
        push_final(old_content, new_content, out);
        return;
    }

    let valid = {
        let mut prev_old = old_content.start;
        let mut prev_new = new_content.start;
        old_links.iter().zip(new_links.iter()).all(|(ol, nl)| {
            let ok = ol.range.start >= prev_old
                && ol.range.end <= old_content.end
                && nl.range.start >= prev_new
                && nl.range.end <= new_content.end;
            prev_old = ol.range.end;
            prev_new = nl.range.end;
            ok
        })
    };
    if !valid {
        push_final(old_content, new_content, out);
        return;
    }

    let mut prev_old = old_content.start;
    let mut prev_new = new_content.start;
    for (ol, nl) in old_links.iter().zip(new_links.iter()) {
        // Only emit non-empty old sub-spans so a newly inserted prefix before
        // a leading link/image (such as `[link](foo)\n===` -> `# [link](foo)`)
        // does not claim byte 0 before the surviving link span can map it.
        if prev_old < ol.range.start {
            out.push(SpanPair::inline(
                prev_old..ol.range.start,
                prev_new..nl.range.start,
            ));
        }
        if let (Some(old_lbl), Some(new_lbl)) = (&ol.label_range, &nl.label_range)
            && old_lbl.start >= ol.range.start
            && old_lbl.end <= ol.range.end
            && new_lbl.start >= nl.range.start
            && new_lbl.end <= nl.range.end
        {
            if ol.range.start < old_lbl.start {
                out.push(SpanPair::inline(
                    ol.range.start..old_lbl.start,
                    nl.range.start..new_lbl.start,
                ));
            }
            out.push(SpanPair::inline(old_lbl.clone(), new_lbl.clone()));
            if old_lbl.end < ol.range.end {
                out.push(SpanPair::inline(
                    old_lbl.end..ol.range.end,
                    new_lbl.end..nl.range.end,
                ));
            }
        } else {
            out.push(SpanPair::inline(ol.range.clone(), nl.range.clone()));
        }
        prev_old = ol.range.end;
        prev_new = nl.range.end;
    }

    if prev_old < old_content.end {
        push_final(prev_old..old_content.end, prev_new..new_content.end, out);
    } else if let Some((old_limit, new_limit)) = leaf_limits
        && let Some(last) = out.last_mut()
    {
        last.old_line_end = trailing_same_line_ws_end(input.old_src, last.old.end, old_limit);
        last.new_line_end = trailing_same_line_ws_end(input.new_src, last.new.end, new_limit);
        last.old_after =
            after_single_newline(input.old_src, last.old_line_end).min(input.old_src.len());
        last.new_after =
            after_single_newline(input.new_src, last.new_line_end).min(input.new_src.len());
    }
}

fn unchanged_range_anchor(
    old_src: &str,
    new_src: &str,
    old_r: Range<usize>,
    new_r: Range<usize>,
) -> Option<(Range<usize>, Range<usize>)> {
    if old_src[old_r.clone()] == new_src[new_r.clone()] {
        return Some((old_r, new_r));
    }
    let old_end = strip_single_newline_end(old_src, old_r.clone());
    let new_end = strip_single_newline_end(new_src, new_r.clone());
    if old_src[old_r.start..old_end] == new_src[new_r.start..new_end] {
        return Some((old_r.start..old_end, new_r.start..new_end));
    }
    None
}

fn compute_block_deltas(
    old_src: &str,
    new_src: &str,
    pairs: &[SpanPair],
) -> Vec<EditDelta> {
    let mut deltas = Vec::new();
    let mut old_pos = 0usize;
    let mut new_pos = 0usize;
    for (or, nr) in pairs.iter().filter_map(|p| p.delta_anchor.as_ref()) {
        if or.start < old_pos || nr.start < new_pos {
            continue;
        }
        push_trimmed_delta(
            old_src,
            new_src,
            old_pos..or.start,
            new_pos..nr.start,
            &mut deltas,
        );
        old_pos = or.end;
        new_pos = nr.end;
    }
    push_trimmed_delta(
        old_src,
        new_src,
        old_pos..old_src.len(),
        new_pos..new_src.len(),
        &mut deltas,
    );
    deltas
}

fn push_trimmed_delta(
    old_src: &str,
    new_src: &str,
    old_range: Range<usize>,
    new_range: Range<usize>,
    out: &mut Vec<EditDelta>,
) {
    let old_slice = &old_src[old_range.clone()];
    let new_slice = &new_src[new_range.clone()];
    if old_slice == new_slice {
        return;
    }

    let mut prefix = old_slice
        .bytes()
        .zip(new_slice.bytes())
        .take_while(|(a, b)| a == b)
        .count();
    while prefix > 0 && (!old_slice.is_char_boundary(prefix) || !new_slice.is_char_boundary(prefix))
    {
        prefix -= 1;
    }

    let old_rem = &old_slice[prefix..];
    let new_rem = &new_slice[prefix..];
    let mut suffix = old_rem
        .bytes()
        .rev()
        .zip(new_rem.bytes().rev())
        .take_while(|(a, b)| a == b)
        .count();
    while suffix > 0
        && (!old_rem.is_char_boundary(old_rem.len() - suffix)
            || !new_rem.is_char_boundary(new_rem.len() - suffix))
    {
        suffix -= 1;
    }

    out.push(EditDelta {
        start: old_range.start + prefix,
        removed_len: old_slice.len() - prefix - suffix,
        inserted_len: new_slice.len() - prefix - suffix,
    });
}

fn map_offset_in_pairs(
    input: &MapInput<'_>,
    new_map: &NewOffsetMap,
    pairs: &[SpanPair],
    new_defs: &[LinkDefSpan],
    clamped: usize,
) -> usize {
    // Keep offset before a leading UTF-8 BOM at byte 0.
    if clamped < input.old_shift {
        return 0;
    }

    // Keep an explicit EOF offset after a trailing newline at EOF even when
    // link definitions moved to the bottom of the document.
    if clamped == input.old_src.len() && input.old_src.ends_with('\n') {
        return input.new_src.len();
    }

    let new_body_start = new_map.offset(0);
    if pairs.is_empty() {
        return new_body_start
            + map_text_offset(
                &input.old_src[input.old_shift..],
                &input.new_src[new_body_start..],
                clamped - input.old_shift,
            );
    }

    let mut prev_old_end = input.old_shift;
    let mut prev_new_end = new_body_start;

    for pair in pairs {
        if clamped < pair.old.start {
            if let Some(block_start) = pair.indented_block_start {
                if clamped >= block_start {
                    return pair.new.start;
                }
                let old_gap_end = block_start.max(prev_old_end);
                let new_gap_end = pair.new.start.max(prev_new_end);
                // Stop before the generated opening fence of the indented code
                // block.
                let before_fence = input.new_src[prev_new_end..new_gap_end]
                    .rfind('\n')
                    .map_or(prev_new_end, |pos| prev_new_end + pos);
                return map_gap_offset(
                    input.old_src,
                    input.new_src,
                    new_defs,
                    prev_old_end..old_gap_end,
                    prev_new_end..before_fence.max(prev_new_end),
                    clamped,
                );
            }
            return map_gap_offset(
                input.old_src,
                input.new_src,
                new_defs,
                prev_old_end..pair.old.start.max(prev_old_end),
                prev_new_end..pair.new.start.max(prev_new_end),
                clamped,
            );
        }

        if clamped <= pair.old.end {
            let old_slice = &input.old_src[pair.old.clone()];
            let new_slice = &input.new_src[pair.new.clone()];
            if old_slice == new_slice {
                return pair.new.start + (clamped - pair.old.start);
            }
            return pair.new.start
                + map_text_offset(old_slice, new_slice, clamped - pair.old.start);
        }

        if clamped <= pair.old_line_end {
            return (pair.new.end + (clamped - pair.old.end)).min(pair.new_line_end);
        }

        if let Some(block_end) = pair.indented_block_end
            && clamped <= block_end
        {
            return pair.new.end;
        }

        prev_old_end = pair.old_after.max(prev_old_end);
        prev_new_end = pair.new_after.max(prev_new_end);
    }

    map_gap_offset(
        input.old_src,
        input.new_src,
        new_defs,
        prev_old_end..input.old_src.len(),
        prev_new_end..input.new_src.len(),
        clamped,
    )
}

fn map_gap_offset(
    old_src: &str,
    new_src: &str,
    new_defs: &[LinkDefSpan],
    old_gap: Range<usize>,
    new_gap: Range<usize>,
    clamped: usize,
) -> usize {
    if new_gap.is_empty() {
        return new_gap.start;
    }
    let rel = clamped.saturating_sub(old_gap.start);
    // If `new_gap` contains relocated or sorted link definitions (which
    // formatting places at the bottom of the document), stop on the blank line
    // strictly before the first definition in `new_gap`.
    if let Some(first_def) = new_defs
        .iter()
        .find(|def| def.range.start < new_gap.end && def.range.end > new_gap.start)
    {
        let before_def_line = strip_single_newline_end(
            new_src,
            new_gap.start..first_def.range.start.max(new_gap.start),
        );
        let ws_limit = before_def_line - new_gap.start;
        let mapped = (new_gap.start + rel.min(ws_limit)).min(new_src.len());
        return new_src.floor_char_boundary(mapped);
    }

    let old_slice = &old_src[old_gap.clone()];
    let new_slice = &new_src[new_gap.clone()];
    let old_has_non_ws = old_slice
        .bytes()
        .any(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'));
    let new_has_non_ws = new_slice
        .bytes()
        .any(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'));
    if old_has_non_ws && new_has_non_ws {
        return new_gap.start + map_text_offset(old_slice, new_slice, rel);
    }

    // For whitespace-only old gaps (blank lines before a following block or
    // newly inserted prefix such as `# `), clamp to the last remaining
    // blank-line position strictly before the following block or prefix so
    // removing extra blank lines never pushes a caret into the next block.
    let ws_end = if !new_has_non_ws {
        strip_single_newline_end(new_src, new_gap.clone())
    } else if !old_has_non_ws {
        let first_non_ws = new_slice
            .bytes()
            .position(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
            .unwrap_or(new_gap.len());
        strip_single_newline_end(new_src, new_gap.start..new_gap.start + first_non_ws)
    } else {
        new_gap.end
    };
    let ws_limit = ws_end - new_gap.start;
    let mapped = (new_gap.start + rel.min(ws_limit)).min(new_src.len());
    new_src.floor_char_boundary(mapped)
}

/// Advances past trailing spaces or tabs after `content_end` when they run
/// directly to the end of the line (or `limit`). This catches carets placed in
/// trailing whitespace that `md-syntax` trims off a block's AST range.
fn trailing_same_line_ws_end(
    src: &str,
    content_end: usize,
    limit: usize,
) -> usize {
    let bytes = src.as_bytes();
    let mut pos = content_end;
    while pos < limit && matches!(bytes[pos], b' ' | b'\t') {
        pos += 1;
    }
    if pos == limit || matches!(bytes[pos], b'\n' | b'\r') {
        pos
    } else {
        content_end
    }
}

fn strip_single_newline_end(
    src: &str,
    range: Range<usize>,
) -> usize {
    let slice = &src[range.clone()];
    if slice.ends_with("\r\n") {
        range.end - 2
    } else if slice.ends_with('\n') || slice.ends_with('\r') {
        range.end - 1
    } else {
        range.end
    }
}

fn after_single_newline(
    src: &str,
    pos: usize,
) -> usize {
    let rest = &src[pos..];
    if rest.starts_with("\r\n") {
        pos + 2
    } else if rest.starts_with('\n') || rest.starts_with('\r') {
        pos + 1
    } else {
        pos
    }
}

/// Maps a caret byte offset inside a changed text span using common
/// prefix/suffix trimming, single-pass lexical token alignment, and a
/// proportional non-whitespace fallback.
fn map_text_offset(
    old: &str,
    new: &str,
    old_cursor: usize,
) -> usize {
    let clamped = old.floor_char_boundary(old_cursor.min(old.len()));
    if old == new {
        return clamped;
    }

    let mut prefix = old
        .bytes()
        .zip(new.bytes())
        .take_while(|(a, b)| a == b)
        .count();
    while prefix > 0 && (!old.is_char_boundary(prefix) || !new.is_char_boundary(prefix)) {
        prefix -= 1;
    }
    // Trim trailing whitespace from the common prefix so a boundary space is
    // matched by token alignment rather than sliding into inserted indentation
    // or container markers.
    while prefix > 0 && matches!(old.as_bytes()[prefix - 1], b' ' | b'\t' | b'\n' | b'\r') {
        prefix -= 1;
    }
    if prefix > 0 && clamped <= prefix {
        return clamped;
    }

    let old_rem = &old[prefix..];
    let new_rem = &new[prefix..];
    let mut suffix = old_rem
        .bytes()
        .rev()
        .zip(new_rem.bytes().rev())
        .take_while(|(a, b)| a == b)
        .count();
    while suffix > 0
        && (!old_rem.is_char_boundary(old_rem.len() - suffix)
            || !new_rem.is_char_boundary(new_rem.len() - suffix))
    {
        suffix -= 1;
    }
    while suffix > 0
        && matches!(
            old_rem.as_bytes()[old_rem.len() - suffix],
            b' ' | b'\t' | b'\n' | b'\r'
        )
    {
        suffix -= 1;
    }

    let old_suffix_start = old.len() - suffix;
    let new_suffix_start = new.len() - suffix;
    if suffix > 0 && clamped >= old_suffix_start {
        return new_suffix_start + (clamped - old_suffix_start);
    }

    let old_mid = &old[prefix..old_suffix_start];
    let new_mid = &new[prefix..new_suffix_start];
    let rel_cursor = clamped - prefix;
    if new_mid.is_empty() {
        return prefix;
    }

    let old_tokens = tokenize_lexical(old_mid);
    let new_tokens = tokenize_lexical(new_mid);
    if !old_tokens.is_empty() && !new_tokens.is_empty() {
        let matches = match_tokens(&old_tokens, &new_tokens);
        if !matches.is_empty() {
            let mut old_gap_start = 0usize;
            let mut new_gap_start = 0usize;
            for &(oi, ni) in &matches {
                let ow = old_tokens[oi];
                let nw = new_tokens[ni];
                if rel_cursor < ow.start {
                    return prefix
                        + new_gap_start
                        + map_proportional_non_ws(
                            &old_mid[old_gap_start..ow.start],
                            &new_mid[new_gap_start..nw.start],
                            rel_cursor - old_gap_start,
                        );
                }
                if rel_cursor <= ow.end {
                    return prefix + nw.start + (rel_cursor - ow.start);
                }
                old_gap_start = ow.end;
                new_gap_start = nw.end;
            }
            return prefix
                + new_gap_start
                + map_proportional_non_ws(
                    &old_mid[old_gap_start..],
                    &new_mid[new_gap_start..],
                    rel_cursor - old_gap_start,
                );
        }
    }

    prefix + map_proportional_non_ws(old_mid, new_mid, rel_cursor)
}

#[derive(Clone, Copy)]
struct TokenSpan<'a> {
    start: usize,
    end: usize,
    text: &'a str,
}

/// Splits `text` into maximal alphanumeric words and individual non-whitespace
/// punctuation/symbol characters in a single pass.
fn tokenize_lexical(text: &str) -> Vec<TokenSpan<'_>> {
    let mut tokens = Vec::new();
    let mut word_start: Option<usize> = None;
    for (idx, ch) in text.char_indices() {
        if ch.is_alphanumeric() {
            if word_start.is_none() {
                word_start = Some(idx);
            }
        } else {
            if let Some(start) = word_start.take() {
                tokens.push(TokenSpan {
                    start,
                    end: idx,
                    text: &text[start..idx],
                });
            }
            if !ch.is_whitespace() {
                let end = idx + ch.len_utf8();
                tokens.push(TokenSpan {
                    start: idx,
                    end,
                    text: &text[idx..end],
                });
            }
        }
    }
    if let Some(start) = word_start {
        tokens.push(TokenSpan {
            start,
            end: text.len(),
            text: &text[start..],
        });
    }
    tokens
}

fn match_tokens(
    old_tokens: &[TokenSpan<'_>],
    new_tokens: &[TokenSpan<'_>],
) -> Vec<(usize, usize)> {
    let rows = old_tokens.len();
    let cols = new_tokens.len();
    if rows.saturating_mul(cols) <= 4_096 {
        let stride = cols + 1;
        let mut dp = vec![0u16; (rows + 1) * stride];
        for i in (0..rows).rev() {
            for j in (0..cols).rev() {
                dp[i * stride + j] = if old_tokens[i].text == new_tokens[j].text {
                    dp[(i + 1) * stride + (j + 1)] + 1
                } else {
                    dp[(i + 1) * stride + j].max(dp[i * stride + (j + 1)])
                };
            }
        }
        let mut out = Vec::new();
        let mut i = 0usize;
        let mut j = 0usize;
        while i < rows && j < cols {
            if old_tokens[i].text == new_tokens[j].text {
                out.push((i, j));
                i += 1;
                j += 1;
            } else if dp[(i + 1) * stride + j] >= dp[i * stride + (j + 1)] {
                i += 1;
            } else {
                j += 1;
            }
        }
        return out;
    }

    // Bounded O(W log W) patience LIS anchors on unique tokens, followed by
    // O(W) greedy lookahead matching inside each gap so repetitive paragraphs
    // with few or zero unique tokens still preserve exact markup positions.
    let mut old_pos: HashMap<&str, Option<usize>> = HashMap::new();
    for (idx, tok) in old_tokens.iter().enumerate() {
        old_pos
            .entry(tok.text)
            .and_modify(|slot| *slot = None)
            .or_insert(Some(idx));
    }
    let mut new_pos: HashMap<&str, Option<usize>> = HashMap::new();
    for (idx, tok) in new_tokens.iter().enumerate() {
        if !old_pos.get(tok.text).is_some_and(Option::is_some) {
            continue;
        }
        new_pos
            .entry(tok.text)
            .and_modify(|slot| *slot = None)
            .or_insert(Some(idx));
    }
    let mut pairs = Vec::new();
    for (idx, tok) in old_tokens.iter().enumerate() {
        if let Some(Some(_)) = old_pos.get(tok.text)
            && let Some(Some(ni)) = new_pos.get(tok.text)
        {
            pairs.push((idx, *ni));
        }
    }
    let mut anchors = Vec::new();
    if !pairs.is_empty() {
        let mut tails: Vec<usize> = Vec::new();
        let mut prev: Vec<Option<usize>> = vec![None; pairs.len()];
        for (i, &(_, ni)) in pairs.iter().enumerate() {
            let pos = tails.partition_point(|&tail_i| pairs[tail_i].1 < ni);
            if pos > 0 {
                prev[i] = Some(tails[pos - 1]);
            }
            if pos == tails.len() {
                tails.push(i);
            } else {
                tails[pos] = i;
            }
        }
        anchors.reserve(tails.len());
        let mut cur = tails.last().copied();
        while let Some(i) = cur {
            anchors.push(pairs[i]);
            cur = prev[i];
        }
        anchors.reverse();
    }

    let mut expanded = Vec::with_capacity(rows.min(cols));
    let mut old_start = 0usize;
    let mut new_start = 0usize;
    for (oi, ni) in anchors {
        greedy_match_gap(
            old_tokens,
            new_tokens,
            old_start..oi,
            new_start..ni,
            &mut expanded,
        );
        expanded.push((oi, ni));
        old_start = oi + 1;
        new_start = ni + 1;
    }
    greedy_match_gap(
        old_tokens,
        new_tokens,
        old_start..rows,
        new_start..cols,
        &mut expanded,
    );
    expanded
}

fn greedy_match_gap(
    old_tokens: &[TokenSpan<'_>],
    new_tokens: &[TokenSpan<'_>],
    old_range: Range<usize>,
    new_range: Range<usize>,
    out: &mut Vec<(usize, usize)>,
) {
    const LOOKAHEAD: usize = 8;
    let mut i = old_range.start;
    let mut j = new_range.start;
    while i < old_range.end && j < new_range.end {
        if old_tokens[i].text == new_tokens[j].text {
            out.push((i, j));
            i += 1;
            j += 1;
            continue;
        }
        let max_di = (old_range.end - i).min(LOOKAHEAD);
        let max_dj = (new_range.end - j).min(LOOKAHEAD);
        let mut best: Option<(usize, usize, usize)> = None;
        for di in 0..max_di {
            for dj in 0..max_dj {
                if di == 0 && dj == 0 {
                    continue;
                }
                let cost = di + dj;
                if best.is_some_and(|(best_cost, _, _)| cost >= best_cost) {
                    break;
                }
                if old_tokens[i + di].text == new_tokens[j + dj].text {
                    best = Some((cost, di, dj));
                    break;
                }
            }
        }
        if let Some((_, di, dj)) = best {
            i += di;
            j += dj;
            out.push((i, j));
            i += 1;
            j += 1;
        } else {
            i += 1;
            j += 1;
        }
    }
}

fn map_proportional_non_ws(
    old_mid: &str,
    new_mid: &str,
    rel_cursor: usize,
) -> usize {
    if new_mid.is_empty() {
        return 0;
    }

    let total_old = old_mid.chars().filter(|c| !c.is_whitespace()).count();
    let total_new = new_mid.chars().filter(|c| !c.is_whitespace()).count();
    if total_old == 0 || total_new == 0 {
        let ratio_pos = if old_mid.is_empty() {
            0
        } else {
            ((rel_cursor as u128 * new_mid.len() as u128) / old_mid.len() as u128) as usize
        };
        return new_mid.floor_char_boundary(ratio_pos.min(new_mid.len()));
    }

    let before = old_mid[..rel_cursor]
        .chars()
        .filter(|c| !c.is_whitespace())
        .count();
    let next_is_non_ws = old_mid[rel_cursor..]
        .chars()
        .next()
        .is_some_and(|c| !c.is_whitespace());

    let target = if total_old == total_new {
        before
    } else {
        ((before as u128 * total_new as u128) / total_old as u128) as usize
    };

    let mut seen = 0usize;
    let mut after_last_seen = 0usize;
    for (byte_idx, ch) in new_mid.char_indices() {
        if !ch.is_whitespace() {
            if seen == target {
                return if next_is_non_ws {
                    byte_idx
                } else {
                    after_last_seen
                };
            }
            seen += 1;
            after_last_seen = byte_idx + ch.len_utf8();
        }
    }

    after_last_seen
}
