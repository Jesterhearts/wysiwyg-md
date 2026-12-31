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
use crate::html::doc_tree::CrossBlockIndex;
use crate::html::doc_tree::IndexedHtml;
use crate::html::is_cross_block_tag_name;
use crate::inline::parse_inlines;
use crate::inline::parse_table_cell_inlines;
use crate::options::Options;
use crate::source::TextSource;
use crate::span::TextRange;
use crate::sum_tree::Item;
use crate::sum_tree::SumTree;
use crate::sum_tree::Summary;
use crate::text::LabelKey;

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
    pub(crate) link_defs: Arc<BTreeMap<LabelKey, LinkDef>>,
    pub(crate) footnote_defs: Arc<BTreeSet<LabelKey>>,
    pub(crate) html_doc: OnceLock<Arc<IndexedHtml>>,
    pub(crate) cross_block_index: OnceLock<Arc<CrossBlockIndex>>,
    pub(crate) large_local_html_blocks: Mutex<HashMap<NodeId, Arc<IndexedHtml>>>,
}

/// Summary monoid stored on every node of a `SumTree<ChildSlot>`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ChildSummary {
    pub(crate) byte_len: usize,
    pub(crate) flags: ContentFlags,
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
        }
    }
}

/// One child inside any container's `SumTree` (`Document`, `BlockQuote`,
/// `List`, `ListItem`, `FootnoteDefinition`, or `Table`).
#[derive(Clone)]
pub(crate) struct ChildSlot {
    /// Byte gap from the previous sibling's end (or the parent container's
    /// start for child 0) to `node`'s start.
    pub(crate) lead_gap: usize,
    pub(crate) node: Arc<GreenNode>,
}

impl Item for ChildSlot {
    type Summary = ChildSummary;

