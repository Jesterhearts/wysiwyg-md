use std::collections::HashMap;
use std::ops::Range;
use std::sync::Mutex;

use crop::Rope;
use md_syntax::Block;
use md_syntax::BlockKind;
use md_syntax::CodeBlockKind;
use md_syntax::HeadingStyle;
use md_syntax::IncrementalParser;
use md_syntax::InlineKind;
use md_syntax::TextEdit;
use md_syntax::TextRange;
use md_syntax::TextSource;
use md_syntax::html::analyze_html;
use unicode_segmentation::UnicodeSegmentation;

use super::BlockContext;
use super::DetailsBlock;
use super::EnclosingContainer;
use super::EnclosingListItem;
use super::Index;
use super::RopeSource;
use super::Style;
use super::SyntaxCache;
use super::index::build_index_from_blocks;
use super::index::build_index_from_blocks_with_html;
use super::index::clean_setext_heading;
use super::index::clean_top_level_table_range;
use super::index::frontmatter_details_block;
use super::index::line_full_end_after;
use super::index::strip_trailing_line_end;
use super::is_details_open;
use super::md_syntax_options;
use super::syntax;
use super::syntax::FenceRunsCache;

#[derive(Default)]
struct HtmlCache {
    /// HTML `<details>` blocks (excluding leading frontmatter, which comes
    /// directly from `IncrementalParser::frontmatter()`).
    details: Vec<DetailsBlock>,
    /// True when cross-block HTML state (`<!--`, `<script>`, `<a href=...>`,
    /// CDATA, `<details>`, etc.) stays open across a top-level block boundary.
    has_cross_block_html: bool,
    /// Full document `Index` kept ONLY while `has_cross_block_html` is true so
    /// windowed queries see accurate cross-block HTML suppression and links.
    full_index: Option<Index>,
}

struct CachedWindow {
    covered: Range<usize>,
    index: Box<Index>,
}

struct CachedImages {
    covered: Range<usize>,
    ranges: Vec<Range<usize>>,
}

/// Maximum total highlightable fenced code bytes inside a cached top-level
/// block before `window()` clips syntax highlighting to the exact viewport.
const MAX_CACHED_WINDOW_CODE_BYTES: usize = 16 * 1024;

/// Incremental Markdown preview backed by [`md_syntax::IncrementalParser`].
pub struct Preview {
    rope: Rope,
    parser: IncrementalParser,
    syntax: SyntaxCache,
    fence_runs: FenceRunsCache,
    window_cache: Mutex<Option<CachedWindow>>,
    image_cache: Mutex<Option<CachedImages>>,
    html: HtmlCache,
}

impl Preview {
    #[cfg(test)]
    pub fn new(
        text: &str,
        cache: &mut SyntaxCache,
    ) -> Self {
        Self::from_rope(Rope::from(text), cache)
    }

    pub fn from_rope(
        rope: Rope,
        cache: &mut SyntaxCache,
    ) -> Self {
        let source = RopeSource(&rope);
        let parser = IncrementalParser::new(&source, md_syntax_options());
        let mut preview = Self {
            rope,
            parser,
            syntax: cache.clone(),
            fence_runs: FenceRunsCache::default(),
            window_cache: Mutex::new(None),
            image_cache: Mutex::new(None),
            html: HtmlCache::default(),
        };
        preview.refresh_html_cache();
        preview
    }

    fn refresh_html_cache(&mut self) {
        if !rope_contains_lt(&self.rope) {
            self.html = HtmlCache::default();
            return;
        }
        let source = RopeSource(&self.rope);
        let tree = self.parser.tree(&source);
        // Analyze HTML directly without building a full Index when no
        // cross-block HTML state stays open across top-level block boundaries.
        let html_doc = analyze_html(&source, &tree.blocks);
        let details: Vec<DetailsBlock> = html_doc
            .details
            .iter()
            .cloned()
            .map(DetailsBlock::from)
            .collect();
        let has_cross_block_html = html_doc.has_cross_block_html;
        let full_index = has_cross_block_html.then(|| {
            build_index_from_blocks_with_html(
                &source,
                &tree.blocks,
                html_doc,
                None,
                Some(&self.syntax),
                Some(&self.fence_runs),
            )
        });
        self.html = HtmlCache {
            details,
            has_cross_block_html,
            full_index,
        };
    }

    pub fn update(
        &mut self,
        before: &Rope,
        text: &Rope,
        range: Range<usize>,
        inserted: usize,
    ) -> bool {
        let delta = inserted as isize - range.len() as isize;
        let old_had_lt = rope_slice_contains_lt(before, range.clone());
        let edit = TextEdit::new(range.clone(), inserted);
        let summary = self.parser.apply_edit(edit, &RopeSource(text));
        self.rope = text.clone();

        let new_replaced = summary.replaced_range.start()..summary.replaced_range.end();
        self.fence_runs.apply_edit(&range, delta, &new_replaced);
        *self.window_cache.lock().unwrap_or_else(|p| p.into_inner()) = None;
        *self.image_cache.lock().unwrap_or_else(|p| p.into_inner()) = None;
        let new_has_lt = rope_slice_contains_lt(&self.rope, new_replaced.clone());

        if self.html.has_cross_block_html || (summary.defs_changed && rope_contains_lt(&self.rope))
        {
            self.refresh_html_cache();
            return true;
        }
        if self.html.details.is_empty() && !old_had_lt && !new_has_lt {
            return true;
        }
        let details_untouched = !edit_touches_details(before, &self.html.details, &range)
            && !replaced_overlaps_shifted_details(&self.html.details, &range, delta, &new_replaced);
        if details_untouched {
            if !old_had_lt && !new_has_lt {
                for block in &mut self.html.details {
                    if block.range.start >= range.end {
                        *block = shift_details(block, delta);
                    }
                }
                return true;
            }
            // Inspect only the replaced blocks with `analyze_html` before
            // falling back to a full document HTML scan so edits near
            // self-contained HTML such as `<em>word</em>` stay incremental.
            let source = RopeSource(&self.rope);
            let local_blocks = self.parser.blocks_in_range(&source, summary.replaced_range);
            let local_html = analyze_html(&source, &local_blocks);
            if !local_html.has_cross_block_html && local_html.details.is_empty() {
                for block in &mut self.html.details {
                    if block.range.start >= range.end {
                        *block = shift_details(block, delta);
                    }
                }
                return true;
            }
        }
        self.refresh_html_cache();
        true
    }

