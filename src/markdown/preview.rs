use std::collections::HashMap;
use std::ops::Range;

use crop::Rope;

use super::BlockContext;
use super::BlockSpan;
use super::DetailsBlock;
use super::Image;
use super::Index;
use super::Link;
use super::Style;
use super::SyntaxCache;
use super::is_details_open;
use super::parse;
use super::parse_fragment;

// Rebuild checkpoints once after a large paste or a long typing session.
// A large *existing* block may have no closer checkpoints to switch to.
const MAX_SECTION_GROWTH: usize = 16 * 1024;

// Keep the last complete parse in its original coordinates. Only translate
// offsets for the part of the unchanged suffix that is on screen.
pub struct Preview {
    original: Index,
    has_definitions: bool,
    edit: Option<Edit>,
}

struct Edit {
    original: Range<usize>,
    end: usize,
    guard_len: usize,
    parsed: Index,
    syntax: SyntaxCache,
    editable_start: usize,
}

impl Preview {
    pub fn new(
        text: &str,
        cache: &mut SyntaxCache,
    ) -> Self {
        Self {
            original: parse(text, cache),
            has_definitions: text.contains("]:"),
            edit: None,
        }
    }

    // Keep an unchanged top-level block at either boundary, unless the
    // boundary is the start or end of the file. The last block is lookahead:
    // if a fence, list or HTML block absorbs it we need a complete parse.
    fn region(
        &self,
        text: &Rope,
        change: &Range<usize>,
    ) -> Option<Edit> {
        // Raw-text HTML elements (`<script>`) and wrapping HTML anchors (`<a>`)
        // can span across blank lines and block boundaries, so fall back to a
        // complete parse when present.
        if self.original.has_cross_block_html {
            return None;
        }
        let points = &self.original.checkpoints;
        let before = points.partition_point(|p| p.end < change.start);
        let start = before.checked_sub(1).map_or(0, |i| points[i].start);
        let after = points.partition_point(|p| p.start <= change.end);
        let guard = points
            .get(after)
            .cloned()
            .unwrap_or(text.byte_len()..text.byte_len());
        let source = text.byte_slice(start..guard.end).to_string();
        // Reference definitions can affect links anywhere in the document.
        if source.contains("]:") {
            return None;
        }
        Some(Edit {
            original: start..guard.start,
            end: guard.start,
            guard_len: guard.len(),
            parsed: Index::default(),
            syntax: SyntaxCache::default(),
            editable_start: if start == 0 {
                0
            } else {
                points[before - 1].end
            },
        })
    }

    pub fn update(
        &mut self,
        before: &Rope,
        text: &Rope,
        range: Range<usize>,
        inserted: usize,
    ) -> bool {
        let edit = self.edit.take().or_else(|| self.region(before, &range));
        let Some(mut edit) = edit else { return false };
        let start = edit.original.start;
        if range.start < edit.editable_start
            || range.end > edit.end
            || (edit.guard_len > 0 && range.end == edit.end)
        {
            return false;
        }
        edit.end = edit.end - range.len() + inserted;
        if edit.end.saturating_sub(edit.original.end) > MAX_SECTION_GROWTH {
            return false;
        }
        let source = text
            .byte_slice(start..edit.end + edit.guard_len)
            .to_string();
        if source.contains("]:") || (self.has_definitions && source.contains("[^")) {
            return false;
        }
        // If line 0 starts a YAML frontmatter header that is not already
        // closed before `start`, an edit introducing `---` or `...` can
        // complete the frontmatter block and requires a full reparse.
        let closed_fm_before_start = self
            .original
            .details
            .first()
            .is_some_and(|d| d.open_tag.start == 0 && d.range.end < start);
        if start > 0
            && !closed_fm_before_start
            && starts_with_frontmatter_header(text)
            && (source.contains("---") || source.contains("..."))
        {
            return false;
        }
        edit.parsed = parse_fragment(&source, &mut edit.syntax, start == 0);
        // When parsing from byte 0 with a trailing guard, breaking an existing
        // closing fence or creating a new opening header can cause leading
        // frontmatter to extend to a later `---`/`...` beyond `source`.
        if start == 0 && edit.guard_len > 0 && starts_with_frontmatter_header(text) {
            let closed_inside_source = edit
                .parsed
                .details
                .first()
                .is_some_and(|d| d.open_tag.start == 0 && d.range.end < edit.end);
            if !closed_inside_source {
                return false;
            }
        }
        if edit.parsed.has_cross_block_html || (self.has_definitions && edit.parsed.unresolved_link)
        {
            return false;
        }
        if edit.guard_len > 0
            && !edit
                .parsed
                .checkpoints
                .iter()
                .any(|p| p.start == edit.end - start)
        {
            return false;
        }
        self.edit = Some(edit);
        true
    }

