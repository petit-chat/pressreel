# pressreel: plan

Spec: `PROMPT.md`. A fresh repository; code is ported from vidsift where it was already right and tested, never copied blindly.

## Why this shape

vidsift grew into one long-running app that scanned, analysed, decided, downloaded, trashed and notified: hard to explain, to test and to share. pressreel keeps the parts that earned their place and joins them with files:

| Step | Input | Output | Needs |
|---|---|---|---|
| scan | a blog | `inbox/*.jsonl` (new videos only) | network |
| review | a batch or a URL list | decisions + `kept.txt` | a browser |
| start (optional) | config | runs the above on schedule + hooks | — |

What vidsift had and pressreel drops: library downloads, trash, `max_library_gb`, webhook formats, trust figures, `recheck`, the backlog pass, video leases, the Set aside page, `try` (now `scan --stdout --last 20`). Each one is a hook, a file or a flag now.

## Ported from vidsift (with their tests)

| vidsift | pressreel | Changes |
|---|---|---|
| `finder.rs` | `finder.rs` | none |
| `http.rs` | `http.rs` | none |
| `feed.rs` (RSS part) | `source.rs` | plus every REST API endpoint (media, posts, pages, custom types, attachments), enclosures, image and video sitemaps, and the fallback |
| `sort.rs` (schedules) | `schedule.rs` | none |
| `server.rs` | `server.rs` | none |
| `web/app.js` keys and swipe | `review/index.html` | file mode, localStorage, export |
| `dev/wordpress/` | `dev/wordpress/` | REST API on by default, `NO_REST=1` to block it |

## Build order

0. Repository: Cargo, CI on 5 targets, Conventional Commits hook and CI check, licence, README skeleton, CLAUDE.md, Docker blog in both modes.
1. Scan: `source.rs` (API → RSS fallback), `finder.rs`, `state.rs`, `batch.rs`; `add`, `scan`, `probe`, `status`.
2. Review: the page in file mode (`node --test`), then `pressreel review` and its endpoints.
3. Daemon: `schedule.rs`, `start`, `hooks.rs`.
4. AI: built, then removed (too heavy for what it gave).
5. Shipping: releases, install script, README.

## Tests

No internet, no model, no clock: finder table; API and RSS parsing on fixed responses (media, posts, pages, custom types, `?rest_route=`, paging by `X-WP-TotalPages`, enclosures, image and video sitemaps); fallback on 401 / 403 / 404 / `rest_disabled` / HTML; the same video found by two sources is one line; only-new across two scans; kill during history (mock server); batch round-trip; page logic (queue, later, undo, export, plain-list input) with `node --test`; server limits and ranges; schedules; hooks that fail or hang. Docker tests (`#[ignore]`): `expected.json` with the API on and off.

## Decisions

- Name: `pressreel`. Licence: MIT.
- Every public source is used: all REST API endpoints (media first), RSS with enclosures, image and video sitemaps, then the guesses.

## Open questions

1. **Repository:** github.com/petit-chat/pressreel, public.
