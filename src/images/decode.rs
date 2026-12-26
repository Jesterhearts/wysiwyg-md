use std::fs;
use std::io;
use std::io::BufReader;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;

use image::DynamicImage;
use image::ImageDecoder;
use image::ImageError;
use image::ImageReader;
use image::Limits;
use image::imageops::FilterType;
use image::metadata::Orientation;

use super::CellSize;
use super::DecodeKey;
use super::DisplayLayout;
use super::ImageMode;
use super::MAX_DECODE_ALLOC;
use super::MAX_FILE_BYTES;
use super::MAX_IMAGE_DIM;
use super::MAX_IMAGE_PIXELS;
use super::math::render_math_canvas;
use super::probe::DecoderWorkBuffers;
use super::probe::SupportedFormat;
use super::probe::oriented_dimensions;
use super::probe::probe_header_file;
use super::probe::verify_jpeg_complete;
use super::source::file_stamp_from_meta;
use super::svg::decode_svg_canvas;
use super::types::DecodeSource;
use crate::markdown::HtmlDimension;
use crate::markdown::ImageSizeHint;

pub(super) const MAX_BLOCK_ROWS: u16 = 24;
const MAX_INLINE_COLS: u16 = 16;

#[derive(Debug)]
pub(super) struct DecodeError {
    pub(super) message: String,
    pub(super) is_io: bool,
    pub(super) changed: bool,
    pub(super) allow_open: bool,
}

pub(super) struct LimitedFile {
    file: fs::File,
    limit: u64,
    pos: u64,
    total_read: u64,
}

impl LimitedFile {
    pub(super) fn new(
        file: fs::File,
        limit: u64,
    ) -> Self {
        Self {
            file,
            limit,
            pos: 0,
            total_read: 0,
        }
    }
}

impl Read for LimitedFile {
    fn read(
        &mut self,
        buf: &mut [u8],
    ) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.pos >= self.limit {
            let mut probe = [0u8; 1];
            if self.file.read(&mut probe)? > 0 {
                return Err(io::Error::other("file exceeds size limit"));
            }
            return Ok(0);
        }
        let allowed = (self.limit - self.pos).min(buf.len() as u64) as usize;
        let n = self.file.read(&mut buf[..allowed])?;
        self.pos = self.pos.saturating_add(n as u64);
        self.total_read = self.total_read.saturating_add(n as u64);
        if self.total_read > self.limit.saturating_mul(2) {
            return Err(io::Error::other("file read exceeds size limit"));
        }
        Ok(n)
    }
}

impl Seek for LimitedFile {
    fn seek(
        &mut self,
        pos: SeekFrom,
    ) -> io::Result<u64> {
        let next = self.file.seek(pos)?;
        self.pos = next;
        Ok(next)
    }
}

pub(super) fn decode_canvas(key: &DecodeKey) -> Result<Vec<u8>, DecodeError> {
    decode_canvas_inner(key, MAX_DECODE_ALLOC, MAX_FILE_BYTES)
}

#[cfg(test)]
pub(super) fn decode_canvas_with_limit(
    key: &DecodeKey,
    max_alloc: u64,
    max_file_bytes: u64,
) -> Result<Vec<u8>, DecodeError> {
    decode_canvas_inner(key, max_alloc, max_file_bytes)
}

