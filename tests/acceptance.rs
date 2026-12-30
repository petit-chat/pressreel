//! Acceptance tests that run the real binary. The mock blog is on
//! 127.0.0.1 (never the internet). The Docker test is `#[ignore]`: run
//! `dev/wordpress/seed.sh`, then `cargo test -- --ignored`.

#[path = "../src/mock.rs"]
#[allow(dead_code)]
mod mock;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::Receiver;
use std::time::Duration;

use mock::{MP4, Mock, Resp};

const UP: &str = "/wp-content/uploads/2026/12";

fn home(name: &str) -> PathBuf {
    let h = std::env::temp_dir().join(format!("pressreel-acc-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&h);
    std::fs::create_dir_all(&h).unwrap();
    h
}

fn pressreel(home: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_pressreel"));
    c.args(args).env("PRESSREEL_HOME", home);
    c
}

/// An RSS-only blog: `n` posts, 10 per feed page, each with a guessable video.
fn rss_blog(n: u64) -> Mock {
    let m = Mock::start();
    let closed = Resp {
        status: 404,
        ..Resp::ok("text/html", "no")
    };
    m.set("/wp-json/", closed.clone());
    m.set("/?rest_route=%2F", closed);
    m.set(
        "/",
        Resp::ok(
            "text/html",
            format!(
                r#"<link rel="alternate" type="application/rss+xml" href="{}/feed/">"#,
                m.base
            ),
        ),
    );
    let ids: Vec<u64> = (1..=n).rev().collect();
    for (i, chunk) in ids.chunks(10).enumerate() {
        let items: String = chunk
            .iter()
            .map(|id| {
                format!(
                    "<item><title>Post {id}</title><link>{b}/p{id}/</link><guid>{b}/?p={id}</guid><content:encoded><![CDATA[<img src=\"{b}{UP}/p{id}-1024x576.jpg\">]]></content:encoded></item>",
                    b = m.base
                )
            })
            .collect();
        let path = if i == 0 {
            "/feed/".to_string()
        } else {
            format!("/feed/?paged={}", i + 1)
        };
        m.set(
            &path,
            Resp::ok(
                "application/rss+xml",
                format!("<rss><channel>{items}</channel></rss>"),
            ),
        );
    }
    for id in 1..=n {
        m.set(&format!("{UP}/p{id}.mp4"), Resp::ok("video/mp4", MP4));
    }
    m
}

fn add(home: &Path, m: &Mock) {
    let out = pressreel(home, &["add", &m.base, "--allow-private"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn wait_for(events: &Receiver<String>, what: &str) {
    loop {
        match events.recv_timeout(Duration::from_secs(60)) {
            Ok(e) if e == what => return,
            Ok(_) => {}
            Err(_) => panic!("{what} never came"),
        }
    }
}

/// Every line of every batch in the inbox.
fn inbox_lines(home: &Path) -> Vec<serde_json::Value> {
    let mut lines = Vec::new();
    for f in std::fs::read_dir(home.join("inbox")).unwrap().flatten() {
        let text = std::fs::read_to_string(f.path()).unwrap();
        lines.extend(
            text.lines()
                .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap()),
        );
    }
    lines
}

/// Kills `scan` (SIGKILL on unix) when it asks for `kill_at`, runs it
/// again, and checks the result.
fn kill_during_history(name: &str, kill_at: &str) {
    let h = home(name);
    let m = rss_blog(30);
    add(&h, &m);
    let events = m.watch();
    let gate = m.hold(kill_at);
    let mut child = pressreel(&h, &["scan"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_for(&events, &format!("HELD {kill_at}"));
    child.kill().unwrap();
    child.wait().unwrap();
    drop(gate);
    let out = pressreel(&h, &["scan"]).output().unwrap();
    assert!(
        out.status.success(),
        "{kill_at}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let lines = inbox_lines(&h);
    let mut urls: Vec<&str> = lines
        .iter()
        .map(|l| l["video_url"].as_str().unwrap())
        .collect();
    urls.sort();
    urls.dedup();
    assert_eq!(urls.len(), 30, "{kill_at}: a video was lost");
    assert_eq!(lines.len(), 30, "{kill_at}: a video was written twice");
    // A third scan finds nothing new.
    let out = pressreel(&h, &["scan"]).output().unwrap();
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("no new video"),
        "{kill_at}"
    );
    assert_eq!(inbox_lines(&h).len(), 30);
    std::fs::remove_dir_all(h).unwrap();
}

#[test]
fn killing_a_scan_during_the_history_loses_and_duplicates_nothing() {
    // Between pages, and in the middle of a page's guesses.
    let a = std::thread::spawn(|| kill_during_history("page", "/feed/?paged=3"));
    let b = std::thread::spawn(|| kill_during_history("guess", &format!("{UP}/p15.mp4")));
    a.join().unwrap();
    b.join().unwrap();
}

#[test]
fn scan_stdout_stores_nothing() {
    let h = home("stdout");
    let m = rss_blog(3);
    let out = pressreel(&h, &["scan", &m.base, "--stdout", "--allow-private"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).lines().count(), 3);
    assert!(
        std::fs::read_dir(&h).unwrap().next().is_none(),
        "nothing written to the home folder"
    );
    // Without --stdout, a blog must be added first.
    let out = pressreel(&h, &["scan", &m.base]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("pressreel add"));
    std::fs::remove_dir_all(h).unwrap();
}

#[test]
fn a_post_that_cannot_be_read_now_exits_with_2_and_waits() {
    let h = home("trouble");
    let m = rss_blog(3);
    add(&h, &m);
    // robots.txt forbids post 2's video: not asked, so the post waits.
    m.set(
        "/robots.txt",
        Resp::ok("text/plain", format!("User-agent: *\nDisallow: {UP}/p2\n")),
    );
    let out = pressreel(&h, &["scan"]).output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{err}");
    assert!(
        err.contains("will be tried again") && err.contains("robots.txt"),
        "{err}"
    );
    assert_eq!(inbox_lines(&h).len(), 2);
    let status = pressreel(&h, &["status"]).output().unwrap();
    assert!(String::from_utf8_lossy(&status.stdout).contains("1 with network trouble"));
    std::fs::remove_dir_all(h).unwrap();
}

#[test]
fn probe_reads_the_feed_when_a_firewall_hides_the_api() {
    let h = home("probe");
    let m = rss_blog(3);
    // The index answers; the post list gets Cloudflare's challenge.
    m.set(
        "/wp-json/",
        Resp::ok("application/json", r#"{"routes":{"/":{}}}"#),
    );
    m.set(
        "/wp-json/wp/v2/posts?per_page=1",
        Resp {
            status: 403,
            ..Resp::ok("text/html", "<html>Just a moment...</html>")
        },
    );
    let out = pressreel(&h, &["probe", &m.base, "--allow-private"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        text.contains("REST API: not used") && text.contains("a firewall"),
        "{text}"
    );
    assert!(text.contains("Posts with a video: 3 of 3"), "{text}");
    std::fs::remove_dir_all(h).unwrap();
}

// --- The Docker blog ----------------------------------------------------------

/// The Docker tests one at a time: `api.sh` restarts the blog.
static DOCKER: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn wordpress() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("dev/wordpress")
}

/// Opens or closes the blog's REST API (`api.sh`), then scans it.
fn docker_scan(api: &str, deep: bool) -> Vec<serde_json::Value> {
    let port = std::env::var("BLOG_PORT").unwrap_or_else(|_| "8080".into());
    let ok = Command::new("sh")
        .arg(wordpress().join("api.sh"))
        .arg(api)
        .env("BLOG_PORT", &port)
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(ok.success(), "api.sh {api} failed");
    let h = home(&format!("docker-{api}-{deep}"));
    let url = format!("http://localhost:{port}");
    let mut args = vec!["scan", url.as_str(), "--stdout", "--allow-private"];
    if deep {
        args.push("--deep");
    }
    let out = pressreel(&h, &args).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::remove_dir_all(h).unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// With the API open, every video (the library ones from it, the others by
/// guessing; tier 3 only with --deep); with it closed, every video the
/// guesses can reach. Nothing else, and each video once.
#[test]
#[ignore = "needs the Docker test blog (dev/wordpress/seed.sh)"]
fn docker_blog_matches_expected_json() {
    let _one = DOCKER.lock().unwrap_or_else(|e| e.into_inner());
    let expected: Vec<serde_json::Value> =
        serde_json::from_str(&std::fs::read_to_string(wordpress().join("expected.json")).unwrap())
            .unwrap();
    for (api, deep) in [("off", false), ("off", true), ("on", false), ("on", true)] {
        let lines = docker_scan(api, deep);
        let got: std::collections::HashMap<String, &serde_json::Value> = lines
            .iter()
            .map(|l| {
                (
                    l["video_url"]
                        .as_str()
                        .unwrap()
                        .split("/uploads/")
                        .nth(1)
                        .unwrap()
                        .to_string(),
                    l,
                )
            })
            .collect();
        assert_eq!(got.len(), lines.len(), "api {api}: a video twice");
        let mut want = 0;
        for e in &expected {
            let video = e["video"].as_str().unwrap();
            if video == "none" {
                continue;
            }
            let by: Vec<&str> = e["found_by"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| s.as_str().unwrap())
                .collect();
            let tier = e["tier"].as_u64().unwrap();
            let media = api == "on" && by.contains(&"api-media");
            // A video named after its post, in the post's month, is a tier-2
            // guess whatever tier its picture gives it.
            let named = format!("{}.mp4", e["post_url"].as_str().unwrap().trim_matches('/'));
            let guess = by.contains(&"guess") && (tier < 3 || deep || video == named);
            if !(media || guess) {
                assert!(
                    !got.contains_key(video),
                    "api {api} deep {deep}: {video} should not be found"
                );
                continue;
            }
            want += 1;
            let l = got
                .get(video)
                .unwrap_or_else(|| panic!("api {api} deep {deep}: {video} not found"));
            let source = l["found_by"]["source"].as_str().unwrap();
            assert_eq!(source, if media { "api-media" } else { "guess" }, "{video}");
            if e["library"] != "loose" {
                assert!(
                    l["post_url"]
                        .as_str()
                        .unwrap()
                        .ends_with(e["post_url"].as_str().unwrap()),
                    "{video}"
                );
            }
        }
        assert_eq!(
            got.len(),
            want,
            "api {api} deep {deep}: videos that are not in expected.json"
        );
    }
    docker_scan("on", false);
}

/// Polls `check` until it holds (no fixed sleep: it returns as soon as it
/// does), or fails after a minute.
fn eventually(what: &str, check: impl Fn() -> bool) {
    let until = std::time::Instant::now() + Duration::from_secs(60);
    while !check() {
        assert!(std::time::Instant::now() < until, "{what} never happened");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn start_never_overlaps_survives_a_kill_and_a_failing_hook() {
    let h = home("start");
    let m = rss_blog(30);
    add(&h, &m);
    // A hook that fails: it must change nothing.
    let mut cfg = std::fs::read_to_string(h.join("config.toml")).unwrap();
    cfg.push_str("\n[hooks]\non_batch = \"exit 3\"\n");
    std::fs::write(h.join("config.toml"), cfg).unwrap();
    let events = m.watch();
    let gate = m.hold("/feed/?paged=3");
    let start = || {
        pressreel(&h, &["start", "--port", "0"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    };
    let mut daemon = start();
    wait_for(&events, "HELD /feed/?paged=3");
    // While the daemon runs, `scan` hands it the work and returns at once.
    let out = pressreel(&h, &["scan"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stdout).contains("asked the running"));
    // A scan run here (an option changes it) is refused while the daemon
    // scans the same blog: never two at once.
    let out = pressreel(&h, &["scan", "--deep"]).output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Killed in the middle of the history, started again: it goes on.
    daemon.kill().unwrap();
    daemon.wait().unwrap();
    drop(gate);
    let mut daemon = start();
    eventually("30 videos in the inbox", || {
        h.join("inbox").exists() && inbox_lines(&h).len() >= 30
    });
    eventually("the hook's result in status", || {
        let out = pressreel(&h, &["status"]).output().unwrap();
        String::from_utf8_lossy(&out.stdout).contains("Last hook: ")
    });
    let status = pressreel(&h, &["status"]).output().unwrap();
    let status = String::from_utf8_lossy(&status.stdout);
    assert!(
        status.contains("on_batch") && status.contains("failed"),
        "{status}"
    );
    daemon.kill().unwrap();
    daemon.wait().unwrap();
    let lines = inbox_lines(&h);
    let mut urls: Vec<&str> = lines
        .iter()
        .map(|l| l["video_url"].as_str().unwrap())
        .collect();
    urls.sort();
    urls.dedup();
    assert_eq!(
        (urls.len(), lines.len()),
        (30, 30),
        "nothing lost, nothing twice"
    );
    std::fs::remove_dir_all(h).unwrap();
}

/// One blog's long scan never delays another: each due blog is scanned in
/// a thread of its own.
#[test]
fn start_scans_blogs_in_parallel() {
    let h = home("parallel");
    let (slow, fast) = (rss_blog(30), rss_blog(2));
    add(&h, &slow);
    add(&h, &fast);
    let events = slow.watch();
    let gate = slow.hold("/feed/?paged=2");
    let mut daemon = pressreel(&h, &["start", "--port", "0"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_for(&events, "HELD /feed/?paged=2");
    // The slow blog waits on its page 2; the other one is done meanwhile.
    eventually("the fast blog's batch", || {
        h.join("inbox").exists() && inbox_lines(&h).len() == 2
    });
    drop(gate);
    eventually("the slow blog's batch too", || inbox_lines(&h).len() == 32);
    // `scan --full` through the daemon: every post read again, in the
    // background, and nothing found twice.
    let feed = fast.requests("/feed/");
    let out = pressreel(&h, &["scan", &fast.base, "--full"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("full scan"));
    eventually("the full scan", || fast.requests("/feed/") > feed);
    eventually("its end", || {
        let out = pressreel(&h, &["status"]).output().unwrap();
        !String::from_utf8_lossy(&out.stdout).contains("A scan is running")
    });
    assert_eq!(inbox_lines(&h).len(), 32, "nothing found twice");
    daemon.kill().unwrap();
    daemon.wait().unwrap();
    std::fs::remove_dir_all(h).unwrap();
}

/// `reset` makes the next scan a full one; videos found stay known unless
/// `--all`. The batches already written are never touched.
#[test]
fn reset_forgets_the_history_and_with_all_the_videos() {
    let h = home("reset");
    let m = rss_blog(3);
    add(&h, &m);
    let scan = || {
        let out = pressreel(&h, &["scan"]).output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    scan();
    assert_eq!(inbox_lines(&h).len(), 3);
    let feed = m.requests("/feed/");
    let out = pressreel(&h, &["reset"]).output().unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("history forgotten"));
    scan();
    assert!(m.requests("/feed/") > feed, "read again");
    assert_eq!(
        inbox_lines(&h).len(),
        3,
        "no video twice, the first batch kept"
    );
    pressreel(&h, &["reset", &m.base, "--all"])
        .output()
        .unwrap();
    scan();
    assert_eq!(
        inbox_lines(&h).len(),
        6,
        "with --all, every video is new again"
    );
    std::fs::remove_dir_all(h).unwrap();
}

/// `remove` takes the blog out of the config and forgets it; its batch stays.
#[test]
fn remove_forgets_the_blog_and_keeps_its_batches() {
    let h = home("remove");
    let m = rss_blog(2);
    add(&h, &m);
    assert!(pressreel(&h, &["scan"]).output().unwrap().status.success());
    let out = pressreel(&h, &["remove", &m.base]).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(inbox_lines(&h).len(), 2, "batch kept");
    let out = pressreel(&h, &["scan"]).output().unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("no blog yet"));
    add(&h, &m);
    assert!(pressreel(&h, &["scan"]).output().unwrap().status.success());
    assert_eq!(inbox_lines(&h).len(), 4, "forgotten: found as new again");
    std::fs::remove_dir_all(h).unwrap();
}
