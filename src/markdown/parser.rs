use std::cell::Cell;
use std::ops::Range;

use pulldown_cmark::CodeBlockKind;
use pulldown_cmark::Event;
use pulldown_cmark::LinkType;
use pulldown_cmark::Parser;
use pulldown_cmark::Tag;
use pulldown_cmark::TagEnd;
use ratatui::style::Modifier;

use super::BlockSpan;
use super::Callout;
use super::DetailsBlock;
use super::Image;
use super::ImageKind;
use super::ImageSizeHint;
use super::Index;
use super::Link;
use super::Style;
use super::SyntaxCache;
use super::Target;
use super::advance_columns;
use super::collapsed_ref_end;
use super::details;
use super::find_bracket_label_close;
use super::html_image;
use super::leading_horizontal_ws_start;
use super::options;
use super::syntax;

pub fn parse(
    text: &str,
    cache: &mut SyntaxCache,
) -> Index {
    parse_fragment(text, cache, true)
}

pub(super) fn parse_fragment(
    text: &str,
    cache: &mut SyntaxCache,
    allow_frontmatter: bool,
) -> Index {
    let mut current = SyntaxCache::default();
    let mut tables = Vec::new();
    let mut frontmatter: Option<DetailsBlock> = None;
    let mut result = Index::default();
    // Parse leading YAML frontmatter directly instead of enabling
    // ENABLE_YAML_STYLE_METADATA_BLOCKS globally, because pulldown-cmark also
    // accepts metadata blocks mid-document between ordinary horizontal rules.
    let body_start = if allow_frontmatter && let Some(fm) = leading_yaml_frontmatter(text) {
        result.suppressed_blocks.push(BlockSpan {
            start: 0,
            body_start: Some(0),
            end: fm.close_line_end,
        });
        result.no_image(0..fm.full_end);
        if fm.yaml_body.start < fm.yaml_body.end {
            let yaml_slice = &text[fm.yaml_body.clone()];
            let body_events =
                std::iter::once((Event::Text(yaml_slice.into()), fm.yaml_body.clone()));
            syntax::highlight("yaml", body_events, &mut result, cache, &mut current);
        }
        frontmatter = Some(DetailsBlock {
            range: 0..fm.close_line_end,
            open_tag: 0..fm.open_line_end,
            header: Some(0..fm.open_line_end),
            footer: Some(fm.close_line_start..fm.close_line_end),
            summary: "Frontmatter".into(),
            default_open: false,
        });
        fm.full_end
    } else {
        0
    };
    // Bullet lists also need a stack entry so they pause the enclosing counter.
    let mut lists = Vec::new();
    let mut image_stack: Vec<usize> = Vec::new();
    let mut link_stack: Vec<ActiveLink> = Vec::new();
    let mut heading_depth = 0usize;
    let mut table_depth = 0usize;
    let mut footnote_depth = 0usize;
    let mut quote_depth = 0u8;
    let mut html_state = html_image::HtmlScanState::default();
    let mut details_tags: Vec<details::DetailsTag> = Vec::new();
    let mut spellable: Vec<Range<usize>> = Vec::new();
    let mut has_cross_block_html = false;
    let mut scanned_end = body_start;
    let depth = Cell::new(0usize);
    let mut checkpoints = Vec::new();
    // Let the parser distinguish inline links from reference syntax, including
    // shortcut links such as [label] that may resolve outside a local parse.
    let mut unresolved_link = false;
    let missing = |_: pulldown_cmark::BrokenLink<'_>| {
        unresolved_link = true;
        None
    };
    let parser =
        Parser::new_with_broken_link_callback(&text[body_start..], options(), Some(missing));
    // Observe the end of a fence even when the syntax highlighter consumes it.
    let mut input = parser
        .into_offset_iter()
        .map(|(event, range)| (event, range.start + body_start..range.end + body_start))
        .inspect(|(event, range)| match event {
            Event::Start(tag) => {
                if depth.get() == 0
                    && matches!(tag, Tag::Paragraph | Tag::Heading { .. })
                    && (range.start == 0
                        || text[..range.start].ends_with("\n\n")
                        || text[..range.start].ends_with("\n\r\n"))
                {
                    checkpoints.push(range.clone());
                }
                depth.set(depth.get() + 1);
            }
            Event::End(_) => depth.set(depth.get() - 1),
            _ => {}
        });
    while let Some((event, range)) = input.next() {
        // Reconcile source gaps consumed by pulldown-cmark without emitting
        // events (such as link reference definitions `[hidden]:\n-->` or
        // `</textarea>`) so closing HTML delimiters cannot disappear while
        // cross-block HTML state is active.
        if range.start > scanned_end && html_state.has_open_state() {
            html_state.break_delimiter_run();
            html_state.reconcile_closing_only(&text[scanned_end..range.start]);
            html_state.break_delimiter_run();
        }
        let advances_to_end = matches!(
            event,
            Event::Start(Tag::CodeBlock(_) | Tag::HtmlBlock | Tag::MetadataBlock(_))
        ) || !matches!(event, Event::Start(_));
        scanned_end = scanned_end.max(if advances_to_end {
            range.end
        } else {
            range.start
        });
        let source = &text[range.clone()];
        if matches!(
            event,
            Event::Start(_) | Event::End(_) | Event::SoftBreak | Event::HardBreak | Event::Rule
        ) {
            html_state.break_delimiter_run();
        }
        // Only disable incremental parsing when HTML state (raw-text element,
        // comment, or wrapping anchor) actually remains open across a top-level
        // block boundary, so self-contained comments like `<!-- toc -->` keep
        // fast local reparsing.
        if matches!(event, Event::End(_)) && depth.get() == 0 && html_state.has_open_state() {
            has_cross_block_html = true;
        }
        if let Some(active) = link_stack.last_mut()
            && !matches!(
                event,
                Event::Start(Tag::Link { .. }) | Event::End(TagEnd::Link)
            )
        {
            let end = if let Event::Start(Tag::Image { link_type, .. }) = &event {
                collapsed_ref_end(text, range.end, *link_type)
            } else {
                range.end
            };
            active.child_end = active.child_end.max(end);
        }
        let (width, style) = match event {
            Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(info))) => {
                let without_lf = source.strip_suffix('\n').unwrap_or(source);
                let trimmed = without_lf.strip_suffix('\r').unwrap_or(without_lf);
                let end = range.start + trimmed.len();
                let body_start = source
                    .find('\n')
                    .map(|rel| range.start + rel + 1)
                    .filter(|&bs| bs <= end);
                result.suppressed_blocks.push(BlockSpan {
                    start: range.start,
                    body_start,
                    end,
                });
                result.no_image(range);
                html_state.advance_suppression_text(source);
                let mut body = input
                    .by_ref()
                    .take_while(|(event, _)| !matches!(event, Event::End(TagEnd::CodeBlock)));
                syntax::highlight(&info, &mut body, &mut result, cache, &mut current);
                // Drain remaining code events when highlighting is skipped
                // (unlabeled fence, unknown language, or NO_COLOR) so code text
                // never falls through into prose spellchecking.
                for _ in body {}
                html_state.break_delimiter_run();
                if depth.get() == 0 && html_state.has_open_state() {
                    has_cross_block_html = true;
                }
                continue;
            }
            Event::Start(Tag::CodeBlock(CodeBlockKind::Indented)) => {
                let indent_start = leading_horizontal_ws_start(text, 0, range.start);
                let without_lf = source.strip_suffix('\n').unwrap_or(source);
                let trimmed = without_lf.strip_suffix('\r').unwrap_or(without_lf);
                result.suppressed_blocks.push(BlockSpan {
                    start: indent_start,
                    body_start: Some(indent_start),
                    end: range.start + trimmed.len(),
                });
                result.no_image(range);
                let track_close = html_state.has_open_state();
                let mut body = String::new();
                for (inner, _) in input.by_ref() {
                    if matches!(inner, Event::End(TagEnd::CodeBlock)) {
                        break;
                    }
                    if track_close && let Event::Text(chunk) = inner {
                        body.push_str(&chunk);
                    }
                }
                if track_close && !body.is_empty() {
                    html_state.reconcile_closing_only(&body);
                }
                html_state.break_delimiter_run();
                if depth.get() == 0 && html_state.has_open_state() {
                    has_cross_block_html = true;
                }
                continue;
            }
            Event::Start(Tag::Table(_)) => {
                table_depth += 1;
                result.no_image(range.clone());
                // Leave the final line break to the normal page layout.
                let start = text[..range.start].rfind('\n').map_or(0, |i| i + 1);
                // A quote, list or footnote prefix belongs to the enclosing
                // block. Keep its source layout until we can lay it out
                // separately.
                if !text[start..range.start].trim().is_empty()
                    || source
                        .split_inclusive('\n')
                        .any(|line| line.trim_end_matches("\r\n").contains('\r'))
                {
                    continue;
                }
                let end = range.start + source.trim_end_matches(['\r', '\n']).len();
                tables.push(start..end);
                continue;
            }
            Event::End(TagEnd::Table) => {
                table_depth = table_depth.saturating_sub(1);
                continue;
            }
            Event::Start(Tag::Link {
                link_type,
                dest_url,
                ..
            }) => {
                let link_range = range.start..collapsed_ref_end(text, range.end, link_type);
                let url = if link_type == LinkType::Email {
                    format!("mailto:{dest_url}")
                } else {
                    dest_url.into_string()
                };
                let (label, needs_label) = match link_type {
                    LinkType::Autolink | LinkType::Email => (
                        fixed_link_label(
                            &text[link_range.clone()],
                            link_range.start,
                            b'<',
                            b'>',
                            1,
                        ),
                        false,
                    ),
                    LinkType::Shortcut | LinkType::ShortcutUnknown => (
                        fixed_link_label(
                            &text[link_range.clone()],
                            link_range.start,
                            b'[',
                            b']',
                            1,
                        ),
                        false,
                    ),
                    LinkType::Collapsed | LinkType::CollapsedUnknown => (
                        collapsed_link_label(&text[link_range.clone()], link_range.start),
                        false,
                    ),
                    LinkType::Inline | LinkType::Reference | LinkType::ReferenceUnknown => {
                        (None, true)
                    }
                    _ => (None, false),
                };
                let idx = result.links.len();
                let is_autolink = matches!(link_type, LinkType::Autolink | LinkType::Email);
                result.link(Link {
                    range: link_range.clone(),
                    label,
                    target: Target::Url(url.into()),
                });
                link_stack.push(ActiveLink {
                    idx,
                    range: link_range.clone(),
                    child_end: link_range.start.saturating_add(1),
                    needs_label,
                    is_autolink,
                });
                continue;
            }
            Event::End(TagEnd::Link) => {
                if let Some(active) = link_stack.pop()
                    && active.needs_label
                    && let Some(close) = find_bracket_label_close(
                        text,
                        &active.range,
                        active.range.start + 1,
                        active.child_end,
                    )
                    && close > active.range.start + 1
                {
                    result.links[active.idx].label = Some(active.range.start + 1..close);
                }
                if image_stack.is_empty() && html_state.suppresses_images() {
                    html_state.reconcile_closing_only(source);
                }
                continue;
            }
            Event::FootnoteReference(name) => {
                result.link(Link {
                    range,
                    label: None,
                    target: Target::Definition(name.into_string()),
                });
                continue;
            }
            Event::Start(Tag::FootnoteDefinition(name)) => {
                footnote_depth += 1;
                if let Some(end) = source.find("]:") {
                    result.link(Link {
                        range: range.start..range.start + end + 2,
                        label: None,
                        target: Target::Reference(name.into_string()),
                    });
                }
                continue;
            }
            Event::End(TagEnd::FootnoteDefinition) => {
                footnote_depth = footnote_depth.saturating_sub(1);
                continue;
            }
            Event::Start(Tag::Image {
                link_type,
                dest_url,
                ..
            }) => {
                if heading_depth > 0 || table_depth > 0 || html_state.suppresses_images() {
                    // Track excluded images on `image_stack` so any HTML tags
                    // inside their alt descriptions cannot mutate document-wide
                    // HTML scanner state (such as opening `<title>` or `<a>`).
                    image_stack.push(usize::MAX);
                    continue;
                }
                // Keep outer image spans authoritative; ignore nested images in
                // alt text.
                if image_stack.is_empty() {
                    let img_range = range.start..collapsed_ref_end(text, range.end, link_type);
                    if let Some(target) = html_state.html_link.clone() {
                        result.link(Link {
                            range: img_range.clone(),
                            label: None,
                            target,
                        });
                    }
                    let idx = result.image(Image {
                        range: img_range,
                        kind: ImageKind::File {
                            src: dest_url.into_string(),
                            alt: String::new(),
                            size: ImageSizeHint::default(),
                        },
                    });
                    image_stack.push(idx);
                } else {
                    image_stack.push(usize::MAX);
                }
                continue;
            }
            Event::End(TagEnd::Image) => {
                if let Some(popped) = image_stack.pop()
                    && popped == usize::MAX
                    && image_stack.is_empty()
                    && html_state.suppresses_images()
                {
                    // Reconcile closing HTML delimiters against the full raw
                    // source of a suppressed image (including destination and
                    // title) so `![x](x.png "-->")` or `![x](-->)` closes the
                    // active HTML comment/CDATA/raw-text section.
                    html_state.reconcile_closing_only(source);
                }
                continue;
            }
            Event::Text(ref s)
            | Event::Code(ref s)
            | Event::InlineMath(ref s)
            | Event::DisplayMath(ref s)
                if !image_stack.is_empty() =>
            {
                let is_text = matches!(event, Event::Text(_));
                if is_text && !html_state.suppresses_spell() {
                    push_spellable_text(text, range.clone(), &mut spellable);
                }
                // Scan raw source bytes so character references such as
                // `--&gt;` or `]]&gt;` cannot prematurely close an open HTML
                // comment or CDATA section.
                html_state.advance_suppression_text(source);
                if let Some(&idx) = image_stack.first()
                    && idx != usize::MAX
                    && let ImageKind::File { alt, .. } = &mut result.images[idx].kind
                {
                    alt.push_str(s);
                }
                continue;
            }
            Event::SoftBreak | Event::HardBreak if !image_stack.is_empty() => {
                if let Some(&idx) = image_stack.first()
                    && idx != usize::MAX
                    && let ImageKind::File { alt, .. } = &mut result.images[idx].kind
                {
                    alt.push(' ');
                }
                continue;
            }
            _ if !image_stack.is_empty() => continue,
            Event::Start(Tag::HtmlBlock) => {
                let html_start = leading_horizontal_ws_start(text, 0, range.start);
                let without_lf = source.strip_suffix('\n').unwrap_or(source);
                let trimmed = without_lf.strip_suffix('\r').unwrap_or(without_lf);
                result.suppressed_blocks.push(BlockSpan {
                    start: html_start,
                    body_start: Some(html_start),
                    end: range.start + trimmed.len(),
                });
                let collect = heading_depth == 0 && table_depth == 0;
                let mut normalized = String::new();
                let mut segments: Vec<(usize, Range<usize>)> = Vec::new();
                for (inner, inner_range) in input.by_ref() {
                    if matches!(inner, Event::End(TagEnd::HtmlBlock)) {
                        break;
                    }
                    if !collect {
                        continue;
                    }
                    match inner {
                        Event::Html(chunk) | Event::Text(chunk) if !chunk.is_empty() => {
                            let norm_start = normalized.len();
                            normalized.push_str(&chunk);
                            segments.push((norm_start, inner_range));
                        }
                        _ => {}
                    }
                }
                if collect && !normalized.is_empty() {
                    let scanned =
                        html_image::scan_images_with_state(&normalized, 0, &mut html_state);
                    // Insert each linked image's link and image spans together
                    // in ascending source order so Index::spans stays ordered.
                    for html_image::ScannedImage {
                        mut image,
                        link_target,
                    } in scanned.images
                    {
                        if let Some(mapped) = map_html_block_range(&segments, image.range) {
                            if let Some(target) = link_target {
                                result.link(Link {
                                    range: mapped.clone(),
                                    label: None,
                                    target,
                                });
                            }
                            image.range = mapped;
                            result.image(image);
                        }
                    }
                    for tag in scanned.details_tags {
                        if let Some(mapped) = map_details_tag(&segments, tag) {
                            details_tags.push(mapped);
                        }
                    }
                    for summary_range in scanned.summary_text {
                        push_mapped_html_block_ranges(&segments, summary_range, &mut spellable);
                    }
                    if html_state.has_open_state() {
                        has_cross_block_html = true;
                    }
                }
                continue;
            }
            Event::InlineHtml(html) => {
                let scanned = html_image::scan_inline_html(&html, source, range, &mut html_state);
                if heading_depth == 0 && table_depth == 0 {
                    for html_image::ScannedImage { image, link_target } in scanned.images {
                        if let Some(target) = link_target {
                            result.link(Link {
                                range: image.range.clone(),
                                label: None,
                                target,
                            });
                        }
                        result.image(image);
                    }
                    details_tags.extend(scanned.details_tags);
                }
                continue;
            }
            Event::Start(Tag::List(start)) => {
                lists.push(start);
                continue;
            }
            Event::End(TagEnd::List(_)) => {
                lists.pop();
                continue;
            }
            Event::Start(Tag::BlockQuote(kind)) => {
                let container_col = if lists.is_empty() && footnote_depth == 0 {
                    0
                } else {
                    quote_container_col(text, range.start)
                };
                result.push(
                    range,
                    Style::BlockQuote {
                        depth: quote_depth,
                        container_col,
                        callout: kind.map(Callout::from_kind),
                    },
                );
                quote_depth = quote_depth.saturating_add(1);
                continue;
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                quote_depth = quote_depth.saturating_sub(1);
                continue;
            }
            Event::Rule => {
                let without_lf = source.strip_suffix('\n').unwrap_or(source);
                let trimmed = without_lf.strip_suffix('\r').unwrap_or(without_lf);
                result.suppressed_blocks.push(BlockSpan {
                    start: range.start,
                    body_start: Some(range.start),
                    end: range.start + trimmed.len(),
                });
                result.push(range, Style::Rule);
                continue;
            }
            Event::Start(Tag::Item) => {
                if let Some(Some(next)) = lists.last_mut() {
                    result.push(range, Style::Number(*next));
                    *next += 1;
                } else if matches!(lists.last(), Some(None)) {
                    let depth = lists
                        .iter()
                        .filter(|l| l.is_none())
                        .count()
                        .saturating_sub(1)
                        .min(2) as u8;
                    result.push(range, Style::Bullet(depth));
                }
                continue;
            }
            Event::TaskListMarker(checked) => {
                if range.len() == 3 && source.starts_with('[') && source.ends_with(']') {
                    result.push(range, Style::Task(checked));
                }
                continue;
            }
            Event::Start(Tag::Heading { level, .. }) => {
                heading_depth += 1;
                result.no_image(range.clone());
                result.push(range, Style::Heading(level as usize));
                continue;
            }
            Event::End(TagEnd::Heading(_)) => {
                heading_depth = heading_depth.saturating_sub(1);
                continue;
            }
            Event::Start(Tag::Emphasis) => (1, Modifier::ITALIC),
            Event::Start(Tag::Strong) => (2, Modifier::BOLD),
            Event::Start(Tag::Strikethrough) => (
                source.bytes().take_while(|&b| b == b'~').count().min(2),
                Modifier::CROSSED_OUT,
            ),
            Event::Code(_) => {
                html_state.advance_suppression_text(source);
                let ticks = source.bytes().take_while(|&b| b == b'`').count();
                if source.contains('\n') && range.len() >= 2 * ticks {
                    let start = range.start + ticks;
                    let line_end = text[range.end..]
                        .find('\n')
                        .map_or(text.len(), |i| range.end + i);
                    let end = text[range.end..line_end].trim_end_matches('\r').len() + range.end;
                    if let Some(prev) = result.suppressed_blocks.last_mut()
                        && prev.end >= start
                    {
                        prev.end = prev.end.max(end);
                    } else {
                        result.suppressed_blocks.push(BlockSpan {
                            start,
                            body_start: Some(start),
                            end,
                        });
                    }
                }
                (ticks, Modifier::REVERSED)
            }
            Event::InlineMath(tex) => {
                record_math(
                    tex.into_string(),
                    false,
                    range,
                    source,
                    text,
                    heading_depth,
                    table_depth,
                    &mut html_state,
                    &mut result,
                );
                continue;
            }
            Event::DisplayMath(tex) => {
                record_math(
                    tex.into_string(),
                    true,
                    range,
                    source,
                    text,
                    heading_depth,
                    table_depth,
                    &mut html_state,
                    &mut result,
                );
                continue;
            }
            Event::Text(_) => {
                if !html_state.suppresses_spell() && !link_stack.iter().any(|l| l.is_autolink) {
                    push_spellable_text(text, range, &mut spellable);
                }
                html_state.advance_suppression_text(source);
                continue;
            }
            _ => continue,
        };
        result.push(range, Style::Inline(width, style));
    }
    if scanned_end < text.len() && html_state.has_open_state() {
        html_state.break_delimiter_run();
        html_state.reconcile_closing_only(&text[scanned_end..]);
    }
    if html_state.has_open_state() {
        has_cross_block_html = true;
    }
    *cache = current;
    result.tables = tables;
    let mut blocks = details::build_blocks(text, details_tags);
    if let Some(fm) = frontmatter {
        blocks.insert(0, fm);
    }
    result.details = blocks;
    result.checkpoints = checkpoints;
    result.unresolved_link = unresolved_link;
    result.has_cross_block_html = has_cross_block_html;
    result.set_no_spell_from_spellable(text.len(), spellable);
    result
}

