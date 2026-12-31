use std::fs;
use std::io;
use std::io::BufReader;

use image::DynamicImage;
use image::ImageDecoder;
use image::ImageError;
use image::ImageReader;
use image::Limits;
use image::imageops::FilterType;

use super::CellSize;
use super::DecodeKey;
use super::DisplayLayout;
use super::ImageMode;
use super::math::render_math_canvas;
use super::probe::oriented_dimensions;
use super::source::file_stamp_from_meta;
use super::svg::decode_svg_canvas;
use super::types::DecodeSource;
use crate::markdown::HtmlDimension;
use crate::markdown::ImageSizeHint;

pub(super) const MAX_BLOCK_ROWS: u16 = 24;
const MAX_INLINE_COLS: u16 = 16;

#[derive(Debug)]
pub(super) enum DecodeError {
    Changed,
    Failed(String),
}

/// Decodes, resizes, and orients a local image into an RGBA canvas.
///
/// Assumes trusted local images rather than adversarial codecs or decompression
/// bombs: decode memory budgets and file, dimension, or pixel caps are
/// intentionally omitted (`Limits::no_limits()`), and JPEG uses `image`'s
/// default non-strict decoding (trusted local JPEGs are assumed complete rather
/// than checking for trailing EOI markers).
pub(super) fn decode_canvas(key: &DecodeKey) -> Result<Vec<u8>, DecodeError> {
    let file_src = match &key.source {
        DecodeSource::Math(math) => return render_math_canvas(math, key),
        DecodeSource::File(file_src) => file_src,
    };
    let io_err = |e: io::Error| DecodeError::Failed(e.to_string());
    let img_err = |e: ImageError| DecodeError::Failed(e.to_string());
    let mut file = fs::File::open(&file_src.stamp.path).map_err(io_err)?;
    let meta = file.metadata().map_err(io_err)?;
    if !meta.is_file() || meta.len() == 0 {
        return Err(DecodeError::Changed);
    }
    let opened_stamp = file_stamp_from_meta(file_src.stamp.path.clone(), &meta);
    if opened_stamp != file_src.stamp {
        return Err(DecodeError::Changed);
    }
    let Some(img_format) = file_src.format.to_image_format() else {
        return decode_svg_canvas(&mut file, key);
    };
    let mut reader = ImageReader::with_format(BufReader::new(file), img_format);
    reader.limits(Limits::no_limits());
    let decoder = reader.into_decoder().map_err(img_err)?;
    let (dec_w, dec_h) = decoder.dimensions();
    if dec_w == 0 || dec_h == 0 {
        return Err(DecodeError::Failed("zero image dimensions".into()));
    }
    // Resize in unrotated coordinates before applying EXIF orientation so
    // large rotated photos never allocate a full-resolution rotated copy.
    let (unrot_w, unrot_h) = oriented_dimensions(key.draw_w, key.draw_h, file_src.orientation);
    let image = DynamicImage::from_decoder(decoder).map_err(img_err)?;
    let mut rgba = image.into_rgba8();
    let resized = if rgba.width() == unrot_w && rgba.height() == unrot_h {
        rgba
    } else {
        let has_alpha = rgba.pixels().any(|p| p.0[3] < 255);
        if has_alpha {
            // Filter in premultiplied alpha so transparent pixels do not bleed
            // dark fringes into adjacent opaque edges.
            premultiply_rgba(&mut rgba);
            let mut out = image::imageops::resize(&rgba, unrot_w, unrot_h, FilterType::Triangle);
            unpremultiply_rgba(&mut out);
            out
        } else {
            image::imageops::resize(&rgba, unrot_w, unrot_h, FilterType::Triangle)
        }
    };
    // Apply the exact orientation decision computed during header probing so
    // geometry planning and pixel rendering always agree.
    let mut oriented = DynamicImage::ImageRgba8(resized);
    oriented.apply_orientation(file_src.orientation);
    let oriented = oriented.into_rgba8();
    let canvas_w = key.canvas_w as usize;
    let canvas_h = key.canvas_h as usize;
    let draw_w = key.draw_w as usize;
    let draw_h = key.draw_h as usize;
    if draw_w == canvas_w && draw_h == canvas_h {
        return Ok(oriented.into_raw());
    }
    let mut canvas = vec![0u8; canvas_w * canvas_h * 4];
    let y_offset = if key.center_y {
        canvas_h.saturating_sub(draw_h) / 2
    } else {
        0
    };
    let src = oriented.as_raw();
    let row_bytes = draw_w * 4;
    for y in 0..draw_h {
        let src_start = y * row_bytes;
        let dst_start = (y + y_offset) * canvas_w * 4;
        canvas[dst_start..dst_start + row_bytes]
            .copy_from_slice(&src[src_start..src_start + row_bytes]);
    }
    Ok(canvas)
}

