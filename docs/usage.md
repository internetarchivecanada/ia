# Usage

For a quick tour of highlights, see the [Showcase](./showcase.md).

## Quick start

```sh
# Download all files from an item
ia-cli download nasa

# Search for items in a collection
ia-cli search "collection:nasa AND mediatype:texts"

# List files in an item
ia-cli list nasa

# View metadata for an item
ia-cli metadata nasa
```

## Commands

### `ia-cli download`

Download files from one or more Internet Archive items.

```sh
ia-cli download [IDENTIFIER] [FILES]... [OPTIONS]
```

#### Flags

| Flag | Description |
|------|-------------|
| `[IDENTIFIER]` | Item identifier to download. Omit it in batch mode (`--search`, `--itemlist`, or identifiers piped on stdin) |
| `[FILES]...` | Specific files to download. In batch mode, applied to every item; `{identifier}` is substituted per item |
| `--itemlist <PATH>` | File containing identifiers (one per line) |
| `-s, --search <QUERY>` | Download items matching a search query |
| `--search-parameter <K=V>` | Extra search parameters (repeatable, used with `--search`) |
| `-g, --glob <PATTERN>` | Filter files by glob pattern (pipe-separated: `"*.mp4\|*.webm"`) |
| `-e, --exclude <PATTERN>` | Exclude files matching pattern |
| `-f, --format <FORMAT>` | Filter by file format (repeatable) |
| `--source <TYPE>` | Filter by source type: `original`, `derivative`, `metadata` |
| `--exclude-source <TYPE>` | Exclude by source type |
| `--destdir <PATH>` | Destination directory (repeatable for disk pool, default: `.`) |
| `--no-directories` | Don't create item subdirectory |
| `-C, --checksum` | Skip a local file only when its md5 matches the item metadata, instead of when its size and mtime match; reads every local file, so it is slower. Does not affect verification of downloads |
| `--no-verify` | Don't check the md5 of downloaded files; a download is accepted on its size alone (see "Verification") |
| `-R, --retries <N>` | Max retries per file, or per stream of a file fetched over parallel ranges, and the number of stalls allowed (default: 5; see "Retries") |
| `--min-speed <RATE>` | Abandon and resume a stream averaging below RATE over the last 60 s, after a 30 s grace (default: `10K`; `0` disables) |
| `--no-timestamps` | Don't set file modification times |
| `--dry-run` | Show what would be downloaded without downloading; writes nothing to `--joblog` |
| `--count-views` | Increment archive.org's public view counter (off by default) |
| `--zip-list <ZIPFILE>` | List files inside a ZIP archive (e.g., `"item_jp2.zip"`) |
| `--zip-member <ZIPFILE/MEMBER>` | Download a single file from inside a ZIP archive |
| `--zip-convert <EXT>` | Convert format when downloading a zip member (e.g., `jpg` for JP2 → JPEG; requires `--zip-member`) |
| `--dashboard` | Full-screen dashboard mode |
| `--json` | Output results as JSONL (one object per line) |

#### After an interruption

Killing `ia-cli download`, or losing the connection, leaves each unfinished file as `<name>.part`. The rerun continues from the bytes already on disk with a `Range` request; nothing is fetched twice. The finished file is renamed into place only when its size matches the item's metadata, and its md5 too when the metadata has one, unless `--no-verify` is given. `--joblog` adds a second layer on top: an item whose files a previous run all finished is skipped without a request (an item with any failed file is entered again in full, and its finished files are then skipped by the local size and mtime check). A file found on disk and skipped is recorded as `skipped` with `"bytes":0`, which counts as finished. `--dry-run` reads the joblog, so it shows what the real run would skip, but writes nothing to it. Up to 0.32.0, `--dry-run` wrote a `skipped` entry without `bytes` for every file it would download, and the real run that followed with the same joblog downloaded nothing; such an entry no longer counts as finished, so the real run downloads the file, or skips it by the local check when it is already on disk (one metadata request for the item, no download), and records it. A `.part` that is a symlink is removed and that file starts over; nothing is ever written through a link. A file of 256 MiB or more fetched over parallel ranges also leaves `<name>.part.json`, which records which parts of the `.part` are on disk, and the rerun fetches only the rest (see "Connections"). The sections below give the rules in detail.

#### Retries

A file whose attempt fails with a retryable error (a dropped connection, a `429`, a `5xx`, a size mismatch that left a resumable `.part`, a checksum mismatch) is tried again up to `--retries` times (default 5), waiting between attempts on the standard schedule, or what the failed response's `Retry-After` header says (see "Retry waits"). A `429` spends the same `--retries` and waits under the 429 rule (see "Rate limiting (429)"): never under 1 s, and without a `Retry-After`, or with `Retry-After: 0`, 1 s plus the standard schedule's draw. The same holds for each stream of a file split into byte ranges. A `429` whose `Retry-After` is over 10 minutes is not waited, whatever is left of `--retries`: that file fails at once with `rate limited (retry after Ns)`, keeping its `.part` (and `.part.json`) for the next run, and the whole run stops (see "Rate limiting (429)"). A file whose `--retries` run out on `429` answers fails like any other: with the last answer (`HTTP error 429: …`), or for a stream, `download of <name> failed on bytes A-B after N attempts: …`. In `--json` output a failed file's error code is `download_failed`, with the message as above. Zip listings and members (`--zip-list`, `--zip-member`, and the `ia-cli ai` page images) are sent again the same way after a `429`, a `5xx`, a dropped connection or a body that ends early, up to `--retries` times (5 times for `ia-cli ai`, which has no `--retries`).

```bash
# Ride out a flaky link: 20 retries per file
ia-cli download nasa --retries 20
```

#### Partial files and the size check

Each file streams to `<name>.part` and is renamed into place only when the number of bytes received equals the `size` in the item's metadata. Otherwise the file is reported as failed with a message of the form `download size mismatch for <name>: expected N bytes, received M bytes` (in `--json` output the error code is `download_failed` and this text is the message). When the body came up short, the `.part` file is kept and the next attempt, whether the built-in retry or a rerun of the command, sends a `Range` request and resumes from the bytes already on disk. When the body ran long, the `.part` file is longer than the file and cannot be resumed, so it is deleted and the file fails permanently with `server reports N bytes for <name> but item metadata says M bytes`. A body more than 10% (at least 1 KB) over the metadata size is abandoned mid-stream instead, with `download too large` and its `.part` deleted.

If the server answers a `Range` request with a `Content-Range` total that differs from the metadata size, nothing from that response is written and the file fails with `server reports N bytes for <name> but item metadata says M bytes`. Retrying cannot fix that, so the command moves on to the next file.

A `206` to a `Range: bytes=N-` request whose `Content-Range` does not start at byte N, or that has none, is an answer for another range: nothing from it is written, the `.part` file keeps the bytes it had, and the attempt fails with `download resume failed for <name>: the server answered 206 with Content-Range <value> to a request for bytes N-`, which is retried like any failed attempt.

If the server answers a `Range` request with `416 Range Not Satisfiable`, the `.part` file is already as long as the server's copy of the file or longer, and resuming it can never succeed. The 416's `Content-Range: bytes */N` gives the server's length. When that differs from the metadata size, the file fails with the same `server reports N bytes ... but item metadata says M bytes` message and the `.part` file is left alone. When the two agree and the `.part` file is exactly that long, it already holds the whole file: nothing more is downloaded, the md5 of the `.part` file is compared (unless `--no-verify`), and the `.part` file is renamed into place. When the two agree but the `.part` file is longer, it is deleted and the file is reported as `download resume failed for <name>: the server answered 416 to a resume from byte M of its N-byte copy; the .part file is longer than the file, so the .part file was removed` (in `--json` output the error code is `download_failed` and this text is the message), which is retried from the beginning.

Files with no `size` in metadata, or a `size` that cannot be read as a whole number of bytes, are not checked, nor is `<identifier>_files.xml`, which records its own size before it is final. The one exception is a 416 on a resume: with no metadata size to compare against, the server's length is taken as the file's, so the `.part` file is removed and the download restarts, even when the `.part` file is already that long; the message then says the item metadata has no size that can confirm it.

#### Names that differ only in case

An item can hold files whose names differ only in letter case, such as `Photo.txt` and `photo.txt`. On a case-insensitive filesystem (the default on macOS and Windows) both names are the same file, so downloading both would replace one with the other. Of the files selected for a download, the first in the item's order is downloaded; each later file whose name, including its directories, is the same apart from case is not requested and is reported as failed with `photo.txt not downloaded: its name differs from Photo.txt only in letter case, so both would be written to the same path on a case-insensitive filesystem` (when one item is downloaded with `--json`, that file's line has the error code `download_failed` and this text as the message; when several items are downloaded, the item's line counts it in `files_failed` and the text is in the `--joblog`). It counts as a failure in the summary and the job log, and the command exits with status 1. With `--dry-run` a refused file is likewise reported as failed and the command exits with status 1. The names are compared, not the destination, so the same files are refused on every platform, including on a case-sensitive filesystem where both could be stored. Names that differ only in Unicode normalization (an accented letter written as one code point or as a letter and a combining accent) are not detected. To fetch a refused file, download it by name on its own into a different `--destdir`. Into the same `--destdir` on a case-insensitive filesystem, the check does not apply (only one file is selected): when the two sizes differ, the refused file replaces the file kept; when size and mtime are equal, it is reported as skipped, matched against the kept file's bytes, and nothing is written.

#### Names that are another file's working paths

The download of `<name>` writes to `<name>.part` and resumes from it, and after a failed md5 check keeps its bytes at `<name>.md5-mismatch`, which it removes once a later attempt verifies. An item can also hold a file named `<name>.part` or `<name>.md5-mismatch` (compared ignoring letter case, as above). Once per file, after the check for a file already on disk and before anything is written, `ia-cli` decides whether that path may hold the other file. If the other file is selected in the same run, it may. If a file is already on disk at the path, it may be either an earlier download of the other file or what an interrupted download of `<name>` left there: when its size differs from the other file's size in the item's metadata, or its md5 differs from the other file's md5, it is not the other file and `<name>` resumes from it as usual. When the size matches and the metadata has no md5, or the md5 matches too, it may be. When the other file is listed with neither size nor md5, any file at the path may be it. When the item lists several names that differ only in letter case from the path, the file is compared with each, and it may be the other file if it may be any of them. In those cases `<name>` is not requested and is reported as failed with `<name> not downloaded: the item also has a file named <name>.part, the path the download of <name> uses for its partial or mismatched data, so downloading <name> could overwrite or remove <name>.part; to download <name>, download it on its own into a --destdir that does not hold <name>.part`, counted and reported as a refused file is above. Otherwise `<name>` downloads as usual, and its retries are not affected by what its own attempts leave at those paths. The other file always downloads as usual. A `<name>` already complete is skipped as before, without reading the file at the path. Comparing md5s reads that file once, only when its size matches.

#### Slow and stalled downloads

A connection that keeps sending bytes too slowly is treated like one that dropped (the re-request rule is at the end of this section). Once a stream is 30 s old, `ia-cli` compares its average rate over the last 60 s (or over the stream's whole life while it is younger than that) with the `--min-speed` floor, once a second, whether or not any bytes are arriving. Below the floor, the stream is abandoned, the `.part` file is flushed, and the file is re-requested with `Range` from the bytes on disk. The new stream gets its own 30 s grace; the md5 comparison still covers the whole file.

The default floor is `10K`, 10 KiB/s. `RATE` is bytes per second: a plain number, or a number followed by `K`, `M`, or `G` for powers of 1024 (`10K` is 10240, `1M` is 1048576). `--min-speed 0` turns the check off; then only the transport's 60 s read timeout, which resets on every chunk, can end a silent stream, and a stream that trickles never ends.

Each stall spends one of the file's `--retries` (default 5). When they are gone, the file fails with `download of <name> stalled N times: X B/s over the last 60 s is below the --min-speed floor of Y B/s`, where N counts every stall; the `.part` file is kept for a later run, and the file is not attempted again in this one (in `--json` output the error code is `download_failed` and this text is the message). A dropped connection is re-requested up to three times per attempt, after waits of 0.5 s, 1.5 s and 4.5 s, without spending a stall. `--retries 0` means the first stall fails the file.

#### Connections

- At most 6 connections to any one datanode from one machine, across all ia-cli processes (running several copies, with GNU parallel or otherwise, shares the same 6), counting every connection, whole files and byte ranges of one file alike.
- The 6 is per datanode, not a total: a run that pulls from three datanodes may hold up to 6 on each.
- Multi-connection per file is on by default but invisible to the user, and only fills connections the budget already allows. One 2 GiB file is fetched as 6 byte ranges; an item with 50 files downloads 6 files at a time, none split; a batch across many items spreads across their datanodes, none split. A node never sees more than 6 either way.
- If a datanode answers 429 or any 5xx, ia-cli waits its Retry-After (for a 429, under the 429 rule: at least 1 s, and over 10 minutes the run stops; see "Rate limiting (429)") and halves its connection budget to that node for the rest of the run (6 → 3 → 2 → 1), dropping byte-range splits before whole files. The budget grows back by one for every minute without a 429 or 5xx from that node, never above 6.

Only a run that downloads exactly one file splits it into byte ranges. A run with more than one file to download, in one item or across items (`--itemlist`, piped identifiers, `--search`, several file names, a glob matching several files), fetches every file whole, at most 6 at a time per datanode, whatever `-j` is and however many slots are free when a file starts. The count is of the files selected, before any is skipped as already on disk: a run that selects two files and finds one present fetches the other whole. A `.part.json` left by an earlier run that split the file is honoured when the file is now fetched whole: the bytes from the start of the file up to the first one missing are kept, `.part.json` is removed, and one stream continues from there. Runs with `--search` or `--dashboard`, and a rerun of a batch that `--joblog` leaves with one item, count as batches and never split, even when they come to one file.

Range streams of split files stop first, putting their parts back for the file's other streams. A whole-file download stops 3 seconds later if the budget is still over, when the server takes `Range`: it waits for a connection under the new budget and resumes where it stopped. The request to archive.org that redirects a download to its datanode also takes one of archive.org's own 6 while it runs, and a 429 or 5xx from it lowers archive.org's budget the same way.

When the budget drops, `ia-cli` prints one line, for example `server ia800807 asked us to slow down; using 3 connections` (under `--dashboard`, when the dashboard closes); with `--json` it writes an event instead, `{"event":"slow_down","server":"ia800807.us.archive.org","status":429,"connections_before":6,"connections_after":3}`. Measured from one client on 2026-10-30, a 2 GiB file came 2.4 times as fast over four connections as over one, and 3.5 times as fast over eight (`docs/plans/parallel-transfer-measurement-2026-10-30.md`).

A file of 256 MiB or more is cut into 64 MiB parts. A file whose metadata claims more than 64 TiB (2^20 parts, far above any real item) is fetched on one stream. The request for the first part goes alone: unless the server answers it with `206 Partial Content` and a `Content-Range` naming exactly that range, the file is fetched on one stream instead. Then each of its streams takes the next part nobody has taken, fetches it with one request (`Range: bytes=A-B`), writes it into the `.part` file at its offset, and takes another, until none is left. With `--count-views` only that first request leaves out `cnt=0`, so the download counts one view, not one per part, also when it falls back to one stream.

`<name>.part.json` beside the `.part` file records how many bytes of each part are on disk. It is written before the first byte lands in the `.part` file, then again by each stream after every 16 MiB and whenever its stream ends; each version is written to `<name>.part.json.tmp`, synced, and renamed over the old one, so a crash leaves one whole version, and at most 16 MiB per stream is fetched again. The rerun fetches only the bytes the file lacks: each part from where its record ends. A `.part.json` that was written for another size or md5 of the file, that has no `.part` file beside it, or that does not fit the `.part` file (it claims more bytes than the `.part` file holds, or the `.part` file is longer than the file) is deleted together with the `.part` file, and the file starts over. A file named `<name>.part.json` that is not such a record (it does not parse as one, as with an item file of that name) is never touched: `<name>` is then fetched on one stream. A `.part` file left by a single stream, with no `.part.json`, is kept: its bytes count as the start of the file. If such a file is later fetched on one stream (when the server stops answering ranges, say), the bytes from the start of the file up to the first one missing are kept, `.part.json` is removed, and the download continues from there.

Once every part is on disk, `.part.json` is removed, the md5 of the whole file is computed in one pass over the `.part` file (unless `--no-verify`; about 2 s per GB, shown as verifying), and the file is renamed into place as above.

`--min-speed` and `--retries` apply to each stream. A dropped connection is re-requested for the rest of its part up to three times (after 0.5 s, 1.5 s and 4.5 s); a fourth counts as one failed request. A stall re-requests the rest of the part at once, and each stream has `--retries` stalls before the file fails with `download of <name> stalled N times: ...`. A request that fails with a retryable status (a `429` or a `5xx`), a connection failure, or an answer for another range is sent again after the standard wait, or the server's `Retry-After` (after a `429`, the 429 rule's wait, never under 1 s), which delays only that stream; a `429` whose `Retry-After` is over 10 minutes fails the file at once with `rate limited (retry after Ns)`, keeping the `.part` and `.part.json`, and stops the run; when the stream's `--retries` are spent, the file fails with `download of <name> failed on bytes A-B after N attempts: <last error>` (in `--json` output the error code is `download_failed` and this text is the message). A `403`, a `404`, or a `Content-Range` total that differs from the metadata size fails the file at once. When one stream fails the file, the others stop and record what they have; the `.part` and `.part.json` files are kept for a later run, and the file is not attempted again in this one. An error on the first request is retried like any failed attempt (see "Retries").

