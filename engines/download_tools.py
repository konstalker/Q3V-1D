"""Downloading/installing files described by ``.dconf`` configs.

.dconf format (unchanged)::

    f;<name>;<url>;<dest_dir>
    a;<archive_name>;<url>;<src_in_zip>;<dest_dir>;<src2>;<dest2>;...

New implementation vs. the original:

* Every URL goes through :mod:`download_cache` -- the same URL referenced
  by several mods (or several times in one .dconf) is fetched **once**,
  concurrently-safe, and reused across launches.
* Entries of a .dconf download **in parallel** (bounded thread pool).
* Archives are extracted member-by-member, streaming only the wanted
  members straight to their destinations.  No more ``extractall`` into a
  shared ``./temp_files/<name>dir`` (which also used to ``rmtree`` the
  whole ``temp_files`` -- taking ``modlist.json`` and other mods' work
  with it).  Each file lands via a temp file + atomic replace, and zip
  members that would escape their destination (``../``) are rejected.
* ``wanted_paths`` filtering happens before any network traffic: an
  archive with no needed files is not downloaded at all.
* Cancellation (``threading.Event``) and progress callbacks are honoured
  throughout; failures raise :class:`download_cache.DownloadError`
  instead of being printed and swallowed (compat shims below preserve
  the old return-``None`` contract for ``downloader``).

Directory entries in archives use ``cp -r`` semantics: pair
``(src_dir, dest_dir)`` installs to ``dest_dir/<basename(src_dir)>/...``
-- the same path computation the old ``wanted_paths`` filter and the
legacy remover used.
"""

import os
import shutil
import tempfile
import threading
import zipfile
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field

import download_cache
from base_methods import caption, furl

__all__ = [
    "ArchiveEntry",
    "FileEntry",
    "parse_dconf",
    "parse_dconf_text",
    "download",
    "downloader",
    "unziper",
    "extract_archive",
    "fetch_to",
    "ProgressAggregator",
    "count_archive_files",
]

DEFAULT_WORKERS = 4


@dataclass
class FileEntry:
    name: str
    url: str
    dest_dir: str

    @property
    def dest_path(self):
        return os.path.normpath(os.path.join(self.dest_dir, self.name))


@dataclass
class ArchiveEntry:
    name: str
    url: str
    pairs: list = field(default_factory=list)  # [(src_in_zip, dest_dir), ...]


# ---------------------------------------------------------------------------
# .dconf parsing
# ---------------------------------------------------------------------------

def parse_dconf_text(text):
    """Parse .dconf content into FileEntry/ArchiveEntry objects."""
    entries = []
    for line in text.split("\n"):
        if ";" not in line:
            continue
        arr = line.split(";")
        kind = arr[0]
        if kind == "f":
            # f;name;url;dest_dir
            entries.append(FileEntry(name=arr[1], url=arr[2], dest_dir=arr[3]))
        elif kind == "a":
            # a;name;url;src;dest;src;dest;...
            pairs = [(src, dest) for src, dest in zip(arr[3::2], arr[4::2])]
            entries.append(ArchiveEntry(name=arr[1], url=arr[2], pairs=pairs))
        else:
            raise TypeError(f"Incorrect datatype: {kind} in {arr[1] if len(arr) > 1 else '?'}")
    return entries


def parse_dconf(conf_file):
    with open(conf_file, "r") as f:
        return parse_dconf_text(f.read())


def _pair_dest(src, dest_dir):
    """Destination path for a (src, dest_dir) archive pair (file or dir)."""
    return os.path.normpath(os.path.join(dest_dir, os.path.basename(src.rstrip("/"))))


def _pair_needed(src, dest_dir, wanted_paths):
    """True if any wanted path is at/under this pair's destination."""
    if wanted_paths is None:
        return True
    dest = _pair_dest(src, dest_dir).replace("\\", "/")
    for wanted in wanted_paths:
        w = wanted.replace("\\", "/")
        if w == dest or w.startswith(dest + "/"):
            return True
    return False


