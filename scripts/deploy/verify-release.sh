#!/bin/sh
# Verifies a GitQuarry release before the deploy touches anything: the tag's
# signature, the owner's signature over SHA256SUMS for this version, every
# file's hash, and that the tag points at the commit the provenance record
# was built from. See docs/release-signing.md for the trust model.
#
# usage: verify-release.sh --release-dir DIR --tag vX.Y.Z --repo GITDIR
#                          --signers FILE [--component server|gq]
#
# --component gq checks a dir with every `gq-*` file of the release against
# gq-SHA256SUMS, which the owner signs apart; it has no provenance record.
#
# Exit codes: 0 every check passed (one `verify-release: OK` line on stdout),
# 1 a check failed (one `verify-release: FAIL reason` line on stderr, the
# checks after it are not run), 2 usage error (nothing was checked).
#
# Reads only: it writes nothing but its own temp dir, and never fetches.
#
# git verify-tag: https://git-scm.com/docs/git-verify-tag
# ssh-keygen -Y verify / find-principals and the allowed signers format:
# https://man.openbsd.org/ssh-keygen#ALLOWED_SIGNERS

set +x
set -eu

RELEASE_DIR=
TAG=
REPO=
SIGNERS=
COMPONENT=server

usage() {
    cat >&2 <<'USAGE'
usage: verify-release.sh --release-dir DIR --tag vX.Y.Z --repo GITDIR --signers FILE
                         [--component server|gq]
USAGE
    exit 2
}

die_usage() {
    printf 'verify-release: %s\n' "$1" >&2
    exit 2
}

fail() {
    printf 'verify-release: FAIL %s\n' "$1" >&2
    exit 1
}

while [ $# -gt 0 ]; do
    case "$1" in
    --release-dir | --tag | --repo | --signers | --component)
        [ $# -ge 2 ] || die_usage "$1 needs a value"
        case "$1" in
        --release-dir) RELEASE_DIR=$2 ;;
        --tag) TAG=$2 ;;
        --repo) REPO=$2 ;;
        --signers) SIGNERS=$2 ;;
        --component) COMPONENT=$2 ;;
        esac
        shift 2
        ;;
    -h | --help) usage ;;
    *) die_usage "unknown argument" ;;
    esac
done

[ -n "$RELEASE_DIR" ] && [ -n "$TAG" ] && [ -n "$REPO" ] && [ -n "$SIGNERS" ] || usage

