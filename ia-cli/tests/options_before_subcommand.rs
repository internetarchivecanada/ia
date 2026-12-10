//! Options given before a subcommand name in `ia-cli update`, `ia-cli upload`,
//! `ia-cli tasks` and `ia-cli metadata` (#199).
//!
//! These commands declare the bare form's options on the parent command. An
//! option given before a subcommand name is used as if given after it when
//! the subcommand takes an option of the same name and meaning; anything
//! else given there (an option the subcommand does not take, or takes with
//! another meaning, or a positional argument) is refused before any request,
//! with an error naming it. `ia-cli search` follows the same rule
//! (`search_flag_position.rs`).
//!
//! Hermetic: requests go to a wiremock server named as `host` in a temporary
//! config file. `ia-cli update` runs with its proxy set to a loopback listener
//! that counts connections and answers none, so a request meant for GitHub
//! never leaves the machine.

use std::fs;
use std::io::Read;
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use assert_cmd::Command;
use serde_json::{json, Value};
use tempfile::{NamedTempFile, TempDir};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

/// The phrase every refusal of an option before a subcommand name contains.
fn before(sub: &str) -> String {
    format!("given before the subcommand '{sub}'")
}

/// A server whose every unmatched request gets 400 (not retried).
fn server(rt: &tokio::runtime::Runtime) -> MockServer {
    rt.block_on(MockServer::start())
}

fn host_of(server: &MockServer) -> String {
    server.uri().trim_start_matches("http://").to_string()
}

/// Config naming `server` as host, with S3 keys and a logged-in user.
fn config_for(server: &MockServer) -> NamedTempFile {
    let f = NamedTempFile::new().unwrap();
    fs::write(
        f.path(),
        format!(
            "[general]\nhost = {}\nsecure = false\n\n[s3]\naccess = test-access\nsecret = test-secret\n\n\
             [cookies]\nlogged-in-user = test%40example.com\n",
            host_of(server)
        ),
    )
    .unwrap();
    f
}

fn ia(config: &NamedTempFile) -> Command {
    let mut cmd = assert_cmd::cargo_bin_cmd!("ia-cli");
    cmd.env(
        "IA_CACHE_DIR",
        concat!(env!("CARGO_TARGET_TMPDIR"), "/ia-cache"),
    )
    .env_remove("IA_ACCESS_KEY_ID")
    .env_remove("IA_SECRET_ACCESS_KEY")
    .arg("--config-file")
    .arg(config.path());
    cmd
}

fn requests(rt: &tokio::runtime::Runtime, server: &MockServer) -> Vec<Request> {
    rt.block_on(server.received_requests()).unwrap_or_default()
}

/// Runs `ia-cli <args>` against a fresh server with nothing mounted, asserts it
/// fails with nothing on stdout and no request sent, and returns stderr.
fn refused(args: &[&str]) -> String {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = server(&rt);
    let cfg = config_for(&server);
    let out = ia(&cfg).args(args).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let sent = requests(&rt, &server);
    assert!(
        !out.status.success(),
        "ia-cli {args:?} succeeded\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert_eq!(out.status.code(), Some(1), "ia-cli {args:?}: {stderr}");
    assert!(stdout.is_empty(), "ia-cli {args:?} printed: {stdout}");
    assert!(
        sent.is_empty(),
        "ia-cli {args:?} sent {} request(s), first {} {}; stderr: {stderr}",
        sent.len(),
        sent[0].method,
        sent[0].url
    );
    stderr
}

/// Asserts `ia-cli <args>` is refused naming `spelling` before `sub`.
fn assert_refused(args: &[&str], spelling: &str, sub: &str) {
    let stderr = refused(args);
    assert!(
        stderr.contains(&before(sub)) && stderr.contains(spelling),
        "ia-cli {args:?}: expected a refusal naming {spelling} before '{sub}', got: {stderr}"
    );
}

/// Asserts stderr is the JSON error object with code `invalid_argument`
/// and a message containing each of `parts`.
fn assert_json_refusal(stderr: &str, parts: &[&str]) {
    let line = stderr
        .lines()
        .find(|l| l.starts_with('{'))
        .unwrap_or_else(|| panic!("no JSON error on stderr: {stderr}"));
    let v: Value = serde_json::from_str(line).unwrap();
    assert_eq!(v["error"]["code"], "invalid_argument", "{stderr}");
    let message = v["error"]["message"].as_str().unwrap_or_default();
    for part in parts {
        assert!(message.contains(part), "{part:?} not in {message:?}");
    }
}

// ─── ia-cli update ───────────────────────────────────────────────────────────────

/// A loopback listener standing in for the HTTPS proxy: it counts the
/// connections it receives and closes each at once.
fn counting_proxy() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&count);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            seen.fetch_add(1, Ordering::SeqCst);
            if let Ok(mut s) = stream {
                let mut buf = [0u8; 256];
                let _ = s.read(&mut buf);
            }
        }
    });
    (format!("http://{addr}"), count)
}

