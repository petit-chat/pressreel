//! pressreel: finds the videos hidden behind images on WordPress blogs,
//! then lets you review them. Commands, their arguments and their output;
//! the work is in the modules.

mod batch;
mod config;
mod finder;
mod hooks;
mod http;
#[cfg(test)]
#[allow(dead_code)] // `watch` and `hold` serve tests/acceptance.rs
mod mock;
mod probe;
mod review;
mod scan;
mod schedule;
mod server;
mod source;
mod state;

use std::collections::HashSet;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use url::Url;

use config::{Blog, Config, Paths, Source};
use http::Client;

const USAGE: &str = "\
pressreel: finds the videos hidden behind images on WordPress blogs

Usage:
  pressreel add <blog-url> [--when \"every 15m\" | \"every 1d\" | manual]
                           [--source auto | api | rss] [--allow-private]
                           [--exclude \"sponsored,ads\"]
      --exclude skips the posts in these categories or tags.
  pressreel scan [blog]    [--full | --missed] [--source auto | api | rss] [--last N]
                           [--stdout] [--deep] [--allow-private]
      Reads the blog's new posts (all of them the first time) and writes
      the new videos to ~/.pressreel/inbox/. --stdout prints them instead
      and stores nothing; then any blog address works, added or not.
      --full reads every post again; videos already found stay known.
      --missed tries again only the posts that gave no video.
      While `start` runs, it does the scan in the background.
  pressreel remove <blog>
      Takes the blog out of config.toml and forgets everything about it.
      Your batches in inbox/ and done/ are never touched.
  pressreel reset [blog]   [--all]
      Forgets what was seen of the blog (every blog if none is named), so
      the next scan reads it all again; videos already found stay known.
      --all forgets them too: they come back as new. Your batches in
      inbox/ and done/ are never touched.
  pressreel status [blog]  [--missed]
      Blogs, sources, history, posts and videos found. --missed lists
      the posts without a video and why, one per line (address, a tab,
      the reason), to look at with `pressreel probe <post>`.
  pressreel probe <url>    [--last N] [--deep] [--allow-private]
      A blog, a post or an image: every guess tried and why. Stores nothing.
  pressreel review [batch.jsonl] [--port N]
      The review page on http://127.0.0.1:7878/<token>/: the inbox's batches, or
      one file. Decisions go to ~/.pressreel/done/ as you make them.
  pressreel start [--port N]
      Runs until stopped: scans each blog on its `when` schedule (the
      first scan reads every post, the next ones only the new posts),
      serves the review page, and runs the [hooks] commands.
  pressreel help | version

Exit codes: 0 done, 1 error, 2 done but something waits (network trouble,
tried again at the next scan).";

/// What a command ended with.
enum Done {
    Ok,
    /// Done, but something waits (exit code 2).
    Waits,
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        None | Some("help" | "-h" | "--help") => {
            println!("{USAGE}");
            Ok(Done::Ok)
        }
        Some("version" | "-V" | "--version") => {
            println!("pressreel {}", env!("CARGO_PKG_VERSION"));
            Ok(Done::Ok)
        }
        Some("add") => add(&args[1..]),
        Some("scan") => scan_command(&args[1..]),
        Some("status") => status(&args[1..]),
        Some("reset") => reset_command(&args[1..]),
        Some("remove") => remove_command(&args[1..]),
        Some("probe") => probe_command(&args[1..]),
        Some("review") => review_command(&args[1..]),
        Some("start") => start_command(&args[1..]),
        Some(other) => Err(format!(
            "unknown command \"{other}\". Run `pressreel help` to see the commands."
        )),
    };
    match result {
        Ok(Done::Ok) => ExitCode::SUCCESS,
        Ok(Done::Waits) => ExitCode::from(2),
        Err(msg) => {
            eprintln!("Error: {msg}");
            ExitCode::FAILURE
        }
    }
}

// --- Arguments ---------------------------------------------------------------

/// Hand-written: four commands do not need a parser crate.
#[derive(Debug, Default, PartialEq)]
struct Args {
    url: Option<String>,
    when: Option<String>,
    source: Option<Source>,
    last: Option<usize>,
    allow_private: bool,
    deep: bool,
    stdout: bool,
    missed: bool,
    full: bool,
    all: bool,
    port: Option<u16>,
    exclude: Vec<String>,
}

/// `flags` are the options this command accepts.
fn parse(args: &[String], flags: &[&str]) -> Result<Args, String> {
    let mut a = Args::default();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let name = arg.as_str();
        if name.starts_with("--") && !flags.contains(&name) {
            return Err(format!(
                "unknown option {name}. Run `pressreel help` to see the options."
            ));
        }
        let mut value = || it.next().cloned().ok_or(format!("{name} needs a value"));
        match name {
            "--when" => a.when = Some(value()?),
            "--source" => {
                let v = value()?;
                a.source = Some(
                    Source::parse(&v)
                        .ok_or(format!("--source is auto, api or rss, not \"{v}\""))?,
                );
            }
            "--last" => {
                let v = value()?;
                a.last = Some(
                    v.parse()
                        .ok()
                        .filter(|&n| n > 0)
                        .ok_or(format!("--last needs a number above 0, not \"{v}\""))?,
                );
            }
            "--port" => {
                let v = value()?;
                a.port = Some(
                    v.parse()
                        .map_err(|_| format!("--port needs a port number, not \"{v}\""))?,
                );
            }
            "--exclude" => {
                a.exclude = value()?
                    .split(',')
                    .map(str::trim)
                    .filter(|x| !x.is_empty())
                    .map(String::from)
                    .collect();
            }
            "--allow-private" => a.allow_private = true,
            "--deep" => a.deep = true,
            "--stdout" => a.stdout = true,
            "--missed" => a.missed = true,
            "--full" => a.full = true,
            "--all" => a.all = true,
            _ if a.url.is_none() => a.url = Some(arg.clone()),
            _ => return Err(format!("one address at a time: \"{arg}\" is one too many")),
        }
    }
    Ok(a)
}

