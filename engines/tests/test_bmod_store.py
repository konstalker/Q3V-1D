"""Offline tests for the bmod store: atomic saves, delete_manifest fix,
thread-safety under concurrent mutation, ownership cache.
"""

import glob
import os
import sys
import tempfile
import threading
import unittest

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), ".."))

from bmods_tools import bmod  # noqa: E402


class TestBmodStore(unittest.TestCase):
    def setUp(self):
        self.root = tempfile.mkdtemp(prefix="q3v-bmod-test-")
        self.engines = os.path.join(self.root, "engines")
        mod_tree = os.path.join(self.engines, "mod_tree")
        os.makedirs(mod_tree)
        with open(os.path.join(self.root, "version"), "w") as f:
            f.write("v1.0")
        with open(os.path.join(self.root, "sversion"), "w") as f:
            f.write("v1.1")
        with open(os.path.join(mod_tree, "branch.txt"), "w") as f:
            f.write("main\nmain\nhttps://example/\nlinux\n")
        with open(os.path.join(mod_tree, "main.bmod"), "w") as f:
            f.write("core;scripts|$\nkon;kon|@\n")
        self.store = bmod(base_dir=self.engines)

    def test_load_resolves_placeholders(self):
        self.assertEqual(self.store["scripts"], "v1.1")
        self.assertEqual(self.store["kon"], "v1.0")
        self.assertEqual(self.store["missing"], "0")
        self.assertEqual(set(self.store.mod_list()), {"scripts", "kon"})

    def test_priority_by_file_count(self):
        # No tag_order: priority comes from manifest size alone.
        # More files -> lower priority; fewer files -> higher priority.
        self.store.save_manifest("kon", ["a.pk3"])
        self.store["base"] = ("v1", "base")
        self.store.save_manifest("base", ["a.pk3", "b.pk3", "c.pk3"])
        self.assertEqual(self.store.file_count("kon"), 1)
        self.assertEqual(self.store.file_count("base"), 3)
        self.assertGreater(self.store.priority_of("kon"), self.store.priority_of("base"))
        # Explicit predicted counts (not-yet-installed mods).
        self.assertGreater(
            self.store.priority_of("newsmall", file_count=1),
            self.store.priority_of("newbig", file_count=100),
        )
        # Tie-break is deterministic (name).
        self.assertEqual(
            self.store.priority_of("aaa", file_count=2),
            (-2, "aaa"),
        )
        # Ascending priority order: biggest first, smallest last.
        order = self.store.priority_order(
            ["kon", "base", "newbig"], {"newbig": 100}
        )
        self.assertEqual(order, ["newbig", "base", "kon"])

    def test_priority_ignores_tag_names(self):
        # A mod under a formerly "low" tag wins if it ships fewer files.
        self.store["big"] = ("v1", "kon")   # tag kon, but 5 files
        self.store.save_manifest("big", [f"f{i}.pk3" for i in range(5)] + ["shared.pk3"])
        self.store["small"] = ("v1", "base")  # tag base, only the shared file
        self.store.save_manifest("small", ["shared.pk3"])
        self.assertEqual(self.store.owner_of("shared.pk3")[0], "small")

    def test_save_roundtrip_and_no_tmp_leftovers(self):
        self.store["newmod"] = ("v2", "osp")
        self.store.save()
        again = bmod(base_dir=self.engines)
        self.assertEqual(again["newmod"], "v2")
        leftovers = glob.glob(os.path.join(self.engines, "mod_tree", ".*.tmp.*"))
        self.assertEqual(leftovers, [])

    def test_delete_manifest_removes_mod_everywhere(self):
        self.store.save_manifest("kon", ["baseq3/mods/osp/pak.pk3"])
        self.assertIn("kon", self.store)
        self.store.delete_manifest("kon")
        self.assertNotIn("kon", self.store)
        self.assertFalse(self.store.has_manifest("kon"))
        again = bmod(base_dir=self.engines)
        self.assertNotIn("kon", again)
        with open(os.path.join(self.engines, "mod_tree", "main.bmod")) as f:
            self.assertNotIn("kon|", f.read())

    def test_ownership_higher_priority_wins_and_cache_invalidates(self):
        self.store["base"] = ("v1", "base")
        self.store.save_manifest("base", ["baseq3/mods/osp/shared.pk3", "baseq3/mods/osp/base.pk3"])
        self.store.save_manifest("kon", ["baseq3/mods/osp/shared.pk3"])
        owner = self.store.owner_of("baseq3/mods/osp/shared.pk3")
        self.assertEqual(owner[0], "kon")  # fewer files (1 < 2) = higher priority
        self.store.delete_manifest("kon")
        owner = self.store.owner_of("baseq3/mods/osp/shared.pk3")
        self.assertEqual(owner[0], "base")

    def test_concurrent_mutation_is_safe(self):
        errors = []

        def worker(n):
            try:
                for i in range(20):
                    name = f"mod{n}"
                    self.store[name] = (f"v{i}", f"tag{n}")
                    self.store.save_manifest(name, [f"baseq3/mods/{name}/f{i}.pk3"])
                    self.store.save()
                    _ = self.store[name]
                    _ = self.store.priority_of(name)
            except Exception as e:  # noqa: BLE001
                errors.append(e)

        threads = [threading.Thread(target=worker, args=(n,)) for n in range(6)]
        for t in threads:
            t.start()
        for t in threads:
            t.join(timeout=30)
        self.assertEqual(errors, [])
        again = bmod(base_dir=self.engines)  # file must still parse cleanly
        for n in range(6):
            self.assertIn(f"mod{n}", again)


if __name__ == "__main__":
    unittest.main()
