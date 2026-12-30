//! Where a blog's posts and videos are listed from: the WordPress REST API
//! (media, posts, pages, public custom post types, attachments), the RSS
//! feed, and the sitemaps. Every source is public and unauthenticated: never
//! a token, a login, a nonce or `context=edit`.
//!
//! Each source is a `Listing` read page by page, newest first; `scan` decides
//! how far to read. The parsers are pure and tested on fixed answers.

use quick_xml::events::Event;
use quick_xml::reader::Reader;
use std::collections::HashMap;

use serde_json::Value;
use url::Url;

use crate::batch;
use crate::finder::{self, Found};
use crate::http::{Client, Page};

/// The REST API's page size: its maximum, for the fewest requests.
pub const PER_PAGE: usize = 100;
/// Asked inline with each post: the featured image, which is not in the
/// content, and the categories and tags, for `exclude`.
pub const EMBED: &str = "wp:featuredmedia,wp:term";
/// Only what `parse_media` reads: a media item is otherwise mostly the
/// sizes of every thumbnail, about 10 times bigger.
const MEDIA_FIELDS: &str = "id,source_url,mime_type,post,date_gmt,media_details.filesize";

/// One page of `/wp/v2/media` of a type. Images only when they belong to
/// no post (`parent=0`): the others are guessed from through their post.
pub fn media_query(kind: &str, page: usize) -> Vec<(&'static str, String)> {
    let mut q = vec![
        ("per_page", PER_PAGE.to_string()),
        ("page", page.to_string()),
        ("media_type", kind.to_string()),
        ("_fields", MEDIA_FIELDS.into()),
    ];
    if kind == "image" {
        q.push(("parent", "0".into()));
    }
    q
}

/// The attachments of posts (`ids` comma-separated), one page.
pub fn attachments_query(ids: &str, page: usize) -> Vec<(&'static str, String)> {
    vec![
        ("parent", ids.to_string()),
        ("per_page", PER_PAGE.to_string()),
        ("page", page.to_string()),
        ("_fields", MEDIA_FIELDS.into()),
    ]
}

/// The ids of a content listing's newest page only: a rescan asks this
/// first, and the full page (content, `_embed`, often 1 MB) only when one
/// of them is new.
pub fn ids_query() -> Vec<(&'static str, String)> {
    vec![("per_page", PER_PAGE.to_string()), ("_fields", "id".into())]
}

/// The REST API of a blog, through `/wp-json/` or, when pretty permalinks
/// are off, `/?rest_route=`.
#[derive(Clone, Debug, PartialEq)]
pub struct Api {
    root: Url,
    pretty: bool,
}

impl Api {
    /// Whether `route` stays inside this API once joined. The blog's own
    /// `/wp/v2/types` names the custom routes: `\\other.example/x`, a tab,
    /// `//` or `%2e%2e` would otherwise send the listing to another site.
    pub fn keeps(&self, route: &str) -> bool {
        let u = self.url(route, &[]);
        u.origin() == self.root.origin()
            && (!self.pretty || u.path().starts_with(self.root.path()))
            && !u.path().contains("/../")
    }

    /// `route` is like `wp/v2/media`.
    pub fn url(&self, route: &str, query: &[(&str, String)]) -> Url {
        let mut u = if self.pretty {
            // Joining keeps a blog installed in a sub-folder.
            self.root.join(route).unwrap_or_else(|_| self.root.clone())
        } else {
            let mut u = self.root.clone();
            u.query_pairs_mut()
                .append_pair("rest_route", &format!("/{route}"));
            u
        };
        if !query.is_empty() {
            u.query_pairs_mut().extend_pairs(query);
        }
        u
    }

    #[cfg(test)]
    pub fn new(root: Url, pretty: bool) -> Api {
        Api { root, pretty }
    }

    /// The API found before, from what `describe` said of it.
    pub fn known(blog: &Url, described: &str) -> Option<Api> {
        let home = home(blog);
        match described {
            "/wp-json/" => Some(Api {
                root: home.join("wp-json/").ok()?,
                pretty: true,
            }),
            "/?rest_route=" => Some(Api {
                root: home,
                pretty: false,
            }),
            _ => None,
        }
    }

    pub fn describe(&self) -> &'static str {
        if self.pretty {
            "/wp-json/"
        } else {
            "/?rest_route="
        }
    }
}

/// A blog's address as a folder, so relative joins stay inside it.
pub fn home(blog: &Url) -> Url {
    let mut u = blog.clone();
    u.set_query(None);
    u.set_fragment(None);
    if !u.path().ends_with('/') {
        u.set_path(&format!("{}/", u.path()));
    }
    u
}

/// Finds the REST API. `Ok(Err(why))`: the blog closes it (fall back to RSS);
/// `Err`: network trouble, which says nothing about the API (try later).
pub fn find_api(client: &Client, blog: &Url) -> Result<Result<Api, String>, String> {
    let home = home(blog);
    let tries = [
        (home.join("wp-json/").map_err(|e| e.to_string())?, true),
        (
            {
                let mut u = home.clone();
                u.query_pairs_mut().append_pair("rest_route", "/");
                u
            },
            false,
        ),
    ];
    let mut why = String::new();
    for (url, pretty) in tries {
        let page = client.text(&url).map_err(|e| e.to_string())?;
        // A 5xx in JSON is the API failing for now; a 5xx page is a firewall
        // (Cloudflare's challenge), which closes the API to us.
        if page.status >= 500 && serde_json::from_str::<Value>(&page.body).is_ok() {
            return Err(format!("{url} answered {}", page.status));
        }
        match closed(&page) {
            None => {
                return Ok(Ok(Api {
                    root: if pretty { url } else { home },
                    pretty,
                }));
            }
            Some(w) => why = w,
        }
    }
    Ok(Err(why))
}

/// The API if it can be used: found, and listing its posts (DRY: scan and
/// probe decide alike). `Ok(Err(why))`: read the feed instead.
pub fn usable_api(client: &Client, blog: &Url) -> Result<Result<Api, String>, String> {
    let api = match find_api(client, blog)? {
        Ok(api) => api,
        Err(why) => return Ok(Err(why)),
    };
    Ok(match hides_posts(client, &api, blog)? {
        None => Ok(api),
        Some(why) => Err(why),
    })
}

