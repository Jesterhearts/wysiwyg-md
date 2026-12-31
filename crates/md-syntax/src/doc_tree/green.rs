//! Immutable, relative-offset green syntax nodes backed by persistent
//! `SumTree`s.
//!
//! Every `TextRange` stored inside a [`GreenNode`] or [`GreenInlines`] is
//! 0-based relative to that node's own start byte. Absolute byte offsets are
//! computed on demand by [`crate::doc_tree::red::SyntaxNode`] and
//! [`crate::doc_tree::red::InlineNode`], so unchanged subtrees are shared
//! across edits and undo/redo snapshots without cloning or shifting.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use crate::ast::Alert;
use crate::ast::Alignment;
use crate::ast::Block;
use crate::ast::BlockKind;
use crate::ast::CodeBlockKind;
use crate::ast::CodeLines;
use crate::ast::FrontmatterKind;
use crate::ast::HeadingAttributes;
use crate::ast::HeadingLevel;
use crate::ast::HeadingStyle;
use crate::ast::HtmlBlockKind;
use crate::ast::HtmlLine;
use crate::ast::Inline;
use crate::ast::InlineKind;
use crate::ast::LinkDef;
use crate::ast::LinkKind;
use crate::ast::ListItem;
use crate::ast::ListKind;
use crate::ast::TableRow;
use crate::ast::TaskMarker;
use crate::ast::TextLine;
use crate::ast_ops::shift_link_def;
use crate::block::TopListItemMeta;
use crate::block::parse_delimiter_row;
use crate::html::doc_tree::CrossBlockIndex;
use crate::html::doc_tree::IndexedHtml;
use crate::html::is_cross_block_tag_name;
use crate::inline::parse_inlines_with_extra_defs;
use crate::inline::parse_table_cell_inlines_with_extra_defs;
use crate::options::Options;
use crate::source::TextSource;
use crate::span::TextRange;
use crate::sum_tree::Item;
use crate::sum_tree::SumTree;
use crate::sum_tree::Summary;
use crate::text::LabelKey;
use crate::text::LineSpan;
use crate::text::advance_columns;

static NEXT_NODE_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_DEFS_KEY: AtomicU64 = AtomicU64::new(1);

/// Stable identity of an immutable green syntax node.
///
/// Unchanged green nodes keep the same `NodeId` across edits and across
/// snapshots, making `NodeId` suitable as a cache key for syntax highlighting
/// or layout measurements.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeId(u64);

impl NodeId {
    pub(crate) fn fresh() -> Self {
        Self(NEXT_NODE_ID.fetch_add(1, Ordering::Relaxed))
    }
}

pub(crate) fn fresh_defs_key() -> u64 {
    NEXT_DEFS_KEY.fetch_add(1, Ordering::Relaxed)
}

/// Bitmask summarizing which block and container kinds exist inside a subtree.
///
/// Propagated upward through every `SumTree<ChildSlot>` so queries such as
/// link-definition or footnote-definition collection skip subtrees that do not
/// contain the target kind in `O(1)`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ContentFlags(u32);

impl ContentFlags {
    pub const ALERT: Self = Self(1 << 4);
    pub const BLOCKQUOTE: Self = Self(1 << 3);
    pub const CODE_BLOCK: Self = Self(1 << 7);
    pub const EMPTY: Self = Self(0);
    pub const FOOTNOTE_DEF: Self = Self(1 << 12);
    pub const FRONTMATTER: Self = Self(1 << 0);
    /// Subtree contains a leaf with `]]>` capable of closing an active
    /// cross-block CDATA section.
    pub const HAS_CDATA_CLOSE: Self = Self(1 << 17);
    /// Subtree contains a leaf with `-->` or `--!>` capable of closing an
    /// active cross-block HTML comment.
    pub const HAS_COMMENT_CLOSE: Self = Self(1 << 16);
    /// Subtree contains a purely local HTML leaf (`MAY_HAVE_HTML` without
    /// `MAY_HAVE_CROSS_BLOCK_HTML`), allowing viewport queries backed by a
    /// cross-block index to skip pure Set A subtrees in `O(1)`.
    pub const HAS_LOCAL_ONLY_HTML: Self = Self(1 << 19);
    /// Subtree contains a leaf with `</` capable of closing an active
    /// cross-block raw-text element.
    pub const HAS_RAW_TAG_CLOSE: Self = Self(1 << 18);
    pub const HEADING: Self = Self(1 << 1);
    pub const HTML_BLOCK: Self = Self(1 << 9);
    pub const LINK_DEF: Self = Self(1 << 10);
    pub const LIST: Self = Self(1 << 5);
    /// Subtree contains an `HtmlBlock`, `Paragraph`, `Heading`, or `TableRow`
    /// with a cross-block HTML opener/closer (`<!--`, `<![`, `<?`, raw-text
    /// tags, `<code>`/`<kbd>`/`<pre>`, `<a>`, `<details>`/`<summary>`, or
    /// block container tags).
    pub const MAY_HAVE_CROSS_BLOCK_HTML: Self = Self(1 << 14);
    /// Subtree contains an `HtmlBlock`, `Paragraph`, `Heading`, or `TableRow`
    /// with a `<details` or `</details` tag candidate.
    pub const MAY_HAVE_DETAILS: Self = Self(1 << 15);
    /// Subtree contains an `HtmlBlock` or a `Paragraph`/`Heading`/`TableRow`
    /// containing `<`.
    pub const MAY_HAVE_HTML: Self = Self(1 << 13);
    pub const PARAGRAPH: Self = Self(1 << 2);
    pub const TABLE: Self = Self(1 << 11);
    pub const TASK_ITEM: Self = Self(1 << 6);
    pub const THEMATIC_BREAK: Self = Self(1 << 8);

    /// Returns the union of `self` and `other`.
    #[inline]
    pub const fn union(
        self,
        other: Self,
    ) -> Self {
        Self(self.0 | other.0)
    }

    /// Returns true if every bit in `other` is set in `self`.
    #[inline]
    pub const fn contains(
        self,
        other: Self,
    ) -> bool {
        (self.0 & other.0) == other.0
    }

    /// Returns true if `self` and `other` share at least one bit.
    #[inline]
    pub const fn intersects(
        self,
        other: Self,
    ) -> bool {
        (self.0 & other.0) != 0
    }

    /// Returns true if no flags are set.
    #[inline]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

/// Immutable per-snapshot document context shared by a `DocumentTree` and all
/// [`crate::doc_tree::red::SyntaxNode`]s derived from it.
///
/// Binding the source snapshot and document-wide reference definitions here
/// guarantees that lazy inline resolution always reads the exact text and
/// definitions matching the tree without re-hashing on cache hits.
pub(crate) struct TreeContext {
    pub(crate) defs_key: u64,
    pub(crate) options: Options,
    pub(crate) source: Arc<dyn TextSource + Send + Sync>,
    /// Semantic link reference definitions used for Phase-2 inline resolution
    /// (destinations and titles are always exact; spans may lag on offset-only
    /// edits so non-def keystrokes stay `O(1)`).
    pub(crate) link_defs: Arc<BTreeMap<LabelKey, LinkDef>>,
    /// Lazily refreshed exact-absolute-span link reference definitions
    /// returned by [`crate::doc_tree::DocumentTree::link_defs`].
    pub(crate) abs_link_defs: OnceLock<Arc<BTreeMap<LabelKey, LinkDef>>>,
    pub(crate) footnote_defs: Arc<BTreeSet<LabelKey>>,
    pub(crate) extra_link_defs: Option<Arc<BTreeMap<LabelKey, LinkDef>>>,
    pub(crate) extra_footnote_defs: Option<Arc<BTreeSet<LabelKey>>>,
    pub(crate) html_doc: OnceLock<Arc<IndexedHtml>>,
    pub(crate) cross_block_index: OnceLock<Arc<CrossBlockIndex>>,
    pub(crate) large_local_html_blocks: Mutex<HashMap<NodeId, Arc<IndexedHtml>>>,
}

/// Internal incremental-resync and top-level list-tightness flags aggregated
/// in [`ChildSummary`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SlotMeta(u8);

impl SlotMeta {
    pub(crate) const EMPTY: Self = Self(0);
    pub(crate) const HAS_CLEAN_ROOT_START: Self = Self(1 << 0);
    pub(crate) const IS_TOP_LEVEL_LIST: Self = Self(1 << 5);
    pub(crate) const LIST_ITEM_INTERNAL_BLANK: Self = Self(1 << 1);
    pub(crate) const LIST_ITEM_LEAD_GAP_BLANK: Self = Self(1 << 3);
    pub(crate) const LIST_ITEM_NON_ONE_ORDERED: Self = Self(1 << 4);
    pub(crate) const LIST_ITEM_TRAILING_BLANK: Self = Self(1 << 2);
    pub(crate) const TABLE_ROW_BODY_HAS_BARE_CR: Self = Self(1 << 6);
    pub(crate) const TABLE_ROW_GAP_HAS_BARE_CR: Self = Self(1 << 7);

    #[inline]
    pub(crate) const fn union(
        self,
        other: Self,
    ) -> Self {
        Self(self.0 | other.0)
    }

    #[inline]
    pub(crate) const fn contains(
        self,
        other: Self,
    ) -> bool {
        (self.0 & other.0) == other.0
    }

    #[inline]
    pub(crate) const fn intersects(
        self,
        other: Self,
    ) -> bool {
        (self.0 & other.0) != 0
    }

    #[inline]
    pub(crate) const fn without(
        self,
        other: Self,
    ) -> Self {
        Self(self.0 & !other.0)
    }
}

/// Clean-root boundary metadata stored on top-level `Document` child slots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SlotBoundary {
    /// Relative byte offset past the previous sibling's end (inside
    /// `lead_gap`) where a blank line first enters clean root state, or
    /// `u32::MAX` if no blank line inside `lead_gap` is clean at root.
    pub(crate) clean_root_gap_offset: u32,
    /// Bytes from this node's physical line start to `node`'s start when that
    /// physical line start is a clean root boundary (`stack.len() == 1`), or
    /// `u16::MAX` when this slot does not start at a clean root boundary.
    pub(crate) clean_root_indent: u16,
}

