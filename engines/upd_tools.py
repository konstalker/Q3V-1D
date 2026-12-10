"""Mod update/install/remove service layer (Qt-free, thread-safe).

What changed vs. the original implementation:

* **Modlist fetched once per session.**  ``get_modlist()`` used to hit the
  network (HEAD + maybe GET) on *every* call -- and it was called per mod,
  per version check, per install, per GUI refresh.  Now the parsed
  modlist is cached in memory (single-flight under a lock); the on-disk
  copy is HEAD-revalidated against the download cache across launches.
* **Versions fetched once per URL per session.**  ``get_version()`` used
  to ``check_url()`` (a GET) + download ``version.txt`` into a *shared*
  ``./temp_files/version.txt`` -- for every mod, every check, and again
  after installing.  Mods sharing a version URL (``kon``/``kon_conf``)
  downloaded it repeatedly.  Now versions go through
  ``download_cache.fetch_text`` (single-flight + TTL): one fetch per URL,
  shared by all mods, no shared temp file, no pre-flight GET.
* **Parallel update checks.**  ``get_updates()`` checks mods on a thread
  pool instead of sequentially.
* **Prefetch-then-apply autoupdate.**  All assets for all pending updates
  are downloaded in parallel first (deduplicated by the cache -- a file
  referenced by three mods is fetched once), then mods are applied
  locally in size-priority order (biggest mods first, smallest last).
* **Working priority reconciliation.**  ``_reapply_higher_priority()``
  used to only *print* what it would restore.  It now reinstalls the
  overlapping files of higher-priority mods from cache.
* **Ownership-based removal.**  ``_rm()`` is rewritten around
  ``bmod_conf.build_ownership()``: files owned by a higher-priority mod
  are never touched, files owned by the removed mod are handed back to
  the next provider below (restored from cache) or deleted.  The old
  code additionally re-deleted restored files via a duplicated .dconf
  tail loop, and its legacy path ``rmtree``'d shared directories.
* Errors **raise** (``ModlistError``/``DownloadError``/...); the Qt
  shims in ``async_upd_tools``/``task_manager`` turn them into
  ``result_ready(False)`` + user-visible messages.  State (manifest +
  version) is only persisted after files actually landed on disk.

All public functions accept optional ``modlist=``, ``progress_cb=``,
``cancel_event=`` and ``log_cb=`` so the Qt layer (``task_manager``) can
drive them with progress/cancellation, and tests can drive them offline.
"""

import copy
import json
import os
import shutil
import subprocess
import threading
import time
import urllib.error
import urllib.request
from concurrent.futures import ThreadPoolExecutor

import download_cache
import download_tools as dt
from base_methods import ENGINES_DIR, c_info, caption, furl
from bmods_tools import bmod_conf

__all__ = [
    "ModlistError",
    "get_modlist",
    "get_modlist_cached",
    "invalidate_modlist",
    "autoupdate",
    "get_git_hash",
    "get_version",
    "get_updates",
    "update",
    "remove",
    "first_launch",
]

CHECK_WORKERS = 6
PREFETCH_WORKERS = 4


class ModlistError(RuntimeError):
    pass


def _log(log_cb, message):
    # Exactly one channel: the callback (GUI terminal via Qt signal) when
    # present, stdout otherwise.  Printing *and* calling back would
    # duplicate every line in the launcher terminal (stdout is redirected
    # to the same widget).
    if log_cb is not None:
        try:
            log_cb(message)
        except Exception:
            pass
    else:
        print(message)


def _check_cancel(cancel_event):
    if cancel_event is not None and cancel_event.is_set():
        raise download_cache.DownloadCancelled("operation cancelled")


# ---------------------------------------------------------------------------
# Modlist (index.json): fetched once per session, HEAD-revalidated on disk
# ---------------------------------------------------------------------------

_modlist_lock = threading.Lock()
_modlist_cache = None  # dict | False | None (None = not fetched yet)