An item is stored on two datanodes, `d1` and `d2` in its metadata, and a download may be sent to either; the two count as one server, so together they never see more than 6. The 6 counts open sockets, idle ones too, not only transfers in progress. Each of a server's 6 slots owns at most one HTTP/1.1 connection, which the slot's next requests reuse: the next file of the item, or the next 64 MiB part of a split file, goes over the same connection without a new TCP and TLS handshake. A slot keeps its idle connection, and its slot file, for 2 seconds after its last request, then closes it; a 429 or 5xx closes every idle connection to that server at once, before any transfer is stopped. A server given as an IP address (with `-H`) gets no reuse: each request there opens its own connection and closes it with its answer.

Zip listings and members (`--zip-list`, `--zip-member`) count like any file: each holds one of the item's 6 while it runs, so several `ia-cli download --zip-member` processes on one item share them with any other download of it. `ia-cli ai` page images count the same way.

Several `ia-cli` processes share the 6 through slot files: `slot-0`, `slot-1`, and so on, in `connections/<server>/` under the cache directory, where `<server>` is the host (with `:` written `%3A`) or, for an item's pair, both hosts sorted and joined with `%2B`. That is `$IA_CACHE_DIR` when it is set (a relative path is taken from the directory `ia-cli` starts in; an empty value counts as unset), and otherwise `ia` under the per-user cache directory: `$XDG_CACHE_HOME` or `~/.cache` on Linux, `~/Library/Caches` on macOS, `%LOCALAPPDATA%` on Windows. A connection holds one file locked (`flock` on Unix, `LockFileEx` on Windows) for as long as it holds its slot; the lock is released when the connection ends, and by the operating system when the process exits, even if it is killed, so nothing needs cleaning up. The files are created as they are first needed, so a server has as many as were ever held at once (at most 6), and they are never removed; deleting the directory while no `ia-cli` is running is harmless. Keep the directory private: anyone who can write to it can hold the slots.

- **Waiting on other processes.** A process that finds every one of its slot files locked by other processes looks again after 50 ms, then less often, up to every 500 ms. Within a process a freed slot goes straight to that process's next waiting download, so a second process may wait until the first has nothing more queued for that server, and 2 seconds more while the first keeps its idle connections. After 10 s of such waiting it prints `waiting for a connection slot on <server>: all N are held by other ia-cli processes (a suspended one keeps its slots)` once for that server. A process suspended with Ctrl-Z keeps its slots until it resumes or ends.
- **What is seen.** Only `ia-cli` processes that use the slot files count. Other programs, older versions of `ia-cli`, and other users (each user has their own cache directory) are not seen. Do not keep the cache directory on NFS: Linux turns these locks into ones held per process there, so the processes no longer count each other's slots and together can exceed 6; set `IA_CACHE_DIR` to a directory on a local disk.
- **When the files cannot be used.** `ia-cli` prints one warning naming the path, `cannot use the connection slot files at <path>: <error>; the per-server connection cap holds within this process only`, and carries on with the cap applied within the process for the rest of the run. That happens on a read-only file system, on NFS without lock support, or when the process runs out of file handles (each held slot keeps one file open). Setting `IA_CACHE_DIR` to a directory on a local disk avoids the first two. A download never fails because of the slot files.

#### Verification

Every download's md5 is computed from the stream as it is written and compared with the item metadata when the stream ends, before the file is renamed into place. On a fresh download this costs CPU time only; nothing is read back from disk. A resumed download first reads the bytes already in its `.part` file, so its md5 covers the whole file; at the 400 to 600 MB/s measured on an Apple M1 Pro that is about 2 s per GB, shown as verifying. A file whose metadata has no md5 is not checked, nor is `<identifier>_files.xml`, which records its own md5 before it is final. `--no-verify` turns the check off, and a download is then accepted on its size alone.

Which local files are skipped is a separate choice. By default a local file is skipped when its size and mtime match the item metadata, without being read. With `-C`/`--checksum` it is skipped only when its md5 matches, which reads every local file in full.

```bash
# Accept downloads on size alone (no md5 check)
ia-cli download nasa --no-verify

# Re-check existing local files by md5 before deciding what to download
ia-cli download nasa -C
```

#### Checksum mismatches

On a mismatch the bytes are kept beside the file as `<name>.md5-mismatch` and the error names that path: `checksum mismatch for <name>: expected X, got Y; kept the download at <path>`. Nothing is left as `.part`, so the file is downloaded again from byte 0. Keeping the copy is what makes the next step possible: comparing it against a second download, or against the source, tells a corrupt transfer from a bad source file or wrong metadata.

If the second download has the same wrong md5, the transfer is not corrupting anything and the source file or its metadata is wrong. The file then fails for good with `checksum mismatch for <name> twice in a row (expected X, got Y): the source file or its metadata is likely wrong; kept the download at <path>` (in `--json` output the error code is `download_failed` and this text is the message). A different wrong md5 means the transfer is corrupting data, and retrying continues up to `--retries`. Only one `.md5-mismatch` copy is kept per file: a new mismatch replaces it, and it is deleted once a later attempt verifies. A download that ends with a mismatch therefore needs room for two copies of the file while the retry runs.

`.md5-mismatch` files are never resumed from and never count as a downloaded file; delete them when you are done with them. If the copy cannot be kept because something the rename cannot replace sits at that path (a directory, say), the download is removed instead and the message says `the download could not be kept and was removed`.

#### Examples

```sh
# Download all files from an item
ia-cli download nasa

# Download only JPEG files
ia-cli download nasa --glob "*.jpg"

# Download only original files in MP4 format
ia-cli download nasa --source original --format "MPEG4"

# Download several items (one identifier per line on stdin)
printf 'item1\nitem2\nitem3\n' | ia-cli download

# Batch download from a search query with 16 parallel downloads
ia-cli download --search "collection:nasa AND mediatype:image" --jobs 16

# Batch download from a file of identifiers
ia-cli download --itemlist items.txt

# Preview what would be downloaded
ia-cli download nasa --dry-run

# Give up on a stream averaging under 1 MiB/s and resume it with a Range request
ia-cli download nasa --min-speed 1M

# Never abandon a slow stream (only the 60 s read timeout applies)
ia-cli download nasa --min-speed 0

# List the contents of a ZIP archive without downloading it
ia-cli download myitem --zip-list myitem_jp2.zip

# Extract a single page image from inside a ZIP, converting JP2 to JPEG
ia-cli download myitem --zip-member "myitem_jp2.zip/myitem_jp2/myitem_0001.jp2" --zip-convert jpg

# Download with JSON output (for scripts/agents)
ia-cli download nasa --json
```

> **Note:** All download requests (single-file, batch, zip listings, scandata,
> and AI-config fetches) include `cnt=0` as a query parameter so they do not
> increment the public view counter on archive.org. Pass `--count-views` on
> `ia-cli download` to omit the parameter and have your downloads counted toward
> public view statistics — archive.org only records a view when `cnt` is
> absent entirely; `cnt=1` (or any other value) also suppresses counting.

### `ia-cli search`

Search the Internet Archive. Three backends are available as subcommands; the bare command defaults to the scrape backend.

```sh
ia-cli search <QUERY> [OPTIONS]            # scrape backend (default)
ia-cli search scrape <QUERY> [OPTIONS]     # scrape API (cursor-based, auto-paginates)
ia-cli search advanced <QUERY> [OPTIONS]   # advanced search API (single page)
ia-cli search fts <QUERY> [OPTIONS]        # full-text search (scroll-based, auto-paginates)
```

The bare form's options (`-s`, `-f`, `--itemlist`, `-n`, `--json`, `-p`, `--timeout`) may also go before a subcommand name, and are used as if given after it (`ia-cli search --timeout 5 scrape <QUERY>`), as `ia-cli update --json list` is; `-s` and `-f` only before `scrape` or `advanced`. A flag given on both sides counts once, and repeatable options (`-p`, `-s`, `-f`) add up in command-line order; `--timeout`, which takes a value, may be given on one side only, so two values never compete. A subcommand's own options (`--rows`, `--dsl`, `--scope`, `--size`, `--from`) go after its name; before it they are refused as unexpected arguments. Also refused before any request, with an error naming each one: a query given before the subcommand name, `-s`/`-f` before `fts` (which takes neither), and `--timeout` on both sides. To search for a word that is a subcommand name, put `--` before it, after any options: `ia-cli search --itemlist -- scrape`.

Without a subcommand, `-p rows=N` or `-p page=N` asks for one page of the advanced search API instead of the scrape API, as the Python `ia` tool does (the scrape API refuses `rows` with `HTTP error 400: invalid request parameter rows`). That is one GET to `/advancedsearch.php` with `q`, `fl[]`, `sort[]`, `output=json` and the `-p` parameters as given (`service`, `scope` and the rest included); `page=1` is added when only `rows` is given. No `rows` is added: with `page` alone the server's own page size (50) applies, and the server then returns the first page whatever `page` says. `--num-found` prints the advanced search's `numFound` (its request leaves out `rows` and `page`). `ia-cli search scrape` always uses the scrape API. In every scrape and advanced search, `-f` fields are sent with `identifier` added when it is not among them, since the advanced search API leaves it out otherwise. A result that still comes back without an identifier (missing, not a string, or empty) is skipped with a warning on stderr (not shown under `--dashboard`, which turns logging off), so `--itemlist` and `ia-cli download --search` never get a blank identifier.

Every backend handles throttling the same way: a `429` on any request is retried up to three times under the 429 rule (see "Rate limiting (429)" under "Retry waits": the server's `Retry-After`, or 1 s plus the standard schedule's draw, never under 1 s; a `Retry-After` over 10 minutes is not waited); past that the command fails with `rate limited (retry after Ns)` (`--json` error code `rate_limited`). A `5xx` is retried by the HTTP layer on the standard schedule (see "Retry waits").

#### Shared flags (all backends)

| Flag | Description |
|------|-------------|
| `<QUERY>` | Search query |
| `--itemlist` | Output identifiers only (one per line) |
| `-n, --num-found` | Print result count only |
| `-p, --parameters <K=V>` | Extra query parameters (`key:value` or `key=value`, repeatable) |
| `--timeout <SECS>` | Give up on a request after this many seconds (at least 1), counted from connect to the end of the response body. It can only shorten the client's own limits (30 s to connect, 60 s without response data); each retry of a request gets the same limit |
| `--json` | Output results as JSONL (one object per line) |

#### `scrape` and `advanced` flags

| Flag | Description |
|------|-------------|
| `-s, --sort <FIELD>` | Sort field (repeatable, e.g., `"downloads desc"`) |
| `-f, --field <FIELD>` | Fields to return (alias: `--fields`; repeatable, default: all) |
| `-r, --rows <N>` | Results per page (`advanced` only, default: 50) |

#### `fts` flags

| Flag | Description |
|------|-------------|
| `--dsl` | Send the query as is, without the `!L` prefix (for Elasticsearch DSL) |
| `--scope <SCOPE>` | Value for the API's `scope` parameter; also sent with `--num-found` |
| `--size <N>` | Results per request (default: 1000) |
| `--from <N>` | Start at this offset and fetch one page of `--size` results, without scrolling |

`fts` sends a POST to `https://be-api.us.archive.org/ia-pub-fts-api` (with `-H/--host`, to that host, except that `archive.org` keeps `be-api.us.archive.org`; without it, to `fts_host` from the config file when set) with the JSON body `{"q": "!L <QUERY>", "size": 1000, "scroll": true}` and follows each `_scroll_id` until a page has no hits. The API rejects `from` together with scroll, so `--from` sends `"scroll": false` and stops after one page. `--num-found` sends a GET with `q` (and `scope`) and prints `hits.total`.

Each result is one matching file or page, so an item can appear more than once. The identifier printed (and the one `--itemlist` prints) is the item's identifier, taken from the hit's `fields.identifier`. `--json` output also carries the hit's `_id` (`identifier|sha1` of the matching file, unique per hit) and `highlight`, the matching text with each match marked `{{{like this}}}`.

The API answers a request it rejects with HTTP 200 and an error message in the body (for example `the parameter q is required`). `fts` prints that message on stderr as `search failed: ...` and exits 1, as it does for a body that is not JSON.

#### Examples

```sh
# Search for items in a collection (scrape backend)
ia-cli search "collection:nasa AND mediatype:texts"

# Get identifiers only (useful for piping to ia-cli download)
ia-cli search "subject:mars" --itemlist

# Get the number of matching items
ia-cli search "collection:opensource" --num-found

# Single page of results via the advanced search API
ia-cli search advanced "mediatype:texts" --rows 10

# Results 11 to 20, one request to the advanced search API (as the Python ia tool does)
ia-cli search "mediatype:texts" -p rows=10 -p page=2

# Full-text search (searches file contents, not just metadata)
ia-cli search fts "apollo 11 transcript"

# Identifiers of items whose text matches, for ia-cli download
ia-cli search fts "apollo 11 transcript" --itemlist

# Results 21 to 30 of a full-text search, in one request
ia-cli search fts "apollo 11 transcript" --from 20 --size 10

# Return specific fields, sorted by downloads
ia-cli search "mediatype:audio" --field identifier --field title --sort "downloads desc"

# Output as JSONL
ia-cli search "collection:nasa" --json

# Pipe search results into download
ia-cli search "collection:nasa" --itemlist | ia-cli download
```

### `ia-cli list`

List files in an Internet Archive item. Alias: `ia-cli ls`.

```sh
ia-cli list <IDENTIFIER> [OPTIONS]
```

#### Flags

| Flag | Description |
|------|-------------|
| `<IDENTIFIER>` | Item identifier |
| `--columns <COLS>` | Columns to show (comma-separated: `name,size,format,source,md5,mtime`) |
| `-g, --glob <PATTERN>` | Filter files by glob pattern |
| `--source <TYPE>` | Filter by source type: `original`, `derivative`, `metadata` |
| `--location` | Print full download URLs |
| `-a, --all` | Show all file metadata as JSON |
| `-V, --headers` | Print column headers |
| `--json` | Output results as JSON (one object per line) |

#### Examples

```sh
# List files in an item
ia-cli list nasa

# Show specific columns with headers
ia-cli list nasa --columns name,size,format --headers

# Show download URLs for original files
ia-cli list nasa --source original --location

# Filter by glob pattern
ia-cli list nasa --glob "*.pdf"

# Dump full file metadata as JSON
ia-cli list nasa --all
```

### `ia-cli metadata`

Read or modify item metadata.

```sh
ia-cli metadata <IDENTIFIER>... [OPTIONS]
```

An option given before a subcommand name is used as if given after it when the subcommand takes it with the same meaning: `--json` before any subcommand; `--itemlist`, `--search` and `--search-parameter` before the write subcommands (`modify`, `append`, `append-list`, `insert`, `remove`), `export` and `audit`; `-m`, `--target`, `--expect`, `--priority`, `--reduced-priority` and `--dry-run` before the write subcommands, and the same except `-m` before the deprecated, hidden `import`; `-p` and `--pretty` before `export`. Anything else given before a subcommand name (`-e`, `-F`, `--spreadsheet`, and the options above before a subcommand that does not take them) is refused before any request, with an error naming it (the JSON error on stderr with `--json` on either side). An option that takes one value may be given on one side only, and `--itemlist` or `--search` before the name cannot be combined with another input after it.

The identifiers are a list, so a subcommand name after an identifier would be read as one more identifier: `ia-cli metadata ID remove -m subject:x` is refused before any request, naming the form that was meant (`ia-cli metadata remove ID -m subject:x`). Only the identifiers before a bare `--` are checked: to read an item whose identifier is a subcommand name, put `--` before it, after any options (`ia-cli metadata -- ID remove`). Lines read from `--itemlist` or stdin are never checked against subcommand names.

#### Reading metadata

By default, `ia-cli metadata` displays the full metadata JSON for an item.

| Flag | Description |
|------|-------------|
| `<IDENTIFIER>` | Item identifier |
| `-e, --exists` | Check if item exists (exit code 0=yes, 1=no) |
| `-F, --formats` | List available file formats |
| `--pretty` | Pretty-print JSON output |
| `-p, --parameters <K=V>` | Extra query parameters sent with each metadata request (`key:value` or `key=value`, repeatable; e.g. `-p dark_ok=1` to read dark items) |

```sh
# View metadata for an item
ia-cli metadata nasa

# Pretty-print metadata
ia-cli metadata nasa --pretty

# Check if an item exists
ia-cli metadata nasa --exists

# List file formats in an item
ia-cli metadata nasa --formats

# Read a dark item (requires auth + dark_ok=1)
ia-cli metadata DARK-item -p dark_ok=1
```

Every metadata request sends `extended_err=1`. The Metadata API answers an identifier with no item with HTTP 200 and an empty object, which `ia-cli metadata`, `ia-cli download`, `ia-cli list` and a `--dry-run` write report as `item not found: <id>` with exit code 1 (`ia-cli download --json` reports it with error code `not_found`). `--exists` exits 1 (with `--json`, it prints `"exists": false`). An item that exists or existed but cannot be served is reported as `item unavailable: <id>: <message> (errcode N)` (`ia-cli download --json` error code `item_unavailable`); `--exists` then fails with that error instead of answering yes or no. The codes are listed under "Extended errors" at <https://archive.org/developers/md-read.html>. Metadata reads retry errcode 102 (data node offline or not responding), up to three attempts; the fetch before a metadata write, and its `--dry-run`, do not retry it. A dark item read without `-p dark_ok=1` is reported as before.

#### Writing metadata

Metadata writes use subcommands. Each takes `-m/--metadata <FIELD:VALUE>` pairs (repeatable):