impl Default for SlotBoundary {
    fn default() -> Self {
        Self {
            clean_root_gap_offset: u32::MAX,
            clean_root_indent: u16::MAX,
        }
    }
}

impl SlotBoundary {
    #[inline]
    pub(crate) const fn has_clean_root_start(self) -> bool {
        self.clean_root_indent != u16::MAX
    }
}

/// Summary monoid stored on every node of a `SumTree<ChildSlot>`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ChildSummary {
    pub(crate) byte_len: usize,
    pub(crate) flags: ContentFlags,
    pub(crate) meta: SlotMeta,
}

impl Summary for ChildSummary {
    #[inline]
    fn add(
        self,
        other: Self,
    ) -> Self {
        Self {
            byte_len: self.byte_len + other.byte_len,
            flags: self.flags.union(other.flags),
            meta: self.meta.union(other.meta),
        }
    }
}

/// One child inside any container's `SumTree` (`Document`, `BlockQuote`,
/// `List`, `ListItem`, `FootnoteDefinition`, or `Table`).
///
/// Storing `boundary` fields directly inside `ChildSlot` alongside `meta`
/// lets the compiler pack `clean_root_gap_offset (4) + clean_root_indent (2) +
/// meta (1)` into a single 8-byte word (24 bytes total on 64-bit targets).
#[derive(Clone)]
pub(crate) struct ChildSlot {
    /// Byte gap from the previous sibling's end (or the parent container's
    /// start for child 0) to `node`'s start.
    pub(crate) lead_gap: usize,
    pub(crate) node: Arc<GreenNode>,
    pub(crate) clean_root_gap_offset: u32,
    pub(crate) clean_root_indent: u16,
    pub(crate) meta: SlotMeta,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<ChildSlot>() == 24);

impl ChildSlot {
    #[inline]
    pub(crate) fn with_meta(
        lead_gap: usize,
        node: Arc<GreenNode>,
        boundary: SlotBoundary,
        meta: SlotMeta,
    ) -> Self {
        Self {
            lead_gap,
            node,
            clean_root_gap_offset: boundary.clean_root_gap_offset,
            clean_root_indent: boundary.clean_root_indent,
            meta,
        }
    }

    #[inline]
    pub(crate) const fn boundary(&self) -> SlotBoundary {
        SlotBoundary {
            clean_root_gap_offset: self.clean_root_gap_offset,
            clean_root_indent: self.clean_root_indent,
        }
    }

    #[inline]
    pub(crate) fn set_boundary(
        &mut self,
        boundary: SlotBoundary,
    ) {
        self.clean_root_gap_offset = boundary.clean_root_gap_offset;
        self.clean_root_indent = boundary.clean_root_indent;
    }
}

impl Item for ChildSlot {
    type Summary = ChildSummary;

    #[inline]
    fn summary(&self) -> Self::Summary {
        let meta = if self.boundary().has_clean_root_start() {
            self.meta.union(SlotMeta::HAS_CLEAN_ROOT_START)
        } else {
            self.meta
        };
        ChildSummary {
            byte_len: self.lead_gap + self.node.byte_len,
            flags: self.node.flags,
            meta,
        }
    }
}

/// Cached lazy Phase-2 inline tree for a single `Paragraph` or `Heading`.
pub(crate) type InlineCache = Mutex<Option<(u64, Arc<GreenInlines>)>>;

/// Cached lazy Phase-2 inline trees for all cells of a single `TableRow`.
pub(crate) type TableRowInlinesCache = Mutex<Option<(u64, Arc<[Arc<GreenInlines>]>)>>;

pub(crate) struct GreenFrontmatter {
    pub(crate) kind: FrontmatterKind,
    pub(crate) open_fence: TextRange,
    pub(crate) body: TextRange,
    pub(crate) close_fence: TextRange,
    pub(crate) full_range: TextRange,
}

pub(crate) struct GreenHeading {
    pub(crate) level: HeadingLevel,
    pub(crate) style: HeadingStyle,
    /// True when the heading's `content.start()..marker.end()` slice contains
    /// a bare `\r` (not followed by `\n`). Computed once at Phase-1 parse time
    /// so Setext layout checks stay `O(1)` per redraw without rescanning.
    pub(crate) has_bare_cr: bool,
    pub(crate) marker: TextRange,
    pub(crate) content: TextRange,
    pub(crate) lines: Arc<[TextLine]>,
    pub(crate) closing_marker: Option<TextRange>,
    pub(crate) attributes: Option<HeadingAttributes>,
    pub(crate) inlines: InlineCache,
}

/// Incremental resync and tightness metadata stored on top-level `ListItem`s.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TopLevelListItemMeta {
    pub(crate) item_kind: ListKind,
    /// Bytes from this item's physical line start to `item.range.start()`.
    pub(crate) line_lead_bytes: u16,
    /// Byte length from `item.range.start()` to the end of its opening line
    /// (including trailing line ending when present).
    pub(crate) first_line_len: u32,
    /// Visual column indentation (`0..=3`) of this item's marker.
    pub(crate) leading_indent: u8,
    /// True when this item's opener can interrupt an open paragraph per
    /// CommonMark 5.2 (excluding GFM table delimiter rows).
    pub(crate) can_interrupt_paragraph: bool,
}

pub(crate) struct GreenListItem {
    pub(crate) marker: TextRange,
    pub(crate) content_col: usize,
    pub(crate) indent_cols: usize,
    pub(crate) marker_width: usize,
    pub(crate) has_marker_ws: bool,
    pub(crate) has_same_line_container: bool,
    pub(crate) task: Option<TaskMarker>,
    pub(crate) top_meta: Option<TopLevelListItemMeta>,
    pub(crate) children: SumTree<ChildSlot>,
}

pub(crate) struct GreenCodeBlock {
    pub(crate) kind: CodeBlockKind,
    pub(crate) lines: CodeLines,
}

pub(crate) struct GreenTable {
    pub(crate) alignments: Arc<[Alignment]>,
    pub(crate) delimiter_range: TextRange,
    /// True when the bytes after the last `TableRow` (including the delimiter
    /// row on header-only tables, or a trailing bare `\r`) contain a bare `\r`
    /// not followed by `\n`.
    pub(crate) tail_has_bare_cr: bool,
    /// Child 0 is the header `TableRow`; children `1..` are body `TableRow`s.
    pub(crate) rows: SumTree<ChildSlot>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct GreenTableCell {
    pub(crate) range: TextRange,
    pub(crate) content: TextRange,
}

pub(crate) struct GreenFootnoteDef {
    pub(crate) label: Arc<str>,
    pub(crate) label_range: TextRange,
    pub(crate) marker_range: TextRange,
    pub(crate) children: SumTree<ChildSlot>,
}

/// Payload for an immutable, 0-based relative-offset [`GreenNode`].
pub(crate) enum GreenKind {
    Document {
        children: SumTree<ChildSlot>,
    },
    Frontmatter(Box<GreenFrontmatter>),
    Heading(Box<GreenHeading>),
    Paragraph {
        lines: Arc<[TextLine]>,
        inlines: InlineCache,
    },
    BlockQuote {
        marker_ranges: Arc<[TextRange]>,
        alert: Option<Alert>,
        children: SumTree<ChildSlot>,
    },
    List {
        kind: ListKind,
        tight: bool,
        auto_numbered: bool,
        items: SumTree<ChildSlot>,
    },
    ListItem(Box<GreenListItem>),
    CodeBlock(Box<GreenCodeBlock>),
    HtmlBlock {
        kind: HtmlBlockKind,
        lines: Arc<[HtmlLine]>,
    },
    Table(Box<GreenTable>),
    TableRow {
        is_header: bool,
        has_leading_pipe: bool,
        cells: Arc<[GreenTableCell]>,
        cell_inlines: TableRowInlinesCache,
    },
    FootnoteDefinition(Box<GreenFootnoteDef>),
    LinkDefinition(Box<LinkDef>),
    ThematicBreak {
        marker: TextRange,
    },
}

/// Immutable, 0-based relative-offset block or container syntax node.
pub(crate) struct GreenNode {
    pub(crate) id: NodeId,
    pub(crate) byte_len: usize,
    pub(crate) flags: ContentFlags,
    pub(crate) kind: GreenKind,
}

impl GreenNode {
    /// Returns the child `SumTree` when this node is a container (`Document`,
    /// `BlockQuote`, `List`, `ListItem`, `FootnoteDefinition`, or `Table`).
    #[inline]
    pub(crate) fn child_tree(&self) -> Option<&SumTree<ChildSlot>> {
        match &self.kind {
            GreenKind::Document { children } | GreenKind::BlockQuote { children, .. } => {
                Some(children)
            }
            GreenKind::List { items, .. } => Some(items),
            GreenKind::ListItem(item) => Some(&item.children),
            GreenKind::FootnoteDefinition(fn_def) => Some(&fn_def.children),
            GreenKind::Table(table) => Some(&table.rows),
            GreenKind::Frontmatter(_)
            | GreenKind::Heading(_)
            | GreenKind::Paragraph { .. }
            | GreenKind::CodeBlock(_)
            | GreenKind::HtmlBlock { .. }
            | GreenKind::TableRow { .. }
            | GreenKind::LinkDefinition(_)
            | GreenKind::ThematicBreak { .. } => None,
        }
    }

