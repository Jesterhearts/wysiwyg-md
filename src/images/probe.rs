use std::fs;
use std::io;
use std::io::BufReader;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::path::Path;

use image::metadata::Orientation;

use super::MAX_IMAGE_DIM;
use super::MAX_IMAGE_PIXELS;
use super::svg;

const MAX_JPEG_SEGMENTS: usize = 256;
const MAX_JPEG_HEADER_BYTES: usize = 64 * 1024;
const MAX_JPEG_FILL_BYTES: usize = 64;
const MAX_HEADER_CHUNKS: usize = 64;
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
    pub(super) fn to_image_format(self) -> Option<image::ImageFormat> {
        match self {
            Self::Png => Some(image::ImageFormat::Png),
            Self::Jpeg => Some(image::ImageFormat::Jpeg),
            Self::Gif => Some(image::ImageFormat::Gif),
            Self::WebP => Some(image::ImageFormat::WebP),
            Self::Bmp => Some(image::ImageFormat::Bmp),
            Self::Svg => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum DecoderWorkBuffers {
    None,
    WebPLossless,
    WebPLossy,
    WebPStaticAlpha,
    WebPAnimated,
    JpegBaseline,
    JpegMultiScan(u8),
    JpegProgressive(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ProbedHeader {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) orientation: Orientation,
    pub(super) format: SupportedFormat,
    pub(super) decoder_buffers: DecoderWorkBuffers,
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
        Self::io(err)
    }

    fn io(err: io::Error) -> Self {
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
    // Read only bounded file headers on the UI thread (image::JpegDecoder::new
    // reads the entire JPEG into memory even for into_dimensions).
    let mut file = fs::File::open(path).map_err(ProbeError::io)?;
    probe_header_file(&mut file)
}

pub(super) fn probe_header_file(file: &mut fs::File) -> Result<ProbedHeader, ProbeError> {
    file.seek(SeekFrom::Start(0)).map_err(ProbeError::io)?;
    let mut head = [0u8; 32];
    let n = read_up_to(file, &mut head).map_err(ProbeError::io)?;
    let header = &head[..n];
    let probed = if header.len() >= 24 && header.starts_with(b"\x89PNG\r\n\x1a\n") {
        probe_png(header, file)?
    } else if header.len() >= 10 && (header.starts_with(b"GIF87a") || header.starts_with(b"GIF89a"))
    {
        ProbedHeader {
            width: u32::from(u16::from_le_bytes([header[6], header[7]])),
            height: u32::from(u16::from_le_bytes([header[8], header[9]])),
            orientation: Orientation::NoTransforms,
            format: SupportedFormat::Gif,
            decoder_buffers: DecoderWorkBuffers::None,
        }
    } else if header.len() >= 26 && header.starts_with(b"BM") {
        let (width, height) = probe_bmp(header)?;
        ProbedHeader {
            width,
            height,
            orientation: Orientation::NoTransforms,
            format: SupportedFormat::Bmp,
            decoder_buffers: DecoderWorkBuffers::None,
        }
    } else if header.len() >= 16 && header.starts_with(b"RIFF") && &header[8..12] == b"WEBP" {
        probe_webp(header, file)?
    } else if header.len() >= 2 && header[0] == 0xFF && header[1] == 0xD8 {
        probe_jpeg(file)?
    } else if svg::looks_like_svg(header) {
        svg::probe_svg(file)?
    } else {
        return Err(ProbeError::format("unsupported image format"));
    };
    if probed.width == 0 || probed.height == 0 {
        return Err(ProbeError::format("zero dimensions"));
    }
    if probed.width > MAX_IMAGE_DIM
        || probed.height > MAX_IMAGE_DIM
        || u64::from(probed.width) * u64::from(probed.height) > MAX_IMAGE_PIXELS
    {
        return Err(ProbeError::format("image dimensions too large"));
    }
    Ok(probed)
}

pub(super) fn read_up_to(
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

fn probe_png(
    header: &[u8],
    file: &mut fs::File,
) -> Result<ProbedHeader, ProbeError> {
    if &header[12..16] != b"IHDR" {
        return Err(ProbeError::format("missing PNG IHDR"));
    }
    let w = u32::from_be_bytes([header[16], header[17], header[18], header[19]]);
    let h = u32::from_be_bytes([header[20], header[21], header[22], header[23]]);
    let mut reader = BufReader::with_capacity(4096, file);
    reader.seek(SeekFrom::Start(8)).map_err(ProbeError::io)?;
    let mut orientation = Orientation::NoTransforms;
    let mut chunk_hdr = [0u8; 8];
    for _ in 0..MAX_HEADER_CHUNKS {
        match reader.read_exact(&mut chunk_hdr) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(ProbeError::io(e)),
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
                Err(e) => return Err(ProbeError::io(e)),
            }
        }
        reader
            .seek(SeekFrom::Current(i64::from(len) + 4))
            .map_err(ProbeError::io)?;
    }
    let (width, height) = oriented_dimensions(w, h, orientation);
    Ok(ProbedHeader {
        width,
        height,
        orientation,
        format: SupportedFormat::Png,
        decoder_buffers: DecoderWorkBuffers::None,
    })
}

fn probe_bmp(header: &[u8]) -> Result<(u32, u32), ProbeError> {
    let dib_size = u32::from_le_bytes([header[14], header[15], header[16], header[17]]);
    if dib_size == 12 && header.len() >= 22 {
        let w = u32::from(u16::from_le_bytes([header[18], header[19]]));
        let h = u32::from(u16::from_le_bytes([header[20], header[21]]));
        return Ok((w, h));
    }
    if dib_size >= 40 && header.len() >= 26 {
        let w = i32::from_le_bytes([header[18], header[19], header[20], header[21]]);
        let h = i32::from_le_bytes([header[22], header[23], header[24], header[25]]);
        if w <= 0 {
            return Err(ProbeError::format("invalid BMP width"));
        }
        return Ok((w as u32, h.unsigned_abs()));
    }
    Err(ProbeError::format("unsupported BMP header"))
}

fn probe_webp(
    header: &[u8],
    file: &mut fs::File,
) -> Result<ProbedHeader, ProbeError> {
    match &header[12..16] {
        b"VP8 " if header.len() >= 30 && header[23..26] == [0x9D, 0x01, 0x2A] => {
            let width = u32::from(u16::from_le_bytes([header[26], header[27]]) & 0x3FFF);
            let height = u32::from(u16::from_le_bytes([header[28], header[29]]) & 0x3FFF);
            Ok(ProbedHeader {
                width,
                height,
                orientation: Orientation::NoTransforms,
                format: SupportedFormat::WebP,
                decoder_buffers: DecoderWorkBuffers::WebPLossy,
            })
        }
        b"VP8L" if header.len() >= 25 && header[20] == 0x2F => {
            let bits = u32::from_le_bytes([header[21], header[22], header[23], header[24]]);
            let width = (bits & 0x3FFF) + 1;
            let height = ((bits >> 14) & 0x3FFF) + 1;
            Ok(ProbedHeader {
                width,
                height,
                orientation: Orientation::NoTransforms,
                format: SupportedFormat::WebP,
                decoder_buffers: DecoderWorkBuffers::WebPLossless,
            })
        }
        b"VP8X" if header.len() >= 30 => {
            let w = u32::from_le_bytes([header[24], header[25], header[26], 0]) + 1;
            let h = u32::from_le_bytes([header[27], header[28], header[29], 0]) + 1;
            let is_animated = header[20] & 0x02 != 0;
            let has_alpha_flag = header[20] & 0x10 != 0;
            let has_exif = header[20] & 0x08 != 0;
            let mut orientation = Orientation::NoTransforms;
            let mut found_exif = !has_exif;
            let mut found_codec: Option<DecoderWorkBuffers> =
                is_animated.then_some(DecoderWorkBuffers::WebPAnimated);
            let mut saw_alph_chunk = false;
            if found_codec.is_none() || !found_exif {
                let mut reader = BufReader::with_capacity(4096, file);
                reader.seek(SeekFrom::Start(12)).map_err(ProbeError::io)?;
                let mut chunk_hdr = [0u8; 8];
                for _ in 0..MAX_HEADER_CHUNKS {
                    match reader.read_exact(&mut chunk_hdr) {
                        Ok(()) => {}
                        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
                        Err(e) => return Err(ProbeError::io(e)),
                    }
                    let kind = &chunk_hdr[0..4];
                    let size = u32::from_le_bytes([
                        chunk_hdr[4],
                        chunk_hdr[5],
                        chunk_hdr[6],
                        chunk_hdr[7],
                    ]);
                    if kind == b"ALPH" {
                        saw_alph_chunk = true;
                    } else if found_codec.is_none() && kind == b"VP8L" {
                        found_codec = Some(DecoderWorkBuffers::WebPLossless);
                    } else if found_codec.is_none() && kind == b"VP8 " {
                        found_codec = Some(if has_alpha_flag || saw_alph_chunk {
                            DecoderWorkBuffers::WebPStaticAlpha
                        } else {
                            DecoderWorkBuffers::WebPLossy
                        });
                    } else if !found_exif && kind == b"EXIF" && (size as usize) <= MAX_EXIF_BYTES {
                        let mut exif = vec![0u8; size as usize];
                        match reader.read_exact(&mut exif) {
                            Ok(()) => {
                                let raw = exif.strip_prefix(b"Exif\0\0").unwrap_or(&exif);
                                if let Some(found) = Orientation::from_exif_chunk(raw) {
                                    orientation = found;
                                }
                                found_exif = true;
                                if size & 1 == 1 {
                                    reader.seek(SeekFrom::Current(1)).map_err(ProbeError::io)?;
                                }
                                if found_codec.is_some() {
                                    break;
                                }
                                continue;
                            }
                            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
                            Err(e) => return Err(ProbeError::io(e)),
                        }
                    }
                    if found_codec.is_some() && found_exif {
                        break;
                    }
                    let padded = i64::from(size) + i64::from(size & 1);
                    reader
                        .seek(SeekFrom::Current(padded))
                        .map_err(ProbeError::io)?;
                }
            }
            let decoder_buffers = found_codec.unwrap_or(if has_alpha_flag || saw_alph_chunk {
                DecoderWorkBuffers::WebPStaticAlpha
            } else {
                DecoderWorkBuffers::WebPLossy
            });
            let (width, height) = oriented_dimensions(w, h, orientation);
            Ok(ProbedHeader {
                width,
                height,
                orientation,
                format: SupportedFormat::WebP,
                decoder_buffers,
            })
        }
        _ => Err(ProbeError::format("unsupported WebP header")),
    }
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
            ProbeError::io(e)
        }
    })
}

