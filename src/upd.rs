//! Mod update/install/remove service layer (GUI-free, thread-safe).
//!
//! Port of `upd_tools.py`. What it does, unchanged from the Python
//! rewrite:
//!
//! * **Modlist fetched once per session** — parsed `index.json` is
//!   cached in memory (single-flight under a lock); on disk it is
//!   HEAD-revalidated through the download cache across launches.
//!   A mirror copy is kept in `temp_files/modlist.json`.
//! * **Versions fetched once per URL per session** — URL versions go
//!   through `DownloadCache::fetch_text` (single-flight + TTL), git
//!   hashes are cached per repo. No shared temp file, no pre-flight.
//! * **Parallel update checks** (pool of 6).
//! * **Prefetch-then-apply autoupdate** — all assets for all pending
//!   updates download in parallel first (deduplicated by the cache),
//!   then mods apply locally in manifest-size priority order
//!   (biggest first, smallest last).
//! * **Working priority reconciliation** — after installing a mod,
//!   overlapping files of higher-priority mods are restored from
//!   cache.
//! * **Ownership-based removal** — files owned by a higher-priority
//!   mod are never touched; files owned by the removed mod go to the
//!   next provider below (restored from cache) or are deleted.
//! * Errors are returned, not swallowed; state (manifest + version)
//!   is persisted only after files actually landed on disk.
//!
//! The `scripts` mod is the launcher itself: `update`/`autoupdate`
//! report `restart = true` instead of relaunching+quitting in-place
//! (the Python version called `QApplication.quit()` from the service
//! layer). The caller (GUI/CLI) spawns the new binary with `upd`
//! and exits — same observable behaviour, no Qt coupling.

use crate::bmod::Bmod;
use crate::config::{
    absolute_normalized, check_cancel, emit_log, normalize_path_str, run_parallel, CancelToken,
    Config, LogCb, ProgressCb,
};
use crate::download_cache::DownloadCache;
use crate::download_tools as dt;
use crate::error::{Error, Result};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const CHECK_WORKERS: usize = 6;
pub const PREFETCH_WORKERS: usize = 4;

/// Parsed `index.json`: name -> {description, tag, link, version_type, version}.
pub type Modlist = serde_json::Map<String, serde_json::Value>;

#[derive(Debug, Clone, Default)]
pub struct AutoupdateOutcome {
    pub updated: Vec<String>,
    /// The `scripts` mod was updated: caller must relaunch + exit.
    pub restart: bool,
}

pub struct Services {
    config: Arc<Config>,
    cache: Arc<DownloadCache>,
    bmod: Arc<Bmod>,
    /// None = not fetched yet; Some(None) = fetch failed (cached).
    modlist_cache: Mutex<Option<Option<Modlist>>>,
    git_hash_cache: Mutex<HashMap<String, String>>,
    api_agent: ureq::Agent,
}

fn entry_str(entry: &serde_json::Value, key: &str) -> Option<String> {
    match entry.get(key) {
        Some(serde_json::Value::String(s)) => Some(s.clone()),
        Some(serde_json::Value::Number(n)) => Some(n.to_string()),
        Some(serde_json::Value::Bool(b)) => Some(b.to_string()),
        _ => None,
    }
}

fn scaled_progress(progress: Option<&ProgressCb>, offset: f64, span: f64) -> Option<ProgressCb> {
    let progress = progress?;
    let progress = progress.clone();
    Some(Arc::new(move |frac: f64| {
        let frac = if frac < 0.0 {
            0.0
        } else {
            frac.clamp(0.0, 1.0)
        };
        progress(offset + span * frac);
    }))
}

impl Services {
    pub fn new(config: Arc<Config>) -> Result<Services> {
        let cache = Arc::new(DownloadCache::new(config.cache_dir())?);
        let bmod = Arc::new(Bmod::load(&config)?);
        Ok(Services::with_parts(config, cache, bmod))
    }

