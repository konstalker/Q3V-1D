"""Offline tests for download_tools: dedup across mods, wanted_paths,
parallel entries, zip-slip protection.  Network is faked in memory.
"""

import io
import os
import shutil
import sys
import tempfile
import threading
import unittest
import urllib.request
import zipfile

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), ".."))

import download_cache  # noqa: E402
import download_tools as dt  # noqa: E402

_counters = {}
_counter_lock = threading.Lock()
_bodies = {}


def _make_zip(members):
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as zf:
        for name, data in members.items():
            zf.writestr(name, data)
    return buf.getvalue()


class _Resp:
    def __init__(self, url, method):
        self.url = url
        self.method = method
        self._body = _bodies[url]
        self._pos = 0

    def get_method(self):
        return self.method

    def info(self):
        return {"Content-Length": str(len(self._body))}

    def getcode(self):
        return 200

    def read(self, n=b""):
        if self.method == "HEAD":
            return b""
        if self._pos >= len(self._body):
            return b""
        chunk = self._body[self._pos:self._pos + (n or len(self._body))]
        self._pos += len(chunk)
        return chunk


class _CM:
    def __init__(self, resp):
        self.resp = resp

    def __enter__(self):
        if self.resp.method == "GET":
            with _counter_lock:
                _counters[self.resp.url] = _counters.get(self.resp.url, 0) + 1
        return self.resp

    def __exit__(self, *a):
        return False


def _fake_urlopen(req=None, headers=None, method="GET", timeout=5):
    if isinstance(req, str):
        url, mth = req, method
    else:
        url = getattr(req, "full_url", None) or getattr(req, "url", "") or ""
        try:
            mth = req.get_method()
        except Exception:
            mth = method
    return _CM(_Resp(url, mth))