    pub fn details_blocks(&self) -> Vec<DetailsBlock> {
        let fm = self.parser.frontmatter().map(frontmatter_details_block);
        let mut out = Vec::with_capacity(self.html.details.len() + usize::from(fm.is_some()));
        if let Some(fm) = fm {
            out.push(fm);
        }
        out.extend(self.html.details.iter().cloned());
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

    pub fn extra_setext_lines_in(
        &self,
        range: Range<usize>,
        open: &HashMap<usize, bool>,
    ) -> usize {
        if range.is_empty() {
            return 0;
        }
        let len = self.rope.byte_len();
        let start = range.start.min(len);
        let end = range.end.min(len);
        if start >= end {
            return 0;
        }
        let clamped = start..end;
        if let Some(full) = &self.html.full_index {
            return count_visible_underlines(
                &full.setext_underlines,
                &clamped,
                &self.html.details,
                open,
            );
        }
        if let Some(cached) = self
            .window_cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            && cached.covered.start <= clamped.start
            && clamped.end <= cached.covered.end
        {
            return count_visible_underlines(
                &cached.index.setext_underlines,
                &clamped,
                &self.html.details,
                open,
            );
        }
        let source = RopeSource(&self.rope);
        let blocks = self
            .parser
            .block_structure_in_range(TextRange::new(start, end));
        let mut underlines = Vec::new();
        md_syntax::walk_blocks(&blocks, |block| {
            if let BlockKind::Heading {
                style: HeadingStyle::Setext,
                content,
                marker,
                lines,
                ..
            } = &block.kind
                && !lines.is_empty()
                && let Some(clean) = clean_setext_heading(&source, *content, *marker)
            {
                underlines.push(clean.underline_start);
            }
        });
        count_visible_underlines(&underlines, &clamped, &self.html.details, open)
    }

    pub fn block_context_at(
        &self,
        offset: usize,
    ) -> BlockContext {
        let len = self.rope.byte_len();
        if offset > len {
            return BlockContext::Normal;
        }
        let source = RopeSource(&self.rope);
        let blocks = self.parser.block_structure_at(offset);
        let mut multiline_para: Option<TextRange> = None;
        let mut found = BlockContext::Normal;

        md_syntax::walk_blocks(&blocks, |block| {
            if found != BlockContext::Normal {
                return;
            }
            match &block.kind {
                BlockKind::Frontmatter { .. } => {
                    if offset <= block.range.end() {
                        found = BlockContext::Suppressed;
                    }
                }
                BlockKind::CodeBlock { kind, .. } => {
                    let mut start = block.range.start();
                    while start > 0 && matches!(source.byte_at(start - 1), Some(b' ' | b'\t')) {
                        start -= 1;
                    }
                    let end =
                        strip_trailing_line_end(&source, block.range.start(), block.range.end());
                    if offset < start || offset > end {
                        return;
                    }
                    match kind {
                        CodeBlockKind::Fenced { open_fence, .. } => {
                            let after_open = line_full_end_after(&source, open_fence.end());
                            let body_start = (after_open > open_fence.end() && after_open <= end)
                                .then_some(after_open);
                            found = if body_start.is_some_and(|bs| offset >= bs) {
                                BlockContext::Suppressed
                            } else {
                                BlockContext::FencedCodeOpening
                            };
                        }
                        CodeBlockKind::Indented => {
                            found = BlockContext::Suppressed;
                        }
                    }
                }
                BlockKind::HtmlBlock { .. } => {
                    let mut start = block.range.start();
                    while start > 0 && matches!(source.byte_at(start - 1), Some(b' ' | b'\t')) {
                        start -= 1;
                    }
                    let end =
                        strip_trailing_line_end(&source, block.range.start(), block.range.end());
                    if offset >= start && offset <= end {
                        found = BlockContext::Suppressed;
                    }
                }
                BlockKind::ThematicBreak { .. } => {
                    let end =
                        strip_trailing_line_end(&source, block.range.start(), block.range.end());
                    if offset >= block.range.start() && offset <= end {
                        found = BlockContext::Suppressed;
                    }
                }
                BlockKind::Paragraph { lines, .. } | BlockKind::Heading { lines, .. }
                    if lines.len() > 1
                        && offset >= block.range.start()
                        && offset
                            <= markdown_line_content_end_after(&source, block.range.end()) =>
                {
                    multiline_para = Some(block.range);
                }
                _ => {}
            }
        });

        if found != BlockContext::Normal {
            return found;
        }

        // Trailing horizontal whitespace at the end of a line can sit beyond a
        // paragraph's parsed range while still belonging to a multiline inline
        // code or math span's closing line; probe the last non-whitespace byte
        // on the same line when needed.
        if multiline_para.is_none() {
            let mut probe = offset;
            while probe > 0 && matches!(source.byte_at(probe - 1), Some(b' ' | b'\t')) {
                probe -= 1;
            }
            if probe < offset {
                let probe_blocks = self.parser.block_structure_at(probe);
                md_syntax::walk_blocks(&probe_blocks, |block| {
                    if multiline_para.is_some() {
                        return;
                    }
                    if let BlockKind::Paragraph { lines, .. } | BlockKind::Heading { lines, .. } =
                        &block.kind
                        && lines.len() > 1
                        && offset >= block.range.start()
                        && offset <= markdown_line_content_end_after(&source, block.range.end())
                    {
                        multiline_para = Some(block.range);
                    }
                });
            }
        }

        // Check multiline inline code spans and multiline math inside a
        // touching multiline paragraph (using IncrementalParser's inline
        // cache).
        if let Some(para_range) = multiline_para {
            let parsed = self.parser.blocks_in_range(&source, para_range);
            let offset_line_start = markdown_line_start(&source, offset);
            let mut suppressed = false;
            md_syntax::walk_blocks(&parsed, |block| {
                if suppressed {
                    return;
                }
                if let BlockKind::Paragraph { inlines, .. } | BlockKind::Heading { inlines, .. } =
                    &block.kind
                {
                    md_syntax::walk_inlines(inlines, |inl| {
                        if suppressed {
                            return;
                        }
                        let delim_width = match &inl.kind {
                            InlineKind::CodeSpan { ticks, .. } => *ticks,
                            InlineKind::InlineMath { latex } if !latex.trim().is_empty() => 1,
                            InlineKind::DisplayMath { latex } if !latex.trim().is_empty() => 2,
                            _ => return,
                        };
                        if delim_width == 0 || inl.range.len() <= 2 * delim_width {
                            return;
                        }
                        let start = inl.range.start() + delim_width;
                        if offset < start || inl.range.end() < offset_line_start {
                            return;
                        }
                        if source.slice_range(inl.range).contains(['\n', '\r'])
                            && offset <= markdown_line_content_end_after(&source, inl.range.end())
                        {
                            suppressed = true;
                        }
                    });
                }
            });
            if suppressed {
                return BlockContext::Suppressed;
            }
        }

        BlockContext::Normal
    }

    pub fn has_list_item_in(
        &self,
        range: Range<usize>,
    ) -> bool {
        let len = self.rope.byte_len();
        if range.start > len {
            return false;
        }
        let end = range.end.min(len);
        let blocks = if range.start == end {
            self.parser.block_structure_at(range.start)
        } else {
            self.parser
                .block_structure_in_range(TextRange::new(range.start, (end + 1).min(len)))
        };
        let mut found = false;
        md_syntax::walk_blocks(&blocks, |block| {
            if found {
                return;
            }
            if let BlockKind::List { items, .. } = &block.kind {
                for item in items {
                    let marker = item.marker.start();
                    if range.start <= marker && marker <= end {
                        found = true;
                        return;
                    }
                }
            }
        });
        found
    }

    pub fn list_item_selection_bounds_at(
        &self,
        offset: usize,
    ) -> Option<Range<usize>> {
        let source = RopeSource(&self.rope);
        super::list_selection::list_item_selection_bounds_at(&source, &self.parser, offset)
    }

    /// Returns the innermost list item that directly owns the leaf block at
    /// `offset`, if any.
    ///
    /// Returns `None` when `offset` sits inside a nested container inside the
    /// list item (such as a blockquote or footnote definition) or inside a
    /// block where Enter should not insert a new list entry (such as a table,
    /// code block, HTML block, thematic break, or frontmatter).
    pub fn enclosing_list_item_at(
        &self,
        offset: usize,
    ) -> Option<EnclosingListItem> {
        let len = self.rope.byte_len();
        if offset > len {
            return None;
        }
        let source = RopeSource(&self.rope);
        let blocks = self.parser.block_structure_at(offset);
        find_enclosing_list_item(&source, &blocks, offset)
    }

    /// Resolves the double-click word range at `offset` on lines containing
    /// decoded HTML entities or backslash escapes (`clich&eacute;`,
    /// `isn&apos;t`, `isn\'t`, `a &mdash; b`, `a\*b`).
    ///
    /// Design rationale: only decoded entities and escaped punctuation are
    /// collapsed to their displayed characters for word splitting. Paired
    /// Markdown delimiters (`**`, `*`, `[...]`, `(url)`) and list markers are
    /// intentionally kept as literal source characters so they remain word
    /// boundaries. Skipping hidden Markdown delimiters would cross formatting
    /// boundaries (for example selecting `abc**def` out of `abc**def**`) and
    /// leave unmatched syntax behind on replacement, diverging from the
    /// editor's raw-source word behavior. Keeping raw digits also preserves
    /// full multi-digit list numbers (such as `99.` displayed as `2.`).
    #[allow(clippy::too_many_arguments)]
    pub fn rendered_word_range(
        &self,
        text: &str,
        offset: usize,
        reveal_cursor: usize,
        reveal_anchor: usize,
        active_match: Option<&Range<usize>>,
        text_sizing: bool,
        window_bounds: Option<Range<usize>>,
    ) -> Option<Range<usize>> {
        if offset >= text.len() || !text.is_char_boundary(offset) {
            return None;
        }
        let mut line_start = text[..offset].rfind(['\n', '\r']).map_or(0, |i| i + 1);
        let mut line_end = text[offset..]
            .find(['\n', '\r'])
            .map_or(text.len(), |i| offset + i);
        if let Some(bounds) = window_bounds {
            line_start = line_start.max(bounds.start.min(text.len()));
            line_end = line_end.min(bounds.end.min(text.len()));
        }
        if offset < line_start
            || offset >= line_end
            || !text.is_char_boundary(line_start)
            || !text.is_char_boundary(line_end)
        {
            return None;
        }
        let line = &text[line_start..line_end];
        if !line.contains('&') && !line.contains('\\') {
            return None;
        }
        let md = if let Some(full) = &self.html.full_index {
            full.formats_for_selection(
                line,
                line_start..line_end,
                reveal_cursor,
                reveal_anchor,
                active_match,
                text_sizing,
            )
        } else {
            let cached = {
                let guard = self.window_cache.lock().unwrap_or_else(|p| p.into_inner());
                guard
                    .as_ref()
                    .filter(|c| c.covered.start <= line_start && line_end <= c.covered.end)
                    .map(|c| {
                        c.index.formats_for_selection(
                            line,
                            line_start..line_end,
                            reveal_cursor,
                            reveal_anchor,
                            active_match,
                            text_sizing,
                        )
                    })
            };
            cached.unwrap_or_else(|| {
                self.window(line_start..line_end).formats_for_selection(
                    line,
                    line_start..line_end,
                    reveal_cursor,
                    reveal_anchor,
                    active_match,
                    text_sizing,
                )
            })
        };

        fn push_hidden_boundaries(
            line: &str,
            line_start: usize,
            from: usize,
            to: usize,
            display: &mut String,
            pieces: &mut Vec<(Range<usize>, Range<usize>)>,
        ) {
            let mut p = from;
            while p < to {
                let Some(ch) = line[p - line_start..].chars().next() else {
                    break;
                };
                let src_end = (p + ch.len_utf8()).min(to);
                let d_start = display.len();
                // Emit a non-word boundary sentinel so hidden delimiters such
                // as emphasis `_` never merge into adjacent words.
                display.push('\u{001F}');
                pieces.push((d_start..display.len(), p..src_end));
                p = src_end;
            }
        }

        let mut display = String::with_capacity(line.len());
        let mut pieces: Vec<(Range<usize>, Range<usize>)> = Vec::with_capacity(line.len());
        let mut pos = line_start;
        while pos < line_end {
            let fmt = md.formats[pos];
            if let super::FormatText::Entity(entity) = fmt.text {
                let src_end = (pos + usize::from(entity.source_len)).min(line_end);
                let d_start = display.len();
                display.push_str(entity.text.as_str());
                pieces.push((d_start..display.len(), pos..src_end));
                pos = src_end;
                continue;
            }
            if matches!(fmt.text, super::FormatText::ListNumber(_)) {
                let mut end = pos + 1;
                while end < line_end
                    && md.formats[end].visibility == super::Visibility::HiddenClosing
                    && line.as_bytes()[end - line_start].is_ascii_digit()
                {
                    end += 1;
                }
                let d_start = display.len();
                display.push_str(&line[pos - line_start..end - line_start]);
                pieces.push((d_start..display.len(), pos..end));
                pos = end;
                continue;
            }
            if fmt.visibility == super::Visibility::HiddenOpening {
                let mut scan = pos + 1;
                while scan < line_end
                    && md.formats[scan].visibility == super::Visibility::HiddenOpening
                {
                    scan += 1;
                }
                if scan < line_end
                    && let super::FormatText::Escaped { prefix_len } = md.formats[scan].text
                    && scan >= pos + usize::from(prefix_len)
                {
                    let escape_start = scan - usize::from(prefix_len);
                    push_hidden_boundaries(
                        line,
                        line_start,
                        pos,
                        escape_start,
                        &mut display,
                        &mut pieces,
                    );
                    let ch = line[scan - line_start..].chars().next()?;
                    let src_end = scan + ch.len_utf8();
                    let d_start = display.len();
                    display.push(ch);
                    pieces.push((d_start..display.len(), escape_start..src_end));
                    pos = src_end;
                } else {
                    push_hidden_boundaries(line, line_start, pos, scan, &mut display, &mut pieces);
                    pos = scan;
                }
                continue;
            }
            let ch = line[pos - line_start..].chars().next()?;
            let src_end = pos + ch.len_utf8();
            let d_start = display.len();
            if fmt.is_hidden() {
                display.push('\u{001F}');
            } else {
                display.push(ch);
            }
            pieces.push((d_start..display.len(), pos..src_end));
            pos = src_end;
        }

        let target_piece = pieces.iter().find(|(_, src)| src.contains(&offset))?;
        let display_pos = target_piece.0.start;
        let word_disp = display
            .split_word_bound_indices()
            .map(|(start, part)| start..start + part.len())
            .find(|r| r.contains(&display_pos))?;
        let first = pieces
            .iter()
            .find(|(d, _)| d.end > word_disp.start && d.start < word_disp.end)?;
        let last = pieces
            .iter()
            .rfind(|(d, _)| d.end > word_disp.start && d.start < word_disp.end)?;
        Some(first.1.start..last.1.end)
    }

    pub fn quote_markers_in(
        &self,
        range: Range<usize>,
    ) -> Vec<usize> {
        let len = self.rope.byte_len();
        if range.start > len {
            return Vec::new();
        }
        let end = range.end.min(len);
        let blocks = if range.start == end {
            self.parser.block_structure_at(range.start)
        } else {
            self.parser
                .block_structure_in_range(TextRange::new(range.start, (end + 1).min(len)))
        };
        let mut markers = Vec::new();
        md_syntax::walk_blocks(&blocks, |block| {
            if let BlockKind::BlockQuote { marker_ranges, .. } = &block.kind {
                let first = marker_ranges.partition_point(|m| m.start() < range.start);
                for m in &marker_ranges[first..] {
                    if m.start() > end {
                        break;
                    }
                    markers.push(m.start());
                }
            }
        });
        markers.sort_unstable();
        markers.dedup();
        markers
    }

    pub fn quote_cols_in(
        &self,
        range: Range<usize>,
    ) -> Vec<usize> {
        let markers = self.quote_markers_in(range);
        if markers.is_empty() {
            return Vec::new();
        }
        let source = RopeSource(&self.rope);
        markers
            .into_iter()
            .map(|pos| {
                let line_start = self.rope.byte_of_line(
                    self.rope
                        .line_of_byte(rope_floor_char_boundary(&self.rope, pos)),
                );
                let prefix = source.slice_range(TextRange::new(line_start.min(pos), pos));
                md_syntax::text::advance_columns(0, &prefix)
            })
            .collect()
    }

    pub fn table_at(
        &self,
        offset: usize,
    ) -> Range<usize> {
        let len = self.rope.byte_len();
        if offset > len {
            return offset..offset;
        }
        if let Some(full) = &self.html.full_index {
            return find_range_at(&full.tables, offset);
        }
        if let Some(cached) = self
            .window_cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            && cache_covers_point(&cached.covered, offset, len)
        {
            return find_range_at(&cached.index.tables, offset);
        }
        let source = RopeSource(&self.rope);
        let blocks = self.parser.block_structure_at(offset);
        let mut found = None;
        md_syntax::walk_blocks(&blocks, |block| {
            if found.is_none()
                && let Some(table_range) = clean_top_level_table_range(&source, block)
                && table_range.start <= offset
                && offset <= table_range.end
            {
                found = Some(table_range);
            }
        });
        found.unwrap_or(offset..offset)
    }

    pub fn image_at(
        &self,
        offset: usize,
    ) -> Range<usize> {
        let len = self.rope.byte_len();
        if offset > len {
            return offset..offset;
        }
        if let Some(full) = &self.html.full_index {
            return find_image_in_slice(&full.images, offset);
        }
        if let Some(cached) = self
            .window_cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            && cache_covers_point(&cached.covered, offset, len)
        {
            return find_image_in_slice(&cached.index.images, offset);
        }
        if let Some(cached) = self
            .image_cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            && cache_covers_point(&cached.covered, offset, len)
        {
            return find_range_at(&cached.ranges, offset);
        }
        // Fast path: code blocks, frontmatter, headings, tables, and thematic
        // breaks never contain renderable images, so skip inline parsing and
        // syntax highlighting entirely.
        let structure = self.parser.block_structure_at(offset);
        if structure.is_empty()
            || structure.iter().all(|b| {
                matches!(
                    b.kind,
                    BlockKind::Frontmatter { .. }
                        | BlockKind::CodeBlock { .. }
                        | BlockKind::Heading { .. }
                        | BlockKind::Table { .. }
                        | BlockKind::ThematicBreak { .. }
                        | BlockKind::LinkDefinition(_)
                )
            })
        {
            return offset..offset;
        }
        let query = offset.saturating_sub(1)..offset.saturating_add(1).min(len);
        self.with_image_ranges_in(query, |ranges| find_range_at(ranges, offset))
    }

    pub fn extra_image_lines_starting_in(
        &self,
        text: &Rope,
        range: Range<usize>,
    ) -> usize {
        if range.is_empty() {
            return 0;
        }
        self.with_image_ranges_in(range.clone(), |ranges| {
            let first = ranges.partition_point(|r| r.start < range.start);
            ranges[first..]
                .iter()
                .take_while(|r| r.start < range.end)
                .map(|r| image_extra_lines(text, r, 0))
                .sum()
        })
    }

    pub fn extra_image_lines_ending_in(
        &self,
        text: &Rope,
        range: Range<usize>,
    ) -> usize {
        if range.is_empty() {
            return 0;
        }
        self.with_image_ranges_in(range.clone(), |ranges| {
            let first = ranges.partition_point(|r| r.end <= range.start);
            ranges[first..]
                .iter()
                .take_while(|r| r.start < range.end)
                .filter(|r| r.end > range.start && r.end <= range.end)
                .map(|r| image_extra_lines(text, r, 0))
                .sum()
        })
    }

    fn with_image_ranges_in<R>(
        &self,
        range: Range<usize>,
        f: impl FnOnce(&[Range<usize>]) -> R,
    ) -> R {
        let len = self.rope.byte_len();
        let start = range.start.min(len);
        let end = range.end.min(len);
        if start >= end {
            return f(&[]);
        }
        let clamped = start..end;
        if let Some(full) = &self.html.full_index {
            let first = full
                .images
                .partition_point(|img| img.range.end <= clamped.start);
            let ranges: Vec<Range<usize>> = full.images[first..]
                .iter()
                .take_while(|img| img.range.start < clamped.end)
                .map(|img| img.range.clone())
                .collect();
            return f(&ranges);
        }
        if let Some(cached) = self
            .window_cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            && cached.covered.start <= clamped.start
            && clamped.end <= cached.covered.end
        {
            let first = cached
                .index
                .images
                .partition_point(|img| img.range.end <= clamped.start);
            let ranges: Vec<Range<usize>> = cached.index.images[first..]
                .iter()
                .take_while(|img| img.range.start < clamped.end)
                .map(|img| img.range.clone())
                .collect();
            return f(&ranges);
        }
        {
            let guard = self.image_cache.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(cached) = guard.as_ref()
                && cached.covered.start <= clamped.start
                && clamped.end <= cached.covered.end
            {
                return f(&cached.ranges);
            }
        }
        let source = RopeSource(&self.rope);
        let blocks = self
            .parser
            .blocks_in_range(&source, TextRange::new(start, end));
        let covered = blocks_covered_range(&blocks, &clamped);
        let idx = build_index_from_blocks(&source, &blocks, Some(covered.clone()), None, None);
        let ranges: Vec<Range<usize>> = idx.images.into_iter().map(|img| img.range).collect();
        let res = f(&ranges);
        *self.image_cache.lock().unwrap_or_else(|p| p.into_inner()) =
            Some(CachedImages { covered, ranges });
        res
    }

    pub fn window(
        &self,
        range: Range<usize>,
    ) -> Index {
        let len = self.rope.byte_len();
        let start = range.start.min(len);
        let end = range.end.min(len);
        if start >= end {
            return Index::default();
        }
        let clamped = start..end;
        if let Some(full) = &self.html.full_index {
            let mut out = Index::default();
            copy_index_window(full, &clamped, &mut out);
            return out;
        }
        {
            let guard = self.window_cache.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(cached) = guard.as_ref()
                && cached.covered.start <= clamped.start
                && clamped.end <= cached.covered.end
            {
                let mut out = Index::default();
                copy_index_window(&cached.index, &clamped, &mut out);
                out.details = self
                    .details_blocks()
                    .into_iter()
                    .filter(|d| d.range.end > clamped.start && d.range.start < clamped.end)
                    .collect();
                return out;
            }
        }
        let source = RopeSource(&self.rope);
        let blocks = self
            .parser
            .blocks_in_range(&source, TextRange::new(start, end));
        let covered = blocks_covered_range(&blocks, &clamped);
        let highlightable =
            total_highlightable_code_bytes(&blocks, MAX_CACHED_WINDOW_CODE_BYTES + 1);
        let build_window = if highlightable <= MAX_CACHED_WINDOW_CODE_BYTES {
            covered
        } else {
            clamped.clone()
        };
        let built = build_index_from_blocks(
            &source,
            &blocks,
            Some(build_window.clone()),
            Some(&self.syntax),
            Some(&self.fence_runs),
        );
        let mut out = Index::default();
        copy_index_window(&built, &clamped, &mut out);
        // Replace window-local details with authoritative document-wide
        // details overlapping `clamped` so enclosing `<details>` blocks remain
        // visible even when their tags lie outside the viewport.
        out.details = self
            .details_blocks()
            .into_iter()
            .filter(|d| d.range.end > clamped.start && d.range.start < clamped.end)
            .collect();
        *self.window_cache.lock().unwrap_or_else(|p| p.into_inner()) = Some(CachedWindow {
            covered: build_window,
            index: Box::new(built),
        });
        out
    }

    /// Measures the maximum unwrapped line width (in terminal columns) of a
    /// code block for centered prose layout, bounded by
    /// `MAX_CACHED_WINDOW_CODE_BYTES` and stopping early once any line reaches
    /// `cap_width`.
    ///
    /// Code blocks larger than `MAX_CACHED_WINDOW_CODE_BYTES` return
    /// `cap_width` immediately so centered mode renders giant code blocks at
    /// full terminal width (column 0). This keeps editing strictly O(viewport)
    /// and prevents horizontal shifts on scroll without maintaining a separate
    /// width cache.
    pub fn code_block_width(
        &self,
        range: Range<usize>,
        explicit_width: bool,
        cap_width: u16,
    ) -> u16 {
        let len = self.rope.byte_len();
        let start = range.start.min(len);
        let end = range.end.min(len);
        if start >= end {
            return 0;
        }
        if end - start > MAX_CACHED_WINDOW_CODE_BYTES {
            return cap_width;
        }
        let slice = self.rope.byte_slice(start..end);
        let mut max_width = 0u16;
        for line in slice.lines() {
            let w = measure_rope_line_width(&line, explicit_width);
            if w >= cap_width {
                return cap_width;
            }
            max_width = max_width.max(w);
        }
        max_width
    }
}

fn measure_rope_line_width(
    line: &crop::RopeSlice<'_>,
    explicit_width: bool,
) -> u16 {
    let len = line.byte_len();
    let trimmed = if len > 0 && line.byte(len - 1) == b'\r' {
        line.byte_slice(..len - 1)
    } else {
        *line
    };
    if trimmed
        .chunks()
        .all(|chunk| chunk.bytes().all(|b| (0x20..=0x7E).contains(&b)))
    {
        return u16::try_from(trimmed.byte_len()).unwrap_or(u16::MAX);
    }
    let text = trimmed.to_string();
    let mut width = 0u16;
    for raw in text.graphemes(true) {
        let symbol = crate::layout::printable(raw);
        let cells = u16::from(crate::layout::measure_glyph(symbol, explicit_width).base_width);
        width = width.saturating_add(cells);
    }
    width
}

fn find_enclosing_list_item(
    source: &dyn TextSource,
    mut blocks: &[Block],
    offset: usize,
) -> Option<EnclosingListItem> {
    enum RawAncestor<'a> {
        BlockQuote(&'a [TextRange]),
        ListItem {
            marker_start: usize,
            indent_cols: usize,
        },
        FootnoteDefinition {
            marker_start: usize,
        },
    }

    struct FoundItem {
        marker: Range<usize>,
        kind: md_syntax::ListKind,
        is_task: bool,
        ancestor_depth: usize,
    }

    let mut raw_ancestors: Vec<RawAncestor<'_>> = Vec::new();
    let mut innermost: Option<FoundItem> = None;

    while let Some(block) = find_entry_at(blocks, |b| b.range, source, offset) {
        match &block.kind {
            BlockKind::List { kind, items, .. } => {
                let item = find_entry_at(items, |it| it.range, source, offset)?;
                innermost = Some(FoundItem {
                    marker: item.marker.start()..item.marker.end(),
                    kind: *kind,
                    is_task: item.task.is_some(),
                    ancestor_depth: raw_ancestors.len(),
                });
                raw_ancestors.push(RawAncestor::ListItem {
                    marker_start: item.marker.start(),
                    indent_cols: item.indent_cols,
                });
                blocks = &item.children;
            }
            BlockKind::BlockQuote {
                marker_ranges,
                children,
                ..
            } => {
                raw_ancestors.push(RawAncestor::BlockQuote(marker_ranges));
                innermost = None;
                blocks = children;
            }
            BlockKind::FootnoteDefinition {
                marker_range,
                children,
                ..
            } => {
                raw_ancestors.push(RawAncestor::FootnoteDefinition {
                    marker_start: marker_range.start(),
                });
                innermost = None;
                blocks = children;
            }
            BlockKind::Paragraph { .. }
            | BlockKind::Heading { .. }
            | BlockKind::LinkDefinition(_) => {
                let found = innermost?;
                let marker_start = found.marker.start;
                let marker_line_start = markdown_line_start(source, marker_start);
                let ancestors = raw_ancestors[..found.ancestor_depth]
                    .iter()
                    .map(|ancestor| match ancestor {
                        RawAncestor::BlockQuote(markers) => {
                            let idx = markers.partition_point(|m| m.start() < marker_line_start);
                            let marker_on_line = markers
                                .get(idx)
                                .map(|m| m.start())
                                .filter(|&pos| pos < marker_start);
                            EnclosingContainer::BlockQuote { marker_on_line }
                        }
                        RawAncestor::ListItem {
                            marker_start: outer_start,
                            indent_cols,
                        } => EnclosingContainer::ListItem {
                            indent_cols: *indent_cols,
                            same_line: *outer_start >= marker_line_start
                                && *outer_start < marker_start,
                        },
                        RawAncestor::FootnoteDefinition {
                            marker_start: fn_start,
                        } => EnclosingContainer::FootnoteDefinition {
                            same_line: *fn_start >= marker_line_start && *fn_start < marker_start,
                        },
                    })
                    .collect();
                return Some(EnclosingListItem {
                    marker: found.marker,
                    kind: found.kind,
                    is_task: found.is_task,
                    ancestors,
                });
            }
            BlockKind::Frontmatter { .. }
            | BlockKind::CodeBlock { .. }
            | BlockKind::HtmlBlock { .. }
            | BlockKind::Table { .. }
            | BlockKind::ThematicBreak { .. } => return None,
        }
    }
    None
}

fn markdown_line_start(
    source: &dyn TextSource,
    offset: usize,
) -> usize {
    let mut i = offset.min(source.byte_len());
    while i > 0 {
        i -= 1;
        if matches!(source.byte_at(i), Some(b'\n' | b'\r')) {
            return i + 1;
        }
    }
    0
}

fn markdown_line_content_end_after(
    source: &dyn TextSource,
    offset: usize,
) -> usize {
    let len = source.byte_len();
    let mut i = offset.min(len);
    while i < len && !matches!(source.byte_at(i), Some(b'\n' | b'\r')) {
        i += 1;
    }
    i
}

fn find_entry_at<'a, T>(
    entries: &'a [T],
    range_of: impl Fn(&T) -> TextRange,
    source: &dyn TextSource,
    offset: usize,
) -> Option<&'a T> {
    let mut end_boundary = None;
    for entry in entries {
        let range = range_of(entry);
        let start = range.start();
        let end = strip_trailing_line_end(source, start, range.end());
        if offset < start || offset > end {
            continue;
        }
        // Prefer an entry starting at or strictly containing `offset` over an
        // earlier sibling whose exclusive end coincides with `offset`.
        if start == offset || offset < end {
            return Some(entry);
        }
        end_boundary.get_or_insert(entry);
    }
    end_boundary
}