/// `blog.example` → `https://blog.example/`. Only http and https.
fn blog_url(s: &str) -> Result<Url, String> {
    let with_scheme = if s.contains("://") {
        s.to_string()
    } else {
        format!("https://{s}")
    };
    let u = Url::parse(&with_scheme).map_err(|e| format!("\"{s}\" is not an address: {e}"))?;
    if !matches!(u.scheme(), "http" | "https") || u.host_str().is_none() {
        return Err(format!("\"{s}\" is not a web address (http or https)"));
    }
    Ok(u)
}

/// The exact host:port a private-address exception allows.
fn host_port(u: &Url) -> String {
    format!(
        "{}:{}",
        u.host_str().unwrap_or(""),
        u.port_or_known_default().unwrap_or(0)
    )
}

/// The one HTTP client: private addresses only for the blogs that allow them.
fn client(blogs: &[Blog]) -> Client {
    Client::new(http::Limits::default(), client_allow(blogs))
}

/// The exact host:port of each blog with `allow_private`.
fn client_allow(blogs: &[Blog]) -> Vec<String> {
    blogs
        .iter()
        .filter(|b| b.allow_private)
        .filter_map(|b| Url::parse(&b.url).ok())
        .map(|u| host_port(&u))
        .collect()
}

/// Same blog: same host, port and folder, whatever the trailing slash.
fn same_blog(a: &str, b: &str) -> bool {
    match (blog_url(a), blog_url(b)) {
        (Ok(a), Ok(b)) => source::home(&a) == source::home(&b),
        _ => false,
    }
}

// --- add ---------------------------------------------------------------------

fn add(args: &[String]) -> Result<Done, String> {
    let a = parse(
        args,
        &["--when", "--source", "--allow-private", "--exclude"],
    )?;
    let raw = a.url.ok_or("which blog? pressreel add <blog-url>")?;
    let url = blog_url(&raw)?;
    let paths = Paths::from_env()?;
    paths.create()?;
    let cfg = Config::load(&paths.config)?;
    if cfg.blog.iter().any(|b| same_blog(&b.url, url.as_str())) {
        return Err(format!("{url} is already in {}", paths.config.display()));
    }
    let mut blog = Blog {
        url: url.to_string(),
        source: a.source.unwrap_or_default(),
        allow_private: a.allow_private,
        exclude: a.exclude,
        ..Blog::default()
    };
    if let Some(when) = a.when {
        blog.when = when;
    }
    config::append(&paths.config, &config::blog_block(&blog))?;
    println!("Added {url} to {}.", paths.config.display());
    println!("Run `pressreel scan` to read its posts now.");
    Ok(Done::Ok)
}

