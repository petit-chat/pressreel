//! `pressreel probe <url>`: a blog, a post or an image, looked at without
//! storing anything. Shows which source answers, every guess tried and why
//! it failed or worked, so a user can see what pressreel would find.

use url::Url;

use crate::finder::{self, Finder, Found, ImageResult, Try, Verdict};
use crate::http::Client;
use crate::source::{self, Api, Listing, Post};

pub struct Args {
    pub url: Url,
    pub last: usize,
    pub deep: bool,
}

pub fn run(client: &Client, a: &Args) -> Result<(), String> {
    let mut finder = Finder::new(client, a.deep);
    let started = std::time::Instant::now();
    let (api, posts, home) = what_to_probe(client, &a.url, a.last)?;
    let n = posts.len();
    let mut with_video = 0;
    for (i, post) in posts.into_iter().enumerate() {
        with_video += usize::from(probe_post(
            client,
            api.as_ref(),
            &home,
            &mut finder,
            i + 1,
            n,
            post,
        ));
    }
    println!("\nSummary");
    println!("  Posts with a video: {with_video} of {n}");
    println!(
        "  Requests: {} in {:.1} s (robots.txt, listings and random-name checks included)",
        client.requests(),
        started.elapsed().as_secs_f64()
    );
    if !a.deep && with_video < n {
        println!("  Not found does not mean no video: --deep tries more guesses (tier 3).");
    }
    if !finder.stats.rules.is_empty() {
        println!(
            "\n  {:<4} {:<22} {:>6} {:>6} {:>9}",
            "Tier", "Rule", "Tried", "Found", "Requests"
        );
        for ((tier, rule), c) in &finder.stats.rules {
            println!(
                "  {tier:<4} {rule:<22} {:>6} {:>6} {:>9}",
                c.tried, c.found, c.requests
            );
        }
    }
    Ok(())
}

/// An image, one post page, or the newest posts of a blog (REST API, else
/// RSS), with the API when the blog has one, and the blog's folder (for one
/// post or image: its site's root).
fn what_to_probe(
    client: &Client,
    url: &Url,
    last: usize,
) -> Result<(Option<Api>, Vec<Post>, Url), String> {
    let mut root = url.clone();
    root.set_path("/");
    root.set_query(None);
    if finder::IMAGE_EXTS.contains(&finder::extension(url.path()).as_str()) {
        let found = Found {
            images: vec![url.clone()],
            videos: Vec::new(),
        };
        let post = Post {
            key: url.to_string(),
            url: url.to_string(),
            title: "Image".into(),
            found,
            ..Post::default()
        };
        return Ok((None, vec![post], root));
    }
    let page = client.text(url).map_err(|e| e.to_string())?;
    if page.status != 200 {
        return Err(format!(
            "{url} answered {}; check the address in a browser",
            page.status
        ));
    }
    if !source::is_feed(&page.content_type, &page.body) && is_single(&page.body) {
        let found = finder::collect_post_page(&page.body, &page.url);
        let title = source::og_title(&page.body).unwrap_or_else(|| page.url.to_string());
        let post = Post {
            key: page.url.to_string(),
            url: page.url.to_string(),
            title,
            found,
            ..Post::default()
        };
        return Ok((None, vec![post], root));
    }
    // Like scan: the API if it lists posts, else the feed, saying why.
    let found = source::usable_api(client, url)
        .unwrap_or_else(|e| Err(format!("it could not be asked: {e}")));
    let (api, listing) = match found {
        Ok(api) => {
            println!(
                "REST API: open ({}); reading the newest {last} posts.",
                api.describe()
            );
            (Some(api), Listing::Content("wp/v2/posts".into()))
        }
        Err(why) => {
            let feed = source::find_feed(client, url)?;
            println!("REST API: not used ({why}); reading the feed {feed}.");
            (None, Listing::Rss(feed))
        }
    };
    let posts = source::newest(client, api.as_ref(), &listing, last)?;
    Ok((api, posts, source::home(url)))
}

