"""Compare recorded present bursts or collect paired trials with external drivers."""

import argparse
from collections import deque
import ctypes
import hashlib
import json
import math
import os
from pathlib import Path
import shutil
import struct
import subprocess
import sys
import tempfile


def unpack_session(source, folder, ids):
    """Decode xenora-pe-session --present output, including a warm-up frame."""
    def take(size):
        data = source.read(size)
        if len(data) != size:
            raise ValueError("truncated XPF1 capture")
        return data

    if take(9) != b"XPF1R\0\0\0\0":
        raise ValueError("expected XPF1 ready")
    previous = None
    intervals = {}
    for seq in range(1, ids.stop):
        tag, length = struct.unpack("<cI", take(5))
        if tag != b"F" or not 56 <= length <= 56 + 256 * 256 * 4:
            raise ValueError("invalid XPF1 frame header")
        number, width, height, timestamp, digest = struct.unpack("<QIIQ32s", take(56))
        if (number != seq or not 1 <= min(width, height) <= max(width, height) <= 256
                or length != 56 + width * height * 4):
            raise ValueError("invalid XPF1 sequence or extent")
        rgba = take(length - 56)
        if hashlib.sha256(rgba).digest() != digest:
            raise ValueError("XPF1 pixel digest mismatch")
        if previous is not None and timestamp <= previous:
            raise ValueError("non-increasing XPF1 supervisor time")
        if seq in ids:
            intervals[seq] = (timestamp - previous) / 1_000_000
            rgb = bytearray(width * height * 3)
            for channel in range(3):
                rgb[channel::3] = rgba[channel::4]
            header = f"P6\n{width} {height}\n255\n".encode()
            (folder / f"present-seq{seq}.ppm").write_bytes(header + rgb)
        previous = timestamp
    if take(13) != struct.pack("<cIQ", b"D", 8, ids.stop - 1) or source.read(1):
        raise ValueError("expected exact XPF1 completion count and EOF")
    (folder / "present.json").write_text(json.dumps(intervals))


def compare_sessions(a, b, ids, budget):
    with tempfile.TemporaryDirectory() as root:
        folders = [Path(root) / arm for arm in "AB"]
        for path, folder in zip((a, b), folders):
            folder.mkdir()
            with path.open("rb") as source:
                unpack_session(source, folder, ids)
        return compare(*folders, ids, budget)


def read_frame(path):
    with path.open("rb") as source:
        if source.readline(16) != b"P6\n":
            raise ValueError(f"{path}: expected binary P6")
        width, height = map(int, source.readline(64).split())
        if min(width, height) < 8 or source.readline(16) != b"255\n":
            raise ValueError(f"{path}: expected RGB8, at least 8x8")
        pixels = source.read()
    if len(pixels) != width * height * 3:
        raise ValueError(f"{path}: wrong pixel count")
    if sum(pixels) <= 2 * len(pixels):
        raise ValueError(f"{path}: black or near-black")
    return (width, height), pixels


