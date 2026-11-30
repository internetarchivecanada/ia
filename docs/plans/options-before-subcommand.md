# Options before a subcommand name (issue #199)

`ia update`, `ia upload`, `ia tasks` and `ia metadata` declare the bare
form's options on the parent command. When a subcommand is present, only the
subcommand's own arguments are read, so an option given before the
subcommand name is parsed and dropped. `ia search` had the same defect
(#155, fixed in #157).

## Rule

The rule from #155 applies unchanged:

- An option given before the subcommand name is used as if given after it
  when the subcommand takes an option of the same name and meaning.
- A flag given on both sides counts once. Repeatable options add up in
  command-line order (the ones before the name first). An option that takes
  one value may be given on one side only; given on both, it is refused, as
  clap refuses it twice on one side.
- Anything else given before the name is refused before any request, with
  an error naming each item: an option the subcommand does not take, an
  option the subcommand takes with another meaning, and any positional
  argument. With `--json` on either side the error is the JSON error
  (`invalid_argument`) on stderr; exit code 1 either way.
- An option is "given" when clap reports its value source as the command
  line. A default value (`ia upload --retries` is 10 unless given) is never
  treated as given, on either side.

Global options (`-c`, `-l`, `-v`, `-H`, `-j`, `-q`, `--joblog` and the
others) are used in any position already and are not affected.

## Implementation

A shared module, `ia-cli/src/commands/before_subcommand.rs`:

- reads, from the parent command's `ArgMatches`, the arguments of the
  parent's own `Args` struct whose value source is the command line, with
  their spelling (`-p/--parameters`, `--json`, or the positional's value);
- checks them against the list of argument ids the chosen subcommand uses,
  and names every other one in the refusal;
- names an option that takes one value and was given on both sides;
- reports a refusal as the JSON error with `--json` on either side, else as
  a plain error.

Each of the four commands has a `fold_before_subcommand` that runs this
check and moves the used values into the subcommand's arguments. `lib.rs`
calls it right after parsing, before the configuration is loaded or any
request is made. `ia search` keeps its own folding (its arguments have no
defaults) and uses the module's error reporting.

## Per command

"Used" means the option before the name is used as if given after it.
"Refused" means the command stops with an error naming it. Positional
arguments of the bare form, when clap reads one before a subcommand name,
are refused in every case.

### `ia update`

| Parent option | `list` | `install` |
|---|---|---|
| `--json` | used | used |
| `--check` | refused | refused |

### `ia upload`

`template` takes `--json`; `cleanup` takes `--json` and `--dry-run`.
The deprecated, hidden `import` takes the options of a spreadsheet upload.

| Parent option | `template` | `cleanup` | `import` |
|---|---|---|---|
| `--json` | used | used | used |
| `--dry-run` | refused | used | used |
| `-m/--metadata` | refused | refused | used |
| `--header` | refused | refused | used |
| `--checksum-file` | refused | refused | used |
| `--no-derive`, `--no-backup`, `--no-auto-make-bucket`, `--no-verify`, `--no-size-hint`, `--no-collection-check`, `--clobber`, `--delete-after-upload`, `--test-item` | refused | refused | used |
| `--size-hint` | refused | refused | used |
| `--retries` | refused | refused | used |
| `--multipart`, `--no-multipart` | refused | refused | used (as before) |
| `--dashboard` | refused (as before) | refused (as before) | used (as before) |
| `--spreadsheet` | refused | refused | refused (`import` takes the file as its argument) |
| `--remote-name`, `--remote-dir`, `--keep-directories`, `--open-after-upload` | refused | refused | refused |
| IDENTIFIER, FILES (positional) | refused | refused | refused |

`--dashboard` before `template` or `cleanup` was already refused, by a
check in `run` with its own message; that check stays.

### `ia tasks`

| Parent option | `submit` | `log` | `rerun` | `rate-limit` |
|---|---|---|---|---|
| `--json` | used | used | used | used |
| `--cmd` | refused (sets the task command there) | refused | used (filter) | refused |
| `--color`, `--submitter` | refused | refused | used (filter) | refused |
| `--priority` | refused (sets the priority there) | refused | refused | refused |
| `--args` | refused (sets task arguments there) | refused | refused | refused |
| `-p/--parameter` | refused (a submit parameter there) | refused | refused | refused |
| `--server`, `--task-id`, `--since`, `--before`, `--limit`, `--active-only`, `--completed-only`, `--no-summary` | refused | refused | refused | refused |
| IDENTIFIER (positional) | refused | refused | refused | refused |

### `ia metadata`

The write subcommands are `modify`, `append`, `append-list`, `insert` and
`remove`; they share the same arguments.

| Parent option | write subcommands | `export` | `audit` | `schema` | `import` (deprecated) |
|---|---|---|---|---|---|
| `--json` | used | used | used | used | used |
| `--itemlist`, `--search` | used | used | used | refused | refused |
| `--search-parameter` | used | used | used | refused | refused |
| `-p/--parameters` | refused | used | refused | refused | refused |
| `--pretty` | refused | used | refused | refused | refused |
| `-m/--metadata` | used | refused | refused | refused | refused |
| `--target`, `--expect`, `--priority`, `--reduced-priority`, `--dry-run` | used | refused | refused | refused | used |
| `-e/--exists`, `-F/--formats` | refused | refused | refused | refused | refused |
| `--spreadsheet` | refused | refused | refused | refused | refused |

`ia metadata ID SUBCOMMAND`: the identifiers are a list, so clap reads a
subcommand name after the first identifier as one more identifier, and
`ia metadata ID remove -m subject:x` would set `subject` on `ID` and on an
item named `remove`. An identifier after the first that is a subcommand
name (or alias) is refused before any request, naming the form that was
meant. Only the identifiers before a bare `--` are checked, so
`ia metadata -- ID remove` reads an item named `remove`, as
`ia search -- scrape` searches for the word, while
`ia metadata a remove -m F:V -- b` is still refused for `remove`. Lines
from `--itemlist` or stdin are never checked.

Not covered: a subcommand name in another letter case (`Remove`), `help`
as an identifier, and a subcommand name inside a subcommand's own
identifier list (`ia metadata remove ID modify ...`).

`ia upload ITEM FILE cleanup x` is left as it is: `cleanup` and `x` are
files, and a file that does not exist is refused before any request. When
a local file of that name exists, uploading it is what the command line
says; unlike a metadata identifier, the word names something checked on
this machine before anything is sent.

`--itemlist` or `--search` before the name, with an input of the
subcommand's own after it (identifiers, files, `--itemlist` or `--search`),
is refused, as clap refuses two inputs on one side.

## Tests

`ia-cli/tests/options_before_subcommand.rs`, hermetic: requests go to a
wiremock server named as `host` in a temporary config file, and `ia update`
runs with `HTTPS_PROXY` set to a loopback listener that counts connections,
so a request to GitHub can never leave the machine. Written before the
change and failing against it for each case in the issue:

- `ia update --check list` and `ia update --check install VERSION` refused,
  with no connection made; `--json` before `list` still used.
- `ia upload --json template DIR` prints JSONL; bare-upload options before
  `template` and `cleanup` refused; `--dry-run` before `cleanup --abort-all`
  aborts nothing; `--json` before `cleanup` prints JSONL.
- `ia upload --dry-run import FILE` sends no PUT; `--size-hint` before
  `import` is sent; `--remote-name` before `import` refused.
- `ia tasks --json log TASK_ID` prints JSON; each list filter before each
  subcommand refused except where the table says used; `--cmd` before
  `rerun` filters; an identifier before `log` refused.
- `ia metadata --json schema` gives the JSON error on a failed fetch; the
  read-mode options before each subcommand refused; `--dry-run` before
  `modify` sends no write; `--pretty` and `-p` before `export` used.
- A refusal with `--json` on either side is the JSON error on stderr.

## Docs

Help text (`long_about` of each parent command, and the usage lines of
`upload`, `tasks` and `metadata`) and `docs/usage.md` state the rule where
they describe the subcommand forms. `README.md` describes none of these
forms and is unchanged.
