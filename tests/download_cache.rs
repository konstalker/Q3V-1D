#![allow(dead_code)]
mod common;

use common::{TempDir, TestServer};
use q3v1d::config::new_cancel_token;
use q3v1d::download_cache::DownloadCache;
use std::collections::HashMap;
use std::sync::Arc;

fn server_with(body: &[u8]) -> TestServer {
    let mut routes = HashMap::new();
    routes.insert("/file.bin".to_string(), body.to_vec());
    routes.insert("/version.txt".to_string(), b"v42\n".to_vec());
    TestServer::start(routes)
}

#[test]
fn concurrent_same_url_is_single_flight() {
    let body = vec![b'x'; 200_000];
    let server = server_with(&body);
    let dir = TempDir::new();
    let cache = Arc::new(DownloadCache::new(dir.join("cache")).unwrap());
    let url = format!("{}/file.bin", server.base_url());

    let mut handles = Vec::new();
    for _ in 0..8 {
        let cache = cache.clone();
        let url = url.clone();
        handles.push(std::thread::spawn(move || {
            let cancel = new_cancel_token();
            cache.ensure_asset(&url, None, &cancel, 10, 3, false)
        }));
    }
    for h in handles {
        let path = h.join().unwrap().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), body);
    }
    assert_eq!(
        server.count("GET", "/file.bin"),
        1,
        "exactly one GET for 8 concurrent callers"
    );
}

#[test]
fn disk_cache_survives_reset_and_new_instance() {
    let body = b"hello cache".to_vec();
    let server = server_with(&body);
    let dir = TempDir::new();
    let cache_dir = dir.join("cache");
    let url = format!("{}/file.bin", server.base_url());

    let cache = DownloadCache::new(cache_dir.clone()).unwrap();
    let cancel = new_cancel_token();
    let p1 = cache
        .ensure_asset(&url, None, &cancel, 10, 3, false)
        .unwrap();
    assert_eq!(server.count("GET", "/file.bin"), 1);

    // In-memory reset: HEAD revalidation, no new GET.
    cache.reset();
    let p2 = cache
        .ensure_asset(&url, None, &cancel, 10, 3, false)
        .unwrap();
    assert_eq!(p1, p2);
    assert_eq!(server.count("GET", "/file.bin"), 1);

    // Fresh instance (new process): same, via meta sidecar + HEAD.
    let cache2 = DownloadCache::new(cache_dir).unwrap();
    cache2
        .ensure_asset(&url, None, &cancel, 10, 3, false)
        .unwrap();
    assert_eq!(server.count("GET", "/file.bin"), 1);
}

#[test]
fn fetch_text_ttl_and_invalidate() {
    let server = server_with(b"unused");
    let dir = TempDir::new();
    let cache = DownloadCache::new(dir.join("cache")).unwrap();
    let url = format!("{}/version.txt", server.base_url());
    let cancel = new_cancel_token();

    let t1 = cache.fetch_text(&url, 10, 120, &cancel).unwrap();
    let t2 = cache.fetch_text(&url, 10, 120, &cancel).unwrap();
    assert_eq!(t1, "v42\n");
    assert_eq!(t1, t2);
    assert_eq!(server.count("GET", "/version.txt"), 1);

    cache.invalidate(&url);
    let _ = cache.fetch_text(&url, 10, 120, &cancel).unwrap();
    assert_eq!(server.count("GET", "/version.txt"), 2);
}

#[test]
fn cancelled_download_errors_without_file() {
    let server = server_with(b"data");
    let dir = TempDir::new();
    let cache = DownloadCache::new(dir.join("cache")).unwrap();
    let url = format!("{}/file.bin", server.base_url());
    let cancel = new_cancel_token();
    cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    let err = cache
        .ensure_asset(&url, None, &cancel, 10, 3, false)
        .unwrap_err();
    assert!(err.is_cancelled(), "expected cancellation, got {err}");
    assert!(!cache.asset_path(&url).exists());
}
