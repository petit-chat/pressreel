//! The one scan: picks the source (REST API, else RSS), reads every listing
//! newest first, finds each new post's videos, and writes the new ones as a
//! batch. Every trigger (`scan` and the daemon) calls `scan`.
//!
//! How far a listing is read: the first time, all of it (the history),
//! saving progress after each page; after that, until a page shows a post
//! already seen. A post with no video yet is tried again after 1 h and
//! 24 h, then closed; an old post with no video is closed at once.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;

use url::Url;

use crate::batch::{self, Line};
use crate::config::{self, Source};
use crate::finder::{self, Finder, Found, Verdict};
use crate::http::Client;
use crate::source::{self, Api, Entry, Listing, Media, Post, Want};
use crate::state::{ListingRow, PostRow, State, Video};

/// After downtime, new posts are read for at most this many pages.
const MAX_CATCH_UP_PAGES: usize = 20;
/// A listing's history is read for at most this many pages (100 posts
/// each: a million posts).
const MAX_PAGES: usize = 10_000;
/// A blog whose API was closed is asked again after a week.
const API_RECHECK: i64 = 7 * 24 * 3600;
/// A blog whose API was usable is not asked again for a day.
const API_TRUST: i64 = 24 * 3600;
/// A new post with no video yet: tried again after 1 h, then 24 h.
const NO_VIDEO_RETRIES: [i64; 2] = [3600, 24 * 3600];
/// Network trouble on a post: 5 min, doubling, at most 12 h.
const RETRY_BASE: i64 = 5 * 60;
const RETRY_MAX: i64 = 12 * 3600;
/// Folder listings read in one scan at most.
const MAX_FOLDERS: usize = 2000;

#[derive(Default)]
pub struct Options {
    /// Overrides the blog's `source`.
    pub source: Option<Source>,
    /// Only the newest N posts: no history, nothing else listed.
    pub last: Option<usize>,
    /// Where batches go; None prints the lines instead (`--stdout`).
    pub inbox: Option<PathBuf>,
    /// Where the per-blog locks are; None when nothing is stored.
    pub locks: Option<PathBuf>,
    /// Read the whole history again, every post looked at anew (`--full`).
    /// The videos found stay known: only new ones go into the batch.
    pub full: bool,
    /// Try again the posts closed with "no video found" (`--missed`), from
    /// what was saved of them: after an update that guesses better.
    pub missed: bool,
}

#[derive(Debug, Default)]
pub struct Summary {
    /// "REST API (/wp-json/)" or "RSS feed (…why…)".
    pub source: String,
    pub posts: usize,
    pub lines: Vec<Line>,
    pub batch: Option<PathBuf>,
    /// Batches named before a crash and written only now (`on_batch` is
    /// owed to them too).
    pub recovered: Vec<PathBuf>,
    /// Posts that wait for a video (retried later).
    pub waiting: usize,
    /// Network trouble: those posts are retried later (exit code 2).
    pub trouble: Vec<String>,
}

/// Scans one blog, under its lock. Its result, even an error, is saved as
/// its last scan (the daemon plans the next from it); a scan refused by
/// the lock is not one.
pub fn scan(
    client: &Client,
    state: &State,
    blog: &config::Blog,
    opts: &Options,
) -> Result<Summary, String> {
    let row = state.blog(&blog.url)?;
    // Held until the end of this function, released by the system even if
    // the process is killed.
    let _lock = match &opts.locks {
        Some(dir) => Some(lock(dir, row.id).map_err(|e| format!("{}: {e}", blog.url))?),
        None => None,
    };
    if opts.full {
        state.forget_history(row.id)?;
    }
    if opts.missed {
        // Tried once more by `retry_due`, then closed again if still nothing.
        state.retry_missed(row.id, NO_VIDEO_RETRIES.len() as i64)?;
    }
    let result = Url::parse(&blog.url)
        .map_err(|e| format!("bad blog address {}: {e}", blog.url))
        .and_then(|url| {
            let mut s = Scan {
                client,
                state,
                blog,
                url,
                id: row.id,
                api: None,
                media_listed: false,
                api_trusted: false,
                page_ids: Vec::new(),
                uploads: None,
                attached: HashMap::new(),
                folders: BTreeSet::new(),
                finder: Finder::new(client, blog.deep),
                summary: Summary::default(),
            };
            s.run(opts, &row).map(|()| s.summary)
        });
    let text = match &result {
        Ok(s) => format!("{} new videos", s.lines.len()),
        Err(e) => e.clone(),
    };
    // The end of the scan: the next one is planned from it.
    state.scanned(row.id, batch::now(), &text)?;
    result
}

/// One scan of a blog at a time, even across processes: an exclusive lock
/// on `locks/blog-<id>.lock`. The system frees it when the process ends,
/// however it ends, so a killed scan never blocks the next one.
pub fn lock(dir: &std::path::Path, blog: i64) -> Result<std::fs::File, String> {
    let path = dir.join(format!("blog-{blog}.lock"));
    let f = config::lock_file(&path)?;
    match f.try_lock() {
        Ok(()) => Ok(f),
        Err(std::fs::TryLockError::WouldBlock) => {
            Err("already being scanned; try again in a moment".into())
        }
        Err(std::fs::TryLockError::Error(e)) => Err(format!("cannot lock {}: {e}", path.display())),
    }
}

struct Scan<'a> {
    client: &'a Client,
    state: &'a State,
    blog: &'a config::Blog,
    url: Url,
    id: i64,
    api: Option<Api>,
    /// The media library's videos were listed: a post needs no attachment
    /// request to find its own.
    media_listed: bool,
    /// The API was found usable within a day: its post types too.
    api_trusted: bool,
    /// The page's new API posts, whose attachments are asked together the
    /// first time one of them needs its own (one request, not one each).
    page_ids: Vec<u64>,
    attached: HashMap<u64, Vec<Media>>,
    /// The blog's uploads folder, from the first file seen in it
    /// (`finder::uploads_of`): it may be under a prefix or on a CDN.
    uploads: Option<Url>,
    /// Upload folders of the posts read in this scan, for their listings.
    folders: BTreeSet<Url>,
    finder: Finder<'a>,
    summary: Summary,
}

impl<'a> Scan<'a> {
    fn run(&mut self, opts: &Options, row: &crate::state::BlogRow) -> Result<(), String> {
        if let Some(inbox) = &opts.inbox {
            self.write_unwritten(inbox)?;
        }
        self.finder.learned = self.state.learned(self.id)?;
        self.finder.tier2 = Some(row.tier2);
        self.choose_source(opts.source.unwrap_or(self.blog.source), row)?;

        if let Some(n) = opts.last {
            self.newest(n)?;
        } else {
            let listings = match &self.api {
                Some(api) => {
                    let mut l = vec![Listing::Media("video"), Listing::Media("application")];
                    let routes = match self.api_trusted {
                        true => self.known_routes()?,
                        false => source::routes(self.client, api)?,
                    };
                    l.extend(routes.into_iter().map(Listing::Content));
                    l.push(Listing::Media("image"));
                    l
                }
                None => vec![Listing::Rss(source::find_feed(self.client, &self.url)?)],
            };
            for l in &listings {
                self.read(l)?;
                self.media_listed |= *l == Listing::Media("video");
            }
            // Sitemaps: once, for what the other sources do not list.
            let done = self
                .state
                .listing(self.id, "sitemaps")?
                .is_some_and(|r| r.history_page.is_none());
            if !done {
                let children = source::find_sitemaps(self.client, &self.url);
                self.read(&Listing::Sitemaps(children))?;
            }
            self.retry_due()?;
            self.read_folders()?;
        }

        match &opts.inbox {
            Some(inbox) => self.write_batch(inbox),
            None => {
                self.summary.lines = self.state.lines(self.id, None)?;
                Ok(())
            }
        }
    }