pub(super) fn estimate_decode_peak(
    dec_w: u32,
    dec_h: u32,
    total_bytes: u64,
    color_type: image::ColorType,
    file_len: u64,
    decoder_buffers: DecoderWorkBuffers,
) -> u64 {
    let pixels = u64::from(dec_w).saturating_mul(u64::from(dec_h));
    let rgba_bytes = pixels.saturating_mul(4);
    // Lossy VP8 decoding keeps macroblock-aligned YUV 4:2:0 planes (~1.5 B/px)
    // alive while converting to RGB/RGBA or reading an ALPH chunk, and
    // `image-webp` buffers and copies the compressed partition bytes (~2x
    // compressed size in the worst case) while the YUV planes and output live.
    let mb_w = u64::from(dec_w.div_ceil(16)).saturating_mul(16);
    let mb_h = u64::from(dec_h.div_ceil(16)).saturating_mul(16);
    let vp8_yuv_bytes = mb_w.saturating_mul(mb_h).saturating_mul(3) / 2;
    let vp8_partition_bytes = file_len.saturating_mul(2);
    // Lossless VP8L can allocate predictor, cross-color, and entropy transform
    // sub-images down to 4x4 block granularity (up to 3 * 4 bytes per 16 px).
    let vp8l_transform_bytes = u64::from(dec_w.div_ceil(4))
        .saturating_mul(u64::from(dec_h.div_ceil(4)))
        .saturating_mul(12);
    let decoder_extra = match decoder_buffers {
        DecoderWorkBuffers::None => 0,
        DecoderWorkBuffers::WebPLossless => {
            if color_type == image::ColorType::Rgba8 {
                vp8l_transform_bytes
            } else {
                // Non-alpha VP8L decodes into a temporary 4-byte/px RGBA
                // buffer alongside the 3-byte/px RGB output and transform
                // sub-images.
                rgba_bytes.saturating_add(vp8l_transform_bytes)
            }
        }
        DecoderWorkBuffers::WebPLossy => vp8_yuv_bytes.saturating_add(vp8_partition_bytes),
        DecoderWorkBuffers::WebPStaticAlpha => {
            // Static lossy WebP with compressed alpha keeps the VP8 YUV frame
            // and partition buffers alive while allocating a 4-byte/px
            // temporary RGBA buffer and 1-byte/px alpha plane alongside output.
            rgba_bytes
                .saturating_add(pixels)
                .saturating_add(vp8_yuv_bytes)
                .saturating_add(vp8_partition_bytes)
        }
        DecoderWorkBuffers::WebPAnimated => {
            // Animated WebP allocates a frame buffer, compositing canvas,
            // optional alpha plane, and VP8 YUV + partition buffers alongside
            // output.
            rgba_bytes
                .saturating_mul(2)
                .saturating_add(pixels)
                .saturating_add(vp8_yuv_bytes)
                .saturating_add(vp8_partition_bytes)
        }
        DecoderWorkBuffers::JpegBaseline => {
            // JpegDecoder reads the compressed input file into memory before
            // writing decoded pixels into the output buffer.
            file_len
        }
        DecoderWorkBuffers::JpegMultiScan(components) => {
            // Multi-scan (non-interleaved) baseline JPEG (zune-jpeg) buffers
            // the compressed input file plus full-image MCU-padded i32
            // coefficient planes (4 B/px/component) alongside output.
            let padded_pixels = mb_w.saturating_mul(mb_h);
            let coeff_bytes = padded_pixels
                .saturating_mul(u64::from(components))
                .saturating_mul(4);
            file_len.saturating_add(coeff_bytes)
        }
        DecoderWorkBuffers::JpegProgressive(components) => {
            // Progressive JPEG (zune-jpeg) buffers the compressed input file,
            // MCU-padded i16 DCT coefficient planes (2 B/px/component), and a
            // u64 nonzero bitmask per 64-coefficient block (8 B/block/comp).
            let padded_pixels = mb_w.saturating_mul(mb_h);
            let blocks_per_comp = padded_pixels / 64;
            let coeff_bytes = padded_pixels
                .saturating_mul(u64::from(components))
                .saturating_mul(2);
            let mask_bytes = blocks_per_comp
                .saturating_mul(u64::from(components))
                .saturating_mul(8);
            file_len
                .saturating_add(coeff_bytes)
                .saturating_add(mask_bytes)
        }
    };
    total_bytes.saturating_add(decoder_extra)
}

