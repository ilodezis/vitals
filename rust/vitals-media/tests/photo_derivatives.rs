use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};

use image::codecs::jpeg::JpegEncoder;
use image::metadata::Orientation;
use image::{
    DynamicImage, GenericImageView, ImageDecoder, ImageFormat, ImageReader, Rgb, RgbImage, Rgba,
    RgbaImage,
};
use vitals_core::db::Db;
use vitals_media::photo_derivatives::{
    backfill, delete_file_and_derivatives, delete_file_and_derivatives_async, derive, derive_async,
    derived_key, download_url_for_file, is_derived, make_derivatives, missing, original_key,
    page_derived_key, photo_keys, photo_urls, preview_urls_for_file, remove_derivatives,
    thumb_url_for_file, write_pdf_page_previews, write_pdf_page_previews_async, SCREEN, THUMB,
};
use vitals_media::UploadPathError;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: std::path::PathBuf,
}

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "vitals-media-test-{}-{}",
            std::process::id(),
            TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(path.join("uploads")).unwrap();
        Self { path }
    }

    fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn jpeg_bytes(size: (u32, u32), orientation: Option<u16>) -> Vec<u8> {
    let img = RgbImage::from_pixel(size.0, size.1, Rgb([200, 150, 120]));
    let mut buf = Vec::new();
    {
        let mut encoder = JpegEncoder::new_with_quality(&mut buf, 80);
        encoder.encode_image(&img).expect("encode test jpeg");
    }
    match orientation {
        Some(value) => insert_exif_orientation(&buf, value),
        None => buf,
    }
}

fn exif_orientation_chunk(orientation: u16) -> Vec<u8> {
    let mut v = Vec::new();
    // TIFF header: little-endian magic + IFD0 offset 8.
    v.extend_from_slice(b"II*\0");
    v.extend_from_slice(&8u32.to_le_bytes());
    // IFD0: one entry.
    v.extend_from_slice(&1u16.to_le_bytes());
    // Orientation tag (0x0112), type SHORT (3), count 1, value.
    v.extend_from_slice(&0x0112u16.to_le_bytes());
    v.extend_from_slice(&3u16.to_le_bytes());
    v.extend_from_slice(&1u32.to_le_bytes());
    v.extend_from_slice(&orientation.to_le_bytes());
    v.extend_from_slice(&[0, 0]);
    // No next IFD.
    v.extend_from_slice(&0u32.to_le_bytes());
    v
}

fn insert_exif_orientation(jpeg: &[u8], orientation: u16) -> Vec<u8> {
    let mut payload = b"Exif\0\0".to_vec();
    payload.extend_from_slice(&exif_orientation_chunk(orientation));
    let mut out = Vec::with_capacity(jpeg.len() + payload.len() + 4);
    out.extend_from_slice(&jpeg[..2]); // SOI
    out.push(0xFF);
    out.push(0xE1); // APP1
    out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
    out.extend_from_slice(&payload);
    out.extend_from_slice(&jpeg[2..]);
    out
}

fn png_with_alpha_bytes() -> Vec<u8> {
    let img = RgbaImage::from_pixel(800, 600, Rgba([10, 20, 30, 128]));
    let mut buf = std::io::Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(img)
        .write_to(&mut buf, ImageFormat::Png)
        .unwrap();
    buf.into_inner()
}

fn put(static_dir: &TempDir, data: &[u8], ext: &str) -> String {
    let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let key = format!("uploads/{:x}{n}{ext}", std::process::id());
    let path = static_dir.path().join(&key);
    fs::write(path, data).unwrap();
    key
}

fn open_image(static_dir: &TempDir, key: &str) -> DynamicImage {
    image::open(static_dir.path().join(key)).expect("open derived image")
}

// Names

