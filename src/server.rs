//! The small HTTP/1.1 server behind the local page (PROMPT.md, "Local
//! server"). It listens on 127.0.0.1 only and answers one request per
//! connection (`Connection: close`), which keeps it simple: no keep-alive,
//! no pipelining, no chunked bodies. Anything unusual gets a clear error.
//! `http.rs` is the outgoing client; this is the only incoming side.

use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

pub const MAX_HEAD: usize = 16 * 1024;
pub const MAX_BODY: usize = 64 * 1024;
const MAX_CONNECTIONS: usize = 32;
/// The whole request is read within `read` (given to `serve`); each write
/// within this: a browser that stops reading a video is dropped.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
pub const READ_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Method {
    Get,
    Post,
}

#[derive(Debug)]
pub struct Request {
    pub method: Method,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

pub enum Body {
    Bytes(Vec<u8>),
    /// The handler writes the whole answer itself, head included (the video
    /// proxy, whose status and headers come from the remote server).
    Raw(WriteAll),
}

pub type WriteAll = Box<dyn FnOnce(&mut dyn Write) -> io::Result<()> + Send>;

pub struct Response {
    pub status: u16,
    pub content_type: &'static str,
    pub headers: Vec<(&'static str, String)>,
    pub body: Body,
}

impl Response {
    pub fn new(status: u16, content_type: &'static str, body: impl Into<Vec<u8>>) -> Response {
        Response {
            status,
            content_type,
            headers: Vec::new(),
            body: Body::Bytes(body.into()),
        }
    }

    pub fn error(status: u16, message: &str) -> Response {
        Response::new(status, "text/plain; charset=utf-8", format!("{message}\n"))
    }
}

/// Serves forever, one thread per connection, at most 32 at a time.
/// The listener must be on 127.0.0.1 only: the page is for this computer.
pub fn serve(
    listener: TcpListener,
    read: Duration,
    handler: Arc<dyn Fn(&Request) -> Response + Send + Sync>,
) -> io::Result<()> {
    let port = listener.local_addr()?.port();
    let open = Arc::new(AtomicUsize::new(0));
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        if open.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
            open.fetch_sub(1, Ordering::SeqCst);
            let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
            let _ = write_response(
                &mut stream,
                Response::error(503, "too many connections; try again"),
            );
            continue;
        }
        let (open, handler) = (open.clone(), handler.clone());
        std::thread::spawn(move || {
            let _ = connection(stream, port, read, &*handler);
            open.fetch_sub(1, Ordering::SeqCst);
        });
    }
    Ok(())
}

fn connection(
    mut stream: TcpStream,
    port: u16,
    read: Duration,
    handler: &dyn Fn(&Request) -> Response,
) -> io::Result<()> {
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    let response = match read_request(&mut stream, read) {
        Ok(req) => match check_origin(&req, port) {
            Ok(()) => return write_response(&mut stream, handler(&req)),
            Err(r) => r,
        },
        Err(r) => r,
    };
    write_response(&mut stream, response)?;
    // Unread request bytes would make the system reset the connection, and
    // the client could lose the error message: read a little before closing.
    stream.shutdown(std::net::Shutdown::Write)?;
    stream.set_read_timeout(Some(Duration::from_secs(1)))?;
    let _ = io::copy(
        &mut (&stream).take(MAX_HEAD as u64 + MAX_BODY as u64),
        &mut io::sink(),
    );
    Ok(())
}

/// Host on every request (a web page elsewhere cannot reach us through a
/// DNS name pointing at 127.0.0.1), Origin on every POST (a page elsewhere
/// cannot submit our forms).
fn check_origin(req: &Request, port: u16) -> Result<(), Response> {
    let hosts = [format!("127.0.0.1:{port}"), format!("localhost:{port}")];
    if !req
        .header("host")
        .is_some_and(|h| hosts.iter().any(|a| a.eq_ignore_ascii_case(h)))
    {
        return Err(Response::error(
            400,
            &format!("wrong Host header; open http://127.0.0.1:{port}/"),
        ));
    }
    if req.method == Method::Post
        && !req.header("origin").is_some_and(|o| {
            hosts
                .iter()
                .any(|a| o.eq_ignore_ascii_case(&format!("http://{a}")))
        })
    {
        return Err(Response::error(
            403,
            "this was not sent from the pressreel page",
        ));
    }
    Ok(())
}

/// Reads and checks one request. Every error is an answer for the client.
fn read_request(stream: &mut TcpStream, limit: Duration) -> Result<Request, Response> {
    let deadline = Instant::now() + limit;
    let mut buf = Vec::with_capacity(1024);
    let head_end = loop {
        if let Some(i) = find(&buf, b"\r\n\r\n") {
            break i;
        }
        if buf.len() >= MAX_HEAD {
            return Err(Response::error(
                431,
                "request headers are larger than 16 KB",
            ));
        }
        let max = MAX_HEAD + 4 - buf.len();
        read_some(stream, &mut buf, max, deadline)?;
    };
    if head_end + 4 > MAX_HEAD {
        return Err(Response::error(
            431,
            "request headers are larger than 16 KB",
        ));
    }
    let mut req = parse_head(&buf[..head_end])?;
    let length = content_length(&req)?;
    if length > MAX_BODY {
        return Err(Response::error(413, "request body is larger than 64 KB"));
    }
    let mut body = buf.split_off(head_end + 4);
    while body.len() < length {
        let max = length - body.len();
        read_some(stream, &mut body, max, deadline)?;
    }
    body.truncate(length);
    req.body = body;
    Ok(req)
}

