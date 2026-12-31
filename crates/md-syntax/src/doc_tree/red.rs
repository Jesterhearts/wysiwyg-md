//! Zero-clone red-node views over [`crate::doc_tree::green::GreenNode`] and
//! [`crate::doc_tree::green::GreenInlines`].
//!
//! [`SyntaxNode`] and [`InlineNode`] compute absolute document byte offsets on
//! demand while exposing `O(1)` / `O(log N)` parent, sibling, child, and
//! range-overlap navigation.

use std::fmt;
use std::sync::Arc;

use super::green::ChildSlot;
use super::green::ContentFlags;
use super::green::GreenInlineEntry;
use super::green::GreenInlineSpans;
use super::green::GreenInlines;
use super::green::GreenKind;
use super::green::GreenNode;
use super::green::InlineFlags;
use super::green::InlineNodeKind;
use super::green::NO_INLINE_INDEX;
use super::green::NodeId;
use super::green::SlotMeta;
use super::green::TreeContext;
use super::green::resolve_leaf_inlines;
use super::green::resolve_table_row_inlines;
use crate::ast::Alert;
use crate::ast::Alignment;
use crate::ast::Block;
use crate::ast::BlockKind;
use crate::ast::CodeBlockKind;
use crate::ast::CodeLines;
use crate::ast::FrontmatterSpan;
use crate::ast::HeadingAttributes;
use crate::ast::HeadingLevel;
use crate::ast::HeadingStyle;
use crate::ast::HtmlBlockKind;
use crate::ast::HtmlLine;
use crate::ast::Inline;
use crate::ast::LinkDef;
use crate::ast::ListItem;
use crate::ast::ListKind;
use crate::ast::TableCell;
use crate::ast::TableRow;
use crate::ast::TaskMarker;
use crate::ast::TextLine;
use crate::ast_ops::shift_link_def;
use crate::span::TextRange;
use crate::sum_tree::SumTree;
use crate::text::replace_nul;
use crate::tree::heading_anchor_from_text;

/// Kind tag for a block or container [`SyntaxNode`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SyntaxKind {
    Document,
    Frontmatter,
    Heading,
    Paragraph,
    BlockQuote,
    List,
    ListItem,
    CodeBlock,
    HtmlBlock,
    Table,
    TableRow,
    FootnoteDefinition,
    LinkDefinition,
    ThematicBreak,
}

/// Typed heading metadata returned by [`SyntaxNode::heading_info`] with
/// absolute document byte ranges.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeadingInfo {
    pub range: TextRange,
    pub level: HeadingLevel,
    pub style: HeadingStyle,
    pub marker: TextRange,
    pub content: TextRange,
    pub closing_marker: Option<TextRange>,
    pub attributes: Option<HeadingAttributes>,
    /// Number of logical content lines in this heading (`O(1)`).
    pub line_count: usize,
    /// True when the heading's `content.start()..marker.end()` span contains
    /// a bare `\r` not followed by `\n` (`O(1)`).
    pub has_bare_cr: bool,
}

impl HeadingInfo {
    /// Returns the opening prefix range (`#` markers plus following horizontal
    /// whitespace) for an ATX heading, or `None` for Setext headings.
    pub fn atx_opening_range(&self) -> Option<TextRange> {
        if self.style != HeadingStyle::Atx {
            return None;
        }
        Some(TextRange::new(
            self.marker.start(),
            self.content.start().max(self.marker.end()),
        ))
    }

    /// Returns the full closing `#` sequence range (including preceding
    /// horizontal whitespace, plus trailing whitespace when no attributes
    /// follow) for an ATX heading.
    pub fn atx_closing_range(&self) -> Option<TextRange> {
        if self.style != HeadingStyle::Atx {
            return None;
        }
        let closing = self.closing_marker?;
        let (start, end) = match &self.attributes {
            Some(attr) if attr.range.start() >= closing.end() => {
                (self.content.end().min(closing.start()), closing.end())
            }
            Some(attr) => (
                attr.range.end().min(closing.start()),
                self.range.end().max(closing.end()),
            ),
            None => (
                self.content.end().min(closing.start()),
                self.range.end().max(closing.end()),
            ),
        };
        Some(TextRange::new(start, end))
    }
}

/// Typed list metadata returned by [`SyntaxNode::list_info`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ListInfo {
    pub kind: ListKind,
    pub tight: bool,
    pub auto_numbered: bool,
    pub item_count: usize,
}

/// Typed list-item metadata returned by [`SyntaxNode::list_item_info`] with
/// absolute document byte ranges.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ListItemInfo {
    pub item_index: usize,
    pub marker: TextRange,
    pub content_col: usize,
    pub indent_cols: usize,
    pub marker_width: usize,
    pub has_marker_ws: bool,
    pub has_same_line_container: bool,
    pub task: Option<TaskMarker>,
}

/// Typed table-row metadata returned by [`SyntaxNode::table_row_info`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TableRowInfo {
    pub is_header: bool,
    /// 0-based index among body rows, or `None` when `is_header` is true.
    pub body_row_index: Option<usize>,
    pub has_leading_pipe: bool,
    pub cell_count: usize,
}

/// Absolute source spans for one cell in a `TableRow`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TableCellView {
    pub range: TextRange,
    pub content: TextRange,
}

/// Typed footnote-definition metadata returned by
/// [`SyntaxNode::footnote_def_info`] with absolute document byte ranges.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FootnoteDefInfo {
    pub label: Arc<str>,
    pub label_range: TextRange,
    pub marker_range: TextRange,
}

struct RedNodeData {
    parent: Option<Arc<RedNodeData>>,
    ctx: Arc<TreeContext>,
    green: Arc<GreenNode>,
    base: usize,
    child_index: usize,
}

impl Drop for RedNodeData {
    fn drop(&mut self) {
        let mut next = self.parent.take();
        while let Some(arc) = next {
            let Ok(mut owned) = Arc::try_unwrap(arc) else {
                break;
            };
            next = owned.parent.take();
        }
    }
}

/// Lightweight, zero-clone red-node handle pointing at a block or container
/// inside a [`crate::doc_tree::DocumentTree`].
///
/// Equality (`PartialEq` / `Eq`) is scoped to the same tree snapshot so nodes
/// from different snapshots with different reference definitions or siblings
/// do not compare equal. Compare [`SyntaxNode::id`] to test whether two nodes
/// across snapshots share the same immutable green node.
#[derive(Clone)]
pub struct SyntaxNode {
    inner: Arc<RedNodeData>,
}

impl PartialEq for SyntaxNode {
    fn eq(
        &self,
        other: &Self,
    ) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
            || (Arc::ptr_eq(&self.inner.ctx, &other.inner.ctx)
                && Arc::ptr_eq(&self.inner.green, &other.inner.green)
                && self.inner.base == other.inner.base
                && self.inner.child_index == other.inner.child_index)
    }
}

impl Eq for SyntaxNode {}

impl fmt::Debug for SyntaxNode {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.debug_struct("SyntaxNode")
            .field("id", &self.id())
            .field("kind", &self.kind())
            .field("range", &self.range())
            .finish()
    }
}

impl SyntaxNode {
    pub(crate) fn new_root(
        green: Arc<GreenNode>,
        ctx: Arc<TreeContext>,
    ) -> Self {
        Self {
            inner: Arc::new(RedNodeData {
                parent: None,
                ctx,
                green,
                base: 0,
                child_index: 0,
            }),
        }
    }

    pub(crate) fn make_child(
        &self,
        child_index: usize,
        base: usize,
        green: Arc<GreenNode>,
    ) -> Self {
        Self {
            inner: Arc::new(RedNodeData {
                parent: Some(Arc::clone(&self.inner)),
                ctx: Arc::clone(&self.inner.ctx),
                green,
                base,
                child_index,
            }),
        }
    }

    #[inline]
    pub(crate) fn green(&self) -> &Arc<GreenNode> {
        &self.inner.green
    }

    #[inline]
    pub(crate) fn base(&self) -> usize {
        self.inner.base
    }

    #[inline]
    pub(crate) fn ctx(&self) -> &Arc<TreeContext> {
        &self.inner.ctx
    }

    /// Stable identity of the underlying immutable green node.
    #[inline]
    pub fn id(&self) -> NodeId {
        self.inner.green.id
    }

