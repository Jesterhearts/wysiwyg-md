//! Pure visual row layout for Stage 1 of the merge editor.
//!
//! Layout design: `md-edit` targets a minimum terminal size of 80x24, so all
//! supported terminals render side by side (`width >= SIDE_BY_SIDE_MIN_WIDTH`).
//! Narrower widths degrade gracefully to a unified layout without panicking.

use std::ops::Range;
use std::sync::Arc;

use unicode_segmentation::UnicodeSegmentation;

use super::model::CellSpan;
use super::model::DiffSide;
use super::model::MergeModel;
use crate::diff::DiffSegment;
use crate::diff::intraline_diff;
use crate::diff::raw_line_count;
use crate::render::grapheme_cell_width;

/// Minimum terminal width to render buffer and disk side by side.
pub const SIDE_BY_SIDE_MIN_WIDTH: u16 = 80;

/// Minimum line-number digit width inside each diff pane.
const MIN_LINE_NUM_DIGITS: u16 = 2;

/// Resolved horizontal pane geometry for Stage 1 diff layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayoutMode {
    SideBySide {
        divider_x: u16,
        left_pane_w: u16,
        right_pane_w: u16,
        line_num_w: u16,
    },
    Unified {
        pane_w: u16,
        line_num_w: u16,
    },
}

/// Visual tone for one pane cell (decision-independent; renderer dims the
/// rejected side dynamically using `MergeView::decisions`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineTone {
    Context,
    Added,
    Removed,
    Filler,
}

/// One wrapped visual line inside a diff pane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneCell {
    pub line_number: Option<usize>,
    pub sign: char,
    pub spans: Vec<CellSpan>,
    pub tone: LineTone,
}

impl PaneCell {
    fn filler() -> Self {
        Self {
            line_number: None,
            sign: ' ',
            spans: Vec::new(),
            tone: LineTone::Filler,
        }
    }
}

/// Visual kind of one row in the Stage 1 diff body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowKind {
    SideBySide {
        hunk_index: Option<usize>,
        left: PaneCell,
        right: PaneCell,
    },
    Unified {
        hunk_index: Option<usize>,
        side: Option<DiffSide>,
        cell: PaneCell,
    },
    HunkHeader {
        hunk_index: usize,
        total_hunks: usize,
    },
    FoldBar {
        fold_id: usize,
        line_count: usize,
        start_line: usize,
        end_line: usize,
        expanded: bool,
        section_hint: Option<Arc<str>>,
    },
}

/// Screen hit-test target inside the Stage 1 diff body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HitTarget {
    /// Inside one side of a diff hunk (left = Buffer, right = Disk in
    /// side-by-side mode; `-` = Buffer, `+` = Disk in unified mode).
    HunkSide { hunk_index: usize, side: DiffSide },
    /// On a hunk header bar or the center divider between hunk sides.
    HunkHeader { hunk_index: usize },
    /// On a collapsible unchanged section bar.
    FoldBar { fold_id: usize },
}

/// Complete Stage 1 visual row layout for a fixed terminal width.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffLayout {
    pub width: u16,
    pub mode: LayoutMode,
    pub rows: Vec<RowKind>,
    pub hunk_first_row: Vec<usize>,
    pub fold_row: Vec<usize>,
}

impl DiffLayout {
    /// Returns the number of terminal rows reserved above the scrollable diff
    /// body (1 top title bar, plus 1 column subheader in side-by-side mode
    /// when enough height is available).
    pub fn header_rows(
        &self,
        screen_height: u16,
    ) -> u16 {
        match self.mode {
            LayoutMode::SideBySide { .. } if screen_height >= 4 => 2,
            _ if screen_height >= 2 => 1,
            _ => 0,
        }
    }

    /// Returns the number of scrollable body rows for `screen_height`.
    pub fn body_height(
        &self,
        screen_height: u16,
    ) -> u16 {
        let header = self.header_rows(screen_height);
        let footer = u16::from(screen_height >= 1);
        screen_height.saturating_sub(header.saturating_add(footer))
    }

