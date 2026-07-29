# cli-history

Records shell commands into SQLite so they can be recalled later. Runs alongside
the tab-delimited `~/.logs/bash-history-*.log` files written by `log_history` in
`../prompt.sh`, which stay in place until this has been shaken out.

## Build and install

```sh
cargo build --release
install -Dm755 target/release/cli-history "$HOME/bin/cli-history"
```

`prompt.sh` calls the binary only when it is on `PATH`, so an uninstalled or
missing build degrades to no logging rather than a broken prompt.

## Storage

Database path resolution order:

1. `$CLI_HISTORY_DB`
2. `${XDG_DATA_HOME:-$HOME/.local/share}/cli-history/history.db`

`cli-history path` prints the resolved location. The database runs in WAL mode
with a five second busy timeout, so concurrent shells do not block each other.

Schema (`user_version = 2`):

| column        | notes                                            |
| ------------- | ------------------------------------------------ |
| `id`          | insertion order, used for ordering and recency   |
| `ts_ms`       | Unix epoch milliseconds, UTC                     |
| `session`     | shell session id, from `$CLI_HISTORY_SESSION`    |
| `host`        | from `$HOSTNAME`                                 |
| `cwd`         | working directory the command ran in             |
| `exit_code`   | exit status                                      |
| `duration_ms` | wall clock runtime, null when unmeasured         |
| `command`     | the command line as bash recorded it             |

Migrations run on open, so an existing v1 database gains `duration_ms` in place;
rows written before the upgrade keep a null duration.

## Usage

Record a command; the command text comes from arguments or stdin:

```sh
printf '%s' "$cmd" | cli-history log --exit-code "$?" --cwd "$PWD" --duration-ms 251
cli-history log --exit-code 0 -- git status
```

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
cli-history search --tsv | fzf           # legacy tab-delimited fields
```

The default output is `timestamp  exit  duration  cwd  command`. `--tsv` stays at
the four legacy fields (`timestamp \t cwd \t exit_code \t command`) so existing
consumers of the plaintext logs keep working.

`--since` accepts `45s`, `30m`, `12h`, `7d`, `2w`, `2025-12-01` or
`2025-12-01T09:30:00`. Absolute values are interpreted in the local time zone.

Ingest the legacy logs (safe to re-run; existing rows are skipped):

```sh
cli-history import ~/.logs/bash-history-*.log
cli-history import --dry-run ~/.logs/bash-history-2025-12-03.log
```

## Development

```sh
cargo fmt
cargo clippy --all --benches --tests --examples --all-features
cargo test
```
