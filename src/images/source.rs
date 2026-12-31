use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;

use percent_encoding::percent_decode_str;

use super::FallbackKind;
use super::ImageMode;
use super::OpenTarget;
use super::ResolvedSource;
use super::probe::SupportedFormat;
use super::probe::probe_header;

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
    if is_network_path_buf(&stamp.path) {
        return Err(io::Error::other("network paths are not supported"));
    }
    // Validate the canonical target's extension and probed format as well so a
    // `.png` symlink pointing to an executable or script cannot invoke a
    // non-image handler.
    let canonical_format = format_for_extension(&stamp.path)
        .ok_or_else(|| io::Error::other("unsupported image file extension"))?;
    let probed = probe_header(&stamp.path).map_err(|e| io::Error::other(e.message))?;
    if path_format != probed.format || canonical_format != probed.format {
        return Err(io::Error::other(
            "image extension does not match file contents",
        ));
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
}

pub(super) fn file_stamp(path: &Path) -> Result<FileStamp, StampError> {
    let io_stamp_err = |e: io::Error| {
        if e.kind() == io::ErrorKind::NotFound {
            StampError {
                message: "not found".to_owned(),
                kind: FallbackKind::Missing,
            }
        } else {
            StampError {
                message: e.to_string(),
                kind: FallbackKind::Error,
            }
        }
    };
    let meta = fs::metadata(path).map_err(io_stamp_err)?;
    if !meta.is_file() {
        return Err(StampError {
            message: "not a regular file".into(),
            kind: FallbackKind::Missing,
        });
    }
    if meta.len() == 0 {
        return Err(StampError {
            message: "empty file".into(),
            kind: FallbackKind::Missing,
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

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::path::PathBuf;

    use super::is_network_path;
    use super::local_image_open_target;
    use super::normalize_windows_drive_path;
    use super::resolve_source;
    use super::validate_local_open_target;
    use crate::images::OpenTarget;
    use crate::images::ResolvedSource;

    #[test]
    fn resolves_local_remote_and_file_urls() {
        assert_eq!(
            resolve_source("https://example.com/a.png", None),
            ResolvedSource::Remote("https://example.com/a.png".into())
        );
        assert_eq!(
            resolve_source("diagram.png", Some(Path::new("/notes"))),
            ResolvedSource::Local(PathBuf::from("/notes/diagram.png"))
        );
        assert_eq!(
            resolve_source("file:///tmp/pic%201.png", None),
            ResolvedSource::Local(PathBuf::from("/tmp/pic 1.png"))
        );
        assert!(matches!(
            resolve_source("", None),
            ResolvedSource::Invalid(_)
        ));
        assert!(matches!(
            resolve_source("ftp://example.com/a.png", None),
            ResolvedSource::Invalid(_)
        ));
    }

    #[test]
    fn normalizes_windows_drive_paths_in_file_urls() {
        assert_eq!(
            normalize_windows_drive_path("/C:/images/photo.png"),
            "C:/images/photo.png"
        );
        assert_eq!(
            normalize_windows_drive_path("/d|/images/photo.png"),
            "d:/images/photo.png"
        );
        assert_eq!(
            normalize_windows_drive_path("/tmp/photo.png"),
            "/tmp/photo.png"
        );
        #[cfg(windows)]
        {
            assert_eq!(
                resolve_source("file:///C:/images/photo.png", Some(Path::new(r"D:\notes")),),
                ResolvedSource::Local(PathBuf::from("C:/images/photo.png"))
            );
            assert_eq!(
                resolve_source(
                    "file://localhost/C:/images/photo.png",
                    Some(Path::new(r"D:\notes")),
                ),
                ResolvedSource::Local(PathBuf::from("C:/images/photo.png"))
            );
        }
    }

    #[test]
    fn resolves_query_fragment_colons_and_windows_verbatim_paths() {
        let dir = tempfile::tempdir().unwrap();
        let diagram = dir.path().join("diagram.png");
        image::RgbaImage::from_pixel(16, 16, image::Rgba([1, 2, 3, 255]))
            .save(&diagram)
            .unwrap();
        assert_eq!(
            resolve_source("diagram.png?v=12:30", Some(dir.path())),
            ResolvedSource::Local(diagram.clone())
        );
        assert_eq!(
            resolve_source("diagram.png#fig:1", Some(dir.path())),
            ResolvedSource::Local(diagram)
        );
        assert!(matches!(
            resolve_source("data:image/png;base64,AA", Some(dir.path())),
            ResolvedSource::Invalid(_)
        ));

        // Windows verbatim disk paths are allowed while UNC and device paths
        // stay blocked.
        assert!(!is_network_path(r"\\?\C:\notes\photo.png"));
        assert!(!is_network_path(r"\\?\D:/notes/photo.png"));
        assert!(!is_network_path(r"\\?\C:"));
        assert!(is_network_path(r"\\?\UNC\server\share\photo.png"));
        assert!(is_network_path(r"\\.\COM1"));
        assert!(is_network_path(r"\\.\C:\notes\photo.png"));
        assert!(is_network_path(r"\\server\share\photo.png"));
        assert!(is_network_path("//server/share/photo.png"));
        assert!(is_network_path("//?/C:/notes/photo.png"));
        assert!(matches!(
            resolve_source("photo.png", Some(Path::new(r"\\?\C:\notes"))),
            ResolvedSource::Local(_)
        ));
        assert!(matches!(
            resolve_source("photo.png", Some(Path::new(r"\\?\UNC\server\share"))),
            ResolvedSource::Invalid(_)
        ));
    }

    #[test]
    fn preserves_leading_spaces_in_markdown_and_trims_html_src() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            resolve_source(" photo.png", Some(dir.path())),
            ResolvedSource::Local(dir.path().join(" photo.png"))
        );
        let mut cache = crate::markdown::SyntaxCache::default();
        let md_doc = "![spaced](< photo.png>)\n\n<img src=\"  photo.png  \" alt=\"html\" />\n";
        let idx = crate::markdown::parse(md_doc, &mut cache);
        let md = idx.formats(md_doc, 0..md_doc.len(), usize::MAX, None);
        assert_eq!(md.images.len(), 2);
        assert_eq!(md.images[0].file_src(), " photo.png");
        assert_eq!(
            resolve_source(md.images[0].file_src(), Some(dir.path())),
            ResolvedSource::Local(dir.path().join(" photo.png"))
        );
        assert_eq!(md.images[1].file_src(), "photo.png");
        assert_eq!(
            resolve_source(md.images[1].file_src(), Some(dir.path())),
            ResolvedSource::Local(dir.path().join("photo.png"))
        );
    }

    #[test]
    fn validates_local_open_target_extensions_symlinks_and_aliases() {
        let dir = tempfile::tempdir().unwrap();

        // Real PNG with `.png` extension passes; non-image extension or
        // mismatched format/extension is rejected before OS handoff.
        let good_png = dir.path().join("good.png");
        image::RgbaImage::from_pixel(20, 20, image::Rgba([10, 20, 30, 255]))
            .save(&good_png)
            .unwrap();
        assert!(validate_local_open_target(&good_png).is_ok());

        let polyglot_sh = dir.path().join("evil.sh");
        fs::copy(&good_png, &polyglot_sh).unwrap();
        assert!(validate_local_open_target(&polyglot_sh).is_err());

        let real_gif = dir.path().join("real.gif");
        image::RgbaImage::from_pixel(20, 20, image::Rgba([10, 20, 30, 255]))
            .save(&real_gif)
            .unwrap();
        let disguised_png = dir.path().join("disguised.png");
        fs::copy(&real_gif, &disguised_png).unwrap();
        assert!(validate_local_open_target(&disguised_png).is_err());

        #[cfg(unix)]
        {
            let symlink_to_sh = dir.path().join("symlink.png");
            std::os::unix::fs::symlink(&polyglot_sh, &symlink_to_sh).unwrap();
            assert!(validate_local_open_target(&symlink_to_sh).is_err());
        }

        // Supported JPEG and PNG extension aliases (`.jfif`, `.apng`) match
        // their file formats, while mismatched content is rejected.
        let jfif_path = dir.path().join("photo.jfif");
        image::RgbImage::from_pixel(20, 20, image::Rgb([10, 40, 90]))
            .save(&jfif_path)
            .unwrap();
        assert!(validate_local_open_target(&jfif_path).is_ok());
        assert_eq!(
            local_image_open_target("photo.jfif", Some(dir.path())),
            Some(OpenTarget::Local(jfif_path))
        );

        let apng_path = dir.path().join("anim.apng");
        image::RgbaImage::from_pixel(20, 20, image::Rgba([90, 40, 10, 255]))
            .save(&apng_path)
            .unwrap();
        assert!(validate_local_open_target(&apng_path).is_ok());
        assert_eq!(
            local_image_open_target("anim.apng", Some(dir.path())),
            Some(OpenTarget::Local(apng_path))
        );

        let spoofed_jfif = dir.path().join("spoof.jfif");
        fs::copy(&good_png, &spoofed_jfif).unwrap();
        assert!(validate_local_open_target(&spoofed_jfif).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn local_open_target_preserves_non_utf8_unix_directory_bytes() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        use std::path::PathBuf;

        let base = PathBuf::from(OsStr::from_bytes(b"/tmp/dir_\xff_notes"));
        let mut store = crate::images::ImageStore::default();
        let display = store.resolve(
            "pic.png",
            "Pic",
            Default::default(),
            crate::images::ImageMode::Block,
            Some(&base),
            (60, 20),
            crate::images::CellSize::default(),
            false,
        );
        let crate::images::ImageDisplay::Fallback(fb) = display else {
            panic!("expected Fallback in plain mode");
        };
        assert_eq!(
            fb.open_target,
            Some(crate::images::OpenTarget::Local(base.join("pic.png")))
        );
    }

    #[test]
    fn network_paths_and_non_image_open_targets_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("run.sh");
        std::fs::write(&script, "#!/bin/sh\necho hi\n").unwrap();

        assert!(matches!(
            crate::images::resolve_source("//server/share/photo.png", None),
            crate::images::ResolvedSource::Invalid(_)
        ));
        assert!(matches!(
            crate::images::resolve_source(r"\\server\share\photo.png", None),
            crate::images::ResolvedSource::Invalid(_)
        ));
        assert!(
            crate::images::OpenTarget::Local(script)
                .open_detached()
                .is_err()
        );
        assert!(
            crate::images::OpenTarget::Remote("file:///etc/passwd".into())
                .open_detached()
                .is_err()
        );
    }
}
