#!/usr/bin/env bash
# Times gitquarry's hot paths on a synthetic large repo and prints a Markdown
# table with the median and range of GQ_BENCH_RUNS runs per step. Everything
# lives under one mktemp directory that this script creates and removes: a
# throw-away bucket, mirrors dir, config, HOME and the fast-import source. The
# running instance is a local server on 127.0.0.1 that is killed on exit.
#
#   GQ_BENCH_COMMITS=10100 GQ_BENCH_FILES=20 GQ_BENCH_RUNS=3 scripts/bench-large-repo.sh
#   GQ_BIN=/path/to/release/gitquarry scripts/bench-large-repo.sh
#   GQ_BENCH_LATENCY_MS=40 GQ_BENCH_S3_UPSTREAM=127.0.0.1:9000 GQ_BENCH_S3_BUCKET=b \
#       GQ_BENCH_S3_ACCESS_KEY=... GQ_BENCH_S3_SECRET_KEY=... scripts/bench-large-repo.sh
#
# The binary must be a release build: a debug one is an order of magnitude
# slower and misleads (override with GQ_BENCH_ALLOW_DEBUG=1). Git authenticates
# with a git token rather than the password, since Argon2id verification on
# every request would be the thing measured. Latency needs an S3-compatible
# endpoint to forward to; the local driver has no delay knob and shipped code
# stays unchanged, so scripts/bench-delay-proxy.py sits in front of that endpoint.
#
# Defaults to just over 10000 commits so the web log at skip=10000 reads a real
# page rather than an empty one.
set -euo pipefail

commits=${GQ_BENCH_COMMITS:-10100}
files=${GQ_BENCH_FILES:-20}
runs=${GQ_BENCH_RUNS:-3}
latency=${GQ_BENCH_LATENCY_MS:-0}
for value in "$commits" "$files" "$runs"; do
    case $value in
        '' | *[!0-9]* | 0) echo "bench: commit, file and run counts must be positive integers" >&2; exit 2 ;;
    esac
done
# The server refuses a skip past the end of the history, so a small run reads
# a page near the tail instead of skip=10000.
deep=10000
[ "$commits" -gt 10000 ] || deep=$((commits * 2 / 3))
case $latency in '' | *[!0-9]*) echo "bench: GQ_BENCH_LATENCY_MS must be a number of ms" >&2; exit 2 ;; esac
if [ "$latency" -gt 0 ]; then
    : "${GQ_BENCH_S3_UPSTREAM:?bench: latency needs GQ_BENCH_S3_UPSTREAM (host:port of a local S3-compatible server)}"
    : "${GQ_BENCH_S3_BUCKET:?bench: latency needs GQ_BENCH_S3_BUCKET}"
    : "${GQ_BENCH_S3_ACCESS_KEY:?bench: latency needs GQ_BENCH_S3_ACCESS_KEY}"
    : "${GQ_BENCH_S3_SECRET_KEY:?bench: latency needs GQ_BENCH_S3_SECRET_KEY}"
fi