// --- scan --------------------------------------------------------------------

fn scan_command(args: &[String]) -> Result<Done, String> {
    let a = parse(
        args,
        &[
            "--source",
            "--last",
            "--stdout",
            "--deep",
            "--allow-private",
            "--full",
            "--missed",
        ],
    )?;
    if (a.full || a.missed) && (a.last.is_some() || a.stdout) {
        return Err(
            "--full and --missed work on what is stored: not with --last or --stdout".into(),
        );
    }
    if a.full && a.missed {
        return Err("--full already tries every post again: use one or the other".into());
    }
    let paths = Paths::from_env()?;
    let cfg = Config::load(&paths.config)?;
    let blogs: Vec<Blog> = match &a.url {
        None if cfg.blog.is_empty() => {
            return Err("no blog yet. Add one with `pressreel add <blog-url>`, or try one with `pressreel scan <blog-url> --stdout`.".into());
        }
        None => cfg.blog.clone(),
        Some(raw) => match cfg.blog.iter().find(|b| same_blog(&b.url, raw)) {
            Some(b) => vec![b.clone()],
            None if a.stdout => vec![Blog {
                url: blog_url(raw)?.to_string(),
                when: "manual".into(),
                ..Blog::default()
            }],
            None => {
                return Err(format!(
                    "{raw} is not added yet. Add it with `pressreel add {raw}`, or try it with --stdout."
                ));
            }
        },
    };
    // Command-line flags win over the config for this run.
    let blogs: Vec<Blog> = blogs
        .into_iter()
        .map(|b| Blog {
            allow_private: b.allow_private || a.allow_private,
            deep: b.deep || a.deep,
            ..b
        })
        .collect();
    // `start` is running: it scans in the background, so this terminal is
    // free at once. Options that change the scan itself run it here.
    let plain = a.source.is_none() && a.last.is_none() && !a.deep && !a.allow_private;
    if !a.stdout && plain && start_running(&paths) {
        let state = state::State::open(&paths.state)?;
        for b in &blogs {
            let id = state.blog(&b.url)?.id;
            let what = match (a.full, a.missed) {
                (true, _) => "full",
                (_, true) => "missed",
                _ => "new",
            };
            batch::write_file(&request_file(&paths, id), what)?;
            println!(
                "{}: asked the running `pressreel start` for a {} scan; it begins within seconds (see `pressreel status`).",
                b.url,
                match what {
                    "full" => "full",
                    "missed" => "missed-posts",
                    _ => "new posts",
                }
            );
        }
        return Ok(Done::Ok);
    }
    let client = client(&blogs);
    let state = if a.stdout {
        state::State::memory()?
    } else {
        paths.create()?;
        state::State::open(&paths.state)?
    };
    let opts = scan::Options {
        source: a.source,
        last: a.last,
        inbox: (!a.stdout).then(|| paths.inbox.clone()),
        locks: (!a.stdout).then(|| paths.locks.clone()),
        full: a.full,
        missed: a.missed,
    };
    let mut waits = false;
    let mut failed = Vec::new();
    for b in &blogs {
        match scan_one(&client, &state, b, &opts) {
            Ok(s) => waits |= !s.trouble.is_empty(),
            Err(_) => failed.push(b.url.clone()),
        }
    }
    match (failed.len(), blogs.len()) {
        (0, _) => Ok(if waits { Done::Waits } else { Done::Ok }),
        (f, n) if f == n => Err(format!(
            "the scan of {} failed (see above)",
            failed.join(", ")
        )),
        _ => Ok(Done::Waits),
    }
}

