# SPDX-License-Identifier: GPL-3.0-or-later
"""Generate original, deterministic PE32+ resource fixtures without a toolchain."""

import argparse
from pathlib import Path
from struct import pack, pack_into

TEXT = 0x1000
RESOURCE_SECTION = 0x2000
RESOURCE_ROOT = RESOURCE_SECTION + 0x40
RELOC = 0x3000
NAMED = 1 << 31


def aligned(data, boundary=4):
    data.extend(b"\0" * (-len(data) % boundary))


def utf16(value):
    return value.encode("utf-16-le")


def version_block(key, kind, value=b"", children=()):
    length = len(value) // 2 if kind else len(value)
    block = bytearray(pack("<HHH", 0, length, kind) + utf16(key + "\0"))
    if value:
        aligned(block)
        block.extend(value)
    for child in children:
        aligned(block)
        block.extend(child)
    pack_into("<H", block, 0, len(block))
    return block


def version_resource(label, dll):
    fixed = pack("<13I", 0xFEEF04BD, 0x10000, 0x00010002, 0x00030004,
                 0x00050006, 0x00070008, 0x3F, 0, 0x40004,
                 2 if dll else 1, 0, 0, 0)
    strings = [version_block(key, 1, utf16(value + "\0")) for key, value in (
        ("FileDescription", "Xenora " + label + " resource fixture"),
        ("FileVersion", "1.2.3.4"),
        ("ProductName", "Xenora Resources"),
    )]
    table = version_block("040904B0", 1, children=strings)
    string_info = version_block("StringFileInfo", 1, children=[table])
    translation = version_block("Translation", 0, pack("<HH", 0x0409, 1200))
    var_info = version_block("VarFileInfo", 1, children=[translation])
    return bytes(version_block("VS_VERSION_INFO", 0, fixed, [string_info, var_info]))


