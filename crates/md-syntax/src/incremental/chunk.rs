//! Chunk representations, associative `ChunkSummary` monoid, lazy green
//! inline caches, and block-to-chunk conversion for
//! [`super::IncrementalParser`].

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;

use crate::ast::Block;
use crate::ast::BlockKind;
use crate::ast::CodeBlockKind;
use crate::ast::FrontmatterKind;
use crate::ast::HtmlBlockKind;
use crate::ast::LinkDef;
use crate::ast::ListItem;
use crate::ast::ListKind;
use crate::ast_ops::shift_block;
use crate::ast_ops::shift_list_item;
use crate::block::TopListItemMeta;
use crate::block::is_frontmatter_close_line;
use crate::block::parse_delimiter_row;
use crate::inline::populate_block_inlines;
use crate::options::Options;
use crate::source::TextSource;
use crate::span::TextRange;
use crate::sum_tree::Item;
use crate::sum_tree::Summary;
use crate::text::LabelKey;
use crate::text::LineSpan;
use crate::text::advance_columns;

/// Bounds and stride used to assign strictly increasing `u128` order keys to
/// chunks containing link or footnote definitions. Leaving `u128::MAX / 4`
/// headroom at both ends with a `2^64` stride handles billions of sequential
/// prepends/appends without relabeling while leaving `2^64` interior headroom
/// between neighbors.
pub(super) const DEF_ORDER_LO: u128 = u128::MAX / 4;
pub(super) const DEF_ORDER_SPAN: u128 = u128::MAX / 2;
pub(super) const DEF_ORDER_STRIDE: u128 = 1u128 << 64;

/// Compact list marker compatibility family (5 possible values, fitting in a
/// 5-bit mask inside [`ChunkSummary`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum ListFamily {
    BulletDash = 0,
    BulletStar = 1,
    BulletPlus = 2,
    OrderedDot = 3,
    OrderedParen = 4,
}

impl ListFamily {
    pub(super) fn from_kind(kind: ListKind) -> Self {
        match kind {
            ListKind::Bullet { marker: b'-' } => Self::BulletDash,
            ListKind::Bullet { marker: b'*' } => Self::BulletStar,
            ListKind::Bullet { .. } => Self::BulletPlus,
            ListKind::Ordered {
                delimiter: b'.', ..
            } => Self::OrderedDot,
            ListKind::Ordered { .. } => Self::OrderedParen,
        }
    }

    pub(super) const fn bit(self) -> u8 {
        1u8 << (self as u8)
    }
}

/// Weak handle to a green chunk whose inline cache has been populated, so
/// semantic definition edits can release stale cached trees immediately.
pub(super) enum CacheHandle {
    Block(Weak<GreenChunk>),
    ListItem(Weak<GreenListItem>),
}

impl CacheHandle {
    pub(super) fn is_alive(&self) -> bool {
        match self {
            Self::Block(w) => w.strong_count() > 0,
            Self::ListItem(w) => w.strong_count() > 0,
        }
    }

    pub(super) fn clear_if_alive(&self) {
        match self {
            Self::Block(w) => {
                if let Some(chunk) = w.upgrade() {
                    chunk.clear_inline_cache();
                }
            }
            Self::ListItem(w) => {
                if let Some(item) = w.upgrade() {
                    item.clear_inline_cache();
                }
            }
        }
    }
}

/// Per-chunk inline cache storage. Single-block chunks store their populated
/// block directly with zero map overhead; multi-block chunks (same-line sibling
/// footnotes) store a sparse map keyed by sibling index so querying one of many
/// siblings allocates only that sibling's entry.
pub(super) enum InlineCacheStorage {
    Single(Block),
    Sparse(BTreeMap<usize, Block>),
}

/// Immutable line-aligned group of non-list top-level blocks with 0-based byte
/// offsets relative to its containing [`BlockChunk`], plus a lazy inline cache.
///
/// Normally contains exactly one `Block`; holds multiple blocks only when
/// top-level blocks share the same starting line (e.g. `[^a]: [^b]: two`).
pub(super) struct GreenChunk {
    /// Phase-1 block AST nodes with 0-based relative offsets and empty inlines.
    pub(super) blocks: Vec<Block>,
    /// Byte length of the slice spanned by `blocks` (covers every `TextRange`
    /// inside `blocks`; always `<= BlockChunk::byte_len`).
    pub(super) source_len: usize,
    /// True if any block in `blocks` contains a `Paragraph`, `Heading`, or
    /// `Table` that needs Phase-2 inline parsing.
    pub(super) needs_inlines: bool,
    /// Link definitions declared inside `blocks`, in document order, with
    /// 0-based relative offsets.
    pub(super) link_defs: Vec<(LabelKey, LinkDef)>,
    /// Normalized footnote labels defined inside `blocks`.
    pub(super) footnote_defs: Vec<LabelKey>,
    /// Lazily populated per-block inline ASTs for `blocks`, keyed by
    /// `defs_version`.
    pub(super) inline_cache: Mutex<Option<(u64, InlineCacheStorage)>>,
}

/// Immutable top-level [`ListItem`] with 0-based byte offsets relative to its
/// containing [`ListItemChunk`], plus a lazy per-item inline cache.
pub(super) struct GreenListItem {
    /// Phase-1 `ListItem` AST node with 0-based relative offsets and empty
    /// inlines.
    pub(super) item: ListItem,
    /// Byte length of the slice spanned by `item` (`<=
    /// ListItemChunk::byte_len`).
    pub(super) source_len: usize,
    /// True if any descendant block inside `item.children` needs Phase-2 inline
    /// parsing.
    pub(super) needs_inlines: bool,
    /// Link definitions declared inside `item.children`, in document order,
    /// with 0-based relative offsets.
    pub(super) link_defs: Vec<(LabelKey, LinkDef)>,
    /// Normalized footnote labels defined inside `item.children`.
    pub(super) footnote_defs: Vec<LabelKey>,
    /// Lazily populated inline AST for `item`, keyed by `defs_version`.
    pub(super) inline_cache: Mutex<Option<(u64, ListItem)>>,
}

#[derive(Clone, Copy)]
pub(super) struct MaterializeCtx<'a> {
    pub(super) defs_version: u64,
    pub(super) resolved_link_defs: &'a BTreeMap<LabelKey, LinkDef>,
    pub(super) footnote_defs: &'a BTreeSet<LabelKey>,
    pub(super) populated_caches: &'a Mutex<Vec<CacheHandle>>,
    pub(super) structural_chunk_count: usize,
    pub(super) options: Options,
}

impl GreenChunk {
    pub(super) fn new(
        blocks: Vec<Block>,
        source_len: usize,
    ) -> Self {
        let mut needs_inlines = false;
        let mut link_defs = Vec::new();
        let mut footnote_defs = Vec::new();
        for block in &blocks {
            scan_block_metadata(
                block,
                &mut needs_inlines,
                &mut link_defs,
                &mut footnote_defs,
            );
        }
        Self {
            blocks,
            source_len,
            needs_inlines,
            link_defs,
            footnote_defs,
            inline_cache: Mutex::new(None),
        }
    }

    pub(super) fn clear_inline_cache(&self) {
        let mut guard = self
            .inline_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = None;
    }

