//! Container-chain resolution for a single Markdown source line.
//!
//! Resolves active block containers (blockquotes, list items, and footnote
//! definitions) on a line directly from Phase-1 block structure without
//! running inline parsing, cloning AST subtrees, or re-parsing container
//! syntax in callers.

use super::container::empty_list_item_allows_next_line_source;
use crate::ast::Block;
use crate::ast::BlockKind;
use crate::ast::ListItem;
use crate::ast::ListKind;
use crate::ast::TaskMarker;
use crate::source::TextSource;
use crate::span::TextRange;
use crate::text::advance_columns;

/// Maximum ordered list marker number accepted by CommonMark (9 digits).
const MAX_ORDERED_LIST_NUMBER: u64 = 999_999_999;

/// Resolved container chain and list context for a single source line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineContainerChain {
    /// Active block containers on this line, ordered from outermost to
    /// innermost.
    pub containers: Vec<LineContainer>,
    /// Byte offset where the leading blockquote prefix ends on this line
    /// (equals `line.start()` when no blockquote precedes list items or
    /// footnote definitions started on this line).
    pub leading_quote_end: usize,
    /// Leading indentation columns on this line after the leading blockquote
    /// prefix, measured with CommonMark 4-column tab stops and the 1-column
    /// optional blockquote separator (including remaining virtual spaces from
    /// a tab after `>`).
    pub leading_indent_cols: usize,
    /// Continuation prefix for the active blockquote chain on this line (for
    /// example `"> "` or `"  > "`), if any blockquote is active on this line.
    pub quote_continuation: Option<String>,
    /// Previous sibling list item for the innermost list item started on this
    /// line, when one exists in the same list and CommonMark 5.2 allows
    /// continuing it on this line.
    pub previous_sibling: Option<LineListItem>,
    /// Exact line prefix to continue `previous_sibling` on a new line with
    /// matching indentation (for example `"  "`, `"   "`, `">   "`, `"    "`),
    /// present whenever `previous_sibling` is `Some`.
    pub previous_sibling_continuation: Option<String>,
    /// Exact line prefix to start the next sibling of the innermost active list
    /// item on a new line (for example `"- "`, `"2. "`, `"- [ ] "`, `"> 2. "`),
    /// present whenever a list item is active in `containers`.
    pub next_list_item_prefix: Option<String>,
    /// Preceding or enclosing list items at the same blockquote depth, ordered
    /// from outermost to innermost, for computing list indent/outdent steps.
    pub indent_guides: Vec<ListIndentGuide>,
    /// True when this line is blank after its leading blockquote prefix, has
    /// non-zero `leading_indent_cols`, and matches the continuation column
    /// (`content_indent_cols`) of a preceding continuable list item at the
    /// same blockquote depth.
    ///
    /// Comparing CommonMark continuation columns against `indent_guides`
    /// keeps blank-line queries `O(depth)` with zero string allocations and
    /// treats equivalent-column whitespace (such as a tab after `10. first`)
    /// consistently with spaces.
    pub is_blank_list_continuation: bool,
    /// True when the innermost active list item directly owns a non-suppressed
    /// leaf block on this line (paragraph, heading, or link definition).
    pub owns_leaf_content: bool,
}

impl LineContainerChain {
    /// Returns the innermost container that started on this line (any
    /// blockquote marker on this line, or a list item / footnote definition
    /// whose marker starts on this line).
    pub fn innermost_started_container(&self) -> Option<&LineContainer> {
        self.containers.iter().rev().find(|c| c.started_on_line())
    }

    /// Returns the innermost list item whose marker starts on this line.
    pub fn started_list_item(&self) -> Option<&LineListItem> {
        self.containers.iter().rev().find_map(|c| match &c.kind {
            LineContainerKind::ListItem(item) if item.started_on_line => Some(item),
            _ => None,
        })
    }

    /// Returns the innermost active list item on this line (whether started on
    /// this line or continued from an earlier line).
    pub fn innermost_list_item(&self) -> Option<&LineListItem> {
        self.containers.iter().rev().find_map(|c| match &c.kind {
            LineContainerKind::ListItem(item) => Some(item),
            _ => None,
        })
    }
}

/// One active block container on a source line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineContainer {
    /// Byte offset where this container's segment starts on the queried line.
    pub line_start: usize,
    /// Byte offset where this container's marker prefix ends on the queried
    /// line.
    pub prefix_end: usize,
    /// Container kind and syntax details.
    pub kind: LineContainerKind,
}

