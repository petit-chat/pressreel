//! `state.db`: what was seen, so a scan writes only new videos. The batches
//! are the output; this file is never needed to read them.
//!
//! Safe against a kill at any point: each page of a listing is saved in one
//! transaction (its posts, videos and the page reached), and a batch is
//! named in the database before its file is written, so it is written again
//! after a crash, never lost and never split.

use std::collections::HashMap;
use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};

use crate::batch::{FoundBy, Line};
use crate::finder::Tier2;

pub type Result<T> = std::result::Result<T, String>;

fn err(e: rusqlite::Error) -> String {
    format!("state.db: {e}")
}

/// The schema's version, in `PRAGMA user_version`: a database written by a
/// newer pressreel is refused, not misread.
const VERSION: i64 = 1;

const SCHEMA: &str = "
CREATE TABLE blogs (
    id INTEGER PRIMARY KEY,
    url TEXT NOT NULL UNIQUE,
    -- The source in use ('api' or 'rss'), and why the API was not used
    -- (for 'api': how it answers, '/wp-json/' or '/?rest_route=').
    source TEXT NOT NULL DEFAULT '',
    why TEXT NOT NULL DEFAULT '',
    api_checked_at INTEGER NOT NULL DEFAULT 0,
    tier2 TEXT NOT NULL DEFAULT '{}',
    last_scan_at INTEGER,
    last_result TEXT NOT NULL DEFAULT ''
);
-- Progress through each listing (media, posts, pages, feed, sitemaps).
CREATE TABLE listings (
    blog_id INTEGER NOT NULL REFERENCES blogs(id),
    name TEXT NOT NULL,
    -- The next page of the history; NULL once it is all read.
    history_page INTEGER,
    etag TEXT NOT NULL DEFAULT '',
    last_modified TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (blog_id, name)
);
CREATE TABLE posts (
    id INTEGER PRIMARY KEY,
    blog_id INTEGER NOT NULL REFERENCES blogs(id),
    key TEXT NOT NULL,
    url TEXT NOT NULL,
    title TEXT NOT NULL DEFAULT '',
    published TEXT NOT NULL DEFAULT '',
    source TEXT NOT NULL,
    -- What to retry from: the post's images and linked videos (JSON).
    images TEXT NOT NULL DEFAULT '[]',
    videos TEXT NOT NULL DEFAULT '[]',
    read_page INTEGER NOT NULL DEFAULT 0,
    -- done: has videos; waiting: new, no video yet (retried after 1 h, 24 h);
    -- failed: network trouble (retried); closed: nothing to find.
    state TEXT NOT NULL CHECK (state IN ('done', 'waiting', 'failed', 'closed')),
    attempts INTEGER NOT NULL DEFAULT 0,
    failures INTEGER NOT NULL DEFAULT 0,
    next_at INTEGER,
    error TEXT NOT NULL DEFAULT '',
    UNIQUE (blog_id, key)
);
CREATE INDEX posts_url ON posts (blog_id, url);
CREATE INDEX posts_due ON posts (blog_id, next_at) WHERE next_at IS NOT NULL;
-- Media library items already read.
CREATE TABLE media (
    blog_id INTEGER NOT NULL REFERENCES blogs(id),
    id INTEGER NOT NULL,
    PRIMARY KEY (blog_id, id)
);
-- Every video found, once. `batch` is set when it is given to a batch.
CREATE TABLE videos (
    id TEXT PRIMARY KEY,
    blog_id INTEGER NOT NULL REFERENCES blogs(id),
    video_url TEXT NOT NULL,
    post_key TEXT,
    image_url TEXT,
    format TEXT NOT NULL DEFAULT '',
    size INTEGER,
    source TEXT NOT NULL,
    rule TEXT,
    tier INTEGER,
    published TEXT NOT NULL DEFAULT '',
    found_at INTEGER NOT NULL,
    batch TEXT
);
CREATE INDEX videos_post ON videos (blog_id, post_key);
CREATE INDEX videos_batch ON videos (batch);
CREATE TABLE batches (
    name TEXT PRIMARY KEY,
    blog_id INTEGER NOT NULL REFERENCES blogs(id),
    written INTEGER NOT NULL DEFAULT 0
);
-- Videos found per guess rule, so a blog's best rule is tried first.
CREATE TABLE rules (
    blog_id INTEGER NOT NULL REFERENCES blogs(id),
    tier INTEGER NOT NULL,
    rule TEXT NOT NULL,
    found INTEGER NOT NULL,
    PRIMARY KEY (blog_id, tier, rule)
);
";

