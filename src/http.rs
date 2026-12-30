//! The one HTTP client. Every request of the program goes through it, so the
//! rules below hold everywhere and live in one place:
//!
//! - at most N connections and M requests per second per host;
//! - robots.txt is respected; 429 and 503 with Retry-After make us wait;
//! - private and loopback addresses are refused, at every redirect too,
//!   because the check runs when the address is resolved, just before the
//!   connection: a name that resolves to 127.0.0.1 cannot slip through.

use std::collections::HashMap;
use std::io::Read;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{DefaultConnector, NextTimeout};
use url::Url;

pub const USER_AGENT: &str = concat!("pressreel/", env!("CARGO_PKG_VERSION"));
/// The name we look for in robots.txt.
const ROBOTS_AGENT: &str = "pressreel";
const MAX_REDIRECTS: usize = 5;
/// Feeds and pages bigger than this are not WordPress pages we can use.
const MAX_TEXT_BYTES: u64 = 10 * 1024 * 1024;
/// Longest Retry-After we accept to wait for; beyond it, give up and say so.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(120);
const MAX_RETRIES: usize = 3;
/// An error page read to keep its connection: beyond this, a new
/// connection is cheaper than reading on.
const DRAIN_BYTES: u64 = 256 * 1024;
/// robots.txt is fetched again after a day (RFC 9309): the daemon runs for
/// months.
const ROBOTS_TTL: Duration = Duration::from_secs(24 * 3600);
const ROBOTS_RETRY: Duration = Duration::from_secs(3600);

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub connections_per_host: usize,
    pub requests_per_second: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            connections_per_host: 4,
            requests_per_second: 5,
        }
    }
}

#[derive(Debug)]
pub enum Error {
    /// The address is private or loopback and was not allowed.
    Refused(String),
    /// robots.txt asks robots not to fetch this address.
    Robots,
    /// Network failure, timeout, too many redirects…
    Network(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Error::Refused(why) => write!(
                f,
                "{why}. pressreel only visits public addresses; for your own test blog, add --allow-private"
            ),
            Error::Robots => write!(
                f,
                "the site's robots.txt asks robots not to visit this address"
            ),
            Error::Network(why) => write!(f, "{why}"),
        }
    }
}

/// The start of a file: enough to tell a video from anything else.
pub struct Head {
    pub status: u16,
    pub content_type: String,
    /// Total size of the file, when the server says it.
    pub size: Option<u64>,
    pub bytes: Vec<u8>,
}

pub struct Page {
    pub status: u16,
    /// Address after redirects: relative links are resolved against it.
    pub url: Url,
    pub content_type: String,
    pub body: String,
    /// Validators for the next conditional request (feeds).
    pub etag: String,
    pub last_modified: String,
    /// The REST API's page count (`X-WP-TotalPages`), when it says it.
    pub total_pages: Option<u32>,
}

pub struct Client {
    agent: ureq::Agent,
    limits: Limits,
    hosts: Mutex<HashMap<String, Host>>,
    /// Signalled when a connection slot is freed.
    freed: Condvar,
    requests: AtomicU64,
    /// The "host:port" values allowed to be private (see `new`).
    allow_private: Vec<String>,
}

/// A streamed transfer fails when no byte arrives for this long.
const STALL: Duration = Duration::from_secs(30);

/// The head of a streamed answer.
pub struct Streamed {
    pub status: u16,
    pub content_length: Option<u64>,
    pub content_range: String,
}

#[derive(Default)]
struct Host {
    in_flight: usize,
    /// Earliest moment the next request may start (rate limit and Retry-After).
    next_slot: Option<Instant>,
    /// Until when it holds.
    robots: Option<(Arc<Robots>, Instant)>,
}

/// What a request is for.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Page,
    /// A video: no overall time limit, only a stalled read fails.
    Long,
    /// robots.txt itself, and its redirects: not checked against robots.txt,
    /// which would fetch it again, forever, when it redirects.
    Robots,
}