    pub fn max_scroll(
        &self,
        screen_height: u16,
    ) -> usize {
        let body = usize::from(self.body_height(screen_height));
        self.rows.len().saturating_sub(body)
    }

    /// Computes a scroll offset that brings `target_row` cleanly into view.
    pub fn scroll_for_row(
        &self,
        target_row: usize,
        current_scroll: usize,
        screen_height: u16,
    ) -> usize {
        let body = usize::from(self.body_height(screen_height));
        let max_scroll = self.max_scroll(screen_height);
        if body == 0 {
            return 0;
        }
        let min_span = body.min(2);
        if target_row >= current_scroll && target_row + min_span <= current_scroll + body {
            return current_scroll.min(max_scroll);
        }
        let lead = 2usize.min(body.saturating_sub(min_span));
        target_row.saturating_sub(lead).min(max_scroll)
    }

    /// Computes a scroll offset that brings `hunk_index` cleanly into view.
    pub fn scroll_for_hunk(
        &self,
        hunk_index: usize,
        current_scroll: usize,
        screen_height: u16,
    ) -> usize {
        let Some(&row) = self.hunk_first_row.get(hunk_index) else {
            return current_scroll.min(self.max_scroll(screen_height));
        };
        self.scroll_for_row(row, current_scroll, screen_height)
    }

    /// Computes a scroll offset that brings `fold_id` into view.
    pub fn scroll_for_fold(
        &self,
        fold_id: usize,
        current_scroll: usize,
        screen_height: u16,
    ) -> usize {
        let Some(&row) = self.fold_row.get(fold_id) else {
            return current_scroll.min(self.max_scroll(screen_height));
        };
        let body = usize::from(self.body_height(screen_height));
        let max_scroll = self.max_scroll(screen_height);
        if body == 0 {
            return 0;
        }
        if row >= current_scroll && row < current_scroll + body {
            return current_scroll.min(max_scroll);
        }
        let lead = if body <= 2 { 0 } else { 2 };
        row.saturating_sub(lead).min(max_scroll)
    }

    /// Maps terminal coordinates `(column, row)` within the Stage 1 viewport
    /// (scrolled by `scroll` rows) to a clickable diff target, if any.
    pub fn hit_test(
        &self,
        column: u16,
        row: u16,
        scroll: usize,
        screen_height: u16,
    ) -> Option<HitTarget> {
        let header_rows = self.header_rows(screen_height);
        let body_height = self.body_height(screen_height);
        if row < header_rows || row >= header_rows.saturating_add(body_height) {
            return None;
        }
        let row_index = scroll.saturating_add(usize::from(row - header_rows));
        match self.rows.get(row_index)? {
            RowKind::HunkHeader { hunk_index, .. } => Some(HitTarget::HunkHeader {
                hunk_index: *hunk_index,
            }),
            RowKind::FoldBar { fold_id, .. } => Some(HitTarget::FoldBar { fold_id: *fold_id }),
            RowKind::SideBySide {
                hunk_index: Some(hunk_index),
                ..
            } => {
                let LayoutMode::SideBySide { divider_x, .. } = self.mode else {
                    return None;
                };
                if column < divider_x {
                    Some(HitTarget::HunkSide {
                        hunk_index: *hunk_index,
                        side: DiffSide::Buffer,
                    })
                } else if column > divider_x {
                    Some(HitTarget::HunkSide {
                        hunk_index: *hunk_index,
                        side: DiffSide::Disk,
                    })
                } else {
                    Some(HitTarget::HunkHeader {
                        hunk_index: *hunk_index,
                    })
                }
            }
            RowKind::Unified {
                hunk_index: Some(hunk_index),
                side: Some(side),
                ..
            } => Some(HitTarget::HunkSide {
                hunk_index: *hunk_index,
                side: *side,
            }),
            RowKind::SideBySide {
                hunk_index: None, ..
            }
            | RowKind::Unified { .. } => None,
        }
    }
}