    /// Syntactic kind of this node.
    #[inline]
    pub fn kind(&self) -> SyntaxKind {
        match &self.inner.green.kind {
            GreenKind::Document { .. } => SyntaxKind::Document,
            GreenKind::Frontmatter(_) => SyntaxKind::Frontmatter,
            GreenKind::Heading(_) => SyntaxKind::Heading,
            GreenKind::Paragraph { .. } => SyntaxKind::Paragraph,
            GreenKind::BlockQuote { .. } => SyntaxKind::BlockQuote,
            GreenKind::List { .. } => SyntaxKind::List,
            GreenKind::ListItem(_) => SyntaxKind::ListItem,
            GreenKind::CodeBlock(_) => SyntaxKind::CodeBlock,
            GreenKind::HtmlBlock { .. } => SyntaxKind::HtmlBlock,
            GreenKind::Table(_) => SyntaxKind::Table,
            GreenKind::TableRow { .. } => SyntaxKind::TableRow,
            GreenKind::FootnoteDefinition(_) => SyntaxKind::FootnoteDefinition,
            GreenKind::LinkDefinition(_) => SyntaxKind::LinkDefinition,
            GreenKind::ThematicBreak { .. } => SyntaxKind::ThematicBreak,
        }
    }

    /// Absolute byte range of this node in the document.
    #[inline]
    pub fn range(&self) -> TextRange {
        TextRange::new(self.inner.base, self.inner.base + self.inner.green.byte_len)
    }

    /// Bitmask of block and container kinds present in this node's subtree.
    #[inline]
    pub fn content_flags(&self) -> ContentFlags {
        self.inner.green.flags
    }

    /// 0-based index of this node among its parent's children, or `None` for
    /// the root `Document` node.
    #[inline]
    pub fn index_in_parent(&self) -> Option<usize> {
        self.inner
            .parent
            .is_some()
            .then_some(self.inner.child_index)
    }

    /// Returns the immediate parent container, or `None` for the root
    /// `Document`.
    #[inline]
    pub fn parent(&self) -> Option<Self> {
        self.inner.parent.as_ref().map(|parent| Self {
            inner: Arc::clone(parent),
        })
    }

    /// Iterates upward starting at `self` and ending at the root `Document`.
    pub fn ancestors(&self) -> impl Iterator<Item = Self> {
        std::iter::successors(Some(self.clone()), Self::parent)
    }

    /// Returns the immediately preceding sibling in `O(log N)`, or `None` if
    /// this node is first or the root.
    pub fn prev_sibling(&self) -> Option<Self> {
        let parent = self.parent()?;
        let prev_idx = self.inner.child_index.checked_sub(1)?;
        parent.child(prev_idx)
    }

    /// Returns the immediately following sibling in `O(log N)`, or `None` if
    /// this node is last or the root.
    pub fn next_sibling(&self) -> Option<Self> {
        let parent = self.parent()?;
        let next_idx = self.inner.child_index.checked_add(1)?;
        parent.child(next_idx)
    }

    /// Returns the number of direct children in `O(1)`.
    #[inline]
    pub fn child_count(&self) -> usize {
        self.inner.green.child_tree().map_or(0, SumTree::len)
    }

    /// Returns the `index`-th direct child in `O(log N)`.
    pub fn child(
        &self,
        index: usize,
    ) -> Option<Self> {
        let tree = self.inner.green.child_tree()?;
        let (prefix, slot) = tree.get_with_prefix(index)?;
        let base = self.inner.base + prefix.byte_len + slot.lead_gap;
        Some(self.make_child(index, base, Arc::clone(&slot.node)))
    }

    /// Returns all direct children in document order in `O(K)`.
    pub fn children(&self) -> Vec<Self> {
        let Some(tree) = self.inner.green.child_tree() else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(tree.len());
        for (idx, prefix, slot) in tree.iter_range(0..tree.len()) {
            let start = self.inner.base + prefix.byte_len + slot.lead_gap;
            out.push(self.make_child(idx, start, Arc::clone(&slot.node)));
        }
        out
    }

    /// Iterates over `self` and all descendant nodes in document pre-order
    /// without recursion.
    pub fn walk(&self) -> SyntaxWalkIter {
        SyntaxWalkIter {
            stack: vec![self.clone()],
        }
    }

    /// Returns direct children whose ranges overlap `range` (matching
    /// [`TextRange::overlaps`]) in `O(log N + visible)`.
    pub fn children_overlapping(
        &self,
        range: TextRange,
    ) -> Vec<Self> {
        let Some(tree) = self.inner.green.child_tree() else {
            return Vec::new();
        };
        let self_end = self.inner.base + self.inner.green.byte_len;
        if range.is_empty() || range.end() <= self.inner.base || range.start() >= self_end {
            return Vec::new();
        }
        let rel_start = range.start().saturating_sub(self.inner.base);
        let rel_end = (range.end() - self.inner.base).min(self.inner.green.byte_len);

        let (start_idx, _) = tree.partition_point(|s| s.byte_len <= rel_start);
        if start_idx >= tree.len() {
            return Vec::new();
        }

        let mut out = Vec::new();
        for (idx, prefix, slot) in tree.iter_range(start_idx..tree.len()) {
            let node_start = prefix.byte_len + slot.lead_gap;
            let node_end = node_start + slot.node.byte_len;
            if node_start >= rel_end {
                break;
            }
            if node_start < node_end && node_start < rel_end && rel_start < node_end {
                out.push(self.make_child(
                    idx,
                    self.inner.base + node_start,
                    Arc::clone(&slot.node),
                ));
            }
        }
        out
    }

    /// Returns direct children whose closed ranges `[start, end]` contain
    /// `offset` in `O(log N + K)`.
    pub fn children_touching(
        &self,
        offset: usize,
    ) -> Vec<Self> {
        let Some(tree) = self.inner.green.child_tree() else {
            return Vec::new();
        };
        let self_end = self.inner.base + self.inner.green.byte_len;
        if offset < self.inner.base || offset > self_end {
            return Vec::new();
        }
        let rel = offset - self.inner.base;
        let (start_idx, _) = tree.partition_point(|s| s.byte_len < rel);
        if start_idx >= tree.len() {
            return Vec::new();
        }

        let mut out = Vec::new();
        for (idx, prefix, slot) in tree.iter_range(start_idx..tree.len()) {
            let node_start = prefix.byte_len + slot.lead_gap;
            let node_end = node_start + slot.node.byte_len;
            if node_start > rel {
                break;
            }
            if node_start <= rel && rel <= node_end {
                out.push(self.make_child(
                    idx,
                    self.inner.base + node_start,
                    Arc::clone(&slot.node),
                ));
            }
        }
        out
    }

    /// Returns the last direct child whose absolute start byte is `<= limit`
    /// in `O(log N)`.
    pub(crate) fn last_child_starting_at_or_before(
        &self,
        limit: usize,
    ) -> Option<Self> {
        let tree = self.inner.green.child_tree()?;
        if tree.is_empty() || limit < self.inner.base {
            return None;
        }
        let rel = limit - self.inner.base;
        let (idx, prefix) = tree.partition_point(|s| s.byte_len <= rel);
        if let Some(slot) = tree.get(idx) {
            let start = prefix.byte_len + slot.lead_gap;
            if start <= rel {
                return Some(self.make_child(idx, self.inner.base + start, Arc::clone(&slot.node)));
            }
        }
        let prev = idx.checked_sub(1)?;
        self.child(prev)
    }

    /// Returns the last direct child whose absolute start byte is `< limit`
    /// in `O(log N)`.
    pub(crate) fn last_child_starting_before(
        &self,
        limit: usize,
    ) -> Option<Self> {
        let tree = self.inner.green.child_tree()?;
        if tree.is_empty() || limit <= self.inner.base {
            return None;
        }
        let rel = limit - self.inner.base;
        let (idx, prefix) = tree.partition_point(|s| s.byte_len < rel);
        if let Some(slot) = tree.get(idx) {
            let start = prefix.byte_len + slot.lead_gap;
            if start < rel {
                return Some(self.make_child(idx, self.inner.base + start, Arc::clone(&slot.node)));
            }
        }
        let prev = idx.checked_sub(1)?;
        self.child(prev)
    }

    /// Returns the deepest descendant touching `offset` in `O(log N * depth)`
    /// without intermediate `Vec` allocations.
    ///
    /// When two siblings meet at `offset` (`prev.end == offset ==
    /// next.start`), prefers the sibling that strictly contains `offset`
    /// (`start <= offset < end`).
    pub fn node_at_offset(
        &self,
        offset: usize,
    ) -> Self {
        let mut curr = self.clone();
        loop {
            let Some(tree) = curr.inner.green.child_tree() else {
                return curr;
            };
            let Some((idx, child_base, child_green)) =
                child_touching_best(tree, curr.inner.base, curr.inner.green.byte_len, offset)
            else {
                return curr;
            };
            curr = curr.make_child(idx, child_base, child_green);
        }
    }

