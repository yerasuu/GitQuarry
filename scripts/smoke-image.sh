#!/bin/sh
# usage: scripts/smoke-image.sh IMAGE_REF VERSION ARCH
#
# Checks an image already present locally without a bucket, a config or the
# network: the platform, the image config the compose files rely on (user
# 10001, `gitquarry` entrypoint, a HEALTHCHECK), that every shipped binary
# reports VERSION, that the helpers git, ssh-keygen and gpg run as the image
# user, that no gitquarry.toml is baked in, and the binaries' hardening
# (scripts/check-hardening.sh, run on copies, on the host). A run of the
# server itself is deliberately absent: with no config it starts the setup
# wizard, which proves nothing about a configured deployment.
#
# The release workflow runs it on the dry-run build and on the published
# image before `latest` moves. DOCKER=podman runs it under podman (an image
# built with `podman build --format docker`, or the HEALTHCHECK is dropped).
set -eu

[ "$#" -eq 3 ] || { echo "usage: $0 IMAGE_REF VERSION ARCH" >&2; exit 2; }
ref=$1
version=$2
arch=$3
docker=${DOCKER:-docker}
here=$(cd "$(dirname "$0")" && pwd)

fail() {
    echo "smoke: $*" >&2
    exit 1
}

got=$("$docker" image inspect --format '{{.Os}}/{{.Architecture}}' "$ref")
[ "$got" = "linux/$arch" ] || fail "platform is $got, expected linux/$arch"
got=$("$docker" image inspect --format '{{.Config.User}}' "$ref")
[ "$got" = 10001:10001 ] || fail "user is '$got', expected 10001:10001"
got=$("$docker" image inspect --format '{{json .Config.Entrypoint}}' "$ref")
[ "$got" = '["gitquarry"]' ] || fail "entrypoint is $got"
got=$("$docker" image inspect --format '{{if .Config.Healthcheck}}{{json .Config.Healthcheck.Test}}{{end}}' "$ref")
case $got in
    *'"healthcheck"'*) ;;
    *) fail "no gitquarry healthcheck in the image config ($got)" ;;
esac
echo "ok   image config: linux/$arch, user 10001:10001, entrypoint gitquarry, healthcheck"

# Through the image's own entrypoint, then each module binary.
got=$("$docker" run --rm --network none "$ref" --version)
[ "$got" = "gitquarry $version" ] || fail "gitquarry --version says '$got', expected 'gitquarry $version'"
for bin in gitquarry-tracker gitquarry-artifacts gitquarry-federation; do
    got=$("$docker" run --rm --network none --entrypoint "$bin" "$ref" --version)
    [ "$got" = "$bin $version" ] || fail "$bin --version says '$got', expected '$bin $version'"
done
"$docker" run --rm --network none "$ref" healthcheck --help >/dev/null ||
    fail "gitquarry healthcheck --help failed"
echo "ok   gitquarry, gitquarry-tracker, gitquarry-artifacts, gitquarry-federation report $version"

# Each check on its own line: `set -e` ignores a failure left of `&&`.
"$docker" run --rm -i --network none --entrypoint sh "$ref" -eu <<'EOF' || fail "in-image checks failed"
[ "$(id -u):$(id -g)" = 10001:10001 ]
[ -w "$HOME" ]
[ -w /var/lib/gitquarry ]
[ -w /var/cache/gitquarry ]
# The image ships no configuration: the operator mounts gitquarry.toml.
[ ! -e /app/gitquarry.toml ]
d=$(mktemp -d)
git --version
# The refs views ask for %(signature:grade), which an older git rejects
# while parsing the format, refs or not.
git init -q "$d/repo"
git -C "$d/repo" for-each-ref --format='%(signature:grade)' >/dev/null
ssh-keygen -q -t ed25519 -N '' -C smoke -f "$d/key"
ssh-keygen -l -f "$d/key.pub" >/dev/null
echo "ssh-keygen: ed25519 key made and read back"
gpg --version >"$d/gpg-version"
head -n 1 "$d/gpg-version"
EOF
echo "ok   helpers run as 10001 with a writable HOME, data and cache dirs; no gitquarry.toml baked in"

tmp=$(mktemp -d)
cid=$("$docker" create "$ref")
trap '"$docker" rm -f "$cid" >/dev/null 2>&1 || true; rm -rf "$tmp"' EXIT
for bin in gitquarry gitquarry-tracker gitquarry-artifacts gitquarry-federation; do
    "$docker" cp "$cid:/usr/local/bin/$bin" "$tmp/$bin" >/dev/null
done
"$here/check-hardening.sh" "$tmp"/gitquarry*
