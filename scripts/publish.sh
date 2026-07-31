#!/usr/bin/env bash
#
# Publish dist/ artifacts to GitHub releases on kzsh/cli-history.
#
# Without --release: uploads unversioned artifacts to a rolling "latest"
# GitHub release, replacing whatever was there. No versioned release entity is
# created and no git tag is applied. Useful for pushing an updated binary
# without bumping the version.
#
# With --release: publishes v<version> from Cargo.toml, once. The versioned
# artifacts carry the version in their file names, so an already published
# version is left alone rather than being overwritten:
#
#   release absent                 -> create it, upload everything, tag locally
#   release present, assets whole  -> nothing to do; bump the version first
#   release present, assets partial-> upload only what is missing
#   --force                        -> delete the release and republish it
#
# Prerequisites:
#   - gh (GitHub CLI): https://cli.github.com
#   - gh auth login
#   - dist/ populated by scripts/build.sh
#
# Usage:
#   ./scripts/publish.sh                     # rolling latest
#   ./scripts/publish.sh --release           # versioned release + git tag
#   ./scripts/publish.sh --release --force   # replace an existing version

set -euo pipefail

cd "$(dirname "$0")/.."

source scripts/targets.sh

REPO="kzsh/cli-history"
DIST="${DIST:-dist}"
DO_RELEASE=false
FORCE=false

for arg in "$@"; do
    case "$arg" in
        --release) DO_RELEASE=true ;;
        --force) FORCE=true ;;
        *) echo "error: unknown argument: $arg" >&2; exit 1 ;;
    esac
done

if [[ "$FORCE" == true && "$DO_RELEASE" == false ]]; then
    echo "error: --force only applies to --release; latest is always replaced" >&2
    exit 1
fi

command -v gh &>/dev/null || {
    echo "error: gh not found. Install from https://cli.github.com" >&2
    exit 1
}

VERSION="$(grep '^version' Cargo.toml | head -1 | sed 's/.*"\(.*\)"/\1/')"
VERSION_TAG="v$VERSION"

# Built from the target list rather than a glob, so stale artifacts from an
# earlier version are never picked up.
artifacts=()
for target in "${TARGETS[@]}"; do
    built="$DIST/$BIN-$target"
    if [[ ! -f "$built" ]]; then
        echo "error: $built missing. Run scripts/build.sh first." >&2
        exit 1
    fi
    if [[ "$DO_RELEASE" == true ]]; then
        # Versioned names only, so a file from a release is never mistaken for
        # one from the rolling latest.
        versioned="$DIST/$BIN-$VERSION-$target"
        cp "$built" "$versioned"
        artifacts+=("$versioned")
    else
        artifacts+=("$built")
    fi
done

if [[ "$DO_RELEASE" == true ]]; then
    TAG="$VERSION_TAG"
else
    TAG="latest"
fi

checksums="$DIST/SHA256SUMS"
(cd "$DIST" && sha256sum "${artifacts[@]#"$DIST/"}" > "$(basename "$checksums")")
artifacts+=("$checksums")

tag_locally() {
    if git rev-parse "$VERSION_TAG" &>/dev/null; then
        git tag -f "$VERSION_TAG"
        echo "Re-tagged local commit $(git rev-parse --short HEAD) as $VERSION_TAG"
    else
        git tag "$VERSION_TAG"
        echo "Tagged local commit $(git rev-parse --short HEAD) as $VERSION_TAG"
    fi
}

create_release() {
    # gh prints the release URL; the script reports it at the end for every
    # path, including the ones that only upload assets.
    gh release create "$TAG" \
        --repo "$REPO" \
        --title "$TAG" \
        --notes '' \
        "${artifacts[@]}" >/dev/null
}

echo "Tag:        $TAG"
echo "Repo:       $REPO"
echo "Artifacts:"
for f in "${artifacts[@]}"; do
    printf "  %s\n" "$(basename "$f")"
done
echo ""

published=false
if gh release view "$TAG" --repo "$REPO" &>/dev/null; then
    published=true
fi

if [[ "$DO_RELEASE" == false ]]; then
    # Rolling: the tag carries no version, so replacing it is the whole point.
    if [[ "$published" == true ]]; then
        gh release delete "$TAG" --repo "$REPO" --cleanup-tag --yes
    fi
    create_release
elif [[ "$published" == false ]]; then
    create_release
    tag_locally
elif [[ "$FORCE" == true ]]; then
    echo "$TAG already exists on $REPO — deleting and re-releasing."
    gh release delete "$TAG" --repo "$REPO" --cleanup-tag --yes
    create_release
    tag_locally
else
    mapfile -t present < <(gh release view "$TAG" --repo "$REPO" \
        --json assets --jq '.assets[].name')
    missing=()
    for f in "${artifacts[@]}"; do
        name="$(basename "$f")"
        [[ "$name" == "$(basename "$checksums")" ]] && continue
        printf '%s\n' "${present[@]}" | grep -qxF "$name" || missing+=("$f")
    done

    if [[ ${#missing[@]} -eq 0 ]]; then
        echo "$TAG is already published with every artifact. Nothing to do."
        echo "Bump version in Cargo.toml, or re-run with --force to replace it."
        exit 0
    fi

    echo "$TAG exists but is missing ${#missing[@]} artifact(s); uploading those."
    # The checksum file covers the whole release, so it is always replaced.
    gh release upload "$TAG" --repo "$REPO" --clobber "${missing[@]}" "$checksums"
fi

echo "Published: https://github.com/$REPO/releases/tag/$TAG"
