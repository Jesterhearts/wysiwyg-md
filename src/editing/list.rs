use std::ops::Range;

use crop::Rope;
use md_syntax::DocumentTree;
use md_syntax::LeadingListItem;
use md_syntax::LineContainer;
use md_syntax::LineContainerChain;
use md_syntax::LineContainerKind;
use md_syntax::LineListItem;
use md_syntax::ListKind;
use md_syntax::TextRange;
use md_syntax::parse_list_marker;
use md_syntax::rebase_list_item;
use md_syntax::text::advance_columns;
use md_syntax::text::consume_indent;
use md_syntax::thematic_break_marker;

use super::EditDelta;
use super::EditOp;
use super::doc::block_context_at;
use crate::markdown::BlockContext;
use crate::selection::Selection;

pub fn smart_enter(
    text: &Rope,
    selection: Selection,
    newline: &str,
    tree: &DocumentTree,
) -> Option<EditOp> {
    if !selection.range().is_empty() {
        return None;
    }
    let cursor = selection.cursor.min(text.byte_len());
    let context = block_context_at(tree, cursor);
    if context == BlockContext::Suppressed {
        return None;
    }
    let (line_start, line) = markdown_line_at(text, cursor);
    let line_content_end = line_start + line.len();
    let chain = tree.line_containers(TextRange::new(line_start, line_content_end));

    if let Some(started) = chain.innermost_started_container() {
        return match &started.kind {
            LineContainerKind::ListItem(item) => enter_on_started_list_item(
                &chain,
                item,
                started.prefix_end,
                context,
                cursor,
                line_start,
                &line,
                newline,
            ),
            LineContainerKind::BlockQuote { .. } => enter_on_blockquote_line(
                &chain,
                started.prefix_end,
                context,
                cursor,
                line_start,
                &line,
                newline,
            ),
            LineContainerKind::FootnoteDefinition { .. } => {
                active_quote_enter(&chain, cursor, newline)
            }
        };
    }

    if context == BlockContext::FencedCodeOpening {
        return None;
    }
    if let Some(op) = enclosing_list_continuation(&chain, cursor, line_start, &line, newline) {
        return Some(op);
    }
    blank_list_continuation_clear(&chain, cursor, line_start, &line)
}

/// Replaces an empty list entry when pasting a list item whose list type
/// (bullet vs ordered) matches the target entry, rebasing leading blockquote
/// markers and indentation onto the target entry's container prefix.
///
/// # Design and Scope
///
/// This uses straightline line-based container prefix rebasing inside the
/// target container frame (matching `indent_list`) rather than an AST
/// re-serializer:
///
/// - Line 0 replaces the empty entry's marker with the pasted item starting at
///   its marker, preserving the user's pasted marker and text verbatim.
/// - Continuation lines strip up to the copied item's leading blockquote depth
///   and indentation columns (clamping outdented lines at column 0 inside the
///   target container so paste never escapes enclosing lists or blockquotes)
///   and prepend the target entry's container prefix (or quote-only prefix on
///   blank lines inside blockquotes).
/// - Intentional contract boundaries: this does not attempt CommonMark AST
///   isomorphism on contrived multi-block inputs (such as lazy continuations
///   resembling block openers, mixed-indent sibling HTML blocks, or standalone
///   task markers after link definitions), does not rewrite interior `\t`
///   characters when columns shift modulo 4 (matching `indent_list` and
///   ordinary paste, and avoiding corruption of literal tabs inside code blocks
///   or HTML), and does not synthesize closing fences, HTML closing tags, or
///   extra blank lines before existing document content. Normal Markdown rules
///   apply to the resulting text, matching typing or ordinary paste.
pub fn paste_list_item(
    text: &Rope,
    selection: Selection,
    leading: LeadingListItem<'_>,
    newline: &str,
    tree: &DocumentTree,
) -> Option<EditOp> {
    let len = text.byte_len();
    let range = selection.range();
    let start = range.start.min(len);
    let end = range.end.min(len);
    if block_context_at(tree, start) == BlockContext::Suppressed {
        return None;
    }

    let (line_start, line) = markdown_line_at(text, start);
    let line_content_end = line_start + line.len();
    if end > line_content_end {
        return None;
    }

    let chain = tree.line_containers(TextRange::new(line_start, line_content_end));
    let (target_kind, marker_start, prefix_end, target_prefix) =
        match chain.innermost_started_container() {
            Some(LineContainer {
                prefix_end,
                kind: LineContainerKind::ListItem(item),
                ..
            }) => {
                if item.has_content {
                    return None;
                }
                (
                    item.kind,
                    item.marker.start(),
                    *prefix_end,
                    chain.list_item_container_prefix.as_ref()?,
                )
            }
            _ => {
                let pending = chain.pending_empty_list_item.as_ref()?;
                (
                    pending.kind,
                    pending.marker.start(),
                    pending.prefix_end,
                    &pending.container_prefix,
                )
            }
        };
    if !same_list_type(target_kind, leading.kind) || start < prefix_end {
        return None;
    }
    if chain.interrupts_paragraph
        && (leading.is_empty_item
            || matches!(leading.kind, ListKind::Ordered { start, .. } if start != 1))
    {
        return None;
    }
    let after_prefix = &line[prefix_end.saturating_sub(line_start).min(line.len())..];
    if !after_prefix.bytes().all(|b| matches!(b, b' ' | b'\t')) {
        return None;
    }

    let replace_start = marker_start.clamp(line_start, line_content_end);
    let retained_prefix = &line[..replace_start - line_start];
    let replacement = rebase_list_item(leading, target_prefix, newline);
    if composed_first_line_forms_thematic_break(retained_prefix, &replacement, line_start, &chain) {
        return None;
    }
    let next_cursor = replace_start + replacement.len();
    Some(EditOp::single(
        replace_start..line_content_end,
        replacement,
        Selection::at(next_cursor),
    ))
}

/// Returns true if combining `retained_prefix` with the first line of
/// `replacement` turns any active container segment on the line into a
/// CommonMark thematic break (for example pasting `- -` into `- * ` to form
/// `- - -`).
fn composed_first_line_forms_thematic_break(
    retained_prefix: &str,
    replacement: &str,
    line_start: usize,
    chain: &LineContainerChain,
) -> bool {
    let first_line = replacement
        .split(['\n', '\r'])
        .next()
        .unwrap_or(replacement);
    let mut composed = String::with_capacity(retained_prefix.len() + first_line.len());
    composed.push_str(retained_prefix);
    composed.push_str(first_line);

    let checks_as_rule = |abs_offset: usize| {
        let rel = abs_offset.saturating_sub(line_start).min(composed.len());
        thematic_break_marker(&composed[rel..]).is_some()
    };

    chain.containers.iter().any(|c| {
        checks_as_rule(c.line_start)
            || match &c.kind {
                LineContainerKind::ListItem(item) if item.started_on_line => {
                    checks_as_rule(item.marker.start())
                }
                LineContainerKind::BlockQuote { .. } => checks_as_rule(c.prefix_end),
                _ => false,
            }
    })
}

fn same_list_type(
    a: ListKind,
    b: ListKind,
) -> bool {
    matches!(
        (a, b),
        (ListKind::Bullet { .. }, ListKind::Bullet { .. })
            | (ListKind::Ordered { .. }, ListKind::Ordered { .. })
    )
}

#[allow(clippy::too_many_arguments)]
fn enter_on_started_list_item(
    chain: &LineContainerChain,
    item: &LineListItem,
    prefix_end: usize,
    context: BlockContext,
    cursor: usize,
    line_start: usize,
    line: &str,
    newline: &str,
) -> Option<EditOp> {
    if cursor < prefix_end {
        return None;
    }
    let after_prefix = &line[prefix_end.saturating_sub(line_start).min(line.len())..];
    if after_prefix.trim().is_empty() {
        // CommonMark requires horizontal whitespace between a list marker and
        // any same-line task checkbox, so `!item.has_marker_ws` implies the
        // opening line contains only the list marker (any `item.task` belongs
        // to a subsequent line).
        let is_marker_only = !item.has_marker_ws;
        // A marker-only item that already owns content or a checkbox on
        // subsequent lines (`- first\n-\n  second`, `- first\n-\n  [x] task`)
        // is not empty; leave its marker intact so its content is not merged
        // into the previous item.
        if is_marker_only && item.has_content {
            return active_quote_enter(chain, cursor, newline);
        }
        if let Some(continuation) = &chain.previous_sibling_continuation {
            return Some(replace_line(line_start, line.len(), continuation.clone()));
        }
        // Leave standalone marker-only lines (`1.`, `-`) untouched when there
        // is no previous sibling so marker-only opening lines (`1.\n   text`)
        // remain easy to type, while preserving any enclosing blockquote.
        if is_marker_only {
            return active_quote_enter(chain, cursor, newline);
        }
        let keep = empty_keep_prefix(chain, line_start, line);
        return Some(replace_line(line_start, line.len(), keep));
    }
    // On an actual parsed fenced-code opener inside a list (e.g. "- ~~~",
    // "> - ~~~", "- > - ~~~"), continue the active blockquote chain instead of
    // repeating a list marker into the code block, keeping nested blockquote
    // fallbacks consistent across `- > -`, `- > ~~~`, and `- > - ~~~`.
    if context == BlockContext::FencedCodeOpening {
        return active_quote_enter(chain, cursor, newline);
    }
    insert_next_list_item(chain, cursor, line_start, line, newline)
}

fn active_quote_enter(
    chain: &LineContainerChain,
    cursor: usize,
    newline: &str,
) -> Option<EditOp> {
    let last_quote_end = chain
        .containers
        .iter()
        .rev()
        .find(|c| matches!(c.kind, LineContainerKind::BlockQuote { .. }))?
        .prefix_end;
    chain
        .quote_continuation
        .as_deref()
        .filter(|_| cursor >= last_quote_end)
        .map(|quote| insert_continuation(cursor, newline, quote))
}

fn enter_on_blockquote_line(
    chain: &LineContainerChain,
    prefix_end: usize,
    context: BlockContext,
    cursor: usize,
    line_start: usize,
    line: &str,
    newline: &str,
) -> Option<EditOp> {
    if cursor < prefix_end {
        return None;
    }
    let after_prefix = &line[prefix_end.saturating_sub(line_start).min(line.len())..];
    if after_prefix.trim().is_empty() {
        if let Some(op) = blank_list_continuation_clear(chain, cursor, line_start, line) {
            return Some(op);
        }
        let keep = empty_keep_prefix(chain, line_start, line);
        return Some(replace_line(line_start, line.len(), keep));
    }
    if context != BlockContext::FencedCodeOpening
        && let Some(op) = enclosing_list_continuation(chain, cursor, line_start, line, newline)
    {
        return Some(op);
    }
    chain
        .quote_continuation
        .as_deref()
        .map(|quote| insert_continuation(cursor, newline, quote))
}

fn enclosing_list_continuation(
    chain: &LineContainerChain,
    cursor: usize,
    line_start: usize,
    line: &str,
    newline: &str,
) -> Option<EditOp> {
    if !chain.owns_leaf_content {
        return None;
    }
    let item = chain.innermost_list_item()?;
    if item.started_on_line {
        return None;
    }
    let quote_len = chain
        .leading_quote_end
        .saturating_sub(line_start)
        .min(line.len());
    let after_quote = &line[quote_len..];
    let trimmed_start = after_quote.len() - after_quote.trim_start_matches([' ', '\t']).len();
    let trimmed_end = after_quote.trim_end_matches([' ', '\t']).len();
    if trimmed_start >= trimmed_end {
        return None;
    }
    let quote_end = line_start + quote_len;
    let content_start = quote_end + trimmed_start;
    if cursor < content_start || cursor <= quote_end {
        return None;
    }
    insert_next_list_item(chain, cursor, line_start, line, newline)
}

fn leading_list_marker_offset(tail: &str) -> Option<usize> {
    let parsed = parse_list_marker(tail, 0, None)?;
    if thematic_break_marker(&tail[parsed.indent_bytes..]).is_some() {
        return None;
    }
    Some(parsed.indent_bytes)
}

fn insert_next_list_item(
    chain: &LineContainerChain,
    cursor: usize,
    line_start: usize,
    line: &str,
    newline: &str,
) -> Option<EditOp> {
    let tail = &line[cursor.saturating_sub(line_start).min(line.len())..];
    if let Some(marker_rel) = leading_list_marker_offset(tail) {
        let before_marker = chain
            .list_item_container_prefix
            .as_ref()?
            .before_marker
            .as_str();
        let inserted = format!("{newline}{before_marker}");
        let next_cursor = cursor + inserted.len();
        return Some(EditOp::single(
            cursor..cursor + marker_rel,
            inserted,
            Selection::at(next_cursor),
        ));
    }
    let next_prefix = chain.next_list_item_prefix.as_deref()?;
    Some(insert_continuation(cursor, newline, next_prefix))
}

fn blank_list_continuation_clear(
    chain: &LineContainerChain,
    cursor: usize,
    line_start: usize,
    line: &str,
) -> Option<EditOp> {
    let line_content_end = line_start + line.len();
    let quote_len = chain
        .leading_quote_end
        .saturating_sub(line_start)
        .min(line.len());
    // Require `quote_len < line.len()` so lines where a tab immediately after
    // `>` supplies the virtual indent (such as `">\t"`) still exit the
    // blockquote instead of replacing the line with itself.
    if cursor != line_content_end || quote_len >= line.len() || !chain.is_blank_list_continuation {
        return None;
    }
    Some(replace_line(
        line_start,
        line.len(),
        line[..quote_len].to_owned(),
    ))
}

fn empty_keep_prefix(
    chain: &LineContainerChain,
    line_start: usize,
    line: &str,
) -> String {
    let Some(last_idx) = chain.containers.iter().rposition(|c| c.started_on_line()) else {
        return String::new();
    };
    let last = &chain.containers[last_idx];
    let keep_end = match &last.kind {
        LineContainerKind::BlockQuote { .. } => {
            let has_same_line_non_quote = chain.containers[..last_idx].iter().any(|c| {
                matches!(
                    &c.kind,
                    LineContainerKind::ListItem(it) if it.started_on_line
                ) || matches!(
                    &c.kind,
                    LineContainerKind::FootnoteDefinition {
                        started_on_line: true,
                        ..
                    }
                )
            });
            if has_same_line_non_quote {
                last.line_start
            } else {
                line_start
            }
        }
        LineContainerKind::ListItem(_) => match chain.containers[..last_idx]
            .iter()
            .rev()
            .find(|c| c.started_on_line())
        {
            Some(prev) if matches!(prev.kind, LineContainerKind::BlockQuote { .. }) => {
                prev.prefix_end
            }
            Some(_) => last.line_start,
            None => line_start,
        },
        LineContainerKind::FootnoteDefinition { .. } => line_start,
    };
    let keep_len = keep_end.saturating_sub(line_start).min(line.len());
    line[..keep_len].to_owned()
}

fn replace_line(
    line_start: usize,
    line_len: usize,
    replacement: String,
) -> EditOp {
    let next_cursor = line_start + replacement.len();
    EditOp {
        range: line_start..line_start + line_len,
        replacement,
        selection: Selection::at(next_cursor),
        deltas: None,
    }
}