def tiles(size, pixels):
    width, height = size
    for y in range(8):
        for x in range(8):
            left = width * x // 8
            right = width * (x + 1) // 8
            yield b"".join(
                pixels[3 * (row * width + left):3 * (row * width + right)]
                for row in range(height * y // 8, height * (y + 1) // 8)
            )


def ssim(a, b):
    n = len(a)
    x, y = sum(a) / n, sum(b) / n
    vx = sum(i*i for i in a) / n - x*x
    vy = sum(i*i for i in b) / n - y*y
    cov = sum(i*j for i, j in zip(a, b)) / n - x*y
    c1, c2 = 2.55**2, 7.65**2
    return ((2*x*y + c1) / (x*x + y*y + c1)
            * (2*cov + c2) / (vx + vy + c2))


def spatial(size, a, b):
    errors, scores = [], []
    squared = 0
    for x, y in zip(tiles(size, a), tiles(size, b)):
        if x == y:
            errors.append(0)
            scores.append(1)
            continue
        errors.append(sum(abs(i-j) for i, j in zip(x, y)) / len(x))
        squared += sum((i-j)**2 for i, j in zip(x, y))
        scores.append(sum(ssim(x[c::3], y[c::3]) for c in range(3)) / 3)
    return dict(tile_mae=errors, ssim=sum(scores) / 64,
                psnr_db=10 * math.log10(255**2 * len(a) / squared) if squared else None,
                identical=a == b)


def flicker(size, history):
    return [
        sum(abs(2*y-x-z) for x, y, z in zip(before, middle, after)) / (2 * len(middle))
        for before, middle, after in zip(*(tiles(size, p) for p in history))
    ]


def unique_intervals(pairs):
    values = dict(pairs)
    if len(values) != len(pairs):
        raise ValueError("duplicate present interval")
    return values


def timings(folder, ids, budget):
    values = json.loads((folder / "present.json").read_text(), object_pairs_hook=unique_intervals)
    if not isinstance(values, dict) or set(values) != set(map(str, ids)):
        raise ValueError(f"{folder}: timing sequence mismatch")
    if any(type(t) not in (int, float) or not math.isfinite(t) or t <= 0
           for t in values.values()):
        raise ValueError(f"{folder}: invalid present interval")
    ordered = sorted(values.values())
    result = {f"p{p}_ms": ordered[math.ceil(p * len(ids) / 100) - 1]
              for p in (50, 95, 99)}
    result.update(misses=sum(t > budget for t in ordered),
                  hitches=sum(t > 40 for t in ordered))
    return result


def compare(a, b, ids, budget):
    expected = {f"present-seq{i}.ppm" for i in ids}
    for folder in (a, b):
        actual = {p.name for p in folder.glob("present-seq*.ppm")}
        if actual != expected:
            raise ValueError(f"{folder}: missing or unexpected frames {actual ^ expected}")
    ta, tb = (timings(folder, ids, budget) for folder in (a, b))
    frames = []
    histories = [deque(maxlen=3), deque(maxlen=3)]
    size = None
    for i in ids:
        for folder, history in zip((a, b), histories):
            extent, pixels = read_frame(folder / f"present-seq{i}.ppm")
            if size and extent != size:
                raise ValueError(f"{folder}: extent changed at {i}")
            size = extent
            history.append(pixels)
        frames.append(dict(sequence=i, **spatial(size, *(h[-1] for h in histories))))
        if len(histories[0]) == 3:
            frames[-2]["flicker"] = {k: flicker(size, h) for k, h in zip("AB", histories)}
    return dict(size=size, frames=frames, A=ta, B=tb,
                delta={k: tb[k] - ta[k] for k in ta})


def prepare_cache(seed, dest):
    if seed is None:
        dest.mkdir()
        return "empty"
    if not seed.is_dir() or dest.is_relative_to(seed):
        raise ValueError("cache seed must be a separate directory")
    if any(p.is_symlink() for p in seed.rglob("*")):
        raise ValueError("cache seed contains symlinks")
    if sys.platform == "darwin":
        clone = ctypes.CDLL(None, use_errno=True).clonefile
        if clone(os.fsencode(seed), os.fsencode(dest), 0) == 0:
            return "clonefile"
        reason = os.strerror(ctypes.get_errno())
    else:
        reason = "clonefile unavailable"
    shutil.copytree(seed, dest)
    return f"copy: {reason}"


def collect(args):
    root = args.out.resolve()
    root.mkdir(parents=True)
    seed = args.seed.resolve() if args.seed else None
    for trial in range(args.pairs):
        order = "BA" if trial % 2 else "AB"
        folders = {k: root / str(trial) / k for k in "AB"}
        caches = {}
        for k in order:
            folder = folders[k]
            folder.mkdir(parents=True)
            cache = folder / "cache"
            caches[k] = prepare_cache(seed, cache)
            env = dict(os.environ, XENORA_DUMP_PRESENT_FRAMES=str(folder),
                       XENORA_DBT_CACHE_DIR=str(cache / "dbt"),
                       XENORA_BINARY_ARCHIVE_DIR=str(cache / "archive"),
                       XDG_CACHE_HOME=str(cache / "xdg"),
                       FRAME_AB_MANIFEST=str(folder / "profile.toml"),
                       FRAME_AB_TRIAL=str(trial), FRAME_AB_ARM=k)
            command = [getattr(args, k).resolve()]
            with (folder / "driver.log").open("wb") as log:
                if args.xpf1:
                    env.pop("XENORA_DUMP_PRESENT_FRAMES")
                    folders[k] = folder / "present.xpf1"
                    with folders[k].open("xb") as capture:
                        subprocess.run(command, env=env, check=True, stdout=capture, stderr=log)
                else:
                    subprocess.run(command, env=env, check=True, stdout=log, stderr=subprocess.STDOUT)
        yield folders["A"], folders["B"], order, caches


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("A", type=Path)
    parser.add_argument("B", type=Path)
    parser.add_argument("--first", type=int, default=1)
    parser.add_argument("--frames", type=int, required=True)
    parser.add_argument("--budget-ms", type=float, default=1000/60)
    parser.add_argument("--out", type=Path, help="run executable drivers in AB/BA pairs")
    parser.add_argument("--pairs", type=int)
    parser.add_argument("--seed", type=Path)
    parser.add_argument("--xpf1", action="store_true", help="use session --present streams")
    args = parser.parse_args()
    if args.xpf1 and args.first < 2:
        parser.error("XPF1 needs a preceding frame; use --first 2 or later")
    if args.first < 0 or args.frames < 3 or not 0 < args.budget_ms < math.inf:
        parser.error("need nonnegative first, >=3 frames and positive finite budget")
    if not args.out and (args.pairs is not None or args.seed):
        parser.error("--pairs and --seed require --out")
    if args.pairs is None:
        args.pairs = 2
    if args.pairs < 2 or args.pairs % 2:
        parser.error("use a positive even number of pairs")
    ids = range(args.first, args.first + args.frames)
    trials = collect(args) if args.out else [(args.A, args.B, "offline", {})]
    results = []
    for a, b, order, caches in trials:
        if a.samefile(b):
            raise ValueError("distinct captures required")
        analyze = compare_sessions if args.xpf1 else compare
        result = analyze(a, b, ids, args.budget_ms)
        if results and result["size"] != results[0]["size"]:
            raise ValueError("extent changed between trials")
        results.append(dict(order=order, caches=caches, **result))
    identical = all(f["identical"] for r in results for f in r["frames"])
    print(json.dumps(dict(pixel_match=identical, budget_ms=args.budget_ms,
                          timing_source="supervisor_receive_ns" if args.xpf1 else "present.json",
                          mode="observe", trials=results), allow_nan=False))
    return 0 if identical else 1


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (ValueError, OverflowError, OSError, subprocess.CalledProcessError) as exc:
        print(f"invalid benchmark: {exc}", file=sys.stderr)
        sys.exit(2)
