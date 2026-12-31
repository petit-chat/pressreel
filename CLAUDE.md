# pressreel

Rust CLI that finds the videos hidden behind images on WordPress blogs (REST API, RSS fallback, every public endpoint), writes new ones as JSONL batches, and a one-file review page to keep or reject them. Full spec: `PROMPT.md`. Plan: `PLAN.md`. Work phase by phase; stop at each phase's acceptance checks.

## Commands

    cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test && node --test review/logic.test.mjs
    cargo build --release                       # size limit: 6 MB (2,506,896 bytes, macOS arm64)
    BLOG_PORT=8081 cargo test --release -- --ignored   # Docker blog vs expected.json, API on and off
    PRESSREEL_HOME=/tmp/pr pressreel review [batch.jsonl]   # the page on http://127.0.0.1:7878/<token>/
    pressreel scan <url> --stdout --allow-private [--deep] [--last N]   # try a blog, store nothing
    dev/wordpress/seed.sh                       # Docker test blog, http://localhost:8080 (BLOG_PORT, NO_REST=1)
    dev/wordpress/api.sh on | off               # open or close its REST API, then check it
    scripts/check-commit-msg.sh -m "feat: x"    # the Conventional Commits rule (hook and CI)

## Layout

    src/main.rs        commands (add, remove, scan, status, reset, probe, review, start), hand-written args, exit codes 0/1/2; start's loop (one thread per due blog)
    src/schedule.rs    when: every / manual; next due with a fixed per-blog spread, one catch-up (pure)
    src/hooks.rs       on_batch / on_kept in a thread: {file} quoted, stderr and result to hooks.log
    src/source.rs      REST API (index, media, posts, pages, custom types, attachments), RSS, sitemaps; pure parsers
    src/scan.rs        the one scan: source choice and fallback, listings (new, then history per page), posts, retries, folder listings, batch, file lock
    src/finder.rs      collect image URLs, guess tiers, learned order and tier-2 rule, sniff, 64-byte range GET (from vidsift)
    src/http.rs        the one HTTP client: per-host limits, robots.txt, 429/Retry-After, private-address guard (from vidsift)
    src/state.rs       state.db: blogs, listings' progress, posts, media seen, videos, batches, learned rules
    src/batch.rs       the JSONL line, id (sha256), read (bad lines skipped), atomic write, UTC dates
    src/config.rs      ~/.pressreel paths (PRESSREEL_HOME), config.toml, appending blocks
    src/probe.rs       probe: every guess and why, nothing stored
    src/server.rs      hand-written HTTP/1.1 server: 127.0.0.1, Host/Origin, limits, timeouts (from vidsift; ranges pass through to the blog)
    src/review.rs      review endpoints under /<token>/ (review-token, 0600): page, batches by name, decisions as you go (done/), video pass-through by id
    review/            the page: index.html (HTML+CSS), app.js (DOM, both modes), logic.js (pure, classic script), logic.test.mjs
    src/mock.rs        test-only blog server (127.0.0.1:0), also used by tests/acceptance.rs
    tests/             binary tests: kill during history, --stdout stores nothing, exit 2; start: no overlap, killed, failing hook; Docker tests (ignored)
    scripts/           check-commit-msg.sh (one message), check-commits.sh (a range, for CI), next-version.sh and set-version.sh (semantic release), release-notes.sh, install.sh, install.ps1 (the repository name replaced at release, for forks)
    .github/workflows/ ci.yml (also called by release.yml; actions pinned by SHA, cargo --locked, RustSec audit), release.yml (each push to main: next version from the commits, then release, install on Linux/macOS/Windows; main only, re-runnable), dependabot.yml (7-day cooldown); CI runs on pull requests
    .githooks/         commit-msg hook: git config core.hooksPath .githooks
    dev/wordpress/     Docker blog: compose.yml, seed.sh, api.sh, check.sh, no-rest.php, expected.json

## Decisions

- One crate, one binary, one small SQLite file for state, one static review page. Threads and channels, no async. Allowed crates only (PROMPT.md).
- Scan order (API): media videos, media `application` (odd labels), posts, pages, custom types, orphan images, then sitemaps once. A post the library already covers is never guessed. RSS: the feed, then sitemaps once.
- History: each page saved in one transaction with its posts; a batch is named in state.db before its file is written (rewritten after a crash). One scan per blog via an OS file lock (`File::try_lock`), freed even on SIGKILL.
- Library videos are trusted (no 64-byte check): the blog itself lists them.
- Find every video by every published means: API (all fields swept for video addresses), RSS, sitemaps, servers' own "Index of" listings, guesses. Never a login, token, signed URL or firewall bypass; never YouTube/Vimeo.
- An API whose index answers but whose post list is a firewall page, nothing, or empty while the feed has posts is treated as closed (Cloudflare); `source::usable_api` decides for scan and probe alike.
- Conventional Commits on every commit; commit only when asked. Licence MIT.
- Semantic release: versions come from the commits (breaking major, feat minor, fix/perf patch); no release for docs/test/ci only. Releases publish the binaries CI built and tested with that version (no rebuild); the install scripts check SHA256SUMS and need no sudo/admin. The repository is github.com/petit-chat/pressreel (public).
- The test blog's videos: in the media library for their post (`attached`), in it under another name and no post (`loose`), or copied by hand (`none`). `expected.json` says which sources must find each one (`found_by`). The library renames `.MP4`, `-1024x576` names and other months, so those are copied by hand.
- Nothing personal in git: no real blog address, video or database. CI rejects media files.
- No AI step and no `doctor` (removed): every command checks what it needs and says how to fix it; install is checked by `version` and `status`.
- Requests: rescans trust a usable API (and its post types) for 24 h; an API listing's newest page is asked by ids first (`_fields=id`), then only its new posts (`include=`); a page's attachments in one `parent=a,b,…` request when a post needs them; media lists ask only the fields read, orphan images `parent=0`; a 404 is read to the end to keep the connection; the canary only after a guess hits; tier 2 is skipped after 30 misses; a listing stops after 10,000 pages. A post published backdated (never on page 1) is missed: accepted.
- Safety: videos at local or private addresses are dropped (the page would make your browser load them); custom routes must stay inside the API (`Api::keeps`).
- Daemon: one thread per due blog, plans recomputed from state.db each round (every 5 s at most; no in-memory plan); a scan refused by the lock is not recorded. `start` holds `locks/start.lock` (one daemon); `scan` while it runs writes `locks/blog-<id>.request` ("new" or "full") and returns. `--full` forgets listings, posts and media seen, never videos or batches; `--missed` puts the "no video found" posts back in the retry queue for one more try.
- No cron, no `--new-only`, no Homebrew, Docker image or GitHub Pages copy (removed: YAGNI).
- Guesses also come from the post: `uploads/<year>/<month>/<slug>.mp4` (tier 2; more with `--deep`, from petit-filou). `exclude` skips posts by category or tag (API `wp:term`, RSS `<category>`); excluded posts are saved closed.
- No `unwrap`/`expect` outside tests unless a comment proves it cannot fail. Decisions in pure functions, I/O at the edges. Comment the why.
