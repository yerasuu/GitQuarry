#!/bin/sh
# Blue/green deploy of one GitQuarry release on this host, run by an
# external runner over ssh (kb #309). Verifies the release, refuses a
# rolling deploy of a stop-the-world release, checks the configuration with
# the new binary (`gitquarry config check`), starts the idle colour next to
# the serving one (whose modules it stops first: one release of a module at
# a time), gates it on /_readyz and smoke.sh, flips traffic, drains
# the old colour, then watches the new one and rolls back when the reader
# floor allows it. Contract, state layout and runtime adapters:
# docs/deploy-bluegreen.md.
#
# usage: deploy.sh [--config FILE] --tag vX.Y.Z [--stop-the-world]
#                  [--watch-minutes N] [--approved-by NAME] [--dry-run]
#        deploy.sh [--config FILE] --from-ssh
#
# --from-ssh is for the `command=` of a restricted key in authorized_keys
# (https://man.openbsd.org/sshd#AUTHORIZED_KEYS_FILE_FORMAT): the deploy
# arguments are then read from SSH_ORIGINAL_COMMAND, which may hold only the
# options above (never --config) and the characters [A-Za-z0-9._= -].
#
# Exit codes: 0 deployed, 1 a gate failed and the old colour kept serving
# (or was never touched), 2 usage or setup error (nothing touched),
# 3 rolled back to the previous colour, 4 stopped and needs a human.

set +x
set -u
umask 077
# A dropped ssh session must not stop a deploy halfway through a flip; the
# outcome is also in $STATE_DIR/deploy.log and the runner hook.
trap '' HUP PIPE

SCRIPT_DIR=$(cd "$(dirname "$0")" && pwd -P) || exit 2
CONFIG=/etc/gitquarry/deploy.conf
CONFIG_SET=0
FROM_SSH=0
TAG=
TAG_SET=0
STW=0
WATCH_ARG=
APPROVED_BY=
DRY_RUN=0

usage() {
    cat >&2 <<'USAGE'
usage: deploy.sh [--config FILE] --tag vX.Y.Z [--stop-the-world] [--watch-minutes N]
                 [--approved-by NAME] [--dry-run]
       deploy.sh [--config FILE] --from-ssh   (arguments from SSH_ORIGINAL_COMMAND)
exit: 0 deployed, 1 gate failed (old kept), 2 usage, 3 rolled back, 4 needs a human
USAGE
    exit 2
}

# Never echoes the offending value: an argument or a config line may hold a
# secret.
die_usage() {
    printf 'deploy: %s\n' "$1" >&2
    exit 2
}

# $1 is "argv" or "ssh"; the rest are the arguments. --config and --from-ssh
# only come from argv, i.e. from the operator's command=, never from the
# remote side.
parse_args() {
    pa_mode=$1
    shift
    while [ $# -gt 0 ]; do
        case "$1" in
        --config)
            [ "$pa_mode" = argv ] || die_usage "--config is not accepted from SSH_ORIGINAL_COMMAND"
            [ $# -ge 2 ] || die_usage "--config needs a value"
            [ "$CONFIG_SET" = 0 ] || die_usage "--config given twice"
            CONFIG=$2
            CONFIG_SET=1
            shift 2
            ;;
        --from-ssh)
            [ "$pa_mode" = argv ] || die_usage "--from-ssh is not accepted from SSH_ORIGINAL_COMMAND"
            FROM_SSH=1
            shift
            ;;
        --tag)
            [ $# -ge 2 ] || die_usage "--tag needs a value"
            [ "$TAG_SET" = 0 ] || die_usage "--tag given twice"
            TAG=$2
            TAG_SET=1
            shift 2
            ;;
        --watch-minutes)
            [ $# -ge 2 ] || die_usage "--watch-minutes needs a value"
            [ -z "$WATCH_ARG" ] || die_usage "--watch-minutes given twice"
            WATCH_ARG=$2
            [ -n "$WATCH_ARG" ] || die_usage "--watch-minutes needs a value"
            shift 2
            ;;
        --approved-by)
            [ $# -ge 2 ] || die_usage "--approved-by needs a value"
            [ -z "$APPROVED_BY" ] || die_usage "--approved-by given twice"
            APPROVED_BY=$2
            [ -n "$APPROVED_BY" ] || die_usage "--approved-by needs a value"
            shift 2
            ;;
        --stop-the-world)
            STW=1
            shift
            ;;
        --dry-run)
            DRY_RUN=1
            shift
            ;;
        -h | --help) usage ;;
        *) die_usage "unknown argument" ;;
        esac
    done
}

parse_args argv "$@"
if [ "$FROM_SSH" = 1 ]; then
    [ "$TAG_SET" = 0 ] && [ -z "$WATCH_ARG" ] && [ -z "$APPROVED_BY" ] && [ "$STW" = 0 ] &&
        [ "$DRY_RUN" = 0 ] ||
        die_usage "--from-ssh takes its deploy arguments only from SSH_ORIGINAL_COMMAND"
    [ -n "${SSH_ORIGINAL_COMMAND:-}" ] || usage
    # The allowed set excludes every shell metacharacter, glob and newline,
    # so the split below yields exactly the words the runner sent.
    case "$SSH_ORIGINAL_COMMAND" in
    *[!A-Za-z0-9._=\ -]*) die_usage "SSH_ORIGINAL_COMMAND holds characters outside [A-Za-z0-9._= -]" ;;
    esac
    set -f
    # shellcheck disable=SC2086 # word splitting is the point; globbing is off
    set -- $SSH_ORIGINAL_COMMAND
    set +f
    parse_args ssh "$@"
fi
[ "$TAG_SET" = 1 ] || usage

