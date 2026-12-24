use vitals_integrations::vision::{file_to_image_urls_async, pdf_pages_png, VisionError};

#[test]
fn real_pdftoppm_renders_fixture_when_available() {
    let available = std::process::Command::new("pdftoppm")
        .arg("-v")
        .output()
        .is_ok();
    if !available {
        // Local dev/test hosts without poppler (including Windows): the missing
        // binary path is covered by unit tests; CI and the runtime image install it.
        return;
    }
    let bytes = include_bytes!("fixtures/sample.pdf");
    let pages = pdf_pages_png(bytes, 10).expect("render sample pdf");
    assert_eq!(pages.len(), 2, "fixture has two pages");
    assert!(pages[0].starts_with(b"\x89PNG\r\n\x1a\n"));
    assert!(pages[1].starts_with(b"\x89PNG\r\n\x1a\n"));

    let limited = pdf_pages_png(bytes, 1).expect("render one page");
    assert_eq!(limited.len(), 1);
    assert_eq!(limited[0], pages[0]);

    let none = pdf_pages_png(bytes, 0).expect("zero pages");
    assert!(none.is_empty());

    let err = pdf_pages_png(b"%PDF-1.4", 10).unwrap_err();
    assert!(matches!(err, VisionError::PdfRender(_)), "got {err:?}");
}

#[tokio::test]
async fn async_file_to_image_urls_routes_pdf_and_images() {
    let available = std::process::Command::new("pdftoppm")
        .arg("-v")
        .output()
        .is_ok();
    let image = file_to_image_urls_async(b"abc", "image/png", Some("x.png"), 10)
        .await
        .expect("image");
    assert_eq!(image, vec!["data:image/png;base64,YWJj".to_string()]);
    if available {
        let bytes = include_bytes!("fixtures/sample.pdf");
        let urls = file_to_image_urls_async(bytes, "application/pdf", Some("x.pdf"), 10)
            .await
            .expect("pdf urls");
        assert_eq!(urls.len(), 2);
        assert!(urls.iter().all(|u| u.starts_with("data:image/png;base64,")));
    }
}
