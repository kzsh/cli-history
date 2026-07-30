# cli-history

Records shell commands into SQLite so they can be recalled later. Runs alongside
the tab-delimited `~/.logs/bash-history-*.log` files written by `log_history` in
`../prompt.sh`, which stay in place until this has been shaken out.

## Build and install

```sh
just install          # release build, then into $BIN_DIR (default ~/bin)
just --list           # everything else
```

The recipes run with this directory as the working directory, which matters: the
SQLite build flags live in `.cargo/config.toml` and cargo only finds them by
walking up from the current directory. A bare `cargo build` from the repo root
would silently produce a differently configured binary.

`prompt.sh` calls the binary only when it is on `PATH`, so an uninstalled or
missing build degrades to no logging rather than a broken prompt.

## Storage

Database path resolution order:

1. `$CLI_HISTORY_DB`
2. `${XDG_DATA_HOME:-$HOME/.local/share}/cli-history/history.db`

`cli-history path` prints the resolved location. The database runs in WAL mode
with a five second busy timeout, so concurrent shells do not block each other.

Schema (`user_version = 3`):

| column        | null | notes                                          |
| ------------- | ---- | ---------------------------------------------- |
| `id`          | no   | insertion order, used for ordering and recency |
| `ts_ms`       | no   | Unix epoch milliseconds, UTC                   |
| `session`     | yes  | shell session id, from `$CLI_HISTORY_SESSION`  |
| `host`        | yes  | from `$HOSTNAME`                               |
| `cwd`         | no   | working directory the command ran in           |
| `exit_code`   | yes  | exit status, null when the caller did not report one |
| `duration_ms` | yes  | wall clock runtime, null when unmeasured       |
| `command`     | no   | the command line as bash recorded it           |

Migrations run on open. A v1 database gains `duration_ms` in place; v2 to v3
rebuilds the table to drop `NOT NULL` from `exit_code`, recreating the indexes,
all in one transaction. Rows written before an upgrade keep nulls in the new
columns.

A null `exit_code` prints as `-` in human output, as an empty field in `tsv`, and
is matched by neither `--exit-code N` nor `--failed`, since SQL comparisons
against null are never true. `cli-history sql "SELECT ... WHERE exit_code IS
NULL"` reaches those rows.

## Usage

Record a command; the command text comes from arguments or stdin:

```sh
printf '%s' "$cmd" | cli-history log --exit-code "$?" --cwd "$PWD" --duration-ms 251
cli-history log --exit-code 0 -- git status
cli-history log -- something-whose-status-is-unknown
```

Everything except the command text is optional. `--cwd` defaults to the current
directory, `--session` and `--host` fall back to `$CLI_HISTORY_SESSION` and
`$HOSTNAME` and then to null, and an omitted `--exit-code` is stored as null
rather than being assumed to be a success.

`--duration-ms` is optional. `prompt.sh` measures it with `PS0`, which bash
expands after reading a command line and before running it; the stamp is taken
with `$EPOCHREALTIME` (bash 5+) and no subshell, so the cost per command is a
parameter expansion. Lines that ran no command get no duration.

A command is dropped when it repeats the previous command of the same session in
the same directory, matching the behavior of the shell function it replaces.

Recall:

```sh
cli-history search                       # 50 most recent
cli-history search cargo --since 7d      # substring match, last week
cli-history search --cwd . --limit 200   # this directory only
cli-history search --failed --since 12h  # non-zero exits
cli-history search --exit-code 130       # interrupted commands
cli-history search --succeeded --unique  # deduplicated, exit 0 only
cli-history search --format tsv          # legacy tab-delimited fields
```

`--format` selects the output shape:

| value     | output                                            |
| --------- | ------------------------------------------------- |
| `human`   | `timestamp  exit  duration  cwd  command`, default |
| `tsv`     | `timestamp \t cwd \t exit_code \t command`, the legacy log format |
| `command` | the command line only                             |

`--unique` collapses repeated command lines to their most recent occurrence,
applied after the other filters. `--null` (`-0`) separates records with NUL so
commands containing newlines survive a pipe into `fzf --read0`.

Exit status filtering has three mutually exclusive forms: `--exit-code N` for an
exact status, `--succeeded` as shorthand for `--exit-code 0`, and `--failed` for
anything non-zero, which no single `N` expresses. A command killed by a signal
records the shell's status for it, so Ctrl-C shows up as `--exit-code 130` and is
also matched by `--failed`.

The `Ctrl-E`, `Ctrl-F` and `Ctrl-G` fzf pickers in `../functions.sh` are built on
this:

```sh
cli-history search --format command --unique --null --succeeded --cwd . \
  | fzf --read0 +m
```

`--since` accepts `45s`, `30m`, `12h`, `7d`, `2w`, `2025-12-01` or
`2025-12-01T09:30:00`. Absolute values are interpreted in the local time zone.

## Ad hoc queries

`sql` runs a statement and prints tab-separated rows, streaming so a `| head` on a
big result stops early:

```sh
cli-history sql --header "SELECT command, count(*) AS n, avg(duration_ms) AS avg_ms
                          FROM commands GROUP BY command ORDER BY n DESC LIMIT 20"
echo 'SELECT count(*) FROM commands' | cli-history sql
```

The statement can also come from stdin. The database is opened read-only, so a
typo that writes fails instead of damaging the history. `--write` opens it
normally, going through migrations first:

```sh
cli-history sql --write "DELETE FROM commands WHERE command LIKE 'kubectl%'"
```

NULL renders as an empty field and blobs as `x'..'`. Exit status is non-zero on a
SQL error, with the SQLite message in the cause chain.

## Importing the legacy logs

Safe to re-run; existing rows are skipped:

```sh
cli-history import ~/.logs/bash-history-*.log
cli-history import --dry-run ~/.logs/bash-history-2025-12-03.log
```

`cli-history path` prints the database location if you would rather point
`sqlite3` at it directly.

## Development

```sh
just check                 # fmt --check, clippy with -D warnings, tests
just test-one <name>       # one test, with output
just compile-options       # SQLite options the bundled amalgamation was built with
```

`Cargo.toml` optimizes for runtime speed: `opt-level = 3`, fat LTO, one codegen
unit, `panic = "abort"`, and `strip`. On 300k rows this is about 23% faster than a
size-optimized build on the heaviest query, for roughly 900K more binary.

`.cargo/config.toml` removes SQLite subsystems this tool never calls (FTS3/FTS5,
R-tree, extension loading, the deprecated API, UTF-16, SOUNDEX) and strips
test-only assertions. Nothing there caps row counts, table sizes, expression
depth or query complexity, and `SQLITE_ENABLE_STAT4` stays on for the query
planner.
