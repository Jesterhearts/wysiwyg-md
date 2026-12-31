use md_syntax::AlertKind;
use md_syntax::Alignment;
use md_syntax::CodeBlockKind;
use md_syntax::DocumentTree;
use md_syntax::FrontmatterKind;
use md_syntax::HeadingLevel;
use md_syntax::HeadingStyle;
use md_syntax::HtmlBlockKind;
use md_syntax::InlineList;
use md_syntax::InlineNodeKind;
use md_syntax::LabelKey;
use md_syntax::LinkKind;
use md_syntax::ListKind;
use md_syntax::Options;
use md_syntax::SyntaxKind;
use md_syntax::SyntaxNode;
use md_syntax::TaskState;

fn paragraph_inlines(node: &SyntaxNode) -> InlineList {
    assert_eq!(node.kind(), SyntaxKind::Paragraph);
    node.inlines().expect("paragraph inlines")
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
    let tree = DocumentTree::from_str(src, Options::commonmark());
    let blocks = tree.root().children();
    assert_eq!(blocks.len(), 15);

    let h0 = blocks[0].heading_info().expect("ATX H1");
    assert_eq!(h0.level, HeadingLevel::H1);
    assert_eq!(h0.style, HeadingStyle::Atx);
    assert!(h0.closing_marker.is_some());
    assert_eq!(blocks[0].plain_text().as_deref(), Some("ATX One"));

    let h1 = blocks[1].heading_info().expect("ATX H2");
    assert_eq!(h1.level, HeadingLevel::H2);
    assert!(h1.closing_marker.is_none());
    assert_eq!(blocks[1].plain_text().as_deref(), Some("Escaped ##"));

    assert_eq!(blocks[2].kind(), SyntaxKind::Paragraph);

    let h3 = blocks[3].heading_info().expect("Setext H1");
    assert_eq!(h3.level, HeadingLevel::H1);
    assert_eq!(h3.style, HeadingStyle::Setext);
    assert_eq!(blocks[3].plain_text().as_deref(), Some("Setext H1"));

    let h4 = blocks[4].heading_info().expect("Setext H2");
    assert_eq!(h4.level, HeadingLevel::H2);
    assert_eq!(h4.style, HeadingStyle::Setext);
    assert_eq!(blocks[4].plain_text().as_deref(), Some("Line one Line two"));

    // A link reference definition before `---` becomes a definition plus a
    // thematic break rather than a Setext heading (CommonMark 4.3).
    assert_eq!(blocks[5].kind(), SyntaxKind::LinkDefinition);
    assert_eq!(blocks[6].kind(), SyntaxKind::ThematicBreak);
    assert_eq!(blocks[7].kind(), SyntaxKind::ThematicBreak);
    assert_eq!(blocks[8].kind(), SyntaxKind::ThematicBreak);

    assert_eq!(blocks[9].code_block_kind(), Some(CodeBlockKind::Indented));
    let ind_lines = blocks[9].code_lines().unwrap();
    assert_eq!(ind_lines.len(), 2);
    assert_eq!(ind_lines.get(0).unwrap().range.slice(src), "indented\n");
    assert_eq!(ind_lines.get(1).unwrap().range.slice(src), "code\n");

    match blocks[10].code_block_kind() {
        Some(CodeBlockKind::Fenced {
            fence_char,
            fence_len,
            language,
            info,
            close_fence,
            ..
        }) => {
            assert_eq!(fence_char, b'`');
            assert_eq!(fence_len, 3);
            assert_eq!(language.as_deref(), Some("rust"));
            assert_eq!(info, "rust title=\"demo\"");
            assert!(close_fence.is_some());
            let lines = blocks[10].code_lines().unwrap();
            assert_eq!(lines.len(), 1);
            assert_eq!(lines.get(0).unwrap().range.slice(src), "fn main() {}\n");
        }
        other => panic!("expected backtick fenced code, got {other:?}"),
    }

    match blocks[11].code_block_kind() {
        Some(CodeBlockKind::Fenced { fence_char, .. }) => {
            assert_eq!(fence_char, b'~');
            let lines = blocks[11].code_lines().unwrap();
            assert_eq!(lines.get(0).unwrap().range.slice(src), "inner ```\n");
        }
        other => panic!("expected tilde fenced code, got {other:?}"),
    }

    assert_eq!(blocks[12].html_block_kind(), Some(HtmlBlockKind::Comment));
    assert_eq!(blocks[13].html_block_kind(), Some(HtmlBlockKind::BlockTag));
    assert_eq!(blocks[14].kind(), SyntaxKind::Paragraph);

    // HTML type 7 cannot interrupt a paragraph even when the exact same
    // standalone tag line opens a type 7 block at block start.
    let no_interrupt = "para\n<span>\nline\n</span>\n";
    let no_int_tree = DocumentTree::from_str(no_interrupt, Options::commonmark());
    assert_eq!(no_int_tree.block_count(), 1);
    assert_eq!(
        no_int_tree.root().child(0).unwrap().kind(),
        SyntaxKind::Paragraph
    );

    // Standalone type 7 HTML block IS recognized at block start.
    let type7 = "<span>\nline\n</span>\n";
    let type7_tree = DocumentTree::from_str(type7, Options::commonmark());
    assert_eq!(
        type7_tree.root().child(0).unwrap().html_block_kind(),
        Some(HtmlBlockKind::CompleteTag)
    );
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
    let tree = DocumentTree::from_str(src, Options::commonmark());
    let blocks = tree.root().children();
    assert_eq!(blocks.len(), 5);

    let l0 = blocks[0].list_info().expect("tight '-' list");
    assert_eq!(l0.kind, ListKind::Bullet { marker: b'-' });
    assert!(l0.tight);
    assert_eq!(l0.item_count, 2);

    let l1 = blocks[1].list_info().expect("tight '*' list");
    assert_eq!(l1.kind, ListKind::Bullet { marker: b'*' });
    assert!(l1.tight);
    assert_eq!(l1.item_count, 1);

    let l2 = blocks[2].list_info().expect("loose ordered list");
    assert_eq!(
        l2.kind,
        ListKind::Ordered {
            start: 3,
            delimiter: b')',
        }
    );
    assert!(!l2.tight);
    assert_eq!(l2.item_count, 2);

    // CommonMark example 317: blank line followed by a link definition still
    // makes the list loose.
    let l3 = blocks[3].list_info().expect("loose CM 317 list");
    assert!(!l3.tight);
    assert_eq!(l3.item_count, 2);

    assert_eq!(blocks[4].kind(), SyntaxKind::BlockQuote);
    assert!(blocks[4].blockquote_alert().is_none());
    assert_eq!(blocks[4].child_count(), 1);
    assert_eq!(
        blocks[4].child(0).unwrap().plain_text().as_deref(),
        Some("quoted lazy continuation")
    );

    // Empty list item cannot span a blank line (CommonMark 5.2).
    let empty_item = "-\n\n  foo\n";
    let empty_tree = DocumentTree::from_str(empty_item, Options::commonmark());
    assert_eq!(empty_tree.block_count(), 2);
    assert_eq!(empty_tree.root().child(0).unwrap().kind(), SyntaxKind::List);
    assert_eq!(
        empty_tree.root().child(1).unwrap().kind(),
        SyntaxKind::Paragraph
    );

    // Non-1 ordered list items cannot interrupt paragraphs.
    let no_int = "hello\n2. world\n";
    let no_int_tree = DocumentTree::from_str(no_int, Options::commonmark());
    assert_eq!(no_int_tree.block_count(), 1);
    assert_eq!(
        no_int_tree.root().child(0).unwrap().kind(),
        SyntaxKind::Paragraph
    );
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
    let tree = DocumentTree::from_str(src, Options::commonmark());
    assert_eq!(tree.block_count(), 4);

    // First link definition wins, with case-folded label matching.
    let link_defs = tree.link_defs();
    assert_eq!(
        link_defs
            .get(&LabelKey::new("short"))
            .map(|d| d.destination.as_ref()),
        Some("/first")
    );
    assert_eq!(
        link_defs
            .get(&LabelKey::new("img"))
            .and_then(|d| d.title.as_deref()),
        Some("pic title")
    );

    let inlines = paragraph_inlines(&tree.root().child(0).unwrap());
    assert!(
        inlines
            .iter()
            .any(|i| matches!(i.kind(), InlineNodeKind::Emphasis { marker: b'*' }))
    );
    assert!(
        inlines
            .iter()
            .any(|i| matches!(i.kind(), InlineNodeKind::Strong { marker: b'*' }))
    );
    assert!(inlines.iter().any(|i| matches!(
        i.kind(),
        InlineNodeKind::CodeSpan { ticks: 2, value } if value.as_ref() == "`code`"
    )));
    assert!(inlines.iter().any(
        |i| matches!(i.kind(), InlineNodeKind::Entity { decoded } if decoded.as_ref() == "&")
    ));
    assert!(inlines.iter().any(
        |i| matches!(i.kind(), InlineNodeKind::Entity { decoded } if decoded.as_ref() == "A")
    ));
    assert!(inlines.iter().any(
        |i| matches!(i.kind(), InlineNodeKind::Entity { decoded } if decoded.as_ref() == "B")
    ));
    assert!(
        inlines
            .iter()
            .any(|i| matches!(i.kind(), InlineNodeKind::Escape { ch: '*' }))
    );
    assert!(inlines.iter().any(|i| matches!(
        i.kind(),
        InlineNodeKind::Link {
            kind: LinkKind::Inline,
            destination,
            title,
        } if destination.as_ref() == "https://example.com" && title.as_deref() == Some("hi")
    )));
    assert!(inlines.iter().any(|i| matches!(
        i.kind(),
        InlineNodeKind::Image {
            kind: LinkKind::FullReference,
            destination,
            ..
        } if destination.as_ref() == "/pic.png"
    )));
    assert!(inlines.iter().any(|i| matches!(
        i.kind(),
        InlineNodeKind::Link {
            kind: LinkKind::ShortcutReference,
            destination,
            ..
        } if destination.as_ref() == "/first"
    )));
    assert!(inlines.iter().any(|i| matches!(
        i.kind(),
        InlineNodeKind::Link {
            kind: LinkKind::Autolink,
            destination,
            ..
        } if destination.as_ref() == "https://a.test"
    )));
    assert!(inlines.iter().any(|i| matches!(
        i.kind(),
        InlineNodeKind::Link {
            kind: LinkKind::EmailAutolink,
            destination,
            ..
        } if destination.as_ref() == "mailto:u@b.test"
    )));
    assert!(
        inlines
            .iter()
            .any(|i| matches!(i.kind(), InlineNodeKind::InlineHtml))
    );
    assert!(
        inlines
            .iter()
            .any(|i| matches!(i.kind(), InlineNodeKind::HardBreak { backslash: false }))
    );
    assert!(
        inlines
            .iter()
            .any(|i| matches!(i.kind(), InlineNodeKind::HardBreak { backslash: true }))
    );

    // Intraword underscores do not emphasize; intraword asterisks do.
    let txt = inlines.plain_text(src);
    assert!(txt.contains("foo_bar_baz"));
    assert!(txt.contains("foobarbaz"));

    // CommonMark Rule of 3: when either delimiter can both open and close, a
    // match is disallowed if the sum of delimiter run lengths is a multiple of
    // 3 and neither run length is itself a multiple of 3 (2 + 1 = 3).
    let mod3_src = "foo**bar*baz";
    let mod3 = DocumentTree::from_str(mod3_src, Options::commonmark());
    let mod3_inlines = paragraph_inlines(&mod3.root().child(0).unwrap());
    let saw_emph_or_strong = mod3_inlines.walk().any(|inl| {
        matches!(
            inl.kind(),
            InlineNodeKind::Emphasis { .. } | InlineNodeKind::Strong { .. }
        )
    });
    assert!(
        !saw_emph_or_strong,
        "mod-3 rule should block `**` (len 2) and `*` (len 1) from matching"
    );
    assert_eq!(mod3_inlines.plain_text(mod3_src), mod3_src);

    // Link inside link is disallowed; image inside link is allowed.
    let nested_link = DocumentTree::from_str("[outer [inner](/in)](/out)", Options::commonmark());
    let nl_inlines = paragraph_inlines(&nested_link.root().child(0).unwrap());
    let link_dests: Vec<String> = nl_inlines
        .walk()
        .filter_map(|inl| match inl.kind() {
            InlineNodeKind::Link { destination, .. } => Some(destination.as_ref().to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(link_dests, vec!["/in"]);

    let img_in_link = DocumentTree::from_str("[![alt](/img.png)](/out)", Options::commonmark());
    let il_inlines = paragraph_inlines(&img_in_link.root().child(0).unwrap());
    let first = il_inlines.get(0).unwrap();
    assert!(matches!(
        first.kind(),
        InlineNodeKind::Link { destination, .. } if destination.as_ref() == "/out"
    ));
    assert!(matches!(
        first.child(0).as_ref().map(|c| c.kind()),
        Some(InlineNodeKind::Image { .. })
    ));

    // NUL byte replacement per CommonMark 2.3.
    let nul = DocumentTree::from_str("a\0b &#0;", Options::commonmark());
    assert_eq!(
        nul.root().child(0).unwrap().plain_text().as_deref(),
        Some("a\u{FFFD}b \u{FFFD}")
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
    let cm = DocumentTree::from_str(src, Options::commonmark());
    assert!(
        !cm.root()
            .children()
            .iter()
            .any(|b| b.kind() == SyntaxKind::Table)
    );
    assert!(
        !cm.root()
            .children()
            .iter()
            .any(|b| b.kind() == SyntaxKind::FootnoteDefinition)
    );
    assert!(cm.footnote_defs().is_empty());
    let mut saw_gfm_inline = false;
    for b in cm.root().walk() {
        if b.blockquote_alert().is_some() {
            saw_gfm_inline = true;
        }
        if b.list_item_info().is_some_and(|it| it.task.is_some()) {
            saw_gfm_inline = true;
        }
        if b.kind() == SyntaxKind::Paragraph
            && let Some(inlines) = b.inlines()
            && inlines.walk().any(|inl| {
                matches!(
                    inl.kind(),
                    InlineNodeKind::Strikethrough { .. }
                        | InlineNodeKind::FootnoteReference { .. }
                        | InlineNodeKind::Link {
                            kind: LinkKind::ExtendedAutolink,
                            ..
                        }
                )
            })
        {
            saw_gfm_inline = true;
        }
    }
    assert!(!saw_gfm_inline);

    // GFM profile enables tables, tasks, strikethrough (~ and ~~), autolinks,
    // alerts, and footnotes.
    let gfm = DocumentTree::from_str(src, Options::gfm());
    let blocks = gfm.root().children();
    assert_eq!(blocks.len(), 6);

    assert_eq!(blocks[0].kind(), SyntaxKind::Table);
    assert_eq!(
        blocks[0].table_alignments().unwrap().as_ref(),
        &[
            Alignment::Left,
            Alignment::Center,
            Alignment::Right,
            Alignment::None
        ]
    );
    let header = blocks[0].table_header().unwrap();
    assert_eq!(header.table_row_info().unwrap().cell_count, 4);
    assert_eq!(blocks[0].child_count(), 3); // header + 2 body rows
    let row0 = blocks[0].child(1).unwrap();
    assert_eq!(row0.table_row_info().unwrap().cell_count, 3);
    assert_eq!(row0.table_cell_inlines(0).unwrap().plain_text(src), "a|b");
    assert_eq!(row0.table_cell_inlines(1).unwrap().plain_text(src), "c|d");
    let row1 = blocks[0].child(2).unwrap();
    assert_eq!(row1.table_row_info().unwrap().cell_count, 4);

    assert_eq!(blocks[1].kind(), SyntaxKind::List);
    assert_eq!(blocks[1].child_count(), 2);
    assert_eq!(
        blocks[1]
            .child(0)
            .unwrap()
            .list_item_info()
            .unwrap()
            .task
            .map(|t| t.state),
        Some(TaskState::Unchecked)
    );
    assert_eq!(
        blocks[1]
            .child(1)
            .unwrap()
            .list_item_info()
            .unwrap()
            .task
            .map(|t| t.state),
        Some(TaskState::Checked)
    );

    let p_inlines = paragraph_inlines(&blocks[2]);
    let strike_lens: Vec<usize> = p_inlines
        .iter()
        .filter_map(|i| match i.kind() {
            InlineNodeKind::Strikethrough { marker_len } => Some(*marker_len),
            _ => None,
        })
        .collect();
    assert_eq!(strike_lens, vec![1, 2]);

    let auto_dests: Vec<String> = p_inlines
        .iter()
        .filter_map(|i| match i.kind() {
            InlineNodeKind::Link {
                kind: LinkKind::ExtendedAutolink,
                destination,
                ..
            } => Some(destination.as_ref().to_string()),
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

    assert_eq!(
        blocks[3].blockquote_alert().map(|a| a.kind),
        Some(AlertKind::Warning)
    );

    let fn_para = paragraph_inlines(&blocks[4]);
    let fn_refs: Vec<String> = fn_para
        .iter()
        .filter_map(|i| match i.kind() {
            InlineNodeKind::FootnoteReference { label } => Some(label.as_ref().to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(fn_refs, vec!["fn1"]);
    assert!(fn_para.plain_text(src).contains("[^missing]"));
    assert!(gfm.footnote_defs().contains(&LabelKey::new("fn1")));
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
    let ext = DocumentTree::from_str(toml_doc, Options::extended());
    let blocks = ext.root().children();
    assert_eq!(blocks.len(), 4);

    let fm = blocks[0].as_frontmatter().expect("TOML frontmatter");
    assert_eq!(fm.kind, FrontmatterKind::Toml);
    assert_eq!(fm.body.slice(toml_doc), "title = \"Hello\"\n");

    let h1 = blocks[1].heading_info().expect("heading with attributes");
    let attrs = h1.attributes.as_ref().expect("heading attributes");
    assert_eq!(attrs.id.as_deref(), Some("custom-id"));
    assert_eq!(attrs.classes, vec!["hero", "lead"]);
    assert_eq!(
        attrs.attrs,
        vec![("data-x".to_string(), Some("1 2".to_string()))]
    );
    assert_eq!(blocks[1].heading_anchor().as_deref(), Some("my-heading"));

    let h2 = blocks[2].heading_info().expect("second heading");
    assert!(h2.attributes.is_none());
    assert_eq!(
        blocks[2].heading_anchor().as_deref(),
        Some("second-heading")
    );

    let inlines = paragraph_inlines(&blocks[3]);
    assert!(
        inlines
            .iter()
            .any(|i| matches!(i.kind(), InlineNodeKind::Superscript))
    );
    assert!(
        inlines
            .iter()
            .any(|i| matches!(i.kind(), InlineNodeKind::Subscript))
    );
    assert!(
        inlines
            .iter()
            .any(|i| matches!(i.kind(), InlineNodeKind::Strikethrough { marker_len: 2 }))
    );
    assert!(
        inlines
            .iter()
            .any(|i| matches!(i.kind(), InlineNodeKind::Insert))
    );
    assert!(
        inlines
            .iter()
            .any(|i| matches!(i.kind(), InlineNodeKind::Highlight))
    );
    assert!(inlines.iter().any(|i| matches!(
        i.kind(),
        InlineNodeKind::InlineMath { latex } if latex.as_ref() == "a_1 + b^2"
    )));
    assert!(inlines.iter().any(|i| matches!(
        i.kind(),
        InlineNodeKind::DisplayMath { latex } if latex.as_ref() == "\\sum_{i=1}^n i"
    )));

    // YAML frontmatter closes with `...` as well as `---`, and is disabled in
    // `Options::gfm()`.
    let yaml_doc = "---\nkey: val\n...\n\nbody\n";
    let yaml_ext = DocumentTree::from_str(yaml_doc, Options::extended());
    assert_eq!(
        yaml_ext.frontmatter().map(|f| f.kind),
        Some(FrontmatterKind::Yaml)
    );
    let yaml_gfm = DocumentTree::from_str(yaml_doc, Options::gfm());
    assert_eq!(
        yaml_gfm.root().child(0).unwrap().kind(),
        SyntaxKind::ThematicBreak
    );

    // Extended inline syntax and heading attributes stay disabled under
    // `Options::gfm()` (single `~...~` is GFM strikethrough, not subscript).
    let gfm_src = "# h {#id}\n\nx^2^ H~2~O ++ins++ ==mark== $a+b$ $$c+d$$\n";
    let gfm_only = DocumentTree::from_str(gfm_src, Options::gfm());
    assert_eq!(gfm_only.block_count(), 2);
    let gh = gfm_only.root().child(0).unwrap();
    assert!(gh.heading_info().unwrap().attributes.is_none());
    assert_eq!(gh.plain_text().as_deref(), Some("h {#id}"));
    let gfm_inlines = paragraph_inlines(&gfm_only.root().child(1).unwrap());
    assert!(
        gfm_inlines
            .iter()
            .any(|i| matches!(i.kind(), InlineNodeKind::Strikethrough { marker_len: 1 }))
    );
    assert!(!gfm_inlines.iter().any(|i| matches!(
        i.kind(),
        InlineNodeKind::Superscript
            | InlineNodeKind::Subscript
            | InlineNodeKind::Insert
            | InlineNodeKind::Highlight
            | InlineNodeKind::InlineMath { .. }
            | InlineNodeKind::DisplayMath { .. }
    )));

    // Extended task list markers (`[~]`, `[/]`, `[-]`) parse under
    // `Options::extended()` and stay plain text under `Options::gfm()` or
    // when `task_lists` is disabled.
    let task_src = "- [~] wip\n- [/] half\n- [-] dropped\n- [~]tight\n- [-]: /url\n- [/]\n";
    let task_ext = DocumentTree::from_str(task_src, Options::extended());
    let items = task_ext.root().child(0).unwrap().children();
    assert_eq!(items.len(), 6);
    let info0 = items[0].list_item_info().unwrap();
    assert_eq!(info0.task.map(|t| t.state), Some(TaskState::Partial));
    assert_eq!(info0.task.unwrap().range.slice(task_src), "[~]");
    assert_eq!(
        items[0].child(0).unwrap().plain_text().as_deref(),
        Some("wip")
    );
    let info1 = items[1].list_item_info().unwrap();
    assert_eq!(info1.task.map(|t| t.state), Some(TaskState::Partial));
    assert_eq!(info1.task.unwrap().range.slice(task_src), "[/]");
    assert_eq!(
        items[1].child(0).unwrap().plain_text().as_deref(),
        Some("half")
    );
    let info2 = items[2].list_item_info().unwrap();
    assert_eq!(info2.task.map(|t| t.state), Some(TaskState::Canceled));
    assert_eq!(info2.task.unwrap().range.slice(task_src), "[-]");
    assert_eq!(
        items[2].child(0).unwrap().plain_text().as_deref(),
        Some("dropped")
    );
    assert!(items[3].list_item_info().unwrap().task.is_none());
    assert!(items[4].list_item_info().unwrap().task.is_none());
    assert_eq!(
        items[5].list_item_info().unwrap().task.map(|t| t.state),
        Some(TaskState::Partial)
    );
    assert_eq!(items[5].child_count(), 0);

    let task_gfm = DocumentTree::from_str(task_src, Options::gfm());
    assert!(
        task_gfm
            .root()
            .child(0)
            .unwrap()
            .children()
            .iter()
            .all(|it| it.list_item_info().unwrap().task.is_none())
    );

    let task_disabled = DocumentTree::from_str(
        task_src,
        Options {
            task_lists: false,
            extended_task_lists: true,
            ..Options::commonmark()
        },
    );
    assert!(
        task_disabled
            .root()
            .child(0)
            .unwrap()
            .children()
            .iter()
            .all(|it| it.list_item_info().unwrap().task.is_none())
    );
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

    let tree = DocumentTree::from_str(&deep, Options::extended());
    assert_eq!(tree.block_count(), 1);
    let mut para_count = 0usize;
    let mut strong_count = 0usize;
    let mut saw_inner_text = false;
    for b in tree.root().walk() {
        if b.kind() == SyntaxKind::Paragraph {
            para_count += 1;
            let inlines = b.inlines().unwrap();
            assert_eq!(inlines.len(), 1, "expected single nested root inline");
            for inl in inlines.walk() {
                match inl.kind() {
                    InlineNodeKind::Strong { .. } => strong_count += 1,
                    InlineNodeKind::Text if inl.range().slice(&deep) == "x" => {
                        saw_inner_text = true;
                    }
                    _ => {}
                }
            }
        }
    }
    assert_eq!(para_count, 1);
    assert_eq!(strong_count, depth);
    assert!(saw_inner_text);

    // Also verify `SyntaxNode::walk` traverses deeply nested containers
    // iteratively.
    let mut nested_quotes = "> ".repeat(64);
    nested_quotes.push_str("leaf\n");
    let q_tree = DocumentTree::from_str(&nested_quotes, Options::extended());
    let mut quote_count = 0usize;
    let mut leaf_text = None;
    for b in q_tree.root().walk() {
        match b.kind() {
            SyntaxKind::BlockQuote => quote_count += 1,
            SyntaxKind::Paragraph => {
                leaf_text = b.plain_text();
            }
            _ => {}
        }
    }
    assert!(quote_count >= 16);
    assert_eq!(leaf_text.as_deref(), Some("leaf"));
}