    /// `auto`: the REST API unless the blog closes it, then RSS, asked again
    /// weekly. Network trouble says nothing about the API: the last known
    /// choice is kept, or the scan waits.
    fn choose_source(&mut self, wanted: Source, row: &crate::state::BlogRow) -> Result<(), String> {
        let now = batch::now();
        if wanted == Source::Rss {
            self.summary.source = "RSS feed (source = \"rss\")".into();
            return Ok(());
        }
        if wanted == Source::Auto && row.source == "rss" && now - row.api_checked_at < API_RECHECK {
            self.summary.source = format!("RSS feed ({}; the API is asked again weekly)", row.why);
            return Ok(());
        }
        // Found usable within a day: not asked again (its index can be
        // 1 MB). A firewall that closed it since shows within a day.
        if row.source == "api"
            && now - row.api_checked_at < API_TRUST
            && let Some(api) = Api::known(&self.url, &row.why)
        {
            self.summary.source = format!("REST API ({})", api.describe());
            self.api = Some(api);
            self.api_trusted = true;
            return Ok(());
        }
        match source::usable_api(self.client, &self.url) {
            Ok(Ok(api)) => {
                self.summary.source = format!("REST API ({})", api.describe());
                self.state.set_source(self.id, "api", api.describe(), now)?;
                self.api = Some(api);
                Ok(())
            }
            Ok(Err(why)) if wanted == Source::Auto => {
                self.summary.source = format!("RSS feed ({why})");
                self.state.set_source(self.id, "rss", &why, now)
            }
            Ok(Err(why)) => Err(format!(
                "{why}. Set source = \"auto\" or \"rss\" for this blog, or use --source rss, to read its feed instead."
            )),
            // The API failed for now: the feed this time, the API asked again
            // at the next scan.
            Err(e) if wanted == Source::Auto => {
                self.summary.source = format!("RSS feed (the API could not be asked: {e})");
                Ok(())
            }
            Err(e) => Err(format!("{e}. Nothing was read; try again later.")),
        }
    }

    /// The content routes read before (posts and pages at least): a custom
    /// type added since is found at the daily check of the API.
    fn known_routes(&self) -> Result<Vec<String>, String> {
        let mut routes = vec!["wp/v2/posts".to_string(), "wp/v2/pages".to_string()];
        for (name, _) in self.state.listings(self.id)? {
            if let Some(r) = name.strip_prefix("content:")
                && !routes.iter().any(|x| x == r)
            {
                routes.push(r.into());
            }
        }
        Ok(routes)
    }

    // --- Listings ------------------------------------------------------------

    /// Reads a listing as far as needed (see the module comment).
    fn read(&mut self, listing: &Listing) -> Result<(), String> {
        let name = listing.name();
        let saved = self.state.listing(self.id, &name)?;
        let mut row = saved.clone().unwrap_or(ListingRow {
            history_page: Some(1),
            ..ListingRow::default()
        });
        let first_time = saved.is_none();
        // New entries first (skipped while nothing was ever read, and for
        // the sitemaps, which are read once).
        if !first_time && !matches!(listing, Listing::Sitemaps(_)) {
            let mut prev_first = String::new();
            for page in 1..=MAX_CATCH_UP_PAGES {
                // An API listing: its ids first, then only the new posts.
                if page == 1
                    && let Some(new) = self.news(listing)?
                {
                    if !new.is_empty() {
                        let entries = self.posts_by_id(listing, &new)?;
                        self.page(&entries, true)?;
                    }
                    break;
                }
                let f = self.fetch(listing, page, &row)?;
                if page == 1 {
                    (row.etag, row.last_modified) = (f.etag.clone(), f.last_modified.clone());
                }
                let first = first_key(&f.entries);
                let repeated = page > 1 && first == prev_first;
                prev_first = first;
                let known = if repeated {
                    true
                } else {
                    self.page(&f.entries, true)?
                };
                self.state.set_listing(self.id, &name, &row)?;
                if known || f.last || f.unchanged {
                    break;
                }
            }
        }
        // Then the history, page after page, each saved with its posts.
        let mut prev_first = String::new();
        while let Some(page) = row.history_page {
            let f = self.fetch(listing, page, &row)?;
            let first = first_key(&f.entries);
            // Some sites ignore `?paged` and send page 1 again.
            let repeated = page > 1 && !first.is_empty() && first == prev_first;
            prev_first = first;
            let mut next = row.clone();
            // MAX_PAGES: a site that makes up pages without end (or claims a
            // huge X-WP-TotalPages) cannot keep a scan going forever.
            let more = !f.last && !repeated && !f.entries.is_empty() && page < MAX_PAGES;
            next.history_page = more.then_some(page + 1);
            if page >= MAX_PAGES && !f.last {
                self.summary
                    .trouble
                    .push(format!("{name}: stopped after {MAX_PAGES} pages"));
            }
            if page == 1 {
                (next.etag, next.last_modified) = (f.etag.clone(), f.last_modified.clone());
            }
            let entries = if repeated { &[][..] } else { &f.entries[..] };
            self.page_then(entries, false, |s| s.state.set_listing(s.id, &name, &next))?;
            row = next;
        }
        Ok(())
    }

    /// The new posts on the newest page of an API listing, when the page
    /// also shows posts seen before (so the catch-up ends there). None: read
    /// the page as usual (not the API, it did not say, or all of it is new).
    fn news(&self, listing: &Listing) -> Result<Option<Vec<u64>>, String> {
        let (Listing::Content(route), Some(api)) = (listing, &self.api) else {
            return Ok(None);
        };
        let Some(ids) = source::listed_ids(self.client, api, route).map_err(later)? else {
            return Ok(None);
        };
        let mut new = Vec::new();
        for &id in &ids {
            if !self.state.is_known_post(self.id, &id.to_string(), "")? {
                new.push(id);
            }
        }
        Ok((new.len() < ids.len()).then_some(new))
    }

    fn posts_by_id(&self, listing: &Listing, ids: &[u64]) -> Result<Vec<Entry>, String> {
        let (Listing::Content(route), Some(api)) = (listing, &self.api) else {
            return Ok(Vec::new());
        };
        let posts = source::posts_by_id(self.client, api, route, ids).map_err(later)?;
        Ok(posts.into_iter().map(Entry::Post).collect())
    }

    fn fetch(
        &mut self,
        listing: &Listing,
        page: usize,
        row: &ListingRow,
    ) -> Result<source::Fetched, String> {
        source::fetch(
            self.client,
            self.api.as_ref(),
            listing,
            Want {
                page,
                etag: &row.etag,
                last_modified: &row.last_modified,
            },
        )
        .map_err(|e| {
            format!("{e}. What was read so far is kept; the scan goes on from there next time.")
        })
    }

    /// `--last N`: the newest N posts only, nothing saved about the listing.
    fn newest(&mut self, n: usize) -> Result<(), String> {
        let listing = match &self.api {
            Some(_) => Listing::Content("wp/v2/posts".into()),
            None => Listing::Rss(source::find_feed(self.client, &self.url)?),
        };
        let posts = source::newest(self.client, self.api.as_ref(), &listing, n)
            .map_err(|e| format!("{e}. Nothing was saved; try again later."))?;
        let entries: Vec<Entry> = posts.into_iter().map(Entry::Post).collect();
        self.page(&entries, true).map(drop)
    }

    /// Processes the entries of one page and saves them in one transaction.
    /// Returns whether the page showed something already seen.
    fn page(&mut self, entries: &[Entry], fresh: bool) -> Result<bool, String> {
        self.page_then(entries, fresh, |_| Ok(()))
    }

