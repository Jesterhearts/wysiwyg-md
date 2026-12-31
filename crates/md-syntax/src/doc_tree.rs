//! Persistent Green-Red Markdown syntax tree backed by nested `SumTree`s.
//!
//! [`DocumentTree`] stores immutable, 0-based relative-offset green nodes
//! inside persistent `Arc`-backed `SumTree`s at the document root and inside
//! every nested container (`BlockQuote`, `List`, `ListItem`,
//! `FootnoteDefinition`, `Table`).
//!
//! Each [`DocumentTree`] binds its immutable [`TextSource`] snapshot and
//! document-wide reference definitions into a shared context. Queries return
//! lightweight [`SyntaxNode`] and [`InlineNode`] handles that compute absolute
//! byte offsets on demand, resolve Phase-2 inlines lazily with zero-read cache
//! hits, and expose `parent()`, `ancestors()`, `prev_sibling()`,
//! `next_sibling()`, `children_overlapping()`, `node_at_offset()`, and
//! `covering_node()` navigation.

pub(crate) mod edit;
pub(crate) mod green;
pub(crate) mod red;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;

pub use green::ContentFlags;
pub use green::InlineNodeKind;
pub use green::NodeId;
pub use red::FootnoteDefInfo;
pub use red::HeadingInfo;
pub use red::InlineList;
pub use red::InlineNode;
pub use red::InlineSiblingsIter;
pub use red::InlineWalkIter;
pub use red::ListInfo;
pub use red::ListItemInfo;
pub use red::SyntaxKind;
pub use red::SyntaxNode;
pub use red::SyntaxWalkIter;
pub use red::TableCellView;
pub use red::TableRowInfo;

use self::green::GreenNode;
use self::green::TreeContext;
use self::green::build_document_green;
use self::green::collect_document_defs;
use self::green::fresh_defs_key;
use crate::ast::FrontmatterSpan;
use crate::ast::LinkDef;
use crate::block::LineContainerChain;
use crate::block::LineContainerPrefix;
use crate::block::UnclosedFrontmatter;
use crate::block::line_chain::resolve_tree_line_container_chain;
use crate::block::parse_blocks_from_lines_with_status;
use crate::block::resolve_tree_line_continuation_prefix;
use crate::html::HtmlDetailsBlock;
use crate::html::HtmlDocument;
use crate::html::doc_tree::IndexedHtml;
use crate::html::doc_tree::analyze_tree_html;
use crate::html::doc_tree::analyze_tree_html_has_image_in_range;
use crate::html::doc_tree::analyze_tree_html_in_range;
use crate::html::doc_tree::build_cross_block_index;
use crate::options::Options;
use crate::source::TextSource;
use crate::span::TextEdit;
use crate::span::TextRange;
use crate::text::LabelKey;
use crate::text::split_lines;

/// Summary of the incremental work performed by [`DocumentTree::apply_edit`]
/// and [`DocumentTree::apply_edit_arc`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EditSummary {
    /// Byte range in the new document whose top-level slots were replaced.
    pub replaced_range: TextRange,
    /// Full byte range in the new document inspected during block reparsing
    /// (a superset of `replaced_range` when speculative expansion reads past
    /// an earlier clean resynchronization point).
    pub reparsed_range: TextRange,
    /// Number of leading top-level blocks (or untouched prefix list segments)
    /// reused verbatim without reparsing.
    pub reused_prefix_blocks: usize,
    /// Number of trailing top-level blocks (or untouched suffix list segments)
    /// reused verbatim without reparsing.
    pub reused_suffix_blocks: usize,
    /// True if document-wide link reference definitions or footnote definitions
    /// changed semantically (invalidating cached inline parses).
    pub defs_changed: bool,
}

/// Persistent, `O(1)`-cloneable Green-Red Markdown syntax tree.
///
/// Phase-1 block parsing runs at construction; Phase-2 inline parsing runs
/// lazily per leaf block (`Paragraph`, `Heading`) or per `TableRow` when
/// [`SyntaxNode::inlines`] or [`SyntaxNode::table_cell_inlines`] is called.
#[derive(Clone)]
pub struct DocumentTree {
    pub(crate) root: Arc<GreenNode>,
    pub(crate) ctx: Arc<TreeContext>,
    pub(crate) unclosed_frontmatter: Option<UnclosedFrontmatter>,
    pub(crate) trailing_clean_root_offset: Option<usize>,
}

