#!/bin/sh
# The owner's approval of a release: signs the checksums of every file of the
# release dir with the owner's SSH key in the version's namespace, then runs
# verify-release.sh on the result. Runs on the owner's machine only: the key
# never goes to CI. See docs/release-signing.md.
#
# usage: sign-release.sh --release-dir DIR --tag vX.Y.Z --repo GITDIR
#                        --key KEYFILE --signers FILE [--component server|gq]
#
# The server and `gq` come from separate workflows, so each is signed by its
# own run over its own dir, and neither run needs the other's files:
#   server (default)  writes and signs SHA256SUMS, provenance.txt included.
#                     A `gq-*` file in the dir is refused, not skipped.
#   gq                signs CI's gq-SHA256SUMS as published, once it matches
#                     the dir, which holds `gq-*` files only.
#
# --key is the private key, or its .pub with the private half in ssh-agent;
# ssh-keygen asks for its passphrase itself. A SHA256SUMS already in the dir
# (from CI) must list exactly the files there, or nothing is signed; only
# provenance.txt, which the owner may have added, can be missing from it.
#
# Exit codes: 0 signed and verified, 1 refused or failed, 2 usage error.

set +x
set -eu

RELEASE_DIR=
TAG=
REPO=
KEY=
SIGNERS=
COMPONENT=server

usage() {
    cat >&2 <<'USAGE'
usage: sign-release.sh --release-dir DIR --tag vX.Y.Z --repo GITDIR --key KEYFILE --signers FILE
                       [--component server|gq]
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
    --release-dir | --tag | --repo | --key | --signers | --component)
        [ $# -ge 2 ] || die_usage "$1 needs a value"
        case "$1" in
        --release-dir) RELEASE_DIR=$2 ;;
        --tag) TAG=$2 ;;
        --repo) REPO=$2 ;;
        --key) KEY=$2 ;;
        --signers) SIGNERS=$2 ;;
        --component) COMPONENT=$2 ;;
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
case "$COMPONENT" in
server | gq) ;;
*) die_usage "--component must be server or gq" ;;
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

if [ "$COMPONENT" = gq ]; then
    SUMS_NAME=gq-SHA256SUMS
    NAMESPACE=gitquarry-release-$TAG-gq
    # CI's list is what tells an incomplete download from a complete one.
    [ -f "$RELEASE_DIR/$SUMS_NAME" ] || fail "$SUMS_NAME missing: gq-release has not finished, or was not downloaded"
else
    SUMS_NAME=SHA256SUMS
    NAMESPACE=gitquarry-release-$TAG
    [ -f "$RELEASE_DIR/provenance.txt" ] || fail "provenance.txt missing (make-provenance.sh)"
    # What is signed is the owner's word that the build came from this tag.
    prov_tag=$(sed -n 's/^tag: //p' "$RELEASE_DIR/provenance.txt")
    [ "$prov_tag" = "$TAG" ] || fail "provenance.txt is for another tag"
fi
SUMS=$RELEASE_DIR/$SUMS_NAME

TMP=$(mktemp -d "${TMPDIR:-/tmp}/gq-sign.XXXXXX")
trap 'rm -rf "$TMP"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

for path in "$RELEASE_DIR"/*; do
    [ -e "$path" ] || continue
    name=${path##*/}
    case "$name" in
    "$SUMS_NAME" | "$SUMS_NAME.sig") continue ;;
    esac
    case "$COMPONENT:$name" in
    gq:gq-*) ;;
    gq:*) fail "$name is not a gq file; sign it with --component server, in its own dir" ;;
    server:gq-*) fail "$name is a gq file; move the gq-* files to their own dir and sign them with --component gq" ;;
    esac
    [ -f "$path" ] && [ ! -L "$path" ] || fail "$name is not a regular file"
    case "$name" in
    *[!A-Za-z0-9._+-]* | [.-]*) fail "$name: file names are limited to [A-Za-z0-9._+-]" ;;
    esac
    printf '%s  %s\n' "$(sha256 "$path")" "$name"
done >"$TMP/sums"
[ -s "$TMP/sums" ] || fail "the release dir holds no file to sign"

if [ -f "$SUMS" ]; then
    # Compared sorted: CI lists its files in another order.
    LC_ALL=C sort "$SUMS" >"$TMP/given"
    LC_ALL=C sort "$TMP/sums" >"$TMP/found"
    if [ "$COMPONENT" = server ] && ! grep -q '  provenance\.txt$' "$TMP/given"; then
        grep -v '  provenance\.txt$' "$TMP/found" >"$TMP/ci" || true
        mv "$TMP/ci" "$TMP/found"
    fi
    cmp -s "$TMP/given" "$TMP/found" || fail "the $SUMS_NAME in the release dir differs from the files; not signing"
fi
# gq's list stays as CI published it, so only its signature needs uploading.
[ "$COMPONENT" = gq ] || cp "$TMP/sums" "$SUMS"
rm -f "$SUMS.sig"
ssh-keygen -q -Y sign -f "$KEY" -n "$NAMESPACE" "$SUMS" || fail "ssh-keygen could not sign"

sh "$(dirname "$0")/verify-release.sh" --release-dir "$RELEASE_DIR" --tag "$TAG" --repo "$REPO" \
    --signers "$SIGNERS" --component "$COMPONENT"
if [ "$COMPONENT" = server ]; then
    printf 'sign-release: the gq-* files are NOT covered; sign them with --component gq\n' >&2
fi
