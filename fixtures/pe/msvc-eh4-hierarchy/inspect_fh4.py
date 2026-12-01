#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Inspect linked FH4 metadata for the original hierarchy witness.

Format evidence: Microsoft's public FH4 announcement
https://devblogs.microsoft.com/cppblog/making-cpp-exception-handling-smaller-x64/
and the original producer under investigation, LLVM fork commit
78d2467473a6bc64041cf6e9674ebc3a1f42c703 (WinException.cpp and MCWinEH4.h).
This independent inspection covers the producer's contiguous x64 records.
It does not implement a general Windows EH personality or execute the image.
"""

import argparse
from dataclasses import dataclass
from pathlib import Path
import struct
import sys


MAX_FILE_SIZE = 64 * 1024 * 1024
MAX_RECORDS = 4096
MAX_TOTAL_ROWS = 65536
FH4_IMPORT = ("vcruntime140_1.dll", "__CxxFrameHandler4")


class InvalidImage(ValueError):
    pass


def require(condition, message):
    if not condition:
        raise InvalidImage(message)


def scalar(data, offset, format_code):
    size = struct.calcsize(format_code)
    require(0 <= offset <= len(data) - size, "truncated PE field")
    return struct.unpack_from(format_code, data, offset)[0]


@dataclass(frozen=True)
class Section:
    name: str
    rva: int
    size: int
    offset: int
    flags: int

    @property
    def end(self):
        return self.rva + self.size

    @property
    def executable(self):
        return bool(self.flags & 0x20000000)


class Image:
    def __init__(self, data):
        self.data = data
        self.remaining_rows = MAX_TOTAL_ROWS
        require(data[:2] == b"MZ", "missing DOS header")
        pe = scalar(data, 0x3C, "<I")
        require(data[pe:pe + 4] == b"PE\0\0", "missing PE signature")
        require(scalar(data, pe + 4, "<H") == 0x8664, "expected x64 COFF")
        count = scalar(data, pe + 6, "<H")
        require(1 <= count <= 96, "unsupported section count")
        opt_size = scalar(data, pe + 20, "<H")
        opt = pe + 24
        require(opt_size >= 144, "optional header lacks data directories")
        require(scalar(data, opt, "<H") == 0x20B, "expected PE32+")
        self.image_size = scalar(data, opt + 56, "<I")
        headers_size = scalar(data, opt + 60, "<I")
        require(0 < self.image_size and 0 < headers_size <= len(data),
                "invalid image/header size")
        directories = scalar(data, opt + 108, "<I")
        require(4 <= directories <= (opt_size - 112) // 8,
                "invalid data directory count")
        self.directories = [
            (scalar(data, opt + 112 + 8 * index, "<I"),
             scalar(data, opt + 116 + 8 * index, "<I"))
            for index in range(directories)
        ]
        section_header = opt + opt_size
        require(section_header + count * 40 <= headers_size,
                "section headers are truncated")
        self.sections = []
        disk_ranges = []
        image_ranges = []
        for index in range(count):
            base = section_header + index * 40
            name = data[base:base + 8].split(b"\0", 1)[0].decode("ascii")
            virtual_size, rva, raw_size, offset = struct.unpack_from("<IIII", data, base + 8)
            flags = scalar(data, base + 36, "<I")
            extent = max(virtual_size, raw_size)
            require(extent and headers_size <= rva and rva + extent <= self.image_size,
                    f"invalid section RVA extent: {name}")
            image_ranges.append((rva, rva + extent))
            if raw_size:
                require(headers_size <= offset and offset + raw_size <= len(data),
                        f"invalid raw section extent: {name}")
                disk_ranges.append((offset, offset + raw_size))
                # Never read metadata from memory-only tails or file padding.
                backed = min(raw_size, virtual_size or raw_size)
                self.sections.append(Section(name, rva, backed, offset, flags))
        for ranges in (disk_ranges, image_ranges):
            ordered = sorted(ranges)
            require(all(left[1] <= right[0] for left, right in zip(ordered, ordered[1:])),
                    "overlapping sections")

    def consume_rows(self, count):
        require(count <= self.remaining_rows, "aggregate metadata row budget exceeded")
        self.remaining_rows -= count

    def section(self, rva, size=1):
        require(size > 0, "empty RVA request")
        for section in self.sections:
            if section.rva <= rva and rva + size <= section.end:
                return section
        raise InvalidImage(f"RVA 0x{rva:x} size {size} is not file-backed")

    def bytes(self, rva, size):
        section = self.section(rva, size)
        start = section.offset + rva - section.rva
        return self.data[start:start + size]

    def code(self, rva, size=1):
        require(self.section(rva, size).executable,
                f"RVA 0x{rva:x} is not executable code")

    def cursor(self, rva):
        return Cursor(self, rva)

    def directory(self, index, minimum):
        rva, size = self.directories[index]
        require(size >= minimum, f"absent/truncated directory {index}")
        self.section(rva, size)
        return rva, size

    def string(self, rva, maximum=512):
        section = self.section(rva)
        data = self.bytes(rva, min(maximum, section.end - rva))
        end = data.find(b"\0")
        require(0 < end, f"unterminated/empty string at RVA 0x{rva:x}")
        return data[:end].decode("ascii")

    def imports(self):
        base, size = self.directory(1, 20)
        result = {}
        require(size % 20 == 0 and size // 20 <= MAX_RECORDS,
                "unsupported import descriptor table")
        for offset in range(0, size, 20):
            lookup, stamp, chain, module_name, iat = struct.unpack(
                "<IIIII", self.bytes(base + offset, 20))
            if (lookup, stamp, chain, module_name, iat) == (0, 0, 0, 0, 0):
                return result
            require(module_name and iat, "incomplete import descriptor")
            module = self.string(module_name).lower()
            lookup = lookup or iat
            lookup_section = self.section(lookup, 8)
            iat_section = self.section(iat, 8)
            for index in range(MAX_RECORDS):
                slot = iat + 8 * index
                entry = lookup + 8 * index
                require(entry + 8 <= lookup_section.end and slot + 8 <= iat_section.end,
                        "unterminated import thunk table")
                value = int.from_bytes(self.bytes(entry, 8), "little")
                if not value:
                    break
                require(value <= 0xFFFFFFFF, "ordinal imports outside witness scope")
                self.section(value, 2)  # Hint before the import name.
                symbol = self.string(value + 2)
                require(slot not in result, "duplicate import address slot")
                self.consume_rows(1)
                result[slot] = (module, symbol)
            else:
                raise InvalidImage("import thunk count exceeds bound")
        raise InvalidImage("unterminated import descriptor table")


class Cursor:
    """Reading a table never crosses its starting file-backed section."""

    def __init__(self, image, rva):
        self.image = image
        self.rva = rva
        self.section = image.section(rva)
        require(not self.section.executable, "metadata points into executable section")

    def take(self, size):
        require(self.rva + size <= self.section.end, "truncated metadata record")
        result = self.image.bytes(self.rva, size)
        self.rva += size
        return result

    def byte(self):
        return self.take(1)[0]

    def rva32(self):
        return int.from_bytes(self.take(4), "little")

    def compact(self):
        # The low-bit length tag determines how many bytes encode the value.
        # Four or fewer bytes include the tag in the little-endian integer;
        # the five-byte form has a dedicated tag followed by a full uint32.
        first = self.byte()
        if first == 0x0F:
            value = self.rva32()
            require(value >= 1 << 28, "non-minimal five-byte compact integer")
            return value
        trailing_ones = 0
        while first & (1 << trailing_ones):
            trailing_ones += 1
        require(trailing_ones < 4, f"unsupported compact integer tag 0x{first:02x}")
        encoded = bytes((first,))
        if trailing_ones:
            encoded += self.take(trailing_ones)
        value = int.from_bytes(encoded, "little") >> (trailing_ones + 1)
        require(not trailing_ones or value >= 1 << (7 * trailing_ones),
                "non-minimal compact integer")
        return value

    def count(self, allow_empty=False):
        count = self.compact()
        require((0 if allow_empty else 1) <= count <= MAX_RECORDS,
                f"table count outside bound: {count}")
        self.image.consume_rows(count)
        return count


def inspect_unwind(image, address):
    reader = image.cursor(address)
    count = reader.count()
    first_entry = reader.rva
    states_by_address = {}
    rows = []
    for state in range(count):
        entry = reader.rva
        packed = reader.compact()
        action_type = packed % 4
        distance = packed // 4
        target_entry = entry - distance
        if target_entry == first_entry - 1:
            target = -1
        else:
            require(target_entry in states_by_address, "unwind link does not name an earlier state")
            target = states_by_address[target_entry]
        states_by_address[entry] = state
        action = None
        obj_offset = None
        if action_type:
            action = reader.rva32()
            image.code(action)
            if action_type in (1, 2):
                obj_offset = reader.compact()
        rows.append((state, target, action_type, action, obj_offset))
    return rows


def inspect_handlers(image, address, function_start):
    reader = image.cursor(address)
    rows = []
    for _ in range(reader.count()):
        header = reader.byte()
        n_cont = (header >> 4) & 3
        require(header & 0xC0 == 0 and n_cont != 3, "unsupported handler header")
        require(n_cont or not header & 8, "RVA continuation flag without continuations")
        adjectives = reader.compact() if header & 1 else 0
        type_name = None
        if header & 2:
            descriptor = reader.rva32()
            image.section(descriptor, 16)  # x64 type_info vftable and spare pointer.
            type_name = image.string(descriptor + 16)
        obj_offset = reader.compact() if header & 4 else None
        handler = reader.rva32()
        image.code(handler)
        continuations = []
        for _ in range(n_cont):
            addr = reader.rva32() if header & 8 else function_start + reader.compact()
            image.code(addr)
            continuations.append(addr)
        rows.append((type_name, adjectives, obj_offset, handler, continuations))
    return rows


def inspect_try_map(image, address, function_start, state_count):
    reader = image.cursor(address)
    rows = []
    for _ in range(reader.count()):
        low = reader.compact()
        high = reader.compact()
        catch_high = reader.compact()
        require(0 <= low <= high < catch_high < state_count, "invalid try-state interval")
        handlers = reader.rva32()
        rows.append((low, high, catch_high, inspect_handlers(image, handlers, function_start)))
    return rows


def inspect_ip_map(image, address, begin, end, state_count):
    reader = image.cursor(address)
    rows = []
    pc = begin
    for _ in range(reader.count(allow_empty=True)):
        pc += reader.compact()
        state = reader.compact() - 1
        require(begin <= pc <= end and -1 <= state < state_count,
                "IP/state entry outside function or state range")
        rows.append((pc, state))
    return rows


def is_fh4_handler(image, address, imports):
    # This linked witness's language handler is an x64 import thunk.
    # Require an executable RIP-relative indirect jump resolving to the exact
    # imported VCRUNTIME140_1 symbol. Do not infer the format from .xdata bytes.
    image.code(address, 6)
    thunk = image.bytes(address, 6)
    if thunk[:2] != b"\xff\x25":
        return False
    slot = address + 6 + int.from_bytes(thunk[2:], "little", signed=True)
    return imports.get(slot) == FH4_IMPORT


def inspect_image(path):
    with path.open("rb") as stream:
        data = stream.read(MAX_FILE_SIZE + 1)
    require(len(data) <= MAX_FILE_SIZE, "image exceeds inspection budget")
    image = Image(data)
    imports = image.imports()
    require(FH4_IMPORT in imports.values(), "missing exact FH4 runtime import")
    base, size = image.directory(3, 12)
    require(size % 12 == 0 and size // 12 <= MAX_RECORDS,
            "invalid runtime function directory")
    counts = dict(functions=0, fh4=0, catch_funclets=0, unwind_maps=0, unwind_rows=0,
                  cleanup_actions=0, try_maps=0, try_rows=0, ip_maps=0,
                  ip_rows=0, typed_handlers=0, catch_all_handlers=0)
    typed_names = set()
    previous_end = 0
    image.consume_rows(size // 12)
    for offset in range(0, size, 12):
        begin, end, unwind = struct.unpack("<III", image.bytes(base + offset, 12))
        require(previous_end <= begin < end, "overlapping/unsorted runtime functions")
        previous_end = end
        image.code(begin, end - begin)
        counts["functions"] += 1
        fixed = image.cursor(unwind)
        version_flags = fixed.byte()
        fixed.byte()  # Prolog size.
        unwind_slots = fixed.byte()
        fixed.byte()  # Frame register and offset.
        version = version_flags & 7
        flags = version_flags >> 3
        require(version == 1 and flags in (0, 1, 2, 3),
                "unsupported UNWIND_INFO version, flags or chaining")
        if unwind_slots:
            fixed.take(2 * ((unwind_slots + 1) & ~1))
        if not flags:
            continue
        handler = fixed.rva32()
        require(is_fh4_handler(image, handler, imports),
                f"language handler RVA 0x{handler:x} is not the FH4 import thunk")
        info_rva = fixed.rva32()
        info = image.cursor(info_rva)
        header = info.byte()
        require(header & 0x86 == 0, "separated, BBT or reserved FuncInfo4 flags unsupported")
        unwind_addr = info.rva32() if header & 8 else None
        try_addr = info.rva32() if header & 16 else None
        ip_addr = info.rva32()
        parent_frame_offset = info.compact() if header & 1 else None
        unwind_rows = inspect_unwind(image, unwind_addr) if unwind_addr is not None else []
        try_rows = inspect_try_map(image, try_addr, begin, len(unwind_rows)) if try_addr is not None else []
        ip_rows = inspect_ip_map(image, ip_addr, begin, end, len(unwind_rows))
        counts["fh4"] += 1
        counts["catch_funclets"] += bool(header & 1)
        counts["unwind_maps"] += unwind_addr is not None
        counts["unwind_rows"] += len(unwind_rows)
        counts["cleanup_actions"] += sum(row[2] != 0 for row in unwind_rows)
        counts["try_maps"] += try_addr is not None
        counts["try_rows"] += len(try_rows)
        counts["ip_maps"] += 1
        counts["ip_rows"] += len(ip_rows)
        print(f"FuncInfo4 RVA 0x{info_rva:x}: function=0x{begin:x}..0x{end:x} "
              f"flags=0x{header:02x} parent_frame_offset={parent_frame_offset}")
        print(f"  unwind (state, target, action kind, action RVA, object offset): {unwind_rows}")
        print(f"  IP/state (RVA, state): {ip_rows}")
        for low, high, catch_high, handlers in try_rows:
            print(f"  try states {low}..{high}, catch high {catch_high}")
            for type_name, adjectives, obj_offset, funclet, continuations in handlers:
                if type_name is not None:
                    typed_names.add(type_name)
                counts["typed_handlers"] += type_name is not None
                counts["catch_all_handlers"] += type_name is None
                print(f"    catch {type_name or '...'} adjectives=0x{adjectives:x} "
                      f"object_offset={obj_offset} funclet=0x{funclet:x} "
                      f"continuations={[hex(pc) for pc in continuations]}")
    for key, count in counts.items():
        print(f"{key}: {count}")
    for key in ("fh4", "catch_funclets", "unwind_maps", "unwind_rows", "cleanup_actions",
                "try_maps", "try_rows",
                "ip_maps", "ip_rows", "typed_handlers", "catch_all_handlers"):
        require(counts[key] > 0, f"witness lacks required {key}")
    # Check the authored classes and unsigned catch, allowing the compiler's
    # anonymous-namespace discriminator to vary between builds.
    require(any(name.startswith(".?AUDerived@") for name in typed_names),
            "witness lacks the Derived catch descriptor")
    require(any(name.startswith(".?AURight@") for name in typed_names),
            "witness lacks the secondary Right catch descriptor")
    require(".I" in typed_names, "witness lacks the unsigned catch descriptor")
    print("FH4 metadata witness: verified")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("image", type=Path, help="linked hierarchy.exe produced by build.sh")
    args = parser.parse_args()
    try:
        inspect_image(args.image)
    except (InvalidImage, OSError, UnicodeError, struct.error) as error:
        print(f"FH4 metadata refusal: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
