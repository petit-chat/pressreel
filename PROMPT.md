# Build `pressreel`: find the videos hidden behind images on WordPress blogs, then review them

You are building a new open-source Rust project from scratch. Work phase by phase (see "Phases"). Stop at the end of each phase, show me the result of its acceptance checks, and wait for my go-ahead.

**Priorities, in this order:** correct, simple, fast, small. When two designs work, take the one with less code and fewer dependencies. Anyone should be able to install it in a minute and understand it from the README.

## The idea

WordPress blogs often show only a picture of a video: the video file sits in the same uploads folder under almost the same name, and is linked nowhere. `pressreel` finds those videos and lets you go through them quickly.

It is **two small steps that talk through plain files**. Each step is a command you can run alone; a small daemon can chain them on a schedule.

    scan      blog  ->  inbox/<batch>.jsonl          the new videos only
    review    batch ->  done/<batch>.decisions.jsonl + done/<batch>.kept.txt

    pressreel start   runs scan on each blog's schedule, serves the review page,
                      and runs your own commands after each step (notify, download…)

- **Only new things reach you.** A scan writes only videos it has never written before. Reviewing a batch to the end moves it to `done/`.
- **Each piece is useful alone.** The scanner's JSONL works with any tool. The review page also opens a plain list of video addresses from your disk, with no server.
- **Downloads are someone else's job.** `kept.txt` is one address per line: `aria2c -i kept.txt`, `wget -i kept.txt`, or an `on_kept` command does it.
- **Automating the whole chain is optional:** `on_batch` and `on_kept` commands.
- **No AI step, `doctor`, cron, `--new-only`, Homebrew, Docker image or GitHub Pages copy** (removed after Phase 5 to keep pressreel small).

## Architecture (decided; challenge it only with a concrete reason)

One crate, one binary, one small SQLite file for state, one static HTML page. No async runtime, no web framework, no JavaScript build step.

    src/main.rs       commands, hand-written argument parsing, terminal output
    src/config.rs     config.toml, paths (PRESSREEL_HOME), appending blocks without touching comments
    src/state.rs      SQLite: what was seen, locks, learned rules, schedule bookkeeping
    src/source.rs     post listing: WordPress REST API, RSS feed, fallback between them
    src/finder.rs     image URL -> video URL (pure functions + one-request verification)
    src/batch.rs      the JSONL formats (read, write, validate), atomic file writes
    src/schedule.rs   every / manual, catch-up (pure)
    src/http.rs       the one outgoing client: limits, robots.txt, 429, private-address guard
    src/server.rs     small hand-written HTTP server on 127.0.0.1 for the review page
    src/review.rs     the review endpoints
    src/hooks.rs      on_batch / on_kept commands
    review/index.html the review page: HTML and CSS, embedded with its scripts by include_str!
    review/app.js     the page's DOM and its two modes (a file of its own, so the page's policy allows only its own scripts)
    review/logic.js   the page's pure logic (queue, undo, export), tested with `node --test`

**Threads, not async.** A scheduler thread, a few network workers, the server. **Kill-safe:** every file is written to a temporary name and renamed; every state change is one SQLite transaction. Killing the process at any moment loses nothing and duplicates nothing.

### Allowed dependencies

| Crate | Why |
|---|---|
| `ureq` (`rustls-no-provider` + `rustls-webpki-roots`) | blocking HTTP, no async runtime |
| `rustls` (`ring` only) | TLS without CMake or a C toolchain on any target |
| `rusqlite` (bundled) | state, no system library |
| `quick-xml` | RSS and sitemaps |
| `url` | safe URL parsing |
| `serde` + `serde_json` + `toml` | JSONL, the REST API, config |
| `sha2` | stable video ids |

Default features off; only what is used. Anything else needs my approval with the reason and the size it adds. Write small things by hand: argument parsing, base64, terminal colours, the HTML attribute scanner. Check each crate is maintained and use its current version.

The review page uses no library and no build: plain HTML, modern CSS (nesting, `:has`, custom properties) and an ES module. It must work from `pressreel review` and opened as a file.

### Performance targets (measure and report; say so if one is missed)

| `pressreel` | Target |
|---|---|
| Binary size | 6 MB or less |
| Start-up of `pressreel status` | 50 ms or less |
| Memory while `start` waits | 20 MB or less |
| CPU while waiting | about 0%: sleep until the next due time |
| Review page | one file, under 30 KB, no request but its data and the videos |

Release profile: `lto = "fat"`, `codegen-units = 1`, `strip = true`, `panic = "abort"`, `opt-level = "z"` (smallest; the network, not the CPU, sets the speed).