# ^v[0-9]+\.[0-9]+\.[0-9]+$, checked in two steps: the character class
# rules out a newline, which grep would otherwise treat as a line break.
case "$TAG" in
*[!v0-9.]* | '') die_usage "--tag must be vMAJOR.MINOR.PATCH" ;;
esac
printf '%s\n' "$TAG" | grep -Eqx 'v[0-9]+\.[0-9]+\.[0-9]+' || die_usage "--tag must be vMAJOR.MINOR.PATCH"
if [ -n "$WATCH_ARG" ]; then
    case "$WATCH_ARG" in
    *[!0-9]*) die_usage "--watch-minutes must be a whole number of minutes" ;;
    esac
    [ "${#WATCH_ARG}" -le 4 ] && [ "$WATCH_ARG" -le 1440 ] || die_usage "--watch-minutes must be at most 1440"
fi
if [ -n "$APPROVED_BY" ]; then
    case "$APPROVED_BY" in
    [!A-Za-z0-9]* | *[!A-Za-z0-9._-]*) die_usage "--approved-by must be a name in [A-Za-z0-9._-]" ;;
    esac
    [ "${#APPROVED_BY}" -le 64 ] || die_usage "--approved-by must be at most 64 characters"
fi

# --- configuration -----------------------------------------------------------

STATE_DIR=
RUNTIME=
FETCH=
RELEASE_REPO=
RELEASE_REMOTE=
SIGNERS=
BLUE_WEB=http://127.0.0.1:8080
BLUE_SSH=127.0.0.1:2222
GREEN_WEB=http://127.0.0.1:8081
GREEN_SSH=127.0.0.1:2223
READY_TIMEOUT=180
WATCH_MINUTES=10
WATCH_INTERVAL=15
WATCH_FAILURES=3
STOP_TIMEOUT=200
RUNTIME_TIMEOUT=600
SMOKE_REPO=
SMOKE_HOST_KEY_FILE=
SMOKE_USER=git
SMOKE_TIMEOUT=30
SMOKE_WEB_UI=yes
AUDIT_CMD=
RUNNER_CMD=
EXTERNAL_MODULES=

# Smoke credentials live only in these unexported variables and reach
# smoke.sh alone; the runtime, fetch and hook commands never inherit them.
D_SMOKE_SSH_KEY=${SMOKE_SSH_KEY:-}
D_SMOKE_HTTP_TOKEN=${SMOKE_HTTP_TOKEN:-}
D_SMOKE_HTTP_USER=${SMOKE_HTTP_USER:-}
D_SMOKE_HTTP_PASSWORD=${SMOKE_HTTP_PASSWORD:-}
unset SMOKE_SSH_KEY SMOKE_HTTP_TOKEN SMOKE_HTTP_USER SMOKE_HTTP_PASSWORD
unset GIT_TRACE GIT_TRACE_CURL GIT_TRACE_PACKET GIT_TRACE_SETUP GIT_CURL_VERBOSE GIT_DIR GIT_WORK_TREE

[ -f "$CONFIG" ] && [ -r "$CONFIG" ] || die_usage "config file is not readable"
[ -z "$(find "$CONFIG" -prune -perm -0002 2>/dev/null)" ] || die_usage "config file is world-writable"
# It may hold the canary credentials.
[ -z "$(find "$CONFIG" -prune -perm -0004 2>/dev/null)" ] || die_usage "config file is readable by everyone"

# KEY=value per line, the value taken literally to the end of the line (no
# quotes, no expansion: nothing in it is ever evaluated). RUNTIME_* keys are
# exported to the runtime adapter and the fetch command as they are.
cf_line=0
while IFS= read -r cf_text || [ -n "$cf_text" ]; do
    cf_line=$((cf_line + 1))
    case "$cf_text" in
    '' | '#'*) continue ;;
    *=*) ;;
    *) die_usage "config line $cf_line is not KEY=value" ;;
    esac
    cf_key=${cf_text%%=*}
    cf_value=${cf_text#*=}
    case "$cf_key" in
    STATE_DIR) STATE_DIR=$cf_value ;;
    RUNTIME) RUNTIME=$cf_value ;;
    FETCH) FETCH=$cf_value ;;
    RELEASE_REPO) RELEASE_REPO=$cf_value ;;
    RELEASE_REMOTE) RELEASE_REMOTE=$cf_value ;;
    SIGNERS) SIGNERS=$cf_value ;;
    BLUE_WEB) BLUE_WEB=$cf_value ;;
    BLUE_SSH) BLUE_SSH=$cf_value ;;
    GREEN_WEB) GREEN_WEB=$cf_value ;;
    GREEN_SSH) GREEN_SSH=$cf_value ;;
    READY_TIMEOUT) READY_TIMEOUT=$cf_value ;;
    WATCH_MINUTES) WATCH_MINUTES=$cf_value ;;
    WATCH_INTERVAL) WATCH_INTERVAL=$cf_value ;;
    WATCH_FAILURES) WATCH_FAILURES=$cf_value ;;
    STOP_TIMEOUT) STOP_TIMEOUT=$cf_value ;;
    RUNTIME_TIMEOUT) RUNTIME_TIMEOUT=$cf_value ;;
    SMOKE_REPO) SMOKE_REPO=$cf_value ;;
    SMOKE_HOST_KEY_FILE) SMOKE_HOST_KEY_FILE=$cf_value ;;
    SMOKE_USER) SMOKE_USER=$cf_value ;;
    SMOKE_TIMEOUT) SMOKE_TIMEOUT=$cf_value ;;
    SMOKE_WEB_UI) SMOKE_WEB_UI=$cf_value ;;
    SMOKE_SSH_KEY) D_SMOKE_SSH_KEY=$cf_value ;;
    SMOKE_HTTP_TOKEN) D_SMOKE_HTTP_TOKEN=$cf_value ;;
    SMOKE_HTTP_USER) D_SMOKE_HTTP_USER=$cf_value ;;
    SMOKE_HTTP_PASSWORD) D_SMOKE_HTTP_PASSWORD=$cf_value ;;
    AUDIT_CMD) AUDIT_CMD=$cf_value ;;
    RUNNER_CMD) RUNNER_CMD=$cf_value ;;
    EXTERNAL_MODULES) EXTERNAL_MODULES=$cf_value ;;
    RUNTIME_*)
        case "$cf_key" in
        *[!A-Z0-9_]*) die_usage "config line $cf_line has an invalid key" ;;
        esac
        export "$cf_key=$cf_value"
        ;;
    *) die_usage "config line $cf_line has an unknown key" ;;
    esac