    /// The same, with `then` saved in the same transaction (the progress).
    fn page_then(
        &mut self,
        entries: &[Entry],
        fresh: bool,
        then: impl FnOnce(&Self) -> Result<(), String>,
    ) -> Result<bool, String> {
        let mut known = false;
        let mut posts: Vec<(PostRow, Vec<Video>)> = Vec::new();
        let mut media: Vec<(u64, Vec<Video>)> = Vec::new();
        let mut keys = HashSet::new();
        self.page_ids = self.new_api_posts(entries)?;
        self.attached.clear();
        // The network part first, outside any transaction.
        for e in entries {
            match e {
                Entry::Post(p) => {
                    if self.state.is_known_post(self.id, &p.key, &p.url)?
                        || !keys.insert(p.key.clone())
                    {
                        known = true;
                        continue;
                    }
                    // Saved closed, so later scans and the sitemaps know it.
                    if let Some(t) = excluded(&p.terms, &self.blog.exclude) {
                        let mut r = row(p);
                        close(&mut r, &format!("excluded: {t}"));
                        posts.push((r, Vec::new()));
                        continue;
                    }
                    posts.push(self.post(p.clone(), fresh));
                }
                Entry::Video(m) | Entry::Image(m) => {
                    if let Ok(u) = Url::parse(&m.url) {
                        self.note_uploads([&u]);
                    }
                    if self.state.is_known_media(self.id, m.id)? {
                        known = true;
                        continue;
                    }
                    let videos = match e {
                        Entry::Video(m) => vec![library_video(m)],
                        _ => self.guess_loose(m),
                    };
                    media.push((m.id, videos));
                }
            }
        }
        let learned = std::mem::take(&mut self.finder.stats);
        let tier2 = self.finder.tier2.unwrap_or_default();
        let now = batch::now();
        self.state.atomic(|| {
            for (p, videos) in &posts {
                self.state.save_post(self.id, p)?;
                for v in videos {
                    self.save_video(v, now)?;
                }
            }
            for (id, videos) in &media {
                for v in videos {
                    self.save_video(v, now)?;
                }
                self.state.add_media(self.id, *id)?;
            }
            let found: Vec<((u8, String), u64)> = learned
                .rules
                .iter()
                .filter(|(_, c)| c.found > 0)
                .map(|(k, c)| (k.clone(), c.found))
                .collect();
            self.state.save_learning(self.id, &found, tier2)?;
            then(self)
        })?;
        // Rules found this page are tried first from now on.
        for ((tier, rule), c) in learned.rules {
            *self.finder.learned.entry((tier, rule)).or_default() += c.found;
        }
        for (p, _) in &posts {
            self.note_folders(p);
        }
        self.summary.posts += posts.len();
        self.summary.waiting += posts.iter().filter(|(p, _)| p.state == "waiting").count();
        Ok(known)
    }

    /// Saves a found video, unless your browser should not be sent there
    /// (`Client::may_link`): it is then dropped without a word, like any
    /// address pressreel will not visit.
    fn save_video(&self, v: &Video, now: i64) -> Result<(), String> {
        match Url::parse(&v.url) {
            Ok(u) if self.client.may_link(&u) => self.state.add_video(self.id, v, now).map(drop),
            _ => Ok(()),
        }
    }

    // --- Posts ---------------------------------------------------------------

    /// One new post: read its page if needed, then find its videos.
    fn post(&mut self, p: Post, fresh: bool) -> (PostRow, Vec<Video>) {
        let mut row = PostRow {
            images: p.found.images.iter().map(Url::to_string).collect(),
            videos: p.found.videos.iter().map(Url::to_string).collect(),
            read_page: p.read_page,
            state: "waiting",
            ..row(&p)
        };
        let videos = self.find(&mut row, fresh);
        (row, videos)
    }

    /// Finds the videos of a post and sets its state. Reads the page first
    /// when the source gave no content.
    fn find(&mut self, row: &mut PostRow, fresh: bool) -> Vec<Video> {
        let now = batch::now();
        if row.read_page {
            let Ok(url) = Url::parse(&row.url) else {
                return close(row, "bad address");
            };
            match self.client.text(&url) {
                Ok(page) if page.status == 200 => {
                    let found = finder::collect_post_page(&page.body, &page.url);
                    row.images = found.images.iter().map(Url::to_string).collect();
                    row.videos = found.videos.iter().map(Url::to_string).collect();
                    if row.title.is_empty() {
                        row.title = source::og_title(&page.body).unwrap_or_default();
                    }
                    row.read_page = false;
                }
                Ok(page) if page.status == 404 || page.status == 410 => {
                    return close(row, &format!("the post page answered {}", page.status));
                }
                Ok(page) => {
                    return self.failed(row, format!("{} answered {}", row.url, page.status), now);
                }
                Err(e) => return self.failed(row, e.to_string(), now),
            }
        }
        // The media library already gave this post its video: no guess.
        if self.state.has_videos(self.id, &row.key).unwrap_or(false) {
            return done(row, Vec::new());
        }
        let found = Found {
            images: row
                .images
                .iter()
                .filter_map(|u| Url::parse(u).ok())
                .collect(),
            videos: row
                .videos
                .iter()
                .filter_map(|u| Url::parse(u).ok())
                .collect(),
        };
        self.note_uploads(found.images.iter().chain(&found.videos));
        // The post's own attachments (API only): asked first when the media
        // library was not listed (`--last`), else only when nothing is found.
        let api_post = self.api.is_some() && row.key.parse::<u64>().is_ok();
        let mut attached = None;
        if api_post && !self.media_listed {
            match self.attachments(&row.key) {
                Ok(list) => {
                    let videos: Vec<Video> = list
                        .iter()
                        .filter(|m| m.is_video())
                        .map(library_video)
                        .collect();
                    if !videos.is_empty() {
                        return done(row, videos);
                    }
                    attached = Some(list);
                }
                Err(e) => return self.failed(row, e, now),
            }
        }
        let source = row.source.clone();
        let mut videos = match self.videos(&found, &source, &row.key) {
            Ok(v) => v,
            Err(e) => return self.failed(row, e, now),
        };
        // A post with pictures but no video: other pictures may be attached.
        if videos.is_empty() && api_post {
            let list = match attached.map_or_else(|| self.attachments(&row.key), Ok) {
                Ok(l) => l,
                Err(e) => return self.failed(row, e, now),
            };
            for m in list.iter().filter(|m| !m.is_video()) {
                let Ok(img) = Url::parse(&m.url) else {
                    continue;
                };
                if found.images.contains(&img) {
                    continue;
                }
                match self.guess(&img, Some(&row.key)) {
                    Ok(Some(v)) => videos.push(v),
                    Ok(None) => {}
                    Err(e) => return self.failed(row, e, now),
                }
            }
        }
        // No picture led to a video: maybe one is named after the post.
        if videos.is_empty() {
            match self.post_name(row) {
                Ok(v) => videos.extend(v),
                Err(e) => return self.failed(row, e, now),
            }
        }
        row.error.clear();
        row.failures = 0;
        if !videos.is_empty() {
            return done(row, videos);
        }
        let Some(wait) = NO_VIDEO_RETRIES
            .get(row.attempts as usize)
            .filter(|_| fresh)
        else {
            return close(row, "no video found");
        };
        row.state = "waiting";
        row.next_at = Some(now + wait);
        row.attempts += 1;
        Vec::new()
    }

    fn new_api_posts(&self, entries: &[Entry]) -> Result<Vec<u64>, String> {
        let mut ids = Vec::new();
        for e in entries {
            if let Entry::Post(p) = e
                && let Ok(id) = p.key.parse::<u64>()
                && !self.state.is_known_post(self.id, &p.key, &p.url)?
                && !self.state.has_videos(self.id, &p.key)?
            {
                ids.push(id);
            }
        }
        Ok(ids)
    }