    /// Materializes blocks from this chunk, shifting all byte ranges by
    /// `chunk_start` and filtering by `filter` when provided.
    pub(super) fn materialize_into<S: TextSource + ?Sized>(
        chunk: &Arc<Self>,
        source: &S,
        chunk_start: usize,
        ctx: MaterializeCtx<'_>,
        filter: Option<TextRange>,
        out: &mut Vec<Block>,
    ) {
        // Restrict traversal to the ordered slice of blocks overlapping
        // `filter` in O(log S) so multi-block chunks (same-line sibling
        // footnotes) never scan unrelated siblings.
        let (lo, hi) = match filter {
            None => (0, chunk.blocks.len()),
            Some(q) => {
                if q.is_empty() || q.end() <= chunk_start {
                    return;
                }
                let lo = chunk
                    .blocks
                    .partition_point(|b| b.range.end() + chunk_start <= q.start());
                let hi = chunk
                    .blocks
                    .partition_point(|b| b.range.start() + chunk_start < q.end());
                if lo >= hi {
                    return;
                }
                (lo, hi)
            }
        };

        let delta = chunk_start as isize;
        if !chunk.needs_inlines {
            for block in &chunk.blocks[lo..hi] {
                if let Some(q) = filter
                    && !block.range.offset_by(chunk_start).overlaps(q)
                {
                    continue;
                }
                let mut shifted = block.clone();
                if delta != 0 {
                    shift_block(&mut shifted, delta);
                }
                out.push(shifted);
            }
            return;
        }

        let mut guard = chunk
            .inline_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let had_cached_entry = matches!(*guard, Some((ver, _)) if ver == ctx.defs_version);
        if matches!(*guard, Some((ver, _)) if ver != ctx.defs_version) {
            *guard = None;
        }

        let mut populated_any = false;
        let single_block = chunk.blocks.len() == 1;
        for (idx, block) in chunk.blocks[lo..hi].iter().enumerate() {
            let block_idx = lo + idx;
            let abs_range = block.range.offset_by(chunk_start);
            if let Some(q) = filter
                && !abs_range.overlaps(q)
            {
                continue;
            }
            if let Some((_, ref storage)) = *guard {
                let cached_block = match storage {
                    InlineCacheStorage::Single(b) => Some(b),
                    InlineCacheStorage::Sparse(map) => map.get(&block_idx),
                };
                if let Some(cached) = cached_block {
                    let mut shifted = cached.clone();
                    if delta != 0 {
                        shift_block(&mut shifted, delta);
                    }
                    out.push(shifted);
                    continue;
                }
            }
            if !block_needs_inlines(block) {
                let mut shifted = block.clone();
                if delta != 0 {
                    shift_block(&mut shifted, delta);
                }
                out.push(shifted);
                continue;
            }

            let mut local = block.clone();
            if single_block {
                let slice =
                    source.slice_range(TextRange::new(chunk_start, chunk_start + chunk.source_len));
                populate_block_inlines(
                    &slice,
                    std::slice::from_mut(&mut local),
                    ctx.resolved_link_defs,
                    ctx.footnote_defs,
                    ctx.options,
                );
            } else {
                let base = block.range.start();
                if base > 0 {
                    shift_block(&mut local, -(base as isize));
                }
                let slice = source.slice_range(abs_range);
                populate_block_inlines(
                    &slice,
                    std::slice::from_mut(&mut local),
                    ctx.resolved_link_defs,
                    ctx.footnote_defs,
                    ctx.options,
                );
                if base > 0 {
                    shift_block(&mut local, base as isize);
                }
            }
            let mut shifted = local.clone();
            if delta != 0 {
                shift_block(&mut shifted, delta);
            }
            out.push(shifted);
            if single_block {
                *guard = Some((ctx.defs_version, InlineCacheStorage::Single(local)));
            } else {
                let (_, storage) = guard.get_or_insert_with(|| {
                    (
                        ctx.defs_version,
                        InlineCacheStorage::Sparse(BTreeMap::new()),
                    )
                });
                if let InlineCacheStorage::Sparse(map) = storage {
                    map.insert(block_idx, local);
                }
            }
            populated_any = true;
        }
        drop(guard);

        if !had_cached_entry && populated_any {
            register_populated_cache(ctx, CacheHandle::Block(Arc::downgrade(chunk)));
        }
    }
}

/// Range filter used when materializing Phase-1 block structure without inline
/// parsing.
#[derive(Clone, Copy)]
pub(super) enum StructureFilter {
    Overlaps(TextRange),
    Touches(usize),
}

impl StructureFilter {
    pub(super) fn matches(
        self,
        range: TextRange,
    ) -> bool {
        match self {
            Self::Overlaps(q) => range.overlaps(q),
            Self::Touches(offset) => range.start() <= offset && offset <= range.end(),
        }
    }
}

impl GreenChunk {
    /// Materializes Phase-1 blocks matching `filter` shifted by `chunk_start`
    /// without slicing source text or populating inline caches.
    pub(super) fn materialize_structure_into(
        &self,
        chunk_start: usize,
        filter: StructureFilter,
        out: &mut Vec<Block>,
    ) {
        let (lo, hi) = match filter {
            StructureFilter::Overlaps(q) => {
                if q.is_empty() || q.end() <= chunk_start {
                    return;
                }
                let lo = self
                    .blocks
                    .partition_point(|b| b.range.end() + chunk_start <= q.start());
                let hi = self
                    .blocks
                    .partition_point(|b| b.range.start() + chunk_start < q.end());
                (lo, hi)
            }
            StructureFilter::Touches(offset) => {
                if offset < chunk_start {
                    return;
                }
                let lo = self
                    .blocks
                    .partition_point(|b| b.range.end() + chunk_start < offset);
                let hi = self
                    .blocks
                    .partition_point(|b| b.range.start() + chunk_start <= offset);
                (lo, hi)
            }
        };
        if lo >= hi {
            return;
        }
        let delta = chunk_start as isize;
        for block in &self.blocks[lo..hi] {
            if !filter.matches(block.range.offset_by(chunk_start)) {
                continue;
            }
            let mut shifted = block.clone();
            if delta != 0 {
                shift_block(&mut shifted, delta);
            }
            out.push(shifted);
        }
    }
}

impl GreenListItem {
    /// Materializes this Phase-1 list item shifted by `chunk_start` without
    /// slicing source text or populating its inline cache.
    pub(super) fn materialize_structure(
        &self,
        chunk_start: usize,
    ) -> ListItem {
        let mut shifted = self.item.clone();
        if chunk_start != 0 {
            shift_list_item(&mut shifted, chunk_start as isize);
        }
        shifted
    }

    /// Returns this list item's shifted header metadata in `O(1)` without
    /// cloning or shifting its child blocks.
    pub(super) fn materialize_head(
        &self,
        chunk_start: usize,
    ) -> crate::block::line_chain::ListItemHead {
        crate::block::line_chain::ListItemHead::from_shifted(&self.item, chunk_start)
    }
}

impl GreenListItem {
    pub(super) fn new(
        item: ListItem,
        source_len: usize,
    ) -> Self {
        let mut needs_inlines = false;
        let mut link_defs = Vec::new();
        let mut footnote_defs = Vec::new();
        for child in &item.children {
            scan_block_metadata(
                child,
                &mut needs_inlines,
                &mut link_defs,
                &mut footnote_defs,
            );
        }
        Self {
            item,
            source_len,
            needs_inlines,
            link_defs,
            footnote_defs,
            inline_cache: Mutex::new(None),
        }
    }

    pub(super) fn clear_inline_cache(&self) {
        let mut guard = self
            .inline_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = None;
    }

    /// Materializes this single list item with its byte ranges shifted by
    /// `chunk_start`, populating and caching its inlines lazily on demand.
    pub(super) fn materialize<S: TextSource + ?Sized>(
        chunk: &Arc<Self>,
        source: &S,
        chunk_start: usize,
        ctx: MaterializeCtx<'_>,
    ) -> ListItem {
        let delta = chunk_start as isize;
        if !chunk.needs_inlines {
            let mut shifted = chunk.item.clone();
            if delta != 0 {
                shift_list_item(&mut shifted, delta);
            }
            return shifted;
        }

        let mut guard = chunk
            .inline_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((ver, ref cached)) = *guard {
            if ver == ctx.defs_version {
                let mut shifted = cached.clone();
                if delta != 0 {
                    shift_list_item(&mut shifted, delta);
                }
                return shifted;
            }
            *guard = None;
        }

        let slice = source.slice_range(TextRange::new(chunk_start, chunk_start + chunk.source_len));
        let mut local = chunk.item.clone();
        populate_block_inlines(
            &slice,
            &mut local.children,
            ctx.resolved_link_defs,
            ctx.footnote_defs,
            ctx.options,
        );
        let mut shifted = local.clone();
        if delta != 0 {
            shift_list_item(&mut shifted, delta);
        }
        *guard = Some((ctx.defs_version, local));
        drop(guard);

        register_populated_cache(ctx, CacheHandle::ListItem(Arc::downgrade(chunk)));
        shifted
    }
}

