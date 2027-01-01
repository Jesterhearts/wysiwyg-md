use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::ops::Range;
use std::sync::Arc;

use md_syntax::DocumentTree;
use md_syntax::TextRange;
use md_syntax::TextSource;
use md_syntax::html::HtmlAlign;
use md_syntax::html::HtmlBreakPlacement;
use md_syntax::html::HtmlColor;
use md_syntax::html::HtmlContainer;
use md_syntax::html::HtmlDocument;
use md_syntax::html::HtmlInlineKind;

use super::ContainerTagHide;
use super::Index;
use super::IndexLink;
use super::LinkSyntax;
use super::Script;
use super::Style;
use super::Target;
use super::index::ScriptCandidate;
use super::index::clean_lf_line_full_end;
use super::index::for_each_content_segment;
use super::index::for_each_unsuppressed_segment;
use super::index::is_clean_lf_line;
use super::index::is_standalone_delimiter;
use super::index::line_start_source;
use super::index::renderable_entity;
use crate::style::Effects;
use crate::style::RgbColor;

const HTML_EFFECTS: [Effects; 6] = [
    Effects::BOLD,
    Effects::ITALIC,
    Effects::STRIKETHROUGH,
    Effects::UNDERLINE,
    Effects::INVERT,
    Effects::DIMMED,
];

fn to_rgb(color: HtmlColor) -> RgbColor {
    RgbColor(color.r, color.g, color.b)
}

struct ColorRun {
    range: Range<usize>,
    is_multiline: bool,
    clip_suppressed: bool,
    rgb: RgbColor,
}

pub(super) fn apply_html_elements(
    tree: &DocumentTree,
    source: &dyn TextSource,
    html_doc: &HtmlDocument,
    content_lines: &[TextRange],
    non_reflowed_tables: &[Range<usize>],
    script_candidates: &mut Vec<ScriptCandidate>,
    result: &mut Index,
) {
    let mut effect_runs: [Vec<(Range<usize>, bool)>; 6] = std::array::from_fn(|_| Vec::new());
    let mut code_runs: Vec<(Range<usize>, bool)> = Vec::new();
    let mut color_runs: Vec<ColorRun> = Vec::new();
    let mut align_runs: Vec<(Range<usize>, HtmlAlign)> = Vec::new();

    apply_html_containers(
        tree,
        source,
        html_doc,
        &mut color_runs,
        &mut align_runs,
        result,
    );
    apply_html_inline_styles(
        source,
        html_doc,
        &mut effect_runs,
        &mut code_runs,
        &mut color_runs,
        script_candidates,
        result,
    );
    apply_html_links(
        tree,
        source,
        html_doc,
        content_lines,
        &mut color_runs,
        result,
    );
    apply_html_headings(
        source,
        html_doc,
        &mut effect_runs,
        &mut color_runs,
        &mut align_runs,
        result,
    );
    emit_merged_effect_runs(content_lines, effect_runs, code_runs, result);
    emit_align_runs(align_runs, result);
    emit_color_runs(
        content_lines,
        &html_doc.suppressed_images,
        color_runs,
        result,
    );
    apply_html_rules_breaks_and_entities(source, html_doc, non_reflowed_tables, result);
}

enum ContainerHidePlan {
    Lines {
        range: Range<usize>,
        open: ContainerTagHide,
        inner_end: usize,
        close: ContainerTagHide,
    },
    Inline,
}