# ---------------------------------------------------------------------------
# Atomic file copy from the cache
# ---------------------------------------------------------------------------

def _copy_atomic(src_path, dest_path):
    dest_dir = os.path.dirname(os.path.abspath(dest_path))
    os.makedirs(dest_dir, exist_ok=True)
    fd, tmp = tempfile.mkstemp(dir=dest_dir, prefix=".q3v-", suffix=".tmp")
    try:
        with os.fdopen(fd, "wb") as out, open(src_path, "rb") as inp:
            shutil.copyfileobj(inp, out, length=256 * 1024)
            out.flush()
            try:
                os.fsync(out.fileno())
            except OSError:
                pass
        os.replace(tmp, dest_path)
    except BaseException:
        try:
            os.remove(tmp)
        except OSError:
            pass
        raise
    return dest_path


def fetch_to(url, dest_path, *, skip=True, progress_cb=None, cancel_event=None):
    """Ensure *url* is cached, then atomically copy it to *dest_path*."""
    asset = download_cache.ensure_asset(
        furl(url),
        progress_cb=progress_cb,
        cancel_event=cancel_event,
        fresh=not skip,
    )
    os.makedirs(os.path.dirname(os.path.abspath(dest_path)), exist_ok=True)
    return _copy_atomic(asset, dest_path)


# ---------------------------------------------------------------------------
# Archive extraction (streaming, wanted-only, zip-slip safe)
# ---------------------------------------------------------------------------

def _safe_dest(dest_root, rel_path):
    """Join *rel_path* under *dest_root*, rejecting escapes."""
    root = os.path.abspath(dest_root)
    dest = os.path.abspath(os.path.join(root, rel_path))
    if dest != root and not dest.startswith(root + os.sep):
        raise download_cache.DownloadError(f"unsafe path in archive: {rel_path!r}")
    return dest


def extract_archive(asset_path, pairs, wanted_paths=None, cancel_event=None):
    """Extract *pairs* [(src, dest_dir)] from the zip at *asset_path*.

    Returns the list of installed destination paths (normalized).
    Only members covered by *pairs* (and *wanted_paths*, if given) are
    read from the archive at all.
    """
    installed = []
    with zipfile.ZipFile(asset_path, "r") as zf:
        names = zf.namelist()
        for src, dest_dir in pairs:
            if cancel_event is not None and cancel_event.is_set():
                raise download_cache.DownloadCancelled("download cancelled")
            if not _pair_needed(src, dest_dir, wanted_paths):
                continue

            src_norm = src.replace("\\", "/").strip("/")
            base = os.path.basename(src_norm)
            members = [
                m for m in names
                if m == src_norm or m.startswith(src_norm + "/")
            ]
            if not members:
                raise FileNotFoundError(f"{src} not found in archive {asset_path}")

            is_dir = src_norm not in names  # src is a directory prefix
            for member in members:
                if member.endswith("/"):
                    continue
                if is_dir:
                    rel = member[len(src_norm) + 1:]
                    dest_root = os.path.join(dest_dir, base)
                else:
                    rel = base
                    dest_root = dest_dir
                dest_path = _safe_dest(dest_root, rel)
                dest_norm = os.path.normpath(dest_path).replace("\\", "/")
                if wanted_paths is not None and dest_norm not in wanted_paths:
                    continue

                os.makedirs(os.path.dirname(dest_path), exist_ok=True)
                fd, tmp = tempfile.mkstemp(
                    dir=os.path.dirname(dest_path), prefix=".q3v-", suffix=".tmp"
                )
                try:
                    with os.fdopen(fd, "wb") as out, zf.open(member, "r") as inp:
                        shutil.copyfileobj(inp, out, length=256 * 1024)
                        out.flush()
                        try:
                            os.fsync(out.fileno())
                        except OSError:
                            pass
                    os.replace(tmp, dest_path)
                except BaseException:
                    try:
                        os.remove(tmp)
                    except OSError:
                        pass
                    raise
                installed.append(dest_norm)
    return installed


