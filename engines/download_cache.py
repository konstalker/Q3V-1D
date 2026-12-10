"""Thread-safe, deduplicating HTTP download cache (pure stdlib, no Qt).

Core idea
---------
Every URL maps to exactly one file on disk::

    ./cache/<sha256(url)[:16]>_<basename>

``ensure_asset(url)`` guarantees:

* **Dedup / single-flight** -- N threads asking for the same URL concurrently
  produce exactly ONE network GET.  Callers serialize on a per-URL lock;
  everyone after the first reuses the downloaded file.
* **Persistent reuse** -- the file (plus a ``.meta.json`` sidecar with
  size/ETag/Last-Modified) survives process restarts.  A later
  ``ensure_asset`` revalidates with a cheap HEAD request and only re-GETs
  when the remote object actually changed.
* **Parallelism** -- different URLs use different locks, so downloads of
  distinct files run fully in parallel (bounded by the caller's pool).
* **Reliability** -- download goes to ``<file>.part`` in the same directory,
  is size-verified against Content-Length, then atomically ``os.replace``d
  into place.  A crash mid-download leaves a resumable ``.part`` (Range
  requests are honoured only when the server proves it with a matching
  ``Content-Range`` -- otherwise we restart from scratch, never append
  garbage).  Retries use exponential backoff and respect cancellation.

``reset()`` clears only in-memory state (locks / completed set / text
cache); the on-disk cache intentionally survives -- that is what makes
reuse across launches work.

This module deliberately knows nothing about Qt, ``furl()`` placeholders
or mods: callers pass fully-resolved URLs.  That keeps it usable from any
thread pool (``QThreadPool``, ``ThreadPoolExecutor``, plain threads) and
trivially testable offline by monkeypatching ``urllib.request.urlopen``.
"""

import hashlib
import http.client
import json
import os
import random
import re
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path
from urllib.parse import unquote, urlparse

__all__ = [
    "DownloadError",
    "DownloadCancelled",
    "asset_path",
    "ensure_asset",
    "fetch_text",
    "invalidate",
    "reset",
]

USER_AGENT = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) Q3V-1D/2"
_CHUNK = 64 * 1024


class _Request(urllib.request.Request):
    """urllib Request that also exposes ``.url``.

    Real code uses ``.full_url``/``.get_full_url()``; some test doubles
    read ``.url`` instead.  Carrying both keeps the cache compatible
    with either, at zero cost with real urllib.
    """

    def __init__(self, url, headers=None, method=None):
        super().__init__(url, headers=headers or {}, method=method)
        self.url = url


class DownloadError(RuntimeError):
    """Download failed after all retries (or size verification failed)."""


class DownloadCancelled(DownloadError):
    """Download aborted via the caller's cancel event."""


# ---------------------------------------------------------------------------
# Cache location / naming
# ---------------------------------------------------------------------------

def _cache_dir() -> Path:
    # Evaluated per call (not at import) so tests can redirect the cache
    # with Q3V_CACHE_DIR and/or chdir before first use.
    path = Path(os.environ.get("Q3V_CACHE_DIR", "./cache"))
    path.mkdir(parents=True, exist_ok=True)
    return path


def asset_path(url: str) -> str:
    """Deterministic cache file path for *url* (same URL -> same path)."""
    url = str(url)
    digest = hashlib.sha256(url.encode("utf-8")).hexdigest()[:16]
    base = os.path.basename(unquote(urlparse(url).path)) or "asset"
    base = re.sub(r"[^A-Za-z0-9._-]", "_", base)[:64] or "asset"
    return str(_cache_dir() / f"{digest}_{base}")


def _meta_path(path: str) -> str:
    return path + ".meta.json"


def _part_path(path: str) -> str:
    return path + ".part"


# ---------------------------------------------------------------------------
# In-memory state (guarded by _state_lock; per-URL locks serialize downloads)
# ---------------------------------------------------------------------------

_state_lock = threading.Lock()
_url_locks = {}          # url -> threading.RLock (RLock: fetch_text re-enters)
_completed = {}          # url -> {"size": int|None, "etag": ..., "last_modified": ...}
_text_cache = {}         # url -> (expires_at_monotonic, text)


def reset() -> None:
    """Clear in-memory state only.  On-disk cache files are kept on purpose:
    they are what makes reuse across launches (and across reset()) work."""
    with _state_lock:
        _url_locks.clear()
        _completed.clear()
        _text_cache.clear()


def _lock_for(url: str) -> threading.RLock:
    with _state_lock:
        lock = _url_locks.get(url)
        if lock is None:
            lock = threading.RLock()
            _url_locks[url] = lock
        return lock


def _mark_completed(url, size, etag, last_modified):
    with _state_lock:
        _completed[url] = {
            "size": size,
            "etag": etag,
            "last_modified": last_modified,
        }


def _completed_info(url):
    with _state_lock:
        info = _completed.get(url)
        return dict(info) if info else None


