//! Branch configuration (`mod_tree/branch.txt`) and path resolution.
//!
//! Port of `C_INFO`/`furl` from `base_methods.py`. File format is
//! unchanged:
//!
//! ```text
//! compilation_branch
//! mod_branch
//! repo_url
//! s_data (OS tag: "linux" / "windows")
//! ```
//!
//! One deliberate improvement over the Python version: the Python code
//! assumed the process CWD is `engines/` for every relative path
//! (`./cache`, `./download_confs`, `../baseq3`, ...). Here the engines
//! directory is resolved once (CWD if it looks like `engines/`, else
//! relative to the executable) and every other path is derived from it,
//! so the binary works no matter where it is launched from. The
//! on-disk layout is identical.

use crate::error::{Error, Result};
use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Cooperative cancellation token (the `threading.Event` of the Python
/// code). Services poll it between chunks/steps.
pub type CancelToken = Arc<AtomicBool>;

pub fn new_cancel_token() -> CancelToken {
    Arc::new(AtomicBool::new(false))
}

pub fn check_cancel(cancel: &CancelToken) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        Err(Error::Cancelled)
    } else {
        Ok(())
    }
}

/// Progress callback: a fraction in `0.0..=1.0`, or `-1.0` for
/// indeterminate. (Python used `(current, total)` pairs everywhere;
/// a single fraction is the same information with less plumbing.)
pub type ProgressCb = Arc<dyn Fn(f64) + Send + Sync>;

/// Log callback. When `None`, services print to stdout — exactly one
/// channel, like the Python `_log` helper (printing *and* calling back
/// would duplicate lines in the GUI terminal).
pub type LogCb = Arc<dyn Fn(&str) + Send + Sync>;

pub fn emit_log(log: Option<&LogCb>, message: &str) {
    match log {
        Some(cb) => cb(message),
        None => println!("{message}"),
    }
}

/// Lexically normalize a path string to forward-slash form, mirroring
/// `os.path.normpath(p).replace('\\', '/')` closely enough for the
/// relative paths this launcher stores in manifests: `.` segments are
/// dropped, `..` pops the previous segment when possible and is kept
/// when it would escape a relative path.
pub fn normalize_path_str(path: &str) -> String {
    let path = path.replace('\\', "/");
    let absolute = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if matches!(parts.last(), Some(&"..")) || (parts.is_empty() && !absolute) {
                    parts.push("..");
                } else if !parts.is_empty() {
                    parts.pop();
                }
                // absolute path at root: ".." is a no-op
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    if absolute {
        format!("/{joined}")
    } else if joined.is_empty() {
        ".".to_string()
    } else {
        joined
    }
}