fn decode_canvas_inner(
    key: &DecodeKey,
    max_alloc: u64,
    max_file_bytes: u64,
) -> Result<Vec<u8>, DecodeError> {
    let file_src = match &key.source {
        DecodeSource::Math(math) => return render_math_canvas(math, key, max_alloc),
        DecodeSource::File(file_src) => file_src,
    };
    let io_err = |e: io::Error| DecodeError {
        message: e.to_string(),
        is_io: true,
        changed: false,
        allow_open: false,
    };
    let img_err = |e: ImageError| {
        if let ImageError::IoError(err) = &e
            && err.kind() == io::ErrorKind::UnexpectedEof
        {
            // A truncated file whose on-disk metadata has not changed will keep
            // hitting EOF; treat it as a persistent decode failure instead of
            // retrying and bouncing the layout between loading and error rows.
            let changed = super::source::file_stamp(&file_src.stamp.path)
                .ok()
                .is_some_and(|fresh| fresh != file_src.stamp);
            return DecodeError {
                is_io: false,
                allow_open: false,
                message: e.to_string(),
                changed,
            };
        }
        DecodeError {
            is_io: matches!(e, ImageError::IoError(_)),
            allow_open: matches!(e, ImageError::Limits(_)),
            message: e.to_string(),
            changed: false,
        }
    };
    let mut file = fs::File::open(&file_src.stamp.path).map_err(io_err)?;
    let meta = file.metadata().map_err(io_err)?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > max_file_bytes {
        return Err(DecodeError {
            message: "image file changed or exceeds size limit".into(),
            is_io: false,
            changed: true,
            allow_open: false,
        });
    }
    let opened_stamp = file_stamp_from_meta(file_src.stamp.path.clone(), &meta);
    if opened_stamp != file_src.stamp {
        return Err(DecodeError {
            message: "image file changed while queued".into(),
            is_io: false,
            changed: true,
            allow_open: false,
        });
    }
    // Revalidate the header against the exact opened file descriptor so a file
    // replaced while queued cannot lock in mismatched dimensions or decode
    // buffers.
    let probed = probe_header_file(&mut file).map_err(|err| {
        if err.cacheable {
            DecodeError {
                message: "image file changed while queued".into(),
                is_io: false,
                changed: true,
                allow_open: false,
            }
        } else {
            DecodeError {
                message: err.message,
                is_io: true,
                changed: false,
                allow_open: false,
            }
        }
    })?;
    if (probed.width, probed.height) != file_src.probed_dims
        || probed.orientation != file_src.orientation
        || probed.decoder_buffers != file_src.decoder_buffers
    {
        return Err(DecodeError {
            message: "image header changed while queued".into(),
            is_io: false,
            changed: true,
            allow_open: false,
        });
    }
    if probed.format == SupportedFormat::Svg {
        return decode_svg_canvas(&mut file, key, max_alloc, max_file_bytes);
    }
    if probed.format == SupportedFormat::Jpeg {
        verify_jpeg_complete(&mut file, meta.len()).map_err(|err| DecodeError {
            message: err.message,
            is_io: !err.cacheable,
            changed: false,
            allow_open: false,
        })?;
    }
    file.seek(SeekFrom::Start(0)).map_err(io_err)?;
    let limited = BufReader::new(LimitedFile::new(file, max_file_bytes));
    let mut reader = ImageReader::new(limited)
        .with_guessed_format()
        .map_err(io_err)?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIM);
    limits.max_image_height = Some(MAX_IMAGE_DIM);
    limits.max_alloc = Some(max_alloc);
    reader.limits(limits.clone());
    let mut decoder = reader.into_decoder().map_err(img_err)?;
    let (dec_w, dec_h) = decoder.dimensions();
    if dec_w == 0
        || dec_h == 0
        || dec_w > MAX_IMAGE_DIM
        || dec_h > MAX_IMAGE_DIM
        || u64::from(dec_w) * u64::from(dec_h) > MAX_IMAGE_PIXELS
    {
        return Err(DecodeError {
            message: "image dimensions too large".into(),
            is_io: false,
            changed: false,
            allow_open: false,
        });
    }
    let rgba_bytes = u64::from(dec_w)
        .saturating_mul(u64::from(dec_h))
        .saturating_mul(4);
    let total_bytes = decoder.total_bytes();
    // Resize in unrotated coordinates before applying EXIF orientation so
    // large rotated photos never allocate a full-resolution rotated copy.
    let (unrot_w, unrot_h) = oriented_dimensions(key.draw_w, key.draw_h, file_src.orientation);
    let out_bytes = u64::from(unrot_w)
        .saturating_mul(u64::from(unrot_h))
        .saturating_mul(4);
    let decode_peak = estimate_decode_peak(
        dec_w,
        dec_h,
        total_bytes,
        decoder.color_type(),
        meta.len(),
        file_src.decoder_buffers,
    );
    let convert_peak = if decoder.color_type() == image::ColorType::Rgba8 {
        total_bytes
    } else {
        total_bytes.saturating_add(rgba_bytes)
    };
    let stage1_peak = decode_peak.max(convert_peak);
    // imageops::resize allocates an intermediate Rgba32FImage of width dec_w
    // and height unrot_h (16 bytes per pixel) while the source stays live.
    let stage2_peak = if (dec_w, dec_h) == (unrot_w, unrot_h) {
        rgba_bytes
    } else {
        let tmp_bytes = u64::from(dec_w)
            .saturating_mul(u64::from(unrot_h))
            .saturating_mul(16);
        rgba_bytes
            .saturating_add(tmp_bytes)
            .saturating_add(out_bytes)
    };
    let rotates_into_copy = matches!(
        file_src.orientation,
        Orientation::Rotate90
            | Orientation::Rotate270
            | Orientation::Rotate90FlipH
            | Orientation::Rotate270FlipH
    );
    let canvas_bytes = u64::from(key.canvas_w)
        .saturating_mul(u64::from(key.canvas_h))
        .saturating_mul(4);
    let rotate_peak = if rotates_into_copy {
        out_bytes.saturating_mul(2)
    } else {
        out_bytes
    };
    let stage3_peak = rotate_peak.max(out_bytes.saturating_add(canvas_bytes));
    let peak_bytes = stage1_peak.max(stage2_peak).max(stage3_peak);
    if peak_bytes > max_alloc {
        return Err(DecodeError {
            message: "decoded image exceeds memory limit".into(),
            is_io: false,
            changed: false,
            allow_open: true,
        });
    }
    // Match ImageReader::decode by reserving the output pixel buffer against
    // decoder limits before DynamicImage::from_decoder allocates it.
    limits.reserve(total_bytes).map_err(img_err)?;
    decoder.set_limits(limits).map_err(img_err)?;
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
    let oriented = apply_orientation_rgba(resized, file_src.orientation);
    let canvas_w = key.canvas_w as usize;
    let canvas_h = key.canvas_h as usize;
    let draw_w = key.draw_w as usize;
    let draw_h = key.draw_h as usize;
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