/// Runs `ia-cli update <args>` with every proxy variable pointing at a counting
/// loopback listener; returns the output and the connections it received.
fn update(args: &[&str]) -> (std::process::Output, usize) {
    let (proxy, count) = counting_proxy();
    let mut cmd = assert_cmd::cargo_bin_cmd!("ia-cli");
    for var in [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ] {
        cmd.env(var, &proxy);
    }
    cmd.env_remove("NO_PROXY").env_remove("no_proxy");
    let out = cmd.arg("update").args(args).output().unwrap();
    (out, count.load(Ordering::SeqCst))
}

#[test]
fn update_check_before_list_is_refused_without_a_request() {
    let (out, connections) = update(&["--check", "list"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(out.stdout.is_empty());
    assert!(
        stderr.contains("--check") && stderr.contains(&before("list")),
        "{stderr}"
    );
    assert_eq!(connections, 0, "a request was attempted: {stderr}");
}

#[test]
fn update_check_before_install_is_refused_without_a_request() {
    let (out, connections) = update(&["--check", "install", "0.1.0"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("--check") && stderr.contains(&before("install")),
        "{stderr}"
    );
    assert_eq!(connections, 0);
}

#[test]
fn update_check_refusal_is_the_json_error_with_json_on_either_side() {
    for args in [
        &["--check", "--json", "install", "0.1.0"][..],
        &["--check", "install", "0.1.0", "--json"][..],
    ] {
        let (out, connections) = update(args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {stderr}");
        assert_json_refusal(&stderr, &["--check", &before("install")]);
        assert_eq!(connections, 0);
    }
}

// ─── ia-cli upload ───────────────────────────────────────────────────────────────

fn template_dir() -> TempDir {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("a.txt"), "aaaa").unwrap();
    dir
}

#[test]
fn upload_json_before_template_prints_jsonl() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = server(&rt);
    let cfg = config_for(&server);
    let dir = template_dir();
    let out = ia(&cfg)
        .args(["upload", "--json", "template"])
        .arg(dir.path())
        .assert()
        .success();
    let stdout = String::from_utf8(out.get_output().stdout.clone()).unwrap();
    assert!(!stdout.trim().is_empty());
    for line in stdout.lines() {
        assert!(
            serde_json::from_str::<Value>(line).is_ok(),
            "not JSON: {line:?} in\n{stdout}"
        );
    }
}

#[test]
fn bare_upload_options_before_template_are_refused() {
    let dir = template_dir();
    let d = dir.path().to_str().unwrap();
    for (opts, spelling) in [
        (&["--clobber"][..], "--clobber"),
        (&["--dry-run"][..], "--dry-run"),
        (&["--retries", "3"][..], "--retries"),
        (&["-m", "title:x"][..], "-m/--metadata"),
        (&["--size-hint", "5"][..], "--size-hint"),
        (&["--no-derive"][..], "--no-derive"),
        (&["--remote-name", "x"][..], "--remote-name"),
        (&["--multipart=on"][..], "--multipart"),
        (&["--spreadsheet", "batch.csv"][..], "--spreadsheet"),
    ] {
        let mut args = vec!["upload"];
        args.extend_from_slice(opts);
        args.extend_from_slice(&["template", d]);
        assert_refused(&args, spelling, "template");
    }
}

#[test]
fn an_identifier_before_template_is_refused() {
    let dir = template_dir();
    let d = dir.path().to_str().unwrap();
    assert_refused(
        &["upload", "my-item", "template", d],
        "'my-item'",
        "template",
    );
}

#[test]
fn upload_refusal_is_the_json_error_with_json_after_the_name() {
    let dir = template_dir();
    let d = dir.path().to_str().unwrap();
    let stderr = refused(&["upload", "--clobber", "template", d, "--json"]);
    assert_json_refusal(&stderr, &["--clobber", &before("template")]);
}

/// Two unfinished uploads on `my-item`; `deletes` aborts may arrive.
fn cleanup_server(rt: &tokio::runtime::Runtime, deletes: u64) -> MockServer {
    let server = server(rt);
    rt.block_on(async {
        Mock::given(method("GET"))
            .and(path("/my-item"))
            .and(query_param("uploads", ""))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                "<ListMultipartUploadsResult>\
                 <Upload><Key>a.bin</Key><UploadId>u1</UploadId><Initiated>2026-10-02T01:00:00.000Z</Initiated></Upload>\
                 </ListMultipartUploadsResult>",
            ))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/my-item/a.bin"))
            .and(query_param("uploadId", "u1"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"<ListPartsResult><Part><PartNumber>1</PartNumber><ETag>"e1"</ETag><Size>10</Size></Part></ListPartsResult>"#,
            ))
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(204))
            .expect(deletes)
            .mount(&server)
            .await;
    });
    server
}