    #[inline]
    fn take_child_tree(&mut self) -> Option<SumTree<ChildSlot>> {
        match &mut self.kind {
            GreenKind::Document { children } | GreenKind::BlockQuote { children, .. } => {
                Some(std::mem::take(children))
            }
            GreenKind::List { items, .. } => Some(std::mem::take(items)),
            GreenKind::ListItem(item) => Some(std::mem::take(&mut item.children)),
            GreenKind::FootnoteDefinition(fn_def) => Some(std::mem::take(&mut fn_def.children)),
            GreenKind::Table(table) => Some(std::mem::take(&mut table.rows)),
            GreenKind::Frontmatter(_)
            | GreenKind::Heading(_)
            | GreenKind::Paragraph { .. }
            | GreenKind::CodeBlock(_)
            | GreenKind::HtmlBlock { .. }
            | GreenKind::TableRow { .. }
            | GreenKind::LinkDefinition(_)
            | GreenKind::ThematicBreak { .. } => None,
        }
    }
}

impl Drop for GreenNode {
    fn drop(&mut self) {
        let Some(first_tree) = self.take_child_tree() else {
            return;
        };
        let mut stack = Vec::new();
        first_tree.drain_unique_items_into(&mut stack);
        while let Some(slot) = stack.pop() {
            let Ok(mut owned) = Arc::try_unwrap(slot.node) else {
                continue;
            };
            if let Some(tree) = owned.take_child_tree() {
                tree.drain_unique_items_into(&mut stack);
            }
            // `owned` now has an empty child tree so dropping it does not
            // recurse.
        }
    }
}

/// Sentinel index for missing parent in [`GreenInlines`].
pub(crate) const NO_INLINE_INDEX: u32 = u32::MAX;

/// Public inline payload exposed by [`crate::doc_tree::red::InlineNode::kind`].
///
/// This enum intentionally omits relative `TextRange` fields so callers never
/// mix unshifted relative spans with absolute document offsets. Use the
/// absolute-range accessors on [`crate::doc_tree::red::InlineNode`] such as
/// `range()`, `code_span_content_range()`, `link_label_range()`,
/// `link_ref_label_range()`, `delimiter_ranges()`, and `content_range()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InlineNodeKind {
    Text,
    Escape {
        ch: char,
    },
    Entity {
        decoded: Arc<str>,
    },
    SoftBreak,
    HardBreak {
        backslash: bool,
    },
    CodeSpan {
        ticks: usize,
        value: Arc<str>,
    },
    Emphasis {
        marker: u8,
    },
    Strong {
        marker: u8,
    },
    Strikethrough {
        marker_len: usize,
    },
    Superscript,
    Subscript,
    Insert,
    Highlight,
    Link {
        kind: LinkKind,
        destination: Arc<str>,
        title: Option<Arc<str>>,
    },
    Image {
        kind: LinkKind,
        destination: Arc<str>,
        title: Option<Arc<str>>,
    },
    FootnoteReference {
        label: Arc<str>,
    },
    InlineHtml,
    InlineMath {
        latex: Arc<str>,
    },
    DisplayMath {
        latex: Arc<str>,
    },
}

/// Private 0-based relative sub-ranges kept out of public [`InlineNodeKind`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GreenInlineSpans {
    None,
    CodeSpan {
        content_range: TextRange,
    },
    LinkLike {
        label_range: Option<TextRange>,
        ref_label_range: Option<TextRange>,
    },
}

/// Compact per-inline structural flags propagated bottom-up in
/// [`GreenInlines`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct InlineFlags(u8);

impl InlineFlags {
    pub(crate) const EMPTY: Self = Self(0);
    /// This inline or a descendant is an `Image`, non-empty `InlineMath`, or
    /// non-empty `DisplayMath`.
    pub(crate) const HAS_IMAGE_OR_MATH: Self = Self(1 << 1);
    /// This inline or a non-image-alt descendant is
    /// `InlineNodeKind::InlineHtml`.
    pub(crate) const HAS_INLINE_HTML: Self = Self(1 << 2);
    /// This inline's range spans a line break (`\n` or `\r`).
    pub(crate) const HAS_LINE_BREAK: Self = Self(1 << 0);

    #[inline]
    pub(crate) const fn union(
        self,
        other: Self,
    ) -> Self {
        Self(self.0 | other.0)
    }

    #[inline]
    pub(crate) const fn contains(
        self,
        other: Self,
    ) -> bool {
        (self.0 & other.0) == other.0
    }
}

pub(crate) struct GreenInlineEntry {
    pub(crate) range: TextRange,
    pub(crate) kind: InlineNodeKind,
    pub(crate) spans: GreenInlineSpans,
    pub(crate) parent: u32,
    pub(crate) children_start: u32,
    pub(crate) children_len: u32,
    pub(crate) flags: InlineFlags,
}

/// Flat BFS-ordered inline arena with 0-based relative ranges.
///
/// Storing each node's children contiguously in `entries` enables `O(1)`
/// parent, sibling, and indexed child access alongside `O(log M)` binary
/// search for `inline_at_offset` and `covering_inline`.
pub(crate) struct GreenInlines {
    pub(crate) entries: Vec<GreenInlineEntry>,
    pub(crate) root_count: u32,
    /// True if any inline in this arena is an `Image`, non-empty `InlineMath`,
    /// or non-empty `DisplayMath` node. Computed once at Phase-2 construction
    /// so viewport queries can skip image/math scans on plain formatted
    /// paragraphs in O(1).
    pub(crate) has_image_or_math: bool,
}

fn range_has_line_break_in_text_lines(
    lines: &[TextLine],
    range: TextRange,
) -> bool {
    if range.is_empty() {
        return false;
    }
    let idx = lines.partition_point(|l| l.range.end() <= range.start());
    !lines
        .get(idx)
        .is_some_and(|l| l.range.start() <= range.start() && range.end() <= l.range.end())
}

fn inline_own_flags(
    kind: &InlineNodeKind,
    range: TextRange,
    lines: Option<&[TextLine]>,
) -> InlineFlags {
    let mut flags = InlineFlags::EMPTY;
    if lines.is_some_and(|ls| range_has_line_break_in_text_lines(ls, range)) {
        flags = flags.union(InlineFlags::HAS_LINE_BREAK);
    }
    match kind {
        InlineNodeKind::Image { .. } => {
            flags = flags.union(InlineFlags::HAS_IMAGE_OR_MATH);
        }
        InlineNodeKind::InlineMath { latex } if !latex.trim().is_empty() && range.len() > 2 => {
            flags = flags.union(InlineFlags::HAS_IMAGE_OR_MATH);
        }
        InlineNodeKind::DisplayMath { latex } if !latex.trim().is_empty() && range.len() > 4 => {
            flags = flags.union(InlineFlags::HAS_IMAGE_OR_MATH);
        }
        InlineNodeKind::InlineHtml => {
            flags = flags.union(InlineFlags::HAS_INLINE_HTML);
        }
        _ => {}
    }
    flags
}

impl GreenInlines {
    /// Converts a Phase-2 `Vec<Inline>` (with 0-based ranges relative to the
    /// owning leaf block or table row) into a flat BFS [`GreenInlines`] arena
    /// iteratively without recursion.
    pub(crate) fn from_inlines(
        inlines: Vec<Inline>,
        lines: Option<&[TextLine]>,
    ) -> Self {
        let mut entries = Vec::with_capacity(inlines.len());
        let mut queue: VecDeque<(usize, Vec<Inline>)> = VecDeque::new();
        let mut has_image_or_math = false;

        for mut inline in inlines {
            let idx = entries.len();
            let raw_kind = std::mem::replace(&mut inline.kind, InlineKind::Text);
            let (kind, spans, children) = split_ast_inline(raw_kind);
            let flags = inline_own_flags(&kind, inline.range, lines);
            if flags.contains(InlineFlags::HAS_IMAGE_OR_MATH) {
                has_image_or_math = true;
            }
            entries.push(GreenInlineEntry {
                range: inline.range,
                kind,
                spans,
                parent: NO_INLINE_INDEX,
                children_start: 0,
                children_len: 0,
                flags,
            });
            if !children.is_empty() {
                queue.push_back((idx, children));
            }
        }
        let root_count = u32::try_from(entries.len()).expect("inline arena exceeds u32 capacity");

        while let Some((parent_idx, children)) = queue.pop_front() {
            let start = u32::try_from(entries.len()).expect("inline arena exceeds u32 capacity");
            let len = u32::try_from(children.len()).expect("inline arena exceeds u32 capacity");
            entries[parent_idx].children_start = start;
            entries[parent_idx].children_len = len;

            for mut child in children {
                let child_idx = entries.len();
                let raw_kind = std::mem::replace(&mut child.kind, InlineKind::Text);
                let (kind, spans, grand_children) = split_ast_inline(raw_kind);
                let flags = inline_own_flags(&kind, child.range, lines);
                if flags.contains(InlineFlags::HAS_IMAGE_OR_MATH) {
                    has_image_or_math = true;
                }
                entries.push(GreenInlineEntry {
                    range: child.range,
                    kind,
                    spans,
                    parent: parent_idx as u32,
                    children_start: 0,
                    children_len: 0,
                    flags,
                });
                if !grand_children.is_empty() {
                    queue.push_back((child_idx, grand_children));
                }
            }
        }
        assert!(
            entries.len() < NO_INLINE_INDEX as usize,
            "inline arena exceeds u32 capacity"
        );

        // Propagate subtree `HAS_IMAGE_OR_MATH` and `HAS_INLINE_HTML` flags
        // bottom-up in reverse BFS order (every child lies strictly after its
        // parent). Inline HTML inside image alt text is inactive, so `Image`
        // nodes only propagate `HAS_IMAGE_OR_MATH` upward.
        for idx in (0..entries.len()).rev() {
            let parent = entries[idx].parent;
            if parent == NO_INLINE_INDEX {
                continue;
            }
            let child_flags = entries[idx].flags;
            let mut propagate = InlineFlags::EMPTY;
            if child_flags.contains(InlineFlags::HAS_IMAGE_OR_MATH) {
                propagate = propagate.union(InlineFlags::HAS_IMAGE_OR_MATH);
            }
            if !matches!(entries[parent as usize].kind, InlineNodeKind::Image { .. })
                && !matches!(entries[idx].kind, InlineNodeKind::Image { .. })
                && child_flags.contains(InlineFlags::HAS_INLINE_HTML)
            {
                propagate = propagate.union(InlineFlags::HAS_INLINE_HTML);
            }
            if propagate != InlineFlags::EMPTY {
                entries[parent as usize].flags = entries[parent as usize].flags.union(propagate);
            }
        }

        Self {
            entries,
            root_count,
            has_image_or_math,
        }
    }