fn register_populated_cache(
    ctx: MaterializeCtx<'_>,
    handle: CacheHandle,
) {
    let mut tracked = ctx
        .populated_caches
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let compact_threshold = ctx
        .structural_chunk_count
        .saturating_mul(2)
        .saturating_add(64);
    if tracked.len() >= compact_threshold {
        tracked.retain(CacheHandle::is_alive);
    }
    tracked.push(handle);
}

/// How an unclosed block chunk ending on a line boundary behaves when a
/// trailing blank line is added.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BlankLineBehavior {
    /// A blank line closes the block back to root (`Paragraph`,
    /// `LinkDefinition`, `Table`, `BlockQuote`, HTML types 6/7, or a
    /// YAML-rejected thematic break).
    ClosesToRoot,
    /// The block stays open across blank lines (`FootnoteDefinition`,
    /// `IndentedCode`).
    StaysOpen,
    /// Already ended cleanly at root, lacks a trailing line ending, or consumes
    /// blank lines directly (`FencedCode`, HTML types 1-5).
    Other,
}

/// Top-level non-list block chunk storing one or more same-line blocks without
/// trailing blank lines.
#[derive(Clone)]
pub(super) struct BlockChunk {
    /// Exact byte length of this chunk (covers all lines of the block(s)).
    pub(super) byte_len: usize,
    /// True iff `BlockParser` was at root (`stack.len() == 1`) at the end of
    /// this chunk and this chunk ends with `'\n'` or `'\r'`.
    pub(super) ended_cleanly_at_root: bool,
    /// True iff the first byte of this chunk is `'\n'`.
    pub(super) starts_with_lf: bool,
    /// True iff the final byte of this chunk is `'\n'`.
    pub(super) ended_with_lf: bool,
    /// True iff the final byte of this chunk is `'\r'`.
    pub(super) ended_with_cr: bool,
    /// True iff the first line matches an enabled YAML (`---`) or TOML (`+++`)
    /// frontmatter opener.
    pub(super) can_open_frontmatter: bool,
    /// True iff the first block in `green` is `BlockKind::Frontmatter`.
    pub(super) is_frontmatter: bool,
    /// True iff `BlockParser` still had an `OpenBlock::Paragraph` on the stack
    /// at the end of this chunk (covering both finalized `Paragraph`s and
    /// definition-only paragraphs finalized as `LinkDefinition` without a
    /// following blank line).
    pub(super) ends_as_open_paragraph: bool,
    /// How a trailing blank line affects this block when it is unclosed.
    pub(super) blank_line_behavior: BlankLineBehavior,
    /// Strictly increasing document-order key assigned when
    /// `!green.link_defs.is_empty() || !green.footnote_defs.is_empty()` (`0`
    /// otherwise).
    pub(super) def_order_key: u128,
    pub(super) green: Arc<GreenChunk>,
}

/// Top-level list item leaf storing one item of a bullet or ordered list with
/// 0-based relative offsets and its own lazy inline cache.
#[derive(Clone)]
pub(super) struct ListItemChunk {
    /// Exact byte length of this item chunk (excluding any trailing blank lines
    /// emitted as separate `Chunk::Blank` leaves).
    pub(super) byte_len: usize,
    /// This item's own parsed list marker kind (retaining its own `start`
    /// number for ordered markers so deleting earlier items preserves `start`).
    pub(super) list_kind: ListKind,
    /// Actual leading indentation columns (`0..=3`) before the list marker.
    pub(super) leading_indent: u8,
    /// Relative byte offset past the item marker plus its required trailing
    /// space, tab, or line ending.
    pub(super) opener_end: usize,
    /// Relative byte offset past an unambiguous non-empty, non-table-delimiter
    /// prefix on line 0 (`>= opener_end`) for paragraph-interruption safety.
    pub(super) paragraph_safe_opener_end: usize,
    /// True iff line 0 can interrupt an open top-level paragraph.
    pub(super) can_interrupt_paragraph: bool,
    /// True iff two structural children inside this item were separated by a
    /// blank line (`saw_blank_between_children`).
    pub(super) has_internal_blank: bool,
    /// True iff this item ended with a `LinkDefinition` after an internal
    /// blank line (CommonMark 317), making a following sibling item loose even
    /// without an external blank chunk.
    pub(super) ended_with_internal_trailing_blank: bool,
    /// True iff the first byte of this chunk is `'\n'`.
    pub(super) starts_with_lf: bool,
    /// True iff the final byte of this chunk is `'\n'`.
    pub(super) ended_with_lf: bool,
    /// True iff the final byte of this chunk is `'\r'`.
    pub(super) ended_with_cr: bool,
    /// Strictly increasing document-order key assigned when
    /// `!green.link_defs.is_empty() || !green.footnote_defs.is_empty()` (`0`
    /// otherwise).
    pub(super) def_order_key: u128,
    pub(super) green: Arc<GreenListItem>,
}

impl ListItemChunk {
    pub(super) fn family(&self) -> ListFamily {
        ListFamily::from_kind(self.list_kind)
    }
}

/// Homogeneous kind of an ASCII whitespace blank chunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BlankKind {
    /// Horizontal ASCII whitespace (`' '` or `'\t'`), zero line endings.
    Spaces,
    /// Pure `'\n'` bytes.
    Newlines,
    /// Pure standalone `'\r'` bytes (never immediately followed by `'\n'`).
    CarriageReturns,
    /// Pure `"\r\n"` pairs (always even byte length `>= 2`).
    Crlf,
}

impl BlankKind {
    pub(super) fn starts_with_lf(self) -> bool {
        matches!(self, Self::Newlines)
    }

    pub(super) fn ended_with_lf(self) -> bool {
        matches!(self, Self::Newlines | Self::Crlf)
    }

    pub(super) fn ends_with_cr(self) -> bool {
        matches!(self, Self::CarriageReturns)
    }

    pub(super) fn ends_with_line_end(self) -> bool {
        !matches!(self, Self::Spaces)
    }
}

/// Homogeneous run of ASCII whitespace between, before, or after structural
/// chunks.
///
/// Root-state transitions (`AtRoot`, `Closing`, `NonRoot`) are derived from
/// the enclosing [`ChunkSummary`] monoid rather than stored per blank chunk,
/// so changing a preceding block's root state never retags untouched blank
/// tails.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct BlankChunk {
    /// Strictly positive byte length (even and `>= 2` when `kind == Crlf`).
    pub(super) byte_len: usize,
    pub(super) kind: BlankKind,
}

/// Root-state after a structural chunk sequence or entering a chunk/subtree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RootState {
    /// Cleanly at document root (`stack.len() == 1`).
    AtRoot,
    /// Open block that closes back to root on its first line-ending blank
    /// chunk (`Paragraph`, `LinkDefinition`, `Table`, `BlockQuote`, HTML
    /// types 6/7, or a YAML-rejected thematic break).
    Closing,
    /// Open block that stays non-root across blank lines (`ListItem`,
    /// `FootnoteDefinition`, `IndentedCode`) or consumes them (`FencedCode`,
    /// HTML types 1-5).
    NonRoot,
}

/// Compact leaf element stored in [`super::IncrementalParser`]'s `SumTree`.
///
/// Boxing the heavier block and list-item metadata keeps `size_of::<Chunk>()`
/// at 24 bytes so whitespace-heavy documents do not pay block metadata
/// overhead per blank run.
#[derive(Clone)]
pub(super) enum Chunk {
    Block(Box<BlockChunk>),
    ListItem(Box<ListItemChunk>),
    Blank(BlankChunk),
}

const _: () = assert!(std::mem::size_of::<Chunk>() <= 24);

impl Chunk {
    pub(super) fn byte_len(&self) -> usize {
        match self {
            Self::Block(b) => b.byte_len,
            Self::ListItem(it) => it.byte_len,
            Self::Blank(b) => b.byte_len,
        }
    }

