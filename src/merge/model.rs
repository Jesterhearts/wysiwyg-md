//! Pure data model, fold planning, and lossless text merge for the interactive
//! buffer-vs-disk merge editor.

use std::collections::HashSet;
use std::ops::Range;
use std::sync::Arc;

use crop::Rope;
use md_syntax::DocumentTree;
use md_syntax::SyntaxKind;
use unicode_segmentation::UnicodeSegmentation;

use crate::diff::DiffSegment;
use crate::diff::diff_segments;
use crate::diff::raw_line_count;

/// Context lines kept visible above and below each diff hunk.
pub const CONTEXT_LINES: usize = 3;

/// Minimum hidden line count required before an unchanged gap collapses into a
/// fold bar.
pub const MIN_FOLD_LINES: usize = 3;

/// Side of a buffer-vs-disk comparison.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffSide {
    Buffer,
    Disk,
}

/// Concrete resolution chosen for a single diff hunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HunkChoice {
    Buffer,
    Disk,
    BothBufferFirst,
    BothDiskFirst,
}

impl HunkChoice {
    /// Short badge label displayed in a hunk header row.
    pub const fn badge(self) -> &'static str {
        match self {
            Self::Buffer => "BUFFER",
            Self::Disk => "DISK",
            Self::BothBufferFirst => "BOTH: BUFFER FIRST",
            Self::BothDiskFirst => "BOTH: DISK FIRST",
        }
    }
}

/// Decision state for a single diff hunk. Hunks start [`Self::Undecided`] and
/// must all be [`Self::Decided`] before a merge can be previewed or applied.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HunkDecision {
    #[default]
    Undecided,
    Decided(HunkChoice),
}

impl HunkDecision {
    pub const fn choice(self) -> Option<HunkChoice> {
        match self {
            Self::Undecided => None,
            Self::Decided(choice) => Some(choice),
        }
    }

    pub const fn is_decided(self) -> bool {
        matches!(self, Self::Decided(_))
    }

    pub const fn badge(self) -> &'static str {
        match self {
            Self::Undecided => "UNDECIDED",
            Self::Decided(choice) => choice.badge(),
        }
    }
}

/// Summary counts of decided hunks shown in the Stage 2 preview header.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DecisionCounts {
    pub buffer: usize,
    pub disk: usize,
    pub both: usize,
}

/// Visual classification for one text run inside a diff pane cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CellSpanKind {
    /// Literal unchanged document text.
    Text,
    /// Literal document text highlighted as an intraline change.
    ChangedText,
    /// Editor-synthesized metadata marker (tab arrow, trailing-space dot,
    /// UTF-8 BOM tag, or escaped control character).
    Marker,
}

/// One styled text run inside a diff pane cell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CellSpan {
    pub text: String,
    pub kind: CellSpanKind,
}

#[cfg(test)]
impl CellSpan {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            kind: CellSpanKind::Text,
        }
    }

    pub fn marker(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            kind: CellSpanKind::Marker,
        }
    }

    pub fn changed(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            kind: CellSpanKind::ChangedText,
        }
    }
}

/// Collapsible interior span of an unchanged diff segment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FoldGap {
    pub id: usize,
    pub segment_index: usize,
    pub buffer_lines: Range<usize>,
    pub disk_lines: Range<usize>,
    pub section_hint: Option<Arc<str>>,
}

/// Pure state holding buffer/disk snapshots, diff segments, per-hunk
/// decisions, and collapsed-section toggles.
pub struct MergeModel {
    pub buffer: Rope,
    pub disk: Rope,
    pub segments: Vec<DiffSegment>,
    pub decisions: Vec<HunkDecision>,
    pub folds: Vec<FoldGap>,
    expanded_folds: HashSet<usize>,
}