    /// Returns the deepest descendant enclosing `range` in `O(log N * depth)`
    /// without intermediate `Vec` allocations.
    pub fn covering_node(
        &self,
        range: TextRange,
    ) -> Self {
        if range.is_empty() {
            return self.node_at_offset(range.start());
        }
        let mut curr = self.clone();
        loop {
            let Some(tree) = curr.inner.green.child_tree() else {
                return curr;
            };
            let Some((idx, child_base, child_green)) =
                enclosing_child(tree, curr.inner.base, curr.inner.green.byte_len, range)
            else {
                return curr;
            };
            curr = curr.make_child(idx, child_base, child_green);
        }
    }

    /// Returns exact frontmatter spans when this node is a `Frontmatter`.
    pub fn as_frontmatter(&self) -> Option<FrontmatterSpan> {
        let GreenKind::Frontmatter(fm) = &self.inner.green.kind else {
            return None;
        };
        let base = self.inner.base;
        Some(FrontmatterSpan {
            kind: fm.kind,
            range: self.range(),
            full_range: fm.full_range.offset_by(base),
            open_fence: fm.open_fence.offset_by(base),
            body: fm.body.offset_by(base),
            close_fence: fm.close_fence.offset_by(base),
        })
    }

    /// Returns typed heading metadata with absolute byte ranges when this node
    /// is a `Heading`.
    pub fn heading_info(&self) -> Option<HeadingInfo> {
        let GreenKind::Heading(h) = &self.inner.green.kind else {
            return None;
        };
        let base = self.inner.base;
        let attributes = h.attributes.as_ref().map(|a| HeadingAttributes {
            range: a.range.offset_by(base),
            id: a.id.clone(),
            classes: a.classes.clone(),
            attrs: a.attrs.clone(),
        });
        Some(HeadingInfo {
            range: self.range(),
            level: h.level,
            style: h.style,
            marker: h.marker.offset_by(base),
            content: h.content.offset_by(base),
            closing_marker: h.closing_marker.map(|r| r.offset_by(base)),
            attributes,
            line_count: h.lines.len(),
            has_bare_cr: h.has_bare_cr,
        })
    }

    /// Returns the number of `TextLine` entries for a `Paragraph` or `Heading`
    /// in `O(1)` without allocating.
    #[inline]
    pub fn text_line_count(&self) -> Option<usize> {
        match &self.inner.green.kind {
            GreenKind::Paragraph { lines, .. } => Some(lines.len()),
            GreenKind::Heading(h) => Some(h.lines.len()),
            _ => None,
        }
    }

    /// Returns all `TextLine` entries with absolute byte ranges for a
    /// `Paragraph` or `Heading`.
    pub fn text_lines(&self) -> Option<Vec<TextLine>> {
        let lines = match &self.inner.green.kind {
            GreenKind::Paragraph { lines, .. } => lines.as_ref(),
            GreenKind::Heading(h) => h.lines.as_ref(),
            _ => return None,
        };
        let base = self.inner.base;
        Some(
            lines
                .iter()
                .map(|l| TextLine {
                    range: l.range.offset_by(base),
                    synthesized_spaces: l.synthesized_spaces,
                })
                .collect(),
        )
    }

    /// Returns `TextLine` entries overlapping `range` (matching
    /// [`TextRange::overlaps`]) in `O(log L + K)` for a `Paragraph` or
    /// `Heading`.
    pub fn text_lines_in_range(
        &self,
        range: TextRange,
    ) -> Option<Vec<TextLine>> {
        let lines = match &self.inner.green.kind {
            GreenKind::Paragraph { lines, .. } => lines.as_ref(),
            GreenKind::Heading(h) => h.lines.as_ref(),
            _ => return None,
        };
        if range.is_empty() || lines.is_empty() {
            return Some(Vec::new());
        }
        let base = self.inner.base;
        let lo = lines.partition_point(|l| l.range.end() + base <= range.start());
        let hi = lines.partition_point(|l| l.range.start() + base < range.end());
        let out = lines[lo..hi.max(lo)]
            .iter()
            .filter_map(|l| {
                let abs = l.range.offset_by(base);
                abs.overlaps(range).then_some(TextLine {
                    range: abs,
                    synthesized_spaces: l.synthesized_spaces,
                })
            })
            .collect();
        Some(out)
    }

    /// Returns the absolute `>` marker ranges belonging directly to a
    /// `BlockQuote`.
    pub fn blockquote_marker_ranges(&self) -> Option<Vec<TextRange>> {
        let GreenKind::BlockQuote { marker_ranges, .. } = &self.inner.green.kind else {
            return None;
        };
        let base = self.inner.base;
        Some(marker_ranges.iter().map(|r| r.offset_by(base)).collect())
    }

    /// Returns the absolute `>` marker ranges overlapping `range` (matching
    /// [`TextRange::overlaps`]) in `O(log L + K)` for a `BlockQuote`.
    pub fn blockquote_marker_ranges_in_range(
        &self,
        range: TextRange,
    ) -> Option<Vec<TextRange>> {
        let GreenKind::BlockQuote { marker_ranges, .. } = &self.inner.green.kind else {
            return None;
        };
        if range.is_empty() || marker_ranges.is_empty() {
            return Some(Vec::new());
        }
        let base = self.inner.base;
        let lo = marker_ranges.partition_point(|m| m.end() + base <= range.start());
        let hi = marker_ranges.partition_point(|m| m.start() + base < range.end());
        let out = marker_ranges[lo..hi.max(lo)]
            .iter()
            .filter_map(|m| {
                let abs = m.offset_by(base);
                abs.overlaps(range).then_some(abs)
            })
            .collect();
        Some(out)
    }

    /// Extracts rendered plain text from the cached inlines of a `Paragraph`
    /// or `Heading`, matching [`crate::plain_text`] without requiring a flat
    /// full-document `&str`.
    pub fn plain_text(&self) -> Option<String> {
        let inlines = self.inlines()?;
        let source = self.inner.ctx.source.as_ref();
        let mut out = String::new();
        for inl in inlines.walk() {
            match inl.kind() {
                InlineNodeKind::Text => {
                    let s = source.slice_range(inl.range());
                    if s.contains('\0') {
                        out.push_str(&replace_nul(&s));
                    } else {
                        out.push_str(&s);
                    }
                }
                InlineNodeKind::Escape { ch } => out.push(*ch),
                InlineNodeKind::Entity { decoded } => out.push_str(decoded),
                InlineNodeKind::SoftBreak | InlineNodeKind::HardBreak { .. } => out.push(' '),
                InlineNodeKind::CodeSpan { value, .. } => out.push_str(value),
                InlineNodeKind::InlineMath { latex } | InlineNodeKind::DisplayMath { latex } => {
                    out.push_str(latex);
                }
                _ => {}
            }
        }
        Some(out)
    }

    /// Computes a GitHub-style heading anchor slug for a `Heading` node,
    /// matching [`crate::heading_anchor`] without requiring a flat `&str`.
    pub fn heading_anchor(&self) -> Option<String> {
        if self.kind() != SyntaxKind::Heading {
            return None;
        }
        self.plain_text().map(|t| heading_anchor_from_text(&t))
    }

    /// Returns the GitHub alert header with an absolute marker span for a
    /// `BlockQuote` alert.
    pub fn blockquote_alert(&self) -> Option<Alert> {
        let GreenKind::BlockQuote { alert, .. } = &self.inner.green.kind else {
            return None;
        };
        let base = self.inner.base;
        alert.map(|a| Alert {
            kind: a.kind,
            marker: a.marker.offset_by(base),
        })
    }

    /// Returns list metadata when this node is a `List`.
    pub fn list_info(&self) -> Option<ListInfo> {
        let GreenKind::List {
            kind,
            tight,
            auto_numbered,
            items,
        } = &self.inner.green.kind
        else {
            return None;
        };
        Some(ListInfo {
            kind: *kind,
            tight: *tight,
            auto_numbered: *auto_numbered,
            item_count: items.len(),
        })
    }

    /// Returns list-item metadata with absolute spans when this node is a
    /// `ListItem`.
    pub fn list_item_info(&self) -> Option<ListItemInfo> {
        let GreenKind::ListItem(item) = &self.inner.green.kind else {
            return None;
        };
        let base = self.inner.base;
        Some(ListItemInfo {
            item_index: self.inner.child_index,
            marker: item.marker.offset_by(base),
            content_col: item.content_col,
            indent_cols: item.indent_cols,
            marker_width: item.marker_width,
            has_marker_ws: item.has_marker_ws,
            has_same_line_container: item.has_same_line_container,
            task: item.task.map(|t| TaskMarker {
                range: t.range.offset_by(base),
                state: t.state,
            }),
        })
    }

