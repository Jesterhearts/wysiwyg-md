//! One-shot full parsing and iterative syntax-tree query helpers.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use crate::ast::Block;
use crate::ast::BlockKind;
use crate::ast::CodeBlockKind;
use crate::ast::CodeLines;
use crate::ast::HtmlLine;
use crate::ast::Inline;
use crate::ast::InlineKind;
use crate::ast::LinkDef;
use crate::ast::SyntaxTree;
use crate::ast::TextLine;
use crate::block::parse_blocks;
use crate::inline::populate_block_inlines;
use crate::inline::populate_block_inlines_with_fallback;
use crate::options::Options;
use crate::span::TextRange;
use crate::text::LabelKey;
use crate::text::is_unicode_mark;
use crate::text::replace_nul;

/// Parses `source` in full (Phase 1 blocks + Phase 2 inlines) and returns a
/// complete [`SyntaxTree`].
pub fn parse(
    source: &str,
    options: Options,
) -> SyntaxTree {
    let mut doc = parse_blocks(source, options);
    populate_block_inlines(
        source,
        &mut doc.blocks,
        &doc.link_defs,
        &doc.footnote_defs,
        options,
    );
    SyntaxTree {
        range: TextRange::new(0, source.len()),
        blocks: doc.blocks,
        link_defs: Arc::new(doc.link_defs),
        footnote_defs: Arc::new(doc.footnote_defs),
    }
}

/// Parses `source` in full while also resolving reference links and footnote
/// references against fallback `extra_link_defs` and `extra_footnote_defs`
/// from an enclosing document without cloning either collection.
///
/// Link definitions parsed directly from `source` take precedence over
/// `extra_link_defs`. The returned [`SyntaxTree`]'s `link_defs` and
/// `footnote_defs` fields contain only the definitions parsed from `source`.
pub fn parse_with_defs(
    source: &str,
    options: Options,
    extra_link_defs: &BTreeMap<LabelKey, LinkDef>,
    extra_footnote_defs: &BTreeSet<LabelKey>,
) -> SyntaxTree {
    let mut doc = parse_blocks(source, options);
    populate_block_inlines_with_fallback(
        source,
        &mut doc.blocks,
        &doc.link_defs,
        &doc.footnote_defs,
        extra_link_defs,
        extra_footnote_defs,
        options,
    );
    SyntaxTree {
        range: TextRange::new(0, source.len()),
        blocks: doc.blocks,
        link_defs: Arc::new(doc.link_defs),
        footnote_defs: Arc::new(doc.footnote_defs),
    }
}

/// Iteratively visits `blocks` and every nested child block in document
/// pre-order without recursion.
pub fn walk_blocks<'a, F>(
    blocks: &'a [Block],
    mut visit: F,
) where
    F: FnMut(&'a Block),
{
    let mut stack: Vec<&'a Block> = blocks.iter().rev().collect();
    while let Some(block) = stack.pop() {
        visit(block);
        match &block.kind {
            BlockKind::BlockQuote { children, .. }
            | BlockKind::FootnoteDefinition { children, .. } => {
                stack.extend(children.iter().rev());
            }
            BlockKind::List { items, .. } => {
                for item in items.iter().rev() {
                    stack.extend(item.children.iter().rev());
                }
            }
            BlockKind::Frontmatter { .. }
            | BlockKind::ThematicBreak { .. }
            | BlockKind::Heading { .. }
            | BlockKind::CodeBlock { .. }
            | BlockKind::HtmlBlock { .. }
            | BlockKind::Paragraph { .. }
            | BlockKind::Table { .. }
            | BlockKind::LinkDefinition(_) => {}
        }
    }
}

/// Iteratively visits `inlines` and every nested child inline in document
/// pre-order without recursion.
pub fn walk_inlines<'a, F>(
    inlines: &'a [Inline],
    mut visit: F,
) where
    F: FnMut(&'a Inline),
{
    let mut stack: Vec<&'a Inline> = inlines.iter().rev().collect();
    while let Some(inline) = stack.pop() {
        visit(inline);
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
                stack.extend(children.iter().rev());
            }
            InlineKind::Text
            | InlineKind::Escape { .. }
            | InlineKind::Entity { .. }
            | InlineKind::SoftBreak
            | InlineKind::HardBreak { .. }
            | InlineKind::CodeSpan { .. }
            | InlineKind::FootnoteReference { .. }
            | InlineKind::InlineHtml
            | InlineKind::InlineMath { .. }
            | InlineKind::DisplayMath { .. } => {}
        }
    }
}

