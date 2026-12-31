use std::ops::Range;
use std::sync::Arc;

use md_syntax::TextRange;
use md_syntax::TextSource;
use md_syntax::html::HtmlDocument;
use md_syntax::html::HtmlInlineKind;
use md_syntax::html::HtmlLink;

use super::Image;
use super::Index;
use super::IndexLink;
use super::LinkSyntax;
use super::Script;
use super::Style;
use super::Target;
use super::index::ScriptCandidate;
use super::index::for_each_content_segment;
use super::index::for_each_unsuppressed_segment;
use super::index::has_image_in;
use super::index::has_line_break;
use super::index::is_clean_lf_line;
use super::index::is_standalone_delimiter;
use super::index::renderable_entity;
use super::merge_ranges;
use crate::style::Effects;

const HTML_EFFECTS: [Effects; 5] = [
    Effects::BOLD,
    Effects::ITALIC,
    Effects::STRIKETHROUGH,
    Effects::UNDERLINE,
    Effects::INVERT,
];

pub(super) fn apply_html_elements(
    source: &dyn TextSource,
    html_doc: &HtmlDocument,
    content_lines: &[TextRange],
    script_candidates: &mut Vec<ScriptCandidate>,
    result: &mut Index,
) {
    let mut effect_runs: [Vec<Range<usize>>; 5] = std::array::from_fn(|_| Vec::new());
    let mut code_runs: Vec<Range<usize>> = Vec::new();

    apply_html_inline_styles(
        source,
        html_doc,
        &mut effect_runs,
        &mut code_runs,
        script_candidates,
        result,
    );
    apply_html_links(source, html_doc, content_lines, result);
    apply_html_headings(source, html_doc, &mut effect_runs, result);
    emit_merged_effect_runs(source, content_lines, effect_runs, code_runs, result);
    apply_html_rules_and_entities(source, html_doc, result);
}

fn apply_html_inline_styles(
    source: &dyn TextSource,
    html_doc: &HtmlDocument,
    effect_runs: &mut [Vec<Range<usize>>; 5],
    code_runs: &mut Vec<Range<usize>>,
    script_candidates: &mut Vec<ScriptCandidate>,
    result: &mut Index,
) {
    for style in &html_doc.inline_styles {
        if style.open_tag.end() >= style.close_tag.start() {
            continue;
        }
        let effect_bucket = match style.kind {
            HtmlInlineKind::Superscript => {
                script_candidates.push(ScriptCandidate {
                    range: style.range,
                    open: style.open_tag,
                    close: style.close_tag,
                    kind: Script::Superscript,
                });
                continue;
            }
            HtmlInlineKind::Subscript => {
                script_candidates.push(ScriptCandidate {
                    range: style.range,
                    open: style.open_tag,
                    close: style.close_tag,
                    kind: Script::Subscript,
                });
                continue;
            }
            HtmlInlineKind::Bold => Some(0),
            HtmlInlineKind::Italic => Some(1),
            HtmlInlineKind::Strikethrough => Some(2),
            HtmlInlineKind::Underline => Some(3),
            HtmlInlineKind::Highlight => Some(4),
            HtmlInlineKind::Code => None,
            HtmlInlineKind::Span | HtmlInlineKind::Small => continue,
        };
        if has_line_break(source, style.open_tag)
            || has_line_break(source, style.close_tag)
            || !is_standalone_delimiter(source, style.open_tag)
            || !is_standalone_delimiter(source, style.close_tag)
        {
            continue;
        }
        let range = style.range.start()..style.range.end();
        match effect_bucket {
            Some(bucket) => effect_runs[bucket].push(range.clone()),
            None => code_runs.push(range.clone()),
        }
        result.push(
            range,
            Style::Inline {
                open: style.open_tag.len(),
                close: style.close_tag.len(),
                effects: Effects::new(),
            },
        );
    }
}

