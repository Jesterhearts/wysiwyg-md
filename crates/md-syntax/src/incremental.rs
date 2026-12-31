//! Incremental Markdown parser with lazy, on-demand syntax tree construction.
//!
//! [`IncrementalParser`] stores the document in a balanced B-tree (`SumTree`)
//! of compact (24-byte) immutable relative-length chunks:
//!
//! - `Chunk::Block` holds one non-list line-aligned top-level block (or all
//!   non-list top-level blocks sharing a starting line, such as same-line
//!   sibling footnotes) with 0-based relative offsets and a lazy inline cache.
//! - `Chunk::ListItem` holds a single top-level list item with 0-based relative
//!   offsets, its own parsed `ListKind`, tightness metadata, and its own lazy
//!   inline cache. Consecutive compatible `ListItem` chunks form one logical
//!   `BlockKind::List`, with list tightness, item indices, and ordered `start`
//!   numbers derived in `O(log N)` from `SumTree` summaries.
//! - `Chunk::Blank` holds a stateless homogeneous run of ASCII whitespace
//!   (`Spaces`, `Newlines`, `CarriageReturns`, or `Crlf`). Root-state
//!   transitions (`AtRoot`, `Closing`, `NonRoot`) are derived from the
//!   associative `ChunkSummary` monoid rather than stored per blank chunk, so
//!   changing a preceding block's root state never retags untouched blank runs.
//!
//! # Incremental Locality Contract and Design Rationale
//!
//! Editing restarts at the latest clean root boundary (`stack.len() == 1`) or
//! untouched top-level `ListItem` opener before the edit, and resynchronizes
//! at the earliest matching clean root boundary or compatible top-level
//! `ListItem` after the edit. This gives `O(log N + dirty + resync)` edits
//! across ordinary documents and arbitrarily large lists, `O(log N)`
//! pure-whitespace edits within blank runs, `O(log N + log K)` incremental
//! link and footnote definition updates without global map/set rebuilds, and
//! `O(log N + visible)` viewport queries via
//! [`IncrementalParser::blocks_in_range`] (which materializes and caches only
//! the visible blocks and only the visible items of top-level lists).
//!
//! **Intentional linear fallbacks**: To keep block-boundary invariants simple,
//! provable, and decoupled from CommonMark's full paragraph-interruption
//! matrix, this parser intentionally does not maintain conditional non-root
//! restart or resynchronization heuristics for non-list open containers
//! (`FootnoteDefinition`, `IndentedCode`, non-lazy `BlockQuote`), consecutive
//! blank-line-free `LinkDefinition` runs, or speculative probing across
//! non-root blank tails, mixed alternating blank runs (such as repeated `" \n"`
//! lines), or huge single-line horizontal whitespace runs (`Spaces`). Only
//! homogeneous line-ending blank runs (`\n`, `\r`, `\r\n`) at or immediately
//! following an edited chunk at a root or closing boundary are split to bound
//! reparsing in `O(log N)`; edits that must cross multiple unbroken non-root
//! structural chunks, non-root blank tails, or non-homogeneous blank tails
//! intentionally reparse linearly to the next clean root boundary or top-level
//! `ListItem`.

mod chunk;
mod sum_tree;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::btree_map::Entry;
use std::ops::ControlFlow;
use std::sync::Arc;
use std::sync::Mutex;

use self::chunk::BlankChunk;
use self::chunk::BlankKind;
use self::chunk::BlankLineBehavior;
use self::chunk::CacheHandle;
use self::chunk::Chunk;
use self::chunk::ChunkSummary;
use self::chunk::CopiedBlank;
use self::chunk::DEF_ORDER_LO;
use self::chunk::DEF_ORDER_SPAN;
use self::chunk::GreenChunk;
use self::chunk::GreenListItem;
use self::chunk::ListFamily;
use self::chunk::MaterializeCtx;
use self::chunk::RootState;
use self::chunk::StructureFilter;
use self::chunk::abs_link_def_equal;
use self::chunk::assign_initial_def_order_keys;
use self::chunk::build_chunks;
use self::chunk::can_coalesce_blanks;
use self::chunk::exact_label_set_equal;
use self::chunk::has_complete_frontmatter_close_line;
use self::chunk::push_blank_chunks_from_str;
use self::chunk::push_blank_prefix;
use self::chunk::push_blank_suffix;
use self::chunk::push_coalesced_blank;
use self::chunk::push_coalesced_chunk;
use self::chunk::semantic_link_defs_equal;
use self::chunk::try_assign_def_order_keys;
use self::chunk::unit_len;
use self::chunk::utf8_char_width;
use self::sum_tree::SumTree;
use crate::ast::Block;
use crate::ast::BlockKind;
use crate::ast::FrontmatterSpan;
use crate::ast::LinkDef;
use crate::ast::ListItem;
use crate::ast::ListKind;
use crate::ast::SyntaxTree;
use crate::ast_ops::shift_link_def;
use crate::block::UnclosedFrontmatter;
use crate::block::parse_blocks_from_lines_with_status;
use crate::options::Options;
use crate::source::TextSource;
use crate::span::TextEdit;
use crate::span::TextRange;
use crate::text::LabelKey;
use crate::text::split_lines;

/// Summary of the incremental work performed by
/// [`IncrementalParser::apply_edit`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EditSummary {
    /// Byte range in the new document whose top-level chunks were replaced.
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

struct ReparseStart {
    start_idx: usize,
    reparse_start: usize,
    max_inspected_end: usize,
}

struct ResyncPoint {
    chunk_idx: usize,
    abs_offset: usize,
    rel_offset: usize,
}

struct ReparseWindow {
    start_idx: usize,
    final_end_idx: usize,
    reparse_start: usize,
    reported_replaced_end: usize,
    max_inspected_end: usize,
    new_chunks: Vec<Chunk>,
    unclosed_frontmatter: Option<UnclosedFrontmatter>,
}

struct WindowLinkSummary {
    count: usize,
    first_order_key: u128,
    first_def: LinkDef,
    first_chunk_start: usize,
}

struct WindowFootnoteSummary {
    count: usize,
    first_order_key: u128,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DefWinner {
    order_key: u128,
    count: usize,
}

struct CachedLinkDefs {
    max_winning_end: usize,
    /// True once an offset-only shift (`delta != 0`) invalidated absolute
    /// offsets in `map`. Kept alive until the next `link_defs()` call so local
    /// edits do not synchronously drop a large map.
    stale: bool,
    map: Arc<BTreeMap<LabelKey, LinkDef>>,
}

/// Cached document-wide footnote label snapshot with deferred reclamation when
/// stale so local footnote edits do not synchronously drop large sets.
struct CachedFootnoteDefs {
    stale: bool,
    set: Arc<BTreeSet<LabelKey>>,
}

struct ListRunInfo {
    list_kind: ListKind,
    tight: bool,
    item_index: usize,
    list_range: TextRange,
    auto_number: crate::block::line_chain::OrderedAutoNumber,
}

/// Stateful incremental Markdown parser backed by a B-tree of immutable green
/// chunks, per-item top-level list leaves, and lazy inline caches.
pub struct IncrementalParser {
    options: Options,
    doc_len: usize,
    chunks: SumTree<Chunk>,
    /// Tracks an unclosed YAML (`---`) or TOML (`+++`) frontmatter opener at
    /// line 0 so a local edit that creates a closing fence (or modifies its
    /// watch range) triggers a reparse from byte 0.
    unclosed_frontmatter: Option<UnclosedFrontmatter>,
    /// Document-wide link definitions in first-definition-wins order, with
    /// relative ranges and canonical `Arc<str>` destinations/titles for inline
    /// parsing.
    resolved_link_defs: BTreeMap<LabelKey, LinkDef>,
    /// Maps each winning link definition label to its earliest chunk order key
    /// and total document occurrence count, so local link-definition edits
    /// update or remove unique definitions in `O(log N + log K)` without
    /// rebuilding maps or scanning the suffix.
    resolved_link_def_winners: BTreeMap<LabelKey, DefWinner>,
    /// Lazily materialized document-wide link definitions with exact absolute
    /// document ranges, shared across repeated `tree` / `tree_in_range` calls.
    cached_abs_link_defs: Mutex<Option<CachedLinkDefs>>,
    /// Mutable document-wide normalized footnote labels updated in-place in
    /// `O(log F)` without cloning retained `SyntaxTree` snapshots.
    resolved_footnote_defs: BTreeSet<LabelKey>,
    /// Lazily materialized shared snapshot of `resolved_footnote_defs` for
    /// `tree` / `tree_in_range` calls.
    cached_footnote_defs: Mutex<Option<CachedFootnoteDefs>>,
    /// Maps each winning footnote definition label (preserving its winning
    /// exact spelling) to its earliest chunk order key and total document
    /// occurrence count.
    footnote_def_winners: BTreeMap<LabelKey, DefWinner>,
    /// Weak handles to chunks whose `inline_cache` has been populated so
    /// definition invalidation releases stale cached trees immediately.
    populated_caches: Mutex<Vec<CacheHandle>>,
    /// Monotonic counter incremented whenever `resolved_link_defs` or
    /// `resolved_footnote_defs` changes semantically.
    defs_version: u64,
    #[cfg(test)]
    link_def_rebuilds: usize,
    #[cfg(test)]
    footnote_def_rebuilds: usize,
    #[cfg(test)]
    suffix_def_scans: usize,
}

impl IncrementalParser {
    /// Parses `source` into an initial incremental parser state.
    ///
    /// Only Phase-1 block parsing runs eagerly; Phase-2 inline parsing runs
    /// lazily per block or list item on demand when [`Self::tree`],
    /// [`Self::tree_in_range`], or [`Self::blocks_in_range`] is called.
    pub fn new<S: TextSource + ?Sized>(
        source: &S,
        options: Options,
    ) -> Self {
        let doc_len = source.byte_len();
        let (chunks, unclosed_frontmatter) = if doc_len == 0 {
            (SumTree::new(), None)
        } else {
            let slice = source.slice_range(TextRange::new(0, doc_len));
            let lines = split_lines(&slice);
            let output = parse_blocks_from_lines_with_status(&slice, &lines, options, true);
            let mut items = build_chunks(
                &slice,
                &lines,
                output.doc.blocks,
                &output.root_clean_offsets,
                &output.top_list_item_meta,
                options,
                true,
            );
            assign_initial_def_order_keys(&mut items);
            (SumTree::from_items(items), output.unclosed_frontmatter)
        };
        let mut parser = Self {
            options,
            doc_len,
            chunks,
            unclosed_frontmatter,
            resolved_link_defs: BTreeMap::new(),
            resolved_link_def_winners: BTreeMap::new(),
            cached_abs_link_defs: Mutex::new(None),
            resolved_footnote_defs: BTreeSet::new(),
            cached_footnote_defs: Mutex::new(None),
            footnote_def_winners: BTreeMap::new(),
            populated_caches: Mutex::new(Vec::new()),
            defs_version: 0,
            #[cfg(test)]
            link_def_rebuilds: 0,
            #[cfg(test)]
            footnote_def_rebuilds: 0,
            #[cfg(test)]
            suffix_def_scans: 0,
        };
        let _ = parser.rebuild_resolved_defs();
        parser
    }

    /// Returns the parser options configured at construction.
    pub const fn options(&self) -> Options {
        self.options
    }

    /// Returns the total byte length of the currently parsed document.
    pub const fn doc_len(&self) -> usize {
        self.doc_len
    }

    /// Returns the leading YAML or TOML frontmatter block spans in `O(log N)`,
    /// or `None` when the document does not start with closed frontmatter.
    pub fn frontmatter(&self) -> Option<FrontmatterSpan> {
        let Chunk::Block(block_chunk) = self.chunks.get(0)? else {
            return None;
        };
        block_chunk.green.blocks.first()?.as_frontmatter()
    }

    /// Returns the number of top-level blocks currently parsed (counting each
    /// contiguous compatible list as one block).
    pub fn block_count(&self) -> usize {
        self.chunks.summary().top_level_block_count
    }

