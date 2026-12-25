use std::io::Write;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;

use super::decode::*;
use super::kitty::*;
use super::probe::*;
use super::source::*;
use super::*;

#[test]
fn computes_aspect_preserving_block_and_inline_layouts() {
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
}

#[test]
fn encodes_chunked_kitty_transmission_and_placement() {
    let rgba = vec![255u8; 4000];
    let mut out = Vec::new();
    write_transmit_rgba(&mut out, 7, 10, 100, &rgba).unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(text.starts_with("\x1b_Ga=t,f=32,s=10,v=100,i=7,q=2,m=1;"));
    assert!(text.contains("\x1b\\\x1b_Gm=0,q=2;"));
    assert!(text.ends_with("\x1b\\"));

    let mut place = Vec::new();
    write_place_image(
        &mut place,
        KittyPlacement {
            image_id: 7,
            placement_id: 2,
            screen_x: 4,
            screen_y: 3,
            src_y: 40,
            src_w: 100,
            src_h: 60,
            cols: 10,
            rows: 3,
            z: 0,
        },
    )
    .unwrap();
    let place_text = String::from_utf8(place).unwrap();
    assert!(place_text.ends_with("\x1b_Ga=p,i=7,p=2,x=0,y=40,w=100,h=60,c=10,r=3,C=1,q=2\x1b\\"));

    let mut behind = Vec::new();
    write_place_image(
        &mut behind,
        KittyPlacement {
            image_id: 7,
            placement_id: 3,
            screen_x: 2,
            screen_y: 1,
            src_y: 0,
            src_w: 40,
            src_h: 20,
            cols: 4,
            rows: 1,
            z: -1,
        },
    )
    .unwrap();
    let behind_text = String::from_utf8(behind).unwrap();
    assert!(
        behind_text.ends_with("\x1b_Ga=p,i=7,p=3,x=0,y=0,w=40,h=20,c=4,r=1,z=-1,C=1,q=2\x1b\\")
    );
}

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
fn cache_budget_and_failure_cache_enforce_limits_without_thrashing() {
    let dir = tempfile::tempdir().unwrap();
    let img = image::RgbaImage::from_pixel(20, 20, image::Rgba([1, 2, 3, 255]));
    for i in 0..3 {
        img.save(dir.path().join(format!("img{i}.png"))).unwrap();
    }
    let mut store = ImageStore::with_limits(2, MAX_CACHED_BYTES);
    store.sync_decode = true;

    // First populate B and C (2 cached images).
    store.begin_frame();
    assert!(matches!(
        store.resolve(
            "img1.png",
            "1",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        ),
        ImageDisplay::Ready(_)
    ));
    assert!(matches!(
        store.resolve(
            "img2.png",
            "2",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        ),
        ImageDisplay::Ready(_)
    ));
    store.end_frame();
    assert_eq!(store.decoded.len(), 2);

    // Now request A, B, C in order: A and B fit in budget, C falls back and
    // is evicted so decoded count stays strictly <= 2.
    store.begin_frame();
    let d0 = store.resolve(
        "img0.png",
        "0",
        ImageSizeHint::default(),
        ImageMode::Block,
        Some(dir.path()),
        (60, 20),
        CellSize::default(),
        true,
    );
    let d1 = store.resolve(
        "img1.png",
        "1",
        ImageSizeHint::default(),
        ImageMode::Block,
        Some(dir.path()),
        (60, 20),
        CellSize::default(),
        true,
    );
    let d2 = store.resolve(
        "img2.png",
        "2",
        ImageSizeHint::default(),
        ImageMode::Block,
        Some(dir.path()),
        (60, 20),
        CellSize::default(),
        true,
    );
    store.end_frame();
    assert!(matches!(d0, ImageDisplay::Ready(_)));
    assert!(matches!(d1, ImageDisplay::Ready(_)));
    assert!(matches!(d2, ImageDisplay::Fallback(_)));
    assert!(store.decoded.len() <= 2);

    // Failure cache does not clear active entries and loop when exceeding
    // limit.
    let mut fail_store = ImageStore::with_limits(4, MAX_CACHED_BYTES);
    fail_store.max_failed_entries = 2;
    fail_store.sync_decode = true;
    // Valid 24-byte PNG header with corrupt payload so header probe passes
    // and pixel decode fails.
    let mut corrupt_png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec();
    corrupt_png.extend_from_slice(&20u32.to_be_bytes());
    corrupt_png.extend_from_slice(&20u32.to_be_bytes());
    corrupt_png.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
    for i in 0..4 {
        fs::write(dir.path().join(format!("bad{i}.png")), &corrupt_png).unwrap();
    }
    for round in 0..3 {
        fail_store.begin_frame();
        for i in 0..4 {
            let d = fail_store.resolve(
                &format!("bad{i}.png"),
                "bad",
                ImageSizeHint::default(),
                ImageMode::Block,
                Some(dir.path()),
                (60, 20),
                CellSize::default(),
                true,
            );
            assert!(matches!(d, ImageDisplay::Fallback(_)));
        }
        fail_store.end_frame();
        assert_eq!(fail_store.failed.len(), 4, "round {round}");
    }
}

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

#[test]
fn cache_invalidates_on_same_size_same_mtime_replacement_and_recovers_after_chmod() {
    let dir = tempfile::tempdir().unwrap();
    let red_path = dir.path().join("photo.bmp");
    let blue_path = dir.path().join("replacement.bmp");
    image::RgbaImage::from_pixel(20, 20, image::Rgba([255, 0, 0, 255]))
        .save(&red_path)
        .unwrap();
    image::RgbaImage::from_pixel(20, 20, image::Rgba([0, 0, 255, 255]))
        .save(&blue_path)
        .unwrap();
    let mtime = fs::metadata(&red_path).unwrap().modified().unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&blue_path)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    assert_eq!(
        fs::metadata(&red_path).unwrap().len(),
        fs::metadata(&blue_path).unwrap().len()
    );

    let mut store = ImageStore::synchronous();
    store.begin_frame();
    let first = store.resolve(
        "photo.bmp",
        "Photo",
        ImageSizeHint::default(),
        ImageMode::Block,
        Some(dir.path()),
        (60, 20),
        CellSize::default(),
        true,
    );
    store.end_frame();
    let ImageDisplay::Ready(first) = first else {
        panic!("expected Ready");
    };
    let (_, _, rgba1, _) = store.image_data(first.id).unwrap();
    assert_eq!(&rgba1[0..4], &[255, 0, 0, 255]);

    // Replace file with a different inode that has the exact same length
    // and modification timestamp.
    fs::rename(&blue_path, &red_path).unwrap();
    store.begin_frame();
    let second = store.resolve(
        "photo.bmp",
        "Photo",
        ImageSizeHint::default(),
        ImageMode::Block,
        Some(dir.path()),
        (60, 20),
        CellSize::default(),
        true,
    );
    store.end_frame();
    let ImageDisplay::Ready(second) = second else {
        panic!("expected Ready after replacement");
    };
    let (_, _, rgba2, _) = store.image_data(second.id).unwrap();
    assert_eq!(&rgba2[0..4], &[0, 0, 255, 255]);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perm_path = dir.path().join("locked.png");
        image::RgbaImage::from_pixel(20, 20, image::Rgba([0, 200, 0, 255]))
            .save(&perm_path)
            .unwrap();
        fs::set_permissions(&perm_path, fs::Permissions::from_mode(0o000)).unwrap();
        // Skip permission assertion if running as root where mode 000 is
        // still readable.
        if fs::File::open(&perm_path).is_err() {
            store.begin_frame();
            let denied = store.resolve(
                "locked.png",
                "Locked",
                ImageSizeHint::default(),
                ImageMode::Block,
                Some(dir.path()),
                (60, 20),
                CellSize::default(),
                true,
            );
            store.end_frame();
            assert!(matches!(denied, ImageDisplay::Fallback(_)));

            fs::set_permissions(&perm_path, fs::Permissions::from_mode(0o644)).unwrap();
            store.begin_frame();
            let recovered = store.resolve(
                "locked.png",
                "Locked",
                ImageSizeHint::default(),
                ImageMode::Block,
                Some(dir.path()),
                (60, 20),
                CellSize::default(),
                true,
            );
            store.end_frame();
            assert!(matches!(recovered, ImageDisplay::Ready(_)));
        } else {
            fs::set_permissions(&perm_path, fs::Permissions::from_mode(0o644)).unwrap();
        }
    }
}