def invalidate_modlist():
    global _modlist_cache
    with _modlist_lock:
        _modlist_cache = None


def get_modlist_cached():
    """In-memory modlist without any network access (None if not fetched)."""
    with _modlist_lock:
        return copy.deepcopy(_modlist_cache) if isinstance(_modlist_cache, dict) else _modlist_cache


def get_modlist(force_refresh=False):
    """Return the modlist dict, or False if it cannot be loaded.

    First call in a session fetches ``[RURL]index.json`` through the
    download cache (HEAD-revalidated, so an unchanged index costs one
    HEAD and zero GETs); later calls are pure memory hits.  The parsed
    index is also mirrored to ``./temp_files/modlist.json`` for tools
    that read it from there (legacy behaviour).
    """
    global _modlist_cache
    with _modlist_lock:
        if _modlist_cache is not None and not force_refresh:
            return copy.deepcopy(_modlist_cache) if _modlist_cache else False
        try:
            asset = download_cache.ensure_asset(
                furl('[RURL]index.json'), fresh=force_refresh, timeout=15
            )
            with open(asset, 'r', encoding='utf-8') as f:
                modlist = json.load(f)
        except Exception as e:  # noqa: BLE001 - compat: False on failure
            print(f'[error] failed to load modlist: {e}')
            _modlist_cache = False
            return False

        _modlist_cache = modlist
        try:
            os.makedirs("./temp_files", exist_ok=True)
            shutil.copyfile(asset, './temp_files/modlist.json')
        except OSError:
            pass
        return copy.deepcopy(modlist)


def _require_modlist(modlist=None):
    if modlist is None:
        modlist = get_modlist()
    if not modlist:
        raise ModlistError("modlist (index.json) could not be loaded")
    return modlist


# ---------------------------------------------------------------------------
# Versions: one network fetch per URL per session (single-flight + TTL)
# ---------------------------------------------------------------------------

_git_hash_lock = threading.Lock()
_git_hash_cache = {}  # repo -> sha (successes only)


def get_git_hash(repo):
    """SHA of the latest release commit for a GitHub repo (cached)."""
    with _git_hash_lock:
        cached = _git_hash_cache.get(repo)
    if cached:
        return cached

    headers = {
        'Accept': 'application/vnd.github+json',
        'User-Agent': 'upd_tools',
    }
    try:
        req = urllib.request.Request(
            f'https://api.github.com/repos/{repo}/releases/latest',
            headers=headers,
        )
        with urllib.request.urlopen(req, timeout=10) as resp:
            release = json.load(resp)

        tag = release.get('tag_name')
        if not tag:
            print('[warning] no tag_name found for latest release of {}'.format(repo))
            return None

        req = urllib.request.Request(
            f'https://api.github.com/repos/{repo}/commits/{tag}',
            headers=headers,
        )
        with urllib.request.urlopen(req, timeout=10) as resp:
            commit = json.load(resp)

        sha = commit.get('sha')
        if sha:
            with _git_hash_lock:
                _git_hash_cache[repo] = sha
        return sha

    except urllib.error.HTTPError as e:
        print('[error] GitHub API error for {}: {}'.format(repo, e))
        return None
    except Exception as e:  # noqa: BLE001
        print('[error] failed to get git hash for {}: {}'.format(repo, e))
        return None


