#!/bin/sh
# The release notes of a tag, grouped from the Conventional Commits since
# the previous tag (every commit for the first release). Other types
# (docs, test, ci, ...) do not change what users get, so they are left out.
#
#   release-notes.sh [TAG]    default: HEAD
set -eu
to=${1:-HEAD}
if from=$(git describe --tags --abbrev=0 --match 'v[0-9]*' "$to^" 2> /dev/null); then
    range="$from..$to"
else
    range=$to
fi

# "feat(scan)!: read X" -> "- scan: read X"
item() { sed -E 's/^[a-z]+\(([^)]*)\)!?: /- \1: /; s/^[a-z]+!?: /- /'; }

section() {
    lines=$(git log --no-merges --format=%s "$range" | grep -E "$2" | item || true)
    [ -z "$lines" ] || printf '## %s\n\n%s\n\n' "$1" "$lines"
}

breaking=$({
    git log --no-merges --format=%s "$range" | grep -E '^[a-z]+(\([^)]*\))?!: ' || true
    git log --no-merges --format=%s --grep='^BREAKING[ -]CHANGE:' "$range"
} | sort -u | item)
[ -z "$breaking" ] || printf '## Breaking changes\n\n%s\n\n' "$breaking"
section Features '^feat(\([^)]*\))?!?: '
section Fixes '^fix(\([^)]*\))?!?: '
section Performance '^perf(\([^)]*\))?!?: '
repo=${GITHUB_REPOSITORY:-petit-chat/pressreel}
cat << NOTES
## Install or update

    curl -fsSL https://github.com/$repo/releases/latest/download/install.sh | sh    # macOS, Linux
    irm https://github.com/$repo/releases/latest/download/install.ps1 | iex         # Windows

The scripts check each download against SHA256SUMS.
NOTES
