use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

pub use crate::ast_ops::shift_block;
pub use crate::ast_ops::shift_inlines;
pub use crate::ast_ops::shift_link_def;
use crate::span::TextRange;
use crate::text::LabelKey;

/// Leading frontmatter delimiter format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FrontmatterKind {
    /// YAML frontmatter opened by `---` and closed by `---` or `...`.
    Yaml,
    /// TOML frontmatter opened and closed by `+++`.
    Toml,
}

/// Exact byte spans for a leading YAML or TOML frontmatter block.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FrontmatterSpan {
    pub kind: FrontmatterKind,
    /// Range covering `0..close_fence.end()` (excluding the closing line
    /// ending).
    pub range: TextRange,
    /// Full range covering `0..body_start` (including the closing line ending
    /// when present).
    pub full_range: TextRange,
    /// Opening fence line (`---` or `+++`), excluding line ending.
    pub open_fence: TextRange,
    /// Body byte range between opening and closing fences.
    pub body: TextRange,
    /// Closing fence line (`---`, `...`, or `+++`), excluding line ending.
    pub close_fence: TextRange,
}

/// Heading level from 1 (`#`) to 6 (`######`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum HeadingLevel {
    H1 = 1,
    H2 = 2,
    H3 = 3,
    H4 = 4,
    H5 = 5,
    H6 = 6,
}

impl HeadingLevel {
    /// Converts a numeric level `1..=6` into a `HeadingLevel`.
    pub const fn from_u8(level: u8) -> Option<Self> {
        match level {
            1 => Some(Self::H1),
            2 => Some(Self::H2),
            3 => Some(Self::H3),
            4 => Some(Self::H4),
            5 => Some(Self::H5),
            6 => Some(Self::H6),
            _ => None,
        }
    }

    /// Returns the numeric heading level `1..=6`.
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Returns the numeric heading level as `usize`.
    pub const fn as_usize(self) -> usize {
        self as usize
    }
}

/// Syntactic style of a heading block.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HeadingStyle {
    /// Leading `#` markers on a single line.
    Atx,
    /// Multi-line heading underlined by `=` or `-`.
    Setext,
}

/// Parsed attributes attached to the end of an ATX heading (`{#id .class
/// k=v}`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeadingAttributes {
    /// Source span of the entire `{...}` attribute block.
    pub range: TextRange,
    /// Optional `#id` value.
    pub id: Option<String>,
    /// Class names from `.class` entries, in source order.
    pub classes: Vec<String>,
    /// Key-value pairs from `key=value` or bare `key` entries.
    pub attrs: Vec<(String, Option<String>)>,
}

/// GitHub blockquote alert category.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AlertKind {
    Note,
    Tip,
    Important,
    Warning,
    Caution,
}

impl AlertKind {
    /// Parses a case-insensitive GitHub alert tag such as `[!NOTE]`.
    pub fn from_tag(tag: &str) -> Option<Self> {
        if tag.eq_ignore_ascii_case("[!note]") {
            Some(Self::Note)
        } else if tag.eq_ignore_ascii_case("[!tip]") {
            Some(Self::Tip)
        } else if tag.eq_ignore_ascii_case("[!important]") {
            Some(Self::Important)
        } else if tag.eq_ignore_ascii_case("[!warning]") {
            Some(Self::Warning)
        } else if tag.eq_ignore_ascii_case("[!caution]") {
            Some(Self::Caution)
        } else {
            None
        }
    }

    /// Returns the canonical lowercase alert marker text.
    pub const fn tag(self) -> &'static str {
        match self {
            Self::Note => "[!note]",
            Self::Tip => "[!tip]",
            Self::Important => "[!important]",
            Self::Warning => "[!warning]",
            Self::Caution => "[!caution]",
        }
    }
}

/// GitHub alert header inside a blockquote.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Alert {
    pub kind: AlertKind,
    /// Byte range of the `[!...]` marker token.
    pub marker: TextRange,
}

/// List ordering and marker style.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ListKind {
    /// Unordered list using `-`, `*`, or `+`.
    Bullet { marker: u8 },
    /// Ordered list using `.` or `)` after digits.
    Ordered { start: u64, delimiter: u8 },
}

/// Completion state of a task list checkbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TaskState {
    /// Unchecked checkbox (`[ ]` or ASCII task whitespace).
    Unchecked,
    /// Checked checkbox (`[x]` or `[X]`).
    Checked,
    /// Partially completed checkbox (`[~]` or `[/]`).
    Partial,
    /// Canceled checkbox (`[-]`).
    Canceled,
}

/// Task list checkbox (`[ ]`, `[x]`, `[X]`, and when extended task lists are
/// enabled, `[~]`, `[/]`, `[-]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TaskMarker {
    /// Byte range of the 3-byte checkbox token.
    pub range: TextRange,
    pub state: TaskState,
}