    /// A post's own attachments (API only). The first post of a page that
    /// asks gets the whole page's; if that fails, each post asks alone.
    fn attachments(&mut self, key: &str) -> Result<Vec<Media>, String> {
        let (Some(api), Ok(id)) = (&self.api, key.parse::<u64>()) else {
            return Ok(Vec::new());
        };
        if self.page_ids.contains(&id) {
            let ids = std::mem::take(&mut self.page_ids);
            if let Ok(by_post) = source::attachments(self.client, api, &ids) {
                self.attached = by_post;
            }
        }
        if let Some(list) = self.attached.remove(&id) {
            return Ok(list);
        }
        Ok(source::attachments(self.client, api, &[id])?
            .remove(&id)
            .unwrap_or_default())
    }

    /// Linked videos are checked; if none, the pictures are guessed from.
    /// Err: network trouble, so the post is tried again later.
    fn videos(&mut self, found: &Found, source: &str, key: &str) -> Result<Vec<Video>, String> {
        let mut out = Vec::new();
        for v in &found.videos {
            match self.finder.verify(v) {
                Verdict::Video { format, size } => out.push(Video {
                    url: v.to_string(),
                    post_key: Some(key.into()),
                    format: format.into(),
                    size,
                    source: source.into(),
                    ..Video::default()
                }),
                Verdict::Skipped(e) => return Err(e),
                _ => {}
            }
        }
        if out.is_empty() {
            for img in &found.images {
                if let Some(v) = self.guess(img, Some(key))? {
                    out.push(v);
                }
            }
        }
        Ok(out)
    }

    /// The finder's guesses for one picture.
    fn guess(&mut self, img: &Url, key: Option<&str>) -> Result<Option<Video>, String> {
        let r = self.finder.find(img);
        hit(&r.tries, key, Some(img))
    }

    /// `uploads/<year>/<month>/<post slug>.mp4` (more with `deep`).
    fn post_name(&mut self, row: &PostRow) -> Result<Option<Video>, String> {
        let home = source::home(&self.url);
        let mine: Vec<Url> = row
            .images
            .iter()
            .filter_map(|u| Url::parse(u).ok())
            .collect();
        let uploads = match mine.iter().find_map(finder::uploads_root) {
            Some(u) => u,
            None => self.uploads(),
        };
        let list = finder::post_guesses(&home, &uploads, &row.url, &row.published, self.blog.deep);
        hit(&self.finder.try_all(list), Some(&row.key), None)
    }

    /// The blog's uploads folder (see the field).
    fn uploads(&self) -> Url {
        self.uploads
            .clone()
            .unwrap_or_else(|| finder::uploads_of(&source::home(&self.url), []))
    }

