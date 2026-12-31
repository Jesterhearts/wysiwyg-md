use md_syntax::Alignment;
use md_syntax::SyntaxNode;
use md_syntax::TextRange;
use md_syntax::block::count_table_row_cells;
use unicode_width::UnicodeWidthStr;

use super::render::Renderer;

/// Maximum total cells (`rows * cols`) to expand when padding a table.
const MAX_FORMATTED_TABLE_CELLS: usize = 65_536;

/// Maximum output byte budget for a single formatted table.
const MAX_FORMATTED_TABLE_BYTES: usize = 2 * 1024 * 1024;

/// Minimum byte budget below which the relative expansion factor is not capped.
const TABLE_EXPANSION_FLOOR_BYTES: usize = 64 * 1024;

/// Maximum ratio of padded output bytes to original table bytes once above
/// [`TABLE_EXPANSION_FLOOR_BYTES`].
const MAX_TABLE_EXPANSION_FACTOR: usize = 8;

/// Renders a GFM pipe table matching `mdformat-gfm` (`mdformat-tables`).
///
/// Preserves the original table lines verbatim when any body row contains more
/// cells than the header column count (preventing silent truncation) or when
/// rectangular padding would cause excessive memory growth on sparse tables.
pub(super) fn render_table(
    renderer: &Renderer<'_>,
    source: &str,
    alignments: &[Alignment],
    header: &SyntaxNode,
    delimiter_range: TextRange,
    body_rows: &[SyntaxNode],
) -> String {
    let col_count = alignments.len();
    if col_count == 0 {
        return String::new();
    }

    let total_rows = 1usize.saturating_add(body_rows.len());
    let exceeds_cell_budget = total_rows.saturating_mul(col_count) > MAX_FORMATTED_TABLE_CELLS;
    let has_excess_cells = body_rows
        .iter()
        .any(|row| count_table_row_cells(row.range().slice(source)) > col_count);
    if exceeds_cell_budget || has_excess_cells {
        return preserve_raw_table(source, header, delimiter_range, body_rows);
    }

    let mut rendered_rows: Vec<Vec<String>> = Vec::with_capacity(total_rows);
    rendered_rows.push(render_row_cells(renderer, header, col_count));
    for row in body_rows {
        rendered_rows.push(render_row_cells(renderer, row, col_count));
    }

    let widths: Vec<usize> = (0..col_count)
        .map(|col| {
            rendered_rows
                .iter()
                .map(|row| row[col].width())
                .max()
                .unwrap_or(0)
                .max(3)
        })
        .collect();

    let raw_table_bytes = raw_table_byte_len(source, header, delimiter_range, body_rows);
    let formatted_total_bytes = formatted_table_byte_len(&rendered_rows, &widths);
    let relative_budget = raw_table_bytes
        .saturating_mul(MAX_TABLE_EXPANSION_FACTOR)
        .max(TABLE_EXPANSION_FLOOR_BYTES);
    if formatted_total_bytes > MAX_FORMATTED_TABLE_BYTES || formatted_total_bytes > relative_budget
    {
        return preserve_raw_table(source, header, delimiter_range, body_rows);
    }

    let mut lines = Vec::with_capacity(2 + body_rows.len());
    lines.push(format_data_row(&rendered_rows[0], alignments, &widths));
    lines.push(format_delimiter_row(alignments, &widths));
    for row in &rendered_rows[1..] {
        lines.push(format_data_row(row, alignments, &widths));
    }
    lines.join("\n")
}

fn preserve_raw_table(
    source: &str,
    header: &SyntaxNode,
    delimiter_range: TextRange,
    body_rows: &[SyntaxNode],
) -> String {
    let mut raw_lines = Vec::with_capacity(2 + body_rows.len());
    raw_lines.push(header.range().slice(source).trim_end_matches(['\r', '\n']));
    raw_lines.push(delimiter_range.slice(source).trim_end_matches(['\r', '\n']));
    for row in body_rows {
        raw_lines.push(row.range().slice(source).trim_end_matches(['\r', '\n']));
    }
    raw_lines.join("\n")
}

fn formatted_table_byte_len(
    rendered_rows: &[Vec<String>],
    widths: &[usize],
) -> usize {
    let col_count = widths.len();
    // Each row has "| " + " | " * (col_count - 1) + " |" = col_count * 3 + 1.
    let row_frame_bytes = col_count.saturating_mul(3).saturating_add(1);
    let delimiter_row_bytes = widths
        .iter()
        .copied()
        .fold(row_frame_bytes, usize::saturating_add);
    let mut total = delimiter_row_bytes.saturating_add(rendered_rows.len());
    for row in rendered_rows {
        let mut row_bytes = row_frame_bytes;
        for (cell, &col_width) in row.iter().zip(widths.iter()) {
            let pad = col_width.saturating_sub(cell.width());
            row_bytes = row_bytes.saturating_add(cell.len()).saturating_add(pad);
        }
        total = total.saturating_add(row_bytes);
    }
    total
}

