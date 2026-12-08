//! A batch command stops when a 429 asks for a wait above the 429 rule's
//! cap (10 minutes): the item that got the 429 fails, no further request is
//! sent, the items not yet sent are not recorded, and the run says why and
//! exits 1.
//!
//! Every test runs with `-j 1` against a server that answers every request
//! 429 with `Retry-After: 3600`, so exactly one request may be sent. Before
//! the batch stop, each item was sent and failed in turn: one request per
//! item.
//!
//! All tests are hermetic: every request goes to a wiremock server.

use std::path::Path;
use std::process::Output;
use std::time::Duration;

use tempfile::TempDir;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, ResponseTemplate};

const ITEMS: usize = 20;

async fn server_asking_for_an_hour() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "3600"))
        .mount(&server)
        .await;
    server
}

/// A config for the mock server with S3 keys and account cookies.
fn write_config(dir: &Path, host: &str) -> std::path::PathBuf {
    let path = dir.join("ia.ini");
    std::fs::write(
        &path,
        format!(
            "[general]\nhost = {host}\nsecure = false\n\n\
             [s3]\naccess = test-access\nsecret = test-secret\n\n\
             [cookies]\nlogged-in-user = test%40example.com\nlogged-in-sig = test-sig\n"
        ),
    )
    .unwrap();
    path
}

/// `ia-cli --config-file <cfg> --insecure -H <host> -j 1 [--joblog <log>] <args>`.
fn run(dir: &TempDir, host: &str, joblog: Option<&Path>, args: &[&str], stdin: &str) -> Output {
    let cfg = write_config(dir.path(), host);
    let mut cmd = assert_cmd::cargo_bin_cmd!("ia-cli");
    cmd.env_remove("IA_ACCESS_KEY_ID")
        .env_remove("IA_SECRET_ACCESS_KEY")
        .env_remove("IA_CONFIG_FILE")
        .arg("--config-file")
        .arg(&cfg)
        .args(["--insecure", "-H", host, "-j", "1"]);
    if let Some(log) = joblog {
        cmd.arg("--joblog").arg(log);
    }
    cmd.args(args)
        .write_stdin(stdin.to_string())
        .timeout(Duration::from_secs(60))
        .output()
        .unwrap()
}

fn item_list(dir: &TempDir) -> std::path::PathBuf {
    let path = dir.path().join("items.txt");
    let ids: Vec<String> = (1..=ITEMS).map(|n| format!("item-{n}")).collect();
    std::fs::write(&path, ids.join("\n") + "\n").unwrap();
    path
}

/// One request sent, exit 1, and the reason on stderr.
async fn assert_stopped_after_one_request(server: &MockServer, output: &Output) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let sent = server.received_requests().await.unwrap_or_default().len();
    assert_eq!(
        sent, 1,
        "a 429 asking for an hour must stop the batch; {sent} requests were sent. stderr: {stderr}"
    );
    assert!(!output.status.success(), "must exit 1; stderr: {stderr}");
    assert!(
        stderr.contains("stopped") && stderr.contains("3600s"),
        "must say why it stopped; stderr: {stderr}"
    );
}

#[tokio::test]
async fn metadata_modify_stops_and_records_only_the_item_sent() {
    let server = server_asking_for_an_hour().await;
    let host = server.uri().replace("http://", "");
    let dir = tempfile::tempdir().unwrap();
    let items = item_list(&dir);
    let log = dir.path().join("log.jsonl");
    let output = run(
        &dir,
        &host,
        Some(&log),
        &[
            "metadata",
            "modify",
            "--itemlist",
            items.to_str().unwrap(),
            "-m",
            "title:New",
        ],
        "",
    );
    assert_stopped_after_one_request(&server, &output).await;
    let log = std::fs::read_to_string(&log).unwrap_or_default();
    assert_eq!(
        log.lines().count(),
        1,
        "only the item that got the 429 is in the job log: {log:?}"
    );
}