    /// Remembers the uploads folder from the first file seen in it.
    fn note_uploads<'u>(&mut self, files: impl IntoIterator<Item = &'u Url>) {
        if self.uploads.is_none() {
            self.uploads = files.into_iter().find_map(finder::uploads_root);
        }
    }

    /// A picture of the media library that belongs to no post. Network
    /// trouble only loses this guess, which the post's own guesses repeat.
    fn guess_loose(&mut self, m: &Media) -> Vec<Video> {
        let Ok(img) = Url::parse(&m.url) else {
            return Vec::new();
        };
        match self.guess(&img, None) {
            Ok(v) => v
                .map(|v| Video {
                    published: m.published.clone(),
                    ..v
                })
                .into_iter()
                .collect(),
            Err(e) => {
                self.summary.trouble.push(format!("{}: {e}", m.url));
                Vec::new()
            }
        }
    }

    fn failed(&mut self, row: &mut PostRow, e: String, now: i64) -> Vec<Video> {
        row.state = "failed";
        row.next_at = Some(now + (RETRY_BASE << row.failures.min(10)).min(RETRY_MAX));
        row.failures += 1;
        self.summary.trouble.push(format!("{}: {e}", row.url));
        row.error = e;
        Vec::new()
    }

    /// Posts due again: no video yet, or network trouble last time.
    fn retry_due(&mut self) -> Result<(), String> {
        for mut row in self.state.due_posts(self.id, batch::now())? {
            let videos = self.find(&mut row, true);
            self.note_folders(&row);
            let now = batch::now();
            self.state.atomic(|| {
                self.state.save_post(self.id, &row)?;
                for v in &videos {
                    self.save_video(v, now)?;
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    // --- Folder listings -----------------------------------------------------

    fn note_folders(&mut self, p: &PostRow) {
        for u in p.images.iter().chain(&p.videos) {
            if let Ok(u) = Url::parse(u)
                && u.host_str() == self.url.host_str()
                && let Ok(folder) = u.join(".")
            {
                self.folders.insert(folder);
            }
        }
    }

    /// The folders' own listings, when the server shows them: every video
    /// in them, named or not in a post. The first scan starts at the
    /// uploads folder and follows its sub-folders; later scans read the
    /// current month and the folders of new posts. A server that shows no
    /// listing (the usual case) is asked again weekly.
    fn read_folders(&mut self) -> Result<(), String> {
        let now = batch::now();
        let saved = self.state.listing(self.id, "folders")?;
        let shown_before = saved.as_ref().is_some_and(|r| r.etag != "none");
        if let Some(r) = &saved
            && !shown_before
            && now - r.last_modified.parse::<i64>().unwrap_or(0) < API_RECHECK
        {
            return Ok(());
        }
        let uploads = self.uploads();
        let today = batch::utc(now);
        let mut todo: Vec<Url> = std::mem::take(&mut self.folders).into_iter().collect();
        if let Ok(month) = uploads.join(&format!("{}/{}/", &today[..4], &today[5..7])) {
            todo.push(month);
        }
        if !shown_before {
            todo.push(uploads.clone());
        }
        let (mut seen, mut shown) = (HashSet::new(), false);
        while let Some(folder) = todo.pop() {
            if seen.len() >= MAX_FOLDERS {
                break;
            }
            if !seen.insert(folder.clone()) {
                continue;
            }
            match source::read_folder(self.client, &folder) {
                Ok(Some((videos, sub))) => {
                    shown = true;
                    for v in videos {
                        let video = Video {
                            format: finder::video_format(v.path()).unwrap_or_default(),
                            url: v.to_string(),
                            source: "listing".into(),
                            ..Video::default()
                        };
                        self.save_video(&video, now)?;
                    }
                    // At most what can still be read: a huge listing cannot
                    // fill memory with folders that will never be visited.
                    let room = MAX_FOLDERS.saturating_sub(seen.len() + todo.len());
                    todo.extend(
                        sub.into_iter()
                            .filter(|s| s.as_str().starts_with(uploads.as_str()))
                            .take(room),
                    );
                }
                Ok(None) => {}
                Err(e) => self.summary.trouble.push(format!("{folder}: {e}")),
            }
        }
        let row = ListingRow {
            history_page: None,
            etag: if shown || shown_before {
                String::new()
            } else {
                "none".into()
            },
            last_modified: now.to_string(),
        };
        self.state.set_listing(self.id, "folders", &row)
    }

    // --- Batches -------------------------------------------------------------

    /// The new videos, as one batch: named in state.db first, then written,
    /// so a crash in between rewrites it next time (`write_unwritten`).
    fn write_batch(&mut self, inbox: &std::path::Path) -> Result<(), String> {
        let host = self.url.host_str().unwrap_or("blog").to_string();
        let mut name = batch::file_name(batch::now(), &host);
        let stem = name.trim_end_matches(".jsonl").to_string();
        let mut n = 2;
        while self.state.batch_exists(&name)? || inbox.join(&name).exists() {
            name = format!("{stem}-{n}.jsonl");
            n += 1;
        }
        if self.state.assign_batch(self.id, &name)? == 0 {
            return Ok(());
        }
        self.summary.lines = self.state.lines(self.id, Some(&name))?;
        let path = inbox.join(&name);
        batch::write(&path, &self.summary.lines)?;
        self.state.batch_written(&name)?;
        self.summary.batch = Some(path);
        Ok(())
    }

    fn write_unwritten(&mut self, inbox: &std::path::Path) -> Result<(), String> {
        for name in self.state.unwritten_batches()? {
            let blog = self.state.batch_blog(&name)?;
            let path = inbox.join(&name);
            batch::write(&path, &self.state.lines(blog, Some(&name))?)?;
            self.state.batch_written(&name)?;
            self.summary.recovered.push(path);
        }
        Ok(())
    }
}

fn close(row: &mut PostRow, why: &str) -> Vec<Video> {
    row.state = "closed";
    row.next_at = None;
    row.error = why.into();
    Vec::new()
}

/// The video the guesses found, if any (`try_all` stops at it); Err:
/// network trouble, so the post is tried again later.
fn hit(
    tries: &[finder::Try],
    key: Option<&str>,
    image: Option<&Url>,
) -> Result<Option<Video>, String> {
    match tries.last().map(|t| (t, &t.verdict)) {
        Some((t, Verdict::Video { format, size })) => Ok(Some(Video {
            url: t.guess.url.to_string(),
            post_key: key.map(String::from),
            image_url: image.map(Url::to_string),
            format: (*format).into(),
            size: *size,
            source: "guess".into(),
            rule: Some(t.guess.rule.clone()),
            tier: Some(t.guess.tier),
            published: String::new(),
        })),
        Some((_, Verdict::Skipped(e))) => Err(e.clone()),
        _ => Ok(None),
    }
}

fn done(row: &mut PostRow, videos: Vec<Video>) -> Vec<Video> {
    row.state = "done";
    row.next_at = None;
    videos
}

/// Network trouble while catching up: nothing is lost, the next scan asks
/// again.
fn later(e: String) -> String {
    format!("{e}. Nothing was lost; the scan goes on next time.")
}

/// What a post's row says of the post itself.
fn row(p: &Post) -> PostRow {
    PostRow {
        key: p.key.clone(),
        url: p.url.clone(),
        title: p.title.clone(),
        published: p.published.clone(),
        source: p.source.into(),
        ..PostRow::default()
    }
}

/// The first of the post's categories or tags (names or slugs) the blog's
/// `exclude` lists, case ignored. Pure.
fn excluded<'a>(terms: &[String], exclude: &'a [String]) -> Option<&'a str> {
    exclude
        .iter()
        .find(|x| terms.iter().any(|t| t.eq_ignore_ascii_case(x.trim())))
        .map(String::as_str)
}

fn first_key(entries: &[Entry]) -> String {
    match entries.first() {
        Some(Entry::Post(p)) => p.key.clone(),
        Some(Entry::Video(m) | Entry::Image(m)) => m.id.to_string(),
        None => String::new(),
    }
}

/// A video of the media library: listed by the blog itself, so no request
/// is spent checking it.
fn library_video(m: &Media) -> Video {
    Video {
        url: m.url.clone(),
        post_key: m.post.map(|p| p.to_string()),
        format: finder::video_format(&m.url).unwrap_or_else(|| finder::extension(&m.url)),
        size: m.size,
        source: "api-media".into(),
        published: m.published.clone(),
        ..Video::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::Limits;
    use crate::mock::{MP4, Mock, Resp};

    /// A blog on the mock server, answering through its REST API and its
    /// feed from the same posts. Post `id` shows `p<id>-1024x576.jpg`.
    struct Blog {
        m: Mock,
        /// Newest first: (id, how its video can be found).
        posts: Vec<(u64, Has)>,
        /// Library videos that belong to no post.
        loose: Vec<u64>,
        api_open: bool,
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Has {
        /// In the media library for the post, and next to the image.
        Library,
        /// Only next to the image (copied by hand): found by guessing.
        Raw,
        /// Linked in the post's content, and in the library too.
        Linked,
        Nothing,
    }

    const UP: &str = "/wp-content/uploads/2026/12";

    impl Blog {
        fn new(posts: &[(u64, Has)]) -> Blog {
            let b = Blog {
                m: Mock::start(),
                posts: posts.to_vec(),
                loose: Vec::new(),
                api_open: true,
            };
            b.publish();
            b
        }

        fn url(&self) -> String {
            format!("{}/", self.m.base)
        }

        fn api(&self) -> Api {
            Api::new(
                Url::parse(&format!("{}/wp-json/", self.m.base)).unwrap(),
                true,
            )
        }

        fn key(u: &Url) -> String {
            match u.query() {
                Some(q) => format!("{}?{q}", u.path()),
                None => u.path().into(),
            }
        }

        fn json(body: String, pages: usize) -> Resp {
            let mut r = Resp::ok("application/json", body);
            r.headers.push(("X-WP-TotalPages", pages.to_string()));
            r
        }

        /// (Re)writes every answer from the posts.
        fn publish(&self) {
            let m = &self.m;
            if self.api_open {
                m.set(
                    "/wp-json/",
                    Resp::ok("application/json", r#"{"routes":{"/":{}}}"#),
                );
            } else {
                let closed = Resp {
                    status: 401,
                    ..Resp::ok(
                        "application/json",
                        r#"{"code":"rest_disabled","data":{"status":401}}"#,
                    )
                };
                m.set("/wp-json/", closed.clone());
                m.set("/?rest_route=%2F", closed);
            }
            m.set("/wp-json/wp/v2/types", Resp::ok("application/json", "{}"));
            let first = match self.posts.first() {
                Some((id, _)) => format!(r#"[{{"id":{id}}}]"#),
                None => "[]".into(),
            };
            m.set(
                "/wp-json/wp/v2/posts?per_page=1",
                Resp::ok("application/json", first),
            );
            let img = |id: u64| format!("{}{UP}/p{id}-1024x576.jpg", m.base);
            let vid = |id: u64| format!("{}{UP}/p{id}.mp4", m.base);
            // Posts, 100 per API page; their media and attachments.
            let mut media = Vec::new();
            let chunks: Vec<&[(u64, Has)]> = self.posts.chunks(source::PER_PAGE).collect();
            let post_json = |id: u64, has: Has| {
                let link = if has == Has::Linked {
                    format!(r#"<a href=\"{}\">video</a>"#, vid(id))
                } else {
                    String::new()
                };
                format!(
                    r#"{{"id":{id},"date_gmt":"2026-12-{:02}T09:00:00","link":"{}/p{id}/","title":{{"rendered":"Post {id}"}},"content":{{"rendered":"<img src=\"{}\">{link}"}},"_embedded":{{"wp:term":[[{{"name":"Tag {id}","slug":"tag-{id}"}}]]}}}}"#,
                    id % 28 + 1,
                    m.base,
                    img(id)
                )
            };
            let by_id: HashMap<String, String> = self
                .posts
                .iter()
                .map(|&(id, has)| (id.to_string(), post_json(id, has)))
                .collect();
            for (i, chunk) in chunks.iter().enumerate() {
                let items: Vec<String> =
                    chunk.iter().map(|&(id, has)| post_json(id, has)).collect();
                let u = self.api().url(
                    "wp/v2/posts",
                    &[
                        ("per_page", "100".into()),
                        ("page", (i + 1).to_string()),
                        ("_embed", source::EMBED.into()),
                    ],
                );
                m.set(
                    &Self::key(&u),
                    Self::json(format!("[{}]", items.join(",")), chunks.len()),
                );
            }
            for (id, has) in &self.posts {
                if matches!(has, Has::Library | Has::Linked) {
                    media.push(format!(
                        r#"{{"id":{},"date_gmt":"2026-12-29T00:00:00","source_url":"{}","mime_type":"video/mp4","post":{id}}}"#,
                        1000 + id,
                        vid(*id)
                    ));
                }
                if *has != Has::Nothing {
                    m.set(&format!("{UP}/p{id}.mp4"), Resp::ok("video/mp4", MP4));
                }
            }
            for id in &self.loose {
                media.push(format!(
                    r#"{{"id":{},"source_url":"{}{UP}/loose{id}.mp4","mime_type":"video/mp4","post":null}}"#,
                    2000 + id,
                    m.base
                ));
            }
            // The newest page's ids, which a rescan asks first.
            let ids: Vec<String> = self
                .posts
                .iter()
                .take(source::PER_PAGE)
                .map(|(id, _)| format!(r#"{{"id":{id}}}"#))
                .collect();
            for (route, ids) in [
                ("wp/v2/posts", ids.join(",")),
                ("wp/v2/pages", String::new()),
            ] {
                let u = self.api().url(route, &source::ids_query());
                m.set(&Self::key(&u), Self::json(format!("[{ids}]"), 1));
            }
            // The posts' attachments, asked for several posts at once.
            let library = media.clone();
            let base = m.base.clone();
            m.set_fallback(move |path| {
                let u = Url::parse(&format!("{base}{path}")).ok()?;
                // A rescan's new posts only.
                if let Some((_, ids)) = u.query_pairs().find(|(k, _)| k == "include") {
                    let items: Vec<&str> = ids
                        .split(',')
                        .filter_map(|i| by_id.get(i).map(String::as_str))
                        .collect();
                    return Some(Self::json(format!("[{}]", items.join(",")), 1));
                }
                let (_, ids) = u.query_pairs().find(|(k, _)| k == "parent")?;
                let ids: Vec<String> = ids.split(',').map(|i| format!(r#""post":{i}}}"#)).collect();
                let mine: Vec<&str> = library
                    .iter()
                    .filter(|j| ids.iter().any(|i| j.ends_with(i.as_str())))
                    .map(String::as_str)
                    .collect();
                Some(Self::json(format!("[{}]", mine.join(",")), 1))
            });
            for kind in ["video", "application", "image"] {
                let body = if kind == "video" {
                    format!("[{}]", media.join(","))
                } else {
                    "[]".into()
                };
                let u = self.api().url("wp/v2/media", &source::media_query(kind, 1));
                m.set(&Self::key(&u), Self::json(body, 1));
            }
            let u = self.api().url(
                "wp/v2/pages",
                &[
                    ("per_page", "100".into()),
                    ("page", "1".into()),
                    ("_embed", source::EMBED.into()),
                ],
            );
            m.set(&Self::key(&u), Self::json("[]".into(), 1));
            // The feed, 10 items per page.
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
            let pages: Vec<&[(u64, Has)]> = self.posts.chunks(10).collect();
            for (i, chunk) in pages.iter().enumerate() {
                let items: String = chunk
                    .iter()
                    .map(|(id, _)| {
                        // Like WordPress: names only, no slugs.
                        format!(
                            "<item><title>Post {id}</title><link>{b}/p{id}/</link><guid>{b}/?p={id}</guid><pubDate>Mon, 0{d} Dec 2026 09:00:00 +0000</pubDate><category><![CDATA[Tag {id}]]></category><content:encoded><![CDATA[<img src=\"{}\">]]></content:encoded></item>",
                            img(*id),
                            b = m.base,
                            d = id % 9 + 1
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
        }

        fn client(&self) -> Client {
            let fast = Limits {
                connections_per_host: 4,
                requests_per_second: 1000,
            };
            Client::new(fast, vec![self.m.host_port.clone()])
        }

        fn config(&self) -> config::Blog {
            config::Blog {
                url: self.url(),
                when: "manual".into(),
                source: Source::Auto,
                allow_private: true,
                deep: false,
                exclude: Vec::new(),
            }
        }
    }

    fn opts() -> Options {
        Options {
            source: None,
            last: None,
            inbox: None,
            locks: None,
            full: false,
            missed: false,
        }
    }

    fn videos(s: &Summary) -> Vec<(String, String)> {
        let mut v: Vec<(String, String)> = s
            .lines
            .iter()
            .map(|l| {
                (
                    l.video_url.rsplit('/').next().unwrap().to_string(),
                    l.found_by.source.clone(),
                )
            })
            .collect();
        v.sort();
        v
    }

    fn pair(a: &str, b: &str) -> (String, String) {
        (a.into(), b.into())
    }

    #[test]
    fn the_media_library_first_then_guesses_for_the_rest() {
        let mut b = Blog::new(&[(3, Has::Nothing), (2, Has::Raw), (1, Has::Library)]);
        b.loose = vec![9];
        b.publish();
        let state = State::memory().unwrap();
        let s = scan(&b.client(), &state, &b.config(), &opts()).unwrap();
        assert!(s.source.starts_with("REST API"), "{}", s.source);
        assert_eq!(
            videos(&s),
            [
                pair("loose9.mp4", "api-media"),
                pair("p1.mp4", "api-media"),
                pair("p2.mp4", "guess")
            ]
        );
        let p1 = s
            .lines
            .iter()
            .find(|l| l.video_url.ends_with("p1.mp4"))
            .unwrap();
        assert_eq!(
            p1.post_url.as_deref(),
            Some(format!("{}p1/", b.url()).as_str())
        );
        assert_eq!(p1.published, "2026-12-02T09:00:00Z", "the post's date");
        let p2 = s
            .lines
            .iter()
            .find(|l| l.video_url.ends_with("p2.mp4"))
            .unwrap();
        assert_eq!(
            (p2.found_by.rule.as_deref(), p2.found_by.tier),
            (Some("base"), Some(1))
        );
        // The library gave post 1 its video: its picture is never guessed from.
        assert_eq!(b.m.requests(&format!("{UP}/p1.mp4")), 0);
        // History: a post with no video is closed, not retried.
        assert_eq!(s.waiting, 0);
    }

    /// A post in an excluded category or tag is saved closed, never
    /// guessed from; the library's videos are still found.
    #[test]
    fn excluded_posts_are_skipped() {
        let b = Blog::new(&[(3, Has::Raw), (2, Has::Raw), (1, Has::Library)]);
        let blog = config::Blog {
            exclude: vec!["TAG 2".into(), "tag-1".into()],
            ..b.config()
        };
        let state = State::memory().unwrap();
        let s = scan(&b.client(), &state, &blog, &opts()).unwrap();
        assert_eq!(
            videos(&s),
            [pair("p1.mp4", "api-media"), pair("p3.mp4", "guess")]
        );
        assert_eq!(b.m.requests(&format!("{UP}/p2.mp4")), 0);
        assert_eq!(excluded(&["x".into()], &["X ".into()]), Some("X "));
        assert_eq!(excluded(&["x".into()], &[]), None);
    }

    /// Behind a firewall such as Cloudflare: the index answers, the lists
    /// do not, or answer empty while the feed has posts. The feed is read.
    /// The same through the feed, which names its categories but gives no
    /// slugs: a slug in `exclude` still matches.
    #[test]
    fn excluded_posts_are_skipped_in_the_feed_too() {
        let mut b = Blog::new(&[(3, Has::Raw), (2, Has::Raw), (1, Has::Raw)]);
        b.api_open = false;
        b.publish();
        let blog = config::Blog {
            exclude: vec!["TAG 2".into(), "tag-1".into()],
            ..b.config()
        };
        let state = State::memory().unwrap();
        let s = scan(&b.client(), &state, &blog, &opts()).unwrap();
        assert!(s.source.starts_with("RSS"), "{}", s.source);
        assert_eq!(videos(&s), [pair("p3.mp4", "guess")]);
        for id in [1, 2] {
            assert_eq!(b.m.requests(&format!("{UP}/p{id}.mp4")), 0);
        }
    }

    #[test]
    fn an_api_that_hides_its_posts_falls_back_to_rss() {
        let challenge = Resp {
            status: 403,
            ..Resp::ok("text/html", "<html>Just a moment...</html>")
        };
        let cases = [
            ("nothing", Resp::ok("application/json", "")),
            ("a page", challenge.clone()),
            ("lists no posts", Resp::ok("application/json", "[]")),
        ];
        for (why, answer) in cases {
            let b = Blog::new(&[(2, Has::Library), (1, Has::Raw)]);
            b.m.set("/wp-json/wp/v2/posts?per_page=1", answer);
            let s = scan(&b.client(), &State::memory().unwrap(), &b.config(), &opts()).unwrap();
            assert!(
                s.source.starts_with("RSS") && s.source.contains(why),
                "{}",
                s.source
            );
            assert_eq!(
                videos(&s),
                [pair("p1.mp4", "guess"), pair("p2.mp4", "guess")]
            );
        }
        // The index itself behind a challenge, even as a 503.
        for status in [403, 503] {
            let b = Blog::new(&[(1, Has::Raw)]);
            b.m.set(
                "/wp-json/",
                Resp {
                    status,
                    ..challenge.clone()
                },
            );
            b.m.set(
                "/?rest_route=%2F",
                Resp {
                    status,
                    ..challenge.clone()
                },
            );
            let s = scan(&b.client(), &State::memory().unwrap(), &b.config(), &opts()).unwrap();
            assert!(s.source.starts_with("RSS"), "{status}: {}", s.source);
            assert_eq!(videos(&s), [pair("p1.mp4", "guess")]);
        }
        // A blog with no post at all keeps its API.
        let b = Blog::new(&[]);
        let s = scan(&b.client(), &State::memory().unwrap(), &b.config(), &opts()).unwrap();
        assert!(s.source.starts_with("REST API"), "{}", s.source);
    }

    #[test]
    fn folder_listings_add_the_videos_no_post_names() {
        let b = Blog::new(&[(1, Has::Raw)]);
        let index = |title: &str, links: &[&str]| {
            let a: String = links
                .iter()
                .map(|l| format!("<a href=\"{l}\">{l}</a>"))
                .collect();
            Resp::ok(
                "text/html",
                format!("<html><title>Index of {title}</title>{a}</html>"),
            )
        };
        b.m.set(
            "/wp-content/uploads/",
            index("/wp-content/uploads", &["2026/"]),
        );
        b.m.set("/wp-content/uploads/2026/", index("/2026", &["12/"]));
        b.m.set(
            &format!("{UP}/"),
            index(
                "/2026/12",
                &["p1-1024x576.jpg", "p1.mp4", "renamed-final.mp4", "../"],
            ),
        );
        let state = State::memory().unwrap();
        let s = scan(&b.client(), &state, &b.config(), &opts()).unwrap();
        assert_eq!(
            videos(&s),
            [
                pair("p1.mp4", "guess"),
                pair("renamed-final.mp4", "listing")
            ]
        );
        // Later scans: the current month and new posts' folders, not the root.
        scan(&b.client(), &state, &b.config(), &opts()).unwrap();
        assert_eq!(b.m.requests("/wp-content/uploads/"), 1);
    }

    #[test]
    fn a_server_without_listings_is_asked_again_only_weekly() {
        let b = Blog::new(&[(1, Has::Raw)]);
        let state = State::memory().unwrap();
        scan(&b.client(), &state, &b.config(), &opts()).unwrap();
        let after_first = b.m.log.lock().unwrap().len();
        scan(&b.client(), &state, &b.config(), &opts()).unwrap();
        let later: Vec<String> = b.m.log.lock().unwrap()[after_first..].to_vec();
        assert!(
            later.iter().all(|p| !p.starts_with("/wp-content/uploads/")),
            "{later:?}"
        );
        assert_eq!(b.m.requests("/wp-content/uploads/"), 1);
    }

    #[test]
    fn the_same_video_from_two_sources_is_one_line() {
        let b = Blog::new(&[(1, Has::Linked)]);
        let s = scan(&b.client(), &State::memory().unwrap(), &b.config(), &opts()).unwrap();
        assert_eq!(videos(&s), [pair("p1.mp4", "api-media")]);
    }

    #[test]
    fn a_closed_api_falls_back_to_rss_and_is_asked_again_weekly() {
        let mut b = Blog::new(&[(2, Has::Library), (1, Has::Raw)]);
        b.api_open = false;
        b.publish();
        let state = State::memory().unwrap();
        let s = scan(&b.client(), &state, &b.config(), &opts()).unwrap();
        assert!(s.source.contains("rest_disabled"), "{}", s.source);
        assert_eq!(
            videos(&s),
            [pair("p1.mp4", "guess"), pair("p2.mp4", "guess")]
        );
        scan(&b.client(), &state, &b.config(), &opts()).unwrap();
        assert_eq!(
            b.m.requests("/wp-json/"),
            1,
            "not asked again within the week"
        );
        // Forced: the API or nothing.
        let api = config::Blog {
            source: Source::Api,
            ..b.config()
        };
        let e = scan(&b.client(), &State::memory().unwrap(), &api, &opts()).unwrap_err();
        assert!(
            e.contains("rest_disabled") && e.contains("--source rss"),
            "{e}"
        );
        // Forced RSS never asks the API.
        let rss = config::Blog {
            source: Source::Rss,
            ..b.config()
        };
        scan(&b.client(), &State::memory().unwrap(), &rss, &opts()).unwrap();
        assert_eq!(b.m.requests("/wp-json/"), 2);
    }

    #[test]
    fn only_new_videos_and_paging_stops_at_known_posts() {
        let posts: Vec<(u64, Has)> = (1..=25).rev().map(|id| (id, Has::Raw)).collect();
        let mut b = Blog::new(&posts);
        b.api_open = false;
        b.publish();
        let dir = std::env::temp_dir().join(format!("pressreel-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let o = Options {
            inbox: Some(dir.clone()),
            ..opts()
        };
        let state = State::memory().unwrap();
        let first = scan(&b.client(), &state, &b.config(), &o).unwrap();
        assert_eq!(first.lines.len(), 25);
        assert_eq!(b.m.requests("/feed/?paged=3"), 1);
        let second = scan(&b.client(), &state, &b.config(), &o).unwrap();
        assert!(second.lines.is_empty() && second.batch.is_none());
        // A new post: page 1 shows known posts, so page 2 is not read.
        b.posts.insert(0, (26, Has::Raw));
        b.publish();
        let third = scan(&b.client(), &state, &b.config(), &o).unwrap();
        assert_eq!(videos(&third), [pair("p26.mp4", "guess")]);
        assert_eq!(b.m.requests("/feed/?paged=2"), 1);
        let files: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().collect();
        assert_eq!(files.len(), 2, "one batch per scan that found something");
        let all: usize = files
            .iter()
            .map(|f| crate::batch::parse(&std::fs::read_to_string(f.path()).unwrap()).len())
            .sum();
        assert_eq!(all, 26);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// `--missed`: the posts closed without a video are tried once more
    /// (here the video was copied since), then closed again if still none.
    #[test]
    fn missed_posts_are_tried_again() {
        let mut b = Blog::new(&[(2, Has::Nothing), (1, Has::Nothing)]);
        let state = State::memory().unwrap();
        scan(&b.client(), &state, &b.config(), &opts()).unwrap();
        let id = state.blog(&b.config().url).unwrap().id;
        assert_eq!(state.missed(id).unwrap().len(), 2);
        b.posts[1].1 = Has::Raw;
        b.publish();
        let o = Options {
            missed: true,
            ..opts()
        };
        let s = scan(&b.client(), &state, &b.config(), &o).unwrap();
        assert_eq!(videos(&s), [pair("p1.mp4", "guess")]);
        let left = state.missed(id).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].1, "no video found", "closed again, not waiting");
    }

    #[test]
    fn api_rescans_ask_little() {
        let posts: Vec<(u64, Has)> = (1..=6).rev().map(|id| (id, Has::Raw)).collect();
        let mut b = Blog::new(&posts);
        let state = State::memory().unwrap();
        let first = scan(&b.client(), &state, &b.config(), &opts()).unwrap();
        assert_eq!(first.lines.len(), 6);
        // Requests whose address contains `pat` (not the orphan-image list).
        let count = |b: &Blog, pat: &str| {
            let log = b.m.log.lock().unwrap();
            log.iter()
                .filter(|p| p.contains(pat) && !p.contains("parent=0"))
                .count()
        };
        assert_eq!(count(&b, "parent="), 0, "every post's video was guessed");
        let full = "/wp-json/wp/v2/posts?per_page=100&page=1&_embed";
        assert_eq!(count(&b, full), 1);
        let before = b.m.log.lock().unwrap().len();
        // Nothing new: the ids only, no full page, no post types.
        scan(&b.client(), &state, &b.config(), &opts()).unwrap();
        let log: Vec<String> = b.m.log.lock().unwrap()[before..].to_vec();
        assert!(
            !log.iter()
                .any(|p| p.starts_with(full) || p.contains("/types")),
            "{log:?}"
        );
        // Two new posts without video: their attachments in one request.
        b.posts.insert(0, (7, Has::Nothing));
        b.posts.insert(0, (8, Has::Nothing));
        b.publish();
        let third = scan(&b.client(), &state, &b.config(), &opts()).unwrap();
        assert_eq!(third.posts, 2);
        assert_eq!(count(&b, "parent="), 1, "their attachments in one request");
        assert_eq!(count(&b, full), 1, "never the full page again");
        assert_eq!(count(&b, "include=8%2C7"), 1, "only the new posts");
    }

    #[test]
    fn the_history_goes_on_where_it_stopped() {
        let posts: Vec<(u64, Has)> = (1..=30).rev().map(|id| (id, Has::Raw)).collect();
        let mut b = Blog::new(&posts);
        b.api_open = false;
        b.publish();
        let state = State::memory().unwrap();
        // Page 3 fails once: pages 1 and 2 are saved, page 3 waits.
        b.m.set_sequence(
            "/feed/?paged=3",
            vec![Resp {
                status: 503,
                ..Resp::ok("text/html", "busy")
            }],
        );
        let e = scan(&b.client(), &state, &b.config(), &opts()).unwrap_err();
        assert!(e.contains("503") && e.contains("next time"), "{e}");
        let blog = state.blog(&b.config().url).unwrap().id;
        assert_eq!(
            state.listing(blog, "rss").unwrap().unwrap().history_page,
            Some(3)
        );
        let s = scan(&b.client(), &state, &b.config(), &opts()).unwrap();
        assert_eq!(s.lines.len(), 30, "nothing lost, nothing twice");
        assert_eq!(
            b.m.requests("/feed/?paged=2"),
            1,
            "page 2 is not read again"
        );
        assert_eq!(
            state.listing(blog, "rss").unwrap().unwrap().history_page,
            None
        );
    }

    #[test]
    fn api_pages_follow_x_wp_totalpages() {
        let posts: Vec<(u64, Has)> = (1..=150)
            .rev()
            .map(|id| {
                (
                    id,
                    if id % 2 == 0 {
                        Has::Library
                    } else {
                        Has::Nothing
                    },
                )
            })
            .collect();
        let b = Blog::new(&posts);
        let s = scan(&b.client(), &State::memory().unwrap(), &b.config(), &opts()).unwrap();
        assert_eq!(s.posts, 150);
        assert_eq!(s.lines.len(), 75);
    }

    #[test]
    fn a_new_post_without_video_waits_then_gets_it() {
        let mut b = Blog::new(&[(1, Has::Raw)]);
        let state = State::memory().unwrap();
        scan(&b.client(), &state, &b.config(), &opts()).unwrap();
        // Published before its video: no video yet.
        b.posts.insert(0, (2, Has::Nothing));
        b.publish();
        let s = scan(&b.client(), &state, &b.config(), &opts()).unwrap();
        assert_eq!((s.waiting, s.lines.len()), (1, 1));
        let blog = state.blog(&b.config().url).unwrap().id;
        assert!(
            state.due_posts(blog, batch::now()).unwrap().is_empty(),
            "not before 1 h"
        );
        // An hour later the video is there.
        let mut row = state
            .due_posts(blog, batch::now() + 3600)
            .unwrap()
            .remove(0);
        row.next_at = Some(0);
        state.save_post(blog, &row).unwrap();
        b.posts[0].1 = Has::Raw;
        b.publish();
        let s = scan(&b.client(), &state, &b.config(), &opts()).unwrap();
        assert!(
            videos(&s).contains(&pair("p2.mp4", "guess")),
            "{:?}",
            videos(&s)
        );
        assert_eq!(state.post_counts(blog).unwrap().get("waiting"), None);
    }

    #[test]
    fn last_n_reads_only_the_newest_posts() {
        let posts: Vec<(u64, Has)> = (1..=5).rev().map(|id| (id, Has::Library)).collect();
        let b = Blog::new(&posts);
        let o = Options {
            last: Some(2),
            ..opts()
        };
        let s = scan(&b.client(), &State::memory().unwrap(), &b.config(), &o).unwrap();
        // Through each post's attachments: the library listing is not read.
        assert_eq!(
            videos(&s),
            [pair("p4.mp4", "api-media"), pair("p5.mp4", "api-media")]
        );
        assert_eq!(
            b.m.requests(&Blog::key(
                &b.api().url("wp/v2/media", &source::media_query("video", 1))
            )),
            0
        );
    }

    #[test]
    fn a_batch_named_before_a_crash_is_written_next_time() {
        let b = Blog::new(&[(1, Has::Library)]);
        let state = State::memory().unwrap();
        let blog = state.blog(&b.config().url).unwrap().id;
        state
            .add_video(
                blog,
                &Video {
                    url: format!("{}/x.mp4", b.m.base),
                    source: "guess".into(),
                    ..Video::default()
                },
                1,
            )
            .unwrap();
        state.assign_batch(blog, "crashed.jsonl").unwrap();
        let dir = std::env::temp_dir().join(format!("pressreel-crash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let s = scan(
            &b.client(),
            &state,
            &b.config(),
            &Options {
                inbox: Some(dir.clone()),
                ..opts()
            },
        )
        .unwrap();
        let crashed =
            crate::batch::parse(&std::fs::read_to_string(dir.join("crashed.jsonl")).unwrap());
        assert_eq!(crashed.len(), 1);
        assert_eq!(
            videos(&s),
            [pair("p1.mp4", "api-media")],
            "the new batch has only the new video"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn one_scan_at_a_time() {
        let b = Blog::new(&[(1, Has::Library)]);
        let dir = std::env::temp_dir().join(format!("pressreel-locks-{}", std::process::id()));
        let state = State::memory().unwrap();
        let blog = state.blog(&b.config().url).unwrap().id;
        let held = lock(&dir, blog).unwrap();
        let o = Options {
            locks: Some(dir.clone()),
            ..opts()
        };
        let e = scan(&b.client(), &state, &b.config(), &o).unwrap_err();
        assert!(e.contains("already being scanned"), "{e}");
        drop(held);
        scan(&b.client(), &state, &b.config(), &o).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }
}