impl MergeModel {
    pub fn new(
        buffer: Rope,
        disk: Rope,
        buffer_tree: Option<&DocumentTree>,
    ) -> Self {
        let segments = diff_segments(&buffer, &disk);
        let hunk_count = segments
            .iter()
            .filter(|seg| matches!(seg, DiffSegment::Hunk { .. }))
            .count();
        let headings = buffer_tree
            .map(|tree| collect_headings(&buffer, tree))
            .unwrap_or_default();
        let folds = plan_folds(&segments, hunk_count, &headings);
        Self {
            buffer,
            disk,
            segments,
            decisions: vec![HunkDecision::Undecided; hunk_count],
            folds,
            expanded_folds: HashSet::new(),
        }
    }

    pub fn hunk_count(&self) -> usize {
        self.decisions.len()
    }

    pub fn undecided_count(&self) -> usize {
        self.decisions.iter().filter(|d| !d.is_decided()).count()
    }

    pub fn decision_counts(&self) -> DecisionCounts {
        let mut counts = DecisionCounts::default();
        for decision in &self.decisions {
            match decision.choice() {
                Some(HunkChoice::Buffer) => counts.buffer += 1,
                Some(HunkChoice::Disk) => counts.disk += 1,
                Some(HunkChoice::BothBufferFirst | HunkChoice::BothDiskFirst) => counts.both += 1,
                None => {}
            }
        }
        counts
    }

    pub fn decision(
        &self,
        hunk_index: usize,
    ) -> HunkDecision {
        self.decisions
            .get(hunk_index)
            .copied()
            .unwrap_or(HunkDecision::Undecided)
    }

    pub fn set_decision(
        &mut self,
        hunk_index: usize,
        choice: HunkChoice,
    ) -> bool {
        let Some(slot) = self.decisions.get_mut(hunk_index) else {
            return false;
        };
        let next = HunkDecision::Decided(choice);
        if *slot == next {
            return false;
        }
        *slot = next;
        true
    }

    pub fn set_all(
        &mut self,
        choice: HunkChoice,
    ) -> bool {
        let next = HunkDecision::Decided(choice);
        let mut changed = false;
        for slot in &mut self.decisions {
            if *slot != next {
                *slot = next;
                changed = true;
            }
        }
        changed
    }

    /// Returns the first undecided hunk index starting at `start` (wrapping
    /// around), or `None` when every hunk has been decided.
    pub fn next_undecided(
        &self,
        start: usize,
    ) -> Option<usize> {
        let count = self.decisions.len();
        if count == 0 {
            return None;
        }
        let start = start % count;
        (start..count)
            .chain(0..start)
            .find(|&i| !self.decisions[i].is_decided())
    }

    pub fn fold_for_segment(
        &self,
        segment_index: usize,
    ) -> Option<&FoldGap> {
        self.folds
            .binary_search_by_key(&segment_index, |f| f.segment_index)
            .ok()
            .map(|idx| &self.folds[idx])
    }

    pub fn is_fold_expanded(
        &self,
        fold_id: usize,
    ) -> bool {
        self.expanded_folds.contains(&fold_id)
    }

    pub fn toggle_fold(
        &mut self,
        fold_id: usize,
    ) -> bool {
        if fold_id >= self.folds.len() {
            return false;
        }
        if !self.expanded_folds.remove(&fold_id) {
            self.expanded_folds.insert(fold_id);
        }
        true
    }

    pub fn toggle_all_folds(&mut self) -> bool {
        if self.folds.is_empty() {
            return false;
        }
        if self.expanded_folds.len() == self.folds.len() {
            self.expanded_folds.clear();
        } else {
            for fold in &self.folds {
                self.expanded_folds.insert(fold.id);
            }
        }
        true
    }

    /// Returns the merged text using `newline` line endings when every hunk
    /// has been decided, or `None` if any hunk is still
    /// [`HunkDecision::Undecided`].
    pub fn try_merge(
        &self,
        newline: &str,
    ) -> Option<String> {
        let choices: Vec<HunkChoice> = self
            .decisions
            .iter()
            .map(|d| d.choice())
            .collect::<Option<Vec<_>>>()?;
        Some(merge_text(
            &self.buffer,
            &self.disk,
            &self.segments,
            &choices,
            newline,
        ))
    }

