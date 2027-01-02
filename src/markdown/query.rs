use std::collections::HashMap;
use std::ops::ControlFlow;
use std::ops::Range;

use crop::Rope;
use md_syntax::ContentFlags;
use md_syntax::DocumentTree;
use md_syntax::InlineNodeKind;
use md_syntax::SyntaxKind;
use md_syntax::SyntaxNode;
use md_syntax::TextRange;
use md_syntax::TextSource;
use unicode_segmentation::UnicodeSegmentation;

use super::DetailsBlock;
use super::Markdown;
use super::SyntaxCache;
use super::index::build_viewport_index;
use super::index::clean_top_level_table_range_node;
use super::index::frontmatter_details_block;
use super::index::push_overlapping_inline_children;
use super::is_details_open;
use super::selection;
use crate::theme::Theme;

/// Maximum byte size of a code block measured for centered prose width; larger
/// blocks render at full terminal width (column 0) so editing stays
/// O(viewport).
const MAX_MEASURED_CODE_BLOCK_BYTES: usize = 16 * 1024;

/// Computes viewport formatting, links, tasks, images, tables, code blocks,
/// details, hidden lines, and spellcheck exclusions directly from `tree` by
/// walking `tree.containers_overlapping(window)` and `tree.html_in_range`.
#[allow(clippy::too_many_arguments)]
pub fn viewport_markdown(
    tree: &DocumentTree,
    text: &str,
    window: Range<usize>,
    cursor: usize,
    selection_anchor: usize,
    active_match: Option<&Range<usize>>,
    text_sizing: bool,
    syntax: Option<&SyntaxCache>,
    theme: &Theme,
) -> Markdown {
    let idx = build_viewport_index(tree, window.clone(), syntax);
    idx.formats_for_selection_with_theme(
        text,
        window,
        cursor,
        selection_anchor,
        active_match,
        text_sizing,
        theme,
    )
}

/// Returns all collapsible `<details>` blocks (plus leading frontmatter, if
/// present) ordered outer-before-inner directly from `tree`.
pub fn details_blocks(tree: &DocumentTree) -> Vec<DetailsBlock> {
    let fm = tree.frontmatter().map(frontmatter_details_block);
    let html_details = tree.details_blocks();
    let mut out = Vec::with_capacity(html_details.len() + usize::from(fm.is_some()));
    if let Some(fm) = fm {
        out.push(fm);
    }
    out.extend(html_details.iter().cloned().map(DetailsBlock::from));
    out
}

pub fn details_at(
    tree: &DocumentTree,
    offset: usize,
    open: &HashMap<usize, bool>,
) -> Range<usize> {
    let mut span = offset..offset;
    let mut check = |block: &DetailsBlock| {
        if block.range.start > offset || block.range.end < offset {
            return;
        }
        if !is_details_open(open, block) {
            span.start = span.start.min(block.range.start);
            span.end = span.end.max(block.range.end);
        } else if let Some(header) = &block.header
            && header.start <= offset
            && offset <= header.end
        {
            span.start = span.start.min(header.start);
            span.end = span.end.max(header.end);
        }
    };
    if let Some(fm) = tree.frontmatter()
        && fm.range.start() <= offset
        && offset <= fm.range.end()
    {
        check(&frontmatter_details_block(fm));
    }
    if tree.may_have_details() {
        let len = tree.doc_len();
        let q_start = offset.saturating_sub(1).min(len);
        let q_end = offset.saturating_add(1).min(len);
        if q_start < q_end {
            for raw in tree.html_in_range(TextRange::new(q_start, q_end)).details {
                check(&DetailsBlock::from(raw));
            }
        }
    }
    span
}

pub fn extra_details_lines_starting_in(
    tree: &DocumentTree,
    text: &Rope,
    range: Range<usize>,
    open: &HashMap<usize, bool>,
) -> usize {
    extra_details_lines_in(tree, text, range, open, true)
}

pub fn extra_details_lines_ending_in(
    tree: &DocumentTree,
    text: &Rope,
    range: Range<usize>,
    open: &HashMap<usize, bool>,
) -> usize {
    extra_details_lines_in(tree, text, range, open, false)
}

pub fn extra_container_lines_in(
    tree: &DocumentTree,
    range: Range<usize>,
    open: &HashMap<usize, bool>,
) -> usize {
    let len = tree.doc_len();
    let start = range.start.min(len);
    let end = range.end.min(len);
    if start >= end {
        return 0;
    }
    let line_starts = tree.standalone_html_container_line_starts_in(TextRange::new(start, end));
    if line_starts.is_empty() {
        return 0;
    }
    if !tree.may_have_details() {
        return line_starts.len();
    }
    let details = tree.details_blocks();
    if details.is_empty() {
        return line_starts.len();
    }
    // Exclude standalone container tag lines already covered by collapsed
    // `<details>` blocks (or open `<details>` headers) so viewport window
    // expansion never counts the same hidden lines twice.
    let mut hidden_ranges: Vec<Range<usize>> = Vec::new();
    let mut covered_end = 0usize;
    for block in details.iter() {
        if block.range.start() >= end {
            break;
        }
        if block.range.start() < covered_end {
            continue;
        }
        let is_open = open
            .get(&block.open_tag.start())
            .copied()
            .unwrap_or(block.default_open);
        let span = if !is_open {
            covered_end = block.range.end();
            block.range.start()..block.range.end()
        } else if let Some(header) = block.header {
            covered_end = header.end();
            header.start()..header.end()
        } else {
            continue;
        };
        if span.end > start {
            hidden_ranges.push(span);
        }
    }
    if hidden_ranges.is_empty() {
        return line_starts.len();
    }
    let mut count = 0usize;
    let mut h_idx = 0usize;
    for &line_start in line_starts {
        while h_idx < hidden_ranges.len() && hidden_ranges[h_idx].end <= line_start {
            h_idx += 1;
        }
        if hidden_ranges
            .get(h_idx)
            .is_some_and(|r| r.start <= line_start && line_start < r.end)
        {
            continue;
        }
        count += 1;
    }
    count
}

