//! Image address -> video address.
//!
//! WordPress files uploads as `.../uploads/YYYY/MM/slug-WIDTHxHEIGHT.ext`, and
//! the video of a post usually sits next to its image with the same name.
//! The pure part (collect, group, guess, sniff) needs no network; the
//! `Finder` at the end checks guesses with one small request each.

use std::collections::{BTreeMap, HashMap, HashSet};

use url::Url;

use crate::http::{self, Client};

pub const IMAGE_EXTS: &[&str] = &["jpg", "jpeg", "png", "gif", "webp", "avif"];
/// Files, then streams (HLS playlists, DASH manifests), which need ffmpeg
/// or yt-dlp to download.
pub const VIDEO_EXTS: &[&str] = &[
    "mp4", "webm", "mov", "m4v", "ogv", "avi", "mkv", "3gp", "flv", "wmv", "mpeg", "mpg", "m3u8",
    "mpd",
];
/// Tier 2 extensions, most common first. The upper-case ones exist because
/// servers are case-sensitive and cameras write `.MP4` / `.MOV`.
const TIER2_EXTS: &[&str] = &["webm", "mov", "m4v", "ogv", "MP4", "MOV"];
/// Suffixes WordPress adds to an edited original: `-scaled` (over 2560 px),
/// `-rotated`, and `-e<timestamp>` after an edit in the media library.
const EDIT_SUFFIXES: &[&str] = &["-scaled", "-rotated"];
const TIER3_WORDS: &[&str] = &[
    "-thumbnail",
    "-thumb",
    "-poster",
    "-cover",
    "-preview",
    "-image",
];
const TIER3_QUALITY: &[&str] = &["-1080p", "-720p", "-1920x1080", "-1280x720"];
const TIER3_EXTS: &[&str] = &["avi", "mkv", "3gp", "flv", "wmv", "mpeg"];
pub const MAX_GUESSES: usize = 40;
/// Answers remembered per scan (`Finder::known`).
const MAX_KNOWN: usize = 20_000;
/// Bytes read from each guess: enough for every magic number we check.
const HEAD_BYTES: u64 = 64;

// --- Collect -----------------------------------------------------------------

/// Image and video addresses found in a page or a feed item.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Found {
    /// One address per image: its sizes are grouped (see `group`).
    pub images: Vec<Url>,
    /// Videos linked directly; nothing to guess for those.
    pub videos: Vec<Url>,
}

/// Every image and video address in `html`, cleaned, in page order. For a
/// feed item's content, which holds only the post.
pub fn collect(html: &str, base: &Url) -> Found {
    let mut raw = raw_urls(&tags(html));
    raw.extend(text_videos(html));
    sort_urls(raw.iter().map(String::as_str), base)
}

/// Video addresses anywhere in a text, not only in attributes: players
/// (Video.js, JW Player, the WordPress playlist) and page builders
/// (Elementor) keep them in scripts and JSON, often written `https:\/\/…`;
/// plugins' custom fields keep them in the API's JSON. Only addresses that
/// end in a video extension, so nothing else is guessed from. Pure.
pub fn text_videos(text: &str) -> Vec<String> {
    let text = decode_entities(text)
        .replace("\\/", "/")
        .replace("\\u002F", "/")
        .replace("\\u002f", "/");
    text.split(|c: char| c.is_whitespace() || "\"'<>()[]{},;\\`".contains(c))
        .filter(|t| t.contains("://") || t.starts_with('/'))
        .filter(|t| {
            let path = t.split(['?', '#']).next().unwrap_or("");
            VIDEO_EXTS.contains(&extension(path).as_str())
        })
        .map(|t| t.trim_end_matches(['.', ':']).to_string())
        .collect()
}

/// For a whole post page: only the post's own content is read, plus the
/// page's og:image / og:video, which describe this post. The rest of the page
/// (logo, sidebar, "related posts") would credit the post with other posts'
/// videos, and costs guesses that never find anything.
pub fn collect_post_page(html: &str, base: &Url) -> Found {
    let all = tags(html);
    let metas: Vec<&Tag> = all.iter().filter(|t| t.name == "meta").collect();
    let mut raw = raw_urls(metas);
    let main = main_content(html, &all);
    raw.extend(raw_urls(&tags(&main)));
    raw.extend(text_videos(&main));
    sort_urls(raw.iter().map(String::as_str), base)
}

fn raw_urls<'t>(tags: impl IntoIterator<Item = &'t Tag>) -> Vec<String> {
    let mut raw = Vec::new();
    for tag in tags {
        let is_meta = tag.name == "meta";
        let meta_key = tag
            .attr("property")
            .or_else(|| tag.attr("name"))
            .unwrap_or("");
        for (key, value) in &tag.attrs {
            match key.as_str() {
                "src" | "data-src" | "data-lazy-src" | "data-orig-file" | "poster" | "href" => {
                    raw.push(value.clone())
                }
                "srcset" | "data-srcset" | "data-lazy-srcset" => {
                    // "a.jpg 300w, b.jpg 1024w": the address is before the space.
                    raw.extend(
                        value
                            .split(',')
                            .filter_map(|p| p.split_whitespace().next())
                            .map(String::from),
                    )
                }
                "content"
                    if is_meta
                        && (meta_key.starts_with("og:image")
                            || meta_key.starts_with("og:video")) =>
                {
                    raw.push(value.clone())
                }
                _ => {}
            }
        }
    }
    raw
}

/// Classes themes put around the post's own text: classic themes, block
/// themes, and a common variant.
const CONTENT_CLASSES: &[&str] = &["entry-content", "wp-block-post-content", "post-content"];
/// Elements without an end tag: their element ends with the tag itself.
const VOID_TAGS: &[&str] = &["img", "source", "br", "hr", "input", "meta", "link"];

/// The post's own content: the first element with a content class, else the
/// first <article>, else <main>, else the whole page. Blocks marked
/// "related" or "comment" are cut out: related-posts plugins and comment
/// sections (with commenters' photos) often sit inside it.
fn main_content(html: &str, all: &[Tag]) -> String {
    let tag = CONTENT_CLASSES
        .iter()
        .find_map(|c| all.iter().find(|t| t.has_class(c)))
        .or_else(|| all.iter().find(|t| t.name == "article"))
        .or_else(|| all.iter().find(|t| t.name == "main"));
    let Some(tag) = tag else {
        return html.to_string();
    };
    without_others(&html[tag.start..element_end(html, tag)])
}

/// Words in a class or id that mark a block about other posts or people.
const OTHER_BLOCKS: &[&str] = &["related", "comment"];

fn without_others(html: &str) -> String {
    let mut out = String::new();
    let mut pos = 0;
    for t in tags(html) {
        if t.start < pos {
            continue; // inside a block already cut
        }
        let other = ["class", "id"].iter().any(|a| {
            t.attr(a).is_some_and(|v| {
                let v = v.to_ascii_lowercase();
                OTHER_BLOCKS.iter().any(|w| v.contains(w))
            })
        });
        if other {
            out.push_str(&html[pos..t.start]);
            pos = element_end(html, &t);
        }
    }
    out.push_str(&html[pos..]);
    out
}

