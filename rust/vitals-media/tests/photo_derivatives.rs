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
    backfill, derive, derive_async, derived_key, is_derived, make_derivatives, missing,
    original_key, photo_keys, photo_urls, remove_derivatives, SCREEN, THUMB,
};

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