pub fn compute_mode(
    width: u16,
    max_line_num: usize,
) -> LayoutMode {
    let line_num_w = decimal_digits(max_line_num.max(1)).max(MIN_LINE_NUM_DIGITS);
    if width >= SIDE_BY_SIDE_MIN_WIDTH {
        let left_pane_w = width.saturating_sub(1) / 2;
        let divider_x = left_pane_w;
        let right_pane_w = width.saturating_sub(left_pane_w + 1);
        LayoutMode::SideBySide {
            divider_x,
            left_pane_w,
            right_pane_w,
            line_num_w,
        }
    } else {
        LayoutMode::Unified {
            pane_w: width,
            line_num_w,
        }
    }
}

/// Builds the full laid-out row list for Stage 1 at `width`.
///
/// Layout depends only on diff segments, expanded fold state, and terminal
/// width so hunk navigation and decision changes never rebuild wrapped rows.
pub fn build_layout(
    model: &MergeModel,
    width: u16,
) -> DiffLayout {
    let max_line = raw_line_count(&model.buffer)
        .max(raw_line_count(&model.disk))
        .max(1);
    let mode = compute_mode(width, max_line);
    let mut rows = Vec::new();
    let mut hunk_first_row = vec![0usize; model.hunk_count()];
    let mut fold_row = vec![0usize; model.folds.len()];

    for (seg_idx, seg) in model.segments.iter().enumerate() {
        match seg {
            DiffSegment::Unchanged { buffer, disk } => {
                emit_unchanged_segment(
                    model,
                    seg_idx,
                    buffer,
                    disk,
                    mode,
                    &mut rows,
                    &mut fold_row,
                );
            }
            DiffSegment::Hunk {
                index,
                buffer,
                disk,
            } => {
                hunk_first_row[*index] = rows.len();
                rows.push(RowKind::HunkHeader {
                    hunk_index: *index,
                    total_hunks: model.hunk_count(),
                });
                emit_hunk_segment(model, *index, buffer, disk, mode, &mut rows);
            }
        }
    }

    DiffLayout {
        width,
        mode,
        rows,
        hunk_first_row,
        fold_row,
    }
}

fn emit_unchanged_segment(
    model: &MergeModel,
    seg_idx: usize,
    buffer: &Range<usize>,
    disk: &Range<usize>,
    mode: LayoutMode,
    rows: &mut Vec<RowKind>,
    fold_row: &mut [usize],
) {
    let Some(fold) = model.fold_for_segment(seg_idx) else {
        emit_unchanged_range(model, buffer.clone(), disk.clone(), mode, rows);
        return;
    };

    emit_unchanged_range(
        model,
        buffer.start..fold.buffer_lines.start,
        disk.start..fold.disk_lines.start,
        mode,
        rows,
    );

    let expanded = model.is_fold_expanded(fold.id);
    fold_row[fold.id] = rows.len();
    rows.push(RowKind::FoldBar {
        fold_id: fold.id,
        line_count: fold.buffer_lines.len(),
        start_line: fold.buffer_lines.start + 1,
        end_line: fold.buffer_lines.end,
        expanded,
        section_hint: fold.section_hint.as_ref().map(Arc::clone),
    });

    if expanded {
        emit_unchanged_range(
            model,
            fold.buffer_lines.clone(),
            fold.disk_lines.clone(),
            mode,
            rows,
        );
    }

    emit_unchanged_range(
        model,
        fold.buffer_lines.end..buffer.end,
        fold.disk_lines.end..disk.end,
        mode,
        rows,
    );
}

