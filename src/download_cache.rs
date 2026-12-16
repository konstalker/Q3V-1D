//! Thread-safe, deduplicating HTTP download cache.
//!
//! Port of `download_cache.py`. Every URL maps to exactly one file on
//! disk: `<cache>/<sha256(url)[:16]>_<basename>` + a `.meta.json`
//! sidecar (size/ETag/Last-Modified). Guarantees are unchanged:
//!
//! * **Single-flight** — N threads asking for the same URL concurrently
//!   produce exactly ONE network GET (per-URL lock; everyone else
//!   waits and reuses the result).
//! * **Persistent reuse** — the file survives restarts; a later call
//!   revalidates with a cheap HEAD and only re-GETs when the remote
//!   object changed. Offline, a previously verified file is trusted.
//! * **Parallelism** — different URLs use different locks.
//! * **Reliability** — download to `<file>.part`, size-verify against
//!   Content-Length, atomic rename. Range resume is honoured only
//!   when the server proves it (206 + matching Content-Range);
//!   otherwise restart from scratch. Retries with exponential
//!   backoff; cancellation via [`CancelToken`].
//!
//! `reset()` clears only in-memory state; the on-disk cache survives.

use crate::config::{check_cancel, CancelToken};
use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) Q3V-1D/2";
const CHUNK: usize = 64 * 1024;