impl Client {
    /// `allow_private`: exact "host:port" values that may be private, for
    /// test blogs on this computer (`allow_private = true` on a blog, or
    /// `probe --allow-private`). Every other private address stays refused.
    pub fn new(limits: Limits, allow_private: Vec<String>) -> Client {
        let config = ureq::Agent::config_builder()
            // We look at every status ourselves (404 is a normal answer).
            .http_status_as_error(false)
            // Redirects are followed by hand, to apply robots.txt and the
            // rate limit to every hop.
            .max_redirects(0)
            // An environment proxy would hide the real address from the guard.
            .proxy(None)
            .user_agent(USER_AGENT)
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_global(Some(Duration::from_secs(60)))
            .max_idle_connections_per_host(limits.connections_per_host)
            // ring is the only crypto provider compiled in; naming it here
            // avoids relying on a process-wide default.
            .tls_config(ring_tls())
            .build();
        let resolver = GuardedResolver {
            allow: allow_private.clone(),
        };
        Client {
            allow_private,
            agent: ureq::Agent::with_parts(config, DefaultConnector::default(), resolver),
            limits,
            hosts: Mutex::new(HashMap::new()),
            freed: Condvar::new(),
            requests: AtomicU64::new(0),
        }
    }

    /// Number of HTTP requests sent so far, robots.txt and retries included.
    pub fn requests(&self) -> u64 {
        self.requests.load(Ordering::Relaxed)
    }

    /// GET a feed or page as text.
    pub fn text(&self, url: &Url) -> Result<Page, Error> {
        self.text_if_changed(url, "", "")
    }

    /// GET with If-None-Match / If-Modified-Since: an unchanged feed answers
    /// 304 with no body, which saves the download and the parsing.
    pub fn text_if_changed(
        &self,
        url: &Url,
        etag: &str,
        last_modified: &str,
    ) -> Result<Page, Error> {
        let mut headers = Vec::new();
        if !etag.is_empty() {
            headers.push(("If-None-Match", etag.to_string()));
        }
        if !last_modified.is_empty() {
            headers.push(("If-Modified-Since", last_modified.to_string()));
        }
        self.page(url, &headers, Kind::Page)
    }

    fn page(&self, url: &Url, headers: &[(&str, String)], kind: Kind) -> Result<Page, Error> {
        self.get_with(url, headers, kind, |final_url, resp| {
            let body = resp
                .body_mut()
                .with_config()
                .limit(MAX_TEXT_BYTES)
                .read_to_string()
                .map_err(|e| Error::Network(format!("could not read {final_url}: {e}")))?;
            Ok(Page {
                status: resp.status().as_u16(),
                url: final_url.clone(),
                content_type: header(resp, "content-type"),
                body,
                etag: header(resp, "etag"),
                last_modified: header(resp, "last-modified"),
                total_pages: header(resp, "x-wp-totalpages").trim().parse().ok(),
            })
        })
    }

    /// GET only the first `n` bytes. One request gives the status, type, total
    /// size and magic bytes together. We stop reading after `n` bytes even if
    /// the server ignores the range and sends the whole video.
    pub fn head_bytes(&self, url: &Url, n: u64) -> Result<Head, Error> {
        let range = [("Range", format!("bytes=0-{}", n - 1))];
        self.get_with(url, &range, Kind::Page, |_, resp| {
            let status = resp.status().as_u16();
            let mut bytes = Vec::new();
            if status == 200 || status == 206 {
                // A read error after the headers still leaves a usable answer.
                let _ = resp.body_mut().as_reader().take(n).read_to_end(&mut bytes);
            } else {
                // A missed guess (404) is the usual answer: its small page is
                // read to the end so the connection is kept for the next
                // guess, instead of a new TCP and TLS handshake each time.
                let _ = std::io::copy(
                    &mut resp.body_mut().as_reader().take(DRAIN_BYTES),
                    &mut std::io::sink(),
                );
            }
            let size = parse_content_range_total(&header(resp, "content-range")).or_else(|| {
                // Without a range answer, Content-Length is the whole file.
                (status == 200)
                    .then(|| header(resp, "content-length").parse().ok())
                    .flatten()
            });
            Ok(Head {
                status,
                content_type: header(resp, "content-type"),
                size,
                bytes,
            })
        })
    }