    /// Returns fenced/indented metadata with absolute fence ranges when this
    /// node is a `CodeBlock`.
    pub fn code_block_kind(&self) -> Option<CodeBlockKind> {
        let GreenKind::CodeBlock(cb) = &self.inner.green.kind else {
            return None;
        };
        let base = self.inner.base;
        Some(match &cb.kind {
            CodeBlockKind::Fenced {
                fence_char,
                fence_len,
                open_fence,
                info,
                info_range,
                language,
                close_fence,
            } => CodeBlockKind::Fenced {
                fence_char: *fence_char,
                fence_len: *fence_len,
                open_fence: open_fence.offset_by(base),
                info: info.clone(),
                info_range: info_range.map(|r| r.offset_by(base)),
                language: language.clone(),
                close_fence: close_fence.map(|r| r.offset_by(base)),
            },
            CodeBlockKind::Indented => CodeBlockKind::Indented,
        })
    }

    /// Returns the lazily shifted `CodeLines` for a `CodeBlock` in `O(1)`.
    pub fn code_lines(&self) -> Option<CodeLines> {
        let GreenKind::CodeBlock(cb) = &self.inner.green.kind else {
            return None;
        };
        let mut lines = cb.lines.clone();
        if self.inner.base != 0 {
            let delta = isize::try_from(self.inner.base).expect("code block base fits in isize");
            lines.shift(delta);
        }
        Some(lines)
    }

    /// Returns the CommonMark HTML block kind (types 1..=7) when this node is
    /// an `HtmlBlock`.
    pub fn html_block_kind(&self) -> Option<HtmlBlockKind> {
        let GreenKind::HtmlBlock { kind, .. } = &self.inner.green.kind else {
            return None;
        };
        Some(*kind)
    }

    /// Returns all `HtmlLine` entries with absolute ranges for an `HtmlBlock`.
    pub fn html_lines(&self) -> Option<Vec<HtmlLine>> {
        let GreenKind::HtmlBlock { lines, .. } = &self.inner.green.kind else {
            return None;
        };
        let base = self.inner.base;
        Some(
            lines
                .iter()
                .map(|l| HtmlLine {
                    range: l.range.offset_by(base),
                    synthesized_spaces: l.synthesized_spaces,
                })
                .collect(),
        )
    }

    /// Returns `HtmlLine` entries overlapping `range` (matching
    /// [`TextRange::overlaps`]) in `O(log L + K)` for an `HtmlBlock`.
    pub fn html_lines_in_range(
        &self,
        range: TextRange,
    ) -> Option<Vec<HtmlLine>> {
        let GreenKind::HtmlBlock { lines, .. } = &self.inner.green.kind else {
            return None;
        };
        if range.is_empty() || lines.is_empty() {
            return Some(Vec::new());
        }
        let base = self.inner.base;
        let lo = lines.partition_point(|l| l.range.end() + base <= range.start());
        let hi = lines.partition_point(|l| l.range.start() + base < range.end());
        let out = lines[lo..hi.max(lo)]
            .iter()
            .filter_map(|l| {
                let abs = l.range.offset_by(base);
                abs.overlaps(range).then_some(HtmlLine {
                    range: abs,
                    synthesized_spaces: l.synthesized_spaces,
                })
            })
            .collect();
        Some(out)
    }

    /// Returns shared column alignments for a `Table` in `O(1)`.
    pub fn table_alignments(&self) -> Option<Arc<[Alignment]>> {
        let GreenKind::Table(t) = &self.inner.green.kind else {
            return None;
        };
        Some(Arc::clone(&t.alignments))
    }

    /// Returns the absolute byte range of the delimiter row for a `Table`.
    pub fn table_delimiter_range(&self) -> Option<TextRange> {
        let GreenKind::Table(t) = &self.inner.green.kind else {
            return None;
        };
        Some(t.delimiter_range.offset_by(self.inner.base))
    }

    /// Returns true when any line break inside this `Table` is a bare `\r`
    /// (not followed by `\n`) in `O(1)` via the table's `SumTree` summary.
    pub fn table_has_bare_cr(&self) -> Option<bool> {
        let GreenKind::Table(t) = &self.inner.green.kind else {
            return None;
        };
        let cr_bits =
            SlotMeta::TABLE_ROW_BODY_HAS_BARE_CR.union(SlotMeta::TABLE_ROW_GAP_HAS_BARE_CR);
        Some(t.tail_has_bare_cr || t.rows.summary().meta.intersects(cr_bits))
    }

    /// Returns the header `TableRow` child of a `Table` in `O(log N)`.
    pub fn table_header(&self) -> Option<Self> {
        if self.kind() != SyntaxKind::Table {
            return None;
        }
        self.child(0)
    }

    /// Returns row metadata when this node is a `TableRow`.
    pub fn table_row_info(&self) -> Option<TableRowInfo> {
        let GreenKind::TableRow {
            is_header,
            has_leading_pipe,
            cells,
            ..
        } = &self.inner.green.kind
        else {
            return None;
        };
        Some(TableRowInfo {
            is_header: *is_header,
            body_row_index: (!*is_header).then(|| self.inner.child_index.saturating_sub(1)),
            has_leading_pipe: *has_leading_pipe,
            cell_count: cells.len(),
        })
    }

    /// Returns absolute source spans for all cells of a `TableRow`.
    pub fn table_cells(&self) -> Option<Vec<TableCellView>> {
        let GreenKind::TableRow { cells, .. } = &self.inner.green.kind else {
            return None;
        };
        let base = self.inner.base;
        Some(
            cells
                .iter()
                .map(|c| TableCellView {
                    range: c.range.offset_by(base),
                    content: c.content.offset_by(base),
                })
                .collect(),
        )
    }

    /// Returns absolute source spans for one cell of a `TableRow` in `O(1)`.
    pub fn table_cell(
        &self,
        cell_index: usize,
    ) -> Option<TableCellView> {
        let GreenKind::TableRow { cells, .. } = &self.inner.green.kind else {
            return None;
        };
        let c = cells.get(cell_index)?;
        let base = self.inner.base;
        Some(TableCellView {
            range: c.range.offset_by(base),
            content: c.content.offset_by(base),
        })
    }

    /// Returns footnote-definition metadata with absolute spans when this node
    /// is a `FootnoteDefinition`.
    pub fn footnote_def_info(&self) -> Option<FootnoteDefInfo> {
        let GreenKind::FootnoteDefinition(fn_def) = &self.inner.green.kind else {
            return None;
        };
        let base = self.inner.base;
        Some(FootnoteDefInfo {
            label: Arc::clone(&fn_def.label),
            label_range: fn_def.label_range.offset_by(base),
            marker_range: fn_def.marker_range.offset_by(base),
        })
    }

    /// Returns the parsed `LinkDef` with absolute spans when this node is a
    /// `LinkDefinition`.
    pub fn link_def(&self) -> Option<LinkDef> {
        let GreenKind::LinkDefinition(def) = &self.inner.green.kind else {
            return None;
        };
        let mut abs = (**def).clone();
        if self.inner.base != 0 {
            let delta = isize::try_from(self.inner.base).expect("link def base fits in isize");
            shift_link_def(&mut abs, delta);
        }
        Some(abs)
    }

    /// Returns the absolute marker span when this node is a `ThematicBreak`.
    pub fn thematic_break_marker(&self) -> Option<TextRange> {
        let GreenKind::ThematicBreak { marker } = &self.inner.green.kind else {
            return None;
        };
        Some(marker.offset_by(self.inner.base))
    }

    /// Resolves (and caches) Phase-2 inlines for a `Paragraph` or `Heading`.
    ///
    /// Subsequent calls for the same tree snapshot return the cached
    /// [`InlineList`] without reading from the document source.
    pub fn inlines(&self) -> Option<InlineList> {
        let (lines, cache) = match &self.inner.green.kind {
            GreenKind::Paragraph { lines, inlines } => (lines.as_ref(), inlines),
            GreenKind::Heading(h) => (h.lines.as_ref(), &h.inlines),
            _ => return None,
        };
        let green = resolve_leaf_inlines(
            cache,
            lines,
            self.inner.base,
            self.inner.green.byte_len,
            &self.inner.ctx,
        );
        Some(InlineList::new_root(green, self.inner.base))
    }

    /// Resolves (and caches) Phase-2 inlines for one cell of a `TableRow`.
    ///
    /// The first call on a row slices and parses all cells of that row once;
    /// subsequent calls for any cell in the same row return from cache without
    /// reading from the document source.
    pub fn table_cell_inlines(
        &self,
        cell_index: usize,
    ) -> Option<InlineList> {
        let GreenKind::TableRow {
            cells,
            cell_inlines,
            ..
        } = &self.inner.green.kind
        else {
            return None;
        };
        if cell_index >= cells.len() {
            return None;
        }
        let all = resolve_table_row_inlines(
            cell_inlines,
            cells,
            self.inner.base,
            self.inner.green.byte_len,
            &self.inner.ctx,
        );
        Some(InlineList::new_root(
            Arc::clone(&all[cell_index]),
            self.inner.base,
        ))
    }

