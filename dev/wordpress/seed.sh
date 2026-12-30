#!/bin/sh
# Installs the local test blog and creates its 30 posts, then writes
# expected.json (the right answer for each post) from the REAL file names.
# Safe to run twice: every run deletes all posts and uploads and starts over.
#
#   ./seed.sh                  everything (run this on your computer)
#   NO_REST=1 ./seed.sh        the same, with the REST API closed to visitors
#   BLOG_PORT=8081 ./seed.sh   on another port (default 8080)
#   seed.sh --media            inside the ffmpeg container: make images/videos
#   seed.sh --wp               inside the wp-cli container: create posts,
#                              print expected entries as JSON on stdout
set -eu

# The posts, oldest first. 10 per month, so the feed has pages 1, 2 and 3.
# library = where the video file comes from, i.e. which sources can find it:
#   attached   uploaded to the media library for this post (the usual case):
#              the REST API media endpoint lists it, and the guesses find it
#   loose      in the media library but attached to no post, uploaded later
#              (this month's folder): only the media endpoint finds it
#   none       copied into uploads by hand (FTP): only the guesses find it
# kind = what the finder must deal with:
#   mp4        tier 1: slug-1024x576.jpg -> slug.mp4
#   webm mov MP4   tier 2: other extension
#   scaled     tier 2: the page shows slug-scaled.jpg (WordPress makes it from a 3000 px image)
#   cover      tier 2: image slug-mp4-image.jpg -> slug.mp4
#   withres    tier 2: the video keeps the resolution: slug-1024x576.mp4
#   nextmonth  tier 3: the video is in the next month's folder
#   poster     tier 3: image slug-poster.jpg -> slug.mp4
#   none       no video at all
posts() {
    cat <<'EOF'
post-01|mp4|2026-10-02 09:00:00|attached
post-02|webm|2026-10-04 09:00:00|attached
post-03|mp4|2026-10-07 09:00:00|attached
post-04|none|2026-10-09 09:00:00|attached
post-05|mp4|2026-10-12 09:00:00|none
post-06|nextmonth|2026-10-15 09:00:00|none
post-07|mp4|2026-10-18 09:00:00|attached
post-08|cover|2026-10-21 09:00:00|attached
post-09|mp4|2026-10-24 09:00:00|attached
post-10|mp4|2026-10-27 09:00:00|attached
post-11|mov|2026-11-02 09:00:00|attached
post-12|mp4|2026-11-04 09:00:00|attached
post-13|none|2026-11-07 09:00:00|attached
post-14|mp4|2026-11-09 09:00:00|none
post-15|scaled|2026-11-12 09:00:00|attached
post-16|mp4|2026-11-15 09:00:00|attached
post-17|poster|2026-11-18 09:00:00|attached
post-18|mp4|2026-11-21 09:00:00|attached
post-19|mp4|2026-11-24 09:00:00|attached
post-20|MP4|2026-11-27 09:00:00|attached
post-21|mp4|2026-12-02 09:00:00|loose
post-22|none|2026-12-04 09:00:00|attached
post-23|mp4|2026-12-07 09:00:00|attached
post-24|withres|2026-12-09 09:00:00|attached
post-25|mp4|2026-12-12 09:00:00|attached
post-26|mp4|2026-12-15 09:00:00|attached
post-27|none|2026-12-18 09:00:00|attached
post-28|mp4|2026-12-21 09:00:00|attached
post-29|mp4|2026-12-23 09:00:00|attached
post-30|mp4|2026-12-25 09:00:00|attached
EOF
}

# File names for a post, from its kind. Sets: img, vid (empty = no video),
# tier, and big=1 when the image must exceed WordPress's 2560 px threshold.
names() {
    slug=$1 kind=$2
    img="$slug.jpg" vid="$slug.mp4" tier=1 big=0
    case $kind in
        mp4) ;;
        webm | mov | MP4) vid="$slug.$kind" tier=2 ;;
        scaled) tier=2 big=1 ;;
        cover) img="$slug-mp4-image.jpg" tier=2 ;;
        withres) vid="$slug-1024x576.mp4" tier=2 ;;
        nextmonth) tier=3 ;;
        poster) img="$slug-poster.jpg" tier=3 ;;
        none) vid="" tier="" ;;
        *) echo "unknown kind: $kind" >&2; exit 1 ;;
    esac
}

# --- inside the ffmpeg container -------------------------------------------
make_media() {
    out=/seed/.media
    rm -rf "$out"
    mkdir -p "$out"
    posts | while IFS='|' read -r slug kind _ _; do
        names "$slug" "$kind"
        # A different colour per post: identical files would look like one
        # video posted twice, which pressreel deduplicates.
        hue=$(printf %s "$slug" | cksum | cut -d' ' -f1)
        hue=$((hue % 360))
        size=1600x900
        [ $big = 1 ] && size=3000x1688
        ffmpeg -nostdin -loglevel error -y -f lavfi -i "testsrc2=size=$size,hue=h=$hue" \
            -frames:v 1 -q:v 4 "$out/$img"
        if [ -n "$vid" ]; then
            case $vid in
                *.webm) codec="-f webm -c:v libvpx-vp9 -b:v 300k" ;;
                *.mov) codec="-f mov -c:v libx264 -pix_fmt yuv420p" ;;
                *) codec="-f mp4 -c:v libx264 -pix_fmt yuv420p -movflags +faststart" ;;
            esac
            # shellcheck disable=SC2086 # $codec is a list of arguments
            ffmpeg -nostdin -loglevel error -y -f lavfi \
                -i "testsrc2=size=640x360:rate=25:duration=3,hue=h=$hue" $codec "$out/$vid"
        fi
        echo "media: $slug" >&2
    done
}

