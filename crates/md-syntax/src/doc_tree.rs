//! Persistent Green-Red Markdown syntax tree backed by nested `SumTree`s.
//!
//! [`DocumentTree`] stores immutable, 0-based relative-offset green nodes
//! inside persistent `Arc`-backed [`crate::sum_tree::SumTree`]s at the
//! document root and inside every nested container (`BlockQuote`, `List`,
//! `ListItem`, `FootnoteDefinition`, `Table`).
//!
//! Each [`DocumentTree`] binds its immutable [`TextSource`] snapshot and
//! document-wide reference definitions into a shared context. Queries return
//! lightweight [`SyntaxNode`] and [`InlineNode`] handles that compute absolute
//! byte offsets on demand, resolve Phase-2 inlines lazily with zero-read cache
//! hits, and expose `parent()`, `ancestors()`, `prev_sibling()`,
//! `next_sibling()`, `children_overlapping()`, `node_at_offset()`, and
//! `covering_node()` navigation.

pub(crate) mod green;
pub(crate) mod red;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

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
pub use red::TableCellView;
pub use red::TableRowInfo;

use self::green::GreenNode;
use self::green::TreeContext;
use self::green::build_document_green;
use self::green::collect_document_defs;
use self::green::fresh_defs_key;
use crate::ast::FrontmatterSpan;
use crate::ast::LinkDef;
use crate::ast::SyntaxTree;
use crate::block::parse_blocks;
use crate::options::Options;
use crate::source::TextSource;
use crate::span::TextRange;
use crate::text::LabelKey;

/// Persistent, `O(1)`-cloneable Green-Red Markdown syntax tree.
///
/// Phase-1 block parsing runs at construction; Phase-2 inline parsing runs
/// lazily per leaf block (`Paragraph`, `Heading`) or per `TableRow` when
/// [`SyntaxNode::inlines`] or [`SyntaxNode::table_cell_inlines`] is called.
#[derive(Clone)]
pub struct DocumentTree {
    root: Arc<GreenNode>,
    ctx: Arc<TreeContext>,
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
        let doc_len = source.byte_len();
        let blocks = if doc_len == 0 {
            Vec::new()
        } else {
            let slice = source.slice_range(TextRange::new(0, doc_len));
            parse_blocks(&slice, options).blocks
        };
        let root = build_document_green(blocks, doc_len);
        let (link_defs, footnote_defs) = collect_document_defs(&root);
        let ctx = Arc::new(TreeContext {
            defs_key: fresh_defs_key(),
            options,
            source,
            link_defs: Arc::new(link_defs),
            footnote_defs: Arc::new(footnote_defs),
        });
        Self { root, ctx }
    }

    /// Convenience constructor that copies a borrowed `&str` once into an
    /// `Arc<str>` snapshot and parses it into a [`DocumentTree`].
    pub fn from_str(
        source: &str,
        options: Options,
    ) -> Self {
        Self::new(Arc::<str>::from(source), options)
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
    /// absolute byte ranges in `O(1)`.
    #[inline]
    pub fn link_defs(&self) -> Arc<BTreeMap<LabelKey, LinkDef>> {
        Arc::clone(&self.ctx.link_defs)
    }

    /// Returns the document-wide normalized footnote labels in `O(1)`.
    #[inline]
    pub fn footnote_defs(&self) -> &BTreeSet<LabelKey> {
        &self.ctx.footnote_defs
    }

    /// Materializes a complete legacy [`SyntaxTree`] from this `DocumentTree`
    /// iteratively without recursion.
    pub fn to_syntax_tree(&self) -> SyntaxTree {
        let blocks = self
            .root()
            .children()
            .into_iter()
            .filter_map(|child| child.to_block())
            .collect();
        SyntaxTree {
            range: TextRange::new(0, self.doc_len()),
            blocks,
            link_defs: self.link_defs(),
            footnote_defs: Arc::clone(&self.ctx.footnote_defs),
        }
    }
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
    }

    impl CountingSource {
        fn new(text: String) -> Arc<Self> {
            Arc::new(Self {
                text,
                reads: Mutex::new(Vec::new()),
            })
        }

        fn reset_reads(&self) {
            self.reads.lock().unwrap().clear();
        }

        fn read_count(&self) -> usize {
            self.reads.lock().unwrap().len()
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
        let expected = crate::parse(doc, Options::extended());
        let actual = tree.to_syntax_tree();
        assert_eq!(actual, expected);

        let fm = tree.frontmatter().expect("frontmatter");
        assert_eq!(fm.open_fence.slice(doc), "---");
        assert_eq!(tree.block_count(), expected.blocks.len());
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

        // Iterative materialization matches full legacy parse without stack
        // overflow.
        let materialized = tree.to_syntax_tree();
        let expected = crate::parse(&deep_quotes, Options::extended());
        assert_eq!(materialized, expected);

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
}