done <"$CONFIG"
[ -n "$WATCH_ARG" ] && WATCH_MINUTES=$WATCH_ARG

set -f
old_ifs=$IFS
IFS=,
for cf_value in $EXTERNAL_MODULES; do
    case "$cf_value" in
    tracker | artifacts | federation) ;;
    *) die_usage "EXTERNAL_MODULES may list only tracker, artifacts and federation" ;;
    esac
    case ",${RUNTIME_MODULES:-}," in
    *",$cf_value,"*) die_usage "$cf_value is in both RUNTIME_MODULES and EXTERNAL_MODULES" ;;
    esac
done
IFS=$old_ifs
set +f

need_abs() {
    case "$2" in
    /*) ;;
    *) die_usage "$1 must be an absolute path" ;;
    esac
}
need_abs STATE_DIR "$STATE_DIR"
need_abs RUNTIME "$RUNTIME"
need_abs FETCH "$FETCH"
need_abs RELEASE_REPO "$RELEASE_REPO"
need_abs SIGNERS "$SIGNERS"
[ -n "$SMOKE_REPO" ] || die_usage "SMOKE_REPO is required"
[ -z "$SMOKE_HOST_KEY_FILE" ] || need_abs SMOKE_HOST_KEY_FILE "$SMOKE_HOST_KEY_FILE"
case "$SMOKE_WEB_UI" in
yes | no) ;;
*) die_usage "SMOKE_WEB_UI must be yes or no" ;;
esac
[ -z "$AUDIT_CMD" ] || need_abs AUDIT_CMD "$AUDIT_CMD"
[ -z "$RUNNER_CMD" ] || need_abs RUNNER_CMD "$RUNNER_CMD"
for cf_key in READY_TIMEOUT WATCH_INTERVAL WATCH_FAILURES STOP_TIMEOUT RUNTIME_TIMEOUT SMOKE_TIMEOUT; do
    case $cf_key in
    READY_TIMEOUT) cf_value=$READY_TIMEOUT ;;
    WATCH_INTERVAL) cf_value=$WATCH_INTERVAL ;;
    WATCH_FAILURES) cf_value=$WATCH_FAILURES ;;
    STOP_TIMEOUT) cf_value=$STOP_TIMEOUT ;;
    RUNTIME_TIMEOUT) cf_value=$RUNTIME_TIMEOUT ;;
    SMOKE_TIMEOUT) cf_value=$SMOKE_TIMEOUT ;;
    esac
    case "$cf_value" in
    '' | *[!0-9]* | 0) die_usage "$cf_key must be a positive whole number" ;;
    esac
done
case "$WATCH_MINUTES" in
'' | *[!0-9]*) die_usage "WATCH_MINUTES must be a whole number" ;;
esac
for cf_value in "$BLUE_WEB" "$GREEN_WEB"; do
    case "$cf_value" in
    http://* | https://*) ;;
    *) die_usage "BLUE_WEB and GREEN_WEB must be http(s) URLs" ;;
    esac
    case "$cf_value" in
    *@* | *\?* | *\#* | *[!A-Za-z0-9._~:/%-]*) die_usage "BLUE_WEB and GREEN_WEB must be plain URLs" ;;
    esac
done
for cf_value in "$BLUE_SSH" "$GREEN_SSH"; do
    case "$cf_value" in
    *[!A-Za-z0-9._:-]* | *: | :*) die_usage "BLUE_SSH and GREEN_SSH must be HOST:PORT" ;;
    *:*) ;;
    *) die_usage "BLUE_SSH and GREEN_SSH must be HOST:PORT" ;;
    esac
done
BLUE_WEB=${BLUE_WEB%/}
GREEN_WEB=${GREEN_WEB%/}

command -v curl >/dev/null 2>&1 || die_usage "curl is required"
command -v git >/dev/null 2>&1 || die_usage "git is required"
HAVE_TIMEOUT=0
command -v timeout >/dev/null 2>&1 && HAVE_TIMEOUT=1

# --- state -------------------------------------------------------------------
#
# $STATE_DIR/active        the colour that serves (blue or green)
# $STATE_DIR/blue.tag      the release each colour last ran
# $STATE_DIR/green.tag
# $STATE_DIR/revisions/vX.Y.Z   that release's data revision, when known
# $STATE_DIR/deploy.log    every line this script printed, with a timestamp
# $STATE_DIR/lock/         held while a deploy runs

[ -d "$STATE_DIR" ] || die_usage "STATE_DIR does not exist"
[ -r "$STATE_DIR/active" ] || die_usage "STATE_DIR/active is missing: write the serving colour there first"
OLD=$(cat "$STATE_DIR/active")
case "$OLD" in
blue) NEW=green ;;
green) NEW=blue ;;
*) die_usage "STATE_DIR/active must hold blue or green" ;;
esac
[ -r "$STATE_DIR/$OLD.tag" ] || die_usage "STATE_DIR/$OLD.tag is missing: write the serving release's tag there"
OLD_TAG=$(cat "$STATE_DIR/$OLD.tag")
case "$OLD_TAG" in
*[!v0-9.]* | '') die_usage "STATE_DIR/$OLD.tag does not hold a vX.Y.Z tag" ;;
esac
printf '%s\n' "$OLD_TAG" | grep -Eqx 'v[0-9]+\.[0-9]+\.[0-9]+' || die_usage "STATE_DIR/$OLD.tag does not hold a vX.Y.Z tag"

web_of() { if [ "$1" = blue ]; then printf '%s' "$BLUE_WEB"; else printf '%s' "$GREEN_WEB"; fi; }
ssh_of() { if [ "$1" = blue ]; then printf '%s' "$BLUE_SSH"; else printf '%s' "$GREEN_SSH"; fi; }

if [ "$DRY_RUN" = 1 ]; then
    if [ "$STW" = 1 ]; then mode=stop-the-world; else mode=rolling; fi
    cat <<PLAN
deploy: dry run, nothing is fetched, started or written
deploy: plan for $TAG ($mode), now serving $OLD on $OLD_TAG
  1. fetch $TAG into a fresh temp dir and verify it with verify-release.sh against $SIGNERS
  2. install it through the runtime adapter, keeping every earlier release
  3. read compat from tag-changelog/$TAG.md at the verified commit; refuse stop-the-world without --stop-the-world
  4. check the configuration with the new binary (gitquarry config check), and the modules deploy.conf lists against it
  5. read the data revision and reader floor with the new binary (gitquarry migrate, dry run)
PLAN
    if [ "$STW" = 1 ]; then
        cat <<PLAN
  6. stop $OLD (SIGTERM, drain up to ${STOP_TIMEOUT}s): downtime starts
  7. start $NEW on $TAG with its modules, wait for $(web_of "$NEW")/_readyz (up to ${READY_TIMEOUT}s)
  8. smoke.sh --web $(web_of "$NEW") --ssh $(ssh_of "$NEW") --repo $SMOKE_REPO
  9. flip traffic to $NEW
 10. watch $(web_of "$NEW")/_readyz for $WATCH_MINUTES min; no automatic rollback after a stop-the-world flip
on a gate failure in 7-8: stop $NEW and restart $OLD on $OLD_TAG if the reader floor allows it (exit 3), else exit 4
PLAN
    else
        cat <<PLAN
  6. stop $OLD's modules, if any: its module routes fail until the flip
  7. start $NEW on $TAG with its modules, wait for $(web_of "$NEW")/_readyz (up to ${READY_TIMEOUT}s)
  8. smoke.sh --web $(web_of "$NEW") --ssh $(ssh_of "$NEW") --repo $SMOKE_REPO
  9. flip traffic to $NEW
 10. stop $OLD (SIGTERM, drain up to ${STOP_TIMEOUT}s), keeping its release installed
 11. watch $(web_of "$NEW")/_readyz for $WATCH_MINUTES min ($WATCH_FAILURES failures in a row, every ${WATCH_INTERVAL}s)
on a gate failure in 1-5: $OLD is never touched (exit 1)
on a gate failure in 6-9: stop $NEW and restart $OLD's modules on $OLD_TAG (exit 1)
on a failure in 11: back to $OLD on $OLD_TAG if the reader floor allows it (exit 3), else exit 4
PLAN
    fi
    exit 0
fi

LOG=$STATE_DIR/deploy.log
LOCK=$STATE_DIR/lock
WORK=
HAVE_LOCK=0
PHASE=gates
ROLLING_BACK=0
DIGEST=
RECORD_COLOUR=$OLD
RECORD_TAG=$OLD_TAG

say() {
    printf 'deploy: %s\n' "$*"
    printf '%s deploy: %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$*" >>"$LOG" 2>/dev/null
    return 0
}

# Replaces every smoke credential in stdin with ***, as smoke.sh does;
# awk reads them from its environment, never from a command line. The
# user name is left alone: it is no credential, and it would mangle the
# check names (`push-canary`).
redact() {
    R1=$D_SMOKE_HTTP_TOKEN R2=$D_SMOKE_HTTP_PASSWORD R3=$D_SMOKE_SSH_KEY awk '
        BEGIN { n = split("R1 R2 R3", names, " ") }
        {
            line = $0
            for (i = 1; i <= n; i++) {
                s = ENVIRON[names[i]]
                if (length(s) < 3) continue
                while ((p = index(line, s)) > 0)
                    line = substr(line, 1, p - 1) "***" substr(line, p + length(s))
            }
            print line
        }'
}

# Shows a captured output file, indented and redacted, last $2 lines.
show() {
    [ -s "$1" ] || return 0
    tail -n "${2:-20}" "$1" | redact | sed 's/^/    /' | tee -a "$LOG" 2>/dev/null
    return 0
}

bounded() {
    bd_secs=$1
    shift
    if [ "$HAVE_TIMEOUT" = 1 ]; then
        timeout -k 10 "$bd_secs" "$@"
    else
        "$@"
    fi
}

# --- seams for other tasks -------------------------------------------------
#
# hook_audit: called at every step boundary with an event name and
# key=value words (tag, colours, exit code; never a secret), for a log of
# the operator's own. The instance's audit trail gets record_deploy's.
hook_audit() {
    [ -n "$AUDIT_CMD" ] || return 0
    bounded 30 "$AUDIT_CMD" "$@" </dev/null >/dev/null 2>&1 || say "warning: AUDIT_CMD failed for $1"
    return 0
}

# One entry in the instance's audit trail (kb #311): $1 is deploy or
# rollback, the rest `gitquarry record-deploy`'s other arguments. A failure is
# only a warning, as for the hooks: the deploy's outcome is already decided.
# Runs the serving release until the new one has proven it reads the bucket.
record_deploy() {
    rd_actor=${GITQUARRY_ACTOR:-${SUDO_USER:-$(id -un 2>/dev/null)}}
    rd_action=$1
    shift
    [ -z "$APPROVED_BY" ] || set -- "$@" --approved-by "$APPROVED_BY"
    NO_COLOR=1 DEPLOY_STATE_DIR=$STATE_DIR GITQUARRY_ACTOR=$rd_actor bounded 60 "$RUNTIME" run "$RECORD_COLOUR" "$RECORD_TAG" \
        record-deploy --action "$rd_action" "$@" </dev/null >/dev/null 2>&1 ||
        say "warning: $RECORD_TAG could not record the $rd_action in the audit trail"
    return 0
}

# hook_runner (kb #312): called once at the end with the exit code, the
# result word and the tag. The runner also reads the exit status and the
# last `deploy: result=` line over ssh; RUNNER_CMD is for a runner that is
# not the ssh client (a webhook, a queue).
hook_runner() {
    [ -n "$RUNNER_CMD" ] || return 0
    bounded 30 "$RUNNER_CMD" "$@" </dev/null >/dev/null 2>&1 || say "warning: RUNNER_CMD failed"
    return 0
}

cleanup() {
    [ -n "$WORK" ] && rm -rf "$WORK"
    [ "$HAVE_LOCK" = 1 ] && rm -rf "$LOCK"
    return 0
}
trap cleanup EXIT

finish() {
    fi_code=$1
    shift
    case "$fi_code" in
    0) fi_word=ok ;;
    1) fi_word=gate-failed ;;
    3) fi_word=rolled-back ;;
    *) fi_word=needs-human ;;
    esac
    say "$*"
    if [ "$ROLLING_BACK" = 1 ]; then
        if [ "$fi_code" = 3 ]; then fi_back=ok; else fi_back=$fi_word; fi
        record_deploy rollback --result "$fi_back" --tag "$OLD_TAG" --previous "$TAG"
    fi
    if [ -n "$DIGEST" ]; then
        record_deploy deploy --result "$fi_word" --tag "$TAG" --previous "$OLD_TAG" --digest "$DIGEST"
    else
        record_deploy deploy --result "$fi_word" --tag "$TAG" --previous "$OLD_TAG"
    fi
    fi_active=$(cat "$STATE_DIR/active" 2>/dev/null)
    say "result=$fi_word exit=$fi_code tag=$TAG active=$fi_active"
    hook_audit finish "code=$fi_code" "tag=$TAG" "active=$fi_active"
    hook_runner "$fi_code" "$fi_word" "$TAG"
    exit "$fi_code"
}

# Writes a state file atomically, so a crash leaves the old or the new
# content, never half of either.
put_state() {
    printf '%s\n' "$2" >"$STATE_DIR/$1.tmp" && mv -f "$STATE_DIR/$1.tmp" "$STATE_DIR/$1"
}

# The runtime adapter (docs/deploy-bluegreen.md: install, start, stop,
# stop-modules, start-modules, flip, run). Output goes to $WORK/rt.out, shown on failure.
rt() {
    rt_secs=$RUNTIME_TIMEOUT
    case "$1" in
    stop | stop-modules) rt_secs=$STOP_TIMEOUT ;;
    esac
    NO_COLOR=1 DEPLOY_STATE_DIR=$STATE_DIR bounded "$rt_secs" "$RUNTIME" "$@" </dev/null >"$WORK/rt.out" 2>&1
}

rt_or_show() {
    rt "$@" && return 0
    say "runtime adapter failed: $1 $2"
    show "$WORK/rt.out"
    return 1
}

# Sets READYZ to the last status and reason seen.
probe() {
    rm -f "$WORK/readyz"
    pr_code=$(curl -s -o "$WORK/readyz" -w '%{http_code}' --max-time 5 --max-redirs 0 "$(web_of "$1")/_readyz" 2>/dev/null)
    if [ "$pr_code" = 200 ]; then
        READYZ=200
        return 0
    fi
    READYZ="$pr_code $(head -n 1 "$WORK/readyz" 2>/dev/null | cut -c 1-60 | tr -cd 'A-Za-z0-9 :_.-')"
    return 1
}

wait_ready() {
    wr_end=$(($(date +%s) + READY_TIMEOUT))
    READYZ=none
    while :; do
        probe "$1" && return 0
        [ "$(date +%s)" -lt "$wr_end" ] || return 1
        sleep 1
    done
}

# Holds RUNTIME_MODULES and EXTERNAL_MODULES to the module sections `config
# check` just reported in $WORK/rt.out. A module left out of both is taken to
# be one nobody starts, which otherwise only shows once the new colour's
# /_readyz times out, with the old modules already stopped. One listed without
# its section is only a warning: core never calls it.
check_modules() {
    cm_missing=
    cm_unused=
    cm_unused_external=
    for cm_module in tracker artifacts federation; do
        cm_listed=0
        case ",${RUNTIME_MODULES:-}," in
        *",$cm_module,"*) cm_listed=1 ;;
        esac
        cm_external=0
        case ",$EXTERNAL_MODULES," in
        *",$cm_module,"*) cm_external=1 ;;
        esac
        if grep -Fqx "ok $cm_module: [$cm_module] valid" "$WORK/rt.out"; then
            [ "$cm_listed$cm_external" != 00 ] || cm_missing="$cm_missing $cm_module"
        elif grep -Fqx "ok $cm_module: [$cm_module] absent" "$WORK/rt.out"; then
            [ "$cm_listed" = 0 ] || cm_unused="$cm_unused $cm_module"
            [ "$cm_external" = 0 ] || cm_unused_external="$cm_unused_external $cm_module"
        fi
    done
    [ -z "$cm_unused" ] ||
        say "warning: RUNTIME_MODULES in deploy.conf lists modules gitquarry.toml does not enable:$cm_unused"
    [ -z "$cm_unused_external" ] ||
        say "warning: EXTERNAL_MODULES in deploy.conf lists modules gitquarry.toml does not enable:$cm_unused_external"
    [ -n "$cm_missing" ] || return 0
    # Another adapter may start its modules without this key, so leaving it
    # out means "none" only to runtime-compose.sh.
    if [ -z "${RUNTIME_MODULES+set}" ]; then
        case "$RUNTIME" in
        */runtime-compose.sh) ;;
        *)
            say "warning: gitquarry.toml enables$cm_missing and deploy.conf has no RUNTIME_MODULES to check it against"
            return 0
            ;;
        esac
    fi
    finish 1 "gate failed: gitquarry.toml enables modules that RUNTIME_MODULES in deploy.conf leaves out:$cm_missing; $OLD untouched"
}