#[test]
fn a_copy_is_named_after_its_original_and_leads_back_to_it() {
    let key = "uploads/ab12.jpeg";
    assert_eq!(
        derived_key(key, THUMB),
        "uploads/derived/ab12.jpeg.thumb.webp"
    );
    assert_eq!(
        derived_key(key, SCREEN),
        "uploads/derived/ab12.jpeg.screen.webp"
    );
    assert_eq!(original_key(&derived_key(key, THUMB)).as_deref(), Some(key));
    assert_eq!(
        original_key("derived/ab12.jpeg.screen.webp").as_deref(),
        Some("ab12.jpeg")
    );
}

#[test]
fn anything_else_is_not_a_copy() {
    for key in [
        "ab12.jpeg",
        "labs/ab12.pdf",
        "derived/ab12.jpeg",
        "derived/.thumb.webp",
        "other/ab.jpeg.thumb.webp",
    ] {
        assert_eq!(original_key(key), None, "{key}");
        assert!(!is_derived(key), "{key}");
    }
    assert!(is_derived("uploads/derived/ab12.jpeg.thumb.webp"));
}

#[test]
fn the_urls_name_the_original_and_both_copies() {
    let urls = photo_urls("uploads/ab12.jpeg");
    assert_eq!(urls["url"], "/static/uploads/ab12.jpeg");
    assert_eq!(
        urls["thumb_url"],
        "/static/uploads/derived/ab12.jpeg.thumb.webp"
    );
    assert_eq!(
        urls["screen_url"],
        "/static/uploads/derived/ab12.jpeg.screen.webp"
    );
}

// Making them

#[test]
fn a_phone_photo_gets_a_tile_and_a_screen_copy() {
    let dir = TempDir::new();
    let key = put(&dir, &jpeg_bytes((2000, 1500), None), ".jpeg");
    let original = fs::read(dir.path().join(&key)).unwrap();

    assert!(derive(&key, dir.path()));

    let screen = open_image(&dir, &derived_key(&key, SCREEN));
    let thumb = open_image(&dir, &derived_key(&key, THUMB));
    assert_eq!(screen.color(), image::ColorType::Rgb8);
    assert_eq!((screen.width(), screen.height()), (1600, 1200));
    assert_eq!((thumb.width(), thumb.height()), (480, 360));
    // The files really are WebP.
    assert_eq!(
        image::guess_format(&fs::read(dir.path().join(derived_key(&key, THUMB))).unwrap()).unwrap(),
        ImageFormat::WebP
    );
    // The original is left exactly as it came.
    assert_eq!(fs::read(dir.path().join(&key)).unwrap(), original);
}

#[test]
fn the_camera_rotation_is_baked_in_and_exif_is_dropped() {
    let dir = TempDir::new();
    // Orientation 6: stored landscape, shown rotated 90° — a portrait shot.
    let key = put(&dir, &jpeg_bytes((2000, 1500), Some(6)), ".jpeg");
    assert!(derive(&key, dir.path()));

    let screen = open_image(&dir, &derived_key(&key, SCREEN));
    assert_eq!((screen.width(), screen.height()), (1200, 1600));
    let derived_path = dir.path().join(derived_key(&key, SCREEN));
    let reader = ImageReader::open(&derived_path)
        .unwrap()
        .with_guessed_format()
        .unwrap();
    let mut decoder = reader.into_decoder().unwrap();
    assert!(decoder.exif_metadata().unwrap().is_none());
    assert_eq!(decoder.orientation().unwrap(), Orientation::NoTransforms);
}

#[test]
fn a_small_photo_is_not_scaled_up() {
    let dir = TempDir::new();
    let key = put(&dir, &jpeg_bytes((640, 480), None), ".jpeg");
    assert!(derive(&key, dir.path()));
    assert_eq!(
        (
            open_image(&dir, &derived_key(&key, SCREEN)).width(),
            open_image(&dir, &derived_key(&key, SCREEN)).height()
        ),
        (640, 480)
    );
    assert_eq!(
        (
            open_image(&dir, &derived_key(&key, THUMB)).width(),
            open_image(&dir, &derived_key(&key, THUMB)).height()
        ),
        (480, 360)
    );
}

