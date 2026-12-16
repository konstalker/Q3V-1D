//! Downloading/installing files described by `.dconf` configs.
//!
//! Port of `download_tools.py`. `.dconf` format (unchanged)::
//!
//! ```text
//! f;<name>;<url>;<dest_dir>
//! a;<archive_name>;<url>;<src_in_zip>;<dest_dir>;<src2>;<dest2>;...
//! ```
//!
//! Behaviour preserved from the rewritten Python version:
//! * every URL goes through [`DownloadCache`] (shared URL = one GET);
//! * `.dconf` entries install in parallel (bounded pool of 4);
//! * archives are extracted member-by-member, streaming only wanted
//!   members straight to their destinations, each via temp + atomic
//!   rename; zip-slip members (`../` escaping the destination) are
//!   rejected;
//! * `wanted_paths` filtering happens before any network traffic;
//! * directory pairs use `cp -r` semantics: `(src_dir, dest_dir)`
//!   installs to `dest_dir/<basename(src_dir)>/...`.

use crate::config::{
    check_cancel, emit_log, normalize_path_buf, normalize_path_str, run_parallel, CancelToken,
    Config, LogCb, ProgressCb,
};
use crate::download_cache::{BytesProgress, DownloadCache};
use crate::error::{Error, Result};
use std::collections::{HashMap, HashSet};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub const DEFAULT_WORKERS: usize = 4;
const COPY_BUFFER: usize = 256 * 1024;

#[derive(Debug, Clone)]
pub struct FileEntry {
    pub name: String,
    pub url: String,
    pub dest_dir: String,
}

impl FileEntry {
    pub fn dest_path(&self) -> String {
        normalize_path_str(&format!("{}/{}", self.dest_dir, self.name))
    }
}

#[derive(Debug, Clone)]
pub struct ArchiveEntry {
    pub name: String,
    pub url: String,
    /// (src_in_zip, dest_dir) pairs.
    pub pairs: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
pub enum Entry {
    File(FileEntry),
    Archive(ArchiveEntry),
}

impl Entry {
    pub fn url(&self) -> &str {
        match self {
            Entry::File(e) => &e.url,
            Entry::Archive(e) => &e.url,
        }
    }
    pub fn name(&self) -> &str {
        match self {
            Entry::File(e) => &e.name,
            Entry::Archive(e) => &e.name,
        }
    }
}

/// Parse `.dconf` content into entries.
pub fn parse_dconf_text(text: &str) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for line in text.split('\n') {
        if !line.contains(';') {
            continue;
        }
        let arr: Vec<&str> = line.split(';').collect();
        match arr[0] {
            "f" => {
                if arr.len() < 4 {
                    return Err(Error::other(format!(
                        "malformed 'f' line in .dconf: {line}"
                    )));
                }
                entries.push(Entry::File(FileEntry {
                    name: arr[1].to_string(),
                    url: arr[2].to_string(),
                    dest_dir: arr[3].to_string(),
                }));
            }
            "a" => {
                if arr.len() < 3 {
                    return Err(Error::other(format!(
                        "malformed 'a' line in .dconf: {line}"
                    )));
                }
                let mut pairs = Vec::new();
                let mut i = 3;
                while i + 1 < arr.len() {
                    pairs.push((arr[i].to_string(), arr[i + 1].to_string()));
                    i += 2;
                }
                entries.push(Entry::Archive(ArchiveEntry {
                    name: arr[1].to_string(),
                    url: arr[2].to_string(),
                    pairs,
                }));
            }
            kind => {
                return Err(Error::other(format!(
                    "Incorrect datatype: {kind} in {}",
                    arr.get(1).copied().unwrap_or("?")
                )));
            }
        }
    }
    Ok(entries)
}

pub fn parse_dconf(conf_file: &Path) -> Result<Vec<Entry>> {
    let text = std::fs::read_to_string(conf_file)?;
    parse_dconf_text(&text)
}

/// Destination path for a (src, dest_dir) archive pair (file or dir).
pub fn pair_dest(src: &str, dest_dir: &str) -> String {
    let base = src.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    normalize_path_str(&format!("{dest_dir}/{base}"))
}

