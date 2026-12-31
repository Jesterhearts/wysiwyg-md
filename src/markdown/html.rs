use std::ops::Range;
use std::sync::Arc;

use md_syntax::DocumentTree;
use md_syntax::TextRange;
use md_syntax::TextSource;
use md_syntax::html::HtmlDocument;
use md_syntax::html::HtmlInlineKind;

use super::Index;
use super::IndexLink;
use super::LinkSyntax;
use super::Script;
use super::Style;
use super::Target;
use super::index::ScriptCandidate;
use super::index::for_each_content_segment;
use super::index::for_each_unsuppressed_segment;
use super::index::is_clean_lf_line;
use super::index::is_standalone_delimiter;
use super::index::renderable_entity;
use crate::style::Effects;

const HTML_EFFECTS: [Effects; 5] = [
    Effects::BOLD,
    Effects::ITALIC,
    Effects::STRIKETHROUGH,
    Effects::UNDERLINE,
    Effects::INVERT,
];

pub(super) fn apply_html_elements(
    tree: &DocumentTree,
    source: &dyn TextSource,
    html_doc: &HtmlDocument,
    content_lines: &[TextRange],
    script_candidates: &mut Vec<ScriptCandidate>,
    result: &mut Index,
) {
    let mut effect_runs: [Vec<(Range<usize>, bool)>; 5] = std::array::from_fn(|_| Vec::new());
    let mut code_runs: Vec<(Range<usize>, bool)> = Vec::new();

    apply_html_inline_styles(
        source,
        html_doc,
        &mut effect_runs,
        &mut code_runs,
        script_candidates,
        result,
    );
    apply_html_links(tree, source, html_doc, content_lines, result);
    apply_html_headings(source, html_doc, &mut effect_runs, result);
    emit_merged_effect_runs(content_lines, effect_runs, code_runs, result);
    apply_html_rules_and_entities(source, html_doc, result);
}