    /// GET a large body (a video) and give its reader to `read`, while the
    /// host's connection slot is held: the per-host limit covers the whole
    /// transfer. No overall time limit, only a stalled read fails.
    pub fn stream<T>(
        &self,
        url: &Url,
        headers: &[(&str, String)],
        read: impl FnOnce(&Streamed, &mut dyn Read) -> Result<T, Error>,
    ) -> Result<T, Error> {
        self.get_with(url, headers, Kind::Long, |_, resp| {
            let head = Streamed {
                status: resp.status().as_u16(),
                content_length: header(resp, "content-length").parse().ok(),
                content_range: header(resp, "content-range"),
            };
            read(&head, &mut resp.body_mut().as_reader())
        })
    }

    /// The single place where requests are sent. `read` gets the final
    /// response, while the connection slot is still held.
    fn get_with<T>(
        &self,
        url: &Url,
        headers: &[(&str, String)],
        kind: Kind,
        read: impl FnOnce(&Url, &mut ureq::http::Response<ureq::Body>) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let mut url = url.clone();
        let mut retries = 0;
        let mut hops = 0;
        loop {
            if !matches!(url.scheme(), "http" | "https") {
                return Err(Error::Network(format!("{url} is not a web address")));
            }
            if kind != Kind::Robots && !self.robots_allow(&url)? {
                return Err(Error::Robots);
            }
            let key = host_key(&url);
            let _slot = self.acquire(&key);
            let mut req = self.agent.get(url.as_str());
            if kind == Kind::Long {
                req = req
                    .config()
                    .timeout_global(None)
                    .timeout_per_read(Some(STALL))
                    .build();
            }
            for (name, value) in headers {
                req = req.header(*name, value);
            }
            self.requests.fetch_add(1, Ordering::Relaxed);
            let mut resp = req.call().map_err(|e| map_error(&url, e))?;
            let status = resp.status().as_u16();

            if (300..400).contains(&status) {
                let location = header(&resp, "location");
                if !location.is_empty() {
                    hops += 1;
                    if hops > MAX_REDIRECTS {
                        return Err(Error::Network(format!("{url}: too many redirects")));
                    }
                    url = url.join(&location).map_err(|_| {
                        Error::Network(format!("{url}: bad redirect to {location}"))
                    })?;
                    continue;
                }
            }
            if status == 429 || status == 503 {
                let wait = parse_retry_after(&header(&resp, "retry-after"));
                if let Some(wait) = wait.filter(|_| retries < MAX_RETRIES) {
                    if wait > MAX_RETRY_AFTER {
                        return Err(Error::Network(format!(
                            "{} asks us to wait {} s; try again later",
                            url.host_str().unwrap_or("the server"),
                            wait.as_secs()
                        )));
                    }
                    retries += 1;
                    self.delay_host(&key, wait);
                    continue;
                }
            }
            return read(&url, &mut resp);
        }
    }

