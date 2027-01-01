use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation;

use super::Anchor;
use super::AnchorKind;
use super::BlockImageRow;
use super::BreakHighlight;
use super::CaretHint;
use super::DetailsRow;
use super::HiddenContainerStop;
use super::ImageHit;
use super::Page;
use super::Row;
use super::VerticalStep;
use super::measure_glyph;
use super::printable;
use crate::images::DecodeKey;
use crate::images::ImageMode;
use crate::images::ImageStore;
use crate::markdown::Link;
use crate::markdown::Target;
use crate::markdown::Task;
use crate::style::Effects;

impl Page<'_> {
    /// Synchronize visible and offscreen-margin image decodes with the store in
    /// displayed-row priority: images inside `top..top+height` are always
    /// admitted into the soft LRU cache, and offscreen margin images prefetch
    /// while soft cache capacity remains.
    pub fn prepare_visible_images(
        &self,
        store: &mut ImageStore,
        top: usize,
        height: u16,
    ) {
        let visible_rows: Vec<usize> = self.visible(top, height).map(|(i, _, _)| i).collect();
        let mut retained_ids = Vec::new();
        for &row_idx in &visible_rows {
            if let Some(BlockImageRow::Slice {
                image_id: Some(id), ..
            }) = self.rows[row_idx].block_image
                && !retained_ids.contains(&id)
            {
                retained_ids.push(id);
            }
        }
        if self.decode_keys.is_empty() {
            store.sync_frame_decodes(&[], &[], &retained_ids);
            return;
        }
        let mut visible = Vec::new();
        let mut margin = Vec::new();
        let mut seen = vec![false; self.decode_keys.len()];
        let mut collect_row = |row: &Row<'_>, include_labels: bool, target: &mut Vec<usize>| {
            if let Some(block) = &row.block_image {
                let key = match block {
                    BlockImageRow::Slice {
                        decode_key: Some(k),
                        ..
                    } => Some(*k),
                    BlockImageRow::Label {
                        decode_key: Some(k),
                        ..
                    } if include_labels => Some(*k),
                    _ => None,
                };
                if let Some(k) = key
                    && !seen[k]
                {
                    seen[k] = true;
                    target.push(k);
                }
            }
            for inline in &row.inline_images {
                if let Some(k) = inline.decode_key
                    && !seen[k]
                {
                    seen[k] = true;
                    target.push(k);
                }
            }
        };
        // Prioritize visible image boxes (block slices and inline images)
        // before label-only rows (captions or loading labels whose image rows
        // have scrolled above the viewport), then collect offscreen margin
        // images for bounded prefetch.
        for &row_idx in &visible_rows {
            collect_row(&self.rows[row_idx], false, &mut visible);
        }
        for &row_idx in &visible_rows {
            collect_row(&self.rows[row_idx], true, &mut visible);
        }
        for row in &self.rows {
            collect_row(row, true, &mut margin);
        }
        let visible_keys: Vec<&DecodeKey> = visible.iter().map(|&i| &self.decode_keys[i]).collect();
        let margin_keys: Vec<&DecodeKey> = margin.iter().map(|&i| &self.decode_keys[i]).collect();
        store.sync_frame_decodes(&visible_keys, &margin_keys, &retained_ids);
    }

    pub fn row_above(
        &self,
        index: usize,
    ) -> Option<usize> {
        (0..index).rev().find(|&i| !self.rows[i].preview_only)
    }

    pub fn row_below(
        &self,
        index: usize,
    ) -> Option<usize> {
        (index + 1..self.rows.len()).find(|&i| !self.rows[i].preview_only)
    }

    /// Moves one visual step up or down from `index` at column `x`.
    ///
    /// When `include_hidden` is true, stops on collapsed standalone HTML
    /// container tag lines that lie between `index` and the next editable row
    /// (or past the last row at EOF) so the next frame reveals their tags.
    pub fn step_vertical(
        &self,
        index: usize,
        x: u16,
        down: bool,
        include_hidden: bool,
    ) -> Option<VerticalStep> {
        if down {
            let next = self.row_below(index);
            if include_hidden {
                let max_slot = next.unwrap_or(self.rows.len());
                let pos = self
                    .hidden_container_stops
                    .partition_point(|stop| stop.row_slot <= index);
                if let Some(&stop) = self.hidden_container_stops.get(pos)
                    && stop.row_slot <= max_slot
                {
                    return Some(VerticalStep::HiddenLine {
                        offset: self.hit_hidden_stop(stop, x),
                    });
                }
            }
            next.map(|row| VerticalStep::Row {
                row,
                offset: self.rows[row].hit(x),
            })
        } else {
            let prev = self.row_above(index);
            if include_hidden {
                let min_slot = prev.map_or(0, |row| row + 1);
                let pos = self
                    .hidden_container_stops
                    .partition_point(|stop| stop.row_slot <= index);
                if let Some(last) = pos.checked_sub(1) {
                    let stop = self.hidden_container_stops[last];
                    if stop.row_slot >= min_slot {
                        return Some(VerticalStep::HiddenLine {
                            offset: self.hit_hidden_stop(stop, x),
                        });
                    }
                }
            }
            prev.map(|row| VerticalStep::Row {
                row,
                offset: self.rows[row].hit(x),
            })
        }
    }

    fn hit_hidden_stop(
        &self,
        stop: HiddenContainerStop,
        x: u16,
    ) -> usize {
        // Design rationale: map `x` across the hidden tag line as a single
        // unwrapped line relative to `prose_margin` instead of running a
        // separate wrap/alignment layout pass. In narrow viewports where a
        // standalone tag wraps across multiple rows, stepping Up may land on
        // an earlier wrapped row, keeping `Page` free of duplicate wrapping
        // machinery and layout state.
        let local_start = stop.start.saturating_sub(self.start);
        let local_end = stop
            .content_end
            .saturating_sub(self.start)
            .min(self.source.len());
        if local_start >= local_end {
            return stop.start;
        }
        let target_col = x.saturating_sub(self.prose_margin);
        let slice = &self.source[local_start..local_end];
        let mut col = 0u16;
        for (rel, grapheme) in slice.grapheme_indices(true) {
            let text = printable(grapheme);
            let width = u16::from(measure_glyph(text, self.explicit_width).base_width);
            if col >= target_col || col.saturating_add(width) > target_col {
                return stop.start + rel;
            }
            col = col.saturating_add(width);
        }
        stop.content_end
    }

    pub fn page_jump(
        &self,
        down: bool,
        height: u16,
    ) -> (usize, u16) {
        let (row, x) = self.caret;
        // Keep one row of context unless only one row fits.
        let mut target = if down {
            self.visible(row, height)
                .last()
                .map_or(row, |(i, _, _)| i)
                .max(row + 1)
                .min(self.rows.len() - 1)
        } else {
            self.first_visible_above(row, height)
                .min(row.saturating_sub(1))
        };
        if self.rows[target].preview_only {
            target = if down {
                self.row_below(target)
                    .or_else(|| self.row_above(target))
                    .unwrap_or(row)
            } else {
                self.row_above(target)
                    .or_else(|| self.row_below(target))
                    .unwrap_or(row)
            };
        }
        (target, x)
    }

    pub fn image_at(
        &self,
        column: u16,
        (row_index, offset): (usize, usize),
    ) -> Option<&ImageHit> {
        let row = self.rows.get(row_index)?;
        if !row.contains_column(column) {
            return None;
        }
        if row.block_image.is_some() {
            let start = row.glyphs.first()?.offset;
            if offset != start {
                return None;
            }
            return self.image_hits.iter().find(|h| h.range.start == start);
        }
        if let Some(inline) = row
            .inline_images
            .iter()
            .find(|img| (img.x..img.x + img.cols).contains(&column))
        {
            if offset != inline.offset {
                return None;
            }
            return self
                .image_hits
                .iter()
                .find(|h| h.range.start == inline.offset);
        }
        self.image_hits.iter().find(|h| h.range.contains(&offset))
    }

    pub fn keeps_inline_reveal(
        &self,
        start: usize,
        cursor: usize,
    ) -> bool {
        self.image_hits.iter().any(|h| {
            h.mode == ImageMode::Inline
                && h.range.start == start
                && (h.range.start..=h.range.end).contains(&cursor)
        })
    }

    pub fn keeps_details_reveal(
        &self,
        open_tag_start: usize,
        cursor: usize,
    ) -> bool {
        self.revealed_details_headers.iter().any(|(start, range)| {
            *start == open_tag_start && (range.start..=range.end).contains(&cursor)
        })
    }

    pub fn details_header_at(
        &self,
        row_index: usize,
    ) -> Option<(usize, bool, bool)> {
        match self.rows.get(row_index)?.details_row.as_ref()? {
            DetailsRow::Header {
                open_tag_start,
                default_open,
                open,
                ..
            } => Some((*open_tag_start, *default_open, *open)),
            DetailsRow::Footer { .. } => None,
        }
    }

    pub fn anchor(
        &self,
        index: usize,
    ) -> Anchor {
        let group = self.groups.partition_point(|&(_, row)| row <= index) - 1;
        let (offset, first) = self.groups[group];
        Anchor {
            offset,
            kind: AnchorKind::Row(index - first),
        }
    }

    /// Builds a wrap-width-independent anchor for `index` so toggling prose
    /// mode preserves the visible source line or revealed preview slice on the
    /// next frame without running an extra layout pass.
    pub fn wrap_anchor(
        &self,
        index: usize,
    ) -> Anchor {
        let Some(row) = self.rows.get(index) else {
            return self.anchor(index.min(self.rows.len().saturating_sub(1)));
        };
        if row.preview_only {
            let anchor = self.anchor(index);
            let group_row = match anchor.kind {
                AnchorKind::Row(r) => r,
                _ => 0,
            };
            let group_start = index.saturating_sub(group_row);
            let first_preview = self.rows[group_start..=index]
                .iter()
                .position(|r| r.preview_only)
                .map_or(index, |rel| group_start + rel);
            return Anchor {
                offset: anchor.offset,
                kind: AnchorKind::PreviewRow(index.saturating_sub(first_preview)),
            };
        }
        if row.block_image.is_some() || row.table_end_x.is_some() {
            return self.anchor(index);
        }
        Anchor {
            offset: row.home(),
            kind: AnchorKind::SourceOffset,
        }
    }

    /// Finds the visual row index covering `offset`, skipping preview-only
    /// rows so scroll position maps accurately across wrap-width changes.
    fn row_for_offset(
        &self,
        offset: usize,
    ) -> usize {
        let mut best = 0;
        for (i, row) in self.rows.iter().enumerate() {
            if row.preview_only {
                continue;
            }
            if row.home() > offset {
                return best;
            }
            best = i;
            if offset < row.end {
                return i;
            }
        }
        best
    }

    /// Finds the visual row for `preview_row` (0-based within the preview-only
    /// tail of the group starting at `group_offset`), falling back to
    /// `row_for_offset(group_offset)` if no preview rows exist in that group.
    fn preview_row_in_group(
        &self,
        group_offset: usize,
        preview_row: usize,
    ) -> usize {
        if let Some(range) = self.group_rows(group_offset)
            && let Some(first_preview) =
                self.rows[range.clone()].iter().position(|r| r.preview_only)
        {
            let start = range.start + first_preview;
            let last = range.end.saturating_sub(1);
            return (start + preview_row).min(last);
        }
        self.row_for_offset(group_offset)
    }

    pub fn resolve(
        &self,
        anchor: Anchor,
    ) -> usize {
        let row = match anchor.kind {
            AnchorKind::Row(row) => row,
            AnchorKind::SourceOffset => return self.row_for_offset(anchor.offset),
            AnchorKind::PreviewRow(preview_row) => {
                return self.preview_row_in_group(anchor.offset, preview_row);
            }
        };
        let group = self
            .groups
            .partition_point(|&(offset, _)| offset < anchor.offset);
        if let Some(&(offset, first)) = self.groups.get(group)
            && offset == anchor.offset
        {
            // Clamp within this group's current rows so a collapsing block
            // (for example a loading image turning into a single error row)
            // stays on the block rather than jumping into unrelated lines.
            let last = self
                .groups
                .get(group + 1)
                .map_or(self.rows.len(), |&(_, next)| next)
                .saturating_sub(1);
            return (first + row).min(last);
        }
        // When a multiline image (block or inline) collapses, its interior
        // source lines no longer start their own groups. Map an anchor from
        // one of those lines onto the collapsed image's group before clamping.
        if let Some(prev_group) = group.checked_sub(1) {
            let &(_, prev_first) = &self.groups[prev_group];
            let prev_last = self
                .groups
                .get(group)
                .map_or(self.rows.len(), |&(_, next)| next)
                .saturating_sub(1);
            let has_collapsed = self.rows[prev_first..=prev_last].iter().any(|row| {
                row.block_image.is_some()
                    || !row.inline_images.is_empty()
                    || row.details_row.is_some()
            });
            if has_collapsed && anchor.offset <= self.rows[prev_last].end {
                return (prev_first + row).min(prev_last);
            }
        }
        match self.groups.get(group) {
            Some(&(_, first)) => first,
            None => self.rows.len() - 1,
        }
    }

    pub fn caret_hint(
        &self,
        index: usize,
        column: u16,
        cursor: usize,
    ) -> CaretHint {
        let row = &self.rows[index];
        CaretHint {
            anchor: self.anchor(index),
            column,
            wrap_end: row.wrapped
                && row.end == cursor
                && (column >= row.end_x() || row.hit(0) != row.end),
        }
    }

    fn group_rows(
        &self,
        offset: usize,
    ) -> Option<Range<usize>> {
        let group = self.groups.partition_point(|&(start, _)| start < offset);
        let &(start, first) = self.groups.get(group)?;
        if start != offset {
            return None;
        }
        let end = self
            .groups
            .get(group + 1)
            .map_or(self.rows.len(), |&(_, next)| next);
        Some(first..end)
    }

    pub fn prefer_hint(
        &mut self,
        preferred: Option<CaretHint>,
        cursor: usize,
    ) {
        let Some(hint) = preferred else {
            return;
        };
        let row = self.resolve(hint.anchor);
        if self.anchor(row) == hint.anchor {
            if self.rows[row].table_end_x.is_some() {
                self.prefer_position((row, hint.column), cursor);
                return;
            }
            if hint.wrap_end && self.rows[row].wrapped && self.rows[row].end == cursor {
                self.caret = (row, self.rows[row].end_x());
                return;
            }
        }
        // Revealing Markdown markers can insert earlier visual rows in the same
        // source line. When the user targeted a wrap-end boundary, find that
        // boundary within the reflowed group.
        if hint.wrap_end
            && let Some(range) = self.group_rows(hint.anchor.offset)
            && let Some(index) = range
                .into_iter()
                .find(|&i| self.rows[i].wrapped && self.rows[i].end == cursor)
        {
            self.caret = (index, self.rows[index].end_x());
        }
    }

    pub fn task_at(
        &self,
        column: u16,
        (row_index, offset): (usize, usize),
    ) -> Option<&Task> {
        let row = self.rows.get(row_index)?;
        if !row.contains_column(column)
            || row.preview_only
            || row.block_image.is_some()
            || row.details_row.is_some()
        {
            return None;
        }
        if !row
            .glyphs
            .iter()
            .any(|g| g.offset == offset && (g.x..g.x + g.width).contains(&column))
        {
            return None;
        }
        self.tasks
            .iter()
            .find(|task| !task.revealed && task.range.start == offset)
    }

    pub fn task_at_cursor(
        &self,
        cursor: usize,
    ) -> Option<&Task> {
        self.tasks
            .iter()
            .find(|task| !task.revealed && task.range.start == cursor)
    }

    /// Returns `true` when the cell at `(column, line)` falls on visually
    /// highlighted selection content.
    pub fn is_selected_at(
        &self,
        column: u16,
        line: u16,
        top: usize,
        height: u16,
    ) -> bool {
        if line >= height {
            return false;
        }
        let Some((_, row_y, row)) = self
            .visible(top, height)
            .find(|(_, y, row)| line < y + row.scale)
        else {
            return false;
        };
        if line == row_y
            && matches!(row.break_highlight, Some((x, BreakHighlight::Selected)) if column == x)
        {
            return true;
        }
        if let Some(block) = &row.block_image {
            return match block {
                BlockImageRow::Slice {
                    image_id,
                    cols,
                    selected: true,
                    ..
                } => {
                    let end = row.x.saturating_add(*cols);
                    if image_id.is_some() {
                        column >= row.x && column <= end
                    } else {
                        column >= row.x && column < end
                    }
                }
                BlockImageRow::Label { selected: true, .. } => row.contains_column(column),
                _ => false,
            };
        }
        if let Some(details) = &row.details_row {
            return match details {
                DetailsRow::Header { selected: true, .. }
                | DetailsRow::Footer { selected: true, .. } => row.contains_column(column),
                _ => false,
            };
        }
        if row
            .inline_images
            .iter()
            .any(|img| img.selected && (img.x..img.x + img.cols).contains(&column))
        {
            return true;
        }
        row.glyphs.iter().any(|g| {
            !g.text.is_empty() && g.selected && (g.x..g.x + g.width.max(1)).contains(&column)
        })
    }

    pub fn misspelling_at(
        &self,
        column: u16,
        (row_index, offset): (usize, usize),
    ) -> Option<&Range<usize>> {
        let row = self.rows.get(row_index)?;
        if !row.contains_column(column)
            || row.preview_only
            || row.block_image.is_some()
            || row.details_row.is_some()
        {
            return None;
        }
        let glyph = row.glyphs.iter().find(|g| {
            let width = g.width.max(1);
            g.offset == offset && (g.x..g.x + width).contains(&column)
        })?;
        if !glyph.misspelled {
            return None;
        }
        let idx = self.misspellings.partition_point(|r| r.end <= offset);
        self.misspellings
            .get(idx)
            .filter(|r| r.start <= offset && offset < r.end)
    }

    pub fn misspelling_at_cursor(
        &self,
        cursor: usize,
    ) -> Option<&Range<usize>> {
        let idx = self.misspellings.partition_point(|r| r.end < cursor);
        self.misspellings
            .get(idx)
            .filter(|r| r.start <= cursor && cursor <= r.end)
    }

    /// Computes a screen anchor `(column, row)` at the bottom edge of the
    /// visible misspelling so keyboard-opened suggestion menus open right below
    /// the misspelled word.
    pub fn misspelling_anchor(
        &self,
        range: &Range<usize>,
        top: usize,
        height: u16,
        y_offset: u16,
    ) -> Option<(u16, u16)> {
        for (_, y, row) in self.visible(top, height) {
            if row.preview_only || row.block_image.is_some() || row.details_row.is_some() {
                continue;
            }
            if let Some(glyph) = row
                .glyphs
                .iter()
                .find(|g| g.misspelled && range.start <= g.offset && g.offset < range.end)
            {
                let anchor_y = y_offset
                    .saturating_add(y)
                    .saturating_add(row.scale.saturating_sub(1));
                return Some((glyph.x, anchor_y));
            }
        }
        None
    }

    fn innermost_link_at(
        &self,
        offset: usize,
    ) -> Option<&Link> {
        self.links
            .iter()
            .filter(|link| link.range.contains(&offset))
            .min_by_key(|link| link.span_len)
    }

    pub fn link_at_cursor(
        &self,
        cursor: usize,
    ) -> Option<&Target> {
        self.innermost_link_at(cursor).map(|link| &link.target)
    }

    fn link_at(
        &self,
        column: u16,
        (row, offset): (usize, usize),
    ) -> Option<&Link> {
        // A click in the left or right margin must not activate a link.
        if !self.rows[row].contains_column(column) {
            return None;
        }
        if self.rows[row].table_end_x.is_some()
            && !self.rows[row].glyphs.iter().any(|g| {
                g.offset == offset
                    && g.modifiers.contains(Effects::UNDERLINE)
                    && (g.x..g.x + g.width).contains(&column)
            })
        {
            return None;
        }
        self.innermost_link_at(offset)
    }

    pub fn link(
        &self,
        column: u16,
        hit: (usize, usize),
    ) -> Option<&Target> {
        self.link_at(column, hit).map(|link| &link.target)
    }

    /// Returns a link target only when the link is in pretty display mode
    /// (not revealed for editing), so plain clicks inside a link being edited
    /// move the cursor instead of navigating.
    pub fn clickable_link(
        &self,
        column: u16,
        hit: (usize, usize),
    ) -> Option<&Target> {
        self.link_at(column, hit)
            .filter(|link| !link.revealed)
            .map(|link| &link.target)
    }

    pub fn hit_row(
        &self,
        line: u16,
        top: usize,
        height: u16,
    ) -> Option<usize> {
        if line >= height {
            return None;
        }
        for (index, y, row) in self.visible(top, height) {
            if line < y + row.scale {
                return Some(index);
            }
        }
        None
    }

    pub fn hit(
        &self,
        column: u16,
        line: u16,
        top: usize,
        height: u16,
    ) -> Option<(usize, usize)> {
        if line >= height {
            return None;
        }
        for (index, y, row) in self.visible(top, height) {
            if line < y + row.scale {
                return Some((index, row.hit(column)));
            }
            if index + 1 == self.rows.len() {
                // Dragging into the empty area below the file selects to EOF.
                return Some((index, self.start + self.source.len()));
            }
        }
        None
    }

    pub fn hit_end(
        &self,
        column: u16,
        line: u16,
        top: usize,
        height: u16,
    ) -> Option<(usize, usize)> {
        if line >= height {
            return None;
        }
        for (index, y, row) in self.visible(top, height) {
            if line < y + row.scale {
                return Some((index, row.hit_end(column)));
            }
            if index + 1 == self.rows.len() {
                // Dragging into the empty area below the file selects to EOF.
                return Some((index, self.start + self.source.len()));
            }
        }
        None
    }

    // Wrap boundaries and repeated borders can share a source offset.
    pub fn prefer_position(
        &mut self,
        (index, column): (usize, u16),
        cursor: usize,
    ) -> bool {
        let Some(row) = self.rows.get(index) else {
            return false;
        };
        if row.wrapped && row.end == cursor && column >= row.end_x() {
            self.caret = (index, row.end_x());
            true
        } else if let Some(end_x) = row.table_end_x
            && row.hit(column) == cursor
        {
            if column >= row.end_x() {
                self.caret = (index, end_x);
                return true;
            }
            let mut x = column;
            if let Some(first) = row.glyphs.first() {
                x = x.max(first.x);
            }
            if let Some(g) = row.glyphs.iter().rev().find(|g| g.x <= x)
                && x < g.x + g.width
            {
                x = g.x;
            }
            self.caret = (index, x);
            true
        } else {
            false
        }
    }

    pub fn visible(
        &self,
        top: usize,
        height: u16,
    ) -> impl Iterator<Item = (usize, u16, &Row<'_>)> {
        self.rows
            .iter()
            .enumerate()
            .skip(top)
            .scan(0u16, move |y, (index, row)| {
                let start = *y;
                *y = y.checked_add(row.scale)?;
                (*y <= height).then_some((index, start, row))
            })
    }

    pub fn first_visible_above(
        &self,
        bottom: usize,
        height: u16,
    ) -> usize {
        let mut start = bottom;
        let mut used = self.rows[start].scale;
        while start > 0 && self.rows[start - 1].scale <= height.saturating_sub(used) {
            start -= 1;
            used += self.rows[start].scale;
        }
        start
    }

    pub fn follow(
        &self,
        top: usize,
        height: u16,
    ) -> usize {
        let min_top = self.first_visible_above(self.caret.0, height);
        let max_top = self.caret.0;
        if let Some((first, last)) = self.active_match_rows {
            let low = self
                .first_visible_above(last, height)
                .clamp(min_top, max_top);
            let high = first.clamp(low, max_top);
            return top.clamp(low, high);
        }
        let pull_leading_top = self
            .leading_reveal_content_start
            .is_some_and(|content_start| {
                let anchor = self.anchor(self.caret.0);
                anchor.offset <= content_start && anchor.kind == AnchorKind::Row(0)
            });
        if let Some((first, last)) = self.active_preview_rows {
            let first = if pull_leading_top { 0 } else { first };
            let low = self
                .first_visible_above(last, height)
                .clamp(min_top, max_top);
            let high = first.clamp(low, max_top);
            return top.clamp(low, high);
        }
        if pull_leading_top {
            let high = 0usize.clamp(min_top, max_top);
            return top.clamp(min_top, high);
        }
        top.clamp(min_top, max_top)
    }

    // While Find owns the terminal cursor, prioritize showing the active match
    // even when a short viewport cannot fit both the match rows and the caret.
    pub fn follow_match(
        &self,
        top: usize,
        height: u16,
    ) -> usize {
        if let Some((first, last)) = self.active_match_rows {
            let combined_first = first.min(self.caret.0);
            let combined_last = last.max(self.caret.0);
            let combined_min = self.first_visible_above(combined_last, height);
            if combined_min <= combined_first {
                return top.clamp(combined_min, combined_first);
            }
            let match_min = self.first_visible_above(last, height);
            return if match_min <= first {
                top.clamp(match_min, first)
            } else {
                top.clamp(first, match_min)
            };
        }
        let min_top = self.first_visible_above(self.caret.0, height);
        top.clamp(min_top, self.caret.0)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;
    use std::time::Instant;

    use crate::document::Document;
    use crate::images::write_test_png;
    use crate::selection::Selection;

    #[test]
    fn visible_images_at_focus_claim_cache_budget_before_offscreen_margins() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..6 {
            write_test_png(
                &dir.path().join(format!("p{i}.png")),
                60,
                20,
                [i as u8 * 40, 100, 200, 255],
            );
        }
        // Single wrapped source line with 6 distinct inline images (6 cols
        // each). At width 15 (limit 14), each wrapped row fits 2 images -> 3
        // visual rows.
        let text = "![0](p0.png) ![1](p1.png) ![2](p2.png) ![3](p3.png) ![4](p4.png) ![5](p5.png)";
        let mut store = crate::images::ImageStore::with_limits(2, 32 * 1024 * 1024);
        let view = crate::layout::View {
            width: 15,
            height: 1,
            kitty: true,
            explicit_width: true,
            prose: crate::layout::ProseMode::FullWidth,
        };
        let index = crate::markdown::test_tree(text);
        let rope = crop::Rope::from(text);
        let window = view.window(&rope, &index, 0);
        let mut ctx = crate::layout::ImageContext {
            store: &mut store,
            base_dir: Some(dir.path()),
            cell: crate::images::CellSize::default(),
            revealed_inline: None,
            stable_preview: None,
            kitty_graphics: true,
            theme: crate::terminal::TerminalTheme::Dark,
        };
        let page = view.page_with_images(
            &window,
            &index,
            Selection::at(text.len()),
            Default::default(),
            Some(&mut ctx),
        );
        assert!(page.rows.len() >= 3);
        // Scroll to row 2 (only images 4 and 5 are visible!) with a 2-image
        // soft LRU cap: visible row 2 images claim decode capacity, while
        // offscreen margin images (0..4) are not prefetched past the cap.
        page.prepare_visible_images(&mut store, 2, 1);
        let deadline = Instant::now() + Duration::from_secs(5);
        while store.has_pending() {
            store.poll_finished();
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(store.decoded_count(), 2);
        let mut ctx2 = crate::layout::ImageContext {
            store: &mut store,
            base_dir: Some(dir.path()),
            cell: crate::images::CellSize::default(),
            revealed_inline: None,
            stable_preview: None,
            kitty_graphics: true,
            theme: crate::terminal::TerminalTheme::Dark,
        };
        let page2 = view.page_with_images(
            &window,
            &index,
            Selection::at(text.len()),
            Default::default(),
            Some(&mut ctx2),
        );
        assert!(
            page2.rows[2]
                .inline_images
                .iter()
                .all(|img| img.ready.is_some()),
            "visible row 2 images must decode first"
        );
        assert!(
            page2.rows[0]
                .inline_images
                .iter()
                .all(|img| img.ready.is_none()),
            "offscreen margin images must not prefetch past the soft cap"
        );
    }

    #[test]
    fn prepare_visible_images_preserves_frame_failed_pins_and_prunes_empty_frames() {
        use crop::Rope;

        let dir = tempfile::tempdir().unwrap();
        // Valid PNG header with truncated pixel payload so header probing
        // succeeds and background pixel decoding fails.
        for i in 0..5 {
            crate::images::write_truncated_test_png(
                &dir.path().join(format!("bad{i}.png")),
                20,
                20,
            );
        }

        let doc = "![b0](bad0.png)\n\n![b1](bad1.png)\n\n![b2](bad2.png)\n\n![b3](bad3.png)";
        let preview = crate::markdown::test_tree(doc);
        let rope = Rope::from(doc);
        let view = crate::layout::View {
            width: 60,
            height: 40,
            kitty: true,
            explicit_width: true,
            prose: crate::layout::ProseMode::FullWidth,
        };
        let window = view.window(&rope, &preview, 0);

        // Cap failed entries at 2 while 4 visible images fail on the same
        // frame: soft LRU admits all 4 visible images at once and frame-marked
        // failure eviction retains all 4 while visible without retry loops.
        let mut store =
            crate::images::ImageStore::with_limits(2, 16 * 1024 * 1024).with_failed_limit(2);
        {
            let mut ctx = crate::layout::ImageContext {
                store: &mut store,
                base_dir: Some(dir.path()),
                cell: crate::images::CellSize::default(),
                revealed_inline: None,
                stable_preview: None,
                kitty_graphics: true,
                theme: crate::terminal::TerminalTheme::Dark,
            };
            let page = view.page_with_images(
                &window,
                &preview,
                Selection::default(),
                crate::find::Highlights::default(),
                Some(&mut ctx),
            );
            page.prepare_visible_images(&mut store, 0, view.height);
        }
        assert!(store.has_pending());
        let deadline = Instant::now() + Duration::from_secs(5);
        while store.has_pending() {
            store.poll_finished();
            assert!(
                Instant::now() < deadline,
                "timed out waiting for failed decodes"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(store.failed_count(), 4);
        assert!(!store.has_pending());

        // Another frame over the same window must not enqueue any retries.
        {
            let mut ctx = crate::layout::ImageContext {
                store: &mut store,
                base_dir: Some(dir.path()),
                cell: crate::images::CellSize::default(),
                revealed_inline: None,
                stable_preview: None,
                kitty_graphics: true,
                theme: crate::terminal::TerminalTheme::Dark,
            };
            let page = view.page_with_images(
                &window,
                &preview,
                Selection::default(),
                crate::find::Highlights::default(),
                Some(&mut ctx),
            );
            page.prepare_visible_images(&mut store, 0, view.height);
            assert!(!store.has_pending());
            assert_eq!(store.failed_count(), 4);
        }

        // Switching to an image-less frame prunes queued pending decodes and
        // drops superseded completions without requesting redraws.
        let good = image::RgbaImage::from_pixel(32, 32, image::Rgba([10, 20, 30, 255]));
        let mut many_doc = String::new();
        for i in 0..16 {
            good.save(dir.path().join(format!("good{i}.png"))).unwrap();
            many_doc.push_str(&format!("![g{i}](good{i}.png)\n\n"));
        }
        let mut prune_store = crate::images::ImageStore::default();
        let many_preview = crate::markdown::test_tree(&many_doc);
        let many_rope = Rope::from(many_doc.as_str());
        let many_window = view.window(&many_rope, &many_preview, 0);
        {
            let mut ctx = crate::layout::ImageContext {
                store: &mut prune_store,
                base_dir: Some(dir.path()),
                cell: crate::images::CellSize::default(),
                revealed_inline: None,
                stable_preview: None,
                kitty_graphics: true,
                theme: crate::terminal::TerminalTheme::Dark,
            };
            let page = view.page_with_images(
                &many_window,
                &many_preview,
                Selection::default(),
                crate::find::Highlights::default(),
                Some(&mut ctx),
            );
            page.prepare_visible_images(&mut prune_store, 0, view.height);
        }
        assert!(prune_store.has_pending());

        let empty_doc = "Just plain text with no images";
        let empty_preview = crate::markdown::test_tree(empty_doc);
        let empty_rope = Rope::from(empty_doc);
        let empty_window = view.window(&empty_rope, &empty_preview, 0);
        {
            let mut ctx = crate::layout::ImageContext {
                store: &mut prune_store,
                base_dir: Some(dir.path()),
                cell: crate::images::CellSize::default(),
                revealed_inline: None,
                stable_preview: None,
                kitty_graphics: true,
                theme: crate::terminal::TerminalTheme::Dark,
            };
            let page = view.page_with_images(
                &empty_window,
                &empty_preview,
                Selection::default(),
                crate::find::Highlights::default(),
                Some(&mut ctx),
            );
            page.prepare_visible_images(&mut prune_store, 0, view.height);
        }
        assert_eq!(prune_store.queued_decode_count(), 0);
        let deadline = Instant::now() + Duration::from_secs(5);
        while prune_store.has_pending() {
            // Any in-flight decode from the previous tab is superseded and must
            // not trigger a redraw for the text-only frame.
            assert!(!prune_store.poll_finished());
            assert!(
                Instant::now() < deadline,
                "timed out draining superseded decode"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn scroll_anchor_clamps_to_collapsing_failed_image_block() {
        use crop::Rope;

        let dir = tempfile::tempdir().unwrap();
        // Valid 200x160 PNG header (produces multiple loading slice rows) with
        // truncated payload so background decode fails and collapses to 1 error
        // row.
        crate::images::write_truncated_test_png(&dir.path().join("bad.png"), 200, 160);

        let doc = "![Bad](bad.png)\n\nLine 1\nLine 2\nLine 3\nLine 4\nLine 5\n";
        let preview = crate::markdown::test_tree(doc);
        let rope = Rope::from(doc);
        let view = crate::layout::View {
            width: 60,
            height: 15,
            kitty: true,
            explicit_width: true,
            prose: crate::layout::ProseMode::FullWidth,
        };
        let window = view.window(&rope, &preview, 0);
        let mut store = crate::images::ImageStore::default();

        // Frame 1 (loading): image occupies multiple slice rows; anchor at
        // slice 3.
        let anchor = {
            let mut ctx = crate::layout::ImageContext {
                store: &mut store,
                base_dir: Some(dir.path()),
                cell: crate::images::CellSize::default(),
                revealed_inline: None,
                stable_preview: None,
                kitty_graphics: true,
                theme: crate::terminal::TerminalTheme::Dark,
            };
            let page = view.page_with_images(
                &window,
                &preview,
                Selection::at(doc.len()),
                crate::find::Highlights::default(),
                Some(&mut ctx),
            );
            page.prepare_visible_images(&mut store, 0, view.height);
            assert!(matches!(
                page.rows[3].block_image,
                Some(crate::layout::BlockImageRow::Slice { .. })
            ));
            page.anchor(3)
        };

        let deadline = Instant::now() + Duration::from_secs(5);
        while store.has_pending() {
            store.poll_finished();
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }

        // Frame 2 (failed): image collapses to 1 error label row at index 0.
        // Resolving the saved slice-3 anchor must clamp to row 0 (the error
        // label), not jump down into "Line 2".
        let mut ctx = crate::layout::ImageContext {
            store: &mut store,
            base_dir: Some(dir.path()),
            cell: crate::images::CellSize::default(),
            revealed_inline: None,
            stable_preview: None,
            kitty_graphics: true,
            theme: crate::terminal::TerminalTheme::Dark,
        };
        let page = view.page_with_images(
            &window,
            &preview,
            Selection::at(doc.len()),
            crate::find::Highlights::default(),
            Some(&mut ctx),
        );
        page.prepare_visible_images(&mut store, 0, view.height);
        assert!(matches!(
            page.rows[0].block_image,
            Some(crate::layout::BlockImageRow::Label { .. })
        ));
        assert_eq!(page.resolve(anchor), 0);
    }

    use crate::document::History;
    use crate::editor::Action;
    use crate::editor::key_action;
    use crate::layout::test_layout as layout;
    use crate::layout::test_selected_layout as selected_layout;
    use crate::markdown::Target;
    use crate::selection::Clicks;
    use crate::tabs::Tab;
    use crate::tabs::follow;
    use crate::terminal::event::KeyCode;
    use crate::terminal::event::KeyModifiers;

    #[test]
    fn large_note_jumps_keep_global_offsets_and_markdown_context() {
        let text = format!(
            "{}[jump][id]\r\n\r\n[id]: target.md\r\n",
            "1. item\r\n".repeat(10000)
        );
        let index = crate::markdown::test_tree(&text);
        let view = crate::layout::View {
            width: 30,
            height: 8,
            kitty: true,
            explicit_width: true,
            prose: crate::layout::ProseMode::FullWidth,
        };
        let cursor = text.find("[jump]").unwrap();
        let selection = Selection {
            cursor,
            ..Selection::default()
        };
        let rope = crop::Rope::from(text.as_str());
        let window = view.window(&rope, &index, cursor);
        let page = view.page(&window, &index, selection, Default::default());
        assert!(page.rows.len() < 150);
        let (row, x) = page.caret;
        assert_eq!(page.rows[row].hit(x), cursor + 1);
        let last = &page.rows[row - 1];
        assert!(last.glyphs.iter().all(|g| g.selected));
        assert_eq!(
            last.glyphs.iter().map(|g| g.text).collect::<String>(),
            "10000. item"
        );
        assert_eq!(
            page.link(0, (row, cursor + 1)),
            Some(&Target::Url("target.md".into()))
        );
        let window = view.window(&rope, &index, 0);
        let scrolled = view.page(&window, &index, selection, Default::default());
        assert!(!scrolled.contains_cursor);
        assert_eq!(scrolled.hit(0, 2, 0, 8), Some((2, 18)));
        let window = view.window(&rope, &index, text.len());
        let end = view.page(
            &window,
            &index,
            Selection::at(text.len()),
            Default::default(),
        );
        assert_eq!(end.rows[end.caret.0].hit(0), text.len());
    }

    #[test]
    fn scrolling_windows_match_full_layout_in_both_directions() {
        let text = format!(
            "{}{}{}{}{}",
            "# Title\r\n\r\n**start\r\n",
            "some *words* here\r\n".repeat(35),
            "end**\r\n\r\n|a|b|\r\n|-|-|\r\n",
            "|abcdefghijk|two|\r\n".repeat(30),
            "\r\n```rust\r\nfn main() {}\r\n```\r\n".repeat(10)
        );
        let view = crate::layout::View {
            width: 11,
            height: 5,
            kitty: true,
            explicit_width: true,
            prose: crate::layout::ProseMode::FullWidth,
        };
        let index = crate::markdown::test_tree(&text);
        let full = layout(&text, 0, view.width, view.height, true);
        let rope = crop::Rope::from(text.as_str());
        for i in (0..full.rows.len()).step_by(3) {
            let anchor = full.anchor(i);
            let window = view.window(&rope, &index, anchor.offset);
            let page = view.page(&window, &index, Selection::default(), Default::default());
            let top = page.resolve(anchor);
            assert_eq!(page.anchor(top), anchor);
            assert_eq!(
                page.anchor(top.saturating_sub(3)),
                full.anchor(i.saturating_sub(3))
            );
            let visible = |p: &crate::layout::Page, start| {
                p.visible(start, view.height)
                    .map(|(_, y, row)| {
                        (
                            y,
                            row.scale,
                            row.hit(0),
                            row.hit(u16::MAX),
                            row.glyphs
                                .iter()
                                .map(|g| {
                                    (
                                        g.offset,
                                        g.x,
                                        g.text.as_str().to_owned(),
                                        g.modifiers,
                                        g.foreground,
                                    )
                                })
                                .collect::<Vec<_>>(),
                        )
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(visible(&page, top), visible(&full, i), "row {i}");
        }
    }

    #[test]
    fn page_jumps_account_for_scaled_headings_and_tiny_windows() {
        let page = layout("a\n# title\nb\nc", 0, 40, 5, true);
        assert_eq!(page.page_jump(true, 5), (2, 0));
        assert_eq!(page.page_jump(true, 1), (1, 0));
        let page = layout("a\n# title\nb\nc", 12, 40, 5, true);
        assert_eq!(page.page_jump(false, 5), (1, 0));
        assert_eq!(page.page_jump(true, 5), (3, 0));
    }

    #[test]
    fn scaled_link_jumps_to_a_heading_in_the_same_tab() {
        let text = "# [go](#next)\n\n## Next";
        let page = layout(text, text.len(), 40, 12, true);
        let target = page.link(5, page.hit(5, 2, 0, 12).unwrap()).unwrap();
        let mut tabs = vec![Tab::new("notes.md".into(), Document::new(text.into()))];
        let mut active = 0;
        follow(&mut tabs, &mut active, target.clone(), false).unwrap();
        assert_eq!(tabs.len(), 1);
        assert_eq!(tabs[0].selection.cursor, text.find("##").unwrap());
    }

    #[test]
    fn mouse_targets_scrolled_text_and_stops_before_the_status_line() {
        let page = layout("one\ntwo\nthree", 0, 30, 5, false);
        assert_eq!(page.hit(1, 0, 1, 5), Some((1, 5)));
        assert_eq!(page.hit(0, 4, 1, 5), Some((2, 13)));
        assert_eq!(page.hit(0, 5, 1, 5), None);
    }

    #[test]
    fn backward_drag_across_scaled_rows_replaces_the_source_range() {
        use crate::terminal::event::MouseButton::Left;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind::*;

        let mut document = Document::new("# abcdef\r\n界z".into());
        let mut selection = Selection::at(document.source().len());
        let mut clicks = Clicks::default();
        for (kind, column, row) in [(Down(Left), 2, 6), (Drag(Left), 3, 1), (Up(Left), 3, 1)] {
            let page = selected_layout(document.source(), selection, 10, 8, true);
            let event = MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            };
            assert!(
                selection
                    .mouse(
                        event,
                        page.hit(column, row, 0, 8),
                        document.source(),
                        &mut clicks,
                        Instant::now()
                    )
                    .is_some()
            );
        }
        assert_eq!(&document.source()[selection.range()], "bcdef\r\n界");
        let page = selected_layout(document.source(), selection, 10, 8, true);
        for key in [KeyCode::Backspace, KeyCode::Delete, KeyCode::Char('x')] {
            let Action::Replace(range, value) = key_action(
                key,
                &page,
                || document.source(),
                selection,
                "\r\n",
                KeyModifiers::NONE,
            ) else {
                panic!("expected a replacement")
            };
            assert_eq!(range, selection.range());
            if key == KeyCode::Char('x') {
                assert_eq!(document.replace(selection, range, &value, None), 4);
                assert_eq!(document.text, "# axz");
                let restored = document.restore(History::Undo).unwrap();
                assert_eq!(restored.anchor, selection.anchor);
                assert_eq!(restored.cursor, selection.cursor);
                assert_eq!(document.source(), "# abcdef\r\n界z");
                assert_eq!(document.restore(History::Redo).unwrap().cursor, 4);
                assert_eq!(document.source(), "# axz");
                break;
            }
            assert!(value.is_empty());
        }
    }

    #[test]
    fn scaled_hit_testing_wrapping_and_scroll() {
        let text = "# abcdef\n**hi**";
        let page = layout(text, text.len(), 10, 6, true);
        assert_eq!(page.rows.len(), 3);
        assert_eq!(page.rows[0].hit(2), 2);
        assert_eq!(page.rows[1].hit(4), 6);
        assert_eq!(page.rows[2].hit(0), 11);
        assert_eq!(page.follow(0, 6), 1);
        assert_eq!(page.first_visible_above(2, 7), 0);
        assert_eq!(
            page.visible(1, 6).map(|(_, y, _)| y).collect::<Vec<_>>(),
            [0, 3]
        );
        assert_eq!(layout(text, 0, 80, 24, false).rows[0].scale, 1);
    }

    #[test]
    fn centered_wide_error_label_centers_across_terminal_width() {
        use std::num::NonZeroU16;

        use crop::Rope;

        let dir = tempfile::tempdir().unwrap();
        // Valid PNG header (20x20 px -> 2 cols) with truncated payload so
        // synchronous decode fails directly in planning and produces a wide
        // error label centered across the 100-column terminal.
        crate::images::write_truncated_test_png(&dir.path().join("bad.png"), 20, 20);

        let view = crate::layout::View {
            width: 100,
            height: 20,
            kitty: true,
            explicit_width: true,
            prose: crate::layout::ProseMode::Centered {
                wrap_width: NonZeroU16::new(34).unwrap(),
            },
        };

        let img_doc = "Intro\n\n![bad_img_caption_1234567](bad.png)\n";
        let preview = crate::markdown::test_tree(img_doc);
        let rope = Rope::from(img_doc);
        let window = view.window(&rope, &preview, 0);
        let mut store = crate::images::ImageStore::synchronous();
        let page = {
            let mut ctx = crate::layout::ImageContext {
                store: &mut store,
                base_dir: Some(dir.path()),
                cell: crate::images::CellSize {
                    width: 10,
                    height: 20,
                },
                revealed_inline: None,
                stable_preview: None,
                kitty_graphics: true,
                theme: crate::terminal::TerminalTheme::Dark,
            };
            view.page_with_images(
                &window,
                &preview,
                Selection::at(0),
                Default::default(),
                Some(&mut ctx),
            )
        };
        page.prepare_visible_images(&mut store, 0, view.height);

        let label_row = page
            .rows
            .iter()
            .find(|r| matches!(r.block_image, Some(super::BlockImageRow::Label { .. })))
            .expect("image error label row");
        let Some(super::BlockImageRow::Label { text, kind, .. }) = &label_row.block_image else {
            panic!("expected error label row");
        };
        assert_eq!(*kind, crate::layout::ImageLabelKind::Error);
        assert!(
            text.len() > 67,
            "expected error label wider than prose column, got {text:?}"
        );
        assert!(
            !text.ends_with('\u{2026}'),
            "error label that fits screen should not truncate: {text:?}"
        );
        assert_eq!(label_row.x, (100 - label_row.width) / 2);
    }

    #[test]
    fn is_selected_at_matches_only_visually_highlighted_cells() {
        use std::num::NonZeroU16;

        let text = "hello world\n\nsecond";
        let sel = Selection {
            anchor: 0,
            cursor: 5,
            drag_reveal: None,
        };
        let page = selected_layout(text, sel, 40, 10, false);
        assert!(page.is_selected_at(0, 0, 0, 10));
        assert!(page.is_selected_at(4, 0, 0, 10));
        assert!(!page.is_selected_at(5, 0, 0, 10));
        assert!(!page.is_selected_at(20, 0, 0, 10));
        assert!(!page.is_selected_at(0, 5, 0, 10));

        // Multi-line selection highlights the empty line break marker.
        let multi_sel = Selection {
            anchor: 0,
            cursor: text.len(),
            drag_reveal: None,
        };
        let multi_page = selected_layout(text, multi_sel, 40, 10, false);
        assert!(multi_page.is_selected_at(0, 1, 0, 10));
        assert!(!multi_page.is_selected_at(5, 1, 0, 10));

        // Centered prose mode excludes left/right margins.
        let preview = crate::markdown::test_tree(text);
        let rope = crop::Rope::from(text);
        let centered_view = crate::layout::View {
            width: 40,
            height: 10,
            kitty: false,
            explicit_width: false,
            prose: crate::layout::ProseMode::Centered {
                wrap_width: NonZeroU16::new(20).unwrap(),
            },
        };
        let window = centered_view.window(&rope, &preview, 0);
        let centered_page = centered_view.page(&window, &preview, sel, Default::default());
        let left = centered_page.rows[0].x;
        assert!(left > 0);
        assert!(!centered_page.is_selected_at(left - 1, 0, 0, 10));
        assert!(centered_page.is_selected_at(left, 0, 0, 10));
        assert!(centered_page.is_selected_at(left + 4, 0, 0, 10));
        assert!(!centered_page.is_selected_at(left + 5, 0, 0, 10));

        // Scaled Kitty heading spans multiple rows and scaled columns.
        // Cursor is on the heading line so `# ` occupies columns 0..6 and
        // selected `Hello` starts at column 6.
        let heading = "# Hello\nbody";
        let h_sel = Selection {
            anchor: 2,
            cursor: 7,
            drag_reveal: None,
        };
        let h_page = selected_layout(heading, h_sel, 40, 10, true);
        assert!(!h_page.is_selected_at(3, 1, 0, 10));
        assert!(h_page.is_selected_at(6, 1, 0, 10));
        assert!(!h_page.is_selected_at(6, 3, 0, 10));

        // Selected newline break marker after a scaled heading is only painted
        // on the heading's first screen row (line 0), not lines 1 or 2.
        let h_nl_sel = Selection {
            anchor: 2,
            cursor: 8,
            drag_reveal: None,
        };
        let h_nl_page = selected_layout(heading, h_nl_sel, 40, 10, true);
        let (break_x, _) = h_nl_page.rows[0].break_highlight.expect("selected break");
        assert!(h_nl_page.is_selected_at(break_x, 0, 0, 10));
        assert!(!h_nl_page.is_selected_at(break_x, 1, 0, 10));
        assert!(!h_nl_page.is_selected_at(break_x, 2, 0, 10));
    }
}