fn push_spellable_text(
    text: &str,
    mut range: Range<usize>,
    spellable: &mut Vec<Range<usize>>,
) {
    let bytes = text.as_bytes();
    // `pulldown-cmark` omits the backslash from `Event::Text` ranges for
    // escaped ASCII punctuation (such as `isn\'t` or `well\-known`). Keep
    // that escape byte in `spellable` so word scanning does not see a
    // `no_spell` gap inside the token.
    if range.start > 0
        && !range.is_empty()
        && bytes[range.start - 1] == b'\\'
        && bytes[range.start].is_ascii_punctuation()
    {
        range.start -= 1;
    }
    spellable.push(range);
}

#[allow(clippy::too_many_arguments)]
fn record_math(
    latex: String,
    display: bool,
    range: Range<usize>,
    source: &str,
    text: &str,
    heading_depth: usize,
    table_depth: usize,
    html_state: &mut html_image::HtmlScanState,
    result: &mut Index,
) {
    if html_state.suppresses_images() {
        html_state.advance_suppression_text(source);
        return;
    }
    let delim_width = if display { 2 } else { 1 };
    if latex.trim().is_empty() || range.len() <= 2 * delim_width {
        return;
    }
    if source.contains('\n') {
        let start = range.start + delim_width;
        let line_end = text[range.end..]
            .find('\n')
            .map_or(text.len(), |i| range.end + i);
        let end = text[range.end..line_end].trim_end_matches('\r').len() + range.end;
        if let Some(prev) = result.suppressed_blocks.last_mut()
            && prev.end >= start
        {
            prev.end = prev.end.max(end);
        } else {
            result.suppressed_blocks.push(BlockSpan {
                start,
                body_start: Some(start),
                end,
            });
        }
    }
    result.push(range.clone(), Style::Math { display });
    if heading_depth == 0 && table_depth == 0 {
        if let Some(target) = html_state.html_link.clone() {
            result.link(Link {
                range: range.clone(),
                label: None,
                target,
            });
        }
        result.image(Image {
            range,
            kind: ImageKind::Math { latex, display },
        });
    }
}