fn extra_details_lines_in(
    tree: &DocumentTree,
    text: &Rope,
    range: Range<usize>,
    open: &HashMap<usize, bool>,
    by_start: bool,
) -> usize {
    if range.is_empty() {
        return 0;
    }
    let mut total = 0usize;
    let mut covered_end = 0usize;
    let mut visit = |full: Range<usize>,
                     open_tag_start: usize,
                     header: Option<Range<usize>>,
                     def_open: bool| {
        if full.start < covered_end {
            return;
        }
        let is_open = open.get(&open_tag_start).copied().unwrap_or(def_open);
        let span = if !is_open {
            covered_end = full.end;
            full
        } else if let Some(header) = header {
            header
        } else {
            return;
        };
        let matches = if by_start {
            range.contains(&span.start)
        } else {
            span.end > range.start && span.end <= range.end
        };
        if matches {
            total += extra_lines(text, &span);
        }
    };

    if let Some(fm) = tree.frontmatter() {
        visit(
            fm.range.start()..fm.range.end(),
            fm.open_fence.start(),
            Some(fm.open_fence.start()..fm.open_fence.end()),
            false,
        );
    }
    if tree.may_have_details() {
        for block in tree.details_blocks().iter() {
            if block.range.start() >= range.end {
                break;
            }
            visit(
                block.range.start()..block.range.end(),
                block.open_tag.start(),
                block.header.map(|r| r.start()..r.end()),
                block.default_open,
            );
        }
    }
    total
}

pub fn table_at(
    tree: &DocumentTree,
    offset: usize,
) -> Range<usize> {
    let len = tree.doc_len();
    if offset > len || !tree.root().content_flags().contains(ContentFlags::TABLE) {
        return offset..offset;
    }
    let source = tree.source().as_ref();
    let find_from = |probe: usize| -> Option<Range<usize>> {
        let node = tree.node_at_offset(probe);
        for anc in node.ancestors() {
            if anc.kind() == SyntaxKind::Table
                && let Some(table_range) = clean_top_level_table_range_node(source, &anc)
                && table_range.start <= offset
                && offset <= table_range.end
            {
                return Some(table_range);
            }
        }
        None
    };
    if let Some(range) = find_from(offset) {
        return range;
    }
    // Leading horizontal whitespace before a nested indented table header
    // (such as `  | A | B |` inside a list item) belongs to the normalized
    // table range; probe the first non-whitespace byte on the same line.
    let mut probe = offset;
    while probe < len && matches!(source.byte_at(probe), Some(b' ' | b'\t')) {
        probe += 1;
    }
    if probe > offset
        && probe <= len
        && let Some(range) = find_from(probe)
    {
        return range;
    }
    offset..offset
}

/// Returns the byte range to select when triple-clicking at `offset` inside a
/// Markdown table cell.
///
/// Returns the trimmed cell content range for non-empty cells, an empty range
/// at `offset` for empty or whitespace-only cells (so triple-clicking an empty
/// cell does not fall back to selecting the whole table), and `None` when
/// `offset` is not inside a table cell.
pub fn table_cell_selection_range_at(
    tree: &DocumentTree,
    offset: usize,
) -> Option<Range<usize>> {
    if offset > tree.doc_len() || !tree.root().content_flags().contains(ContentFlags::TABLE) {
        return None;
    }
    let cell = tree.node_at_offset(offset).table_cell_at_offset(offset)?;
    if cell.content.is_empty() {
        Some(offset..offset)
    } else {
        Some(cell.content.start()..cell.content.end())
    }
}

pub fn image_at(
    tree: &DocumentTree,
    offset: usize,
) -> Range<usize> {
    let len = tree.doc_len();
    if offset > len {
        return offset..offset;
    }
    // Fast path: non-image leaf blocks and interior plain paragraphs never
    // contain renderable images.
    let node = tree.node_at_offset(offset);
    match node.kind() {
        SyntaxKind::Frontmatter
        | SyntaxKind::CodeBlock
        | SyntaxKind::Heading
        | SyntaxKind::Table
        | SyntaxKind::TableRow
        | SyntaxKind::ThematicBreak
        | SyntaxKind::LinkDefinition => return offset..offset,
        SyntaxKind::Paragraph => {
            let r = node.range();
            if offset > r.start()
                && offset < r.end()
                && !node.content_flags().contains(ContentFlags::MAY_HAVE_HTML)
                && node.inlines().is_none_or(|inl| !inl.has_image_or_math())
            {
                return offset..offset;
            }
        }
        _ => {}
    }
    let query = offset.saturating_sub(1)..offset.saturating_add(1).min(len);
    let ranges = image_ranges_in(tree, query);
    find_range_at(&ranges, offset)
}

pub fn extra_image_lines_starting_in(
    tree: &DocumentTree,
    text: &Rope,
    range: Range<usize>,
) -> usize {
    if range.is_empty() {
        return 0;
    }
    let ranges = image_ranges_in(tree, range.clone());
    let first = ranges.partition_point(|r| r.start < range.start);
    ranges[first..]
        .iter()
        .take_while(|r| r.start < range.end)
        .map(|r| extra_lines(text, r))
        .sum()
}

pub fn extra_image_lines_ending_in(
    tree: &DocumentTree,
    text: &Rope,
    range: Range<usize>,
) -> usize {
    if range.is_empty() {
        return 0;
    }
    let ranges = image_ranges_in(tree, range.clone());
    let first = ranges.partition_point(|r| r.end <= range.start);
    ranges[first..]
        .iter()
        .take_while(|r| r.start < range.end)
        .filter(|r| r.end > range.start && r.end <= range.end)
        .map(|r| extra_lines(text, r))
        .sum()
}

/// Returns true when any renderable image or math preview overlaps `range`.
pub(super) fn has_image_range_in(
    tree: &DocumentTree,
    range: Range<usize>,
) -> bool {
    for_each_image_range_in(tree, range, |_| ControlFlow::Break(())).is_break()
}

/// Collects sorted renderable image and math byte ranges overlapping `range`
/// directly from `tree` without building a full viewport `Index` or caching
/// side tables.
pub(super) fn image_ranges_in(
    tree: &DocumentTree,
    range: Range<usize>,
) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let _ = for_each_image_range_in(tree, range, |r| {
        ranges.push(r);
        ControlFlow::Continue(())
    });
    ranges
}

