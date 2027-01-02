use md_syntax::DocumentTree;
use md_syntax::InlineList;
use md_syntax::InlineNodeKind;
use md_syntax::LinkKind;
use md_syntax::SyntaxKind;

use super::EditOp;
use super::doc::BlockSlice;
use super::doc::RefDefsIndex;
use super::doc::any_overlapping_inline;
use super::doc::body_start;
use super::doc::collect_editable_blocks;
use super::doc::crosses_inline_span;
use super::doc::cursor_in_atomic_inline;
use super::doc::cursor_in_code_span;
use super::doc::cursor_in_link_or_image;
use super::doc::cursor_in_parsed_delimiter;
use super::doc::cursor_leaf_inlines;
use super::doc::image_for_label;
use super::doc::in_frontmatter;
use super::doc::is_escaped_at;
use super::doc::is_excluded_at_cursor;
use super::doc::needs_leading_backslash_escape;
use super::doc::neighbor_styles_preserved;
use super::doc::noop_edit;
use super::doc::overlapping_images;
use super::doc::overlaps_atomic_interior;
use super::doc::overlaps_code_interior;
use super::doc::overlaps_inline_delimiter;
use super::doc::surrounding_code_span;
use super::doc::would_create_frontmatter;
use crate::markdown;
use crate::selection::Selection;

pub fn insert_link(
    source: &str,
    tree: &DocumentTree,
    selection: Selection,
) -> EditOp {
    let range = selection.range();
    let body_start = body_start(tree);
    if range.is_empty() {
        let start = range.start;
        if in_frontmatter(source, body_start, start) {
            return noop_edit(&range);
        }
        let leaf_inlines = cursor_leaf_inlines(tree, start);
        if is_excluded_at_cursor(tree, source, body_start, start)
            || is_escaped_at(source, start)
            || leaf_inlines.as_ref().is_some_and(|inlines| {
                cursor_in_parsed_delimiter(start, inlines)
                    || cursor_in_link_or_image(start, inlines)
                    || cursor_in_code_span(start, inlines)
                    || cursor_in_atomic_inline(start, inlines)
            })
        {
            return noop_edit(&range);
        }
        let (edit_start, prefix) = link_boundary_prefix(source, start);
        let replacement = format!("{prefix}[text](url)");
        if would_create_frontmatter(source, body_start, &(edit_start..start), &replacement) {
            return noop_edit(&range);
        }
        let link_origin = edit_start + prefix.len();
        return EditOp {
            range: edit_start..start,
            replacement,
            selection: Selection {
                anchor: link_origin + 1,
                cursor: link_origin + 5,
                drag_reveal: None,
            },
            deltas: None,
        };
    }
    if range.end <= body_start {
        return noop_edit(&range);
    }
    let clipped = range.start.max(body_start)..range.end;
    let blocks = collect_editable_blocks(tree, source, &clipped);
    // Links cannot span multiple Markdown blocks (such as paragraphs separated
    // by a blank line), wrap fenced/indented code blocks, or nest inside or
    // around another link.
    if blocks.len() != 1 {
        return noop_edit(&range);
    }
    let block = &blocks[0];
    let mut target = block.target.clone();
    // If the selection is the full alt label of an enclosing image (such as
    // `alt` in `![alt]` or `![alt](photo.png)`), expand to wrap the entire
    // image so its reference key and image markup stay intact.
    if let Some(img_outer) = image_for_label(&block.inlines, &target) {
        target = img_outer;
    }
    // If the selection is the full inner content of a code span, expand to
    // wrap the entire code span rather than injecting link syntax inside ticks.
    if let Some((code_outer, _)) = surrounding_code_span(source, &target, &block.inlines) {
        target = code_outer;
    } else if overlaps_code_interior(&target, &block.inlines) {
        return noop_edit(&range);
    }
    let selected = &source[target.clone()];
    if any_overlapping_inline(&block.inlines, &target, false, |node| match node.kind() {
        InlineNodeKind::Link { .. } => true,
        InlineNodeKind::Image { .. } => {
            let img = node.range();
            !(target.start <= img.start() && img.end() <= target.end)
        }
        _ => false,
    }) || overlaps_inline_delimiter(&target, &block.inlines)
        || overlaps_atomic_interior(&target, &block.inlines)
        || crosses_inline_span(&target, &block.inlines)
    {
        return noop_edit(&range);
    }
    let (edit_start, prefix) = link_boundary_prefix(source, target.start);
    let link_origin = edit_start + prefix.len();
    let in_table = block.table_cell.is_some();
    let ref_defs = RefDefsIndex::from_tree(tree);
    let ctx = BlockSlice {
        source,
        body_start,
        span: &block.full_span,
        table_cell: block.table_cell,
        inlines: &block.inlines,
        ref_defs: &ref_defs,
    };
    let is_url = selected.starts_with("http://")
        || selected.starts_with("https://")
        || selected.starts_with("mailto:");
    if is_url {
        let dest_input: std::borrow::Cow<'_, str> = if in_table && selected.contains("\\|") {
            std::borrow::Cow::Owned(selected.replace("\\|", "|"))
        } else {
            std::borrow::Cow::Borrowed(selected)
        };
        let dest = escape_link_destination(&dest_input, in_table);
        let replacement = format!("{prefix}[]({dest})");
        let edit_range = edit_start..target.end;
        let after_excl = edit_start + prefix.len()..edit_start + replacement.len();
        if would_create_frontmatter(source, body_start, &edit_range, &replacement)
            || !neighbor_styles_preserved(ctx, &target, &edit_range, &replacement, &after_excl)
        {
            return noop_edit(&range);
        }
        return EditOp {
            range: edit_range,
            replacement,
            selection: Selection::at(link_origin + 1),
            deltas: None,
        };
    }
    let label = escape_link_label(selected, &block.inlines, target.start);
    let replacement = format!("{prefix}[{label}](url)");
    let edit_range = edit_start..target.end;
    let after_excl = edit_start + prefix.len()..edit_start + replacement.len();
    if would_create_frontmatter(source, body_start, &edit_range, &replacement)
        || !neighbor_styles_preserved(ctx, &target, &edit_range, &replacement, &after_excl)
    {
        return noop_edit(&range);
    }
    let url_start = link_origin + 1 + label.len() + 2;
    EditOp {
        range: edit_range,
        replacement,
        selection: Selection {
            anchor: url_start,
            cursor: url_start + 3,
            drag_reveal: None,
        },
        deltas: None,
    }
}

