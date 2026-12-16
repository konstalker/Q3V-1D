//! Shared offline-test helpers: temp dirs + a tiny stdlib HTTP server.
//!
//! The server implements just enough HTTP/1.1 for the download cache:
//! HEAD, GET, and single-range GET (`Range: bytes=N-` -> 206 +
//! Content-Range), with per-route request counting so tests can
//! assert "exactly one GET" style guarantees.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new() -> TempDir {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path =
            std::env::temp_dir().join(format!("q3v1d-test-{}-{n}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        TempDir { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn join(&self, rel: &str) -> PathBuf {
        self.path.join(rel)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

pub struct TestServer {
    base_url: String,
    counts: Arc<Mutex<HashMap<String, usize>>>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

type DynamicHandler = Arc<dyn Fn(&str, &str) -> Option<Vec<u8>> + Send + Sync>;

impl TestServer {
    /// Serve `routes` (path -> body). ETag is derived from the body.
    pub fn start(routes: HashMap<String, Vec<u8>>) -> TestServer {
        TestServer::start_inner(routes, None)
    }

    /// Serve routes generated per-request by `handler(path, base_url)`
    /// (for bodies that must embed the server's own base URL, like
    /// index.json/dconf files in the upd tests), plus static routes.
    pub fn start_dynamic<F>(handler: F) -> TestServer
    where
        F: Fn(&str, &str) -> Option<Vec<u8>> + Send + Sync + 'static,
    {
        TestServer::start_inner(HashMap::new(), Some(Arc::new(handler)))
    }

    fn start_inner(
        routes: HashMap<String, Vec<u8>>,
        dynamic: Option<DynamicHandler>,
    ) -> TestServer {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let counts = Arc::new(Mutex::new(HashMap::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let routes = Arc::new(routes);
        let base_url = format!("http://127.0.0.1:{port}");
        let handle = {
            let counts = counts.clone();
            let stop = stop.clone();
            let base_url = base_url.clone();
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let routes = routes.clone();
                            let counts = counts.clone();
                            let dynamic = dynamic.clone();
                            let base_url = base_url.clone();
                            std::thread::spawn(move || {
                                handle_conn(stream, &routes, &counts, dynamic.as_deref(), &base_url)
                            });
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            })
        };
        TestServer {
            base_url: format!("http://127.0.0.1:{port}"),
            counts,
            stop,
            handle: Some(handle),
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Number of requests seen for e.g. `"GET /big.zip"`.
    pub fn count(&self, method: &str, path: &str) -> usize {
        self.counts
            .lock()
            .unwrap()
            .get(&format!("{method} {path}"))
            .copied()
            .unwrap_or(0)
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn handle_conn(
    mut stream: std::net::TcpStream,
    routes: &HashMap<String, Vec<u8>>,
    counts: &Mutex<HashMap<String, usize>>,
    dynamic: Option<&(dyn Fn(&str, &str) -> Option<Vec<u8>> + Send + Sync)>,
    base_url: &str,
) {
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
    // Read request head (up to blank line).
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > 64 * 1024 {
                    break;
                }
            }
            Err(_) => return,
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines = text.lines();
    let Some(request_line) = lines.next() else {
        return;
    };
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");
    let mut headers: HashMap<String, String> = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_lowercase(), v.trim().to_string());
        }
    }
    *counts
        .lock()
        .unwrap()
        .entry(format!("{method} {path}"))
        .or_insert(0) += 1;

    let dynamic_body = dynamic.and_then(|f| f(path, base_url));
    let static_body;
    let Some(body) = (match &dynamic_body {
        Some(b) => Some(b),
        None => {
            static_body = routes.get(path).cloned();
            static_body.as_ref()
        }
    }) else {
        let _ = stream
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        return;
    };
    let etag = format!("\"v{}-{}\"", body.len(), path.replace('/', "_"));
    let mut response_head = String::new();
    let mut response_body: &[u8] = body;
    let mut status = "200 OK";
    let mut extra = String::new();
    if method == "GET" {
        if let Some(range) = headers.get("range") {
            if let Some(start_s) = range
                .strip_prefix("bytes=")
                .and_then(|r| r.strip_suffix('-'))
            {
                if let Ok(start) = start_s.parse::<usize>() {
                    if start < body.len() {
                        status = "206 Partial Content";
                        response_body = &body[start..];
                        extra = format!(
                            "Content-Range: bytes {start}-{}/{}\r\n",
                            body.len() - 1,
                            body.len()
                        );
                    }
                }
            }
        }
    }
    response_head.push_str(&format!("HTTP/1.1 {status}\r\n"));
    response_head.push_str(&format!("ETag: {etag}\r\n"));
    response_head.push_str(&extra);
    if method == "HEAD" {
        response_head.push_str(&format!("Content-Length: {}\r\n", body.len()));
        response_head.push_str("Connection: close\r\n\r\n");
        let _ = stream.write_all(response_head.as_bytes());
    } else {
        response_head.push_str(&format!("Content-Length: {}\r\n", response_body.len()));
        response_head.push_str("Connection: close\r\n\r\n");
        let _ = stream.write_all(response_head.as_bytes());
        let _ = stream.write_all(response_body);
    }
    let _ = stream.flush();
}

/// Write a zip archive with Stored entries: `[(member_name, bytes)]`.
pub fn make_zip(path: &Path, entries: &[(&str, &[u8])]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let file = std::fs::File::create(path).unwrap();
    let mut writer = zip::ZipWriter::new(file);
    let options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for (name, data) in entries {
        writer.start_file(*name, options).unwrap();
        writer.write_all(data).unwrap();
    }
    writer.finish().unwrap();
}