class TestDownloadToolsOffline(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls._tmp = tempfile.mkdtemp(prefix="q3v-dt-test-")
        cls._old_env = os.environ.get("Q3V_CACHE_DIR")
        os.environ["Q3V_CACHE_DIR"] = os.path.join(cls._tmp, "cache")
        cls._old_urlopen = urllib.request.urlopen
        urllib.request.urlopen = _fake_urlopen

        _bodies["http://x/shared.zip"] = _make_zip({
            "pak.pk3": b"PAKDATA",
            "models/weapon.md3": b"WEAPON",
            "models/extra.md3": b"EXTRA",
            "readme.txt": b"README",
        })
        _bodies["http://x/same.txt"] = b"SHARED-FILE"
        _bodies["http://x/evil.zip"] = _make_zip({
            "models/../../evil.txt": b"EVIL",
            "models/ok.txt": b"OK",
        })

    @classmethod
    def tearDownClass(cls):
        urllib.request.urlopen = cls._old_urlopen
        if cls._old_env is None:
            os.environ.pop("Q3V_CACHE_DIR", None)
        else:
            os.environ["Q3V_CACHE_DIR"] = cls._old_env

    def setUp(self):
        download_cache.reset()
        _counters.clear()
        shutil.rmtree(os.environ["Q3V_CACHE_DIR"], ignore_errors=True)
        self.work = tempfile.mkdtemp(dir=self._tmp, prefix="case-")

    def _write_dconf(self, name, text):
        path = os.path.join(self.work, name)
        with open(path, "w") as f:
            f.write(text)
        return path

    def test_shared_archive_and_file_fetched_once_across_mods(self):
        d1 = os.path.join(self.work, "dest1")
        d2 = os.path.join(self.work, "dest2")
        conf1 = self._write_dconf("mod1.dconf",
            f"a;shared.zip;http://x/shared.zip;pak.pk3;{d1}/;models;{d1}/\n"
            f"f;same.txt;http://x/same.txt;{d1}/\n")
        conf2 = self._write_dconf("mod2.dconf",
            f"a;shared.zip;http://x/shared.zip;pak.pk3;{d2}/\n"
            f"f;same.txt;http://x/same.txt;{d2}/\n")

        dt.download(conf1, skip=True)
        dt.download(conf2, skip=True)

        self.assertEqual(_counters["http://x/shared.zip"], 1)
        self.assertEqual(_counters["http://x/same.txt"], 1)
        for dest in (d1, d2):
            with open(os.path.join(dest, "pak.pk3"), "rb") as f:
                self.assertEqual(f.read(), b"PAKDATA")
            with open(os.path.join(dest, "same.txt"), "rb") as f:
                self.assertEqual(f.read(), b"SHARED-FILE")
        # directory pair: cp -r semantics -> dest1/models/...
        with open(os.path.join(d1, "models", "weapon.md3"), "rb") as f:
            self.assertEqual(f.read(), b"WEAPON")
        # unlisted members are not extracted
        self.assertFalse(os.path.exists(os.path.join(d1, "readme.txt")))

    def test_wanted_paths_filters_without_network(self):
        d1 = os.path.join(self.work, "dest1")
        conf = self._write_dconf("mod.dconf",
            f"a;shared.zip;http://x/shared.zip;pak.pk3;{d1}/;models;{d1}/\n")
        wanted = {os.path.normpath(os.path.join(d1, "pak.pk3")).replace("\\", "/")}
        installed = dt.download(conf, skip=True, wanted_paths=wanted)
        self.assertEqual(installed, [os.path.normpath(os.path.join(d1, "pak.pk3")).replace("\\", "/")])
        self.assertFalse(os.path.exists(os.path.join(d1, "models", "weapon.md3")))

        # Nothing wanted -> archive not downloaded at all.
        download_cache.reset()
        _counters.clear()
        installed = dt.download(conf, skip=True, wanted_paths=set())
        self.assertEqual(installed, [])
        self.assertEqual(_counters.get("http://x/shared.zip", 0), 0)

    def test_zip_slip_rejected(self):
        d1 = os.path.join(self.work, "dest1")
        conf = self._write_dconf("evil.dconf",
            f"a;evil.zip;http://x/evil.zip;models;{d1}/\n")
        with self.assertRaises(download_cache.DownloadError):
            dt.download(conf, skip=True)
        self.assertFalse(os.path.exists(os.path.join(self.work, "evil.txt")))
        self.assertFalse(os.path.exists(os.path.join(d1, "evil.txt")))

    def test_progress_aggregator_monotonic(self):
        seen = []
        agg = dt.ProgressAggregator(3, lambda cur, tot: seen.append(cur))
        cb0, cb1 = agg.callback_for(0), agg.callback_for(1)
        cb0(50, 100)    # 0.5
        cb1(10, 100)    # +0.1 -> 0.6 (must not go backwards)
        agg.entry_done(0)   # 1 completed + 0.1 -> 1.1
        cb1(100, 100)   # -> 2.0
        agg.entry_done(1)   # -> 2.0
        agg.entry_done(2)   # -> 3.0
        self.assertEqual(seen, sorted(seen))
        self.assertEqual(seen[-1], 3)

    def test_count_archive_files(self):
        asset = download_cache.ensure_asset("http://x/shared.zip")
        self.assertEqual(dt.count_archive_files(asset, [("pak.pk3", "/tmp/")]), 1)
        self.assertEqual(dt.count_archive_files(asset, [("models", "/tmp/")]), 2)
        self.assertEqual(
            dt.count_archive_files(asset, [("pak.pk3", "/tmp/"), ("models", "/tmp/")]), 3
        )

    def test_parse_dconf(self):
        entries = dt.parse_dconf_text(
            "f;a.txt;http://x/a.txt;/tmp/\n"
            "a;z.zip;http://x/z.zip;one;/tmp/;two;/tmp2/\n"
            "\n"
        )
        self.assertEqual(len(entries), 2)
        self.assertIsInstance(entries[0], dt.FileEntry)
        self.assertIsInstance(entries[1], dt.ArchiveEntry)
        self.assertEqual(entries[1].pairs, [("one", "/tmp/"), ("two", "/tmp2/")])


if __name__ == "__main__":
    unittest.main()