/// One item inside a bullet or ordered list.
#[derive(Clone)]
pub struct ListItem {
    pub range: TextRange,
    /// Byte range of the item marker (e.g. `-` or `1.`).
    pub marker: TextRange,
    /// Starting column of the item's content area after its marker.
    pub content_col: usize,
    /// Required indentation in columns (relative to the enclosing container)
    /// for continuation lines belonging to this list item.
    pub indent_cols: usize,
    /// Visual column width of the marker token plus its CommonMark effective
    /// separating padding (for example `2` for `- `, `3` for `1. `, `4` for
    /// `10. ` or `-   `).
    pub marker_width: usize,
    /// True when at least one horizontal whitespace byte follows `marker` on
    /// its opening line.
    pub has_marker_ws: bool,
    /// True when an enclosing list item or footnote definition started on the
    /// same opening line as `marker`.
    pub has_same_line_container: bool,
    /// Optional GFM task list checkbox at the start of the first paragraph.
    pub task: Option<TaskMarker>,
    pub children: Vec<Block>,
}

/// One source line inside a fenced or indented code block.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CodeLine {
    /// Byte range of the code text on this line (including trailing line ending
    /// when present in the block).
    pub range: TextRange,
    /// Extra leading spaces produced when a tab stop was partially consumed by
    /// block indentation or container prefixes.
    pub synthesized_spaces: usize,
}

#[inline]
fn apply_code_line_offset(
    value: usize,
    offset: i128,
) -> usize {
    let shifted = (value as i128)
        .checked_add(offset)
        .expect("CodeLines byte offset overflow");
    usize::try_from(shifted).expect("CodeLines byte offset out of usize range")
}

#[inline]
fn shift_code_line_range(
    range: TextRange,
    offset: i128,
) -> TextRange {
    if offset == 0 {
        range
    } else {
        TextRange::new(
            apply_code_line_offset(range.start(), offset),
            apply_code_line_offset(range.end(), offset),
        )
    }
}

impl CodeLine {
    #[inline]
    fn shift(
        self,
        offset: i128,
    ) -> Self {
        if offset == 0 {
            self
        } else {
            Self {
                range: shift_code_line_range(self.range, offset),
                synthesized_spaces: self.synthesized_spaces,
            }
        }
    }
}

/// Shared, lazily shifted sequence of [`CodeLine`] entries inside a fenced or
/// indented code block.
///
/// Cloning and shifting are `O(1)` because line spans share an
/// `Arc<[CodeLine]>` and apply an accumulated byte offset on access. Querying
/// an incremental range that overlaps a large code block therefore never clones
/// or scans its full line list.
#[derive(Clone)]
pub struct CodeLines {
    lines: Arc<[CodeLine]>,
    offset: i128,
}

impl CodeLines {
    /// Builds a `CodeLines` sequence from lines in non-decreasing source order.
    ///
    /// # Panics
    ///
    /// Panics if any adjacent pair violates `prev.range.end() <=
    /// next.range.start()`.
    #[track_caller]
    pub fn new(lines: Vec<CodeLine>) -> Self {
        assert!(
            lines
                .windows(2)
                .all(|w| w[0].range.end() <= w[1].range.start()),
            "CodeLines must be in non-decreasing source order"
        );
        Self {
            lines: Arc::from(lines),
            offset: 0,
        }
    }

    /// Returns the number of code lines in the block.
    #[inline]
    pub fn len(&self) -> usize {
        self.lines.len()
    }

    /// Returns `true` when the code block has no content lines.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    /// Returns the `index`-th [`CodeLine`] with its absolute byte range, if in
    /// bounds.
    #[inline]
    pub fn get(
        &self,
        index: usize,
    ) -> Option<CodeLine> {
        self.lines.get(index).map(|l| l.shift(self.offset))
    }

    /// Returns the first [`CodeLine`] with its absolute byte range, if any.
    #[inline]
    pub fn first(&self) -> Option<CodeLine> {
        self.lines.first().map(|l| l.shift(self.offset))
    }

    /// Returns the last [`CodeLine`] with its absolute byte range, if any.
    #[inline]
    pub fn last(&self) -> Option<CodeLine> {
        self.lines.last().map(|l| l.shift(self.offset))
    }

