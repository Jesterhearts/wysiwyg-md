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

/// Task list checkbox (`[ ]`, `[x]`, `[X]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TaskMarker {
    /// Byte range of the 3-byte `[ ]` or `[x]` token.
    pub range: TextRange,
    pub checked: bool,
}

/// One item inside a bullet or ordered list.
#[derive(Clone)]
pub struct ListItem {
    pub range: TextRange,
    /// Byte range of the item marker (e.g. `-` or `1.`).
    pub marker: TextRange,
    /// Starting column of the item's content area after its marker.
    pub content_col: usize,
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
        items: Vec<ListItem>,
    },
    CodeBlock {
        kind: CodeBlockKind,
        lines: Vec<CodeLine>,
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
        /// Byte range of the visible label inside `[...]` or `<...>`.
        label_range: Option<TextRange>,
        /// Byte range of the explicit reference label inside `[...]` for full
        /// reference links.
        ref_label_range: Option<TextRange>,
        destination: Arc<str>,
        title: Option<Arc<str>>,
        children: Vec<Inline>,
    },
    /// Inline or reference image.
    Image {
        kind: LinkKind,
        label_range: Option<TextRange>,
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
                        items: vec![ListItem {
                            range: TextRange::new(0, 1),
                            marker: TextRange::new(0, 1),
                            content_col: 2,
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
}