/// Index just after the end tag that closes `tag`, counting nested elements
/// of the same name; the end of the page if it is never closed.
fn element_end(html: &str, tag: &Tag) -> usize {
    if VOID_TAGS.contains(&tag.name.as_str()) {
        return tag.end;
    }
    // Bytes compared in place, case ignored: no copy of the page per call
    // (it is called once per cut block).
    let (b, name) = (html.as_bytes(), tag.name.as_bytes());
    let mut depth = 1;
    let mut i = tag.end;
    while let Some(off) = html[i..].find('<') {
        let at = i + off;
        i = at + 1;
        let closing = b.get(i) == Some(&b'/');
        let ns = i + usize::from(closing);
        let same = b
            .get(ns..ns + name.len())
            .is_some_and(|x| x.eq_ignore_ascii_case(name))
            && b.get(ns + name.len())
                .is_none_or(|c| c.is_ascii_whitespace() || matches!(c, b'>' | b'/'));
        if !same {
            continue;
        }
        if !closing {
            depth += 1;
        } else {
            depth -= 1;
            if depth == 0 {
                return html[at..].find('>').map_or(html.len(), |e| at + e + 1);
            }
        }
    }
    html.len()
}

/// Cleans addresses and splits them into images (grouped) and videos.
pub fn sort_urls<'a>(raw: impl IntoIterator<Item = &'a str>, base: &Url) -> Found {
    let mut images = Vec::new();
    let mut videos: Vec<Url> = Vec::new();
    for r in raw {
        let Some(url) = clean(r, base) else { continue };
        let ext = extension(url.path());
        if VIDEO_EXTS.contains(&ext.as_str()) {
            if !videos.contains(&url) {
                videos.push(url);
            }
        } else if IMAGE_EXTS.contains(&ext.as_str()) && url.path().contains("/uploads/") {
            // Only uploads: theme images and avatars never have a video.
            images.push(url);
        }
    }
    Found {
        images: group(images),
        videos,
    }
}

/// Resolves a raw attribute value to an absolute address without query,
/// fragment or image proxy.
fn clean(raw: &str, base: &Url) -> Option<Url> {
    let mut url = base.join(raw.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    // Jetpack's proxy: https://i0.wp.com/site.com/wp-content/... -> the site itself.
    let host = url.host_str().unwrap_or("");
    if host.len() == 9 && host.starts_with('i') && host.ends_with(".wp.com") {
        url = Url::parse(&format!("https:/{}", url.path())).ok()?;
    }
    // Queries are sizes or cache busters (?resize=, ?ver=); the file is the same.
    url.set_query(None);
    url.set_fragment(None);
    Some(url)
}

/// The lower-case extension of a path or address's file; "" if none.
pub fn extension(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or("");
    let file = path.rsplit('/').next().unwrap_or("");
    match file.rsplit_once('.') {
        Some((_, ext)) => ext.to_ascii_lowercase(),
        None => String::new(),
    }
}

/// The batch `format` of a video address, None if it is no video. The one
/// rule: streams are `hls` and `dash`, as `sniff` names them.
pub fn video_format(url: &str) -> Option<String> {
    let ext = extension(url);
    VIDEO_EXTS
        .contains(&ext.as_str())
        .then(|| match ext.as_str() {
            "m3u8" => "hls".into(),
            "mpd" => "dash".into(),
            _ => ext,
        })
}

/// Keeps one address per image: `a-300x169.jpg`, `a-1024x576.jpg`, `a.jpg`
/// and `a-scaled.jpg` are one picture and must be tried once. The plain
/// original is preferred (its name carries the most information), then an
/// edited original, then the largest size.
fn group(images: Vec<Url>) -> Vec<Url> {
    let mut order: Vec<String> = Vec::new();
    let mut best: HashMap<String, (u64, Url)> = HashMap::new();
    for url in images {
        let Some(img) = ImageName::parse(&url) else {
            continue;
        };
        let (base, size) = strip_size(&img.name);
        let key = format!(
            "{}|{}/{}",
            url.host_str().unwrap_or(""),
            img.folder,
            strip_edit(base)
        );
        let score = match size {
            None if strip_edit(base) == base => u64::MAX,
            None => u64::MAX - 1,
            Some((w, h)) => w * h,
        };
        match best.get(&key) {
            Some((s, _)) if *s >= score => {}
            _ => {
                if !best.contains_key(&key) {
                    order.push(key.clone());
                }
                best.insert(key, (score, url));
            }
        }
    }
    order
        .into_iter()
        .filter_map(|k| best.remove(&k).map(|(_, u)| u))
        .collect()
}

// --- Guess -------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct Guess {
    pub url: Url,
    /// Which transformation produced it, e.g. "base", "keep-size.webm".
    pub rule: String,
    pub tier: u8,
}

/// An upload's folder (still percent-encoded) and file name (decoded, without
/// its image extensions).
struct ImageName {
    folder: String,
    name: String,
}

impl ImageName {
    fn parse(url: &Url) -> Option<ImageName> {
        let (folder, file) = url.path().rsplit_once('/')?;
        let mut name = percent_decode(file);
        // Strip every image extension: `a-300x200.jpg.webp` was converted by
        // a plugin and is really `a-300x200`. Doing it here, rather than as a
        // tier 2 rule, saves the useless guess `a-300x200.jpg.mp4`.
        let mut stripped = false;
        while let Some((stem, ext)) = name.rsplit_once('.') {
            if !IMAGE_EXTS.contains(&ext.to_ascii_lowercase().as_str()) {
                break;
            }
            name = stem.to_string();
            stripped = true;
        }
        (stripped && !name.is_empty()).then(|| ImageName {
            folder: folder.to_string(),
            name,
        })
    }
}

/// `a-1024x576` -> (`a`, Some((1024, 576))). Only one size suffix, the one
/// WordPress adds; the dash is required, so `250x175` stays as it is.
fn strip_size(name: &str) -> (&str, Option<(u64, u64)>) {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if let Some((base, size)) = name.rsplit_once('-')
        && let Some((w, h)) = size.split_once('x')
        && !base.is_empty()
        && digits(w)
        && digits(h)
        && let (Ok(w), Ok(h)) = (w.parse(), h.parse())
    {
        return (base, Some((w, h)));
    }
    (name, None)
}

/// Removes `-scaled`, `-rotated` and `-e<digits>`, repeatedly.
fn strip_edit(mut name: &str) -> &str {
    loop {
        let before = name;
        for s in EDIT_SUFFIXES {
            name = name.strip_suffix(s).unwrap_or(name);
        }
        if let Some((base, e)) = name.rsplit_once("-e")
            && !base.is_empty()
            && !e.is_empty()
            && e.bytes().all(|b| b.is_ascii_digit())
        {
            name = base;
        }
        if name == before {
            return name;
        }
    }
}