    /// Iterates over all [`CodeLine`]s in source order.
    #[inline]
    pub fn iter(&self) -> CodeLinesIter<'_> {
        CodeLinesIter {
            lines: &self.lines,
            offset: self.offset,
        }
    }

    /// Returns an iterator over the [`CodeLine`]s whose byte ranges overlap
    /// `range` (matching [`TextRange::overlaps`], so empty ranges are
    /// excluded), located in `O(log L)` via binary search.
    pub fn lines_in_range(
        &self,
        range: TextRange,
    ) -> impl DoubleEndedIterator<Item = CodeLine> + std::iter::FusedIterator + Clone + '_ {
        let slice = if range.is_empty() || self.lines.is_empty() {
            &[][..]
        } else {
            let lo = self.lines.partition_point(|l| {
                shift_code_line_range(l.range, self.offset).end() <= range.start()
            });
            let hi = self.lines.partition_point(|l| {
                shift_code_line_range(l.range, self.offset).start() < range.end()
            });
            &self.lines[lo..hi.max(lo)]
        };
        CodeLinesIter {
            lines: slice,
            offset: self.offset,
        }
        .filter(|l| !l.range.is_empty())
    }

    /// Copies all shifted [`CodeLine`]s into an owned `Vec`.
    pub fn to_vec(&self) -> Vec<CodeLine> {
        self.iter().collect()
    }

    pub(crate) fn shift(
        &mut self,
        delta: isize,
    ) {
        if self.lines.is_empty() || delta == 0 {
            return;
        }
        let next = self.offset + delta as i128;
        // Validate both endpoints in O(1) so underflow or overflow panics
        // eagerly just like `TextRange::shift`.
        let _ = shift_code_line_range(self.lines[0].range, next);
        let _ = shift_code_line_range(self.lines[self.lines.len() - 1].range, next);
        self.offset = next;
    }

    #[cfg(test)]
    pub(crate) fn ptr_eq(
        &self,
        other: &Self,
    ) -> bool {
        Arc::ptr_eq(&self.lines, &other.lines)
    }
}

impl Default for CodeLines {
    fn default() -> Self {
        Self {
            lines: Arc::from([]),
            offset: 0,
        }
    }
}

impl From<Vec<CodeLine>> for CodeLines {
    fn from(lines: Vec<CodeLine>) -> Self {
        Self::new(lines)
    }
}

impl PartialEq for CodeLines {
    fn eq(
        &self,
        other: &Self,
    ) -> bool {
        if Arc::ptr_eq(&self.lines, &other.lines) && self.offset == other.offset {
            return true;
        }
        if self.lines.len() != other.lines.len() {
            return false;
        }
        if self.offset == other.offset {
            return *self.lines == *other.lines;
        }
        self.iter().eq(other.iter())
    }
}

impl Eq for CodeLines {}

impl std::fmt::Debug for CodeLines {
    fn fmt(
        &self,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

impl<'a> IntoIterator for &'a CodeLines {
    type IntoIter = CodeLinesIter<'a>;
    type Item = CodeLine;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// Iterator over shifted [`CodeLine`] entries yielded by [`CodeLines`].
#[derive(Clone, Debug)]
pub struct CodeLinesIter<'a> {
    lines: &'a [CodeLine],
    offset: i128,
}

impl Iterator for CodeLinesIter<'_> {
    type Item = CodeLine;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let (&first, rest) = self.lines.split_first()?;
        self.lines = rest;
        Some(first.shift(self.offset))
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.lines.len(), Some(self.lines.len()))
    }
}

impl DoubleEndedIterator for CodeLinesIter<'_> {
    #[inline]
    fn next_back(&mut self) -> Option<Self::Item> {
        let (&last, rest) = self.lines.split_last()?;
        self.lines = rest;
        Some(last.shift(self.offset))
    }
}

impl ExactSizeIterator for CodeLinesIter<'_> {}
impl std::iter::FusedIterator for CodeLinesIter<'_> {}

/// Fenced versus indented code block metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CodeBlockKind {
    Fenced {
        fence_char: u8,
        fence_len: usize,
        /// Byte range of the opening fence line (excluding line ending).
        open_fence: TextRange,
        /// Unescaped info string after the opening fence.
        info: String,
        /// Raw source range of the info string, if non-empty.
        info_range: Option<TextRange>,
        /// First whitespace-delimited token of the info string, if any.
        language: Option<String>,
        /// Byte range of the closing fence line (excluding line ending), if
        /// closed before end of container or document.
        close_fence: Option<TextRange>,
    },
    Indented,
}

/// One source line inside a paragraph or heading.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TextLine {
    /// Byte range of the text on this line (excluding trailing line ending).
    ///
    /// Leading block indentation is stripped on the first line; continuation
    /// lines retain post-container whitespace so inline code spans and raw HTML
    /// see literal spaces while soft breaks strip surrounding spaces.
    pub range: TextRange,
    /// Extra leading spaces produced when a tab stop was partially consumed by
    /// enclosing container prefixes on a continuation line.
    pub synthesized_spaces: usize,
}

/// One source line inside an HTML block.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HtmlLine {
    /// Byte range of the HTML text on this line (excluding trailing line
    /// ending).
    pub range: TextRange,
    /// Extra leading spaces produced when a tab stop was partially consumed by
    /// enclosing container prefixes.
    pub synthesized_spaces: usize,
}

