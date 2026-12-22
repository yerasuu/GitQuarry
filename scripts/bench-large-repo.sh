#!/usr/bin/env bash
# Times gitquarry's hot paths on a synthetic large repo and prints a Markdown
# table. Everything lives under one mktemp directory that this script creates
# and removes: a throw-away bucket (engine=files), mirrors dir, config, HOME and
# the fast-import source. The running instance is a local server on 127.0.0.1
# that is killed on exit.
#
#   GQ_BENCH_COMMITS=10100 GQ_BENCH_FILES=20 scripts/bench-large-repo.sh
#   GQ_BIN=/path/to/gitquarry scripts/bench-large-repo.sh   (default: the debug build)
#
# Defaults to just over 10000 commits so the web log at skip=10000 reads a real
# page rather than an empty one, and stays small enough to run in about a minute.
set -euo pipefail

commits=${GQ_BENCH_COMMITS:-10100}
files=${GQ_BENCH_FILES:-20}
for value in "$commits" "$files"; do
    case $value in
        '' | *[!0-9]* | 0) echo "bench: commit and file counts must be positive integers" >&2; exit 2 ;;
    esac
done

repo_root=$(cd "$(dirname "$0")/.." && pwd)
bin=${GQ_BIN:-${CARGO_TARGET_DIR:-$repo_root/target}/debug/gitquarry}
[ -x "$bin" ] || { echo "bench: no gitquarry binary at $bin (build it or set GQ_BIN)" >&2; exit 2; }
bin=$(cd "$(dirname "$bin")" && pwd)/$(basename "$bin")

tmp=$(mktemp -d "${TMPDIR:-/tmp}/gq-bench.XXXXXX")
server_pid=
cleanup() {
    if [ -n "$server_pid" ]; then
        kill "$server_pid" 2>/dev/null || true
        wait "$server_pid" 2>/dev/null || true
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
repo=large
password=$(LC_ALL=C tr -dc 'A-Za-z0-9' </dev/urandom 2>/dev/null | head -c 24 || true)
passphrase=$(LC_ALL=C tr -dc 'A-Za-z0-9' </dev/urandom 2>/dev/null | head -c 24 || true)
[ ${#password} -eq 24 ] && [ ${#passphrase} -eq 24 ] || { echo "bench: couldn't draw random secrets" >&2; exit 1; }
mkdir "$bucket" "$src" "$work" "$tmp/home"

# A free port per run; a clash fails the start below with the server's own log.
web_port=$((20000 + RANDOM % 20000))
ssh_port=$((web_port + 1))
base="http://127.0.0.1:$web_port"
remote="http://$user:$password@127.0.0.1:$web_port/$user/$repo"

export GIT_CONFIG_GLOBAL=/dev/null GIT_TERMINAL_PROMPT=0
export HOME="$tmp/home" XDG_CONFIG_HOME="$tmp/home/.config" XDG_DATA_HOME="$tmp/home/.local/share" \
    XDG_CACHE_HOME="$tmp/home/.cache"

now_ms() { echo $(($(date +%s%N) / 1000000)); }

# The server logs ANSI colour codes into its log file, which garble a terminal.
log_tail() { tail -n 30 "$log" | sed 's/\x1b\[[0-9;]*m//g'; }

results=()
# Runs one step, records its wall time, and stops the whole bench on failure:
# a number from a failed step would look like a fast one.
measure() {
    local label=$1 how=$2 rc=0 start end
    shift 2
    start=$(now_ms)
    "$@" >>"$tmp/steps.log" 2>&1 || rc=$?
    end=$(now_ms)
    if [ "$rc" -ne 0 ]; then
        echo "bench: step '$label' failed (exit $rc); last server log lines:" >&2
        log_tail >&2 || true
        exit 1
    fi
    results+=("$label|$((end - start))|$how")
}

write_config() {
    umask 077
    printf '[buckets.main]\ndriver = "local"\nengine = "files"\nbucket = "%s"\npassphrase = "%s"\n' \
        "$bucket" "$passphrase" >"$config"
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
    local code
    code=$(curl -sS -o "$tmp/setup.html" -w '%{http_code}' -c "$jar" -b "$jar" -X POST "$base/_setup" \
        --data-urlencode "token=$token" \
        --data-urlencode "name=main" \
        --data-urlencode "driver=local" \
        --data-urlencode "local_bucket=$bucket" \
        --data-urlencode "admin_username=$user" \
        --data-urlencode "admin_password=$password" \
        --data-urlencode "admin_password_confirm=$password")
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
    curl -fsS -o /dev/null -c "$jar" -b "$jar" -X POST "$base/_login" \
        --data-urlencode "csrf=$csrf" \
        --data-urlencode "username=$user" \
        --data-urlencode "password=$password" \
        --data-urlencode "return_to=/"
}

create_repo() {
    local csrf
    csrf=$(csrf_from "$base/_new")
    [ -n "$csrf" ] || { echo "bench: no repo-new csrf token; login failed?" >&2; exit 1; }
    curl -fsS -o /dev/null -c "$jar" -b "$jar" -X POST "$base/_new" \
        --data-urlencode "csrf=$csrf" \
        --data-urlencode "namespace=$user" \
        --data-urlencode "name=$repo" \
        --data-urlencode "visibility=private"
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

write_config
echo "bench: starting gitquarry on $base (commits=$commits files=$files)" >&2
start_server
setup_admin
for _ in $(seq 1 300); do
    curl -s -o /dev/null "$base/" && break
    sleep 0.1
done
login
create_repo

git -C "$src" init -q -b main
measure "generate history" "fast-import, $commits commits" generate_history
measure "push (bulk)" "first push of the whole history" \
    git -C "$src" push -q "$remote" main:refs/heads/main

# Cold: a restart with an empty mirrors dir, so the first read rebuilds it from the bucket.
stop_server
rm -rf "$mirrors"
start_server
measure "sync cold" "first ls-remote after restart, empty mirrors dir" sync_probe
measure "sync warm" "second ls-remote, mirror already built" sync_probe

measure "clone" "full clone" git clone -q "$remote" "$work/full"
measure "clone --depth=1" "shallow clone, tip only" git clone -q --depth=1 "$remote" "$work/shallow"
measure "clone --filter=blob:none" "partial clone, no blobs" git clone -q --filter=blob:none "$remote" "$work/filter"

git -C "$work/full" -c user.name=Bench -c user.email=bench@example.invalid \
    commit -q --allow-empty -m "bench: one more commit"
measure "push (one commit)" "incremental push, one commit" \
    git -C "$work/full" push -q origin HEAD:refs/heads/main

measure "web log skip=0" "log page, first page" web_log 0
measure "web log skip=10000" "log page, deep page" web_log 10000

printf '| Step | Wall time (ms) | What is measured |\n'
printf '|---|---:|---|\n'
for row in "${results[@]}"; do
    IFS='|' read -r label ms how <<<"$row"
    printf '| %s | %s | %s |\n' "$label" "$ms" "$how"
done