    /// Waits for a free connection and for the next rate-limit slot of this
    /// host. The slot is released when the returned guard is dropped.
    fn acquire(&self, key: &str) -> Slot<'_> {
        let mut hosts = self.lock();
        while hosts
            .get(key)
            .is_some_and(|h| h.in_flight >= self.limits.connections_per_host)
        {
            hosts = self.freed.wait(hosts).unwrap_or_else(|e| e.into_inner());
        }
        let host = hosts.entry(key.to_string()).or_default();
        host.in_flight += 1;
        let now = Instant::now();
        let start = host.next_slot.map_or(now, |t| t.max(now));
        host.next_slot =
            Some(start + Duration::from_secs(1) / self.limits.requests_per_second.max(1));
        drop(hosts);
        std::thread::sleep(start.saturating_duration_since(now));
        Slot {
            client: self,
            key: key.to_string(),
        }
    }

    fn delay_host(&self, key: &str, wait: Duration) {
        let mut hosts = self.lock();
        let host = hosts.entry(key.to_string()).or_default();
        host.next_slot = Some(Instant::now() + wait);
    }

    fn robots_allow(&self, url: &Url) -> Result<bool, Error> {
        if url.path() == "/robots.txt" {
            return Ok(true);
        }
        let key = host_key(url);
        let cached = self
            .lock()
            .get(&key)
            .and_then(|h| h.robots.clone())
            .filter(|(_, until)| Instant::now() < *until)
            .map(|(r, _)| r);
        let robots = match cached {
            Some(r) => r,
            None => {
                // Fetched without holding the lock; two threads may both fetch
                // it once, which is harmless.
                let mut robots_url = url.clone();
                robots_url.set_path("/robots.txt");
                robots_url.set_query(None);
                robots_url.set_fragment(None);
                let answer = self.page(&robots_url, &[], Kind::Robots);
                let (robots, ttl) = match &answer {
                    Ok(p) if p.status == 200 => (Robots::parse(&p.body, ROBOTS_AGENT), ROBOTS_TTL),
                    // No robots.txt (4xx): everything is allowed.
                    Ok(p) if (400..500).contains(&p.status) => (Robots::default(), ROBOTS_TTL),
                    // Server error or no answer: nothing is crawled until it
                    // is readable again, asked hourly (not before every
                    // request: a host that times out would cost a minute
                    // each; not daily: one bad answer would stop a blog).
                    _ => (Robots::disallow_all(), ROBOTS_RETRY),
                };
                let robots = Arc::new(robots);
                self.lock().entry(key).or_default().robots =
                    Some((robots.clone(), Instant::now() + ttl));
                answer?;
                robots
            }
        };
        let mut path = url.path().to_string();
        if let Some(q) = url.query() {
            path = format!("{path}?{q}");
        }
        Ok(robots.allows(&path))
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, Host>> {
        // A poisoned lock only means another thread panicked; the counters
        // inside are still consistent enough to go on.
        self.hosts.lock().unwrap_or_else(|e| e.into_inner())
    }
}

struct Slot<'a> {
    client: &'a Client,
    key: String,
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        if let Some(h) = self.client.lock().get_mut(&self.key) {
            h.in_flight -= 1;
        }
        self.client.freed.notify_all();
    }
}

/// TLS with ring (PROMPT.md, allowed crates). rustls 0.23.48 marks ring's provider
/// deprecated because ring has no post-quantum key exchange: connections use
/// classical X25519, still secure today. That matters little for fetching
/// public pages and videos, and ring keeps the build free of CMake and C++.
#[allow(deprecated)]
fn ring_tls() -> ureq::tls::TlsConfig {
    ureq::tls::TlsConfig::builder()
        .unversioned_rustls_crypto_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .build()
}

fn host_key(url: &Url) -> String {
    format!(
        "{}://{}:{}",
        url.scheme(),
        url.host_str().unwrap_or(""),
        url.port_or_known_default().unwrap_or(0)
    )
}

fn header(resp: &ureq::http::Response<ureq::Body>, name: &str) -> String {
    resp.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string()
}

fn map_error(url: &Url, e: ureq::Error) -> Error {
    if let ureq::Error::Other(inner) = &e
        && let Some(r) = inner.downcast_ref::<RefusedAddress>()
    {
        return Error::Refused(r.0.clone());
    }
    Error::Network(format!("could not reach {url}: {e}"))
}

/// "bytes 0-63/12345" -> 12345.
fn parse_content_range_total(v: &str) -> Option<u64> {
    v.rsplit_once('/')?.1.trim().parse().ok()
}

/// Retry-After in seconds. The HTTP-date form is rare; we then wait a minute
/// rather than add a date parser.
fn parse_retry_after(v: &str) -> Option<Duration> {
    let v = v.trim();
    if v.is_empty() {
        return None;
    }
    Some(Duration::from_secs(v.parse().unwrap_or(60)))
}

// --- Address guard -----------------------------------------------------------

#[derive(Debug)]
struct RefusedAddress(String);

impl std::fmt::Display for RefusedAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RefusedAddress {}