#[test]
fn transparency_survives() {
    let dir = TempDir::new();
    let key = put(&dir, &png_with_alpha_bytes(), ".png");
    assert!(derive(&key, dir.path()));
    let thumb = open_image(&dir, &derived_key(&key, THUMB));
    assert_eq!(thumb.color(), image::ColorType::Rgba8);
    assert_eq!(thumb.get_pixel(0, 0).0[3], 128);
}

#[test]
fn a_file_that_is_not_an_image_gets_no_copies() {
    let dir = TempDir::new();
    let key = put(&dir, b"not really a jpeg", ".jpeg");
    assert!(!derive(&key, dir.path()));
    assert_eq!(missing(dir.path(), [&key]), vec![key.clone()]);
    let derived = dir.path().join("uploads").join("derived");
    assert!(!derived.exists() || fs::read_dir(&derived).unwrap().next().is_none());
}

#[test]
fn missing_lists_only_photos_on_disk_without_both_copies() {
    let dir = TempDir::new();
    let data = jpeg_bytes((800, 600), None);
    let done = put(&dir, &data, ".jpeg");
    assert!(derive(&done, dir.path()));
    let half = put(&dir, &data, ".jpeg");
    assert!(derive(&half, dir.path()));
    fs::remove_file(dir.path().join(derived_key(&half, THUMB))).unwrap();
    let fresh = put(&dir, &data, ".jpeg");

    assert_eq!(
        missing(
            dir.path(),
            [
                &done,
                &half,
                &fresh,
                "uploads/gone.jpeg".to_string().as_str()
            ]
        ),
        vec![half, fresh]
    );
}

#[test]
fn removing_the_copies_leaves_the_original() {
    let dir = TempDir::new();
    let key = put(&dir, &jpeg_bytes((800, 600), None), ".jpeg");
    assert!(make_derivatives(dir.path(), &key));
    remove_derivatives(&key, dir.path());
    remove_derivatives(&key, dir.path()); // a second time is a no-op
    assert!(dir.path().join(&key).is_file());
    assert_eq!(missing(dir.path(), [&key]), vec![key.clone()]);
}

#[tokio::test]
async fn derive_async_writes_both_copies() {
    let dir = TempDir::new();
    let key = put(&dir, &jpeg_bytes((800, 600), None), ".jpeg");
    assert!(derive_async(&key, dir.path()).await);
    assert!(missing(dir.path(), [&key]).is_empty());
}

// The startup backfill

#[tokio::test]
async fn backfill_makes_the_copies_older_photos_lack() {
    let dir = TempDir::new();
    let db = Db::connect_memory().await.unwrap();
    vitals_core::migrate::migrate(&db).await.unwrap();
    let mut conn = db.acquire().await.unwrap();

    let old_progress = put(&dir, &jpeg_bytes((800, 600), None), ".jpeg");
    let old_face = put(&dir, &jpeg_bytes((800, 600), None), ".jpeg");
    let broken = put(&dir, b"garbage", ".jpeg");
    let day = vitals_core::timeutils::parse_date("2026-10-01").unwrap();
    conn.execute(
        "INSERT INTO progress_photos (file_key, date, domain, source) VALUES (?, ?, ?, ?)",
        vec![
            old_progress.clone().into(),
            vitals_core::db::SqlVal::Date(day),
            "weight".into(),
            "manual".into(),
        ],
    )
    .await
    .unwrap();
    for key in [&old_face, &broken] {
        conn.execute(
            "INSERT INTO skincare_photos (file_key, date, domain, source) VALUES (?, ?, ?, ?)",
            vec![
                key.clone().into(),
                vitals_core::db::SqlVal::Date(day),
                "skincare".into(),
                "manual".into(),
            ],
        )
        .await
        .unwrap();
    }
    let keys = photo_keys(&mut conn).await.unwrap();
    assert_eq!(
        keys,
        vec![old_progress.clone(), old_face.clone(), broken.clone()]
    );

    assert_eq!(backfill(&mut conn, dir.path()).await, 2);
    assert!(missing(dir.path(), [&old_progress, &old_face]).is_empty());
    // Nothing left but the photo it could not read — and a second run makes nothing new.
    assert_eq!(backfill(&mut conn, dir.path()).await, 0);
}

