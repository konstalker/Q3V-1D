#![allow(dead_code)]
mod common;

use common::TempDir;
use q3v1d::bmod::Bmod;
use std::collections::HashMap;
use std::path::PathBuf;

/// Build a minimal layout: root/{version,sversion}, root/engines/mod_tree/
fn layout() -> (TempDir, PathBuf, PathBuf) {
    let root = TempDir::new();
    std::fs::write(root.join("version"), "v2.02").unwrap();
    std::fs::write(root.join("sversion"), "v2.01").unwrap();
    let mod_tree = root.join("engines/mod_tree");
    std::fs::create_dir_all(&mod_tree).unwrap();
    let root_path = root.path().to_path_buf();
    (root, mod_tree, root_path)
}

#[test]
fn set_get_tag_replacement_and_placeholders() {
    let (_root, mod_tree, version_root) = layout();
    std::fs::write(
        mod_tree.join("main.bmod"),
        "scripts;scripts|$\ncompilation;kon|@\nengine;Quake3e-void|0\n",
    )
    .unwrap();
    let bmod = Bmod::load_from(&mod_tree, "main", Some(&version_root)).unwrap();
    assert_eq!(bmod.get_version("scripts"), "v2.01");
    assert_eq!(bmod.get_version("kon"), "v2.02");
    assert_eq!(bmod.get_version("Quake3e-void"), "0");
    assert_eq!(bmod.get_version("nope"), "0");
    assert!(bmod.contains("kon"));

    // Installing under an occupied tag replaces the occupant.
    bmod.set("newmod", Some("7".into()), "compilation");
    assert!(!bmod.contains("kon"));
    assert_eq!(
        bmod.get_by_tag("compilation"),
        Some(("newmod".into(), "7".into()))
    );

    // Removal via set(None) only works for the current occupant.
    bmod.set("kon", None, "compilation");
    assert!(bmod.contains("newmod"));
    bmod.set("newmod", None, "compilation");
    assert!(!bmod.contains("newmod"));

    bmod.save().unwrap();
    let reloaded = Bmod::load_from(&mod_tree, "main", Some(&version_root)).unwrap();
    assert_eq!(reloaded.get_version("scripts"), "v2.01");
    assert!(!reloaded.contains("newmod"));
}

#[test]
fn manifests_priority_and_ownership() {
    let (_root, mod_tree, version_root) = layout();
    let bmod = Bmod::load_from(&mod_tree, "main", Some(&version_root)).unwrap();
    bmod.set("bigmod", Some("1".into()), "compilation");
    bmod.set("smallmod", Some("1".into()), "configs");
    bmod.save().unwrap();
    bmod.save_manifest(
        "bigmod",
        &[
            "../baseq3/mods/shared.txt".into(),
            "../baseq3/mods/bigonly.txt".into(),
        ],
    )
    .unwrap();
    bmod.save_manifest("smallmod", &["../baseq3/mods/shared.txt".into()])
        .unwrap();

    assert_eq!(bmod.file_count("bigmod"), 2);
    assert_eq!(bmod.file_count("smallmod"), 1);
    // Ascending priority: big (low) first, small (high) last.
    let order = bmod.priority_order(
        &["smallmod".to_string(), "bigmod".to_string()],
        &HashMap::new(),
    );
    assert_eq!(order, vec!["bigmod".to_string(), "smallmod".to_string()]);

    // Smaller mod owns the shared file.
    let owner = bmod.owner_of("../baseq3/mods/shared.txt").unwrap();
    assert_eq!(owner.0, "smallmod");

    // Manifests persist across reload.
    let reloaded = Bmod::load_from(&mod_tree, "main", Some(&version_root)).unwrap();
    assert_eq!(reloaded.load_manifest("bigmod").len(), 2);
    assert!(reloaded.has_manifest("smallmod"));

    // delete_manifest removes manifest AND the .bmod entry (the old
    // Python bug resurrected removed mods on the next save).
    reloaded.set("smallmod", Some("1".into()), "configs");
    reloaded.save().unwrap();
    reloaded.delete_manifest("smallmod").unwrap();
    assert!(!reloaded.contains("smallmod"));
    assert!(!reloaded.has_manifest("smallmod"));
    let again = Bmod::load_from(&mod_tree, "main", Some(&version_root)).unwrap();
    assert!(!again.contains("smallmod"));
    assert_eq!(
        again.owner_of("../baseq3/mods/shared.txt").unwrap().0,
        "bigmod"
    );
}

#[test]
fn concurrent_mutations_do_not_corrupt() {
    let (_root, mod_tree, version_root) = layout();
    let bmod =
        std::sync::Arc::new(Bmod::load_from(&mod_tree, "main", Some(&version_root)).unwrap());
    let mut handles = Vec::new();
    for i in 0..8 {
        let bmod = bmod.clone();
        handles.push(std::thread::spawn(move || {
            let name = format!("mod{i}");
            bmod.set(&name, Some("1".into()), &format!("tag{i}"));
            bmod.save_manifest(&name, &[format!("../baseq3/{name}.txt")])
                .unwrap();
            bmod.save().unwrap();
            let _ = bmod.build_ownership();
            let _ = bmod.get_version(&name);
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(bmod.mod_list().len(), 8);
    // No leftover temp files from atomic writes.
    let leftovers: Vec<_> = std::fs::read_dir(&mod_tree)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
        .collect();
    assert!(leftovers.is_empty(), "temp leftovers: {leftovers:?}");
}
