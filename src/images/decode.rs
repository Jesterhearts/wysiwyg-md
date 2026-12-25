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
use super::probe::DecoderWorkBuffers;
use super::probe::SupportedFormat;
use super::probe::oriented_dimensions;
use super::probe::probe_header_file;
use super::probe::verify_jpeg_complete;
use super::source::file_stamp_from_meta;
use super::svg::decode_svg_canvas;
use crate::markdown::HtmlDimension;
use crate::markdown::ImageSizeHint;

const MAX_BLOCK_ROWS: u16 = 24;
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
            let changed = super::source::file_stamp(&key.stamp.path)
                .ok()
                .is_some_and(|fresh| fresh != key.stamp);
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
    let mut file = fs::File::open(&key.stamp.path).map_err(io_err)?;
    let meta = file.metadata().map_err(io_err)?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > max_file_bytes {
        return Err(DecodeError {
            message: "image file changed or exceeds size limit".into(),
            is_io: false,
            changed: true,
            allow_open: false,
        });
    }
    let opened_stamp = file_stamp_from_meta(key.stamp.path.clone(), &meta);
    if opened_stamp != key.stamp {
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
    if (probed.width, probed.height) != key.probed_dims
        || probed.orientation != key.orientation
        || probed.decoder_buffers != key.decoder_buffers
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
    let (unrot_w, unrot_h) = oriented_dimensions(key.draw_w, key.draw_h, key.orientation);
    let out_bytes = u64::from(unrot_w)
        .saturating_mul(u64::from(unrot_h))
        .saturating_mul(4);
    let decode_peak = estimate_decode_peak(
        dec_w,
        dec_h,
        total_bytes,
        decoder.color_type(),
        meta.len(),
        key.decoder_buffers,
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
        key.orientation,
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
    let oriented = apply_orientation_rgba(resized, key.orientation);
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