/// One blog's scan and what it found, on stderr (`--stdout`: the lines on
/// stdout). Shared by `scan` and `start`.
fn scan_one(
    client: &Client,
    state: &state::State,
    b: &Blog,
    opts: &scan::Options,
) -> Result<scan::Summary, String> {
    let stdout = opts.inbox.is_none();
    eprintln!("Scanning {} …", b.url);
    let (before, started) = (client.requests(), std::time::Instant::now());
    let result = scan::scan(client, state, b, opts);
    let cost = format!(
        "{} requests in {:.1} s",
        client.requests() - before,
        started.elapsed().as_secs_f64()
    );
    let s = result.inspect_err(|e| eprintln!("  {e}"))?;
    if stdout {
        for l in &s.lines {
            println!("{}", l.to_json());
        }
    }
    eprintln!("  Source: {}", s.source);
    let new = match &s.batch {
        Some(p) => format!("{} new videos → {}", s.lines.len(), p.display()),
        None if stdout => format!("{} videos", s.lines.len()),
        None => "no new video".into(),
    };
    eprintln!("  {} new posts read, {new} ({cost}).", s.posts);
    if s.waiting > 0 {
        eprintln!(
            "  {} new posts have no video yet: tried again in 1 h and 24 h.",
            s.waiting
        );
    }
    if !s.trouble.is_empty() {
        eprintln!(
            "  {} could not be read now and will be tried again:",
            s.trouble.len()
        );
        for t in s.trouble.iter().take(5) {
            eprintln!("    {t}");
        }
    }
    Ok(s)
}
// --- review ------------------------------------------------------------------

/// The review page until Ctrl-C.
fn review_command(args: &[String]) -> Result<Done, String> {
    let a = parse(args, &["--port"])?;
    let file = a.url.map(std::path::PathBuf::from);
    if let Some(f) = &file
        && !f.is_file()
    {
        return Err(format!("{} is not a file", f.display()));
    }
    let paths = Paths::from_env()?;
    paths.create()?;
    let cfg = Config::load(&paths.config)?;
    let http = Arc::new(client(&cfg.blog));
    let page = review::Review::new(&paths, file, http, cfg.hooks.on_kept.clone())?;
    let (listener, port) = listen(a.port)?;
    println!(
        "Review at http://127.0.0.1:{port}/{}/ (Ctrl-C to stop)",
        page.token
    );
    serve(listener, Arc::new(page)).map_err(|e| e.to_string())?;
    Ok(Done::Ok)
}

/// 127.0.0.1 only: the page is for this computer, never the network.
/// Port 7878 by default: the page's progress in the browser is kept per
/// address, so a fixed port keeps it. Port 0 picks a free one (tests).
fn listen(port: Option<u16>) -> Result<(std::net::TcpListener, u16), String> {
    let port = port.unwrap_or(7878);
    let l = std::net::TcpListener::bind(("127.0.0.1", port)).map_err(|e| {
        format!("cannot listen on 127.0.0.1:{port}: {e}. Is pressreel already running? Try --port.")
    })?;
    let port = l.local_addr().map_err(|e| e.to_string())?.port();
    Ok((l, port))
}

fn serve(listener: std::net::TcpListener, review: Arc<review::Review>) -> std::io::Result<()> {
    server::serve(
        listener,
        server::READ_TIMEOUT,
        Arc::new(move |req: &server::Request| review.handle(req)),
    )
}

// --- start -------------------------------------------------------------------

/// The daemon: the review page in a thread, and a loop that reads the
/// config and state.db each round and starts each due blog's scan in a
/// thread of its own, so one blog's long history never delays the others
/// (the client's per-host limits are shared by all). A blog never runs
/// twice at once: `running` here, the file lock across processes. Nothing
/// that matters is kept only in memory: killed, it starts again from
/// state.db, with at most one catch-up scan per blog.
/// Held by `start` while it runs: `scan` then asks it instead of scanning
/// itself, and a second `start` is refused.
fn start_lock(paths: &Paths) -> std::path::PathBuf {
    paths.locks.join("start.lock")
}

fn start_running(paths: &Paths) -> bool {
    config::lock_file(&start_lock(paths))
        .is_ok_and(|f| matches!(f.try_lock(), Err(std::fs::TryLockError::WouldBlock)))
}

/// A scan asked of `start`: "new", "full" or "missed", removed when it
/// begins.
fn request_file(paths: &Paths, blog: i64) -> std::path::PathBuf {
    paths.locks.join(format!("blog-{blog}.request"))
}