    pub fn details_blocks(&self) -> Vec<DetailsBlock> {
        let Some(edit) = &self.edit else {
            return self.original.details.clone();
        };
        let start = edit.original.start;
        let shift = edit.end as isize - edit.original.end as isize;
        let mut out = Vec::new();
        for d in &self.original.details {
            if d.range.end <= start {
                out.push(d.clone());
            }
        }
        for d in &edit.parsed.details {
            out.push(shift_details(d, start as isize));
        }
        if edit.guard_len > 0 {
            for d in &self.original.details {
                if d.range.start >= edit.original.end {
                    out.push(shift_details(d, shift));
                }
            }
        }
        out
    }

    pub fn details_at(
        &self,
        offset: usize,
        open: &HashMap<usize, bool>,
    ) -> Range<usize> {
        let mut span = offset..offset;
        for block in self.details_blocks() {
            if block.range.start > offset {
                break;
            }
            if block.range.end < offset {
                continue;
            }
            if !is_details_open(open, &block) {
                span.start = span.start.min(block.range.start);
                span.end = span.end.max(block.range.end);
            } else if let Some(header) = &block.header
                && header.start <= offset
                && offset <= header.end
            {
                span.start = span.start.min(header.start);
                span.end = span.end.max(header.end);
            }
        }
        span
    }

    pub fn extra_details_lines_starting_in(
        &self,
        text: &Rope,
        range: Range<usize>,
        open: &HashMap<usize, bool>,
    ) -> usize {
        if range.is_empty() {
            return 0;
        }
        let mut total = 0usize;
        let mut covered_end = 0usize;
        for block in self.details_blocks() {
            if block.range.start < covered_end {
                continue;
            }
            if !is_details_open(open, &block) {
                covered_end = block.range.end;
                if range.contains(&block.range.start) {
                    total += image_extra_lines(text, &block.range, 0);
                }
            } else if let Some(header) = &block.header
                && range.contains(&header.start)
            {
                total += image_extra_lines(text, header, 0);
            }
        }
        total
    }

    pub fn extra_details_lines_ending_in(
        &self,
        text: &Rope,
        range: Range<usize>,
        open: &HashMap<usize, bool>,
    ) -> usize {
        if range.is_empty() {
            return 0;
        }
        let mut total = 0usize;
        let mut covered_end = 0usize;
        for block in self.details_blocks() {
            if block.range.start < covered_end {
                continue;
            }
            if !is_details_open(open, &block) {
                covered_end = block.range.end;
                if block.range.end > range.start && block.range.end <= range.end {
                    total += image_extra_lines(text, &block.range, 0);
                }
            } else if let Some(header) = &block.header
                && header.end > range.start
                && header.end <= range.end
            {
                total += image_extra_lines(text, header, 0);
            }
        }
        total
    }

    pub fn block_context_at(
        &self,
        offset: usize,
    ) -> BlockContext {
        let (index, local) = match &self.edit {
            Some(edit) if offset >= edit.end && edit.guard_len > 0 => {
                (&self.original, edit.original.end + (offset - edit.end))
            }
            Some(edit) if offset >= edit.original.start => {
                (&edit.parsed, offset - edit.original.start)
            }
            _ => (&self.original, offset),
        };
        let next = index.suppressed_blocks.partition_point(|r| r.end < local);
        let Some(span) = index.suppressed_blocks.get(next) else {
            return BlockContext::Normal;
        };
        if local < span.start || local > span.end {
            return BlockContext::Normal;
        }
        if span.body_start.is_some_and(|bs| local >= bs) {
            BlockContext::Suppressed
        } else {
            BlockContext::FencedCodeOpening
        }
    }