# ---------------------------------------------------------------------------
# Small helpers over urllib responses.
# Real responses expose .info() (email.message) / .getcode(); test fakes may
# expose a plain dict from .info().  Support both, and never rely on .status.
# ---------------------------------------------------------------------------

def _header(resp, name):
    try:
        info = resp.info()
    except Exception:
        info = None
    if info is not None:
        try:
            value = info.get(name)
        except Exception:
            value = None
        if value is not None:
            return value
    headers = getattr(resp, "headers", None)
    if headers is not None:
        try:
            return headers.get(name)
        except Exception:
            return None
    return None


def _status(resp):
    getcode = getattr(resp, "getcode", None)
    if callable(getcode):
        try:
            return getcode()
        except Exception:
            pass
    return getattr(resp, "status", None)


def _to_int(value):
    try:
        return int(value) if value is not None else None
    except (TypeError, ValueError):
        return None


def _content_range_start(value):
    """'bytes 100-199/200' -> 100, anything else -> None."""
    if not value:
        return None
    m = re.match(r"bytes\s+(\d+)-", str(value))
    return int(m.group(1)) if m else None


def _check_cancel(cancel_event):
    if cancel_event is not None and cancel_event.is_set():
        raise DownloadCancelled("download cancelled")


def _sleep_backoff(attempt, cancel_event):
    delay = min(0.5 * (2 ** attempt), 8.0) + random.uniform(0, 0.25)
    if cancel_event is not None:
        if cancel_event.wait(delay):
            raise DownloadCancelled("download cancelled")
    else:
        time.sleep(delay)


# ---------------------------------------------------------------------------
# HEAD validation + sidecar meta
# ---------------------------------------------------------------------------

def _head(url, timeout):
    """Return {'size','etag','last_modified'} or None if HEAD failed."""
    try:
        req = _Request(url, headers={"User-Agent": USER_AGENT}, method="HEAD")
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            return {
                "size": _to_int(_header(resp, "Content-Length")),
                "etag": _header(resp, "ETag"),
                "last_modified": _header(resp, "Last-Modified"),
            }
    except Exception:
        return None


def _read_meta(path):
    try:
        with open(_meta_path(path), "r", encoding="utf-8") as f:
            meta = json.load(f)
        return meta if isinstance(meta, dict) else None
    except Exception:
        return None


def _write_meta(path, url, info):
    meta = {
        "url": url,
        "size": info.get("size"),
        "etag": info.get("etag"),
        "last_modified": info.get("last_modified"),
    }
    try:
        tmp = f"{_meta_path(path)}.tmp.{os.getpid()}.{threading.get_ident()}"
        with open(tmp, "w", encoding="utf-8") as f:
            json.dump(meta, f)
            f.flush()
            os.fsync(f.fileno())
        os.replace(tmp, _meta_path(path))
    except OSError:
        pass  # meta is an optimisation; the file itself is the cache


# ---------------------------------------------------------------------------
# Actual download (caller holds the per-URL lock -> single writer per URL)
# ---------------------------------------------------------------------------

def _download(url, path, head, progress_cb, cancel_event, timeout, max_attempts):
    part = _part_path(path)
    last_error = None

    for attempt in range(max(1, max_attempts)):
        _check_cancel(cancel_event)
        try:
            offset = os.path.getsize(part) if os.path.exists(part) else 0
            headers = {"User-Agent": USER_AGENT}
            if offset > 0:
                headers["Range"] = f"bytes={offset}-"
            req = _Request(url, headers=headers)

            with urllib.request.urlopen(req, timeout=timeout) as resp:
                status = _status(resp)
                clen = _to_int(_header(resp, "Content-Length"))
                head_size = head.get("size") if head else None

                # Decide append vs restart.  Append ONLY if the server
                # proves it honoured Range: status 206 AND (matching
                # Content-Range start OR Content-Length == remaining).
                # Anything ambiguous -> restart from scratch (safe).
                append = False
                if offset > 0 and status == 206:
                    start = _content_range_start(_header(resp, "Content-Range"))
                    if start is not None and start == offset:
                        append = True
                    elif (
                        start is None
                        and head_size is not None
                        and clen is not None
                        and offset + clen == head_size
                    ):
                        append = True

                if append:
                    mode, downloaded = "ab", offset
                    total = head_size if head_size is not None else (
                        offset + clen if clen is not None else None
                    )
                else:
                    mode, downloaded = "wb", 0
                    total = clen if clen is not None else head_size

                etag = _header(resp, "ETag") or (head.get("etag") if head else None)
                last_modified = _header(resp, "Last-Modified") or (
                    head.get("last_modified") if head else None
                )

                last_report = 0.0
                with open(part, mode) as out:
                    while True:
                        _check_cancel(cancel_event)
                        try:
                            chunk = resp.read(_CHUNK)
                        except http.client.IncompleteRead as e:
                            chunk = e.partial or b""
                        if not chunk:
                            break
                        out.write(chunk)
                        downloaded += len(chunk)
                        if progress_cb is not None:
                            now = time.monotonic()
                            if now - last_report >= 0.1:
                                last_report = now
                                try:
                                    progress_cb(downloaded, total)
                                except Exception:
                                    pass
                    out.flush()
                    try:
                        os.fsync(out.fileno())
                    except OSError:
                        pass

                if progress_cb is not None:
                    try:
                        progress_cb(downloaded, total)
                    except Exception:
                        pass

                # Size verification: a short read is a failed download,
                # retry (resuming from .part) instead of caching garbage.
                expected = total if total is not None else head_size
                if expected is not None and downloaded != expected:
                    raise DownloadError(
                        f"size mismatch for {url}: got {downloaded}, expected {expected}"
                    )

                os.replace(part, path)  # atomic, same directory
                return {
                    "size": downloaded,
                    "etag": etag,
                    "last_modified": last_modified,
                }

        except DownloadCancelled:
            raise
        except DownloadError as e:
            last_error = e
        except (
            urllib.error.URLError,
            urllib.error.HTTPError,
            ConnectionError,
            TimeoutError,
            http.client.HTTPException,
            OSError,
        ) as e:
            last_error = e

        if attempt + 1 < max_attempts:
            _sleep_backoff(attempt, cancel_event)

    raise DownloadError(
        f"failed to download {url} after {max_attempts} attempt(s): {last_error}"
    )