fn cache_covers_point(
    covered: &Range<usize>,
    offset: usize,
    doc_len: usize,
) -> bool {
    if covered.is_empty() {
        return false;
    }
    let left_ok = covered.start < offset || (offset == 0 && covered.start == 0);
    let right_ok = offset < covered.end || (offset == doc_len && covered.end == doc_len);
    left_ok && right_ok
}

fn blocks_covered_range(
    blocks: &[md_syntax::Block],
    clamped: &Range<usize>,
) -> Range<usize> {
    let start = blocks
        .first()
        .map_or(clamped.start, |b| b.range.start().min(clamped.start));
    let end = blocks
        .last()
        .map_or(clamped.end, |b| b.range.end().max(clamped.end));
    start..end
}

fn total_highlightable_code_bytes(
    blocks: &[md_syntax::Block],
    limit: usize,
) -> usize {
    let mut total = 0usize;
    md_syntax::walk_blocks(blocks, |block| {
        if total >= limit {
            return;
        }
        if matches!(
            block.kind,
            BlockKind::CodeBlock {
                kind: CodeBlockKind::Fenced { .. },
                ..
            }
        ) && block.range.len() <= syntax::MAX_HIGHLIGHT_CODE_BYTES
        {
            total = total.saturating_add(block.range.len());
        }
    });
    total
}