def get_version(repo_name, modlist=None, cancel_event=None):
    """Current remote version string for *repo_name*.

    Falls back to the installed version on any fetch failure (the mod
    then simply looks up-to-date, exactly like the old code).  Accepts a
    pre-fetched *modlist* to avoid redundant loads; URL versions are
    fetched once per URL per session via ``download_cache.fetch_text``.
    """
    current_version = bmod_conf[repo_name]
    try:
        modlist = _require_modlist(modlist)
    except ModlistError:
        return current_version
    if repo_name not in modlist:
        return current_version

    entry = modlist[repo_name]
    version_type = entry.get("version_type")
    new_version = entry.get("version")

    if version_type == "url":
        if not new_version:
            return current_version
        try:
            text = download_cache.fetch_text(
                furl(new_version), timeout=10, ttl=120.0, cancel_event=cancel_event
            )
            return str(text).rstrip()
        except Exception as e:  # noqa: BLE001
            print('[warning] {}: version fetch failed: {}'.format(repo_name, e))
            return current_version

    if version_type == "git":
        if not new_version:
            print('[warning] {}: version_type is "git" but no url'.format(repo_name))
            return current_version
        hash_result = get_git_hash(new_version)
        return str(hash_result) if hash_result else current_version

    if version_type == "version":
        return str(new_version) if new_version is not None else current_version

    print('[warning] {}: unknown version_type "{}"'.format(repo_name, version_type))
    return str(new_version) if new_version is not None else current_version


def get_updates(modlist=None, max_workers=CHECK_WORKERS, progress_cb=None,
                cancel_event=None, log_cb=None):
    """Mods (installed ones) whose remote version differs -- checked in parallel."""
    try:
        modlist = _require_modlist(modlist)
    except ModlistError:
        return []

    targets = [r for r in bmod_conf.mod_list() if r in modlist]
    if not targets:
        return []

    def check(repo_name):
        _check_cancel(cancel_event)
        version = get_version(repo_name, modlist, cancel_event=cancel_event)
        current = bmod_conf[repo_name]
        if modlist[repo_name].get("version_type") == 'git':
            need = current != version
        else:
            need = str(current) < str(version)
        if need:
            _log(log_cb, '[info] {} requires update ({} -> {})'.format(repo_name, current, version))
        return repo_name if need else None

    if len(targets) == 1 or max_workers <= 1:
        results = [check(r) for r in targets]
    else:
        with ThreadPoolExecutor(max_workers=max_workers) as ex:
            results = list(ex.map(check, targets))

    if progress_cb is not None:
        try:
            progress_cb(len(targets), len(targets))
        except Exception:
            pass
    return [r for r in results if r]


# ---------------------------------------------------------------------------
# Install / update
# ---------------------------------------------------------------------------

def _fetch_dconf(repo_name, modlist, skip, progress_cb=None, cancel_event=None):
    dest = f'./download_confs/{repo_name}.dconf'
    dt.fetch_to(
        modlist[repo_name]["link"], dest,
        skip=skip, progress_cb=progress_cb, cancel_event=cancel_event,
    )
    return dest


def _install_mod(repo_name, modlist, skip=False, progress_cb=None,
                 cancel_event=None, log_cb=None):
    """Download + apply one mod from cache/network; persist manifest+version.

    Does NOT reconcile tag occupants or higher-priority overlaps --
    see :func:`update` (single mod) and :func:`autoupdate` (ordered).
    """
    _check_cancel(cancel_event)
    _log(log_cb, '[info] Updating {}'.format(repo_name))
    tag = modlist[repo_name]["tag"]

    dconf = _fetch_dconf(repo_name, modlist, skip, progress_cb, cancel_event)
    installed_files = dt.download(
        dconf, skip=skip, progress_cb=progress_cb,
        cancel_event=cancel_event, log_cb=log_cb,
    )

    # Manifest = what actually landed on disk, not what .dconf promised.
    bmod_conf.save_manifest(repo_name, installed_files or [])
    version = get_version(repo_name, modlist, cancel_event=cancel_event)
    bmod_conf[repo_name] = version, tag
    bmod_conf.save()
    return installed_files