# --- inside the wp-cli container -------------------------------------------
setup_wp() {
    # The WordPress container writes wp-config.php on its first start.
    until [ -f wp-config.php ]; do sleep 1; done
    wp core is-installed 2>/dev/null || wp core install --quiet --skip-email \
        --url="$WP_URL" --title="pressreel test blog" \
        --admin_user=admin --admin_password=admin --admin_email=admin@example.invalid
    # The port may have changed since the install.
    wp option update home "$WP_URL" --quiet
    wp option update siteurl "$WP_URL" --quiet
    wp option update timezone_string UTC --quiet
    wp option update posts_per_page 10 --quiet
    wp option update posts_per_rss 10 --quiet
    wp option update rss_use_excerpt 0 --quiet # full content in the feed
    wp option update uploads_use_yearmonth_folders 1 --quiet
    wp rewrite structure '/%year%/%monthnum%/%postname%/' --quiet
    # Start over: every post, page and attachment, and every uploaded file.
    ids=$(wp post list --post_type=post,page,attachment --post_status=any --format=ids)
    # shellcheck disable=SC2086 # one argument per id
    [ -n "$ids" ] && wp post delete $ids --force --quiet
    rm -rf wp-content/uploads/20*
}

# Creates one post and prints its expected.json entry.
create_post() {
    slug=$1 kind=$2 date=$3 library=$4
    # The media library would change these names (it cannot file a video in
    # another month, lowercases ".MP4", and adds "-1" to a name that looks
    # like an image size), so they are copied by hand, as by FTP.
    case $kind in nextmonth | MP4 | withres) library=none ;; esac
    names "$slug" "$kind"
    id=$(wp post create --porcelain --post_status=publish --post_title="Post $slug" \
        --post_name="$slug" --post_date="$date")
    # Attached to the post, so WordPress files it in the post's month and
    # creates its real size variants. Not a featured image: the theme would
    # then show every size, and the post must show only one.
    att=$(wp media import "/seed/.media/$img" --post_id="$id" --porcelain)
    size=large # 1024x576
    [ "$kind" = scaled ] && size=full # the -scaled.jpg itself
    # One PHP call for three facts, to keep the run short.
    set -- $(wp eval "echo wp_get_attachment_image_url($att, '$size'), ' ',
        get_post_meta($att, '_wp_attached_file', true), ' ', get_permalink($id);")
    img_url=$1 file=$2 permalink=$3
    wp post update "$id" --quiet \
        --post_content="<p>Test post $slug.</p><img src=\"$img_url\" alt=\"Post $slug\">"
    folder=$(dirname "$file")
    # Paths, not addresses: the answers do not depend on the port.
    permalink=${permalink#"$WP_URL"} img_url=${img_url#"$WP_URL"}
    if [ "$kind" = nextmonth ]; then
        y=${folder%/*} m=${folder#*/}
        m=$((${m#0} + 1))
        [ $m = 13 ] && { y=$((y + 1)); m=1; }
        folder=$(printf '%s/%02d' "$y" "$m")
    fi
    if [ -n "$vid" ]; then
        case $library in
            attached)
                v=$(wp media import "/seed/.media/$vid" --post_id="$id" --porcelain)
                path=$(wp post meta get "$v" _wp_attached_file)
                found='"api-media", "guess"' ;;
            loose)
                # Uploaded later under another name: no guess can reach it.
                late="/tmp/$slug-final.${vid##*.}"
                cp "/seed/.media/$vid" "$late"
                v=$(wp media import "$late" --porcelain)
                rm -f "$late"
                path=$(wp post meta get "$v" _wp_attached_file)
                found='"api-media"' ;;
            none)
                mkdir -p "wp-content/uploads/$folder"
                cp "/seed/.media/$vid" "wp-content/uploads/$folder/$vid"
                path="$folder/$vid"
                found='"guess"' ;;
        esac
        printf '{"post_url": "%s", "image": "%s", "video": "%s", "tier": %s, "library": "%s", "found_by": [%s]}\n' \
            "$permalink" "$img_url" "$path" "$tier" "$library" "$found"
    else
        printf '{"post_url": "%s", "image": "%s", "video": "none"}\n' "$permalink" "$img_url"
    fi
    echo "post: $slug ($kind) -> $img_url" >&2
}

seed_wp() {
    setup_wp
    posts | while IFS='|' read -r slug kind date library; do
        create_post "$slug" "$kind" "$date" "$library" </dev/null
    done \
        > /tmp/entries
    # Created oldest first; listed newest first, like the feed.
    echo "["
    tac /tmp/entries | sed '$!s/$/,/'
    echo "]"
}

# --- on your computer -------------------------------------------------------
case "${1:-}" in
    --media) make_media; exit ;;
    --wp) seed_wp; exit ;;
esac

cd "$(dirname "$0")"
export HOST_UID="$(id -u)" HOST_GID="$(id -g)"
export BLOG_PORT="${BLOG_PORT:-8080}" NO_REST="${NO_REST:-0}"
blog="http://localhost:$BLOG_PORT"
docker compose up -d --wait db wordpress
docker compose run --rm -T ffmpeg /seed/seed.sh --media
# Written to a temporary file first, so a failed run keeps the old answers.
docker compose run --rm -T -e WP_URL="$blog" cli sh /seed/seed.sh --wp > expected.json.tmp
mv expected.json.tmp expected.json

# Check the result from outside, as pressreel will see it.
./check.sh