fn start_command(args: &[String]) -> Result<Done, String> {
    let a = parse(args, &["--port"])?;
    let paths = Paths::from_env()?;
    paths.create()?;
    let held = config::lock_file(&start_lock(&paths))?;
    if held.try_lock().is_err() {
        return Err("pressreel start is already running (see `pressreel status`).".into());
    }
    let mut cfg = Config::load(&paths.config)?;
    let state = state::State::open(&paths.state)?;
    let http = Arc::new(client(&cfg.blog));
    let p = Arc::new(review::Review::new(
        &paths,
        None,
        http.clone(),
        cfg.hooks.on_kept.clone(),
    )?);
    let (listener, port) = listen(a.port)?;
    let url = format!("http://127.0.0.1:{port}/{}/", p.token);
    std::thread::spawn(move || {
        if let Err(e) = serve(listener, p) {
            eprintln!("The review page stopped: {e}");
        }
    });
    println!("pressreel is running. Review at {url} (Ctrl-C to stop)");
    let running = Arc::new(Mutex::new(HashSet::<String>::new()));
    loop {
        // Read again each round: blogs, schedules and on_batch apply
        // without a restart. A broken edit keeps the last good one.
        match Config::load(&paths.config) {
            Ok(new) if new != cfg => {
                eprintln!("Settings reloaded (on_kept and allow_private apply at the next start).");
                cfg = new;
            }
            Ok(_) => {}
            Err(e) => eprintln!("Settings not reloaded: {e}"),
        }
        let now = batch::now();
        let mut wait = 60;
        for b in &cfg.blog {
            // Always Ok: `when` is checked when the config is read.
            let Ok(when) = schedule::parse_when(&b.when) else {
                continue;
            };
            let (id, last) = match state.blog(&b.url) {
                Ok(row) => (row.id, row.last_scan_at),
                Err(e) => {
                    eprintln!("{}: {e}", b.url);
                    continue;
                }
            };
            // Asked by `pressreel scan`: now, whatever the schedule.
            let asked = std::fs::read_to_string(request_file(&paths, id)).ok();
            let due = match asked {
                Some(_) => Some(now),
                None => schedule::next_due(&when, last, now, schedule::seed(&b.url)),
            };
            match due {
                Some(due) if due <= now => {
                    if lock(&running).insert(b.url.clone()) {
                        let what = asked.unwrap_or_default();
                        let _ = std::fs::remove_file(request_file(&paths, id));
                        scan_in_thread(b.clone(), what.trim(), &cfg, &paths, &http, &running);
                    }
                }
                Some(due) => wait = wait.min(due - now),
                None => {}
            }
        }
        // Every few seconds: a scan asked by `pressreel scan` begins soon,
        // and a computer that slept catches up at once. A round is a file
        // read and a few queries.
        std::thread::sleep(std::time::Duration::from_secs(
            wait.clamp(1, 5).unsigned_abs(),
        ));
    }
}

/// One blog's scan in its own thread, with its own state.db connection;
/// then `on_batch` on its batches.
fn scan_in_thread(
    b: Blog,
    what: &str,
    cfg: &Config,
    paths: &Paths,
    http: &Arc<Client>,
    running: &Arc<Mutex<HashSet<String>>>,
) {
    let (full, missed) = (what == "full", what == "missed");
    let (on_batch, paths, http, running) = (
        cfg.hooks.on_batch.clone(),
        paths.clone(),
        http.clone(),
        running.clone(),
    );
    std::thread::spawn(move || {
        let opts = scan::Options {
            source: None,
            last: None,
            inbox: Some(paths.inbox.clone()),
            locks: Some(paths.locks.clone()),
            full,
            missed,
        };
        match state::State::open(&paths.state) {
            Ok(state) => {
                if let Ok(s) = scan_one(&http, &state, &b, &opts)
                    && let Some(command) = &on_batch
                {
                    for file in s.recovered.iter().chain(&s.batch) {
                        hooks::run("on_batch", command, file, &paths.hooks_log);
                    }
                }
            }
            Err(e) => eprintln!("{}: {e}", b.url),
        }
        lock(&running).remove(&b.url);
    });
}

/// A set another thread may have left mid-update when it panicked: still
/// a usable set of addresses.
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

// --- remove ------------------------------------------------------------------

