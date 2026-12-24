//! HelloCubic-Lite HTTP upload/switch helper.
//!
//! The environment crate owns rendering and Redis dedupe; this module only
//! performs the three device requests: upload the JPEG, switch the displayed
//! image, then select Photo Album theme.

use crate::http::{encode_path_segment, try_client_without_redirects, validate_origin_url};
use std::sync::LazyLock;
use std::time::Duration;

pub const DEFAULT_TIMEOUT_SECONDS: u64 = 4;
/// Responses from the display are tiny status pages; never accept/read more.
pub const MAX_RESPONSE_BYTES: u64 = 64 * 1024;

static DEFAULT_HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| {
    try_client_without_redirects(Duration::from_secs(DEFAULT_TIMEOUT_SECONDS))
        .expect("failed to initialize HelloCubic HTTP client")
});

#[derive(Debug, Clone, thiserror::Error)]
pub enum CubicError {
    #[error("HelloCubic {step} rejected with status {status}")]
    Status { step: &'static str, status: u16 },
    #[error("HelloCubic request failed: {0}")]
    Request(String),
}

fn request_error(error: reqwest::Error) -> CubicError {
    if error.is_timeout() {
        CubicError::Request("HelloCubic request timed out".to_string())
    } else {
        CubicError::Request(error.without_url().to_string())
    }
}

/// Validate the filename sent to the display so it cannot escape `/image/`.
fn validate_filename(filename: &str) -> Result<String, CubicError> {
    let trimmed = filename.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains(['/', '\\', '\0'])
    {
        return Err(CubicError::Request(
            "HelloCubic filename is invalid".to_string(),
        ));
    }
    Ok(trimmed.to_string())
}

/// Bodies are never consumed, and an advertised body above the cap is rejected
/// before anything could buffer it.
fn ensure_bounded_response(response: &reqwest::Response) -> Result<(), CubicError> {
    if response
        .content_length()
        .is_some_and(|len| len > MAX_RESPONSE_BYTES)
    {
        return Err(CubicError::Request(
            "HelloCubic response exceeded the size limit".to_string(),
        ));
    }
    Ok(())
}

/// Upload `jpeg_bytes` as `filename` and make it the displayed image.
///
/// Steps:
/// 1. multipart POST `{base}/doUpload?dir=/image/`, field `update`, status 200;
/// 2. GET `{base}/set?img=/image/{encoded_filename}`, status 200;
/// 3. GET `{base}/set?theme=2`, any non-error status (body ignored).
pub async fn upload_and_set(
    base_url: &str,
    filename: &str,
    jpeg_bytes: &[u8],
    timeout: Duration,
) -> Result<(), CubicError> {
    let base = validate_origin_url(base_url).ok_or_else(|| {
        CubicError::Request("HelloCubic address must look like http://host[:port]".to_string())
    })?;
    let clean_filename = validate_filename(filename)?;
    let encoded_filename = encode_path_segment(&clean_filename);

    let custom_http;
    let http: &reqwest::Client = if timeout == Duration::from_secs(DEFAULT_TIMEOUT_SECONDS) {
        &DEFAULT_HTTP
    } else {
        custom_http = try_client_without_redirects(timeout).map_err(request_error)?;
        &custom_http
    };

    let part = reqwest::multipart::Part::bytes(jpeg_bytes.to_vec())
        .file_name(clean_filename)
        .mime_str("image/jpeg")
        .map_err(request_error)?;
    let form = reqwest::multipart::Form::new().part("update", part);
    let response = http
        .post(format!("{base}/doUpload?dir=/image/"))
        .multipart(form)
        .send()
        .await
        .map_err(request_error)?;
    ensure_bounded_response(&response)?;
    let status = response.status().as_u16();
    if status != 200 {
        return Err(CubicError::Status {
            step: "upload",
            status,
        });
    }

    let response = http
        .get(format!("{base}/set?img=/image/{encoded_filename}"))
        .send()
        .await
        .map_err(request_error)?;
    ensure_bounded_response(&response)?;
    let status = response.status().as_u16();
    if status != 200 {
        return Err(CubicError::Status {
            step: "show",
            status,
        });
    }

    let response = http
        .get(format!("{base}/set?theme=2"))
        .send()
        .await
        .map_err(request_error)?;
    ensure_bounded_response(&response)?;
    let status = response.status().as_u16();
    if status >= 400 {
        return Err(CubicError::Status {
            step: "theme",
            status,
        });
    }
    Ok(())
}

/// `upload_and_set` using the default 4 s timeout and pooled client.
pub async fn upload_and_set_default(
    base_url: &str,
    filename: &str,
    jpeg_bytes: &[u8],
) -> Result<(), CubicError> {
    upload_and_set(
        base_url,
        filename,
        jpeg_bytes,
        Duration::from_secs(DEFAULT_TIMEOUT_SECONDS),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_http::{recorded, spawn_mock, MockResponse};

    #[tokio::test]
    async fn uploads_switches_and_selects_theme_in_order() {
        let mut server = spawn_mock(vec![
            MockResponse::json(200, "OK", ""),
            MockResponse::json(200, "OK", ""),
            MockResponse::json(200, "OK", ""),
        ])
        .await;
        upload_and_set(
            &format!("{}/", server.base_url),
            "vitals-air-a.jpg",
            b"jpeg-bytes",
            Duration::from_secs(2),
        )
        .await
        .expect("upload");
        server.wait().await;
        let reqs = recorded(&server.requests);
        assert_eq!(reqs.len(), 3);
        assert_eq!(reqs[0].method, "POST");
        assert_eq!(reqs[0].target, "/doUpload?dir=/image/");
        assert!(reqs[0]
            .header("content-type")
            .is_some_and(|value| value.starts_with("multipart/form-data; boundary=")));
        assert_eq!(reqs[1].method, "GET");
        assert_eq!(reqs[1].target, "/set?img=/image/vitals-air-a.jpg");
        assert_eq!(reqs[2].target, "/set?theme=2");
    }

    #[tokio::test]
    async fn non_200_upload_is_rejected() {
        let server = spawn_mock(vec![MockResponse::json(500, "Internal Server Error", "")]).await;
        let err = upload_and_set(
            &server.base_url,
            "vitals-air-a.jpg",
            b"jpeg",
            Duration::from_secs(2),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            CubicError::Status {
                step: "upload",
                status: 500
            }
        ));
    }

    #[tokio::test]
    async fn redirects_are_not_followed() {
        let mut server = spawn_mock(vec![
            MockResponse::json(302, "Found", "").with_header("Location", "/somewhere-else")
        ])
        .await;
        let err = upload_and_set(
            &server.base_url,
            "vitals-air-a.jpg",
            b"jpeg",
            Duration::from_secs(2),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(
                err,
                CubicError::Status {
                    step: "upload",
                    status: 302
                }
            ),
            "expected raw 302 status error, got {err:?}"
        );
        server.wait().await;
        assert_eq!(recorded(&server.requests).len(), 1);
    }

    #[tokio::test]
    async fn oversized_responses_are_rejected() {
        let server = spawn_mock(vec![MockResponse::json(200, "OK", "")
            .with_header("Content-Length", &(MAX_RESPONSE_BYTES + 1).to_string())])
        .await;
        let err = upload_and_set(
            &server.base_url,
            "vitals-air-a.jpg",
            b"jpeg",
            Duration::from_secs(2),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, CubicError::Request(ref message) if message.contains("size limit")),
            "unexpected error: {err:?}"
        );
    }