#[test]
fn upload_dry_run_before_cleanup_aborts_nothing() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = cleanup_server(&rt, 0);
    let cfg = config_for(&server);
    ia(&cfg)
        .args(["upload", "--dry-run", "cleanup", "my-item", "--abort-all"])
        .assert()
        .success();
    rt.block_on(server.verify());
}

#[test]
fn upload_json_before_cleanup_prints_jsonl() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = cleanup_server(&rt, 0);
    let cfg = config_for(&server);
    let out = ia(&cfg)
        .args(["upload", "--json", "cleanup", "my-item"])
        .assert()
        .success();
    let stdout = String::from_utf8(out.get_output().stdout.clone()).unwrap();
    let first = stdout.lines().next().unwrap_or_default();
    let v: Value =
        serde_json::from_str(first).unwrap_or_else(|_| panic!("not JSONL on stdout: {stdout:?}"));
    assert_eq!(v["upload_id"], "u1", "{stdout}");
}

#[test]
fn bare_upload_options_before_cleanup_are_refused() {
    for (opts, spelling) in [
        (&["--clobber"][..], "--clobber"),
        (&["--retries", "3"][..], "--retries"),
        (&["--no-verify"][..], "--no-verify"),
    ] {
        let mut args = vec!["upload"];
        args.extend_from_slice(opts);
        args.extend_from_slice(&["cleanup", "my-item"]);
        assert_refused(&args, spelling, "cleanup");
    }
}

/// A one-row spreadsheet for `test-item` with a 4-byte file.
fn one_row_sheet(dir: &TempDir) -> PathBuf {
    let a = dir.path().join("a.txt");
    fs::write(&a, "aaaa").unwrap();
    let sheet = dir.path().join("batch.csv");
    fs::write(
        &sheet,
        format!(
            "identifier,file,mediatype,collection\ntest-item,{},texts,test_collection\n",
            a.display()
        ),
    )
    .unwrap();
    sheet
}

/// A server that answers PUTs; `puts` of them may arrive.
fn put_server(rt: &tokio::runtime::Runtime, puts: u64) -> MockServer {
    let server = server(rt);
    rt.block_on(
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(200))
            .expect(puts)
            .mount(&server),
    );
    server
}

const IMPORT_QUIET: [&str; 3] = ["--no-verify", "--clobber", "--no-collection-check"];

#[test]
fn upload_dry_run_before_import_uploads_nothing() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = put_server(&rt, 0);
    let cfg = config_for(&server);
    let dir = TempDir::new().unwrap();
    let sheet = one_row_sheet(&dir);
    ia(&cfg)
        .args(["upload", "--dry-run", "import"])
        .arg(&sheet)
        .args(IMPORT_QUIET)
        .assert()
        .success();
    rt.block_on(server.verify());
}

#[test]
fn upload_size_hint_before_import_is_sent() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = put_server(&rt, 1);
    let cfg = config_for(&server);
    let dir = TempDir::new().unwrap();
    let sheet = one_row_sheet(&dir);
    ia(&cfg)
        .args(["upload", "--size-hint", "123456", "import"])
        .arg(&sheet)
        .args(IMPORT_QUIET)
        .assert()
        .success();
    let hints: Vec<String> = requests(&rt, &server)
        .iter()
        .filter(|r| r.method.as_str() == "PUT")
        .flat_map(|r| {
            r.headers
                .get_all("x-archive-size-hint")
                .iter()
                .map(|v| v.to_str().unwrap().to_string())
                .collect::<Vec<_>>()
        })
        .collect();
    assert_eq!(hints, vec!["123456".to_string()]);
}