struct ActiveLink {
    idx: usize,
    range: Range<usize>,
    child_end: usize,
    needs_label: bool,
    is_autolink: bool,
}

fn fixed_link_label(
    source: &str,
    range_start: usize,
    open: u8,
    close: u8,
    tail_len: usize,
) -> Option<Range<usize>> {
    let bytes = source.as_bytes();
    if bytes.len() <= 1 + tail_len || bytes[0] != open || bytes[bytes.len() - 1] != close {
        return None;
    }
    Some(range_start + 1..range_start + bytes.len() - tail_len)
}

fn collapsed_link_label(
    source: &str,
    range_start: usize,
) -> Option<Range<usize>> {
    if source.starts_with('[') && source.ends_with("][]") && source.len() > 4 {
        Some(range_start + 1..range_start + source.len() - 3)
    } else {
        None
    }
}

fn quote_container_col(
    text: &str,
    quote_start: usize,
) -> u16 {
    let line_start = text[..quote_start].rfind('\n').map_or(0, |i| i + 1);
    advance_columns(0, &text[line_start..quote_start]).min(u16::MAX as usize) as u16
}

pub(crate) fn frontmatter_end(text: &str) -> usize {
    leading_yaml_frontmatter(text).map_or(0, |fm| fm.full_end)
}