impl DocumentTree {
    /// Parses an owned [`TextSource`] (such as `String`, `Arc<str>`,
    /// `Box<str>`, or a rope wrapper) into a persistent [`DocumentTree`]
    /// without copying the underlying text.
    pub fn new<S: TextSource + Send + Sync + 'static>(
        source: S,
        options: Options,
    ) -> Self {
        Self::from_arc(Arc::new(source), options)
    }

    /// Parses an already-shared [`TextSource`] snapshot into a persistent
    /// [`DocumentTree`] without copying the underlying text.
    pub fn from_arc(
        source: Arc<dyn TextSource + Send + Sync>,
        options: Options,
    ) -> Self {
        Self::from_arc_inner(source, options, None, None)
    }

    /// Parses an already-shared [`TextSource`] snapshot while also resolving
    /// reference links and footnote references against fallback
    /// `extra_link_defs` and `extra_footnote_defs` from an enclosing document
    /// without cloning either collection.
    ///
    /// Definitions parsed directly from `source` take precedence over the
    /// fallback maps. [`Self::link_defs`] and [`Self::footnote_defs`] return
    /// only the definitions parsed from `source`.
    pub fn from_arc_with_defs(
        source: Arc<dyn TextSource + Send + Sync>,
        options: Options,
        extra_link_defs: Arc<BTreeMap<LabelKey, LinkDef>>,
        extra_footnote_defs: Arc<BTreeSet<LabelKey>>,
    ) -> Self {
        Self::from_arc_inner(
            source,
            options,
            Some(extra_link_defs),
            Some(extra_footnote_defs),
        )
    }

    pub(crate) fn from_arc_inner(
        source: Arc<dyn TextSource + Send + Sync>,
        options: Options,
        extra_link_defs: Option<Arc<BTreeMap<LabelKey, LinkDef>>>,
        extra_footnote_defs: Option<Arc<BTreeSet<LabelKey>>>,
    ) -> Self {
        let doc_len = source.byte_len();
        let (root, unclosed_frontmatter, trailing_clean_root_offset) = if doc_len == 0 {
            let (root, trailing) = build_document_green(Vec::new(), &[], 0);
            (root, None, trailing)
        } else {
            let slice = source.slice_range(TextRange::new(0, doc_len));
            let lines = split_lines(&slice);
            let output = parse_blocks_from_lines_with_status(&slice, &lines, options, true);
            let (root, trailing) =
                build_document_green(output.slots, &output.root_clean_offsets, doc_len);
            (root, output.unclosed_frontmatter, trailing)
        };
        let (link_defs, footnote_defs) = collect_document_defs(&root);
        let link_defs = Arc::new(link_defs);
        let abs_link_defs = OnceLock::new();
        let _ = abs_link_defs.set(Arc::clone(&link_defs));
        let ctx = Arc::new(TreeContext {
            defs_key: fresh_defs_key(),
            options,
            source,
            link_defs,
            abs_link_defs,
            footnote_defs: Arc::new(footnote_defs),
            extra_link_defs,
            extra_footnote_defs,
            html_doc: OnceLock::new(),
            cross_block_index: OnceLock::new(),
            large_local_html_blocks: Mutex::new(HashMap::new()),
        });
        Self {
            root,
            ctx,
            unclosed_frontmatter,
            trailing_clean_root_offset,
        }
    }

    /// Convenience constructor that copies a borrowed `&str` once into an
    /// `Arc<str>` snapshot and parses it into a [`DocumentTree`].
    pub fn from_str(
        source: &str,
        options: Options,
    ) -> Self {
        Self::new(Arc::<str>::from(source), options)
    }

    /// Convenience constructor that copies a borrowed `&str` once into an
    /// `Arc<str>` snapshot and parses it with fallback reference and footnote
    /// definitions from an enclosing document.
    pub fn from_str_with_defs(
        source: &str,
        options: Options,
        extra_link_defs: Arc<BTreeMap<LabelKey, LinkDef>>,
        extra_footnote_defs: Arc<BTreeSet<LabelKey>>,
    ) -> Self {
        Self::from_arc_with_defs(
            Arc::new(Arc::<str>::from(source)),
            options,
            extra_link_defs,
            extra_footnote_defs,
        )
    }

    /// Applies `edit` against an owned `new_source`, returning a new
    /// persistent [`DocumentTree`] and [`EditSummary`].
    ///
    /// Untouched prefix and suffix subtrees (as well as untouched rows inside
    /// large tables and untouched items inside large top-level lists) are
    /// structurally shared with `self`, and `self` remains intact in `O(1)`
    /// for undo/redo snapshots.
    pub fn apply_edit<S: TextSource + Send + Sync + 'static>(
        &self,
        edit: TextEdit,
        new_source: S,
    ) -> (Self, EditSummary) {
        self.apply_edit_arc(edit, Arc::new(new_source))
    }

    /// Applies `edit` against an already-shared `new_source` snapshot,
    /// returning a new persistent [`DocumentTree`] and [`EditSummary`].
    pub fn apply_edit_arc(
        &self,
        edit: TextEdit,
        new_source: Arc<dyn TextSource + Send + Sync>,
    ) -> (Self, EditSummary) {
        edit::apply_edit_arc(self, edit, new_source)
    }

    /// Returns an `O(1)` snapshot sharing this tree's immutable green nodes,
    /// source, and reference definitions, with lazily populated derived caches
    /// (document-wide HTML indexes, large local HTML block caches, and
    /// separately rebuilt shifted `link_defs` maps) detached.
    ///
    /// Use this when storing historical snapshots (such as undo/redo stacks)
    /// so retained history does not hold separate document-wide HTML indexes,
    /// and when reactivating a stored snapshot so subsequent queries populate
    /// only the live tree's caches.
    pub fn without_derived_caches(&self) -> Self {
        let abs_link_defs = OnceLock::new();
        if self
            .ctx
            .abs_link_defs
            .get()
            .is_some_and(|abs| Arc::ptr_eq(abs, &self.ctx.link_defs))
        {
            let _ = abs_link_defs.set(Arc::clone(&self.ctx.link_defs));
        }
        let ctx = Arc::new(TreeContext {
            defs_key: self.ctx.defs_key,
            options: self.ctx.options,
            source: Arc::clone(&self.ctx.source),
            link_defs: Arc::clone(&self.ctx.link_defs),
            abs_link_defs,
            footnote_defs: Arc::clone(&self.ctx.footnote_defs),
            extra_link_defs: self.ctx.extra_link_defs.clone(),
            extra_footnote_defs: self.ctx.extra_footnote_defs.clone(),
            html_doc: OnceLock::new(),
            cross_block_index: OnceLock::new(),
            large_local_html_blocks: Mutex::new(HashMap::new()),
        });
        Self {
            root: Arc::clone(&self.root),
            ctx,
            unclosed_frontmatter: self.unclosed_frontmatter,
            trailing_clean_root_offset: self.trailing_clean_root_offset,
        }
    }

    /// Returns the parser options configured at construction.
    #[inline]
    pub fn options(&self) -> Options {
        self.ctx.options
    }

    /// Returns the total byte length of the parsed document.
    #[inline]
    pub fn doc_len(&self) -> usize {
        self.root.byte_len
    }

    /// Returns the immutable [`TextSource`] snapshot bound to this tree.
    #[inline]
    pub fn source(&self) -> &Arc<dyn TextSource + Send + Sync> {
        &self.ctx.source
    }

    /// Returns the root `Document` [`SyntaxNode`] in `O(1)`.
    #[inline]
    pub fn root(&self) -> SyntaxNode {
        SyntaxNode::new_root(Arc::clone(&self.root), Arc::clone(&self.ctx))
    }

    /// Returns the leading YAML or TOML frontmatter spans in `O(log N)`, or
    /// `None` if the document does not start with closed frontmatter.
    pub fn frontmatter(&self) -> Option<FrontmatterSpan> {
        self.root().child(0)?.as_frontmatter()
    }

    /// Returns the number of top-level blocks in `O(1)`.
    #[inline]
    pub fn block_count(&self) -> usize {
        self.root.child_tree().map_or(0, |t| t.len())
    }

    /// Returns the absolute byte range of the `index`-th top-level block in
    /// `O(log N)`.
    pub fn block_range(
        &self,
        index: usize,
    ) -> Option<TextRange> {
        self.root().child(index).map(|n| n.range())
    }

    /// Returns the top-level container/block [`SyntaxNode`]s overlapping
    /// `range` in `O(log N + visible)` without cloning or shifting AST
    /// subtrees.
    ///
    /// Callers can descend into returned containers with
    /// [`SyntaxNode::children_overlapping`] to walk only the visible items or
    /// table rows of large lists, blockquotes, and tables.
    pub fn containers_overlapping(
        &self,
        range: TextRange,
    ) -> Vec<SyntaxNode> {
        assert!(
            range.end() <= self.doc_len(),
            "query range end ({}) exceeds document length ({})",
            range.end(),
            self.doc_len()
        );
        self.root().children_overlapping(range)
    }

    /// Returns the deepest block, list-item, or table-row [`SyntaxNode`]
    /// touching `offset` in `O(log N * depth)`.
    pub fn node_at_offset(
        &self,
        offset: usize,
    ) -> SyntaxNode {
        assert!(
            offset <= self.doc_len(),
            "query offset ({offset}) exceeds document length ({})",
            self.doc_len()
        );
        self.root().node_at_offset(offset)
    }

    /// Returns the deepest [`SyntaxNode`] enclosing `range` in
    /// `O(log N * depth)`.
    pub fn covering_node(
        &self,
        range: TextRange,
    ) -> SyntaxNode {
        assert!(
            range.end() <= self.doc_len(),
            "query range end ({}) exceeds document length ({})",
            range.end(),
            self.doc_len()
        );
        self.root().covering_node(range)
    }

    /// Returns the document-wide link reference definitions with exact
    /// absolute byte ranges.
    ///
    /// Cached in `O(1)` when definitions have not shifted; lazily refreshed
    /// on first call after an offset-only edit so non-definition keystrokes
    /// stay `O(1)`.
    #[inline]
    pub fn link_defs(&self) -> Arc<BTreeMap<LabelKey, LinkDef>> {
        Arc::clone(
            self.ctx
                .abs_link_defs
                .get_or_init(|| Arc::new(collect_document_defs(&self.root).0)),
        )
    }

    /// Returns the document-wide normalized footnote labels in `O(1)`.
    #[inline]
    pub fn footnote_defs(&self) -> &BTreeSet<LabelKey> {
        &self.ctx.footnote_defs
    }

    /// Returns a shared `Arc` handle to the document-wide normalized footnote
    /// labels in `O(1)`.
    #[inline]
    pub fn footnote_defs_arc(&self) -> Arc<BTreeSet<LabelKey>> {
        Arc::clone(&self.ctx.footnote_defs)
    }

    /// Returns true when any block or table row in the document may contain
    /// HTML syntax (`O(1)` via the root `SumTree` summary).
    #[inline]
    pub fn has_html_syntax(&self) -> bool {
        self.root.flags.contains(ContentFlags::MAY_HAVE_HTML)
    }

    /// Returns true when any block or table row in the document contains a
    /// candidate cross-block HTML opener or closer (`O(1)` via the root
    /// `SumTree` summary).
    #[inline]
    pub fn may_have_cross_block_html(&self) -> bool {
        self.root
            .flags
            .contains(ContentFlags::MAY_HAVE_CROSS_BLOCK_HTML)
    }

    /// Returns true when any block or table row in the document contains a
    /// `<details` or `</details` tag candidate (`O(1)` via the root `SumTree`
    /// summary).
    #[inline]
    pub fn may_have_details(&self) -> bool {
        self.root.flags.contains(ContentFlags::MAY_HAVE_DETAILS)
    }

    /// Returns the lazily cached document-wide [`HtmlDocument`].
    ///
    /// Returns an empty [`HtmlDocument`] in `O(1)` without reading the source
    /// when [`Self::has_html_syntax`] is false, and skips non-HTML subtrees in
    /// `O(log N)` using `SumTree` capability flags. Once populated, subsequent
    /// calls to [`Self::details_blocks`] and [`Self::html_in_range`] reuse this
    /// cached index with zero source reads.
    pub fn html_document(&self) -> Arc<HtmlDocument> {
        let indexed = self.ctx.html_doc.get_or_init(|| {
            if !self.has_html_syntax() {
                Arc::new(IndexedHtml::new(HtmlDocument::default()))
            } else {
                Arc::new(analyze_tree_html(&self.root()))
            }
        });
        Arc::clone(&indexed.doc)
    }

    /// Returns the lazily cached document-wide collapsible HTML `<details>`
    /// blocks ordered outer-before-inner.
    ///
    /// Returns an empty slice in `O(1)` without reading the source when
    /// [`Self::may_have_details`] is false. Reuses an already-cached
    /// [`Self::html_document`] or the internal cross-block HTML index,
    /// returning a shared `Arc` slice without copying on repeated calls.
    pub fn details_blocks(&self) -> Arc<[HtmlDetailsBlock]> {
        if !self.may_have_details() {
            return Arc::from([]);
        }
        if let Some(full) = self.ctx.html_doc.get() {
            return Arc::clone(&full.details);
        }
        let idx = self
            .ctx
            .cross_block_index
            .get_or_init(|| Arc::new(build_cross_block_index(&self.root())));
        Arc::clone(&idx.indexed.details)
    }

    /// Computes exact HTML analysis for `range`.
    ///
    /// Every element, `<details>` block, container, link wrapper, and
    /// suppression interval overlapping `range` matches the corresponding
    /// entry in [`Self::html_document`], including cross-block HTML opened
    /// before `range.start()` or closed after `range.end()`.
    ///
    /// Warm queries over indexed cross-block HTML or large local HTML leaves
    /// perform zero source reads and `O((K + 1) log M)` overlap lookups.
    pub fn html_in_range(
        &self,
        range: TextRange,
    ) -> HtmlDocument {
        assert!(
            range.end() <= self.doc_len(),
            "query range end ({}) exceeds document length ({})",
            range.end(),
            self.doc_len()
        );
        analyze_tree_html_in_range(&self.root(), range)
    }

    /// Returns true when `offset` lies inside an HTML comment, CDATA section,
    /// or raw-text element that suppresses Markdown images and math.
    ///
    /// Runs in `O(1)` without reading the source when
    /// [`Self::may_have_cross_block_html`] is false, and in `O(log M)` against
    /// the cached document-wide HTML or cross-block index otherwise.
    pub fn is_html_image_suppressed(
        &self,
        offset: usize,
    ) -> bool {
        if !self.may_have_cross_block_html() {
            return false;
        }
        if let Some(full) = self.ctx.html_doc.get() {
            return full.doc.is_image_suppressed(offset);
        }
        let idx = self
            .ctx
            .cross_block_index
            .get_or_init(|| Arc::new(build_cross_block_index(&self.root())));
        idx.indexed.doc.is_image_suppressed(offset)
    }

    /// Returns true when any HTML image/math suppression interval overlaps
    /// `range`.
    ///
    /// Runs in `O(1)` without reading the source when
    /// [`Self::may_have_cross_block_html`] is false, and in `O(log M)` against
    /// the cached document-wide HTML or cross-block index otherwise.
    pub fn html_image_suppression_overlaps(
        &self,
        range: TextRange,
    ) -> bool {
        if range.is_empty() || !self.may_have_cross_block_html() {
            return false;
        }
        let check = |ranges: &[TextRange]| {
            let i = ranges.partition_point(|r| r.end() <= range.start());
            ranges.get(i).is_some_and(|r| r.start() < range.end())
        };
        if let Some(full) = self.ctx.html_doc.get() {
            return check(&full.doc.suppressed_images);
        }
        let idx = self
            .ctx
            .cross_block_index
            .get_or_init(|| Arc::new(build_cross_block_index(&self.root())));
        check(&idx.indexed.doc.suppressed_images)
    }

    /// Returns the enclosing `<a href="...">` wrap interval and URL target at
    /// `offset`, if any (and not inside an image-suppressed HTML region).
    ///
    /// Runs in `O(1)` without reading the source when
    /// [`Self::may_have_cross_block_html`] is false, and in `O(log M)` against
    /// the cached document-wide HTML or cross-block index otherwise.
    pub fn html_link_wrap_at(
        &self,
        offset: usize,
    ) -> Option<(TextRange, Arc<str>)> {
        if !self.may_have_cross_block_html() {
            return None;
        }
        let lookup = |doc: &HtmlDocument| {
            if doc.is_image_suppressed(offset) {
                return None;
            }
            let i = doc.link_wraps.partition_point(|(r, _)| r.end() <= offset);
            doc.link_wraps
                .get(i)
                .filter(|(r, _)| r.start() <= offset)
                .map(|(r, href)| (*r, Arc::clone(href)))
        };
        if let Some(full) = self.ctx.html_doc.get() {
            return lookup(&full.doc);
        }
        let idx = self
            .ctx
            .cross_block_index
            .get_or_init(|| Arc::new(build_cross_block_index(&self.root())));
        lookup(&idx.indexed.doc)
    }

    /// Returns true when any rendered HTML `<img>` overlaps `range`, reusing
    /// cached document-wide, cross-block, or large-leaf HTML indexes without
    /// re-reading the source or building a sliced [`HtmlDocument`].
    pub fn has_html_image_in(
        &self,
        range: TextRange,
    ) -> bool {
        assert!(
            range.end() <= self.doc_len(),
            "query range end ({}) exceeds document length ({})",
            range.end(),
            self.doc_len()
        );
        analyze_tree_html_has_image_in_range(&self.root(), range)
    }

    /// Resolves the active container chain, previous sibling list item,
    /// continuation prefixes, and indentation guides for `line` in
    /// `O(log N * depth + prefix_bytes)` without parsing inlines or cloning
    /// AST blocks.
    ///
    /// # Panics
    ///
    /// Panics if `line.end() > self.doc_len()`.
    #[track_caller]
    pub fn line_containers(
        &self,
        line: TextRange,
    ) -> LineContainerChain {
        assert!(
            line.end() <= self.doc_len(),
            "query range end ({}) exceeds document length ({})",
            line.end(),
            self.doc_len()
        );
        resolve_tree_line_container_chain(&self.root(), line)
    }

    /// Resolves the container prefix (content start byte, visual column,
    /// virtual tab spaces, and blockquote depth) for `line` in
    /// `O(log N * depth + prefix_bytes)`, including trailing blank lines
    /// continuing an open list item or footnote definition.
    ///
    /// # Panics
    ///
    /// Panics if `line.end() > self.doc_len()`.
    #[track_caller]
    pub fn line_continuation_prefix(
        &self,
        line: TextRange,
    ) -> LineContainerPrefix {
        assert!(
            line.end() <= self.doc_len(),
            "query range end ({}) exceeds document length ({})",
            line.end(),
            self.doc_len()
        );
        resolve_tree_line_continuation_prefix(&self.root(), line)
    }

    /// Compares two `DocumentTree`s for full structural equality iteratively
    /// without recursion (ignoring internal `NodeId`s and pointer identity).
    ///
    /// Checks document length, link and footnote definitions, and every block,
    /// container, table cell, and resolved inline node's kind, absolute spans,
    /// content flags, and metadata.
    pub fn structural_eq(
        &self,
        other: &Self,
    ) -> bool {
        if self.doc_len() != other.doc_len()
            || self.link_defs() != other.link_defs()
            || self.footnote_defs() != other.footnote_defs()
        {
            return false;
        }
        let mut stack = vec![(self.root(), other.root())];
        while let Some((a, b)) = stack.pop() {
            if a.kind() != b.kind()
                || a.range() != b.range()
                || a.content_flags() != b.content_flags()
                || a.child_count() != b.child_count()
            {
                return false;
            }
            let same_payload = match a.kind() {
                SyntaxKind::Document => true,
                SyntaxKind::Frontmatter => a.as_frontmatter() == b.as_frontmatter(),
                SyntaxKind::Heading => {
                    a.heading_info() == b.heading_info()
                        && a.text_lines() == b.text_lines()
                        && inline_list_structural_eq(&a.inlines().unwrap(), &b.inlines().unwrap())
                }
                SyntaxKind::Paragraph => {
                    a.text_lines() == b.text_lines()
                        && inline_list_structural_eq(&a.inlines().unwrap(), &b.inlines().unwrap())
                }
                SyntaxKind::BlockQuote => {
                    a.blockquote_marker_ranges() == b.blockquote_marker_ranges()
                        && a.blockquote_alert() == b.blockquote_alert()
                }
                SyntaxKind::List => a.list_info() == b.list_info(),
                SyntaxKind::ListItem => a.list_item_info() == b.list_item_info(),
                SyntaxKind::CodeBlock => {
                    a.code_block_kind() == b.code_block_kind() && a.code_lines() == b.code_lines()
                }
                SyntaxKind::HtmlBlock => {
                    a.html_block_kind() == b.html_block_kind() && a.html_lines() == b.html_lines()
                }
                SyntaxKind::Table => {
                    a.table_alignments() == b.table_alignments()
                        && a.table_delimiter_range() == b.table_delimiter_range()
                        && a.table_has_bare_cr() == b.table_has_bare_cr()
                }
                SyntaxKind::TableRow => {
                    let a_info = a.table_row_info();
                    let b_info = b.table_row_info();
                    a_info == b_info
                        && a.table_cells() == b.table_cells()
                        && (0..a_info.map_or(0, |info| info.cell_count)).all(|ci| {
                            inline_list_structural_eq(
                                &a.table_cell_inlines(ci).unwrap(),
                                &b.table_cell_inlines(ci).unwrap(),
                            )
                        })
                }
                SyntaxKind::FootnoteDefinition => a.footnote_def_info() == b.footnote_def_info(),
                SyntaxKind::LinkDefinition => a.link_def() == b.link_def(),
                SyntaxKind::ThematicBreak => a.thematic_break_marker() == b.thematic_break_marker(),
            };
            if !same_payload {
                return false;
            }
            for i in (0..a.child_count()).rev() {
                stack.push((a.child(i).unwrap(), b.child(i).unwrap()));
            }
        }
        true
    }
}