    /// Constructor with explicit parts (tests).
    pub fn with_parts(config: Arc<Config>, cache: Arc<DownloadCache>, bmod: Arc<Bmod>) -> Services {
        Services {
            config,
            cache,
            bmod,
            modlist_cache: Mutex::new(None),
            git_hash_cache: Mutex::new(HashMap::new()),
            api_agent: ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(10))
                .timeout_read(Duration::from_secs(10))
                .build(),
        }
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn cache(&self) -> &DownloadCache {
        &self.cache
    }

    pub fn bmod(&self) -> &Bmod {
        &self.bmod
    }

    // -- modlist ---------------------------------------------------------

    pub fn invalidate_modlist(&self) {
        *self.modlist_cache.lock().unwrap() = None;
    }

    /// In-memory modlist without any network access (None if not fetched).
    pub fn get_modlist_cached(&self) -> Option<Modlist> {
        self.modlist_cache
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|o| o.clone())
    }

    /// Return the modlist, or None if it cannot be loaded. First call
    /// in a session fetches `[RURL]index.json` through the download
    /// cache (HEAD-revalidated); later calls are pure memory hits.
    pub fn get_modlist(&self, force_refresh: bool) -> Option<Modlist> {
        let mut slot = self.modlist_cache.lock().unwrap();
        if !force_refresh {
            if let Some(cached) = slot.as_ref() {
                return cached.clone();
            }
        }
        let cancel = crate::config::new_cancel_token();
        let fetched = (|| -> Result<Modlist> {
            let asset = self.cache.ensure_asset(
                &self.config.furl("[RURL]index.json"),
                None,
                &cancel,
                15,
                3,
                force_refresh,
            )?;
            let text = std::fs::read_to_string(&asset)?;
            let value: serde_json::Value = serde_json::from_str(&text)?;
            match value {
                serde_json::Value::Object(map) => Ok(map),
                _ => Err(Error::Modlist("index.json is not a JSON object".into())),
            }
        })();
        match fetched {
            Ok(modlist) => {
                // Mirror for tools that read temp_files/modlist.json.
                let mirror = self.config.temp_files_dir().join("modlist.json");
                if let Some(parent) = mirror.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let asset = self.cache.asset_path(&self.config.furl("[RURL]index.json"));
                let _ = std::fs::copy(&asset, &mirror);
                *slot = Some(Some(modlist.clone()));
                Some(modlist)
            }
            Err(e) => {
                eprintln!("[error] failed to load modlist: {e}");
                *slot = Some(None);
                None
            }
        }
    }

    fn require_modlist(&self, modlist: Option<Modlist>) -> Result<Modlist> {
        let modlist = match modlist {
            Some(m) => Some(m),
            None => self.get_modlist(false),
        };
        modlist.ok_or_else(|| Error::Modlist("modlist (index.json) could not be loaded".into()))
    }

    // -- versions ----------------------------------------------------------

    /// SHA of the latest release commit for a GitHub repo (cached).
    pub fn get_git_hash(&self, repo: &str, log: Option<&LogCb>) -> Option<String> {
        {
            let cache = self.git_hash_cache.lock().unwrap();
            if let Some(sha) = cache.get(repo) {
                return Some(sha.clone());
            }
        }
        let get_json = |url: &str| -> Option<serde_json::Value> {
            let resp = self
                .api_agent
                .get(url)
                .set("Accept", "application/vnd.github+json")
                .set("User-Agent", "upd_tools")
                .call()
                .ok()?;
            if resp.status() != 200 {
                return None;
            }
            serde_json::from_reader(resp.into_reader()).ok()
        };

        let release_url = format!("https://api.github.com/repos/{repo}/releases/latest");
        let Some(release) = get_json(&release_url) else {
            emit_log(log, &format!("[error] failed to get git hash for {repo}"));
            return None;
        };
        let Some(tag) = release.get("tag_name").and_then(|v| v.as_str()) else {
            emit_log(
                log,
                &format!("[warning] no tag_name found for latest release of {repo}"),
            );
            return None;
        };
        let commit_url = format!("https://api.github.com/repos/{repo}/commits/{tag}");
        let Some(commit) = get_json(&commit_url) else {
            emit_log(log, &format!("[error] failed to get git hash for {repo}"));
            return None;
        };
        let sha = commit
            .get("sha")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        if let Some(sha) = &sha {
            self.git_hash_cache
                .lock()
                .unwrap()
                .insert(repo.to_string(), sha.clone());
        }
        sha
    }

    /// Current remote version string for *repo_name*. Falls back to
    /// the installed version on any fetch failure (the mod then
    /// simply looks up-to-date, exactly like the old code).
    pub fn get_version(
        &self,
        repo_name: &str,
        modlist: Option<&Modlist>,
        cancel: &CancelToken,
        log: Option<&LogCb>,
    ) -> String {
        let current_version = self.bmod.get_version(repo_name);
        let owned;
        let modlist = match modlist {
            Some(m) => m,
            None => match self.get_modlist(false) {
                Some(m) => {
                    owned = m;
                    &owned
                }
                None => return current_version,
            },
        };
        let Some(entry) = modlist.get(repo_name) else {
            return current_version;
        };
        let version_type = entry_str(entry, "version_type");
        let new_version = entry_str(entry, "version");

        match version_type.as_deref() {
            Some("url") => {
                let Some(url) = new_version else {
                    return current_version;
                };
                match self
                    .cache
                    .fetch_text(&self.config.furl(&url), 10, 120, cancel)
                {
                    Ok(text) => text.trim_end().to_string(),
                    Err(e) => {
                        emit_log(
                            log,
                            &format!("[warning] {repo_name}: version fetch failed: {e}"),
                        );
                        current_version
                    }
                }
            }
            Some("git") => {
                let Some(url) = new_version else {
                    emit_log(
                        log,
                        &format!("[warning] {repo_name}: version_type is \"git\" but no url"),
                    );
                    return current_version;
                };
                self.get_git_hash(&url, log).unwrap_or(current_version)
            }
            Some("version") => new_version.unwrap_or(current_version),
            other => {
                emit_log(
                    log,
                    &format!(
                        "[warning] {repo_name}: unknown version_type \"{}\"",
                        other.unwrap_or("")
                    ),
                );
                new_version.unwrap_or(current_version)
            }
        }
    }

    /// Mods (installed ones) whose remote version differs — checked
    /// in parallel.
    pub fn get_updates(
        &self,
        modlist: Option<Modlist>,
        progress: Option<&ProgressCb>,
        cancel: &CancelToken,
        log: Option<&LogCb>,
    ) -> Result<Vec<String>> {
        let modlist = match self.require_modlist(modlist) {
            Ok(m) => m,
            Err(Error::Modlist(_)) => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let targets: Vec<String> = self
            .bmod
            .mod_list()
            .into_iter()
            .filter(|r| modlist.contains_key(r))
            .collect();
        if targets.is_empty() {
            return Ok(Vec::new());
        }
        let targets = Arc::new(targets);
        let modlist = Arc::new(modlist);
        let results = run_parallel(targets.len(), CHECK_WORKERS, |idx| {
            check_cancel(cancel)?;
            let repo_name = &targets[idx];
            let version = self.get_version(repo_name, Some(&modlist), cancel, log);
            let current = self.bmod.get_version(repo_name);
            let is_git = modlist
                .get(repo_name)
                .and_then(|e| entry_str(e, "version_type"))
                .as_deref()
                == Some("git");
            let need = if is_git {
                current != version
            } else {
                current < version
            };
            if need {
                emit_log(
                    log,
                    &format!("[info] {repo_name} requires update ({current} -> {version})"),
                );
            }
            Ok(if need { Some(repo_name.clone()) } else { None })
        })?;
        if let Some(cb) = progress {
            cb(1.0);
        }
        Ok(results.into_iter().flatten().collect())
    }

    // -- install -----------------------------------------------------------

    fn fetch_dconf(
        &self,
        repo_name: &str,
        modlist: &Modlist,
        skip: bool,
        progress: Option<&crate::download_cache::BytesProgress>,
        cancel: &CancelToken,
    ) -> Result<PathBuf> {
        let entry = modlist
            .get(repo_name)
            .ok_or_else(|| Error::other(format!("{repo_name} not in modlist")))?;
        let link = entry_str(entry, "link")
            .ok_or_else(|| Error::other(format!("{repo_name}: no link in modlist")))?;
        let dest = self
            .config
            .download_confs_dir()
            .join(format!("{repo_name}.dconf"));
        dt::fetch_to(
            &self.cache,
            &self.config,
            &link,
            &dest,
            skip,
            progress,
            cancel,
        )?;
        Ok(dest)
    }

    /// Download + apply one mod; persist manifest+version. Does NOT
    /// reconcile tag occupants or higher-priority overlaps — see
    /// `update()` / `autoupdate()`.
    fn install_mod(
        &self,
        repo_name: &str,
        modlist: &Modlist,
        skip: bool,
        progress: Option<&ProgressCb>,
        cancel: &CancelToken,
        log: Option<&LogCb>,
    ) -> Result<Vec<String>> {
        check_cancel(cancel)?;
        emit_log(log, &format!("[info] Updating {repo_name}"));
        let entry = modlist
            .get(repo_name)
            .ok_or_else(|| Error::other(format!("{repo_name} not in modlist")))?;
        let tag = entry_str(entry, "tag")
            .ok_or_else(|| Error::other(format!("{repo_name}: no tag in modlist")))?;

        let dconf = self.fetch_dconf(repo_name, modlist, skip, None, cancel)?;
        let installed_files = dt::download(
            &self.cache,
            &self.config,
            &dconf,
            skip,
            None,
            progress,
            cancel,
            log,
        )?;

        // Manifest = what actually landed on disk, not what .dconf promised.
        self.bmod.save_manifest(repo_name, &installed_files)?;
        let version = self.get_version(repo_name, Some(modlist), cancel, log);
        self.bmod.set(repo_name, Some(version), &tag);
        self.bmod.save()?;
        Ok(installed_files)
    }

    /// After installing *repo_name*, restore overlapping files owned
    /// by higher-priority mods (from cache — normally no network).
    /// Their manifests/versions are left untouched.
    fn reapply_higher_priority(
        &self,
        repo_name: &str,
        modlist: &Modlist,
        progress: Option<&ProgressCb>,
        cancel: &CancelToken,
        log: Option<&LogCb>,
    ) -> Result<()> {
        let my_priority = self.bmod.priority_of(repo_name, None);
        let my_count = self.bmod.file_count(repo_name);
        let my_files: HashSet<String> = self.bmod.load_manifest(repo_name).into_iter().collect();
        if my_files.is_empty() {
            return Ok(());
        }
        for (_other_tag, other_repo, _ver) in self.bmod.snapshot() {
            if other_repo == repo_name || !modlist.contains_key(&other_repo) {
                continue;
            }
            let other_files: HashSet<String> =
                self.bmod.load_manifest(&other_repo).into_iter().collect();
            let overlap: HashSet<String> = my_files.intersection(&other_files).cloned().collect();
            if overlap.is_empty() {
                continue;
            }
            if self.bmod.priority_of(&other_repo, None) <= my_priority {
                continue;
            }
            emit_log(
                log,
                &format!(
                    "[reconcile] {other_repo} ({} files, higher priority) overlaps with {repo_name} ({my_count} files) by {} files - restoring only overlapping ones",
                    self.bmod.file_count(&other_repo),
                    overlap.len()
                ),
            );
            let dconf = self.fetch_dconf(&other_repo, modlist, true, None, cancel)?;
            dt::download(
                &self.cache,
                &self.config,
                &dconf,
                true,
                Some(&overlap),
                progress,
                cancel,
                log,
            )?;
        }
        Ok(())
    }

    /// Install/update a single mod. Returns `Ok(true)` when the
    /// `scripts` mod was updated and the caller must relaunch.
    pub fn update(
        &self,
        repo_name: &str,
        repare: bool,
        modlist: Option<Modlist>,
        progress: Option<&ProgressCb>,
        cancel: &CancelToken,
        log: Option<&LogCb>,
    ) -> Result<bool> {
        let modlist = self.require_modlist(modlist)?;
        let entry = modlist
            .get(repo_name)
            .ok_or_else(|| Error::other(format!("{repo_name} not in modlist")))?;
        let tag = entry_str(entry, "tag")
            .ok_or_else(|| Error::other(format!("{repo_name}: no tag in modlist")))?;

        // If another mod occupies this tag — remove it before installing.
        if let Some((occupant, occupant_version)) = self.bmod.get_by_tag(&tag) {
            if occupant_version != "0" && occupant != repo_name {
                emit_log(
                    log,
                    &format!("[reconcile] {occupant} occupies tag \"{tag}\"; removing before installing {repo_name}"),
                );
                self.rm(&occupant, Some(modlist.clone()), progress, cancel, log)?;
            }
        }

        self.install_mod(repo_name, &modlist, repare, progress, cancel, log)?;
        self.reapply_higher_priority(repo_name, &modlist, progress, cancel, log)?;
        Ok(repo_name == "scripts")
    }

    /// Download every asset needed by *repo_names* in parallel.
    /// Phase 1: fetch all .dconfs. Phase 2: collect every URL from
    /// those .dconfs and ensure them in parallel — the cache
    /// deduplicates, so a file shared by several mods is fetched
    /// exactly once. Applying mods afterwards is pure local work.
    fn prefetch_assets(
        &self,
        repo_names: &[String],
        modlist: &Modlist,
        skip: bool,
        progress: Option<&ProgressCb>,
        cancel: &CancelToken,
        log: Option<&LogCb>,
    ) -> Result<()> {
        if repo_names.is_empty() {
            return Ok(());
        }
        // Phase 1 progress occupies 0-10%, phase 2 10-90%.
        let agg_dconf = progress.map(|cb| {
            dt::SharedAggregator::new(repo_names.len(), scaled_progress(Some(cb), 0.0, 0.1))
        });
        let repo_names_arc = Arc::new(repo_names.to_vec());
        let dconfs = run_parallel(repo_names.len(), PREFETCH_WORKERS, |idx| {
            check_cancel(cancel)?;
            let name = &repo_names_arc[idx];
            let cb = agg_dconf.as_ref().map(|a| a.callback_for(idx));
            let result = self.fetch_dconf(name, modlist, skip, cb.as_ref(), cancel)?;
            if let Some(a) = &agg_dconf {
                a.entry_done(idx);
            }
            Ok(result)
        })?;

        let mut urls: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for dconf in &dconfs {
            for entry in dt::parse_dconf(dconf)? {
                let url = self.config.furl(entry.url());
                if seen.insert(url.clone()) {
                    urls.push(url);
                }
            }
        }
        if urls.is_empty() {
            return Ok(());
        }
        emit_log(
            log,
            &format!(
                "[info] Prefetching {} unique asset(s) for {} mod(s)",
                urls.len(),
                repo_names.len()
            ),
        );

        let agg_assets = progress
            .map(|cb| dt::SharedAggregator::new(urls.len(), scaled_progress(Some(cb), 0.1, 0.8)));
        let urls = Arc::new(urls);
        run_parallel(urls.len(), PREFETCH_WORKERS, |idx| {
            check_cancel(cancel)?;
            let cb = agg_assets.as_ref().map(|a| a.callback_for(idx));
            self.cache
                .ensure_asset(&urls[idx], cb.as_ref(), cancel, 10, 3, !skip)?;
            if let Some(a) = &agg_assets {
                a.entry_done(idx);
            }
            Ok(())
        })?;
        Ok(())
    }

    /// Update all outdated mods: parallel prefetch, then apply in
    /// priority order (biggest first, smallest/highest last).
    pub fn autoupdate(
        &self,
        skip: bool,
        progress: Option<&ProgressCb>,
        cancel: &CancelToken,
        log: Option<&LogCb>,
        modlist: Option<Modlist>,
    ) -> Result<AutoupdateOutcome> {
        let modlist = self.require_modlist(modlist)?;
        // No progress here: the bar belongs to prefetch+apply below.
        let updates = self.get_updates(Some(modlist.clone()), None, cancel, log)?;
        if updates.is_empty() {
            emit_log(log, "[info] No updates needed");
            return Ok(AutoupdateOutcome::default());
        }

        self.prefetch_assets(&updates, &modlist, skip, progress, cancel, log)?;

        // Priority is by manifest size, and a not-yet-updated mod's
        // new size is only known once its assets are here — so sort
        // AFTER prefetch, by predicted file counts.
        let counts = self.predicted_file_counts(&updates);
        let updates = self.bmod.priority_order(&updates, &counts);

        // Apply phase occupies the last 10% of the bar, scaled per mod.
        for (i, repo_name) in updates.iter().enumerate() {
            check_cancel(cancel)?;
            let entry = modlist
                .get(repo_name)
                .ok_or_else(|| Error::other(format!("{repo_name} not in modlist")))?;
            let tag = entry_str(entry, "tag")
                .ok_or_else(|| Error::other(format!("{repo_name}: no tag in modlist")))?;
            if let Some((occupant, occupant_version)) = self.bmod.get_by_tag(&tag) {
                if occupant_version != "0" && occupant != *repo_name {
                    emit_log(
                        log,
                        &format!("[reconcile] {occupant} occupies tag \"{tag}\"; removing before installing {repo_name}"),
                    );
                    self.rm(&occupant, Some(modlist.clone()), progress, cancel, log)?;
                }
            }
            let n = updates.len() as f64;
            let mod_cb = scaled_progress(progress, 0.9 + 0.1 * i as f64 / n, 0.1 / n);
            // Assets are cached now; skip=true makes this phase
            // network-free in the common case.
            self.install_mod(repo_name, &modlist, true, mod_cb.as_ref(), cancel, log)?;
            if let Some(cb) = progress {
                cb(0.9 + 0.1 * (i as f64 + 1.0) / n);
            }
            if repo_name == "scripts" {
                return Ok(AutoupdateOutcome {
                    updated: updates,
                    restart: true,
                });
            }
        }
        Ok(AutoupdateOutcome {
            updated: updates,
            restart: false,
        })
    }

    /// Expected installed-file count per mod, from its prefetched
    /// .dconf + cached archives. Falls back to the current manifest
    /// size (or the number of .dconf pairs) when an archive is not
    /// in cache.
    fn predicted_file_counts(&self, repo_names: &[String]) -> HashMap<String, usize> {
        let mut counts = HashMap::new();
        for repo_name in repo_names {
            let dconf = self
                .config
                .download_confs_dir()
                .join(format!("{repo_name}.dconf"));
            let entries = match dt::parse_dconf(&dconf) {
                Ok(e) => e,
                Err(_) => {
                    counts.insert(repo_name.clone(), self.bmod.file_count(repo_name));
                    continue;
                }
            };
            let mut total = 0usize;
            for entry in &entries {
                match entry {
                    dt::Entry::File(_) => total += 1,
                    dt::Entry::Archive(a) => {
                        let asset = self.cache.asset_path(&self.config.furl(&a.url));
                        match dt::count_archive_files(&asset, &a.pairs) {
                            Ok(c) => total += c,
                            Err(_) => total += a.pairs.len(),
                        }
                    }
                }
            }
            counts.insert(repo_name.clone(), total);
        }
        counts
    }

    /// First-run bootstrap: base files + autoupdate (used by flaunch).
    pub fn first_launch(
        &self,
        progress: Option<&ProgressCb>,
        cancel: &CancelToken,
        log: Option<&LogCb>,
    ) -> Result<AutoupdateOutcome> {
        let root = self.config.project_root();
        for rel in ["baseq3/mods/baseq3", "baseq3/mods/osp/demos"] {
            std::fs::create_dir_all(root.join(rel))?;
        }
        std::fs::create_dir_all(self.config.cache_dir())?;
        self.bmod.save()?;
        check_cancel(cancel)?;
        let base_dconf = self.config.download_confs_dir().join("base.dconf");
        dt::download(
            &self.cache,
            &self.config,
            &base_dconf,
            true,
            None,
            progress,
            cancel,
            log,
        )?;
        self.autoupdate(false, progress, cancel, log, None)
    }

    // -- removal -----------------------------------------------------------

    fn is_protected_path(&self, path: &str) -> bool {
        let abs = if Path::new(path).is_absolute() {
            absolute_normalized(Path::new(path))
        } else {
            absolute_normalized(&self.config.engines_dir.join(path))
        };
        let root = self.config.project_root();
        let protected: Vec<PathBuf> = vec![
            self.config.engines_dir.clone(),
            root.clone(),
            root.join("baseq3"),
            root.join("baseq3/mods"),
            root.join("baseq3/mods/osp"),
            self.config.cache_dir(),
            self.config.mod_tree_dir(),
            self.config.download_confs_dir(),
        ]
        .into_iter()
        .map(|p| absolute_normalized(&p))
        .collect();
        protected.contains(&abs)
    }

    fn engines_path(&self, path: &str) -> PathBuf {
        dt::resolve_engines_path(&self.config, Path::new(path))
    }

    /// Fallback for mods without a manifest: delete .dconf
    /// destinations, but never files owned by other installed mods
    /// and never directories themselves.
    fn rm_legacy(
        &self,
        repo_name: &str,
        modlist: &Modlist,
        progress: Option<&ProgressCb>,
        cancel: &CancelToken,
        log: Option<&LogCb>,
    ) -> Result<()> {
        let dconf = self.fetch_dconf(repo_name, modlist, true, None, cancel)?;
        let entries = dt::parse_dconf(&dconf)?;

        let mut other_files: HashSet<String> = HashSet::new();
        for (_tag, other_repo, _ver) in self.bmod.snapshot() {
            if other_repo != repo_name {
                other_files.extend(self.bmod.load_manifest(&other_repo));
            }
        }

        for entry in &entries {
            let dests: Vec<String> = match entry {
                dt::Entry::File(e) => vec![e.dest_path()],
                dt::Entry::Archive(e) => e.pairs.iter().map(|(s, d)| dt::pair_dest(s, d)).collect(),
            };
            for dest in dests {
                let norm = normalize_path_str(&dest);
                if other_files.contains(&norm) {
                    emit_log(
                        log,
                        &format!("[block] {dest} is owned by another mod, keeping"),
                    );
                    continue;
                }
                let abs = self.engines_path(&dest);
                if abs.is_file() {
                    emit_log(log, &format!("[remove] Deleting {dest}"));
                    std::fs::remove_file(&abs)?;
                } else if abs.is_dir() && !self.is_protected_path(&dest) {
                    // Directory pair: remove only files under it that
                    // no other mod owns (never rmtree a shared dir).
                    let mut stack = vec![abs.clone()];
                    while let Some(dir) = stack.pop() {
                        let Ok(rd) = std::fs::read_dir(&dir) else {
                            continue;
                        };
                        for item in rd.flatten() {
                            let p = item.path();
                            if p.is_dir() {
                                stack.push(p);
                            } else if p.is_file() {
                                let rel = p
                                    .strip_prefix(&self.config.engines_dir)
                                    .map(|r| r.to_path_buf())
                                    .unwrap_or_else(|_| p.clone());
                                let fpath =
                                    normalize_path_str(&rel.to_string_lossy().replace('\\', "/"));
                                if !other_files.contains(&fpath) {
                                    emit_log(log, &format!("[remove] Deleting {fpath}"));
                                    if let Err(e) = std::fs::remove_file(&p) {
                                        emit_log(
                                            log,
                                            &format!("[warning] Could not remove {fpath}: {e}"),
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        let _ = progress;
        Ok(())
    }

    /// Remove a mod by its manifest, restoring lower-priority providers.
    fn rm(
        &self,
        repo_name: &str,
        modlist: Option<Modlist>,
        progress: Option<&ProgressCb>,
        cancel: &CancelToken,
        log: Option<&LogCb>,
    ) -> Result<()> {
        let modlist = self.require_modlist(modlist)?;
        let entry = modlist.get(repo_name).ok_or_else(|| {
            Error::other(format!("{repo_name} not in modlist, cannot be removed"))
        })?;
        let tag = entry_str(entry, "tag")
            .ok_or_else(|| Error::other(format!("{repo_name}: no tag in modlist")))?;

        if !self.bmod.has_manifest(repo_name) {
            emit_log(
                log,
                &format!("[info] no manifest for {repo_name} (installed before manifests existed), using .dconf"),
            );
            self.rm_legacy(repo_name, &modlist, progress, cancel, log)?;
            self.bmod.set(repo_name, None, &tag);
            self.bmod.save()?;
            return Ok(());
        }

        let my_priority = self.bmod.priority_of(repo_name, None);
        let my_files: HashSet<String> = self.bmod.load_manifest(repo_name).into_iter().collect();
        let ownership = self.bmod.build_ownership();
        let snapshot = self.bmod.snapshot();

        // path -> provider to restore from (highest-priority mod below
        // this one that also provides the file), or delete list.
        let mut restore: HashMap<String, String> = HashMap::new();
        let mut delete: Vec<String> = Vec::new();
        let mut sorted_files: Vec<String> = my_files.into_iter().collect();
        sorted_files.sort();
        for path in &sorted_files {
            check_cancel(cancel)?;
            if let Some((owner, _)) = ownership.get(path) {
                if owner != repo_name {
                    continue; // a higher-priority mod owns the on-disk copy now
                }
            }
            let mut provider: Option<(String, crate::bmod::Priority)> = None;
            for (_t, other_repo, _v) in &snapshot {
                if other_repo == repo_name {
                    continue;
                }
                if !self.bmod.load_manifest(other_repo).contains(path) {
                    continue;
                }
                let prio = self.bmod.priority_of(other_repo, None);
                if prio < my_priority && provider.as_ref().map(|(_, pp)| prio > *pp).unwrap_or(true)
                {
                    provider = Some((other_repo.clone(), prio));
                }
            }
            match provider {
                Some((p, _)) => {
                    restore.insert(path.clone(), p);
                }
                None => delete.push(path.clone()),
            }
        }

        // Restore first (grouped per provider mod, cache-backed), then delete.
        let mut by_provider: HashMap<String, HashSet<String>> = HashMap::new();
        for (path, provider) in &restore {
            by_provider
                .entry(provider.clone())
                .or_default()
                .insert(path.clone());
        }
        for (provider, paths) in &by_provider {
            if !modlist.contains_key(provider) {
                let mut sorted: Vec<String> = paths.iter().cloned().collect();
                sorted.sort();
                emit_log(
                    log,
                    &format!("[warning] cannot restore {sorted:?} from {provider}: not in modlist, keeping files"),
                );
                continue;
            }
            emit_log(
                log,
                &format!(
                    "[restore] Restoring {} file(s) from {provider}",
                    paths.len()
                ),
            );
            let dconf = self.fetch_dconf(provider, &modlist, true, None, cancel)?;
            dt::download(
                &self.cache,
                &self.config,
                &dconf,
                true,
                Some(paths),
                progress,
                cancel,
                log,
            )?;
        }

        for path in &delete {
            if self.is_protected_path(path) {
                emit_log(
                    log,
                    &format!("[warning] Refusing to delete protected path: {path}"),
                );
                continue;
            }
            let abs = self.engines_path(path);
            if abs.is_file() {
                emit_log(log, &format!("[remove] Removing {path}"));
                if let Err(e) = std::fs::remove_file(&abs) {
                    emit_log(log, &format!("[warning] Could not remove {path}: {e}"));
                }
            }
        }

        self.bmod.delete_manifest(repo_name)?;
        self.bmod.save()?;
        Ok(())
    }

    /// Remove a mod and persist state.
    pub fn remove(
        &self,
        repo_name: &str,
        modlist: Option<Modlist>,
        progress: Option<&ProgressCb>,
        cancel: &CancelToken,
        log: Option<&LogCb>,
    ) -> Result<()> {
        emit_log(log, &format!("[info] Removing {repo_name}"));
        self.rm(repo_name, modlist, progress, cancel, log)?;
        self.bmod.save()?;
        Ok(())
    }
}
