#!/bin/sh
# Writes the provenance record of a release build: which tag and commit,
# which base image, which rustc, which Cargo.lock. Run where the build ran
# (CI or the owner's machine); the record only becomes trusted once the
# owner signs SHA256SUMS over it (sign-release.sh). Format in
# docs/release-signing.md.
#
# usage: make-provenance.sh --repo GITDIR --tag vX.Y.Z
#                           --base-image IMAGE@sha256:HEX
#                           [--rustc "rustc 1.98.0 (...)"] --out FILE
#
# --rustc defaults to `rustc --version` here; pass the builder's own when
# the build ran in a container. The commit and Cargo.lock are read from the
# tag, never from the working tree.
#
# Exit codes: 0 written, 1 a value could not be read, 2 usage error.

set +x
set -eu

REPO=
TAG=
BASE_IMAGE=
RUSTC=
OUT=

usage() {
    cat >&2 <<'USAGE'
usage: make-provenance.sh --repo GITDIR --tag vX.Y.Z --base-image IMAGE@sha256:HEX
                          [--rustc VERSION] --out FILE
USAGE
    exit 2
}

die_usage() {
    printf 'make-provenance: %s\n' "$1" >&2
    exit 2
}

fail() {
    printf 'make-provenance: %s\n' "$1" >&2
    exit 1
}

while [ $# -gt 0 ]; do
    case "$1" in
    --repo | --tag | --base-image | --rustc | --out)
        [ $# -ge 2 ] || die_usage "$1 needs a value"
        case "$1" in
        --repo) REPO=$2 ;;
        --tag) TAG=$2 ;;
        --base-image) BASE_IMAGE=$2 ;;
        --rustc) RUSTC=$2 ;;
        --out) OUT=$2 ;;
        esac
        shift 2
        ;;
    -h | --help) usage ;;
    *) die_usage "unknown argument" ;;
    esac
done

[ -n "$REPO" ] && [ -n "$TAG" ] && [ -n "$BASE_IMAGE" ] && [ -n "$OUT" ] || usage
case "$TAG" in
v[0-9]*.[0-9]*.[0-9]*) ;;
*) die_usage "--tag must be vMAJOR.MINOR.PATCH" ;;
esac
case "${TAG#v}" in
*[!0-9.]* | *..* | .* | *.) die_usage "--tag must be vMAJOR.MINOR.PATCH" ;;
esac
# A tag like rust:1.98-bookworm can be repointed; only a digest names one image.
case "$BASE_IMAGE" in
*@sha256:*) ;;
*) die_usage "--base-image must be pinned by digest (IMAGE@sha256:HEX)" ;;
esac
digest=${BASE_IMAGE##*@sha256:}
[ ${#digest} = 64 ] || die_usage "--base-image digest must be 64 hex digits"
case "$digest" in
*[!0-9a-f]*) die_usage "--base-image digest must be 64 hex digits" ;;
esac
case "$BASE_IMAGE$RUSTC" in
*'
'*) die_usage "values must be one line" ;;
esac

if command -v sha256sum >/dev/null 2>&1; then
    sha256() { sha256sum | cut -d' ' -f1; }
elif command -v shasum >/dev/null 2>&1; then
    sha256() { shasum -a 256 | cut -d' ' -f1; }
else
    die_usage "sha256sum or shasum is required"
fi

GIT_CONFIG_GLOBAL=/dev/null
GIT_CONFIG_NOSYSTEM=1
export GIT_CONFIG_GLOBAL GIT_CONFIG_NOSYSTEM

COMMIT=$(git -C "$REPO" rev-parse -q --verify "refs/tags/$TAG^{commit}") || fail "tag $TAG not found"
git -C "$REPO" cat-file -e "$COMMIT:Cargo.lock" 2>/dev/null || fail "no Cargo.lock at $TAG"
LOCK_SHA=$(git -C "$REPO" cat-file blob "$COMMIT:Cargo.lock" | sha256)
if [ -z "$RUSTC" ]; then
    RUSTC=$(rustc --version) || fail "rustc not found; pass --rustc"
fi

{
    printf 'format: gitquarry-provenance 1\n'
    printf 'tag: %s\n' "$TAG"
    printf 'commit: %s\n' "$COMMIT"
    printf 'base-image: %s\n' "$BASE_IMAGE"
    printf 'rustc: %s\n' "$RUSTC"
    printf 'cargo-lock-sha256: %s\n' "$LOCK_SHA"
} >"$OUT"