    pub(super) fn ended_cleanly_at_root_after(
        &self,
        prefix: ChunkSummary,
    ) -> bool {
        match self {
            Self::Block(b) => b.ended_cleanly_at_root,
            Self::ListItem(_) => false,
            Self::Blank(b) => {
                b.kind.ends_with_line_end()
                    && matches!(
                        prefix.outgoing_root_state(),
                        RootState::AtRoot | RootState::Closing
                    )
            }
        }
    }

    pub(super) fn starts_with_lf(&self) -> bool {
        match self {
            Self::Block(b) => b.starts_with_lf,
            Self::ListItem(it) => it.starts_with_lf,
            Self::Blank(b) => b.kind.starts_with_lf(),
        }
    }

    pub(super) fn ended_with_lf(&self) -> bool {
        match self {
            Self::Block(b) => b.ended_with_lf,
            Self::ListItem(it) => it.ended_with_lf,
            Self::Blank(b) => b.kind.ended_with_lf(),
        }
    }

    pub(super) fn ends_with_cr(&self) -> bool {
        match self {
            Self::Block(b) => b.ended_with_cr,
            Self::ListItem(it) => it.ended_with_cr,
            Self::Blank(b) => b.kind.ends_with_cr(),
        }
    }

    pub(super) fn can_open_frontmatter(&self) -> bool {
        match self {
            Self::Block(b) => b.can_open_frontmatter,
            Self::ListItem(_) | Self::Blank(_) => false,
        }
    }

    pub(super) fn is_frontmatter(&self) -> bool {
        match self {
            Self::Block(b) => b.is_frontmatter,
            Self::ListItem(_) | Self::Blank(_) => false,
        }
    }

    pub(super) fn ends_as_open_paragraph(&self) -> bool {
        match self {
            Self::Block(b) => b.ends_as_open_paragraph,
            Self::ListItem(_) | Self::Blank(_) => false,
        }
    }

    pub(super) fn is_list_item(&self) -> bool {
        matches!(self, Self::ListItem(_))
    }

    pub(super) fn is_structural(&self) -> bool {
        !matches!(self, Self::Blank(_))
    }

    #[cfg(test)]
    pub(super) fn as_block(&self) -> Option<&BlockChunk> {
        match self {
            Self::Block(b) => Some(b),
            Self::ListItem(_) | Self::Blank(_) => None,
        }
    }

    pub(super) fn as_list_item(&self) -> Option<&ListItemChunk> {
        match self {
            Self::ListItem(it) => Some(it),
            Self::Block(_) | Self::Blank(_) => None,
        }
    }

    pub(super) fn as_blank(&self) -> Option<BlankChunk> {
        match self {
            Self::Blank(b) => Some(*b),
            Self::Block(_) | Self::ListItem(_) => None,
        }
    }

    pub(super) fn as_line_end_blank(&self) -> Option<BlankChunk> {
        match self {
            Self::Blank(b) if b.kind.ends_with_line_end() => Some(*b),
            _ => None,
        }
    }

    pub(super) fn link_defs(&self) -> &[(LabelKey, LinkDef)] {
        match self {
            Self::Block(b) => &b.green.link_defs,
            Self::ListItem(it) => &it.green.link_defs,
            Self::Blank(_) => &[],
        }
    }

    pub(super) fn footnote_defs(&self) -> &[LabelKey] {
        match self {
            Self::Block(b) => &b.green.footnote_defs,
            Self::ListItem(it) => &it.green.footnote_defs,
            Self::Blank(_) => &[],
        }
    }

    pub(super) fn has_any_defs(&self) -> bool {
        !self.link_defs().is_empty() || !self.footnote_defs().is_empty()
    }

    pub(super) fn def_order_key(&self) -> u128 {
        match self {
            Self::Block(b) => b.def_order_key,
            Self::ListItem(it) => it.def_order_key,
            Self::Blank(_) => 0,
        }
    }

    pub(super) fn set_def_order_key(
        &mut self,
        key: u128,
    ) {
        match self {
            Self::Block(b) => b.def_order_key = key,
            Self::ListItem(it) => it.def_order_key = key,
            Self::Blank(_) => {}
        }
    }

    pub(super) fn blank_line_behavior(&self) -> Option<BlankLineBehavior> {
        match self {
            Self::Block(b) => Some(b.blank_line_behavior),
            Self::ListItem(_) => Some(BlankLineBehavior::StaysOpen),
            Self::Blank(_) => None,
        }
    }
}

/// Cached associative subtree summary for `SumTree<Chunk>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ChunkSummary {
    pub(super) byte_len: usize,
    /// Number of non-list top-level blocks inside `Chunk::Block` leaves.
    pub(super) non_list_block_count: usize,
    /// Number of top-level `Chunk::ListItem` leaves.
    pub(super) list_item_count: usize,
    /// Exact number of logical top-level `Block`s in this subtree (consecutive
    /// compatible `Chunk::ListItem`s merge into one `BlockKind::List`).
    pub(super) top_level_block_count: usize,
    /// Family of the first structural chunk in this subtree iff it is a
    /// `Chunk::ListItem`.
    pub(super) leading_list_family: Option<ListFamily>,
    /// Family of the last structural chunk in this subtree iff it is a
    /// `Chunk::ListItem`.
    pub(super) trailing_list_family: Option<ListFamily>,
    /// 5-bit mask of which [`ListFamily`] values occur in this subtree.
    pub(super) list_family_mask: u8,
    /// True iff any `Chunk::ListItem` in this subtree has `has_internal_blank`.
    pub(super) any_item_internal_blank: bool,
    /// True iff any `Chunk::ListItem` in this subtree has
    /// `ended_with_internal_trailing_blank`.
    pub(super) any_item_ended_with_blank: bool,
    /// True iff any `Chunk::ListItem` in this subtree is not an ordered list
    /// item with marker number `1`.
    pub(super) any_item_not_numbered_one: bool,
    pub(super) has_link_defs: bool,
    pub(super) has_footnote_defs: bool,
    /// True iff any `Chunk::Blank` in this subtree ends with a line ending.
    pub(super) has_line_end_blank: bool,
    /// True iff any line-ending `Chunk::Blank` appears before the first
    /// structural chunk (`Block` or `ListItem`) in this subtree.
    pub(super) has_leading_line_end_blank: bool,
    /// True iff any chunk in this subtree is guaranteed to end cleanly at root
    /// independent of the prefix before this subtree.
    pub(super) has_internal_clean_end: bool,
    /// Outgoing [`RootState`] after the last chunk in this subtree when
    /// `has_structural()` is true (`RootState::AtRoot` when all blanks).
    pub(super) end_root_state: RootState,
}

impl ChunkSummary {
    pub(super) fn has_structural(self) -> bool {
        self.non_list_block_count > 0 || self.list_item_count > 0
    }

    pub(super) fn structural_chunk_count(self) -> usize {
        self.non_list_block_count + self.list_item_count
    }

    pub(super) fn has_any_defs(self) -> bool {
        self.has_link_defs || self.has_footnote_defs
    }

    /// Returns the parser [`RootState`] immediately after a document prefix
    /// with summary `self`.
    pub(super) fn outgoing_root_state(self) -> RootState {
        if self.has_structural() {
            self.end_root_state
        } else {
            RootState::AtRoot
        }
    }

    /// Returns true iff a subtree with summary `self`, preceded by a document
    /// prefix with summary `prefix`, contains at least one chunk ending cleanly
    /// at root.
    pub(super) fn has_clean_end_after(
        self,
        prefix: Self,
    ) -> bool {
        self.has_internal_clean_end
            || (self.has_leading_line_end_blank
                && matches!(
                    prefix.outgoing_root_state(),
                    RootState::AtRoot | RootState::Closing
                ))
    }
}