# Runs `gitquarry migrate` (a dry run: reads, never writes) with release $2
# through colour $1's runtime. Sets DV_REVISION (that binary's data
# revision) and DV_FLOOR (the bucket's min_reader).
data_version() {
    DV_REVISION=
    DV_FLOOR=
    rt run "$1" "$2" migrate || return 1
    dv_line=$(sed -n 's/.*at data version [0-9][0-9]* of \([0-9][0-9]*\), reader floor \([0-9][0-9]*\).*/\1 \2/p' "$WORK/rt.out" | tail -n 1)
    [ -n "$dv_line" ] || return 1
    DV_REVISION=${dv_line% *}
    DV_FLOOR=${dv_line#* }
}

# The data revision of release $2 (run through colour $1): recorded at its
# install, else read from its own binary and recorded. Empty when neither
# works, e.g. a binary from before the floor whose migrate says less.
revision_of() {
    REVISION=
    if [ -r "$STATE_DIR/revisions/$2" ]; then
        REVISION=$(cat "$STATE_DIR/revisions/$2")
        case "$REVISION" in
        '' | *[!0-9]*) REVISION= ;;
        *) return 0 ;;
        esac
    fi
    data_version "$1" "$2" || return 1
    REVISION=$DV_REVISION
    mkdir -p "$STATE_DIR/revisions" && put_state "revisions/$2" "$REVISION"
}

