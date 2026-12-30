//! Markdown formatter matching `mdformat` (with `mdformat-gfm` rules) while
//! preserving `md-edit` extensions such as frontmatter, alerts, footnotes,
//! math, heading attributes, extended task checkboxes, and inline markup.
//!
//! Architectural choices:
//! - Formatting focuses on Markdown structure (matching upstream `mdformat`)
//!   rather than HTML5 parsing or HTML normalization:
//!   - Block-level CommonMark `HtmlBlock`s (including `<pre>`, `<script>`,
//!     `<style>`, `<textarea>`, `<details>`, and HTML comments starting on
//!     their own lines, as well as trailing newlines in unterminated HTML
//!     blocks at EOF) are preserved verbatim.
//!   - Inline HTML character references in prose (`InlineKind::Entity`) are
//!     preserved verbatim from source rather than decoded and re-escaped. Link
//!     destinations, titles, and code-fence info strings normalize from decoded
//!     AST strings matching `mdformat`, re-encoding ASCII control characters as
//!     numeric character references so literal control bytes are never written.
//!   - Inline HTML tags embedded inside Markdown paragraphs are formatted as
//!     normal Markdown prose, matching upstream `mdformat`.
//!   - Soft breaks inside a paragraph (including next to images such as
//!     `![alt](img.png)\nCaption`) reflow normally into spaces to match
//!     upstream `mdformat` and prevent narrow-width wrapping from permanently
//!     pinning an inline image onto its own line; standalone block images
//!     belong in their own paragraph separated by a blank line.
//! - Whole-document fail-closed validation (matching upstream `mdformat`):
//!   after rendering stabilizes idempotently, the formatted output is reparsed
//!   and checked for full AST semantic equivalence. If validation fails on an
//!   exotic input, formatting returns `Err(FormatError)` and leaves the buffer
//!   unchanged rather than attempting per-block verbatim patching.
//! - Edit deltas and caret/selection mapping reuse the already-parsed
//!   `(original_tree, final_tree)` directly via [`format_markdown_for_edit`],
//!   avoiding extra AST parses and duplicated Markdown parsing. Whole-document
//!   Select All and selections inside unchanged regions outside all
//!   `EditDelta`s are preserved with direction; selections overlapping
//!   rewritten blocks collapse to a caret at the mapped `cursor` endpoint so
//!   follow-up edits cannot destroy newly generated syntax.

mod cursor;
mod escape;
mod inline;
mod render;
mod table;
mod text;
mod validate;
mod wrap;

use std::fmt;
use std::num::NonZeroU16;

use md_syntax::Block;
use md_syntax::BlockKind;
use md_syntax::Inline;
use md_syntax::InlineKind;
use md_syntax::Options;
use md_syntax::SyntaxTree;

use crate::editing::EditDelta;
use crate::selection::Selection;

/// Maximum AST nesting depth (blocks or inlines) accepted by the recursive
/// renderer and validator before refusing to format so deeply nested inputs
/// cannot overflow the stack.
const MAX_AST_DEPTH: usize = 256;

/// Reason formatting was skipped to avoid changing document meaning.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormatError {
    /// Formatting did not reach a fixed point across passes.
    NonIdempotent,
    /// Re-parsing the formatted output changed document structure or text.
    SemanticMismatch,
    /// Document nesting exceeds [`MAX_AST_DEPTH`] and cannot be formatted
    /// safely.
    NestingTooDeep,
}

impl fmt::Display for FormatError {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        match self {
            Self::NonIdempotent => f.write_str("formatting did not stabilize"),
            Self::SemanticMismatch => f.write_str("formatted output changed document meaning"),
            Self::NestingTooDeep => f.write_str("document nesting is too deep to format"),
        }
    }
}

impl std::error::Error for FormatError {}

/// Configuration for formatting a Markdown document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FormatOptions {
    /// Target wrap width in Unicode characters for paragraphs.
    pub width: NonZeroU16,
}

impl Default for FormatOptions {
    fn default() -> Self {
        Self {
            width: crate::config::DEFAULT_FORMAT_WIDTH,
        }
    }
}

/// Result of formatting a document for an interactive editor update.
pub struct FormattedEdit {
    pub text: String,
    pub selection: Selection,
    pub deltas: Vec<EditDelta>,
}

struct FormatOutcome {
    has_bom: bool,
    old_shift: usize,
    original_tree: SyntaxTree,
    final_lf: String,
    final_tree: SyntaxTree,
}

fn format_internal(
    source: &str,
    options: FormatOptions,
) -> Result<FormatOutcome, FormatError> {
    let (has_bom, old_shift, body) = match source.strip_prefix('\u{FEFF}') {
        Some(rest) => (true, '\u{FEFF}'.len_utf8(), rest),
        None => (false, 0, source),
    };
    let original_tree = md_syntax::parse(body, Options::extended());
    if exceeds_max_depth(&original_tree, MAX_AST_DEPTH) {
        return Err(FormatError::NestingTooDeep);
    }
    let (final_lf, final_tree) = format_whole_document(body, &original_tree, options)?;
    // If formatting strips leading blank lines and exposes an interior U+FEFF
    // at byte 0 of a non-BOM document, a second formatting pass would treat it
    // as a file BOM and reinterpret the first line (e.g. `\n\u{FEFF}+ a`).
    if !has_bom && final_lf.starts_with('\u{FEFF}') {
        return Err(FormatError::NonIdempotent);
    }
    // `Preview::from_rope` parses the full buffer including any leading BOM.
    // When a BOM is present, also verify full-buffer semantic equivalence so
    // formatting never changes how the editor renders the first block (such as
    // turning `\u{FEFF}Title\n===\n` into `\u{FEFF}# Title\n`, which the editor
    // parses as a paragraph).
    if has_bom {
        let full_orig_tree = md_syntax::parse(source, Options::extended());
        let full_final_lf = apply_bom_and_newline(&final_lf, true, "\n");
        let full_final_tree = md_syntax::parse(&full_final_lf, Options::extended());
        if exceeds_max_depth(&full_orig_tree, MAX_AST_DEPTH)
            || exceeds_max_depth(&full_final_tree, MAX_AST_DEPTH)
        {
            return Err(FormatError::NestingTooDeep);
        }
        if !validate::semantically_equivalent(
            source,
            &full_orig_tree,
            &full_final_lf,
            &full_final_tree,
        ) {
            return Err(FormatError::SemanticMismatch);
        }
    }
    Ok(FormatOutcome {
        has_bom,
        old_shift,
        original_tree,
        final_lf,
        final_tree,
    })
}

fn apply_bom_and_newline(
    final_lf: &str,
    has_bom: bool,
    newline: &str,
) -> String {
    let body = if newline == "\n" || final_lf.is_empty() {
        final_lf.to_owned()
    } else {
        final_lf.replace('\n', newline)
    };
    if has_bom {
        let mut with_bom = String::with_capacity('\u{FEFF}'.len_utf8() + body.len());
        with_bom.push('\u{FEFF}');
        with_bom.push_str(&body);
        with_bom
    } else {
        body
    }
}

/// Formats `source` to match `mdformat --wrap <width>` using LF (`\n`) line
/// endings.
///
/// Runs rendering passes until wrap-induced line-start escapes stabilize
/// idempotently (matching `mdformat`'s multi-pass wrap strategy), then
/// validates that re-parsing the formatted output preserves the input's
/// semantic AST. Fails closed (`Err(FormatError)`) if semantic equivalence or
/// idempotence cannot be verified.
#[cfg(test)]
pub fn format_markdown(
    source: &str,
    options: FormatOptions,
) -> Result<String, FormatError> {
    let outcome = format_internal(source, options)?;
    Ok(apply_bom_and_newline(
        &outcome.final_lf,
        outcome.has_bom,
        "\n",
    ))
}

/// Formats `source` using `width`, converts LF endings to `newline` (such as
/// `"\r\n"` for CRLF files), and maps `selection` plus block-anchored
/// [`EditDelta`]s directly from the already-parsed syntax trees.
///
/// Preserves Select All and selections in unchanged regions outside all
/// `EditDelta`s; collapses selections overlapping rewritten blocks to a caret
/// at the mapped `cursor` endpoint.
pub fn format_markdown_for_edit(
    source: &str,
    width: NonZeroU16,
    newline: &str,
    selection: Selection,
) -> Result<FormattedEdit, FormatError> {
    let outcome = format_internal(source, FormatOptions { width })?;
    let text = apply_bom_and_newline(&outcome.final_lf, outcome.has_bom, newline);
    let (mapped_selection, deltas) = cursor::map_selection_and_deltas(
        &cursor::MapInput {
            old_src: source,
            old_shift: outcome.old_shift,
            old_tree: &outcome.original_tree,
            new_src: &text,
            new_lf: &outcome.final_lf,
            new_tree: &outcome.final_tree,
            has_bom: outcome.has_bom,
            newline,
        },
        selection,
    );
    Ok(FormattedEdit {
        text,
        selection: mapped_selection,
        deltas,
    })
}

fn format_whole_document(
    source: &str,
    original_tree: &SyntaxTree,
    options: FormatOptions,
) -> Result<(String, SyntaxTree), FormatError> {
    let first = render::render_document(source, original_tree, options);

    let second_tree = md_syntax::parse(&first, Options::extended());
    if exceeds_max_depth(&second_tree, MAX_AST_DEPTH) {
        return Err(FormatError::NestingTooDeep);
    }
    let second = render::render_document(&first, &second_tree, options);

    let (final_output, final_tree) = if second == first {
        (second, second_tree)
    } else {
        let third_tree = md_syntax::parse(&second, Options::extended());
        if exceeds_max_depth(&third_tree, MAX_AST_DEPTH) {
            return Err(FormatError::NestingTooDeep);
        }
        let third = render::render_document(&second, &third_tree, options);
        if third == second {
            (third, third_tree)
        } else if third == first {
            // Two-pass wrap cycle (such as `test foo [ ] here` at width 10,
            // where pass 1 splits `[` and `]` across lines and pass 2 escapes
            // both onto line 2): return `second` (`render(render(source))`),
            // matching upstream `mdformat`'s 2-pass output while staying
            // strictly idempotent across repeated calls (`F(F(x)) == F(x)`).
            (second, third_tree)
        } else {
            return Err(FormatError::NonIdempotent);
        }
    };

    if !validate::semantically_equivalent(source, original_tree, &final_output, &final_tree) {
        return Err(FormatError::SemanticMismatch);
    }

    Ok((final_output, final_tree))
}