#[test]
fn end_frame_reprioritizes_pending_queue_and_trims_oversized_caches() {
    let dir = tempfile::tempdir().unwrap();
    let mut corrupt_png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec();
    corrupt_png.extend_from_slice(&20u32.to_be_bytes());
    corrupt_png.extend_from_slice(&20u32.to_be_bytes());
    corrupt_png.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
    for i in 0..4 {
        fs::write(dir.path().join(format!("bad{i}.png")), &corrupt_png).unwrap();
    }

    // Frame 1 pins 4 headers and 4 failures above the limit of 2.
    let mut store = ImageStore::with_limits(4, MAX_CACHED_BYTES)
        .with_header_limit(2)
        .with_failed_limit(2);
    store.sync_decode = true;
    store.begin_frame();
    for i in 0..4 {
        let _ = store.resolve(
            &format!("bad{i}.png"),
            "bad",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        );
    }
    store.end_frame();
    assert_eq!(store.header_count(), 4);
    assert_eq!(store.failed_count(), 4);

    // Switching to an image-free frame clears pins and trims both caches
    // back to their limits immediately.
    store.begin_frame();
    store.end_frame();
    assert_eq!(store.header_count(), 2);
    assert_eq!(store.failed_count(), 2);

    // Deterministic pending-queue reprioritization test without a racing
    // worker thread: attach a dormant queue handle and check end_frame().
    let mut reprio = ImageStore::default();
    let queue = Arc::new((Mutex::new(DecodeQueue::default()), Condvar::new()));
    let (_tx, rx) = mpsc::channel::<DecodeResponse>();
    reprio.worker = Some(WorkerHandle {
        queue: Arc::clone(&queue),
        rx,
    });
    let make_key = |name: &str| {
        let p = dir.path().join(name);
        DecodeKey {
            stamp: file_stamp(&p).unwrap(),
            probed_dims: (20, 20),
            orientation: Orientation::NoTransforms,
            decoder_buffers: DecoderWorkBuffers::None,
            canvas_w: 20,
            canvas_h: 20,
            draw_w: 20,
            draw_h: 20,
            center_y: false,
        }
    };
    let keys: Vec<DecodeKey> = (0..4).map(|i| make_key(&format!("bad{i}.png"))).collect();
    {
        let mut state = queue.0.lock().unwrap();
        for k in &keys {
            state.pending.push_back(k.clone());
            state.active.insert(k.clone());
            reprio.in_flight.insert(k.clone());
        }
    }
    // New frame prioritizes keys[2], keys[3], keys[1] and drops keys[0].
    reprio.begin_frame();
    assert!(matches!(
        reprio.admit_and_request(&keys[2]),
        AdmitOutcome::Loading
    ));
    assert!(matches!(
        reprio.admit_and_request(&keys[3]),
        AdmitOutcome::Loading
    ));
    assert!(matches!(
        reprio.admit_and_request(&keys[1]),
        AdmitOutcome::Loading
    ));
    reprio.end_frame();

    assert_eq!(
        reprio.queued_decode_paths(),
        vec![
            keys[2].stamp.path.clone(),
            keys[3].stamp.path.clone(),
            keys[1].stamp.path.clone(),
        ]
    );
    assert!(!reprio.in_flight.contains(&keys[0]));
    assert!(reprio.in_flight.contains(&keys[1]));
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
    let key16 = DecodeKey {
        stamp: file_stamp(&png16_path).unwrap(),
        probed_dims: (100, 100),
        orientation: Orientation::NoTransforms,
        decoder_buffers: DecoderWorkBuffers::None,
        canvas_w: 100,
        canvas_h: 100,
        draw_w: 100,
        draw_h: 100,
        center_y: false,
    };
    let err = decode_canvas_with_limit(&key16, 40_000, MAX_FILE_BYTES).unwrap_err();
    assert!(!err.is_io);
    assert!(err.message.contains("memory limit"));

    // 1b. Simultaneous conversion, rotation, and resize budgets:
    //     - 100x100 RGBA8 unresized NoTransforms: stage1=40_000, stage3=80_000.
    //     - 100x100 RGBA16 unresized: stage1=80_000+40_000=120_000 -> rejected
    //       at 90_000.
    //     - 100x100 RGBA8 unresized Rotate90: rotate_peak=80_000 -> rejected at
    //       70_000.
    //     - 100x100 RGBA8 resized to 80x80: tmp=100*80*16=128_000,
    //       stage2=40_000+128_000+25_600=193_600 -> rejected at 150_000.
    assert!(decode_canvas_with_limit(&key16, 90_000, MAX_FILE_BYTES).is_err());

    let rgba8_path = dir.path().join("rgba8.png");
    image::RgbaImage::from_pixel(100, 100, image::Rgba([10, 20, 30, 255]))
        .save(&rgba8_path)
        .unwrap();
    let rgba_stamp = file_stamp(&rgba8_path).unwrap();
    let rgba_key = DecodeKey {
        stamp: rgba_stamp.clone(),
        probed_dims: (100, 100),
        orientation: Orientation::NoTransforms,
        decoder_buffers: DecoderWorkBuffers::None,
        canvas_w: 100,
        canvas_h: 100,
        draw_w: 100,
        draw_h: 100,
        center_y: false,
    };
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
    let rot_key = DecodeKey {
        stamp: file_stamp(&rot_jpg).unwrap(),
        probed_dims: (rot_probed.width, rot_probed.height),
        orientation: rot_probed.orientation,
        decoder_buffers: rot_probed.decoder_buffers,
        canvas_w: 100,
        canvas_h: 100,
        draw_w: 100,
        draw_h: 100,
        center_y: false,
    };
    assert!(decode_canvas_with_limit(&rot_key, 70_000, MAX_FILE_BYTES).is_err());
    assert!(decode_canvas_with_limit(&rot_key, 90_000, MAX_FILE_BYTES).is_ok());

    let resize_key = DecodeKey {
        stamp: rgba_stamp,
        probed_dims: (100, 100),
        orientation: Orientation::NoTransforms,
        decoder_buffers: DecoderWorkBuffers::None,
        canvas_w: 80,
        canvas_h: 80,
        draw_w: 80,
        draw_h: 80,
        center_y: false,
    };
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
    // Extract the image bitstream chunk (VP8L or VP8 ) starting at byte 12.
    let img_chunk = &base_webp[12..];

    // Build VP8X + image chunk + EXIF chunk (with `Exif\0\0` prefix).
    let app1 = build_exif_rotate90_app1();
    let exif_payload = &app1[4..]; // `Exif\0\0` + TIFF Rotate90
    let mut body = Vec::new();
    // VP8X chunk: flags=0x08 (EXIF), width-1 = 39, height-1 = 19.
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
fn deferred_responses_drain_obsolete_buffers_and_transient_io_errors_recover() {
    let dir = tempfile::tempdir().unwrap();
    let p0 = dir.path().join("a.png");
    let p1 = dir.path().join("b.png");
    image::RgbaImage::from_pixel(20, 20, image::Rgba([10, 20, 30, 255]))
        .save(&p0)
        .unwrap();
    image::RgbaImage::from_pixel(20, 20, image::Rgba([40, 50, 60, 255]))
        .save(&p1)
        .unwrap();

    // 1. Obsolete completed responses in the bounded channel are drained during
    //    end_frame without changing layout while active ones stay deferred
    //    until release.
    let mut store = ImageStore::default();
    let queue = Arc::new((Mutex::new(DecodeQueue::default()), Condvar::new()));
    let (tx, rx) = mpsc::sync_channel::<DecodeResponse>(WORKER_RESPONSE_BOUND);
    store.worker = Some(WorkerHandle { queue, rx });
    let k0 = DecodeKey {
        stamp: file_stamp(&p0).unwrap(),
        probed_dims: (20, 20),
        orientation: Orientation::NoTransforms,
        decoder_buffers: DecoderWorkBuffers::None,
        canvas_w: 20,
        canvas_h: 20,
        draw_w: 20,
        draw_h: 20,
        center_y: false,
    };
    let k1 = DecodeKey {
        stamp: file_stamp(&p1).unwrap(),
        probed_dims: (20, 20),
        orientation: Orientation::NoTransforms,
        decoder_buffers: DecoderWorkBuffers::None,
        canvas_w: 20,
        canvas_h: 20,
        draw_w: 20,
        draw_h: 20,
        center_y: false,
    };
    store.in_flight.insert(k0.clone());
    store.in_flight.insert(k1.clone());
    tx.send(DecodeResponse {
        key: k0.clone(),
        result: Ok(vec![0; 20 * 20 * 4]),
    })
    .unwrap();
    tx.send(DecodeResponse {
        key: k1.clone(),
        result: Ok(vec![0; 20 * 20 * 4]),
    })
    .unwrap();

    // Frame keeps only k1: k0 is dropped immediately, k1 stays deferred.
    store.begin_frame();
    assert!(matches!(
        store.admit_and_request(&k1),
        AdmitOutcome::Loading
    ));
    store.end_frame();
    assert!(!store.in_flight.contains(&k0));
    assert!(store.in_flight.contains(&k1));
    assert_eq!(store.deferred_response_count(), 1);
    assert!(store.decoded.is_empty());

    // Frame with no images drops the deferred buffer for k1 immediately.
    store.begin_frame();
    store.end_frame();
    assert_eq!(store.deferred_response_count(), 0);
    assert!(!store.has_pending());

    // 2. Transient I/O failure cools down, retries after expiry, recovers, and
    //    stops retrying after MAX_TRANSIENT_RETRIES attempts.
    let mut retry_store = ImageStore::synchronous();
    retry_store.begin_frame();
    let PlannedDisplay::Pending { key, .. } = retry_store.plan_geometry(
        "a.png",
        "a",
        ImageSizeHint::default(),
        ImageMode::Block,
        Some(dir.path()),
        (60, 20),
        CellSize::default(),
        true,
    ) else {
        panic!("expected Pending");
    };
    retry_store.frame_keys.insert(key.clone());
    retry_store.in_flight.insert(key.clone());
    assert!(retry_store.finish_decode(DecodeResponse {
        key: key.clone(),
        result: Err(DecodeError {
            message: "temporarily locked".into(),
            is_io: true,
            changed: false,
            allow_open: false,
        }),
    }));
    retry_store.end_frame();

    // During cooldown, plan_geometry returns Fallback without retrying and
    // next_retry_at exposes the wakeup deadline for the event loop.
    retry_store.begin_frame();
    let cooled = retry_store.plan_geometry(
        "a.png",
        "a",
        ImageSizeHint::default(),
        ImageMode::Block,
        Some(dir.path()),
        (60, 20),
        CellSize::default(),
        true,
    );
    assert!(matches!(cooled, PlannedDisplay::Fallback(_)));
    assert!(retry_store.next_retry_at().is_some());

    // After cooldown expires, resolve retries and succeeds.
    retry_store.expire_transient_failures();
    retry_store.begin_frame();
    let recovered = retry_store.resolve(
        "a.png",
        "a",
        ImageSizeHint::default(),
        ImageMode::Block,
        Some(dir.path()),
        (60, 20),
        CellSize::default(),
        true,
    );
    retry_store.end_frame();
    assert!(matches!(recovered, ImageDisplay::Ready(_)));
    assert_eq!(retry_store.failed_count(), 0);
    assert!(retry_store.next_retry_at().is_none());

    // Exhaust MAX_TRANSIENT_RETRIES attempts -> retry stops permanently.
    let mut capped = ImageStore::default();
    capped.frame_keys.insert(key.clone());
    for _ in 0..MAX_TRANSIENT_RETRIES {
        capped.in_flight.insert(key.clone());
        capped.finish_decode(DecodeResponse {
            key: key.clone(),
            result: Err(DecodeError {
                message: "io error".into(),
                is_io: true,
                changed: false,
                allow_open: false,
            }),
        });
    }
    capped.expire_transient_failures();
    capped.begin_frame();
    assert!(matches!(
        capped.plan_geometry(
            "a.png",
            "a",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        ),
        PlannedDisplay::Fallback(_)
    ));
    assert!(capped.next_retry_at().is_none());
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
fn decode_revalidates_file_stamp_preserves_header_retry_and_normalizes_windows_file_urls() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("queued.png");
    image::RgbaImage::from_pixel(20, 20, image::Rgba([10, 20, 30, 255]))
        .save(&path)
        .unwrap();
    let old_stamp = file_stamp(&path).unwrap();
    let key = DecodeKey {
        stamp: old_stamp.clone(),
        probed_dims: (20, 20),
        orientation: Orientation::NoTransforms,
        decoder_buffers: DecoderWorkBuffers::None,
        canvas_w: 20,
        canvas_h: 20,
        draw_w: 20,
        draw_h: 20,
        center_y: false,
    };

    // 1. Replacing the file while queued triggers `changed: true` instead of
    //    decoding with stale metadata or bypassing size limits.
    let replacement = dir.path().join("replacement.png");
    image::RgbaImage::from_pixel(40, 40, image::Rgba([200, 10, 10, 255]))
        .save(&replacement)
        .unwrap();
    fs::rename(&replacement, &path).unwrap();
    let err = decode_canvas_with_limit(&key, MAX_DECODE_ALLOC, MAX_FILE_BYTES).unwrap_err();
    assert!(err.changed);

    // Enforce file size limit on the opened file descriptor.
    let fresh_key = DecodeKey {
        stamp: file_stamp(&path).unwrap(),
        ..key.clone()
    };
    let too_big = decode_canvas_with_limit(&fresh_key, MAX_DECODE_ALLOC, 16).unwrap_err();
    assert!(too_big.changed);

    // 2. Retry deadline stays scheduled when the file is still unavailable
    //    during header/metadata probing on subsequent redraws.
    let mut store = ImageStore::default();
    store.begin_frame();
    let PlannedDisplay::Pending { key: pkey, .. } = store.plan_geometry(
        "queued.png",
        "q",
        ImageSizeHint::default(),
        ImageMode::Block,
        Some(dir.path()),
        (60, 20),
        CellSize::default(),
        true,
    ) else {
        panic!("expected Pending");
    };
    store.frame_keys.insert(pkey.clone());
    store.in_flight.insert(pkey.clone());
    store.finish_decode(DecodeResponse {
        key: pkey,
        result: Err(DecodeError {
            message: "temporarily unavailable".into(),
            is_io: true,
            changed: false,
            allow_open: false,
        }),
    });
    store.end_frame();

    // Remove the file so the next frame fails in file_stamp() before
    // reaching self.failed lookup; retry deadline must remain scheduled.
    fs::remove_file(&path).unwrap();
    store.begin_frame();
    let missing = store.plan_geometry(
        "queued.png",
        "q",
        ImageSizeHint::default(),
        ImageMode::Block,
        Some(dir.path()),
        (60, 20),
        CellSize::default(),
        true,
    );
    store.end_frame();
    assert!(matches!(missing, PlannedDisplay::Fallback(_)));
    assert!(store.next_retry_at().is_some());

    // 2b. Relative path (including a relative symlink whose target
    //     disappears) also preserves its transient retry deadline even when
    //     canonicalize() fails.
    #[cfg(unix)]
    {
        let real_target = dir.path().join("real_target.png");
        image::RgbaImage::from_pixel(20, 20, image::Rgba([5, 6, 7, 255]))
            .save(&real_target)
            .unwrap();
        let sub = dir.path().join("sub");
        fs::create_dir_all(&sub).unwrap();
        let symlink_path = sub.join("alias.png");
        std::os::unix::fs::symlink(&real_target, &symlink_path).unwrap();
        let mut rel_store = ImageStore::default();
        rel_store.begin_frame();
        let PlannedDisplay::Pending { key: rkey, .. } = rel_store.plan_geometry(
            "sub/alias.png",
            "a",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        ) else {
            panic!("expected Pending for symlink");
        };
        rel_store.frame_keys.insert(rkey.clone());
        rel_store.in_flight.insert(rkey.clone());
        rel_store.finish_decode(DecodeResponse {
            key: rkey,
            result: Err(DecodeError {
                message: "temporarily unavailable".into(),
                is_io: true,
                changed: false,
                allow_open: false,
            }),
        });
        rel_store.end_frame();
        // Remove both target and symlink so canonicalize() fails
        // completely.
        fs::remove_file(&real_target).unwrap();
        fs::remove_file(&symlink_path).unwrap();
        rel_store.begin_frame();
        let _ = rel_store.plan_geometry(
            "sub/alias.png",
            "a",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        );
        rel_store.end_frame();
        assert!(rel_store.next_retry_at().is_some());
    }

    // 3. Windows drive-letter normalization in file:// URLs.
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
fn open_target_validates_image_extension_and_animated_webp_enforces_memory_budget() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Real PNG with `.png` extension passes; non-image extension or
    //    mismatched format/extension is rejected before OS handoff.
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

    // 2. Animated WebP (`VP8X` ANIM bit 0x02) accounts for frame + compositing
    //    canvas + alpha plane buffers in decode memory checks.
    let frame_img = image::RgbaImage::from_pixel(40, 20, image::Rgba([10, 80, 160, 255]));
    let static_webp = dir.path().join("frame.webp");
    frame_img.save(&static_webp).unwrap();
    let raw_static = fs::read(&static_webp).unwrap();
    let vp8l_chunk = &raw_static[12..];

    let mut anim_body = Vec::new();
    // VP8X with ANIM flag (0x02) + ALPHA flag (0x10), 40x20.
    anim_body.extend_from_slice(b"VP8X");
    anim_body.extend_from_slice(&10u32.to_le_bytes());
    anim_body.extend_from_slice(&[0x12, 0, 0, 0]);
    anim_body.extend_from_slice(&(40u32 - 1).to_le_bytes()[..3]);
    anim_body.extend_from_slice(&(20u32 - 1).to_le_bytes()[..3]);
    // ANIM chunk: 6 bytes (bgra + loop count).
    anim_body.extend_from_slice(b"ANIM");
    anim_body.extend_from_slice(&6u32.to_le_bytes());
    anim_body.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    // ANMF chunk: 16-byte header + VP8L chunk.
    let anmf_payload_len = 16 + vp8l_chunk.len();
    anim_body.extend_from_slice(b"ANMF");
    anim_body.extend_from_slice(&(anmf_payload_len as u32).to_le_bytes());
    anim_body.extend_from_slice(&[0, 0, 0]); // frame_x = 0
    anim_body.extend_from_slice(&[0, 0, 0]); // frame_y = 0
    anim_body.extend_from_slice(&(40u32 - 1).to_le_bytes()[..3]);
    anim_body.extend_from_slice(&(20u32 - 1).to_le_bytes()[..3]);
    anim_body.extend_from_slice(&[100, 0, 0]); // duration
    anim_body.push(0); // flags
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

    let anim_key = DecodeKey {
        stamp: file_stamp(&anim_path).unwrap(),
        probed_dims: (40, 20),
        orientation: Orientation::NoTransforms,
        decoder_buffers: DecoderWorkBuffers::WebPAnimated,
        canvas_w: 40,
        canvas_h: 20,
        draw_w: 40,
        draw_h: 20,
        center_y: false,
    };
    // 40x20 RGBA8 output is 3_200 bytes (stage3=6_400), and animated WebP
    // working memory adds 2*3_200 + 800 + 2_304 (48x32 YUV) = 12_704 bytes
    // -> rejected at 12_000 and accepted at 16_000.
    let err = decode_canvas_with_limit(&anim_key, 12_000, MAX_FILE_BYTES).unwrap_err();
    assert!(err.message.contains("memory limit"));
    assert!(decode_canvas_with_limit(&anim_key, 16_000, MAX_FILE_BYTES).is_ok());

    // 3. Static lossy VP8X WebP with an actual ALPH chunk + VP8 keyframe
    //    reserves temp RGBA + alpha plane + macroblock-aligned VP8 YUV frame +
    //    2x compressed partition buffers (~11_900 bytes total) -> rejected at
    //    11_000 and accepted at 12_500.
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
    alph_payload.push(0x00); // uncompressed raw alpha, no filter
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
    let alpha_key = DecodeKey {
        stamp: file_stamp(&static_alpha_path).unwrap(),
        probed_dims: (40, 20),
        orientation: Orientation::NoTransforms,
        decoder_buffers: DecoderWorkBuffers::WebPStaticAlpha,
        canvas_w: 40,
        canvas_h: 20,
        draw_w: 40,
        draw_h: 20,
        center_y: false,
    };
    let alpha_err = decode_canvas_with_limit(&alpha_key, 11_000, MAX_FILE_BYTES).unwrap_err();
    assert!(alpha_err.message.contains("memory limit"));
    let decoded_alpha = decode_canvas_with_limit(&alpha_key, 12_500, MAX_FILE_BYTES).unwrap();
    assert_eq!(decoded_alpha.len(), 40 * 20 * 4);
    assert_eq!(decoded_alpha[3], 200);

    // 4. pending_paths is pruned on end_frame even when no worker started.
    let mut no_worker = ImageStore::with_limits(0, 0);
    no_worker.begin_frame();
    let PlannedDisplay::Pending { key: pkey, .. } = no_worker.plan_geometry(
        "good.png",
        "good",
        ImageSizeHint::default(),
        ImageMode::Block,
        Some(dir.path()),
        (60, 20),
        CellSize::default(),
        true,
    ) else {
        panic!("expected Pending");
    };
    assert_eq!(no_worker.admit_and_request(&pkey), AdmitOutcome::Deferred);
    no_worker.end_frame();
    assert_eq!(no_worker.pending_path_count(), 0);

    // 5. Initial probe I/O failure schedules a bounded retry even before any
    //    worker decode has ever run.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let locked = dir.path().join("initial_locked.png");
        fs::copy(&good_png, &locked).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::File::open(&locked).is_err() {
            let mut probe_store = ImageStore::default();
            probe_store.begin_frame();
            let _ = probe_store.plan_geometry(
                "initial_locked.png",
                "locked",
                ImageSizeHint::default(),
                ImageMode::Block,
                Some(dir.path()),
                (60, 20),
                CellSize::default(),
                true,
            );
            probe_store.end_frame();
            assert!(probe_store.next_retry_at().is_some());

            for _ in 0..MAX_TRANSIENT_RETRIES {
                probe_store.expire_transient_failures();
                probe_store.begin_frame();
                let _ = probe_store.plan_geometry(
                    "initial_locked.png",
                    "locked",
                    ImageSizeHint::default(),
                    ImageMode::Block,
                    Some(dir.path()),
                    (60, 20),
                    CellSize::default(),
                    true,
                );
                probe_store.end_frame();
            }
            assert!(probe_store.next_retry_at().is_none());
        }
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o644)).unwrap();
    }
}

