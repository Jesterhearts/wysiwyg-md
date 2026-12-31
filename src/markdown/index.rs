use std::cmp::Reverse;
use std::ops::Range;
use std::sync::Arc;

use md_syntax::Block;
use md_syntax::BlockKind;
use md_syntax::CodeBlockKind;
use md_syntax::FrontmatterKind;
use md_syntax::FrontmatterSpan;
use md_syntax::HeadingStyle;
use md_syntax::Inline;
use md_syntax::InlineKind;
use md_syntax::LinkKind;
use md_syntax::ListItem;
use md_syntax::ListKind;
use md_syntax::TextRange;
use md_syntax::TextSource;
use md_syntax::html::HtmlDocument;
use md_syntax::html::HtmlImage;
use md_syntax::html::analyze_html;
use unicode_segmentation::UnicodeSegmentation;

use super::BlockSpan;
use super::Callout;
use super::DecodedText;
use super::DetailsBlock;
use super::Image;
use super::ImageKind;
use super::ImageSizeHint;
use super::Index;
use super::IndexLink;
use super::Script;
use super::Style;
use super::SyntaxCache;
use super::Target;
use super::md_syntax_options;
use super::syntax;
use super::syntax::FenceRunsCache;
use crate::style::Effects;

pub(crate) fn frontmatter_end(text: &str) -> usize {
    md_syntax::frontmatter_end(text, md_syntax_options())
}

pub(super) fn frontmatter_details_block(fm: FrontmatterSpan) -> DetailsBlock {
    DetailsBlock {
        range: fm.range.start()..fm.range.end(),
        open_tag: fm.open_fence.start()..fm.open_fence.end(),
        header: Some(fm.open_fence.start()..fm.open_fence.end()),
        footer: Some(fm.close_fence.start()..fm.close_fence.end()),
        summary: "Frontmatter".into(),
        default_open: false,
    }
}

#[cfg(test)]
pub fn parse(
    text: &str,
    cache: &mut SyntaxCache,
) -> Index {
    let tree = md_syntax::parse(text, md_syntax_options());
    build_index_from_blocks(&text, &tree.blocks, None, Some(cache), None)
}

pub(super) fn build_index_from_blocks(
    source: &dyn TextSource,
    blocks: &[Block],
    clip_window: Option<Range<usize>>,
    cache: Option<&SyntaxCache>,
    fence_cache: Option<&FenceRunsCache>,
) -> Index {
    let html_doc = analyze_html(source, blocks);
    build_index_from_blocks_with_html(source, blocks, html_doc, clip_window, cache, fence_cache)
}

