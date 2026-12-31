use md_syntax::AlertKind;
use md_syntax::Alignment;
use md_syntax::Block;
use md_syntax::BlockKind;
use md_syntax::CodeBlockKind;
use md_syntax::DocumentTree;
use md_syntax::FrontmatterKind;
use md_syntax::HeadingLevel;
use md_syntax::HeadingStyle;
use md_syntax::HtmlBlockKind;
use md_syntax::Inline;
use md_syntax::InlineKind;
use md_syntax::LabelKey;
use md_syntax::LinkKind;
use md_syntax::ListKind;
use md_syntax::Options;
use md_syntax::TaskState;
use md_syntax::heading_anchor;
use md_syntax::parse;
use md_syntax::plain_text;
use md_syntax::walk_blocks;
use md_syntax::walk_inlines;

fn paragraph_inlines(block: &Block) -> &[Inline] {
    match &block.kind {
        BlockKind::Paragraph { inlines, .. } => inlines,
        other => panic!("expected paragraph, got {other:?}"),
    }
}

#[test]
fn commonmark_blocks_headings_rules_code_and_html() {
    let src = "\
# ATX One ##
## Escaped \\##
####### Not a heading

Setext H1
=========

Line one
Line two
---

[ref]: /url
---

***
- - -

    indented
\tcode

```rust title=\"demo\"
fn main() {}
```

~~~
inner ```
~~~

<!-- comment
still comment -->

<div>
block html
</div>

<span>inline tag</span>
";
    let tree = parse(src, Options::commonmark());
    assert_eq!(
        DocumentTree::from_str(src, Options::commonmark()).to_syntax_tree(),
        tree
    );
    assert_eq!(tree.blocks.len(), 15);

    match &tree.blocks[0].kind {
        BlockKind::Heading {
            level,
            style,
            closing_marker,
            inlines,
            ..
        } => {
            assert_eq!(*level, HeadingLevel::H1);
            assert_eq!(*style, HeadingStyle::Atx);
            assert!(closing_marker.is_some());
            assert_eq!(plain_text(src, inlines), "ATX One");
        }
        other => panic!("expected ATX H1, got {other:?}"),
    }

    match &tree.blocks[1].kind {
        BlockKind::Heading {
            level,
            closing_marker,
            inlines,
            ..
        } => {
            assert_eq!(*level, HeadingLevel::H2);
            assert!(closing_marker.is_none());
            assert_eq!(plain_text(src, inlines), "Escaped ##");
        }
        other => panic!("expected ATX H2, got {other:?}"),
    }

    assert!(matches!(tree.blocks[2].kind, BlockKind::Paragraph { .. }));

    match &tree.blocks[3].kind {
        BlockKind::Heading {
            level,
            style,
            inlines,
            ..
        } => {
            assert_eq!(*level, HeadingLevel::H1);
            assert_eq!(*style, HeadingStyle::Setext);
            assert_eq!(plain_text(src, inlines), "Setext H1");
        }
        other => panic!("expected Setext H1, got {other:?}"),
    }

    match &tree.blocks[4].kind {
        BlockKind::Heading {
            level,
            style,
            inlines,
            ..
        } => {
            assert_eq!(*level, HeadingLevel::H2);
            assert_eq!(*style, HeadingStyle::Setext);
            assert_eq!(plain_text(src, inlines), "Line one Line two");
        }
        other => panic!("expected Setext H2, got {other:?}"),
    }

    // A link reference definition before `---` becomes a definition plus a
    // thematic break rather than a Setext heading (CommonMark 4.3).
    assert!(matches!(tree.blocks[5].kind, BlockKind::LinkDefinition(_)));
    assert!(matches!(
        tree.blocks[6].kind,
        BlockKind::ThematicBreak { .. }
    ));
    assert!(matches!(
        tree.blocks[7].kind,
        BlockKind::ThematicBreak { .. }
    ));
    assert!(matches!(
        tree.blocks[8].kind,
        BlockKind::ThematicBreak { .. }
    ));

    match &tree.blocks[9].kind {
        BlockKind::CodeBlock {
            kind: CodeBlockKind::Indented,
            lines,
        } => {
            assert_eq!(lines.len(), 2);
            assert_eq!(lines.get(0).unwrap().range.slice(src), "indented\n");
            assert_eq!(lines.get(1).unwrap().range.slice(src), "code\n");
        }
        other => panic!("expected indented code block, got {other:?}"),
    }

    match &tree.blocks[10].kind {
        BlockKind::CodeBlock {
            kind:
                CodeBlockKind::Fenced {
                    fence_char,
                    fence_len,
                    language,
                    info,
                    close_fence,
                    ..
                },
            lines,
        } => {
            assert_eq!(*fence_char, b'`');
            assert_eq!(*fence_len, 3);
            assert_eq!(language.as_deref(), Some("rust"));
            assert_eq!(info, "rust title=\"demo\"");
            assert!(close_fence.is_some());
            assert_eq!(lines.len(), 1);
            assert_eq!(lines.get(0).unwrap().range.slice(src), "fn main() {}\n");
        }
        other => panic!("expected backtick fenced code, got {other:?}"),
    }

    match &tree.blocks[11].kind {
        BlockKind::CodeBlock {
            kind: CodeBlockKind::Fenced { fence_char, .. },
            lines,
        } => {
            assert_eq!(*fence_char, b'~');
            assert_eq!(lines.get(0).unwrap().range.slice(src), "inner ```\n");
        }
        other => panic!("expected tilde fenced code, got {other:?}"),
    }

    assert!(matches!(
        tree.blocks[12].kind,
        BlockKind::HtmlBlock {
            kind: HtmlBlockKind::Comment,
            ..
        }
    ));
    assert!(matches!(
        tree.blocks[13].kind,
        BlockKind::HtmlBlock {
            kind: HtmlBlockKind::BlockTag,
            ..
        }
    ));
    assert!(matches!(tree.blocks[14].kind, BlockKind::Paragraph { .. }));

    // HTML type 7 cannot interrupt a paragraph even when the exact same
    // standalone tag line opens a type 7 block at block start.
    let no_interrupt = "para\n<span>\nline\n</span>\n";
    let no_int_tree = parse(no_interrupt, Options::commonmark());
    assert_eq!(no_int_tree.blocks.len(), 1);
    assert!(matches!(
        no_int_tree.blocks[0].kind,
        BlockKind::Paragraph { .. }
    ));

    // Standalone type 7 HTML block IS recognized at block start.
    let type7 = "<span>\nline\n</span>\n";
    let type7_tree = parse(type7, Options::commonmark());
    assert!(matches!(
        type7_tree.blocks[0].kind,
        BlockKind::HtmlBlock {
            kind: HtmlBlockKind::CompleteTag,
            ..
        }
    ));
}

