# `ia update`: an unwritable install folder, and symlinks (issue #202)

`ia update` and `ia update install VERSION` download the new binary to
`<binary>.update-tmp` next to the running binary and rename it over the
binary. Two problems follow:

- In a folder the user cannot write to (`/usr/local/bin`), the update asks
  GitHub for the release, starts the download, and fails with only
  `Permission denied (os error 13)`.
- The binary's path comes from `std::env::current_exe()`. On macOS that is
  the path the program was started by, which may be a symlink (checked:
  a program started through `links/ce -> ../real/ce` gets `.../links/ce`).
  The rename then replaces the link with a regular file, and the file the
  link pointed to keeps the old version. On Linux `current_exe` reads
  `/proc/self/exe`, which is already the real file.

## Behaviour

1. **The file replaced is the real one.** The binary's path is resolved
   with `std::fs::canonicalize`: every link in a chain is followed, and a
   relative link is read from the folder the link is in, as the system
   does when it starts the program. The temporary file is written in the
   real file's folder and renamed over the real file; every link,
   including the one the program was started by, stays as it was and
   points to the new version.
2. **Write access is checked first.** Before any request, the update
   creates a check file of its own in the real file's folder,
   `.ia-update-check-<pid>-<n>-<nanos>` (a counter `n` tells one
   process's calls apart), with `create_new`, and removes it. The name is
   short whatever the binary is called, never the download's temporary
   file, and nothing else is removed. The refusals, each exit 1 and naming
   the folder and the file:

   - EACCES, a missing permission: `update_not_writable`, with the advice
     to run with the rights to write there (`sudo` and the command as run)
     or to move the binary.

     ```
     Error: cannot update /usr/local/bin/ia-cli: no permission to write in /usr/local/bin
     Run the update with the rights to write there (sudo ia-cli update), or move ia-cli to a folder you own and run it from there.
     To look for a newer version without write access, run: ia-cli update --check
     ```
   - EPERM, a folder that allows no changes (locked, immutable: macOS
     `chflags uchg`): `update_folder_locked`, with the advice to move the
     binary and no `sudo`.
   - A read-only file system: `update_read_only_filesystem`, likewise.

   The program in the advice is argv[0], quoted for a POSIX shell (single
   quotes, `'\''` for a quote) when it holds anything outside
   `A-Za-z0-9_@%+=:,./-` or starts with `=`; when argv[0] is empty or
   starts with `-` (read by `sudo` as an option), the path the binary was
   run from is named instead. With `--json` the JSON error on stderr
   carries the advice on one line (the lines joined with a space; quoted
   words are not changed), with `dir` and `path`.

   **The download** goes to a temporary file of this run's own in the same
   folder, `.ia-update-<pid>-<n>-<nanos>`, created with `create_new` (a
   link is never followed), written in full and synced, then renamed over
   the binary; on any failure it is removed and the error names the
   binary and the temporary file. Two runs at once each rename a whole
   file, so the binary is always whole. The shared name
   `<file name>.update-tmp` of earlier versions is no longer used; a
   leftover of that name (file, link, directory) is left alone and does
   not affect the update.

   The check runs before the request for the latest release, so an
   unwritable install also refuses `ia update` when no newer version
   exists; `ia update --check` answers that without write access, and the
   message says so.
3. `ia update --check` and `ia update list` read nothing from the local
   install and are unchanged.
4. Library callers of `ia_core::update::perform_update` and
   `install_version` get the same resolution and check, through
   `ia_core::update::install_path`, before the asset is downloaded. A
   binary path that does not exist, in a folder that does, is created, as
   before; when the folder does not exist either, the error names the path.

Not covered: a folder the user can write to where the file itself cannot
be replaced (a sticky folder owning another user's file, an immutable
file). The rename fails there as before, after the download.

## Windows

The same code runs: `canonicalize` returns the real path in its `\\?\`
form, which messages show without the prefix (when it cannot resolve the
path, as on some virtual drives, the path from `current_exe` is used as
given); the temporary name is now `.ia-update-<pid>-<n>-<nanos>` (was
`ia.update-tmp`), the probe creates and removes a file in that folder, and
`replace_binary` renames the running binary to `.old.exe` before moving the
new one in, as before. Not tested on Windows; the change only keeps it
building (no Unix-only calls outside `#[cfg(unix)]`).

## Tests (written first, failing before the change)

- `ia-cli/tests/update.rs`: the binary copied into a temporary folder
  whose write permission is removed; `ia update` and
  `ia update install 0.30.0`, with every proxy variable pointing at a
  loopback listener that counts connections, exit 1 with the folder named
  and `sudo` in the message, the JSON error with `--json`, and no
  connection. The same through a symlink in a writable folder pointing to
  the binary in the unwritable one (the real folder is the one named).
  `ia update --check` in the unwritable folder still makes its request
  (a connection to the listener) and does not name the folder. Skipped
  when run as root, where nothing is unwritable.
- `ia-core/src/update.rs`: `perform_update` through a symlink, a chain of
  two links and a relative link, against a wiremock release: the real
  file holds the new content, each link is still a link to it.
  `install_path` in an unwritable folder returns `UpdateNotWritable`
  (skipped as root).
