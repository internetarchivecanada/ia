//! A search hit with no usable identifier is skipped, so `--itemlist` never
//! prints a blank line for it (issue #292).
//!
//! Hermetic: every request goes to a wiremock server.

use std::fs;

use serde_json::json;
use tempfile::NamedTempFile;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn itemlist_skips_a_hit_without_an_identifier() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/services/search/v1/scrape"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "items": [
                {"identifier": "first"},
                {"title": "no identifier"},
                {"identifier": ""},
                {"identifier": "second"}
            ],
            "total": 4
        })))
        .expect(1)
        .mount(&server)
        .await;

    let cfg = NamedTempFile::new().unwrap();
    fs::write(cfg.path(), "[general]\nhost = 127.0.0.1:1\n").unwrap();
    let out = assert_cmd::cargo_bin_cmd!("ia-cli")
        .arg("--config-file")
        .arg(cfg.path())
        .env_remove("IA_ACCESS_KEY_ID")
        .env_remove("IA_SECRET_ACCESS_KEY")
        // The assertions read warning lines on stderr; a RUST_LOG in the
        // caller's environment could hide them.
        .env_remove("RUST_LOG")
        .args(["--insecure", "-H", &server.uri().replace("http://", "")])
        .args(["search", "nasa", "--itemlist"])
        .output()
        .unwrap();

    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "first\nsecond\n");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.matches("no usable identifier").count(),
        2,
        "each skipped hit is reported on stderr: {stderr}"
    );
}