fn insert_continuation(
    cursor: usize,
    newline: &str,
    continuation: &str,
) -> EditOp {
    let inserted = format!("{newline}{continuation}");
    let next_cursor = cursor + inserted.len();
    EditOp {
        range: cursor..cursor,
        replacement: inserted,
        selection: Selection::at(next_cursor),
        deltas: None,
    }
}

fn markdown_line_at(
    text: &Rope,
    offset: usize,
) -> (usize, String) {
    let offset = offset.min(text.byte_len());
    let rope_line_idx = text.line_of_byte(offset);
    if rope_line_idx >= text.line_len() {
        return (text.byte_of_line(rope_line_idx), String::new());
    }
    let rope_line_start = text.byte_of_line(rope_line_idx);
    let raw = text.line(rope_line_idx).to_string();
    let has_crlf = rope_line_start + raw.len() < text.byte_len()
        && text.byte(rope_line_start + raw.len()) == b'\n'
        && raw.ends_with('\r');
    let slice = if has_crlf {
        &raw[..raw.len() - 1]
    } else {
        raw.as_str()
    };
    if !slice.contains('\r') {
        return (rope_line_start, slice.to_owned());
    }
    let rel = (offset - rope_line_start).min(slice.len());
    let start_rel = slice[..rel].rfind('\r').map_or(0, |i| i + 1);
    let end_rel = slice[rel..].find('\r').map_or(slice.len(), |i| rel + i);
    (
        rope_line_start + start_rel,
        slice[start_rel..end_rel].to_owned(),
    )
}

fn split_markdown_lines(block: &str) -> Vec<(&str, &str)> {
    let bytes = block.as_bytes();
    let mut lines = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\r' {
            let end = i;
            let sep_end = if bytes.get(i + 1) == Some(&b'\n') {
                i + 2
            } else {
                i + 1
            };
            lines.push((&block[start..end], &block[end..sep_end]));
            start = sep_end;
            i = sep_end;
        } else if bytes[i] == b'\n' {
            lines.push((&block[start..i], &block[i..i + 1]));
            start = i + 1;
            i += 1;
        } else {
            i += 1;
        }
    }
    if start < bytes.len() || lines.is_empty() {
        lines.push((&block[start..], ""));
    }
    lines
}

pub fn indent_list(
    text: &Rope,
    selection: Selection,
    outdent: bool,
    tree: &DocumentTree,
) -> Option<EditOp> {
    let range = selection.range();
    let len = text.byte_len();
    let start = range.start.min(len);
    let end = range.end.min(len);
    if block_context_at(tree, start) == BlockContext::Suppressed {
        return None;
    }
    let (first_line_start, _) = markdown_line_at(text, start);
    let effective_end =
        if end >= start + 2 && text.byte(end - 1) == b'\n' && text.byte(end - 2) == b'\r' {
            end - 2
        } else if end > start && matches!(text.byte(end - 1), b'\n' | b'\r') {
            end - 1
        } else {
            end
        };
    let (last_line_start, last_line_text) = markdown_line_at(text, effective_end);
    let last_line_end = last_line_start + last_line_text.len();

    let block = text.byte_slice(first_line_start..last_line_end).to_string();
    let md_lines = split_markdown_lines(&block);

    // Query line 0 once to compute the indent step, and on Tab verify that at
    // least one selected line starts an indentable list item (streaming one
    // line at a time so multi-line selections never retain chains for every
    // line). Multi-line selections intentionally shift all selected lines
    // uniformly -- matching paragraphs, headings, and tables -- instead of
    // maintaining a per-line footnote skipping state machine; single-line Tab
    // on a footnote-led line like `[^note]: 10. first` is still declined by
    // `starts_indentable_list_item`.
    let first_chain = tree.line_containers(TextRange::new(
        first_line_start,
        first_line_start + md_lines[0].0.len(),
    ));
    if !outdent && !starts_indentable_list_item(&first_chain) {
        let mut has_list_line = false;
        let mut scan_offset = first_line_start + md_lines[0].0.len() + md_lines[0].1.len();
        for &(line, ending) in &md_lines[1..] {
            let chain = tree.line_containers(TextRange::new(scan_offset, scan_offset + line.len()));
            if starts_indentable_list_item(&chain) {
                has_list_line = true;
                break;
            }
            scan_offset += line.len() + ending.len();
        }
        if !has_list_line {
            return None;
        }
    }

    let step = list_indent_step(&first_chain, outdent);
    let spaces = " ".repeat(step);

    let mut out = String::with_capacity(block.len() + step * 2);
    let mut deltas = Vec::new();
    let mut new_anchor = selection.anchor;
    let mut new_cursor = selection.cursor;
    let mut changed = false;
    let mut line_offset = first_line_start;
    let mut delta: isize = 0;

    for (idx, &(line, ending)) in md_lines.iter().enumerate() {
        let chain_owned;
        let chain = if idx == 0 {
            &first_chain
        } else {
            chain_owned =
                tree.line_containers(TextRange::new(line_offset, line_offset + line.len()));
            &chain_owned
        };
        let quote_len = chain
            .leading_quote_end
            .saturating_sub(line_offset)
            .min(line.len());
        let insert_pos = line_offset + quote_len;

        if !outdent {
            // CommonMark consumes one optional space immediately after `>`
            // as part of the blockquote marker, so add that separator space
            // before `spaces` on compact prefixes like `>1. child`.
            let needs_quote_sep = line[..quote_len].ends_with('>');
            let inserted_len = step + usize::from(needs_quote_sep);
            out.push_str(&line[..quote_len]);
            if needs_quote_sep {
                out.push(' ');
            }
            out.push_str(&spaces);
            out.push_str(&line[quote_len..]);
            changed = true;
            deltas.push(EditDelta {
                start: insert_pos,
                removed_len: 0,
                inserted_len,
            });
            if selection.anchor >= insert_pos {
                new_anchor = new_anchor.saturating_add(inserted_len);
            }
            if selection.cursor >= insert_pos {
                new_cursor = new_cursor.saturating_add(inserted_len);
            }
            delta += inserted_len as isize;
        } else {
            let after_quote = &line[quote_len..];
            let base_col = advance_columns(0, &line[..quote_len]);
            let (remove, _, pad_spaces) = consume_indent(after_quote, base_col, step);
            out.push_str(&line[..quote_len]);
            for _ in 0..pad_spaces {
                out.push(' ');
            }
            out.push_str(&after_quote[remove..]);
            if remove > 0 {
                changed = true;
                deltas.push(EditDelta {
                    start: insert_pos,
                    removed_len: remove,
                    inserted_len: pad_spaces,
                });
                let remove_range = insert_pos..insert_pos + remove;
                new_anchor = shift_after_replace(
                    selection.anchor,
                    new_anchor,
                    &remove_range,
                    pad_spaces,
                    delta,
                );
                new_cursor = shift_after_replace(
                    selection.cursor,
                    new_cursor,
                    &remove_range,
                    pad_spaces,
                    delta,
                );
                delta += pad_spaces as isize - remove as isize;
            }
        }
        out.push_str(ending);
        line_offset += line.len() + ending.len();
    }

    if !changed {
        return None;
    }
    Some(EditOp {
        range: first_line_start..last_line_end,
        replacement: out,
        selection: Selection {
            anchor: new_anchor,
            cursor: new_cursor,
            drag_reveal: None,
        },
        deltas: Some(deltas),
    })
}

/// Returns true when the outermost non-blockquote container starting on this
/// line is a list item. This declines single-line Tab on footnote-led lines
/// such as `[^note]: 10. first`, while still treating `- [^note]: body`,
/// `> - [^note]: body`, and `    - child` inside a footnote as list lines.
fn starts_indentable_list_item(chain: &LineContainerChain) -> bool {
    chain
        .containers
        .iter()
        .find(|c| c.started_on_line() && !matches!(c.kind, LineContainerKind::BlockQuote { .. }))
        .is_some_and(|c| matches!(c.kind, LineContainerKind::ListItem(_)))
}

fn list_indent_step(
    chain: &LineContainerChain,
    outdent: bool,
) -> usize {
    let cur_indent = chain.leading_indent_cols;
    for guide in chain.indent_guides.iter().rev() {
        if !outdent {
            if guide.content_indent_cols > cur_indent {
                return (guide.content_indent_cols - cur_indent).clamp(2, 16);
            }
        } else if guide.item_indent_cols < cur_indent {
            return (cur_indent - guide.item_indent_cols).clamp(1, 16);
        }
    }
    // Without a preceding list guide, use 2 columns for both indent and
    // outdent so wide markers (`10.`, `10. foo`, `-   foo`) stay valid list
    // items (<= 3 leading columns) on Tab and reversing Tab with Shift-Tab on
    // selections like `1. first\n   - child` preserves nesting.
    2
}