// Document page previews & nested upload keys

fn png_bytes(size: (u32, u32), color: [u8; 3]) -> Vec<u8> {
    let img = RgbImage::from_pixel(size.0, size.1, Rgb(color));
    let mut buf = std::io::Cursor::new(Vec::new());
    DynamicImage::ImageRgb8(img)
        .write_to(&mut buf, ImageFormat::Png)
        .expect("encode test png");
    buf.into_inner()
}

#[test]
fn page_derived_keys_and_classifiers_cover_root_and_nested_folders() {
    assert_eq!(
        page_derived_key("records/abc.pdf", 1, SCREEN),
        "records/derived/abc.pdf.p1.screen.webp"
    );
    assert_eq!(
        page_derived_key("records/abc.pdf", 1, THUMB),
        "records/derived/abc.pdf.p1.thumb.webp"
    );
    assert_eq!(
        page_derived_key("labs/xyz.pdf", 12, SCREEN),
        "labs/derived/xyz.pdf.p12.screen.webp"
    );
    assert_eq!(
        page_derived_key("doc.pdf", 2, SCREEN),
        "derived/doc.pdf.p2.screen.webp"
    );

    // PDF page previews are recognized as derived, but NEVER resolve to an original key.
    for key in [
        "derived/doc.pdf.p1.screen.webp",
        "derived/doc.pdf.p1.thumb.webp",
        "records/derived/abc.pdf.p1.screen.webp",
        "records/derived/abc.pdf.p2.screen.webp",
        "records/derived/abc.pdf.p1.thumb.webp",
        "labs/derived/xyz.pdf.p10.screen.webp",
    ] {
        assert!(is_derived(key), "expected derived: {key}");
        assert_eq!(
            original_key(key),
            None,
            "PDF page must never fall back: {key}"
        );
    }

    // Existing image derivatives keep working in root and nested folders.
    assert!(is_derived("derived/ab12.jpg.thumb.webp"));
    assert_eq!(
        original_key("derived/ab12.jpg.thumb.webp").as_deref(),
        Some("ab12.jpg")
    );
    assert!(is_derived("records/derived/scan.jpg.screen.webp"));
    assert_eq!(
        original_key("records/derived/scan.jpg.screen.webp").as_deref(),
        Some("records/scan.jpg")
    );
    assert!(is_derived("uploads/derived/scan.p1.jpg.thumb.webp"));
    assert_eq!(
        original_key("uploads/derived/scan.p1.jpg.thumb.webp").as_deref(),
        Some("uploads/scan.p1.jpg")
    );

    // Malformed page markers are rejected.
    for bad in [
        "records/derived/abc.pdf.p0.screen.webp",
        "records/derived/abc.pdf.p01.screen.webp",
        "records/derived/.p1.screen.webp",
        "records/derived/sub/abc.pdf.p1.screen.webp",
        "records/abc.pdf",
    ] {
        assert!(!is_derived(bad), "expected not derived: {bad}");
        assert_eq!(original_key(bad), None, "expected None: {bad}");
    }
}