fn emit_unchanged_range(
    model: &MergeModel,
    buffer: Range<usize>,
    disk: Range<usize>,
    mode: LayoutMode,
    rows: &mut Vec<RowKind>,
) {
    for (b_line, d_line) in buffer.zip(disk) {
        let spans = model.display_line_spans(DiffSide::Buffer, b_line, false);
        match mode {
            LayoutMode::SideBySide {
                left_pane_w,
                right_pane_w,
                line_num_w,
                ..
            } => {
                let left_text_w = pane_text_width(left_pane_w, line_num_w);
                let right_text_w = pane_text_width(right_pane_w, line_num_w);
                let left_wraps = wrap_spans(&spans, left_text_w);
                let right_wraps = if left_text_w == right_text_w {
                    left_wraps.clone()
                } else {
                    wrap_spans(&spans, right_text_w)
                };
                let count = left_wraps.len().max(right_wraps.len());
                for i in 0..count {
                    let left = match left_wraps.get(i) {
                        Some(seg) => PaneCell {
                            line_number: (i == 0).then_some(b_line + 1),
                            sign: ' ',
                            spans: seg.clone(),
                            tone: LineTone::Context,
                        },
                        None => PaneCell::filler(),
                    };
                    let right = match right_wraps.get(i) {
                        Some(seg) => PaneCell {
                            line_number: (i == 0).then_some(d_line + 1),
                            sign: ' ',
                            spans: seg.clone(),
                            tone: LineTone::Context,
                        },
                        None => PaneCell::filler(),
                    };
                    rows.push(RowKind::SideBySide {
                        hunk_index: None,
                        left,
                        right,
                    });
                }
            }
            LayoutMode::Unified { pane_w, line_num_w } => {
                let text_w = pane_text_width(pane_w, line_num_w);
                for (i, seg) in wrap_spans(&spans, text_w).into_iter().enumerate() {
                    rows.push(RowKind::Unified {
                        hunk_index: None,
                        side: None,
                        cell: PaneCell {
                            line_number: (i == 0).then_some(b_line + 1),
                            sign: ' ',
                            spans: seg,
                            tone: LineTone::Context,
                        },
                    });
                }
            }
        }
    }
}