    /// Returns the absolute source byte range of the `index`-th top-level
    /// block in `O(log N)` without triggering inline parsing.
    pub fn block_range(
        &self,
        index: usize,
    ) -> Option<TextRange> {
        if index >= self.block_count() {
            return None;
        }
        let (chunk_idx, prefix) = self
            .chunks
            .partition_point(|s| s.top_level_block_count <= index);
        match self.chunks.get(chunk_idx)? {
            Chunk::Block(block_chunk) => {
                let block_offset = index - prefix.top_level_block_count;
                let block = block_chunk.green.blocks.get(block_offset)?;
                Some(block.range.offset_by(prefix.byte_len))
            }
            Chunk::ListItem(_) => Some(self.list_run_info(chunk_idx)?.list_range),
            Chunk::Blank(_) => None,
        }
    }

    /// Returns the current document-wide link reference definitions with exact
    /// absolute byte ranges (lazily materialized and cached across calls).
    pub fn link_defs(&self) -> Arc<BTreeMap<LabelKey, LinkDef>> {
        let mut guard = self
            .cached_abs_link_defs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(cached) = guard.as_ref()
            && !cached.stale
        {
            return Arc::clone(&cached.map);
        }
        let mut abs_defs: BTreeMap<LabelKey, LinkDef> = BTreeMap::new();
        let mut max_winning_end = 0usize;
        self.chunks.visit_where(
            |s| s.has_link_defs,
            |_, prefix, chunk| {
                let delta = prefix.byte_len as isize;
                for (key, def) in chunk.link_defs() {
                    if let Entry::Vacant(slot) = abs_defs.entry(key.clone()) {
                        let mut shifted = def.clone();
                        if let Some(resolved) = self.resolved_link_defs.get(key) {
                            shifted.destination = Arc::clone(&resolved.destination);
                            shifted.title = resolved.title.as_ref().map(Arc::clone);
                        }
                        if delta != 0 {
                            shift_link_def(&mut shifted, delta);
                        }
                        max_winning_end = max_winning_end.max(shifted.range.end());
                        slot.insert(shifted);
                    }
                }
            },
        );
        let arc = Arc::new(abs_defs);
        *guard = Some(CachedLinkDefs {
            max_winning_end,
            stale: false,
            map: Arc::clone(&arc),
        });
        arc
    }

    /// Returns the current document-wide normalized footnote definition labels.
    pub fn footnote_defs(&self) -> &BTreeSet<LabelKey> {
        &self.resolved_footnote_defs
    }

    fn footnote_defs_arc(&self) -> Arc<BTreeSet<LabelKey>> {
        let mut guard = self
            .cached_footnote_defs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(cached) = guard.as_ref()
            && !cached.stale
        {
            return Arc::clone(&cached.set);
        }
        let arc = Arc::new(self.resolved_footnote_defs.clone());
        *guard = Some(CachedFootnoteDefs {
            stale: false,
            set: Arc::clone(&arc),
        });
        arc
    }

    /// Applies `edit` against `new_source`, reparsing only the minimal dirty
    /// block or list-item window and preserving untouched chunks and inline
    /// caches.
    ///
    /// # Panics
    ///
    /// Panics if `edit.old_range.end() > self.doc_len()` or if
    /// `new_source.byte_len()` does not match the length implied by `edit`.
    #[track_caller]
    pub fn apply_edit<S: TextSource + ?Sized>(
        &mut self,
        edit: TextEdit,
        new_source: &S,
    ) -> EditSummary {
        assert!(
            edit.old_range.end() <= self.doc_len,
            "edit old_range {:?} exceeds parser doc_len ({})",
            edit.old_range,
            self.doc_len
        );
        let expected_len = self
            .doc_len
            .checked_add_signed(edit.delta())
            .expect("edit produces negative document length");
        let new_doc_len = new_source.byte_len();
        assert_eq!(
            new_doc_len, expected_len,
            "new_source byte_len ({new_doc_len}) does not match length implied by edit \
             ({expected_len})"
        );

        let old_start = edit.old_range.start();
        let old_end = edit.old_range.end();
        if old_start == old_end && edit.new_len == 0 {
            return EditSummary {
                replaced_range: TextRange::new(old_start, old_start),
                reparsed_range: TextRange::new(old_start, old_start),
                reused_prefix_blocks: self.block_count(),
                reused_suffix_blocks: 0,
                defs_changed: false,
            };
        }

        if new_doc_len == 0 {
            let had_defs =
                !self.resolved_link_defs.is_empty() || !self.resolved_footnote_defs.is_empty();
            self.chunks = SumTree::new();
            self.doc_len = 0;
            self.unclosed_frontmatter = None;
            self.resolved_link_defs.clear();
            self.resolved_link_def_winners.clear();
            self.invalidate_abs_link_defs();
            if !self.resolved_footnote_defs.is_empty() {
                self.resolved_footnote_defs.clear();
                self.mark_footnote_defs_cache_stale();
            }
            self.footnote_def_winners.clear();
            self.invalidate_inline_caches();
            return EditSummary {
                replaced_range: TextRange::new(0, 0),
                reparsed_range: TextRange::new(0, 0),
                reused_prefix_blocks: 0,
                reused_suffix_blocks: 0,
                defs_changed: had_defs,
            };
        }

        if let Some(summary) = self.try_apply_blank_chunk_edit(edit, new_source) {
            return summary;
        }

        let tail_split_old_idx = self.prepare_homogeneous_blank_splits(old_start, old_end);

        let mut window = self.compute_reparse_window(edit, new_source);

        let delta = edit.delta();
        let reused_prefix_blocks = self
            .chunks
            .summary_of_range(0..window.start_idx)
            .top_level_block_count;
        let suffix_summary = self
            .chunks
            .summary_of_range(window.final_end_idx..self.chunks.len());
        let reused_suffix_blocks = suffix_summary.top_level_block_count;
        let old_suffix_start = self.chunk_start(window.final_end_idx);

        let replaced_summary = self
            .chunks
            .summary_of_range(window.start_idx..window.final_end_idx);
        let new_has_link_defs = window.new_chunks.iter().any(|c| !c.link_defs().is_empty());
        let new_has_footnote_defs = window
            .new_chunks
            .iter()
            .any(|c| !c.footnote_defs().is_empty());
        let touches_link_defs = replaced_summary.has_link_defs || new_has_link_defs;
        let touches_footnote_defs = replaced_summary.has_footnote_defs || new_has_footnote_defs;

        enum DefUpdatePlan {
            Incremental {
                prev_key: u128,
                next_key: u128,
                old_link_info: BTreeMap<LabelKey, (usize, LinkDef, usize)>,
                new_link_info: BTreeMap<LabelKey, WindowLinkSummary>,
                old_footnote_counts: BTreeMap<LabelKey, usize>,
                new_footnote_info: BTreeMap<LabelKey, WindowFootnoteSummary>,
            },
            RelabelAndRebuild,
        }

        let def_update_plan = if touches_link_defs || touches_footnote_defs {
            let prev_key = self
                .chunks
                .find_last_before(
                    window.start_idx,
                    ChunkSummary::has_any_defs,
                    Chunk::has_any_defs,
                )
                .map_or(0, |(_, _, c)| c.def_order_key());
            let next_key = self
                .chunks
                .find_first_from(
                    window.final_end_idx,
                    ChunkSummary::has_any_defs,
                    Chunk::has_any_defs,
                )
                .map_or(u128::MAX, |(_, _, c)| c.def_order_key());

            if try_assign_def_order_keys(&mut window.new_chunks, prev_key, next_key) {
                let mut old_link_info: BTreeMap<LabelKey, (usize, LinkDef, usize)> =
                    BTreeMap::new();
                let mut old_footnote_counts: BTreeMap<LabelKey, usize> = BTreeMap::new();
                if replaced_summary.has_any_defs() {
                    for (_, prefix, chunk) in self
                        .chunks
                        .iter_range(window.start_idx..window.final_end_idx)
                    {
                        for (k, def) in chunk.link_defs() {
                            old_link_info
                                .entry(k.clone())
                                .and_modify(|e| e.0 += 1)
                                .or_insert_with(|| (1, def.clone(), prefix.byte_len));
                        }
                        for k in chunk.footnote_defs() {
                            *old_footnote_counts.entry(k.clone()).or_insert(0) += 1;
                        }
                    }
                }
                let mut new_link_info: BTreeMap<LabelKey, WindowLinkSummary> = BTreeMap::new();
                let mut new_footnote_info: BTreeMap<LabelKey, WindowFootnoteSummary> =
                    BTreeMap::new();
                if new_has_link_defs || new_has_footnote_defs {
                    let mut new_chunk_start = window.reparse_start;
                    for chunk in &window.new_chunks {
                        let order_key = chunk.def_order_key();
                        for (k, def) in chunk.link_defs() {
                            new_link_info
                                .entry(k.clone())
                                .and_modify(|e| e.count += 1)
                                .or_insert_with(|| WindowLinkSummary {
                                    count: 1,
                                    first_order_key: order_key,
                                    first_def: def.clone(),
                                    first_chunk_start: new_chunk_start,
                                });
                        }
                        for k in chunk.footnote_defs() {
                            new_footnote_info
                                .entry(k.clone())
                                .and_modify(|e| e.count += 1)
                                .or_insert_with(|| WindowFootnoteSummary {
                                    count: 1,
                                    first_order_key: order_key,
                                });
                        }
                        new_chunk_start += chunk.byte_len();
                    }
                }
                Some(DefUpdatePlan::Incremental {
                    prev_key,
                    next_key,
                    old_link_info,
                    new_link_info,
                    old_footnote_counts,
                    new_footnote_info,
                })
            } else {
                Some(DefUpdatePlan::RelabelAndRebuild)
            }
        } else {
            None
        };

        let replaced_had_structural = replaced_summary.has_structural();

        let (spliced_start, spliced_end) =
            self.splice_and_coalesce(window.start_idx..window.final_end_idx, window.new_chunks);
        let (links_changed, winning_abs_changed, footnotes_changed) = match def_update_plan {
            None => (false, false, false),
            Some(DefUpdatePlan::Incremental {
                prev_key,
                next_key,
                old_link_info,
                new_link_info,
                old_footnote_counts,
                new_footnote_info,
            }) => {
                let (lc, abs_changed) = if old_link_info.is_empty() && new_link_info.is_empty() {
                    (false, false)
                } else {
                    self.apply_incremental_link_def_update(
                        prev_key,
                        next_key,
                        old_link_info,
                        new_link_info,
                        spliced_end,
                    )
                };
                let fc = if old_footnote_counts.is_empty() && new_footnote_info.is_empty() {
                    false
                } else {
                    self.apply_incremental_footnote_def_update(
                        prev_key,
                        next_key,
                        old_footnote_counts,
                        new_footnote_info,
                        spliced_end,
                    )
                };
                (lc, abs_changed, fc)
            }
            Some(DefUpdatePlan::RelabelAndRebuild) => {
                self.relabel_def_order_keys();
                let lc = if touches_link_defs {
                    self.rebuild_resolved_link_defs()
                } else {
                    self.sync_link_def_winner_order_keys();
                    false
                };
                let fc = if touches_footnote_defs {
                    self.rebuild_resolved_footnote_defs()
                } else {
                    self.sync_footnote_def_winner_order_keys();
                    false
                };
                (lc, touches_link_defs, fc)
            }
        };
        if let Some(split_old_idx) = tail_split_old_idx
            && split_old_idx >= window.final_end_idx
        {
            self.coalesce_blanks_near(spliced_end + (split_old_idx - window.final_end_idx));
        }
        self.coalesce_blanks_near(spliced_end);
        self.coalesce_blanks_near(spliced_start);
        self.doc_len = new_doc_len;
        if window.reparse_start == 0 {
            self.unclosed_frontmatter = window.unclosed_frontmatter;
        }

        if replaced_had_structural {
            self.compact_populated_caches();
        }

        let defs_changed = links_changed || footnotes_changed;
        if defs_changed {
            self.invalidate_inline_caches();
        }
        if links_changed {
            self.invalidate_abs_link_defs();
        } else if winning_abs_changed
            || (delta != 0 && self.cached_winning_link_defs_overlap_suffix(old_suffix_start))
        {
            self.mark_abs_link_defs_stale();
        }

        EditSummary {
            replaced_range: TextRange::new(window.reparse_start, window.reported_replaced_end),
            reparsed_range: TextRange::new(window.reparse_start, window.max_inspected_end),
            reused_prefix_blocks,
            reused_suffix_blocks,
            defs_changed,
        }
    }