#[tokio::test]
async fn metadata_import_stops() {
    let server = server_asking_for_an_hour().await;
    let host = server.uri().replace("http://", "");
    let dir = tempfile::tempdir().unwrap();
    let csv = dir.path().join("import.csv");
    let rows: Vec<String> = (1..=ITEMS).map(|n| format!("item-{n},Title {n}")).collect();
    std::fs::write(&csv, format!("identifier,title\n{}\n", rows.join("\n"))).unwrap();
    let output = run(
        &dir,
        &host,
        None,
        &["metadata", "import", csv.to_str().unwrap()],
        "",
    );
    assert_stopped_after_one_request(&server, &output).await;
}

#[tokio::test]
async fn metadata_export_stops() {
    let server = server_asking_for_an_hour().await;
    let host = server.uri().replace("http://", "");
    let dir = tempfile::tempdir().unwrap();
    let items = item_list(&dir);
    let output = run(
        &dir,
        &host,
        None,
        &["metadata", "export", "--itemlist", items.to_str().unwrap()],
        "",
    );
    assert_stopped_after_one_request(&server, &output).await;
}

#[tokio::test]
async fn account_list_stops() {
    let server = server_asking_for_an_hour().await;
    let host = server.uri().replace("http://", "");
    let dir = tempfile::tempdir().unwrap();
    let lines: Vec<String> = (1..=ITEMS).map(|n| format!("@example-user-{n}")).collect();
    let output = run(
        &dir,
        &host,
        None,
        &["account", "--get-screenname"],
        &(lines.join("\n") + "\n"),
    );
    assert_stopped_after_one_request(&server, &output).await;
}

#[tokio::test]
async fn tasks_submit_batch_stops() {
    let server = server_asking_for_an_hour().await;
    let host = server.uri().replace("http://", "");
    let dir = tempfile::tempdir().unwrap();
    let items = item_list(&dir);
    let output = run(
        &dir,
        &host,
        None,
        &[
            "tasks",
            "submit",
            "--cmd",
            "derive",
            "--itemlist",
            items.to_str().unwrap(),
        ],
        "",
    );
    assert_stopped_after_one_request(&server, &output).await;
}

#[tokio::test]
async fn tasks_rerun_batch_stops() {
    let server = server_asking_for_an_hour().await;
    let host = server.uri().replace("http://", "");
    let dir = tempfile::tempdir().unwrap();
    let ids: Vec<String> = (1..=ITEMS).map(|n| (1000 + n).to_string()).collect();
    let mut args = vec!["tasks", "rerun"];
    args.extend(ids.iter().map(String::as_str));
    let output = run(&dir, &host, None, &args, "");
    assert_stopped_after_one_request(&server, &output).await;
}

/// An item whose metadata read is in flight when another item stops the
/// batch is read, but its write is not sent.
#[tokio::test]
async fn metadata_modify_sends_no_write_after_the_batch_stopped() {
    use wiremock::matchers::{method, path};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/metadata/item-1"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "3600"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/metadata/item-2"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({
                    "metadata": {"identifier": "item-2", "title": "Old"},
                    "files": []
                }))
                .set_delay(Duration::from_millis(800)),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"success": true, "task_id": 1})),
        )
        .expect(0)
        .mount(&server)
        .await;

    let host = server.uri().replace("http://", "");
    let dir = tempfile::tempdir().unwrap();
    let items = dir.path().join("items.txt");
    std::fs::write(&items, "item-1\nitem-2\n").unwrap();
    let cfg = write_config(dir.path(), &host);
    let output = assert_cmd::cargo_bin_cmd!("ia-cli")
        .env_remove("IA_ACCESS_KEY_ID")
        .env_remove("IA_SECRET_ACCESS_KEY")
        .env_remove("IA_CONFIG_FILE")
        .arg("--config-file")
        .arg(&cfg)
        .args(["--insecure", "-H", &host, "-j", "2"])
        .args([
            "metadata",
            "modify",
            "--itemlist",
            items.to_str().unwrap(),
            "-m",
            "title:New",
        ])
        .timeout(Duration::from_secs(60))
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "stderr: {stderr}");
    let gets = server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.method.as_str() == "GET")
        .count();
    assert_eq!(
        gets, 2,
        "both reads were in flight together; stderr: {stderr}"
    );
    // Dropping `server` checks that no POST was sent.
}