fn inline_list_structural_eq(
    a: &InlineList,
    b: &InlineList,
) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut stack: Vec<(InlineNode, InlineNode)> = a.iter().zip(b.iter()).rev().collect();
    while let Some((na, nb)) = stack.pop() {
        if na.range() != nb.range()
            || na.kind() != nb.kind()
            || na.code_span_content_range() != nb.code_span_content_range()
            || na.link_label_range() != nb.link_label_range()
            || na.link_ref_label_range() != nb.link_ref_label_range()
            || na.child_count() != nb.child_count()
        {
            return false;
        }
        for i in (0..na.child_count()).rev() {
            stack.push((na.child(i).unwrap(), nb.child(i).unwrap()));
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::sync::Arc;
    use std::sync::Mutex;

    use super::ContentFlags;
    use super::DocumentTree;
    use super::InlineNodeKind;
    use super::SyntaxKind;
    use crate::Options;
    use crate::TextRange;
    use crate::TextSource;

    struct CountingSource {
        text: String,
        reads: Mutex<Vec<TextRange>>,
        byte_at_calls: std::sync::atomic::AtomicUsize,
    }

    impl CountingSource {
        fn new(text: String) -> Arc<Self> {
            Arc::new(Self {
                text,
                reads: Mutex::new(Vec::new()),
                byte_at_calls: std::sync::atomic::AtomicUsize::new(0),
            })
        }

        fn reset_reads(&self) {
            self.reads.lock().unwrap().clear();
            self.byte_at_calls
                .store(0, std::sync::atomic::Ordering::Relaxed);
        }

        fn read_count(&self) -> usize {
            self.reads.lock().unwrap().len()
        }

        fn byte_at_count(&self) -> usize {
            self.byte_at_calls
                .load(std::sync::atomic::Ordering::Relaxed)
        }

        fn total_bytes_read(&self) -> usize {
            self.reads.lock().unwrap().iter().map(|r| r.len()).sum()
        }
    }

    impl TextSource for CountingSource {
        fn byte_len(&self) -> usize {
            self.text.len()
        }

        fn byte_at(
            &self,
            offset: usize,
        ) -> Option<u8> {
            self.byte_at_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.text.as_bytes().get(offset).copied()
        }

        fn slice_range(
            &self,
            range: TextRange,
        ) -> Cow<'_, str> {
            self.reads.lock().unwrap().push(range);
            Cow::Borrowed(range.slice(&self.text))
        }
    }

    #[test]
    fn document_tree_matches_legacy_parse_across_rich_markdown() {
        let doc = "---\ntitle: demo\n---\n\n\
            # Heading {#top}\n\n\
            Intro with **bold *nested***, `code`, [ref][k], and [^fn].\n\n\
            > [!NOTE]\n\
            > - [x] task one\n\
            >   - nested child\n\
            > - [ ] task two\n\n\
            1. first\n\
            2. second\n\n\
            | A | B |\n\
            | :--- | ---: |\n\
            | *c1* | `c2` |\n\
            | plain | **d2** |\n\n\
            ```rust\nfn main() {}\n```\n\n\
            <div>\nhtml\n</div>\n\n\
            ---\n\n\
            [^fn]: Footnote paragraph.\n\n\
            [k]: https://example.com \"title\"\n";

        let tree = DocumentTree::from_str(doc, Options::extended());
        let fm = tree.frontmatter().expect("frontmatter");
        assert_eq!(fm.open_fence.slice(doc), "---");
        assert_eq!(tree.block_count(), 11);
        assert!(tree.structural_eq(&DocumentTree::from_str(doc, Options::extended())));
        assert!(
            tree.root().content_flags().contains(
                ContentFlags::FRONTMATTER
                    .union(ContentFlags::HEADING)
                    .union(ContentFlags::BLOCKQUOTE)
                    .union(ContentFlags::LIST)
                    .union(ContentFlags::TABLE)
                    .union(ContentFlags::CODE_BLOCK)
                    .union(ContentFlags::HTML_BLOCK)
                    .union(ContentFlags::FOOTNOTE_DEF)
                    .union(ContentFlags::LINK_DEF)
                    .union(ContentFlags::THEMATIC_BREAK)
                    .union(ContentFlags::TASK_ITEM)
            )
        );
    }

    #[test]
    fn parent_sibling_and_offset_navigation_work_across_nested_containers_and_inlines() {
        let doc = "> - [x] **alpha *beta*** and [link](url)\n> - second\n\n| H1 | H2 |\n| - | - \
                   |\n| r1a | r1b |\n| r2a | r2b |\n";
        let tree = DocumentTree::from_str(doc, Options::extended());

        let beta_pos = doc.find("beta").unwrap();
        let leaf = tree.node_at_offset(beta_pos);
        assert_eq!(leaf.kind(), SyntaxKind::Paragraph);

        let ancestor_kinds: Vec<SyntaxKind> = leaf.ancestors().map(|n| n.kind()).collect();
        assert_eq!(
            ancestor_kinds,
            vec![
                SyntaxKind::Paragraph,
                SyntaxKind::ListItem,
                SyntaxKind::List,
                SyntaxKind::BlockQuote,
                SyntaxKind::Document,
            ]
        );

        // Sibling navigation between list items inside the blockquote.
        let item0 = leaf.parent().unwrap();
        assert_eq!(item0.list_item_info().unwrap().item_index, 0);
        assert!(item0.prev_sibling().is_none());
        let item1 = item0.next_sibling().expect("second item");
        assert_eq!(item1.list_item_info().unwrap().item_index, 1);
        assert_eq!(item1.prev_sibling(), Some(item0.clone()));
        assert!(item1.next_sibling().is_none());

        // Inline parent, sibling, delimiter, and walk navigation.
        let inlines = leaf.inlines().expect("paragraph inlines");
        let beta_node = inlines.inline_at_offset(beta_pos).expect("beta text");
        assert_eq!(beta_node.kind(), &InlineNodeKind::Text);
        assert_eq!(beta_node.range().slice(doc), "beta");

        let em = beta_node.parent().expect("emphasis");
        assert_eq!(em.kind(), &InlineNodeKind::Emphasis { marker: b'*' });
        assert_eq!(em.content_range().unwrap().slice(doc), "beta");
        let strong = em.parent().expect("strong");
        assert_eq!(strong.kind(), &InlineNodeKind::Strong { marker: b'*' });
        assert!(strong.parent().is_none());

        let after_strong = strong.next_sibling().expect("text after strong");
        assert_eq!(after_strong.range().slice(doc), " and ");
        let link = after_strong.next_sibling().expect("link");
        assert_eq!(link.prev_sibling(), Some(after_strong));
        assert_eq!(link.link_label_range().unwrap().slice(doc), "link");
        assert_eq!(link.content_range().unwrap().slice(doc), "link");

        // Pre-order walk visits strong before its children and link last.
        let walked: Vec<TextRange> = inlines.walk().map(|n| n.range()).collect();
        assert_eq!(walked[0], strong.range());
        assert_eq!(walked.last().copied(), Some(link.child(0).unwrap().range()));

        // Table row sibling and parent navigation.
        let r2b_pos = doc.find("r2b").unwrap();
        let r2 = tree.node_at_offset(r2b_pos);
        assert_eq!(r2.kind(), SyntaxKind::TableRow);
        assert!(!r2.table_row_info().unwrap().is_header);
        assert_eq!(r2.table_row_info().unwrap().body_row_index, Some(1));
        let r1 = r2.prev_sibling().expect("row 1");
        assert_eq!(r1.table_row_info().unwrap().body_row_index, Some(0));
        let header = r1.prev_sibling().expect("header");
        assert!(header.table_row_info().unwrap().is_header);
        assert_eq!(header.table_row_info().unwrap().body_row_index, None);
        assert!(header.prev_sibling().is_none());
        assert_eq!(header.next_sibling(), Some(r1.clone()));
        assert_eq!(r1.next_sibling(), Some(r2.clone()));
        assert_eq!(header.parent().unwrap().kind(), SyntaxKind::Table);
    }

    #[test]
    fn nested_sum_trees_and_lazy_inlines_only_parse_visible_slice_and_cache_hits_do_zero_reads() {
        // Large blockquoted list (500 items).
        let mut quoted = String::new();
        for i in 0..500 {
            quoted.push_str(&format!("> - item **{i}**\n"));
        }
        let target_pos = quoted.find("item **450**").unwrap();
        let query = TextRange::new(target_pos, target_pos + 12);

        let counting = CountingSource::new(quoted.clone());
        let tree = DocumentTree::from_arc(Arc::clone(&counting) as _, Options::extended());
        counting.reset_reads();

        let top = tree.containers_overlapping(query);
        assert_eq!(top.len(), 1);
        assert_eq!(top[0].kind(), SyntaxKind::BlockQuote);
        let lists = top[0].children_overlapping(query);
        assert_eq!(lists.len(), 1);
        let items = lists[0].children_overlapping(query);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].list_item_info().unwrap().item_index, 450);
        let para = items[0].children_overlapping(query).pop().unwrap();
        // Structural navigation performed zero source reads.
        assert_eq!(counting.read_count(), 0);

        let inlines = para.inlines().unwrap();
        assert!(!inlines.is_empty());
        assert_eq!(counting.read_count(), 1);
        assert!(
            counting.total_bytes_read() < 64,
            "quoted list query read {} bytes out of {}",
            counting.total_bytes_read(),
            quoted.len()
        );

        // Cache hit performs zero source reads.
        counting.reset_reads();
        let inlines_again = para.inlines().unwrap();
        assert_eq!(inlines_again.len(), inlines.len());
        assert_eq!(counting.read_count(), 0);

        // Large table (500 rows).
        let mut table_doc = String::from("| Col1 | Col2 | Col3 |\n| --- | --- | --- |\n");
        for i in 0..500 {
            table_doc.push_str(&format!("| **row {i}** | val {i} | `c{i}` |\n"));
        }
        let row_pos = table_doc.find("row 420").unwrap();
        let row_query = TextRange::new(row_pos, row_pos + 7);
        let t_counting = CountingSource::new(table_doc.clone());
        let t_tree = DocumentTree::from_arc(Arc::clone(&t_counting) as _, Options::extended());
        t_counting.reset_reads();

        let tables = t_tree.containers_overlapping(row_query);
        assert_eq!(tables.len(), 1);
        let rows = tables[0].children_overlapping(row_query);
        assert_eq!(rows.len(), 1);
        let cell0 = rows[0].table_cell_inlines(0).unwrap();
        assert_eq!(
            cell0
                .first()
                .unwrap()
                .content_range()
                .unwrap()
                .slice(&table_doc),
            "row 420"
        );
        assert_eq!(t_counting.read_count(), 1);
        assert!(
            t_counting.total_bytes_read() < 64,
            "table row query read {} bytes out of {}",
            t_counting.total_bytes_read(),
            table_doc.len()
        );

        // Reading the remaining cells of the same row hits cache with 0 reads.
        t_counting.reset_reads();
        let cell1 = rows[0].table_cell_inlines(1).unwrap();
        let cell2 = rows[0].table_cell_inlines(2).unwrap();
        assert_eq!(cell1.first().unwrap().range().slice(&table_doc), "val 420");
        assert_eq!(
            cell2
                .first()
                .unwrap()
                .code_span_content_range()
                .unwrap()
                .slice(&table_doc),
            "c420"
        );
        assert_eq!(t_counting.read_count(), 0);
    }

    #[test]
    fn deeply_nested_blocks_and_inlines_construct_navigate_materialize_and_drop_safely() {
        let mut deep_quotes = String::new();
        for _ in 0..200 {
            deep_quotes.push_str("> ");
        }
        deep_quotes.push_str(&"*".repeat(300));
        deep_quotes.push('x');
        deep_quotes.push_str(&"*".repeat(300));
        deep_quotes.push('\n');

        let tree = DocumentTree::from_str(&deep_quotes, Options::extended());
        let x_pos = deep_quotes.find('x').unwrap();
        let leaf = tree.node_at_offset(x_pos);
        assert_eq!(leaf.kind(), SyntaxKind::Paragraph);
        let inlines = leaf.inlines().unwrap();
        let x_inl = inlines.inline_at_offset(x_pos).unwrap();
        assert_eq!(x_inl.range().slice(&deep_quotes), "x");
        assert!(x_inl.ancestors().count() >= 100);

        // Iterative walk and structural_eq succeed without stack overflow.
        let expected = DocumentTree::from_str(&deep_quotes, Options::extended());
        assert!(tree.structural_eq(&expected));
        assert!(tree.root().walk().count() >= 64);

        drop(x_inl);
        drop(inlines);
        drop(leaf);
        drop(tree);
    }

    #[test]
    fn huge_lists_blank_gaps_covering_node_and_snapshot_equality() {
        // 1. Top-level list and its first item have distinct, stable NodeIds.
        let simple_list = "- a\n- b\n";
        let tree = DocumentTree::from_str(simple_list, Options::extended());
        let list = tree.root().child(0).unwrap();
        let item0 = list.child(0).unwrap();
        assert_eq!(list.kind(), SyntaxKind::List);
        assert_eq!(item0.kind(), SyntaxKind::ListItem);
        assert_ne!(list.id(), item0.id());
        let list_again = tree
            .containers_overlapping(TextRange::new(0, 3))
            .pop()
            .unwrap();
        assert_eq!(list, list_again);

        // 2. Huge top-level list queries and covering_node stay O(log N).
        let mut huge_list = String::new();
        for i in 0..20_000 {
            huge_list.push_str(&format!("- item {i}\n"));
        }
        let huge_tree = DocumentTree::from_str(&huge_list, Options::extended());
        let hit = huge_tree.node_at_offset(2);
        assert_eq!(hit.kind(), SyntaxKind::Paragraph);
        assert_eq!(
            hit.parent().unwrap().list_item_info().unwrap().item_index,
            0
        );
        let top = huge_tree.containers_overlapping(TextRange::new(0, 5));
        assert_eq!(top.len(), 1);
        assert_eq!(top[0].kind(), SyntaxKind::List);
        let cov = huge_tree.covering_node(TextRange::new(0, huge_list.len() - 1));
        assert_eq!(cov.kind(), SyntaxKind::List);
        let single_cov = huge_tree.covering_node(TextRange::new(2, 6));
        assert_eq!(single_cov.kind(), SyntaxKind::Paragraph);

        // 3. Separate snapshots keep isolated inline resolution and compare
        //    unequal via PartialEq.
        let tree_a = DocumentTree::from_str("[k]\n\n[k]: https://a.example\n", Options::extended());
        let tree_b = DocumentTree::from_str("[k]\n\n[k]: https://b.example\n", Options::extended());
        let node_a = tree_a.root().child(0).unwrap();
        let node_b = tree_b.root().child(0).unwrap();
        assert_ne!(node_a, node_b);
        let inl_a = node_a.inlines().unwrap();
        let inl_b = node_b.inlines().unwrap();
        assert!(matches!(
            inl_a.first().unwrap().kind(),
            InlineNodeKind::Link { destination, .. } if destination.as_ref() == "https://a.example"
        ));
        assert!(matches!(
            inl_b.first().unwrap().kind(),
            InlineNodeKind::Link { destination, .. } if destination.as_ref() == "https://b.example"
        ));

        // 4. Out-of-bounds usize::MAX child index returns None cleanly, and
        //    thousands of blank lines collapse into a single lead_gap.
        let two_lists = DocumentTree::from_str("- a\n* b", Options::extended());
        assert!(
            two_lists
                .root()
                .child(1)
                .unwrap()
                .child(usize::MAX)
                .is_none()
        );

        let blank_gap = format!("{}tail\n", " \n".repeat(4_000));
        let gap_tree = DocumentTree::from_str(&blank_gap, Options::extended());
        let found = gap_tree.containers_overlapping(TextRange::new(0, blank_gap.len()));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].kind(), SyntaxKind::Paragraph);
        assert_eq!(found[0].range().slice(&blank_gap), "tail");
        assert!(
            gap_tree
                .containers_overlapping(TextRange::new(0, blank_gap.len() - 6))
                .is_empty()
        );

        let list_gap = format!("- first\n{}- second\n", " \n".repeat(4_000));
        let lg_tree = DocumentTree::from_str(&list_gap, Options::extended());
        let list_node = lg_tree.root().child(0).unwrap();
        assert_eq!(list_node.kind(), SyntaxKind::List);
        let mid_gap = TextRange::new(100, list_gap.len() - 100);
        assert!(list_node.children_overlapping(mid_gap).is_empty());
        let both = list_node.children_overlapping(TextRange::new(0, list_gap.len()));
        assert_eq!(both.len(), 2);
        assert_eq!(both[0].list_item_info().unwrap().item_index, 0);
        assert_eq!(both[1].list_item_info().unwrap().item_index, 1);
    }

    #[test]
    fn html_document_details_and_viewport_agree_on_rich_documents() {
        let docs = [
            // 1. Rich cross-block HTML: comments, CDATA, raw-text, details,
            //    quoted details, links, code wrappers, containers, headings,
            //    rules, breaks, entities, tables, lists, processing instruction.
            "\n\n<div align=\"center\">\n\n\
            Intro with <b>bold</b>, <img src=\"a.png\" alt=\"a\">, and <br> break.\n\n\
            <details open>\n\
            <!-- header comment -->\n\
            <summary><b>Summary</b> *title* &amp; `code`</summary>\n\n\
            Body inside details with <a href=\"https://example.com\">\n\n\
            ![pic](b.png)\n\n\
            </a> and <code>spell\n\n\
            suppressed</code>.\n\n\
            > <details>\n\
            > <summary>Quoted\n\
            > summary</summary>\n\
            >\n\
            > > nested body\n\
            > </details>\n\n\
            </details>\n\n\
            <!-- comment start\n\n\
            plain skipped paragraph\n\n\
            ```\nclosed inside fence -->\n```\n\n\
            <![CDATA[ cdata start\n\n\
            middle\n\n\
            end ]]>\n\n\
            <?xml version=\"1.0\"?>\n\n\
            <script>\n\n\
            var x = 1;\n\n\
            </script>\n\n\
            - <div>item one\n\
            - plain item two\n\
            - item three</div>\n\n\
            | H1 | H2 |\n\
            | - | - |\n\
            | <em>cell</em> | <b>two</b> |\n\n\
            <h1>Block &amp; Heading</h1>\n\n\
            <hr>\n\n\
            </div>\n\n",
            // 2. Unclosed comment + trailing blank lines.
            "\n<!-- unclosed comment\n\nstill suppressed\n\n\n",
            // 3. Plaintext raw-text tag through EOF.
            "before <b>ok</b>\n\n<plaintext>\n\nignored <img>\n\n</plaintext>\n\nstill ignored\n",
            // 4. Nested details with rejected summary and table inside summary.
            "<details>\n<summary>\n\n| A | B |\n| - | - |\n| 1 | 2 |\n\n</summary>\nbody\n</details>\n\
            <details>text before summary<summary>ignored</summary></details>\n",
        ];

        for (doc_idx, doc) in docs.iter().enumerate() {
            let tree = DocumentTree::from_str(doc, Options::extended());
            let expected = tree.html_document();

            // Cold tree: exercise CrossBlockIndex path directly (without
            // warming html_doc first).
            let fresh = DocumentTree::from_str(doc, Options::extended());
            let details = fresh.details_blocks();
            assert_eq!(
                details.as_ref(),
                expected.details.as_slice(),
                "details_blocks mismatch on doc {doc_idx}"
            );

            let len = doc.len();
            let step = (len / 11).max(1);
            let mut start = 0;
            while start < len {
                for width in [1, 17, 64, 180] {
                    let end = (start + width).min(len);
                    let vp = TextRange::new(start, end);
                    let got = fresh.html_in_range(vp);
                    assert_eq!(
                        got.images,
                        expected
                            .images
                            .iter()
                            .filter(|x| x.range.overlaps(vp))
                            .cloned()
                            .collect::<Vec<_>>(),
                        "images mismatch on doc {doc_idx} vp {vp:?}"
                    );
                    assert_eq!(
                        got.details,
                        expected
                            .details
                            .iter()
                            .filter(|x| x.range.overlaps(vp))
                            .cloned()
                            .collect::<Vec<_>>(),
                        "details mismatch on doc {doc_idx} vp {vp:?}"
                    );
                    assert_eq!(
                        got.inline_styles,
                        expected
                            .inline_styles
                            .iter()
                            .filter(|x| x.range.overlaps(vp))
                            .cloned()
                            .collect::<Vec<_>>(),
                        "inline_styles mismatch on doc {doc_idx} vp {vp:?}"
                    );
                    assert_eq!(
                        got.containers,
                        expected
                            .containers
                            .iter()
                            .filter(|x| x.range.overlaps(vp))
                            .cloned()
                            .collect::<Vec<_>>(),
                        "containers mismatch on doc {doc_idx} vp {vp:?}"
                    );
                    assert_eq!(
                        got.breaks,
                        expected
                            .breaks
                            .iter()
                            .filter(|x| x.range.overlaps(vp))
                            .cloned()
                            .collect::<Vec<_>>(),
                        "breaks mismatch on doc {doc_idx} vp {vp:?}"
                    );
                    assert_eq!(
                        got.links,
                        expected
                            .links
                            .iter()
                            .filter(|x| x.range.overlaps(vp))
                            .cloned()
                            .collect::<Vec<_>>(),
                        "links mismatch on doc {doc_idx} vp {vp:?}"
                    );
                    assert_eq!(
                        got.headings,
                        expected
                            .headings
                            .iter()
                            .filter(|x| x.range.overlaps(vp))
                            .cloned()
                            .collect::<Vec<_>>(),
                        "headings mismatch on doc {doc_idx} vp {vp:?}"
                    );
                    assert_eq!(
                        got.rules,
                        expected
                            .rules
                            .iter()
                            .filter(|x| x.range.overlaps(vp))
                            .cloned()
                            .collect::<Vec<_>>(),
                        "rules mismatch on doc {doc_idx} vp {vp:?}"
                    );
                    assert_eq!(
                        got.entities,
                        expected
                            .entities
                            .iter()
                            .filter(|x| x.range.overlaps(vp))
                            .cloned()
                            .collect::<Vec<_>>(),
                        "entities mismatch on doc {doc_idx} vp {vp:?}"
                    );
                    assert_eq!(
                        got.summary_text,
                        expected
                            .summary_text
                            .iter()
                            .copied()
                            .filter(|r| r.overlaps(vp))
                            .collect::<Vec<_>>(),
                        "summary_text mismatch on doc {doc_idx} vp {vp:?}"
                    );
                    assert_eq!(
                        got.suppressed_images,
                        expected
                            .suppressed_images
                            .iter()
                            .copied()
                            .filter(|r| r.overlaps(vp))
                            .collect::<Vec<_>>(),
                        "suppressed_images mismatch on doc {doc_idx} vp {vp:?}"
                    );
                    assert_eq!(
                        got.suppressed_spell,
                        expected
                            .suppressed_spell
                            .iter()
                            .copied()
                            .filter(|r| r.overlaps(vp))
                            .collect::<Vec<_>>(),
                        "suppressed_spell mismatch on doc {doc_idx} vp {vp:?}"
                    );
                    assert_eq!(
                        got.link_wraps,
                        expected
                            .link_wraps
                            .iter()
                            .filter(|(r, _)| r.overlaps(vp))
                            .cloned()
                            .collect::<Vec<_>>(),
                        "link_wraps mismatch on doc {doc_idx} vp {vp:?}"
                    );
                }
                start += step;
            }
        }
    }

    #[test]
    fn html_sum_tree_flags_and_caches_keep_queries_local_with_zero_warm_reads() {
        // 1. Pure Markdown performs zero slice_range and zero byte_at calls.
        let mut plain = String::new();
        for i in 0..500 {
            plain.push_str(&format!("Paragraph number {i} with **bold** text.\n\n"));
        }
        let plain_src = CountingSource::new(plain);
        let plain_tree = DocumentTree::from_arc(Arc::clone(&plain_src) as _, Options::extended());
        plain_src.reset_reads();
        assert!(!plain_tree.has_html_syntax());
        assert!(!plain_tree.may_have_cross_block_html());
        assert!(!plain_tree.may_have_details());
        assert!(plain_tree.details_blocks().is_empty());
        assert!(plain_tree.html_document().images.is_empty());
        assert!(
            plain_tree
                .html_in_range(TextRange::new(0, plain_tree.doc_len()))
                .images
                .is_empty()
        );
        assert_eq!(plain_src.read_count(), 0);
        assert_eq!(plain_src.byte_at_count(), 0);

        // 2. Local-only HTML (<b>, <img>) skips details in O(1) and scans only
        //    the visible paragraph in html_in_range.
        let mut local_html = String::new();
        for i in 0..500 {
            local_html.push_str(&format!("Item {i} with <b>bold {i}</b>.\n\n"));
        }
        let target = local_html.find("Item 320").unwrap();
        let vp = TextRange::new(target, target + 25);
        let local_src = CountingSource::new(local_html.clone());
        let local_tree = DocumentTree::from_arc(Arc::clone(&local_src) as _, Options::extended());
        local_src.reset_reads();
        assert!(local_tree.has_html_syntax());
        assert!(!local_tree.may_have_cross_block_html());
        assert!(!local_tree.may_have_details());
        assert!(local_tree.details_blocks().is_empty());
        assert_eq!(local_src.read_count(), 0);
        assert_eq!(local_src.byte_at_count(), 0);
        let vp_html = local_tree.html_in_range(vp);
        assert_eq!(vp_html.inline_styles.len(), 1);
        assert!(
            local_src.total_bytes_read() < 128,
            "local html_in_range read {} bytes out of {}",
            local_src.total_bytes_read(),
            local_html.len()
        );

        // 3. Two <details> blocks inside 500 plain paragraphs skip all 500
        //    plain paragraphs via SumTree capability flags.
        let mut sparse_details = String::from("<details><summary>Top</summary>\n\n");
        for i in 0..500 {
            sparse_details.push_str(&format!("Plain paragraph {i} inside details.\n\n"));
        }
        sparse_details.push_str("</details>\n");
        let det_src = CountingSource::new(sparse_details.clone());
        let det_tree = DocumentTree::from_arc(Arc::clone(&det_src) as _, Options::extended());
        det_src.reset_reads();
        let details = det_tree.details_blocks();
        assert_eq!(details.len(), 1);
        assert_eq!(details[0].summary, "Top");
        assert!(
            det_src.total_bytes_read() < 512,
            "sparse details scan read {} bytes out of {}",
            det_src.total_bytes_read(),
            sparse_details.len()
        );

        // 4. Cross-block comment opened in a Type 6 HTML block spanning 500
        //    paragraphs skips all 500 intermediate paragraphs via
        //    HAS_COMMENT_CLOSE.
        let mut long_comment = String::from("<div><!-- open\n\n");
        for i in 0..500 {
            long_comment.push_str(&format!("Commented paragraph {i} with <b>tag</b>.\n\n"));
        }
        long_comment.push_str("close -->\n");
        let com_src = CountingSource::new(long_comment.clone());
        let com_tree = DocumentTree::from_arc(Arc::clone(&com_src) as _, Options::extended());
        com_src.reset_reads();
        let com_html = com_tree.html_document();
        assert_eq!(com_html.suppressed_images.len(), 1);
        assert!(com_html.inline_styles.is_empty());
        assert!(
            com_src.total_bytes_read() < 256,
            "long comment scan read {} bytes out of {}",
            com_src.total_bytes_read(),
            long_comment.len()
        );

        // 5. After html_document() warms the cache, html_in_range() and
        //    details_blocks() reuse it with zero slice_range and zero byte_at
        //    calls.
        com_src.reset_reads();
        let mid_vp = TextRange::new(long_comment.len() / 2, long_comment.len() / 2 + 10);
        let mid_html = com_tree.html_in_range(mid_vp);
        assert_eq!(mid_html.suppressed_images.len(), 1);
        assert_eq!(com_src.read_count(), 0);
        assert_eq!(com_src.byte_at_count(), 0);
    }

    #[test]
    fn partitioned_html_index_handles_adversarial_cases_and_zero_read_warm_queries() {
        // 1. Viewport overlapping only the blockquote prefix, indentation, or
        //    list-continuation indentation of a `<details>` block must include
        //    that block.
        let prefix_cases = [
            ("> <details>\n> body\n> </details>\n", 0usize),
            ("   <details>\n   body\n   </details>   \n", 0usize),
            ("- item\n\n  <details>\n  body\n  </details>\n", 8usize),
        ];
        for (idx, (doc, prefix_offset)) in prefix_cases.iter().enumerate() {
            let expected = DocumentTree::from_str(doc, Options::extended()).html_document();
            let tree = DocumentTree::from_str(doc, Options::extended());
            assert_eq!(
                expected.details.len(),
                1,
                "expected 1 details in case {idx}"
            );
            let vp_start = TextRange::new(*prefix_offset, *prefix_offset + 1);
            assert_eq!(
                tree.html_in_range(vp_start).details,
                expected.details,
                "prefix viewport missed details on case {idx}"
            );
            let close_end = expected.details[0].range.end();
            let vp_end = TextRange::new(close_end - 1, close_end);
            assert_eq!(
                tree.html_in_range(vp_end).details,
                expected.details,
                "closing-line viewport missed details on case {idx}"
            );
        }

        // 2. Adversarial unbalanced, cross-leaf, split-delimiter, heading-attr,
        //    and table-cell cases match full `html_document()` bit-for-bit on
        //    every viewport slice (exercising the cold CrossBlockIndex path).
        let adversarial = [
            "Hello <code>open `</code>`\n\nstill code\n\n</code>\n",
            "<div><p></div></p>\n\nafter\n",
            "<div>\n\n<p>inner</div></p>\n\nafter\n",
            "<code>open</code attr=1>\n\nstill code\n\n</code>\n",
            "<a href=\"https://outer.test\">\n\nMid <a href=\"https://inner.test\">x</a>\n\nafter\n\n</a>\n",
            "<div>\n\nclose</div><div>reopen\n\n</div>\n",
            "> <div>\n>\n> hello\n>\n> </div>\n",
            "> <code>\n>\n> hello\n>\n> </code>\n",
            "- <div>\n\n  hello\n\n  </div>\n",
            "a <code>\n\n# <code> {title=\"</code>\"}\n\nafter\n\n</code>\n",
            "a <code>\n\n| H |\n| - |\n| <code> | </code> |\n\nafter\n\n</code>\n",
            "<div><!--x-\n\n-> <img src=x> --> <img src=y>\n",
            "<details><summary>\n\n<span>Summary in Set B HtmlBlock</span>\n\n</summary>\n\n<img src=pic.png>\n\n</details>\n",
            "<a href=\"https://wrap.test\">\n\n<img src=linked.png>\n\n</a>\n",
        ];
        for (idx, doc) in adversarial.iter().enumerate() {
            let expected = DocumentTree::from_str(doc, Options::extended()).html_document();
            let tree = DocumentTree::from_str(doc, Options::extended());
            for start in (0..doc.len()).step_by(3) {
                let vp = TextRange::new(start, (start + 7).min(doc.len()));
                let got = tree.html_in_range(vp);
                assert_eq!(
                    got.images,
                    expected
                        .images
                        .iter()
                        .filter(|x| x.range.overlaps(vp))
                        .cloned()
                        .collect::<Vec<_>>(),
                    "adversarial images mismatch on case {idx} vp {vp:?}"
                );
                assert_eq!(
                    got.summary_text,
                    expected
                        .summary_text
                        .iter()
                        .copied()
                        .filter(|r| r.overlaps(vp))
                        .collect::<Vec<_>>(),
                    "adversarial summary_text mismatch on case {idx} vp {vp:?}"
                );
                assert_eq!(
                    got.suppressed_spell,
                    expected
                        .suppressed_spell
                        .iter()
                        .copied()
                        .filter(|r| r.overlaps(vp))
                        .collect::<Vec<_>>(),
                    "adversarial spell mismatch on case {idx} vp {vp:?}"
                );
                assert_eq!(
                    got.link_wraps,
                    expected
                        .link_wraps
                        .iter()
                        .filter(|(r, _)| r.overlaps(vp))
                        .cloned()
                        .collect::<Vec<_>>(),
                    "adversarial link_wraps mismatch on case {idx} vp {vp:?}"
                );
                assert_eq!(
                    got.containers,
                    expected
                        .containers
                        .iter()
                        .filter(|x| x.range.overlaps(vp))
                        .cloned()
                        .collect::<Vec<_>>(),
                    "adversarial containers mismatch on case {idx} vp {vp:?}"
                );
                assert_eq!(
                    got.details,
                    expected
                        .details
                        .iter()
                        .filter(|x| x.range.overlaps(vp))
                        .cloned()
                        .collect::<Vec<_>>(),
                    "adversarial details mismatch on case {idx} vp {vp:?}"
                );
            }
            // Full-range html_in_range preserves all status booleans too.
            let full_vp = tree.html_in_range(TextRange::new(0, doc.len()));
            assert_eq!(
                full_vp, *expected,
                "full-range html_in_range mismatch on case {idx}"
            );
        }

        // 3. Outer <div> wrapping 1,000 <details> blocks answers warm viewport
        //    queries with zero reads on Set A and only the single visible Set B
        //    paragraph.
        let mut nested_details = String::from("<div align=\"center\">\n\n");
        for i in 0..1_000 {
            nested_details.push_str(&format!(
                "<details><summary>S{i}</summary>\n\nBody {i} <b>hi</b>.\n\n</details>\n\n"
            ));
        }
        nested_details.push_str("</div>\n");
        let nd_src = CountingSource::new(nested_details.clone());
        let nd_tree = DocumentTree::from_arc(Arc::clone(&nd_src) as _, Options::extended());
        let b500 = nested_details.find("Body 500").unwrap();
        let first_nd = nd_tree.html_in_range(TextRange::new(b500, b500 + 20));
        assert_eq!(first_nd.containers.len(), 1);
        assert_eq!(first_nd.details.len(), 1);
        assert_eq!(first_nd.details[0].summary, "S500");

        let b750 = nested_details.find("Body 750").unwrap();
        nd_src.reset_reads();
        let second_nd = nd_tree.html_in_range(TextRange::new(b750, b750 + 20));
        assert_eq!(second_nd.containers.len(), 1);
        assert_eq!(second_nd.details.len(), 1);
        assert_eq!(second_nd.details[0].summary, "S750");
        assert!(
            nd_src.total_bytes_read() < 128,
            "warm viewport inside outer <div> read {} bytes out of {}",
            nd_src.total_bytes_read(),
            nested_details.len()
        );

        // 4. Large single-line Set A HtmlBlock (with <div>) and large Set B
        //    HtmlBlock (without cross-block tags) both answer repeated narrow
        //    viewport queries with zero slice_range AND zero byte_at calls.
        let mut big_set_a = String::from("<div>");
        for i in 0..1_000 {
            big_set_a.push_str(&format!("<span>line {i}</span> <br> "));
        }
        big_set_a.push_str("</div>\n");
        let a_src = CountingSource::new(big_set_a.clone());
        let a_tree = DocumentTree::from_arc(Arc::clone(&a_src) as _, Options::extended());
        let a500 = big_set_a.find("line 500").unwrap();
        let _ = a_tree.html_in_range(TextRange::new(a500, a500 + 10));
        a_src.reset_reads();
        let a800 = big_set_a.find("line 800").unwrap();
        let aq = a_tree.html_in_range(TextRange::new(a800, a800 + 20));
        assert_eq!(aq.containers.len(), 1);
        assert_eq!(aq.breaks.len(), 1);
        assert_eq!(a_src.read_count(), 0);
        assert_eq!(a_src.byte_at_count(), 0);

        let mut big_set_b = String::from("<table>\n");
        for i in 0..500 {
            big_set_b.push_str(&format!("<tr><td><b>row {i}</b><br></td></tr>\n"));
        }
        big_set_b.push_str("</table>\n");
        let b_src = CountingSource::new(big_set_b.clone());
        let b_tree = DocumentTree::from_arc(Arc::clone(&b_src) as _, Options::extended());
        assert!(!b_tree.may_have_cross_block_html());
        let r200 = big_set_b.find("row 200").unwrap();
        let _ = b_tree.html_in_range(TextRange::new(r200, r200 + 16));
        b_src.reset_reads();
        let r400 = big_set_b.find("row 400").unwrap();
        let bq = b_tree.html_in_range(TextRange::new(r400, r400 + 16));
        assert_eq!(bq.inline_styles.len(), 1);
        assert_eq!(bq.breaks.len(), 1);
        assert_eq!(b_src.read_count(), 0);
        assert_eq!(b_src.byte_at_count(), 0);

        let mut big_set_b_para = String::new();
        for i in 0..500 {
            big_set_b_para.push_str(&format!(
                "Line {i} with <em>emph {i}</em> and <img src=\"p{i}.png\"><br>\n"
            ));
        }
        let p_src = CountingSource::new(big_set_b_para.clone());
        let p_tree = DocumentTree::from_arc(Arc::clone(&p_src) as _, Options::extended());
        assert!(!p_tree.may_have_cross_block_html());
        let l200 = big_set_b_para.find("Line 200").unwrap();
        let l200_end = big_set_b_para[l200..].find('\n').unwrap() + l200;
        let _ = p_tree.html_in_range(TextRange::new(l200, l200_end));
        p_src.reset_reads();
        let l400 = big_set_b_para.find("Line 400").unwrap();
        let l400_end = big_set_b_para[l400..].find('\n').unwrap() + l400;
        let pq = p_tree.html_in_range(TextRange::new(l400, l400_end));
        assert_eq!(pq.inline_styles.len(), 1);
        assert_eq!(pq.images.len(), 1);
        assert_eq!(pq.breaks.len(), 1);
        assert_eq!(p_src.read_count(), 0);
        assert_eq!(p_src.byte_at_count(), 0);

        // 5. details_blocks() after html_document() shares one Arc slice.
        let det_doc = "<details><summary>One</summary>\n\nbody\n\n</details>\n";
        let det_tree = DocumentTree::from_str(det_doc, Options::extended());
        let _ = det_tree.html_document();
        let d1 = det_tree.details_blocks();
        let d2 = det_tree.details_blocks();
        assert!(Arc::ptr_eq(&d1, &d2));

        // 6. Thousands of unclosed `<summary>` openers produce only 1
        //    LocalEntryState transition (O(1) boundary memory).
        let mut many_summaries = String::new();
        for _ in 0..1_000 {
            many_summaries.push_str("<summary>\n\n");
        }
        let ms_tree = DocumentTree::from_str(&many_summaries, Options::extended());
        let ms_vp = ms_tree.html_in_range(TextRange::new(
            many_summaries.len() - 12,
            many_summaries.len(),
        ));
        assert!(ms_vp.has_cross_block_html);

        // 7. Warm full-range queries over `<plaintext>` followed by thousands
        //    of `<br>` paragraphs or thousands of `<code>` paragraphs prune
        //    suppressed and Set A subtrees during traversal with zero source
        //    reads.
        let mut suppressed_brs = String::from("<plaintext>\n\n");
        for i in 0..1_000 {
            suppressed_brs.push_str(&format!("Item {i}<br>\n\n"));
        }
        let sb_src = CountingSource::new(suppressed_brs.clone());
        let sb_tree = DocumentTree::from_arc(Arc::clone(&sb_src) as _, Options::extended());
        let _ = sb_tree.html_in_range(TextRange::new(0, 12));
        sb_src.reset_reads();
        let sb_full = sb_tree.html_in_range(TextRange::new(0, suppressed_brs.len()));
        assert_eq!(sb_full.suppressed_images.len(), 1);
        assert!(sb_full.breaks.is_empty());
        assert_eq!(sb_src.read_count(), 0);
        assert_eq!(sb_src.byte_at_count(), 0);

        let mut many_codes = String::new();
        for i in 0..1_000 {
            many_codes.push_str(&format!("Row {i} <code>c{i}</code>.\n\n"));
        }
        let mc_src = CountingSource::new(many_codes.clone());
        let mc_tree = DocumentTree::from_arc(Arc::clone(&mc_src) as _, Options::extended());
        let _ = mc_tree.html_in_range(TextRange::new(0, 20));
        mc_src.reset_reads();
        let last_row = many_codes.find("Row 999").unwrap();
        let mc_q = mc_tree.html_in_range(TextRange::new(last_row, many_codes.len()));
        assert_eq!(mc_q.inline_styles.len(), 1);
        assert_eq!(mc_src.read_count(), 0);
        assert_eq!(mc_src.byte_at_count(), 0);
    }

    #[test]
    fn line_containers_and_continuation_prefix_stay_local() {
        let options = Options::extended();

        // Locality on a 10,000-item list: querying line 5,000 reads only the
        // target line and immediate marker metadata.
        let mut big_list = String::new();
        for i in 1..=10_000 {
            big_list.push_str(&format!("{i}. item {i}\n"));
        }
        let src = CountingSource::new(big_list.clone());
        let tree = DocumentTree::from_arc(Arc::clone(&src) as _, options);
        src.reset_reads();
        let start = big_list.find("5000. item 5000").unwrap();
        let end = start + "5000. item 5000".len();
        let chain = tree.line_containers(TextRange::new(start, end));
        assert_eq!(chain.next_list_item_prefix.as_deref(), Some("5001. "));
        assert!(chain.previous_sibling.is_some());
        let pfx = tree.line_continuation_prefix(TextRange::new(start, end));
        assert_eq!(pfx.content_start, start + "5000. ".len());
        assert!(
            src.total_bytes_read() <= 256,
            "line queries on 10k-item list read {} bytes",
            src.total_bytes_read()
        );

        // Locality on a 100 KB single line: both `line_containers` and
        // `line_continuation_prefix` only inspect prefix bytes, never the body.
        let long_line = format!("> - {}\n", "a".repeat(100_000));
        let long_src = CountingSource::new(long_line.clone());
        let long_tree = DocumentTree::from_arc(Arc::clone(&long_src) as _, options);
        long_src.reset_reads();
        let line_range = TextRange::new(0, long_line.len() - 1);
        let lpfx = long_tree.line_continuation_prefix(line_range);
        assert_eq!(lpfx.content_start, 4);
        assert_eq!(lpfx.quote_depth, 1);
        let lchain = long_tree.line_containers(line_range);
        assert_eq!(lchain.containers.len(), 2);
        assert!(
            long_src.total_bytes_read() <= 64 && long_src.byte_at_count() <= 64,
            "long-line queries read {} slice bytes and {} byte_at calls",
            long_src.total_bytes_read(),
            long_src.byte_at_count()
        );

        // Deeply nested list + long indented continuation line: each leading
        // whitespace byte is scanned at most once rather than O(depth *
        // indent).
        let mut nested = String::new();
        for depth in 0..16 {
            nested.push_str(&"  ".repeat(depth));
            nested.push_str("- item\n");
        }
        let cont_start = nested.len();
        nested.push_str(&" ".repeat(2_000));
        nested.push_str("tail\n");
        let cont_end = nested.len() - 1;
        let nested_src = CountingSource::new(nested.clone());
        let nested_tree = DocumentTree::from_arc(Arc::clone(&nested_src) as _, options);
        nested_src.reset_reads();
        let npfx = nested_tree.line_continuation_prefix(TextRange::new(cont_start, cont_end));
        assert_eq!(npfx.content_col, 32);
        assert_eq!(npfx.content_start, cont_start + 32);
        assert!(
            nested_src.total_bytes_read() == 0 && nested_src.byte_at_count() <= 2_100,
            "nested continuation line read {} slice bytes and {} byte_at calls",
            nested_src.total_bytes_read(),
            nested_src.byte_at_count()
        );

        // `blockquote_marker_ranges_in_range`, `plain_text`, and
        // `heading_anchor` compute exact slices and slugs.
        let bq_doc = "> # Hello **World** &amp; `code`\n> line 2\n> line 3\n";
        let bq_tree = DocumentTree::from_str(bq_doc, options);
        let bq_node = bq_tree.root().child(0).unwrap();
        let line2_start = bq_doc.find("> line 2").unwrap();
        let markers = bq_node
            .blockquote_marker_ranges_in_range(TextRange::new(line2_start, bq_doc.len()))
            .unwrap();
        assert_eq!(markers.len(), 2);
        assert_eq!(markers[0].start(), line2_start);
        let h_node = bq_node.child(0).unwrap();
        assert_eq!(h_node.plain_text().as_deref(), Some("Hello World & code"));
        assert_eq!(
            h_node.heading_anchor().as_deref(),
            Some("hello-world--code")
        );
    }

    #[test]
    fn without_derived_caches_detaches_html_indexes_while_sharing_green_tree() {
        let doc = "<details>\n<summary>Info</summary>\n\nBody with [ref].\n\n</details>\n\n[ref]: https://example.com\n";
        let options = Options::extended();
        let tree = DocumentTree::from_str(doc, options);

        // Shift the link definition without touching it so `abs_link_defs`
        // must be rebuilt into a separate allocation when queried.
        let shifted_doc = format!("Lead\n\n{doc}");
        let (shifted, _) =
            tree.apply_edit(crate::TextEdit::new(0..0, 6), Arc::<str>::from(shifted_doc));
        let _ = shifted.link_defs();
        let _ = shifted.html_in_range(TextRange::new(0, 16));
        let _ = shifted.html_document();
        assert!(shifted.ctx.cross_block_index.get().is_some());
        assert!(shifted.ctx.html_doc.get().is_some());
        assert!(shifted.ctx.abs_link_defs.get().is_some());
        assert!(!Arc::ptr_eq(
            shifted.ctx.abs_link_defs.get().unwrap(),
            &shifted.ctx.link_defs
        ));

        let parked = shifted.without_derived_caches();
        assert!(Arc::ptr_eq(&shifted.root, &parked.root));
        assert!(Arc::ptr_eq(&shifted.ctx.link_defs, &parked.ctx.link_defs));
        assert!(Arc::ptr_eq(
            &shifted.ctx.footnote_defs,
            &parked.ctx.footnote_defs
        ));
        assert_eq!(shifted.ctx.defs_key, parked.ctx.defs_key);
        assert!(parked.ctx.cross_block_index.get().is_none());
        assert!(parked.ctx.html_doc.get().is_none());
        assert!(parked.ctx.abs_link_defs.get().is_none());
        assert!(
            parked
                .ctx
                .large_local_html_blocks
                .lock()
                .unwrap()
                .is_empty()
        );

        // Activating a copy from the parked snapshot and querying it must not
        // populate the parked snapshot's derived caches.
        let live = parked.without_derived_caches();
        let html = live.html_in_range(TextRange::new(0, live.doc_len()));
        assert_eq!(html.details.len(), 1);
        assert!(live.ctx.cross_block_index.get().is_some());
        assert!(parked.ctx.cross_block_index.get().is_none());
        assert!(parked.ctx.html_doc.get().is_none());
    }

    #[test]
    fn table_row_splice_tracks_bare_cr_across_interior_and_tail_edits() {
        let options = Options::extended();
        let mut text = String::from("| A | B |\n| - | - |\n");
        for i in 0..8 {
            text.push_str(&format!("| r{i} | v{i} |\n"));
        }
        let tree = DocumentTree::from_str(&text, options);
        assert_eq!(
            tree.root().child(0).unwrap().table_has_bare_cr(),
            Some(false)
        );

        // Replace the newline after row 6 (strictly inside the table) with a
        // bare `\r` so row 7's lead gap contains a bare `\r`.
        let r6_nl = text.find("| r6 | v6 |\n").unwrap() + "| r6 | v6 |".len();
        let mut with_cr = text.clone();
        with_cr.replace_range(r6_nl..r6_nl + 1, "\r");
        let (tree_cr, _) = tree.apply_edit(
            crate::TextEdit::new(r6_nl..r6_nl + 1, 1),
            Arc::<str>::from(with_cr.as_str()),
        );
        assert_eq!(
            tree_cr.root().child(0).unwrap().table_has_bare_cr(),
            Some(true)
        );

        // Edit an unrelated row (row 3) inside the same table via
        // `try_splice_table_rows` and verify bare-`\r` tracking stays true.
        let r3_pos = with_cr.find("r3").unwrap();
        let mut edited_r3 = with_cr.clone();
        edited_r3.replace_range(r3_pos..r3_pos + 2, "x3");
        let (tree_edited, _) = tree_cr.apply_edit(
            crate::TextEdit::new(r3_pos..r3_pos + 2, 2),
            Arc::<str>::from(edited_r3.as_str()),
        );
        assert_eq!(
            tree_edited.root().child(0).unwrap().table_has_bare_cr(),
            Some(true)
        );

        // Replace the bare `\r` back with `\n` and verify tracking clears.
        let mut clean = edited_r3.clone();
        clean.replace_range(r6_nl..r6_nl + 1, "\n");
        let (tree_clean, _) = tree_edited.apply_edit(
            crate::TextEdit::new(r6_nl..r6_nl + 1, 1),
            Arc::<str>::from(clean.as_str()),
        );
        assert_eq!(
            tree_clean.root().child(0).unwrap().table_has_bare_cr(),
            Some(false)
        );

        let img_tree = DocumentTree::from_str("![<b>x</b>](foo)\n", options);
        let img_inl = img_tree
            .root()
            .child(0)
            .unwrap()
            .inlines()
            .unwrap()
            .first()
            .unwrap();
        assert!(!img_inl.has_inline_html());
        assert!(img_inl.has_image_or_math());
    }

    #[test]
    fn inline_children_list_and_fallback_defs_survive_empty_edits() {
        let options = Options::extended();

        // Nested `InlineList` slice views materialize only their own children,
        // including empty leaf child lists, and support plain_text/walk.
        let src = "before *text **inner*** after";
        let tree = DocumentTree::from_str(src, options);
        let para = tree.root().child(0).unwrap();
        let inlines = para.inlines().unwrap();
        let before = inlines.get(0).unwrap();
        assert!(before.children_list().is_empty());

        let em = inlines.get(1).unwrap();
        let em_children = em.children_list();
        assert_eq!(em_children.len(), 2);
        assert_eq!(em_children.plain_text(src), "text inner");
        assert_eq!(em_children.get(0).unwrap().range().slice(src), "text ");
        assert_eq!(em_children.get(1).unwrap().range().slice(src), "**inner**");

        let walked_kinds: Vec<SyntaxKind> = tree.root().walk().map(|n| n.kind()).collect();
        assert_eq!(
            walked_kinds,
            vec![SyntaxKind::Document, SyntaxKind::Paragraph]
        );

        // Fallback reference and footnote definitions survive clearing a
        // document to empty and inserting new references.
        let base_doc = "[ref]: https://example.com\n\n[^fn]: note\n";
        let base_tree = DocumentTree::from_str(base_doc, options);
        let snippet = DocumentTree::from_str_with_defs(
            "[ref] [^fn]",
            options,
            base_tree.link_defs(),
            base_tree.footnote_defs_arc(),
        );
        let (cleared, _) = snippet.apply_edit(
            crate::TextEdit::new(0.."[ref] [^fn]".len(), 0),
            Arc::<str>::from(""),
        );
        let (restored, _) = cleared.apply_edit(
            crate::TextEdit::new(0..0, "[ref] [^fn]".len()),
            Arc::<str>::from("[ref] [^fn]"),
        );
        let restored_inlines = restored.root().child(0).unwrap().inlines().unwrap();
        assert!(matches!(
            restored_inlines.get(0).unwrap().kind(),
            InlineNodeKind::Link { destination, .. } if destination.as_ref() == "https://example.com"
        ));
        assert!(matches!(
            restored_inlines.get(2).unwrap().kind(),
            InlineNodeKind::FootnoteReference { label } if label.as_ref() == "fn"
        ));
    }

    #[test]
    fn tree_helpers_extract_text_anchors_fallback_defs_and_block_content() {
        let src = "# Formula $x^2$ &amp; `code`!\n\n> - Item with **bold** and ![alt](img.png)\n";
        let tree = DocumentTree::from_str(src, Options::extended());
        assert_eq!(tree.block_count(), 2);

        let h0 = tree.root().child(0).unwrap();
        assert_eq!(h0.plain_text().as_deref(), Some("Formula x^2 & code!"));
        assert_eq!(h0.heading_anchor().as_deref(), Some("formula-x2--code"));

        let walked: Vec<SyntaxKind> = tree.root().walk().map(|n| n.kind()).collect();
        // Document, Heading, BlockQuote, List, ListItem, Paragraph.
        assert_eq!(walked.len(), 6);

        let inlines = h0.inlines().unwrap();
        assert!(
            inlines
                .walk()
                .any(|inl| matches!(inl.kind(), InlineNodeKind::CodeSpan { .. }))
        );

        // Literal NUL bytes normalize to U+FFFD in rendered plain text while
        // preserving exact source ranges.
        let nul_src = "a\0b";
        let nul_tree = DocumentTree::from_str(nul_src, Options::commonmark());
        let nul_p = nul_tree.root().child(0).unwrap();
        assert_eq!(
            nul_p.inlines().unwrap().get(0).unwrap().range(),
            TextRange::new(0, 3)
        );
        assert_eq!(nul_p.plain_text().as_deref(), Some("a\u{FFFD}b"));

        // Decomposed Unicode combining marks are preserved in heading anchors.
        let accented = "# Cafe\u{0301}\n";
        let accented_tree = DocumentTree::from_str(accented, Options::gfm());
        assert_eq!(
            accented_tree
                .root()
                .child(0)
                .unwrap()
                .heading_anchor()
                .as_deref(),
            Some("cafe\u{0301}")
        );

        // Fallback definitions do not override local definitions and are not
        // copied into the snippet's own link_defs/footnote_defs.
        let doc = DocumentTree::from_str(
            "[ext]: https://example.com/ext\n[shared]: https://example.com/outer\n\n[^fn1]: note\n",
            Options::extended(),
        );
        let snippet = "[ext] [shared][^fn1]\n\n[shared]: https://example.com/local\n";
        let stree = DocumentTree::from_str_with_defs(
            snippet,
            Options::extended(),
            doc.link_defs(),
            doc.footnote_defs_arc(),
        );
        assert_eq!(stree.link_defs().len(), 1);
        assert!(stree.footnote_defs().is_empty());
        let mut urls = Vec::new();
        let mut footnotes = Vec::new();
        for inl in stree.root().child(0).unwrap().inlines().unwrap().walk() {
            match inl.kind() {
                InlineNodeKind::Link { destination, .. } => {
                    urls.push(destination.as_ref().to_owned());
                }
                InlineNodeKind::FootnoteReference { label } => {
                    footnotes.push(label.as_ref().to_owned());
                }
                _ => {}
            }
        }
        assert_eq!(
            urls,
            vec![
                "https://example.com/ext".to_owned(),
                "https://example.com/local".to_owned(),
            ]
        );
        assert_eq!(footnotes, vec!["fn1".to_owned()]);

        // Block detectors and content extractors (`slice_in_lines`,
        // `code_block_content`, `html_block_content`).
        assert!(crate::starts_atx_heading("## Heading"));
        assert!(crate::starts_atx_heading("   #"));
        assert!(!crate::starts_atx_heading("    # indented"));
        assert!(!crate::starts_atx_heading("#nospace"));
        assert_eq!(crate::thematic_break_marker("---"), Some('-'));
        assert_eq!(crate::thematic_break_marker("  * * *  "), Some('*'));
        assert_eq!(crate::thematic_break_marker("___"), Some('_'));
        assert_eq!(crate::thematic_break_marker("--"), None);
        assert_eq!(
            crate::setext_underline_level("==="),
            Some(crate::HeadingLevel::H1)
        );
        assert_eq!(
            crate::setext_underline_level("-"),
            Some(crate::HeadingLevel::H2)
        );
        assert_eq!(crate::setext_underline_level("- -"), None);
        assert!(crate::starts_footnote_def("[^note]: body"));
        assert!(crate::starts_footnote_def(r"[^a\]b]: body"));
        assert!(!crate::starts_footnote_def("    [^note]: indented"));
        assert!(!crate::starts_footnote_def("[^a b]: spaces"));

        let c_src = "> line one\n> `a\n> b`\n\n    indented\n\n\n<div>\r\n  hi\r\n</div>\r\n";
        let c_tree = DocumentTree::from_str(c_src, Options::extended());
        let p = c_tree.root().child(0).unwrap().child(0).unwrap();
        let code_range = p
            .inlines()
            .unwrap()
            .iter()
            .find(|i| matches!(i.kind(), InlineNodeKind::CodeSpan { .. }))
            .unwrap()
            .range();
        assert_eq!(
            crate::slice_in_lines(c_src, &p.text_lines().unwrap(), code_range),
            "`a\nb`"
        );
        let cb = c_tree.root().child(1).unwrap();
        assert_eq!(
            crate::code_block_content(
                c_src,
                &cb.code_block_kind().unwrap(),
                &cb.code_lines().unwrap()
            ),
            "indented\n"
        );
        let hb = c_tree.root().child(2).unwrap();
        assert_eq!(
            crate::html_block_content(c_src, &hb.html_lines().unwrap()),
            "<div>\n  hi\n</div>"
        );
    }
}