    pub fn has_list_item_in(
        &self,
        range: Range<usize>,
    ) -> bool {
        let Some(edit) = &self.edit else {
            return index_has_list_item_in(&self.original, range.start, range.end);
        };
        if range.start < edit.original.start
            && index_has_list_item_in(
                &self.original,
                range.start,
                range.end.min(edit.original.start.saturating_sub(1)),
            )
        {
            return true;
        }
        let edit_limit = if edit.guard_len > 0 {
            edit.end
        } else {
            usize::MAX
        };
        if range.end >= edit.original.start && range.start < edit_limit {
            let local_start = range.start.saturating_sub(edit.original.start);
            let local_end = range.end.min(edit_limit) - edit.original.start;
            if index_has_list_item_in(&edit.parsed, local_start, local_end) {
                return true;
            }
        }
        if edit.guard_len > 0 && range.end >= edit.end {
            let orig_start = edit.original.end + range.start.saturating_sub(edit.end);
            let orig_end = edit.original.end + (range.end - edit.end);
            if index_has_list_item_in(&self.original, orig_start, orig_end) {
                return true;
            }
        }
        false
    }

    pub fn quote_cols_in(
        &self,
        range: Range<usize>,
    ) -> Vec<usize> {
        let mut cols = Vec::new();
        let Some(edit) = &self.edit else {
            index_quote_cols_in(&self.original, range.start, range.end, &mut cols);
            return cols;
        };
        if range.start < edit.original.start {
            index_quote_cols_in(
                &self.original,
                range.start,
                range.end.min(edit.original.start.saturating_sub(1)),
                &mut cols,
            );
        }
        let edit_limit = if edit.guard_len > 0 {
            edit.end
        } else {
            usize::MAX
        };
        if range.end >= edit.original.start && range.start < edit_limit {
            let local_start = range.start.saturating_sub(edit.original.start);
            let local_end = range.end.min(edit_limit) - edit.original.start;
            index_quote_cols_in(&edit.parsed, local_start, local_end, &mut cols);
        }
        if edit.guard_len > 0 && range.end >= edit.end {
            let orig_start = edit.original.end + range.start.saturating_sub(edit.end);
            let orig_end = edit.original.end + (range.end - edit.end);
            index_quote_cols_in(&self.original, orig_start, orig_end, &mut cols);
        }
        cols
    }

    pub fn table_at(
        &self,
        offset: usize,
    ) -> Range<usize> {
        let (index, local) = match &self.edit {
            Some(edit) if offset >= edit.end && edit.guard_len > 0 => {
                (&self.original, edit.original.end + (offset - edit.end))
            }
            Some(edit) if offset >= edit.original.start => {
                (&edit.parsed, offset - edit.original.start)
            }
            _ => (&self.original, offset),
        };
        let next = index.tables.partition_point(|r| r.end < local);
        match index.tables.get(next) {
            Some(r) if r.start <= local => offset - (local - r.start)..offset + (r.end - local),
            _ => offset..offset,
        }
    }

    pub fn image_at(
        &self,
        offset: usize,
    ) -> Range<usize> {
        let (index, local) = match &self.edit {
            Some(edit) if offset >= edit.end && edit.guard_len > 0 => {
                (&self.original, edit.original.end + (offset - edit.end))
            }
            Some(edit) if offset >= edit.original.start => {
                (&edit.parsed, offset - edit.original.start)
            }
            _ => (&self.original, offset),
        };
        let next = index.images.partition_point(|img| img.range.end < local);
        match index.images.get(next) {
            Some(img) if img.range.start <= local => {
                offset - (local - img.range.start)..offset + (img.range.end - local)
            }
            _ => offset..offset,
        }
    }

    pub fn extra_image_lines_starting_in(
        &self,
        text: &Rope,
        range: Range<usize>,
    ) -> usize {
        if range.is_empty() {
            return 0;
        }
        if let Some(edit) = &self.edit {
            let start = edit.original.start;
            let mut total = self.original.extra_image_lines_starting_in(
                text,
                range.start.min(start)..range.end.min(start),
                0,
            );
            let mid_start = range.start.clamp(start, edit.end) - start;
            let mid_end = range.end.clamp(start, edit.end) - start;
            total +=
                edit.parsed
                    .extra_image_lines_starting_in(text, mid_start..mid_end, start as isize);
            if range.end > edit.end {
                let shift = edit.end as isize - edit.original.end as isize;
                let suffix = shifted(range.start.max(edit.end)..range.end, -shift);
                total += self
                    .original
                    .extra_image_lines_starting_in(text, suffix, shift);
            }
            total
        } else {
            self.original.extra_image_lines_starting_in(text, range, 0)
        }
    }

