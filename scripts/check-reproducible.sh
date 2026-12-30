#!/bin/sh
# usage: scripts/check-reproducible.sh [--against DIR] [--vendor DIR] [CARGO BUILD ARGS...]
#
# Fails unless two builds of this tree give binaries with the same sha256.
# By default it builds twice from scratch, in target/repro. With
# `--against DIR` it builds once, in the usual target directory (which must be
# clean to prove anything), and compares with the binaries of the same name in
# DIR: the release workflow does that against what it is about to publish.
# The remaining arguments are scripts/release-build.sh's.
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
against=
if [ "${1:-}" = --against ]; then
    [ "$#" -ge 2 ] || { echo "usage: $0 [--against DIR] [--vendor DIR] [CARGO BUILD ARGS...]" >&2; exit 2; }
    against=$(cd "$2" && pwd)
    shift 2
fi

sums=$(mktemp -d)
trap 'rm -rf "$sums"' EXIT

# With `--target` cargo leaves the binaries in a directory of their own.
triple=
previous=
for arg in "$@"; do
    case $arg in
    --target=*) triple=${arg#--target=} ;;
    *) [ "$previous" != --target ] || triple=$arg ;;
    esac
    previous=$arg
done
release=${triple:+$triple/}release

# macOS before 15 has only shasum.
sha256() {
    if command -v sha256sum >/dev/null; then sha256sum "$@"; else shasum -a 256 "$@"; fi
}

# Hashes the executables of $1, by name.
hash_binaries() {
    (cd "$1" && find . -maxdepth 1 -type f -perm -u+x | LC_ALL=C sort | while read -r file; do sha256 "$file"; done)
}

if [ -n "$against" ]; then
    "$root/scripts/release-build.sh" "$@"
    hash_binaries "${CARGO_TARGET_DIR:-$root/target}/$release" >"$sums/second"
    # Only the names just built: DIR may hold a README and a LICENSE too.
    while read -r _ name; do
        # Git Bash's sha256sum marks a binary-mode name with `*`.
        (cd "$against" && sha256 "${name#\*}")
    done <"$sums/second" >"$sums/first"
else
    CARGO_TARGET_DIR=$root/target/repro
    export CARGO_TARGET_DIR
    for run in first second; do
        cargo clean --quiet --manifest-path "$root/Cargo.toml"
        "$root/scripts/release-build.sh" "$@"
        hash_binaries "$CARGO_TARGET_DIR/$release" >"$sums/$run"
    done
fi

[ -s "$sums/second" ] || { echo "check-reproducible: the build left no binary" >&2; exit 1; }
cat "$sums/second"
if ! diff "$sums/first" "$sums/second" >&2; then
    echo "check-reproducible: the two builds differ" >&2
    exit 1
fi
echo "ok   same sha256 in both builds"
