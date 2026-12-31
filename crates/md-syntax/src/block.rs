//! Phase 1 CommonMark, GFM, and extended block parser.
//!
//! Parses a Markdown source string line by line into block syntax nodes
//! (without running inline parsing yet) and collects document-level link
//! reference definitions.

mod container;
mod frontmatter;
mod leaf;
pub(crate) mod line_chain;
mod table;

use std::collections::BTreeMap;
use std::collections::BTreeSet;

pub use container::LeadingListItem;
pub use container::LineContainerPrefix;
use container::LineCursor;
pub use container::ParsedListMarker;
pub use container::ParsedTaskMarker;
use container::extract_task_marker;
pub use container::line_container_prefix;
pub use container::line_continuation_prefix;
use container::lists_compatible;
pub use container::parse_leading_list_item;
pub use container::parse_list_marker;
pub use container::parse_task_marker;
pub use container::rebase_list_item;
pub(crate) use container::resolve_tree_line_continuation_prefix;
pub use container::starts_footnote_def;
#[cfg(test)]
use container::strip_list_container_prefix;
use container::try_consume_blockquote;
use container::try_consume_footnote_def;
use container::try_consume_list_marker;
use container::try_parse_blockquote_alert;
use frontmatter::FrontmatterMatch;
pub(crate) use frontmatter::UnclosedFrontmatter;
pub use frontmatter::frontmatter_end;
pub(crate) use frontmatter::is_frontmatter_close_line;
pub use frontmatter::leading_frontmatter;
use frontmatter::parse_leading_frontmatter;
use leaf::ParagraphLine;
use leaf::detect_html_block_start;
use leaf::extract_link_reference_definitions;
use leaf::html_block_ends_on_line;
use leaf::parse_atx_heading;
use leaf::parse_code_fence_close;
use leaf::parse_code_fence_open;
pub(crate) use leaf::parse_link_destination;
pub(crate) use leaf::parse_link_title;
use leaf::parse_setext_underline;
use leaf::parse_thematic_break;
use leaf::parse_trailing_heading_attrs;
pub use line_chain::LineContainer;
pub use line_chain::LineContainerChain;
pub use line_chain::LineContainerKind;
pub use line_chain::LineListItem;
pub use line_chain::ListContainerPrefix;
pub use line_chain::ListIndentGuide;
pub use line_chain::PendingEmptyListItem;
pub use line_chain::line_container_chain;
pub use line_chain::line_container_chain_with_options;
use table::count_row_cells;
pub(crate) use table::parse_delimiter_row;
use table::try_parse_table_row;

use crate::ast::Alert;
use crate::ast::Alignment;
use crate::ast::Block;
use crate::ast::BlockKind;
use crate::ast::CodeBlockKind;
use crate::ast::CodeLine;
use crate::ast::CodeLines;
use crate::ast::HeadingLevel;
use crate::ast::HeadingStyle;
use crate::ast::HtmlBlockKind;
use crate::ast::HtmlLine;
use crate::ast::LinkDef;
use crate::ast::ListItem;
use crate::ast::ListKind;
use crate::ast::TableRow;
use crate::ast::TextLine;
use crate::options::Options;
use crate::span::TextRange;
use crate::text::LabelKey;
use crate::text::LineSpan;
use crate::text::advance_columns;
use crate::text::split_lines;

/// Maximum container nesting depth (blockquotes, lists, footnotes) to prevent
/// pathological nesting blowups.
pub(crate) const MAX_CONTAINER_DEPTH: usize = 128;

fn strip_leaf_line_indent(line: &str) -> Option<&str> {
    let content = match line.bytes().position(|b| b == b'\n' || b == b'\r') {
        Some(pos) => &line[..pos],
        None => line,
    };
    let indent_bytes = content
        .bytes()
        .take_while(|&b| matches!(b, b' ' | b'\t'))
        .count();
    let indent_cols = advance_columns(0, &content[..indent_bytes]);
    (indent_cols <= 3 && indent_bytes < content.len()).then_some(&content[indent_bytes..])
}

/// Returns true if `line` (with up to 3 columns of leading indentation) starts
/// a CommonMark ATX heading (`#` .. `######` followed by space, tab, or EOL).
pub fn starts_atx_heading(line: &str) -> bool {
    let Some(rest) = strip_leaf_line_indent(line) else {
        return false;
    };
    parse_atx_heading(rest, 0, Options::commonmark()).is_some()
}

/// Returns the marker character (`'-'`, `'*'`, or `'_'`) if `line` (with up to
/// 3 columns of leading indentation) is a CommonMark thematic break.
pub fn thematic_break_marker(line: &str) -> Option<char> {
    let rest = strip_leaf_line_indent(line)?;
    parse_thematic_break(rest, 0)?;
    rest.chars().next()
}

/// Returns the heading level if `line` (with up to 3 columns of leading
/// indentation) is a CommonMark Setext heading underline (`===` or `---`).
pub fn setext_underline_level(line: &str) -> Option<HeadingLevel> {
    let rest = strip_leaf_line_indent(line)?;
    parse_setext_underline(rest, 0).map(|(level, _)| level)
}

/// Returns true if `line` (after leading indentation is stripped) starts a
/// CommonMark HTML block (types 1 through 6) that can interrupt a paragraph.
pub fn starts_interrupting_html_block(line: &str) -> bool {
    detect_html_block_start(line, true).is_some()
}

/// Returns true if `line` (after leading indentation is stripped) starts any
/// CommonMark HTML block (types 1 through 7, including standalone complete
/// tags).
pub fn starts_html_block(line: &str) -> bool {
    detect_html_block_start(line, false).is_some()
}

/// Returns true if `content` ends with a valid trailing ATX heading attribute
/// block (`{#id .class k=v}`).
pub fn has_trailing_heading_attrs(content: &str) -> bool {
    let trimmed = content.trim_end_matches([' ', '\t']);
    parse_trailing_heading_attrs(trimmed, 0, 0, trimmed.len()).is_some()
}

/// Counts the total number of pipe-separated cells in a raw GFM table row
/// line (without truncating to a column limit).
pub fn count_table_row_cells(row: &str) -> usize {
    count_row_cells(row)
}

/// Returns true if an HTML block has reached its closing condition (so a blank
/// line followed by top-level Markdown blocks will not be absorbed into it).
pub fn is_html_block_terminated(
    kind: HtmlBlockKind,
    lines: &[HtmlLine],
    source: &str,
) -> bool {
    match kind {
        HtmlBlockKind::BlockTag | HtmlBlockKind::CompleteTag => true,
        HtmlBlockKind::RawTag
        | HtmlBlockKind::Comment
        | HtmlBlockKind::ProcessingInstruction
        | HtmlBlockKind::Declaration
        | HtmlBlockKind::Cdata => lines
            .last()
            .is_some_and(|l| html_block_ends_on_line(kind, l.range.slice(source))),
    }
}

/// Output of Phase 1 block parsing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockDocument {
    pub blocks: Vec<Block>,
    pub link_defs: BTreeMap<LabelKey, LinkDef>,
    /// Document-wide defined footnote labels (normalized via `LabelKey`).
    pub footnote_defs: BTreeSet<LabelKey>,
}

/// Parser-stack boundary state for checking whether an untouched top-level
/// list item can close preceding open blocks and open as a top-level item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ListBoundary {
    /// Inside an unclosed fenced code or HTML block: no list item can resync.
    Blocked,
    /// Top-level `OpenBlock::Paragraph`: only paragraph-interrupting list
    /// items with `leading_indent < 4` can resync.
    OpenParagraph,
    /// Open container/leaf (`List`, `BlockQuote`, `Table`, `FootnoteDef`,
    /// `IndentedCode`): any top-level list item with
    /// `leading_indent < indent_limit` can resync.
    Open { indent_limit: u8 },
}

/// Per-item block metadata recorded for every finalized top-level `ListItem`
/// so [`crate::DocumentTree`] can splice individual `ListItem` slots while
/// deriving list tightness and `ListKind::Ordered::start` exactly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TopListItemMeta {
    /// Byte offset of `ListItem::marker.start()`.
    pub marker_start: usize,
    /// The item's own parsed marker kind (including its own `start` number for
    /// ordered markers, so deleting earlier items preserves the exact `start`).
    pub item_kind: ListKind,
    /// True iff two structural children inside this item were separated by a
    /// blank line (`saw_blank_between_children`).
    pub has_internal_blank: bool,
    /// Earliest blank line start offset that left `saw_blank_line` active on
    /// this item (either directly or propagated from a nested child), or `None`
    /// if the item did not end with a blank line. `build_chunks` compares this
    /// offset against the item chunk's end to distinguish internal trailing
    /// blanks (such as CommonMark 317 or nested lists with trailing link defs)
    /// from external `BlankChunk`s following the item.
    pub trailing_blank_start: Option<usize>,
}

/// Output of Phase 1 block parsing with exact root and top-level list boundary
/// metadata used by [`crate::DocumentTree`] for provable resynchronization.
pub(crate) struct BlockParseOutput {
    pub doc: BlockDocument,
    /// Sorted byte offsets (line starts, plus `source.len()` when clean at end)
    /// where `BlockParser` was at root (`stack.len() == 1`, zero open blocks).
    pub root_clean_offsets: Vec<usize>,
    /// Sorted `(offset, boundary)` pairs for non-root line boundaries (plus
    /// `source.len()`) where a top-level list item may resynchronize.
    pub list_boundaries: Vec<(usize, ListBoundary)>,
    /// Document-order metadata for every top-level `ListItem` in `doc.blocks`.
    pub top_list_item_meta: Vec<TopListItemMeta>,
    /// Present iff `allow_frontmatter` was enabled, line 0 matched a
    /// frontmatter opening fence (and line 1 was not blank for YAML), and no
    /// closing fence appeared in the slice.
    pub unclosed_frontmatter: Option<UnclosedFrontmatter>,
}

impl BlockParseOutput {
    /// Returns true iff an untouched top-level list item at `offset` with
    /// `leading_indent` (`0..=3`) is guaranteed to close any preceding open
    /// block down to a top-level list position and parse identically.
    pub(crate) fn allows_list_item_at(
        &self,
        offset: usize,
        leading_indent: u8,
        can_interrupt_paragraph: bool,
    ) -> bool {
        if leading_indent >= 4 {
            return false;
        }
        if self.root_clean_offsets.binary_search(&offset).is_ok() {
            return true;
        }
        self.list_boundaries
            .binary_search_by_key(&offset, |&(off, _)| off)
            .ok()
            .is_some_and(|idx| match self.list_boundaries[idx].1 {
                ListBoundary::Blocked => false,
                ListBoundary::OpenParagraph => can_interrupt_paragraph,
                ListBoundary::Open { indent_limit } => leading_indent < indent_limit,
            })
    }
}

/// Parses `source` into its block structure and link reference definitions
/// (leaving inline vectors empty for Phase 2 / on-demand inline parsing).
pub fn parse_blocks(
    source: &str,
    options: Options,
) -> BlockDocument {
    let lines = split_lines(source);
    parse_blocks_internal(source, &lines, options, true, false).doc
}

/// Internal entry point that allows incremental callers to parse a slice of
/// pre-split lines with optional leading frontmatter recognition and exact
/// root-boundary status.
pub(crate) fn parse_blocks_from_lines_with_status(
    source: &str,
    lines: &[LineSpan],
    options: Options,
    allow_frontmatter: bool,
) -> BlockParseOutput {
    parse_blocks_internal(source, lines, options, allow_frontmatter, true)
}