fn classify_container_hide(
    source: &dyn TextSource,
    container: &HtmlContainer,
) -> Option<ContainerHidePlan> {
    if container.open_tag.end() >= container.close_tag.start() || container.tags_have_line_break {
        return None;
    }
    let open_standalone = container
        .open_standalone_line
        .and_then(|line| clean_lf_line_full_end(source, line).map(|full_end| (line, full_end)));
    let close_standalone = container
        .close_standalone_line
        .and_then(|line| clean_lf_line_full_end(source, line).map(|full_end| (line, full_end)));
    match (open_standalone, close_standalone) {
        (Some((open_line, open_full_end)), Some((close_line, close_full_end))) => {
            if open_full_end < close_line.start() {
                let inner_end =
                    trim_trailing_line_end_in(source, open_full_end, close_line.start());
                Some(ContainerHidePlan::Lines {
                    range: open_line.start()..close_line.end(),
                    open: ContainerTagHide::StandaloneLine {
                        start: open_line.start(),
                        content_end: open_line.end(),
                        full_end: open_full_end,
                    },
                    inner_end,
                    close: ContainerTagHide::StandaloneLine {
                        start: close_line.start(),
                        content_end: close_line.end(),
                        full_end: close_full_end,
                    },
                })
            } else {
                None
            }
        }
        (Some((open_line, open_full_end)), None) => {
            if open_full_end < container.close_tag.start()
                && is_standalone_delimiter(source, container.close_tag)
            {
                Some(ContainerHidePlan::Lines {
                    range: open_line.start()..container.close_tag.end(),
                    open: ContainerTagHide::StandaloneLine {
                        start: open_line.start(),
                        content_end: open_line.end(),
                        full_end: open_full_end,
                    },
                    inner_end: container.close_tag.start(),
                    close: ContainerTagHide::InlineTag {
                        start: container.close_tag.start(),
                        end: container.close_tag.end(),
                    },
                })
            } else {
                None
            }
        }
        (None, Some((close_line, close_full_end))) => {
            let inner_end =
                trim_trailing_line_end(source, container.open_tag.end(), close_line.start());
            if container.open_tag.end() < inner_end
                && is_standalone_delimiter(source, container.open_tag)
            {
                Some(ContainerHidePlan::Lines {
                    range: container.open_tag.start()..close_line.end(),
                    open: ContainerTagHide::InlineTag {
                        start: container.open_tag.start(),
                        end: container.open_tag.end(),
                    },
                    inner_end,
                    close: ContainerTagHide::StandaloneLine {
                        start: close_line.start(),
                        content_end: close_line.end(),
                        full_end: close_full_end,
                    },
                })
            } else {
                None
            }
        }
        (None, None) => {
            if is_standalone_delimiter(source, container.open_tag)
                && is_standalone_delimiter(source, container.close_tag)
            {
                Some(ContainerHidePlan::Inline)
            } else {
                None
            }
        }
    }
}

fn is_horizontal_whitespace_range(
    source: &dyn TextSource,
    start: usize,
    end: usize,
) -> bool {
    (start..end).all(|i| matches!(source.byte_at(i), Some(b' ' | b'\t')))
}

fn apply_html_containers(
    tree: &DocumentTree,
    source: &dyn TextSource,
    html_doc: &HtmlDocument,
    color_runs: &mut Vec<ColorRun>,
    align_runs: &mut Vec<(Range<usize>, HtmlAlign)>,
    result: &mut Index,
) {
    if html_doc.containers.is_empty() {
        return;
    }
    let leading_bounds = tree.leading_html_container_bounds();
    for container in &html_doc.containers {
        if container.open_tag.end() >= container.close_tag.start() {
            continue;
        }
        if let Some(align) = container.style.align
            && let Some(align_range) = container.align_range
        {
            align_runs.push((align_range.start()..align_range.end(), align));
        }
        if let Some(color) = container.style.color {
            color_runs.push(ColorRun {
                range: container.range.start()..container.range.end(),
                is_multiline: true,
                clip_suppressed: false,
                rgb: to_rgb(color),
            });
        }
        match classify_container_hide(source, container) {
            Some(ContainerHidePlan::Lines {
                range,
                open,
                inner_end,
                close,
            }) => {
                let leading_reveal =
                    leading_bounds.and_then(|(leading_end, first_line_end)| match open {
                        ContainerTagHide::StandaloneLine { start, .. } if start < leading_end => {
                            Some((leading_end, first_line_end))
                        }
                        ContainerTagHide::InlineTag { start, .. }
                            if start >= leading_end
                                && start <= first_line_end
                                && is_horizontal_whitespace_range(source, leading_end, start) =>
                        {
                            Some((leading_end, first_line_end))
                        }
                        _ => None,
                    });
                result.push(
                    range,
                    Style::ContainerLines {
                        open,
                        inner_end,
                        close,
                        leading_reveal,
                    },
                );
            }
            Some(ContainerHidePlan::Inline) => {
                result.push(
                    container.range.start()..container.range.end(),
                    Style::Inline {
                        open: container.open_tag.len(),
                        close: container.close_tag.len(),
                        effects: Effects::new(),
                    },
                );
            }
            None => {}
        }
    }
}