fn emit_hunk_segment(
    model: &MergeModel,
    hunk_index: usize,
    buffer: &Range<usize>,
    disk: &Range<usize>,
    mode: LayoutMode,
    rows: &mut Vec<RowKind>,
) {
    let visible_ws = model.hunk_needs_visible_whitespace(buffer, disk);
    let paired = buffer.len().min(disk.len());
    let mut paired_changes = Vec::with_capacity(paired);
    for offset in 0..paired {
        let left_text = model.stripped_line(DiffSide::Buffer, buffer.start + offset);
        let right_text = model.stripped_line(DiffSide::Disk, disk.start + offset);
        paired_changes.push(intraline_diff(&left_text, &right_text));
    }

    match mode {
        LayoutMode::SideBySide {
            left_pane_w,
            right_pane_w,
            line_num_w,
            ..
        } => {
            let left_text_w = pane_text_width(left_pane_w, line_num_w);
            let right_text_w = pane_text_width(right_pane_w, line_num_w);
            for (offset, (left_changed, right_changed)) in paired_changes.iter().enumerate() {
                let b_line = buffer.start + offset;
                let d_line = disk.start + offset;
                let b_spans = model.display_line_spans_with_changes(
                    DiffSide::Buffer,
                    b_line,
                    visible_ws,
                    left_changed,
                );
                let d_spans = model.display_line_spans_with_changes(
                    DiffSide::Disk,
                    d_line,
                    visible_ws,
                    right_changed,
                );
                let left_wraps = wrap_spans(&b_spans, left_text_w);
                let right_wraps = wrap_spans(&d_spans, right_text_w);
                let count = left_wraps.len().max(right_wraps.len());
                for i in 0..count {
                    let left = match left_wraps.get(i) {
                        Some(seg) => PaneCell {
                            line_number: (i == 0).then_some(b_line + 1),
                            sign: if i == 0 { '-' } else { ' ' },
                            spans: seg.clone(),
                            tone: LineTone::Removed,
                        },
                        None => PaneCell::filler(),
                    };
                    let right = match right_wraps.get(i) {
                        Some(seg) => PaneCell {
                            line_number: (i == 0).then_some(d_line + 1),
                            sign: if i == 0 { '+' } else { ' ' },
                            spans: seg.clone(),
                            tone: LineTone::Added,
                        },
                        None => PaneCell::filler(),
                    };
                    rows.push(RowKind::SideBySide {
                        hunk_index: Some(hunk_index),
                        left,
                        right,
                    });
                }
            }
            for b_line in (buffer.start + paired)..buffer.end {
                let b_spans = model.display_line_spans(DiffSide::Buffer, b_line, visible_ws);
                for (i, seg) in wrap_spans(&b_spans, left_text_w).into_iter().enumerate() {
                    rows.push(RowKind::SideBySide {
                        hunk_index: Some(hunk_index),
                        left: PaneCell {
                            line_number: (i == 0).then_some(b_line + 1),
                            sign: if i == 0 { '-' } else { ' ' },
                            spans: seg,
                            tone: LineTone::Removed,
                        },
                        right: PaneCell::filler(),
                    });
                }
            }
            for d_line in (disk.start + paired)..disk.end {
                let d_spans = model.display_line_spans(DiffSide::Disk, d_line, visible_ws);
                for (i, seg) in wrap_spans(&d_spans, right_text_w).into_iter().enumerate() {
                    rows.push(RowKind::SideBySide {
                        hunk_index: Some(hunk_index),
                        left: PaneCell::filler(),
                        right: PaneCell {
                            line_number: (i == 0).then_some(d_line + 1),
                            sign: if i == 0 { '+' } else { ' ' },
                            spans: seg,
                            tone: LineTone::Added,
                        },
                    });
                }
            }
        }
        LayoutMode::Unified { pane_w, line_num_w } => {
            let text_w = pane_text_width(pane_w, line_num_w);
            for (offset, b_line) in buffer.clone().enumerate() {
                let changed = paired_changes
                    .get(offset)
                    .map(|(left, _)| left.as_slice())
                    .unwrap_or(&[]);
                let b_spans = model.display_line_spans_with_changes(
                    DiffSide::Buffer,
                    b_line,
                    visible_ws,
                    changed,
                );
                for (i, seg) in wrap_spans(&b_spans, text_w).into_iter().enumerate() {
                    rows.push(RowKind::Unified {
                        hunk_index: Some(hunk_index),
                        side: Some(DiffSide::Buffer),
                        cell: PaneCell {
                            line_number: (i == 0).then_some(b_line + 1),
                            sign: if i == 0 { '-' } else { ' ' },
                            spans: seg,
                            tone: LineTone::Removed,
                        },
                    });
                }
            }
            for (offset, d_line) in disk.clone().enumerate() {
                let changed = paired_changes
                    .get(offset)
                    .map(|(_, right)| right.as_slice())
                    .unwrap_or(&[]);
                let d_spans = model.display_line_spans_with_changes(
                    DiffSide::Disk,
                    d_line,
                    visible_ws,
                    changed,
                );
                for (i, seg) in wrap_spans(&d_spans, text_w).into_iter().enumerate() {
                    rows.push(RowKind::Unified {
                        hunk_index: Some(hunk_index),
                        side: Some(DiffSide::Disk),
                        cell: PaneCell {
                            line_number: (i == 0).then_some(d_line + 1),
                            sign: if i == 0 { '+' } else { ' ' },
                            spans: seg,
                            tone: LineTone::Added,
                        },
                    });
                }
            }
        }
    }
}

fn wrap_spans(
    spans: &[CellSpan],
    max_cols: u16,
) -> Vec<Vec<CellSpan>> {
    let budget = usize::from(max_cols.max(1));
    if spans.is_empty() {
        return vec![Vec::new()];
    }
    let mut lines: Vec<Vec<CellSpan>> = Vec::new();
    let mut current: Vec<CellSpan> = Vec::new();
    let mut used = 0usize;
    for span in spans {
        for grapheme in span.text.graphemes(true) {
            let w = usize::from(grapheme_cell_width(grapheme));
            if used > 0 && used + w > budget {
                lines.push(std::mem::take(&mut current));
                used = 0;
            }
            if let Some(last) = current.last_mut()
                && last.kind == span.kind
            {
                last.text.push_str(grapheme);
            } else {
                current.push(CellSpan {
                    text: grapheme.to_owned(),
                    kind: span.kind,
                });
            }
            used += w;
        }
    }
    if !current.is_empty() || lines.is_empty() {
        lines.push(current);
    }
    lines
}