# Rolling back to $OLD_TAG is safe only while its data revision is at least
# the bucket's reader floor (docs/release-compat.md, rule 5). Reads the
# floor now, with the new binary: what the failed release wrote counts.
rollback_allowed() {
    if ! data_version "$NEW" "$TAG"; then
        WHY="the reader floor could not be read"
        return 1
    fi
    if [ -z "$OLD_REVISION" ]; then
        WHY="the data revision of $OLD_TAG is unknown"
        return 1
    fi
    if [ "$DV_FLOOR" -gt "$OLD_REVISION" ]; then
        WHY="the bucket's reader floor is $DV_FLOOR, above $OLD_TAG's data revision $OLD_REVISION: only a backup goes back"
        return 1
    fi
    return 0
}

smoke() {
    set -- --web "$(web_of "$1")" --ssh "$(ssh_of "$1")" --repo "$SMOKE_REPO" --user "$SMOKE_USER" \
        --timeout "$SMOKE_TIMEOUT"
    [ -z "$SMOKE_HOST_KEY_FILE" ] || set -- "$@" --expect-host-key-file "$SMOKE_HOST_KEY_FILE"
    [ "$SMOKE_WEB_UI" = yes ] || set -- "$@" --no-web-ui
    SMOKE_SSH_KEY=$D_SMOKE_SSH_KEY SMOKE_HTTP_TOKEN=$D_SMOKE_HTTP_TOKEN SMOKE_HTTP_USER=$D_SMOKE_HTTP_USER \
        SMOKE_HTTP_PASSWORD=$D_SMOKE_HTTP_PASSWORD sh "$SCRIPT_DIR/smoke.sh" "$@" </dev/null >"$WORK/smoke.out" 2>&1
    sm_rc=$?
    show "$WORK/smoke.out" 40
    return $sm_rc
}

