#!/bin/sh
# usage: scripts/release-version.sh >>"$GITHUB_OUTPUT"
#
# What release.yml and gq-release.yml decide before building, shared so that
# both agree on whether a run publishes. Reads EVENT, REF_TYPE and REF_NAME;
# prints `version`, `publish`, `stable` and `epoch`, and fails on a tag that
# doesn't match the workspace version or has no technical notes.
set -eu

cd "$(dirname "$0")/.."
cargo_version=$(awk '/^\[workspace.package\]/{p=1;next} /^\[/{p=0} p && /^version *=/{gsub(/[" ]/,"",$0); sub(/^version=/,"",$0); print; exit}' Cargo.toml)
[ -n "$cargo_version" ] || { echo "no [workspace.package] version in Cargo.toml" >&2; exit 1; }
publish=false
stable=false
# A workflow_dispatch started on a tag is still a dry run: only the tag push
# publishes.
if [ "$EVENT" = push ] && [ "$REF_TYPE" = tag ]; then
    if [ "$REF_NAME" != "v$cargo_version" ]; then
        echo "tag $REF_NAME does not match the workspace version $cargo_version" >&2
        exit 1
    fi
    [ -f "tag-changelog/$REF_NAME.md" ] || { echo "tag-changelog/$REF_NAME.md is missing" >&2; exit 1; }
    publish=true
    if printf '%s' "$cargo_version" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$'; then stable=true; fi
fi
# SOURCE_DATE_EPOCH for the builds: the source's time, not the run's.
epoch=$(git log -1 --format=%ct)
printf 'version=%s\npublish=%s\nstable=%s\nepoch=%s\n' "$cargo_version" "$publish" "$stable" "$epoch"
