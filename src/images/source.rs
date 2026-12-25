use std::fs;
use std::io;
use std::io::BufReader;
use std::io::Seek;
use std::io::SeekFrom;
use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;

use image::DynamicImage;
use image::ImageDecoder;
use image::ImageError;
use image::ImageReader;
use image::Limits;
use percent_encoding::percent_decode_str;

use super::FallbackKind;
use super::ImageMode;
use super::MAX_DECODE_ALLOC;
use super::MAX_FILE_BYTES;
use super::MAX_IMAGE_DIM;
use super::MAX_IMAGE_PIXELS;
use super::OpenTarget;
use super::ResolvedSource;
use super::decode::LimitedFile;
use super::decode::estimate_decode_peak;
use super::probe::SupportedFormat;
use super::probe::probe_header;
use super::probe::verify_jpeg_complete;

/// Filesystem metadata identity for cached headers and decoded images.
/// Intentionally uses `std::fs::Metadata` only; in-place rewrites that preserve
/// both file size and timestamps require reloading the file.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct FileStamp {
    pub(super) path: PathBuf,
    pub(super) len: u64,
    pub(super) modified: Option<SystemTime>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
    #[cfg(unix)]
    mode: u32,
    #[cfg(not(unix))]
    created: Option<SystemTime>,
    #[cfg(not(unix))]
    readonly: bool,
    #[cfg(windows)]
    file_attributes: u32,
}

impl OpenTarget {
    pub fn open_detached(&self) -> io::Result<()> {
        match self {
            Self::Local(path) => {
                let safe_path = validate_local_open_target(path)?;
                open::that_detached(&safe_path)
            }
            Self::Remote(url) => {
                let lower = url.to_ascii_lowercase();
                if !lower.starts_with("http://") && !lower.starts_with("https://") {
                    return Err(io::Error::other("unsupported remote URL"));
                }
                open::that_detached(url)
            }
        }
    }
}

pub(super) fn format_for_extension(path: &Path) -> Option<SupportedFormat> {
    let ext = path.extension()?;
    if ext.eq_ignore_ascii_case("svg") || ext.eq_ignore_ascii_case("svgz") {
        return Some(SupportedFormat::Svg);
    }
    match image::ImageFormat::from_extension(ext)? {
        image::ImageFormat::Png => Some(SupportedFormat::Png),
        image::ImageFormat::Jpeg => Some(SupportedFormat::Jpeg),
        image::ImageFormat::Gif => Some(SupportedFormat::Gif),
        image::ImageFormat::WebP => Some(SupportedFormat::WebP),
        image::ImageFormat::Bmp => Some(SupportedFormat::Bmp),
        _ => None,
    }
}