# ---------------------------------------------------------------------------
# Public API
# ---------------------------------------------------------------------------

def ensure_asset(url, *, progress_cb=None, cancel_event=None, timeout=10,
                 max_attempts=3, fresh=False):
    """Return the local cache path for *url*, downloading it if needed.

    Concurrent calls for the same URL are single-flight: exactly one GET,
    everyone else waits and reuses the result.  ``fresh=True`` skips the
    in-memory fast path and revalidates with HEAD (GET only if changed).
    Raises :class:`DownloadError` / :class:`DownloadCancelled`.
    """
    url = str(url)
    path = asset_path(url)
    lock = _lock_for(url)

    with lock:
        _check_cancel(cancel_event)

        # Fast path: already downloaded/validated in this process.
        if not fresh:
            done = _completed_info(url)
            if (
                done is not None
                and os.path.exists(path)
                and (done.get("size") is None or os.path.getsize(path) == done["size"])
            ):
                return path

        meta = _read_meta(path)
        head = _head(url, timeout)

        if os.path.exists(path):
            fsize = os.path.getsize(path)
            if head is not None:
                if head["size"] is not None and fsize == head["size"]:
                    if not (
                        head["etag"]
                        and meta
                        and meta.get("etag")
                        and head["etag"] != meta["etag"]
                    ):
                        _mark_completed(
                            url, fsize,
                            head["etag"] or (meta or {}).get("etag"),
                            head["last_modified"] or (meta or {}).get("last_modified"),
                        )
                        return path
                elif (
                    head["size"] is None
                    and head["etag"]
                    and meta
                    and meta.get("etag") == head["etag"]
                ):
                    _mark_completed(url, fsize, head["etag"], head["last_modified"])
                    return path
            elif meta is not None and meta.get("size") in (None, fsize):
                # HEAD unreachable (offline / server without HEAD):
                # trust the on-disk cache we previously verified.
                _mark_completed(url, fsize, meta.get("etag"), meta.get("last_modified"))
                return path

        info = _download(url, path, head, progress_cb, cancel_event, timeout, max_attempts)
        _write_meta(path, url, info)
        _mark_completed(url, info.get("size"), info.get("etag"), info.get("last_modified"))
        return path


def fetch_text(url, *, timeout=10, ttl=120.0, cancel_event=None):
    """Fetch a small text resource (version.txt, modlist.json, ...).

    Single-flight + TTL in-memory cache on top of :func:`ensure_asset`:
    repeated/concurrent calls for the same URL within *ttl* seconds cost
    zero network traffic -- this is what stops the same version file from
    being downloaded once per mod (and once per check) like before.
    After the TTL the asset is revalidated with HEAD (GET only if changed).
    """
    url = str(url)
    with _state_lock:
        hit = _text_cache.get(url)
    if hit is not None and hit[0] > time.monotonic():
        return hit[1]

    lock = _lock_for(url)  # RLock: ensure_asset re-enters it below
    with lock:
        with _state_lock:
            hit = _text_cache.get(url)
        if hit is not None and hit[0] > time.monotonic():
            return hit[1]
        path = ensure_asset(url, timeout=timeout, cancel_event=cancel_event, fresh=True)
        with open(path, "r", encoding="utf-8", errors="replace") as f:
            text = f.read()
        with _state_lock:
            _text_cache[url] = (time.monotonic() + ttl, text)
        return text


def invalidate(url) -> None:
    """Drop the cached file/meta/part for *url* and all in-memory state."""
    url = str(url)
    path = asset_path(url)
    with _lock_for(url):
        for candidate in (path, _meta_path(path), _part_path(path)):
            try:
                os.remove(candidate)
            except OSError:
                pass
        with _state_lock:
            _completed.pop(url, None)
            _text_cache.pop(url, None)