fn for_each_image_range_in(
    tree: &DocumentTree,
    range: Range<usize>,
    mut f: impl FnMut(Range<usize>) -> ControlFlow<()>,
) -> ControlFlow<()> {
    let len = tree.doc_len();
    let start = range.start.min(len);
    let end = range.end.min(len);
    if start >= end {
        return ControlFlow::Continue(());
    }
    let clamped = start..end;
    let query = TextRange::new(start, end);
    let html_doc = tree.has_html_syntax().then(|| tree.html_document());
    let html_images = html_doc.as_deref().map_or(&[][..], |doc| {
        let lo = doc.images.partition_point(|img| img.range.end() <= start);
        let hi = doc.images[lo..].partition_point(|img| img.range.start() < end) + lo;
        &doc.images[lo..hi]
    });
    let mut html_img_cursor = 0usize;

    let flush_html = |limit: usize,
                      cursor: &mut usize,
                      f: &mut dyn FnMut(Range<usize>) -> ControlFlow<()>|
     -> ControlFlow<()> {
        while let Some(img) = html_images.get(*cursor) {
            if img.range.start() >= limit {
                break;
            }
            *cursor += 1;
            f(img.range.start()..img.range.end())?;
        }
        ControlFlow::Continue(())
    };

    let mut stack: Vec<SyntaxNode> = tree
        .containers_overlapping(query)
        .into_iter()
        .rev()
        .collect();
    while let Some(node) = stack.pop() {
        match node.kind() {
            SyntaxKind::BlockQuote
            | SyntaxKind::List
            | SyntaxKind::ListItem
            | SyntaxKind::FootnoteDefinition => {
                for child in node.children_overlapping(query).into_iter().rev() {
                    stack.push(child);
                }
            }
            SyntaxKind::Paragraph => {
                if let Some(inlines) = node.inlines()
                    && inlines.has_image_or_math()
                {
                    let total = inlines.len();
                    let mut lo = 0usize;
                    let mut hi = total;
                    while lo < hi {
                        let mid = lo + (hi - lo) / 2;
                        if inlines.get(mid).expect("in bounds").range().end() <= start {
                            lo = mid + 1;
                        } else {
                            hi = mid;
                        }
                    }
                    let mut inl_stack = Vec::new();
                    let mut end_idx = lo;
                    while end_idx < total
                        && inlines.get(end_idx).expect("in bounds").range().start() < end
                    {
                        end_idx += 1;
                    }
                    for i in (lo..end_idx).rev() {
                        let inl = inlines.get(i).expect("in bounds");
                        if inl.has_image_or_math() {
                            inl_stack.push(inl);
                        }
                    }
                    while let Some(inl) = inl_stack.pop() {
                        let r = inl.range();
                        match inl.kind() {
                            InlineNodeKind::Image { .. } => {
                                if !tree.is_html_image_suppressed(r.start()) {
                                    flush_html(r.start(), &mut html_img_cursor, &mut f)?;
                                    f(r.start()..r.end())?;
                                }
                                // Nested images inside image alt text are not
                                // rendered independently, matching
                                // `visit_inlines`.
                            }
                            InlineNodeKind::InlineMath { latex } => {
                                if !tree.is_html_image_suppressed(r.start())
                                    && !latex.trim().is_empty()
                                    && r.len() > 2
                                {
                                    flush_html(r.start(), &mut html_img_cursor, &mut f)?;
                                    f(r.start()..r.end())?;
                                }
                            }
                            InlineNodeKind::DisplayMath { latex } => {
                                if !tree.is_html_image_suppressed(r.start())
                                    && !latex.trim().is_empty()
                                    && r.len() > 4
                                {
                                    flush_html(r.start(), &mut html_img_cursor, &mut f)?;
                                    f(r.start()..r.end())?;
                                }
                            }
                            InlineNodeKind::Emphasis { .. }
                            | InlineNodeKind::Strong { .. }
                            | InlineNodeKind::Strikethrough { .. }
                            | InlineNodeKind::Insert
                            | InlineNodeKind::Highlight
                            | InlineNodeKind::Superscript
                            | InlineNodeKind::Subscript
                            | InlineNodeKind::Link { .. } => {
                                push_overlapping_inline_children(&inl, &clamped, |child| {
                                    if child.has_image_or_math() {
                                        inl_stack.push(child);
                                    }
                                });
                            }
                            _ => {}
                        }
                    }
                }
            }
            // Headings, tables, code blocks, frontmatter, thematic breaks, and
            // link definitions never render Markdown images or math previews.
            _ => {}
        }
    }

    flush_html(usize::MAX, &mut html_img_cursor, &mut f)
}

/// Measures the maximum unwrapped line width (in terminal columns) of a code
/// block for centered prose layout, bounded by `MAX_MEASURED_CODE_BLOCK_BYTES`
/// and stopping early once any line reaches `cap_width`.
pub fn code_block_width(
    source: &dyn TextSource,
    range: Range<usize>,
    explicit_width: bool,
    cap_width: u16,
) -> u16 {
    let len = source.byte_len();
    let start = range.start.min(len);
    let end = range.end.min(len);
    if start >= end {
        return 0;
    }
    if end - start > MAX_MEASURED_CODE_BLOCK_BYTES {
        return cap_width;
    }
    let slice = source.slice_range(TextRange::new(start, end));
    let mut max_width = 0u16;
    for raw_line in slice.split('\n') {
        let trimmed = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let w = if trimmed.bytes().all(|b| (0x20..=0x7E).contains(&b)) {
            u16::try_from(trimmed.len()).unwrap_or(u16::MAX)
        } else {
            let mut width = 0u16;
            for raw in trimmed.graphemes(true) {
                let symbol = crate::layout::printable(raw);
                let cells =
                    u16::from(crate::layout::measure_glyph(symbol, explicit_width).base_width);
                width = width.saturating_add(cells);
            }
            width
        };
        if w >= cap_width {
            return cap_width;
        }
        max_width = max_width.max(w);
    }
    max_width
}

