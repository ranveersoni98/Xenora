# SPDX-License-Identifier: GPL-3.0-or-later
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
HELPER = ROOT / "scripts" / "check-native-tool.sh"
APPLE_CLANG = Path("/usr/bin/clang")


class NativeToolCheck(unittest.TestCase):
    @unittest.skipUnless(shutil.which("lipo") and APPLE_CLANG.exists(), "requires Apple lipo and clang")
    def test_native_arm64e_is_accepted_but_intel_only_is_rejected(self):
        universal = subprocess.run(
            ["sh", str(HELPER), str(APPLE_CLANG)],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(universal.returncode, 0, universal.stdout + universal.stderr)
        self.assertIn("arm64e", universal.stdout)

        with tempfile.TemporaryDirectory() as directory:
            intel_only = Path(directory) / "clang-x86_64"
            thin = subprocess.run(
                ["lipo", str(APPLE_CLANG), "-thin", "x86_64", "-output", str(intel_only)],
                capture_output=True,
                text=True,
                check=False,
            )
            if thin.returncode != 0:
                self.skipTest(f"Apple clang has no Intel slice to isolate: {thin.stderr.strip()}")
            rejected = subprocess.run(
                ["sh", str(HELPER), str(intel_only)],
                capture_output=True,
                text=True,
                check=False,
            )
        self.assertEqual(rejected.returncode, 1, rejected.stdout + rejected.stderr)
        self.assertIn("Native ARM64 tool required", rejected.stderr)


if __name__ == "__main__":
    unittest.main()
