#!/usr/bin/env bash
# The body of the GitHub release of TAG: its CHANGELOG section. GitHub refuses
# a body over 125000 characters, so a longer section keeps whole "###" parts,
# taken in the order an operator needs them, and links the file for the rest.
# Prints nothing when the version has no section.
#
# usage: release-notes.sh TAG CHANGELOG URL
set -euo pipefail

tag=$1 changelog=$2 url=$3

# Counted in bytes (never fewer than characters), with room for the footer.
LC_ALL=C awk -v n=0 -v version="${tag#v}" -v tag="$tag" -v url="$url" -v limit=123000 '
  index($0, "## [" version "]") == 1 { inside = 1; next }
  /^## \[/ { inside = 0 }
  !inside { next }
  # A link relative to the repository does not resolve from the release page.
  /^(Release|Technical) notes: \[/ { next }
  /^### / { name[++n] = substr($0, 5) }
  { part[n] = part[n] $0 "\n"; total += length($0) + 1 }
  END {
    if (!total) exit
    if (total <= limit) {
      for (i = 0; i <= n; i++) keep[i] = 1
    } else {
      used = length(part[0]); keep[0] = 1
      split("Breaking,Upgrade notes,Security,Added,Changed", first, ",")
      for (r = 1; r <= 5; r++) wanted[first[r]] = r
      for (r = 1; r <= 6; r++)
        for (i = 1; i <= n; i++)
          if ((wanted[name[i]] ? wanted[name[i]] : 6) == r && used + length(part[i]) <= limit) {
            keep[i] = 1; used += length(part[i])
          }
    }
    for (i = 0; i <= n; i++)
      if (keep[i]) printf "%s", part[i]
      else omitted = omitted (omitted ? ", " : "") name[i]
    if (omitted) printf "\nToo long for this page: %s. Full notes in [CHANGELOG.md](%s).\n", omitted, url
    printf "\nTechnical notes: the attached `technical-notes-%s.md`.\n", tag
  }
' "$changelog"
