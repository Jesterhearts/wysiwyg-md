use std::collections::HashMap;
use std::ops::Range;

use ratatui::style::Color;
use ratatui::style::Modifier;

use super::Glyph;
use super::Row;
use super::has_match;
use super::image::truncate_to_width;
use super::overlaps_active;
use crate::markdown::DetailsBlock;
use crate::markdown::is_details_open;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DetailsRow {
    Header {
        open_tag_start: usize,
        default_open: bool,
        open: bool,
        text: String,
        selected: bool,
        matched: bool,
    },
    Footer {
        open_tag_start: usize,
        selected: bool,
        matched: bool,
    },
}

pub struct DetailsContext<'a> {
    pub open: &'a HashMap<usize, bool>,
    pub revealed: Option<usize>,
}

pub(super) struct PlannedDetailsSpan<'a> {
    pub(super) range: Range<usize>,
    pub(super) preview_only: bool,
    pub(super) row: Row<'a>,
}

pub(super) struct PlannedDetails<'a> {
    pub(super) spans: Vec<PlannedDetailsSpan<'a>>,
    pub(super) hidden_ranges: Vec<Range<usize>>,
    pub(super) revealed_headers: Vec<(usize, Range<usize>)>,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn plan_details<'a>(
    blocks: &[DetailsBlock],
    window: &Range<usize>,
    ctx: Option<&DetailsContext<'_>>,
    reveal_cursor: usize,
    selected: &Range<usize>,
    matches: &[Range<usize>],
    active_match: Option<&Range<usize>>,
    limit: u16,
) -> PlannedDetails<'a> {
    let empty = HashMap::new();
    let overrides = ctx.map_or(&empty, |c| c.open);
    let revealed_tag = ctx.and_then(|c| c.revealed);
    let mut spans = Vec::new();
    let mut hidden_ranges = Vec::new();
    let mut revealed_headers = Vec::new();
    let mut collapsed_until = 0usize;

    for block in blocks {
        if block.range.start < collapsed_until {
            continue;
        }
        let open = is_details_open(overrides, block);
        if !open {
            if block.range.start >= window.start && block.range.end <= window.end {
                collapsed_until = collapsed_until.max(block.range.end);
                hidden_ranges.push(block.range.clone());
                let is_selected = !selected.is_empty()
                    && selected.start < block.range.end
                    && block.range.start < selected.end;
                let is_matched = has_match(matches, block.range.clone());
                let row = build_header_row(
                    block.open_tag.start,
                    block.default_open,
                    false,
                    &block.summary,
                    block.range.start,
                    block.range.end,
                    limit,
                    is_selected,
                    is_matched,
                    false,
                );
                spans.push(PlannedDetailsSpan {
                    range: block.range.clone(),
                    preview_only: false,
                    row,
                });
            }
            continue;
        }

        if let Some(header) = &block.header {
            if header.start >= window.start && header.end <= window.end {
                let explicitly_revealed = revealed_tag == Some(block.open_tag.start)
                    && (header.start..=header.end).contains(&reveal_cursor);
                let cursor_inside = header.start < reveal_cursor && reveal_cursor <= header.end;
                let match_in_header = overlaps_active(active_match, header.start, header.end);
                let revealed = explicitly_revealed || cursor_inside || match_in_header;
                if revealed {
                    revealed_headers.push((block.open_tag.start, header.clone()));
                } else {
                    let is_selected = !selected.is_empty()
                        && selected.start < header.end
                        && header.start < selected.end;
                    let is_matched = has_match(matches, header.clone());
                    let row = build_header_row(
                        block.open_tag.start,
                        block.default_open,
                        true,
                        &block.summary,
                        header.start,
                        header.end,
                        limit,
                        is_selected,
                        is_matched,
                        false,
                    );
                    spans.push(PlannedDetailsSpan {
                        range: header.clone(),
                        preview_only: false,
                        row,
                    });
                }
            }
        } else if block.range.start >= window.start && block.range.end <= window.end {
            // Single-line `<details>` blocks keep their raw text editable while
            // expanded and show a clickable twisty row right above so the user
            // can collapse them again.
            let is_selected = !selected.is_empty()
                && selected.start < block.range.end
                && block.range.start < selected.end;
            let is_matched = has_match(matches, block.range.clone());
            let row = build_header_row(
                block.open_tag.start,
                block.default_open,
                true,
                &block.summary,
                block.range.start,
                block.range.end,
                limit,
                is_selected,
                is_matched,
                true,
            );
            spans.push(PlannedDetailsSpan {
                range: block.range.start..block.range.start,
                preview_only: true,
                row,
            });
        }

        if let Some(footer) = &block.footer
            && footer.start >= window.start
            && footer.end <= window.end
        {
            let revealed = (footer.start..=footer.end).contains(&reveal_cursor)
                || overlaps_active(active_match, footer.start, footer.end);
            if !revealed {
                let is_selected = !selected.is_empty()
                    && selected.start < footer.end
                    && footer.start < selected.end;
                let is_matched = has_match(matches, footer.clone());
                let row = build_footer_row(
                    block.open_tag.start,
                    footer.start,
                    footer.end,
                    limit,
                    is_selected,
                    is_matched,
                );
                spans.push(PlannedDetailsSpan {
                    range: footer.clone(),
                    preview_only: false,
                    row,
                });
            }
        }
    }

    spans.sort_by_key(|span| (span.range.start, usize::from(!span.preview_only)));
    PlannedDetails {
        spans,
        hidden_ranges,
        revealed_headers,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_header_row<'a>(
    open_tag_start: usize,
    default_open: bool,
    open: bool,
    summary: &str,
    start: usize,
    end: usize,
    limit: u16,
    selected: bool,
    matched: bool,
    preview_only: bool,
) -> Row<'a> {
    let text_budget = limit.saturating_sub(2);
    let (text, text_width) = if text_budget > 0 {
        truncate_to_width(summary, text_budget)
    } else {
        (String::new(), 0)
    };
    let width = (2 + text_width).min(limit).max(1);
    let mut row = Row::new(None, false, 0, 0);
    row.width = width;
    row.end = end;
    row.preview_only = preview_only;
    row.glyphs.push(Glyph {
        text: "",
        x: 0,
        offset: start,
        modifiers: Modifier::empty(),
        foreground: Color::Reset,
        selected,
        matched,
    });
    row.details_row = Some(DetailsRow::Header {
        open_tag_start,
        default_open,
        open,
        text,
        selected,
        matched,
    });
    row
}

fn build_footer_row<'a>(
    open_tag_start: usize,
    start: usize,
    end: usize,
    limit: u16,
    selected: bool,
    matched: bool,
) -> Row<'a> {
    let width = 4u16.min(limit).max(1);
    let mut row = Row::new(None, false, 0, 0);
    row.width = width;
    row.end = end;
    row.glyphs.push(Glyph {
        text: "",
        x: 0,
        offset: start,
        modifiers: Modifier::empty(),
        foreground: Color::Reset,
        selected,
        matched,
    });
    row.details_row = Some(DetailsRow::Footer {
        open_tag_start,
        selected,
        matched,
    });
    row
}