repo_root=$(cd "$(dirname "$0")/.." && pwd)
bin=${GQ_BIN:-${CARGO_TARGET_DIR:-$repo_root/target}/release/gitquarry}
[ -x "$bin" ] || { echo "bench: no gitquarry binary at $bin (cargo build --release -p gitquarry, or set GQ_BIN)" >&2; exit 2; }
case $bin in
    */debug/*) [ "${GQ_BENCH_ALLOW_DEBUG:-0}" = 1 ] || { echo "bench: $bin is a debug build; use a release one" >&2; exit 2; } ;;
esac
bin=$(cd "$(dirname "$bin")" && pwd)/$(basename "$bin")

tmp=$(mktemp -d "${TMPDIR:-/tmp}/gq-bench.XXXXXX")
server_pid=
proxy_pid=
cleanup() {
    if [ -n "$server_pid" ]; then
        kill "$server_pid" 2>/dev/null || true
        wait "$server_pid" 2>/dev/null || true
    fi
    if [ -n "$proxy_pid" ]; then
        kill "$proxy_pid" 2>/dev/null || true
        wait "$proxy_pid" 2>/dev/null || true
    fi
    rm -rf "$tmp"
}
trap cleanup EXIT

log="$tmp/server.log"
bucket="$tmp/bucket"
mirrors="$tmp/mirrors"
config="$tmp/gitquarry.toml"
jar="$tmp/cookies.txt"
src="$tmp/src"
work="$tmp/work"
user=bench
token=
password=$(LC_ALL=C tr -dc 'A-Za-z0-9' </dev/urandom 2>/dev/null | head -c 24 || true)
passphrase=$(LC_ALL=C tr -dc 'A-Za-z0-9' </dev/urandom 2>/dev/null | head -c 24 || true)
[ ${#password} -eq 24 ] && [ ${#passphrase} -eq 24 ] || { echo "bench: couldn't draw random secrets" >&2; exit 1; }
mkdir "$bucket" "$src" "$work" "$tmp/home"

# A free port per run; a clash fails the start below with the server's own log.
web_port=$((20000 + RANDOM % 20000))
ssh_port=$((web_port + 1))
base="http://127.0.0.1:$web_port"
proxy_port=$((web_port + 2))

export GIT_CONFIG_GLOBAL=/dev/null GIT_TERMINAL_PROMPT=0
export HOME="$tmp/home" XDG_CONFIG_HOME="$tmp/home/.config" XDG_DATA_HOME="$tmp/home/.local/share" \
    XDG_CACHE_HOME="$tmp/home/.cache"

now_ms() { echo $(($(date +%s%N) / 1000000)); }

# The server logs ANSI colour codes into its log file, which garble a terminal.
log_tail() { tail -n 30 "$log" | sed 's/\x1b\[[0-9;]*m//g'; }

results=()
# Runs one step, records its wall time, and stops the whole bench on failure:
# a number from a failed step would look like a fast one. Rows are
# label|ms|what; the summary groups them by label.
measure() {
    local label=$1 how=$2 rc=0 start end
    shift 2
    start=$(now_ms)
    "$@" >>"$tmp/steps.log" 2>&1 || rc=$?
    end=$(now_ms)
    if [ "$rc" -ne 0 ]; then
        echo "bench: step '$label' failed (exit $rc); last server log lines:" >&2
        log_tail >&2 || true
        echo "bench: step output:" >&2
        tail -n 15 "$tmp/steps.log" >&2 || true
        exit 1
    fi
    results+=("$label|$((end - start))|$how")
}

write_config() {
    umask 077
    if [ "$latency" -gt 0 ]; then
        printf '[buckets.main]\ndriver = "s3"\nbucket = "%s"\nregion = "us-east-1"\nendpoint_url = "http://127.0.0.1:%s"\naccess_key_id = "%s"\nsecret_access_key = "%s"\npath_style = true\npassphrase = "%s"\n' \
            "$GQ_BENCH_S3_BUCKET" "$proxy_port" "$GQ_BENCH_S3_ACCESS_KEY" "$GQ_BENCH_S3_SECRET_KEY" "$passphrase" >"$config"
    else
        printf '[buckets.main]\ndriver = "local"\nengine = "files"\nbucket = "%s"\npassphrase = "%s"\n' \
            "$bucket" "$passphrase" >"$config"
    fi
}

start_proxy() {
    python3 -I "$(dirname "$0")/bench-delay-proxy.py" "$proxy_port" "$GQ_BENCH_S3_UPSTREAM" "$latency" >>"$tmp/proxy.log" 2>&1 &
    proxy_pid=$!
    sleep 0.5
    kill -0 "$proxy_pid" 2>/dev/null || { echo "bench: delay proxy failed:" >&2; cat "$tmp/proxy.log" >&2; exit 1; }
}

start_server() {
    GITQUARRY_CONFIG="$config" "$bin" --web-bind "127.0.0.1:$web_port" --ssh-bind "127.0.0.1:$ssh_port" \
        --mirrors-dir "$mirrors" >>"$log" 2>&1 &
    server_pid=$!
    for _ in $(seq 1 300); do
        if ! kill -0 "$server_pid" 2>/dev/null; then
            echo "bench: gitquarry exited during start; see the log tail below" >&2
            log_tail >&2
            exit 1
        fi
        curl -s -o /dev/null "$base/" && return 0
        sleep 0.1
    done
    echo "bench: gitquarry didn't answer on $base" >&2
    exit 1
}

stop_server() {
    kill "$server_pid"
    wait "$server_pid" 2>/dev/null || true
    server_pid=
}

# Writes a secret to a 0600 file under $tmp for curl's `--data-urlencode name@file`:
# a value on the command line is readable by any local user in /proc/*/cmdline.
secret_file() {
    (umask 077 && printf '%s' "$2" >"$tmp/$1")
}

