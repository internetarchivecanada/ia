# Release: skip the tests main CI already passed

Issue: [#275](https://github.com/internetarchivecanada/ia/issues/275)

## Problem

`release.yml` runs `test.yml` (the suite on ubuntu, macOS and Windows) for
the tagged commit, and the `release` job waits for it. Releases are tagged
on commits whose `ci.yml` run for the push to main is already green, and
that run includes the same `test.yml` ("Release platform tests"). The
release run repeats it.

For 0.36.0 the tag-to-release time was 56 minutes over four attempts.
Attempts 1 to 3 failed only because `Test (macos-latest)` waited 15
minutes for a macOS runner and was cancelled; every build and check had
succeeded by 10 minutes after the tag.

## Change

A new `gate` job in `release.yml` runs first, on ubuntu, with only
`actions: read`. It asks the GitHub API for runs of `ci.yml` and decides
whether the tagged commit was already tested. Its output `main-ci-green`
is `true` only if all of the following hold for the newest such run:

- `path` is `.github/workflows/ci.yml`;
- `head_sha` equals the release run's `GITHUB_SHA` (for a tag push this is
  the commit the tag points to, also for an annotated tag: the 0.36.0 run
  shows `head_sha` 05e4096, the commit, not the tag object);
- `event` is `push` and `head_branch` is `main`;
- `head_repository.full_name` equals `GITHUB_REPOSITORY`;
- `status` is `completed` and `conclusion` is `success`;
- the latest attempts of the three jobs `Release platform tests / Test
  (ubuntu-latest)`, `(macos-latest)` and `(windows-latest)` each have
  `conclusion` `success`.

The job check guards against a green run in which the platform tests were
skipped (for example, if their `if:` in `ci.yml` changes later).

Why these filters cannot be met by other runs:

- A pull request run, from a fork or from a branch here, has `event`
  `pull_request`, so it is excluded, even when its branch is named `main`.
- `ci.yml` runs on `push` only for main, and main accepts only merged pull
  requests (branch protection). A push run on another branch would have a
  different `head_branch` and is excluded anyway.
- Runs in a fork are recorded in the fork, not in this repository.
- The SHA is matched exactly, so a green run for any other commit does
  not count.

`test` gets `if: needs.gate.outputs.main-ci-green != 'true'`. `check` and
`build` are unchanged and still run on every release.

`release` keeps `needs: [build, check, test, gate]`. Because a skipped
dependency would skip it by default, its `if:` becomes an explicit list:
not cancelled, a tag ref, `check`, `build` and `gate` succeeded, and
`test` either succeeded or was skipped with `main-ci-green` `true`. A
skipped `test` with any other gate result cannot publish.

The release steps (binaries, man pages, `SHA256SUMS`, build provenance,
GitHub release with the same six assets) do not change.

## What the release run does in each case

| Main CI for the tagged commit | Release run |
|---|---|
| Green, three platform test jobs green | Skips `test`; publishes after `check` and `build` |
| Red (failed or cancelled) | Runs `test` as today |
| Still running or queued | Runs `test` as today |
| None (commit not pushed to main, or not found) | Runs `test` as today |
| API error while looking | Runs `test` as today, with a warning |

The gate writes the decision and a link to the CI run it used to the job
summary.

A gate answer is fixed for the whole run, including "Re-run failed jobs".
If the gate found no green main CI run and the tests then fail, and main
CI has since turned green, use "Re-run all jobs" so the gate looks again.

## Why the fallback runs the tests rather than failing

Running the tests is today's behaviour, so the fallback is never slower or
less safe than the current workflow, and no release that works today
starts to fail. It also covers the cases the fast path does not: a tag
pushed before main CI finishes, a red main run caused by a flaky test
(re-running it here may pass, as before), and a release cut from a commit
not on main. Failing instead would add a new way for a release to stop,
and the remedy would be the same test run started by hand. Waiting for a
running main CI run was also rejected: it would hold an ubuntu runner for
as long as the macOS queue takes, and a tag is normally pushed only after
main is green.

## Permissions

The workflow default stays `contents: read`. `gate` sets its own
`permissions: actions: read`, needed to list workflow runs and jobs, and
nothing else. `release` keeps exactly its current permissions.

## Not changed

- `test.yml`, `build.yml`, `ci.yml`.
- The macOS builds still need a macOS runner; their queue time remains.
  Building macOS binaries elsewhere is out of scope.

## Verification

Workflow changes cannot be run before a tag. `actionlint` was not
available, so the workflow was parsed as YAML and its expressions were
checked by reading them. The gate's script was run locally against the
live API for the 0.36.0 commit (green), a commit with only a pull request
run (none), a commit whose main run failed (failure), an unknown SHA
(none) and an invalid token (API error); each gave the expected output.
The new path first runs for real at the next release.