/// Computes the text column budget inside a pane after `[num][sp][sign][sp]`.
pub fn pane_text_width(
    pane_w: u16,
    line_num_w: u16,
) -> u16 {
    pane_w.saturating_sub(line_num_w.saturating_add(3)).max(1)
}

fn decimal_digits(mut value: usize) -> u16 {
    let mut digits = 1u16;
    while value >= 10 {
        value /= 10;
        digits = digits.saturating_add(1);
    }
    digits
}

#[cfg(test)]
mod tests {
    use crop::Rope;

    use super::LayoutMode;
    use super::LineTone;
    use super::RowKind;
    use super::SIDE_BY_SIDE_MIN_WIDTH;
    use super::build_layout;
    use crate::merge::model::MergeModel;

    #[test]
    fn switches_between_side_by_side_and_unified_by_width() {
        let model = MergeModel::new(Rope::from("a\nold\nb\n"), Rope::from("a\nnew\nb\n"), None);
        let wide = build_layout(&model, SIDE_BY_SIDE_MIN_WIDTH);
        assert!(matches!(wide.mode, LayoutMode::SideBySide { .. }));
        assert!(
            wide.rows
                .iter()
                .any(|r| matches!(r, RowKind::SideBySide { .. }))
        );

        let narrow = build_layout(&model, SIDE_BY_SIDE_MIN_WIDTH - 1);
        assert!(matches!(narrow.mode, LayoutMode::Unified { .. }));
        assert!(
            narrow
                .rows
                .iter()
                .any(|r| matches!(r, RowKind::Unified { .. }))
        );
    }

    #[test]
    fn wrapped_lines_stay_aligned_with_filler_rows() {
        let long_left = "a".repeat(80);
        let model = MergeModel::new(
            Rope::from(format!("{long_left}\n")),
            Rope::from("short\n"),
            None,
        );
        let layout = build_layout(&model, 80);
        let side_rows: Vec<_> = layout
            .rows
            .iter()
            .filter_map(|r| match r {
                RowKind::SideBySide { left, right, .. } => Some((left, right)),
                _ => None,
            })
            .collect();
        assert!(side_rows.len() >= 2);
        assert_eq!(side_rows[0].0.line_number, Some(1));
        assert_eq!(side_rows[0].1.line_number, Some(1));
        assert_eq!(side_rows[1].0.line_number, None);
        assert_eq!(side_rows[1].1.tone, LineTone::Filler);
    }

    #[test]
    fn scroll_for_hunk_keeps_selected_hunk_visible_in_short_terminals() {
        let model = MergeModel::new(
            Rope::from("a\nold1\nb\nc\nd\nold2\ne\n"),
            Rope::from("a\nnew1\nb\nc\nd\nnew2\ne\n"),
            None,
        );
        let layout = build_layout(&model, 100);
        let hunk_row = layout.hunk_first_row[1];
        // Height 6 in side-by-side mode -> 3 body rows; keep at most 1 context
        // row so both the hunk header and its first changed line are visible.
        let scroll_three = layout.scroll_for_hunk(1, 0, 6);
        assert!(hunk_row >= scroll_three && hunk_row + 2 <= scroll_three + 3);
        // Height 5 in side-by-side mode -> 2 header rows, 1 footer row, 2 body
        // rows.
        let scroll = layout.scroll_for_hunk(1, 0, 5);
        assert!(hunk_row >= scroll && hunk_row + 2 <= scroll + 2);
        // Height 4 in side-by-side mode -> 1 body row.
        let scroll_one = layout.scroll_for_hunk(1, 0, 4);
        assert_eq!(scroll_one, hunk_row);
    }

