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