#[test]
fn progressive_jpeg_memory_budget_windows_verbatim_paths_and_within_frame_plan_reuse() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Real progressive SOF2 (0xC2) 3-component 4:4:4 JPEG fixture: verify
    //    header probing, coefficient + u64 mask memory accounting, and real
    //    progressive decoding.
    let mut prog_jpg = Vec::new();
    prog_jpg.extend_from_slice(&[0xFF, 0xD8]); // SOI
    // DQT table 0 (64 entries of 1)
    prog_jpg.extend_from_slice(&[0xFF, 0xDB, 0x00, 0x43, 0x00]);
    prog_jpg.extend_from_slice(&[1u8; 64]);
    // SOF2 progressive, 48x32, 3 components (4:4:4, 1x1 sampling)
    prog_jpg.extend_from_slice(&[0xFF, 0xC2, 0x00, 0x11, 0x08]);
    prog_jpg.extend_from_slice(&32u16.to_be_bytes());
    prog_jpg.extend_from_slice(&48u16.to_be_bytes());
    prog_jpg.extend_from_slice(&[3, 1, 0x11, 0, 2, 0x11, 0, 3, 0x11, 0]);
    // DHT DC table 0: single 1-bit code `0` -> symbol 0 (DC diff = 0)
    prog_jpg.extend_from_slice(&[0xFF, 0xC4, 0x00, 0x14, 0x00]);
    prog_jpg.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x00]);
    // DHT AC table 0: single 1-bit code `0` -> symbol 0 (EOB)
    prog_jpg.extend_from_slice(&[0xFF, 0xC4, 0x00, 0x14, 0x10]);
    prog_jpg.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x00]);
    // 48x32 = 6*4 = 24 blocks per component.
    // Scan 1: DC for all 3 components (72 zero bits = 9 bytes).
    prog_jpg.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x0C, 3, 1, 0, 2, 0, 3, 0, 0, 0, 0]);
    prog_jpg.extend_from_slice(&[0u8; 9]);
    // Scans 2..=4: AC (1..=63) for each component (24 zero bits = 3 bytes).
    for comp in 1u8..=3 {
        prog_jpg.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x08, 1, comp, 0, 1, 63, 0]);
        prog_jpg.extend_from_slice(&[0u8; 3]);
    }
    prog_jpg.extend_from_slice(&[0xFF, 0xD9]); // EOI
    let prog_path = dir.path().join("real_progressive.jpg");
    fs::write(&prog_path, &prog_jpg).unwrap();

    let prog_probed = probe_header(&prog_path).unwrap();
    assert_eq!(
        prog_probed.decoder_buffers,
        DecoderWorkBuffers::JpegProgressive(3)
    );
    assert_eq!((prog_probed.width, prog_probed.height), (48, 32));

    // For 48x32 progressive 3-component JPEG:
    // output = 4_608, coeffs = 48*32*3*2 = 9_216, masks = 24*3*8 = 576,
    // file_len = prog_jpg.len() (~197) -> decode_peak ~ 14_597.
    // Without mask_bytes, peak would be ~14_021; assert rejection at
    // 14_300 and real progressive decode success at 16_000.
    let prog_key = DecodeKey {
        stamp: file_stamp(&prog_path).unwrap(),
        probed_dims: (48, 32),
        orientation: Orientation::NoTransforms,
        decoder_buffers: DecoderWorkBuffers::JpegProgressive(3),
        canvas_w: 48,
        canvas_h: 32,
        draw_w: 48,
        draw_h: 32,
        center_y: false,
    };
    let prog_err = decode_canvas_with_limit(&prog_key, 14_300, MAX_FILE_BYTES).unwrap_err();
    assert!(prog_err.message.contains("memory limit"));
    let decoded_prog = decode_canvas_with_limit(&prog_key, 16_000, MAX_FILE_BYTES).unwrap();
    assert_eq!(decoded_prog.len(), 48 * 32 * 4);

    // 1b. Lossless VP8L WebP reserves predictor/color/entropy transform
    //     working buffers (and a 4-byte/px temporary RGBA buffer for
    //     non-alpha RGB8 VP8L) even for small inline preview targets.
    let vp8l_400_path = dir.path().join("lossless_400.webp");
    image::RgbaImage::from_pixel(400, 400, image::Rgba([20, 60, 140, 255]))
        .save(&vp8l_400_path)
        .unwrap();
    let vp8l_probed = probe_header(&vp8l_400_path).unwrap();
    assert_eq!(
        vp8l_probed.decoder_buffers,
        DecoderWorkBuffers::WebPLossless
    );
    // 400x400 RGBA8 output = 640_000, stage2 (resize to 4x4) = 665_664,
    // VP8L transform allowance = 100*100*12 = 120_000 -> stage1 = 760_000.
    let vp8l_key = DecodeKey {
        stamp: file_stamp(&vp8l_400_path).unwrap(),
        probed_dims: (400, 400),
        orientation: Orientation::NoTransforms,
        decoder_buffers: DecoderWorkBuffers::WebPLossless,
        canvas_w: 4,
        canvas_h: 4,
        draw_w: 4,
        draw_h: 4,
        center_y: true,
    };
    let vp8l_err = decode_canvas_with_limit(&vp8l_key, 700_000, MAX_FILE_BYTES).unwrap_err();
    assert!(vp8l_err.message.contains("memory limit"));
    assert!(decode_canvas_with_limit(&vp8l_key, 800_000, MAX_FILE_BYTES).is_ok());

    // Non-alpha RGB8 VP8L: output = 480_000, temporary RGBA = 640_000,
    // transforms = 120_000 -> decode_peak = 1_240_000 (convert_peak alone
    // is 1_120_000) -> rejected at 1_150_000, accepted at 1_300_000.
    let vp8l_rgb_path = dir.path().join("lossless_rgb_400.webp");
    image::RgbImage::from_pixel(400, 400, image::Rgb([20, 60, 140]))
        .save(&vp8l_rgb_path)
        .unwrap();
    let vp8l_rgb_key = DecodeKey {
        stamp: file_stamp(&vp8l_rgb_path).unwrap(),
        probed_dims: (400, 400),
        orientation: Orientation::NoTransforms,
        decoder_buffers: DecoderWorkBuffers::WebPLossless,
        canvas_w: 4,
        canvas_h: 4,
        draw_w: 4,
        draw_h: 4,
        center_y: true,
    };
    let rgb_err = decode_canvas_with_limit(&vp8l_rgb_key, 1_150_000, MAX_FILE_BYTES).unwrap_err();
    assert!(rgb_err.message.contains("memory limit"));
    assert!(decode_canvas_with_limit(&vp8l_rgb_key, 1_300_000, MAX_FILE_BYTES).is_ok());

    // 1c. Valid 28-byte lossless WebP (< 30 bytes) passes header probing,
    //     open validation, and pixel decoding.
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
    let tiny_key = DecodeKey {
        stamp: file_stamp(&tiny_webp_path).unwrap(),
        probed_dims: (1, 1),
        orientation: Orientation::NoTransforms,
        decoder_buffers: DecoderWorkBuffers::WebPLossless,
        canvas_w: 1,
        canvas_h: 1,
        draw_w: 1,
        draw_h: 1,
        center_y: false,
    };
    assert_eq!(
        decode_canvas_with_limit(&tiny_key, MAX_DECODE_ALLOC, MAX_FILE_BYTES)
            .unwrap()
            .len(),
        4
    );

    // 1d. Colons inside query strings or fragments do not look like URL
    //     schemes, so local query/fragment fallback still resolves.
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

    // 2. Windows verbatim disk paths are allowed while UNC and device paths
    //    stay blocked.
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

    // 3. Repeated plan_geometry calls with the same key in one normal frame
    //    reuse the cached plan until begin_frame() resets it.
    let dup_path = dir.path().join("dup.png");
    image::RgbaImage::from_pixel(40, 20, image::Rgba([10, 20, 30, 255]))
        .save(&dup_path)
        .unwrap();
    let mut store = ImageStore::default();
    store.begin_frame();
    let first = store.plan_geometry(
        "dup.png",
        "dup",
        ImageSizeHint::default(),
        ImageMode::Block,
        Some(dir.path()),
        (60, 20),
        CellSize::default(),
        true,
    );
    // Replace the file mid-frame; both an identical caption and a different
    // caption in the same frame reuse the cached file stamp without
    // re-reading or re-probing the modified file.
    image::RgbaImage::from_pixel(160, 120, image::Rgba([200, 10, 10, 255]))
        .save(&dup_path)
        .unwrap();
    let second = store.plan_geometry(
        "dup.png",
        "dup",
        ImageSizeHint::default(),
        ImageMode::Block,
        Some(dir.path()),
        (60, 20),
        CellSize::default(),
        true,
    );
    assert_eq!(first, second);
    let diff_caption = store.plan_geometry(
        "dup.png",
        "different caption",
        ImageSizeHint::default(),
        ImageMode::Block,
        Some(dir.path()),
        (60, 20),
        CellSize::default(),
        true,
    );
    let (first_cols, first_rows) = match &first {
        PlannedDisplay::Pending { cols, rows, .. } => (*cols, *rows),
        other => panic!("expected Pending, got {other:?}"),
    };
    let (diff_cols, diff_rows) = match &diff_caption {
        PlannedDisplay::Pending { cols, rows, .. } => (*cols, *rows),
        other => panic!("expected Pending, got {other:?}"),
    };
    assert_eq!((first_cols, first_rows), (diff_cols, diff_rows));

    // Next frame clears the within-frame cache and observes the new image.
    store.begin_frame();
    let next_frame = store.plan_geometry(
        "dup.png",
        "dup",
        ImageSizeHint::default(),
        ImageMode::Block,
        Some(dir.path()),
        (60, 20),
        CellSize::default(),
        true,
    );
    assert_ne!(first, next_frame);
}