## Commands

    pressreel add <blog-url> [--when "every 15m" | "every 1d" | manual]
                             [--source auto | api | rss] [--allow-private] [--exclude "a,b"]
    pressreel scan [blog]    [--full | --missed] [--source …] [--last N] [--stdout] [--deep] [--allow-private]
                             scan now; --stdout prints the batch, stores nothing
    pressreel review [batch.jsonl] [--port N]   the review page on 127.0.0.1 (the inbox, or one file)
    pressreel start [--port N]   the daemon: schedules, review page, hooks
    pressreel remove <blog>          take it out of config.toml and forget it; batches untouched
    pressreel reset [blog] [--all]   forget what was seen (--all: the videos found too); batches untouched
    pressreel status [blog] [--missed]   blogs, schedules, inbox, last runs, errors, in plain language;
                             --missed: the posts without a video and why
    pressreel probe <url>    [--last N] [--deep] [--allow-private]   every guess tried and why
    pressreel help | version

An empty config works. Every message says what happened and what to do next. Exit codes: 0 = done, 1 = error, 2 = done but something waits (network trouble, retried later).

### Files

`~/.pressreel/` (override with `PRESSREEL_HOME`), readable only by the user on macOS and Linux:

    config.toml
    state.db                       what was seen; never needed to read the batches
    inbox/<time>-<host>.jsonl      one batch per scan that found something
    done/<batch>.decisions.jsonl   what was decided, and when
    done/<batch>.kept.txt          one video address per line

```toml
# pressreel settings. Commands add blocks here without touching your comments.

[[blog]]
url = "https://example.com"
when = "every 15m"         # or "every 2h", "every 1d", or "manual"
source = "auto"            # auto: REST API, then RSS if the API is closed | api | rss
# allow_private = false    # only for a test blog on this computer or your network
# deep = false             # also try the weak guesses (tier 3): many more requests
# exclude = ["sponsored"]   # skip posts in these categories or tags (names or slugs)

# Optional: run a command after each step. {file} is the batch or kept.txt.
# [hooks]
# on_batch = "curl -s -d @{file} https://ntfy.sh/my-topic"
# on_kept  = "aria2c -d ~/Movies/pressreel -i {file}"
```

## The batch format (the contract between the steps; document it in the README)

One JSON object per line, UTF-8, `\n`.

```json
{"id":"3f2a9c1e0b7d4a55","video_url":"https://example.com/wp-content/uploads/2026/12/clip.mp4",
 "post_url":"https://example.com/clip/","post_title":"Clip","published":"2026-12-02T09:00:00Z",
 "image_url":"https://example.com/wp-content/uploads/2026/12/clip-1024x576.jpg",
 "format":"mp4","size":2500000,"found_by":{"source":"guess","rule":"base","tier":1}}
```