fn link_boundary_prefix(
    source: &str,
    offset: usize,
) -> (usize, &'static str) {
    if offset > 0 && source.as_bytes()[offset - 1] == b'!' && !is_escaped_at(source, offset - 1) {
        return (offset - 1, "\\!");
    }
    if needs_leading_backslash_escape(source, offset) {
        return (offset, "\\");
    }
    (offset, "")
}

fn escape_link_destination(
    dest: &str,
    in_table: bool,
) -> String {
    let has_ws_or_ctrl = dest.chars().any(|c| c.is_whitespace() || c.is_control());
    let mut out = String::with_capacity(dest.len() + 8);
    if has_ws_or_ctrl {
        out.push('<');
    }
    for ch in dest.chars() {
        match ch {
            '\r' | '\n' => out.push(' '),
            '|' if in_table => out.push_str("&#124;"),
            '\\' | '<' | '>' => {
                out.push('\\');
                out.push(ch);
            }
            '(' | ')' if !has_ws_or_ctrl => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    if has_ws_or_ctrl {
        out.push('>');
    }
    out
}

fn escape_link_label(
    label: &str,
    leaf_inlines: &InlineList,
    label_offset: usize,
) -> String {
    // Prefix with a dummy letter so `label` is always parsed in inline context
    // (never as an indented code block, heading, list, or blockquote). Code
    // spans, images, autolinks, and inline HTML take precedence over or belong
    // inside link labels in CommonMark, so preserve their brackets intact.
    let probe = format!("x{label}");
    let tree = DocumentTree::from_str(&probe, markdown::md_syntax_options_no_frontmatter());
    let mut protected = vec![false; label.len()];
    let label_span = label_offset..label_offset + label.len();
    for img in overlapping_images(leaf_inlines, &label_span) {
        if label_span.start <= img.start && img.end <= label_span.end {
            for flag in &mut protected[img.start - label_offset..img.end - label_offset] {
                *flag = true;
            }
        }
    }
    let mut mark_inlines = |inlines: &InlineList| {
        for inl in inlines.walk() {
            let is_protected = matches!(
                inl.kind(),
                InlineNodeKind::CodeSpan { .. }
                    | InlineNodeKind::InlineHtml
                    | InlineNodeKind::InlineMath { .. }
                    | InlineNodeKind::DisplayMath { .. }
                    | InlineNodeKind::Image { .. }
                    | InlineNodeKind::Link {
                        kind: LinkKind::Autolink | LinkKind::EmailAutolink,
                        ..
                    }
            );
            if is_protected && inl.range().start() >= 1 {
                let start = (inl.range().start() - 1).min(label.len());
                let end = (inl.range().end() - 1).min(label.len());
                for flag in &mut protected[start..end] {
                    *flag = true;
                }
            }
        }
    };
    for block in tree.root().walk() {
        match block.kind() {
            SyntaxKind::Paragraph | SyntaxKind::Heading => {
                if let Some(inlines) = block.inlines() {
                    mark_inlines(&inlines);
                }
            }
            SyntaxKind::TableRow => {
                let cell_count = block.table_row_info().map_or(0, |info| info.cell_count);
                for col in 0..cell_count {
                    if let Some(inlines) = block.table_cell_inlines(col) {
                        mark_inlines(&inlines);
                    }
                }
            }
            _ => {}
        }
    }
    let mut out = String::with_capacity(label.len() + 4);
    for (i, ch) in label.char_indices() {
        if matches!(ch, '[' | ']') && !protected[i] && !is_escaped_at(label, i) {
            out.push('\\');
        }
        out.push(ch);
    }
    let trailing_bs = out.bytes().rev().take_while(|&b| b == b'\\').count();
    if trailing_bs % 2 == 1 {
        out.push('\\');
    }
    out
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use md_syntax::InlineNodeKind;
    use md_syntax::SyntaxKind;

    use crate::document::Document;
    use crate::markdown::Target;
    use crate::selection::Selection;
    use crate::tabs::Tab;
    use crate::terminal::event::KeyCode;
    use crate::terminal::event::KeyModifiers;

    #[test]
    fn ctrl_k_escapes_special_characters_in_urls_and_labels() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 2. Ctrl-K escapes special characters in selected URLs and labels.
        let url = "https://example.com/a)b";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("u.md".into(), Document::new(url.into()))],
            false,
        );
        press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
        press(&mut editor, KeyCode::Char('k'), KeyModifiers::CONTROL);
        let with_label = editor.tabs[0].document.source().replace("[]", "[go]");
        let md = crate::markdown::parse(&with_label, &mut Default::default()).formats(
            &with_label,
            0..with_label.len(),
            0,
            None,
        );
        assert_eq!(md.links.len(), 1);
        assert_eq!(md.links[0].target, Target::Url(url.into()));

        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("lbl.md".into(), Document::new("price]".into()))],
            false,
        );
        press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
        press(&mut editor, KeyCode::Char('k'), KeyModifiers::CONTROL);
        let src = editor.tabs[0].document.source().to_owned();
        let md = crate::markdown::parse(&src, &mut Default::default()).formats(
            &src,
            0..src.len(),
            0,
            None,
        );
        assert_eq!(md.links.len(), 1);
        assert_eq!(md.links[0].target, Target::Url("url".into()));
    }

    #[test]
    fn ctrl_k_preserves_brackets_inside_parsed_code_spans() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 3. Ctrl-K preserves brackets inside parsed code spans while escaping
        //    brackets in plain text around them.
        for (selected, expected_src, expected_code, expected_text) in [
            ("`arr[i]`", "[`arr[i]`](url)", vec!["arr[i]"], ""),
            ("`a[`", "[`a[`](url)", vec!["a["], ""),
            (
                "`arr[i]` and a[0]",
                "[`arr[i]` and a\\[0\\]](url)",
                vec!["arr[i]"],
                " and a[0]",
            ),
            (
                "a\n    `arr[i]`",
                "[a\n    `arr[i]`](url)",
                vec!["arr[i]"],
                "a",
            ),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("lk.md".into(), Document::new(selected.into()))],
                false,
            );
            press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
            press(&mut editor, KeyCode::Char('k'), KeyModifiers::CONTROL);
            let src = editor.tabs[0].document.source().to_owned();
            assert_eq!(src, expected_src);
            let mut codes = Vec::new();
            let mut texts = String::new();
            let mut saw_link = false;
            let tree =
                md_syntax::DocumentTree::from_str(&src, crate::markdown::md_syntax_options());
            for b in tree.root().walk() {
                if b.kind() == SyntaxKind::Paragraph
                    && let Some(inlines) = b.inlines()
                {
                    for inl in inlines.walk() {
                        match inl.kind() {
                            InlineNodeKind::Link { destination, .. } => {
                                assert_eq!(destination.as_ref(), "url");
                                saw_link = true;
                            }
                            InlineNodeKind::CodeSpan { value, .. } => {
                                codes.push(value.to_string());
                            }
                            InlineNodeKind::Text => texts.push_str(inl.range().slice(&src)),
                            InlineNodeKind::Escape { ch } => texts.push(*ch),
                            _ => {}
                        }
                    }
                }
            }
            assert!(saw_link, "expected parsed link in {src}");
            assert_eq!(codes, expected_code);
            assert_eq!(texts, expected_text);
        }
    }

    #[test]
    fn ctrl_k_rejects_multiblock_and_code_block_selections() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 3. Ctrl-K rejects multi-block and code-block selections instead of
        //    creating broken link syntax.
        for initial in [
            "first\n\nsecond",
            "- one\n- two",
            "```rust\nlet x = 1;\n```",
            "    `arr[i]`",
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("ml.md".into(), Document::new(initial.into()))],
                false,
            );
            press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
            press(&mut editor, KeyCode::Char('k'), KeyModifiers::CONTROL);
            assert_eq!(editor.tabs[0].document.source(), initial, "{initial:?}");
        }
    }

    #[test]
    fn ctrl_k_does_not_nest_links_inside_or_around_existing_link() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 1. Ctrl-K does not nest links inside or around an existing link.
        let linked = "[docs](target.md)";
        for (start, end) in [(1, 5), (0, linked.len()), (3, 3)] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("nl.md".into(), Document::new(linked.into()))],
                false,
            );
            editor.tabs[0].selection = Selection {
                anchor: start,
                cursor: end,
                drag_reveal: None,
            };
            press(&mut editor, KeyCode::Char('k'), KeyModifiers::CONTROL);
            assert_eq!(editor.tabs[0].document.source(), linked);
        }
    }

    #[test]
    fn ctrl_k_preserves_inline_and_reference_image_markup_in_labels() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 2. Ctrl-K preserves inline and reference image markup inside link
        //    labels.
        for (initial, end, expected_src) in [
            ("![alt](photo.png)", 17, "[![alt](photo.png)](url)"),
            (
                "see ![alt](photo.png) and a[0]",
                30,
                "[see ![alt](photo.png) and a\\[0\\]](url)",
            ),
            (
                "![alt][pic]\n\n[pic]: photo.png",
                11,
                "[![alt][pic]](url)\n\n[pic]: photo.png",
            ),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("imgk.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection {
                anchor: 0,
                cursor: end,
                drag_reveal: None,
            };
            press(&mut editor, KeyCode::Char('k'), KeyModifiers::CONTROL);
            let src = editor.tabs[0].document.source().to_owned();
            assert_eq!(src, expected_src, "{initial:?}");
            let mut saw_link = false;
            let mut saw_img = false;
            let tree =
                md_syntax::DocumentTree::from_str(&src, crate::markdown::md_syntax_options());
            for b in tree.root().walk() {
                if b.kind() == SyntaxKind::Paragraph
                    && let Some(inlines) = b.inlines()
                {
                    for inl in inlines.walk() {
                        match inl.kind() {
                            InlineNodeKind::Link { .. } => saw_link = true,
                            InlineNodeKind::Image { destination, .. } => {
                                assert_eq!(destination.as_ref(), "photo.png");
                                saw_img = true;
                            }
                            _ => {}
                        }
                    }
                }
            }
            assert!(saw_link && saw_img, "expected linked image in {src:?}");
        }
    }

    #[test]
    fn ctrl_k_inside_inline_code_expands_full_content_outside_ticks() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 3. Ctrl-K inside inline code expands full-content selection outside
        //    the backticks and ignores partial or collapsed cursor positions
        //    inside code spans.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("ck1.md".into(), Document::new("`abc`".into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 1,
            cursor: 4,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('k'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "[`abc`](url)");

        for (start, end) in [(1, 3), (2, 2)] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("ck2.md".into(), Document::new("`abc`".into()))],
                false,
            );
            editor.tabs[0].selection = Selection {
                anchor: start,
                cursor: end,
                drag_reveal: None,
            };
            press(&mut editor, KeyCode::Char('k'), KeyModifiers::CONTROL);
            assert_eq!(editor.tabs[0].document.source(), "`abc`");
        }
    }

    #[test]
    fn ctrl_k_preserves_preceding_bang_and_prefixes() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 4. Ctrl-K preserves preceding `!` (without turning the link into an
        //    image) and preceding literal `\`.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("bang.md".into(), Document::new("!hello".into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 1,
            cursor: 6,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('k'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "\\![hello](url)");
        let src = editor.tabs[0].document.source().to_owned();
        let mut saw_link = false;
        let mut saw_img = false;
        let tree = md_syntax::DocumentTree::from_str(&src, crate::markdown::md_syntax_options());
        for b in tree.root().walk() {
            if b.kind() == SyntaxKind::Paragraph
                && let Some(inlines) = b.inlines()
            {
                for inl in inlines.walk() {
                    match inl.kind() {
                        InlineNodeKind::Link { .. } => saw_link = true,
                        InlineNodeKind::Image { .. } => saw_img = true,
                        _ => {}
                    }
                }
            }
        }
        assert!(saw_link && !saw_img, "unexpected parse of {src:?}");

        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("sl.md".into(), Document::new("\\hello".into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 1,
            cursor: 6,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('k'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "\\\\[hello](url)");
    }

    #[test]
    fn ctrl_k_inside_reference_image_label_protects_image_syntax() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 2. Ctrl-K inside a reference-image label expands full alt selections
        //    to wrap the whole image (preserving its reference target) and
        //    ignores partial or collapsed-cursor selections inside the image.
        for (initial, start, end, expected) in [
            (
                "![alt]\n\n[alt]: photo.png",
                2,
                5,
                "[![alt]](url)\n\n[alt]: photo.png",
            ),
            (
                "![alt][]\n\n[alt]: photo.png",
                2,
                5,
                "[![alt][]](url)\n\n[alt]: photo.png",
            ),
            (
                "![alt][pic]\n\n[pic]: photo.png",
                2,
                5,
                "[![alt][pic]](url)\n\n[pic]: photo.png",
            ),
            ("![alt](photo.png)", 2, 5, "[![alt](photo.png)](url)"),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("ri.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection {
                anchor: start,
                cursor: end,
                drag_reveal: None,
            };
            press(&mut editor, KeyCode::Char('k'), KeyModifiers::CONTROL);
            let src = editor.tabs[0].document.source().to_owned();
            assert_eq!(src, expected, "{initial:?}");
            let mut saw_link = false;
            let mut saw_image = false;
            let tree =
                md_syntax::DocumentTree::from_str(&src, crate::markdown::md_syntax_options());
            for b in tree.root().walk() {
                if b.kind() == SyntaxKind::Paragraph
                    && let Some(inlines) = b.inlines()
                {
                    for inl in inlines.walk() {
                        match inl.kind() {
                            InlineNodeKind::Link { destination, .. }
                                if destination.as_ref() == "url" =>
                            {
                                saw_link = true;
                            }
                            InlineNodeKind::Image { destination, .. }
                                if destination.as_ref() == "photo.png" =>
                            {
                                saw_image = true;
                            }
                            _ => {}
                        }
                    }
                }
            }
            assert!(saw_link && saw_image, "expected linked image in {src:?}");
        }

        let ref_img = "![alt]\n\n[alt]: photo.png";
        for (start, end) in [(2, 4), (3, 3)] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("ri_noop.md".into(), Document::new(ref_img.into()))],
                false,
            );
            editor.tabs[0].selection = Selection {
                anchor: start,
                cursor: end,
                drag_reveal: None,
            };
            press(&mut editor, KeyCode::Char('k'), KeyModifiers::CONTROL);
            assert_eq!(
                editor.tabs[0].document.source(),
                ref_img,
                "range={start}..{end}"
            );
        }
    }

    #[test]
    fn ctrl_k_guards_collapsed_carets_and_partial_selections_on_delims() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 2. Ctrl-K guards both collapsed carets and partial selections against
        //    splitting emphasis or strikethrough delimiters, while still
        //    allowing inner content or full-span selections.
        for (initial, start, end) in [
            ("**word**", 1, 1),
            ("**word**", 7, 7),
            ("**word**", 1, 3),
            ("**word**", 5, 7),
            ("~~word~~", 1, 1),
            ("~~word~~", 1, 3),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("ld.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection {
                anchor: start,
                cursor: end,
                drag_reveal: None,
            };
            press(&mut editor, KeyCode::Char('k'), KeyModifiers::CONTROL);
            assert_eq!(
                editor.tabs[0].document.source(),
                initial,
                "{initial:?} {start}..{end}"
            );
        }
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "ld_ok.md".into(),
                Document::new("**word**".into()),
            )],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 2,
            cursor: 6,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('k'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "**[word](url)**");
    }

    #[test]
    fn ctrl_k_extended_delims_bare_urls_and_frontmatter_guards() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 1. Partial overlap on extended delimiters (`==word==`) or an angle
        //    autolink is rejected.
        for (initial, start, end) in [
            ("==word==", 1, 5),
            ("++word++", 1, 5),
            ("2^10^", 1, 3),
            ("<https://example.com/docs>", 0, 12),
            ("<https://example.com/docs>", 8, 19),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new(
                    "ext_noop.md".into(),
                    Document::new(initial.into()),
                )],
                false,
            );
            editor.tabs[0].selection = Selection {
                anchor: start,
                cursor: end,
                drag_reveal: None,
            };
            press(&mut editor, KeyCode::Char('k'), KeyModifiers::CONTROL);
            assert_eq!(
                editor.tabs[0].document.source(),
                initial,
                "{initial:?} {start}..{end}"
            );
        }

        // 2. Selecting a URL converts it to a Markdown link destination.
        for (bare, expected) in [
            ("https://example.com/docs", "[](https://example.com/docs)"),
            ("mailto:foo@example.com", "[](mailto:foo@example.com)"),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("bare_ok.md".into(), Document::new(bare.into()))],
                false,
            );
            editor.tabs[0].selection = Selection {
                anchor: 0,
                cursor: bare.len(),
                drag_reveal: None,
            };
            press(&mut editor, KeyCode::Char('k'), KeyModifiers::CONTROL);
            assert_eq!(editor.tabs[0].document.source(), expected, "{bare:?}");
        }

        // 3. Unwrapping formatting at offset 0 (single-block or multi-block)
        //    never accidentally creates YAML or TOML frontmatter.
        for (initial, start, end, key) in [
            ("**---**\ntitle: hi\n---", 2, 5, 'b'),
            ("`+++`\ntitle = 'hi'\n+++", 1, 4, 'e'),
            ("# ---\ntitle: hi\n---", 3, 3, '1'),
            (
                "**+++**\n\n**title = 'hi'**\n\n**+++**",
                0,
                "**+++**\n\n**title = 'hi'**\n\n**+++**".len(),
                'b',
            ),
            (
                "`+++`\n\n`title = 'hi'`\n\n`+++`",
                0,
                "`+++`\n\n`title = 'hi'`\n\n`+++`".len(),
                'e',
            ),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new(
                    "fm_guard.md".into(),
                    Document::new(initial.into()),
                )],
                false,
            );
            editor.tabs[0].selection = Selection {
                anchor: start,
                cursor: end,
                drag_reveal: None,
            };
            press(&mut editor, KeyCode::Char(key), KeyModifiers::CONTROL);
            let after = editor.tabs[0].document.source();
            assert_eq!(
                crate::markdown::frontmatter_end(after),
                0,
                "edit created frontmatter from {initial:?} -> {after:?}"
            );
        }

        // 4. Indented container padding before nested fenced code blocks stays
        //    protected from cursor-only formatting shortcuts.
        let nested_fence = "- item\n\n  ~~~rs\n  code\n  ~~~";
        let fence_line_start = nested_fence.find("  ~~~rs").unwrap();
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("nf.md".into(), Document::new(nested_fence.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(fence_line_start);
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), nested_fence);

        // 5. Unwrapping a closing fence line when line 0 is already `---` is
        //    still caught without copying the whole doc for ordinary edits.
        let closing_guard = "---\ntitle: hi\n**---**";
        let close_start = closing_guard.find("**---**").unwrap() + 2;
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "cg.md".into(),
                Document::new(closing_guard.into()),
            )],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: close_start,
            cursor: close_start + 3,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(
            crate::markdown::frontmatter_end(editor.tabs[0].document.source()),
            0
        );

        // 6. URL selections with embedded line breaks are wrapped in angle
        //    brackets when normalized to spaces.
        let split_url = "https://\nexample.com";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("su.md".into(), Document::new(split_url.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 0,
            cursor: split_url.len(),
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('k'), KeyModifiers::CONTROL);
        assert_eq!(
            editor.tabs[0].document.source(),
            "[](<https:// example.com>)"
        );

        // 7. Filling a blank line 1 after `---` does not activate an existing
        //    closing YAML frontmatter fence.
        let blank_l1 = "---\r\rHello\r---\rBody";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("bl1.md".into(), Document::new(blank_l1.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(4);
        press(&mut editor, KeyCode::Char('k'), KeyModifiers::CONTROL);
        assert_eq!(
            crate::markdown::frontmatter_end(editor.tabs[0].document.source()),
            0
        );

        // 8. Footnote definitions are supplied to local edit validation so
        //    formatting text immediately before `[^1]` succeeds.
        let url_fn = "https://foo.com[^1]\n\n[^1]: A note.";
        for (key, expected_prefix) in [
            ('b', "**https://foo.com**[^1]"),
            ('i', "*https://foo.com*[^1]"),
            ('e', "`https://foo.com`[^1]"),
            ('k', "[](https://foo.com)[^1]"),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("ufn.md".into(), Document::new(url_fn.into()))],
                false,
            );
            editor.tabs[0].selection = Selection {
                anchor: 0,
                cursor: "https://foo.com".len(),
                drag_reveal: None,
            };
            press(&mut editor, KeyCode::Char(key), KeyModifiers::CONTROL);
            assert!(
                editor.tabs[0]
                    .document
                    .source()
                    .starts_with(expected_prefix),
                "Ctrl-{key} failed before footnote: {:?}",
                editor.tabs[0].document.source()
            );
        }

        // 9. Unwrapping bold ending in `\\` immediately before a table cell
        //    pipe preserves both the two-column table and the rendered `\`.
        let tbl_bs = "A|B\n-|-\n**x\\\\**|ok";
        let bs_s = tbl_bs.find("x\\\\").unwrap();
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("tbs.md".into(), Document::new(tbl_bs.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: bs_s,
            cursor: bs_s + 3,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        let after_tbs = editor.tabs[0].document.source().to_owned();
        assert_eq!(after_tbs, "A|B\n-|-\nx&#92;|ok");
        let page = crate::layout::test_layout(&after_tbs, 0, 80, 10, false);
        let borders = page.rows[2].glyphs.iter().filter(|g| g.text == "┃").count();
        assert_eq!(borders, 1);
        let tbs_tree =
            md_syntax::DocumentTree::from_str(&after_tbs, crate::markdown::md_syntax_options());
        let mut tbs_cells = 0usize;
        for b in tbs_tree.root().walk() {
            if b.kind() == SyntaxKind::Table
                && let Some(row) = b.child(1)
                && let Some(info) = row.table_row_info()
            {
                tbs_cells = info.cell_count;
            }
        }
        assert_eq!(tbs_cells, 2);

        // 10. Selecting a URL containing a GFM table escaped pipe (`\|`) inside
        //     a table cell unescapes `\|` before encoding `|` as `&#124;` so
        //     the resulting link destination has a literal `|` without an extra
        //     backslash.
        let tbl_url = "| url | next |\n| --- | --- |\n| https://example.com/a\\|b | ok |";
        let url_start = tbl_url.find("https://").unwrap();
        let url_len = "https://example.com/a\\|b".len();
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("turl.md".into(), Document::new(tbl_url.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: url_start,
            cursor: url_start + url_len,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('k'), KeyModifiers::CONTROL);
        let after_turl = editor.tabs[0].document.source().to_owned();
        assert_eq!(
            after_turl,
            "| url | next |\n| --- | --- |\n| [](https://example.com/a&#124;b) | ok |"
        );
        let with_label = after_turl.replace("[]", "[go]");
        let md = crate::markdown::parse(&with_label, &mut Default::default()).formats(
            &with_label,
            0..with_label.len(),
            0,
            None,
        );
        assert_eq!(md.links.len(), 1);
        assert_eq!(
            md.links[0].target,
            Target::Url("https://example.com/a|b".into())
        );
    }
}