fn apply_html_links(
    source: &dyn TextSource,
    html_doc: &HtmlDocument,
    content_lines: &[TextRange],
    result: &mut Index,
) {
    let mut emitted_html_links: Vec<Range<usize>> = Vec::with_capacity(html_doc.links.len());
    for link in &html_doc.links {
        let inner = TextRange::new(link.open_tag.end(), link.close_tag.start());
        if inner.is_empty() {
            continue;
        }
        // Image-only wrappers with standalone anchor tag lines (such as
        // `<a href="...">\n<img>\n</a>` or blockquoted equivalents) attach the
        // link target directly to each image below so hiding standalone anchor
        // tags does not leave empty lines.
        if is_standalone_image_wrapper(source, content_lines, &result.images, link) {
            continue;
        }
        let can_hide = !has_line_break(source, link.open_tag)
            && !has_line_break(source, link.close_tag)
            && is_standalone_delimiter(source, link.open_tag)
            && is_standalone_delimiter(source, link.close_tag);
        let range = link.range.start()..link.range.end();
        emitted_html_links.push(range.clone());
        let multiline = has_line_break(source, link.range);
        let has_suppressed = overlaps_text_ranges(&html_doc.suppressed_images, link.range);
        if !multiline && !has_suppressed {
            result.link(IndexLink::new(
                range,
                can_hide.then_some(inner.start()..inner.end()),
                Target::Url(Arc::clone(&link.href)),
            ));
        } else {
            // Clip link styling and hit-testing to container-stripped content
            // lines and unsuppressed HTML intervals (excluding comments, CDATA,
            // and raw-text bodies) while hiding/revealing the opening and
            // closing tags as one unit.
            let full_len = range.len();
            let syntax = if can_hide {
                let open = link.open_tag.len();
                let close = link.close_tag.len();
                result.push(range.clone(), Style::LinkSyntax { open, close });
                LinkSyntax::Segmented {
                    outer: range.clone(),
                    open,
                    close,
                }
            } else {
                LinkSyntax::Plain {
                    outer: range.clone(),
                }
            };
            emit_html_link_segments(
                source,
                content_lines,
                &html_doc.suppressed_images,
                range,
                &syntax,
                full_len,
                &link.href,
                result,
            );
        }
    }

    // Attach enclosing `<a href="...">` targets to images and math previews
    // that are not already covered by an emitted single-block HTML link (such
    // as cross-block anchors or standalone-tag image wrappers).
    for idx in 0..result.images.len() {
        let img_range = result.images[idx].range.clone();
        if !range_covered_by(&emitted_html_links, &img_range)
            && let Some((wrap_range, href)) = enclosing_html_link(html_doc, img_range.start)
        {
            // `wrap_range` begins after `<a ...>`, so adding 1 reflects the
            // enclosing tag and keeps nested Markdown links of equal inner
            // length higher priority.
            let span_len = wrap_range.len().max(img_range.len()).saturating_add(1);
            let syntax = LinkSyntax::Plain {
                outer: wrap_range.start()..wrap_range.end(),
            };
            emit_html_link_segments(
                source,
                content_lines,
                &html_doc.suppressed_images,
                img_range,
                &syntax,
                span_len,
                href,
                result,
            );
        }
    }
}

fn apply_html_headings(
    source: &dyn TextSource,
    html_doc: &HtmlDocument,
    effect_runs: &mut [Vec<Range<usize>>; 5],
    result: &mut Index,
) {
    for heading in &html_doc.headings {
        if heading.open_tag.end() >= heading.close_tag.start() {
            continue;
        }
        if has_line_break(source, heading.open_tag)
            || has_line_break(source, heading.close_tag)
            || !is_standalone_delimiter(source, heading.open_tag)
            || !is_standalone_delimiter(source, heading.close_tag)
        {
            continue;
        }
        if let Some(line) = heading.standalone_line
            && is_clean_lf_line(source, line)
        {
            result.no_image(line.start()..line.end());
            result.push(
                heading.range.start()..line.end(),
                Style::Heading {
                    level: heading.level.as_usize(),
                    open_end: heading.open_tag.end(),
                    close: Some((heading.close_tag.start(), heading.close_tag.end())),
                },
            );
        } else {
            let range = heading.range.start()..heading.range.end();
            effect_runs[0].push(range.clone());
            result.push(
                range,
                Style::Inline {
                    open: heading.open_tag.len(),
                    close: heading.close_tag.len(),
                    effects: Effects::new(),
                },
            );
        }
    }
}

/// Merges overlapping HTML formatting runs per effect before clipping multiline
/// runs to container-stripped content lines so deeply nested HTML tags stay
/// O(N) and never style continuation prefixes like blockquote bars.
fn emit_merged_effect_runs(
    source: &dyn TextSource,
    content_lines: &[TextRange],
    effect_runs: [Vec<Range<usize>>; 5],
    mut code_runs: Vec<Range<usize>>,
    result: &mut Index,
) {
    for (bucket, mut ranges) in effect_runs.into_iter().enumerate() {
        if ranges.is_empty() {
            continue;
        }
        merge_ranges(&mut ranges);
        let effect = HTML_EFFECTS[bucket];
        for range in ranges {
            for_each_content_segment(source, content_lines, range, |seg| {
                result.push(seg, Style::Effect(effect));
            });
        }
    }
    if !code_runs.is_empty() {
        merge_ranges(&mut code_runs);
        for range in code_runs {
            for_each_content_segment(source, content_lines, range, |seg| {
                result.push(seg, Style::InlineCodeRun);
            });
        }
    }
}