pub(super) fn validate_local_open_target(path: &Path) -> io::Result<PathBuf> {
    if is_network_path_buf(path) {
        return Err(io::Error::other("network paths are not supported"));
    }
    let path_format = format_for_extension(path)
        .ok_or_else(|| io::Error::other("unsupported image file extension"))?;
    let stamp = file_stamp(path).map_err(|e| io::Error::other(e.message))?;
    // Validate the canonical target's extension as well so a `.png` symlink
    // pointing to an executable or script cannot invoke a non-image handler.
    let canonical_format = format_for_extension(&stamp.path)
        .ok_or_else(|| io::Error::other("unsupported image file extension"))?;
    let probed = probe_header(&stamp.path).map_err(|e| io::Error::other(e.message))?;
    if path_format != probed.format || canonical_format != probed.format {
        return Err(io::Error::other(
            "image extension does not match file contents",
        ));
    }
    if probed.format == SupportedFormat::Svg {
        return Ok(stamp.path);
    }
    let mut file = fs::File::open(&stamp.path)?;
    let file_len = file.metadata()?.len().min(MAX_FILE_BYTES);
    if probed.format == SupportedFormat::Jpeg {
        verify_jpeg_complete(&mut file, file_len).map_err(|e| io::Error::other(e.message))?;
        file.seek(SeekFrom::Start(0))?;
    }
    let limited = BufReader::new(LimitedFile::new(file, MAX_FILE_BYTES));
    let mut reader = ImageReader::new(limited).with_guessed_format()?;
    if reader.format() != probed.format.to_image_format() {
        return Err(io::Error::other("unrecognized image contents"));
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIM);
    limits.max_image_height = Some(MAX_IMAGE_DIM);
    limits.max_alloc = Some(MAX_DECODE_ALLOC);
    reader.limits(limits.clone());
    let mut decoder = reader.into_decoder().map_err(io::Error::other)?;
    let (dec_w, dec_h) = decoder.dimensions();
    if dec_w == 0
        || dec_h == 0
        || dec_w > MAX_IMAGE_DIM
        || dec_h > MAX_IMAGE_DIM
        || u64::from(dec_w) * u64::from(dec_h) > MAX_IMAGE_PIXELS
    {
        return Err(io::Error::other("image dimensions too large"));
    }
    let total_bytes = decoder.total_bytes();
    let decode_peak = estimate_decode_peak(
        dec_w,
        dec_h,
        total_bytes,
        decoder.color_type(),
        stamp.len,
        probed.decoder_buffers,
    );
    // Decode pixel data whenever it fits within our memory budget so truncated
    // or corrupt streams are rejected before invoking an external viewer, while
    // still allowing valid huge images that exceed preview memory limits.
    if decode_peak <= MAX_DECODE_ALLOC && limits.reserve(total_bytes).is_ok() {
        decoder.set_limits(limits).map_err(io::Error::other)?;
        match DynamicImage::from_decoder(decoder) {
            Ok(_) | Err(ImageError::Limits(_)) => {}
            Err(err) => return Err(io::Error::other(err)),
        }
    }
    Ok(stamp.path)
}

pub fn resolve_source(
    src: &str,
    base_dir: Option<&Path>,
) -> ResolvedSource {
    if src.is_empty() {
        return ResolvedSource::Invalid("empty path".into());
    }
    if let Some((scheme, rest)) = src.split_once(':')
        && is_url_scheme(scheme)
        && !Path::new(src).is_absolute()
    {
        if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
            return ResolvedSource::Remote(src.to_owned());
        }
        if !scheme.eq_ignore_ascii_case("file") {
            return ResolvedSource::Invalid(format!("unsupported scheme: {scheme}"));
        }
        let local = if let Some(authority) = rest.strip_prefix("//") {
            let path = if authority
                .as_bytes()
                .get(..9)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"localhost"))
                && authority.as_bytes().get(9) == Some(&b'/')
            {
                &authority[9..]
            } else {
                authority
            };
            if path.starts_with('/') {
                path
            } else {
                return ResolvedSource::Invalid("expected local file URL".into());
            }
        } else {
            rest
        };
        return resolve_local_candidate(local, base_dir, true);
    }
    resolve_local_candidate(src, base_dir, false)
}

/// Return an `OpenTarget::Local` when a link destination resolves to a local
/// file with a supported image extension (ignoring same-document `#anchors`
/// and document links with `#fragment` targets).
pub fn local_image_open_target(
    url: &str,
    base_dir: Option<&Path>,
) -> Option<OpenTarget> {
    if url.starts_with('#') {
        return None;
    }
    let path_part = url.split_once('#').map_or(url, |(file, _)| file);
    if path_part.is_empty() {
        return None;
    }
    let ResolvedSource::Local(path) = resolve_source(path_part, base_dir) else {
        return None;
    };
    format_for_extension(&path).map(|_| OpenTarget::Local(path))
}

