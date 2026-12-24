#!/bin/sh
# Smoke test a freshly started GitQuarry colour before the deploy gives it
# traffic. See scripts/deploy/README.md for the canary setup and what each
# check proves.
#
# usage: smoke.sh --web URL --ssh HOST:PORT --repo OWNER/NAME
#                 [--expect-host-key-file FILE] [--user NAME]
#                 [--timeout SECS] [--no-web-ui] [--keep-going]
#
# Credentials come only from the environment (never arguments, never
# printed): SMOKE_SSH_KEY (path to the canary user's private key) and
# SMOKE_HTTP_TOKEN, or SMOKE_HTTP_USER with SMOKE_HTTP_PASSWORD.
#
# Exit codes: 0 every check passed, 1 a check failed, 2 usage error.

set +x
set -eu

WEB=
SSH_ADDR=
REPO=
EXPECT_FILE=
SSH_USER=git
TIMEOUT=30
WEB_UI=1
KEEP_GOING=0

usage() {
    cat >&2 <<'USAGE'
usage: smoke.sh --web URL --ssh HOST:PORT --repo OWNER/NAME
                [--expect-host-key-file FILE] [--user NAME]
                [--timeout SECS] [--no-web-ui] [--keep-going]
environment: SMOKE_SSH_KEY (private key path), SMOKE_HTTP_TOKEN or
             SMOKE_HTTP_USER + SMOKE_HTTP_PASSWORD
USAGE
    exit 2
}

# A usage error never echoes the offending value: it might be a secret.
die_usage() {
    printf 'smoke: %s\n' "$1" >&2
    exit 2
}

while [ $# -gt 0 ]; do
    case "$1" in
    --web | --ssh | --repo | --expect-host-key-file | --user | --timeout)
        [ $# -ge 2 ] || die_usage "$1 needs a value"
        case "$1" in
        --web) WEB=$2 ;;
        --ssh) SSH_ADDR=$2 ;;
        --repo) REPO=$2 ;;
        --expect-host-key-file) EXPECT_FILE=$2 ;;
        --user) SSH_USER=$2 ;;
        --timeout) TIMEOUT=$2 ;;
        esac
        shift 2
        ;;
    --no-web-ui)
        WEB_UI=0
        shift
        ;;
    --keep-going)
        KEEP_GOING=1
        shift
        ;;
    -h | --help) usage ;;
    *) die_usage "unknown argument" ;;
    esac
done

[ -n "$WEB" ] && [ -n "$SSH_ADDR" ] && [ -n "$REPO" ] || usage

case "$WEB" in
http://* | https://*) ;;
*) die_usage "--web must be an http:// or https:// URL" ;;
esac
WEB=${WEB%/}
case "$WEB" in
*@* | *\?* | *\#* | *[!A-Za-z0-9._~:/%-]*) die_usage "--web must be a plain URL without credentials, query or fragment" ;;
esac