def _reapply_higher_priority(repo_name, modlist, progress_cb=None,
                             cancel_event=None, log_cb=None):
    """After installing *repo_name*, restore overlapping files owned by
    higher-priority mods (from cache -- normally no network).  Priority
    is by manifest size: fewer files = higher priority.  Their
    manifests/versions are left untouched."""
    my_priority = bmod_conf.priority_of(repo_name)
    my_count = bmod_conf.file_count(repo_name)
    my_files = set(bmod_conf.load_manifest(repo_name))
    if not my_files:
        return

    for _other_tag, other_repo, _ver in bmod_conf.snapshot():
        if other_repo == repo_name or other_repo not in modlist:
            continue
        overlap = my_files & set(bmod_conf.load_manifest(other_repo))
        if not overlap:
            continue
        other_priority = bmod_conf.priority_of(other_repo)
        if other_priority <= my_priority:
            continue

        _log(log_cb, '[reconcile] {} ({} files, higher priority) overlaps with {} '
                     '({} files) by {} files - restoring only overlapping ones'.format(
            other_repo, bmod_conf.file_count(other_repo), repo_name, my_count, len(overlap)))
        dconf = _fetch_dconf(other_repo, modlist, skip=True,
                             progress_cb=progress_cb, cancel_event=cancel_event)
        dt.download(dconf, skip=True, wanted_paths=overlap,
                    progress_cb=progress_cb, cancel_event=cancel_event, log_cb=log_cb)


def _restart_after_scripts_update():
    """The `scripts` mod is the launcher itself: relaunch + quit (legacy)."""
    try:
        from PyQt6.QtWidgets import QApplication

        app = QApplication.instance()
    except Exception:
        app = None
    if app is None:
        return
    if c_info.s_data == "windows":
        subprocess.Popen(["./python/setup_python.bat", "./launch.pyw"])
    else:
        try:
            os.chmod("./python/setup_python.sh", 0o755)
        except OSError:
            pass
        subprocess.Popen(["./python/setup_python.sh", "./launch.pyw", "upd"])
    app.quit()


def update(repo_name, repare=False, modlist=None, progress_cb=None,
           cancel_event=None, log_cb=None):
    """Install/update a single mod.  Raises on failure."""
    modlist = _require_modlist(modlist)
    if repo_name not in modlist:
        raise KeyError(f"{repo_name} not in modlist")

    tag = modlist[repo_name]["tag"]
    # If another mod occupies this tag -- remove it before installing.
    current = bmod_conf.get_by_tag(tag)
    if current and current[1] != '0' and current[0] != repo_name:
        _log(log_cb, '[reconcile] {} occupies tag "{}"; removing before installing {}'.format(
            current[0], tag, repo_name))
        _rm(current[0], modlist=modlist, progress_cb=progress_cb,
            cancel_event=cancel_event, log_cb=log_cb)

    _install_mod(repo_name, modlist, skip=repare, progress_cb=progress_cb,
                 cancel_event=cancel_event, log_cb=log_cb)
    _reapply_higher_priority(repo_name, modlist, progress_cb,
                             cancel_event, log_cb)

    if repo_name == "scripts":
        _restart_after_scripts_update()
    return True


def _scaled_progress(progress_cb, offset, span):
    """Wrap *progress_cb* so (current,total) maps into [offset, offset+span]
    of the overall fraction (emitted as (fraction, 1.0))."""
    if progress_cb is None:
        return None

    def cb(current, total=None):
        frac = (current / total) if total else 0.0
        frac = max(0.0, min(1.0, frac))
        try:
            progress_cb(offset + span * frac, 1.0)
        except Exception:
            pass

    return cb


