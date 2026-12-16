# Honour `--host` in `config` and `search fts` (issue #236)

## Problem

`ia config login`, `ia config check`, `ia config whoami` and `ia search fts`
ignore the global `-H`/`--host` option.

## Change

1. `ia-cli/src/lib.rs`: move the global overrides (`--insecure`, `--host`,
   `--user-agent-suffix`) into one function and apply it in both places a
   configuration is loaded: the general path, and the `config` branch for the
   subcommands that send requests (`login`, `check`, `whoami`). `show`,
   `print-cookies` and `print-auth` keep printing the file's values.
2. The same function, when `--host` is given, sets `general.fts_host`:
   `archive.org` maps to its service host `be-api.us.archive.org`; any other
   host is used as given, as `ia speedtest` does for `s3.us.archive.org`.
   Without `--host`, `fts_host` from the file and the default are unchanged.
   `ia-core` is not changed.
3. Help text and `docs/usage.md`: say what `--host` does for these commands.

## Tests (written first, shown failing)

Hermetic, in `ia-cli/tests/`: the config file names an unreachable host
(`127.0.0.1:1`), `--host` names a wiremock server, and each test asserts the
mock received the request and the command succeeded:

- `config login`, `config check`, `config whoami` with `-H`.
- `search fts` with `-H` (the file's `fts_host` also names the closed port).
- `-H` given after the subcommand.
- `config login` refused, before any request or password prompt, when its effective URL (after `-i`, `-H` and the file's `secure`) is plain http to a host that is not a loopback address, or names a user or password: `ia_core::auth::check_login_target`, parsed like `account::check_cookie_target`.
- `search fts --num-found` with `-H`.
- `--insecure` reaching `config check` (config file says `secure = true`, mock is http).
- Unit test of the `archive.org` → `be-api.us.archive.org` mapping.

## Other literal hosts found

Reviewed and left alone, listed in the pull request with reasons.
