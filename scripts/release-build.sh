#!/bin/sh
# usage: scripts/release-build.sh [--vendor DIR] [CARGO BUILD ARGS...]
#
# Builds the release binaries with the flags the published ones are built with,
# so that the release workflow, scripts/check-reproducible.sh and anyone
# rebuilding a tag can't drift apart. Without arguments it builds every shipped
# package; the server's are Linux-only, so on macOS and Windows (Git Bash, MSVC)
# pass `-p gitquarry-cli`. `--vendor DIR` is a bundle made by scripts/vendor.sh: the build then
# runs `--offline` from it.
#
# The same sha256 needs the same toolchain, C compiler and libc as well: the
# release uses the `rust:` image pinned in deploy/Dockerfile.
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

# rustc knows Windows paths, not Git Bash's.
native() {
    if command -v cygpath >/dev/null; then cygpath -w "$1"; else printf '%s\n' "$1"; fi
}

# The ELF linker flags are explained in deploy/Dockerfile. On Windows the C
# runtime is linked in, so gq.exe doesn't need the Visual C++ redistributable,
# and /Brepro leaves the build time out of the file.
case $(uname -s) in
Linux) RUSTFLAGS="-C link-arg=-Wl,-z,relro,-z,now -C link-arg=-Wl,-z,noexecstack" ;;
MINGW* | MSYS*) RUSTFLAGS="-C target-feature=+crt-static -C link-arg=/Brepro" ;;
*) RUSTFLAGS= ;;
esac
# Of the remaps that match
# a path rustc takes the last, so the directories that can sit inside the
# checkout come after it.
RUSTFLAGS="$RUSTFLAGS --remap-path-prefix=$(native "$root")=/build"
RUSTFLAGS="$RUSTFLAGS --remap-path-prefix=$(native "$cargo_home")=/cargo"
RUSTFLAGS="$RUSTFLAGS --remap-path-prefix=$(native "$target")=/build/target"
if [ -n "$vendor" ]; then
    RUSTFLAGS="$RUSTFLAGS --remap-path-prefix=$(native "$vendor/vendor")=/vendor"
    set -- --offline --config "$vendor/.cargo/config.toml" "$@"
fi
export RUSTFLAGS

exec cargo build --release --locked "$@"
