//! Review sweep 2026-11-30: `upload_item` with `file_concurrency > 1` (the
//! path `ia-cli upload --dashboard` takes for one item) on an item that does not
//! exist yet, when the first file fails.

mod support;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use ia_core::upload::{self, UploadOpts, UploadStatus};
use ia_core::{IaClient, IaConfig};
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

fn test_client(server: &MockServer) -> IaClient {
    let host_port = server.uri().strip_prefix("http://").unwrap().to_string();
    let mut config = IaConfig::default();
    config.s3_access = Some("test-access".into());
    config.s3_secret = Some("test-secret".into());
    config.general.host = host_port;
    config.general.secure = false;
    IaClient::from_config_no_retry(config).unwrap()
}

fn opts() -> UploadOpts {
    let mut o = support::upload_opts();
    o.verify = false;
    o.checksum = false;
    o.no_collection_check = true;
    o.retries = 1;
    o.retry_min_delay = std::time::Duration::from_millis(1);
    o.retry_max_delay = std::time::Duration::from_millis(2);
    o
}

fn write_sized(dir: &TempDir, name: &str, size: usize) -> PathBuf {
    let p = dir.path().join(name);
    std::fs::write(&p, vec![0x42u8; size]).unwrap();
    p
}

/// IA-S3 for an item that does not exist yet: a PUT with
/// `x-archive-auto-make-bucket: 1` creates it; any other PUT before then is
/// answered 404 NoSuchBucket.
struct NewItem {
    created: Arc<AtomicBool>,
}

impl Respond for NewItem {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let makes_bucket = request
            .headers
            .get("x-archive-auto-make-bucket")
            .is_some_and(|v| v.as_bytes() == b"1");
        if makes_bucket {
            self.created.store(true, Ordering::SeqCst);
        }
        if makes_bucket || self.created.load(Ordering::SeqCst) {
            ResponseTemplate::new(200)
        } else {
            ResponseTemplate::new(404).set_body_string(
                "<Error><Code>NoSuchBucket</Code><Message>The specified bucket does not exist.</Message></Error>",
            )
        }
    }
}

#[tokio::test]
async fn middle_files_of_a_new_item_are_stored_when_the_first_file_fails() {
    let server = MockServer::start().await;
    // The first file is refused (a 400, not retried, not fatal).
    Mock::given(method("PUT"))
        .and(path("/test-item/a.bin"))
        .respond_with(ResponseTemplate::new(400).set_body_string("<Error/>"))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .respond_with(NewItem {
            created: Arc::default(),
        })
        .mount(&server)
        .await;
    let dir = TempDir::new().unwrap();
    let files = [
        write_sized(&dir, "a.bin", 10),
        write_sized(&dir, "b.bin", 20),
        write_sized(&dir, "c.bin", 30),
        write_sized(&dir, "d.bin", 40),
    ];

    let results = upload::upload_item(
        &test_client(&server),
        "test-item",
        &files,
        &opts(),
        None,
        None,
        None,
        2,
        None,
    )
    .await
    .unwrap();

    let requests = server.received_requests().await.unwrap();
    let puts: Vec<String> = requests
        .iter()
        .filter(|r| r.method.as_str() == "PUT")
        .map(|r| {
            format!(
                "{} auto-make-bucket={}",
                r.url.path(),
                r.headers
                    .get("x-archive-auto-make-bucket")
                    .map_or("absent", |v| v.to_str().unwrap())
            )
        })
        .collect();
    let status = |key: &str| {
        results
            .iter()
            .find(|r| r.key == key)
            .map(|r| r.status.clone())
            .unwrap()
    };
    assert!(
        matches!(status("a.bin"), UploadStatus::Failed(_)),
        "{results:?}"
    );
    for key in ["b.bin", "c.bin", "d.bin"] {
        assert!(
            matches!(status(key), UploadStatus::Uploaded),
            "{key} was not stored: {:?}\nPUTs in order: {puts:#?}",
            status(key)
        );
    }
}

/// The headers a request that may create the item carries, as
/// `(auto-make-bucket, title metadata, size hint)`.
fn creating_headers(r: &Request) -> (Option<String>, Option<String>, Option<String>) {
    let get = |name: &str| r.headers.get(name).map(|v| v.to_str().unwrap().to_string());
    (
        get("x-archive-auto-make-bucket"),
        get("x-archive-meta00-title"),
        get("x-archive-size-hint"),
    )
}

