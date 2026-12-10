#!/bin/sh
# The owner's approval of a release: writes SHA256SUMS over every file of
# the release dir (artifacts and provenance.txt) and signs it with the
# owner's SSH key in the version's namespace, then runs verify-release.sh
# on the result. Runs on the owner's machine only: the key never goes to CI.
# See docs/release-signing.md.
#
# usage: sign-release.sh --release-dir DIR --tag vX.Y.Z --repo GITDIR
#                        --key KEYFILE --signers FILE
#
# --key is the private key, or its .pub with the private half in ssh-agent;
# ssh-keygen asks for its passphrase itself. A SHA256SUMS already in the dir
# (from CI) must match what this run computes, or nothing is signed.
#
# Exit codes: 0 signed and verified, 1 refused or failed, 2 usage error.

set +x
set -eu

RELEASE_DIR=
TAG=
REPO=
KEY=
SIGNERS=

usage() {
    cat >&2 <<'USAGE'
usage: sign-release.sh --release-dir DIR --tag vX.Y.Z --repo GITDIR --key KEYFILE --signers FILE
USAGE
    exit 2
}

die_usage() {
    printf 'sign-release: %s\n' "$1" >&2
    exit 2
}

fail() {
    printf 'sign-release: %s\n' "$1" >&2
    exit 1
}

while [ $# -gt 0 ]; do
    case "$1" in
    --release-dir | --tag | --repo | --key | --signers)
        [ $# -ge 2 ] || die_usage "$1 needs a value"
        case "$1" in
        --release-dir) RELEASE_DIR=$2 ;;
        --tag) TAG=$2 ;;
        --repo) REPO=$2 ;;
        --key) KEY=$2 ;;
        --signers) SIGNERS=$2 ;;
        esac
        shift 2
        ;;
    -h | --help) usage ;;
    *) die_usage "unknown argument" ;;
    esac
done

[ -n "$RELEASE_DIR" ] && [ -n "$TAG" ] && [ -n "$REPO" ] && [ -n "$KEY" ] && [ -n "$SIGNERS" ] || usage
case "$TAG" in
v[0-9]*.[0-9]*.[0-9]*) ;;
*) die_usage "--tag must be vMAJOR.MINOR.PATCH" ;;
esac
case "${TAG#v}" in
*[!0-9.]* | *..* | .* | *.) die_usage "--tag must be vMAJOR.MINOR.PATCH" ;;
esac
[ -d "$RELEASE_DIR" ] || die_usage "--release-dir is not a directory"
[ -r "$KEY" ] || die_usage "--key is not readable"

if command -v sha256sum >/dev/null 2>&1; then
    sha256() { sha256sum <"$1" | cut -d' ' -f1; }
elif command -v shasum >/dev/null 2>&1; then
    sha256() { shasum -a 256 <"$1" | cut -d' ' -f1; }
else
    die_usage "sha256sum or shasum is required"
fi

SUMS=$RELEASE_DIR/SHA256SUMS
[ -f "$RELEASE_DIR/provenance.txt" ] || fail "provenance.txt missing (make-provenance.sh)"
# What is signed is the owner's word that the build came from this tag.
prov_tag=$(sed -n 's/^tag: //p' "$RELEASE_DIR/provenance.txt")
[ "$prov_tag" = "$TAG" ] || fail "provenance.txt is for another tag"

TMP=$(mktemp -d "${TMPDIR:-/tmp}/gq-sign.XXXXXX")
trap 'rm -rf "$TMP"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

for path in "$RELEASE_DIR"/*; do
    [ -e "$path" ] || continue
    name=${path##*/}
    case "$name" in
    SHA256SUMS | SHA256SUMS.sig) continue ;;
    esac
    [ -f "$path" ] && [ ! -L "$path" ] || fail "$name is not a regular file"
    case "$name" in
    *[!A-Za-z0-9._+-]* | [.-]*) fail "$name: file names are limited to [A-Za-z0-9._+-]" ;;
    esac
    printf '%s  %s\n' "$(sha256 "$path")" "$name"
done >"$TMP/SHA256SUMS"

if [ -f "$SUMS" ] && ! cmp -s "$SUMS" "$TMP/SHA256SUMS"; then
    fail "the SHA256SUMS in the release dir differs from the files; not signing"
fi
cp "$TMP/SHA256SUMS" "$SUMS"
rm -f "$SUMS.sig"
ssh-keygen -q -Y sign -f "$KEY" -n "gitquarry-release-$TAG" "$SUMS" || fail "ssh-keygen could not sign"

exec sh "$(dirname "$0")/verify-release.sh" --release-dir "$RELEASE_DIR" --tag "$TAG" --repo "$REPO" \
    --signers "$SIGNERS"