impl LineContainer {
    /// Returns true if this container's marker appears on the queried line.
    pub fn started_on_line(&self) -> bool {
        match &self.kind {
            LineContainerKind::BlockQuote { .. } => true,
            LineContainerKind::ListItem(item) => item.started_on_line,
            LineContainerKind::FootnoteDefinition {
                started_on_line, ..
            } => *started_on_line,
        }
    }
}

/// Kind of container active on a line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineContainerKind {
    /// Blockquote with a `>` marker on this line.
    BlockQuote {
        /// Byte range of the `>` character on this line.
        marker: TextRange,
    },
    /// List item active on this line (started here or continued from above).
    ListItem(LineListItem),
    /// Footnote definition active on this line.
    FootnoteDefinition {
        /// Byte range of the `[^label]:` marker.
        marker: TextRange,
        /// True when `[^label]:` starts on this line.
        started_on_line: bool,
    },
}

/// A parsed list item resolved in the context of a line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineListItem {
    /// Byte range of the item's marker token (`-`, `*`, `+`, `1.`, `10)`).
    pub marker: TextRange,
    /// Bullet or ordered list kind for this list.
    pub kind: ListKind,
    /// Parsed GFM task checkbox on this item, if any.
    pub task: Option<TaskMarker>,
    /// True when this item's marker starts on the queried line.
    pub started_on_line: bool,
    /// True when `marker` is followed by at least one horizontal whitespace
    /// byte on its opening line.
    pub has_marker_ws: bool,
    /// True when this item owns parsed child blocks or a task checkbox on a
    /// subsequent line.
    pub has_content: bool,
    /// Starting column of the item's content area on its opening line.
    pub content_col: usize,
    /// Required continuation indentation columns relative to the enclosing
    /// container.
    pub indent_cols: usize,
    /// Visual column width of the marker plus its CommonMark effective padding
    /// (for example `2` for `- `, `3` for `1. `, `4` for `10. ` or `-   `).
    pub marker_width: usize,
}

/// Column-based indentation metrics for a preceding or enclosing list item at
/// the same blockquote depth.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ListIndentGuide {
    /// Continuation indentation columns where a sibling of the reference list
    /// item starts, relative to the enclosing blockquote prefix.
    pub item_indent_cols: usize,
    /// Continuation indentation columns where content of the reference list
    /// item starts, relative to the enclosing blockquote prefix
    /// (`item_indent_cols + marker_width`).
    pub content_indent_cols: usize,
}

/// Zero-copy view over a borrowed block slice or single top-level list item
/// chunk, with all AST ranges shifted by `base_offset`.
#[derive(Clone, Copy)]
pub(crate) enum BlockView<'a> {
    Empty,
    Blocks {
        blocks: &'a [Block],
        base_offset: usize,
    },
    SingleListItem {
        kind: ListKind,
        item: &'a ListItem,
        base_offset: usize,
    },
}

/// Lightweight copyable header of a [`ListItem`] without its child blocks,
/// allowing `O(1)` extraction from incremental chunks without cloning subtrees.
#[derive(Clone, Copy)]
pub(crate) struct ListItemHead {
    pub range: TextRange,
    pub marker: TextRange,
    pub content_col: usize,
    pub indent_cols: usize,
    pub marker_width: usize,
    pub has_marker_ws: bool,
    pub has_same_line_container: bool,
    pub task: Option<TaskMarker>,
    pub has_children: bool,
}

impl ListItemHead {
    pub(crate) fn from_shifted(
        item: &ListItem,
        base_offset: usize,
    ) -> Self {
        let task = item.task.map(|mut t| {
            t.range = t.range.offset_by(base_offset);
            t
        });
        Self {
            range: item.range.offset_by(base_offset),
            marker: item.marker.offset_by(base_offset),
            content_col: item.content_col,
            indent_cols: item.indent_cols,
            marker_width: item.marker_width,
            has_marker_ws: item.has_marker_ws,
            has_same_line_container: item.has_same_line_container,
            task,
            has_children: !item.children.is_empty(),
        }
    }
}

/// Preceding top-level list item supplied by [`crate::IncrementalParser`] when
/// a line starts a top-level list item chunk.
pub(crate) struct TopLevelPrecedingItem {
    pub kind: ListKind,
    pub head: ListItemHead,
    pub same_list: bool,
}

#[derive(Clone, Copy)]
enum RawAncestor<'a> {
    BlockQuote {
        markers: &'a [TextRange],
        base_offset: usize,
    },
    ListItem {
        marker_start: usize,
        indent_cols: usize,
    },
    FootnoteDefinition {
        marker_start: usize,
    },
}