    /// Reconstructs an owned `Vec<Inline>` for the sibling slice
    /// `start..start + len` with absolute ranges shifted by `base` iteratively
    /// without recursion, allocating only for the requested subtree.
    pub(crate) fn to_inlines_slice(
        &self,
        base: usize,
        start: usize,
        len: usize,
    ) -> Vec<Inline> {
        if len == 0 || self.entries.is_empty() {
            return Vec::new();
        }
        // Collect only the requested sibling slice and its descendants in BFS
        // order so unrelated sibling subtrees are never allocated or visited.
        let mut order: Vec<usize> = Vec::with_capacity(len);
        order.extend(start..start + len);
        let mut child_starts: Vec<usize> = Vec::with_capacity(len);
        let mut cursor = 0usize;
        while cursor < order.len() {
            let entry = &self.entries[order[cursor]];
            let c_start = entry.children_start as usize;
            let c_end = c_start + entry.children_len as usize;
            child_starts.push(order.len());
            order.extend(c_start..c_end);
            cursor += 1;
        }
        // Every parent's children sit strictly after the parent in `order`, so
        // iterating in reverse materializes every child before its parent.
        let mut built: Vec<Option<Inline>> = vec![None; order.len()];
        for pos in (0..order.len()).rev() {
            let entry = &self.entries[order[pos]];
            let c_len = entry.children_len as usize;
            let c_pos = child_starts[pos];
            let mut children = Vec::with_capacity(c_len);
            for slot in &mut built[c_pos..c_pos + c_len] {
                children.push(slot.take().expect("BFS child materialized before parent"));
            }
            built[pos] = Some(Inline {
                range: entry.range.offset_by(base),
                kind: entry.to_ast_kind(base, children),
            });
        }
        (0..len)
            .map(|i| built[i].take().expect("slice inline materialized"))
            .collect()
    }

    /// Reconstructs an owned `Vec<Inline>` for the top-level roots with
    /// absolute ranges shifted by `base` iteratively without recursion.
    pub(crate) fn to_inlines(
        &self,
        base: usize,
    ) -> Vec<Inline> {
        self.to_inlines_slice(base, 0, self.root_count as usize)
    }
}

impl GreenInlineEntry {
    fn to_ast_kind(
        &self,
        base: usize,
        children: Vec<Inline>,
    ) -> InlineKind {
        match &self.kind {
            InlineNodeKind::Text => InlineKind::Text,
            InlineNodeKind::Escape { ch } => InlineKind::Escape { ch: *ch },
            InlineNodeKind::Entity { decoded } => InlineKind::Entity {
                decoded: decoded.to_string(),
            },
            InlineNodeKind::SoftBreak => InlineKind::SoftBreak,
            InlineNodeKind::HardBreak { backslash } => InlineKind::HardBreak {
                backslash: *backslash,
            },
            InlineNodeKind::CodeSpan { ticks, value } => {
                let content_range = match self.spans {
                    GreenInlineSpans::CodeSpan { content_range } => content_range.offset_by(base),
                    _ => unreachable!("CodeSpan entry always stores CodeSpan spans"),
                };
                InlineKind::CodeSpan {
                    ticks: *ticks,
                    content_range,
                    value: value.to_string(),
                }
            }
            InlineNodeKind::Emphasis { marker } => InlineKind::Emphasis {
                marker: *marker,
                children,
            },
            InlineNodeKind::Strong { marker } => InlineKind::Strong {
                marker: *marker,
                children,
            },
            InlineNodeKind::Strikethrough { marker_len } => InlineKind::Strikethrough {
                marker_len: *marker_len,
                children,
            },
            InlineNodeKind::Superscript => InlineKind::Superscript { children },
            InlineNodeKind::Subscript => InlineKind::Subscript { children },
            InlineNodeKind::Insert => InlineKind::Insert { children },
            InlineNodeKind::Highlight => InlineKind::Highlight { children },
            InlineNodeKind::Link {
                kind,
                destination,
                title,
            } => {
                let (label_range, ref_label_range) = match self.spans {
                    GreenInlineSpans::LinkLike {
                        label_range,
                        ref_label_range,
                    } => (
                        label_range.map(|r| r.offset_by(base)),
                        ref_label_range.map(|r| r.offset_by(base)),
                    ),
                    _ => unreachable!("Link entry always stores LinkLike spans"),
                };
                InlineKind::Link {
                    kind: *kind,
                    label_range,
                    ref_label_range,
                    destination: Arc::clone(destination),
                    title: title.as_ref().map(Arc::clone),
                    children,
                }
            }
            InlineNodeKind::Image {
                kind,
                destination,
                title,
            } => {
                let (label_range, ref_label_range) = match self.spans {
                    GreenInlineSpans::LinkLike {
                        label_range,
                        ref_label_range,
                    } => (
                        label_range.map(|r| r.offset_by(base)),
                        ref_label_range.map(|r| r.offset_by(base)),
                    ),
                    _ => unreachable!("Image entry always stores LinkLike spans"),
                };
                InlineKind::Image {
                    kind: *kind,
                    label_range,
                    ref_label_range,
                    destination: Arc::clone(destination),
                    title: title.as_ref().map(Arc::clone),
                    children,
                }
            }
            InlineNodeKind::FootnoteReference { label } => InlineKind::FootnoteReference {
                label: label.to_string(),
            },
            InlineNodeKind::InlineHtml => InlineKind::InlineHtml,
            InlineNodeKind::InlineMath { latex } => InlineKind::InlineMath {
                latex: latex.to_string(),
            },
            InlineNodeKind::DisplayMath { latex } => InlineKind::DisplayMath {
                latex: latex.to_string(),
            },
        }
    }
}

fn split_ast_inline(kind: InlineKind) -> (InlineNodeKind, GreenInlineSpans, Vec<Inline>) {
    match kind {
        InlineKind::Text => (InlineNodeKind::Text, GreenInlineSpans::None, Vec::new()),
        InlineKind::Escape { ch } => (
            InlineNodeKind::Escape { ch },
            GreenInlineSpans::None,
            Vec::new(),
        ),
        InlineKind::Entity { decoded } => (
            InlineNodeKind::Entity {
                decoded: Arc::from(decoded),
            },
            GreenInlineSpans::None,
            Vec::new(),
        ),
        InlineKind::SoftBreak => (
            InlineNodeKind::SoftBreak,
            GreenInlineSpans::None,
            Vec::new(),
        ),
        InlineKind::HardBreak { backslash } => (
            InlineNodeKind::HardBreak { backslash },
            GreenInlineSpans::None,
            Vec::new(),
        ),
        InlineKind::CodeSpan {
            ticks,
            content_range,
            value,
        } => (
            InlineNodeKind::CodeSpan {
                ticks,
                value: Arc::from(value),
            },
            GreenInlineSpans::CodeSpan { content_range },
            Vec::new(),
        ),
        InlineKind::Emphasis { marker, children } => (
            InlineNodeKind::Emphasis { marker },
            GreenInlineSpans::None,
            children,
        ),
        InlineKind::Strong { marker, children } => (
            InlineNodeKind::Strong { marker },
            GreenInlineSpans::None,
            children,
        ),
        InlineKind::Strikethrough {
            marker_len,
            children,
        } => (
            InlineNodeKind::Strikethrough { marker_len },
            GreenInlineSpans::None,
            children,
        ),
        InlineKind::Superscript { children } => (
            InlineNodeKind::Superscript,
            GreenInlineSpans::None,
            children,
        ),
        InlineKind::Subscript { children } => {
            (InlineNodeKind::Subscript, GreenInlineSpans::None, children)
        }
        InlineKind::Insert { children } => {
            (InlineNodeKind::Insert, GreenInlineSpans::None, children)
        }
        InlineKind::Highlight { children } => {
            (InlineNodeKind::Highlight, GreenInlineSpans::None, children)
        }
        InlineKind::Link {
            kind,
            label_range,
            ref_label_range,
            destination,
            title,
            children,
        } => (
            InlineNodeKind::Link {
                kind,
                destination,
                title,
            },
            GreenInlineSpans::LinkLike {
                label_range,
                ref_label_range,
            },
            children,
        ),
        InlineKind::Image {
            kind,
            label_range,
            ref_label_range,
            destination,
            title,
            children,
        } => (
            InlineNodeKind::Image {
                kind,
                destination,
                title,
            },
            GreenInlineSpans::LinkLike {
                label_range,
                ref_label_range,
            },
            children,
        ),
        InlineKind::FootnoteReference { label } => (
            InlineNodeKind::FootnoteReference {
                label: Arc::from(label),
            },
            GreenInlineSpans::None,
            Vec::new(),
        ),
        InlineKind::InlineHtml => (
            InlineNodeKind::InlineHtml,
            GreenInlineSpans::None,
            Vec::new(),
        ),
        InlineKind::InlineMath { latex } => (
            InlineNodeKind::InlineMath {
                latex: Arc::from(latex),
            },
            GreenInlineSpans::None,
            Vec::new(),
        ),
        InlineKind::DisplayMath { latex } => (
            InlineNodeKind::DisplayMath {
                latex: Arc::from(latex),
            },
            GreenInlineSpans::None,
            Vec::new(),
        ),
    }
}