# The config has no admin yet, so the server runs its setup wizard, which logs a
# one-time token with the setup URL. The wizard keeps the stored engine and
# passphrase when they are already in the config, which is why the script writes it.
setup_admin() {
    local token=
    for _ in $(seq 1 300); do
        token=$(grep -o 'token=[A-Za-z0-9_-]*' "$log" | head -n 1 | cut -d= -f2 || true)
        [ -n "$token" ] && break
        sleep 0.1
    done
    [ -n "$token" ] || { echo "bench: no setup token in the server log" >&2; exit 1; }
    local code driver=local
    [ "$latency" -gt 0 ] && driver=s3
    secret_file s3secret "${GQ_BENCH_S3_SECRET_KEY:-}"
    secret_file password "$password"
    code=$(curl -sS -o "$tmp/setup.html" -w '%{http_code}' -c "$jar" -b "$jar" -X POST "$base/_setup" \
        --data-urlencode "token=$token" \
        --data-urlencode "name=main" \
        --data-urlencode "driver=$driver" \
        --data-urlencode "local_bucket=$bucket" \
        --data-urlencode "s3_bucket=${GQ_BENCH_S3_BUCKET:-}" \
        --data-urlencode "s3_region=us-east-1" \
        --data-urlencode "s3_endpoint_url=http://127.0.0.1:$proxy_port" \
        --data-urlencode "s3_access_key_id=${GQ_BENCH_S3_ACCESS_KEY:-}" \
        --data-urlencode "s3_secret_access_key@$tmp/s3secret" \
        --data-urlencode "s3_path_style=on" \
        --data-urlencode "admin_username=$user" \
        --data-urlencode "admin_password@$tmp/password" \
        --data-urlencode "admin_password_confirm@$tmp/password")
    if [ "$code" -ge 400 ]; then
        echo "bench: setup wizard refused the admin (HTTP $code):" >&2
        sed 's/<[^>]*>/ /g' "$tmp/setup.html" | tr -s ' ' >&2
        exit 1
    fi
}

csrf_from() {
    curl -fsS -c "$jar" -b "$jar" "$1" | grep -o 'name="csrf" value="[^"]*"' | head -n 1 \
        | sed 's/.*value="//;s/"$//'
}

login() {
    local csrf
    csrf=$(csrf_from "$base/_login")
    [ -n "$csrf" ] || { echo "bench: no login csrf token" >&2; exit 1; }
    secret_file password "$password"
    curl -fsS -o /dev/null -c "$jar" -b "$jar" -X POST "$base/_login" \
        --data-urlencode "csrf=$csrf" \
        --data-urlencode "username=$user" \
        --data-urlencode "password@$tmp/password" \
        --data-urlencode "return_to=/"
}

create_repo() {
    local csrf name=$1
    csrf=$(csrf_from "$base/_new")
    [ -n "$csrf" ] || { echo "bench: no repo-new csrf token; login failed?" >&2; exit 1; }
    curl -fsS -o /dev/null -c "$jar" -b "$jar" -X POST "$base/_new" \
        --data-urlencode "csrf=$csrf" \
        --data-urlencode "namespace=$user" \
        --data-urlencode "name=$name" \
        --data-urlencode "visibility=private"
}

# A git token is checked with a cheap lookup; the account password would be
# re-hashed with Argon2id on each git request. The secret is shown once in the
# reveal banner's <pre>.
mint_token() {
    local csrf scopes page
    csrf=$(csrf_from "$base/_account/pat")
    [ -n "$csrf" ] || { echo "bench: no token-page csrf" >&2; exit 1; }
    scopes=$(for i in $(seq 1 "$runs"); do printf '%s/r%s:developer,' "$user" "$i"; done)
    page=$(curl -fsS -c "$jar" -b "$jar" -X POST "$base/_account/pat" \
        --data-urlencode "csrf=$csrf" --data-urlencode "pat_action=create" --data-urlencode "kind=git" \
        --data-urlencode "label=bench" --data-urlencode "lifetime=30" --data-urlencode "scopes=${scopes%,}")
    token=$(printf '%s' "$page" | grep -o '<pre>[^<]*</pre>' | head -n 1 | sed 's/<[^>]*>//g')
    [ -n "$token" ] || { echo "bench: no token in the reveal banner" >&2; exit 1; }
    local auth
    # The git smart-HTTP gate reads the token from the Basic username.
    auth=$(printf '%s:x' "$token" | base64 -w0)
    # Preemptive, so no 401 round trip is timed; kept in env so it isn't in ps.
    export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=http.extraheader "GIT_CONFIG_VALUE_0=Authorization: Basic $auth"
}