/// Why an API that answers its index still cannot be used, or None. A
/// firewall such as Cloudflare may let the index through and answer the
/// lists with a challenge page or nothing at all; pressreel never tries to
/// get past it, it reads the feed instead. An empty list is believed only
/// when the feed is empty too.
pub fn hides_posts(client: &Client, api: &Api, blog: &Url) -> Result<Option<String>, String> {
    let url = api.url("wp/v2/posts", &[("per_page", "1".into())]);
    let page = client.text(&url).map_err(|e| e.to_string())?;
    let listed = serde_json::from_str::<Value>(&page.body)
        .ok()
        .and_then(|v| v.as_array().map(|a| !a.is_empty()));
    match listed {
        Some(true) => Ok(None),
        None if page.body.trim().is_empty() => Ok(Some(format!(
            "the REST API's post list answers {} with nothing (a firewall?)",
            page.status
        ))),
        None => Ok(Some(format!(
            "the REST API's post list answers {} with a page, not JSON (a firewall?)",
            page.status
        ))),
        Some(false) => {
            let feed = find_feed(client, blog)?;
            let p = client.text(&feed).map_err(|e| e.to_string())?;
            let items = if p.status == 200 {
                parse_feed(&p.body).map_or(0, |i| i.len())
            } else {
                0
            };
            Ok((items > 0).then(|| "the REST API lists no posts, but the feed does".into()))
        }
    }
}

/// Why an API answer means "closed", or None if it is the API's index.
/// Pure. Closed: 401, 403, 404, `rest_disabled` and the like, or not JSON
/// (a theme's page answering every address).
pub fn closed(page: &Page) -> Option<String> {
    let json: Option<Value> = serde_json::from_str(&page.body).ok();
    if page.status == 200
        && let Some(j) = &json
        && j.get("routes").is_some_and(Value::is_object)
    {
        return None;
    }
    Some(
        match json
            .as_ref()
            .and_then(|j| j.get("code"))
            .and_then(Value::as_str)
        {
            Some(code) => format!("the REST API answers {} ({code})", page.status),
            None if page.status != 200 => format!("the REST API answers {}", page.status),
            None => "the REST API address shows a page, not the API".into(),
        },
    )
}

// --- What a listing gives -----------------------------------------------------

/// A post, page or custom post, from any source.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Post {
    /// Unique in its blog: the WordPress id when known (API, `?p=` GUIDs),
    /// else the GUID, else the permalink.
    pub key: String,
    pub url: String,
    pub title: String,
    pub published: String,
    pub found: Found,
    /// `api-content`, `rss` or `sitemap`: for the videos it links.
    pub source: &'static str,
    /// The source gave no content: read the post page.
    pub read_page: bool,
    /// Its categories and tags, names and slugs, lower-case (for `exclude`).
    pub terms: Vec<String>,
}

/// An item of the media library.
#[derive(Clone, Debug, PartialEq)]
pub struct Media {
    pub id: u64,
    pub url: String,
    pub mime: String,
    /// The post it was uploaded for; None when it belongs to no post.
    pub post: Option<u64>,
    pub size: Option<u64>,
    pub published: String,
}

impl Media {
    /// By its type or by its file name: blogs fill in either.
    pub fn is_video(&self) -> bool {
        self.mime.starts_with("video/") || finder::video_format(&self.url).is_some()
    }
}

#[derive(Debug, PartialEq)]
pub enum Entry {
    Post(Post),
    /// A video in the media library: no guess needed.
    Video(Media),
    /// An image in the media library that belongs to no post: guessed from.
    Image(Media),
}

/// One page of a listing.
#[derive(Debug, Default)]
pub struct Fetched {
    pub entries: Vec<Entry>,
    /// No page after this one.
    pub last: bool,
    /// For the next conditional request of page 1 (RSS).
    pub etag: String,
    pub last_modified: String,
    /// 304: nothing changed since the last scan.
    pub unchanged: bool,
}

/// A source of posts or videos, read page by page, newest first.
#[derive(Clone, Debug, PartialEq)]
pub enum Listing {
    /// `/wp/v2/media?media_type=…`: `video`, `application` (videos the site
    /// labels oddly) or `image` (pictures that belong to no post).
    Media(&'static str),
    /// `/wp/v2/posts`, `/wp/v2/pages`, a public custom post type.
    Content(String),
    /// The RSS feed, `?paged=2, 3…`.
    Rss(Url),
    /// The post sitemaps, one per page.
    Sitemaps(Vec<Url>),
}

impl Listing {
    /// The name its progress is saved under.
    pub fn name(&self) -> String {
        match self {
            Listing::Media(t) => format!("media:{t}"),
            Listing::Content(r) => format!("content:{r}"),
            Listing::Rss(_) => "rss".into(),
            Listing::Sitemaps(_) => "sitemaps".into(),
        }
    }
}

/// What `fetch` needs to know about a page.
pub struct Want<'a> {
    pub page: usize,
    pub etag: &'a str,
    pub last_modified: &'a str,
}

/// Reads one page of a listing. Err: network trouble or an answer that says
/// nothing (5xx), so the page is tried again later.
pub fn fetch(
    client: &Client,
    api: Option<&Api>,
    listing: &Listing,
    want: Want,
) -> Result<Fetched, String> {
    let n = want.page;
    match listing {
        Listing::Media(_) | Listing::Content(_) => {
            let api = api.ok_or("no REST API")?;
            let (route, q) = match listing {
                Listing::Media(kind) => ("wp/v2/media", media_query(kind, n)),
                Listing::Content(route) => (
                    route.as_str(),
                    vec![
                        ("per_page", PER_PAGE.to_string()),
                        ("page", n.to_string()),
                        ("_embed", EMBED.into()),
                    ],
                ),
                _ => unreachable!("matched above"),
            };
            let url = api.url(route, &q);
            let page = client.text(&url).map_err(|e| e.to_string())?;
            match page.status {
                200 => {}
                // Past the last page, or a type that needs a login: nothing more.
                400 | 401 | 403 | 404 => {
                    return Ok(Fetched {
                        last: true,
                        ..Fetched::default()
                    });
                }
                s => return Err(format!("{url} answered {s}")),
            }
            // Parsed once: the count of items says whether a page follows.
            let items = json_list(&page.body).map_err(|e| format!("{url}: {e}"))?;
            let count = items.len();
            let entries = match listing {
                Listing::Media(kind) => media_of(&items)
                    .into_iter()
                    .filter_map(|m| media_entry(kind, m))
                    .collect(),
                _ => posts_of(items, &page.url)
                    .into_iter()
                    .map(Entry::Post)
                    .collect(),
            };
            Ok(Fetched {
                entries,
                last: page
                    .total_pages
                    .map_or(count < PER_PAGE, |t| n >= t as usize),
                ..Fetched::default()
            })
        }
        Listing::Rss(feed) => {
            let url = page_url(feed, n);
            let page = if n == 1 {
                client.text_if_changed(&url, want.etag, want.last_modified)
            } else {
                client.text(&url)
            }
            .map_err(|e| e.to_string())?;
            match page.status {
                304 => {
                    return Ok(Fetched {
                        last: true,
                        unchanged: true,
                        etag: want.etag.into(),
                        last_modified: want.last_modified.into(),
                        ..Fetched::default()
                    });
                }
                // `?paged` past the end.
                404 if n > 1 => {
                    return Ok(Fetched {
                        last: true,
                        ..Fetched::default()
                    });
                }
                200 => {}
                s => return Err(format!("{url} answered {s}")),
            }
            let items =
                parse_feed(&page.body).map_err(|e| format!("{url}: not a readable feed: {e}"))?;
            Ok(Fetched {
                last: items.is_empty(),
                entries: items
                    .into_iter()
                    .filter_map(|i| post_from_item(i, &page.url))
                    .map(Entry::Post)
                    .collect(),
                etag: page.etag,
                last_modified: page.last_modified,
                unchanged: false,
            })
        }
        Listing::Sitemaps(children) => {
            let Some(url) = children.get(n - 1) else {
                return Ok(Fetched {
                    last: true,
                    ..Fetched::default()
                });
            };
            let page = client.text(url).map_err(|e| e.to_string())?;
            let entries = if page.status == 200 {
                sitemap_posts(&parse_sitemap(&page.body).1, &page.url)
            } else {
                Vec::new()
            };
            Ok(Fetched {
                entries,
                last: n >= children.len(),
                ..Fetched::default()
            })
        }
    }
}