    pub fn extra_image_lines_ending_in(
        &self,
        text: &Rope,
        range: Range<usize>,
    ) -> usize {
        if range.is_empty() {
            return 0;
        }
        if let Some(edit) = &self.edit {
            let start = edit.original.start;
            let mut total = self.original.extra_image_lines_ending_in(
                text,
                range.start.min(start)..range.end.min(start),
                0,
            );
            let mid_start = range.start.clamp(start, edit.end) - start;
            let mid_end = range.end.clamp(start, edit.end) - start;
            total +=
                edit.parsed
                    .extra_image_lines_ending_in(text, mid_start..mid_end, start as isize);
            if range.end > edit.end {
                let shift = edit.end as isize - edit.original.end as isize;
                let suffix = shifted(range.start.max(edit.end)..range.end, -shift);
                total += self
                    .original
                    .extra_image_lines_ending_in(text, suffix, shift);
            }
            total
        } else {
            self.original.extra_image_lines_ending_in(text, range, 0)
        }
    }

    pub fn window(
        &self,
        range: Range<usize>,
    ) -> Index {
        let mut result = Index::default();
        if let Some(edit) = &self.edit {
            let start = edit.original.start;
            self.original
                .copy_into(range.start..range.end.min(start), 0, &mut result);
            edit.parsed.copy_into(
                range.start.saturating_sub(start)..range.end.min(edit.end).saturating_sub(start),
                start as isize,
                &mut result,
            );
            if range.end > edit.end {
                let shift = edit.end as isize - edit.original.end as isize;
                let suffix = shifted(range.start.max(edit.end)..range.end, -shift);
                self.original.copy_into(suffix, shift, &mut result);
            }
        } else {
            self.original.copy_into(range, 0, &mut result);
        }
        result.finalize_no_spell();
        result
    }
}

impl Index {
    fn extra_image_lines_starting_in(
        &self,
        text: &Rope,
        range: Range<usize>,
        shift: isize,
    ) -> usize {
        if range.is_empty() {
            return 0;
        }
        let first = self
            .images
            .partition_point(|img| img.range.start < range.start);
        self.images[first..]
            .iter()
            .take_while(|img| img.range.start < range.end)
            .map(|img| image_extra_lines(text, &img.range, shift))
            .sum()
    }

    fn extra_image_lines_ending_in(
        &self,
        text: &Rope,
        range: Range<usize>,
        shift: isize,
    ) -> usize {
        if range.is_empty() {
            return 0;
        }
        let first = self
            .images
            .partition_point(|img| img.range.end <= range.start);
        self.images[first..]
            .iter()
            .take_while(|img| img.range.end <= range.end)
            .map(|img| image_extra_lines(text, &img.range, shift))
            .sum()
    }

    fn copy_into(
        &self,
        range: Range<usize>,
        shift: isize,
        result: &mut Index,
    ) {
        if range.is_empty() {
            return;
        }
        let first = self
            .spans
            .partition_point(|s| s.furthest_end <= range.start);
        for span in self.spans[first..]
            .iter()
            .take_while(|s| s.range.start < range.end)
        {
            if span.range.end <= range.start {
                continue;
            }
            let range = shifted(span.range.clone(), shift);
            match span.style {
                Style::Link(i) => {
                    let link = &self.links[i];
                    result.link(Link {
                        range,
                        label: link.label.clone().map(|r| shifted(r, shift)),
                        target: link.target.clone(),
                    });
                }
                Style::Image(i) => {
                    let image = &self.images[i];
                    result.image(Image {
                        range,
                        kind: image.kind.clone(),
                    });
                }
                other => result.push(range, other),
            }
        }
        let first_no_img = self.no_images.partition_point(|r| r.end <= range.start);
        for r in self.no_images[first_no_img..]
            .iter()
            .take_while(|r| r.start < range.end)
        {
            result.no_image(shifted(r.clone(), shift));
        }
        let first_no_spell = self.no_spell.partition_point(|r| r.end <= range.start);
        for r in self.no_spell[first_no_spell..]
            .iter()
            .take_while(|r| r.start < range.end)
        {
            let clipped = r.start.max(range.start)..r.end.min(range.end);
            if !clipped.is_empty() {
                result.push_no_spell(shifted(clipped, shift));
            }
        }
        let first_block = self
            .suppressed_blocks
            .partition_point(|r| r.end <= range.start);
        result.suppressed_blocks.extend(
            self.suppressed_blocks[first_block..]
                .iter()
                .take_while(|r| r.start < range.end)
                .map(|r| BlockSpan {
                    start: r.start.checked_add_signed(shift).expect("offset"),
                    body_start: r
                        .body_start
                        .map(|bs| bs.checked_add_signed(shift).expect("offset")),
                    end: r.end.checked_add_signed(shift).expect("offset"),
                }),
        );
        let first = self.tables.partition_point(|r| r.start < range.start);
        result.tables.extend(
            self.tables[first..]
                .iter()
                .take_while(|r| r.start < range.end)
                .map(|r| shifted(r.clone(), shift)),
        );
        result.details.extend(
            self.details
                .iter()
                .filter(|d| d.range.end > range.start && d.range.start < range.end)
                .map(|d| shift_details(d, shift)),
        );
    }
}