| Subcommand | Description |
|------------|-------------|
| `modify` | Set fields to new values (replaces existing values) |
| `append` | Append text to string fields |
| `append-list` | Append values to list fields (e.g., `subject`, `collection`) |
| `insert` | Insert at an index in list fields (`field[N]:value` syntax) |
| `remove` | Remove values from fields |

Passing `-m` on the bare command (`ia-cli metadata <ID> -m <K:V>`) is shorthand for `ia-cli metadata modify`.

Repeating `-m` for one field under `modify` sets that field to the list of values: `-m subject:a -m subject:b` writes `["a", "b"]`. `field[N]:value` replaces position N of the field's current list and keeps the other positions; `REMOVE_TAG` at a position deletes it. Deleting the last `collection` value is refused.

Chain multiple operations with `+` to apply them in a single request. Valid operations after `+`: `modify`, `append`, `append-list`, `insert`, `remove`. Shared options (`--target`, `--dry-run`, `--json`, etc.) go before the first `+`.

| Write option | Description |
|------|-------------|
| `--target <TARGET>` | Target: `metadata` (default) or `files/FILENAME` |
| `--expect <K:V>` | Optimistic concurrency check (fail if field doesn't match) |
| `--priority <N>` | Task priority (default: 0 single, -5 batch) |
| `--reduced-priority` | Accept reduced priority to reduce rate limiting |
| `--dry-run` | Show changes without writing |

| Bulk input | Description |
|------|-------------|
| `--spreadsheet <PATH>` | Bulk update from file (CSV, TSV, XLSX, ODS, JSONL) — bare command only. A value in a column with no name (a blank header cell, or past the end of the header row) is refused before any write, naming the column and row |
| `--itemlist <PATH>` | Read identifiers from file (one per line) |
| `--search <QUERY>` | Use search results as input |
| `--search-parameter <K=V>` | Extra search parameters for `--search` (`key:value` or `key=value`, repeatable; e.g. `--search-parameter sorts='addeddate desc'`) |

```sh
# Set a metadata field (shorthand for 'ia-cli metadata modify')
ia-cli metadata myitem -m "description:Updated description"

# Set multiple fields at once
ia-cli metadata modify myitem -m "title:New Title" -m "subject:science"

# Set a multi-value field (repeat -m for the same field)
ia-cli metadata modify myitem -m "subject:physics" -m "subject:space"

# Replace one position of a list and keep the rest
ia-cli metadata modify myitem -m "collection[0]:featured"

# Append to a string field
ia-cli metadata append myitem -m "description: (updated 2026)"

# Add a value to a list field (e.g., add a subject tag)
ia-cli metadata append-list myitem -m "subject:astronomy"

# Insert at a specific index in a list
ia-cli metadata insert myitem -m "collection[0]:featured"

# Remove a value from a field
ia-cli metadata remove myitem -m "subject:outdated-tag"

# Compound: set the title and remove a subject in one request
ia-cli metadata modify myitem -m "title:New" + remove -m "subject:old-tag"

# Preview changes without writing
ia-cli metadata modify myitem -m "title:New Title" --dry-run

# Modify file-level metadata
ia-cli metadata modify myitem --target "files/image.jpg" -m "title:Photo caption"

# Bulk update from a spreadsheet
ia-cli metadata --spreadsheet updates.csv

# Bulk modify items from a search query
ia-cli metadata --search "collection:mybooks" -m "rights:public domain"

# Bulk modify items from a file of identifiers
ia-cli metadata --itemlist items.txt -m "subject:archived"
```

#### `ia-cli metadata export`

Bulk-export metadata for many items. Reads identifiers from files (CSV, TSV, XLSX, ODS, JSONL, or plain text with one ID per line), `--itemlist`, `--search`, or stdin. Outputs JSONL to stdout by default, or writes to a file with `-o` (format inferred from extension). In file mode, multi-value fields expand into indexed columns: `subject[0]`, `subject[1]`, etc. When an export with `--joblog` (without `--no-resume`) writes a CSV, TSV or XLSX file and the joblog marks any item done, whether or not that item is in this run's list, the rows already in the file are read back and the file is rewritten with them and the new items. Header names keep their case in that read-back, since metadata keys are case-sensitive: `Title` and `title` stay two columns. A file resumed by version 0.27.0 or earlier may hold a `Title` value under a lowercased `title` column; it still reads and is kept as it is, and `--no-resume` exports every item again in the case IA returns. If the rows cannot be read (for example, a hand edit left one header twice), the export stops before any request and leaves the file as it is; move the file aside, or rerun with `--no-resume` to export every item again. With `--jobs` omitted the export adapts its concurrency to the server: it starts at 10 requests in flight, halves on a `429` (never below 2; each item is resent at most 10 times under the 429 rule, see "Rate limiting (429)"), and grows by one after as many consecutive successes as it currently allows, up to 200; `--jobs N` pins it.

The joblog marks an item done only once its output is written, so no interruption leaves the joblog marking an item done that has no row in a file replaced by rename (the usual case; exceptions below):

- **How the file is written.** A CSV, TSV or XLSX file is written whole to a hidden sibling, `.<name>.partial.<ext>`, created with the permission bits of the file it replaces plus owner read and write (you own it, so its rows are never readable more widely than that file's), given that file's exact mode, and renamed over it, so the file on disk is always complete; the joblog entries for its new rows follow. When `-o` names a symlink, the file it points to is replaced and the link stays. The format is taken from the `-o` name even then. An existing file the user cannot write is refused before any metadata request (`cannot write export file: <path>`, permission denied), whatever its other write bits. When `-o` names something that is not a regular file (a FIFO, `/dev/fd/N`) or a file in a directory where no new file can be created, the file is written in place, once, at the end; only a regular file is read back. Replacing by rename does not keep a hard link: the output path gets a new file and other links keep the old one. An in-place write is not atomic: a kill or a full disk during it can leave a truncated file, with rows the joblog marks done, so the guarantee above holds only for a file replaced by rename. A kill during a write can leave the hidden sibling behind; the next run removes it.
- **When it is written.** With `--joblog`, at the end, on Ctrl+C (the export then exits 130, even when that write fails, whose error is printed; a second Ctrl+C exits at once, leaving the last complete file), and while rows are waiting, at most every 5 seconds or ten times as long as the last write took, whichever is longer. A hard kill loses only the rows fetched since the last write, and the rerun fetches those again. A write that fails during the run is logged as a warning and tried again at the next one; a failed final write is an error. Without `--joblog`, with `--no-resume`, or when the file is written in place, the file is written once, at the end, and an interrupted run leaves an earlier file as it was (the rows fetched before the interruption are fetched again by the next run). The file is not rewritten when no row was fetched (Ctrl+C before the first row, or every item failed); a run that ends with no rows and no file creates one, and Ctrl+C before the first row creates none.
- **No doubled rows.** A row fetched for an item whose identifier already has a row in the file replaces it, so a rerun after a kill between the write and the joblog entries doubles nothing.
- **`--no-resume`.** A completed `--no-resume` run rewrites the file with the rows of its own list only. An item counts as done when its latest `export` entry in the joblog is `ok`, so an item this run failed is fetched again by the next run. An item that an earlier run marked done in the same joblog and that is not in this list has no row afterwards, and a later resumed run skips it; give such a run a new joblog or the full list.
- **JSONL.** A JSONL file gets each line before its joblog entry: a kill between the two leaves the line unmarked, and the rerun appends that item's line a second time.
- **Exit status.** When any item cannot be fetched, the export still writes every item that could, then exits 1 with `Error: <n> of <total> item(s) failed: <identifier>, ...` (the first 10, then `and <k> more`, followed by `(see the joblog)` when there is one); `<total>` counts the items fetched in this run, not those skipped on resume.

| Flag | Description |
|------|-------------|
| `[FILES]...` | Input files containing identifiers |
| `--itemlist <PATH>` | Read identifiers from file (one per line) |
| `--search <QUERY>` | Use search results as input |
| `--search-parameter <K=V>` | Extra search parameters for `--search` (`key:value` or `key=value`, repeatable; e.g. `--search-parameter sorts='addeddate desc'`) |
| `-p, --parameters <K=V>` | Extra query parameters sent with each metadata request (`key:value` or `key=value`, repeatable; e.g. `-p dark_ok=1` to export dark items) |
| `-o, --output <PATH>` | Output file (`.csv`, `.tsv`, `.xlsx`, `.jsonl`) |
| `--pretty` | Pretty-print JSON output |

```sh
# Export search results as JSONL
ia-cli metadata export --search "collection:nasa"

# Sort search results (pass any scrape parameter via --search-parameter)
ia-cli metadata export --search "collection:nasa" --search-parameter sorts="addeddate desc"

# Export dark items (requires auth + dark_ok=1 on each metadata request)
ia-cli metadata export --itemlist dark-ids.txt -p dark_ok=1

# Export to XLSX for editing, then re-import
ia-cli metadata export --search "collection:nasa" -o data.xlsx
ia-cli metadata --spreadsheet data.xlsx --dry-run

# Pipe identifiers from another command
ia-cli search "collection:nasa" -f identifier | ia-cli metadata export
```

#### `ia-cli metadata audit`

Audit item metadata against the live Internet Archive schema. Reports type mismatches, missing required fields, deprecated fields, and repeatability violations. Every metadata field of the item is checked against its schema entry. Findings do not change the exit status. An item that cannot be fetched is reported with the others, and then the audit exits 1 with `Error: <n> of <total> item(s) could not be fetched: <identifier>, ...`. With `--json` on stdout, that item's line is `{"identifier": "...", "error": {"code": "...", "message": "..."}}` and the audit exits 1 without the `Error:` line (the summary line for more than one item still prints on stderr); in a `-o` file its row has severity `error` and the message.

| Flag | Description |
|------|-------------|
| `<IDENTIFIER>...` | Item identifier(s) |
| `--itemlist <PATH>` | Read identifiers from file (one per line) |
| `--search <QUERY>` | Use search results as input |
| `--search-parameter <K=V>` | Extra search parameters for `--search` (`key:value` or `key=value`, repeatable; e.g. `--search-parameter sorts='addeddate desc'`) |
| `--field <FIELD>` | Only check specific field(s) (repeatable) |
| `--required-only` | Only report missing required fields |
| `-o, --output <PATH>` | Output file (`.csv`, `.tsv`, `.xlsx`, `.jsonl`) |
| `--json` | Output as JSONL |

```sh
# Audit a single item
ia-cli metadata audit myitem

# Audit search results, machine-readable
ia-cli metadata audit --search "collection:test" --json
```

#### `ia-cli metadata schema`

Look up Internet Archive metadata field definitions. Shows a table of all user-facing fields by default, or detailed info for a specific field. The schema is fetched live from archive.org.

| Flag | Description |
|------|-------------|
| `[FIELD]` | Field name to look up (shows detailed view) |
| `-f, --files` | Show file-level schema instead of item-level |
| `--internal` | Include internal-use-only fields (hidden by default) |
| `--required` | Only show required or recommended fields |
| `--repeatable` | Only show repeatable fields |
| `--defined-by <WHO>` | Filter by who defines the field |
| `--edit-access <WHO>` | Filter by who can edit the field |
| `--json` | Output as JSON |

```sh
# List all user-facing metadata fields
ia-cli metadata schema

# Look up a specific field
ia-cli metadata schema title

# Show the file-level schema
ia-cli metadata schema --files
```

### `ia-cli status`

Show a summary of a job log file. Displays total operations, success/failure/skip counts, and lists failed files with error messages.

```sh
ia-cli status --joblog <PATH>
```

#### Flags

| Flag | Description |
|------|-------------|
| `--joblog <PATH>` | Path to job log file (required) |
| `--failed-items` | Print only identifiers that never succeeded (one per line); exits 1 if any |
| `--json` | Output as JSON |

#### Examples

```sh
# View job log summary
ia-cli status --joblog downloads.jsonl

# List identifiers that never succeeded
ia-cli status --joblog uploads.jsonl --failed-items

# Pipe failed identifiers into another command
ia-cli status --joblog uploads.jsonl --failed-items | ia-cli metadata export
```

### `ia-cli completions`

Generate shell completion scripts. Prints a completion script to stdout.

```sh
ia-cli completions <SHELL> [OPTIONS]
```

#### Flags

| Flag | Description |
|------|-------------|
| `<SHELL>` | Shell to generate completions for: `bash`, `zsh`, `fish`, `elvish`, `powershell` |
| `--rename <NAME>` | Override the binary name in generated completions |

#### Examples

```sh
# Generate completions for fish
ia-cli completions fish > ~/.config/fish/completions/ia-cli.fish

# Generate completions for bash
ia-cli completions bash > ~/.local/share/bash-completion/completions/ia-cli

# Generate completions for zsh
ia-cli completions zsh > ~/.local/share/zsh/site-functions/_ia-cli
```

### `ia-cli man`

Generate roff man pages from the command tree. One page per command, named the
way `git` and `cargo` name theirs — so `man ia-cli-metadata-modify` works.

Pre-built pages are attached to each [release](https://github.com/internetarchivecanada/ia/releases)
as `ia-cli-man.tar.gz`; this command regenerates them from the binary you have.

```sh
ia-cli man [OPTIONS]
```

#### Flags

| Flag | Description |
|------|-------------|
| `--out-dir <DIR>` | Write one page per command into this directory (created if absent). Without it, the top-level page is printed to stdout |
| `--rename <NAME>` | Override the command name used in generated pages |

Page names are hyphenated (`ia-cli-metadata-modify.1`) while the SYNOPSIS shows
the real invocation (`ia-cli metadata modify`), matching `git-rebase(1)`.

#### Examples

```sh
# Write the full page tree to a directory
ia-cli man --out-dir man/

# Install system-wide
sudo ia-cli man --out-dir /usr/local/share/man/man1/

# Print just the top-level page
ia-cli man > ia-cli.1
```

<a id="ia-upload"></a>

### `ia-cli upload`

Upload files to the Internet Archive. Supports single-file, multi-file, directory, and stdin uploads. Batch uploads from spreadsheets and template generation are available as subcommands.

```sh
ia-cli upload <IDENTIFIER> <FILES>... [OPTIONS]
```

An option of the bare form given before a subcommand name is used there when the subcommand takes it with the same meaning: `--json` before `template` or `cleanup`, `--dry-run` before `cleanup`, and the spreadsheet-upload options (listed under `--spreadsheet`) before the deprecated `import`. Any other option or argument given before a subcommand name is refused before any request, with an error naming it (the JSON error on stderr with `--json` on either side). An option that takes one value may be given on one side only.

S3 credentials (`ia-cli config login`) are checked for each item after the local checks (identifier, required metadata, the files exist and are not symlinks, the remote names) and before any file is hashed or any request is sent, so a missing login is reported at once rather than after a large file has been read. A `--dry-run` needs no credentials, and neither does an item whose files the `--joblog` skips every one of, since nothing is uploaded; an item whose files are all already on IA with the same md5 does need them, because that is found only by hashing.

#### Flags

| Flag | Description |
|------|-------------|
| `<IDENTIFIER>` | Item identifier |
| `<FILES>...` | Files or directories to upload |
| `-m, --metadata <K:V>` | Set metadata field (repeatable) |
| `--header <K:V>` | Additional HTTP header (repeatable) |
| `--remote-name <NAME>` | Explicit remote filename (required for stdin) |
| `--remote-dir <PATH>` | Prepend path prefix to remote filenames; leading and trailing `/` are ignored, so `scans`, `scans/` and `/scans/` all give `scans/<name>` |
| `--keep-directories` | Keep the directory structure in remote filenames (see "Remote file names") |
| `--clobber` | Force re-upload even when remote file has matching MD5 |
| `--checksum-file <PATH>` | Path to pre-computed MD5 checksums file; hex case is ignored (`--checksums` is accepted as an alias) |
| `--delete-after-upload` | Delete the local file once IA has accepted the upload with its md5 (refused with `--no-verify`); a `--spreadsheet` rerun with the same `--joblog` does not need the deleted files (see "Resuming uploads") |
| `--no-verify` | Skip the Content-MD5 header (on a single PUT, and on each part of a multipart upload) |
| `--no-derive` | Skip derivative generation |
| `--no-backup` | Don't keep old file versions |
| `--no-auto-make-bucket` | Error if item doesn't already exist |
| `--no-collection-check` | Skip collection existence check |
| `--no-size-hint` | Don't send x-archive-size-hint header |
| `--size-hint <BYTES>` | Send this whole number of bytes as `x-archive-size-hint` instead of the files' total size (see "Size hint"); refused with `--no-size-hint` |
| `--test-item` | Upload to test_collection (auto-removed after 30 days) |
| `--open-after-upload` | Open item in browser after upload |
| `--multipart[=auto\|on\|off\|SIZE]` | When a file is sent as a multipart upload (100 MiB parts, each retried and resumed on its own) instead of a single PUT, chosen from this value and the file's size alone (see "When a file is sent as multipart"). `auto`, the default: multipart for a file larger than 100 MiB (104857600 bytes), a single PUT for a file of that size or less. `SIZE`: the same with SIZE as the cutoff, a whole number of bytes or a whole number followed by `K`, `M` or `G` (either case) for powers of 1024 (`--multipart=500M`). `on`, or `--multipart` with no value: every file is multipart. `off`: every file is a single PUT, as with `--no-multipart`. `auto`, `on` and `off` are lower case. The value must follow `=`. Refused with `--no-multipart` |
| `--no-multipart` | Send every file as a single PUT, retried as a single PUT; the same as `--multipart=off`. No multipart request of any kind is sent. Refused with `--multipart` in any form |
| `--retries <N>` | Retry attempts per IA-S3 request: per file for a single PUT, per part and per other request for a multipart upload (default: 10); a send dead for 60 s, or no answer within 120 s after the request was sent, spends one (see "Retries" and "Stalled uploads") |
| `--dry-run` | Validate everything, upload nothing; lists each file with its size and whether it would be sent as multipart or as a single PUT (on the console; not in `--json` output) |
| `--dashboard` | Full-screen TUI dashboard |
| `--json` | Output results as JSONL |

#### Remote file names

By default a file's remote name is its file name. `--remote-name` names a single file. `--keep-directories` keeps the directory structure:

- A relative path below the current directory is kept as given, without `./`: `ia-cli upload my-item ./scans --keep-directories` uploads `scans/sub/a.pdf` as `scans/sub/a.pdf`, and `.` gives the paths below the current directory.
- An absolute path, or one starting with `..`, keeps only its last name (directory or file) and what is below it: `../scans` and `/data/scans` both give `scans/sub/a.pdf`, and `/data/a.pdf` gives `a.pdf`.
- A path with no last name (`..`, `/`) keeps only what is below it.
- Paths are read as written: `.` is dropped and `name/..` cancels without looking at the disk, so `link/../scans` gives `scans/...` even when `link` is a symlink.
- Two different files that would get the same name (`/a/scans` and `/b/scans` both give `scans/x.pdf`) are refused, naming both: `--keep-directories gives the remote name 'scans/x.pdf' to both /a/scans/x.pdf and /b/scans/x.pdf; ...`.

Every remote name must be a path inside the item: one that is empty, starts with `/`, or has a `.`, `..` or empty segment is refused before anything is sent, with `invalid remote file name '<name>': <reason>; a remote name is a path inside the item, with no leading '/' and no '.', '..' or empty segments` (`invalid_key` in `--json` errors). This applies however the name is formed, including `--remote-name`, `--remote-dir` and spreadsheet uploads.

#### Size hint

The first file that actually uploads carries `x-archive-size-hint`, which IA uses to place a new item: by default the total size of all the files given for the item, on the single PUT, or on the initiate and completion requests of a multipart upload (a resumed one sends the completion only). A file skipped because a previous run finished it (`--joblog`) does not count as the first; the next file that uploads carries the hint (with `--dashboard`, which uploads the files between the first and the last concurrently, the last file carries it instead). A stdin upload (`-`) is read in full before the upload starts, so its size is counted like a file's.

`--size-hint <BYTES>` sends the given whole number of bytes there instead, exactly as given; anything else (a negative number, a unit such as `10GB`, an empty value such as an unset shell variable) is refused. `--no-size-hint` sends no hint, and is refused together with `--size-hint`. A `--header x-archive-size-hint:N` replaces the computed hint instead of adding a second header line; like every `--header`, it is sent on every file. `--size-hint` together with such a header is refused. With `--spreadsheet`, each item gets the same `--size-hint` value.

```sh
# More files will follow later: send the item's expected final size, in bytes
ia-cli upload my-item part-001.mp4 --size-hint "$FINAL_SIZE_BYTES"
```

#### Retries

Every IA-S3 request in an upload (the single PUT, or each multipart request: initiate, part, complete, abort, listings) gets `--retries` attempts after the first (default 10). Transient failures retry: connect errors, timeouts, resets, 5xx responses, `429`, IA's `503 SlowDown`, and `BadDigest` (IA's md5 of the body it received differs from the `Content-MD5` sent, which over https means a body IA did not receive whole, so the body is sent again); refusals such as `AccessDenied` do not. The wait before each retry is the standard schedule's, or what the failed response's `Retry-After` header says (see "Retry waits"). After a `503` on the single PUT, the upload also polls IA's `check_limit` endpoint on the same schedule until the rate limit clears, up to `--retries` polls.

```bash
# Ride out a flaky link: 20 retries per part
ia-cli upload my-item big.iso --multipart --retries 20
```

#### Stalled uploads

A body send that moves no bytes for 60 s is abandoned and sent again at once, spending one of `--retries`; for a multipart upload that is the part, and the parts already on IA stay. The clock starts at the send's first byte. Once the last byte is handed to the connection the send is no longer judged (a part's answer legitimately arrives seconds after the body, while IA hashes it), but IA's answer must come within 120 s after the last byte; a request still unanswered then is abandoned and sent again the same way, spending one retry. "After the last byte" is after the transport took it, so on a slow uplink the 120 s includes draining what it still holds (up to about half a megabyte); an uplink under a few KB/s can be judged unanswered. A single PUT that stalls is sent again as a single PUT, whatever its size and whatever `--multipart` says; nothing switches to multipart on failure. When the retries are gone, a single PUT fails with `upload of <item>/<key> stalled N times: no bytes were sent for 60 s`, or `...: no answer came within 120 s after the request was sent`, or, when both happened, `...: 2 sends moved no bytes for 60 s and 1 answer did not come within 120 s after the request was sent` (in `--json` output the file's error message is this text, and the `upload_stalled` error carries `stalls`, `unanswered`, `window_secs` and `response_secs`); for a multipart upload the part's message reads `part N of M stalled K times (no bytes were sent for 60 s, after A attempts): multipart upload <id> is kept ...` with the same detail wordings, and the upload is kept on IA (see "Multipart part failures"). The other multipart requests (initiate, complete, abort, listings) are sent when they are handed to the connection, so their answer must come within 120 s from then; that time includes connecting (which has its own 30 s limit) and, for complete, sending its XML list of parts (about 75 bytes per part). Such a request still unanswered after 120 s is abandoned and sent again at once, spending one retry, and when the retries are gone the request fails with `upload of <item>/<key> stalled N times: no answer came within 120 s after the request was sent` (for an upload, the file fails with it). For initiate and the listings, the body of the answer is also given 120 s after its headers arrive; a body that has not arrived then is abandoned and the request sent again at once, and a body whose read fails (the connection drops mid-body) is sent again after the usual wait. Either spends one of `--retries`, and when they are gone the request fails with `<request>: the answer's body did not arrive within 120 s (after N attempts)` or `<request>: reading the answer failed: <cause> (after N attempts)`.

#### When a file is sent as multipart

Each file is sent either as a single PUT or as a multipart upload in 100 MiB parts. The choice is made before the file's first attempt, from `--multipart` and the file's size alone, and does not change afterwards:

| Setting | A file larger than the cutoff | A file at or under the cutoff |
|---|---|---|
| no flag, or `--multipart=auto` | multipart | single PUT |
| `--multipart=SIZE` | multipart | single PUT |
| `--multipart`, `--multipart=on` | multipart | multipart |
| `--no-multipart`, `--multipart=off` | single PUT | single PUT |

The cutoff is 100 MiB (104857600 bytes) with `auto`, and SIZE with `--multipart=SIZE`. "Larger than" is strict: a file of exactly 100 MiB is a single PUT by default. SIZE is a whole number of bytes, or a whole number followed by `K`, `M` or `G` (either case) for powers of 1024, with no spaces: `500M` is 524288000 bytes. `auto`, `on` and `off` are lower case only. `--multipart=0` is refused (use `--multipart=on`), and so is anything else, including a value that does not fit in 64 bits (exit 2, with a message naming the accepted forms). The value must be attached with `=` (`--multipart=500M`): in `ia-cli upload my-item --multipart big.iso` the flag has no value (`on`) and `big.iso` is a file, and in `--multipart 500M` the flag has no value and `500M` is the next argument.

A single PUT that dies on the way (its send moves no bytes for 60 s, IA does not answer within 120 s after the request was sent, or the connection fails) is sent again from byte 0 as a single PUT, spending one of its `--retries`. When they are spent the file fails with the single PUT's error: `upload of <item>/<key> stalled N times: ...` after stalls (see "Stalled uploads"), or the connection error with `(after N attempts)` after failed connections. Nothing switches to multipart on failure, for that file or for later ones. (ia-cli 0.29 and earlier continued a dead single PUT of a file over 2 MiB as multipart and switched the rest of the run; that is gone.)

Multipart is limited to large files because each multipart upload makes more catalog tasks for the item than a single PUT, and because a run that dies leaves an unfinished multipart upload on IA for each multipart file it was sending. Raise the cutoff (`--multipart=1G`) or turn multipart off (`--no-multipart`) for runs of many files near the cutoff; turn it on for every file (`--multipart`) on a link where even small single PUTs keep dying.

Memory: a multipart upload reads each part whole into memory before sending it (100 MiB, or less for the last part) and sends the parts of a file one at a time, so each file being sent as multipart holds at most 100 MiB of part data; a re-sent part reuses the same buffer. Computing the md5s reads the file in 1 MiB pieces. A single PUT streams the file. How many files are in flight at once depends on the entry point: the bare `ia-cli upload` sends one file at a time (at most 100 MiB of part data); `--spreadsheet` (and `import`) sends one file at a time per item and up to `-j` items at once (default 8, so up to 800 MiB); `--dashboard` sends the first and last file of an item alone and the files between them up to `-j` at once (default 8, so up to 800 MiB), and with `--spreadsheet --dashboard` one file at a time per item and up to `-j` items at once.

#### Resuming a multipart upload

Before sending any part, a multipart upload lists the item's unfinished multipart uploads (`GET /<item>?uploads`, the listing `ia-cli upload cleanup` shows; one request, or more if IA splits the listing into pages) and looks for ones of the same file name and checks each part IA already holds against the local file: the part number must fall within the file's parts at the current part size (100 MiB), the part's size on IA must equal the local range's size, and its ETag must equal the md5 of the local range. The md5s come from one read of the local file. Every part passes → those parts are skipped and the rest are sent under the same upload ID. Any part fails (the local file changed, the part size changed, a different file has the same name) → a fresh upload starts and the stale one is left on IA, named in a warning: `not resuming multipart upload <id>: part 1 has ETag <etag> on IA but the local range's md5 differs; it is left on IA, discard it with: ia-cli upload cleanup <item> <file> --abort`. With several unfinished uploads for the name, the newest one that passes is resumed. A listing without a part size is checked by md5 alone. A brand-new item has nothing to list, and the file starts a fresh upload. If the listing fails for good (IA refuses it, or its `--retries` are spent, a body that did not arrive or could not be read counting as a failed attempt; see "Stalled uploads"), the file fails without sending a part: a listing that could not be read is never taken for an empty one, so an upload IA holds is never silently started afresh.