def _prefetch_assets(repo_names, modlist, skip, progress_cb=None,
                     cancel_event=None, log_cb=None):
    """Download every asset needed by *repo_names* in parallel.

    Phase 1: fetch all .dconfs (parallel).  Phase 2: collect every URL
    from those .dconfs and ``ensure_asset`` them in parallel -- the
    cache deduplicates, so a file shared by several mods is fetched
    exactly once.  Applying mods afterwards is then pure local work.
    """
    if not repo_names:
        return

    # Phase 1 progress occupies 0-10% of the overall bar, phase 2 10-90%.
    agg_dconf = dt.ProgressAggregator(
        len(repo_names), _scaled_progress(progress_cb, 0.0, 0.1)
    ) if progress_cb else None

    def fetch_dconf(item):
        idx, name = item
        _check_cancel(cancel_event)
        cb = agg_dconf.callback_for(idx) if agg_dconf else None
        result = _fetch_dconf(name, modlist, skip, cb, cancel_event)
        if agg_dconf:
            agg_dconf.entry_done(idx)
        return result

    with ThreadPoolExecutor(max_workers=PREFETCH_WORKERS) as ex:
        dconfs = list(ex.map(fetch_dconf, enumerate(repo_names)))

    urls = []
    seen = set()
    for dconf in dconfs:
        for entry in dt.parse_dconf(dconf):
            url = furl(entry.url)
            if url not in seen:
                seen.add(url)
                urls.append(url)

    if not urls:
        return
    _log(log_cb, f'[info] Prefetching {len(urls)} unique asset(s) for {len(repo_names)} mod(s)')

    agg_assets = dt.ProgressAggregator(
        len(urls), _scaled_progress(progress_cb, 0.1, 0.8)
    ) if progress_cb else None

    def fetch(item):
        idx, url = item
        _check_cancel(cancel_event)
        cb = agg_assets.callback_for(idx) if agg_assets else None
        result = download_cache.ensure_asset(
            url, progress_cb=cb, cancel_event=cancel_event, fresh=not skip
        )
        if agg_assets:
            agg_assets.entry_done(idx)
        return result

    with ThreadPoolExecutor(max_workers=PREFETCH_WORKERS) as ex:
        list(ex.map(fetch, enumerate(urls)))


def autoupdate(skip=False, progress_cb=None, cancel_event=None, log_cb=None, modlist=None):
    """Update all outdated mods: parallel prefetch, then apply in priority order."""
    modlist = _require_modlist(modlist)
    # No progress here: the bar belongs to prefetch+apply below (a 100%
    # flash from the check phase would just be reset right after).
    updates = get_updates(modlist, progress_cb=None,
                          cancel_event=cancel_event, log_cb=log_cb)

    if not updates:
        _log(log_cb, '[info] No updates needed')
        return []

    _prefetch_assets(updates, modlist, skip, progress_cb, cancel_event, log_cb)

    # Priority is by manifest size (more files = lower priority), and a
    # not-yet-updated mod's new size is only known once its assets are
    # here -- so sort AFTER prefetch, by predicted file counts.
    # Ascending priority = biggest mods first, smallest (highest
    # priority) last, overwriting shared files.
    counts = _predicted_file_counts(updates, modlist)
    updates = bmod_conf.priority_order(updates, counts)

    # Apply phase occupies the last 10% of the bar, scaled across mods.
    for i, repo_name in enumerate(updates):
        _check_cancel(cancel_event)
        tag = modlist[repo_name]["tag"]
        current = bmod_conf.get_by_tag(tag)
        if current and current[1] != '0' and current[0] != repo_name:
            _log(log_cb, '[reconcile] {} occupies tag "{}"; removing before installing {}'.format(
                current[0], tag, repo_name))
            _rm(current[0], modlist=modlist, progress_cb=progress_cb,
                cancel_event=cancel_event, log_cb=log_cb)
        # Assets are cached now; skip=True makes this phase network-free
        # in the common case.  Priority order (low -> high) means higher
        # mods naturally overwrite overlapping files of lower ones.
        mod_cb = _scaled_progress(progress_cb, 0.9 + 0.1 * i / len(updates), 0.1 / len(updates))
        _install_mod(repo_name, modlist, skip=True, progress_cb=mod_cb,
                     cancel_event=cancel_event, log_cb=log_cb)
        if progress_cb:
            progress_cb(0.9 + 0.1 * (i + 1) / len(updates), 1.0)
        if repo_name == "scripts":
            _restart_after_scripts_update()
            return updates

    return updates