# The tag ends up in a ref name, a git argument and the signature namespace.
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
[ -r "$SIGNERS" ] && [ -s "$SIGNERS" ] || die_usage "--signers is not a readable, non-empty file"
[ -d "$REPO" ] || die_usage "--repo is not a directory"
# git -C resolves a relative allowedSignersFile against the repo, not here.
case "$SIGNERS" in
/*) ;;
*) SIGNERS=$PWD/$SIGNERS ;;
esac

for tool in git ssh-keygen; do
    command -v "$tool" >/dev/null 2>&1 || die_usage "$tool is required"
done
if command -v sha256sum >/dev/null 2>&1; then
    sha256() { sha256sum <"$1" | cut -d' ' -f1; }
elif command -v shasum >/dev/null 2>&1; then
    sha256() { shasum -a 256 <"$1" | cut -d' ' -f1; }
else
    die_usage "sha256sum or shasum is required"
fi

# The namespace carries the version, so a signature the owner made for one
# release never verifies as another's. git signs tags in the `git` one.
# gq's differs from the server's, so neither list passes for the other's.
if [ "$COMPONENT" = gq ]; then
    SUMS_NAME=gq-SHA256SUMS
    NAMESPACE=gitquarry-release-$TAG-gq
else
    SUMS_NAME=SHA256SUMS
    NAMESPACE=gitquarry-release-$TAG
fi
SUMS=$RELEASE_DIR/$SUMS_NAME
SIG=$SUMS.sig
PROVENANCE_NAME=provenance.txt

# Neither the caller's git config nor the repo's may choose the verifier
# (gpg.ssh.program) or relax trust; gpg is never consulted.
unset GIT_TRACE GIT_TRACE_SETUP GIT_DIR GIT_WORK_TREE
GIT_CONFIG_GLOBAL=/dev/null
GIT_CONFIG_NOSYSTEM=1
export GIT_CONFIG_GLOBAL GIT_CONFIG_NOSYSTEM

TMP=$(mktemp -d "${TMPDIR:-/tmp}/gq-verify.XXXXXX")
trap 'rm -rf "$TMP"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
GNUPGHOME=$TMP/gnupg
export GNUPGHOME

# (a) The tag: annotated, named as asked, signed with an SSH key whose
# principal is in the signers list. minTrustLevel=fully also refuses a key
# outside the list on a git that would otherwise accept it as "Good"
# without a principal.
git -C "$REPO" rev-parse -q --verify "refs/tags/$TAG" >/dev/null 2>&1 || fail "tag $TAG not found in the repo"
[ "$(git -C "$REPO" cat-file -t "refs/tags/$TAG" 2>/dev/null)" = tag ] || fail "tag $TAG is not an annotated tag"
git -C "$REPO" cat-file tag "refs/tags/$TAG" >"$TMP/tag" 2>/dev/null || fail "tag $TAG cannot be read"
[ "$(sed -n 's/^tag //p;/^$/q' "$TMP/tag")" = "$TAG" ] || fail "tag object of $TAG names another tag"
grep -q '^-----BEGIN SSH SIGNATURE-----$' "$TMP/tag" || fail "tag $TAG carries no SSH signature"
git -C "$REPO" -c gpg.format=ssh -c gpg.ssh.program=ssh-keygen -c gpg.ssh.allowedSignersFile="$SIGNERS" \
    -c gpg.ssh.revocationFile= -c gpg.minTrustLevel=fully verify-tag "refs/tags/$TAG" >/dev/null 2>&1 ||
    fail "tag $TAG signature is not from a key in the signers list"
TAG_COMMIT=$(git -C "$REPO" rev-parse -q --verify "refs/tags/$TAG^{commit}") || fail "tag $TAG does not point at a commit"

# (b) $SUMS_NAME signed by a listed signer in this version's namespace.
[ -f "$SUMS" ] || fail "$SUMS_NAME missing"
[ -f "$SIG" ] || fail "$SUMS_NAME.sig missing"
ssh-keygen -Y find-principals -s "$SIG" -f "$SIGNERS" >"$TMP/principals" 2>/dev/null ||
    fail "$SUMS_NAME signature is not from a key in the signers list"
VERIFIED=0
while read -r principal; do
    [ -n "$principal" ] || continue
    if ssh-keygen -Y verify -f "$SIGNERS" -I "$principal" -n "$NAMESPACE" -s "$SIG" <"$SUMS" >/dev/null 2>&1; then
        VERIFIED=1
        break
    fi
done <"$TMP/principals"
[ "$VERIFIED" = 1 ] || fail "$SUMS_NAME signature does not verify for $TAG (altered, or signed for another version)"

# (c) Every file the sums list matches, and nothing else is in the dir: a
# deploy only ever uses files this run vouched for.
# mawk has no regex intervals, so the 64 hex digits are checked by length.
awk -v tmp="$TMP" '
    {
        hash = substr($0, 1, 64)
        mode = substr($0, 65, 2)
        name = substr($0, 67)
        if (length(hash) != 64 || hash !~ /^[0-9a-f]+$/ || (mode != "  " && mode != " *") ||
            name !~ /^[A-Za-z0-9_+][A-Za-z0-9._+-]*$/) {
            print "malformed line " NR > (tmp "/awkerr")
            exit 1
        }
        if (name in seen) { print "duplicate entry " name > (tmp "/awkerr"); exit 1 }
        seen[name] = 1
        print hash " " name
    }
' "$SUMS" >"$TMP/sums" || fail "$SUMS_NAME: $(cat "$TMP/awkerr")"
[ -s "$TMP/sums" ] || fail "$SUMS_NAME lists no file"
while read -r want name; do
    [ -f "$RELEASE_DIR/$name" ] && [ ! -L "$RELEASE_DIR/$name" ] || fail "$name listed in $SUMS_NAME but missing"
    [ "$(sha256 "$RELEASE_DIR/$name")" = "$want" ] || fail "$name does not match its $SUMS_NAME entry"
done <"$TMP/sums"
for path in "$RELEASE_DIR"/* "$RELEASE_DIR"/.[!.]*; do
    [ -e "$path" ] || [ -L "$path" ] || continue
    name=${path##*/}
    case "$name" in
    "$SUMS_NAME" | "$SUMS_NAME.sig") continue ;;
    esac
    cut -d' ' -f2- "$TMP/sums" | grep -qxF "$name" || fail "$name is in the release dir but not in $SUMS_NAME"
done

if [ "$COMPONENT" = gq ]; then
    printf 'verify-release: OK %s commit %s\n' "$TAG" "$TAG_COMMIT"
    exit 0
fi

# The provenance record is covered by the sums, so from here on it is the
# owner's word: same tag, and the tag points at the commit it was built from.
cut -d' ' -f2- "$TMP/sums" | grep -qxF "$PROVENANCE_NAME" || fail "$PROVENANCE_NAME not listed in $SUMS_NAME"
for key in format tag commit; do
    [ "$(grep -c "^$key: " "$RELEASE_DIR/$PROVENANCE_NAME" || true)" = 1 ] ||
        fail "$PROVENANCE_NAME must have exactly one $key line"
done
field() { sed -n "s/^$1: //p" "$RELEASE_DIR/$PROVENANCE_NAME"; }
[ "$(field format)" = "gitquarry-provenance 1" ] || fail "$PROVENANCE_NAME has an unknown format"
[ "$(field tag)" = "$TAG" ] || fail "$PROVENANCE_NAME is for another tag"
PROV_COMMIT=$(field commit)
[ "$PROV_COMMIT" = "$TAG_COMMIT" ] || fail "tag $TAG points at $TAG_COMMIT, provenance records $PROV_COMMIT"

printf 'verify-release: OK %s commit %s\n' "$TAG" "$TAG_COMMIT"