impl Default for ChunkSummary {
    fn default() -> Self {
        Self {
            byte_len: 0,
            non_list_block_count: 0,
            list_item_count: 0,
            top_level_block_count: 0,
            leading_list_family: None,
            trailing_list_family: None,
            list_family_mask: 0,
            any_item_internal_blank: false,
            any_item_ended_with_blank: false,
            any_item_not_numbered_one: false,
            has_link_defs: false,
            has_footnote_defs: false,
            has_line_end_blank: false,
            has_leading_line_end_blank: false,
            has_internal_clean_end: false,
            end_root_state: RootState::AtRoot,
        }
    }
}

impl Summary for ChunkSummary {
    fn add(
        self,
        other: Self,
    ) -> Self {
        let self_struct = self.has_structural();
        let other_struct = other.has_structural();
        let leading_list_family = if self_struct {
            self.leading_list_family
        } else {
            other.leading_list_family
        };
        let trailing_list_family = if other_struct {
            other.trailing_list_family
        } else {
            self.trailing_list_family
        };
        let merged_list = usize::from(
            self.trailing_list_family.is_some()
                && self.trailing_list_family == other.leading_list_family,
        );
        let has_leading_line_end_blank = if !self_struct {
            self.has_line_end_blank || other.has_leading_line_end_blank
        } else {
            self.has_leading_line_end_blank
        };
        let has_internal_clean_end = self.has_internal_clean_end
            || other.has_internal_clean_end
            || (self_struct
                && other.has_leading_line_end_blank
                && matches!(self.end_root_state, RootState::AtRoot | RootState::Closing));
        let end_root_state = if other_struct {
            other.end_root_state
        } else if self_struct {
            if self.end_root_state == RootState::Closing && other.has_line_end_blank {
                RootState::AtRoot
            } else {
                self.end_root_state
            }
        } else {
            RootState::AtRoot
        };
        Self {
            byte_len: self.byte_len + other.byte_len,
            non_list_block_count: self.non_list_block_count + other.non_list_block_count,
            list_item_count: self.list_item_count + other.list_item_count,
            top_level_block_count: self.top_level_block_count + other.top_level_block_count
                - merged_list,
            leading_list_family,
            trailing_list_family,
            list_family_mask: self.list_family_mask | other.list_family_mask,
            any_item_internal_blank: self.any_item_internal_blank || other.any_item_internal_blank,
            any_item_ended_with_blank: self.any_item_ended_with_blank
                || other.any_item_ended_with_blank,
            any_item_not_numbered_one: self.any_item_not_numbered_one
                || other.any_item_not_numbered_one,
            has_link_defs: self.has_link_defs || other.has_link_defs,
            has_footnote_defs: self.has_footnote_defs || other.has_footnote_defs,
            has_line_end_blank: self.has_line_end_blank || other.has_line_end_blank,
            has_leading_line_end_blank,
            has_internal_clean_end,
            end_root_state,
        }
    }
}

impl Item for Chunk {
    type Summary = ChunkSummary;

    fn summary(&self) -> Self::Summary {
        match self {
            Self::Block(b) => ChunkSummary {
                byte_len: b.byte_len,
                non_list_block_count: b.green.blocks.len(),
                list_item_count: 0,
                top_level_block_count: b.green.blocks.len(),
                leading_list_family: None,
                trailing_list_family: None,
                list_family_mask: 0,
                any_item_internal_blank: false,
                any_item_ended_with_blank: false,
                any_item_not_numbered_one: false,
                has_link_defs: !b.green.link_defs.is_empty(),
                has_footnote_defs: !b.green.footnote_defs.is_empty(),
                has_line_end_blank: false,
                has_leading_line_end_blank: false,
                has_internal_clean_end: b.ended_cleanly_at_root,
                end_root_state: if b.ended_cleanly_at_root {
                    RootState::AtRoot
                } else if b.blank_line_behavior == BlankLineBehavior::ClosesToRoot {
                    RootState::Closing
                } else {
                    RootState::NonRoot
                },
            },
            Self::ListItem(it) => {
                let family = it.family();
                ChunkSummary {
                    byte_len: it.byte_len,
                    non_list_block_count: 0,
                    list_item_count: 1,
                    top_level_block_count: 1,
                    leading_list_family: Some(family),
                    trailing_list_family: Some(family),
                    list_family_mask: family.bit(),
                    any_item_internal_blank: it.has_internal_blank,
                    any_item_ended_with_blank: it.ended_with_internal_trailing_blank,
                    any_item_not_numbered_one: !matches!(
                        it.list_kind,
                        ListKind::Ordered { start: 1, .. }
                    ),
                    has_link_defs: !it.green.link_defs.is_empty(),
                    has_footnote_defs: !it.green.footnote_defs.is_empty(),
                    has_line_end_blank: false,
                    has_leading_line_end_blank: false,
                    has_internal_clean_end: false,
                    end_root_state: RootState::NonRoot,
                }
            }
            Self::Blank(b) => {
                let line_end = b.kind.ends_with_line_end();
                ChunkSummary {
                    byte_len: b.byte_len,
                    non_list_block_count: 0,
                    list_item_count: 0,
                    top_level_block_count: 0,
                    leading_list_family: None,
                    trailing_list_family: None,
                    list_family_mask: 0,
                    any_item_internal_blank: false,
                    any_item_ended_with_blank: false,
                    any_item_not_numbered_one: false,
                    has_link_defs: false,
                    has_footnote_defs: false,
                    has_line_end_blank: line_end,
                    has_leading_line_end_blank: line_end,
                    has_internal_clean_end: false,
                    end_root_state: RootState::AtRoot,
                }
            }
        }
    }
}

pub(super) trait CopiedBlank {
    fn copied_blank(&self) -> Option<BlankChunk>;
}

impl CopiedBlank for Option<&Chunk> {
    fn copied_blank(&self) -> Option<BlankChunk> {
        match self {
            Some(Chunk::Blank(b)) => Some(*b),
            _ => None,
        }
    }
}

pub(super) fn unit_len(kind: BlankKind) -> usize {
    match kind {
        BlankKind::Crlf => 2,
        BlankKind::Spaces | BlankKind::Newlines | BlankKind::CarriageReturns => 1,
    }
}

/// Returns true iff `left` and `right` can coalesce into fewer chunks (either
/// identical `BlankKind`, or `CarriageReturns` followed by `Newlines` merging
/// into `Crlf`).
pub(super) fn can_coalesce_blanks(
    left: BlankChunk,
    right: BlankChunk,
) -> bool {
    left.kind == right.kind
        || (left.kind == BlankKind::CarriageReturns && right.kind == BlankKind::Newlines)
}

pub(super) fn push_coalesced_blank(
    out: &mut Vec<BlankChunk>,
    next: BlankChunk,
) {
    if next.byte_len == 0 {
        return;
    }
    if let Some(last) = out.last_mut() {
        if last.kind == next.kind {
            last.byte_len += next.byte_len;
            return;
        }
        if last.kind == BlankKind::CarriageReturns && next.kind == BlankKind::Newlines {
            let mut prev = out.pop().expect("non-empty out");
            prev.byte_len -= 1;
            if prev.byte_len > 0 {
                out.push(prev);
            }
            push_coalesced_blank(
                out,
                BlankChunk {
                    byte_len: 2,
                    kind: BlankKind::Crlf,
                },
            );
            if next.byte_len > 1 {
                push_coalesced_blank(
                    out,
                    BlankChunk {
                        byte_len: next.byte_len - 1,
                        kind: BlankKind::Newlines,
                    },
                );
            }
            return;
        }
    }
    out.push(next);
}

pub(super) fn push_coalesced_chunk(
    out: &mut Vec<Chunk>,
    chunk: Chunk,
) {
    let Chunk::Blank(next) = chunk else {
        out.push(chunk);
        return;
    };
    if let Some(last) = out.last().copied_blank()
        && can_coalesce_blanks(last, next)
    {
        let mut tail = vec![last];
        out.pop();
        push_coalesced_blank(&mut tail, next);
        for b in tail {
            out.push(Chunk::Blank(b));
        }
        return;
    }
    out.push(Chunk::Blank(next));
}