fn parse_blocks_internal(
    source: &str,
    lines: &[LineSpan],
    options: Options,
    allow_frontmatter: bool,
    collect_boundaries: bool,
) -> BlockParseOutput {
    let mut state = BlockParser::new(source, options, collect_boundaries);
    let mut root_clean_offsets = Vec::new();
    let mut list_boundaries = Vec::new();
    let mut start_idx = 0;
    let mut unclosed_frontmatter = None;
    let mut skip_clean_offset = None;

    if allow_frontmatter {
        match parse_leading_frontmatter(source, lines, options) {
            FrontmatterMatch::Closed { block, next_line } => {
                state.push_block_to_tip(*block, None);
                start_idx = next_line;
            }
            FrontmatterMatch::UnclosedOpener(fm) => {
                unclosed_frontmatter = Some(fm);
            }
            FrontmatterMatch::RejectedByBlankSecondLine => {
                // Line 0's interpretation as a thematic break depends on line 1
                // staying blank, so do not allow incremental resynchronization
                // between line 0 and line 1.
                skip_clean_offset = Some(lines[1].full.start());
            }
            FrontmatterMatch::None => {}
        }
    }
    for &line in &lines[start_idx..] {
        if collect_boundaries && Some(line.full.start()) != skip_clean_offset {
            if state.stack.len() == 1 {
                root_clean_offsets.push(line.full.start());
            } else {
                let boundary = state.list_boundary_state();
                if boundary != ListBoundary::Blocked {
                    list_boundaries.push((line.full.start(), boundary));
                }
            }
        }
        state.process_line(line);
    }
    if collect_boundaries {
        if state.stack.len() == 1 {
            root_clean_offsets.push(source.len());
        } else {
            let boundary = state.list_boundary_state();
            if boundary != ListBoundary::Blocked {
                list_boundaries.push((source.len(), boundary));
            }
        }
    }
    let (doc, top_list_item_meta) = state.finish();
    BlockParseOutput {
        doc,
        root_clean_offsets,
        list_boundaries,
        top_list_item_meta,
        unclosed_frontmatter,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AlertContinuation {
    /// Not an alert, or the alert body has already started.
    Normal,
    /// The opening `> [!KIND]` line was just consumed and the next line may
    /// lazily continue into a body paragraph if no block opener interrupts it.
    AwaitingLazyBody,
}

enum OpenBlock {
    Document {
        children: Vec<Block>,
    },
    BlockQuote {
        start: usize,
        last_end: usize,
        marker_ranges: Vec<TextRange>,
        alert: Option<Alert>,
        alert_continuation: AlertContinuation,
        children: Vec<Block>,
    },
    List {
        start: usize,
        last_end: usize,
        kind: ListKind,
        tight: bool,
        all_after_first_are_one: bool,
        saw_blank_between_items: Option<usize>,
        items: Vec<ListItem>,
    },
    ListItem {
        start: usize,
        last_end: usize,
        marker: TextRange,
        item_kind: ListKind,
        content_col: usize,
        /// Required indentation relative to the enclosing container.
        indent_cols: usize,
        marker_width: usize,
        has_marker_ws: bool,
        has_same_line_container: bool,
        has_structural_child: bool,
        saw_blank_line: Option<usize>,
        ended_by_blank_on_empty: bool,
        saw_blank_between_children: bool,
        children: Vec<Block>,
    },
    FootnoteDef {
        start: usize,
        last_end: usize,
        label: String,
        label_range: TextRange,
        marker_range: TextRange,
        /// Required indentation relative to the enclosing container.
        indent_cols: usize,
        ended_with_blank: Option<usize>,
        children: Vec<Block>,
    },
    Paragraph {
        lines: Vec<ParagraphLine>,
    },
    FencedCode {
        start: usize,
        indent_cols: usize,
        fence_char: u8,
        fence_len: usize,
        open_fence: TextRange,
        info: String,
        info_range: Option<TextRange>,
        language: Option<String>,
        close_fence: Option<TextRange>,
        lines: Vec<CodeLine>,
    },
    IndentedCode {
        start: usize,
        lines: Vec<CodeLine>,
        trailing_blanks: Vec<CodeLine>,
        first_trailing_blank_start: Option<usize>,
    },
    HtmlBlock {
        start: usize,
        kind: HtmlBlockKind,
        lines: Vec<HtmlLine>,
        last_line_blank: Option<usize>,
    },
    Table {
        start: usize,
        alignments: Vec<Alignment>,
        header: TableRow,
        delimiter_range: TextRange,
        rows: Vec<TableRow>,
    },
}

impl OpenBlock {
    fn is_container(&self) -> bool {
        matches!(
            self,
            Self::Document { .. }
                | Self::BlockQuote { .. }
                | Self::List { .. }
                | Self::ListItem { .. }
                | Self::FootnoteDef { .. }
        )
    }
}

struct BlockParser<'a> {
    source: &'a str,
    options: Options,
    collect_boundaries: bool,
    stack: Vec<OpenBlock>,
    link_defs: BTreeMap<LabelKey, LinkDef>,
    footnote_defs: BTreeSet<LabelKey>,
    top_list_item_meta: Vec<TopListItemMeta>,
}

#[derive(Clone, Copy)]
struct ContainerMatch {
    matched_count: usize,
    all_containers_matched: bool,
}

enum OpenBlocksOutcome {
    /// A leaf block or empty container consumed the remainder of the line.
    Handled,
    /// Unparsed paragraph text remains on `cursor`.
    Remaining { closed_unmatched: bool },
}

impl<'a> BlockParser<'a> {
    fn new(
        source: &'a str,
        options: Options,
        collect_boundaries: bool,
    ) -> Self {
        Self {
            source,
            options,
            collect_boundaries,
            stack: vec![OpenBlock::Document {
                children: Vec::new(),
            }],
            link_defs: BTreeMap::new(),
            footnote_defs: BTreeSet::new(),
            top_list_item_meta: Vec::new(),
        }
    }

    /// Captures the exact stack boundary state for top-level list-item
    /// resynchronization at a non-root line start.
    fn list_boundary_state(&self) -> ListBoundary {
        match self.stack.get(1) {
            None => ListBoundary::Open { indent_limit: 4 },
            Some(OpenBlock::FencedCode { .. } | OpenBlock::HtmlBlock { .. }) => {
                ListBoundary::Blocked
            }
            Some(OpenBlock::Paragraph { .. }) => ListBoundary::OpenParagraph,
            Some(OpenBlock::List { .. }) => {
                let indent_limit = match self.stack.get(2) {
                    Some(OpenBlock::ListItem {
                        indent_cols,
                        ended_by_blank_on_empty,
                        ..
                    }) if !ended_by_blank_on_empty => (*indent_cols).min(4) as u8,
                    _ => 4,
                };
                ListBoundary::Open { indent_limit }
            }
            Some(
                OpenBlock::BlockQuote { .. }
                | OpenBlock::Table { .. }
                | OpenBlock::FootnoteDef { .. }
                | OpenBlock::IndentedCode { .. },
            ) => ListBoundary::Open { indent_limit: 4 },
            Some(OpenBlock::Document { .. } | OpenBlock::ListItem { .. }) => ListBoundary::Blocked,
        }
    }

    fn active_container_depth(
        &self,
        matched_count: usize,
        closed_unmatched: bool,
    ) -> usize {
        let limit = if closed_unmatched {
            self.stack.len()
        } else {
            matched_count.min(self.stack.len())
        };
        // Count logical nesting levels (`BlockQuote`, `ListItem`,
        // `FootnoteDef`) rather than counting `List` separately from its
        // `ListItem`, so sibling items in a list at depth `MAX_CONTAINER_DEPTH`
        // are not rejected after the first item opens.
        self.stack[1..limit]
            .iter()
            .filter(|b| {
                matches!(
                    b,
                    OpenBlock::BlockQuote { .. }
                        | OpenBlock::ListItem { .. }
                        | OpenBlock::FootnoteDef { .. }
                )
            })
            .count()
    }

    /// Returns true if a new footnote definition may open at the current
    /// container depth. Replacing an immediately enclosing footnote definition
    /// does not increase nesting depth.
    fn can_open_footnote(
        &self,
        matched_count: usize,
        closed_unmatched: bool,
    ) -> bool {
        let depth = self.active_container_depth(matched_count, closed_unmatched);
        let tip = if closed_unmatched {
            self.stack.last()
        } else {
            self.stack.get(matched_count.saturating_sub(1))
        };
        let effective = if matches!(tip, Some(OpenBlock::FootnoteDef { .. })) {
            depth.saturating_sub(1)
        } else {
            depth
        };
        effective < MAX_CONTAINER_DEPTH
    }

    /// Closes any unmatched open blocks above `matched_count`. When opening a
    /// non-list-item block, also closes any trailing `OpenBlock::List` whose
    /// last item has already closed so a `List` never holds a non-item child
    /// on the stack.
    fn close_unmatched_for_block(
        &mut self,
        matched_count: usize,
        is_list_item: bool,
    ) {
        self.close_to(matched_count.min(self.stack.len()));
        if !is_list_item {
            while matches!(self.stack.last(), Some(OpenBlock::List { .. })) {
                self.close_to(self.stack.len() - 1);
            }
        }
    }

    fn process_line(
        &mut self,
        line: LineSpan,
    ) {
        let mut cursor = LineCursor::new(
            self.source,
            line.full.start(),
            line.content.end(),
            line.full.end(),
        );

        let mut matched = self.match_open_containers(&mut cursor);

        if self.continue_open_leaf(&mut matched, &mut cursor) {
            return;
        }

        if cursor.is_blank() {
            self.close_to(matched.matched_count);
            self.record_blank_line_on_tip(cursor.line_start);
            return;
        }

        if self.try_convert_paragraph_on_underline(matched, cursor) {
            return;
        }

        match self.try_open_blocks(matched, &mut cursor) {
            OpenBlocksOutcome::Handled => {}
            OpenBlocksOutcome::Remaining { closed_unmatched } => {
                self.append_or_open_paragraph(matched, closed_unmatched, &mut cursor);
            }
        }
    }

    fn match_open_containers(
        &mut self,
        cursor: &mut LineCursor<'_>,
    ) -> ContainerMatch {
        let mut matched_count = 1usize; // Document always matches.
        let stack_len = self.stack.len();
        let mut idx = 1usize;
        while idx < stack_len {
            match &mut self.stack[idx] {
                OpenBlock::BlockQuote {
                    marker_ranges,
                    last_end,
                    alert_continuation,
                    ..
                } => {
                    if let Some(marker) = try_consume_blockquote(cursor) {
                        marker_ranges.push(marker);
                        *last_end = (*last_end).max(cursor.content_end);
                        *alert_continuation = AlertContinuation::Normal;
                        matched_count = idx + 1;
                    } else {
                        break;
                    }
                }
                OpenBlock::List { .. } => {
                    matched_count = idx + 1;
                }
                OpenBlock::ListItem {
                    indent_cols,
                    saw_blank_line,
                    ended_by_blank_on_empty,
                    children,
                    last_end,
                    ..
                } => {
                    if *ended_by_blank_on_empty {
                        break;
                    }
                    if cursor.is_blank() {
                        if children.is_empty() && idx + 1 == stack_len {
                            // An empty list item cannot span across a blank
                            // line into subsequent blocks (CommonMark 5.2),
                            // while the blank line still separates sibling
                            // items (CommonMark 5.3).
                            *ended_by_blank_on_empty = true;
                            saw_blank_line.get_or_insert(cursor.line_start);
                        }
                        cursor.consume_columns(*indent_cols);
                        matched_count = idx + 1;
                    } else {
                        let (_, indent) = cursor.peek_indent();
                        if indent >= *indent_cols {
                            cursor.consume_columns(*indent_cols);
                            *last_end = (*last_end).max(cursor.content_end);
                            matched_count = idx + 1;
                        } else {
                            break;
                        }
                    }
                }
                OpenBlock::FootnoteDef { indent_cols, .. } => {
                    if cursor.is_blank() {
                        cursor.consume_columns(*indent_cols);
                        matched_count = idx + 1;
                    } else {
                        let (_, indent) = cursor.peek_indent();
                        if indent >= *indent_cols {
                            cursor.consume_columns(*indent_cols);
                            matched_count = idx + 1;
                        } else {
                            break;
                        }
                    }
                }
                _ => break, // Leaf block reached.
            }
            idx += 1;
        }

        let all_containers_matched = matched_count == self.stack.len()
            || (matched_count + 1 == self.stack.len() && !self.stack[matched_count].is_container());
        ContainerMatch {
            matched_count,
            all_containers_matched,
        }
    }

    fn continue_open_leaf(
        &mut self,
        matched: &mut ContainerMatch,
        cursor: &mut LineCursor<'_>,
    ) -> bool {
        if !matched.all_containers_matched || self.stack.last().expect("doc").is_container() {
            return false;
        }
        let tip_idx = self.stack.len() - 1;
        match &self.stack[tip_idx] {
            OpenBlock::FencedCode { .. } => self.continue_fenced_code(tip_idx, cursor),
            OpenBlock::HtmlBlock { .. } => {
                self.continue_html_block(tip_idx, cursor);
                true
            }
            OpenBlock::IndentedCode { .. } => {
                if self.continue_indented_code(tip_idx, cursor) {
                    return true;
                }
                matched.matched_count = matched.matched_count.min(self.stack.len());
                false
            }
            OpenBlock::Table { .. } => {
                let can_open_container =
                    self.active_container_depth(matched.matched_count, false) < MAX_CONTAINER_DEPTH;
                let can_open_footnote = self.can_open_footnote(matched.matched_count, false);
                if self.continue_table(tip_idx, cursor, can_open_container, can_open_footnote) {
                    return true;
                }
                matched.matched_count = matched.matched_count.min(self.stack.len());
                false
            }
            OpenBlock::Paragraph { .. } => false,
            _ => false,
        }
    }

    fn try_convert_paragraph_on_underline(
        &mut self,
        matched: ContainerMatch,
        cursor: LineCursor<'_>,
    ) -> bool {
        if !matched.all_containers_matched
            || !matches!(self.stack.last(), Some(OpenBlock::Paragraph { .. }))
        {
            return false;
        }
        let (_, indent) = cursor.peek_indent();
        if indent > 3 {
            return false;
        }
        let mut probe = cursor;
        probe.skip_ws();
        if self.options.tables
            && let Some(alignments) = parse_delimiter_row(probe.rest())
            && self.try_convert_paragraph_to_table(
                alignments,
                TextRange::new(probe.byte, probe.content_end),
            )
        {
            return true;
        }
        if let Some((level, underline)) = parse_setext_underline(probe.rest(), probe.byte)
            && self.try_convert_paragraph_to_setext(level, underline, cursor.content_end)
        {
            return true;
        }
        false
    }

    fn try_open_blocks(
        &mut self,
        matched: ContainerMatch,
        cursor: &mut LineCursor<'_>,
    ) -> OpenBlocksOutcome {
        let tip_is_paragraph = matches!(self.stack.last(), Some(OpenBlock::Paragraph { .. }));
        let tip_is_lazy_alert = matches!(
            self.stack.last(),
            Some(OpenBlock::BlockQuote {
                alert_continuation: AlertContinuation::AwaitingLazyBody,
                ..
            })
        );
        let tip_accepts_lazy = tip_is_paragraph || tip_is_lazy_alert;
        let mut closed_unmatched = false;

        loop {
            // Paragraph interruption rules only apply when we are still inside
            // the paragraph's own matched container.
            let interrupting_paragraph =
                matched.all_containers_matched && tip_is_paragraph && !closed_unmatched;
            let (non_ws, indent) = cursor.peek_indent();
            let rest = &self.source[non_ws..cursor.content_end];

            // Indented code block (4+ columns indent) cannot interrupt a
            // paragraph (including a lazy continuation).
            if indent >= 4 {
                if tip_accepts_lazy && !closed_unmatched {
                    break;
                }
                if !closed_unmatched {
                    self.close_unmatched_for_block(matched.matched_count, false);
                }
                let start = cursor.byte;
                cursor.consume_columns(4);
                self.stack.push(OpenBlock::IndentedCode {
                    start,
                    lines: vec![CodeLine {
                        range: TextRange::new(cursor.byte, cursor.full_end),
                        synthesized_spaces: cursor.virtual_spaces,
                    }],
                    trailing_blanks: Vec::new(),
                    first_trailing_blank_start: None,
                });
                return OpenBlocksOutcome::Handled;
            }

            // BlockQuote `>`.
            if self.active_container_depth(matched.matched_count, closed_unmatched)
                < MAX_CONTAINER_DEPTH
                && let Some(marker) = try_consume_blockquote(cursor)
            {
                if !closed_unmatched {
                    self.close_unmatched_for_block(matched.matched_count, false);
                    closed_unmatched = true;
                }
                let alert = if self.options.alerts {
                    try_parse_blockquote_alert(cursor)
                } else {
                    None
                };
                let is_alert = alert.is_some();
                self.stack.push(OpenBlock::BlockQuote {
                    start: marker.start(),
                    last_end: cursor.content_end,
                    marker_ranges: vec![marker],
                    alert,
                    alert_continuation: if is_alert {
                        AlertContinuation::AwaitingLazyBody
                    } else {
                        AlertContinuation::Normal
                    },
                    children: Vec::new(),
                });
                if is_alert || cursor.is_blank() {
                    return OpenBlocksOutcome::Handled;
                }
                continue;
            }

            // ATX Heading `#`.
            if let Some(atx) = parse_atx_heading(rest, non_ws, self.options) {
                if !closed_unmatched {
                    self.close_unmatched_for_block(matched.matched_count, false);
                }
                let lines = if atx.content.is_empty() {
                    Vec::new()
                } else {
                    vec![TextLine {
                        range: atx.content,
                        synthesized_spaces: 0,
                    }]
                };
                let block = Block {
                    range: TextRange::new(atx.marker.start(), atx.end),
                    kind: BlockKind::Heading {
                        level: atx.level,
                        style: HeadingStyle::Atx,
                        marker: atx.marker,
                        content: atx.content,
                        lines,
                        closing_marker: atx.closing_marker,
                        attributes: atx.attributes,
                        inlines: Vec::new(),
                    },
                };
                self.push_block_to_tip(block, None);
                return OpenBlocksOutcome::Handled;
            }

            // Fenced code block (```` ``` ```` or `~~~`).
            if let Some(fence) = parse_code_fence_open(rest, non_ws, indent) {
                if !closed_unmatched {
                    self.close_unmatched_for_block(matched.matched_count, false);
                }
                // Preserve the opening line's leading indentation (after any
                // enclosing container prefixes) because it determines how much
                // indentation is stripped from every code body line.
                let open_fence = TextRange::new(cursor.byte, cursor.content_end);
                self.stack.push(OpenBlock::FencedCode {
                    start: cursor.byte,
                    indent_cols: fence.indent_cols,
                    fence_char: fence.fence_char,
                    fence_len: fence.fence_len,
                    open_fence,
                    info: fence.info,
                    info_range: fence.info_range,
                    language: fence.language,
                    close_fence: None,
                    lines: Vec::new(),
                });
                return OpenBlocksOutcome::Handled;
            }

            // HTML block (types 1..=7; type 7 cannot interrupt a paragraph).
            if let Some(html_kind) =
                detect_html_block_start(rest, tip_accepts_lazy && !closed_unmatched)
            {
                if !closed_unmatched {
                    self.close_unmatched_for_block(matched.matched_count, false);
                }
                let line = HtmlLine {
                    range: TextRange::new(cursor.byte, cursor.content_end),
                    synthesized_spaces: cursor.virtual_spaces,
                };
                let ends_immediately = html_block_ends_on_line(html_kind, cursor.rest());
                self.stack.push(OpenBlock::HtmlBlock {
                    start: cursor.byte,
                    kind: html_kind,
                    lines: vec![line],
                    last_line_blank: None,
                });
                if ends_immediately {
                    self.close_to(self.stack.len() - 1);
                }
                return OpenBlocksOutcome::Handled;
            }

            // Thematic break (`---`, `***`, `___`). Must be checked BEFORE
            // bullet list markers so `- - -` and `* * *` parse as rules.
            if let Some(marker) = parse_thematic_break(rest, non_ws) {
                if !closed_unmatched {
                    self.close_unmatched_for_block(matched.matched_count, false);
                }
                let block = Block {
                    range: TextRange::new(marker.start(), cursor.content_end.max(marker.end())),
                    kind: BlockKind::ThematicBreak { marker },
                };
                self.push_block_to_tip(block, None);
                return OpenBlocksOutcome::Handled;
            }

            // Footnote definition (`[^label]:`). Footnote definitions cannot
            // directly nest inside another footnote definition; close an
            // immediately enclosing footnote so the new one opens as a sibling.
            if self.options.footnotes
                && self.can_open_footnote(matched.matched_count, closed_unmatched)
            {
                let mut fn_cursor = *cursor;
                if let Some(fmatch) = try_consume_footnote_def(&mut fn_cursor) {
                    if !closed_unmatched {
                        self.close_unmatched_for_block(matched.matched_count, false);
                        closed_unmatched = true;
                    }
                    if matches!(self.stack.last(), Some(OpenBlock::FootnoteDef { .. })) {
                        self.close_to(self.stack.len() - 1);
                    }
                    *cursor = fn_cursor;
                    self.stack.push(OpenBlock::FootnoteDef {
                        start: fmatch.marker_range.start(),
                        last_end: fmatch.marker_range.end(),
                        label: fmatch.label,
                        label_range: fmatch.label_range,
                        marker_range: fmatch.marker_range,
                        indent_cols: fmatch.indent_cols,
                        ended_with_blank: None,
                        children: Vec::new(),
                    });
                    if cursor.is_blank() {
                        return OpenBlocksOutcome::Handled;
                    }
                    continue;
                }
            }

            // List item (`-`, `*`, `+`, `1.`, `1)`).
            if self.active_container_depth(matched.matched_count, closed_unmatched)
                < MAX_CONTAINER_DEPTH
            {
                let mut list_cursor = *cursor;
                if let Some(lmatch) =
                    try_consume_list_marker(&mut list_cursor, interrupting_paragraph)
                {
                    if !closed_unmatched {
                        self.close_unmatched_for_block(matched.matched_count, true);
                        closed_unmatched = true;
                    }
                    *cursor = list_cursor;
                    self.ensure_compatible_list(lmatch.kind, lmatch.marker.start());
                    let has_same_line_container = self.stack.iter().any(|b| match b {
                        OpenBlock::ListItem { marker, .. } => marker.start() >= cursor.line_start,
                        OpenBlock::FootnoteDef { marker_range, .. } => {
                            marker_range.start() >= cursor.line_start
                        }
                        _ => false,
                    });
                    self.stack.push(OpenBlock::ListItem {
                        start: lmatch.marker.start(),
                        last_end: cursor.content_end,
                        marker: lmatch.marker,
                        item_kind: lmatch.kind,
                        content_col: lmatch.content_col,
                        indent_cols: lmatch.indent_cols,
                        marker_width: lmatch.marker_width,
                        has_marker_ws: lmatch.has_marker_ws,
                        has_same_line_container,
                        has_structural_child: false,
                        saw_blank_line: None,
                        ended_by_blank_on_empty: false,
                        saw_blank_between_children: false,
                        children: Vec::new(),
                    });
                    if cursor.is_blank() {
                        return OpenBlocksOutcome::Handled;
                    }
                    continue;
                }
            }

            break;
        }

        OpenBlocksOutcome::Remaining { closed_unmatched }
    }

    fn append_or_open_paragraph(
        &mut self,
        matched: ContainerMatch,
        closed_unmatched: bool,
        cursor: &mut LineCursor<'_>,
    ) {
        if !closed_unmatched && matches!(self.stack.last(), Some(OpenBlock::Paragraph { .. })) {
            let line = consume_paragraph_line(cursor, !matched.all_containers_matched);
            if let Some(OpenBlock::Paragraph { lines }) = self.stack.last_mut() {
                lines.push(line);
            }
            self.update_ancestor_ends(cursor.content_end);
            return;
        }
        if !closed_unmatched
            && let Some(OpenBlock::BlockQuote {
                alert_continuation, ..
            }) = self.stack.last_mut()
            && *alert_continuation == AlertContinuation::AwaitingLazyBody
        {
            *alert_continuation = AlertContinuation::Normal;
            let line = consume_paragraph_line(cursor, !matched.all_containers_matched);
            if !line.range.is_empty() {
                self.stack.push(OpenBlock::Paragraph { lines: vec![line] });
                self.update_ancestor_ends(cursor.content_end);
            }
            return;
        }

        if !closed_unmatched {
            self.close_unmatched_for_block(matched.matched_count, false);
        }
        let line = consume_paragraph_line(cursor, false);
        if !line.range.is_empty() {
            self.stack.push(OpenBlock::Paragraph { lines: vec![line] });
            self.update_ancestor_ends(cursor.content_end);
        }
    }

    fn continue_fenced_code(
        &mut self,
        tip_idx: usize,
        cursor: &mut LineCursor<'_>,
    ) -> bool {
        let OpenBlock::FencedCode {
            indent_cols,
            fence_char,
            fence_len,
            close_fence,
            lines,
            ..
        } = &mut self.stack[tip_idx]
        else {
            return false;
        };
        let (_, indent) = cursor.peek_indent();
        if indent <= 3 {
            let mut probe = *cursor;
            probe.skip_ws();
            if parse_code_fence_close(probe.rest(), probe.byte, *fence_char, *fence_len).is_some() {
                *close_fence = Some(TextRange::new(cursor.byte, cursor.content_end));
                self.close_to(tip_idx);
                return true;
            }
        }
        cursor.consume_columns(*indent_cols);
        let code_range = TextRange::new(cursor.byte, cursor.full_end);
        lines.push(CodeLine {
            range: code_range,
            synthesized_spaces: cursor.virtual_spaces,
        });
        true
    }

    fn continue_html_block(
        &mut self,
        tip_idx: usize,
        cursor: &LineCursor<'_>,
    ) {
        let OpenBlock::HtmlBlock {
            kind,
            lines,
            last_line_blank,
            ..
        } = &mut self.stack[tip_idx]
        else {
            return;
        };
        let k = *kind;
        if cursor.is_blank() && matches!(k, HtmlBlockKind::BlockTag | HtmlBlockKind::CompleteTag) {
            self.close_to(tip_idx);
            self.record_blank_line_on_tip(cursor.line_start);
            return;
        }
        if cursor.is_blank() {
            last_line_blank.get_or_insert(cursor.line_start);
        } else {
            *last_line_blank = None;
        }
        let line = HtmlLine {
            range: TextRange::new(cursor.byte, cursor.content_end),
            synthesized_spaces: cursor.virtual_spaces,
        };
        let ends = html_block_ends_on_line(k, cursor.rest());
        lines.push(line);
        if ends {
            self.close_to(tip_idx);
        }
    }

    fn continue_indented_code(
        &mut self,
        tip_idx: usize,
        cursor: &mut LineCursor<'_>,
    ) -> bool {
        let OpenBlock::IndentedCode {
            lines,
            trailing_blanks,
            first_trailing_blank_start,
            ..
        } = &mut self.stack[tip_idx]
        else {
            return false;
        };
        if cursor.is_blank() {
            first_trailing_blank_start.get_or_insert(cursor.line_start);
            cursor.consume_columns(4);
            trailing_blanks.push(CodeLine {
                range: TextRange::new(cursor.byte, cursor.full_end),
                synthesized_spaces: cursor.virtual_spaces,
            });
            return true;
        }
        let (_, indent) = cursor.peek_indent();
        if indent >= 4 {
            cursor.consume_columns(4);
            lines.append(trailing_blanks);
            *first_trailing_blank_start = None;
            lines.push(CodeLine {
                range: TextRange::new(cursor.byte, cursor.full_end),
                synthesized_spaces: cursor.virtual_spaces,
            });
            return true;
        }
        self.close_to(tip_idx);
        false
    }

    fn continue_table(
        &mut self,
        tip_idx: usize,
        cursor: &LineCursor<'_>,
        can_open_container: bool,
        can_open_footnote: bool,
    ) -> bool {
        if cursor.is_blank() {
            self.close_to(tip_idx);
            self.record_blank_line_on_tip(cursor.line_start);
            return true;
        }
        if !self.line_interrupts_table(cursor, can_open_container, can_open_footnote) {
            let expected_cols = match &self.stack[tip_idx] {
                OpenBlock::Table { alignments, .. } => alignments.len(),
                _ => return false,
            };
            if let Some(row) = try_parse_table_row(cursor.rest(), cursor.byte, expected_cols) {
                if let OpenBlock::Table { rows, .. } = &mut self.stack[tip_idx] {
                    rows.push(row);
                }
                return true;
            }
        }
        self.close_to(tip_idx);
        false
    }

    fn line_interrupts_table(
        &self,
        cursor: &LineCursor<'_>,
        can_open_container: bool,
        can_open_footnote: bool,
    ) -> bool {
        let (non_ws, indent) = cursor.peek_indent();
        if indent >= 4 {
            return true;
        }
        let rest = &self.source[non_ws..cursor.content_end];
        if parse_atx_heading(rest, non_ws, self.options).is_some()
            || parse_code_fence_open(rest, non_ws, indent).is_some()
            || parse_thematic_break(rest, non_ws).is_some()
            || detect_html_block_start(rest, false).is_some()
        {
            return true;
        }
        if self.options.footnotes && can_open_footnote {
            let mut fn_probe = *cursor;
            if try_consume_footnote_def(&mut fn_probe).is_some() {
                return true;
            }
        }
        if !can_open_container {
            return false;
        }
        let mut probe = *cursor;
        if try_consume_blockquote(&mut probe).is_some() {
            return true;
        }
        let mut list_probe = *cursor;
        try_consume_list_marker(&mut list_probe, false).is_some()
    }

    fn try_convert_paragraph_to_table(
        &mut self,
        alignments: Vec<Alignment>,
        delimiter_range: TextRange,
    ) -> bool {
        let Some(OpenBlock::Paragraph { lines }) = self.stack.last() else {
            return false;
        };
        let Some(&last_line) = lines.last() else {
            return false;
        };
        if last_line.lazy || last_line.indent > 3 {
            return false;
        }
        // Check the candidate header line's cell count first so mismatched
        // delimiter rows never repeatedly re-scan preceding link definitions.
        let header_str = last_line.range.slice(self.source);
        if count_row_cells(header_str) != alignments.len() {
            return false;
        }
        let (defs, remaining) = extract_link_reference_definitions(self.source, lines);
        let Some(&header_line) = remaining.last() else {
            return false;
        };
        let header_start = header_line.after_container;
        let header_end = header_line.range.end();
        let Some(header) = try_parse_table_row(
            &self.source[header_start..header_end],
            header_start,
            alignments.len(),
        ) else {
            return false;
        };
        let start = header_start;
        let prefix = remaining[..remaining.len() - 1].to_vec();
        self.stack.pop();
        for def in defs {
            self.register_link_def(def);
        }
        if !prefix.is_empty() {
            self.emit_paragraph(&prefix);
        }
        self.stack.push(OpenBlock::Table {
            start,
            alignments,
            header,
            delimiter_range,
            rows: Vec::new(),
        });
        true
    }

    fn try_convert_paragraph_to_setext(
        &mut self,
        level: HeadingLevel,
        underline: TextRange,
        underline_line_end: usize,
    ) -> bool {
        let Some(OpenBlock::Paragraph { lines }) = self.stack.last() else {
            return false;
        };
        let (defs, remaining) = extract_link_reference_definitions(self.source, lines);
        if remaining.is_empty() {
            // The paragraph consisted solely of link reference definitions;
            // keep it on the stack so paragraph interruption rules remain in
            // force while the current line is re-evaluated (e.g. `---` closes
            // it as a thematic break, while `-` stays paragraph text).
            return false;
        }
        let heading_lines = build_text_lines(self.source, remaining);
        self.stack.pop();
        for def in defs {
            self.register_link_def(def);
        }
        let content_start = heading_lines.first().expect("non-empty").range.start();
        let content_end = heading_lines.last().expect("non-empty").range.end();
        let heading = Block {
            range: TextRange::new(content_start, underline_line_end.max(underline.end())),
            kind: BlockKind::Heading {
                level,
                style: HeadingStyle::Setext,
                marker: underline,
                content: TextRange::new(content_start, content_end.max(content_start)),
                lines: heading_lines,
                closing_marker: None,
                attributes: None,
                inlines: Vec::new(),
            },
        };
        self.push_block_to_tip(heading, None);
        true
    }

    fn emit_paragraph(
        &mut self,
        raw_lines: &[ParagraphLine],
    ) {
        if raw_lines.is_empty() {
            return;
        }
        let lines = build_text_lines(self.source, raw_lines);
        let p_start = lines.first().expect("non-empty").range.start();
        let p_end = lines.last().expect("non-empty").range.end();
        let range = TextRange::new(p_start, p_end.max(p_start));
        self.push_block_to_tip(
            Block {
                range,
                kind: BlockKind::Paragraph {
                    lines,
                    inlines: Vec::new(),
                },
            },
            None,
        );
    }

    fn ensure_compatible_list(
        &mut self,
        kind: ListKind,
        start: usize,
    ) {
        if let Some(OpenBlock::List {
            kind: existing,
            tight,
            saw_blank_between_items,
            ..
        }) = self.stack.last_mut()
        {
            if lists_compatible(*existing, kind) {
                if saw_blank_between_items.is_some() {
                    *tight = false;
                    *saw_blank_between_items = None;
                }
                return;
            }
            self.close_to(self.stack.len() - 1);
        }
        self.stack.push(OpenBlock::List {
            start,
            last_end: start,
            kind,
            tight: true,
            all_after_first_are_one: true,
            saw_blank_between_items: None,
            items: Vec::new(),
        });
    }

    fn record_blank_line_on_tip(
        &mut self,
        line_start: usize,
    ) {
        match self.stack.last_mut() {
            Some(OpenBlock::ListItem {
                saw_blank_line,
                children,
                ..
            }) if !children.is_empty() => {
                saw_blank_line.get_or_insert(line_start);
            }
            Some(OpenBlock::List {
                saw_blank_between_items,
                items,
                ..
            }) if !items.is_empty() => {
                saw_blank_between_items.get_or_insert(line_start);
            }
            Some(OpenBlock::FootnoteDef {
                ended_with_blank, ..
            }) => {
                ended_with_blank.get_or_insert(line_start);
            }
            _ => {}
        }
    }

    fn update_ancestor_ends(
        &mut self,
        end: usize,
    ) {
        for block in &mut self.stack {
            match block {
                OpenBlock::BlockQuote { last_end, .. }
                | OpenBlock::List { last_end, .. }
                | OpenBlock::ListItem { last_end, .. }
                | OpenBlock::FootnoteDef { last_end, .. } => {
                    *last_end = (*last_end).max(end);
                }
                _ => {}
            }
        }
    }

    fn register_link_def(
        &mut self,
        def: LinkDef,
    ) {
        self.link_defs
            .entry(def.normalized_label.clone())
            .or_insert_with(|| def.clone());
        self.push_block_to_tip(
            Block {
                range: def.range,
                kind: BlockKind::LinkDefinition(def),
            },
            None,
        );
    }

    fn push_block_to_tip(
        &mut self,
        block: Block,
        ended_with_blank: Option<usize>,
    ) {
        let block_end = block.range.end();
        match self.stack.last_mut().expect("document on stack") {
            OpenBlock::Document { children } => children.push(block),
            OpenBlock::BlockQuote {
                children, last_end, ..
            } => {
                *last_end = (*last_end).max(block_end);
                children.push(block);
            }
            OpenBlock::ListItem {
                children,
                has_structural_child,
                saw_blank_line,
                saw_blank_between_children,
                last_end,
                ..
            } => {
                // Link reference definitions are non-structural metadata; keep
                // `saw_blank_line` and `has_structural_child` unchanged across
                // them per CommonMark 4.7 and 5.3 (example 317).
                if !matches!(block.kind, BlockKind::LinkDefinition(_)) {
                    if saw_blank_line.is_some() && *has_structural_child {
                        *saw_blank_between_children = true;
                    }
                    *has_structural_child = true;
                    *saw_blank_line = ended_with_blank;
                }
                *last_end = (*last_end).max(block_end);
                children.push(block);
            }
            OpenBlock::FootnoteDef {
                children,
                last_end,
                ended_with_blank: fn_blank,
                ..
            } => {
                *last_end = (*last_end).max(block_end);
                *fn_blank = ended_with_blank;
                children.push(block);
            }
            OpenBlock::List { .. } => {
                self.close_to(self.stack.len() - 1);
                self.push_block_to_tip(block, ended_with_blank);
                return;
            }
            _ => unreachable!("blocks are only pushed onto containers"),
        }
        self.update_ancestor_ends(block_end);
    }

    fn close_to(
        &mut self,
        target_len: usize,
    ) {
        while self.stack.len() > target_len {
            let open = self.stack.pop().expect("non-empty stack");
            self.finalize_open(open);
        }
    }

    fn finalize_open(
        &mut self,
        open: OpenBlock,
    ) {
        match open {
            OpenBlock::Document { .. } => unreachable!("document is never closed by close_to"),
            OpenBlock::Paragraph { lines } => {
                let (defs, remaining) = extract_link_reference_definitions(self.source, &lines);
                for def in defs {
                    self.register_link_def(def);
                }
                self.emit_paragraph(remaining);
            }
            OpenBlock::BlockQuote {
                start,
                last_end,
                marker_ranges,
                alert,
                children,
                ..
            } => {
                let end = children
                    .last()
                    .map(|c| c.range.end())
                    .into_iter()
                    .chain(marker_ranges.last().map(|m| m.end()))
                    .chain(alert.map(|a| a.marker.end()))
                    .chain(std::iter::once(last_end))
                    .max()
                    .unwrap_or(start);
                self.push_block_to_tip(
                    Block {
                        range: TextRange::new(start, end.max(start)),
                        kind: BlockKind::BlockQuote {
                            marker_ranges,
                            alert,
                            children,
                        },
                    },
                    None,
                );
            }
            OpenBlock::ListItem {
                start,
                last_end,
                marker,
                item_kind,
                content_col,
                indent_cols,
                marker_width,
                has_marker_ws,
                has_same_line_container,
                saw_blank_line,
                saw_blank_between_children,
                mut children,
                ..
            } => {
                let task = if self.options.task_lists {
                    extract_task_marker(
                        self.source,
                        &mut children,
                        self.options.extended_task_lists,
                    )
                } else {
                    None
                };
                let end = children
                    .last()
                    .map(|c| c.range.end())
                    .into_iter()
                    .chain(task.map(|t| t.range.end()))
                    .chain(std::iter::once(marker.end()))
                    .chain(std::iter::once(last_end))
                    .max()
                    .unwrap_or(start);
                let item = ListItem {
                    range: TextRange::new(start, end.max(start)),
                    marker,
                    content_col,
                    indent_cols,
                    marker_width,
                    has_marker_ws,
                    has_same_line_container,
                    task,
                    children,
                };
                if self.collect_boundaries && self.stack.len() == 2 {
                    self.top_list_item_meta.push(TopListItemMeta {
                        marker_start: marker.start(),
                        item_kind,
                        has_internal_blank: saw_blank_between_children,
                        trailing_blank_start: saw_blank_line,
                    });
                }
                if let Some(OpenBlock::List {
                    items,
                    tight,
                    all_after_first_are_one,
                    saw_blank_between_items,
                    last_end: list_end,
                    ..
                }) = self.stack.last_mut()
                {
                    if saw_blank_between_children {
                        *tight = false;
                    }
                    if let Some(blank_start) = saw_blank_line {
                        saw_blank_between_items.get_or_insert(blank_start);
                    }
                    if !items.is_empty() && !matches!(item_kind, ListKind::Ordered { start: 1, .. })
                    {
                        *all_after_first_are_one = false;
                    }
                    *list_end = (*list_end).max(item.range.end());
                    items.push(item);
                }
            }
            OpenBlock::List {
                start,
                last_end,
                kind,
                tight,
                all_after_first_are_one,
                saw_blank_between_items,
                items,
            } => {
                let end = items
                    .last()
                    .map(|i| i.range.end())
                    .unwrap_or(last_end)
                    .max(start);
                let auto_numbered = matches!(
                    kind,
                    ListKind::Ordered { start, .. }
                        if line_chain::ordered_list_uses_auto_number(
                            start,
                            items.len(),
                            || all_after_first_are_one,
                        )
                );
                self.push_block_to_tip(
                    Block {
                        range: TextRange::new(start, end),
                        kind: BlockKind::List {
                            kind,
                            tight,
                            auto_numbered,
                            items,
                        },
                    },
                    saw_blank_between_items,
                );
            }
            OpenBlock::FootnoteDef {
                start,
                last_end,
                label,
                label_range,
                marker_range,
                ended_with_blank,
                children,
                ..
            } => {
                self.footnote_defs.insert(LabelKey::new(&label));
                let end = children
                    .last()
                    .map(|c| c.range.end())
                    .into_iter()
                    .chain(std::iter::once(marker_range.end()))
                    .chain(std::iter::once(last_end))
                    .max()
                    .unwrap_or(start);
                self.push_block_to_tip(
                    Block {
                        range: TextRange::new(start, end.max(start)),
                        kind: BlockKind::FootnoteDefinition {
                            label,
                            label_range,
                            marker_range,
                            children,
                        },
                    },
                    ended_with_blank,
                );
            }
            OpenBlock::FencedCode {
                start,
                fence_char,
                fence_len,
                open_fence,
                info,
                info_range,
                language,
                close_fence,
                lines,
                ..
            } => {
                let end = close_fence
                    .map(|cf| cf.end())
                    .or_else(|| lines.last().map(|l| l.range.end()))
                    .unwrap_or(open_fence.end())
                    .max(start);
                self.push_block_to_tip(
                    Block {
                        range: TextRange::new(start, end),
                        kind: BlockKind::CodeBlock {
                            kind: CodeBlockKind::Fenced {
                                fence_char,
                                fence_len,
                                open_fence,
                                info,
                                info_range,
                                language,
                                close_fence,
                            },
                            lines: CodeLines::new(lines),
                        },
                    },
                    None,
                );
            }
            OpenBlock::IndentedCode {
                start,
                lines,
                first_trailing_blank_start,
                ..
            } => {
                let end = lines.last().map_or(start, |l| l.range.end()).max(start);
                self.push_block_to_tip(
                    Block {
                        range: TextRange::new(start, end),
                        kind: BlockKind::CodeBlock {
                            kind: CodeBlockKind::Indented,
                            lines: CodeLines::new(lines),
                        },
                    },
                    first_trailing_blank_start,
                );
            }
            OpenBlock::HtmlBlock {
                start,
                kind,
                lines,
                last_line_blank,
            } => {
                let end = lines.last().map_or(start, |l| l.range.end()).max(start);
                self.push_block_to_tip(
                    Block {
                        range: TextRange::new(start, end),
                        kind: BlockKind::HtmlBlock { kind, lines },
                    },
                    last_line_blank,
                );
            }
            OpenBlock::Table {
                start,
                alignments,
                header,
                delimiter_range,
                rows,
            } => {
                let end = rows
                    .last()
                    .map(|r| r.range.end())
                    .unwrap_or(delimiter_range.end())
                    .max(start);
                self.push_block_to_tip(
                    Block {
                        range: TextRange::new(start, end),
                        kind: BlockKind::Table {
                            alignments,
                            header,
                            delimiter_range,
                            rows,
                        },
                    },
                    None,
                );
            }
        }
    }

    fn finish(mut self) -> (BlockDocument, Vec<TopListItemMeta>) {
        self.close_to(1);
        let Some(OpenBlock::Document { children }) = self.stack.pop() else {
            unreachable!("document frame missing");
        };
        (
            BlockDocument {
                blocks: children,
                link_defs: self.link_defs,
                footnote_defs: self.footnote_defs,
            },
            self.top_list_item_meta,
        )
    }
}

fn consume_paragraph_line(
    cursor: &mut LineCursor<'_>,
    lazy: bool,
) -> ParagraphLine {
    let after_container = cursor.byte;
    let virtual_spaces = cursor.virtual_spaces;
    let (_, indent) = cursor.peek_indent();
    cursor.skip_ws();
    ParagraphLine {
        range: TextRange::new(cursor.byte, cursor.content_end),
        after_container,
        virtual_spaces,
        full_end: cursor.full_end,
        indent,
        lazy,
    }
}

/// Converts accumulated paragraph or Setext heading lines into `TextLine`
/// records: the first line strips 0..=3 block indentation, continuation lines
/// preserve post-container whitespace and partial-tab virtual spaces for inline
/// code spans and raw HTML, and the last line trims trailing spaces/tabs per
/// CommonMark 4.8.
fn build_text_lines(
    source: &str,
    raw_lines: &[ParagraphLine],
) -> Vec<TextLine> {
    let mut out = Vec::with_capacity(raw_lines.len());
    for (idx, &line) in raw_lines.iter().enumerate() {
        if idx == 0 {
            out.push(TextLine {
                range: line.range,
                synthesized_spaces: 0,
            });
        } else {
            out.push(TextLine {
                range: TextRange::new(line.after_container, line.range.end()),
                synthesized_spaces: line.virtual_spaces,
            });
        }
    }
    if let Some(last) = out.last_mut() {
        let trimmed_len = last.range.slice(source).trim_end_matches([' ', '\t']).len();
        last.range = TextRange::new(last.range.start(), last.range.start() + trimmed_len);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::frontmatter_end;
    use super::leading_frontmatter;
    use super::line_container_chain;
    use super::line_container_prefix;
    use super::line_continuation_prefix;
    use super::parse_blocks;
    use super::parse_leading_list_item;
    use super::parse_list_marker;
    use super::parse_task_marker;
    use super::strip_list_container_prefix;
    use crate::ast::AlertKind;
    use crate::ast::Alignment;
    use crate::ast::Block;
    use crate::ast::BlockKind;
    use crate::ast::CodeBlockKind;
    use crate::ast::FrontmatterKind;
    use crate::ast::HeadingLevel;
    use crate::ast::HeadingStyle;
    use crate::ast::HtmlBlockKind;
    use crate::ast::ListKind;
    use crate::ast::TaskState;
    use crate::options::Options;
    use crate::span::TextRange;
    use crate::text::LabelKey;
    use crate::text::split_lines;

    #[test]
    fn parses_yaml_and_toml_frontmatter() {
        let yaml = "---\ntitle: Hello\n---\n\n# Body\n";
        let doc = parse_blocks(yaml, Options::extended());
        assert_eq!(doc.blocks.len(), 2);
        let BlockKind::Frontmatter {
            kind,
            open_fence,
            body,
            close_fence,
            full_range,
        } = &doc.blocks[0].kind
        else {
            panic!("expected yaml frontmatter");
        };
        assert_eq!(*kind, FrontmatterKind::Yaml);
        assert_eq!(open_fence.slice(yaml), "---");
        assert_eq!(body.slice(yaml), "title: Hello\n");
        assert_eq!(close_fence.slice(yaml), "---");
        assert_eq!(full_range.slice(yaml), "---\ntitle: Hello\n---\n");

        let toml = "+++\ntitle = \"Hello\"\n+++\n\nParagraph\n";
        let doc = parse_blocks(toml, Options::extended());
        assert_eq!(doc.blocks.len(), 2);
        let BlockKind::Frontmatter {
            kind,
            open_fence,
            body,
            close_fence,
            full_range,
        } = &doc.blocks[0].kind
        else {
            panic!("expected toml frontmatter");
        };
        assert_eq!(*kind, FrontmatterKind::Toml);
        assert_eq!(open_fence.slice(toml), "+++");
        assert_eq!(body.slice(toml), "title = \"Hello\"\n");
        assert_eq!(close_fence.slice(toml), "+++");
        assert_eq!(full_range.slice(toml), "+++\ntitle = \"Hello\"\n+++\n");

        let crlf_eof = "---\r\na: 1\r\n---";
        let doc = parse_blocks(crlf_eof, Options::extended());
        let fm = doc.blocks[0].as_frontmatter().expect("frontmatter span");
        assert_eq!(fm.range, TextRange::new(0, crlf_eof.len()));
        assert_eq!(fm.full_range, TextRange::new(0, crlf_eof.len()));

        // Streaming `leading_frontmatter` and `frontmatter_end` match
        // `parse_blocks` across YAML, TOML, CRLF/CR/EOF, and rejections.
        for (src, opts) in [
            (yaml, Options::extended()),
            (toml, Options::extended()),
            (crlf_eof, Options::extended()),
            ("---\r\na: 1\r\n...\r\nbody", Options::extended()),
            ("+++\n\n+++\nbody", Options::extended()),
            ("---\n\n---\nbody", Options::extended()),
            ("---\r\na: 1\r\n---", Options::gfm()),
            ("", Options::extended()),
            ("---\nunclosed\n", Options::extended()),
        ] {
            let parsed_fm = parse_blocks(src, opts)
                .blocks
                .first()
                .and_then(Block::as_frontmatter);
            assert_eq!(leading_frontmatter(src, opts), parsed_fm, "src={src:?}");
            assert_eq!(
                frontmatter_end(src, opts),
                parsed_fm.map_or(0, |f| f.full_range.end()),
                "end src={src:?}"
            );
        }

        let rules = "---\n\n---\n";
        let doc = parse_blocks(rules, Options::extended());
        assert_eq!(doc.blocks.len(), 2);
        assert!(matches!(
            doc.blocks[0].kind,
            BlockKind::ThematicBreak { .. }
        ));
        assert!(matches!(
            doc.blocks[1].kind,
            BlockKind::ThematicBreak { .. }
        ));
    }

    #[test]
    fn parses_atx_headings_with_attributes_and_setext_headings() {
        let src = "## Title {#sec .big data-x=\"1\"} ##\n\n## After ## {#end}\n\nSetext  \n===\n";
        let doc = parse_blocks(src, Options::extended());
        assert_eq!(doc.blocks.len(), 3);
        let BlockKind::Heading {
            level,
            style,
            content,
            closing_marker,
            attributes,
            ..
        } = &doc.blocks[0].kind
        else {
            panic!("expected atx heading");
        };
        assert_eq!(*level, HeadingLevel::H2);
        assert_eq!(*style, HeadingStyle::Atx);
        assert_eq!(content.slice(src), "Title");
        assert_eq!(closing_marker.unwrap().slice(src), "##");
        let attr = attributes.as_ref().expect("attributes");
        assert_eq!(attr.id.as_deref(), Some("sec"));
        assert_eq!(attr.classes, vec!["big"]);
        assert_eq!(attr.attrs, vec![("data-x".into(), Some("1".into()))]);

        let BlockKind::Heading {
            content,
            closing_marker,
            attributes,
            ..
        } = &doc.blocks[1].kind
        else {
            panic!("expected second atx heading");
        };
        assert_eq!(content.slice(src), "After");
        assert_eq!(closing_marker.unwrap().slice(src), "##");
        assert_eq!(attributes.as_ref().unwrap().id.as_deref(), Some("end"));

        let BlockKind::Heading {
            level,
            style,
            content,
            lines,
            marker,
            ..
        } = &doc.blocks[2].kind
        else {
            panic!("expected setext heading");
        };
        assert_eq!(*level, HeadingLevel::H1);
        assert_eq!(*style, HeadingStyle::Setext);
        assert_eq!(content.slice(src), "Setext");
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].range, *content);
        assert_eq!(marker.slice(src), "===");
    }

    #[test]
    fn parses_multiline_setext_inside_blockquote_without_quote_markers_in_lines() {
        let src = "> Line 1  \n> Line 2  \n> ===\n";
        let doc = parse_blocks(src, Options::extended());
        assert_eq!(doc.blocks.len(), 1);
        let BlockKind::BlockQuote { children, .. } = &doc.blocks[0].kind else {
            panic!("expected blockquote");
        };
        let BlockKind::Heading { lines, style, .. } = &children[0].kind else {
            panic!("expected setext heading");
        };
        assert_eq!(*style, HeadingStyle::Setext);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].range.slice(src), "Line 1  ");
        assert_eq!(lines[1].range.slice(src), "Line 2");
    }

    #[test]
    fn parses_fenced_and_indented_code_blocks() {
        let src = "```rust title\nfn main() {}\n```\n\n    indented\n\n    line2\n";
        let doc = parse_blocks(src, Options::extended());
        assert_eq!(doc.blocks.len(), 2);
        let BlockKind::CodeBlock { kind, lines } = &doc.blocks[0].kind else {
            panic!("expected fenced code");
        };
        let CodeBlockKind::Fenced {
            fence_char,
            fence_len,
            info,
            language,
            close_fence,
            ..
        } = kind
        else {
            panic!("expected fenced");
        };
        assert_eq!(*fence_char, b'`');
        assert_eq!(*fence_len, 3);
        assert_eq!(info, "rust title");
        assert_eq!(language.as_deref(), Some("rust"));
        assert!(close_fence.is_some());
        assert_eq!(lines.len(), 1);
        assert_eq!(lines.get(0).unwrap().range.slice(src), "fn main() {}\n");

        let BlockKind::CodeBlock { kind, lines } = &doc.blocks[1].kind else {
            panic!("expected indented code");
        };
        assert_eq!(*kind, CodeBlockKind::Indented);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines.get(0).unwrap().range.slice(src), "indented\n");
        assert_eq!(lines.get(2).unwrap().range.slice(src), "line2\n");
    }

    #[test]
    fn parses_blockquotes_alerts_lists_tasks_and_footnotes() {
        let src = "> [!WARNING]\n> Watch out\n\n- [ ] Todo\n- [\t] Tab\n- [x] Done\n- [ ]\n- \
                   [x]\n  next\n\n[^n1]:Note\n    second para\n";
        let doc = parse_blocks(src, Options::extended());
        assert_eq!(doc.blocks.len(), 3);

        let BlockKind::BlockQuote {
            marker_ranges,
            alert,
            children,
        } = &doc.blocks[0].kind
        else {
            panic!("expected blockquote");
        };
        assert_eq!(marker_ranges.len(), 2);
        let alert = alert.expect("alert");
        assert_eq!(alert.kind, AlertKind::Warning);
        assert_eq!(alert.marker.slice(src), "[!WARNING]");
        assert_eq!(children.len(), 1);

        let BlockKind::List {
            kind, tight, items, ..
        } = &doc.blocks[1].kind
        else {
            panic!("expected list");
        };
        assert_eq!(*kind, ListKind::Bullet { marker: b'-' });
        assert!(*tight);
        assert_eq!(items.len(), 5);
        assert_eq!(items[0].task.unwrap().state, TaskState::Unchecked);
        assert_eq!(items[1].task.unwrap().state, TaskState::Unchecked);
        assert_eq!(items[1].task.unwrap().range.slice(src), "[\t]");
        assert_eq!(items[2].task.unwrap().state, TaskState::Checked);
        assert_eq!(items[3].task.unwrap().state, TaskState::Unchecked);
        assert!(items[3].children.is_empty());
        assert_eq!(items[4].task.unwrap().state, TaskState::Checked);
        assert_eq!(items[4].children.len(), 1);

        let BlockKind::FootnoteDefinition {
            label,
            marker_range,
            children,
            ..
        } = &doc.blocks[2].kind
        else {
            panic!("expected footnote def");
        };
        assert_eq!(label, "n1");
        assert_eq!(marker_range.slice(src), "[^n1]:");
        assert_eq!(children.len(), 1);
    }

    #[test]
    fn alerts_parse_immediately_before_quote_body_blocks() {
        let src = "> [!NOTE]\n> Title\n> ---\n\n> [!TIP]\n> [foo]: /bar\n> [foo]\n\n>\n> \
                   [!NOTE]\n> plain\n";
        let doc = parse_blocks(src, Options::extended());
        assert_eq!(doc.blocks.len(), 3);

        let BlockKind::BlockQuote {
            alert, children, ..
        } = &doc.blocks[0].kind
        else {
            panic!("expected alert blockquote");
        };
        assert_eq!(alert.unwrap().kind, AlertKind::Note);
        let BlockKind::Heading {
            level,
            style,
            content,
            ..
        } = &children[0].kind
        else {
            panic!("expected setext heading inside alert");
        };
        assert_eq!(*level, HeadingLevel::H2);
        assert_eq!(*style, HeadingStyle::Setext);
        assert_eq!(content.slice(src), "Title");

        let BlockKind::BlockQuote { alert, .. } = &doc.blocks[1].kind else {
            panic!("expected tip alert");
        };
        assert_eq!(alert.unwrap().kind, AlertKind::Tip);
        assert_eq!(
            doc.link_defs
                .get(&LabelKey::new("foo"))
                .unwrap()
                .destination
                .as_ref(),
            "/bar"
        );

        // Alert tag after an empty leading quote line is ordinary prose.
        let BlockKind::BlockQuote { alert, .. } = &doc.blocks[2].kind else {
            panic!("expected plain quote");
        };
        assert!(alert.is_none());
    }

    #[test]
    fn parses_ordered_delimiter_change_empty_siblings_and_relative_quote_indent() {
        // CommonMark example 302: changing ordered list delimiter starts a new
        // ordered list even when starting number != 1.
        let changed = "1. foo\n2. bar\n3) baz\n";
        let doc = parse_blocks(changed, Options::extended());
        assert_eq!(doc.blocks.len(), 2);
        let BlockKind::List { kind, items, .. } = &doc.blocks[0].kind else {
            panic!("expected first list");
        };
        assert_eq!(
            *kind,
            ListKind::Ordered {
                start: 1,
                delimiter: b'.'
            }
        );
        assert_eq!(items.len(), 2);
        let BlockKind::List { kind, items, .. } = &doc.blocks[1].kind else {
            panic!("expected second list");
        };
        assert_eq!(
            *kind,
            ListKind::Ordered {
                start: 3,
                delimiter: b')'
            }
        );
        assert_eq!(items.len(), 1);

        let empty_middle = "- a\n-\n- b\n";
        let doc = parse_blocks(empty_middle, Options::extended());
        assert_eq!(doc.blocks.len(), 1);
        let BlockKind::List { items, .. } = &doc.blocks[0].kind else {
            panic!("expected bullet list");
        };
        assert_eq!(items.len(), 3);
        assert!(items[1].children.is_empty());

        let quoted_siblings = "> - a\n  > - b\n";
        let doc = parse_blocks(quoted_siblings, Options::extended());
        let BlockKind::BlockQuote { children, .. } = &doc.blocks[0].kind else {
            panic!("expected blockquote");
        };
        let BlockKind::List { items, .. } = &children[0].kind else {
            panic!("expected list inside quote");
        };
        assert_eq!(items.len(), 2);
    }

    #[test]
    fn list_tightness_handles_nested_sublists_empty_items_and_quote_blanks() {
        let loose_nested = "- outer 1\n  - inner 1\n\n- outer 2\n";
        let doc = parse_blocks(loose_nested, Options::extended());
        let BlockKind::List { tight, items, .. } = &doc.blocks[0].kind else {
            panic!("expected outer list");
        };
        assert!(!*tight);
        assert_eq!(items.len(), 2);

        let inner_only = "- outer\n  - a\n\n  - b\n- next\n";
        let doc = parse_blocks(inner_only, Options::extended());
        let BlockKind::List { tight, items, .. } = &doc.blocks[0].kind else {
            panic!("expected outer list");
        };
        assert!(*tight);
        let BlockKind::List {
            tight: inner_tight, ..
        } = &items[0].children[1].kind
        else {
            panic!("expected inner list");
        };
        assert!(!*inner_tight);

        let quote_blank = "* a\n  > b\n  >\n* c\n";
        let doc = parse_blocks(quote_blank, Options::extended());
        let BlockKind::List { tight, items, .. } = &doc.blocks[0].kind else {
            panic!("expected list");
        };
        assert!(*tight);
        assert_eq!(items.len(), 2);

        let empty_loose = "-\n\n- item\n";
        let doc = parse_blocks(empty_loose, Options::extended());
        let BlockKind::List { tight, items, .. } = &doc.blocks[0].kind else {
            panic!("expected list");
        };
        assert!(!*tight);
        assert_eq!(items.len(), 2);
    }

    #[test]
    fn parses_gfm_tables_with_escaped_pipes_block_interruptions_and_list_transitions() {
        // Table directly after a list followed by a heading must not panic.
        let list_then_table = "- a\n\n| h |\n| - |\n# next\n";
        let doc = parse_blocks(list_then_table, Options::extended());
        assert_eq!(doc.blocks.len(), 3);
        assert!(matches!(doc.blocks[0].kind, BlockKind::List { .. }));
        assert!(matches!(doc.blocks[1].kind, BlockKind::Table { .. }));
        assert!(matches!(doc.blocks[2].kind, BlockKind::Heading { .. }));

        // Indented code, HTML complete tag, lone pipe, and non-1 list end
        // tables.
        let interrupted = "a|b\n-|-\n    code\nnext\n\na|b\n-|-\n<span>\n\na|b\n-|-\n|\nafter\n";
        let doc = parse_blocks(interrupted, Options::extended());
        assert_eq!(doc.blocks.len(), 7);
        assert!(matches!(doc.blocks[0].kind, BlockKind::Table { .. }));
        assert!(matches!(
            doc.blocks[1].kind,
            BlockKind::CodeBlock {
                kind: CodeBlockKind::Indented,
                ..
            }
        ));
        assert!(matches!(doc.blocks[2].kind, BlockKind::Paragraph { .. }));
        assert!(matches!(doc.blocks[3].kind, BlockKind::Table { .. }));
        assert!(matches!(doc.blocks[4].kind, BlockKind::HtmlBlock { .. }));
        assert!(matches!(doc.blocks[5].kind, BlockKind::Table { .. }));
        assert!(matches!(doc.blocks[6].kind, BlockKind::Paragraph { .. }));

        // Escaped pipe `\\|` counts as escaped during GFM cell splitting.
        let escaped_pipe = "| a\\\\|b |\n|---|\n";
        let doc = parse_blocks(escaped_pipe, Options::extended());
        assert_eq!(doc.blocks.len(), 1);
        let BlockKind::Table { header, .. } = &doc.blocks[0].kind else {
            panic!("expected single-column table");
        };
        assert_eq!(header.cells.len(), 1);

        let src = "Intro\n| A | B |\n| :--- | ---: |\n| 1 |\n2. next\n\n||\n|---|\n|hi|\n";
        let doc = parse_blocks(src, Options::extended());
        assert_eq!(doc.blocks.len(), 4);
        assert!(matches!(doc.blocks[0].kind, BlockKind::Paragraph { .. }));

        let BlockKind::Table {
            alignments,
            header,
            rows,
            ..
        } = &doc.blocks[1].kind
        else {
            panic!("expected table after paragraph");
        };
        assert_eq!(*alignments, vec![Alignment::Left, Alignment::Right]);
        assert_eq!(header.cells[0].content.slice(src), "A");
        assert_eq!(header.cells[1].content.slice(src), "B");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].cells.len(), 1);
        assert_eq!(rows[0].cells[0].content.slice(src), "1");

        assert!(matches!(doc.blocks[2].kind, BlockKind::List { .. }));

        let BlockKind::Table { header, rows, .. } = &doc.blocks[3].kind else {
            panic!("expected empty-header table");
        };
        assert_eq!(header.cells.len(), 1);
        assert!(header.cells[0].content.is_empty());
        assert_eq!(rows[0].cells[0].content.slice(src), "hi");
    }

    #[test]
    fn preserves_partial_tab_spaces_in_quoted_html_blocks() {
        let src = "> <pre>\n>\tx\n> </pre>\n";
        let doc = parse_blocks(src, Options::extended());
        let BlockKind::BlockQuote { children, .. } = &doc.blocks[0].kind else {
            panic!("expected blockquote");
        };
        let BlockKind::HtmlBlock { lines, .. } = &children[0].kind else {
            panic!("expected html block");
        };
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[1].range.slice(src), "x");
        assert_eq!(lines[1].synthesized_spaces, 2);
    }

    #[test]
    fn link_definition_before_dashes_produces_thematic_break_not_setext() {
        let src = "[a]: /url\n---\n";
        let doc = parse_blocks(src, Options::extended());
        assert_eq!(doc.blocks.len(), 2);
        assert!(matches!(doc.blocks[0].kind, BlockKind::LinkDefinition(_)));
        assert!(matches!(
            doc.blocks[1].kind,
            BlockKind::ThematicBreak { .. }
        ));
        assert_eq!(
            doc.link_defs
                .get(&LabelKey::new("a"))
                .unwrap()
                .destination
                .as_ref(),
            "/url"
        );
    }

    #[test]
    fn deeply_nested_blockquotes_cap_depth_and_allow_following_root_blocks() {
        let src = format!("{}hi\n- root\n", "> ".repeat(128));
        let doc = parse_blocks(&src, Options::extended());
        assert_eq!(doc.blocks.len(), 2);
        assert!(matches!(doc.blocks[0].kind, BlockKind::BlockQuote { .. }));
        assert!(matches!(doc.blocks[1].kind, BlockKind::List { .. }));
    }

    #[test]
    fn enforces_commonmark_paragraph_interruption_and_html_block_types() {
        let no_interrupt = "para\n2. not list\n";
        let doc = parse_blocks(no_interrupt, Options::extended());
        assert_eq!(doc.blocks.len(), 1);
        assert!(matches!(doc.blocks[0].kind, BlockKind::Paragraph { .. }));

        let yes_interrupt = "para\n1. list item\n";
        let doc = parse_blocks(yes_interrupt, Options::extended());
        assert_eq!(doc.blocks.len(), 2);
        assert!(matches!(doc.blocks[1].kind, BlockKind::List { .. }));

        let html_doc = concat!(
            "<pre>\nline\n</pre>\n\n",
            "<!-- comment -->\n\n",
            "<?xml version=\"1.0\"?>\n\n",
            "<!DOCTYPE html>\n\n",
            "<![CDATA[raw]]>\n\n",
            "<div>\nhello\n</div>\n\n",
            "<span class=\"x\">\n",
        );
        let doc = parse_blocks(html_doc, Options::extended());
        let kinds: Vec<HtmlBlockKind> = doc
            .blocks
            .iter()
            .map(|b| match b.kind {
                BlockKind::HtmlBlock { kind, .. } => kind,
                _ => panic!("expected html block, got {:?}", b.kind),
            })
            .collect();
        assert_eq!(
            kinds,
            vec![
                HtmlBlockKind::RawTag,
                HtmlBlockKind::Comment,
                HtmlBlockKind::ProcessingInstruction,
                HtmlBlockKind::Declaration,
                HtmlBlockKind::Cdata,
                HtmlBlockKind::BlockTag,
                HtmlBlockKind::CompleteTag,
            ]
        );
    }

    #[test]
    fn empty_list_item_ends_on_blank_line_and_lazy_quote_keeps_literal_gt() {
        let empty_item = "-\n\n  para\n";
        let doc = parse_blocks(empty_item, Options::extended());
        assert_eq!(doc.blocks.len(), 2);
        assert!(matches!(doc.blocks[0].kind, BlockKind::List { .. }));
        assert!(matches!(doc.blocks[1].kind, BlockKind::Paragraph { .. }));

        let lazy_quote = "> paragraph\n    > literal\n";
        let doc = parse_blocks(lazy_quote, Options::extended());
        assert_eq!(doc.blocks.len(), 1);
        let BlockKind::BlockQuote {
            marker_ranges,
            children,
            ..
        } = &doc.blocks[0].kind
        else {
            panic!("expected blockquote");
        };
        assert_eq!(marker_ranges.len(), 1);
        let BlockKind::Paragraph { lines, .. } = &children[0].kind else {
            panic!("expected paragraph");
        };
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1].range.slice(lazy_quote), "    > literal");
    }

    #[test]
    fn table_keeps_short_rows_linear_and_truncates_extra_cells() {
        let src = "| A | B |\n| - | - |\n| only |\n| 1 | 2 | 3 |\n";
        let doc = parse_blocks(src, Options::extended());
        let BlockKind::Table { rows, .. } = &doc.blocks[0].kind else {
            panic!("expected table");
        };
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].cells.len(), 1);
        assert_eq!(rows[0].cells[0].content.slice(src), "only");
        assert_eq!(rows[1].cells.len(), 2);
        assert_eq!(rows[1].cells[0].content.slice(src), "1");
        assert_eq!(rows[1].cells[1].content.slice(src), "2");
    }

    #[test]
    fn code_ranges_enclose_lines_and_preserve_fence_indentation() {
        // Unclosed fenced code containing a blank line covers the blank line.
        let unclosed = "~~~\n\n";
        let doc = parse_blocks(unclosed, Options::extended());
        assert_eq!(doc.blocks[0].range.end(), 5);
        let BlockKind::CodeBlock { lines, .. } = &doc.blocks[0].kind else {
            panic!("expected fenced code");
        };
        assert_eq!(lines.get(0).unwrap().range.end(), 5);

        // Indented fenced code preserves leading indent in block and fence
        // spans.
        let indented_fence = "  ~~~\n  a\n  ~~~\n";
        let doc = parse_blocks(indented_fence, Options::extended());
        assert_eq!(doc.blocks[0].range.start(), 0);
        let BlockKind::CodeBlock {
            kind:
                CodeBlockKind::Fenced {
                    open_fence,
                    close_fence,
                    ..
                },
            lines,
        } = &doc.blocks[0].kind
        else {
            panic!("expected fenced code");
        };
        assert_eq!(open_fence.slice(indented_fence), "  ~~~");
        assert_eq!(close_fence.unwrap().slice(indented_fence), "  ~~~");
        assert_eq!(lines.get(0).unwrap().range.slice(indented_fence), "a\n");

        // Indented code block range covers its last line including newline.
        let indented = "    a\r\n";
        let doc = parse_blocks(indented, Options::extended());
        assert_eq!(doc.blocks[0].range.end(), 7);
    }

    #[test]
    fn handles_footnote_blanks_escaped_attrs_task_contract_setext_fallback_raw_tags_and_nul() {
        // Trailing blank line in footnote loosens enclosing list.
        let fn_loose = "- first[^n]\n  [^n]: note\n\n- second\n";
        let doc = parse_blocks(fn_loose, Options::extended());
        let BlockKind::List { tight, items, .. } = &doc.blocks[0].kind else {
            panic!("expected list");
        };
        assert!(!*tight);
        assert_eq!(items.len(), 2);

        // Escaped closing brace is not treated as heading attributes.
        let esc_attr = "# Title {.foo\\}\n";
        let doc = parse_blocks(esc_attr, Options::extended());
        let BlockKind::Heading {
            content,
            attributes,
            ..
        } = &doc.blocks[0].kind
        else {
            panic!("expected heading");
        };
        assert!(attributes.is_none());
        assert_eq!(content.slice(esc_attr), "Title {.foo\\}");

        // Multibyte Unicode whitespace is rejected so TaskMarker stays 3 bytes.
        let nbsp_task = "- [\u{00A0}] todo\n";
        let doc = parse_blocks(nbsp_task, Options::extended());
        let BlockKind::List { items, .. } = &doc.blocks[0].kind else {
            panic!("expected list");
        };
        assert!(items[0].task.is_none());

        // Failed Setext after link definitions keeps paragraph interruption
        // rules.
        let def_dash = "[r]: /url\n-\n  next\n";
        let doc = parse_blocks(def_dash, Options::extended());
        assert_eq!(doc.blocks.len(), 2);
        assert!(matches!(doc.blocks[0].kind, BlockKind::LinkDefinition(_)));
        assert!(matches!(doc.blocks[1].kind, BlockKind::Paragraph { .. }));

        // 127 blockquotes + sibling list items keep both items in the same
        // list.
        let prefix = "> ".repeat(127);
        let deep_siblings = format!("{prefix}- a\n{prefix}- b\n");
        let doc = parse_blocks(&deep_siblings, Options::extended());
        let mut cursor = &doc.blocks[0];
        for _ in 0..127 {
            let BlockKind::BlockQuote { children, .. } = &cursor.kind else {
                panic!("expected blockquote");
            };
            cursor = &children[0];
        }
        let BlockKind::List { items, .. } = &cursor.kind else {
            panic!("expected list at depth 128");
        };
        assert_eq!(items.len(), 2);

        // `<pre/>` is excluded from Type 7 HTML block openers.
        let pre_self = "<pre/>\n# heading\n";
        let doc = parse_blocks(pre_self, Options::commonmark());
        assert_eq!(doc.blocks.len(), 2);
        assert!(matches!(doc.blocks[0].kind, BlockKind::Paragraph { .. }));
        assert!(matches!(doc.blocks[1].kind, BlockKind::Heading { .. }));

        // U+0000 is replaced with U+FFFD in link definitions without rejecting
        // bare URLs.
        let nul_defs = "[a\0b]: path\0name\n[c]: <angle\0url>\n";
        let doc = parse_blocks(nul_defs, Options::extended());
        let d1 = doc
            .link_defs
            .get(&LabelKey::new("a\u{FFFD}b"))
            .expect("bare nul def");
        assert_eq!(d1.destination.as_ref(), "path\u{FFFD}name");
        assert_eq!(d1.label, "a\u{FFFD}b");
        let d2 = doc
            .link_defs
            .get(&LabelKey::new("c"))
            .expect("angle nul def");
        assert_eq!(d2.destination.as_ref(), "angle\u{FFFD}url");
    }

    #[test]
    fn handles_quoted_heading_attrs_lazy_alerts_empty_footnote_blanks_and_ascii_task_ws() {
        // Braces and escaped quotes inside quoted heading attribute values.
        let quoted_braces = "# Title {title=\"Use { and } here\"}\n";
        let doc = parse_blocks(quoted_braces, Options::extended());
        let BlockKind::Heading {
            content,
            attributes,
            ..
        } = &doc.blocks[0].kind
        else {
            panic!("expected heading");
        };
        assert_eq!(content.slice(quoted_braces), "Title");
        let attrs = attributes.as_ref().expect("attributes");
        assert_eq!(
            attrs.attrs,
            vec![("title".into(), Some("Use { and } here".into()))]
        );

        let escaped_quotes = "# Title {title=\"foo \\\"bar\\\" baz\"}\n";
        let doc = parse_blocks(escaped_quotes, Options::extended());
        let BlockKind::Heading {
            content,
            attributes,
            ..
        } = &doc.blocks[0].kind
        else {
            panic!("expected heading");
        };
        assert_eq!(content.slice(escaped_quotes), "Title");
        let attrs = attributes.as_ref().expect("attributes");
        assert_eq!(
            attrs.attrs,
            vec![("title".into(), Some("foo \"bar\" baz".into()))]
        );

        // Lazy continuation after a GitHub alert header.
        let lazy_alert = "> [!NOTE]\nbody\n\n> [!NOTE]\n# outside\n";
        let doc = parse_blocks(lazy_alert, Options::gfm());
        assert_eq!(doc.blocks.len(), 3);
        let BlockKind::BlockQuote {
            alert, children, ..
        } = &doc.blocks[0].kind
        else {
            panic!("expected lazy alert");
        };
        assert_eq!(alert.unwrap().kind, AlertKind::Note);
        assert_eq!(children.len(), 1);
        assert!(matches!(children[0].kind, BlockKind::Paragraph { .. }));
        let BlockKind::BlockQuote {
            alert, children, ..
        } = &doc.blocks[1].kind
        else {
            panic!("expected empty alert before heading");
        };
        assert_eq!(alert.unwrap().kind, AlertKind::Note);
        assert!(children.is_empty());
        assert!(matches!(doc.blocks[2].kind, BlockKind::Heading { .. }));

        // Blank line after an empty footnote definition loosens enclosing list.
        let empty_fn = "- first[^n]\n  [^n]:\n\n- second\n";
        let doc = parse_blocks(empty_fn, Options::extended());
        let BlockKind::List { tight, items, .. } = &doc.blocks[0].kind else {
            panic!("expected list");
        };
        assert!(!*tight);
        assert_eq!(items.len(), 2);

        // Form feed and vertical tab in and after GFM task list markers.
        let ws_tasks = "- [x]\x0Cdone\n- [\x0C] formfeed\n- [\x0B] vtab\n";
        let doc = parse_blocks(ws_tasks, Options::gfm());
        let BlockKind::List { items, .. } = &doc.blocks[0].kind else {
            panic!("expected task list");
        };
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].task.unwrap().state, TaskState::Checked);
        assert_eq!(items[0].task.unwrap().range.len(), 3);
        assert_eq!(items[1].task.unwrap().state, TaskState::Unchecked);
        assert_eq!(items[1].task.unwrap().range.len(), 3);
        assert_eq!(items[2].task.unwrap().state, TaskState::Unchecked);
        assert_eq!(items[2].task.unwrap().range.len(), 3);
    }

    #[test]
    fn enforces_link_def_indent_depth_capped_table_interruption_and_linear_heading_attrs() {
        // CommonMark 4.7: a 4-space-indented line after a link definition does
        // not define a second link target.
        let indented_def = "[a]: /one\n    [b]: /two\n\n[b]\n";
        let doc = parse_blocks(indented_def, Options::extended());
        assert!(doc.link_defs.contains_key(&LabelKey::new("a")));
        assert!(!doc.link_defs.contains_key(&LabelKey::new("b")));

        // Inside 128 nested blockquotes, container openers are capped so
        // `- item | cell` continues the table as a body row.
        let prefix = "> ".repeat(128);
        let deep_table = format!("{prefix}a | b\n{prefix}- | -\n{prefix}- item | cell\n");
        let doc = parse_blocks(&deep_table, Options::gfm());
        let mut cursor = &doc.blocks[0];
        for _ in 0..128 {
            let BlockKind::BlockQuote { children, .. } = &cursor.kind else {
                panic!("expected blockquote");
            };
            cursor = &children[0];
        }
        let BlockKind::Table { rows, .. } = &cursor.kind else {
            panic!("expected table at max depth");
        };
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].cells[0].content.slice(&deep_table), "- item");
        assert_eq!(rows[0].cells[1].content.slice(&deep_table), "cell");

        // Malformed repeated heading attribute prefixes parse in linear time.
        let malformed = format!("# T {}}}\n", "{a=\" #x\" b=\" ".repeat(1500));
        let doc = parse_blocks(&malformed, Options::extended());
        let BlockKind::Heading { attributes, .. } = &doc.blocks[0].kind else {
            panic!("expected heading");
        };
        assert!(attributes.is_none());
    }

    #[test]
    fn handles_sibling_footnotes_task_after_link_def_and_raw_multiline_labels() {
        // Indented footnote inside another footnote closes the first as a
        // sibling.
        let sibling_fn = "[^a]: first\n\n    [^b]: second\n\n    continuation\n";
        let doc = parse_blocks(sibling_fn, Options::gfm());
        assert_eq!(doc.blocks.len(), 2);
        let BlockKind::FootnoteDefinition {
            label: a_label,
            children: a_children,
            ..
        } = &doc.blocks[0].kind
        else {
            panic!("expected first footnote");
        };
        assert_eq!(a_label, "a");
        assert_eq!(a_children.len(), 1);
        let BlockKind::FootnoteDefinition {
            label: b_label,
            children: b_children,
            ..
        } = &doc.blocks[1].kind
        else {
            panic!("expected second sibling footnote");
        };
        assert_eq!(b_label, "b");
        assert_eq!(b_children.len(), 2);

        // Task marker following a leading link reference definition inside a
        // list item.
        let task_after_def = "- [ref]: /url\n  [x] Read [ref]\n";
        let doc = parse_blocks(task_after_def, Options::gfm());
        let BlockKind::List { items, .. } = &doc.blocks[0].kind else {
            panic!("expected list");
        };
        assert_eq!(items[0].task.unwrap().state, TaskState::Checked);
        assert_eq!(items[0].task.unwrap().range.slice(task_after_def), "[x]");

        // Raw multiline link reference label preserves line endings and
        // indentation.
        let multiline_label = "[One\r\n  Two]: /url\n";
        let doc = parse_blocks(multiline_label, Options::extended());
        let def = doc
            .link_defs
            .get(&LabelKey::new("one two"))
            .expect("multiline def");
        assert_eq!(def.label, "One\r\n  Two");
        assert_eq!(def.label_range.slice(multiline_label), "One\r\n  Two");
    }

    #[test]
    fn enforces_disjoint_sibling_footnotes_label_indent_limit_and_deep_footnote_table_break() {
        // Sibling footnote definitions must have disjoint source ranges, both
        // across lines and when nested on the same line.
        let across_lines = "[^a]: one\n    [^b]: two\n";
        let doc = parse_blocks(across_lines, Options::gfm());
        assert_eq!(doc.blocks.len(), 2);
        assert!(doc.blocks[0].range.end() <= doc.blocks[1].range.start());
        assert_eq!(doc.blocks[0].range.slice(across_lines), "[^a]: one");
        assert_eq!(doc.blocks[1].range.slice(across_lines), "[^b]: two");

        let same_line = "[^a]: [^b]: two\n";
        let doc = parse_blocks(same_line, Options::gfm());
        assert_eq!(doc.blocks.len(), 2);
        assert!(doc.blocks[0].range.end() <= doc.blocks[1].range.start());
        assert_eq!(doc.blocks[0].range.slice(same_line), "[^a]:");
        assert_eq!(doc.blocks[1].range.slice(same_line), "[^b]: two");

        // Indentation before a closing bracket on a continuation line is
        // preserved in the raw label and counted toward the 999-char limit.
        let indented_close = "[abc\n  ]: /x\n";
        let doc = parse_blocks(indented_close, Options::extended());
        let def = doc
            .link_defs
            .get(&LabelKey::new("abc"))
            .expect("indented close label");
        assert_eq!(def.label, "abc\n  ");
        assert_eq!(def.label_range.slice(indented_close), "abc\n  ");

        let at_limit = format!("[{}\n  yy]: /a\n", "x".repeat(994));
        let doc = parse_blocks(&at_limit, Options::extended());
        assert_eq!(doc.link_defs.len(), 1);

        let over_limit = format!("[{}\n  yy]: /a\n", "x".repeat(995));
        let doc = parse_blocks(&over_limit, Options::extended());
        assert!(doc.link_defs.is_empty());

        // At MAX_CONTAINER_DEPTH (127 quotes + 1 footnote = 128), a sibling
        // footnote still interrupts a table because it closes the current
        // footnote instead of increasing nesting depth.
        let prefix = "> ".repeat(127);
        let deep_fn_table =
            format!("{prefix}[^a]: a | b\n{prefix}    - | -\n{prefix}    [^b]: hi\n");
        let doc = parse_blocks(&deep_fn_table, Options::gfm());
        let mut cursor = &doc.blocks[0];
        for _ in 0..126 {
            let BlockKind::BlockQuote { children, .. } = &cursor.kind else {
                panic!("expected blockquote");
            };
            cursor = &children[0];
        }
        let BlockKind::BlockQuote { children, .. } = &cursor.kind else {
            panic!("expected innermost blockquote");
        };
        assert_eq!(children.len(), 2);
        let BlockKind::FootnoteDefinition {
            label: first_label,
            children: first_children,
            ..
        } = &children[0].kind
        else {
            panic!("expected first footnote");
        };
        assert_eq!(first_label, "a");
        assert!(matches!(first_children[0].kind, BlockKind::Table { .. }));
        let BlockKind::FootnoteDefinition {
            label: second_label,
            ..
        } = &children[1].kind
        else {
            panic!("expected sibling footnote");
        };
        assert_eq!(second_label, "b");
    }

    #[test]
    fn enforces_table_pipes_header_indent_escaped_footnotes_multiline_titles_and_partial_tabs() {
        // Pipe-free aligned delimiters must not open a table.
        for sample in [
            "hello\n:-:\nworld\n",
            "hello\n:--\nworld\n",
            "hello\n--:\nworld\n",
        ] {
            let doc = parse_blocks(sample, Options::gfm());
            assert_eq!(doc.blocks.len(), 1);
            assert!(matches!(doc.blocks[0].kind, BlockKind::Paragraph { .. }));
        }

        // Indented paragraph continuations (> 3 columns) must not be split off
        // as a table header.
        let indented_hdr = "Intro\n    | a | b |\n| --- | --- |\n";
        let doc = parse_blocks(indented_hdr, Options::gfm());
        assert_eq!(doc.blocks.len(), 1);
        assert!(matches!(doc.blocks[0].kind, BlockKind::Paragraph { .. }));

        // Footnote definition labels respect backslash escapes.
        let escaped_fn = "[^a\\]b]: ok\n[^a\\\\]: also ok\n\n[^a\\]: not a def\n";
        let doc = parse_blocks(escaped_fn, Options::gfm());
        assert_eq!(doc.blocks.len(), 3);
        let BlockKind::FootnoteDefinition { label: l1, .. } = &doc.blocks[0].kind else {
            panic!("expected escaped-bracket footnote");
        };
        assert_eq!(l1, "a\\]b");
        let BlockKind::FootnoteDefinition { label: l2, .. } = &doc.blocks[1].kind else {
            panic!("expected escaped-backslash footnote");
        };
        assert_eq!(l2, "a\\\\");
        assert!(matches!(doc.blocks[2].kind, BlockKind::Paragraph { .. }));

        // Multiline link reference titles strip continuation indentation while
        // keeping exact original `title_range` bytes.
        let multiline_title = "[r]: /url \"first\n    second\"\n[s]: /url \"a\n  b\n\"\n";
        let doc = parse_blocks(multiline_title, Options::extended());
        let def_r = doc.link_defs.get(&LabelKey::new("r")).expect("r def");
        assert_eq!(def_r.title.as_deref(), Some("first\nsecond"));
        assert_eq!(
            def_r.title_range.unwrap().slice(multiline_title),
            "\"first\n    second\""
        );
        let def_s = doc.link_defs.get(&LabelKey::new("s")).expect("s def");
        assert_eq!(def_s.title.as_deref(), Some("a\nb\n"));

        // Partial tabs after a blockquote marker contribute virtual spaces to
        // multiline link labels and the 999-character limit without shifting
        // source offsets.
        let partial_tab = "> [a\n>\tb]: /url\n";
        let doc = parse_blocks(partial_tab, Options::extended());
        let def = doc
            .link_defs
            .get(&LabelKey::new("a b"))
            .expect("partial-tab label");
        assert_eq!(def.label, "a\n  b");
        assert_eq!(def.label_range.slice(partial_tab), "a\n>\tb");
        assert_eq!(def.destination_range.slice(partial_tab), "/url");

        let tab_at_limit = format!("> [{}\n>\tyy]: /a\n", "x".repeat(994));
        assert_eq!(
            parse_blocks(&tab_at_limit, Options::extended())
                .link_defs
                .len(),
            1
        );
        let tab_over_limit = format!("> [{}\n>\tyy]: /a\n", "x".repeat(995));
        assert!(
            parse_blocks(&tab_over_limit, Options::extended())
                .link_defs
                .is_empty()
        );
    }

    #[test]
    fn preserves_continuation_whitespace_and_handles_link_def_and_html_list_tightness() {
        // Continuation spaces and partial tabs in Setext headings and
        // paragraphs are preserved for inline code spans.
        let quoted_setext = "> `a\n>   b`\n> ---\n";
        let doc = parse_blocks(quoted_setext, Options::extended());
        let BlockKind::BlockQuote { children, .. } = &doc.blocks[0].kind else {
            panic!("expected blockquote");
        };
        let BlockKind::Heading { lines, .. } = &children[0].kind else {
            panic!("expected setext heading");
        };
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].range.slice(quoted_setext), "`a");
        assert_eq!(lines[1].range.slice(quoted_setext), "  b`");
        assert_eq!(lines[1].synthesized_spaces, 0);

        let quoted_tab_para = "> `a\n>\tb`\n";
        let doc = parse_blocks(quoted_tab_para, Options::extended());
        let BlockKind::BlockQuote { children, .. } = &doc.blocks[0].kind else {
            panic!("expected blockquote");
        };
        let BlockKind::Paragraph { lines, .. } = &children[0].kind else {
            panic!("expected paragraph");
        };
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1].range.slice(quoted_tab_para), "b`");
        assert_eq!(lines[1].synthesized_spaces, 2);

        // Link definitions do not count as structural blocks for list
        // tightness.
        let leading_def = "- [id]: /url\n\n  text\n- next\n";
        let doc = parse_blocks(leading_def, Options::extended());
        let BlockKind::List { tight, .. } = &doc.blocks[0].kind else {
            panic!("expected list");
        };
        assert!(*tight);

        // A blank line before a link def followed by a second paragraph still
        // loosens the list because two structural paragraphs are separated.
        let def_between_paras = "- text\n\n  [id]: /url\n  more\n- next\n";
        let doc = parse_blocks(def_between_paras, Options::extended());
        let BlockKind::List { tight, .. } = &doc.blocks[0].kind else {
            panic!("expected list");
        };
        assert!(!*tight);

        // A link def followed by a heading after a blank line still separates
        // two structural blocks (`a` and `# heading`), loosening the list.
        let def_before_heading = "- a\n\n  [r]: /url\n  # heading\n- b\n";
        let doc = parse_blocks(def_before_heading, Options::extended());
        let BlockKind::List { tight, .. } = &doc.blocks[0].kind else {
            panic!("expected list");
        };
        assert!(!*tight);

        // CommonMark example 317: a blank line before a trailing link def
        // leaves the list loose.
        let trailing_def = "- text\n\n  [id]: /url\n- next\n";
        let doc = parse_blocks(trailing_def, Options::extended());
        let BlockKind::List { tight, .. } = &doc.blocks[0].kind else {
            panic!("expected list");
        };
        assert!(!*tight);

        // Blank line after a link-def-only item separates list items (loose).
        let def_only_blank = "- [id]: /url\n\n- next\n";
        let doc = parse_blocks(def_only_blank, Options::extended());
        let BlockKind::List { tight, .. } = &doc.blocks[0].kind else {
            panic!("expected list");
        };
        assert!(!*tight);

        // Unclosed HTML block ending with a blank line loosens enclosing list;
        // an internal blank line followed by more HTML content does not.
        let unclosed_html_loose = "- <pre>\n  content\n\n- next\n";
        let doc = parse_blocks(unclosed_html_loose, Options::extended());
        let BlockKind::List { tight, .. } = &doc.blocks[0].kind else {
            panic!("expected list");
        };
        assert!(!*tight);

        let closed_html_tight = "- <pre>\n  content\n\n  more\n  </pre>\n- next\n";
        let doc = parse_blocks(closed_html_tight, Options::extended());
        let BlockKind::List { tight, .. } = &doc.blocks[0].kind else {
            panic!("expected list");
        };
        assert!(*tight);
    }

    #[test]
    fn rejects_lazy_table_headers_and_preserves_unbounded_cell_whitespace() {
        // Lazy continuation inside a blockquote or list item must not be
        // promoted into a nested table header.
        let lazy_quote_table = "> intro\n| A | B |\n> | --- | --- |\n";
        let doc = parse_blocks(lazy_quote_table, Options::gfm());
        let BlockKind::BlockQuote { children, .. } = &doc.blocks[0].kind else {
            panic!("expected blockquote");
        };
        assert_eq!(children.len(), 1);
        assert!(matches!(children[0].kind, BlockKind::Paragraph { .. }));

        let lazy_list_table = "- intro\n| A | B |\n  | --- | --- |\n";
        let doc = parse_blocks(lazy_list_table, Options::gfm());
        let BlockKind::List { items, .. } = &doc.blocks[0].kind else {
            panic!("expected list");
        };
        assert_eq!(items[0].children.len(), 1);
        assert!(matches!(
            items[0].children[0].kind,
            BlockKind::Paragraph { .. }
        ));

        let lazy_alert_table = "> [!TIP]\n| A | B |\n> | --- | --- |\n";
        let doc = parse_blocks(lazy_alert_table, Options::gfm());
        let BlockKind::BlockQuote { children, .. } = &doc.blocks[0].kind else {
            panic!("expected alert blockquote");
        };
        assert_eq!(children.len(), 1);
        assert!(matches!(children[0].kind, BlockKind::Paragraph { .. }));

        // Raw table cell ranges retain leading and trailing whitespace when
        // outer pipes are absent, matching body rows while `content` stays
        // trimmed.
        let open_cells = "  A | B  \n  --- | ---\n  1 | 2  \n";
        let doc = parse_blocks(open_cells, Options::gfm());
        assert_eq!(doc.blocks[0].range.start(), 0);
        let BlockKind::Table { header, rows, .. } = &doc.blocks[0].kind else {
            panic!("expected table");
        };
        assert_eq!(header.cells[0].range.slice(open_cells), "  A ");
        assert_eq!(header.cells[0].content.slice(open_cells), "A");
        assert_eq!(header.cells[1].range.slice(open_cells), " B  ");
        assert_eq!(header.cells[1].content.slice(open_cells), "B");
        assert_eq!(rows[0].cells[0].range.slice(open_cells), "  1 ");
        assert_eq!(rows[0].cells[0].content.slice(open_cells), "1");
        assert_eq!(rows[0].cells[1].range.slice(open_cells), " 2  ");
        assert_eq!(rows[0].cells[1].content.slice(open_cells), "2");
    }

    #[test]
    fn line_container_prefix_resolves_nested_containers_tabs_and_lazy_lines() {
        let cases: &[(&str, usize, &str, usize, usize)] = &[
            ("> > ## Title\n", 0, "## Title", 4, 2),
            ("10. Parent\n    - > ## Deep\n", 1, "## Deep", 8, 1),
            ("[^n]:    > quoted\n", 0, "quoted", 11, 1),
            ("[^n]:Note\n", 0, "Note", 5, 0),
            ("[^n]: First\n\n    Second\n", 2, "Second", 4, 0),
            ("[^a]: [^b]: hi\n", 0, "hi", 12, 0),
            (">\t- item\n", 0, "item", 6, 1),
            ("> line 1\nlazy\n", 1, "lazy", 0, 0),
            ("> - a\n> lazy\n", 1, "lazy", 2, 1),
            (">     > indented\n", 0, "    > indented", 2, 1),
            ("- a\n  \n  b\n", 1, "", 2, 0),
            ("- a\n\n  b\n", 1, "", 0, 0),
        ];

        for &(src, line_idx, exp_rest, exp_col, exp_quotes) in cases {
            let doc = parse_blocks(src, Options::extended());
            let lines = split_lines(src);
            let line = lines[line_idx];
            let pfx = line_container_prefix(src, &doc.blocks, line.full);
            assert_eq!(
                &src[pfx.content_start..line.content.end()],
                exp_rest,
                "rest mismatch for {src:?} line {line_idx}"
            );
            assert_eq!(
                pfx.content_col, exp_col,
                "col mismatch for {src:?} line {line_idx}"
            );
            assert_eq!(
                pfx.quote_depth, exp_quotes,
                "quote depth mismatch for {src:?} line {line_idx}"
            );
        }

        // Partial tab inside an indented code line of a list item preserves
        // remaining `virtual_spaces`.
        let tab_code = "-\t  code\n";
        let doc = parse_blocks(tab_code, Options::extended());
        let line = split_lines(tab_code)[0];
        let pfx = line_container_prefix(tab_code, &doc.blocks, line.content);
        assert_eq!(&tab_code[pfx.content_start..line.content.end()], "  code");
        assert_eq!(pfx.content_col, 2);
        assert_eq!(pfx.virtual_spaces, 2);

        // A container whose half-open range ends right at `line.start()` (such
        // as an indented code line inside a list item ending with `\n`) does
        // not enclose the following blank line, matching `DocumentTree`
        // queries.
        let ended_list = "-     x\n  \nout\n";
        let full_doc = parse_blocks(ended_list, Options::extended());
        let tree = crate::DocumentTree::from_str(ended_list, Options::extended());
        let blank_line = split_lines(ended_list)[1].full;
        let full_pfx = line_container_prefix(ended_list, &full_doc.blocks, blank_line);
        let full_chain = line_container_chain(ended_list, &full_doc.blocks, blank_line);
        let tree_chain = tree.line_containers(blank_line);
        assert_eq!(full_chain, tree_chain);
        assert_eq!(full_pfx.content_start, blank_line.start());
        assert_eq!(full_pfx.content_col, 0);

        // `line_continuation_prefix` resolves trailing blank lines continuing
        // into open list items and footnotes (respecting CommonMark 5.2).
        let cont_pfx = line_continuation_prefix(ended_list, &full_doc.blocks, blank_line);
        assert_eq!(cont_pfx, tree.line_continuation_prefix(blank_line));
        assert_eq!(cont_pfx.content_start, blank_line.start() + 2);
        assert_eq!(cont_pfx.content_col, 2);

        let quote_list_blank = "> - item\n>   \n";
        let qdoc = parse_blocks(quote_list_blank, Options::extended());
        let qline = split_lines(quote_list_blank)[1].full;
        let qpfx = line_continuation_prefix(quote_list_blank, &qdoc.blocks, qline);
        assert_eq!(qpfx.quote_depth, 1);
        assert_eq!(qpfx.content_col, 4);

        // Empty list item allows continuation on the immediately following
        // line, but not after an intervening blank line (CommonMark 5.2).
        let empty_ok = "-\n  \n";
        let eok_doc = parse_blocks(empty_ok, Options::extended());
        let eok_line = split_lines(empty_ok)[1].full;
        assert_eq!(
            line_continuation_prefix(empty_ok, &eok_doc.blocks, eok_line).content_col,
            2
        );

        let empty_stopped = "-\n\n  \n";
        let est_doc = parse_blocks(empty_stopped, Options::extended());
        let est_line = split_lines(empty_stopped)[2].full;
        assert_eq!(
            line_continuation_prefix(empty_stopped, &est_doc.blocks, est_line).content_col,
            0
        );

        // Checkbox-only task items are non-empty even though
        // `extract_task_marker` consumes their first paragraph, so they still
        // continue after a blank line.
        let task_only = "- [x]\n\n  \n";
        let task_doc = parse_blocks(task_only, Options::extended());
        let task_line = split_lines(task_only)[2].full;
        assert_eq!(
            line_continuation_prefix(task_only, &task_doc.blocks, task_line).content_col,
            2
        );

        let footnote_blank = "[^a]: body\n    \n";
        let fdoc = parse_blocks(footnote_blank, Options::extended());
        let fline = split_lines(footnote_blank)[1].full;
        assert_eq!(
            line_continuation_prefix(footnote_blank, &fdoc.blocks, fline).content_col,
            4
        );
    }

    #[test]
    fn parse_list_and_task_markers_and_table_leading_pipe() {
        let bullet = parse_list_marker("  -   item\n", 0, Some(3)).expect("bullet");
        assert_eq!(bullet.kind, ListKind::Bullet { marker: b'-' });
        assert_eq!(bullet.indent_bytes, 2);
        assert_eq!(bullet.indent_cols, 2);
        assert_eq!(bullet.marker_bytes, 1);
        assert_eq!(bullet.ws_bytes, 3);
        assert_eq!(bullet.pad_cols, 3);
        assert_eq!(bullet.marker_width, 4);
        assert!(!bullet.is_empty_item);

        // >= 5 spaces of padding after marker uses CommonMark 5.2 width 1.
        let wide = parse_list_marker("-     code", 0, Some(3)).expect("wide bullet");
        assert_eq!(wide.pad_cols, 5);
        assert_eq!(wide.marker_width, 2);

        // Indentation beyond max_indent is rejected unless unrestricted.
        assert!(parse_list_marker("    - item", 0, Some(3)).is_none());
        let deep = parse_list_marker("    - item", 0, None).expect("unrestricted");
        assert_eq!(deep.indent_cols, 4);

        let ordered = parse_list_marker("10) item", 0, Some(3)).expect("ordered");
        assert_eq!(
            ordered.kind,
            ListKind::Ordered {
                start: 10,
                delimiter: b')',
            }
        );
        assert_eq!(ordered.marker_bytes, 3);
        assert_eq!(ordered.marker_width, 4);

        let task = parse_task_marker("[x]  done\n", false).expect("task");
        assert_eq!(task.state, TaskState::Checked);
        assert_eq!(task.marker_bytes, 3);
        assert_eq!(task.trailing_ws_bytes, 2);
        assert!(parse_task_marker("[x]tight", false).is_none());
        assert_eq!(
            parse_task_marker("[ ]", false).map(|t| (t.state, t.trailing_ws_bytes)),
            Some((TaskState::Unchecked, 0))
        );

        // Extended partial and canceled markers require `extended: true`.
        assert!(parse_task_marker("[~] wip", false).is_none());
        assert!(parse_task_marker("[/] wip", false).is_none());
        assert!(parse_task_marker("[-] dropped", false).is_none());

        let partial_tilde = parse_task_marker("[~] wip\n", true).expect("partial tilde");
        assert_eq!(partial_tilde.state, TaskState::Partial);
        assert_eq!(partial_tilde.marker_bytes, 3);
        assert_eq!(partial_tilde.trailing_ws_bytes, 1);

        let partial_slash = parse_task_marker("[/]\twip", true).expect("partial slash");
        assert_eq!(partial_slash.state, TaskState::Partial);
        assert_eq!(partial_slash.marker_bytes, 3);
        assert_eq!(partial_slash.trailing_ws_bytes, 1);

        let canceled = parse_task_marker("[-]", true).expect("canceled");
        assert_eq!(canceled.state, TaskState::Canceled);
        assert_eq!(canceled.marker_bytes, 3);
        assert_eq!(canceled.trailing_ws_bytes, 0);

        assert!(parse_task_marker("[~]tight", true).is_none());
        assert!(parse_task_marker("[/]tight", true).is_none());
        assert!(parse_task_marker("[-]tight", true).is_none());
        assert!(parse_task_marker("[-]: /url", true).is_none());

        let tbl = parse_blocks("| a | b |\n| - | - |\nc | d\n", Options::gfm());
        let BlockKind::Table { header, rows, .. } = &tbl.blocks[0].kind else {
            panic!("expected table");
        };
        assert!(header.has_leading_pipe);
        assert!(!rows[0].has_leading_pipe);
    }

    #[test]
    fn parses_leading_list_items_strips_prefixes_and_detects_pending_markers() {
        let bullet = parse_leading_list_item("    - [x] item\n      cont").expect("bullet");
        assert_eq!(bullet.kind, ListKind::Bullet { marker: b'-' });
        assert_eq!(bullet.marker_start, 4);
        assert_eq!(bullet.pre_quote_indent_cols, 0);
        assert_eq!(bullet.quote_depth, 0);
        assert_eq!(bullet.indent_cols, 4);
        assert!(!bullet.is_empty_item);

        let quoted = parse_leading_list_item("    > > 2) item").expect("quoted");
        assert_eq!(
            quoted.kind,
            ListKind::Ordered {
                start: 2,
                delimiter: b')',
            }
        );
        assert_eq!(quoted.pre_quote_indent_cols, 4);
        assert_eq!(quoted.quote_depth, 2);
        assert_eq!(quoted.indent_cols, 0);
        assert_eq!(&"    > > 2) item"[quoted.marker_start..], "2) item");

        let tab_quoted = parse_leading_list_item(">\t- item").expect("tab quoted");
        assert_eq!(tab_quoted.quote_depth, 1);
        assert_eq!(tab_quoted.indent_cols, 2);
        assert_eq!(&">\t- item"[tab_quoted.marker_start..], "- item");

        let empty = parse_leading_list_item("  -   ").expect("empty");
        assert!(empty.is_empty_item);

        for rejected in [
            "", "\n- item", "hello", "-foo", "---", "- - -", "* * *", "> ---", "> quote",
        ] {
            assert!(
                parse_leading_list_item(rejected).is_none(),
                "expected None for {rejected:?}"
            );
        }

        // Prefix stripping handles spaces, split tabs, quotes, and clamping.
        fn strip(
            line: &str,
            pre_q: usize,
            q: usize,
            indent: usize,
        ) -> (usize, &str) {
            let s = strip_list_container_prefix(line, pre_q, q, indent);
            (s.leading_spaces, s.rest)
        }
        assert_eq!(strip("    cont", 0, 0, 2), (0, "  cont"));
        assert_eq!(strip("\tcont", 0, 0, 2), (2, "cont"));
        assert_eq!(strip("\t\t- child", 0, 0, 2), (2, "\t- child"));
        assert_eq!(strip("  outer", 0, 0, 4), (0, "outer"));
        assert_eq!(strip("    ", 0, 0, 4), (0, ""));
        assert_eq!(strip(">   cont", 0, 1, 0), (0, "  cont"));
        assert_eq!(strip(">\t  cont", 0, 1, 2), (0, "  cont"));
        assert_eq!(strip(">", 0, 1, 0), (0, ""));
        assert_eq!(strip("> ", 0, 1, 0), (0, ""));
        assert_eq!(strip("> - outer", 0, 2, 0), (0, "- outer"));
        assert_eq!(strip("    > literal", 0, 1, 0), (0, "    > literal"));
        assert_eq!(strip("    > - two", 2, 1, 0), (0, "- two"));
        assert_eq!(strip("      > literal", 2, 1, 0), (0, "    > literal"));
        assert_eq!(strip("    >   cont", 4, 1, 0), (0, "  cont"));
        assert_eq!(strip("    cont", 4, 1, 0), (0, "cont"));

        // `LineContainerChain` exposes list container prefixes, pending empty
        // list markers after paragraphs, and paragraph-interruption status.
        let nested_src = "> - parent\n>   - first\n>   - ";
        let nested_doc = parse_blocks(nested_src, Options::extended());
        let nested_line = TextRange::new(23, nested_src.len());
        let nested_chain = line_container_chain(nested_src, &nested_doc.blocks, nested_line);
        let nested_prefix = nested_chain
            .list_item_container_prefix
            .as_ref()
            .expect("nested prefix");
        assert_eq!(nested_prefix.continuation, ">   ");
        assert_eq!(nested_prefix.blank, ">");
        assert!(!nested_chain.interrupts_paragraph);

        let tight_quote_src = "> para\n>- ";
        let tight_quote_doc = parse_blocks(tight_quote_src, Options::extended());
        let tight_quote_line = TextRange::new(7, tight_quote_src.len());
        let tight_quote_chain =
            line_container_chain(tight_quote_src, &tight_quote_doc.blocks, tight_quote_line);
        let tight_pending = tight_quote_chain
            .pending_empty_list_item
            .as_ref()
            .expect("tight quote pending");
        assert_eq!(tight_pending.container_prefix.continuation, "> ");
        assert_eq!(tight_pending.container_prefix.blank, ">");

        let pending_nested_src = "> - parent\n>   - ";
        let pending_nested_doc = parse_blocks(pending_nested_src, Options::extended());
        let pending_nested_line = TextRange::new(11, pending_nested_src.len());
        let pending_nested_chain = line_container_chain(
            pending_nested_src,
            &pending_nested_doc.blocks,
            pending_nested_line,
        );
        assert!(pending_nested_chain.pending_empty_list_item.is_some());
        assert!(pending_nested_chain.interrupts_paragraph);

        let pending_src = "paragraph\n- ";
        let pending_doc = parse_blocks(pending_src, Options::extended());
        let pending_line = TextRange::new(10, pending_src.len());
        let pending_chain = line_container_chain(pending_src, &pending_doc.blocks, pending_line);
        let pending = pending_chain
            .pending_empty_list_item
            .expect("pending empty bullet");
        assert_eq!(pending.kind, ListKind::Bullet { marker: b'-' });
        assert_eq!(pending.marker, TextRange::new(10, 11));
        assert_eq!(pending.prefix_end, 12);
        assert!(pending_chain.interrupts_paragraph);

        let task_pending_src = "1. parent\n   2. [ ] ";
        let task_pending_doc = parse_blocks(task_pending_src, Options::extended());
        let task_pending_line = TextRange::new(10, task_pending_src.len());
        let task_pending_chain = line_container_chain(
            task_pending_src,
            &task_pending_doc.blocks,
            task_pending_line,
        );
        let task_pending = task_pending_chain
            .pending_empty_list_item
            .expect("pending ordered task");
        assert_eq!(
            task_pending.kind,
            ListKind::Ordered {
                start: 2,
                delimiter: b'.',
            }
        );
        assert!(task_pending_chain.interrupts_paragraph);

        // Pending task marker detection respects parser task-list options.
        let ext_task_src = "para\n2. [~] ";
        let ext_task_line = TextRange::new(5, ext_task_src.len());
        let cm_doc = parse_blocks(ext_task_src, Options::commonmark());
        assert!(
            super::line_container_chain_with_options(
                ext_task_src,
                &cm_doc.blocks,
                ext_task_line,
                Options::commonmark(),
            )
            .pending_empty_list_item
            .is_none()
        );
        let gfm_doc = parse_blocks(ext_task_src, Options::gfm());
        assert!(
            super::line_container_chain_with_options(
                ext_task_src,
                &gfm_doc.blocks,
                ext_task_line,
                Options::gfm(),
            )
            .pending_empty_list_item
            .is_none()
        );
        let ext_doc = parse_blocks(ext_task_src, Options::extended());
        assert!(
            super::line_container_chain_with_options(
                ext_task_src,
                &ext_doc.blocks,
                ext_task_line,
                Options::extended(),
            )
            .pending_empty_list_item
            .is_some()
        );
        let gfm_task_src = "para\n2. [ ] ";
        let gfm_task_line = TextRange::new(5, gfm_task_src.len());
        let cm_gfm_doc = parse_blocks(gfm_task_src, Options::commonmark());
        assert!(
            super::line_container_chain_with_options(
                gfm_task_src,
                &cm_gfm_doc.blocks,
                gfm_task_line,
                Options::commonmark(),
            )
            .pending_empty_list_item
            .is_none()
        );
        let gfm_std_doc = parse_blocks(gfm_task_src, Options::gfm());
        assert!(
            super::line_container_chain_with_options(
                gfm_task_src,
                &gfm_std_doc.blocks,
                gfm_task_line,
                Options::gfm(),
            )
            .pending_empty_list_item
            .is_some()
        );

        // Repeated markers on long lines rebase in linear time without
        // rescanning suffixes for thematic breaks.
        let mut long_line = "- ".repeat(5_000);
        long_line.push('x');
        let long_leading = parse_leading_list_item(&long_line).expect("long list line");
        let empty_prefix = super::ListContainerPrefix {
            continuation: String::new(),
            blank: String::new(),
        };
        assert_eq!(
            super::rebase_list_item(long_leading, &empty_prefix, "\n"),
            long_line
        );

        // Non-marker paragraph continuations starting with digits or markers
        // are rejected without matching as pending empty list items.
        for non_pending in [
            "para\n2026 was a great year",
            "para\n1234567890. too many digits",
            "para\n2. [ ] has text",
            "para\n2.     [ ]",
        ] {
            let doc = parse_blocks(non_pending, Options::extended());
            let line = TextRange::new(5, non_pending.len());
            assert!(
                line_container_chain(non_pending, &doc.blocks, line)
                    .pending_empty_list_item
                    .is_none(),
                "expected no pending item for {non_pending:?}"
            );
        }

        // Leading blank lines before a list item must not report
        // `interrupts_paragraph`.
        let leading_blank = "\n- ";
        let lb_doc = parse_blocks(leading_blank, Options::extended());
        let lb_chain = line_container_chain(leading_blank, &lb_doc.blocks, TextRange::new(1, 3));
        assert!(!lb_chain.interrupts_paragraph);
    }
}