    /// Materializes this node into a legacy [`Block`] iteratively without
    /// recursion. Returns `None` for non-block nodes (`Document`, `ListItem`,
    /// `TableRow`).
    pub fn to_block(&self) -> Option<Block> {
        if matches!(
            self.kind(),
            SyntaxKind::Document | SyntaxKind::ListItem | SyntaxKind::TableRow
        ) {
            return None;
        }
        Some(materialize_block_iter(
            self.inner.base,
            Arc::clone(&self.inner.green),
            &self.inner.ctx,
        ))
    }
}

fn child_touching_best(
    tree: &SumTree<ChildSlot>,
    parent_base: usize,
    parent_byte_len: usize,
    offset: usize,
) -> Option<(usize, usize, Arc<GreenNode>)> {
    let parent_end = parent_base + parent_byte_len;
    if offset < parent_base || offset > parent_end {
        return None;
    }
    let rel = offset - parent_base;

    let (idx, prefix) = tree.partition_point(|s| s.byte_len <= rel);
    if let Some(slot) = tree.get(idx) {
        let node_start = prefix.byte_len + slot.lead_gap;
        if node_start <= rel {
            return Some((idx, parent_base + node_start, Arc::clone(&slot.node)));
        }
        if let Some(prev_idx) = idx.checked_sub(1)
            && let Some((prev_prefix, prev_slot)) = tree.get_with_prefix(prev_idx)
        {
            let prev_start = prev_prefix.byte_len + prev_slot.lead_gap;
            let prev_end = prev_start + prev_slot.node.byte_len;
            if prev_start <= rel && rel <= prev_end {
                return Some((
                    prev_idx,
                    parent_base + prev_start,
                    Arc::clone(&prev_slot.node),
                ));
            }
        }
        return None;
    }

    let last_idx = tree.len().checked_sub(1)?;
    let (last_prefix, last_slot) = tree.get_with_prefix(last_idx)?;
    let last_start = last_prefix.byte_len + last_slot.lead_gap;
    let last_end = last_start + last_slot.node.byte_len;
    if last_start <= rel && rel <= last_end {
        Some((
            last_idx,
            parent_base + last_start,
            Arc::clone(&last_slot.node),
        ))
    } else {
        None
    }
}

fn enclosing_child(
    tree: &SumTree<ChildSlot>,
    parent_base: usize,
    parent_byte_len: usize,
    range: TextRange,
) -> Option<(usize, usize, Arc<GreenNode>)> {
    let parent_end = parent_base + parent_byte_len;
    if range.start() < parent_base || range.end() > parent_end {
        return None;
    }
    let rel_start = range.start() - parent_base;
    let rel_end = range.end() - parent_base;
    let (idx, prefix) = tree.partition_point(|s| s.byte_len <= rel_start);
    let slot = tree.get(idx)?;
    let node_start = prefix.byte_len + slot.lead_gap;
    let node_end = node_start + slot.node.byte_len;
    if node_start <= rel_start && rel_end <= node_end {
        Some((idx, parent_base + node_start, Arc::clone(&slot.node)))
    } else {
        None
    }
}

enum MatFrame {
    BlockQuote {
        base: usize,
        green: Arc<GreenNode>,
        pending: Vec<(usize, Arc<GreenNode>)>,
        children: Vec<Block>,
    },
    List {
        base: usize,
        green: Arc<GreenNode>,
        pending: Vec<(usize, Arc<GreenNode>)>,
        items: Vec<ListItem>,
    },
    ListItem {
        base: usize,
        green: Arc<GreenNode>,
        pending: Vec<(usize, Arc<GreenNode>)>,
        children: Vec<Block>,
    },
    FootnoteDefinition {
        base: usize,
        green: Arc<GreenNode>,
        pending: Vec<(usize, Arc<GreenNode>)>,
        children: Vec<Block>,
    },
}

fn collect_pending_children(
    base: usize,
    tree: &SumTree<ChildSlot>,
) -> Vec<(usize, Arc<GreenNode>)> {
    let mut out = Vec::with_capacity(tree.len());
    for (_, prefix, slot) in tree.iter_range(0..tree.len()) {
        let start = base + prefix.byte_len + slot.lead_gap;
        out.push((start, Arc::clone(&slot.node)));
    }
    out.reverse();
    out
}

fn materialize_block_iter(
    root_base: usize,
    root_green: Arc<GreenNode>,
    ctx: &TreeContext,
) -> Block {
    let mut frames: Vec<MatFrame> = Vec::new();
    let mut current: Option<(usize, Arc<GreenNode>)> = Some((root_base, root_green));

    loop {
        if let Some((base, green)) = current.take() {
            match &green.kind {
                GreenKind::BlockQuote { children, .. } => {
                    let pending = collect_pending_children(base, children);
                    frames.push(MatFrame::BlockQuote {
                        base,
                        green,
                        pending,
                        children: Vec::new(),
                    });
                    continue;
                }
                GreenKind::List { items, .. } => {
                    let pending = collect_pending_children(base, items);
                    frames.push(MatFrame::List {
                        base,
                        green,
                        pending,
                        items: Vec::new(),
                    });
                    continue;
                }
                GreenKind::ListItem(item) => {
                    let pending = collect_pending_children(base, &item.children);
                    frames.push(MatFrame::ListItem {
                        base,
                        green,
                        pending,
                        children: Vec::new(),
                    });
                    continue;
                }
                GreenKind::FootnoteDefinition(fn_def) => {
                    let pending = collect_pending_children(base, &fn_def.children);
                    frames.push(MatFrame::FootnoteDefinition {
                        base,
                        green,
                        pending,
                        children: Vec::new(),
                    });
                    continue;
                }
                _ => {
                    let block = materialize_leaf_block(base, &green, ctx);
                    if let Some(top) = frames.last_mut() {
                        push_materialized_block(top, block);
                    } else {
                        return block;
                    }
                }
            }
        }

        let Some(top) = frames.last_mut() else {
            unreachable!("materialize_block_iter always returns a block");
        };
        let next_child = match top {
            MatFrame::BlockQuote { pending, .. }
            | MatFrame::List { pending, .. }
            | MatFrame::ListItem { pending, .. }
            | MatFrame::FootnoteDefinition { pending, .. } => pending.pop(),
        };
        if let Some(child) = next_child {
            current = Some(child);
            continue;
        }

        let finished = frames.pop().expect("frame exists");
        match finished {
            MatFrame::BlockQuote {
                base,
                green,
                children,
                ..
            } => {
                let GreenKind::BlockQuote {
                    marker_ranges,
                    alert,
                    ..
                } = &green.kind
                else {
                    unreachable!()
                };
                let block = Block {
                    range: TextRange::new(base, base + green.byte_len),
                    kind: BlockKind::BlockQuote {
                        marker_ranges: marker_ranges.iter().map(|r| r.offset_by(base)).collect(),
                        alert: alert.map(|a| Alert {
                            kind: a.kind,
                            marker: a.marker.offset_by(base),
                        }),
                        children,
                    },
                };
                if let Some(parent) = frames.last_mut() {
                    push_materialized_block(parent, block);
                } else {
                    return block;
                }
            }
            MatFrame::List {
                base, green, items, ..
            } => {
                let GreenKind::List {
                    kind,
                    tight,
                    auto_numbered,
                    ..
                } = &green.kind
                else {
                    unreachable!()
                };
                let block = Block {
                    range: TextRange::new(base, base + green.byte_len),
                    kind: BlockKind::List {
                        kind: *kind,
                        tight: *tight,
                        auto_numbered: *auto_numbered,
                        items,
                    },
                };
                if let Some(parent) = frames.last_mut() {
                    push_materialized_block(parent, block);
                } else {
                    return block;
                }
            }
            MatFrame::ListItem {
                base,
                green,
                children,
                ..
            } => {
                let GreenKind::ListItem(item) = &green.kind else {
                    unreachable!()
                };
                let list_item = ListItem {
                    range: TextRange::new(base, base + green.byte_len),
                    marker: item.marker.offset_by(base),
                    content_col: item.content_col,
                    indent_cols: item.indent_cols,
                    marker_width: item.marker_width,
                    has_marker_ws: item.has_marker_ws,
                    has_same_line_container: item.has_same_line_container,
                    task: item.task.map(|t| TaskMarker {
                        range: t.range.offset_by(base),
                        state: t.state,
                    }),
                    children,
                };
                match frames.last_mut() {
                    Some(MatFrame::List { items, .. }) => items.push(list_item),
                    _ => unreachable!("ListItem always belongs to a List frame"),
                }
            }
            MatFrame::FootnoteDefinition {
                base,
                green,
                children,
                ..
            } => {
                let GreenKind::FootnoteDefinition(fn_def) = &green.kind else {
                    unreachable!()
                };
                let block = Block {
                    range: TextRange::new(base, base + green.byte_len),
                    kind: BlockKind::FootnoteDefinition {
                        label: fn_def.label.to_string(),
                        label_range: fn_def.label_range.offset_by(base),
                        marker_range: fn_def.marker_range.offset_by(base),
                        children,
                    },
                };
                if let Some(parent) = frames.last_mut() {
                    push_materialized_block(parent, block);
                } else {
                    return block;
                }
            }
        }
    }
}

