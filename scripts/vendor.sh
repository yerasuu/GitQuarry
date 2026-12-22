#!/bin/sh
# usage: scripts/vendor.sh DIR
#
# Writes every dependency Cargo.lock pins (crates.io and the `s3db` git ones)
# to DIR/vendor, and the source replacement for them to DIR/.cargo/config.toml,
# so that `scripts/release-build.sh --vendor DIR` or
# `docker build --build-context vendor=DIR` builds with no network at all.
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
# cargo resolves against DIR wherever the bundle is unpacked. That also leaves
# the repository's .cargo/config.toml out of reach, hence the variable.
CARGO_NET_GIT_FETCH_WITH_CLI=true cargo vendor --manifest-path "$root/Cargo.toml" \
    --locked --versioned-dirs vendor >config.toml.part
mv config.toml.part .cargo/config.toml

# `s3db`'s build.rs fails without ../../tag-changelog/v<version>.md, a file of
# its own workspace that `cargo vendor` leaves behind: beside DIR/vendor is
# where that relative path lands.
# Asked from the repository: from here the new config answers with DIR/vendor.
manifest=$(cd "$root" && cargo metadata --locked --format-version 1 |
    grep -o '"manifest_path":"[^"]*/git/checkouts/s3db[^"]*/crates/s3db/Cargo.toml"' |
    head -n 1 | cut -d '"' -f 4)
[ -n "$manifest" ] || { echo "vendor: no s3db checkout in cargo metadata" >&2; exit 1; }
cp -R "${manifest%/crates/s3db/Cargo.toml}/tag-changelog" tag-changelog
