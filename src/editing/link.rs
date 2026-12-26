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
    let opts = Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS;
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
                | Event::Start(Tag::Image { .. })
                | Event::Start(Tag::Link {
                    link_type: LinkType::Autolink | LinkType::Email,
                    ..
                })
        );
        if is_protected && range.start >= 1 {
            let start = (range.start - 1).min(label.len());
            let mut end = (range.end - 1).min(label.len());
            if let Event::Start(Tag::Image { link_type, .. }) = event
                && matches!(link_type, LinkType::Collapsed | LinkType::CollapsedUnknown)
                && label[end..].starts_with("[]")
            {
                end += 2;
            }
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
