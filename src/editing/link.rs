use super::EditOp;
use super::doc::ParsedDoc;
use super::doc::SpanIndex;
use super::doc::crosses_inline_span;
use super::doc::cursor_in_parsed_delimiter;
use super::doc::in_frontmatter;
use super::doc::is_escaped_at;
use super::doc::needs_leading_backslash_escape;
use super::doc::noop_edit;
use super::doc::overlaps_atomic_interior;
use super::doc::overlaps_code_interior;
use super::doc::overlaps_inline_delimiter;
use super::doc::surrounding_code_span;
use crate::markdown;
use crate::markdown::frontmatter_end;
use crate::selection::Selection;

pub fn insert_link(
    source: &str,
    selection: Selection,
) -> EditOp {
    let range = selection.range();
    let body_start = frontmatter_end(source);
    if range.is_empty() {
        let start = range.start;
        if in_frontmatter(source, body_start, start) {
            return noop_edit(&range);
        }
        let parsed = ParsedDoc::parse(source, body_start, &(start..start));
        let start_probe = start..start;
        if parsed
            .excluded_blocks
            .any_overlapping(&start_probe, true, |_| true)
            || is_escaped_at(source, start)
            || cursor_in_parsed_delimiter(start, source, &parsed)
            || parsed
                .links
                .any_overlapping(&start_probe, true, |l| l.start < start && start < l.end)
            || parsed.images.any_overlapping(&start_probe, true, |img| {
                img.start < start && start < img.end
            })
            || parsed
                .code
                .any_overlapping(&start_probe, true, |c| c.start < start && start < c.end)
            || parsed
                .atomic_inlines
                .any_overlapping(&start_probe, true, |a| a.start < start && start < a.end)
        {
            return noop_edit(&range);
        }
        let (edit_start, prefix) = link_boundary_prefix(source, start);
        let link_origin = edit_start + prefix.len();
        return EditOp {
            range: edit_start..start,
            replacement: format!("{prefix}[text](url)"),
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
    let parsed = ParsedDoc::parse(source, body_start, &clipped);
    // Links cannot span multiple Markdown blocks (such as paragraphs separated
    // by a blank line), wrap fenced/indented code blocks, or nest inside or
    // around another link.
    if parsed.blocks.len() != 1 {
        return noop_edit(&range);
    }
    let mut target = parsed.blocks[0].clone();
    // If the selection is the full alt label of an enclosing image (such as
    // `alt` in `![alt]` or `![alt](photo.png)`), expand to wrap the entire
    // image so its reference key and image markup stay intact.
    if let Some(img_outer) = parsed.image_for_label(&target) {
        target = img_outer.clone();
    }
    // If the selection is the full inner content of a code span, expand to
    // wrap the entire code span rather than injecting link syntax inside ticks.
    if let Some((code_outer, _)) = surrounding_code_span(source, &target, &parsed.code) {
        target = code_outer;
    } else if overlaps_code_interior(&target, &parsed.code) {
        return noop_edit(&range);
    }
    if parsed.links.any_overlapping(&target, false, |_| true)
        || parsed.images.any_overlapping(&target, false, |img| {
            !(target.start <= img.start && img.end <= target.end)
        })
        || overlaps_inline_delimiter(&target, source, &parsed)
        || overlaps_atomic_interior(&target, &parsed.atomic_inlines)
        || crosses_inline_span(&target, &parsed.inlines)
    {
        return noop_edit(&range);
    }
    let (edit_start, prefix) = link_boundary_prefix(source, target.start);
    let link_origin = edit_start + prefix.len();
    let selected = &source[target.clone()];
    let is_url = selected.starts_with("http://")
        || selected.starts_with("https://")
        || selected.starts_with("mailto:");
    if is_url {
        let dest = escape_link_destination(selected);
        return EditOp {
            range: edit_start..target.end,
            replacement: format!("{prefix}[]({dest})"),
            selection: Selection::at(link_origin + 1),
            deltas: None,
        };
    }
    let label = escape_link_label(selected, &parsed.images, target.start);
    let url_start = link_origin + 1 + label.len() + 2;
    EditOp {
        range: edit_start..target.end,
        replacement: format!("{prefix}[{label}](url)"),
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

fn escape_link_destination(dest: &str) -> String {
    let has_ws_or_ctrl = dest.chars().any(|c| c.is_whitespace() || c.is_control());
    if has_ws_or_ctrl {
        let mut out = String::with_capacity(dest.len() + 4);
        out.push('<');
        for ch in dest.chars() {
            match ch {
                '\r' | '\n' => out.push(' '),
                '\\' | '<' | '>' => {
                    out.push('\\');
                    out.push(ch);
                }
                _ => out.push(ch),
            }
        }
        out.push('>');
        return out;
    }
    let mut out = String::with_capacity(dest.len() + 2);
    for ch in dest.chars() {
        match ch {
            '\\' | '(' | ')' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

fn escape_link_label(
    label: &str,
    parsed_images: &SpanIndex,
    label_offset: usize,
) -> String {
    use pulldown_cmark::Event;
    use pulldown_cmark::LinkType;
    use pulldown_cmark::Options;
    use pulldown_cmark::Parser;
    use pulldown_cmark::Tag;

    // Prefix with a dummy letter so `label` is always parsed in inline context
    // (never as an indented code block, heading, list, or blockquote). Code
    // spans, images, autolinks, and inline HTML take precedence over or belong
    // inside link labels in CommonMark, so preserve their brackets intact.
    let probe = format!("x{label}");
    let opts = Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TABLES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_MATH;
    let mut protected = vec![false; label.len()];
    let label_span = label_offset..label_offset + label.len();
    for img in parsed_images.overlapping(&label_span, false) {
        if label_span.start <= img.start && img.end <= label_span.end {
            for flag in &mut protected[img.start - label_offset..img.end - label_offset] {
                *flag = true;
            }
        }
    }
    for (event, range) in Parser::new_ext(&probe, opts).into_offset_iter() {
        let is_protected = matches!(
            event,
            Event::Code(_)
                | Event::InlineHtml(_)
                | Event::InlineMath(_)
                | Event::DisplayMath(_)
                | Event::Start(Tag::Image { .. })
                | Event::Start(Tag::Link {
                    link_type: LinkType::Autolink | LinkType::Email,
                    ..
                })
        );
        if is_protected && range.start >= 1 {
            let start = (range.start - 1).min(label.len());
            let raw_end = (range.end - 1).min(label.len());
            let end = if let Event::Start(Tag::Image { link_type, .. }) = event {
                markdown::collapsed_ref_end(label, raw_end, link_type)
            } else {
                raw_end
            };
            for flag in &mut protected[start..end] {
                *flag = true;
            }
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

    use crossterm::event::KeyCode;
    use crossterm::event::KeyModifiers;

    use crate::document::Document;
    use crate::markdown::Target;
    use crate::selection::Selection;
    use crate::tabs::Tab;

    #[test]
    fn ctrl_k_escapes_special_characters_in_urls_and_labels() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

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
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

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
            for ev in pulldown_cmark::Parser::new(&src) {
                match ev {
                    pulldown_cmark::Event::Start(pulldown_cmark::Tag::Link {
                        dest_url, ..
                    }) => {
                        assert_eq!(&*dest_url, "url");
                        saw_link = true;
                    }
                    pulldown_cmark::Event::Code(c) => codes.push(c.into_string()),
                    pulldown_cmark::Event::Text(t) => texts.push_str(&t),
                    _ => {}
                }
            }
            assert!(saw_link, "expected parsed link in {src}");
            assert_eq!(codes, expected_code);
            assert_eq!(texts, expected_text);
        }
    }

    #[test]
    fn ctrl_k_rejects_multiblock_and_code_block_selections() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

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
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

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
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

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
            for ev in pulldown_cmark::Parser::new(&src) {
                match ev {
                    pulldown_cmark::Event::Start(pulldown_cmark::Tag::Link { .. }) => {
                        saw_link = true
                    }
                    pulldown_cmark::Event::Start(pulldown_cmark::Tag::Image {
                        dest_url, ..
                    }) => {
                        assert_eq!(&*dest_url, "photo.png");
                        saw_img = true;
                    }
                    _ => {}
                }
            }
            assert!(saw_link && saw_img, "expected linked image in {src:?}");
        }
    }

    #[test]
    fn ctrl_k_inside_inline_code_expands_full_content_outside_ticks() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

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
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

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
        for ev in pulldown_cmark::Parser::new(&src) {
            match ev {
                pulldown_cmark::Event::Start(pulldown_cmark::Tag::Link { .. }) => saw_link = true,
                pulldown_cmark::Event::Start(pulldown_cmark::Tag::Image { .. }) => saw_img = true,
                _ => {}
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
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;
        use pulldown_cmark::Event as MdEvent;
        use pulldown_cmark::Options;
        use pulldown_cmark::Parser;
        use pulldown_cmark::Tag;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };
        let opts = Options::ENABLE_STRIKETHROUGH
            | Options::ENABLE_TABLES
            | Options::ENABLE_TASKLISTS
            | Options::ENABLE_FOOTNOTES
            | Options::ENABLE_GFM;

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
            for ev in Parser::new_ext(&src, opts) {
                match ev {
                    MdEvent::Start(Tag::Link { dest_url, .. }) if &*dest_url == "url" => {
                        saw_link = true;
                    }
                    MdEvent::Start(Tag::Image { dest_url, .. }) if &*dest_url == "photo.png" => {
                        saw_image = true;
                    }
                    _ => {}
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
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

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
}