fn remove_command(args: &[String]) -> Result<Done, String> {
    let a = parse(args, &[])?;
    let raw = a.url.ok_or("which blog? pressreel remove <blog-url>")?;
    let paths = Paths::from_env()?;
    let cfg = Config::load(&paths.config)?;
    let url = cfg
        .blog
        .iter()
        .find(|b| same_blog(&b.url, &raw))
        .map(|b| b.url.clone())
        .ok_or(format!("{raw} is not in {}.", paths.config.display()))?;
    let state = paths
        .state
        .exists()
        .then(|| state::State::open(&paths.state))
        .transpose()?;
    let row = match &state {
        Some(s) => s.known_blog(&url)?,
        None => None,
    };
    // Not while it is scanned: held until it is forgotten.
    let _lock = match &row {
        Some(r) => Some(scan::lock(&paths.locks, r.id).map_err(|e| format!("{url}: {e}"))?),
        None => None,
    };
    config::remove(&paths.config, &url)?;
    if let (Some(s), Some(r)) = (&state, &row) {
        s.forget_blog(r.id)?;
    }
    println!("Removed {url}; its batches in inbox/ and done/ are kept.");
    Ok(Done::Ok)
}

// --- reset -------------------------------------------------------------------

fn reset_command(args: &[String]) -> Result<Done, String> {
    let a = parse(args, &["--all"])?;
    let paths = Paths::from_env()?;
    let cfg = Config::load(&paths.config)?;
    if !paths.state.exists() {
        println!("Nothing to reset: no blog was scanned yet.");
        return Ok(Done::Ok);
    }
    let state = state::State::open(&paths.state)?;
    let blogs: Vec<String> = match &a.url {
        Some(raw) => vec![
            cfg.blog
                .iter()
                .find(|b| same_blog(&b.url, raw))
                .map(|b| b.url.clone())
                .ok_or(format!("{raw} is not in config.toml."))?,
        ],
        None => cfg.blog.iter().map(|b| b.url.clone()).collect(),
    };
    for url in blogs {
        let Some(row) = state.known_blog(&url)? else {
            println!("{url}: never scanned, nothing to reset.");
            continue;
        };
        // Not while it is scanned: held until the reset is written.
        let _lock = scan::lock(&paths.locks, row.id).map_err(|e| format!("{url}: {e}"))?;
        if a.all {
            state.forget_blog(row.id)?;
            println!("{url}: forgotten, videos included; the next scan finds them all as new.");
        } else {
            state.forget_history(row.id)?;
            println!(
                "{url}: history forgotten; the next scan reads it all again (videos found stay known)."
            );
        }
    }
    Ok(Done::Ok)
}

// --- status ------------------------------------------------------------------