# One commit per step after the first, each touching one file, so the history
# is linear and every commit adds a tree; the first commit creates every file.
generate_history() {
    awk -v commits="$commits" -v files="$files" '
        function emit(f, rev,    content) {
            content = "file " f " rev " rev "\n"
            printf "M 100644 inline dir%d/f%d.txt\ndata %d\n%s", f % 5, f, length(content), content
        }
        BEGIN {
            for (i = 1; i <= commits; i++) {
                msg = "commit " i
                printf "commit refs/heads/main\nmark :%d\n", i
                printf "committer Bench <bench@example.invalid> %d +0000\n", 1700000000 + i
                printf "data %d\n%s\n", length(msg), msg
                if (i > 1) printf "from :%d\n", i - 1
                if (i == 1) {
                    for (f = 0; f < files; f++) emit(f, i)
                } else {
                    emit(i % files, i)
                }
                printf "\n"
            }
        }
    ' | git -C "$src" fast-import --quiet
}

sync_probe() { git ls-remote "$remote" >/dev/null; }

web_log() {
    curl -fsS -o /dev/null -b "$jar" "$base/$user/$repo?view=log&skip=$1"
}

[ "$latency" -gt 0 ] && start_proxy
write_config
echo "bench: starting gitquarry on $base (commits=$commits files=$files runs=$runs latency=${latency}ms)" >&2
start_server
setup_admin
login
for i in $(seq 1 "$runs"); do create_repo "r$i"; done
mint_token

git -C "$src" init -q -b main
measure "generate history" "fast-import, $commits commits" generate_history

# Each run gets its own repo, so every push is a first push and every sync
# after the restart is cold.
for i in $(seq 1 "$runs"); do
    repo=r$i
    remote="http://127.0.0.1:$web_port/$user/$repo"
    echo "bench: run $i of $runs" >&2
    measure "push (bulk)" "first push of the whole history" \
        git -C "$src" push -q "$remote" main:refs/heads/main

    # Cold: a restart with an empty mirrors dir, so the first read rebuilds it from the bucket.
    stop_server
    rm -rf "$mirrors"
    start_server
    rm -f "$jar"
    login
    measure "sync cold" "first ls-remote after restart, empty mirrors dir" sync_probe
    measure "sync warm" "second ls-remote, mirror already built" sync_probe

    measure "clone" "full clone" git clone -q "$remote" "$work/full$i"
    measure "clone --depth=1" "shallow clone, tip only" git clone -q --depth=1 "$remote" "$work/shallow$i"
    measure "clone --filter=blob:none" "partial clone, no blobs" git clone -q --filter=blob:none "$remote" "$work/filter$i"

    git -C "$work/full$i" -c user.name=Bench -c user.email=bench@example.invalid \
        commit -q --allow-empty -m "bench: one more commit"
    measure "push (one commit)" "incremental push, one commit" \
        git -C "$work/full$i" push -q origin HEAD:refs/heads/main

    measure "web log skip=0" "log page, first page" web_log 0
    measure "web log skip=$deep" "log page, deep page" web_log "$deep"
    rm -rf "$work/full$i" "$work/shallow$i" "$work/filter$i"
done

printf '\nbench: binary=%s runs=%s latency=%sms\n\n' "$bin" "$runs" "$latency"
printf '| Step | Median (ms) | Min (ms) | Max (ms) | What is measured |\n'
printf '|---|---:|---:|---:|---|\n'
printf '%s\n' "${results[@]}" | awk -F'|' '
    !($1 in n) { order[++k] = $1; how[$1] = $3 }
    { v[$1, ++n[$1]] = $2 + 0 }
    END {
        for (j = 1; j <= k; j++) {
            l = order[j]; c = n[l]
            for (a = 1; a <= c; a++) s[a] = v[l, a]
            for (a = 2; a <= c; a++) { x = s[a]; b = a - 1; while (b > 0 && s[b] > x) { s[b + 1] = s[b]; b-- } s[b + 1] = x }
            med = (c % 2) ? s[(c + 1) / 2] : (s[c / 2] + s[c / 2 + 1]) / 2
            printf "| %s | %d | %d | %d | %s |\n", l, med, s[1], s[c], how[l]
        }
    }'