    /// Returns the raw line text for 0-based `line` of `side` with any trailing
    /// `\r\n` or `\n` stripped.
    pub fn stripped_line(
        &self,
        side: DiffSide,
        line: usize,
    ) -> String {
        let rope = match side {
            DiffSide::Buffer => &self.buffer,
            DiffSide::Disk => &self.disk,
        };
        let raw = raw_line_slice(rope, line).to_string();
        strip_line_ending(&raw).to_owned()
    }

    /// Returns the display spans for 0-based raw `line` of `side` (stripping
    /// trailing `\r\n` or `\n`).
    ///
    /// Synthesized whitespace markers (`→   `, `·`), UTF-8 BOM (`[BOM]`), and
    /// escaped control characters are tagged [`CellSpanKind::Marker`] so the
    /// renderer styles them distinctly from literal document text. Consistent
    /// with `ARCHITECTURE.md`, arbitrary other invisible Unicode codepoints are
    /// not escaped.
    pub fn display_line_spans(
        &self,
        side: DiffSide,
        line: usize,
        visible_whitespace: bool,
    ) -> Vec<CellSpan> {
        self.display_line_spans_with_changes(side, line, visible_whitespace, &[])
    }

    /// Like [`Self::display_line_spans`], additionally tagging literal text
    /// inside sorted, non-overlapping `changed` byte ranges (indexed into the
    /// stripped line body) as [`CellSpanKind::ChangedText`].
    pub fn display_line_spans_with_changes(
        &self,
        side: DiffSide,
        line: usize,
        visible_whitespace: bool,
        changed: &[Range<usize>],
    ) -> Vec<CellSpan> {
        let body = self.stripped_line(side, line);
        let trailing_spaces = if visible_whitespace {
            body.bytes().rev().take_while(|&b| b == b' ').count()
        } else {
            0
        };
        let main_end = body.len() - trailing_spaces;
        let mut spans: Vec<CellSpan> = Vec::new();
        let push_span = |spans: &mut Vec<CellSpan>, kind: CellSpanKind, piece: &str| {
            if piece.is_empty() {
                return;
            }
            if let Some(last) = spans.last_mut()
                && last.kind == kind
            {
                last.text.push_str(piece);
            } else {
                spans.push(CellSpan {
                    text: piece.to_owned(),
                    kind,
                });
            }
        };
        let mut buf = [0u8; 4];
        let mut change_idx = 0usize;
        for (byte_idx, grapheme) in body[..main_end].grapheme_indices(true) {
            let grapheme_end = byte_idx + grapheme.len();
            while changed
                .get(change_idx)
                .is_some_and(|range| range.end <= byte_idx)
            {
                change_idx += 1;
            }
            let text_kind = if changed
                .get(change_idx)
                .is_some_and(|range| range.start < grapheme_end && byte_idx < range.end)
            {
                CellSpanKind::ChangedText
            } else {
                CellSpanKind::Text
            };
            match grapheme {
                "\u{FEFF}" => push_span(&mut spans, CellSpanKind::Marker, "[BOM]"),
                "\t" if visible_whitespace => {
                    push_span(&mut spans, CellSpanKind::Marker, "\u{2192}   ")
                }
                "\t" => push_span(&mut spans, text_kind, "    "),
                g if g.chars().any(char::is_control) => {
                    for ch in g.chars() {
                        if ch.is_control() {
                            let escaped = ch.escape_default().to_string();
                            push_span(&mut spans, CellSpanKind::Marker, &escaped);
                        } else {
                            push_span(&mut spans, text_kind, ch.encode_utf8(&mut buf));
                        }
                    }
                }
                g => push_span(&mut spans, text_kind, g),
            }
        }
        if trailing_spaces > 0 {
            push_span(
                &mut spans,
                CellSpanKind::Marker,
                &"\u{00B7}".repeat(trailing_spaces),
            );
        }
        spans
    }