/// CommonMark HTML block classification (types 1 through 7).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum HtmlBlockKind {
    /// Type 1: `<pre>`, `<script>`, `<style>`, `<textarea>`.
    RawTag = 1,
    /// Type 2: `<!-- ... -->`.
    Comment = 2,
    /// Type 3: `<? ... ?>`.
    ProcessingInstruction = 3,
    /// Type 4: `<!A ... >`.
    Declaration = 4,
    /// Type 5: `<![CDATA[ ... ]]>`.
    Cdata = 5,
    /// Type 6: standard block-level HTML tags.
    BlockTag = 6,
    /// Type 7: single complete open or closing tag on its own line.
    CompleteTag = 7,
}

/// GFM table column alignment.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Hash)]
pub enum Alignment {
    #[default]
    None,
    Left,
    Center,
    Right,
}

/// One cell in a GFM table row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableCell {
    /// Source range of the raw cell slice between pipe delimiters.
    pub range: TextRange,
    /// Trimmed content range parsed for inline elements.
    pub content: TextRange,
    pub inlines: Vec<Inline>,
}

/// One row (header or body) in a GFM table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableRow {
    pub range: TextRange,
    /// Whether this row starts with an unescaped leading `|` (after optional
    /// horizontal whitespace).
    pub has_leading_pipe: bool,
    /// Parsed cells present in this source row, truncated to the table's column
    /// count. Any missing trailing cells are implicitly empty.
    pub cells: Vec<TableCell>,
}

/// A parsed link reference definition (`[label]: destination "title"`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkDef {
    pub range: TextRange,
    /// Raw label text between `[` and `]`.
    pub label: String,
    /// CommonMark-normalized lookup key for `label`.
    pub normalized_label: LabelKey,
    pub label_range: TextRange,
    /// Unescaped and entity-decoded destination URL (shared across references).
    pub destination: Arc<str>,
    pub destination_range: TextRange,
    /// Optional unescaped and entity-decoded link title (shared across
    /// references).
    pub title: Option<Arc<str>>,
    pub title_range: Option<TextRange>,
}

/// Syntactic form of a Markdown link or image.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LinkKind {
    /// `[text](dest "title")`.
    Inline,
    /// `[text][ref]`.
    FullReference,
    /// `[label][]`.
    CollapsedReference,
    /// `[label]`.
    ShortcutReference,
    /// `<https://example.com>`.
    Autolink,
    /// `<user@example.com>`.
    EmailAutolink,
    /// Bare GFM autolink literal (`https://...`, `www....`, `user@host`).
    ExtendedAutolink,
}

/// A block-level Markdown syntax node.
///
/// `Clone`, `Debug`, `PartialEq`, `Eq`, and `Drop` are implemented iteratively
/// so arbitrarily deep trees never overflow the call stack.
#[derive(PartialEq, Eq)]
pub struct Block {
    pub range: TextRange,
    pub kind: BlockKind,
}

/// Payload for each block-level syntax node.
#[derive(Clone)]
pub enum BlockKind {
    Frontmatter {
        kind: FrontmatterKind,
        /// Opening fence line (`---` or `+++`), excluding line ending.
        open_fence: TextRange,
        /// Body byte range between opening and closing fences.
        body: TextRange,
        /// Closing fence line (`---`, `...`, or `+++`), excluding line ending.
        close_fence: TextRange,
        /// Full byte range covering `0..body_start` (inclusive of the closing
        /// fence line's trailing line ending when present).
        full_range: TextRange,
    },
    Heading {
        level: HeadingLevel,
        style: HeadingStyle,
        /// Leading `#` marker for ATX headings, or underline span for Setext.
        marker: TextRange,
        /// Bounding source span of the heading text content.
        content: TextRange,
        /// Content lines (stripped of enclosing container prefixes, preserving
        /// continuation whitespace and virtual spaces from partially consumed
        /// tabs) used for inline parsing.
        lines: Vec<TextLine>,
        /// Optional trailing closing `#` sequence on ATX headings.
        closing_marker: Option<TextRange>,
        /// Optional `{#id .class k=v}` attributes on ATX headings.
        attributes: Option<HeadingAttributes>,
        inlines: Vec<Inline>,
    },
    Paragraph {
        /// Individual line segments belonging to this paragraph, preserving
        /// continuation whitespace and partial-tab virtual spaces.
        lines: Vec<TextLine>,
        inlines: Vec<Inline>,
    },
    BlockQuote {
        /// Byte range of each `>` marker belonging directly to this blockquote.
        marker_ranges: Vec<TextRange>,
        /// Optional GitHub alert tag (`[!NOTE]`, etc.).
        alert: Option<Alert>,
        children: Vec<Block>,
    },
    List {
        kind: ListKind,
        tight: bool,
        /// True when an ordered list uses repeated `1.` / `1)` auto-numbering
        /// (including single-item ordered lists starting at `1`).
        auto_numbered: bool,
        items: Vec<ListItem>,
    },
    CodeBlock {
        kind: CodeBlockKind,
        lines: CodeLines,
    },
    HtmlBlock {
        kind: HtmlBlockKind,
        /// Content lines (after stripping enclosing container prefixes,
        /// preserving virtual spaces from partially consumed tabs).
        lines: Vec<HtmlLine>,
    },
    Table {
        alignments: Vec<Alignment>,
        header: TableRow,
        /// Byte range of the delimiter row (`| --- | :---: |`).
        delimiter_range: TextRange,
        rows: Vec<TableRow>,
    },
    FootnoteDefinition {
        label: String,
        label_range: TextRange,
        /// Byte range of `[^label]:`.
        marker_range: TextRange,
        children: Vec<Block>,
    },
    LinkDefinition(LinkDef),
    ThematicBreak {
        marker: TextRange,
    },
}