fn raw_table_byte_len(
    source: &str,
    header: &SyntaxNode,
    delimiter_range: TextRange,
    body_rows: &[SyntaxNode],
) -> usize {
    let mut total = header.range().slice(source).len() + delimiter_range.slice(source).len() + 2;
    for row in body_rows {
        total = total.saturating_add(row.range().slice(source).len() + 1);
    }
    total
}

fn render_row_cells(
    renderer: &Renderer<'_>,
    row: &SyntaxNode,
    col_count: usize,
) -> Vec<String> {
    let mut cells = Vec::with_capacity(col_count);
    for col in 0..col_count {
        let cell_text = row
            .table_cell(col)
            .zip(row.table_cell_inlines(col))
            .map(|(cell, inlines)| renderer.render_table_cell(cell.content, &inlines))
            .unwrap_or_default();
        cells.push(cell_text);
    }
    cells
}

fn format_data_row(
    cells: &[String],
    alignments: &[Alignment],
    widths: &[usize],
) -> String {
    let mut out = String::from("| ");
    for (idx, cell) in cells.iter().enumerate() {
        if idx > 0 {
            out.push_str(" | ");
        }
        let align = alignments.get(idx).copied().unwrap_or(Alignment::None);
        let width = widths[idx];
        pad_cell(&mut out, cell, width, align);
    }
    out.push_str(" |");
    out
}

fn format_delimiter_row(
    alignments: &[Alignment],
    widths: &[usize],
) -> String {
    let mut out = String::from("| ");
    for (idx, &align) in alignments.iter().enumerate() {
        if idx > 0 {
            out.push_str(" | ");
        }
        let width = widths[idx];
        let inner_dashes = width.saturating_sub(2);
        let left = match align {
            Alignment::Left | Alignment::Center => ':',
            Alignment::None | Alignment::Right => '-',
        };
        let right = match align {
            Alignment::Right | Alignment::Center => ':',
            Alignment::None | Alignment::Left => '-',
        };
        if inner_dashes == 0 && left == ':' && right == ':' {
            out.push_str(":-:");
        } else {
            out.push(left);
            for _ in 0..inner_dashes {
                out.push('-');
            }
            out.push(right);
        }
    }
    out.push_str(" |");
    out
}

fn pad_cell(
    out: &mut String,
    text: &str,
    width: usize,
    align: Alignment,
) {
    let text_width = text.width();
    let pad = width.saturating_sub(text_width);
    match align {
        Alignment::None | Alignment::Left => {
            out.push_str(text);
            push_spaces(out, pad);
        }
        Alignment::Right => {
            push_spaces(out, pad);
            out.push_str(text);
        }
        Alignment::Center => {
            let left_pad = pad / 2;
            let right_pad = pad - left_pad;
            push_spaces(out, left_pad);
            out.push_str(text);
            push_spaces(out, right_pad);
        }
    }
}

fn push_spaces(
    out: &mut String,
    count: usize,
) {
    for _ in 0..count {
        out.push(' ');
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatted_table_byte_len_matches_utf8_output_for_multibyte_and_combining_cells() {
        let rows = vec![
            vec!["\u{4E2D}\u{6587}".to_owned(), "a\u{0301}".to_owned()],
            vec!["x".to_owned(), "e\u{0301}\u{0302}".to_owned()],
        ];
        let alignments = [Alignment::Left, Alignment::Center];
        let widths = vec![4, 3];
        let rendered = [
            format_data_row(&rows[0], &alignments, &widths),
            format_delimiter_row(&alignments, &widths),
            format_data_row(&rows[1], &alignments, &widths),
        ]
        .join("\n");
        assert_eq!(formatted_table_byte_len(&rows, &widths), rendered.len());

        // 1,000 rows of 800 CJK characters exceed the 2 MiB UTF-8 byte budget
        // even though display width alone is under 2 MiB.
        let cjk_row = vec!["\u{4E2D}".repeat(800)];
        let cjk_rows = vec![cjk_row; 1_000];
        let cjk_widths = vec![1_600];
        assert!(formatted_table_byte_len(&cjk_rows, &cjk_widths) > MAX_FORMATTED_TABLE_BYTES);
    }
}