pub struct State {
    conn: Connection,
}

#[derive(Clone, Debug, Default)]
pub struct BlogRow {
    pub id: i64,
    pub source: String,
    pub why: String,
    pub api_checked_at: i64,
    pub tier2: Tier2,
    pub last_scan_at: Option<i64>,
    pub last_result: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ListingRow {
    pub history_page: Option<usize>,
    pub etag: String,
    pub last_modified: String,
}

/// A post as stored.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PostRow {
    pub key: String,
    pub url: String,
    pub title: String,
    pub published: String,
    pub source: String,
    pub images: Vec<String>,
    pub videos: Vec<String>,
    pub read_page: bool,
    pub state: &'static str,
    pub attempts: i64,
    pub failures: i64,
    pub next_at: Option<i64>,
    pub error: String,
}

/// A video as found, before it is given to a batch.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Video {
    pub url: String,
    pub post_key: Option<String>,
    pub image_url: Option<String>,
    pub format: String,
    pub size: Option<u64>,
    pub source: String,
    pub rule: Option<String>,
    pub tier: Option<u8>,
    pub published: String,
}

impl State {
    pub fn open(path: &Path) -> Result<State> {
        let conn = Connection::open(path).map_err(err)?;
        State::setup(conn)
    }

    /// For `scan --stdout` and the tests: nothing is stored.
    pub fn memory() -> Result<State> {
        State::setup(Connection::open_in_memory().map_err(err)?)
    }

