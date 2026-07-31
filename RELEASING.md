# Releasing

Releases are built locally and pushed with `gh`. Requires Docker,
[cross](https://github.com/cross-rs/cross) and the GitHub CLI.

```sh
just dist        # cross-compile every target into dist/
just publish     # upload dist/ to the rolling `latest` release
just release     # versioned release from dist/, plus a local git tag
```

Targets are listed in `scripts/targets.sh`: `x86_64-unknown-linux-musl` and
`aarch64-unknown-linux-musl`. Both link statically, including the bundled
SQLite.

`scripts/build.sh` runs from the repository root, so the `LIBSQLITE3_FLAGS` in
`.cargo/config.toml` apply inside the cross container.

`just publish` replaces the artifacts on the `latest` release, leaving the
version in `Cargo.toml` alone.

`just release` reads that version and publishes `v<version>` once, as
`cli-history-<version>-<target>`. An already published version is left alone;
`just release --force` replaces it.

