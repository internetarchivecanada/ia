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
  One static binary, with <code>--json</code> output on every data command.
</p>

---

**Alpha:** interfaces may change between releases. Take care with writes; most take `--dry-run` to preview them. The Python [`internetarchive`](https://github.com/jjjake/internetarchive) client is the stable option.

## Install

On macOS or Linux, run this in Terminal, then open a new terminal window:

```sh
curl -fsSL https://raw.githubusercontent.com/internetarchivecanada/ia/main/install.sh | sh
```

On Windows, see [Windows](docs/install.md#windows). Check it with `ia-cli --version`; details are in [docs/install.md](docs/install.md).

## Log in

Log in with your archive.org account:

```sh
ia-cli config login
```

## Try it

```sh
ia-cli download nasa                          # fetch an item
ia-cli search "collection:nasa" --json        # JSONL, one object per line
ia-cli metadata nasa --json | jq .metadata    # pipe into anything
ia-cli metadata my-item -m "title:New" --dry-run
```

`ia-cli --help` lists every command; `ia-cli <command> --help` documents one, with examples.

## Docs

- [Usage reference](docs/usage.md): every command and flag
- [Bulk upload, step by step](docs/bulk-upload.md): uploading a folder from a spreadsheet
- [Install details](docs/install.md): installer, uninstall, manual install
- [Showcase](docs/showcase.md): highlights
- [Why Rust?](docs/why-rust.md): differences from the Python client
- [Design philosophy](docs/design-philosophy.md): principles behind the behaviour
- [How it's built](docs/ai-development.md): mostly by AI agents
- [Release notes](docs/releases/)

## Contributing

See [CONTRIBUTING.md](./CONTRIBUTING.md). If you're thinking of sending code, open an issue first.

## License

[AGPL-3.0](LICENSE)