fn find_image_in_slice(
    images: &[super::Image],
    offset: usize,
) -> Range<usize> {
    let first = images.partition_point(|img| img.range.end < offset);
    for img in &images[first..] {
        if img.range.start > offset {
            break;
        }
        if img.range.start <= offset && offset <= img.range.end {
            return img.range.clone();
        }
    }
    offset..offset
}

fn find_range_at(
    ranges: &[Range<usize>],
    offset: usize,
) -> Range<usize> {
    let first = ranges.partition_point(|r| r.end < offset);
    for r in &ranges[first..] {
        if r.start > offset {
            break;
        }
        if r.start <= offset && offset <= r.end {
            return r.clone();
        }
    }
    offset..offset
}

fn copy_index_window(
    index: &Index,
    range: &Range<usize>,
    out: &mut Index,
) {
    let first = index
        .spans
        .partition_point(|s| s.furthest_end <= range.start);
    for span in index.spans[first..]
        .iter()
        .take_while(|s| s.range.start < range.end)
    {
        if span.range.end <= range.start {
            continue;
        }
        match span.style {
            Style::Link(i) => out.link(index.links[i].clone()),
            Style::Image(i) => {
                out.image(index.images[i].clone());
            }
            style => out.push(span.range.clone(), style),
        }
    }
    let first_no_img = index.no_images.partition_point(|r| r.end <= range.start);
    for r in index.no_images[first_no_img..]
        .iter()
        .take_while(|r| r.start < range.end)
    {
        out.no_image(r.clone());
    }
    let first_no_spell = index.no_spell.partition_point(|r| r.end <= range.start);
    for r in index.no_spell[first_no_spell..]
        .iter()
        .take_while(|r| r.start < range.end)
    {
        out.push_no_spell(r.clone());
    }
    out.finalize_no_spell();
    let first_table = index.tables.partition_point(|r| r.end <= range.start);
    for r in index.tables[first_table..]
        .iter()
        .take_while(|r| r.start < range.end)
    {
        out.tables.push(r.clone());
    }
    let first_code = index.code_blocks.partition_point(|r| r.end < range.start);
    for r in index.code_blocks[first_code..]
        .iter()
        .take_while(|r| r.start <= range.end)
    {
        out.code_blocks.push(r.clone());
    }
    for d in &index.details {
        if d.range.end > range.start && d.range.start < range.end {
            out.details.push(d.clone());
        }
    }
}