/// An inline-level Markdown syntax node.
///
/// `Clone`, `Debug`, `PartialEq`, `Eq`, and `Drop` are implemented iteratively
/// so arbitrarily deep trees never overflow the call stack.
#[derive(PartialEq, Eq)]
pub struct Inline {
    pub range: TextRange,
    pub kind: InlineKind,
}

/// Payload for each inline-level syntax node.
#[derive(Clone)]
pub enum InlineKind {
    /// Plain literal text slice (exact substring of source at `range`).
    Text,
    /// Backslash-escaped ASCII punctuation (`\*` -> `*`).
    Escape { ch: char },
    /// HTML named or numeric character reference (`&amp;` -> `&`).
    Entity { decoded: String },
    /// Soft line break (single newline inside inline content).
    SoftBreak,
    /// Hard line break (trailing backslash or two or more spaces before `\n`).
    HardBreak { backslash: bool },
    /// Inline code span (`` `code` ``).
    CodeSpan {
        ticks: usize,
        content_range: TextRange,
        value: String,
    },
    /// Italic / emphasis (`*text*` or `_text_`).
    Emphasis { marker: u8, children: Vec<Inline> },
    /// Bold / strong emphasis (`**text**` or `__text__`).
    Strong { marker: u8, children: Vec<Inline> },
    /// Strikethrough (`~~text~~`, or `~text~` when subscript is disabled).
    Strikethrough {
        marker_len: usize,
        children: Vec<Inline>,
    },
    /// Superscript (`^text^`).
    Superscript { children: Vec<Inline> },
    /// Subscript (`~text~`).
    Subscript { children: Vec<Inline> },
    /// Inserted or underlined text (`++text++`).
    Insert { children: Vec<Inline> },
    /// Highlighted or marked text (`==text==`).
    Highlight { children: Vec<Inline> },
    /// Hyperlink.
    Link {
        kind: LinkKind,
        /// Exact source byte range strictly between the opening and closing
        /// label delimiters (`[`..`]` for bracketed links, `<`..`>` for angle
        /// autolinks, `None` for bare extended autolinks).
        ///
        /// For multiline bracketed links inside containers, `label_range.end()`
        /// is always the exact byte offset of the closing `]` in the source.
        label_range: Option<TextRange>,
        /// Exact source byte range strictly between `[` and `]` for the
        /// explicit reference label in full reference links (`[text][ref]`).
        ref_label_range: Option<TextRange>,
        destination: Arc<str>,
        title: Option<Arc<str>>,
        children: Vec<Inline>,
    },
    /// Inline or reference image.
    Image {
        kind: LinkKind,
        /// Exact source byte range strictly between `![` and the closing `]`.
        label_range: Option<TextRange>,
        /// Exact source byte range strictly between `[` and `]` for the
        /// explicit reference label in full reference images (`![alt][ref]`).
        ref_label_range: Option<TextRange>,
        destination: Arc<str>,
        title: Option<Arc<str>>,
        children: Vec<Inline>,
    },
    /// Footnote reference (`[^label]`).
    FootnoteReference { label: String },
    /// Raw inline HTML tag, comment, declaration, processing instruction, or
    /// CDATA section.
    InlineHtml,
    /// Inline LaTeX math (`$...$`).
    InlineMath { latex: String },
    /// Display LaTeX math (`$$...$$`).
    DisplayMath { latex: String },
}

impl Block {
    /// Returns exact frontmatter spans when this block is a
    /// [`BlockKind::Frontmatter`].
    pub fn as_frontmatter(&self) -> Option<FrontmatterSpan> {
        let BlockKind::Frontmatter {
            kind,
            open_fence,
            body,
            close_fence,
            full_range,
        } = self.kind
        else {
            return None;
        };
        Some(FrontmatterSpan {
            kind,
            range: self.range,
            full_range,
            open_fence,
            body,
            close_fence,
        })
    }

