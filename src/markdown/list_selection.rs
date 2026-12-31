use std::ops::Range;

use md_syntax::DocumentTree;
use md_syntax::SyntaxKind;
use md_syntax::SyntaxNode;
use md_syntax::TextRange;
use md_syntax::TextSource;

enum ListTarget {
    None,
    ListSeparatorLine,
    Item(SyntaxNode),
}

/// Returns byte bounds for triple-clicking at `offset` when `offset` lies on a
/// non-blank line inside a Markdown list.
///
/// The returned range covers only the clicked paragraph (or leaf block) within
/// the innermost list item, including the list marker and leading indentation
/// or blockquote prefix on the item's opening line. Nested sub-lists and
/// blank-line-separated sibling blocks are excluded. Returns `None` outside
/// lists or on blank lines so the caller falls back to normal paragraph
/// selection.
pub fn list_item_selection_bounds_at(
    tree: &DocumentTree,
    offset: usize,
) -> Option<Range<usize>> {
    let source = tree.source().as_ref();
    let len = source.byte_len();
    if len == 0 || offset > len {
        return None;
    }
    let (line_start, line_end) = line_bounds_at(source, offset);
    let line = source.slice_range(TextRange::new(line_start, line_end));
    let trimmed_start_rel = line.len() - line.trim_start().len();
    let trimmed_end_rel = line.trim_end().len();
    if trimmed_start_rel >= trimmed_end_rel {
        return None;
    }
    let first_non_ws = line_start + trimmed_start_rel;
    let last_non_ws_end = line_start + trimmed_end_rel;
    let probe = offset.clamp(first_non_ws, last_non_ws_end);

    match find_list_target(&tree.root(), source, probe, line_end, len) {
        ListTarget::None => None,
        ListTarget::ListSeparatorLine => Some(line_start..line_end),
        ListTarget::Item(item) => Some(select_within_list_item(
            source, &item, probe, line_start, line_end, len,
        )),
    }
}

fn find_list_target(
    root: &SyntaxNode,
    source: &dyn TextSource,
    probe: usize,
    line_end: usize,
    doc_len: usize,
) -> ListTarget {
    let mut innermost: Option<SyntaxNode> = None;
    let mut in_list = false;
    let mut cur_probe = probe;
    let mut cur = root.clone();

    while let Some(block) = find_matching_child(&cur, source, cur_probe, line_end, doc_len) {
        match block.kind() {
            SyntaxKind::List => {
                in_list = true;
                let Some(item) = find_matching_child(&block, source, cur_probe, line_end, doc_len)
                else {
                    break;
                };
                innermost = Some(item.clone());
                cur = item;
            }
            SyntaxKind::BlockQuote | SyntaxKind::FootnoteDefinition => {
                cur_probe = cur_probe.max(block.range().start());
                cur = block;
            }
            _ => break,
        }
    }

    if let Some(item) = innermost {
        ListTarget::Item(item)
    } else if in_list {
        ListTarget::ListSeparatorLine
    } else {
        ListTarget::None
    }
}

fn select_within_list_item(
    source: &dyn TextSource,
    item: &SyntaxNode,
    probe: usize,
    line_start: usize,
    line_end: usize,
    doc_len: usize,
) -> Range<usize> {
    let info = item.list_item_info().expect("ListItem node");
    let (marker_line_start, marker_line_end) = line_bounds_at(source, info.marker.start());
    let item_start = if is_quote_or_ws_prefix(source, marker_line_start, info.marker.start()) {
        marker_line_start
    } else {
        info.marker.start()
    };
    let on_marker_line = line_start == marker_line_start && probe >= item_start;
    let marker_only_first_line = first_line_has_only_marker(source, info, marker_line_end);

    let Some(leaf) = find_leaf_in_item(
        source,
        item,
        probe,
        line_end,
        on_marker_line,
        marker_only_first_line,
        marker_line_end,
        doc_len,
    ) else {
        return if on_marker_line {
            item_start..marker_line_end
        } else {
            line_start..line_end
        };
    };

    let leaf_range = leaf.range();
    let leaf_cr = content_range(source, leaf_range);
    let leaf_line_start = line_bounds_at(source, leaf_cr.start()).0;
    let absorbs_marker = leaf_cr.start() <= marker_line_end
        || (marker_only_first_line
            && item.child(0).is_some_and(|first| {
                let fr = first.range();
                fr.start() <= leaf_range.start() && leaf_range.end() <= fr.end()
            })
            && leaf_line_start == next_line_start_after(source, marker_line_end));

    let start = if absorbs_marker {
        item_start
    } else {
        leaf_line_start
    };
    let end = line_bounds_at(source, leaf_cr.end()).1;
    start..end.max(start)
}