/// Appends the prefix `0..len` of homogeneous `blank` without reading source.
pub(super) fn push_blank_prefix(
    out: &mut Vec<BlankChunk>,
    blank: BlankChunk,
    len: usize,
) {
    if len == 0 {
        return;
    }
    debug_assert!(len <= blank.byte_len);
    match blank.kind {
        BlankKind::Crlf if len % 2 == 1 => {
            if len > 1 {
                push_coalesced_blank(
                    out,
                    BlankChunk {
                        byte_len: len - 1,
                        kind: BlankKind::Crlf,
                    },
                );
            }
            push_coalesced_blank(
                out,
                BlankChunk {
                    byte_len: 1,
                    kind: BlankKind::CarriageReturns,
                },
            );
        }
        _ => push_coalesced_blank(
            out,
            BlankChunk {
                byte_len: len,
                kind: blank.kind,
            },
        ),
    }
}

/// Appends the suffix `offset..blank.byte_len` of homogeneous `blank` without
/// reading source.
pub(super) fn push_blank_suffix(
    out: &mut Vec<BlankChunk>,
    blank: BlankChunk,
    offset: usize,
) {
    if offset >= blank.byte_len {
        return;
    }
    let rem = blank.byte_len - offset;
    match blank.kind {
        BlankKind::Crlf if offset % 2 == 1 => {
            push_coalesced_blank(
                out,
                BlankChunk {
                    byte_len: 1,
                    kind: BlankKind::Newlines,
                },
            );
            if rem > 1 {
                push_coalesced_blank(
                    out,
                    BlankChunk {
                        byte_len: rem - 1,
                        kind: BlankKind::Crlf,
                    },
                );
            }
        }
        _ => push_coalesced_blank(
            out,
            BlankChunk {
                byte_len: rem,
                kind: blank.kind,
            },
        ),
    }
}

/// Splits a pure ASCII whitespace slice into homogeneous [`BlankChunk`]s,
/// coalescing adjacent runs and merging `'\r'` + `'\n'`.
pub(super) fn push_blank_chunks_from_str(
    out: &mut Vec<BlankChunk>,
    ws: &str,
) {
    let bytes = ws.as_bytes();
    let mut pos = 0usize;
    while pos < bytes.len() {
        match bytes[pos] {
            b' ' | b'\t' => {
                let start = pos;
                while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t') {
                    pos += 1;
                }
                push_coalesced_blank(
                    out,
                    BlankChunk {
                        byte_len: pos - start,
                        kind: BlankKind::Spaces,
                    },
                );
            }
            b'\n' => {
                let start = pos;
                while pos < bytes.len() && bytes[pos] == b'\n' {
                    pos += 1;
                }
                push_coalesced_blank(
                    out,
                    BlankChunk {
                        byte_len: pos - start,
                        kind: BlankKind::Newlines,
                    },
                );
            }
            b'\r' if bytes.get(pos + 1) == Some(&b'\n') => {
                let start = pos;
                while pos + 1 < bytes.len() && bytes[pos] == b'\r' && bytes[pos + 1] == b'\n' {
                    pos += 2;
                }
                push_coalesced_blank(
                    out,
                    BlankChunk {
                        byte_len: pos - start,
                        kind: BlankKind::Crlf,
                    },
                );
            }
            b'\r' => {
                let start = pos;
                while pos < bytes.len() && bytes[pos] == b'\r' && bytes.get(pos + 1) != Some(&b'\n')
                {
                    pos += 1;
                }
                push_coalesced_blank(
                    out,
                    BlankChunk {
                        byte_len: pos - start,
                        kind: BlankKind::CarriageReturns,
                    },
                );
            }
            _ => unreachable!("non-whitespace byte in blank slice"),
        }
    }
}

/// Emits homogeneous [`BlankChunk`]s covering `slice[gap_start..gap_end]`.
pub(super) fn push_blank_gap_chunks(
    slice: &str,
    gap_start: usize,
    gap_end: usize,
    out: &mut Vec<Chunk>,
) {
    if gap_start >= gap_end {
        return;
    }
    let mut blanks = Vec::new();
    push_blank_chunks_from_str(&mut blanks, &slice[gap_start..gap_end]);
    for b in blanks {
        push_coalesced_chunk(out, Chunk::Blank(b));
    }
}

enum TopEntry {
    BlockGroup {
        line_start: usize,
        blocks: Vec<Block>,
    },
    ListItem {
        line_start: usize,
        item: ListItem,
        meta: TopListItemMeta,
    },
}

impl TopEntry {
    fn line_start(&self) -> usize {
        match self {
            Self::BlockGroup { line_start, .. } | Self::ListItem { line_start, .. } => *line_start,
        }
    }
}