/// Extracts rendered plain text from `inlines` using an iterative traversal.
///
/// Decodes backslash escapes and HTML entities, includes inline code and math
/// content as well as image alt text, turns soft and hard line breaks into
/// single spaces, and omits raw HTML tags and footnote reference markers.
pub fn plain_text(
    source: &str,
    inlines: &[Inline],
) -> String {
    let mut out = String::new();
    let mut stack: Vec<&Inline> = inlines.iter().rev().collect();
    while let Some(inline) = stack.pop() {
        match &inline.kind {
            InlineKind::Text => {
                let s = inline.range.slice(source);
                if s.contains('\0') {
                    out.push_str(&replace_nul(s));
                } else {
                    out.push_str(s);
                }
            }
            InlineKind::Escape { ch } => out.push(*ch),
            InlineKind::Entity { decoded } => out.push_str(decoded),
            InlineKind::SoftBreak | InlineKind::HardBreak { .. } => out.push(' '),
            InlineKind::CodeSpan { value, .. } => out.push_str(value),
            InlineKind::InlineMath { latex } | InlineKind::DisplayMath { latex } => {
                out.push_str(latex);
            }
            InlineKind::Emphasis { children, .. }
            | InlineKind::Strong { children, .. }
            | InlineKind::Strikethrough { children, .. }
            | InlineKind::Superscript { children }
            | InlineKind::Subscript { children }
            | InlineKind::Insert { children }
            | InlineKind::Highlight { children }
            | InlineKind::Link { children, .. }
            | InlineKind::Image { children, .. } => {
                stack.extend(children.iter().rev());
            }
            InlineKind::FootnoteReference { .. } | InlineKind::InlineHtml => {}
        }
    }
    out
}

/// Computes a GitHub-style heading anchor slug from plain heading text.
pub fn heading_anchor_from_text(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .filter(|&c| c.is_alphanumeric() || is_unicode_mark(c) || matches!(c, ' ' | '-' | '_'))
        .map(|c| if c == ' ' { '-' } else { c })
        .collect()
}

/// Computes a GitHub-style heading anchor slug from a heading's parsed inlines.
pub fn heading_anchor(
    source: &str,
    inlines: &[Inline],
) -> String {
    heading_anchor_from_text(&plain_text(source, inlines))
}

/// Extracts `range` intersected with container-stripped `lines`, joining
/// overlapping lines with `\n` and re-inserting `synthesized_spaces` from
/// partially consumed tabs so enclosing blockquote/list prefixes are never
/// included in multiline inline slices.
pub fn slice_in_lines(
    source: &str,
    lines: &[TextLine],
    range: TextRange,
) -> String {
    let mut out = String::new();
    let mut first = true;
    let start_idx = lines.partition_point(|line| line.range.end() < range.start());
    for line in &lines[start_idx..] {
        if line.range.start() > range.end() {
            break;
        }
        let start = line.range.start().max(range.start());
        let end = line.range.end().min(range.end());
        if !first {
            out.push('\n');
            if start == line.range.start() {
                for _ in 0..line.synthesized_spaces {
                    out.push(' ');
                }
            }
        }
        first = false;
        out.push_str(&source[start..end]);
    }
    if first {
        range.slice(source).to_owned()
    } else {
        out
    }
}

