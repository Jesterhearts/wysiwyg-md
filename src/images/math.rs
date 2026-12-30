use ratex_layout::LayoutOptions;
use ratex_svg::SvgColorSyntax;
use ratex_svg::SvgOptions;
use ratex_types::Color;
use ratex_types::DisplayList;
use ratex_types::MathStyle;

use super::CellSize;
use super::DecodeKey;
use super::DisplayLayout;
use super::ImageMode;
use super::MAX_CACHED_BYTES;
use super::decode::DecodeError;
use super::decode::MAX_BLOCK_ROWS;
use super::svg::render_svg_bytes_to_canvas;
use super::types::MathDecodeSource;

const MAX_MATH_BYTES: usize = 16 * 1024;
const MAX_MATH_EM: f64 = 1000.0;
const INLINE_EM_SCALE: f64 = 0.72;
const INLINE_PAD_SCALE: f64 = 0.05;
const INLINE_BASELINE_RATIO: f64 = 0.78;
const BLOCK_EM_SCALE: f64 = 1.0;
const BLOCK_PAD_SCALE: f64 = 0.25;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct MathMetrics {
    pub(super) width_em: f64,
    pub(super) height_em: f64,
    pub(super) depth_em: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct MathLayout {
    pub(super) display: DisplayLayout,
    pub(super) font_size_milli: u32,
    pub(super) padding_milli: u32,
    pub(super) y_offset: u32,
}

pub(super) fn math_ink_color(ink: [u8; 3]) -> Color {
    Color::rgb(
        f32::from(ink[0]) / 255.0,
        f32::from(ink[1]) / 255.0,
        f32::from(ink[2]) / 255.0,
    )
}

fn sanitize_math_error(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "invalid math syntax".into()
    } else {
        trimmed.to_owned()
    }
}

fn layout_math_display_list(
    latex: &str,
    display: bool,
    color: Color,
) -> Result<DisplayList, String> {
    if latex.trim().is_empty() {
        return Err("empty math expression".into());
    }
    if latex.len() > MAX_MATH_BYTES {
        return Err("math expression exceeds size limit".into());
    }
    let ast = ratex_parser::parse(latex).map_err(|err| sanitize_math_error(&err.to_string()))?;
    let style = if display {
        MathStyle::Display
    } else {
        MathStyle::Text
    };
    let options = LayoutOptions::default().with_style(style).with_color(color);
    let layout_box = ratex_layout::layout(&ast, &options);
    ratex_layout::validate_layout(&layout_box).map_err(|err| sanitize_math_error(&err))?;
    let list = ratex_layout::to_display_list(&layout_box);
    let total_h = list.height + list.depth;
    if !list.width.is_finite()
        || !list.height.is_finite()
        || !list.depth.is_finite()
        || list.width <= 0.0
        || total_h <= 0.0
        || list.width > MAX_MATH_EM
        || total_h > MAX_MATH_EM
    {
        return Err("invalid math dimensions".into());
    }
    Ok(list)
}

pub(super) fn probe_math(
    latex: &str,
    display: bool,
) -> Result<MathMetrics, String> {
    let list = layout_math_display_list(latex, display, Color::BLACK)?;
    Ok(MathMetrics {
        width_em: list.width,
        height_em: list.height,
        depth_em: list.depth,
    })
}

