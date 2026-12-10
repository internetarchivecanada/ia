//! Which request of an upload run queues the item's derive (#234).
//!
//! Exactly one request of a run that uploads at least one file of an item
//! carries `x-archive-queue-derive: 1` (none with `--no-derive`), also when
//! the files at the end of the run are skipped because the item already
//! holds them with the same md5; a run that uploads nothing queues none.

mod support;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;

use ia_core::upload::{self, UploadOpts, UploadStatus};
use ia_core::{IaClient, IaConfig};
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ITEM: &str = "test-item";

fn test_client(server: &MockServer) -> IaClient {
    let host_port = server.uri().strip_prefix("http://").unwrap().to_string();
    let mut config = IaConfig::default();
    config.s3_access = Some("test-access".into());
    config.s3_secret = Some("test-secret".into());
    config.general.host = host_port;
    config.general.secure = false;
    IaClient::from_config_no_retry(config).unwrap()
}

fn md5_hex(data: &[u8]) -> String {
    use md5::{Digest, Md5};
    Md5::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Local files `name -> content` in a temporary directory, in the order
/// given.
fn files(contents: &[(&str, &str)]) -> (TempDir, Vec<PathBuf>) {
    let dir = TempDir::new().unwrap();
    let paths = contents
        .iter()
        .map(|(name, content)| {
            let p = dir.path().join(name);
            fs::write(&p, content).unwrap();
            p
        })
        .collect();
    (dir, paths)
}

/// The item's metadata lists `held` files `(name, content)`: each with the
/// content's size and md5. Every PUT is answered 200.
async fn server_holding(held: &[(&str, &str)]) -> MockServer {
    let server = MockServer::start().await;
    let listed: Vec<serde_json::Value> = held
        .iter()
        .map(|(name, content)| {
            serde_json::json!({
                "name": name,
                "size": content.len().to_string(),
                "md5": md5_hex(content.as_bytes()),
                "source": "original",
            })
        })
        .collect();
    Mock::given(method("GET"))
        .and(path(format!("/metadata/{ITEM}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "metadata": {"identifier": ITEM, "mediatype": "texts"},
            "files": listed,
        })))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    server
}

/// Every PUT of the run as `(key, x-archive-queue-derive)`.
async fn puts(server: &MockServer) -> Vec<(String, String)> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.method.as_str() == "PUT")
        .map(|r| {
            let key = r
                .url
                .path()
                .trim_start_matches(&format!("/{ITEM}/"))
                .to_string();
            let derive = r
                .headers
                .get("x-archive-queue-derive")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            (key, derive)
        })
        .collect()
}

/// The keys whose PUT queued a derive.
fn derived(puts: &[(String, String)]) -> Vec<&str> {
    puts.iter()
        .filter(|(_, d)| d == "1")
        .map(|(k, _)| k.as_str())
        .collect()
}

fn opts() -> UploadOpts {
    let mut o = support::upload_opts();
    o.verify = false;
    o.no_collection_check = true;
    o
}

fn statuses(results: &[ia_core::upload::UploadResult]) -> Vec<(String, String)> {
    let mut s: Vec<(String, String)> = results
        .iter()
        .map(|r| {
            let status = match &r.status {
                UploadStatus::Uploaded => "uploaded".to_string(),
                UploadStatus::Skipped => "skipped".to_string(),
                UploadStatus::Resumed => "resumed".to_string(),
                other => format!("{other:?}"),
            };
            (r.key.clone(), status)
        })
        .collect();
    s.sort();
    s
}

/// The case of the issue: `b.txt`, the last file, is held with the local
/// md5 and skipped; `a.txt` is uploaded and queues the derive.
#[tokio::test]
async fn last_file_skipped_by_md5_moves_the_derive_to_the_last_upload() {
    let server = server_holding(&[("a.txt", "older a"), ("b.txt", "file b")]).await;
    let (_dir, paths) = files(&[("a.txt", "new a"), ("b.txt", "file b")]);
    let results = upload::upload_item(
        &test_client(&server),
        ITEM,
        &paths,
        &opts(),
        None,
        None,
        None,
        1,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        statuses(&results),
        [
            ("a.txt".to_string(), "uploaded".to_string()),
            ("b.txt".to_string(), "skipped".to_string())
        ]
    );
    let puts = puts(&server).await;
    assert_eq!(
        derived(&puts),
        ["a.txt"],
        "exactly one request of the run must queue the derive, the upload of a.txt: {puts:?}"
    );
}