/// Resolves the double-click word range at `offset` on lines containing
/// decoded HTML entities or backslash escapes (`clich&eacute;`, `isn&apos;t`,
/// `isn\'t`, `a &mdash; b`, `a\*b`).
#[allow(clippy::too_many_arguments)]
pub fn rendered_word_range(
    tree: &DocumentTree,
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
    let idx = build_viewport_index(tree, line_start..line_end, None);
    let md = idx.formats_for_selection(
        line,
        line_start..line_end,
        reveal_cursor,
        reveal_anchor,
        active_match,
        text_sizing,
    );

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
            while scan < line_end && md.formats[scan].visibility == super::Visibility::HiddenOpening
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

/// Resolves selection endpoints that land on collapsed Markdown delimiter
/// boundaries so selecting displayed text stays balanced with hidden opening
/// and closing syntax in both directions.
#[allow(clippy::too_many_arguments)]
pub fn resolve_hidden_selection(
    tree: &DocumentTree,
    text: &str,
    raw_anchor: usize,
    raw_cursor: usize,
    reveal_cursor: usize,
    reveal_anchor: usize,
    active_match: Option<&Range<usize>>,
    text_sizing: bool,
) -> (usize, usize) {
    if raw_anchor == raw_cursor
        || raw_anchor > text.len()
        || raw_cursor > text.len()
        || !text.is_char_boundary(raw_anchor)
        || !text.is_char_boundary(raw_cursor)
    {
        return (raw_anchor, raw_cursor);
    }
    let lo = raw_anchor.min(raw_cursor);
    let hi = raw_anchor.max(raw_cursor);
    let lo_line = line_bounds_at(text, lo);
    let hi_line = line_bounds_at(text, hi);
    let mut spans = Vec::new();
    collect_hidden_spans_for_line(
        tree,
        text,
        lo_line.clone(),
        reveal_cursor,
        reveal_anchor,
        active_match,
        text_sizing,
        &mut spans,
    );
    if hi_line != lo_line {
        collect_hidden_spans_for_line(
            tree,
            text,
            hi_line,
            reveal_cursor,
            reveal_anchor,
            active_match,
            text_sizing,
            &mut spans,
        );
    }
    if spans.is_empty() {
        return (raw_anchor, raw_cursor);
    }
    selection::normalize_hidden_spans(text, &mut spans);
    selection::resolve_hidden_selection(&spans, raw_anchor, raw_cursor)
}

#[allow(clippy::too_many_arguments)]
fn collect_hidden_spans_for_line(
    tree: &DocumentTree,
    text: &str,
    line: Range<usize>,
    reveal_cursor: usize,
    reveal_anchor: usize,
    active_match: Option<&Range<usize>>,
    text_sizing: bool,
    out: &mut Vec<selection::HiddenSyntaxSpan>,
) {
    if line.is_empty() {
        return;
    }
    let len = tree.doc_len();
    let start = line.start.min(len);
    let end = line.end.min(len);
    if start >= end {
        return;
    }
    let clamped = start..end;
    // Query only this line; intermixed overlapping HTML `<sup>`/`<sub>` and
    // Markdown `^`/`~` script chains across lines are intentionally unsupported
    // under the reasonable-document assumption (see ARCHITECTURE.md).
    let idx = build_viewport_index(tree, clamped.clone(), None);
    idx.collect_hidden_spans(
        text,
        clamped,
        reveal_cursor,
        reveal_anchor,
        active_match,
        text_sizing,
        out,
    );
}

fn line_bounds_at(
    text: &str,
    offset: usize,
) -> Range<usize> {
    let pos = offset.min(text.len());
    let start = text[..pos].rfind(['\n', '\r']).map_or(0, |i| i + 1);
    let end = text[pos..]
        .find(['\n', '\r'])
        .map_or(text.len(), |i| pos + i);
    start..end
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

fn extra_lines(
    text: &Rope,
    range: &Range<usize>,
) -> usize {
    let len = text.byte_len();
    let start = rope_floor_char_boundary(text, range.start.min(len));
    let end = rope_floor_char_boundary(text, range.end.min(len));
    text.line_of_byte(end)
        .saturating_sub(text.line_of_byte(start))
}

#[cfg(test)]
mod tests {
    use crop::Rope;
    use md_syntax::DocumentTree;
    use md_syntax::TextEdit;

    use super::*;
    use crate::document::Document;
    use crate::markdown::OwnedRopeSource;
    use crate::markdown::md_syntax_options;
    use crate::markdown::parse;
    use crate::selection::Selection;
    use crate::theme::DEFAULT_THEME;

    fn tree_from_rope(rope: &Rope) -> DocumentTree {
        DocumentTree::new(OwnedRopeSource(rope.clone()), md_syntax_options())
    }

    fn compare(
        tree: &DocumentTree,
        rope: &Rope,
        cursor: usize,
    ) {
        let source = rope.to_string();
        let expected = parse(&source, &mut SyntaxCache::default());
        let a = viewport_markdown(
            tree,
            &source,
            0..source.len(),
            cursor,
            cursor,
            None,
            false,
            Some(&SyntaxCache::default()),
            &DEFAULT_THEME,
        );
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
            let mut rope = Rope::from(text);
            let tree = tree_from_rope(&rope);
            rope.replace(start..start + 4, value);
            let (tree, _) = tree.apply_edit(
                TextEdit::new(start..start + 4, value.len()),
                OwnedRopeSource(rope.clone()),
            );
            compare(&tree, &rope, start);
        }
    }

    #[test]
    fn large_paste_updates_incrementally_and_keeps_typing_local() {
        let text = "head\n\nbody\n\ntail";
        let paste = "another paragraph\n\n".repeat(2000);
        let mut rope = Rope::from(text);
        let tree = tree_from_rope(&rope);
        rope.insert(6, &paste);
        let (tree, _) = tree.apply_edit(
            TextEdit::new(6..6, paste.len()),
            OwnedRopeSource(rope.clone()),
        );
        let cursor = 6 + paste.len();
        rope.insert(cursor, "x");
        let (tree, _) = tree.apply_edit(
            TextEdit::new(cursor..cursor, 1),
            OwnedRopeSource(rope.clone()),
        );
        compare(&tree, &rope, cursor + 1);
    }

    #[test]
    fn partial_windows_after_deletion_match_fresh_formatting() {
        let text =
            "**first**\n\n# Heading\n\nbefore\n\nedit **here**\n\nafter\n\n[link](url)\n\nlast";
        let mut rope = Rope::from(text);
        let mut tree = tree_from_rope(&rope);
        let start = text.find("edit").unwrap();
        for i in (start..start + 4).rev() {
            rope.delete(i..i + 1);
            tree = tree
                .apply_edit(TextEdit::new(i..i + 1, 0), OwnedRopeSource(rope.clone()))
                .0;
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
                let actual = viewport_markdown(
                    &tree,
                    &source[range.clone()],
                    range.clone(),
                    i,
                    i,
                    None,
                    false,
                    Some(&SyntaxCache::default()),
                    &DEFAULT_THEME,
                );
                let expected = full.formats(&source[range.clone()], range, i, None);
                assert_eq!(actual.formats.bytes, expected.formats.bytes);
                assert_eq!(actual.links.len(), expected.links.len());
            }
        }
        let guard = rope.to_string().find("after").unwrap();
        rope.delete(guard - 1..guard);
        tree = tree
            .apply_edit(
                TextEdit::new(guard - 1..guard, 0),
                OwnedRopeSource(rope.clone()),
            )
            .0;
        compare(&tree, &rope, guard - 1);
    }

    #[test]
    fn local_edits_rebase_links_tables_lists_and_colors() {
        let text = "first\n\n# Heading\n\nbefore\n\nedit **here**\n\nafter\n\n[link](url)\n\n1. \
                    item\n1. item\n\n```rust\nfn f() {}\n```\n\n|a|b|\n|-|-|\n|c|d|";
        let mut rope = Rope::from(text);
        let mut tree = tree_from_rope(&rope);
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
            let range = start..start + len;
            rope.replace(range.clone(), value);
            tree = tree
                .apply_edit(
                    TextEdit::new(range, value.len()),
                    OwnedRopeSource(rope.clone()),
                )
                .0;
            len = value.len();
            compare(&tree, &rope, start + len);
        }
    }

    #[test]
    fn structural_edits_stay_consistent_with_full_parse() {
        let text = "a\n\nb\n\nedit\n\nuntouched\n\n**distant**";
        let before = Rope::from(text);
        let start = text.find("edit").unwrap();
        for value in ["```", "<!--", "[id]: url"] {
            let mut rope = before.clone();
            let tree = tree_from_rope(&rope);
            let range = start..start + 4;
            rope.replace(range.clone(), value);
            let (tree, _) = tree.apply_edit(
                TextEdit::new(range, value.len()),
                OwnedRopeSource(rope.clone()),
            );
            compare(&tree, &rope, start + value.len());
        }
    }

    #[test]
    fn repeated_typing_reparses_only_neighboring_blocks() {
        let text = "a **paragraph**\n\n".repeat(20000);
        let mut rope = Rope::from(text.as_str());
        let mut tree = tree_from_rope(&rope);
        let cursor = text.len() / 2;
        for i in 0..30 {
            let offset = cursor + i;
            rope.insert(offset, "x");
            let (next, summary) = tree.apply_edit(
                TextEdit::new(offset..offset, 1),
                OwnedRopeSource(rope.clone()),
            );
            tree = next;
            assert!(
                summary.replaced_range.len() < 100 && summary.reparsed_range.len() <= 4096,
                "replaced {} / reparsed {} bytes",
                summary.replaced_range.len(),
                summary.reparsed_range.len()
            );
        }
    }

    #[test]
    fn edits_at_block_boundaries_match_a_fresh_parse() {
        for newline in ["\n", "\r\n"] {
            let original = "a\n\n# Heading\n\n*one*\n\n2. item\n3. \
                            **item**\n\nnext\n\n[here](url)\n\nlast"
                .replace('\n', newline);
            let before = Rope::from(original.as_str());
            let base_tree = tree_from_rope(&before);
            for i in 0..=original.len() {
                if original[..i].ends_with('\r') {
                    continue;
                }
                for insert in ["x", "\n", "**", "```\n", "\n> ", "\n\n1. ", "界"] {
                    let mut rope = before.clone();
                    rope.insert(i, insert);
                    let (tree, _) = base_tree.apply_edit(
                        TextEdit::new(i..i, insert.len()),
                        OwnedRopeSource(rope.clone()),
                    );
                    compare(&tree, &rope, i + insert.len());
                }
            }
        }
    }

    #[test]
    fn frontmatter_boundary_edits_reparse_or_stay_consistent() {
        for (text, edit_range, insert) in [
            (
                "---\ntitle: hi\n---\n\npara1\n\npara2\n\n---\n\nafter\n",
                15..15,
                "x",
            ),
            ("--\ntitle: hi\n\npara1\n\n---\n", 2..2, "-"),
            ("---\n\ntitle: hi\n\npara1\n\n---\n", 4..5, ""),
            ("---\ntitle: hi\n---\n\npara1\n\npara2\n", 13..13, "!"),
        ] {
            let mut rope = Rope::from(text);
            let tree = tree_from_rope(&rope);
            rope.replace(edit_range.clone(), insert);
            let (tree, _) = tree.apply_edit(
                TextEdit::new(edit_range.clone(), insert.len()),
                OwnedRopeSource(rope.clone()),
            );
            compare(&tree, &rope, edit_range.start + insert.len());
        }
    }

    #[test]
    fn incremental_multiline_image_window_expansion_avoids_double_counting() {
        let mut doc = String::from("Intro\n\n");
        let mid = doc.len();
        doc.push_str("mid\n\n");
        let img_start = doc.len();
        doc.push_str("![line1\nline2\nline3](pic.png)\n\nOutro\n");

        let mut rope = Rope::from(doc.as_str());
        let tree = tree_from_rope(&rope);
        let replacement = "modified";
        rope.replace(mid..mid + 3, replacement);
        let (tree, _) = tree.apply_edit(
            TextEdit::new(mid..mid + 3, replacement.len()),
            OwnedRopeSource(rope.clone()),
        );

        let delta = replacement.len() as isize - 3;
        let new_img_start = (img_start as isize + delta) as usize;
        let src = rope.to_string();
        let fresh = parse(&src, &mut SyntaxCache::default());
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
                extra_image_lines_starting_in(&tree, &rope, range.clone()),
                expected_start
            );
            assert_eq!(
                extra_image_lines_ending_in(&tree, &rope, range),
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
        let rope = Rope::from(doc.as_str());
        let tree = tree_from_rope(&rope);
        let start = rope.byte_of_line(190);
        let end = rope.byte_len();
        let sub = build_viewport_index(&tree, start..end, Some(&cache));
        let md = sub.formats(&doc[start..end], start..end, usize::MAX, None);
        assert!(md.formats[start].no_image);
        let full = parse(&doc, &mut cache);
        assert!(
            sub.span_count() * 5 < full.span_count(),
            "tail window built {} spans out of {}",
            sub.span_count(),
            full.span_count()
        );
        assert!(md.formats[start].foreground.explicit().is_some());
    }

    #[test]
    fn completing_unclosed_leading_yaml_frontmatter_and_editing_closing_fence() {
        let unclosed = "---\na: 1\n\nb: 2\n\n";
        let mut doc = Document::new(unclosed.into());
        assert!(details_blocks(doc.tree()).is_empty());
        let end = doc.text.byte_len();
        doc.replace(Selection::at(end), end..end, "---\n", None);
        let blocks = details_blocks(doc.tree());
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].summary, "Frontmatter");

        let fm_with_rule = "---\ntitle: hi\n---\n\npara1\n\npara2\n\n---\n\nafter\n";
        let mut doc2 = Document::new(fm_with_rule.into());
        let before_blocks = details_blocks(doc2.tree());
        assert_eq!(before_blocks.len(), 1);
        assert_eq!(before_blocks[0].range, 0..17);

        doc2.replace(Selection::at(15), 15..15, "x", None);
        let after_blocks = details_blocks(doc2.tree());
        let fresh = parse(doc2.source(), &mut Default::default());
        assert_eq!(after_blocks.len(), 1);
        assert_eq!(after_blocks[0].range, fresh.details[0].range);
        assert!(after_blocks[0].range.end > 30);
    }

    #[test]
    fn utf8_boundaries_nested_tables_cross_block_html_and_oversized_fences() {
        // 1. UTF-8 multibyte chars right before line endings and chunk
        //    boundaries.
        let cjk_code = "    界\n";
        let cjk_tree = DocumentTree::from_str(cjk_code, md_syntax_options());
        let _ = build_viewport_index(&cjk_tree, 0..cjk_code.len(), None);

        let mut utf8_details = String::from("界");
        utf8_details.push_str(&"a".repeat(253));
        utf8_details.push_str("\n\n<details>\n<summary>Hi</summary>\nbody\n</details>\n");
        let ud_tree = DocumentTree::from_str(&utf8_details, md_syntax_options());
        assert_eq!(details_blocks(&ud_tree).len(), 1);

        // 2. Nested tables inside list items are returned by `table_at` both on
        //    the header pipe and in its leading indentation prefix.
        let mut nested_table = String::from("- item\n\n  | A | B |\n  | - | - |\n");
        for i in 0..40 {
            nested_table.push_str(&format!("  | {i} | v |\n"));
        }
        let t_tree = DocumentTree::from_str(&nested_table, md_syntax_options());
        let header_pos = nested_table.find("| A |").unwrap();
        let indent_pos = header_pos - 2;
        let tr = table_at(&t_tree, header_pos);
        assert!(tr.start <= header_pos && tr.end > nested_table.len() - 10);
        assert_eq!(table_at(&t_tree, indent_pos), tr);

        // 3. Open HTML across top-level list items suppresses images in
        //    single-item windows.
        let list_html = "- x <script>\n- ![img](foo.png)\n- end </script>\n";
        let l_tree = DocumentTree::from_str(list_html, md_syntax_options());
        let img_start = list_html.find("- ![img]").unwrap();
        let img_end = list_html.find("\n- end").unwrap();
        let sub_md = viewport_markdown(
            &l_tree,
            &list_html[img_start..img_end],
            img_start..img_end,
            usize::MAX,
            usize::MAX,
            None,
            false,
            None,
            &DEFAULT_THEME,
        );
        assert!(sub_md.images.is_empty());

        // 4. Inline formatting delimiters, links, and images break
        //    comment-close runs so `*foo--*>`, `foo--[>](url)`, and
        //    `foo--![>](x.png)` do not close an enclosing `<!--` HTML comment.
        for delim_comment in [
            "<div>\n<!--\n\n*foo--*> ![hidden](x.png)\n\n-->\n",
            "<div>\n<!--\n\nfoo--[>](url) ![hidden](x.png)\n\n-->\n",
            "<div>\n<!--\n\nfoo--![>](a.png) ![hidden](x.png)\n\n-->\n",
            "<div>\n<!--\n\n| -- | > |\n| - | - |\n\n![hidden](x.png)\n\n-->\n",
            "<div>\n<!--\n\n![*foo--*>](a.png) ![hidden](x.png)\n\n-->\n",
        ] {
            let d_tree = DocumentTree::from_str(delim_comment, md_syntax_options());
            let dmd = viewport_markdown(
                &d_tree,
                delim_comment,
                0..delim_comment.len(),
                usize::MAX,
                usize::MAX,
                None,
                false,
                None,
                &DEFAULT_THEME,
            );
            assert!(
                dmd.images.is_empty(),
                "expected hidden image in {delim_comment:?}"
            );
        }

        // 5. Cross-viewport standalone `<a href="...">\n<img>\n</a>` wrapper
        //    attaches the link to the image without leaving empty anchor lines.
        let wrapper_doc = format!(
            "<a href=\"https://example.com\">\n{}<img src=\"pic.png\">\n</a>\n",
            "\n".repeat(10)
        );
        let w_tree = DocumentTree::from_str(&wrapper_doc, md_syntax_options());
        let img_pos = wrapper_doc.find("<img").unwrap();
        let img_end = wrapper_doc[img_pos..].find('\n').unwrap() + img_pos;
        let w_md = viewport_markdown(
            &w_tree,
            &wrapper_doc[img_pos..img_end],
            img_pos..img_end,
            usize::MAX,
            usize::MAX,
            None,
            false,
            None,
            &DEFAULT_THEME,
        );
        assert_eq!(w_md.images.len(), 1);
        assert_eq!(w_md.links.len(), 1);

        // 6. Oversized code fences skip syntect highlighting while matching
        //    full-parse formatting across boundary scrolls.
        let para = "Paragraph with **bold** and ![pic](a.png).\n\n";
        let prefix_doc = para.repeat(30);
        let fence_start = prefix_doc.len();
        let fence_body = format!("```rs\n{}```\n\n", "let x = 1;\n".repeat(30_000));
        let suffix_doc = para.repeat(10);
        let big_doc = format!("{prefix_doc}{fence_body}{suffix_doc}");
        let big_tree = DocumentTree::from_str(&big_doc, md_syntax_options());
        let cache = SyntaxCache::default();
        let full = parse(&big_doc, &mut SyntaxCache::default());
        for step in 1..=5 {
            let s = fence_start - para.len() * step;
            let e = (fence_start + 80).min(big_doc.len());
            let actual = viewport_markdown(
                &big_tree,
                &big_doc[s..e],
                s..e,
                usize::MAX,
                usize::MAX,
                None,
                false,
                Some(&cache),
                &DEFAULT_THEME,
            );
            let expected = full.formats(&big_doc[s..e], s..e, usize::MAX, None);
            assert_eq!(actual.formats.bytes, expected.formats.bytes);
        }

        // 7. Multiline HTML `<sup>` containing an image on a later line keeps
        //    its delimiters literal even when the viewport covers only line 0.
        let sup_img = "x<sup>first\n![dot](a.png)\nlast</sup>";
        let sup_tree = DocumentTree::from_str(sup_img, md_syntax_options());
        let line0_end = sup_img.find('\n').unwrap();
        let sup_win = viewport_markdown(
            &sup_tree,
            &sup_img[..line0_end],
            0..line0_end,
            usize::MAX,
            usize::MAX,
            None,
            true,
            None,
            &DEFAULT_THEME,
        );
        let sup_full = parse(sup_img, &mut SyntaxCache::default()).formats_with_text_sizing(
            &sup_img[..line0_end],
            0..line0_end,
            usize::MAX,
            None,
            true,
        );
        assert_eq!(sup_win.formats.bytes, sup_full.formats.bytes);
        assert!(!sup_win.formats[1].is_hidden());
        assert_eq!(sup_win.formats[sup_img.find("first").unwrap()].script, None);
        // Drag-selecting across a multiline script with an image keeps both
        // literal `<sup>` / `</sup>` tags unselected even on single-line
        // selection queries and tall (>56 line) scripts.
        let sel_start = sup_img.find("first").unwrap();
        let sel_end = sup_img.find("last").unwrap() + "last".len();
        assert_eq!(
            resolve_hidden_selection(
                &sup_tree,
                sup_img,
                sel_start,
                sel_end,
                usize::MAX,
                usize::MAX,
                None,
                true,
            ),
            (sel_start, sel_end)
        );
        let tall_sup = format!(
            "x<sup>first\n{}![dot](a.png)\nlast</sup>",
            "line\n".repeat(58)
        );
        let tall_tree = DocumentTree::from_str(&tall_sup, md_syntax_options());
        let tall_start = tall_sup.find("first").unwrap();
        let tall_end = tall_sup.find("last").unwrap() + "last".len();
        assert_eq!(
            resolve_hidden_selection(
                &tall_tree,
                &tall_sup,
                tall_start,
                tall_end,
                usize::MAX,
                usize::MAX,
                None,
                true,
            ),
            (tall_start, tall_end)
        );

        // 8. A giant multiline emphasis wrapping thousands of child inlines
        //    only emits spans for the visible viewport.
        let mut big_em = String::from("*");
        for i in 0..2_000 {
            big_em.push_str(&format!("**w{i}**\n"));
        }
        big_em.push_str("tail*");
        let em_tree = DocumentTree::from_str(&big_em, md_syntax_options());
        let mid_start = big_em.find("**w1000**").unwrap();
        let mid_end = mid_start + "**w1000**".len();
        let em_sub = build_viewport_index(&em_tree, mid_start..mid_end, None);
        assert!(
            em_sub.span_count() <= 8,
            "nested emphasis viewport built {} spans",
            em_sub.span_count()
        );
        let em_win = em_sub.formats(
            &big_em[mid_start..mid_end],
            mid_start..mid_end,
            usize::MAX,
            None,
        );
        let em_full = parse(&big_em, &mut SyntaxCache::default()).formats(
            &big_em[mid_start..mid_end],
            mid_start..mid_end,
            usize::MAX,
            None,
        );
        assert_eq!(em_win.formats.bytes, em_full.formats.bytes);

        // 9. `table_at` on a 2,000-row table stays O(1) without slicing or
        //    scanning the table body, and still rejects bare-CR tables.
        struct CountingSource {
            text: String,
            sliced: std::sync::atomic::AtomicUsize,
        }
        impl TextSource for CountingSource {
            fn byte_len(&self) -> usize {
                self.text.len()
            }

            fn byte_at(
                &self,
                offset: usize,
            ) -> Option<u8> {
                self.text.as_bytes().get(offset).copied()
            }

            fn slice_range(
                &self,
                range: TextRange,
            ) -> std::borrow::Cow<'_, str> {
                self.sliced
                    .fetch_add(range.len(), std::sync::atomic::Ordering::Relaxed);
                std::borrow::Cow::Borrowed(range.slice(&self.text))
            }
        }
        let mut big_table = String::from("| C1 | C2 |\n| --- | --- |\n");
        for i in 0..2_000 {
            big_table.push_str(&format!("| r{i} | v{i} |\n"));
        }
        let table_src = std::sync::Arc::new(CountingSource {
            text: big_table.clone(),
            sliced: std::sync::atomic::AtomicUsize::new(0),
        });
        let table_tree =
            DocumentTree::from_arc(std::sync::Arc::clone(&table_src) as _, md_syntax_options());
        table_src
            .sliced
            .store(0, std::sync::atomic::Ordering::Relaxed);
        let mid_row = big_table.find("| r1000 |").unwrap();
        let tr = table_at(&table_tree, mid_row);
        assert_eq!(tr, 0..big_table.len() - 1);
        assert_eq!(
            table_src.sliced.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "table_at should not slice the table body"
        );

        let bare_cr_table = "| A | B |\r| - | - |\n| 1 | 2 |\n";
        let bare_cr_tree = DocumentTree::from_str(bare_cr_table, md_syntax_options());
        assert_eq!(table_at(&bare_cr_tree, 2), 2..2);

        // Warm viewport builds inside a multiline `<sup>` with a huge offscreen
        // first line must not re-read offscreen text (all multiline/image facts
        // come directly from `md-syntax`).
        let mut big_sup = String::from("<sup>");
        big_sup.push_str(&"a".repeat(20_000));
        big_sup.push_str("\nvisible tail</sup>\n");
        let sup_src = std::sync::Arc::new(CountingSource {
            text: big_sup.clone(),
            sliced: std::sync::atomic::AtomicUsize::new(0),
        });
        let sup_tree =
            DocumentTree::from_arc(std::sync::Arc::clone(&sup_src) as _, md_syntax_options());
        let vis_start = big_sup.find("visible").unwrap();
        let _ = build_viewport_index(&sup_tree, vis_start..big_sup.len(), None);
        sup_src
            .sliced
            .store(0, std::sync::atomic::Ordering::Relaxed);
        let idx = build_viewport_index(&sup_tree, vis_start..big_sup.len(), None);
        let md = idx.formats_with_text_sizing(
            &big_sup[vis_start..],
            vis_start..big_sup.len(),
            usize::MAX,
            None,
            true,
        );
        assert_eq!(
            md.formats.bytes[0].script,
            Some(crate::markdown::Script::Superscript)
        );
        assert!(
            sup_src.sliced.load(std::sync::atomic::Ordering::Relaxed) <= 64,
            "warm multiline script viewport should not scan offscreen first line"
        );
    }

    #[test]
    fn partial_viewport_preserves_offscreen_html_suppression_and_link_wraps() {
        let mut docs = vec![
            "foo <script> ![before </script>\nafter](url) tail".to_string(),
            "foo <script> $$before </script>\nafter$$ tail".to_string(),
            "foo <script> $before </script>\nafter$ tail".to_string(),
            "foo <a href=\"https://example.com\">![before </a>\nafter](url) tail".to_string(),
            "foo <!-- ![before -->\nafter](url) tail".to_string(),
            "foo <a href=\"https://example.com\">https://example.com/a\n</a> tail".to_string(),
        ];
        for (o, c) in [
            ("**", "**"),
            ("~~", "~~"),
            ("[", "](url)"),
            ("![", "](url)"),
            ("<sup>", "</sup>"),
            ("<b>", "</b>"),
            ("<a href=\"x\">", "</a>"),
            ("<code>", "</code>"),
            ("<script>", "</script>"),
            ("<!--", "-->"),
        ] {
            for x in [
                "abc",
                "<b>",
                "<sup>",
                "![abc](url)",
                "*x*",
                "<img src=\"x\">",
                "$$a$$",
            ] {
                for y in [
                    "abc",
                    "</b>",
                    "</sup>",
                    "![abc](url)",
                    "*x*",
                    "<img src=\"x\">",
                ] {
                    docs.push(format!("foo {o}{x}\nbar *baz* &amp;\n{y}{c} tail"));
                }
            }
        }
        for doc in &docs {
            let tree = crate::markdown::test_tree(doc);
            let full = build_viewport_index(&tree, 0..doc.len(), None);
            let first_nl = doc.find('\n').unwrap();
            let last_nl = doc.rfind('\n').unwrap();
            let mut ranges = vec![0..first_nl, first_nl + 1..doc.len()];
            if last_nl > first_nl {
                ranges.push(first_nl + 1..last_nl);
                ranges.push(last_nl + 1..doc.len());
            }
            for range in ranges {
                let partial = build_viewport_index(&tree, range.clone(), None);
                let full_md = full.formats_with_text_sizing(
                    &doc[range.clone()],
                    range.clone(),
                    usize::MAX,
                    None,
                    true,
                );
                let partial_md = partial.formats_with_text_sizing(
                    &doc[range.clone()],
                    range.clone(),
                    usize::MAX,
                    None,
                    true,
                );
                assert_eq!(
                    partial_md.images, full_md.images,
                    "images mismatch for {doc:?} range {range:?}"
                );
                assert_eq!(
                    partial_md.formats.bytes, full_md.formats.bytes,
                    "formats mismatch for {doc:?} range {range:?}"
                );
                assert_eq!(
                    partial_md
                        .no_spell
                        .iter()
                        .flat_map(|r| r.clone())
                        .collect::<Vec<_>>(),
                    full_md
                        .no_spell
                        .iter()
                        .flat_map(|r| r.clone())
                        .filter(|i| range.contains(i))
                        .collect::<Vec<_>>(),
                    "no_spell mismatch for {doc:?} range {range:?}"
                );
                assert_eq!(
                    image_ranges_in(&tree, range.clone()),
                    full_md
                        .images
                        .iter()
                        .map(|img| img.range.clone())
                        .collect::<Vec<_>>(),
                    "image_ranges_in mismatch for {doc:?} range {range:?}"
                );
            }
        }
    }

    #[test]
    fn table_cell_selection_range_covers_cells_containers_and_non_tables() {
        fn slice_at(
            text: &str,
            offset: usize,
        ) -> Option<&str> {
            let tree = crate::markdown::test_tree(text);
            table_cell_selection_range_at(&tree, offset).map(|r| &text[r])
        }

        // Standard table with empty cell, NBSP-only cell, and extra cell.
        let doc = "| H1 | H2 |\n| --- | --- |\n| one two |   |\n| \u{00A0} | x | extra |";
        assert_eq!(slice_at(doc, 0), None);
        assert_eq!(slice_at(doc, doc.find("H1").unwrap()), Some("H1"));
        assert_eq!(slice_at(doc, doc.find("one").unwrap()), Some("one two"));
        let empty = doc.find("|   |").unwrap() + 1;
        assert_eq!(
            table_cell_selection_range_at(&crate::markdown::test_tree(doc), empty),
            Some(empty..empty)
        );
        assert_eq!(
            slice_at(doc, doc.find('\u{00A0}').unwrap()),
            Some("\u{00A0}")
        );
        assert_eq!(slice_at(doc, doc.find("extra").unwrap()), Some("extra"));

        // Table inside a list item, blockquote, and footnote definition.
        let in_list = "- | A | B |\n  | --- | --- |\n  | cell 1 | cell 2 |\n- next";
        assert_eq!(slice_at(in_list, 0), None);
        assert_eq!(
            slice_at(in_list, in_list.find("cell 1").unwrap()),
            Some("cell 1")
        );
        assert_eq!(
            slice_at(in_list, in_list.find("cell 2").unwrap()),
            Some("cell 2")
        );

        let in_quote = "> | A | B |\n> | --- | --- |\n> | quoted cell | other |";
        assert_eq!(slice_at(in_quote, 0), None);
        assert_eq!(
            slice_at(in_quote, in_quote.find("quoted").unwrap()),
            Some("quoted cell")
        );

        let in_fn = "[^1]:\n    | A | B |\n    | --- | --- |\n    | fn cell | other |";
        assert_eq!(
            slice_at(in_fn, in_fn.find("fn cell").unwrap()),
            Some("fn cell")
        );

        // Pipe tables inside fenced code blocks or frontmatter are not tables.
        let fenced = "```md\n| A | B |\n| --- | --- |\n| 1 | 2 |\n```";
        assert_eq!(slice_at(fenced, fenced.find('1').unwrap()), None);

        let frontmatter = "---\ntitle: | a | b |\n---\n| real | cell |\n| --- | --- |";
        assert_eq!(slice_at(frontmatter, frontmatter.find('a').unwrap()), None);
        assert_eq!(
            slice_at(frontmatter, frontmatter.find("real").unwrap()),
            Some("real")
        );
    }
}