pub(super) fn compute_math_layout(
    metrics: MathMetrics,
    mode: ImageMode,
    viewport: (u16, u16),
    cell: CellSize,
) -> MathLayout {
    let cell_w = u32::from(cell.width.max(1));
    let cell_h = u32::from(cell.height.max(1));
    let limit_cols = viewport.0.saturating_sub(1).max(1);
    let max_cols = limit_cols;
    let max_rows = match mode {
        ImageMode::Inline => 1,
        ImageMode::Block => {
            let sixty_pct = (u32::from(viewport.1) * 60 / 100) as u16;
            sixty_pct.clamp(4, MAX_BLOCK_ROWS).min(viewport.1.max(1))
        }
    };
    let max_px_w = u32::from(max_cols) * cell_w;
    let max_px_h = u32::from(max_rows) * cell_h;

    let (font_size, padding) = match mode {
        ImageMode::Inline => (
            (f64::from(cell_h) * INLINE_EM_SCALE).max(1.0),
            (f64::from(cell_h) * INLINE_PAD_SCALE).max(1.0),
        ),
        ImageMode::Block => (
            (f64::from(cell_h) * BLOCK_EM_SCALE).max(1.0),
            (f64::from(cell_h) * BLOCK_PAD_SCALE).max(4.0),
        ),
    };

    let svg_w = (metrics.width_em * font_size + 2.0 * padding).max(1.0);
    let svg_h = ((metrics.height_em + metrics.depth_em) * font_size + 2.0 * padding).max(1.0);

    let scale = (f64::from(max_px_w) / svg_w)
        .min(f64::from(max_px_h) / svg_h)
        .min(1.0);
    let mut draw_w = (svg_w * scale).round().clamp(1.0, f64::from(max_px_w)) as u32;
    let mut draw_h = (svg_h * scale).round().clamp(1.0, f64::from(max_px_h)) as u32;
    let mut cols = draw_w.div_ceil(cell_w).clamp(1, u32::from(max_cols)) as u16;
    let mut rows = match mode {
        ImageMode::Inline => 1,
        ImageMode::Block => draw_h.div_ceil(cell_h).clamp(1, u32::from(max_rows)) as u16,
    };
    let mut canvas_w = u32::from(cols) * cell_w;
    let mut canvas_h = u32::from(rows) * cell_h;

    let max_canvas_bytes = MAX_CACHED_BYTES as u64;
    let canvas_bytes = |w: u32, h: u32| u64::from(w) * u64::from(h) * 4;
    if canvas_bytes(canvas_w, canvas_h) > max_canvas_bytes {
        let mut factor = (max_canvas_bytes as f64 / canvas_bytes(canvas_w, canvas_h) as f64).sqrt();
        loop {
            let next_w = ((f64::from(draw_w) * factor).floor() as u32).clamp(1, draw_w);
            let next_h = ((f64::from(draw_h) * factor).floor() as u32).clamp(1, draw_h);
            let next_cols = next_w.div_ceil(cell_w).clamp(1, u32::from(max_cols)) as u16;
            let next_rows = match mode {
                ImageMode::Inline => 1,
                ImageMode::Block => next_h.div_ceil(cell_h).clamp(1, u32::from(max_rows)) as u16,
            };
            let next_cw = u32::from(next_cols) * cell_w;
            let next_ch = u32::from(next_rows) * cell_h;
            if canvas_bytes(next_cw, next_ch) <= max_canvas_bytes
                || (next_cols == 1 && next_rows == 1)
                || factor < 1e-6
            {
                draw_w = next_w;
                draw_h = next_h;
                cols = next_cols;
                rows = next_rows;
                canvas_w = next_cw;
                canvas_h = next_ch;
                break;
            }
            factor *= 0.95;
        }
    }

    let draw_w = draw_w.min(canvas_w);
    let draw_h = draw_h.min(canvas_h);
    let y_offset = match mode {
        ImageMode::Inline => {
            // Align the equation baseline with monospace text baseline so
            // short symbols like $x$ do not float near the top of the row.
            let eff_scale = f64::from(draw_h) / svg_h;
            let svg_baseline_y = padding + metrics.height_em * font_size;
            let scaled_baseline = svg_baseline_y * eff_scale;
            let cell_baseline_y = f64::from(canvas_h) * INLINE_BASELINE_RATIO;
            let max_y = canvas_h.saturating_sub(draw_h);
            (cell_baseline_y - scaled_baseline)
                .round()
                .clamp(0.0, f64::from(max_y)) as u32
        }
        ImageMode::Block => canvas_h.saturating_sub(draw_h) / 2,
    };

    MathLayout {
        display: DisplayLayout {
            cols,
            rows,
            canvas_w,
            canvas_h,
            draw_w,
            draw_h,
        },
        font_size_milli: (font_size * 1000.0).round().max(1.0) as u32,
        padding_milli: (padding * 1000.0).round().max(0.0) as u32,
        y_offset,
    }
}

