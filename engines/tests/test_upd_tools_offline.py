"""Offline tests for upd_tools caching/parallelism (fake network).

Proves the headline speed/dedup fixes against the *real* installed-mod
state (mod_tree/main.bmod: scripts, kon, oDFe, OSP2-BE, kon_conf):

* get_modlist() hits the network once per session, then serves memory.
* kon and kon_conf share one version URL -> fetched exactly once, even
  though get_version() is called for both and get_updates() runs again.
* get_updates() (parallel) reports all outdated mods.
"""

import json
import os
import shutil
import sys
import tempfile
import threading
import unittest
import urllib.request

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), ".."))
os.chdir(os.path.join(os.path.dirname(os.path.abspath(__file__)), ".."))

import download_cache  # noqa: E402
import upd_tools  # noqa: E402

_counters = {}
_counter_lock = threading.Lock()

MODLIST = {
    "scripts": {
        "version_type": "url",
        "version": "https://github.com/konstalker/Q3V-1D/raw/refs/heads/[CBRANCH]/sversion",
        "link": "[RURL]download_confs/scripts.dconf", "tag": "scripts",
        "description": "x", "author": "x",
    },
    "kon": {
        "version_type": "url",
        "version": "https://github.com/konstalker/Q3V-1D/raw/refs/heads/[CBRANCH]/version",
        "link": "[RURL]download_confs/kon.dconf", "tag": "compilation",
        "description": "x", "author": "x",
    },
    "kon_conf": {
        "version_type": "url",
        "version": "https://github.com/konstalker/Q3V-1D/raw/refs/heads/[CBRANCH]/version",
        "link": "[RURL]download_confs/kon_conf.dconf", "tag": "configs",
        "description": "x", "author": "x",
    },
    "OSP2-BE": {
        "version_type": "url",
        "version": "https://raw.githubusercontent.com/scoqx/osp2-be-web/refs/heads/main/assets/version.txt",
        "link": "[RURL]download_confs/osp2-be.dconf", "tag": "osp2",
        "description": "x", "author": "x",
    },
    "oDFe": {
        "version_type": "git",
        "version": "defrag-racing/oDFe",
        "link": "[RURL]download_confs/oDFe-[OS].dconf", "tag": "engine",
        "description": "x", "author": "x",
    },
}

INDEX_URL = "https://raw.githubusercontent.com/konstalker/V-1D_modlist/refs/heads/main/index.json"
VERSION_URL = "https://github.com/konstalker/Q3V-1D/raw/refs/heads/main/version"
SVERSION_URL = "https://github.com/konstalker/Q3V-1D/raw/refs/heads/main/sversion"
OSP_VERSION_URL = "https://raw.githubusercontent.com/scoqx/osp2-be-web/refs/heads/main/assets/version.txt"


def _body_for(url):
    if url == INDEX_URL:
        return json.dumps(MODLIST).encode()
    if url in (VERSION_URL, SVERSION_URL, OSP_VERSION_URL):
        return b"v9.99"
    if url == "https://api.github.com/repos/defrag-racing/oDFe/releases/latest":
        return json.dumps({"tag_name": "v1"}).encode()
    if url == "https://api.github.com/repos/defrag-racing/oDFe/commits/v1":
        return json.dumps({"sha": "abc123"}).encode()
    raise AssertionError(f"unexpected url in fake network: {url}")


class _Resp:
    def __init__(self, url, method):
        self.url = url
        self.method = method
        self._body = _body_for(url)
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


class TestUpdToolsOffline(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls._tmp = tempfile.mkdtemp(prefix="q3v-upd-test-")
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
        upd_tools.invalidate_modlist()
        upd_tools._git_hash_cache.clear()
        _counters.clear()
        shutil.rmtree(os.environ["Q3V_CACHE_DIR"], ignore_errors=True)

    def test_modlist_fetched_once_per_session(self):
        m1 = upd_tools.get_modlist()
        m2 = upd_tools.get_modlist()
        m3 = upd_tools.get_modlist()
        self.assertTrue(m1 and m2 and m3)
        self.assertEqual(_counters[INDEX_URL], 1)

    def test_shared_version_url_fetched_once(self):
        modlist = upd_tools.get_modlist()
        v_kon = upd_tools.get_version("kon", modlist)
        v_conf = upd_tools.get_version("kon_conf", modlist)
        v_kon_again = upd_tools.get_version("kon", modlist)
        self.assertEqual(v_kon, "v9.99")
        self.assertEqual(v_conf, "v9.99")
        self.assertEqual(v_kon_again, "v9.99")
        self.assertEqual(_counters[VERSION_URL], 1)

    def test_get_updates_parallel_and_deduped(self):
        updates = upd_tools.get_updates()
        self.assertEqual(
            set(updates), {"scripts", "kon", "kon_conf", "OSP2-BE", "oDFe"}
        )
        # Shared version URL: exactly one GET despite two mods + one check.
        self.assertEqual(_counters[VERSION_URL], 1)
        self.assertEqual(_counters[INDEX_URL], 1)
        # Second check in the same session: no new version GETs at all.
        upd_tools.get_updates()
        self.assertEqual(_counters[VERSION_URL], 1)

    def test_static_and_git_versions(self):
        modlist = upd_tools.get_modlist()
        self.assertEqual(upd_tools.get_version("oDFe", modlist), "abc123")
        self.assertEqual(upd_tools.get_version("oDFe", modlist), "abc123")
        # git hash cached: release endpoint hit once
        self.assertEqual(
            _counters["https://api.github.com/repos/defrag-racing/oDFe/releases/latest"], 1
        )


if __name__ == "__main__":
    unittest.main()