/// Resolves the active container chain, sibling list item, continuation
/// prefixes, and indentation guides for `line` from full-document `blocks`.
///
/// # Panics
///
/// Panics if `line.end() > source.byte_len()` or if `line` endpoints are not
/// on UTF-8 character boundaries of `source`.
pub fn line_container_chain(
    source: &(impl TextSource + ?Sized),
    blocks: &[Block],
    line: TextRange,
) -> LineContainerChain {
    let view = BlockView::Blocks {
        blocks,
        base_offset: 0,
    };
    resolve_line_container_chain(&source, view, line, None, || view)
}

struct LineWalkState<'a> {
    containers: Vec<LineContainer>,
    raw_ancestors: Vec<RawAncestor<'a>>,
    ancestor_cols: usize,
    indent_guides: Vec<ListIndentGuide>,
    /// `(resolved_item, raw_head, ancestor_prefix_len)` for `previous_sibling`.
    previous_sibling: Option<(LineListItem, ListItemHead, usize)>,
    /// `(kind, raw_head, ancestor_prefix_len)` for the innermost active list
    /// item.
    innermost_list: Option<(ListKind, ListItemHead, usize)>,
    leading_quote_end: usize,
    leading_quote_marker: Option<TextRange>,
    started_list_on_line: bool,
    started_non_quote_on_line: bool,
    seg_cursor: usize,
    innermost_list_owner: bool,
    owns_leaf_content: bool,
    inside_leaf_block: bool,
}

#[allow(clippy::too_many_arguments)]
fn step_into_list_item<'a>(
    state: &mut LineWalkState<'a>,
    source: &dyn TextSource,
    line_start: usize,
    line_end: usize,
    kind: ListKind,
    item: &'a ListItem,
    base_offset: usize,
    prev_guide_head: Option<ListItemHead>,
    prev_sibling_head: Option<(ListKind, ListItemHead)>,
) -> &'a [Block] {
    let item_head = ListItemHead::from_shifted(item, base_offset);
    let started_here =
        line_start <= item_head.marker.start() && item_head.marker.start() <= line_end;
    let item_seg_start = state
        .seg_cursor
        .min(item_head.marker.start().max(line_start));
    let built = build_line_list_item(source, item_head, kind, started_here);
    let prefix_end = if started_here {
        list_item_prefix_end(source, line_end, item_head)
    } else {
        state.seg_cursor
    };
    let ancestor_len = state.raw_ancestors.len();

    if started_here {
        if !state.started_list_on_line
            && let Some(prev) = prev_guide_head
            && list_item_allows_continuation(source, prev, line_start)
        {
            state
                .indent_guides
                .push(list_indent_guide(state.ancestor_cols, prev));
        }
        state.previous_sibling = prev_sibling_head.and_then(|(prev_kind, prev_head)| {
            if !list_item_allows_continuation(source, prev_head, line_start) {
                return None;
            }
            Some((
                build_line_list_item(source, prev_head, prev_kind, false),
                prev_head,
                ancestor_len,
            ))
        });
        state.started_list_on_line = true;
        state.started_non_quote_on_line = true;
        // For a list item that nests another container on the same line
        // (`- - `, `- > `, `-   [^fn]: `), reuse that child's parsed start
        // offset instead of scanning separator whitespace.
        state.seg_cursor = match item.children.first() {
            Some(child)
                if child.range.start() + base_offset <= line_end
                    && matches!(
                        child.kind,
                        BlockKind::List { .. }
                            | BlockKind::BlockQuote { .. }
                            | BlockKind::FootnoteDefinition { .. }
                    ) =>
            {
                (child.range.start() + base_offset).max(item_head.marker.end())
            }
            _ => prefix_end,
        };
    } else if !state.started_list_on_line {
        state
            .indent_guides
            .push(list_indent_guide(state.ancestor_cols, item_head));
    }

    state.containers.push(LineContainer {
        line_start: item_seg_start,
        prefix_end,
        kind: LineContainerKind::ListItem(built),
    });
    state.innermost_list = Some((kind, item_head, ancestor_len));
    state.innermost_list_owner = true;
    state.ancestor_cols += item_head.indent_cols;
    state.raw_ancestors.push(RawAncestor::ListItem {
        marker_start: item_head.marker.start(),
        indent_cols: item_head.indent_cols,
    });
    &item.children
}