fn rope_contains_lt(rope: &Rope) -> bool {
    rope.chunks().any(|c| c.contains('<'))
}

fn rope_slice_contains_lt(
    rope: &Rope,
    range: Range<usize>,
) -> bool {
    let start = range.start.min(rope.byte_len());
    let end = range.end.min(rope.byte_len());
    if start >= end {
        return false;
    }
    let start = rope_floor_char_boundary(rope, start);
    let end = rope_ceil_char_boundary(rope, end);
    rope.byte_slice(start..end)
        .chunks()
        .any(|c| c.contains('<'))
}

fn rope_floor_char_boundary(
    rope: &Rope,
    offset: usize,
) -> usize {
    let mut pos = offset.min(rope.byte_len());
    while pos > 0 && !rope.is_char_boundary(pos) {
        pos -= 1;
    }
    pos
}

fn rope_ceil_char_boundary(
    rope: &Rope,
    offset: usize,
) -> usize {
    let len = rope.byte_len();
    let mut pos = offset.min(len);
    while pos < len && !rope.is_char_boundary(pos) {
        pos += 1;
    }
    pos
}

fn edit_touches_details(
    before: &Rope,
    details: &[DetailsBlock],
    range: &Range<usize>,
) -> bool {
    let len = before.byte_len();
    for d in details {
        let line_start = before
            .byte_of_line(before.line_of_byte(rope_floor_char_boundary(before, d.range.start)));
        let end_line = before.line_of_byte(rope_floor_char_boundary(before, d.range.end));
        let line_end = if end_line + 1 < before.line_len() {
            before.byte_of_line(end_line + 1)
        } else {
            len
        };
        if range.start <= line_end && range.end >= line_start {
            return true;
        }
    }
    false
}