/// Resolves and caches Phase-2 inlines for a single `Paragraph` or `Heading`.
///
/// Cache hits return an `Arc::clone` without touching `ctx.source`.
pub(crate) fn resolve_leaf_inlines(
    cache: &InlineCache,
    lines: &[TextLine],
    leaf_base: usize,
    leaf_byte_len: usize,
    ctx: &TreeContext,
) -> Arc<GreenInlines> {
    {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((cached_key, cached)) = guard.as_ref()
            && *cached_key == ctx.defs_key
        {
            return Arc::clone(cached);
        }
    }

    let slice = ctx
        .source
        .slice_range(TextRange::new(leaf_base, leaf_base + leaf_byte_len));
    let parsed = parse_inlines_with_extra_defs(
        &slice,
        lines,
        &ctx.link_defs,
        &ctx.footnote_defs,
        ctx.extra_link_defs.as_deref(),
        ctx.extra_footnote_defs.as_deref(),
        ctx.options,
    );
    let built = Arc::new(GreenInlines::from_inlines(parsed, Some(lines)));

    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((cached_key, cached)) = guard.as_ref()
        && *cached_key == ctx.defs_key
    {
        return Arc::clone(cached);
    }
    *guard = Some((ctx.defs_key, Arc::clone(&built)));
    built
}

/// Resolves and caches Phase-2 inlines for every cell in a `TableRow` in one
/// slice read.
///
/// Cache hits return an `Arc::clone` without touching `ctx.source`.
pub(crate) fn resolve_table_row_inlines(
    cache: &TableRowInlinesCache,
    cells: &[GreenTableCell],
    row_base: usize,
    row_byte_len: usize,
    ctx: &TreeContext,
) -> Arc<[Arc<GreenInlines>]> {
    {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((cached_key, cached)) = guard.as_ref()
            && *cached_key == ctx.defs_key
        {
            return Arc::clone(cached);
        }
    }

    let slice = ctx
        .source
        .slice_range(TextRange::new(row_base, row_base + row_byte_len));
    let parsed_cells: Vec<Arc<GreenInlines>> = cells
        .iter()
        .map(|cell| {
            let parsed = parse_table_cell_inlines_with_extra_defs(
                &slice,
                cell.content,
                &ctx.link_defs,
                &ctx.footnote_defs,
                ctx.extra_link_defs.as_deref(),
                ctx.extra_footnote_defs.as_deref(),
                ctx.options,
            );
            Arc::new(GreenInlines::from_inlines(parsed, None))
        })
        .collect();
    let built: Arc<[Arc<GreenInlines>]> = Arc::from(parsed_cells);

    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((cached_key, cached)) = guard.as_ref()
        && *cached_key == ctx.defs_key
    {
        return Arc::clone(cached);
    }
    *guard = Some((ctx.defs_key, Arc::clone(&built)));
    built
}

/// Builds a uniform `Document` [`GreenNode`] iteratively from Phase-1
/// [`Block`]s along with the earliest clean-root offset in the trailing blank
/// tail (if any).
pub(crate) fn build_document_green(
    source: &str,
    lines: &[LineSpan],
    blocks: Vec<Block>,
    root_clean_offsets: &[usize],
    top_list_item_meta: &[TopListItemMeta],
    options: Options,
    doc_len: usize,
) -> (Arc<GreenNode>, Option<usize>) {
    let slots = build_top_level_slots(
        source,
        lines,
        blocks,
        root_clean_offsets,
        top_list_item_meta,
        options,
    );
    let last_end = slots.iter().map(|s| s.lead_gap + s.node.byte_len).sum();
    let trailing_clean = find_clean_root_in_gap(root_clean_offsets, last_end, doc_len);
    let children = SumTree::from_items(slots);
    let flags = children.summary().flags;
    let root = Arc::new(GreenNode {
        id: NodeId::fresh(),
        byte_len: doc_len,
        flags,
        kind: GreenKind::Document { children },
    });
    (root, trailing_clean)
}

/// Converts top-level Phase-1 `blocks` parsed from `source` (`0..source.len()`)
/// into `ChildSlot`s carrying exact `SlotBoundary` and top-level `ListItem`
/// metadata.
pub(crate) fn build_top_level_slots(
    source: &str,
    lines: &[LineSpan],
    blocks: Vec<Block>,
    root_clean_offsets: &[usize],
    top_list_item_meta: &[TopListItemMeta],
    options: Options,
) -> Vec<ChildSlot> {
    if blocks.is_empty() {
        return Vec::new();
    }
    let mut frames = vec![BuildFrame {
        parent_lead_gap: 0,
        parent_boundary: SlotBoundary::default(),
        parent_meta: SlotMeta::EMPTY,
        cursor: 0,
        pending: blocks.into_iter().rev().map(PendingChild::Block).collect(),
        slots: Vec::new(),
        kind: FrameKind::RootCollector,
    }];
    let mut list_meta_cursor = 0usize;

    loop {
        let is_root_frame = matches!(
            frames.last().expect("frame exists").kind,
            FrameKind::RootCollector
        );
        let is_top_list_frame = matches!(
            frames.last().expect("frame exists").kind,
            FrameKind::List {
                is_top_level: true,
                ..
            }
        );
        let next = frames
            .last_mut()
            .expect("root frame always exists")
            .pending
            .pop();

        match next {
            Some(PendingChild::Block(mut block)) => {
                let frame = frames.last_mut().expect("frame exists");
                let prev_end = frame.cursor;
                let start = block.range.start();
                let end = block.range.end();
                let lead_gap = start
                    .checked_sub(prev_end)
                    .expect("block starts before previous sibling or container start");
                frame.cursor = end;
                let byte_len = end - start;
                let boundary = if is_root_frame {
                    compute_slot_boundary(lines, root_clean_offsets, prev_end, start)
                } else {
                    SlotBoundary::default()
                };
                let raw_kind = std::mem::replace(
                    &mut block.kind,
                    BlockKind::ThematicBreak {
                        marker: TextRange::empty(0),
                    },
                );

                match raw_kind {
                    BlockKind::BlockQuote {
                        marker_ranges,
                        alert,
                        children,
                    } => {
                        let rel_markers: Vec<TextRange> = marker_ranges
                            .into_iter()
                            .map(|r| rel_range(r, start))
                            .collect();
                        let rel_alert = alert.map(|a| Alert {
                            kind: a.kind,
                            marker: rel_range(a.marker, start),
                        });
                        frames.push(BuildFrame {
                            parent_lead_gap: lead_gap,
                            parent_boundary: boundary,
                            parent_meta: SlotMeta::EMPTY,
                            cursor: start,
                            pending: children
                                .into_iter()
                                .rev()
                                .map(PendingChild::Block)
                                .collect(),
                            slots: Vec::new(),
                            kind: FrameKind::BlockQuote {
                                byte_len,
                                marker_ranges: Arc::from(rel_markers),
                                alert: rel_alert,
                            },
                        });
                    }
                    BlockKind::List {
                        kind,
                        tight,
                        auto_numbered,
                        items,
                    } => {
                        let parent_meta = if is_root_frame {
                            SlotMeta::IS_TOP_LEVEL_LIST
                        } else {
                            SlotMeta::EMPTY
                        };
                        frames.push(BuildFrame {
                            parent_lead_gap: lead_gap,
                            parent_boundary: boundary,
                            parent_meta,
                            cursor: start,
                            pending: items
                                .into_iter()
                                .rev()
                                .map(PendingChild::ListItem)
                                .collect(),
                            slots: Vec::new(),
                            kind: FrameKind::List {
                                byte_len,
                                kind,
                                tight,
                                auto_numbered,
                                is_top_level: is_root_frame,
                            },
                        });
                    }
                    BlockKind::FootnoteDefinition {
                        label,
                        label_range,
                        marker_range,
                        children,
                    } => {
                        frames.push(BuildFrame {
                            parent_lead_gap: lead_gap,
                            parent_boundary: boundary,
                            parent_meta: SlotMeta::EMPTY,
                            cursor: start,
                            pending: children
                                .into_iter()
                                .rev()
                                .map(PendingChild::Block)
                                .collect(),
                            slots: Vec::new(),
                            kind: FrameKind::FootnoteDefinition {
                                byte_len,
                                label: Arc::from(label),
                                label_range: rel_range(label_range, start),
                                marker_range: rel_range(marker_range, start),
                            },
                        });
                    }
                    leaf_kind => {
                        let node = build_leaf_green(source, start, byte_len, leaf_kind);
                        frame.slots.push(ChildSlot::with_meta(
                            lead_gap,
                            node,
                            boundary,
                            SlotMeta::EMPTY,
                        ));
                    }
                }
            }
            Some(PendingChild::ListItem(mut item)) => {
                let frame = frames.last_mut().expect("frame exists");
                let prev_end = frame.cursor;
                let item_index = frame.slots.len();
                let start = item.range.start();
                let end = item.range.end();
                let lead_gap = start
                    .checked_sub(prev_end)
                    .expect("list item starts before previous sibling or list start");
                frame.cursor = end;
                let byte_len = end - start;
                let (top_meta, slot_meta) = if is_top_list_frame {
                    let list_kind = match frame.kind {
                        FrameKind::List { kind, .. } => kind,
                        _ => unreachable!(),
                    };
                    let next_item_line_start = frame
                        .pending
                        .last()
                        .and_then(|p| match p {
                            PendingChild::ListItem(next_item) => {
                                Some(line_start_for_offset(lines, next_item.range.start()))
                            }
                            PendingChild::Block(_) => None,
                        })
                        .unwrap_or(source.len());
                    compute_top_list_item_meta(
                        source,
                        lines,
                        &item,
                        list_kind,
                        item_index,
                        prev_end,
                        next_item_line_start,
                        top_list_item_meta,
                        &mut list_meta_cursor,
                        options,
                    )
                } else {
                    (None, SlotMeta::EMPTY)
                };
                let rel_task = item.task.map(|t| TaskMarker {
                    range: rel_range(t.range, start),
                    state: t.state,
                });
                let children = std::mem::take(&mut item.children);
                frames.push(BuildFrame {
                    parent_lead_gap: lead_gap,
                    parent_boundary: SlotBoundary::default(),
                    parent_meta: slot_meta,
                    cursor: start,
                    pending: children
                        .into_iter()
                        .rev()
                        .map(PendingChild::Block)
                        .collect(),
                    slots: Vec::new(),
                    kind: FrameKind::ListItem {
                        byte_len,
                        marker: rel_range(item.marker, start),
                        content_col: item.content_col,
                        indent_cols: item.indent_cols,
                        marker_width: item.marker_width,
                        has_marker_ws: item.has_marker_ws,
                        has_same_line_container: item.has_same_line_container,
                        task: rel_task,
                        top_meta,
                    },
                });
            }
            None => {
                let finished = frames.pop().expect("frame exists");
                if matches!(finished.kind, FrameKind::RootCollector) {
                    return finished.slots;
                }
                let lead_gap = finished.parent_lead_gap;
                let boundary = finished.parent_boundary;
                let meta = finished.parent_meta;
                let node = finish_frame(finished);
                frames
                    .last_mut()
                    .expect("non-root frame always has parent")
                    .slots
                    .push(ChildSlot::with_meta(lead_gap, node, boundary, meta));
            }
        }
    }
}

