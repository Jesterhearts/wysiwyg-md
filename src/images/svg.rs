use std::fs;
use std::io;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::sync::LazyLock;

use image::metadata::Orientation;
use resvg::tiny_skia;
use resvg::usvg;

use super::DecodeKey;
use super::decode::DecodeError;
use super::probe::ProbeError;
use super::probe::ProbedHeader;
use super::probe::SupportedFormat;

static SYSTEM_FONTS: LazyLock<usvg::FontdbResolver> = LazyLock::new(usvg::FontdbResolver::system);

pub(super) fn looks_like_svg(header: &[u8]) -> bool {
    if header.len() >= 2 && header[0] == 0x1F && header[1] == 0x8B {
        return true;
    }
    let body = header.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(header);
    let trimmed = body
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .map_or(&[][..], |idx| &body[idx..]);
    trimmed.starts_with(b"<")
}

fn no_external_images() -> usvg::ImageHrefResolver<'static> {
    usvg::ImageHrefResolver {
        // Block external file hrefs so SVG documents cannot read arbitrary
        // local files during probing or rendering; keep embedded data URIs.
        resolve_string: Box::new(|_, _, _| None),
        ..usvg::ImageHrefResolver::default()
    }
}

fn read_svg_bytes(file: &mut fs::File) -> Result<Vec<u8>, io::Error> {
    file.seek(SeekFrom::Start(0))?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)?;
    Ok(buf)
}

fn validate_svg_size(size: usvg::Size) -> Result<(u32, u32), &'static str> {
    let raw_w = size.width();
    let raw_h = size.height();
    if !raw_w.is_finite()
        || !raw_h.is_finite()
        || raw_w <= 0.0
        || raw_h <= 0.0
        || raw_w > u32::MAX as f32
        || raw_h > u32::MAX as f32
    {
        return Err("invalid SVG dimensions");
    }
    let width = raw_w.ceil() as u32;
    let height = raw_h.ceil() as u32;
    if width == 0 || height == 0 {
        return Err("invalid SVG dimensions");
    }
    Ok((width, height))
}

/// Probes SVG or SVGZ dimensions with font-free `usvg::Tree::from_data`.
///
/// Assumes trusted local SVG files: parsing the full SVG DOM once (without
/// scanning system fonts) matches `usvg` rendering on CSS rules, units,
/// entities, gzip-compressed `.svgz`, and inferred child bounds without fragile
/// root-tag heuristics.
pub(super) fn probe_svg(file: &mut fs::File) -> Result<ProbedHeader, ProbeError> {
    let bytes = read_svg_bytes(file).map_err(ProbeError::io_err)?;
    let opts = usvg::Options::default();
    // Default Resolvers uses NoFonts so header probing never scans system fonts
    // on the UI thread just to compute SVG viewport dimensions.
    let resolvers = usvg::Resolvers {
        image_href: no_external_images(),
        ..usvg::Resolvers::default()
    };
    let tree = usvg::Tree::from_data(&bytes, &opts, &resolvers)
        .map_err(|err| ProbeError::format(format!("invalid SVG: {err}")))?;
    let (width, height) = validate_svg_size(tree.size()).map_err(ProbeError::format)?;
    Ok(ProbedHeader {
        width,
        height,
        orientation: Orientation::NoTransforms,
        format: SupportedFormat::Svg,
    })
}

pub(super) fn decode_svg_canvas(
    file: &mut fs::File,
    key: &DecodeKey,
) -> Result<Vec<u8>, DecodeError> {
    let bytes = read_svg_bytes(file).map_err(|err| DecodeError::Failed(err.to_string()))?;
    let y_offset = if key.center_y {
        key.canvas_h.saturating_sub(key.draw_h) / 2
    } else {
        0
    };
    render_svg_bytes_to_canvas(
        &bytes,
        key.canvas_w,
        key.canvas_h,
        key.draw_w,
        key.draw_h,
        y_offset,
    )
}

