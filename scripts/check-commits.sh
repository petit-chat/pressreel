#!/bin/sh
# CI: checks every commit in a range (for example origin/main..HEAD) with
# check-commit-msg.sh, and lists all the bad ones before failing.
#
#   check-commits.sh RANGE
set -eu
dir=$(dirname "$0")
# An assignment, so a bad range fails here (set -e) instead of checking nothing.
revs=$(git rev-list --no-merges "$1")
bad=0
for c in $revs; do
    if ! "$dir/check-commit-msg.sh" -m "$(git log -1 --format=%B "$c")" 2> /dev/null; then
        echo "Not a Conventional Commit: $(git log -1 --format='%h %s' "$c")" >&2
        bad=1
    fi
done
[ $bad = 0 ] && echo "Every commit in $1 is a Conventional Commit."
exit $bad
