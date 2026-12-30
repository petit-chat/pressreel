//! The review endpoints behind `pressreel review`: the page, the inbox's
//! batches, the decisions, and the videos passed through when the browser
//! cannot play them from the blog. Files are only ever found by name in the
//! inbox or done folder, or by video id within one: never a path from the
//! request.
//!
//! Decisions are written as you go: `done/<batch>.decisions.jsonl` and
//! `done/<batch>.kept.txt`, both rewritten whole at each decision. A batch
//! whose videos are all decided moves from the inbox to `done/`.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Map, Value, json};
use url::Url;

use crate::batch::{self, Line};
use crate::config::Paths;
use crate::finder::percent_decode;
use crate::http::{self, Client};
use crate::server::{self, Method, Request, Response};

const PAGE: &str = include_str!("../review/index.html");
const LOGIC: &str = include_str!("../review/logic.js");
const APP: &str = include_str!("../review/app.js");
const JS: &str = "text/javascript; charset=utf-8";

/// Only our own scripts; videos from anywhere the batch says.
const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'unsafe-inline'; \
                   connect-src 'self'; media-src http: https: 'self'; \
                   base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

pub struct Review {
    inbox: PathBuf,
    done: PathBuf,
    /// `pressreel review <file>`: only this batch, which stays where it is.
    only: Option<PathBuf>,
    client: Arc<Client>,
    /// One write at a time, even across processes (`start` and `review`):
    /// each rewrites whole files. An OS lock on `locks/batches.lock`.
    lock: PathBuf,
    /// The `on_kept` command and the hooks log, if set.
    on_kept: Option<(String, PathBuf)>,
    /// Every address starts with `/<token>/`: other web pages (which could
    /// load `/video/...` or `/api/...` from 127.0.0.1) and other users of
    /// this computer cannot guess it. Kept in `review-token`, readable only
    /// by you, so the address stays the same from one run to the next.
    pub token: String,
}

/// The review page's secret, created once: 128 bits from the standard
/// library's randomly keyed hasher (seeded by the system's random source).
fn token(path: &Path) -> Result<String, String> {
    if let Ok(t) = std::fs::read_to_string(path)
        && t.trim().len() == 32
    {
        return Ok(t.trim().to_string());
    }
    use std::hash::{BuildHasher, Hasher};
    let half = || {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        );
        h.finish()
    };
    let t = format!("{:016x}{:016x}", half(), half());
    batch::write_file(path, &t)?;
    Ok(t)
}

/// What the page sends: `decision` null takes a decision back (undo).
#[derive(Deserialize)]
struct Decide {
    batch: String,
    id: String,
    decision: Option<String>,
}

/// id → (decision, at).
pub type Decisions = HashMap<String, (String, String)>;

impl Review {
    /// `on_kept`: the command run on a finished batch's kept.txt.
    pub fn new(
        paths: &Paths,
        only: Option<PathBuf>,
        client: Arc<Client>,
        on_kept: Option<String>,
    ) -> Result<Review, String> {
        Ok(Review {
            inbox: paths.inbox.clone(),
            done: paths.done.clone(),
            only,
            client,
            lock: paths.locks.join("batches.lock"),
            on_kept: on_kept.map(|c| (c, paths.hooks_log.clone())),
            token: token(&paths.home.join("review-token"))?,
        })
    }

    /// Held while batches and decisions are written; released when dropped,
    /// or by the system if the process dies.
    fn lock(&self) -> Result<std::fs::File, String> {
        let f = crate::config::lock_file(&self.lock)?;
        f.lock()
            .map_err(|e| format!("cannot lock {}: {e}", self.lock.display()))?;
        Ok(f)
    }

