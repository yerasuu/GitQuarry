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
#   RUNTIME_MODULES       the modules this instance runs, comma-separated:
#                         tracker, artifacts, federation (default none).
#                         Each colour
#                         runs them on its own image, in its core's network
#                         namespace; stop-modules/start-modules move them.
#                         One run outside this adapter goes in deploy.sh's
#                         EXTERNAL_MODULES instead.
#
# The release dir must hold `gitquarry-image.tar`, a `docker save` of
# `gitquarry:X.Y.Z` (the tag without its `v`). Images are never removed here,
# so every earlier release stays loadable for a rollback.
#
# The tests drive the compose calls with a fake engine, never a real one or
# Traefik: see docs/deploy-bluegreen.md.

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

MODULES=
set -f
old_ifs=$IFS
IFS=,
for m in ${RUNTIME_MODULES:-}; do
    case "$m" in
    tracker | artifacts | federation) MODULES="$MODULES $m" ;;
    *)
        echo "runtime-compose: RUNTIME_MODULES may list only tracker, artifacts and federation" >&2
        exit 2
        ;;
    esac
done
IFS=$old_ifs
set +f

# The configured module services of colour $1, one word each.
modules_of() { for m in $MODULES; do printf ' gitquarry-%s-%s' "$m" "$1"; done; }

# Runs the compose verb and flags $2.. on every module service of colour $1,
# configured or not, so one left over from before RUNTIME_MODULES changed is
# covered too.
on_all_modules() {
    c=$1
    shift
    compose --profile "$c" --profile "modules-$c" "$@" \
        "gitquarry-tracker-$c" "gitquarry-artifacts-$c" "gitquarry-federation-$c"
}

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
    # Podman refuses to recreate a container while another, even a stopped
    # one, shares its network namespace, so the modules of the colour's last
    # run go before its core does.
    on_all_modules "$1" rm -f -s
    GITQUARRY_IMAGE=$(image_of "$2") compose --profile "$1" up -d --no-deps "gitquarry-$1"
    # Recreated, not just started: a module joins its core's network
    # namespace when it starts, and the core above may be a new container.
    if [ -n "$MODULES" ]; then
        # shellcheck disable=SC2046 # one word per service
        GITQUARRY_IMAGE=$(image_of "$2") compose --profile "$1" --profile "modules-$1" up -d --no-deps --force-recreate \
            $(modules_of "$1")
    fi
    ;;
stop)
    colour "$1"
    # Core first: its loopback API for the modules is not drained, so they
    # outlive its drain (docs/operations.md, Running).
    # stop_grace_period in the compose file (150 s) bounds each drain.
    compose --profile "$1" stop "gitquarry-$1"
    on_all_modules "$1" stop
    ;;
stop-modules)
    colour "$1"
    on_all_modules "$1" stop
    ;;
start-modules)
    colour "$1"
    # Next to the colour's running core, whose namespace they join; a module
    # already running is left as it is.
    if [ -n "$MODULES" ]; then
        # shellcheck disable=SC2046 # one word per service
        GITQUARRY_IMAGE=$(image_of "$2") compose --profile "$1" --profile "modules-$1" up -d --no-deps $(modules_of "$1")
    fi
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
    set -- "gitquarry-$c" "$@"
    # The container gets none of this shell's environment by itself.
    [ -z "${GITQUARRY_ACTOR:-}" ] || set -- -e "GITQUARRY_ACTOR=$GITQUARRY_ACTOR" "$@"
    GITQUARRY_IMAGE=$(image_of "$tag") compose --profile "$c" run --rm -T --no-deps "$@"
    ;;
*)
    echo "runtime-compose: unknown verb" >&2
    exit 2
    ;;
esac
