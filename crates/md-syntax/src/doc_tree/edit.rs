//! Persistent incremental editing (`apply_edit`) for [`DocumentTree`].
//!
//! Edits flow through a single 4-stage pipeline:
//! 1. [`locate_start_anchor`] finds the latest safe restart boundary (`O(log N
//!    + log M)`) — either a top-level clean root boundary / clean blank gap or
//!    an untouched item inside a large top-level `List`.
//! 2. [`reparse_until_resync`] runs geometric lookahead via
//!    [`parse_blocks_from_lines_with_status`] until [`find_end_anchor`] finds
//!    an untouched resynchronization boundary (inside a large `List`, at a
//!    clean-root block, inside a clean blank gap, or at EOF).
//! 3. [`splice_document`] assembles the replacement top-level slots using
//!    `SumTree::split_at` / `concat`, handling single-list edits, list splits,
//!    list merges, and top-level splices uniformly.
//! 4. [`commit_document_root`] performs the copy-on-write root splice and
//!    builds the new [`TreeContext`] while keeping inline caches hot and
//!    absolute `LinkDef` refreshes lazy on non-definition keystrokes.
//!
//! Body-row edits inside large GFM tables also have a self-contained
//! [`try_splice_table_rows`] fast path that splices only the dirty `TableRow`
//! slots in `O(log R + dirty_rows)`.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;

use super::ContentFlags;
use super::DocumentTree;
use super::EditSummary;
use super::green::ChildSlot;
use super::green::GreenKind;
use super::green::GreenNode;
use super::green::GreenTable;
use super::green::NodeId;
use super::green::SlotBoundary;
use super::green::SlotMeta;
use super::green::TopLevelListItemMeta;
use super::green::TreeContext;
use super::green::collect_document_defs;
use super::green::compute_slot_boundary;
use super::green::find_clean_root_in_gap;
use super::green::fresh_defs_key;
use super::green::gap_has_blank_line;
use super::green::has_bare_cr_in_bytes;
use super::green::rebuild_top_level_list_green;
use super::green::table_row_bare_cr_meta;
use crate::ast::LinkDef;
use crate::ast::ListKind;
use crate::block::BlockParseOutput;
use crate::block::UnclosedFrontmatter;
use crate::block::is_frontmatter_close_line;
use crate::block::parse_blocks_from_lines_with_status;
use crate::block::parse_blocks_to_slots;
use crate::source::TextSource;
use crate::span::TextEdit;
use crate::span::TextRange;
use crate::sum_tree::SumTree;
use crate::text::LabelKey;
use crate::text::LineSpan;
use crate::text::split_lines;

/// Initial lookahead window in bytes past the dirty edit end before doubling.
const INITIAL_LOOKAHEAD_BYTES: usize = 2048;
/// Minimum item/row count before using nested container splicing.
const MIN_NESTED_SPLICE_CHILDREN: usize = 4;

/// CRLF-safe dirty edit coordinates in both the old and new documents.
#[derive(Clone, Copy)]
struct DirtyRange {
    old_start: usize,
    old_end: usize,
    new_end: usize,
    delta: isize,
    new_len: usize,
}

#[derive(Clone, Copy)]
struct TopStartAnchor {
    prefix_end_idx: usize,
    prefix_end_byte: usize,
    reparse_start: usize,
    /// Clean-gap offset relative to `prefix_end_byte`, valid for bytes
    /// strictly before `reparse_start`.
    preserved_gap_clean: Option<u32>,
}

#[derive(Clone, Copy)]
enum StartAnchor {
    TopLevel(TopStartAnchor),
    /// Starts at untouched item `item_lo > 0` inside top-level `List`
    /// `list_idx`. Keeps `fallback_top` in case reparsing needs to retry from
    /// a top-level boundary.
    InsideList {
        list_idx: usize,
        list_prev_end: usize,
        list_base: usize,
        item_lo: usize,
        lo_abs_start: usize,
        reparse_start: usize,
        fallback_top: TopStartAnchor,
    },
}

impl StartAnchor {
    fn reparse_start(&self) -> usize {
        match *self {
            Self::TopLevel(t) => t.reparse_start,
            Self::InsideList { reparse_start, .. } => reparse_start,
        }
    }

    fn splice_start_idx(&self) -> usize {
        match *self {
            Self::TopLevel(t) => t.prefix_end_idx,
            Self::InsideList { list_idx, .. } => list_idx,
        }
    }

    fn reused_prefix_blocks(&self) -> usize {
        match *self {
            Self::TopLevel(t) => t.prefix_end_idx,
            // Count the preserved prefix segment of `list_idx` alongside all
            // untouched blocks before it.
            Self::InsideList { list_idx, .. } => list_idx + 1,
        }
    }
}

#[derive(Clone, Copy)]
enum EndAnchor {
    /// Resynchronized at top-level block `suffix_start_idx` (or `total_blocks`
    /// when parsed through EOF).
    TopLevel {
        suffix_start_idx: usize,
        replaced_end: usize,
    },
    /// Resynchronized at untouched item `item_hi` inside top-level `List`
    /// `list_idx`.
    InsideList {
        list_idx: usize,
        item_hi: usize,
        new_hi_abs_start: usize,
        replaced_end: usize,
    },
}

impl EndAnchor {
    fn replaced_end(&self) -> usize {
        match *self {
            Self::TopLevel { replaced_end, .. } | Self::InsideList { replaced_end, .. } => {
                replaced_end
            }
        }
    }

    fn reused_suffix_blocks(
        &self,
        total_blocks: usize,
    ) -> usize {
        match *self {
            Self::TopLevel {
                suffix_start_idx, ..
            } => total_blocks - suffix_start_idx,
            // Count the preserved suffix segment of `list_idx` alongside all
            // untouched blocks after it.
            Self::InsideList { list_idx, .. } => total_blocks - list_idx,
        }
    }
}

struct ReparseResult {
    end_anchor: EndAnchor,
    window_end: usize,
    lines: Vec<LineSpan>,
    root_clean_offsets: Vec<usize>,
    parsed_slots: Vec<ChildSlot>,
    unclosed_frontmatter: Option<UnclosedFrontmatter>,
}

struct CommitPlan {
    new_root_children: SumTree<ChildSlot>,
    old_replaced_flags: ContentFlags,
    new_replaced_flags: ContentFlags,
    suffix_has_link_defs: bool,
    unclosed_frontmatter: Option<UnclosedFrontmatter>,
    trailing_clean_root_offset: Option<usize>,
    replaced_range: TextRange,
    reparsed_range: TextRange,
    reused_prefix_blocks: usize,
    reused_suffix_blocks: usize,
}