    pub fn handle(&self, req: &Request) -> Response {
        let Some(path) = req
            .path
            .strip_prefix('/')
            .and_then(|p| p.strip_prefix(self.token.as_str()))
            .filter(|p| p.starts_with('/'))
        else {
            return Response::error(
                404,
                "not found: open the address pressreel printed when it started",
            );
        };
        match (req.method, path) {
            (Method::Get, "/") => {
                let mut r = Response::new(200, "text/html; charset=utf-8", PAGE);
                r.headers.push(("Content-Security-Policy", CSP.into()));
                r
            }
            (Method::Get, "/logic.js") => Response::new(200, JS, LOGIC),
            (Method::Get, "/app.js") => Response::new(200, JS, APP),
            (Method::Get, "/api/batches") => self.list(),
            (Method::Get, p) if p.starts_with("/api/batches/") => {
                self.batch(&percent_decode(&p["/api/batches/".len()..]))
            }
            (Method::Post, "/api/decisions") => self.decide(&req.body),
            // /video/<batch>/<id>: one batch read, not the whole library, on
            // every request (each seek is one).
            (Method::Get, p) if p.starts_with("/video/") => {
                match p["/video/".len()..].split_once('/') {
                    Some((name, id)) => self.video(req, &percent_decode(name), id),
                    None => Response::error(404, "not found"),
                }
            }
            _ => Response::error(404, "not found"),
        }
    }

    // --- Batches -------------------------------------------------------------

    /// Every batch this review knows: the one file, or the inbox and `done/`
    /// (undo after the last decision).
    fn files(&self) -> Vec<(String, PathBuf)> {
        match &self.only {
            Some(p) => {
                let name = p.file_name().map(|n| n.to_string_lossy().into_owned());
                name.map(|n| (n, p.clone())).into_iter().collect()
            }
            None => [&self.inbox, &self.done]
                .into_iter()
                .flat_map(|d| batches(d))
                .collect(),
        }
    }

    /// A batch by name; only names listed from those folders match.
    pub fn find(&self, name: &str) -> Option<PathBuf> {
        self.files()
            .into_iter()
            .find(|(n, _)| n == name)
            .map(|(_, p)| p)
    }

    /// Batches to review, newest first (their names start with the time).
    fn list(&self) -> Response {
        let mut files = match &self.only {
            Some(_) => self.files(),
            None => batches(&self.inbox),
        };
        files.sort_by(|a, b| b.0.cmp(&a.0));
        let list: Vec<Value> = files
            .into_iter()
            .map(|(name, path)| {
                let (count, decided) = (read_lines(&path).len(), self.decisions(&name).len());
                json!({"name": name, "count": count, "decided": decided})
            })
            .collect();
        json_response(&Value::Array(list))
    }

    fn batch(&self, name: &str) -> Response {
        let Some(path) = self.find(name) else {
            return Response::error(404, "no such batch");
        };
        let lines: Vec<Value> = read_lines(&path)
            .iter()
            .filter_map(|l| serde_json::to_value(l).ok())
            .collect();
        let decisions: Map<String, Value> = self
            .decisions(name)
            .into_iter()
            .map(|(id, (decision, at))| (id, json!({"decision": decision, "at": at})))
            .collect();
        json_response(&json!({"lines": lines, "decisions": decisions}))
    }

    // --- Decisions -----------------------------------------------------------

    /// `done/<batch>.<what>`, `what` being `decisions.jsonl` or `kept.txt`.
    fn done_file(&self, name: &str, what: &str) -> PathBuf {
        self.done
            .join(format!("{}.{what}", name.trim_end_matches(".jsonl")))
    }

    /// The decisions of a batch.
    pub fn decisions(&self, name: &str) -> Decisions {
        let text =
            std::fs::read_to_string(self.done_file(name, "decisions.jsonl")).unwrap_or_default();
        text.lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter_map(|v| {
                let field = |k: &str| Some(v.get(k)?.as_str()?.to_string());
                Some((field("id")?, (field("decision")?, field("at")?)))
            })
            .collect()
    }

    fn decide(&self, body: &[u8]) -> Response {
        let Ok(d) = serde_json::from_slice::<Decide>(body) else {
            return Response::error(400, "expected {\"batch\", \"id\", \"decision\"}");
        };
        if !matches!(d.decision.as_deref(), None | Some("keep" | "reject")) {
            return Response::error(400, "decision is keep, reject or null");
        }
        match self.record(&d.batch, &d.id, d.decision.as_deref()) {
            Ok(left) => json_response(&json!({"left": left})),
            Err((status, e)) => Response::error(status, &e),
        }
    }

