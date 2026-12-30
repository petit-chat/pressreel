# pressreel

Finds the videos hidden behind images on WordPress blogs, then lets you go through them quickly.

Many blogs show only a picture of a video; the video file sits in the same uploads folder under almost the same name. pressreel lists a blog's posts (through its public REST API, or its RSS feed when the API is closed), finds those videos, and hands you only the new ones to keep or reject.

[PROMPT.md](PROMPT.md) has the full design.

## Install

macOS and Linux:

    curl -fsSL https://github.com/petit-chat/pressreel/releases/latest/download/install.sh | sh

Windows (PowerShell):

    irm https://github.com/petit-chat/pressreel/releases/latest/download/install.ps1 | iex

pressreel is one file with nothing else to install. The script picks the build for your computer, checks it against the release's SHA-256 sums, and puts it in `~/.local/bin` (Windows: `%LOCALAPPDATA%\Programs\pressreel`, added to your PATH), without admin rights. Run it again to update. You can also download an archive from the [releases](https://github.com/petit-chat/pressreel/releases) yourself, or build it: `cargo install --git https://github.com/petit-chat/pressreel`.

Builds: macOS (Apple silicon and Intel), Linux (x64 and arm64, static), Windows (x64).

To uninstall, remove the `pressreel` file; your settings and batches are in `~/.pressreel`.

## Try it

    pressreel scan https://blog.example --stdout --last 20   # the newest 20 posts, nothing stored
    pressreel probe https://blog.example                      # every guess tried, and why
    pressreel add https://blog.example && pressreel scan      # the whole blog, then only new posts

## How it works

Two small steps that talk through plain files. Each one runs alone; `pressreel start` runs the scans on a schedule.

| Step | What it does | Output |
|---|---|---|
| `pressreel scan` | finds the new videos of a blog | `inbox/<batch>.jsonl` |
| `pressreel review` | one video at a time: → keep, ← reject | `kept.txt` and your decisions |

Downloading is left to the tool you prefer: `aria2c -i kept.txt`, or an `on_kept` command in the settings.

The review page also works on its own, from your browser, with any list of video addresses.

## Review

To see which posts have no video and why: `pressreel status <blog> --missed` (one post per line, its address, a tab, the reason), then `pressreel probe <post>` for every guess tried.

`pressreel review` opens http://127.0.0.1:7878/<token>/ (the address it prints; `status` shows it too) with the inbox's batches, newest first. Keys: → keep, ← reject, ↓ later, space pause, Z undo (buttons and swipes too). Each decision is saved at once to `~/.pressreel/done/<batch>.decisions.jsonl` and `<batch>.kept.txt`; a batch moves to `done/` when every video is decided. Then, for example: `aria2c -i ~/.pressreel/done/<batch>.kept.txt`.

Without pressreel, open `review/index.html` from the repository and choose a `.jsonl` batch or a `.txt` list of addresses: your progress stays in the browser, and the page exports `kept.txt` and the decisions.

## Automate

`pressreel start` keeps running: it scans each blog on its `when` (`every 15m`, `every 2h`, `every 1d`, or `manual`), each blog in parallel (per-site limits still apply), serves the review page, and runs your commands from `config.toml`:

```toml
[hooks]
on_batch = "curl -s -d @{file} https://ntfy.sh/my-topic"   # {file}: the new batch (or a notification, below)
on_kept  = "aria2c -d ~/Movies/pressreel -i {file}"        # {file}: kept.txt of a finished batch
```

The first scan of a blog reads all its posts; the next ones read only the new ones. `pressreel scan` while `start` runs asks it to scan now, in the background. `pressreel scan --full` reads every post again (after an update that finds more, say): videos already found stay known, so only new ones reach the inbox, and your batches, reviewed or not, are left as they are. `pressreel scan --missed` only tries again the posts that gave no video (`status --missed` lists them), from what was saved of them: far fewer requests. `pressreel reset [blog]` forgets what was seen without scanning (the next scan is a full one); `reset --all` forgets the videos found too, so they all come back as new. Neither touches your batches. `pressreel remove <blog>` takes a blog out of config.toml and forgets it (batches kept). To skip posts, list their categories or tags (names or slugs) in the blog's `exclude = ["sponsored"]`, or add the blog with `--exclude sponsored,ads`; videos the media library lists are still found.