    /// Returns true when any line in a hunk contains tabs or trailing spaces so
    /// whitespace-significant Markdown changes (indentation and hard line
    /// breaks) stay visible even alongside other edits.
    pub fn hunk_needs_visible_whitespace(
        &self,
        buffer_lines: &Range<usize>,
        disk_lines: &Range<usize>,
    ) -> bool {
        let has_ws = |rope: &Rope, range: &Range<usize>| {
            range.clone().any(|line| {
                let raw = raw_line_slice(rope, line).to_string();
                let body = strip_line_ending(&raw);
                body.ends_with(' ') || body.contains('\t')
            })
        };
        has_ws(&self.buffer, buffer_lines) || has_ws(&self.disk, disk_lines)
    }
}

fn strip_line_ending(raw: &str) -> &str {
    if let Some(body) = raw.strip_suffix("\r\n") {
        body
    } else if let Some(body) = raw.strip_suffix('\n') {
        body
    } else {
        raw
    }
}

/// Reconstructs the merged text from `buffer`, `disk`, `segments`, and one
/// [`HunkChoice`] per hunk, normalizing line endings to `newline` (the active
/// tab's convention) while preserving whether the final emitted line ended
/// with a newline so trailing blank lines chosen from either side are never
/// dropped.
pub fn merge_text(
    buffer: &Rope,
    disk: &Rope,
    segments: &[DiffSegment],
    choices: &[HunkChoice],
    newline: &str,
) -> String {
    let mut out = String::with_capacity(buffer.byte_len().max(disk.byte_len()));
    let mut has_line = false;
    let mut last_ended_with_nl = false;
    for seg in segments {
        match seg {
            DiffSegment::Unchanged { buffer: lines, .. } => {
                append_merged_lines(
                    &mut out,
                    &mut has_line,
                    &mut last_ended_with_nl,
                    buffer,
                    lines.clone(),
                    newline,
                );
            }
            DiffSegment::Hunk {
                index,
                buffer: b_lines,
                disk: d_lines,
            } => match choices[*index] {
                HunkChoice::Buffer => {
                    if b_lines.is_empty() && b_lines.end == raw_line_count(buffer) {
                        last_ended_with_nl = rope_ends_with_newline(buffer);
                    } else {
                        append_merged_lines(
                            &mut out,
                            &mut has_line,
                            &mut last_ended_with_nl,
                            buffer,
                            b_lines.clone(),
                            newline,
                        );
                    }
                }
                HunkChoice::Disk => {
                    if d_lines.is_empty() && d_lines.end == raw_line_count(disk) {
                        last_ended_with_nl = rope_ends_with_newline(disk);
                    } else {
                        append_merged_lines(
                            &mut out,
                            &mut has_line,
                            &mut last_ended_with_nl,
                            disk,
                            d_lines.clone(),
                            newline,
                        );
                    }
                }
                HunkChoice::BothBufferFirst => {
                    append_merged_lines(
                        &mut out,
                        &mut has_line,
                        &mut last_ended_with_nl,
                        buffer,
                        b_lines.clone(),
                        newline,
                    );
                    append_merged_lines(
                        &mut out,
                        &mut has_line,
                        &mut last_ended_with_nl,
                        disk,
                        d_lines.clone(),
                        newline,
                    );
                }
                HunkChoice::BothDiskFirst => {
                    append_merged_lines(
                        &mut out,
                        &mut has_line,
                        &mut last_ended_with_nl,
                        disk,
                        d_lines.clone(),
                        newline,
                    );
                    append_merged_lines(
                        &mut out,
                        &mut has_line,
                        &mut last_ended_with_nl,
                        buffer,
                        b_lines.clone(),
                        newline,
                    );
                }
            },
        }
    }
    if has_line && !choices.is_empty() && choices.iter().all(|c| *c == HunkChoice::Disk) {
        last_ended_with_nl = rope_ends_with_newline(disk);
    }
    if has_line && last_ended_with_nl {
        out.push_str(newline);
    }
    out
}