#[test]
fn preview_thumb_and_download_urls_normalize_uploads_prefix() {
    assert_eq!(
        preview_urls_for_file("records/abc.pdf", true, 2),
        vec![
            "/static/uploads/records/derived/abc.pdf.p1.screen.webp",
            "/static/uploads/records/derived/abc.pdf.p2.screen.webp",
        ]
    );
    assert_eq!(
        thumb_url_for_file("records/abc.pdf", true, 2).as_deref(),
        Some("/static/uploads/records/derived/abc.pdf.p1.thumb.webp")
    );
    assert!(preview_urls_for_file("records/abc.pdf", true, 0).is_empty());
    assert_eq!(thumb_url_for_file("records/abc.pdf", true, 0), None);
    assert_eq!(
        download_url_for_file("records/abc.pdf"),
        "/static/uploads/records/abc.pdf"
    );

    // Nested image keys
    assert_eq!(
        preview_urls_for_file("labs/scan.jpg", false, 0),
        vec!["/static/uploads/labs/derived/scan.jpg.screen.webp"]
    );
    assert_eq!(
        thumb_url_for_file("labs/scan.jpg", false, 0).as_deref(),
        Some("/static/uploads/labs/derived/scan.jpg.thumb.webp")
    );
    assert_eq!(
        download_url_for_file("labs/scan.jpg"),
        "/static/uploads/labs/scan.jpg"
    );

    // Legacy `uploads/` keys never duplicate `/static/uploads/uploads/`.
    assert_eq!(
        preview_urls_for_file("uploads/photo.jpeg", false, 0),
        vec!["/static/uploads/derived/photo.jpeg.screen.webp"]
    );
    assert_eq!(
        thumb_url_for_file("uploads/photo.jpeg", false, 0).as_deref(),
        Some("/static/uploads/derived/photo.jpeg.thumb.webp")
    );
    assert_eq!(
        download_url_for_file("uploads/photo.jpeg"),
        "/static/uploads/photo.jpeg"
    );
    assert_eq!(
        preview_urls_for_file("uploads/records/doc.pdf", true, 1),
        vec!["/static/uploads/records/derived/doc.pdf.p1.screen.webp"]
    );
}

#[test]
fn write_and_delete_pdf_page_previews_roundtrip() {
    let dir = TempDir::new();
    let uploads_root = dir.path().join("uploads");
    let file_key = "records/report.pdf";
    let original_path = uploads_root.join(file_key);
    fs::create_dir_all(original_path.parent().unwrap()).unwrap();
    fs::write(&original_path, b"%PDF-1.4 dummy").unwrap();

    let pages = vec![
        png_bytes((2000, 1000), [220, 40, 40]),
        png_bytes((320, 240), [40, 180, 90]),
    ];

    let count = write_pdf_page_previews(file_key, &pages, &uploads_root).expect("write previews");
    assert_eq!(count, 2);

    let p1_screen_path = uploads_root.join(page_derived_key(file_key, 1, SCREEN));
    let p1_thumb_path = uploads_root.join(page_derived_key(file_key, 1, THUMB));
    let p2_screen_path = uploads_root.join(page_derived_key(file_key, 2, SCREEN));
    let p2_thumb_path = uploads_root.join(page_derived_key(file_key, 2, THUMB));

    assert!(p1_screen_path.is_file());
    assert!(p1_thumb_path.is_file());
    assert!(p2_screen_path.is_file());
    assert!(!p2_thumb_path.exists());

    // Confirm real WebP output and expected target dimensions.
    assert_eq!(
        image::guess_format(&fs::read(&p1_screen_path).unwrap()).unwrap(),
        ImageFormat::WebP
    );
    let p1_screen = image::open(&p1_screen_path).unwrap();
    assert_eq!((p1_screen.width(), p1_screen.height()), (1600, 800));
    let p1_thumb = image::open(&p1_thumb_path).unwrap();
    assert_eq!((p1_thumb.width(), p1_thumb.height()), (480, 240));
    let p2_screen = image::open(&p2_screen_path).unwrap();
    assert_eq!((p2_screen.width(), p2_screen.height()), (320, 240));

    // Deleting removes original + all PDF page previews; calling twice ignores NotFound.
    delete_file_and_derivatives(&uploads_root, file_key, 2).expect("delete");
    assert!(!original_path.exists());
    assert!(!p1_screen_path.exists());
    assert!(!p1_thumb_path.exists());
    assert!(!p2_screen_path.exists());
    delete_file_and_derivatives(&uploads_root, file_key, 2).expect("idempotent delete");
}