fn read_some(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
    max: usize,
    deadline: Instant,
) -> Result<(), Response> {
    let timeout = || Response::error(408, "the request took too long");
    let left = deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(timeout)?;
    stream.set_read_timeout(Some(left)).map_err(|_| timeout())?;
    let mut chunk = [0u8; 4096];
    match stream.read(&mut chunk[..max.min(4096)]) {
        Ok(0) => Err(Response::error(
            400,
            "the connection closed in the middle of the request",
        )),
        Ok(n) => {
            buf.extend_from_slice(&chunk[..n]);
            Ok(())
        }
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ) =>
        {
            Err(timeout())
        }
        Err(_) => Err(Response::error(400, "could not read the request")),
    }
}

/// Parses the request line and headers. Pure.
pub fn parse_head(head: &[u8]) -> Result<Request, Response> {
    let bad = |m: &str| Response::error(400, m);
    let text = std::str::from_utf8(head).map_err(|_| bad("the request is not valid text"))?;
    let mut lines = text.split("\r\n");
    let line = lines.next().unwrap_or_default();
    let mut parts = line.split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(bad("malformed request line"));
    };
    if !matches!(version, "HTTP/1.1" | "HTTP/1.0") {
        return Err(Response::error(505, "only HTTP/1.1 is supported"));
    }
    let method = match method {
        "GET" => Method::Get,
        "POST" => Method::Post,
        _ => {
            let mut r = Response::error(405, "only GET and POST are supported");
            r.headers.push(("Allow", "GET, POST".into()));
            return Err(r);
        }
    };
    if !target.starts_with('/') || target.bytes().any(|b| b <= b' ' || b >= 0x7f) {
        return Err(bad("malformed address"));
    }
    // The query is not used by any endpoint.
    let path = target.split_once('?').map_or(target, |(p, _)| p);
    let mut headers = Vec::new();
    for l in lines {
        // No folded lines, no spaces before the colon (RFC 9112).
        let Some((name, value)) = l.split_once(':') else {
            return Err(bad("malformed header"));
        };
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
        {
            return Err(bad("malformed header"));
        }
        headers.push((
            name.to_string(),
            value.trim_matches([' ', '\t']).to_string(),
        ));
    }
    Ok(Request {
        method,
        path: path.into(),
        headers,
        body: Vec::new(),
    })
}

fn content_length(req: &Request) -> Result<usize, Response> {
    if req.header("transfer-encoding").is_some() {
        return Err(Response::error(
            411,
            "chunked bodies are not supported; send Content-Length",
        ));
    }
    let values: Vec<&str> = req
        .headers
        .iter()
        .filter(|(n, _)| n.eq_ignore_ascii_case("content-length"))
        .map(|(_, v)| v.as_str())
        .collect();
    match (values.as_slice(), req.method) {
        ([], Method::Get) => Ok(0),
        ([], Method::Post) => Err(Response::error(411, "a POST needs Content-Length")),
        ([v], _) if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) => {
            Ok(v.parse().unwrap_or(usize::MAX))
        }
        _ => Err(Response::error(400, "bad Content-Length")),
    }
}

/// Ranges are not served here: videos come from the blog through
/// `Body::Raw`, which passes the browser's Range on.
pub fn write_response(stream: &mut dyn Write, r: Response) -> io::Result<()> {
    let body = match r.body {
        Body::Raw(write) => return write(stream),
        Body::Bytes(b) => b,
    };
    let mut head = format!(
        "{}Content-Type: {}\r\nContent-Length: {}\r\n",
        status_line(r.status),
        r.content_type,
        body.len()
    );
    for (name, value) in &r.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(&body)?;
    stream.flush()
}

