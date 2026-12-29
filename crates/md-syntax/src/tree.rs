//! One-shot full parsing and iterative syntax-tree query helpers.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use crate::ast::Block;
use crate::ast::BlockKind;
use crate::ast::Inline;
use crate::ast::InlineKind;
use crate::ast::LinkDef;
use crate::ast::SyntaxTree;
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

#[cfg(test)]
mod tests {
    use super::heading_anchor;
    use super::parse;
    use super::parse_with_defs;
    use super::plain_text;
    use super::walk_blocks;
    use super::walk_inlines;
    use crate::ast::BlockKind;
    use crate::ast::InlineKind;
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
}
