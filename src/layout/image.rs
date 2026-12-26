use std::ops::Range;
use std::path::Path;
use std::path::PathBuf;

use ratatui::buffer::CellWidth;
use ratatui::style::Color;
use ratatui::style::Modifier;
use unicode_segmentation::GraphemeCursor;
use unicode_segmentation::UnicodeSegmentation;

use super::BreakKind;
use super::Glyph;
use super::LineGlyph;
use super::PendingInlineImage;
use super::Row;
use super::View;
use super::has_match;
use super::overlaps_active;
use crate::images::CellSize;
use crate::images::DecodeKey;
use crate::images::FallbackKind;
use crate::images::ImageMode;
use crate::images::ImageStore;
use crate::images::OpenTarget;
use crate::images::PlannedDisplay;
use crate::images::ReadyImage;
use crate::images::ResolvedSource;
use crate::images::resolve_source;
use crate::images::sanitize_text;
use crate::markdown::Formats;
use crate::markdown::Image;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageLabelKind {
    Caption,
    Loading,
    Plain,
    Remote,
    Missing,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlockImageRow {
    Slice {
        image_id: Option<u32>,
        decode_key: Option<usize>,
        instance: usize,
        slice_row: u16,
        total_rows: u16,
        cols: u16,
        px_w: u32,
        px_h: u32,
        selected: bool,
        stale: bool,
    },
    Label {
        text: String,
        caption: String,
        min_width: u16,
        decode_key: Option<usize>,
        kind: ImageLabelKind,
        selected: bool,
        matched: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InlineImageSpan {
    pub x: u16,
    pub cols: u16,
    pub ready: Option<(u32, u32, u32)>,
    pub decode_key: Option<usize>,
    pub caption: String,
    pub label: Option<String>,
    pub kind: ImageLabelKind,
    pub offset: usize,
    pub selected: bool,
    pub matched: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageHit {
    pub range: Range<usize>,
    pub mode: ImageMode,
    pub open_target: Option<OpenTarget>,
    pub revealed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StableBlockPreview {
    pub line_start: usize,
    pub line_end: usize,
    pub source_src: String,
    pub cols: u16,
    pub rows: u16,
    pub image_id: Option<u32>,
    pub px_w: u32,
    pub px_h: u32,
    pub viewport: (u16, u16),
    pub cell: CellSize,
    pub kitty_graphics: bool,
    pub base_dir: Option<PathBuf>,
}

impl StableBlockPreview {
    pub(super) fn matches_display(
        &self,
        view: View,
        cell: CellSize,
        base_dir: Option<&Path>,
        kitty_graphics: bool,
    ) -> bool {
        self.viewport == (view.width, view.height)
            && self.cell == cell
            && self.kitty_graphics == kitty_graphics
            && self.base_dir.as_deref() == base_dir
    }
}

pub struct ImageContext<'a> {
    pub store: &'a mut ImageStore,
    pub base_dir: Option<&'a Path>,
    pub cell: CellSize,
    pub revealed_inline: Option<usize>,
    pub stable_preview: Option<&'a StableBlockPreview>,
    pub kitty_graphics: bool,
}

pub(super) struct PlannedBlockImage<'a> {
    pub(super) line_range: Range<usize>,
    pub(super) revealed: bool,
    pub(super) rows: Vec<Row<'a>>,
}

pub(super) struct PlannedInlineImage {
    pub(super) range: Range<usize>,
    pub(super) display: PlannedDisplay,
    pub(super) decode_key: Option<usize>,
    pub(super) selected: bool,
    pub(super) matched: bool,
}

pub(super) struct PlannedImages<'a> {
    pub(super) blocks: Vec<PlannedBlockImage<'a>>,
    pub(super) inlines: Vec<PlannedInlineImage>,
    pub(super) hits: Vec<ImageHit>,
    pub(super) decode_keys: Vec<DecodeKey>,
    pub(super) active_preview_key: Option<usize>,
    pub(super) active_block_preview: Option<StableBlockPreview>,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn plan_images<'a>(
    text: &str,
    window: &Range<usize>,
    images: &[Image],
    tables: &[Range<usize>],
    hidden_ranges: &[Range<usize>],
    formats: &Formats,
    reveal_cursor: usize,
    selected: &Range<usize>,
    matches: &[Range<usize>],
    active_match: Option<&Range<usize>>,
    view: View,
    limit: u16,
    mut ctx: Option<&mut ImageContext<'_>>,
) -> PlannedImages<'a> {
    if let Some(ctx) = ctx.as_deref_mut() {
        ctx.store.begin_frame();
    }
    let mut planned = PlannedImages {
        blocks: Vec::new(),
        inlines: Vec::new(),
        hits: Vec::new(),
        decode_keys: Vec::new(),
        active_preview_key: None,
        active_block_preview: None,
    };
    let mut instance_counter = 0usize;
    let mut last_inline_end = 0usize;
    for image in images {
        if image.range.start < window.start || image.range.end > window.end {
            continue;
        }
        if overlaps_any(&image.range, tables)
            || overlaps_any(&image.range, hidden_ranges)
            || formats[image.range.start].heading.is_some()
        {
            continue;
        }
        let is_selected = !selected.is_empty()
            && selected.start < image.range.end
            && image.range.start < selected.end;
        let is_matched = has_match(matches, image.range.clone());
        if let Some(line_range) = classify_block_image(text, window.start, image) {
            let revealed = (line_range.start..=line_range.end).contains(&reveal_cursor)
                || overlaps_active(active_match, line_range.start, line_range.end);
            let display = plan_image_display(image, ImageMode::Block, view, ctx.as_deref_mut());
            let open_target = planned_open_target(&display);
            planned.hits.push(ImageHit {
                range: image.range.clone(),
                mode: ImageMode::Block,
                open_target,
                revealed,
            });
            let mut rows = Vec::new();
            let ctx_cell = ctx.as_deref().map_or(CellSize::default(), |c| c.cell);
            let ctx_base_dir = ctx.as_deref().and_then(|c| c.base_dir);
            let ctx_kitty_graphics = ctx.as_deref().is_some_and(|c| c.kitty_graphics);
            let stable_match = revealed
                .then(|| {
                    ctx.as_deref()
                        .and_then(|c| c.stable_preview)
                        .filter(|s| {
                            s.line_start == line_range.start
                                && s.line_end == line_range.end
                                && s.matches_display(
                                    view,
                                    ctx_cell,
                                    ctx_base_dir,
                                    ctx_kitty_graphics,
                                )
                        })
                        .cloned()
                })
                .flatten();
            match display {
                PlannedDisplay::Ready(ready, key) => {
                    let key_idx = planned.decode_keys.len();
                    planned.decode_keys.push(key);
                    instance_counter += 1;
                    if revealed {
                        planned.active_preview_key = Some(key_idx);
                        planned.active_block_preview = Some(StableBlockPreview {
                            line_start: line_range.start,
                            line_end: line_range.end,
                            source_src: image.src.clone(),
                            cols: ready.cols,
                            rows: ready.rows,
                            image_id: Some(ready.id),
                            px_w: ready.px_w,
                            px_h: ready.px_h,
                            viewport: (view.width, view.height),
                            cell: ctx_cell,
                            kitty_graphics: ctx_kitty_graphics,
                            base_dir: ctx_base_dir.map(Path::to_path_buf),
                        });
                    }
                    push_ready_block_rows(
                        &mut rows,
                        &ready,
                        Some(key_idx),
                        instance_counter,
                        image.range.start,
                        line_range.end,
                        limit,
                        is_selected,
                        is_matched,
                        revealed,
                        false,
                        None,
                    );
                }
                PlannedDisplay::Pending {
                    key,
                    cols,
                    rows: total_rows,
                    caption,
                    ..
                } => {
                    let key_idx = planned.decode_keys.len();
                    planned.decode_keys.push(key);
                    instance_counter += 1;
                    if revealed
                        && let Some(stable) = stable_match.filter(|s| s.source_src != image.src)
                    {
                        // Keep the previous working preview's geometry (and
                        // cached image slices when available) intact while a
                        // replacement path decodes so editing to a differently
                        // sized or corrupt image never shrinks or jumps.
                        planned.active_block_preview = Some(stable.clone());
                        let keep_id = stable.image_id.and_then(|id| {
                            ctx.as_deref()
                                .and_then(|c| c.store.image_data(id).map(|_| id))
                        });
                        push_retained_preview_rows(
                            &mut rows,
                            &stable,
                            keep_id,
                            &format!("Loading {caption}..."),
                            &caption,
                            ImageLabelKind::Loading,
                            Some(key_idx),
                            instance_counter,
                            image.range.start,
                            line_range.end,
                            limit,
                            is_selected,
                            is_matched,
                        );
                    } else {
                        if revealed {
                            planned.active_preview_key = Some(key_idx);
                            planned.active_block_preview = Some(StableBlockPreview {
                                line_start: line_range.start,
                                line_end: line_range.end,
                                source_src: image.src.clone(),
                                cols,
                                rows: total_rows,
                                image_id: None,
                                px_w: 0,
                                px_h: 0,
                                viewport: (view.width, view.height),
                                cell: ctx_cell,
                                kitty_graphics: ctx_kitty_graphics,
                                base_dir: ctx_base_dir.map(Path::to_path_buf),
                            });
                        }
                        push_loading_block_rows(
                            &mut rows,
                            cols,
                            total_rows,
                            &format!("Loading {caption}..."),
                            &caption,
                            ImageLabelKind::Loading,
                            Some(key_idx),
                            instance_counter,
                            image.range.start,
                            line_range.end,
                            limit,
                            is_selected,
                            is_matched,
                            revealed,
                            false,
                        );
                    }
                }
                PlannedDisplay::Fallback(fb) => {
                    // Only retain the previous preview box height when the
                    // user has actually edited the image path (`source_src !=
                    // image.src`). If an unedited image fails its initial
                    // decode, show the normal error fallback immediately.
                    if let Some(stable) = stable_match
                        && stable.source_src != image.src
                        && matches!(fb.kind, FallbackKind::Missing | FallbackKind::Error)
                    {
                        instance_counter += 1;
                        let keep_id = stable.image_id.and_then(|id| {
                            ctx.as_deref()
                                .and_then(|c| c.store.image_data(id).map(|_| id))
                        });
                        planned.active_block_preview = Some(stable.clone());
                        push_retained_preview_rows(
                            &mut rows,
                            &stable,
                            keep_id,
                            &fb.label,
                            &fb.label,
                            label_kind_from_fallback(fb.kind),
                            None,
                            instance_counter,
                            image.range.start,
                            line_range.end,
                            limit,
                            is_selected,
                            is_matched,
                        );
                    } else if !revealed {
                        rows.push(build_label_row(
                            &fb.label,
                            &fb.label,
                            None,
                            label_kind_from_fallback(fb.kind),
                            image.range.start,
                            line_range.end,
                            0,
                            limit,
                            is_selected,
                            is_matched,
                            false,
                        ));
                    } else if matches!(fb.kind, FallbackKind::Missing | FallbackKind::Error) {
                        rows.push(build_label_row(
                            &fb.label,
                            &fb.label,
                            None,
                            label_kind_from_fallback(fb.kind),
                            image.range.start,
                            line_range.end,
                            0,
                            limit,
                            is_selected,
                            is_matched,
                            true,
                        ));
                    }
                }
            }
            planned.blocks.push(PlannedBlockImage {
                line_range,
                revealed,
                rows,
            });
        } else {
            if image.range.start < last_inline_end
                || !is_grapheme_start(text, image.range.start - window.start)
            {
                continue;
            }
            // Match checks and reveal decisions must cover the full grapheme
            // consumed by the closing delimiter (for example a trailing
            // combining mark like `![a](ok.png)\u{0301}`) so searches inside
            // that final grapheme reveal the image source.
            let consumed_end = inline_consumed_end(text, window.start, image.range.end);
            last_inline_end = consumed_end;
            let inline_selected = !selected.is_empty()
                && selected.start < consumed_end
                && image.range.start < selected.end;
            let inline_matched = has_match(matches, image.range.start..consumed_end);
            let match_overlaps = overlaps_active(active_match, image.range.start, consumed_end);
            let click_revealed =
                ctx.as_deref()
                    .and_then(|c| c.revealed_inline)
                    .is_some_and(|start| {
                        start == image.range.start
                            && (image.range.start..=consumed_end).contains(&reveal_cursor)
                    });
            let revealed = (image.range.start < reveal_cursor && reveal_cursor < consumed_end)
                || click_revealed
                || match_overlaps;
            let display = plan_image_display(image, ImageMode::Inline, view, ctx.as_deref_mut());
            let open_target = planned_open_target(&display);
            planned.hits.push(ImageHit {
                range: image.range.start..consumed_end,
                mode: ImageMode::Inline,
                open_target,
                revealed,
            });
            if !revealed {
                let decode_key = match &display {
                    PlannedDisplay::Ready(_, key) | PlannedDisplay::Pending { key, .. } => {
                        let idx = planned.decode_keys.len();
                        planned.decode_keys.push(key.clone());
                        Some(idx)
                    }
                    PlannedDisplay::Fallback(_) => None,
                };
                planned.inlines.push(PlannedInlineImage {
                    range: image.range.clone(),
                    display,
                    decode_key,
                    selected: inline_selected,
                    matched: inline_matched,
                });
            }
        }
    }

    // Retain the active preview box height even while syntax becomes
    // temporarily incomplete (for example, typing an unclosed parenthesis).
    let ctx_cell = ctx.as_deref().map_or(CellSize::default(), |c| c.cell);
    let ctx_base_dir = ctx.as_deref().and_then(|c| c.base_dir);
    let ctx_kitty_graphics = ctx.as_deref().is_some_and(|c| c.kitty_graphics);
    if planned.active_block_preview.is_none()
        && let Some(stable) = ctx.as_deref().and_then(|c| c.stable_preview).cloned()
        && stable.matches_display(view, ctx_cell, ctx_base_dir, ctx_kitty_graphics)
        && stable.line_start >= window.start
        && stable.line_end <= window.end
        && (stable.line_start..=stable.line_end).contains(&reveal_cursor)
        && !planned
            .blocks
            .iter()
            .any(|b| b.line_range.start == stable.line_start)
        && !planned
            .hits
            .iter()
            .any(|h| h.range.start < stable.line_end && stable.line_start < h.range.end)
    {
        let line_text = &text[stable.line_start - window.start..stable.line_end - window.start];
        let trimmed = line_text.trim_start();
        // Rely on the Markdown parser's container classification (`no_image`
        // marks fenced/indented code blocks, headings, and tables) instead of
        // an absolute 4-space cutoff so images inside indented list items keep
        // their stable preview height while editing.
        let eligible = (stable.line_start..stable.line_end).all(|i| !formats[i].no_image)
            && !overlaps_any(&(stable.line_start..stable.line_end), tables);
        let looks_like_image = eligible
            && (trimmed.starts_with("![")
                || trimmed
                    .as_bytes()
                    .get(..4)
                    .is_some_and(|b| b.eq_ignore_ascii_case(b"<img")));
        if looks_like_image {
            instance_counter += 1;
            let mut rows = Vec::new();
            let keep_id = stable.image_id.and_then(|id| {
                ctx.as_deref()
                    .and_then(|c| c.store.image_data(id).map(|_| id))
            });
            let is_selected = !selected.is_empty()
                && selected.start < stable.line_end
                && stable.line_start < selected.end;
            let is_matched = has_match(matches, stable.line_start..stable.line_end);
            if let Some(id) = keep_id {
                let kept = ReadyImage {
                    id,
                    cols: stable.cols,
                    rows: stable.rows,
                    px_w: stable.px_w,
                    px_h: stable.px_h,
                    caption: String::new(),
                    open_target: OpenTarget::Remote(String::new()),
                };
                push_ready_block_rows(
                    &mut rows,
                    &kept,
                    None,
                    instance_counter,
                    stable.line_start,
                    stable.line_end,
                    limit,
                    is_selected,
                    is_matched,
                    true,
                    true,
                    Some(("[Incomplete image syntax]".into(), ImageLabelKind::Error)),
                );
            } else {
                push_loading_block_rows(
                    &mut rows,
                    stable.cols,
                    stable.rows,
                    "[Incomplete image syntax]",
                    "[Incomplete image syntax]",
                    ImageLabelKind::Error,
                    None,
                    instance_counter,
                    stable.line_start,
                    stable.line_end,
                    limit,
                    is_selected,
                    is_matched,
                    true,
                    true,
                );
            }
            planned.active_block_preview = Some(stable.clone());
            planned.blocks.push(PlannedBlockImage {
                line_range: stable.line_start..stable.line_end,
                revealed: true,
                rows,
            });
            planned.blocks.sort_by_key(|b| b.line_range.start);
        }
    }
    planned
}

fn overlaps_any(
    range: &Range<usize>,
    others: &[Range<usize>],
) -> bool {
    let idx = others.partition_point(|r| r.end <= range.start);
    others.get(idx).is_some_and(|r| r.start < range.end)
}

fn inline_consumed_end(
    text: &str,
    window_start: usize,
    image_end: usize,
) -> usize {
    let local_end = image_end - window_start;
    if local_end >= text.len() {
        return image_end;
    }
    let mut cursor = GraphemeCursor::new(local_end, text.len(), true);
    if cursor.is_boundary(text, 0).expect("complete window slice") {
        image_end
    } else {
        window_start
            + cursor
                .next_boundary(text, 0)
                .expect("complete window slice")
                .unwrap_or(text.len())
    }
}

fn is_grapheme_start(
    text: &str,
    local_offset: usize,
) -> bool {
    if local_offset == 0 || local_offset >= text.len() {
        return true;
    }
    // ASCII characters never prepend onto `!` or `<` to merge graphemes.
    if text.as_bytes()[local_offset - 1].is_ascii() {
        return true;
    }
    let mut cursor = GraphemeCursor::new(local_offset, text.len(), true);
    cursor.is_boundary(text, 0).expect("complete window slice")
}

fn classify_block_image(
    text: &str,
    window_start: usize,
    image: &Image,
) -> Option<Range<usize>> {
    let bytes = text.as_bytes();
    let local_start = image.range.start - window_start;
    let local_end = image.range.end - window_start;

    // Scan outward only while bytes are horizontal whitespace so long lines
    // with many inline images exit in O(1) instead of rescanning the line.
    let mut line_start = local_start;
    while line_start > 0 {
        match bytes[line_start - 1] {
            b' ' | b'\t' => line_start -= 1,
            b'\n' => break,
            _ => return None,
        }
    }

    let mut line_end = local_end;
    while line_end < bytes.len() {
        match bytes[line_end] {
            b' ' | b'\t' => line_end += 1,
            b'\n' => break,
            b'\r' if bytes.get(line_end + 1) == Some(&b'\n') => break,
            _ => return None,
        }
    }

    Some(window_start + line_start..window_start + line_end)
}

fn plan_image_display(
    image: &Image,
    mode: ImageMode,
    view: View,
    ctx: Option<&mut ImageContext<'_>>,
) -> PlannedDisplay {
    if let Some(ctx) = ctx {
        return ctx.store.plan_geometry(
            &image.src,
            &image.alt,
            image.size,
            mode,
            ctx.base_dir,
            (view.width, view.height),
            ctx.cell,
            ctx.kitty_graphics,
        );
    }
    let resolved = resolve_source(&image.src, None);
    let caption = {
        let alt = sanitize_text(&image.alt);
        if !alt.is_empty() {
            alt
        } else {
            let src = sanitize_text(&image.src);
            if src.is_empty() { "image".into() } else { src }
        }
    };
    let (prefix, kind, open_target) = match resolved {
        ResolvedSource::Remote(url) => (
            if mode == ImageMode::Inline {
                "remote"
            } else {
                "Remote image"
            },
            FallbackKind::Remote,
            Some(OpenTarget::Remote(url)),
        ),
        ResolvedSource::Local(path) => (
            if mode == ImageMode::Inline {
                "img"
            } else {
                "Image"
            },
            FallbackKind::Plain,
            Some(OpenTarget::Local(path)),
        ),
        ResolvedSource::Invalid(_) => (
            if mode == ImageMode::Inline {
                "err"
            } else {
                "Invalid image"
            },
            FallbackKind::Error,
            None,
        ),
    };
    PlannedDisplay::Fallback(crate::images::FallbackImage {
        label: format!("[{prefix}: {caption}]"),
        kind,
        open_target,
    })
}

fn planned_open_target(display: &PlannedDisplay) -> Option<OpenTarget> {
    match display {
        PlannedDisplay::Ready(r, _) => Some(r.open_target.clone()),
        PlannedDisplay::Pending { open_target, .. } => Some(open_target.clone()),
        PlannedDisplay::Fallback(f) => f.open_target.clone(),
    }
}

pub(super) fn label_kind_from_fallback(kind: FallbackKind) -> ImageLabelKind {
    match kind {
        FallbackKind::Plain => ImageLabelKind::Plain,
        FallbackKind::Remote => ImageLabelKind::Remote,
        FallbackKind::Missing => ImageLabelKind::Missing,
        FallbackKind::Error => ImageLabelKind::Error,
    }
}

#[allow(clippy::too_many_arguments)]
fn push_retained_preview_rows<'a>(
    rows: &mut Vec<Row<'a>>,
    stable: &StableBlockPreview,
    keep_id: Option<u32>,
    label_text: &str,
    label_caption: &str,
    label_kind: ImageLabelKind,
    label_decode_key: Option<usize>,
    instance: usize,
    image_start: usize,
    line_end: usize,
    limit: u16,
    selected: bool,
    matched: bool,
) {
    if let Some(id) = keep_id {
        let kept = ReadyImage {
            id,
            cols: stable.cols,
            rows: stable.rows,
            px_w: stable.px_w,
            px_h: stable.px_h,
            caption: label_caption.to_owned(),
            open_target: OpenTarget::Remote(String::new()),
        };
        push_ready_block_rows(
            rows,
            &kept,
            label_decode_key,
            instance,
            image_start,
            line_end,
            limit,
            selected,
            matched,
            true,
            true,
            Some((label_text.to_owned(), label_kind)),
        );
    } else {
        push_loading_block_rows(
            rows,
            stable.cols,
            stable.rows,
            label_text,
            label_caption,
            label_kind,
            label_decode_key,
            instance,
            image_start,
            line_end,
            limit,
            selected,
            matched,
            true,
            true,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn push_ready_block_rows<'a>(
    rows: &mut Vec<Row<'a>>,
    ready: &ReadyImage,
    decode_key: Option<usize>,
    instance: usize,
    image_start: usize,
    line_end: usize,
    limit: u16,
    selected: bool,
    matched: bool,
    preview_only: bool,
    stale: bool,
    caption_override: Option<(String, ImageLabelKind)>,
) {
    let cols = ready.cols.min(limit).max(1);
    for slice_row in 0..ready.rows {
        let mut row = Row::new(None, false, 0, 0);
        row.width = cols;
        row.end = line_end;
        row.preview_only = preview_only;
        row.glyphs.push(Glyph {
            text: "",
            x: 0,
            offset: image_start,
            modifiers: Modifier::empty(),
            foreground: Color::Reset,
            selected,
            matched,
        });
        row.block_image = Some(BlockImageRow::Slice {
            image_id: Some(ready.id),
            decode_key,
            instance,
            slice_row,
            total_rows: ready.rows,
            cols,
            px_w: ready.px_w,
            px_h: ready.px_h,
            selected,
            stale,
        });
        rows.push(row);
    }
    let (caption_text, kind) =
        caption_override.unwrap_or_else(|| (ready.caption.clone(), ImageLabelKind::Caption));
    rows.push(build_label_row(
        &caption_text,
        &ready.caption,
        decode_key,
        kind,
        image_start,
        line_end,
        cols,
        limit,
        selected,
        matched,
        preview_only,
    ));
}

#[allow(clippy::too_many_arguments)]
fn push_loading_block_rows<'a>(
    rows: &mut Vec<Row<'a>>,
    cols: u16,
    total_rows: u16,
    text: &str,
    caption: &str,
    label_kind: ImageLabelKind,
    decode_key: Option<usize>,
    instance: usize,
    image_start: usize,
    line_end: usize,
    limit: u16,
    selected: bool,
    matched: bool,
    preview_only: bool,
    stale: bool,
) {
    let cols = cols.min(limit).max(1);
    for slice_row in 0..total_rows {
        let mut row = Row::new(None, false, 0, 0);
        row.width = cols;
        row.end = line_end;
        row.preview_only = preview_only;
        row.glyphs.push(Glyph {
            text: "",
            x: 0,
            offset: image_start,
            modifiers: Modifier::empty(),
            foreground: Color::Reset,
            selected,
            matched,
        });
        row.block_image = Some(BlockImageRow::Slice {
            image_id: None,
            decode_key,
            instance,
            slice_row,
            total_rows,
            cols,
            px_w: 0,
            px_h: 0,
            selected,
            stale,
        });
        rows.push(row);
    }
    rows.push(build_label_row(
        text,
        caption,
        decode_key,
        label_kind,
        image_start,
        line_end,
        cols,
        limit,
        selected,
        matched,
        preview_only,
    ));
}

#[allow(clippy::too_many_arguments)]
fn build_label_row<'a>(
    text: &str,
    caption: &str,
    decode_key: Option<usize>,
    kind: ImageLabelKind,
    image_start: usize,
    line_end: usize,
    min_width: u16,
    limit: u16,
    selected: bool,
    matched: bool,
    preview_only: bool,
) -> Row<'a> {
    let (truncated, width) = truncate_to_width(text, limit);
    let mut row = Row::new(None, false, 0, 0);
    row.width = width.max(min_width).min(limit).max(1);
    row.end = line_end;
    row.preview_only = preview_only;
    row.glyphs.push(Glyph {
        text: "",
        x: 0,
        offset: image_start,
        modifiers: Modifier::empty(),
        foreground: Color::Reset,
        selected,
        matched,
    });
    row.block_image = Some(BlockImageRow::Label {
        text: truncated,
        caption: caption.to_owned(),
        min_width,
        decode_key,
        kind,
        selected,
        matched,
    });
    row
}