/// Applies `edit` to `old_tree` backed by `new_source`, returning a new
/// persistent [`DocumentTree`] and its [`EditSummary`].
pub(crate) fn apply_edit_arc(
    old_tree: &DocumentTree,
    edit: TextEdit,
    new_source: Arc<dyn TextSource + Send + Sync>,
) -> (DocumentTree, EditSummary) {
    let old_len = old_tree.doc_len();
    assert!(
        edit.old_range.end() <= old_len,
        "edit old_range end ({}) exceeds document length ({old_len})",
        edit.old_range.end()
    );
    let delta = edit.delta();
    let expected_new_len = usize::try_from(old_len as isize + delta)
        .expect("edited document length underflowed usize");
    let new_len = new_source.byte_len();
    assert_eq!(
        new_len, expected_new_len,
        "new_source byte_len ({new_len}) does not match old_len ({old_len}) + delta ({delta})"
    );

    let options = old_tree.options();
    if new_len == 0 {
        let empty = DocumentTree::from_arc_inner(
            new_source,
            options,
            old_tree.ctx.extra_link_defs.clone(),
            old_tree.ctx.extra_footnote_defs.clone(),
        );
        let def_flags = ContentFlags::LINK_DEF.union(ContentFlags::FOOTNOTE_DEF);
        let defs_changed = old_tree.root.flags.intersects(def_flags);
        return (
            empty,
            EditSummary {
                replaced_range: TextRange::empty(0),
                reparsed_range: TextRange::empty(0),
                reused_prefix_blocks: 0,
                reused_suffix_blocks: 0,
                defs_changed,
            },
        );
    }

    if edit.old_range.is_empty() && edit.new_len == 0 {
        let abs_link_defs = OnceLock::new();
        if let Some(existing) = old_tree.ctx.abs_link_defs.get() {
            let _ = abs_link_defs.set(Arc::clone(existing));
        }
        let ctx = Arc::new(TreeContext {
            defs_key: old_tree.ctx.defs_key,
            options,
            source: new_source,
            link_defs: Arc::clone(&old_tree.ctx.link_defs),
            abs_link_defs,
            footnote_defs: Arc::clone(&old_tree.ctx.footnote_defs),
            extra_link_defs: old_tree.ctx.extra_link_defs.clone(),
            extra_footnote_defs: old_tree.ctx.extra_footnote_defs.clone(),
            html_doc: OnceLock::new(),
            cross_block_index: OnceLock::new(),
            large_local_html_blocks: Mutex::new(HashMap::new()),
        });
        let block_count = old_tree.block_count();
        return (
            DocumentTree {
                root: Arc::clone(&old_tree.root),
                ctx,
                unclosed_frontmatter: old_tree.unclosed_frontmatter,
                trailing_clean_root_offset: old_tree.trailing_clean_root_offset,
            },
            EditSummary {
                replaced_range: TextRange::empty(edit.old_range.start()),
                reparsed_range: TextRange::empty(edit.old_range.start()),
                reused_prefix_blocks: block_count,
                reused_suffix_blocks: 0,
                defs_changed: false,
            },
        );
    }

    let old_source = old_tree.ctx.source.as_ref();
    let dirty = expand_crlf_dirty_range(old_source, new_source.as_ref(), edit, old_len, new_len);
    let force_from_zero = needs_frontmatter_reparse_from_zero(old_tree, new_source.as_ref(), dirty);

    if !force_from_zero && let Some(res) = try_splice_table_rows(old_tree, &new_source, dirty) {
        return res;
    }

    let mut start_anchor = locate_start_anchor(old_tree, dirty, force_from_zero);
    let reparsed = match reparse_until_resync(old_tree, new_source.as_ref(), dirty, start_anchor) {
        Some(res) => res,
        None => {
            // `InsideList` start did not yield a compatible leading list; retry
            // from its fallback top-level anchor.
            let StartAnchor::InsideList { fallback_top, .. } = start_anchor else {
                unreachable!("TopLevel reparse always produces a result");
            };
            start_anchor = StartAnchor::TopLevel(fallback_top);
            reparse_until_resync(old_tree, new_source.as_ref(), dirty, start_anchor)
                .expect("TopLevel reparse always produces a result")
        }
    };
    let plan = splice_document(old_tree, dirty, start_anchor, reparsed);
    commit_document_root(old_tree, new_source, dirty, plan)
}

/// Expands an edit range by at most 1 byte on either side so a `\r\n` pair is
/// never split or merged across a resynchronization boundary.
fn expand_crlf_dirty_range(
    old_source: &dyn TextSource,
    new_source: &dyn TextSource,
    edit: TextEdit,
    old_len: usize,
    new_len: usize,
) -> DirtyRange {
    let mut old_start = edit.old_range.start();
    let mut old_end = edit.old_range.end();
    let mut new_end = edit.new_range().end();

    if old_start > 0
        && (old_source.byte_at(old_start - 1) == Some(b'\r')
            || new_source.byte_at(old_start - 1) == Some(b'\r'))
    {
        old_start -= 1;
    }

    if old_end < old_len && new_end < new_len && old_source.byte_at(old_end) == Some(b'\n') {
        let old_prev_cr = old_end > 0 && old_source.byte_at(old_end - 1) == Some(b'\r');
        let new_prev_cr = new_end > 0 && new_source.byte_at(new_end - 1) == Some(b'\r');
        if old_prev_cr || new_prev_cr {
            old_end += 1;
            new_end += 1;
        }
    }

    DirtyRange {
        old_start,
        old_end,
        new_end,
        delta: edit.delta(),
        new_len,
    }
}

fn needs_frontmatter_reparse_from_zero(
    old_tree: &DocumentTree,
    new_source: &dyn TextSource,
    dirty: DirtyRange,
) -> bool {
    let options = old_tree.options();
    if !options.yaml_frontmatter && !options.toml_frontmatter {
        return false;
    }
    if dirty.old_start == 0 {
        return true;
    }
    if let Some(fm) = old_tree.frontmatter()
        && dirty.old_start <= fm.full_range.end()
    {
        return true;
    }
    if let Some(uf) = old_tree.unclosed_frontmatter {
        if dirty.old_start <= uf.watch_end {
            return true;
        }
        let line_s = physical_line_start(new_source, dirty.old_start);
        let line_e = physical_line_end(new_source, dirty.new_end, dirty.new_len);
        let touched = new_source.slice_range(TextRange::new(line_s, line_e));
        for line in split_lines(&touched) {
            if is_frontmatter_close_line(line.content.slice(&touched), uf.kind) {
                return true;
            }
        }
    }
    false
}