    /// Returns the opening prefix range (`#` markers plus following horizontal
    /// whitespace) for an ATX heading, or `None` for non-ATX blocks.
    pub fn atx_opening_range(&self) -> Option<TextRange> {
        let BlockKind::Heading {
            style: HeadingStyle::Atx,
            marker,
            content,
            ..
        } = &self.kind
        else {
            return None;
        };
        Some(TextRange::new(
            marker.start(),
            content.start().max(marker.end()),
        ))
    }

    /// Returns the full closing `#` sequence range (including preceding
    /// horizontal whitespace, plus trailing whitespace when no heading
    /// attributes follow the closing `#` markers) for an ATX heading.
    pub fn atx_closing_range(&self) -> Option<TextRange> {
        let BlockKind::Heading {
            style: HeadingStyle::Atx,
            content,
            closing_marker: Some(closing),
            attributes,
            ..
        } = &self.kind
        else {
            return None;
        };
        let (start, end) = match attributes {
            Some(attr) if attr.range.start() >= closing.end() => {
                // `# Title   ###   {#id}`: keep `{#id}` and the spaces before
                // it.
                (content.end().min(closing.start()), closing.end())
            }
            Some(attr) => {
                // `# Title  {#id}   ###  `: include spaces between `{#id}` and
                // `###` plus any trailing spaces up to line content end.
                (
                    attr.range.end().min(closing.start()),
                    self.range.end().max(closing.end()),
                )
            }
            None => {
                // `# Title   ###  `: include preceding and trailing spaces.
                (
                    content.end().min(closing.start()),
                    self.range.end().max(closing.end()),
                )
            }
        };
        Some(TextRange::new(start, end))
    }
}

impl Inline {
    /// Returns the exact opening and closing syntax delimiter ranges for
    /// delimited inline nodes, or `None` for undelimited nodes (`Text`,
    /// `Escape`, `Entity`, `SoftBreak`, `HardBreak`, `ExtendedAutolink`,
    /// `FootnoteReference`, `InlineHtml`).
    pub fn delimiter_ranges(&self) -> Option<(TextRange, TextRange)> {
        let start = self.range.start();
        let end = self.range.end();
        let symmetric = |width: usize| -> Option<(TextRange, TextRange)> {
            if width == 0 || self.range.len() < 2 * width {
                return None;
            }
            Some((
                TextRange::new(start, start + width),
                TextRange::new(end - width, end),
            ))
        };
        match &self.kind {
            InlineKind::Emphasis { .. }
            | InlineKind::Superscript { .. }
            | InlineKind::Subscript { .. }
            | InlineKind::InlineMath { .. } => symmetric(1),
            InlineKind::Strong { .. }
            | InlineKind::Insert { .. }
            | InlineKind::Highlight { .. }
            | InlineKind::DisplayMath { .. } => symmetric(2),
            InlineKind::Strikethrough { marker_len, .. } => symmetric(*marker_len),
            InlineKind::CodeSpan { ticks, .. } => symmetric(*ticks),
            InlineKind::Link {
                label_range: Some(label),
                ..
            }
            | InlineKind::Image {
                label_range: Some(label),
                ..
            } => Some((
                TextRange::new(start, label.start().max(start)),
                TextRange::new(label.end().min(end), end),
            )),
            _ => None,
        }
    }

    /// Returns the exact inner content range strictly between the opening and
    /// closing delimiters of a delimited inline node.
    pub fn content_range(&self) -> Option<TextRange> {
        let (open, close) = self.delimiter_ranges()?;
        Some(TextRange::new(open.end(), close.start().max(open.end())))
    }
}

/// Complete or windowed syntax tree produced on demand from a document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyntaxTree {
    pub range: TextRange,
    pub blocks: Vec<Block>,
    /// Document-wide link reference definitions keyed by normalized label.
    pub link_defs: Arc<BTreeMap<LabelKey, LinkDef>>,
    /// Document-wide defined footnote labels keyed by normalized label.
    pub footnote_defs: Arc<BTreeSet<LabelKey>>,
}

impl SyntaxTree {
    /// Creates an empty syntax tree covering `range`.
    pub fn empty(range: TextRange) -> Self {
        Self {
            range,
            blocks: Vec::new(),
            link_defs: Arc::new(BTreeMap::new()),
            footnote_defs: Arc::new(BTreeSet::new()),
        }
    }

    /// Returns true if the tree contains no block nodes.
    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::AlertKind;
    use super::Block;
    use super::BlockKind;
    use super::HeadingLevel;
    use super::HeadingStyle;
    use super::Inline;
    use super::InlineKind;
    use super::ListItem;
    use super::ListKind;
    use super::TextLine;
    use super::shift_block;
    use crate::span::TextRange;

