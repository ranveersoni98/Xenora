import hashlib
import json
import struct
import math
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


def capture(folder):
    folder.mkdir(exist_ok=True)
    for i in range(1, 4):
        (folder / f"present-seq{i}.ppm").write_bytes(b"P6\n8 8\n255\n" + bytes([20])*192)
    (folder / "present.json").write_text('{"1":10,"2":40,"3":41}')


class Comparison(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.a, self.b = self.root / "A", self.root / "B"
        capture(self.a)
        capture(self.b)
        self.middle = self.b / "present-seq2.ppm"

    def cli(self, status, *args):
        proc = subprocess.run([sys.executable, Path(__file__).with_name("compare.py"),
                               self.a, self.b, "--frames", "3", "--budget-ms", "10", *args],
                              text=True, capture_output=True)
        self.assertEqual(proc.returncode, status, proc.stderr)
        if status == 2:
            self.assertEqual(proc.stdout, "")
        else:
            return json.loads(proc.stdout)["trials"]

    def test_equal(self):
        result, = self.cli(0)
        self.assertEqual(result["A"], dict(p50_ms=40, p95_ms=41, p99_ms=41,
                                           misses=2, hitches=1))
        self.assertIsNone(result["frames"][0]["psnr_db"])
        self.assertEqual(result["frames"][0]["ssim"], 1)

    def test_session_capture(self):
        self.a, self.b = self.root / "a.xpf1", self.root / "b.xpf1"
        rgba = bytes([20, 30, 40, 255]) * 64
        stream = b"XPF1R\0\0\0\0"
        for seq, ms in enumerate((7, 17, 57, 98), 1):
            stream += struct.pack("<cIQIIQ", b"F", 312, seq, 8, 8, ms * 1_000_000)
            stream += hashlib.sha256(rgba).digest() + rgba
        stream += struct.pack("<cIQ", b"D", 8, 4)
        self.a.write_bytes(stream)
        self.b.write_bytes(stream)
        flags = ("--xpf1", "--first", "2")
        result, = self.cli(0, *flags)
        self.assertEqual(result["A"]["p50_ms"], 40)
        self.assertEqual(result["B"]["hitches"], 1)
        self.assertEqual(result["frames"][0]["sequence"], 2)
        self.cli(2, "--xpf1")
        for bad in (stream[:-1], stream + b"x", stream.replace(rgba, bytes(256)),
                    stream.replace(struct.pack("<Q", 17000000), bytes(8))):
            self.b.write_bytes(bad)
            self.cli(2, *flags)

    def test_flash(self):
        self.middle.write_bytes(self.middle.read_bytes()[:-3] + bytes([100])*3)
        (self.b / "present.json").write_text('{"1":10,"2":10,"3":10}')
        result, = self.cli(1)
        self.assertEqual(result["delta"]["misses"], -2)
        frame = result["frames"][1]
        self.assertEqual(frame["tile_mae"], [0]*63 + [80])
        self.assertEqual(frame["flicker"]["B"], frame["tile_mae"])
        self.assertEqual(max(frame["flicker"]["A"]), 0)
        self.assertAlmostEqual(frame["psnr_db"], 20*math.log10(255/10))
        self.assertAlmostEqual(frame["ssim"], (63 + (4000+6.5025)/(10400+6.5025))/64)

    def test_bad_pixels(self):
        for payload in (bytes(192), bytes([1])*192, bytes([10])*191):
            self.middle.write_bytes(b"P6\n8 8\n255\n" + payload)
            self.cli(2)
        self.middle.unlink()
        (self.a / self.middle.name).unlink()
        self.cli(2)

    def test_bad_timing(self):
        (self.b / "present.json").write_text('{"1":1,"1":2,"2":3,"3":4}')
        self.cli(2)
        for value in ("NaN", "0", "false", "-3"):
            (self.b / "present.json").write_text('{"1":1,"2":1,"3":' + value + '}')
            self.cli(2)
        (self.b / "present.json").unlink()
        self.cli(2)

    def test_driver(self):
        seed = self.root / "seed"
        (seed / "dbt").mkdir(parents=True)
        token = seed / "dbt" / "token"
        token.write_text("original")
        for folder in (self.a, self.b):
            driver = folder / "driver"
            driver.write_text(f"""#!{sys.executable}
import os, shutil
from pathlib import Path
token = Path(os.environ["XENORA_DBT_CACHE_DIR"]) / "token"
archive = Path(os.environ["XENORA_BINARY_ARCHIVE_DIR"])
assert archive == token.parent.parent / "archive"
archive.mkdir()
Path(os.environ["FRAME_AB_MANIFEST"]).touch(exist_ok=False)
assert token.read_text() == "original"
token.write_text("changed")
src = Path(__file__).parent
with (src.parent / "order").open("a") as log:
    log.write(src.name)
for p in src.iterdir():
    if p.suffix in (".ppm", ".json"):
        shutil.copy(p, os.environ["XENORA_DUMP_PRESENT_FRAMES"])
""")
            driver.chmod(0o700)
        self.a /= "driver"
        self.b /= "driver"
        args = ("--out", self.root / "run", "--seed", seed)
        trials = self.cli(0, *args)
        self.assertEqual([r["order"] for r in trials], ["AB", "BA"])
        self.assertEqual((self.root / "order").read_text(), "ABBA")
        self.assertEqual(token.read_text(), "original")
        print("seed strategy:", trials[0]["caches"])
        self.cli(2, *args)


if __name__ == "__main__":
    unittest.main()