- `id`: first 16 hex digits of the SHA-256 of `video_url`. The same video in two posts is one line.
- Decisions: `{"id":"…","video_url":"…","decision":"keep|reject","at":"2026-12-29T10:00:00Z"}`.
- The review page also accepts a plain text file, one video address per line (petit-tri's format).
- Validate on read: a bad line is reported with its line number and skipped, never fatal.

## Scanning

**Every public source a blog offers is used** (decided: all endpoints). `source = "auto"` (default): the WordPress REST API first, the RSS feed if the API is closed (401, 403, 404, `rest_disabled`, not JSON, a firewall page such as Cloudflare's challenge, or post lists that are empty or unreadable while the feed has posts; never get around a firewall), remembered per blog and retried weekly. `api` or `rss` forces one, also with `--source`. Only public, unauthenticated endpoints: never a token, a login, a nonce or `context=edit`.

- **REST API**, through `/wp-json/` or `/?rest_route=` when pretty permalinks are off. Read the index (`/wp-json/`) once to know which routes exist, and `per_page=100`, `X-WP-TotalPages` to page through each:
  1. `/wp/v2/media?media_type=video`: the uploaded videos themselves, with `source_url`, `mime_type`, size and the post they belong to (`post`). No guess needed; found by `api-media`.
  2. `/wp/v2/media?mime_type=` for video types the site labels oddly, and `/wp/v2/media?media_type=image`: images that belong to no post are guessed from too.
  3. `/wp/v2/posts`, `/wp/v2/pages`, and every public custom post type listed by `/wp/v2/types` (`rest_base`, `viewable`): `content.rendered` scanned like a page (images, `<video>`, `<source>`, links, embeds), plus `featured_media`.
  4. A post's own attachments: `/wp/v2/media?parent=<id>`, when the post shows an image but no video was found.
- **RSS**: auto-detect the feed from a home page; ETag / If-Modified-Since; `<enclosure>` and `media:content` taken as videos directly; history by `?paged=2, 3…` until 404, empty or repeated; read the post page when an item has no image.
- **Sitemaps**, with either source: `/wp-sitemap.xml`, `/sitemap_index.xml`, `/sitemap.xml`, including image and video sitemaps (`image:loc`, `video:content_loc`) and attachment sitemaps when the site has them.
- **Hidden addresses:** any address ending in a video extension anywhere in a post's content or page (players' scripts, page builders' JSON, `https:\/\/` escapes) and in every field of its API answer (custom fields, ACF, plugins' data). Streams (`.m3u8`, `.mpd`) count, with the format `hls` or `dash`.
- **Folder listings,** when the server shows its own "Index of" page: the first scan follows the uploads folder and its sub-folders, later scans the current month and the folders of new posts; a server that shows none is asked again weekly. Only published listings are read.
- Not taken: videos hosted by YouTube, Vimeo and the like (not files of the blog; their terms forbid downloading).
- Each video records how it was found (`found_by.source`: `api-media`, `api-content`, `rss`, `sitemap`, `listing`, `guess`), so `probe` and `status` show which sources work on a blog. A video found two ways is one line.
- Unique key per post: (blog, API id or GUID, else permalink). New posts first; then the history, saving progress after each page. After downtime, if every post on page 1 is new, keep going until a known one appears.
- Posts with no video yet are retried after 1 h and 24 h, then closed.
- `exclude`: posts in these categories or tags (API `wp:term`, RSS `<category>`; names or slugs, case ignored) are saved closed, never guessed from.

**Finding the video** (carried over unchanged from vidsift, with its tests): collect image URLs (`src`, `srcset`, `data-src`, `data-lazy-src`, `data-orig-file`, `og:image`, `poster`, links, the API's featured media), resolve, decode entities, drop queries, unwrap `i0.wp.com` proxies, group sizes. Guess in tiers, stopping at the first that finds a video:

1. Name without `-WxH`, in `.mp4`; double extensions stripped first (`a.jpg.webp`).
2. `webm`, `mov`, `m4v`, `ogv`, `MP4`, `MOV`; the name with its resolution; without `-scaled`, `-rotated`, `-e<digits>`; covers (`name-mp4-image.jpg`).
   Named after the post (from petit-filou): `uploads/<year>/<month>/<slug>.mp4`, when no picture led to a video.
3. Only with `deep`: without `-thumb`, `-thumbnail`, `-poster`, `-cover`, `-preview`, `-image`; `-1`/`-2`; `-`/`_`; lowercase; previous and next month; `-1080p`, `-720p`, `-1920x1080`, `-1280x720`; `avi`, `mkv`, `3gp`, `flv`, `wmv`, `mpeg`; the post's name in the other extensions and neighbour months.

Verify with one `GET` and `Range: bytes=0-63`: type, size and magic bytes in one request, never more than 64 bytes read. One random missing file per host first, to spot sites that answer 200 for everything. Learn per blog: skip tier 2 once `base` found 20 and tier 2 found none in 30 tries, then sample 1 in 20.

**Being a good citizen.** robots.txt, 429 and Retry-After are respected. 4 connections and 5 requests per second per host by default. Every published source is used (decided: find every video); never bypass a login, token, signed URL or firewall challenge. Private and loopback addresses are refused, including after redirects, except the exact host:port of a blog with `allow_private`. A blog is never scanned twice at once, even by two processes: an exclusive file lock per blog, which the system releases however the process ends, so a killed scan never blocks the next one.

## The review page

One file, `review/index.html`, three ways to open it:

- `pressreel review` / `start`: on 127.0.0.1, the inbox's batches, newest first; decisions are saved as you go.
- The file itself: open a `.jsonl` or `.txt` from your disk; progress is kept in the browser (`localStorage`, per file); export decisions and `kept.txt` at any time.

Behaviour:

- One video at a time, autoplay, muted, looping, 2× speed, from its original address; if the browser cannot play it, through the local server (range requests) when there is one. The next video is preloaded.
- → keep, ← reject, ↓ later (to the end of the queue), space pause, Z undo; buttons and swipe too. A counter shows what is left.
- No account, no tracking, no request to anyone but the blog (videos) and, when local, pressreel.
- Accessible: real buttons, visible focus, labels, works without a mouse and without colours.

**Local server** (`src/server.rs`, carried over): 127.0.0.1 only; Host checked on every request and Origin on every POST; GET and POST only; 16 KB of headers, 64 KB of body, timeouts, 32 connections; Range support; files only by id, never a path from the URL. Endpoints, all under a secret `/<token>/` (`review-token`): `GET /`, `GET /api/batches`, `GET /api/batches/<name>`, `POST /api/decisions`, `GET /video/<batch>/<id>`.

## The daemon

`pressreel start`: one loop, `when` per blog (`every 15m` with a fixed per-blog spread, or `manual`); each due blog is scanned in its own thread (per-host limits shared). After sleep, one catch-up scan, not one per missed run. Each run: scan → write the batch → `on_batch`. Each finished review batch → `on_kept`. Hooks run without blocking the scheduler; their failure is logged and shown in `status`, and never affects a scan. The system's cron or launchd can run `pressreel scan` instead; nothing needs to stay open.

## Local test blog (Docker, carried over)

`dev/wordpress/`: WordPress, MariaDB and wp-cli pinned, 127.0.0.1:8080 only, 30 posts over 3 months with known answers in `expected.json` (18 tier 1, 6 tier 2, 2 tier 3, 4 without video), placeholder media made by ffmpeg in a container. The REST API is **on** by default; `no-rest.php` (enabled with `NO_REST=1`) blocks it to test the RSS fallback. `expected.json` says, per video, which sources must find it (`found_by`): most videos are in the media library for their post, one is in it under another name with no post (only the media endpoint finds it), and five are copied by hand as by FTP (only the guesses find them). `cargo test` never needs Docker; Docker tests are `#[ignore]`.

## Open source

- Licence: MIT (`LICENSE` at the root, SPDX `MIT` in `Cargo.toml`). A `README.md` for non-developers (install, first scan, review, automate), `CONTRIBUTING.md`, the batch format, and a short **responsible use** section: your own content or content you may download; robots.txt and rate limits are respected and cannot be turned off.
- Nothing personal in the repository: no real blog address, no label, no video. Tests use mocks on 127.0.0.1 and the Docker blog. CI checks for committed media files.
- **Conventional Commits** for every commit (`feat:`, `fix:`, `docs:`, `test:`, `refactor:`, `perf:`, `build:`, `ci:`, `chore:`, `style:`, `revert:`, with `!` or `BREAKING CHANGE:` for breaking changes). A `commit-msg` hook in `.githooks/` (enabled with `git config core.hooksPath .githooks`) and a CI job reject anything else. Release notes are grouped from them.

## Shipping

Targets: macOS arm64 and x64, Linux x64 and arm64 (static musl), Windows x64. One file each, no runtime dependency. CI: fmt, clippy `-D warnings`, tests on every target, `node --test` for the page, the size limit, the commit check; each push to main that has a feat, fix or perf commit releases (semantic release) archives with checksums and the install scripts. Never claim a target that has not run at least once.

## Phases

**Phase 0: the repository.** Cargo project, CI (all of the above but releases), `.githooks/commit-msg`, licence, README skeleton, `CLAUDE.md`, the Docker blog with the API on and off.
*Accept when:* CI is green on every target, a non-conventional commit is rejected locally and in CI, and the Docker blog answers in both modes.

**Phase 1: scan.** `source.rs` (API, RSS, fallback), `finder.rs`, `state.rs`, `batch.rs`, `add`, `scan`, `probe`, `status`.
*Accept when:* the finder's test table passes; `scan --stdout --allow-private` on the Docker blog matches `expected.json` with the API on (every video: the media endpoint, then the guesses for the rest; tier 3 with `--deep`) and with it off (RSS and the guesses: every video but the `loose` one); a second scan writes nothing; killing a scan during the history loses and duplicates nothing (mock server); and I confirm the result on 20 posts of my real blog.

**Phase 2: review.** `review/index.html` and `logic.js` in file mode first, then `pressreel review` with the endpoints.
*Accept when:* I review 20 videos with the keyboard in both modes, Z undoes, a reload keeps my progress, `kept.txt` and the decisions are right, and `node --test` and the server tests pass.

**Phase 3: the daemon.** `schedule.rs`, `start`, `hooks.rs`.
*Accept when:* every / manual work, blogs are scanned in parallel, two triggers never overlap, a failing hook changes nothing, a killed `start` loses nothing, and `on_kept` with `aria2c` downloads what I kept.

**Phase 4: the AI step.** Built, then removed: too heavy for what it gave.

**Phase 5: shipping.** Releases, install script, README finished.
*Accept when:* the binary runs on a clean machine of each system available to us.

## Working rules

- Before Phase 0, write a one-page plan and list your open questions.
- Keep `CLAUDE.md` short: commands, layout, decisions.
- Before each phase ends: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`, `node --test review/logic.test.mjs`. Report binary size and crate count.
- **KISS:** the simplest thing that meets the requirement. No trait with one implementation, no layer "for later".
- **DRY for rules, not lookalikes:** one scan function, one HTTP client, one batch writer.
- **YAGNI:** nothing that is not in this document. Suggest features; do not build them.
- Decisions in pure functions, I/O at the edges. Tests never touch the internet: mocks on 127.0.0.1 port 0, no fixed sleeps.
- No `unwrap` or `expect` outside tests unless a comment proves it cannot fail.
- Comment the why: I must be able to present this project.
- Commit only when I ask, with a Conventional Commit message.