#[allow(clippy::too_many_arguments)]
fn find_leaf_in_item(
    source: &dyn TextSource,
    item: &SyntaxNode,
    probe: usize,
    line_end: usize,
    on_marker_line: bool,
    marker_only_first_line: bool,
    marker_line_end: usize,
    doc_len: usize,
) -> Option<SyntaxNode> {
    let mut cur = item.clone();
    let mut cur_probe = probe;
    let mut cur_line_end = line_end;
    let mut at_item_root = true;

    loop {
        let matched =
            find_matching_child(&cur, source, cur_probe, cur_line_end, doc_len).or_else(|| {
                if !at_item_root || !on_marker_line {
                    return None;
                }
                let first = cur.child(0)?;
                let fr = first.range();
                if fr.start() <= marker_line_end && cur_probe <= fr.start() {
                    return Some(first);
                }
                if marker_only_first_line
                    && line_bounds_at(source, fr.start()).0
                        == next_line_start_after(source, marker_line_end)
                {
                    return Some(first);
                }
                None
            });
        at_item_root = false;

        let block = matched?;
        match block.kind() {
            SyntaxKind::List => return None,
            SyntaxKind::BlockQuote => {
                if cur_probe < block.range().start() {
                    cur_probe = block.range().start();
                    cur_line_end = line_bounds_at(source, cur_probe).1;
                }
                cur = block;
            }
            SyntaxKind::FootnoteDefinition => {
                if cur_probe < block.range().start() {
                    cur_probe = block.range().start();
                    cur_line_end = line_bounds_at(source, cur_probe).1;
                }
                if let Some(info) = block.footnote_def_info()
                    && cur_probe <= info.marker_range.end()
                    && let Some(first) = block.child(0)
                    && first.range().start() <= cur_line_end
                {
                    cur_probe = first.range().start();
                }
                cur = block;
            }
            _ => return Some(block),
        }
    }
}

fn find_matching_child(
    parent: &SyntaxNode,
    source: &dyn TextSource,
    probe: usize,
    line_end: usize,
    doc_len: usize,
) -> Option<SyntaxNode> {
    let q_start = probe.saturating_sub(1);
    let q_end = line_end.saturating_add(1).min(doc_len);
    let candidates = if q_start < q_end {
        parent.children_overlapping(TextRange::new(q_start, q_end))
    } else {
        parent.children_touching(probe)
    };
    let mut end_boundary_match = None;
    for child in candidates {
        let cr = content_range(source, child.range());
        if !range_matches_probe(source, cr, probe, line_end) {
            continue;
        }
        // Prefer an entry starting at or strictly containing `probe` over an
        // earlier sibling whose exclusive end coincides with `probe`.
        if cr.start() == probe || probe < cr.end() {
            return Some(child);
        }
        end_boundary_match.get_or_insert(child);
    }
    end_boundary_match
}

/// Trims trailing line-ending bytes (`\r`, `\n`) that blocks such as indented
/// or unclosed fenced code blocks include at the end of their source ranges.
fn content_range(
    source: &dyn TextSource,
    range: TextRange,
) -> TextRange {
    let mut end = range.end();
    while end > range.start() && matches!(source.byte_at(end - 1), Some(b'\n' | b'\r')) {
        end -= 1;
    }
    TextRange::new(range.start(), end)
}

fn first_line_has_only_marker(
    source: &dyn TextSource,
    info: md_syntax::ListItemInfo,
    marker_line_end: usize,
) -> bool {
    let after_marker = info
        .task
        .filter(|task| task.range.end() <= marker_line_end)
        .map_or(info.marker.end(), |task| task.range.end());
    let rest = source.slice_range(TextRange::new(
        after_marker.min(marker_line_end),
        marker_line_end,
    ));
    rest.trim().is_empty()
}

fn range_matches_probe(
    source: &dyn TextSource,
    range: TextRange,
    probe: usize,
    line_end: usize,
) -> bool {
    (range.start() <= probe && probe <= range.end())
        || (probe < range.start()
            && range.start() <= line_end
            && is_quote_or_ws_prefix(source, probe, range.start()))
}

