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
use super::MAX_IMAGE_DIM;
use super::MAX_IMAGE_PIXELS;
use super::decode::DecodeError;
use super::probe::DecoderWorkBuffers;
use super::probe::ProbeError;
use super::probe::ProbedHeader;
use super::probe::SupportedFormat;

const MAX_SVG_BYTES: u64 = 16 * 1024 * 1024;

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

fn read_svg_bytes(
    file: &mut fs::File,
    limit: u64,
) -> Result<Vec<u8>, io::Error> {
    file.seek(SeekFrom::Start(0))?;
    let capped = limit.min(MAX_SVG_BYTES);
    let mut buf = Vec::new();
    file.take(capped.saturating_add(1)).read_to_end(&mut buf)?;
    if buf.len() as u64 > capped {
        return Err(io::Error::other("SVG file exceeds size limit"));
    }
    Ok(buf)
}

pub(super) fn probe_svg(file: &mut fs::File) -> Result<ProbedHeader, ProbeError> {
    let bytes = read_svg_bytes(file, MAX_SVG_BYTES).map_err(|err| {
        if err.kind() == io::ErrorKind::Other {
            ProbeError::format(err.to_string())
        } else {
            ProbeError::io_err(err)
        }
    })?;
    let opts = usvg::Options::default();
    // Default Resolvers uses NoFonts so header probing never scans system fonts
    // on the UI thread just to compute SVG viewport dimensions.
    let resolvers = usvg::Resolvers {
        image_href: no_external_images(),
        ..usvg::Resolvers::default()
    };
    let tree = usvg::Tree::from_data(&bytes, &opts, &resolvers)
        .map_err(|err| ProbeError::format(format!("invalid SVG: {err}")))?;
    let size = tree.size();
    let raw_w = size.width();
    let raw_h = size.height();
    if !raw_w.is_finite() || !raw_h.is_finite() || raw_w <= 0.0 || raw_h <= 0.0 {
        return Err(ProbeError::format("invalid SVG dimensions"));
    }
    let width = raw_w.ceil() as u32;
    let height = raw_h.ceil() as u32;
    if width == 0
        || height == 0
        || width > MAX_IMAGE_DIM
        || height > MAX_IMAGE_DIM
        || u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS
    {
        return Err(ProbeError::format("image dimensions too large"));
    }
    Ok(ProbedHeader {
        width,
        height,
        orientation: Orientation::NoTransforms,
        format: SupportedFormat::Svg,
        decoder_buffers: DecoderWorkBuffers::None,
    })
}

pub(super) fn decode_svg_canvas(
    file: &mut fs::File,
    key: &DecodeKey,
    max_alloc: u64,
    max_file_bytes: u64,
) -> Result<Vec<u8>, DecodeError> {
    let draw_w = key.draw_w;
    let draw_h = key.draw_h;
    let canvas_w = key.canvas_w;
    let canvas_h = key.canvas_h;
    let pixmap_bytes = u64::from(draw_w)
        .saturating_mul(u64::from(draw_h))
        .saturating_mul(4);
    let canvas_bytes = u64::from(canvas_w)
        .saturating_mul(u64::from(canvas_h))
        .saturating_mul(4);
    if pixmap_bytes.saturating_add(canvas_bytes) > max_alloc {
        return Err(DecodeError {
            message: "decoded image exceeds memory limit".into(),
            is_io: false,
            changed: false,
            allow_open: true,
        });
    }
    let bytes = read_svg_bytes(file, max_file_bytes).map_err(|err| {
        let is_limit = err.kind() == io::ErrorKind::Other;
        DecodeError {
            message: err.to_string(),
            is_io: !is_limit,
            changed: false,
            allow_open: is_limit,
        }
    })?;
    let opts = usvg::Options::default();
    let resolvers = usvg::Resolvers {
        image_href: no_external_images(),
        font: &*SYSTEM_FONTS,
    };
    let tree = usvg::Tree::from_data(&bytes, &opts, &resolvers).map_err(|err| DecodeError {
        message: format!("invalid SVG: {err}"),
        is_io: false,
        changed: false,
        allow_open: false,
    })?;
    let mut pixmap = tiny_skia::Pixmap::new(draw_w, draw_h).ok_or_else(|| DecodeError {
        message: "invalid SVG render size".into(),
        is_io: false,
        changed: false,
        allow_open: false,
    })?;
    let tree_size = tree.size();
    let sx = draw_w as f32 / tree_size.width();
    let sy = draw_h as f32 / tree_size.height();
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(sx, sy),
        &mut pixmap.as_mut(),
    );

    let canvas_w = canvas_w as usize;
    let canvas_h = canvas_h as usize;
    let draw_w = draw_w as usize;
    let draw_h = draw_h as usize;
    let mut canvas = vec![0u8; canvas_w * canvas_h * 4];
    let y_offset = if key.center_y {
        canvas_h.saturating_sub(draw_h) / 2
    } else {
        0
    };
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