fn append_merged_lines(
    out: &mut String,
    has_line: &mut bool,
    last_ended_with_nl: &mut bool,
    rope: &Rope,
    lines: Range<usize>,
    newline: &str,
) {
    for line in lines {
        if *has_line {
            out.push_str(newline);
        }
        let raw = raw_line_slice(rope, line).to_string();
        *last_ended_with_nl = raw.ends_with('\n');
        out.push_str(strip_line_ending(&raw));
        *has_line = true;
    }
}

fn rope_ends_with_newline(rope: &Rope) -> bool {
    let len = rope.byte_len();
    len > 0 && rope.byte(len - 1) == b'\n'
}

fn raw_line_slice(
    rope: &Rope,
    line: usize,
) -> crop::RopeSlice<'_> {
    let start = rope.byte_of_line(line);
    let end = if line + 1 < raw_line_count(rope) {
        rope.byte_of_line(line + 1)
    } else {
        rope.byte_len()
    };
    rope.byte_slice(start..end)
}

fn plan_folds(
    segments: &[DiffSegment],
    hunk_count: usize,
    headings: &[(usize, Arc<str>)],
) -> Vec<FoldGap> {
    if hunk_count == 0 {
        return Vec::new();
    }
    let mut folds = Vec::new();
    for (seg_idx, seg) in segments.iter().enumerate() {
        let DiffSegment::Unchanged { buffer, disk } = seg else {
            continue;
        };
        let keep_top = if seg_idx == 0 { 0 } else { CONTEXT_LINES };
        let keep_bottom = if seg_idx + 1 == segments.len() {
            0
        } else {
            CONTEXT_LINES
        };
        let len = buffer.len();
        if len < keep_top + keep_bottom + MIN_FOLD_LINES {
            continue;
        }
        let hidden_buffer = (buffer.start + keep_top)..(buffer.end - keep_bottom);
        let hidden_disk = (disk.start + keep_top)..(disk.end - keep_bottom);
        let section_hint = nearest_heading(headings, hidden_buffer.start);
        folds.push(FoldGap {
            id: folds.len(),
            segment_index: seg_idx,
            buffer_lines: hidden_buffer,
            disk_lines: hidden_disk,
            section_hint,
        });
    }
    folds
}

fn collect_headings(
    buffer: &Rope,
    tree: &DocumentTree,
) -> Vec<(usize, Arc<str>)> {
    let mut out = Vec::new();
    let max_byte = buffer.byte_len();
    for node in tree.root().children() {
        if node.kind() != SyntaxKind::Heading {
            continue;
        }
        let Some(info) = node.heading_info() else {
            continue;
        };
        let start = info.range.start().min(max_byte);
        let line = buffer.line_of_byte(start);
        let content_start = info.content.start().min(max_byte);
        let content_end = info.content.end().min(max_byte);
        if content_start >= content_end {
            continue;
        }
        let raw = buffer.byte_slice(content_start..content_end).to_string();
        let trimmed = raw.lines().next().unwrap_or("").trim().replace('\t', " ");
        if trimmed.is_empty() {
            continue;
        }
        let hashes = "#".repeat(info.level.as_usize().clamp(1, 6));
        out.push((line, Arc::from(format!("{hashes} {trimmed}"))));
    }
    out
}

fn nearest_heading(
    headings: &[(usize, Arc<str>)],
    before_line: usize,
) -> Option<Arc<str>> {
    let pos = headings.partition_point(|(line, _)| *line <= before_line);
    pos.checked_sub(1).map(|idx| Arc::clone(&headings[idx].1))
}