fn status(args: &[String]) -> Result<Done, String> {
    let a = parse(args, &["--missed"])?;
    let paths = Paths::from_env()?;
    let cfg = Config::load(&paths.config)?;
    if cfg.blog.is_empty() {
        println!("No blog yet. Add one with `pressreel add <blog-url>`.");
        return Ok(Done::Ok);
    }
    let blogs: Vec<&Blog> = match &a.url {
        Some(raw) => vec![
            cfg.blog
                .iter()
                .find(|b| same_blog(&b.url, raw))
                .ok_or(format!(
                    "{raw} is not in config.toml. Add it with `pressreel add {raw}`."
                ))?,
        ],
        None => cfg.blog.iter().collect(),
    };
    let state = if paths.state.exists() {
        Some(state::State::open(&paths.state)?)
    } else {
        None
    };
    if a.missed {
        // Plain lines on stdout, for `cut -f1` and the like.
        for b in &blogs {
            if let Some(s) = &state
                && let Some(row) = s.known_blog(&b.url)?
            {
                for (url, why) in s.missed(row.id)? {
                    println!("{url}\t{why}");
                }
            }
        }
        return Ok(Done::Ok);
    }
    for b in blogs {
        println!("{}", b.url);
        println!("  Scans: {}", b.when);
        let (Some(s), Some(row)) = (
            &state,
            state
                .as_ref()
                .map(|s| s.known_blog(&b.url))
                .transpose()?
                .flatten(),
        ) else {
            println!("  Never scanned: run `pressreel scan`.");
            continue;
        };
        match row.source.as_str() {
            "api" => println!("  Source: REST API ({})", row.why),
            "rss" => println!("  Source: RSS feed ({})", row.why),
            _ => {}
        }
        if let Some(at) = row.last_scan_at {
            println!("  Last scan: {} ({})", batch::utc(at), row.last_result);
        }
        if scan::lock(&paths.locks, row.id).is_err() {
            println!("  A scan is running now.");
        }
        let left: Vec<String> = s
            .listings(row.id)?
            .into_iter()
            .filter_map(|(name, page)| page.map(|p| format!("{name} from page {p}")))
            .collect();
        if left.is_empty() {
            println!("  History: all read");
        } else {
            println!(
                "  History: still to read: {} (the next scan goes on)",
                left.join(", ")
            );
        }
        let posts = s.post_counts(row.id)?;
        let get = |k: &str| posts.get(k).copied().unwrap_or(0);
        println!(
            "  Posts: {} with videos, {} waiting for one, {} with network trouble, {} without video",
            get("done"),
            get("waiting"),
            get("failed"),
            get("closed")
        );
        let videos = s.video_counts(row.id)?;
        let total: i64 = videos.iter().map(|(_, n)| n).sum();
        let by: Vec<String> = videos.iter().map(|(src, n)| format!("{n} {src}")).collect();
        println!(
            "  Videos: {total} found ({})",
            if by.is_empty() {
                "none yet".into()
            } else {
                by.join(", ")
            }
        );
        println!("  Guesses: {}", row.tier2.describe());
        if let Some(e) = s.last_error(row.id)? {
            println!("  Last network trouble: {e}");
        }
    }
    if let Some(h) = hooks::last(&paths.hooks_log) {
        println!("\nLast hook: {h}");
    }
    let batches = review::batches(&paths.inbox);
    let videos: usize = batches
        .iter()
        .map(|(_, p)| review::read_lines(p).len())
        .sum();
    println!(
        "\nInbox: {} batches, {} videos to review ({})",
        batches.len(),
        videos,
        paths.inbox.display()
    );
    // Port 7878 unless `--port` was given; the token is the same every run.
    if let Ok(t) = std::fs::read_to_string(paths.home.join("review-token")) {
        println!(
            "Review page: http://127.0.0.1:7878/{}/ (while `start` or `review` runs)",
            t.trim()
        );
    }
    Ok(Done::Ok)
}

// --- probe -------------------------------------------------------------------

fn probe_command(args: &[String]) -> Result<Done, String> {
    let a = parse(args, &["--last", "--deep", "--allow-private"])?;
    let url = blog_url(
        &a.url
            .ok_or("what to probe? pressreel probe <blog, post or image address>")?,
    )?;
    let allow = if a.allow_private {
        vec![host_port(&url)]
    } else {
        Vec::new()
    };
    let client = Client::new(http::Limits::default(), allow);
    probe::run(
        &client,
        &probe::Args {
            url,
            last: a.last.unwrap_or(5),
            deep: a.deep,
        },
    )?;
    Ok(Done::Ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn arguments() {
        let a = parse(
            &args("blog.example --last 5 --deep --source rss"),
            &["--last", "--deep", "--source"],
        )
        .unwrap();
        assert_eq!(
            a,
            Args {
                url: Some("blog.example".into()),
                last: Some(5),
                deep: true,
                source: Some(Source::Rss),
                ..Args::default()
            }
        );
        assert!(parse(&args("--last 0"), &["--last"]).is_err());
        assert!(
            parse(&args("--last"), &["--last"])
                .unwrap_err()
                .contains("needs a value")
        );
        assert!(
            parse(&args("--source ftp"), &["--source"])
                .unwrap_err()
                .contains("auto, api or rss")
        );
        assert!(
            parse(&args("a b"), &[])
                .unwrap_err()
                .contains("one too many")
        );
        assert!(
            parse(&args("--stdout"), &["--last"])
                .unwrap_err()
                .contains("unknown option")
        );
    }

    #[test]
    fn blog_addresses() {
        assert_eq!(
            blog_url("blog.example").unwrap().as_str(),
            "https://blog.example/"
        );
        assert!(blog_url("ftp://blog.example").is_err());
        assert!(same_blog("https://b.example", "b.example/"));
        assert!(same_blog(
            "http://b.example:8080/x",
            "http://b.example:8080/x/"
        ));
        assert!(!same_blog("http://b.example:8080", "http://b.example:8081"));
        assert_eq!(
            host_port(&blog_url("http://localhost:8080").unwrap()),
            "localhost:8080"
        );
    }
}