    #[tokio::test]
    async fn invalid_origin_and_filename_are_rejected_and_filename_is_encoded() {
        for bad_url in [
            "",
            "ftp://display.test",
            "http://user:pw@display.test",
            "http://display.test/path",
            "http://display.test/?x=1",
        ] {
            let err = upload_and_set(bad_url, "a.jpg", b"jpeg", Duration::from_secs(2))
                .await
                .unwrap_err();
            assert!(
                matches!(err, CubicError::Request(_)),
                "url={bad_url}: {err}"
            );
        }
        for bad_name in ["", ".", "..", "../a.jpg", "a/b.jpg", "a\\b.jpg"] {
            let err = upload_and_set(
                "http://display.test",
                bad_name,
                b"jpeg",
                Duration::from_secs(2),
            )
            .await
            .unwrap_err();
            assert!(
                matches!(err, CubicError::Request(_)),
                "name={bad_name}: {err}"
            );
        }

        let mut server = spawn_mock(vec![
            MockResponse::json(200, "OK", ""),
            MockResponse::json(200, "OK", ""),
            MockResponse::json(200, "OK", ""),
        ])
        .await;
        upload_and_set(
            &server.base_url,
            "air frame&x=1.jpg",
            b"jpeg",
            Duration::from_secs(2),
        )
        .await
        .expect("upload encoded filename");
        server.wait().await;
        let reqs = recorded(&server.requests);
        assert_eq!(reqs[1].target, "/set?img=/image/air%20frame%26x%3D1.jpg");
    }
}