/// Converts parsed `blocks` and any intervening/leading/trailing blank lines
/// in `slice` into a contiguous sequence of `Chunk::Block`, `Chunk::ListItem`,
/// and `Chunk::Blank` leaves partitioning `0..slice.len()`.
pub(super) fn build_chunks(
    slice: &str,
    lines: &[LineSpan],
    blocks: impl IntoIterator<Item = Block>,
    root_clean_offsets: &[usize],
    top_list_item_meta: &[TopListItemMeta],
    options: Options,
    at_eof: bool,
) -> Vec<Chunk> {
    if slice.is_empty() {
        return Vec::new();
    }

    let mut entries: Vec<TopEntry> = Vec::new();
    let mut meta_cursor = 0usize;
    for mut block in blocks {
        if let BlockKind::List {
            kind,
            ref mut items,
            ..
        } = block.kind
        {
            for item in std::mem::take(items) {
                let marker_start = item.marker.start();
                let meta = match top_list_item_meta
                    .get(meta_cursor)
                    .filter(|m| m.marker_start == marker_start)
                {
                    Some(&m) => {
                        meta_cursor += 1;
                        m
                    }
                    None => top_list_item_meta
                        .binary_search_by_key(&marker_start, |m| m.marker_start)
                        .map(|idx| {
                            meta_cursor = idx + 1;
                            top_list_item_meta[idx]
                        })
                        .unwrap_or(TopListItemMeta {
                            marker_start,
                            item_kind: kind,
                            has_internal_blank: false,
                            trailing_blank_start: None,
                        }),
                };
                let line_start = line_start_for_offset(lines, item.range.start());
                entries.push(TopEntry::ListItem {
                    line_start,
                    item,
                    meta,
                });
            }
        } else {
            let line_start = line_start_for_offset(lines, block.range.start());
            if let Some(TopEntry::BlockGroup {
                line_start: prev_start,
                blocks: group,
            }) = entries.last_mut()
                && *prev_start == line_start
            {
                group.push(block);
            } else {
                entries.push(TopEntry::BlockGroup {
                    line_start,
                    blocks: vec![block],
                });
            }
        }
    }

    let mut out = Vec::with_capacity(entries.len() * 2 + 1);
    let mut cursor = 0usize;

    let mut iter = entries.into_iter().peekable();
    while let Some(entry) = iter.next() {
        let rel_start = entry.line_start();
        if rel_start > cursor {
            push_blank_gap_chunks(slice, cursor, rel_start, &mut out);
        }
        let next_entry_start = iter.peek().map_or(slice.len(), TopEntry::line_start);

        match entry {
            TopEntry::BlockGroup {
                blocks: mut rel_blocks,
                ..
            } => {
                let max_line_end = rel_blocks
                    .iter()
                    .map(|b| block_max_line_end(b, lines))
                    .max()
                    .unwrap_or(rel_start);
                let rel_end = max_line_end.max(rel_start + 1).min(next_entry_start);
                let byte_len = rel_end - rel_start;

                if rel_start > 0 {
                    for block in &mut rel_blocks {
                        shift_block(block, -(rel_start as isize));
                    }
                }

                let is_at_slice_end = rel_end == slice.len();
                let ends_with_line_end =
                    byte_len > 0 && matches!(slice.as_bytes()[rel_end - 1], b'\n' | b'\r');
                let ended_cleanly_at_root = root_clean_offsets.binary_search(&rel_end).is_ok()
                    && (!is_at_slice_end || !at_eof || ends_with_line_end);
                let starts_with_lf = byte_len > 0 && slice.as_bytes()[rel_start] == b'\n';
                let ended_with_lf = byte_len > 0 && slice.as_bytes()[rel_end - 1] == b'\n';
                let ended_with_cr = byte_len > 0 && slice.as_bytes()[rel_end - 1] == b'\r';
                let first_line_end = slice[rel_start..rel_end]
                    .find(['\n', '\r'])
                    .map_or(rel_end, |i| rel_start + i);
                let first_trimmed = slice[rel_start..first_line_end].trim_end_matches([' ', '\t']);
                let can_open_frontmatter = (options.yaml_frontmatter && first_trimmed == "---")
                    || (options.toml_frontmatter && first_trimmed == "+++");
                let is_frontmatter = matches!(
                    rel_blocks.first().map(|b| &b.kind),
                    Some(BlockKind::Frontmatter { .. })
                );
                let ends_as_open_paragraph = !ended_cleanly_at_root
                    && matches!(
                        rel_blocks.last().map(|b| &b.kind),
                        Some(BlockKind::Paragraph { .. } | BlockKind::LinkDefinition(_))
                    );
                let blank_line_behavior = if !ended_cleanly_at_root && ends_with_line_end {
                    match rel_blocks.last().map(|b| &b.kind) {
                        Some(
                            BlockKind::Paragraph { .. }
                            | BlockKind::LinkDefinition(_)
                            | BlockKind::Table { .. }
                            | BlockKind::BlockQuote { .. }
                            | BlockKind::ThematicBreak { .. }
                            | BlockKind::HtmlBlock {
                                kind: HtmlBlockKind::BlockTag | HtmlBlockKind::CompleteTag,
                                ..
                            },
                        ) => BlankLineBehavior::ClosesToRoot,
                        Some(
                            BlockKind::FootnoteDefinition { .. }
                            | BlockKind::CodeBlock {
                                kind: CodeBlockKind::Indented,
                                ..
                            },
                        ) => BlankLineBehavior::StaysOpen,
                        _ => BlankLineBehavior::Other,
                    }
                } else {
                    BlankLineBehavior::Other
                };
                let source_len = rel_blocks
                    .iter()
                    .map(|b| b.range.end())
                    .max()
                    .unwrap_or(0)
                    .min(byte_len);

                out.push(Chunk::Block(Box::new(BlockChunk {
                    byte_len,
                    ended_cleanly_at_root,
                    starts_with_lf,
                    ended_with_lf,
                    ended_with_cr,
                    can_open_frontmatter,
                    is_frontmatter,
                    ends_as_open_paragraph,
                    blank_line_behavior,
                    def_order_key: 0,
                    green: Arc::new(GreenChunk::new(rel_blocks, source_len)),
                })));
                cursor = rel_end;
            }
            TopEntry::ListItem { mut item, meta, .. } => {
                let max_line_end = list_item_max_line_end(&item, lines);
                let rel_end = max_line_end.max(rel_start + 1).min(next_entry_start);
                let byte_len = rel_end - rel_start;

                if rel_start > 0 {
                    shift_list_item(&mut item, -(rel_start as isize));
                }

                let starts_with_lf = byte_len > 0 && slice.as_bytes()[rel_start] == b'\n';
                let ended_with_lf = byte_len > 0 && slice.as_bytes()[rel_end - 1] == b'\n';
                let ended_with_cr = byte_len > 0 && slice.as_bytes()[rel_end - 1] == b'\r';
                let first_line_end = slice[rel_start..rel_end]
                    .find(['\n', '\r'])
                    .map_or(rel_end, |i| rel_start + i);
                let line0_full_end = match slice.as_bytes().get(first_line_end) {
                    Some(b'\n') => (first_line_end - rel_start) + 1,
                    Some(b'\r') => {
                        if slice.as_bytes().get(first_line_end + 1) == Some(&b'\n') {
                            (first_line_end - rel_start) + 2
                        } else {
                            (first_line_end - rel_start) + 1
                        }
                    }
                    _ => byte_len + 1,
                };
                let marker = item.marker;
                let leading_indent =
                    advance_columns(0, &slice[rel_start..rel_start + marker.start()]).min(3) as u8;
                let after_marker = rel_start + marker.end();
                let line0_after = &slice[after_marker..first_line_end];
                let first_line_non_empty = line0_after.bytes().any(|b| !matches!(b, b' ' | b'\t'));
                let line0_from_marker = &slice[rel_start + marker.start()..first_line_end];
                let can_be_table_delim =
                    options.tables && parse_delimiter_row(line0_from_marker).is_some();
                let can_interrupt_paragraph = first_line_non_empty
                    && !can_be_table_delim
                    && matches!(
                        meta.item_kind,
                        ListKind::Bullet { .. } | ListKind::Ordered { start: 1, .. }
                    );
                let opener_end = match slice.as_bytes().get(after_marker) {
                    Some(b' ' | b'\t' | b'\n') => marker.end() + 1,
                    Some(b'\r') => {
                        if slice.as_bytes().get(after_marker + 1) == Some(&b'\n') {
                            marker.end() + 2
                        } else {
                            marker.end() + 1
                        }
                    }
                    _ => byte_len + 1,
                };
                let paragraph_safe_opener_end = line0_after
                    .char_indices()
                    .find(|&(_, ch)| !matches!(ch, ' ' | '\t' | '-' | ':' | '|' | '*' | '_'))
                    .map_or(line0_full_end, |(idx, ch)| {
                        (marker.end() + idx + ch.len_utf8()).max(opener_end)
                    });
                let source_len = item.range.end().min(byte_len);

                let ended_with_internal_trailing_blank = meta
                    .trailing_blank_start
                    .is_some_and(|blank_start| blank_start < rel_end);

                out.push(Chunk::ListItem(Box::new(ListItemChunk {
                    byte_len,
                    list_kind: meta.item_kind,
                    leading_indent,
                    opener_end,
                    paragraph_safe_opener_end,
                    can_interrupt_paragraph,
                    has_internal_blank: meta.has_internal_blank,
                    ended_with_internal_trailing_blank,
                    starts_with_lf,
                    ended_with_lf,
                    ended_with_cr,
                    def_order_key: 0,
                    green: Arc::new(GreenListItem::new(item, source_len)),
                })));
                cursor = rel_end;
            }
        }
    }

    if cursor < slice.len() {
        push_blank_gap_chunks(slice, cursor, slice.len(), &mut out);
    }

    out
}

pub(super) fn assign_initial_def_order_keys(chunks: &mut [Chunk]) {
    let count = chunks.iter().filter(|c| c.has_any_defs()).count();
    if count == 0 {
        return;
    }
    let step = (DEF_ORDER_SPAN / (count as u128 + 1)).max(1);
    let mut idx = 1u128;
    for chunk in chunks.iter_mut() {
        if chunk.has_any_defs() {
            chunk.set_def_order_key(DEF_ORDER_LO + step * idx);
            idx += 1;
        }
    }
}

pub(super) fn try_assign_def_order_keys(
    chunks: &mut [Chunk],
    prev_key: u128,
    next_key: u128,
) -> bool {
    let count = chunks.iter().filter(|c| c.has_any_defs()).count();
    if count == 0 {
        return true;
    }
    let count_u128 = count as u128;
    if prev_key == 0 && next_key == u128::MAX {
        assign_initial_def_order_keys(chunks);
        return true;
    }
    if prev_key == 0 {
        if let Some(span) = DEF_ORDER_STRIDE.checked_mul(count_u128)
            && next_key > span
        {
            let first = next_key - span;
            let mut idx = 0u128;
            for chunk in chunks.iter_mut() {
                if chunk.has_any_defs() {
                    chunk.set_def_order_key(first + idx * DEF_ORDER_STRIDE);
                    idx += 1;
                }
            }
            return true;
        }
    } else if next_key == u128::MAX
        && let Some(span) = DEF_ORDER_STRIDE.checked_mul(count_u128)
        && u128::MAX - prev_key > span
    {
        let mut idx = 1u128;
        for chunk in chunks.iter_mut() {
            if chunk.has_any_defs() {
                chunk.set_def_order_key(prev_key + idx * DEF_ORDER_STRIDE);
                idx += 1;
            }
        }
        return true;
    }
    let gap = next_key.saturating_sub(prev_key);
    if gap <= count_u128 {
        return false;
    }
    let step = gap / (count_u128 + 1);
    let mut idx = 1u128;
    for chunk in chunks.iter_mut() {
        if chunk.has_any_defs() {
            chunk.set_def_order_key(prev_key + step * idx);
            idx += 1;
        }
    }
    true
}