#[cfg(test)]
mod tests {
    use crop::Rope;
    use md_syntax::DocumentTree;

    use super::CONTEXT_LINES;
    use super::HunkChoice;
    use super::HunkDecision;
    use super::MergeModel;
    use crate::markdown::md_syntax_options;

    #[test]
    fn hunks_start_undecided_and_block_merge_until_all_decided() {
        let buffer = Rope::from("a\nold1\nc\nold2\ne\n");
        let disk = Rope::from("a\nnew1\nc\nnew2\ne\n");
        let mut model = MergeModel::new(buffer.clone(), disk.clone(), None);
        assert_eq!(model.hunk_count(), 2);
        assert_eq!(model.undecided_count(), 2);
        assert_eq!(model.try_merge("\n"), None);

        assert!(model.set_decision(0, HunkChoice::Disk));
        assert_eq!(model.undecided_count(), 1);
        assert_eq!(model.next_undecided(0), Some(1));
        assert_eq!(model.try_merge("\n"), None);

        assert!(model.set_decision(1, HunkChoice::Buffer));
        assert_eq!(model.undecided_count(), 0);
        assert_eq!(model.next_undecided(0), None);
        assert_eq!(
            model.try_merge("\n").as_deref(),
            Some("a\nnew1\nc\nold2\ne\n")
        );
    }

    #[test]
    fn merge_normalizes_output_to_tab_newline_convention() {
        let buffer = Rope::from("one\ntwo\nthree\n");
        let disk = Rope::from("one\r\nTWO\r\nthree\r\n");
        let mut model = MergeModel::new(buffer, disk, None);
        assert_eq!(model.hunk_count(), 1);

        model.set_all(HunkChoice::Buffer);
        assert_eq!(model.try_merge("\n").as_deref(), Some("one\ntwo\nthree\n"));

        model.set_all(HunkChoice::Disk);
        assert_eq!(model.try_merge("\n").as_deref(), Some("one\nTWO\nthree\n"));
        assert_eq!(
            model.try_merge("\r\n").as_deref(),
            Some("one\r\nTWO\r\nthree\r\n")
        );
    }

    #[test]
    fn both_choices_concatenate_in_order_and_preserve_trailing_newline_state() {
        let buffer = Rope::from("head\nbuf_tail");
        let disk = Rope::from("head\ndisk_tail");
        let mut model = MergeModel::new(buffer, disk, None);
        assert_eq!(model.hunk_count(), 1);

        model.set_decision(0, HunkChoice::BothBufferFirst);
        assert_eq!(
            model.try_merge("\n").as_deref(),
            Some("head\nbuf_tail\ndisk_tail")
        );

        model.set_decision(0, HunkChoice::BothDiskFirst);
        assert_eq!(
            model.try_merge("\n").as_deref(),
            Some("head\ndisk_tail\nbuf_tail")
        );

        // Selecting a trailing blank line from disk preserves that blank line
        // even when the original buffer had no trailing newline.
        let mut blank = MergeModel::new(Rope::from("a"), Rope::from("a\n\n"), None);
        assert_eq!(blank.hunk_count(), 1);
        blank.set_decision(0, HunkChoice::Disk);
        assert_eq!(blank.try_merge("\n").as_deref(), Some("a\n\n"));
        blank.set_decision(0, HunkChoice::Buffer);
        assert_eq!(blank.try_merge("\n").as_deref(), Some("a"));
    }