pub(super) fn render_math_svg(
    latex: &str,
    display: bool,
    ink: [u8; 3],
    font_size: f64,
    padding: f64,
) -> Result<String, String> {
    let list = layout_math_display_list(latex, display, math_ink_color(ink))?;
    let opts = SvgOptions {
        font_size,
        padding,
        stroke_width: (font_size * 0.04).clamp(1.0, 2.5),
        embed_glyphs: true,
        font_dir: String::new(),
    };
    Ok(ratex_svg::render_to_svg_with_color_syntax(
        &list,
        &opts,
        SvgColorSyntax::Rgb,
    ))
}

pub(super) fn render_math_canvas(
    source: &MathDecodeSource,
    key: &DecodeKey,
    max_alloc: u64,
) -> Result<Vec<u8>, DecodeError> {
    let font_size = f64::from(source.font_size_milli) / 1000.0;
    let padding = f64::from(source.padding_milli) / 1000.0;
    let svg = render_math_svg(
        &source.latex,
        source.display,
        source.ink,
        font_size,
        padding,
    )
    .map_err(|message| DecodeError {
        message,
        is_io: false,
        changed: false,
        allow_open: false,
    })?;
    render_svg_bytes_to_canvas(
        svg.as_bytes(),
        key.canvas_w,
        key.canvas_h,
        key.draw_w,
        key.draw_h,
        source.y_offset,
        max_alloc,
    )
}

#[cfg(test)]
mod tests {
    use super::MAX_MATH_BYTES;
    use super::compute_math_layout;
    use super::probe_math;
    use super::render_math_svg;
    use crate::images::CellSize;
    use crate::images::FallbackImage;
    use crate::images::FallbackKind;
    use crate::images::ImageDisplay;
    use crate::images::ImageMode;
    use crate::images::ImageStore;
    use crate::terminal::TerminalTheme;

    fn average_opaque_rgb(rgba: &[u8]) -> (f64, f64, f64, usize) {
        let mut r_sum = 0u64;
        let mut g_sum = 0u64;
        let mut b_sum = 0u64;
        let mut count = 0usize;
        for px in rgba.as_chunks::<4>().0 {
            if px[3] > 200 {
                r_sum += u64::from(px[0]);
                g_sum += u64::from(px[1]);
                b_sum += u64::from(px[2]);
                count += 1;
            }
        }
        assert!(count > 0, "expected visible opaque ink pixels");
        (
            r_sum as f64 / count as f64,
            g_sum as f64 / count as f64,
            b_sum as f64 / count as f64,
            count,
        )
    }

