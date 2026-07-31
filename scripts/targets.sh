# Release targets and binary name, shared by build.sh and publish.sh.
#
# Static musl builds only: the binary is dropped onto machines whose glibc
# version is not known ahead of time.

BIN=cli-history

TARGETS=(
    x86_64-unknown-linux-musl
    aarch64-unknown-linux-musl
)
