# SPDX-License-Identifier: GPL-3.0-or-later
"""Cache tool tests: inventory is read-only, cleanup needs exact confirmation."""
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts" / "sentinel"))
import cache_tool  # noqa: E402


class CacheToolTest(unittest.TestCase):
    def test_inventory_reports_xenora_cache_without_touching_it(self):
        with tempfile.TemporaryDirectory() as home:
            cache = Path(home) / ".cache" / "xenora"
            cache.mkdir(parents=True)
            (cache / "entry.bin").write_bytes(b"x" * 123)
            report = cache_tool.inventory(home=Path(home), repo=Path(home))
            entry = report["entries"][0]
            self.assertTrue(entry["exists"])
            self.assertEqual(entry["bytes"], 123)
            self.assertTrue((cache / "entry.bin").exists())

    def test_inventory_reports_entry_age_and_stale_candidates(self):
        import os
        import time

        with tempfile.TemporaryDirectory() as home:
            cache = Path(home) / ".cache" / "xenora"
            cache.mkdir(parents=True)
            old = cache / "old.bin"
            old.write_bytes(b"old")
            old_mtime = int(time.time()) - 200 * 86_400
            os.utime(old, (old_mtime, old_mtime))
            report = cache_tool.inventory(
                home=Path(home), repo=Path(home), now=old_mtime + 200 * 86_400
            )
            entry = report["entries"][0]
            self.assertEqual(entry["oldest_mtime"], old_mtime)
            self.assertEqual(entry["newest_mtime"], old_mtime)
            self.assertTrue(entry["stale_candidate"])
            fresh = cache_tool.inventory(home=Path(home), repo=Path(home), max_age_days=30_000)
            self.assertFalse(fresh["entries"][0]["stale_candidate"])
            self.assertTrue(old.exists(), "inventory must never delete entries")

    def test_cleanup_requires_exact_confirmation(self):
        with tempfile.TemporaryDirectory() as home:
            cache = Path(home) / ".cache" / "xenora"
            cache.mkdir(parents=True)
            (cache / "entry.bin").write_bytes(b"data")
            refused = cache_tool.cleanup(home=Path(home), confirm="yes")
            self.assertFalse(refused["cleaned"])
            self.assertTrue(cache.exists())
            done = cache_tool.cleanup(home=Path(home), confirm=cache_tool.CONFIRM)
            self.assertTrue(done["cleaned"])
            self.assertFalse(cache.exists())

    def test_symlinked_cache_root_is_refused(self):
        with tempfile.TemporaryDirectory() as home:
            real = Path(home) / "real"
            real.mkdir()
            (real / "entry").write_bytes(b"keep")
            link_parent = Path(home) / ".cache"
            link_parent.mkdir()
            (link_parent / "xenora").symlink_to(real, target_is_directory=True)
            report = cache_tool.cleanup(home=Path(home), confirm=cache_tool.CONFIRM)
            self.assertTrue(report["cleaned"])
            self.assertTrue((real / "entry").exists(), "symlinked root must never be followed")


if __name__ == "__main__":
    unittest.main()