    fn setup(conn: Connection) -> Result<State> {
        // WAL: `status` can read while a scan writes. A second process waits
        // for the write lock instead of failing at once.
        conn.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 10000;",
        )
        .map_err(err)?;
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .map_err(err)?;
        match version {
            0 => conn
                .execute_batch(&format!(
                    "BEGIN; {SCHEMA} PRAGMA user_version = {VERSION}; COMMIT;"
                ))
                .map_err(err)?,
            VERSION => {}
            v => {
                return Err(format!(
                    "state.db was written by a newer pressreel (schema {v}); update pressreel"
                ));
            }
        }
        Ok(State { conn })
    }

    /// Runs `f` in one transaction: all of it is saved, or none.
    pub fn atomic<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        self.conn.execute_batch("BEGIN IMMEDIATE").map_err(err)?;
        match f() {
            Ok(v) => {
                self.conn.execute_batch("COMMIT").map_err(err)?;
                Ok(v)
            }
            Err(e) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(e)
            }
        }
    }

    // --- Blogs ---------------------------------------------------------------

    /// The blog's row, created on first use.
    pub fn blog(&self, url: &str) -> Result<BlogRow> {
        self.conn
            .execute("INSERT OR IGNORE INTO blogs (url) VALUES (?1)", [url])
            .map_err(err)?;
        self.conn
            .query_row(
                "SELECT id, source, why, api_checked_at, tier2, last_scan_at, last_result
                 FROM blogs WHERE url = ?1",
                [url],
                |r| {
                    let tier2: String = r.get(4)?;
                    Ok(BlogRow {
                        id: r.get(0)?,
                        source: r.get(1)?,
                        why: r.get(2)?,
                        api_checked_at: r.get(3)?,
                        // Written by this code only; a bad value just restarts the learning.
                        tier2: serde_json::from_str(&tier2).unwrap_or_default(),
                        last_scan_at: r.get(5)?,
                        last_result: r.get(6)?,
                    })
                },
            )
            .map_err(err)
    }

    pub fn known_blog(&self, url: &str) -> Result<Option<BlogRow>> {
        let exists: Option<i64> = self
            .conn
            .query_row("SELECT id FROM blogs WHERE url = ?1", [url], |r| r.get(0))
            .optional()
            .map_err(err)?;
        exists.map(|_| self.blog(url)).transpose()
    }

    pub fn set_source(&self, blog: i64, source: &str, why: &str, checked_at: i64) -> Result<()> {
        self.conn
            .execute(
                "UPDATE blogs SET source = ?2, why = ?3, api_checked_at = ?4 WHERE id = ?1",
                params![blog, source, why, checked_at],
            )
            .map(drop)
            .map_err(err)
    }

    pub fn scanned(&self, blog: i64, at: i64, result: &str) -> Result<()> {
        self.conn
            .execute(
                "UPDATE blogs SET last_scan_at = ?2, last_result = ?3 WHERE id = ?1",
                params![blog, at, result],
            )
            .map(drop)
            .map_err(err)
    }

    // --- Listings ------------------------------------------------------------

    /// None: never read.
    pub fn listing(&self, blog: i64, name: &str) -> Result<Option<ListingRow>> {
        self.conn
            .query_row(
                "SELECT history_page, etag, last_modified FROM listings WHERE blog_id = ?1 AND name = ?2",
                params![blog, name],
                |r| {
                    Ok(ListingRow {
                        history_page: r.get::<_, Option<i64>>(0)?.map(|p| p as usize),
                        etag: r.get(1)?,
                        last_modified: r.get(2)?,
                    })
                },
            )
            .optional()
            .map_err(err)
    }

    pub fn set_listing(&self, blog: i64, name: &str, row: &ListingRow) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO listings (blog_id, name, history_page, etag, last_modified)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (blog_id, name) DO UPDATE SET history_page = ?3, etag = ?4, last_modified = ?5",
                params![blog, name, row.history_page.map(|p| p as i64), row.etag, row.last_modified],
            )
            .map(drop)
            .map_err(err)
    }

    pub fn listings(&self, blog: i64) -> Result<Vec<(String, Option<usize>)>> {
        let mut st = self
            .conn
            .prepare("SELECT name, history_page FROM listings WHERE blog_id = ?1 ORDER BY rowid")
            .map_err(err)?;
        st.query_map([blog], |r| {
            Ok((r.get(0)?, r.get::<_, Option<i64>>(1)?.map(|p| p as usize)))
        })
        .map_err(err)?
        .collect::<std::result::Result<_, _>>()
        .map_err(err)
    }

    // --- Posts and media -----------------------------------------------------

    /// Seen before, under its key or its address (another source may give
    /// the same post another key).
    pub fn is_known_post(&self, blog: i64, key: &str, url: &str) -> Result<bool> {
        self.conn
            .query_row(
                // Two EXISTS, not one with OR: SQLite then uses both
                // indexes; with OR it reads every post of the blog, once per
                // listed post (quadratic over a history import).
                "SELECT EXISTS (SELECT 1 FROM posts WHERE blog_id = ?1 AND key = ?2)
                     OR EXISTS (SELECT 1 FROM posts WHERE blog_id = ?1 AND url = ?3)",
                params![blog, key, url],
                |r| r.get(0),
            )
            .map_err(err)
    }

    pub fn is_known_media(&self, blog: i64, id: u64) -> Result<bool> {
        self.conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM media WHERE blog_id = ?1 AND id = ?2)",
                params![blog, id as i64],
                |r| r.get(0),
            )
            .map_err(err)
    }

    pub fn add_media(&self, blog: i64, id: u64) -> Result<()> {
        self.conn
            .execute(
                "INSERT OR IGNORE INTO media (blog_id, id) VALUES (?1, ?2)",
                params![blog, id as i64],
            )
            .map(drop)
            .map_err(err)
    }

    /// Inserts or updates a post (by key).
    pub fn save_post(&self, blog: i64, p: &PostRow) -> Result<()> {
        let json = |v: &Vec<String>| serde_json::to_string(v).unwrap_or_else(|_| "[]".into());
        self.conn
            .execute(
                "INSERT INTO posts (blog_id, key, url, title, published, source, images, videos,
                                    read_page, state, attempts, failures, next_at, error)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
                 ON CONFLICT (blog_id, key) DO UPDATE SET url = ?3, title = ?4, published = ?5,
                    images = ?7, videos = ?8, read_page = ?9, state = ?10, attempts = ?11,
                    failures = ?12, next_at = ?13, error = ?14",
                params![
                    blog,
                    p.key,
                    p.url,
                    p.title,
                    p.published,
                    p.source,
                    json(&p.images),
                    json(&p.videos),
                    p.read_page,
                    p.state,
                    p.attempts,
                    p.failures,
                    p.next_at,
                    p.error
                ],
            )
            .map(drop)
            .map_err(err)
    }

    /// Posts to try again now: no video yet, or network trouble.
    pub fn due_posts(&self, blog: i64, now: i64) -> Result<Vec<PostRow>> {
        let mut st = self
            .conn
            .prepare(
                "SELECT key, url, title, published, source, images, videos, read_page, state,
                        attempts, failures, next_at, error
                 FROM posts WHERE blog_id = ?1 AND state IN ('waiting', 'failed') AND next_at <= ?2
                 ORDER BY next_at",
            )
            .map_err(err)?;
        st.query_map(params![blog, now], |r| {
            let list = |s: String| serde_json::from_str(&s).unwrap_or_default();
            Ok(PostRow {
                key: r.get(0)?,
                url: r.get(1)?,
                title: r.get(2)?,
                published: r.get(3)?,
                source: r.get(4)?,
                images: list(r.get(5)?),
                videos: list(r.get(6)?),
                read_page: r.get(7)?,
                state: if r.get::<_, String>(8)? == "failed" {
                    "failed"
                } else {
                    "waiting"
                },
                attempts: r.get(9)?,
                failures: r.get(10)?,
                next_at: r.get(11)?,
                error: r.get(12)?,
            })
        })
        .map_err(err)?
        .collect::<std::result::Result<_, _>>()
        .map_err(err)
    }

    /// Forgets how far a blog was read and every post and library item seen,
    /// so the next scan reads it all again. The videos found, the batches
    /// and the learned rules stay: nothing already found comes back as new.
    pub fn forget_history(&self, blog: i64) -> Result<()> {
        self.conn
            .execute_batch(&format!(
                "BEGIN IMMEDIATE;
                 DELETE FROM listings WHERE blog_id = {blog};
                 DELETE FROM posts WHERE blog_id = {blog};
                 DELETE FROM media WHERE blog_id = {blog};
                 COMMIT;"
            ))
            .map_err(err)
    }

    /// Forgets the blog entirely, the videos found included: the next scan
    /// is a first scan, and every video is new again. The files in inbox/
    /// and done/ are not touched.
    pub fn forget_blog(&self, blog: i64) -> Result<()> {
        self.conn
            .execute_batch(&format!(
                "BEGIN IMMEDIATE;
                 DELETE FROM listings WHERE blog_id = {blog};
                 DELETE FROM posts WHERE blog_id = {blog};
                 DELETE FROM media WHERE blog_id = {blog};
                 DELETE FROM videos WHERE blog_id = {blog};
                 DELETE FROM batches WHERE blog_id = {blog};
                 DELETE FROM rules WHERE blog_id = {blog};
                 DELETE FROM blogs WHERE id = {blog};
                 COMMIT;"
            ))
            .map_err(err)
    }

    /// Puts the posts closed with "no video found" back in the retry queue,
    /// due now; `attempts` set so one more miss closes them again.
    pub fn retry_missed(&self, blog: i64, attempts: i64) -> Result<usize> {
        self.conn
            .execute(
                "UPDATE posts SET state = 'waiting', next_at = 0, attempts = ?2, error = ''
                 WHERE blog_id = ?1 AND state = 'closed' AND error = 'no video found'",
                params![blog, attempts],
            )
            .map_err(err)
    }

    /// Post counts by state.
    pub fn post_counts(&self, blog: i64) -> Result<HashMap<String, i64>> {
        let mut st = self
            .conn
            .prepare("SELECT state, COUNT(*) FROM posts WHERE blog_id = ?1 GROUP BY state")
            .map_err(err)?;
        st.query_map([blog], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(err)?
            .collect::<std::result::Result<_, _>>()
            .map_err(err)
    }

    /// Posts with no video (closed or still waiting), newest first, with
    /// why: for `status --missed`, then `probe`.
    pub fn missed(&self, blog: i64) -> Result<Vec<(String, String)>> {
        let mut st = self
            .conn
            .prepare(
                "SELECT url, CASE state WHEN 'waiting' THEN 'no video yet, tried again later' ELSE error END
                 FROM posts WHERE blog_id = ?1 AND state IN ('closed', 'waiting')
                 ORDER BY published DESC, id DESC",
            )
            .map_err(err)?;
        st.query_map([blog], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(err)?
            .collect::<std::result::Result<_, _>>()
            .map_err(err)
    }

    /// The latest network trouble of a blog's posts, for `status`.
    pub fn last_error(&self, blog: i64) -> Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT error FROM posts WHERE blog_id = ?1 AND state = 'failed' ORDER BY next_at DESC LIMIT 1",
                [blog],
                |r| r.get(0),
            )
            .optional()
            .map_err(err)
    }

    // --- Videos --------------------------------------------------------------

    /// Records a video; false if it was already known (from any source or
    /// post). A video from the media library also completes a post that
    /// was still waiting for one.
    pub fn add_video(&self, blog: i64, v: &Video, now: i64) -> Result<bool> {
        let n = self
            .conn
            .execute(
                "INSERT OR IGNORE INTO videos (id, blog_id, video_url, post_key, image_url, format,
                                               size, source, rule, tier, published, found_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    crate::batch::id(&v.url),
                    blog,
                    v.url,
                    v.post_key,
                    v.image_url,
                    v.format,
                    v.size.map(|s| s as i64),
                    v.source,
                    v.rule,
                    v.tier,
                    v.published,
                    now
                ],
            )
            .map_err(err)?;
        if let Some(k) = &v.post_key {
            self.conn
                .execute(
                    "UPDATE posts SET state = 'done', next_at = NULL WHERE blog_id = ?1 AND key = ?2 AND state = 'waiting'",
                    params![blog, k],
                )
                .map_err(err)?;
        }
        Ok(n == 1)
    }

    pub fn has_videos(&self, blog: i64, post_key: &str) -> Result<bool> {
        self.conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM videos WHERE blog_id = ?1 AND post_key = ?2)",
                params![blog, post_key],
                |r| r.get(0),
            )
            .map_err(err)
    }

    /// Video counts by source, for `status`.
    pub fn video_counts(&self, blog: i64) -> Result<Vec<(String, i64)>> {
        let mut st = self
            .conn
            .prepare("SELECT source, COUNT(*) FROM videos WHERE blog_id = ?1 GROUP BY source ORDER BY 2 DESC")
            .map_err(err)?;
        st.query_map([blog], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(err)?
            .collect::<std::result::Result<_, _>>()
            .map_err(err)
    }

    // --- Batches -------------------------------------------------------------

    /// Gives every video of the blog not yet in a batch to batch `name`.
    /// Returns how many: none, no batch.
    pub fn assign_batch(&self, blog: i64, name: &str) -> Result<usize> {
        self.atomic(|| {
            let n = self
                .conn
                .execute(
                    "UPDATE videos SET batch = ?2 WHERE blog_id = ?1 AND batch IS NULL",
                    params![blog, name],
                )
                .map_err(err)?;
            if n > 0 {
                self.conn
                    .execute(
                        "INSERT INTO batches (name, blog_id) VALUES (?1, ?2)",
                        params![name, blog],
                    )
                    .map_err(err)?;
            }
            Ok(n)
        })
    }

    pub fn batch_exists(&self, name: &str) -> Result<bool> {
        self.conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM batches WHERE name = ?1)",
                [name],
                |r| r.get(0),
            )
            .map_err(err)
    }

    /// Batches named but whose file may not be written (a crash in between).
    pub fn unwritten_batches(&self) -> Result<Vec<String>> {
        let mut st = self
            .conn
            .prepare("SELECT name FROM batches WHERE written = 0 ORDER BY name")
            .map_err(err)?;
        st.query_map([], |r| r.get(0))
            .map_err(err)?
            .collect::<std::result::Result<_, _>>()
            .map_err(err)
    }

    pub fn batch_written(&self, name: &str) -> Result<()> {
        self.conn
            .execute("UPDATE batches SET written = 1 WHERE name = ?1", [name])
            .map(drop)
            .map_err(err)
    }

    /// The lines of a batch (`Some(name)`), or of a blog's videos in no batch
    /// yet (`None`, for `--stdout`), oldest post first. The post's address,
    /// title and date come from the post when it is known.
    pub fn lines(&self, blog: i64, batch: Option<&str>) -> Result<Vec<Line>> {
        let mut st = self
            .conn
            .prepare(
                "SELECT v.video_url, p.url, p.title, COALESCE(NULLIF(p.published, ''), v.published),
                        v.image_url, v.format, v.size, v.source, v.rule, v.tier
                 FROM videos v LEFT JOIN posts p ON p.blog_id = v.blog_id AND p.key = v.post_key
                 WHERE v.blog_id = ?1 AND v.batch IS ?2
                 ORDER BY 4, v.found_at, v.video_url",
            )
            .map_err(err)?;
        st.query_map(params![blog, batch], |r| {
            let url: String = r.get(0)?;
            Ok(Line {
                id: crate::batch::id(&url),
                video_url: url,
                post_url: r.get(1)?,
                post_title: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                published: r.get(3)?,
                image_url: r.get(4)?,
                format: r.get(5)?,
                size: r.get::<_, Option<i64>>(6)?.map(|s| s as u64),
                found_by: FoundBy {
                    source: r.get(7)?,
                    rule: r.get(8)?,
                    tier: r.get(9)?,
                },
            })
        })
        .map_err(err)?
        .collect::<std::result::Result<_, _>>()
        .map_err(err)
    }

    pub fn batch_blog(&self, name: &str) -> Result<i64> {
        self.conn
            .query_row("SELECT blog_id FROM batches WHERE name = ?1", [name], |r| {
                r.get(0)
            })
            .map_err(err)
    }

    // --- Learning ------------------------------------------------------------

    pub fn learned(&self, blog: i64) -> Result<HashMap<(u8, String), u64>> {
        let mut st = self
            .conn
            .prepare("SELECT tier, rule, found FROM rules WHERE blog_id = ?1")
            .map_err(err)?;
        st.query_map([blog], |r| {
            Ok(((r.get(0)?, r.get(1)?), r.get::<_, i64>(2)? as u64))
        })
        .map_err(err)?
        .collect::<std::result::Result<_, _>>()
        .map_err(err)
    }

    /// Saves what the finder learned during a page.
    pub fn save_learning(
        &self,
        blog: i64,
        found: &[((u8, String), u64)],
        tier2: Tier2,
    ) -> Result<()> {
        for ((tier, rule), n) in found {
            self.conn
                .execute(
                    "INSERT INTO rules (blog_id, tier, rule, found) VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT (blog_id, tier, rule) DO UPDATE SET found = found + ?4",
                    params![blog, tier, rule, *n as i64],
                )
                .map_err(err)?;
        }
        let t = serde_json::to_string(&tier2).unwrap_or_else(|_| "{}".into());
        self.conn
            .execute(
                "UPDATE blogs SET tier2 = ?2 WHERE id = ?1",
                params![blog, t],
            )
            .map(drop)
            .map_err(err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn post(key: &str, state: &'static str) -> PostRow {
        PostRow {
            key: key.into(),
            url: format!("https://b.example/{key}/"),
            title: format!("Post {key}"),
            published: format!("2026-12-0{key}T09:00:00Z"),
            source: "api-content".into(),
            state,
            ..PostRow::default()
        }
    }

    #[test]
    fn forget_history_keeps_the_videos() {
        let s = State::memory().unwrap();
        let id = s.blog("https://b.example/").unwrap().id;
        s.save_post(id, &post("1", "closed")).unwrap();
        s.add_video(id, &video("https://b.example/a.mp4", Some("1")), 0)
            .unwrap();
        s.forget_history(id).unwrap();
        assert!(!s.is_known_post(id, "1", "").unwrap());
        assert!(
            !s.add_video(id, &video("https://b.example/a.mp4", Some("1")), 0)
                .unwrap(),
            "not new again"
        );
    }

    #[test]
    fn forget_blog_forgets_the_videos_too() {
        let s = State::memory().unwrap();
        let id = s.blog("https://b.example/").unwrap().id;
        let other = s.blog("https://o.example/").unwrap().id;
        s.add_video(id, &video("https://b.example/a.mp4", None), 0)
            .unwrap();
        s.add_video(other, &video("https://o.example/a.mp4", None), 0)
            .unwrap();
        s.forget_blog(id).unwrap();
        assert!(s.known_blog("https://b.example/").unwrap().is_none());
        assert!(
            !s.add_video(other, &video("https://o.example/a.mp4", None), 0)
                .unwrap(),
            "other blogs kept"
        );
        let id = s.blog("https://b.example/").unwrap().id;
        assert!(
            s.add_video(id, &video("https://b.example/a.mp4", None), 0)
                .unwrap(),
            "new again"
        );
    }

    #[test]
    fn missed_posts_newest_first_with_why() {
        let s = State::memory().unwrap();
        let id = s.blog("https://b.example/").unwrap().id;
        let mut closed = post("1", "closed");
        closed.error = "no video found".into();
        for p in [closed, post("2", "done"), post("3", "waiting")] {
            s.save_post(id, &p).unwrap();
        }
        assert_eq!(
            s.missed(id).unwrap(),
            [
                (
                    "https://b.example/3/".into(),
                    "no video yet, tried again later".into()
                ),
                ("https://b.example/1/".into(), "no video found".into()),
            ]
        );
    }

    fn video(url: &str, post: Option<&str>) -> Video {
        Video {
            url: url.into(),
            post_key: post.map(String::from),
            format: "mp4".into(),
            source: "api-media".into(),
            published: "2026-12-29T00:00:00Z".into(),
            ..Video::default()
        }
    }

    #[test]
    fn a_video_is_one_line_and_gets_its_post() {
        let s = State::memory().unwrap();
        let b = s.blog("https://b.example").unwrap().id;
        assert_eq!(s.blog("https://b.example").unwrap().id, b, "created once");
        assert!(
            s.add_video(b, &video("https://b.example/a.mp4", Some("2")), 1)
                .unwrap()
        );
        assert!(
            !s.add_video(b, &video("https://b.example/a.mp4", Some("3")), 2)
                .unwrap()
        );
        s.add_video(b, &video("https://b.example/loose.mp4", None), 3)
            .unwrap();
        s.save_post(b, &post("2", "done")).unwrap();
        let lines = s.lines(b, None).unwrap();
        assert_eq!(lines.len(), 2);
        let a = lines
            .iter()
            .find(|l| l.video_url.ends_with("a.mp4"))
            .unwrap();
        assert_eq!(a.post_url.as_deref(), Some("https://b.example/2/"));
        assert_eq!(
            a.published, "2026-12-02T09:00:00Z",
            "the post's date, not the upload's"
        );
        let loose = lines
            .iter()
            .find(|l| l.video_url.ends_with("loose.mp4"))
            .unwrap();
        assert_eq!(
            (loose.post_url.as_deref(), loose.published.as_str()),
            (None, "2026-12-29T00:00:00Z")
        );
        assert!(
            s.is_known_post(b, "2", "x").unwrap()
                && s.is_known_post(b, "x", "https://b.example/2/").unwrap()
        );
    }

    #[test]
    fn a_library_video_completes_a_waiting_post() {
        let s = State::memory().unwrap();
        let b = s.blog("https://b.example").unwrap().id;
        s.save_post(
            b,
            &PostRow {
                next_at: Some(10),
                ..post("4", "waiting")
            },
        )
        .unwrap();
        assert_eq!(s.due_posts(b, 10).unwrap().len(), 1);
        s.add_video(b, &video("https://b.example/late.mp4", Some("4")), 5)
            .unwrap();
        assert!(s.due_posts(b, 10).unwrap().is_empty());
        assert_eq!(s.post_counts(b).unwrap()["done"], 1);
    }

    #[test]
    fn batches_take_each_video_once() {
        let s = State::memory().unwrap();
        let b = s.blog("https://b.example").unwrap().id;
        s.add_video(b, &video("https://b.example/a.mp4", None), 1)
            .unwrap();
        assert_eq!(s.assign_batch(b, "one.jsonl").unwrap(), 1);
        assert_eq!(s.assign_batch(b, "two.jsonl").unwrap(), 0);
        assert!(!s.batch_exists("two.jsonl").unwrap());
        assert_eq!(s.unwritten_batches().unwrap(), ["one.jsonl"]);
        assert_eq!(s.lines(b, Some("one.jsonl")).unwrap().len(), 1);
        assert!(s.lines(b, None).unwrap().is_empty());
        s.batch_written("one.jsonl").unwrap();
        assert!(s.unwritten_batches().unwrap().is_empty());
    }

    #[test]
    fn a_failed_transaction_saves_nothing() {
        let s = State::memory().unwrap();
        let b = s.blog("https://b.example").unwrap().id;
        let r: Result<()> = s.atomic(|| {
            s.add_media(b, 7)?;
            Err("killed".into())
        });
        assert!(r.is_err());
        assert!(!s.is_known_media(b, 7).unwrap());
    }

    #[test]
    fn learning_and_listings_are_kept() {
        let dir = std::env::temp_dir().join(format!("pressreel-state-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.db");
        {
            let s = State::open(&path).unwrap();
            let b = s.blog("https://b.example").unwrap().id;
            let t = Tier2 {
                base_found: 3,
                ..Tier2::default()
            };
            s.save_learning(b, &[((1, "base".into()), 2)], t).unwrap();
            s.save_learning(b, &[((1, "base".into()), 1)], t).unwrap();
            let row = ListingRow {
                history_page: Some(3),
                etag: "e".into(),
                last_modified: String::new(),
            };
            s.set_listing(b, "rss", &row).unwrap();
        }
        let s = State::open(&path).unwrap();
        let b = s.blog("https://b.example").unwrap();
        assert_eq!(b.tier2.base_found, 3);
        assert_eq!(s.learned(b.id).unwrap()[&(1, "base".to_string())], 3);
        assert_eq!(
            s.listing(b.id, "rss").unwrap().unwrap().history_page,
            Some(3)
        );
        assert_eq!(s.listing(b.id, "media:video").unwrap(), None);
        drop(s);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
