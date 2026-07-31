#!/usr/bin/env bash
#
# Build every release target and collect the binaries into dist/.
# Targets are built inside Docker via cross, so the host needs only Docker
# and cross itself. The cross images supply the musl C toolchain that the
# bundled SQLite amalgamation is compiled with.
#
# Requirements:
#   - Docker (running)
#   - cross  (cargo install cross)
#
# Usage:
#   ./scripts/build.sh
#   DIST=out ./scripts/build.sh   # override output directory

set -euo pipefail

# The SQLite build flags live in .cargo/config.toml, which cargo finds by
# walking up from the working directory. Building from anywhere else would
# silently produce a differently configured binary.
cd "$(dirname "$0")/.."

source scripts/targets.sh

DIST="${DIST:-dist}"
mkdir -p "$DIST"

command -v cross &>/dev/null || {
    echo "error: cross not found. Install with: cargo install cross" >&2
    exit 1
}

docker info &>/dev/null || {
    echo "error: Docker is not running; cross needs it" >&2
    exit 1
}

for target in "${TARGETS[@]}"; do
    echo "==> $target"
    cross build --release --locked --target "$target"
    cp "target/$target/release/$BIN" "$DIST/$BIN-$target"
    echo "   -> $DIST/$BIN-$target"
done

echo ""
echo "Artifacts in $DIST/:"
for target in "${TARGETS[@]}"; do
    ls -lh "$DIST/$BIN-$target"
    file -b "$DIST/$BIN-$target"
done