/// The newest `n` posts of a posts listing (API or feed), for `--last`
/// and probe: nothing about the listing is saved.
pub fn newest(
    client: &Client,
    api: Option<&Api>,
    listing: &Listing,
    n: usize,
) -> Result<Vec<Post>, String> {
    let mut posts = Vec::new();
    for page in 1.. {
        let want = Want {
            page,
            etag: "",
            last_modified: "",
        };
        let f = fetch(client, api, listing, want)?;
        let empty = f.entries.is_empty();
        posts.extend(f.entries.into_iter().filter_map(|e| match e {
            Entry::Post(p) => Some(p),
            _ => None,
        }));
        if posts.len() >= n || f.last || empty {
            break;
        }
    }
    posts.truncate(n);
    Ok(posts)
}

/// Entries of a media page. Media of type `application` count only when
/// their file is a video; images only when they belong to no post (the
/// others are guessed from through their post).
fn media_entry(kind: &str, m: Media) -> Option<Entry> {
    match kind {
        "image" => m.post.is_none().then_some(Entry::Image(m)),
        "application" => finder::video_format(&m.url)
            .is_some()
            .then_some(Entry::Video(m)),
        _ => Some(Entry::Video(m)),
    }
}

/// The items of an API answer, which is a JSON list.
fn json_list(json: &str) -> Result<Vec<Value>, String> {
    serde_json::from_str(json).map_err(|e| format!("not JSON: {e}"))
}

/// The REST content routes: posts, pages and every public custom post type
/// of `/wp/v2/types`. WordPress's own types (menus, blocks, templates, fonts)
/// hold no posts; attachments are read through `media`.
pub fn content_routes(types_json: &str) -> Vec<String> {
    let mut routes = vec!["wp/v2/posts".to_string(), "wp/v2/pages".to_string()];
    let Ok(Value::Object(types)) = serde_json::from_str::<Value>(types_json) else {
        return routes;
    };
    for (slug, t) in types {
        let (Some(base), ns) = (
            t.get("rest_base").and_then(Value::as_str),
            t.get("rest_namespace")
                .and_then(Value::as_str)
                .unwrap_or("wp/v2"),
        ) else {
            continue;
        };
        if matches!(
            slug.as_str(),
            "post" | "page" | "attachment" | "nav_menu_item"
        ) || slug.starts_with("wp_")
            || base.contains('(')
        {
            continue;
        }
        routes.push(format!("{ns}/{base}"));
    }
    routes
}

/// Posts of a `/wp/v2/posts`-like answer. Pure. A password-protected post's
/// content is never asked for.
#[cfg(test)]
pub fn parse_posts(json: &str, base: &Url) -> Result<Vec<Post>, String> {
    Ok(posts_of(json_list(json)?, base))
}