A hook runs in the background; if it fails, `pressreel status` shows it and nothing else changes. After the computer sleeps, or if `start` was stopped, each blog gets one catch-up scan. Without `start`, the system's cron or launchd can run `pressreel scan` (and your own commands) instead.

A notification on this computer instead, as `on_batch` (one of the two):

```toml
on_batch = "osascript -e 'display notification \"New videos to review\" with title \"pressreel\"'"   # macOS
on_batch = "notify-send pressreel 'New videos to review'"                                          # Linux
```

On macOS the first one asks once whether Script Editor may show notifications (System Settings > Notifications).

### Start at login

`start` does not start itself. To have it run whenever you log in (and again if it stops), pick your system. After a reboot or a sleep, each blog then gets its one catch-up scan by itself.

**macOS** (launchd, which is also what `brew services` uses):

```sh
mkdir -p ~/Library/LaunchAgents
cat > ~/Library/LaunchAgents/pressreel.plist <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>pressreel</string>
  <key>ProgramArguments</key><array><string>$HOME/.local/bin/pressreel</string><string>start</string></array>
  <key>EnvironmentVariables</key><dict><key>PATH</key><string>/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin</string></dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardErrorPath</key><string>$HOME/.pressreel/start.log</string>
</dict>
</plist>
EOF
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/pressreel.plist
```

`PATH` is there for your hooks: launchd gives programs almost none, so `aria2c` from Homebrew would not be found. To stop it for good: `launchctl bootout gui/$(id -u)/pressreel` and delete the file.

**Linux** (systemd, as your user):

```sh
mkdir -p ~/.config/systemd/user
cat > ~/.config/systemd/user/pressreel.service <<'EOF'
[Unit]
Description=pressreel

[Service]
ExecStart=%h/.local/bin/pressreel start
Restart=on-failure

[Install]
WantedBy=default.target
EOF
systemctl --user enable --now pressreel
```

Logs: `journalctl --user -u pressreel`. To keep it running when you are logged out too: `loginctl enable-linger`. To stop: `systemctl --user disable --now pressreel`.

**Windows** (Task Scheduler, in PowerShell):

```powershell
$exe = "$env:LOCALAPPDATA\Programs\pressreel\pressreel.exe"
$action = New-ScheduledTaskAction -Execute 'powershell.exe' -Argument "-WindowStyle Hidden -Command & '$exe' start"
Register-ScheduledTask -TaskName pressreel -Trigger (New-ScheduledTaskTrigger -AtLogOn -User $env:USERNAME) -Action $action
```

To stop: `Unregister-ScheduledTask pressreel`.

While `start` runs, it serves the review page itself: open the address it printed (`pressreel status` shows it); `pressreel review` would need another `--port`.

## The batch format

One JSON object per line (UTF-8, `\n`), in `~/.pressreel/inbox/<time>-<host>.jsonl`:

```json
{"id":"3f2a9c1e0b7d4a55","video_url":"https://blog.example/wp-content/uploads/2026/12/clip.mp4",
 "post_url":"https://blog.example/clip/","post_title":"Clip","published":"2026-12-02T09:00:00Z",
 "image_url":"https://blog.example/wp-content/uploads/2026/12/clip-1024x576.jpg",
 "format":"mp4","size":2500000,"found_by":{"source":"guess","rule":"base","tier":1}}
```

- `id`: the first 16 hex digits of the SHA-256 of `video_url`. The same video in two posts, or found two ways, is one line.
- `found_by.source`: `api-media` (the blog's media library), `api-content` or `rss` (in the post, also inside players, scripts and custom fields), `sitemap`, `listing` (the server's own folder listing), or `guess` (next to a picture, or named after the post; `rule` and `tier` say which guess).
- `format`: `mp4`, `webm`, `mov`…, or `hls` / `dash` for a stream (download it with ffmpeg or yt-dlp, not aria2c).
- `post_url`, `post_title`, `image_url`, `size` may be missing: a library video that belongs to no post has no `post_url`.

## Responsible use

Use pressreel on your own content, or on content you are allowed to download. It respects `robots.txt`, rate limits and `Retry-After`, and this cannot be turned off. It only uses public pages and public API endpoints: it never logs in, never uses a token, and never bypasses a signed URL.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). Every commit follows [Conventional Commits](https://www.conventionalcommits.org).

## Licence

[MIT](LICENSE)
