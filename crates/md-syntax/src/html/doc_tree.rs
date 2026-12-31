//! Partitioned, `SumTree`-guided HTML analysis over
//! [`crate::doc_tree::DocumentTree`].
//!
//! Leaves are partitioned into two disjoint sets using lexical
//! [`ContentFlags`]:
//! - **Set A (cross-block + suppression-closing leaves):** every leaf with
//!   [`ContentFlags::MAY_HAVE_CROSS_BLOCK_HTML`], plus any suppression-closing
//!   leaf visited while a comment, CDATA section, or raw-text element is open.
//!   All outputs of Set A leaves are kept in [`CrossBlockIndex::indexed`] so
//!   viewport queries never re-scan Set A leaves.
//! - **Set B (purely local HTML leaves):** leaves with
//!   [`ContentFlags::MAY_HAVE_HTML`] that were not visited by Set A.
//!   Cross-block state is invariant across every Set B leaf and collapses to a
//!   fixed-size [`LocalEntryState`], and no Set B element can extend past its
//!   own leaf range.

use std::cmp::Reverse;
use std::sync::Arc;

use super::HtmlDetailsBlock;
use super::HtmlDocument;
use super::HtmlScanner;
use super::LocalEntryState;
use super::ScanScope;
use super::analyze::finalize_html_block_elements;
use super::analyze::finalize_html_block_headings;
use super::analyze::finalize_text_block_elements;
use super::analyze::standalone_html_line;
use super::analyze::standalone_text_line;
use super::analyze::visit_inline_html_region;
use super::details::DetailsTreeView;
use super::details::build_details_blocks_in_bounds;
use super::details::is_separator_suppressed;
use super::lexer::LexMode;
use super::lexer::RawTextTag;
use super::mapping::SourceMap;
use super::mapping::normalize_code_lines;
use super::mapping::normalize_fenced_code_block;
use super::mapping::normalize_html_lines;
use super::mapping::normalize_text_lines;
use super::text::append_html_plain_text;
use super::text::append_inline_texts_for_targets;
use super::text::collapse_plain_text;
use super::text::extract_inline_texts;
use super::text::for_each_unsuppressed_subrange;
use crate::ast::CodeBlockKind;
use crate::ast::HtmlLine;
use crate::ast::TextLine;
use crate::doc_tree::ContentFlags;
use crate::doc_tree::InlineList;
use crate::doc_tree::InlineNode;
use crate::doc_tree::InlineNodeKind;
use crate::doc_tree::SyntaxKind;
use crate::doc_tree::SyntaxNode;
use crate::doc_tree::green::GreenKind;
use crate::doc_tree::green::GreenNode;
use crate::source::TextSource;
use crate::span::TextRange;

/// Minimum byte length before a Set B HTML leaf (`HtmlBlock`, `Paragraph`,
/// `Heading`, or `TableRow`) caches its own [`IndexedHtml`] on
/// [`crate::doc_tree::green::TreeContext`] so repeated narrow viewport queries
/// inside large local-only blocks perform zero source reads.
const LARGE_LOCAL_HTML_BLOCK_BYTES: usize = 4096;

/// Static max-end segment tree over a `start`-sorted slice of ranges, enabling
/// `O((K + 1) log M)` overlap queries even when outer elements wrap thousands
/// of inner elements.
struct IntervalIndex {
    cap: usize,
    max_end: Vec<usize>,
}

impl IntervalIndex {
    fn build(ranges: impl ExactSizeIterator<Item = TextRange>) -> Self {
        let n = ranges.len();
        if n == 0 {
            return Self {
                cap: 0,
                max_end: Vec::new(),
            };
        }
        let cap = n.next_power_of_two();
        let mut max_end = vec![0usize; 2 * cap];
        for (i, r) in ranges.enumerate() {
            max_end[cap + i] = r.end();
        }
        for p in (1..cap).rev() {
            max_end[p] = max_end[2 * p].max(max_end[2 * p + 1]);
        }
        Self { cap, max_end }
    }

    fn for_each_overlapping(
        &self,
        hi: usize,
        query: TextRange,
        mut emit: impl FnMut(usize),
    ) {
        if self.cap == 0 || hi == 0 || query.is_empty() || self.max_end[1] <= query.start() {
            return;
        }
        let mut stack: Vec<(usize, usize, usize)> = vec![(1, 0, self.cap)];
        while let Some((node, lo, end)) = stack.pop() {
            if lo >= hi || self.max_end[node] <= query.start() {
                continue;
            }
            if lo + 1 == end {
                emit(lo);
                continue;
            }
            let mid = lo + (end - lo) / 2;
            if mid < hi && self.max_end[2 * node + 1] > query.start() {
                stack.push((2 * node + 1, mid, end));
            }
            if self.max_end[2 * node] > query.start() {
                stack.push((2 * node, lo, mid));
            }
        }
    }
}

/// Overlap-indexed wrapper around an [`HtmlDocument`].
///
/// Only the three nestable collections (`inline_styles`, `containers`,
/// `details`) need segment trees; every other collection is disjoint and
/// sliced directly via binary search.
pub(crate) struct IndexedHtml {
    pub(crate) doc: Arc<HtmlDocument>,
    pub(crate) details: Arc<[HtmlDetailsBlock]>,
    inline_styles_index: IntervalIndex,
    containers_index: IntervalIndex,
    details_index: IntervalIndex,
}

impl IndexedHtml {
    pub(crate) fn new(doc: HtmlDocument) -> Self {
        let details: Arc<[HtmlDetailsBlock]> = Arc::from(doc.details.as_slice());
        let inline_styles_index = IntervalIndex::build(doc.inline_styles.iter().map(|s| s.range));
        let containers_index = IntervalIndex::build(doc.containers.iter().map(|c| c.range));
        let details_index = IntervalIndex::build(details.iter().map(|d| d.range));
        Self {
            doc: Arc::new(doc),
            details,
            inline_styles_index,
            containers_index,
            details_index,
        }
    }

    /// Returns every HTML element and interval overlapping `viewport` in
    /// `O((K + 1) log M)` time without reading from the document source.
    pub(crate) fn slice_overlapping(
        &self,
        viewport: TextRange,
    ) -> HtmlDocument {
        let mut out = HtmlDocument {
            has_cross_block_html: self.doc.has_cross_block_html,
            has_cross_block_container: self.doc.has_cross_block_container,
            has_unmatched_container_tag: self.doc.has_unmatched_container_tag,
            ..HtmlDocument::default()
        };
        if viewport.is_empty() {
            return out;
        }
        self.append_overlapping_local(viewport, &mut out);
        extend_indexed(
            &self.details,
            &self.details_index,
            viewport,
            |x| x.range,
            &mut out.details,
        );
        extend_indexed(
            &self.doc.containers,
            &self.containers_index,
            viewport,
            |x| x.range,
            &mut out.containers,
        );
        extend_disjoint(&self.doc.links, viewport, |x| x.range, &mut out.links);
        extend_disjoint(
            &self.doc.suppressed_images,
            viewport,
            |&r| r,
            &mut out.suppressed_images,
        );
        extend_disjoint(
            &self.doc.suppressed_spell,
            viewport,
            |&r| r,
            &mut out.suppressed_spell,
        );
        extend_disjoint(
            &self.doc.link_wraps,
            viewport,
            |(r, _)| *r,
            &mut out.link_wraps,
        );
        out
    }