async fn put_headers(
    server: &MockServer,
    key: &str,
) -> Vec<(Option<String>, Option<String>, Option<String>)> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.method.as_str() == "PUT" && r.url.path() == format!("/test-item/{key}"))
        .map(creating_headers)
        .collect()
}

fn with_title() -> UploadOpts {
    let mut o = opts();
    o.metadata = vec![("title".into(), "Title".into())];
    o
}

fn creating() -> (Option<String>, Option<String>, Option<String>) {
    (Some("1".into()), Some("Title".into()), Some("100".into()))
}

/// When the first file fails, each middle file may be the one that creates
/// the item, so each carries everything a creating request needs: the item
/// metadata headers and the size hint as well as auto-make-bucket.
#[tokio::test]
async fn middle_files_carry_the_item_metadata_and_hint_when_the_first_file_fails() {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .and(path("/test-item/a.bin"))
        .respond_with(ResponseTemplate::new(400).set_body_string("<Error/>"))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .respond_with(NewItem {
            created: Arc::default(),
        })
        .mount(&server)
        .await;
    let dir = TempDir::new().unwrap();
    let files = [
        write_sized(&dir, "a.bin", 10),
        write_sized(&dir, "b.bin", 20),
        write_sized(&dir, "c.bin", 30),
        write_sized(&dir, "d.bin", 40),
    ];

    upload::upload_item(
        &test_client(&server),
        "test-item",
        &files,
        &with_title(),
        None,
        None,
        None,
        2,
        None,
    )
    .await
    .unwrap();

    assert_eq!(put_headers(&server, "a.bin").await, [creating()]);
    // b.bin and c.bin start together, before either is stored.
    assert_eq!(put_headers(&server, "b.bin").await, [creating()]);
    assert_eq!(put_headers(&server, "c.bin").await, [creating()]);
    // Sent after a middle file was stored: the item exists.
    assert_eq!(put_headers(&server, "d.bin").await, [(None, None, None)]);
}

/// Once a file is stored the item exists, and later files are sent as
/// ordinary uploads to it, whichever file was stored.
#[tokio::test]
async fn a_stored_middle_file_ends_the_creating_headers_for_the_last_file() {
    let server = MockServer::start().await;
    for key in ["a.bin", "b.bin"] {
        Mock::given(method("PUT"))
            .and(path(format!("/test-item/{key}")))
            .respond_with(ResponseTemplate::new(400).set_body_string("<Error/>"))
            .mount(&server)
            .await;
    }
    Mock::given(method("PUT"))
        .respond_with(NewItem {
            created: Arc::default(),
        })
        .mount(&server)
        .await;
    let dir = TempDir::new().unwrap();
    let files = [
        write_sized(&dir, "a.bin", 10),
        write_sized(&dir, "b.bin", 20),
        write_sized(&dir, "c.bin", 30),
        write_sized(&dir, "d.bin", 40),
    ];

    let results = upload::upload_item(
        &test_client(&server),
        "test-item",
        &files,
        &with_title(),
        None,
        None,
        None,
        2,
        None,
    )
    .await
    .unwrap();

    let stored: Vec<&str> = results
        .iter()
        .filter(|r| matches!(r.status, UploadStatus::Uploaded))
        .map(|r| r.key.as_str())
        .collect();
    assert_eq!(stored.len(), 2, "{results:?}");
    assert!(stored.contains(&"c.bin") && stored.contains(&"d.bin"));
    assert_eq!(put_headers(&server, "c.bin").await, [creating()]);
    assert_eq!(put_headers(&server, "d.bin").await, [(None, None, None)]);
}

/// When the first file is stored, the middle and last files are sent
/// without the creating headers, as before.
#[tokio::test]
async fn files_after_a_stored_first_file_carry_no_creating_headers() {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .respond_with(NewItem {
            created: Arc::default(),
        })
        .mount(&server)
        .await;
    let dir = TempDir::new().unwrap();
    let files = [
        write_sized(&dir, "a.bin", 10),
        write_sized(&dir, "b.bin", 20),
        write_sized(&dir, "c.bin", 30),
        write_sized(&dir, "d.bin", 40),
    ];

    upload::upload_item(
        &test_client(&server),
        "test-item",
        &files,
        &with_title(),
        None,
        None,
        None,
        2,
        None,
    )
    .await
    .unwrap();

    assert_eq!(put_headers(&server, "a.bin").await, [creating()]);
    for key in ["b.bin", "c.bin", "d.bin"] {
        assert_eq!(
            put_headers(&server, key).await,
            [(None, None, None)],
            "{key}"
        );
    }
}