fn shift_details(
    block: &DetailsBlock,
    delta: isize,
) -> DetailsBlock {
    DetailsBlock {
        range: shifted(block.range.clone(), delta),
        open_tag: shifted(block.open_tag.clone(), delta),
        header: block.header.clone().map(|r| shifted(r, delta)),
        footer: block.footer.clone().map(|r| shifted(r, delta)),
        summary: block.summary.clone(),
        default_open: block.default_open,
    }
}

fn image_extra_lines(
    text: &Rope,
    range: &Range<usize>,
    shift: isize,
) -> usize {
    let translated = shifted(range.clone(), shift);
    let max = text.byte_len();
    let start = translated.start.min(max);
    let end = translated.end.min(max);
    text.line_of_byte(end)
        .saturating_sub(text.line_of_byte(start))
}

fn index_has_list_item_in(
    index: &Index,
    start: usize,
    end: usize,
) -> bool {
    let i = index.spans.partition_point(|s| s.range.start < start);
    for span in &index.spans[i..] {
        if span.range.start > end {
            break;
        }
        if matches!(span.style, Style::Bullet(_) | Style::Number(_)) {
            return true;
        }
    }
    false
}

fn index_quote_cols_in(
    index: &Index,
    start: usize,
    end: usize,
    cols: &mut Vec<usize>,
) {
    let first = index.spans.partition_point(|s| s.furthest_end <= start);
    for span in &index.spans[first..] {
        if span.range.start > end {
            break;
        }
        if span.range.end <= start {
            continue;
        }
        if let Style::BlockQuote {
            depth,
            container_col,
            ..
        } = span.style
        {
            let idx = usize::from(depth);
            if cols.len() <= idx {
                cols.resize(idx + 1, 0);
            }
            cols[idx] = cols[idx].max(usize::from(container_col));
        }
    }
}

fn starts_with_frontmatter_header(text: &Rope) -> bool {
    if text.line_len() < 2 {
        return false;
    }
    let first = text.line(0).to_string();
    if first.trim_end_matches(['\r', '\n', ' ', '\t']) != "---" {
        return false;
    }
    let second = text.line(1).to_string();
    !second.trim_end_matches(['\r', '\n', ' ', '\t']).is_empty()
}