#[test]
fn commonmark_containers_lists_and_tightness() {
    // Tight vs loose lists, marker/delimiter splitting, and ordered start.
    let src = "\
- one
- two
* three

3) alpha

4) beta

- first

  [def]: /ignored-for-tightness
- second

> quoted
lazy continuation
";
    let tree = parse(src, Options::commonmark());
    assert_eq!(tree.blocks.len(), 5);

    match &tree.blocks[0].kind {
        BlockKind::List {
            kind, tight, items, ..
        } => {
            assert_eq!(*kind, ListKind::Bullet { marker: b'-' });
            assert!(*tight);
            assert_eq!(items.len(), 2);
        }
        other => panic!("expected tight '-' list, got {other:?}"),
    }

    match &tree.blocks[1].kind {
        BlockKind::List {
            kind, tight, items, ..
        } => {
            assert_eq!(*kind, ListKind::Bullet { marker: b'*' });
            assert!(*tight);
            assert_eq!(items.len(), 1);
        }
        other => panic!("expected tight '*' list, got {other:?}"),
    }

    match &tree.blocks[2].kind {
        BlockKind::List {
            kind, tight, items, ..
        } => {
            assert_eq!(
                *kind,
                ListKind::Ordered {
                    start: 3,
                    delimiter: b')',
                }
            );
            assert!(!*tight);
            assert_eq!(items.len(), 2);
        }
        other => panic!("expected loose ordered list starting at 3, got {other:?}"),
    }

    // CommonMark example 317: blank line followed by a link definition still
    // makes the list loose.
    match &tree.blocks[3].kind {
        BlockKind::List { tight, items, .. } => {
            assert!(!*tight);
            assert_eq!(items.len(), 2);
        }
        other => panic!("expected loose CM 317 list, got {other:?}"),
    }

    match &tree.blocks[4].kind {
        BlockKind::BlockQuote {
            alert, children, ..
        } => {
            assert!(alert.is_none());
            assert_eq!(children.len(), 1);
            assert_eq!(
                plain_text(src, paragraph_inlines(&children[0])),
                "quoted lazy continuation"
            );
        }
        other => panic!("expected blockquote, got {other:?}"),
    }

    // Empty list item cannot span a blank line (CommonMark 5.2).
    let empty_item = "-\n\n  foo\n";
    let empty_tree = parse(empty_item, Options::commonmark());
    assert_eq!(empty_tree.blocks.len(), 2);
    assert!(matches!(empty_tree.blocks[0].kind, BlockKind::List { .. }));
    assert!(matches!(
        empty_tree.blocks[1].kind,
        BlockKind::Paragraph { .. }
    ));

    // Non-1 ordered list items cannot interrupt paragraphs.
    let no_int = "hello\n2. world\n";
    let no_int_tree = parse(no_int, Options::commonmark());
    assert_eq!(no_int_tree.blocks.len(), 1);
    assert!(matches!(
        no_int_tree.blocks[0].kind,
        BlockKind::Paragraph { .. }
    ));
}