HOST=${SSH_ADDR%:*}
PORT=${SSH_ADDR##*:}
case "$PORT" in
'' | *[!0-9]*) die_usage "--ssh must be HOST:PORT" ;;
esac
case "$HOST" in
'' | *[!A-Za-z0-9._-]*) die_usage "--ssh host must be a name or IPv4 address" ;;
esac
case "$REPO" in
*[!A-Za-z0-9._/-]* | /* | */ | *..* | '' | -*) die_usage "--repo must be OWNER/NAME" ;;
*/*) ;;
*) die_usage "--repo must be OWNER/NAME" ;;
esac
case "$SSH_USER" in
'' | *[!A-Za-z0-9._-]* | -*) die_usage "--user has characters ssh would not take" ;;
esac
case "$TIMEOUT" in
'' | *[!0-9]* | 0) die_usage "--timeout must be a positive number of seconds" ;;
esac
if [ -n "$EXPECT_FILE" ] && [ ! -r "$EXPECT_FILE" ]; then
    die_usage "--expect-host-key-file is not readable"
fi
if [ -z "${SMOKE_SSH_KEY:-}" ] || [ ! -r "${SMOKE_SSH_KEY:-}" ]; then
    die_usage "SMOKE_SSH_KEY must name a readable private key file"
fi
if [ -n "${SMOKE_HTTP_USER:-}" ] && [ -z "${SMOKE_HTTP_PASSWORD:-}" ]; then
    die_usage "SMOKE_HTTP_USER needs SMOKE_HTTP_PASSWORD"
fi

for tool in git ssh ssh-keyscan ssh-keygen; do
    command -v "$tool" >/dev/null 2>&1 || die_usage "$tool is required"
done
HAVE_CURL=0
command -v curl >/dev/null 2>&1 && HAVE_CURL=1
HAVE_TIMEOUT=0
command -v timeout >/dev/null 2>&1 && HAVE_TIMEOUT=1

# Nothing from the caller's environment may turn on tracing that could echo
# a credential, or point git at the caller's config and credential helpers.
unset GIT_TRACE GIT_TRACE_CURL GIT_TRACE_PACKET GIT_TRACE_SETUP GIT_CURL_VERBOSE GIT_ASKPASS SSH_ASKPASS
GIT_CONFIG_GLOBAL=/dev/null
GIT_CONFIG_NOSYSTEM=1
GIT_TERMINAL_PROMPT=0
export GIT_CONFIG_GLOBAL GIT_CONFIG_NOSYSTEM GIT_TERMINAL_PROMPT

TMP=$(mktemp -d "${TMPDIR:-/tmp}/gq-smoke.XXXXXX")
ERR=$TMP/err
KNOWN_HOSTS=$TMP/known_hosts
WORK=$TMP/work
BRANCH="deploy-canary/$(date +%s)-$$"
BRANCH_CREATED=0
BRANCH_DELETED=0
PASSED=0
FAILED=0
LOCAL_SHA=

# Replaces every secret value in stdin with ***. awk reads the secrets from
# its environment, so none of them reaches a command line.
redact() {
    SMOKE_R1=${SMOKE_HTTP_TOKEN:-} SMOKE_R2=${SMOKE_HTTP_PASSWORD:-} SMOKE_R3=${SMOKE_HTTP_USER:-} \
        SMOKE_R4=${SMOKE_SSH_KEY:-} awk '
        BEGIN { n = split("SMOKE_R1 SMOKE_R2 SMOKE_R3 SMOKE_R4", names, " ") }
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

# Bounds a command by --timeout when timeout(1) exists; every network tool
# below also carries its own limit.
bounded() {
    if [ "$HAVE_TIMEOUT" = 1 ]; then
        timeout "$TIMEOUT" "$@"
    else
        "$@"
    fi
}

# ssh for git: the key, the pinned known_hosts and nothing from the
# caller's ssh config or agent. StrictHostKeyChecking is never relaxed.
cat >"$TMP/ssh-wrap" <<WRAP
#!/bin/sh
exec ssh -F /dev/null -i "\$SMOKE_SSH_KEY" -o IdentitiesOnly=yes -o IdentityAgent=none \\
    -o StrictHostKeyChecking=yes -o UserKnownHostsFile="$KNOWN_HOSTS" -o GlobalKnownHostsFile=/dev/null \\
    -o BatchMode=yes -o PasswordAuthentication=no -o ConnectTimeout=$TIMEOUT "\$@"
WRAP
chmod 700 "$TMP/ssh-wrap"

# Answers git's credential prompts from the environment, so neither the
# token nor the password is ever on a command line or in a file.
cat >"$TMP/askpass" <<'ASK'
#!/bin/sh
case "$1" in
Username*) printf '%s\n' "${SMOKE_HTTP_TOKEN:-${SMOKE_HTTP_USER:-}}" ;;
*) printf '%s\n' "${SMOKE_HTTP_PASSWORD:-x}" ;;
esac
ASK
chmod 700 "$TMP/askpass"

SSH_URL="ssh://$SSH_USER@$HOST:$PORT/$REPO"
HTTP_URL="$WEB/$REPO"

git_ssh() {
    GIT_SSH_COMMAND="$TMP/ssh-wrap" bounded git "$@"
}

# Only ever deletes a branch under deploy-canary/, and only the one this
# run created.
delete_canary() {
    case "$BRANCH" in
    deploy-canary/?*) ;;
    *) return 1 ;;
    esac
    [ "$BRANCH_CREATED" = 1 ] && [ -d "$WORK/.git" ] || return 0
    git_ssh -C "$WORK" push -q origin ":refs/heads/$BRANCH" || return 1
    BRANCH_DELETED=1
}

cleanup() {
    rc=$?
    trap - EXIT INT TERM
    if [ "$BRANCH_CREATED" = 1 ] && [ "$BRANCH_DELETED" = 0 ]; then
        if delete_canary >"$ERR" 2>&1; then
            printf 'WARN canary branch removed by cleanup\n'
        else
            printf 'FAIL cleanup: could not delete the canary branch (delete it by hand)\n'
            rc=1
        fi
    fi
    rm -rf "$TMP"
    exit "$rc"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# check NAME FUNCTION: runs FUNCTION in this shell with output captured,
# prints one PASS/FAIL line (plus up to five redacted lines of why).
check() {
    name=$1
    if "$2" >"$ERR" 2>&1; then
        PASSED=$((PASSED + 1))
        printf 'PASS %s\n' "$name"
        return 0
    fi
    FAILED=$((FAILED + 1))
    printf 'FAIL %s\n' "$name"
    head -n 5 "$ERR" | cut -c1-200 | redact | sed 's/^/     /'
    [ "$KEEP_GOING" = 1 ] || exit 1
}

# curl for a status line: no redirects followed, bounded, nothing echoed
# but the status and, for a redirect, where it points.
fetch() {
    curl -sS --max-time "$TIMEOUT" --connect-timeout "$TIMEOUT" -b "$TMP/jar" -c "$TMP/jar" -o "$TMP/body" \
        -w '%{http_code} %{redirect_url}' "$1"
}

# Escapes one value for a curl config file's double-quoted string.
curl_quote() {
    printf '%s' "$1" | sed 's/\\/\\\\/g; s/"/\\"/g'
}

check_readyz() {
    if [ "$HAVE_CURL" = 1 ]; then
        out=$(fetch "$WEB/_readyz") || return 1
        code=${out%% *}
        body=$(head -c 200 "$TMP/body" | tr -d '\r\n')
        [ "$code" = 200 ] && [ "$body" = ok ] && return 0
        printf '/_readyz answered %s %s\n' "$code" "$body"
        return 1
    fi
    command -v gitquarry >/dev/null 2>&1 || {
        echo "neither curl nor gitquarry on PATH"
        return 1
    }
    bounded gitquarry healthcheck --url "$WEB/_readyz" --timeout "$TIMEOUT"
}

# The scan result is the same host key the server holds in its bucket, so
# both colours must show the same fingerprint.
check_hostkey() {
    bounded ssh-keyscan -T "$TIMEOUT" -p "$PORT" "$HOST" >"$TMP/scanned" 2>/dev/null || true
    [ -s "$TMP/scanned" ] || {
        echo "no ssh host key from $HOST:$PORT (no banner?)"
        return 1
    }
    ssh-keygen -lf "$TMP/scanned" | awk '{print $2}' >"$TMP/scanned.fp"
    if [ -z "$EXPECT_FILE" ]; then
        cp "$TMP/scanned" "$KNOWN_HOSTS"
        HOSTKEY_WARN="host key not pinned ($(head -n 1 "$TMP/scanned.fp"))"
        return 0
    fi
    # The file is a known_hosts line, a public key, or bare SHA256: lines.
    {
        grep '^SHA256:' "$EXPECT_FILE" || true
        grep -v '^SHA256:' "$EXPECT_FILE" | grep -v '^#' >"$TMP/expect.pub" || true
        [ -s "$TMP/expect.pub" ] && ssh-keygen -lf "$TMP/expect.pub" | awk '{print $2}'
    } 2>/dev/null | awk '{print $1}' >"$TMP/expect.fp" || true
    [ -s "$TMP/expect.fp" ] || {
        echo "no usable key in the expected host key file"
        return 1
    }
    # Pin: trust only the scanned keys whose fingerprint was expected.
    : >"$KNOWN_HOSTS"
    ssh-keygen -lf "$TMP/scanned" >"$TMP/scanned.lf"
    n=0
    while read -r line; do
        n=$((n + 1))
        fp=$(printf '%s\n' "$line" | awk '{print $2}')
        if grep -qxF "$fp" "$TMP/expect.fp"; then
            grep -v '^#' "$TMP/scanned" | sed -n "${n}p" >>"$KNOWN_HOSTS"
        fi
    done <"$TMP/scanned.lf"
    [ -s "$KNOWN_HOSTS" ] || {
        printf 'host key mismatch: got %s\n' "$(paste -sd' ' "$TMP/scanned.fp")"
        return 1
    }
}

check_ls_ssh() {
    git_ssh ls-remote --heads -q "$SSH_URL" >/dev/null
}

check_ls_http() {
    if [ -n "${SMOKE_HTTP_TOKEN:-}${SMOKE_HTTP_USER:-}" ]; then
        GIT_ASKPASS="$TMP/askpass" bounded git -c http.followRedirects=false ls-remote --heads -q "$HTTP_URL" >/dev/null
    else
        bounded git -c http.followRedirects=false ls-remote --heads -q "$HTTP_URL" >/dev/null
    fi
}

# Pushing exercises the pre-receive hook, the pack upload and the refs CAS;
# the clone back proves what the server stored is what was sent.
check_push() {
    git_ssh clone -q --depth 1 "$SSH_URL" "$WORK" || return 1
    git -C "$WORK" -c user.name=smoke -c user.email=smoke@invalid -c commit.gpgsign=false \
        commit -q --allow-empty -m "deploy canary" || return 1
    LOCAL_SHA=$(git -C "$WORK" rev-parse HEAD)
    BRANCH_CREATED=1
    git_ssh -C "$WORK" push -q origin "HEAD:refs/heads/$BRANCH"
}

check_clone_back() {
    git_ssh clone -q --depth 1 --branch "$BRANCH" "$SSH_URL" "$TMP/back" || return 1
    back=$(git -C "$TMP/back" rev-parse HEAD)
    [ "$back" = "$LOCAL_SHA" ] || {
        echo "pushed commit and cloned commit differ"
        return 1
    }
}

check_delete() {
    delete_canary || return 1
    if git_ssh ls-remote --heads "$SSH_URL" "refs/heads/$BRANCH" | grep -q .; then
        echo "canary branch still listed after delete"
        return 1
    fi
}

# The web login form with the canary's own password, so the repo page of a
# private repo can be read. The credentials go to curl through a config on
# stdin, never a command line. A canary account has no 2FA.
check_web_login() {
    fetch "$WEB/_login" >/dev/null || return 1
    csrf=$(sed -n 's/.*name="csrf" value="\([^"]*\)".*/\1/p' "$TMP/body" | head -n 1)
    [ -n "$csrf" ] || {
        echo "login page carries no csrf field"
        return 1
    }
    code=$(
        {
            printf 'data-urlencode = "csrf=%s"\n' "$csrf"
            printf 'data-urlencode = "username=%s"\n' "$(curl_quote "${SMOKE_HTTP_USER:-}")"
            printf 'data-urlencode = "password=%s"\n' "$(curl_quote "${SMOKE_HTTP_PASSWORD:-}")"
            printf 'data-urlencode = "return_to=/"\n'
        } | curl -sS --max-time "$TIMEOUT" --connect-timeout "$TIMEOUT" -b "$TMP/jar" -c "$TMP/jar" \
            -o /dev/null -w '%{http_code}' -K - "$WEB/_login"
    ) || return 1
    [ "$code" = 303 ] && grep -q 'web-session' "$TMP/jar" || {
        echo "web login answered $code"
        return 1
    }
}