fn is_quote_or_ws_prefix(
    source: &dyn TextSource,
    start: usize,
    end: usize,
) -> bool {
    (start..end).all(|i| matches!(source.byte_at(i), Some(b' ' | b'\t' | b'>')))
}

fn line_bounds_at(
    source: &dyn TextSource,
    offset: usize,
) -> (usize, usize) {
    let len = source.byte_len();
    let mut pos = offset.min(len);
    if pos > 0 && source.byte_at(pos - 1) == Some(b'\r') && source.byte_at(pos) == Some(b'\n') {
        pos -= 1;
    }
    let mut start = pos;
    while start > 0 && !matches!(source.byte_at(start - 1), Some(b'\n' | b'\r')) {
        start -= 1;
    }
    let mut end = pos;
    while end < len && !matches!(source.byte_at(end), Some(b'\n' | b'\r')) {
        end += 1;
    }
    (start, end)
}

fn next_line_start_after(
    source: &dyn TextSource,
    line_end: usize,
) -> usize {
    let len = source.byte_len();
    if line_end >= len {
        return len;
    }
    match source.byte_at(line_end) {
        Some(b'\r') if source.byte_at(line_end + 1) == Some(b'\n') => line_end + 2,
        Some(b'\n' | b'\r') => line_end + 1,
        _ => line_end,
    }
}

#[cfg(test)]
mod tests {
    use md_syntax::DocumentTree;

    fn bounds_slice(
        text: &str,
        offset: usize,
    ) -> Option<&str> {
        let tree = DocumentTree::from_str(text, crate::markdown::md_syntax_options());
        super::list_item_selection_bounds_at(&tree, offset).map(|r| &text[r])
    }

    #[test]
    fn tight_bullet_ordered_and_task_lists_select_single_item() {
        let bullets = "- first item\n- second item\n- third item";
        assert_eq!(bounds_slice(bullets, 0), Some("- first item"));
        assert_eq!(bounds_slice(bullets, 1), Some("- first item"));
        assert_eq!(bounds_slice(bullets, 5), Some("- first item"));
        assert_eq!(bounds_slice(bullets, 12), Some("- first item"));
        let second = bullets.find("second").unwrap();
        assert_eq!(bounds_slice(bullets, second - 2), Some("- second item"));
        assert_eq!(bounds_slice(bullets, second), Some("- second item"));
        assert_eq!(bounds_slice(bullets, bullets.len()), Some("- third item"));

        let ordered = "1. one\n2. two\n10) ten";
        assert_eq!(bounds_slice(ordered, 0), Some("1. one"));
        assert_eq!(bounds_slice(ordered, 4), Some("1. one"));
        assert_eq!(bounds_slice(ordered, 7), Some("2. two"));
        assert_eq!(bounds_slice(ordered, 11), Some("2. two"));
        assert_eq!(bounds_slice(ordered, 14), Some("10) ten"));
        assert_eq!(bounds_slice(ordered, 19), Some("10) ten"));

        let tasks = "- [ ] first task\n- [x] second task\n- [ ]\n- fourth";
        assert_eq!(bounds_slice(tasks, 0), Some("- [ ] first task"));
        assert_eq!(bounds_slice(tasks, 5), Some("- [ ] first task"));
        assert_eq!(bounds_slice(tasks, 8), Some("- [ ] first task"));
        let second_task = tasks.find("second").unwrap();
        assert_eq!(bounds_slice(tasks, second_task), Some("- [x] second task"));
        let empty_task = tasks.find("- [ ]\n").unwrap();
        assert_eq!(bounds_slice(tasks, empty_task), Some("- [ ]"));
        assert_eq!(bounds_slice(tasks, tasks.len() - 1), Some("- fourth"));
    }

    #[test]
    fn multiline_items_continuations_and_trailing_spaces_stay_scoped() {
        let text = "- first line\n  indented line\nlazy line   \n- second item";
        let first_expected = "- first line\n  indented line\nlazy line   ";
        assert_eq!(bounds_slice(text, 0), Some(first_expected));
        assert_eq!(
            bounds_slice(text, text.find("indented").unwrap()),
            Some(first_expected)
        );
        assert_eq!(
            bounds_slice(text, text.find("lazy").unwrap()),
            Some(first_expected)
        );
        // Clicking in trailing spaces on a lazy continuation line still maps
        // to the same item.
        let trailing = text.find("   \n").unwrap() + 2;
        assert_eq!(bounds_slice(text, trailing), Some(first_expected));
        assert_eq!(
            bounds_slice(text, text.find("second").unwrap()),
            Some("- second item")
        );
    }