    #[test]
    fn long_unchanged_sections_plan_folds_with_context_and_heading_hints() {
        let mut buf = String::from("# Setup\n");
        for i in 1..=20 {
            buf.push_str(&format!("line {i}\n"));
        }
        buf.push_str("old value\n");
        for i in 22..=40 {
            buf.push_str(&format!("line {i}\n"));
        }
        let disk = buf.replace("old value\n", "new value\n");
        let rope = Rope::from(buf.as_str());
        let tree = DocumentTree::from_str(&buf, md_syntax_options());
        let mut model = MergeModel::new(rope, Rope::from(disk.as_str()), Some(&tree));

        assert_eq!(model.hunk_count(), 1);
        assert_eq!(model.folds.len(), 2);
        // Leading unchanged segment folds up to CONTEXT_LINES before hunk 0.
        assert_eq!(model.folds[0].buffer_lines.start, 0);
        assert_eq!(model.folds[0].buffer_lines.end, 21 - CONTEXT_LINES);
        assert_eq!(model.folds[0].section_hint.as_deref(), Some("# Setup"));
        // Trailing unchanged segment leaves CONTEXT_LINES after hunk 0.
        assert_eq!(model.folds[1].buffer_lines.start, 22 + CONTEXT_LINES);

        assert!(!model.is_fold_expanded(0));
        assert!(model.toggle_fold(0));
        assert!(model.is_fold_expanded(0));
        assert!(model.toggle_all_folds());
        assert!(model.is_fold_expanded(1));
        assert!(model.toggle_all_folds());
        assert!(!model.is_fold_expanded(0));
        assert!(!model.is_fold_expanded(1));
        assert_eq!(model.decision(0), HunkDecision::Undecided);
    }

    #[test]
    fn whitespace_only_hunks_and_bom_render_distinct_markers() {
        let tab_vs_spaces = MergeModel::new(Rope::from("\titem\n"), Rope::from("    item\n"), None);
        assert!(tab_vs_spaces.hunk_needs_visible_whitespace(&(0..1), &(0..1)));
        let left = tab_vs_spaces.display_line_spans(super::DiffSide::Buffer, 0, true);
        let right = tab_vs_spaces.display_line_spans(super::DiffSide::Disk, 0, true);
        assert_eq!(
            left,
            vec![
                super::CellSpan::marker("\u{2192}   "),
                super::CellSpan::text("item")
            ]
        );
        assert_eq!(right, vec![super::CellSpan::text("    item")]);

        // Trailing space marker is tagged as Marker, distinct from a literal
        // middle dot tagged as Text.
        let trailing = MergeModel::new(Rope::from("hello\u{00B7}\n"), Rope::from("hello \n"), None);
        assert!(trailing.hunk_needs_visible_whitespace(&(0..1), &(0..1)));
        let left = trailing.display_line_spans(super::DiffSide::Buffer, 0, true);
        let right = trailing.display_line_spans(super::DiffSide::Disk, 0, true);
        assert_eq!(left, vec![super::CellSpan::text("hello\u{00B7}")]);
        assert_eq!(
            right,
            vec![
                super::CellSpan::text("hello"),
                super::CellSpan::marker("\u{00B7}")
            ]
        );

        // Text changes paired with trailing spaces also reveal the trailing
        // spaces.
        let mixed = MergeModel::new(Rope::from("old text\n"), Rope::from("new text  \n"), None);
        assert!(mixed.hunk_needs_visible_whitespace(&(0..1), &(0..1)));

        // UTF-8 BOM renders as a distinct marker span so BOM-only diffs stay
        // visible.
        let bom = MergeModel::new(Rope::from("title\n"), Rope::from("\u{FEFF}title\n"), None);
        assert_eq!(bom.hunk_count(), 1);
        assert_eq!(
            bom.display_line_spans(super::DiffSide::Disk, 0, false),
            vec![
                super::CellSpan::marker("[BOM]"),
                super::CellSpan::text("title")
            ]
        );

        // Distinct control characters render distinct marker escapes so users
        // can tell them apart.
        let ctrl = MergeModel::new(Rope::from("a\u{000B}b\n"), Rope::from("a\u{000C}b\n"), None);
        assert_eq!(ctrl.hunk_count(), 1);
        let left_ctrl = ctrl.display_line_spans(super::DiffSide::Buffer, 0, false);
        let right_ctrl = ctrl.display_line_spans(super::DiffSide::Disk, 0, false);
        assert_eq!(
            left_ctrl,
            vec![
                super::CellSpan::text("a"),
                super::CellSpan::marker("\\u{b}"),
                super::CellSpan::text("b"),
            ]
        );
        assert_eq!(
            right_ctrl,
            vec![
                super::CellSpan::text("a"),
                super::CellSpan::marker("\\u{c}"),
                super::CellSpan::text("b"),
            ]
        );
        assert_ne!(left_ctrl, right_ctrl);

        // Intraline changed byte ranges split literal text into Text and
        // ChangedText spans cleanly.
        let model = MergeModel::new(
            Rope::from("hello old world\n"),
            Rope::from("hello new world\n"),
            None,
        );
        assert_eq!(
            model.display_line_spans_with_changes(
                super::DiffSide::Buffer,
                0,
                false,
                std::slice::from_ref(&(6..9))
            ),
            vec![
                super::CellSpan::text("hello "),
                super::CellSpan::changed("old"),
                super::CellSpan::text(" world"),
            ]
        );

        // Even a mid-cluster changed range expands to cover the whole grapheme
        // cluster so combining accents are never split off.
        let combining = MergeModel::new(Rope::from("cafe\u{0301}\n"), Rope::from("cafe\n"), None);
        assert_eq!(
            combining.display_line_spans_with_changes(
                super::DiffSide::Buffer,
                0,
                false,
                std::slice::from_ref(&(4..6))
            ),
            vec![
                super::CellSpan::text("caf"),
                super::CellSpan::changed("e\u{0301}"),
            ]
        );
    }