fn push_materialized_block(
    frame: &mut MatFrame,
    block: Block,
) {
    match frame {
        MatFrame::BlockQuote { children, .. }
        | MatFrame::ListItem { children, .. }
        | MatFrame::FootnoteDefinition { children, .. } => children.push(block),
        MatFrame::List { .. } => unreachable!("List children are always ListItems"),
    }
}

fn materialize_leaf_block(
    base: usize,
    green: &GreenNode,
    ctx: &TreeContext,
) -> Block {
    let range = TextRange::new(base, base + green.byte_len);
    let kind = match &green.kind {
        GreenKind::Frontmatter(fm) => BlockKind::Frontmatter {
            kind: fm.kind,
            open_fence: fm.open_fence.offset_by(base),
            body: fm.body.offset_by(base),
            close_fence: fm.close_fence.offset_by(base),
            full_range: fm.full_range.offset_by(base),
        },
        GreenKind::Heading(h) => {
            let inlines = resolve_leaf_inlines(&h.inlines, &h.lines, base, green.byte_len, ctx)
                .to_inlines(base);
            let lines = h
                .lines
                .iter()
                .map(|l| TextLine {
                    range: l.range.offset_by(base),
                    synthesized_spaces: l.synthesized_spaces,
                })
                .collect();
            let attributes = h.attributes.as_ref().map(|a| HeadingAttributes {
                range: a.range.offset_by(base),
                id: a.id.clone(),
                classes: a.classes.clone(),
                attrs: a.attrs.clone(),
            });
            BlockKind::Heading {
                level: h.level,
                style: h.style,
                marker: h.marker.offset_by(base),
                content: h.content.offset_by(base),
                lines,
                closing_marker: h.closing_marker.map(|r| r.offset_by(base)),
                attributes,
                inlines,
            }
        }
        GreenKind::Paragraph { lines, inlines } => {
            let resolved =
                resolve_leaf_inlines(inlines, lines, base, green.byte_len, ctx).to_inlines(base);
            let abs_lines = lines
                .iter()
                .map(|l| TextLine {
                    range: l.range.offset_by(base),
                    synthesized_spaces: l.synthesized_spaces,
                })
                .collect();
            BlockKind::Paragraph {
                lines: abs_lines,
                inlines: resolved,
            }
        }
        GreenKind::CodeBlock(cb) => {
            let kind = match &cb.kind {
                CodeBlockKind::Fenced {
                    fence_char,
                    fence_len,
                    open_fence,
                    info,
                    info_range,
                    language,
                    close_fence,
                } => CodeBlockKind::Fenced {
                    fence_char: *fence_char,
                    fence_len: *fence_len,
                    open_fence: open_fence.offset_by(base),
                    info: info.clone(),
                    info_range: info_range.map(|r| r.offset_by(base)),
                    language: language.clone(),
                    close_fence: close_fence.map(|r| r.offset_by(base)),
                },
                CodeBlockKind::Indented => CodeBlockKind::Indented,
            };
            let mut lines = cb.lines.clone();
            if base != 0 {
                let delta = isize::try_from(base).expect("code block base fits in isize");
                lines.shift(delta);
            }
            BlockKind::CodeBlock { kind, lines }
        }
        GreenKind::HtmlBlock { kind, lines } => BlockKind::HtmlBlock {
            kind: *kind,
            lines: lines
                .iter()
                .map(|l| HtmlLine {
                    range: l.range.offset_by(base),
                    synthesized_spaces: l.synthesized_spaces,
                })
                .collect(),
        },
        GreenKind::Table(table) => {
            let mut header = None;
            let mut rows = Vec::with_capacity(table.rows.len().saturating_sub(1));
            for (_, prefix, slot) in table.rows.iter_range(0..table.rows.len()) {
                let row_base = base + prefix.byte_len + slot.lead_gap;
                let row = materialize_table_row(row_base, &slot.node, ctx);
                if header.is_none() {
                    header = Some(row);
                } else {
                    rows.push(row);
                }
            }
            BlockKind::Table {
                alignments: table.alignments.to_vec(),
                header: header.expect("Table always has a header row"),
                delimiter_range: table.delimiter_range.offset_by(base),
                rows,
            }
        }
        GreenKind::LinkDefinition(def) => {
            let mut abs = (**def).clone();
            if base != 0 {
                let delta = isize::try_from(base).expect("link def base fits in isize");
                shift_link_def(&mut abs, delta);
            }
            BlockKind::LinkDefinition(abs)
        }
        GreenKind::ThematicBreak { marker } => BlockKind::ThematicBreak {
            marker: marker.offset_by(base),
        },
        GreenKind::Document { .. }
        | GreenKind::BlockQuote { .. }
        | GreenKind::List { .. }
        | GreenKind::ListItem(_)
        | GreenKind::TableRow { .. }
        | GreenKind::FootnoteDefinition(_) => {
            unreachable!("materialize_leaf_block called on non-leaf green node")
        }
    };
    Block { range, kind }
}

fn materialize_table_row(
    row_base: usize,
    row_green: &GreenNode,
    ctx: &TreeContext,
) -> TableRow {
    let GreenKind::TableRow {
        has_leading_pipe,
        cells,
        cell_inlines,
        ..
    } = &row_green.kind
    else {
        unreachable!("Table children are always TableRows");
    };
    let resolved_row =
        resolve_table_row_inlines(cell_inlines, cells, row_base, row_green.byte_len, ctx);
    let abs_cells = cells
        .iter()
        .enumerate()
        .map(|(i, cell)| TableCell {
            range: cell.range.offset_by(row_base),
            content: cell.content.offset_by(row_base),
            inlines: resolved_row[i].to_inlines(row_base),
        })
        .collect();
    TableRow {
        range: TextRange::new(row_base, row_base + row_green.byte_len),
        has_leading_pipe: *has_leading_pipe,
        cells: abs_cells,
    }
}

/// Iterative pre-order iterator over a [`SyntaxNode`] and its descendants.
#[derive(Clone)]
pub struct SyntaxWalkIter {
    stack: Vec<SyntaxNode>,
}

impl Iterator for SyntaxWalkIter {
    type Item = SyntaxNode;

    fn next(&mut self) -> Option<Self::Item> {
        let node = self.stack.pop()?;
        if node.child_count() > 0 {
            self.stack.extend(node.children().into_iter().rev());
        }
        Some(node)
    }
}

/// Zero-clone view over a contiguous sibling slice of cached Phase-2 inlines
/// (either the top-level inlines of a `Paragraph`, `Heading`, or `TableRow`
/// cell, or the direct children of an [`InlineNode`]).
#[derive(Clone)]
pub struct InlineList {
    green: Arc<GreenInlines>,
    base: usize,
    start: u32,
    len: u32,
}

impl fmt::Debug for InlineList {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

impl InlineList {
    #[inline]
    fn new_root(
        green: Arc<GreenInlines>,
        base: usize,
    ) -> Self {
        let len = green.root_count;
        Self {
            green,
            base,
            start: 0,
            len,
        }
    }

    /// Returns the number of direct inline nodes in this list in `O(1)`.
    #[inline]
    pub fn len(&self) -> usize {
        self.len as usize
    }

    /// Returns true when there are no inline nodes.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns the `index`-th direct [`InlineNode`] in `O(1)`.
    #[inline]
    pub fn get(
        &self,
        index: usize,
    ) -> Option<InlineNode> {
        if index < self.len() {
            Some(InlineNode {
                green: Arc::clone(&self.green),
                base: self.base,
                index: self.start + index as u32,
            })
        } else {
            None
        }
    }

    /// Returns the first direct inline node, if any.
    #[inline]
    pub fn first(&self) -> Option<InlineNode> {
        self.get(0)
    }

    /// Returns the last direct inline node, if any.
    #[inline]
    pub fn last(&self) -> Option<InlineNode> {
        self.len().checked_sub(1).and_then(|i| self.get(i))
    }