fn apply_html_inline_styles(
    source: &dyn TextSource,
    html_doc: &HtmlDocument,
    effect_runs: &mut [Vec<(Range<usize>, bool)>; 5],
    code_runs: &mut Vec<(Range<usize>, bool)>,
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
                    is_multiline: style.inner_has_line_break,
                    tags_have_line_break: style.tags_have_line_break,
                    contains_image: style.inner_has_image_or_math,
                });
                continue;
            }
            HtmlInlineKind::Subscript => {
                script_candidates.push(ScriptCandidate {
                    range: style.range,
                    open: style.open_tag,
                    close: style.close_tag,
                    kind: Script::Subscript,
                    is_multiline: style.inner_has_line_break,
                    tags_have_line_break: style.tags_have_line_break,
                    contains_image: style.inner_has_image_or_math,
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
        if style.tags_have_line_break
            || !is_standalone_delimiter(source, style.open_tag)
            || !is_standalone_delimiter(source, style.close_tag)
        {
            continue;
        }
        let range = style.range.start()..style.range.end();
        match effect_bucket {
            Some(bucket) => effect_runs[bucket].push((range.clone(), style.inner_has_line_break)),
            None => code_runs.push((range.clone(), style.inner_has_line_break)),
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
    tree: &DocumentTree,
    source: &dyn TextSource,
    html_doc: &HtmlDocument,
    content_lines: &[TextRange],
    result: &mut Index,
) {
    let mut emitted_html_links: Vec<Range<usize>> = Vec::with_capacity(html_doc.links.len());
    for link in &html_doc.links {
        let inner = TextRange::new(link.open_tag.end(), link.close_tag.start());
        if inner.is_empty() || link.is_standalone_image_wrapper {
            // Image-only wrappers with standalone anchor tag lines (such as
            // `<a href="...">\n<img>\n</a>` or blockquoted equivalents) attach
            // the link target directly to each image below so hiding standalone
            // anchor tags does not leave empty lines.
            continue;
        }
        let can_hide = !link.tags_have_line_break
            && is_standalone_delimiter(source, link.open_tag)
            && is_standalone_delimiter(source, link.close_tag);
        let range = link.range.start()..link.range.end();
        emitted_html_links.push(range.clone());
        let has_suppressed = tree.html_image_suppression_overlaps(link.range);
        if !link.is_multiline && !has_suppressed {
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
                content_lines,
                &html_doc.suppressed_images,
                range,
                link.is_multiline,
                &syntax,
                full_len,
                &link.href,
                result,
            );
        }
    }

    // Attach enclosing `<a href="...">` targets to images and math previews
    // that are not already covered by an emitted single-block HTML link (such
    // as cross-block anchors or standalone-tag image wrappers). Every image or
    // math preview comes from an `HtmlBlock` or `Paragraph`, which populate
    // `content_lines`, so clipping to `content_lines` never needs source scans.
    for idx in 0..result.images.len() {
        let img_range = result.images[idx].range.clone();
        if !range_covered_by(&emitted_html_links, &img_range)
            && let Some((wrap_range, href)) = tree.html_link_wrap_at(img_range.start)
        {
            // `wrap_range` begins after `<a ...>`, so adding 1 reflects the
            // enclosing tag and keeps nested Markdown links of equal inner
            // length higher priority.
            let span_len = wrap_range.len().max(img_range.len()).saturating_add(1);
            let syntax = LinkSyntax::Plain {
                outer: wrap_range.start()..wrap_range.end(),
            };
            emit_html_link_segments(
                content_lines,
                &html_doc.suppressed_images,
                img_range,
                true,
                &syntax,
                span_len,
                &href,
                result,
            );
        }
    }
}

fn apply_html_headings(
    source: &dyn TextSource,
    html_doc: &HtmlDocument,
    effect_runs: &mut [Vec<(Range<usize>, bool)>; 5],
    result: &mut Index,
) {
    for heading in &html_doc.headings {
        if heading.open_tag.end() >= heading.close_tag.start() {
            continue;
        }
        if heading.tags_have_line_break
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
            effect_runs[0].push((range.clone(), heading.is_multiline));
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
    content_lines: &[TextRange],
    effect_runs: [Vec<(Range<usize>, bool)>; 5],
    mut code_runs: Vec<(Range<usize>, bool)>,
    result: &mut Index,
) {
    for (bucket, mut ranges) in effect_runs.into_iter().enumerate() {
        if ranges.is_empty() {
            continue;
        }
        merge_runs_with_multiline(&mut ranges);
        let effect = HTML_EFFECTS[bucket];
        for (range, is_multiline) in ranges {
            for_each_content_segment(content_lines, range, is_multiline, |seg| {
                result.push(seg, Style::Effect(effect));
            });
        }
    }
    if !code_runs.is_empty() {
        merge_runs_with_multiline(&mut code_runs);
        for (range, is_multiline) in code_runs {
            for_each_content_segment(content_lines, range, is_multiline, |seg| {
                result.push(seg, Style::InlineCodeRun);
            });
        }
    }
}

fn merge_runs_with_multiline(runs: &mut Vec<(Range<usize>, bool)>) {
    if runs.len() <= 1 {
        return;
    }
    runs.sort_by_key(|(r, _)| r.start);
    let mut write = 0usize;
    for read in 1..runs.len() {
        let (next_start, next_end, next_ml) = (runs[read].0.start, runs[read].0.end, runs[read].1);
        if next_start <= runs[write].0.end {
            runs[write].0.end = runs[write].0.end.max(next_end);
            runs[write].1 |= next_ml;
        } else {
            write += 1;
            runs[write] = (next_start..next_end, next_ml);
        }
    }
    runs.truncate(write + 1);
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
    content_lines: &[TextRange],
    suppressed: &[TextRange],
    range: Range<usize>,
    is_multiline: bool,
    syntax: &LinkSyntax,
    span_len: usize,
    href: &Arc<str>,
    result: &mut Index,
) {
    for_each_content_segment(content_lines, range, is_multiline, |content_seg| {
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

fn range_covered_by(
    ranges: &[Range<usize>],
    target: &Range<usize>,
) -> bool {
    let idx = ranges.partition_point(|r| r.end <= target.start);
    ranges
        .get(idx)
        .is_some_and(|r| r.start <= target.start && target.end <= r.end)
}