fn is_url_scheme(scheme: &str) -> bool {
    let bytes = scheme.as_bytes();
    bytes.first().is_some_and(u8::is_ascii_alphabetic)
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

fn resolve_local_candidate(
    raw: &str,
    base_dir: Option<&Path>,
    from_file_url: bool,
) -> ResolvedSource {
    let decoded = match percent_decode_str(raw).decode_utf8() {
        Ok(s) => s.into_owned(),
        Err(_) => return ResolvedSource::Invalid("invalid UTF-8 in path".into()),
    };
    #[cfg(windows)]
    let decoded = if from_file_url {
        normalize_windows_drive_path(&decoded)
    } else {
        decoded
    };
    #[cfg(not(windows))]
    let _ = from_file_url;
    if is_network_path(&decoded) {
        return ResolvedSource::Invalid("network paths are not supported".into());
    }
    let candidate = join_base(&decoded, base_dir);
    if is_network_path_buf(&candidate) {
        return ResolvedSource::Invalid("network paths are not supported".into());
    }
    // Only check the filesystem when a query or fragment makes the path
    // ambiguous (for example `pic.png?v=1` vs a literal filename with `?`).
    if let Some((before_frag, _)) = raw.split_once(['#', '?'])
        && !before_frag.is_empty()
        && !candidate.exists()
        && let Ok(clean) = percent_decode_str(before_frag).decode_utf8()
    {
        #[cfg(windows)]
        let clean = if from_file_url {
            normalize_windows_drive_path(&clean)
        } else {
            clean.into_owned()
        };
        #[cfg(not(windows))]
        let clean = clean.into_owned();
        if !is_network_path(&clean) {
            let fallback = join_base(&clean, base_dir);
            if !is_network_path_buf(&fallback) && fallback.exists() {
                return ResolvedSource::Local(fallback);
            }
        }
    }
    ResolvedSource::Local(candidate)
}

/// Normalize a `file://` URL path with a leading slash before a Windows drive
/// letter (for example `/C:/images/photo.png` or `/C|/images/photo.png` ->
/// `C:/images/photo.png`) so Windows treats it as a drive-prefixed absolute
/// path instead of a root-relative path.
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn normalize_windows_drive_path(path: &str) -> String {
    let bytes = path.as_bytes();
    if bytes.len() >= 3
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && matches!(bytes[2], b':' | b'|')
        && (bytes.len() == 3 || matches!(bytes[3], b'/' | b'\\'))
    {
        let mut out = String::with_capacity(path.len() - 1);
        out.push(bytes[1] as char);
        out.push(':');
        out.push_str(&path[3..]);
        return out;
    }
    path.to_owned()
}

fn is_windows_verbatim_disk(bytes: &[u8]) -> bool {
    bytes.len() >= 6
        && bytes.starts_with(br"\\?\")
        && bytes[4].is_ascii_alphabetic()
        && bytes[5] == b':'
        && (bytes.len() == 6 || matches!(bytes[6], b'\\' | b'/'))
}

fn is_network_path_bytes(bytes: &[u8]) -> bool {
    bytes.len() >= 2
        && matches!(bytes[0], b'/' | b'\\')
        && matches!(bytes[1], b'/' | b'\\')
        && !is_windows_verbatim_disk(bytes)
}

pub(super) fn is_network_path(path: &str) -> bool {
    is_network_path_bytes(path.as_bytes())
}

pub(super) fn is_network_path_buf(path: &Path) -> bool {
    is_network_path_bytes(path.as_os_str().as_encoded_bytes())
}

fn join_base(
    path: &str,
    base_dir: Option<&Path>,
) -> PathBuf {
    let p = Path::new(path);
    if p.is_absolute() {
        return p.to_owned();
    }
    match base_dir {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join(p),
        _ => p.to_owned(),
    }
}

fn path_has_trailing_separator(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().ends_with(b"/")
    }
    #[cfg(not(unix))]
    {
        path.to_string_lossy().ends_with(['/', '\\'])
    }
}

pub(super) fn stable_path_key(path: &Path) -> PathBuf {
    if let Ok(existing) = path.canonicalize() {
        return existing;
    }
    let trailing_sep = path_has_trailing_separator(path);
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        let dir = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        if let Ok(canon_dir) = dir.canonicalize() {
            let mut key = canon_dir.join(name);
            if trailing_sep {
                let mut os = key.into_os_string();
                os.push(std::path::MAIN_SEPARATOR_STR);
                key = PathBuf::from(os);
            }
            return key;
        }
    }
    path.to_owned()
}