    /// Iterates over the direct inline nodes in source order.
    #[inline]
    pub fn iter(&self) -> InlineSiblingsIter {
        InlineSiblingsIter {
            green: Arc::clone(&self.green),
            base: self.base,
            next_idx: self.start,
            end_idx: self.start + self.len,
        }
    }

    /// Iterates over all inline nodes in this slice and their descendants in
    /// document pre-order without recursion.
    pub fn walk(&self) -> InlineWalkIter {
        let mut stack = Vec::with_capacity(self.len());
        for i in (self.start..self.start + self.len).rev() {
            stack.push(i);
        }
        InlineWalkIter {
            green: Arc::clone(&self.green),
            base: self.base,
            stack,
        }
    }

    /// Returns true if any inline in this list (or its descendants) is an
    /// `Image`, non-empty `InlineMath`, or non-empty `DisplayMath`.
    #[inline]
    pub fn has_image_or_math(&self) -> bool {
        if self.start == 0 && self.len == self.green.root_count {
            return self.green.has_image_or_math;
        }
        let s = self.start as usize;
        let e = s + self.len as usize;
        self.green.entries[s..e]
            .iter()
            .any(|entry| entry.flags.contains(InlineFlags::HAS_IMAGE_OR_MATH))
    }

    /// Extracts rendered plain text from all inlines in this list using
    /// `source`.
    pub fn plain_text(
        &self,
        source: &str,
    ) -> String {
        let mut out = String::new();
        for inl in self.walk() {
            match inl.kind() {
                InlineNodeKind::Text => {
                    let s = inl.range().slice(source);
                    if s.contains('\0') {
                        out.push_str(&replace_nul(s));
                    } else {
                        out.push_str(s);
                    }
                }
                InlineNodeKind::Escape { ch } => out.push(*ch),
                InlineNodeKind::Entity { decoded } => out.push_str(decoded),
                InlineNodeKind::SoftBreak | InlineNodeKind::HardBreak { .. } => out.push(' '),
                InlineNodeKind::CodeSpan { value, .. } => out.push_str(value),
                InlineNodeKind::InlineMath { latex } | InlineNodeKind::DisplayMath { latex } => {
                    out.push_str(latex);
                }
                _ => {}
            }
        }
        out
    }

    /// Returns the deepest [`InlineNode`] touching `offset` in
    /// `O(log M * depth)`.
    pub fn inline_at_offset(
        &self,
        offset: usize,
    ) -> Option<InlineNode> {
        let rel = offset.checked_sub(self.base)?;
        let s = self.start as usize;
        let e = s + self.len as usize;
        let mut idx = inline_touching_best(&self.green.entries, s, e, rel)?;
        loop {
            let entry = &self.green.entries[idx];
            if entry.children_len == 0 {
                return Some(InlineNode {
                    green: Arc::clone(&self.green),
                    base: self.base,
                    index: idx as u32,
                });
            }
            let c_start = entry.children_start as usize;
            let c_end = c_start + entry.children_len as usize;
            let Some(child_idx) = inline_touching_best(&self.green.entries, c_start, c_end, rel)
            else {
                return Some(InlineNode {
                    green: Arc::clone(&self.green),
                    base: self.base,
                    index: idx as u32,
                });
            };
            idx = child_idx;
        }
    }

    /// Returns the deepest [`InlineNode`] enclosing `range` in
    /// `O(log M * depth)`.
    pub fn covering_inline(
        &self,
        range: TextRange,
    ) -> Option<InlineNode> {
        if range.is_empty() {
            return self.inline_at_offset(range.start());
        }
        let rel_start = range.start().checked_sub(self.base)?;
        let rel_end = range.end().checked_sub(self.base)?;
        let rel = TextRange::new(rel_start, rel_end);
        let s = self.start as usize;
        let e = s + self.len as usize;
        let mut idx = inline_enclosing(&self.green.entries, s, e, rel)?;
        loop {
            let entry = &self.green.entries[idx];
            if entry.children_len == 0 {
                return Some(InlineNode {
                    green: Arc::clone(&self.green),
                    base: self.base,
                    index: idx as u32,
                });
            }
            let c_start = entry.children_start as usize;
            let c_end = c_start + entry.children_len as usize;
            let Some(child_idx) = inline_enclosing(&self.green.entries, c_start, c_end, rel) else {
                return Some(InlineNode {
                    green: Arc::clone(&self.green),
                    base: self.base,
                    index: idx as u32,
                });
            };
            idx = child_idx;
        }
    }

    /// Materializes this inline list into owned legacy [`Inline`] nodes with
    /// absolute byte ranges iteratively without recursion.
    pub fn to_inlines(&self) -> Vec<Inline> {
        self.green
            .to_inlines_slice(self.base, self.start as usize, self.len as usize)
    }
}

/// Zero-clone handle pointing at one inline node inside an [`InlineList`].
#[derive(Clone)]
pub struct InlineNode {
    green: Arc<GreenInlines>,
    base: usize,
    index: u32,
}

impl PartialEq for InlineNode {
    fn eq(
        &self,
        other: &Self,
    ) -> bool {
        Arc::ptr_eq(&self.green, &other.green)
            && self.base == other.base
            && self.index == other.index
    }
}

impl Eq for InlineNode {}

impl fmt::Debug for InlineNode {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.debug_struct("InlineNode")
            .field("range", &self.range())
            .field("kind", self.kind())
            .finish()
    }
}

impl InlineNode {
    #[inline]
    fn entry(&self) -> &GreenInlineEntry {
        &self.green.entries[self.index as usize]
    }

    /// Returns true when this inline's byte range spans a line break (`\n` or
    /// `\r`) in `O(1)`.
    #[inline]
    pub fn is_multiline(&self) -> bool {
        self.entry().flags.contains(InlineFlags::HAS_LINE_BREAK)
    }

    /// Returns true when this inline or any descendant is an `Image`,
    /// non-empty `InlineMath`, or non-empty `DisplayMath` in `O(1)`.
    #[inline]
    pub fn has_image_or_math(&self) -> bool {
        self.entry().flags.contains(InlineFlags::HAS_IMAGE_OR_MATH)
    }

    /// Returns true when this inline or any non-image-alt descendant is an
    /// `InlineHtml` node in `O(1)`.
    #[inline]
    pub fn has_inline_html(&self) -> bool {
        self.entry().flags.contains(InlineFlags::HAS_INLINE_HTML)
    }

    #[inline]
    fn sibling_bounds(&self) -> (u32, u32) {
        let parent = self.entry().parent;
        if parent == NO_INLINE_INDEX {
            (0, self.green.root_count)
        } else {
            let p = &self.green.entries[parent as usize];
            (p.children_start, p.children_start + p.children_len)
        }
    }

    /// Absolute byte range of this inline node in the document.
    #[inline]
    pub fn range(&self) -> TextRange {
        self.entry().range.offset_by(self.base)
    }

    /// Payload of this inline node (with no unshifted relative byte ranges).
    #[inline]
    pub fn kind(&self) -> &InlineNodeKind {
        &self.entry().kind
    }

    /// Returns the immediate parent inline node in `O(1)`, or `None` for
    /// top-level inlines.
    #[inline]
    pub fn parent(&self) -> Option<Self> {
        let parent = self.entry().parent;
        (parent != NO_INLINE_INDEX).then(|| Self {
            green: Arc::clone(&self.green),
            base: self.base,
            index: parent,
        })
    }

    /// Iterates upward starting at `self` through enclosing inline nodes.
    pub fn ancestors(&self) -> impl Iterator<Item = Self> {
        std::iter::successors(Some(self.clone()), Self::parent)
    }

    /// Returns the immediately preceding sibling inline in `O(1)`.
    #[inline]
    pub fn prev_sibling(&self) -> Option<Self> {
        let (start, _) = self.sibling_bounds();
        (self.index > start).then(|| Self {
            green: Arc::clone(&self.green),
            base: self.base,
            index: self.index - 1,
        })
    }

    /// Returns the immediately following sibling inline in `O(1)`.
    #[inline]
    pub fn next_sibling(&self) -> Option<Self> {
        let (_, end) = self.sibling_bounds();
        (self.index + 1 < end).then(|| Self {
            green: Arc::clone(&self.green),
            base: self.base,
            index: self.index + 1,
        })
    }

    /// Returns the number of direct child inlines in `O(1)`.
    #[inline]
    pub fn child_count(&self) -> usize {
        self.entry().children_len as usize
    }

    /// Returns the `index`-th direct child inline in `O(1)`.
    #[inline]
    pub fn child(
        &self,
        index: usize,
    ) -> Option<Self> {
        let entry = self.entry();
        if index < entry.children_len as usize {
            Some(Self {
                green: Arc::clone(&self.green),
                base: self.base,
                index: entry.children_start + index as u32,
            })
        } else {
            None
        }
    }

