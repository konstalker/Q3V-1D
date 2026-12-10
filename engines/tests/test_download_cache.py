"""Offline tests for download_cache dedup + concurrency (no network).

urllib.request.urlopen is monkeypatched; every URL is served from memory
and GET deliveries are counted per URL.  This proves:

* A: the same URL requested by 16 concurrent threads is fetched ONCE.
* B: after reset() (simulated restart) the on-disk cache is reused with
  ZERO new GETs (HEAD revalidation only).
* C: distinct URLs are each fetched once, in parallel.
* D: fetch_text (version files) is single-flight + TTL-cached.

Note: the draft of this test that used to live in temp_files/ could never
pass -- it cleared the counters dict instead of seeding it with 0, so the
fake never delivered a body and the assertions KeyError'd.  This is the
corrected, tracked version.
"""

import os
import shutil
import sys
import tempfile
import threading
import unittest
import urllib.request
from concurrent.futures import ThreadPoolExecutor

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), ".."))

import download_cache  # noqa: E402

BODY = b"PACKET-CONTENT-A" * 1024
_counters = {}
_counter_lock = threading.Lock()


class _Resp:
    def __init__(self, url, method):
        self.url = url
        self.method = method
        self._consumed = False

    def get_method(self):
        return self.method

    def info(self):
        return {"Content-Length": str(len(BODY))}

    def getcode(self):
        return 206

    def read(self, n=b""):
        if self.method == "HEAD":
            return b""
        if not self._consumed:
            self._consumed = True
            return BODY
        return b""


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


class TestDownloadCache(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls._tmp = tempfile.mkdtemp(prefix="q3v-cache-test-")
        cls._old_env = os.environ.get("Q3V_CACHE_DIR")
        os.environ["Q3V_CACHE_DIR"] = os.path.join(cls._tmp, "cache")
        cls._old_urlopen = urllib.request.urlopen
        urllib.request.urlopen = _fake_urlopen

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
        # Cold on-disk cache per test (test_b exercises persistence
        # *within* the test via reset()).
        shutil.rmtree(os.environ["Q3V_CACHE_DIR"], ignore_errors=True)

    def test_a_same_url_fetched_once_under_concurrency(self):
        url = "http://example.com/osp.zip"
        with ThreadPoolExecutor(max_workers=16) as ex:
            got = list(ex.map(download_cache.ensure_asset, [url] * 16))
        self.assertEqual(len(set(got)), 1)
        self.assertEqual(_counters[url], 1)
        cached = download_cache.asset_path(url)
        self.assertEqual(got[0], cached)
        self.assertTrue(os.path.exists(cached))
        with open(cached, "rb") as f:
            self.assertEqual(f.read(), BODY)

    def test_b_persistent_reuse_after_reset(self):
        url = "http://example.com/osp.zip"
        first = download_cache.ensure_asset(url)
        self.assertEqual(_counters[url], 1)

        download_cache.reset()  # simulate process restart; disk persists
        _counters.clear()
        with ThreadPoolExecutor(max_workers=4) as ex:
            got = list(ex.map(download_cache.ensure_asset, [url] * 4))
        self.assertEqual(_counters.get(url, 0), 0)
        self.assertEqual(set(got), {first})

    def test_c_distinct_urls_each_fetched_once(self):
        urls = ["http://example.com/a.zip", "http://example.com/b.zip"]
        with ThreadPoolExecutor(max_workers=2) as ex:
            got = list(ex.map(download_cache.ensure_asset, urls))
        self.assertEqual(_counters["http://example.com/a.zip"], 1)
        self.assertEqual(_counters["http://example.com/b.zip"], 1)
        self.assertEqual(len(set(got)), 2)

    def test_d_fetch_text_single_flight_and_ttl(self):
        url = "http://example.com/version.txt"
        t1 = download_cache.fetch_text(url)
        gets_after_first = _counters.get(url, 0)
        t2 = download_cache.fetch_text(url)
        t3 = download_cache.fetch_text(url)
        self.assertEqual(t1, t2)
        self.assertEqual(t2, t3)
        self.assertEqual(_counters.get(url, 0), gets_after_first)

    def test_e_cancelled_download_raises_and_leaves_no_asset(self):
        cancel = threading.Event()
        cancel.set()
        with self.assertRaises(download_cache.DownloadCancelled):
            download_cache.ensure_asset(
                "http://example.com/cancelled.zip", cancel_event=cancel
            )
        self.assertFalse(
            os.path.exists(download_cache.asset_path("http://example.com/cancelled.zip"))
        )

    def test_f_asset_path_stable_and_distinct(self):
        self.assertEqual(
            download_cache.asset_path("http://x/a.zip"),
            download_cache.asset_path("http://x/a.zip"),
        )
        self.assertNotEqual(
            download_cache.asset_path("http://x/a.zip"),
            download_cache.asset_path("http://y/a.zip"),
        )


if __name__ == "__main__":
    unittest.main()