def _predicted_file_counts(repo_names, modlist):
    """Expected installed-file count per mod, from its prefetched .dconf
    + cached archives.  Falls back to the current manifest size (or the
    number of .dconf pairs) when an archive is not in cache."""
    counts = {}
    for repo_name in repo_names:
        dconf = f'./download_confs/{repo_name}.dconf'
        try:
            entries = dt.parse_dconf(dconf)
        except Exception:
            counts[repo_name] = bmod_conf.file_count(repo_name)
            continue
        total = 0
        for entry in entries:
            if isinstance(entry, dt.FileEntry):
                total += 1
            else:
                asset = download_cache.asset_path(furl(entry.url))
                try:
                    total += dt.count_archive_files(asset, entry.pairs)
                except Exception:
                    total += len(entry.pairs)
        counts[repo_name] = total
    return counts


def first_launch(progress_cb=None, cancel_event=None, log_cb=None):
    """First-run bootstrap: base files + autoupdate (used by flaunch)."""
    for rel in ('../baseq3/mods/baseq3', '../baseq3/mods/osp/demos'):
        os.makedirs(rel, exist_ok=True)
    os.makedirs('./cache', exist_ok=True)
    bmod_conf.save()
    _check_cancel(cancel_event)
    dt.download('./download_confs/base.dconf', skip=True,
                progress_cb=progress_cb, cancel_event=cancel_event, log_cb=log_cb)
    return autoupdate(skip=False, progress_cb=progress_cb,
                      cancel_event=cancel_event, log_cb=log_cb)


# ---------------------------------------------------------------------------
# Removal (ownership-based)
# ---------------------------------------------------------------------------

def _is_protected_path(path):
    """Do not allow deleting common/system directories entirely."""
    abs_path = os.path.abspath(path)
    protected = {
        os.path.abspath('.'),
        os.path.abspath('..'),
        os.path.abspath('../baseq3'),
        os.path.abspath('../baseq3/mods'),
        os.path.abspath('../baseq3/mods/osp'),
        os.path.abspath('./cache'),
        os.path.abspath('./mod_tree'),
        os.path.abspath('./download_confs'),
        str(ENGINES_DIR),
    }
    return abs_path in protected


def _rm_legacy(repo_name, modlist, progress_cb=None, cancel_event=None, log_cb=None):
    """Fallback for mods without a manifest: delete .dconf destinations,
    but never files owned by other installed mods and never directories."""
    dconf = _fetch_dconf(repo_name, modlist, skip=True,
                         progress_cb=progress_cb, cancel_event=cancel_event)
    entries = dt.parse_dconf(dconf)

    other_files = set()
    for _tag, other_repo, _ver in bmod_conf.snapshot():
        if other_repo != repo_name:
            other_files.update(bmod_conf.load_manifest(other_repo))

    for entry in entries:
        if isinstance(entry, dt.FileEntry):
            dests = [entry.dest_path]
        else:
            dests = [dt._pair_dest(s, d) for s, d in entry.pairs]
        for dest in dests:
            norm = os.path.normpath(dest).replace("\\", "/")
            if norm in other_files:
                _log(log_cb, f'[block] {dest} is owned by another mod, keeping')
                continue
            if os.path.isfile(dest):
                _log(log_cb, f'[remove] Deleting {dest}')
                os.remove(dest)
            elif os.path.isdir(dest) and not _is_protected_path(dest):
                # Directory pair: remove only files under it that no other
                # mod owns (never rmtree a shared directory).
                for root, _dirs, files in os.walk(dest):
                    for fname in files:
                        fpath = os.path.normpath(os.path.join(root, fname)).replace("\\", "/")
                        if fpath not in other_files:
                            _log(log_cb, f'[remove] Deleting {fpath}')
                            try:
                                os.remove(fpath)
                            except OSError as e:
                                _log(log_cb, f'[warning] Could not remove {fpath}: {e}')


