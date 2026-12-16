//! Installed-mod state: `{tag: [name, version]}` + per-mod file manifests.
//!
//! Port of `bmods_tools.py`. File formats are unchanged, so existing
//! installations keep working:
//!
//! * `mod_tree/{mod_branch}.bmod` — `tag;name|version` per line
//!   (`@` = `<root>/version`, `$` = `<root>/sversion` placeholders on load).
//! * `mod_tree/{mod_branch}.tree` — one tab-indented tree for ALL mods'
//!   manifests (top level = mod name).
//!
//! Mod priority is derived from manifest size (no `tag_order.txt`):
//! the MORE files a mod installs, the LOWER its priority; a small
//! focused mod (few files) wins file conflicts against a big
//! compilation. See [`Bmod::priority_of`].
//!
//! Thread-safety/atomicity match the Python rewrite: every public
//! operation takes the internal mutex, all writes are atomic
//! (temp file in the same dir + fsync + rename), `build_ownership`
//! is cached and invalidated on mutation.

use crate::config::{normalize_path_str, Config};
use crate::error::Result;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// Nested manifest tree (directory name -> children). `BTreeMap`
/// keeps keys sorted, which is exactly the order the Python
/// `_tree_to_lines` produced with `sorted(tree.keys())`.
#[derive(Debug, Default, Clone)]
pub struct Tree(pub BTreeMap<String, Tree>);

/// Priority key: larger = higher priority (wins file conflicts).
/// `(-file_count, name)` — fewer files wins; name is the
/// deterministic tie-breaker.
pub type Priority = (i64, String);

fn paths_to_tree(paths: &[String]) -> Tree {
    let mut root = Tree::default();
    for p in paths {
        let norm = normalize_path_str(p);
        let mut node = &mut root;
        for part in norm.split('/').filter(|s| !s.is_empty() && *s != ".") {
            node = node.0.entry(part.to_string()).or_default();
        }
    }
    root
}

fn tree_to_lines(tree: &Tree, depth: usize, out: &mut Vec<String>) {
    for (name, children) in &tree.0 {
        out.push(format!("{}{}", "\t".repeat(depth), name));
        if !children.0.is_empty() {
            tree_to_lines(children, depth + 1, out);
        }
    }
}

/// Flat path list -> indented tree text.
pub fn tree_text(paths: &[String]) -> String {
    let mut lines = Vec::new();
    tree_to_lines(&paths_to_tree(paths), 0, &mut lines);
    lines.join("\n")
}

/// Indented tree text -> nested map.
pub fn text_to_tree(text: &str) -> Tree {
    let mut root = Tree::default();
    // Stack of (depth, key-path from root); the path is rebuilt per
    // line instead of juggling mutable references into the tree.
    let mut stack: Vec<(i64, Vec<String>)> = vec![(-1, Vec::new())];
    for raw_line in text.split('\n') {
        if raw_line.trim_matches('\t').trim().is_empty() {
            continue;
        }
        let stripped = raw_line.trim_start_matches('\t');
        let depth = (raw_line.len() - stripped.len()) as i64;
        let name = stripped.trim_end_matches('\n').to_string();
        while let Some((d, _)) = stack.last() {
            if *d >= depth {
                stack.pop();
            } else {
                break;
            }
        }
        let mut path: Vec<String> = stack.last().map(|(_, p)| p.clone()).unwrap_or_default();
        path.push(name);
        insert_tree_path(&mut root, &path);
        stack.push((depth, path));
    }
    root
}

fn insert_tree_path(tree: &mut Tree, path: &[String]) {
    if path.is_empty() {
        return;
    }
    let node = tree.0.entry(path[0].clone()).or_default();
    if path.len() > 1 {
        insert_tree_path(node, &path[1..]);
    }
}