    /// Your decision (None takes it back); returns the videos left. Runs
    /// `on_kept` when it finishes the batch.
    pub fn record(
        &self,
        name: &str,
        id: &str,
        decision: Option<&str>,
    ) -> Result<usize, (u16, String)> {
        let _lock = self.lock().map_err(|e| (500, e))?;
        let path = self.find(name).ok_or((404, "no such batch".to_string()))?;
        let lines = read_lines(&path);
        if !lines.iter().any(|l| l.id == id) {
            return Err((404, "no such video in this batch".into()));
        }
        let mut decisions = self.decisions(name);
        let was_done = lines.iter().all(|l| decisions.contains_key(&l.id));
        match decision {
            Some(x) => decisions.insert(id.into(), (x.into(), batch::utc(batch::now()))),
            None => decisions.remove(id),
        };
        let left = self
            .write(name, &path, &lines, &decisions)
            .map_err(|e| (500, e))?;
        if let (0, false, Some((command, log))) = (left, was_done, &self.on_kept) {
            crate::hooks::run("on_kept", command, &self.done_file(name, "kept.txt"), log);
        }
        Ok(left)
    }

    /// Rewrites the decisions and kept.txt, in the batch's order, and moves
    /// the batch to `done/` once every video is decided (back if undone).
    fn write(
        &self,
        name: &str,
        path: &Path,
        lines: &[Line],
        decisions: &Decisions,
    ) -> Result<usize, String> {
        std::fs::create_dir_all(&self.done)
            .map_err(|e| format!("cannot create {}: {e}", self.done.display()))?;
        let (mut log, mut kept) = (String::new(), String::new());
        for l in lines {
            let Some((decision, at)) = decisions.get(&l.id) else {
                continue;
            };
            let line =
                json!({"id": l.id, "video_url": l.video_url, "decision": decision, "at": at});
            log.push_str(&format!("{line}\n"));
            if decision == "keep" {
                kept.push_str(&format!("{}\n", l.video_url));
            }
        }
        batch::write_file(&self.done_file(name, "decisions.jsonl"), &log)?;
        batch::write_file(&self.done_file(name, "kept.txt"), &kept)?;
        let left = lines
            .iter()
            .filter(|l| !decisions.contains_key(&l.id))
            .count();
        if self.only.is_none() {
            let (inbox, done) = (self.inbox.join(name), self.done.join(name));
            let (from, to) = if left == 0 {
                (&inbox, &done)
            } else {
                (&done, &inbox)
            };
            if path == from.as_path() {
                std::fs::rename(from, to)
                    .map_err(|e| format!("cannot move {}: {e}", from.display()))?;
            }
        }
        Ok(left)
    }

    // --- Videos --------------------------------------------------------------

    /// A video by batch and id, through this server: for blogs that refuse
    /// to play their videos on other sites. Ranges pass through, so seeking
    /// works.
    fn video(&self, req: &Request, name: &str, id: &str) -> Response {
        let line = self
            .find(name)
            .and_then(|p| read_lines(&p).into_iter().find(|l| l.id == id));
        let Some(line) = line else {
            return Response::error(404, "no such video");
        };
        let Ok(url) = Url::parse(&line.video_url) else {
            return Response::error(404, "bad video address");
        };
        pass_through(self.client.clone(), url, req, video_type(&line.format))
    }
}

/// The batches in a folder, by file name (not their decisions files).
pub fn batches(dir: &Path) -> Vec<(String, PathBuf)> {
    std::fs::read_dir(dir)
        .map(|d| {
            d.flatten()
                .map(|e| e.path())
                .filter(|p| p.is_file() && p.extension().is_some_and(|x| x == "jsonl"))
                .filter(|p| !p.to_string_lossy().ends_with(".decisions.jsonl"))
                .filter_map(|p| Some((p.file_name()?.to_string_lossy().into_owned(), p)))
                .collect()
        })
        .unwrap_or_default()
}