#[test]
fn vp8x_lossless_trailing_separator_async_open_and_leading_space_paths() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Extended VP8X container inspects the actual bitstream chunk:
    //    VP8X+ALPHA+EXIF wrapping VP8L selects WebPLossless (not
    //    WebPStaticAlpha).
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

    // 2. Trailing separator spelling (`photo.png/` vs `photo.png`) must not
    //    share a frame_stamps cache entry.
    #[cfg(unix)]
    {
        let good_png = dir.path().join("sep_target.png");
        image::RgbaImage::from_pixel(20, 20, image::Rgba([10, 20, 30, 255]))
            .save(&good_png)
            .unwrap();
        let mut sep_store = ImageStore::default();
        sep_store.begin_frame();
        let bad = sep_store.plan_geometry(
            "sep_target.png/",
            "bad",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        );
        let good = sep_store.plan_geometry(
            "sep_target.png",
            "good",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        );
        sep_store.end_frame();
        assert!(matches!(bad, PlannedDisplay::Fallback(_)));
        assert!(matches!(good, PlannedDisplay::Pending { .. }));
    }

    // 3. request_open runs full JPEG validation on a background worker and
    //    surfaces failures asynchronously via poll_finished/take_open_error.
    let corrupt_jpg = dir.path().join("corrupt.jpg");
    let mut bad_jpeg = Vec::new();
    bad_jpeg.extend_from_slice(&[0xFF, 0xD8]); // SOI
    bad_jpeg.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x0B, 0x08]); // SOF0, len=11, 8-bit
    bad_jpeg.extend_from_slice(&16u16.to_be_bytes()); // height=16
    bad_jpeg.extend_from_slice(&16u16.to_be_bytes()); // width=16
    bad_jpeg.extend_from_slice(&[0x01, 0x01, 0x11, 0x00]); // 1 component
    bad_jpeg.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x02]); // invalid SOS
    fs::write(&corrupt_jpg, &bad_jpeg).unwrap();
    assert!(probe_header(&corrupt_jpg).is_ok());

    let mut open_store = ImageStore::default();
    assert!(
        open_store
            .request_open(OpenTarget::Local(corrupt_jpg))
            .is_ok()
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while !open_store.poll_finished() {
        assert!(Instant::now() < deadline, "async open validation timed out");
        thread::sleep(Duration::from_millis(5));
    }
    assert!(open_store.take_open_error().is_some());
    assert!(!open_store.has_pending());

    // 4. Preview memory-limit failures keep Ctrl-click OpenTarget available.
    let img_path = dir.path().join("photo.png");
    image::RgbaImage::from_pixel(20, 20, image::Rgba([10, 20, 30, 255]))
        .save(&img_path)
        .unwrap();
    let mut mem_store = ImageStore::default();
    mem_store.begin_frame();
    let PlannedDisplay::Pending { key: pkey, .. } = mem_store.plan_geometry(
        "photo.png",
        "Photo",
        ImageSizeHint::default(),
        ImageMode::Block,
        Some(dir.path()),
        (60, 20),
        CellSize::default(),
        true,
    ) else {
        panic!("expected Pending");
    };
    mem_store.frame_keys.insert(pkey.clone());
    mem_store.in_flight.insert(pkey.clone());
    mem_store.finish_decode(DecodeResponse {
        key: pkey,
        result: Err(DecodeError {
            message: "decoded image exceeds memory limit".into(),
            is_io: false,
            changed: false,
            allow_open: true,
        }),
    });
    mem_store.end_frame();

    mem_store.begin_frame();
    let PlannedDisplay::Fallback(fb) = mem_store.plan_geometry(
        "photo.png",
        "Photo",
        ImageSizeHint::default(),
        ImageMode::Block,
        Some(dir.path()),
        (60, 20),
        CellSize::default(),
        true,
    ) else {
        panic!("expected Fallback after memory-limit failure");
    };
    assert_eq!(fb.open_target, Some(OpenTarget::Local(img_path)));

    // 5. Leading/trailing spaces in Markdown angle-bracket destinations are
    //    preserved when resolving local paths, while HTML src attributes strip
    //    leading/trailing ASCII whitespace per HTML URL rules.
    assert_eq!(
        resolve_source(" photo.png", Some(dir.path())),
        ResolvedSource::Local(dir.path().join(" photo.png"))
    );
    let mut cache = crate::markdown::SyntaxCache::default();
    let md_doc = "![spaced](< photo.png>)\n\n<img src=\"  photo.png  \" alt=\"html\" />\n";
    let idx = crate::markdown::parse(md_doc, &mut cache);
    let md = idx.formats(md_doc, 0..md_doc.len(), usize::MAX, None);
    assert_eq!(md.images.len(), 2);
    assert_eq!(md.images[0].src, " photo.png");
    assert_eq!(
        resolve_source(&md.images[0].src, Some(dir.path())),
        ResolvedSource::Local(dir.path().join(" photo.png"))
    );
    assert_eq!(md.images[1].src, "photo.png");
    assert_eq!(
        resolve_source(&md.images[1].src, Some(dir.path())),
        ResolvedSource::Local(dir.path().join("photo.png"))
    );
}

