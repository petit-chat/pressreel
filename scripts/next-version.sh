#!/bin/sh
# Semantic release: the next version, from the Conventional Commits since
# the last tag (semver: a breaking change bumps the major, feat the minor,
# fix and perf the patch). Prints nothing when no commit changes what users
# get (only docs, tests, ci...): then there is no release. With no tag yet,
# the first release is the version in Cargo.toml.
#
#   next-version.sh    e.g. 0.2.0
set -eu
if ! last=$(git describe --tags --abbrev=0 --match 'v[0-9]*' 2> /dev/null); then
    sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1
    exit 0
fi
subjects=$(git log --no-merges --format=%s "$last..HEAD")
if git log --no-merges --format=%B "$last..HEAD" | grep -Eq '^BREAKING[ -]CHANGE:' ||
    printf '%s\n' "$subjects" | grep -Eq '^[a-z]+(\([^)]*\))?!: '; then
    bump=major
elif printf '%s\n' "$subjects" | grep -Eq '^feat(\([^)]*\))?: '; then
    bump=minor
elif printf '%s\n' "$subjects" | grep -Eq '^(fix|perf)(\([^)]*\))?: '; then
    bump=patch
else
    exit 0
fi
# Pre-releases are never tagged here (v1.0.0-rc.1 would count as 1.0.0).
IFS=. read -r major minor patch << V
${last#v}
V
patch=${patch%%[!0-9]*}
case $bump in
    major) echo "$((major + 1)).0.0" ;;
    minor) echo "$major.$((minor + 1)).0" ;;
    patch) echo "$major.$minor.$((patch + 1))" ;;
esac