#[test]
fn upload_options_import_does_not_take_are_refused_before_it() {
    let dir = TempDir::new().unwrap();
    let sheet = one_row_sheet(&dir);
    let s = sheet.to_str().unwrap();
    for (opts, spelling) in [
        (&["--remote-name", "x"][..], "--remote-name"),
        (&["--keep-directories"][..], "--keep-directories"),
        (&["--spreadsheet", "other.csv"][..], "--spreadsheet"),
    ] {
        let mut args = vec!["upload"];
        args.extend_from_slice(opts);
        args.extend_from_slice(&["import", s]);
        assert_refused(&args, spelling, "import");
    }
}

#[test]
fn upload_value_option_on_both_sides_of_import_is_refused() {
    let dir = TempDir::new().unwrap();
    let sheet = one_row_sheet(&dir);
    let s = sheet.to_str().unwrap();
    let stderr = refused(&["upload", "--retries", "3", "import", s, "--retries", "4"]);
    assert!(
        stderr.contains("--retries") && stderr.contains("more than once"),
        "{stderr}"
    );
}

// ─── ia-cli tasks ────────────────────────────────────────────────────────────────

#[test]
fn tasks_json_before_log_prints_json() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = server(&rt);
    rt.block_on(
        Mock::given(method("GET"))
            .and(path("/services/tasks.php"))
            .and(query_param("task_log", "123"))
            .respond_with(ResponseTemplate::new(200).set_body_string("line one\n"))
            .mount(&server),
    );
    let cfg = config_for(&server);
    let out = ia(&cfg)
        .args(["tasks", "--json", "log", "123"])
        .assert()
        .success();
    let stdout = String::from_utf8(out.get_output().stdout.clone()).unwrap();
    let v: Value =
        serde_json::from_str(stdout.trim()).unwrap_or_else(|_| panic!("not JSON: {stdout:?}"));
    assert_eq!(v["task_id"], 123);
}

/// Every list filter, with a value where it takes one.
const TASK_FILTERS: [(&[&str], &str); 14] = [
    (&["--cmd", "derive.php"], "--cmd"),
    (&["--submitter", "a@example.com"], "--submitter"),
    (&["--server", "ia600100"], "--server"),
    (&["--priority", "1"], "--priority"),
    (&["--args", "x"], "--args"),
    (&["--color", "red"], "--color"),
    (&["--task-id", "5"], "--task-id"),
    (&["--since", "2026-01-01"], "--since"),
    (&["--before", "2026-01-01"], "--before"),
    (&["--limit", "3"], "--limit"),
    (&["--active-only"], "--active-only"),
    (&["--completed-only"], "--completed-only"),
    (&["--no-summary"], "--no-summary"),
    (&["-p", "a=b"], "-p/--parameter"),
];

#[test]
fn tasks_list_filters_before_a_subcommand_are_refused() {
    let subs: [(&str, &[&str]); 4] = [
        (
            "submit",
            &["submit", "test-item", "--cmd", "derive.php", "--dry-run"],
        ),
        ("log", &["log", "123"]),
        ("rerun", &["rerun", "123"]),
        ("rate-limit", &["rate-limit"]),
    ];
    for (name, sub) in subs {
        for (opts, spelling) in TASK_FILTERS {
            // --cmd, --color and --submitter filter `rerun` too.
            if name == "rerun" && ["--cmd", "--color", "--submitter"].contains(&spelling) {
                continue;
            }
            let mut args = vec!["tasks"];
            args.extend_from_slice(opts);
            args.extend_from_slice(sub);
            assert_refused(&args, spelling, name);
        }
    }
}

#[test]
fn tasks_identifier_before_log_is_refused() {
    assert_refused(&["tasks", "my-item", "log", "123"], "'my-item'", "log");
}

#[test]
fn tasks_refusal_is_the_json_error_with_json_on_either_side() {
    for args in [
        &["tasks", "--json", "--limit", "3", "log", "123"][..],
        &["tasks", "--limit", "3", "log", "123", "--json"][..],
    ] {
        let stderr = refused(args);
        assert_json_refusal(&stderr, &["--limit", &before("log")]);
    }
}