    /// Materializes a complete [`SyntaxTree`] covering the entire document,
    /// assembling consecutive compatible `ListItem` leaves into full
    /// `BlockKind::List` nodes and populating inline caches lazily on demand.
    ///
    /// # Panics
    ///
    /// Panics if `source.byte_len() != self.doc_len()`.
    #[track_caller]
    pub fn tree<S: TextSource + ?Sized>(
        &self,
        source: &S,
    ) -> SyntaxTree {
        assert_eq!(
            source.byte_len(),
            self.doc_len,
            "source byte_len ({}) does not match parser doc_len ({})",
            source.byte_len(),
            self.doc_len
        );
        let ctx = self.materialize_ctx();
        let mut blocks = Vec::with_capacity(self.block_count());

        struct FullListBuilder {
            kind: ListKind,
            family: ListFamily,
            start: usize,
            end: usize,
            tight: bool,
            all_after_first_are_one: bool,
            prev_ended_with_blank: bool,
            saw_blank_since_prev: bool,
            items: Vec<ListItem>,
        }
        let flush_list = |open: &mut Option<FullListBuilder>, out: &mut Vec<Block>| {
            if let Some(list) = open.take() {
                let auto_numbered = matches!(
                    list.kind,
                    ListKind::Ordered { start, .. }
                        if crate::block::line_chain::ordered_list_uses_auto_number(
                            start,
                            list.items.len(),
                            || list.all_after_first_are_one,
                        )
                );
                out.push(Block {
                    range: TextRange::new(list.start, list.end.max(list.start)),
                    kind: BlockKind::List {
                        kind: list.kind,
                        tight: list.tight,
                        auto_numbered,
                        items: list.items,
                    },
                });
            }
        };

        let mut open_list: Option<FullListBuilder> = None;
        for (_, prefix, chunk) in self.chunks.iter_range(0..self.chunks.len()) {
            match chunk {
                Chunk::Block(block_chunk) => {
                    flush_list(&mut open_list, &mut blocks);
                    GreenChunk::materialize_into(
                        &block_chunk.green,
                        source,
                        prefix.byte_len,
                        ctx,
                        None,
                        &mut blocks,
                    );
                }
                Chunk::ListItem(item_chunk) => {
                    let family = item_chunk.family();
                    let item =
                        GreenListItem::materialize(&item_chunk.green, source, prefix.byte_len, ctx);
                    if let Some(open) = open_list.as_mut()
                        && open.family == family
                    {
                        if open.prev_ended_with_blank
                            || open.saw_blank_since_prev
                            || item_chunk.has_internal_blank
                        {
                            open.tight = false;
                        }
                        if !matches!(item_chunk.list_kind, ListKind::Ordered { start: 1, .. }) {
                            open.all_after_first_are_one = false;
                        }
                        open.prev_ended_with_blank = item_chunk.ended_with_internal_trailing_blank;
                        open.saw_blank_since_prev = false;
                        open.end = item.range.end();
                        open.items.push(item);
                    } else {
                        flush_list(&mut open_list, &mut blocks);
                        let start = item.range.start();
                        let end = item.range.end();
                        open_list = Some(FullListBuilder {
                            kind: item_chunk.list_kind,
                            family,
                            start,
                            end,
                            tight: !item_chunk.has_internal_blank,
                            all_after_first_are_one: true,
                            prev_ended_with_blank: item_chunk.ended_with_internal_trailing_blank,
                            saw_blank_since_prev: false,
                            items: vec![item],
                        });
                    }
                }
                Chunk::Blank(b) => {
                    if let Some(open) = open_list.as_mut()
                        && b.kind.ends_with_line_end()
                    {
                        open.saw_blank_since_prev = true;
                    }
                }
            }
        }
        flush_list(&mut open_list, &mut blocks);

        SyntaxTree {
            range: TextRange::new(0, self.doc_len),
            blocks,
            link_defs: self.link_defs(),
            footnote_defs: self.footnote_defs_arc(),
        }
    }

    /// Materializes a windowed [`SyntaxTree`] containing only the top-level
    /// blocks (and, for top-level lists, only the list items) whose source
    /// ranges overlap `range`, along with the document-wide link and footnote
    /// definitions.
    ///
    /// When a top-level list extends beyond `range`, the returned
    /// `BlockKind::List` contains only the overlapping items, its `tight` flag
    /// reflects the entire enclosing list, its `Block::range` spans the
    /// returned items, and `ListKind::Ordered::start` is adjusted to the
    /// rendered number of the first returned item.
    ///
    /// Callers that only need the resolved blocks inside `range` (such as
    /// viewport rendering after an edit) should prefer
    /// [`Self::blocks_in_range`], which stays `O(log N + visible)` without
    /// materializing absolute byte ranges for shifted document-wide link
    /// definitions.
    ///
    /// # Panics
    ///
    /// Panics if `source.byte_len() != self.doc_len()` or if
    /// `range.end() > self.doc_len()`.
    #[track_caller]
    pub fn tree_in_range<S: TextSource + ?Sized>(
        &self,
        source: &S,
        range: TextRange,
    ) -> SyntaxTree {
        let blocks = self.blocks_in_range(source, range);
        SyntaxTree {
            range,
            blocks,
            link_defs: self.link_defs(),
            footnote_defs: self.footnote_defs_arc(),
        }
    }

    /// Materializes only the top-level [`Block`]s (and, for top-level lists,
    /// only the overlapping [`ListItem`]s) whose source ranges overlap `range`,
    /// populating and caching per-block and per-item inlines lazily on demand
    /// without materializing the document-wide absolute `link_defs` map.
    ///
    /// For partially visible top-level lists, `tight` reflects the entire
    /// enclosing list and `ListKind::Ordered::start` is shifted to the
    /// document-order number of the first returned item, so viewport rendering
    /// stays `O(log N + visible)` even inside a 100,000-item list.
    ///
    /// # Panics
    ///
    /// Panics if `source.byte_len() != self.doc_len()` or if
    /// `range.end() > self.doc_len()`.
    #[track_caller]
    pub fn blocks_in_range<S: TextSource + ?Sized>(
        &self,
        source: &S,
        range: TextRange,
    ) -> Vec<Block> {
        assert_eq!(
            source.byte_len(),
            self.doc_len,
            "source byte_len ({}) does not match parser doc_len ({})",
            source.byte_len(),
            self.doc_len
        );
        assert!(
            range.end() <= self.doc_len,
            "query range end ({}) exceeds document length ({})",
            range.end(),
            self.doc_len
        );

        if range.is_empty() || self.chunks.is_empty() {
            return Vec::new();
        }

        let ctx = self.materialize_ctx();
        let (first, _) = self.chunks.partition_point(|s| s.byte_len <= range.start());
        self.query_chunks(
            first,
            range.end(),
            false,
            StructureFilter::Overlaps(range),
            |green, start, out| {
                GreenChunk::materialize_into(green, source, start, ctx, Some(range), out);
            },
            |green, start| GreenListItem::materialize(green, source, start, ctx),
        )
    }

    /// Materializes Phase-1 top-level [`Block`]s (and overlapping top-level
    /// [`ListItem`]s) whose source ranges overlap `range` without reading
    /// source text or running inline parsing.
    ///
    /// Inline vectors on returned paragraphs, headings, and table cells remain
    /// empty. Use [`Self::blocks_in_range`] when parsed inlines are needed.
    ///
    /// # Panics
    ///
    /// Panics if `range.end() > self.doc_len()`.
    #[track_caller]
    pub fn block_structure_in_range(
        &self,
        range: TextRange,
    ) -> Vec<Block> {
        assert!(
            range.end() <= self.doc_len,
            "query range end ({}) exceeds document length ({})",
            range.end(),
            self.doc_len
        );
        if range.is_empty() || self.chunks.is_empty() {
            return Vec::new();
        }
        let (first, _) = self.chunks.partition_point(|s| s.byte_len <= range.start());
        let filter = StructureFilter::Overlaps(range);
        self.query_chunks(
            first,
            range.end(),
            false,
            filter,
            |green, start, out| green.materialize_structure_into(start, filter, out),
            |green, start| green.materialize_structure(start),
        )
    }

    /// Materializes Phase-1 top-level [`Block`]s (and top-level [`ListItem`]s)
    /// touching `offset` (`block.range.start() <= offset <= block.range.end()`)
    /// without reading source text or running inline parsing.
    ///
    /// When `offset` falls in a blank line or leading indentation between two
    /// items of the same top-level list, the returned [`BlockKind::List`]
    /// carries the full enclosing list's `range`, `kind`, and `tight` flag with
    /// an empty `items` list because no individual item touches `offset`.
    ///
    /// # Panics
    ///
    /// Panics if `offset > self.doc_len()`.
    #[track_caller]
    pub fn block_structure_at(
        &self,
        offset: usize,
    ) -> Vec<Block> {
        assert!(
            offset <= self.doc_len,
            "query offset ({offset}) exceeds document length ({})",
            self.doc_len
        );
        if self.chunks.is_empty() {
            return Vec::new();
        }
        let (first, _) = self.chunks.partition_point(|s| s.byte_len < offset);
        let filter = StructureFilter::Touches(offset);
        let mut blocks = self.query_chunks(
            first,
            offset,
            true,
            filter,
            |green, start, out| green.materialize_structure_into(start, filter, out),
            |green, start| green.materialize_structure(start),
        );
        if blocks.is_empty() {
            let (at_idx, _) = self.chunks.partition_point(|s| s.byte_len <= offset);
            if let Some((next_idx, _, chunk)) = self.chunks.find_first_from(
                at_idx,
                |s| s.non_list_block_count > 0 || s.list_item_count > 0,
                |c| !matches!(c, Chunk::Blank(_)),
            ) && chunk.is_list_item()
                && let Some(info) = self.list_run_info(next_idx)
                && info.list_range.start() <= offset
                && offset <= info.list_range.end()
            {
                blocks.push(Block {
                    range: info.list_range,
                    kind: BlockKind::List {
                        kind: info.list_kind,
                        tight: info.tight,
                        auto_numbered: info.auto_number.is_repeat_one(),
                        items: Vec::new(),
                    },
                });
            }
        }
        blocks
    }

    /// Resolves the active container chain, previous sibling list item,
    /// continuation prefixes, and indentation guides for `line` without running
    /// inline parsing or cloning AST subtrees.
    ///
    /// Chunk lookup is `O(log N + depth)` in document size `N`, plus a single
    /// pass over the queried line's leading indentation (unrelated blocks and
    /// long earlier opening lines are never rescanned).
    ///
    /// # Panics
    ///
    /// Panics if `line.end() > self.doc_len()`.
    #[track_caller]
    pub fn line_containers(
        &self,
        source: &(impl TextSource + ?Sized),
        line: TextRange,
    ) -> crate::block::LineContainerChain {
        assert!(
            line.end() <= self.doc_len,
            "query range end ({}) exceeds document length ({})",
            line.end(),
            self.doc_len
        );
        let line_start = line.start();
        let (chunk_idx, view) = self.chunk_view_at_line(line_start);
        let top_level_preceding = match (chunk_idx, view) {
            (
                Some(idx),
                crate::block::line_chain::BlockView::SingleListItem {
                    item, base_offset, ..
                },
            ) => {
                let marker_start = item.marker.start() + base_offset;
                if line_start <= marker_start && marker_start <= line.end() {
                    self.previous_top_level_list_item_info_at_chunk(idx)
                } else {
                    None
                }
            }
            _ => None,
        };
        crate::block::line_chain::resolve_line_container_chain(
            &source,
            view,
            line,
            self.options,
            top_level_preceding.as_ref(),
            || self.chunk_view_before_line(line_start),
        )
    }

