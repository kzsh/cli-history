# Recipes run with this directory as the working directory, so the SQLite build
# flags in .cargo/config.toml always apply. Building from the repo root with a
# bare `cargo build` would miss them.

bin_dir := env('BIN_DIR', env('HOME') / 'bin')
target := env('CARGO_TARGET_DIR', justfile_directory() / 'target')

_default:
    @just --list

# Release build.
build:
    cargo build --release

# Debug build.
build-dev:
    cargo build

# Run the test suite.
test:
    cargo test

# Run a single test by name.
test-one name:
    cargo test {{ name }} -- --exact --nocapture

fmt:
    cargo fmt

# Formatting and lints, as enforced before handoff.
lint:
    cargo fmt --check
    cargo clippy --all --benches --tests --examples --all-features -- -D warnings

# Everything that has to pass before a change is done.
check: lint test

# Cross-compile the release targets into dist/. Needs Docker and cross.
dist:
    ./scripts/build.sh

# Upload dist/ to the rolling `latest` GitHub release.
publish:
    ./scripts/publish.sh

# Versioned GitHub release from dist/, plus a local git tag. Skips a version
# that is already published; `just release --force` replaces it.
release *args:
    ./scripts/publish.sh --release {{ args }}

# Build and install into $BIN_DIR (default ~/bin).
install: build
    install -Dm755 {{ target }}/release/cli-history {{ bin_dir }}/cli-history

# Print the SQLite build options the bundled amalgamation was compiled with.
compile-options: build
    #!/usr/bin/env bash
    set -euo pipefail
    db="$(mktemp -d)/probe.db"
    {{ target }}/release/cli-history --db "$db" log --exit-code 0 -- probe
    {{ target }}/release/cli-history --db "$db" sql "SELECT * FROM pragma_compile_options"
    rm -rf "$(dirname "$db")"

# Ingest the legacy plaintext logs. Idempotent.
import glob='~/.logs/bash-history-*.log': build
    #!/usr/bin/env bash
    set -euo pipefail
    shopt -s nullglob
    files=({{ glob }})
    if [[ ${#files[@]} -eq 0 ]]; then
        echo "no files matched {{ glob }}" >&2
        exit 1
    fi
    {{ target }}/release/cli-history import "${files[@]}"

# Where the database lives.
db-path: build
    @{{ target }}/release/cli-history path

clean:
    cargo clean