pub fn read_lines(path: &Path) -> Vec<Line> {
    batch::parse(&std::fs::read_to_string(path).unwrap_or_default())
}

fn json_response(v: &Value) -> Response {
    Response::new(200, "application/json", v.to_string())
}

fn video_type(format: &str) -> &'static str {
    match format {
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "ogv" => "video/ogg",
        "hls" => "application/vnd.apple.mpegurl",
        "dash" => "application/dash+xml",
        _ => "video/mp4",
    }
}

/// Streams `url` to the browser with the client (its limits and
/// private-address guard apply), passing a plain byte range on.
pub fn pass_through(
    client: Arc<Client>,
    url: Url,
    req: &Request,
    content_type: &'static str,
) -> Response {
    let range = req.header("range").filter(|r| {
        r.strip_prefix("bytes=")
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit() || b == b'-'))
    });
    let headers: Vec<(&str, String)> = range
        .map(|r| ("Range", r.to_string()))
        .into_iter()
        .collect();
    let mut r = Response::new(200, "", Vec::new());
    r.body = server::Body::Raw(Box::new(move |out: &mut dyn Write| {
        let result = client.stream(&url, &headers, |head, body: &mut dyn Read| {
            if !matches!(head.status, 200 | 206 | 416) {
                return Err(http::Error::Network(format!(
                    "the blog answered {}",
                    head.status
                )));
            }
            let mut h = server::status_line(head.status);
            h.push_str(&format!(
                "Content-Type: {content_type}\r\nAccept-Ranges: bytes\r\n"
            ));
            if let Some(len) = head.content_length {
                h.push_str(&format!("Content-Length: {len}\r\n"));
            }
            if !head.content_range.is_empty() {
                h.push_str(&format!("Content-Range: {}\r\n", head.content_range));
            }
            h.push_str("\r\n");
            // A write error means the browser went away (seek or next video).
            Ok(out
                .write_all(h.as_bytes())
                .and_then(|()| std::io::copy(body, out).map(drop))
                .is_ok())
        });
        match result {
            Ok(_) => Ok(()),
            Err(e) => server::write_response(out, Response::error(502, &e.to_string())),
        }
    }));
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::{MP4, Mock, Resp};

    struct Home {
        dir: PathBuf,
        review: Review,
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn line(n: u32, base: &str) -> String {
        let url = format!("{base}/v{n}.mp4");
        format!(
            r#"{{"id":"{}","video_url":"{url}","format":"mp4"}}"#,
            batch::id(&url)
        )
    }

    fn home(name: &str, base: &str) -> Home {
        let dir =
            std::env::temp_dir().join(format!("pressreel-review-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for d in ["inbox", "done"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        let older: String = (1..=2).map(|n| line(n, base) + "\n").collect();
        std::fs::write(dir.join("inbox/20261201T000000Z-b.jsonl"), older).unwrap();
        std::fs::write(
            dir.join("inbox/20261229T000000Z-b.jsonl"),
            line(3, base) + "\n",
        )
        .unwrap();
        let client = Arc::new(Client::new(http::Limits::default(), Vec::new()));
        let review = Review::new(&Paths::at(dir.clone()), None, client, None).unwrap();
        Home { dir, review }
    }

    fn get(r: &Review, path: &str) -> Response {
        r.handle(&Request {
            method: Method::Get,
            path: format!("/{}{path}", r.token),
            headers: Vec::new(),
            body: Vec::new(),
        })
    }

    fn post(r: &Review, body: &str) -> Response {
        r.handle(&Request {
            method: Method::Post,
            path: format!("/{}/api/decisions", r.token),
            headers: Vec::new(),
            body: body.as_bytes().to_vec(),
        })
    }

    #[test]
    fn only_the_token_address_answers() {
        let h = home("token", "https://b.example");
        assert_eq!(get(&h.review, "/").status, 200);
        let bare = |path: &str| {
            h.review
                .handle(&Request {
                    method: Method::Get,
                    path: path.into(),
                    headers: Vec::new(),
                    body: Vec::new(),
                })
                .status
        };
        for path in ["/", "/api/batches", "/video/x/y", "/x/api/batches"] {
            assert_eq!(bare(path), 404, "{path}");
        }
        assert_eq!(bare(&format!("/{}", h.review.token)), 404, "no slash");
        // The same token next time: the address can be bookmarked.
        let again = Review::new(
            &Paths::at(h.dir.clone()),
            None,
            Arc::new(Client::new(http::Limits::default(), Vec::new())),
            None,
        )
        .unwrap();
        assert_eq!(again.token, h.review.token);
        assert_eq!(h.review.token.len(), 32);
    }

    fn body(r: Response) -> (u16, Value) {
        let server::Body::Bytes(b) = r.body else {
            panic!("not bytes")
        };
        (
            r.status,
            serde_json::from_slice(&b).unwrap_or(Value::String(String::from_utf8_lossy(&b).into())),
        )
    }

    #[test]
    fn serves_the_page_with_its_policy() {
        let h = home("page", "https://b.example");
        let r = get(&h.review, "/");
        assert!(
            r.headers
                .iter()
                .any(|(k, v)| *k == "Content-Security-Policy" && v.contains("script-src 'self'"))
        );
        assert_eq!(
            get(&h.review, "/logic.js").content_type,
            "text/javascript; charset=utf-8"
        );
        assert_eq!(get(&h.review, "/../state.db").status, 404);
    }

    #[test]
    fn lists_batches_newest_first_and_reads_one() {
        let h = home("list", "https://b.example");
        let (_, list) = body(get(&h.review, "/api/batches"));
        assert_eq!(list[0]["name"], "20261229T000000Z-b.jsonl");
        assert_eq!(
            (list[1]["count"].as_u64(), list[1]["decided"].as_u64()),
            (Some(2), Some(0))
        );
        let (status, b) = body(get(&h.review, "/api/batches/20261201T000000Z-b.jsonl"));
        assert_eq!(status, 200);
        assert_eq!(b["lines"].as_array().unwrap().len(), 2);
        // Names only: no path, no other folder.
        for bad in ["..%2Fdone%2Fx.jsonl", "%2Fetc%2Fpasswd", "nope.jsonl"] {
            assert_eq!(
                get(&h.review, &format!("/api/batches/{bad}")).status,
                404,
                "{bad}"
            );
        }
    }

    #[test]
    fn decisions_are_saved_as_you_go_and_a_finished_batch_moves_to_done() {
        let h = home("decide", "https://b.example");
        let name = "20261201T000000Z-b.jsonl";
        let id = |n| batch::id(&format!("https://b.example/v{n}.mp4"));
        let send = |id: &str, d: &str| {
            post(
                &h.review,
                &format!(r#"{{"batch":"{name}","id":"{id}","decision":{d}}}"#),
            )
        };
        assert_eq!(body(send(&id(1), "\"keep\"")).1["left"], 1);
        let kept = std::fs::read_to_string(h.dir.join("done/20261201T000000Z-b.kept.txt")).unwrap();
        assert_eq!(kept, "https://b.example/v1.mp4\n");
        let (_, b) = body(get(&h.review, &format!("/api/batches/{name}")));
        assert_eq!(b["decisions"][id(1)]["decision"], "keep");
        // The last one: the batch leaves the inbox.
        assert_eq!(body(send(&id(2), "\"reject\"")).1["left"], 0);
        assert!(h.dir.join("done").join(name).exists() && !h.dir.join("inbox").join(name).exists());
        let log =
            std::fs::read_to_string(h.dir.join("done/20261201T000000Z-b.decisions.jsonl")).unwrap();
        let first: Value = serde_json::from_str(log.lines().next().unwrap()).unwrap();
        assert_eq!(first["decision"], "keep");
        assert_eq!(log.lines().count(), 2);
        // Undo the last one: back in the inbox, one left.
        assert_eq!(body(send(&id(2), "null")).1["left"], 1);
        assert!(h.dir.join("inbox").join(name).exists());
        assert_eq!(
            body(get(&h.review, "/api/batches"))
                .1
                .as_array()
                .unwrap()
                .len(),
            2
        );
        // Refused: unknown batch, a video of another batch, a made-up decision.
        assert_eq!(
            post(
                &h.review,
                r#"{"batch":"x.jsonl","id":"a","decision":"keep"}"#
            )
            .status,
            404
        );
        assert_eq!(send(&id(3), "\"keep\"").status, 404);
        assert_eq!(send(&id(1), "\"maybe\"").status, 400);
        assert_eq!(post(&h.review, "not json").status, 400);
    }

    #[test]
    #[cfg(unix)]
    fn on_kept_runs_once_when_a_batch_is_finished() {
        let h = home("kept", "https://b.example");
        let log = h.dir.join("hooks.log");
        let copy = h.dir.join("copy.txt");
        let command = format!("cat {{file}} >> '{}'", copy.display());
        let client = Arc::new(Client::new(http::Limits::default(), Vec::new()));
        let r = Review::new(&Paths::at(h.dir.clone()), None, client, Some(command)).unwrap();
        let name = "20261229T000000Z-b.jsonl";
        let id = batch::id("https://b.example/v3.mp4");
        let send = |d: &str| {
            post(
                &r,
                &format!(r#"{{"batch":"{name}","id":"{id}","decision":{d}}}"#),
            )
        };
        send("\"keep\"");
        // The hook reads kept.txt as it is when it runs: wait for it before
        // deciding again (a person never re-decides within microseconds).
        crate::hooks::tests::wait_for(&log, "on_kept");
        assert_eq!(
            std::fs::read_to_string(&copy).unwrap(),
            "https://b.example/v3.mp4\n"
        );
        // Deciding it again leaves it finished: `was_done`, so the hook is
        // not run again (no fixed sleep to prove an absence).
        assert_eq!(body(send("\"reject\"")).1["left"], 0);
    }

    #[test]
    fn one_file_stays_where_it_is() {
        let h = home("only", "https://b.example");
        let file = h.dir.join("mine.jsonl");
        std::fs::write(&file, line(9, "https://b.example") + "\n").unwrap();
        let client = Arc::new(Client::new(http::Limits::default(), Vec::new()));
        let r = Review::new(&Paths::at(h.dir.clone()), Some(file.clone()), client, None).unwrap();
        let (_, list) = body(get(&r, "/api/batches"));
        assert_eq!(list.as_array().unwrap().len(), 1);
        let id = batch::id("https://b.example/v9.mp4");
        let d = post(
            &r,
            &format!(r#"{{"batch":"mine.jsonl","id":"{id}","decision":"keep"}}"#),
        );
        assert_eq!(body(d).1["left"], 0);
        assert!(file.exists(), "not moved");
        assert!(h.dir.join("done/mine.kept.txt").exists());
    }

    #[test]
    fn videos_pass_through_by_id_with_ranges() {
        let m = Mock::start();
        m.set("/v1.mp4", Resp::ok("video/mp4", MP4));
        let mut h = home("video", &m.base);
        h.review.client = Arc::new(Client::new(
            http::Limits::default(),
            vec![m.host_port.clone()],
        ));
        let id = batch::id(&format!("{}/v1.mp4", m.base));
        let mut req = Request {
            method: Method::Get,
            path: format!("/{}/video/20261201T000000Z-b.jsonl/{id}", h.review.token),
            headers: vec![("Range".into(), "bytes=0-3".into())],
            body: Vec::new(),
        };
        let r = h.review.handle(&req);
        let server::Body::Raw(write) = r.body else {
            panic!("not streamed")
        };
        let mut out = Vec::new();
        write(&mut out).unwrap();
        let text = String::from_utf8_lossy(&out);
        assert!(
            text.starts_with("HTTP/1.1 206") && text.contains("Content-Range: bytes 0-3/"),
            "{text}"
        );
        assert!(out.ends_with(&MP4[..4]));
        req.path = "/video/20261201T000000Z-b.jsonl/0000000000000000".into();
        assert_eq!(h.review.handle(&req).status, 404);
    }
}