# Restarts the previous release on $OLD after $NEW failed. $1 is what to
# say when it worked. Never returns.
restore_old() {
    say "restarting $OLD on $OLD_TAG"
    ROLLING_BACK=1
    hook_audit rollback "from=$NEW" "to=$OLD" "tag=$OLD_TAG"
    # Two releases of a module never run at once (docs/deploy-bluegreen.md,
    # Modules), so $NEW's go before $OLD's start; $NEW's core serves on
    # without them until the flip back.
    rt_or_show stop-modules "$NEW" ||
        finish 4 "STOP: $NEW's modules did not stop; $OLD not restarted, so two releases of a module never run at once"
    if ! rt_or_show stop "$OLD" || ! rt_or_show start "$OLD" "$OLD_TAG"; then
        finish 4 "STOP: $OLD could not be restarted on $OLD_TAG; nothing healthy may be serving"
    fi
    if ! wait_ready "$OLD"; then
        finish 4 "STOP: $OLD on $OLD_TAG never became ready ($READYZ); nothing healthy may be serving"
    fi
    rt_or_show flip "$OLD" || finish 4 "STOP: $OLD is ready but the flip back to it failed"
    put_state active "$OLD"
    put_state "$OLD.tag" "$OLD_TAG"
    rt_or_show stop "$NEW" || say "warning: $NEW did not stop cleanly; stop it by hand"
    finish 3 "$1"
}

