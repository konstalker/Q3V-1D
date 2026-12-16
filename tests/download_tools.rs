#![allow(dead_code)]
mod common;

use common::{make_zip, TempDir, TestServer};
use q3v1d::config::{new_cancel_token, Config};
use q3v1d::download_cache::DownloadCache;
use q3v1d::download_tools as dt;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Layout: root/{engines/{mod_tree/branch.txt,download_confs}, baseq3}
fn layout(server_base: &str) -> (TempDir, Config) {
    let root = TempDir::new();
    let engines = root.join("engines");
    std::fs::create_dir_all(engines.join("mod_tree")).unwrap();
    std::fs::create_dir_all(engines.join("download_confs")).unwrap();
    std::fs::create_dir_all(root.join("baseq3/mods")).unwrap();
    std::fs::write(
        engines.join("mod_tree/branch.txt"),
        format!("rearchitect\nmain\n{server_base}/\nlinux\n"),
    )
    .unwrap();
    let config = Config::load_from(engines).unwrap();
    (root, config)
}

#[test]
fn shared_archive_downloaded_once_and_wanted_filtering() {
    // Two mods reference the same archive URL; a third entry is not wanted.
    let zip_bytes = {
        let dir = TempDir::new();
        let p = dir.join("a.zip");
        make_zip(
            &p,
            &[
                ("shared.txt", b"SHARED"),
                ("dir/inner.txt", b"INNER"),
                ("unwanted.txt", b"NOPE"),
            ],
        );
        std::fs::read(&p).unwrap()
    };
    let mut routes = HashMap::new();
    routes.insert("/a.zip".to_string(), zip_bytes);
    routes.insert("/other.zip".to_string(), b"other".to_vec());
    let server = TestServer::start(routes);
    let (root, config) = layout(server.base_url());
    let cache = DownloadCache::new(root.join("cache")).unwrap();
    let cancel = new_cancel_token();

    let dconf = root.join("test.dconf");
    std::fs::write(
        &dconf,
        format!(
            "a;one.zip;{}/a.zip;shared.txt;../baseq3/mods/;dir;../baseq3/mods/\n\
             a;two.zip;{}/a.zip;shared.txt;../baseq3/mods/\n\
             a;three.zip;{}/other.zip;unwanted.txt;../baseq3/mods/\n",
            server.base_url(),
            server.base_url(),
            server.base_url()
        ),
    )
    .unwrap();

    let wanted: HashSet<String> = [
        "../baseq3/mods/shared.txt".to_string(),
        "../baseq3/mods/dir/inner.txt".to_string(),
    ]
    .into_iter()
    .collect();
    let installed = dt::download(
        &cache,
        &config,
        &dconf,
        false,
        Some(&wanted),
        None,
        &cancel,
        None,
    )
    .unwrap();

    // Shared archive fetched exactly once despite two entries.
    assert_eq!(server.count("GET", "/a.zip"), 1);
    // Archive with no wanted files was never downloaded.
    assert_eq!(server.count("GET", "/other.zip"), 0);
    assert!(installed.contains(&"../baseq3/mods/shared.txt".to_string()));
    assert!(installed.contains(&"../baseq3/mods/dir/inner.txt".to_string()));
    assert!(!installed.iter().any(|p| p.contains("unwanted")));

    assert_eq!(
        std::fs::read(root.join("baseq3/mods/shared.txt")).unwrap(),
        b"SHARED"
    );
    assert_eq!(
        std::fs::read(root.join("baseq3/mods/dir/inner.txt")).unwrap(),
        b"INNER"
    );
    assert!(!root.join("baseq3/mods/unwanted.txt").exists());
}

#[test]
fn zip_slip_member_is_rejected() {
    let dir = TempDir::new();
    let zip_path = dir.join("evil.zip");
    make_zip(
        &zip_path,
        &[("dir/ok.txt", b"OK"), ("dir/../../evil.txt", b"EVIL")],
    );

    let (_root, config) = layout("http://127.0.0.1:1");
    let cancel = new_cancel_token();
    // Pair (dir -> ../baseq3/mods/): member dir/../../evil.txt would
    // land at baseq3/evil.txt, outside its destination root
    // (../baseq3/mods/dir) — extraction must refuse it.
    let result = dt::extract_archive(
        &config,
        &zip_path,
        &[("dir".to_string(), "../baseq3/mods/".to_string())],
        None,
        &cancel,
    );
    assert!(result.is_err(), "zip-slip must be rejected, got {result:?}");
    assert!(!_root.join("baseq3/evil.txt").exists());
    assert!(!_root.join("evil.txt").exists());
    assert!(!_root.join("baseq3/mods/evil.txt").exists());
}

#[test]
fn count_archive_files_matches_pairs() {
    let dir = TempDir::new();
    let zip_path = dir.join("a.zip");
    make_zip(
        &zip_path,
        &[("f1.txt", b"1"), ("d/f2.txt", b"2"), ("d/f3.txt", b"3")],
    );
    let n = dt::count_archive_files(
        &zip_path,
        &[
            ("f1.txt".to_string(), "x".to_string()),
            ("d".to_string(), "y".to_string()),
        ],
    )
    .unwrap();
    assert_eq!(n, 3);
}

#[test]
fn file_entry_installs_via_cache() {
    let mut routes = HashMap::new();
    routes.insert("/pak0.pk3".to_string(), b"PAKDATA".to_vec());
    let server = TestServer::start(routes);
    let (root, config) = layout(server.base_url());
    let cache = DownloadCache::new(root.join("cache")).unwrap();
    let cancel = new_cancel_token();
    let dconf = root.join("f.dconf");
    std::fs::write(
        &dconf,
        format!("f;pak0.pk3;{}/pak0.pk3;../baseq3/\n", server.base_url()),
    )
    .unwrap();
    let installed =
        dt::download(&cache, &config, &dconf, false, None, None, &cancel, None).unwrap();
    assert_eq!(installed, vec!["../baseq3/pak0.pk3".to_string()]);
    assert_eq!(
        std::fs::read(root.join("baseq3/pak0.pk3")).unwrap(),
        b"PAKDATA"
    );
    let _ = Arc::new(());
}