#[test]
fn tasks_cmd_before_rerun_filters_the_tasks_to_rerun() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = server(&rt);
    let body = [
        r#"{"category":"summary","queued":0,"running":0,"error":1,"paused":0}"#,
        r#"{"category":"catalog","task_id":111,"identifier":"test-item","cmd":"derive.php","submitter":"test@example.com","submittime":"2026-03-10 12:00:00","server":"ia600100.us.archive.org","color":"red","priority":0}"#,
    ]
    .join("\n");
    rt.block_on(async {
        Mock::given(method("GET"))
            .and(path("/services/tasks.php"))
            .and(query_param("cmd", "derive.php"))
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/services/tasks.php"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"success": true, "value": {"111": "test-item"}})),
            )
            .expect(1)
            .mount(&server)
            .await;
    });
    let cfg = config_for(&server);
    ia(&cfg)
        .args(["tasks", "--cmd", "derive.php", "rerun"])
        .assert()
        .success();
    rt.block_on(server.verify());
}

// ─── ia-cli metadata ─────────────────────────────────────────────────────────────

#[test]
fn metadata_json_before_schema_gives_the_json_error() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = server(&rt);
    rt.block_on(
        Mock::given(method("GET"))
            .and(path("/metadata/ia-metadata/schema"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server),
    );
    let cfg = config_for(&server);
    let out = ia(&cfg)
        .args(["metadata", "--json", "schema"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    let line = stderr.lines().find(|l| l.starts_with('{'));
    assert!(
        line.is_some_and(|l| serde_json::from_str::<Value>(l).is_ok_and(|v| v["error"].is_object())),
        "no JSON error on stderr: {stderr}"
    );
}

#[test]
fn metadata_read_options_before_a_subcommand_are_refused() {
    let dir = TempDir::new().unwrap();
    let ids = dir.path().join("ids.txt");
    fs::write(&ids, "nasa\n").unwrap();
    let ids = ids.to_str().unwrap();
    let subs: [(&str, Vec<&str>); 4] = [
        ("schema", vec!["schema"]),
        (
            "modify",
            vec!["modify", "nasa", "-m", "title:x", "--dry-run"],
        ),
        ("export", vec!["export", "--itemlist", ids]),
        ("audit", vec!["audit", "nasa"]),
    ];
    let options: [(&[&str], &str); 5] = [
        (&["-e"], "-e/--exists"),
        (&["-F"], "-F/--formats"),
        (&["--spreadsheet", "batch.csv"], "--spreadsheet"),
        (&["-p", "a=b"], "-p/--parameters"),
        (&["--pretty"], "--pretty"),
    ];
    for (name, sub) in &subs {
        for (opts, spelling) in options {
            // -p and --pretty mean the same for export.
            if *name == "export" && ["-p/--parameters", "--pretty"].contains(&spelling) {
                continue;
            }
            let mut args = vec!["metadata"];
            args.extend_from_slice(opts);
            args.extend_from_slice(sub);
            assert_refused(&args, spelling, name);
        }
    }
}

#[test]
fn metadata_write_options_before_schema_are_refused() {
    for (opts, spelling) in [
        (&["--dry-run"][..], "--dry-run"),
        (&["-m", "title:x"][..], "-m/--metadata"),
        (&["--search", "x"][..], "--search"),
    ] {
        let mut args = vec!["metadata"];
        args.extend_from_slice(opts);
        args.push("schema");
        assert_refused(&args, spelling, "schema");
    }
}

#[test]
fn metadata_refusal_is_the_json_error_with_json_on_either_side() {
    for args in [
        &["metadata", "--json", "-e", "schema"][..],
        &["metadata", "-e", "schema", "--json"][..],
    ] {
        let stderr = refused(args);
        assert_json_refusal(&stderr, &["-e/--exists", &before("schema")]);
    }
}

fn item_server(rt: &tokio::runtime::Runtime, writes: u64) -> MockServer {
    let server = server(rt);
    rt.block_on(async {
        Mock::given(method("GET"))
            .and(path("/metadata/nasa"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "metadata": {"identifier": "nasa", "title": "Old"},
                "files": []
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"success": true, "task_id": 1})),
            )
            .expect(writes)
            .mount(&server)
            .await;
    });
    server
}

#[test]
fn metadata_dry_run_before_modify_writes_nothing() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = item_server(&rt, 0);
    let cfg = config_for(&server);
    ia(&cfg)
        .args(["metadata", "--dry-run", "modify", "nasa", "-m", "title:New"])
        .assert()
        .success();
    rt.block_on(server.verify());
}

