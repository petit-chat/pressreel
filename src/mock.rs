//! A tiny blog server for tests: 127.0.0.1 on port 0, so tests run in
//! parallel and never touch the internet. Routes can change while it runs
//! (a new post appears, a page breaks), every request is recorded, and a
//! test can wait for a request or hold one back (no fixed sleeps).

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub struct Resp {
    pub status: u16,
    pub content_type: &'static str,
    pub body: Vec<u8>,
    /// When set, a request with this If-None-Match gets 304.
    pub etag: Option<String>,
    /// More headers, such as the REST API's `X-WP-TotalPages`.
    pub headers: Vec<(&'static str, String)>,
}

impl Resp {
    pub fn ok(content_type: &'static str, body: impl Into<Vec<u8>>) -> Resp {
        Resp {
            status: 200,
            content_type,
            body: body.into(),
            etag: None,
            headers: Vec::new(),
        }
    }
}

/// The first bytes of an MP4 file: enough for `finder::sniff`.
pub const MP4: &[u8] = b"\0\0\0\x18ftypmp42\0\0\0\0mp42isom\0\0\0\x08free";

/// Where a held request waits for its signal.
type Gate = Arc<Mutex<Receiver<()>>>;
/// Answers the paths no route names (e.g. a query listing post ids).
type Fallback = Arc<dyn Fn(&str) -> Option<Resp> + Send + Sync>;

#[derive(Clone, Default)]
pub struct Mock {
    routes: Arc<Mutex<HashMap<String, Resp>>>,
    fallback: Arc<Mutex<Option<Fallback>>>,
    /// Answers used once each, in order, before `routes`.
    sequences: Arc<Mutex<HashMap<String, std::collections::VecDeque<Resp>>>>,
    /// Path and query of every request, in order.
    pub log: Arc<Mutex<Vec<String>>>,
    /// Told after each answer is written: the path;
    /// and "HELD <path>" when a held request arrives.
    watch: Arc<Mutex<Option<Sender<String>>>>,
    /// Paths that wait for a signal before answering.
    held: Arc<Mutex<HashMap<String, Gate>>>,
    pub base: String,
    /// "127.0.0.1:port", for the client's exact-host exception.
    pub host_port: String,
}

impl Mock {
    pub fn start() -> Mock {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let host_port = listener.local_addr().unwrap().to_string();
        let mock = Mock {
            base: format!("http://{host_port}"),
            host_port,
            ..Mock::default()
        };
        let m = mock.clone();
        // The thread ends with the test process.
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let m = m.clone();
                std::thread::spawn(move || {
                    let _ = m.answer(stream);
                });
            }
        });
        mock
    }

    /// Sets what a path (with its query, e.g. "/feed/?paged=2") answers.
    pub fn set(&self, path: &str, resp: Resp) {
        self.routes.lock().unwrap().insert(path.to_string(), resp);
    }

    /// What answers a path no `set` names.
    pub fn set_fallback(&self, f: impl Fn(&str) -> Option<Resp> + Send + Sync + 'static) {
        *self.fallback.lock().unwrap() = Some(Arc::new(f));
    }

    /// One answer per request, in order; then the path's `set` answer.
    pub fn set_sequence(&self, path: &str, resps: Vec<Resp>) {
        self.sequences
            .lock()
            .unwrap()
            .insert(path.to_string(), resps.into());
    }

    pub fn requests(&self, path: &str) -> usize {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|p| *p == path)
            .count()
    }

    /// Events of the requests that follow (see `watch`).
    pub fn watch(&self) -> Receiver<String> {
        let (tx, rx) = channel();
        *self.watch.lock().unwrap() = Some(tx);
        rx
    }

    /// Requests for `path` wait until the returned sender sends or drops.
    pub fn hold(&self, path: &str) -> Sender<()> {
        let (tx, rx) = channel();
        self.held
            .lock()
            .unwrap()
            .insert(path.to_string(), Arc::new(Mutex::new(rx)));
        tx
    }

    fn tell(&self, event: String) {
        if let Some(tx) = &*self.watch.lock().unwrap() {
            let _ = tx.send(event);
        }
    }

    fn answer(&self, stream: std::net::TcpStream) -> std::io::Result<()> {
        let mut reader = BufReader::new(stream.try_clone()?);
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let path = line.split_whitespace().nth(1).unwrap_or("/").to_string();
        let (mut range, mut if_none_match, mut length) = (None, None, 0);
        loop {
            let mut h = String::new();
            if reader.read_line(&mut h)? == 0 || h.trim().is_empty() {
                break;
            }
            let (name, value) = h.split_once(':').unwrap_or((&h, ""));
            match name.to_ascii_lowercase().as_str() {
                "range" => range = Some(value.trim().to_string()),
                "if-none-match" => if_none_match = Some(value.trim().to_string()),
                "content-length" => length = value.trim().parse().unwrap_or(0),
                _ => {}
            }
        }
        let event = path.clone();
        // Read, so the connection stays in step; not used.
        reader.read_exact(&mut vec![0; length])?;
        self.log.lock().unwrap().push(path.clone());
        let held = self.held.lock().unwrap().get(&path).cloned();
        if let Some(rx) = held {
            self.tell(format!("HELD {path}"));
            let _ = rx.lock().unwrap().recv();
        }
        let next = self
            .sequences
            .lock()
            .unwrap()
            .get_mut(&path)
            .and_then(|q| q.pop_front());
        let resp = next
            .or_else(|| self.routes.lock().unwrap().get(&path).cloned())
            .or_else(|| {
                let f = self.fallback.lock().unwrap().clone();
                f.and_then(|f| f(&path))
            });
        let resp = resp.unwrap_or(Resp {
            status: 404,
            content_type: "text/html",
            body: b"not found".to_vec(),
            etag: None,
            headers: Vec::new(),
        });
        let (mut status, mut body) = (resp.status, resp.body.clone());
        let total = body.len();
        let mut extra = String::new();
        if resp.etag.is_some() && resp.etag == if_none_match {
            (status, body) = (304, Vec::new());
        } else if status == 200
            && let Some(r) = range
            && let Some(end) = r
                .strip_prefix("bytes=0-")
                .and_then(|e| e.parse::<usize>().ok())
        {
            status = 206;
            body.truncate(end + 1);
            extra = format!(
                "Content-Range: bytes 0-{}/{total}\r\n",
                body.len().saturating_sub(1)
            );
        }
        let mut head = format!(
            "HTTP/1.1 {status} X\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
            resp.content_type,
            body.len()
        );
        head.push_str(&extra);
        if let Some(e) = &resp.etag {
            head.push_str(&format!("ETag: {e}\r\n"));
        }
        for (k, v) in &resp.headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        let mut stream = stream;
        stream.write_all(head.as_bytes())?;
        stream.write_all(b"\r\n")?;
        stream.write_all(&body)?;
        stream.flush()?;
        self.tell(event);
        Ok(())
    }
}
