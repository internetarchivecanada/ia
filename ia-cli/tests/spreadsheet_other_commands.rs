//! How the spreadsheet commands other than `upload` treat a value in a
//! column with no name, and a workbook date cell. `metadata --spreadsheet`
//! sent such a value as a JSON Patch at path `/` and dropped one past the
//! end of the header row, and `collection create` failed on an empty
//! metadata key, so both refuse it now; `tasks submit` and `verify` read
//! only named columns and ignore it. Every request goes to a local mock.

use std::fs;
use std::path::Path;
use tempfile::{NamedTempFile, TempDir};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// A mock that answers the item `item-1` (one file, `a.txt` holding `a`)
/// and accepts metadata writes to it.
async fn server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/metadata/item-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "metadata": {"identifier": "item-1", "title": "Old"},
            "files": [{"name": "a.txt", "md5": "0cc175b9c0f1b6a831c399e269772661", "size": "1"}]
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/metadata/item-1"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"success": true, "task_id": 1, "log": "x"})),
        )
        .mount(&server)
        .await;
    server
}

/// Run `ia-cli <args>` in `dir` against `server`; returns (success, stderr).
fn run(server: &MockServer, dir: &Path, args: &[&str]) -> (bool, String) {
    let host = server.uri().replace("http://", "");
    let cfg = NamedTempFile::new().unwrap();
    fs::write(
        cfg.path(),
        format!("[general]\nhost = {host}\nsecure = false\n\n[s3]\naccess = a\nsecret = b\n"),
    )
    .unwrap();
    let out = assert_cmd::cargo_bin_cmd!("ia-cli")
        .current_dir(dir)
        .arg("--config-file")
        .arg(cfg.path())
        .args(["--insecure", "-H", &host])
        .args(args)
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// A folder with `a.txt` and `sheet.csv` holding `csv`.
fn folder(csv: &str) -> TempDir {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("a.txt"), "a").unwrap();
    fs::write(dir.path().join("sheet.csv"), csv).unwrap();
    dir
}

/// The decoded bodies of the metadata writes the server received.
async fn writes(server: &MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.method.as_str() == "POST")
        .map(|r| {
            urlencoding::decode(&String::from_utf8_lossy(&r.body))
                .unwrap()
                .into_owned()
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn metadata_refuses_a_value_in_a_column_with_no_name() {
    for csv in [
        "identifier,title,,x\nitem-1,New,stray,\n",
        "identifier,title\nitem-1,New,stray\n",
    ] {
        let server = server().await;
        let dir = folder(csv);
        let (ok, stderr) = run(
            &server,
            dir.path(),
            &["metadata", "--spreadsheet", "sheet.csv"],
        );
        assert!(!ok, "{csv:?} must be refused: {stderr}");
        assert!(stderr.contains("column 3 (C) has no name"), "{stderr}");
        assert_eq!(writes(&server).await, Vec::<String>::new(), "{csv:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn collection_create_refuses_a_value_in_a_column_with_no_name() {
    let server = server().await;
    let dir = folder("identifier,title,,x\nmy-coll,T,stray,\n");
    let (ok, stderr) = run(
        &server,
        dir.path(),
        &[
            "collection",
            "create",
            "--spreadsheet",
            "sheet.csv",
            "--collection",
            "opensource",
            "--dry-run",
        ],
    );
    assert!(!ok, "must be refused: {stderr}");
    assert!(stderr.contains("column 3 (C) has no name"), "{stderr}");
}

#[tokio::test(flavor = "multi_thread")]
async fn tasks_submit_ignores_a_value_in_a_column_with_no_name() {
    let server = server().await;
    let dir = folder("identifier,cmd,,x\nitem-1,derive.php,stray,\n");
    let (ok, stderr) = run(
        &server,
        dir.path(),
        &["tasks", "submit", "--spreadsheet", "sheet.csv", "--dry-run"],
    );
    assert!(ok, "{stderr}");
    assert!(stderr.contains("dry-run item-1 → derive.php"), "{stderr}");
}

#[tokio::test(flavor = "multi_thread")]
async fn verify_ignores_a_value_in_a_column_with_no_name() {
    let server = server().await;
    let dir = folder("identifier,file,,x\nitem-1,a.txt,stray,\n");
    let (ok, stderr) = run(
        &server,
        dir.path(),
        &["verify", "--spreadsheet", "sheet.csv"],
    );
    assert!(ok, "{stderr}");
    assert!(stderr.contains("1 verified"), "{stderr}");
}

#[tokio::test(flavor = "multi_thread")]
async fn metadata_writes_a_workbook_date_cell_as_a_date() {
    let server = server().await;
    let dir = TempDir::new().unwrap();
    let sheet = dir.path().join("sheet.xlsx");
    let mut workbook = rust_xlsxwriter::Workbook::new();
    let ws = workbook.add_worksheet();
    ws.write_string(0, 0, "identifier").unwrap();
    ws.write_string(0, 1, "date").unwrap();
    ws.write_string(1, 0, "item-1").unwrap();
    let format = rust_xlsxwriter::Format::new().set_num_format("m/d/yy");
    ws.write_number_with_format(1, 1, 31168.0, &format).unwrap();
    workbook.save(&sheet).unwrap();

    let (ok, stderr) = run(
        &server,
        dir.path(),
        &["metadata", "--spreadsheet", "sheet.xlsx"],
    );
    assert!(ok, "{stderr}");
    let bodies = writes(&server).await;
    assert_eq!(bodies.len(), 1, "{bodies:?}");
    assert!(
        bodies[0].contains(r#"{"op":"add","path":"/date","value":"1985-05-01"}"#),
        "{}",
        bodies[0]
    );
}
