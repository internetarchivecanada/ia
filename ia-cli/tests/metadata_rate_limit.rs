//! `ia-cli metadata modify` pauses and retries an item when archive.org answers
//! 429 Too Many Requests.
//!
//! All tests are hermetic: every request goes to a wiremock server.

use std::fs;
use std::time::{Duration, Instant};

use serde_json::json;
use tempfile::NamedTempFile;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn config_with_keys(host: &str) -> NamedTempFile {
    let f = NamedTempFile::new().unwrap();
    fs::write(
        f.path(),
        format!(
            "[general]\nhost = {host}\nsecure = false\n\n[s3]\naccess = test-access\nsecret = test-secret\n"
        ),
    )
    .unwrap();
    f
}

fn item_metadata() -> serde_json::Value {
    json!({
        "metadata": {"identifier": "test-item", "title": "Old"},
        "files": []
    })
}

/// A 429 on the metadata read that precedes the write pauses the batch for
/// the Retry-After interval and retries the item, the same as a 429 on the
/// write itself, instead of recording the item as failed.
#[tokio::test]
async fn modify_retries_after_429_on_metadata_read() {
    let server = MockServer::start().await;

    // First read: 429 with Retry-After. Mounted first, so it answers the
    // first request; later reads fall through to the 200 below.
    Mock::given(method("GET"))
        .and(path("/metadata/test-item"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "1"))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/metadata/test-item"))
        .respond_with(ResponseTemplate::new(200).set_body_json(item_metadata()))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/metadata/test-item"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"success": true, "task_id": 42})),
        )
        .expect(1)
        .mount(&server)
        .await;

    let host = server.uri().replace("http://", "");
    let cfg = config_with_keys(&host);
    let start = Instant::now();
    let output = assert_cmd::cargo_bin_cmd!("ia-cli")
        .arg("--config-file")
        .arg(cfg.path())
        .env_remove("IA_ACCESS_KEY_ID")
        .env_remove("IA_SECRET_ACCESS_KEY")
        .args(["metadata", "modify", "test-item", "-m", "title:New"])
        .output()
        .unwrap();
    let elapsed = start.elapsed();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "modify should succeed after the pause; stderr: {stderr}"
    );
    assert!(
        stderr.contains("Rate limited. Pausing all workers for 1s"),
        "expected the batch pause message; stderr: {stderr}"
    );
    assert!(
        elapsed >= Duration::from_secs(1),
        "the retry must wait the Retry-After interval; took {elapsed:?}"
    );
    // Dropping `server` verifies each mock's `expect` count.
}

/// A metadata read (`ia-cli metadata <id>`) retries a 429 instead of failing.
#[tokio::test]
async fn read_retries_a_429() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/metadata/test-item"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "1"))
        .up_to_n_times(1)
        .with_priority(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/metadata/test-item"))
        .respond_with(ResponseTemplate::new(200).set_body_json(item_metadata()))
        .expect(1)
        .mount(&server)
        .await;

    let host = server.uri().replace("http://", "");
    let cfg = config_with_keys(&host);
    let output = assert_cmd::cargo_bin_cmd!("ia-cli")
        .arg("--config-file")
        .arg(cfg.path())
        .env_remove("IA_ACCESS_KEY_ID")
        .env_remove("IA_SECRET_ACCESS_KEY")
        .args(["metadata", "test-item"])
        .timeout(Duration::from_secs(30))
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "a 429 on the read should be retried; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("\"Old\""));
}

/// Records the time of every request it answers, and answers each with 429
/// and `Retry-After: 0`.
struct AlwaysRetryAfterZero(std::sync::Arc<std::sync::Mutex<Vec<Instant>>>);

impl wiremock::Respond for AlwaysRetryAfterZero {
    fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
        if let Ok(mut times) = self.0.lock() {
            times.push(Instant::now());
        }
        ResponseTemplate::new(429).insert_header("Retry-After", "0")
    }
}

/// A server that answers every request 429 with `Retry-After: 0` must not
/// be resent to at once without end. Each resend waits at least 1 s, so in
/// the 4 s the command is given there are at most 5 requests. Before the
/// 429 rule, `Retry-After: 0` paused for 0 s and the loop had no limit.
#[tokio::test]
async fn modify_does_not_spin_on_retry_after_zero() {
    let server = MockServer::start().await;
    let times = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    Mock::given(method("GET"))
        .and(path("/metadata/test-item"))
        .respond_with(AlwaysRetryAfterZero(times.clone()))
        .mount(&server)
        .await;

    let host = server.uri().replace("http://", "");
    let cfg = config_with_keys(&host);
    let _ = assert_cmd::cargo_bin_cmd!("ia-cli")
        .arg("--config-file")
        .arg(cfg.path())
        .env_remove("IA_ACCESS_KEY_ID")
        .env_remove("IA_SECRET_ACCESS_KEY")
        .args(["metadata", "modify", "test-item", "-m", "title:New"])
        .timeout(Duration::from_secs(4))
        .output();

    let times = times.lock().map(|t| t.clone()).unwrap_or_default();
    assert!(
        times.len() <= 5,
        "{} requests in 4 s: Retry-After: 0 is resent without a wait",
        times.len()
    );
    for pair in times.windows(2) {
        let gap = pair[1].duration_since(pair[0]);
        assert!(
            gap >= Duration::from_millis(950),
            "a resend came {gap:?} after the 429 (floor is 1 s)"
        );
    }
}
