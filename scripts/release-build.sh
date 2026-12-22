#!/bin/sh
# usage: scripts/release-build.sh [--vendor DIR] [CARGO BUILD ARGS...]
#
# Builds the release binaries with the flags the published ones are built with,
# so that the release workflow, scripts/check-reproducible.sh and anyone
# rebuilding a tag can't drift apart. Without arguments it builds every shipped
# package. `--vendor DIR` is a bundle made by scripts/vendor.sh: the build then
# runs `--offline` from it.
#
# The same sha256 needs the same toolchain, C compiler and libc as well: the
# release uses the `rust:` image pinned in .github/workflows/release.yml.
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
vendor=
if [ "${1:-}" = --vendor ]; then
    [ "$#" -ge 2 ] || { echo "usage: $0 [--vendor DIR] [CARGO BUILD ARGS...]" >&2; exit 2; }
    vendor=$(cd "$2" && pwd)
    shift 2
fi
[ "$#" -gt 0 ] || set -- -p gitquarry -p gitquarry-tracker -p gitquarry-artifacts \
    -p gitquarry-federation -p gitquarry-cli

cd "$root"
SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-$(git log -1 --format=%ct)}
export SOURCE_DATE_EPOCH
cargo_home=${CARGO_HOME:-$HOME/.cargo}
target=${CARGO_TARGET_DIR:-$root/target}

# The linker flags are explained in deploy/Dockerfile. Of the remaps that match
# a path rustc takes the last, so the directories that can sit inside the
# checkout come after it.
RUSTFLAGS="-C link-arg=-Wl,-z,relro,-z,now -C link-arg=-Wl,-z,noexecstack"
RUSTFLAGS="$RUSTFLAGS --remap-path-prefix=$root=/build --remap-path-prefix=$cargo_home=/cargo"
RUSTFLAGS="$RUSTFLAGS --remap-path-prefix=$target=/build/target"
if [ -n "$vendor" ]; then
    RUSTFLAGS="$RUSTFLAGS --remap-path-prefix=$vendor/vendor=/vendor"
    set -- --offline --config "$vendor/.cargo/config.toml" "$@"
fi
export RUSTFLAGS

exec cargo build --release --locked "$@"
