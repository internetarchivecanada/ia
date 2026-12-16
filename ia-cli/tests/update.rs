use assert_cmd::Command;
use predicates::prelude::*;

fn ia() -> Command {
    assert_cmd::cargo_bin_cmd!("ia-cli")
}

// --- install: below-minimum version floor ---

#[test]
fn install_below_minimum_shows_error() {
    ia().args(["update", "install", "0.1.0"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "below minimum installable version",
        ));
}

#[test]
fn install_below_minimum_json_output() {
    ia().args(["update", "install", "0.1.0", "--json"])
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("update_below_minimum")
                .and(predicate::str::contains("0.1.0"))
                .and(predicate::str::contains(
                    ia_core::update::MIN_INSTALLABLE_VERSION,
                )),
        );
}

#[test]
fn install_below_minimum_no_installing_message() {
    // The "Installing..." progress message should NOT appear when the
    // version is rejected by the floor check.
    ia().args(["update", "install", "0.1.0"])
        .assert()
        .failure()
        .stdout(predicate::str::contains("Installing").not());
}

// --- parent --json propagation ---

#[test]
fn parent_json_flag_propagates_to_install() {
    // `ia-cli update --json install 0.1.0` should produce JSON error on stderr,
    // same as `ia-cli update install 0.1.0 --json`.
    ia().args(["update", "--json", "install", "0.1.0"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("update_below_minimum"));
}

// --- help text ---

#[test]
fn update_list_help() {
    ia().args(["update", "list", "--help"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("List available versions")
                .and(predicate::str::contains("--all"))
                .and(predicate::str::contains("--json")),
        );
}

#[test]
fn update_install_help() {
    ia().args(["update", "install", "--help"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("Install a specific version")
                .and(predicate::str::contains("--json")),
        );
}

// --- install: version argument required ---

#[test]
fn install_requires_version_argument() {
    ia().args(["update", "install"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("<VERSION>").or(predicate::str::contains("required")));
}

// --- an install folder the user cannot write to (#202) ---
//
// The binary is copied into a temporary folder whose write permission is
// removed. Every proxy variable points at a loopback listener that counts
// connections and answers none, so a request meant for GitHub never leaves
// the machine, and "no request" is checked as "no connection". Skipped when
// run as root, for whom no folder is unwritable.

#[cfg(unix)]
mod unwritable {
    use std::fs;
    use std::io::Read;
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use tempfile::TempDir;

    fn running_as_root() -> bool {
        // SAFETY: geteuid(2) has no preconditions.
        unsafe { libc::geteuid() == 0 }
    }

    /// A folder holding a copy of the binary, made read-only; write access
    /// is given back on drop so the folder can be removed.
    struct ReadOnlyInstall {
        _root: TempDir,
        dir: PathBuf,
        exe: PathBuf,
    }

    impl ReadOnlyInstall {
        fn new() -> Self {
            let root = TempDir::new().unwrap();
            let dir = root.path().join("bin");
            fs::create_dir(&dir).unwrap();
            let exe = dir.join("ia-cli");
            fs::copy(env!("CARGO_BIN_EXE_ia-cli"), &exe).unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
            // The path the error names: the real folder.
            let dir = fs::canonicalize(&dir).unwrap();
            let exe = dir.join("ia-cli");
            Self {
                _root: root,
                dir,
                exe,
            }
        }
    }

    impl Drop for ReadOnlyInstall {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o755));
        }
    }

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

    /// Runs `cmd` to completion. The binary was just copied, and on Linux a
    /// child forked meanwhile by another test thread can still hold the
    /// copy's write descriptor for a moment, so exec fails with ETXTBSY
    /// ("Text file busy"); that one error is retried briefly.
    fn output_of(cmd: &mut std::process::Command) -> std::process::Output {
        let mut tries = 0;
        loop {
            match cmd.output() {
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 50 => {
                    tries += 1;
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                other => return other.unwrap(),
            }
        }
    }

    /// Runs `exe args` with the proxy variables set; returns the output and
    /// the connections the proxy received.
    fn run(exe: &Path, args: &[&str]) -> (std::process::Output, usize) {
        let (proxy, count) = counting_proxy();
        let mut cmd = std::process::Command::new(exe);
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
        cmd.env_remove("NO_PROXY").env_remove("no_proxy").args(args);
        let out = output_of(&mut cmd);
        (out, count.load(Ordering::SeqCst))
    }

    fn assert_refused(exe: &Path, dir: &Path, args: &[&str]) {
        let (out, connections) = run(exe, args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {stderr}");
        assert!(
            stderr.contains(&format!("no permission to write in {}", dir.display())),
            "{args:?}: the folder is not named: {stderr}"
        );
        assert!(stderr.contains("sudo"), "{args:?}: {stderr}");
        assert_eq!(
            connections, 0,
            "{args:?}: a request was attempted: {stderr}"
        );
    }

    #[test]
    fn update_in_an_unwritable_folder_is_refused_before_any_request() {
        if running_as_root() {
            return;
        }
        let install = ReadOnlyInstall::new();
        assert_refused(&install.exe, &install.dir, &["update"]);
        assert_refused(&install.exe, &install.dir, &["update", "install", "0.30.0"]);
    }

    #[test]
    fn unwritable_folder_refusal_is_the_json_error_under_json() {
        if running_as_root() {
            return;
        }
        let install = ReadOnlyInstall::new();
        for args in [
            &["update", "--json"][..],
            &["update", "install", "0.30.0", "--json"][..],
        ] {
            let (out, connections) = run(&install.exe, args);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.code(), Some(1), "{args:?}: {stderr}");
            let line = stderr
                .lines()
                .find(|l| l.starts_with('{'))
                .unwrap_or_default();
            let v: serde_json::Value = serde_json::from_str(line)
                .unwrap_or_else(|_| panic!("{args:?}: no JSON error: {stderr}"));
            assert_eq!(v["error"]["code"], "update_not_writable", "{stderr}");
            assert_eq!(v["error"]["dir"], install.dir.display().to_string());
            assert_eq!(v["error"]["path"], install.exe.display().to_string());
            assert_eq!(connections, 0, "{args:?}");
        }
    }

    /// Started through a symlink in a writable folder, the update works on
    /// the file the link points to: the folder named is the real one.
    #[test]
    fn a_symlinked_binary_is_checked_in_the_real_folder() {
        if running_as_root() {
            return;
        }
        let install = ReadOnlyInstall::new();
        let links = TempDir::new().unwrap();
        let link = links.path().join("ia");
        std::os::unix::fs::symlink(&install.exe, &link).unwrap();
        assert_refused(&link, &install.dir, &["update"]);
    }

    /// `s` quoted for a POSIX shell: as is when every character is safe,
    /// otherwise in single quotes with each `'` written `'\''`.
    fn sh_quote(s: &str) -> String {
        let safe = |c: char| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c);
        if !s.is_empty() && s.chars().all(safe) {
            s.to_string()
        } else {
            format!("'{}'", s.replace('\'', "'\\''"))
        }
    }

    /// The program named as run goes into the advice quoted for a shell, so
    /// both commands paste as given: a space, a `'` and parentheses.
    #[test]
    fn the_advice_quotes_the_program_for_a_shell() {
        if running_as_root() {
            return;
        }
        let install = ReadOnlyInstall::new();
        for folder in ["my links", "it's", "copy(1)"] {
            let links = TempDir::new().unwrap();
            let dir = links.path().join(folder);
            fs::create_dir(&dir).unwrap();
            let link = dir.join("ia");
            std::os::unix::fs::symlink(&install.exe, &link).unwrap();
            let quoted = sh_quote(&link.display().to_string());
            assert!(quoted.starts_with('\''), "{folder}: test quoting {quoted}");

            let (out, _) = run(&link, &["update"]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains(&format!("(sudo {quoted} update)")),
                "{folder}: {stderr}"
            );
            assert!(
                stderr.contains(&format!(
                    "To look for a newer version without write access, run: {quoted} update --check"
                )),
                "{folder}: {stderr}"
            );
        }
    }

    /// Under `--json` the advice is one line, but a newline inside the
    /// program's path stays in the quoted command, as in the text output.
    #[test]
    fn the_json_advice_keeps_a_newline_inside_the_quoted_program() {
        if running_as_root() {
            return;
        }
        let install = ReadOnlyInstall::new();
        let links = TempDir::new().unwrap();
        let dir = links.path().join("two\nlines");
        fs::create_dir(&dir).unwrap();
        let link = dir.join("ia");
        std::os::unix::fs::symlink(&install.exe, &link).unwrap();
        let quoted = sh_quote(&link.display().to_string());

        let (out, _) = run(&link, &["update", "--json"]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let line = stderr
            .lines()
            .find(|l| l.starts_with('{'))
            .unwrap_or_default();
        let v: serde_json::Value = serde_json::from_str(line).unwrap();
        let message = v["error"]["message"].as_str().unwrap_or_default();
        assert!(
            message.contains(&format!("(sudo {quoted} update)")),
            "{message:?}"
        );
        assert!(
            message.contains(&format!("run: {quoted} update --check")),
            "{message:?}"
        );
    }

    /// A program name that would not paste as a command (empty, or
    /// starting with `-`, which sudo reads as an option) is replaced by the
    /// path the binary was run from; one starting with `=` (expanded by
    /// zsh) is quoted.
    #[test]
    fn the_advice_names_a_program_that_pastes_safely() {
        use std::os::unix::process::CommandExt;
        if running_as_root() {
            return;
        }
        let install = ReadOnlyInstall::new();
        let exe = sh_quote(&install.exe.display().to_string());
        for (arg0, expected) in [
            ("-ia", exe.clone()),
            ("", exe.clone()),
            ("=ia", "'=ia'".to_string()),
        ] {
            let mut cmd = std::process::Command::new(&install.exe);
            cmd.arg0(arg0)
                .args(["update"])
                .env("HTTPS_PROXY", "http://127.0.0.1:1")
                .env("https_proxy", "http://127.0.0.1:1")
                .env_remove("NO_PROXY")
                .env_remove("no_proxy");
            let out = output_of(&mut cmd);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains(&format!("(sudo {expected} update)")),
                "arg0 {arg0:?}: {stderr}"
            );
        }
    }

    /// `--check` needs no write access: it asks GitHub (here, the proxy)
    /// and does not mention the folder.
    #[test]
    fn check_in_an_unwritable_folder_still_asks() {
        if running_as_root() {
            return;
        }
        let install = ReadOnlyInstall::new();
        let (out, connections) = run(&install.exe, &["update", "--check"]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(connections > 0, "--check made no request: {stderr}");
        assert!(!stderr.contains("no permission to write"), "{stderr}");
    }
}