    fn chunk_to_block_view<'a>(
        &'a self,
        idx: usize,
        chunk: &'a Chunk,
        base_offset: usize,
    ) -> crate::block::line_chain::BlockView<'a> {
        match chunk {
            Chunk::Block(block_chunk) => crate::block::line_chain::BlockView::Blocks {
                blocks: &block_chunk.green.blocks,
                base_offset,
            },
            Chunk::ListItem(item_chunk) => {
                let (kind, auto_number) = match self.list_run_info(idx) {
                    Some(info) => (info.list_kind, info.auto_number),
                    None => (
                        item_chunk.list_kind,
                        if matches!(item_chunk.list_kind, ListKind::Ordered { start: 1, .. }) {
                            crate::block::line_chain::OrderedAutoNumber::RepeatOne {
                                fallback_marker: None,
                            }
                        } else {
                            crate::block::line_chain::OrderedAutoNumber::Increment
                        },
                    ),
                };
                crate::block::line_chain::BlockView::SingleListItem {
                    kind,
                    item: &item_chunk.green.item,
                    base_offset,
                    auto_number,
                }
            }
            Chunk::Blank(_) => crate::block::line_chain::BlockView::Empty,
        }
    }

    fn chunk_view_at_line(
        &self,
        line_start: usize,
    ) -> (Option<usize>, crate::block::line_chain::BlockView<'_>) {
        if self.chunks.is_empty() || line_start >= self.doc_len {
            return (None, crate::block::line_chain::BlockView::Empty);
        }
        let (idx, prefix) = self.chunks.partition_point(|s| s.byte_len <= line_start);
        let Some(chunk) = self.chunks.get(idx) else {
            return (None, crate::block::line_chain::BlockView::Empty);
        };
        let view = self.chunk_to_block_view(idx, chunk, prefix.byte_len);
        let chunk_idx =
            (!matches!(view, crate::block::line_chain::BlockView::Empty)).then_some(idx);
        (chunk_idx, view)
    }

    fn chunk_view_before_line(
        &self,
        line_start: usize,
    ) -> crate::block::line_chain::BlockView<'_> {
        if self.chunks.is_empty() || line_start == 0 {
            return crate::block::line_chain::BlockView::Empty;
        }
        let (idx, prefix) = self.chunks.partition_point(|s| s.byte_len <= line_start);
        if let Some(chunk) = self.chunks.get(idx)
            && prefix.byte_len < line_start
        {
            let starts_before = match chunk {
                Chunk::Block(block_chunk) => block_chunk
                    .green
                    .blocks
                    .first()
                    .is_some_and(|b| b.range.start() + prefix.byte_len < line_start),
                Chunk::ListItem(item_chunk) => {
                    item_chunk.green.item.range.start() + prefix.byte_len < line_start
                }
                Chunk::Blank(_) => false,
            };
            if starts_before {
                return self.chunk_to_block_view(idx, chunk, prefix.byte_len);
            }
        }
        let Some((prev_idx, prev_prefix, prev_chunk)) = self.chunks.find_last_before(
            idx,
            |s| s.non_list_block_count > 0 || s.list_item_count > 0,
            |c| !matches!(c, Chunk::Blank(_)),
        ) else {
            return crate::block::line_chain::BlockView::Empty;
        };
        self.chunk_to_block_view(prev_idx, prev_chunk, prev_prefix.byte_len)
    }

    fn previous_top_level_list_item_info_at_chunk(
        &self,
        idx: usize,
    ) -> Option<crate::block::line_chain::TopLevelPrecedingItem> {
        let cur = self.chunks.get(idx)?.as_list_item()?;
        let fam = cur.family();
        let (prev_idx, prev_prefix, prev_chunk) = self.chunks.find_last_before(
            idx,
            |s| s.non_list_block_count > 0 || s.list_item_count > 0,
            |c| !matches!(c, Chunk::Blank(_)),
        )?;
        let prev = prev_chunk.as_list_item()?;
        let kind = self
            .list_run_info(prev_idx)
            .map_or(prev.list_kind, |info| info.list_kind);
        Some(crate::block::line_chain::TopLevelPrecedingItem {
            kind,
            head: prev.green.materialize_head(prev_prefix.byte_len),
            same_list: prev.family() == fam,
        })
    }

    fn query_chunks(
        &self,
        first: usize,
        stop_offset: usize,
        inclusive_stop: bool,
        filter: StructureFilter,
        mut materialize_block: impl FnMut(&Arc<GreenChunk>, usize, &mut Vec<Block>),
        mut materialize_item: impl FnMut(&Arc<GreenListItem>, usize) -> ListItem,
    ) -> Vec<Block> {
        struct WindowedListBuilder {
            first_vis_idx: usize,
            family: ListFamily,
            first_item_kind: ListKind,
            may_extend_left: bool,
            loose_in_window: bool,
            all_after_first_are_one: bool,
            last_item_ended_with_blank: bool,
            saw_line_end_blank_since_last_item: bool,
            start: usize,
            end: usize,
            items: Vec<ListItem>,
        }
        let flush_list = |open: &mut Option<WindowedListBuilder>,
                          terminated_in_window: bool,
                          out: &mut Vec<Block>| {
            if let Some(list) = open.take() {
                let (kind, tight, auto_numbered) = if !list.may_extend_left && terminated_in_window
                {
                    let auto_numbered = matches!(
                        list.first_item_kind,
                        ListKind::Ordered { start, .. }
                            if crate::block::line_chain::ordered_list_uses_auto_number(
                                start,
                                list.items.len(),
                                || list.all_after_first_are_one,
                            )
                    );
                    (list.first_item_kind, !list.loose_in_window, auto_numbered)
                } else {
                    let info = self
                        .list_run_info(list.first_vis_idx)
                        .expect("list item belongs to a list run");
                    let windowed_kind = match info.list_kind {
                        ListKind::Bullet { marker } => ListKind::Bullet { marker },
                        ListKind::Ordered { start, delimiter } => ListKind::Ordered {
                            start: start.saturating_add(info.item_index as u64),
                            delimiter,
                        },
                    };
                    (windowed_kind, info.tight, info.auto_number.is_repeat_one())
                };
                out.push(Block {
                    range: TextRange::new(list.start, list.end.max(list.start)),
                    kind: BlockKind::List {
                        kind,
                        tight,
                        auto_numbered,
                        items: list.items,
                    },
                });
            }
        };

        let mut blocks = Vec::new();
        let mut open_list: Option<WindowedListBuilder> = None;
        let mut seen_structural_boundary = false;
        let mut prev_list_family: Option<ListFamily> = None;

        for (idx, prefix, chunk) in self.chunks.iter_range(first..self.chunks.len()) {
            let past_end = if inclusive_stop {
                prefix.byte_len > stop_offset
            } else {
                prefix.byte_len >= stop_offset
            };
            if past_end {
                break;
            }
            match chunk {
                Chunk::Block(block_chunk) => {
                    flush_list(&mut open_list, true, &mut blocks);
                    seen_structural_boundary = true;
                    prev_list_family = None;
                    materialize_block(&block_chunk.green, prefix.byte_len, &mut blocks);
                }
                Chunk::ListItem(item_chunk) => {
                    let fam = item_chunk.family();
                    let abs_range = item_chunk.green.item.range.offset_by(prefix.byte_len);
                    if !filter.matches(abs_range) {
                        if let Some(open) = open_list.as_ref()
                            && open.family != fam
                        {
                            flush_list(&mut open_list, true, &mut blocks);
                            seen_structural_boundary = true;
                        } else if prev_list_family.is_some_and(|prev| prev != fam) {
                            seen_structural_boundary = true;
                        }
                        prev_list_family = Some(fam);
                        continue;
                    }
                    let item = materialize_item(&item_chunk.green, prefix.byte_len);
                    if let Some(open) = open_list.as_mut()
                        && open.family == fam
                    {
                        if open.last_item_ended_with_blank
                            || open.saw_line_end_blank_since_last_item
                            || item_chunk.has_internal_blank
                        {
                            open.loose_in_window = true;
                        }
                        if !matches!(item_chunk.list_kind, ListKind::Ordered { start: 1, .. }) {
                            open.all_after_first_are_one = false;
                        }
                        open.last_item_ended_with_blank =
                            item_chunk.ended_with_internal_trailing_blank;
                        open.saw_line_end_blank_since_last_item = false;
                        open.end = item.range.end();
                        open.items.push(item);
                    } else {
                        flush_list(&mut open_list, true, &mut blocks);
                        if prev_list_family.is_some_and(|prev| prev != fam) {
                            seen_structural_boundary = true;
                        }
                        let may_extend_left = !seen_structural_boundary && idx > 0;
                        let start = item.range.start();
                        let end = item.range.end();
                        open_list = Some(WindowedListBuilder {
                            first_vis_idx: idx,
                            family: fam,
                            first_item_kind: item_chunk.list_kind,
                            may_extend_left,
                            loose_in_window: item_chunk.has_internal_blank,
                            all_after_first_are_one: true,
                            last_item_ended_with_blank: item_chunk
                                .ended_with_internal_trailing_blank,
                            saw_line_end_blank_since_last_item: false,
                            start,
                            end,
                            items: vec![item],
                        });
                    }
                    prev_list_family = Some(fam);
                }
                Chunk::Blank(blank) => {
                    if blank.kind.ends_with_line_end()
                        && let Some(open) = open_list.as_mut()
                    {
                        open.saw_line_end_blank_since_last_item = true;
                    }
                }
            }
        }
        flush_list(&mut open_list, false, &mut blocks);
        blocks
    }

    /// Computes enclosing list metadata (`list_kind`, `tight`, 0-based
    /// `item_index`, and full `list_range`) for the `Chunk::ListItem` at `idx`
    /// in `O(log N)`.
    fn list_run_info(
        &self,
        idx: usize,
    ) -> Option<ListRunInfo> {
        let item = self.chunks.get(idx)?.as_list_item()?;
        let fam = item.family();
        let other_mask = !fam.bit();
        let breaks_run_summary =
            |s: ChunkSummary| s.non_list_block_count > 0 || (s.list_family_mask & other_mask) != 0;
        let breaks_run_chunk = |c: &Chunk| match c {
            Chunk::Block(_) => true,
            Chunk::ListItem(it) => it.family() != fam,
            Chunk::Blank(_) => false,
        };

        let left_bound = self
            .chunks
            .find_last_before(idx, breaks_run_summary, breaks_run_chunk)
            .map_or(0, |(i, _, _)| i + 1);
        let (run_start, first_prefix, first_chunk) = self.chunks.find_first_from(
            left_bound,
            |s| s.list_item_count > 0,
            Chunk::is_list_item,
        )?;
        let first_item = first_chunk.as_list_item()?;

        let right_bound = self
            .chunks
            .find_first_from(idx + 1, breaks_run_summary, breaks_run_chunk)
            .map_or(self.chunks.len(), |(i, _, _)| i);
        let (last_item_idx, last_prefix, last_chunk) = self.chunks.find_last_before(
            right_bound,
            |s| s.list_item_count > 0,
            Chunk::is_list_item,
        )?;
        let last_item = last_chunk.as_list_item()?;

        let full_run = self.chunks.summary_of_range(run_start..last_item_idx + 1);
        let before_last = self.chunks.summary_of_range(run_start..last_item_idx);
        let loose = full_run.any_item_internal_blank
            || before_last.any_item_ended_with_blank
            || before_last.has_line_end_blank;
        let item_index = self.chunks.summary_of_range(run_start..idx).list_item_count;
        let start = first_prefix.byte_len + first_item.green.item.range.start();
        let end = last_prefix.byte_len + last_item.green.item.range.end();
        let auto_number = match first_item.list_kind {
            ListKind::Bullet { .. } => crate::block::line_chain::OrderedAutoNumber::Increment,
            ListKind::Ordered { start, .. } => {
                let uses_auto_number = crate::block::line_chain::ordered_list_uses_auto_number(
                    start,
                    full_run.list_item_count,
                    || {
                        !self
                            .chunks
                            .summary_of_range(run_start + 1..last_item_idx + 1)
                            .any_item_not_numbered_one
                    },
                );
                if !uses_auto_number {
                    crate::block::line_chain::OrderedAutoNumber::Increment
                } else {
                    let fallback_marker = if item_index == 0 && start != 1 {
                        self.chunks
                            .find_first_from(
                                run_start + 1,
                                |s| s.list_item_count > 0,
                                Chunk::is_list_item,
                            )
                            .and_then(|(_, second_prefix, second_chunk)| {
                                second_chunk.as_list_item().map(|second| {
                                    second.green.item.marker.offset_by(second_prefix.byte_len)
                                })
                            })
                    } else {
                        None
                    };
                    crate::block::line_chain::OrderedAutoNumber::RepeatOne { fallback_marker }
                }
            }
        };

        Some(ListRunInfo {
            list_kind: first_item.list_kind,
            tight: !loose,
            item_index,
            list_range: TextRange::new(start, end.max(start)),
            auto_number,
        })
    }

    /// Handles pure-whitespace edits wholly within `BlankChunk` runs in
    /// `O(log N)` time without reading untouched bytes of `new_source`.
    fn try_apply_blank_chunk_edit<S: TextSource + ?Sized>(
        &mut self,
        edit: TextEdit,
        new_source: &S,
    ) -> Option<EditSummary> {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum BlankEditMode {
            Root,
            ClosingBlank,
            NonRootOpen,
            NonRootEofSpaces,
        }

        let old_start = edit.old_range.start();
        let old_end = edit.old_range.end();
        if self.chunks.is_empty()
            || self
                .unclosed_frontmatter
                .is_some_and(|fm| fm.touches_watch_range(old_start))
        {
            return None;
        }

        let mut lo = if old_start == self.doc_len {
            self.chunks.len() - 1
        } else {
            let (idx, prefix) = self.chunks.partition_point(|s| s.byte_len <= old_start);
            if old_start == old_end
                && old_start == prefix.byte_len
                && idx > 0
                && self.chunks.get(idx).copied_blank().is_none()
                && self.chunks.get(idx - 1).copied_blank().is_some()
            {
                idx - 1
            } else {
                idx
            }
        };

        let (lo_prefix, lo_chunk) = self.chunks.get_with_prefix(lo)?;
        let lo_blank = lo_chunk.as_blank()?;
        let lo_start = lo_prefix.byte_len;
        let lo_end = lo_start + lo_blank.byte_len;
        let mut hi = if old_end <= lo_end {
            lo
        } else {
            self.chunks.partition_point(|s| s.byte_len < old_end).0
        };
        if hi >= self.chunks.len() || self.chunks.summary_of_range(lo..hi + 1).has_structural() {
            return None;
        }

        let incoming = lo_prefix.outgoing_root_state();
        let protects_frontmatter_second_line = lo > 0
            && lo_prefix.structural_chunk_count() == 1
            && incoming != RootState::AtRoot
            && self.chunks.get(0).is_some_and(Chunk::can_open_frontmatter);

        let mode = match incoming {
            RootState::AtRoot => BlankEditMode::Root,
            RootState::Closing => {
                if protects_frontmatter_second_line {
                    return None;
                }
                BlankEditMode::ClosingBlank
            }
            RootState::NonRoot => {
                if protects_frontmatter_second_line {
                    return None;
                }
                let prev_behavior = self
                    .chunks
                    .find_last_before(lo, ChunkSummary::has_structural, Chunk::is_structural)
                    .and_then(|(_, _, c)| c.blank_line_behavior());
                match prev_behavior {
                    Some(BlankLineBehavior::StaysOpen) => BlankEditMode::NonRootOpen,
                    _ if lo == hi
                        && hi + 1 == self.chunks.len()
                        && lo_blank.kind == BlankKind::Spaces =>
                    {
                        BlankEditMode::NonRootEofSpaces
                    }
                    _ => return None,
                }
            }
        };

        // For pure appends at EOF after a clean LF boundary or a short run of
        // root-started trailing spaces, let the normal reparse path slice
        // `edited` once without risking a double-slice when `edited` contains
        // non-whitespace.
        let lo_ended_clean = lo_blank.kind.ends_with_line_end()
            && matches!(incoming, RootState::AtRoot | RootState::Closing);
        if matches!(mode, BlankEditMode::Root | BlankEditMode::ClosingBlank)
            && old_start == self.doc_len
            && edit.new_len > 0
            && ((lo_ended_clean && lo_blank.kind.ended_with_lf())
                || (incoming == RootState::AtRoot
                    && lo_blank.kind == BlankKind::Spaces
                    && lo_blank.byte_len <= 8))
        {
            return None;
        }

        let new_end = old_start + edit.new_len;
        let edited = if edit.new_len == 0 {
            std::borrow::Cow::Borrowed("")
        } else {
            new_source.slice_range(TextRange::new(old_start, new_end))
        };
        if mode == BlankEditMode::NonRootEofSpaces {
            if !edited.bytes().all(|b| matches!(b, b' ' | b'\t')) {
                return None;
            }
        } else if !edited
            .bytes()
            .all(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
        {
            return None;
        }

        let (hi_prefix, hi_chunk) = self.chunks.get_with_prefix(hi)?;
        let hi_blank = hi_chunk.as_blank()?;
        let hi_start = hi_prefix.byte_len;

        let mut replacement: Vec<BlankChunk> = Vec::new();
        push_blank_prefix(&mut replacement, lo_blank, old_start - lo_start);
        push_blank_chunks_from_str(&mut replacement, &edited);
        push_blank_suffix(&mut replacement, hi_blank, old_end - hi_start);

        let first_is_lf = replacement
            .first()
            .map(|b| b.kind.starts_with_lf())
            .or_else(|| self.chunks.get(hi + 1).map(Chunk::starts_with_lf))
            .unwrap_or(false);
        if lo > 0 && first_is_lf {
            let prev = self.chunks.get(lo - 1)?;
            if prev.ends_with_cr() {
                if mode == BlankEditMode::NonRootEofSpaces {
                    return None;
                }
                let prev_blank = prev.as_blank()?;
                let mut merged = Vec::with_capacity(replacement.len() + 2);
                push_coalesced_blank(&mut merged, prev_blank);
                for b in replacement {
                    push_coalesced_blank(&mut merged, b);
                }
                replacement = merged;
                lo -= 1;
            }
        }

        if let Some(next) = self.chunks.get(hi + 1) {
            let last_ends_cr = replacement
                .last()
                .map(|b| b.kind.ends_with_cr())
                .or_else(|| {
                    lo.checked_sub(1)
                        .and_then(|i| self.chunks.get(i))
                        .map(Chunk::ends_with_cr)
                })
                .unwrap_or(false);
            if next.starts_with_lf() && last_ends_cr {
                if mode == BlankEditMode::NonRootEofSpaces {
                    return None;
                }
                let next_blank = next.as_blank()?;
                push_coalesced_blank(&mut replacement, next_blank);
                hi += 1;
            }
        }

        if let Some(next) = self.chunks.get(hi + 1) {
            if mode == BlankEditMode::NonRootEofSpaces {
                return None;
            }
            if next.is_structural() {
                let boundary_ok = if let Some(last_b) = replacement.last() {
                    last_b.kind.ends_with_line_end()
                } else if lo == 0 {
                    !next.can_open_frontmatter()
                } else {
                    match mode {
                        BlankEditMode::Root => self.chunk_ended_cleanly_at_root(lo - 1),
                        BlankEditMode::ClosingBlank => false,
                        BlankEditMode::NonRootOpen => self
                            .chunks
                            .get(lo - 1)
                            .and_then(Chunk::as_blank)
                            .is_some_and(|b| b.kind.ends_with_line_end()),
                        BlankEditMode::NonRootEofSpaces => false,
                    }
                };
                if !boundary_ok {
                    return None;
                }
            }
        }

        let delta = edit.delta();
        let reused_prefix_blocks = self.chunks.summary_of_range(0..lo).top_level_block_count;
        let reused_suffix_blocks = self
            .chunks
            .summary_of_range(hi + 1..self.chunks.len())
            .top_level_block_count;
        let old_suffix_start = self.chunk_start(hi + 1);
        let shifted_winning_link_def =
            delta != 0 && self.cached_winning_link_defs_overlap_suffix(old_suffix_start);

        let new_chunks: Vec<Chunk> = replacement.into_iter().map(Chunk::Blank).collect();
        let _ = self.splice_and_coalesce(lo..hi + 1, new_chunks);
        self.doc_len = new_source.byte_len();
        if lo == 0 {
            self.unclosed_frontmatter = None;
        }
        if shifted_winning_link_def {
            self.mark_abs_link_defs_stale();
        }

        Some(EditSummary {
            replaced_range: TextRange::new(old_start, new_end),
            reparsed_range: TextRange::new(old_start, new_end),
            reused_prefix_blocks,
            reused_suffix_blocks,
            defs_changed: false,
        })
    }

    /// Splits homogeneous line-ending `BlankChunk`s straddling `old_start` or
    /// `old_end` in `O(log N)` with zero source reads, isolates any preceding
    /// standalone `'\r'` byte, and isolates up to two leading line-ending
    /// units from the first untouched root/closing blank run immediately after
    /// the edited chunk so edits near long root blank runs stop locally.
    /// Returns the old-tree chunk index of that split blank tail (if any) so
    /// `apply_edit` can re-coalesce unconsumed pieces.
    fn prepare_homogeneous_blank_splits(
        &mut self,
        old_start: usize,
        old_end: usize,
    ) -> Option<usize> {
        if self.chunks.is_empty() {
            return None;
        }
        // Split at `old_end` first when `old_end > old_start` so `old_start`'s
        // chunk index does not shift.
        if old_end > old_start && old_end < self.doc_len {
            let (idx, prefix) = self.chunks.partition_point(|s| s.byte_len <= old_end);
            if let Some(blank) = self.chunks.get(idx).and_then(Chunk::as_line_end_blank) {
                let rel = old_end - prefix.byte_len;
                if rel > 0 && rel < blank.byte_len {
                    let mut out: Vec<BlankChunk> = Vec::with_capacity(4);
                    push_blank_prefix(&mut out, blank, rel);
                    let mut right: Vec<BlankChunk> = Vec::with_capacity(2);
                    push_blank_suffix(&mut right, blank, rel);
                    let mut chunks: Vec<Chunk> = Vec::with_capacity(out.len() + right.len());
                    chunks.extend(out.into_iter().map(Chunk::Blank));
                    chunks.extend(right.into_iter().map(Chunk::Blank));
                    self.chunks.splice_discard(idx..idx + 1, chunks);
                }
            }
        }

        // Split at `old_start` and isolate the final `'\r'` byte of any
        // preceding homogeneous `CarriageReturns` chunk.
        if old_start < self.doc_len {
            let (idx, prefix) = self.chunks.partition_point(|s| s.byte_len <= old_start);
            let rel = old_start - prefix.byte_len;
            if rel > 0 {
                if let Some(blank) = self.chunks.get(idx).and_then(Chunk::as_line_end_blank)
                    && rel < blank.byte_len
                {
                    let mut left: Vec<BlankChunk> = Vec::with_capacity(3);
                    push_blank_prefix(&mut left, blank, rel);
                    let mut out: Vec<Chunk> = Vec::with_capacity(5);
                    if let Some(last_left) = left.pop() {
                        for b in left {
                            out.push(Chunk::Blank(b));
                        }
                        if last_left.kind == BlankKind::CarriageReturns && last_left.byte_len > 1 {
                            out.push(Chunk::Blank(BlankChunk {
                                byte_len: last_left.byte_len - 1,
                                ..last_left
                            }));
                            out.push(Chunk::Blank(BlankChunk {
                                byte_len: 1,
                                ..last_left
                            }));
                        } else {
                            out.push(Chunk::Blank(last_left));
                        }
                    }
                    let mut right: Vec<BlankChunk> = Vec::with_capacity(2);
                    push_blank_suffix(&mut right, blank, rel);
                    for b in right {
                        out.push(Chunk::Blank(b));
                    }
                    self.chunks.splice_discard(idx..idx + 1, out);
                }
            } else if idx > 0 {
                self.isolate_trailing_cr_chunk(idx - 1);
            }
        } else {
            let last_idx = self.chunks.len() - 1;
            self.isolate_trailing_cr_chunk(last_idx);
        }

        // Isolate up to two leading line-ending units off the first untouched
        // root/closing blank run immediately after `old_end` (advancing past a
        // structural chunk touched at its start or middle, and skipping at most
        // one leading `Spaces` chunk on that line) so edits that turn a block
        // or blank into a paragraph resynchronize within 2 line endings.
        if old_end < self.doc_len {
            let (mut idx, _) = self.chunks.partition_point(|s| s.byte_len <= old_end);
            if let Some((p, c)) = self.chunks.get_with_prefix(idx)
                && (p.byte_len < old_end || c.is_structural())
            {
                idx += 1;
            }
            if let Some(Chunk::Blank(b)) = self.chunks.get(idx)
                && b.kind == BlankKind::Spaces
            {
                idx += 1;
            }
            if let Some((prefix, chunk)) = self.chunks.get_with_prefix(idx)
                && let Some(blank) = chunk.as_line_end_blank()
                && matches!(
                    prefix.outgoing_root_state(),
                    RootState::AtRoot | RootState::Closing
                )
            {
                let unit = unit_len(blank.kind);
                if blank.byte_len > unit {
                    let mut pieces: Vec<Chunk> = Vec::with_capacity(3);
                    pieces.push(Chunk::Blank(BlankChunk {
                        byte_len: unit,
                        kind: blank.kind,
                    }));
                    let mut rem = blank.byte_len - unit;
                    if rem > unit {
                        pieces.push(Chunk::Blank(BlankChunk {
                            byte_len: unit,
                            kind: blank.kind,
                        }));
                        rem -= unit;
                    }
                    pieces.push(Chunk::Blank(BlankChunk {
                        byte_len: rem,
                        kind: blank.kind,
                    }));
                    self.chunks.splice_discard(idx..idx + 1, pieces);
                    return Some(idx);
                }
            }
        }
        None
    }

    fn isolate_trailing_cr_chunk(
        &mut self,
        idx: usize,
    ) {
        if let Some(blank) = self.chunks.get(idx).and_then(Chunk::as_line_end_blank)
            && blank.kind == BlankKind::CarriageReturns
            && blank.byte_len > 1
        {
            let pieces = [
                Chunk::Blank(BlankChunk {
                    byte_len: blank.byte_len - 1,
                    ..blank
                }),
                Chunk::Blank(BlankChunk {
                    byte_len: 1,
                    ..blank
                }),
            ];
            self.chunks.splice_discard(idx..idx + 1, pieces);
        }
    }

    /// Splices `new_chunks` into `range`, drops the removed subtree directly,
    /// and coalesces any adjacent compatible `BlankChunk`s at the splice
    /// boundaries. Returns the final spliced chunk index range `start..end`.
    fn splice_and_coalesce(
        &mut self,
        range: std::ops::Range<usize>,
        new_chunks: Vec<Chunk>,
    ) -> (usize, usize) {
        let mut start = range.start;
        let mut end = range.end;
        let mut merged: Vec<Chunk> = Vec::with_capacity(new_chunks.len() + 2);

        if start > 0
            && let Some(prev_b) = self.chunks.get(start - 1).copied_blank()
        {
            let first_blanks_match = match new_chunks.first() {
                Some(Chunk::Blank(b)) => can_coalesce_blanks(prev_b, *b),
                None => self
                    .chunks
                    .get(end)
                    .copied_blank()
                    .is_some_and(|b| can_coalesce_blanks(prev_b, b)),
                _ => false,
            };
            if first_blanks_match {
                start -= 1;
                merged.push(Chunk::Blank(prev_b));
            }
        }

        for chunk in new_chunks {
            push_coalesced_chunk(&mut merged, chunk);
        }

        if end < self.chunks.len()
            && let Some(next_b) = self.chunks.get(end).copied_blank()
            && let Some(last_b) = merged.last().copied_blank()
            && can_coalesce_blanks(last_b, next_b)
        {
            end += 1;
            push_coalesced_chunk(&mut merged, Chunk::Blank(next_b));
        }

        let merged_len = merged.len();
        self.chunks.splice_discard(start..end, merged);
        (start, start + merged_len)
    }

    /// Recombines any adjacent coalescible blank chunks in the small
    /// neighborhood around `pivot` (e.g. isolated split units that did not end
    /// up consumed by the reparse window).
    fn coalesce_blanks_near(
        &mut self,
        pivot: usize,
    ) {
        let len = self.chunks.len();
        if len < 2 {
            return;
        }
        let lo = pivot.saturating_sub(3);
        let hi = (pivot + 4).min(len);
        if hi - lo < 2 {
            return;
        }
        let mut merged: Vec<Chunk> = Vec::with_capacity(hi - lo);
        for (_, _, chunk) in self.chunks.iter_range(lo..hi) {
            push_coalesced_chunk(&mut merged, chunk.clone());
        }
        if merged.len() < hi - lo {
            self.chunks.splice_discard(lo..hi, merged);
        }
    }

    fn compute_reparse_window<S: TextSource + ?Sized>(
        &self,
        edit: TextEdit,
        new_source: &S,
    ) -> ReparseWindow {
        let force_from_zero = self
            .unclosed_frontmatter
            .is_some_and(|fm| fm.touches_watch_range(edit.old_range.start()));
        self.compute_reparse_window_from(edit, new_source, force_from_zero, 0)
    }

    fn compute_reparse_window_from<S: TextSource + ?Sized>(
        &self,
        edit: TextEdit,
        new_source: &S,
        force_from_zero: bool,
        prior_inspected_end: usize,
    ) -> ReparseWindow {
        let delta = edit.delta();
        let new_doc_len = new_source.byte_len();
        let old_start = edit.old_range.start();
        let old_end = edit.old_range.end();

        let start = if force_from_zero {
            ReparseStart {
                start_idx: 0,
                reparse_start: 0,
                max_inspected_end: 0,
            }
        } else {
            self.find_reparse_start(old_start, new_source)
        };
        let start_idx = start.start_idx;
        let reparse_start = start.reparse_start;

        // Chunk 0 can be reused as a suffix when editing before its start as
        // long as it was not parsed as leading frontmatter (which is only valid
        // at byte 0).
        let chunk_zero_reusable = self.chunks.get(0).is_some_and(|c| !c.is_frontmatter());
        let min_suffix = if chunk_zero_reusable {
            start_idx
        } else {
            start_idx.max(1)
        };
        let first_eligible_suffix = if old_end == 0 {
            0
        } else {
            self.chunks.partition_point(|s| s.byte_len < old_end).0 + 1
        }
        .max(min_suffix);

        let mut prev_checked_end = first_eligible_suffix.min(self.chunks.len());
        let mut end_idx = self.next_suffix_boundary(prev_checked_end, chunk_zero_reusable);
        let mut max_inspected_end = reparse_start
            .max(start.max_inspected_end)
            .max(prior_inspected_end);

        loop {
            let at_eof = end_idx >= self.chunks.len();
            let slice_end = if at_eof {
                new_doc_len
            } else {
                self.chunk_start(end_idx)
                    .checked_add_signed(delta)
                    .expect("shifted suffix start underflow")
            };
            max_inspected_end = max_inspected_end.max(slice_end);

            let slice = new_source.slice_range(TextRange::new(reparse_start, slice_end));
            let lines = split_lines(&slice);

            // If an unclosed frontmatter opener sits at line 0 and this local
            // edit created a complete closing fence line for it, reparse from
            // byte 0 so the frontmatter block closes cleanly.
            if reparse_start > 0
                && let Some(fm) = self.unclosed_frontmatter
                && has_complete_frontmatter_close_line(&slice, &lines, fm.kind, at_eof)
            {
                return self.compute_reparse_window_from(edit, new_source, true, max_inspected_end);
            }

            let output = parse_blocks_from_lines_with_status(
                &slice,
                &lines,
                self.options,
                reparse_start == 0,
            );

            let resync_floor = match (self.unclosed_frontmatter, output.unclosed_frontmatter) {
                (_, None) => Some((0usize, 0usize)),
                (Some(prev), Some(curr)) if prev.kind == curr.kind && lines.len() >= 2 => {
                    Some((1usize, curr.watch_end))
                }
                _ => None,
            };

            let resync = if let Some((min_chunk, min_rel)) = resync_floor {
                self.find_resync_point(
                    start_idx,
                    reparse_start,
                    old_end,
                    slice_end,
                    delta,
                    chunk_zero_reusable,
                    prev_checked_end,
                    end_idx,
                    min_chunk,
                    min_rel,
                    &slice,
                    &output,
                )
            } else if at_eof && output.unclosed_frontmatter.is_some() {
                // Reaching EOF confirmed that the newly introduced frontmatter
                // opener never closes, so revisit all eligible suffix
                // boundaries from the start to retain unchanged suffix caches.
                self.find_resync_point(
                    start_idx,
                    reparse_start,
                    old_end,
                    slice_end,
                    delta,
                    chunk_zero_reusable,
                    first_eligible_suffix.min(self.chunks.len()),
                    end_idx,
                    0,
                    0,
                    &slice,
                    &output,
                )
            } else {
                None
            };

            if let Some(resync) = resync {
                let sub_slice = &slice[..resync.rel_offset];
                let sub_line_count = lines.partition_point(|l| l.full.start() < resync.rel_offset);
                let prefix_blocks = take_blocks_before_resync(output.doc.blocks, resync.rel_offset);
                let new_chunks = build_chunks(
                    sub_slice,
                    &lines[..sub_line_count],
                    prefix_blocks,
                    &output.root_clean_offsets,
                    &output.top_list_item_meta,
                    self.options,
                    false,
                );
                return ReparseWindow {
                    start_idx,
                    final_end_idx: resync.chunk_idx,
                    reparse_start,
                    reported_replaced_end: resync.abs_offset,
                    max_inspected_end,
                    new_chunks,
                    unclosed_frontmatter: output.unclosed_frontmatter,
                };
            }

            if at_eof {
                let new_chunks = build_chunks(
                    &slice,
                    &lines,
                    output.doc.blocks,
                    &output.root_clean_offsets,
                    &output.top_list_item_meta,
                    self.options,
                    true,
                );
                return ReparseWindow {
                    start_idx,
                    final_end_idx: end_idx,
                    reparse_start,
                    reported_replaced_end: slice_end,
                    max_inspected_end,
                    new_chunks,
                    unclosed_frontmatter: output.unclosed_frontmatter,
                };
            }

            prev_checked_end = end_idx + 1;
            end_idx = self.advance_expansion_end(
                end_idx,
                reparse_start,
                slice_end,
                delta,
                chunk_zero_reusable,
            );
        }
    }

    fn find_reparse_start<S: TextSource + ?Sized>(
        &self,
        old_start: usize,
        new_source: &S,
    ) -> ReparseStart {
        if self.chunks.is_empty() {
            return ReparseStart {
                start_idx: 0,
                reparse_start: 0,
                max_inspected_end: 0,
            };
        }

        let touched = if old_start == self.doc_len {
            self.chunks.len()
        } else {
            self.chunks.partition_point(|s| s.byte_len <= old_start).0
        };
        if touched == 0 {
            return ReparseStart {
                start_idx: 0,
                reparse_start: 0,
                max_inspected_end: 0,
            };
        }

        let mut max_inspected = 0usize;
        let mut peeked_lf: Option<bool> = None;
        let mut replacement_starts_with_lf = |max_inspected: &mut usize| -> bool {
            if let Some(is_lf) = peeked_lf {
                return is_lf;
            }
            let is_lf = if let Some(first_byte) = new_source.byte_at(old_start) {
                *max_inspected = (*max_inspected).max(old_start + utf8_char_width(first_byte));
                first_byte == b'\n'
            } else {
                false
            };
            peeked_lf = Some(is_lf);
            is_lf
        };

        // 1. Latest clean root boundary before `touched` in O(log N). If it
        // sits right at `old_start` and ends with standalone `'\r'` while the
        // replacement starts with `'\n'`, step back once so `'\r'` + `'\n'`
        // merge into `"\r\n"` cleanly.
        let mut clean_start = (0usize, 0usize);
        let mut limit = touched;
        while let Some((clean_idx, prefix, chunk)) = self.chunks.find_last_with_prefix_before(
            limit,
            |p, s| s.has_clean_end_after(p),
            |p, c| c.ended_cleanly_at_root_after(p),
        ) {
            let boundary_offset = prefix.byte_len + chunk.byte_len();
            let boundary_safe = old_start > boundary_offset
                || (old_start == boundary_offset
                    && (chunk.ended_with_lf() || !replacement_starts_with_lf(&mut max_inspected)));
            if boundary_safe {
                clean_start = (clean_idx + 1, boundary_offset);
                break;
            }
            limit = clean_idx;
        }

        // 2. Check for a closer top-level `ListItem` whose opening marker
        // prefix lies strictly before `old_start` so edits inside or after a
        // large list reparse at most one list item rather than the whole list.
        let mut item_limit = touched.saturating_add(1).min(self.chunks.len());
        while let Some((item_idx, prefix, chunk)) =
            self.chunks
                .find_last_before(item_limit, |s| s.list_item_count > 0, Chunk::is_list_item)
        {
            if item_idx <= clean_start.0 {
                break;
            }
            let Some(item) = chunk.as_list_item() else {
                break;
            };
            let protects_fm_line1 =
                item_idx == 1 && self.chunks.get(0).is_some_and(Chunk::can_open_frontmatter);
            let preceded_by_open_paragraph = item_idx > 0
                && self
                    .chunks
                    .get(item_idx - 1)
                    .is_some_and(Chunk::ends_as_open_paragraph);
            let min_safe_offset = if preceded_by_open_paragraph {
                item.can_interrupt_paragraph
                    .then_some(item.paragraph_safe_opener_end)
            } else {
                Some(item.opener_end)
            };
            if !protects_fm_line1
                && let Some(req) = min_safe_offset
                && old_start >= prefix.byte_len + req
            {
                return ReparseStart {
                    start_idx: item_idx,
                    reparse_start: prefix.byte_len,
                    max_inspected_end: max_inspected,
                };
            }
            item_limit = item_idx;
        }

        ReparseStart {
            start_idx: clean_start.0,
            reparse_start: clean_start.1,
            max_inspected_end: max_inspected,
        }
    }

    fn chunk_ended_cleanly_at_root(
        &self,
        idx: usize,
    ) -> bool {
        self.chunks
            .get_with_prefix(idx)
            .is_some_and(|(prefix, chunk)| chunk.ended_cleanly_at_root_after(prefix))
    }

    #[allow(clippy::too_many_arguments)]
    fn find_resync_point(
        &self,
        start_idx: usize,
        reparse_start: usize,
        old_end: usize,
        slice_end: usize,
        delta: isize,
        chunk_zero_reusable: bool,
        prev_checked_end: usize,
        end_idx: usize,
        min_resync_chunk: usize,
        min_resync_rel: usize,
        slice: &str,
        output: &crate::block::BlockParseOutput,
    ) -> Option<ResyncPoint> {
        let len = self.chunks.len();
        if len == 0 {
            return None;
        }
        let lo = prev_checked_end.max(min_resync_chunk);
        let hi = end_idx.min(len - 1);
        if lo > hi {
            return None;
        }

        let mut prev_clean = if lo == 0 {
            chunk_zero_reusable
        } else {
            self.chunk_ended_cleanly_at_root(lo - 1)
        };

        for (cand, prefix, cand_chunk) in self.chunks.iter_range(lo..hi + 1) {
            let boundary_clean = prev_clean;
            prev_clean = cand_chunk.ended_cleanly_at_root_after(prefix);
            let cand_list_item = cand_chunk
                .as_list_item()
                .filter(|_| prefix.byte_len >= old_end);
            if !boundary_clean && cand_list_item.is_none() {
                continue;
            }
            let cand_abs = prefix
                .byte_len
                .checked_add_signed(delta)
                .expect("shifted suffix start underflow");
            if cand_abs < reparse_start || cand_abs > slice_end {
                continue;
            }
            let cand_rel = cand_abs - reparse_start;
            if cand_rel < min_resync_rel {
                continue;
            }
            if cand_abs == 0 {
                // Deleting every byte before `chunks[cand]` moves it to byte 0.
                // Reuse it directly when it cannot trigger leading frontmatter
                // parsing under `self.options`.
                if !cand_chunk.can_open_frontmatter() {
                    return Some(ResyncPoint {
                        chunk_idx: cand,
                        abs_offset: 0,
                        rel_offset: 0,
                    });
                }
                continue;
            }
            let line_terminated = if cand_rel > 0 {
                match slice.as_bytes()[cand_rel - 1] {
                    b'\n' => true,
                    b'\r' => !cand_chunk.starts_with_lf(),
                    _ => false,
                }
            } else if start_idx > 0 {
                let (prev_prefix, prev) = self.chunks.get_with_prefix(start_idx - 1)?;
                prev.ended_cleanly_at_root_after(prev_prefix)
                    && (prev.ended_with_lf() || !cand_chunk.starts_with_lf())
            } else {
                false
            };
            if !line_terminated {
                continue;
            }
            let resync_matches = if boundary_clean
                && (cand_rel == 0 || output.root_clean_offsets.binary_search(&cand_rel).is_ok())
            {
                true
            } else if let Some(item) = cand_list_item {
                cand_rel > 0
                    && output.allows_list_item_at(
                        cand_rel,
                        item.leading_indent,
                        item.can_interrupt_paragraph,
                    )
            } else {
                false
            };
            if !resync_matches {
                continue;
            }
            return Some(ResyncPoint {
                chunk_idx: cand,
                abs_offset: cand_abs,
                rel_offset: cand_rel,
            });
        }
        None
    }

    /// Advances `end_idx` in `O(log N)` to either the earliest clean or
    /// `ListItem` suffix boundary after `end_idx`, or the furthest such
    /// boundary whose shifted offset fits within `2x` the current window size.
    fn advance_expansion_end(
        &self,
        end_idx: usize,
        reparse_start: usize,
        slice_end: usize,
        delta: isize,
        chunk_zero_reusable: bool,
    ) -> usize {
        let current_window_bytes = slice_end - reparse_start;
        let byte_budget = current_window_bytes.saturating_mul(2).max(4);
        let target_end = reparse_start.saturating_add(byte_budget);
        let first_boundary = self.next_suffix_boundary(end_idx + 1, chunk_zero_reusable);
        let len = self.chunks.len();
        if first_boundary >= len {
            return first_boundary;
        }

        let max_old_offset = (target_end as i128) - (delta as i128);
        if max_old_offset <= 0 {
            return first_boundary;
        }
        if max_old_offset >= self.doc_len as i128 {
            return len;
        }

        let cutoff_idx = self
            .chunks
            .partition_point(|s| s.byte_len <= max_old_offset as usize)
            .0;
        if cutoff_idx > first_boundary {
            let best_clean = self
                .chunks
                .find_last_with_prefix_before(
                    cutoff_idx,
                    |p, s| s.has_clean_end_after(p),
                    |p, c| c.ended_cleanly_at_root_after(p),
                )
                .map(|(j, _, _)| j + 1);
            let best_item = self
                .chunks
                .find_last_before(
                    cutoff_idx.saturating_add(1).min(len),
                    |s| s.list_item_count > 0,
                    Chunk::is_list_item,
                )
                .map(|(f, _, _)| f)
                .filter(|&f| f <= cutoff_idx);
            let best = match (best_clean, best_item) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
            if let Some(next_end) = best
                && next_end > first_boundary
            {
                return next_end;
            }
        }
        first_boundary
    }

    fn chunk_start(
        &self,
        idx: usize,
    ) -> usize {
        self.chunks.summary_of_range(0..idx).byte_len
    }

    /// Advances `idx` to the earliest suffix boundary `k >= idx` where either
    /// `k == self.chunks.len()` (EOF), the old parse ended cleanly at root
    /// before chunk `k`, or chunk `k` is a top-level `ListItem`, in `O(log N)`.
    fn next_suffix_boundary(
        &self,
        idx: usize,
        chunk_zero_reusable: bool,
    ) -> usize {
        if idx == 0 && chunk_zero_reusable {
            return 0;
        }
        if idx >= self.chunks.len() {
            return self.chunks.len();
        }
        let clean_end = match self.chunks.find_first_with_prefix_from(
            idx.saturating_sub(1),
            |p, s| s.has_clean_end_after(p),
            |p, c| c.ended_cleanly_at_root_after(p),
        ) {
            Some((j, _, _)) => j + 1,
            None => self.chunks.len(),
        };
        let item_end =
            match self
                .chunks
                .find_first_from(idx, |s| s.list_item_count > 0, Chunk::is_list_item)
            {
                Some((f, _, _)) => f,
                None => self.chunks.len(),
            };
        clean_end.min(item_end)
    }

    fn materialize_ctx(&self) -> MaterializeCtx<'_> {
        MaterializeCtx {
            defs_version: self.defs_version,
            resolved_link_defs: &self.resolved_link_defs,
            footnote_defs: &self.resolved_footnote_defs,
            populated_caches: &self.populated_caches,
            structural_chunk_count: self.chunks.summary().structural_chunk_count(),
            options: self.options,
        }
    }

    fn cached_winning_link_defs_overlap_suffix(
        &self,
        old_suffix_start: usize,
    ) -> bool {
        let guard = self
            .cached_abs_link_defs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .as_ref()
            .is_some_and(|cached| !cached.stale && cached.max_winning_end > old_suffix_start)
    }

    fn apply_incremental_link_def_update(
        &mut self,
        prev_key: u128,
        next_key: u128,
        old_link_info: BTreeMap<LabelKey, (usize, LinkDef, usize)>,
        mut new_link_info: BTreeMap<LabelKey, WindowLinkSummary>,
        suffix_start_idx: usize,
    ) -> (bool, bool) {
        let mut affected: BTreeSet<LabelKey> = old_link_info.keys().cloned().collect();
        for key in new_link_info.keys() {
            affected.insert(key.clone());
        }

        let mut links_changed = false;
        let mut winning_abs_changed = false;
        let mut missing_winners: BTreeMap<LabelKey, usize> = BTreeMap::new();

        for key in affected {
            let old_entry = old_link_info.get(&key);
            let old_c = old_entry.map_or(0, |e| e.0);
            let new_entry = new_link_info.remove(&key);
            let new_c = new_entry.as_ref().map_or(0, |e| e.count);
            let cur_winner = self.resolved_link_def_winners.get(&key).copied();
            let new_total = cur_winner.map_or(0, |w| w.count) - old_c + new_c;

            if let Some(w) = cur_winner
                && w.order_key <= prev_key
            {
                if let Some(slot) = self.resolved_link_def_winners.get_mut(&key) {
                    slot.count = new_total;
                }
                continue;
            }

            if let Some(summary) = new_entry {
                let mut new_def = summary.first_def;
                if let Some(w) = cur_winner
                    && w.order_key < next_key
                    && let Some((_, old_def, old_start)) = old_entry
                {
                    if !abs_link_def_equal(old_def, *old_start, &new_def, summary.first_chunk_start)
                    {
                        winning_abs_changed = true;
                    }
                } else {
                    winning_abs_changed = true;
                }

                if let Some(prev) = self.resolved_link_defs.get(&key) {
                    if prev.destination != new_def.destination || prev.title != new_def.title {
                        links_changed = true;
                    }
                    if prev.destination == new_def.destination {
                        new_def.destination = Arc::clone(&prev.destination);
                    }
                    if prev.title == new_def.title {
                        new_def.title = prev.title.as_ref().map(Arc::clone);
                    }
                } else {
                    links_changed = true;
                }
                self.resolved_link_defs.insert(key.clone(), new_def);
                self.resolved_link_def_winners.insert(
                    key,
                    DefWinner {
                        order_key: summary.first_order_key,
                        count: new_total,
                    },
                );
            } else if cur_winner.is_some_and(|w| w.order_key > prev_key && w.order_key < next_key) {
                winning_abs_changed = true;
                if new_total == 0 {
                    self.resolved_link_defs.remove(&key);
                    self.resolved_link_def_winners.remove(&key);
                    links_changed = true;
                } else {
                    missing_winners.insert(key, new_total);
                }
            }
        }

        if !missing_winners.is_empty() {
            #[cfg(test)]
            {
                self.suffix_def_scans += 1;
            }
            let mut fallbacks: Vec<(LabelKey, u128, usize, LinkDef)> = Vec::new();
            self.chunks.visit_where_from(
                suffix_start_idx,
                |s| s.has_link_defs,
                |_, _, chunk| {
                    let order_key = chunk.def_order_key();
                    for (k, def) in chunk.link_defs() {
                        if let Some(count) = missing_winners.remove(k) {
                            fallbacks.push((k.clone(), order_key, count, def.clone()));
                            if missing_winners.is_empty() {
                                return ControlFlow::Break(());
                            }
                        }
                    }
                    ControlFlow::Continue(())
                },
            );

            for (key, fallback_order, count, mut fallback_def) in fallbacks {
                if let Some(prev) = self.resolved_link_defs.get(&key) {
                    if prev.destination != fallback_def.destination
                        || prev.title != fallback_def.title
                    {
                        links_changed = true;
                    }
                    if prev.destination == fallback_def.destination {
                        fallback_def.destination = Arc::clone(&prev.destination);
                    }
                    if prev.title == fallback_def.title {
                        fallback_def.title = prev.title.as_ref().map(Arc::clone);
                    }
                } else {
                    links_changed = true;
                }
                self.resolved_link_defs.insert(key.clone(), fallback_def);
                self.resolved_link_def_winners.insert(
                    key,
                    DefWinner {
                        order_key: fallback_order,
                        count,
                    },
                );
            }

            debug_assert!(
                missing_winners.is_empty(),
                "positive duplicate count must find fallback in suffix"
            );
            for (key, _) in missing_winners {
                self.resolved_link_defs.remove(&key);
                self.resolved_link_def_winners.remove(&key);
                links_changed = true;
            }
        }

        (links_changed, winning_abs_changed)
    }

    fn apply_incremental_footnote_def_update(
        &mut self,
        prev_key: u128,
        next_key: u128,
        old_footnote_counts: BTreeMap<LabelKey, usize>,
        mut new_footnote_info: BTreeMap<LabelKey, WindowFootnoteSummary>,
        suffix_start_idx: usize,
    ) -> bool {
        let mut affected: BTreeSet<LabelKey> = old_footnote_counts.keys().cloned().collect();
        for key in new_footnote_info.keys() {
            affected.insert(key.clone());
        }

        let mut footnotes_changed = false;
        let mut snapshot_changed = false;
        let mut missing_winners: BTreeMap<LabelKey, usize> = BTreeMap::new();

        for key in affected {
            let old_c = old_footnote_counts.get(&key).copied().unwrap_or(0);
            let new_entry = new_footnote_info.remove_entry(&key);
            let new_c = new_entry.as_ref().map_or(0, |(_, s)| s.count);
            let cur_winner = self
                .footnote_def_winners
                .get_key_value(&key)
                .map(|(k, &w)| (k.clone(), w));
            let new_total = cur_winner.as_ref().map_or(0, |(_, w)| w.count) - old_c + new_c;

            if let Some((_, w)) = cur_winner.as_ref()
                && w.order_key <= prev_key
            {
                if let Some(slot) = self.footnote_def_winners.get_mut(&key) {
                    slot.count = new_total;
                }
                continue;
            }

            if let Some((new_key, summary)) = new_entry {
                let winner = DefWinner {
                    order_key: summary.first_order_key,
                    count: new_total,
                };
                if let Some((stored_key, _)) = cur_winner {
                    if stored_key.as_str() != new_key.as_str() {
                        self.footnote_def_winners.remove(&new_key);
                        self.footnote_def_winners.insert(new_key.clone(), winner);
                        self.resolved_footnote_defs.replace(new_key);
                        snapshot_changed = true;
                    } else if let Some(slot) = self.footnote_def_winners.get_mut(&new_key) {
                        *slot = winner;
                    }
                } else {
                    self.footnote_def_winners.insert(new_key.clone(), winner);
                    self.resolved_footnote_defs.insert(new_key);
                    footnotes_changed = true;
                    snapshot_changed = true;
                }
            } else if cur_winner
                .as_ref()
                .is_some_and(|(_, w)| w.order_key > prev_key && w.order_key < next_key)
            {
                if new_total == 0 {
                    self.footnote_def_winners.remove(&key);
                    self.resolved_footnote_defs.remove(&key);
                    footnotes_changed = true;
                    snapshot_changed = true;
                } else {
                    missing_winners.insert(key, new_total);
                }
            }
        }

        if !missing_winners.is_empty() {
            #[cfg(test)]
            {
                self.suffix_def_scans += 1;
            }
            let mut fallbacks: Vec<(LabelKey, u128, usize)> = Vec::new();
            self.chunks.visit_where_from(
                suffix_start_idx,
                |s| s.has_footnote_defs,
                |_, _, chunk| {
                    let order_key = chunk.def_order_key();
                    for k in chunk.footnote_defs() {
                        if let Some(count) = missing_winners.remove(k) {
                            fallbacks.push((k.clone(), order_key, count));
                            if missing_winners.is_empty() {
                                return ControlFlow::Break(());
                            }
                        }
                    }
                    ControlFlow::Continue(())
                },
            );

            for (fallback_key, fallback_order, count) in fallbacks {
                let winner = DefWinner {
                    order_key: fallback_order,
                    count,
                };
                let spelling_changed = self
                    .footnote_def_winners
                    .get_key_value(&fallback_key)
                    .is_none_or(|(stored, _)| stored.as_str() != fallback_key.as_str());
                if spelling_changed {
                    self.footnote_def_winners.remove(&fallback_key);
                    self.footnote_def_winners
                        .insert(fallback_key.clone(), winner);
                    self.resolved_footnote_defs.replace(fallback_key);
                    snapshot_changed = true;
                } else if let Some(slot) = self.footnote_def_winners.get_mut(&fallback_key) {
                    *slot = winner;
                }
            }

            debug_assert!(
                missing_winners.is_empty(),
                "positive duplicate count must find fallback in suffix"
            );
            for (key, _) in missing_winners {
                self.footnote_def_winners.remove(&key);
                self.resolved_footnote_defs.remove(&key);
                footnotes_changed = true;
                snapshot_changed = true;
            }
        }

        if snapshot_changed {
            self.mark_footnote_defs_cache_stale();
        }
        footnotes_changed
    }

    fn relabel_def_order_keys(&mut self) {
        let mut count = 0usize;
        self.chunks
            .visit_where(ChunkSummary::has_any_defs, |_, _, _| count += 1);
        if count == 0 {
            return;
        }
        let step = (DEF_ORDER_SPAN / (count as u128 + 1)).max(1);
        let mut idx = 1u128;
        self.chunks
            .visit_where_mut(ChunkSummary::has_any_defs, |chunk| {
                if chunk.has_any_defs() {
                    chunk.set_def_order_key(DEF_ORDER_LO + step * idx);
                    idx += 1;
                }
            });
    }

    fn sync_link_def_winner_order_keys(&mut self) {
        let mut new_winners: BTreeMap<LabelKey, DefWinner> = BTreeMap::new();
        self.chunks.visit_where(
            |s| s.has_link_defs,
            |_, _, chunk| {
                let order_key = chunk.def_order_key();
                for (key, _) in chunk.link_defs() {
                    new_winners
                        .entry(key.clone())
                        .and_modify(|w| w.count += 1)
                        .or_insert(DefWinner {
                            order_key,
                            count: 1,
                        });
                }
            },
        );
        self.resolved_link_def_winners = new_winners;
    }

    fn sync_footnote_def_winner_order_keys(&mut self) {
        let mut new_winners: BTreeMap<LabelKey, DefWinner> = BTreeMap::new();
        self.chunks.visit_where(
            |s| s.has_footnote_defs,
            |_, _, chunk| {
                let order_key = chunk.def_order_key();
                for key in chunk.footnote_defs() {
                    new_winners
                        .entry(key.clone())
                        .and_modify(|w| w.count += 1)
                        .or_insert(DefWinner {
                            order_key,
                            count: 1,
                        });
                }
            },
        );
        self.footnote_def_winners = new_winners;
    }

    fn invalidate_abs_link_defs(&self) {
        let mut guard = self
            .cached_abs_link_defs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = None;
    }

    fn mark_abs_link_defs_stale(&self) {
        let mut guard = self
            .cached_abs_link_defs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(cached) = guard.as_mut() {
            cached.stale = true;
        }
    }

    fn mark_footnote_defs_cache_stale(&self) {
        let mut guard = self
            .cached_footnote_defs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(cached) = guard.as_mut() {
            cached.stale = true;
        }
    }

    fn compact_populated_caches(&self) {
        let mut tracked = self
            .populated_caches
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let structural = self.chunks.summary().structural_chunk_count();
        if structural == 0 {
            tracked.clear();
            tracked.shrink_to_fit();
            return;
        }
        let compact_threshold = structural.saturating_mul(2).saturating_add(64);
        if tracked.len() > compact_threshold {
            tracked.retain(CacheHandle::is_alive);
            if tracked.capacity() > compact_threshold.saturating_mul(2) {
                tracked.shrink_to_fit();
            }
        }
    }

    fn rebuild_resolved_defs(&mut self) -> bool {
        let links_changed = self.rebuild_resolved_link_defs();
        let footnotes_changed = self.rebuild_resolved_footnote_defs();
        if links_changed || footnotes_changed {
            self.invalidate_inline_caches();
            true
        } else {
            false
        }
    }

    fn rebuild_resolved_link_defs(&mut self) -> bool {
        #[cfg(test)]
        {
            self.link_def_rebuilds += 1;
        }
        let mut new_links: BTreeMap<LabelKey, LinkDef> = BTreeMap::new();
        let mut new_winners: BTreeMap<LabelKey, DefWinner> = BTreeMap::new();
        self.chunks.visit_where(
            |s| s.has_link_defs,
            |_, _, chunk| {
                let order_key = chunk.def_order_key();
                for (key, def) in chunk.link_defs() {
                    if let Entry::Vacant(slot) = new_links.entry(key.clone()) {
                        let mut entry = def.clone();
                        if let Some(prev) = self.resolved_link_defs.get(key) {
                            if prev.destination == entry.destination {
                                entry.destination = Arc::clone(&prev.destination);
                            }
                            if prev.title == entry.title {
                                entry.title = prev.title.as_ref().map(Arc::clone);
                            }
                        }
                        slot.insert(entry);
                        new_winners.insert(
                            key.clone(),
                            DefWinner {
                                order_key,
                                count: 1,
                            },
                        );
                    } else if let Some(w) = new_winners.get_mut(key) {
                        w.count += 1;
                    }
                }
            },
        );
        let links_changed = !semantic_link_defs_equal(&self.resolved_link_defs, &new_links);
        self.resolved_link_defs = new_links;
        self.resolved_link_def_winners = new_winners;
        links_changed
    }

    fn rebuild_resolved_footnote_defs(&mut self) -> bool {
        #[cfg(test)]
        {
            self.footnote_def_rebuilds += 1;
        }
        let mut new_footnotes: BTreeSet<LabelKey> = BTreeSet::new();
        let mut new_winners: BTreeMap<LabelKey, DefWinner> = BTreeMap::new();
        self.chunks.visit_where(
            |s| s.has_footnote_defs,
            |_, _, chunk| {
                let order_key = chunk.def_order_key();
                for key in chunk.footnote_defs() {
                    if new_footnotes.insert(key.clone()) {
                        new_winners.insert(
                            key.clone(),
                            DefWinner {
                                order_key,
                                count: 1,
                            },
                        );
                    } else if let Some(w) = new_winners.get_mut(key) {
                        w.count += 1;
                    }
                }
            },
        );
        let footnotes_changed = self.resolved_footnote_defs != new_footnotes;
        let footnote_spelling_changed = footnotes_changed
            || !exact_label_set_equal(&self.resolved_footnote_defs, &new_footnotes);
        if footnote_spelling_changed {
            self.resolved_footnote_defs = new_footnotes;
            self.mark_footnote_defs_cache_stale();
        }
        self.footnote_def_winners = new_winners;
        footnotes_changed
    }

    fn invalidate_inline_caches(&mut self) {
        self.defs_version = self.defs_version.wrapping_add(1);
        let mut tracked = self
            .populated_caches
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for handle in tracked.drain(..) {
            handle.clear_if_alive();
        }
    }
}