    #[test]
    fn renders_inline_and_display_math_svgs_with_dark_and_light_themes() {
        let cell = CellSize {
            width: 10,
            height: 20,
        };
        let mut store = ImageStore::synchronous();

        // 1. Inline math produces a standalone path SVG and bright ink on dark
        //    theme, dark ink on light theme.
        let svg_dark = render_math_svg(
            "E = mc^2",
            false,
            crate::theme::default_math_ink(TerminalTheme::Dark),
            14.4,
            1.0,
        )
        .unwrap();
        assert!(svg_dark.starts_with("<svg "));
        assert!(svg_dark.contains("<path"));
        assert!(!svg_dark.contains("<text"));

        store.begin_frame();
        let dark_inline = store.resolve_math(
            "E = mc^2",
            false,
            ImageMode::Inline,
            (80, 24),
            cell,
            true,
            TerminalTheme::Dark,
        );
        let light_inline = store.resolve_math(
            "E = mc^2",
            false,
            ImageMode::Inline,
            (80, 24),
            cell,
            true,
            TerminalTheme::Light,
        );
        store.end_frame();

        let ImageDisplay::Ready(dark_img) = dark_inline else {
            panic!("expected ready dark inline math, got {dark_inline:?}");
        };
        let ImageDisplay::Ready(light_img) = light_inline else {
            panic!("expected ready light inline math, got {light_inline:?}");
        };
        assert_eq!(dark_img.rows, 1);
        assert_eq!(light_img.rows, 1);
        assert_ne!(dark_img.id, light_img.id);
        assert_eq!(dark_img.caption, None);
        assert_eq!(dark_img.open_target, None);

        let (_, _, dark_rgba, _) = store.image_data(dark_img.id).unwrap();
        let (_, _, light_rgba, _) = store.image_data(light_img.id).unwrap();
        let (dr, dg, db, _) = average_opaque_rgb(dark_rgba);
        let (lr, lg, lb, _) = average_opaque_rgb(light_rgba);
        assert!(
            dr > 200.0 && dg > 200.0 && db > 200.0,
            "dark theme ink should be light"
        );
        assert!(
            lr < 50.0 && lg < 50.0 && lb < 50.0,
            "light theme ink should be dark"
        );
        // Corner pixel stays transparent so terminal background shows through.
        assert_eq!(dark_rgba[3], 0);

        // 2. Explicit LaTeX color commands remain colored in both themes.
        store.begin_frame();
        let colored = store.resolve_math(
            r"\color{red}{x}",
            false,
            ImageMode::Inline,
            (80, 24),
            cell,
            true,
            TerminalTheme::Dark,
        );
        store.end_frame();
        let ImageDisplay::Ready(colored_img) = colored else {
            panic!("expected ready colored math");
        };
        let (_, _, colored_rgba, _) = store.image_data(colored_img.id).unwrap();
        let (cr, cg, cb, _) = average_opaque_rgb(colored_rgba);
        assert!(
            cr > 200.0 && cg < 30.0 && cb < 30.0,
            "explicit red ink should stay red"
        );

        // 3. Display math renders multi-row with larger display-style layout.
        store.begin_frame();
        let display_eq = store.resolve_math(
            r"\sum_{i=1}^{n} \frac{1}{i^2} = \frac{\pi^2}{6}",
            true,
            ImageMode::Block,
            (80, 24),
            cell,
            true,
            TerminalTheme::Dark,
        );
        store.end_frame();
        let ImageDisplay::Ready(block_img) = display_eq else {
            panic!("expected ready display math, got {display_eq:?}");
        };
        assert!(
            block_img.rows >= 2,
            "display sum/fraction should span multiple rows"
        );
        assert!(block_img.cols >= 5);

        // 4. Caching reuses the exact same image id on repeated frames.
        store.begin_frame();
        let cached_again = store.resolve_math(
            "E = mc^2",
            false,
            ImageMode::Inline,
            (80, 24),
            cell,
            true,
            TerminalTheme::Dark,
        );
        store.end_frame();
        let ImageDisplay::Ready(cached_img) = cached_again else {
            panic!("expected cached math");
        };
        assert_eq!(cached_img.id, dark_img.id);
    }

    #[test]
    fn inline_math_baseline_aligns_and_allows_wide_formulas_past_16_cols() {
        let cell = CellSize {
            width: 10,
            height: 20,
        };
        let short_metrics = probe_math("x", false).unwrap();
        let short_layout = compute_math_layout(short_metrics, ImageMode::Inline, (80, 24), cell);
        assert_eq!(short_layout.display.rows, 1);
        assert!(
            short_layout.y_offset > 0,
            "short lowercase inline math should sit near text baseline, not top edge"
        );
        assert!(
            short_layout.y_offset + short_layout.display.draw_h <= short_layout.display.canvas_h
        );

        let wide_latex = r"\forall x \in \mathbb{R},\; f(x) = a_0 + a_1 x + a_2 x^2 + a_3 x^3";
        let wide_metrics = probe_math(wide_latex, false).unwrap();
        let wide_layout = compute_math_layout(wide_metrics, ImageMode::Inline, (80, 24), cell);
        assert_eq!(wide_layout.display.rows, 1);
        assert!(
            wide_layout.display.cols > 16,
            "wide inline math should not be capped at the 16-column inline image limit"
        );
        assert!(wide_layout.display.cols <= 79);
    }

    #[test]
    fn rejects_invalid_empty_and_oversized_math_cleanly() {
        let mut store = ImageStore::synchronous();
        let oversized = "x+".repeat(MAX_MATH_BYTES);
        for bad in ["", "   ", r"\frac{1}", r"\notarealcommand", &oversized] {
            store.begin_frame();
            let res = store.resolve_math(
                bad,
                true,
                ImageMode::Block,
                (80, 24),
                CellSize::default(),
                true,
                TerminalTheme::Dark,
            );
            store.end_frame();
            assert!(
                matches!(
                    res,
                    ImageDisplay::Fallback(FallbackImage {
                        kind: FallbackKind::Error,
                        open_target: None,
                        ..
                    })
                ),
                "expected error fallback for {bad:?}, got {res:?}"
            );
        }
    }
}