struct LeadingFrontmatter {
    open_line_end: usize,
    yaml_body: Range<usize>,
    close_line_start: usize,
    close_line_end: usize,
    full_end: usize,
}

fn leading_yaml_frontmatter(text: &str) -> Option<LeadingFrontmatter> {
    let first_lf = text.find('\n')?;
    let open_line = text[..first_lf].trim_end_matches('\r');
    if open_line.trim_end_matches([' ', '\t']) != "---" {
        return None;
    }
    let open_line_end = open_line.len();
    let body_start = first_lf + 1;
    let mut pos = body_start;
    while pos < text.len() {
        let next_lf = text[pos..].find('\n').map(|i| pos + i);
        let raw_end = next_lf.unwrap_or(text.len());
        let line = text[pos..raw_end].trim_end_matches('\r');
        let trimmed = line.trim_end_matches([' ', '\t']);
        if trimmed == "---" || trimmed == "..." {
            let close_line_end = pos + line.len();
            let full_end = next_lf.map_or(text.len(), |lf| lf + 1);
            return Some(LeadingFrontmatter {
                open_line_end,
                yaml_body: body_start..pos,
                close_line_start: pos,
                close_line_end,
                full_end,
            });
        }
        // A blank line immediately after the opening '---' means it is an
        // ordinary horizontal rule, not a YAML frontmatter block.
        if pos == body_start && trimmed.is_empty() {
            return None;
        }
        pos = next_lf.map_or(text.len(), |lf| lf + 1);
    }
    None
}