/// All guesses for one image, in the order they should be tried: tier 1,
/// then tier 2, then (only when `deep`) tier 3. At most `MAX_GUESSES`.
pub fn guesses(image: &Url, deep: bool) -> Vec<Guess> {
    let Some(img) = ImageName::parse(image) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut add = |tier: u8, rule: String, folder: &str, name: &str, ext: &str| {
        if out.len() >= MAX_GUESSES || name.is_empty() {
            return;
        }
        let mut url = image.clone();
        url.set_path(&format!("{folder}/{}.{ext}", percent_encode(name)));
        if seen.insert(url.to_string()) {
            out.push(Guess { url, rule, tier });
        }
    };
    let folder = img.folder.as_str();
    let full = img.name.as_str();
    let (base, size) = strip_size(full);
    let edit = strip_edit(base);

    // Tier 1: the name without its size, in .mp4. Most videos are found here.
    add(1, "base".into(), folder, base, "mp4");

    // Tier 2: one specific signal each, then other extensions.
    if edit != base {
        add(2, "no-edit".into(), folder, edit, "mp4");
    }
    // A video's cover made by WordPress: `name-mp4-image.jpg` -> `name.mp4`.
    for v in ["mp4", "webm", "mov", "m4v", "ogv"] {
        if let Some(stem) = base.strip_suffix(&format!("-{v}-image")) {
            add(2, "cover".into(), folder, stem, v);
        }
    }
    if size.is_some() {
        add(2, "keep-size".into(), folder, full, "mp4");
    }
    let mut stems = vec![("base", base)];
    if edit != base {
        stems.push(("no-edit", edit));
    }
    // keep-size stays .mp4 only (above): in other extensions it almost
    // never finds anything and costs a request per extension.
    for ext in TIER2_EXTS {
        for (label, stem) in &stems {
            add(2, format!("{label}.{ext}"), folder, stem, ext);
        }
    }

    if !deep {
        return out;
    }
    // Tier 3: weaker hunches, only on request (they cost many requests).
    for w in TIER3_WORDS {
        if let Some(stem) = edit.strip_suffix(w) {
            add(3, "no-word".into(), folder, stem, "mp4");
        }
    }
    if let Some((prev, next)) = neighbour_months(folder) {
        add(3, "prev-month".into(), &prev, edit, "mp4");
        add(3, "next-month".into(), &next, edit, "mp4");
    }
    match edit.strip_suffix("-1").or_else(|| edit.strip_suffix("-2")) {
        Some(stem) => add(3, "no-number".into(), folder, stem, "mp4"),
        None => {
            add(3, "add-number".into(), folder, &format!("{edit}-1"), "mp4");
            add(3, "add-number".into(), folder, &format!("{edit}-2"), "mp4");
        }
    }
    let swapped: String = edit
        .chars()
        .map(|c| match c {
            '-' => '_',
            '_' => '-',
            c => c,
        })
        .collect();
    add(3, "swap-dash".into(), folder, &swapped, "mp4");
    add(3, "lowercase".into(), folder, &edit.to_lowercase(), "mp4");
    for q in TIER3_QUALITY {
        add(3, "quality".into(), folder, &format!("{edit}{q}"), "mp4");
    }
    for ext in TIER3_EXTS {
        add(3, format!("base.{ext}"), folder, base, ext);
    }
    out
}

/// The uploads folder an address is in (`…/wp-content/uploads/`), on its
/// own host: a blog may keep it under a prefix (`/blog/wp-content/`) or on
/// a CDN, so it is taken from where the files are, not from the blog's
/// address. Pure.
pub fn uploads_root(url: &Url) -> Option<Url> {
    const MARK: &str = "/wp-content/uploads/";
    let at = url.path().find(MARK)?;
    let mut root = url.clone();
    root.set_path(&url.path()[..at + MARK.len()]);
    root.set_query(None);
    root.set_fragment(None);
    Some(root)
}

/// The uploads folder of a blog: where its pictures are, else
/// `wp-content/uploads/` under its address.
pub fn uploads_of<'a>(home: &Url, files: impl IntoIterator<Item = &'a Url>) -> Url {
    files
        .into_iter()
        .find_map(uploads_root)
        .or_else(|| home.join("wp-content/uploads/").ok())
        .unwrap_or_else(|| home.clone())
}

/// A video named after its post, in the uploads folder of the month it
/// was published: `my-post/` of 2026-12 -> `uploads/2026/12/my-post.mp4`.
/// For posts whose video has no picture of its own (from petit-filou). Tier
/// 2 is `.mp4` only (one request per post without video); `deep` adds the
/// other extensions and the neighbour months (sites date uploads in local
/// time, `published` is UTC). Pure.
/// `uploads`: the blog's uploads folder (`uploads_of`).
pub fn post_guesses(
    home: &Url,
    uploads: &Url,
    post_url: &str,
    published: &str,
    deep: bool,
) -> Vec<Guess> {
    let Ok(post) = Url::parse(post_url) else {
        return Vec::new();
    };
    // The last part of a pretty permalink, below the blog's own folder;
    // `?p=12` or `/archives/12` has none.
    let slug = post
        .path()
        .strip_prefix(home.path())
        .and_then(|rest| rest.split('/').rfind(|s| !s.is_empty()))
        .map(percent_decode)
        .filter(|s| !s.bytes().all(|b| b.is_ascii_digit()));
    let (Some(slug), Some(year), Some(month)) = (slug, published.get(..4), published.get(5..7))
    else {
        return Vec::new();
    };
    let folder = format!("{}{year}/{month}", uploads.path());
    let mut folders = vec![folder.clone()];
    let mut exts = vec!["mp4"];
    if deep {
        folders.extend(
            neighbour_months(&folder)
                .map(|(p, n)| [p, n])
                .into_iter()
                .flatten(),
        );
        exts.extend(["webm", "mov", "m4v", "MP4", "MOV"]);
        exts.extend(TIER3_EXTS);
    }
    let mut out = Vec::new();
    for (i, f) in folders.iter().enumerate() {
        for ext in &exts {
            let tier = if i == 0 && *ext == "mp4" { 2 } else { 3 };
            let mut url = uploads.clone();
            url.set_path(&format!("{f}/{}.{ext}", percent_encode(&slug)));
            url.set_query(None);
            out.push(Guess {
                url,
                rule: format!("post-name.{ext}"),
                tier,
            });
        }
    }
    out
}

/// "/x/2026/01" -> ("/x/2025/12", "/x/2026/02").
fn neighbour_months(folder: &str) -> Option<(String, String)> {
    let (rest, month) = folder.rsplit_once('/')?;
    let (root, year) = rest.rsplit_once('/')?;
    if year.len() != 4 || month.len() != 2 {
        return None;
    }
    let (y, m): (u32, u32) = (year.parse().ok()?, month.parse().ok()?);
    if !(1..=12).contains(&m) {
        return None;
    }
    let (py, pm) = if m == 1 { (y - 1, 12) } else { (y, m - 1) };
    let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
    Some((
        format!("{root}/{py:04}/{pm:02}"),
        format!("{root}/{ny:04}/{nm:02}"),
    ))
}

// --- Sniff -------------------------------------------------------------------

