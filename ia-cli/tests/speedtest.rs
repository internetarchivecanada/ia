//! `ia-cli speedtest` against a loopback server bound to 127.0.0.1 that answers
//! the IA-S3 bandwidth test requests. No request leaves the machine.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

use assert_cmd::Command;
use predicates::prelude::*;
use tempfile::NamedTempFile;

/// How the server answers every request.
#[derive(Clone, Copy)]
enum Mode {
    /// As the endpoint would: N bytes for a download, `{"bytes", "time"}`
    /// for an upload.
    Normal,
    /// 404 with no body.
    NotFound,
}

/// A blocking loopback server on its own thread. Returns its address and
/// the sizes requested (download `bytes=`, upload `Content-Length`).
fn serve(mode: Mode) -> (String, Arc<Mutex<Vec<u64>>>) {
    let (addr, sizes, _) = serve_logged(mode);
    (addr, sizes)
}

/// [`serve`], also returning what happened to each connection: a line when
/// it is accepted and another when its handling ends (milliseconds from the
/// server's start), with its request line and whether it was answered or
/// the error that ended it. A connection still being handled has only the
/// first line.
fn serve_logged(mode: Mode) -> (String, Arc<Mutex<Vec<u64>>>, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let sizes = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::new(Mutex::new(Vec::new()));
    let (sizes_c, log_c) = (sizes.clone(), log.clone());
    let start = std::time::Instant::now();
    std::thread::spawn(move || {
        for (n, stream) in listener.incoming().enumerate() {
            let ms = start.elapsed().as_millis();
            let stream = match stream {
                Ok(stream) => stream,
                Err(e) => {
                    log_c
                        .lock()
                        .unwrap()
                        .push(format!("#{n} accept failed at {ms} ms: {e}"));
                    return;
                }
            };
            log_c
                .lock()
                .unwrap()
                .push(format!("#{n} accepted at {ms} ms"));
            let (sizes, log) = (sizes_c.clone(), log_c.clone());
            std::thread::spawn(move || {
                let mut line = String::new();
                let ended = match handle(stream, mode, &sizes, &mut line) {
                    Ok(()) => "answered".to_string(),
                    Err(e) => format!("error: {e}"),
                };
                log.lock().unwrap().push(format!(
                    "#{n} {:?} ended at {} ms: {ended}",
                    line.trim_end(),
                    start.elapsed().as_millis()
                ));
            });
        }
    });
    (addr, sizes, log)
}

/// Answer one request on `stream`; its request line is left in `line`.
fn handle(
    stream: TcpStream,
    mode: Mode,
    sizes: &Mutex<Vec<u64>>,
    line: &mut String,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream);
    reader.read_line(line)?;
    let target = line
        .split_whitespace()
        .nth(1)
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
    let started = std::time::Instant::now();
    let mut body = reader.by_ref().take(content_length);
    let received = std::io::copy(&mut body, &mut std::io::sink())?;
    let mut stream = reader.into_inner();
    let is_up = target.ends_with("?bwtest=up");
    let asked: u64 = target
        .split_once("bytes=")
        .and_then(|(_, n)| n.parse().ok())
        .unwrap_or(0);
    sizes
        .lock()
        .unwrap()
        .push(if is_up { content_length } else { asked });
    match mode {
        Mode::NotFound => {
            stream.write_all(
                b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            )?;
        }
        Mode::Normal if is_up => {
            let body = format!(
                "{{\"bytes\": {received}, \"time\": {:.6}}}",
                started.elapsed().as_secs_f64()
            );
            write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )?;
        }
        Mode::Normal => {
            write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-length: {asked}\r\nconnection: close\r\n\r\n"
            )?;
            let chunk = vec![0u8; 256 * 1024];
            let mut left = asked;
            while left > 0 {
                let n = (chunk.len() as u64).min(left) as usize;
                stream.write_all(&chunk[..n])?;
                left -= n as u64;
            }
        }
    }
    stream.flush()
}

fn config_for(addr: &str) -> NamedTempFile {
    let f = NamedTempFile::new().unwrap();
    std::fs::write(
        f.path(),
        format!("[general]\nhost = {addr}\nsecure = false\n"),
    )
    .unwrap();
    f
}

fn ia(config: &NamedTempFile) -> Command {
    let mut cmd = assert_cmd::cargo_bin_cmd!("ia-cli");
    cmd.arg("--config-file")
        .arg(config.path())
        .env_remove("IA_ACCESS_KEY_ID")
        .env_remove("IA_SECRET_ACCESS_KEY");
    cmd
}

fn json_of(out: &[u8]) -> serde_json::Value {
    serde_json::from_slice(out)
        .unwrap_or_else(|e| panic!("not JSON ({e}): {}", String::from_utf8_lossy(out)))
}

