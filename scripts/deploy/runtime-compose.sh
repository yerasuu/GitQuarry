#!/bin/sh
# Runtime adapter for deploy.sh over deploy/docker-compose.bluegreen.yml and
# Traefik. deploy.sh calls it as RUNTIME; the verbs and their contract are in
# docs/deploy-bluegreen.md. Settings come from deploy.conf's RUNTIME_* keys,
# which deploy.sh exports:
#
#   RUNTIME_ENGINE        docker or podman (default docker)
#   RUNTIME_COMPOSE_FILE  absolute path of docker-compose.bluegreen.yml
#   RUNTIME_PROJECT       compose project name (default gitquarry-bluegreen)
#   RUNTIME_TRAEFIK_FILE  the file Traefik's file provider watches for this
#                         router; deploy.sh's flip rewrites it
#   RUNTIME_HOST          the public host name the router matches
#
# The release dir must hold `gitquarry-image.tar`, a `docker save` of
# `gitquarry:X.Y.Z` (the tag without its `v`). Images are never removed here,
# so every earlier release stays loadable for a rollback.
#
# Not exercised by the tests (no Traefik there): see docs/deploy-bluegreen.md.

set +x
set -eu

ENGINE=${RUNTIME_ENGINE:-docker}
PROJECT=${RUNTIME_PROJECT:-gitquarry-bluegreen}
: "${RUNTIME_COMPOSE_FILE:?}" "${RUNTIME_TRAEFIK_FILE:?}" "${RUNTIME_HOST:?}"
case "$ENGINE" in
docker | podman) ;;
*)
    echo "runtime-compose: RUNTIME_ENGINE must be docker or podman" >&2
    exit 2
    ;;
esac
case "$RUNTIME_HOST" in
'' | *[!A-Za-z0-9.-]*)
    echo "runtime-compose: RUNTIME_HOST must be a host name" >&2
    exit 2
    ;;
esac

colour() {
    case "$1" in
    blue | green) ;;
    *)
        echo "runtime-compose: colour must be blue or green" >&2
        exit 2
        ;;
    esac
}

image_of() { printf 'gitquarry:%s' "${1#v}"; }

compose() {
    "$ENGINE" compose -p "$PROJECT" -f "$RUNTIME_COMPOSE_FILE" "$@"
}

verb=${1:-}
[ $# -gt 0 ] && shift
case "$verb" in
install)
    tag=$1 dir=$2
    "$ENGINE" load -i "$dir/gitquarry-image.tar"
    "$ENGINE" image inspect "$(image_of "$tag")" >/dev/null
    ;;
start)
    colour "$1"
    GITQUARRY_IMAGE=$(image_of "$2") compose --profile "$1" up -d --no-deps "gitquarry-$1"
    ;;
stop)
    colour "$1"
    # stop_grace_period in the compose file (150 s) bounds the drain.
    compose --profile "$1" stop "gitquarry-$1"
    ;;
flip)
    colour "$1"
    # A file-provider router above the label routers' default priority (the
    # rule's length) wins whatever both colours declare, and Traefik picks a
    # rewritten file up without a restart. Written next to the target and
    # renamed, so Traefik never reads half a file.
    # https://doc.traefik.io/traefik/providers/file/
    # https://doc.traefik.io/traefik/routing/routers/#priority
    tmp=$RUNTIME_TRAEFIK_FILE.tmp
    cat >"$tmp" <<EOF
http:
  routers:
    gitquarry-active:
      rule: "Host(\`$RUNTIME_HOST\`)"
      entryPoints: [websecure]
      tls: {}
      priority: 10000
      service: gitquarry-$1@docker
EOF
    chmod 644 "$tmp"
    mv -f "$tmp" "$RUNTIME_TRAEFIK_FILE"
    ;;
run)
    colour "$1"
    c=$1 tag=$2
    shift 2
    GITQUARRY_IMAGE=$(image_of "$tag") compose --profile "$c" run --rm -T --no-deps "gitquarry-$c" "$@"
    ;;
*)
    echo "runtime-compose: unknown verb" >&2
    exit 2
    ;;
esac