fn map_details_tag(
    segments: &[(usize, Range<usize>)],
    tag: details::DetailsTag,
) -> Option<details::DetailsTag> {
    match tag {
        details::DetailsTag::OpenDetails {
            range,
            default_open,
        } => Some(details::DetailsTag::OpenDetails {
            range: map_html_block_range(segments, range)?,
            default_open,
        }),
        details::DetailsTag::CloseDetails { range } => Some(details::DetailsTag::CloseDetails {
            range: map_html_block_range(segments, range)?,
        }),
        details::DetailsTag::OpenSummary { range } => Some(details::DetailsTag::OpenSummary {
            range: map_html_block_range(segments, range)?,
        }),
        details::DetailsTag::CloseSummary { range } => Some(details::DetailsTag::CloseSummary {
            range: map_html_block_range(segments, range)?,
        }),
    }
}

fn map_html_block_range(
    segments: &[(usize, Range<usize>)],
    norm_range: Range<usize>,
) -> Option<Range<usize>> {
    if segments.is_empty() || norm_range.is_empty() {
        return None;
    }
    let map_byte = |pos: usize, inclusive_end: bool| -> Option<usize> {
        let idx = segments
            .partition_point(|(norm_start, _)| *norm_start <= pos)
            .checked_sub(1)?;
        let (norm_start, src) = &segments[idx];
        let delta = pos - norm_start;
        let offset = src.start.saturating_add(delta + usize::from(inclusive_end));
        Some(offset.min(src.end))
    };
    let start = map_byte(norm_range.start, false)?;
    let end = map_byte(norm_range.end - 1, true)?;
    (start < end).then_some(start..end)
}