#[test]
fn long_help_has_examples() {
    let cfg = config_for("127.0.0.1:1");
    ia(&cfg)
        .args(["speedtest", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Examples:"))
        .stdout(predicate::str::contains("--no-upload"))
        .stdout(predicate::str::contains("1 GB"));
}

#[test]
fn both_directions_off_is_a_usage_error() {
    let cfg = config_for("127.0.0.1:1");
    ia(&cfg)
        .args(["speedtest", "--no-download", "--no-upload"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("cannot be used with"));
}

#[test]
fn a_run_prints_both_rates() {
    let (addr, sizes) = serve(Mode::Normal);
    let cfg = config_for(&addr);
    let out = ia(&cfg).args(["speedtest", "-q"]).assert().success();
    let stdout = String::from_utf8_lossy(&out.get_output().stdout).to_string();
    eprintln!("{stdout}");
    assert!(stdout.contains(&format!("Server:    {addr}")), "{stdout}");
    let down = stdout.lines().find(|l| l.starts_with("Download:")).unwrap();
    let up = stdout.lines().find(|l| l.starts_with("Upload:")).unwrap();
    for line in [down, up] {
        assert!(line.contains("MB/s ("), "{line}");
        assert!(line.contains("Mbit/s)"), "{line}");
        assert!(line.ends_with("one connection"), "{line}");
    }
    let total: u64 = sizes.lock().unwrap().iter().sum();
    assert!(total <= 1_000_000_000, "requested {total}");
}

#[test]
fn json_has_both_directions_and_the_totals() {
    let (addr, sizes, log) = serve_logged(Mode::Normal);
    let cfg = config_for(&addr);
    let out = ia(&cfg).args(["speedtest", "--json"]).assert().success();
    let v = json_of(&out.get_output().stdout);
    assert_eq!(v["host"], addr);
    assert_eq!(v["connections"], 1);
    assert_eq!(v["interrupted"], false);
    let total = v["total_bytes"].as_u64().unwrap();
    assert!(total <= 1_000_000_000);
    let seen = sizes.lock().unwrap().clone();
    assert_eq!(
        total,
        seen.iter().sum::<u64>(),
        "the server saw the sizes {seen:?}; its connections: {:#?}; the report: {v}",
        log.lock().unwrap()
    );
    for d in ["download", "upload"] {
        let dir = &v[d];
        assert!(dir["bytes_per_second"].as_f64().unwrap() > 0.0, "{dir}");
        assert!(dir["bytes"].as_u64().unwrap() > 0, "{dir}");
        assert!(dir["seconds"].is_number(), "{dir}");
        assert_eq!(dir["cut_off"], false);
        assert!(dir.get("error").is_none(), "{dir}");
        let requests = dir["requests"].as_array().unwrap();
        assert_eq!(requests[0]["requested"], 250_000);
        assert_eq!(requests[0]["outcome"], "ok");
    }
    assert!(v["upload"]["server_bytes"].is_u64());
    assert!(v["upload"]["requests"][0]["server_seconds"].is_number());
}

#[test]
fn json_with_one_direction_leaves_the_other_out() {
    let (addr, _) = serve(Mode::Normal);
    let cfg = config_for(&addr);
    let out = ia(&cfg)
        .args(["speedtest", "--json", "--no-upload"])
        .assert()
        .success();
    let v = json_of(&out.get_output().stdout);
    assert!(v["download"].is_object());
    assert!(v.get("upload").is_none(), "{v}");
}

#[test]
fn a_failed_direction_exits_1_and_reports_its_error() {
    let (addr, sizes) = serve(Mode::NotFound);
    let cfg = config_for(&addr);
    let out = ia(&cfg).args(["speedtest", "--json"]).assert().code(1);
    let v = json_of(&out.get_output().stdout);
    for d in ["download", "upload"] {
        assert_eq!(v[d]["error"]["code"], "http_error", "{v}");
        assert!(v[d].get("bytes_per_second").is_none(), "{v}");
    }
    let stderr = String::from_utf8_lossy(&out.get_output().stderr).to_string();
    let first = stderr.lines().next().unwrap_or_default();
    let err: serde_json::Value = serde_json::from_str(first).unwrap();
    assert_eq!(err["error"]["code"], "http_error");
    // A 404 is not retried: one request per direction.
    assert_eq!(sizes.lock().unwrap().len(), 2);
}

#[test]
fn a_failed_direction_is_shown_in_the_human_output() {
    let (addr, _) = serve(Mode::NotFound);
    let cfg = config_for(&addr);
    ia(&cfg)
        .args(["speedtest", "--no-upload"])
        .assert()
        .code(1)
        .stdout(predicate::str::contains(
            "Download:  failed: HTTP error 404",
        ));
}

#[test]
fn no_progress_is_drawn_when_stderr_is_not_a_terminal() {
    let (addr, _) = serve(Mode::Normal);
    let cfg = config_for(&addr);
    let out = ia(&cfg)
        .args(["speedtest", "--no-upload"])
        .assert()
        .success();
    let stderr = String::from_utf8_lossy(&out.get_output().stderr).to_string();
    assert!(stderr.is_empty(), "{stderr:?}");
    let stdout = String::from_utf8_lossy(&out.get_output().stdout).to_string();
    assert!(!stdout.contains('\u{1b}'), "{stdout:?}");
    assert!(stdout.starts_with("Server:"), "{stdout:?}");
}