/// The container format from the first bytes of a file, or None if it is not
/// a video. The bytes decide, not the extension or the Content-Type: a server
/// that answers 200 with an HTML error page must not count as a video.
pub fn sniff(b: &[u8]) -> Option<&'static str> {
    if b.len() >= 8 {
        match &b[4..8] {
            b"ftyp" => {
                // ISO media; the brand tells QuickTime and 3GP apart.
                return Some(match b.get(8..10) {
                    Some(b"qt") => "mov",
                    Some(b"3g") => "3gp",
                    _ => "mp4",
                });
            }
            // Old QuickTime files start with these atoms instead of ftyp.
            b"moov" | b"mdat" | b"wide" | b"free" | b"skip" => return Some("mov"),
            _ => {}
        }
    }
    if b.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        // EBML: WebM or Matroska; the DocType a few bytes later says which.
        return Some(if b.windows(4).any(|w| w == b"webm") {
            "webm"
        } else {
            "mkv"
        });
    }
    if b.starts_with(b"OggS") {
        return Some("ogv");
    }
    // Streams: an HLS playlist, a DASH manifest (after its XML declaration).
    if b.starts_with(b"#EXTM3U") || b.starts_with(b"\xEF\xBB\xBF#EXTM3U") {
        return Some("hls");
    }
    if b.windows(4).any(|w| w == b"<MPD") {
        return Some("dash");
    }
    if b.len() >= 12 && b.starts_with(b"RIFF") && &b[8..12] == b"AVI " {
        return Some("avi");
    }
    if b.starts_with(b"FLV\x01") {
        return Some("flv");
    }
    // ASF, the container of WMV: its header object's GUID.
    if b.starts_with(&[0x30, 0x26, 0xB2, 0x75, 0x8E, 0x66, 0xCF, 0x11]) {
        return Some("wmv");
    }
    // MPEG program stream (pack header) or video elementary stream.
    if b.starts_with(&[0, 0, 1, 0xBA]) || b.starts_with(&[0, 0, 1, 0xB3]) {
        return Some("mpeg");
    }
    None
}

// --- Verify ------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub enum Verdict {
    Video {
        format: &'static str,
        size: Option<u64>,
    },
    /// 404, 410, 403…: the address does not give us a file.
    Missing(u16),
    /// Something answered, but it is not a video (an HTML page, an image…).
    NotVideo(String),
    /// Not asked: robots.txt, refused address, network error.
    Skipped(String),
}

impl Verdict {
    pub fn is_video(&self) -> bool {
        matches!(self, Verdict::Video { .. })
    }
}

/// One guess and what came of it.
pub struct Try {
    pub guess: Guess,
    pub verdict: Verdict,
    /// Requests this try cost (0 when the answer was already known).
    pub requests: u64,
}

pub struct ImageResult {
    pub image: Url,
    pub tries: Vec<Try>,
}

impl ImageResult {
    pub fn hit(&self) -> Option<&Try> {
        self.tries.iter().find(|t| t.verdict.is_video())
    }
}

/// Successes per rule, kept in memory; the scan saves it in state.db and
/// tries the best rule first.
#[derive(Debug, Default)]
pub struct RuleStats {
    pub rules: BTreeMap<(u8, String), RuleCount>,
}

#[derive(Debug, Default)]
pub struct RuleCount {
    pub tried: u64,
    pub found: u64,
    pub requests: u64,
}

impl RuleStats {
    pub fn record(&mut self, t: &Try) {
        let c = self
            .rules
            .entry((t.guess.tier, t.guess.rule.clone()))
            .or_default();
        c.tried += 1;
        c.requests += t.requests;
        c.found += u64::from(t.verdict.is_video());
    }
}

/// Per blog: whether tier 2 is still worth its requests. Skip it once `base` has found at least 20 videos
/// and tier 2 found nothing in its last 30 images where `base` failed; then
/// still try 1 in 20 such images, and turn tier 2 back on at the first find.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Tier2 {
    pub skipped: bool,
    /// Videos found by the `base` rule (tier 1) on this blog.
    pub base_found: u32,
    /// Images where `base` failed and tier 2 found nothing, since tier 2
    /// last found a video.
    pub misses: u32,
    /// Images where `base` failed since tier 2 was skipped (for sampling).
    pub since_skip: u32,
}

impl Tier2 {
    /// Images where tier 2 found nothing before it is skipped: a blog with
    /// few videos would otherwise pay its 10 guesses per image forever.
    const MIN_MISSES: u32 = 30;
    const SAMPLE_ONE_IN: u32 = 20;

    /// Should tier 2 run on the next image where `base` fails?
    pub fn try_now(&self) -> bool {
        !self.skipped || (self.since_skip + 1).is_multiple_of(Self::SAMPLE_ONE_IN)
    }

    /// Learns from one image.
    pub fn learn(mut self, base_found: bool, tier2_ran: bool, tier2_found: bool) -> Tier2 {
        if base_found {
            self.base_found += 1;
            return self;
        }
        if self.skipped {
            self.since_skip += 1;
        }
        if tier2_found {
            // Tier 2 is useful again on this blog.
            (self.skipped, self.misses, self.since_skip) = (false, 0, 0);
        } else if tier2_ran {
            self.misses += 1;
        }
        if !self.skipped && self.misses >= Self::MIN_MISSES {
            (self.skipped, self.since_skip) = (true, 0);
        }
        self
    }

    /// For `status`.
    pub fn describe(&self) -> String {
        if self.skipped {
            format!(
                "tier 2 skipped: base found {}, tier 2 found nothing in {} images; still tried on 1 in {}",
                self.base_found,
                self.misses,
                Self::SAMPLE_ONE_IN
            )
        } else {
            format!(
                "tier 2 on: base found {}, tier 2 found nothing in its last {} images (skip from {})",
                self.base_found,
                self.misses,
                Self::MIN_MISSES
            )
        }
    }
}

/// Checks guesses against the server, remembering every answer of the run.
pub struct Finder<'a> {
    client: &'a Client,
    pub deep: bool,
    /// Found counts per (tier, rule) on this blog: within a tier, the rule
    /// that worked most often is tried first.
    pub learned: HashMap<(u8, String), u64>,
    /// The tier-2 learning of this blog; None for `probe`, which always
    /// shows every tier.
    pub tier2: Option<Tier2>,
    /// Answers by address: a guess shared by two images (or a site logo in
    /// every post) is asked once.
    known: HashMap<String, Verdict>,
    /// Per host: true when the server answers "video" for a random name,
    /// which would make every guess look right.
    answers_everything: HashMap<String, bool>,
    pub stats: RuleStats,
}