/// Fast path for edits strictly inside the body rows of a large top-level GFM
/// `Table`. Splices only the modified `TableRow` slots into `Table.rows` in
/// `O(log R + dirty_rows)`, preserving all untouched rows and their inline
/// caches.
fn try_splice_table_rows(
    old_tree: &DocumentTree,
    new_source: &Arc<dyn TextSource + Send + Sync>,
    dirty: DirtyRange,
) -> Option<(DocumentTree, EditSummary)> {
    let root_children = old_tree.root.child_tree()?;
    let (table_idx, prefix) = root_children.partition_point(|s| s.byte_len < dirty.old_start);
    let table_slot = root_children.get(table_idx)?;
    let table_base = prefix.byte_len + table_slot.lead_gap;
    let table_end = table_base + table_slot.node.byte_len;
    if dirty.old_start < table_base || dirty.old_end > table_end {
        return None;
    }
    let GreenKind::Table(table) = &table_slot.node.kind else {
        return None;
    };
    if table.rows.len() < MIN_NESTED_SPLICE_CHILDREN {
        return None;
    }
    let delim_abs_end = table_base + table.delimiter_range.end();
    if dirty.old_start <= delim_abs_end {
        return None;
    }

    let rel_dirty_start = dirty.old_start - table_base;
    let rel_dirty_end = dirty.old_end - table_base;
    let (row_lo, row_lo_prefix) = table.rows.partition_point(|s| s.byte_len < rel_dirty_start);
    if row_lo == 0 || row_lo >= table.rows.len() {
        return None;
    }
    let lo_slot = table.rows.get(row_lo)?;
    let row_lo_start = table_base + row_lo_prefix.byte_len + lo_slot.lead_gap;
    if dirty.old_start < row_lo_start {
        return None;
    }

    let row_hi = (table.rows.partition_point(|s| s.byte_len < rel_dirty_end).0 + 1)
        .max(row_lo + 1)
        .min(table.rows.len());

    let old_source = old_tree.ctx.source.as_ref();
    let dirty_line_start = physical_line_start(old_source, row_lo_start);
    let prev_row_end = table_base + row_lo_prefix.byte_len;
    if dirty_line_start <= delim_abs_end || dirty_line_start < prev_row_end {
        return None;
    }
    let (last_prefix, last_slot) = table.rows.get_with_prefix(row_hi - 1)?;
    let dirty_old_end =
        table_base + last_prefix.byte_len + last_slot.lead_gap + last_slot.node.byte_len;
    let dirty_new_end = usize::try_from(dirty_old_end as isize + dirty.delta).ok()?;
    if dirty_new_end <= dirty_line_start || dirty_new_end > dirty.new_len {
        return None;
    }

    let header_slot = table.rows.get(0)?;
    let header_start = table_base + header_slot.lead_gap;
    let header_end = header_start + header_slot.node.byte_len;
    let header_line_start = physical_line_start(old_source, header_start);
    let delim_line_start =
        physical_line_start(old_source, table_base + table.delimiter_range.start());
    let header_str = old_source.slice_range(TextRange::new(header_line_start, header_end));
    let delim_str = old_source.slice_range(TextRange::new(delim_line_start, delim_abs_end));
    let dirty_slice = new_source.slice_range(TextRange::new(dirty_line_start, dirty_new_end));
    if dirty_slice.ends_with(['\n', '\r']) {
        return None;
    }

    let mut synthetic =
        String::with_capacity(header_str.len() + delim_str.len() + dirty_slice.len() + 2);
    synthetic.push_str(&header_str);
    synthetic.push('\n');
    synthetic.push_str(&delim_str);
    synthetic.push('\n');
    let prefix_len = synthetic.len();
    synthetic.push_str(&dirty_slice);

    let syn_lines = split_lines(&synthetic);
    let parsed_slots = parse_blocks_to_slots(&synthetic, &syn_lines, old_tree.options());
    if parsed_slots.len() != 1 {
        return None;
    }
    let parsed_table_slot = &parsed_slots[0];
    let GreenKind::Table(parsed_table) = &parsed_table_slot.node.kind else {
        return None;
    };
    if parsed_table.alignments.as_ref() != table.alignments.as_ref() || parsed_table.rows.len() <= 1
    {
        return None;
    }
    let syn_table_base = parsed_table_slot.lead_gap;
    let body_count = parsed_table.rows.len() - 1;
    let (first_body_prefix, first_body_slot) = parsed_table.rows.get_with_prefix(1)?;
    let first_body_start = syn_table_base + first_body_prefix.byte_len + first_body_slot.lead_gap;
    let first_row_rel = first_body_start.checked_sub(prefix_len)?;
    if dirty_slice[..first_row_rel].contains(['\n', '\r']) {
        return None;
    }
    let (last_body_prefix, last_body_slot) = parsed_table.rows.get_with_prefix(body_count)?;
    let last_body_end = syn_table_base
        + last_body_prefix.byte_len
        + last_body_slot.lead_gap
        + last_body_slot.node.byte_len;
    if last_body_end != synthetic.len() {
        return None;
    }

    let mut new_row_slots = Vec::with_capacity(body_count + 1);
    let mut cursor = prev_row_end;
    for (_, prefix, row_slot) in parsed_table.rows.iter_range(1..parsed_table.rows.len()) {
        let syn_start = syn_table_base + prefix.byte_len + row_slot.lead_gap;
        let syn_end = syn_start + row_slot.node.byte_len;
        let abs_start = dirty_line_start + (syn_start - prefix_len);
        let abs_end = dirty_line_start + (syn_end - prefix_len);
        let lead_gap = abs_start.checked_sub(cursor)?;
        let gap_slice = new_source.slice_range(TextRange::new(cursor, abs_start));
        let body_slice = new_source.slice_range(TextRange::new(abs_start, abs_end));
        let meta = table_row_bare_cr_meta(gap_slice.as_bytes(), body_slice.as_bytes());
        cursor = abs_end;
        new_row_slots.push(ChildSlot::with_meta(
            lead_gap,
            Arc::clone(&row_slot.node),
            SlotBoundary::default(),
            meta,
        ));
    }

    let new_table_byte_len =
        usize::try_from(table_slot.node.byte_len as isize + dirty.delta).ok()?;
    let mut new_rows = table.rows.clone();
    let (splice_end, tail_has_bare_cr) = if row_hi < table.rows.len() {
        let (hi_prefix, hi_slot) = table.rows.get_with_prefix(row_hi)?;
        let old_hi_start = table_base + hi_prefix.byte_len + hi_slot.lead_gap;
        let new_hi_start = usize::try_from(old_hi_start as isize + dirty.delta).ok()?;
        let new_hi_gap = new_hi_start.checked_sub(cursor)?;
        let mut adjusted = hi_slot.clone();
        adjusted.lead_gap = new_hi_gap;
        let gap_slice = new_source.slice_range(TextRange::new(cursor, new_hi_start));
        if has_bare_cr_in_bytes(gap_slice.as_bytes()) {
            adjusted.meta = adjusted.meta.union(SlotMeta::TABLE_ROW_GAP_HAS_BARE_CR);
        } else {
            adjusted.meta = adjusted.meta.without(SlotMeta::TABLE_ROW_GAP_HAS_BARE_CR);
        }
        new_row_slots.push(adjusted);
        (row_hi + 1, table.tail_has_bare_cr)
    } else {
        let tail_slice =
            new_source.slice_range(TextRange::new(cursor, table_base + new_table_byte_len));
        (row_hi, has_bare_cr_in_bytes(tail_slice.as_bytes()))
    };
    new_rows.splice_discard(row_lo..splice_end, new_row_slots);

    let new_table_node = Arc::new(GreenNode {
        id: NodeId::fresh(),
        byte_len: new_table_byte_len,
        flags: ContentFlags::TABLE.union(new_rows.summary().flags),
        kind: GreenKind::Table(Box::new(GreenTable {
            alignments: Arc::clone(&table.alignments),
            delimiter_range: table.delimiter_range,
            tail_has_bare_cr,
            rows: new_rows,
        })),
    });

    let mut new_root_children = root_children.clone();
    let mut updated_table_slot = table_slot.clone();
    updated_table_slot.node = new_table_node;
    new_root_children.splice_discard(table_idx..table_idx + 1, vec![updated_table_slot]);

    let total_blocks = root_children.len();
    let suffix_has_link_defs = table_idx + 1 < total_blocks
        && root_children
            .summary_of_range(table_idx + 1..total_blocks)
            .flags
            .contains(ContentFlags::LINK_DEF);
    let replaced_range = TextRange::new(dirty_line_start, dirty_new_end);
    Some(commit_document_root(
        old_tree,
        Arc::clone(new_source),
        dirty,
        CommitPlan {
            new_root_children,
            old_replaced_flags: ContentFlags::EMPTY,
            new_replaced_flags: ContentFlags::EMPTY,
            suffix_has_link_defs,
            unclosed_frontmatter: old_tree.unclosed_frontmatter,
            trailing_clean_root_offset: shift_opt_offset(
                old_tree.trailing_clean_root_offset,
                dirty.delta,
            ),
            replaced_range,
            reparsed_range: replaced_range,
            reused_prefix_blocks: table_idx,
            reused_suffix_blocks: total_blocks - table_idx - 1,
        },
    ))
}

/// Stage 1: Locates the latest safe restart boundary at or before
/// `dirty.old_start` in `O(log N + log M)`.
fn locate_start_anchor(
    old_tree: &DocumentTree,
    dirty: DirtyRange,
    force_from_zero: bool,
) -> StartAnchor {
    let root_children = old_tree
        .root
        .child_tree()
        .expect("Document root always has a child tree");
    if force_from_zero {
        return StartAnchor::TopLevel(TopStartAnchor {
            prefix_end_idx: 0,
            prefix_end_byte: 0,
            reparse_start: 0,
            preserved_gap_clean: None,
        });
    }

    let top = locate_top_start_anchor(old_tree, root_children, dirty.old_start);

    // Check whether a large top-level List at or after `top.prefix_end_idx`
    // offers a strictly later untouched list-item start boundary (handling
    // inside-list edits, list-tail edits, and non-clean post-list edits in one
    // O(log N + log M) lookup).
    let (cand_idx, _) = root_children.partition_point(|s| s.byte_len <= dirty.old_start);
    let search_end = (cand_idx + 1).min(root_children.len());
    if let Some((list_idx, list_prefix, list_slot)) = root_children.find_last_before(
        search_end,
        |s| s.meta.contains(SlotMeta::IS_TOP_LEVEL_LIST),
        |slot| slot.meta.contains(SlotMeta::IS_TOP_LEVEL_LIST),
    ) && list_idx >= top.prefix_end_idx
        && let GreenKind::List { items, .. } = &list_slot.node.kind
        && items.len() >= MIN_NESTED_SPLICE_CHILDREN
    {
        let list_base = list_prefix.byte_len + list_slot.lead_gap;
        if dirty.old_start >= list_base
            && let Some(anchor) = find_list_start_anchor(
                list_idx,
                list_prefix.byte_len,
                list_base,
                items,
                dirty.old_start,
                top,
            )
        {
            return anchor;
        }
    }

    StartAnchor::TopLevel(top)
}