pub(super) fn file_stamp_from_meta(
    canonical: PathBuf,
    meta: &fs::Metadata,
) -> FileStamp {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        FileStamp {
            path: canonical,
            len: meta.len(),
            modified: meta.modified().ok(),
            dev: meta.dev(),
            ino: meta.ino(),
            ctime: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
            mode: meta.mode(),
        }
    }
    #[cfg(not(unix))]
    {
        #[cfg(windows)]
        let file_attributes = {
            use std::os::windows::fs::MetadataExt;
            meta.file_attributes()
        };
        FileStamp {
            path: canonical,
            len: meta.len(),
            modified: meta.modified().ok(),
            created: meta.created().ok(),
            readonly: meta.permissions().readonly(),
            #[cfg(windows)]
            file_attributes,
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct StampError {
    pub(super) message: String,
    pub(super) kind: FallbackKind,
    pub(super) transient_io: bool,
}

pub(super) fn file_stamp(path: &Path) -> Result<FileStamp, StampError> {
    let io_stamp_err = |e: io::Error| {
        if e.kind() == io::ErrorKind::NotFound {
            StampError {
                message: "not found".to_owned(),
                kind: FallbackKind::Missing,
                transient_io: false,
            }
        } else {
            let permanent = matches!(
                e.kind(),
                io::ErrorKind::NotADirectory
                    | io::ErrorKind::InvalidFilename
                    | io::ErrorKind::InvalidInput
            );
            StampError {
                message: e.to_string(),
                kind: FallbackKind::Error,
                transient_io: !permanent,
            }
        }
    };
    let meta = fs::metadata(path).map_err(io_stamp_err)?;
    if !meta.is_file() {
        return Err(StampError {
            message: "not a regular file".into(),
            kind: FallbackKind::Missing,
            transient_io: false,
        });
    }
    if meta.len() == 0 {
        return Err(StampError {
            message: "empty file".into(),
            kind: FallbackKind::Missing,
            transient_io: false,
        });
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(StampError {
            message: "file too large".into(),
            kind: FallbackKind::Missing,
            transient_io: false,
        });
    }
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_owned());
    Ok(file_stamp_from_meta(canonical, &meta))
}

pub fn sanitize_text(raw: &str) -> String {
    raw.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

pub(super) fn caption_for(
    alt: &str,
    src: &str,
) -> String {
    let clean_alt = sanitize_text(alt);
    if !clean_alt.is_empty() {
        return clean_alt;
    }
    let clean_src = sanitize_text(src);
    if let Some(name) = Path::new(&clean_src).file_name() {
        let name = sanitize_text(&name.to_string_lossy());
        if !name.is_empty() {
            return name;
        }
    }
    if !clean_src.is_empty() {
        clean_src
    } else {
        "image".into()
    }
}

pub(super) fn format_badge(
    mode: ImageMode,
    prefix: &str,
    caption: &str,
    detail: Option<&str>,
) -> String {
    let short_prefix = match (mode, prefix) {
        (ImageMode::Inline, "Image") => "img",
        (ImageMode::Inline, "Remote image") => "remote",
        (ImageMode::Inline, "Missing image") => "missing",
        (ImageMode::Inline, _) => "err",
        (ImageMode::Block, p) => p,
    };
    match (mode, detail) {
        (ImageMode::Block, Some(reason)) if !reason.is_empty() => {
            format!("[{short_prefix}: {caption} ({reason})]")
        }
        _ => format!("[{short_prefix}: {caption}]"),
    }
}