pub(super) fn build_inline_item<'a>(
    planned: &PlannedInlineImage,
    end_offset: usize,
    cursor: usize,
    limit: u16,
) -> LineGlyph<'a> {
    let (cols, ready, caption, label, kind) = match &planned.display {
        PlannedDisplay::Ready(r, _) => (
            r.cols.min(limit).max(1),
            Some((r.id, r.px_w, r.px_h)),
            r.caption.clone(),
            None,
            ImageLabelKind::Caption,
        ),
        PlannedDisplay::Pending { cols, caption, .. } => {
            let cols = (*cols).min(limit).max(1);
            let (text, _) = truncate_to_width(&format!("Loading {caption}..."), cols);
            (
                cols,
                None,
                caption.clone(),
                Some(text),
                ImageLabelKind::Loading,
            )
        }
        PlannedDisplay::Fallback(fb) => {
            let (text, width) = truncate_to_width(&fb.label, limit);
            (
                width.max(1),
                None,
                fb.label.clone(),
                Some(text),
                label_kind_from_fallback(fb.kind),
            )
        }
    };
    LineGlyph {
        glyph: Glyph {
            text: "",
            x: 0,
            offset: planned.range.start,
            modifiers: Modifier::empty(),
            foreground: Color::Reset,
            selected: planned.selected,
            matched: planned.matched,
        },
        end_offset,
        cells: cols,
        is_caret: (planned.range.start..end_offset).contains(&cursor),
        break_kind: BreakKind::None,
        inline_image: Some(PendingInlineImage {
            cols,
            ready,
            decode_key: planned.decode_key,
            caption,
            label,
            kind,
            offset: planned.range.start,
            selected: planned.selected,
            matched: planned.matched,
        }),
    }
}