fn locate_top_start_anchor(
    old_tree: &DocumentTree,
    root_children: &SumTree<ChildSlot>,
    old_dirty_start: usize,
) -> TopStartAnchor {
    let total = root_children.len();
    let old_source = old_tree.ctx.source.as_ref();
    let (cand_idx, cand_prefix) = root_children.partition_point(|s| s.byte_len <= old_dirty_start);

    // Case 1: Edit starts inside the trailing blank tail (including blank-only
    // documents with `total == 0`).
    if cand_idx == total {
        if let Some(clean_tail) = old_tree.trailing_clean_root_offset
            && old_dirty_start >= clean_tail
        {
            let line_start = physical_line_start(old_source, old_dirty_start).max(clean_tail);
            let prev_end = root_children.summary().byte_len;
            let preserved = u32::try_from(clean_tail.saturating_sub(prev_end)).ok();
            return TopStartAnchor {
                prefix_end_idx: total,
                prefix_end_byte: prev_end,
                reparse_start: line_start,
                preserved_gap_clean: preserved,
            };
        }
    } else if let Some(slot) = root_children.get(cand_idx) {
        let prev_end = cand_prefix.byte_len;
        let block_start = prev_end + slot.lead_gap;

        // Case 2: Edit starts strictly inside a clean-root blank gap before
        // `cand_idx`.
        if old_dirty_start < block_start && slot.clean_root_gap_offset != u32::MAX {
            let gap_clean = prev_end + slot.clean_root_gap_offset as usize;
            if old_dirty_start >= gap_clean {
                let line_start = physical_line_start(old_source, old_dirty_start).max(gap_clean);
                return TopStartAnchor {
                    prefix_end_idx: cand_idx,
                    prefix_end_byte: prev_end,
                    reparse_start: line_start,
                    preserved_gap_clean: Some(slot.clean_root_gap_offset),
                };
            }
        }

        // Case 3: `cand_idx` itself starts at a clean root boundary at or
        // before `old_dirty_start`.
        if slot.boundary().has_clean_root_start() {
            let line_start = block_start - slot.clean_root_indent as usize;
            if line_start <= old_dirty_start {
                let preserved =
                    (slot.clean_root_gap_offset != u32::MAX).then_some(slot.clean_root_gap_offset);
                return TopStartAnchor {
                    prefix_end_idx: cand_idx,
                    prefix_end_byte: prev_end,
                    reparse_start: line_start,
                    preserved_gap_clean: preserved,
                };
            }
        }
    }

    // Case 4: Walk backward in O(log N) for the latest preceding slot with a
    // clean root start.
    let search_end = cand_idx.min(total);
    if let Some((idx, prefix, slot)) = root_children.find_last_before(
        search_end,
        |s| s.meta.contains(SlotMeta::HAS_CLEAN_ROOT_START),
        |slot| slot.boundary().has_clean_root_start(),
    ) {
        let block_start = prefix.byte_len + slot.lead_gap;
        let line_start = block_start - slot.clean_root_indent as usize;
        if line_start <= old_dirty_start {
            let preserved =
                (slot.clean_root_gap_offset != u32::MAX).then_some(slot.clean_root_gap_offset);
            return TopStartAnchor {
                prefix_end_idx: idx,
                prefix_end_byte: prefix.byte_len,
                reparse_start: line_start,
                preserved_gap_clean: preserved,
            };
        }
    }

    TopStartAnchor {
        prefix_end_idx: 0,
        prefix_end_byte: 0,
        reparse_start: 0,
        preserved_gap_clean: None,
    }
}

fn find_list_start_anchor(
    list_idx: usize,
    list_prev_end: usize,
    list_base: usize,
    items: &SumTree<ChildSlot>,
    old_dirty_start: usize,
    fallback_top: TopStartAnchor,
) -> Option<StartAnchor> {
    let rel_start = old_dirty_start.saturating_sub(list_base);
    let mut item_lo = items
        .partition_point(|s| s.byte_len <= rel_start)
        .0
        .min(items.len() - 1);

    // Step back at most 1-2 items until `item_lo`'s opening line is completely
    // untouched before `old_dirty_start`, ensuring it cannot lazily continue
    // `item_{item_lo - 1}`.
    while item_lo > 0 {
        let (p, slot) = items.get_with_prefix(item_lo)?;
        let meta = item_top_meta(slot)?;
        let item_start = list_base + p.byte_len + slot.lead_gap;
        if old_dirty_start >= item_start + meta.first_line_len as usize {
            break;
        }
        item_lo -= 1;
    }
    if item_lo == 0 {
        return None;
    }

    let (lo_prefix, lo_slot) = items.get_with_prefix(item_lo)?;
    let lo_meta = item_top_meta(lo_slot)?;
    let lo_abs_start = list_base + lo_prefix.byte_len + lo_slot.lead_gap;
    let reparse_start = lo_abs_start.checked_sub(lo_meta.line_lead_bytes as usize)?;
    if reparse_start == 0 || reparse_start <= fallback_top.reparse_start {
        return None;
    }

    Some(StartAnchor::InsideList {
        list_idx,
        list_prev_end,
        list_base,
        item_lo,
        lo_abs_start,
        reparse_start,
        fallback_top,
    })
}

/// Stage 2: Runs geometric lookahead from `start_anchor` until
/// [`find_end_anchor`] finds a provably sound resynchronization boundary.
///
/// Returns `None` only when `start_anchor` is `InsideList` and the reparsed
/// blocks did not begin with a compatible list at `lo_abs_start`, signaling
/// the caller to retry from `fallback_top`.
fn reparse_until_resync(
    old_tree: &DocumentTree,
    new_source: &dyn TextSource,
    dirty: DirtyRange,
    start_anchor: StartAnchor,
) -> Option<ReparseResult> {
    let root_children = old_tree
        .root
        .child_tree()
        .expect("Document root always has a child tree");
    let total_blocks = root_children.len();
    let reparse_start = start_anchor.reparse_start();
    let allow_frontmatter = reparse_start == 0;
    let options = old_tree.options();

    let min_suffix_idx = find_min_suffix_idx(root_children, start_anchor, dirty.old_end);
    let first_window_hint = compute_first_window_hint(
        root_children,
        new_source,
        start_anchor,
        min_suffix_idx,
        dirty,
    );

    let mut budget = INITIAL_LOOKAHEAD_BYTES;
    let mut first_attempt = true;

    loop {
        let window_end = if first_attempt
            && let Some(hint) = first_window_hint
            && hint.saturating_sub(dirty.new_end) <= INITIAL_LOOKAHEAD_BYTES
        {
            hint
        } else {
            let raw_end = dirty.new_end.saturating_add(budget).min(dirty.new_len);
            snap_window_to_line_end(new_source, raw_end, dirty.new_len)
        };
        first_attempt = false;

        let slice = new_source.slice_range(TextRange::new(reparse_start, window_end));
        let lines = split_lines(&slice);
        let output =
            parse_blocks_from_lines_with_status(&slice, &lines, options, allow_frontmatter);

        let end_anchor = find_end_anchor(
            old_tree,
            root_children,
            new_source,
            start_anchor,
            min_suffix_idx,
            dirty,
            window_end,
            &output,
        );

        if let Some(end_anchor) = end_anchor {
            let rel_sync = end_anchor.replaced_end() - reparse_start;
            let parsed_slots = match truncate_slots_at(output.slots, rel_sync) {
                Some(slots) => slots,
                None => {
                    if window_end >= dirty.new_len {
                        return None;
                    }
                    budget = budget.saturating_mul(2);
                    continue;
                }
            };

            if let StartAnchor::InsideList {
                list_idx,
                lo_abs_start,
                ..
            } = start_anchor
            {
                let old_list_kind = match &root_children.get(list_idx)?.node.kind {
                    GreenKind::List { kind, .. } => *kind,
                    _ => return None,
                };
                let first_slot = parsed_slots.first()?;
                let GreenKind::List { kind, .. } = first_slot.node.kind else {
                    return None;
                };
                if !list_kinds_compatible(old_list_kind, kind)
                    || reparse_start + first_slot.lead_gap != lo_abs_start
                {
                    return None;
                }
            }

            let unclosed_frontmatter = if allow_frontmatter {
                if matches!(
                    end_anchor,
                    EndAnchor::TopLevel {
                        suffix_start_idx, ..
                    } if suffix_start_idx == total_blocks
                ) {
                    output.unclosed_frontmatter
                } else {
                    None
                }
            } else {
                old_tree.unclosed_frontmatter
            };

            return Some(ReparseResult {
                end_anchor,
                window_end,
                lines,
                root_clean_offsets: output.root_clean_offsets,
                parsed_slots,
                unclosed_frontmatter,
            });
        }

        if window_end >= dirty.new_len {
            return None;
        }
        budget = budget.saturating_mul(2);
    }
}

fn find_min_suffix_idx(
    root_children: &SumTree<ChildSlot>,
    start_anchor: StartAnchor,
    old_dirty_end: usize,
) -> usize {
    let total = root_children.len();
    let lower = match start_anchor {
        StartAnchor::TopLevel(t) => t.prefix_end_idx,
        StartAnchor::InsideList { list_idx, .. } => list_idx + 1,
    };
    let mut idx = root_children
        .partition_point(|s| s.byte_len <= old_dirty_end)
        .0
        .max(lower);
    while idx < total {
        let (p, slot) = root_children.get_with_prefix(idx).expect("in bounds");
        if p.byte_len + slot.lead_gap >= old_dirty_end {
            break;
        }
        idx += 1;
    }
    idx
}

