//! Container-chain resolution for a single Markdown source line.
//!
//! Resolves active block containers (blockquotes, list items, and footnote
//! definitions) on a line directly from Phase-1 block structure without
//! running inline parsing, cloning AST subtrees, or re-parsing container
//! syntax in callers.

use std::sync::Arc;

use super::container::empty_list_item_allows_next_line_source;
use super::container::parse_task_marker;
use crate::ast::Block;
use crate::ast::BlockKind;
use crate::ast::HeadingStyle;
use crate::ast::ListItem;
use crate::ast::ListKind;
use crate::ast::TaskMarker;
use crate::doc_tree::SyntaxKind;
use crate::doc_tree::SyntaxNode;
use crate::doc_tree::green::GreenKind;
use crate::doc_tree::green::GreenNode;
use crate::options::Options;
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
    /// Continuation and blank-line prefixes placed before the innermost active
    /// list item's marker on subsequent lines (for example `""`/`""`,
    /// `"  "`/`""`, `"> "`/`">"`, `"  > "`/`"  >"`, or `"    "`/`""` for a
    /// same-line footnote), present whenever a list item is active in
    /// `containers`.
    pub list_item_container_prefix: Option<ListContainerPrefix>,
    /// Exact line prefix to start the next sibling of the innermost active list
    /// item on a new line (for example `"- "`, `"1. "`, `"3. "`, `"- [ ] "`,
    /// `"> 1. "`), present whenever a list item is active in `containers`.
    ///
    /// Ordered lists repeat the `1.` / `1)` (or zero-padded `01.`) auto-number
    /// marker when the list uses auto-numbering (including single-item lists
    /// starting at `1`), and increment the current item's number otherwise.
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
    /// Empty list item marker on this line that did not open a `ListItem`
    /// because it follows a paragraph (CommonMark 5.2 forbids empty items and
    /// ordered items starting at `!= 1` from interrupting a paragraph, and a
    /// lone `-` line becomes a Setext heading underline until text is added).
    pub pending_empty_list_item: Option<PendingEmptyListItem>,
    /// True when the started or pending list item on this line immediately
    /// follows a `Paragraph` in the same container with no intervening blank
    /// line, so CommonMark 5.2 paragraph-interruption rules apply (ordered
    /// lists must start at `1`, and empty items cannot interrupt).
    pub interrupts_paragraph: bool,
}

/// Continuation and blank-line prefixes for lines inside a list item's
/// enclosing container chain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListContainerPrefix {
    /// Prefix for non-blank continuation lines at the list marker's container
    /// level, including the optional separating space after a trailing `>` so
    /// subsequent indentation is not consumed as the blockquote separator.
    pub continuation: String,
    /// Prefix for blank lines inside the same enclosing blockquote chain
    /// (empty when no blockquote encloses the list item).
    pub blank: String,
}

/// An empty list item marker on a paragraph continuation or Setext underline
/// line that CommonMark prevented from opening a `ListItem`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingEmptyListItem {
    /// Byte range of the item's marker token (`-`, `*`, `+`, `1.`, `10)`).
    pub marker: TextRange,
    /// Bullet or ordered list kind for this marker.
    pub kind: ListKind,
    /// Byte offset where the marker prefix (including one optional separating
    /// space/tab and any empty task checkbox + optional space/tab) ends on
    /// this line.
    pub prefix_end: usize,
    /// Continuation and blank-line prefixes for lines placed at this marker's
    /// container level.
    pub container_prefix: ListContainerPrefix,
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

/// Numbering style for continuing an ordered list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OrderedAutoNumber {
    /// Increment the current item's marker number.
    Increment,
    /// Repeat the auto-number marker (for example `1.`, `1)`, or `01.`).
    ///
    /// When the current item already has number `1`, its own marker is reused.
    /// Otherwise (on item 0 of a custom-start auto-numbered list such as
    /// `10. a\n01. b`), `fallback_marker` supplies item 1's marker span.
    RepeatOne { fallback_marker: Option<TextRange> },
}

impl OrderedAutoNumber {
    pub(crate) const fn is_repeat_one(self) -> bool {
        matches!(self, Self::RepeatOne { .. })
    }
}