/// True if any wanted path is at/under this pair's destination.
pub fn pair_needed(src: &str, dest_dir: &str, wanted_paths: Option<&HashSet<String>>) -> bool {
    let Some(wanted) = wanted_paths else {
        return true;
    };
    let dest = pair_dest(src, dest_dir);
    wanted.iter().any(|w| {
        let w = normalize_path_str(w);
        w == dest || w.starts_with(&format!("{dest}/"))
    })
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_path_in(dir: &Path) -> PathBuf {
    let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    dir.join(format!(
        ".q3v-{}.{}-{}.tmp",
        std::process::id(),
        n,
        random_suffix()
    ))
}

fn random_suffix() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

/// Copy *src* to *dest* atomically (temp in dest dir + fsync + rename).
pub fn copy_atomic(src_path: &Path, dest_path: &Path) -> Result<PathBuf> {
    let dest_dir = dest_path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dest_dir)?;
    let tmp = temp_path_in(dest_dir);
    let result = (|| -> Result<()> {
        let inp = std::fs::File::open(src_path)?;
        let mut reader = BufReader::with_capacity(COPY_BUFFER, inp);
        let out = std::fs::File::create(&tmp)?;
        let mut writer = BufWriter::with_capacity(COPY_BUFFER, out);
        std::io::copy(&mut reader, &mut writer)?;
        writer.flush()?;
        let _ = writer.get_ref().sync_all();
        drop(writer);
        std::fs::rename(&tmp, dest_path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result?;
    Ok(dest_path.to_path_buf())
}

/// Ensure *url* is cached, then atomically copy it to *dest_path*
/// (relative dest paths are resolved against the engines dir).
pub fn fetch_to(
    cache: &DownloadCache,
    config: &Config,
    url: &str,
    dest_path: &Path,
    skip: bool,
    progress: Option<&BytesProgress>,
    cancel: &CancelToken,
) -> Result<PathBuf> {
    let asset = cache.ensure_asset(&config.furl(url), progress, cancel, 10, 3, !skip)?;
    let dest = resolve_engines_path(config, dest_path);
    copy_atomic(&asset, &dest)
}

/// Resolve a possibly-relative launcher path against the engines dir.
pub fn resolve_engines_path(config: &Config, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        normalize_path_buf(&config.engines_dir.join(path))
    }
}

/// Join *rel_path* under *dest_root*, rejecting escapes (zip-slip).
fn safe_dest(dest_root: &Path, rel_path: &str) -> Result<PathBuf> {
    let root = normalize_path_buf(dest_root);
    let dest = normalize_path_buf(&root.join(rel_path));
    let root_str = root.to_string_lossy().replace('\\', "/");
    let dest_str = dest.to_string_lossy().replace('\\', "/");
    if dest_str != root_str && !dest_str.starts_with(&format!("{root_str}/")) {
        return Err(Error::Download(format!(
            "unsafe path in archive: {rel_path:?}"
        )));
    }
    Ok(dest)
}

/// Extract *pairs* [(src, dest_dir)] from the zip at *asset_path*.
/// Returns installed destination paths (normalized, relative to the
/// engines dir — the same form file entries produce, so manifest
/// comparisons work across both kinds). Only members covered by
/// *pairs* (and *wanted_paths*, if given) are read at all.
pub fn extract_archive(
    config: &Config,
    asset_path: &Path,
    pairs: &[(String, String)],
    wanted_paths: Option<&HashSet<String>>,
    cancel: &CancelToken,
) -> Result<Vec<String>> {
    let file = std::fs::File::open(asset_path)?;
    let mut zf = zip::ZipArchive::new(file)?;
    let names: Vec<String> = (0..zf.len())
        .map(|i| zf.by_index_raw(i).unwrap().name().to_string())
        .collect();
    let wanted_norm: Option<HashSet<String>> =
        wanted_paths.map(|w| w.iter().map(|p| normalize_path_str(p)).collect());

    let mut installed = Vec::new();
    for (src, dest_dir) in pairs {
        check_cancel(cancel)?;
        if !pair_needed(src, dest_dir, wanted_norm.as_ref()) {
            continue;
        }
        let src_norm = src.replace('\\', "/").trim_matches('/').to_string();
        let base = src_norm.rsplit('/').next().unwrap_or("").to_string();
        let members: Vec<&String> = names
            .iter()
            .filter(|m| **m == src_norm || m.starts_with(&format!("{src_norm}/")))
            .collect();
        if members.is_empty() {
            return Err(Error::other(format!(
                "{src} not found in archive {}",
                asset_path.display()
            )));
        }
        let is_dir = !names.iter().any(|n| n == &src_norm);
        for member in members {
            if member.ends_with('/') {
                continue;
            }
            let (rel, dest_root_str) = if is_dir {
                let rel = member[src_norm.len() + 1..].to_string();
                (rel, format!("{dest_dir}/{base}"))
            } else {
                (base.clone(), dest_dir.clone())
            };
            let dest_root = resolve_engines_path(config, Path::new(&dest_root_str));
            let dest_path = safe_dest(&dest_root, &rel)?;
            // Manifest form: relative to the engines dir (`../baseq3/...`
            // for files in the project root), forward slashes — the same
            // form file entries produce, so wanted-path filtering and
            // manifest comparisons work across both kinds.
            let dest_norm = manifest_form(config, &dest_path);
            if let Some(wanted) = &wanted_norm {
                if !wanted.contains(&dest_norm) {
                    continue;
                }
            }

            if let Some(parent) = dest_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let tmp = temp_path_in(dest_path.parent().unwrap_or(Path::new(".")));
            let result = (|| -> Result<()> {
                let mut inp = zf.by_name(member)?;
                let out = std::fs::File::create(&tmp)?;
                let mut writer = BufWriter::with_capacity(COPY_BUFFER, out);
                let mut buf = vec![0u8; COPY_BUFFER];
                loop {
                    check_cancel(cancel)?;
                    let n = inp.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    writer.write_all(&buf[..n])?;
                }
                writer.flush()?;
                let _ = writer.get_ref().sync_all();
                drop(writer);
                std::fs::rename(&tmp, &dest_path)?;
                Ok(())
            })();
            if let Err(e) = result {
                let _ = std::fs::remove_file(&tmp);
                return Err(e);
            }
            installed.push(dest_norm);
        }
    }
    Ok(installed)
}

/// Absolute installed path -> manifest form (relative to engines dir).
pub fn manifest_form(config: &Config, abs_path: &Path) -> String {
    if let Ok(rel) = abs_path.strip_prefix(&config.engines_dir) {
        let s = rel.to_string_lossy().replace('\\', "/");
        return if s.is_empty() { ".".to_string() } else { s };
    }
    let root = config.project_root();
    if let Ok(rel) = abs_path.strip_prefix(&root) {
        return format!("../{}", rel.to_string_lossy().replace('\\', "/"));
    }
    normalize_path_str(&abs_path.to_string_lossy().replace('\\', "/"))
}

/// How many files *pairs* would install from the zip at *asset_path*
/// (non-directory members matching each src). Used to predict a
/// mod's manifest size (hence its priority) before installing it.
pub fn count_archive_files(asset_path: &Path, pairs: &[(String, String)]) -> Result<usize> {
    let file = std::fs::File::open(asset_path)?;
    let zf = zip::ZipArchive::new(file)?;
    let names: Vec<String> = zf
        .file_names()
        .filter(|n| !n.ends_with('/'))
        .map(|s| s.to_string())
        .collect();
    let mut total = 0;
    for (src, _) in pairs {
        let src_norm = src.replace('\\', "/").trim_matches('/').to_string();
        total += names
            .iter()
            .filter(|m| **m == src_norm || m.starts_with(&format!("{src_norm}/")))
            .count();
    }
    Ok(total)
}

/// Combine per-entry byte progress into one overall fraction.
/// `callback_for(i)` returns a `(downloaded, total)` callback for
/// entry *i*; `entry_done(i)` marks it complete. The outer callback
/// receives `(completed + sum(in-flight fractions)) / total` — a
/// single monotonic scale, so a progress bar fed from it never jumps
/// backwards when parallel downloads interleave. State is shared via
/// `Arc` because byte callbacks must be `'static`.
#[derive(Default)]
struct AggState {
    fractions: HashMap<usize, f64>,
    completed: HashSet<usize>,
}

pub struct SharedAggregator {
    state: Arc<Mutex<AggState>>,
    total: usize,
    cb: Option<ProgressCb>,
}

impl SharedAggregator {
    pub fn new(total_entries: usize, cb: Option<ProgressCb>) -> Arc<SharedAggregator> {
        Arc::new(SharedAggregator {
            state: Arc::new(Mutex::new(AggState::default())),
            total: total_entries.max(1),
            cb,
        })
    }

    pub fn callback_for(self: &Arc<Self>, idx: usize) -> BytesProgress {
        let shared = self.clone();
        Arc::new(move |downloaded: u64, total: Option<u64>| {
            let Some(total) = total.filter(|t| *t > 0) else {
                return;
            };
            let frac = (downloaded as f64 / total as f64).clamp(0.0, 1.0);
            let mut state = shared.state.lock().unwrap();
            state.fractions.insert(idx, frac);
            shared.emit_locked(&state);
        })
    }

    pub fn entry_done(self: &Arc<Self>, idx: usize) {
        let mut state = self.state.lock().unwrap();
        state.fractions.remove(&idx);
        state.completed.insert(idx);
        self.emit_locked(&state);
    }

    fn emit_locked(&self, state: &AggState) {
        if let Some(cb) = &self.cb {
            let current = state.completed.len() as f64 + state.fractions.values().sum::<f64>();
            cb(current / self.total as f64);
        }
    }
}

fn install_file_entry(
    cache: &DownloadCache,
    config: &Config,
    entry: &FileEntry,
    skip: bool,
    progress: Option<&BytesProgress>,
    cancel: &CancelToken,
) -> Result<Vec<String>> {
    let asset = cache.ensure_asset(&config.furl(&entry.url), progress, cancel, 10, 3, !skip)?;
    let dest_rel = entry.dest_path();
    let dest = resolve_engines_path(config, Path::new(&dest_rel));
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    copy_atomic(&asset, &dest)?;
    Ok(vec![dest_rel])
}

fn install_archive_entry(
    cache: &DownloadCache,
    config: &Config,
    entry: &ArchiveEntry,
    skip: bool,
    wanted_paths: Option<&HashSet<String>>,
    progress: Option<&BytesProgress>,
    cancel: &CancelToken,
) -> Result<Vec<String>> {
    let pairs: Vec<(String, String)> = entry
        .pairs
        .iter()
        .filter(|(s, d)| pair_needed(s, d, wanted_paths))
        .cloned()
        .collect();
    if pairs.is_empty() {
        return Ok(Vec::new());
    }
    let asset = cache.ensure_asset(&config.furl(&entry.url), progress, cancel, 10, 3, !skip)?;
    extract_archive(config, &asset, &pairs, wanted_paths, cancel)
}

/// Install everything in *conf_file* (`.dconf`), in parallel.
///
/// `wanted_paths`: if given (normalized destination paths), only
/// entries producing at least one of those paths are processed —
/// the rest cost no network and no disk work. Returns the flat list
/// of installed destination paths, in `.dconf` order.
///
/// Raises on failure (after attempting all entries). `skip=true`
/// reuses the download cache aggressively; `skip=false` revalidates
/// with HEAD (still only re-downloading what actually changed).
#[allow(clippy::too_many_arguments)]
pub fn download(
    cache: &DownloadCache,
    config: &Config,
    conf_file: &Path,
    skip: bool,
    wanted_paths: Option<&HashSet<String>>,
    progress: Option<&ProgressCb>,
    cancel: &CancelToken,
    log: Option<&LogCb>,
) -> Result<Vec<String>> {
    let entries = parse_dconf(conf_file)?;
    let wanted_norm: Option<HashSet<String>> =
        wanted_paths.map(|w| w.iter().map(|p| normalize_path_str(p)).collect());

    // Pre-filter by wanted_paths (no network for skipped entries).
    let mut plan: Vec<Entry> = Vec::new();
    for entry in entries {
        match &entry {
            Entry::File(e) => {
                if let Some(w) = &wanted_norm {
                    if !w.contains(&e.dest_path()) {
                        continue;
                    }
                }
                plan.push(entry);
            }
            Entry::Archive(e) => {
                if !e
                    .pairs
                    .iter()
                    .any(|(s, d)| pair_needed(s, d, wanted_norm.as_ref()))
                {
                    emit_log(
                        log,
                        &format!(
                            "[skip] {}: no files needed, skipping archive download",
                            e.name
                        ),
                    );
                    continue;
                }
                plan.push(entry);
            }
        }
    }
    if plan.is_empty() {
        return Ok(Vec::new());
    }

    let aggregator = progress.map(|cb| SharedAggregator::new(plan.len(), Some(cb.clone())));
    let plan = Arc::new(plan);

    let work = |idx: usize| -> Result<Vec<String>> {
        check_cancel(cancel)?;
        let entry = &plan[idx];
        let entry_cb = aggregator.as_ref().map(|a| a.callback_for(idx));
        let installed = match entry {
            Entry::File(e) => {
                install_file_entry(cache, config, e, skip, entry_cb.as_ref(), cancel)?
            }
            Entry::Archive(e) => install_archive_entry(
                cache,
                config,
                e,
                skip,
                wanted_norm.as_ref(),
                entry_cb.as_ref(),
                cancel,
            )?,
        };
        if let Some(a) = &aggregator {
            a.entry_done(idx);
        }
        Ok(installed)
    };

    let results = run_parallel(plan.len(), DEFAULT_WORKERS, work).map_err(|e| {
        emit_log(
            log,
            &format!("[error] download of {} failed: {e}", conf_file.display()),
        );
        e
    })?;

    let mut installed_all = Vec::new();
    for part in results {
        installed_all.extend(part);
    }
    Ok(installed_all)
}

/// Compat shim (old signature/contract): download *file_url* to
/// `file_path/file_name` via the cache. Returns the destination
/// path, or `None` on failure (the old implementation's contract).
pub fn downloader(
    cache: &DownloadCache,
    config: &Config,
    file_url: &str,
    file_path: &Path,
    file_name: &str,
    skip: bool,
    progress: Option<&BytesProgress>,
    cancel: &CancelToken,
) -> Option<PathBuf> {
    let dest = file_path.join(file_name);
    println!("[info] Downloading {file_name}");
    let result = cache
        .ensure_asset(&config.furl(file_url), progress, cancel, 10, 3, !skip)
        .and_then(|asset| {
            let dest_abs = resolve_engines_path(config, &dest);
            copy_atomic(&asset, &dest_abs)
        });
    match result {
        Ok(p) => {
            println!("[info] Downloaded successfully");
            Some(p)
        }
        Err(e) => {
            println!("[warning] Failed to download {file_name}: {e}");
            crate::launch_game::caption();
            None
        }
    }
}

/// Compat shim over [`extract_archive`] (no shared temp dir,
/// cache-backed download).
pub fn unziper(
    cache: &DownloadCache,
    config: &Config,
    file_url: &str,
    name: &str,
    file_paths: &[(String, String)],
    skip: bool,
    wanted_paths: Option<&HashSet<String>>,
    cancel: &CancelToken,
) -> Result<Vec<String>> {
    let mut pairs: Vec<(String, String)> = file_paths.to_vec();
    if let Some(w) = wanted_paths {
        pairs.retain(|(s, d)| pair_needed(s, d, Some(w)));
        if pairs.is_empty() {
            println!("[skip] {name}: no files needed, skipping archive download");
            return Ok(Vec::new());
        }
    }
    let asset = cache.ensure_asset(&config.furl(file_url), None, cancel, 10, 3, !skip)?;
    extract_archive(config, &asset, &pairs, wanted_paths, cancel)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_dconf_variants() {
        let text = "f;pak0.pk3;https://x/pak0.pk3;../baseq3/\n\
                    a;osp.zip;https://x/osp.zip;zz-osp-pak0.pk3;../baseq3/mods/osp/;dir;../baseq3/mods/\n\
                    \nno-semicolons-here\n";
        let entries = parse_dconf_text(text).unwrap();
        assert_eq!(entries.len(), 2);
        match &entries[0] {
            Entry::File(e) => assert_eq!(e.dest_path(), "../baseq3/pak0.pk3"),
            _ => panic!("expected file entry"),
        }
        match &entries[1] {
            Entry::Archive(e) => assert_eq!(e.pairs.len(), 2),
            _ => panic!("expected archive entry"),
        }
        assert!(parse_dconf_text("x;name;url;dest").is_err());
    }

    #[test]
    fn pair_dest_and_needed() {
        assert_eq!(
            pair_dest("some/dir/", "../baseq3/mods/"),
            "../baseq3/mods/dir"
        );
        assert_eq!(pair_dest("file.pk3", "../baseq3/"), "../baseq3/file.pk3");
        let wanted: HashSet<String> = ["../baseq3/mods/dir/sub/f.txt".to_string()]
            .into_iter()
            .collect();
        assert!(pair_needed("some/dir", "../baseq3/mods", Some(&wanted)));
        assert!(!pair_needed("other", "../baseq3/mods", Some(&wanted)));
    }
}
