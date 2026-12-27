#!/bin/sh
# usage: scripts/vendor.sh DIR
#
# Writes every dependency Cargo.lock pins to DIR/vendor, and the source
# replacement for them to DIR/.cargo/config.toml, so that
# `scripts/release-build.sh --vendor DIR` or `docker build
# --build-context vendor=DIR` builds with no network at all.
# This step does need the network, or a filled CARGO_HOME. The release
# workflow runs it once per tag and publishes DIR as a release asset; the
# sources are never committed.
set -eu

[ "$#" -eq 1 ] || { echo "usage: $0 DIR" >&2; exit 2; }
root=$(cd "$(dirname "$0")/.." && pwd)
[ ! -e "$1/vendor" ] || { echo "vendor: $1/vendor already exists" >&2; exit 2; }
mkdir -p "$1/.cargo"
cd "$1"

# Run from DIR so that the printed `directory` is the relative "vendor", which
# cargo resolves against DIR wherever the bundle is unpacked.
cargo vendor --manifest-path "$root/Cargo.toml" \
    --locked --versioned-dirs vendor >config.toml.part
mv config.toml.part .cargo/config.toml