    /// Appends only the seven Set B-eligible collections overlapping `viewport`
    /// into `out` in `O((K + 1) log M)` time.
    fn append_overlapping_local(
        &self,
        viewport: TextRange,
        out: &mut HtmlDocument,
    ) {
        extend_disjoint(&self.doc.images, viewport, |x| x.range, &mut out.images);
        extend_indexed(
            &self.doc.inline_styles,
            &self.inline_styles_index,
            viewport,
            |x| x.range,
            &mut out.inline_styles,
        );
        extend_disjoint(&self.doc.breaks, viewport, |x| x.range, &mut out.breaks);
        extend_disjoint(&self.doc.headings, viewport, |x| x.range, &mut out.headings);
        extend_disjoint(&self.doc.rules, viewport, |x| x.range, &mut out.rules);
        extend_disjoint(&self.doc.entities, viewport, |x| x.range, &mut out.entities);
        extend_disjoint(
            &self.doc.summary_text,
            viewport,
            |&r| r,
            &mut out.summary_text,
        );
    }
}

fn extend_disjoint<T: Clone>(
    items: &[T],
    viewport: TextRange,
    range_of: impl Fn(&T) -> TextRange,
    out: &mut Vec<T>,
) {
    let lo = items.partition_point(|x| range_of(x).end() <= viewport.start());
    let hi = items[lo..].partition_point(|x| range_of(x).start() < viewport.end());
    out.extend_from_slice(&items[lo..lo + hi]);
}

fn extend_indexed<T: Clone>(
    items: &[T],
    index: &IntervalIndex,
    viewport: TextRange,
    range_of: impl Fn(&T) -> TextRange,
    out: &mut Vec<T>,
) {
    let hi = items.partition_point(|x| range_of(x).start() < viewport.end());
    index.for_each_overlapping(hi, viewport, |i| out.push(items[i].clone()));
}

/// Snapshot-scoped index of all Set A (cross-block + suppression-closing)
/// leaves, built lazily at most once per [`crate::doc_tree::DocumentTree`].
pub(crate) struct CrossBlockIndex {
    /// Complete overlap-indexed HTML results for all Set A leaves.
    pub(crate) indexed: IndexedHtml,
    /// Strictly increasing start byte offsets of every leaf visited in Set A.
    visited_leaf_starts: Vec<usize>,
    /// `(leaf_end_offset, exiting_state)` entries recorded only when the
    /// compact 24-byte [`LocalEntryState`] changes.
    boundary_states: Vec<(usize, LocalEntryState)>,
}

impl CrossBlockIndex {
    fn contains_leaf(
        &self,
        leaf_start: usize,
    ) -> bool {
        self.visited_leaf_starts.binary_search(&leaf_start).is_ok()
    }