pub(crate) fn resolve_line_container_chain<'a>(
    source: &dyn TextSource,
    view: BlockView<'a>,
    line: TextRange,
    top_level_preceding: Option<&TopLevelPrecedingItem>,
    view_before_line: impl FnOnce() -> BlockView<'a>,
) -> LineContainerChain {
    let line_start = line.start();
    let line_end = strip_line_ending(source, line);

    let mut state = LineWalkState {
        containers: Vec::new(),
        raw_ancestors: Vec::new(),
        ancestor_cols: 0,
        indent_guides: Vec::new(),
        previous_sibling: None,
        innermost_list: None,
        leading_quote_end: line_start,
        leading_quote_marker: None,
        started_list_on_line: false,
        started_non_quote_on_line: false,
        seg_cursor: line_start,
        innermost_list_owner: false,
        owns_leaf_content: false,
        inside_leaf_block: false,
    };

    let (mut cur_blocks, base_offset): (&[Block], usize) = match view {
        BlockView::Empty => (&[], 0),
        BlockView::Blocks {
            blocks,
            base_offset,
        } => (blocks, base_offset),
        BlockView::SingleListItem {
            kind,
            item,
            base_offset,
        } => {
            let start = item.range.start() + base_offset;
            let end = item.range.end() + base_offset;
            if start <= line_end && end > line_start {
                let prev_guide = top_level_preceding.map(|p| p.head);
                let prev_sibling = top_level_preceding
                    .filter(|p| p.same_list)
                    .map(|p| (p.kind, p.head));
                let children = step_into_list_item(
                    &mut state,
                    source,
                    line_start,
                    line_end,
                    kind,
                    item,
                    base_offset,
                    prev_guide,
                    prev_sibling,
                );
                (children, base_offset)
            } else {
                (&[], base_offset)
            }
        }
    };

    while let Some(block_idx) = cur_blocks
        .partition_point(|b| b.range.start() + base_offset <= line_end)
        .checked_sub(1)
    {
        let block = &cur_blocks[block_idx];
        // Strict `end > line_start` ensures an empty line immediately after a
        // newline-terminated block is not treated as inside the ended block.
        if block.range.end() + base_offset <= line_start {
            break;
        }
        match &block.kind {
            BlockKind::BlockQuote {
                marker_ranges,
                children,
                ..
            } => {
                let m_idx = marker_ranges.partition_point(|m| m.start() + base_offset < line_start);
                let marker_on_line = marker_ranges
                    .get(m_idx)
                    .map(|m| m.offset_by(base_offset))
                    .filter(|m| m.start() <= line_end);
                state.innermost_list_owner = false;
                let Some(marker) = marker_on_line else {
                    break;
                };
                let prefix_end = blockquote_prefix_end(source, line_end, marker);
                let quote_line_start = state.seg_cursor.min(marker.start());
                if block.range.start() + base_offset >= line_start {
                    state.previous_sibling = None;
                }
                if !state.started_non_quote_on_line {
                    state.leading_quote_end = prefix_end;
                    state.leading_quote_marker = Some(marker);
                    state.indent_guides.clear();
                }
                state.containers.push(LineContainer {
                    line_start: quote_line_start,
                    prefix_end,
                    kind: LineContainerKind::BlockQuote { marker },
                });
                state.seg_cursor = prefix_end;
                state.ancestor_cols = 0;
                state.raw_ancestors.push(RawAncestor::BlockQuote {
                    markers: marker_ranges,
                    base_offset,
                });
                cur_blocks = children;
            }
            BlockKind::List { kind, items, .. } => {
                let Some(item_idx) = items
                    .partition_point(|it| it.range.start() + base_offset <= line_end)
                    .checked_sub(1)
                else {
                    break;
                };
                let item = &items[item_idx];
                if item.range.end() + base_offset <= line_start {
                    break;
                }
                let prev_item = if item_idx > 0 {
                    Some((
                        *kind,
                        ListItemHead::from_shifted(&items[item_idx - 1], base_offset),
                        true,
                    ))
                } else if state.raw_ancestors.is_empty()
                    && let Some(prev) = top_level_preceding
                {
                    Some((prev.kind, prev.head, prev.same_list))
                } else if let Some(prev_block) =
                    block_idx.checked_sub(1).and_then(|i| cur_blocks.get(i))
                    && let BlockKind::List {
                        kind: prev_kind,
                        items: prev_items,
                        ..
                    } = &prev_block.kind
                {
                    prev_items.last().map(|it| {
                        (
                            *prev_kind,
                            ListItemHead::from_shifted(it, base_offset),
                            false,
                        )
                    })
                } else {
                    None
                };
                let prev_guide = prev_item.map(|(_, head, _)| head);
                let prev_sibling =
                    prev_item.and_then(|(k, head, same_list)| same_list.then_some((k, head)));
                cur_blocks = step_into_list_item(
                    &mut state,
                    source,
                    line_start,
                    line_end,
                    *kind,
                    item,
                    base_offset,
                    prev_guide,
                    prev_sibling,
                );
            }
            BlockKind::FootnoteDefinition {
                marker_range,
                children,
                ..
            } => {
                let abs_marker = marker_range.offset_by(base_offset);
                let started_here = block.range.start() + base_offset >= line_start;
                if started_here {
                    state.previous_sibling = None;
                    state.started_non_quote_on_line = true;
                }
                let prefix_end = if started_here {
                    // `try_consume_footnote_def` consumes all horizontal
                    // whitespace after `[^label]:`, so any same-line child
                    // block starts at the first non-whitespace byte; otherwise
                    // the remainder of the opening line is blank.
                    match children.first() {
                        Some(first) if first.range.start() + base_offset <= line_end => {
                            (first.range.start() + base_offset).max(abs_marker.end())
                        }
                        _ => line_end,
                    }
                } else {
                    state.seg_cursor
                };
                state.containers.push(LineContainer {
                    line_start: state.seg_cursor.min(abs_marker.start().max(line_start)),
                    prefix_end,
                    kind: LineContainerKind::FootnoteDefinition {
                        marker: abs_marker,
                        started_on_line: started_here,
                    },
                });
                if started_here {
                    state.seg_cursor = prefix_end;
                }
                state.innermost_list_owner = false;
                state.ancestor_cols += 4;
                state.raw_ancestors.push(RawAncestor::FootnoteDefinition {
                    marker_start: abs_marker.start(),
                });
                cur_blocks = children;
            }
            BlockKind::Paragraph { .. }
            | BlockKind::Heading { .. }
            | BlockKind::LinkDefinition(_) => {
                state.owns_leaf_content = state.innermost_list_owner;
                state.inside_leaf_block = true;
                break;
            }
            BlockKind::Frontmatter { .. }
            | BlockKind::CodeBlock { .. }
            | BlockKind::HtmlBlock { .. }
            | BlockKind::Table { .. }
            | BlockKind::ThematicBreak { .. } => {
                state.owns_leaf_content = false;
                state.inside_leaf_block = true;
                break;
            }
        }
    }

    let quote_continuation =
        build_quote_continuation(source, line_start, &state.containers, &state.raw_ancestors);

    let (leading_indent_cols, blank_after_quote) = compute_leading_indent_cols(
        source,
        line_start,
        line_end,
        state.leading_quote_end,
        state.leading_quote_marker,
    );

    let line_is_blank_after_quote =
        !state.started_non_quote_on_line && !state.inside_leaf_block && blank_after_quote;
    if line_is_blank_after_quote && line_start > 0 {
        let active_quote_depth = state
            .containers
            .iter()
            .filter(|c| matches!(c.kind, LineContainerKind::BlockQuote { .. }))
            .count();
        let before = view_before_line();
        let blank_guides =
            find_blank_line_guides(source, before, line_start, line_end, active_quote_depth);
        if !blank_guides.is_empty() {
            state.indent_guides = blank_guides;
        }
    }
    let is_blank_list_continuation = line_is_blank_after_quote
        && leading_indent_cols > 0
        && state
            .indent_guides
            .iter()
            .any(|guide| guide.content_indent_cols == leading_indent_cols);

    let (previous_sibling, previous_sibling_continuation) = match state.previous_sibling {
        Some((sibling, head, ancestor_len)) => {
            let prefix =
                build_item_continuation_prefix(source, &state.raw_ancestors[..ancestor_len], head);
            (Some(sibling), Some(prefix.continuation_indent))
        }
        None => (None, None),
    };
    let next_list_item_prefix = state.innermost_list.map(|(kind, head, ancestor_len)| {
        let mut prefix =
            build_item_continuation_prefix(source, &state.raw_ancestors[..ancestor_len], head)
                .before_marker;
        if let Some(next_marker) = next_list_marker(source, head.marker, kind, head.task.is_some())
        {
            prefix.push_str(&next_marker);
        }
        prefix
    });

    LineContainerChain {
        containers: state.containers,
        leading_quote_end: state.leading_quote_end,
        leading_indent_cols,
        quote_continuation,
        previous_sibling,
        previous_sibling_continuation,
        next_list_item_prefix,
        indent_guides: state.indent_guides,
        is_blank_list_continuation,
        owns_leaf_content: state.owns_leaf_content,
    }
}