    #[test]
    fn paired_hunk_lines_use_removed_added_tones_and_intraline_spans() {
        let model = MergeModel::new(
            Rope::from("keep old word\n"),
            Rope::from("keep new word\n"),
            None,
        );
        let layout = build_layout(&model, 100);
        let (left, right) = layout
            .rows
            .iter()
            .find_map(|r| match r {
                RowKind::SideBySide {
                    hunk_index: Some(0),
                    left,
                    right,
                } => Some((left, right)),
                _ => None,
            })
            .expect("hunk row");
        assert_eq!(left.tone, LineTone::Removed);
        assert_eq!(left.sign, '-');
        assert_eq!(right.tone, LineTone::Added);
        assert_eq!(right.sign, '+');
        assert_eq!(
            left.spans,
            vec![
                crate::merge::model::CellSpan::text("keep "),
                crate::merge::model::CellSpan::changed("old"),
                crate::merge::model::CellSpan::text(" word"),
            ]
        );
        assert_eq!(
            right.spans,
            vec![
                crate::merge::model::CellSpan::text("keep "),
                crate::merge::model::CellSpan::changed("new"),
                crate::merge::model::CellSpan::text(" word"),
            ]
        );
    }

    #[test]
    fn hit_test_resolves_hunk_sides_divider_headers_folds_and_unified_rows() {
        use super::HitTarget;
        use crate::merge::model::DiffSide;

        let mut buf = String::new();
        for i in 1..=12 {
            buf.push_str(&format!("ctx {i}\n"));
        }
        buf.push_str("buffer line\n");
        let disk = buf.replace("buffer line\n", "disk line\n");
        let model = MergeModel::new(Rope::from(buf.as_str()), Rope::from(disk.as_str()), None);

        // Side-by-side mode (width 100, height 24 -> 2 header rows).
        let wide = build_layout(&model, 100);
        let LayoutMode::SideBySide { divider_x, .. } = wide.mode else {
            panic!("expected side-by-side");
        };
        let header_rows = wide.header_rows(24);
        assert_eq!(wide.hit_test(5, 0, 0, 24), None);
        assert_eq!(wide.hit_test(5, 23, 0, 24), None);

        let fold_screen_y = header_rows + wide.fold_row[0] as u16;
        assert_eq!(
            wide.hit_test(10, fold_screen_y, 0, 24),
            Some(HitTarget::FoldBar { fold_id: 0 })
        );

        let hunk_header_y = header_rows + wide.hunk_first_row[0] as u16;
        assert_eq!(
            wide.hit_test(10, hunk_header_y, 0, 24),
            Some(HitTarget::HunkHeader { hunk_index: 0 })
        );

        let hunk_line_y = hunk_header_y + 1;
        assert_eq!(
            wide.hit_test(divider_x - 1, hunk_line_y, 0, 24),
            Some(HitTarget::HunkSide {
                hunk_index: 0,
                side: DiffSide::Buffer,
            })
        );
        assert_eq!(
            wide.hit_test(divider_x, hunk_line_y, 0, 24),
            Some(HitTarget::HunkHeader { hunk_index: 0 })
        );
        assert_eq!(
            wide.hit_test(divider_x + 1, hunk_line_y, 0, 24),
            Some(HitTarget::HunkSide {
                hunk_index: 0,
                side: DiffSide::Disk,
            })
        );

        // Unified mode (width 60 -> 1 header row): Buffer row then Disk row.
        let narrow = build_layout(&model, 60);
        let narrow_hdr = narrow.header_rows(24);
        let narrow_hunk = narrow.hunk_first_row[0];
        assert_eq!(
            narrow.hit_test(5, narrow_hdr + narrow_hunk as u16 + 1, 0, 24),
            Some(HitTarget::HunkSide {
                hunk_index: 0,
                side: DiffSide::Buffer,
            })
        );
        assert_eq!(
            narrow.hit_test(5, narrow_hdr + narrow_hunk as u16 + 2, 0, 24),
            Some(HitTarget::HunkSide {
                hunk_index: 0,
                side: DiffSide::Disk,
            })
        );
    }
}