/// Rebuilds a top-level `GreenKind::List` node from a non-empty
/// `SumTree<ChildSlot>` of top-level `ListItem` slots in `O(log M)`, deriving
/// `ListKind`, `tight`, `auto_numbered`, `byte_len`, and `flags` from
/// `SumTree` summaries with a fresh [`NodeId`].
pub(crate) fn rebuild_top_level_list_green(items: SumTree<ChildSlot>) -> Arc<GreenNode> {
    assert!(!items.is_empty(), "list must have at least one item");
    let first = items.get(0).expect("non-empty list");
    debug_assert_eq!(first.lead_gap, 0, "list item 0 must have zero lead_gap");
    let kind = match &first.node.kind {
        GreenKind::ListItem(item) => {
            item.top_meta
                .expect("top-level list item has top_meta")
                .item_kind
        }
        _ => unreachable!("List children are always ListItems"),
    };
    let summary = items.summary();
    let has_internal = summary.meta.contains(SlotMeta::LIST_ITEM_INTERNAL_BLANK);
    let has_non_last_trailing = items.len() > 1
        && items
            .summary_of_range(0..items.len() - 1)
            .meta
            .contains(SlotMeta::LIST_ITEM_TRAILING_BLANK);
    let has_inter_item_blank = items.len() > 1
        && items
            .summary_of_range(1..items.len())
            .meta
            .contains(SlotMeta::LIST_ITEM_LEAD_GAP_BLANK);
    let tight = !has_internal && !has_non_last_trailing && !has_inter_item_blank;
    let auto_numbered = matches!(
        kind,
        ListKind::Ordered { start, .. }
            if crate::block::line_chain::ordered_list_uses_auto_number(
                start,
                items.len(),
                || !items
                    .summary_of_range(1..items.len())
                    .meta
                    .contains(SlotMeta::LIST_ITEM_NON_ONE_ORDERED),
            )
    );

    Arc::new(GreenNode {
        id: NodeId::fresh(),
        byte_len: summary.byte_len,
        flags: ContentFlags::LIST.union(summary.flags),
        kind: GreenKind::List {
            kind,
            tight,
            auto_numbered,
            items,
        },
    })
}

/// Computes `SlotBoundary` for a top-level block starting at `block_start`
/// after `prev_end`.
pub(crate) fn compute_slot_boundary(
    lines: &[LineSpan],
    root_clean_offsets: &[usize],
    prev_end: usize,
    block_start: usize,
) -> SlotBoundary {
    let line_start = line_start_for_offset(lines, block_start);
    let clean_root_indent =
        if line_start >= prev_end && root_clean_offsets.binary_search(&line_start).is_ok() {
            u16::try_from(block_start - line_start).unwrap_or(u16::MAX)
        } else {
            u16::MAX
        };
    let clean_root_gap_offset = find_clean_root_in_gap(root_clean_offsets, prev_end, line_start)
        .and_then(|off| u32::try_from(off - prev_end).ok())
        .unwrap_or(u32::MAX);
    SlotBoundary {
        clean_root_gap_offset,
        clean_root_indent,
    }
}

/// Finds the earliest offset in `root_clean_offsets` inside `[gap_start,
/// gap_end)`.
pub(crate) fn find_clean_root_in_gap(
    root_clean_offsets: &[usize],
    gap_start: usize,
    gap_end: usize,
) -> Option<usize> {
    if gap_start >= gap_end {
        return None;
    }
    let idx = root_clean_offsets.partition_point(|&off| off < gap_start);
    let &off = root_clean_offsets.get(idx)?;
    (off < gap_end).then_some(off)
}

/// Returns true when `lines` contains at least one full blank line strictly
/// between `prev_end` and `cur_line_start`.
pub(crate) fn gap_has_blank_line(
    lines: &[LineSpan],
    prev_end: usize,
    cur_line_start: usize,
) -> bool {
    if prev_end >= cur_line_start {
        return false;
    }
    let mut idx = lines.partition_point(|l| l.full.end() <= prev_end);
    if let Some(line) = lines.get(idx)
        && prev_end > line.full.start()
    {
        idx += 1;
    }
    lines
        .get(idx)
        .is_some_and(|l| l.full.start() < cur_line_start)
}

pub(crate) fn line_start_for_offset(
    lines: &[LineSpan],
    offset: usize,
) -> usize {
    if lines.is_empty() {
        return 0;
    }
    let idx = lines.partition_point(|l| l.full.end() <= offset);
    lines
        .get(idx)
        .or_else(|| lines.last())
        .map_or(0, |l| l.full.start())
}

fn line_end_for_offset(
    lines: &[LineSpan],
    offset: usize,
) -> usize {
    if lines.is_empty() || offset == 0 {
        return 0;
    }
    let idx = lines.partition_point(|l| l.full.end() < offset);
    lines
        .get(idx)
        .or_else(|| lines.last())
        .map_or(offset, |l| l.full.end())
}

#[allow(clippy::too_many_arguments)]
fn compute_top_list_item_meta(
    source: &str,
    lines: &[LineSpan],
    item: &ListItem,
    fallback_kind: ListKind,
    item_index: usize,
    prev_end: usize,
    next_item_line_start: usize,
    top_list_item_meta: &[TopListItemMeta],
    cursor: &mut usize,
    options: Options,
) -> (Option<TopLevelListItemMeta>, SlotMeta) {
    let marker_start = item.marker.start();
    let meta = match top_list_item_meta
        .get(*cursor)
        .filter(|m| m.marker_start == marker_start)
    {
        Some(&m) => {
            *cursor += 1;
            m
        }
        None => top_list_item_meta
            .binary_search_by_key(&marker_start, |m| m.marker_start)
            .map(|idx| {
                *cursor = idx + 1;
                top_list_item_meta[idx]
            })
            .unwrap_or(TopListItemMeta {
                marker_start,
                item_kind: fallback_kind,
                has_internal_blank: false,
                trailing_blank_start: None,
            }),
    };

    let item_start = item.range.start();
    let line_idx = lines.partition_point(|l| l.full.end() <= item_start);
    let first_line = lines.get(line_idx).copied().unwrap_or(LineSpan {
        full: TextRange::new(item_start, item.range.end()),
        content: TextRange::new(item_start, item.range.end()),
    });
    let line_start = first_line.full.start();
    let line_lead_bytes = u16::try_from(item_start.saturating_sub(line_start)).unwrap_or(u16::MAX);
    let first_line_len =
        u32::try_from(first_line.full.end().saturating_sub(item_start)).unwrap_or(u32::MAX);

    let leading_indent = advance_columns(0, &source[line_start..marker_start]).min(3) as u8;
    let after_marker = item.marker.end();
    let first_content_end = first_line.content.end().max(after_marker);
    let line0_after = &source[after_marker..first_content_end];
    let first_line_non_empty = line0_after.bytes().any(|b| !matches!(b, b' ' | b'\t'));
    let line0_from_marker = &source[marker_start..first_content_end];
    let can_be_table_delim = options.tables && parse_delimiter_row(line0_from_marker).is_some();
    let can_interrupt_paragraph = first_line_non_empty
        && !can_be_table_delim
        && matches!(
            meta.item_kind,
            ListKind::Bullet { .. } | ListKind::Ordered { start: 1, .. }
        );

    let item_chunk_end = line_end_for_offset(lines, item.range.end())
        .max(item.range.end())
        .min(next_item_line_start);
    let mut slot_meta = SlotMeta::EMPTY;
    if meta.has_internal_blank {
        slot_meta = slot_meta.union(SlotMeta::LIST_ITEM_INTERNAL_BLANK);
    }
    if meta
        .trailing_blank_start
        .is_some_and(|start| start < item_chunk_end)
    {
        slot_meta = slot_meta.union(SlotMeta::LIST_ITEM_TRAILING_BLANK);
    }
    if item_index > 0 && gap_has_blank_line(lines, prev_end, line_start) {
        slot_meta = slot_meta.union(SlotMeta::LIST_ITEM_LEAD_GAP_BLANK);
    }
    if matches!(meta.item_kind, ListKind::Ordered { start, .. } if start != 1) {
        slot_meta = slot_meta.union(SlotMeta::LIST_ITEM_NON_ONE_ORDERED);
    }

    (
        Some(TopLevelListItemMeta {
            item_kind: meta.item_kind,
            line_lead_bytes,
            first_line_len,
            leading_indent,
            can_interrupt_paragraph,
        }),
        slot_meta,
    )
}