fn apply_html_inline_styles(
    source: &dyn TextSource,
    html_doc: &HtmlDocument,
    effect_runs: &mut [Vec<(Range<usize>, bool)>; 6],
    code_runs: &mut Vec<(Range<usize>, bool)>,
    color_runs: &mut Vec<ColorRun>,
    script_candidates: &mut Vec<ScriptCandidate>,
    result: &mut Index,
) {
    for style in &html_doc.inline_styles {
        if style.open_tag.end() >= style.close_tag.start() {
            continue;
        }
        let range = style.range.start()..style.range.end();
        if let Some(color) = style.style.color {
            color_runs.push(ColorRun {
                range: range.clone(),
                is_multiline: style.inner_has_line_break,
                clip_suppressed: false,
                rgb: to_rgb(color),
            });
        }
        enum InlineAction {
            Effect(usize),
            Code,
            HideOnly,
        }
        let action = match style.kind {
            HtmlInlineKind::Superscript => {
                script_candidates.push(ScriptCandidate {
                    range: style.range,
                    open: style.open_tag,
                    close: style.close_tag,
                    kind: Script::Superscript,
                    is_multiline: style.inner_has_line_break,
                    tags_have_line_break: style.tags_have_line_break,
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
                });
                continue;
            }
            HtmlInlineKind::Bold => InlineAction::Effect(0),
            HtmlInlineKind::Italic => InlineAction::Effect(1),
            HtmlInlineKind::Strikethrough => InlineAction::Effect(2),
            HtmlInlineKind::Underline => InlineAction::Effect(3),
            HtmlInlineKind::Highlight => InlineAction::Effect(4),
            HtmlInlineKind::Small => InlineAction::Effect(5),
            HtmlInlineKind::Code => InlineAction::Code,
            HtmlInlineKind::Span => InlineAction::HideOnly,
        };
        if style.tags_have_line_break
            || !is_standalone_delimiter(source, style.open_tag)
            || !is_standalone_delimiter(source, style.close_tag)
        {
            continue;
        }
        match action {
            InlineAction::Effect(bucket) => {
                effect_runs[bucket].push((range.clone(), style.inner_has_line_break));
            }
            InlineAction::Code => code_runs.push((range.clone(), style.inner_has_line_break)),
            InlineAction::HideOnly => {}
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
    color_runs: &mut Vec<ColorRun>,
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
        if let Some(color) = link.style.color {
            color_runs.push(ColorRun {
                range: range.clone(),
                is_multiline: link.is_multiline,
                clip_suppressed: has_suppressed,
                rgb: to_rgb(color),
            });
        }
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
    effect_runs: &mut [Vec<(Range<usize>, bool)>; 6],
    color_runs: &mut Vec<ColorRun>,
    align_runs: &mut Vec<(Range<usize>, HtmlAlign)>,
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
            if let Some(align) = heading.style.align {
                let align_start = line_start_source(source, line.start());
                align_runs.push((align_start..line.end(), align));
            }
            if let Some(color) = heading.style.color {
                color_runs.push(ColorRun {
                    range: heading.range.start()..line.end(),
                    is_multiline: false,
                    clip_suppressed: false,
                    rgb: to_rgb(color),
                });
            }
        } else {
            let range = heading.range.start()..heading.range.end();
            effect_runs[0].push((range.clone(), heading.is_multiline));
            if let Some(color) = heading.style.color {
                color_runs.push(ColorRun {
                    range: range.clone(),
                    is_multiline: heading.is_multiline,
                    clip_suppressed: false,
                    rgb: to_rgb(color),
                });
            }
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

/// Flattens overlapping prioritized intervals into disjoint merged segments
/// where higher `prio` (inner elements) overrides lower `prio` (outer
/// elements), keeping downstream byte formatting linear even under deep HTML
/// nesting.
fn flatten_layered_runs<T: Copy + PartialEq>(
    pieces: Vec<(Range<usize>, usize, T)>
) -> Vec<(Range<usize>, T)> {
    struct Event<T> {
        pos: usize,
        is_start: bool,
        id: usize,
        prio: usize,
        value: T,
    }

    #[derive(Clone, Copy)]
    struct ActiveEntry<T> {
        prio: usize,
        id: usize,
        value: T,
    }

    impl<T> PartialEq for ActiveEntry<T> {
        fn eq(
            &self,
            other: &Self,
        ) -> bool {
            (self.prio, self.id) == (other.prio, other.id)
        }
    }

    impl<T> Eq for ActiveEntry<T> {}

    impl<T> PartialOrd for ActiveEntry<T> {
        fn partial_cmp(
            &self,
            other: &Self,
        ) -> Option<std::cmp::Ordering> {
            Some(self.cmp(other))
        }
    }

    impl<T> Ord for ActiveEntry<T> {
        fn cmp(
            &self,
            other: &Self,
        ) -> std::cmp::Ordering {
            (self.prio, self.id).cmp(&(other.prio, other.id))
        }
    }

    let mut events: Vec<Event<T>> = Vec::with_capacity(pieces.len() * 2);
    let mut next_id = 0usize;
    for (seg, prio, value) in pieces {
        if seg.is_empty() {
            continue;
        }
        let id = next_id;
        next_id += 1;
        events.push(Event {
            pos: seg.start,
            is_start: true,
            id,
            prio,
            value,
        });
        events.push(Event {
            pos: seg.end,
            is_start: false,
            id,
            prio,
            value,
        });
    }
    if events.is_empty() {
        return Vec::new();
    }
    events.sort_unstable_by_key(|e| e.pos);

    let mut active = vec![false; next_id];
    let mut heap: BinaryHeap<ActiveEntry<T>> = BinaryHeap::new();
    let mut resolved: Vec<(Range<usize>, T)> = Vec::new();
    let mut prev_pos = events[0].pos;
    let mut idx = 0usize;

    while idx < events.len() {
        let pos = events[idx].pos;
        if prev_pos < pos {
            while let Some(top) = heap.peek() {
                if active[top.id] {
                    break;
                }
                heap.pop();
            }
            if let Some(&top) = heap.peek() {
                if let Some((last_range, last_val)) = resolved.last_mut()
                    && last_range.end == prev_pos
                    && *last_val == top.value
                {
                    last_range.end = pos;
                } else {
                    resolved.push((prev_pos..pos, top.value));
                }
            }
        }
        while idx < events.len() && events[idx].pos == pos {
            let ev = &events[idx];
            if ev.is_start {
                active[ev.id] = true;
                heap.push(ActiveEntry {
                    prio: ev.prio,
                    id: ev.id,
                    value: ev.value,
                });
            } else {
                active[ev.id] = false;
            }
            idx += 1;
        }
        prev_pos = pos;
    }
    resolved
}

/// Resolves overlapping HTML `align` runs into disjoint segments in
/// outer-before-inner element order so deeply nested aligned containers stay
/// linear when formatting bytes.
fn emit_align_runs(
    mut align_runs: Vec<(Range<usize>, HtmlAlign)>,
    result: &mut Index,
) {
    if align_runs.is_empty() {
        return;
    }
    align_runs.sort_by_key(|(range, _)| (range.start, Reverse(range.end)));
    let pieces: Vec<(Range<usize>, usize, HtmlAlign)> = align_runs
        .into_iter()
        .enumerate()
        .map(|(prio, (range, align))| (range, prio, align))
        .collect();
    for (seg, align) in flatten_layered_runs(pieces) {
        result.push(seg, Style::Align(align));
    }
}

/// Resolves overlapping HTML `color` runs into disjoint segments in
/// outer-before-inner element order before clipping multiline runs to content
/// lines. This preserves inner-color precedence on continuation lines while
/// keeping formatting linear in the visible byte length even for deeply nested
/// colored tags.
fn emit_color_runs(
    content_lines: &[TextRange],
    suppressed: &[TextRange],
    mut color_runs: Vec<ColorRun>,
    result: &mut Index,
) {
    if color_runs.is_empty() {
        return;
    }
    color_runs.sort_by_key(|run| (run.range.start, Reverse(run.range.end)));

    let mut pieces: Vec<(Range<usize>, usize, (RgbColor, bool))> =
        Vec::with_capacity(color_runs.len());
    for (prio, run) in color_runs.into_iter().enumerate() {
        let value = (run.rgb, run.is_multiline);
        if run.clip_suppressed {
            for_each_unsuppressed_segment(suppressed, run.range, |seg| {
                pieces.push((seg, prio, value));
            });
        } else {
            pieces.push((run.range, prio, value));
        }
    }

    for (seg, (rgb, clip_lines)) in flatten_layered_runs(pieces) {
        for_each_content_segment(content_lines, seg, clip_lines, |clipped| {
            result.push(clipped, Style::Foreground(rgb));
        });
    }
}

fn trim_trailing_line_end(
    source: &dyn TextSource,
    min_start: usize,
    end: usize,
) -> usize {
    if end > min_start && source.byte_at(end - 1) == Some(b'\n') {
        if end >= min_start + 2 && source.byte_at(end - 2) == Some(b'\r') {
            end - 2
        } else {
            end - 1
        }
    } else {
        end
    }
}

fn trim_trailing_line_end_in(
    source: &dyn TextSource,
    min_start: usize,
    end: usize,
) -> usize {
    let trimmed = trim_trailing_line_end(source, min_start, end);
    if trimmed > min_start { trimmed } else { end }
}

/// Merges overlapping HTML formatting runs per effect before clipping multiline
/// runs to container-stripped content lines so deeply nested HTML tags stay
/// O(N) and never style continuation prefixes like blockquote bars.
fn emit_merged_effect_runs(
    content_lines: &[TextRange],
    effect_runs: [Vec<(Range<usize>, bool)>; 6],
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

fn apply_html_rules_breaks_and_entities(
    source: &dyn TextSource,
    html_doc: &HtmlDocument,
    non_reflowed_tables: &[Range<usize>],
    result: &mut Index,
) {
    for rule in &html_doc.rules {
        if let Some(line) = rule.standalone_line
            && is_clean_lf_line(source, line)
        {
            result.push(rule.range.start()..line.end(), Style::Rule);
        }
    }

    for br in &html_doc.breaks {
        if br.has_line_break
            || br.range.is_empty()
            || u16::try_from(br.range.len()).is_err()
            || range_overlaps_any(non_reflowed_tables, br.range)
            || !is_standalone_delimiter(source, br.range)
        {
            continue;
        }
        let range = br.range.start()..br.range.end();
        match br.placement {
            HtmlBreakPlacement::StandaloneLine(line) => {
                result.push(
                    range,
                    Style::StandaloneBreak {
                        reveal_start: line.start(),
                        reveal_end: line.end(),
                    },
                );
            }
            HtmlBreakPlacement::LineEnd => {
                result.push(range, Style::HardBreak);
            }
            HtmlBreakPlacement::Inline => {
                let style = if range_overlaps_any(&result.tables, br.range) {
                    Style::TableBreak
                } else {
                    Style::InlineBreak
                };
                result.push(range, style);
            }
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

fn range_overlaps_any(
    ranges: &[Range<usize>],
    target: TextRange,
) -> bool {
    let idx = ranges.partition_point(|r| r.end <= target.start());
    ranges.get(idx).is_some_and(|r| r.start < target.end())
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