pub(super) fn render_svg_bytes_to_canvas(
    bytes: &[u8],
    canvas_w: u32,
    canvas_h: u32,
    draw_w: u32,
    draw_h: u32,
    y_offset: u32,
) -> Result<Vec<u8>, DecodeError> {
    let opts = usvg::Options::default();
    let resolvers = usvg::Resolvers {
        image_href: no_external_images(),
        font: &*SYSTEM_FONTS,
    };
    let tree = usvg::Tree::from_data(bytes, &opts, &resolvers)
        .map_err(|err| DecodeError::Failed(format!("invalid SVG: {err}")))?;
    let tree_size = tree.size();
    validate_svg_size(tree_size).map_err(|msg| DecodeError::Failed(msg.into()))?;
    let mut pixmap = tiny_skia::Pixmap::new(draw_w, draw_h)
        .ok_or_else(|| DecodeError::Failed("invalid SVG render size".into()))?;
    let sx = draw_w as f32 / tree_size.width();
    let sy = draw_h as f32 / tree_size.height();
    let transform = tiny_skia::Transform::from_scale(sx, sy);
    resvg::render(&tree, transform, &mut pixmap.as_mut());

    let canvas_w = canvas_w as usize;
    let canvas_h = canvas_h as usize;
    let draw_w = draw_w as usize;
    let draw_h = draw_h as usize;
    let mut canvas = vec![0u8; canvas_w * canvas_h * 4];
    let y_offset = (y_offset as usize).min(canvas_h.saturating_sub(draw_h));
    let pixels = pixmap.pixels();
    for y in 0..draw_h {
        let dst_row = (y + y_offset) * canvas_w * 4;
        for x in 0..draw_w {
            let color = pixels[y * draw_w + x].demultiply();
            let dst = dst_row + x * 4;
            canvas[dst] = color.red();
            canvas[dst + 1] = color.green();
            canvas[dst + 2] = color.blue();
            canvas[dst + 3] = color.alpha();
        }
    }
    Ok(canvas)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use crate::images::CellSize;
    use crate::images::FallbackImage;
    use crate::images::FallbackKind;
    use crate::images::ImageDisplay;
    use crate::images::ImageMode;
    use crate::images::ImageStore;
    use crate::images::local_image_open_target;
    use crate::images::probe::probe_dimensions;
    use crate::images::source::validate_local_open_target;
    use crate::markdown::HtmlDimension;
    use crate::markdown::ImageSizeHint;

    #[test]
    fn probes_renders_and_validates_svg_images() {
        let dir = tempfile::tempdir().unwrap();

        // 1. Basic SVG with explicit size and semi-transparent fill tests
        //    straight RGBA alpha demultiplication.
        let svg_path = dir.path().join("badge.svg");
        fs::write(
            &svg_path,
            "\u{FEFF}<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <svg xmlns=\"http://www.w3.org/2000/svg\" width=\"20\" height=\"40\">\
             <rect width=\"20\" height=\"40\" fill=\"rgba(0, 128, 255, 0.5)\"/>\
             </svg>",
        )
        .unwrap();
        assert_eq!(probe_dimensions(&svg_path).unwrap(), (20, 40));

        let mut store = ImageStore::synchronous();
        store.begin_frame();
        let display = store.resolve(
            "badge.svg",
            "badge",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (80, 24),
            CellSize {
                width: 10,
                height: 20,
            },
            true,
        );
        store.end_frame();
        let ImageDisplay::Ready(ready) = display else {
            panic!("expected ready SVG, got {display:?}");
        };
        assert_eq!((ready.cols, ready.rows), (2, 2));
        assert_eq!((ready.px_w, ready.px_h), (20, 40));
        let (w, h, rgba, _) = store.image_data(ready.id).unwrap();
        assert_eq!((w, h), (20, 40));
        // Straight (demultiplied) RGBA pixel at center should be close to (0,
        // 128, 255, 128), not premultiplied (~0, 64, 128, 128).
        let center = (20 * 20 + 10) * 4;
        assert_eq!(rgba[center], 0);
        assert!((i16::from(rgba[center + 1]) - 128).abs() <= 2);
        assert!((i16::from(rgba[center + 2]) - 255).abs() <= 2);
        assert!((i16::from(rgba[center + 3]) - 128).abs() <= 2);

        // 2. ViewBox-only SVG with HTML width hint renders at requested vector
        //    dimensions.
        let vb_path = dir.path().join("icon.svg");
        fs::write(
            &vb_path,
            "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 10 10\"><rect width=\"10\" \
             height=\"10\" fill=\"#00ff00\"/></svg>",
        )
        .unwrap();
        assert_eq!(probe_dimensions(&vb_path).unwrap(), (10, 10));
        store.begin_frame();
        let scaled = store.resolve(
            "icon.svg",
            "icon",
            ImageSizeHint {
                width: Some(HtmlDimension::Pixels(40)),
                height: None,
            },
            ImageMode::Block,
            Some(dir.path()),
            (80, 24),
            CellSize {
                width: 10,
                height: 20,
            },
            true,
        );
        store.end_frame();
        let ImageDisplay::Ready(scaled_img) = scaled else {
            panic!("expected ready scaled SVG, got {scaled:?}");
        };
        assert_eq!((scaled_img.cols, scaled_img.rows), (4, 2));
        let (_, _, rgba, _) = store.image_data(scaled_img.id).unwrap();
        assert_eq!(&rgba[0..4], &[0, 255, 0, 255]);

        // 3. Inline SVG renders on one row with centered pixels.
        store.begin_frame();
        let inline = store.resolve(
            "icon.svg",
            "icon",
            ImageSizeHint::default(),
            ImageMode::Inline,
            Some(dir.path()),
            (80, 24),
            CellSize {
                width: 10,
                height: 20,
            },
            true,
        );
        store.end_frame();
        assert!(matches!(inline, ImageDisplay::Ready(r) if r.rows == 1 && r.cols == 1));

        // 4. External file references inside SVG are ignored (not loaded from
        //    disk).
        let secret_png = dir.path().join("secret.png");
        image::RgbaImage::from_pixel(10, 10, image::Rgba([255, 0, 0, 255]))
            .save(&secret_png)
            .unwrap();
        let ext_svg = dir.path().join("external.svg");
        fs::write(
            &ext_svg,
            "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"10\" height=\"10\"><image \
             href=\"secret.png\" width=\"10\" height=\"10\"/></svg>",
        )
        .unwrap();
        store.begin_frame();
        let ext_disp = store.resolve(
            "external.svg",
            "ext",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (80, 24),
            CellSize {
                width: 10,
                height: 20,
            },
            true,
        );
        store.end_frame();
        let ImageDisplay::Ready(ext_img) = ext_disp else {
            panic!("expected external-ref SVG to render empty canvas");
        };
        let (_, _, rgba, _) = store.image_data(ext_img.id).unwrap();
        assert!(rgba.iter().all(|&b| b == 0));

        // 5. Invalid XML/SVG fails cleanly with FallbackKind::Error.
        let bad_svg = dir.path().join("broken.svg");
        fs::write(&bad_svg, "<html><body>not an svg</body></html>").unwrap();
        store.begin_frame();
        let bad = store.resolve(
            "broken.svg",
            "broken",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (80, 24),
            CellSize::default(),
            true,
        );
        store.end_frame();
        assert!(matches!(
            bad,
            ImageDisplay::Fallback(FallbackImage {
                kind: FallbackKind::Error,
                ..
            })
        ));

        // 6. Open-target validation accepts valid SVG and rejects mismatched or
        //    invalid files.
        assert!(local_image_open_target("badge.svg", Some(dir.path())).is_some());
        assert!(validate_local_open_target(&svg_path).is_ok());
        assert!(validate_local_open_target(&bad_svg).is_err());
        let fake_svg = dir.path().join("fake.svg");
        fs::copy(&secret_png, &fake_svg).unwrap();
        assert!(validate_local_open_target(&fake_svg).is_err());

        // 7. Font-free `usvg` probing handles stylesheet overrides and child
        //    bounding-box sizes accurately on first load.
        let style_svg = dir.path().join("style_size.svg");
        fs::write(
            &style_svg,
            "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"10em\" height=\"5em\" \
             font-size=\"0\"><style>svg { font-size: 16px; }</style></svg>",
        )
        .unwrap();
        assert_eq!(probe_dimensions(&style_svg).unwrap(), (160, 80));

        let no_vb_svg = dir.path().join("rect_only.svg");
        fs::write(
            &no_vb_svg,
            "<svg xmlns=\"http://www.w3.org/2000/svg\"><rect width=\"200\" height=\"50\" \
             fill=\"#ff0000\"/></svg>",
        )
        .unwrap();
        assert_eq!(probe_dimensions(&no_vb_svg).unwrap(), (200, 50));
    }
}