An initiate request whose answer was lost (no answer within 120 s, a body that did not arrive, a dropped connection, or a 5xx) is sent again, and IA may already have created an upload for the first one. That extra upload has no parts and stays on IA under the same file name until it is used or aborted: a later run of the same file can resume into it (an upload with no parts passes the check above), `ia-cli upload cleanup <item>` lists it with 0 parts, and `ia-cli upload cleanup <item> <file> --abort` aborts it.

A rerun of the same command makes the same choice for each file, so a multipart file resumes from its parts. A file a single PUT is chosen for (at or under the cutoff, or any file with `--no-multipart`) is sent as a single PUT even when IA holds an unfinished multipart upload of it, for example one left by an earlier ia-cli's fallback, by a run with a lower cutoff, or by a `--multipart` run: the run does not list, resume or abort that upload, and says nothing about it, since it does not ask IA. `ia-cli upload cleanup <item>` lists such uploads and `ia-cli upload cleanup <item> <file> --abort` aborts one. An item whose files are all single PUTs gets no multipart request of any kind.

#### Completing a multipart upload

The skip check applies to a multipart upload as to a single PUT: the one read that gives the per-part md5s also gives the whole-file md5, and a file the item already lists with that md5 is skipped (`--clobber` uploads it anyway; `--clobber --no-verify` skips the read altogether). Each part is sent with `Content-MD5`, as a single PUT is, so a part whose bytes arrive changed is refused on receipt (`BadDigest`); `--no-verify` skips the header on parts too. Each part's md5 is also sent to IA in the completion request, and IA compares it with the part it holds before accepting the completion. The completion request carries the same item-level headers as a single PUT (`x-archive-queue-derive`, `x-archive-keep-old-version`, `x-archive-auto-make-bucket`, `x-archive-size-hint`, the metadata headers, `--header` values other than a `Content-Type` or `Content-Length`, which describe the file and not the completion's XML body), as the initiate request does, so `--no-derive`, `--no-backup` and the rest apply to a multipart upload exactly as to a single PUT. An accepted completion is the upload: the file is reported `uploaded`, `--delete-after-upload` deletes the local file then, and nothing is polled afterwards. IA assembles the object in the background, so the file may take a minute to appear in the item's listing. The result's `md5` is the local md5, as for a single PUT.

#### One completion per upload

On IA a completion is asynchronous: the completion request only queues a task, and the upload stays listed as unfinished, and accepts another completion, until that task runs. A second completion of the same upload queues a second task, which fails (the first already joined the parts) and blocks the item's later tasks until IA staff clear it. Three rules keep ia-cli from sending one:

- **A lost answer.** A completion whose outcome is unknown (no answer within 120 s, a dropped or reset connection, or a retryable answer other than `429` or IA's `503 SlowDown`) is not simply sent again. At least 30 s after it, ia-cli asks the tasks API (`/services/tasks.php`, the item's queued and finished tasks) whether IA has a task completing this upload ID. With one, the file is reported `uploaded` and nothing more is sent; with none, the completion is sent again, spending one of `--retries`. A `429` from the tasks API is waited out under the same rule as every other `429` in ia-cli (its `Retry-After`, at least 1 s, at most 3 times; a `Retry-After` above 10 minutes is not waited). If the tasks API cannot answer, the file fails without a second completion: `complete multipart: <what happened>; the completion was not sent again, because the tasks API could not say whether IA had already queued it (<error>) ... The upload is kept; rerun to resume it`. A `429` or `SlowDown` on the completion itself means IA did not act on the request, and the completion is sent again after the usual wait without asking.
- **A rerun soon after.** Before resuming an unfinished upload that holds every part of the file, ia-cli asks the tasks API the same question. An upload whose completion is already queued is not resumed, and the whole file is uploaded again as a new upload, with a warning: `not resuming multipart upload <id>: IA already queued its completion (task <n>), and completing it again would fail on IA; uploading the whole file again as a new upload`. If the tasks API cannot answer, the file fails without resuming, initiating or completing anything (`multipart upload <id> has every part of this file on IA and may already be completing, but the tasks API could not say whether IA queued its completion (<error>). It was not resumed and nothing was sent ... Rerun once the tasks API answers; `ia-cli tasks <item>` lists the item's tasks`). If the tasks API keeps failing, check that the item does not list the file, then discard the upload with `ia-cli upload cleanup <item> <file> --abort`. An upload that is still missing parts of the file as it is now was completed only if the file grew since; it is checked the same way, but when the tasks API cannot answer it is resumed anyway, with a warning, so an outage does not stop a rerun from sending the missing parts. An upload with no parts is resumed without asking.
- **Two runs at once.** On one machine, two `ia-cli` processes uploading the same file name to the same item take turns: the second waits, warning `another upload of this file to this item is running; waiting for it to finish`, until the first has completed (or failed), then resumes or starts afresh by the rule above. The turns are kept with a lock file under `uploads` in the cache directory the download connection slots use (`$IA_CACHE_DIR`, else `ia` under the platform's cache directory), one small file per item and file name, removed when the upload finishes (left in place on Windows); if that directory cannot be written, the upload goes on without the lock, with a warning. Runs on different machines are not coordinated.

#### Multipart part failures

A part of a multipart upload that fails for good does not abort the upload, because an abort tells IA to delete every part already uploaded. The upload stays on IA, and the file fails with a message that names it. When IA refused the part (`AccessDenied`, `InvalidAccessKeyId`, `MissingContentLength`, any non-retryable S3 code): `part 3 of 7 refused by IA (AccessDenied: Access Denied): multipart upload <id> is kept with 2 parts on IA; fix the cause and rerun the same command to resume, or discard it with: ia-cli upload cleanup <item> <file> --abort`. When the part's `--retries` ran out: `part 3 of 7 failed after 11 attempts (SlowDown: ...): multipart upload <id> is kept with 2 parts on IA; rerun the same command to resume, or discard it with: ia-cli upload cleanup <item> <file> --abort`. When the part's send kept dying or IA kept not answering it (see "Stalled uploads"): `part 3 of 7 stalled 11 times (no bytes were sent for 60 s, after 11 attempts): multipart upload <id> is kept with 2 parts on IA; ...`. When part 1 fails on a fresh upload the message says the upload `is kept on IA with no parts yet`. A remote name with spaces or quote characters is single-quoted in the suggested command. IA's spam rejection on a part is not a part failure: it stops the whole item, as it does for a single PUT. In `--json` output and the joblog this text is the failure message. Rerunning the same command finds the upload, skips the parts IA already holds, and sends the rest. Killing the process mid-upload has always behaved this way; the two paths now match. An unfinished upload left alone may be cleaned up by IA after 30 days or more.

```bash
# After a part failure: rerun the same command to resume from the parts already on IA ...
ia-cli upload my-item big.iso --multipart
# ... or discard the kept upload
ia-cli upload cleanup my-item big.iso --abort
```

#### Batch mode and subcommands

**`ia-cli upload --spreadsheet <FILE>`** — Batch upload from a spreadsheet file (CSV/TSV/XLSX/ODS/JSONL). Each row specifies an identifier, file path, and optional metadata. Rows sharing the same identifier are grouped into a single item upload.

For a first bulk upload, [Bulk upload, step by step](bulk-upload.md) walks through the template, the dry run, the upload and a rerun.

Required columns: `identifier`, `file`. Header names in CSV, TSV, XLSX and ODS files are case-insensitive, and so are JSONL keys, `identifier` included: `REMOTE_NAME`, `Remote_Name` and `remote_name` are the same column. A header given twice (`title` and `Title`) is refused, naming the header, since one of the two cells would be lost; write several values as `title[0]`, `title[1]`. Blank headers are not compared, but a value in a column with no name (a blank header cell, or past the end of the header row) is refused, naming the column by number and letter and the first row with a value. A metadata column whose name cannot be sent as a metadata name is refused before any upload, naming the column: a name may use letters, digits, `-`, `_` and `.` (also ``! # $ % & ' * + ^ ` | ~``), but no spaces, accented letters or other punctuation; an indexed column such as `subject[0]` is checked by its field name. An optional `REMOTE_NAME` column names the file on IA, row by row: a row with it filled in stores its file under that name, and a row without it keeps the file's name. `--remote-dir` is not applied to a spreadsheet batch. `REMOTE_NAME` is never sent as item metadata. These stop the batch before any upload: a `REMOTE_NAME` on a row whose `file` is a directory, a name that does not stay inside the item (such as `../x`), two files of one item given the same name (two rows with one `REMOTE_NAME`, a `REMOTE_NAME` equal to another row's file name, or two files with one file name in different folders and no `REMOTE_NAME`, a file inside a folder row included; the error names the item and both rows), and one file on two rows of an item with different `REMOTE_NAME` values. All other columns become metadata. When several rows share an identifier, the metadata of the first of them that has any is used, and a blank cell is no value.

A multi-value field takes indexed columns: `subject[0]`, `subject[1]`, ... Each value is sent as its own header, in ascending numeric index (`subject[2]` before `subject[10]`), whatever the column order. A row follows the rule `ia-cli metadata` applies to `-m`: a bare `subject` column is the field's list, and `subject[N]` overwrites position N or, past the end, is appended. So `subject=a` with `subject[1]=b` sends `a` and `b`, and `subject=a` with `subject[0]=x` sends only `x`. Of two columns for one position (`subject[0]` and `subject[00]`), the later in column-name order wins.

A JSONL (`.jsonl`, `.ndjson`) line is one JSON object, and its values are read by type. These rules, and the header rules above, are the same for `ia-cli upload`, `ia-cli metadata`, `ia-cli tasks submit` and `ia-cli verify` (`ia-cli collection create` refuses numbers and booleans; see its section):

| JSON value | Meaning |
|------------|---------|
| a string | the value, trimmed; a value of only spaces is no value |
| `null` | no value: a `-m` value for the field, if any, applies |
| a number or a boolean | the value as written in the file: `1.50` is sent as `1.50`, `1e3` as `1e3`, `true` as `true` |
| an array of strings | one value per element, as `subject[0]`, `subject[1]`, ... columns give |
| an object, or an array holding anything but strings | refused |

Indexed keys (`subject[0]`) take a string, a number, a boolean or `null`, not an array. A line that is not a JSON object, has no string `identifier`, or gives one key twice in different letter case is refused; a key repeated in the same letter case keeps its last value, as JSON parsers do. Every refused line, value and header in the file is reported together before any request. When a file is read only for its identifiers (`ia-cli metadata export`), only the identifier is checked.

`-m` values apply to every item. A field the row fills in (bare or indexed) replaces every `-m` value for that field, as in the Python client; `-m` fields the row leaves empty are sent as given. With `-m mediatype:texts` and a row whose `mediatype` is `audio`, that item is `audio`. An item sent with any metadata must have `mediatype` and `collection`: the required-field check looks at the item's rows merged with `-m`, so a row that leaves `mediatype` blank passes with `-m mediatype:image`. An item with no metadata at all (rows and `-m` together) is accepted only when the item already exists on archive.org, and its files are added to it; otherwise it is refused before any upload, in the dry run too.

Supports the same options as the bare command: `-m`, `--header`, `--checksum-file`, `--no-derive`, `--no-backup`, `--no-auto-make-bucket`, `--no-verify`, `--no-size-hint`, `--size-hint`, `--no-collection-check`, `--clobber`, `--delete-after-upload`, `--test-item`, `--multipart[=auto|on|off|SIZE]`, `--no-multipart`, `--retries`, `--dry-run`, `--json`.

**`ia-cli upload template <DIR>`** — Generate a template spreadsheet from a local directory, pre-filled with file paths. Edit the template to add metadata, then feed it to `ia-cli upload --spreadsheet`. Every format (CSV, TSV, XLSX, JSONL) writes the same columns: `identifier`, `file`, `REMOTE_NAME`, `mediatype`, `collection`, `title`, `creator`, `date`, `description`, `subject`, `language`. `REMOTE_NAME` is upper case because that is the name the Python client reads, so a CSV template works with both tools. (The Python client reads only CSV and matches `REMOTE_NAME` in upper case only.)

| Flag | Description |
|------|-------------|
| `<DIR>` | Directory to scan for files |
| `-o, --output <PATH>` | Output file (default: stdout). Its extension sets the format: `.csv`, `.tsv` or `.xlsx`, in any case; any other extension, or none, is refused before anything is written |
| `--format <FORMAT>` | Output format: `csv`, `tsv`, `xlsx`. Without `-o`, the format of standard output (default `csv`; `xlsx` needs `-o`). With `-o` it is not needed, and if given must match the extension |
| `--identifier-prefix <PREFIX>` | Prefix to prepend to generated identifiers |
| `--identifier-from-filename` | Generate identifiers from filenames |
| `--identifier-from-dirname` | Generate identifiers from parent directory names |
| `--json` | Output template as JSONL |

**`ia-cli upload cleanup <IDENTIFIER> [FILE]`** — List or abort incomplete multipart uploads for an item. Lists by default, with or without FILE: each unfinished upload with its upload ID, when it started, and the parts IA holds (count and bytes). Nothing is aborted unless asked, and there is no interactive prompt. An abort tells IA to delete every part already uploaded; a rerun of the upload resumes from those parts instead, so abort only what you mean to discard. An unfinished upload left alone may be cleaned up by IA after 30 days or more. An upload whose remote name ia-cli no longer sends (see "Remote file names"; earlier versions could make one with an empty segment, such as `scans//a.bin`) is named in a warning, `upload <id> is left on IA: invalid remote file name ...`, and neither listed nor aborted; the other uploads are handled as usual.

| Flag | Description |
|------|-------------|
| `<IDENTIFIER>` | Item identifier |
| `[FILE]` | Only this file's incomplete uploads (lists them; add `--abort` to abort) |
| `--abort` | Abort FILE's incomplete upload(s); requires FILE |
| `--abort-all` | Abort every incomplete upload of the item |
| `--dry-run` | Show what `--abort` or `--abort-all` would abort; abort nothing (with neither, lists) |
| `--json` | Output as JSONL: one object per upload for a listing (`key`, `upload_id`, `initiated`, `parts`, `bytes`; no lines when there are none), one per abort with `"action": "aborted"` or `"would_abort"`; an error is `{"error": {"code", "message"}}` on stderr |

#### Examples

```sh
# Upload a file to an existing or new item
ia-cli upload my-item file.pdf -m mediatype:texts -m collection:opensource

# Upload a directory, preserving structure
ia-cli upload my-item ./scans/ --keep-directories

# Upload from stdin with an explicit remote name
cat data.csv | ia-cli upload my-item - --remote-name data.csv

# Default (--multipart=auto): files over 100 MiB as multipart, the rest as single PUTs
ia-cli upload my-item ./files/

# Multipart only for files over 500 MiB
ia-cli upload my-item ./files/ --multipart=500M

# The same, with the value spelled out
ia-cli upload my-item ./files/ --multipart=auto

# Every file as multipart
ia-cli upload my-item big-video.mp4 --multipart
ia-cli upload my-item big-video.mp4 --multipart=on

# Every file a single PUT, never multipart
ia-cli upload my-item ./segments/ --no-multipart
ia-cli upload my-item ./segments/ --multipart=off

# Check which files would be multipart before uploading
ia-cli upload my-item ./files/ --multipart=500M --dry-run

# The same for a spreadsheet batch
ia-cli upload --spreadsheet batch.csv --no-multipart

# Force re-upload even if remote files match
ia-cli upload my-item ./files/ --clobber

# Batch upload from a spreadsheet
ia-cli upload --spreadsheet batch.csv

# Generate a template, edit it, then batch upload
ia-cli upload template ./files/ -o template.csv
# ... edit template.csv to add metadata columns ...
ia-cli upload --spreadsheet template.csv

# List stale multipart uploads, then abort one of them
ia-cli upload cleanup my-item
ia-cli upload cleanup my-item file.zip --abort

# Dry run — validate without uploading
ia-cli upload my-item file.pdf --dry-run

# Upload with dashboard
ia-cli upload my-item ./files/ --dashboard
```

#### Resuming uploads

Two things can resume, and they are different. A file sent as a single PUT (by default, a file of 100 MiB or less) resumes nothing: if it is interrupted, the rerun sends it again from byte 0 (the skip check spares files the item already lists with the same md5). A multipart file (larger than the cutoff, or any file with `--multipart`) resumes on a rerun from the parts IA already holds, after checking them against the local file (see "Resuming a multipart upload" above); a file sent as a single PUT resumes nothing, whatever IA holds. On top of either, `--joblog` skips whole files a previous run finished, so the same command can be rerun after an interruption; `--no-resume` turns that off. A file the joblog skips is reported as resumed: `(resumed, already uploaded)` on the console, `"status": "resumed"` in `--json`, and its own count in the summary line; it is not written to the joblog again. With `--spreadsheet`, a file the joblog records as uploaded need not still be on disk, so a spreadsheet run with `--delete-after-upload` that stopped partway can be rerun: such a row is reported as resumed with 0 bytes, and a folder row whose files were all uploaded and deleted (the folder itself is left) is passed over. A missing file the joblog does not record, and a folder that no longer exists, are still refused before any upload, and so is every missing file with `--no-resume`, and a missing file given two different `REMOTE_NAME` values. An upload of named files (not `--spreadsheet`) still requires every file to exist. `--dry-run` applies the same rule and says how many such files it leaves out.

```sh
# First run — uploads all files, logs results
ia-cli upload --spreadsheet batch.csv --joblog upload.jsonl

# Interrupted! Re-run the same command — completed files are skipped
ia-cli upload --spreadsheet batch.csv --joblog upload.jsonl

# Force re-upload everything (ignore previous successes)
ia-cli upload --spreadsheet batch.csv --joblog upload.jsonl --no-resume

# Single-item resume works the same way
ia-cli upload my-item ./files/ --joblog upload.jsonl
```

Use `ia-cli status --joblog upload.jsonl` to see a summary of completed, failed, and skipped files.

### `ia-cli verify`

Verify that local files exist on archive.org with matching checksums. Exits non-zero if any file can't be verified. Alias: `ia-cli ve`.

```bash
# Verify specific files
ia-cli verify my-item file1.pdf file2.pdf

# Verify a directory
ia-cli verify my-item ./local-files/

# Verify using pre-computed checksums (no local files needed)
ia-cli verify my-item --checksum-file md5sums.txt

# Use SHA-1 instead of MD5
ia-cli verify my-item ./files/ --checksum-type sha1

# Require exact filename match (default: hash-only)
ia-cli verify my-item ./files/ --match-names

# Filter remote files to match against
ia-cli verify my-item ./files/ --glob '*.pdf'
ia-cli verify my-item ./files/ --source original

# Batch verify from upload spreadsheet
ia-cli verify --spreadsheet upload.csv

# Gate a script on verification
ia-cli verify my-item ./files/ -q && ./post-upload.sh
```

#### Verification modes

**Hash-only (default):** For each local file, computes its hash and searches for *any* remote file with a matching hash. Reports the matched remote filename if it differs from the local name. This mode answers "is my content on archive.org?"

**Match-names (`--match-names`):** Finds the remote file by name, then compares hashes. Reports `mismatch` if the name matches but hashes differ, `missing` if no remote file has that name. Use this when filename accuracy matters.

#### Hash algorithms

Supports `md5` (default), `sha1`, and `crc32` via `--checksum-type`. When using `--checksum-file`, the algorithm is auto-detected from hash length (32 chars = MD5, 40 chars = SHA-1). CRC32 in GNU format requires explicit `--checksum-type crc32` due to length ambiguity.

Checksum files support both GNU (`hash  filename`) and BSD (`ALG (filename) = hash`) formats. In the GNU format the character after the hash and one space is the mode flag: `*` for binary mode, as `md5sum -b` writes (`hash *filename`), or a space for text mode. It is not part of the name, so `hash *a.pdf` names `a.pdf` and `hash  *a.pdf` names `*a.pdf`. The same rule applies to `ia-cli upload --checksum-file`.

Digests may be in upper or lower case (`CertUtil` and `Get-FileHash` write uppercase); they are compared in lowercase, as IA reports them. This holds for checksum files and for the spreadsheet hash column.

#### Spreadsheet mode

`--spreadsheet` accepts the same CSV/TSV/XLSX/ODS/JSONL format as `ia-cli upload --spreadsheet`. Requires `identifier` and `file` columns. Optional hash columns (`md5`, `sha1`, `crc32`) skip local file hashing. Other columns are ignored.

An item that cannot be verified at all, for example because its metadata cannot be read, does not stop the run: each of its rows is reported with status `error` and the reason, the other items are verified and reported as usual, in spreadsheet order, and the exit code is 1. With `--json` those rows are JSON lines on stderr, as every `error` result is. With `-q`, which drops the per-file lines, such an item is still named on stderr as `error: <identifier>: <reason>`; `-qq` prints nothing. Up to 0.37.0 the first such item ended the command with one error line and no results for any item.

```bash
# Same spreadsheet used for upload works for verification
ia-cli upload --spreadsheet upload.csv
ia-cli verify --spreadsheet upload.csv
```

#### Output modes

Console (default) shows per-file status with icons, JSON (`--json`) outputs JSONL, and quiet (`-q`) suppresses output for scripting. Exit code is always 0 (all verified) or 1 (any failure).

### `ia-cli tasks`

Manage Internet Archive catalog tasks: list, submit, view logs, rerun failed tasks, and check rate limits. Alias: `ia-cli ta`.

```sh
ia-cli tasks [IDENTIFIER] [OPTIONS]
```

`--json` may also go before a subcommand name (`ia-cli tasks --json log 1234567`), and `--cmd`, `--color` and `--submitter` before `rerun`, where they select the failed tasks to rerun; they are used as if given after it. The other listing filters, and an identifier, given before a subcommand name are refused before any request, with an error naming each one (the JSON error on stderr with `--json` on either side). So are `--cmd`, `--priority`, `--args` and `-p` before `submit`, where those options say what to submit. An option that takes one value may be given on one side only.

#### Listing tasks (bare command)

By default, `ia-cli tasks` shows your queued/running tasks. When given an identifier, it shows both active and completed tasks for that item.

| Flag | Description |
|------|-------------|
| `[IDENTIFIER]` | Item identifier (shows catalog + history for that item) |
| `--cmd <CMD>` | Filter by task command (e.g. `derive.php`) |
| `--submitter <EMAIL>` | Filter by submitter email |
| `--server <SERVER>` | Filter by server name |
| `--priority <N>` | Filter by priority |
| `--args <ARGS>` | Filter by args (supports wildcards `*`/`%`) |
| `--color <COLOR>` | Filter by status color: `green` (queued), `blue` (running), `red` (error), `brown` (paused) |
| `--task-id <ID>` | Filter by specific task ID |
| `--since <DATE>` | Show tasks submitted after this date/time |
| `--before <DATE>` | Show tasks submitted before this date/time |
| `--limit <N>` | Cap number of results returned |
| `--active-only` | Only show active tasks (mutually exclusive with `--completed-only`) |
| `--completed-only` | Only show completed tasks (requires identifier or task_id) |
| `--no-summary` | Hide the summary counts header |
| `-p, --parameter <K=V>` | Raw API parameter (repeatable) |
| `--json` | Output as JSONL |

```sh
# List your pending tasks
ia-cli tasks

# List tasks for an item (active + completed)
ia-cli tasks my-item

# Filter by command
ia-cli tasks --cmd derive.php

# Show only running tasks
ia-cli tasks --color blue

# Show only completed tasks for an item
ia-cli tasks my-item --completed-only

# Show a specific task
ia-cli tasks --task-id 101247325

# Filter by date range
ia-cli tasks --since "2026-03-01" --before "2026-03-10"

# JSON output for piping
ia-cli tasks --json
```

#### `ia-cli tasks submit`

Submit a new task to the Tasks API.

```sh
ia-cli tasks submit [IDENTIFIER] --cmd <CMD> [OPTIONS]
```

| Flag | Description |
|------|-------------|
| `[IDENTIFIER]` | Item identifier (omit for batch mode) |
| `--cmd <CMD>` | Task command (e.g. `derive`, auto-appends `.php` if needed). Required unless `--spreadsheet` is used. |
| `--args <K=V>` | Task arguments (repeatable) |
| `--comment <TEXT>` | Explanation for why the task is being submitted |
| `--priority <N>` | Task priority (-10 to 10, default: 0) |
| `--reduced-priority` | Submit at reduced priority to avoid rate-limiting |
| `--wait` | Poll until the task completes. Accepted only when one task is to be submitted (one identifier, or a spreadsheet with one row left after resume); with more it is refused before any request. A task that fails (error state) ends the wait with `task <id> failed (error state); see ia-cli tasks log <id>` and exit code 1; with `--json`, its catalog entry is printed first |
| `--wait-interval <SECS>` | Initial poll interval in seconds (default: 2, at least 1; `0` is refused; exponential backoff, capped at 60 s; a larger value starts at 60). A poll answered with `429` waits the response's `Retry-After` (or the poll interval when it has none) and polls again; it does not end the wait, so a server that keeps answering `429` keeps it going |
| `--max-retries <N>` | Max resends after a `429` (default: 10). Each waits under the 429 rule (see "Rate limiting (429)") |
| `--itemlist <PATH>` | Batch mode: file with one identifier per line |
| `--search <QUERY>` | Batch mode: submit task to all matching items |
| `--search-parameter <K=V>` | Extra search parameters for `--search` (`key:value` or `key=value`, repeatable; e.g. `--search-parameter sorts='addeddate desc'`). Note: `-p` is a raw *task* parameter, not a search parameter. |
| `--spreadsheet <PATH>` | Batch mode: submit tasks from a spreadsheet. Required columns: `identifier`, `cmd`. Optional: `comment`, `priority`. Task arguments use `args.` prefix (e.g. `args.remove_derived`). In JSONL, `priority` may be a number (`-5`) or a string (`"-5"`). |
| `-p, --parameter <K=V>` | Raw API parameter (repeatable); applies to every task, spreadsheet rows included. Not part of the job log's task key |
| `--dry-run` | Print what would be submitted without sending |
| `--json` | Output as JSON |

```sh
# Submit a derive task
ia-cli tasks submit my-item --cmd derive

# Submit with a comment
ia-cli tasks submit my-item --cmd make_dark --comment "curation request"

# Submit to multiple items from a file
ia-cli tasks submit --cmd derive --itemlist items.txt --comment "re-derive"

# Submit to items from a search query
ia-cli tasks submit --cmd derive --search "collection:nasa" --comment "re-derive all"

# Submit with custom args
ia-cli tasks submit my-item --cmd derive --args remove_derived="*.jpg"

# Submit and wait for completion
ia-cli tasks submit my-item --cmd derive --wait

# Batch submit from a spreadsheet
ia-cli tasks submit --spreadsheet jobs.csv

# Record submissions; a rerun skips the tasks already accepted
ia-cli tasks submit --cmd derive --itemlist items.txt --joblog derive.jsonl
```

##### Job log

With `--joblog <PATH>`, each task is recorded as soon as its submission finishes, in every mode (one identifier, `--itemlist`, `--search`, `--spreadsheet`), so a run that is killed keeps a record of every task IA accepted before it stopped. `op` is `task-submit`, `item` the identifier, and `status` `ok` or `error` with the message. `file` names the task: the command as sent (`.php` appended when missing), followed, when the task has arguments, by a space and the arguments as a JSON object with sorted keys, for example `derive.php {"remove_derived":"*.jpg"}`. `--wait` does not change the entry: a task accepted and then failed while waited on is recorded `ok`.

A rerun with the same `--joblog` skips a task when the log has an `ok` entry with the same item and `file`, printing `resuming: skipping <n> already-submitted task(s) from joblog` unless `-q`. So a failed `make_dark` row is retried even when a `derive` row for the same item succeeded, and a log from a `--cmd derive` run does not stop a later `--cmd make_dark` run. Each `ok` entry covers one row: of two identical spreadsheet rows where one failed, the rerun skips one and submits the other. The joblog cannot tell such rows apart, so the earliest rows in the spreadsheet are the ones skipped; when identical rows differ in comment, priority or `-p`, the row submitted again may carry the values of the row that was accepted. The comment, priority, `--reduced-priority` and `-p` values are not compared, and neither is a `comment` argument (`--args comment=...` or an `args.comment` column, sent as the same field as `--comment`): a rerun with a reworded comment does not submit the task again. When every task is already recorded, the command prints that line and exits 0; with `--wait` it exits 1 instead, since there is no task of this run to poll (check the task with `ia-cli tasks <identifier>`). `--no-resume` submits every task. `ia-cli status --joblog <PATH>` counts and lists each task separately, by its latest entry; identical rows are one task there, shown with whichever result was recorded last.

A job log written by version 0.30.0 or earlier records no task (`file` is empty) and only for batches. Such an `ok` entry still skips every task for its item, as it did then, so an older log never causes a task to be submitted twice; use `--no-resume`, or a new log, to submit another command to those items.

#### `ia-cli tasks log`

Fetch and display the execution log for a task.

```sh
ia-cli tasks log <TASK_ID> [OPTIONS]
```

| Flag | Description |
|------|-------------|
| `<TASK_ID>` | Task ID (integer) |
| `--json` | Output as JSON |

```sh
# View a task log
ia-cli tasks log 1234567

# Save a task log to a file
ia-cli tasks log 1234567 > task.log

# Output as JSON
ia-cli tasks log 1234567 --json
```

#### `ia-cli tasks rerun`

Rerun failed tasks. Accepts task IDs as arguments, from stdin, or via query filters.

```sh
ia-cli tasks rerun <TASK_ID>... [OPTIONS]
```

| Flag | Description |
|------|-------------|
| `<TASK_ID>...` | Task IDs to rerun (use `-` for stdin) |
| `--cmd <CMD>` | Rerun all failed tasks matching this command |
| `--color <COLOR>` | Filter by status color (default: `red` when using query filters) |
| `--submitter <EMAIL>` | Filter by submitter |
| `--identifier <ID>` | Filter by identifier |
| `--max-retries <N>` | Max resends of each rerun request after a `429` (default: 3). Each waits under the 429 rule (see "Rate limiting (429)") |
| `--json` | Output as JSON |

```sh
# Rerun a single failed task
ia-cli tasks rerun 1234567

# Rerun multiple tasks
ia-cli tasks rerun 1234567 1234568 1234569

# Rerun all failed derive tasks
ia-cli tasks rerun --cmd derive.php

# Rerun from a pipeline
ia-cli tasks --cmd derive.php --color red --json | ia-cli tasks rerun
```

#### `ia-cli tasks rate-limit`

Check task submission rate limits.

```sh
ia-cli tasks rate-limit [CMD] [OPTIONS]
```

| Flag | Description |
|------|-------------|
| `[CMD]` | Task command to check (default: `derive.php`, auto-appends `.php`) |
| `--json` | Output as JSON |

```sh
# Check derive rate limits (default)
ia-cli tasks rate-limit

# Check a specific command
ia-cli tasks rate-limit make_dark

# JSON output
ia-cli tasks rate-limit --json
```

### `ia-cli account`

Look up, lock or unlock archive.org accounts. The account API is admin-only. Alias: `ia-cli ac`.

```sh
ia-cli account [OPTIONS] <USER>
ia-cli account [OPTIONS] --itemlist <FILE>
... | ia-cli account [OPTIONS]
```

`USER` is an email address, a screen name, or an item name (which starts with `@`). A list of accounts, one per line, comes from `--itemlist` or standard input (see "Bulk input").

#### Flags

At most one action flag may be given. With none, the command prints the whole account.

| Flag | Description |
|------|-------------|
| `<USER>` | Account: an email address, a screen name, or an `@`item name |
| `-g, --get-email` | Print the account's canonical email address (`canonical_email`) |
| `-s, --get-screenname` | Print the account's screen name |
| `--get-itemname` | Print the account's item name |
| `--is-locked` | Print `true` or `false` |
| `-L, --lock` | Lock the account |
| `-u, --unlock` | Unlock the account |
| `--comment <TEXT>` | Comment recorded with the lock or unlock; requires `--lock` or `--unlock`. An empty comment is not sent |
| `--itemlist <FILE>` | Read accounts from `FILE`, one per line; `-` reads standard input. Cannot be combined with `USER` |
| `--dry-run` | Print how each account would be looked up and what would be done; send nothing |
| `--json` | Output one JSON object per account on stdout |

The global `-j/--jobs` (default 2 for this command), `--joblog` and `--no-resume` apply; see "Bulk input" and "Job log".

`--get-itemname`, `--is-locked` and `--comment` have no short form: `-i`, `-l` and `-c` are the global `--insecure`, `--log` and `--config-file`.

#### Lookup type

The lookup field is chosen from the form of `USER`:

1. A value that starts with `@` is an item name.
2. Otherwise, a value shaped like an email address is an email address: a local part of letters, digits and `_ . + -`, one `@`, then two or more dot-separated labels of letters, digits and `-` (not starting or ending with `-`), the last two or more letters.
3. Anything else is a screen name.

There is no flag to force a lookup type. A screen name shaped like an email address is looked up as an email address; its `@`item name reaches the same account.

Every answer is checked to be the account asked for, ignoring letter case: an email lookup must match the account's `email` or `canonical_email`, a screen-name lookup its `screenname`, an item-name lookup its `itemname`. A mismatch fails with `lookup answered with a different account`.

#### Credentials and host

Requests carry the `logged-in-user` and `logged-in-sig` cookies from the `[cookies]` section of the config file, which `ia-cli config login` writes. S3 keys are not sent. Without both cookies the command stops before any request.

The cookies are sent only over https to `archive.org` or a subdomain of it, or to a loopback address (`localhost`, `127.0.0.1`, `[::1]`, any port, http allowed). With any other `-H` host, with `--insecure` on a non-loopback host, or with a user name or password in the host, the command stops before any request. A 429 pauses every worker under the 429 rule (see "Rate limiting").

#### Requests

- A lookup is one `POST /services/xauthn/?op=info`.
- `--lock` and `--unlock` look the account up first, then send `POST /services/xauthn/?op=lock_unlock` with the item name the lookup returned: two requests per account. The lock or unlock is sent whatever the account's current state.
- Redirects are not followed; a 3xx answer is an error.
- A 429 pauses every worker and sends the same request again (see "Rate limiting").
- A 5xx is not retried. A lock answered with a 5xx may still have been applied; look the account up with `--is-locked` before sending it again.

#### Output

| Action | Human output (stdout) |
|--------|-----------------------|
| none | the account's `values` object as indented JSON |
| `--get-email`, `--get-screenname`, `--get-itemname` | the value |
| `--is-locked` | `true` or `false` |
| `--lock`, `--unlock` | `<USER>: locked` or `<USER>: unlocked` |

With a list, each stdout line starts with its input line, so results match input: `<line>: <value>`, `<line>: true`, `<line>: locked`, `<line>: locked (same account as <other line>)`, and with no action flag `<line>: <values as one line of JSON>`. Results print as each account finishes, not in input order.

Errors print `error: <line>: <message>` on stderr. `-q` drops the lock and unlock lines; `-qq` also drops error lines. Read values print at every quiet level, since they are the output. After a list of more than one account, `<n> succeeded, <m> failed` follows on stderr, except with `--json` or `-qq`. The command exits 1 when any account failed, else 0, at every quiet level.

With `--json`, stdout carries one compact object per account:

```json
{"account":"person@example.com","lookup":"email","action":"get-email","status":"ok","canonical_email":"person@example.com","elapsed_ms":12}
{"account":"@example-user","lookup":"itemname","action":"lookup","status":"ok","values":{"…":"…"},"elapsed_ms":9}
{"account":"example-user-1","lookup":"screenname","action":"is-locked","status":"ok","locked":false,"elapsed_ms":8}
{"account":"example-user-1","lookup":"screenname","action":"lock","status":"ok","itemname":"@example-user-1","response":{"…":"…"},"elapsed_ms":20}
{"account":"@example-user-1","lookup":"itemname","action":"lock","status":"ok","itemname":"@example-user-1","same_as":"example-user-1","elapsed_ms":20}
{"account":"nobody@example.org","lookup":"email","action":"lock","status":"error","error":{"code":"account_api_error","message":"account API error for nobody@example.org: account not found","account":"nobody@example.org"},"elapsed_ms":7}
```

`action` is one of `lookup`, `get-email`, `get-screenname`, `get-itemname`, `is-locked`, `lock`, `unlock`. `response` is the server's answer to the lock or unlock, as JSON, or as a JSON string when the answer is not JSON. `same_as` marks a line whose account another line already locked or unlocked in this run (see "Several lines for one account"); such a record has no `response`. The command exits 1 after the last object when any account has `"status":"error"`. Errors that stop the command before any account (missing cookies, a host the cookies may not go to, no account given, an empty `USER`, an unreadable or empty list) print `{"error": {"code": "...", "message": "..."}}` on stderr and exit 1.

| Error code | Cause |
|------------|-------|
| `auth_error` | cookies missing; host not archive.org or loopback |
| `http_error` | a redirect, or another non-2xx answer (the message is the response body) |
| `account_api_error` | account not found, an answer that is not JSON, a different account in the answer, a field the action needs missing, no usable item name, or a refused lock or unlock |
| `network` | connection failure |
| `invalid_argument` | no account given, an empty `USER`, `--itemlist -` with a terminal on standard input, or a list with no accounts in it |
| `io` | the `--itemlist` file, standard input or the job log could not be read |

#### Bulk input

Without `USER`, the accounts come from `--itemlist <FILE>`, or else from standard input when it is not a terminal. `--itemlist -` reads standard input too (as does `--itemlist /dev/stdin`, the form other commands document); with a terminal on standard input it fails with `--itemlist - needs standard input from a pipe or file`. With no source at all the command fails with `no account given: pass USER, --itemlist <FILE>, or pipe accounts on standard input`; an empty or blank `USER` fails with `USER is empty`. As with other commands, a job runner that leaves standard input open as a pipe makes a command with no `USER` wait for it.

A byte-order mark at the start of the list is removed. Each line is trimmed. Blank lines and lines starting with `#` are skipped, and a line repeated exactly is run once. Lines are not checked as item identifiers, so email addresses with `+` and screen names with spaces are kept. A list that names no account fails with `no accounts found in <FILE>` (or `standard input`).

Accounts run concurrently, `--jobs` at a time, default 2. Every form runs the same code for each account: a positional `USER` is a list of one, printed in the single-account form.

#### Several lines for one account

`Person@Example.com`, `person@example.com`, `example-user` and `@example-user` can all name one account. With `--lock` or `--unlock`, requests are shared within a run by the item name each lookup returns, compared exactly as the server returns it (every spelling of one account looks up to the same item name; two item names that differ only in letter case are two accounts): the first line to reach the lock sends it, and later lines for the same item name wait for that result and report it as their own, with `(same account as <first line>)` in human output and `same_as` in JSON. One account gets one lock request and one comment per run. If that request fails, every line for the account fails with its error. Every line is still looked up. Read actions share nothing; each line gets its own lookup.

#### Dry run

`--dry-run` sends nothing, not even the lookup, and does not need the cookies or check the host. It works with every action, so a list can be checked for how each line will be looked up:

```
dry-run person@example.com: lock (lookup by email), comment "spam"
dry-run @example-user: lock (lookup by itemname)
```

The comment is shown for a lock or unlock when it is not empty, in double quotes with quotes, backslashes and control characters escaped (`"say \"hi\"\nnext"`), so it stays on one line. Then, unless `-qq`, `dry-run: would lock 2 account(s), nothing sent` on stderr. With `--json`, each account is `{"account":"…","lookup":"…","action":"…","status":"dry_run","comment":"…","dry_run":true}` (`comment` only when shown) and there is no footer. A dry run writes nothing to the job log, but applies its resume skip first, so it shows what a resumed run would do.

#### Job log

Only `--lock` and `--unlock` use `--joblog`; with a read action it is ignored, neither read nor written. Each account is recorded as it finishes: `op` is `account-lock` or `account-unlock`, `item` the input line, `file` empty, and `status` `ok` (with `bytes` 0 and `elapsed_ms`) or `error` with the message. When a lock or unlock request was sent for the line, the entry also has `itemname`, the item name the request was sent with, and `comment`, the `--comment` it carried (absent when no comment was given; an empty comment is not sent). Both are recorded when the request then failed. A line whose lookup failed, or returned no item name starting with `@`, sends no lock or unlock and has neither. A line that shared another line's request gets its own entry with that request's status, item name and comment, so lines that named the same account show the same `itemname`. Resume reads only `op`, `item` and `status`, so a job log written before `itemname` and `comment` were recorded resumes the same way.

A rerun with the same `--joblog` skips a line when its latest entry among `account-lock` and `account-unlock` is `ok` and has the op of this run, printing `resuming: skipping <n> account(s) already done in joblog` on stderr unless `-q`. Lines that failed run again. So a lock list rerun after the same lines were unlocked through the same job log locks them again, and an unlock run is not skipped because of an earlier lock. When every line is already done, the command prints that line and exits 0. `--no-resume` runs every line.

Resume works per input line; sharing a lock works per account, and only within one run. A rerun with the same job log skips only the lines it records, as written: a different spelling of an account that is already locked (`@example-user` after `person@example.com`) is a new line, so it is looked up and sends another lock, with its comment.

Each entry is written before the account's result is printed, so a lock the server accepted is recorded even when the output pipe closes.

Keep one job log per action. `ia-cli status --joblog <PATH> --failed-items` lists lines that never succeeded without looking at `op`, so a log that mixes locks and unlocks reports them together.

An interruption can send a lock twice. A Ctrl-C while a lock request is in flight, or a failure after the server may already have acted (a `5xx`, a read timeout), leaves no `ok` entry, so a rerun sends that lock again, with its comment.

#### Rate limiting

A `429` on a lookup or a lock pauses every worker for the wait the 429 rule gives (see "Rate limiting (429)" under "Retry waits": the server's `Retry-After`, or 1 s plus the standard schedule's draw when it has none, never under 1 second), printing `Rate limited. Pausing all workers for <n>s...` on stderr once per pause, then sends the same request again. Each request is resent at most 10 times; past that, that account fails with `rate limited (retry after Ns)`. A `Retry-After` over 10 minutes stops the run (see "Rate limiting (429)"). A `429` on the lock repeats only the lock, not the lookup. `ia-cli metadata modify` and `ia-cli metadata import` pause their workers the same way.

#### Examples

```sh
# Print an account as JSON
ia-cli account person@example.com

# Print the item name of a screen name
ia-cli account example-user --get-itemname

# Check whether an account is locked
ia-cli account @example-user --is-locked

# Lock an account with a comment
ia-cli account person@example.com --lock --comment "spam"

# Unlock an account, one JSON object on stdout
ia-cli account @example-user --unlock --json

# Check how each line of a list would be looked up, sending nothing
ia-cli account --itemlist accounts.txt --lock --dry-run

# Lock every account in a list, recording each in a job log
ia-cli account --itemlist accounts.txt --lock --comment "spam" --joblog lock.jsonl

# Print whether each piped account is locked, four at a time
cat accounts.txt | ia-cli account --is-locked -j 4
```

### `ia-cli collection`

Manage Internet Archive collections.

#### `ia-cli collection create`

Create a new collection item on Internet Archive via S3. Only the identifier and parent collection are required. Title, description, and subject are recommended but optional.

```sh
ia-cli collection create <IDENTIFIER> --collection <COLL> [OPTIONS]
ia-cli collection create --spreadsheet <FILE> [OPTIONS]
```

| Flag | Description |
|------|-------------|
| `<IDENTIFIER>` | Collection identifier (3-100 chars, alphanumeric + `._-@`) |
| `-C, --collection <COLL>` | Parent collection identifier (required without `--spreadsheet`; with it, the parent of rows that have no `collection` column) |
| `-t, --title <TITLE>` | Collection title |
| `-D, --description <DESC>` | Collection description |
| `-s, --subject <SUBJ>` | Subject/topic |
| `-I, --image <PATH>` | Path to collection cover image |
| `-m, --metadata <K:V>` | Additional metadata (repeatable) |
| `--spreadsheet <FILE>` | Create one collection per row of a file (CSV with a header row, TSV, XLSX, ODS, JSONL); conflicts with `<IDENTIFIER>` |
| `--dry-run` | Validate and show full details without sending any request; with `--json`, `metadata` shows a field given more than once as an array of its values |
| `--json` | Output as JSON |

```sh
# Minimal collection (identifier + parent only)
ia-cli collection create my-collection --collection opensource

# Recommended: include title, description, subject
ia-cli collection create my-collection \
    --title "My Collection" \
    -D "A collection of things" \
    --subject "things" \
    --collection opensource

# With an image and extra metadata
ia-cli collection create my-collection \
    --title "My Collection" \
    -D "A collection of things" \
    --subject "things" \
    --collection opensource \
    --image logo.png -m hidden:true

# Dry run (shows full metadata details)
ia-cli collection create my-collection \
    --collection opensource --dry-run
```

A create always sends its request and reports the server's answer; it does not first check whether the identifier exists. With `--image`, the image is sent even when the item already holds an identical one.

##### Many collections from one file

`--spreadsheet <FILE>` creates one collection per row. It reads the files `ia-cli upload --spreadsheet` reads, chosen by extension: `.csv` (with a header row), `.tsv`, `.xlsx`, `.ods`, `.jsonl` or `.ndjson`, one JSON object per line. Header names are case-insensitive and a blank cell is no value. In a CSV, TSV, XLSX or ODS file a row whose `identifier` cell is blank is skipped, as in the other `--spreadsheet` commands, and a header given twice is refused, as is a value in a column with no name (a blank header cell, or past the end of the header row), naming the column and row. Standard input is not read.

JSON lines are read by value type. JSON keys are case-insensitive, `identifier` included.

| JSON value | Meaning |
|------------|---------|
| a string | the value (an empty string is no value) |
| `null` | no value: the command-line value, if any, applies |
| an array of strings | one value per element, as `subject[0]`, `subject[1]`, ... columns give; `[]` is no value |
| a number, a boolean, an object, or an array holding anything but strings | refused |

`image` and indexed keys (`subject[0]`) take a string or `null` only. String values are trimmed, so a value of only spaces is no value. A line that is not a JSON object, has no string `identifier`, or gives one key twice in different letter case is refused; a key repeated in the same letter case keeps its last value, as JSON parsers do. Refused lines and values are reported with the other problems below, before any request; write numbers and booleans as strings (`"1942"`, `"true"`).

| Column | Meaning |
|--------|---------|
| `identifier` | The new collection's identifier (required) |
| `collection` | The parent collection; required on every row unless `--collection` is given |
| `image` | Path to a cover image, relative to the current directory; one path per row (`image[0]` is refused) |
| any other column | Metadata, as `-m KEY:VALUE` gives it (`title`, `description`, `subject`, ...); `subject[0]`, `subject[1]`, ... give several values, as in `ia-cli upload --spreadsheet` |

Each row gets what a single `ia-cli collection create` applies: `mediatype=collection` (a `mediatype` column is dropped), derive disabled, and the image stored as `<identifier>_itemimage.<ext>`.

`--collection`, `--title`, `--description`, `--subject`, `--image` and `-m` apply to every row. A field a row fills in replaces every command-line value for that field, for that row only; a field the row leaves blank or does not have keeps the command-line values. So `--collection opensource` gives every row that parent, and a row with its own `collection` cell uses that one instead. This is the rule `ia-cli upload --spreadsheet` applies between `-m` and a row.

Every row is checked before the first request, and every problem is reported in one error that names the identifiers: an invalid identifier, an identifier on more than one row, a row with no parent collection, an image that does not exist, is not a file, or has no extension, and a column name that cannot be sent as metadata. Nothing is sent if any row fails these checks. S3 keys are checked once, before the first request.

Rows run concurrently up to the global `-j/--jobs` (default 8). A failed row does not stop the others. Each created row prints `created: <url>` on stdout (dropped at `-q`), each failed row `error: <identifier>: <message>` on stderr (dropped at `-qq`), and, for more than one row, `<n> created, <m> failed` on stderr at the end. The exit status is 1 if any row failed.

With `--json`, stdout has one object per row: a created row is the object a single create prints, `{"identifier", "status", "url"}`; a failed row is `{"identifier", "error": {"code", "message", ...}}`. An error that stops the whole command, such as a failed check, is `{"error": {...}}` on stderr.

`--dry-run` checks every row the same way, sends nothing (not even for a row with an image) and needs no keys. It prints each row as a single dry run does, then `dry-run: would create <n> collection(s), nothing sent` on stderr.

`--joblog <PATH>` records each row as it finishes: `op` is `collection-create`, `item` the identifier, `file` empty, and `status` `ok` or `error` with the message. A rerun with the same `--joblog` checks every row again, then skips the identifiers whose latest entry is `ok`, printing `resuming: skipping <n> collection(s) already created in joblog`; failed rows run again. `--no-resume` runs every row. `ia-cli status --joblog <PATH> --failed-items` lists the identifiers that failed. A collection created without an image is one PUT that is not retried within the run; a row refused for load (`SlowDown`) or a dropped connection fails, and the rerun with the job log sends it again. The single form ignores `--joblog`.

```sh
# collections.csv:
#   identifier,title,description
#   example-series-1,Series 1,Photographs from series 1
#   example-series-2,Series 2,Photographs from series 2
ia-cli collection create --spreadsheet collections.csv --collection opensource -m hidden:true

# Check every row without sending anything
ia-cli collection create --spreadsheet collections.jsonl --dry-run

# Record each row; rerun the same command to retry the rows that failed
ia-cli collection create --spreadsheet collections.csv --joblog create.jsonl
```

### `ia-cli speedtest`

Measure download and upload speed between this machine and the Internet Archive's S3 endpoint (`s3.us.archive.org`), so a person can see what the machine where their `ia-cli` jobs run can move. The test uses the endpoint IA-S3 provides for this (`https://s3.us.archive.org/?bw`), which also serves a browser version of the same test.

```sh
ia-cli speedtest [--no-download] [--no-upload] [--json]
```

Download runs first, then upload, about 15 seconds each. Each direction starts with a 250,000-byte request and sizes each next request from the measured rate, up to eight times the last one, to fill the time left; the reported rate is that of the completed request that moved the most bytes. Rates are in decimal units: 1 MB = 1,000,000 bytes = 8 megabits.

**Timing.** The two directions are timed as the browser version times them. A download is timed from the server's answer (the response headers) to its last byte. An upload is timed from the start of the request to the server's answer, so it includes opening the connection (TCP and TLS), which every request does: the test uses a new connection for each request, as the endpoint closes its connection after each answer it was seen to give. This makes the upload number slightly lower and the download number slightly higher than the same link would show timed alike; on the largest request, which runs for seconds, the connection setup is a small share of the time. `--json` lists every request's time, and for uploads the server's own time (`server_seconds`), which leaves the connection setup out.

**Limits.** A run moves at most 1 GB (1,000,000,000 bytes) in all: half to each direction when both run, all of it to one direction when the other is skipped. Every request, retries included, is counted against this before it is sent; the limit is fixed and no option changes it. On a link faster than about 33 MB/s (267 Mbit/s) the limit, not the 15 seconds, ends the direction, and the largest request then runs for a few seconds.

**One connection.** The test uses one connection at a time, as the browser version does. `ia-cli download` uses several connections per file, so it can download faster than this number; the download number is the path to IA's S3 host on one connection, not a prediction of `ia-cli download` speed.

**Credentials.** None are sent. The User-Agent carries the access key when one is configured, as on every `ia-cli` request.

**Errors.** A `429` or `5xx` answer, a connection that fails, and an answer of the wrong length are retried up to twice, waiting for the server's `Retry-After` when it gives one and otherwise for the standard backoff (see "Retry waits"). A `Retry-After` over 60 seconds ends that direction with an error that names the wait, instead of holding the test for minutes. Other `4xx` answers and redirects are not retried. A request still running after 30 seconds of transfer in its direction is cut off. If no request completed, a cut-off download's partial rate is reported and marked as cut off; a cut-off upload gives no rate, since only the server's answer says how much of it arrived, and the direction fails with an error saying the uplink was too slow to measure (or the server stopped reading). The human output marks a cut-off result "cut off at 30 s". A direction with no result after 30 seconds of transfer, or after 120 seconds in all, retry waits included, fails. Ctrl-C stops the test at once and prints what completed.

**Progress.** While the test runs, stderr shows one bar per direction, in the colours and bar style of `ia-cli download` and `ia-cli upload`: the direction, a bar that fills with the time the direction has run against its 15 seconds (it never goes back; it stays full if the last request runs past them), the bytes moved so far in the direction, the rate over the last two seconds, and the time. Bytes and rates are in the decimal units of the result. The download bar stays, finished, above the upload bar; both are cleared before the result is printed. None is drawn with `--json` or `-q`, or when stderr is not a terminal.

The command exits 0 when every direction that ran produced a rate, and 1 otherwise; a failed direction's error is shown in its place in the output.

#### Flags

| Flag | Description |
|------|-------------|
| `--no-download` | Skip the download test (for example on a metered downlink) |
| `--no-upload` | Skip the upload test (for example on a metered or slow uplink) |
| `--json` | Output the result as one JSON object |

`-H/--host` sends the test to another host: `archive.org` becomes `s3.us.archive.org`, any other host is used as given.

#### Output

```
Server:    s3.us.archive.org
Download:  12.31 MB/s (98.5 Mbit/s), 183,500,000 bytes in 14.91 s, one connection
Upload:    4.12 MB/s (33.0 Mbit/s), 61,000,000 bytes in 14.80 s, one connection
```

With `--json`, stdout is one object: `host`, `connections`, `interrupted`, `total_bytes`, and a `download` and an `upload` object for the directions that ran. Each direction has `bytes_per_second`, `bytes`, `seconds` and `cut_off` for its result (upload adds the server's own `server_bytes` and `server_seconds`), `total_bytes` counted against the limit, and `requests`, every request with `requested`, `bytes`, `seconds` and `outcome` (`ok`, `failed` or `cut_off`). A direction that failed has an `error` object (`code`, `message`) instead of a rate; the same errors are written to stderr as `{"error": {...}}`. An interrupted run sets `interrupted` and writes the `interrupted` error.

#### Examples

```sh
# Measure download and upload speed
ia-cli speedtest

# Measure upload speed only
ia-cli speedtest --no-download

# Machine-readable result, every request included
ia-cli speedtest --json
```

### `ia-cli config`

Configure Internet Archive credentials and settings.

```sh
ia-cli config <SUBCOMMAND>
```

#### Subcommands

| Subcommand | Description |
|------------|-------------|
| `login` | Log in to archive.org and save credentials |
| `show` | Print current configuration as JSON |
| `check` | Validate stored S3 credentials; exit 1 if archive.org rejects them or cannot be reached |
| `whoami` | Show the account the S3 keys belong to (screenname, email, itemname) |
| `print-cookies` | Print cookies in Netscape format |
| `print-auth` | Print the Authorization header for S3 API requests |

`check` and `whoami` send one `GET /services/user.php?op=whoami` authenticated with the S3 keys only (no cookies). Any valid key pair is accepted; no account privileges are needed. The email shown is the account's username as archive.org reports it, not the `logged-in-user` cookie. With `--json`, `check` prints `{"valid": true, "screenname", "email", "itemname"}` or `{"valid": false, "error"}`; `valid: false` and exit 1 are also given when archive.org cannot be reached or gives an unexpected answer, and the `error` text says which.

#### Flags

| Flag | Subcommand | Description |
|------|------------|-------------|
| `-u, --username <EMAIL>` | `login` | Email address (prompts if omitted) |
| `-p, --password <PASS>` | `login` | Password (prompts if omitted) |
| `--netrc` | `login` | Read credentials from the `machine archive.org` entry in `~/.netrc`. A `default` entry is not used, and a malformed file is an error. |
| `--show-secrets` | `show` | Show secret values instead of redacting them |
| `--json` | all | Output as JSON |

#### Examples

```sh
# Interactive login (prompts for email and password)
ia-cli config login

# Login with a given email (prompts for the password)
ia-cli config login -u user@example.com

# Login using .netrc credentials
ia-cli config login --netrc

# Show current config (secrets redacted)
ia-cli config show

# Show config with all secret values visible
ia-cli config show --show-secrets

# Check if stored credentials are valid
ia-cli config check

# Show account info
ia-cli config whoami

# Save cookies for use with curl
ia-cli config print-cookies > cookies.txt
curl -b cookies.txt https://archive.org/...

# Use auth header with curl
curl -H "$(ia-cli config print-auth)" https://s3.us.archive.org/...
```

### `ia-cli update`

Check for updates, list available versions, or install a specific version. The new binary replaces the one that is running, wherever it is installed. If `ia-cli` came from a package manager, update it with that tool instead.

When the program was started through a symlink, the file the link points to is replaced, following a chain of links to its end (a relative link is read from its own folder); the links stay in place and point to the new version.

`ia-cli update` and `ia-cli update install` first check that they may write in the folder of that file, by creating and removing a check file of their own there (`.ia-update-check-<pid>-<n>-<nanos>`; nothing else is touched). When they may not, they stop before any request, exit 1, with an error naming the folder and the file:

- `update_not_writable`, a missing permission (as in `/usr/local/bin` for most users): run the update with the rights to write there (`sudo ia-cli update`, with the program named as you ran it and quoted for the shell), or move the binary to a folder you own;
- `update_folder_locked`, a folder that allows no changes (locked or immutable, as with macOS `chflags uchg`), and `update_read_only_filesystem`: move the binary; `sudo` does not help and is not suggested.

The check comes before the request for the latest release, so this happens even when no newer version exists; `ia-cli update --check` and `ia-cli update list` need no write access. Each run downloads to a temporary file of its own in the same folder (`.ia-update-<pid>-<n>-<nanos>`), written in full and synced before it is renamed over the binary, and removed if anything fails, so two updates at once leave a whole binary. A `<file name>.update-tmp` left by an older version is not used and is left alone. A folder you may write to whose file you may not replace (a sticky folder holding another user's file) still fails at the rename, after the download, with an error naming the file. `perform_update` and `install_version` in the `ia-core` library resolve and check the same way; a binary path that does not exist, in a folder that does, is created as before.

Requests to GitHub's release API are retried up to three times on a `5xx`, a `429` or a connection failure, on the standard schedule with its cap at 30 s instead of 60 s (see "Retry waits"). A `429` also follows the 429 rule: at least 1 s, and a `Retry-After` over 10 minutes is not waited (see "Rate limiting (429)").

Assets are checked against the release's `SHA256SUMS` before they are installed. A download whose SHA-256 does not match is refused with error code `update_checksum_mismatch` and the running binary is left untouched; a release from 0.23.0 on that has no `SHA256SUMS`, or none for this platform's asset, is refused with `update_checksum_missing`. Releases older than 0.23.0 were published without the file and install with a warning on stderr.

```sh
ia-cli update [OPTIONS]
ia-cli update list [OPTIONS]
ia-cli update install <VERSION> [OPTIONS]
```

`--json` may also go before `list` or `install` (`ia-cli update --json list`) and is used there. `--check`, which neither takes, is refused before either, before any request, rather than dropped.

#### Subcommands

| Subcommand | Description |
|------------|-------------|
| *(bare)* | Check for updates and install the latest version |
| `list` | List available versions from GitHub Releases |
| `install <VERSION>` | Install a specific version |

#### Flags

| Flag | Subcommand | Description |
|------|------------|-------------|
| `--check` | *(bare)* | Only check for updates, don't install |
| `--all` | `list` | Show all versions (not just the 5 most recent) |
| `--json` | all | Output results as JSON |

#### Examples

```sh
# Update to the latest version
ia-cli update

# Check for updates without installing
ia-cli update --check

# Machine-readable check
ia-cli update --check --json

# List available versions
ia-cli update list

# List all versions
ia-cli update list --all

# Install a specific version
ia-cli update install 0.32.0
```

### `ia-cli ai`

AI tooling for Internet Archive metadata. **Experimental** — only available in builds with the `alpha` feature.

LLM requests that fail with a `429`, a `5xx` or a connection failure are retried up to five times on the standard schedule (see "Retry waits"). A `429` also follows the 429 rule: at least 1 s, and a `Retry-After` over 10 minutes is not waited (see "Rate limiting (429)").

```sh
ia-cli ai qa <IDENTIFIER>... [OPTIONS]
ia-cli ai config <show|create|edit> <COLLECTION> [OPTIONS]
```

| Global flag | Description |
|------|-------------|
| `--ai-config <PATH>` | Path to a local AI Config JSON file (overrides collection lookup) |

#### `ia-cli ai qa`

Verify AI-extracted metadata using vision-based LLM QA. Fetches AI-extracted metadata for items, downloads page images from the item's JP2 zip, and sends both to a second LLM model for verification. Produces per-field verdicts with confidence scores. With `--promote`, writes confirmed metadata back to the item.

Input sources:

| Flag | Description |
|------|-------------|
| `<IDENTIFIER>...` | Item identifier(s) to QA |
| `--itemlist <PATH>` | Read identifiers from file (one per line) |
| `--search <QUERY>` | QA items matching a search query |
| `--search-parameter <K=V>` | Extra search parameters (repeatable) |
| `--from-results <PATH>` | Re-process cached QA results from a JSONL file (no LLM calls) |

LLM configuration:

| Flag | Description |
|------|-------------|
| `--model <NAME>` | QA LLM model |
| `--base-url <URL>` | LLM API base URL |
| `--api-key <KEY>` | LLM API key |
| `--provider <NAME>` | `openai` or `anthropic` (auto-detected from base URL if omitted) |
| `--temperature <FLOAT>` | Sampling temperature (default: 0.2) |
| `--image-quality <LEVEL>` | Page image resolution: `high`, `medium` (default), `low`, `min` — lower is cheaper |
| `--image-urls` | Send image URLs to the LLM instead of downloading and base64-encoding |

Output and promotion:

| Flag | Description |
|------|-------------|
| `-o, --output <PATH>` | Write results to file(s); format from extension (`.xlsx`, `.jsonl`, `.csv`, `.tsv`); repeatable |
| `--json` | Output results as JSONL to stdout |
| `--promote` | Write confirmed metadata to items after QA |
| `--confidence <FLOAT>` | Min overall confidence for promotion (default: 0.8) |
| `--min-field-confidence <FLOAT>` | Min per-field confidence (default: 0.6) |
| `--dry-run` | Show what would be done without making changes |
| `--estimate` | Estimate cost without processing items |
| `--print-prompt` | Print the prompt that would be sent to the LLM and exit |
| `--dashboard` | Interactive TUI for reviewing QA results |

```sh
# QA a single item
ia-cli ai qa my-item

# QA items from a search, output JSONL
ia-cli ai qa --json --search "collection:theses"

# Save results to XLSX and JSONL in one run
ia-cli ai qa --search "collection:theses" -o results.xlsx -o results.jsonl

# Re-process cached results into XLSX (no LLM calls)
ia-cli ai qa --from-results results.jsonl -o results.xlsx

# QA and promote confirmed metadata
ia-cli ai qa --promote --confidence 0.9 item1 item2

# Dry run — show what would be promoted
ia-cli ai qa --promote --dry-run my-item

# Use the Anthropic API directly
ia-cli ai qa --base-url https://api.anthropic.com --model claude-sonnet-4-6 item1

# Local model (no API key needed)
ia-cli ai qa --base-url http://localhost:11434/v1 --model llava:34b item1
```

#### `ia-cli ai config`

Read, create, and edit AI Config JSON files stored in collection items. These configs define the LLM model, prompt, page selection, and response schema used by the AI Metadata Extractor derive module.

| Subcommand | Description |
|------------|-------------|
| `show <COLLECTION>` | Display the collection's AI config (`--json`) |
| `create <COLLECTION>` | Create a new AI config (`--from-file`, `--model`, `--prompt`, `--prompt-file`, `--pages`, `--schema-file`, `--dry-run`, `--json`) |
| `edit <COLLECTION>` | Edit an existing config (`--editor` opens `$EDITOR`; or `--set-model`, `--set-prompt`, `--set-prompt-file`, `--set-pages`) |

```sh
# Show a collection's AI config
ia-cli ai config show theses-and-dissertations

# Create with defaults
ia-cli ai config create my-collection

# Create from a file
ia-cli ai config create my-collection --from-file config.json

# Edit the config in $EDITOR
ia-cli ai config edit my-collection --editor
```

#### `ia-cli ai analyze` / `ia-cli ai undo`

Builds compiled with the `ai-analyze` feature (not part of the standard `alpha` build) also include:

- **`ia-cli ai analyze <IDENTIFIER>...`** — LLM-suggested metadata improvements (typos, dates, missing fields, schema conformance) with interactive review, `--headless` batch mode, and focus flags like `--dates-only` and `--only-fields`.
- **`ia-cli ai undo <JOBLOG>`** — Reverse metadata changes recorded in a previous session's joblog. Supports `--dry-run` and `--json`.

## Global options

These options can be used with any subcommand:

| Flag | Description |
|------|-------------|
| `-c, --config-file <PATH>` | Path to configuration file |
| `-j, --jobs <N>` | Concurrent operations (default 8; `ia-cli metadata export` adapts to the server when it is omitted, `ia-cli metadata modify` and `ia-cli account` use 2, `ia-cli metadata audit` 10). For `ia-cli download`: files downloaded at once across all servers; any one server gets at most 6 connections, so files on the same server may wait (see "Connections") |
| `-i, --insecure` | Allow insecure (HTTP) connections (`ia-cli account` refuses it for any host but a loopback address, since its login cookies go only over https; `ia-cli config login` refuses plain http, from `-i` or `secure = false`, to any host but a loopback address, and a host with a user name or password, since the password goes only over https) |
| `-H, --host <HOST>` | Override the archive.org host. Requests to the archive.org API use it, from `ia-cli config login`, `check` and `whoami` too (`ia-cli tasks log` maps only the exact host `archive.org` to `catalogd.archive.org`; any other host is used as given); `ia-cli config show` and `print-*` print the config file's values. `ia-cli search fts` sends to the given host, except that `archive.org` uses `be-api.us.archive.org` |
| `--user-agent-suffix <STRING>` | Append to the default User-Agent |
| `--joblog <PATH>` | Write operation results to a JSONL log file; a rerun with the same `--joblog` skips what it records as done (see "Job logging") |
| `--no-resume` | Ignore the joblog's record of finished work and process every file or item again |
| `-q, --quiet` | Suppress output (repeat for more quiet: `-q` summary only, `-qq` silent) |
| `-l, --log` | Enable logging |
| `-v, --verbose` | Increase output verbosity (`-v` info, `-vv` debug, `-vvv` trace) |

## Configuration

`ia-cli` reads settings from an INI configuration file, compatible with the Python `ia` tool's format. The default location is `~/.config/internetarchive/ia.ini`.

```ini
[general]
host = archive.org
secure = true
```

Boolean settings (`secure` in `[general]`, `log_to_stdout` in `[logging]`) accept `true`, `yes`, `on` or `1` for true and `false`, `no`, `off` or `0` for false, in any case. Any other value stops the command with an error naming the setting; it is never read as false, so a mistyped `secure` cannot turn HTTPS off.

Override the config file path with `--config-file`:

```sh
ia-cli --config-file ~/my-ia.ini download nasa
```

## Advanced features

### Retry waits

The retries that answer a failed request wait on one schedule: the per-file download retries, every IA-S3 request in an upload, the HTTP layer's own retries of a `5xx`, the LLM client, and the self-updater. The wait is random, up to a cap that doubles with each attempt from 1 s to 60 s (full jitter, so many clients retrying at once do not land together). When the failed response carries a `Retry-After` header, that wait is used instead, as given: the seconds form or the HTTP-date form, even above 60 s, and `Retry-After: 0` means try again at once. A `429` outside the IA-S3 upload retries is the exception: see "Rate limiting (429)" below. `ia-cli update` is on the schedule with its cap at 30 s. How many retries each command makes, and what it retries, is in that command's section.

Not on it: the in-stream re-request after a dropped download connection (0.5 s, 1.5 s, 4.5 s; see "Slow and stalled downloads"), the re-request after a stall and the re-send of a dead upload (both at once), and `ia-cli tasks --wait` polling (a throttled poll waits the `Retry-After`, or the poll interval when it has none).

#### Rate limiting (429)

A request answered `429 Too Many Requests` is resent under one rule:

- A positive `Retry-After` (seconds or HTTP date) is the wait.
- Without one, or with `Retry-After: 0`, the wait is 1 s plus the standard schedule's draw (random, up to a cap that doubles from 1 s to 60 s): 1 to 2 s for the first resend, 1 to 3 s for the second, and so on.
- No resend comes sooner than 1 s after the `429`.
- A `Retry-After` over 10 minutes is not waited out. A single request fails at once with `rate limited (retry after Ns)` (`--json` error code `rate_limited`), naming the wait the server asked for. A batch stops: `ia-cli metadata export`, `modify` and `import`, `ia-cli account`, `ia-cli tasks rerun` (even with one task ID), `ia-cli tasks submit` with more than one item or from a spreadsheet (one item otherwise fails as a single request), and `ia-cli download` (any run; see below). In a batch, the item that got the `429` fails, no further request is sent, items not yet sent are neither reported nor written to the job log (running the same command again with the same `--joblog` picks them up), and the command prints `error: stopped: the server answered 429 asking to wait Ns, …` (with `--json`, the `rate_limited` error), then its usual end-of-run summary, and exits 1. Requests already in flight finish and are reported, except that `ia-cli metadata modify` and `import` do not send an item's write when the batch stopped during that item's read.
- Each request has a budget of resends; past it that request fails with the same error (in a batch, only that item). `N` is the last `Retry-After` the server sent, 0 when it sent none (`ia-cli metadata` and `ia-cli account` used to report 30 there).

| Command | Resends after a `429` |
|---|---|
| `ia-cli tasks submit` | `--max-retries`, default 10 |
| `ia-cli tasks rerun` | `--max-retries`, default 3 |
| `ia-cli tasks` (list), `ia-cli tasks log`, `ia-cli tasks rate-limit` | 3 |
| a metadata read: `ia-cli metadata <id>`, `--exists`, `--formats`, the item fetch before a download, the check after a multipart completion answered `NoSuchUpload`, and every other read of one item's metadata | 3 |
| `ia-cli config login`, `ia-cli config check`, `ia-cli config whoami` | 3 |
| search pages (every backend) | 3 |
| `ia-cli update` (GitHub) | 3 |
| LLM requests (`ia-cli ai`) | 5 |
| `ia-cli metadata export`, `ia-cli metadata modify`, `ia-cli metadata import`: each item | 10 |
| `ia-cli account` lookups and locks: each request | 10 |
| `ia-cli download`: each file, and each stream of a file split into byte ranges, including zip listings and members | `--retries` (default 5; 5 for `ia-cli ai` page images), shared with `5xx` answers and dropped connections; past it the file fails with its last error, not `rate limited` (see "Retries" under `ia-cli download`) |

`ia-cli metadata export`, `modify` and `import` and `ia-cli account` pause every worker for the wait, not only the one that was throttled; `ia-cli metadata export` also halves its concurrency when it adapts (see `ia-cli metadata export`). `ia-cli download` halves the throttled datanode's connections (see "Connections").

A download run stops as a whole on a `Retry-After` over 10 minutes from any of its requests (a file, a byte range, or an item's metadata), not only for the datanode that answered: the other commands stop the whole batch, and how archive.org scopes a long `Retry-After` (one datanode, the client, the account) is not known. After the stop no download request, redirect or item metadata read is sent (a metadata read waiting out a shorter `429` stops waiting), and no further search page is read. A file already transferring finishes, unless it has to send a request again (after a dropped connection or a stall); then it is left unfinished. The file that got the `429` fails and is reported with `rate limited (retry after Ns)` (in a one-item `--json` run, its `download_failed` line carries that message; a batch's `--json` item line counts it in `files_failed`). Files and items not sent, files the stop kept from finishing, and items none of whose files finished are not reported and have no job log entry; their `.part` files stay. An item some of whose files were recorded before the stop gets an item entry (`stopped: N file(s) not downloaded after a 429; run again to continue`) so that the same command with the same `--joblog` does not count it as done and downloads the rest; its `--json` line carries `files_stopped`. The run then prints the stop message (with `--json`, the `rate_limited` error with `retry_after`) and its usual summary, and exits 1. The stop is per process: another ia-cli process running at the same time stops only on a `429` of its own. In the human summary an item with stopped files and no failed one counts as `not finished (stopped)`, not done. While it is open, the `--dashboard` view shows an item with stopped files as failed with the reason `stopped: N file(s) not downloaded`, and an item not started as failed with `not sent: the run was stopped` (each with the failed mark on its row, and counted in the footer's failed items); the `Downloaded x/y files` line it prints after it closes counts the stopped files in neither the downloaded nor the failed files, and the stop message follows that line. The dashboard writes no job log.

Not under this rule: the IA-S3 upload retries, which retry a `429` with the `5xx` answers under `--retries` (see "Retries" under `ia-cli upload`), and `ia-cli speedtest`, which has its own limits.

How archive.org's endpoints set `Retry-After` on a `429` has not been verified.

### Job logging

Track operations with `--joblog`. The log is a JSONL file (one JSON object per line) recording the outcome of each file operation. When `--joblog` is provided, re-running the same command skips what the log records as done: finished files for upload; accepted tasks for `tasks submit` (see "Job log" under `ia-cli tasks submit`); fully finished items for download, `metadata export`, `metadata modify`, `collection create --spreadsheet` and `ai qa`; for `account --lock` and `account --unlock`, accounts whose latest lock or unlock entry is `ok` with the same action (read actions of `ia-cli account` ignore `--joblog`). `--no-resume` turns that off for all of them. That is one of two resume mechanisms: download resumes a partial file from its `.part` with a `Range` request whether or not a joblog is in use, and multipart uploads resume from the parts IA holds; the joblog works at the level of whole files on top of both (see "After an interruption" under `ia-cli download` and "Resuming uploads" under `ia-cli upload`).

```sh
# Download with job logging
ia-cli download nasa --joblog downloads.jsonl

# View job log summary
ia-cli status --joblog downloads.jsonl

# Re-run to retry failures (what the joblog records as done is skipped)
ia-cli download nasa --joblog downloads.jsonl
```

### Disk pool

Distribute downloads across multiple disks by passing `--destdir` multiple times:

```sh
ia-cli download --search "collection:nasa" --destdir /mnt/disk1 --destdir /mnt/disk2
```

Items are assigned to the disk with the most free space. If a disk fills up, downloads automatically fail over to the next available disk.

### Dashboard mode

A full-screen terminal dashboard for monitoring batch operations, built with ratatui (ships by default):

```sh
ia-cli download --search "collection:nasa" --dashboard
ia-cli upload my-item ./files/ --dashboard
```

The dashboard shows panels for items, workers, errors, and throughput. Press `q` to quit.

Note: `--dashboard` and `--json` are mutually exclusive.

### JSON output for agents

For scripts and agents: `--dry-run` previews a write on the commands that take it: `upload` (and `upload cleanup`), the `metadata` writes, `tasks submit`, `collection create` and `account`. `tasks rerun`, `config login` and `update install` have none; each command's `--help` lists its flags. `--joblog <file>` records each operation, and re-running the same command skips what the log records as done (see "Job logging"). `-j N` sets the concurrency (see "Global options"). Flags and their behavior are documented in `--help` at every level, so there is no need to read these docs to drive the tool.

Commands that support `--json` switch their stdout to structured JSON/JSONL output, making `ia-cli` easy to use from scripts, AI agents, and MCP tool servers.

```sh
# Search results as JSONL (one JSON object per line)
ia-cli search "collection:nasa" --json

# Download results as JSONL
ia-cli download nasa --json

# Pipe search JSON into download
ia-cli search "collection:nasa" --json | ia-cli download --itemlist /dev/stdin

# One object per account, each with "status": "ok" or "error"
ia-cli account --itemlist accounts.txt --is-locked --json
```

`ia-cli account --json` prints one object per account with `account`, `lookup`, `action` and `status` (`ok`, `error`, or `dry_run` with `--dry-run`), and its command-level errors as `{"error": {...}}` on stderr (see "Output" under `ia-cli account`).

When `--json` is active:

- **stdout** emits JSON (single object) or JSONL (one object per line for streaming/batch operations)
- **stderr** emits structured error JSON, `{"error": {"code": "...", "message": "..."}}`, on some commands; others still print plain error text. Rely on the exit code until this is unified.
- Progress bars, color, and decorative output are suppressed
- Exit codes are binary: `0` for success, `1` for failure (details in stderr JSON). Interrupted by Ctrl+C, `ia-cli download` exits 130, and so does a CSV, TSV or XLSX `ia-cli metadata export` with `--joblog` (without `--no-resume`).

Supported on all commands except `ia-cli completions` (which outputs shell scripts, not data).

## Architecture

The project is a Cargo workspace with two crates:

- **ia-core** -- Library crate with the client, API types, download engine, search backends, and utilities. Designed as a standalone library for external consumers.
- **ia-cli** -- Binary crate with the CLI interface, progress display, and TUI dashboard

See [the design doc](plans/2026-02-20-ia-rust-port-design.md) for full architectural details.