# A redirect to the same origin's /_login means the server rendered its
# login gate, which proves it serves; any other redirect fails.
check_page() {
    out=$(fetch "$1") || return 1
    code=${out%% *}
    target=${out#* }
    case "$code" in
    200)
        if grep -qi 'internal error' "$TMP/body"; then
            echo "body of $2 carries an internal error marker"
            return 1
        fi
        ;;
    301 | 302 | 303 | 307 | 308)
        case "$target" in
        "$WEB"/_login*) ;;
        *)
            echo "$2 redirected away from the login page"
            return 1
            ;;
        esac
        ;;
    *)
        echo "$2 answered $code"
        return 1
        ;;
    esac
}

check_home() { check_page "$WEB/" home; }
check_repo_page() { check_page "$WEB/$REPO" repo; }

# `[web] enabled = false`: a page that answers means the colour started on
# another config than the one the deploy is for.
check_no_web_ui() {
    for path in / /_login; do
        out=$(fetch "$WEB$path") || return 1
        [ "${out%% *}" = 404 ] || {
            echo "$path answered ${out%% *}, not 404: the web UI is on"
            return 1
        }
    done
}

HOSTKEY_WARN=
check readyz check_readyz
check ssh-hostkey check_hostkey
[ -z "$HOSTKEY_WARN" ] || printf 'WARN %s\n' "$HOSTKEY_WARN"
check ls-remote-ssh check_ls_ssh
check ls-remote-http check_ls_http
check push-canary check_push
check clone-back check_clone_back
check delete-canary check_delete
if [ "$HAVE_CURL" = 1 ] && [ "$WEB_UI" = 0 ]; then
    check no-web-ui check_no_web_ui
elif [ "$HAVE_CURL" = 1 ]; then
    [ -z "${SMOKE_HTTP_USER:-}" ] || check web-login check_web_login
    check home-page check_home
    check repo-page check_repo_page
else
    FAILED=$((FAILED + 1))
    printf 'FAIL home-page: curl is required\n'
fi

printf 'smoke: %s passed, %s failed\n' "$PASSED" "$FAILED"
[ "$FAILED" = 0 ]