#[derive(Debug)]
struct GuardedResolver {
    allow: Vec<String>,
}

impl Resolver for GuardedResolver {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let found = DefaultResolver::default().resolve(uri, config, timeout)?;
        let port = uri
            .port_u16()
            .unwrap_or(if uri.scheme_str() == Some("https") {
                443
            } else {
                80
            });
        let host_port = format!("{}:{port}", uri.host().unwrap_or(""));
        let kept = check_addresses(&host_port, &found, &self.allow)
            .map_err(|why| ureq::Error::Other(Box::new(RefusedAddress(why))))?;
        let mut out = self.empty();
        for a in kept {
            out.push(a);
        }
        Ok(out)
    }
}

impl Client {
    /// Whether the review page may load `url` in your browser, where the
    /// private-address guard does not apply: not a local name or private
    /// address (a hostile blog listing `http://192.168.1.1/...` as a video),
    /// unless allowed like the blog itself. Names are not resolved here.
    pub fn may_link(&self, url: &Url) -> bool {
        let host_port = format!(
            "{}:{}",
            url.host_str().unwrap_or(""),
            url.port_or_known_default().unwrap_or(0)
        );
        if allowed(&self.allow_private, &host_port) {
            return true;
        }
        match url.host() {
            Some(url::Host::Domain(d)) => {
                let d = d.trim_end_matches('.').to_ascii_lowercase();
                d != "localhost" && !d.ends_with(".localhost")
            }
            Some(url::Host::Ipv4(ip)) => is_public(IpAddr::V4(ip)),
            Some(url::Host::Ipv6(ip)) => is_public(IpAddr::V6(ip)),
            None => false,
        }
    }
}

/// The `allow_private` rule, in one place: exactly this host and port.
fn allowed(allow: &[String], host_port: &str) -> bool {
    allow.iter().any(|a| a.eq_ignore_ascii_case(host_port))
}

/// Keeps the public addresses, or all of them for an allowed host:port.
fn check_addresses(
    host_port: &str,
    found: &[SocketAddr],
    allow: &[String],
) -> Result<Vec<SocketAddr>, String> {
    if allowed(allow, host_port) {
        return Ok(found.to_vec());
    }
    let kept: Vec<SocketAddr> = found
        .iter()
        .copied()
        .filter(|a| is_public(a.ip()))
        .collect();
    if kept.is_empty() {
        let ip = found
            .first()
            .map(|a| a.ip().to_string())
            .unwrap_or_default();
        return Err(format!("{host_port} is a private or local address ({ip})"));
    }
    Ok(kept)
}

/// True for addresses on the public internet. `IpAddr::is_global` is not
/// stable yet, so the reserved ranges are listed here.
fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_multicast()
                || a == 0
                || (a == 100 && (64..128).contains(&b)) // shared address space (CGNAT)
                || (a == 192 && b == 0 && c == 0) // IETF protocol assignments
                || (a == 198 && (18..20).contains(&b)) // benchmarking
                || a >= 240) // reserved
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public(IpAddr::V4(v4));
            }
            // Forms that carry an IPv4 address and reach it: NAT64
            // (64:ff9b::/96), 6to4 (2002::/16), the old IPv4-compatible
            // (::a.b.c.d). The address inside must be public too.
            let s = v6.segments();
            let inner =
                |hi: u16, lo: u16| is_public(IpAddr::V4(((hi as u32) << 16 | lo as u32).into()));
            match s {
                [0x64, 0xff9b, 0, 0, 0, 0, hi, lo] | [0, 0, 0, 0, 0, 0, hi, lo] => {
                    return inner(hi, lo);
                }
                [0x2002, hi, lo, ..] => return inner(hi, lo),
                [0x64, 0xff9b, 1, ..] => return false, // local-use NAT64
                _ => {}
            }
            let first = s[0];
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (first & 0xfe00) == 0xfc00 // unique local
                || (first & 0xffc0) == 0xfe80 // link local
                || (first & 0xffc0) == 0xfec0 // site local (old)
                || s[..4] == [0x100, 0, 0, 0] // discard
                || first == 0x2001 && (s[1] == 0x0db8 || s[1] == 0)) // documentation, Teredo
        }
    }
}

