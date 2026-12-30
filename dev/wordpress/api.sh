#!/bin/sh
# Opens or closes the test blog's REST API without seeding again, then
# checks the blog from outside.
#
#   ./api.sh on | off
set -eu
cd "$(dirname "$0")"
case "${1:-}" in
    on) NO_REST=0 ;;
    off) NO_REST=1 ;;
    *) echo "usage: ./api.sh on | off" >&2; exit 1 ;;
esac
export NO_REST BLOG_PORT="${BLOG_PORT:-8080}"
docker compose up -d --wait wordpress
./check.sh
