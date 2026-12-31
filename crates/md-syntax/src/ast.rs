use std::sync::Arc;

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

impl LinkDef {
    /// Shifts every byte range inside `self` by `delta`.
    pub(crate) fn shift(
        &mut self,
        delta: isize,
    ) {
        if delta == 0 {
            return;
        }
        self.range = self.range.shift(delta);
        self.label_range = self.label_range.shift(delta);
        self.destination_range = self.destination_range.shift(delta);
        if let Some(tr) = &mut self.title_range {
            *tr = tr.shift(delta);
        }
    }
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

#[cfg(test)]
mod tests {
    use super::AlertKind;
    use super::HeadingLevel;
    use super::LinkKind;
    use crate::doc_tree::DocumentTree;
    use crate::doc_tree::InlineNodeKind;
    use crate::options::Options;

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
    fn block_and_inline_cst_span_helpers_match_source_exactly() {
        let cases = [
            ("##   Title   ###  ", "##   ", Some("   ###  ")),
            ("## Title  ###  {#id}  ", "## ", Some("  ###")),
            ("## Title  {#id}  ###  ", "## ", Some("  ###  ")),
            ("##   ###  ", "##   ", Some("###  ")),
            ("##   ", "##   ", None),
            ("##", "##", None),
        ];
        for (src, exp_open, exp_close) in cases {
            let tree = DocumentTree::from_str(src, Options::extended());
            let info = tree.root().child(0).unwrap().heading_info().unwrap();
            assert_eq!(
                info.atx_opening_range().map(|r| r.slice(src)),
                Some(exp_open),
                "opening mismatch for {src:?}"
            );
            assert_eq!(
                info.atx_closing_range().map(|r| r.slice(src)),
                exp_close,
                "closing mismatch for {src:?}"
            );
        }

        // Trailing spaces on Setext underlines and thematic breaks stay inside
        // node range while `marker` stays exact.
        let setext = "Title\n===   \n\n---   \n";
        let tree = DocumentTree::from_str(setext, Options::extended());
        let h = tree.root().child(0).unwrap();
        assert_eq!(h.range().slice(setext), "Title\n===   ");
        assert_eq!(h.heading_info().unwrap().marker.slice(setext), "===");
        let hr = tree.root().child(1).unwrap();
        assert_eq!(hr.range().slice(setext), "---   ");
        assert_eq!(hr.thematic_break_marker().unwrap().slice(setext), "---");

        // ListItem exposes exact `indent_cols`.
        let list = "  10.  item\n";
        let tree = DocumentTree::from_str(list, Options::extended());
        let item = tree.root().child(0).unwrap().child(0).unwrap();
        let item_info = item.list_item_info().unwrap();
        assert_eq!(item_info.marker.slice(list), "10.");
        assert_eq!(item_info.indent_cols, 7);

        // Inline delimiter ranges and inner content ranges.
        let inl_src =
            "*a* **b** ~~c~~ ^d^ ~e~ ++f++ ==g== ``h`` $i$ $$j$$ [k](u) ![m](v) <https://x.y>";
        let tree = DocumentTree::from_str(inl_src, Options::extended());
        let inlines = tree.root().child(0).unwrap().inlines().unwrap();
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
            let bare_tree = DocumentTree::from_str(bare_src, Options::extended());
            let inlines = bare_tree.root().child(0).unwrap().inlines().unwrap();
            let mut bare_count = 0usize;
            for inl in inlines.iter() {
                if matches!(
                    inl.kind(),
                    InlineNodeKind::Link {
                        kind: LinkKind::ExtendedAutolink,
                        ..
                    }
                ) {
                    bare_count += 1;
                    assert_eq!(inl.link_label_range(), None);
                    assert_eq!(inl.delimiter_ranges(), None);
                    assert_eq!(inl.content_range(), None);
                }
            }
            assert_eq!(bare_count, expected, "mismatch for {bare_src:?}");
        }

        // Multiline code span inside a blockquote keeps
        // `code_span_content_range()` identical to `content_range()`.
        let quoted_code = "> `a\n> `\n";
        let quoted_tree = DocumentTree::from_str(quoted_code, Options::extended());
        let inlines = quoted_tree
            .root()
            .child(0)
            .unwrap()
            .child(0)
            .unwrap()
            .inlines()
            .unwrap();
        let code = inlines.get(0).unwrap();
        let content_range = code.code_span_content_range().unwrap();
        assert_eq!(Some(content_range), code.content_range());
        assert_eq!(content_range.slice(quoted_code), "a\n> ");
    }
}