def count_archive_files(asset_path, pairs):
    """How many files *pairs* [(src, dest_dir)] would install from the
    zip at *asset_path* (non-directory members matching each src).

    Used to predict a mod's manifest size (hence its priority) before
    installing it.  Raises if the archive cannot be opened.
    """
    total = 0
    with zipfile.ZipFile(asset_path, "r") as zf:
        names = [n for n in zf.namelist() if not n.endswith("/")]
        for src, _dest in pairs:
            src_norm = src.replace("\\", "/").strip("/")
            total += sum(
                1 for m in names
                if m == src_norm or m.startswith(src_norm + "/")
            )
    return total


# ---------------------------------------------------------------------------
# Parallel .dconf download/install
# ---------------------------------------------------------------------------

class ProgressAggregator:
    """Combine per-entry byte progress into one overall progress.

    ``callback_for(i)`` returns a ``(downloaded, total)`` callback for
    entry *i* (the signature ``download_cache`` uses); ``entry_done(i)``
    marks it complete.  The outer callback receives
    ``(completed + sum(in-flight fractions), total_entries)`` -- a
    single monotonic scale, so a progress bar fed from it never jumps
    backwards when parallel downloads interleave.
    """

    def __init__(self, total_entries, progress_cb):
        self._cb = progress_cb
        self._total = max(1, int(total_entries))
        self._lock = threading.Lock()
        self._fractions = {}   # idx -> 0..1 in-flight fraction
        self._completed = set()

    def callback_for(self, idx):
        def cb(downloaded, total):
            if not total:
                return
            with self._lock:
                self._fractions[idx] = min(1.0, max(0.0, downloaded / total))
                self._emit_locked()
        return cb

    def entry_done(self, idx):
        with self._lock:
            self._fractions.pop(idx, None)
            self._completed.add(idx)
            self._emit_locked()

    def _emit_locked(self):
        if self._cb is None:
            return
        current = len(self._completed) + sum(self._fractions.values())
        try:
            self._cb(current, self._total)
        except Exception:
            pass


def _install_file_entry(entry, skip, progress_cb, cancel_event):
    asset = download_cache.ensure_asset(
        furl(entry.url),
        progress_cb=progress_cb,
        cancel_event=cancel_event,
        fresh=not skip,
    )
    dest = entry.dest_path
    os.makedirs(entry.dest_dir, exist_ok=True)
    _copy_atomic(asset, dest)
    return [os.path.normpath(dest).replace("\\", "/")]


def _install_archive_entry(entry, skip, wanted_paths, progress_cb, cancel_event):
    pairs = [
        (src, dest) for src, dest in entry.pairs
        if _pair_needed(src, dest, wanted_paths)
    ]
    if not pairs:
        return []
    asset = download_cache.ensure_asset(
        furl(entry.url),
        progress_cb=progress_cb,
        cancel_event=cancel_event,
        fresh=not skip,
    )
    return extract_archive(asset, pairs, wanted_paths, cancel_event)


