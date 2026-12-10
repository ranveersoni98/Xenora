#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Independent oracle for the Zstandard, LZ4 and DEFLATE encoders and decoders.

The Rust codecs were written from the public format specifications. This
script checks them against implementations Xenora did not write:

* DEFLATE, zlib and gzip: CPython's `zlib` and `gzip` modules (zlib).
* Zstandard: the `zstd` command line tool (libzstd).
* LZ4 frames and blocks: the `lz4` command line tool (liblz4).

It needs Python 3.8 or later, the standard library, and the two command line
tools on PATH. It does not skip: a missing tool is an error.

Commands (all print a summary and exit non-zero on the first kind of failure):

  tools                      print the versions of the independent tools
  check-goldens              regenerate every plaintext in tests/golden/manifest.txt
                             independently, compare its length and CRC-32 with the
                             manifest, and decode every committed golden encoding
  produce DIR                write encodings made by the independent tools to DIR,
                             with DIR/index.txt, for the Rust decoders to read
  verify DIR                 decode the Rust encoder output listed in DIR/index.txt
                             with the independent tools and compare
  train-dictionary OUT       train the formatted Zstandard dictionary used by the
                             goldens (tests/golden/zstd-dict.bin)

Evidence scope: agreement with these tools is agreement with libzstd, liblz4
and zlib. It is not agreement with Xbox hardware or any Microsoft
implementation.
"""
import gzip
import os
import shutil
import struct
import subprocess
import sys
import tempfile
import zlib
from pathlib import Path

HERE = Path(__file__).resolve().parent
GOLDEN = HERE / "golden"
MASK64 = (1 << 64) - 1
WORDS = [
    "alpha", "beta", "gamma", "delta", "epsilon", "zeta",
    "eta", "theta", "iota", "kappa", "lambda", "mu",
]


# ---------------------------------------------------------------------------
# Plaintext generators. These mirror the Rust ones in codec_oracles.rs; the
# CRC-32 in the manifest proves the two agree.
# ---------------------------------------------------------------------------

def xorshift(seed):
    state = max(seed, 1)
    while True:
        state ^= (state << 13) & MASK64
        state ^= state >> 7
        state ^= (state << 17) & MASK64
        yield state


def generate(spec, root):
    kind, _, rest = spec.partition(":")
    if kind == "empty":
        return b""
    if kind == "rle":
        byte, length = rest.split(":")
        return bytes([int(byte)]) * int(length)
    if kind == "noise":
        seed, length = rest.split(":")
        stream = xorshift(int(seed))
        return bytes((next(stream) >> 24) & 0xFF for _ in range(int(length)))
    if kind == "text":
        seed, length = rest.split(":")
        length = int(length)
        stream = xorshift(int(seed))
        out = bytearray()
        while len(out) < length:
            out += WORDS[(next(stream) >> 20) % len(WORDS)].encode() + b" "
        return bytes(out[:length])
    if kind == "repeat":
        length, inner = rest.split(":", 1)
        unit = generate(inner, root)
        length = int(length)
        return (unit * (length // len(unit) + 1))[:length]
    if kind == "slice":
        start, length, inner = rest.split(":", 2)
        data = generate(inner, root)
        start, length = int(start), int(length)
        assert start + length <= len(data), spec
        return data[start:start + length]
    if kind == "cat":
        return b"".join(generate(part, root) for part in rest.split(";"))
    if kind == "file":
        return (Path(root) / rest).read_bytes()
    raise SystemExit("unknown generator: " + spec)


def parse_options(text):
    options = {}
    if text and text != "-":
        for item in text.split(","):
            key, _, value = item.partition("=")
            options[key] = value
    return options


def crc32(data):
    return zlib.crc32(data) & 0xFFFFFFFF


# ---------------------------------------------------------------------------
# xxHash32, needed to hand-build LZ4 frame headers around raw blocks.
# ---------------------------------------------------------------------------

def xxh32(data, seed=0):
    p1, p2, p3, p4, p5 = 2654435761, 2246822519, 3266489917, 668265263, 374761393
    m = 0xFFFFFFFF

    def rotl(value, bits):
        return ((value << bits) | (value >> (32 - bits))) & m

    length, at = len(data), 0
    if length >= 16:
        v = [(seed + p1 + p2) & m, (seed + p2) & m, seed & m, (seed - p1) & m]
        while at + 16 <= length:
            for lane in range(4):
                word = struct.unpack_from("<I", data, at)[0]
                v[lane] = (rotl((v[lane] + word * p2) & m, 13) * p1) & m
                at += 4
        h = (rotl(v[0], 1) + rotl(v[1], 7) + rotl(v[2], 12) + rotl(v[3], 18)) & m
    else:
        h = (seed + p5) & m
    h = (h + length) & m
    while at + 4 <= length:
        h = (rotl((h + struct.unpack_from("<I", data, at)[0] * p3) & m, 17) * p4) & m
        at += 4
    while at < length:
        h = (rotl((h + data[at] * p5) & m, 11) * p1) & m
        at += 1
    h ^= h >> 15
    h = (h * p2) & m
    h ^= h >> 13
    h = (h * p3) & m
    h ^= h >> 16
    return h


# ---------------------------------------------------------------------------
# Tool access
# ---------------------------------------------------------------------------

def need(tool):
    path = shutil.which(tool)
    if path is None:
        raise SystemExit("required tool not found on PATH: " + tool)
    return path


def run(cmd, data=None):
    result = subprocess.run(cmd, input=data, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    return result


def zstd_decode(encoded, dictionary=None, workdir=None):
    cmd = [need("zstd"), "-d", "-c", "-q", "--memory=2048MB"]
    temp = None
    if dictionary is not None:
        temp = tempfile.NamedTemporaryFile(delete=False, dir=workdir)
        temp.write(dictionary)
        temp.close()
        cmd += ["-D", temp.name]
    try:
        result = run(cmd, encoded)
    finally:
        if temp is not None:
            os.unlink(temp.name)
    if result.returncode != 0:
        raise ValueError("zstd: " + result.stderr.decode(errors="replace").strip())
    return result.stdout


def lz4_decode(encoded, dictionary=None, workdir=None):
    cmd = [need("lz4"), "-d", "-c", "-q"]
    temp = None
    if dictionary is not None:
        temp = tempfile.NamedTemporaryFile(delete=False, dir=workdir)
        temp.write(dictionary)
        temp.close()
        cmd += ["-D", temp.name]
    try:
        result = run(cmd, encoded)
    finally:
        if temp is not None:
            os.unlink(temp.name)
    if result.returncode != 0:
        raise ValueError("lz4: " + result.stderr.decode(errors="replace").strip())
    return result.stdout


def lz4_wrap_block(block):
    """Wrap one compressed block in an independent LZ4 frame (4 MiB blocks,
    no checksums) so liblz4 will decode it."""
    descriptor = bytes([0x60, 0x70])
    header = struct.pack("<I", 0x184D2204) + descriptor + bytes([(xxh32(descriptor) >> 8) & 0xFF])
    return header + struct.pack("<I", len(block)) + block + struct.pack("<I", 0)


def inflate_raw(encoded, dictionary=None):
    kwargs = {"zdict": dictionary} if dictionary else {}
    decoder = zlib.decompressobj(-15, **kwargs)
    out = decoder.decompress(encoded) + decoder.flush()
    if not decoder.eof or decoder.unused_data:
        raise ValueError("deflate stream did not end exactly at the input end")
    return out


def inflate_zlib(encoded, dictionary=None):
    kwargs = {"zdict": dictionary} if dictionary else {}
    decoder = zlib.decompressobj(**kwargs)
    out = decoder.decompress(encoded) + decoder.flush()
    if not decoder.eof or decoder.unused_data:
        raise ValueError("zlib stream did not end exactly at the input end")
    return out


def independent_decode(codec, options, encoded, root, workdir):
    spec = options.get("dict")
    dictionary = generate(spec, root) if spec else None
    if codec == "zstd":
        return zstd_decode(encoded, dictionary, workdir)
    if codec == "lz4-frame":
        return lz4_decode(encoded, dictionary, workdir)
    if codec == "lz4-block":
        return lz4_decode(lz4_wrap_block(encoded), dictionary, workdir)
    if codec == "deflate":
        return inflate_raw(encoded, dictionary)
    if codec == "zlib":
        return inflate_zlib(encoded, dictionary)
    if codec == "gzip":
        return gzip.decompress(encoded)
    raise SystemExit("unknown codec: " + codec)


# ---------------------------------------------------------------------------
# Manifest
# ---------------------------------------------------------------------------

def read_rows(path):
    rows = []
    for line in Path(path).read_text().splitlines():
        if not line.strip() or line.startswith("#"):
            continue
        fields = line.split("|")
        if len(fields) != 8:
            raise SystemExit("bad manifest row: " + line)
        name, codec, options, generator, plain_len, crc, encoded_len, file = fields
        rows.append({
            "name": name, "codec": codec, "options": parse_options(options),
            "generator": generator, "plain_len": plain_len, "crc": crc,
            "encoded_len": encoded_len, "file": file,
        })
    return rows


def check_goldens():
    manifest = GOLDEN / "manifest.txt"
    rows = read_rows(manifest)
    if not rows:
        raise SystemExit("manifest is empty")
    failures = []
    with tempfile.TemporaryDirectory() as work:
        for row in rows:
            name = row["name"]
            plain = generate(row["generator"], GOLDEN)
            if str(len(plain)) != row["plain_len"]:
                failures.append("%s: plaintext length %d, manifest %s" % (name, len(plain), row["plain_len"]))
                continue
            if "%08x" % crc32(plain) != row["crc"]:
                failures.append("%s: plaintext CRC-32 %08x, manifest %s" % (name, crc32(plain), row["crc"]))
                continue
            encoded = (GOLDEN / row["file"]).read_bytes()
            if str(len(encoded)) != row["encoded_len"]:
                failures.append("%s: encoded length %d, manifest %s" % (name, len(encoded), row["encoded_len"]))
                continue
            try:
                decoded = independent_decode(row["codec"], row["options"], encoded, GOLDEN, work)
            except Exception as error:  # noqa: BLE001 - report every failure
                failures.append("%s: independent decoder rejected the golden: %s" % (name, error))
                continue
            if decoded != plain:
                failures.append("%s: independent decoder output differs" % name)
    for failure in failures:
        print("FAIL " + failure)
    print("check-goldens: %d rows, %d failures" % (len(rows), len(failures)))
    return 1 if failures else 0


# ---------------------------------------------------------------------------
# produce: encodings made by the independent tools, for the Rust decoders
# ---------------------------------------------------------------------------

PRODUCE_DATA = [
    ("empty", "empty"),
    ("one", "rle:7:1"),
    ("zeros", "rle:0:300000"),
    ("abodd", "repeat:2002:cat:rle:97:1;rle:98:1"),
    ("text", "text:11:150000"),
    ("noise", "noise:12:70000"),
    ("small", "text:13:700"),
    ("mixed", "cat:text:14:60000;noise:15:5000;rle:0:80000;text:14:60000"),
    ("multiblock", "repeat:600000:text:16:30000"),
]
# Small inputs whose whole encoding is a single LZ4 block.
BLOCK_DATA = [
    ("small", "text:13:700"),
    ("t30k", "text:23:30000"),
    ("zeros50k", "rle:0:50000"),
    ("noise3k", "noise:24:3000"),
    ("abodd", "repeat:2002:cat:rle:97:1;rle:98:1"),
]
DICT_SPEC = "noise:77:50000"
DICT_DATA = "cat:slice:3000:17000:noise:77:50000;text:18:30000;slice:40000:9000:noise:77:50000"
TEXT_DICT_SPEC = "text:900:20000"
TEXT_DICT_DATA = "text:900:9000"


def produce(out_dir):
    out = Path(out_dir)
    out.mkdir(parents=True, exist_ok=True)
    rows = []

    def emit(name, codec, options, plain_spec, encoded):
        file = name
        (out / file).write_bytes(encoded)
        text = ",".join("%s=%s" % item for item in options.items()) or "-"
        rows.append("%s|%s|%s|%s" % (file, codec, text, plain_spec))

    # DEFLATE family.
    for label, spec in PRODUCE_DATA:
        plain = generate(spec, out)
        for level in (0, 1, 6, 9):
            compressor = zlib.compressobj(level, zlib.DEFLATED, -15)
            emit("%s.l%d.deflate" % (label, level), "deflate", {"level": level}, spec,
                 compressor.compress(plain) + compressor.flush())
            emit("%s.l%d.zlib" % (label, level), "zlib", {"level": level}, spec, zlib.compress(plain, level))
            emit("%s.l%d.gz" % (label, level), "gzip", {"level": level}, spec,
                 gzip.compress(plain, level, mtime=0))
    dictionary = generate(TEXT_DICT_SPEC, out)
    plain = generate(TEXT_DICT_DATA, out)
    for level in (1, 6, 9):
        compressor = zlib.compressobj(level, zlib.DEFLATED, -15, zdict=dictionary)
        emit("textdict.l%d.deflate" % level, "deflate", {"level": level, "dict": TEXT_DICT_SPEC},
             TEXT_DICT_DATA, compressor.compress(plain) + compressor.flush())
        compressor = zlib.compressobj(level, zlib.DEFLATED, 15, zdict=dictionary)
        emit("textdict.l%d.zlib" % level, "zlib", {"level": level, "dict": TEXT_DICT_SPEC},
             TEXT_DICT_DATA, compressor.compress(plain) + compressor.flush())
    # A gzip file of three members, as `cat a.gz b.gz c.gz` produces.
    members = [generate(s, out) for s in ("text:21:3000", "empty", "noise:22:900")]
    joined = b"".join(gzip.compress(m, 6, mtime=0) for m in members)
    emit("members.gz", "gzip", {"level": 6}, "cat:text:21:3000;empty;noise:22:900", joined)

    # Zstandard.
    zstd = need("zstd")
    with tempfile.TemporaryDirectory() as work:
        work = Path(work)
        formatted = work / "formatted.dict"
        train_dictionary(formatted)
        (out / "formatted.dict").write_bytes(formatted.read_bytes())
        raw_dict = out / "raw.dict"
        raw_dict.write_bytes(generate(DICT_SPEC, out))
        for label, spec in PRODUCE_DATA:
            plain = generate(spec, out)
            source = work / "plain.bin"
            source.write_bytes(plain)
            for level in (1, 3, 9, 19):
                for tag, extra in (("check", []), ("nocheck", ["--no-check"])):
                    for via, content in (("stdin", False), ("file", True)):
                        cmd = [zstd, "-q", "-c", "-%d" % level, "--no-progress", "-T1"] + extra
                        if content:
                            result = run(cmd + [str(source)])
                        else:
                            result = run(cmd, plain)
                        if result.returncode != 0:
                            raise SystemExit("zstd failed: " + result.stderr.decode())
                        emit("%s.l%d.%s.%s.zst" % (label, level, tag, via), "zstd",
                             {"level": level}, spec, result.stdout)
        for dict_name, dict_spec in (("raw", DICT_SPEC), ("formatted", "file:formatted.dict")):
            for level in (1, 3, 9):
                for label, spec in (("dictdata", DICT_DATA), ("fmtdata", "text:19:12000")):
                    if dict_name == "raw" and label == "fmtdata":
                        continue
                    plain = generate(spec, out)
                    source = work / "plain.bin"
                    source.write_bytes(plain)
                    dict_path = out / ("raw.dict" if dict_name == "raw" else "formatted.dict")
                    result = run([zstd, "-q", "-c", "-%d" % level, "-T1", "-D", str(dict_path), str(source)])
                    if result.returncode != 0:
                        raise SystemExit("zstd -D failed: " + result.stderr.decode())
                    emit("%s.%s.l%d.zst" % (label, dict_name, level), "zstd",
                         {"level": level, "dict": "file:" + ("raw.dict" if dict_name == "raw" else "formatted.dict")},
                         spec, result.stdout)

        # LZ4 frames, in many tool modes.
        lz4 = need("lz4")
        for label, spec in PRODUCE_DATA:
            plain = generate(spec, out)
            source = work / "plain.bin"
            source.write_bytes(plain)
            for level in (1, 3, 9, 12):
                for dep in ("-BI", "-BD"):
                    for block in ("-B4", "-B7"):
                        for extra in ([], ["-BX"], ["--content-size"], ["--no-frame-crc"]):
                            cmd = [lz4, "-q", "-c", "-f", "--single-thread", "-%d" % level, block, dep] + extra
                            result = run(cmd + [str(source)])
                            if result.returncode != 0:
                                raise SystemExit("lz4 failed: " + result.stderr.decode())
                            tag = "".join(c for c in dep + block + "".join(extra) if c.isalnum())
                            emit("%s.l%d.%s.lz4" % (label, level, tag), "lz4-frame", {"level": level}, spec, result.stdout)
        # Concatenated frames and a skippable frame.
        first = generate("text:31:4000", out)
        second = generate("noise:32:3000", out)
        frames = []
        for part in (first, second):
            result = run([lz4, "-q", "-c", "-f", "-1"], part)
            frames.append(result.stdout)
        skippable = struct.pack("<II", 0x184D2A55, 5) + b"hello"
        emit("concat.lz4", "lz4-frame", {"level": 1}, "cat:text:31:4000;noise:32:3000",
             frames[0] + skippable + frames[1])
        # Dictionary frames.
        dict_path = out / "raw.dict"
        for dep in ("-BI", "-BD"):
            for level in (1, 9):
                plain = generate(DICT_DATA, out)
                source = work / "plain.bin"
                source.write_bytes(plain)
                result = run([lz4, "-q", "-c", "-f", "--single-thread", "-%d" % level, "-B4", dep,
                              "-D", str(dict_path), str(source)])
                if result.returncode != 0:
                    raise SystemExit("lz4 -D failed: " + result.stderr.decode())
                emit("dictdata.l%d.%s.lz4" % (level, dep.lstrip("-")), "lz4-frame",
                     {"level": level, "dict": "file:raw.dict"}, DICT_DATA, result.stdout)
        # Raw blocks cut out of single-block frames.
        for label, spec in BLOCK_DATA:
            plain = generate(spec, out)
            source = work / "plain.bin"
            source.write_bytes(plain)
            for level in (1, 9, 12):
                result = run([lz4, "-q", "-c", "-f", "--single-thread", "-%d" % level, "-B4", "-BI",
                              "--no-frame-crc", str(source)])
                block = single_block(result.stdout)
                if block is not None:
                    emit("%s.l%d.block" % (label, level), "lz4-block", {"level": level}, spec, block)
    (out / "index.txt").write_text("\n".join(rows) + "\n")
    print("produce: wrote %d encodings to %s" % (len(rows), out))
    return 0


def single_block(frame):
    """The compressed block of a one-block frame without content size or
    block checksum, or None when the tool stored it uncompressed."""
    flg = frame[4]
    position = 4 + 2 + (8 if flg & 0x08 else 0) + (4 if flg & 0x01 else 0) + 1
    size = struct.unpack_from("<I", frame, position)[0]
    if size & 0x80000000 or size == 0:
        return None
    return frame[position + 4:position + 4 + size]


def train_dictionary(out_path):
    zstd = need("zstd")
    with tempfile.TemporaryDirectory() as work:
        samples = []
        for index in range(1, 301):
            path = Path(work) / ("sample%03d" % index)
            path.write_bytes(generate("text:%d:%d" % (1000 + index, 600 + (index * 37) % 2400), HERE))
            samples.append(str(path))
        result = run([zstd, "--train", "-q", "--maxdict=8192", "--dictID=1234567", "-o", str(out_path)] + samples)
        if result.returncode != 0 or not Path(out_path).exists():
            raise SystemExit("zstd --train failed: " + result.stderr.decode())
    return 0


# ---------------------------------------------------------------------------
# verify: decode what the Rust encoders wrote
# ---------------------------------------------------------------------------

def verify(directory):
    root = Path(directory)
    failures = []
    count = 0
    with tempfile.TemporaryDirectory() as work:
        for line in (root / "index.txt").read_text().splitlines():
            if not line.strip():
                continue
            file, codec, options, plain_spec = line.split("|")
            options = parse_options(options)
            plain = generate(plain_spec, root)
            encoded = (root / file).read_bytes()
            count += 1
            try:
                decoded = independent_decode(codec, options, encoded, root, work)
            except Exception as error:  # noqa: BLE001
                failures.append("%s: independent decoder rejected it: %s" % (file, error))
                continue
            if decoded != plain:
                failures.append("%s: independent decoder output differs" % file)
    for failure in failures:
        print("FAIL " + failure)
    print("verify: %d encodings, %d failures" % (count, len(failures)))
    return 1 if failures else 0


def tools():
    print("python", sys.version.split()[0], "zlib", zlib.ZLIB_VERSION)
    for tool in ("zstd", "lz4"):
        result = run([need(tool), "--version"])
        print((result.stdout or result.stderr).decode().strip().splitlines()[0])
    return 0


def main(argv):
    if len(argv) < 2:
        print(__doc__)
        return 2
    command = argv[1]
    if command == "tools":
        return tools()
    if command == "check-goldens":
        return check_goldens()
    if command == "produce" and len(argv) == 3:
        return produce(argv[2])
    if command == "verify" and len(argv) == 3:
        return verify(argv[2])
    if command == "train-dictionary" and len(argv) == 3:
        return train_dictionary(argv[2])
    print(__doc__)
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv))