fn shifted(
    range: Range<usize>,
    delta: isize,
) -> Range<usize> {
    // The prefix and suffix end at top-level block boundaries. A span in
    // the suffix can never extend back into the replaced section.
    let translate = |i: usize| {
        i.checked_add_signed(delta)
            .expect("offset in unchanged block")
    };
    translate(range.start)..translate(range.end)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compare(
        preview: &Preview,
        rope: &Rope,
        cursor: usize,
    ) {
        let text = rope.to_string();
        let range = 0..text.len();
        let full = parse(&text, &mut SyntaxCache::default());
        let partial = preview.window(range.clone());
        for table in &full.tables {
            assert_eq!(preview.table_at(table.start + 1), *table);
        }
        for offset in [0, cursor, text.len()] {
            let expected = full.formats(&text, range.clone(), offset, None);
            let actual = partial.formats(&text, range.clone(), offset, None);
            assert_eq!(actual.tables, expected.tables);
            assert_eq!(actual.images, expected.images);
            assert_eq!(actual.formats.bytes, expected.formats.bytes);
            assert_eq!(actual.links.len(), expected.links.len());
            for (a, b) in actual.links.iter().zip(expected.links) {
                assert_eq!(a.range, b.range);
                assert_eq!(a.target, b.target);
            }
        }
    }

    #[test]
    fn only_reference_links_need_distant_definitions() {
        let text = "[id]: target.md\n\nother\n\nbefore\n\nedit\n\nafter";
        let start = text.find("edit").unwrap();
        for (value, local) in [
            ("[id](url)", true),
            ("[id]", false),
            ("[word][id]", false),
            ("[id][]", false),
        ] {
            let mut preview = Preview::new(text, &mut SyntaxCache::default());
            let before = Rope::from(text);
            let mut rope = before.clone();
            rope.replace(start..start + 4, value);
            assert_eq!(
                preview.update(&before, &rope, start..start + 4, value.len()),
                local,
                "{value}"
            );
            if local {
                compare(&preview, &rope, start);
            }
        }
    }

    #[test]
    fn a_large_paste_rebuilds_checkpoints_before_typing_continues() {
        let text = "head\n\nbody\n\ntail";
        let paste = "another paragraph\n\n".repeat(2000);
        let mut preview = Preview::new(text, &mut SyntaxCache::default());
        let before = Rope::from(text);
        let mut rope = before.clone();
        rope.insert(6, &paste);
        assert!(!preview.update(&before, &rope, 6..6, paste.len()));
        let mut preview = Preview::new(&rope.to_string(), &mut SyntaxCache::default());
        let cursor = 6 + paste.len();
        let before = rope.clone();
        rope.insert(cursor, "x");
        assert!(preview.update(&before, &rope, cursor..cursor, 1));
        assert!(preview.edit.unwrap().original.len() < 100);
    }

    #[test]
    fn partial_windows_after_deletion_match_fresh_formatting() {
        let text =
            "**first**\n\n# Heading\n\nbefore\n\nedit **here**\n\nafter\n\n[link](url)\n\nlast";
        let mut preview = Preview::new(text, &mut SyntaxCache::default());
        let start = text.find("edit").unwrap();
        let mut rope = Rope::from(text);
        for i in (start..start + 4).rev() {
            let before = rope.clone();
            rope.delete(i..i + 1);
            assert!(preview.update(&before, &rope, i..i + 1, 0));
            let source = rope.to_string();
            let full = parse(&source, &mut SyntaxCache::default());
            let guard = source.find("after").unwrap();
            let link = source.find("[link]").unwrap();
            for range in [
                0..guard,
                start..guard,
                start..source.len(),
                link..source.len(),
            ] {
                let actual = preview.window(range.clone()).formats(
                    &source[range.clone()],
                    range.clone(),
                    i,
                    None,
                );
                let expected = full.formats(&source[range.clone()], range, i, None);
                assert_eq!(actual.formats.bytes, expected.formats.bytes);
                assert_eq!(actual.links.len(), expected.links.len());
            }
        }
        let guard = rope.to_string().find("after").unwrap();
        let before = rope.clone();
        rope.delete(guard - 1..guard);
        assert!(!preview.update(&before, &rope, guard - 1..guard, 0));
    }

    #[test]
    fn local_edits_rebase_links_tables_lists_and_colors() {
        let text = "first\n\n# Heading\n\nbefore\n\nedit **here**\n\nafter\n\n[link](url)\n\n1. \
                    item\n1. item\n\n```rust\nfn f() {}\n```\n\n|a|b|\n|-|-|\n|c|d|";
        let mut rope = Rope::from(text);
        let mut preview = Preview::new(text, &mut SyntaxCache::default());
        let start = text.find("edit").unwrap();
        let mut len = 4;
        for value in [
            "`test`",
            "a",
            "x\r\n\r\n# title",
            "",
            "[abc](page.md)",
            "界",
        ] {
            let before = rope.clone();
            let range = start..start + len;
            rope.replace(range.clone(), value);
            assert!(preview.update(&before, &rope, range, value.len()));
            len = value.len();
            compare(&preview, &rope, start + len);
        }
    }

    #[test]
    fn structural_edits_require_a_complete_parse() {
        let text = "a\n\nb\n\nedit\n\nuntouched\n\n**distant**";
        let before = Rope::from(text);
        let start = text.find("edit").unwrap();
        for value in ["```", "<!--", "[id]: url"] {
            let mut preview = Preview::new(text, &mut SyntaxCache::default());
            let mut rope = before.clone();
            let range = start..start + 4;
            rope.replace(range.clone(), value);
            assert!(
                !preview.update(&before, &rope, range, value.len()),
                "{value}"
            );
        }
    }

    #[test]
    fn repeated_typing_reparses_only_neighboring_blocks() {
        let text = "a **paragraph**\n\n".repeat(20000);
        let mut preview = Preview::new(&text, &mut SyntaxCache::default());
        let mut rope = Rope::from(text.as_str());
        let cursor = text.len() / 2;
        for i in 0..30 {
            let before = rope.clone();
            let offset = cursor + i;
            rope.insert(offset, "x");
            assert!(preview.update(&before, &rope, offset..offset, 1));
            let edit = preview.edit.as_ref().unwrap();
            assert!(edit.end + edit.guard_len - edit.original.start < 100);
        }
    }

    #[test]
    fn edits_at_block_boundaries_match_a_fresh_parse() {
        for newline in ["\n", "\r\n"] {
            let original = "a\n\n# Heading\n\n*one*\n\n2. item\n3. \
                            **item**\n\nnext\n\n[here](url)\n\nlast"
                .replace('\n', newline);
            let before = Rope::from(original.as_str());
            for i in 0..=original.len() {
                if original[..i].ends_with('\r') {
                    continue;
                }
                for insert in ["x", "\n", "**", "```\n", "\n> ", "\n\n1. ", "界"] {
                    let mut preview = Preview::new(&original, &mut SyntaxCache::default());
                    let mut rope = before.clone();
                    rope.insert(i, insert);
                    if preview.update(&before, &rope, i..i, insert.len()) {
                        compare(&preview, &rope, i + insert.len());
                    }
                }
            }
        }
    }

    #[test]
    fn frontmatter_boundary_edits_reparse_or_stay_consistent() {
        // Breaking the closing fence when a later `---` exists forces a full
        // reparse instead of accepting the unchanged `para1` guard.
        let text = "---\ntitle: hi\n---\n\npara1\n\npara2\n\n---\n\nafter\n";
        let mut preview = Preview::new(text, &mut SyntaxCache::default());
        let before = Rope::from(text);
        let mut rope = before.clone();
        rope.insert(15, "x");
        assert!(!preview.update(&before, &rope, 15..15, 1));

        // Completing a leading opening fence (`--` -> `---`) when a later `---`
        // exists also forces a full reparse.
        let text = "--\ntitle: hi\n\npara1\n\n---\n";
        let mut preview = Preview::new(text, &mut SyntaxCache::default());
        let before = Rope::from(text);
        let mut rope = before.clone();
        rope.insert(2, "-");
        assert!(!preview.update(&before, &rope, 2..2, 1));

        // Deleting a blank line right after `---` when a later `---` exists
        // also forces a full reparse.
        let text = "---\n\ntitle: hi\n\npara1\n\n---\n";
        let mut preview = Preview::new(text, &mut SyntaxCache::default());
        let before = Rope::from(text);
        let mut rope = before.clone();
        rope.delete(4..5);
        assert!(!preview.update(&before, &rope, 4..5, 0));

        // Ordinary edits inside valid closed frontmatter still stay local.
        let text = "---\ntitle: hi\n---\n\npara1\n\npara2\n";
        let mut preview = Preview::new(text, &mut SyntaxCache::default());
        let before = Rope::from(text);
        let mut rope = before.clone();
        rope.insert(13, "!");
        assert!(preview.update(&before, &rope, 13..13, 1));
        compare(&preview, &rope, 14);
    }

    use crate::document::Document;
    use crate::selection::Selection;

    #[test]
    fn incremental_multiline_image_window_expansion_avoids_double_counting() {
        use crop::Rope;

        // Separate each multiline image with a blank line so each image forms
        // its own paragraph checkpoint for incremental Preview updates.
        let mut doc = String::new();
        for i in 0..120 {
            doc.push_str(&format!("![a{i}\nb{i}\nc{i}](pic.png)\n\n"));
        }
        let mut cache = crate::markdown::SyntaxCache::default();
        let mut rope = Rope::from(doc.as_str());
        let mut preview = crate::markdown::Preview::new(&doc, &mut cache);

        // Apply a length-changing local edit in the middle so Preview.edit
        // produces three distinct segments (unchanged prefix, edited middle,
        // and non-zero shifted suffix).
        let mid = doc.find("a60").unwrap();
        let replacement = "edited_longer_60";
        let before = rope.clone();
        rope.replace(mid..mid + 3, replacement);
        assert!(preview.update(&before, &rope, mid..mid + 3, replacement.len()));

        let view = crate::layout::View {
            width: 40,
            height: 10,
            kitty: false,
        };
        let focus = rope.byte_of_line(240);
        let window = view.window(&rope, &preview, focus);
        let first_line = rope.line_of_byte(window.start);
        let last_line = rope.line_of_byte(window.start + window.text.len());
        // Each 4-line block (3-line image + blank line) displays as 2 rows, so
        // margin = 14 displayed rows needs 28 source lines on each side.
        assert!(first_line <= 240 - 28, "first_line={first_line}");
        assert!(last_line >= 240 + 28, "last_line={last_line}");

        // Verify incremental helpers across ranges crossing both edit
        // boundaries as well as ranges strictly inside the shifted suffix.
        let full_text = rope.to_string();
        let fresh = crate::markdown::parse(&full_text, &mut cache);
        let fresh_md = fresh.formats(&full_text, 0..full_text.len(), usize::MAX, None);
        for range in [
            rope.byte_of_line(50)..rope.byte_of_line(350),
            rope.byte_of_line(280)..rope.byte_of_line(420),
            rope.byte_of_line(10)..rope.byte_of_line(245),
        ] {
            let expected_start: usize = fresh_md
                .images
                .iter()
                .filter(|img| range.start <= img.range.start && img.range.start < range.end)
                .map(|img| {
                    rope.line_of_byte(img.range.end)
                        .saturating_sub(rope.line_of_byte(img.range.start))
                })
                .sum();
            let expected_end: usize = fresh_md
                .images
                .iter()
                .filter(|img| range.start < img.range.end && img.range.end <= range.end)
                .map(|img| {
                    rope.line_of_byte(img.range.end)
                        .saturating_sub(rope.line_of_byte(img.range.start))
                })
                .sum();
            assert_eq!(
                preview.extra_image_lines_starting_in(&rope, range.clone()),
                expected_start
            );
            assert_eq!(
                preview.extra_image_lines_ending_in(&rope, range),
                expected_end
            );
        }
    }

    #[test]
    fn large_highlighted_code_fence_keeps_window_lookup_local_and_marks_no_image() {
        use crop::Rope;

        let mut doc = String::from("```rust\n");
        for i in 0..200 {
            doc.push_str(&format!("let value_{i}: usize = {i};\n"));
        }
        doc.push_str("```\n");

        let mut cache = crate::markdown::SyntaxCache::default();
        let preview = crate::markdown::Preview::new(&doc, &mut cache);
        let rope = Rope::from(doc.as_str());
        let start = rope.byte_of_line(190);
        let end = rope.byte_len();
        let sub = preview.window(start..end);
        let md = sub.formats(&doc[start..end], start..end, usize::MAX, None);
        // All bytes inside the fence must be marked no_image.
        assert!(md.formats[start].no_image);
        // And syntax-color spans from lines 0..180 must not have been copied
        // into the tail window (verifying `furthest_end` was not polluted by
        // the fence).
        let full = crate::markdown::parse(&doc, &mut cache);
        assert!(
            sub.span_count() * 5 < full.span_count(),
            "tail window copied {} spans out of {}",
            sub.span_count(),
            full.span_count()
        );
        // Direct sanity check: formatting the tail window works cleanly and
        // marks syntax colors on the tail line.
        assert_ne!(md.formats[start].foreground, ratatui::style::Color::Reset);
    }

    #[test]
    fn completing_unclosed_leading_yaml_frontmatter_after_blank_lines() {
        // 5. Completing unclosed leading YAML frontmatter after blank lines
        //    triggers a full reparse.
        let unclosed = "---\na: 1\n\nb: 2\n\n";
        let mut doc = Document::new(unclosed.into());
        let mut syntax = Default::default();
        assert!(doc.preview(&mut syntax).details_blocks().is_empty());
        let end = doc.text.byte_len();
        doc.replace(Selection::at(end), end..end, "---\n", None);
        let blocks = doc.preview(&mut syntax).details_blocks();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].summary, "Frontmatter");
    }

    #[test]
    fn editing_frontmatter_closing_fence_with_later_rule_forces_reparse() {
        // 2. Editing a frontmatter closing fence when a later `---` exists
        //    forces a full reparse so the cached preview matches a fresh parse.
        let fm_with_rule = "---\ntitle: hi\n---\n\npara1\n\npara2\n\n---\n\nafter\n";
        let mut doc = Document::new(fm_with_rule.into());
        let mut syntax = Default::default();
        let before_blocks = doc.preview(&mut syntax).details_blocks();
        assert_eq!(before_blocks.len(), 1);
        assert_eq!(before_blocks[0].range, 0..17);

        // Break the first closing fence (`---` -> `-x--`), extending
        // frontmatter to the later `---`.
        doc.replace(Selection::at(15), 15..15, "x", None);
        let after_blocks = doc.preview(&mut syntax).details_blocks();
        let fresh = crate::markdown::parse(doc.source(), &mut Default::default());
        assert_eq!(after_blocks.len(), 1);
        assert_eq!(after_blocks[0].range, fresh.details[0].range);
        assert!(after_blocks[0].range.end > 30);
    }
}