    #[test]
    fn trailing_deletion_preserves_selected_side_final_newline() {
        // Disk deletes trailing line and has no final newline.
        let mut no_nl = MergeModel::new(Rope::from("a\nb"), Rope::from("a"), None);
        assert_eq!(no_nl.hunk_count(), 1);
        no_nl.set_decision(0, HunkChoice::Disk);
        assert_eq!(no_nl.try_merge("\n").as_deref(), Some("a"));

        // Disk deletes trailing line and keeps a final newline.
        let mut with_nl = MergeModel::new(Rope::from("a\nb"), Rope::from("a\n"), None);
        assert_eq!(with_nl.hunk_count(), 1);
        with_nl.set_decision(0, HunkChoice::Disk);
        assert_eq!(with_nl.try_merge("\n").as_deref(), Some("a\n"));

        // BothBufferFirst keeps the buffer's trailing line newline state.
        with_nl.set_decision(0, HunkChoice::BothBufferFirst);
        assert_eq!(with_nl.try_merge("\n").as_deref(), Some("a\nb"));

        // Multibyte final character without a trailing newline must not panic.
        let mut multibyte = MergeModel::new(Rope::from("café\nextra"), Rope::from("café"), None);
        assert_eq!(multibyte.hunk_count(), 1);
        multibyte.set_decision(0, HunkChoice::Disk);
        assert_eq!(multibyte.try_merge("\n").as_deref(), Some("café"));

        // Accepting all disk hunks preserves disk's final newline even when
        // the trailing segment is unchanged.
        let mut all_disk_add_nl =
            MergeModel::new(Rope::from("old\ntail"), Rope::from("new\ntail\n"), None);
        all_disk_add_nl.set_decision(0, HunkChoice::Disk);
        assert_eq!(
            all_disk_add_nl.try_merge("\n").as_deref(),
            Some("new\ntail\n")
        );

        let mut all_disk_drop_nl =
            MergeModel::new(Rope::from("old\ntail\n"), Rope::from("new\ntail"), None);
        all_disk_drop_nl.set_decision(0, HunkChoice::Disk);
        assert_eq!(
            all_disk_drop_nl.try_merge("\n").as_deref(),
            Some("new\ntail")
        );
    }
}