/// The status line and the headers every answer carries.
/// The reason phrase is optional (RFC 9112), so none is sent.
pub fn status_line(status: u16) -> String {
    // nosniff and DENY: the page is never framed by another site, and no
    // answer is ever run as something other than its type. same-origin, not
    // no-referrer: with no-referrer browsers send "Origin: null" on our own
    // form posts, which the Origin check must refuse; blogs still get no
    // address when the page loads their videos and images.
    format!(
        "HTTP/1.1 {status} \r\nConnection: close\r\nCache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: same-origin\r\n"
    )
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A server on port 0 answering "hello", or a POST's body.
    fn start(read: Duration) -> u16 {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let handler = Arc::new(|req: &Request| match req.path.as_str() {
            "/form" => Response::new(200, "text/plain", req.body.clone()),
            _ => Response::new(200, "text/html", "hello"),
        });
        std::thread::spawn(move || serve(listener, read, handler));
        port
    }

    /// Sends raw bytes and reads the answer until the server closes.
    fn send(port: u16, raw: &[u8]) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.write_all(raw).unwrap();
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out);
        String::from_utf8_lossy(&out).into_owned()
    }

    fn status(answer: &str) -> &str {
        answer.split(' ').nth(1).unwrap_or("")
    }

    #[test]
    fn answers_and_closes() {
        let p = start(READ_TIMEOUT);
        let a = send(
            p,
            format!("GET /?x=1 HTTP/1.1\r\nHost: 127.0.0.1:{p}\r\n\r\n").as_bytes(),
        );
        assert!(a.starts_with("HTTP/1.1 200 \r\n"), "{a}");
        for h in [
            "Connection: close",
            "X-Frame-Options: DENY",
            "Referrer-Policy: same-origin",
        ] {
            assert!(a.contains(h), "{h}");
        }
        assert!(a.ends_with("\r\n\r\nhello"));
    }

    #[test]
    fn checks_host_origin_and_the_request() {
        let p = start(READ_TIMEOUT);
        let host = format!("Host: 127.0.0.1:{p}\r\n");
        let origin = format!("Origin: http://127.0.0.1:{p}\r\n");
        let post =
            |o: &str| format!("POST /form HTTP/1.1\r\n{host}{o}Content-Length: 3\r\n\r\na=1");
        for (raw, want) in [
            (
                format!("GET / HTTP/1.1\r\nHost: LocalHost:{p}\r\n\r\n"),
                "200",
            ),
            ("GET / HTTP/1.1\r\n\r\n".to_string(), "400"),
            (
                format!("GET / HTTP/1.1\r\nHost: evil.example:{p}\r\n\r\n"),
                "400",
            ),
            (
                format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n", p + 1),
                "400",
            ),
            (post(""), "403"),
            (post("Origin: http://evil.example\r\n"), "403"),
            (post("Origin: null\r\n"), "403"),
            (post(&origin), "200"),
            ("GARBAGE\r\n\r\n".to_string(), "400"),
            (format!("GET / HTTP/1.1 extra\r\n{host}\r\n"), "400"),
            (format!("GET / HTTP/2.0\r\n{host}\r\n"), "505"),
            (format!("DELETE / HTTP/1.1\r\n{host}\r\n"), "405"),
            (format!("GET nope HTTP/1.1\r\n{host}\r\n"), "400"),
            (format!("GET / HTTP/1.1\r\n{host} folded\r\n\r\n"), "400"),
            (
                format!("GET / HTTP/1.1\r\nBad Name: x\r\n{host}\r\n"),
                "400",
            ),
            (format!("POST /form HTTP/1.1\r\n{host}{origin}\r\n"), "411"),
            (
                format!(
                    "POST /form HTTP/1.1\r\n{host}{origin}Transfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n"
                ),
                "411",
            ),
            (
                format!(
                    "POST /form HTTP/1.1\r\n{host}{origin}Content-Length: 1\r\nContent-Length: 2\r\n\r\nab"
                ),
                "400",
            ),
            (
                format!("POST /form HTTP/1.1\r\n{host}{origin}Content-Length: -1\r\n\r\n"),
                "400",
            ),
            (
                format!(
                    "GET / HTTP/1.1\r\n{host}X-Big: {}\r\n\r\n",
                    "x".repeat(MAX_HEAD)
                ),
                "431",
            ),
            (
                format!(
                    "POST /form HTTP/1.1\r\n{host}{origin}Content-Length: {}\r\n\r\n",
                    MAX_BODY + 1
                ),
                "413",
            ),
            (
                format!(
                    "POST /form HTTP/1.1\r\n{host}{origin}Content-Length: {MAX_BODY}\r\n\r\n{}",
                    "y".repeat(MAX_BODY)
                ),
                "200",
            ),
        ] {
            assert_eq!(
                status(&send(p, raw.as_bytes())),
                want,
                "{:?}",
                &raw[..raw.len().min(120)]
            );
        }
        assert!(send(p, post(&origin).as_bytes()).ends_with("a=1"));
        assert!(
            send(p, format!("DELETE / HTTP/1.1\r\n{host}\r\n").as_bytes())
                .contains("Allow: GET, POST")
        );
    }

    #[test]
    fn drops_slow_clients() {
        let p = start(Duration::from_millis(200));
        // Half a request, then nothing: the server answers 408 and closes,
        // which ends read_to_end (no sleep in the test).
        let started = Instant::now();
        let a = send(
            p,
            format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{p}\r\n").as_bytes(),
        );
        assert_eq!(status(&a), "408");
        assert!(started.elapsed() < Duration::from_secs(5));
        // A body that never comes.
        let a = send(p, format!("POST /form HTTP/1.1\r\nHost: 127.0.0.1:{p}\r\nOrigin: http://127.0.0.1:{p}\r\nContent-Length: 10\r\n\r\nabc").as_bytes());
        assert_eq!(status(&a), "408");
    }
}
