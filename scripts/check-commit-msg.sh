#!/bin/sh
# Checks that a commit message follows Conventional Commits
# (https://www.conventionalcommits.org): "type(scope)!: subject".
# One rule, used twice: by .githooks/commit-msg and by CI.
#
#   check-commit-msg.sh FILE        the message in FILE (the hook's way)
#   check-commit-msg.sh -m "TEXT"   the message given directly (CI)
set -eu

if [ "${1:-}" = "-m" ]; then
    msg=$2
else
    msg=$(cat "$1")
fi
# The subject is the first line that is neither a git comment nor blank
# (git drops leading blank lines).
subject=$(printf '%s\n' "$msg" | grep -v -e '^#' -e '^[[:space:]]*$' | sed -n '1p' || true)

types='feat|fix|docs|test|refactor|perf|build|ci|chore|style|revert'
# git's own messages, and fixup!/squash! commits that a rebase folds away.
case $subject in
    "Merge "* | "Revert \""* | "fixup! "* | "squash! "* | "amend! "*) exit 0 ;;
esac

if ! printf '%s\n' "$subject" | grep -Eq "^($types)(\([a-z0-9._/-]+\))?!?: [^ ].*$"; then
    cat >&2 <<EOF
Not a Conventional Commit: "$subject"

Write it as  type(optional scope): what changed
  types: $(printf %s "$types" | sed "s/|/, /g")
  breaking change: add ! after the type, or a "BREAKING CHANGE:" footer
Examples:
  feat(scan): read the REST API media endpoint
  fix: stop paging when a page repeats
EOF
    exit 1
fi
if [ ${#subject} -gt 100 ]; then
    echo "The subject is ${#subject} characters long; keep it to 100 or fewer." >&2
    exit 1
fi