    fn state_before(
        &self,
        leaf_start: usize,
    ) -> Option<&LocalEntryState> {
        let idx = self
            .boundary_states
            .partition_point(|(end, _)| *end <= leaf_start);
        idx.checked_sub(1).map(|i| &self.boundary_states[i].1)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FullScanKind {
    /// Visit all HTML-capable leaves (Set A + Set B).
    Full,
    /// Visit only Set A leaves and record [`CrossBlockIndex`] metadata.
    CrossBlockOnly,
}

/// Builds a complete overlap-indexed [`IndexedHtml`] for `root`, skipping
/// non-HTML subtrees in `O(log N)`.
pub(crate) fn analyze_tree_html(root: &SyntaxNode) -> IndexedHtml {
    let (doc, _, _) = scan_tree_html(root, FullScanKind::Full);
    IndexedHtml::new(doc)
}

/// Builds the lazily cached [`CrossBlockIndex`] for `root` by scanning only
/// Set A leaves.
pub(crate) fn build_cross_block_index(root: &SyntaxNode) -> CrossBlockIndex {
    if !root
        .content_flags()
        .contains(ContentFlags::MAY_HAVE_CROSS_BLOCK_HTML)
    {
        return CrossBlockIndex {
            indexed: IndexedHtml::new(HtmlDocument::default()),
            visited_leaf_starts: Vec::new(),
            boundary_states: Vec::new(),
        };
    }
    let (doc, visited_leaf_starts, boundary_states) =
        scan_tree_html(root, FullScanKind::CrossBlockOnly);
    CrossBlockIndex {
        indexed: IndexedHtml::new(doc),
        visited_leaf_starts,
        boundary_states,
    }
}

/// Computes exact HTML analysis for `viewport`.
///
/// - If `html_doc` is already cached on `root`'s context, slices it directly in
///   `O((K + 1) log M)` with zero source reads.
/// - If `MAY_HAVE_CROSS_BLOCK_HTML` is unset on `root`, walks only visible Set
///   B leaves overlapping `viewport` with zero reads outside those leaves.
/// - Otherwise slices Set A results from `CrossBlockIndex` in `O((K + 1) log
///   M)` (zero reads) and scans only visible Set B leaves overlapping
///   `viewport` that are neither in Set A nor suppressed.
pub(crate) fn analyze_tree_html_in_range(
    root: &SyntaxNode,
    viewport: TextRange,
) -> HtmlDocument {
    if viewport.is_empty() || !root.content_flags().contains(ContentFlags::MAY_HAVE_HTML) {
        return HtmlDocument::default();
    }
    if let Some(full) = root.ctx().html_doc.get() {
        return full.slice_overlapping(viewport);
    }
    if !root
        .content_flags()
        .contains(ContentFlags::MAY_HAVE_CROSS_BLOCK_HTML)
    {
        return scan_local_viewport(root, viewport, None);
    }

    let index = root
        .ctx()
        .cross_block_index
        .get_or_init(|| Arc::new(build_cross_block_index(root)));
    let mut doc = index.indexed.slice_overlapping(viewport);
    let local = scan_local_viewport(root, viewport, Some(index));
    merge_local_into_doc(&mut doc, local);
    doc
}

/// Returns true if any rendered HTML `<img>` overlaps `range` without
/// allocating a sliced [`HtmlDocument`] when cached indexes already cover
/// `range`.
pub(crate) fn analyze_tree_html_has_image_in_range(
    root: &SyntaxNode,
    range: TextRange,
) -> bool {
    if range.is_empty() || !root.content_flags().contains(ContentFlags::MAY_HAVE_HTML) {
        return false;
    }
    let has_img = |images: &[super::HtmlImage]| {
        let i = images.partition_point(|img| img.range.end() <= range.start());
        images
            .get(i)
            .is_some_and(|img| img.range.start() < range.end())
    };
    if let Some(full) = root.ctx().html_doc.get() {
        return has_img(&full.doc.images);
    }
    let index = if root
        .content_flags()
        .contains(ContentFlags::MAY_HAVE_CROSS_BLOCK_HTML)
    {
        let idx = root
            .ctx()
            .cross_block_index
            .get_or_init(|| Arc::new(build_cross_block_index(root)));
        if has_img(&idx.indexed.doc.images) {
            return true;
        }
        if !root
            .content_flags()
            .contains(ContentFlags::HAS_LOCAL_ONLY_HTML)
        {
            return false;
        }
        Some(idx)
    } else {
        None
    };

    let Some(bounds) = root_bounds(root) else {
        return false;
    };
    let req_flag = if index.is_some() {
        ContentFlags::HAS_LOCAL_ONLY_HTML
    } else {
        ContentFlags::MAY_HAVE_HTML
    };
    let clamped_start = range.start().max(bounds.start());
    let clamped_end = range.end().min(bounds.end());
    if clamped_start >= clamped_end {
        return false;
    }
    let suppressed = index.map(|idx| idx.indexed.doc.suppressed_images.as_slice());
    if suppressed.is_some_and(|s| is_covered_by_suppressed(s, clamped_start, clamped_end)) {
        return false;
    }

    let source: &dyn TextSource = root.ctx().source.as_ref();
    let mut html_spans_buf: Vec<(TextRange, usize)> = Vec::new();
    let mut stack: Vec<(SyntaxNode, usize)> =
        vec![(root.clone(), initial_child_index(root, range))];

    while let Some((node, next_idx)) = stack.pop() {
        let Some(tree) = node.green().child_tree() else {
            continue;
        };
        let total = tree.len();
        if next_idx >= total {
            continue;
        }
        let container_base = node.base();
        let found = tree.find_first_with_prefix_from(
            next_idx,
            |prefix, summary| {
                let sub_start = container_base + prefix.byte_len;
                if sub_start >= range.end() || !summary.flags.contains(req_flag) {
                    return false;
                }
                let sub_end = sub_start + summary.byte_len;
                !suppressed.is_some_and(|s| is_covered_by_suppressed(s, sub_start, sub_end))
            },
            |prefix, slot| {
                let item_start = container_base + prefix.byte_len + slot.lead_gap;
                if item_start >= range.end() || !slot.node.flags.contains(req_flag) {
                    return false;
                }
                let item_end = item_start + slot.node.byte_len;
                !suppressed.is_some_and(|s| is_covered_by_suppressed(s, item_start, item_end))
            },
        );
        let Some((found_idx, prefix, slot)) = found else {
            continue;
        };
        if found_idx + 1 < total {
            stack.push((node.clone(), found_idx + 1));
        }
        let child_base = container_base + prefix.byte_len + slot.lead_gap;
        let child = node.make_child(found_idx, child_base, Arc::clone(&slot.node));
        let child_range = child.range();
        if !child_range.overlaps(range) {
            continue;
        }
        if child.green().child_tree().is_some() {
            let child_start = initial_child_index(&child, range);
            stack.push((child, child_start));
            continue;
        }
        let state = if let Some(idx) = index {
            if idx.contains_leaf(child_range.start()) {
                continue;
            }
            let st = idx.state_before(child_range.start());
            if st.is_some_and(|s| s.suppressed) {
                continue;
            }
            st
        } else {
            None
        };
        if matches!(
            child.green().kind,
            GreenKind::HtmlBlock { .. }
                | GreenKind::Paragraph { .. }
                | GreenKind::Heading(_)
                | GreenKind::TableRow { .. }
        ) && child_range.len() >= LARGE_LOCAL_HTML_BLOCK_BYTES
        {
            let indexed = get_or_build_large_local_html_leaf(
                source,
                &child,
                bounds,
                state,
                &mut html_spans_buf,
            );
            if has_img(&indexed.doc.images) {
                return true;
            }
            continue;
        }
        let mut scanner = HtmlScanner::new(bounds);
        if let Some(st) = state {
            scanner.set_local_entry_state(st);
        }
        visit_leaf_node(source, &child, &mut scanner, &mut html_spans_buf);
        if has_img(&scanner.doc.images) {
            return true;
        }
    }
    false
}

enum WalkItem {
    Container {
        node: SyntaxNode,
        next_idx: usize,
        depth: usize,
        is_top_level: bool,
        is_top_list: bool,
    },
    ExitTopBlock,
    ExitBlockQuote,
}

fn root_bounds(root: &SyntaxNode) -> Option<TextRange> {
    let count = root.child_count();
    if count == 0 {
        return None;
    }
    let first = root.child(0)?;
    let last = root.child(count - 1)?;
    Some(TextRange::new(first.range().start(), last.range().end()))
}

fn scan_tree_html(
    root: &SyntaxNode,
    kind: FullScanKind,
) -> (HtmlDocument, Vec<usize>, Vec<(usize, LocalEntryState)>) {
    let Some(bounds) = root_bounds(root) else {
        return (HtmlDocument::default(), Vec::new(), Vec::new());
    };
    let source: &dyn TextSource = root.ctx().source.as_ref();
    let track_index = kind == FullScanKind::CrossBlockOnly;

    let mut scanner = HtmlScanner::new(bounds);
    let mut quote_depth = 0usize;
    let mut has_cross_block_html = false;
    let mut html_spans_buf: Vec<(TextRange, usize)> = Vec::new();
    let mut visited_leaf_starts: Vec<usize> = Vec::new();
    let mut boundary_states: Vec<(usize, LocalEntryState)> = Vec::new();
    let mut last_state = LocalEntryState::default();

    let mut stack: Vec<WalkItem> = vec![WalkItem::Container {
        node: root.clone(),
        next_idx: 0,
        depth: 0,
        is_top_level: true,
        is_top_list: false,
    }];

    'walk: while let Some(item) = stack.pop() {
        match item {
            WalkItem::ExitTopBlock => {
                scanner.break_delimiter_run();
                scanner.advance_top_block();
                if scanner.has_open_state() {
                    has_cross_block_html = true;
                }
            }
            WalkItem::ExitBlockQuote => {
                quote_depth = quote_depth.saturating_sub(1);
                scanner.set_quote_depth(quote_depth);
                scanner.break_delimiter_run();
            }
            WalkItem::Container {
                node,
                next_idx,
                depth,
                is_top_level,
                is_top_list,
            } => {
                let Some(tree) = node.green().child_tree() else {
                    continue;
                };
                let total = tree.len();
                if next_idx >= total {
                    continue;
                }

                let mode = scanner.lex_mode();
                if matches!(
                    mode,
                    LexMode::RawText {
                        tag: RawTextTag::Plaintext
                    }
                ) {
                    if scanner.has_open_state() {
                        has_cross_block_html = true;
                    }
                    break 'walk;
                }

                let req = required_flags_for_scan(mode, kind);
                let container_base = node.base();
                let found = tree.find_first_with_prefix_from(
                    next_idx,
                    |_, summary| summary.flags.intersects(req),
                    |_, slot| slot.node.flags.intersects(req),
                );

                let Some((found_idx, prefix, slot)) = found else {
                    if is_top_level || is_top_list {
                        scanner.break_delimiter_run();
                        scanner.advance_top_block();
                        if scanner.has_open_state() {
                            has_cross_block_html = true;
                        }
                    }
                    continue;
                };

                if found_idx > next_idx && (is_top_level || is_top_list) {
                    scanner.break_delimiter_run();
                    scanner.advance_top_block();
                    if scanner.has_open_state() {
                        has_cross_block_html = true;
                    }
                }

                let child_base = container_base + prefix.byte_len + slot.lead_gap;
                let child = node.make_child(found_idx, child_base, Arc::clone(&slot.node));

                if found_idx + 1 < total {
                    stack.push(WalkItem::Container {
                        node,
                        next_idx: found_idx + 1,
                        depth,
                        is_top_level,
                        is_top_list,
                    });
                }
                if is_top_level || is_top_list {
                    stack.push(WalkItem::ExitTopBlock);
                }

                scanner.break_delimiter_run();
                match &child.green().kind {
                    GreenKind::BlockQuote { .. } => {
                        quote_depth += 1;
                        scanner.set_quote_depth(quote_depth);
                        stack.push(WalkItem::ExitBlockQuote);
                        stack.push(WalkItem::Container {
                            node: child,
                            next_idx: 0,
                            depth: depth + 1,
                            is_top_level: false,
                            is_top_list: false,
                        });
                    }
                    GreenKind::List { .. } => {
                        stack.push(WalkItem::Container {
                            node: child,
                            next_idx: 0,
                            depth,
                            is_top_level: false,
                            is_top_list: depth == 0,
                        });
                    }
                    GreenKind::ListItem(_)
                    | GreenKind::FootnoteDefinition(_)
                    | GreenKind::Table(_) => {
                        stack.push(WalkItem::Container {
                            node: child,
                            next_idx: 0,
                            depth: depth + 1,
                            is_top_level: false,
                            is_top_list: false,
                        });
                    }
                    GreenKind::TableRow { .. }
                    | GreenKind::HtmlBlock { .. }
                    | GreenKind::Paragraph { .. }
                    | GreenKind::Heading(_)
                    | GreenKind::CodeBlock(_)
                    | GreenKind::LinkDefinition(_) => {
                        if track_index {
                            visited_leaf_starts.push(child.range().start());
                        }
                        visit_leaf_node(source, &child, &mut scanner, &mut html_spans_buf);
                        if track_index {
                            scanner.break_delimiter_run();
                            let cur = scanner.local_entry_state();
                            if cur != last_state {
                                boundary_states.push((child.range().end(), cur.clone()));
                                last_state = cur;
                            }
                        }
                    }
                    GreenKind::Document { .. }
                    | GreenKind::Frontmatter(_)
                    | GreenKind::ThematicBreak { .. } => {}
                }
            }
        }
    }

    if scanner.has_open_state() {
        has_cross_block_html = true;
    }
    let (mut doc, details_tags, comment_ranges) =
        scanner.finish(bounds.end(), has_cross_block_html);
    doc.details = build_details_blocks_in_bounds(
        source,
        root,
        &details_tags,
        &doc.suppressed_images,
        &comment_ranges,
        bounds,
    );
    (doc, visited_leaf_starts, boundary_states)
}

/// Scans ONLY purely local (Set B) leaves overlapping `viewport`, seeding each
/// leaf with its `LocalEntryState` from `index` when present.
fn scan_local_viewport(
    root: &SyntaxNode,
    viewport: TextRange,
    index: Option<&CrossBlockIndex>,
) -> HtmlDocument {
    let Some(bounds) = root_bounds(root) else {
        return HtmlDocument::default();
    };
    let req_flag = if index.is_some() {
        ContentFlags::HAS_LOCAL_ONLY_HTML
    } else {
        ContentFlags::MAY_HAVE_HTML
    };
    if !root.content_flags().contains(req_flag) {
        return HtmlDocument::default();
    }
    let clamped_start = viewport.start().max(bounds.start());
    let clamped_end = viewport.end().min(bounds.end());
    if clamped_start >= clamped_end {
        return HtmlDocument::default();
    }
    let suppressed = index.map(|idx| idx.indexed.doc.suppressed_images.as_slice());
    if suppressed.is_some_and(|s| is_covered_by_suppressed(s, clamped_start, clamped_end)) {
        return HtmlDocument::default();
    }

    let source: &dyn TextSource = root.ctx().source.as_ref();
    let mut out = HtmlDocument::default();
    let mut scanner = HtmlScanner::new(bounds);
    let mut html_spans_buf: Vec<(TextRange, usize)> = Vec::new();

    let mut stack: Vec<(SyntaxNode, usize)> =
        vec![(root.clone(), initial_child_index(root, viewport))];

    while let Some((node, next_idx)) = stack.pop() {
        let Some(tree) = node.green().child_tree() else {
            continue;
        };
        let total = tree.len();
        if next_idx >= total {
            continue;
        }
        let container_base = node.base();
        let found = tree.find_first_with_prefix_from(
            next_idx,
            |prefix, summary| {
                let sub_start = container_base + prefix.byte_len;
                if sub_start >= viewport.end() || !summary.flags.contains(req_flag) {
                    return false;
                }
                let sub_end = sub_start + summary.byte_len;
                !suppressed.is_some_and(|s| is_covered_by_suppressed(s, sub_start, sub_end))
            },
            |prefix, slot| {
                let item_start = container_base + prefix.byte_len + slot.lead_gap;
                if item_start >= viewport.end() || !slot.node.flags.contains(req_flag) {
                    return false;
                }
                let item_end = item_start + slot.node.byte_len;
                !suppressed.is_some_and(|s| is_covered_by_suppressed(s, item_start, item_end))
            },
        );

        let Some((found_idx, prefix, slot)) = found else {
            continue;
        };
        if found_idx + 1 < total {
            stack.push((node.clone(), found_idx + 1));
        }

        let child_base = container_base + prefix.byte_len + slot.lead_gap;
        let child = node.make_child(found_idx, child_base, Arc::clone(&slot.node));
        let child_range = child.range();
        if !child_range.overlaps(viewport) {
            continue;
        }

        if child.green().child_tree().is_some() {
            let child_start = initial_child_index(&child, viewport);
            stack.push((child, child_start));
            continue;
        }

        let state = if let Some(idx) = index {
            if idx.contains_leaf(child_range.start()) {
                continue;
            }
            let st = idx.state_before(child_range.start());
            if st.is_some_and(|s| s.suppressed) {
                continue;
            }
            st
        } else {
            None
        };

        if matches!(
            child.green().kind,
            GreenKind::HtmlBlock { .. }
                | GreenKind::Paragraph { .. }
                | GreenKind::Heading(_)
                | GreenKind::TableRow { .. }
        ) && child_range.len() >= LARGE_LOCAL_HTML_BLOCK_BYTES
        {
            visit_large_local_html_leaf(
                source,
                &child,
                bounds,
                state,
                viewport,
                &mut html_spans_buf,
                &mut out,
            );
            continue;
        }

        let entry = state.cloned().unwrap_or_default();
        scanner.set_local_entry_state(&entry);
        visit_leaf_node(source, &child, &mut scanner, &mut html_spans_buf);
    }

    let mut local = scanner.doc;
    filter_local_html(&mut local, viewport);
    merge_local_into_doc(&mut out, local);
    out
}

fn get_or_build_large_local_html_leaf(
    source: &dyn TextSource,
    node: &SyntaxNode,
    bounds: TextRange,
    state: Option<&LocalEntryState>,
    html_spans_buf: &mut Vec<(TextRange, usize)>,
) -> Arc<IndexedHtml> {
    let cache = &node.ctx().large_local_html_blocks;
    let cached = {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        guard.get(&node.id()).map(Arc::clone)
    };
    match cached {
        Some(hit) => hit,
        None => {
            let mut local_scanner = HtmlScanner::new(bounds);
            if let Some(st) = state {
                local_scanner.set_local_entry_state(st);
            }
            visit_leaf_node(source, node, &mut local_scanner, html_spans_buf);
            let (doc, _, _) = local_scanner.finish(bounds.end(), false);
            let built = Arc::new(IndexedHtml::new(doc));
            let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            Arc::clone(guard.entry(node.id()).or_insert_with(|| Arc::clone(&built)))
        }
    }
}

/// Caches an overlap-indexed [`IndexedHtml`] on `TreeContext` for huge Set B
/// HTML leaves (`>= 4096` bytes) so repeated narrow viewport queries inside
/// them perform zero `TextSource` reads without adding any cache state to
/// immutable `GreenNode`s.
fn visit_large_local_html_leaf(
    source: &dyn TextSource,
    node: &SyntaxNode,
    bounds: TextRange,
    state: Option<&LocalEntryState>,
    viewport: TextRange,
    html_spans_buf: &mut Vec<(TextRange, usize)>,
    out: &mut HtmlDocument,
) {
    let indexed = get_or_build_large_local_html_leaf(source, node, bounds, state, html_spans_buf);
    indexed.append_overlapping_local(viewport, out);
}

fn merge_local_into_doc(
    dst: &mut HtmlDocument,
    src: HtmlDocument,
) {
    if !src.images.is_empty() {
        let had = !dst.images.is_empty();
        dst.images.extend(src.images);
        if had {
            dst.images.sort_by_key(|x| x.range.start());
        }
    }
    if !src.inline_styles.is_empty() {
        dst.inline_styles.extend(src.inline_styles);
        dst.inline_styles
            .sort_by_key(|x| (x.range.start(), Reverse(x.range.end())));
    }
    if !src.breaks.is_empty() {
        let had = !dst.breaks.is_empty();
        dst.breaks.extend(src.breaks);
        if had {
            dst.breaks.sort_by_key(|x| x.range.start());
        }
    }
    if !src.headings.is_empty() {
        let had = !dst.headings.is_empty();
        dst.headings.extend(src.headings);
        if had {
            dst.headings
                .sort_by_key(|x| (x.range.start(), Reverse(x.range.end())));
        }
    }
    if !src.rules.is_empty() {
        let had = !dst.rules.is_empty();
        dst.rules.extend(src.rules);
        if had {
            dst.rules.sort_by_key(|x| x.range.start());
        }
    }
    if !src.entities.is_empty() {
        let had = !dst.entities.is_empty();
        dst.entities.extend(src.entities);
        if had {
            dst.entities.sort_by_key(|x| x.range.start());
        }
    }
    if !src.summary_text.is_empty() {
        let had = !dst.summary_text.is_empty();
        dst.summary_text.extend(src.summary_text);
        if had {
            dst.summary_text.sort_by_key(|r| r.start());
        }
    }
}

fn filter_local_html(
    doc: &mut HtmlDocument,
    viewport: TextRange,
) {
    doc.images.retain(|x| x.range.overlaps(viewport));
    doc.inline_styles.retain(|x| x.range.overlaps(viewport));
    doc.breaks.retain(|x| x.range.overlaps(viewport));
    doc.headings.retain(|x| x.range.overlaps(viewport));
    doc.rules.retain(|x| x.range.overlaps(viewport));
    doc.entities.retain(|x| x.range.overlaps(viewport));
    doc.summary_text.retain(|r| r.overlaps(viewport));
}

fn required_flags_for_scan(
    mode: LexMode,
    kind: FullScanKind,
) -> ContentFlags {
    match mode {
        LexMode::Comment { .. } => ContentFlags::HAS_COMMENT_CLOSE,
        LexMode::Cdata { .. } => ContentFlags::HAS_CDATA_CLOSE,
        LexMode::RawText {
            tag: RawTextTag::Plaintext,
        } => ContentFlags::EMPTY,
        LexMode::RawText { .. } => ContentFlags::HAS_RAW_TAG_CLOSE,
        LexMode::Normal => match kind {
            FullScanKind::Full => ContentFlags::MAY_HAVE_HTML,
            FullScanKind::CrossBlockOnly => ContentFlags::MAY_HAVE_CROSS_BLOCK_HTML,
        },
    }
}

fn is_covered_by_suppressed(
    suppressed: &[TextRange],
    start: usize,
    end: usize,
) -> bool {
    if start >= end || suppressed.is_empty() {
        return false;
    }
    let idx = suppressed.partition_point(|r| r.end() <= start);
    suppressed
        .get(idx)
        .is_some_and(|r| r.start() <= start && r.end() >= end)
}

fn initial_child_index(
    container: &SyntaxNode,
    viewport: TextRange,
) -> usize {
    let Some(tree) = container.green().child_tree() else {
        return 0;
    };
    let base = container.base();
    if viewport.start() <= base {
        return 0;
    }
    let rel_start = viewport.start() - base;
    tree.partition_point(|s| s.byte_len <= rel_start).0
}

fn visit_leaf_node(
    source: &dyn TextSource,
    child: &SyntaxNode,
    scanner: &mut HtmlScanner,
    html_spans_buf: &mut Vec<(TextRange, usize)>,
) {
    match &child.green().kind {
        GreenKind::TableRow { .. } => {
            visit_table_row_node(source, child, scanner, html_spans_buf);
        }
        GreenKind::HtmlBlock { .. } => {
            visit_html_block_node(source, child, scanner);
        }
        GreenKind::Paragraph { .. } => {
            visit_paragraph_node(source, child, scanner, html_spans_buf);
        }
        GreenKind::Heading(_) => {
            visit_heading_node(source, child, scanner, html_spans_buf);
        }
        GreenKind::CodeBlock(_) => {
            visit_code_block_node(source, child, scanner);
        }
        GreenKind::LinkDefinition(_) if scanner.suppresses_images() => {
            let r = child.range();
            let raw = source.slice_range(r);
            let _ = scanner.advance_suppression_raw(&raw, r.start());
            scanner.break_delimiter_run();
        }
        _ => {}
    }
}

fn visit_code_block_node(
    source: &dyn TextSource,
    node: &SyntaxNode,
    scanner: &mut HtmlScanner,
) {
    if !scanner.suppresses_images() {
        return;
    }
    let Some(kind) = node.code_block_kind() else {
        return;
    };
    let Some(lines) = node.code_lines() else {
        return;
    };
    match kind {
        CodeBlockKind::Fenced {
            open_fence,
            close_fence,
            ..
        } => {
            let norm = normalize_fenced_code_block(source, open_fence, &lines, close_fence);
            let _ = scanner.advance_suppression_normalized(&norm);
        }
        CodeBlockKind::Indented => {
            if !lines.is_empty() {
                let norm = normalize_code_lines(source, &lines);
                let _ = scanner.advance_suppression_normalized(&norm);
            }
        }
    }
    scanner.break_delimiter_run();
}

fn visit_html_block_node(
    source: &dyn TextSource,
    node: &SyntaxNode,
    scanner: &mut HtmlScanner,
) {
    let Some(lines) = node.html_lines() else {
        return;
    };
    let images_before = scanner.doc.images.len();
    let styles_before = scanner.doc.inline_styles.len();
    let links_before = scanner.doc.links.len();
    let headings_before = scanner.doc.headings.len();
    let rules_before = scanner.doc.rules.len();
    let norm = normalize_html_lines(source, &lines);
    scanner.scan_html_block(source, &lines, &norm);
    scanner.clear_local_elements();
    finalize_html_block_headings(
        source,
        &lines,
        &norm,
        &scanner.doc.suppressed_images,
        &mut scanner.doc.headings[headings_before..],
    );
    for rule in &mut scanner.doc.rules[rules_before..] {
        rule.standalone_line = standalone_html_line(source, &lines, rule.range);
    }
    finalize_html_block_elements(
        source,
        &lines,
        &scanner.doc.images[images_before..],
        &mut scanner.doc.inline_styles[styles_before..],
        &mut scanner.doc.links[links_before..],
        &mut scanner.doc.headings[headings_before..],
    );
}

fn visit_heading_node(
    source: &dyn TextSource,
    node: &SyntaxNode,
    scanner: &mut HtmlScanner,
    html_spans_buf: &mut Vec<(TextRange, usize)>,
) {
    let Some(lines) = node.text_lines() else {
        return;
    };
    let styles_before = scanner.doc.inline_styles.len();
    let links_before = scanner.doc.links.len();
    if let Some(inlines) = node.inlines() {
        visit_text_node_inlines(
            source,
            &lines,
            &inlines,
            ScanScope::StateOnly,
            scanner,
            html_spans_buf,
        );
    }
    finalize_text_block_elements(
        source,
        &lines,
        &[],
        false,
        &mut scanner.doc.inline_styles[styles_before..],
        &mut scanner.doc.links[links_before..],
        &mut [],
    );
    if scanner.suppresses_images()
        && let Some(info) = node.heading_info()
        && let Some(attrs) = info.attributes
    {
        let raw = source.slice_range(attrs.range);
        let _ = scanner.advance_suppression_raw(&raw, attrs.range.start());
        scanner.break_delimiter_run();
    }
}

fn visit_paragraph_node(
    source: &dyn TextSource,
    node: &SyntaxNode,
    scanner: &mut HtmlScanner,
    html_spans_buf: &mut Vec<(TextRange, usize)>,
) {
    let Some(lines) = node.text_lines() else {
        return;
    };
    let Some(inlines) = node.inlines() else {
        return;
    };
    let images_before = scanner.doc.images.len();
    let styles_before = scanner.doc.inline_styles.len();
    let links_before = scanner.doc.links.len();
    let headings_before = scanner.doc.headings.len();
    let breaks_before = scanner.doc.breaks.len();
    visit_text_node_inlines(
        source,
        &lines,
        &inlines,
        ScanScope::InlineContent,
        scanner,
        html_spans_buf,
    );
    for br in &mut scanner.doc.breaks[breaks_before..] {
        if br.standalone_line.is_none() {
            br.standalone_line = standalone_text_line(source, &lines, br.range);
        }
    }
    if scanner.doc.headings.len() > headings_before {
        let new_headings = &mut scanner.doc.headings[headings_before..];
        let targets: Vec<TextRange> = new_headings
            .iter()
            .map(|h| TextRange::new(h.open_tag.end(), h.close_tag.start()))
            .collect();
        let ast_inlines = inlines.to_inlines();
        let texts = extract_inline_texts(
            source,
            &lines,
            &ast_inlines,
            &scanner.doc.suppressed_images,
            &targets,
        );
        for (heading, text) in new_headings.iter_mut().zip(texts) {
            heading.text = text;
        }
    }
    let need_images =
        scanner.doc.inline_styles.len() > styles_before || scanner.doc.links.len() > links_before;
    let block_images = if need_images {
        collect_inline_list_paragraph_images(
            scanner,
            &scanner.doc.images[images_before..],
            &inlines,
        )
    } else {
        Vec::new()
    };
    finalize_text_block_elements(
        source,
        &lines,
        &block_images,
        true,
        &mut scanner.doc.inline_styles[styles_before..],
        &mut scanner.doc.links[links_before..],
        &mut scanner.doc.headings[headings_before..],
    );
}

fn collect_inline_list_paragraph_images(
    scanner: &HtmlScanner,
    html_images: &[super::HtmlImage],
    inlines: &InlineList,
) -> Vec<TextRange> {
    let mut ranges: Vec<TextRange> = html_images.iter().map(|img| img.range).collect();
    if !inlines.has_image_or_math() {
        return ranges;
    }
    let had_html = !ranges.is_empty();
    let mut added_md = false;
    let mut stack: Vec<InlineNode> = (0..inlines.len())
        .rev()
        .filter_map(|i| {
            let n = inlines.get(i)?;
            n.has_image_or_math().then_some(n)
        })
        .collect();
    while let Some(inl) = stack.pop() {
        let r = inl.range();
        match inl.kind() {
            InlineNodeKind::Image { .. } => {
                if !scanner.is_offset_image_suppressed(r.start()) {
                    ranges.push(r);
                    added_md = true;
                }
            }
            InlineNodeKind::InlineMath { latex } => {
                if !scanner.is_offset_image_suppressed(r.start())
                    && !latex.trim().is_empty()
                    && r.len() > 2
                {
                    ranges.push(r);
                    added_md = true;
                }
            }
            InlineNodeKind::DisplayMath { latex } => {
                if !scanner.is_offset_image_suppressed(r.start())
                    && !latex.trim().is_empty()
                    && r.len() > 4
                {
                    ranges.push(r);
                    added_md = true;
                }
            }
            InlineNodeKind::Emphasis { .. }
            | InlineNodeKind::Strong { .. }
            | InlineNodeKind::Strikethrough { .. }
            | InlineNodeKind::Superscript
            | InlineNodeKind::Subscript
            | InlineNodeKind::Insert
            | InlineNodeKind::Highlight
            | InlineNodeKind::Link { .. } => {
                for i in (0..inl.child_count()).rev() {
                    if let Some(child) = inl.child(i)
                        && child.has_image_or_math()
                    {
                        stack.push(child);
                    }
                }
            }
            _ => {}
        }
    }
    if had_html && added_md {
        ranges.sort_by_key(|r| r.start());
    }
    ranges
}

fn visit_text_node_inlines(
    source: &dyn TextSource,
    lines: &[TextLine],
    inlines: &InlineList,
    scope: ScanScope,
    scanner: &mut HtmlScanner,
    html_spans_buf: &mut Vec<(TextRange, usize)>,
) {
    html_spans_buf.clear();
    collect_inline_html_spans_list(inlines, 0, html_spans_buf);
    if !scanner.suppresses_images() && html_spans_buf.is_empty() {
        return;
    }
    let (Some(first_line), Some(last_line)) = (lines.first(), lines.last()) else {
        return;
    };
    let block_norm = normalize_text_lines(source, lines);
    visit_inline_html_region(
        block_norm.as_str(),
        block_norm.source_map(),
        first_line.range.start(),
        last_line.range.end(),
        html_spans_buf,
        scope,
        scanner,
    );
}

fn visit_table_row_node(
    source: &dyn TextSource,
    row: &SyntaxNode,
    scanner: &mut HtmlScanner,
    html_spans_buf: &mut Vec<(TextRange, usize)>,
) {
    let Some(info) = row.table_row_info() else {
        return;
    };
    html_spans_buf.clear();
    for cell_idx in 0..info.cell_count {
        if let Some(inlines) = row.table_cell_inlines(cell_idx) {
            collect_inline_html_spans_list(&inlines, cell_idx, html_spans_buf);
        }
    }
    if !scanner.suppresses_images() && html_spans_buf.is_empty() {
        return;
    }
    let row_range = row.range();
    let row_raw = source.slice_range(row_range);
    visit_inline_html_region(
        row_raw.as_ref(),
        SourceMap::Direct(row_range.start()),
        row_range.start(),
        row_range.end(),
        html_spans_buf,
        ScanScope::StateOnly,
        scanner,
    );
}

/// Collects `InlineNodeKind::InlineHtml` spans tagged with `group` in source
/// order while skipping `InlineNodeKind::Image` subtrees so HTML inside image
/// alt text cannot open wrappers or emit elements.
fn collect_inline_html_spans_list(
    inlines: &InlineList,
    group: usize,
    out: &mut Vec<(TextRange, usize)>,
) {
    let mut stack: Vec<InlineNode> = inlines.iter().rev().collect();
    while let Some(inl) = stack.pop() {
        match inl.kind() {
            InlineNodeKind::InlineHtml => out.push((inl.range(), group)),
            InlineNodeKind::Image { .. } => {}
            InlineNodeKind::Emphasis { .. }
            | InlineNodeKind::Strong { .. }
            | InlineNodeKind::Strikethrough { .. }
            | InlineNodeKind::Insert
            | InlineNodeKind::Highlight
            | InlineNodeKind::Superscript
            | InlineNodeKind::Subscript
            | InlineNodeKind::Link { .. } => {
                for child in inl.children().rev() {
                    stack.push(child);
                }
            }
            InlineNodeKind::Text
            | InlineNodeKind::Escape { .. }
            | InlineNodeKind::Entity { .. }
            | InlineNodeKind::SoftBreak
            | InlineNodeKind::HardBreak { .. }
            | InlineNodeKind::CodeSpan { .. }
            | InlineNodeKind::InlineMath { .. }
            | InlineNodeKind::DisplayMath { .. }
            | InlineNodeKind::FootnoteReference { .. } => {}
        }
    }
}

impl DetailsTreeView for SyntaxNode {
    fn leaf_line_content_start_on_line(
        &self,
        line_start: usize,
        line_end: usize,
    ) -> Option<usize> {
        let mut base = self.base();
        let mut green: &GreenNode = self.green();
        loop {
            match &green.kind {
                GreenKind::Document { children } | GreenKind::BlockQuote { children, .. } => {
                    let (child_base, child_green) =
                        find_child_overlapping_line(children, base, line_start, line_end)?;
                    base = child_base;
                    green = child_green;
                }
                GreenKind::List { items, .. } => {
                    let (child_base, child_green) =
                        find_child_overlapping_line(items, base, line_start, line_end)?;
                    base = child_base;
                    green = child_green;
                }
                GreenKind::ListItem(item) => {
                    let (child_base, child_green) =
                        find_child_overlapping_line(&item.children, base, line_start, line_end)?;
                    base = child_base;
                    green = child_green;
                }
                GreenKind::FootnoteDefinition(fn_def) => {
                    let (child_base, child_green) =
                        find_child_overlapping_line(&fn_def.children, base, line_start, line_end)?;
                    base = child_base;
                    green = child_green;
                }
                GreenKind::HtmlBlock { lines, .. } => {
                    let li = lines.partition_point(|l| l.range.end() + base <= line_start);
                    let line = lines.get(li)?;
                    let start = line.range.start() + base;
                    return (start <= line_end).then_some(start);
                }
                GreenKind::Paragraph { lines, .. } => {
                    let li = lines.partition_point(|l| l.range.end() + base <= line_start);
                    let line = lines.get(li)?;
                    let start = line.range.start() + base;
                    return (start <= line_end).then_some(start);
                }
                GreenKind::Heading(h) => {
                    let li = h
                        .lines
                        .partition_point(|l| l.range.end() + base <= line_start);
                    let line = h.lines.get(li)?;
                    let start = line.range.start() + base;
                    return (start <= line_end).then_some(start);
                }
                GreenKind::CodeBlock(_)
                | GreenKind::LinkDefinition(_)
                | GreenKind::Table(_)
                | GreenKind::TableRow { .. }
                | GreenKind::Frontmatter(_)
                | GreenKind::ThematicBreak { .. } => return None,
            }
        }
    }