    #[test]
    fn heading_levels_and_alert_tags_round_trip() {
        for n in 1..=6u8 {
            let level = HeadingLevel::from_u8(n).expect("valid level");
            assert_eq!(level.as_u8(), n);
            assert_eq!(level.as_usize(), usize::from(n));
        }
        assert_eq!(HeadingLevel::from_u8(0), None);
        assert_eq!(HeadingLevel::from_u8(7), None);

        for kind in [
            AlertKind::Note,
            AlertKind::Tip,
            AlertKind::Important,
            AlertKind::Warning,
            AlertKind::Caution,
        ] {
            assert_eq!(AlertKind::from_tag(kind.tag()), Some(kind));
            assert_eq!(AlertKind::from_tag(&kind.tag().to_uppercase()), Some(kind));
        }
        assert_eq!(AlertKind::from_tag("[!unknown]"), None);
    }

    #[test]
    fn shift_block_updates_nested_inline_and_marker_ranges() {
        let mut block = Block {
            range: TextRange::new(0, 12),
            kind: BlockKind::Heading {
                level: HeadingLevel::H2,
                style: HeadingStyle::Atx,
                marker: TextRange::new(0, 2),
                content: TextRange::new(3, 12),
                lines: vec![TextLine {
                    range: TextRange::new(3, 12),
                    synthesized_spaces: 0,
                }],
                closing_marker: None,
                attributes: None,
                inlines: vec![Inline {
                    range: TextRange::new(3, 12),
                    kind: InlineKind::Strong {
                        marker: b'*',
                        children: vec![Inline {
                            range: TextRange::new(5, 10),
                            kind: InlineKind::Text,
                        }],
                    },
                }],
            },
        };
        shift_block(&mut block, 10);
        assert_eq!(block.range, TextRange::new(10, 22));
        let BlockKind::Heading {
            marker,
            content,
            inlines,
            ..
        } = &block.kind
        else {
            panic!("expected heading");
        };
        assert_eq!(*marker, TextRange::new(10, 12));
        assert_eq!(*content, TextRange::new(13, 22));
        assert_eq!(inlines[0].range, TextRange::new(13, 22));
        let InlineKind::Strong { children, .. } = &inlines[0].kind else {
            panic!("expected strong");
        };
        assert_eq!(children[0].range, TextRange::new(15, 20));
    }

    #[test]
    fn deeply_nested_blocks_and_inlines_clone_eq_debug_shift_and_drop_safely() {
        let depth = 10_000usize;
        let mut inline = Inline {
            range: TextRange::new(0, 1),
            kind: InlineKind::Text,
        };
        for _ in 0..depth {
            inline = Inline {
                range: TextRange::new(0, 1),
                kind: InlineKind::Emphasis {
                    marker: b'*',
                    children: vec![inline],
                },
            };
        }
        let mut block = Block {
            range: TextRange::new(0, 1),
            kind: BlockKind::Paragraph {
                lines: vec![TextLine {
                    range: TextRange::new(0, 1),
                    synthesized_spaces: 0,
                }],
                inlines: vec![inline],
            },
        };
        for i in 0..depth {
            block = if i % 2 == 0 {
                Block {
                    range: TextRange::new(0, 1),
                    kind: BlockKind::BlockQuote {
                        marker_ranges: vec![TextRange::new(0, 1)],
                        alert: None,
                        children: vec![block],
                    },
                }
            } else {
                Block {
                    range: TextRange::new(0, 1),
                    kind: BlockKind::List {
                        kind: ListKind::Bullet { marker: b'-' },
                        tight: true,
                        auto_numbered: false,
                        items: vec![ListItem {
                            range: TextRange::new(0, 1),
                            marker: TextRange::new(0, 1),
                            content_col: 2,
                            indent_cols: 2,
                            marker_width: 2,
                            has_marker_ws: true,
                            has_same_line_container: false,
                            task: None,
                            children: vec![block],
                        }],
                    },
                }
            };
        }

        let cloned = block.clone();
        assert_eq!(block, cloned);

        let debug_str = format!("{block:?}");
        assert!(debug_str.starts_with("Block { range: "));
        assert!(debug_str.contains("Emphasis"));

        let mut shifted = cloned;
        shift_block(&mut shifted, 5);
        assert_eq!(shifted.range, TextRange::new(5, 6));
        assert_ne!(block, shifted);

        drop(block);
        drop(shifted);
    }