def counted_strings(label):
    # Resource block ID 2 covers string IDs 16 through 31.
    strings = [label + " greeting", "", "Café 🌿"] + [""] * 12 + [label + " final"]
    result = bytearray()
    for value in strings:
        encoded = utf16(value)
        result.extend(pack("<H", len(encoded) // 2) + encoded)
    return bytes(result)


def resource_tree(label, dll):
    prefix = label.encode("ascii")
    manifest = ('<?xml version="1.0" encoding="UTF-8"?>\n'
                '<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">\n'
                f'  <assemblyIdentity type="win32" name="Xenora.Resources.{label}" '
                'version="1.2.3.4" processorArchitecture="amd64"/>\n'
                '</assembly>\n').encode("utf-8")
    # Each leaf carries raw bytes and the data descriptor's code page.
    return {
        "CUSTOM": {"Résumé": {0x0409: (prefix + b" named English", 65001),
                              0x040C: (prefix + b" named French", 65001)},
                   17: {0x0409: (prefix + b" mixed ID", 0)}},
        6: {2: {0x0409: (counted_strings(label), 1200)}},
        10: {"BLOB": {0x0409: (prefix + b" mixed name", 0)},
             101: {0x0409: (prefix + b"\0English\xff", 0),
                   0x040C: (prefix + b"\0French\xfe", 0)}},
        16: {1: {0x0409: (version_resource(label, dll), 1200)}},
        24: {2 if dll else 1: {0x0409: (manifest, 65001)}},
    }


def serialize_resources(tree):
    data = bytearray()
    names = []
    leaves = []

    def reserve(length):
        start = len(data)
        data.extend(b"\0" * length)
        return start

    def directory(node, depth):
        ordered = sorted(node, key=lambda key: (isinstance(key, int), key))
        named_count = sum(isinstance(key, str) for key in ordered)
        offset = reserve(16 + 8 * len(ordered))
        pack_into("<HH", data, offset + 12, named_count, len(ordered) - named_count)
        for index, key in enumerate(ordered):
            entry = offset + 16 + index * 8
            if isinstance(key, str):
                names.append((entry, key))
            else:
                pack_into("<I", data, entry, key)
            if depth == 2:
                leaves.append((entry + 4, node[key]))
            else:
                target = directory(node[key], depth + 1)
                pack_into("<I", data, entry + 4, NAMED | target)
        return offset

    directory(tree, 0)
    for entry, key in names:
        encoded = utf16(key)
        offset = len(data)
        data.extend(pack("<H", len(encoded) // 2) + encoded)
        pack_into("<I", data, entry, NAMED | offset)
    aligned(data)
    descriptors = [(reserve(16), entry, leaf) for entry, leaf in leaves]
    for descriptor, entry, (payload, codepage) in descriptors:
        aligned(data)
        payload_rva = RESOURCE_ROOT + len(data)
        pack_into("<I", data, entry, descriptor)
        pack_into("<4I", data, descriptor, payload_rva, len(payload), codepage, 0)
        data.extend(payload)
    return bytes(data)


def image(dll):
    label = "DLL" if dll else "EXE"
    resources = serialize_resources(resource_tree(label, dll))
    resource_data = b"\0" * (RESOURCE_ROOT - RESOURCE_SECTION) + resources
    base = 0x180000000 if dll else 0x140000000
    # Entry returns zero; separate helper reads a resource DWORD through RCX
    # then halts, for the loader's native ARM64 DBT acceptance test.
    text = b"\x31\xc0\xc3" + b"\x90" * 13 + b"\x8b\x01\xf4"
    # One DIR64 relocation targets the absolute pointer to the resource root.
    reloc = pack("<QIIHH", base + RESOURCE_ROOT, RELOC, 12, 0xA000, 0)
    sections = [(b".text", TEXT, text, 0x60000020),
                (b".rdata", RESOURCE_SECTION, resource_data, 0x40000040),
                (b".reloc", RELOC, reloc, 0x42000040)]
    data = bytearray(0x200)
    data[:2] = b"MZ"
    pack_into("<I", data, 0x3C, 0x80)
    data[0x80:0x84] = b"PE\0\0"
    pack_into("<HHIIIHH", data, 0x84, 0x8664, len(sections), 0, 0, 0, 240,
              0x2022 if dll else 0x22)
    opt = 0x98
    pack_into("<H", data, opt, 0x20B)
    pack_into("<III", data, opt + 4, 0x200, 0, 0)
    pack_into("<IIQII", data, opt + 16, 0 if dll else TEXT, TEXT, base, 0x1000, 0x200)
    pack_into("<HHHHHH", data, opt + 40, 6, 0, 0, 0, 6, 0)
    pack_into("<II", data, opt + 56, 0x4000, 0x200)
    pack_into("<HH", data, opt + 68, 3, 0x140)
    pack_into("<QQQQII", data, opt + 72, 0x100000, 0x1000, 0x100000, 0x1000, 0, 16)
    pack_into("<II", data, opt + 128, RESOURCE_ROOT, len(resources))
    pack_into("<II", data, opt + 152, RELOC + 8, 12)
    initialized_size = 0
    for index, (name, rva, payload, characteristics) in enumerate(sections):
        raw_size = (len(payload) + 0x1FF) & ~0x1FF
        pack_into("<8sIIIIIIHHI", data, opt + 240 + 40 * index, name, len(payload),
                  rva, raw_size, len(data), 0, 0, 0, 0, characteristics)
        data.extend(payload)
        aligned(data, 0x200)
        if index:
            initialized_size += raw_size
    pack_into("<I", data, opt + 8, initialized_size)
    return data


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    for filename, dll in (("resources.exe", False), ("resources.dll", True)):
        path = Path(__file__).with_name(filename)
        expected = image(dll)
        if args.check:
            if not path.is_file() or path.read_bytes() != expected:
                parser.exit(1, f"fixture bytes differ from generator: {path}\n")
        else:
            path.write_bytes(expected)
        print(path.name)


if __name__ == "__main__":
    main()
