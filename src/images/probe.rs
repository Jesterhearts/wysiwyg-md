//! Upfront image dimension and EXIF orientation probing.
//!
//! Trusted-local-image assumptions:
//! - Local images referenced by Markdown documents are trusted user files, not
//!   adversarial polyglots or decompression bombs. File size, pixel count, and
//!   decode memory budgets are intentionally not enforced.
//! - Header probing reserves accurate layout heights on load: JPEG uses a
//!   bounded SOF/EXIF marker scan (because `image`'s `JpegDecoder::new` buffers
//!   the entire file), PNG reads IHDR and seeks past unrelated chunks to
//!   `eXIf`/`IDAT`, GIF reads the 10-byte logical screen descriptor directly
//!   (because `GifDecoder::new` scans leading extension blocks), SVG/SVGZ uses
//!   font-free `usvg::Tree::from_data` directly (accepting full DOM parsing on
//!   trusted local SVGs instead of fragile root-tag heuristics), and WebP/BMP
//!   delegate to `image::ImageReader` with `Limits::no_limits()` and a single
//!   `exif_metadata()` call (accepting `image-webp`'s animated frame scanning
//!   and unbounded EXIF chunk reads on trusted local files).

use std::fs;
use std::io;
use std::io::BufReader;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::path::Path;

use image::ImageDecoder;
use image::ImageFormat;
use image::ImageReader;
use image::Limits;
use image::metadata::Orientation;

use super::svg;

const MAX_JPEG_SEGMENTS: usize = 256;
const MAX_JPEG_HEADER_BYTES: usize = 64 * 1024;
const MAX_PNG_CHUNKS: usize = 256;
const MAX_EXIF_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum SupportedFormat {
    Png,
    Jpeg,
    Gif,
    WebP,
    Bmp,
    Svg,
}