fn shift_after_replace(
    original: usize,
    current: usize,
    replaced: &Range<usize>,
    inserted: usize,
    prior_delta: isize,
) -> usize {
    if original <= replaced.start {
        current
    } else if original >= replaced.end {
        current.saturating_add_signed(inserted as isize - replaced.len() as isize)
    } else {
        replaced
            .start
            .saturating_add_signed(prior_delta)
            .saturating_add(inserted)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use crate::document::Document;
    use crate::selection::Selection;
    use crate::tabs::Tab;
    use crate::terminal::event::KeyCode;
    use crate::terminal::event::KeyModifiers;

    #[test]
    fn smart_enter_and_tab_continue_exit_and_indent_lists_and_quotes() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // Unordered list continues on Enter, indents to continue the previous
        // item on a second Enter, and restores the cursor to column 0 on a
        // third Enter.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("list.md".into(), Document::new("- first".into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(7);
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "- first\n- ");
        assert_eq!(editor.tabs[0].selection, Selection::at(10));
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "- first\n  ");
        assert_eq!(editor.tabs[0].selection, Selection::at(10));
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "- first\n");
        assert_eq!(editor.tabs[0].selection, Selection::at(8));

        // Task list continues with an unchecked marker even after a checked
        // item.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "tasks.md".into(),
                Document::new("- [x] done".into()),
            )],
            false,
        );
        editor.tabs[0].selection = Selection::at(10);
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "- [x] done\n- [ ] ");

        // Single-item ordered list starting with `1.` continues auto-numbering,
        // while a sequential list (`1.`, `2.`) increments automatically.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("num.md".into(), Document::new("1. one".into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(6);
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "1. one\n1. ");

        let mut seq_editor = crate::editor::Editor::new(
            vec![Tab::new(
                "seq.md".into(),
                Document::new("1. one\n2. two".into()),
            )],
            false,
        );
        seq_editor.tabs[0].selection = Selection::at(13);
        press(&mut seq_editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(seq_editor.tabs[0].document.source(), "1. one\n2. two\n3. ");

        // Blockquote continues and exits on empty quote line.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("q.md".into(), Document::new("> quote".into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(7);
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "> quote\n> ");
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "> quote\n");

        // Tab indents list items by two spaces and BackTab outdents them.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "indent.md".into(),
                Document::new("- one\n- two".into()),
            )],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 2,
            cursor: 9,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "  - one\n  - two");
        press(&mut editor, KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(editor.tabs[0].document.source(), "- one\n- two");

        // Inside a fenced code block, Enter does not add list prefixes.
        let code = "```\n- item";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("code.md".into(), Document::new(code.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(code.len());
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "```\n- item\n");
    }

    #[test]
    fn list_contained_fenced_code_blocks_disable_smart_enter_and_tab() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 4. List-contained fenced code blocks disable smart Enter and Tab.
        let fenced_in_list = "- ~~~\n  - code";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "code.md".into(),
                Document::new(fenced_in_list.into()),
            )],
            false,
        );
        editor.tabs[0].selection = Selection::at(fenced_in_list.len());
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "- ~~~\n  - code\n");
    }

    #[test]
    fn tab_on_ordered_list_item_indents_to_nest_under_parent() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 5. Tab on ordered list item indents enough columns to nest under
        //    parent.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "ord.md".into(),
                Document::new("1. one\n1. two".into()),
            )],
            false,
        );
        editor.tabs[0].selection = Selection::at(10);
        press(&mut editor, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "1. one\n   1. two");
        let count_lists = |src: &str| {
            let tree = md_syntax::DocumentTree::from_str(src, crate::markdown::md_syntax_options());
            tree.root()
                .walk()
                .filter(|b| b.kind() == md_syntax::SyntaxKind::List)
                .count()
        };
        assert_eq!(count_lists(editor.tabs[0].document.source()), 2);
        press(&mut editor, KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(editor.tabs[0].document.source(), "1. one\n1. two");

        let mut wide_ord = crate::editor::Editor::new(
            vec![Tab::new(
                "wide.md".into(),
                Document::new("10. ten\n1. sub".into()),
            )],
            false,
        );
        wide_ord.tabs[0].selection = Selection::at(11);
        press(&mut wide_ord, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(wide_ord.tabs[0].document.source(), "10. ten\n    1. sub");
        assert_eq!(count_lists(wide_ord.tabs[0].document.source()), 2);
    }

    #[test]
    fn outdent_across_continuation_line_aligns_with_enclosing_parent() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 9. Outdent across a continuation line aligns with the enclosing
        //    parent.
        let cont = "- root\n  - parent\n    continued\n    1. child";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("cont.md".into(), Document::new(cont.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(cont.len());
        press(&mut editor, KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(
            editor.tabs[0].document.source(),
            "- root\n  - parent\n    continued\n  1. child"
        );
    }

    #[test]
    fn enter_on_quoted_and_list_opening_fence_lines() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 10. Enter on the opening fence line of a quoted code block continues
        //     "> ", while list-opened fences do not repeat the list marker.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("qf.md".into(), Document::new("> ~~~".into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(5);
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "> ~~~\n> ");

        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("lf.md".into(), Document::new("- ~~~".into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(5);
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "- ~~~\n");
    }

    #[test]
    fn parsed_fence_context_and_unrelated_paragraph_stop_indent_scan() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 12. Parsed fence context distinguishes task text ("- [x] ~~~") from
        //     real nested fences ("- > ~~~"), and unrelated indented paragraphs
        //     stop the list-indent parent scan.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("tf.md".into(), Document::new("- [x] ~~~".into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(9);
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "- [x] ~~~\n- [ ] ");

        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("nqf.md".into(), Document::new("- > ~~~".into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(7);
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "- > ~~~\n  > ");

        let sep = "10. old\n\n paragraph\n\n- new";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("sep.md".into(), Document::new(sep.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(sep.len());
        press(&mut editor, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(
            editor.tabs[0].document.source(),
            "10. old\n\n paragraph\n\n  - new"
        );
    }

    #[test]
    fn indented_code_and_thematic_breaks_suppress_smart_list_edits() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 2. Indented code and thematic breaks do not trigger smart list
        //    continuation.
        for sample in ["    - code", "- - -"] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("blk.md".into(), Document::new(sample.into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(sample.len());
            press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
            assert_eq!(editor.tabs[0].document.source(), format!("{sample}\n"));
        }
    }

    #[test]
    fn padded_list_markers_compute_actual_content_column() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 3. Padded list markers ("-   parent") compute actual content column
        //    width.
        let padded = "-   parent\n- child";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("pad.md".into(), Document::new(padded.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(padded.len());
        press(&mut editor, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "-   parent\n    - child");
        let tree = md_syntax::DocumentTree::from_str(
            editor.tabs[0].document.source(),
            crate::markdown::md_syntax_options(),
        );
        let list_count = tree
            .root()
            .walk()
            .filter(|b| b.kind() == md_syntax::SyntaxKind::List)
            .count();
        assert_eq!(list_count, 2);
    }

    #[test]
    fn ordered_task_lists_continue_unchecked_and_exit_when_empty() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 4. Ordered task lists continue with an unchecked marker, indent to
        //    continue the previous item on a second Enter, and restore column 0
        //    on a third Enter.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "otask.md".into(),
                Document::new("1. [x] done".into()),
            )],
            false,
        );
        editor.tabs[0].selection = Selection::at(11);
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "1. [x] done\n1. [ ] ");
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "1. [x] done\n   ");
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "1. [x] done\n");
    }

    #[test]
    fn indented_code_block_suppresses_tab_list_indentation() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 4. Indented code block suppresses Tab list-indentation even at column
        //    0.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("ic.md".into(), Document::new("    - code".into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(0);
        press(&mut editor, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "\t    - code");
    }

    #[test]
    fn raw_html_blocks_and_yaml_frontmatter_suppress_smart_list_continuation() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 5. Raw HTML blocks and YAML frontmatter suppress smart list
        //    continuation.
        let html = "<pre>\n- code\n</pre>";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("h.md".into(), Document::new(html.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(html.find("\n</pre>").unwrap());
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "<pre>\n- code\n\n</pre>");

        let fm = "---\ntext: |\n  - code\n---\nbody";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("fm.md".into(), Document::new(fm.into()))],
            false,
        );
        editor.tabs[0].details_open.insert(0, true);
        editor.tabs[0].selection = Selection::at(fm.find("\n---").unwrap());
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            editor.tabs[0].document.source(),
            "---\ntext: |\n  - code\n\n---\nbody"
        );
    }

    #[test]
    fn tab_and_shift_tab_on_multibyte_utf8_list_selection() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 1. Tab/Shift-Tab on a list selection ending in a multibyte UTF-8
        //    character does not panic.
        let utf8_list = "- 界";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("u.md".into(), Document::new(utf8_list.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 0,
            cursor: utf8_list.len(),
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "  - 界");
        press(&mut editor, KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(editor.tabs[0].document.source(), "- 界");
    }

    #[test]
    fn outdenting_tab_indented_child_removes_only_parent_columns() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 4. Outdenting a tab-indented child under a 2-space parent removes
        //    only 2 columns.
        let tab_list = "- outer\n  - parent\n\t- child";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("tl.md".into(), Document::new(tab_list.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(tab_list.len());
        press(&mut editor, KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(
            editor.tabs[0].document.source(),
            "- outer\n  - parent\n  - child"
        );
    }

    #[test]
    fn empty_task_marker_without_trailing_space_clears_on_enter() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 5. Empty task marker without trailing space clears cleanly on Enter.
        for marker in ["- [ ]\n", "- [~]\n", "- [/]\n", "- [-]\n"] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("et.md".into(), Document::new(marker.into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(5);
            press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
            assert_eq!(editor.tabs[0].document.source(), "\n");
        }

        // Partial and canceled task items continue with an unchecked marker.
        for (line, expected) in [
            ("- [~] wip", "- [~] wip\n- [ ] "),
            ("- [/] wip", "- [/] wip\n- [ ] "),
            ("- [-] dropped", "- [-] dropped\n- [ ] "),
            ("1. [~] step", "1. [~] step\n1. [ ] "),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("pt.md".into(), Document::new(line.into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(line.len());
            press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
            assert_eq!(editor.tabs[0].document.source(), expected);
        }
    }

    #[test]
    fn smart_enter_continues_innermost_nested_container() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 3. Smart Enter continues the innermost container when multiple
        //    containers start on the same line, indenting enclosing list
        //    markers cleanly.
        for (initial, expected) in [
            ("- - first", "- - first\n  - "),
            ("- > quote", "- > quote\n  > "),
            ("1. - first", "1. - first\n   - "),
            ("10. - [x] done", "10. - [x] done\n    - [ ] "),
            ("> - - first", "> - - first\n>   - "),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("ne.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(initial.len());
            press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
            assert_eq!(editor.tabs[0].document.source(), expected, "{initial:?}");
        }
    }

    #[test]
    fn smart_enter_and_list_indent_suppressed_in_multiline_inline_code() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 2. Smart Enter and list indentation are suppressed inside multiline
        //    inline code spans (`first\n2. second`).
        let code_doc = "`first\n2. second`";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("mic.md".into(), Document::new(code_doc.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(code_doc.len() - 1);
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "`first\n2. second\n`");

        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("mic2.md".into(), Document::new(code_doc.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(code_doc.len() - 1);
        press(&mut editor, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "`first\n2. second\t`");
    }

    #[test]
    fn non_list_numbered_or_empty_marker_after_paragraph_not_continued() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 1. Non-list numbered or empty marker lines following a paragraph do
        //    not delete literal text or insert list continuations on Enter.
        for (initial, expected) in [
            ("paragraph\n2. ", "paragraph\n2. \n"),
            ("paragraph\n2. text", "paragraph\n2. text\n"),
            ("paragraph\n- ", "paragraph\n- \n"),
            ("> paragraph\n> 2. ", "> paragraph\n> 2. \n> "),
            ("1. first\n2. ", "1. first\n   "),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("np.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(initial.len());
            press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
            assert_eq!(editor.tabs[0].document.source(), expected, "{initial:?}");
        }
    }

    #[test]
    fn list_indented_blockquotes_continue_and_exit_cleanly() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 3. List-indented blockquotes (`10. parent\n    > - item`) continue on
        //    Enter and indent/outdent on Tab/Shift-Tab, while lazy non-quote
        //    lines after a paragraph are left untouched.
        let list_quote = "10. parent\n    > - item";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("lq1.md".into(), Document::new(list_quote.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(list_quote.len());
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            editor.tabs[0].document.source(),
            "10. parent\n    > - item\n    > - "
        );

        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("lq2.md".into(), Document::new(list_quote.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(list_quote.len());
        press(&mut editor, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(
            editor.tabs[0].document.source(),
            "10. parent\n    >   - item"
        );
        press(&mut editor, KeyCode::BackTab, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), list_quote);

        let nested_lq = "> 10. parent\n>     > - item";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("lq3.md".into(), Document::new(nested_lq.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(nested_lq.len());
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            editor.tabs[0].document.source(),
            "> 10. parent\n>     > - item\n>     > - "
        );

        let lazy_quote = "paragraph\n    > lazy";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("lq4.md".into(), Document::new(lazy_quote.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(lazy_quote.len());
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "paragraph\n    > lazy\n");

        // 4. Trailing spaces on the closing line of a multiline inline code
        //    span still suppress Shift-Tab outdenting.
        let trail_code = "a `b\n    c`   ";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("tc.md".into(), Document::new(trail_code.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(trail_code.len());
        press(&mut editor, KeyCode::BackTab, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), trail_code);

        // 5. Quote marker batches align to complete lines when an enclosing
        //    quoted ordered list item crosses the 4 KiB batch boundary.
        let long_item = format!("    > 10. {}\n", "x".repeat(4086));
        assert_eq!(long_item.len(), 4097);
        let doc = format!("10. outer\n{long_item}    >     cont\n    > - child");
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("qb.md".into(), Document::new(doc.clone()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(doc.len());
        press(&mut editor, KeyCode::Tab, KeyModifiers::NONE);
        assert!(
            editor.tabs[0]
                .document
                .source()
                .ends_with("    >     - child"),
            "expected 4-space indent matching `10. `, got tail: {:?}",
            &editor.tabs[0].document.source()[doc.len() - 25..]
        );

        // 6. Quote marker batch alignment snaps to a UTF-8 char boundary when
        //    `prev_start - 4096` lands inside a multibyte character.
        let utf8_batch = format!("\u{00e9}{}\n> - first\n>   - second", "a".repeat(4094));
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("ub.md".into(), Document::new(utf8_batch.clone()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(utf8_batch.len());
        press(&mut editor, KeyCode::BackTab, KeyModifiers::NONE);
        assert!(
            editor.tabs[0]
                .document
                .source()
                .ends_with("> - first\n> - second")
        );
    }

    #[test]
    fn smart_enter_continues_multiline_formatted_list_items() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        for (initial, expected) in [
            // Bullet, ordered, and task items with indented continuation lines.
            ("- first\n  continued", "- first\n  continued\n- "),
            ("* first\n  continued", "* first\n  continued\n* "),
            ("+ first\n  continued", "+ first\n  continued\n+ "),
            ("1. first\n   continued", "1. first\n   continued\n1. "),
            (
                "1. first\n   second\n   third",
                "1. first\n   second\n   third\n1. ",
            ),
            ("10) first\n    continued", "10) first\n    continued\n11) "),
            ("- [x] done\n  details", "- [x] done\n  details\n- [ ] "),
            (
                "1. [x] done\n   details",
                "1. [x] done\n   details\n1. [ ] ",
            ),
            // Hard line breaks and multi-paragraph loose list items.
            ("1. first  \n   continued", "1. first  \n   continued\n1. "),
            ("1. first\\\n   continued", "1. first\\\n   continued\n1. "),
            (
                "1. first paragraph\n\n   second paragraph",
                "1. first paragraph\n\n   second paragraph\n1. ",
            ),
            // Inline formatting spanning lines, trailing spaces, marker-only
            // first line, tab separator, and literal numbered continuation.
            (
                "1. **bold first\n   bold second**",
                "1. **bold first\n   bold second**\n1. ",
            ),
            ("1. first\n   second   ", "1. first\n   second   \n1. "),
            ("1.\n   indented text", "1.\n   indented text\n1. "),
            ("1.\tfirst\n\tcontinued", "1.\tfirst\n\tcontinued\n1.\t"),
            (
                "- first\n  2. literal text",
                "- first\n  2. literal text\n- ",
            ),
            // Lazy continuation line (less indent than content_col).
            ("1. first\n  continued", "1. first\n  continued\n1. "),
            ("1. first\ncontinued", "1. first\ncontinued\n1. "),
            // Headings and link definitions inside list items.
            ("1. first\n   # heading", "1. first\n   # heading\n1. "),
            ("1. Heading\n   ===", "1. Heading\n   ===\n1. "),
            // CRLF line endings.
            (
                "1. first\r\n   continued",
                "1. first\r\n   continued\r\n1. ",
            ),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("ml.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(initial.len());
            press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
            assert_eq!(editor.tabs[0].document.source(), expected, "{initial:?}");
        }

        // Pressing Enter a second time on the newly inserted empty list item
        // indents to continue the previous item, and a third Enter restores the
        // cursor to the beginning of the line.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "exit.md".into(),
                Document::new("1. first\n   continued".into()),
            )],
            false,
        );
        editor.tabs[0].selection = Selection::at(21);
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            editor.tabs[0].document.source(),
            "1. first\n   continued\n1. "
        );
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            editor.tabs[0].document.source(),
            "1. first\n   continued\n   "
        );
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "1. first\n   continued\n");

        // Pressing Enter in the middle of a continuation line splits it into
        // the next list item.
        let split_doc = "1. first\n   second";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("split.md".into(), Document::new(split_doc.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(split_doc.find("ond").unwrap());
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "1. first\n   sec\n1. ond");

        // Shift+Enter bypasses smart continuation on continuation lines.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("shift.md".into(), Document::new(split_doc.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(split_doc.len());
        press(&mut editor, KeyCode::Enter, KeyModifiers::SHIFT);
        assert_eq!(editor.tabs[0].document.source(), "1. first\n   second\n");
    }

    #[test]
    fn smart_enter_nested_and_quoted_multiline_list_items() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        for (initial, expected) in [
            // Nested list continuation vs outer list continuation after
            // sublist.
            (
                "- outer\n  1. inner\n     inner cont",
                "- outer\n  1. inner\n     inner cont\n  1. ",
            ),
            (
                "- outer\n  1. inner\n\n  outer para 2",
                "- outer\n  1. inner\n\n  outer para 2\n- ",
            ),
            // Multiple containers starting on the same opening line.
            (
                "10. - [x] done\n    continued",
                "10. - [x] done\n    continued\n    - [ ] ",
            ),
            (
                "10. - first\n\n    outer cont",
                "10. - first\n\n    outer cont\n11. ",
            ),
            (
                "> - - first\n>     continued",
                "> - - first\n>     continued\n>   - ",
            ),
            // Lists inside blockquotes.
            (
                "> 1. first\n>    continued",
                "> 1. first\n>    continued\n> 1. ",
            ),
            (
                "> 1. first\n>\n>    second para",
                "> 1. first\n>\n>    second para\n> 1. ",
            ),
            (">1. first\n>   continued", ">1. first\n>   continued\n>1. "),
            (
                "10. parent\n    > - item\n    >   continued",
                "10. parent\n    > - item\n    >   continued\n    > - ",
            ),
            (
                "> 10. parent\n>     > - item\n>     >   continued",
                "> 10. parent\n>     > - item\n>     >   continued\n>     > - ",
            ),
            (
                "> 1. > - first\n>    >   continued",
                "> 1. > - first\n>    >   continued\n>    > - ",
            ),
            // List inside a footnote definition (4-column footnote continuation
            // indent regardless of label length).
            (
                "[^1]:\n    1. first\n       continued",
                "[^1]:\n    1. first\n       continued\n    1. ",
            ),
            (
                "[^1]: 1. first\n       continued",
                "[^1]: 1. first\n       continued\n    1. ",
            ),
            (
                "[^note]: 1. first\n       continued",
                "[^note]: 1. first\n       continued\n    1. ",
            ),
            (
                "> [^note]: 1. first\n>        continued",
                "> [^note]: 1. first\n>        continued\n>     1. ",
            ),
            (
                "[^note]: 10. - first\n        continued",
                "[^note]: 10. - first\n        continued\n        - ",
            ),
            (
                "- outer\n  [^note]: - inner\n        continued",
                "- outer\n  [^note]: - inner\n        continued\n      - ",
            ),
            // Tab-indented nested quote after an ancestor that shifts column
            // alignment preserves visual column width as spaces.
            (
                "[^n]: >\t  - first\n    >     continued",
                "[^n]: >\t  - first\n    >     continued\n    >   - ",
            ),
            (
                "   >- >\t- first\n>   >   continued",
                "   >- >\t- first\n>   >   continued\n>   > - ",
            ),
            // Standalone carriage returns and 9-digit ordered list limit.
            (
                "  # heading\r- first\n  continued",
                "  # heading\r- first\n  continued\n- ",
            ),
            (
                "999999999. first\n           continued",
                "999999999. first\n           continued\n999999999. ",
            ),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("nq.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(initial.len());
            press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
            assert_eq!(editor.tabs[0].document.source(), expected, "{initial:?}");
        }

        // Verify footnote same-line list continuation creates a sibling list
        // item inside the footnote rather than nesting inside item 1, and that
        // the clamped 9-digit ordered marker remains a valid list item that
        // exits cleanly on a second Enter.
        let mut fn_editor = crate::editor::Editor::new(
            vec![Tab::new(
                "fn.md".into(),
                Document::new("[^note]: 1. first\n       continued".into()),
            )],
            false,
        );
        fn_editor.tabs[0].selection = Selection::at(fn_editor.tabs[0].document.source().len());
        press(&mut fn_editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            fn_editor.tabs[0].document.source(),
            "[^note]: 1. first\n       continued\n    1. "
        );
        let parsed = md_syntax::DocumentTree::from_str(
            fn_editor.tabs[0].document.source(),
            crate::markdown::md_syntax_options(),
        );
        let fn_def = parsed
            .root()
            .child(0)
            .expect("expected footnote definition");
        assert_eq!(fn_def.kind(), md_syntax::SyntaxKind::FootnoteDefinition);
        let list = fn_def.child(0).expect("expected list inside footnote");
        assert_eq!(list.kind(), md_syntax::SyntaxKind::List);
        assert_eq!(list.child_count(), 2);

        // Verify tab-indented nested quote inside a footnote produces a sibling
        // list item rather than a Setext heading, indents on a second Enter,
        // and restores the quote prefix on a third Enter.
        let tab_fn = "[^n]: >\t  - first\n    >     continued";
        let mut tab_fn_editor = crate::editor::Editor::new(
            vec![Tab::new("tfn.md".into(), Document::new(tab_fn.into()))],
            false,
        );
        tab_fn_editor.tabs[0].selection = Selection::at(tab_fn.len());
        press(&mut tab_fn_editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            tab_fn_editor.tabs[0].document.source(),
            "[^n]: >\t  - first\n    >     continued\n    >   - "
        );
        press(&mut tab_fn_editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            tab_fn_editor.tabs[0].document.source(),
            "[^n]: >\t  - first\n    >     continued\n    >     "
        );
        press(&mut tab_fn_editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            tab_fn_editor.tabs[0].document.source(),
            "[^n]: >\t  - first\n    >     continued\n    > "
        );

        let max_doc = "999999999. first\n           continued";
        let mut max_editor = crate::editor::Editor::new(
            vec![Tab::new("max.md".into(), Document::new(max_doc.into()))],
            false,
        );
        max_editor.tabs[0].selection = Selection::at(max_doc.len());
        press(&mut max_editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            max_editor.tabs[0].document.source(),
            "999999999. first\n           continued\n999999999. "
        );
        press(&mut max_editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            max_editor.tabs[0].document.source(),
            "999999999. first\n           continued\n           "
        );
        press(&mut max_editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            max_editor.tabs[0].document.source(),
            "999999999. first\n           continued\n"
        );
    }

    #[test]
    fn smart_enter_does_not_continue_list_on_blank_suppressed_or_inner_container_lines() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        for (initial, cursor, expected) in [
            // Blank lines inside or after a list item do not insert a new list
            // marker; matching continuation indentation clears back to column 0
            // (or the enclosing blockquote prefix).
            ("1. first\n   ", None, "1. first\n"),
            ("1. first\n\n   second", Some(9), "1. first\n\n\n   second"),
            (
                "1. first\n   \n   second",
                Some(12),
                "1. first\n\n   second",
            ),
            // Non-matching indentation on a blank line still inserts a newline.
            ("1. first\n ", None, "1. first\n \n"),
            ("1. first\n      ", None, "1. first\n      \n"),
            ("paragraph\n  ", None, "paragraph\n  \n"),
            // Cursor before end of continuation spaces still inserts a newline.
            ("1. first\n   ", Some(9), "1. first\n\n   "),
            ("1. first\n   ", Some(11), "1. first\n  \n "),
            // Cursor in leading indent or col 0 of unindented lazy line.
            ("1. first\n   second", Some(9), "1. first\n\n   second"),
            ("1. first\n   second", Some(11), "1. first\n  \n second"),
            ("1. first\nsecond", Some(9), "1. first\n\nsecond"),
            // Empty quoted line exits the quote; continuation-indented quoted
            // line clears back to the quote prefix first.
            ("> 1. first\n> ", None, "> 1. first\n"),
            ("> 1. first\n>  ", None, "> 1. first\n"),
            ("> 1. first\n>    ", None, "> 1. first\n> "),
            // Dropping the enclosing quote marker does not re-insert a quoted
            // list entry or clear list indentation.
            ("> 1. first\nsecond", None, "> 1. first\nsecond\n"),
            ("> 1. first\n   ", None, "> 1. first\n   \n"),
            // Nested blockquote inside a list continues the quote, not the
            // list.
            (
                "1. first\n   > quoted",
                None,
                "1. first\n   > quoted\n   > ",
            ),
            (
                "1. first\n   > quoted\n   lazy quote",
                None,
                "1. first\n   > quoted\n   lazy quote\n",
            ),
            // Fenced code opener, code body, HTML, thematic break, table,
            // multiline code span, and footnote def inside list items.
            ("1. first\n   ~~~", None, "1. first\n   ~~~\n"),
            ("> 1. first\n>    ~~~", None, "> 1. first\n>    ~~~\n> "),
            (
                "1. first\n   ~~~\n   code",
                None,
                "1. first\n   ~~~\n   code\n",
            ),
            (
                "1. first\n\n       indented code",
                None,
                "1. first\n\n       indented code\n",
            ),
            (
                "1. first\n   <pre>\n   html",
                None,
                "1. first\n   <pre>\n   html\n",
            ),
            ("1. first\n\n   ---", None, "1. first\n\n   ---\n"),
            (
                "1. intro\n   | a | b |\n   | - | - |\n   | 1 | 2 |",
                None,
                "1. intro\n   | a | b |\n   | - | - |\n   | 1 | 2 |\n",
            ),
            ("1. `code\n   second`", None, "1. `code\n   second`\n"),
            (
                "- first\n  `code\r  continue`",
                Some(22),
                "- first\n  `code\r  cont\ninue`",
            ),
            (
                "1. first\n   [^1]: note\n         cont",
                None,
                "1. first\n   [^1]: note\n         cont\n",
            ),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("neg.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(cursor.unwrap_or(initial.len()));
            press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
            assert_eq!(editor.tabs[0].document.source(), expected, "{initial:?}");
        }

        // A paragraph after a table inside the same list item still continues
        // the list item.
        let after_table = "1. intro\n   | a | b |\n   | - | - |\n   | 1 | 2 |\n\n   after table";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("at.md".into(), Document::new(after_table.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(after_table.len());
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            editor.tabs[0].document.source(),
            format!("{after_table}\n1. ")
        );
    }

    #[test]
    fn empty_list_item_enter_indents_previous_item_and_third_enter_resets_line() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 1. Standard unordered, ordered, multi-digit ordered, task, nested,
        //    padded, tab-indented, and footnoted lists: Enter 1 inserts the
        //    next list marker; Enter 2 replaces the empty marker with
        //    continuation indentation matching the previous item; Enter 3
        //    restores the cursor to the beginning of the line; Enter 4 inserts
        //    a normal blank line.
        for (initial, after_1, after_2, after_3) in [
            ("- first", "- first\n- ", "- first\n  ", "- first\n"),
            ("* first", "* first\n* ", "* first\n  ", "* first\n"),
            ("+ first", "+ first\n+ ", "+ first\n  ", "+ first\n"),
            ("1. first", "1. first\n1. ", "1. first\n   ", "1. first\n"),
            ("1) first", "1) first\n1) ", "1) first\n   ", "1) first\n"),
            ("9. nine", "9. nine\n10. ", "9. nine\n   ", "9. nine\n"),
            ("10. ten", "10. ten\n11. ", "10. ten\n    ", "10. ten\n"),
            (
                "100. hundred",
                "100. hundred\n101. ",
                "100. hundred\n     ",
                "100. hundred\n",
            ),
            (
                "- [x] done",
                "- [x] done\n- [ ] ",
                "- [x] done\n  ",
                "- [x] done\n",
            ),
            (
                "10. [x] done",
                "10. [x] done\n11. [ ] ",
                "10. [x] done\n    ",
                "10. [x] done\n",
            ),
            (
                "-   padded",
                "-   padded\n- ",
                "-   padded\n    ",
                "-   padded\n",
            ),
            (
                "1.\tfirst",
                "1.\tfirst\n1.\t",
                "1.\tfirst\n    ",
                "1.\tfirst\n",
            ),
            (" - lead", " - lead\n - ", " - lead\n   ", " - lead\n"),
            (
                "- outer\n  - inner",
                "- outer\n  - inner\n  - ",
                "- outer\n  - inner\n    ",
                "- outer\n  - inner\n",
            ),
            (
                "1. outer\n   1. inner",
                "1. outer\n   1. inner\n   1. ",
                "1. outer\n   1. inner\n      ",
                "1. outer\n   1. inner\n",
            ),
            (
                "- - first",
                "- - first\n  - ",
                "- - first\n    ",
                "- - first\n",
            ),
            (
                "1. - first",
                "1. - first\n   - ",
                "1. - first\n     ",
                "1. - first\n",
            ),
            (
                "- outer\n\t- inner",
                "- outer\n\t- inner\n\t- ",
                "- outer\n\t- inner\n\t  ",
                "- outer\n\t- inner\n",
            ),
            (
                "[^note]: 1. first\n       continued",
                "[^note]: 1. first\n       continued\n    1. ",
                "[^note]: 1. first\n       continued\n       ",
                "[^note]: 1. first\n       continued\n",
            ),
            (
                "1. first\r\n   continued",
                "1. first\r\n   continued\r\n1. ",
                "1. first\r\n   continued\r\n   ",
                "1. first\r\n   continued\r\n",
            ),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("list.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(initial.len());

            press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
            assert_eq!(
                editor.tabs[0].document.source(),
                after_1,
                "press 1 for {initial:?}"
            );
            assert_eq!(editor.tabs[0].selection, Selection::at(after_1.len()));

            press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
            assert_eq!(
                editor.tabs[0].document.source(),
                after_2,
                "press 2 for {initial:?}"
            );
            assert_eq!(editor.tabs[0].selection, Selection::at(after_2.len()));

            press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
            assert_eq!(
                editor.tabs[0].document.source(),
                after_3,
                "press 3 for {initial:?}"
            );
            assert_eq!(editor.tabs[0].selection, Selection::at(after_3.len()));

            let nl = if initial.contains("\r\n") {
                "\r\n"
            } else {
                "\n"
            };
            press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
            assert_eq!(
                editor.tabs[0].document.source(),
                format!("{after_3}{nl}"),
                "press 4 for {initial:?}"
            );
        }

        // 2. Typing manual continuation text after Enter 2 keeps the line
        //    inside the previous list item so the next Enter starts item 2.
        let mut manual = crate::editor::Editor::new(
            vec![Tab::new("m.md".into(), Document::new("- first".into()))],
            false,
        );
        manual.tabs[0].selection = Selection::at(7);
        press(&mut manual, KeyCode::Enter, KeyModifiers::NONE);
        press(&mut manual, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(manual.tabs[0].document.source(), "- first\n  ");
        for ch in "wrapped".chars() {
            press(&mut manual, KeyCode::Char(ch), KeyModifiers::NONE);
        }
        assert_eq!(manual.tabs[0].document.source(), "- first\n  wrapped");
        press(&mut manual, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(manual.tabs[0].document.source(), "- first\n  wrapped\n- ");

        // 3. Quoted lists keep the blockquote prefix on Enter 3 and exit the
        //    blockquote on Enter 4.
        for (initial, after_1, after_2, after_3, after_4) in [
            (
                "> - first",
                "> - first\n> - ",
                "> - first\n>   ",
                "> - first\n> ",
                "> - first\n",
            ),
            (
                "> 1. first",
                "> 1. first\n> 1. ",
                "> 1. first\n>    ",
                "> 1. first\n> ",
                "> 1. first\n",
            ),
            (
                ">1. first",
                ">1. first\n>1. ",
                ">1. first\n>    ",
                ">1. first\n> ",
                ">1. first\n",
            ),
            (
                ">- first",
                ">- first\n>- ",
                ">- first\n>   ",
                ">- first\n> ",
                ">- first\n",
            ),
            (
                ">>- first",
                ">>- first\n>>- ",
                ">>- first\n>>   ",
                ">>- first\n>> ",
                ">>- first\n",
            ),
            (
                "> > - first",
                "> > - first\n> > - ",
                "> > - first\n> >   ",
                "> > - first\n> > ",
                "> > - first\n",
            ),
            (
                "10. parent\n    > - item",
                "10. parent\n    > - item\n    > - ",
                "10. parent\n    > - item\n    >   ",
                "10. parent\n    > - item\n    > ",
                "10. parent\n    > - item\n",
            ),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("q.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(initial.len());

            for (step, expected) in [(1, after_1), (2, after_2), (3, after_3), (4, after_4)] {
                press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
                assert_eq!(
                    editor.tabs[0].document.source(),
                    expected,
                    "step {step} for {initial:?}"
                );
                assert_eq!(editor.tabs[0].selection, Selection::at(expected.len()));
            }
        }

        // Verify compact quote markers (`>- first`, `>1. first`) emit the
        // blockquote's optional separator space so nested items typed after
        // Enter 2 stay nested inside the previous list item rather than
        // becoming siblings.
        for initial in [">- first", ">1. first"] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("cq.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(initial.len());
            press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
            press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
            for ch in "- child".chars() {
                press(&mut editor, KeyCode::Char(ch), KeyModifiers::NONE);
            }
            let parsed = md_syntax::DocumentTree::from_str(
                editor.tabs[0].document.source(),
                crate::markdown::md_syntax_options(),
            );
            let quote = parsed
                .root()
                .child(0)
                .unwrap_or_else(|| panic!("expected blockquote for {initial:?}"));
            assert_eq!(quote.kind(), md_syntax::SyntaxKind::BlockQuote);
            let list = quote
                .child(0)
                .unwrap_or_else(|| panic!("expected outer list for {initial:?}"));
            assert_eq!(list.kind(), md_syntax::SyntaxKind::List);
            assert_eq!(
                list.child_count(),
                1,
                "expected nested child, not sibling for {initial:?}"
            );
            assert!(
                list.child(0)
                    .unwrap()
                    .children()
                    .iter()
                    .any(|b| b.kind() == md_syntax::SyntaxKind::List),
                "expected nested list inside first item for {initial:?}"
            );
        }
    }

    #[test]
    fn empty_list_item_continuation_handles_middle_edits_loose_lists_and_boundaries() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // Editing in the middle of a list inserts continuation indent and
        // resets cleanly without touching the following sibling item.
        let mid = "- first\n- second";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("mid.md".into(), Document::new(mid.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(7);
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "- first\n- \n- second");
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "- first\n  \n- second");
        assert_eq!(editor.tabs[0].selection, Selection::at(10));
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "- first\n\n- second");
        assert_eq!(editor.tabs[0].selection, Selection::at(8));

        // Editing line 1 of a multiline list item produces a continuation
        // indent line before the existing continuation line, and Enter 3 clears
        // it back to column 0.
        let ml = "1. first\n   second";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("ml.md".into(), Document::new(ml.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(8);
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "1. first\n1. \n   second");
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "1. first\n   \n   second");
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "1. first\n\n   second");
        assert_eq!(editor.tabs[0].selection, Selection::at(9));

        // Loose list items (blank line between items) still find the previous
        // sibling and clear back to column 0.
        let loose = "- first\n\n- ";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("loose.md".into(), Document::new(loose.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(loose.len());
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "- first\n\n  ");
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "- first\n\n");

        // Outdenting a nested empty item to a sibling of the outer list matches
        // the outer item's indentation instead of the inner sublist.
        let after_sub = "- outer\n  - inner\n- ";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("sub.md".into(), Document::new(after_sub.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(after_sub.len());
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "- outer\n  - inner\n  ");
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "- outer\n  - inner\n");

        // Standalone CR line endings work through both Press 2 and Press 3.
        let cr = "1. first\r2. ";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("cr.md".into(), Document::new(cr.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(cr.len());
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "1. first\r   ");
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "1. first\r");

        // Marker-only empty list items without trailing whitespace (`1.
        // first\n2.`, `- first\n-`, `> 1. first\n> 2.`) also indent to continue
        // the previous item and clear on the next Enter.
        for (initial, after_enter, after_next) in [
            ("1. first\n2.", "1. first\n   ", "1. first\n"),
            ("- first\n-", "- first\n  ", "- first\n"),
            ("1. first\n\n2.", "1. first\n\n   ", "1. first\n\n"),
            (
                "- outer\n  - inner\n  -",
                "- outer\n  - inner\n    ",
                "- outer\n  - inner\n",
            ),
            ("> 1. first\n> 2.", "> 1. first\n>    ", "> 1. first\n> "),
            (">1. first\n>2.", ">1. first\n>    ", ">1. first\n> "),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("mo.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(initial.len());
            press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
            assert_eq!(
                editor.tabs[0].document.source(),
                after_enter,
                "enter 1 for {initial:?}"
            );
            assert_eq!(editor.tabs[0].selection, Selection::at(after_enter.len()));
            press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
            assert_eq!(
                editor.tabs[0].document.source(),
                after_next,
                "enter 2 for {initial:?}"
            );
            assert_eq!(editor.tabs[0].selection, Selection::at(after_next.len()));
        }

        // Cursor before the end of a marker-only item splits normally, and a
        // standalone marker-only first item inserts a normal newline so
        // marker-only opening lines (`1.\n   text`) remain possible.
        let mut split_marker = crate::editor::Editor::new(
            vec![Tab::new(
                "sm.md".into(),
                Document::new("1. first\n2.".into()),
            )],
            false,
        );
        split_marker.tabs[0].selection = Selection::at(10);
        press(&mut split_marker, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(split_marker.tabs[0].document.source(), "1. first\n2\n.");

        for standalone in ["1.", "-"] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("sa.md".into(), Document::new(standalone.into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(standalone.len());
            press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
            assert_eq!(
                editor.tabs[0].document.source(),
                format!("{standalone}\n"),
                "{standalone:?}"
            );
        }

        // Empty list items without a continuable previous sibling clear
        // immediately using `empty_keep`.
        for (initial, expected) in [
            ("- ", ""),
            ("1. ", ""),
            ("> - ", "> "),
            ("- - ", "- "),
            ("- outer\n\n  - ", "- outer\n\n"),
            // An empty marker immediately after a paragraph cannot interrupt it
            // in CommonMark, so it stays a continuation line of `- outer`.
            ("- outer\n  - ", "- outer\n  - \n- "),
            ("- first\n* ", "- first\n"),
            ("1. first\n2) ", "1. first\n"),
            ("- first\n\nparagraph\n\n- ", "- first\n\nparagraph\n\n"),
            // CommonMark 5.2: an empty list item cannot continue across a blank
            // line.
            ("- \n\n- ", "- \n\n"),
            // Inner empty item on the same line as a sibling marker strips the
            // inner marker first.
            ("1. first\n2. - ", "1. first\n2. "),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("nosib.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(initial.len());
            press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
            assert_eq!(editor.tabs[0].document.source(), expected, "{initial:?}");
        }

        // Shift+Enter bypasses continuation indent and blank-line clearing.
        let mut shift = crate::editor::Editor::new(
            vec![Tab::new(
                "shift.md".into(),
                Document::new("- first\n- ".into()),
            )],
            false,
        );
        shift.tabs[0].selection = Selection::at(10);
        press(&mut shift, KeyCode::Enter, KeyModifiers::SHIFT);
        assert_eq!(shift.tabs[0].document.source(), "- first\n- \n");

        // Undo steps cleanly backward through Enter 3 -> Enter 2 -> Enter 1 ->
        // initial text.
        let mut undo = crate::editor::Editor::new(
            vec![Tab::new("undo.md".into(), Document::new("1. one".into()))],
            false,
        );
        undo.tabs[0].selection = Selection::at(6);
        press(&mut undo, KeyCode::Enter, KeyModifiers::NONE);
        press(&mut undo, KeyCode::Enter, KeyModifiers::NONE);
        press(&mut undo, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(undo.tabs[0].document.source(), "1. one\n");
        press(&mut undo, KeyCode::Char('z'), KeyModifiers::CONTROL);
        assert_eq!(undo.tabs[0].document.source(), "1. one\n   ");
        press(&mut undo, KeyCode::Char('z'), KeyModifiers::CONTROL);
        assert_eq!(undo.tabs[0].document.source(), "1. one\n1. ");
        press(&mut undo, KeyCode::Char('z'), KeyModifiers::CONTROL);
        assert_eq!(undo.tabs[0].document.source(), "1. one");

        // Marker-only opening items inside a blockquote continue the enclosing
        // blockquote rather than dropping it.
        for (quoted_marker, expected) in [("> 1.", "> 1.\n> "), ("> -", "> -\n> ")] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new(
                    "qm.md".into(),
                    Document::new(quoted_marker.into()),
                )],
                false,
            );
            editor.tabs[0].selection = Selection::at(quoted_marker.len());
            press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
            assert_eq!(
                editor.tabs[0].document.source(),
                expected,
                "{quoted_marker:?}"
            );
        }

        // Clearing an empty blockquote or list inside a same-line footnote
        // definition preserves the footnote marker.
        for (initial, expected) in [
            ("[^note]: > ", "[^note]: "),
            ("> [^note]: > ", "> [^note]: "),
            ("[^note]: - ", "[^note]: "),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("fnq.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(initial.len());
            press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
            assert_eq!(editor.tabs[0].document.source(), expected, "{initial:?}");
        }

        // Nested quotes inside an indented child list item count the enclosing
        // list indentation only once (6 spaces for `10. parent\n    - > text`).
        let nested_quote = "10. parent\n    - > text";
        let mut nq_editor = crate::editor::Editor::new(
            vec![Tab::new("nq.md".into(), Document::new(nested_quote.into()))],
            false,
        );
        nq_editor.tabs[0].selection = Selection::at(nested_quote.len());
        press(&mut nq_editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            nq_editor.tabs[0].document.source(),
            "10. parent\n    - > text\n      > "
        );
        for ch in "more".chars() {
            press(&mut nq_editor, KeyCode::Char(ch), KeyModifiers::NONE);
        }
        let nq_parsed = md_syntax::DocumentTree::from_str(
            nq_editor.tabs[0].document.source(),
            crate::markdown::md_syntax_options(),
        );
        let has_code_block = nq_parsed
            .root()
            .walk()
            .any(|b| b.kind() == md_syntax::SyntaxKind::CodeBlock);
        assert!(
            !has_code_block,
            "quoted continuation should stay a blockquote, not turn into code"
        );

        // Tab fallback on nested same-line list markers (`- 10. test`) uses
        // the outermost marker width (2 spaces) so the line stays a list item.
        let same_line_nested = "- 10. test";
        let mut tab_editor = crate::editor::Editor::new(
            vec![Tab::new(
                "sln.md".into(),
                Document::new(same_line_nested.into()),
            )],
            false,
        );
        tab_editor.tabs[0].selection = Selection::at(same_line_nested.len());
        press(&mut tab_editor, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(tab_editor.tabs[0].document.source(), "  - 10. test");
        let tab_parsed = md_syntax::DocumentTree::from_str(
            tab_editor.tabs[0].document.source(),
            crate::markdown::md_syntax_options(),
        );
        assert_eq!(
            tab_parsed.root().child(0).map(|b| b.kind()),
            Some(md_syntax::SyntaxKind::List)
        );

        // Tab on a tab-separated quoted list (`>\t10. a\n>\t- b`) accounts for
        // tab expansion and indents by 4 spaces to nest under `10. a`.
        let tab_quote_list = ">\t10. a\n>\t- b";
        let mut tq_editor = crate::editor::Editor::new(
            vec![Tab::new(
                "tq.md".into(),
                Document::new(tab_quote_list.into()),
            )],
            false,
        );
        tq_editor.tabs[0].selection = Selection::at(tab_quote_list.len());
        press(&mut tq_editor, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(tq_editor.tabs[0].document.source(), ">\t10. a\n>\t    - b");
        let tq_parsed = md_syntax::DocumentTree::from_str(
            tq_editor.tabs[0].document.source(),
            crate::markdown::md_syntax_options(),
        );
        let tq_quote = tq_parsed.root().child(0).expect("expected blockquote");
        assert_eq!(tq_quote.kind(), md_syntax::SyntaxKind::BlockQuote);
        let tq_list = tq_quote.child(0).expect("expected outer ordered list");
        assert_eq!(tq_list.kind(), md_syntax::SyntaxKind::List);
        assert_eq!(tq_list.child_count(), 1);
        assert!(
            tq_list
                .child(0)
                .unwrap()
                .children()
                .iter()
                .any(|b| b.kind() == md_syntax::SyntaxKind::List),
            "expected `- b` nested inside `10. a`"
        );

        // Tab and Shift-Tab on standalone CR documents split lines on `\r`
        // without touching preceding lines.
        let cr_para = "para\r- first";
        let mut cr_editor = crate::editor::Editor::new(
            vec![Tab::new("crp.md".into(), Document::new(cr_para.into()))],
            false,
        );
        cr_editor.tabs[0].selection = Selection::at(cr_para.len());
        press(&mut cr_editor, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(cr_editor.tabs[0].document.source(), "para\r  - first");
        press(&mut cr_editor, KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(cr_editor.tabs[0].document.source(), "para\r- first");

        // Compact blockquote + same-line list + inner blockquote (`>- > text`)
        // emits the outer blockquote's separator space before the list's two
        // continuation spaces (`>   > `) so the list item stays open.
        let compact_nested_quote = ">- > text";
        let mut cnq = crate::editor::Editor::new(
            vec![Tab::new(
                "cnq.md".into(),
                Document::new(compact_nested_quote.into()),
            )],
            false,
        );
        cnq.tabs[0].selection = Selection::at(compact_nested_quote.len());
        press(&mut cnq, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(cnq.tabs[0].document.source(), ">- > text\n>   > ");
        for ch in "more".chars() {
            press(&mut cnq, KeyCode::Char(ch), KeyModifiers::NONE);
        }
        let cnq_parsed = md_syntax::DocumentTree::from_str(
            cnq.tabs[0].document.source(),
            crate::markdown::md_syntax_options(),
        );
        let cnq_quote = cnq_parsed
            .root()
            .child(0)
            .expect("expected outer blockquote");
        assert_eq!(cnq_quote.kind(), md_syntax::SyntaxKind::BlockQuote);
        assert_eq!(
            cnq_quote.child_count(),
            1,
            "inner quote continuation should remain inside the list item"
        );

        // Marker-only items that own content on subsequent lines (`- first\n-\n
        // second`) are not empty and must keep their marker on Enter instead of
        // merging into the previous item.
        let non_empty_marker_only = "- first\n-\n  second";
        let mut nemo = crate::editor::Editor::new(
            vec![Tab::new(
                "nemo.md".into(),
                Document::new(non_empty_marker_only.into()),
            )],
            false,
        );
        nemo.tabs[0].selection = Selection::at(9);
        press(&mut nemo, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(nemo.tabs[0].document.source(), "- first\n-\n\n  second");

        // Footnote definitions inside blockquotes preserve the enclosing
        // blockquote prefix on Enter.
        let quoted_fn = "> [^note]: body";
        let mut qfn = crate::editor::Editor::new(
            vec![Tab::new("qfn.md".into(), Document::new(quoted_fn.into()))],
            false,
        );
        qfn.tabs[0].selection = Selection::at(quoted_fn.len());
        press(&mut qfn, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(qfn.tabs[0].document.source(), "> [^note]: body\n> ");

        // Tab on a same-line footnote list (`[^note]: 10. first`) declines
        // smart list indentation instead of turning the footnote definition
        // into an indented code block.
        let fn_list = "[^note]: 10. first";
        let mut fn_tab = crate::editor::Editor::new(
            vec![Tab::new("fnl.md".into(), Document::new(fn_list.into()))],
            false,
        );
        fn_tab.tabs[0].selection = Selection::at(fn_list.len());
        press(&mut fn_tab, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(fn_tab.tabs[0].document.source(), "[^note]: 10. first\t");

        // Shift-Tab on a blank continuation line (`10. first\n    `) uses the
        // preceding item's indent guide and returns directly to column 0.
        let blank_cont = "10. first\n    ";
        let mut bc_editor = crate::editor::Editor::new(
            vec![Tab::new("bc.md".into(), Document::new(blank_cont.into()))],
            false,
        );
        bc_editor.tabs[0].selection = Selection::at(blank_cont.len());
        press(&mut bc_editor, KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(bc_editor.tabs[0].document.source(), "10. first\n");

        // Lists starting on the same line as a footnote definition use the
        // footnote's 4-column continuation indent for Tab/Shift-Tab guides, so
        // Tab on a nested child adds 2 spaces (keeping it a valid list item)
        // and Shift-Tab returns it to the footnote's 4-column list indent.
        let fn_child = "[^abc]: 10. first\n        - child";
        let mut fnc = crate::editor::Editor::new(
            vec![Tab::new("fnc.md".into(), Document::new(fn_child.into()))],
            false,
        );
        fnc.tabs[0].selection = Selection::at(fn_child.len());
        press(&mut fnc, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(
            fnc.tabs[0].document.source(),
            "[^abc]: 10. first\n          - child"
        );
        let fnc_parsed = md_syntax::DocumentTree::from_str(
            fnc.tabs[0].document.source(),
            crate::markdown::md_syntax_options(),
        );
        let fnc_def = fnc_parsed
            .root()
            .child(0)
            .expect("expected footnote definition");
        assert_eq!(fnc_def.kind(), md_syntax::SyntaxKind::FootnoteDefinition);
        let fnc_list = fnc_def
            .child(0)
            .expect("expected outer ordered list inside footnote");
        assert_eq!(fnc_list.kind(), md_syntax::SyntaxKind::List);
        assert!(
            fnc_list
                .child(0)
                .unwrap()
                .children()
                .iter()
                .any(|b| b.kind() == md_syntax::SyntaxKind::List),
            "expected `- child` to remain a nested list item after Tab"
        );

        let mut fnc_out = crate::editor::Editor::new(
            vec![Tab::new(
                "fnc_out.md".into(),
                Document::new(fn_child.into()),
            )],
            false,
        );
        fnc_out.tabs[0].selection = Selection::at(fn_child.len());
        press(&mut fnc_out, KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(
            fnc_out.tabs[0].document.source(),
            "[^abc]: 10. first\n    - child"
        );
        press(&mut fnc_out, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(
            fnc_out.tabs[0].document.source(),
            "[^abc]: 10. first\n        - child"
        );

        let quoted_fn_child = "> [^abc]: 10. first\n>         - child";
        let mut qfnc = crate::editor::Editor::new(
            vec![Tab::new(
                "qfnc.md".into(),
                Document::new(quoted_fn_child.into()),
            )],
            false,
        );
        qfnc.tabs[0].selection = Selection::at(quoted_fn_child.len());
        press(&mut qfnc, KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(
            qfnc.tabs[0].document.source(),
            "> [^abc]: 10. first\n>     - child"
        );
        press(&mut qfnc, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(
            qfnc.tabs[0].document.source(),
            "> [^abc]: 10. first\n>         - child"
        );

        // Marker-only items whose task checkbox appears on a subsequent line
        // (`- first\n-\n  [x] content`, `- first\n-\n  [ ]`, `-\n  [ ] task`)
        // keep their marker intact on Enter instead of merging into the
        // preceding item or deleting the marker.
        for (doc, cursor_pos, expected) in [
            (
                "- first\n-\n  [x] content",
                9,
                "- first\n-\n\n  [x] content",
            ),
            ("- first\n-\n  [ ]", 9, "- first\n-\n\n  [ ]"),
            ("-\n  [ ] task", 1, "-\n\n  [ ] task"),
        ] {
            let mut mtask = crate::editor::Editor::new(
                vec![Tab::new("mtask.md".into(), Document::new(doc.into()))],
                false,
            );
            mtask.tabs[0].selection = Selection::at(cursor_pos);
            press(&mut mtask, KeyCode::Enter, KeyModifiers::NONE);
            assert_eq!(mtask.tabs[0].document.source(), expected, "{doc:?}");
        }

        // Tab on standalone wide markers (`10.`, `10. foo`, `-   foo`) indents
        // by 2 spaces so they stay valid list items instead of turning into
        // indented code blocks.
        for (src, expected) in [
            ("10.", "  10."),
            ("10. foo", "  10. foo"),
            ("-   foo", "  -   foo"),
        ] {
            let mut wide_ed = crate::editor::Editor::new(
                vec![Tab::new("wide_sa.md".into(), Document::new(src.into()))],
                false,
            );
            wide_ed.tabs[0].selection = Selection::at(src.len());
            press(&mut wide_ed, KeyCode::Tab, KeyModifiers::NONE);
            assert_eq!(wide_ed.tabs[0].document.source(), expected, "{src:?}");
            let parsed = md_syntax::DocumentTree::from_str(
                wide_ed.tabs[0].document.source(),
                crate::markdown::md_syntax_options(),
            );
            assert_eq!(
                parsed.root().child(0).map(|b| b.kind()),
                Some(md_syntax::SyntaxKind::List),
                "expected {expected:?} to remain a list item"
            );
        }

        // Tab-separated blockquote with a same-line nested list
        // (`>\t- 10. a\n>\t  - b`) aligns `leading_indent_cols` with the
        // parser's 1-column blockquote separator so Tab nests `- b` under
        // `10. a` and Shift-Tab aligns it back with `-`.
        let tab_nested = ">\t- 10. a\n>\t  - b";
        let mut tned = crate::editor::Editor::new(
            vec![Tab::new("tned.md".into(), Document::new(tab_nested.into()))],
            false,
        );
        tned.tabs[0].selection = Selection::at(tab_nested.len());
        press(&mut tned, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(tned.tabs[0].document.source(), ">\t- 10. a\n>\t      - b");
        press(&mut tned, KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(tned.tabs[0].document.source(), ">\t- 10. a\n>\t  - b");
        press(&mut tned, KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(tned.tabs[0].document.source(), ">\t- 10. a\n>\t- b");

        // Indented footnote + same-line blockquote (`  [^abc]: > text`) uses
        // the footnote's 4-column continuation indent (`    > `).
        let indented_fn_q = "  [^abc]: > text";
        let mut ifnq = crate::editor::Editor::new(
            vec![Tab::new(
                "ifnq.md".into(),
                Document::new(indented_fn_q.into()),
            )],
            false,
        );
        ifnq.tabs[0].selection = Selection::at(indented_fn_q.len());
        press(&mut ifnq, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(ifnq.tabs[0].document.source(), "  [^abc]: > text\n    > ");

        // Selecting across list items and footnote definitions indents all
        // selected lines uniformly (matching paragraphs, headings, and tables)
        // and preserves the selection, while single-line Tab on a footnote-led
        // line (`[^note]: 10. first`) declines list indentation.
        for (src, expected) in [
            ("- first\n\n[^note]: body", "  - first\n  \n  [^note]: body"),
            ("[^note]: body\n- first", "  [^note]: body\n  - first"),
            (
                "[^note]: 10. first\n    - sibling",
                "  [^note]: 10. first\n      - sibling",
            ),
            ("- [^note]: body", "  - [^note]: body"),
            ("> - [^note]: body", ">   - [^note]: body"),
        ] {
            let mut mixed = crate::editor::Editor::new(
                vec![Tab::new("mixed_fn.md".into(), Document::new(src.into()))],
                false,
            );
            mixed.tabs[0].selection = Selection {
                anchor: 0,
                cursor: src.len(),
                drag_reveal: None,
            };
            press(&mut mixed, KeyCode::Tab, KeyModifiers::NONE);
            assert_eq!(mixed.tabs[0].document.source(), expected, "{src:?}");
            assert_eq!(
                mixed.tabs[0].selection.cursor,
                expected.len(),
                "selection end should stay at end of {expected:?}"
            );
        }

        // Tab on a column-0 item beneath an indented parent (` - parent\n1.
        // child`, `  - parent\n- child`) uses the parent's content column so
        // the child nests under the parent on a single Tab press.
        for (src, expected) in [
            (" - parent\n1. child", " - parent\n   1. child"),
            ("  - parent\n- child", "  - parent\n    - child"),
        ] {
            let mut ind_p = crate::editor::Editor::new(
                vec![Tab::new("ind_p.md".into(), Document::new(src.into()))],
                false,
            );
            ind_p.tabs[0].selection = Selection::at(src.len());
            press(&mut ind_p, KeyCode::Tab, KeyModifiers::NONE);
            assert_eq!(ind_p.tabs[0].document.source(), expected, "{src:?}");
            let parsed = md_syntax::DocumentTree::from_str(
                ind_p.tabs[0].document.source(),
                crate::markdown::md_syntax_options(),
            );
            let list = parsed
                .root()
                .child(0)
                .unwrap_or_else(|| panic!("expected outer list for {expected:?}"));
            assert_eq!(list.kind(), md_syntax::SyntaxKind::List);
            assert_eq!(list.child_count(), 1);
            assert!(
                list.child(0)
                    .unwrap()
                    .children()
                    .iter()
                    .any(|b| b.kind() == md_syntax::SyntaxKind::List),
                "expected child to nest under indented parent in {expected:?}"
            );
        }

        // Empty list item separated by a blank line (`10.\n\n- child`) cannot
        // accept a child under CommonMark 5.2, so Tab uses the 2-space
        // standalone fallback instead of turning `- child` into indented code.
        let empty_gap_tab = "10.\n\n- child";
        let mut egt = crate::editor::Editor::new(
            vec![Tab::new(
                "egt.md".into(),
                Document::new(empty_gap_tab.into()),
            )],
            false,
        );
        egt.tabs[0].selection = Selection::at(empty_gap_tab.len());
        press(&mut egt, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(egt.tabs[0].document.source(), "10.\n\n  - child");
        let egt_parsed = md_syntax::DocumentTree::from_str(
            egt.tabs[0].document.source(),
            crate::markdown::md_syntax_options(),
        );
        assert_eq!(
            egt_parsed.root().children().last().map(|b| b.kind()),
            Some(md_syntax::SyntaxKind::List),
            "expected `- child` to stay a list item instead of becoming indented code"
        );

        // Pressing Enter at the end of a table header indented inside a list
        // item inserts a plain newline instead of a list marker (`2. `).
        let list_table = "1. intro\n   | a | b |\n   | - | - |";
        let mut lt_ed = crate::editor::Editor::new(
            vec![Tab::new("lt.md".into(), Document::new(list_table.into()))],
            false,
        );
        let hdr_end = list_table.find("\n   | - | - |").unwrap();
        lt_ed.tabs[0].selection = Selection::at(hdr_end);
        press(&mut lt_ed, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            lt_ed.tabs[0].document.source(),
            "1. intro\n   | a | b |\n\n   | - | - |"
        );

        // A table header starting with `2.` after an open paragraph
        // (`a\n2. a | b\n| - | - |`) stays a table header rather than
        // triggering ordered list continuation on Enter.
        let para_tbl = "a\n2. a | b\n| - | - |";
        let mut pt_ed = crate::editor::Editor::new(
            vec![Tab::new("pt.md".into(), Document::new(para_tbl.into()))],
            false,
        );
        let pt_hdr_end = para_tbl.find("\n| - | - |").unwrap();
        pt_ed.tabs[0].selection = Selection::at(pt_hdr_end);
        press(&mut pt_ed, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(pt_ed.tabs[0].document.source(), "a\n2. a | b\n\n| - | - |");

        // Selecting a list item together with a nested footnote definition
        // (`- parent\n  [^note]: body`, `10. parent\n    [^note]: body`)
        // indents the nested footnote alongside its parent so it stays inside
        // the list item.
        for (src, expected) in [
            ("- parent\n  [^note]: body", "  - parent\n    [^note]: body"),
            (
                "10. parent\n    [^note]: body",
                "  10. parent\n      [^note]: body",
            ),
        ] {
            let mut nested_fn = crate::editor::Editor::new(
                vec![Tab::new("nfn.md".into(), Document::new(src.into()))],
                false,
            );
            nested_fn.tabs[0].selection = Selection {
                anchor: 0,
                cursor: src.len(),
                drag_reveal: None,
            };
            press(&mut nested_fn, KeyCode::Tab, KeyModifiers::NONE);
            assert_eq!(nested_fn.tabs[0].document.source(), expected, "{src:?}");
            assert_eq!(nested_fn.tabs[0].selection.cursor, expected.len());
            let parsed = md_syntax::DocumentTree::from_str(
                nested_fn.tabs[0].document.source(),
                crate::markdown::md_syntax_options(),
            );
            let list = parsed
                .root()
                .child(0)
                .unwrap_or_else(|| panic!("expected outer list for {expected:?}"));
            assert_eq!(list.kind(), md_syntax::SyntaxKind::List);
            assert!(
                list.child(0)
                    .unwrap()
                    .children()
                    .iter()
                    .any(|b| b.kind() == md_syntax::SyntaxKind::FootnoteDefinition),
                "expected footnote definition to stay nested inside list item in {expected:?}"
            );
        }

        // Pressing Tab on a compact blockquote list item (`> - parent\n>1.
        // child`, `>- parent\n>- child`, `>> - parent\n>>1. child`) inserts
        // the blockquote's optional separator space plus the required list
        // indentation so the item nests inside the parent list.
        for (src, expected) in [
            ("> - parent\n>1. child", "> - parent\n>   1. child"),
            (">- parent\n>- child", ">- parent\n>   - child"),
            (">> - parent\n>>1. child", ">> - parent\n>>   1. child"),
        ] {
            let mut cq_tab = crate::editor::Editor::new(
                vec![Tab::new("cqt.md".into(), Document::new(src.into()))],
                false,
            );
            cq_tab.tabs[0].selection = Selection::at(src.len());
            press(&mut cq_tab, KeyCode::Tab, KeyModifiers::NONE);
            assert_eq!(cq_tab.tabs[0].document.source(), expected, "{src:?}");
            assert_eq!(cq_tab.tabs[0].selection.cursor, expected.len());
            let parsed = md_syntax::DocumentTree::from_str(
                cq_tab.tabs[0].document.source(),
                crate::markdown::md_syntax_options(),
            );
            let list_count = parsed
                .root()
                .walk()
                .filter(|b| b.kind() == md_syntax::SyntaxKind::List)
                .count();
            assert_eq!(
                list_count, 2,
                "expected compact quoted child to nest inside parent in {expected:?}"
            );
        }

        // Pressing Enter on an empty sibling after an indented code block
        // inside a list item (`- first\n\n      code\n- `) continues with
        // matching indentation on Enter 1 and restores column 0 on Enter 2.
        // Trailing continuation blanks after indented code or tables (including
        // inside blockquotes) also clear cleanly.
        let code_list = "- first\n\n      code\n- ";
        let mut cl_ed = crate::editor::Editor::new(
            vec![Tab::new("cl.md".into(), Document::new(code_list.into()))],
            false,
        );
        cl_ed.tabs[0].selection = Selection::at(code_list.len());
        press(&mut cl_ed, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(cl_ed.tabs[0].document.source(), "- first\n\n      code\n  ");
        press(&mut cl_ed, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(cl_ed.tabs[0].document.source(), "- first\n\n      code\n");

        for (src, expected) in [
            ("> -     code\n>   ", "> -     code\n> "),
            ("- | a | b |\n  | - | - |\n  ", "- | a | b |\n  | - | - |\n"),
        ] {
            let mut tb_ed = crate::editor::Editor::new(
                vec![Tab::new("tb.md".into(), Document::new(src.into()))],
                false,
            );
            tb_ed.tabs[0].selection = Selection::at(src.len());
            press(&mut tb_ed, KeyCode::Enter, KeyModifiers::NONE);
            assert_eq!(tb_ed.tabs[0].document.source(), expected, "{src:?}");
        }

        // A multi-line Setext heading inside a list item (`- [x] title\n
        // more\n  ===`) is not a task item, so Enter on line 0 continues with
        // `- ` instead of `- [ ] `.
        let setext_item = "- [x] title\n  more\n  ===";
        let mut sx_ed = crate::editor::Editor::new(
            vec![Tab::new("sx.md".into(), Document::new(setext_item.into()))],
            false,
        );
        sx_ed.tabs[0].selection = Selection::at(11);
        press(&mut sx_ed, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            sx_ed.tabs[0].document.source(),
            "- [x] title\n- \n  more\n  ==="
        );

        // Nested blockquotes after a started list item (`- > -`,
        // `- > -\n  >   second`, `- > [^note]: body`, `> - > [^note]: body`,
        // `- > - ~~~`) preserve their active blockquote continuation when
        // Enter leaves a marker intact or opens a fenced code block.
        for (src, cursor_at, expected) in [
            ("- > -", 5, "- > -\n  > "),
            ("- > -\n  >   second", 5, "- > -\n  > \n  >   second"),
            ("- > [^note]: body", 17, "- > [^note]: body\n  > "),
            ("- > [^note]: body", 1, "-\n > [^note]: body"),
            ("> - > [^note]: body", 19, "> - > [^note]: body\n>   > "),
            ("> - ~~~", 7, "> - ~~~\n> "),
            ("- > ~~~", 7, "- > ~~~\n  > "),
            ("- > - ~~~", 9, "- > - ~~~\n  > "),
        ] {
            let mut nq_ed = crate::editor::Editor::new(
                vec![Tab::new("nq.md".into(), Document::new(src.into()))],
                false,
            );
            nq_ed.tabs[0].selection = Selection::at(cursor_at);
            press(&mut nq_ed, KeyCode::Enter, KeyModifiers::NONE);
            assert_eq!(nq_ed.tabs[0].document.source(), expected, "{src:?}");
        }

        // Uniform Tab/Shift-Tab round-trips cleanly across mixed list/footnote
        // selections, moves nested footnotes with their selected parent list
        // item, and indents list items inside an enclosing footnote directly.
        let roundtrip_fn = "- item\n\n[^note]: body\n\n    more";
        let mut rtf_ed = crate::editor::Editor::new(
            vec![Tab::new(
                "rtf.md".into(),
                Document::new(roundtrip_fn.into()),
            )],
            false,
        );
        rtf_ed.tabs[0].selection = Selection {
            anchor: 0,
            cursor: roundtrip_fn.len(),
            drag_reveal: None,
        };
        press(&mut rtf_ed, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(
            rtf_ed.tabs[0].document.source(),
            "  - item\n  \n  [^note]: body\n  \n      more"
        );
        press(&mut rtf_ed, KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(rtf_ed.tabs[0].document.source(), roundtrip_fn);

        let nested_fn_body = "- outer\n- parent\n  [^note]: body\n\n      more";
        let mut nfb_ed = crate::editor::Editor::new(
            vec![Tab::new(
                "nfb.md".into(),
                Document::new(nested_fn_body.into()),
            )],
            false,
        );
        nfb_ed.tabs[0].selection = Selection {
            anchor: "- outer\n".len(),
            cursor: nested_fn_body.len(),
            drag_reveal: None,
        };
        press(&mut nfb_ed, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(
            nfb_ed.tabs[0].document.source(),
            "- outer\n  - parent\n    [^note]: body\n  \n        more"
        );
        press(&mut nfb_ed, KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(nfb_ed.tabs[0].document.source(), nested_fn_body);

        let list_in_fn = "[^note]:\n    - parent\n    - child";
        let mut lif_ed = crate::editor::Editor::new(
            vec![Tab::new("lif.md".into(), Document::new(list_in_fn.into()))],
            false,
        );
        lif_ed.tabs[0].selection = Selection::at(list_in_fn.len());
        press(&mut lif_ed, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(
            lif_ed.tabs[0].document.source(),
            "[^note]:\n    - parent\n      - child"
        );

        let fn_list_child = "[^note]: 10. first\n    - sibling\n      # heading";
        let mut flc_ed = crate::editor::Editor::new(
            vec![Tab::new(
                "flc.md".into(),
                Document::new(fn_list_child.into()),
            )],
            false,
        );
        flc_ed.tabs[0].selection = Selection {
            anchor: "[^note]: 10. first\n".len(),
            cursor: fn_list_child.len(),
            drag_reveal: None,
        };
        press(&mut flc_ed, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(
            flc_ed.tabs[0].document.source(),
            "[^note]: 10. first\n        - sibling\n          # heading"
        );
        press(&mut flc_ed, KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(flc_ed.tabs[0].document.source(), fn_list_child);

        // Column-based blank continuation clear also clears equivalent-column
        // whitespace such as a single tab (4 cols) after `10. first`.
        let tab_blank = "10. first\n\t";
        let mut tb_ed = crate::editor::Editor::new(
            vec![Tab::new(
                "tab_blank.md".into(),
                Document::new(tab_blank.into()),
            )],
            false,
        );
        tb_ed.tabs[0].selection = Selection::at(tab_blank.len());
        press(&mut tb_ed, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(tb_ed.tabs[0].document.source(), "10. first\n");

        // Tab followed by Shift-Tab on an ordered parent + nested child with
        // no preceding indent guide uses matching fallback steps (2 columns)
        // so reversing the indentation preserves the original hierarchy.
        for (src, indented) in [
            ("1. first\n   - child", "  1. first\n     - child"),
            ("10. first\n    - child", "  10. first\n      - child"),
        ] {
            let mut ord_rt = crate::editor::Editor::new(
                vec![Tab::new("ord_rt.md".into(), Document::new(src.into()))],
                false,
            );
            ord_rt.tabs[0].selection = Selection {
                anchor: 0,
                cursor: src.len(),
                drag_reveal: None,
            };
            press(&mut ord_rt, KeyCode::Tab, KeyModifiers::NONE);
            assert_eq!(ord_rt.tabs[0].document.source(), indented, "{src:?}");
            press(&mut ord_rt, KeyCode::BackTab, KeyModifiers::SHIFT);
            assert_eq!(ord_rt.tabs[0].document.source(), src, "{src:?}");
        }
    }

    #[test]
    fn paste_list_item_replaces_empty_matching_entry_and_rebases_prefixes() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let paste_into = |src: &str, cursor: usize, clip: &str| -> (String, usize) {
            let mut ed = crate::editor::Editor::new(
                vec![Tab::new("paste.md".into(), Document::new(src.into()))],
                false,
            );
            ed.tabs[0].selection = Selection::at(cursor);
            ed.send(Event::Paste(clip.into()), 80, 24, Instant::now());
            (
                ed.tabs[0].document.source().to_owned(),
                ed.tabs[0].selection.cursor,
            )
        };

        for (src, clip, expected) in [
            // Matching bullet markers and task checkboxes replace the empty
            // entry with the pasted item's marker and checkbox.
            ("- ", "- foo", "- foo"),
            ("- ", "* foo", "* foo"),
            ("* ", "+ foo", "+ foo"),
            ("- [ ] ", "- [x] done", "- [x] done"),
            ("- [ ] ", "- plain", "- plain"),
            ("- ", "- [~] wip", "- [~] wip"),
            ("- ", "- [/] wip", "- [/] wip"),
            ("- ", "- [-] dropped", "- [-] dropped"),
            ("-", "- foo", "- foo"),
            ("- ", "-", "-"),
            // Matching ordered markers replace with the pasted ordered marker.
            ("1. ", "1. foo", "1. foo"),
            ("2. ", "1. foo", "1. foo"),
            ("1. ", "3) foo", "3) foo"),
            ("1. [ ] ", "2. [x] done", "2. [x] done"),
            // Indentation rebasing for nested targets and indented clipboards.
            ("- parent\n  - ", "- child", "- parent\n  - child"),
            ("- parent\n  - ", "    - child", "- parent\n  - child"),
            ("- ", "    - child", "- child"),
            (
                "- parent\n  - ",
                "- item\n  cont\n  - sub",
                "- parent\n  - item\n    cont\n    - sub",
            ),
            (
                "- ",
                "    - item\n      cont\n      - sub",
                "- item\n  cont\n  - sub",
            ),
            // Sibling list items and blank lines rebase onto the target frame.
            (
                "- parent\n  - ",
                "- one\n- two",
                "- parent\n  - one\n  - two",
            ),
            (
                "- parent\n  - ",
                "- one\n\n- two",
                "- parent\n  - one\n\n  - two",
            ),
            // Blockquote rebasing keeps pasted content inside enclosing quotes.
            ("> - ", "- item", "> - item"),
            ("> - ", "- one\n- two", "> - one\n> - two"),
            ("> - ", "- one\n\n- two", "> - one\n>\n> - two"),
            ("- ", "> - one\n> - two", "- one\n- two"),
            ("- ", "> - one\n>\n> - two", "- one\n\n- two"),
            ("- ", "  > - one\n    > - two", "- one\n- two"),
            (
                "> - parent\n>   - ",
                "> > - item\n> >   cont",
                "> - parent\n>   - item\n>     cont",
            ),
            ("- ", ">\t    - item\n>\t      cont", "- item\n  cont"),
            // Outdented clipboard lines clamp inside the target container so
            // paste never escapes an enclosing list or blockquote.
            (
                "- parent\n  - ",
                "    - item\n  outer",
                "- parent\n  - item\n  outer",
            ),
            ("> - ", "> > - item\n> outer", "> - item\n> outer"),
            // Split tabs across the stripped outer container prefix emit
            // remaining spaces; interior tabs (including inside fenced and
            // indented code blocks) are preserved verbatim, matching
            // `indent_list` and ordinary paste.
            ("- ", "  - item\n\tcont", "- item\n  cont"),
            ("> - ", "-     \tcommand", "> -     \tcommand"),
            (
                "> - ",
                "-     first\n      \tsecond",
                "> -     first\n>       \tsecond",
            ),
            (
                "- parent\n  - ",
                "- x\n  ```\n  \tcode\n  \t\n  ```",
                "- parent\n  - x\n    ```\n    \tcode\n    \t\n    ```",
            ),
            ("> 1. ", "10. x\n\t- child", "> 10. x\n> \t- child"),
            ("- ", "    - a\n    ", "- a\n"),
            // Same-line nested containers and footnotes keep their prefix.
            ("- > - ", "- one\n- two", "- > - one\n  > - two"),
            ("[^note]: - ", "- one\n- two", "[^note]: - one\n    - two"),
            // Pending empty list markers on paragraph continuation lines.
            ("paragraph\n- ", "- item", "paragraph\n- item"),
            ("> para\n> - ", "- item", "> para\n> - item"),
            ("> para\n>- ", "- one\n  cont", "> para\n>- one\n>   cont"),
            (
                "1. parent\n   2. [ ] ",
                "1. [x] child",
                "1. parent\n   1. [x] child",
            ),
        ] {
            let (actual, cursor) = paste_into(src, src.len(), clip);
            assert_eq!(actual, expected, "src={src:?}, clip={clip:?}");
            assert_eq!(
                cursor,
                expected.len(),
                "cursor for src={src:?}, clip={clip:?}"
            );
        }

        // Cursor before trailing spaces in `-   ` still replaces the entire
        // empty item cleanly.
        let (actual, cursor) = paste_into("-   ", 2, "- item");
        assert_eq!(actual, "- item");
        assert_eq!(cursor, 6);

        // Trailing newlines inside blockquotes keep the blank line inside the
        // quote so existing quoted items stay in the same blockquote.
        let (quoted_trailing_nl, _) = paste_into("> - \n> - existing", 4, "- item\n");
        assert_eq!(quoted_trailing_nl, "> - item\n>\n> - existing");

        // Intentional contract: line-based rebasing does not synthesize blank
        // lines before following paragraphs (matching typing after `- `).
        let (following_para, _) = paste_into("- \nexisting", 2, "- item");
        assert_eq!(following_para, "- item\nexisting");

        // Mismatched list types, thematic breaks, plain text, non-empty items,
        // leading blank lines, paragraph-interruption violations, composed
        // thematic breaks, and suppressed contexts fall back to normal paste.
        for (src, cursor, clip, expected) in [
            ("- ", 2, "1. ordered", "- 1. ordered"),
            ("1. ", 3, "- bullet", "1. - bullet"),
            ("- [ ] ", 6, "1. [ ] ordered", "- [ ] 1. [ ] ordered"),
            ("1. [ ] ", 7, "- [ ] bullet", "1. [ ] - [ ] bullet"),
            ("- ", 2, "hello", "- hello"),
            ("- ", 2, "-foo", "- -foo"),
            ("- ", 2, "---", "- ---"),
            ("- ", 2, "- - -", "- - - -"),
            ("- ", 2, "* * *", "- * * *"),
            ("- ", 2, "\n- item", "- \n- item"),
            ("- ", 2, "> quote", "- > quote"),
            ("- existing", 10, "- other", "- existing- other"),
            ("- existing", 2, "- other", "- - otherexisting"),
            ("- ", 0, "- before", "- before- "),
            ("- ", 1, "- mid", "-- mid "),
            ("- \n  child", 2, "- item", "- - item\n  child"),
            ("- \n  - nested", 2, "- item", "- - item\n  - nested"),
            ("-\n  [x] task", 1, "- item", "-- item\n  [x] task"),
            ("- > ", 4, "- item", "- > - item"),
            ("```\n- \n```", 6, "- item", "```\n- - item\n```"),
            (
                "---\ntags:\n  - \n---",
                14,
                "- item",
                "---\ntags:\n  - - item\n---",
            ),
            ("- `code\n- `", 10, "- item", "- `code\n- - item`"),
            ("para\n    - ", 11, "- item", "para\n    - - item"),
            (
                "1000. parent\n    - ",
                19,
                "- item",
                "1000. parent\n    - - item",
            ),
            (
                "paragraph\n  2.\t [ ] ",
                20,
                "1. [x] task",
                "paragraph\n  2.\t [ ] 1. [x] task",
            ),
            // Composed first lines that would turn an enclosing list into a
            // thematic break fall back to ordinary paste.
            ("- * ", 4, "- -", "- * - -"),
            ("> - * ", 6, "- -", "> - * - -"),
            ("- - * ", 6, "- ", "- - * - "),
            ("- parent\n    - * ", 17, "- -", "- parent\n    - * - -"),
            // Ordered list items starting at != 1 (and empty items) cannot
            // interrupt a paragraph in CommonMark.
            ("paragraph\n1. ", 13, "2. copied", "paragraph\n1. 2. copied"),
            (
                "paragraph\n1. [ ] ",
                17,
                "2. copied",
                "paragraph\n1. [ ] 2. copied",
            ),
            (
                "- parent\n  1. [ ] ",
                18,
                "2. copied",
                "- parent\n  1. [ ] 2. copied",
            ),
            (
                "> paragraph\n> 1. [ ] ",
                21,
                "2. copied",
                "> paragraph\n> 1. [ ] 2. copied",
            ),
            ("paragraph\n1. [ ] ", 17, "1. ", "paragraph\n1. [ ] 1. "),
            ("paragraph\n- [ ] ", 16, "- ", "paragraph\n- [ ] - "),
        ] {
            let (actual, _) = paste_into(src, cursor, clip);
            assert_eq!(
                actual, expected,
                "src={src:?}, cursor={cursor}, clip={clip:?}"
            );
        }

        // CRLF documents preserve CRLF line endings when rebasing pasted items.
        let (crlf_actual, crlf_cursor) =
            paste_into("- parent\r\n  - ", 14, "- one\n  cont\r\n- two");
        assert_eq!(crlf_actual, "- parent\r\n  - one\r\n    cont\r\n  - two");
        assert_eq!(crlf_cursor, crlf_actual.len());

        // Copy + Enter + Ctrl-V replaces the empty item in one undoable step,
        // and pasting an identical empty marker is a no-op.
        let mut ed = crate::editor::Editor::new(
            vec![Tab::new(
                "roundtrip.md".into(),
                Document::new("- parent\n  - copied item".into()),
            )],
            false,
        );
        let now = Instant::now();
        ed.tabs[0].selection = Selection {
            anchor: 9,
            cursor: 24,
            drag_reveal: None,
        };
        ed.send(
            Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            80,
            24,
            now,
        );
        ed.tabs[0].selection = Selection::at(24);
        ed.send(
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            80,
            24,
            now,
        );
        assert_eq!(
            ed.tabs[0].document.source(),
            "- parent\n  - copied item\n  - "
        );
        ed.send(
            Event::Key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL)),
            80,
            24,
            now,
        );
        assert_eq!(
            ed.tabs[0].document.source(),
            "- parent\n  - copied item\n  - copied item"
        );
        ed.send(
            Event::Key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL)),
            80,
            24,
            now,
        );
        assert_eq!(
            ed.tabs[0].document.source(),
            "- parent\n  - copied item\n  - "
        );
        ed.send(
            Event::Key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL)),
            80,
            24,
            now,
        );
        assert_eq!(
            ed.tabs[0].document.source(),
            "- parent\n  - copied item\n  - copied item"
        );

        let mut noop_ed = crate::editor::Editor::new(
            vec![Tab::new("noop.md".into(), Document::new("- ".into()))],
            false,
        );
        noop_ed.tabs[0].selection = Selection::at(2);
        noop_ed.send(Event::Paste("- ".into()), 80, 24, now);
        assert_eq!(noop_ed.tabs[0].document.source(), "- ");
        assert!(!noop_ed.tabs[0].document.dirty());
    }

    #[test]
    fn ordered_list_enter_continues_auto_number_syntax_when_used() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        for (initial, cursor, expected) in [
            // Single-item lists starting at 1 assume auto-numbering.
            ("1. first", None, "1. first\n1. "),
            ("1) first", None, "1) first\n1) "),
            ("01. first", None, "01. first\n01. "),
            // Single-item lists not starting at 1 increment.
            ("2. second", None, "2. second\n3. "),
            ("0. zero", None, "0. zero\n1. "),
            ("10. ten", None, "10. ten\n11. "),
            // Multi-item auto-numbered lists continue with `1.` / `1)` from any
            // item.
            ("1. a\n1. b", None, "1. a\n1. b\n1. "),
            ("1. a\n1. b", Some(4), "1. a\n1. \n1. b"),
            ("1. a\n\n1. b", None, "1. a\n\n1. b\n1. "),
            ("1) a\n1) b", None, "1) a\n1) b\n1) "),
            ("1) a\n1) b", Some(4), "1) a\n1) \n1) b"),
            // Custom-start auto-numbered lists (matching mdformat output).
            ("5. a\n1. b", None, "5. a\n1. b\n1. "),
            ("5. a\n1. b", Some(4), "5. a\n1. \n1. b"),
            ("10. a\n01. b", None, "10. a\n01. b\n01. "),
            ("10. a\n01. b", Some(5), "10. a\n01. \n01. b"),
            ("0. a\n1. b\n1. c", None, "0. a\n1. b\n1. c\n1. "),
            ("0. a\n1. b\n1. c", Some(4), "0. a\n1. \n1. b\n1. c"),
            // Explicit sequential lists increment from any item.
            ("1. a\n2. b", None, "1. a\n2. b\n3. "),
            ("1. a\n2. b", Some(4), "1. a\n2. \n2. b"),
            ("1. a\n\n2. b", None, "1. a\n\n2. b\n3. "),
            ("1) a\n2) b", None, "1) a\n2) b\n3) "),
            ("0. a\n1. b", None, "0. a\n1. b\n2. "),
            ("0. a\n1. b", Some(4), "0. a\n1. \n1. b"),
            ("2. a\n3. b", None, "2. a\n3. b\n4. "),
            // Mixed lists do not treat the list as auto-numbered.
            ("1. a\n1. b\n2. c", None, "1. a\n1. b\n2. c\n3. "),
            ("1. a\n1. b\n2. c", Some(9), "1. a\n1. b\n2. \n2. c"),
            ("1. a\n2. b\n1. c", None, "1. a\n2. b\n1. c\n2. "),
            ("2. a\n2. b", None, "2. a\n2. b\n3. "),
            // Nested, quoted, and task lists apply auto-numbering per list.
            (
                "1. a\n2. b\n   1. sub",
                None,
                "1. a\n2. b\n   1. sub\n   1. ",
            ),
            (
                "1. a\n2. b\n   1. sub",
                Some(9),
                "1. a\n2. b\n3. \n   1. sub",
            ),
            ("> 1. a\n> 1. b", None, "> 1. a\n> 1. b\n> 1. "),
            ("> 1. a\n> 2. b", None, "> 1. a\n> 2. b\n> 3. "),
            ("1. [x] a\n1. [ ] b", None, "1. [x] a\n1. [ ] b\n1. [ ] "),
            ("1. [x] a\n2. [ ] b", None, "1. [x] a\n2. [ ] b\n3. [ ] "),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("auto.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(cursor.unwrap_or(initial.len()));
            press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
            assert_eq!(
                editor.tabs[0].document.source(),
                expected,
                "case {initial:?} at {cursor:?}"
            );
        }

        // Interactive workflow: typing a `1.` list continues with `1.`, and
        // changing the second marker to `2.` switches to sequential numbering.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("flow.md".into(), Document::new("1. first".into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(8);
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "1. first\n1. ");
        for ch in "second".chars() {
            press(&mut editor, KeyCode::Char(ch), KeyModifiers::NONE);
        }
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "1. first\n1. second\n1. ");

        let mut switch_ed = crate::editor::Editor::new(
            vec![Tab::new(
                "switch.md".into(),
                Document::new("1. first".into()),
            )],
            false,
        );
        switch_ed.tabs[0].selection = Selection::at(8);
        press(&mut switch_ed, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(switch_ed.tabs[0].document.source(), "1. first\n1. ");
        // Replace `1` with `2` on line 2 and type content.
        switch_ed.tabs[0].selection = Selection {
            anchor: 9,
            cursor: 10,
            drag_reveal: None,
        };
        press(&mut switch_ed, KeyCode::Char('2'), KeyModifiers::NONE);
        switch_ed.tabs[0].selection = Selection::at(12);
        for ch in "second".chars() {
            press(&mut switch_ed, KeyCode::Char(ch), KeyModifiers::NONE);
        }
        press(&mut switch_ed, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            switch_ed.tabs[0].document.source(),
            "1. first\n2. second\n3. "
        );
    }

    #[test]
    fn smart_enter_before_inline_list_item_promotes_it_without_duplicating_prefix() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 80, 24, now);
        };

        // Cursor marker `|` marks the insertion point before pressing Enter,
        // and the expected cursor position in `expected`.
        let split_marker = |s: &str| -> (String, usize) {
            let pos = s.find('|').expect("missing cursor marker");
            let mut out = String::with_capacity(s.len() - 1);
            out.push_str(&s[..pos]);
            out.push_str(&s[pos + 1..]);
            (out, pos)
        };

        for (initial, expected) in [
            // Task items and bullet items inside list text become the next list
            // item instead of being prefixed with the current list prefix.
            ("- [ ] first|- [ ] second", "- [ ] first\n|- [ ] second"),
            ("- [ ] first|- [ ] ", "- [ ] first\n|- [ ] "),
            ("- [x] done|- [ ] next", "- [x] done\n|- [ ] next"),
            ("- [ ] first|- [x] done", "- [ ] first\n|- [x] done"),
            ("- [ ] first|- [~] wip", "- [ ] first\n|- [~] wip"),
            ("- [ ] first|- [/] wip", "- [ ] first\n|- [/] wip"),
            ("- [ ] first|- [-] dropped", "- [ ] first\n|- [-] dropped"),
            ("- [ ] first|- second", "- [ ] first\n|- second"),
            ("- first|- [ ] second", "- first\n|- [ ] second"),
            ("- first|- second", "- first\n|- second"),
            ("- first|* second", "- first\n|* second"),
            ("- first|+ second", "- first\n|+ second"),
            ("- first|- ", "- first\n|- "),
            ("- first|-", "- first\n|-"),
            // Ordered items and cross-type markers.
            ("1. first|2. second", "1. first\n|2. second"),
            ("1. first|1. second", "1. first\n|1. second"),
            ("1. first|2) second", "1. first\n|2) second"),
            ("1. [x] first|1. [ ] second", "1. [x] first\n|1. [ ] second"),
            ("1. first|- [ ] second", "1. first\n|- [ ] second"),
            ("- [ ] first|1. second", "- [ ] first\n|1. second"),
            // Horizontal whitespace after the cursor before the marker is
            // replaced by the container prefix; whitespace before the cursor is
            // preserved.
            ("- [ ] first| - [ ] second", "- [ ] first\n|- [ ] second"),
            ("- [ ] first |- [ ] second", "- [ ] first \n|- [ ] second"),
            ("- [ ] first|\t- [ ] second", "- [ ] first\n|- [ ] second"),
            ("- [ ] |- [ ] second", "- [ ] \n|- [ ] second"),
            ("- [ ] | - [ ] second", "- [ ] \n|- [ ] second"),
            // Indented, nested, same-line nested, blockquoted, and footnote
            // lists preserve the enclosing container prefix.
            (
                "  - [ ] first|- [ ] second",
                "  - [ ] first\n  |- [ ] second",
            ),
            (
                "  - [ ] first|  - [ ] second",
                "  - [ ] first\n  |- [ ] second",
            ),
            (
                "- outer\n  - [ ] first|- [ ] second",
                "- outer\n  - [ ] first\n  |- [ ] second",
            ),
            (
                "> - [ ] first|- [ ] second",
                "> - [ ] first\n> |- [ ] second",
            ),
            (">- [ ] first|- [ ] second", ">- [ ] first\n>|- [ ] second"),
            (">- [ ] first| - [ ] second", ">- [ ] first\n>|- [ ] second"),
            (
                "- > - [ ] first|- [ ] second",
                "- > - [ ] first\n  > |- [ ] second",
            ),
            (
                "10. - [x] first|- [ ] second",
                "10. - [x] first\n    |- [ ] second",
            ),
            (
                "[^note]: - [ ] first|- [ ] second",
                "[^note]: - [ ] first\n    |- [ ] second",
            ),
            ("- - first|- second", "- - first\n  |- second"),
            // Continuation lines of multiline list items.
            (
                "- [ ] first\n  more|- [ ] second",
                "- [ ] first\n  more\n|- [ ] second",
            ),
            (
                "- [ ] first\n  more| - [ ] second",
                "- [ ] first\n  more\n|- [ ] second",
            ),
            (
                "> - [ ] first\n>   more|- [ ] second",
                "> - [ ] first\n>   more\n> |- [ ] second",
            ),
            (
                "- outer\n  - [ ] first\n    more|- [ ] second",
                "- outer\n  - [ ] first\n    more\n  |- [ ] second",
            ),
            (
                "- [ ] first\nmore|- [ ] second",
                "- [ ] first\nmore\n|- [ ] second",
            ),
            ("- [ ] first\n  |2. second", "- [ ] first\n  \n|2. second"),
            (
                "- outer\n  - inner\n\n  outer para|- [ ] second",
                "- outer\n  - inner\n\n  outer para\n|- [ ] second",
            ),
            // UTF-8 text around the split point.
            ("- [ ] 日本語|- [ ] テスト", "- [ ] 日本語\n|- [ ] テスト"),
            ("- [ ] 日本語| - [ ] テスト", "- [ ] 日本語\n|- [ ] テスト"),
            // Non-list text, thematic breaks, escaped markers, and invalid
            // markers continue to insert the current list prefix.
            ("- [ ] first|second", "- [ ] first\n- [ ] |second"),
            ("- [ ] first|-second", "- [ ] first\n- [ ] |-second"),
            ("- [ ] first|1.second", "- [ ] first\n- [ ] |1.second"),
            ("- [ ] first|[ ] second", "- [ ] first\n- [ ] |[ ] second"),
            ("- [ ] first|---", "- [ ] first\n- [ ] |---"),
            ("- [ ] first|- - -", "- [ ] first\n- [ ] |- - -"),
            ("- [ ] first|  - - -", "- [ ] first\n- [ ] |  - - -"),
            ("- [ ] first|* * *", "- [ ] first\n- [ ] |* * *"),
            (
                "- [ ] first|1234567890. too long",
                "- [ ] first\n- [ ] |1234567890. too long",
            ),
            ("- first|\\- second", "- first\n- |\\- second"),
        ] {
            let (src, cursor) = split_marker(initial);
            let (exp_src, exp_cursor) = split_marker(expected);
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("inline_list.md".into(), Document::new(src))],
                false,
            );
            editor.tabs[0].selection = Selection::at(cursor);
            press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
            assert_eq!(
                editor.tabs[0].document.source(),
                exp_src,
                "source for {initial:?}"
            );
            assert_eq!(
                editor.tabs[0].selection,
                Selection::at(exp_cursor),
                "cursor for {initial:?}"
            );
        }

        // Verify the split document parses as two sibling list items.
        let mut parsed_ed = crate::editor::Editor::new(
            vec![Tab::new(
                "parsed.md".into(),
                Document::new("- [ ] first - [ ] second".into()),
            )],
            false,
        );
        parsed_ed.tabs[0].selection = Selection::at(11);
        press(&mut parsed_ed, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            parsed_ed.tabs[0].document.source(),
            "- [ ] first\n- [ ] second"
        );
        let item_count = parsed_ed.tabs[0]
            .document
            .tree()
            .root()
            .walk()
            .filter(|n| n.kind() == md_syntax::SyntaxKind::ListItem)
            .count();
        assert_eq!(item_count, 2);

        // Undo/redo restores the leading whitespace consumed before the marker
        // in a single step.
        press(&mut parsed_ed, KeyCode::Char('z'), KeyModifiers::CONTROL);
        assert_eq!(
            parsed_ed.tabs[0].document.source(),
            "- [ ] first - [ ] second"
        );
        press(&mut parsed_ed, KeyCode::Char('y'), KeyModifiers::CONTROL);
        assert_eq!(
            parsed_ed.tabs[0].document.source(),
            "- [ ] first\n- [ ] second"
        );

        // CRLF documents preserve CRLF line endings.
        let mut crlf_ed = crate::editor::Editor::new(
            vec![Tab::new(
                "crlf.md".into(),
                Document::new("- [ ] first- [ ] second\r\n".into()),
            )],
            false,
        );
        crlf_ed.tabs[0].selection = Selection::at(11);
        press(&mut crlf_ed, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            crlf_ed.tabs[0].document.source(),
            "- [ ] first\r\n- [ ] second\r\n"
        );
        assert_eq!(crlf_ed.tabs[0].selection, Selection::at(13));

        // Suppressed contexts and Shift+Enter remain unaffected.
        let fenced = "```\n- [ ] first- [ ] second\n```";
        let mut fenced_ed = crate::editor::Editor::new(
            vec![Tab::new("fenced.md".into(), Document::new(fenced.into()))],
            false,
        );
        fenced_ed.tabs[0].selection = Selection::at(15);
        press(&mut fenced_ed, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            fenced_ed.tabs[0].document.source(),
            "```\n- [ ] first\n- [ ] second\n```"
        );

        let mut shift_ed = crate::editor::Editor::new(
            vec![Tab::new(
                "shift.md".into(),
                Document::new("  - [ ] first - [ ] second".into()),
            )],
            false,
        );
        shift_ed.tabs[0].selection = Selection::at(13);
        press(&mut shift_ed, KeyCode::Enter, KeyModifiers::SHIFT);
        assert_eq!(
            shift_ed.tabs[0].document.source(),
            "  - [ ] first\n - [ ] second"
        );
    }
}