fn posts_of(items: Vec<Value>, base: &Url) -> Vec<Post> {
    let mut posts = Vec::new();
    for p in items {
        let Some(id) = p.get("id").and_then(Value::as_u64) else {
            continue;
        };
        let rendered = |k: &str| {
            p.get(k)
                .and_then(|v| v.get("rendered"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        let link = p
            .get("link")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let protected = p
            .get("content")
            .and_then(|c| c.get("protected"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let Ok(url) = base.join(&link) else { continue };
        let content = if protected {
            String::new()
        } else {
            rendered("content")
        };
        let mut found = finder::collect(&content, &url);
        // The featured image, after the content's own images.
        if let Some(src) = p
            .pointer("/_embedded/wp:featuredmedia/0/source_url")
            .and_then(Value::as_str)
        {
            let extra = finder::sort_urls([src], &url);
            for i in extra.images {
                if !found.images.contains(&i) {
                    found.images.push(i);
                }
            }
        }
        // `wp:term`: one list per taxonomy (categories, tags, custom ones).
        let terms = p
            .pointer("/_embedded/wp:term")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_array)
            .flatten()
            .flat_map(|t| ["name", "slug"].map(|k| t.get(k).and_then(Value::as_str)))
            .flatten()
            .map(|t| finder::decode_entities(t).to_lowercase())
            .collect();
        let title = finder::decode_entities(&rendered("title"));
        let published = api_date(p.get("date_gmt").and_then(Value::as_str).unwrap_or(""));
        // Custom fields and plugins' data: every other field of the answer
        // (the item itself, no longer needed, so not copied).
        if !protected {
            let mut rest = p;
            if let Some(o) = rest.as_object_mut() {
                o.remove("content");
                o.remove("_links");
            }
            let extra = finder::text_videos(&rest.to_string());
            for v in finder::sort_urls(extra.iter().map(String::as_str), &url).videos {
                if !found.videos.contains(&v) {
                    found.videos.push(v);
                }
            }
        }
        posts.push(Post {
            terms,
            key: id.to_string(),
            url: url.to_string(),
            title,
            published,
            read_page: !protected && content.is_empty(),
            found,
            source: "api-content",
        });
    }
    posts
}

/// Items of a `/wp/v2/media` answer. Pure.
pub fn parse_media(json: &str) -> Result<Vec<Media>, String> {
    Ok(media_of(&json_list(json)?))
}

fn media_of(items: &[Value]) -> Vec<Media> {
    items
        .iter()
        .filter_map(|m| {
            Some(Media {
                id: m.get("id")?.as_u64()?,
                url: m.get("source_url")?.as_str()?.to_string(),
                mime: m
                    .get("mime_type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .into(),
                post: m.get("post").and_then(Value::as_u64).filter(|&p| p > 0),
                size: m.pointer("/media_details/filesize").and_then(Value::as_u64),
                published: api_date(m.get("date_gmt").and_then(Value::as_str).unwrap_or("")),
            })
        })
        .collect()
}

/// `2026-12-02T09:00:00` (the API's `date_gmt`) as UTC with its `Z`.
fn api_date(d: &str) -> String {
    if d.len() == 19 {
        format!("{d}Z")
    } else {
        String::new()
    }
}

/// The attachments of posts, by post: `/wp/v2/media?parent=<id>,<id>…`,
/// one request for a page of posts instead of one per post. Every id is
/// in the answer, with no media if it has none.
pub fn attachments(
    client: &Client,
    api: &Api,
    ids: &[u64],
) -> Result<HashMap<u64, Vec<Media>>, String> {
    let mut by_post: HashMap<u64, Vec<Media>> = ids.iter().map(|&i| (i, Vec::new())).collect();
    let list = ids.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
    // Bounded: 2,000 media for 100 posts is already a gallery blog.
    for n in 1..=MAX_ATTACHMENT_PAGES {
        let url = api.url("wp/v2/media", &attachments_query(&list, n));
        let page = client.text(&url).map_err(|e| e.to_string())?;
        match page.status {
            200 => {}
            // Past the last page, or one post whose media cannot be listed.
            s if (n > 1 || ids.len() == 1) && s < 500 => return Ok(by_post),
            // For many posts, a firewall or a too-long address is not "no
            // media": the posts then ask one by one.
            s => return Err(format!("{url} answered {s}")),
        }
        let media = parse_media(&page.body)?;
        let last = page
            .total_pages
            .map_or(media.len() < PER_PAGE, |t| n >= t as usize);
        for m in media {
            if let Some(v) = m.post.and_then(|p| by_post.get_mut(&p)) {
                v.push(m);
            }
        }
        if last {
            return Ok(by_post);
        }
    }
    Err(format!("over {MAX_ATTACHMENT_PAGES} pages of attachments"))
}

const MAX_ATTACHMENT_PAGES: usize = 20;

/// The ids on the newest page of a content listing (`ids_query`), newest
/// first. None: the API did not say (an error page, or a list a cache may
/// have emptied): read the page itself.
pub fn listed_ids(client: &Client, api: &Api, route: &str) -> Result<Option<Vec<u64>>, String> {
    let page = client
        .text(&api.url(route, &ids_query()))
        .map_err(|e| e.to_string())?;
    if page.status != 200 {
        return Ok(None);
    }
    let ids: Option<Vec<u64>> = json_list(&page.body).ok().and_then(|items| {
        items
            .iter()
            .map(|v| v.get("id").and_then(Value::as_u64))
            .collect()
    });
    Ok(ids.filter(|i| !i.is_empty()))
}

/// Only these posts of a content listing, with their content: a rescan's
/// new posts (about 20 KB instead of the 1-3 MB of a whole page).
pub fn posts_by_id(
    client: &Client,
    api: &Api,
    route: &str,
    ids: &[u64],
) -> Result<Vec<Post>, String> {
    let list = ids.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
    let url = api.url(
        route,
        &[
            ("include", list),
            ("per_page", PER_PAGE.to_string()),
            ("_embed", EMBED.into()),
        ],
    );
    let page = client.text(&url).map_err(|e| e.to_string())?;
    if page.status != 200 {
        return Err(format!("{url} answered {}", page.status));
    }
    let items = json_list(&page.body).map_err(|e| format!("{url}: {e}"))?;
    Ok(posts_of(items, &page.url))
}

/// The custom post types, from `/wp/v2/types`. A blog without the route
/// still has posts and pages.
pub fn routes(client: &Client, api: &Api) -> Result<Vec<String>, String> {
    let url = api.url("wp/v2/types", &[]);
    let page = client.text(&url).map_err(|e| e.to_string())?;
    if page.status >= 500 {
        return Err(format!("{url} answered {}", page.status));
    }
    let mut routes = content_routes(if page.status == 200 { &page.body } else { "" });
    routes.retain(|r| api.keeps(r));
    Ok(routes)
}

// --- RSS ----------------------------------------------------------------------

/// A feed `<item>`, as written in the feed.
#[derive(Debug, Default, PartialEq)]
pub struct Item {
    pub title: String,
    pub link: String,
    pub guid: String,
    pub pub_date: String,
    /// Full content (`content:encoded`); empty when the feed has only excerpts.
    pub content: String,
    /// Addresses from `<enclosure>`, `<media:content>`, `<media:thumbnail>`.
    pub media: Vec<String>,
    /// `<category>`: WordPress writes the post's categories and tags there.
    pub categories: Vec<String>,
}

/// The feed address of a blog: its `<link rel="alternate">`, else `/feed/`.
pub fn find_feed(client: &Client, blog: &Url) -> Result<Url, String> {
    let page = client.text(blog).map_err(|e| e.to_string())?;
    if page.status != 200 {
        return Err(format!(
            "{blog} answered {}; check the address in a browser",
            page.status
        ));
    }
    if is_feed(&page.content_type, &page.body) {
        return Ok(page.url);
    }
    match feed_link(&page.body, &page.url) {
        Some(feed) => Ok(feed),
        None => home(&page.url)
            .join("feed/")
            .map_err(|_| format!("no feed found at {blog}")),
    }
}

pub fn is_feed(content_type: &str, body: &str) -> bool {
    let start = body.trim_start();
    content_type.contains("xml") || start.starts_with("<?xml") || start.starts_with("<rss")
}

fn page_url(feed: &Url, n: usize) -> Url {
    let mut url = feed.clone();
    let others: Vec<(String, String)> = feed
        .query_pairs()
        .filter(|(k, _)| k != "paged")
        .map(|(k, v)| (k.into(), v.into()))
        .collect();
    url.set_query(None);
    if !others.is_empty() || n > 1 {
        let mut q = url.query_pairs_mut();
        q.extend_pairs(others);
        if n > 1 {
            q.append_pair("paged", &n.to_string());
        }
    }
    url
}

/// The key of a feed item: WordPress's GUIDs are `…/?p=<id>`, the same id
/// as in the API, so a blog that switches source keeps its posts.
pub fn item_key(guid: &str, link: &str) -> String {
    if let Ok(u) = Url::parse(guid)
        && let Some((_, id)) = u.query_pairs().find(|(k, _)| k == "p" || k == "page_id")
        && id.parse::<u64>().is_ok()
    {
        return id.into_owned();
    }
    if guid.is_empty() {
        link.into()
    } else {
        guid.into()
    }
}

fn post_from_item(item: Item, feed_url: &Url) -> Option<Post> {
    let url = feed_url.join(&item.link).ok()?;
    let mut found = finder::collect(&item.content, &url);
    let extra = finder::sort_urls(item.media.iter().map(String::as_str), &url);
    found.images.extend(extra.images);
    found.videos.extend(extra.videos);
    Some(Post {
        key: item_key(&item.guid, url.as_str()),
        read_page: item.content.is_empty() || (found.images.is_empty() && found.videos.is_empty()),
        title: item.title,
        published: rfc2822(&item.pub_date),
        url: url.to_string(),
        terms: feed_terms(&item.categories),
        found,
        source: "rss",
    })
}

/// A feed's categories, lower-case, each with the slug WordPress would
/// make of it (a feed has names only; `exclude` may list slugs). Pure.
fn feed_terms(categories: &[String]) -> Vec<String> {
    let mut terms = Vec::new();
    for c in categories {
        let name = c.to_lowercase();
        let slug = slug(&name);
        terms.push(name.clone());
        if slug != name && !slug.is_empty() {
            terms.push(slug);
        }
    }
    terms
}

/// Like WordPress's `sanitize_title`, mostly: letters and digits kept,
/// every run of anything else one `-`, none at the ends ("Sport & Co" is
/// "sport-co"). Accents are kept, where WordPress drops them. Pure.
fn slug(name: &str) -> String {
    name.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

/// `Fri, 25 Dec 2026 09:00:00 +0000` as `2026-12-25T09:00:00Z`; empty when
/// unreadable. Pure.
pub fn rfc2822(d: &str) -> String {
    let parts: Vec<&str> = d.split_whitespace().collect();
    // The weekday is optional.
    let p = if parts.first().is_some_and(|w| w.ends_with(',')) {
        &parts[1..]
    } else {
        &parts[..]
    };
    let [day, month, year, time, zone, ..] = p else {
        return String::new();
    };
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let Some(m) = MONTHS.iter().position(|x| x.eq_ignore_ascii_case(month)) else {
        return String::new();
    };
    let hms: Vec<i64> = time.split(':').filter_map(|x| x.parse().ok()).collect();
    let (Ok(d), Ok(y), [h, mi, s @ ..]) = (day.parse::<i64>(), year.parse::<i64>(), hms.as_slice())
    else {
        return String::new();
    };
    let offset = match *zone {
        "GMT" | "UT" | "UTC" | "Z" => 0,
        z if z.len() == 5 && z.is_ascii() && (z.starts_with('+') || z.starts_with('-')) => {
            let (Ok(hh), Ok(mm)) = (z[1..3].parse::<i64>(), z[3..5].parse::<i64>()) else {
                return String::new();
            };
            let o = hh * 3600 + mm * 60;
            if z.starts_with('-') { -o } else { o }
        }
        _ => return String::new(),
    };
    let secs = batch::days_from_civil(y, m as i64 + 1, d) * 86_400
        + h * 3600
        + mi * 60
        + s.first().copied().unwrap_or(0)
        - offset;
    batch::utc(secs)
}

/// Parses RSS 2.0 items. Pure: tested on fixtures.
pub fn parse_feed(xml: &str) -> Result<Vec<Item>, String> {
    let mut reader = Reader::from_str(xml);
    let mut items = Vec::new();
    let mut item: Option<Item> = None;
    // The child of <item> whose text we are reading.
    let mut field: Option<String> = None;
    loop {
        let event = reader.read_event().map_err(|e| e.to_string())?;
        match event {
            Event::Start(e) | Event::Empty(e) => {
                let name = e.name().as_ref().to_string();
                if name == "item" {
                    item = Some(Item::default());
                } else if let Some(it) = item.as_mut() {
                    if matches!(
                        name.as_str(),
                        "enclosure" | "media:content" | "media:thumbnail"
                    ) && let Ok(Some(a)) = e.try_get_attribute("url")
                    {
                        it.media.push(finder::decode_entities(&a.value));
                    }
                    if name == "category" {
                        it.categories.push(String::new());
                    }
                    field = Some(name);
                }
            }
            Event::End(e) => {
                if e.name().as_ref() == "item"
                    && let Some(mut it) = item.take()
                {
                    // Text arrives in pieces (entities apart), so trim once
                    // at the end: titles and links may carry newlines.
                    for f in [&mut it.title, &mut it.link, &mut it.guid, &mut it.pub_date] {
                        *f = f.trim().to_string();
                    }
                    for c in &mut it.categories {
                        *c = c.trim().to_string();
                    }
                    items.push(it);
                }
                field = None;
            }
            Event::Text(t) => append(&mut item, &field, &t.xml10_content()),
            Event::CData(t) => append(&mut item, &field, &t.into_inner()),
            // Entities come as their own events; the same decoder as HTML.
            Event::GeneralRef(r) => append(
                &mut item,
                &field,
                &finder::decode_entities(&format!("&{};", &*r)),
            ),
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(items)
}

fn append(item: &mut Option<Item>, field: &Option<String>, text: &str) {
    let (Some(it), Some(f)) = (item.as_mut(), field.as_deref()) else {
        return;
    };
    let target = match f {
        "title" => &mut it.title,
        "link" => &mut it.link,
        "guid" => &mut it.guid,
        "pubDate" => &mut it.pub_date,
        "content:encoded" => &mut it.content,
        "category" => match it.categories.last_mut() {
            Some(c) => c,
            None => return,
        },
        _ => return,
    };
    target.push_str(text);
}

/// The blog's main feed, from `<link rel="alternate" type="application/rss+xml">`.
/// WordPress lists the posts feed first and the comments feed after it.
fn feed_link(html: &str, base: &Url) -> Option<Url> {
    let href = finder::tags(html).into_iter().find_map(|t| {
        let href = t.attr("href")?;
        (t.name == "link"
            && t.attr("type") == Some("application/rss+xml")
            && t.attr("rel").is_some_and(|r| r.contains("alternate"))
            && !href.contains("comments/feed"))
        .then(|| href.to_string())
    })?;
    base.join(&href).ok()
}

/// The page title: og:title if present, else <title>.
pub fn og_title(html: &str) -> Option<String> {
    let og = finder::tags(html).into_iter().find_map(|t| {
        (t.name == "meta" && t.attr("property") == Some("og:title"))
            .then(|| t.attr("content").map(str::to_string))
            .flatten()
    });
    if og.is_some() {
        return og;
    }
    let start = html.find("<title")?;
    let start = start + html[start..].find('>')? + 1;
    let end = start + html[start..].find("</title")?;
    Some(finder::decode_entities(html[start..end].trim()))
}

/// A folder's videos and sub-folders.
pub type Folder = (Vec<Url>, Vec<Url>);

// --- Folder listings ----------------------------------------------------------

/// A folder as the server shows it itself (Apache's, nginx's or
/// LiteSpeed's "Index of" page): its videos and sub-folders, None when the
/// page is no listing. Only what the server publishes is read; no name is
/// ever tried. Pure.
pub fn parse_folder(html: &str, folder: &Url) -> Option<Folder> {
    let head = &html[..html.floor_char_boundary(2000)];
    if !head.contains("Index of") {
        return None;
    }
    let (mut videos, mut folders) = (Vec::new(), Vec::new());
    for tag in finder::tags(html).into_iter().filter(|t| t.name == "a") {
        let Some(href) = tag.attr("href") else {
            continue;
        };
        // Sort links (`?C=N;O=D`) and the parent folder are not entries.
        if href.starts_with('?') || href.starts_with('#') || href.contains("..") {
            continue;
        }
        let Ok(url) = folder.join(href) else {
            continue;
        };
        if url == *folder || !url.as_str().starts_with(folder.as_str()) {
            continue;
        }
        if url.path().ends_with('/') {
            folders.push(url);
        } else if finder::video_format(url.path()).is_some() {
            videos.push(url);
        }
    }
    Some((videos, folders))
}

/// Reads a folder's listing. `Ok(None)`: the server shows none (403, 404,
/// or its own page), the usual case.
pub fn read_folder(client: &Client, folder: &Url) -> Result<Option<Folder>, String> {
    let page = client.text(folder).map_err(|e| e.to_string())?;
    Ok(if page.status == 200 {
        parse_folder(&page.body, &page.url)
    } else {
        None
    })
}

// --- Sitemaps -----------------------------------------------------------------

/// One `<url>` of a sitemap, with its image and video extensions.
#[derive(Debug, Default, PartialEq)]
pub struct SitemapUrl {
    pub loc: String,
    /// `image:loc`
    pub images: Vec<String>,
    /// `video:content_loc`
    pub videos: Vec<String>,
}

const SITEMAPS: &[&str] = &["wp-sitemap.xml", "sitemap_index.xml", "sitemap.xml"];

/// The sitemaps that list posts: the children of the first sitemap index
/// found, minus those of users and taxonomies, or that sitemap itself.
pub fn find_sitemaps(client: &Client, blog: &Url) -> Vec<Url> {
    let home = home(blog);
    for path in SITEMAPS {
        let Ok(url) = home.join(path) else { continue };
        let Ok(page) = client.text(&url) else {
            continue;
        };
        if page.status != 200 {
            continue;
        }
        let (is_index, urls) = parse_sitemap(&page.body);
        if urls.is_empty() {
            continue;
        }
        if !is_index {
            return vec![page.url];
        }
        return urls
            .iter()
            .filter(|u| {
                ![
                    "taxonomies",
                    "users",
                    "author",
                    "category",
                    "tag-sitemap",
                    "post_tag",
                ]
                .iter()
                .any(|w| u.loc.contains(w))
            })
            .filter_map(|u| Url::parse(&u.loc).ok())
            .collect();
    }
    Vec::new()
}

/// Whether a sitemap is an index, and its `<loc>` entries. Pure.
pub fn parse_sitemap(xml: &str) -> (bool, Vec<SitemapUrl>) {
    let mut reader = Reader::from_str(xml);
    let mut is_index = false;
    let mut urls: Vec<SitemapUrl> = Vec::new();
    let (mut field, mut text) = (None::<String>, String::new());
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = e.name().as_ref().to_string();
                match name.as_str() {
                    "sitemapindex" => is_index = true,
                    "url" | "sitemap" => urls.push(SitemapUrl::default()),
                    "loc" | "image:loc" | "video:content_loc" => {
                        (field, text) = (Some(name), String::new())
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(t)) if field.is_some() => text.push_str(&t.xml10_content()),
            Ok(Event::CData(t)) if field.is_some() => text.push_str(&t.into_inner()),
            Ok(Event::GeneralRef(r)) if field.is_some() => {
                text.push_str(&finder::decode_entities(&format!("&{};", &*r)))
            }
            Ok(Event::End(_)) if field.is_some() => {
                let value = text.trim().to_string();
                if let Some(u) = urls.last_mut() {
                    match field.as_deref() {
                        Some("loc") => u.loc = value,
                        Some("image:loc") => u.images.push(value),
                        _ => u.videos.push(value),
                    }
                }
                field = None;
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    (is_index, urls)
}

/// Posts of a sitemap. A page with images or videos listed needs no reading;
/// the others are read when they are new. The home page is no post.
fn sitemap_posts(urls: &[SitemapUrl], base: &Url) -> Vec<Entry> {
    urls.iter()
        .filter_map(|u| {
            let url = base.join(&u.loc).ok()?;
            if url.path() == "/" && url.query().is_none() {
                return None;
            }
            let found =
                finder::sort_urls(u.images.iter().chain(&u.videos).map(String::as_str), &url);
            Some(Entry::Post(Post {
                key: url.to_string(),
                url: url.to_string(),
                read_page: found.images.is_empty() && found.videos.is_empty(),
                found,
                source: "sitemap",
                ..Post::default()
            }))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(status: u16, body: &str) -> Page {
        Page {
            status,
            url: Url::parse("https://b.example/wp-json/").unwrap(),
            content_type: "application/json".into(),
            body: body.into(),
            etag: String::new(),
            last_modified: String::new(),
            total_pages: None,
        }
    }

    #[test]
    fn api_urls_in_both_permalink_styles() {
        let pretty = Api {
            root: Url::parse("https://b.example/blog/wp-json/").unwrap(),
            pretty: true,
        };
        let plain = Api {
            root: Url::parse("https://b.example/blog/").unwrap(),
            pretty: false,
        };
        let q = [("page", "2".to_string())];
        assert_eq!(
            pretty.url("wp/v2/media", &q).as_str(),
            "https://b.example/blog/wp-json/wp/v2/media?page=2"
        );
        assert_eq!(
            plain.url("wp/v2/media", &q).as_str(),
            "https://b.example/blog/?rest_route=%2Fwp%2Fv2%2Fmedia&page=2"
        );
        assert_eq!(
            home(&Url::parse("https://b.example/blog?x=1").unwrap()).as_str(),
            "https://b.example/blog/"
        );
    }

    #[test]
    fn closed_apis_fall_back_and_the_index_does_not() {
        assert_eq!(
            closed(&page(200, r#"{"name":"b","routes":{"/":{}}}"#)),
            None
        );
        let disabled = r#"{"code":"rest_disabled","message":"no","data":{"status":401}}"#;
        assert!(
            closed(&page(401, disabled))
                .unwrap()
                .contains("rest_disabled")
        );
        assert!(closed(&page(403, "Forbidden")).unwrap().contains("403"));
        assert!(closed(&page(404, "<html>")).unwrap().contains("404"));
        assert!(
            closed(&page(200, "<html>a theme page</html>"))
                .unwrap()
                .contains("not the API")
        );
        assert!(closed(&page(200, "[]")).is_some());
    }

    #[test]
    fn content_routes_keep_public_types_only() {
        let types = r#"{
          "post":{"rest_base":"posts","rest_namespace":"wp/v2"},
          "page":{"rest_base":"pages","rest_namespace":"wp/v2"},
          "attachment":{"rest_base":"media","rest_namespace":"wp/v2"},
          "nav_menu_item":{"rest_base":"menu-items","rest_namespace":"wp/v2"},
          "wp_block":{"rest_base":"blocks","rest_namespace":"wp/v2"},
          "wp_font_face":{"rest_base":"font-families/(?P<id>[\\d]+)/font-faces"},
          "clip":{"rest_base":"clips","rest_namespace":"wp/v2"},
          "event":{"rest_base":"events","rest_namespace":"tribe/v1"}
        }"#;
        assert_eq!(
            content_routes(types),
            [
                "wp/v2/posts",
                "wp/v2/pages",
                "wp/v2/clips",
                "tribe/v1/events"
            ]
        );
        assert_eq!(content_routes("not json"), ["wp/v2/posts", "wp/v2/pages"]);
    }

    #[test]
    fn routes_stay_inside_the_api() {
        let api = Api::new(Url::parse("https://b.example/blog/wp-json/").unwrap(), true);
        assert!(api.keeps("wp/v2/clips") && api.keeps("tribe/v1/events"));
        for bad in [
            "//other.example/x",
            "https://other.example/x",
            "\\other.example/x",
            "\t/\t/other.example/x",
            "\n//other.example/x",
            "wp/v2/%2e%2e/%2e%2e/%2e%2e/x",
            "wp/v2/../../../x",
            "/x",
        ] {
            assert!(!api.keeps(bad), "{bad:?}");
        }
        // Without pretty permalinks the route is a query value.
        let plain = Api::new(Url::parse("https://b.example/").unwrap(), false);
        assert!(plain.keeps("wp/v2/clips"));
    }

    #[test]
    fn posts_from_the_api() {
        let base = Url::parse("https://b.example/wp-json/wp/v2/posts").unwrap();
        let json = r#"[
          {"id":335,"date_gmt":"2026-12-25T09:00:00","link":"https://b.example/2026/12/clip/",
           "title":{"rendered":"Clip &amp; more"},
           "content":{"rendered":"<p><img src=\"https://b.example/wp-content/uploads/2026/12/clip-1024x576.jpg\"><a href=\"/wp-content/uploads/2026/12/other.mp4\">v</a></p>","protected":false},
           "featured_media":7,
           "_embedded":{"wp:featuredmedia":[{"source_url":"https://b.example/wp-content/uploads/2026/12/cover.jpg"}],
             "wp:term":[[{"name":"Sport &amp; Co","slug":"sport-co"}],[{"name":"Live","slug":"live"}]]}},
          {"id":336,"date_gmt":"2026-12-26T09:00:00","link":"https://b.example/secret/",
           "title":{"rendered":"Secret"},"content":{"rendered":"","protected":true}},
          {"id":337,"link":"https://b.example/empty/","title":{"rendered":"E"},"content":{"rendered":""}}
        ]"#;
        let posts = parse_posts(json, &base).unwrap();
        assert_eq!(posts.len(), 3);
        let p = &posts[0];
        assert_eq!(
            (p.key.as_str(), p.title.as_str(), p.published.as_str()),
            ("335", "Clip & more", "2026-12-25T09:00:00Z")
        );
        assert_eq!(p.terms, ["sport & co", "sport-co", "live", "live"]);
        assert_eq!(
            p.found.images.iter().map(Url::as_str).collect::<Vec<_>>(),
            [
                "https://b.example/wp-content/uploads/2026/12/clip-1024x576.jpg",
                "https://b.example/wp-content/uploads/2026/12/cover.jpg"
            ]
        );
        assert_eq!(
            p.found.videos[0].as_str(),
            "https://b.example/wp-content/uploads/2026/12/other.mp4"
        );
        assert!(!p.read_page);
        // Protected: no content asked, no page read. Empty: the page is read.
        assert!(posts[1].found.images.is_empty() && !posts[1].read_page);
        assert!(posts[2].read_page && posts[2].published.is_empty());
        assert!(parse_posts("{\"code\":\"x\"}", &base).is_err());
    }

    #[test]
    fn media_from_the_api() {
        let json = r#"[
          {"id":338,"date_gmt":"2026-12-29T17:34:04","source_url":"https://b.example/wp-content/uploads/2026/12/a.mp4",
           "mime_type":"video/mp4","post":335,"media_details":{"filesize":277113}},
          {"id":339,"source_url":"https://b.example/wp-content/uploads/2026/12/loose.mp4","mime_type":"video/mp4","post":null},
          {"id":340,"source_url":"https://b.example/wp-content/uploads/2026/12/b.pdf","mime_type":"application/pdf","post":0},
          {"id":341,"mime_type":"video/mp4"}
        ]"#;
        let m = parse_media(json).unwrap();
        assert_eq!(m.len(), 3);
        assert_eq!(
            (m[0].post, m[0].size, m[0].published.as_str()),
            (Some(335), Some(277113), "2026-12-29T17:34:04Z")
        );
        assert_eq!((m[1].post, m[2].post), (None, None));
        // application: only video files; image: only those of no post.
        assert!(media_entry("application", m[2].clone()).is_none());
        let mut v = m[0].clone();
        v.url = "https://b.example/x.MOV".into();
        assert!(matches!(
            media_entry("application", v),
            Some(Entry::Video(_))
        ));
        assert!(media_entry("image", m[0].clone()).is_none());
        assert!(matches!(
            media_entry("image", m[1].clone()),
            Some(Entry::Image(_))
        ));
    }

    #[test]
    fn feed_items_keys_and_dates() {
        let xml = r#"<?xml version="1.0"?><rss xmlns:media="http://search.yahoo.com/mrss/"><channel>
          <item><title>A &amp; B</title><link>https://b.example/a/</link>
            <guid isPermaLink="false">https://b.example/?p=335</guid>
            <pubDate>Fri, 25 Dec 2026 10:30:00 +0130</pubDate>
            <content:encoded><![CDATA[<img src="https://b.example/wp-content/uploads/2026/12/a-300x200.jpg">]]></content:encoded>
            <category><![CDATA[News]]></category><category> Big &amp; Small </category>
            <enclosure url="https://b.example/wp-content/uploads/2026/12/a.mp4" type="video/mp4" length="1"/></item>
          <item><title>Excerpt only</title><link>https://b.example/c/</link><pubDate>nonsense</pubDate></item>
        </channel></rss>"#;
        let items = parse_feed(xml).unwrap();
        assert_eq!(items[0].title, "A & B");
        let base = Url::parse("https://b.example/feed/").unwrap();
        let p = post_from_item(parse_feed(xml).unwrap().remove(0), &base).unwrap();
        assert_eq!(
            (p.key.as_str(), p.published.as_str()),
            ("335", "2026-12-25T09:00:00Z")
        );
        assert_eq!(
            p.found.videos[0].as_str(),
            "https://b.example/wp-content/uploads/2026/12/a.mp4"
        );
        assert!(!p.read_page);
        assert_eq!(p.terms, ["news", "big & small", "big-small"]);
        assert_eq!(slug("  Sport & Co. 2026 "), "sport-co-2026");
        assert_eq!(slug("Été_long"), "été-long");
        let c = post_from_item(parse_feed(xml).unwrap().remove(1), &base).unwrap();
        assert!(c.read_page && c.published.is_empty());
        assert_eq!(c.key, "https://b.example/c/");
        assert_eq!(
            item_key("https://b.example/2026/12/a/", "x"),
            "https://b.example/2026/12/a/"
        );
        assert_eq!(item_key("http://b.example/?page_id=9", "x"), "9");
        assert_eq!(rfc2822("25 Dec 2026 09:00:00 GMT"), "2026-12-25T09:00:00Z");
        assert_eq!(
            rfc2822("Thu, 01 Jan 2026 00:30:00 +0100"),
            "2025-12-31T23:30:00Z"
        );
    }

    #[test]
    fn feed_pages_and_links() {
        let feed = Url::parse("https://b.example/feed/?lang=fr&paged=3").unwrap();
        assert_eq!(
            page_url(&feed, 1).as_str(),
            "https://b.example/feed/?lang=fr"
        );
        assert_eq!(
            page_url(&feed, 2).as_str(),
            "https://b.example/feed/?lang=fr&paged=2"
        );
        let html = r#"<link rel="alternate" type="application/rss+xml" href="https://b.example/comments/feed/"><link rel="alternate" type="application/rss+xml" title="x &raquo; Feed" href="/feed/?a=1&amp;b=2" />"#;
        let base = Url::parse("https://b.example/").unwrap();
        assert_eq!(
            feed_link(html, &base).unwrap().as_str(),
            "https://b.example/feed/?a=1&b=2"
        );
        assert_eq!(
            og_title("<title> T &amp; U </title>").as_deref(),
            Some("T & U")
        );
    }

    #[test]
    fn folder_listings_apache_and_nginx() {
        let folder = Url::parse("https://b.example/wp-content/uploads/2026/").unwrap();
        let apache = r#"<html><head><title>Index of /wp-content/uploads/2026</title></head><body>
          <a href="?C=N;O=D">Name</a> <a href="/wp-content/uploads/">Parent Directory</a>
          <a href="12/">12/</a> <a href="clip%20one.mp4">clip one.mp4</a> <a href="a.jpg">a.jpg</a>
          <a href="https://other.example/x.mp4">x</a> <a href="../up.mp4">up</a></body></html>"#;
        let (videos, folders) = parse_folder(apache, &folder).unwrap();
        assert_eq!(
            videos.iter().map(Url::as_str).collect::<Vec<_>>(),
            ["https://b.example/wp-content/uploads/2026/clip%20one.mp4"]
        );
        assert_eq!(
            folders.iter().map(Url::as_str).collect::<Vec<_>>(),
            ["https://b.example/wp-content/uploads/2026/12/"]
        );
        let nginx = "<html><head><title>Index of /x/</title></head><body><h1>Index of /x/</h1><hr><pre><a href=\"../\">../</a>\n<a href=\"s.webm\">s.webm</a></pre>";
        assert_eq!(parse_folder(nginx, &folder).unwrap().0.len(), 1);
        assert_eq!(parse_folder("<html>Forbidden</html>", &folder), None);
    }

    #[test]
    fn odd_text_from_a_blog_never_panics() {
        // A multi-byte character across byte 2000 of a listing.
        let folder = Url::parse("https://b.example/wp-content/uploads/").unwrap();
        let page = format!("{}é Index of <a href=\"café.mp4\">x</a>", "x".repeat(1999));
        assert!(
            parse_folder(&page, &folder).is_none(),
            "\"Index of\" is past the head"
        );
        let page = format!("Index of {}é<a href=\"café.mp4\">x</a>", "x".repeat(1990));
        assert_eq!(parse_folder(&page, &folder).unwrap().0.len(), 1);
        assert_eq!(rfc2822("Tue, 01 Dec 2026 10:00:00 +1é1"), "");
        assert_eq!(
            og_title("<meta property=\"og:title\" content=é><title>T</title>"),
            Some("é".into())
        );
        assert_eq!(
            og_title("<script>x='og:title content=é'</script><title>T</title>"),
            Some("T".into())
        );
    }

    #[test]
    fn sitemaps_with_images_and_videos() {
        let index = r#"<?xml version="1.0"?><sitemapindex><sitemap><loc>https://b.example/wp-sitemap-posts-post-1.xml</loc></sitemap></sitemapindex>"#;
        let (is_index, urls) = parse_sitemap(index);
        assert!(is_index && urls[0].loc.ends_with("post-1.xml"));
        let xml = r#"<urlset><url><loc>https://b.example/</loc></url>
          <url><loc>https://b.example/a/</loc><image:image><image:loc>https://b.example/wp-content/uploads/a.jpg</image:loc></image:image>
            <video:video><video:content_loc>https://b.example/wp-content/uploads/a.mp4?x=1&amp;y=2</video:content_loc></video:video></url>
          <url><loc>https://b.example/b/</loc></url></urlset>"#;
        let (is_index, urls) = parse_sitemap(xml);
        assert!(!is_index);
        assert_eq!(
            urls[1].videos,
            ["https://b.example/wp-content/uploads/a.mp4?x=1&y=2"]
        );
        let base = Url::parse("https://b.example/sitemap.xml").unwrap();
        let entries = sitemap_posts(&urls, &base);
        assert_eq!(entries.len(), 2, "the home page is no post");
        let Entry::Post(a) = &entries[0] else {
            panic!()
        };
        assert!(!a.read_page && a.found.images.len() == 1 && a.found.videos.len() == 1);
        let Entry::Post(b) = &entries[1] else {
            panic!()
        };
        assert!(b.read_page);
    }
}
