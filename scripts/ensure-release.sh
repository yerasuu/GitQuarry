#!/bin/sh
# usage: scripts/ensure-release.sh TAG
#
# Makes sure the GitHub release of TAG exists, without any asset. release.yml
# and gq-release.yml both call it, in either order or at once, and then upload
# their own files, so whichever comes first writes the same title and body.
#
# The release is created empty because `gh release create` with files goes
# through a draft, and two drafts of one tag can coexist.
#
# Needs GH_TOKEN, STABLE (`true` or not), GITHUB_SERVER_URL and
# GITHUB_REPOSITORY.
set -eu

tag=$1
root=$(cd "$(dirname "$0")/.." && pwd)

exists() { gh release view "$tag" >/dev/null 2>&1; }

if exists; then exit 0; fi

notes=$(mktemp)
trap 'rm -f "$notes"' EXIT
# The CHANGELOG section of this version is the body; without one GitHub
# generates it.
"$root/scripts/release-notes.sh" "$tag" "$root/CHANGELOG.md" \
    "$GITHUB_SERVER_URL/$GITHUB_REPOSITORY/blob/$tag/CHANGELOG.md" >"$notes"
if [ -s "$notes" ]; then
    set -- --notes-file "$notes"
else
    set -- --generate-notes
fi
[ "$STABLE" = true ] || set -- "$@" --prerelease

for attempt in 1 2 3; do
    if gh release create "$tag" --verify-tag --title "$tag" "$@"; then exit 0; fi
    # The other workflow may have created it in between.
    if exists; then exit 0; fi
    echo "ensure-release: attempt $attempt failed" >&2
    sleep "${RETRY_DELAY:-10}"
done
echo "ensure-release: no release for $tag" >&2
exit 1
