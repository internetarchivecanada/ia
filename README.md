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

## Quick start

```sh
ia download nasa                            # fetch an item
ia search "collection:nasa" --json          # JSONL, one object per line
ia metadata nasa --json | jq .metadata      # pipe into anything
ia metadata my-item -m "title:New" --dry-run
```

The binary installs as `ia-cli`. These examples use `ia`; see [Install](#install) to alias it.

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

Run the same command again to update to the latest release.

What [`install.sh`](install.sh) does:

- Downloads the release binary for this computer (Apple Silicon Mac, Intel Mac, or Linux x86_64) and the release's `SHA256SUMS` from GitHub, and stops without installing anything if the checksum does not match.
- Installs it as `~/bin/ia-cli`, replacing any earlier copy only after the new one has run.
- If `~/bin` is not already on `PATH`, adds one line ending in `# added by the ia-cli installer` to each file a new terminal reads, for zsh, bash and fish alike, whichever you use (as `pipx ensurepath` does):
  - zsh, when installed: `~/.zprofile` and `~/.zshrc`
  - bash: `~/.bashrc`, and `~/.bash_profile` if it exists, else `~/.bash_login` if it exists, else `~/.profile`
  - fish, when installed: `~/.config/fish/conf.d/ia-cli.fish`

  Each line is added once and checks `PATH` first, so a file read twice does not add `~/bin` twice. Existing lines are not changed or reordered.

  An exported `ZDOTDIR` puts the zsh files there instead, and `XDG_CONFIG_HOME` moves the fish folder. A `ZDOTDIR` set in `~/.zshenv` without `export` is not seen by the installer, which then uses `~/.zprofile` and `~/.zshrc`.
- Prints what it installed and which files it changed. Open a new terminal window afterwards.

It does not use `sudo` and writes nothing outside your home folder. `IA_INSTALL_DIR=/some/folder` installs elsewhere and `IA_VERSION=v0.27.0` installs a specific release, for example `curl -fsSL https://raw.githubusercontent.com/internetarchivecanada/ia/main/install.sh | IA_VERSION=v0.27.0 sh`.

To uninstall, delete `~/bin/ia-cli`, each line ending in `# added by the ia-cli installer` from the files listed above (the zsh files are in `$ZDOTDIR` if you set it), and `~/.config/fish/conf.d/ia-cli.fish` (`$XDG_CONFIG_HOME/fish/conf.d/ia-cli.fish` if you set it) if it exists.

On Windows, or to install by hand, download a prebuilt binary from [Releases](https://github.com/internetarchivecanada/ia/releases). What changed in each release, including anything that breaks a script, is in [`docs/releases/`](docs/releases/).

| Platform | Asset |
|----------|-------|
| Linux (x86_64) | `ia-x86_64-unknown-linux-musl` |
| macOS (Apple Silicon), macOS 11 or later | `ia-aarch64-apple-darwin` |
| macOS (Intel), macOS 10.14 or later | `ia-x86_64-apple-darwin` |
| Windows (x86_64) | `ia-x86_64-pc-windows-msvc.exe` |

<details>
<summary>Install by hand on macOS or Linux</summary>

```sh
# Example: Linux
curl -LO https://github.com/internetarchivecanada/ia/releases/latest/download/ia-x86_64-unknown-linux-musl
curl -LO https://github.com/internetarchivecanada/ia/releases/latest/download/SHA256SUMS
sha256sum --ignore-missing -c SHA256SUMS &&
chmod +x ia-x86_64-unknown-linux-musl &&
sudo mv ia-x86_64-unknown-linux-musl /usr/local/bin/ia-cli
```

On macOS, `uname -m` prints `arm64` on Apple Silicon and `x86_64` on Intel, which picks the asset. The install runs only if the checksum matches:

```sh
case "$(uname -m)" in
  arm64)  asset=ia-aarch64-apple-darwin ;;
  x86_64) asset=ia-x86_64-apple-darwin ;;
  *)      echo "no macOS binary for $(uname -m)"; asset= ;;
esac
[ -n "$asset" ] &&
curl -L -o "$asset" "https://github.com/internetarchivecanada/ia/releases/latest/download/$asset" &&
curl -L -o SHA256SUMS https://github.com/internetarchivecanada/ia/releases/latest/download/SHA256SUMS &&
grep " $asset\$" SHA256SUMS | shasum -a 256 -c &&
chmod +x "$asset" &&
sudo mkdir -p /usr/local/bin &&
sudo mv "$asset" /usr/local/bin/ia-cli
```

</details>

Every release ships `SHA256SUMS` and a build provenance attestation. `gh attestation verify ia-x86_64-unknown-linux-musl --repo internetarchivecanada/ia` confirms the asset was built by this repository's release workflow.

The binary is `ia-cli`, not `ia`, because the Python [`internetarchive`](https://github.com/jjjake/internetarchive) client already provides `ia`. Examples in these docs use `ia`; alias it with `alias ia=ia-cli`, and `ia-cli completions zsh --rename ia` generates matching completions. `ia-cli` may shorten to `ia` later, but that isn't promised.

The Python client remains maintained and is the stable option; [Why Rust?](docs/why-rust.md) explains what this does differently and what it trades away.

<details>
<summary>Build from source</summary>

Requires [Rust](https://www.rust-lang.org/tools/install) 1.89+.

```sh
git clone https://github.com/internetarchivecanada/ia.git
cd ia
cargo install --path ia-cli
```

</details>

## Contributing

See [CONTRIBUTING.md](./CONTRIBUTING.md). If you're thinking of sending code, open an issue first.

## License

[AGPL-3.0](LICENSE)