fn replaced_overlaps_shifted_details(
    details: &[DetailsBlock],
    edit_range: &Range<usize>,
    delta: isize,
    new_replaced: &Range<usize>,
) -> bool {
    details.iter().any(|d| {
        let shifted_range = if d.range.start >= edit_range.end {
            shifted(&d.range, delta)
        } else {
            d.range.clone()
        };
        new_replaced.start < shifted_range.end && shifted_range.start < new_replaced.end
    })
}

fn shift_details(
    d: &DetailsBlock,
    shift: isize,
) -> DetailsBlock {
    DetailsBlock {
        range: shifted(&d.range, shift),
        open_tag: shifted(&d.open_tag, shift),
        header: d.header.as_ref().map(|r| shifted(r, shift)),
        footer: d.footer.as_ref().map(|r| shifted(r, shift)),
        summary: d.summary.clone(),
        default_open: d.default_open,
    }
}

fn image_extra_lines(
    text: &Rope,
    range: &Range<usize>,
    shift: isize,
) -> usize {
    let shifted = shifted(range, shift);
    let len = text.byte_len();
    let start = rope_floor_char_boundary(text, shifted.start.min(len));
    let end = rope_floor_char_boundary(text, shifted.end.min(len));
    text.line_of_byte(end)
        .saturating_sub(text.line_of_byte(start))
}

fn shifted(
    range: &Range<usize>,
    shift: isize,
) -> Range<usize> {
    range.start.saturating_add_signed(shift)..range.end.saturating_add_signed(shift)
}

fn count_visible_underlines(
    underlines: &[usize],
    range: &Range<usize>,
    details: &[DetailsBlock],
    open: &HashMap<usize, bool>,
) -> usize {
    let first = underlines.partition_point(|&pos| pos < range.start);
    let mut count = 0usize;
    let mut d_idx = 0usize;
    let mut collapsed_end = 0usize;
    for &pos in &underlines[first..] {
        if pos >= range.end {
            break;
        }
        while d_idx < details.len() {
            let block = &details[d_idx];
            if block.range.start > pos {
                break;
            }
            if block.range.start >= collapsed_end && !is_details_open(open, block) {
                collapsed_end = collapsed_end.max(block.range.end);
            }
            d_idx += 1;
        }
        if pos < collapsed_end {
            continue;
        }
        count += 1;
    }
    count
}

#[cfg(test)]
mod tests {
    use crop::Rope;
    use md_syntax::TextEdit;

    use super::Preview;
    use super::RopeSource;
    use super::SyntaxCache;
    use crate::document::Document;
    use crate::markdown::parse;
    use crate::selection::Selection;

