#!/bin/sh
# Checks the test blog from outside, as pressreel sees it: the API is open
# or closed as asked (NO_REST), the feed has 3 pages, and every image and
# video of expected.json is there. The media endpoint must list exactly the
# videos expected.json says it finds. After `api.sh off`, run it with
# NO_REST=1 (api.sh does).
set -eu
cd "$(dirname "$0")"
blog="http://localhost:${BLOG_PORT:-8080}"
fail=0
check() { # check URL EXPECTED_STATUS
    got=$(curl -s -o /dev/null -w '%{http_code}' "$1")
    if [ "$got" != "$2" ]; then echo "FAIL: $1 gave $got, expected $2"; fail=1; fi
}
if [ "${NO_REST:-0}" = 1 ]; then api=401; else api=200; fi
check "$blog/wp-json/" $api
check "$blog/?rest_route=/" $api
check "$blog/wp-json/wp/v2/media?media_type=video&per_page=100" $api
check "$blog/feed/?paged=3" 200
check "$blog/feed/?paged=4" 404
for u in $(grep -o '"image": "[^"]*"' expected.json | cut -d'"' -f4); do check "$blog$u" 200; done
for v in $(grep -o '"video": "[0-9][^"]*"' expected.json | cut -d'"' -f4); do
    check "$blog/wp-content/uploads/$v" 200
done
if [ $api = 200 ]; then
    listed=$(curl -s "$blog/wp-json/wp/v2/media?media_type=video&per_page=100" | grep -o '"source_url"' | wc -l | tr -d ' ')
    want=$(grep -c '"api-media"' expected.json)
    [ "$listed" = "$want" ] || { echo "FAIL: the media endpoint lists $listed videos, expected $want"; fail=1; }
fi
[ $fail = 0 ] || exit 1
mode=open; [ $api = 401 ] && mode=closed
echo "Test blog ready at $blog: $(grep -c post_url expected.json) posts, REST API $mode, answers in expected.json."