/// Extracts normalized LF code-block content from `lines`, preserving
/// `synthesized_spaces` from partially consumed tabs and trimming trailing
/// blank lines on indented code blocks per CommonMark ASCII whitespace rules.
pub fn code_block_content(
    source: &str,
    kind: &CodeBlockKind,
    lines: &CodeLines,
) -> String {
    let mut content = String::new();
    for line in lines {
        for _ in 0..line.synthesized_spaces {
            content.push(' ');
        }
        let stripped = strip_single_newline(line.range.slice(source));
        content.push_str(stripped);
        content.push('\n');
    }
    if matches!(kind, CodeBlockKind::Indented) {
        while content.ends_with("\n\n") {
            content.pop();
        }
        if content
            .bytes()
            .all(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
        {
            content.clear();
        }
    }
    content
}

/// Extracts normalized LF HTML-block content from `lines`, preserving leading
/// indentation, `synthesized_spaces`, and any trailing blank lines inside the
/// HTML block.
pub fn html_block_content(
    source: &str,
    lines: &[HtmlLine],
) -> String {
    let mut content = String::new();
    for (idx, line) in lines.iter().enumerate() {
        if idx > 0 {
            content.push('\n');
        }
        for _ in 0..line.synthesized_spaces {
            content.push(' ');
        }
        content.push_str(strip_single_newline(line.range.slice(source)));
    }
    if content.contains('\r') {
        content.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        content
    }
}

fn strip_single_newline(raw: &str) -> &str {
    raw.strip_suffix("\r\n")
        .or_else(|| raw.strip_suffix('\n'))
        .or_else(|| raw.strip_suffix('\r'))
        .unwrap_or(raw)
}

#[cfg(test)]
mod tests {
    use super::code_block_content;
    use super::heading_anchor;
    use super::html_block_content;
    use super::parse;
    use super::parse_with_defs;
    use super::plain_text;
    use super::slice_in_lines;
    use super::walk_blocks;
    use super::walk_inlines;
    use crate::ast::BlockKind;
    use crate::ast::HeadingLevel;
    use crate::ast::InlineKind;
    use crate::block::setext_underline_level;
    use crate::block::starts_atx_heading;
    use crate::block::starts_footnote_def;
    use crate::block::thematic_break_marker;
    use crate::options::Options;

    #[test]
    fn parse_and_tree_helpers_extract_text_anchors_and_walk_iteratively() {
        let src = "# Formula $x^2$ &amp; `code`!\n\n> - Item with **bold** and ![alt](img.png)\n";
        let tree = parse(src, Options::extended());
        assert_eq!(tree.blocks.len(), 2);

        let BlockKind::Heading { inlines, .. } = &tree.blocks[0].kind else {
            panic!("expected heading");
        };
        assert_eq!(plain_text(src, inlines), "Formula x^2 & code!");
        assert_eq!(heading_anchor(src, inlines), "formula-x2--code");

        let mut block_count = 0usize;
        walk_blocks(&tree.blocks, |_| block_count += 1);
        // Heading, BlockQuote, List, Paragraph inside list item.
        assert_eq!(block_count, 4);

        let mut saw_strong = false;
        walk_inlines(inlines, |inl| {
            if matches!(inl.kind, InlineKind::CodeSpan { .. }) {
                saw_strong = true;
            }
        });
        assert!(saw_strong);

        // Literal NUL bytes normalize to U+FFFD in rendered plain text while
        // preserving exact source ranges in the AST.
        let nul_src = "a\0b";
        let nul_tree = parse(nul_src, Options::commonmark());
        let BlockKind::Paragraph { inlines, .. } = &nul_tree.blocks[0].kind else {
            panic!("expected paragraph");
        };
        assert_eq!(inlines[0].range, crate::span::TextRange::new(0, 3));
        assert_eq!(plain_text(nul_src, inlines), "a\u{FFFD}b");

        // Decomposed Unicode combining marks are preserved in heading anchors
        // so accented headings do not collide with unaccented ones.
        let accented = "# Cafe\u{0301}\n";
        let accented_tree = parse(accented, Options::gfm());
        let BlockKind::Heading { inlines, .. } = &accented_tree.blocks[0].kind else {
            panic!("expected heading");
        };
        assert_eq!(heading_anchor(accented, inlines), "cafe\u{0301}");
    }

    #[test]
    fn parse_with_defs_resolves_fallback_links_and_footnotes_without_overriding_local() {
        let doc = parse(
            "[ext]: https://example.com/ext\n[shared]: https://example.com/outer\n\n[^fn1]: note\n",
            Options::extended(),
        );
        let snippet = "[ext] [shared][^fn1]\n\n[shared]: https://example.com/local\n";
        let tree = parse_with_defs(
            snippet,
            Options::extended(),
            &doc.link_defs,
            &doc.footnote_defs,
        );
        // Only local definitions are stored on the returned tree.
        assert_eq!(tree.link_defs.len(), 1);
        assert!(tree.footnote_defs.is_empty());

        let BlockKind::Paragraph { inlines, .. } = &tree.blocks[0].kind else {
            panic!("expected paragraph");
        };
        let mut urls = Vec::new();
        let mut footnotes = Vec::new();
        walk_inlines(inlines, |inl| match &inl.kind {
            InlineKind::Link { destination, .. } => urls.push(destination.as_ref().to_owned()),
            InlineKind::FootnoteReference { label } => footnotes.push(label.clone()),
            _ => {}
        });
        assert_eq!(
            urls,
            vec![
                "https://example.com/ext".to_owned(),
                "https://example.com/local".to_owned(),
            ]
        );
        assert_eq!(footnotes, vec!["fn1".to_owned()]);
    }

    #[test]
    fn block_detectors_and_content_extractors_match_ast_layout() {
        assert!(starts_atx_heading("## Heading"));
        assert!(starts_atx_heading("   #"));
        assert!(!starts_atx_heading("    # indented"));
        assert!(!starts_atx_heading("#nospace"));

        assert_eq!(thematic_break_marker("---"), Some('-'));
        assert_eq!(thematic_break_marker("  * * *  "), Some('*'));
        assert_eq!(thematic_break_marker("___"), Some('_'));
        assert_eq!(thematic_break_marker("--"), None);

        assert_eq!(setext_underline_level("==="), Some(HeadingLevel::H1));
        assert_eq!(setext_underline_level("-"), Some(HeadingLevel::H2));
        assert_eq!(setext_underline_level("- -"), None);

        assert!(starts_footnote_def("[^note]: body"));
        assert!(starts_footnote_def(r"[^a\]b]: body"));
        assert!(!starts_footnote_def("    [^note]: indented"));
        assert!(!starts_footnote_def("[^a b]: spaces"));

        let src = "> line one\n> `a\n> b`\n\n    indented\n\n\n<div>\r\n  hi\r\n</div>\r\n";
        let tree = parse(src, Options::extended());
        let BlockKind::BlockQuote { children, .. } = &tree.blocks[0].kind else {
            panic!("expected blockquote");
        };
        let BlockKind::Paragraph { lines, inlines } = &children[0].kind else {
            panic!("expected paragraph");
        };
        let code_range = inlines
            .iter()
            .find(|i| matches!(i.kind, InlineKind::CodeSpan { .. }))
            .unwrap()
            .range;
        assert_eq!(slice_in_lines(src, lines, code_range), "`a\nb`");

        let BlockKind::CodeBlock { kind, lines } = &tree.blocks[1].kind else {
            panic!("expected indented code block");
        };
        assert_eq!(code_block_content(src, kind, lines), "indented\n");

        let BlockKind::HtmlBlock { lines, .. } = &tree.blocks[2].kind else {
            panic!("expected html block");
        };
        assert_eq!(html_block_content(src, lines), "<div>\n  hi\n</div>");
    }
}
