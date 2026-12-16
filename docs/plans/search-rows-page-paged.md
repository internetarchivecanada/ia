# `search -p rows=N` and `-p page=N` use the paged search (issue #241)

## Problem

The bare form `ia-cli search QUERY` uses the scrape endpoint
(`POST /services/search/v1/scrape`) and adds every `-p` parameter to the
request unchanged. Scrape does not accept `rows`:

```
POST /services/search/v1/scrape?q=nasa&fields=identifier&rows=1
HTTP 400 {"error":"invalid request parameter rows.","errorType":"InvalidArgumentException"}
```

The Python tool treats `rows` or `page` in the parameters as a request for the
paged search (`internetarchive/search.py`: `if 'rows' in params:
params['page'] = 1`, and `'page' in params` selects `_advanced_search`). It
sends one GET to `/advancedsearch.php` with `output=json` and the parameters
as given, and prints that one page.

## How the paged endpoint answers (checked live, read-only GETs)

- `rows=1&page=1`: one doc, `start` 0.
- `rows=1&page=2`: one doc, `start` 1.
- `page=2` without `rows`: 50 docs, `start` 0 (the server's default page
  size; without `rows` it ignores `page`).
- `rows=abc&page=1`: HTTP 200, no docs.
- `fl[]=*`: all fields.

## Change

`ia-core/src/search.rs`:

- `uses_paged_search(params)`: true when the parameters hold `rows` or `page`.
- `advanced_page(client, query, opts)`: one GET to `/advancedsearch.php` with
  `q`, `fl[]`, `sort[]` (when given), `output=json` and `opts.params` as given;
  `page=1` is added when the parameters have `rows` and no `page`, as in the
  Python tool. No default `rows` (the server's default applies, as in the
  Python tool) and no further pages. `opts.count` and `opts.rows` are not used.

`ia-cli/src/commands/search.rs`: the bare form (`ia-cli search QUERY`, no
subcommand) checks the parsed `-p` parameters. With `rows` or `page` it prints
the result of `advanced_page`, and `--num-found` counts with the advanced
search's `numFound`, as the Python tool does. Without them nothing changes.
`ia-cli search scrape` names its backend and keeps sending to scrape; `ia-cli
search advanced` is unchanged.

Other `-p` parameters (`service`, `scope`) are sent with the paged request as
they are with scrape.

## Tests (written first, failing before the change)

- ia-core: `advanced_page` sends one GET with the parameters, adds `page=1`
  when only `rows` is given, keeps a given `page`, does not request a second
  page, and sends no `rows` when none was given.
- ia-cli (wiremock, `assert_cmd`): `search QUERY -p rows=1` prints the paged
  result and sends nothing to scrape; `-p page=2 -p rows=1` sends `page=2`;
  `-p rows=1 --num-found` prints `numFound`; `search QUERY` without them still
  posts to scrape.

## Out of scope

Full-text search, issue #149, and the `--search-parameter` options of other
commands (`download`, `metadata`, `tasks`), which also go to scrape.