fn push_mapped_html_block_ranges(
    segments: &[(usize, Range<usize>)],
    norm_range: Range<usize>,
    out: &mut Vec<Range<usize>>,
) {
    if segments.is_empty() || norm_range.is_empty() {
        return;
    }
    let first = segments
        .partition_point(|(norm_start, _)| *norm_start <= norm_range.start)
        .saturating_sub(1);
    for (norm_start, src) in &segments[first..] {
        if *norm_start >= norm_range.end {
            break;
        }
        let seg_norm_end = norm_start + src.len();
        let overlap_start = norm_range.start.max(*norm_start);
        let overlap_end = norm_range.end.min(seg_norm_end);
        if overlap_start < overlap_end {
            let raw_start = src.start + (overlap_start - norm_start);
            let raw_end = src.start + (overlap_end - norm_start);
            out.push(raw_start..raw_end);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use crossterm::event::KeyCode;
    use crossterm::event::KeyModifiers;

    use crate::document::Document;
    use crate::selection::Selection;
    use crate::tabs::Tab;

    #[test]
    fn yaml_frontmatter_collapses_expands_highlights_and_stays_at_document_start() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;
        use ratatui::style::Color;

        let text = "---\ntitle: Hello\ntags: [rust]\n---\n\n# Heading\n\nBody\n";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("post.md".into(), Document::new(text.into()))],
            false,
        );
        let view = crate::layout::View {
            width: 40,
            height: 10,
            kitty: false,
        };
        let render = |editor: &mut crate::editor::Editor| -> Vec<String> {
            let tab = &mut editor.tabs[0];
            let index = tab.document.preview(&mut editor.syntax);
            let window = view.window_with_state(
                &tab.document.text,
                index,
                tab.selection.cursor,
                tab.stable_image_preview.as_ref(),
                &tab.details_open,
            );
            let details_ctx = crate::layout::DetailsContext {
                open: &tab.details_open,
                revealed: tab.revealed_details,
            };
            let page = view.page_with_state(
                &window,
                index,
                tab.selection,
                Default::default(),
                None,
                Some(&details_ctx),
                None,
            );
            let backend = ratatui::backend::TestBackend::new(40, 10);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            let bar = crate::render::TabBar::default();
            let status = editor.status();
            terminal
                .draw(|f| {
                    crate::render::body(
                        f,
                        &page,
                        0,
                        9,
                        &crate::render::Footer::Status(&status),
                        &bar,
                    )
                })
                .unwrap();
            let buf = terminal.backend().buffer();
            (0..9)
                .map(|y| {
                    (0..40)
                        .map(|x| buf[(x, y)].symbol())
                        .collect::<String>()
                        .trim_end()
                        .to_owned()
                })
                .collect()
        };

        // Frontmatter starts collapsed with a twisty header.
        let collapsed = render(&mut editor);
        assert_eq!(collapsed[0], "\u{25B8} Frontmatter");
        assert_eq!(collapsed[1], "");
        assert_eq!(collapsed[2], "Heading");

        // Pressing Enter on the collapsed header expands it without editing the
        // file.
        let now = Instant::now();
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            40,
            10,
            now,
        );
        assert!(!editor.tabs[0].document.dirty());
        let expanded = render(&mut editor);
        assert_eq!(expanded[0], "\u{25BE} Frontmatter");
        assert_eq!(expanded[1], "title: Hello");
        assert_eq!(expanded[2], "tags: [rust]");
        assert_eq!(expanded[3], "└───");
        assert_eq!(expanded[5], "Heading");

        // YAML keys/values inside frontmatter receive syntax highlighting.
        let md = crate::markdown::parse(text, &mut Default::default()).formats(
            text,
            0..text.len(),
            0,
            None,
        );
        let title_pos = text.find("title").unwrap();
        assert_ne!(md.formats[title_pos].foreground, Color::Reset);

        // Mid-document horizontal rules are never misparsed as frontmatter even
        // on local edits.
        let mid = "intro\n\n---\n\nmiddle\n\n---\n\nend";
        let mut doc = Document::new(mid.into());
        let mut syntax = Default::default();
        let _ = doc.preview(&mut syntax);
        let edit_at = mid.find("middle").unwrap();
        doc.replace(Selection::at(edit_at), edit_at..edit_at, "x", None);
        let idx = doc.preview(&mut syntax);
        assert!(idx.details_blocks().is_empty());
    }

    use crate::markdown::Target;

    #[test]
    fn mid_document_horizontal_rules_do_not_form_yaml_frontmatter() {
        // 2. Mid-document horizontal rules never swallow Markdown content as
        //    YAML metadata.
        let mid_rules = "intro\n\n---\ntitle: [docs](url)\n\n---\n";
        let md = crate::markdown::parse(mid_rules, &mut Default::default()).formats(
            mid_rules,
            0..mid_rules.len(),
            0,
            None,
        );
        assert_eq!(md.links.len(), 1);
        assert_eq!(md.links[0].target, Target::Url("url".into()));
        assert!(md.details.is_empty());
    }

    #[test]
    fn parses_inline_and_display_math_respects_exclusions_and_styles_plain_mode() {
        use ratatui::style::Color;

        use crate::markdown::BlockContext;
        use crate::markdown::ImageKind;
        use crate::markdown::Preview;
        use crate::markdown::SyntaxCache;
        use crate::markdown::anchor;

        let doc = concat!(
            "# Formula $x^2$\n\n",
            "Inline $E = mc^2$ and cost $5 to $10 or \\$x\\$.\n\n",
            "$$\n\\sum_{i=1}^n i\n$$\n\n",
            "Inline code `$a$` and `$$b$$`.\n\n",
            "```\n$c$\n$$\nd\n$$\n```\n\n",
            "<!-- $hidden$ -->\n\n",
            "| $cell$ |\n| --- |\n\n",
            "![alt $img$](pic.png)\n",
        );
        let mut cache = SyntaxCache::default();
        let index = crate::markdown::parse(doc, &mut cache);
        let md = index.formats(doc, 0..doc.len(), usize::MAX, None);

        // Expect: inline `$E = mc^2$`, display `$$\n\sum...\n$$`, and file
        // image `pic.png` (with alt preserving `img`).
        assert_eq!(md.images.len(), 3);
        assert_eq!(
            md.images[0].kind,
            ImageKind::Math {
                latex: "E = mc^2".into(),
                display: false,
            }
        );
        assert_eq!(&doc[md.images[0].range.clone()], "$E = mc^2$");
        assert_eq!(
            md.images[1].kind,
            ImageKind::Math {
                latex: "\n\\sum_{i=1}^n i\n".into(),
                display: true,
            }
        );
        assert_eq!(&doc[md.images[1].range.clone()], "$$\n\\sum_{i=1}^n i\n$$");
        assert_eq!(md.images[2].file_src(), "pic.png");
        assert_eq!(md.images[2].file_alt(), "alt img");

        // Heading anchor still includes inline math text.
        assert_eq!(anchor(doc, "formula-x2"), Some(0));

        // Multi-line display math suppresses Markdown list continuation.
        let preview = Preview::new(doc, &mut cache);
        let inside_display = doc.find("\\sum").unwrap();
        assert_eq!(
            preview.block_context_at(inside_display),
            BlockContext::Suppressed
        );

        // Plain-mode formatting colors math Cyan and hides `$` / `$$` when the
        // cursor is outside, revealing delimiters when cursor enters or a find
        // match hits inside the math span.
        let inline_range = md.images[0].range.clone();
        assert!(md.formats[inline_range.start].is_hidden());
        assert!(md.formats[inline_range.end - 1].is_hidden());
        assert_eq!(md.formats[inline_range.start + 1].foreground, Color::Cyan);

        let revealed = index.formats(doc, 0..doc.len(), inline_range.start + 2, None);
        assert!(!revealed.formats[inline_range.start].is_hidden());
        assert!(!revealed.formats[inline_range.end - 1].is_hidden());
        assert_eq!(revealed.formats[inline_range.start].foreground, Color::Cyan);

        let match_revealed = index.formats(
            doc,
            0..doc.len(),
            usize::MAX,
            Some(&(inline_range.start + 1..inline_range.start + 2)),
        );
        assert!(!match_revealed.formats[inline_range.start].is_hidden());
        assert!(!match_revealed.formats[inline_range.end - 1].is_hidden());

        // Incremental Preview::update succeeds when editing inside a math
        // paragraph.
        let mut inc_doc = Document::new("Intro\n\nValue $x^2$ here.\n\nOutro".into());
        let _ = inc_doc.preview(&mut cache);
        let pos = inc_doc.source().find("x^2").unwrap();
        inc_doc.replace(Selection::at(pos), pos..pos + 3, "y^3", None);
        let updated = inc_doc.preview(&mut cache);
        let src = inc_doc.source().to_owned();
        let updated_md = updated
            .window(0..src.len())
            .formats(&src, 0..src.len(), usize::MAX, None);
        assert_eq!(
            updated_md.images[0].kind,
            ImageKind::Math {
                latex: "y^3".into(),
                display: false,
            }
        );

        // Editing shortcuts (Ctrl-B, Ctrl-E, Ctrl-K) treat math spans as
        // atomic inline elements instead of silently excluding them.
        let apply = |source: &str, sel: Selection, op: crate::editing::EditOp| -> String {
            let mut out = source.to_owned();
            out.replace_range(op.range, &op.replacement);
            let _ = sel;
            out
        };
        let sel_all = |s: &str| Selection {
            anchor: 0,
            cursor: s.len(),
            drag_reveal: None,
        };
        let code_all = apply(
            "$x$ rest",
            sel_all("$x$ rest"),
            crate::editing::toggle_code("$x$ rest", sel_all("$x$ rest")),
        );
        assert_eq!(code_all, "`$x$ rest`");

        let bold_math = apply(
            "$a * b$",
            sel_all("$a * b$"),
            crate::editing::toggle_inline("$a * b$", sel_all("$a * b$"), "**"),
        );
        assert_eq!(bold_math, "**$a * b$**");

        let code_math = apply(
            "$x$",
            sel_all("$x$"),
            crate::editing::toggle_code("$x$", sel_all("$x$")),
        );
        assert_eq!(code_math, "`$x$`");

        let link_math = apply(
            "$a[0]$",
            sel_all("$a[0]$"),
            crate::editing::insert_link("$a[0]$", sel_all("$a[0]$")),
        );
        assert_eq!(link_math, "[$a[0]$](url)");

        // Selecting only part of a math span's interior does not corrupt it.
        let partial_sel = Selection {
            anchor: 1,
            cursor: 2,
            drag_reveal: None,
        };
        let partial_bold = apply(
            "$x + y$",
            partial_sel,
            crate::editing::toggle_inline("$x + y$", partial_sel, "**"),
        );
        assert_eq!(partial_bold, "$x + y$");
    }
}