fn apply_html_rules_and_entities(
    source: &dyn TextSource,
    html_doc: &HtmlDocument,
    result: &mut Index,
) {
    for rule in &html_doc.rules {
        if let Some(line) = rule.standalone_line
            && is_clean_lf_line(source, line)
        {
            result.push(rule.range.start()..line.end(), Style::Rule);
        }
    }

    for entity in &html_doc.entities {
        if let Some(text) = renderable_entity(source, entity.range, &entity.decoded) {
            result.push(
                entity.range.start()..entity.range.end(),
                Style::Entity(text),
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_html_link_segments(
    source: &dyn TextSource,
    content_lines: &[TextRange],
    suppressed: &[TextRange],
    range: Range<usize>,
    syntax: &LinkSyntax,
    span_len: usize,
    href: &Arc<str>,
    result: &mut Index,
) {
    for_each_content_segment(source, content_lines, range, |content_seg| {
        for_each_unsuppressed_segment(suppressed, content_seg, |seg| {
            result.link(IndexLink::segment(
                seg,
                syntax.clone(),
                span_len,
                Target::Url(Arc::clone(href)),
            ));
        });
    });
}

fn is_standalone_image_wrapper(
    source: &dyn TextSource,
    content_lines: &[TextRange],
    images: &[Image],
    link: &HtmlLink,
) -> bool {
    let inner = TextRange::new(link.open_tag.end(), link.close_tag.start());
    if !has_image_in(images, inner) {
        return false;
    }
    if !is_standalone_on_content_line(source, content_lines, link.open_tag)
        && !is_standalone_on_content_line(source, content_lines, link.close_tag)
    {
        return false;
    }
    let first_line = content_lines.partition_point(|line| line.end() <= inner.start());
    let mut img_idx = images.partition_point(|img| img.range.end <= inner.start());
    let mut saw_image = false;
    for line in &content_lines[first_line..] {
        if line.start() >= inner.end() {
            break;
        }
        let seg_start = line.start().max(inner.start());
        let seg_end = line.end().min(inner.end());
        if seg_start >= seg_end {
            continue;
        }
        while images
            .get(img_idx)
            .is_some_and(|img| img.range.end <= seg_start)
        {
            img_idx += 1;
        }
        let mut pos = seg_start;
        while let Some(img) = images.get(img_idx) {
            if img.range.start >= seg_end {
                break;
            }
            saw_image = true;
            if img.range.start > pos && !is_ascii_whitespace(source, pos, img.range.start) {
                return false;
            }
            pos = pos.max(img.range.end.min(seg_end));
            if img.range.end <= seg_end {
                img_idx += 1;
            } else {
                break;
            }
        }
        if pos < seg_end && !is_ascii_whitespace(source, pos, seg_end) {
            return false;
        }
    }
    saw_image
}

fn is_standalone_on_content_line(
    source: &dyn TextSource,
    content_lines: &[TextRange],
    tag: TextRange,
) -> bool {
    let first = content_lines.partition_point(|line| line.end() <= tag.start());
    let Some(&start_line) = content_lines.get(first) else {
        return false;
    };
    if tag.start() < start_line.start() {
        return false;
    }
    let last = if tag.end() <= start_line.end() {
        first
    } else {
        content_lines.partition_point(|line| line.end() < tag.end())
    };
    let Some(&end_line) = content_lines.get(last) else {
        return false;
    };
    if tag.end() < end_line.start() || tag.end() > end_line.end() {
        return false;
    }
    // Scan outward byte-by-byte so sibling links on a long line reject in O(1)
    // without copying slices across rope chunks.
    if !is_ascii_whitespace_rev(source, start_line.start(), tag.start())
        || !is_ascii_whitespace(source, tag.end(), end_line.end())
    {
        return false;
    }
    is_clean_lf_line(source, start_line) && (last == first || is_clean_lf_line(source, end_line))
}

fn is_ascii_whitespace(
    source: &dyn TextSource,
    start: usize,
    end: usize,
) -> bool {
    (start..end).all(|i| source.byte_at(i).is_some_and(|b| b.is_ascii_whitespace()))
}

fn is_ascii_whitespace_rev(
    source: &dyn TextSource,
    start: usize,
    end: usize,
) -> bool {
    (start..end)
        .rev()
        .all(|i| source.byte_at(i).is_some_and(|b| b.is_ascii_whitespace()))
}

fn overlaps_text_ranges(
    ranges: &[TextRange],
    target: TextRange,
) -> bool {
    let idx = ranges.partition_point(|r| r.end() <= target.start());
    ranges.get(idx).is_some_and(|r| r.start() < target.end())
}

fn enclosing_html_link(
    html_doc: &HtmlDocument,
    offset: usize,
) -> Option<(TextRange, &Arc<str>)> {
    if html_doc.is_image_suppressed(offset) {
        return None;
    }
    let idx = html_doc
        .link_wraps
        .partition_point(|(r, _)| r.end() <= offset);
    html_doc
        .link_wraps
        .get(idx)
        .filter(|(r, _)| r.start() <= offset)
        .map(|(r, href)| (*r, href))
}

fn range_covered_by(
    ranges: &[Range<usize>],
    target: &Range<usize>,
) -> bool {
    let idx = ranges.partition_point(|r| r.end <= target.start);
    ranges
        .get(idx)
        .is_some_and(|r| r.start <= target.start && target.end <= r.end)
}