on_signal() {
    trap '' INT TERM
    case "$PHASE" in
    gates) finish 1 "interrupted before anything was started" ;;
    started)
        rt stop "$NEW"
        rt start-modules "$OLD" "$OLD_TAG" ||
            finish 4 "STOP: interrupted before the flip: $NEW stopped, but $OLD's modules did not restart"
        finish 1 "interrupted before the flip: $NEW stopped, $OLD kept serving"
        ;;
    *) finish 4 "STOP: interrupted during $PHASE; check which colour serves" ;;
    esac
}
trap on_signal INT TERM

if ! mkdir "$LOCK" 2>/dev/null; then
    printf 'deploy: another deploy holds %s (pid %s); remove it only once none runs\n' \
        "$LOCK" "$(cat "$LOCK/pid" 2>/dev/null)" >&2
    exit 1
fi
HAVE_LOCK=1
printf '%s\n' "$$" >"$LOCK/pid"
WORK=$(mktemp -d "${TMPDIR:-/tmp}/gq-deploy.XXXXXX") || finish 4 "STOP: no temp dir"

if [ "$STW" = 1 ]; then MODE=stop-the-world; else MODE=rolling; fi
say "deploying $TAG ($MODE) to $NEW; $OLD serves $OLD_TAG"
hook_audit start "tag=$TAG" "mode=$MODE" "from=$OLD" "to=$NEW" "previous=$OLD_TAG"

# 1. Fetch into a fresh dir and verify it; install from that same dir.
if [ -n "$RELEASE_REMOTE" ]; then
    if ! GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 GIT_TERMINAL_PROMPT=0 bounded "$RUNTIME_TIMEOUT" \
        git -C "$RELEASE_REPO" fetch -q --no-tags --end-of-options "$RELEASE_REMOTE" \
        "refs/tags/$TAG:refs/tags/$TAG" </dev/null >"$WORK/git.out" 2>&1; then
        show "$WORK/git.out"
        finish 1 "gate failed: could not fetch tag $TAG; $OLD untouched"
    fi
fi
mkdir "$WORK/release"
if ! bounded "$RUNTIME_TIMEOUT" "$FETCH" "$TAG" "$WORK/release" </dev/null >"$WORK/fetch.out" 2>&1; then
    show "$WORK/fetch.out"
    finish 1 "gate failed: FETCH could not download $TAG; $OLD untouched"
fi
sh "$SCRIPT_DIR/verify-release.sh" --release-dir "$WORK/release" --tag "$TAG" --repo "$RELEASE_REPO" \
    --signers "$SIGNERS" </dev/null >"$WORK/verify.out" 2>&1
vr_rc=$?
show "$WORK/verify.out" 5
[ "$vr_rc" = 0 ] || finish 1 "gate failed: release $TAG did not verify; $OLD untouched"
COMMIT=$(sed -n "s/^verify-release: OK $TAG commit \([0-9a-f][0-9a-f]*\)\$/\1/p" "$WORK/verify.out")
[ "${#COMMIT}" = 40 ] || [ "${#COMMIT}" = 64 ] || finish 1 "gate failed: verify-release named no commit; $OLD untouched"
hook_audit verified "tag=$TAG" "commit=$COMMIT"
# The signed sums list names every file of the release by hash, so its own
# hash stands for all of them, the image archive included.
if command -v sha256sum >/dev/null 2>&1; then
    DIGEST=sha256:$(sha256sum <"$WORK/release/SHA256SUMS" | cut -d' ' -f1)
else
    DIGEST=sha256:$(shasum -a 256 <"$WORK/release/SHA256SUMS" | cut -d' ' -f1)
fi

rt_or_show install "$TAG" "$WORK/release" || finish 1 "gate failed: install of $TAG failed; $OLD untouched"

# 2. Compatibility with the running release, from the verified commit.
if ! GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 git -C "$RELEASE_REPO" cat-file blob \
    "$COMMIT:tag-changelog/$TAG.md" >"$WORK/notes.md" 2>/dev/null; then
    finish 1 "gate failed: tag-changelog/$TAG.md is missing at $COMMIT; $OLD untouched"
fi
NO_COLOR=1 DEPLOY_STATE_DIR=$STATE_DIR bounded "$RUNTIME_TIMEOUT" "$RUNTIME" run "$NEW" "$TAG" \
    release-compat /dev/stdin <"$WORK/notes.md" >"$WORK/compat.out" 2>"$WORK/compat.err"
COMPAT=$(head -n 1 "$WORK/compat.out")
case "$COMPAT" in
rolling | stop-the-world) ;;
*)
    show "$WORK/compat.err" 5
    finish 1 "gate failed: no valid compat declaration in tag-changelog/$TAG.md; $OLD untouched"
    ;;
esac
say "compat: $COMPAT"
if [ "$COMPAT" = stop-the-world ] && [ "$STW" = 0 ]; then
    finish 1 "gate failed: $TAG declares compat: stop-the-world; rerun with --stop-the-world for a short stop (docs/deploy-bluegreen.md); $OLD untouched"
fi

# 3. The configuration as the new release reads it. Before the migrate dry
# run below, which bootstraps a bucket that has no encryption config yet:
# the check only reads, and reports such a bucket as not initialised.
rt run "$NEW" "$TAG" config check
cc_rc=$?
grep -E '^(warn|fail) ' "$WORK/rt.out" >"$WORK/check.out"
show "$WORK/check.out" 40
if [ "$cc_rc" != 0 ]; then
    # No check line at all: the binary failed before checking anything.
    [ -s "$WORK/check.out" ] || show "$WORK/rt.out"
    finish 1 "gate failed: gitquarry config check of $TAG failed; $OLD untouched"
fi
check_modules
say "config check passed"

# 4. Data revisions: the new one, and the old one for the rollback rule.
if ! data_version "$NEW" "$TAG"; then
    show "$WORK/rt.out"
    finish 1 "gate failed: $TAG cannot read the bucket's data version; $OLD untouched"