    #[test]
    fn block_and_inline_cst_span_helpers_match_source_exactly() {
        use crate::options::Options;
        use crate::tree::parse;

        let cases = [
            ("##   Title   ###  ", "##   ", Some("   ###  ")),
            ("## Title  ###  {#id}  ", "## ", Some("  ###")),
            ("## Title  {#id}  ###  ", "## ", Some("  ###  ")),
            ("##   ###  ", "##   ", Some("###  ")),
            ("##   ", "##   ", None),
            ("##", "##", None),
        ];
        for (src, exp_open, exp_close) in cases {
            let tree = parse(src, Options::extended());
            let block = &tree.blocks[0];
            assert_eq!(
                block.atx_opening_range().map(|r| r.slice(src)),
                Some(exp_open),
                "opening mismatch for {src:?}"
            );
            assert_eq!(
                block.atx_closing_range().map(|r| r.slice(src)),
                exp_close,
                "closing mismatch for {src:?}"
            );
        }

        // Trailing spaces on Setext underlines and thematic breaks stay inside
        // `block.range` while `marker` stays exact.
        let setext = "Title\n===   \n\n---   \n";
        let tree = parse(setext, Options::extended());
        assert_eq!(tree.blocks[0].range.slice(setext), "Title\n===   ");
        let BlockKind::Heading { marker, .. } = &tree.blocks[0].kind else {
            panic!("expected setext heading");
        };
        assert_eq!(marker.slice(setext), "===");
        assert_eq!(tree.blocks[1].range.slice(setext), "---   ");
        let BlockKind::ThematicBreak { marker } = &tree.blocks[1].kind else {
            panic!("expected thematic break");
        };
        assert_eq!(marker.slice(setext), "---");

        // ListItem exposes exact `indent_cols`.
        let list = "  10.  item\n";
        let tree = parse(list, Options::extended());
        let BlockKind::List { items, .. } = &tree.blocks[0].kind else {
            panic!("expected list");
        };
        assert_eq!(items[0].marker.slice(list), "10.");
        assert_eq!(items[0].indent_cols, 7);

        // Inline delimiter ranges and inner content ranges.
        let inl_src =
            "*a* **b** ~~c~~ ^d^ ~e~ ++f++ ==g== ``h`` $i$ $$j$$ [k](u) ![m](v) <https://x.y>";
        let tree = parse(inl_src, Options::extended());
        let BlockKind::Paragraph { inlines, .. } = &tree.blocks[0].kind else {
            panic!("expected paragraph");
        };
        let delims: Vec<(&str, &str, &str)> = inlines
            .iter()
            .filter_map(|inl| {
                let (open, close) = inl.delimiter_ranges()?;
                let content = inl.content_range()?;
                Some((
                    open.slice(inl_src),
                    content.slice(inl_src),
                    close.slice(inl_src),
                ))
            })
            .collect();
        assert_eq!(
            delims,
            vec![
                ("*", "a", "*"),
                ("**", "b", "**"),
                ("~~", "c", "~~"),
                ("^", "d", "^"),
                ("~", "e", "~"),
                ("++", "f", "++"),
                ("==", "g", "=="),
                ("``", "h", "``"),
                ("$", "i", "$"),
                ("$$", "j", "$$"),
                ("[", "k", "](u)"),
                ("![", "m", "](v)"),
                ("<", "https://x.y", ">"),
            ]
        );

        // Bare extended autolinks have no delimiters on both the single-`Text`
        // fast path and the multi-item entity/escape path.
        for (bare_src, expected) in [
            ("https://example.com www.example.com user@example.com", 3),
            ("https://a.test/x&amp;y user@b.test/\\*", 2),
        ] {
            let bare_tree = parse(bare_src, Options::extended());
            let BlockKind::Paragraph { inlines, .. } = &bare_tree.blocks[0].kind else {
                panic!("expected paragraph");
            };
            let mut bare_count = 0usize;
            for inl in inlines {
                if let InlineKind::Link {
                    kind: crate::ast::LinkKind::ExtendedAutolink,
                    label_range,
                    ..
                } = &inl.kind
                {
                    bare_count += 1;
                    assert_eq!(*label_range, None);
                    assert_eq!(inl.delimiter_ranges(), None);
                    assert_eq!(inl.content_range(), None);
                }
            }
            assert_eq!(bare_count, expected, "mismatch for {bare_src:?}");
        }

        // Multiline code span inside a blockquote keeps
        // `CodeSpan::content_range` identical to `Inline::content_range()`.
        let quoted_code = "> `a\n> `\n";
        let quoted_tree = parse(quoted_code, Options::extended());
        let BlockKind::BlockQuote { children, .. } = &quoted_tree.blocks[0].kind else {
            panic!("expected blockquote");
        };
        let BlockKind::Paragraph { inlines, .. } = &children[0].kind else {
            panic!("expected paragraph");
        };
        let InlineKind::CodeSpan { content_range, .. } = &inlines[0].kind else {
            panic!("expected code span");
        };
        assert_eq!(Some(*content_range), inlines[0].content_range());
        assert_eq!(content_range.slice(quoted_code), "a\n> ");
    }
}