fn probe_jpeg(file: &mut fs::File) -> Result<ProbedHeader, ProbeError> {
    let mut reader = BufReader::with_capacity(4096, file);
    reader.seek(SeekFrom::Start(2)).map_err(ProbeError::io)?;
    let mut budget = MAX_JPEG_HEADER_BYTES;
    let mut exif_budget = MAX_EXIF_BYTES;
    let mut byte = [0u8; 1];
    let mut dims: Option<(u32, u32)> = None;
    let mut frame_components: Option<u8> = None;
    let mut is_progressive = false;
    let mut saw_single_scan = false;
    let mut orientation: Option<Orientation> = None;
    for _ in 0..MAX_JPEG_SEGMENTS {
        read_bounded(&mut reader, &mut byte, &mut budget)?;
        if byte[0] != 0xFF {
            return Err(ProbeError::format("invalid JPEG marker"));
        }
        let mut marker = 0xFF;
        for _ in 0..MAX_JPEG_FILL_BYTES {
            read_bounded(&mut reader, &mut byte, &mut budget)?;
            if byte[0] != 0xFF {
                marker = byte[0];
                break;
            }
        }
        if marker == 0xFF {
            return Err(ProbeError::format("invalid JPEG marker padding"));
        }
        if marker == 0x00 || marker == 0x01 || (0xD0..=0xD8).contains(&marker) {
            continue;
        }
        if marker == 0xD9 {
            break;
        }
        if marker == 0xDA {
            if !is_progressive
                && let Some(components) = frame_components
                && components > 1
            {
                let mut len_bytes = [0u8; 2];
                if read_bounded(&mut reader, &mut len_bytes, &mut budget).is_ok() {
                    let seg_len = u16::from_be_bytes(len_bytes);
                    if seg_len >= 3 {
                        let mut ns = [0u8; 1];
                        if read_bounded(&mut reader, &mut ns, &mut budget).is_ok()
                            && ns[0] >= components
                        {
                            saw_single_scan = true;
                        }
                    }
                }
            }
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
            let components = sof[5];
            if components == 0 {
                return Err(ProbeError::format("invalid JPEG component count"));
            }
            is_progressive = matches!(marker, 0xC2 | 0xC6 | 0xCA | 0xCE);
            frame_components = Some(components);
            dims = Some((w, h));
            if orientation.is_some() && (is_progressive || components <= 1) {
                break;
            }
            reader
                .seek(SeekFrom::Current(i64::from(seg_len - 8)))
                .map_err(ProbeError::io)?;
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
                        ProbeError::io(e)
                    }
                })?;
                orientation = Orientation::from_exif_chunk(&exif);
                if dims.is_some()
                    && orientation.is_some()
                    && (is_progressive || frame_components.is_some_and(|c| c <= 1))
                {
                    break;
                }
                continue;
            }
            reader
                .seek(SeekFrom::Current(rest as i64))
                .map_err(ProbeError::io)?;
            continue;
        }
        reader
            .seek(SeekFrom::Current(i64::from(seg_len - 2)))
            .map_err(ProbeError::io)?;
    }
    let (w, h) = dims.ok_or_else(|| ProbeError::format("missing JPEG frame header"))?;
    let components = frame_components.unwrap_or(1);
    let decoder_buffers = if is_progressive {
        DecoderWorkBuffers::JpegProgressive(components)
    } else if components > 1 && !saw_single_scan {
        DecoderWorkBuffers::JpegMultiScan(components)
    } else {
        DecoderWorkBuffers::JpegBaseline
    };
    let orientation = orientation.unwrap_or(Orientation::NoTransforms);
    let (width, height) = oriented_dimensions(w, h, orientation);
    Ok(ProbedHeader {
        width,
        height,
        orientation,
        format: SupportedFormat::Jpeg,
        decoder_buffers,
    })
}