fi
mkdir -p "$STATE_DIR/revisions" && put_state "revisions/$TAG" "$DV_REVISION"
RECORD_COLOUR=$NEW
RECORD_TAG=$TAG
say "data revision $DV_REVISION, bucket reader floor $DV_FLOOR"
OLD_REVISION=
if revision_of "$OLD" "$OLD_TAG"; then
    OLD_REVISION=$REVISION
    say "$OLD_TAG has data revision $OLD_REVISION"
else
    say "warning: the data revision of $OLD_TAG is unknown; a failure after the flip will not roll back on its own"
fi

OLD_READY=0
if probe "$OLD"; then OLD_READY=1; else say "warning: $OLD is not ready before the deploy ($READYZ)"; fi

# 5. Start the idle colour. Stop-the-world stops the serving one first; a
# rolling deploy stops only the serving colour's modules, because two
# releases of a module must not write the bucket at once
# (docs/deploy-bluegreen.md, Modules).
if [ "$STW" = 1 ]; then
    PHASE=old-stopped
    say "stopping $OLD (stop-the-world: downtime starts)"
    hook_audit stop "colour=$OLD"
    rt_or_show stop "$OLD" || finish 4 "STOP: $OLD did not stop; nothing was started"
fi
rt_or_show stop "$NEW" || finish 1 "gate failed: could not clear $NEW before starting it; $OLD untouched"
if [ "$STW" = 0 ]; then
    PHASE=started
    say "stopping $OLD's modules, if any"
    hook_audit stop-modules "colour=$OLD"
    if ! rt_or_show stop-modules "$OLD"; then
        # A module that refused to stop may still be half up: bring the set
        # back rather than leave $OLD without part of it.
        rt_or_show start-modules "$OLD" "$OLD_TAG" ||
            finish 4 "STOP: $OLD's modules did not stop and could not be restarted; nothing was started"
        finish 1 "gate failed: $OLD's modules did not stop; nothing was started, $OLD kept serving"
    fi
fi
say "starting $NEW on $TAG"
hook_audit start-colour "colour=$NEW" "tag=$TAG"
# After a rolling gate failure: $NEW is stopped, so $OLD gets its modules
# back and, when it was ready before the deploy, must be ready again.
restart_old_modules() {
    if ! rt_or_show start-modules "$OLD" "$OLD_TAG"; then
        finish 4 "STOP: $1; $NEW stopped, but $OLD's modules did not restart"
    fi
    if [ "$OLD_READY" = 1 ] && ! wait_ready "$OLD"; then
        finish 4 "STOP: $1; $NEW stopped, but $OLD is not ready again ($READYZ)"
    fi
}
gate_failed() {
    rt_or_show stop "$NEW" || say "warning: $NEW did not stop; stop it by hand"
    if [ "$STW" = 0 ]; then
        restart_old_modules "$1"
        finish 1 "gate failed: $1; $NEW stopped, $OLD kept serving"
    fi
    if rollback_allowed; then
        restore_old "rolled back: $1; $OLD restarted on $OLD_TAG"
    fi
    finish 4 "STOP: $1, and $OLD stays stopped: $WHY"
}
rt_or_show start "$NEW" "$TAG" || gate_failed "$NEW did not start"
if ! wait_ready "$NEW"; then
    gate_failed "$NEW never became ready within ${READY_TIMEOUT}s (last /_readyz: $READYZ)"
fi
say "$NEW is ready"
smoke "$NEW" || gate_failed "smoke test failed on $NEW"
hook_audit gates-passed "colour=$NEW" "tag=$TAG"

# 6. Flip, then drain the old colour (rolling: it served until now).
rt_or_show flip "$NEW" || gate_failed "flip to $NEW failed"
PHASE=flipped
put_state active "$NEW"
put_state "$NEW.tag" "$TAG"
say "traffic flipped to $NEW"
hook_audit flipped "to=$NEW" "tag=$TAG"
if [ "$STW" = 0 ]; then
    say "stopping $OLD (draining)"
    if ! rt_or_show stop "$OLD"; then
        finish 4 "STOP: $NEW serves $TAG but $OLD did not stop; stop it by hand"
    fi
    hook_audit drained "colour=$OLD"
fi

# 7. Watch the new colour.
if [ "$WATCH_MINUTES" -gt 0 ]; then
    PHASE=watching
    say "watching $NEW for $WATCH_MINUTES min"
    wa_end=$(($(date +%s) + WATCH_MINUTES * 60))
    wa_fails=0
    while [ "$(date +%s)" -lt "$wa_end" ]; do
        if probe "$NEW"; then
            wa_fails=0
        else
            wa_fails=$((wa_fails + 1))
            say "watch: $NEW not ready ($READYZ), $wa_fails of $WATCH_FAILURES"
            [ "$wa_fails" -lt "$WATCH_FAILURES" ] || break
        fi
        sleep "$WATCH_INTERVAL"
    done
    if [ "$wa_fails" -ge "$WATCH_FAILURES" ]; then
        hook_audit watch-failed "colour=$NEW" "tag=$TAG"
        PHASE=rolling-back
        if [ "$STW" = 1 ]; then
            finish 4 "STOP: $NEW failed after a stop-the-world flip; no automatic rollback (the previous release may not read what $TAG wrote)"
        fi
        if rollback_allowed; then
            restore_old "rolled back: $NEW failed inside the watch window; $OLD serves $OLD_TAG again"
        fi
        finish 4 "STOP: $NEW failed inside the watch window and no rollback is possible: $WHY"
    fi
fi

finish 0 "deployed $TAG on $NEW; $OLD_TAG stays installed for a rollback"
