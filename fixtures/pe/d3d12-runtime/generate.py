#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Emit shaders.h embedding the compute bytecode and a hand-encoded RTS0
root signature payload. The RTS0 layout replicates the public payload the
root signature codec encodes: version 1, three parameters —
32-bit constants (b0, four words), a root SRV descriptor (t0) and a root
UAV descriptor (u0). --check verifies byte reproducibility."""
import math
import struct
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent


MASK = 0xffffffff

OP = {
    "add": 0, "mad": 50, "mov": 54, "mul": 56, "ret": 62, "sample": 69,
    "utof": 86,
    "dcl_resource": 88, "dcl_constant_buffer": 89, "dcl_sampler": 90,
    "dcl_input": 95, "dcl_input_siv": 97, "dcl_input_ps": 98, "dcl_temps": 104,
    "dcl_output": 101, "dcl_output_siv": 103, "dcl_global_flags": 106,
}
KIND = {"r": 0, "v": 1, "o": 2, "imm": 4, "s": 6, "t": 7, "cb": 8}


def words(*values):
    return struct.pack("<" + "I" * len(values), *values)


def operand(kind, *indexes, mask=None, swizzle="xyzw", scalar=None, none=False):
    token = (KIND[kind] << 12) | (len(indexes) << 20)
    if not none:
        token |= 2  # four components
        if mask is not None:
            token |= sum(1 << (4 + "xyzw".index(c)) for c in mask)
        elif scalar is not None:
            token |= 8 | ("xyzw".index(scalar) << 4)
        else:
            token |= 4 | sum(
                "xyzw".index(c) << (4 + 2 * i) for i, c in enumerate(swizzle)
            )
    return [token, *indexes]


def f32(value):
    return struct.unpack("<I", struct.pack("<f", value))[0]


def imm_float(value):
    return [1 | KIND["imm"] << 12, f32(value)]


def inst(name, *operands, control=0):
    body = [word for operand_words in operands for word in operand_words]
    assert len(body) + 1 < 128
    return [OP[name] | control | ((len(body) + 1) << 24), *body]


def shader(stage, instructions):
    code = [word for instruction in instructions for word in instruction]
    return words((stage << 16) | 0x50, len(code) + 2, *code)


def vertex_program():
    cb0, cb1 = operand("cb", 0, 0), operand("cb", 0, 1)
    return [
        inst("dcl_global_flags"),
        inst("dcl_constant_buffer", operand("cb", 0, 2, mask="xyzw")),
        inst("dcl_input", operand("v", 0, mask="xyzw")),
        inst("dcl_input", operand("v", 1, mask="xyzw")),
        inst("dcl_output_siv", operand("o", 0, mask="xyzw"), [1]),
        inst("dcl_output", operand("o", 1, mask="xyzw")),
        # position = position * scale + offset; color passes through.
        inst("mad", operand("o", 0, mask="xyzw"), operand("v", 0), cb1, cb0),
        inst("mov", operand("o", 1, mask="xyzw"), operand("v", 1)),
        inst("ret"),
    ]


def pixel_program():
    return [
        inst("dcl_global_flags"),
        inst("dcl_input_ps", operand("v", 0, mask="xyzw"), control=2 << 11),
        inst("dcl_output", operand("o", 0, mask="xyzw")),
        inst("mov", operand("o", 0, mask="xyzw"), operand("v", 0)),
        inst("ret"),
    ]


def pixel_mrt_program():
    # Two render target outputs: the interpolated varying goes to o0
    # unchanged and channel-permuted to o1, so the two targets must
    # observe distinct colors from one draw.
    return [
        inst("dcl_global_flags"),
        inst("dcl_input_ps", operand("v", 0, mask="xyzw"), control=2 << 11),
        inst("dcl_output", operand("o", 0, mask="xyzw")),
        inst("dcl_output", operand("o", 1, mask="xyzw")),
        inst("mov", operand("o", 0, mask="xyzw"), operand("v", 0)),
        inst("mov", operand("o", 1, mask="xyzw"), operand("v", 0, swizzle="yzxw")),
        inst("ret"),
    ]


def pixel_textured_program():
    # Sample t0 with sampler s0 at the interpolated varying; the COLOR
    # semantic carries uv coordinates in xy for this fixture.
    return [
        inst("dcl_global_flags"),
        inst("dcl_resource", operand("t", 0, mask="xyzw"), [0x5555], control=3 << 11),
        inst("dcl_sampler", operand("s", 0, none=True)),
        inst("dcl_input_ps", operand("v", 0, mask="xyzw"), control=2 << 11),
        inst("dcl_output", operand("o", 0, mask="xyzw")),
        inst("dcl_temps", [1]),
        inst("sample", operand("r", 0, mask="xyzw"), operand("v", 0),
             operand("t", 0), operand("s", 0, none=True)),
        inst("mov", operand("o", 0, mask="xyzw"), operand("r", 0)),
        inst("ret"),
    ]


def md5_compress(state, block):
    values = struct.unpack("<16I", block)
    a, b, c, d = state
    for i in range(64):
        if i < 16:
            f, g, shift = (b & c) | (~b & d), i, (7, 12, 17, 22)[i % 4]
        elif i < 32:
            f, g, shift = (d & b) | (~d & c), (5 * i + 1) % 16, (5, 9, 14, 20)[i % 4]
        elif i < 48:
            f, g, shift = b ^ c ^ d, (3 * i + 5) % 16, (4, 11, 16, 23)[i % 4]
        else:
            f, g, shift = c ^ (b | ~d), (7 * i) % 16, (6, 10, 15, 21)[i % 4]
        k = int(abs(math.sin(i + 1)) * (1 << 32))
        n = (a + f + k + values[g]) & MASK
        n = ((n << shift) | (n >> (32 - shift))) & MASK
        a, b, c, d = d, (b + n) & MASK, b, c
    return tuple((old + new) & MASK for old, new in zip(state, (a, b, c, d)))


def checksum(message):
    # RFC 1321 compression with the publicly documented Microsoft retail
    # DXBC final block format; identical construction to fixtures/dxbc.
    state = (0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476)
    end = len(message) // 64 * 64
    for at in range(0, end, 64):
        state = md5_compress(state, message[at:at + 64])
    tail = message[end:]
    if len(tail) >= 56:
        state = md5_compress(state, (tail + b"\x80").ljust(64, b"\0"))
        tail = b""
        final = words(len(message) * 8) + bytes(56) + words(len(message) * 2 | 1)
    else:
        final = (words(len(message) * 8) + tail + b"\x80").ljust(60, b"\0") + words(len(message) * 2 | 1)
    return words(*md5_compress(state, final))


def container(chunks):
    offset = 32 + 4 * len(chunks)
    table = []
    body = bytearray()
    for tag, data in chunks:
        table.append(offset + len(body))
        body.extend(tag.encode("ascii") + words(len(data)) + data)
    data = bytearray(b"DXBC" + bytes(16) + words(1, offset + len(body), len(table), *table) + body)
    data[4:20] = checksum(data[20:])
    return bytes(data)


def reflection(target, buffers, resources):
    header = 60
    cb_offset = header
    resource_offset = cb_offset + 24 * len(buffers)
    out = bytearray(resource_offset + 32 * len(resources))

    def string(text):
        pos = len(out)
        out.extend(text.encode("ascii") + b"\0")
        return pos

    def align():
        out.extend(b"\0" * (-len(out) % 4))

    def put(at, *values):
        out[at:at + 4 * len(values)] = words(*values)

    creator = string("Xenora original SM5 fixture assembler")
    put(0, len(buffers), cb_offset if buffers else 0, len(resources),
        resource_offset if resources else 0, target, 0, creator,
        int.from_bytes(b"RD11", "little"), 60, 24, 32, 40, 36, 12, 0)
    for bi, (name, byte_size, variables) in enumerate(buffers):
        buf_name = string(name)
        align()
        vars_offset = len(out)
        out.extend(bytes(40 * len(variables)))
        put(cb_offset + 24 * bi, buf_name, len(variables), vars_offset, byte_size, 0, 0)
        for vi, (var_name, off, size, cls, ty, cols) in enumerate(variables):
            vname = string(var_name)
            typename = string("float4")
            align()
            type_offset = len(out)
            out.extend(struct.pack("<6H6I", cls, ty, 1, cols, 0, 0, 0, 0, 0, 0, 0, typename))
            put(vars_offset + 40 * vi, vname, off, size, 0, type_offset, 0,
                MASK, 0, MASK, 0)
    for ri, (name, kind, ret, dim, samples, bind, count, flags) in enumerate(resources):
        name_offset = string(name)
        put(resource_offset + 32 * ri, name_offset, kind, ret, dim, samples, bind, count, flags)
    align()
    return bytes(out)


def signature(entries):
    out = bytearray(words(len(entries), 8) + bytes(24 * len(entries)))
    for i, (name, index, sysval, typ, register, mask, used) in enumerate(entries):
        pos = len(out)
        out.extend(name.encode("ascii") + b"\0")
        at = 8 + 24 * i
        out[at:at + 24] = struct.pack("<5IBBH", pos, index, sysval, typ, register, mask, used, 0)
    out.extend(bytes(-len(out) % 4))
    return bytes(out)


def statistics(instructions, temps):
    stats = [0] * 37
    stats[0] = sum((i[0] & 0x7ff) < 88 or (i[0] & 0x7ff) >= 163 for i in instructions)
    stats[1] = temps
    stats[3] = sum(88 <= (i[0] & 0x7ff) <= 162 for i in instructions)
    return words(*stats)


def vertex_dxbc():
    vs = vertex_program()
    cb = [("Transform", 32, [("Scale", 0, 16, 1, 3, 4), ("Offset", 16, 16, 1, 3, 4)])]
    resources = [("Transform", 0, 0, 0, 0, 0, 1, 0)]
    position = ("POSITION", 0, 0, 3, 0, 15, 15)
    color_in = ("COLOR", 0, 0, 3, 1, 15, 15)
    sv_position = ("SV_Position", 0, 1, 3, 0, 15, 0)
    color_out = ("COLOR", 0, 0, 3, 1, 15, 0)
    return container([
        ("RDEF", reflection(0xfffe0500, cb, resources)),
        ("ISGN", signature([position, color_in])),
        ("OSGN", signature([sv_position, color_out])),
        ("SHEX", shader(1, vs)),
        ("STAT", statistics(vs, 0)),
    ])


def pixel_dxbc():
    ps = pixel_program()
    color_in = ("COLOR", 0, 0, 3, 0, 15, 15)
    pixel_out = ("SV_Target", 0, 64, 3, 0, 15, 0)
    return container([
        ("RDEF", reflection(0xffff0500, [], [])),
        ("ISGN", signature([color_in])),
        ("OSGN", signature([pixel_out])),
        ("SHEX", shader(0, ps)),
        ("STAT", statistics(ps, 0)),
    ])


def pixel_textured_dxbc():
    ps = pixel_textured_program()
    color_in = ("COLOR", 0, 0, 3, 0, 15, 15)
    pixel_out = ("SV_Target", 0, 64, 3, 0, 15, 0)
    resources = [("Texture0", 2, 5, 4, 0, 0, 1, 0), ("Sampler0", 3, 0, 0, 0, 0, 1, 0)]
    return container([
        ("RDEF", reflection(0xffff0500, [], resources)),
        ("ISGN", signature([color_in])),
        ("OSGN", signature([pixel_out])),
        ("SHEX", shader(0, ps)),
        ("STAT", statistics(ps, 1)),
    ])


def pixel_mrt_dxbc():
    ps = pixel_mrt_program()
    color_in = ("COLOR", 0, 0, 3, 0, 15, 15)
    target0 = ("SV_Target", 0, 64, 3, 0, 15, 0)
    target1 = ("SV_Target", 1, 64, 3, 1, 15, 1)
    return container([
        ("RDEF", reflection(0xffff0500, [], [])),
        ("ISGN", signature([color_in])),
        ("OSGN", signature([target0, target1])),
        ("SHEX", shader(0, ps)),
        ("STAT", statistics(ps, 0)),
    ])


def vertex_instanced_program():
    # Transform as in vertex_program, then shift x by half the instance
    # number: the instance ID arrives in v2.x as an integer system value.
    cb0, cb1 = operand("cb", 0, 0), operand("cb", 0, 1)
    return [
        inst("dcl_global_flags"),
        inst("dcl_constant_buffer", operand("cb", 0, 2, mask="xyzw")),
        inst("dcl_input", operand("v", 0, mask="xyzw")),
        inst("dcl_input", operand("v", 1, mask="xyzw")),
        inst("dcl_input_siv", operand("v", 2, mask="x"), [8]),
        inst("dcl_output_siv", operand("o", 0, mask="xyzw"), [1]),
        inst("dcl_output", operand("o", 1, mask="xyzw")),
        inst("dcl_temps", [1]),
        inst("mad", operand("o", 0, mask="xyzw"), operand("v", 0), cb1, cb0),
        inst("utof", operand("r", 0, mask="x"), operand("v", 2, scalar="x")),
        inst("mul", operand("r", 0, mask="x"), operand("r", 0, scalar="x"), imm_float(0.5)),
        inst("add", operand("o", 0, mask="x"), operand("o", 0, scalar="x"), operand("r", 0, scalar="x")),
        inst("mov", operand("o", 1, mask="xyzw"), operand("v", 1)),
        inst("ret"),
    ]


def vertex_instanced_dxbc():
    vs = vertex_instanced_program()
    cb = [("Transform", 32, [("Scale", 0, 16, 1, 3, 4), ("Offset", 16, 16, 1, 3, 4)])]
    resources = [("Transform", 0, 0, 0, 0, 0, 1, 0)]
    position = ("POSITION", 0, 0, 3, 0, 15, 15)
    color_in = ("COLOR", 0, 0, 3, 1, 15, 15)
    instance = ("SV_InstanceID", 0, 8, 1, 2, 1, 1)
    sv_position = ("SV_Position", 0, 1, 3, 0, 15, 0)
    color_out = ("COLOR", 0, 0, 3, 1, 15, 0)
    return container([
        ("RDEF", reflection(0xfffe0500, cb, resources)),
        ("ISGN", signature([position, color_in, instance])),
        ("OSGN", signature([sv_position, color_out])),
        ("SHEX", shader(1, vs)),
        ("STAT", statistics(vs, 1)),
    ])


def textured_rts0_payload() -> bytes:
    # Version 1, three parameters: eight 32-bit constants at b0, a descriptor
    # table with one SRV range (t0) and a descriptor table with one sampler
    # range (s0). Range payloads are 20 bytes after the 8-byte table header.
    out = bytearray()
    out += struct.pack("<6I", 1, 3, 24, 0, 0, 0)
    payload = 24 + 12 * 3
    bodies = bytearray()
    entries = [(1, 0, payload)]
    bodies += struct.pack("<3I", 0, 0, 8)
    for range_kind, register in ((0, 0), (3, 0)):
        table_start = payload + len(bodies)
        range_start = table_start + 8
        entries.append((0, 0, table_start))
        bodies += struct.pack("<2I", 1, range_start)
        bodies += struct.pack("<5I", range_kind, 1, register, 0, 0)
    for kind, visibility, start in entries:
        out += struct.pack("<3I", kind, visibility, start)
    end = payload + len(bodies)
    struct.pack_into("<I", out, 16, end)
    return bytes(out + bodies)


def graphics_rts0_payload() -> bytes:
    # Version 1, one parameter: eight 32-bit constants at b0, all-stage
    # visibility. Same blob layout as the compute payload.
    out = bytearray()
    out += struct.pack("<6I", 1, 1, 24, 0, 0, 0)
    payload = 24 + 12 * 1
    bodies = struct.pack("<3I", 0, 0, 8)
    entries = [(1, 0, payload)]
    for kind, visibility, start in entries:
        out += struct.pack("<3I", kind, visibility, start)
    end = payload + len(bodies)
    struct.pack_into("<I", out, 16, end)
    return bytes(out + bodies)


def rts0_payload() -> bytes:
    # Version 1, three parameters: 32-bit constants (b0, four words), a root
    # SRV descriptor (t0) and a descriptor table with one UAV range (u0).
    out = bytearray()
    out += struct.pack("<6I", 1, 3, 24, 0, 0, 0)
    payload = 24 + 12 * 3
    entries = []
    bodies = bytearray()
    entries.append((1, 0, payload + len(bodies)))
    bodies += struct.pack("<3I", 0, 0, 4)
    entries.append((3, 0, payload + len(bodies)))
    bodies += struct.pack("<2I", 0, 0)
    # Descriptor table: one range — UAV (range type 2) at u0, one descriptor,
    # offset zero from the table start. Range payload lives after the
    # 8-byte table header. Version-1 ranges are 20 bytes.
    table_start = payload + len(bodies)
    range_start = table_start + 8
    entries.append((0, 0, table_start))
    bodies += struct.pack("<2I", 1, range_start - table_start + 0)
    # The second word is the offset *from the blob start* per the codec:
    # patch below once absolute positions are known.
    bodies = bodies[:-8]
    bodies += struct.pack("<2I", 1, range_start)
    bodies += struct.pack("<5I", 2, 1, 0, 0, 0)
    for kind, visibility, start in entries:
        out += struct.pack("<3I", kind, visibility, start)
    end = payload + len(bodies)
    struct.pack_into("<I", out, 16, end)
    return bytes(out + bodies)


def c_array(name: str, data: bytes) -> str:
    lines = [f"static const unsigned char {name}[] = {{"]
    for offset in range(0, len(data), 16):
        chunk = ",".join(f"0x{b:02x}" for b in data[offset : offset + 16])
        lines.append(f"    {chunk},")
    lines.append("};")
    return "\n".join(lines)


def build() -> str:
    shader = (HERE / "compute.dxbc").read_bytes()
    blob = rts0_payload()
    return (
        "// SPDX-License-Identifier: GPL-3.0-or-later\n"
        "// Generated by generate.py; do not edit.\n"
        + c_array("compute_dxbc", shader)
        + "\n"
        + c_array("rts0_blob", blob)
        + "\n"
        + c_array("vertex_dxbc", vertex_dxbc())
        + "\n"
        + c_array("pixel_dxbc", pixel_dxbc())
        + "\n"
        + c_array("graphics_rts0_blob", graphics_rts0_payload())
        + "\n"
        + c_array("pixel_textured_dxbc", pixel_textured_dxbc())
        + "\n"
        + c_array("textured_rts0_blob", textured_rts0_payload())
        + "\n"
        + c_array("vertex_instanced_dxbc", vertex_instanced_dxbc())
        + "\n"
        + c_array("pixel_mrt_dxbc", pixel_mrt_dxbc())
        + "\n"
    )


def main() -> int:
    target = HERE / "shaders.h"
    content = build()
    if "--check" in sys.argv:
        if not target.exists() or target.read_text() != content:
            print("shaders.h is stale; run generate.py", file=sys.stderr)
            return 1
        return 0
    target.write_text(content)
    return 0


if __name__ == "__main__":
    sys.exit(main())