    fn extract_summary_label(
        &self,
        source: &dyn TextSource,
        suppressed: &[TextRange],
        content_range: TextRange,
    ) -> String {
        if content_range.is_empty() {
            return "Details".into();
        }
        let mut stack: Vec<SyntaxNode> = self
            .children_overlapping(content_range)
            .into_iter()
            .rev()
            .collect();
        let mut joined = String::with_capacity(content_range.len());
        let mut prev_block_end: Option<usize> = None;

        while let Some(node) = stack.pop() {
            let node_range = node.range();
            if node_range.end() <= content_range.start()
                || node_range.start() >= content_range.end()
            {
                continue;
            }
            let block_sep_visible = !joined.is_empty()
                && !is_separator_suppressed(suppressed, prev_block_end, node_range.start());

            match node.kind() {
                SyntaxKind::HtmlBlock => {
                    if block_sep_visible {
                        joined.push(' ');
                    }
                    let block_overlap = TextRange::new(
                        node_range.start().max(content_range.start()),
                        node_range.end().min(content_range.end()),
                    );
                    if let Some(lines) = html_lines_for_summary(&node, block_overlap) {
                        let norm = normalize_html_lines(source, &lines);
                        let full_text = norm.as_str();
                        let full_map = norm.source_map();
                        for_each_unsuppressed_subrange(block_overlap, suppressed, |sub| {
                            let norm_range = full_map.src_to_norm_range(sub, full_text.len());
                            append_html_plain_text(&full_text[norm_range], &mut joined);
                        });
                    }
                    prev_block_end = Some(block_overlap.end());
                }
                SyntaxKind::Paragraph | SyntaxKind::Heading => {
                    if block_sep_visible {
                        joined.push(' ');
                    }
                    if let Some(lines) = text_lines_for_summary(&node, content_range)
                        && let Some(inlines) = node.inlines()
                    {
                        let ast_inlines = inlines.to_inlines();
                        let mut cached_norm = None;
                        append_inline_texts_for_targets(
                            source,
                            &lines,
                            &ast_inlines,
                            suppressed,
                            &[content_range],
                            &mut cached_norm,
                            std::slice::from_mut(&mut joined),
                        );
                    }
                    prev_block_end = Some(node_range.end().min(content_range.end()));
                }
                SyntaxKind::CodeBlock => {
                    if let Some(lines) = node.code_lines() {
                        let mut pushed_sep = false;
                        for line in lines.lines_in_range(content_range) {
                            let overlap = TextRange::new(
                                line.range.start().max(content_range.start()),
                                line.range.end().min(content_range.end()),
                            );
                            for_each_unsuppressed_subrange(overlap, suppressed, |sub| {
                                if !pushed_sep && block_sep_visible {
                                    joined.push(' ');
                                    pushed_sep = true;
                                }
                                joined
                                    .push_str(&crate::text::replace_nul(&source.slice_range(sub)));
                            });
                        }
                    }
                    prev_block_end = Some(node_range.end().min(content_range.end()));
                }
                SyntaxKind::Table => {
                    for row in node.children_overlapping(content_range) {
                        append_table_row_summary_node(
                            source,
                            &row,
                            suppressed,
                            content_range,
                            &mut prev_block_end,
                            &mut joined,
                        );
                    }
                }
                SyntaxKind::BlockQuote
                | SyntaxKind::FootnoteDefinition
                | SyntaxKind::List
                | SyntaxKind::ListItem
                | SyntaxKind::Document => {
                    for child in node.children_overlapping(content_range).into_iter().rev() {
                        stack.push(child);
                    }
                }
                SyntaxKind::Frontmatter
                | SyntaxKind::LinkDefinition
                | SyntaxKind::ThematicBreak
                | SyntaxKind::TableRow => {}
            }
        }

        let clean = collapse_plain_text(&joined);
        if clean.is_empty() {
            "Details".into()
        } else {
            clean
        }
    }
}

fn find_child_overlapping_line(
    tree: &crate::sum_tree::SumTree<crate::doc_tree::green::ChildSlot>,
    parent_base: usize,
    line_start: usize,
    line_end: usize,
) -> Option<(usize, &GreenNode)> {
    let rel_start = line_start.saturating_sub(parent_base);
    let (idx, prefix) = tree.partition_point(|s| s.byte_len <= rel_start);
    let slot = tree.get(idx)?;
    let child_base = parent_base + prefix.byte_len + slot.lead_gap;
    (child_base <= line_end).then_some((child_base, slot.node.as_ref()))
}

fn html_lines_for_summary(
    node: &SyntaxNode,
    range: TextRange,
) -> Option<Vec<HtmlLine>> {
    let GreenKind::HtmlBlock { lines, .. } = &node.green().kind else {
        return None;
    };
    let base = node.base();
    let first = lines.partition_point(|l| l.range.end() + base <= range.start());
    let count = lines[first..].partition_point(|l| l.range.start() + base < range.end());
    Some(
        lines[first..first + count]
            .iter()
            .map(|l| HtmlLine {
                range: l.range.offset_by(base),
                synthesized_spaces: l.synthesized_spaces,
            })
            .collect(),
    )
}

fn text_lines_for_summary(
    node: &SyntaxNode,
    range: TextRange,
) -> Option<Vec<TextLine>> {
    let lines = match &node.green().kind {
        GreenKind::Paragraph { lines, .. } => lines.as_ref(),
        GreenKind::Heading(h) => h.lines.as_ref(),
        _ => return None,
    };
    let base = node.base();
    let first = lines.partition_point(|l| l.range.end() + base <= range.start());
    let count = lines[first..].partition_point(|l| l.range.start() + base < range.end());
    Some(
        lines[first..first + count]
            .iter()
            .map(|l| TextLine {
                range: l.range.offset_by(base),
                synthesized_spaces: l.synthesized_spaces,
            })
            .collect(),
    )
}

fn append_table_row_summary_node(
    source: &dyn TextSource,
    row: &SyntaxNode,
    suppressed: &[TextRange],
    content_range: TextRange,
    prev_end: &mut Option<usize>,
    joined: &mut String,
) {
    let Some(cells) = row.table_cells() else {
        return;
    };
    let first = cells.partition_point(|c| c.range.end() <= content_range.start());
    for (rel_idx, cell) in cells[first..].iter().enumerate() {
        if cell.range.start() >= content_range.end() {
            break;
        }
        if !joined.is_empty() && !is_separator_suppressed(suppressed, *prev_end, cell.range.start())
        {
            joined.push(' ');
        }
        if let Some(inlines) = row.table_cell_inlines(first + rel_idx) {
            let ast_inlines = inlines.to_inlines();
            let mut cached_norm = None;
            append_inline_texts_for_targets(
                source,
                &[],
                &ast_inlines,
                suppressed,
                &[content_range],
                &mut cached_norm,
                std::slice::from_mut(joined),
            );
        }
        *prev_end = Some(cell.range.end().min(content_range.end()));
    }
}
