<pre align="center">
  ██████╗  █████╗
  ╚══██║ ██╔══██╗
    ██║ ███████║
    ██║ ██╔══██║
  ██████║ ██║  ██║
  ╚═════╝ ╚═╝  ╚═╝
  Internet Archive CLI
</pre>

<p align="center">
  <a href="https://github.com/internetarchivecanada/ia/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/internetarchivecanada/ia/ci.yml?branch=main&label=CI" alt="CI status"></a>
  <a href="https://github.com/internetarchivecanada/ia/releases/latest"><img src="https://img.shields.io/github/v/release/internetarchivecanada/ia" alt="Release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-AGPL--3.0-blue" alt="License"></a>
  <img src="https://img.shields.io/badge/status-alpha-orange" alt="Alpha status">
</p>

<p align="center">
  A fast, concurrent command-line tool for the <a href="https://archive.org">Internet Archive</a>, written in Rust.<br>
  One static binary, no runtime. Structured output on every command.
</p>

<p align="center">
  <a href="docs/usage.md">Usage</a> · <a href="docs/showcase.md">Showcase</a> · <a href="docs/why-rust.md">Why Rust?</a> · <a href="docs/design-philosophy.md">Design philosophy</a> · <a href="docs/ai-development.md">How it's built</a>
</p>

---

**Alpha.** Interfaces may change between releases. Take care with writes; `upload`, `metadata modify` and `tasks submit` all accept `--dry-run`.

Nearly all of the implementation is written by AI agents under human direction.

> [!IMPORTANT]
> **The installed program is `ia-cli`, not `ia`.** Type `ia-cli` to run it. The examples in these docs write `ia`, which works only after `alias ia=ia-cli`. The Python [`internetarchive`](https://github.com/jjjake/internetarchive) tool also installs a program called `ia`, so if you have it, `ia` runs the Python tool, not this one.

New to the command line and here to upload a batch of files? Start with [Bulk upload, step by step](docs/bulk-upload.md).

## Quick start

```sh
ia download nasa                            # fetch an item
ia search "collection:nasa" --json          # JSONL, one object per line
ia metadata nasa --json | jq .metadata      # pipe into anything
ia metadata my-item -m "title:New" --dry-run
```

`ia --help` lists every command. `ia <command> --help` documents that command in full, with examples. That is the reference, and it ships with the binary.

## Commands

| Command | What it does |
|---|---|
| `download` | Concurrent downloads that resume a partial file from where it stopped, at most 6 connections to any one datanode across all `ia` processes, a large file split into parallel `Range` requests when the run downloads that one file, md5 verification by default, glob/format filters, multi-disk pool, ZIP-member extraction, TUI dashboard |
| `upload` | Single file or batch from a spreadsheet; files over 100 MiB as multipart uploads and the rest as single PUTs by default (`--multipart=SIZE` moves the cutoff, `--multipart` sends every file as multipart, `--no-multipart` none), a multipart file resumed on a rerun from the parts already on IA, every part checked by md5 at completion; a joblog skips files already done |
| `metadata` | Read and write, compound `+` operations in one request, bulk import/export, schema lookup and audit |
| `search` | Three backends: scrape (cursor), advanced (paged), full-text (scroll) |
| `list` | File listings with column selection, filters, and download URLs |
| `verify` | Confirm local files exist remotely with matching checksums (MD5/SHA-1/CRC32) |
| `tasks` | List, submit, rerun and monitor catalog tasks; logs and rate limits |
| `collection` | Create collection items with metadata and cover images, one at a time or many from a CSV or JSONL file |
| `account` | Look up, lock and unlock archive.org accounts (admin-only) |
| `config` | Login, credential checks, cookie and auth-header export |
| `status` | Summarize a joblog: what succeeded, what failed |
| `speedtest` | Measure download and upload speed to IA's S3 endpoint from this machine, at most 1 GB per run |
| `update` | Check for, list, and install releases |

## For scripts and agents

`--json` works on every command. Output is JSONL, one object per line, with errors as structured JSON on stderr. Exit codes are meaningful.

`--dry-run` previews any write. `--joblog <file>` records each operation, and re-running the same command skips what the log records as done. `-j N` sets the concurrency (default 8; `ia metadata export` adapts to the server when it is omitted).

Flags and their behavior are documented in `--help` at every level, so there is no need to read these docs to drive the tool.

## Install

On macOS or Linux, paste this into Terminal and press Return:

```sh
curl -fsSL https://raw.githubusercontent.com/internetarchivecanada/ia/main/install.sh | sh
```

Then open a new terminal window. Run the same command again to update to the latest release.

On Windows, download `ia-x86_64-pc-windows-msvc.exe` from the [latest release](https://github.com/internetarchivecanada/ia/releases/latest), rename it to `ia-cli.exe`, put it in the folder you will work in, and run it from PowerShell in that folder as `.\ia-cli.exe`.

Check that it works:

```sh
ia-cli --version
```

What the script changes on your computer (which shell files, `ZDOTDIR`, `IA_INSTALL_DIR`, `IA_VERSION`), how to uninstall, install by hand, check a release's attestation, or build from source: [docs/install.md](docs/install.md).

The Python client remains maintained and is the stable option; [Why Rust?](docs/why-rust.md) explains what this does differently and what it trades away.

## Contributing

See [CONTRIBUTING.md](./CONTRIBUTING.md). If you're thinking of sending code, open an issue first.

## License

[AGPL-3.0](LICENSE)