pub(super) fn abs_link_def_equal(
    old_def: &LinkDef,
    old_start: usize,
    new_def: &LinkDef,
    new_start: usize,
) -> bool {
    old_def.label == new_def.label
        && old_def.normalized_label == new_def.normalized_label
        && old_def.normalized_label.as_str() == new_def.normalized_label.as_str()
        && old_def.destination == new_def.destination
        && old_def.title == new_def.title
        && old_def.range.offset_by(old_start) == new_def.range.offset_by(new_start)
        && old_def.label_range.offset_by(old_start) == new_def.label_range.offset_by(new_start)
        && old_def.destination_range.offset_by(old_start)
            == new_def.destination_range.offset_by(new_start)
        && old_def.title_range.map(|r| r.offset_by(old_start))
            == new_def.title_range.map(|r| r.offset_by(new_start))
}

pub(super) fn semantic_link_defs_equal(
    a: &BTreeMap<LabelKey, LinkDef>,
    b: &BTreeMap<LabelKey, LinkDef>,
) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b.iter()).all(|((ka, va), (kb, vb))| {
        ka == kb && va.destination == vb.destination && va.title == vb.title
    })
}

pub(super) fn exact_label_set_equal(
    a: &BTreeSet<LabelKey>,
    b: &BTreeSet<LabelKey>,
) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .all(|(ka, kb)| ka == kb && ka.as_str() == kb.as_str())
}

pub(super) fn has_complete_frontmatter_close_line(
    slice: &str,
    lines: &[LineSpan],
    kind: FrontmatterKind,
    at_eof: bool,
) -> bool {
    lines.iter().any(|l| {
        (at_eof || l.full.end() > l.content.end())
            && is_frontmatter_close_line(l.content.slice(slice), kind)
    })
}

/// Returns the UTF-8 byte width of a character given its leading byte.
pub(super) fn utf8_char_width(first_byte: u8) -> usize {
    match first_byte {
        0x00..=0x7F => 1,
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        _ => 4,
    }
}

fn line_start_for_offset(
    lines: &[LineSpan],
    offset: usize,
) -> usize {
    let idx = lines.partition_point(|l| l.full.end() <= offset);
    lines
        .get(idx)
        .map_or(offset, |l| l.full.start().min(offset))
}

fn line_end_for_offset(
    lines: &[LineSpan],
    end_offset: usize,
) -> usize {
    if end_offset == 0 {
        return 0;
    }
    let idx = lines.partition_point(|l| l.full.end() < end_offset);
    lines.get(idx).map_or(end_offset, |l| l.full.end())
}

fn line_end_containing_start(
    lines: &[LineSpan],
    start_offset: usize,
) -> usize {
    let idx = lines.partition_point(|l| l.full.end() <= start_offset);
    lines.get(idx).map_or(start_offset, |l| l.full.end())
}

/// Computes the furthest line-end byte offset consumed by `item` or any nested
/// block inside it.
fn list_item_max_line_end(
    item: &ListItem,
    lines: &[LineSpan],
) -> usize {
    let mut max_end = line_end_for_offset(lines, item.range.end());
    for child in &item.children {
        max_end = max_end.max(block_max_line_end(child, lines));
    }
    max_end
}

/// Computes the furthest line-end byte offset consumed by `root` or any nested
/// block inside it, including trailing zero-length `HtmlLine` / `CodeLine`
/// entries inside unclosed HTML or fenced code blocks.
fn block_max_line_end(
    root: &Block,
    lines: &[LineSpan],
) -> usize {
    let mut max_end = line_end_for_offset(lines, root.range.end());
    let mut stack = vec![root];
    while let Some(block) = stack.pop() {
        max_end = max_end.max(line_end_for_offset(lines, block.range.end()));
        match &block.kind {
            BlockKind::HtmlBlock {
                lines: html_lines, ..
            } => {
                if let Some(last) = html_lines.last() {
                    max_end = max_end.max(line_end_containing_start(lines, last.range.start()));
                }
            }
            BlockKind::CodeBlock {
                lines: code_lines, ..
            } => {
                if let Some(last) = code_lines.last() {
                    max_end = max_end.max(line_end_containing_start(lines, last.range.start()));
                }
            }
            BlockKind::BlockQuote { children, .. }
            | BlockKind::FootnoteDefinition { children, .. } => {
                stack.extend(children.iter());
            }
            BlockKind::List { items, .. } => {
                for item in items {
                    stack.extend(item.children.iter());
                }
            }
            BlockKind::Frontmatter { .. }
            | BlockKind::Heading { .. }
            | BlockKind::Paragraph { .. }
            | BlockKind::Table { .. }
            | BlockKind::LinkDefinition(_)
            | BlockKind::ThematicBreak { .. } => {}
        }
    }
    max_end
}

/// Returns true if `root` or any nested descendant contains a `Paragraph`,
/// `Heading`, or `Table` that requires Phase-2 inline parsing.
fn block_needs_inlines(root: &Block) -> bool {
    let mut stack = vec![root];
    while let Some(block) = stack.pop() {
        match &block.kind {
            BlockKind::Paragraph { .. } | BlockKind::Heading { .. } | BlockKind::Table { .. } => {
                return true;
            }
            BlockKind::BlockQuote { children, .. }
            | BlockKind::FootnoteDefinition { children, .. } => {
                stack.extend(children.iter());
            }
            BlockKind::List { items, .. } => {
                for item in items {
                    stack.extend(item.children.iter());
                }
            }
            BlockKind::Frontmatter { .. }
            | BlockKind::CodeBlock { .. }
            | BlockKind::HtmlBlock { .. }
            | BlockKind::LinkDefinition(_)
            | BlockKind::ThematicBreak { .. } => {}
        }
    }
    false
}

/// Iteratively scans a block subtree for inline-bearing nodes, link
/// definitions, and footnote definitions (post-order for footnote definitions
/// to match `BlockParser::finalize_open` insertion order).
fn scan_block_metadata(
    root: &Block,
    needs_inlines: &mut bool,
    link_defs: &mut Vec<(LabelKey, LinkDef)>,
    footnote_defs: &mut Vec<LabelKey>,
) {
    enum Action<'a> {
        Enter(&'a Block),
        RecordFootnote(&'a str),
    }

    let mut stack = vec![Action::Enter(root)];
    while let Some(action) = stack.pop() {
        match action {
            Action::RecordFootnote(label) => footnote_defs.push(LabelKey::new(label)),
            Action::Enter(block) => match &block.kind {
                BlockKind::Paragraph { .. }
                | BlockKind::Heading { .. }
                | BlockKind::Table { .. } => {
                    *needs_inlines = true;
                }
                BlockKind::LinkDefinition(def) => {
                    link_defs.push((def.normalized_label.clone(), def.clone()));
                }
                BlockKind::BlockQuote { children, .. } => {
                    for child in children.iter().rev() {
                        stack.push(Action::Enter(child));
                    }
                }
                BlockKind::List { items, .. } => {
                    for item in items.iter().rev() {
                        for child in item.children.iter().rev() {
                            stack.push(Action::Enter(child));
                        }
                    }
                }
                BlockKind::FootnoteDefinition {
                    label, children, ..
                } => {
                    stack.push(Action::RecordFootnote(label));
                    for child in children.iter().rev() {
                        stack.push(Action::Enter(child));
                    }
                }
                BlockKind::ThematicBreak { .. }
                | BlockKind::CodeBlock { .. }
                | BlockKind::HtmlBlock { .. }
                | BlockKind::Frontmatter { .. } => {}
            },
        }
    }
}