/// Scan the JPEG marker structure through all entropy-coded scans and confirm
/// an EOI (`0xFF 0xD9`) marker is reached within `file_len` bytes. The
/// non-strict JPEG decoder accepts truncated scans by padding missing MCUs, so
/// validating EOI prevents truncated JPEGs from passing preview or external
/// open checks.
pub(super) fn verify_jpeg_complete(
    file: &mut fs::File,
    file_len: u64,
) -> Result<(), ProbeError> {
    use std::io::BufRead;

    let mut reader = BufReader::with_capacity(8192, file);
    reader.seek(SeekFrom::Start(0)).map_err(ProbeError::io)?;
    let mut pos = 0u64;

    let read_exact_at = |reader: &mut BufReader<&mut fs::File>,
                         pos: &mut u64,
                         buf: &mut [u8]|
     -> Result<(), ProbeError> {
        let need = buf.len() as u64;
        if pos.saturating_add(need) > file_len {
            return Err(ProbeError::format("truncated JPEG stream"));
        }
        reader.read_exact(buf).map_err(|e| {
            if e.kind() == io::ErrorKind::UnexpectedEof {
                ProbeError::format("truncated JPEG stream")
            } else {
                ProbeError::io(e)
            }
        })?;
        *pos += need;
        Ok(())
    };

    let mut soi = [0u8; 2];
    read_exact_at(&mut reader, &mut pos, &mut soi)?;
    if soi != [0xFF, 0xD8] {
        return Err(ProbeError::format("invalid JPEG SOI"));
    }

    let mut saw_sos = false;
    let mut pending_marker: Option<u8> = None;

    loop {
        let marker = if let Some(m) = pending_marker.take() {
            m
        } else {
            let mut b = [0u8; 1];
            read_exact_at(&mut reader, &mut pos, &mut b)?;
            if b[0] != 0xFF {
                return Err(ProbeError::format("invalid JPEG marker"));
            }
            loop {
                read_exact_at(&mut reader, &mut pos, &mut b)?;
                if b[0] != 0xFF {
                    break b[0];
                }
            }
        };

        if marker == 0xD9 {
            return if saw_sos {
                Ok(())
            } else {
                Err(ProbeError::format("JPEG missing scan data"))
            };
        }
        if marker == 0x01 || (0xD0..=0xD8).contains(&marker) {
            continue;
        }
        if !(0xC0..=0xFE).contains(&marker) {
            return Err(ProbeError::format("invalid JPEG marker"));
        }

        let mut len_bytes = [0u8; 2];
        read_exact_at(&mut reader, &mut pos, &mut len_bytes)?;
        let seg_len = u16::from_be_bytes(len_bytes);
        if seg_len < 2 {
            return Err(ProbeError::format("invalid JPEG segment length"));
        }
        let skip = u64::from(seg_len - 2);
        if pos.saturating_add(skip) > file_len {
            return Err(ProbeError::format("truncated JPEG segment"));
        }
        reader.seek_relative(skip as i64).map_err(ProbeError::io)?;
        pos += skip;

        if marker == 0xDA {
            saw_sos = true;
            let next_marker = loop {
                if pos >= file_len {
                    return Err(ProbeError::format("truncated JPEG scan"));
                }
                let buf = reader.fill_buf().map_err(ProbeError::io)?;
                if buf.is_empty() {
                    return Err(ProbeError::format("truncated JPEG scan"));
                }
                let avail = (buf.len() as u64).min(file_len - pos) as usize;
                let slice = &buf[..avail];
                if let Some(ff_idx) = slice.iter().position(|&b| b == 0xFF) {
                    reader.consume(ff_idx + 1);
                    pos += (ff_idx + 1) as u64;
                    let mut b = [0u8; 1];
                    let m = loop {
                        read_exact_at(&mut reader, &mut pos, &mut b)?;
                        if b[0] != 0xFF {
                            break b[0];
                        }
                    };
                    if m == 0x00 || (0xD0..=0xD7).contains(&m) {
                        continue;
                    }
                    break m;
                }
                reader.consume(avail);
                pos += avail as u64;
            };
            pending_marker = Some(next_marker);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use image::metadata::Orientation;

    use super::DecoderWorkBuffers;
    use super::probe_dimensions;
    use super::probe_header;
    use crate::images::MAX_DECODE_ALLOC;
    use crate::images::decode::estimate_decode_peak;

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

        // Corrupt JPEG with SOI followed by non-marker garbage rejects
        // immediately.
        let bad = dir.path().join("corrupt.jpg");
        let mut garbage = vec![0xFF, 0xD8];
        garbage.resize(200_000, 0x00);
        fs::write(&bad, garbage).unwrap();
        assert!(probe_dimensions(&bad).is_err());
    }

    #[test]
    fn jpeg_probe_caps_cumulative_exif_reads_across_multiple_app1_segments() {
        let dir = tempfile::tempdir().unwrap();
        let rgb = image::RgbImage::from_pixel(32, 24, image::Rgb([1, 2, 3]));
        let base_path = dir.path().join("base.jpg");
        rgb.save(&base_path).unwrap();
        let raw = fs::read(&base_path).unwrap();

        // Insert 32 APP1 `Exif\0\0` segments of 4 KiB each (128 KiB total >
        // MAX_EXIF_BYTES) with no orientation tag before the real JPEG body.
        let mut stuffed = Vec::new();
        stuffed.extend_from_slice(&raw[..2]);
        let payload = vec![0u8; 4096];
        let seg_len = (2 + 6 + payload.len()) as u16;
        for _ in 0..32 {
            stuffed.extend_from_slice(&[0xFF, 0xE1]);
            stuffed.extend_from_slice(&seg_len.to_be_bytes());
            stuffed.extend_from_slice(b"Exif\0\0");
            stuffed.extend_from_slice(&payload);
        }
        stuffed.extend_from_slice(&raw[2..]);
        let stuffed_path = dir.path().join("stuffed.jpg");
        fs::write(&stuffed_path, &stuffed).unwrap();

        let probed = probe_header(&stuffed_path).unwrap();
        assert_eq!(probed.width, 32);
        assert_eq!(probed.height, 24);
        assert_eq!(probed.orientation, Orientation::NoTransforms);
    }

    #[test]
    fn vp8x_lossless_selects_webp_lossless_work_buffers() {
        let dir = tempfile::tempdir().unwrap();
        // Extended VP8X container inspects the actual bitstream chunk:
        // VP8X+ALPHA+EXIF wrapping VP8L selects WebPLossless (not
        // WebPStaticAlpha).
        let vp8l_img = image::RgbaImage::from_pixel(40, 20, image::Rgba([10, 80, 160, 255]));
        let raw_vp8l_path = dir.path().join("vp8l_inner.webp");
        vp8l_img.save(&raw_vp8l_path).unwrap();
        let raw_vp8l = fs::read(&raw_vp8l_path).unwrap();
        let inner_vp8l_chunk = &raw_vp8l[12..];
        let mut vp8x_lossless_body = Vec::new();
        vp8x_lossless_body.extend_from_slice(b"VP8X");
        vp8x_lossless_body.extend_from_slice(&10u32.to_le_bytes());
        vp8x_lossless_body.extend_from_slice(&[0x18, 0, 0, 0]); // ALPHA (0x10) + EXIF (0x08)
        vp8x_lossless_body.extend_from_slice(&(40u32 - 1).to_le_bytes()[..3]);
        vp8x_lossless_body.extend_from_slice(&(20u32 - 1).to_le_bytes()[..3]);
        vp8x_lossless_body.extend_from_slice(inner_vp8l_chunk);
        if inner_vp8l_chunk.len() % 2 == 1 {
            vp8x_lossless_body.push(0);
        }
        let mut vp8x_lossless = Vec::new();
        vp8x_lossless.extend_from_slice(b"RIFF");
        vp8x_lossless.extend_from_slice(&((4 + vp8x_lossless_body.len()) as u32).to_le_bytes());
        vp8x_lossless.extend_from_slice(b"WEBP");
        vp8x_lossless.extend_from_slice(&vp8x_lossless_body);
        let vp8x_lossless_path = dir.path().join("vp8x_lossless_alpha.webp");
        fs::write(&vp8x_lossless_path, &vp8x_lossless).unwrap();
        let vp8x_lossless_probed = probe_header(&vp8x_lossless_path).unwrap();
        assert_eq!(
            vp8x_lossless_probed.decoder_buffers,
            DecoderWorkBuffers::WebPLossless
        );
    }

    #[test]
    fn multi_scan_baseline_jpeg_detection_and_memory_budget() {
        let dir = tempfile::tempdir().unwrap();
        let mut grad_rgb = image::RgbImage::new(128, 128);
        for y in 0..128 {
            for x in 0..128 {
                grad_rgb.put_pixel(
                    x,
                    y,
                    image::Rgb([(x * 2) as u8, (y * 2) as u8, (x ^ y) as u8]),
                );
            }
        }
        let full_jpg_path = dir.path().join("full128.jpg");
        grad_rgb.save(&full_jpg_path).unwrap();
        assert_eq!(
            probe_header(&full_jpg_path).unwrap().decoder_buffers,
            DecoderWorkBuffers::JpegBaseline
        );

        let mut multi_scan = Vec::new();
        multi_scan.extend_from_slice(&[0xFF, 0xD8]); // SOI
        // SOF0: len=17 (8 + 3*3), precision=8, height=512, width=512, 3
        // components
        multi_scan.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x11, 0x08]);
        multi_scan.extend_from_slice(&512u16.to_be_bytes());
        multi_scan.extend_from_slice(&512u16.to_be_bytes());
        multi_scan.extend_from_slice(&[3, 1, 0x11, 0, 2, 0x11, 0, 3, 0x11, 0]);
        // SOS #1: len=8, Ns=1 (single component in first scan -> multi-scan)
        multi_scan.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x08, 1, 1, 0x00, 0, 63, 0]);
        multi_scan.extend_from_slice(&[0xFF, 0xD9]);
        let multi_scan_path = dir.path().join("multiscan512.jpg");
        fs::write(&multi_scan_path, &multi_scan).unwrap();
        let multi_probed = probe_header(&multi_scan_path).unwrap();
        assert_eq!(
            multi_probed.decoder_buffers,
            DecoderWorkBuffers::JpegMultiScan(3)
        );
        let peak_512 = estimate_decode_peak(
            512,
            512,
            512 * 512 * 3,
            image::ColorType::Rgb8,
            multi_scan.len() as u64,
            multi_probed.decoder_buffers,
        );
        assert!(
            peak_512 > 2 * 1024 * 1024,
            "512x512 multi-scan 3-component JPEG must exceed 2 MiB decode budget (got {peak_512})"
        );
        let peak_6k = estimate_decode_peak(
            6000,
            4000,
            6000 * 4000 * 3,
            image::ColorType::Rgb8,
            1024 * 1024,
            DecoderWorkBuffers::JpegMultiScan(3),
        );
        assert!(
            peak_6k > MAX_DECODE_ALLOC,
            "6000x4000 multi-scan 4:4:4 JPEG must exceed MAX_DECODE_ALLOC (got {peak_6k})"
        );
    }
}
