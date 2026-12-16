#![allow(dead_code)]
mod common;

use common::{make_zip, TempDir, TestServer};
use q3v1d::bmod::Bmod;
use q3v1d::config::{new_cancel_token, Config};
use q3v1d::download_cache::DownloadCache;
use q3v1d::upd::Services;
use std::sync::Arc;

struct Fixture {
    _root: TempDir,
    services: Services,
    server: TestServer,
    root_path: std::path::PathBuf,
}

fn zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let dir = TempDir::new();
    let p = dir.join("tmp.zip");
    make_zip(&p, entries);
    std::fs::read(&p).unwrap()
}

/// Two mods: `bigmod` (2 files) and `smallmod` (1 file) sharing
/// `shared.txt`. Small wins by manifest-size priority. Plus
/// `ver_a`/`ver_b` sharing one version URL (dedup check).
fn fixture() -> Fixture {
    let big_zip = zip_bytes(&[("shared.txt", b"BIG"), ("bigonly.txt", b"BIGONLY")]);
    let small_zip = zip_bytes(&[("shared.txt", b"SMALL")]);
    let server = TestServer::start_dynamic(move |path, base| {
        match path {
        "/big.zip" => Some(big_zip.clone()),
        "/small.zip" => Some(small_zip.clone()),
        "/version.txt" => Some(b"9.9\n".to_vec()),
        "/index.json" => Some(
            format!(
                r#"{{"bigmod":{{"description":"Big mod","tag":"compilation","link":"{base}/big.dconf","version_type":"version","version":"1"}},"smallmod":{{"description":"Small mod","tag":"configs","link":"{base}/small.dconf","version_type":"version","version":"1"}},"ver_a":{{"description":"A","tag":"ta","link":"{base}/big.dconf","version_type":"url","version":"{base}/version.txt"}},"ver_b":{{"description":"B","tag":"tb","link":"{base}/big.dconf","version_type":"url","version":"{base}/version.txt"}}}}"#
            )
            .into_bytes(),
        ),
        "/big.dconf" => Some(
            format!(
                "a;big.zip;{base}/big.zip;shared.txt;../baseq3/mods/;bigonly.txt;../baseq3/mods/\n"
            )
            .into_bytes(),
        ),
        "/small.dconf" => Some(
            format!("a;small.zip;{base}/small.zip;shared.txt;../baseq3/mods/\n").into_bytes(),
        ),
        _ => None,
    }
    });
    let base = server.base_url().to_string();

    let root = TempDir::new();
    let engines = root.join("engines");
    std::fs::create_dir_all(engines.join("mod_tree")).unwrap();
    std::fs::create_dir_all(engines.join("download_confs")).unwrap();
    std::fs::create_dir_all(root.join("baseq3/mods")).unwrap();
    std::fs::write(root.join("version"), "v2.02").unwrap();
    std::fs::write(root.join("sversion"), "v2.01").unwrap();
    std::fs::write(
        engines.join("mod_tree/branch.txt"),
        format!("rearchitect\nmain\n{base}/\nlinux\n"),
    )
    .unwrap();
    std::fs::write(engines.join("mod_tree/main.bmod"), "").unwrap();

    let config = Arc::new(Config::load_from(engines.clone()).unwrap());
    let cache = Arc::new(DownloadCache::new(root.join("cache")).unwrap());
    let bmod =
        Arc::new(Bmod::load_from(&engines.join("mod_tree"), "main", Some(root.path())).unwrap());
    let services = Services::with_parts(config, cache, bmod);
    let root_path = root.path().to_path_buf();
    Fixture {
        _root: root,
        services,
        server,
        root_path,
    }
}

#[test]
fn install_overlap_and_remove_restores_lower_provider() {
    let fx = fixture();
    let cancel = new_cancel_token();
    let shared = fx.root_path.join("baseq3/mods/shared.txt");
    let bigonly = fx.root_path.join("baseq3/mods/bigonly.txt");

    // Install big, then small (small wins the shared file).
    fx.services
        .update("bigmod", false, None, None, &cancel, None)
        .unwrap();
    assert_eq!(std::fs::read(&shared).unwrap(), b"BIG");
    assert_eq!(std::fs::read(&bigonly).unwrap(), b"BIGONLY");

    fx.services
        .update("smallmod", false, None, None, &cancel, None)
        .unwrap();
    assert_eq!(std::fs::read(&shared).unwrap(), b"SMALL");

    // Remove small: big's copy of shared.txt is restored from cache.
    fx.services
        .remove("smallmod", None, None, &cancel, None)
        .unwrap();
    assert_eq!(std::fs::read(&shared).unwrap(), b"BIG");
    assert_eq!(std::fs::read(&bigonly).unwrap(), b"BIGONLY");
    assert!(!fx.services.bmod().contains("smallmod"));

    // Remove big: its files are deleted.
    fx.services
        .remove("bigmod", None, None, &cancel, None)
        .unwrap();
    assert!(!shared.exists());
    assert!(!bigonly.exists());
    assert!(!fx.services.bmod().contains("bigmod"));
}

#[test]
fn installing_lower_priority_does_not_clobber_higher() {
    let fx = fixture();
    let cancel = new_cancel_token();
    let shared = fx.root_path.join("baseq3/mods/shared.txt");

    fx.services
        .update("smallmod", false, None, None, &cancel, None)
        .unwrap();
    assert_eq!(std::fs::read(&shared).unwrap(), b"SMALL");

    // Installing big afterwards must restore small's shared.txt.
    fx.services
        .update("bigmod", false, None, None, &cancel, None)
        .unwrap();
    assert_eq!(std::fs::read(&shared).unwrap(), b"SMALL");
    assert!(fx.root_path.join("baseq3/mods/bigonly.txt").exists());
}

#[test]
fn modlist_and_version_url_fetched_once_per_session() {
    let fx = fixture();
    let cancel = new_cancel_token();

    let m1 = fx.services.get_modlist(false).unwrap();
    let m2 = fx.services.get_modlist(false).unwrap();
    assert_eq!(m1.len(), m2.len());
    assert_eq!(fx.server.count("GET", "/index.json"), 1);

    // ver_a and ver_b share one version URL: one GET for both.
    let va = fx.services.get_version("ver_a", Some(&m1), &cancel, None);
    let vb = fx.services.get_version("ver_b", Some(&m1), &cancel, None);
    assert_eq!(va, "9.9");
    assert_eq!(vb, "9.9");
    assert_eq!(fx.server.count("GET", "/version.txt"), 1);
}