impl SupportedFormat {
    pub(super) fn to_image_format(self) -> Option<ImageFormat> {
        match self {
            Self::Png => Some(ImageFormat::Png),
            Self::Jpeg => Some(ImageFormat::Jpeg),
            Self::Gif => Some(ImageFormat::Gif),
            Self::WebP => Some(ImageFormat::WebP),
            Self::Bmp => Some(ImageFormat::Bmp),
            Self::Svg => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ProbedHeader {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) orientation: Orientation,
    pub(super) format: SupportedFormat,
}

#[derive(Debug)]
pub(super) struct ProbeError {
    pub(super) message: String,
    pub(super) cacheable: bool,
}

impl ProbeError {
    pub(super) fn format(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            cacheable: true,
        }
    }

    pub(super) fn io_err(err: io::Error) -> Self {
        Self {
            message: err.to_string(),
            cacheable: false,
        }
    }
}

pub(super) fn oriented_dimensions(
    w: u32,
    h: u32,
    orientation: Orientation,
) -> (u32, u32) {
    match orientation {
        Orientation::Rotate90
        | Orientation::Rotate270
        | Orientation::Rotate90FlipH
        | Orientation::Rotate270FlipH => (h, w),
        Orientation::NoTransforms
        | Orientation::Rotate180
        | Orientation::FlipHorizontal
        | Orientation::FlipVertical => (w, h),
    }
}

#[cfg(test)]
pub(super) fn probe_dimensions(path: &Path) -> Result<(u32, u32), ProbeError> {
    let header = probe_header(path)?;
    Ok((header.width, header.height))
}

pub(super) fn probe_header(path: &Path) -> Result<ProbedHeader, ProbeError> {
    let mut file = fs::File::open(path).map_err(ProbeError::io_err)?;
    probe_header_file(&mut file)
}

fn probe_header_file(file: &mut fs::File) -> Result<ProbedHeader, ProbeError> {
    file.seek(SeekFrom::Start(0)).map_err(ProbeError::io_err)?;
    let mut head = [0u8; 32];
    let n = read_up_to(file, &mut head).map_err(ProbeError::io_err)?;
    let header = &head[..n];
    let probed = if header.len() >= 24 && header.starts_with(b"\x89PNG\r\n\x1a\n") {
        // Read IHDR and seek past unrelated chunks (such as large text or ICC
        // metadata) without decompressing them on the UI thread.
        probe_png(header, file)?
    } else if header.len() >= 2 && header[0] == 0xFF && header[1] == 0xD8 {
        // Probe JPEG headers with a bounded marker scan so opening a document
        // with large photos never reads entire JPEG files on the UI thread.
        probe_jpeg(file)?
    } else if header.len() >= 10 && (header.starts_with(b"GIF87a") || header.starts_with(b"GIF89a"))
    {
        // Read the 10-byte logical screen descriptor directly so GIFs with
        // large leading extension blocks do not stall UI-thread probing.
        ProbedHeader {
            width: u32::from(u16::from_le_bytes([header[6], header[7]])),
            height: u32::from(u16::from_le_bytes([header[8], header[9]])),
            orientation: Orientation::NoTransforms,
            format: SupportedFormat::Gif,
        }
    } else if svg::looks_like_svg(header) {
        svg::probe_svg(file)?
    } else {
        file.seek(SeekFrom::Start(0)).map_err(ProbeError::io_err)?;
        let mut reader = ImageReader::new(BufReader::new(file))
            .with_guessed_format()
            .map_err(ProbeError::io_err)?;
        let format = match reader.format() {
            Some(ImageFormat::WebP) => SupportedFormat::WebP,
            Some(ImageFormat::Bmp) => SupportedFormat::Bmp,
            _ => return Err(ProbeError::format("unsupported image format")),
        };
        reader.limits(Limits::no_limits());
        let mut decoder = reader
            .into_decoder()
            .map_err(|err| ProbeError::format(err.to_string()))?;
        let (raw_w, raw_h) = decoder.dimensions();
        // Read EXIF metadata once rather than calling `decoder.orientation()`
        // first: `image`'s WebP decoder does not strip an optional `Exif\0\0`
        // prefix and reads the EXIF chunk on each call. Under the trusted
        // local-image assumption, unbounded WebP EXIF chunks (like animated
        // WebP frame chunks) are intentionally accepted here.
        let orientation = decoder
            .exif_metadata()
            .ok()
            .flatten()
            .and_then(|exif| {
                let raw = exif.strip_prefix(b"Exif\0\0").unwrap_or(&exif);
                Orientation::from_exif_chunk(raw)
            })
            .unwrap_or(Orientation::NoTransforms);
        let (width, height) = oriented_dimensions(raw_w, raw_h, orientation);
        ProbedHeader {
            width,
            height,
            orientation,
            format,
        }
    };
    if probed.width == 0 || probed.height == 0 {
        return Err(ProbeError::format("zero dimensions"));
    }
    Ok(probed)
}

fn probe_png(
    header: &[u8],
    file: &mut fs::File,
) -> Result<ProbedHeader, ProbeError> {
    let ihdr_len = u32::from_be_bytes([header[8], header[9], header[10], header[11]]);
    if ihdr_len != 13 || &header[12..16] != b"IHDR" {
        return Err(ProbeError::format("invalid PNG IHDR"));
    }
    let w = u32::from_be_bytes([header[16], header[17], header[18], header[19]]);
    let h = u32::from_be_bytes([header[20], header[21], header[22], header[23]]);
    let mut orientation = Orientation::NoTransforms;
    let mut reader = BufReader::with_capacity(4096, file);
    // Start right after signature (8) + IHDR len/type/data/crc (4+4+13+4 = 25).
    reader
        .seek(SeekFrom::Start(33))
        .map_err(ProbeError::io_err)?;
    let mut chunk_hdr = [0u8; 8];
    for _ in 0..MAX_PNG_CHUNKS {
        match reader.read_exact(&mut chunk_hdr) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(ProbeError::io_err(e)),
        }
        let len = u32::from_be_bytes([chunk_hdr[0], chunk_hdr[1], chunk_hdr[2], chunk_hdr[3]]);
        let kind = &chunk_hdr[4..8];
        if kind == b"IDAT" || kind == b"IEND" {
            break;
        }
        if kind == b"eXIf" && (len as usize) <= MAX_EXIF_BYTES {
            let mut exif = vec![0u8; len as usize];
            match reader.read_exact(&mut exif) {
                Ok(()) => {
                    if let Some(found) = Orientation::from_exif_chunk(&exif) {
                        orientation = found;
                    }
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
                Err(e) => return Err(ProbeError::io_err(e)),
            }
        }
        reader
            .seek(SeekFrom::Current(i64::from(len) + 4))
            .map_err(ProbeError::io_err)?;
    }
    let (width, height) = oriented_dimensions(w, h, orientation);
    Ok(ProbedHeader {
        width,
        height,
        orientation,
        format: SupportedFormat::Png,
    })
}

fn read_bounded(
    reader: &mut BufReader<&mut fs::File>,
    buf: &mut [u8],
    budget: &mut usize,
) -> Result<(), ProbeError> {
    if buf.len() > *budget {
        return Err(ProbeError::format("JPEG header exceeds byte limit"));
    }
    *budget -= buf.len();
    reader.read_exact(buf).map_err(|e| {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            ProbeError::format("truncated JPEG header")
        } else {
            ProbeError::io_err(e)
        }
    })
}

