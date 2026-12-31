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
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use crate::ast::Alert;
use crate::ast::Alignment;
use crate::ast::CodeBlockKind;
use crate::ast::CodeLines;
use crate::ast::FrontmatterKind;
use crate::ast::HeadingAttributes;
use crate::ast::HeadingLevel;
use crate::ast::HeadingStyle;
use crate::ast::HtmlBlockKind;
use crate::ast::HtmlLine;
use crate::ast::LinkDef;
use crate::ast::LinkKind;
use crate::ast::ListKind;
use crate::ast::TaskMarker;
use crate::ast::TextLine;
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

pub(crate) fn inline_own_flags(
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
    /// Returns an empty [`GreenInlines`] arena.
    pub(crate) fn empty() -> Self {
        Self {
            entries: Vec::new(),
            root_count: 0,
            has_image_or_math: false,
        }
    }

    /// Finalizes a BFS-ordered `entries` vector by checking capacity and
    /// propagating subtree `HAS_IMAGE_OR_MATH` and `HAS_INLINE_HTML` flags
    /// bottom-up in reverse BFS order.
    pub(crate) fn finalize(
        mut entries: Vec<GreenInlineEntry>,
        root_count: u32,
        has_image_or_math: bool,
    ) -> Self {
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
    let built = Arc::new(parse_inlines_with_extra_defs(
        &slice,
        lines,
        &ctx.link_defs,
        &ctx.footnote_defs,
        ctx.extra_link_defs.as_deref(),
        ctx.extra_footnote_defs.as_deref(),
        ctx.options,
    ));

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
            Arc::new(parse_table_cell_inlines_with_extra_defs(
                &slice,
                cell.content,
                &ctx.link_defs,
                &ctx.footnote_defs,
                ctx.extra_link_defs.as_deref(),
                ctx.extra_footnote_defs.as_deref(),
                ctx.options,
            ))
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

/// A finalized relative-offset [`GreenNode`] paired with its absolute start
/// byte offset inside the currently parsed slice.
pub(crate) struct ParsedSlot {
    pub(crate) start: usize,
    pub(crate) node: Arc<GreenNode>,
}

impl ParsedSlot {
    #[inline]
    pub(crate) fn end(&self) -> usize {
        self.start + self.node.byte_len
    }
}

/// Builds a `SumTree<ChildSlot>` for container children relative to
/// `parent_start`.
pub(crate) fn build_child_sum_tree(
    parent_start: usize,
    children: Vec<ParsedSlot>,
) -> SumTree<ChildSlot> {
    if children.is_empty() {
        return SumTree::new();
    }
    let mut cursor = parent_start;
    let mut slots = Vec::with_capacity(children.len());
    for child in children {
        let lead_gap = child
            .start
            .checked_sub(cursor)
            .expect("child block starts before previous sibling or container start");
        cursor = child.end();
        slots.push(ChildSlot::with_meta(
            lead_gap,
            child.node,
            SlotBoundary::default(),
            SlotMeta::EMPTY,
        ));
    }
    SumTree::from_items(slots)
}

/// Builds a `GreenKind::Paragraph` [`ParsedSlot`] from absolute `TextLine`s.
pub(crate) fn build_paragraph_slot(
    source: &str,
    start: usize,
    end: usize,
    lines: &[TextLine],
) -> ParsedSlot {
    let byte_len = end - start;
    let rel_lines: Vec<TextLine> = lines
        .iter()
        .map(|l| TextLine {
            range: rel_range(l.range, start),
            synthesized_spaces: l.synthesized_spaces,
        })
        .collect();
    let raw_bytes = &source.as_bytes()[start..end];
    ParsedSlot {
        start,
        node: Arc::new(GreenNode {
            id: NodeId::fresh(),
            byte_len,
            flags: ContentFlags::PARAGRAPH.union(scan_html_flags(raw_bytes, false)),
            kind: GreenKind::Paragraph {
                lines: Arc::from(rel_lines),
                inlines: Mutex::new(None),
            },
        }),
    }
}

/// Wraps top-level `ChildSlot`s into a `Document` [`GreenNode`] along with the
/// earliest clean-root offset in the trailing blank tail (if any).
pub(crate) fn build_document_green(
    slots: Vec<ChildSlot>,
    root_clean_offsets: &[usize],
    doc_len: usize,
) -> (Arc<GreenNode>, Option<usize>) {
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

/// Computes `TopLevelListItemMeta` for a finalized top-level `ListItem`.
pub(crate) fn compute_top_level_list_item_meta(
    source: &str,
    lines: &[LineSpan],
    item_start: usize,
    item_end: usize,
    marker: TextRange,
    item_kind: ListKind,
    options: Options,
) -> TopLevelListItemMeta {
    let line_idx = lines.partition_point(|l| l.full.end() <= item_start);
    let first_line = lines.get(line_idx).copied().unwrap_or(LineSpan {
        full: TextRange::new(item_start, item_end),
        content: TextRange::new(item_start, item_end),
    });
    let line_start = first_line.full.start();
    let line_lead_bytes = u16::try_from(item_start.saturating_sub(line_start)).unwrap_or(u16::MAX);
    let first_line_len =
        u32::try_from(first_line.full.end().saturating_sub(item_start)).unwrap_or(u32::MAX);

    let marker_start = marker.start();
    let leading_indent = advance_columns(0, &source[line_start..marker_start]).min(3) as u8;
    let after_marker = marker.end();
    let first_content_end = first_line.content.end().max(after_marker);
    let line0_after = &source[after_marker..first_content_end];
    let first_line_non_empty = line0_after.bytes().any(|b| !matches!(b, b' ' | b'\t'));
    let line0_from_marker = &source[marker_start..first_content_end];
    let can_be_table_delim = options.tables && parse_delimiter_row(line0_from_marker).is_some();
    let can_interrupt_paragraph = first_line_non_empty
        && !can_be_table_delim
        && matches!(
            item_kind,
            ListKind::Bullet { .. } | ListKind::Ordered { start: 1, .. }
        );

    TopLevelListItemMeta {
        item_kind,
        line_lead_bytes,
        first_line_len,
        leading_indent,
        can_interrupt_paragraph,
    }
}

/// Computes `SlotMeta` for one item slot inside a top-level `List`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_top_level_list_item_slot_meta(
    lines: &[LineSpan],
    item_start: usize,
    item_end: usize,
    item_kind: ListKind,
    item_index: usize,
    prev_end: usize,
    next_item_line_start: usize,
    has_internal_blank: bool,
    trailing_blank_start: Option<usize>,
) -> SlotMeta {
    let line_start = line_start_for_offset(lines, item_start);
    let item_chunk_end = line_end_for_offset(lines, item_end)
        .max(item_end)
        .min(next_item_line_start);
    let mut slot_meta = SlotMeta::EMPTY;
    if has_internal_blank {
        slot_meta = slot_meta.union(SlotMeta::LIST_ITEM_INTERNAL_BLANK);
    }
    if trailing_blank_start.is_some_and(|start| start < item_chunk_end) {
        slot_meta = slot_meta.union(SlotMeta::LIST_ITEM_TRAILING_BLANK);
    }
    if item_index > 0 && gap_has_blank_line(lines, prev_end, line_start) {
        slot_meta = slot_meta.union(SlotMeta::LIST_ITEM_LEAD_GAP_BLANK);
    }
    if matches!(item_kind, ListKind::Ordered { start, .. } if start != 1) {
        slot_meta = slot_meta.union(SlotMeta::LIST_ITEM_NON_ONE_ORDERED);
    }
    slot_meta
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
                        abs.shift(delta);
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
pub(crate) fn rel_range(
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