/// Iteratively checks whether any block or inline node in `tree` nests deeper
/// than `max_depth` so recursive rendering and validation cannot overflow the
/// stack.
fn exceeds_max_depth(
    tree: &SyntaxTree,
    max_depth: usize,
) -> bool {
    let mut block_stack: Vec<(&Block, usize)> = tree.blocks.iter().map(|b| (b, 1)).collect();
    let mut inline_stack: Vec<(&Inline, usize)> = Vec::new();

    while let Some((block, depth)) = block_stack.pop() {
        if depth > max_depth {
            return true;
        }
        match &block.kind {
            BlockKind::BlockQuote { children, .. }
            | BlockKind::FootnoteDefinition { children, .. } => {
                for child in children {
                    block_stack.push((child, depth + 1));
                }
            }
            BlockKind::List { items, .. } => {
                for item in items {
                    for child in &item.children {
                        block_stack.push((child, depth + 1));
                    }
                }
            }
            BlockKind::Paragraph { inlines, .. } | BlockKind::Heading { inlines, .. } => {
                if inlines_exceed_max_depth(inlines, max_depth, &mut inline_stack) {
                    return true;
                }
            }
            BlockKind::Table { header, rows, .. } => {
                for row in std::iter::once(header).chain(rows.iter()) {
                    for cell in &row.cells {
                        if inlines_exceed_max_depth(&cell.inlines, max_depth, &mut inline_stack) {
                            return true;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    false
}

fn inlines_exceed_max_depth<'a>(
    inlines: &'a [Inline],
    max_depth: usize,
    stack: &mut Vec<(&'a Inline, usize)>,
) -> bool {
    stack.clear();
    for inline in inlines {
        stack.push((inline, 1));
    }
    while let Some((inline, depth)) = stack.pop() {
        if depth > max_depth {
            return true;
        }
        match &inline.kind {
            InlineKind::Emphasis { children, .. }
            | InlineKind::Strong { children, .. }
            | InlineKind::Strikethrough { children, .. }
            | InlineKind::Superscript { children }
            | InlineKind::Subscript { children }
            | InlineKind::Insert { children }
            | InlineKind::Highlight { children }
            | InlineKind::Link { children, .. }
            | InlineKind::Image { children, .. } => {
                for child in children {
                    stack.push((child, depth + 1));
                }
            }
            _ => {}
        }
    }
    false
}

/// Formats `source` using `width` and converts LF line endings to `newline`
/// (such as `"\r\n"` for CRLF files).
#[cfg(test)]
pub fn format_markdown_with_newline(
    source: &str,
    width: NonZeroU16,
    newline: &str,
) -> Result<String, FormatError> {
    let outcome = format_internal(source, FormatOptions { width })?;
    Ok(apply_bom_and_newline(
        &outcome.final_lf,
        outcome.has_bom,
        newline,
    ))
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU16;

    use md_syntax::Options;

    use super::FormatOptions;
    use super::format_markdown;
    use super::format_markdown_for_edit;
    use super::format_markdown_with_newline;
    use crate::editing::EditDelta;
    use crate::selection::Selection;

    fn map_cursor_and_deltas_for_test(
        source: &str,
        width: u16,
        newline: &str,
        cursor: usize,
    ) -> (String, usize, Vec<EditDelta>) {
        let edited = format_markdown_for_edit(
            source,
            NonZeroU16::new(width).unwrap(),
            newline,
            Selection::at(cursor),
        )
        .unwrap();
        (edited.text, edited.selection.cursor, edited.deltas)
    }
    use super::validate;

    fn fmt(
        src: &str,
        width: u16,
    ) -> String {
        format_markdown(
            src,
            FormatOptions {
                width: NonZeroU16::new(width).unwrap(),
            },
        )
        .unwrap_or_else(|err| panic!("format_markdown failed ({err}) for input:\n{src:?}"))
    }

    #[test]
    fn empty_and_whitespace_documents_format_to_empty() {
        assert_eq!(fmt("", 100), "");
        assert_eq!(fmt("   \n\n  \t \n", 100), "");
    }

    #[test]
    fn thematic_breaks_and_headings_match_mdformat() {
        assert_eq!(fmt("---\n", 100), format!("{}\n", "_".repeat(70)));
        assert_eq!(fmt("Title\n===\n\nSub\n---\n", 100), "# Title\n\n## Sub\n");
        assert_eq!(fmt("## Title ###\n\n## C#\n", 100), "## Title\n\n## C\\#\n");
        assert_eq!(fmt("#\n\n##   \n", 100), "# \n\n## \n");
        assert_eq!(
            fmt("Line one\\\nline two\n===\n", 100),
            "# Line one<br /> line two\n"
        );
        assert_eq!(
            fmt("## Title {#custom .cls k=v}\n", 100),
            "## Title {#custom .cls k=v}\n"
        );
    }

    #[test]
    fn lists_alternate_markers_and_number_like_mdformat() {
        assert_eq!(
            fmt("- a\n- b\n\n* c\n* d\n\n+ e\n", 100),
            "- a\n- b\n\n* c\n* d\n\n- e\n"
        );
        assert_eq!(
            fmt("1. a\n2. b\n\n1) c\n2) d\n\n3. e\n4. f\n", 100),
            "1. a\n1. b\n\n1) c\n1) d\n\n3. e\n1. f\n"
        );
        assert_eq!(fmt("10. a\n11. b\n", 100), "10. a\n01. b\n");
        assert_eq!(fmt("-\n- a\n", 100), "-\n- a\n");
        assert_eq!(
            fmt("- a\n\n[x]: /x\n\n- b [x]\n", 100),
            "- a\n\n* b [x]\n\n[x]: /x\n"
        );
    }

    #[test]
    fn task_lists_wrap_accounting_for_checkbox_and_preserve_extended_states() {
        assert_eq!(
            fmt("- [ ] todo\n- [x] done\n- [X] DONE\n", 100),
            "- [ ] todo\n- [x] done\n- [x] DONE\n"
        );
        let long_task = format!("- [ ] {}\n", "word ".repeat(25).trim());
        assert_eq!(
            fmt(&long_task, 100),
            "- [ ] word word word word word word word word word word word word word word word \
             word word word word\n  word word word word word word\n"
        );
        assert_eq!(
            fmt("- [~] partial\n- [/] slash\n- [-] canceled\n", 100),
            "- [~] partial\n- [/] slash\n- [-] canceled\n"
        );
        assert_eq!(
            fmt("- [ ] - literal dash after checkbox\n", 100),
            "- [ ] - literal dash after checkbox\n"
        );
    }

    #[test]
    fn code_blocks_and_code_spans_match_mdformat() {
        assert_eq!(
            fmt("    let x = 1;\n    let y = 2;\n", 100),
            "```\nlet x = 1;\nlet y = 2;\n```\n"
        );
        assert_eq!(
            fmt("~~~rust\n```nested```\n~~~\n", 100),
            "````rust\n```nested```\n````\n"
        );
        assert_eq!(
            fmt("~~~foo`bar\ncode\n~~~\n", 100),
            "~~~foo`bar\ncode\n~~~\n"
        );
        assert_eq!(
            fmt("`  a  ` and ` a ` and `` `a` `` and `   `\n", 100),
            "`  a  ` and `a` and `` `a` `` and `   `\n"
        );
    }

    #[test]
    fn links_images_and_reference_definitions_match_mdformat() {
        let input = "[a][ref] and [ref2] and [inline](https://example.com \"title \\\"q\\\"\") \
                     and [empty]()\n\n[REF]: https://a.com\n[ref2]: https://b.com \
                     \"t\"\n[unused]: https://c.com\n";
        let expected = "[a][ref] and [ref2] and [inline](https://example.com \"title \\\"q\\\"\") \
                        and [empty](<>)\n\n[ref]: https://a.com\n[ref2]: https://b.com \"t\"\n";
        assert_eq!(fmt(input, 100), expected);

        let refs = "[10] [2] [1] [b] [A]\n\n[10]: /10\n[2]: /2\n[1]: /1\n[b]: /b\n[A]: /A\n";
        assert_eq!(
            fmt(refs, 100),
            "[10] [2] [1] [b] [A]\n\n[1]: /1\n[2]: /2\n[10]: /10\n[a]: /A\n[b]: /b\n"
        );

        assert_eq!(
            fmt("[a](https://en.wikipedia.org/wiki/Foo_(bar))\n", 100),
            "[a](<https://en.wikipedia.org/wiki/Foo_(bar)>)\n"
        );
        assert_eq!(
            fmt(
                "<https://example.com> <user@example.com> https://bare.example.com\n",
                100
            ),
            "<https://example.com> <user@example.com> https://bare.example.com\n"
        );
    }

    #[test]
    fn tables_match_mdformat_gfm_padding_and_alignment() {
        let input = "| a | b | c | d |\n| --- | :--- | :---: | ---: |\n| 1 | 2222 | 33 | 4 |\n";
        let expected =
            "| a   | b    |  c  |   d |\n| --- | :--- | :-: | --: |\n| 1   | 2222 | 33  |   4 |\n";
        assert_eq!(fmt(input, 100), expected);
    }

    #[test]
    fn paragraphs_wrap_and_escape_like_mdformat() {
        assert_eq!(
            fmt("12345 6789\n\n12345 67890\n", 10),
            "12345 6789\n\n12345\n67890\n"
        );
        let link_wrap = format!(
            "{}[very long link text here](https://example.com/path) tail\n",
            "word ".repeat(18)
        );
        assert_eq!(
            fmt(&link_wrap, 100),
            "word word word word word word word word word word word word word word word word word \
             word\n[very long link text here](https://example.com/path) tail\n"
        );
        assert_eq!(
            fmt("line1\\\nline2\n\nline3  \nline4\n", 100),
            "line1\\\nline2\n\nline3\\\nline4\n"
        );
        assert_eq!(
            fmt("~~del~~ and \\~~not del~~\n", 100),
            "~~del~~ and \\~\\~not del\\~\\~\n"
        );
        assert_eq!(fmt("a ~~ b\n", 100), "a \\~~ b\n");
        assert_eq!(fmt("[ ] not a task\n", 100), "\\[ \\] not a task\n");
        assert_eq!(fmt("| --- |\n", 100), "| \\--- |\n");
    }

    #[test]
    fn md_edit_extensions_round_trip_cleanly_and_idempotently() {
        let doc = "\
---
title: Demo
---

> [!NOTE]
> Callout body with **bold**, ^sup^, ~sub~, ++ins++, ==mark==, and $E = mc^2$.

$$
  a = 1
  b = 2
$$

See footnote[^n1] and ~/path and $HOME and C++.

[^n1]: First paragraph of footnote with enough words to wrap cleanly when formatted.

    Second paragraph of footnote.
";
        let once = fmt(doc, 60);
        let twice = fmt(&once, 60);
        assert_eq!(once, twice, "formatting must be idempotent");
        assert!(once.starts_with("---\ntitle: Demo\n---\n\n"));
        assert!(once.contains("> [!NOTE]\n> Callout body"));
        assert!(once.contains("^sup^"));
        assert!(once.contains("~sub~"));
        assert!(once.contains("++ins++"));
        assert!(once.contains("==mark=="));
        assert!(once.contains("$E = mc^2$"));
        assert!(once.contains("$$\n  a = 1\n  b = 2\n$$"));
        assert!(once.contains("~/path and $HOME and C++."));
        assert!(once.contains("[^n1]: First paragraph"));
        assert!(once.contains("\n    Second paragraph of footnote.\n"));
    }

    #[test]
    fn tricky_mdformat_parity_cases() {
        assert_eq!(
            fmt("| col |\n| --- |\n| `a\\|b` |\n", 100),
            "| col    |\n| ------ |\n| `a\\|b` |\n"
        );
        assert_eq!(
            fmt("| 名前 | 値 |\n| :--- | ---: |\n| テスト | 123 |\n", 100),
            "| 名前   |  値 |\n| :----- | --: |\n| テスト | 123 |\n"
        );
        assert_eq!(
            fmt("| a | b | c |\n| --- | --- | --- |\n| 1 |\n", 100),
            "| a   | b   | c   |\n| --- | --- | --- |\n| 1   |     |     |\n"
        );
        assert_eq!(
            fmt("- ```rs\n  let x = 1;\n  ```\n", 100),
            "- ```rs\n  let x = 1;\n  ```\n"
        );
        assert_eq!(fmt("- - nested\n", 100), "- - nested\n");
        assert_eq!(fmt("- > quoted\n", 100), "- > quoted\n");
        assert_eq!(fmt("0. zero\n1. one\n", 100), "0. zero\n1. one\n");
        assert_eq!(fmt("`foo\nbar`\n", 100), "`foo bar`\n");
        assert_eq!(
            fmt(
                "> [foo\n> bar][my\n> ref]\n>\n> [my ref]: https://example.com\n",
                100
            ),
            "> [foo bar][my ref]\n\n[my ref]: https://example.com\n"
        );
        assert_eq!(
            fmt("[a](https://x.com 'hi \"there\"')\n", 100),
            "[a](https://x.com \"hi \\\"there\\\"\")\n"
        );
        assert_eq!(fmt("- a\n- b\n\n  c\n", 100), "- a\n\n- b\n\n  c\n");
        assert_eq!(fmt("123456789 - hello\n", 10), "123456789\n\\- hello\n");
        assert_eq!(fmt("123456789 1. hello\n", 10), "123456789\n1\\. hello\n");
        assert_eq!(fmt("123456789 # hello\n", 10), "123456789\n\\# hello\n");
        assert_eq!(fmt("123456789 > hello\n", 10), "123456789\n\\> hello\n");
        assert_eq!(fmt("123456789 ---\n", 10), "123456789\n\\---\n");
        assert_eq!(fmt("123456789 ===\n", 10), "123456789\n\\===\n");
        assert_eq!(
            fmt("123456789 <div>hi</div>\n", 10),
            "123456789\n    <div>hi</div>\n"
        );
        assert_eq!(
            fmt("foo\\![bar](https://x.com)\n", 100),
            "foo\\![bar](https://x.com)\n"
        );
        assert_eq!(
            fmt("foo![bar](https://x.com)\n", 100),
            "foo![bar](https://x.com)\n"
        );
        assert_eq!(
            fmt("[*foo* **bar**](https://x.com)\n", 100),
            "[*foo* **bar**](https://x.com)\n"
        );
        assert_eq!(
            fmt("*[foo](https://x.com)*\n", 100),
            "*[foo](https://x.com)*\n"
        );
        assert_eq!(
            fmt("[x][1] and \\[1\\] and [2]\n\n[1]: /one\n[2]: /two\n", 100),
            "[x][1] and \\[1\\] and [2]\n\n[1]: /one\n[2]: /two\n"
        );
        // Escaped extension delimiters stay escaped and round-trip
        // idempotently.
        let ext_escaped = "\\^sup\\^ and \\~sub\\~ and \\++ins\\++ and \\==mark\\== and \\$x\\$\n";
        assert_eq!(fmt(ext_escaped, 100), ext_escaped);
        assert_eq!(fmt(&fmt(ext_escaped, 100), 100), ext_escaped);
    }

    #[test]
    fn readme_matches_mdformat_wrap_100() {
        let readme = include_str!("../README.md");
        let expected = readme.replace("\r\n", "\n");
        let formatted = fmt(readme, 100);
        assert_eq!(formatted, expected);
    }

    #[test]
    fn newline_preservation_and_cursor_mapping() {
        let crlf = format_markdown_with_newline(
            "# Title\r\n\r\nHello   world\r\n",
            NonZeroU16::new(100).unwrap(),
            "\r\n",
        )
        .unwrap();
        assert_eq!(crlf, "# Title\r\n\r\nHello world\r\n");

        let old = "# Title\n\nHello    world\n";
        let old_pos = old.find("world").unwrap();
        let (new, new_pos, _) = map_cursor_and_deltas_for_test(old, 100, "\n", old_pos);
        assert_eq!(new, "# Title\n\nHello world\n");
        assert_eq!(&new[new_pos..new_pos + 5], "world");
    }

    #[test]
    fn preserves_semantics_for_review_edge_cases() {
        // 1. Prose following multiline display math or multiline inline HTML.
        let math_prose = "$$\nx\n$$\nAfter this is prose.\n";
        assert_eq!(fmt(math_prose, 100), "$$\nx\n$$ After this is prose.\n");
        let html_prose = "Hello <!--\ncomment\n-->\nAfter this is prose.\n";
        assert_eq!(
            fmt(html_prose, 100),
            "Hello <!--\ncomment\n--> After this is prose.\n"
        );
        // Wrapped prose after multiline math still wraps cleanly without
        // leaking NUL.
        let long_math_prose = "$$\nx\n$$\nword1 word2 word3 word4 word5\n";
        let formatted_long = fmt(long_math_prose, 15);
        assert!(!formatted_long.contains('\0'));
        assert!(!formatted_long.contains('\u{FFFD}'));
        assert_eq!(fmt(&formatted_long, 15), formatted_long);

        // 2. Shortcut reference links at start of paragraph stay links (not
        //    escaped as task boxes).
        assert_eq!(
            fmt("[x] link\n\n[x]: /url\n", 100),
            "[x] link\n\n[x]: /url\n"
        );
        assert_eq!(
            fmt("- [x][x] link\n\n[x]: /url\n", 100),
            "- [x][x] link\n\n[x]: /url\n"
        );

        // 3. Adjacent reference links and images do not merge into one
        //    link/image.
        assert_eq!(
            fmt("[a][a][b][b]\n\n[a]: /a\n[b]: /b\n", 100),
            "[a][a][b]\n\n[a]: /a\n[b]: /b\n"
        );
        assert_eq!(
            fmt("![a][a][b][b]\n\n[a]: /a.png\n[b]: /b\n", 100),
            "![a][a][b]\n\n[a]: /a.png\n[b]: /b\n"
        );
        assert_eq!(
            fmt("[a][a](not-a-url)\n\n[a]: /a\n", 100),
            "[a][a](not-a-url)\n\n[a]: /a\n"
        );

        // 4. Escaped brackets, code spans, and syntax chars in image alt text
        //    stay valid images with exact code-span whitespace preserved.
        assert_eq!(fmt("![a\\]b](img.jpg)\n", 100), "![a\\]b](img.jpg)\n");
        assert_eq!(fmt("![a [b] c](img.jpg)\n", 100), "![a [b] c](img.jpg)\n");
        assert_eq!(fmt("![`a]b`](img.jpg)\n", 100), "![`a]b`](img.jpg)\n");
        assert_eq!(fmt("![`a   b`](img.jpg)\n", 100), "![`a   b`](img.jpg)\n");

        // 5. Decoded link destinations and titles are properly re-escaped.
        assert_eq!(fmt("[x](<a\\> b>)\n", 100), "[x](<a\\> b>)\n");
        assert_eq!(fmt("[x](a&amp;amp;b)\n", 100), "[x](a\\&amp;b)\n");
        assert_eq!(
            fmt("[x](a&amp;amp;b)\n", 100),
            fmt(&fmt("[x](a&amp;amp;b)\n", 100), 100)
        );
        assert_eq!(
            fmt("[x](https://a.test \"a &amp;amp; \\\\b \\\\\\*\")\n", 100),
            "[x](https://a.test \"a \\&amp; \\b \\\\*\")\n"
        );
        assert_eq!(
            fmt("[x](https://a.test \"a &amp;amp; \\\\b \\\\\\*\")\n", 100),
            fmt(
                &fmt("[x](https://a.test \"a &amp;amp; \\\\b \\\\\\*\")\n", 100),
                100
            )
        );

        // 6. Footnote first-line block-start escapes are preserved.
        assert_eq!(fmt("[^1]: \\# heading\n", 100), "[^1]: \\# heading\n");
        assert_eq!(
            fmt("[^1]: \\- literal dash\n", 100),
            "[^1]: \\- literal dash\n"
        );

        // 7. Escaped heading attributes stay visible text.
        assert_eq!(fmt("## Hello \\{.red\\}\n", 100), "## Hello {.red\\}\n");
        assert_eq!(
            fmt("## Hello \\{.red\\}\n", 100),
            fmt(&fmt("## Hello \\{.red\\}\n", 100), 100)
        );

        // 8. Literal extension delimiters from escapes stay escaped, and HTML
        //    character references stay verbatim.
        assert_eq!(fmt("a +\\+yes+\\+\n", 100), "a \\++yes\\++\n");
        assert_eq!(fmt("a =\\=yes=\\=\n", 100), "a \\==yes\\==\n");
        assert_eq!(fmt("a &#36;x&#36;\n", 100), "a &#36;x&#36;\n");
        assert_eq!(fmt("a \\$\\$x\\$\\$\n", 100), "a \\$\\$x\\$\\$\n");
        assert_eq!(
            fmt("a &#36;&#36;x&#36;&#36;\n", 100),
            "a &#36;&#36;x&#36;&#36;\n"
        );
        assert_eq!(fmt("a &#94;sup&#94;\n", 100), "a &#94;sup&#94;\n");
        assert_eq!(fmt("a &#126;sub&#126;\n", 100), "a &#126;sub&#126;\n");

        // 9. Tilde fence with tilde-prefixed info string keeps a separator.
        assert_eq!(
            fmt("~~~ ~foo`bar\ncode\n~~~\n", 100),
            "~~~ ~foo`bar\ncode\n~~~\n"
        );
        assert_eq!(
            fmt("~~~ ~foo`bar\ncode\n~~~\n", 100),
            fmt(&fmt("~~~ ~foo`bar\ncode\n~~~\n", 100), 100)
        );
    }

    #[test]
    fn preserves_semantics_for_round_two_review_edge_cases() {
        // 1. Excess table cells beyond header column count are not silently
        //    dropped.
        let excess_table = "| a | b |\n| --- | --- |\n| foo | bar | baz |\n";
        assert_eq!(fmt(excess_table, 100), excess_table);
        assert_eq!(fmt(&fmt(excess_table, 100), 100), excess_table);

        // 2. Reference definitions are not swallowed by a trailing unterminated
        //    HTML block.
        let unclosed_script = "[link][a]\n\n[a]: /url\n\n<script>\nconst x = 1;\n";
        let formatted_script = fmt(unclosed_script, 100);
        assert_eq!(formatted_script, unclosed_script);
        assert_eq!(fmt(&formatted_script, 100), formatted_script);

        let unclosed_comment = "[link][a]\n\n[a]: /url\n\n<!--\nunclosed comment\n";
        assert_eq!(fmt(unclosed_comment, 100), unclosed_comment);

        // 3. Literal brackets immediately before a reference link stay escaped.
        assert_eq!(
            fmt("foo \\[a\\][b]\n\n[b]: /b\n", 100),
            "foo \\[a\\][b]\n\n[b]: /b\n"
        );
        assert_eq!(
            fmt("foo \\[a\\][b]\n\n[b]: /b\n", 100),
            fmt(&fmt("foo \\[a\\][b]\n\n[b]: /b\n", 100), 100)
        );

        // 4. Multiline inline math protects continuation lines from escaping
        //    and trimming.
        assert_eq!(fmt("$x\n2. y$\n", 100), "$x\n2. y$\n");
        assert_eq!(fmt("$x\n  2. y$\n", 100), "$x\n  2. y$\n");

        // 5. Pipes inside verbatim table cell HTML/math/text do not gain extra
        //    backslashes.
        let html_pipe_table = "| x |\n| --- |\n| <b title=\"a\\|b\"> |\n";
        let formatted_pipe_table = fmt(html_pipe_table, 100);
        assert_eq!(
            formatted_pipe_table,
            "| x                |\n| ---------------- |\n| <b title=\"a\\|b\"> |\n"
        );
        assert_eq!(fmt(&formatted_pipe_table, 100), formatted_pipe_table);

        let math_pipe_table = "| m |\n| --- |\n| $\\|x\\|$ |\n";
        let formatted_math_table = fmt(math_pipe_table, 100);
        assert_eq!(
            formatted_math_table,
            "| m       |\n| ------- |\n| $\\|x\\|$ |\n"
        );
        assert_eq!(fmt(&formatted_math_table, 100), formatted_math_table);

        // 6. Wrapping an ordinary blockquote never turns it into an alert.
        let non_alert = "> [!NOTE] ordinary prose\n";
        let wrapped_non_alert = fmt(non_alert, 10);
        assert_eq!(wrapped_non_alert, "> \\[!NOTE]\n> ordinary\n> prose\n");
        assert_eq!(fmt(&wrapped_non_alert, 10), wrapped_non_alert);

        // 7. Code fence info strings re-escape decoded entities and newlines.
        let entity_fence = "```rust&amp;lt;\ncode\n```\n";
        assert_eq!(fmt(entity_fence, 100), "```rust\\&lt;\ncode\n```\n");
        assert_eq!(
            fmt(&fmt(entity_fence, 100), 100),
            "```rust\\&lt;\ncode\n```\n"
        );

        let newline_fence = "```rust&#10;extra\ncode\n```\n";
        assert_eq!(fmt(newline_fence, 100), newline_fence);
        assert_eq!(fmt(&fmt(newline_fence, 100), 100), newline_fence);
    }

    #[test]
    fn preserves_semantics_for_round_three_review_edge_cases() {
        // 1. Sparse tables that would expand massively stay bounded and
        //    verbatim.
        let wide = "a".repeat(20_000);
        let mut sparse = format!("| {wide} | b |\n| --- | --- |\n");
        for _ in 0..200 {
            sparse.push_str("| x |\n");
        }
        let formatted_sparse = fmt(&sparse, 100);
        assert_eq!(formatted_sparse, sparse);

        // 2. Escaped tilde pairs stay literal text (not subscript).
        assert_eq!(fmt("\\~\\~foo\\~\\~\n", 100), "\\~\\~foo\\~\\~\n");
        assert_eq!(
            fmt(&fmt("\\~\\~foo\\~\\~\n", 100), 100),
            "\\~\\~foo\\~\\~\n"
        );

        // 3. Bare link destinations ending in a backslash escape the trailing
        //    backslash.
        assert_eq!(fmt("[x](foo\\\\)\n", 100), "[x](foo\\\\)\n");
        assert_eq!(fmt(&fmt("[x](foo\\\\)\n", 100), 100), "[x](foo\\\\)\n");

        // 4. Encoded line breaks in link destinations stay encoded.
        assert_eq!(fmt("[x](foo&#10;bar)\n", 100), "[x](foo&#10;bar)\n");
        assert_eq!(
            fmt(&fmt("[x](foo&#10;bar)\n", 100), 100),
            "[x](foo&#10;bar)\n"
        );

        // 5. Link titles in table cells stay on one physical line.
        let table_title = "| [label](dest \"a&#10;b\") |\n| --- |\n| x |\n";
        let formatted_table_title = fmt(table_title, 100);
        assert_eq!(formatted_table_title.lines().count(), 3);
        assert!(formatted_table_title.contains("\"a&#10;b\""));
        assert_eq!(fmt(&formatted_table_title, 100), formatted_table_title);

        // 6. Whitespace and alphanumeric entities beside emphasis delimiters
        //    stay encoded.
        assert_eq!(fmt("*foo&nbsp;*\n", 100), "*foo&nbsp;*\n");
        assert_eq!(fmt("*&#32;foo*\n", 100), "*&#32;foo*\n");
        assert_eq!(fmt("&#97;_b_\n", 100), "&#97;_b_\n");
        assert_eq!(fmt(&fmt("*foo&nbsp;*\n", 100), 100), "*foo&nbsp;*\n");

        // 7. Nested empty bullet lists do not collapse into a thematic break.
        assert_eq!(fmt("+ - +\n", 100), "+ - -\n");
        assert_eq!(fmt(&fmt("+ - +\n", 100), 100), "+ - -\n");

        // 8. Literal NUL characters in code blocks and inline HTML never panic
        //    or collide with wrap breaks.
        let nul_code = "```\na\0b\n```\n";
        assert_eq!(fmt(nul_code, 100), nul_code);
        let nul_html = "Hello <span data=\"a\0b\">x</span> world\n";
        let formatted_nul_html = fmt(nul_html, 100);
        assert_eq!(formatted_nul_html, nul_html);
    }

    #[test]
    fn preserves_semantics_for_round_four_review_and_validation_cases() {
        // 1. Reference link before `: ...` is not shortened to a link
        //    definition.
        let ref_before_colon = "[foo][foo]: bar\n\n[foo]: https://example.com\n";
        let formatted_ref_colon = fmt(ref_before_colon, 100);
        assert_eq!(formatted_ref_colon, ref_before_colon);

        // 2. Standalone inline HTML tag on line 0 does not wrap into a Type 7
        //    HTML block.
        let inline_span_link = "<span> [longlink](https://example.com) </span>\n";
        let formatted_span_link = fmt(inline_span_link, 8);
        assert_eq!(fmt(&formatted_span_link, 8), formatted_span_link);

        // 3. Encoded CR/LF entities in prose and table cells stay encoded.
        let table_lf = "| a&#10;b |\n| --- |\n| x |\n";
        let formatted_table_lf = fmt(table_lf, 100);
        assert!(formatted_table_lf.contains("a&#10;b"));
        assert_eq!(fmt(&formatted_table_lf, 100), formatted_table_lf);

        let prose_cr = "x &#13;# hi\n";
        let formatted_prose_cr = fmt(prose_cr, 100);
        assert!(formatted_prose_cr.contains("&#13;"));
        assert_eq!(fmt(&formatted_prose_cr, 100), formatted_prose_cr);

        // 4. Link titles with blank lines stay encoded on a single line.
        let blank_line_title = "[a](https://example.com \"x&#10;  &#10;y\")\n";
        let formatted_title = fmt(blank_line_title, 100);
        assert!(formatted_title.contains("\"x&#10;  &#10;y\""));
        assert_eq!(fmt(&formatted_title, 100), formatted_title);

        // 5. NBSP and explicit space entities stay verbatim across wrapping and
        //    hard breaks.
        assert_eq!(fmt("a&nbsp; world\n", 4), "a&nbsp;\nworld\n");
        let hard_nbsp = "a\\\n&nbsp;indented\n";
        let formatted_hard_nbsp = fmt(hard_nbsp, 100);
        assert_eq!(formatted_hard_nbsp, hard_nbsp);
        let hard_space_entity = "a\\\n&#32;indented\n";
        let formatted_hard_space = fmt(hard_space_entity, 100);
        assert!(formatted_hard_space.contains("&#32;indented"));
        assert_eq!(fmt(&formatted_hard_space, 100), formatted_hard_space);

        // 6. Code spans containing tabs surrounded by spaces keep their
        //    padding.
        assert_eq!(fmt("`\t`\n", 100), "`\t`\n");
        assert_eq!(fmt("` \t `\n", 100), "`\t`\n");
        assert_eq!(fmt("`  \t  `\n", 100), "`  \t  `\n");

        // 7. Paragraph wrap does not create a footnote definition.
        let wrap_footnote = "123456789 [^note]: body\n";
        let formatted_wrap_fn = fmt(wrap_footnote, 10);
        assert_eq!(fmt(&formatted_wrap_fn, 10), formatted_wrap_fn);

        // 8. Escaped punctuation in URL/email-like text does not become an
        //    extended autolink.
        for escaped in [
            "https\\://example.com\n",
            "www\\.example.com\n",
            "user\\@example.com\n",
        ] {
            let formatted = fmt(escaped, 100);
            assert_eq!(fmt(&formatted, 100), formatted);
        }

        // 9. Semantic validator detects real semantic drift.
        let before = "# Title\n\nHello world\n";
        let after = "# Title\n\nHello there\n";
        let before_tree = md_syntax::parse(before, Options::extended());
        let after_tree = md_syntax::parse(after, Options::extended());
        assert!(!validate::semantically_equivalent(
            before,
            &before_tree,
            after,
            &after_tree
        ));
    }

    #[test]
    fn preserves_semantics_and_scales_for_round_five_review_cases() {
        // 1. Sparse table with many columns and single-cell rows validates
        //    without expanding missing cells.
        let cols = 500;
        let header = format!(
            "| {} |\n| {} |\n",
            (0..cols)
                .map(|i| format!("c{i}"))
                .collect::<Vec<_>>()
                .join(" | "),
            vec!["---"; cols].join(" | ")
        );
        let mut wide_sparse = header;
        for _ in 0..400 {
            wide_sparse.push_str("| x |\n");
        }
        assert_eq!(fmt(&wide_sparse, 100), wide_sparse);

        // 2. Repeated reference links sharing a large destination and title
        //    validate without cloning the strings per occurrence.
        let big_url = format!("https://example.com/{}", "a".repeat(10_000));
        let big_title = "t".repeat(10_000);
        let mut many_refs = String::new();
        for _ in 0..500 {
            many_refs.push_str("[x][r] ");
        }
        many_refs.push_str(&format!("\n\n[r]: {big_url} \"{big_title}\"\n"));
        let formatted_refs = fmt(&many_refs, 100);
        assert_eq!(fmt(&formatted_refs, 100), formatted_refs);

        // 3. Indented code blocks and list items containing only Unicode
        //    whitespace (U+00A0) preserve the character.
        assert_eq!(fmt("    \u{00A0}\n", 100), "```\n\u{00A0}\n```\n");
        assert_eq!(fmt("- \u{00A0}\n", 100), "- &#160;\n");

        // 4. Explicit whitespace entities at paragraph, task-item, footnote,
        //    hard-break, heading, and table boundaries survive formatting.
        for case in [
            "a&#32;\n",
            "&#32;foo\n",
            "- [ ] &#32;foo\n",
            "- [ ] &nbsp;foo\n",
            "[^x]: &nbsp;text\n",
            "[^x]: &#32;text\n",
            "a&#32;\\\nb\n",
            "a\\\n&#32;b\n",
            "# &#32;foo\n",
            "# foo&#32;\n",
            "| &#32;foo |\n| --- |\n| bar&#32; |\n",
        ] {
            let formatted = fmt(case, 100);
            assert_eq!(fmt(&formatted, 100), formatted, "case: {case:?}");
        }

        // 5. Long paragraph with inline HTML on every line formats in linear
        //    time (binary-searched line slicing).
        let mut long_para = String::new();
        for i in 0..1000 {
            long_para.push_str(&format!("<span>w{i}</span>\n"));
        }
        let formatted_para = fmt(&long_para, 100);
        assert_eq!(fmt(&formatted_para, 100), formatted_para);
    }

    #[test]
    fn preserves_cursor_deltas_and_semantics_for_round_six_review_cases() {
        // 1. Cursor stays on prose when reference definitions move to the end
        //    (and follows a moved reference definition when inside it).
        let moved_ref_old = "[ref]: https://example.org/page\n\nSee [ref] for target details.\n";
        let old_target = moved_ref_old.find("target").unwrap();
        let (moved_ref_new, new_target, _) =
            map_cursor_and_deltas_for_test(moved_ref_old, 100, "\n", old_target);
        assert_eq!(
            moved_ref_new,
            "See [ref] for target details.\n\n[ref]: https://example.org/page\n"
        );
        assert_eq!(&moved_ref_new[new_target..new_target + 6], "target");

        let old_url = moved_ref_old.find("example").unwrap();
        let (_, new_url, _) = map_cursor_and_deltas_for_test(moved_ref_old, 100, "\n", old_url);
        assert_eq!(&moved_ref_new[new_url..new_url + 7], "example");

        // 2. Fine-grained deltas leave unchanged interior blocks untouched when
        //    surrounding paragraphs reflow across line counts.
        let reflow_old = "First long paragraph that wraps onto two lines when formatted at width \
                          30.\n\n<details>\n<summary>Open</summary>\n\nInterior \
                          anchor.\n\n</details>\n\nSecond long paragraph that also wraps onto two \
                          lines when formatted at width 30.\n";
        let (_, _, deltas) = map_cursor_and_deltas_for_test(reflow_old, 30, "\n", 0);
        assert_eq!(deltas.len(), 2);
        let details_start = reflow_old.find("<details>").unwrap();
        let details_end = reflow_old.find("</details>").unwrap() + "</details>".len();
        assert!(
            deltas
                .iter()
                .all(|d| d.start + d.removed_len <= details_start || d.start >= details_end),
            "deltas must not overlap unchanged interior <details> block: {deltas:?}"
        );

        // 3. Multiline verbatim HTML and display math inside links and images
        //    preserve their verbatim lines and indentation.
        for case in [
            "[<span\n class=\"foo\">hi</span>](https://example.com)\n",
            "[$$\n  x\n$$](https://example.com)\n",
            "![<span\n class=\"foo\">hi</span>](https://example.com/img.png)\n",
            "![$$\n  x\n$$](https://example.com/img.png)\n",
        ] {
            let formatted = fmt(case, 100);
            assert_eq!(fmt(&formatted, 100), formatted, "case: {case:?}");
        }

        // 4. Long runs of escaped periods format in linear time.
        let many_dots = format!("{}\n", "\\.".repeat(4_000));
        let formatted_dots = fmt(&many_dots, 100);
        assert_eq!(formatted_dots, format!("{}\n", ".".repeat(4_000)));

        // 5. Multiline image alt text in Setext headings normalizes soft breaks
        //    to spaces.
        assert_eq!(
            fmt("![a\nb](https://example.com/img.png)\n---\n", 100),
            "## ![a b](https://example.com/img.png)\n"
        );
    }

    #[test]
    fn preserves_container_prefixes_multiline_headings_and_markdown_scope_cases() {
        // 1. Production `format_markdown_for_edit` keeps the cursor on
        //    unchanged container prefixes (both at document start and after an
        //    earlier changed block).
        let task_old = "- [ ] task\n\nsome   text\n";
        let (_, task_cur, _) = map_cursor_and_deltas_for_test(task_old, 100, "\n", 0);
        assert_eq!(task_cur, 0);

        let alert_old = "> [!NOTE]\n> abc\n\nsome   text\n";
        let (_, alert_cur, _) = map_cursor_and_deltas_for_test(alert_old, 100, "\n", 0);
        assert_eq!(alert_cur, 0);

        let after_change_old = "some   text\n\n- [ ] task\n";
        let old_dash = after_change_old.find("- [ ]").unwrap();
        let (after_change_new, mapped_dash, _) =
            map_cursor_and_deltas_for_test(after_change_old, 100, "\n", old_dash);
        let new_dash = after_change_new.find("- [ ]").unwrap();
        assert_eq!(mapped_dash, new_dash);

        // 2. Setext headings with multiline verbatim math or inline HTML retain
        //    Setext syntax instead of corrupting newlines; ordinary multiline
        //    Setext headings flatten to ATX matching `mdformat`.
        let math_heading = "A $a\nb$\n===\n\nhello   world\n";
        assert_eq!(fmt(math_heading, 100), "A $a\nb$\n===\n\nhello world\n");

        let html_heading = "A <span\nclass=\"x\">y</span>\n---\n\nhello   world\n";
        assert_eq!(
            fmt(html_heading, 100),
            "A <span\nclass=\"x\">y</span>\n---\n\nhello world\n"
        );
        assert_eq!(
            fmt("First line\nsecond line\n===\n", 100),
            "# First line second line\n"
        );

        // 3. HTML character references stay verbatim in prose and headings.
        assert_eq!(fmt("A &amp; B and &#65;\n", 100), "A &amp; B and &#65;\n");

        // 4. Block-level CommonMark HTML blocks stay verbatim, including
        //    `<script>` blocks with `<` operators and trailing blank lines in
        //    unterminated `<pre>` blocks at EOF.
        assert_eq!(
            fmt(
                "<script>\nif (i < n) f();\n</script>\n\nnormal   text\n",
                100
            ),
            "<script>\nif (i < n) f();\n</script>\n\nnormal text\n"
        );
        let open_pre = "<pre>\n    xxx\n\n\n";
        assert_eq!(fmt(open_pre, 100), open_pre);

        // 5. Heading ending with an extended autolink trailing `#` formats
        //    cleanly without corrupting the URL.
        assert_eq!(fmt("# www.example.com# \n", 100), "# www.example.com#\n");
    }

    #[test]
    fn preserves_cursor_for_moved_refs_blank_lines_eof_and_verbatim_refs() {
        // 1. Moving a reference definition whose URL shares a suffix with prose
        //    keeps the cursor on the prose word (not inside the moved URL).
        let suffix_old = "[ref]: /target\n\nSee [ref] target\n";
        let old_prose_target = suffix_old.rfind("target").unwrap();
        let (suffix_new, new_prose_target, _) =
            map_cursor_and_deltas_for_test(suffix_old, 100, "\n", old_prose_target);
        assert_eq!(suffix_new, "See [ref] target\n\n[ref]: /target\n");
        assert_eq!(new_prose_target, suffix_new.find("target").unwrap());

        // 2. Cursor stays on prose word when formatting changes the prose line
        //    while moving a reference definition to EOF.
        let reflow_ref_old = "[ref]: https://example.org/page\n\nSee [ref] for  target details.\n";
        let old_target = reflow_ref_old.find("target").unwrap();
        let (reflow_ref_new, new_target, _) =
            map_cursor_and_deltas_for_test(reflow_ref_old, 100, "\n", old_target);
        assert_eq!(
            reflow_ref_new,
            "See [ref] for target details.\n\n[ref]: https://example.org/page\n"
        );
        assert_eq!(&reflow_ref_new[new_target..new_target + 6], "target");

        // 3. Inserting a blank line before an unchanged line shifts a cursor on
        //    the start of that unchanged line onto the unchanged line itself.
        let before = "hello\n# Head\n";
        let old_hash = before.find('#').unwrap();
        let (after, new_hash, _) = map_cursor_and_deltas_for_test(before, 100, "\n", old_hash);
        assert_eq!(after, "hello\n\n# Head\n");
        assert_eq!(new_hash, after.find('#').unwrap());

        // 4. Cursor at EOF without trailing newline stays before the added
        //    final newline (both unchanged and modified last lines).
        let no_nl = "hello";
        let (with_nl, eof_cur, _) = map_cursor_and_deltas_for_test(no_nl, 100, "\n", no_nl.len());
        assert_eq!(with_nl, "hello\n");
        assert_eq!(eof_cur, 5);

        let changed_no_nl = "hello   world";
        let (changed_with_nl, changed_eof_cur, _) =
            map_cursor_and_deltas_for_test(changed_no_nl, 100, "\n", changed_no_nl.len());
        assert_eq!(changed_with_nl, "hello world\n");
        assert_eq!(changed_eof_cur, 11);

        // 5. Adjacent lists with a loose task checkbox keep separate list
        //    markers and format surrounding paragraphs cleanly.
        let adjacent_lists = "* a\n\n- [x]\n\n  foo\n\nnormal   text\n";
        let formatted_lists = fmt(adjacent_lists, 100);
        assert_eq!(formatted_lists, "- a\n\n* [x]\n\n  foo\n\nnormal text\n");
        assert_eq!(fmt(&formatted_lists, 100), formatted_lists);

        // 6. Deeply nested inline markup returns `NestingTooDeep` instead of
        //    overflowing the stack, and deeply nested blockquotes stay safe.
        let deep_inlines = format!("{}x{}\n", "*".repeat(10_000), "*".repeat(10_000));
        assert_eq!(
            format_markdown(&deep_inlines, FormatOptions::default()),
            Err(super::FormatError::NestingTooDeep)
        );
        let deep_quotes = format!("{}x\n", "> ".repeat(400));
        assert!(format_markdown(&deep_quotes, FormatOptions::default()).is_ok());

        // 7. An unterminated HTML block inside a blockquote only validates
        //    within its container and preserves trailing blank lines, and
        //    block-level HTML preserves leading indentation verbatim.
        assert_eq!(
            fmt("> <pre>\n> text\n\nsome   text\n", 100),
            "> <pre>\n> text\n\nsome text\n"
        );
        assert_eq!(
            fmt("> <pre>\n> a\n>\n>\n\nafter\n", 100),
            "> <pre>\n> a\n>\n>\n\nafter\n"
        );
        assert_eq!(
            fmt("  <pre>\n   text\n  </pre>\n", 100),
            "  <pre>\n   text\n  </pre>\n"
        );

        // 8. Cursor on the first character of a reflowed paragraph that also
        //    gains a preceding blank line stays on the prose (not on the new
        //    blank line).
        let blank_reflow_old = "# title\ntarget text here\n";
        let old_t = blank_reflow_old.find("target").unwrap();
        let (blank_reflow_new, new_t, _) =
            map_cursor_and_deltas_for_test(blank_reflow_old, 10, "\n", old_t);
        assert_eq!(blank_reflow_new, "# title\n\ntarget\ntext here\n");
        assert_eq!(&blank_reflow_new[new_t..new_t + 6], "target");

        // 9. Wrapping a bare `<` onto the end of a line matches upstream
        //    `mdformat` and stays idempotent across repeated formatting calls.
        let lt_wrap = fmt("1234567890 < 54321\n", 12);
        assert_eq!(lt_wrap, "1234567890\n\\< 54321\n");
        assert_eq!(fmt(&lt_wrap, 12), lt_wrap);

        // 10. Heading whitespace that affects `md_syntax::heading_anchor`
        //     (`#foo--bar`) is preserved so existing anchor links keep working.
        let anchor_doc = "# Foo  Bar\n\n[go](#foo--bar)\n";
        assert_eq!(fmt(anchor_doc, 100), anchor_doc);

        // 11. Repeated identical `<details>` sections stay outside edit deltas
        //     in O(N) time when surrounding paragraphs reflow across lines.
        let repeated_block = "<details>\n<summary>Info</summary>\n\nBody.\n\n</details>\n\n";
        let repeated_old = format!(
            "first line text\n\n{}last line text\n",
            repeated_block.repeat(10)
        );
        let (_, _, repeated_deltas) = map_cursor_and_deltas_for_test(&repeated_old, 10, "\n", 0);
        let first_details = repeated_old.find("<details>").unwrap();
        let last_details_end = repeated_old.rfind("</details>").unwrap() + "</details>".len();
        assert!(
            repeated_deltas
                .iter()
                .all(|d| d.start + d.removed_len <= first_details || d.start >= last_details_end),
            "repeated unchanged <details> sections must stay outside deltas: {repeated_deltas:?}"
        );

        // 12. Whole-document validation fails closed (matching upstream
        //     `mdformat`) when an exotic block-boundary interaction would alter
        //     AST semantics (such as a wide-indented list followed directly by
        //     an indented top-level HTML block).
        assert_eq!(
            format_markdown(
                "-   hello\n\n  <pre>abc</pre>\n\nnormal   text\n",
                FormatOptions::default(),
            ),
            Err(super::FormatError::SemanticMismatch)
        );

        // 13. Large documents with many alternating headings and changed
        //     paragraphs compute deltas and cursor offsets in O(N) time.
        let mut cascade_old = String::new();
        for i in 0..400 {
            cascade_old.push_str(&format!("# h{}\n\na   b\n\n# h{}\n\n", i + 1, i));
        }
        let (_, cur, deltas) = map_cursor_and_deltas_for_test(&cascade_old, 100, "\n", 0);
        assert_eq!(cur, 0);
        assert!(!deltas.is_empty());

        // 14. Word matching keeps cursor on unchanged prose when ordered list
        //     markers or shortcut reference links change length.
        let list_old = "1. apple\n2. banana\n10. cherry\n";
        let old_banana = list_old.find("banana").unwrap();
        let (list_new, new_banana, _) =
            map_cursor_and_deltas_for_test(list_old, 100, "\n", old_banana);
        assert_eq!(list_new, "1. apple\n1. banana\n1. cherry\n");
        assert_eq!(&list_new[new_banana..new_banana + 6], "banana");

        let ref_shorten_old =
            "go [longname][longname] and then more text here   after\n\n[longname]: /foo\n";
        let old_more = ref_shorten_old.find("more").unwrap();
        let (ref_shorten_new, new_more, _) =
            map_cursor_and_deltas_for_test(ref_shorten_old, 100, "\n", old_more);
        assert_eq!(&ref_shorten_new[new_more..new_more + 4], "more");

        // 15. Inserting blank lines around a changed paragraph or block keeps
        //     the cursor on the paragraph rather than landing on the new blank
        //     line (for both LF and CRLF inputs).
        let trail_old = "hello   world\n# Title\n";
        let (trail_new, cur_end, _) = map_cursor_and_deltas_for_test(trail_old, 100, "\n", 13);
        assert_eq!(trail_new, "hello world\n\n# Title\n");
        assert_eq!(cur_end, 11);
        let (_, cur_title, _) = map_cursor_and_deltas_for_test(trail_old, 100, "\n", 14);
        assert_eq!(cur_title, 13);

        let trail_no_eof_nl = "hello   world\n# Title";
        let (_, cur_no_eof, _) = map_cursor_and_deltas_for_test(trail_no_eof_nl, 100, "\n", 13);
        assert_eq!(cur_no_eof, 11);

        let lead_old = "# Title\n---\n";
        let (lead_new, cur_rule, _) = map_cursor_and_deltas_for_test(lead_old, 100, "\n", 8);
        assert_eq!(
            lead_new,
            "# Title\n\n______________________________________________________________________\n"
        );
        assert_eq!(cur_rule, 9);

        let crlf_old = "hello   world\r\n# Title\r\n";
        let (crlf_new, cur_crlf, _) = map_cursor_and_deltas_for_test(crlf_old, 100, "\r\n", 13);
        assert_eq!(crlf_new, "hello world\r\n\r\n# Title\r\n");
        assert_eq!(cur_crlf, 11);

        // 16. Entity-encoded boundary whitespace and backslashes before encoded
        //     entities in fenced code info strings round-trip identically.
        for fence_case in [
            "~~~&#32;abc&#32;\ncode\n~~~\n",
            "~~~&#9;abc&#9;\ncode\n~~~\n",
            "~~~&#32;\ncode\n~~~\n",
            "~~~a\\\\&#32;\ncode\n~~~\n",
            "~~~a\\\\&#10;b\ncode\n~~~\n",
        ] {
            let formatted = fmt(fence_case, 100);
            assert_eq!(
                fmt(&formatted, 100),
                formatted,
                "fence case must be idempotent: {fence_case:?}"
            );
            let before_tree = md_syntax::parse(fence_case, super::Options::extended());
            let after_tree = md_syntax::parse(&formatted, super::Options::extended());
            assert!(
                super::validate::semantically_equivalent(
                    fence_case,
                    &before_tree,
                    &formatted,
                    &after_tree,
                ),
                "fence info metadata changed: {fence_case:?} -> {formatted:?}"
            );
        }

        // 17. UTF-8 BOM-prefixed documents preserve the BOM without corrupting
        //     leading frontmatter and fail closed when rewriting the first
        //     block would change how `Preview::from_rope` (which parses the
        //     full buffer with BOM) interprets it.
        assert_eq!(
            fmt("\u{FEFF}---\ntitle: Hello\n---\n\nhello   world\n", 100),
            "\u{FEFF}---\ntitle: Hello\n---\n\nhello world\n"
        );
        assert_eq!(
            format_markdown("\u{FEFF}Title\n===\n", FormatOptions::default()),
            Err(super::FormatError::SemanticMismatch)
        );
        assert_eq!(
            format_markdown(
                "\u{FEFF}~~~python\nfoo  =  2\n~~~\n",
                FormatOptions::default()
            ),
            Err(super::FormatError::SemanticMismatch)
        );
        assert_eq!(
            format_markdown(
                "\u{FEFF}    code   here\n    and   here\n",
                FormatOptions::default()
            ),
            Err(super::FormatError::SemanticMismatch)
        );
        assert_eq!(fmt("\u{FEFF}", 100), "\u{FEFF}");
        assert_eq!(
            super::format_markdown_with_newline(
                "\u{FEFF}---\r\ntitle: Hello\r\n---\r\n",
                super::FormatOptions::default().width,
                "\r\n",
            )
            .unwrap(),
            "\u{FEFF}---\r\ntitle: Hello\r\n---\r\n"
        );

        // 18. Ordinary prose starting with `[ref]: ...`, paragraph continuation
        //     lines, and `[ref]: /url` inside `<pre>` are never confused with
        //     link reference definitions during cursor mapping.
        let prose_colon_old =
            "[ref]: /link\n\n[ref]: this is some really long prose with a target at the end.\n";
        let old_target = prose_colon_old.find("target").unwrap();
        let (prose_colon_new, new_target, _) =
            map_cursor_and_deltas_for_test(prose_colon_old, 20, "\n", old_target);
        assert_eq!(
            prose_colon_new,
            "[ref][ref]: this is\nsome really long\nprose with a target\nat the end.\n\n[ref]: \
             /link\n"
        );
        assert_eq!(&prose_colon_new[new_target..new_target + 6], "target");
        let old_link = prose_colon_old.find("/link").unwrap();
        let (_, new_link, _) = map_cursor_and_deltas_for_test(prose_colon_old, 20, "\n", old_link);
        assert_eq!(&prose_colon_new[new_link..new_link + 5], "/link");

        let cont_old = "[ref]: /other\n\nhello world\n[ref]: /url\n";
        let old_url = cont_old.find("/url").unwrap();
        let (cont_new, new_url, _) = map_cursor_and_deltas_for_test(cont_old, 100, "\n", old_url);
        assert_eq!(cont_new, "hello world [ref][ref]: /url\n\n[ref]: /other\n");
        assert_eq!(&cont_new[new_url..new_url + 4], "/url");

        let pre_def_old = "[ref]: /real\n\n<pre>\n[ref]: /inside-pre\n</pre>\n\nsee [ref]\n";
        let old_pre_url = pre_def_old.find("/inside-pre").unwrap();
        let (pre_def_new, new_pre_url, _) =
            map_cursor_and_deltas_for_test(pre_def_old, 100, "\n", old_pre_url);
        assert_eq!(&pre_def_new[new_pre_url..new_pre_url + 11], "/inside-pre");

        // 19. Multiline link reference definitions track cursors on
        //     continuation lines to the formatted definition at EOF.
        let multi_def_old = "[foo]:\n  https://example.com\n\nhello [foo]\n";
        let old_https = multi_def_old.find("example").unwrap();
        let (multi_def_new, new_https, _) =
            map_cursor_and_deltas_for_test(multi_def_old, 100, "\n", old_https);
        assert_eq!(multi_def_new, "hello [foo]\n\n[foo]: https://example.com\n");
        assert_eq!(&multi_def_new[new_https..new_https + 7], "example");

        // 20. Active selections (both forward and backward) preserve both
        //     anchor and cursor endpoints and direction across formatting.
        let sel_old = "first   paragraph\n\nKeep this selected text.\n";
        let sel_start = sel_old.find("selected").unwrap();
        let sel_end = sel_start + "selected".len();
        let forward = format_markdown_for_edit(
            sel_old,
            NonZeroU16::new(100).unwrap(),
            "\n",
            Selection {
                anchor: sel_start,
                cursor: sel_end,
                drag_reveal: None,
            },
        )
        .unwrap();
        assert!(forward.selection.anchor < forward.selection.cursor);
        assert_eq!(
            &forward.text[forward.selection.anchor..forward.selection.cursor],
            "selected"
        );
        let backward = format_markdown_for_edit(
            sel_old,
            NonZeroU16::new(100).unwrap(),
            "\n",
            Selection {
                anchor: sel_end,
                cursor: sel_start,
                drag_reveal: None,
            },
        )
        .unwrap();
        assert!(backward.selection.anchor > backward.selection.cursor);
        assert_eq!(
            &backward.text[backward.selection.cursor..backward.selection.anchor],
            "selected"
        );

        // 21. Whole-document Select All (forward and backward) preserves Select
        //     All and direction even when reference definitions move to EOF,
        //     EOF carets after trailing newlines stay at EOF, and non-empty
        //     selections overlapping moved reference definitions collapse to
        //     the mapped caret endpoint.
        let select_all_old = "[ref]: /url\n\nSee [ref].\n";
        let select_all_fwd = format_markdown_for_edit(
            select_all_old,
            NonZeroU16::new(100).unwrap(),
            "\n",
            Selection {
                anchor: 0,
                cursor: select_all_old.len(),
                drag_reveal: None,
            },
        )
        .unwrap();
        assert_eq!(select_all_fwd.text, "See [ref].\n\n[ref]: /url\n");
        assert_eq!(select_all_fwd.selection.anchor, 0);
        assert_eq!(select_all_fwd.selection.cursor, select_all_fwd.text.len());

        let select_all_bwd = format_markdown_for_edit(
            select_all_old,
            NonZeroU16::new(100).unwrap(),
            "\n",
            Selection {
                anchor: select_all_old.len(),
                cursor: 0,
                drag_reveal: None,
            },
        )
        .unwrap();
        assert_eq!(select_all_bwd.selection.anchor, select_all_bwd.text.len());
        assert_eq!(select_all_bwd.selection.cursor, 0);

        let partial_cross = format_markdown_for_edit(
            select_all_old,
            NonZeroU16::new(100).unwrap(),
            "\n",
            Selection {
                anchor: 0,
                cursor: select_all_old.find("See").unwrap() + 3,
                drag_reveal: None,
            },
        )
        .unwrap();
        assert_eq!(partial_cross.selection, Selection::at(3));

        let url_start = select_all_old.find("/url").unwrap();
        let in_def_sel = format_markdown_for_edit(
            select_all_old,
            NonZeroU16::new(100).unwrap(),
            "\n",
            Selection {
                anchor: url_start,
                cursor: url_start + 4,
                drag_reveal: None,
            },
        )
        .unwrap();
        let expected_url_end = in_def_sel.text.find("/url").unwrap() + 4;
        assert_eq!(in_def_sel.selection, Selection::at(expected_url_end));

        let moved_def_with_blank = format_markdown_for_edit(
            select_all_old,
            NonZeroU16::new(100).unwrap(),
            "\n",
            Selection {
                anchor: 0,
                cursor: select_all_old.find("See").unwrap(),
                drag_reveal: None,
            },
        )
        .unwrap();
        assert_eq!(moved_def_with_blank.selection, Selection::at(0));

        let (_, eof_after_moved_ref, _) =
            map_cursor_and_deltas_for_test(select_all_old, 100, "\n", select_all_old.len());
        assert_eq!(eof_after_moved_ref, select_all_fwd.text.len());

        // 22. Unchanged block selections after a moved reference definition (LF
        //     and CRLF, forward and backward) stay preserved byte-for-byte
        //     because they lie outside all deltas, while selections overlapping
        //     rewritten indented code blocks collapse cleanly to the mapped
        //     caret inside the newly generated fences.
        let prose_line_old = "[a]: /a\n\nSee [a].\n";
        let prose_line_fwd = format_markdown_for_edit(
            prose_line_old,
            NonZeroU16::new(100).unwrap(),
            "\n",
            Selection {
                anchor: 9,
                cursor: 18,
                drag_reveal: None,
            },
        )
        .unwrap();
        assert_eq!(prose_line_fwd.text, "See [a].\n\n[a]: /a\n");
        assert_eq!(
            &prose_line_fwd.text[prose_line_fwd.selection.anchor..prose_line_fwd.selection.cursor],
            "See [a].\n"
        );
        let prose_line_bwd = format_markdown_for_edit(
            prose_line_old,
            NonZeroU16::new(100).unwrap(),
            "\n",
            Selection {
                anchor: 18,
                cursor: 9,
                drag_reveal: None,
            },
        )
        .unwrap();
        assert!(prose_line_bwd.selection.anchor > prose_line_bwd.selection.cursor);
        assert_eq!(
            &prose_line_bwd.text[prose_line_bwd.selection.cursor..prose_line_bwd.selection.anchor],
            "See [a].\n"
        );

        let prose_line_crlf_old = "[a]: /a\r\n\r\nSee [a].\r\n";
        let prose_line_crlf = format_markdown_for_edit(
            prose_line_crlf_old,
            NonZeroU16::new(100).unwrap(),
            "\r\n",
            Selection {
                anchor: 11,
                cursor: 21,
                drag_reveal: None,
            },
        )
        .unwrap();
        assert_eq!(prose_line_crlf.text, "See [a].\r\n\r\n[a]: /a\r\n");
        assert_eq!(
            &prose_line_crlf.text
                [prose_line_crlf.selection.anchor..prose_line_crlf.selection.cursor],
            "See [a].\r\n"
        );

        for (code_old, expected_word) in [("    foo\n", "foo"), ("    +++\n", "+++")] {
            let (code_new, caret_start, _) = map_cursor_and_deltas_for_test(code_old, 100, "\n", 4);
            assert_eq!(
                &code_new[caret_start..caret_start + expected_word.len()],
                expected_word
            );
            let code_sel = format_markdown_for_edit(
                code_old,
                NonZeroU16::new(100).unwrap(),
                "\n",
                Selection {
                    anchor: 4,
                    cursor: 7,
                    drag_reveal: None,
                },
            )
            .unwrap();
            assert_eq!(
                code_sel.selection,
                Selection::at(caret_start + expected_word.len())
            );
        }

        let code_and_para_old = "    foo\n\npara\n";
        let para_start = code_and_para_old.find("para").unwrap();
        let para_sel = format_markdown_for_edit(
            code_and_para_old,
            NonZeroU16::new(100).unwrap(),
            "\n",
            Selection {
                anchor: para_start,
                cursor: para_start + 4,
                drag_reveal: None,
            },
        )
        .unwrap();
        assert_eq!(para_sel.text, "```\nfoo\n```\n\npara\n");
        assert_eq!(
            &para_sel.text[para_sel.selection.anchor..para_sel.selection.cursor],
            "para"
        );

        // 23. Placing the caret inside a shortened reference link label maps
        //     directly onto the surviving visible label, and selecting inside
        //     the rewritten paragraph collapses to that mapped caret.
        let ref_label_old = "See  [foo][foo]\n\n[foo]: /url\n";
        let (ref_label_new, ref_label_caret, _) =
            map_cursor_and_deltas_for_test(ref_label_old, 100, "\n", 7);
        assert_eq!(ref_label_new, "See [foo]\n\n[foo]: /url\n");
        assert_eq!(ref_label_caret, 6);
        let ref_label_sel = format_markdown_for_edit(
            ref_label_old,
            NonZeroU16::new(100).unwrap(),
            "\n",
            Selection {
                anchor: 6,
                cursor: 9,
                drag_reveal: None,
            },
        )
        .unwrap();
        assert_eq!(ref_label_sel.selection, Selection::at(8));

        // 24. Literal bracketed text and boundary delimiters (`*`, `_`) match
        //     upstream `mdformat` across wrapping widths and remain idempotent
        //     across repeated formatting calls.
        for (input, width, expected) in [
            (
                "result = price * quantity\n",
                16,
                "result = price\n\\* quantity\n",
            ),
            ("2 * 3 = 6\n", 3, "2\n\\*\n3 =\n6\n"),
            (
                "The total is price * quantity.\n",
                20,
                "The total is price\n\\* quantity.\n",
            ),
            ("Use _ for emphasis\n", 5, "Use\n\\_\nfor\nemphasis\n"),
            (
                "first * second * third\n",
                7,
                "first\n\\*\nsecond\n\\*\nthird\n",
            ),
            ("Lorem ipsum * dolor\n", 13, "Lorem ipsum\n\\* dolor\n"),
            ("test foo [ ] here\n", 10, "test foo\n\\[ \\] here\n"),
            ("test foo [a b] here\n", 11, "test foo\n\\[a b\\]\nhere\n"),
            ("1234567890 * 54321\n", 12, "1234567890\n\\* 54321\n"),
        ] {
            let once = fmt(input, width);
            assert_eq!(
                once, expected,
                "output differed from mdformat for {input:?} at width {width}"
            );
            assert_eq!(
                fmt(&once, width),
                once,
                "must stay idempotent for {input:?} at width {width}"
            );
        }
        for width in [8, 9, 11, 12] {
            let once = fmt("test foo [ ] here\n", width);
            assert_eq!(fmt(&once, width), once);
        }

        // 25. Carets inside rewritten GFM tables map onto matching cell
        //     content, while non-empty selections overlapping rewritten tables
        //     (including pipeless rows like `a|b\n`) collapse cleanly to the
        //     mapped caret without pulling in added pipes or padding.
        let table_old = "|word|text|\n|-|-|\n|cat|dog|\n";
        for needle in ["word", "text", "cat", "dog"] {
            let start = table_old.find(needle).unwrap();
            let (table_new, mapped_start, _) =
                map_cursor_and_deltas_for_test(table_old, 100, "\n", start);
            assert_eq!(
                &table_new[mapped_start..mapped_start + needle.len()],
                needle
            );
            let edited = format_markdown_for_edit(
                table_old,
                NonZeroU16::new(100).unwrap(),
                "\n",
                Selection {
                    anchor: start,
                    cursor: start + needle.len(),
                    drag_reveal: None,
                },
            )
            .unwrap();
            assert_eq!(edited.selection, Selection::at(mapped_start + needle.len()));
        }
        let pipeless_table_old = "a|b\n-|-\nc|d\n";
        let pipeless_sel = format_markdown_for_edit(
            pipeless_table_old,
            NonZeroU16::new(100).unwrap(),
            "\n",
            Selection {
                anchor: 0,
                cursor: 4,
                drag_reveal: None,
            },
        )
        .unwrap();
        assert_eq!(
            pipeless_sel.text,
            "| a   | b   |\n| --- | --- |\n| c   | d   |\n"
        );
        assert_eq!(pipeless_sel.selection.anchor, pipeless_sel.selection.cursor);

        // 26. Explicit empty titles on inline links, images, and reference
        //     definitions are omitted to match `mdformat`.
        assert_eq!(fmt("[x](foo \"\")\n", 100), "[x](foo)\n");
        assert_eq!(fmt("![x](foo \"\")\n", 100), "![x](foo)\n");
        assert_eq!(fmt("[r]\n\n[r]: /foo \"\"\n", 100), "[r]\n\n[r]: /foo\n");

        // 27. Carets inside wrapped container content map onto the matching
        //     word, while non-empty selections overlapping wrapped containers
        //     or moved/sorted reference definitions collapse to the mapped
        //     caret.
        let quote_wrap_old = "> one two three four five six";
        let five_start = quote_wrap_old.find("five").unwrap();
        let (quote_wrap_new, mapped_five, _) =
            map_cursor_and_deltas_for_test(quote_wrap_old, 8, "\n", five_start);
        assert_eq!(
            quote_wrap_new,
            "> one\n> two\n> three\n> four\n> five\n> six\n"
        );
        assert_eq!(&quote_wrap_new[mapped_five..mapped_five + 4], "five");
        let quote_wrap_sel = format_markdown_for_edit(
            quote_wrap_old,
            NonZeroU16::new(8).unwrap(),
            "\n",
            Selection {
                anchor: five_start,
                cursor: five_start + 4,
                drag_reveal: None,
            },
        )
        .unwrap();
        assert_eq!(quote_wrap_sel.selection, Selection::at(mapped_five + 4));

        let reordered_defs_old = "[b]: /b\n[a]: /a\n[c]: /c\n\nSee [a] [b] [c].\n";
        let (reordered_new, mapped_b, _) =
            map_cursor_and_deltas_for_test(reordered_defs_old, 100, "\n", 5);
        assert_eq!(
            reordered_new,
            "See [a] [b] [c].\n\n[a]: /a\n[b]: /b\n[c]: /c\n"
        );
        assert_eq!(&reordered_new[mapped_b..mapped_b + 2], "/b");
        let reordered_sel = format_markdown_for_edit(
            reordered_defs_old,
            NonZeroU16::new(100).unwrap(),
            "\n",
            Selection {
                anchor: 0,
                cursor: 24,
                drag_reveal: None,
            },
        )
        .unwrap();
        assert_eq!(reordered_sel.selection, Selection::at(0));

        // 28. Carets inside inline markup (`**bold**`, `*italic*`, `` `abc` ``,
        //     `~~strike~~`, `$x$`) or Unicode emoji map onto the matching token
        //     while surrounding whitespace normalizes, and non-empty selections
        //     overlapping the rewritten paragraph collapse cleanly.
        for (input, needle) in [
            ("hello    **bold**  world  x", "**bold**"),
            ("hello    *italic*  world  x", "*italic*"),
            ("hello    `abc`  world  x", "`abc`"),
            ("hello    ~~strike~~  world  x", "~~strike~~"),
            ("test   $x$   ok", "$x$"),
            ("hello    \u{1F600}  world  x", "\u{1F600}"),
        ] {
            let start = input.find(needle).unwrap();
            let (formatted, mapped_start, _) =
                map_cursor_and_deltas_for_test(input, 100, "\n", start);
            assert_eq!(
                &formatted[mapped_start..mapped_start + needle.len()],
                needle,
                "caret drifted for {needle:?} in {input:?}"
            );
            let edited = format_markdown_for_edit(
                input,
                NonZeroU16::new(100).unwrap(),
                "\n",
                Selection {
                    anchor: start,
                    cursor: start + needle.len(),
                    drag_reveal: None,
                },
            )
            .unwrap();
            assert_eq!(
                edited.selection,
                Selection::at(mapped_start + needle.len()),
                "overlapping selection did not collapse to mapped caret for {needle:?}"
            );
        }

        // 29. Escaped `+` and `=` bordering `++` insert or `==` highlight
        //     delimiters stay escaped so formatting does not produce triple
        //     delimiters or fail validation.
        for ext_case in [
            "++hey++\\+\n",
            "\\+++hey++\n",
            "++hey\\+++\n",
            "++\\+hey++\n",
            "==hey==\\=\n",
            "\\===hey==\n",
            "==hey\\===\n",
            "==\\=hey==\n",
            "+\\++\n",
        ] {
            let formatted = fmt(ext_case, 100);
            assert_eq!(formatted, ext_case);
            assert_eq!(fmt(&formatted, 100), formatted);
        }

        // 30. Carets at a reflowed soft break map cleanly, and selections
        //     overlapping the reflowed paragraph collapse to the mapped caret.
        let soft_old = "foo\nbar";
        let (soft_new, mapped_bar, _) = map_cursor_and_deltas_for_test(soft_old, 100, "\n", 4);
        assert_eq!(soft_new, "foo bar\n");
        assert_eq!(&soft_new[mapped_bar..mapped_bar + 3], "bar");
        let soft_sel = format_markdown_for_edit(
            soft_old,
            NonZeroU16::new(100).unwrap(),
            "\n",
            Selection {
                anchor: 0,
                cursor: 4,
                drag_reveal: None,
            },
        )
        .unwrap();
        assert_eq!(soft_sel.selection, Selection::at(mapped_bar));

        // 31. Escaping footnote definitions with escaped `\]` in labels and
        //     task checkboxes with tab whitespace matches `md-syntax`.
        let fn_escaped = fmt("para\n[^a\\]b]: body\n", 100);
        assert_eq!(fmt(&fn_escaped, 100), fn_escaped);
        let tab_task = fmt("para\n[\t] item\n", 100);
        assert_eq!(fmt(&tab_task, 100), tab_task);

        // 32. Carets placed in trimmed trailing whitespace on a paragraph or
        //     list item stay at the end of that block rather than jumping past
        //     the newline into the next block.
        for (input, caret_pos, expected_prefix) in [
            ("alpha \n\nbeta\n", 6, "alpha"),
            ("alpha   \n\nbeta\n", 8, "alpha"),
            ("alpha \n# Header\n", 6, "alpha"),
            ("alpha   \n", 8, "alpha"),
            ("alpha \n- item\n", 6, "alpha"),
            ("alpha \n\n[ref]: /url\n\n[ref]\n", 6, "alpha"),
            ("- alpha   \n\n- beta\n", 10, "- alpha"),
            ("> alpha   \n>\n> beta\n", 10, "> alpha"),
        ] {
            let (formatted, mapped, _) =
                map_cursor_and_deltas_for_test(input, 100, "\n", caret_pos);
            assert_eq!(
                &formatted[..mapped],
                expected_prefix,
                "caret jumped out of block for {input:?}"
            );
        }

        // 33. Extended inline markup (`^sup^`, `~sub~`, `++ins++`, `==mark==`)
        //     inside image alt text is preserved, while standard emphasis is
        //     flattened to match `mdformat`.
        assert_eq!(fmt("![10^10^](pic)\n", 100), "![10^10^](pic)\n");
        assert_eq!(fmt("![H~2~O](pic)\n", 100), "![H~2~O](pic)\n");
        assert_eq!(fmt("![++ins++](pic)\n", 100), "![++ins++](pic)\n");
        assert_eq!(fmt("![==mark==](pic)\n", 100), "![==mark==](pic)\n");
        assert_eq!(fmt("![++hey++\\+](pic)\n", 100), "![++hey++\\+](pic)\n");
        assert_eq!(fmt("![*foo*](pic)\n", 100), "![foo](pic)\n");

        // 34. Leading blank-line removal never silently exposes an interior
        //     U+FEFF at byte 0 where a second pass would misread it as a BOM,
        //     and a BOM-prefixed file whose full-buffer AST changes fails
        //     closed.
        assert_eq!(
            format_markdown("\n\u{FEFF}+ a", FormatOptions::default()),
            Err(super::FormatError::NonIdempotent)
        );
        assert_eq!(
            format_markdown("\u{FEFF}\n\u{FEFF}+ a", FormatOptions::default()),
            Err(super::FormatError::SemanticMismatch)
        );

        // 35. Carets on trailing blank lines or blank lines between sorted
        //     reference definitions never step into a reference definition, and
        //     soft breaks next to images reflow to match `mdformat` while
        //     blank-line-separated images stay standalone.
        let trailing_blanks_old = "[x]: /url\n\n[x]\n\n\n\n";
        for caret_pos in 15..=17 {
            let (formatted, mapped, _) =
                map_cursor_and_deltas_for_test(trailing_blanks_old, 100, "\n", caret_pos);
            assert_eq!(formatted, "[x]\n\n[x]: /url\n");
            assert_eq!(
                mapped, 4,
                "blank-line caret at {caret_pos} stepped into relocated def"
            );
        }
        let sorted_defs_gap_old = "[x] [y]\n\n[y]: /longurl\n\n[x]: /x\n";
        let (sorted_defs_new, mapped_gap, _) =
            map_cursor_and_deltas_for_test(sorted_defs_gap_old, 100, "\n", 23);
        assert_eq!(sorted_defs_new, "[x] [y]\n\n[x]: /x\n[y]: /longurl\n");
        assert_eq!(mapped_gap, 8);
        assert_eq!(
            fmt("![alt](image.png)\nCaption\n", 100),
            "![alt](image.png) Caption\n"
        );
        assert_eq!(
            fmt("![alt](image.png)\n\nCaption\n", 100),
            "![alt](image.png)\n\nCaption\n"
        );

        // 36. ASCII control characters in link destinations, titles, and fence
        //     info strings are re-encoded as numeric entities (never emitted as
        //     literal control bytes), and blank-line carets stay strictly on
        //     the remaining blank line before the following block (LF/CRLF).
        assert_eq!(
            fmt("[link](example.com/&#27;)\n", 100),
            "[link](example.com/&#27;)\n"
        );
        assert_eq!(fmt("[link](a\\\\&#27;)\n", 100), "[link](a\\\\&#27;)\n");
        assert_eq!(
            fmt("[link](/url \"a &#27; b\")\n", 100),
            "[link](/url \"a &#27; b\")\n"
        );
        assert_eq!(
            fmt("~~~lang&#27;\ncode\n~~~\n", 100),
            "```lang&#27;\ncode\n```\n"
        );

        let lf_blanks = "A\n\n\nB\n";
        for caret_pos in [2, 3] {
            let (formatted, mapped, _) =
                map_cursor_and_deltas_for_test(lf_blanks, 100, "\n", caret_pos);
            assert_eq!(formatted, "A\n\nB\n");
            assert_eq!(mapped, 2);
        }
        let crlf_blanks = "A\r\n\r\n\r\nB\r\n";
        for caret_pos in [3, 5] {
            let (formatted, mapped, _) =
                map_cursor_and_deltas_for_test(crlf_blanks, 100, "\r\n", caret_pos);
            assert_eq!(formatted, "A\r\n\r\nB\r\n");
            assert_eq!(mapped, 3);
        }

        // Indented code blocks with backticks and preceding blank lines keep
        // blank-line carets on the blank line and leading-indent carets inside
        // the generated fences.
        let indented_bt = "intro\n\n    `foo`\n";
        let (bt_fmt, bt_blank, _) = map_cursor_and_deltas_for_test(indented_bt, 100, "\n", 6);
        assert_eq!(bt_fmt, "intro\n\n```\n`foo`\n```\n");
        assert_eq!(bt_blank, 6);
        let (_, bt_indent, _) = map_cursor_and_deltas_for_test(indented_bt, 100, "\n", 9);
        assert_eq!(&bt_fmt[bt_indent..bt_indent + 5], "`foo`");

        // 37. Large repetitive paragraphs with zero unique tokens preserve
        //     caret position relative to inline markup delimiters.
        let rep_bold = "**one**  ".repeat(20);
        let rep_bold = rep_bold.trim_end();
        let after_11th = "**one**  ".len() * 10 + "**one**".len();
        assert_eq!(after_11th, 97);
        let (rep_fmt, rep_mapped, _) =
            map_cursor_and_deltas_for_test(rep_bold, 100, "\n", after_11th);
        assert!(
            rep_fmt[..rep_mapped].ends_with("**one**"),
            "caret moved inside bold delimiters: {:?}",
            &rep_fmt[rep_mapped.saturating_sub(10)..(rep_mapped + 10).min(rep_fmt.len())]
        );
        assert!(
            rep_fmt[rep_mapped..].starts_with(' ') || rep_fmt[rep_mapped..].starts_with('\n'),
            "caret should remain right after closing `**`: {:?}",
            &rep_fmt[rep_mapped..(rep_mapped + 10).min(rep_fmt.len())]
        );

        // 38. Selections inside moved or reordered reference definitions never
        //     latch onto unrelated matching prefixes (such as `[x]` in `[x]:
        //     abc\n\n[x][x]\n` -> `[x]\n\n[x]: abc\n`) and instead collapse to
        //     the mapped caret inside the relocated definition.
        let prefix_collide = "[x]: abc\n\n[x][x]\n";
        let prefix_edited = format_markdown_for_edit(
            prefix_collide,
            NonZeroU16::new(100).unwrap(),
            "\n",
            Selection {
                anchor: 0,
                cursor: 3,
                drag_reveal: None,
            },
        )
        .unwrap();
        assert_eq!(prefix_edited.text, "[x]\n\n[x]: abc\n");
        let expected_moved_x_end = prefix_edited.text.find("[x]: abc").unwrap() + 3;
        assert_eq!(prefix_edited.selection, Selection::at(expected_moved_x_end));

        let reordered_prefix = "[a] [b]\n\n[b]: /b\n[a]: /a\n";
        let b_bracket = reordered_prefix.find("[b]:").unwrap();
        let reordered_bracket_edit = format_markdown_for_edit(
            reordered_prefix,
            NonZeroU16::new(100).unwrap(),
            "\n",
            Selection {
                anchor: b_bracket,
                cursor: b_bracket + 1,
                drag_reveal: None,
            },
        )
        .unwrap();
        assert_eq!(reordered_bracket_edit.text, "[a] [b]\n\n[a]: /a\n[b]: /b\n");
        let expected_b_after_bracket = reordered_bracket_edit.text.find("[b]:").unwrap() + 1;
        assert_eq!(
            reordered_bracket_edit.selection,
            Selection::at(expected_b_after_bracket)
        );

        // 39. Converting a link-first or image-first Setext heading to ATX maps
        //     a byte-0 caret past the newly inserted `# ` prefix, and nested
        //     unterminated HTML blocks reaching EOF without a trailing newline
        //     preserve their lack of trailing EOF whitespace.
        for (heading_old, expected_fmt) in [
            ("[link](foo)\n===", "# [link](foo)\n"),
            ("![alt](pic)\n===", "# ![alt](pic)\n"),
        ] {
            let (formatted, mapped, _) = map_cursor_and_deltas_for_test(heading_old, 100, "\n", 0);
            assert_eq!(formatted, expected_fmt);
            assert_eq!(mapped, 2, "caret landed before `# ` for {heading_old:?}");
        }
        let blank_before_link_heading = "intro\n\n\n[link](foo)\n===";
        let (bl_fmt, bl_mapped, _) =
            map_cursor_and_deltas_for_test(blank_before_link_heading, 100, "\n", 7);
        assert_eq!(bl_fmt, "intro\n\n# [link](foo)\n");
        assert_eq!(bl_mapped, 6);

        for (nested_html, expected_nested) in [
            ("> <pre>\n> test", "> <pre>\n> test"),
            ("- <pre>\n  test", "- <pre>\n  test"),
            ("[^1]: <pre>\n    test", "[^1]:\n    <pre>\n    test"),
        ] {
            let formatted = fmt(nested_html, 100);
            assert_eq!(formatted, expected_nested);
            assert_eq!(fmt(&formatted, 100), formatted);
        }

        // 40. Repeated spaces inside image alt text within headings are
        //     preserved so generated heading anchor slugs stay intact both with
        //     and without explicit `{#id}` attributes.
        let heading_img_id = "[jump](#a--logo-title)\n\n# ![A  logo](pic) Title {#id}\n";
        assert_eq!(fmt(heading_img_id, 100), heading_img_id);
        let heading_img_no_id = "[jump](#a--logo-title)\n\n# ![A  logo](pic) Title\n";
        assert_eq!(fmt(heading_img_no_id, 100), heading_img_no_id);
    }
}