#[tokio::test]
async fn async_pdf_preview_write_delete_and_nested_image_derive() {
    let dir = TempDir::new();
    let uploads_root = dir.path().join("uploads");

    // Async PDF preview write + delete
    let pdf_key = "labs/panel.pdf";
    let pdf_path = uploads_root.join(pdf_key);
    fs::create_dir_all(pdf_path.parent().unwrap()).unwrap();
    fs::write(&pdf_path, b"%PDF-1.4 lab").unwrap();

    let count = write_pdf_page_previews_async(
        pdf_key,
        vec![png_bytes((600, 400), [10, 20, 200])],
        &uploads_root,
    )
    .await
    .expect("async write");
    assert_eq!(count, 1);
    assert!(uploads_root
        .join(page_derived_key(pdf_key, 1, SCREEN))
        .is_file());
    assert!(uploads_root
        .join(page_derived_key(pdf_key, 1, THUMB))
        .is_file());

    delete_file_and_derivatives_async(&uploads_root, pdf_key, 1)
        .await
        .expect("async delete");
    assert!(!pdf_path.exists());
    assert!(!uploads_root
        .join(page_derived_key(pdf_key, 1, SCREEN))
        .exists());
    assert!(!uploads_root
        .join(page_derived_key(pdf_key, 1, THUMB))
        .exists());

    // Nested image keys relative to uploads_root (records/<uuid>.jpg, labs/<uuid>.jpg)
    for nested_key in ["records/scan.jpg", "labs/sheet.jpg"] {
        let img_path = uploads_root.join(nested_key);
        fs::create_dir_all(img_path.parent().unwrap()).unwrap();
        fs::write(&img_path, jpeg_bytes((1800, 900), None)).unwrap();

        assert!(derive_async(nested_key, &uploads_root).await);
        let screen_path = uploads_root.join(derived_key(nested_key, SCREEN));
        let thumb_path = uploads_root.join(derived_key(nested_key, THUMB));
        assert!(screen_path.is_file());
        assert!(thumb_path.is_file());

        let screen = image::open(&screen_path).unwrap();
        assert_eq!((screen.width(), screen.height()), (1600, 800));
        let thumb = image::open(&thumb_path).unwrap();
        assert_eq!((thumb.width(), thumb.height()), (480, 240));

        delete_file_and_derivatives_async(&uploads_root, nested_key, 0)
            .await
            .expect("delete nested image");
        assert!(!img_path.exists());
        assert!(!screen_path.exists());
        assert!(!thumb_path.exists());
    }
}

#[test]
fn pdf_preview_helpers_reject_traversal_and_clean_up_corrupt_pages() {
    let dir = TempDir::new();
    let uploads_root = dir.path().join("uploads");
    let valid_png = png_bytes((16, 16), [100, 100, 100]);

    for bad_key in [
        "../escape.pdf",
        "records/../../escape.pdf",
        "..\\escape.pdf",
        "",
    ] {
        assert!(
            write_pdf_page_previews(bad_key, std::slice::from_ref(&valid_png), &uploads_root)
                .is_err()
        );
        assert!(delete_file_and_derivatives(&uploads_root, bad_key, 2).is_err());
    }

    // Empty pages slice returns Ok(0) for valid key, Err for traversal.
    assert_eq!(
        write_pdf_page_previews("records/empty.pdf", &[], &uploads_root).unwrap(),
        0
    );
    assert!(matches!(
        write_pdf_page_previews("../bad.pdf", &[], &uploads_root),
        Err(UploadPathError::InvalidKey(_))
    ));

    // If page 2 is corrupt, page 1 artifacts written during the same call are rolled back.
    let err = write_pdf_page_previews(
        "records/partial.pdf",
        &[valid_png, b"not a png".to_vec()],
        &uploads_root,
    );
    assert!(err.is_err());
    assert!(!uploads_root
        .join(page_derived_key("records/partial.pdf", 1, SCREEN))
        .exists());
    assert!(!uploads_root
        .join(page_derived_key("records/partial.pdf", 1, THUMB))
        .exists());
}
