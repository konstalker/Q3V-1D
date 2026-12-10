"""End-to-end offline test: install base+kon (overlapping file), remove
kon -> base's copy of the shared file is restored from cache; remove
base -> files are deleted.  Runs in a temp workspace with a fake network
and a throwaway bmod store (the real mod_tree is never touched).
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
import upd_tools  # noqa: E402
from bmods_tools import bmod  # noqa: E402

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


class TestInstallRemoveOffline(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls._root = tempfile.mkdtemp(prefix="q3v-install-test-")
        cls._engines = os.path.join(cls._root, "engines")
        cls._osp = os.path.join(cls._root, "baseq3", "mods", "osp")
        mod_tree = os.path.join(cls._engines, "mod_tree")
        os.makedirs(mod_tree)
        os.makedirs(os.path.join(cls._engines, "download_confs"))
        os.makedirs(cls._osp)
        with open(os.path.join(cls._root, "version"), "w") as f:
            f.write("v1.0")
        with open(os.path.join(cls._root, "sversion"), "w") as f:
            f.write("v1.1")
        with open(os.path.join(mod_tree, "branch.txt"), "w") as f:
            f.write("main\nmain\nhttps://example/\nlinux\n")
        with open(os.path.join(mod_tree, "main.bmod"), "w") as f:
            f.write("")

        _bodies["https://example/base.zip"] = _make_zip({
            "shared.pk3": b"BASE", "baseonly.pk3": b"BASEONLY",
        })
        _bodies["https://example/kon.zip"] = _make_zip({"shared.pk3": b"KON"})
        _bodies["https://example/base.dconf"] = (
            f"a;base.zip;https://example/base.zip;"
            f"shared.pk3;{cls._osp}/;baseonly.pk3;{cls._osp}/\n"
        ).encode()
        _bodies["https://example/kon.dconf"] = (
            f"a;kon.zip;https://example/kon.zip;shared.pk3;{cls._osp}/\n"
        ).encode()

        cls._old_env = os.environ.get("Q3V_CACHE_DIR")
        os.environ["Q3V_CACHE_DIR"] = os.path.join(cls._root, "cache")
        cls._old_urlopen = urllib.request.urlopen
        urllib.request.urlopen = _fake_urlopen
        cls._old_cwd = os.getcwd()
        cls._old_store = upd_tools.bmod_conf

    @classmethod
    def tearDownClass(cls):
        upd_tools.bmod_conf = cls._old_store
        os.chdir(cls._old_cwd)
        urllib.request.urlopen = cls._old_urlopen
        if cls._old_env is None:
            os.environ.pop("Q3V_CACHE_DIR", None)
        else:
            os.environ["Q3V_CACHE_DIR"] = cls._old_env

    def setUp(self):
        os.chdir(self._engines)
        download_cache.reset()
        _counters.clear()
        shutil.rmtree(os.environ["Q3V_CACHE_DIR"], ignore_errors=True)
        for fname in os.listdir(self._osp):
            os.remove(os.path.join(self._osp, fname))
        self.store = bmod(base_dir=self._engines)
        upd_tools.bmod_conf = self.store
        self.modlist = {
            "baseMod": {"version_type": "version", "version": "v1",
                        "link": "https://example/base.dconf", "tag": "base",
                        "description": "x", "author": "x"},
            "konMod": {"version_type": "version", "version": "v1",
                       "link": "https://example/kon.dconf", "tag": "kon",
                       "description": "x", "author": "x"},
        }

    def _read(self, name):
        with open(os.path.join(self._osp, name), "rb") as f:
            return f.read()

    def test_install_overlap_remove_restores_lower(self):
        upd_tools.update("baseMod", modlist=self.modlist)
        upd_tools.update("konMod", modlist=self.modlist)
        self.assertEqual(self._read("shared.pk3"), b"KON")
        self.assertEqual(self._read("baseonly.pk3"), b"BASEONLY")
        self.assertEqual(_counters["https://example/base.zip"], 1)
        self.assertEqual(_counters["https://example/kon.zip"], 1)

        upd_tools.remove("konMod", modlist=self.modlist)
        self.assertEqual(self._read("shared.pk3"), b"BASE")  # restored
        self.assertNotIn("konMod", self.store)
        # Restore came from cache: no new GET for base.zip.
        self.assertEqual(_counters["https://example/base.zip"], 1)

        upd_tools.remove("baseMod", modlist=self.modlist)
        self.assertFalse(os.path.exists(os.path.join(self._osp, "shared.pk3")))
        self.assertFalse(os.path.exists(os.path.join(self._osp, "baseonly.pk3")))
        self.assertEqual(self.store.mod_list(), [])

    def test_autoupdate_applies_big_first_small_last(self):
        # Install both at v1, then bump the modlist to v2: autoupdate must
        # apply the bigger mod (baseMod, 2 files) BEFORE the smaller one
        # (konMod, 1 file = higher priority), so konMod's shared.pk3 wins.
        upd_tools.update("baseMod", modlist=self.modlist)
        upd_tools.update("konMod", modlist=self.modlist)
        v2 = {k: dict(v, version="v2") for k, v in self.modlist.items()}
        logs = []
        upd_tools.autoupdate(modlist=v2, log_cb=logs.append)
        self.assertEqual(self._read("shared.pk3"), b"KON")
        self.assertEqual(self.store["baseMod"], "v2")
        self.assertEqual(self.store["konMod"], "v2")
        joined = "\n".join(logs)
        self.assertLess(
            joined.index("Updating baseMod"), joined.index("Updating konMod")
        )

    def test_install_lower_after_higher_reapplies_higher(self):
        upd_tools.update("konMod", modlist=self.modlist)
        upd_tools.update("baseMod", modlist=self.modlist)
        # baseMod (lower) installed last must not clobber konMod's file:
        # _reapply_higher_priority restores kon's shared.pk3 from cache.
        self.assertEqual(self._read("shared.pk3"), b"KON")
        self.assertEqual(_counters["https://example/kon.zip"], 1)


if __name__ == "__main__":
    unittest.main()