/// Keeps all top-level blocks (and, when a resynchronization boundary lands
/// between sibling top-level list items, the prefix items of that list) ending
/// at or before `resync_rel`.
fn take_blocks_before_resync(
    blocks: Vec<Block>,
    resync_rel: usize,
) -> Vec<Block> {
    let mut prefix = Vec::new();
    for mut block in blocks {
        if block.range.end() <= resync_rel {
            prefix.push(block);
        } else if block.range.start() < resync_rel {
            if let BlockKind::List {
                kind,
                tight,
                auto_numbered,
                ref mut items,
            } = block.kind
            {
                let kept: Vec<ListItem> = std::mem::take(items)
                    .into_iter()
                    .take_while(|it| it.range.end() <= resync_rel)
                    .collect();
                if !kept.is_empty() {
                    let start = kept.first().expect("non-empty").range.start();
                    let end = kept.last().expect("non-empty").range.end();
                    prefix.push(Block {
                        range: TextRange::new(start, end.max(start)),
                        kind: BlockKind::List {
                            kind,
                            tight,
                            auto_numbered,
                            items: kept,
                        },
                    });
                }
            } else {
                debug_assert!(
                    false,
                    "resync at resync_rel={resync_rel} cut through non-list block {:?}",
                    block.range
                );
            }
            break;
        } else {
            break;
        }
    }
    prefix
}