fn probe_jpeg(file: &mut fs::File) -> Result<ProbedHeader, ProbeError> {
    let mut reader = BufReader::with_capacity(4096, file);
    reader
        .seek(SeekFrom::Start(2))
        .map_err(ProbeError::io_err)?;
    let mut budget = MAX_JPEG_HEADER_BYTES;
    let mut exif_budget = MAX_EXIF_BYTES;
    let mut byte = [0u8; 1];
    let mut dims: Option<(u32, u32)> = None;
    let mut orientation: Option<Orientation> = None;

    for _ in 0..MAX_JPEG_SEGMENTS {
        read_bounded(&mut reader, &mut byte, &mut budget)?;
        if byte[0] != 0xFF {
            return Err(ProbeError::format("invalid JPEG marker"));
        }
        let marker = loop {
            read_bounded(&mut reader, &mut byte, &mut budget)?;
            if byte[0] != 0xFF {
                break byte[0];
            }
        };
        if marker == 0x00 || marker == 0x01 || (0xD0..=0xD8).contains(&marker) {
            continue;
        }
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        let mut len_bytes = [0u8; 2];
        read_bounded(&mut reader, &mut len_bytes, &mut budget)?;
        let seg_len = u16::from_be_bytes(len_bytes);
        if seg_len < 2 {
            return Err(ProbeError::format("invalid JPEG segment length"));
        }
        let is_sof = matches!(
            marker,
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
        );
        if is_sof && dims.is_none() {
            if seg_len < 8 {
                return Err(ProbeError::format("truncated JPEG SOF segment"));
            }
            let mut sof = [0u8; 6];
            read_bounded(&mut reader, &mut sof, &mut budget)?;
            let h = u32::from(u16::from_be_bytes([sof[1], sof[2]]));
            let w = u32::from(u16::from_be_bytes([sof[3], sof[4]]));
            if sof[5] == 0 {
                return Err(ProbeError::format("invalid JPEG component count"));
            }
            dims = Some((w, h));
            if orientation.is_some() {
                break;
            }
            reader
                .seek(SeekFrom::Current(i64::from(seg_len - 8)))
                .map_err(ProbeError::io_err)?;
            continue;
        }
        if marker == 0xE1 && orientation.is_none() && seg_len >= 8 {
            let mut sig = [0u8; 6];
            read_bounded(&mut reader, &mut sig, &mut budget)?;
            let rest = usize::from(seg_len - 8);
            if &sig == b"Exif\0\0" && rest <= exif_budget {
                exif_budget -= rest;
                let mut exif = vec![0u8; rest];
                reader.read_exact(&mut exif).map_err(|e| {
                    if e.kind() == io::ErrorKind::UnexpectedEof {
                        ProbeError::format("truncated JPEG EXIF segment")
                    } else {
                        ProbeError::io_err(e)
                    }
                })?;
                orientation = Orientation::from_exif_chunk(&exif);
                if dims.is_some() && orientation.is_some() {
                    break;
                }
                continue;
            }
            reader
                .seek(SeekFrom::Current(rest as i64))
                .map_err(ProbeError::io_err)?;
            continue;
        }
        reader
            .seek(SeekFrom::Current(i64::from(seg_len - 2)))
            .map_err(ProbeError::io_err)?;
    }

    let (w, h) = dims.ok_or_else(|| ProbeError::format("missing JPEG frame header"))?;
    let orientation = orientation.unwrap_or(Orientation::NoTransforms);
    let (width, height) = oriented_dimensions(w, h, orientation);
    Ok(ProbedHeader {
        width,
        height,
        orientation,
        format: SupportedFormat::Jpeg,
    })
}

fn read_up_to(
    file: &mut fs::File,
    buf: &mut [u8],
) -> io::Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        match file.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::probe_dimensions;

    #[test]
    fn probes_headers_for_png_jpeg_gif_webp_bmp_and_rejects_corrupt_jpeg_promptly() {
        let dir = tempfile::tempdir().unwrap();
        let img = image::RgbaImage::from_pixel(37, 29, image::Rgba([10, 20, 30, 255]));
        for name in ["a.png", "a.gif", "a.webp", "a.bmp"] {
            let path = dir.path().join(name);
            img.save(&path).unwrap();
            assert_eq!(probe_dimensions(&path).unwrap(), (37, 29), "{name}");
        }
        let rgb = image::RgbImage::from_pixel(53, 41, image::Rgb([10, 20, 30]));
        let jpg = dir.path().join("a.jpg");
        rgb.save(&jpg).unwrap();
        assert_eq!(probe_dimensions(&jpg).unwrap(), (53, 41));

        let bad = dir.path().join("corrupt.jpg");
        let mut garbage = vec![0xFF, 0xD8];
        garbage.resize(200_000, 0x00);
        fs::write(&bad, garbage).unwrap();
        assert!(probe_dimensions(&bad).is_err());
    }
}