fn apply_orientation_rgba(
    mut img: image::RgbaImage,
    orientation: Orientation,
) -> image::RgbaImage {
    match orientation {
        Orientation::NoTransforms => img,
        Orientation::Rotate90 => image::imageops::rotate90(&img),
        Orientation::Rotate180 => {
            image::imageops::rotate180_in_place(&mut img);
            img
        }
        Orientation::Rotate270 => image::imageops::rotate270(&img),
        Orientation::FlipHorizontal => {
            image::imageops::flip_horizontal_in_place(&mut img);
            img
        }
        Orientation::FlipVertical => {
            image::imageops::flip_vertical_in_place(&mut img);
            img
        }
        Orientation::Rotate90FlipH => {
            let mut rotated = image::imageops::rotate90(&img);
            image::imageops::flip_horizontal_in_place(&mut rotated);
            rotated
        }
        Orientation::Rotate270FlipH => {
            let mut rotated = image::imageops::rotate270(&img);
            image::imageops::flip_horizontal_in_place(&mut rotated);
            rotated
        }
    }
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
    use std::io::Write;

    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use image::metadata::Orientation;

    use super::compute_display_layout;
    use super::decode_canvas;
    use super::decode_canvas_with_limit;
    use super::estimate_decode_peak;
    use crate::images::CellSize;
    use crate::images::DecodeKey;
    use crate::images::ImageDisplay;
    use crate::images::ImageMode;
    use crate::images::ImageStore;
    use crate::images::MAX_CACHED_BYTES;
    use crate::images::MAX_DECODE_ALLOC;
    use crate::images::MAX_FILE_BYTES;
    use crate::images::PlannedDisplay;
    use crate::images::probe::DecoderWorkBuffers;
    use crate::images::probe::probe_dimensions;
    use crate::images::probe::probe_header;
    use crate::images::source::file_stamp;
    use crate::images::source::validate_local_open_target;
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

    use crate::images::types::DecodeSource;
    use crate::images::types::FileDecodeSource;

    #[allow(clippy::too_many_arguments)]
    fn file_decode_key(
        stamp: crate::images::source::FileStamp,
        probed_dims: (u32, u32),
        orientation: Orientation,
        decoder_buffers: DecoderWorkBuffers,
        canvas_w: u32,
        canvas_h: u32,
        draw_w: u32,
        draw_h: u32,
        center_y: bool,
    ) -> DecodeKey {
        DecodeKey {
            source: DecodeSource::File(FileDecodeSource {
                stamp,
                probed_dims,
                orientation,
                decoder_buffers,
            }),
            canvas_w,
            canvas_h,
            draw_w,
            draw_h,
            center_y,
        }
    }

    #[test]
    fn decode_enforces_allocation_limit_and_webp_exif_prefix_matches_probe() {
        let dir = tempfile::tempdir().unwrap();

        // 1. 100x100 16-bit RGBA PNG has total_bytes() = 80_000 bytes.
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
            (100, 100),
            Orientation::NoTransforms,
            DecoderWorkBuffers::None,
            100,
            100,
            100,
            100,
            false,
        );
        let err = decode_canvas_with_limit(&key16, 40_000, MAX_FILE_BYTES).unwrap_err();
        assert!(!err.is_io);
        assert!(err.message.contains("memory limit"));
        assert!(decode_canvas_with_limit(&key16, 90_000, MAX_FILE_BYTES).is_err());

        let rgba8_path = dir.path().join("rgba8.png");
        image::RgbaImage::from_pixel(100, 100, image::Rgba([10, 20, 30, 255]))
            .save(&rgba8_path)
            .unwrap();
        let rgba_stamp = file_stamp(&rgba8_path).unwrap();
        let rgba_key = file_decode_key(
            rgba_stamp.clone(),
            (100, 100),
            Orientation::NoTransforms,
            DecoderWorkBuffers::None,
            100,
            100,
            100,
            100,
            false,
        );
        assert!(decode_canvas_with_limit(&rgba_key, 90_000, MAX_FILE_BYTES).is_ok());

        let rot_jpg_base = dir.path().join("rot100_base.jpg");
        image::RgbImage::from_pixel(100, 100, image::Rgb([10, 20, 30]))
            .save(&rot_jpg_base)
            .unwrap();
        let raw_rot = fs::read(&rot_jpg_base).unwrap();
        let mut rot_bytes = Vec::new();
        rot_bytes.extend_from_slice(&raw_rot[..2]);
        rot_bytes.extend_from_slice(&build_exif_rotate90_app1());
        rot_bytes.extend_from_slice(&raw_rot[2..]);
        let rot_jpg = dir.path().join("rot100.jpg");
        fs::write(&rot_jpg, &rot_bytes).unwrap();
        let rot_probed = probe_header(&rot_jpg).unwrap();
        assert_eq!(rot_probed.orientation, Orientation::Rotate90);
        let rot_key = file_decode_key(
            file_stamp(&rot_jpg).unwrap(),
            (rot_probed.width, rot_probed.height),
            rot_probed.orientation,
            rot_probed.decoder_buffers,
            100,
            100,
            100,
            100,
            false,
        );
        assert!(decode_canvas_with_limit(&rot_key, 70_000, MAX_FILE_BYTES).is_err());
        assert!(decode_canvas_with_limit(&rot_key, 90_000, MAX_FILE_BYTES).is_ok());

        let resize_key = file_decode_key(
            rgba_stamp,
            (100, 100),
            Orientation::NoTransforms,
            DecoderWorkBuffers::None,
            80,
            80,
            80,
            80,
            false,
        );
        assert!(decode_canvas_with_limit(&resize_key, 150_000, MAX_FILE_BYTES).is_err());
        assert!(decode_canvas_with_limit(&resize_key, 210_000, MAX_FILE_BYTES).is_ok());

        // 2. WebP VP8X with `Exif\0\0`-prefixed EXIF chunk (Rotate90): both
        //    probe_header and decode_canvas must apply Rotate90 consistently.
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
        assert_eq!(&base_webp[0..4], b"RIFF");
        assert_eq!(&base_webp[8..12], b"WEBP");
        let img_chunk = &base_webp[12..];

        let app1 = build_exif_rotate90_app1();
        let exif_payload = &app1[4..];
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
        let rotated_webp_path = dir.path().join("rotated.webp");
        fs::write(&rotated_webp_path, &webp).unwrap();

        let probed = probe_header(&rotated_webp_path).unwrap();
        assert_eq!(probed.width, 20);
        assert_eq!(probed.height, 40);
        assert_eq!(probed.orientation, Orientation::Rotate90);

        let mut store = ImageStore::synchronous();
        store.begin_frame();
        let display = store.resolve(
            "rotated.webp",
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
            panic!("expected Ready WebP");
        };
        assert!(ready.px_h > ready.px_w);
        let (w, h, rgba, _) = store.image_data(ready.id).unwrap();
        let top_idx = ((h / 4) * w + (w / 2)) as usize * 4;
        let bot_idx = ((3 * h / 4) * w + (w / 2)) as usize * 4;
        assert!(rgba[top_idx] > 200 && rgba[top_idx + 2] < 50);
        assert!(rgba[bot_idx + 2] > 200 && rgba[bot_idx] < 50);
    }

    #[test]
    fn decode_revalidates_file_stamp_and_header_dimensions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queued.png");
        image::RgbaImage::from_pixel(20, 20, image::Rgba([10, 20, 30, 255]))
            .save(&path)
            .unwrap();
        let old_stamp = file_stamp(&path).unwrap();
        let key = file_decode_key(
            old_stamp,
            (20, 20),
            Orientation::NoTransforms,
            DecoderWorkBuffers::None,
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
        let err = decode_canvas_with_limit(&key, MAX_DECODE_ALLOC, MAX_FILE_BYTES).unwrap_err();
        assert!(err.changed);

        // Enforce file size limit on the opened file descriptor.
        let fresh_key = file_decode_key(
            file_stamp(&path).unwrap(),
            (20, 20),
            Orientation::NoTransforms,
            DecoderWorkBuffers::None,
            20,
            20,
            20,
            20,
            false,
        );
        let too_big = decode_canvas_with_limit(&fresh_key, MAX_DECODE_ALLOC, 16).unwrap_err();
        assert!(too_big.changed);

        // Replacing a 40x80 BMP with an 80x40 BMP under the same FileStamp
        // triggers changed=true on header dimension revalidation.
        let bmp_path = dir.path().join("flip.bmp");
        let wide_path = dir.path().join("wide.bmp");
        image::RgbImage::from_pixel(40, 80, image::Rgb([10, 80, 160]))
            .save(&bmp_path)
            .unwrap();
        image::RgbImage::from_pixel(80, 40, image::Rgb([200, 40, 20]))
            .save(&wide_path)
            .unwrap();
        let wide_bytes = fs::read(&wide_path).unwrap();
        let orig_meta = fs::metadata(&bmp_path).unwrap();
        let orig_mtime = orig_meta.modified().unwrap();
        assert_eq!(orig_meta.len(), wide_bytes.len() as u64);

        let mut tall_store = ImageStore::default();
        tall_store.begin_frame();
        let PlannedDisplay::Pending { key: tall_key, .. } = tall_store.plan_geometry(
            "flip.bmp",
            "flip",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        ) else {
            panic!("expected Pending");
        };
        let DecodeSource::File(ref tall_file) = tall_key.source else {
            panic!("expected file source");
        };
        assert_eq!(tall_file.probed_dims, (40, 80));
        {
            let mut w = fs::OpenOptions::new().write(true).open(&bmp_path).unwrap();
            w.write_all(&wide_bytes).unwrap();
            w.sync_all().unwrap();
            w.set_modified(orig_mtime).unwrap();
        }
        let mut stale_key = tall_key;
        if let DecodeSource::File(ref mut file) = stale_key.source {
            file.stamp = file_stamp(&bmp_path).unwrap();
        }
        let err = decode_canvas(&stale_key)
            .expect_err("dimension change under same FileStamp must fail with changed=true");
        assert!(err.changed);
    }

    #[test]
    fn animated_and_static_alpha_webp_enforce_memory_budget() {
        let dir = tempfile::tempdir().unwrap();

        let frame_img = image::RgbaImage::from_pixel(40, 20, image::Rgba([10, 80, 160, 255]));
        let static_webp = dir.path().join("frame.webp");
        frame_img.save(&static_webp).unwrap();
        let raw_static = fs::read(&static_webp).unwrap();
        let vp8l_chunk = &raw_static[12..];

        let mut anim_body = Vec::new();
        anim_body.extend_from_slice(b"VP8X");
        anim_body.extend_from_slice(&10u32.to_le_bytes());
        anim_body.extend_from_slice(&[0x12, 0, 0, 0]);
        anim_body.extend_from_slice(&(40u32 - 1).to_le_bytes()[..3]);
        anim_body.extend_from_slice(&(20u32 - 1).to_le_bytes()[..3]);
        anim_body.extend_from_slice(b"ANIM");
        anim_body.extend_from_slice(&6u32.to_le_bytes());
        anim_body.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
        let anmf_payload_len = 16 + vp8l_chunk.len();
        anim_body.extend_from_slice(b"ANMF");
        anim_body.extend_from_slice(&(anmf_payload_len as u32).to_le_bytes());
        anim_body.extend_from_slice(&[0, 0, 0]);
        anim_body.extend_from_slice(&[0, 0, 0]);
        anim_body.extend_from_slice(&(40u32 - 1).to_le_bytes()[..3]);
        anim_body.extend_from_slice(&(20u32 - 1).to_le_bytes()[..3]);
        anim_body.extend_from_slice(&[100, 0, 0]);
        anim_body.push(0);
        anim_body.extend_from_slice(vp8l_chunk);
        if anmf_payload_len % 2 == 1 {
            anim_body.push(0);
        }
        let mut anim_webp = Vec::new();
        anim_webp.extend_from_slice(b"RIFF");
        anim_webp.extend_from_slice(&((4 + anim_body.len()) as u32).to_le_bytes());
        anim_webp.extend_from_slice(b"WEBP");
        anim_webp.extend_from_slice(&anim_body);
        let anim_path = dir.path().join("anim.webp");
        fs::write(&anim_path, &anim_webp).unwrap();

        let probed = probe_header(&anim_path).unwrap();
        assert_eq!(probed.decoder_buffers, DecoderWorkBuffers::WebPAnimated);
        assert_eq!((probed.width, probed.height), (40, 20));

        let anim_key = file_decode_key(
            file_stamp(&anim_path).unwrap(),
            (40, 20),
            Orientation::NoTransforms,
            DecoderWorkBuffers::WebPAnimated,
            40,
            20,
            40,
            20,
            false,
        );
        let err = decode_canvas_with_limit(&anim_key, 12_000, MAX_FILE_BYTES).unwrap_err();
        assert!(err.message.contains("memory limit"));
        assert!(decode_canvas_with_limit(&anim_key, 16_000, MAX_FILE_BYTES).is_ok());

        // Static lossy VP8X WebP with an actual ALPH chunk + VP8 keyframe.
        let vp8_part0 = vec![0u8; 256];
        let vp8_part1 = vec![0u8; 64];
        let frame_tag: u32 = ((vp8_part0.len() as u32) << 5) | 0x10;
        let mut vp8_payload = Vec::new();
        vp8_payload.extend_from_slice(&frame_tag.to_le_bytes()[..3]);
        vp8_payload.extend_from_slice(&[0x9D, 0x01, 0x2A]);
        vp8_payload.extend_from_slice(&40u16.to_le_bytes());
        vp8_payload.extend_from_slice(&20u16.to_le_bytes());
        vp8_payload.extend_from_slice(&vp8_part0);
        vp8_payload.extend_from_slice(&vp8_part1);

        let mut alph_payload = Vec::with_capacity(1 + 40 * 20);
        alph_payload.push(0x00);
        alph_payload.resize(1 + 40 * 20, 200);

        let mut static_alpha_body = Vec::new();
        static_alpha_body.extend_from_slice(b"VP8X");
        static_alpha_body.extend_from_slice(&10u32.to_le_bytes());
        static_alpha_body.extend_from_slice(&[0x10, 0, 0, 0]);
        static_alpha_body.extend_from_slice(&(40u32 - 1).to_le_bytes()[..3]);
        static_alpha_body.extend_from_slice(&(20u32 - 1).to_le_bytes()[..3]);
        static_alpha_body.extend_from_slice(b"ALPH");
        static_alpha_body.extend_from_slice(&(alph_payload.len() as u32).to_le_bytes());
        static_alpha_body.extend_from_slice(&alph_payload);
        if alph_payload.len() % 2 == 1 {
            static_alpha_body.push(0);
        }
        static_alpha_body.extend_from_slice(b"VP8 ");
        static_alpha_body.extend_from_slice(&(vp8_payload.len() as u32).to_le_bytes());
        static_alpha_body.extend_from_slice(&vp8_payload);
        if vp8_payload.len() % 2 == 1 {
            static_alpha_body.push(0);
        }
        let mut static_alpha_webp = Vec::new();
        static_alpha_webp.extend_from_slice(b"RIFF");
        static_alpha_webp.extend_from_slice(&((4 + static_alpha_body.len()) as u32).to_le_bytes());
        static_alpha_webp.extend_from_slice(b"WEBP");
        static_alpha_webp.extend_from_slice(&static_alpha_body);
        let static_alpha_path = dir.path().join("static_lossy_alpha.webp");
        fs::write(&static_alpha_path, &static_alpha_webp).unwrap();
        let alpha_probed = probe_header(&static_alpha_path).unwrap();
        assert_eq!(
            alpha_probed.decoder_buffers,
            DecoderWorkBuffers::WebPStaticAlpha
        );
        let alpha_key = file_decode_key(
            file_stamp(&static_alpha_path).unwrap(),
            (40, 20),
            Orientation::NoTransforms,
            DecoderWorkBuffers::WebPStaticAlpha,
            40,
            20,
            40,
            20,
            false,
        );
        let alpha_err = decode_canvas_with_limit(&alpha_key, 11_000, MAX_FILE_BYTES).unwrap_err();
        assert!(alpha_err.message.contains("memory limit"));
        let decoded_alpha = decode_canvas_with_limit(&alpha_key, 12_500, MAX_FILE_BYTES).unwrap();
        assert_eq!(decoded_alpha.len(), 40 * 20 * 4);
        assert_eq!(decoded_alpha[3], 200);
    }

    #[test]
    fn progressive_jpeg_and_lossless_webp_enforce_memory_budget() {
        let dir = tempfile::tempdir().unwrap();

        // Real progressive SOF2 (0xC2) 3-component 4:4:4 JPEG fixture.
        let mut prog_jpg = Vec::new();
        prog_jpg.extend_from_slice(&[0xFF, 0xD8]);
        prog_jpg.extend_from_slice(&[0xFF, 0xDB, 0x00, 0x43, 0x00]);
        prog_jpg.extend_from_slice(&[1u8; 64]);
        prog_jpg.extend_from_slice(&[0xFF, 0xC2, 0x00, 0x11, 0x08]);
        prog_jpg.extend_from_slice(&32u16.to_be_bytes());
        prog_jpg.extend_from_slice(&48u16.to_be_bytes());
        prog_jpg.extend_from_slice(&[3, 1, 0x11, 0, 2, 0x11, 0, 3, 0x11, 0]);
        prog_jpg.extend_from_slice(&[0xFF, 0xC4, 0x00, 0x14, 0x00]);
        prog_jpg.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x00]);
        prog_jpg.extend_from_slice(&[0xFF, 0xC4, 0x00, 0x14, 0x10]);
        prog_jpg.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x00]);
        prog_jpg.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x0C, 3, 1, 0, 2, 0, 3, 0, 0, 0, 0]);
        prog_jpg.extend_from_slice(&[0u8; 9]);
        for comp in 1u8..=3 {
            prog_jpg.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x08, 1, comp, 0, 1, 63, 0]);
            prog_jpg.extend_from_slice(&[0u8; 3]);
        }
        prog_jpg.extend_from_slice(&[0xFF, 0xD9]);
        let prog_path = dir.path().join("real_progressive.jpg");
        fs::write(&prog_path, &prog_jpg).unwrap();

        let prog_probed = probe_header(&prog_path).unwrap();
        assert_eq!(
            prog_probed.decoder_buffers,
            DecoderWorkBuffers::JpegProgressive(3)
        );
        assert_eq!((prog_probed.width, prog_probed.height), (48, 32));

        let prog_key = file_decode_key(
            file_stamp(&prog_path).unwrap(),
            (48, 32),
            Orientation::NoTransforms,
            DecoderWorkBuffers::JpegProgressive(3),
            48,
            32,
            48,
            32,
            false,
        );
        let prog_err = decode_canvas_with_limit(&prog_key, 14_300, MAX_FILE_BYTES).unwrap_err();
        assert!(prog_err.message.contains("memory limit"));
        let decoded_prog = decode_canvas_with_limit(&prog_key, 16_000, MAX_FILE_BYTES).unwrap();
        assert_eq!(decoded_prog.len(), 48 * 32 * 4);

        // Lossless VP8L WebP transform and RGB8 buffer accounting.
        let vp8l_400_path = dir.path().join("lossless_400.webp");
        image::RgbaImage::from_pixel(400, 400, image::Rgba([20, 60, 140, 255]))
            .save(&vp8l_400_path)
            .unwrap();
        let vp8l_probed = probe_header(&vp8l_400_path).unwrap();
        assert_eq!(
            vp8l_probed.decoder_buffers,
            DecoderWorkBuffers::WebPLossless
        );
        let vp8l_key = file_decode_key(
            file_stamp(&vp8l_400_path).unwrap(),
            (400, 400),
            Orientation::NoTransforms,
            DecoderWorkBuffers::WebPLossless,
            4,
            4,
            4,
            4,
            true,
        );
        let vp8l_err = decode_canvas_with_limit(&vp8l_key, 700_000, MAX_FILE_BYTES).unwrap_err();
        assert!(vp8l_err.message.contains("memory limit"));
        assert!(decode_canvas_with_limit(&vp8l_key, 800_000, MAX_FILE_BYTES).is_ok());

        let vp8l_rgb_path = dir.path().join("lossless_rgb_400.webp");
        image::RgbImage::from_pixel(400, 400, image::Rgb([20, 60, 140]))
            .save(&vp8l_rgb_path)
            .unwrap();
        let vp8l_rgb_key = file_decode_key(
            file_stamp(&vp8l_rgb_path).unwrap(),
            (400, 400),
            Orientation::NoTransforms,
            DecoderWorkBuffers::WebPLossless,
            4,
            4,
            4,
            4,
            true,
        );
        let rgb_err =
            decode_canvas_with_limit(&vp8l_rgb_key, 1_150_000, MAX_FILE_BYTES).unwrap_err();
        assert!(rgb_err.message.contains("memory limit"));
        assert!(decode_canvas_with_limit(&vp8l_rgb_key, 1_300_000, MAX_FILE_BYTES).is_ok());

        // Valid 28-byte lossless WebP (< 30 bytes) passes header probing, open
        // validation, and pixel decoding.
        let tiny_webp_bytes = BASE64
            .decode("UklGRhQAAABXRUJQVlA4TAgAAAAvAAAAEIiICA==")
            .unwrap();
        assert_eq!(tiny_webp_bytes.len(), 28);
        let tiny_webp_path = dir.path().join("tiny.webp");
        fs::write(&tiny_webp_path, &tiny_webp_bytes).unwrap();
        let tiny_probed = probe_header(&tiny_webp_path).unwrap();
        assert_eq!((tiny_probed.width, tiny_probed.height), (1, 1));
        assert_eq!(
            tiny_probed.decoder_buffers,
            DecoderWorkBuffers::WebPLossless
        );
        assert!(validate_local_open_target(&tiny_webp_path).is_ok());
        let tiny_key = file_decode_key(
            file_stamp(&tiny_webp_path).unwrap(),
            (1, 1),
            Orientation::NoTransforms,
            DecoderWorkBuffers::WebPLossless,
            1,
            1,
            1,
            1,
            false,
        );
        assert_eq!(
            decode_canvas_with_limit(&tiny_key, MAX_DECODE_ALLOC, MAX_FILE_BYTES)
                .unwrap()
                .len(),
            4
        );
    }

    #[test]
    fn lossy_vp8_partition_memory_budget_exceeds_limit_for_huge_files() {
        let peak = estimate_decode_peak(
            8000,
            6250,
            8000 * 6250 * 3,
            image::ColorType::Rgb8,
            24 * 1024 * 1024,
            DecoderWorkBuffers::WebPLossy,
        );
        assert!(
            peak > MAX_DECODE_ALLOC,
            "8000x6250 RGB VP8 with 24 MiB partition must exceed MAX_DECODE_ALLOC (got {peak})"
        );
    }
}