    #[test]
    fn nested_lists_exclude_sublists_and_include_leading_indent() {
        let text = "- parent line 1\n  parent line 2\n  - child one\n  - child two\n    - \
                    grandchild\n- sibling";
        let parent_expected = "- parent line 1\n  parent line 2";
        assert_eq!(bounds_slice(text, 0), Some(parent_expected));
        assert_eq!(
            bounds_slice(text, text.find("parent line 2").unwrap()),
            Some(parent_expected)
        );

        let child1_line = text.find("  - child one").unwrap();
        assert_eq!(bounds_slice(text, child1_line), Some("  - child one"));
        assert_eq!(
            bounds_slice(text, text.find("child one").unwrap()),
            Some("  - child one")
        );
        assert_eq!(
            bounds_slice(text, text.find("child two").unwrap()),
            Some("  - child two")
        );
        let grand_line = text.find("    - grandchild").unwrap();
        assert_eq!(bounds_slice(text, grand_line), Some("    - grandchild"));
        assert_eq!(
            bounds_slice(text, text.find("grandchild").unwrap()),
            Some("    - grandchild")
        );
        assert_eq!(
            bounds_slice(text, text.find("sibling").unwrap()),
            Some("- sibling")
        );

        // Same-line nested list items separate inner item from outer marker.
        let same_line = "- - nested one\n  - nested two";
        assert_eq!(bounds_slice(same_line, 0), Some("- - nested one"));
        assert_eq!(
            bounds_slice(same_line, same_line.find("nested one").unwrap()),
            Some("- nested one")
        );
        assert_eq!(
            bounds_slice(same_line, same_line.find("nested two").unwrap()),
            Some("  - nested two")
        );
    }

    #[test]
    fn loose_multiparagraph_items_and_blank_lines_select_only_clicked_paragraph() {
        let text = "- first para\n  cont\n\n  second para\n  cont 2\n\n- next item";
        assert_eq!(
            bounds_slice(text, text.find("first").unwrap()),
            Some("- first para\n  cont")
        );
        assert_eq!(
            bounds_slice(text, text.find("cont\n").unwrap()),
            Some("- first para\n  cont")
        );
        // Blank line returns None so caller falls back to normal blank-line
        // paragraph selection.
        let blank_between_paras = text.find("\n\n  second").unwrap() + 1;
        assert_eq!(bounds_slice(text, blank_between_paras), None);
        let second_line = text.find("  second para").unwrap();
        assert_eq!(
            bounds_slice(text, second_line),
            Some("  second para\n  cont 2")
        );
        assert_eq!(
            bounds_slice(text, text.find("cont 2").unwrap()),
            Some("  second para\n  cont 2")
        );
        let blank_between_items = text.find("\n\n- next").unwrap() + 1;
        assert_eq!(bounds_slice(text, blank_between_items), None);
        assert_eq!(
            bounds_slice(text, text.find("next").unwrap()),
            Some("- next item")
        );
    }