// --- robots.txt --------------------------------------------------------------

/// The rules that apply to us. Longest matching rule wins; on a tie, Allow
/// wins (RFC 9309).
#[derive(Debug, Default)]
pub struct Robots {
    rules: Vec<(bool, String)>,
}

impl Robots {
    fn disallow_all() -> Robots {
        Robots {
            rules: vec![(false, "/".to_string())],
        }
    }

    pub fn parse(text: &str, agent: &str) -> Robots {
        // Groups: consecutive User-agent lines, then their rules.
        let mut ours = Vec::new();
        let mut star = Vec::new();
        let mut found_ours = false;
        let (mut is_ours, mut is_star, mut in_agents) = (false, false, false);
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            let (key, value) = (key.trim().to_ascii_lowercase(), value.trim());
            match key.as_str() {
                "user-agent" => {
                    if !in_agents {
                        (is_ours, is_star) = (false, false);
                    }
                    in_agents = true;
                    let v = value.to_ascii_lowercase();
                    if v == "*" {
                        is_star = true;
                    } else if !v.is_empty() && (agent.contains(v.as_str()) || v.contains(agent)) {
                        is_ours = true;
                        found_ours = true;
                    }
                }
                "allow" | "disallow" => {
                    in_agents = false;
                    // An empty Disallow means "allow everything": no rule.
                    if value.is_empty() {
                        continue;
                    }
                    let rule = (key == "allow", value.to_string());
                    if is_ours {
                        ours.push(rule.clone());
                    }
                    if is_star {
                        star.push(rule);
                    }
                }
                _ => in_agents = false,
            }
        }
        Robots {
            rules: if found_ours { ours } else { star },
        }
    }

    pub fn allows(&self, path: &str) -> bool {
        let mut best: Option<(usize, bool)> = None;
        for (allow, pattern) in &self.rules {
            if robots_match(pattern, path) {
                let len = pattern.len();
                if best.is_none_or(|(l, a)| len > l || (len == l && *allow && !a)) {
                    best = Some((len, *allow));
                }
            }
        }
        best.is_none_or(|(_, allow)| allow)
    }
}

