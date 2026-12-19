#!/bin/sh
# usage: scripts/check-hardening.sh ELF...
#
# Fails unless every ELF given is a position-independent executable with full
# RELRO (GNU_RELRO plus BIND_NOW) and a non-executable stack. The release
# workflow runs it on the tarball binaries and on the ones copied out of the
# image, so a flag lost from RUSTFLAGS or a toolchain default that changes
# stops the release instead of shipping silently. Needs binutils' readelf.
set -eu

[ "$#" -gt 0 ] || { echo "usage: $0 ELF..." >&2; exit 2; }
command -v readelf >/dev/null || { echo "check-hardening: readelf not found" >&2; exit 2; }

status=0
for bin in "$@"; do
    missing=""
    header=$(readelf -hW "$bin")
    segments=$(readelf -lW "$bin")
    dynamic=$(readelf -dW "$bin")

    # A PIE is ET_DYN with a program interpreter; a shared library is ET_DYN
    # without one.
    printf '%s\n' "$header" | grep -Eq '^ *Type: +DYN' || missing="$missing PIE"
    printf '%s\n' "$segments" | grep -q 'INTERP' || missing="$missing PIE(no-interpreter)"
    printf '%s\n' "$segments" | grep -q 'GNU_RELRO' || missing="$missing RELRO"
    # `-z now` shows as BIND_NOW, as NOW in FLAGS, or as NOW in FLAGS_1,
    # depending on the linker.
    printf '%s\n' "$dynamic" | grep -Eq '\(BIND_NOW\)|\(FLAGS(_1)?\).*[[:space:]]NOW' || missing="$missing BIND_NOW"
    # No GNU_STACK at all means an executable stack on most loaders.
    stack=$(printf '%s\n' "$segments" | grep 'GNU_STACK' || true)
    if [ -z "$stack" ]; then
        missing="$missing NX-stack(no-GNU_STACK)"
    elif printf '%s\n' "$stack" | grep -Eq 'RWE[[:space:]]'; then
        missing="$missing NX-stack"
    fi

    if [ -n "$missing" ]; then
        echo "FAIL $bin:$missing" >&2
        status=1
    else
        echo "ok   $bin: PIE, full RELRO, BIND_NOW, non-executable stack"
    fi
done
exit "$status"