    #[test]
    fn blockquoted_and_footnote_lists_and_child_blocks_stay_bounded() {
        let quoted = "> - first\n>   cont\n>\n> - second";
        assert_eq!(bounds_slice(quoted, 0), Some("> - first\n>   cont"));
        assert_eq!(bounds_slice(quoted, 4), Some("> - first\n>   cont"));
        let quote_blank = quoted.find("\n>\n").unwrap() + 1;
        assert_eq!(bounds_slice(quoted, quote_blank), Some(">"));
        let second_line = quoted.find("> - second").unwrap();
        assert_eq!(bounds_slice(quoted, second_line), Some("> - second"));
        assert_eq!(
            bounds_slice(quoted, quoted.find("second").unwrap()),
            Some("> - second")
        );

        let nested_quote = "> > - deep one\n> > - deep two";
        assert_eq!(bounds_slice(nested_quote, 0), Some("> > - deep one"));
        assert_eq!(
            bounds_slice(nested_quote, nested_quote.find("deep two").unwrap()),
            Some("> > - deep two")
        );

        let fn_list = "[^note]:\n    - item a\n    - item b";
        assert_eq!(bounds_slice(fn_list, 0), None);
        assert_eq!(
            bounds_slice(fn_list, fn_list.find("item a").unwrap()),
            Some("    - item a")
        );
        assert_eq!(
            bounds_slice(fn_list, fn_list.find("item b").unwrap()),
            Some("    - item b")
        );

        let fn_inline_list = "[^note]: - item a\n         - item b";
        assert_eq!(bounds_slice(fn_inline_list, 0), None);
        assert_eq!(
            bounds_slice(fn_inline_list, fn_inline_list.find("item a").unwrap()),
            Some("- item a")
        );
        assert_eq!(
            bounds_slice(fn_inline_list, fn_inline_list.find("item b").unwrap()),
            Some("         - item b")
        );

        let item_blocks = "- # Heading\n  body line\n  > quote 1\n  >\n  > quote 2\n- next";
        assert_eq!(
            bounds_slice(item_blocks, item_blocks.find("Heading").unwrap()),
            Some("- # Heading")
        );
        assert_eq!(
            bounds_slice(item_blocks, item_blocks.find("body").unwrap()),
            Some("  body line")
        );
        assert_eq!(
            bounds_slice(item_blocks, item_blocks.find("quote 1").unwrap()),
            Some("  > quote 1")
        );
        let inner_quote_blank = item_blocks.find("  >\n").unwrap() + 2;
        assert_eq!(bounds_slice(item_blocks, inner_quote_blank), Some("  >"));
        assert_eq!(
            bounds_slice(item_blocks, item_blocks.find("quote 2").unwrap()),
            Some("  > quote 2")
        );
        assert_eq!(
            bounds_slice(item_blocks, item_blocks.find("next").unwrap()),
            Some("- next")
        );
    }

    #[test]
    fn empty_and_marker_only_items_handle_following_blocks_and_sublists() {
        let empty = "-\n- second";
        assert_eq!(bounds_slice(empty, 0), Some("-"));
        assert_eq!(bounds_slice(empty, 4), Some("- second"));

        let next_line_para = "-\n  para text\n- second";
        assert_eq!(bounds_slice(next_line_para, 0), Some("-\n  para text"));
        assert_eq!(
            bounds_slice(next_line_para, next_line_para.find("para").unwrap()),
            Some("-\n  para text")
        );

        let next_line_sublist = "-\n  - child\n- second";
        assert_eq!(bounds_slice(next_line_sublist, 0), Some("-"));
        assert_eq!(
            bounds_slice(next_line_sublist, next_line_sublist.find("child").unwrap()),
            Some("  - child")
        );

        let next_line_quoted_sublist = "-\n  > - child\n- second";
        assert_eq!(bounds_slice(next_line_quoted_sublist, 0), Some("-"));
        assert_eq!(
            bounds_slice(
                next_line_quoted_sublist,
                next_line_quoted_sublist.find("child").unwrap()
            ),
            Some("  > - child")
        );

        let next_line_task = "- [ ]\n  task body\n- second";
        assert_eq!(bounds_slice(next_line_task, 0), Some("- [ ]\n  task body"));
        assert_eq!(
            bounds_slice(next_line_task, next_line_task.find("task").unwrap()),
            Some("- [ ]\n  task body")
        );
    }

    #[test]
    fn non_lists_code_blocks_frontmatter_and_line_endings_behave_cleanly() {
        let fenced = "```md\n- not a list\n- line two\n```";
        assert_eq!(bounds_slice(fenced, fenced.find("not").unwrap()), None);

        let frontmatter = "---\ntags:\n  - rust\n  - tui\n---\n- real item\n- second";
        assert_eq!(
            bounds_slice(frontmatter, frontmatter.find("rust").unwrap()),
            None
        );
        assert_eq!(
            bounds_slice(frontmatter, frontmatter.find("real").unwrap()),
            Some("- real item")
        );

        let rule = "- - -\nnext";
        assert_eq!(bounds_slice(rule, 0), None);

        let non_interrupting = "paragraph\n2. still paragraph";
        assert_eq!(
            bounds_slice(non_interrupting, non_interrupting.find("still").unwrap()),
            None
        );

        let crlf = "- cafe\u{301}\r\n  cont\r\n- next\r\n";
        assert_eq!(bounds_slice(crlf, 2), Some("- cafe\u{301}\r\n  cont"));
        assert_eq!(
            bounds_slice(crlf, crlf.find("next").unwrap()),
            Some("- next")
        );
        // EOF after trailing newline is blank and returns None.
        assert_eq!(bounds_slice(crlf, crlf.len()), None);

        let tabbed = "- parent\n\t- child\n\t- child 2";
        assert_eq!(
            bounds_slice(tabbed, tabbed.find("child").unwrap()),
            Some("\t- child")
        );
    }