/// Computes an optional tight initial window end (for example the next
/// untouched item of an edited list) so small edits read only the immediate
/// dirty neighborhood on the first attempt.
fn compute_first_window_hint(
    root_children: &SumTree<ChildSlot>,
    new_source: &dyn TextSource,
    start_anchor: StartAnchor,
    min_suffix_idx: usize,
    dirty: DirtyRange,
) -> Option<usize> {
    if let Some((list_idx, list_base, items, min_item_hi)) =
        find_overlapping_list_for_end(root_children, start_anchor, dirty.old_end)
        && let Some((p, slot)) = items.get_with_prefix(min_item_hi)
        && let Some(meta) = item_top_meta(slot)
    {
        let _ = list_idx;
        let old_line_start =
            (list_base + p.byte_len + slot.lead_gap).checked_sub(meta.line_lead_bytes as usize)?;
        let new_line_start = usize::try_from(old_line_start as isize + dirty.delta).ok()?;
        if new_line_start >= dirty.new_end
            && new_line_start <= dirty.new_len
            && new_line_start > 0
            && is_physical_line_start(new_source, new_line_start)
        {
            return Some(new_line_start);
        }
    }
    if min_suffix_idx < root_children.len() {
        let (p, slot) = root_children.get_with_prefix(min_suffix_idx)?;
        if slot.boundary().has_clean_root_start() {
            let old_line_start = (p.byte_len + slot.lead_gap) - slot.clean_root_indent as usize;
            if old_line_start >= dirty.old_end {
                let new_line_start = usize::try_from(old_line_start as isize + dirty.delta).ok()?;
                if new_line_start >= dirty.new_end
                    && new_line_start <= dirty.new_len
                    && new_line_start > 0
                    && is_physical_line_start(new_source, new_line_start)
                {
                    return Some(new_line_start);
                }
            }
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn find_end_anchor(
    old_tree: &DocumentTree,
    root_children: &SumTree<ChildSlot>,
    new_source: &dyn TextSource,
    start_anchor: StartAnchor,
    min_suffix_idx: usize,
    dirty: DirtyRange,
    window_end: usize,
    output: &BlockParseOutput,
) -> Option<EndAnchor> {
    let total_blocks = root_children.len();
    let reparse_start = start_anchor.reparse_start();

    if output.unclosed_frontmatter.is_none() {
        // 1. Resync at an untouched item inside a large List overlapping
        //    `dirty.old_end`.
        if let Some((list_idx, list_base, items, min_item_hi)) =
            find_overlapping_list_for_end(root_children, start_anchor, dirty.old_end)
            && let Some(anchor) = scan_list_items_for_resync(
                list_idx,
                list_base,
                items,
                min_item_hi,
                new_source,
                dirty,
                reparse_start,
                window_end,
                output,
            )
        {
            return Some(anchor);
        }

        // 2. Resync at an untouched clean-root top-level block.
        if let Some((suffix_start_idx, replaced_end)) = find_block_resync(
            root_children,
            new_source,
            min_suffix_idx,
            dirty,
            reparse_start,
            window_end,
            &output.root_clean_offsets,
        ) {
            return Some(EndAnchor::TopLevel {
                suffix_start_idx,
                replaced_end,
            });
        }

        // 3. If `min_suffix_idx` is a large top-level List that did not match a
        //    clean root boundary (for example an open paragraph running into
        //    the list), check its items starting at 0 via
        //    `allows_list_item_at`.
        if min_suffix_idx < total_blocks
            && let Some((p, slot)) = root_children.get_with_prefix(min_suffix_idx)
            && slot.meta.contains(SlotMeta::IS_TOP_LEVEL_LIST)
            && let GreenKind::List { items, .. } = &slot.node.kind
            && items.len() >= MIN_NESTED_SPLICE_CHILDREN
        {
            let list_base = p.byte_len + slot.lead_gap;
            if let Some(anchor) = scan_list_items_for_resync(
                min_suffix_idx,
                list_base,
                items,
                0,
                new_source,
                dirty,
                reparse_start,
                window_end,
                output,
            ) {
                return Some(anchor);
            }
        }

        // 4. Resync inside an untouched clean-root blank gap (or trailing blank
        //    tail).
        if let Some((suffix_start_idx, replaced_end)) = find_blank_gap_resync(
            old_tree,
            root_children,
            new_source,
            min_suffix_idx,
            dirty,
            reparse_start,
            window_end,
            &output.root_clean_offsets,
        ) {
            return Some(EndAnchor::TopLevel {
                suffix_start_idx,
                replaced_end,
            });
        }
    }

    // 5. Fallback when the lookahead window reached EOF.
    (window_end == dirty.new_len).then_some(EndAnchor::TopLevel {
        suffix_start_idx: total_blocks,
        replaced_end: dirty.new_len,
    })
}

/// If `old_dirty_end` lies within a large top-level `List`, returns
/// `(list_idx, list_base, items, min_item_hi)` for candidate suffix items.
fn find_overlapping_list_for_end(
    root_children: &SumTree<ChildSlot>,
    start_anchor: StartAnchor,
    old_dirty_end: usize,
) -> Option<(usize, usize, &SumTree<ChildSlot>, usize)> {
    let (idx, prefix) = root_children.partition_point(|s| s.byte_len <= old_dirty_end);
    if idx >= root_children.len() || idx < start_anchor.splice_start_idx() {
        return None;
    }
    let slot = root_children.get(idx)?;
    if !slot.meta.contains(SlotMeta::IS_TOP_LEVEL_LIST) {
        return None;
    }
    let list_base = prefix.byte_len + slot.lead_gap;
    let list_end = list_base + slot.node.byte_len;
    let GreenKind::List { items, .. } = &slot.node.kind else {
        return None;
    };
    if items.len() < MIN_NESTED_SPLICE_CHILDREN || old_dirty_end > list_end {
        return None;
    }

    let first_meta = item_top_meta(items.get(0)?)?;
    let list_line_start = list_base.checked_sub(first_meta.line_lead_bytes as usize)?;
    if old_dirty_end < list_line_start {
        return None;
    }

    let rel_end = old_dirty_end.saturating_sub(list_base);
    let min_allowed = match start_anchor {
        StartAnchor::InsideList {
            list_idx, item_lo, ..
        } if list_idx == idx => item_lo + 1,
        _ => 0,
    };
    let mut min_item_hi = items
        .partition_point(|s| s.byte_len <= rel_end)
        .0
        .max(min_allowed);
    while min_item_hi < items.len() {
        let (p, item_slot) = items.get_with_prefix(min_item_hi)?;
        let meta = item_top_meta(item_slot)?;
        let item_line_start = (list_base + p.byte_len + item_slot.lead_gap)
            .checked_sub(meta.line_lead_bytes as usize)?;
        if item_line_start >= old_dirty_end {
            break;
        }
        min_item_hi += 1;
    }
    (min_item_hi < items.len()).then_some((idx, list_base, items, min_item_hi))
}

#[allow(clippy::too_many_arguments)]
fn scan_list_items_for_resync(
    list_idx: usize,
    list_base: usize,
    items: &SumTree<ChildSlot>,
    start_item: usize,
    new_source: &dyn TextSource,
    dirty: DirtyRange,
    reparse_start: usize,
    window_end: usize,
    output: &BlockParseOutput,
) -> Option<EndAnchor> {
    let mut candidate = start_item;
    while candidate < items.len() {
        let (p, slot) = items.get_with_prefix(candidate)?;
        let meta = item_top_meta(slot)?;
        let old_item_start = list_base + p.byte_len + slot.lead_gap;
        let old_line_start = old_item_start.checked_sub(meta.line_lead_bytes as usize)?;
        if old_line_start < dirty.old_end {
            candidate += 1;
            continue;
        }
        let new_line_start = usize::try_from(old_line_start as isize + dirty.delta).ok()?;
        if new_line_start > window_end {
            return None;
        }
        if new_line_start == 0 || !is_physical_line_start(new_source, new_line_start) {
            candidate += 1;
            continue;
        }
        let rel_sync = new_line_start.checked_sub(reparse_start)?;
        if output.allows_list_item_at(rel_sync, meta.leading_indent, meta.can_interrupt_paragraph) {
            let new_hi_abs_start = usize::try_from(old_item_start as isize + dirty.delta).ok()?;
            return Some(EndAnchor::InsideList {
                list_idx,
                item_hi: candidate,
                new_hi_abs_start,
                replaced_end: new_line_start,
            });
        }
        candidate += 1;
    }
    None
}

fn find_block_resync(
    root_children: &SumTree<ChildSlot>,
    new_source: &dyn TextSource,
    min_suffix_idx: usize,
    dirty: DirtyRange,
    reparse_start: usize,
    window_end: usize,
    root_clean_offsets: &[usize],
) -> Option<(usize, usize)> {
    let total = root_children.len();
    let mut search_from = min_suffix_idx;
    while search_from < total {
        let (idx, prefix, slot) = root_children.find_first_from(
            search_from,
            |s| s.meta.contains(SlotMeta::HAS_CLEAN_ROOT_START),
            |slot| slot.boundary().has_clean_root_start(),
        )?;
        let old_block_start = prefix.byte_len + slot.lead_gap;
        let old_line_start = old_block_start - slot.clean_root_indent as usize;
        if old_line_start < dirty.old_end {
            search_from = idx + 1;
            continue;
        }
        let new_line_start = usize::try_from(old_line_start as isize + dirty.delta).ok()?;
        if new_line_start > window_end {
            return None;
        }
        if !is_physical_line_start(new_source, new_line_start) {
            search_from = idx + 1;
            continue;
        }
        // Moving a block to byte 0 can open frontmatter; moving an existing
        // frontmatter block away from byte 0 invalidates it.
        if (new_line_start == 0 && old_line_start > 0)
            || (new_line_start > 0 && matches!(slot.node.kind, GreenKind::Frontmatter(_)))
        {
            search_from = idx + 1;
            continue;
        }
        let rel = new_line_start.checked_sub(reparse_start)?;
        if root_clean_offsets.binary_search(&rel).is_ok() {
            return Some((idx, new_line_start));
        }
        search_from = idx + 1;
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn find_blank_gap_resync(
    old_tree: &DocumentTree,
    root_children: &SumTree<ChildSlot>,
    new_source: &dyn TextSource,
    min_suffix_idx: usize,
    dirty: DirtyRange,
    reparse_start: usize,
    window_end: usize,
    root_clean_offsets: &[usize],
) -> Option<(usize, usize)> {
    let total = root_children.len();
    let (old_gap_clean_start, old_gap_limit) = if min_suffix_idx < total {
        let (prefix, slot) = root_children.get_with_prefix(min_suffix_idx)?;
        if slot.clean_root_gap_offset == u32::MAX || !slot.boundary().has_clean_root_start() {
            return None;
        }
        // Never reuse an existing frontmatter block after shifting it past
        // byte 0.
        if matches!(slot.node.kind, GreenKind::Frontmatter(_)) {
            return None;
        }
        let gap_clean = prefix.byte_len + slot.clean_root_gap_offset as usize;
        let block_line_start = (prefix.byte_len + slot.lead_gap) - slot.clean_root_indent as usize;
        (gap_clean, block_line_start)
    } else {
        let clean_tail = old_tree.trailing_clean_root_offset?;
        (clean_tail, old_tree.doc_len())
    };

    let min_old_sync = old_gap_clean_start.max(dirty.old_end);
    if min_old_sync >= old_gap_limit {
        return None;
    }
    // Skip byte 0 as a blank-gap resync target without rejecting later clean
    // line starts in the same gap.
    let min_new_sync = usize::try_from(min_old_sync as isize + dirty.delta)
        .ok()?
        .max(dirty.new_end)
        .max(1);
    let max_new_sync = usize::try_from(old_gap_limit as isize + dirty.delta)
        .ok()?
        .min(window_end);
    if min_new_sync >= max_new_sync {
        return None;
    }

    let min_rel = min_new_sync.checked_sub(reparse_start)?;
    let max_rel = max_new_sync.checked_sub(reparse_start)?;
    let rel_sync = find_clean_root_in_gap(root_clean_offsets, min_rel, max_rel)?;
    let abs_sync = reparse_start + rel_sync;
    is_physical_line_start(new_source, abs_sync).then_some((min_suffix_idx, abs_sync))
}

/// Truncates top-level `slots` strictly before `rel_sync`, splitting a
/// trailing `GreenKind::List` that continues past `rel_sync` into only the
/// items ending at or before `rel_sync`.
fn truncate_slots_at(
    slots: Vec<ChildSlot>,
    rel_sync: usize,
) -> Option<Vec<ChildSlot>> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    for mut slot in slots {
        let start = cursor + slot.lead_gap;
        let end = start + slot.node.byte_len;
        cursor = end;
        if start >= rel_sync {
            break;
        }
        if end <= rel_sync {
            out.push(slot);
            continue;
        }
        if let GreenKind::List { items, .. } = &slot.node.kind {
            let rel_limit = rel_sync - start;
            let (idx, prefix) = items.partition_point(|s| s.byte_len < rel_limit);
            let keep = if let Some(item_slot) = items.get(idx) {
                let item_start = prefix.byte_len + item_slot.lead_gap;
                let item_end = item_start + item_slot.node.byte_len;
                if item_start >= rel_limit {
                    idx
                } else if item_end == rel_limit {
                    idx + 1
                } else {
                    return None;
                }
            } else {
                items.len()
            };
            if keep > 0 {
                let (kept_items, _) = items.clone().split_at(keep);
                slot.node = rebuild_top_level_list_green(kept_items);
                out.push(slot);
            }
            break;
        }
        return None;
    }
    Some(out)
}

/// Stage 3: Unified splice assembling all `(StartAnchor, EndAnchor)`
/// combinations into replacement top-level slots.
fn splice_document(
    old_tree: &DocumentTree,
    dirty: DirtyRange,
    start_anchor: StartAnchor,
    reparsed: ReparseResult,
) -> CommitPlan {
    let root_children = old_tree
        .root
        .child_tree()
        .expect("Document root always has a child tree");
    let total_blocks = root_children.len();
    let reparse_start = start_anchor.reparse_start();
    let end_anchor = reparsed.end_anchor;
    let rel_sync = end_anchor.replaced_end() - reparse_start;

    let old_replaced_flags = compute_old_replaced_flags(root_children, start_anchor, end_anchor);
    let new_replaced_flags = reparsed
        .parsed_slots
        .iter()
        .fold(ContentFlags::EMPTY, |acc, s| acc.union(s.node.flags));

    let prefix_end_idx = start_anchor.splice_start_idx();
    let mut replacement_top_slots: Vec<ChildSlot> =
        Vec::with_capacity(reparsed.parsed_slots.len() + 2);
    let mut top_cursor = match start_anchor {
        StartAnchor::TopLevel(t) => t.prefix_end_byte,
        StartAnchor::InsideList { list_prev_end, .. } => list_prev_end,
    };
    let mut parsed_cursor = reparse_start;
    let mut parsed_iter = reparsed.parsed_slots.into_iter();
    let initial_preserved_gap = match start_anchor {
        StartAnchor::TopLevel(t) => t.preserved_gap_clean,
        StartAnchor::InsideList { .. } => None,
    };

    // Step A: Prefix list (`StartAnchor::InsideList`).
    if let StartAnchor::InsideList {
        list_idx,
        list_base,
        item_lo,
        lo_abs_start,
        ..
    } = start_anchor
    {
        let start_slot = root_children.get(list_idx).expect("start list exists");
        let GreenKind::List { items, .. } = &start_slot.node.kind else {
            unreachable!("InsideList anchor always points to a List");
        };
        let (lo_prefix, lo_slot) = items.get_with_prefix(item_lo).expect("item_lo in bounds");
        let prev_item_end = list_base + lo_prefix.byte_len;
        let first_slot = parsed_iter
            .next()
            .expect("InsideList reparse always starts with a compatible List");
        let first_abs_start = parsed_cursor + first_slot.lead_gap;
        parsed_cursor = first_abs_start + first_slot.node.byte_len;
        let GreenKind::List {
            items: first_items, ..
        } = &first_slot.node.kind
        else {
            unreachable!("verified compatible List in reparse_until_resync");
        };
        let mut extra: Vec<ChildSlot> = first_items
            .iter_range(0..first_items.len())
            .map(|(_, _, s)| s.clone())
            .collect();
        extra[0].lead_gap = lo_abs_start
            .checked_sub(prev_item_end)
            .expect("first reparsed item follows prefix items");
        if lo_slot.meta.contains(SlotMeta::LIST_ITEM_LEAD_GAP_BLANK) {
            extra[0].meta = extra[0].meta.union(SlotMeta::LIST_ITEM_LEAD_GAP_BLANK);
        }
        let (prefix_items, _) = items.clone().split_at(item_lo);
        let merged_prefix = SumTree::concat(prefix_items, SumTree::from_items(extra));
        let prefix_node = rebuild_top_level_list_green(merged_prefix);
        let lead_gap = list_base
            .checked_sub(top_cursor)
            .expect("prefix list follows prior block");
        top_cursor = list_base + prefix_node.byte_len;
        replacement_top_slots.push(ChildSlot::with_meta(
            lead_gap,
            prefix_node,
            start_slot.boundary(),
            SlotMeta::IS_TOP_LEVEL_LIST,
        ));
    }

    // Step B: Remaining parsed middle blocks.
    for mut slot in parsed_iter {
        let abs_start = parsed_cursor + slot.lead_gap;
        parsed_cursor = abs_start + slot.node.byte_len;
        let cur_rel = abs_start - reparse_start;
        slot.lead_gap = abs_start
            .checked_sub(top_cursor)
            .expect("parsed block starts after previous block");
        let mut boundary = if top_cursor >= reparse_start {
            compute_slot_boundary(
                &reparsed.lines,
                &reparsed.root_clean_offsets,
                top_cursor - reparse_start,
                cur_rel,
            )
        } else {
            compute_slot_boundary(&reparsed.lines, &reparsed.root_clean_offsets, 0, cur_rel)
        };
        if top_cursor < reparse_start {
            let cur_line_start = if boundary.has_clean_root_start() {
                abs_start - boundary.clean_root_indent as usize
            } else {
                abs_start
            };
            boundary.clean_root_gap_offset = compute_clean_gap_offset_abs(
                top_cursor,
                cur_line_start,
                reparse_start,
                initial_preserved_gap,
                &reparsed.root_clean_offsets,
            );
        }
        slot.set_boundary(boundary);
        top_cursor = abs_start + slot.node.byte_len;
        replacement_top_slots.push(slot);
    }

    // Step C / Step D: Suffix list or trailing top-level block.
    let (splice_end_idx, suffix_tail_start_idx, suffix_list_has_link_defs) = match end_anchor {
        EndAnchor::InsideList {
            list_idx,
            item_hi,
            new_hi_abs_start,
            replaced_end,
        } => {
            let end_slot = root_children.get(list_idx).expect("end list exists");
            let GreenKind::List {
                kind: end_list_kind,
                items: end_items,
                ..
            } = &end_slot.node.kind
            else {
                unreachable!("InsideList end anchor always points to a List");
            };
            let (_, mut suffix_items) = end_items.clone().split_at(item_hi);
            let suffix_list_has_link_defs = suffix_items
                .summary()
                .flags
                .contains(ContentFlags::LINK_DEF);
            let mut first_suf = suffix_items.get(0).expect("item_hi < items.len()").clone();

            if let Some(last) = replacement_top_slots.last_mut()
                && let GreenKind::List {
                    kind: last_kind,
                    items: last_items,
                    ..
                } = &last.node.kind
                && list_kinds_compatible(*last_kind, *end_list_kind)
            {
                let gap = new_hi_abs_start
                    .checked_sub(top_cursor)
                    .expect("suffix list item starts after preceding list");
                first_suf.lead_gap = gap;
                if gap_has_blank_line(&reparsed.lines, top_cursor - reparse_start, rel_sync) {
                    first_suf.meta = first_suf.meta.union(SlotMeta::LIST_ITEM_LEAD_GAP_BLANK);
                } else {
                    first_suf.meta = first_suf.meta.without(SlotMeta::LIST_ITEM_LEAD_GAP_BLANK);
                }
                suffix_items.splice_discard(0..1, vec![first_suf]);
                let combined = SumTree::concat(last_items.clone(), suffix_items);
                let old_last_len = last.node.byte_len;
                last.node = rebuild_top_level_list_green(combined);
                top_cursor = (top_cursor - old_last_len) + last.node.byte_len;
            } else {
                first_suf.lead_gap = 0;
                first_suf.meta = first_suf.meta.without(SlotMeta::LIST_ITEM_LEAD_GAP_BLANK);
                suffix_items.splice_discard(0..1, vec![first_suf]);
                let suffix_node = rebuild_top_level_list_green(suffix_items);
                let lead_gap = new_hi_abs_start
                    .checked_sub(top_cursor)
                    .expect("standalone suffix list starts after previous block");
                let suf_line_start = replaced_end;
                let clean_root_indent = if suf_line_start >= top_cursor
                    && reparsed.root_clean_offsets.binary_search(&rel_sync).is_ok()
                {
                    u16::try_from(new_hi_abs_start - suf_line_start).unwrap_or(u16::MAX)
                } else {
                    u16::MAX
                };
                let preserved = (top_cursor < reparse_start)
                    .then_some(initial_preserved_gap)
                    .flatten();
                let clean_root_gap_offset = compute_clean_gap_offset_abs(
                    top_cursor,
                    suf_line_start,
                    reparse_start,
                    preserved,
                    &reparsed.root_clean_offsets,
                );
                top_cursor = new_hi_abs_start + suffix_node.byte_len;
                replacement_top_slots.push(ChildSlot::with_meta(
                    lead_gap,
                    suffix_node,
                    SlotBoundary {
                        clean_root_gap_offset,
                        clean_root_indent,
                    },
                    SlotMeta::IS_TOP_LEVEL_LIST,
                ));
            }

            (list_idx + 1, list_idx + 1, suffix_list_has_link_defs)
        }
        EndAnchor::TopLevel {
            suffix_start_idx, ..
        } => {
            if suffix_start_idx < total_blocks {
                let (suf_prefix, suf_slot) = root_children
                    .get_with_prefix(suffix_start_idx)
                    .expect("suffix in bounds");
                let old_suf_start = suf_prefix.byte_len + suf_slot.lead_gap;
                let new_suf_start = usize::try_from(old_suf_start as isize + dirty.delta)
                    .expect("suffix start valid");
                let mut adjusted = suf_slot.clone();
                adjusted.lead_gap = new_suf_start
                    .checked_sub(top_cursor)
                    .expect("suffix block starts after reparsed blocks");
                let new_suf_line_start = new_suf_start - adjusted.clean_root_indent as usize;
                let preserved = (top_cursor < reparse_start)
                    .then_some(initial_preserved_gap)
                    .flatten();
                adjusted.clean_root_gap_offset = compute_clean_gap_offset_abs(
                    top_cursor,
                    new_suf_line_start,
                    reparse_start,
                    preserved,
                    &reparsed.root_clean_offsets,
                );
                replacement_top_slots.push(adjusted);
                (suffix_start_idx + 1, suffix_start_idx, false)
            } else {
                (total_blocks, total_blocks, false)
            }
        }
    };

    let mut new_root_children = root_children.clone();
    new_root_children.splice_discard(prefix_end_idx..splice_end_idx, replacement_top_slots);

    let trailing_clean_root_offset = if suffix_tail_start_idx < total_blocks {
        shift_opt_offset(old_tree.trailing_clean_root_offset, dirty.delta)
    } else {
        let preserved = (top_cursor < reparse_start)
            .then_some(initial_preserved_gap)
            .flatten();
        let rel = compute_clean_gap_offset_abs(
            top_cursor,
            dirty.new_len,
            reparse_start,
            preserved,
            &reparsed.root_clean_offsets,
        );
        (rel != u32::MAX).then(|| top_cursor + rel as usize)
    };

    let suffix_has_link_defs = suffix_list_has_link_defs
        || (suffix_tail_start_idx < total_blocks
            && root_children
                .summary_of_range(suffix_tail_start_idx..total_blocks)
                .flags
                .contains(ContentFlags::LINK_DEF));

    CommitPlan {
        new_root_children,
        old_replaced_flags,
        new_replaced_flags,
        suffix_has_link_defs,
        unclosed_frontmatter: reparsed.unclosed_frontmatter,
        trailing_clean_root_offset,
        replaced_range: TextRange::new(reparse_start, end_anchor.replaced_end()),
        reparsed_range: TextRange::new(reparse_start, reparsed.window_end),
        reused_prefix_blocks: start_anchor.reused_prefix_blocks(),
        reused_suffix_blocks: end_anchor.reused_suffix_blocks(total_blocks),
    }
}

fn compute_old_replaced_flags(
    root_children: &SumTree<ChildSlot>,
    start_anchor: StartAnchor,
    end_anchor: EndAnchor,
) -> ContentFlags {
    match (start_anchor, end_anchor) {
        (
            StartAnchor::InsideList {
                list_idx: s_idx,
                item_lo,
                ..
            },
            EndAnchor::InsideList {
                list_idx: e_idx,
                item_hi,
                ..
            },
        ) if s_idx == e_idx => {
            let GreenKind::List { items, .. } = &root_children.get(s_idx).unwrap().node.kind else {
                unreachable!()
            };
            items.summary_of_range(item_lo..item_hi).flags
        }
        _ => {
            let mut flags = ContentFlags::EMPTY;
            let mid_start = match start_anchor {
                StartAnchor::TopLevel(t) => t.prefix_end_idx,
                StartAnchor::InsideList {
                    list_idx, item_lo, ..
                } => {
                    let GreenKind::List { items, .. } =
                        &root_children.get(list_idx).unwrap().node.kind
                    else {
                        unreachable!()
                    };
                    flags = flags.union(items.summary_of_range(item_lo..items.len()).flags);
                    list_idx + 1
                }
            };
            let mid_end = match end_anchor {
                EndAnchor::TopLevel {
                    suffix_start_idx, ..
                } => suffix_start_idx,
                EndAnchor::InsideList {
                    list_idx, item_hi, ..
                } => {
                    let GreenKind::List { items, .. } =
                        &root_children.get(list_idx).unwrap().node.kind
                    else {
                        unreachable!()
                    };
                    flags = flags.union(items.summary_of_range(0..item_hi).flags);
                    list_idx
                }
            };
            if mid_start < mid_end {
                flags = flags.union(root_children.summary_of_range(mid_start..mid_end).flags);
            }
            flags
        }
    }
}

/// Stage 4: Finalizes the new `Document` root node and updates `TreeContext`
/// (preserving `defs_key` and leaving `abs_link_defs` lazy on non-def edits).
fn commit_document_root(
    old_tree: &DocumentTree,
    new_source: Arc<dyn TextSource + Send + Sync>,
    dirty: DirtyRange,
    plan: CommitPlan,
) -> (DocumentTree, EditSummary) {
    let new_root = Arc::new(GreenNode {
        id: NodeId::fresh(),
        byte_len: dirty.new_len,
        flags: plan.new_root_children.summary().flags,
        kind: GreenKind::Document {
            children: plan.new_root_children,
        },
    });
    let (ctx, defs_changed) = build_updated_context(
        old_tree,
        &new_root,
        new_source,
        plan.old_replaced_flags,
        plan.new_replaced_flags,
        dirty.delta != 0 && plan.suffix_has_link_defs,
    );
    (
        DocumentTree {
            root: new_root,
            ctx,
            unclosed_frontmatter: plan.unclosed_frontmatter,
            trailing_clean_root_offset: plan.trailing_clean_root_offset,
        },
        EditSummary {
            replaced_range: plan.replaced_range,
            reparsed_range: plan.reparsed_range,
            reused_prefix_blocks: plan.reused_prefix_blocks,
            reused_suffix_blocks: plan.reused_suffix_blocks,
            defs_changed,
        },
    )
}

fn build_updated_context(
    old_tree: &DocumentTree,
    new_root: &Arc<GreenNode>,
    new_source: Arc<dyn TextSource + Send + Sync>,
    old_replaced_flags: ContentFlags,
    new_replaced_flags: ContentFlags,
    suffix_link_defs_shifted: bool,
) -> (Arc<TreeContext>, bool) {
    let def_flags = ContentFlags::LINK_DEF.union(ContentFlags::FOOTNOTE_DEF);
    let touched_defs =
        old_replaced_flags.intersects(def_flags) || new_replaced_flags.intersects(def_flags);

    if !touched_defs {
        let abs_link_defs = OnceLock::new();
        if !suffix_link_defs_shifted && let Some(existing) = old_tree.ctx.abs_link_defs.get() {
            let _ = abs_link_defs.set(Arc::clone(existing));
        }
        let ctx = Arc::new(TreeContext {
            defs_key: old_tree.ctx.defs_key,
            options: old_tree.ctx.options,
            source: new_source,
            link_defs: Arc::clone(&old_tree.ctx.link_defs),
            abs_link_defs,
            footnote_defs: Arc::clone(&old_tree.ctx.footnote_defs),
            extra_link_defs: old_tree.ctx.extra_link_defs.clone(),
            extra_footnote_defs: old_tree.ctx.extra_footnote_defs.clone(),
            html_doc: OnceLock::new(),
            cross_block_index: OnceLock::new(),
            large_local_html_blocks: Mutex::new(HashMap::new()),
        });
        return (ctx, false);
    }

    let (new_links, new_footnotes) = collect_document_defs(new_root);
    let semantic_same = semantic_link_defs_equal(&old_tree.ctx.link_defs, &new_links)
        && *old_tree.ctx.footnote_defs == new_footnotes;
    let defs_key = if semantic_same {
        old_tree.ctx.defs_key
    } else {
        fresh_defs_key()
    };
    let link_defs = Arc::new(new_links);
    let abs_link_defs = OnceLock::new();
    let _ = abs_link_defs.set(Arc::clone(&link_defs));
    let ctx = Arc::new(TreeContext {
        defs_key,
        options: old_tree.ctx.options,
        source: new_source,
        link_defs,
        abs_link_defs,
        footnote_defs: Arc::new(new_footnotes),
        extra_link_defs: old_tree.ctx.extra_link_defs.clone(),
        extra_footnote_defs: old_tree.ctx.extra_footnote_defs.clone(),
        html_doc: OnceLock::new(),
        cross_block_index: OnceLock::new(),
        large_local_html_blocks: Mutex::new(HashMap::new()),
    });
    (ctx, !semantic_same)
}

/// Computes the earliest clean-root offset in `[prev_abs_end, next_line_start)`
/// expressed relative to `prev_abs_end` (or `u32::MAX` if none), combining any
/// untouched clean-gap boundary strictly before `reparse_start` with newly
/// parsed `root_clean_offsets` (relative to `reparse_start`).
fn compute_clean_gap_offset_abs(
    prev_abs_end: usize,
    next_line_start: usize,
    reparse_start: usize,
    preserved_gap_clean_offset: Option<u32>,
    root_clean_offsets: &[usize],
) -> u32 {
    if prev_abs_end >= next_line_start {
        return u32::MAX;
    }
    let mut best_abs: Option<usize> = None;

    if let Some(off) = preserved_gap_clean_offset {
        let abs = prev_abs_end + off as usize;
        if abs < reparse_start && abs < next_line_start {
            best_abs = Some(abs);
        }
    }

    if next_line_start > reparse_start {
        let rel_lo = prev_abs_end.saturating_sub(reparse_start);
        let rel_hi = next_line_start - reparse_start;
        if let Some(rel) = find_clean_root_in_gap(root_clean_offsets, rel_lo, rel_hi) {
            let abs = reparse_start + rel;
            best_abs = Some(best_abs.map_or(abs, |b| b.min(abs)));
        }
    }

    best_abs
        .and_then(|abs| u32::try_from(abs - prev_abs_end).ok())
        .unwrap_or(u32::MAX)
}

fn semantic_link_defs_equal(
    a: &BTreeMap<LabelKey, LinkDef>,
    b: &BTreeMap<LabelKey, LinkDef>,
) -> bool {
    a.len() == b.len()
        && a.iter().zip(b.iter()).all(|((ka, va), (kb, vb))| {
            ka == kb && va.destination == vb.destination && va.title == vb.title
        })
}

fn item_top_meta(slot: &ChildSlot) -> Option<TopLevelListItemMeta> {
    match &slot.node.kind {
        GreenKind::ListItem(item) => item.top_meta,
        _ => None,
    }
}

fn list_kinds_compatible(
    a: ListKind,
    b: ListKind,
) -> bool {
    match (a, b) {
        (ListKind::Bullet { marker: ma }, ListKind::Bullet { marker: mb }) => ma == mb,
        (ListKind::Ordered { delimiter: da, .. }, ListKind::Ordered { delimiter: db, .. }) => {
            da == db
        }
        _ => false,
    }
}

fn shift_opt_offset(
    offset: Option<usize>,
    delta: isize,
) -> Option<usize> {
    offset.and_then(|o| usize::try_from(o as isize + delta).ok())
}

fn is_physical_line_start(
    source: &dyn TextSource,
    offset: usize,
) -> bool {
    offset == 0 || matches!(source.byte_at(offset - 1), Some(b'\n' | b'\r'))
}

fn physical_line_start(
    source: &dyn TextSource,
    offset: usize,
) -> usize {
    let mut i = offset.min(source.byte_len());
    while i > 0 {
        i -= 1;
        if matches!(source.byte_at(i), Some(b'\n' | b'\r')) {
            return i + 1;
        }
    }
    0
}

fn physical_line_end(
    source: &dyn TextSource,
    offset: usize,
    limit: usize,
) -> usize {
    let max_end = limit.min(source.byte_len());
    let mut i = offset.min(max_end);
    while i < max_end {
        if matches!(source.byte_at(i), Some(b'\n' | b'\r')) {
            break;
        }
        i += 1;
    }
    i
}

/// Snaps `offset` forward to the end of its physical line (including trailing
/// `\n`, `\r\n`, or `\r`), never exceeding `limit`.
fn snap_window_to_line_end(
    source: &dyn TextSource,
    offset: usize,
    limit: usize,
) -> usize {
    let max_end = limit.min(source.byte_len());
    let mut i = offset.min(max_end);
    while i < max_end {
        match source.byte_at(i) {
            Some(b'\n') => return (i + 1).min(max_end),
            Some(b'\r') => {
                if i + 1 < max_end && source.byte_at(i + 1) == Some(b'\n') {
                    return (i + 2).min(max_end);
                }
                return (i + 1).min(max_end);
            }
            _ => i += 1,
        }
    }
    max_end
}