#[test]
fn commonmark_inlines_flanking_mod3_links_code_entities_and_breaks() {
    let src = "\
*em* **strong** ***both*** foo_bar_baz foo*bar*baz `` `code` `` &amp; &#65; &#x42; \
               \\*lit\\*
[inline](https://example.com \"hi\") ![alt][img] [short] <https://a.test> <u@b.test> <b>raw</b>  \
               \nnext\\\nend

[IMG]: /pic.png 'pic title'
[short]: /first
[short]: /second-ignored
";
    let tree = parse(src, Options::commonmark());
    assert_eq!(tree.blocks.len(), 4);

    // First link definition wins, with case-folded label matching.
    assert_eq!(
        tree.link_defs
            .get(&LabelKey::new("short"))
            .map(|d| d.destination.as_ref()),
        Some("/first")
    );
    assert_eq!(
        tree.link_defs
            .get(&LabelKey::new("img"))
            .and_then(|d| d.title.as_deref()),
        Some("pic title")
    );

    let inlines = paragraph_inlines(&tree.blocks[0]);
    assert!(
        inlines
            .iter()
            .any(|i| matches!(i.kind, InlineKind::Emphasis { marker: b'*', .. }))
    );
    assert!(
        inlines
            .iter()
            .any(|i| matches!(i.kind, InlineKind::Strong { marker: b'*', .. }))
    );
    assert!(inlines.iter().any(|i| matches!(
        &i.kind,
        InlineKind::CodeSpan { ticks: 2, value, .. } if value == "`code`"
    )));
    assert!(
        inlines
            .iter()
            .any(|i| matches!(&i.kind, InlineKind::Entity { decoded } if decoded == "&"))
    );
    assert!(
        inlines
            .iter()
            .any(|i| matches!(&i.kind, InlineKind::Entity { decoded } if decoded == "A"))
    );
    assert!(
        inlines
            .iter()
            .any(|i| matches!(&i.kind, InlineKind::Entity { decoded } if decoded == "B"))
    );
    assert!(
        inlines
            .iter()
            .any(|i| matches!(i.kind, InlineKind::Escape { ch: '*' }))
    );
    assert!(inlines.iter().any(|i| matches!(
        &i.kind,
        InlineKind::Link {
            kind: LinkKind::Inline,
            destination,
            title,
            ..
        } if destination.as_ref() == "https://example.com" && title.as_deref() == Some("hi")
    )));
    assert!(inlines.iter().any(|i| matches!(
        &i.kind,
        InlineKind::Image {
            kind: LinkKind::FullReference,
            destination,
            ..
        } if destination.as_ref() == "/pic.png"
    )));
    assert!(inlines.iter().any(|i| matches!(
        &i.kind,
        InlineKind::Link {
            kind: LinkKind::ShortcutReference,
            destination,
            ..
        } if destination.as_ref() == "/first"
    )));
    assert!(inlines.iter().any(|i| matches!(
        &i.kind,
        InlineKind::Link {
            kind: LinkKind::Autolink,
            destination,
            ..
        } if destination.as_ref() == "https://a.test"
    )));
    assert!(inlines.iter().any(|i| matches!(
        &i.kind,
        InlineKind::Link {
            kind: LinkKind::EmailAutolink,
            destination,
            ..
        } if destination.as_ref() == "mailto:u@b.test"
    )));
    assert!(
        inlines
            .iter()
            .any(|i| matches!(i.kind, InlineKind::InlineHtml))
    );
    assert!(
        inlines
            .iter()
            .any(|i| matches!(i.kind, InlineKind::HardBreak { backslash: false }))
    );
    assert!(
        inlines
            .iter()
            .any(|i| matches!(i.kind, InlineKind::HardBreak { backslash: true }))
    );

    // Intraword underscores do not emphasize; intraword asterisks do.
    let txt = plain_text(src, inlines);
    assert!(txt.contains("foo_bar_baz"));
    assert!(txt.contains("foobarbaz"));

    // CommonMark Rule of 3: when either delimiter can both open and close, a
    // match is disallowed if the sum of delimiter run lengths is a multiple of
    // 3 and neither run length is itself a multiple of 3 (2 + 1 = 3).
    let mod3_src = "foo**bar*baz";
    let mod3 = parse(mod3_src, Options::commonmark());
    let mod3_inlines = paragraph_inlines(&mod3.blocks[0]);
    let mut saw_emph_or_strong = false;
    walk_inlines(mod3_inlines, |inl| {
        if matches!(
            inl.kind,
            InlineKind::Emphasis { .. } | InlineKind::Strong { .. }
        ) {
            saw_emph_or_strong = true;
        }
    });
    assert!(
        !saw_emph_or_strong,
        "mod-3 rule should block `**` (len 2) and `*` (len 1) from matching"
    );
    assert_eq!(plain_text(mod3_src, mod3_inlines), mod3_src);

    // Link inside link is disallowed; image inside link is allowed.
    let nested_link = parse("[outer [inner](/in)](/out)", Options::commonmark());
    let nl_inlines = paragraph_inlines(&nested_link.blocks[0]);
    let mut link_dests = Vec::new();
    walk_inlines(nl_inlines, |inl| {
        if let InlineKind::Link { destination, .. } = &inl.kind {
            link_dests.push(destination.as_ref().to_string());
        }
    });
    assert_eq!(link_dests, vec!["/in"]);

    let img_in_link = parse("[![alt](/img.png)](/out)", Options::commonmark());
    let il_inlines = paragraph_inlines(&img_in_link.blocks[0]);
    assert!(matches!(
        &il_inlines[0].kind,
        InlineKind::Link { children, destination, .. }
            if destination.as_ref() == "/out"
            && matches!(children.first().map(|c| &c.kind), Some(InlineKind::Image { .. }))
    ));

    // NUL byte replacement per CommonMark 2.3.
    let nul = parse("a\0b &#0;", Options::commonmark());
    assert_eq!(
        plain_text("a\0b &#0;", paragraph_inlines(&nul.blocks[0])),
        "a\u{FFFD}b \u{FFFD}"
    );
}

#[test]
fn gfm_extensions_and_profile_gating() {
    let src = "\
| Left | Center | Right | None |
| :--- | :----: | ----: | ---- |
| a\\|b | `c\\|d` | \
               1 |
| x    | y      | z     | w    | extra |

- [ ] todo
- [x] done

~single~ ~~double~~ https://example.com/a(b). \
               www.rust-lang.org ftp://files.example.org/pub user@example.com

> [!WARNING]
> Be careful.

Text with [^fn1] and [^missing].

[^fn1]: Footnote body.
";

    // Strict CommonMark disables all GFM extensions.
    let cm = parse(src, Options::commonmark());
    assert!(
        !cm.blocks
            .iter()
            .any(|b| matches!(b.kind, BlockKind::Table { .. }))
    );
    assert!(
        !cm.blocks
            .iter()
            .any(|b| matches!(b.kind, BlockKind::FootnoteDefinition { .. }))
    );
    assert!(cm.footnote_defs.is_empty());
    let mut saw_gfm_inline = false;
    walk_blocks(&cm.blocks, |b| {
        if let BlockKind::BlockQuote { alert, .. } = &b.kind
            && alert.is_some()
        {
            saw_gfm_inline = true;
        }
        if let BlockKind::List { items, .. } = &b.kind
            && items.iter().any(|it| it.task.is_some())
        {
            saw_gfm_inline = true;
        }
        if let BlockKind::Paragraph { inlines, .. } = &b.kind {
            walk_inlines(inlines, |inl| {
                if matches!(
                    inl.kind,
                    InlineKind::Strikethrough { .. }
                        | InlineKind::FootnoteReference { .. }
                        | InlineKind::Link {
                            kind: LinkKind::ExtendedAutolink,
                            ..
                        }
                ) {
                    saw_gfm_inline = true;
                }
            });
        }
    });
    assert!(!saw_gfm_inline);

    // GFM profile enables tables, tasks, strikethrough (~ and ~~), autolinks,
    // alerts, and footnotes.
    let gfm = parse(src, Options::gfm());
    assert_eq!(gfm.blocks.len(), 6);

    match &gfm.blocks[0].kind {
        BlockKind::Table {
            alignments,
            header,
            rows,
            ..
        } => {
            assert_eq!(
                alignments,
                &[
                    Alignment::Left,
                    Alignment::Center,
                    Alignment::Right,
                    Alignment::None
                ]
            );
            assert_eq!(header.cells.len(), 4);
            assert_eq!(rows.len(), 2);
            // Row 0 has escaped pipe `a|b`, code-span pipe `c|d`, and 3 cells.
            assert_eq!(rows[0].cells.len(), 3);
            assert_eq!(plain_text(src, &rows[0].cells[0].inlines), "a|b");
            assert_eq!(plain_text(src, &rows[0].cells[1].inlines), "c|d");
            // Row 1 truncates the 5th extra cell to 4 columns.
            assert_eq!(rows[1].cells.len(), 4);
        }
        other => panic!("expected GFM table, got {other:?}"),
    }

    match &gfm.blocks[1].kind {
        BlockKind::List { items, .. } => {
            assert_eq!(items.len(), 2);
            assert_eq!(items[0].task.map(|t| t.state), Some(TaskState::Unchecked));
            assert_eq!(items[1].task.map(|t| t.state), Some(TaskState::Checked));
        }
        other => panic!("expected task list, got {other:?}"),
    }

    let p_inlines = paragraph_inlines(&gfm.blocks[2]);
    let strike_lens: Vec<usize> = p_inlines
        .iter()
        .filter_map(|i| match i.kind {
            InlineKind::Strikethrough { marker_len, .. } => Some(marker_len),
            _ => None,
        })
        .collect();
    assert_eq!(strike_lens, vec![1, 2]);

    let auto_dests: Vec<&str> = p_inlines
        .iter()
        .filter_map(|i| match &i.kind {
            InlineKind::Link {
                kind: LinkKind::ExtendedAutolink,
                destination,
                ..
            } => Some(destination.as_ref()),
            _ => None,
        })
        .collect();
    assert_eq!(
        auto_dests,
        vec![
            "https://example.com/a(b)",
            "http://www.rust-lang.org",
            "ftp://files.example.org/pub",
            "mailto:user@example.com",
        ]
    );

    match &gfm.blocks[3].kind {
        BlockKind::BlockQuote { alert, .. } => {
            assert_eq!(alert.map(|a| a.kind), Some(AlertKind::Warning));
        }
        other => panic!("expected alert blockquote, got {other:?}"),
    }

    let fn_para = paragraph_inlines(&gfm.blocks[4]);
    let fn_refs: Vec<&str> = fn_para
        .iter()
        .filter_map(|i| match &i.kind {
            InlineKind::FootnoteReference { label } => Some(label.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(fn_refs, vec!["fn1"]);
    assert!(plain_text(src, fn_para).contains("[^missing]"));
    assert!(gfm.footnote_defs.contains(&LabelKey::new("fn1")));
}

#[test]
fn extended_profile_syntax_and_anchors() {
    let toml_doc = "\
+++
title = \"Hello\"
+++

# My Heading! {#custom-id .hero .lead data-x=\"1 2\"}

## Second Heading!

x^2^ + H~2~O + ~~old~~ + ++new++ + ==mark== + $a_1 + b^2$ + $$\\sum_{i=1}^n i$$
";
    let ext = parse(toml_doc, Options::extended());
    assert_eq!(ext.blocks.len(), 4);

    match &ext.blocks[0].kind {
        BlockKind::Frontmatter { kind, body, .. } => {
            assert_eq!(*kind, FrontmatterKind::Toml);
            assert_eq!(body.slice(toml_doc), "title = \"Hello\"\n");
        }
        other => panic!("expected TOML frontmatter, got {other:?}"),
    }

    match &ext.blocks[1].kind {
        BlockKind::Heading {
            attributes,
            inlines,
            ..
        } => {
            let attrs = attributes.as_ref().expect("heading attributes");
            assert_eq!(attrs.id.as_deref(), Some("custom-id"));
            assert_eq!(attrs.classes, vec!["hero", "lead"]);
            assert_eq!(
                attrs.attrs,
                vec![("data-x".to_string(), Some("1 2".to_string()))]
            );
            assert_eq!(heading_anchor(toml_doc, inlines), "my-heading");
        }
        other => panic!("expected heading with attributes, got {other:?}"),
    }

    match &ext.blocks[2].kind {
        BlockKind::Heading {
            attributes,
            inlines,
            ..
        } => {
            assert!(attributes.is_none());
            assert_eq!(heading_anchor(toml_doc, inlines), "second-heading");
        }
        other => panic!("expected second heading, got {other:?}"),
    }

    let inlines = paragraph_inlines(&ext.blocks[3]);
    assert!(
        inlines
            .iter()
            .any(|i| matches!(i.kind, InlineKind::Superscript { .. }))
    );
    assert!(
        inlines
            .iter()
            .any(|i| matches!(i.kind, InlineKind::Subscript { .. }))
    );
    assert!(
        inlines
            .iter()
            .any(|i| matches!(i.kind, InlineKind::Strikethrough { marker_len: 2, .. }))
    );
    assert!(
        inlines
            .iter()
            .any(|i| matches!(i.kind, InlineKind::Insert { .. }))
    );
    assert!(
        inlines
            .iter()
            .any(|i| matches!(i.kind, InlineKind::Highlight { .. }))
    );
    assert!(inlines.iter().any(|i| matches!(
        &i.kind,
        InlineKind::InlineMath { latex } if latex == "a_1 + b^2"
    )));
    assert!(inlines.iter().any(|i| matches!(
        &i.kind,
        InlineKind::DisplayMath { latex } if latex == "\\sum_{i=1}^n i"
    )));

    // YAML frontmatter closes with `...` as well as `---`, and is disabled in
    // `Options::gfm()`.
    let yaml_doc = "---\nkey: val\n...\n\nbody\n";
    let yaml_ext = parse(yaml_doc, Options::extended());
    assert!(matches!(
        yaml_ext.blocks[0].kind,
        BlockKind::Frontmatter {
            kind: FrontmatterKind::Yaml,
            ..
        }
    ));
    let yaml_gfm = parse(yaml_doc, Options::gfm());
    assert!(matches!(
        yaml_gfm.blocks[0].kind,
        BlockKind::ThematicBreak { .. }
    ));

    // Extended inline syntax and heading attributes stay disabled under
    // `Options::gfm()` (single `~...~` is GFM strikethrough, not subscript).
    let gfm_src = "# h {#id}\n\nx^2^ H~2~O ++ins++ ==mark== $a+b$ $$c+d$$\n";
    let gfm_only = parse(gfm_src, Options::gfm());
    assert_eq!(gfm_only.blocks.len(), 2);
    match &gfm_only.blocks[0].kind {
        BlockKind::Heading {
            attributes,
            inlines,
            ..
        } => {
            assert!(attributes.is_none());
            assert_eq!(plain_text(gfm_src, inlines), "h {#id}");
        }
        other => panic!("expected standalone heading, got {other:?}"),
    }
    let gfm_inlines = paragraph_inlines(&gfm_only.blocks[1]);
    assert!(
        gfm_inlines
            .iter()
            .any(|i| matches!(i.kind, InlineKind::Strikethrough { marker_len: 1, .. }))
    );
    assert!(!gfm_inlines.iter().any(|i| matches!(
        i.kind,
        InlineKind::Superscript { .. }
            | InlineKind::Subscript { .. }
            | InlineKind::Insert { .. }
            | InlineKind::Highlight { .. }
            | InlineKind::InlineMath { .. }
            | InlineKind::DisplayMath { .. }
    )));

    // Extended task list markers (`[~]`, `[/]`, `[-]`) parse under
    // `Options::extended()` and stay plain text under `Options::gfm()` or
    // when `task_lists` is disabled.
    let task_src = "- [~] wip\n- [/] half\n- [-] dropped\n- [~]tight\n- [-]: /url\n- [/]\n";
    let task_ext = parse(task_src, Options::extended());
    let BlockKind::List { items, .. } = &task_ext.blocks[0].kind else {
        panic!("expected extended task list");
    };
    assert_eq!(items.len(), 6);
    assert_eq!(items[0].task.map(|t| t.state), Some(TaskState::Partial));
    assert_eq!(items[0].task.unwrap().range.slice(task_src), "[~]");
    assert_eq!(
        plain_text(task_src, paragraph_inlines(&items[0].children[0])),
        "wip"
    );
    assert_eq!(items[1].task.map(|t| t.state), Some(TaskState::Partial));
    assert_eq!(items[1].task.unwrap().range.slice(task_src), "[/]");
    assert_eq!(
        plain_text(task_src, paragraph_inlines(&items[1].children[0])),
        "half"
    );
    assert_eq!(items[2].task.map(|t| t.state), Some(TaskState::Canceled));
    assert_eq!(items[2].task.unwrap().range.slice(task_src), "[-]");
    assert_eq!(
        plain_text(task_src, paragraph_inlines(&items[2].children[0])),
        "dropped"
    );
    assert!(items[3].task.is_none());
    assert!(items[4].task.is_none());
    assert_eq!(items[5].task.map(|t| t.state), Some(TaskState::Partial));
    assert!(items[5].children.is_empty());

    let task_gfm = parse(task_src, Options::gfm());
    let BlockKind::List { items, .. } = &task_gfm.blocks[0].kind else {
        panic!("expected GFM list");
    };
    assert!(items.iter().all(|it| it.task.is_none()));

    let task_disabled = parse(
        task_src,
        Options {
            task_lists: false,
            extended_task_lists: true,
            ..Options::commonmark()
        },
    );
    let BlockKind::List { items, .. } = &task_disabled.blocks[0].kind else {
        panic!("expected plain list");
    };
    assert!(items.iter().all(|it| it.task.is_none()));
}

#[test]
fn walkers_and_deep_nesting_are_stack_safe() {
    let depth = 512;
    let mut deep = String::with_capacity(depth * 4 + 1);
    for _ in 0..depth {
        deep.push_str("**");
    }
    deep.push('x');
    for _ in 0..depth {
        deep.push_str("**");
    }

    let tree = parse(&deep, Options::extended());
    assert_eq!(tree.blocks.len(), 1);
    let mut block_count = 0usize;
    let mut strong_count = 0usize;
    let mut saw_inner_text = false;
    walk_blocks(&tree.blocks, |b| {
        block_count += 1;
        if let BlockKind::Paragraph { inlines, .. } = &b.kind {
            assert_eq!(inlines.len(), 1, "expected single nested root inline");
            walk_inlines(inlines, |inl| match inl.kind {
                InlineKind::Strong { .. } => strong_count += 1,
                InlineKind::Text if inl.range.slice(&deep) == "x" => saw_inner_text = true,
                _ => {}
            });
        }
    });
    assert_eq!(block_count, 1);
    assert_eq!(strong_count, depth);
    assert!(saw_inner_text);

    // Also verify `walk_blocks` traverses deeply nested containers iteratively.
    let mut nested_quotes = "> ".repeat(64);
    nested_quotes.push_str("leaf\n");
    let q_tree = parse(&nested_quotes, Options::extended());
    let mut quote_count = 0usize;
    let mut leaf_text = None;
    walk_blocks(&q_tree.blocks, |b| match &b.kind {
        BlockKind::BlockQuote { .. } => quote_count += 1,
        BlockKind::Paragraph { inlines, .. } => {
            leaf_text = Some(plain_text(&nested_quotes, inlines));
        }
        _ => {}
    });
    assert!(quote_count >= 16);
    assert_eq!(leaf_text.as_deref(), Some("leaf"));
}
