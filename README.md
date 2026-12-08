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
  One static binary, no runtime. Structured output (`--json`) on every data command.
</p>

---

**Alpha.** Interfaces may change between releases. Take care with writes; `upload`, `metadata modify` and `tasks submit` all accept `--dry-run`. The Python [`internetarchive`](https://github.com/jjjake/internetarchive) client remains maintained and is the stable option; [Why Rust?](docs/why-rust.md) explains what this does differently and what it trades away.

## Install

On macOS or Linux, paste this into Terminal and press Return, then open a new terminal window:

```sh
curl -fsSL https://raw.githubusercontent.com/internetarchivecanada/ia/main/install.sh | sh
```

On Windows, download `ia-x86_64-pc-windows-msvc.exe` from the [latest release](https://github.com/internetarchivecanada/ia/releases/latest) and rename it to `ia-cli.exe` (if File Explorer does not show the `.exe` ending, type only `ia-cli`). In PowerShell, go to the folder that holds it, for example `cd ~\Downloads`, and type `.\ia-cli.exe` wherever these docs write `ia-cli`.

Check it with `ia-cli --version`. Details, uninstall and manual install: [docs/install.md](docs/install.md).

## Log in

Run `ia-cli config login` once. Searching, reading metadata and downloading public items work without it; uploading, editing and the `tasks` commands need it.

## Try it

```sh
ia-cli download nasa                          # fetch an item
ia-cli search "collection:nasa" --json        # JSONL, one object per line
ia-cli metadata nasa --json | jq .metadata    # pipe into anything
ia-cli metadata my-item -m "title:New" --dry-run
```

`ia-cli --help` lists every command, and `ia-cli <command> --help` documents one in full, with examples.

## Docs

- [Usage reference](docs/usage.md): every command and flag
- [Bulk upload, step by step](docs/bulk-upload.md): a first upload of a folder of files from a spreadsheet
- [Install details](docs/install.md): what the installer changes, uninstall, manual install, build from source
- [Showcase](docs/showcase.md): a short tour of what this tool does that the Python one does not, or does better
- [Why Rust?](docs/why-rust.md): what a Rust rewrite changes and what it trades away
- [Design philosophy](docs/design-philosophy.md): the principles behind the tool's behaviour
- [How it's built](docs/ai-development.md): nearly all of the implementation is written by AI agents under human direction
- [Release notes](docs/releases/)

## Contributing

See [CONTRIBUTING.md](./CONTRIBUTING.md). If you're thinking of sending code, open an issue first.

## License

[AGPL-3.0](LICENSE)