#[test]
fn retry_count_preserved_in_flight_header_revalidation_and_truncated_open_rejected() {
    let dir = tempfile::tempdir().unwrap();

    // 1. While a transient decode retry is in flight (so the key is in
    //    `frame_keys`/`in_flight` rather than `frame_failed`), `end_frame()`
    //    must retain its previous `FailedEntry` even under failure-cache
    //    pressure so retry attempts count up to MAX_TRANSIENT_RETRIES and stop.
    let retry_png = dir.path().join("retry_count.png");
    image::RgbaImage::from_pixel(20, 20, image::Rgba([10, 20, 30, 255]))
        .save(&retry_png)
        .unwrap();
    let mut retry_store = ImageStore::default().with_failed_limit(4);
    let dormant_queue = Arc::new((Mutex::new(DecodeQueue::default()), Condvar::new()));
    let (_tx, rx) = mpsc::channel::<DecodeResponse>();
    retry_store.worker = Some(WorkerHandle {
        queue: Arc::clone(&dormant_queue),
        rx,
    });
    // Populate 4 other pinned failed entries so `failed.len()` exceeds
    // `max_failed_entries` whenever `retry_count.png` is also in `failed`.
    let base_retry_stamp = file_stamp(&retry_png).unwrap();
    let mut pinned_failed_keys = Vec::new();
    for i in 0..4 {
        let mut st = base_retry_stamp.clone();
        st.path = dir.path().join(format!("pinned_fail_{i}.png"));
        let fk = DecodeKey {
            stamp: st,
            probed_dims: (20, 20),
            orientation: Orientation::NoTransforms,
            decoder_buffers: DecoderWorkBuffers::None,
            canvas_w: 20,
            canvas_h: 20,
            draw_w: 20,
            draw_h: 20,
            center_y: false,
        };
        retry_store.failed.insert(
            fk.clone(),
            FailedEntry {
                reason: "corrupt".into(),
                last_used: 100 + i as u64,
                retry_after: None,
                attempts: MAX_TRANSIENT_RETRIES,
                source_path: None,
                allow_open: false,
            },
        );
        pinned_failed_keys.push(fk);
    }
    for attempt in 1..=MAX_TRANSIENT_RETRIES {
        retry_store.begin_frame();
        for fk in &pinned_failed_keys {
            retry_store.frame_failed.insert(fk.clone());
        }
        if attempt > 1 {
            for entry in retry_store.failed.values_mut() {
                if entry.retry_after.is_some() {
                    entry.retry_after = Some(Instant::now() - Duration::from_secs(1));
                }
            }
        }
        let PlannedDisplay::Pending { key, .. } = retry_store.plan_geometry(
            "retry_count.png",
            "retry",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        ) else {
            panic!("expected Pending on retry attempt {attempt}");
        };
        assert!(matches!(
            retry_store.admit_and_request(&key),
            AdmitOutcome::Loading
        ));
        retry_store.end_frame();
        if attempt > 1 {
            assert!(
                retry_store.failed.contains_key(&key),
                "in-flight retry must retain previous FailedEntry under cache pressure"
            );
        }
        assert!(retry_store.finish_decode(DecodeResponse {
            key: key.clone(),
            result: Err(DecodeError {
                message: "transient I/O error".into(),
                is_io: true,
                changed: false,
                allow_open: false,
            }),
        }));
        let entry = retry_store.failed.get(&key).expect("failed entry");
        assert_eq!(entry.attempts, attempt);
        if attempt < MAX_TRANSIENT_RETRIES {
            assert!(entry.retry_after.is_some());
        } else {
            assert!(entry.retry_after.is_none());
        }
    }
    // After MAX_TRANSIENT_RETRIES, the next frame must stay Fallback and NOT
    // schedule another retry even under failure-cache pressure.
    retry_store.begin_frame();
    for fk in &pinned_failed_keys {
        retry_store.frame_failed.insert(fk.clone());
    }
    assert!(matches!(
        retry_store.plan_geometry(
            "retry_count.png",
            "retry",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        ),
        PlannedDisplay::Fallback(_)
    ));
    assert!(retry_store.next_retry_at().is_none());

    // 2. validate_local_open_target rejects truncated PNG, BMP, and GIF files
    //    whose headers parse via `into_decoder()` but whose pixel data is
    //    corrupt/truncated, while accepting valid images.
    assert!(validate_local_open_target(&retry_png).is_ok());

    let trunc_png = dir.path().join("trunc.png");
    let full_png = fs::read(&retry_png).unwrap();
    fs::write(&trunc_png, &full_png[..full_png.len() / 2]).unwrap();
    assert!(
        validate_local_open_target(&trunc_png).is_err(),
        "truncated PNG must be rejected before handing to external viewer"
    );

    let valid_bmp = dir.path().join("valid.bmp");
    image::RgbImage::from_pixel(24, 24, image::Rgb([40, 120, 200]))
        .save(&valid_bmp)
        .unwrap();
    let valid_bytes = fs::read(&valid_bmp).unwrap();
    let trunc_bmp = dir.path().join("trunc.bmp");
    fs::write(&trunc_bmp, &valid_bytes[..60]).unwrap();
    assert!(
        validate_local_open_target(&trunc_bmp).is_err(),
        "truncated BMP must be rejected before handing to external viewer"
    );

    let valid_gif = dir.path().join("valid.gif");
    image::RgbaImage::from_pixel(32, 32, image::Rgba([20, 180, 90, 255]))
        .save(&valid_gif)
        .unwrap();
    let full_gif = fs::read(&valid_gif).unwrap();
    let trunc_gif = dir.path().join("trunc.gif");
    fs::write(&trunc_gif, &full_gif[..full_gif.len() / 2]).unwrap();
    assert!(
        validate_local_open_target(&trunc_gif).is_err(),
        "truncated GIF must be rejected before handing to external viewer"
    );

    // 2b. Supported JPEG and PNG extension aliases (`.jfif`, `.apng`) match
    //     their file formats for both direct opening and linked image routing,
    //     while mismatched content is still rejected.
    let jfif_path = dir.path().join("photo.jfif");
    image::RgbImage::from_pixel(20, 20, image::Rgb([10, 40, 90]))
        .save(&jfif_path)
        .unwrap();
    assert!(validate_local_open_target(&jfif_path).is_ok());
    assert_eq!(
        local_image_open_target("photo.jfif", Some(dir.path())),
        Some(OpenTarget::Local(jfif_path.clone()))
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

    // PNG bytes misnamed `.jfif` must still fail content-vs-extension checks.
    let spoofed_jfif = dir.path().join("spoof.jfif");
    fs::copy(&retry_png, &spoofed_jfif).unwrap();
    assert!(validate_local_open_target(&spoofed_jfif).is_err());

    // 2c. Truncated JPEG scans (missing EOI) must be rejected by both
    //     validate_local_open_target and preview decoding even when non-strict
    //     JPEG decoding would return partial pixels, and an embedded EXIF
    //     thumbnail EOI must not mask a truncated main scan.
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
    let full_jpg = fs::read(&full_jpg_path).unwrap();
    assert!(validate_local_open_target(&full_jpg_path).is_ok());

    let trunc_jpg_path = dir.path().join("trunc128.jpg");
    fs::write(&trunc_jpg_path, &full_jpg[..full_jpg.len() / 2]).unwrap();
    assert!(
        validate_local_open_target(&trunc_jpg_path).is_err(),
        "truncated JPEG scan must be rejected by validate_local_open_target"
    );
    let mut jpg_store = ImageStore::synchronous();
    jpg_store.begin_frame();
    let trunc_display = jpg_store.resolve(
        "trunc128.jpg",
        "trunc",
        ImageSizeHint::default(),
        ImageMode::Block,
        Some(dir.path()),
        (60, 20),
        CellSize::default(),
        true,
    );
    jpg_store.end_frame();
    assert!(
        matches!(trunc_display, ImageDisplay::Fallback(_)),
        "truncated JPEG scan must produce an error fallback rather than Ready"
    );

    // Embed a fake APP1 payload containing `FF D8 ... FF D9` before the real
    // scan: complete file succeeds, truncated main scan still fails.
    let fake_thumb = [0xFFu8, 0xD8, 0x00, 0xFF, 0xD9];
    let mut with_thumb = Vec::new();
    with_thumb.extend_from_slice(&full_jpg[..2]);
    with_thumb.extend_from_slice(&[0xFF, 0xE1]);
    with_thumb.extend_from_slice(&((2 + fake_thumb.len()) as u16).to_be_bytes());
    with_thumb.extend_from_slice(&fake_thumb);
    with_thumb.extend_from_slice(&full_jpg[2..]);
    let with_thumb_ok = dir.path().join("thumb_ok.jpg");
    fs::write(&with_thumb_ok, &with_thumb).unwrap();
    assert!(validate_local_open_target(&with_thumb_ok).is_ok());
    let with_thumb_trunc = dir.path().join("thumb_trunc.jpg");
    fs::write(&with_thumb_trunc, &with_thumb[..with_thumb.len() / 2]).unwrap();
    assert!(
        validate_local_open_target(&with_thumb_trunc).is_err(),
        "embedded APP1 thumbnail EOI must not hide a truncated main scan"
    );

    // 2d. Multi-scan (non-interleaved) baseline JPEG detection and memory
    //     budget: normal 3-component interleaved JPEG probes as JpegBaseline,
    //     while a 3-component baseline JPEG whose first SOS has Ns=1 probes as
    //     JpegMultiScan(3) and counts full-image i32 coefficient planes.
    assert_eq!(
        probe_header(&full_jpg_path).unwrap().decoder_buffers,
        DecoderWorkBuffers::JpegBaseline
    );
    let mut multi_scan = Vec::new();
    multi_scan.extend_from_slice(&[0xFF, 0xD8]); // SOI
    // SOF0: len=17 (8 + 3*3), precision=8, height=512, width=512, 3 components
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
    let peak_512 = decode::estimate_decode_peak(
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
    let peak_6k = decode::estimate_decode_peak(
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

    // 3. Replacing a 40x80 BMP with an 80x40 BMP while queued causes
    //    decode_canvas to detect the header mismatch on the opened handle and
    //    return changed=true rather than locking in distorted geometry.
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
    assert_eq!(tall_key.probed_dims, (40, 80));
    {
        let mut w = fs::OpenOptions::new().write(true).open(&bmp_path).unwrap();
        w.write_all(&wide_bytes).unwrap();
        w.sync_all().unwrap();
        w.set_modified(orig_mtime).unwrap();
    }
    let mut stale_key = tall_key;
    stale_key.stamp = file_stamp(&bmp_path).unwrap();
    let err = decode_canvas(&stale_key)
        .expect_err("dimension change under same FileStamp must fail with changed=true");
    assert!(err.changed);

    // 4. Repeated frozen frames editing a large alt string must keep only the
    //    active frame's plan instead of accumulating every intermediate edit.
    let mut frozen_store = ImageStore::default();
    frozen_store.set_gesture_frozen(true);
    let base_alt = "x".repeat(4096);
    for i in 0..200 {
        frozen_store.begin_frame();
        let alt = format!("{base_alt}_{i}");
        let _ = frozen_store.plan_geometry(
            "flip.bmp",
            &alt,
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            false,
        );
        frozen_store.end_frame();
    }
    assert!(
        frozen_store.last_frame_plans.len() <= 1 && frozen_store.curr_frame_plans.is_empty(),
        "frozen frames must not accumulate stale intermediate plans (got last={}, curr={})",
        frozen_store.last_frame_plans.len(),
        frozen_store.curr_frame_plans.len()
    );
}

#[test]
fn vp8_partition_budget_frozen_pin_eviction_and_indexed_transient_retry() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Lossy VP8 memory budget accounts for concurrent compressed partition
    //    allocations (~2x file size) alongside YUV planes and pixel output.
    let peak = decode::estimate_decode_peak(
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

    // 2. Across 50 frozen frames each showing a different image, obsolete
    //    header pins are released on every frame so caches enforce their limits
    //    instead of accumulating all 50 images.
    let mut frozen_pin_store = ImageStore::default().with_header_limit(4);
    let dormant = Arc::new((Mutex::new(DecodeQueue::default()), Condvar::new()));
    let (_tx, rx) = mpsc::channel::<DecodeResponse>();
    frozen_pin_store.worker = Some(WorkerHandle {
        queue: Arc::clone(&dormant),
        rx,
    });
    frozen_pin_store.set_gesture_frozen(true);
    for i in 0..50 {
        let name = format!("frozen_{i}.svg");
        let p = dir.path().join(&name);
        fs::write(&p, b"<svg></svg>").unwrap();
        frozen_pin_store.begin_frame();
        let _ = frozen_pin_store.plan_geometry(
            &name,
            "s",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        );
        frozen_pin_store.end_frame();
    }
    assert!(
        frozen_pin_store.headers.len() <= 4,
        "frozen frames must release obsolete header pins (got {})",
        frozen_pin_store.headers.len()
    );
    assert_eq!(frozen_pin_store.frame_headers.len(), 1);
    assert_eq!(frozen_pin_store.last_frame_plans.len(), 1);

    // 3. Indexed transient retry lookup avoids scanning unrelated failures on
    //    missing images while still preserving retries for matching paths.
    let target_png = dir.path().join("transient_target.png");
    image::RgbaImage::from_pixel(20, 20, image::Rgba([10, 20, 30, 255]))
        .save(&target_png)
        .unwrap();
    let mut idx_store = ImageStore::default();
    let base_stamp = file_stamp(&target_png).unwrap();
    for i in 0..64 {
        let mut st = base_stamp.clone();
        st.path = dir.path().join(format!("unrelated_{i}.png"));
        let k = DecodeKey {
            stamp: st,
            probed_dims: (20, 20),
            orientation: Orientation::NoTransforms,
            decoder_buffers: DecoderWorkBuffers::None,
            canvas_w: 20,
            canvas_h: 20,
            draw_w: 20,
            draw_h: 20,
            center_y: false,
        };
        idx_store.frame_keys.insert(k.clone());
        idx_store.in_flight.insert(k.clone());
        idx_store.finish_decode(DecodeResponse {
            key: k,
            result: Err(DecodeError {
                message: "io".into(),
                is_io: true,
                changed: false,
                allow_open: false,
            }),
        });
    }
    idx_store.begin_frame();
    let PlannedDisplay::Pending { key: tkey, .. } = idx_store.plan_geometry(
        "transient_target.png",
        "t",
        ImageSizeHint::default(),
        ImageMode::Block,
        Some(dir.path()),
        (60, 20),
        CellSize::default(),
        true,
    ) else {
        panic!("expected Pending");
    };
    idx_store.frame_keys.insert(tkey.clone());
    idx_store.in_flight.insert(tkey.clone());
    idx_store.finish_decode(DecodeResponse {
        key: tkey,
        result: Err(DecodeError {
            message: "io".into(),
            is_io: true,
            changed: false,
            allow_open: false,
        }),
    });
    idx_store.end_frame();

    // Remove the file so plan_geometry enters the Missing +
    // preserve_transient_retry path; unrelated missing paths build the index
    // once and stay O(1), while transient_target.png still preserves its retry
    // deadline.
    fs::remove_file(&target_png).unwrap();
    idx_store.begin_frame();
    for i in 0..32 {
        let _ = idx_store.plan_geometry(
            &format!("absent_{i}.png"),
            "m",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        );
    }
    assert!(!idx_store.retry_failed_index_dirty);
    assert!(idx_store.next_retry_at().is_none());
    let _ = idx_store.plan_geometry(
        "transient_target.png",
        "t",
        ImageSizeHint::default(),
        ImageMode::Block,
        Some(dir.path()),
        (60, 20),
        CellSize::default(),
        true,
    );
    assert!(
        idx_store.next_retry_at().is_some(),
        "indexed lookup must still preserve transient retry deadline for matching path"
    );

    // 4. `poll_next_input_or_image` honors an expired retry deadline even when
    //    unrelated background work is still pending (`has_pending() == true`).
    let mut pending_retry_store = ImageStore::default();
    let dormant_q = Arc::new((Mutex::new(DecodeQueue::default()), Condvar::new()));
    let (_dtx, drx) = mpsc::channel::<DecodeResponse>();
    pending_retry_store.worker = Some(WorkerHandle {
        queue: dormant_q,
        rx: drx,
    });
    pending_retry_store.in_flight_opens = 1;
    pending_retry_store.frame_retry_at = Some(Instant::now() - Duration::from_millis(10));
    assert!(pending_retry_store.has_pending());
    assert!(pending_retry_store.next_retry_at().is_some());
    let mut observed_timeouts = Vec::new();
    let woke = crate::poll_next_input_or_image(
        &mut pending_retry_store,
        false,
        |timeout| {
            observed_timeouts.push(timeout);
            Ok(false)
        },
        || panic!("read_fn must not run when retry deadline is already due"),
    )
    .unwrap();
    assert_eq!(woke, None);
    assert!(
        observed_timeouts.iter().all(|d| d.is_zero()),
        "expired retry deadline must wake immediately even while has_pending() is true"
    );

    // 5. Worker thread startup failures (both decode worker and open worker)
    //    degrade cleanly to fallback/error messages instead of panicking or
    //    leaving dangling in-flight state.
    let fail_png = dir.path().join("worker_fail.png");
    image::RgbaImage::from_pixel(20, 20, image::Rgba([20, 40, 60, 255]))
        .save(&fail_png)
        .unwrap();
    let mut fail_worker_store = ImageStore {
        fail_worker_spawn: true,
        ..ImageStore::default()
    };
    fail_worker_store.begin_frame();
    let PlannedDisplay::Pending { key: fkey, .. } = fail_worker_store.plan_geometry(
        "worker_fail.png",
        "w",
        ImageSizeHint::default(),
        ImageMode::Block,
        Some(dir.path()),
        (60, 20),
        CellSize::default(),
        true,
    ) else {
        panic!("expected Pending before admit");
    };
    let outcome = fail_worker_store.admit_and_request(&fkey);
    assert!(
        matches!(outcome, AdmitOutcome::Failed(ref msg) if msg.contains("image worker unavailable")),
        "decode worker spawn failure must return AdmitOutcome::Failed (got {outcome:?})"
    );
    fail_worker_store.end_frame();
    assert!(!fail_worker_store.has_pending());
    assert!(fail_worker_store.failed.contains_key(&fkey));

    let open_err = fail_worker_store
        .request_open(OpenTarget::Local(fail_png))
        .expect_err("open worker spawn failure must return Err instead of panicking");
    assert!(open_err.contains("image opener unavailable"));
    assert!(!fail_worker_store.has_pending());

    // 6. Reusing a frozen plan carries its file stamp forward into
    //    `curr_frame_stamps` so a second differently captioned reference to the
    //    same path stays consistent across consecutive frozen frames even if
    //    the file was removed on disk.
    let dup_png = dir.path().join("frozen_dup.png");
    image::RgbaImage::from_pixel(20, 20, image::Rgba([30, 90, 150, 255]))
        .save(&dup_png)
        .unwrap();
    let mut dup_store = ImageStore::synchronous();
    // Frame 1 decodes `frozen_dup.png`; frame 2 plans it warm as Ready so
    // `last_frame_plans` caches the Ready plan before freezing.
    for _ in 0..2 {
        dup_store.begin_frame();
        assert!(matches!(
            dup_store.resolve(
                "frozen_dup.png",
                "cap A",
                ImageSizeHint::default(),
                ImageMode::Block,
                Some(dir.path()),
                (60, 20),
                CellSize::default(),
                true,
            ),
            ImageDisplay::Ready(_)
        ));
        dup_store.end_frame();
    }

    // Remove the file, then run frozen frame 1 (reusing cap A) and frozen
    // frame 2 (planning both cap A and a new cap B). Both must stay Ready.
    fs::remove_file(&dup_png).unwrap();
    dup_store.set_gesture_frozen(true);
    dup_store.begin_frame();
    assert!(matches!(
        dup_store.plan_geometry(
            "frozen_dup.png",
            "cap A",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        ),
        PlannedDisplay::Ready(_, _)
    ));
    dup_store.end_frame();

    dup_store.begin_frame();
    let plan_a = dup_store.plan_geometry(
        "frozen_dup.png",
        "cap A",
        ImageSizeHint::default(),
        ImageMode::Block,
        Some(dir.path()),
        (60, 20),
        CellSize::default(),
        true,
    );
    let plan_b = dup_store.plan_geometry(
        "frozen_dup.png",
        "cap B",
        ImageSizeHint::default(),
        ImageMode::Block,
        Some(dir.path()),
        (60, 20),
        CellSize::default(),
        true,
    );
    dup_store.end_frame();
    assert!(matches!(plan_a, PlannedDisplay::Ready(_, _)));
    assert!(
        matches!(plan_b, PlannedDisplay::Ready(_, _)),
        "differently captioned reference to same path must reuse carried frozen stamp"
    );

    // 7. Duplicate references sharing a transiently failing path both receive
    //    the retry deadline and pins (without double-incrementing attempts), so
    //    scrolling away from the first reference during a frozen frame still
    //    preserves `next_retry_at()`.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let locked_dir = dir.path().join("locked_dir");
        fs::create_dir_all(&locked_dir).unwrap();
        let locked_img = locked_dir.join("pic.png");
        image::RgbaImage::from_pixel(20, 20, image::Rgba([10, 20, 30, 255]))
            .save(&locked_img)
            .unwrap();
        fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o000)).unwrap();

        let mut retry_dup = ImageStore::default();
        retry_dup.begin_frame();
        let _ = retry_dup.plan_geometry(
            "locked_dir/pic.png",
            "first",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        );
        let _ = retry_dup.plan_geometry(
            "locked_dir/pic.png",
            "second",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        );
        retry_dup.end_frame();

        if let Some(expected_deadline) = retry_dup.next_retry_at() {
            // Confirm attempts was incremented only once despite two
            // references.
            assert_eq!(retry_dup.probe_retries.values().next().unwrap().attempts, 1);

            // Next frozen frame keeps ONLY "second": retry deadline must stay.
            retry_dup.set_gesture_frozen(true);
            retry_dup.begin_frame();
            let _ = retry_dup.plan_geometry(
                "locked_dir/pic.png",
                "second",
                ImageSizeHint::default(),
                ImageMode::Block,
                Some(dir.path()),
                (60, 20),
                CellSize::default(),
                true,
            );
            retry_dup.end_frame();
            assert_eq!(
                retry_dup.next_retry_at(),
                Some(expected_deadline),
                "second duplicate reference must retain probe retry deadline when first scrolls \
                 off"
            );
        }
        let _ = fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o755));

        // Removing a previously unreadable file referenced twice with different
        // alt text must clear its obsolete probe retry instead of restoring an
        // expired deadline on every subsequent frame.
        let perm_file = dir.path().join("vanish.png");
        image::RgbaImage::from_pixel(16, 16, image::Rgba([10, 20, 30, 255]))
            .save(&perm_file)
            .unwrap();
        let _ = fs::set_permissions(&perm_file, fs::Permissions::from_mode(0o000));
        let mut vanish_store = ImageStore::default();
        vanish_store.begin_frame();
        let _ = vanish_store.plan_geometry(
            "vanish.png",
            "A",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        );
        let _ = vanish_store.plan_geometry(
            "vanish.png",
            "B",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        );
        vanish_store.end_frame();
        if vanish_store.next_retry_at().is_some() {
            vanish_store.expire_transient_failures();
            let _ = fs::set_permissions(&perm_file, fs::Permissions::from_mode(0o644));
            fs::remove_file(&perm_file).unwrap();
            for _ in 0..2 {
                vanish_store.begin_frame();
                let _ = vanish_store.plan_geometry(
                    "vanish.png",
                    "A",
                    ImageSizeHint::default(),
                    ImageMode::Block,
                    Some(dir.path()),
                    (60, 20),
                    CellSize::default(),
                    true,
                );
                let _ = vanish_store.plan_geometry(
                    "vanish.png",
                    "B",
                    ImageSizeHint::default(),
                    ImageMode::Block,
                    Some(dir.path()),
                    (60, 20),
                    CellSize::default(),
                    true,
                );
                vanish_store.end_frame();
                assert!(
                    vanish_store.next_retry_at().is_none(),
                    "obsolete probe retry must be cleared once the unreadable file becomes missing"
                );
            }
        } else {
            let _ = fs::set_permissions(&perm_file, fs::Permissions::from_mode(0o644));
        }

        // Replacing a previously unreadable file with permanently invalid
        // (cacheable header error) bytes must also clear obsolete probe
        // retries.
        let corrupt_file = dir.path().join("turns_corrupt.png");
        image::RgbaImage::from_pixel(16, 16, image::Rgba([10, 20, 30, 255]))
            .save(&corrupt_file)
            .unwrap();
        let _ = fs::set_permissions(&corrupt_file, fs::Permissions::from_mode(0o000));
        let mut corrupt_store = ImageStore::default();
        corrupt_store.begin_frame();
        let _ = corrupt_store.plan_geometry(
            "turns_corrupt.png",
            "A",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        );
        let _ = corrupt_store.plan_geometry(
            "turns_corrupt.png",
            "B",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        );
        corrupt_store.end_frame();
        if corrupt_store.next_retry_at().is_some() {
            corrupt_store.expire_transient_failures();
            let _ = fs::set_permissions(&corrupt_file, fs::Permissions::from_mode(0o644));
            fs::write(&corrupt_file, b"not an image at all").unwrap();
            for _ in 0..2 {
                corrupt_store.begin_frame();
                let _ = corrupt_store.plan_geometry(
                    "turns_corrupt.png",
                    "A",
                    ImageSizeHint::default(),
                    ImageMode::Block,
                    Some(dir.path()),
                    (60, 20),
                    CellSize::default(),
                    true,
                );
                let _ = corrupt_store.plan_geometry(
                    "turns_corrupt.png",
                    "B",
                    ImageSizeHint::default(),
                    ImageMode::Block,
                    Some(dir.path()),
                    (60, 20),
                    CellSize::default(),
                    true,
                );
                corrupt_store.end_frame();
                assert!(
                    corrupt_store.next_retry_at().is_none(),
                    "obsolete probe retry must be cleared once header error is cacheable"
                );
            }
        } else {
            let _ = fs::set_permissions(&corrupt_file, fs::Permissions::from_mode(0o644));
        }
    }

    // 8. Truncated PNG and BMP files whose on-disk metadata is unchanged must
    //    fail persistently (no retry scheduled) instead of bouncing between
    //    loading placeholders and error labels.
    let trunc_png = dir.path().join("truncated.png");
    image::RgbaImage::from_pixel(200, 200, image::Rgba([20, 40, 60, 255]))
        .save(&trunc_png)
        .unwrap();
    let full_png = fs::read(&trunc_png).unwrap();
    fs::write(&trunc_png, &full_png[..full_png.len() / 2]).unwrap();

    let trunc_bmp = dir.path().join("truncated.bmp");
    image::RgbaImage::from_pixel(200, 200, image::Rgba([20, 40, 60, 255]))
        .save(&trunc_bmp)
        .unwrap();
    let full_bmp = fs::read(&trunc_bmp).unwrap();
    fs::write(&trunc_bmp, &full_bmp[..full_bmp.len() / 2]).unwrap();

    let mut trunc_store = ImageStore::synchronous();
    for name in ["truncated.png", "truncated.bmp"] {
        trunc_store.begin_frame();
        let display = trunc_store.resolve(
            name,
            "img",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        );
        trunc_store.end_frame();
        assert!(
            matches!(
                display,
                ImageDisplay::Fallback(FallbackImage {
                    kind: FallbackKind::Error,
                    ..
                })
            ),
            "{name} should fail decode"
        );
        assert!(
            trunc_store.next_retry_at().is_none(),
            "unchanged truncated {name} must not schedule transient retries"
        );
    }

    // 9. A valid file plus a trailing-slash spelling (`photo.png` and
    //    `photo.png/`) must not collide in `stable_path_key` or schedule
    //    infinite `NotADirectory` retries.
    #[cfg(unix)]
    {
        let valid_photo = dir.path().join("photo_dir_err.png");
        image::RgbaImage::from_pixel(16, 16, image::Rgba([10, 20, 30, 255]))
            .save(&valid_photo)
            .unwrap();
        assert_ne!(
            stable_path_key(&valid_photo).into_os_string(),
            stable_path_key(&dir.path().join("photo_dir_err.png/")).into_os_string(),
            "trailing slash spelling must stay distinct from the regular file key"
        );
        let mut slash_store = ImageStore::synchronous();
        slash_store.begin_frame();
        let _ = slash_store.resolve(
            "photo_dir_err.png/",
            "bad",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        );
        let _ = slash_store.resolve(
            "photo_dir_err.png",
            "good",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        );
        slash_store.end_frame();
        assert!(
            slash_store.next_retry_at().is_none(),
            "NotADirectory failure on photo.png/ must be permanent with no retries"
        );
    }

    // 10. A single large image on a high-DPI viewport (e.g. 5040x1657 on a
    //     128x40 grid with 40x72 cells) must scale down proportionally so its
    //     RGBA canvas fits within `MAX_CACHED_BYTES`.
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
fn probes_renders_and_validates_svg_images() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Basic SVG with explicit size and semi-transparent fill tests straight
    //    RGBA alpha demultiplication.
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
    // Straight (demultiplied) RGBA pixel at center should be close to (0, 128,
    // 255, 128), not premultiplied (~0, 64, 128, 128).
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
            width: Some(crate::markdown::HtmlDimension::Pixels(40)),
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
}