/// Decides whether an ordered list uses repeated `1.` / `1)` auto-numbering.
///
/// Single-item lists starting at `1` assume auto-numbering. Multi-item lists
/// use auto-numbering when every item after the first has number `1`, except a
/// two-item list starting at `0` (`0.`, `1.`), which is treated as sequential.
pub(crate) fn ordered_list_uses_auto_number(
    start: u64,
    item_count: usize,
    all_after_first_are_one: impl FnOnce() -> bool,
) -> bool {
    if item_count == 0 {
        return false;
    }
    if item_count == 1 {
        return start == 1;
    }
    if item_count == 2 && start == 0 {
        return false;
    }
    all_after_first_are_one()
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
        auto_number: OrderedAutoNumber,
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

    pub(crate) fn from_syntax_node(node: &SyntaxNode) -> Self {
        let GreenKind::ListItem(item) = &node.green().kind else {
            panic!("expected ListItem SyntaxNode");
        };
        let base = node.base();
        let task = item.task.map(|mut t| {
            t.range = t.range.offset_by(base);
            t
        });
        Self {
            range: node.range(),
            marker: item.marker.offset_by(base),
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

#[derive(Clone)]
enum RawAncestor<'a> {
    BlockQuote {
        markers: &'a [TextRange],
        base_offset: usize,
    },
    BlockQuoteGreen {
        green: Arc<GreenNode>,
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

impl<'a> RawAncestor<'a> {
    fn blockquote_markers(&self) -> Option<(&[TextRange], usize)> {
        match self {
            Self::BlockQuote {
                markers,
                base_offset,
            } => Some((markers, *base_offset)),
            Self::BlockQuoteGreen { green, base_offset } => match &green.kind {
                GreenKind::BlockQuote { marker_ranges, .. } => Some((marker_ranges, *base_offset)),
                _ => None,
            },
            _ => None,
        }
    }
}

/// Resolves the active container chain, sibling list item, continuation
/// prefixes, and indentation guides for `line` from full-document `blocks`
/// using `Options::extended()`.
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
    line_container_chain_with_options(source, blocks, line, Options::extended())
}

/// Resolves the active container chain, sibling list item, continuation
/// prefixes, and indentation guides for `line` from full-document `blocks`
/// using the given parser `options`.
///
/// # Panics
///
/// Panics if `line.end() > source.byte_len()` or if `line` endpoints are not
/// on UTF-8 character boundaries of `source`.
pub fn line_container_chain_with_options(
    source: &(impl TextSource + ?Sized),
    blocks: &[Block],
    line: TextRange,
    options: Options,
) -> LineContainerChain {
    let view = BlockView::Blocks {
        blocks,
        base_offset: 0,
    };
    resolve_line_container_chain(&source, view, line, options, None, || view)
}

#[derive(Clone, Copy)]
struct InnermostList {
    kind: ListKind,
    head: ListItemHead,
    ancestor_len: usize,
    auto_number: OrderedAutoNumber,
}

struct LineWalkState<'a> {
    containers: Vec<LineContainer>,
    raw_ancestors: Vec<RawAncestor<'a>>,
    ancestor_cols: usize,
    indent_guides: Vec<ListIndentGuide>,
    /// `(resolved_item, raw_head, ancestor_prefix_len)` for `previous_sibling`.
    previous_sibling: Option<(LineListItem, ListItemHead, usize)>,
    /// Active innermost list item and its numbering mode.
    innermost_list: Option<InnermostList>,
    leading_quote_end: usize,
    leading_quote_marker: Option<TextRange>,
    started_list_on_line: bool,
    started_non_quote_on_line: bool,
    seg_cursor: usize,
    innermost_list_owner: bool,
    owns_leaf_content: bool,
    inside_leaf_block: bool,
    inside_paragraph: bool,
    started_list_interrupts_paragraph: bool,
    check_root_preceding_paragraph: bool,
}

#[allow(clippy::too_many_arguments)]
fn step_into_list_item_head<'a>(
    state: &mut LineWalkState<'a>,
    source: &dyn TextSource,
    line_start: usize,
    line_end: usize,
    kind: ListKind,
    item_head: ListItemHead,
    first_child_container_start: Option<usize>,
    prev_guide_head: Option<ListItemHead>,
    prev_sibling_head: Option<(ListKind, ListItemHead)>,
    auto_number: OrderedAutoNumber,
) {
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
        state.seg_cursor = match first_child_container_start {
            Some(start) => start.max(item_head.marker.end()),
            None => prefix_end,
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
    state.innermost_list = Some(InnermostList {
        kind,
        head: item_head,
        ancestor_len,
        auto_number,
    });
    state.innermost_list_owner = true;
    state.ancestor_cols += item_head.indent_cols;
    state.raw_ancestors.push(RawAncestor::ListItem {
        marker_start: item_head.marker.start(),
        indent_cols: item_head.indent_cols,
    });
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
    auto_number: OrderedAutoNumber,
) -> &'a [Block] {
    let item_head = ListItemHead::from_shifted(item, base_offset);
    let first_child_container_start = item.children.first().and_then(|child| {
        (child.range.start() + base_offset <= line_end
            && matches!(
                child.kind,
                BlockKind::List { .. }
                    | BlockKind::BlockQuote { .. }
                    | BlockKind::FootnoteDefinition { .. }
            ))
        .then_some(child.range.start() + base_offset)
    });
    step_into_list_item_head(
        state,
        source,
        line_start,
        line_end,
        kind,
        item_head,
        first_child_container_start,
        prev_guide_head,
        prev_sibling_head,
        auto_number,
    );
    &item.children
}

/// Resolves [`LineContainerChain`] directly over a persistent [`SyntaxNode`]
/// tree in `O(log N * depth)` without cloning AST blocks or parsing inlines.
pub(crate) fn resolve_tree_line_container_chain(
    root: &SyntaxNode,
    line: TextRange,
) -> LineContainerChain {
    let source = root.ctx().source.as_ref();
    let options = root.ctx().options;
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
        inside_paragraph: false,
        started_list_interrupts_paragraph: false,
        check_root_preceding_paragraph: false,
    };

    let mut cur = root.clone();
    while let Some(node) = cur.last_child_starting_at_or_before(line_end) {
        if node.range().end() <= line_start {
            break;
        }
        let base = node.base();
        match &node.green().kind {
            GreenKind::BlockQuote { marker_ranges, .. } => {
                let m_idx = marker_ranges.partition_point(|m| m.start() + base < line_start);
                let marker_on_line = marker_ranges
                    .get(m_idx)
                    .map(|m| m.offset_by(base))
                    .filter(|m| m.start() <= line_end);
                state.innermost_list_owner = false;
                let Some(marker) = marker_on_line else {
                    break;
                };
                let prefix_end = blockquote_prefix_end(source, line_end, marker);
                let quote_line_start = state.seg_cursor.min(marker.start());
                if node.range().start() >= line_start {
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
                state.raw_ancestors.push(RawAncestor::BlockQuoteGreen {
                    green: Arc::clone(node.green()),
                    base_offset: base,
                });
                cur = node;
            }
            GreenKind::List {
                kind,
                auto_numbered,
                ..
            } => {
                let Some(item_node) = node.last_child_starting_at_or_before(line_end) else {
                    break;
                };
                if item_node.range().end() <= line_start {
                    break;
                }
                let item_head = ListItemHead::from_syntax_node(&item_node);
                let started_here =
                    line_start <= item_head.marker.start() && item_head.marker.start() <= line_end;
                if started_here {
                    state.started_list_interrupts_paragraph = false;
                    if item_node.index_in_parent() == Some(0)
                        && let Some(prev_block) = node.prev_sibling()
                    {
                        state.started_list_interrupts_paragraph = prev_block.kind()
                            == SyntaxKind::Paragraph
                            && empty_list_item_allows_next_line_source(
                                source,
                                prev_block.range(),
                                line_start,
                            );
                    }
                }
                let prev_item = if let Some(prev_item_node) = item_node.prev_sibling() {
                    Some((*kind, ListItemHead::from_syntax_node(&prev_item_node), true))
                } else if let Some(prev_block) = node.prev_sibling()
                    && let GreenKind::List {
                        kind: prev_kind,
                        items: prev_items,
                        ..
                    } = &prev_block.green().kind
                    && !prev_items.is_empty()
                {
                    prev_block
                        .child(prev_items.len() - 1)
                        .map(|it| (*prev_kind, ListItemHead::from_syntax_node(&it), false))
                } else {
                    None
                };
                let prev_guide = prev_item.map(|(_, head, _)| head);
                let prev_sibling =
                    prev_item.and_then(|(k, head, same_list)| same_list.then_some((k, head)));
                let auto_number = match *kind {
                    ListKind::Ordered { start, .. } if *auto_numbered => {
                        let fallback_marker = (start != 1)
                            .then(|| {
                                node.child(1)
                                    .and_then(|it| it.list_item_info().map(|info| info.marker))
                            })
                            .flatten();
                        OrderedAutoNumber::RepeatOne { fallback_marker }
                    }
                    _ => OrderedAutoNumber::Increment,
                };
                let first_child_container_start = item_node.child(0).and_then(|child| {
                    (child.range().start() <= line_end
                        && matches!(
                            child.kind(),
                            SyntaxKind::List
                                | SyntaxKind::BlockQuote
                                | SyntaxKind::FootnoteDefinition
                        ))
                    .then_some(child.range().start())
                });
                step_into_list_item_head(
                    &mut state,
                    source,
                    line_start,
                    line_end,
                    *kind,
                    item_head,
                    first_child_container_start,
                    prev_guide,
                    prev_sibling,
                    auto_number,
                );
                cur = item_node;
            }
            GreenKind::FootnoteDefinition(fd) => {
                let abs_marker = fd.marker_range.offset_by(base);
                let started_here = node.range().start() >= line_start;
                if started_here {
                    state.previous_sibling = None;
                    state.started_non_quote_on_line = true;
                }
                let prefix_end = if started_here {
                    match node.child(0) {
                        Some(first) if first.range().start() <= line_end => {
                            first.range().start().max(abs_marker.end())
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
                cur = node;
            }
            GreenKind::Paragraph { .. } => {
                state.owns_leaf_content = state.innermost_list_owner;
                state.inside_leaf_block = true;
                state.inside_paragraph = true;
                break;
            }
            GreenKind::Heading(h) if h.style == HeadingStyle::Setext => {
                state.owns_leaf_content = state.innermost_list_owner;
                state.inside_leaf_block = true;
                state.inside_paragraph = true;
                break;
            }
            GreenKind::Heading(_) | GreenKind::LinkDefinition(_) => {
                state.owns_leaf_content = state.innermost_list_owner;
                state.inside_leaf_block = true;
                break;
            }
            GreenKind::Frontmatter(_)
            | GreenKind::CodeBlock(_)
            | GreenKind::HtmlBlock { .. }
            | GreenKind::Table(_)
            | GreenKind::ThematicBreak { .. }
            | GreenKind::Document { .. }
            | GreenKind::ListItem(_)
            | GreenKind::TableRow { .. } => {
                state.owns_leaf_content = false;
                state.inside_leaf_block = true;
                break;
            }
        }
    }

    finalize_line_container_chain(
        source,
        options,
        line_start,
        line_end,
        state,
        |active_quote_depth| {
            find_tree_blank_line_guides(source, root, line_start, line_end, active_quote_depth)
        },
        || false,
    )
}

fn find_tree_blank_line_guides(
    source: &dyn TextSource,
    root: &SyntaxNode,
    line_start: usize,
    line_end: usize,
    active_quote_depth: usize,
) -> Vec<ListIndentGuide> {
    let mut guides = Vec::new();
    let mut quote_depth = 0usize;
    let mut ancestor_cols = 0usize;
    let mut cur = root.clone();

    while let Some(node) = cur.last_child_starting_before(line_start) {
        let base = node.base();
        match &node.green().kind {
            GreenKind::List { .. } => {
                let Some(item_node) = node.last_child_starting_before(line_start) else {
                    break;
                };
                if !record_blank_line_item_guide(
                    source,
                    ListItemHead::from_syntax_node(&item_node),
                    line_start,
                    quote_depth == active_quote_depth,
                    &mut ancestor_cols,
                    &mut guides,
                ) {
                    break;
                }
                cur = item_node;
            }
            GreenKind::BlockQuote { marker_ranges, .. } => {
                let m_idx = marker_ranges.partition_point(|m| m.start() + base < line_start);
                let active_on_line = marker_ranges
                    .get(m_idx)
                    .is_some_and(|m| m.start() + base <= line_end);
                if !active_on_line {
                    break;
                }
                quote_depth += 1;
                ancestor_cols = 0;
                cur = node;
            }
            GreenKind::FootnoteDefinition(_) => {
                ancestor_cols += 4;
                cur = node;
            }
            _ => break,
        }
    }

    guides
}

fn finalize_line_container_chain<'a>(
    source: &dyn TextSource,
    options: Options,
    line_start: usize,
    line_end: usize,
    mut state: LineWalkState<'a>,
    blank_guides_fn: impl FnOnce(usize) -> Vec<ListIndentGuide>,
    root_precedes_paragraph_fn: impl FnOnce() -> bool,
) -> LineContainerChain {
    let quote_continuation =
        build_quote_continuation(source, line_start, &state.containers, &state.raw_ancestors);

    let (leading_indent_cols, first_non_ws) = compute_leading_indent_cols(
        source,
        line_start,
        line_end,
        state.leading_quote_end,
        state.leading_quote_marker,
    );
    let blank_after_quote = first_non_ws == line_end;

    let line_is_blank_after_quote =
        !state.started_non_quote_on_line && !state.inside_leaf_block && blank_after_quote;
    if line_is_blank_after_quote && line_start > 0 {
        let active_quote_depth = state
            .containers
            .iter()
            .filter(|c| matches!(c.kind, LineContainerKind::BlockQuote { .. }))
            .count();
        let blank_guides = blank_guides_fn(active_quote_depth);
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
    let (list_item_container_prefix, next_list_item_prefix) = match state.innermost_list {
        Some(innermost) => {
            let before_marker = build_item_continuation_prefix(
                source,
                &state.raw_ancestors[..innermost.ancestor_len],
                innermost.head,
            )
            .before_marker;
            let container_prefix = build_list_container_prefix(&before_marker);
            let mut next = before_marker;
            if let Some(next_marker) = next_list_marker(
                source,
                innermost.head.marker,
                innermost.kind,
                innermost.head.task.is_some(),
                innermost.auto_number,
            ) {
                next.push_str(&next_marker);
            }
            (Some(container_prefix), Some(next))
        }
        None => (None, None),
    };

    let pending_empty_list_item =
        if state.inside_paragraph && !state.started_non_quote_on_line && !blank_after_quote {
            detect_pending_empty_list_item(
                source,
                line_start,
                first_non_ws,
                line_end,
                leading_indent_cols,
                state.ancestor_cols,
                state.raw_ancestors.len(),
                options,
            )
        } else {
            None
        };

    let interrupts_paragraph = pending_empty_list_item.is_some()
        || state.started_list_interrupts_paragraph
        || (state.check_root_preceding_paragraph && line_start > 0 && root_precedes_paragraph_fn());

    LineContainerChain {
        containers: state.containers,
        leading_quote_end: state.leading_quote_end,
        leading_indent_cols,
        quote_continuation,
        previous_sibling,
        previous_sibling_continuation,
        list_item_container_prefix,
        next_list_item_prefix,
        indent_guides: state.indent_guides,
        is_blank_list_continuation,
        owns_leaf_content: state.owns_leaf_content,
        pending_empty_list_item,
        interrupts_paragraph,
    }
}

pub(crate) fn resolve_line_container_chain<'a>(
    source: &dyn TextSource,
    view: BlockView<'a>,
    line: TextRange,
    options: Options,
    top_level_preceding: Option<&TopLevelPrecedingItem>,
    view_before_line: impl Fn() -> BlockView<'a>,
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
        inside_paragraph: false,
        started_list_interrupts_paragraph: false,
        check_root_preceding_paragraph: false,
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
            auto_number,
        } => {
            let start = item.range.start() + base_offset;
            let end = item.range.end() + base_offset;
            if start <= line_end && end > line_start {
                let prev_guide = top_level_preceding.map(|p| p.head);
                let prev_sibling = top_level_preceding
                    .filter(|p| p.same_list)
                    .map(|p| (p.kind, p.head));
                if top_level_preceding.is_none()
                    && line_start <= item.marker.start() + base_offset
                    && item.marker.start() + base_offset <= line_end
                {
                    state.check_root_preceding_paragraph = true;
                }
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
                    auto_number,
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
            BlockKind::List {
                kind,
                auto_numbered,
                items,
                ..
            } => {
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
                let started_here = line_start <= item.marker.start() + base_offset
                    && item.marker.start() + base_offset <= line_end;
                if started_here {
                    state.started_list_interrupts_paragraph = false;
                    state.check_root_preceding_paragraph = false;
                    if item_idx == 0 {
                        if let Some(prev_block) =
                            block_idx.checked_sub(1).and_then(|i| cur_blocks.get(i))
                        {
                            state.started_list_interrupts_paragraph =
                                matches!(prev_block.kind, BlockKind::Paragraph { .. })
                                    && empty_list_item_allows_next_line_source(
                                        source,
                                        prev_block.range.offset_by(base_offset),
                                        line_start,
                                    );
                        } else if state.raw_ancestors.is_empty() && top_level_preceding.is_none() {
                            state.check_root_preceding_paragraph = true;
                        }
                    }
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
                let auto_number =
                    resolve_block_list_auto_number(*kind, *auto_numbered, items, base_offset);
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
                    auto_number,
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
            | BlockKind::Heading {
                style: HeadingStyle::Setext,
                ..
            } => {
                state.owns_leaf_content = state.innermost_list_owner;
                state.inside_leaf_block = true;
                state.inside_paragraph = true;
                break;
            }
            BlockKind::Heading { .. } | BlockKind::LinkDefinition(_) => {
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

    finalize_line_container_chain(
        source,
        options,
        line_start,
        line_end,
        state,
        |active_quote_depth| {
            let before = view_before_line();
            find_blank_line_guides(source, before, line_start, line_end, active_quote_depth)
        },
        || match view_before_line() {
            BlockView::Blocks {
                blocks,
                base_offset,
            } => blocks
                .partition_point(|b| b.range.start() + base_offset < line_start)
                .checked_sub(1)
                .map(|idx| &blocks[idx])
                .is_some_and(|prev| {
                    let range = prev.range.offset_by(base_offset);
                    range.end() <= line_start
                        && matches!(prev.kind, BlockKind::Paragraph { .. })
                        && empty_list_item_allows_next_line_source(source, range, line_start)
                }),
            _ => false,
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn detect_pending_empty_list_item(
    source: &dyn TextSource,
    line_start: usize,
    marker_start: usize,
    line_end: usize,
    leading_indent_cols: usize,
    ancestor_cols: usize,
    ancestor_depth: usize,
    options: Options,
) -> Option<PendingEmptyListItem> {
    // Only lines at 0..=3 columns past the matched container chain (and below
    // `MAX_CONTAINER_DEPTH`) can open a list item interrupting the paragraph.
    if ancestor_depth >= super::MAX_CONTAINER_DEPTH
        || !(ancestor_cols..=ancestor_cols + 3).contains(&leading_indent_cols)
        || marker_start >= line_end
    {
        return None;
    }
    let first = source.byte_at(marker_start)?;
    let (kind, marker_bytes) = match first {
        b'-' | b'*' | b'+' => (ListKind::Bullet { marker: first }, 1),
        b'0'..=b'9' => {
            let mut digits = 0usize;
            let mut start = 0u64;
            while digits < 9 && marker_start + digits < line_end {
                let Some(b @ b'0'..=b'9') = source.byte_at(marker_start + digits) else {
                    break;
                };
                start = start * 10 + u64::from(b - b'0');
                digits += 1;
            }
            if marker_start + digits >= line_end {
                return None;
            }
            let delim = source.byte_at(marker_start + digits)?;
            if !matches!(delim, b'.' | b')') {
                return None;
            }
            (
                ListKind::Ordered {
                    start,
                    delimiter: delim,
                },
                digits + 1,
            )
        }
        _ => return None,
    };

    let marker_end = marker_start + marker_bytes;
    let marker = TextRange::new(marker_start, marker_end);
    // CommonMark requires horizontal whitespace or EOL right after the marker.
    if marker_end < line_end && !matches!(source.byte_at(marker_end), Some(b' ' | b'\t')) {
        return None;
    }

    let mut after_ws = marker_end;
    while after_ws < line_end && matches!(source.byte_at(after_ws), Some(b' ' | b'\t')) {
        after_ws += 1;
    }
    let ws_bytes = after_ws - marker_end;

    if after_ws == line_end {
        let prefix_end = if ws_bytes > 0 {
            marker_end + 1
        } else {
            marker_end
        };
        let raw_prefix = source.slice_range(TextRange::new(line_start, marker_start));
        return Some(PendingEmptyListItem {
            marker,
            kind,
            prefix_end,
            container_prefix: build_list_container_prefix(&raw_prefix),
        });
    }

    // Also recognize non-interrupting ordered task markers without text (for
    // example `1. parent\n   2. [ ] `), matching CommonMark's `<= 4` padding
    // column limit before a paragraph task checkbox and respecting the active
    // task-list options.
    if !options.task_lists
        || ws_bytes == 0
        || ws_bytes > 4
        || source.byte_at(after_ws) != Some(b'[')
    {
        return None;
    }
    if after_ws + 3 > line_end || source.byte_at(after_ws + 2) != Some(b']') {
        return None;
    }
    let task_end = after_ws + 3;
    let mut scan = task_end;
    while scan < line_end {
        if !matches!(source.byte_at(scan), Some(b' ' | b'\t')) {
            return None;
        }
        scan += 1;
    }
    let task_slice = source.slice_range(TextRange::new(after_ws, task_end));
    parse_task_marker(&task_slice, options.extended_task_lists)?;

    let raw_prefix = source.slice_range(TextRange::new(line_start, marker_start));
    let after_marker_col = advance_columns(0, &raw_prefix) + marker_bytes;
    let ws_slice = source.slice_range(TextRange::new(marker_end, after_ws));
    let pad_cols = advance_columns(after_marker_col, &ws_slice) - after_marker_col;
    if pad_cols > 4 {
        return None;
    }
    let prefix_end = if task_end < line_end {
        task_end + 1
    } else {
        task_end
    };
    Some(PendingEmptyListItem {
        marker,
        kind,
        prefix_end,
        container_prefix: build_list_container_prefix(&raw_prefix),
    })
}

fn build_list_container_prefix(raw_before_marker: &str) -> ListContainerPrefix {
    let mut continuation = raw_before_marker.to_owned();
    // CommonMark consumes one optional space after `>` as part of the
    // blockquote marker. Ensure a trailing `>` has a separating space so
    // continuation indentation after it is preserved.
    if continuation.ends_with('>') {
        continuation.push(' ');
    }
    let blank = match continuation.rfind('>') {
        Some(idx) => continuation[..=idx].to_owned(),
        None => String::new(),
    };
    ListContainerPrefix {
        continuation,
        blank,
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
    ancestors.iter().any(|ancestor| match ancestor {
        RawAncestor::ListItem {
            marker_start: outer_start,
            ..
        }
        | RawAncestor::FootnoteDefinition {
            marker_start: outer_start,
        } => *outer_start >= line_start && *outer_start < stop_offset,
        RawAncestor::BlockQuote { .. } | RawAncestor::BlockQuoteGreen { .. } => false,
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
/// from a tab after `>`), and returns `(indent_cols, first_non_ws)` where
/// `first_non_ws == line_end` when `leading_quote_end..line_end` is blank.
fn compute_leading_indent_cols(
    source: &dyn TextSource,
    line_start: usize,
    line_end: usize,
    leading_quote_end: usize,
    leading_quote_marker: Option<TextRange>,
) -> (usize, usize) {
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

    (col.saturating_sub(quote_sep_col), pos)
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
        if let Some((markers, base_offset)) = ancestor.blockquote_markers() {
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
            continue;
        }
        match ancestor {
            RawAncestor::ListItem { indent_cols, .. } => {
                for _ in 0..*indent_cols {
                    out.push(' ');
                }
            }
            RawAncestor::FootnoteDefinition { .. } => {
                out.push_str("    ");
            }
            RawAncestor::BlockQuote { .. } | RawAncestor::BlockQuoteGreen { .. } => unreachable!(),
        }
    }
}

fn resolve_block_list_auto_number(
    kind: ListKind,
    auto_numbered: bool,
    items: &[ListItem],
    base_offset: usize,
) -> OrderedAutoNumber {
    let ListKind::Ordered { start, .. } = kind else {
        return OrderedAutoNumber::Increment;
    };
    if !auto_numbered {
        return OrderedAutoNumber::Increment;
    }
    let fallback_marker = (start != 1)
        .then(|| items.get(1).map(|it| it.marker.offset_by(base_offset)))
        .flatten();
    OrderedAutoNumber::RepeatOne { fallback_marker }
}

fn next_list_marker(
    source: &dyn TextSource,
    marker: TextRange,
    kind: ListKind,
    is_task: bool,
    auto_number: OrderedAutoNumber,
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
            match auto_number {
                OrderedAutoNumber::RepeatOne { fallback_marker } => {
                    if num == 1 {
                        format!("{marker_text}{ws_char}")
                    } else if let Some(fb) = fallback_marker
                        && !fb.is_empty()
                        && fb.end() <= source.byte_len()
                    {
                        format!("{}{ws_char}", source.slice_range(fb))
                    } else {
                        format!("1{}{ws_char}", delimiter as char)
                    }
                }
                OrderedAutoNumber::Increment => {
                    let next_num = num.saturating_add(1).min(MAX_ORDERED_LIST_NUMBER);
                    format!("{next_num}{}{ws_char}", delimiter as char)
                }
            }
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
