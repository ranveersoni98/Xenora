#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Generate the witness's original deterministic two-file MSZIP Cabinet."""
import struct
import zlib
from pathlib import Path

FILES = [
    (b"one.txt", b"first cabinet file\n"),
    (b"two.txt", b"second cabinet file: deterministic payload\n"),
]


def cfdata_checksum(cbdata, cbuncomp, payload):
    def fold(buf, total):
        pos = 0
        while pos + 4 <= len(buf):
            total ^= int.from_bytes(buf[pos:pos + 4], "little")
            pos += 4
        rem = buf[pos:]
        if rem:
            total ^= int.from_bytes(rem, "big")
        return total
    return fold(struct.pack("<HH", cbdata, cbuncomp), fold(payload, 0))



def build() -> bytes:
    folder_count = 1
    file_count = len(FILES)
    header_size = 36
    folders_offset = header_size
    files_offset = folders_offset + folder_count * 8
    pos = files_offset
    for name, _ in FILES:
        pos += 16 + len(name) + 1
    data_offset = pos
    payload = b"".join(data for _, data in FILES)
    compressor = zlib.compressobj(9, zlib.DEFLATED, -15)
    compressed = b"CK" + compressor.compress(payload) + compressor.flush()
    total = data_offset + 8 + len(compressed)
    out = bytearray()
    out += b"MSCF"
    out += struct.pack("<I", 0)  # reserved1
    out += struct.pack("<I", total)
    out += struct.pack("<I", 0)  # reserved2
    out += struct.pack("<I", files_offset)
    out += struct.pack("<I", 0)  # reserved3
    out += struct.pack("<BBHHHHH", 3, 1, folder_count, file_count, 0, 0x5150, 0)
    assert len(out) == 36
    out += struct.pack("<IHH", data_offset, 1, 1)  # one MSZIP folder/data block
    cursor = 0
    for name, data in FILES:
        out += struct.pack("<IIHHHH", len(data), cursor, 0, 0x211E, 0x6D42, 0x20)
        out += name + b"\0"
        cursor += len(data)
    assert len(out) == data_offset
    out += struct.pack("<IHH", cfdata_checksum(len(compressed), len(payload), compressed), len(compressed), len(payload))
    out += compressed
    assert len(out) == total
    return bytes(out)


def main() -> None:
    cab = build()
    here = Path(__file__).resolve().parent
    (here / "sample.cab").write_bytes(cab)
    values = ",".join(str(byte) for byte in cab)
    (here / "sample_cab.h").write_text(
        "static const unsigned char SAMPLE_CAB[]={"
        + values
        + "};\nstatic const unsigned int SAMPLE_CAB_SIZE="
        + str(len(cab))
        + ";\n"
    )


if __name__ == "__main__":
    main()