    #[inline]
    fn summary(&self) -> Self::Summary {
        ChildSummary {
            byte_len: self.lead_gap + self.node.byte_len,
            flags: self.node.flags,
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
    pub(crate) marker: TextRange,
    pub(crate) content: TextRange,
    pub(crate) lines: Arc<[TextLine]>,
    pub(crate) closing_marker: Option<TextRange>,
    pub(crate) attributes: Option<HeadingAttributes>,
    pub(crate) inlines: InlineCache,
}

pub(crate) struct GreenListItem {
    pub(crate) marker: TextRange,
    pub(crate) content_col: usize,
    pub(crate) indent_cols: usize,
    pub(crate) marker_width: usize,
    pub(crate) has_marker_ws: bool,
    pub(crate) has_same_line_container: bool,
    pub(crate) task: Option<TaskMarker>,
    pub(crate) children: SumTree<ChildSlot>,
}

pub(crate) struct GreenCodeBlock {
    pub(crate) kind: CodeBlockKind,
    pub(crate) lines: CodeLines,
}

pub(crate) struct GreenTable {
    pub(crate) alignments: Arc<[Alignment]>,
    pub(crate) delimiter_range: TextRange,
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

pub(crate) struct GreenInlineEntry {
    pub(crate) range: TextRange,
    pub(crate) kind: InlineNodeKind,
    pub(crate) spans: GreenInlineSpans,
    pub(crate) parent: u32,
    pub(crate) children_start: u32,
    pub(crate) children_len: u32,
}

/// Flat BFS-ordered inline arena with 0-based relative ranges.
///
/// Storing each node's children contiguously in `entries` enables `O(1)`
/// parent, sibling, and indexed child access alongside `O(log M)` binary
/// search for `inline_at_offset` and `covering_inline`.
pub(crate) struct GreenInlines {
    pub(crate) entries: Vec<GreenInlineEntry>,
    pub(crate) root_count: u32,
}

impl GreenInlines {
    /// Converts a Phase-2 `Vec<Inline>` (with 0-based ranges relative to the
    /// owning leaf block or table row) into a flat BFS [`GreenInlines`] arena
    /// iteratively without recursion.
    pub(crate) fn from_inlines(inlines: Vec<Inline>) -> Self {
        let mut entries = Vec::with_capacity(inlines.len());
        let mut queue: VecDeque<(usize, Vec<Inline>)> = VecDeque::new();

        for mut inline in inlines {
            let idx = entries.len();
            let raw_kind = std::mem::replace(&mut inline.kind, InlineKind::Text);
            let (kind, spans, children) = split_ast_inline(raw_kind);
            entries.push(GreenInlineEntry {
                range: inline.range,
                kind,
                spans,
                parent: NO_INLINE_INDEX,
                children_start: 0,
                children_len: 0,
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
                entries.push(GreenInlineEntry {
                    range: child.range,
                    kind,
                    spans,
                    parent: parent_idx as u32,
                    children_start: 0,
                    children_len: 0,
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

        Self {
            entries,
            root_count,
        }
    }

    /// Reconstructs an owned `Vec<Inline>` with absolute ranges shifted by
    /// `base` iteratively without recursion.
    pub(crate) fn to_inlines(
        &self,
        base: usize,
    ) -> Vec<Inline> {
        if self.entries.is_empty() {
            return Vec::new();
        }
        let mut built: Vec<Option<Inline>> = vec![None; self.entries.len()];
        // BFS places every child strictly after its parent (`children_start >
        // idx`), so iterating in reverse guarantees every child is already
        // materialized before its parent consumes it.
        for idx in (0..self.entries.len()).rev() {
            let entry = &self.entries[idx];
            let c_start = entry.children_start as usize;
            let c_end = c_start + entry.children_len as usize;
            let mut children = Vec::with_capacity(entry.children_len as usize);
            for slot in &mut built[c_start..c_end] {
                children.push(slot.take().expect("BFS child materialized before parent"));
            }
            built[idx] = Some(Inline {
                range: entry.range.offset_by(base),
                kind: entry.to_ast_kind(base, children),
            });
        }
        (0..self.root_count as usize)
            .map(|i| built[i].take().expect("root inline materialized"))
            .collect()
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
    let parsed = parse_inlines(
        &slice,
        lines,
        &ctx.link_defs,
        &ctx.footnote_defs,
        ctx.options,
    );
    let built = Arc::new(GreenInlines::from_inlines(parsed));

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
            let parsed = parse_table_cell_inlines(
                &slice,
                cell.content,
                &ctx.link_defs,
                &ctx.footnote_defs,
                ctx.options,
            );
            Arc::new(GreenInlines::from_inlines(parsed))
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
/// [`Block`]s without recursion.
pub(crate) fn build_document_green(
    source: &str,
    blocks: Vec<Block>,
    doc_len: usize,
) -> Arc<GreenNode> {
    let mut frames = vec![BuildFrame {
        parent_lead_gap: 0,
        cursor: 0,
        pending: blocks.into_iter().rev().map(PendingChild::Block).collect(),
        slots: Vec::new(),
        kind: FrameKind::Document { byte_len: doc_len },
    }];

    loop {
        let next = frames
            .last_mut()
            .expect("root frame always exists")
            .pending
            .pop();

        match next {
            Some(PendingChild::Block(mut block)) => {
                let frame = frames.last_mut().expect("frame exists");
                let start = block.range.start();
                let end = block.range.end();
                let lead_gap = start
                    .checked_sub(frame.cursor)
                    .expect("block starts before previous sibling or container start");
                frame.cursor = end;
                let byte_len = end - start;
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
                        frames.push(BuildFrame {
                            parent_lead_gap: lead_gap,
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
                        frame.slots.push(ChildSlot { lead_gap, node });
                    }
                }
            }
            Some(PendingChild::ListItem(mut item)) => {
                let frame = frames.last_mut().expect("frame exists");
                let start = item.range.start();
                let end = item.range.end();
                let lead_gap = start
                    .checked_sub(frame.cursor)
                    .expect("list item starts before previous sibling or list start");
                frame.cursor = end;
                let byte_len = end - start;
                let rel_task = item.task.map(|t| TaskMarker {
                    range: rel_range(t.range, start),
                    state: t.state,
                });
                let children = std::mem::take(&mut item.children);
                frames.push(BuildFrame {
                    parent_lead_gap: lead_gap,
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
                    },
                });
            }
            None => {
                let finished = frames.pop().expect("frame exists");
                let lead_gap = finished.parent_lead_gap;
                let node = finish_frame(finished);
                if let Some(parent) = frames.last_mut() {
                    parent.slots.push(ChildSlot { lead_gap, node });
                } else {
                    return node;
                }
            }
        }
    }
}

enum PendingChild {
    Block(Block),
    ListItem(ListItem),
}

enum FrameKind {
    Document {
        byte_len: usize,
    },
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
    cursor: usize,
    pending: Vec<PendingChild>,
    slots: Vec<ChildSlot>,
    kind: FrameKind,
}

fn finish_frame(frame: BuildFrame) -> Arc<GreenNode> {
    let children = SumTree::from_items(frame.slots);
    let child_flags = children.summary().flags;
    match frame.kind {
        FrameKind::Document { byte_len } => Arc::new(GreenNode {
            id: NodeId::fresh(),
            byte_len,
            flags: child_flags,
            kind: GreenKind::Document { children },
        }),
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
            Arc::new(GreenNode {
                id: NodeId::fresh(),
                byte_len,
                flags: ContentFlags::HEADING.union(scan_html_flags(raw_bytes, false)),
                kind: GreenKind::Heading(Box::new(GreenHeading {
                    level,
                    style,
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

            let h_start = header.range.start();
            let h_end = header.range.end();
            let h_gap = h_start
                .checked_sub(cursor)
                .expect("table header starts before table start");
            cursor = h_end;
            row_slots.push(ChildSlot {
                lead_gap: h_gap,
                node: build_table_row_green(source, header, true),
            });

            for row in rows {
                let r_start = row.range.start();
                let r_end = row.range.end();
                let r_gap = r_start
                    .checked_sub(cursor)
                    .expect("table row starts before previous row");
                cursor = r_end;
                row_slots.push(ChildSlot {
                    lead_gap: r_gap,
                    node: build_table_row_green(source, row, false),
                });
            }

            let rows_tree = SumTree::from_items(row_slots);
            let flags = ContentFlags::TABLE.union(rows_tree.summary().flags);
            Arc::new(GreenNode {
                id: NodeId::fresh(),
                byte_len,
                flags,
                kind: GreenKind::Table(Box::new(GreenTable {
                    alignments: Arc::from(alignments),
                    delimiter_range: rel_range(delimiter_range, base),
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

fn build_table_row_green(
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