fn premultiply_rgba(img: &mut image::RgbaImage) {
    for pixel in img.pixels_mut() {
        let a = u16::from(pixel.0[3]);
        if a == 255 {
            continue;
        }
        for channel in &mut pixel.0[..3] {
            *channel = ((u16::from(*channel) * a + 127) / 255) as u8;
        }
    }
}

fn unpremultiply_rgba(img: &mut image::RgbaImage) {
    for pixel in img.pixels_mut() {
        let a = u16::from(pixel.0[3]);
        if a == 0 {
            pixel.0[0] = 0;
            pixel.0[1] = 0;
            pixel.0[2] = 0;
        } else if a < 255 {
            for channel in &mut pixel.0[..3] {
                *channel = ((u16::from(*channel) * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
}

pub fn compute_display_layout(
    natural: (u32, u32),
    hint: ImageSizeHint,
    mode: ImageMode,
    viewport: (u16, u16),
    cell: CellSize,
) -> DisplayLayout {
    let cell_w = u32::from(cell.width.max(1));
    let cell_h = u32::from(cell.height.max(1));
    let limit_cols = viewport.0.saturating_sub(1).max(1);
    let max_cols = match mode {
        ImageMode::Block => limit_cols,
        ImageMode::Inline => limit_cols.min(MAX_INLINE_COLS),
    };
    let max_rows = match mode {
        ImageMode::Block => {
            let sixty_pct = (u32::from(viewport.1) * 60 / 100) as u16;
            sixty_pct.clamp(4, MAX_BLOCK_ROWS).min(viewport.1.max(1))
        }
        ImageMode::Inline => 1,
    };
    let max_px_w = u32::from(max_cols) * cell_w;
    let max_px_h = u32::from(max_rows) * cell_h;

    let nat_w = f64::from(natural.0.max(1));
    let nat_h = f64::from(natural.1.max(1));
    let resolve_dim = |dim: HtmlDimension, reference_px: u32| -> f64 {
        match dim {
            HtmlDimension::Pixels(px) => f64::from(px.max(1)),
            HtmlDimension::Percent(pct) => (f64::from(reference_px) * f64::from(pct) / 100.0)
                .round()
                .max(1.0),
        }
    };
    let (desired_w, desired_h) = match (hint.width, hint.height) {
        (Some(w), Some(h)) => (resolve_dim(w, max_px_w), resolve_dim(h, max_px_h)),
        (Some(w), None) => {
            let dw = resolve_dim(w, max_px_w);
            (dw, (dw * nat_h / nat_w).max(1.0))
        }
        (None, Some(h)) => {
            let dh = resolve_dim(h, max_px_h);
            ((dh * nat_w / nat_h).max(1.0), dh)
        }
        (None, None) => (nat_w, nat_h),
    };
    // Never upscale past desired/natural size; shrink proportionally to fit.
    let scale = (f64::from(max_px_w) / desired_w)
        .min(f64::from(max_px_h) / desired_h)
        .min(1.0);
    let mut draw_w = (desired_w * scale).round().clamp(1.0, f64::from(max_px_w)) as u32;
    let mut draw_h = (desired_h * scale).round().clamp(1.0, f64::from(max_px_h)) as u32;
    let mut cols = draw_w.div_ceil(cell_w).clamp(1, u32::from(max_cols)) as u16;
    let mut rows = match mode {
        ImageMode::Inline => 1,
        ImageMode::Block => draw_h.div_ceil(cell_h).clamp(1, u32::from(max_rows)) as u16,
    };
    let mut canvas_w = u32::from(cols) * cell_w;
    let mut canvas_h = u32::from(rows) * cell_h;

    // Fit a single preview canvas inside the decode cache budget so large
    // HiDPI cell grids downscale proportionally instead of staying permanently
    // deferred.
    let max_canvas_bytes = super::MAX_CACHED_BYTES as u64;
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

    DisplayLayout {
        cols,
        rows,
        canvas_w,
        canvas_h,
        draw_w: draw_w.min(canvas_w),
        draw_h: draw_h.min(canvas_h),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use image::metadata::Orientation;

    use super::compute_display_layout;
    use super::decode_canvas;
    use crate::images::CellSize;
    use crate::images::DecodeKey;
    use crate::images::ImageDisplay;
    use crate::images::ImageMode;
    use crate::images::ImageStore;
    use crate::images::MAX_CACHED_BYTES;
    use crate::images::probe::SupportedFormat;
    use crate::images::probe::probe_dimensions;
    use crate::images::probe::probe_header;
    use crate::images::source::file_stamp;
    use crate::images::source::validate_local_open_target;
    use crate::images::types::DecodeSource;
    use crate::images::types::FileDecodeSource;
    use crate::markdown::ImageSizeHint;

    fn build_exif_rotate90_app1() -> Vec<u8> {
        // Minimal little-endian TIFF EXIF chunk with 1 IFD0 entry:
        // tag 0x0112 (Orientation), type 3 (SHORT), count 1, value 6
        // (Rotate90).
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&42u16.to_le_bytes());
        tiff.extend_from_slice(&8u32.to_le_bytes());
        tiff.extend_from_slice(&1u16.to_le_bytes());
        tiff.extend_from_slice(&0x0112u16.to_le_bytes());
        tiff.extend_from_slice(&3u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&6u16.to_le_bytes());
        tiff.extend_from_slice(&0u16.to_le_bytes());
        tiff.extend_from_slice(&0u32.to_le_bytes());

        let payload_len = 6 + tiff.len();
        let seg_len = (payload_len + 2) as u16;
        let mut app1 = Vec::new();
        app1.extend_from_slice(&[0xFF, 0xE1]);
        app1.extend_from_slice(&seg_len.to_be_bytes());
        app1.extend_from_slice(b"Exif\0\0");
        app1.extend_from_slice(&tiff);
        app1
    }

    #[test]
    fn computes_aspect_preserving_block_inline_and_hidpi_layouts() {
        let cell = CellSize {
            width: 10,
            height: 20,
        };
        let layout = compute_display_layout(
            (400, 200),
            ImageSizeHint::default(),
            ImageMode::Block,
            (80, 40),
            cell,
        );
        assert_eq!(layout.cols, 40);
        assert_eq!(layout.rows, 10);
        assert_eq!((layout.draw_w, layout.draw_h), (400, 200));
        assert_eq!((layout.canvas_w, layout.canvas_h), (400, 200));

        let icon = compute_display_layout(
            (16, 16),
            ImageSizeHint::default(),
            ImageMode::Block,
            (80, 40),
            cell,
        );
        assert_eq!(icon.cols, 2);
        assert_eq!(icon.rows, 1);
        assert_eq!((icon.draw_w, icon.draw_h), (16, 16));
        assert_eq!((icon.canvas_w, icon.canvas_h), (20, 20));

        let inline = compute_display_layout(
            (120, 40),
            ImageSizeHint::default(),
            ImageMode::Inline,
            (80, 40),
            cell,
        );
        assert_eq!(inline.rows, 1);
        assert_eq!(inline.cols, 6);
        assert_eq!((inline.draw_w, inline.draw_h), (60, 20));

        // A single large image on a high-DPI viewport scales down
        // proportionally so its RGBA canvas fits within MAX_CACHED_BYTES.
        let hidpi = compute_display_layout(
            (5040, 1657),
            ImageSizeHint::default(),
            ImageMode::Block,
            (128, 40),
            CellSize {
                width: 40,
                height: 72,
            },
        );
        let hidpi_bytes = u64::from(hidpi.canvas_w) * u64::from(hidpi.canvas_h) * 4;
        assert!(
            hidpi_bytes <= MAX_CACHED_BYTES as u64,
            "single-image canvas ({hidpi_bytes} B) must fit within MAX_CACHED_BYTES \
             ({MAX_CACHED_BYTES} B)"
        );
        assert!(hidpi.cols >= 1 && hidpi.rows >= 1);
    }

    #[test]
    fn jpeg_exif_orientation_rotates_probed_dimensions_and_decoded_pixels() {
        let dir = tempfile::tempdir().unwrap();
        // Landscape 40x20 JPEG: left half red, right half blue.
        let mut rgb = image::RgbImage::new(40, 20);
        for y in 0..20 {
            for x in 0..40 {
                let px = if x < 20 {
                    image::Rgb([255, 0, 0])
                } else {
                    image::Rgb([0, 0, 255])
                };
                rgb.put_pixel(x, y, px);
            }
        }
        let plain_path = dir.path().join("plain.jpg");
        rgb.save(&plain_path).unwrap();
        let raw_jpeg = fs::read(&plain_path).unwrap();
        assert_eq!(&raw_jpeg[..2], &[0xFF, 0xD8]);

        // Inject EXIF APP1 (Orientation=6, Rotate90 clockwise) right after SOI.
        let mut rotated_jpeg = Vec::new();
        rotated_jpeg.extend_from_slice(&raw_jpeg[..2]);
        rotated_jpeg.extend_from_slice(&build_exif_rotate90_app1());
        rotated_jpeg.extend_from_slice(&raw_jpeg[2..]);
        let rotated_path = dir.path().join("rotated.jpg");
        fs::write(&rotated_path, rotated_jpeg).unwrap();

        assert_eq!(probe_dimensions(&rotated_path).unwrap(), (20, 40));

        let mut store = ImageStore::synchronous();
        store.begin_frame();
        let display = store.resolve(
            "rotated.jpg",
            "Portrait",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        );
        store.end_frame();
        let ImageDisplay::Ready(ready) = display else {
            panic!("expected Ready image");
        };
        // After 90-degree clockwise rotation, the 40x20 landscape image is
        // 20x40 portrait: top half is red, bottom half is blue.
        assert!(ready.px_h > ready.px_w, "expected portrait canvas");
        let (w, h, rgba, _) = store.image_data(ready.id).unwrap();
        let top_idx = ((h / 4) * w + (w / 2)) as usize * 4;
        let bot_idx = ((3 * h / 4) * w + (w / 2)) as usize * 4;
        assert!(
            rgba[top_idx] > 200 && rgba[top_idx + 2] < 50,
            "expected red top half after Rotate90, got {:?}",
            &rgba[top_idx..top_idx + 4]
        );
        assert!(
            rgba[bot_idx + 2] > 200 && rgba[bot_idx] < 50,
            "expected blue bottom half after Rotate90, got {:?}",
            &rgba[bot_idx..bot_idx + 4]
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn file_decode_key(
        stamp: crate::images::source::FileStamp,
        format: SupportedFormat,
        orientation: Orientation,
        canvas_w: u32,
        canvas_h: u32,
        draw_w: u32,
        draw_h: u32,
        center_y: bool,
    ) -> DecodeKey {
        DecodeKey {
            source: DecodeSource::File(FileDecodeSource {
                stamp,
                format,
                orientation,
            }),
            canvas_w,
            canvas_h,
            draw_w,
            draw_h,
            center_y,
        }
    }

    #[test]
    fn decode_handles_16bit_png_resize_and_webp_exif_orientation() {
        let dir = tempfile::tempdir().unwrap();

        // 1. 16-bit RGBA PNG decodes cleanly to an RGBA8 canvas, and resizing
        //    produces the requested canvas dimensions.
        let wide16 = image::ImageBuffer::<image::Rgba<u16>, Vec<u16>>::from_pixel(
            100,
            100,
            image::Rgba([65535, 0, 0, 65535]),
        );
        let png16_path = dir.path().join("big16.png");
        image::DynamicImage::ImageRgba16(wide16)
            .save(&png16_path)
            .unwrap();
        let key16 = file_decode_key(
            file_stamp(&png16_path).unwrap(),
            SupportedFormat::Png,
            Orientation::NoTransforms,
            100,
            100,
            100,
            100,
            false,
        );
        let decoded16 = decode_canvas(&key16).unwrap();
        assert_eq!(decoded16.len(), 100 * 100 * 4);
        assert_eq!(&decoded16[0..4], &[255, 0, 0, 255]);

        let rgba8_path = dir.path().join("rgba8.png");
        image::RgbaImage::from_pixel(100, 100, image::Rgba([10, 20, 30, 255]))
            .save(&rgba8_path)
            .unwrap();
        let resize_key = file_decode_key(
            file_stamp(&rgba8_path).unwrap(),
            SupportedFormat::Png,
            Orientation::NoTransforms,
            80,
            80,
            80,
            80,
            false,
        );
        assert_eq!(decode_canvas(&resize_key).unwrap().len(), 80 * 80 * 4);

        // 2. WebP VP8X with either raw TIFF or `Exif\0\0`-prefixed EXIF chunk
        //    (Rotate90): both probe_header and decode_canvas apply Rotate90.
        let mut landscape = image::RgbaImage::new(40, 20);
        for y in 0..20 {
            for x in 0..40 {
                let px = if x < 20 {
                    image::Rgba([255, 0, 0, 255])
                } else {
                    image::Rgba([0, 0, 255, 255])
                };
                landscape.put_pixel(x, y, px);
            }
        }
        let base_webp_path = dir.path().join("base.webp");
        landscape.save(&base_webp_path).unwrap();
        let base_webp = fs::read(&base_webp_path).unwrap();
        let img_chunk = &base_webp[12..];

        let app1 = build_exif_rotate90_app1();
        for (name, exif_payload) in [
            ("rotated_prefixed.webp", &app1[4..]),
            ("rotated_raw_tiff.webp", &app1[10..]),
        ] {
            let mut body = Vec::new();
            body.extend_from_slice(b"VP8X");
            body.extend_from_slice(&10u32.to_le_bytes());
            body.extend_from_slice(&[0x08, 0, 0, 0]);
            let w_m1 = (40u32 - 1).to_le_bytes();
            let h_m1 = (20u32 - 1).to_le_bytes();
            body.extend_from_slice(&w_m1[..3]);
            body.extend_from_slice(&h_m1[..3]);
            body.extend_from_slice(img_chunk);
            if img_chunk.len() % 2 == 1 {
                body.push(0);
            }
            body.extend_from_slice(b"EXIF");
            body.extend_from_slice(&(exif_payload.len() as u32).to_le_bytes());
            body.extend_from_slice(exif_payload);
            if exif_payload.len() % 2 == 1 {
                body.push(0);
            }
            let mut webp = Vec::new();
            webp.extend_from_slice(b"RIFF");
            webp.extend_from_slice(&((4 + body.len()) as u32).to_le_bytes());
            webp.extend_from_slice(b"WEBP");
            webp.extend_from_slice(&body);
            let rotated_webp_path = dir.path().join(name);
            fs::write(&rotated_webp_path, &webp).unwrap();

            let probed = probe_header(&rotated_webp_path).unwrap();
            assert_eq!(probed.width, 20, "{name}");
            assert_eq!(probed.height, 40, "{name}");
            assert_eq!(probed.orientation, Orientation::Rotate90, "{name}");

            let mut store = ImageStore::synchronous();
            store.begin_frame();
            let display = store.resolve(
                name,
                "WebP",
                ImageSizeHint::default(),
                ImageMode::Block,
                Some(dir.path()),
                (60, 20),
                CellSize::default(),
                true,
            );
            store.end_frame();
            let ImageDisplay::Ready(ready) = display else {
                panic!("expected Ready WebP for {name}");
            };
            assert!(ready.px_h > ready.px_w, "{name}");
            let (w, h, rgba, _) = store.image_data(ready.id).unwrap();
            let top_idx = ((h / 4) * w + (w / 2)) as usize * 4;
            let bot_idx = ((3 * h / 4) * w + (w / 2)) as usize * 4;
            assert!(rgba[top_idx] > 200 && rgba[top_idx + 2] < 50, "{name}");
            assert!(rgba[bot_idx + 2] > 200 && rgba[bot_idx] < 50, "{name}");
        }

        // 3. Valid 28-byte lossless WebP passes probing, open validation, and
        //    pixel decoding.
        let tiny_webp_bytes = BASE64
            .decode("UklGRhQAAABXRUJQVlA4TAgAAAAvAAAAEIiICA==")
            .unwrap();
        let tiny_webp_path = dir.path().join("tiny.webp");
        fs::write(&tiny_webp_path, &tiny_webp_bytes).unwrap();
        let tiny_probed = probe_header(&tiny_webp_path).unwrap();
        assert_eq!((tiny_probed.width, tiny_probed.height), (1, 1));
        assert!(validate_local_open_target(&tiny_webp_path).is_ok());
        let tiny_key = file_decode_key(
            file_stamp(&tiny_webp_path).unwrap(),
            SupportedFormat::WebP,
            Orientation::NoTransforms,
            1,
            1,
            1,
            1,
            false,
        );
        assert_eq!(decode_canvas(&tiny_key).unwrap().len(), 4);
    }

    #[test]
    fn decode_revalidates_file_stamp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queued.png");
        image::RgbaImage::from_pixel(20, 20, image::Rgba([10, 20, 30, 255]))
            .save(&path)
            .unwrap();
        let old_stamp = file_stamp(&path).unwrap();
        let key = file_decode_key(
            old_stamp,
            SupportedFormat::Png,
            Orientation::NoTransforms,
            20,
            20,
            20,
            20,
            false,
        );

        // Replacing the file while queued triggers `changed: true`.
        let replacement = dir.path().join("replacement.png");
        image::RgbaImage::from_pixel(40, 40, image::Rgba([200, 10, 10, 255]))
            .save(&replacement)
            .unwrap();
        fs::rename(&replacement, &path).unwrap();
        let err = decode_canvas(&key).unwrap_err();
        assert!(matches!(err, super::DecodeError::Changed));
    }
}