/// Nested map -> flat leaf paths (only leaves are files).
pub fn tree_to_paths(tree: &Tree) -> Vec<String> {
    fn walk(tree: &Tree, prefix: &str, out: &mut Vec<String>) {
        for (name, children) in &tree.0 {
            let full = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            if children.0.is_empty() {
                out.push(full);
            } else {
                walk(children, &full, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(tree, "", &mut out);
    out
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Write *text* to *path* atomically (temp in same dir + fsync + rename).
pub fn atomic_write_text(path: &Path, text: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(
        ".{}.tmp.{}.{}",
        path.file_name().and_then(|s| s.to_str()).unwrap_or("file"),
        std::process::id(),
        n
    ));
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.flush()?;
        let _ = f.sync_all();
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

struct Inner {
    /// (tag, name, version) in file/insertion order — one active mod per tag.
    entries: Vec<(String, String, String)>,
    /// name -> (tag, version), O(1) lookups.
    by_name: HashMap<String, (String, String)>,
    /// repo_name -> installed files (normalized, sorted).
    manifests: HashMap<String, Vec<String>>,
    /// path -> (repo_name, priority); invalidated on any mutation.
    ownership_cache: Option<HashMap<String, (String, Priority)>>,
}

pub struct Bmod {
    inner: Mutex<Inner>,
    bmod_path: PathBuf,
    manifest_path: PathBuf,
    mod_tree_dir: PathBuf,
    /// Engines dir (parent of mod_tree) — used to relativize absolute
    /// manifest paths written by the old Python extractor.
    engines_dir: PathBuf,
}

impl Bmod {
    /// Load from the launcher config (`mod_tree/{mod_branch}.bmod`).
    /// A missing `.bmod` file yields an empty state (first launch
    /// calls `save()` right away); the Python version crashed here,
    /// which bought nothing.
    pub fn load(config: &Config) -> Result<Bmod> {
        let mod_tree_dir = config.mod_tree_dir();
        let version_root = config.project_root();
        Bmod::load_from(&mod_tree_dir, &config.mod_branch, Some(&version_root))
    }

    /// Load from explicit paths (tests/offline use).
    /// `version_root` is where `version`/`sversion` placeholder files live.
    pub fn load_from(
        mod_tree_dir: &Path,
        mod_branch: &str,
        version_root: Option<&Path>,
    ) -> Result<Bmod> {
        let bmod_path = mod_tree_dir.join(format!("{mod_branch}.bmod"));
        let manifest_path = mod_tree_dir.join(format!("{mod_branch}.tree"));
        let engines_dir = mod_tree_dir
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));

        let read_version = |name: &str| -> String {
            match version_root {
                Some(root) => std::fs::read_to_string(root.join(name))
                    .map(|s| s.trim_end().to_string())
                    .unwrap_or_default(),
                None => String::new(),
            }
        };
        let (v, sv) = (read_version("version"), read_version("sversion"));

        let mut entries: Vec<(String, String, String)> = Vec::new();
        if bmod_path.is_file() {
            let text = std::fs::read_to_string(&bmod_path)?;
            for line in text.trim_end().split('\n') {
                if line.is_empty() {
                    continue;
                }
                let mut parts = line.split(';');
                let tag = match parts.next() {
                    Some(t) => t.to_string(),
                    None => continue,
                };
                let rest: Vec<&str> = parts.collect();
                if rest.is_empty() {
                    continue;
                }
                // One active entry per tag — take the last one.
                let Some((name, version)) = rest[rest.len() - 1].split_once('|') else {
                    continue;
                };
                let version = match version {
                    "@" => v.clone(),
                    "$" => sv.clone(),
                    other => other.to_string(),
                };
                // Replace in place if the tag is already present.
                if let Some(slot) = entries.iter_mut().find(|(t, _, _)| *t == tag) {
                    slot.1 = name.to_string();
                    slot.2 = version;
                } else {
                    entries.push((tag, name.to_string(), version));
                }
            }
        }

        let by_name: HashMap<String, (String, String)> = entries
            .iter()
            .map(|(tag, name, version)| (name.clone(), (tag.clone(), version.clone())))
            .collect();

        let manifests = load_all_manifests(&manifest_path, &engines_dir);

        Ok(Bmod {
            inner: Mutex::new(Inner {
                entries,
                by_name,
                manifests,
                ownership_cache: None,
            }),
            bmod_path,
            manifest_path,
            mod_tree_dir: mod_tree_dir.to_path_buf(),
            engines_dir,
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Installed version of *repo_name*, or `"0"` if not installed.
    pub fn get_version(&self, repo_name: &str) -> String {
        self.lock()
            .by_name
            .get(repo_name)
            .map(|(_, v)| v.clone())
            .unwrap_or_else(|| "0".to_string())
    }

    /// `set(name, Some(version), tag)` installs *name* as the only mod
    /// under *tag* (replacing any previous occupant).
    /// `set(name, None, tag)` removes the tag entry, but only if *name*
    /// is the current occupant (guards against undoing a newer install).
    pub fn set(&self, repo_name: &str, version: Option<String>, tag: &str) {
        let mut inner = self.lock();
        match version {
            None => {
                let is_current = inner
                    .entries
                    .iter()
                    .any(|(t, n, _)| t == tag && n == repo_name);
                if is_current {
                    inner.entries.retain(|(t, _, _)| t != tag);
                    inner.by_name.remove(repo_name);
                    inner.ownership_cache = None;
                }
            }
            Some(version) => {
                let old_name = inner
                    .entries
                    .iter()
                    .find(|(t, _, _)| t == tag)
                    .map(|(_, n, _)| n.clone());
                if let Some(old) = &old_name {
                    if old != repo_name {
                        inner.by_name.remove(old);
                    }
                }
                if let Some(slot) = inner.entries.iter_mut().find(|(t, _, _)| t == tag) {
                    slot.1 = repo_name.to_string();
                    slot.2 = version.clone();
                } else {
                    inner
                        .entries
                        .push((tag.to_string(), repo_name.to_string(), version.clone()));
                }
                inner
                    .by_name
                    .insert(repo_name.to_string(), (tag.to_string(), version));
                inner.ownership_cache = None;
            }
        }
    }

    /// Names of installed mods (in `.bmod` order).
    pub fn mod_list(&self) -> Vec<String> {
        self.lock()
            .entries
            .iter()
            .map(|(_, n, _)| n.clone())
            .collect()
    }

    /// Thread-safe snapshot: list of (tag, name, version).
    pub fn snapshot(&self) -> Vec<(String, String, String)> {
        self.lock().entries.clone()
    }

    /// (name, version) currently occupying *tag*, or None.
    pub fn get_by_tag(&self, tag: &str) -> Option<(String, String)> {
        self.lock()
            .entries
            .iter()
            .find(|(t, _, _)| t == tag)
            .map(|(_, n, v)| (n.clone(), v.clone()))
    }

    /// Tag under which *repo_name* is installed, or None.
    pub fn tag_of(&self, repo_name: &str) -> Option<String> {
        self.lock().by_name.get(repo_name).map(|(t, _)| t.clone())
    }

    pub fn contains(&self, repo_name: &str) -> bool {
        self.lock().by_name.contains_key(repo_name)
    }

    pub fn save(&self) -> Result<()> {
        let text = {
            let inner = self.lock();
            inner
                .entries
                .iter()
                .map(|(tag, name, version)| format!("{tag};{name}|{version}\n"))
                .collect::<String>()
        };
        atomic_write_text(&self.bmod_path, &text)
    }

    // -- priority by manifest size -------------------------------------

    /// Number of files in the mod's manifest (0 if none/not installed).
    pub fn file_count(&self, repo_name: &str) -> usize {
        self.lock()
            .manifests
            .get(repo_name)
            .map(|v| v.len())
            .unwrap_or(0)
    }

    /// Priority key for *repo_name*: larger = higher priority (wins
    /// file conflicts). `(-file_count, name)`; *file_count* defaults
    /// to the installed manifest size, callers may pass a predicted
    /// count for not-yet-installed mods.
    pub fn priority_of(&self, repo_name: &str, file_count: Option<usize>) -> Priority {
        let count = file_count.unwrap_or_else(|| self.file_count(repo_name));
        (-(count as i64), repo_name.to_string())
    }

    /// *repo_names* sorted by ascending priority (lowest first):
    /// apply in this order and higher-priority (smaller) mods land
    /// last, overwriting shared files.
    pub fn priority_order(
        &self,
        repo_names: &[String],
        file_counts: &HashMap<String, usize>,
    ) -> Vec<String> {
        let mut out = repo_names.to_vec();
        out.sort_by_key(|r| self.priority_of(r, file_counts.get(r).copied()));
        out
    }

    // -- manifests ------------------------------------------------------

    pub fn has_manifest(&self, repo_name: &str) -> bool {
        self.lock()
            .manifests
            .get(repo_name)
            .map(|v| !v.is_empty())
            .unwrap_or(false)
    }

    /// Record the files a mod actually installed (flat path list).
    pub fn save_manifest(&self, repo_name: &str, files: &[String]) -> Result<()> {
        let normalized: Vec<String> = files
            .iter()
            .filter(|f| !f.is_empty())
            .map(|f| self.relativize(f))
            .collect();
        let normalized = crate::config::sorted_dedup(normalized);
        let text = {
            let mut inner = self.lock();
            inner.manifests.insert(repo_name.to_string(), normalized);
            inner.ownership_cache = None;
            manifests_text(&inner.manifests)
        };
        atomic_write_text(&self.manifest_path, &text)
    }

    /// Flat list of the mod's files. Empty if no manifest yet.
    pub fn load_manifest(&self, repo_name: &str) -> Vec<String> {
        self.lock()
            .manifests
            .get(repo_name)
            .cloned()
            .unwrap_or_default()
    }

    /// Nested tree of the mod's files (handy for folder checkboxes).
    pub fn load_manifest_tree(&self, repo_name: &str) -> Tree {
        paths_to_tree(&self.load_manifest(repo_name))
    }

    /// Remove the mod's manifest AND its `.bmod` entry, persist both.
    pub fn delete_manifest(&self, repo_name: &str) -> Result<()> {
        let (manifest_text, bmod_text) = {
            let mut inner = self.lock();
            let mut manifest_text = None;
            if inner.manifests.remove(repo_name).is_some() {
                manifest_text = Some(manifests_text(&inner.manifests));
            }
            let mut bmod_text = None;
            if let Some((tag, _)) = inner.by_name.remove(repo_name) {
                let before = inner.entries.len();
                inner
                    .entries
                    .retain(|(t, n, _)| !(t == &tag && n == repo_name));
                if inner.entries.len() != before {
                    bmod_text = Some(
                        inner
                            .entries
                            .iter()
                            .map(|(tag, name, version)| format!("{tag};{name}|{version}\n"))
                            .collect::<String>(),
                    );
                }
            }
            inner.ownership_cache = None;
            (manifest_text, bmod_text)
        };
        if let Some(text) = manifest_text {
            atomic_write_text(&self.manifest_path, &text)?;
        }
        if let Some(text) = bmod_text {
            atomic_write_text(&self.bmod_path, &text)?;
        }
        Ok(())
    }

    // -- ownership ------------------------------------------------------

    /// path -> (repo_name, priority) for all active mods. On conflict
    /// the mod with fewer files (larger priority key) wins. Cached;
    /// invalidated on any mutation.
    pub fn build_ownership(&self) -> HashMap<String, (String, Priority)> {
        let mut inner = self.lock();
        if let Some(cache) = &inner.ownership_cache {
            return cache.clone();
        }
        let mut owners: HashMap<String, (String, Priority)> = HashMap::new();
        for (_, repo_name, _) in inner.entries.clone() {
            let Some(files) = inner.manifests.get(&repo_name) else {
                continue;
            };
            if files.is_empty() {
                continue;
            }
            let priority: Priority = (-(files.len() as i64), repo_name.clone());
            for path in files {
                match owners.get(path) {
                    Some((_, cur)) if *cur >= priority => {}
                    _ => {
                        owners.insert(path.clone(), (repo_name.clone(), priority.clone()));
                    }
                }
            }
        }
        inner.ownership_cache = Some(owners.clone());
        owners
    }

    pub fn owner_of(&self, path: &str) -> Option<(String, Priority)> {
        let norm = self.relativize(path);
        self.build_ownership().get(&norm).cloned()
    }

    /// Normalize a manifest path for storage/comparison: forward
    /// slashes, lexical normalization, and absolute paths under the
    /// project root rewritten to the relative form the rest of the
    /// launcher uses (`../baseq3/...`, `baseq3/...`). The old Python
    /// extractor stored absolute paths for archive-installed files;
    /// relativizing on load/save keeps those manifests comparable
    /// instead of silently never matching.
    fn relativize(&self, path: &str) -> String {
        let norm = normalize_path_str(path);
        if !norm.starts_with('/') {
            return norm;
        }
        let abs = Path::new(&norm);
        let engines = crate::config::absolute_normalized(&self.engines_dir);
        if let Ok(rel) = abs.strip_prefix(&engines) {
            let rel = rel.to_string_lossy().replace('\\', "/");
            return if rel.is_empty() { ".".to_string() } else { rel };
        }
        if let Some(root) = engines.parent() {
            if let Ok(rel) = abs.strip_prefix(root) {
                let rel = rel.to_string_lossy().replace('\\', "/");
                return format!("../{rel}");
            }
        }
        norm
    }

    pub fn mod_tree_dir(&self) -> &Path {
        &self.mod_tree_dir
    }

    pub fn engines_dir(&self) -> &Path {
        &self.engines_dir
    }
}

fn manifests_text(manifests: &HashMap<String, Vec<String>>) -> String {
    let mut tree = Tree::default();
    for (repo_name, paths) in manifests {
        if !paths.is_empty() {
            tree.0.insert(repo_name.clone(), paths_to_tree(paths));
        }
    }
    let mut lines = Vec::new();
    tree_to_lines(&tree, 0, &mut lines);
    lines.join("\n")
}

fn load_all_manifests(manifest_path: &Path, engines_dir: &Path) -> HashMap<String, Vec<String>> {
    let Ok(text) = std::fs::read_to_string(manifest_path) else {
        return HashMap::new();
    };
    let tree = text_to_tree(&text);
    // Relativize absolute legacy paths the same way save_manifest does.
    let probe = Bmod {
        inner: Mutex::new(Inner {
            entries: Vec::new(),
            by_name: HashMap::new(),
            manifests: HashMap::new(),
            ownership_cache: None,
        }),
        bmod_path: PathBuf::new(),
        manifest_path: manifest_path.to_path_buf(),
        mod_tree_dir: engines_dir.join("mod_tree"),
        engines_dir: engines_dir.to_path_buf(),
    };
    tree.0
        .into_iter()
        .map(|(repo, subtree)| {
            let paths: HashSet<String> = tree_to_paths(&subtree)
                .into_iter()
                .map(|p| probe.relativize(&p))
                .collect();
            let mut paths: Vec<String> = paths.into_iter().collect();
            paths.sort();
            (repo, paths)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tree_roundtrip() {
        let paths = vec![
            "baseq3/mods/osp/a.pk3".to_string(),
            "baseq3/mods/osp/b.pk3".to_string(),
            "baseq3/pak0.pk3".to_string(),
        ];
        let text = tree_text(&paths);
        assert_eq!(
            text,
            "baseq3\n\tmods\n\t\tosp\n\t\t\ta.pk3\n\t\t\tb.pk3\n\tpak0.pk3"
        );
        let tree = text_to_tree(&text);
        let mut back = tree_to_paths(&tree);
        back.sort();
        assert_eq!(back, paths);
    }

    #[test]
    fn normalize_paths() {
        assert_eq!(
            normalize_path_str("../baseq3/mods/osp/"),
            "../baseq3/mods/osp"
        );
        assert_eq!(normalize_path_str("a/./b/../c"), "a/c");
        assert_eq!(normalize_path_str("a\\b\\c"), "a/b/c");
        assert_eq!(normalize_path_str("/a/b/../c"), "/a/c");
        assert_eq!(normalize_path_str("../../x"), "../../x");
    }
}