pub(super) fn truncate_to_width(
    text: &str,
    max_width: u16,
) -> (String, u16) {
    let budget = usize::from(max_width.max(1));
    let clean = sanitize_text(text);
    // Measure grapheme-by-grapheme with Ratatui's CellWidth so layout reserves
    // the exact number of cells Buffer::set_stringn writes (including Arabic
    // Lam+Alef pairs and halfwidth Katakana sound marks).
    let total: usize = clean
        .graphemes(true)
        .filter(|g| !g.contains(char::is_control))
        .map(|g| usize::from(g.cell_width()))
        .sum();
    if total <= budget {
        return (clean, total as u16);
    }
    let ellipsis = if budget >= 3 { "..." } else { "." };
    let ellipsis_w = ellipsis.len();
    let keep = budget.saturating_sub(ellipsis_w);
    let mut out = String::new();
    let mut used = 0usize;
    for grapheme in clean.graphemes(true) {
        if grapheme.contains(char::is_control) {
            continue;
        }
        let w = usize::from(grapheme.cell_width());
        if w == 0 {
            continue;
        }
        if used + w > keep {
            break;
        }
        out.push_str(grapheme);
        used += w;
    }
    out.push_str(ellipsis);
    (out, (used + ellipsis_w) as u16)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;
    use std::time::Instant;

    use crossterm::event::KeyCode;
    use crossterm::event::KeyModifiers;

    use crate::document::Document;
    use crate::images::write_test_png;
    use crate::layout::test_layout as layout;
    use crate::selection::Selection;
    use crate::tabs::Tab;

    #[test]
    fn multiline_collapsed_images_do_not_block_scrolling_and_below_eof_ignores_image_hits() {
        use crossterm::event::Event;
        use crossterm::event::MouseButton;
        use crossterm::event::MouseEvent;
        use crossterm::event::MouseEventKind;

        // 1 text line + 8 three-line <img> tags + trailing lines in --plain
        // mode.
        let mut text = String::from("Top\n");
        for i in 0..8 {
            text.push_str(&format!(
                "<img\n  src=\"pic{i}.png\"\n  alt=\"Pic {i}\"\n/>\n"
            ));
        }
        text.push_str("Tail 1\nTail 2\nTail 3\nTail 4");

        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("note.md".into(), Document::new(text))],
            false,
        );
        let now = Instant::now();
        // Scroll down several times in a 10-row viewport; top must advance past
        // the images.
        for _ in 0..5 {
            editor.send(
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::ScrollDown,
                    column: 0,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                }),
                60,
                11,
                now,
            );
        }
        assert!(editor.tabs[0].top.offset > 0);

        // Clicking or double-clicking blank area below a final image at EOF
        // must not select it.
        let short = "![Last](last.png)";
        let mut ed2 = crate::editor::Editor::new(
            vec![Tab::new("note.md".into(), Document::new(short.into()))],
            false,
        );
        for step in 0..2 {
            let t = now + Duration::from_millis(step * 100);
            for kind in [
                MouseEventKind::Down(MouseButton::Left),
                MouseEventKind::Up(MouseButton::Left),
            ] {
                ed2.send(
                    Event::Mouse(MouseEvent {
                        kind,
                        column: 2,
                        row: 5,
                        modifiers: KeyModifiers::NONE,
                    }),
                    60,
                    11,
                    t,
                );
            }
        }
        assert!(ed2.tabs[0].selection.range().is_empty());
        assert_eq!(ed2.tabs[0].selection.cursor, short.len());
    }

    #[test]
    fn follow_keeps_revealed_block_preview_in_view_and_context_exclusions_hold() {
        let dir = tempfile::tempdir().unwrap();
        write_test_png(&dir.path().join("pic.png"), 100, 80, [40, 200, 80, 255]);
        // 10 lines above + 1 image (1 source + 4 slices + 1 caption = 6 rows)
        // in a 10-row viewport.
        let text = format!("{}![Pic](pic.png)\n", "line\n".repeat(10));
        let img_offset = text.find("![Pic]").unwrap();
        let mut store = crate::images::ImageStore::synchronous();
        let mut cache = crate::markdown::SyntaxCache::default();
        let mut ctx = crate::layout::ImageContext {
            store: &mut store,
            base_dir: Some(dir.path()),
            cell: crate::images::CellSize::default(),
            revealed_inline: None,
            stable_preview: None,
            kitty_graphics: true,
        };
        let page = crate::layout::layout_with_images(
            &text,
            Selection::at(img_offset),
            Default::default(),
            60,
            10,
            true,
            &mut cache,
            Some(&mut ctx),
        );
        // Caret is at row 10, preview runs through row 15; follow(0, 10) must
        // scroll to row 6 so both row 10 (source) and rows 11..=15 (slices +
        // caption) are visible.
        let top = page.follow(0, 10);
        assert_eq!(top, 6);
        assert!(page.visible(top, 10).any(|(i, _, _)| i == 10));
        assert!(page.visible(top, 10).any(|(i, _, _)| i == 15));

        // Setext headings and quote-prefixed tables must keep raw image syntax.
        let ctx_text =
            "Setext ![H](pic.png)\n===\n\n> | ![T](pic.png) |\n> |---|\n> | a |\n\n<p>界</p>\nend";
        let mut ctx2 = crate::layout::ImageContext {
            store: &mut store,
            base_dir: Some(dir.path()),
            cell: crate::images::CellSize::default(),
            revealed_inline: None,
            stable_preview: None,
            kitty_graphics: true,
        };
        let page2 = crate::layout::layout_with_images(
            ctx_text,
            Selection::at(ctx_text.len()),
            Default::default(),
            60,
            20,
            true,
            &mut cache,
            Some(&mut ctx2),
        );
        assert!(crate::render::collect_kitty_placements(&page2, 0, 20, 0).is_empty());
        let lines: Vec<String> = page2
            .rows
            .iter()
            .map(|r| r.glyphs.iter().map(|g| g.text).collect())
            .collect();
        assert!(lines.iter().any(|l| l == "Setext ![H](pic.png)"));
        assert!(lines.iter().any(|l| l.contains("![T](pic.png)")));
        assert!(lines.iter().any(|l| l == "<p>界</p>"));
    }

    #[test]
    fn inline_image_wrap_boundary_incomplete_syntax_offscreen_scroll_and_premultiplied_alpha() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;
        use crossterm::event::MouseButton;
        use crossterm::event::MouseEvent;
        use crossterm::event::MouseEventKind;

        let dir = tempfile::tempdir().unwrap();
        write_test_png(&dir.path().join("ok.png"), 100, 60, [50, 100, 150, 255]);

        // 1. Inline image followed by combining mark keeps wrap boundary on
        //    whole grapheme. "[img: a]" is 8 cells wide, so width 9 (limit 8)
        //    wraps right after the image and its trailing combining mark.
        let combining = "![a](ok.png)\u{0301}ZZZZZZZZ";
        let page_wrap = layout(combining, combining.len(), 9, 5, false);
        let expected_boundary = "![a](ok.png)\u{0301}".len();
        assert_eq!(page_wrap.rows[0].hit(u16::MAX), expected_boundary);
        assert_eq!(page_wrap.rows[1].home(), expected_boundary);

        // 2. Inserting an unmatched '(' makes Markdown image syntax temporarily
        // incomplete without collapsing the stable preview height.
        let text = "![Ok](ok.png)\nnext";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                dir.path().join("note.md"),
                Document::new(text.into()),
            )],
            true,
        );
        editor.images = crate::images::ImageStore::synchronous();
        editor.tabs[0].selection = Selection::at(text.find("ok.png").unwrap() + 2);
        let now = Instant::now();
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('('), KeyModifiers::NONE)),
            60,
            20,
            now,
        );
        assert_eq!(editor.tabs[0].document.source(), "![Ok](ok(.png)\nnext");
        let view = crate::layout::View {
            width: 60,
            height: 19,
            kitty: true,
        };
        {
            let tab = &editor.tabs[0];
            let index = tab.document.preview(&mut editor.syntax);
            let window = view.window(&tab.document.text, index, tab.selection.cursor);
            let mut ctx = crate::layout::ImageContext {
                store: &mut editor.images,
                base_dir: tab.path.as_deref().and_then(std::path::Path::parent),
                cell: editor.cell,
                revealed_inline: tab.revealed_inline_image,
                stable_preview: tab.stable_image_preview.as_ref(),
                kitty_graphics: true,
            };
            let page = view.page_with_images(
                &window,
                index,
                tab.selection,
                Default::default(),
                Some(&mut ctx),
            );
            // 1 source + 3 preserved slices + 1 incomplete-syntax caption +
            // "next" = 6 rows.
            assert_eq!(page.rows.len(), 6);
            assert!(matches!(
                &page.rows[4].block_image,
                Some(crate::layout::BlockImageRow::Label { text, .. })
                    if text == "[Incomplete image syntax]"
            ));
        }

        // 3. Scrolling far offscreen preserves revealed_inline_image when
        //    cursor is outside window.
        let tall_doc = format!("Click ![i](ok.png) here\n{}", "line\n".repeat(40));
        let mut scroll_ed = crate::editor::Editor::new(
            vec![Tab::new(
                dir.path().join("scroll.md"),
                Document::new(tall_doc),
            )],
            true,
        );
        scroll_ed.images = crate::images::ImageStore::synchronous();
        let img_col = 6;
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            scroll_ed.send(
                Event::Mouse(MouseEvent {
                    kind,
                    column: img_col,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                }),
                60,
                6,
                now,
            );
        }
        assert_eq!(scroll_ed.tabs[0].revealed_inline_image, Some(6));
        for _ in 0..12 {
            scroll_ed.send(
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::ScrollDown,
                    column: 0,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                }),
                60,
                6,
                now,
            );
        }
        assert_eq!(scroll_ed.tabs[0].revealed_inline_image, Some(6));

        // 4. Premultiplied alpha resize avoids dark fringes between white and
        //    transparent black.
        let alpha_path = dir.path().join("edge.png");
        let mut edge = image::RgbaImage::new(40, 20);
        for y in 0..20 {
            for x in 0..40 {
                let px = if x < 20 {
                    image::Rgba([255, 255, 255, 255])
                } else {
                    image::Rgba([0, 0, 0, 0])
                };
                edge.put_pixel(x, y, px);
            }
        }
        edge.save(&alpha_path).unwrap();
        let mut alpha_store = crate::images::ImageStore::synchronous();
        let display = alpha_store.resolve(
            "edge.png",
            "Edge",
            crate::markdown::ImageSizeHint {
                width: Some(crate::markdown::HtmlDimension::Pixels(21)),
                height: Some(crate::markdown::HtmlDimension::Pixels(20)),
            },
            crate::images::ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            crate::images::CellSize::default(),
            true,
        );
        let crate::images::ImageDisplay::Ready(ready) = display else {
            panic!("expected Ready");
        };
        let (w, _, rgba, _) = alpha_store.image_data(ready.id).unwrap();
        // Inspect the transition pixel at x=10 (halfway across the 21px resized
        // width): translucent white must stay near 255, not darkened to gray
        // ~128.
        let idx = (10usize) * 4;
        assert!(w >= 21);
        let (r, g, b, a) = (rgba[idx], rgba[idx + 1], rgba[idx + 2], rgba[idx + 3]);
        assert!(a > 0 && a < 255, "expected blended alpha, got {a}");
        assert!(
            r >= 245 && g >= 245 && b >= 245,
            "expected white edge without dark fringe, got ({r}, {g}, {b}, {a})"
        );
    }

    #[test]
    fn inline_image_starting_inside_prepend_grapheme_and_many_inline_images_on_one_line() {
        let mut cache = crate::markdown::SyntaxCache::default();

        // U+0600 (Arabic Number Sign, Prepend) merges with the following `!`,
        // so `![a](a.png)` starts mid-grapheme. It must not stall the iterator and
        // prevent `![b](b.png)` from rendering as an inline image.
        let source = "\u{0600}![a](a.png) ![b](b.png)";
        let mut store = crate::images::ImageStore::synchronous();
        let mut ctx = crate::layout::ImageContext {
            store: &mut store,
            base_dir: None,
            cell: crate::images::CellSize::default(),
            revealed_inline: None,
            stable_preview: None,
            kitty_graphics: false,
        };
        let page = crate::layout::layout_with_images(
            source,
            Selection::at(source.len()),
            crate::find::Highlights::default(),
            60,
            6,
            false,
            &mut cache,
            Some(&mut ctx),
        );
        let labels: Vec<&str> = page
            .rows
            .iter()
            .flat_map(|r| r.inline_images.iter())
            .filter_map(|img| img.label.as_deref())
            .collect();
        assert_eq!(labels, vec!["[img: b]"]);

        // Many inline images on a single long line (both ASCII- and
        // non-ASCII-preceded) must classify and check grapheme starts in linear
        // time.
        for long_line in ["![a](x.png) ".repeat(1500), "界![a](x.png)".repeat(1500)] {
            let mut store2 = crate::images::ImageStore::synchronous();
            let mut ctx2 = crate::layout::ImageContext {
                store: &mut store2,
                base_dir: None,
                cell: crate::images::CellSize::default(),
                revealed_inline: None,
                stable_preview: None,
                kitty_graphics: true,
            };
            let long_page = crate::layout::layout_with_images(
                &long_line,
                Selection::at(long_line.len()),
                crate::find::Highlights::default(),
                80,
                20,
                false,
                &mut cache,
                Some(&mut ctx2),
            );
            assert!(long_page.rows.iter().all(|r| r.block_image.is_none()));
            let inline_count: usize = long_page.rows.iter().map(|r| r.inline_images.len()).sum();
            assert_eq!(inline_count, 1500);
        }
    }

    #[test]
    fn collapsed_reference_image_includes_trailing_brackets_for_block_and_inline() {
        let dir = tempfile::tempdir().unwrap();
        image::RgbaImage::from_pixel(80, 60, image::Rgba([20, 150, 80, 255]))
            .save(dir.path().join("photo.png"))
            .unwrap();

        let mut cache = crate::markdown::SyntaxCache::default();
        let standalone = "![photo][]\n\n[photo]: photo.png";
        let index = crate::markdown::parse(standalone, &mut cache);
        let md = index.formats(standalone, 0..standalone.len(), usize::MAX, None);
        assert_eq!(md.images.len(), 1);
        assert_eq!(&standalone[md.images[0].range.clone()], "![photo][]");

        let mut store = crate::images::ImageStore::synchronous();
        let mut ctx = crate::layout::ImageContext {
            store: &mut store,
            base_dir: Some(dir.path()),
            cell: crate::images::CellSize::default(),
            revealed_inline: None,
            stable_preview: None,
            kitty_graphics: true,
        };
        let page = crate::layout::layout_with_images(
            standalone,
            Selection::at(standalone.len()),
            crate::find::Highlights::default(),
            60,
            12,
            true,
            &mut cache,
            Some(&mut ctx),
        );
        assert!(matches!(
            page.rows[0].block_image,
            Some(crate::layout::BlockImageRow::Slice { .. })
        ));

        // Inline collapsed reference must not leave trailing `[]` visible.
        let inline = "Before ![photo][] after\n\n[photo]: photo.png";
        let mut ctx2 = crate::layout::ImageContext {
            store: &mut store,
            base_dir: Some(dir.path()),
            cell: crate::images::CellSize::default(),
            revealed_inline: None,
            stable_preview: None,
            kitty_graphics: true,
        };
        let inline_page = crate::layout::layout_with_images(
            inline,
            Selection::at(inline.len()),
            crate::find::Highlights::default(),
            60,
            12,
            false,
            &mut cache,
            Some(&mut ctx2),
        );
        let row_text: String = inline_page.rows[0].glyphs.iter().map(|g| g.text).collect();
        assert!(
            !row_text.contains("[]"),
            "unexpected brackets in {row_text:?}"
        );
        assert_eq!(inline_page.rows[0].inline_images.len(), 1);
    }

    #[test]
    fn deferred_block_label_updates_hit_width_for_longer_placeholder() {
        use crop::Rope;

        let dir = tempfile::tempdir().unwrap();
        image::RgbaImage::from_pixel(20, 20, image::Rgba([20, 100, 180, 255]))
            .save(dir.path().join("a.png"))
            .unwrap();
        image::RgbaImage::from_pixel(20, 20, image::Rgba([180, 100, 20, 255]))
            .save(dir.path().join("b.png"))
            .unwrap();

        // Pre-populate cache with b.png (short caption "b", 2 cols wide), then
        // lay out a.png + b.png with a 1-image frame budget so b.png
        // transitions from "b" (width 2) to "[Image: b]" (width 10) during
        // admission.
        let mut store = crate::images::ImageStore::with_limits(1, 16 * 1024 * 1024);
        let mut cache = crate::markdown::SyntaxCache::default();
        let doc = "![a](a.png)\n\n![b](b.png)\n";
        let b_start = doc.find("![b]").unwrap();
        let preview = crate::markdown::Preview::new(doc, &mut cache);
        let rope = Rope::from(doc);
        let view = crate::layout::View {
            width: 60,
            height: 20,
            kitty: true,
        };

        // First decode b.png so plan_geometry initially plans it as Ready with
        // short caption "b" (width 2).
        let b_only_doc = "![b](b.png)\n";
        let b_preview = crate::markdown::Preview::new(b_only_doc, &mut cache);
        let b_rope = Rope::from(b_only_doc);
        let b_window = view.window(&b_rope, &b_preview, 0);
        {
            let mut ctx = crate::layout::ImageContext {
                store: &mut store,
                base_dir: Some(dir.path()),
                cell: crate::images::CellSize::default(),
                revealed_inline: None,
                stable_preview: None,
                kitty_graphics: true,
            };
            let mut page = view.page_with_images(
                &b_window,
                &b_preview,
                Selection::at(b_only_doc.len()),
                crate::find::Highlights::default(),
                Some(&mut ctx),
            );
            page.prepare_visible_images(&mut store, 0, view.height);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while store.has_pending() {
            store.poll_finished();
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }

        // Now lay out both images: a.png takes the 1-image budget and b.png is
        // deferred to "[Image: b]" (width 10).
        let window = view.window(&rope, &preview, 0);
        let mut ctx = crate::layout::ImageContext {
            store: &mut store,
            base_dir: Some(dir.path()),
            cell: crate::images::CellSize::default(),
            revealed_inline: None,
            stable_preview: None,
            kitty_graphics: true,
        };
        let mut page = view.page_with_images(
            &window,
            &preview,
            Selection::at(doc.len()),
            crate::find::Highlights::default(),
            Some(&mut ctx),
        );
        page.prepare_visible_images(&mut store, 0, view.height);

        let (label_row, label_text) = page
            .rows
            .iter()
            .enumerate()
            .find_map(|(i, row)| match &row.block_image {
                Some(crate::layout::BlockImageRow::Label {
                    text,
                    kind: crate::layout::ImageLabelKind::Plain,
                    ..
                }) => Some((i, text.as_str())),
                _ => None,
            })
            .expect("deferred plain label row for b.png");
        assert_eq!(label_text, "[Image: b]");
        // Column 8 is inside "[Image: b]" (len 10) but beyond the original
        // 2-col caption width; both hit testing and image_at must target b.png
        // there.
        let hit = page.hit(8, label_row as u16, 0, view.height);
        assert_eq!(hit, Some((label_row, b_start)));
        assert!(page.image_at(8, hit.unwrap()).is_some());
    }

    #[test]
    fn visible_replacement_slices_prioritize_without_caption_and_label_updates_break_highlight() {
        use crop::Rope;

        let dir = tempfile::tempdir().unwrap();

        // 1. Editing an image path in a short viewport where the retained
        //    preview slices are visible while the caption row is scrolled below
        //    the screen must still prioritize decoding the replacement ahead of
        //    offscreen thumbnails, without blanking the retained image slices
        //    prematurely.
        write_test_png(&dir.path().join("orig.png"), 80, 160, [20, 120, 220, 255]);
        write_test_png(&dir.path().join("repl.png"), 40, 40, [220, 80, 20, 255]);
        write_test_png(&dir.path().join("off0.png"), 20, 20, [10, 200, 10, 255]);
        write_test_png(&dir.path().join("off1.png"), 20, 20, [200, 200, 10, 255]);

        // Cache budget of 2 images: orig.png + repl.png can fit, but if the 2
        // offscreen thumbnails ahead of repl.png were admitted first, repl.png
        // would be deferred indefinitely.
        let mut store = crate::images::ImageStore::with_limits(2, 16 * 1024 * 1024);
        let mut cache = crate::markdown::SyntaxCache::default();
        let short_view = crate::layout::View {
            width: 60,
            height: 4,
            kitty: true,
        };

        // First decode orig.png so we have a working retained preview with 8
        // rows (taller than the 4-row viewport, pushing the caption row
        // offscreen).
        let orig_doc = "![t0](off0.png)\n\n![t1](off1.png)\n\n![edit](orig.png)\n";
        let edit_pos = orig_doc.find("![edit]").unwrap();
        let orig_preview = crate::markdown::Preview::new(orig_doc, &mut cache);
        let orig_rope = Rope::from(orig_doc);
        let orig_win = short_view.window(&orig_rope, &orig_preview, edit_pos);
        let orig_stable;
        let top_at_edit;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(Instant::now() < deadline, "orig.png decode timed out");
            let mut ctx = crate::layout::ImageContext {
                store: &mut store,
                base_dir: Some(dir.path()),
                cell: crate::images::CellSize::default(),
                revealed_inline: None,
                stable_preview: None,
                kitty_graphics: true,
            };
            let mut page = short_view.page_with_images(
                &orig_win,
                &orig_preview,
                Selection::at(edit_pos),
                crate::find::Highlights::default(),
                Some(&mut ctx),
            );
            let top = page.caret.0;
            page.prepare_visible_images(&mut store, top, short_view.height);
            if let Some(stable) = page
                .active_block_preview
                .filter(|s| s.image_id.is_some() && s.rows >= short_view.height)
            {
                orig_stable = stable;
                top_at_edit = top;
                break;
            }
            let _ = store.poll_finished();
            std::thread::sleep(Duration::from_millis(5));
        }

        // Now edit `orig.png` -> `repl.png` with cursor on the same line,
        // keeping the viewport at `top_at_edit` so the source line + top
        // retained slices are visible while the caption row is strictly
        // offscreen below row 4.
        let repl_doc = "![t0](off0.png)\n\n![t1](off1.png)\n\n![edit](repl.png)\n";
        let repl_preview = crate::markdown::Preview::new(repl_doc, &mut cache);
        let repl_rope = Rope::from(repl_doc);
        let repl_win =
            short_view.window_with_stable(&repl_rope, &repl_preview, edit_pos, Some(&orig_stable));
        let mut ctx = crate::layout::ImageContext {
            store: &mut store,
            base_dir: Some(dir.path()),
            cell: crate::images::CellSize::default(),
            revealed_inline: None,
            stable_preview: Some(&orig_stable),
            kitty_graphics: true,
        };
        let mut repl_page = short_view.page_with_images(
            &repl_win,
            &repl_preview,
            Selection::at(edit_pos),
            crate::find::Highlights::default(),
            Some(&mut ctx),
        );
        let repl_top = repl_page.caret.0;
        assert_eq!(repl_top, top_at_edit);
        // Confirm the caption row is genuinely offscreen in this 4-row
        // viewport.
        let visible_has_label =
            repl_page
                .visible(repl_top, short_view.height)
                .any(|(_, _, row)| {
                    matches!(
                        row.block_image,
                        Some(crate::layout::BlockImageRow::Label { .. })
                    )
                });
        assert!(
            !visible_has_label,
            "caption row must be offscreen for this regression test"
        );

        repl_page.prepare_visible_images(&mut store, repl_top, short_view.height);

        // The visible retained slices must still show orig.png's cached pixels
        // while repl.png is decoding.
        let retained_ids: Vec<Option<u32>> = repl_page
            .visible(repl_top, short_view.height)
            .filter_map(|(_, _, row)| match row.block_image {
                Some(crate::layout::BlockImageRow::Slice { image_id, .. }) => Some(image_id),
                _ => None,
            })
            .collect();
        assert!(!retained_ids.is_empty());
        assert!(
            retained_ids.iter().all(|id| *id == orig_stable.image_id),
            "retained replacement slices must keep orig.png pixels while repl.png loads"
        );

        // Despite the 2-image cache budget and 2 preceding offscreen
        // thumbnails, repl.png must be queued/loading instead of Deferred.
        let repl_label_kind = repl_page
            .rows
            .iter()
            .rev()
            .find_map(|row| match &row.block_image {
                Some(crate::layout::BlockImageRow::Label { kind, .. }) => Some(*kind),
                _ => None,
            })
            .expect("replacement label row");
        assert_eq!(
            repl_label_kind,
            crate::layout::ImageLabelKind::Loading,
            "visible retained replacement must be prioritized ahead of offscreen thumbnails"
        );

        // 2. When a deferred block image label widens during
        //    `prepare_visible_images` while its trailing newline is selected,
        //    `break_highlight` moves to the updated row width instead of
        //    staying covered at the old caption width.
        let mut sel_store = crate::images::ImageStore::with_limits(1, 16 * 1024 * 1024);
        let sel_view = crate::layout::View {
            width: 60,
            height: 20,
            kitty: true,
        };
        let b_only = "![b](off1.png)\n";
        let b_prev = crate::markdown::Preview::new(b_only, &mut cache);
        let b_rope = Rope::from(b_only);
        let b_win = sel_view.window(&b_rope, &b_prev, 0);
        {
            let mut ctx = crate::layout::ImageContext {
                store: &mut sel_store,
                base_dir: Some(dir.path()),
                cell: crate::images::CellSize::default(),
                revealed_inline: None,
                stable_preview: None,
                kitty_graphics: true,
            };
            let mut page = sel_view.page_with_images(
                &b_win,
                &b_prev,
                Selection::at(b_only.len()),
                crate::find::Highlights::default(),
                Some(&mut ctx),
            );
            page.prepare_visible_images(&mut sel_store, 0, sel_view.height);
        }
        while sel_store.has_pending() {
            let _ = sel_store.poll_finished();
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }

        let both_doc = "![a](off0.png)\n\n![b](off1.png)\n";
        let b_start = both_doc.find("![b]").unwrap();
        let both_prev = crate::markdown::Preview::new(both_doc, &mut cache);
        let both_rope = Rope::from(both_doc);
        let both_win = sel_view.window(&both_rope, &both_prev, 0);
        let mut ctx = crate::layout::ImageContext {
            store: &mut sel_store,
            base_dir: Some(dir.path()),
            cell: crate::images::CellSize::default(),
            revealed_inline: None,
            stable_preview: None,
            kitty_graphics: true,
        };
        let mut sel_page = sel_view.page_with_images(
            &both_win,
            &both_prev,
            Selection {
                anchor: b_start,
                ..Selection::at(both_doc.len())
            },
            crate::find::Highlights::default(),
            Some(&mut ctx),
        );
        sel_page.prepare_visible_images(&mut sel_store, 0, sel_view.height);

        let (label_row, label_text) = sel_page
            .rows
            .iter()
            .enumerate()
            .find_map(|(i, row)| match &row.block_image {
                Some(crate::layout::BlockImageRow::Label {
                    text,
                    kind: crate::layout::ImageLabelKind::Plain,
                    ..
                }) => Some((i, text.as_str())),
                _ => None,
            })
            .expect("deferred plain label row for b");
        assert_eq!(label_text, "[Image: b]");
        assert_eq!(
            sel_page.rows[label_row].break_highlight.map(|(x, _)| x),
            Some(sel_page.rows[label_row].width),
            "selected newline highlight must track updated label width"
        );
        assert_eq!(sel_page.rows[label_row].width, 10);
    }

    #[test]
    fn visible_image_slices_take_priority_over_caption_only_rows() {
        let dir = tempfile::tempdir().unwrap();
        let mut syntax = crate::markdown::SyntaxCache::default();

        // Visible image slices take priority over an offscreen image whose
        // caption happens to be at the top of the viewport.
        let img_a = dir.path().join("cap_first.png");
        let img_b = dir.path().join("vis_second.png");
        write_test_png(&img_a, 40, 40, [200, 30, 30, 255]);
        write_test_png(&img_b, 40, 40, [30, 200, 30, 255]);
        let cap_doc = "![First](cap_first.png)\n\n![Second](vis_second.png)\n";
        let mut cap_store = crate::images::ImageStore::with_limits(1, 32 * 1024 * 1024);
        let cap_preview = crate::markdown::Preview::new(cap_doc, &mut syntax);
        let cap_rope = crop::Rope::from(cap_doc);
        let cap_view = crate::layout::View {
            width: 60,
            height: 10,
            kitty: true,
        };
        let cap_win = cap_view.window(&cap_rope, &cap_preview, 0);
        // Frame 0 at top=0 decodes First so First has a Ready Caption row while
        // Second starts deferred under the 1-image cache budget.
        {
            let mut init_ctx = crate::layout::ImageContext {
                store: &mut cap_store,
                base_dir: Some(dir.path()),
                cell: crate::images::CellSize::default(),
                revealed_inline: None,
                stable_preview: None,
                kitty_graphics: true,
            };
            let mut init_page = cap_view.page_with_images(
                &cap_win,
                &cap_preview,
                Selection::at(cap_doc.len()),
                Default::default(),
                Some(&mut init_ctx),
            );
            init_page.prepare_visible_images(&mut cap_store, 0, 10);
        }
        let init_deadline = Instant::now() + Duration::from_secs(5);
        while cap_store.has_pending() {
            assert!(Instant::now() < init_deadline);
            cap_store.poll_finished();
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut cap_ctx = crate::layout::ImageContext {
            store: &mut cap_store,
            base_dir: Some(dir.path()),
            cell: crate::images::CellSize::default(),
            revealed_inline: None,
            stable_preview: None,
            kitty_graphics: true,
        };
        let mut cap_page = cap_view.page_with_images(
            &cap_win,
            &cap_preview,
            Selection::at(cap_doc.len()),
            Default::default(),
            Some(&mut cap_ctx),
        );
        let first_caption_row = cap_page
            .rows
            .iter()
            .position(|r| {
                matches!(
                    &r.block_image,
                    Some(crate::layout::BlockImageRow::Label {
                        text,
                        kind: crate::layout::ImageLabelKind::Caption,
                        ..
                    }) if text == "First"
                )
            })
            .expect("First caption row must exist");
        // Viewport starts right on First's caption row while Second's slices
        // are visible below it; with a 1-image cache budget, Second must win
        // admission.
        cap_page.prepare_visible_images(&mut cap_store, first_caption_row, 10);
        let cap_deadline = Instant::now() + Duration::from_secs(5);
        while cap_store.has_pending() {
            assert!(Instant::now() < cap_deadline);
            cap_store.poll_finished();
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut cap_ctx2 = crate::layout::ImageContext {
            store: &mut cap_store,
            base_dir: Some(dir.path()),
            cell: crate::images::CellSize::default(),
            revealed_inline: None,
            stable_preview: None,
            kitty_graphics: true,
        };
        let mut cap_page2 = cap_view.page_with_images(
            &cap_win,
            &cap_preview,
            Selection::at(cap_doc.len()),
            Default::default(),
            Some(&mut cap_ctx2),
        );
        cap_page2.prepare_visible_images(&mut cap_store, first_caption_row, 10);
        let second_is_ready = cap_page2.rows.iter().skip(first_caption_row).any(|r| {
            matches!(
                &r.block_image,
                Some(crate::layout::BlockImageRow::Slice {
                    image_id: Some(_),
                    ..
                })
            )
        });
        assert!(
            second_is_ready,
            "visible image slices must take decode priority over a caption-only row"
        );
    }
}
