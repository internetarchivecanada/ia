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
//! All tests are hermetic: every request goes to a wiremock server, or to a
//! loopback server on 127.0.0.1 where an answer must wait for an event.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Output, Stdio};
use std::sync::{Arc, Condvar, Mutex};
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

/// What the loopback server of
/// [`metadata_modify_sends_no_write_after_the_batch_stopped`] has seen.
#[derive(Default)]
struct HeldReads {
    /// The read of item-2 has arrived.
    second_read: bool,
    /// The command has reported item-1's failure, so the batch is stopped.
    first_failed: bool,
    /// item-1's read was answered without item-2's having arrived (only
    /// after the wait for it ran out).
    first_answered_alone: bool,
    /// item-2's read was answered without item-1's failure having been
    /// reported (only after the wait for it ran out).
    second_answered_early: bool,
    gets: usize,
    posts: usize,
}

type Shared = Arc<(Mutex<HeldReads>, Condvar)>;

/// How long the server waits for an event before answering anyway, so a
/// client that never sends what the test waits for fails the test instead
/// of hanging it.
const EVENT_LIMIT: Duration = Duration::from_secs(60);

/// How long the command may run before the test kills it and fails: past
/// both of the server's waits.
const RUN_LIMIT: Duration = Duration::from_secs(150);

/// Wait on `shared` until `ready` holds or [`EVENT_LIMIT`] passes; whether
/// it held.
fn wait_for(shared: &Shared, ready: impl Fn(&HeldReads) -> bool) -> bool {
    let (lock, changed) = &**shared;
    let (state, _) = changed
        .wait_timeout_while(lock.lock().unwrap(), EVENT_LIMIT, |s| !ready(s))
        .unwrap();
    ready(&state)
}

/// Answer one request on `stream`: item-1's read is held until item-2's has
/// arrived and then answered 429 asking for an hour; item-2's read is held
/// until the command has reported item-1's failure; a write is counted.
fn answer(stream: TcpStream, shared: &Shared) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let path = parts
        .next()
        .unwrap_or_default()
        .split('?')
        .next()
        .unwrap_or_default()
        .to_string();
    let mut content_length = 0u64;
    loop {
        let mut h = String::new();
        reader.read_line(&mut h)?;
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse().unwrap_or(0);
            }
        }
    }
    std::io::copy(
        &mut reader.by_ref().take(content_length),
        &mut std::io::sink(),
    )?;
    let mut stream = reader.into_inner();
    let (lock, changed) = &**shared;
    let reply = match (method.as_str(), path.as_str()) {
        ("GET", "/metadata/item-1") => {
            lock.lock().unwrap().gets += 1;
            if !wait_for(shared, |s| s.second_read) {
                lock.lock().unwrap().first_answered_alone = true;
            }
            "HTTP/1.1 429 Too Many Requests\r\nretry-after: 3600\r\n\
             content-length: 0\r\nconnection: close\r\n\r\n"
                .to_string()
        }
        ("GET", "/metadata/item-2") => {
            {
                let mut state = lock.lock().unwrap();
                state.gets += 1;
                state.second_read = true;
            }
            changed.notify_all();
            if !wait_for(shared, |s| s.first_failed) {
                lock.lock().unwrap().second_answered_early = true;
            }
            let body = r#"{"metadata": {"identifier": "item-2", "title": "Old"}, "files": []}"#;
            format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
        }
        ("POST", _) => {
            lock.lock().unwrap().posts += 1;
            let body = r#"{"success": true, "task_id": 1}"#;
            format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
        }
        _ => "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string(),
    };
    stream.write_all(reply.as_bytes())?;
    stream.flush()
}

/// An item whose metadata read is in flight when another item stops the
/// batch is read, but its write is not sent.
///
/// A loopback server orders the events (wiremock can only delay an answer
/// by a fixed time): item-1's 429 goes out only once item-2's read has
/// arrived, so both reads are in flight together, and item-2's answer only
/// once the command has printed item-1's failure, which it does after the
/// batch has stopped.
#[test]
fn metadata_modify_sends_no_write_after_the_batch_stopped() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let host = listener.local_addr().unwrap().to_string();
    let shared: Shared = Arc::default();
    {
        let shared = Arc::clone(&shared);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                let shared = Arc::clone(&shared);
                std::thread::spawn(move || {
                    let _ = answer(stream, &shared);
                });
            }
        });
    }

    let dir = tempfile::tempdir().unwrap();
    let items = dir.path().join("items.txt");
    std::fs::write(&items, "item-1\nitem-2\n").unwrap();
    let cfg = write_config(dir.path(), &host);
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_ia-cli"))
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
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    // Read stderr as it comes, and tell the server once item-1's failure
    // is reported.
    let reader = {
        let lines = BufReader::new(child.stderr.take().unwrap());
        let shared = Arc::clone(&shared);
        std::thread::spawn(move || {
            let mut stderr = String::new();
            for line in lines.lines() {
                let Ok(line) = line else { break };
                if line.starts_with("error: item-1:") {
                    let (lock, changed) = &*shared;
                    lock.lock().unwrap().first_failed = true;
                    changed.notify_all();
                }
                stderr.push_str(&line);
                stderr.push('\n');
            }
            stderr
        })
    };
    let deadline = std::time::Instant::now() + RUN_LIMIT;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let stderr = reader.join().unwrap();
    let Some(status) = status else {
        panic!("the command ran past {RUN_LIMIT:?}; stderr: {stderr}");
    };

    assert!(!status.success(), "stderr: {stderr}");
    let state = shared.0.lock().unwrap();
    assert!(
        !state.first_answered_alone,
        "item-2's read was not sent while item-1's was in flight; stderr: {stderr}"
    );
    assert!(
        !state.second_answered_early,
        "item-1's failure was not reported while item-2's read was held; stderr: {stderr}"
    );
    assert_eq!(state.gets, 2, "both items were read; stderr: {stderr}");
    assert_eq!(state.posts, 0, "a write was sent; stderr: {stderr}");
}