def download(conf_file, skip=False, wanted_paths=None, progress_cb=None,
             cancel_event=None, max_workers=DEFAULT_WORKERS, log_cb=None):
    """Install everything in *conf_file* (``.dconf``), in parallel.

    ``wanted_paths``: if given (set of normalized destination paths),
    only entries producing at least one of those paths are processed --
    the rest cost no network and no disk work.  Returns the flat list of
    installed destination paths, in .dconf order.

    Raises on failure (after attempting all entries); callers decide
    whether partial installs are acceptable.  ``skip=True`` reuses the
    download cache aggressively; ``skip=False`` revalidates with HEAD
    (still only re-downloading what actually changed).
    """
    entries = parse_dconf(conf_file)

    # Pre-filter by wanted_paths (no network for skipped entries).
    plan = []
    for entry in entries:
        if isinstance(entry, FileEntry):
            dest = entry.dest_path.replace("\\", "/")
            if wanted_paths is not None and dest not in wanted_paths:
                continue
            plan.append(entry)
        else:
            if not any(_pair_needed(s, d, wanted_paths) for s, d in entry.pairs):
                if log_cb:
                    log_cb(f"[skip] {entry.name}: no files needed, skipping archive download")
                continue
            plan.append(entry)

    if not plan:
        return []

    results = [None] * len(plan)
    errors = []
    aggregator = ProgressAggregator(len(plan), progress_cb) if progress_cb else None

    def work(idx, entry):
        if cancel_event is not None and cancel_event.is_set():
            raise download_cache.DownloadCancelled("download cancelled")
        entry_cb = aggregator.callback_for(idx) if aggregator else None
        if isinstance(entry, FileEntry):
            installed = _install_file_entry(entry, skip, entry_cb, cancel_event)
        else:
            installed = _install_archive_entry(
                entry, skip, wanted_paths, entry_cb, cancel_event
            )
        if aggregator:
            aggregator.entry_done(idx)
        return installed

    if len(plan) == 1 or max_workers <= 1:
        for i, entry in enumerate(plan):
            try:
                results[i] = work(i, entry)
            except Exception as e:  # noqa: BLE001 - collected, re-raised below
                errors.append(e)
    else:
        with ThreadPoolExecutor(max_workers=max_workers) as ex:
            futures = [ex.submit(work, i, entry) for i, entry in enumerate(plan)]
            for i, fut in enumerate(futures):
                try:
                    results[i] = fut.result()
                except Exception as e:  # noqa: BLE001
                    errors.append(e)

    if errors:
        first = errors[0]
        if log_cb:
            log_cb(f"[error] download of {conf_file} failed: {first}")
        raise first

    installed_all = []
    for part in results:
        if part:
            installed_all.extend(part)
    return installed_all


# ---------------------------------------------------------------------------
# Compatibility shims (old signatures / return-None-on-failure contract)
# ---------------------------------------------------------------------------

def downloader(file_url, file_path, file_name, skip=False, max_attempts=3,
               progress_cb=None, cancel_event=None):
    """Download *file_url* to ``file_path/file_name`` via the cache.

    Compat shim: returns the destination path, or None on failure
    (the old implementation's contract).  New code should prefer
    :func:`download_cache.ensure_asset` / :func:`fetch_to` and handle
    :class:`download_cache.DownloadError` explicitly.
    """
    dest = os.path.join(file_path, file_name)
    try:
        print('[info] Downloading {}'.format(file_name))
        asset = download_cache.ensure_asset(
            furl(file_url),
            progress_cb=progress_cb,
            cancel_event=cancel_event,
            max_attempts=max_attempts,
            fresh=not skip,
        )
        os.makedirs(file_path, exist_ok=True)
        _copy_atomic(asset, dest)
        print('[info] Downloaded successfully')
        return dest
    except Exception as e:  # noqa: BLE001 - compat contract
        print('[warning] Failed to download {}: {}'.format(file_name, e))
        caption()
        return None


def unziper(file_url, name, file_paths=[], skip=False, wanted_paths=None,
            cancel_event=None):
    """Extract *file_paths* [(src, dest_dir)] from the archive at *file_url*.

    Compat shim over :func:`extract_archive` (no shared temp dir, no
    whole-archive extraction, cache-backed download).
    """
    if wanted_paths is not None:
        file_paths = [
            fp for fp in file_paths
            if _pair_needed(fp[0], fp[1], wanted_paths)
        ]
        if not file_paths:
            print('[skip] {}: no files needed, skipping archive download'.format(name))
            return []
    asset = download_cache.ensure_asset(furl(file_url), fresh=not skip, cancel_event=cancel_event)
    return extract_archive(asset, list(file_paths), wanted_paths, cancel_event)


if __name__ == "__main__":
    import sys

    download_conf = sys.argv[1]
    s = len(sys.argv) >= 3 and sys.argv[2] == "skip"
    print(download(download_conf, skip=s))