def _rm(repo_name, modlist=None, progress_cb=None, cancel_event=None, log_cb=None):
    """Remove a mod by its manifest, restoring lower-priority providers.

    For every file the mod provides:
    * currently owned by a higher-priority mod -> leave untouched;
    * owned by this mod, another installed mod below provides it too ->
      restore that mod's copy (from cache);
    * owned only by this mod -> delete.
    Priority is global by manifest size (fewer files = higher), so the
    "next provider" is simply the highest-priority mod below this one.
    """
    modlist = _require_modlist(modlist)
    if repo_name not in modlist:
        raise KeyError(f"{repo_name} not in modlist, cannot be removed")

    tag = modlist[repo_name]["tag"]

    if not bmod_conf.has_manifest(repo_name):
        _log(log_cb, f'[info] no manifest for {repo_name} (installed before manifests existed), using .dconf')
        _rm_legacy(repo_name, modlist, progress_cb, cancel_event, log_cb)
        bmod_conf[repo_name] = (None, tag)
        bmod_conf.save()
        return

    my_priority = bmod_conf.priority_of(repo_name)
    my_files = set(bmod_conf.load_manifest(repo_name))
    ownership = bmod_conf.build_ownership()

    # path -> provider repo to restore from (highest-priority mod below
    # this one that also provides the file; priority = fewer files)
    restore = {}
    delete = []
    for path in sorted(my_files):
        _check_cancel(cancel_event)
        owner = ownership.get(path)
        if owner is not None and owner[0] != repo_name:
            continue  # a higher-priority mod owns the on-disk copy now

        provider = None
        provider_priority = None
        for _other_tag, other_repo, _ver in bmod_conf.snapshot():
            if other_repo == repo_name:
                continue
            if path not in bmod_conf.load_manifest(other_repo):
                continue
            prio = bmod_conf.priority_of(other_repo)
            if prio < my_priority and (provider_priority is None or prio > provider_priority):
                provider, provider_priority = other_repo, prio

        if provider is None:
            delete.append(path)
        else:
            restore[path] = provider

    # Restore first (grouped per provider mod, cache-backed), then delete.
    by_provider = {}
    for path, provider in restore.items():
        by_provider.setdefault(provider, set()).add(path)
    for provider, paths in by_provider.items():
        if provider not in modlist:
            _log(log_cb, f'[warning] cannot restore {sorted(paths)} from {provider}: not in modlist, keeping files')
            continue
        _log(log_cb, f'[restore] Restoring {len(paths)} file(s) from {provider}')
        dconf = _fetch_dconf(provider, modlist, skip=True,
                             progress_cb=progress_cb, cancel_event=cancel_event)
        dt.download(dconf, skip=True, wanted_paths=paths,
                    progress_cb=progress_cb, cancel_event=cancel_event, log_cb=log_cb)

    for path in delete:
        if _is_protected_path(path):
            _log(log_cb, f'[warning] Refusing to delete protected path: {path}')
            continue
        try:
            if os.path.isfile(path):
                _log(log_cb, f'[remove] Removing {path}')
                os.remove(path)
        except OSError as e:
            _log(log_cb, f'[warning] Could not remove {path}: {e}')

    bmod_conf.delete_manifest(repo_name)  # manifest + mod_info, persisted
    bmod_conf.save()


def remove(repo_name, modlist=None, progress_cb=None, cancel_event=None, log_cb=None):
    """Remove a mod and persist state.  Raises on failure."""
    _log(log_cb, '[info] Removing {}'.format(repo_name))
    _rm(repo_name, modlist=modlist, progress_cb=progress_cb,
        cancel_event=cancel_event, log_cb=log_cb)
    bmod_conf.save()
    return True


# Kept for backwards compatibility (previously used by _rm internally).
def _create_paths(paths, files):
    paths = list(zip(paths, files))
    for i, x in enumerate(paths):
        paths[i] = x[0] + x[1][(x[1].rindex('/') + 1 if '/' in x[1] else 0):]
    return paths


if __name__ == "__main__":
    import sys

    if len(sys.argv) > 1:
        update(sys.argv[1])
