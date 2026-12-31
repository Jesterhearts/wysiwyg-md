use std::cmp::Reverse;
use std::ops::Range;
use std::sync::Arc;

use md_syntax::CodeBlockKind;
use md_syntax::DocumentTree;
use md_syntax::FrontmatterKind;
use md_syntax::FrontmatterSpan;
use md_syntax::HeadingStyle;
use md_syntax::InlineList;
use md_syntax::InlineNode;
use md_syntax::InlineNodeKind;
use md_syntax::LinkKind;
use md_syntax::ListKind;
use md_syntax::SyntaxKind;
use md_syntax::SyntaxNode;
use md_syntax::TextRange;
use md_syntax::TextSource;
use md_syntax::html::HtmlDocument;
use md_syntax::html::HtmlImage;
use unicode_segmentation::UnicodeSegmentation;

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
#[cfg(test)]
use super::md_syntax_options;
use super::syntax;
use crate::style::Effects;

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
pub(crate) fn parse(
    text: &str,
    cache: &mut SyntaxCache,
) -> Index {
    let tree = DocumentTree::from_str(text, md_syntax_options());
    build_viewport_index(&tree, 0..text.len(), Some(cache))
}

/// Builds ephemeral viewport styling spans directly by walking
/// `tree.containers_overlapping(viewport)` and `tree.html_in_range(viewport)`
/// without cloning AST subtrees or maintaining full-document caches.
pub(super) fn build_viewport_index(
    tree: &DocumentTree,
    viewport: Range<usize>,
    cache: Option<&SyntaxCache>,
) -> Index {
    let doc_len = tree.doc_len();
    let start = viewport.start.min(doc_len);
    let end = viewport.end.min(doc_len);
    if start >= end {
        return Index::default();
    }
    let clamped = start..end;
    let clip_range = TextRange::new(start, end);
    let source = tree.source().as_ref();
    let html_doc = tree.html_in_range(clip_range);

    enum Action {
        Enter(SyntaxNode),
        EnterItem {
            item: SyntaxNode,
            bullet_depth: Option<u8>,
            number: Option<u64>,
        },
        ExitHeading,
        ExitTable,
        ExitBulletList,
    }

    let mut result = Index::default();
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

    let mut stack: Vec<Action> = tree
        .containers_overlapping(clip_range)
        .into_iter()
        .rev()
        .map(Action::Enter)
        .collect();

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
                if let Some(info) = item.list_item_info() {
                    if let Some(d) = b_depth {
                        let mr = info.marker.start()..info.marker.end();
                        if clip_overlaps(&clamped, &mr) {
                            result.push(mr, Style::Bullet(d));
                        }
                    } else if let Some(num) = number {
                        let digits = info.marker.start()..info.marker.end().saturating_sub(1);
                        if !digits.is_empty() && clip_overlaps(&clamped, &digits) {
                            result.push(digits, Style::Number(num));
                        }
                    }
                    if let Some(task) = info.task {
                        let tr = task.range.start()..task.range.end();
                        if clip_overlaps(&clamped, &tr) {
                            result.push(tr, Style::Task(task.state));
                        }
                    }
                }
                for child in item.children_overlapping(clip_range).into_iter().rev() {
                    stack.push(Action::Enter(child));
                }
            }
            Action::Enter(node) => {
                let nr = node.range();
                let br = nr.start()..nr.end();
                match node.kind() {
                    SyntaxKind::Frontmatter => {
                        let fm = node.as_frontmatter().expect("frontmatter node");
                        result.no_image(0..fm.full_range.end());
                        if let Some(cache) = cache {
                            let lang = match fm.kind {
                                FrontmatterKind::Yaml => "yaml",
                                FrontmatterKind::Toml => "toml",
                            };
                            syntax::highlight_raw_slice(
                                node.id(),
                                lang,
                                source,
                                fm.body.start()..fm.body.end(),
                                Some(&clamped),
                                &mut result,
                                cache,
                            );
                        }
                    }
                    SyntaxKind::CodeBlock => {
                        let trimmed_end = strip_trailing_line_end(source, br.start, br.end);
                        let line_start = line_start_source(source, br.start);
                        result.code_blocks.push(line_start..trimmed_end);
                        result.no_image(br.clone());
                        if let Some(CodeBlockKind::Fenced { info, .. }) = node.code_block_kind()
                            && let Some(cache) = cache
                            && let Some(lines) = node.code_lines()
                        {
                            syntax::highlight_code_lines(
                                node.id(),
                                &info,
                                source,
                                br,
                                &lines,
                                Some(&clamped),
                                &mut result,
                                cache,
                            );
                        }
                    }
                    SyntaxKind::HtmlBlock => {
                        if let Some(lines) = node.html_lines_in_range(clip_range) {
                            content_lines.extend(lines.into_iter().map(|l| l.range));
                        }
                    }
                    SyntaxKind::Table => {
                        table_depth += 1;
                        result.no_image(br.clone());
                        if let Some(table_range) = clean_top_level_table_range_node(source, &node) {
                            result.tables.push(table_range);
                        }
                        stack.push(Action::ExitTable);
                        for row in node.children_overlapping(clip_range) {
                            if let Some(cells) = row.table_cells() {
                                for (cell_idx, cell) in cells.iter().enumerate() {
                                    if cell.range.end() > clamped.start
                                        && cell.range.start() < clamped.end
                                        && let Some(inlines) = row.table_cell_inlines(cell_idx)
                                    {
                                        visit_inlines(
                                            tree,
                                            &inlines,
                                            &clamped,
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
                        }
                    }
                    SyntaxKind::Heading => {
                        let info = node.heading_info().expect("heading node");
                        heading_depth += 1;
                        result.no_image(br.clone());
                        match info.style {
                            HeadingStyle::Atx => {
                                if let Some(open) = info.atx_opening_range()
                                    && open.len() > info.marker.len()
                                {
                                    let close = if info.closing_marker.is_some()
                                        || info.attributes.is_some()
                                    {
                                        let cs = info.content.end().min(br.end);
                                        (cs < br.end).then_some((cs, br.end))
                                    } else {
                                        None
                                    };
                                    result.push(
                                        br.clone(),
                                        Style::Heading {
                                            level: info.level.as_usize(),
                                            open_end: open.end(),
                                            close,
                                        },
                                    );
                                }
                            }
                            HeadingStyle::Setext => {
                                if info.line_count > 0
                                    && let Some(clean) = clean_setext_heading(source, &info)
                                {
                                    result.push(
                                        clean.first_line_start..clean.underline_end,
                                        Style::SetextHeading {
                                            level: info.level.as_usize(),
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
                        if let Some(lines) = node.text_lines_in_range(clip_range) {
                            content_lines.extend(lines.into_iter().map(|l| l.range));
                        }
                        if let Some(inlines) = node.inlines() {
                            visit_inlines(
                                tree,
                                &inlines,
                                &clamped,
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
                    SyntaxKind::Paragraph => {
                        if let Some(lines) = node.text_lines_in_range(clip_range) {
                            content_lines.extend(lines.into_iter().map(|l| l.range));
                        }
                        if let Some(inlines) = node.inlines() {
                            visit_inlines(
                                tree,
                                &inlines,
                                &clamped,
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
                    SyntaxKind::BlockQuote => {
                        let alert = node.blockquote_alert();
                        let callout = alert.map(|a| Callout::from_alert(a.kind));
                        if let Some(markers) = node.blockquote_marker_ranges_in_range(clip_range) {
                            for m in markers {
                                result.push(m.start()..m.end(), Style::QuoteBar(callout));
                            }
                        }
                        if let (Some(a), Some(c)) = (alert, callout) {
                            let ar = a.marker.start()..a.marker.end();
                            if clip_overlaps(&clamped, &ar) {
                                result.push(ar, Style::AlertTag(c));
                            }
                        }
                        for child in node.children_overlapping(clip_range).into_iter().rev() {
                            stack.push(Action::Enter(child));
                        }
                    }
                    SyntaxKind::List => {
                        let info = node.list_info().expect("list node");
                        let (is_bullet, start_num) = match info.kind {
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
                        for item in node.children_overlapping(clip_range).into_iter().rev() {
                            let idx = item.index_in_parent().unwrap_or(0);
                            stack.push(Action::EnterItem {
                                item,
                                bullet_depth: item_b_depth,
                                number: (!is_bullet)
                                    .then_some(start_num.saturating_add(idx as u64)),
                            });
                        }
                    }
                    SyntaxKind::FootnoteDefinition => {
                        if let Some(info) = node.footnote_def_info() {
                            let mr = info.marker_range.start()..info.marker_range.end();
                            if clip_overlaps(&clamped, &mr) {
                                result.link(IndexLink::new(
                                    mr,
                                    None,
                                    Target::Reference(info.label.to_string()),
                                ));
                            }
                        }
                        for child in node.children_overlapping(clip_range).into_iter().rev() {
                            stack.push(Action::Enter(child));
                        }
                    }
                    SyntaxKind::ThematicBreak => {
                        result.push(br, Style::Rule);
                    }
                    SyntaxKind::LinkDefinition
                    | SyntaxKind::Document
                    | SyntaxKind::ListItem
                    | SyntaxKind::TableRow => {}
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
        tree,
        source,
        &html_doc,
        &content_lines,
        &mut script_candidates,
        &mut result,
    );
    emit_script_candidates(
        tree,
        source,
        &clamped,
        &content_lines,
        script_candidates,
        &mut result,
    );

    result.sort_spans();
    let mut details = Vec::with_capacity(html_doc.details.len() + 1);
    if let Some(fm) = tree.frontmatter()
        && fm.range.end() > clamped.start
        && fm.range.start() < clamped.end
    {
        details.push(frontmatter_details_block(fm));
    }
    details.extend(html_doc.details.into_iter().map(DetailsBlock::from));
    result.details = details;
    result.set_no_spell_from_spellable_in_range(clamped, spellable);
    result
}

#[derive(Clone, Copy)]
pub(super) struct ScriptCandidate {
    pub(super) range: TextRange,
    pub(super) open: TextRange,
    pub(super) close: TextRange,
    pub(super) kind: Script,
    pub(super) is_multiline: bool,
    pub(super) tags_have_line_break: bool,
    pub(super) contains_image: bool,
}

#[allow(clippy::too_many_arguments)]
fn visit_inlines(
    tree: &DocumentTree,
    inlines: &InlineList,
    viewport: &Range<usize>,
    heading_depth: usize,
    table_depth: usize,
    html_doc: &HtmlDocument,
    html_img_cursor: &mut usize,
    spellable: &mut Vec<Range<usize>>,
    script_candidates: &mut Vec<ScriptCandidate>,
    result: &mut Index,
) {
    let source = tree.source().as_ref();
    let total = inlines.len();
    if total == 0 {
        return;
    }
    // Binary-search top-level inlines so giant paragraphs only visit inlines
    // overlapping the visible viewport.
    let mut lo = 0usize;
    let mut hi = total;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if inlines.get(mid).expect("in bounds").range().end() <= viewport.start {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    let mut end_idx = lo;
    while end_idx < total && inlines.get(end_idx).expect("in bounds").range().start() < viewport.end
    {
        end_idx += 1;
    }
    if lo >= end_idx {
        return;
    }

    enum Step {
        Enter(InlineNode),
        ExitAutolink,
        ExitImage,
        AppendAlt(&'static str),
    }

    let mut image_stack: Vec<usize> = Vec::new();
    let mut autolink_depth = 0usize;
    let mut stack: Vec<Step> = (lo..end_idx)
        .rev()
        .map(|i| Step::Enter(inlines.get(i).expect("in bounds")))
        .collect();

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
                let inl_range = inl.range();
                let r = inl_range.start()..inl_range.end();
                let push_all_children = |node: &InlineNode, stack: &mut Vec<Step>| {
                    for c_idx in (0..node.child_count()).rev() {
                        stack.push(Step::Enter(node.child(c_idx).expect("child in bounds")));
                    }
                };
                let push_visible_children = |node: &InlineNode, stack: &mut Vec<Step>| {
                    push_overlapping_inline_children(node, viewport, |child| {
                        stack.push(Step::Enter(child));
                    });
                };

                if !image_stack.is_empty() {
                    let has_active_caption = image_stack.iter().any(|&idx| idx != usize::MAX);
                    let push_img_children = |node: &InlineNode, stack: &mut Vec<Step>| {
                        if has_active_caption {
                            push_all_children(node, stack);
                        } else {
                            push_visible_children(node, stack);
                        }
                    };
                    match inl.kind() {
                        InlineNodeKind::Text => {
                            push_unsuppressed_spellable(r, &html_doc.suppressed_spell, spellable);
                            if has_active_caption {
                                append_image_alt(
                                    &image_stack,
                                    result,
                                    &source.slice_range(inl_range),
                                );
                            }
                        }
                        InlineNodeKind::Escape { ch } => {
                            push_unsuppressed_spellable(r, &html_doc.suppressed_spell, spellable);
                            if has_active_caption {
                                let mut buf = [0u8; 4];
                                append_image_alt(&image_stack, result, ch.encode_utf8(&mut buf));
                            }
                        }
                        InlineNodeKind::Entity { decoded } => {
                            push_unsuppressed_spellable(r, &html_doc.suppressed_spell, spellable);
                            if has_active_caption {
                                append_image_alt(&image_stack, result, decoded);
                            }
                        }
                        InlineNodeKind::CodeSpan { value, .. } => {
                            if has_active_caption {
                                append_image_alt(&image_stack, result, value);
                            }
                        }
                        InlineNodeKind::InlineMath { latex }
                        | InlineNodeKind::DisplayMath { latex } => {
                            if has_active_caption {
                                append_image_alt(&image_stack, result, latex);
                            }
                        }
                        InlineNodeKind::SoftBreak | InlineNodeKind::HardBreak { .. } => {
                            if has_active_caption {
                                append_image_alt(&image_stack, result, " ");
                            }
                        }
                        InlineNodeKind::Superscript => {
                            // Keep `^` delimiters in image captions because
                            // terminal cells cannot render raised text.
                            if has_active_caption {
                                append_image_alt(&image_stack, result, "^");
                                stack.push(Step::AppendAlt("^"));
                            }
                            push_img_children(&inl, &mut stack);
                        }
                        InlineNodeKind::Subscript => {
                            // Keep `~` delimiters in image captions because
                            // terminal cells cannot render lowered text.
                            if has_active_caption {
                                append_image_alt(&image_stack, result, "~");
                                stack.push(Step::AppendAlt("~"));
                            }
                            push_img_children(&inl, &mut stack);
                        }
                        InlineNodeKind::Emphasis { .. }
                        | InlineNodeKind::Strong { .. }
                        | InlineNodeKind::Strikethrough { .. }
                        | InlineNodeKind::Insert
                        | InlineNodeKind::Highlight
                        | InlineNodeKind::Link { .. } => {
                            push_img_children(&inl, &mut stack);
                        }
                        InlineNodeKind::Image { .. } => {
                            image_stack.push(usize::MAX);
                            stack.push(Step::ExitImage);
                            push_img_children(&inl, &mut stack);
                        }
                        InlineNodeKind::FootnoteReference { .. } | InlineNodeKind::InlineHtml => {}
                    }
                    continue;
                }

                match inl.kind() {
                    InlineNodeKind::Text => {
                        if autolink_depth == 0 {
                            push_unsuppressed_spellable(r, &html_doc.suppressed_spell, spellable);
                        }
                    }
                    InlineNodeKind::Escape { ch } => {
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
                    InlineNodeKind::Entity { decoded } => {
                        if autolink_depth == 0 {
                            push_unsuppressed_spellable(
                                r.clone(),
                                &html_doc.suppressed_spell,
                                spellable,
                            );
                        }
                        if !tree.is_html_image_suppressed(r.start)
                            && let Some(text) = renderable_entity(source, inl_range, decoded)
                        {
                            result.push(r, Style::Entity(text));
                        }
                    }
                    InlineNodeKind::HardBreak { backslash } => {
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
                    InlineNodeKind::SoftBreak | InlineNodeKind::InlineHtml => {}
                    InlineNodeKind::Emphasis { .. } => {
                        push_delimited_style(&inl, Effects::ITALIC, result);
                        push_visible_children(&inl, &mut stack);
                    }
                    InlineNodeKind::Strong { .. } => {
                        push_delimited_style(&inl, Effects::BOLD, result);
                        push_visible_children(&inl, &mut stack);
                    }
                    InlineNodeKind::Strikethrough { .. } => {
                        push_delimited_style(&inl, Effects::STRIKETHROUGH, result);
                        push_visible_children(&inl, &mut stack);
                    }
                    InlineNodeKind::Insert => {
                        push_delimited_style(&inl, Effects::UNDERLINE, result);
                        push_visible_children(&inl, &mut stack);
                    }
                    InlineNodeKind::Highlight => {
                        push_delimited_style(&inl, Effects::INVERT, result);
                        push_visible_children(&inl, &mut stack);
                    }
                    InlineNodeKind::Superscript => {
                        if let Some((open, close)) = inl.delimiter_ranges() {
                            let inner = TextRange::new(open.end(), close.start());
                            script_candidates.push(ScriptCandidate {
                                range: inl_range,
                                open,
                                close,
                                kind: Script::Superscript,
                                is_multiline: inl.is_multiline(),
                                tags_have_line_break: false,
                                contains_image: inline_script_contains_rendered_image(
                                    tree,
                                    html_doc,
                                    viewport,
                                    &inl,
                                    inner,
                                    heading_depth,
                                    table_depth,
                                ),
                            });
                        }
                        push_visible_children(&inl, &mut stack);
                    }
                    InlineNodeKind::Subscript => {
                        if let Some((open, close)) = inl.delimiter_ranges() {
                            let inner = TextRange::new(open.end(), close.start());
                            script_candidates.push(ScriptCandidate {
                                range: inl_range,
                                open,
                                close,
                                kind: Script::Subscript,
                                is_multiline: inl.is_multiline(),
                                tags_have_line_break: false,
                                contains_image: inline_script_contains_rendered_image(
                                    tree,
                                    html_doc,
                                    viewport,
                                    &inl,
                                    inner,
                                    heading_depth,
                                    table_depth,
                                ),
                            });
                        }
                        push_visible_children(&inl, &mut stack);
                    }
                    InlineNodeKind::CodeSpan { ticks, .. } => {
                        if *ticks > 0 && r.len() >= 2 * *ticks {
                            result.push(
                                r,
                                Style::InlineCode {
                                    open: *ticks,
                                    close: *ticks,
                                },
                            );
                        }
                    }
                    InlineNodeKind::InlineMath { latex } => {
                        if !tree.is_html_image_suppressed(r.start) {
                            record_math(
                                latex.to_string(),
                                false,
                                inl_range,
                                heading_depth,
                                table_depth,
                                html_doc,
                                html_img_cursor,
                                result,
                            );
                        }
                    }
                    InlineNodeKind::DisplayMath { latex } => {
                        if !tree.is_html_image_suppressed(r.start) {
                            record_math(
                                latex.to_string(),
                                true,
                                inl_range,
                                heading_depth,
                                table_depth,
                                html_doc,
                                html_img_cursor,
                                result,
                            );
                        }
                    }
                    InlineNodeKind::Link {
                        kind, destination, ..
                    } => {
                        let clickable = !matches!(kind, LinkKind::ExtendedAutolink)
                            || (tree.html_link_wrap_at(r.start).is_none()
                                && !tree.is_html_image_suppressed(r.start)
                                && destination.split_once(':').is_some_and(|(scheme, _)| {
                                    scheme.eq_ignore_ascii_case("http")
                                        || scheme.eq_ignore_ascii_case("https")
                                        || scheme.eq_ignore_ascii_case("mailto")
                                }));
                        if clickable {
                            let label = inl
                                .link_label_range()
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
                        push_visible_children(&inl, &mut stack);
                    }
                    InlineNodeKind::Image { destination, .. } => {
                        let suppressed = heading_depth > 0
                            || table_depth > 0
                            || tree.is_html_image_suppressed(r.start);
                        if suppressed {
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
                        if suppressed {
                            push_visible_children(&inl, &mut stack);
                        } else {
                            push_all_children(&inl, &mut stack);
                        }
                    }
                    InlineNodeKind::FootnoteReference { label } => {
                        result.link(IndexLink::new(
                            r,
                            None,
                            Target::Definition(label.to_string()),
                        ));
                    }
                }
            }
        }
    }
}

/// Pushes child inlines of `node` whose byte ranges overlap `range` in reverse
/// source order (ready for a LIFO traversal stack) using binary search in
/// `O(log C + overlapping)`.
pub(super) fn push_overlapping_inline_children(
    node: &InlineNode,
    range: &Range<usize>,
    mut push: impl FnMut(InlineNode),
) {
    let count = node.child_count();
    if count == 0 {
        return;
    }
    let mut lo = 0usize;
    let mut hi = count;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if node.child(mid).expect("child in bounds").range().end() <= range.start {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    let mut end_idx = lo;
    while end_idx < count
        && node
            .child(end_idx)
            .expect("child in bounds")
            .range()
            .start()
            < range.end
    {
        end_idx += 1;
    }
    for c_idx in (lo..end_idx).rev() {
        push(node.child(c_idx).expect("child in bounds"));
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
    inl: &InlineNode,
    modifier: Effects,
    result: &mut Index,
) {
    if let Some((open, close)) = inl.delimiter_ranges() {
        let r = inl.range();
        result.push(
            r.start()..r.end(),
            Style::Inline {
                open: open.len(),
                close: close.len(),
                effects: modifier,
            },
        );
    }
}

fn inline_script_contains_rendered_image(
    tree: &DocumentTree,
    html_doc: &HtmlDocument,
    viewport: &Range<usize>,
    inl: &InlineNode,
    inner: TextRange,
    heading_depth: usize,
    table_depth: usize,
) -> bool {
    if heading_depth > 0 || table_depth > 0 || inner.is_empty() {
        return false;
    }
    let has_md = inl.has_image_or_math();
    let has_html = inl.has_inline_html();
    if !has_md && !has_html {
        return false;
    }
    if has_md && !tree.html_image_suppression_overlaps(inner) {
        return true;
    }
    if has_md {
        let mut stack = Vec::new();
        for i in (0..inl.child_count()).rev() {
            if let Some(child) = inl.child(i)
                && child.has_image_or_math()
            {
                stack.push(child);
            }
        }
        while let Some(node) = stack.pop() {
            let r = node.range();
            match node.kind() {
                InlineNodeKind::Image { .. } => {
                    if !tree.is_html_image_suppressed(r.start()) {
                        return true;
                    }
                }
                InlineNodeKind::InlineMath { latex } => {
                    if !tree.is_html_image_suppressed(r.start())
                        && !latex.trim().is_empty()
                        && r.len() > 2
                    {
                        return true;
                    }
                }
                InlineNodeKind::DisplayMath { latex } => {
                    if !tree.is_html_image_suppressed(r.start())
                        && !latex.trim().is_empty()
                        && r.len() > 4
                    {
                        return true;
                    }
                }
                InlineNodeKind::Emphasis { .. }
                | InlineNodeKind::Strong { .. }
                | InlineNodeKind::Strikethrough { .. }
                | InlineNodeKind::Superscript
                | InlineNodeKind::Subscript
                | InlineNodeKind::Insert
                | InlineNodeKind::Highlight
                | InlineNodeKind::Link { .. } => {
                    for i in (0..node.child_count()).rev() {
                        if let Some(child) = node.child(i)
                            && child.has_image_or_math()
                        {
                            stack.push(child);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    if !has_html {
        return false;
    }
    let idx = html_doc
        .images
        .partition_point(|img| img.range.end() <= inner.start());
    if html_doc
        .images
        .get(idx)
        .is_some_and(|img| img.range.start() < inner.end())
    {
        return true;
    }
    if inner.start() >= viewport.start && inner.end() <= viewport.end {
        return false;
    }
    tree.has_html_image_in(inner)
}

/// Resolves any offscreen script candidates (`end <= viewport.start`) that
/// overlap a cross-viewport script candidate so precedence (`active_end`)
/// across overlapping HTML `<sup>`/`<sub>` and Markdown `^`/`~` spans is
/// identical to full-document formatting.
fn collect_overlapping_prefix_scripts(
    tree: &DocumentTree,
    viewport: &Range<usize>,
    candidates: &mut Vec<ScriptCandidate>,
) {
    if !tree.has_html_syntax() {
        return;
    }
    let Some(initial_min) = candidates
        .iter()
        .filter(|c| {
            !(c.open.is_empty() && c.close.is_empty())
                && c.open.end() < c.close.start()
                && c.range.start() < viewport.start
        })
        .map(|c| c.range.start())
        .min()
    else {
        return;
    };

    let doc_len = tree.doc_len();
    let mut earliest = initial_min;
    loop {
        let mut next = earliest;
        if earliest < doc_len {
            let probe = TextRange::new(earliest, earliest + 1);
            let probe_html = tree.html_in_range(probe);
            for style in &probe_html.inline_styles {
                if matches!(
                    style.kind,
                    md_syntax::html::HtmlInlineKind::Superscript
                        | md_syntax::html::HtmlInlineKind::Subscript
                ) && style.open_tag.end() < style.close_tag.start()
                    && style.range.start() < next
                    && style.range.end() > earliest
                {
                    next = style.range.start();
                }
            }
            let leaf = tree.node_at_offset(earliest);
            if matches!(leaf.kind(), SyntaxKind::Paragraph | SyntaxKind::Heading)
                && let Some(inlines) = leaf.inlines()
                && let Some(hit) = inlines.inline_at_offset(earliest)
            {
                for anc in hit.ancestors() {
                    if matches!(
                        anc.kind(),
                        InlineNodeKind::Superscript | InlineNodeKind::Subscript
                    ) && let Some((open, close)) = anc.delimiter_ranges()
                        && open.end() < close.start()
                        && anc.range().start() < next
                        && anc.range().end() > earliest
                    {
                        next = anc.range().start();
                    }
                }
            }
        }
        if next == earliest {
            break;
        }
        earliest = next;
    }

    if earliest == initial_min {
        return;
    }

    let prefix_range = TextRange::new(earliest, viewport.start);
    let prefix_html = tree.html_in_range(prefix_range);
    for style in &prefix_html.inline_styles {
        if style.range.end() > viewport.start || style.open_tag.end() >= style.close_tag.start() {
            continue;
        }
        let kind = match style.kind {
            md_syntax::html::HtmlInlineKind::Superscript => Script::Superscript,
            md_syntax::html::HtmlInlineKind::Subscript => Script::Subscript,
            _ => continue,
        };
        candidates.push(ScriptCandidate {
            range: style.range,
            open: style.open_tag,
            close: style.close_tag,
            kind,
            is_multiline: style.inner_has_line_break,
            tags_have_line_break: style.tags_have_line_break,
            contains_image: style.inner_has_image_or_math,
        });
    }

    // Scripts never cross block boundaries, so every Markdown script in
    // `earliest..viewport.start` lives in the single leaf block at `earliest`.
    let leaf = tree.node_at_offset(earliest);
    let heading_depth = usize::from(leaf.kind() == SyntaxKind::Heading);
    if matches!(leaf.kind(), SyntaxKind::Paragraph | SyntaxKind::Heading)
        && let Some(inlines) = leaf.inlines()
    {
        let prefix_std = earliest..viewport.start;
        let total = inlines.len();
        let mut lo = 0usize;
        let mut hi = total;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if inlines.get(mid).expect("in bounds").range().end() <= earliest {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let mut end_idx = lo;
        while end_idx < total
            && inlines.get(end_idx).expect("in bounds").range().start() < viewport.start
        {
            end_idx += 1;
        }
        let mut stack: Vec<InlineNode> = (lo..end_idx)
            .rev()
            .map(|i| inlines.get(i).expect("in bounds"))
            .collect();
        while let Some(inl) = stack.pop() {
            if matches!(inl.kind(), InlineNodeKind::Image { .. }) {
                continue;
            }
            if matches!(
                inl.kind(),
                InlineNodeKind::Superscript | InlineNodeKind::Subscript
            ) && inl.range().end() <= viewport.start
                && let Some((open, close)) = inl.delimiter_ranges()
                && open.end() < close.start()
            {
                let inner = TextRange::new(open.end(), close.start());
                let kind = if matches!(inl.kind(), InlineNodeKind::Superscript) {
                    Script::Superscript
                } else {
                    Script::Subscript
                };
                candidates.push(ScriptCandidate {
                    range: inl.range(),
                    open,
                    close,
                    kind,
                    is_multiline: inl.is_multiline(),
                    tags_have_line_break: false,
                    contains_image: inline_script_contains_rendered_image(
                        tree,
                        &prefix_html,
                        &prefix_std,
                        &inl,
                        inner,
                        heading_depth,
                        0,
                    ),
                });
            }
            push_overlapping_inline_children(&inl, &prefix_std, |child| stack.push(child));
        }
    }
}

fn emit_script_candidates(
    tree: &DocumentTree,
    source: &dyn TextSource,
    viewport: &Range<usize>,
    content_lines: &[TextRange],
    mut candidates: Vec<ScriptCandidate>,
    result: &mut Index,
) {
    if candidates.is_empty() {
        return;
    }
    collect_overlapping_prefix_scripts(tree, viewport, &mut candidates);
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
        if cand.contains_image {
            // Reserve the outer span so nested scripts inside an image-bearing
            // script stay literal rather than rendering independently.
            active_end = cand.range.end();
            continue;
        }
        active_end = cand.range.end();
        if cand.range.end() <= viewport.start {
            continue;
        }
        let inner = TextRange::new(cand.open.end(), cand.close.start());
        let hide_delimiters = !cand.tags_have_line_break
            && is_standalone_delimiter(source, cand.open)
            && is_standalone_delimiter(source, cand.close);
        let range = cand.range.start()..cand.range.end();
        if !cand.is_multiline {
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
            for_each_content_segment(content_lines, inner.start()..inner.end(), true, |seg| {
                result.push(seg, Style::ScriptRun(cand.kind));
            });
        }
    }
}

/// Yields each non-empty subrange of `range` that lies inside a
/// container-stripped content line.
///
/// Single-line ranges (`!is_multiline`) are yielded directly so elements inside
/// blocks that do not populate `content_lines` (such as single-line table
/// cells) keep working without reading source bytes. Every multiline HTML
/// element, script, or image comes from an `HtmlBlock`, `Paragraph`, or
/// `Heading`, which all populate `content_lines`.
pub(super) fn for_each_content_segment(
    content_lines: &[TextRange],
    range: Range<usize>,
    is_multiline: bool,
    mut f: impl FnMut(Range<usize>),
) {
    if range.is_empty() {
        return;
    }
    if !is_multiline {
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
    clip: &Range<usize>,
    range: &Range<usize>,
) -> bool {
    range.end > clip.start && range.start < clip.end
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

#[allow(clippy::too_many_arguments)]
fn record_math(
    latex: String,
    display: bool,
    range: TextRange,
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
    result.push(r.clone(), Style::Math { display });
    if heading_depth == 0 && table_depth == 0 {
        flush_html_images_before(&html_doc.images, html_img_cursor, r.start, result);
        result.image(Image {
            range: r,
            kind: ImageKind::Math { latex, display },
        });
    }
}

pub(super) fn clean_top_level_table_range_node(
    source: &dyn TextSource,
    node: &SyntaxNode,
) -> Option<Range<usize>> {
    if node.kind() != SyntaxKind::Table || node.table_has_bare_cr() != Some(false) {
        return None;
    }
    let range = node.range();
    let start = line_start_source(source, range.start());
    if !(start..range.start()).all(|i| source.byte_at(i).is_some_and(|b| b.is_ascii_whitespace())) {
        return None;
    }
    let end = strip_trailing_line_end(source, range.start(), range.end());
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
    info: &md_syntax::HeadingInfo,
) -> Option<CleanSetext> {
    // Reject any bare `\r` (not followed by `\n`) inside the heading body so
    // Setext layout stays aligned with LF-delimited wrapper rows without
    // rescanning the body on each redraw.
    if info.has_bare_cr {
        return None;
    }
    let content = info.content;
    let marker = info.marker;
    let first_line_start = lf_line_start_strict(source, content.start())?;
    let underline_start = lf_line_start_strict(source, marker.start())?;
    if underline_start <= content.end() {
        return None;
    }
    let (underline_end, underline_full_end) = lf_line_end_strict(source, marker.end())?;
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
            let tree = tab.document.tree();
            let window = view.window_with_state(
                &tab.document.text,
                tree,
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
                tree,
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
        let _ = doc.tree();
        let edit_at = mid.find("middle").unwrap();
        doc.replace(Selection::at(edit_at), edit_at..edit_at, "x", None);
        assert!(crate::markdown::details_blocks(doc.tree()).is_empty());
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
        let _ = inc_doc.tree();
        let pos = inc_doc.source().find("x^2").unwrap();
        inc_doc.replace(Selection::at(pos), pos..pos + 3, "y^3", None);
        let src = inc_doc.source().to_owned();
        let updated_md = crate::markdown::viewport_markdown(
            inc_doc.tree(),
            &src,
            0..src.len(),
            usize::MAX,
            usize::MAX,
            None,
            false,
            Some(&cache),
            &crate::theme::DEFAULT_THEME,
        );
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
        use crate::markdown::SyntaxCache;
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let cache = SyntaxCache::default();
        let fmt_doc = |doc: &Document, range: std::ops::Range<usize>| {
            let src = doc.source();
            crate::markdown::viewport_markdown(
                doc.tree(),
                &src[range.clone()],
                range,
                usize::MAX,
                usize::MAX,
                None,
                false,
                Some(&cache),
                &crate::theme::DEFAULT_THEME,
            )
        };

        // Incremental edit inserting an unclosed `<script>` hides later images.
        let mut document = Document::new("Intro\n\n<img src=\"photo.png\">\n\nTail".into());
        let before_md = fmt_doc(&document, 0..document.text.byte_len());
        assert_eq!(before_md.images.len(), 1);

        document.replace(Selection::at(5), 5..5, " <script>", None);
        let after_md = fmt_doc(&document, 0..document.text.byte_len());
        assert!(after_md.images.is_empty());

        // Incrementally closing `<a href="#title">` removes the inherited link.
        let mut linked_doc =
            Document::new("<a href=\"#title\">\n\n<img src=\"photo.png\">\n\nTail".into());
        let linked_before_md = fmt_doc(&linked_doc, 0..linked_doc.text.byte_len());
        assert_eq!(linked_before_md.images.len(), 1);
        assert_eq!(linked_before_md.links.len(), 1);
        assert_eq!(
            linked_before_md.links[0].target,
            Target::Url("#title".into())
        );

        let open_end = "<a href=\"#title\">".len();
        linked_doc.replace(Selection::at(open_end), open_end..open_end, "</a>", None);
        let closed_md = fmt_doc(&linked_doc, 0..linked_doc.text.byte_len());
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
        let top_end = source.find("<p>filler line 0").unwrap();
        let top_md = fmt_doc(&doc_shared, 0..top_end);
        assert_eq!(top_md.images.len(), 1);
        assert_eq!(top_md.images[0].file_src(), "first.png");
        let full_md = fmt_doc(&doc_shared, 0..source.len());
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
        let inline_doc = Document::new(inline_imgs.into());
        let inline_md = fmt_doc(&inline_doc, 0..inline_imgs.len());
        assert_eq!(inline_md.images.len(), 2);
        assert_eq!(inline_md.links.len(), 1);
        assert_eq!(
            inline_md.links[0].target,
            Target::Url("https://example.com/inline".into())
        );

        // Cross-block CDATA updates incrementally in place on trailing edits.
        let cdata_src =
            "<svg>\n<![CDATA[\n\n<img src='hide.png'>\n\n]]>\n</svg>\n\n![other](second.png)";
        let mut cdata_doc = Document::new(cdata_src.into());
        let _ = cdata_doc.tree();
        let edit_pos = cdata_src.find("second.png").unwrap();
        cdata_doc.replace(
            Selection::at(edit_pos),
            edit_pos..edit_pos + "second.png".len(),
            "third.png",
            None,
        );
        let cdata_md = fmt_doc(&cdata_doc, 0..cdata_doc.text.byte_len());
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