pub(super) fn build_index_from_blocks_with_html(
    source: &dyn TextSource,
    blocks: &[Block],
    html_doc: HtmlDocument,
    clip_window: Option<Range<usize>>,
    cache: Option<&SyntaxCache>,
    fence_cache: Option<&FenceRunsCache>,
) -> Index {
    enum Action<'a> {
        Enter(&'a Block),
        EnterItem {
            item: &'a ListItem,
            bullet_depth: Option<u8>,
            number: Option<u64>,
        },
        ExitHeading,
        ExitTable,
        ExitBulletList,
    }

    let mut result = Index::default();
    let mut frontmatter: Option<DetailsBlock> = None;
    let mut spellable: Vec<Range<usize>> = html_doc
        .summary_text
        .iter()
        .map(|r| r.start()..r.end())
        .collect();
    let mut html_img_cursor = 0usize;
    let mut heading_depth = 0usize;
    let mut table_depth = 0usize;
    let mut bullet_depth = 0usize;
    let mut script_candidates: Vec<ScriptCandidate> = Vec::new();
    let mut content_lines: Vec<TextRange> = Vec::new();

    let mut stack: Vec<Action<'_>> = Vec::with_capacity(blocks.len());
    for block in blocks.iter().rev() {
        stack.push(Action::Enter(block));
    }

    while let Some(action) = stack.pop() {
        match action {
            Action::ExitHeading => {
                heading_depth = heading_depth.saturating_sub(1);
            }
            Action::ExitTable => {
                table_depth = table_depth.saturating_sub(1);
            }
            Action::ExitBulletList => {
                bullet_depth = bullet_depth.saturating_sub(1);
            }
            Action::EnterItem {
                item,
                bullet_depth: b_depth,
                number,
            } => {
                if let Some(d) = b_depth {
                    let mr = item.marker.start()..item.marker.end();
                    if clip_overlaps(clip_window.as_ref(), &mr) {
                        result.push(mr, Style::Bullet(d));
                    }
                } else if let Some(num) = number {
                    let digits = item.marker.start()..item.marker.end().saturating_sub(1);
                    if !digits.is_empty() && clip_overlaps(clip_window.as_ref(), &digits) {
                        result.push(digits, Style::Number(num));
                    }
                }
                if let Some(task) = item.task {
                    let tr = task.range.start()..task.range.end();
                    if clip_overlaps(clip_window.as_ref(), &tr) {
                        result.push(tr, Style::Task(task.state));
                    }
                }
                for child in item.children.iter().rev() {
                    stack.push(Action::Enter(child));
                }
            }
            Action::Enter(block) => {
                let br = block.range.start()..block.range.end();
                match &block.kind {
                    BlockKind::Frontmatter { .. } => {
                        let fm = block.as_frontmatter().expect("frontmatter block");
                        result.suppressed_blocks.push(BlockSpan {
                            start: 0,
                            body_start: Some(0),
                            end: fm.range.end(),
                        });
                        result.no_image(0..fm.full_range.end());
                        if let Some(cache) = cache {
                            let lang = match fm.kind {
                                FrontmatterKind::Yaml => "yaml",
                                FrontmatterKind::Toml => "toml",
                            };
                            syntax::highlight_raw_slice(
                                lang,
                                source,
                                fm.body.start()..fm.body.end(),
                                clip_window.as_ref(),
                                &mut result,
                                cache,
                                fence_cache,
                            );
                        }
                        frontmatter = Some(frontmatter_details_block(fm));
                    }
                    BlockKind::CodeBlock { kind, lines } => {
                        let trimmed_end = strip_trailing_line_end(source, br.start, br.end);
                        let line_start = line_start_source(source, br.start);
                        result.code_blocks.push(line_start..trimmed_end);
                        result.no_image(br.clone());
                        match kind {
                            CodeBlockKind::Fenced {
                                open_fence, info, ..
                            } => {
                                let after_open = line_full_end_after(source, open_fence.end());
                                let body_start = (after_open > open_fence.end()
                                    && after_open <= trimmed_end)
                                    .then_some(after_open);
                                result.suppressed_blocks.push(BlockSpan {
                                    start: br.start,
                                    body_start,
                                    end: trimmed_end,
                                });
                                if let Some(cache) = cache {
                                    syntax::highlight_code_lines(
                                        info,
                                        source,
                                        br.clone(),
                                        lines,
                                        clip_window.as_ref(),
                                        &mut result,
                                        cache,
                                        fence_cache,
                                    );
                                }
                            }
                            CodeBlockKind::Indented => {
                                result.suppressed_blocks.push(BlockSpan {
                                    start: br.start,
                                    body_start: Some(br.start),
                                    end: trimmed_end,
                                });
                            }
                        }
                    }
                    BlockKind::HtmlBlock { lines, .. } => {
                        let trimmed_end = strip_trailing_line_end(source, br.start, br.end);
                        result.suppressed_blocks.push(BlockSpan {
                            start: br.start,
                            body_start: Some(br.start),
                            end: trimmed_end,
                        });
                        content_lines.extend(lines.iter().map(|l| l.range));
                    }
                    BlockKind::Table { header, rows, .. } => {
                        table_depth += 1;
                        result.no_image(br.clone());
                        if let Some(table_range) = clean_top_level_table_range(source, block) {
                            result.tables.push(table_range);
                        }
                        stack.push(Action::ExitTable);
                        for row in std::iter::once(header).chain(rows.iter()) {
                            for cell in &row.cells {
                                visit_inlines(
                                    source,
                                    &cell.inlines,
                                    false,
                                    heading_depth,
                                    table_depth,
                                    &html_doc,
                                    &mut html_img_cursor,
                                    &mut spellable,
                                    &mut script_candidates,
                                    &mut result,
                                );
                            }
                        }
                    }
                    BlockKind::Heading {
                        level,
                        style,
                        marker,
                        content,
                        lines,
                        closing_marker,
                        attributes,
                        inlines,
                    } => {
                        heading_depth += 1;
                        result.no_image(br.clone());
                        match style {
                            HeadingStyle::Atx => {
                                if let Some(open) = block.atx_opening_range()
                                    && open.len() > marker.len()
                                {
                                    let close = if closing_marker.is_some() || attributes.is_some()
                                    {
                                        let cs = content.end().min(br.end);
                                        (cs < br.end).then_some((cs, br.end))
                                    } else {
                                        None
                                    };
                                    result.push(
                                        br.clone(),
                                        Style::Heading {
                                            level: level.as_usize(),
                                            open_end: open.end(),
                                            close,
                                        },
                                    );
                                }
                            }
                            HeadingStyle::Setext => {
                                if !lines.is_empty()
                                    && let Some(clean) =
                                        clean_setext_heading(source, *content, *marker)
                                {
                                    result.setext_underlines.push(clean.underline_start);
                                    result.push(
                                        clean.first_line_start..clean.underline_end,
                                        Style::SetextHeading {
                                            level: level.as_usize(),
                                            content_start: clean.content_start,
                                            content_end: clean.content_end,
                                            underline_start: clean.underline_start,
                                            underline_full_end: clean.underline_full_end,
                                        },
                                    );
                                }
                            }
                        }
                        stack.push(Action::ExitHeading);
                        content_lines.extend(lines.iter().map(|l| l.range));
                        visit_inlines(
                            source,
                            inlines,
                            lines.len() > 1,
                            heading_depth,
                            table_depth,
                            &html_doc,
                            &mut html_img_cursor,
                            &mut spellable,
                            &mut script_candidates,
                            &mut result,
                        );
                    }
                    BlockKind::Paragraph { lines, inlines } => {
                        content_lines.extend(lines.iter().map(|l| l.range));
                        visit_inlines(
                            source,
                            inlines,
                            lines.len() > 1,
                            heading_depth,
                            table_depth,
                            &html_doc,
                            &mut html_img_cursor,
                            &mut spellable,
                            &mut script_candidates,
                            &mut result,
                        );
                    }
                    BlockKind::BlockQuote {
                        marker_ranges,
                        alert,
                        children,
                    } => {
                        let callout = alert.map(|a| Callout::from_alert(a.kind));
                        for m in marker_ranges {
                            let mr = m.start()..m.end();
                            if clip_overlaps(clip_window.as_ref(), &mr) {
                                result.push(mr, Style::QuoteBar(callout));
                            }
                        }
                        if let (Some(a), Some(c)) = (alert, callout) {
                            let ar = a.marker.start()..a.marker.end();
                            if clip_overlaps(clip_window.as_ref(), &ar) {
                                result.push(ar, Style::AlertTag(c));
                            }
                        }
                        for child in children.iter().rev() {
                            stack.push(Action::Enter(child));
                        }
                    }
                    BlockKind::List { kind, items, .. } => {
                        let (is_bullet, start_num) = match *kind {
                            ListKind::Bullet { .. } => (true, 0),
                            ListKind::Ordered { start, .. } => (false, start),
                        };
                        let item_b_depth = if is_bullet {
                            let d = bullet_depth.min(2) as u8;
                            bullet_depth += 1;
                            stack.push(Action::ExitBulletList);
                            Some(d)
                        } else {
                            None
                        };
                        for (idx, item) in items.iter().enumerate().rev() {
                            stack.push(Action::EnterItem {
                                item,
                                bullet_depth: item_b_depth,
                                number: (!is_bullet)
                                    .then_some(start_num.saturating_add(idx as u64)),
                            });
                        }
                    }
                    BlockKind::FootnoteDefinition {
                        label,
                        marker_range,
                        children,
                        ..
                    } => {
                        let mr = marker_range.start()..marker_range.end();
                        if clip_overlaps(clip_window.as_ref(), &mr) {
                            result.link(IndexLink::new(mr, None, Target::Reference(label.clone())));
                        }
                        for child in children.iter().rev() {
                            stack.push(Action::Enter(child));
                        }
                    }
                    BlockKind::ThematicBreak { .. } => {
                        result.suppressed_blocks.push(BlockSpan {
                            start: br.start,
                            body_start: Some(br.start),
                            end: br.end,
                        });
                        result.push(br, Style::Rule);
                    }
                    BlockKind::LinkDefinition(_) => {}
                }
            }
        }
    }

    flush_html_images_before(
        &html_doc.images,
        &mut html_img_cursor,
        usize::MAX,
        &mut result,
    );
    super::html::apply_html_elements(
        source,
        &html_doc,
        &content_lines,
        &mut script_candidates,
        &mut result,
    );
    emit_script_candidates(source, &content_lines, script_candidates, &mut result);

    result.sort_spans();
    let mut details: Vec<DetailsBlock> =
        Vec::with_capacity(html_doc.details.len() + usize::from(frontmatter.is_some()));
    if let Some(fm) = frontmatter {
        details.push(fm);
    }
    details.extend(html_doc.details.into_iter().map(DetailsBlock::from));
    result.details = details;
    result.has_cross_block_html = html_doc.has_cross_block_html;
    let spell_scope = clip_window.unwrap_or(0..source.byte_len());
    result.set_no_spell_from_spellable_in_range(spell_scope, spellable);
    result
}