    #[test]
    fn code_blocks_and_rules_in_or_before_lists_do_not_bleed_across_newlines() {
        // Indented code block inside a list item includes its trailing newline
        // in the AST range; clicking either item must stay within that item.
        let indented = "-     code\n- next";
        assert_eq!(bounds_slice(indented, 0), Some("-     code"));
        assert_eq!(
            bounds_slice(indented, indented.find("code").unwrap()),
            Some("-     code")
        );
        let next_dash = indented.rfind('-').unwrap();
        assert_eq!(bounds_slice(indented, next_dash), Some("- next"));
        assert_eq!(
            bounds_slice(indented, indented.find("next").unwrap()),
            Some("- next")
        );

        // Same with CRLF line endings.
        let indented_crlf = "-     foo\r\n- next";
        assert_eq!(bounds_slice(indented_crlf, 0), Some("-     foo"));
        assert_eq!(
            bounds_slice(indented_crlf, indented_crlf.rfind('-').unwrap()),
            Some("- next")
        );

        // Indented code followed by another block or nested child inside the
        // same item must not bleed into that following block or child.
        let indented_then_plain = "-     code\n  plain\n- next";
        assert_eq!(bounds_slice(indented_then_plain, 0), Some("-     code"));
        assert_eq!(
            bounds_slice(
                indented_then_plain,
                indented_then_plain.find("plain").unwrap()
            ),
            Some("  plain")
        );
        assert_eq!(
            bounds_slice(indented_then_plain, indented_then_plain.rfind('-').unwrap()),
            Some("- next")
        );

        let indented_then_child = "-     foo\n  - child\n- next";
        assert_eq!(bounds_slice(indented_then_child, 0), Some("-     foo"));
        assert_eq!(
            bounds_slice(
                indented_then_child,
                indented_then_child.find("  - child").unwrap()
            ),
            Some("  - child")
        );
        assert_eq!(
            bounds_slice(indented_then_child, indented_then_child.rfind('-').unwrap()),
            Some("- next")
        );

        // Indented code block as a later child inside a loose item excludes its
        // trailing newline.
        let loose_indented = "- a\n\n      code\n\n- next";
        assert_eq!(bounds_slice(loose_indented, 0), Some("- a"));
        assert_eq!(
            bounds_slice(loose_indented, loose_indented.find("      code").unwrap()),
            Some("      code")
        );
        assert_eq!(
            bounds_slice(loose_indented, loose_indented.rfind('-').unwrap()),
            Some("- next")
        );

        // Unclosed fenced code block inside a list item stops before the next
        // item and lets the next item's marker resolve to the next item.
        let unclosed_fence = "- ```\n  code\n- next";
        assert_eq!(bounds_slice(unclosed_fence, 0), Some("- ```\n  code"));
        assert_eq!(
            bounds_slice(unclosed_fence, unclosed_fence.find("code").unwrap()),
            Some("- ```\n  code")
        );
        assert_eq!(
            bounds_slice(unclosed_fence, unclosed_fence.rfind('-').unwrap()),
            Some("- next")
        );

        // Indented code block directly before a top-level list does not steal
        // the list's opening marker at the shared boundary.
        let code_before_list = "    code\n- item 1\n- item 2";
        let first_dash = code_before_list.find('-').unwrap();
        assert_eq!(bounds_slice(code_before_list, first_dash), Some("- item 1"));
        assert_eq!(
            bounds_slice(code_before_list, code_before_list.find("item 2").unwrap()),
            Some("- item 2")
        );

        // Thematic break inside a list item stays scoped to that item, while
        // `- ---` is itself a top-level thematic break (CommonMark 4.1).
        let rule_in_item = "- ***\n- next";
        assert_eq!(bounds_slice(rule_in_item, 0), Some("- ***"));
        assert_eq!(
            bounds_slice(rule_in_item, rule_in_item.rfind('-').unwrap()),
            Some("- next")
        );
        let top_level_rule = "- ---\n- next";
        assert_eq!(bounds_slice(top_level_rule, 0), None);
        assert_eq!(
            bounds_slice(top_level_rule, top_level_rule.rfind('-').unwrap()),
            Some("- next")
        );
    }
}