#[test]
fn metadata_pretty_and_parameters_before_export_are_used() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = item_server(&rt, 0);
    let cfg = config_for(&server);
    let dir = TempDir::new().unwrap();
    let ids = dir.path().join("ids.txt");
    fs::write(&ids, "nasa\n").unwrap();
    let out = ia(&cfg)
        .args([
            "metadata",
            "--pretty",
            "-p",
            "dark_ok=1",
            "export",
            "--itemlist",
        ])
        .arg(&ids)
        .assert()
        .success();
    let stdout = String::from_utf8(out.get_output().stdout.clone()).unwrap();
    assert!(
        stdout.trim().lines().count() > 1,
        "not pretty-printed: {stdout:?}"
    );
    let sent = requests(&rt, &server);
    assert!(
        sent.iter()
            .any(|r| r.url.query().is_some_and(|q| q.contains("dark_ok=1"))),
        "no request carried dark_ok=1: {:?}",
        sent.iter().map(|r| r.url.to_string()).collect::<Vec<_>>()
    );
}

#[test]
fn metadata_itemlist_before_modify_with_an_identifier_after_is_refused() {
    let dir = TempDir::new().unwrap();
    let ids = dir.path().join("ids.txt");
    fs::write(&ids, "nasa\n").unwrap();
    let stderr = refused(&[
        "metadata",
        "--itemlist",
        ids.to_str().unwrap(),
        "modify",
        "nasa",
        "-m",
        "title:x",
    ]);
    assert!(
        stderr.contains("--itemlist") && stderr.contains("cannot be used with"),
        "{stderr}"
    );
}

#[test]
fn upload_dashboard_before_import_with_json_after_it_is_refused() {
    let dir = TempDir::new().unwrap();
    let sheet = one_row_sheet(&dir);
    let stderr = refused(&[
        "upload",
        "--dashboard",
        "import",
        sheet.to_str().unwrap(),
        "--json",
    ]);
    assert!(stderr.contains("mutually exclusive"), "{stderr}");
}

// ─── A subcommand name after an identifier ───────────────────────────────────

/// `ia-cli metadata ID remove -m F:V` reads `remove` as a second identifier
/// (the identifiers are a list), so the write would set F on both items:
/// the opposite of a remove. Refused before any request, naming the word
/// and the form that was meant.
#[test]
fn metadata_subcommand_name_after_an_identifier_is_refused() {
    for name in [
        "remove",
        "modify",
        "append",
        "append-list",
        "insert",
        "export",
        "audit",
        "schema",
        "import",
    ] {
        let stderr = refused(&["metadata", "nasa", name, "-m", "subject:x", "--dry-run"]);
        assert!(
            stderr.contains(&format!("'{name}'"))
                && stderr.contains(&format!("ia-cli metadata {name} ")),
            "{name}: {stderr}"
        );
    }
}

#[test]
fn metadata_subcommand_name_after_an_identifier_is_the_json_error_under_json() {
    let stderr = refused(&["metadata", "nasa", "remove", "-m", "subject:x", "--json"]);
    assert_json_refusal(&stderr, &["'remove'", "ia-cli metadata remove "]);
}

/// After `--`, every word is an identifier, so an item named like a
/// subcommand can still be read.
#[test]
fn metadata_identifier_named_like_a_subcommand_is_read_after_a_double_dash() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = server(&rt);
    rt.block_on(async {
        for id in ["nasa", "remove"] {
            Mock::given(method("GET"))
                .and(path(format!("/metadata/{id}")))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "metadata": {"identifier": id},
                    "files": []
                })))
                .mount(&server)
                .await;
        }
    });
    let cfg = config_for(&server);
    ia(&cfg)
        .args(["metadata", "--", "nasa", "remove"])
        .assert()
        .success();
    let paths: Vec<String> = requests(&rt, &server)
        .iter()
        .map(|r| r.url.path().to_string())
        .collect();
    assert!(paths.contains(&"/metadata/remove".to_string()), "{paths:?}");
}

/// Only the identifiers after `--` may be subcommand names: `remove`
/// before it is refused as without `--`.
#[test]
fn metadata_subcommand_name_before_a_double_dash_is_still_refused() {
    let stderr = refused(&[
        "metadata",
        "a",
        "remove",
        "-m",
        "subject:x",
        "--dry-run",
        "--",
        "b",
    ]);
    assert!(
        stderr.contains("'remove'") && stderr.contains("ia-cli metadata remove "),
        "{stderr}"
    );
}