/// With `--no-derive`, no request queues a derive.
#[tokio::test]
async fn no_derive_queues_none_when_the_last_file_is_skipped() {
    let server = server_holding(&[("b.txt", "file b")]).await;
    let (_dir, paths) = files(&[("a.txt", "new a"), ("b.txt", "file b")]);
    let mut opts = opts();
    opts.no_derive = true;
    upload::upload_item(
        &test_client(&server),
        ITEM,
        &paths,
        &opts,
        None,
        None,
        None,
        1,
        None,
    )
    .await
    .unwrap();
    let puts = puts(&server).await;
    assert!(derived(&puts).is_empty(), "{puts:?}");
    assert_eq!(puts.len(), 1, "{puts:?}");
}

/// A run in which every file is skipped makes no PUT and queues no derive.
#[tokio::test]
async fn a_run_that_uploads_nothing_queues_no_derive() {
    let server = server_holding(&[("a.txt", "file a"), ("b.txt", "file b")]).await;
    let (_dir, paths) = files(&[("a.txt", "file a"), ("b.txt", "file b")]);
    let results = upload::upload_item(
        &test_client(&server),
        ITEM,
        &paths,
        &opts(),
        None,
        None,
        None,
        1,
        None,
    )
    .await
    .unwrap();
    assert!(
        results
            .iter()
            .all(|r| matches!(r.status, UploadStatus::Skipped)),
        "{results:?}"
    );
    let puts = puts(&server).await;
    assert!(puts.is_empty(), "{puts:?}");
}

/// A rerun with a joblog: `a.txt` is done by the joblog, `b.txt` is new,
/// `c.txt` is held with the local md5. `b.txt` queues the derive.
#[tokio::test]
async fn joblog_rerun_with_the_last_file_skipped_by_md5_derives_once() {
    let server = server_holding(&[("c.txt", "file c")]).await;
    let (_dir, paths) = files(&[
        ("a.txt", "file a"),
        ("b.txt", "file b"),
        ("c.txt", "file c"),
    ]);
    let skip: HashSet<(String, String)> = [(ITEM.to_string(), "a.txt".to_string())].into();
    let results = upload::upload_item(
        &test_client(&server),
        ITEM,
        &paths,
        &opts(),
        None,
        Some(&skip),
        None,
        1,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        statuses(&results),
        [
            ("a.txt".to_string(), "resumed".to_string()),
            ("b.txt".to_string(), "uploaded".to_string()),
            ("c.txt".to_string(), "skipped".to_string())
        ]
    );
    let puts = puts(&server).await;
    assert_eq!(derived(&puts), ["b.txt"], "{puts:?}");
}

/// The concurrent path (four files, three at a time): the last file is
/// held with the local md5, so the third queues the derive, and it is sent
/// after every other upload of the run.
#[tokio::test]
async fn concurrent_run_with_the_last_file_skipped_by_md5_derives_once_and_last() {
    let server = server_holding(&[("d.txt", "file d")]).await;
    let (_dir, paths) = files(&[
        ("a.txt", "file a"),
        ("b.txt", "file b"),
        ("c.txt", "file c"),
        ("d.txt", "file d"),
    ]);
    upload::upload_item(
        &test_client(&server),
        ITEM,
        &paths,
        &opts(),
        None,
        None,
        None,
        3,
        None,
    )
    .await
    .unwrap();
    let puts = puts(&server).await;
    assert_eq!(derived(&puts), ["c.txt"], "{puts:?}");
    assert_eq!(puts.len(), 3, "{puts:?}");
    assert_eq!(
        puts.last().map(|(k, _)| k.as_str()),
        Some("c.txt"),
        "the derive must be the run's last upload: {puts:?}"
    );
}

/// A `--spreadsheet` run: the item's last row is held with the local md5.
#[tokio::test]
async fn spreadsheet_run_with_the_last_file_skipped_by_md5_derives_once() {
    let server = server_holding(&[("b.txt", "file b")]).await;
    let (_dir, paths) = files(&[("a.txt", "new a"), ("b.txt", "file b")]);
    let records: Vec<(String, HashMap<String, String>)> = paths
        .iter()
        .map(|p| {
            let mut fields = HashMap::new();
            fields.insert("file".to_string(), p.to_str().unwrap().to_string());
            fields.insert("mediatype".to_string(), "texts".to_string());
            fields.insert("collection".to_string(), "test_collection".to_string());
            (ITEM.to_string(), fields)
        })
        .collect();
    let results =
        upload::upload_batch(&test_client(&server), records, &opts(), 1, None, None, None)
            .await
            .unwrap();
    assert_eq!(
        statuses(&results),
        [
            ("a.txt".to_string(), "uploaded".to_string()),
            ("b.txt".to_string(), "skipped".to_string())
        ]
    );
    let puts = puts(&server).await;
    assert_eq!(derived(&puts), ["a.txt"], "{puts:?}");
}