/// Lexically normalize a `PathBuf` (no filesystem access): resolves
/// `.`/`..` components against preceding normal components.
pub fn normalize_path_buf(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                // Pop a normal component if there is one; otherwise keep
                // the `..` (relative path) or drop it (at the root).
                let last_is_normal =
                    matches!(out.components().next_back(), Some(Component::Normal(_)));
                if last_is_normal {
                    out.pop();
                } else if !out.has_root() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

/// Make `path` absolute (against CWD) and lexically normalized.
pub fn absolute_normalized(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    normalize_path_buf(&abs)
}

#[derive(Debug, Clone)]
pub struct Config {
    pub compilation_branch: String,
    pub mod_branch: String,
    pub repo_url: String,
    /// OS tag from branch.txt line 4 (`linux` / `windows`).
    pub s_data: String,
    /// Absolute path of the `engines/` directory.
    pub engines_dir: PathBuf,
}

impl Config {
    /// Resolve the engines directory and read `mod_tree/branch.txt`.
    ///
    /// Resolution order (first dir containing `mod_tree/branch.txt`):
    /// `$Q3V_ENGINES_DIR`, `./`, `<exe_dir>/`, `<exe_dir>/../engines/`.
    pub fn load() -> Result<Config> {
        let engines_dir = resolve_engines_dir()
            .ok_or_else(|| Error::other("mod_tree/branch.txt not found (looked in ./, next to the executable and ../engines)"))?;
        Config::load_from(engines_dir)
    }

    /// Load from an explicit engines directory (tests, embedding).
    pub fn load_from(engines_dir: PathBuf) -> Result<Config> {
        let engines_dir = absolute_normalized(&engines_dir);
        let branch_file = engines_dir.join("mod_tree").join("branch.txt");
        let text = std::fs::read_to_string(&branch_file)?;
        let mut lines = text.split('\n');
        let next = |lines: &mut std::str::Split<'_, char>| lines.next().unwrap_or("").to_string();
        Ok(Config {
            compilation_branch: next(&mut lines),
            mod_branch: next(&mut lines),
            repo_url: next(&mut lines),
            s_data: next(&mut lines),
            engines_dir,
        })
    }

    /// Expand `[OS]` / `[CBRANCH]` / `[RURL]` placeholders in *url*.
    pub fn furl(&self, url: &str) -> String {
        url.replace("[OS]", &self.s_data)
            .replace("[CBRANCH]", &self.compilation_branch)
            .replace("[RURL]", &self.repo_url)
    }

    /// Project root: parent of `engines/` (where `baseq3/`, `version`
    /// and `sversion` live). The `@` placeholder in game launch args
    /// expands to this, exactly like the Python `launch()`.
    pub fn project_root(&self) -> PathBuf {
        self.engines_dir
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."))
    }

    pub fn mod_tree_dir(&self) -> PathBuf {
        self.engines_dir.join("mod_tree")
    }

    pub fn download_confs_dir(&self) -> PathBuf {
        self.engines_dir.join("download_confs")
    }

    pub fn temp_files_dir(&self) -> PathBuf {
        self.engines_dir.join("temp_files")
    }

    /// Download cache dir; `$Q3V_CACHE_DIR` overrides (tests), like the
    /// Python `download_cache._cache_dir`.
    pub fn cache_dir(&self) -> PathBuf {
        match std::env::var_os("Q3V_CACHE_DIR") {
            Some(v) if !v.is_empty() => PathBuf::from(v),
            _ => self.engines_dir.join("cache"),
        }
    }

    pub fn baseq3_dir(&self) -> PathBuf {
        self.project_root().join("baseq3")
    }

    pub fn version_file(&self) -> PathBuf {
        self.project_root().join("version")
    }

    pub fn sversion_file(&self) -> PathBuf {
        self.project_root().join("sversion")
    }
}

fn resolve_engines_dir() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(v) = std::env::var_os("Q3V_ENGINES_DIR") {
        if !v.is_empty() {
            candidates.push(PathBuf::from(v));
        }
    }
    candidates.push(PathBuf::from("."));
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.to_path_buf());
            candidates.push(dir.join("..").join("engines"));
        }
    }
    candidates
        .into_iter()
        .find(|d| d.join("mod_tree").join("branch.txt").is_file())
}

/// Run `f(0..n)` on a bounded pool of scoped threads, collecting
/// results in index order. Returns the first error encountered (all
/// items are still attempted, like the Python `ThreadPoolExecutor`
/// loops). This is the one parallelism primitive the whole service
/// layer shares — no external thread-pool crate needed.
pub fn run_parallel<T, F>(n: usize, workers: usize, f: F) -> Result<Vec<T>>
where
    T: Send,
    F: Fn(usize) -> Result<T> + Sync,
{
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use std::sync::Mutex;

    if n == 0 {
        return Ok(Vec::new());
    }
    let workers = workers.max(1).min(n);
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<T>>> = Mutex::new((0..n).map(|_| None).collect());
    let first_error: Mutex<Option<Error>> = Mutex::new(None);

    std::thread::scope(|scope| {
        for _ in 0..workers {
            let next = &next;
            let results = &results;
            let first_error = &first_error;
            let f = &f;
            scope.spawn(move || loop {
                let idx = next.fetch_add(1, AtomicOrdering::Relaxed);
                if idx >= n {
                    break;
                }
                match f(idx) {
                    Ok(v) => {
                        results.lock().unwrap()[idx] = Some(v);
                    }
                    Err(e) => {
                        let mut slot = first_error.lock().unwrap();
                        if slot.is_none() {
                            *slot = Some(e);
                        }
                    }
                }
            });
        }
    });

    if let Some(e) = first_error.into_inner().unwrap() {
        return Err(e);
    }
    let mut results = results.into_inner().unwrap();
    Ok(results
        .drain(..)
        .map(|o| o.expect("result filled on success"))
        .collect())
}

/// Sorted-set helper for manifest path lists.
pub fn sorted_dedup(paths: impl IntoIterator<Item = String>) -> Vec<String> {
    let set: BTreeSet<String> = paths.into_iter().collect();
    set.into_iter().collect()
}