/// Byte-level progress: `(downloaded, total)`.
pub type BytesProgress = Arc<dyn Fn(u64, Option<u64>) + Send + Sync>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheMeta {
    pub url: String,
    pub size: Option<u64>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

#[derive(Debug, Clone)]
struct HeadInfo {
    size: Option<u64>,
    etag: Option<String>,
    last_modified: Option<String>,
}

#[derive(Default)]
struct State {
    completed: HashMap<String, CacheMeta>,
    text_cache: HashMap<String, (Instant, String)>,
}

pub struct DownloadCache {
    dir: PathBuf,
    agent: ureq::Agent,
    state: Mutex<State>,
    url_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

fn sha256_hex16(s: &str) -> String {
    let digest = Sha256::digest(s.as_bytes());
    let mut out = String::with_capacity(16);
    for b in &digest[..8] {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(v) = u8::from_str_radix(hex, 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Deterministic cache file path for *url* inside *dir*
/// (same URL -> same path, across processes and implementations).
pub fn asset_path_in(dir: &Path, url: &str) -> PathBuf {
    let digest = sha256_hex16(url);
    let path_part = url.split(['?', '#']).next().unwrap_or(url);
    let base_raw = path_part.rsplit('/').next().unwrap_or("");
    let decoded = percent_decode(base_raw);
    let sanitized: String = decoded
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    let base = if sanitized.is_empty() {
        "asset".to_string()
    } else {
        sanitized
    };
    dir.join(format!("{digest}_{base}"))
}

fn meta_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".meta.json");
    PathBuf::from(s)
}

fn part_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".part");
    PathBuf::from(s)
}

fn content_range_start(value: Option<&str>) -> Option<u64> {
    let v = value?;
    let rest = v.strip_prefix("bytes")?.trim_start();
    let num: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    num.parse().ok()
}

fn backoff_sleep(attempt: u32, cancel: &CancelToken) -> Result<()> {
    let base = (0.5 * 2f64.powi(attempt as i32)).min(8.0);
    // Jitter without a rand dependency: nanosecond clock hash.
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let jitter = ((nanos >> 16) % 250) as f64 / 1000.0;
    let deadline = Instant::now() + Duration::from_secs_f64(base + jitter);
    while Instant::now() < deadline {
        check_cancel(cancel)?;
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

impl DownloadCache {
    pub fn new(dir: PathBuf) -> Result<DownloadCache> {
        std::fs::create_dir_all(&dir)?;
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            .timeout_read(Duration::from_secs(30))
            .timeout_write(Duration::from_secs(30))
            .redirects(5)
            .build();
        Ok(DownloadCache {
            dir,
            agent,
            state: Mutex::new(State::default()),
            url_locks: Mutex::new(HashMap::new()),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The shared HTTP agent (connection pooling across requests —
    /// the Python version opened a fresh connection every time).
    pub fn agent(&self) -> &ureq::Agent {
        &self.agent
    }

    pub fn asset_path(&self, url: &str) -> PathBuf {
        asset_path_in(&self.dir, url)
    }

    /// Clear in-memory state only. On-disk files are kept on purpose:
    /// they are what makes reuse across launches work.
    pub fn reset(&self) {
        let mut state = self.state.lock().unwrap();
        state.completed.clear();
        state.text_cache.clear();
        drop(state);
        self.url_locks.lock().unwrap().clear();
    }

    fn lock_for(&self, url: &str) -> Arc<Mutex<()>> {
        let mut locks = self.url_locks.lock().unwrap();
        locks
            .entry(url.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    fn mark_completed(&self, url: &str, meta: CacheMeta) {
        self.state
            .lock()
            .unwrap()
            .completed
            .insert(url.to_string(), meta);
    }

    fn completed_info(&self, url: &str) -> Option<CacheMeta> {
        self.state.lock().unwrap().completed.get(url).cloned()
    }

    fn head(&self, url: &str, timeout: Duration) -> Option<HeadInfo> {
        let resp = match self
            .agent
            .head(url)
            .set("User-Agent", USER_AGENT)
            .timeout(timeout)
            .call()
        {
            Ok(r) => r,
            // ureq turns 4xx/5xx into Err(Status) by default; for HEAD
            // revalidation the status itself is the information.
            Err(ureq::Error::Status(_, r)) => r,
            Err(_) => return None,
        };
        if resp.status() >= 400 {
            return None;
        }
        Some(HeadInfo {
            size: resp.header("Content-Length").and_then(|v| v.parse().ok()),
            etag: resp.header("ETag").map(|s| s.to_string()),
            last_modified: resp.header("Last-Modified").map(|s| s.to_string()),
        })
    }

    fn read_meta(&self, path: &Path) -> Option<CacheMeta> {
        let text = std::fs::read_to_string(meta_path(path)).ok()?;
        serde_json::from_str(&text).ok()
    }

    fn write_meta(&self, path: &Path, meta: &CacheMeta) {
        // Meta is an optimisation; the file itself is the cache.
        if let Ok(text) = serde_json::to_string(meta) {
            let tmp = {
                let mut s = meta_path(path).as_os_str().to_owned();
                s.push(format!(".tmp.{}", std::process::id()));
                PathBuf::from(s)
            };
            if let Ok(mut f) = std::fs::File::create(&tmp) {
                if f.write_all(text.as_bytes()).is_ok() {
                    let _ = f.sync_all();
                    let _ = std::fs::rename(&tmp, meta_path(path));
                }
            }
        }
    }

    /// Actual download. Caller holds the per-URL lock (single writer).
    fn download(
        &self,
        url: &str,
        path: &Path,
        head: Option<&HeadInfo>,
        progress: Option<&BytesProgress>,
        cancel: &CancelToken,
        timeout: Duration,
        max_attempts: u32,
    ) -> Result<CacheMeta> {
        let part = part_path(path);
        let mut last_error = String::new();

        for attempt in 0..max_attempts.max(1) {
            check_cancel(cancel)?;
            let attempt_result = (|| -> Result<CacheMeta> {
                let offset = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
                let mut req = self.agent.get(url).set("User-Agent", USER_AGENT);
                if offset > 0 {
                    req = req.set("Range", &format!("bytes={offset}-"));
                }
                let resp = match req.timeout(timeout).call() {
                    Ok(r) => r,
                    Err(ureq::Error::Status(_, r)) => r,
                    Err(e) => {
                        return Err(Error::Download(format!("request failed for {url}: {e}")))
                    }
                };
                let status = resp.status();
                if status != 200 && status != 206 {
                    return Err(Error::Download(format!("HTTP {status} for {url}")));
                }
                let clen: Option<u64> = resp.header("Content-Length").and_then(|v| v.parse().ok());
                let head_size = head.and_then(|h| h.size);

                // Append ONLY if the server proves it honoured Range:
                // 206 AND (matching Content-Range start OR
                // Content-Length == remaining). Anything ambiguous ->
                // restart from scratch, never append garbage.
                let mut append = false;
                if offset > 0 && status == 206 {
                    match content_range_start(resp.header("Content-Range")) {
                        Some(start) if start == offset => append = true,
                        Some(_) => {}
                        None => {
                            if let (Some(hs), Some(cl)) = (head_size, clen) {
                                if offset + cl == hs {
                                    append = true;
                                }
                            }
                        }
                    }
                }

                let (mut downloaded, total) = if append {
                    let total = head_size.or_else(|| clen.map(|c| offset + c));
                    (offset, total)
                } else {
                    (0u64, clen.or(head_size))
                };

                let etag = resp
                    .header("ETag")
                    .map(|s| s.to_string())
                    .or_else(|| head.and_then(|h| h.etag.clone()));
                let last_modified = resp
                    .header("Last-Modified")
                    .map(|s| s.to_string())
                    .or_else(|| head.and_then(|h| h.last_modified.clone()));

                let mut reader = resp.into_reader();
                let mut out = if append {
                    std::fs::OpenOptions::new().append(true).open(&part)?
                } else {
                    std::fs::File::create(&part)?
                };
                let mut buf = vec![0u8; CHUNK];
                let mut last_report = Instant::now();
                loop {
                    check_cancel(cancel)?;
                    let n = reader.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    out.write_all(&buf[..n])?;
                    downloaded += n as u64;
                    if let Some(cb) = progress {
                        if last_report.elapsed() >= Duration::from_millis(100) {
                            last_report = Instant::now();
                            cb(downloaded, total);
                        }
                    }
                }
                out.flush()?;
                let _ = out.sync_all();
                drop(out);

                if let Some(cb) = progress {
                    cb(downloaded, total);
                }

                let expected = total.or(head_size);
                if let Some(exp) = expected {
                    if downloaded != exp {
                        return Err(Error::Download(format!(
                            "size mismatch for {url}: got {downloaded}, expected {exp}"
                        )));
                    }
                }

                std::fs::rename(&part, path)?;
                Ok(CacheMeta {
                    url: url.to_string(),
                    size: Some(downloaded),
                    etag,
                    last_modified,
                })
            })();

            match attempt_result {
                Ok(meta) => return Ok(meta),
                Err(Error::Cancelled) => return Err(Error::Cancelled),
                Err(e) => {
                    last_error = e.to_string();
                    if attempt + 1 < max_attempts {
                        backoff_sleep(attempt, cancel)?;
                    }
                }
            }
        }
        Err(Error::Download(format!(
            "failed to download {url} after {max_attempts} attempt(s): {last_error}"
        )))
    }

    /// Body of `ensure_asset` with the per-URL lock already held
    /// (the Rust `Mutex` is not reentrant, unlike Python's `RLock` —
    /// `fetch_text` goes through this inner path too).
    fn ensure_asset_locked(
        &self,
        url: &str,
        path: &Path,
        progress: Option<&BytesProgress>,
        cancel: &CancelToken,
        timeout: Duration,
        max_attempts: u32,
        fresh: bool,
    ) -> Result<PathBuf> {
        check_cancel(cancel)?;

        // Fast path: already downloaded/validated in this process.
        if !fresh {
            if let Some(done) = self.completed_info(url) {
                let ok = path.is_file()
                    && done
                        .size
                        .map(|s| {
                            std::fs::metadata(path)
                                .map(|m| m.len() == s)
                                .unwrap_or(false)
                        })
                        .unwrap_or(true);
                if ok {
                    return Ok(path.to_path_buf());
                }
            }
        }

        let meta = self.read_meta(path);
        let head = self.head(url, timeout);

        if path.is_file() {
            let fsize = std::fs::metadata(path)?.len();
            if let Some(head) = &head {
                if head.size == Some(fsize) {
                    let meta_etag = meta.as_ref().and_then(|m| m.etag.as_ref());
                    let etag_changed = head.etag.is_some()
                        && meta_etag.is_some()
                        && head.etag.as_ref() != meta_etag;
                    if !etag_changed {
                        self.mark_completed(
                            url,
                            CacheMeta {
                                url: url.to_string(),
                                size: Some(fsize),
                                etag: head
                                    .etag
                                    .clone()
                                    .or_else(|| meta.as_ref().and_then(|m| m.etag.clone())),
                                last_modified: head.last_modified.clone().or_else(|| {
                                    meta.as_ref().and_then(|m| m.last_modified.clone())
                                }),
                            },
                        );
                        return Ok(path.to_path_buf());
                    }
                } else if head.size.is_none()
                    && head.etag.is_some()
                    && meta.as_ref().and_then(|m| m.etag.as_ref()) == head.etag.as_ref()
                {
                    self.mark_completed(
                        url,
                        CacheMeta {
                            url: url.to_string(),
                            size: Some(fsize),
                            etag: head.etag.clone(),
                            last_modified: head.last_modified.clone(),
                        },
                    );
                    return Ok(path.to_path_buf());
                }
            } else if let Some(meta) = &meta {
                // HEAD unreachable (offline / server without HEAD):
                // trust the on-disk cache we previously verified.
                if meta.size.is_none() || meta.size == Some(fsize) {
                    self.mark_completed(url, meta.clone());
                    return Ok(path.to_path_buf());
                }
            }
        }

        let info = self.download(
            url,
            path,
            head.as_ref(),
            progress,
            cancel,
            timeout,
            max_attempts,
        )?;
        self.write_meta(path, &info);
        self.mark_completed(url, info);
        Ok(path.to_path_buf())
    }

    /// Return the local cache path for *url*, downloading it if needed.
    ///
    /// Concurrent calls for the same URL are single-flight: exactly
    /// one GET, everyone else waits and reuses the result.
    /// `fresh=true` skips the in-memory fast path and revalidates
    /// with HEAD (GET only if changed).
    pub fn ensure_asset(
        &self,
        url: &str,
        progress: Option<&BytesProgress>,
        cancel: &CancelToken,
        timeout_secs: u64,
        max_attempts: u32,
        fresh: bool,
    ) -> Result<PathBuf> {
        let path = self.asset_path(url);
        let lock = self.lock_for(url);
        let _guard = lock.lock().unwrap();
        self.ensure_asset_locked(
            url,
            &path,
            progress,
            cancel,
            Duration::from_secs(timeout_secs),
            max_attempts,
            fresh,
        )
    }

    /// Fetch a small text resource (version.txt, modlist.json, ...).
    ///
    /// Single-flight + TTL in-memory cache on top of `ensure_asset`:
    /// repeated/concurrent calls for the same URL within *ttl* cost
    /// zero network traffic. After the TTL the asset is revalidated
    /// with HEAD (GET only if changed).
    pub fn fetch_text(
        &self,
        url: &str,
        timeout_secs: u64,
        ttl_secs: u64,
        cancel: &CancelToken,
    ) -> Result<String> {
        {
            let state = self.state.lock().unwrap();
            if let Some((expires, text)) = state.text_cache.get(url) {
                if *expires > Instant::now() {
                    return Ok(text.clone());
                }
            }
        }
        let lock = self.lock_for(url);
        let _guard = lock.lock().unwrap();
        {
            let state = self.state.lock().unwrap();
            if let Some((expires, text)) = state.text_cache.get(url) {
                if *expires > Instant::now() {
                    return Ok(text.clone());
                }
            }
        }
        let path = self.asset_path(url);
        self.ensure_asset_locked(
            url,
            &path,
            None,
            cancel,
            Duration::from_secs(timeout_secs),
            3,
            true,
        )?;
        let text = std::fs::read_to_string(&path)
            .map(|s| s)
            .unwrap_or_else(|_| {
                let bytes = std::fs::read(&path).unwrap_or_default();
                String::from_utf8_lossy(&bytes).into_owned()
            });
        self.state.lock().unwrap().text_cache.insert(
            url.to_string(),
            (Instant::now() + Duration::from_secs(ttl_secs), text.clone()),
        );
        Ok(text)
    }

    /// Drop the cached file/meta/part for *url* and all in-memory state.
    pub fn invalidate(&self, url: &str) {
        let path = self.asset_path(url);
        let lock = self.lock_for(url);
        let _guard = lock.lock().unwrap();
        for candidate in [path.clone(), meta_path(&path), part_path(&path)] {
            let _ = std::fs::remove_file(candidate);
        }
        let mut state = self.state.lock().unwrap();
        state.completed.remove(url);
        state.text_cache.remove(url);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asset_naming_matches_python() {
        // sha256("https://example.com/a/b.zip")[:16] + sanitized basename
        let p = asset_path_in(Path::new("./cache"), "https://example.com/a/b%20c.zip?x=1");
        let name = p.file_name().unwrap().to_string_lossy();
        assert!(name.ends_with("_b_c.zip"), "got {name}");
        assert_eq!(name.len(), 16 + 1 + 7); // "b_c.zip"
                                            // Same URL -> same path; different URL -> different path.
        let p2 = asset_path_in(Path::new("./cache"), "https://example.com/a/b%20c.zip?x=1");
        assert_eq!(p, p2);
        let p3 = asset_path_in(Path::new("./cache"), "https://example.com/a/other.zip");
        assert_ne!(p, p3);
    }

    #[test]
    fn content_range_parsing() {
        assert_eq!(content_range_start(Some("bytes 100-199/200")), Some(100));
        assert_eq!(content_range_start(Some("bytes */200")), None);
        assert_eq!(content_range_start(None), None);
    }
}