/// WordPress marks a single post or page with these body classes.
fn is_single(html: &str) -> bool {
    finder::tags(html)
        .iter()
        .find(|t| t.name == "body")
        .is_some_and(|b| {
            (b.has_class("single") || b.has_class("page"))
                && !(b.has_class("home") || b.has_class("blog"))
        })
}

/// Prints one post; true if a video was found.
fn probe_post(
    client: &Client,
    api: Option<&Api>,
    home: &Url,
    finder: &mut Finder,
    i: usize,
    n: usize,
    mut post: Post,
) -> bool {
    println!(
        "\n[{i}/{n}] {}",
        if post.title.is_empty() {
            &post.url
        } else {
            &post.title
        }
    );
    println!("  {}", post.url);
    if post.read_page
        && let Ok(url) = Url::parse(&post.url)
    {
        match client.text(&url) {
            Ok(p) if p.status == 200 => {
                println!("  (no content in the listing: the post page was read)");
                post.found = finder::collect_post_page(&p.body, &p.url);
            }
            Ok(p) => println!("  the post page answered {}", p.status),
            Err(e) => println!("  the post page could not be read: {e}"),
        }
    }
    let mut found = false;
    if let (Some(api), Ok(id)) = (api, post.key.parse::<u64>()) {
        match source::attachments(client, api, &[id]) {
            Ok(by_post) => {
                for m in by_post.values().flatten().filter(|m| m.is_video()) {
                    println!("  ✓ in the media library: {}", m.url);
                    found = true;
                }
            }
            Err(e) => println!("  the media library could not be asked: {e}"),
        }
    }
    for v in &post.found.videos {
        let verdict = finder.verify(v);
        println!("  linked video {}", v.path());
        println!("    {} {}", mark(&verdict), describe(&verdict));
        found |= verdict.is_video();
    }
    if post.found.videos.is_empty() && post.found.images.is_empty() {
        println!("  no image from the uploads folder in this post");
    }
    // Guessed even when the library has the video: probe shows what the
    // guesses alone would find (an RSS-only blog has nothing else).
    for img in &post.found.images {
        let r = finder.find(img);
        print_tries(&r);
        found |= r.hit().is_some();
    }
    if !found {
        let uploads = finder::uploads_of(home, &post.found.images);
        let list = finder::post_guesses(home, &uploads, &post.url, &post.published, finder.deep);
        if !list.is_empty() {
            println!("  named after the post");
            for t in finder.try_all(list) {
                print_try(&t, home);
                found |= t.verdict.is_video();
            }
        }
    }
    println!(
        "  {}",
        if found {
            "→ video found"
        } else {
            "→ no video found"
        }
    );
    found
}

fn print_tries(r: &ImageResult) {
    println!("  image {}", short(&r.image, &r.image));
    for t in &r.tries {
        print_try(t, &r.image);
    }
}

fn print_try(t: &Try, near: &Url) {
    println!(
        "    {} {} {:<22} {:<48} {}",
        mark(&t.verdict),
        t.guess.tier,
        t.guess.rule,
        short(&t.guess.url, near),
        describe(&t.verdict)
    );
}

fn mark(v: &Verdict) -> &'static str {
    match v {
        Verdict::Video { .. } => "✓",
        Verdict::Skipped(_) => "!",
        _ => "✗",
    }
}

fn describe(v: &Verdict) -> String {
    match v {
        Verdict::Video {
            format,
            size: Some(s),
        } => format!("{format}, {:.1} MB", *s as f64 / 1e6),
        Verdict::Video { format, size: None } => format!("{format}, size unknown"),
        Verdict::Missing(s) => format!("{s}"),
        Verdict::NotVideo(why) => why.clone(),
        Verdict::Skipped(why) => format!("not asked: {why}"),
    }
}

/// The path alone when the host is the image's, to keep lines short.
fn short(url: &Url, image: &Url) -> String {
    if url.host_str() == image.host_str() {
        url.path().to_string()
    } else {
        url.to_string()
    }
}