fn list_item_allows_continuation(
    source: &dyn TextSource,
    item: ListItemHead,
    line_start: usize,
) -> bool {
    item.has_children
        || item.task.is_some()
        || empty_list_item_allows_next_line_source(source, item.range, line_start)
}

/// Collects `ListIndentGuide` entries for preceding continuable list items at
/// `active_quote_depth` in `O(depth)` with zero string allocations.
fn find_blank_line_guides(
    source: &dyn TextSource,
    view: BlockView<'_>,
    line_start: usize,
    line_end: usize,
    active_quote_depth: usize,
) -> Vec<ListIndentGuide> {
    let mut guides = Vec::new();
    let mut quote_depth = 0usize;
    let mut ancestor_cols = 0usize;

    let (mut blocks, base_offset): (&[Block], usize) = match view {
        BlockView::Empty => return guides,
        BlockView::Blocks {
            blocks,
            base_offset,
        } => (blocks, base_offset),
        BlockView::SingleListItem {
            item, base_offset, ..
        } => {
            if item.range.start() + base_offset >= line_start {
                return guides;
            }
            if !record_blank_line_item_guide(
                source,
                ListItemHead::from_shifted(item, base_offset),
                line_start,
                quote_depth == active_quote_depth,
                &mut ancestor_cols,
                &mut guides,
            ) {
                return guides;
            }
            (&item.children, base_offset)
        }
    };

    while let Some(block_idx) = blocks
        .partition_point(|b| b.range.start() + base_offset < line_start)
        .checked_sub(1)
    {
        let block = &blocks[block_idx];
        match &block.kind {
            BlockKind::List { items, .. } => {
                let Some(item_idx) = items
                    .partition_point(|it| it.range.start() + base_offset < line_start)
                    .checked_sub(1)
                else {
                    break;
                };
                let item = &items[item_idx];
                if !record_blank_line_item_guide(
                    source,
                    ListItemHead::from_shifted(item, base_offset),
                    line_start,
                    quote_depth == active_quote_depth,
                    &mut ancestor_cols,
                    &mut guides,
                ) {
                    break;
                }
                blocks = &item.children;
            }
            BlockKind::BlockQuote {
                marker_ranges,
                children,
                ..
            } => {
                let m_idx = marker_ranges.partition_point(|m| m.start() + base_offset < line_start);
                let active_on_line = marker_ranges
                    .get(m_idx)
                    .is_some_and(|m| m.start() + base_offset <= line_end);
                if !active_on_line {
                    break;
                }
                quote_depth += 1;
                ancestor_cols = 0;
                blocks = children;
            }
            BlockKind::FootnoteDefinition { children, .. } => {
                ancestor_cols += 4;
                blocks = children;
            }
            _ => break,
        }
    }

    guides
}