    fn compare(
        preview: &Preview,
        rope: &Rope,
        cursor: usize,
    ) {
        let source = rope.to_string();
        let expected = parse(&source, &mut SyntaxCache::default());
        let actual = preview.window(0..source.len());
        let a = actual.formats(&source, 0..source.len(), cursor, None);
        let b = expected.formats(&source, 0..source.len(), cursor, None);
        assert_eq!(a.formats.bytes, b.formats.bytes);
        assert_eq!(a.tables, b.tables);
        assert_eq!(a.details, b.details);
        assert_eq!(a.images, b.images);
        assert_eq!(
            a.links
                .iter()
                .map(|l| (&l.range, &l.target, l.revealed))
                .collect::<Vec<_>>(),
            b.links
                .iter()
                .map(|l| (&l.range, &l.target, l.revealed))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn reference_links_resolve_incrementally_against_distant_definitions() {
        let text = "[id]: target.md\n\nother\n\nbefore\n\nedit\n\nafter";
        let start = text.find("edit").unwrap();
        for value in ["[id](url)", "[id]", "[word][id]", "[id][]"] {
            let mut preview = Preview::new(text, &mut SyntaxCache::default());
            let before = Rope::from(text);
            let mut rope = before.clone();
            rope.replace(start..start + 4, value);
            assert!(preview.update(&before, &rope, start..start + 4, value.len()));
            compare(&preview, &rope, start);
        }
    }

    #[test]
    fn large_paste_updates_incrementally_and_keeps_typing_local() {
        let text = "head\n\nbody\n\ntail";
        let paste = "another paragraph\n\n".repeat(2000);
        let mut preview = Preview::new(text, &mut SyntaxCache::default());
        let before = Rope::from(text);
        let mut rope = before.clone();
        rope.insert(6, &paste);
        assert!(preview.update(&before, &rope, 6..6, paste.len()));
        let cursor = 6 + paste.len();
        let before = rope.clone();
        rope.insert(cursor, "x");
        assert!(preview.update(&before, &rope, cursor..cursor, 1));
        compare(&preview, &rope, cursor + 1);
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
        assert!(preview.update(&before, &rope, guard - 1..guard, 0));
        compare(&preview, &rope, guard - 1);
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
    fn structural_edits_stay_consistent_with_full_parse() {
        let text = "a\n\nb\n\nedit\n\nuntouched\n\n**distant**";
        let before = Rope::from(text);
        let start = text.find("edit").unwrap();
        for value in ["```", "<!--", "[id]: url"] {
            let mut preview = Preview::new(text, &mut SyntaxCache::default());
            let mut rope = before.clone();
            let range = start..start + 4;
            rope.replace(range.clone(), value);
            assert!(preview.update(&before, &rope, range, value.len()));
            compare(&preview, &rope, start + value.len());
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
            let summary = preview
                .parser
                .apply_edit(TextEdit::new(offset..offset, 1), &RopeSource(&rope));
            preview.rope = rope.clone();
            assert!(
                summary.reparsed_range.len() < 100,
                "reparsed {} bytes",
                summary.reparsed_range.len()
            );
            let _ = before;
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
                    assert!(preview.update(&before, &rope, i..i, insert.len()));
                    compare(&preview, &rope, i + insert.len());
                }
            }
        }
    }

    #[test]
    fn frontmatter_boundary_edits_reparse_or_stay_consistent() {
        let text = "---\ntitle: hi\n---\n\npara1\n\npara2\n\n---\n\nafter\n";
        let mut preview = Preview::new(text, &mut SyntaxCache::default());
        let before = Rope::from(text);
        let mut rope = before.clone();
        rope.insert(15, "x");
        assert!(preview.update(&before, &rope, 15..15, 1));
        compare(&preview, &rope, 16);

        let text = "--\ntitle: hi\n\npara1\n\n---\n";
        let mut preview = Preview::new(text, &mut SyntaxCache::default());
        let before = Rope::from(text);
        let mut rope = before.clone();
        rope.insert(2, "-");
        assert!(preview.update(&before, &rope, 2..2, 1));
        compare(&preview, &rope, 3);

        let text = "---\n\ntitle: hi\n\npara1\n\n---\n";
        let mut preview = Preview::new(text, &mut SyntaxCache::default());
        let before = Rope::from(text);
        let mut rope = before.clone();
        rope.delete(4..5);
        assert!(preview.update(&before, &rope, 4..5, 0));
        compare(&preview, &rope, 4);

        let text = "---\ntitle: hi\n---\n\npara1\n\npara2\n";
        let mut preview = Preview::new(text, &mut SyntaxCache::default());
        let before = Rope::from(text);
        let mut rope = before.clone();
        rope.insert(13, "!");
        assert!(preview.update(&before, &rope, 13..13, 1));
        compare(&preview, &rope, 14);
    }

    #[test]
    fn incremental_multiline_image_window_expansion_avoids_double_counting() {
        let mut doc = String::from("Intro\n\n");
        let mid = doc.len();
        doc.push_str("mid\n\n");
        let img_start = doc.len();
        doc.push_str("![line1\nline2\nline3](pic.png)\n\nOutro\n");

        let mut cache = SyntaxCache::default();
        let mut preview = Preview::new(&doc, &mut cache);
        let before = Rope::from(doc.as_str());
        let mut rope = before.clone();
        let replacement = "modified";
        rope.replace(mid..mid + 3, replacement);
        assert!(preview.update(&before, &rope, mid..mid + 3, replacement.len()));

        let delta = replacement.len() as isize - 3;
        let new_img_start = (img_start as isize + delta) as usize;
        let fresh = parse(&rope.to_string(), &mut SyntaxCache::default());
        let src = rope.to_string();
        let fresh_md = fresh.formats(&src, 0..src.len(), usize::MAX, None);

        for range in [
            0..new_img_start + 5,
            new_img_start..src.len(),
            0..src.len(),
            new_img_start + 2..new_img_start + 15,
        ] {
            let expected_start: usize = fresh_md
                .images
                .iter()
                .filter(|img| range.contains(&img.range.start))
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
        let mut doc = String::from("```rust\n");
        for i in 0..200 {
            doc.push_str(&format!("let value_{i}: usize = {i};\n"));
        }
        doc.push_str("```\n");

        let mut cache = SyntaxCache::default();
        let preview = Preview::new(&doc, &mut cache);
        let rope = Rope::from(doc.as_str());
        let start = rope.byte_of_line(190);
        let end = rope.byte_len();
        let sub = preview.window(start..end);
        let md = sub.formats(&doc[start..end], start..end, usize::MAX, None);
        assert!(md.formats[start].no_image);
        let full = parse(&doc, &mut cache);
        assert!(
            sub.span_count() * 5 < full.span_count(),
            "tail window copied {} spans out of {}",
            sub.span_count(),
            full.span_count()
        );
        assert!(md.formats[start].foreground.is_some());
    }

    #[test]
    fn completing_unclosed_leading_yaml_frontmatter_after_blank_lines() {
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
        let fm_with_rule = "---\ntitle: hi\n---\n\npara1\n\npara2\n\n---\n\nafter\n";
        let mut doc = Document::new(fm_with_rule.into());
        let mut syntax = Default::default();
        let before_blocks = doc.preview(&mut syntax).details_blocks();
        assert_eq!(before_blocks.len(), 1);
        assert_eq!(before_blocks[0].range, 0..17);

        doc.replace(Selection::at(15), 15..15, "x", None);
        let after_blocks = doc.preview(&mut syntax).details_blocks();
        let fresh = parse(doc.source(), &mut Default::default());
        assert_eq!(after_blocks.len(), 1);
        assert_eq!(after_blocks[0].range, fresh.details[0].range);
        assert!(after_blocks[0].range.end > 30);
    }

    #[test]
    fn utf8_boundaries_nested_tables_list_markers_cross_item_html_and_scripts() {
        // 1. UTF-8 multibyte chars right before line endings and 256-byte chunk
        //    boundaries never panic.
        let cjk_code = "    界\n";
        let _ = Preview::new(cjk_code, &mut SyntaxCache::default()).window(0..cjk_code.len());

        let mut utf8_details = String::from("界");
        utf8_details.push_str(&"a".repeat(253));
        utf8_details.push_str("\n\n<details>\n<summary>Hi</summary>\nbody\n</details>\n");
        let p = Preview::new(&utf8_details, &mut SyntaxCache::default());
        assert_eq!(p.details_blocks().len(), 1);

        // 2. Nested tables inside list items are returned by `table_at`.
        let mut nested_table = String::from("- item\n\n  | A | B |\n  | - | - |\n");
        for i in 0..40 {
            nested_table.push_str(&format!("  | {i} | v |\n"));
        }
        let tp = Preview::new(&nested_table, &mut SyntaxCache::default());
        let header_pos = nested_table.find("| A |").unwrap();
        let tr = tp.table_at(header_pos);
        assert!(tr.start <= header_pos && tr.end > nested_table.len() - 10);

        // 3. `has_list_item_in` checks parsed list markers, not continuation
        //    lines.
        let cont = "- first\n  2. second\n";
        let cp = Preview::new(cont, &mut SyntaxCache::default());
        let line1_start = cont.find("  2.").unwrap();
        assert!(cp.has_list_item_in(0..7));
        assert!(!cp.has_list_item_in(line1_start..cont.len() - 1));

        // 4. Open HTML across top-level list items suppresses images in
        //    single-item windows.
        let list_html = "- x <script>\n- ![img](foo.png)\n- end </script>\n";
        let lp = Preview::new(list_html, &mut SyntaxCache::default());
        let img_start = list_html.find("- ![img]").unwrap();
        let img_end = list_html.find("\n- end").unwrap();
        let sub_md = lp.window(img_start..img_end).formats(
            &list_html[img_start..img_end],
            img_start..img_end,
            usize::MAX,
            None,
        );
        assert!(sub_md.images.is_empty());

        // 5. Removing a distant reference definition refreshes HTML state when
        //    it exposes `<script>` inside an image alt description.
        let def_html = "![<script>][ref]\n\n![later](ok.png)\n\n[ref]: image.png\n";
        let mut dp = Preview::new(def_html, &mut SyntaxCache::default());
        let before = Rope::from(def_html);
        let mut after = before.clone();
        let def_pos = def_html.find("[ref]:").unwrap();
        after.delete(def_pos..def_html.len());
        assert!(dp.update(&before, &after, def_pos..def_html.len(), 0));
        let later_pos = def_html.find("![later]").unwrap();
        let later_end = later_pos + "![later](ok.png)".len();
        let after_str = after.to_string();
        let later_md = dp.window(later_pos..later_end).formats(
            &after_str[later_pos..later_end],
            later_pos..later_end,
            usize::MAX,
            None,
        );
        assert!(later_md.images.is_empty());

        // 6. Superscript and subscript keep their delimiters visible so `2^10^`
        //    does not render identically to `210`.
        let scripts = "2^10^ and H~2~O";
        let md = parse(scripts, &mut SyntaxCache::default()).formats(
            scripts,
            0..scripts.len(),
            usize::MAX,
            None,
        );
        for (i, ch) in scripts.char_indices() {
            if matches!(ch, '^' | '~') {
                assert!(!md.formats[i].is_hidden(), "delimiter at {i} was hidden");
            }
        }
    }

    #[test]
    fn block_highlight_cache_self_contained_html_fenced_line0_setext_math_and_delim_breaks() {
        // 1. Warm BlockHighlightCache hits reuse cached runs and invalidate or
        //    shift cleanly across edits.
        let src = "```rust\nlet a = 1;\n```\n\npara\n\n```rust\nlet b = 2;\n```\n";
        let mut preview = Preview::new(src, &mut SyntaxCache::default());
        let first_end = src.find("\n\npara").unwrap();
        let second_start = src.rfind("```rust").unwrap();
        let m1 = preview.window(0..first_end).formats(
            &src[0..first_end],
            0..first_end,
            usize::MAX,
            None,
        );
        let m2 = preview.window(second_start..src.len()).formats(
            &src[second_start..src.len()],
            second_start..src.len(),
            usize::MAX,
            None,
        );
        assert!(m1.formats[8].foreground.is_some());
        assert!(m2.formats[second_start + 8].foreground.is_some());
        // Edit the paragraph in between; the first fence stays in place and the
        // second fence shifts by +4 bytes while preserving syntax colors.
        let before = Rope::from(src);
        let mut after = before.clone();
        let para_pos = src.find("para").unwrap();
        after.insert(para_pos, "more");
        assert!(preview.update(&before, &after, para_pos..para_pos, 4));
        let after_str = after.to_string();
        let shifted = second_start + 4;
        let m2_after = preview.window(shifted..after_str.len()).formats(
            &after_str[shifted..after_str.len()],
            shifted..after_str.len(),
            usize::MAX,
            None,
        );
        assert!(m2_after.formats[shifted + 8].foreground.is_some());

        // 2. Editing a self-contained `<em>this</em>` paragraph in a large doc
        //    stays incremental without re-parsing all blocks for HTML state.
        let mut large = String::new();
        for i in 0..800 {
            large.push_str(&format!("Paragraph {i} with plain prose.\n\n"));
        }
        let target_pos = large.len();
        large.push_str("Inline <em>this</em> note.\n\n");
        for i in 800..1200 {
            large.push_str(&format!("Paragraph {i} tail.\n\n"));
        }
        let mut lp = Preview::new(&large, &mut SyntaxCache::default());
        let before_l = Rope::from(large.as_str());
        let mut after_l = before_l.clone();
        let edit_at = target_pos + "Inline <em>this</em> ".len();
        after_l.insert(edit_at, "x");
        assert!(lp.update(&before_l, &after_l, edit_at..edit_at, 1));
        assert!(!lp.html.has_cross_block_html);
        assert!(lp.html.full_index.is_none());

        // 3. Fenced code body line 0 inside a list item is suppressed by
        //    `block_context_at`.
        let list_fence = "- ~~~\n  - code\n  ~~~\n";
        let fp = Preview::new(list_fence, &mut SyntaxCache::default());
        let line0_pos = list_fence.find("- code").unwrap();
        assert_eq!(
            fp.block_context_at(line0_pos),
            super::BlockContext::Suppressed
        );

        // 4. Multiline math inside a Setext heading is recognized by
        //    `block_context_at`.
        let setext_math = "- $x\n  y$\n  ---\n";
        let mp = Preview::new(setext_math, &mut SyntaxCache::default());
        let math_pos = setext_math.find("y$").unwrap();
        assert_eq!(
            mp.block_context_at(math_pos),
            super::BlockContext::Suppressed
        );

        // 5. Inline formatting delimiters, links, and images break
        //    comment-close runs so `*foo--*>`, `foo--[>](url)`, and
        //    `foo--![>](x.png)` do not close an enclosing `<!--` HTML comment.
        for delim_comment in [
            "<div>\n<!--\n\n*foo--*> ![hidden](x.png)\n\n-->\n",
            "<div>\n<!--\n\nfoo--[>](url) ![hidden](x.png)\n\n-->\n",
            "<div>\n<!--\n\nfoo--![>](a.png) ![hidden](x.png)\n\n-->\n",
            "<div>\n<!--\n\n| -- | > |\n| - | - |\n\n![hidden](x.png)\n\n-->\n",
            "<div>\n<!--\n\n![*foo--*>](a.png) ![hidden](x.png)\n\n-->\n",
        ] {
            let dp = Preview::new(delim_comment, &mut SyntaxCache::default());
            let dmd = dp.window(0..delim_comment.len()).formats(
                delim_comment,
                0..delim_comment.len(),
                usize::MAX,
                None,
            );
            assert!(dmd.images.is_empty(), "{delim_comment:?}");
        }

        // 6. Pasting `<details><summary>Frontmatter</summary>body</details>`
        //    into an initialized empty preview refreshes `details_blocks()`.
        let mut ep = Preview::new("", &mut SyntaxCache::default());
        let before_e = Rope::from("");
        let html_fm = "<details><summary>Frontmatter</summary>body</details>";
        let after_e = Rope::from(html_fm);
        assert!(ep.update(&before_e, &after_e, 0..0, html_fm.len()));
        let details = ep.details_blocks();
        assert_eq!(details.len(), 1);
        assert_eq!(details[0].summary, "Frontmatter");
        assert_eq!(details[0].range, 0..html_fm.len());

        // 7. Indenting a large quoted list queries quote markers in batch and
        //    completes without quadratic per-line cloning.
        let mut quoted_list = String::new();
        for i in 0..500 {
            quoted_list.push_str(&format!("> - item {i}\n"));
        }
        let qrope = Rope::from(quoted_list.as_str());
        let qp = Preview::new(&quoted_list, &mut SyntaxCache::default());
        let op = crate::editing::indent_list(
            &qrope,
            Selection {
                anchor: 0,
                cursor: quoted_list.len(),
                drag_reveal: None,
            },
            false,
            &qp,
        )
        .expect("indent quoted list");
        assert!(op.replacement.starts_with(">   - item 0\n"));
        assert!(op.replacement.ends_with(">   - item 499"));

        // 8. Repeated viewport and image queries inside a large quoted list
        //    reuse the cached block index cleanly.
        let mid = quoted_list.len() / 2;
        let _ = qp.window(mid..mid + 80);
        assert!(qp.window_cache.lock().unwrap().is_some());
        let cached_cov = qp
            .window_cache
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .covered
            .clone();
        assert_eq!(cached_cov.start, 0);
        assert!(cached_cov.end >= quoted_list.len() - 1);
        assert_eq!(qp.image_at(mid + 10), mid + 10..mid + 10);
        assert_eq!(qp.table_at(mid + 10), mid + 10..mid + 10);
        assert_eq!(qp.extra_image_lines_starting_in(&qrope, mid..mid + 80), 0);

        // 9. Point lookups at the boundary of a cached half-open window fall
        //    back to the parser so adjacent images/tables are never missed.
        for (src, expect_img, expect_tbl) in [
            ("\n![x](u)", 1..8, 1..1),
            ("\n| a |\n| - |\n", 1..1, 1..12),
            ("# a\n![x](u)", 4..11, 4..4),
            ("# a\n| a |\n| - |\n", 4..4, 4..15),
        ] {
            let pos = src.find('\n').unwrap() + 1;
            let warm = Preview::new(src, &mut SyntaxCache::default());
            let _ = warm.window(0..pos);
            assert_eq!(warm.image_at(pos), expect_img, "{src:?}");
            assert_eq!(warm.table_at(pos), expect_tbl, "{src:?}");
        }

        // 10. Large fenced code blocks (> 16 KiB) clip syntax spans to the
        //     viewport so window output stays proportional to the visible
        //     range.
        let mut big_fence = String::from("```rust\n");
        for i in 0..1000 {
            big_fence.push_str(&format!("let value_{i} = {i};\n"));
        }
        big_fence.push_str("```\n");
        let bp = Preview::new(&big_fence, &mut SyntaxCache::default());
        let p1 = big_fence.len() / 3;
        let p2 = big_fence.len() / 2;
        let w1 = bp.window(p1..p1 + 60);
        let w2 = bp.window(p2..p2 + 60);
        let md2 = w2.formats(&big_fence[p2..p2 + 60], p2..p2 + 60, usize::MAX, None);
        assert!(md2.formats[p2].no_image);
        assert!(w1.span_count() < 200);
        assert!(w2.span_count() < 200);

        // 11. Indentation before nested indented code blocks and trailing
        //     whitespace after multiline inline code remain suppressed.
        let nested_code = "- list\n\n      code\n";
        let code_line_start = nested_code.find("      code").unwrap();
        let ncp = Preview::new(nested_code, &mut SyntaxCache::default());
        assert_eq!(
            ncp.block_context_at(code_line_start),
            super::BlockContext::Suppressed
        );

        let trailing_code = "> a `foo\n> b`  ";
        let tcp = Preview::new(trailing_code, &mut SyntaxCache::default());
        assert_eq!(
            tcp.block_context_at(trailing_code.len()),
            super::BlockContext::Suppressed
        );

        // 12. Oversized code fences skip syntect highlighting while matching
        //     full-parse formatting across boundary scrolls.
        let para = "Paragraph with **bold** and ![pic](a.png).\n\n";
        let prefix_doc = para.repeat(30);
        let fence_start = prefix_doc.len();
        let fence_body = format!("```rs\n{}```\n\n", "let x = 1;\n".repeat(30_000));
        let suffix_doc = para.repeat(10);
        let big_doc = format!("{prefix_doc}{fence_body}{suffix_doc}");
        let ovp = Preview::new(&big_doc, &mut SyntaxCache::default());
        let full = super::super::parse(&big_doc, &mut SyntaxCache::default());
        for step in 1..=10 {
            let s = fence_start - para.len() * step;
            let e = s + para.len() * 2 + 120;
            let actual = ovp.window(s..e).formats(&big_doc, s..e, usize::MAX, None);
            let expected = full.formats(&big_doc, s..e, usize::MAX, None);
            assert_eq!(actual.images, expected.images);
            for i in s..e {
                assert_eq!(actual.formats[i], expected.formats[i]);
            }
        }
    }
}