/// robots.txt pattern: a prefix, where `*` matches anything and a final `$`
/// anchors the end.
fn robots_match(pattern: &str, path: &str) -> bool {
    let (pattern, anchored) = match pattern.strip_suffix('$') {
        Some(p) => (p, true),
        None => (pattern, false),
    };
    let parts: Vec<&str> = pattern.split('*').collect();
    let mut rest = path;
    for (i, part) in parts.iter().enumerate() {
        if i == 0 {
            match rest.strip_prefix(part) {
                Some(r) => rest = r,
                None => return false,
            }
        } else if i == parts.len() - 1 && anchored {
            return rest.ends_with(part);
        } else {
            match rest.find(part) {
                Some(at) => rest = &rest[at + part.len()..],
                None => return false,
            }
        }
    }
    !anchored || rest.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_addresses_are_not_public() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.1.1",
            "0.0.0.0",
            "100.64.0.1",
            "::1",
            "fc00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "64:ff9b::a00:1",
            "64:ff9b::127.0.0.1",
            "2002:c0a8:101::1",
            "::10.0.0.1",
            "64:ff9b:1::1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "93.184.215.14",
            "1.1.1.1",
            "2606:4700::1111",
            "64:ff9b::1.1.1.1",
        ] {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn only_the_exact_allowed_host_and_port_may_be_private() {
        let local: Vec<SocketAddr> = vec!["127.0.0.1:8080".parse().unwrap()];
        let allow = |a: &str| vec![a.to_string()];
        assert!(check_addresses("localhost:8080", &local, &[]).is_err());
        let c = Client::new(Limits::default(), vec!["127.0.0.1:8080".into()]);
        let link = |u: &str| c.may_link(&Url::parse(u).unwrap());
        assert!(link("https://cdn.example/v.mp4"));
        assert!(link("http://127.0.0.1:8080/v.mp4"), "the allowed test blog");
        for u in [
            "http://192.168.1.1/cgi",
            "http://127.0.0.1/x",
            "http://[::1]/x",
            "http://LOCALHOST./x",
            "http://a.localhost/x",
            "http://10.0.0.1:8080/x",
            "http://[2001::1]/x",
            "http://[fec0::1]/x",
            "http://[100::1]/x",
        ] {
            assert!(!link(u), "{u}");
        }
        assert!(check_addresses("localhost:8080", &local, &allow("localhost:8080")).is_ok());
        assert!(check_addresses("localhost:8080", &local, &allow("LOCALHOST:8080")).is_ok());
        assert!(check_addresses("localhost:8081", &local, &allow("localhost:8080")).is_err());
        assert!(check_addresses("evil.example:8080", &local, &allow("localhost:8080")).is_err());
    }

    #[test]
    fn a_robots_txt_that_redirects_is_fetched_once() {
        let m = crate::mock::Mock::start();
        let mut moved = crate::mock::Resp::ok("text/plain", "");
        moved.status = 301;
        moved.headers.push(("Location", "/".into()));
        m.set("/robots.txt", moved);
        m.set("/", crate::mock::Resp::ok("text/html", "home"));
        let client = Client::new(Limits::default(), vec![m.host_port.clone()]);
        let page = client
            .text(&Url::parse(&format!("{}/", m.base)).unwrap())
            .unwrap();
        assert_eq!(page.body, "home");
        assert_eq!(m.requests("/robots.txt"), 1);
    }

    #[test]
    fn private_address_is_refused_by_default_before_connecting() {
        // An IP literal needs no DNS, and the guard refuses before any
        // connection is opened: this test touches no network.
        let client = Client::new(Limits::default(), Vec::new());
        let url = Url::parse("http://127.0.0.1:9/robots.txt").unwrap();
        match client.text(&url) {
            Err(Error::Refused(why)) => assert!(why.contains("127.0.0.1"), "{why}"),
            Err(e) => panic!("expected a refusal, got {e}"),
            Ok(_) => panic!("expected a refusal, got a page"),
        }
    }

    #[test]
    fn robots_rules() {
        let r = Robots::parse(
            "User-agent: *\nDisallow: /wp-admin/\nAllow: /wp-admin/admin-ajax.php\n\
             Disallow: /*.mp4$\n\nUser-agent: other\nDisallow: /\n",
            ROBOTS_AGENT,
        );
        assert!(r.allows("/wp-content/uploads/a.jpg"));
        assert!(!r.allows("/wp-admin/x"));
        assert!(r.allows("/wp-admin/admin-ajax.php"));
        assert!(!r.allows("/wp-content/uploads/a.mp4"));
        assert!(r.allows("/wp-content/uploads/a.mp4x"));

        // A group for us replaces the * group.
        let r = Robots::parse(
            "User-agent: *\nDisallow: /\n\nUser-agent: pressreel\nDisallow: /private/\n",
            ROBOTS_AGENT,
        );
        assert!(r.allows("/wp-content/uploads/a.mp4"));
        assert!(!r.allows("/private/a"));

        // Several agents share one group; empty Disallow allows everything.
        let r = Robots::parse("User-agent: a\nUser-agent: *\nDisallow:\n", ROBOTS_AGENT);
        assert!(r.allows("/anything"));
        assert!(!Robots::disallow_all().allows("/x"));
    }

    #[test]
    fn header_parsing() {
        assert_eq!(parse_content_range_total("bytes 0-63/12345"), Some(12345));
        assert_eq!(parse_content_range_total("bytes 0-63/*"), None);
        assert_eq!(parse_content_range_total(""), None);
        assert_eq!(parse_retry_after("7"), Some(Duration::from_secs(7)));
        assert_eq!(
            parse_retry_after("Wed, 21 Oct 2026 07:28:00 GMT"),
            Some(Duration::from_secs(60))
        );
        assert_eq!(parse_retry_after(""), None);
    }
}