/// The GETs of `/metadata/<ITEM>` the run made.
async fn metadata_reads(server: &MockServer) -> usize {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.method.as_str() == "GET" && r.url.path() == format!("/metadata/{ITEM}"))
        .count()
}

/// The first read of the item's metadata fails and later ones would
/// answer: the derive file and every md5 skip rest on that one read, so no
/// file is skipped and the last file, uploaded, carries the derive.
#[tokio::test]
async fn a_failed_metadata_read_cannot_leave_the_run_without_a_derive() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/metadata/{ITEM}")))
        .respond_with(ResponseTemplate::new(500))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/metadata/{ITEM}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "metadata": {"identifier": ITEM, "mediatype": "texts"},
            "files": [
                {"name": "a.txt", "size": "7", "md5": md5_hex(b"older a")},
                {"name": "b.txt", "size": "6", "md5": md5_hex(b"file b")},
            ],
        })))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let (_dir, paths) = files(&[("a.txt", "new a"), ("b.txt", "file b")]);
    upload::upload_item(
        &test_client(&server),
        ITEM,
        &paths,
        &opts(),
        None,
        None,
        None,
        1,
        None,
    )
    .await
    .unwrap();
    let puts = puts(&server).await;
    assert_eq!(derived(&puts), ["b.txt"], "{puts:?}");
}

/// The run reads the item's metadata once, whatever the number of files:
/// a new one-file item and a held two-file item each make one read.
#[tokio::test]
async fn the_run_reads_the_item_metadata_once() {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let (_dir, paths) = files(&[("a.txt", "new a")]);
    upload::upload_item(
        &test_client(&server),
        ITEM,
        &paths,
        &opts(),
        None,
        None,
        None,
        1,
        None,
    )
    .await
    .unwrap();
    assert_eq!(metadata_reads(&server).await, 1, "a new one-file item");

    let server = server_holding(&[("a.txt", "older a"), ("b.txt", "older b")]).await;
    let (_dir, paths) = files(&[("a.txt", "new a"), ("b.txt", "new b")]);
    upload::upload_item(
        &test_client(&server),
        ITEM,
        &paths,
        &opts(),
        None,
        None,
        None,
        1,
        None,
    )
    .await
    .unwrap();
    assert_eq!(metadata_reads(&server).await, 1, "a held two-file item");
}

/// #258: a stale `--checksum-file` gives `b.txt`, the last file, the md5
/// the item lists, while the local `b.txt` has another size. The choice of
/// the derive file and the skip both take the checksum file's md5, so
/// `b.txt` is skipped and `a.txt`, the last upload, queues the derive.
#[tokio::test]
async fn stale_checksum_file_cannot_leave_the_run_without_a_derive() {
    let server = server_holding(&[("a.txt", "older a"), ("b.txt", "file b")]).await;
    let (_dir, paths) = files(&[("a.txt", "new a"), ("b.txt", "file b, edited")]);
    let mut opts = opts();
    opts.checksum_file = Some(HashMap::from([("b.txt".to_string(), md5_hex(b"file b"))]));
    let results = upload::upload_item(
        &test_client(&server),
        ITEM,
        &paths,
        &opts,
        None,
        None,
        None,
        1,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        statuses(&results),
        [
            ("a.txt".to_string(), "uploaded".to_string()),
            ("b.txt".to_string(), "skipped".to_string())
        ]
    );
    let puts = puts(&server).await;
    assert_eq!(
        derived(&puts),
        ["a.txt"],
        "exactly one request of the run must queue the derive: {puts:?}"
    );
}

/// #258 on the concurrent path (`--dashboard`): the derive file is sent
/// last and alone, and is the last file really uploaded.
#[tokio::test]
async fn stale_checksum_file_concurrent_run_derives_once() {
    let server = server_holding(&[("c.txt", "file c")]).await;
    let (_dir, paths) = files(&[("a.txt", "a"), ("b.txt", "b"), ("c.txt", "file c, edited")]);
    let mut opts = opts();
    opts.checksum_file = Some(HashMap::from([("c.txt".to_string(), md5_hex(b"file c"))]));
    let results = upload::upload_item(
        &test_client(&server),
        ITEM,
        &paths,
        &opts,
        None,
        None,
        None,
        4,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        statuses(&results),
        [
            ("a.txt".to_string(), "uploaded".to_string()),
            ("b.txt".to_string(), "uploaded".to_string()),
            ("c.txt".to_string(), "skipped".to_string())
        ]
    );
    let puts = puts(&server).await;
    assert_eq!(derived(&puts), ["b.txt"], "{puts:?}");
    assert_eq!(
        puts.last().map(|(k, _)| k.as_str()),
        Some("b.txt"),
        "{puts:?}"
    );
}
