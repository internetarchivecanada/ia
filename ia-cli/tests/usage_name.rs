//! The program name in usage lines and man pages (#199).
//!
//! `ia-cli search`, `upload`, `tasks` and `metadata` have usage lines of their
//! own (their bare form and subcommand form take different arguments). In
//! `--help` they name the program as it was run, as clap's usage lines for
//! every other command do. In man pages they name the same program as every
//! other page, whatever the file name the binary was run as (the release
//! workflow runs it as `ia-x86_64-unknown-linux-musl`), and `--rename`
//! renames them with the rest. No network: help and man pages only.
#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

const OWN_USAGE: [&str; 4] = ["metadata", "search", "tasks", "upload"];

/// A link to the built binary named `name`, in `dir`.
fn linked_as(dir: &TempDir, name: &str) -> PathBuf {
    let link = dir.path().join(name);
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_ia-cli"), &link).unwrap();
    link
}

/// The SYNOPSIS lines of a man page: from the line after `.SH SYNOPSIS` to
/// the next section.
fn synopsis(page: &Path) -> Vec<String> {
    let text = fs::read_to_string(page).unwrap_or_else(|e| panic!("{}: {e}", page.display()));
    text.lines()
        .skip_while(|l| *l != ".SH SYNOPSIS")
        .skip(1)
        .take_while(|l| !l.starts_with(".SH"))
        .filter(|l| *l != ".br")
        // Clap sets a derived usage in bold and an overridden one plain.
        .map(|l| l.replace("\\fB", "").replace("\\fR", ""))
        .collect()
}

fn man_pages(bin: &Path, extra: &[&str]) -> TempDir {
    let out = TempDir::new().unwrap();
    let status = Command::new(bin)
        .args(["man", "--out-dir"])
        .arg(out.path())
        .args(extra)
        .status()
        .unwrap();
    assert!(status.success());
    out
}

#[test]
fn help_usage_names_the_program_as_run() {
    let dir = TempDir::new().unwrap();
    let ia = linked_as(&dir, "ia");
    for sub in OWN_USAGE {
        let out = Command::new(&ia).args([sub, "--help"]).output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let usage: Vec<&str> = stdout
            .lines()
            .skip_while(|l| !l.starts_with("Usage:"))
            .take_while(|l| !l.is_empty())
            .collect();
        assert!(!usage.is_empty(), "{sub}: no usage in {stdout}");
        for line in &usage {
            let line = line.trim_start_matches("Usage:").trim_start();
            assert!(
                line.starts_with(&format!("ia {sub} ")),
                "{sub}: {line:?} in {usage:?}"
            );
        }
    }
}

#[test]
fn man_pages_do_not_name_the_file_the_binary_was_run_as() {
    let dir = TempDir::new().unwrap();
    let artifact = linked_as(&dir, "ia-x86_64-unknown-linux-musl");
    let out = man_pages(&artifact, &[]);
    for sub in OWN_USAGE.iter().chain(&["download"]) {
        let lines = synopsis(&out.path().join(format!("ia-cli-{sub}.1")));
        assert!(!lines.is_empty(), "{sub}: no SYNOPSIS");
        for line in &lines {
            assert!(
                line.starts_with(&format!("ia\\-cli {sub} ")),
                "{sub}: {line:?}"
            );
        }
    }
}

#[test]
fn man_rename_renames_every_synopsis() {
    let dir = TempDir::new().unwrap();
    let artifact = linked_as(&dir, "ia-x86_64-unknown-linux-musl");
    let out = man_pages(&artifact, &["--rename", "ia"]);
    for sub in OWN_USAGE.iter().chain(&["download"]) {
        let lines = synopsis(&out.path().join(format!("ia-{sub}.1")));
        assert!(!lines.is_empty(), "{sub}: no SYNOPSIS");
        for line in &lines {
            assert!(line.starts_with(&format!("ia {sub} ")), "{sub}: {line:?}");
        }
    }
}