impl<'a> Finder<'a> {
    pub fn new(client: &'a Client, deep: bool) -> Finder<'a> {
        Finder {
            client,
            deep,
            learned: HashMap::new(),
            tier2: None,
            known: HashMap::new(),
            answers_everything: HashMap::new(),
            stats: RuleStats::default(),
        }
    }

    /// Tries the guesses tier by tier and stops at the first video: the
    /// tiers are ordered by likelihood, so later ones would only cost requests.
    pub fn find(&mut self, image: &Url) -> ImageResult {
        let mut list = guesses(image, self.deep);
        // Stable sort: rules never seen keep the built-in order.
        list.sort_by_key(|g| {
            let found = self
                .learned
                .get(&(g.tier, g.rule.clone()))
                .copied()
                .unwrap_or(0);
            (g.tier, std::cmp::Reverse(found))
        });
        let tier2_now = self.tier2.is_none_or(|t| t.try_now());
        list.retain(|g| g.tier != 2 || tier2_now);
        let tries = self.try_all(list);
        let network_trouble = tries
            .last()
            .is_some_and(|t| matches!(t.verdict, Verdict::Skipped(_)));
        // Learn only from complete answers: a network failure says nothing
        // about which rule this blog uses.
        if let (Some(t), false) = (self.tier2, network_trouble) {
            let hit_tier = tries
                .iter()
                .find(|t| t.verdict.is_video())
                .map(|t| t.guess.tier);
            let base_tried = tries.iter().any(|t| t.guess.tier == 1);
            if base_tried {
                self.tier2 = Some(t.learn(
                    hit_tier == Some(1),
                    tries.iter().any(|t| t.guess.tier == 2),
                    hit_tier == Some(2),
                ));
            }
        }
        ImageResult {
            image: image.clone(),
            tries,
        }
    }

    /// Tries `list` in order; stops at the first video, or at network
    /// trouble: further guesses on this host would fail the same way.
    pub fn try_all(&mut self, list: Vec<Guess>) -> Vec<Try> {
        let mut tries = Vec::new();
        for guess in list {
            let before = self.client.requests();
            let verdict = self.verify(&guess.url);
            let t = Try {
                guess,
                verdict,
                requests: self.client.requests() - before,
            };
            self.stats.record(&t);
            let stop = matches!(t.verdict, Verdict::Video { .. } | Verdict::Skipped(_));
            tries.push(t);
            if stop {
                break;
            }
        }
        tries
    }

    /// One request (GET the first 64 bytes), or none if already asked.
    pub fn verify(&mut self, url: &Url) -> Verdict {
        if let Some(v) = self.known.get(url.as_str()) {
            return v.clone();
        }
        // The host is checked only once a guess comes back a video: a host
        // that answers 404 does not answer everything.
        let v = match self.check(url) {
            Verdict::Video { .. } if self.check_host(url) => Verdict::NotVideo(
                "this server returns a video for any address, so a guess proves nothing".into(),
            ),
            v => v,
        };
        // Bounded: a 10,000-post history would otherwise keep every guess
        // (about 30 MB). Repeats (a logo in every post) come close together.
        if self.known.len() >= MAX_KNOWN {
            self.known.clear();
        }
        self.known.insert(url.to_string(), v.clone());
        v
    }

    /// Once per host: asks for a random name that cannot exist. Returns true
    /// if the host answered with a video anyway.
    fn check_host(&mut self, url: &Url) -> bool {
        let host = url.host_str().unwrap_or("").to_string();
        if let Some(&fake) = self.answers_everything.get(&host) {
            return fake;
        }
        let fake = self.check(&canary_url(url)).is_video();
        self.answers_everything.insert(host, fake);
        fake
    }

    fn check(&self, url: &Url) -> Verdict {
        let head = match self.client.head_bytes(url, HEAD_BYTES) {
            Ok(h) => h,
            Err(e @ (http::Error::Robots | http::Error::Refused(_) | http::Error::Network(_))) => {
                return Verdict::Skipped(e.to_string());
            }
        };
        match head.status {
            200 | 206 => match sniff(&head.bytes) {
                Some(format) => Verdict::Video {
                    format,
                    size: head.size,
                },
                None if head.content_type.is_empty() => {
                    Verdict::NotVideo("not a video file".into())
                }
                None => Verdict::NotVideo(format!("not a video ({})", head.content_type)),
            },
            // 416: the range is past the end, i.e. an empty file.
            416 => Verdict::NotVideo("empty file".into()),
            s => Verdict::Missing(s),
        }
    }
}

/// A file that cannot exist, in the same folder as `url`.
fn canary_url(url: &Url) -> Url {
    use std::hash::{BuildHasher, Hasher};
    // RandomState is seeded randomly by the standard library: no crate needed.
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write(url.as_str().as_bytes());
    let mut c = url.clone();
    let folder = url
        .path()
        .rsplit_once('/')
        .map_or("", |(f, _)| f)
        .to_string();
    c.set_path(&format!("{folder}/pressreel-check-{:016x}.mp4", h.finish()));
    c
}

// --- Small hand-written helpers ----------------------------------------------

/// Decodes HTML/XML character references: the five XML ones, `&nbsp;`, and
/// numeric `&#38;` / `&#x26;`. Others are left as written.
pub fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let decoded = rest.find(';').filter(|&end| end <= 10).and_then(|end| {
            let name = &rest[1..end];
            let c = match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some('\u{a0}'),
                _ => {
                    let n = name.strip_prefix('#')?;
                    let code = match n.strip_prefix(['x', 'X']) {
                        Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                        None => n.parse().ok()?,
                    };
                    char::from_u32(code)
                }
            };
            c.map(|c| (c, end))
        });
        match decoded {
            Some((c, end)) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

pub fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2]))
        {
            out.push((h * 16 + l) as u8);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Encodes everything but unreserved characters, so `été` becomes
/// `%C3%A9t%C3%A9` whatever the input looked like.
fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// One HTML start tag: lower-case name and attributes with decoded values.
pub struct Tag {
    pub name: String,
    attrs: Vec<(String, String)>,
    /// Byte range of the tag itself, from '<' to just after '>'.
    start: usize,
    end: usize,
}

impl Tag {
    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    pub fn has_class(&self, class: &str) -> bool {
        self.attr("class")
            .is_some_and(|c| c.split_whitespace().any(|x| x == class))
    }
}

/// A small HTML tag scanner: enough to read attributes, not a full parser.
/// Comments and the contents of <script> and <style> are skipped, as their
/// text is not markup. Every stop is at an ASCII byte, so slicing the &str
/// there is always on a character boundary.
pub fn tags(html: &str) -> Vec<Tag> {
    let b = html.as_bytes();
    let n = b.len();
    let mut out = Vec::new();
    let mut i = 0;
    // Lower-cased once, only if the page has a <script> or <style>: same
    // byte indexes as `html` (ASCII only changes).
    let mut lower: Option<String> = None;
    while let Some(off) = html[i..].find('<') {
        i += off + 1;
        if html[i..].starts_with("!--") {
            i = html[i..].find("-->").map_or(n, |e| i + e + 3);
            continue;
        }
        let start = i;
        while i < n && (b[i].is_ascii_alphanumeric() || b[i] == b'-') {
            i += 1;
        }
        if i == start {
            continue; // "</p>", "<!DOCTYPE", a lone "<"
        }
        let name = html[start..i].to_ascii_lowercase();
        let tag_start = start - 1;
        let mut attrs = Vec::new();
        loop {
            while i < n && (b[i].is_ascii_whitespace() || b[i] == b'/') {
                i += 1;
            }
            if i >= n || b[i] == b'>' {
                i = (i + 1).min(n);
                break;
            }
            let ns = i;
            while i < n && !b[i].is_ascii_whitespace() && !matches!(b[i], b'=' | b'>' | b'/') {
                i += 1;
            }
            let key = html[ns..i].to_ascii_lowercase();
            while i < n && b[i].is_ascii_whitespace() {
                i += 1;
            }
            let mut value = "";
            if i < n && b[i] == b'=' {
                i += 1;
                while i < n && b[i].is_ascii_whitespace() {
                    i += 1;
                }
                if i < n && (b[i] == b'"' || b[i] == b'\'') {
                    let q = b[i];
                    let vs = i + 1;
                    i = vs;
                    while i < n && b[i] != q {
                        i += 1;
                    }
                    value = &html[vs..i];
                    i = (i + 1).min(n);
                } else {
                    let vs = i;
                    while i < n && !b[i].is_ascii_whitespace() && b[i] != b'>' {
                        i += 1;
                    }
                    value = &html[vs..i];
                }
            }
            if key.is_empty() {
                i += 1; // a stray '=': step over it so the loop always advances
                continue;
            }
            attrs.push((key, decode_entities(value)));
        }
        let tag_end = i;
        if name == "script" || name == "style" {
            let end = format!("</{name}");
            let lower = lower.get_or_insert_with(|| html.to_ascii_lowercase());
            i = lower[i..].find(&end).map_or(n, |e| i + e);
        }
        out.push(Tag {
            name,
            attrs,
            start: tag_start,
            end: tag_end,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const UP: &str = "https://blog.example/wp-content/uploads/";

    fn guess_paths(image: &str, deep: bool) -> Vec<String> {
        guesses(&Url::parse(&format!("{UP}{image}")).unwrap(), deep)
            .into_iter()
            .map(|g| g.url.as_str().strip_prefix(UP).unwrap().to_string())
            .collect()
    }

    fn assert_guessed(image: &str, video: &str) {
        let all = guess_paths(image, false);
        assert!(
            all.iter().any(|g| g == video),
            "{image}: {video} not in {all:?}"
        );
    }

    #[test]
    fn post_names() {
        let home = Url::parse("https://b.example/blog/").unwrap();
        let uploads = uploads_of(&home, []);
        let paths = |url: &str, deep| -> Vec<String> {
            post_guesses(&home, &uploads, url, "2026-01-05T09:00:00Z", deep)
                .into_iter()
                .map(|g| format!("{} {}", g.tier, g.url.path()))
                .collect()
        };
        assert_eq!(
            paths("https://b.example/blog/2026/01/caf%C3%A9-night/", false),
            ["2 /blog/wp-content/uploads/2026/01/caf%C3%A9-night.mp4"]
        );
        let deep = paths("https://b.example/blog/my-post", true);
        assert!(deep.contains(&"3 /blog/wp-content/uploads/2025/12/my-post.mp4".to_string()));
        assert!(deep.contains(&"3 /blog/wp-content/uploads/2026/01/my-post.webm".to_string()));
        assert!(paths("https://b.example/blog/?p=12", true).is_empty());
        assert!(paths("https://b.example/blog/archives/12", true).is_empty());
        assert!(post_guesses(&home, &uploads, "https://b.example/blog/x/", "", false).is_empty());
    }

    /// The uploads folder comes from where the pictures are: under a prefix
    /// the blog's address does not have, or on another host.
    #[test]
    fn uploads_folder_from_the_files() {
        let home = Url::parse("https://b.example/").unwrap();
        let u = |s: &str| Url::parse(s).unwrap();
        let img = u("https://b.example/blog/wp-content/uploads/2026/01/a-1024x576.jpg?v=2");
        assert_eq!(
            uploads_of(&home, [&u("https://b.example/x.png"), &img]).as_str(),
            "https://b.example/blog/wp-content/uploads/"
        );
        let cdn = u("https://cdn.example/site/wp-content/uploads/2026/01/a.jpg");
        assert_eq!(
            uploads_of(&home, [&cdn]).as_str(),
            "https://cdn.example/site/wp-content/uploads/"
        );
        assert_eq!(
            uploads_of(&home, []).as_str(),
            "https://b.example/wp-content/uploads/"
        );
        let guesses = post_guesses(
            &home,
            &uploads_of(&home, [&img]),
            "https://b.example/blog/2026/01/my-post/",
            "2026-01-05T09:00:00Z",
            false,
        );
        assert_eq!(
            guesses[0].url.as_str(),
            "https://b.example/blog/wp-content/uploads/2026/01/my-post.mp4"
        );
    }

    /// The minimum table of PROMPT.md, plus the 250x175 cases.
    #[test]
    fn required_guesses() {
        assert_guessed("2026/12/a-1024x576.jpg", "2026/12/a.mp4");
        assert_guessed("2026/12/a.png", "2026/12/a.mp4");
        assert_guessed("2026/12/a-scaled.jpg", "2026/12/a.mp4");
        assert_guessed("2026/12/a-mp4-image-300x169.jpg", "2026/12/a.mp4");
        assert_guessed("2026/12/a-300x200.jpg.webp", "2026/12/a.mp4");
        assert_guessed("2026/12/clip-1920x1080.jpg", "2026/12/clip.mp4");
        assert_guessed("2026/12/clip-1920x1080.jpg", "2026/12/clip-1920x1080.mp4");
        assert_guessed(
            "sites/3/2026/12/%C3%A9t%C3%A9-1-300x200.jpg",
            "sites/3/2026/12/%C3%A9t%C3%A9-1.mp4",
        );
        // The same, written unencoded in the page.
        assert_guessed(
            "sites/3/2026/12/été-1-300x200.jpg",
            "sites/3/2026/12/%C3%A9t%C3%A9-1.mp4",
        );
        assert_guessed("2026/12/slug-250x175.jpg", "2026/12/slug.mp4");
        assert_guessed("2026/12/250x175.jpg", "2026/12/250x175.mp4");
    }

    #[test]
    fn tier_one_is_first_and_alone() {
        let g = guesses(
            &Url::parse(&format!("{UP}2026/12/a-1024x576.jpg")).unwrap(),
            false,
        );
        assert_eq!((g[0].tier, g[0].rule.as_str()), (1, "base"));
        assert_eq!(g.iter().filter(|g| g.tier == 1).count(), 1);
        assert!(g.iter().all(|g| g.tier <= 2), "tier 3 needs --deep");
        // Tiers never go backwards.
        assert!(g.windows(2).all(|w| w[0].tier <= w[1].tier));
    }

    #[test]
    fn tier_two_covers_extensions_and_resolution() {
        let all = guess_paths("2026/12/a-1024x576.jpg", false);
        for v in [
            "a.webm",
            "a.mov",
            "a.m4v",
            "a.ogv",
            "a.MP4",
            "a.MOV",
            "a-1024x576.mp4",
        ] {
            assert!(all.contains(&format!("2026/12/{v}")), "{v}");
        }
        assert_guessed("2026/12/a-rotated.jpg", "2026/12/a.mp4");
        assert_guessed("2026/12/a-e1700000000000-1024x576.jpg", "2026/12/a.mp4");
    }

    #[test]
    fn tier_three_only_when_deep() {
        let deep = guess_paths("2026/10/a-poster-1024x576.jpg", true);
        for v in [
            "2026/10/a.mp4",
            "2026/09/a-poster.mp4",
            "2026/11/a-poster.mp4",
            "2026/10/a-poster-1080p.mp4",
            "2026/10/a-poster.mkv",
        ] {
            assert!(deep.contains(&v.to_string()), "{v} not in {deep:?}");
        }
        assert!(
            !guess_paths("2026/10/a-poster-1024x576.jpg", false)
                .contains(&"2026/10/a.mp4".to_string())
        );
        // Year boundaries.
        assert!(guess_paths("2026/01/b.jpg", true).contains(&"2025/12/b.mp4".to_string()));
        assert!(guess_paths("2026/12/b.jpg", true).contains(&"2027/01/b.mp4".to_string()));
        assert!(guess_paths("2026/12/b-1.jpg", true).contains(&"2026/12/b.mp4".to_string()));
        assert!(
            guess_paths("2026/12/My_Clip.jpg", true).contains(&"2026/12/my_clip.mp4".to_string())
        );
        assert!(
            guess_paths("2026/12/My_Clip.jpg", true).contains(&"2026/12/My-Clip.mp4".to_string())
        );
    }

    #[test]
    fn guesses_are_capped_and_unique() {
        let g = guesses(
            &Url::parse(&format!("{UP}2026/12/a-poster-e123-scaled-1024x576.jpg")).unwrap(),
            true,
        );
        assert!(g.len() <= MAX_GUESSES);
        let unique: HashSet<_> = g.iter().map(|g| g.url.as_str()).collect();
        assert_eq!(unique.len(), g.len());
    }

    #[test]
    fn not_an_image_gives_no_guess() {
        assert!(guess_paths("2026/12/readme", false).is_empty());
        assert!(guess_paths("2026/12/a.mp4", false).is_empty());
    }

    #[test]
    fn collect_reads_every_kind_of_attribute() {
        let base = Url::parse("https://blog.example/2026/12/post/").unwrap();
        let html = r#"<!-- <img src="/wp-content/uploads/2026/12/comment.jpg"> -->
            <meta property="og:image" content="https://blog.example/wp-content/uploads/2026/12/og.jpg?v=2">
            <img src="/wp-content/uploads/2026/12/a-300x169.jpg"
                 srcset="/wp-content/uploads/2026/12/a-300x169.jpg 300w, /wp-content/uploads/2026/12/a-1024x576.jpg 1024w">
            <img data-lazy-src='../../../wp-content/uploads/2026/12/lazy.png' src="data:image/gif;base64,R0">
            <img data-src=https://i0.wp.com/blog.example/wp-content/uploads/2026/12/proxied.jpg?resize=300 alt=x>
            <img data-orig-file="/wp-content/uploads/2026/12/orig.jpg">
            <video poster="/wp-content/uploads/2026/12/poster.jpg"><source src="/wp-content/uploads/2026/12/direct.mp4"></video>
            <a href="/wp-content/uploads/2026/12/linked.jpg?a=1&amp;b=2">x</a>
            <img src="/wp-content/themes/t/logo.png">
            <script>var s = '<img src="/wp-content/uploads/2026/12/script.jpg">';</script>"#;
        let f = collect(html, &base);
        let paths: Vec<&str> = f.images.iter().map(|u| u.path()).collect();
        let p = |n: &str| format!("/wp-content/uploads/2026/12/{n}");
        assert_eq!(
            paths,
            [
                "og.jpg",
                "a-1024x576.jpg",
                "lazy.png",
                "proxied.jpg",
                "orig.jpg",
                "poster.jpg",
                "linked.jpg"
            ]
            .map(p)
        );
        assert!(
            f.images
                .iter()
                .all(|u| u.query().is_none() && u.host_str() == Some("blog.example"))
        );
        assert_eq!(f.videos.len(), 1);
        assert_eq!(f.videos[0].path(), p("direct.mp4"));
    }

    #[test]
    fn grouping_prefers_the_original() {
        let base = Url::parse("https://b.example/").unwrap();
        let f = sort_urls(
            [
                "/wp-content/uploads/2026/12/a-300x169.jpg",
                "/wp-content/uploads/2026/12/a.jpg",
                "/wp-content/uploads/2026/12/a-1024x576.jpg",
            ],
            &base,
        );
        assert_eq!(f.images.len(), 1);
        assert_eq!(f.images[0].path(), "/wp-content/uploads/2026/12/a.jpg");
        let f = sort_urls(
            [
                "/wp-content/uploads/a-300x169.jpg",
                "/wp-content/uploads/a-1024x576.jpg",
            ],
            &base,
        );
        assert_eq!(f.images[0].path(), "/wp-content/uploads/a-1024x576.jpg");
        let f = sort_urls(
            [
                "/wp-content/uploads/a-1024x576.jpg",
                "/wp-content/uploads/a-scaled.jpg",
            ],
            &base,
        );
        assert_eq!(f.images.len(), 1);
        assert_eq!(f.images[0].path(), "/wp-content/uploads/a-scaled.jpg");
    }

    /// Built from the structure of the real blog's post pages (names changed):
    /// logo, favicon, sidebar, profile photos and related posts around the post.
    #[test]
    fn post_page_reads_only_the_post() {
        let base = Url::parse("https://b.example/post-1/").unwrap();
        let html = r#"<html><head>
            <link rel="icon" href="/wp-content/uploads/2020/05/favicon-1-225x225.jpeg">
            <meta property="og:image" content="https://b.example/wp-content/uploads/2026/12/post-1.jpg">
            </head><body class="post-template-default single single-post">
            <header><img src="/wp-content/uploads/2020/05/site-logo.png"></header>
            <main><article class="post-1 post">
              <div class="entry-content">
                <p>Text</p><div class="wp-block-image"><div><img src="/wp-content/uploads/2026/12/post-1-1024x576.jpg"></div></div>
                <p><a href="/wp-content/uploads/2026/12/post-1.mp4">Video</a></p>
                <img class="related-thumb" src="/wp-content/uploads/2025/01/post-20.jpg">
                <div id="jp-relatedposts"><div><img src="/wp-content/uploads/2025/05/post-21.jpg"></div></div>
                <p>After the related block <img src="/wp-content/uploads/2026/12/post-1-second.jpg"></p>
              <div id="comments" class="comments-area"><ol class="comment-list"><li>
                  <img class="avatar" src="/wp-content/uploads/ultimatemember/123456/profile_photo-80x80.jpeg">
                  Nice!</li></ol></div>
              </div>
              <div class="related-posts"><img src="/wp-content/uploads/2026/03/post-22.jpg"></div>
            </article></main>
            <aside><img src="/wp-content/uploads/ultimatemember/333333/profile_photo-190x190.jpg">
              <img src="/wp-content/uploads/2026/04/post-23.jpg"></aside>
            <footer><img src="/wp-content/uploads/2022/10/footer-logo.png"></footer></body></html>"#;
        let f = collect_post_page(html, &base);
        let paths: Vec<&str> = f.images.iter().map(|u| u.path()).collect();
        // og:image and the 1024 size are one image: the original is kept.
        assert_eq!(
            paths,
            [
                "/wp-content/uploads/2026/12/post-1.jpg",
                "/wp-content/uploads/2026/12/post-1-second.jpg"
            ]
        );
        assert_eq!(f.videos.len(), 1);
        assert_eq!(f.videos[0].path(), "/wp-content/uploads/2026/12/post-1.mp4");
    }

    #[test]
    fn post_page_fallbacks() {
        let base = Url::parse("https://b.example/p/").unwrap();
        let img = |n: &str| format!(r#"<img src="/wp-content/uploads/2026/12/{n}.jpg">"#);
        let only = |html: &str| -> Vec<String> {
            collect_post_page(html, &base)
                .images
                .iter()
                .map(|u| u.path().rsplit('/').next().unwrap().to_string())
                .collect()
        };
        // No content class: the <article>.
        assert_eq!(
            only(&format!(
                "{}<article>{}</article>{}",
                img("logo"),
                img("a"),
                img("side")
            )),
            ["a.jpg"]
        );
        // Nested elements of the same name close correctly.
        assert_eq!(
            only(&format!(
                r#"<div class="entry-content"><div>{}</div>{}</div><div>{}</div>"#,
                img("a"),
                img("b"),
                img("side")
            )),
            ["a.jpg", "b.jpg"]
        );
        // Comments inside the <article> are cut too.
        assert_eq!(
            only(&format!(
                r#"<article>{}<section class="comments"><div>{}</div></section></article>"#,
                img("a"),
                img("avatar")
            )),
            ["a.jpg"]
        );
        // Nothing to go by: the whole page.
        assert_eq!(
            only(&format!("{}{}", img("a"), img("b"))),
            ["a.jpg", "b.jpg"]
        );
    }

    #[test]
    fn tier2_is_skipped_after_30_misses() {
        let mut t = Tier2::default();
        t = t.learn(true, false, false);
        for _ in 0..29 {
            assert!(t.try_now());
            t = t.learn(false, true, false);
        }
        assert!(!t.skipped);
        // A base find in between changes nothing: skipping is decided when
        // base fails.
        t = t.learn(true, false, false);
        assert!(!t.skipped);
        t = t.learn(false, true, false);
        assert!(t.skipped);
        assert!(
            t.describe()
                .starts_with("tier 2 skipped: base found 2, tier 2 found nothing in 30")
        );
    }

    #[test]
    fn skipped_tier2_samples_one_in_twenty_and_comes_back() {
        let mut t = Tier2 {
            skipped: true,
            base_found: 50,
            misses: 40,
            since_skip: 0,
        };
        let mut sampled = 0;
        for _ in 0..40 {
            let now = t.try_now();
            sampled += u32::from(now);
            t = t.learn(false, now, false);
        }
        assert_eq!(sampled, 2, "1 in 20 images where base failed");
        assert!(t.skipped);
        // Base successes do not count as samples.
        let before = t.since_skip;
        t = t.learn(true, false, false);
        assert_eq!(t.since_skip, before);
        // One tier-2 find turns it back on, and the count starts over.
        t = t.learn(false, true, true);
        assert_eq!((t.skipped, t.misses), (false, 0));
        assert!(t.try_now());
    }

    #[test]
    fn videos_hidden_in_players_scripts_and_json() {
        let base = Url::parse("https://b.example/p/").unwrap();
        let html = r#"<div class="entry-content">
          <div class="elementor-widget-video" data-settings="{&quot;hosted_url&quot;:{&quot;url&quot;:&quot;https:\/\/b.example\/wp-content\/uploads\/2026\/12\/el.mp4&quot;}}"></div>
          <script type="application/json" class="wp-playlist-script">{"tracks":[{"src":"https:\/\/b.example\/wp-content\/uploads\/2026\/12\/list.webm?_=1"}]}</script>
          <script>jwplayer("p").setup({file: 'https://cdn.example/stream/master.m3u8', image: "/a.jpg"});</script>
          <video data-setup='{"sources":[{"src":"/wp-content/uploads/2026/12/vjs.MOV"}]}'></video>
          <p>Not a video: https://b.example/page.mp4.html and https://b.example/a.jpg</p>
        </div>"#;
        let found = collect_post_page(html, &base);
        let v: Vec<&str> = found.videos.iter().map(Url::as_str).collect();
        assert_eq!(
            v,
            [
                "https://b.example/wp-content/uploads/2026/12/el.mp4",
                "https://b.example/wp-content/uploads/2026/12/list.webm",
                "https://cdn.example/stream/master.m3u8",
                "https://b.example/wp-content/uploads/2026/12/vjs.MOV",
            ]
        );
        // Custom fields in the API's JSON.
        let json = r#"{"acf":{"clip":"https:\/\/b.example\/wp-content\/uploads\/2026\/12\/acf.mp4"},"meta":{"v":"https:\u002F\u002Fb.example\u002Fx.mpd"}}"#;
        assert_eq!(
            text_videos(json),
            [
                "https://b.example/wp-content/uploads/2026/12/acf.mp4",
                "https://b.example/x.mpd"
            ]
        );
    }

    #[test]
    fn sniffing() {
        assert_eq!(sniff(b"#EXTM3U\n#EXT-X-VERSION:3"), Some("hls"));
        assert_eq!(
            sniff(b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<MPD xmlns=\"urn:mpeg:dash\""),
            Some("dash")
        );
        assert_eq!(sniff(b"<?xml version=\"1.0\"?><rss>"), None);
        let mp4 = b"\0\0\0\x20ftypisom\0\0\x02\0";
        assert_eq!(sniff(mp4), Some("mp4"));
        assert_eq!(sniff(b"\0\0\0\x14ftypqt  \0\0"), Some("mov"));
        assert_eq!(
            sniff(b"\x1a\x45\xdf\xa3\x9f\x42\x86\x81\x01\x42\x82\x84webm"),
            Some("webm")
        );
        assert_eq!(
            sniff(b"\x1a\x45\xdf\xa3\x9f\x42\x86\x81\x01\x42\x82\x88matroska"),
            Some("mkv")
        );
        assert_eq!(sniff(b"OggS\0\x02"), Some("ogv"));
        assert_eq!(sniff(b"FLV\x01\x05\0\0\0\x09"), Some("flv"));
        assert_eq!(
            sniff(b"\x30\x26\xb2\x75\x8e\x66\xcf\x11\xa6\xd9"),
            Some("wmv")
        );
        assert_eq!(sniff(b"\0\0\x01\xba\x44"), Some("mpeg"));
        assert_eq!(sniff(b"RIFF\0\0\0\0AVI LIST"), Some("avi"));
        assert_eq!(sniff(b"<!DOCTYPE html><html>"), None);
        assert_eq!(sniff(b"\xff\xd8\xff\xe0\0\x10JFIF"), None);
        assert_eq!(sniff(b""), None);
    }

    #[test]
    fn entities() {
        assert_eq!(
            decode_entities("a&amp;b &lt;&#39;&#x27;&quot; &unknown; & end"),
            "a&b <''\" &unknown; & end"
        );
        assert_eq!(decode_entities("&#233;t&#xE9;"), "été");
    }

    #[test]
    fn size_suffix_needs_a_dash_and_digits() {
        assert_eq!(strip_size("a-1024x576"), ("a", Some((1024, 576))));
        assert_eq!(strip_size("250x175"), ("250x175", None));
        assert_eq!(strip_size("a-1024x"), ("a-1024x", None));
        assert_eq!(strip_size("a-+1x2"), ("a-+1x2", None));
        assert_eq!(strip_edit("a-e1700000000000-scaled"), "a");
        assert_eq!(strip_edit("a-edge"), "a-edge");
    }
}