enum PendingChild {
    Block(Block),
    ListItem(ListItem),
}

enum FrameKind {
    RootCollector,
    BlockQuote {
        byte_len: usize,
        marker_ranges: Arc<[TextRange]>,
        alert: Option<Alert>,
    },
    List {
        byte_len: usize,
        kind: ListKind,
        tight: bool,
        auto_numbered: bool,
        is_top_level: bool,
    },
    ListItem {
        byte_len: usize,
        marker: TextRange,
        content_col: usize,
        indent_cols: usize,
        marker_width: usize,
        has_marker_ws: bool,
        has_same_line_container: bool,
        task: Option<TaskMarker>,
        top_meta: Option<TopLevelListItemMeta>,
    },
    FootnoteDefinition {
        byte_len: usize,
        label: Arc<str>,
        label_range: TextRange,
        marker_range: TextRange,
    },
}

struct BuildFrame {
    parent_lead_gap: usize,
    parent_boundary: SlotBoundary,
    parent_meta: SlotMeta,
    cursor: usize,
    pending: Vec<PendingChild>,
    slots: Vec<ChildSlot>,
    kind: FrameKind,
}

fn finish_frame(frame: BuildFrame) -> Arc<GreenNode> {
    let children = SumTree::from_items(frame.slots);
    let child_flags = children.summary().flags;
    match frame.kind {
        FrameKind::RootCollector => unreachable!("RootCollector returns its slots directly"),
        FrameKind::BlockQuote {
            byte_len,
            marker_ranges,
            alert,
        } => {
            let mut flags = ContentFlags::BLOCKQUOTE.union(child_flags);
            if alert.is_some() {
                flags = flags.union(ContentFlags::ALERT);
            }
            Arc::new(GreenNode {
                id: NodeId::fresh(),
                byte_len,
                flags,
                kind: GreenKind::BlockQuote {
                    marker_ranges,
                    alert,
                    children,
                },
            })
        }
        FrameKind::List {
            byte_len,
            kind,
            tight,
            auto_numbered,
            ..
        } => Arc::new(GreenNode {
            id: NodeId::fresh(),
            byte_len,
            flags: ContentFlags::LIST.union(child_flags),
            kind: GreenKind::List {
                kind,
                tight,
                auto_numbered,
                items: children,
            },
        }),
        FrameKind::ListItem {
            byte_len,
            marker,
            content_col,
            indent_cols,
            marker_width,
            has_marker_ws,
            has_same_line_container,
            task,
            top_meta,
        } => {
            let mut flags = child_flags;
            if task.is_some() {
                flags = flags.union(ContentFlags::TASK_ITEM);
            }
            Arc::new(GreenNode {
                id: NodeId::fresh(),
                byte_len,
                flags,
                kind: GreenKind::ListItem(Box::new(GreenListItem {
                    marker,
                    content_col,
                    indent_cols,
                    marker_width,
                    has_marker_ws,
                    has_same_line_container,
                    task,
                    top_meta,
                    children,
                })),
            })
        }
        FrameKind::FootnoteDefinition {
            byte_len,
            label,
            label_range,
            marker_range,
        } => Arc::new(GreenNode {
            id: NodeId::fresh(),
            byte_len,
            flags: ContentFlags::FOOTNOTE_DEF.union(child_flags),
            kind: GreenKind::FootnoteDefinition(Box::new(GreenFootnoteDef {
                label,
                label_range,
                marker_range,
                children,
            })),
        }),
    }
}

fn build_leaf_green(
    source: &str,
    base: usize,
    byte_len: usize,
    kind: BlockKind,
) -> Arc<GreenNode> {
    let raw_bytes = &source.as_bytes()[base..base + byte_len];
    match kind {
        BlockKind::Frontmatter {
            kind,
            open_fence,
            body,
            close_fence,
            full_range,
        } => Arc::new(GreenNode {
            id: NodeId::fresh(),
            byte_len,
            flags: ContentFlags::FRONTMATTER,
            kind: GreenKind::Frontmatter(Box::new(GreenFrontmatter {
                kind,
                open_fence: rel_range(open_fence, base),
                body: rel_range(body, base),
                close_fence: rel_range(close_fence, base),
                full_range: rel_range(full_range, base),
            })),
        }),
        BlockKind::Heading {
            level,
            style,
            marker,
            content,
            lines,
            closing_marker,
            attributes,
            ..
        } => {
            let rel_lines: Vec<TextLine> = lines
                .into_iter()
                .map(|l| TextLine {
                    range: rel_range(l.range, base),
                    synthesized_spaces: l.synthesized_spaces,
                })
                .collect();
            let rel_attrs = attributes.map(|mut a| {
                a.range = rel_range(a.range, base);
                a
            });
            let has_bare_cr = if style == HeadingStyle::Setext {
                let b_start = content.start().saturating_sub(base).min(raw_bytes.len());
                let b_end = marker.end().saturating_sub(base).min(raw_bytes.len());
                b_start < b_end && has_bare_cr_in_bytes(&raw_bytes[b_start..b_end])
            } else {
                false
            };
            Arc::new(GreenNode {
                id: NodeId::fresh(),
                byte_len,
                flags: ContentFlags::HEADING.union(scan_html_flags(raw_bytes, false)),
                kind: GreenKind::Heading(Box::new(GreenHeading {
                    level,
                    style,
                    has_bare_cr,
                    marker: rel_range(marker, base),
                    content: rel_range(content, base),
                    lines: Arc::from(rel_lines),
                    closing_marker: closing_marker.map(|r| rel_range(r, base)),
                    attributes: rel_attrs,
                    inlines: Mutex::new(None),
                })),
            })
        }
        BlockKind::Paragraph { lines, .. } => {
            let rel_lines: Vec<TextLine> = lines
                .into_iter()
                .map(|l| TextLine {
                    range: rel_range(l.range, base),
                    synthesized_spaces: l.synthesized_spaces,
                })
                .collect();
            Arc::new(GreenNode {
                id: NodeId::fresh(),
                byte_len,
                flags: ContentFlags::PARAGRAPH.union(scan_html_flags(raw_bytes, false)),
                kind: GreenKind::Paragraph {
                    lines: Arc::from(rel_lines),
                    inlines: Mutex::new(None),
                },
            })
        }
        BlockKind::CodeBlock { kind, mut lines } => {
            let rel_kind = match kind {
                CodeBlockKind::Fenced {
                    fence_char,
                    fence_len,
                    open_fence,
                    info,
                    info_range,
                    language,
                    close_fence,
                } => CodeBlockKind::Fenced {
                    fence_char,
                    fence_len,
                    open_fence: rel_range(open_fence, base),
                    info,
                    info_range: info_range.map(|r| rel_range(r, base)),
                    language,
                    close_fence: close_fence.map(|r| rel_range(r, base)),
                },
                CodeBlockKind::Indented => CodeBlockKind::Indented,
            };
            if base != 0 {
                let delta = isize::try_from(base)
                    .expect("block base fits in isize")
                    .checked_neg()
                    .expect("negated block base fits in isize");
                lines.shift(delta);
            }
            Arc::new(GreenNode {
                id: NodeId::fresh(),
                byte_len,
                flags: ContentFlags::CODE_BLOCK.union(scan_suppression_close_flags(raw_bytes)),
                kind: GreenKind::CodeBlock(Box::new(GreenCodeBlock {
                    kind: rel_kind,
                    lines,
                })),
            })
        }
        BlockKind::HtmlBlock { kind, lines } => {
            let rel_lines: Vec<HtmlLine> = lines
                .into_iter()
                .map(|l| HtmlLine {
                    range: rel_range(l.range, base),
                    synthesized_spaces: l.synthesized_spaces,
                })
                .collect();
            Arc::new(GreenNode {
                id: NodeId::fresh(),
                byte_len,
                flags: ContentFlags::HTML_BLOCK.union(scan_html_flags(raw_bytes, true)),
                kind: GreenKind::HtmlBlock {
                    kind,
                    lines: Arc::from(rel_lines),
                },
            })
        }
        BlockKind::Table {
            alignments,
            header,
            delimiter_range,
            rows,
        } => {
            let mut row_slots = Vec::with_capacity(1 + rows.len());
            let mut cursor = base;
            let src_bytes = source.as_bytes();

            let h_start = header.range.start();
            let h_end = header.range.end();
            let h_gap = h_start
                .checked_sub(cursor)
                .expect("table header starts before table start");
            let h_meta =
                table_row_bare_cr_meta(&src_bytes[cursor..h_start], &src_bytes[h_start..h_end]);
            cursor = h_end;
            row_slots.push(ChildSlot::with_meta(
                h_gap,
                build_table_row_green(source, header, true),
                SlotBoundary::default(),
                h_meta,
            ));

            for row in rows {
                let r_start = row.range.start();
                let r_end = row.range.end();
                let r_gap = r_start
                    .checked_sub(cursor)
                    .expect("table row starts before previous row");
                let r_meta =
                    table_row_bare_cr_meta(&src_bytes[cursor..r_start], &src_bytes[r_start..r_end]);
                cursor = r_end;
                row_slots.push(ChildSlot::with_meta(
                    r_gap,
                    build_table_row_green(source, row, false),
                    SlotBoundary::default(),
                    r_meta,
                ));
            }

            let tail_has_bare_cr = has_bare_cr_in_bytes(&src_bytes[cursor..base + byte_len]);
            let rows_tree = SumTree::from_items(row_slots);
            let flags = ContentFlags::TABLE.union(rows_tree.summary().flags);
            Arc::new(GreenNode {
                id: NodeId::fresh(),
                byte_len,
                flags,
                kind: GreenKind::Table(Box::new(GreenTable {
                    alignments: Arc::from(alignments),
                    delimiter_range: rel_range(delimiter_range, base),
                    tail_has_bare_cr,
                    rows: rows_tree,
                })),
            })
        }
        BlockKind::LinkDefinition(mut def) => {
            if base != 0 {
                let delta = isize::try_from(base)
                    .expect("block base fits in isize")
                    .checked_neg()
                    .expect("negated block base fits in isize");
                shift_link_def(&mut def, delta);
            }
            Arc::new(GreenNode {
                id: NodeId::fresh(),
                byte_len,
                flags: ContentFlags::LINK_DEF.union(scan_suppression_close_flags(raw_bytes)),
                kind: GreenKind::LinkDefinition(Box::new(def)),
            })
        }
        BlockKind::ThematicBreak { marker } => Arc::new(GreenNode {
            id: NodeId::fresh(),
            byte_len,
            flags: ContentFlags::THEMATIC_BREAK,
            kind: GreenKind::ThematicBreak {
                marker: rel_range(marker, base),
            },
        }),
        BlockKind::BlockQuote { .. }
        | BlockKind::List { .. }
        | BlockKind::FootnoteDefinition { .. } => {
            unreachable!("container blocks are handled by build_document_green")
        }
    }
}