    /// Iterates over the direct child inlines in source order.
    #[inline]
    pub fn children(&self) -> InlineSiblingsIter {
        let entry = self.entry();
        InlineSiblingsIter {
            green: Arc::clone(&self.green),
            base: self.base,
            next_idx: entry.children_start,
            end_idx: entry.children_start + entry.children_len,
        }
    }

    /// Returns a zero-clone [`InlineList`] view over this node's direct child
    /// inlines in `O(1)`.
    #[inline]
    pub fn children_list(&self) -> InlineList {
        let entry = self.entry();
        InlineList {
            green: Arc::clone(&self.green),
            base: self.base,
            start: entry.children_start,
            len: entry.children_len,
        }
    }

    /// Returns the absolute inner content range for a `CodeSpan`.
    pub fn code_span_content_range(&self) -> Option<TextRange> {
        match self.entry().spans {
            GreenInlineSpans::CodeSpan { content_range } => {
                Some(content_range.offset_by(self.base))
            }
            _ => None,
        }
    }

    /// Returns the absolute label range between `[`..`]` (or `<`..`>` for angle
    /// autolinks) on a `Link` or `Image`.
    pub fn link_label_range(&self) -> Option<TextRange> {
        match self.entry().spans {
            GreenInlineSpans::LinkLike {
                label_range: Some(r),
                ..
            } => Some(r.offset_by(self.base)),
            _ => None,
        }
    }

    /// Returns the absolute explicit reference label range between `[`..`]` on
    /// a full-reference `Link` or `Image`.
    pub fn link_ref_label_range(&self) -> Option<TextRange> {
        match self.entry().spans {
            GreenInlineSpans::LinkLike {
                ref_label_range: Some(r),
                ..
            } => Some(r.offset_by(self.base)),
            _ => None,
        }
    }

    /// Returns the absolute opening and closing delimiter ranges for delimited
    /// inline nodes, matching [`Inline::delimiter_ranges`].
    pub fn delimiter_ranges(&self) -> Option<(TextRange, TextRange)> {
        let range = self.range();
        let start = range.start();
        let end = range.end();
        let symmetric = |width: usize| -> Option<(TextRange, TextRange)> {
            if width == 0 || range.len() < 2 * width {
                return None;
            }
            Some((
                TextRange::new(start, start + width),
                TextRange::new(end - width, end),
            ))
        };
        match self.kind() {
            InlineNodeKind::Emphasis { .. }
            | InlineNodeKind::Superscript
            | InlineNodeKind::Subscript
            | InlineNodeKind::InlineMath { .. } => symmetric(1),
            InlineNodeKind::Strong { .. }
            | InlineNodeKind::Insert
            | InlineNodeKind::Highlight
            | InlineNodeKind::DisplayMath { .. } => symmetric(2),
            InlineNodeKind::Strikethrough { marker_len } => symmetric(*marker_len),
            InlineNodeKind::CodeSpan { ticks, .. } => symmetric(*ticks),
            InlineNodeKind::Link { .. } | InlineNodeKind::Image { .. } => {
                let label = self.link_label_range()?;
                Some((
                    TextRange::new(start, label.start().max(start)),
                    TextRange::new(label.end().min(end), end),
                ))
            }
            _ => None,
        }
    }

    /// Returns the absolute inner content range strictly between the opening
    /// and closing delimiters of a delimited inline node.
    pub fn content_range(&self) -> Option<TextRange> {
        let (open, close) = self.delimiter_ranges()?;
        Some(TextRange::new(open.end(), close.start().max(open.end())))
    }

    /// Returns the deepest descendant of `self` (including `self`) touching
    /// `offset` in `O(log M * depth)`.
    pub fn inline_at_offset(
        &self,
        offset: usize,
    ) -> Option<Self> {
        let rel = offset.checked_sub(self.base)?;
        if !self.entry().range.contains_inclusive(rel) {
            return None;
        }
        let mut idx = self.index as usize;
        loop {
            let entry = &self.green.entries[idx];
            if entry.children_len == 0 {
                return Some(Self {
                    green: Arc::clone(&self.green),
                    base: self.base,
                    index: idx as u32,
                });
            }
            let c_start = entry.children_start as usize;
            let c_end = c_start + entry.children_len as usize;
            let Some(child_idx) = inline_touching_best(&self.green.entries, c_start, c_end, rel)
            else {
                return Some(Self {
                    green: Arc::clone(&self.green),
                    base: self.base,
                    index: idx as u32,
                });
            };
            idx = child_idx;
        }
    }

    /// Returns the deepest descendant of `self` (including `self`) enclosing
    /// `range` in `O(log M * depth)`.
    pub fn covering_inline(
        &self,
        range: TextRange,
    ) -> Option<Self> {
        if range.is_empty() {
            return self.inline_at_offset(range.start());
        }
        let rel_start = range.start().checked_sub(self.base)?;
        let rel_end = range.end().checked_sub(self.base)?;
        let rel = TextRange::new(rel_start, rel_end);
        let self_range = self.entry().range;
        if !(self_range.start() <= rel.start() && rel.end() <= self_range.end()) {
            return None;
        }
        let mut idx = self.index as usize;
        loop {
            let entry = &self.green.entries[idx];
            if entry.children_len == 0 {
                return Some(Self {
                    green: Arc::clone(&self.green),
                    base: self.base,
                    index: idx as u32,
                });
            }
            let c_start = entry.children_start as usize;
            let c_end = c_start + entry.children_len as usize;
            let Some(child_idx) = inline_enclosing(&self.green.entries, c_start, c_end, rel) else {
                return Some(Self {
                    green: Arc::clone(&self.green),
                    base: self.base,
                    index: idx as u32,
                });
            };
            idx = child_idx;
        }
    }
}

/// Iterator over a contiguous slice of sibling [`InlineNode`]s.
#[derive(Clone)]
pub struct InlineSiblingsIter {
    green: Arc<GreenInlines>,
    base: usize,
    next_idx: u32,
    end_idx: u32,
}

impl Iterator for InlineSiblingsIter {
    type Item = InlineNode;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.next_idx >= self.end_idx {
            return None;
        }
        let idx = self.next_idx;
        self.next_idx += 1;
        Some(InlineNode {
            green: Arc::clone(&self.green),
            base: self.base,
            index: idx,
        })
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let rem = (self.end_idx - self.next_idx) as usize;
        (rem, Some(rem))
    }
}

impl DoubleEndedIterator for InlineSiblingsIter {
    #[inline]
    fn next_back(&mut self) -> Option<Self::Item> {
        if self.next_idx >= self.end_idx {
            return None;
        }
        self.end_idx -= 1;
        Some(InlineNode {
            green: Arc::clone(&self.green),
            base: self.base,
            index: self.end_idx,
        })
    }
}

impl ExactSizeIterator for InlineSiblingsIter {}
impl std::iter::FusedIterator for InlineSiblingsIter {}

/// Iterative pre-order iterator over every [`InlineNode`] in an [`InlineList`].
#[derive(Clone)]
pub struct InlineWalkIter {
    green: Arc<GreenInlines>,
    base: usize,
    stack: Vec<u32>,
}

impl Iterator for InlineWalkIter {
    type Item = InlineNode;

    fn next(&mut self) -> Option<Self::Item> {
        let idx = self.stack.pop()?;
        let entry = &self.green.entries[idx as usize];
        let c_start = entry.children_start;
        let c_end = c_start + entry.children_len;
        for c in (c_start..c_end).rev() {
            self.stack.push(c);
        }
        Some(InlineNode {
            green: Arc::clone(&self.green),
            base: self.base,
            index: idx,
        })
    }
}

fn inline_touching_best(
    entries: &[GreenInlineEntry],
    start: usize,
    end: usize,
    rel_offset: usize,
) -> Option<usize> {
    let slice = &entries[start..end];
    if slice.is_empty() {
        return None;
    }
    let pos = slice.partition_point(|e| e.range.end() <= rel_offset);
    if pos < slice.len() && slice[pos].range.start() <= rel_offset {
        return Some(start + pos);
    }
    if pos > 0 && slice[pos - 1].range.contains_inclusive(rel_offset) {
        return Some(start + pos - 1);
    }
    None
}

fn inline_enclosing(
    entries: &[GreenInlineEntry],
    start: usize,
    end: usize,
    rel_range: TextRange,
) -> Option<usize> {
    let slice = &entries[start..end];
    if slice.is_empty() {
        return None;
    }
    let pos = slice.partition_point(|e| e.range.end() <= rel_range.start());
    if pos < slice.len() {
        let r = slice[pos].range;
        if r.start() <= rel_range.start() && rel_range.end() <= r.end() {
            return Some(start + pos);
        }
    }
    None
}
