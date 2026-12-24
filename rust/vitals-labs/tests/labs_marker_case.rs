//! Ported from test_labs_marker_case.py.

mod common;

use vitals_labs::labs_service::{self, MarkerInput};

#[test]
fn normalize_marker_keeps_mixed_case_names() {
    let cases = [
        ("pH", "pH"),
        (" pH ", "pH"),
        ("eGFR", "eGFR"),
        ("hCG общий", "hCG общий"),
        ("глюкоза", "Глюкоза"),
        ("ттг", "Ттг"),
        ("ph", "Ph"),
    ];
    for (raw, expected) in cases {
        assert_eq!(labs_service::normalize_marker(raw), expected, "raw={raw:?}");
    }
}

#[tokio::test]
async fn get_marker_finds_ph() {
    let mut t = common::setup().await;
    labs_service::create_marker(
        &mut t.conn,
        MarkerInput {
            name: "pH".to_string(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let marker = labs_service::get_marker(&mut t.conn, "pH").await.unwrap();
    assert!(marker.is_some());
    assert_eq!(marker.unwrap().name, "pH");
}
