#!/bin/sh
# usage: scripts/check-toolchain.sh [--version | --image] [ROOT]
#
# Cargo.toml's `rust-version` is the toolchain of CI, the image and the release
# binaries, and the builder stage of deploy/Dockerfile holds the one digest
# pin of the `rust:` image. Fails if they disagree or if a workflow spells out
# either one again. `--version` and `--image` also print the value, for the
# workflows to use.
set -eu

print=
case ${1:-} in
--version | --image) print=$1 && shift ;;
esac
cd "${1:-$(dirname "$0")/..}"

fail() {
    echo "check-toolchain: $*" >&2
    exit 1
}

version=$(sed -n 's/^rust-version *= *"\([0-9.]*\)"$/\1/p' Cargo.toml)
[ -n "$version" ] || fail "no rust-version in Cargo.toml"

image=$(sed -n 's/^FROM \(rust:[^ ]*\) AS builder$/\1/p' deploy/Dockerfile)
case $image in
"rust:$version-bookworm@sha256:"*) ;;
*) fail "deploy/Dockerfile builds with '$image', Cargo.toml says rust-version $version: move both in one commit" ;;
esac
printf '%s\n' "${image##*@sha256:}" | grep -Eqx '[0-9a-f]{64}' || fail "malformed digest in '$image'"

if grep -rnE 'rust:[0-9]|RUST_VERSION: *"?[0-9]|toolchain install +[0-9]' .github/workflows .github/actions >&2; then
    fail "the lines above pin a toolchain of their own instead of reading this script"
fi
grep -qF "Needs Rust $version+" README.md || fail "README.md does not say 'Needs Rust $version+'"

case $print in
--version) echo "$version" ;;
--image) echo "$image" ;;
esac