pub(crate) fn build_table_row_green(
    source: &str,
    row: TableRow,
    is_header: bool,
) -> Arc<GreenNode> {
    let base = row.range.start();
    let byte_len = row.range.len();
    let raw_bytes = &source.as_bytes()[base..base + byte_len];
    let cells: Vec<GreenTableCell> = row
        .cells
        .into_iter()
        .map(|cell| GreenTableCell {
            range: rel_range(cell.range, base),
            content: rel_range(cell.content, base),
        })
        .collect();
    Arc::new(GreenNode {
        id: NodeId::fresh(),
        byte_len,
        flags: scan_html_flags(raw_bytes, false),
        kind: GreenKind::TableRow {
            is_header,
            has_leading_pipe: row.has_leading_pipe,
            cells: Arc::from(cells),
            cell_inlines: Mutex::new(None),
        },
    })
}

/// Returns true if `bytes` contains a `\r` not immediately followed by `\n`.
pub(crate) fn has_bare_cr_in_bytes(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .enumerate()
        .any(|(i, &b)| b == b'\r' && bytes.get(i + 1) != Some(&b'\n'))
}

/// Computes separate lead-gap and row-body bare-`\r` flags for a table row
/// slot so incremental table-row splices can refresh an untouched suffix row's
/// lead gap without losing its body flag.
#[inline]
pub(crate) fn table_row_bare_cr_meta(
    gap_bytes: &[u8],
    body_bytes: &[u8],
) -> SlotMeta {
    let mut meta = SlotMeta::EMPTY;
    if has_bare_cr_in_bytes(gap_bytes) {
        meta = meta.union(SlotMeta::TABLE_ROW_GAP_HAS_BARE_CR);
    }
    if has_bare_cr_in_bytes(body_bytes) {
        meta = meta.union(SlotMeta::TABLE_ROW_BODY_HAS_BARE_CR);
    }
    meta
}

/// Scans `bytes` in a single linear pass for lexical HTML capability flags,
/// delegating cross-block tag classification to
/// [`crate::html::is_cross_block_tag_name`].
pub(crate) fn scan_html_flags(
    bytes: &[u8],
    is_html_block: bool,
) -> ContentFlags {
    let mut flags = if is_html_block {
        ContentFlags::MAY_HAVE_HTML
    } else {
        ContentFlags::EMPTY
    };
    let len = bytes.len();
    let mut i = 0;
    while i < len {
        match bytes[i] {
            b'<' => {
                flags = flags.union(ContentFlags::MAY_HAVE_HTML);
                let rest = &bytes[i + 1..];
                if rest.starts_with(b"!--") || rest.starts_with(b"![") || rest.starts_with(b"?") {
                    flags = flags.union(ContentFlags::MAY_HAVE_CROSS_BLOCK_HTML);
                } else {
                    let is_close = rest.first() == Some(&b'/');
                    if is_close {
                        flags = flags.union(ContentFlags::HAS_RAW_TAG_CLOSE);
                    }
                    let name_bytes = if is_close { &rest[1..] } else { rest };
                    let name_len = name_bytes
                        .iter()
                        .take_while(|b| b.is_ascii_alphabetic())
                        .count();
                    if name_len > 0 {
                        let boundary = name_bytes
                            .get(name_len)
                            .is_none_or(|&b| is_html_tag_name_boundary(b));
                        if boundary {
                            let tag = &name_bytes[..name_len];
                            if is_cross_block_tag_name(tag) {
                                flags = flags.union(ContentFlags::MAY_HAVE_CROSS_BLOCK_HTML);
                                if tag.eq_ignore_ascii_case(b"details") {
                                    flags = flags.union(ContentFlags::MAY_HAVE_DETAILS);
                                }
                            }
                        }
                    }
                }
            }
            b'-' if i + 2 < len && bytes[i + 1] == b'-' => {
                if bytes[i + 2] == b'>'
                    || (i + 3 < len && bytes[i + 2] == b'!' && bytes[i + 3] == b'>')
                {
                    flags = flags.union(ContentFlags::HAS_COMMENT_CLOSE);
                }
            }
            b']' if i + 2 < len && bytes[i + 1] == b']' && bytes[i + 2] == b'>' => {
                flags = flags.union(ContentFlags::HAS_CDATA_CLOSE);
            }
            _ => {}
        }
        i += 1;
    }
    if flags.contains(ContentFlags::MAY_HAVE_HTML)
        && !flags.contains(ContentFlags::MAY_HAVE_CROSS_BLOCK_HTML)
    {
        flags = flags.union(ContentFlags::HAS_LOCAL_ONLY_HTML);
    }
    flags
}

/// Scans `bytes` of a `CodeBlock` or `LinkDefinition` for closing delimiters
/// that can end an already-open cross-block HTML comment, CDATA section, or
/// raw-text element.
pub(crate) fn scan_suppression_close_flags(bytes: &[u8]) -> ContentFlags {
    let mut flags = ContentFlags::EMPTY;
    let len = bytes.len();
    let mut i = 0;
    while i < len {
        match bytes[i] {
            b'<' if i + 1 < len && bytes[i + 1] == b'/' => {
                flags = flags.union(ContentFlags::HAS_RAW_TAG_CLOSE);
            }
            b'-' if i + 2 < len && bytes[i + 1] == b'-' => {
                if bytes[i + 2] == b'>'
                    || (i + 3 < len && bytes[i + 2] == b'!' && bytes[i + 3] == b'>')
                {
                    flags = flags.union(ContentFlags::HAS_COMMENT_CLOSE);
                }
            }
            b']' if i + 2 < len && bytes[i + 1] == b']' && bytes[i + 2] == b'>' => {
                flags = flags.union(ContentFlags::HAS_CDATA_CLOSE);
            }
            _ => {}
        }
        i += 1;
    }
    if flags.contains(ContentFlags::MAY_HAVE_HTML)
        && !flags.contains(ContentFlags::MAY_HAVE_CROSS_BLOCK_HTML)
    {
        flags = flags.union(ContentFlags::HAS_LOCAL_ONLY_HTML);
    }
    flags
}

#[inline]
fn is_html_tag_name_boundary(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | b'\x0C' | b'/' | b'>')
}

/// Collects document-wide link reference definitions (first-wins, absolute
/// spans) and normalized footnote labels by traversing only subtrees flagged
/// with [`ContentFlags::LINK_DEF`] or [`ContentFlags::FOOTNOTE_DEF`].
pub(crate) fn collect_document_defs(
    root: &Arc<GreenNode>
) -> (BTreeMap<LabelKey, LinkDef>, BTreeSet<LabelKey>) {
    let def_flags = ContentFlags::LINK_DEF.union(ContentFlags::FOOTNOTE_DEF);
    let mut links: BTreeMap<LabelKey, LinkDef> = BTreeMap::new();
    let mut footnotes: BTreeSet<LabelKey> = BTreeSet::new();

    if !root.flags.intersects(def_flags) {
        return (links, footnotes);
    }

    let mut stack: Vec<(usize, Arc<GreenNode>)> = vec![(0, Arc::clone(root))];
    let mut matching_children: Vec<(usize, Arc<GreenNode>)> = Vec::new();

    while let Some((base, node)) = stack.pop() {
        match &node.kind {
            GreenKind::LinkDefinition(def) => {
                if !links.contains_key(&def.normalized_label) {
                    let mut abs = (**def).clone();
                    if base != 0 {
                        let delta = isize::try_from(base).expect("link def offset fits in isize");
                        shift_link_def(&mut abs, delta);
                    }
                    links.insert(abs.normalized_label.clone(), abs);
                }
            }
            GreenKind::FootnoteDefinition(fn_def) => {
                footnotes.insert(LabelKey::new(&fn_def.label));
            }
            _ => {}
        }

        if let Some(children) = node.child_tree()
            && children.summary().flags.intersects(def_flags)
        {
            matching_children.clear();
            children.visit_where(
                |s| s.flags.intersects(def_flags),
                |_, prefix, slot| {
                    let child_base = base + prefix.byte_len + slot.lead_gap;
                    matching_children.push((child_base, Arc::clone(&slot.node)));
                },
            );
            for entry in matching_children.drain(..).rev() {
                stack.push(entry);
            }
        }
    }

    (links, footnotes)
}

#[inline]
fn rel_range(
    range: TextRange,
    base: usize,
) -> TextRange {
    TextRange::new(
        range
            .start()
            .checked_sub(base)
            .expect("relative range starts before node base"),
        range
            .end()
            .checked_sub(base)
            .expect("relative range ends before node base"),
    )
}