#[derive(Clone, Copy)]
pub(super) struct ScriptCandidate {
    pub(super) range: TextRange,
    pub(super) open: TextRange,
    pub(super) close: TextRange,
    pub(super) kind: Script,
}

#[allow(clippy::too_many_arguments)]
fn visit_inlines(
    source: &dyn TextSource,
    inlines: &[Inline],
    may_be_multiline: bool,
    heading_depth: usize,
    table_depth: usize,
    html_doc: &HtmlDocument,
    html_img_cursor: &mut usize,
    spellable: &mut Vec<Range<usize>>,
    script_candidates: &mut Vec<ScriptCandidate>,
    result: &mut Index,
) {
    enum Step<'a> {
        Enter(&'a Inline),
        ExitAutolink,
        ExitImage,
        AppendAlt(&'static str),
    }

    let mut image_stack: Vec<usize> = Vec::new();
    let mut autolink_depth = 0usize;
    let mut stack: Vec<Step<'_>> = inlines.iter().rev().map(Step::Enter).collect();

    while let Some(step) = stack.pop() {
        match step {
            Step::ExitAutolink => {
                autolink_depth = autolink_depth.saturating_sub(1);
            }
            Step::ExitImage => {
                let _ = image_stack.pop();
            }
            Step::AppendAlt(text) => {
                append_image_alt(&image_stack, result, text);
            }
            Step::Enter(inl) => {
                let r = inl.range.start()..inl.range.end();

                if !image_stack.is_empty() {
                    match &inl.kind {
                        InlineKind::Text => {
                            push_unsuppressed_spellable(r, &html_doc.suppressed_spell, spellable);
                            append_image_alt(&image_stack, result, &source.slice_range(inl.range));
                        }
                        InlineKind::Escape { ch } => {
                            push_unsuppressed_spellable(r, &html_doc.suppressed_spell, spellable);
                            let mut buf = [0u8; 4];
                            append_image_alt(&image_stack, result, ch.encode_utf8(&mut buf));
                        }
                        InlineKind::Entity { decoded } => {
                            push_unsuppressed_spellable(r, &html_doc.suppressed_spell, spellable);
                            append_image_alt(&image_stack, result, decoded);
                        }
                        InlineKind::CodeSpan { value, .. } => {
                            append_image_alt(&image_stack, result, value);
                        }
                        InlineKind::InlineMath { latex } | InlineKind::DisplayMath { latex } => {
                            append_image_alt(&image_stack, result, latex);
                        }
                        InlineKind::SoftBreak | InlineKind::HardBreak { .. } => {
                            append_image_alt(&image_stack, result, " ");
                        }
                        InlineKind::Superscript { children } => {
                            // Keep `^` delimiters in image captions because
                            // terminal cells cannot render raised text.
                            append_image_alt(&image_stack, result, "^");
                            stack.push(Step::AppendAlt("^"));
                            for child in children.iter().rev() {
                                stack.push(Step::Enter(child));
                            }
                        }
                        InlineKind::Subscript { children } => {
                            // Keep `~` delimiters in image captions because
                            // terminal cells cannot render lowered text.
                            append_image_alt(&image_stack, result, "~");
                            stack.push(Step::AppendAlt("~"));
                            for child in children.iter().rev() {
                                stack.push(Step::Enter(child));
                            }
                        }
                        InlineKind::Emphasis { children, .. }
                        | InlineKind::Strong { children, .. }
                        | InlineKind::Strikethrough { children, .. }
                        | InlineKind::Insert { children }
                        | InlineKind::Highlight { children }
                        | InlineKind::Link { children, .. } => {
                            for child in children.iter().rev() {
                                stack.push(Step::Enter(child));
                            }
                        }
                        InlineKind::Image { children, .. } => {
                            image_stack.push(usize::MAX);
                            stack.push(Step::ExitImage);
                            for child in children.iter().rev() {
                                stack.push(Step::Enter(child));
                            }
                        }
                        InlineKind::FootnoteReference { .. } | InlineKind::InlineHtml => {}
                    }
                    continue;
                }

                match &inl.kind {
                    InlineKind::Text => {
                        if autolink_depth == 0 {
                            push_unsuppressed_spellable(r, &html_doc.suppressed_spell, spellable);
                        }
                    }
                    InlineKind::Escape { ch } => {
                        if autolink_depth == 0 {
                            push_unsuppressed_spellable(
                                r.clone(),
                                &html_doc.suppressed_spell,
                                spellable,
                            );
                        }
                        if r.len() >= 2
                            && ch.is_ascii()
                            && u8::try_from(r.len() - 1).is_ok()
                            && source.byte_at(r.end - 1) == Some(*ch as u8)
                            && (r.start..r.end - 1).all(|b| source.byte_at(b) == Some(b'\\'))
                            && is_standalone_delimiter(source, TextRange::new(r.start, r.end - 1))
                        {
                            result.push(r, Style::Escape);
                        }
                    }
                    InlineKind::Entity { decoded } => {
                        if autolink_depth == 0 {
                            push_unsuppressed_spellable(
                                r.clone(),
                                &html_doc.suppressed_spell,
                                spellable,
                            );
                        }
                        if !html_doc.is_image_suppressed(r.start)
                            && let Some(text) = renderable_entity(source, inl.range, decoded)
                        {
                            result.push(r, Style::Entity(text));
                        }
                    }
                    InlineKind::HardBreak { backslash } => {
                        if *backslash
                            && source.byte_at(r.start) == Some(b'\\')
                            && is_standalone_delimiter(source, TextRange::new(r.start, r.start + 1))
                            && (source.byte_at(r.start + 1) == Some(b'\n')
                                || (source.byte_at(r.start + 1) == Some(b'\r')
                                    && source.byte_at(r.start + 2) == Some(b'\n')))
                        {
                            result.push(r.start..r.start + 1, Style::HardBreak);
                        }
                    }
                    InlineKind::SoftBreak | InlineKind::InlineHtml => {}
                    InlineKind::Emphasis { children, .. } => {
                        push_delimited_style(inl, Effects::ITALIC, result);
                        for child in children.iter().rev() {
                            stack.push(Step::Enter(child));
                        }
                    }
                    InlineKind::Strong { children, .. } => {
                        push_delimited_style(inl, Effects::BOLD, result);
                        for child in children.iter().rev() {
                            stack.push(Step::Enter(child));
                        }
                    }
                    InlineKind::Strikethrough { children, .. } => {
                        push_delimited_style(inl, Effects::STRIKETHROUGH, result);
                        for child in children.iter().rev() {
                            stack.push(Step::Enter(child));
                        }
                    }
                    InlineKind::Insert { children } => {
                        push_delimited_style(inl, Effects::UNDERLINE, result);
                        for child in children.iter().rev() {
                            stack.push(Step::Enter(child));
                        }
                    }
                    InlineKind::Highlight { children } => {
                        push_delimited_style(inl, Effects::INVERT, result);
                        for child in children.iter().rev() {
                            stack.push(Step::Enter(child));
                        }
                    }
                    InlineKind::Superscript { children } => {
                        if let Some((open, close)) = inl.delimiter_ranges() {
                            script_candidates.push(ScriptCandidate {
                                range: inl.range,
                                open,
                                close,
                                kind: Script::Superscript,
                            });
                        }
                        for child in children.iter().rev() {
                            stack.push(Step::Enter(child));
                        }
                    }
                    InlineKind::Subscript { children } => {
                        if let Some((open, close)) = inl.delimiter_ranges() {
                            script_candidates.push(ScriptCandidate {
                                range: inl.range,
                                open,
                                close,
                                kind: Script::Subscript,
                            });
                        }
                        for child in children.iter().rev() {
                            stack.push(Step::Enter(child));
                        }
                    }
                    InlineKind::CodeSpan { ticks, .. } => {
                        if *ticks > 0 && r.len() >= 2 * *ticks {
                            if may_be_multiline && source.slice_range(inl.range).contains('\n') {
                                record_multiline_inline_suppression(
                                    source,
                                    r.clone(),
                                    *ticks,
                                    result,
                                );
                            }
                            result.push(
                                r,
                                Style::InlineCode {
                                    open: *ticks,
                                    close: *ticks,
                                },
                            );
                        }
                    }
                    InlineKind::InlineMath { latex } => {
                        if !html_doc.is_image_suppressed(r.start) {
                            record_math(
                                latex.clone(),
                                false,
                                inl.range,
                                may_be_multiline,
                                source,
                                heading_depth,
                                table_depth,
                                html_doc,
                                html_img_cursor,
                                result,
                            );
                        }
                    }
                    InlineKind::DisplayMath { latex } => {
                        if !html_doc.is_image_suppressed(r.start) {
                            record_math(
                                latex.clone(),
                                true,
                                inl.range,
                                may_be_multiline,
                                source,
                                heading_depth,
                                table_depth,
                                html_doc,
                                html_img_cursor,
                                result,
                            );
                        }
                    }
                    InlineKind::Link {
                        kind,
                        label_range,
                        destination,
                        children,
                        ..
                    } => {
                        let clickable = !matches!(kind, LinkKind::ExtendedAutolink)
                            || (html_doc.link_href_at(r.start).is_none()
                                && !html_doc.is_image_suppressed(r.start)
                                && destination.split_once(':').is_some_and(|(scheme, _)| {
                                    scheme.eq_ignore_ascii_case("http")
                                        || scheme.eq_ignore_ascii_case("https")
                                        || scheme.eq_ignore_ascii_case("mailto")
                                }));
                        if clickable {
                            let label = label_range
                                .filter(|lr| !lr.is_empty())
                                .map(|lr| lr.start()..lr.end());
                            result.link(IndexLink::new(
                                r,
                                label,
                                Target::Url(Arc::clone(destination)),
                            ));
                        }
                        if matches!(
                            kind,
                            LinkKind::Autolink
                                | LinkKind::EmailAutolink
                                | LinkKind::ExtendedAutolink
                        ) {
                            autolink_depth += 1;
                            stack.push(Step::ExitAutolink);
                        }
                        for child in children.iter().rev() {
                            stack.push(Step::Enter(child));
                        }
                    }
                    InlineKind::Image {
                        destination,
                        children,
                        ..
                    } => {
                        if heading_depth > 0
                            || table_depth > 0
                            || html_doc.is_image_suppressed(r.start)
                        {
                            image_stack.push(usize::MAX);
                        } else {
                            flush_html_images_before(
                                &html_doc.images,
                                html_img_cursor,
                                r.start,
                                result,
                            );
                            let idx = result.image(Image {
                                range: r,
                                kind: ImageKind::File {
                                    src: destination.as_ref().to_owned(),
                                    alt: String::new(),
                                    size: ImageSizeHint::default(),
                                },
                            });
                            image_stack.push(idx);
                        }
                        stack.push(Step::ExitImage);
                        for child in children.iter().rev() {
                            stack.push(Step::Enter(child));
                        }
                    }
                    InlineKind::FootnoteReference { label } => {
                        result.link(IndexLink::new(r, None, Target::Definition(label.clone())));
                    }
                }
            }
        }
    }
}

fn flush_html_images_before(
    html_images: &[HtmlImage],
    cursor: &mut usize,
    limit: usize,
    result: &mut Index,
) {
    while let Some(img) = html_images.get(*cursor) {
        if img.range.start() >= limit {
            break;
        }
        *cursor += 1;
        let range = img.range.start()..img.range.end();
        result.image(Image {
            range,
            kind: ImageKind::File {
                src: img.src.clone(),
                alt: img.alt.clone(),
                size: ImageSizeHint::from(img.size),
            },
        });
    }
}

fn push_unsuppressed_spellable(
    range: Range<usize>,
    suppressed: &[TextRange],
    out: &mut Vec<Range<usize>>,
) {
    for_each_unsuppressed_segment(suppressed, range, |seg| out.push(seg));
}

fn push_delimited_style(
    inl: &Inline,
    modifier: Effects,
    result: &mut Index,
) {
    if let Some((open, close)) = inl.delimiter_ranges() {
        result.push(
            inl.range.start()..inl.range.end(),
            Style::Inline {
                open: open.len(),
                close: close.len(),
                effects: modifier,
            },
        );
    }
}

fn emit_script_candidates(
    source: &dyn TextSource,
    content_lines: &[TextRange],
    mut candidates: Vec<ScriptCandidate>,
    result: &mut Index,
) {
    if candidates.is_empty() {
        return;
    }
    candidates.sort_by_key(|c| (c.range.start(), Reverse(c.range.end())));
    let mut active_end = 0usize;
    for cand in candidates {
        if cand.range.start() < active_end {
            continue;
        }
        if (cand.open.is_empty() && cand.close.is_empty()) || cand.open.end() >= cand.close.start()
        {
            continue;
        }
        let inner = TextRange::new(cand.open.end(), cand.close.start());
        if has_image_in(&result.images, inner) {
            // Reserve the outer span so nested scripts inside an image-bearing
            // script stay literal rather than rendering independently.
            active_end = cand.range.end();
            continue;
        }
        let hide_delimiters = !has_line_break(source, cand.open)
            && !has_line_break(source, cand.close)
            && is_standalone_delimiter(source, cand.open)
            && is_standalone_delimiter(source, cand.close);
        let range = cand.range.start()..cand.range.end();
        if !has_line_break(source, inner) {
            result.push(
                range,
                Style::Script {
                    open: cand.open.len(),
                    close: cand.close.len(),
                    hide_delimiters,
                    kind: Some(cand.kind),
                },
            );
        } else {
            result.push(
                range,
                Style::Script {
                    open: cand.open.len(),
                    close: cand.close.len(),
                    hide_delimiters,
                    kind: None,
                },
            );
            // Clip multiline script styling to container-stripped content lines
            // so continuation prefixes (blockquote bars, list indentation,
            // footnotes) stay at baseline height.
            for_each_content_segment(source, content_lines, inner.start()..inner.end(), |seg| {
                result.push(seg, Style::ScriptRun(cand.kind));
            });
        }
        active_end = cand.range.end();
    }
}

/// Yields each non-empty subrange of `range` that lies inside a
/// container-stripped content line.
///
/// Single-line ranges are yielded directly so elements inside blocks that do
/// not populate `content_lines` (such as single-line table cells) keep
/// working. Every multiline HTML element, script, or image comes from an
/// `HtmlBlock`, `Paragraph`, or `Heading`, which all populate `content_lines`.
pub(super) fn for_each_content_segment(
    source: &dyn TextSource,
    content_lines: &[TextRange],
    range: Range<usize>,
    mut f: impl FnMut(Range<usize>),
) {
    if range.is_empty() {
        return;
    }
    if !has_line_break(source, TextRange::new(range.start, range.end)) {
        f(range);
        return;
    }
    let first_line = content_lines.partition_point(|line| line.end() <= range.start);
    for line in &content_lines[first_line..] {
        if line.start() >= range.end {
            break;
        }
        let seg_start = line.start().max(range.start);
        let seg_end = line.end().min(range.end);
        if seg_start < seg_end {
            f(seg_start..seg_end);
        }
    }
}

/// Yields each non-empty subrange of `range` that lies outside the sorted,
/// non-overlapping `suppressed` intervals.
pub(super) fn for_each_unsuppressed_segment(
    suppressed: &[TextRange],
    range: Range<usize>,
    mut f: impl FnMut(Range<usize>),
) {
    if range.is_empty() {
        return;
    }
    let mut cur = range.start;
    let idx = suppressed.partition_point(|s| s.end() <= cur);
    for sup in &suppressed[idx..] {
        if sup.start() >= range.end {
            break;
        }
        if sup.start() > cur {
            f(cur..sup.start());
        }
        cur = cur.max(sup.end());
        if cur >= range.end {
            return;
        }
    }
    if cur < range.end {
        f(cur..range.end);
    }
}

pub(super) fn has_line_break(
    source: &dyn TextSource,
    range: TextRange,
) -> bool {
    source.slice_range(range).contains(['\n', '\r'])
}

pub(super) fn has_image_in(
    images: &[Image],
    inner: TextRange,
) -> bool {
    let idx = images.partition_point(|img| img.range.end <= inner.start());
    images
        .get(idx)
        .is_some_and(|img| img.range.start < inner.end())
}

pub(super) fn is_clean_lf_line(
    source: &dyn TextSource,
    line: TextRange,
) -> bool {
    lf_line_start_strict(source, line.start()).is_some()
        && lf_line_end_strict(source, line.end()).is_some()
}

/// Validates that an HTML character entity can safely replace its source span
/// with a single rendered glyph.
///
/// Only single-grapheme decoded clusters are rendered; multi-grapheme HTML5
/// named entities (such as `&fjlig;` -> `"fj"` and `&ThickSpace;`) are
/// intentionally left literal. Keeping a 1-to-1 mapping between each decoded
/// entity and a single laid-out glyph avoids mid-entity line wrapping, which
/// would otherwise split one source span across visual rows and break caret
/// placement and hit-testing. Every numeric entity and almost all named
/// entities (including two-codepoint base+combining pairs like
/// `&NotEqualTilde;`) are single grapheme clusters.
pub(super) fn renderable_entity(
    source: &dyn TextSource,
    range: TextRange,
    decoded: &str,
) -> Option<DecodedText> {
    if range.len() < 2 || u8::try_from(range.len()).is_err() {
        return None;
    }
    let mut graphemes = decoded.graphemes(true);
    let grapheme = graphemes.next()?;
    if graphemes.next().is_some() || crate::layout::printable(grapheme) != grapheme {
        return None;
    }
    if !is_standalone_delimiter(source, range) {
        return None;
    }
    DecodedText::new(decoded)
}

pub(super) fn is_standalone_delimiter(
    source: &dyn TextSource,
    delim: TextRange,
) -> bool {
    is_grapheme_boundary_in_source(source, delim.start())
        && is_grapheme_boundary_in_source(source, delim.end())
}

fn floor_char_boundary(
    source: &dyn TextSource,
    mut pos: usize,
) -> usize {
    while pos > 0 && source.byte_at(pos).is_some_and(|b| b & 0xC0 == 0x80) {
        pos -= 1;
    }
    pos
}

fn ceil_char_boundary(
    source: &dyn TextSource,
    mut pos: usize,
) -> usize {
    let len = source.byte_len();
    while pos < len && source.byte_at(pos).is_some_and(|b| b & 0xC0 == 0x80) {
        pos += 1;
    }
    pos
}

fn is_grapheme_boundary_in_source(
    source: &dyn TextSource,
    offset: usize,
) -> bool {
    let len = source.byte_len();
    if offset == 0 || offset >= len {
        return true;
    }
    let Some(prev) = source.byte_at(offset - 1) else {
        return true;
    };
    let Some(next) = source.byte_at(offset) else {
        return true;
    };
    if prev.is_ascii() && next.is_ascii() {
        return !(prev == b'\r' && next == b'\n');
    }
    const CHUNK: usize = 64;
    let chunk_start = floor_char_boundary(source, offset.saturating_sub(CHUNK));
    let chunk_end = ceil_char_boundary(source, (offset + CHUNK).min(len));
    let chunk = source.slice_range(TextRange::new(chunk_start, chunk_end));
    let mut cursor = unicode_segmentation::GraphemeCursor::new(offset, len, true);
    loop {
        match cursor.is_boundary(&chunk, chunk_start) {
            Ok(is_boundary) => return is_boundary,
            Err(unicode_segmentation::GraphemeIncomplete::PreContext(needed)) => {
                if needed == 0 {
                    return false;
                }
                let prev_start = floor_char_boundary(source, needed.saturating_sub(CHUNK));
                let prev_chunk = source.slice_range(TextRange::new(prev_start, needed));
                cursor.provide_context(&prev_chunk, prev_start);
            }
            Err(_) => return false,
        }
    }
}

fn clip_overlaps(
    clip: Option<&Range<usize>>,
    range: &Range<usize>,
) -> bool {
    clip.is_none_or(|w| range.end > w.start && range.start < w.end)
}

fn append_image_alt(
    image_stack: &[usize],
    result: &mut Index,
    text: &str,
) {
    if let Some(&idx) = image_stack.first()
        && idx != usize::MAX
        && let ImageKind::File { alt, .. } = &mut result.images[idx].kind
    {
        alt.push_str(text);
    }
}

fn record_multiline_inline_suppression(
    source: &dyn TextSource,
    range: Range<usize>,
    delim_width: usize,
    result: &mut Index,
) {
    let start = range.start + delim_width;
    let end = line_content_end_after(source, range.end);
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

#[allow(clippy::too_many_arguments)]
fn record_math(
    latex: String,
    display: bool,
    range: TextRange,
    may_be_multiline: bool,
    source: &dyn TextSource,
    heading_depth: usize,
    table_depth: usize,
    html_doc: &HtmlDocument,
    html_img_cursor: &mut usize,
    result: &mut Index,
) {
    let delim_width = if display { 2 } else { 1 };
    if latex.trim().is_empty() || range.len() <= 2 * delim_width {
        return;
    }
    let r = range.start()..range.end();
    if may_be_multiline && source.slice_range(range).contains('\n') {
        record_multiline_inline_suppression(source, r.clone(), delim_width, result);
    }
    result.push(r.clone(), Style::Math { display });
    if heading_depth == 0 && table_depth == 0 {
        flush_html_images_before(&html_doc.images, html_img_cursor, r.start, result);
        result.image(Image {
            range: r,
            kind: ImageKind::Math { latex, display },
        });
    }
}

pub(super) fn clean_top_level_table_range(
    source: &dyn TextSource,
    block: &Block,
) -> Option<Range<usize>> {
    if !matches!(block.kind, BlockKind::Table { .. }) {
        return None;
    }
    let start = line_start_source(source, block.range.start());
    if !source
        .slice_range(TextRange::new(start, block.range.start()))
        .trim()
        .is_empty()
    {
        return None;
    }
    let raw = source.slice_range(block.range);
    if raw
        .split_inclusive('\n')
        .any(|line| line.trim_end_matches("\r\n").contains('\r'))
    {
        return None;
    }
    let end = block.range.start() + raw.trim_end_matches(['\r', '\n']).len();
    Some(start..end)
}

pub(super) fn line_start_source(
    source: &dyn TextSource,
    offset: usize,
) -> usize {
    let mut i = offset.min(source.byte_len());
    while i > 0 {
        i -= 1;
        if source.byte_at(i) == Some(b'\n') {
            return i + 1;
        }
    }
    0
}

pub(super) struct CleanSetext {
    pub first_line_start: usize,
    pub content_start: usize,
    pub content_end: usize,
    pub underline_start: usize,
    pub underline_end: usize,
    pub underline_full_end: usize,
}

pub(super) fn clean_setext_heading(
    source: &dyn TextSource,
    content: TextRange,
    marker: TextRange,
) -> Option<CleanSetext> {
    let first_line_start = lf_line_start_strict(source, content.start())?;
    let underline_start = lf_line_start_strict(source, marker.start())?;
    if underline_start <= content.end() {
        return None;
    }
    let (underline_end, underline_full_end) = lf_line_end_strict(source, marker.end())?;
    // Reject any bare `\r` (not followed by `\n`) inside the heading so
    // Setext layout stays aligned with LF-delimited wrapper rows.
    let body = source.slice_range(TextRange::new(first_line_start, underline_end));
    let bytes = body.as_bytes();
    if bytes
        .iter()
        .enumerate()
        .any(|(i, &b)| b == b'\r' && bytes.get(i + 1) != Some(&b'\n'))
    {
        return None;
    }
    Some(CleanSetext {
        first_line_start,
        content_start: content.start(),
        content_end: content.end(),
        underline_start,
        underline_end,
        underline_full_end,
    })
}

fn lf_line_start_strict(
    source: &dyn TextSource,
    offset: usize,
) -> Option<usize> {
    let mut i = offset.min(source.byte_len());
    while i > 0 {
        i -= 1;
        match source.byte_at(i) {
            Some(b'\n') => return Some(i + 1),
            Some(b'\r') => return None,
            _ => {}
        }
    }
    Some(0)
}

fn lf_line_end_strict(
    source: &dyn TextSource,
    offset: usize,
) -> Option<(usize, usize)> {
    let len = source.byte_len();
    let mut i = offset.min(len);
    while i < len {
        match source.byte_at(i) {
            Some(b'\n') => return Some((i, i + 1)),
            Some(b'\r') => {
                return (source.byte_at(i + 1) == Some(b'\n')).then_some((i, i + 2));
            }
            _ => i += 1,
        }
    }
    Some((len, len))
}

pub(super) fn line_content_end_after(
    source: &dyn TextSource,
    offset: usize,
) -> usize {
    let len = source.byte_len();
    let mut i = offset.min(len);
    while i < len {
        if source.byte_at(i) == Some(b'\n') {
            break;
        }
        i += 1;
    }
    if i > offset && source.byte_at(i - 1) == Some(b'\r') {
        i - 1
    } else {
        i
    }
}

pub(super) fn line_full_end_after(
    source: &dyn TextSource,
    offset: usize,
) -> usize {
    let len = source.byte_len();
    if offset >= len {
        return len;
    }
    match source.byte_at(offset) {
        Some(b'\r') if source.byte_at(offset + 1) == Some(b'\n') => offset + 2,
        Some(b'\n' | b'\r') => offset + 1,
        _ => offset,
    }
}

pub(super) fn strip_trailing_line_end(
    source: &dyn TextSource,
    start: usize,
    mut end: usize,
) -> usize {
    if end > start && source.byte_at(end - 1) == Some(b'\n') {
        end -= 1;
    }
    if end > start && source.byte_at(end - 1) == Some(b'\r') {
        end -= 1;
    }
    end
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use crate::document::Document;
    use crate::markdown::Target;
    use crate::selection::Selection;
    use crate::tabs::Tab;
    use crate::terminal::event::KeyCode;
    use crate::terminal::event::KeyModifiers;

    #[test]
    fn yaml_frontmatter_collapses_expands_highlights_and_stays_at_document_start() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let text = "---\ntitle: Hello\ntags: [rust]\n---\n\n# Heading\n\nBody\n";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("post.md".into(), Document::new(text.into()))],
            false,
        );
        let view = crate::layout::View {
            width: 40,
            height: 10,
            kitty: false,
            explicit_width: false,
            prose: crate::layout::ProseMode::FullWidth,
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
            let mut buf = crate::render::Screen::new(40, 10);
            let bar = crate::render::TabBar::default();
            let status = editor.status();
            crate::render::body(
                &mut buf,
                &page,
                0,
                9,
                &crate::render::Footer::Status(&status),
                &bar,
            );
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

        // YAML and TOML keys/values inside frontmatter receive syntax
        // highlighting.
        for (fm_src, needle) in [
            (text, "title"),
            ("+++\ntitle = \"Hello\"\n+++\n\nBody\n", "\"Hello\""),
        ] {
            let md = crate::markdown::parse(fm_src, &mut Default::default()).formats(
                fm_src,
                0..fm_src.len(),
                0,
                None,
            );
            let pos = fm_src.find(needle).unwrap();
            assert!(
                md.formats[pos].foreground.explicit().is_some(),
                "{fm_src:?}"
            );
        }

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

    #[test]
    fn mid_document_horizontal_rules_do_not_form_yaml_frontmatter() {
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
        use crate::markdown::BlockContext;
        use crate::markdown::ImageKind;
        use crate::markdown::SyntaxCache;
        use crate::markdown::anchor;
        use crate::style::AnsiColor;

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

        let tree = md_syntax::DocumentTree::from_str(doc, crate::markdown::md_syntax_options());
        assert_eq!(anchor(&tree, "formula-x2"), Some(0));

        let inside_display = doc.find("\\sum").unwrap();
        assert_eq!(
            crate::editing::block_context_at(&tree, inside_display),
            BlockContext::Suppressed
        );

        let inline_range = md.images[0].range.clone();
        assert!(md.formats[inline_range.start].is_hidden());
        assert!(md.formats[inline_range.end - 1].is_hidden());
        assert_eq!(
            md.formats[inline_range.start + 1].foreground.explicit(),
            Some(AnsiColor::Cyan.into())
        );

        let revealed = index.formats(doc, 0..doc.len(), inline_range.start + 2, None);
        assert!(!revealed.formats[inline_range.start].is_hidden());
        assert!(!revealed.formats[inline_range.end - 1].is_hidden());
        assert_eq!(
            revealed.formats[inline_range.start].foreground.explicit(),
            Some(AnsiColor::Cyan.into())
        );

        let match_revealed = index.formats(
            doc,
            0..doc.len(),
            usize::MAX,
            Some(&(inline_range.start + 1..inline_range.start + 2)),
        );
        assert!(!match_revealed.formats[inline_range.start].is_hidden());
        assert!(!match_revealed.formats[inline_range.end - 1].is_hidden());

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
        let tree_of =
            |s: &str| md_syntax::DocumentTree::from_str(s, crate::markdown::md_syntax_options());
        let code_all = apply(
            "$x$ rest",
            sel_all("$x$ rest"),
            crate::editing::toggle_code("$x$ rest", &tree_of("$x$ rest"), sel_all("$x$ rest")),
        );
        assert_eq!(code_all, "`$x$ rest`");

        let bold_math = apply(
            "$a * b$",
            sel_all("$a * b$"),
            crate::editing::toggle_inline("$a * b$", &tree_of("$a * b$"), sel_all("$a * b$"), "**"),
        );
        assert_eq!(bold_math, "**$a * b$**");

        let code_math = apply(
            "$x$",
            sel_all("$x$"),
            crate::editing::toggle_code("$x$", &tree_of("$x$"), sel_all("$x$")),
        );
        assert_eq!(code_math, "`$x$`");

        let link_math = apply(
            "$a[0]$",
            sel_all("$a[0]$"),
            crate::editing::insert_link("$a[0]$", &tree_of("$a[0]$"), sel_all("$a[0]$")),
        );
        assert_eq!(link_math, "[$a[0]$](url)");

        let partial_sel = Selection {
            anchor: 1,
            cursor: 2,
            drag_reveal: None,
        };
        let partial_bold = apply(
            "$x + y$",
            partial_sel,
            crate::editing::toggle_inline("$x + y$", &tree_of("$x + y$"), partial_sel, "**"),
        );
        assert_eq!(partial_bold, "$x + y$");

        // Closing HTML comment delimiters inside heading attributes end
        // cross-block HTML suppression for subsequent blocks.
        let html_attr_close = "<div>\n<!--\n\n# Title {title=\"-->\"}\n\n![show](ok.png)";
        let idx = crate::markdown::parse(html_attr_close, &mut SyntaxCache::default());
        assert_eq!(
            idx.images.len(),
            1,
            "image after comment closed in heading attribute should be visible"
        );
        let empty_heading_close = "<div>\n<!--\n\n# {title=\"-->\"}\n\n![show](ok.png)";
        let idx = crate::markdown::parse(empty_heading_close, &mut SyntaxCache::default());
        assert_eq!(
            idx.images.len(),
            1,
            "image after comment closed in empty heading attribute should be visible"
        );

        // Superscript and subscript delimiters stay visible in image alt text,
        // matching ordinary inline text in terminal cells.
        let script_alt = "![2^10^ and H~2~O and x^*a*^](plot.png)";
        let idx = crate::markdown::parse(script_alt, &mut SyntaxCache::default());
        assert_eq!(idx.images.len(), 1);
        assert_eq!(idx.images[0].file_src(), "plot.png");
        assert_eq!(idx.images[0].file_alt(), "2^10^ and H~2~O and x^a^");
    }

    #[test]
    fn html_anchor_wrapping_img_exposes_link_target_in_inline_and_block_html() {
        use crate::terminal::event::Event;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let mut cache = crate::markdown::SyntaxCache::default();
        let mut store = crate::images::ImageStore::synchronous();

        // 1. Inline HTML `<a href="#title"><img src="pic.png"></a>`.
        let inline_doc = "Click <a href=\"#title\"><img src=\"pic.png\"></a> here\n\n# Title";
        let title_offset = inline_doc.find("# Title").unwrap();
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                std::path::PathBuf::from("note.md"),
                Document::new(inline_doc.into()),
            )],
            false,
        );
        editor.images = crate::images::ImageStore::synchronous();
        editor.tabs[0].selection = Selection::at(0);
        let now = Instant::now();
        let img_col = "Click ".len() as u16;
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            editor.send(
                Event::Mouse(MouseEvent {
                    kind,
                    column: img_col,
                    row: 0,
                    modifiers: KeyModifiers::CONTROL,
                }),
                80,
                10,
                now,
            );
        }
        assert_eq!(editor.tabs[0].selection, Selection::at(title_offset));

        // 2. Block HTML `<div>\n<a href="#title">\n<img
        //    src="pic.png">\n</a>\n</div>`.
        let block_doc =
            "<div>\n<a href=\"#title\">\n<img src=\"pic.png\">\n</a>\n</div>\n\n# Title";
        let mut ctx = crate::layout::ImageContext {
            store: &mut store,
            base_dir: None,
            cell: crate::images::CellSize::default(),
            revealed_inline: None,
            stable_preview: None,
            kitty_graphics: true,
            theme: crate::terminal::TerminalTheme::Dark,
        };
        let page = crate::layout::layout_with_images(
            block_doc,
            Selection::at(block_doc.len()),
            crate::find::Highlights::default(),
            80,
            15,
            false,
            &mut cache,
            Some(&mut ctx),
        );
        let img_row = page
            .rows
            .iter()
            .position(|r| r.block_image.is_some())
            .expect("block image row");
        let hit = page.hit(1, img_row as u16, 0, 15).expect("hit block image");
        assert_eq!(page.link(1, hit), Some(&Target::Url("#title".into())));
    }

    #[test]
    fn incremental_html_suppression_links_source_order_and_trailing_cr_image() {
        use crop::Rope;

        use crate::markdown::Preview;
        use crate::markdown::SyntaxCache;
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let mut cache = SyntaxCache::default();

        // Incremental edit inserting an unclosed `<script>` hides later images.
        let mut document = Document::new("Intro\n\n<img src=\"photo.png\">\n\nTail".into());
        let before = document.preview(&mut cache);
        let before_src = document.source().to_owned();
        let before_md = before.window(0..before_src.len()).formats(
            &before_src,
            0..before_src.len(),
            usize::MAX,
            None,
        );
        assert_eq!(before_md.images.len(), 1);

        document.replace(Selection::at(5), 5..5, " <script>", None);
        let after = document.preview(&mut cache);
        let after_src = document.source().to_owned();
        let after_md = after.window(0..after_src.len()).formats(
            &after_src,
            0..after_src.len(),
            usize::MAX,
            None,
        );
        assert!(after_md.images.is_empty());

        // Incrementally closing `<a href="#title">` removes the inherited link.
        let mut linked_doc =
            Document::new("<a href=\"#title\">\n\n<img src=\"photo.png\">\n\nTail".into());
        let linked_before = linked_doc.preview(&mut cache);
        let linked_before_src = linked_doc.source().to_owned();
        let linked_before_md = linked_before.window(0..linked_before_src.len()).formats(
            &linked_before_src,
            0..linked_before_src.len(),
            usize::MAX,
            None,
        );
        assert_eq!(linked_before_md.images.len(), 1);
        assert_eq!(linked_before_md.links.len(), 1);
        assert_eq!(
            linked_before_md.links[0].target,
            Target::Url("#title".into())
        );

        let open_end = "<a href=\"#title\">".len();
        linked_doc.replace(Selection::at(open_end), open_end..open_end, "</a>", None);
        let closed = linked_doc.preview(&mut cache);
        let closed_src = linked_doc.source().to_owned();
        let closed_md = closed.window(0..closed_src.len()).formats(
            &closed_src,
            0..closed_src.len(),
            usize::MAX,
            None,
        );
        assert_eq!(closed_md.images.len(), 1);
        assert!(closed_md.links.is_empty());

        // Shared Arc<str> targets and source-ordered windowing across HTML and
        // Markdown images.
        let mut source = String::from("<div>\n<img src=\"first.png\" alt=\"First\">\n");
        for i in 0..120 {
            source.push_str(&format!("<p>filler line {i}</p>\n"));
        }
        source.push_str(
            "<a href=\"https://example.com/shared-target\">\n<img src=\"second.png\" \
             alt=\"Second\">\n<img src=\"third.png\" alt=\"Third\">\n</a>\n</div>\n",
        );
        let doc_shared = Document::new(source.clone());
        let preview = doc_shared.preview(&mut cache);
        let top_end = source.find("<p>filler line 0").unwrap();
        let top_md = preview
            .window(0..top_end)
            .formats(&source, 0..top_end, usize::MAX, None);
        assert_eq!(top_md.images.len(), 1);
        assert_eq!(top_md.images[0].file_src(), "first.png");
        let full_md =
            preview
                .window(0..source.len())
                .formats(&source, 0..source.len(), usize::MAX, None);
        assert_eq!(full_md.images.len(), 3);
        assert_eq!(full_md.links.len(), 2);
        match (&full_md.links[0].target, &full_md.links[1].target) {
            (Target::Url(first), Target::Url(second)) => {
                assert_eq!(first.as_ref(), "https://example.com/shared-target");
                assert!(std::sync::Arc::ptr_eq(first, second));
            }
            other => panic!("expected shared URL targets, got {other:?}"),
        }

        // Single-line `<a href="..."><img><img></a>` emits one anchor link
        // covering both inline images without duplicate per-image links.
        let inline_imgs =
            "<a href=\"https://example.com/inline\"><img src=\"a.png\"><img src=\"b.png\"></a>";
        let inline_md = Document::new(inline_imgs.into())
            .preview(&mut cache)
            .window(0..inline_imgs.len())
            .formats(inline_imgs, 0..inline_imgs.len(), usize::MAX, None);
        assert_eq!(inline_md.images.len(), 2);
        assert_eq!(inline_md.links.len(), 1);
        assert_eq!(
            inline_md.links[0].target,
            Target::Url("https://example.com/inline".into())
        );

        // Cross-block CDATA updates incrementally in place on trailing edits.
        let cdata_src =
            "<svg>\n<![CDATA[\n\n<img src='hide.png'>\n\n]]>\n</svg>\n\n![other](second.png)";
        let mut cdata_preview = Preview::new(cdata_src, &mut cache);
        let cdata_before = Rope::from(cdata_src);
        let edit_pos = cdata_src.find("second.png").unwrap();
        let mut cdata_after = cdata_before.clone();
        cdata_after.replace(edit_pos..edit_pos + "second.png".len(), "third.png");
        assert!(cdata_preview.update(
            &cdata_before,
            &cdata_after,
            edit_pos..edit_pos + "second.png".len(),
            "third.png".len(),
        ));
        let cdata_updated = cdata_after.to_string();
        let cdata_md = cdata_preview.window(0..cdata_updated.len()).formats(
            &cdata_updated,
            0..cdata_updated.len(),
            usize::MAX,
            None,
        );
        assert_eq!(
            cdata_md
                .images
                .iter()
                .map(|i| i.file_src())
                .collect::<Vec<_>>(),
            vec!["third.png"]
        );

        // Trailing lone `\r` at EOF keeps Ctrl-End / Home caret on the image
        // row.
        let dir = tempfile::tempdir().unwrap();
        image::RgbaImage::from_pixel(40, 20, image::Rgba([20, 120, 200, 255]))
            .save(dir.path().join("photo.png"))
            .unwrap();
        let cr_source = "first\n![x](photo.png)\r";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                dir.path().join("note.md"),
                Document::new(cr_source.into()),
            )],
            true,
        );
        editor.images = crate::images::ImageStore::synchronous();
        let now = Instant::now();
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL)),
            80,
            10,
            now,
        );
        assert_eq!(editor.tabs[0].selection.cursor, cr_source.len());
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE)),
            80,
            10,
            now,
        );
        assert_eq!(editor.tabs[0].selection.cursor, "first\n".len());
    }
}