fn record_blank_line_item_guide(
    source: &dyn TextSource,
    item_head: ListItemHead,
    line_start: usize,
    record_guide: bool,
    ancestor_cols: &mut usize,
    guides: &mut Vec<ListIndentGuide>,
) -> bool {
    if !list_item_allows_continuation(source, item_head, line_start) {
        return false;
    }
    if record_guide {
        guides.push(list_indent_guide(*ancestor_cols, item_head));
    }
    *ancestor_cols += item_head.indent_cols;
    true
}

struct ItemContinuationPrefix {
    before_marker: String,
    continuation_indent: String,
}

fn has_same_line_non_quote_ancestor(
    ancestors: &[RawAncestor<'_>],
    line_start: usize,
    stop_offset: usize,
) -> bool {
    ancestors.iter().any(|ancestor| match *ancestor {
        RawAncestor::ListItem {
            marker_start: outer_start,
            ..
        }
        | RawAncestor::FootnoteDefinition {
            marker_start: outer_start,
        } => outer_start >= line_start && outer_start < stop_offset,
        RawAncestor::BlockQuote { .. } => false,
    })
}

/// Computes continuation-line indent guide columns for `item` from the
/// accumulated `ancestor_cols` relative to the innermost enclosing blockquote
/// and parser-emitted item metrics (`indent_cols` and `marker_width`).
fn list_indent_guide(
    ancestor_cols: usize,
    item: ListItemHead,
) -> ListIndentGuide {
    ListIndentGuide {
        item_indent_cols: ancestor_cols + item.indent_cols.saturating_sub(item.marker_width),
        content_indent_cols: ancestor_cols + item.indent_cols,
    }
}

/// Measures leading indentation columns on `line` after its leading blockquote
/// prefix in a single pass using CommonMark 4-column tab stops and the
/// 1-column optional blockquote separator (preserving remaining virtual spaces
/// from a tab after `>`), and reports whether `leading_quote_end..line_end` is
/// blank.
fn compute_leading_indent_cols(
    source: &dyn TextSource,
    line_start: usize,
    line_end: usize,
    leading_quote_end: usize,
    leading_quote_marker: Option<TextRange>,
) -> (usize, bool) {
    let (mut col, quote_sep_col) = match leading_quote_marker {
        Some(marker) => {
            let before_gt = source.slice_range(TextRange::new(line_start, marker.end()));
            let after_gt_col = advance_columns(0, &before_gt);
            if marker.end() < leading_quote_end {
                let sep_col = match source.byte_at(marker.end()) {
                    Some(b'\t') => (after_gt_col / 4 + 1) * 4,
                    Some(b' ') => after_gt_col + 1,
                    _ => after_gt_col,
                };
                (sep_col, after_gt_col + 1)
            } else {
                (after_gt_col, after_gt_col)
            }
        }
        None => (0, 0),
    };

    let mut pos = leading_quote_end;
    while pos < line_end {
        match source.byte_at(pos) {
            Some(b' ') => col += 1,
            Some(b'\t') => col = (col / 4 + 1) * 4,
            _ => break,
        }
        pos += 1;
    }

    (col.saturating_sub(quote_sep_col), pos == line_end)
}

/// Computes the continuation prefixes for `item` from its parser-emitted
/// metrics and enclosing ancestor chain without scanning arbitrarily long
/// opening lines.
fn build_item_continuation_prefix(
    source: &dyn TextSource,
    raw_ancestors: &[RawAncestor<'_>],
    item: ListItemHead,
) -> ItemContinuationPrefix {
    let before_marker = if !item.has_same_line_container {
        // No outer list item or footnote definition started on this item's
        // opening line, so everything before `item.marker` on that line is
        // pure indentation and enclosing blockquote markers (bounded by
        // `O(depth)` bytes).
        let marker_start = item.marker.start();
        let marker_line_start = line_start_at(source, marker_start);
        source
            .slice_range(TextRange::new(marker_line_start, marker_start))
            .into_owned()
    } else {
        // An outer list item or footnote definition started on the same line
        // as `item.marker` (for example `[^long-label]: >\t- first`), so
        // reconstruct the continuation prefix purely from the ancestor chain
        // and parser-emitted metrics without scanning the opening line.
        let mut out = String::new();
        push_ancestor_continuation_prefix(
            &mut out,
            raw_ancestors,
            FinalQuoteSeparator::BeforeMarker { item },
        );
        out
    };

    let mut continuation_indent = before_marker.clone();
    // CommonMark consumes one optional space after `>` as part of the
    // blockquote marker. Add that separator space so the following list
    // continuation spaces keep their full required indentation.
    if continuation_indent.ends_with('>') {
        continuation_indent.push(' ');
    }
    for _ in 0..item.marker_width {
        continuation_indent.push(' ');
    }

    ItemContinuationPrefix {
        before_marker,
        continuation_indent,
    }
}

fn build_line_list_item(
    source: &dyn TextSource,
    item: ListItemHead,
    kind: ListKind,
    started_on_line: bool,
) -> LineListItem {
    // A checkbox-only paragraph on a later line (`-\n  [ ]`) is stripped from
    // `item.children` when extracting `item.task`, so treat any later-line
    // task checkbox as owned content too. On the opening line, at most 4
    // horizontal whitespace bytes can separate a marker from a paragraph
    // checkbox (5 or more columns open an indented code block).
    let has_later_line_task = !item.has_children
        && item.task.is_some_and(|task| {
            !item.has_marker_ws
                || task.range.start() > item.marker.end() + 4
                || source
                    .slice_range(TextRange::new(item.marker.end(), task.range.start()))
                    .bytes()
                    .any(|b| matches!(b, b'\n' | b'\r'))
        });

    LineListItem {
        marker: item.marker,
        kind,
        task: item.task,
        started_on_line,
        has_marker_ws: item.has_marker_ws,
        has_content: item.has_children || has_later_line_task,
        content_col: item.content_col,
        indent_cols: item.indent_cols,
        marker_width: item.marker_width,
    }
}

enum FinalQuoteSeparator {
    /// Emit a single space after the final `>` when continuing a blockquote.
    Space,
    /// Emit spaces matching the visual column width between the final `>` and
    /// `item.marker` using parser-emitted metrics.
    BeforeMarker { item: ListItemHead },
}

fn push_ancestor_continuation_prefix(
    out: &mut String,
    ancestors: &[RawAncestor<'_>],
    final_quote_sep: FinalQuoteSeparator,
) {
    for (idx, ancestor) in ancestors.iter().enumerate() {
        let is_last = idx + 1 == ancestors.len();
        match *ancestor {
            RawAncestor::BlockQuote {
                markers,
                base_offset,
            } => {
                out.push('>');
                if is_last {
                    match final_quote_sep {
                        FinalQuoteSeparator::Space => out.push(' '),
                        FinalQuoteSeparator::BeforeMarker { item } => {
                            let marker_start = item.marker.start();
                            let q_idx =
                                markers.partition_point(|m| m.start() + base_offset < marker_start);
                            if let Some(q_marker) = q_idx
                                .checked_sub(1)
                                .map(|i| markers[i].offset_by(base_offset))
                            {
                                // A list item cannot lazily continue a
                                // blockquote, so the last `>` before
                                // `item.marker` is on `item`'s opening line
                                // and only horizontal whitespace can appear
                                // between `q_marker.end()` and `marker_start`.
                                // `try_consume_blockquote` consumes 1 column
                                // when whitespace follows `>`, and
                                // `try_consume_list_marker` records the
                                // remaining visual columns as
                                // `indent_cols - marker_width`.
                                let has_sep = q_marker.end() < marker_start;
                                let gap_cols = usize::from(has_sep)
                                    + item.indent_cols.saturating_sub(item.marker_width);
                                for _ in 0..gap_cols {
                                    out.push(' ');
                                }
                            } else {
                                out.push(' ');
                            }
                        }
                    }
                } else {
                    // Emit the optional space after `>` so a following
                    // container's continuation spaces are not consumed as the
                    // blockquote's own optional space.
                    out.push(' ');
                }
            }
            RawAncestor::ListItem { indent_cols, .. } => {
                for _ in 0..indent_cols {
                    out.push(' ');
                }
            }
            RawAncestor::FootnoteDefinition { .. } => {
                out.push_str("    ");
            }
        }
    }
}

fn next_list_marker(
    source: &dyn TextSource,
    marker: TextRange,
    kind: ListKind,
    is_task: bool,
) -> Option<String> {
    if marker.is_empty() || marker.end() > source.byte_len() {
        return None;
    }
    let ws_char = if source.byte_at(marker.end()) == Some(b'\t') {
        '\t'
    } else {
        ' '
    };
    let mut next = match kind {
        ListKind::Bullet { marker } => format!("{}{ws_char}", marker as char),
        ListKind::Ordered { delimiter, .. } => {
            let marker_text = source.slice_range(marker);
            let digits = marker_text.strip_suffix(delimiter as char)?;
            let num: u64 = digits.parse().ok()?;
            let next_num = num.saturating_add(1).min(MAX_ORDERED_LIST_NUMBER);
            format!("{next_num}{}{ws_char}", delimiter as char)
        }
    };
    if is_task {
        next.push_str("[ ] ");
    }
    Some(next)
}

fn build_quote_continuation(
    source: &dyn TextSource,
    line_start: usize,
    containers: &[LineContainer],
    raw_ancestors: &[RawAncestor<'_>],
) -> Option<String> {
    let idx = containers
        .iter()
        .rposition(|c| matches!(c.kind, LineContainerKind::BlockQuote { .. }))?;
    let last = &containers[idx];
    let ancestors = &raw_ancestors[..=idx];
    if !has_same_line_non_quote_ancestor(ancestors, line_start, last.prefix_end) {
        let mut out = source
            .slice_range(TextRange::new(line_start, last.prefix_end))
            .into_owned();
        if !out.ends_with([' ', '\t']) {
            out.push(' ');
        }
        return Some(out);
    }

    let mut out = String::new();
    push_ancestor_continuation_prefix(&mut out, ancestors, FinalQuoteSeparator::Space);
    Some(out)
}

fn blockquote_prefix_end(
    source: &dyn TextSource,
    line_end: usize,
    marker: TextRange,
) -> usize {
    let after = marker.end();
    if after < line_end && matches!(source.byte_at(after), Some(b' ' | b'\t')) {
        after + 1
    } else {
        after
    }
}

fn list_item_prefix_end(
    source: &dyn TextSource,
    line_end: usize,
    item: ListItemHead,
) -> usize {
    if let Some(task) = item.task
        && task.range.end() <= line_end
    {
        let after_task = task.range.end();
        if after_task < line_end && matches!(source.byte_at(after_task), Some(b' ' | b'\t')) {
            return after_task + 1;
        }
        return after_task;
    }
    let after_marker = item.marker.end();
    if after_marker < line_end && matches!(source.byte_at(after_marker), Some(b' ' | b'\t')) {
        after_marker + 1
    } else {
        after_marker
    }
}

fn strip_line_ending(
    source: &dyn TextSource,
    line: TextRange,
) -> usize {
    let mut end = line.end().min(source.byte_len());
    while end > line.start() && matches!(source.byte_at(end - 1), Some(b'\n' | b'\r')) {
        end -= 1;
    }
    end
}

fn line_start_at(
    source: &dyn TextSource,
    offset: usize,
) -> usize {
    let mut start = offset.min(source.byte_len());
    while start > 0 {
        start -= 1;
        if matches!(source.byte_at(start), Some(b'\n' | b'\r')) {
            start += 1;
            break;
        }
    }
    start
}
