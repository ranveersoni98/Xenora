"""Validation and freshness tests for crates/loader/generate_x86.py."""

import importlib.util
import re
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("generate_x86", ROOT / "crates/loader/generate_x86.py")
generate_x86 = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(generate_x86)

REGISTRY = (ROOT / "crates/loader/x86/instructions.toml").read_text()


class GenerateX86(unittest.TestCase):
    def rejects(self, text, message):
        with self.assertRaisesRegex(generate_x86.RegistryError, message):
            generate_x86.load(text)

    def form(self, body):
        return REGISTRY + "\n[[form]]\n" + body

    def test_committed_table_is_fresh_and_deterministic(self):
        first = generate_x86.generate(*generate_x86.load(REGISTRY))
        self.assertEqual(first, generate_x86.generate(*generate_x86.load(REGISTRY)))
        self.assertEqual(first, (ROOT / "crates/loader/src/x86_table.rs").read_text())

    def test_sign_extension_cannot_claim_mov_immediate_opcodes(self):
        # The defect that started this work: BE/BF in the one-byte map.
        for opcode in (0xBE, 0xBF):
            self.rejects(
                self.form(f'op = "movsx"\nopcode = {opcode}\nenc = "reg_rm"\nsize = "v"\nsrc = "b"'),
                "overlapping encoding")

    def test_every_mov_immediate_opcode_is_a_mov(self):
        _operations, forms, _lane_rules = generate_x86.load(REGISTRY)
        for opcode in range(0xB0, 0xC0):
            owners = [f["op"] for f in forms if f["map"] == "1"
                      and f["opcode"] <= opcode < f["opcode"] + f["count"]]
            self.assertEqual(owners, ["mov"])

    def test_overlaps_are_rejected(self):
        self.rejects(self.form('op = "nop"\nopcode = 0x90\nenc = "none"\nsize = "n"'), "overlapping")
        self.rejects(self.form('op = "nop"\nopcode = 0x57\nenc = "none"\nsize = "n"'), "overlapping")
        self.rejects(self.form('op = "not"\nopcode = 0xF7\ndigit = 2\nenc = "rm"\nsize = "v"'), "overlapping")
        self.rejects(self.form('op = "not"\nopcode = 0xF7\nenc = "rm"\nsize = "v"'), "overlapping")

    def test_prefixes_and_escapes_are_not_instructions(self):
        for opcode in (0x0F, 0x48, 0x66, 0xF0):
            self.rejects(self.form(f'op = "nop"\nopcode = {opcode}\nenc = "none"\nsize = "n"'), "prefix or escape")

    def test_contradictory_operands_are_rejected(self):
        self.rejects(self.form('op = "lea"\nopcode = 0xD7\nenc = "reg_rm"\nsize = "v"\nmemory_only = true\nregister_only = true'), "contradict")
        self.rejects(self.form('op = "nop"\nopcode = 0xD7\nenc = "none"\nsize = "n"\nmemory_only = true'), "without ModRM")
        self.rejects(self.form('op = "nop"\nopcode = 0xD7\nenc = "none"\nsize = "n"\nimm = "ib"'), "not valid for none")
        self.rejects(self.form('op = "nop"\nopcode = 0xD7\ndigit = 1\nenc = "none"\nsize = "n"'), "digit needs")
        self.rejects(self.form('op = "nop"\nopcode = 0xD4\ncount = 8\nenc = "none"\nsize = "n"'), "aligned")

    def test_mandatory_prefix_cannot_shadow_an_operand_size(self):
        # 66 0F AF is a 16-bit IMUL, and 66 0F 6E is a MOVD; neither may be both.
        self.rejects(self.form('op = "paddb"\nmap = "0f"\nprefix = "66"\nopcode = 0xAF\nenc = "xmm_rm"\nsize = "x"\nsrc = "x"'), "both an operand size")
        self.rejects(self.form('op = "imul2"\nmap = "0f"\nopcode = 0x6E\nenc = "reg_rm"\nsize = "v"'), "both an operand size")

    def test_vector_operand_rules(self):
        self.rejects(self.form('op = "paddb"\nmap = "0f"\nprefix = "66"\nopcode = 0xF0\nenc = "xmm_rm"\nsize = "x"'), "source size")
        self.rejects(self.form('op = "paddb"\nmap = "0f"\nprefix = "66"\nopcode = 0xF0\nenc = "xmm_rm"\nsize = "v"\nsrc = "x"'), "XMM size")
        self.rejects(self.form('op = "movq"\nmap = "0f"\nprefix = "66"\nopcode = 0xF0\nenc = "xmm_rm"\nsize = "x"\nsrc = "q"\nunaligned = true'), "alignment applies")
        self.rejects(self.form('op = "nop"\nprefix = "66"\nopcode = 0xD7\nenc = "none"\nsize = "n"'), "no opcode table for prefix '66' in map 1")

    def test_three_byte_maps_need_a_prefix_with_a_table(self):
        # Synthetic forms at an unclaimed legacy opcode test table placement.
        # The unprefixed 0F 38 table was added for MOVBE; F2 selects CRC32.
        accepted = {
            ("0f38", ""): ("THREE_BYTE_38_NP", 'op = "movbe"\nenc = "reg_rm"\nsize = "v"\nmemory_only = true'),
            ("0f38", "f2"): ("THREE_BYTE_38_F2", 'op = "crc32"\nenc = "reg_rm"\nsize = "v"'),
            ("0f38", "66"): ("THREE_BYTE_38_66", 'op = "pshufb"\nenc = "xmm_rm"\nsize = "x"\nsrc = "x"'),
            ("0f3a", "66"): ("THREE_BYTE_3A_66", 'op = "pshufb"\nenc = "xmm_rm"\nsize = "x"\nsrc = "x"'),
        }
        for opcode_map in ("0f38", "0f3a"):
            for prefix in ("", "66", "f2", "f3"):
                location = f'map = "{opcode_map}"\nprefix = "{prefix}"\nopcode = 0xF5\n'
                if (opcode_map, prefix) not in accepted:
                    self.rejects(self.form(location + 'op = "pshufb"\nenc = "xmm_rm"\nsize = "x"\nsrc = "x"'),
                                 f"no opcode table for prefix {prefix!r} in map {opcode_map}")
                    continue
                table, shape = accepted[opcode_map, prefix]
                operations, forms, lane_rules = generate_x86.load(self.form(location + shape))
                indices = [i for i, f in enumerate(forms) if "vex" not in f
                           and (f["map"], f["prefix"], f["opcode"]) == (opcode_map, prefix, 0xF5)]
                self.assertEqual(len(indices), 1)
                entry = f"Entry::Form({indices[0]})"
                tables = generate_x86.generate(operations, forms, lane_rules).split("pub static ")
                holding = [t for t in tables if entry in t]
                self.assertEqual([t.split(":")[0] for t in holding], [table])
                entries = re.findall(r"Entry::(?:Unsupported|Form\(\d+\)|Group\(\d+\))", holding[0])
                self.assertEqual(len(entries), 256)
                self.assertEqual(entries[0xF5], entry)

        self.rejects(self.form('op = "pshufb"\nmap = "0f39"\nopcode = 0xF5\nenc = "xmm_rm"\nsize = "x"\nsrc = "x"'),
                     "unknown map")
        # MOVBE and CRC32 occupy the same opcodes in distinct tables.
        # Intel SDM Vol. 2: MOVBE uses 0F 38 F0/F1 /r, CRC32 uses F2 0F 38 F0/F1 /r.
        _operations, forms, _lane_rules = generate_x86.load(REGISTRY)
        actual = [(f["op"], f["prefix"], f["opcode"], f["enc"], f["size"], f["src"], bool(f.get("memory_only")))
                  for f in forms if "vex" not in f and f["map"] == "0f38" and f["opcode"] in (0xF0, 0xF1)]
        self.assertCountEqual(actual, [
            ("movbe", "", 0xF0, "reg_rm", "v", "", True),
            ("movbe", "", 0xF1, "rm_reg", "v", "", True),
            ("crc32", "f2", 0xF0, "reg_rm", "v", "b", False),
            ("crc32", "f2", 0xF1, "reg_rm", "v", "", False),
        ])
        for prefix in ("", "f2"):
            self.rejects(self.form(f'op = "pshufb"\nmap = "0f38"\nprefix = "{prefix}"\nopcode = 0xF0\n'
                                   'enc = "xmm_rm"\nsize = "x"\nsrc = "x"'), "overlapping encoding")

    def test_a_lane_is_fixed_by_source_or_wide_by_size(self):
        form = 'op = "pinsrb"\nmap = "0f3a"\nprefix = "66"\nopcode = 0xF0\nenc = "{}"\nimm = "ub"\n{}'
        for encoding in ("xmm_gpr_imm", "gpr_xmm_imm"):
            for shape in ('size = "x"', 'size = "x"\nsrc = "q"', 'size = "x"\nsrc = "x"', 'size = "y"\nsrc = "d"', 'size = "y"\nsrc = "b"',
                          'size = "v"', 'size = "q"'):
                self.rejects(self.form(form.format(encoding, shape)), "a lane is")
            for shape in ('size = "x"\nsrc = "b"', 'size = "x"\nsrc = "w"', 'size = "x"\nsrc = "d"', 'size = "y"'):
                generate_x86.load(self.form(form.format(encoding, shape)))

    def test_only_ptest_and_the_string_compares_write_flags_in_the_three_byte_maps(self):
        operations, forms, _lane_rules = generate_x86.load(REGISTRY)
        writers = {form["op"] for form in forms
                   if form["map"] in ("0f38", "0f3a") and operations[form["op"]]["writes"]}
        # PTEST and the string compares write the complete flag set. The BMI
        # forms write the partial sets the manuals define — ANDN clears CF and
        # OF and writes ZF and SF with PF and AF undefined, for example — which
        # is exact where it matters: every BMI form is VEX-encoded and so runs
        # on the shared semantics, never under native dead-flag elimination.
        # VTESTPS and VTESTPD write the complete set as well: ZF and CF carry
        # the sign-bit reductions and the rest are cleared.
        legacy = {"ptest", "testps", "testpd", "pcmpestri", "pcmpestrm", "pcmpistri", "pcmpistrm"}
        bmi = {"andn", "bextr", "blsi", "blsmsk", "blsr", "bzhi"}
        self.assertEqual(writers, legacy | bmi)
        for op in legacy:
            self.assertEqual(operations[op]["writes"], set(generate_x86.FLAGS))
        for op in bmi:
            self.assertNotEqual(operations[op]["writes"], set(generate_x86.FLAGS))

    def test_length_registers_set_the_operand_size_of_a_string_compare(self):
        form = 'op = "pcmpestri"\nmap = "0f3a"\nprefix = "66"\nopcode = 0xF0\nenc = "xmm_rm_length"\nimm = "ub"\n{}'
        generate_x86.load(self.form(form.format('size = "y"\nsrc = "x"')))
        self.rejects(self.form(form.format('size = "x"\nsrc = "x"')), "XMM size")
        self.rejects(self.form(form.format('size = "y"')), "source size")

    def vex(self, **changes):
        entry = {"op": '"vperm2f128"', "map": '"0f3a"', "prefix": '"66"', "opcode": "0xF0", "enc": '"xmm_rm_imm"',
                 "length": '"256"', "w": '"0"', "src": '"v"', "nds": "true"} | changes
        return REGISTRY + "\n[[vex]]\n" + "".join(f"{k} = {v}\n" for k, v in entry.items() if v is not None)

    def test_vex_forms_are_validated(self):
        operations, forms, _lane_rules = generate_x86.load(self.vex())
        self.assertEqual(forms[-1]["vex"], {"key": 3 << 10 | 1 << 8 | 0xF0, "digit": None, "length": True, "w": False,
                                            "memory": 0, "nds": True, "vsib": False})
        rejected = [({"map": '"1"'}, "unknown map"), ({"prefix": '"67"'}, "unknown prefix"),
                    ({"length": '"512"'}, "unknown length"), ({"length": None}, "unknown length"),
                    ({"w": '"2"'}, "unknown w"), ({"op": '"nothing"'}, "unknown op"), ({"lock": "true"}, "unknown keys"),
                    ({"opcode": "0x100"}, "out of range"), ({"enc": '"gpr_xmm"', "src": None}, "no register"),
                    ({"src": None}, "source size"), ({"src": '"q"', "aligned": "true"}, "alignment"),
                    ({"memory_only": "true", "register_only": "true"}, "contradict"),
                    ({"enc": '"rm_xmm"'}, "a store takes no source"),
                    ({"enc": '"none"', "src": None, "nds": None, "digit": "1"}, "without ModRM"),
                    ({"digit": "8"}, "a digit is 0-7"),
                    ({"enc": '"gpr_xmm_imm"', "src": '"b"'}, "no register"),
                    ({"enc": '"reg_xmm_imm"'}, "no register"), ({"enc": '"xmm_rm_length"'}, "no register"),
                    ({"enc": '"xmm_gpr_imm"'}, "a lane is"), ({"enc": '"xmm_gpr_imm"', "src": '"x"'}, "a lane is"),
                    ({"enc": '"gpr_xmm_imm"', "src": '"q"', "nds": None}, "a lane is"),
                    ({"enc": '"rm_imm_xmm"'}, "needs VEX.vvvv and a register"),
                    ({"enc": '"rm_imm_xmm"', "register_only": "true", "nds": None}, "needs VEX.vvvv and a register")]
        for changes, message in rejected:
            self.rejects(self.vex(**changes), message)

    def test_vex_immediates_follow_the_encoding(self):
        for enc, changes in (("rm_imm_xmm", {"register_only": "true"}), ("xmm_rm_length", {"nds": None}),
                             ("xmm_gpr_imm", {"src": '"w"'}), ("gpr_xmm_imm", {"src": None, "nds": None}),
                             ("reg_xmm_imm", {"nds": None}), ("xmm_rm_imm", {})):
            form = generate_x86.load(self.vex(enc=f'"{enc}"', **changes))[1][-1]
            self.assertEqual(form["imm"], "ub", enc)
        for enc, changes in (("xmm_rm", {}), ("xmm_gpr", {"src": None}), ("reg_xmm", {"nds": None})):
            form = generate_x86.load(self.vex(enc=f'"{enc}"', **changes))[1][-1]
            self.assertEqual(form["imm"], "", enc)

    def test_vex_forms_overlap_only_if_every_field_does(self):
        twice = lambda **second: self.vex() + self.vex(**second)[len(REGISTRY):]
        self.rejects(twice(), "overlapping encoding")
        self.rejects(twice(length='"any"'), "overlapping encoding")
        self.rejects(twice(w='"any"'), "overlapping encoding")
        self.rejects(twice(memory_only="true"), "overlapping encoding")
        for apart in ({"length": '"128"'}, {"w": '"1"'}, {"opcode": "0xF1"}, {"prefix": None}, {"map": '"0f38"'}):
            generate_x86.load(twice(**apart))
        split = self.vex(memory_only="true") + self.vex(register_only="true")[len(REGISTRY):]
        generate_x86.load(split)
        digits = self.vex(digit="1") + self.vex(digit="2")[len(REGISTRY):]
        generate_x86.load(digits)

    def test_vex_forms_never_enter_the_legacy_tables(self):
        operations, forms, _lane_rules = generate_x86.load(REGISTRY)
        rust = generate_x86.generate(operations, forms, _lane_rules)
        indices = {i for i, form in enumerate(forms) if "vex" in form}
        tables = rust[rust.index("pub static ONE_BYTE"):]
        for index in indices:
            self.assertNotIn(f"Entry::Form({index})", tables)
        keys = re.findall(r"VexForm \{ key: 0x([0-9a-f]+), form: (\d+)", rust)
        self.assertEqual({int(form) for _, form in keys}, indices)
        self.assertEqual([key for key, _ in keys], sorted(key for key, _ in keys))

    def test_lock_needs_a_memory_destination(self):
        # Not a form without ModRM, not one whose ModRM operand is the source,
        # and not one that takes only a register.
        message = "LOCK needs a memory destination"
        self.rejects(self.form('op = "nop"\nopcode = 0xD7\nenc = "none"\nsize = "n"\nlock = true'), message)
        self.rejects(self.form('op = "mov"\nopcode = 0xD7\nenc = "reg_rm"\nsize = "v"\nlock = true'), message)
        self.rejects(self.form('op = "xadd"\nopcode = 0xD7\nenc = "rm_reg"\nsize = "v"\nregister_only = true\nlock = true'), message)

    def test_a_fixed_rm_field_needs_a_register_only_digit_form(self):
        base = 'op = "nop"\nopcode = 0xD9\nenc = "rm_unread"\nsize = "n"\n'
        message = "needs register_only and a digit"
        for value in ("3", "[2, 3]"):
            self.rejects(self.form(base + f"digit = 0\nrm = {value}"), message)
            self.rejects(self.form(base + f"digit = 0\nmemory_only = true\nrm = {value}"), message)
            self.rejects(self.form(base + f"register_only = true\nrm = {value}"), message)
        for value in ("8", "-1", "true", '"3"', "[]", "[8]", "[-1, 7]", "[true]", '["3"]', "[[3]]"):
            self.rejects(self.form(base + f"digit = 0\nregister_only = true\nrm = {value}"), "r/m field value 0-7")
        self.rejects(self.form(base + "digit = 0\nregister_only = true\nrm = [2, 2]"),
                     "duplicate fixed r/m field values")

        # Register-only fixed r/m forms may share a digit only when their
        # masks are disjoint (rdtscp rm=1 and clzero rm=4 share 0F 01 /7);
        # a mask overlapping the committed fninit form (DB /4, rm=3) rejects.
        for value in ("3", "[2, 3]"):
            self.rejects(self.form('op = "nop"\nopcode = 0xDB\ndigit = 4\nenc = "rm_unread"\nsize = "n"\n'
                                   f"register_only = true\nrm = {value}"), "overlapping")
        _ops, forms, _rules = generate_x86.load(
            self.form('op = "nop"\nopcode = 0xDB\ndigit = 4\nenc = "rm_unread"\nsize = "n"\n'
                      "register_only = true\nrm = 2"))
        self.assertIn(("nop", 4), [(f["op"], f["digit"]) for f in forms
                                   if f["map"] == "1" and f["opcode"] == 0xDB])

        # The generated byte is a mask, not the immediate ModRM r/m value.
        # Test both ends of the range, list ordering, and all eight bits.
        for value, mask in [(str(i), 1 << i) for i in range(8)] + [
            ("[0, 7]", 0x81), ("[7, 0]", 0x81), ("[0, 1, 2, 3, 4, 5, 6, 7]", 0xFF),
        ]:
            operations, forms, lane_rules = generate_x86.load(self.form(base + f"digit = 0\nregister_only = true\nrm = {value}"))
            indices = [i for i, f in enumerate(forms) if f["map"] == "1" and f["opcode"] == 0xD9]
            self.assertEqual(len(indices), 1)
            index = indices[0]
            self.assertEqual(forms[index]["rm"], mask)
            rust = generate_x86.generate(operations, forms, lane_rules)
            records = [line for line in rust.splitlines() if line.startswith("    Form {")]
            self.assertIn(f"register_only: true, fixed_rm: Some({mask}),", records[index])
            table = rust.split("pub static ONE_BYTE:", 1)[1].split("\n];", 1)[0]
            entries = re.findall(r"Entry::(?:Unsupported|Form\(\d+\)|Group\(\d+\))", table)
            self.assertEqual(len(entries), 256)
            group = re.fullmatch(r"Entry::Group\((\d+)\)", entries[0xD9])
            self.assertIsNotNone(group)
            groups = rust.split("pub static GROUPS:", 1)[1].split(" = [\n", 1)[1].split("\n];", 1)[0].splitlines()
            expected = [index] + [65535] * 7
            self.assertEqual(groups[int(group.group(1))].strip(), f"{expected},")

    def test_fixed_rm_fields_match_endbr_rdtscp_fninit_and_clzero(self):
        _operations, forms, _lane_rules = generate_x86.load(REGISTRY)
        # Intel SDM Vol. 2: F3 0F 1E FA/FB, 0F 01 F9, DB E3.
        # AMD APM: CLZERO is exactly 0F 01 FC, sharing digit 7 with rdtscp
        # under a disjoint fixed r/m mask.
        fixed = [(f["op"], f["map"], f["prefix"], f["opcode"], f["digit"], f["rm"],
                  f["enc"], f["size"], bool(f.get("register_only")), bool(f.get("memory_only")))
                 for f in forms if f["rm"] is not None]
        self.assertCountEqual(fixed, [
            ("nop", "0f", "f3", 0x1E, 7, 0b00001100, "rm_unread", "n", True, False),
            ("rdtscp", "0f", "", 0x01, 7, 0b00000010, "rm_unread", "n", True, False),
            ("fninit", "1", "", 0xDB, 4, 0b00001000, "rm_unread", "n", True, False),
            ("clzero", "0f", "", 0x01, 7, 0b00010000, "rm_unread", "n", True, False),
        ])
        x87 = [f["op"] for f in forms if f["map"] == "1" and 0xD8 <= f["opcode"] <= 0xDF]
        self.assertEqual(x87, ["fninit"])

    def test_the_lockable_forms_are_ones_the_sdm_allows_to_lock(self):
        # Intel SDM Vol. 2, LOCK: the prefix is allowed on these instructions,
        # and only when the destination is memory. CMP is not among them.
        sdm = {"add", "adc", "and", "btc", "btr", "bts", "cmpxchg", "cmpxchg8b", "cmpxchg16b",
               "dec", "inc", "neg", "not", "or", "sbb", "sub", "xor", "xadd", "xchg"}
        _operations, forms, _lane_rules = generate_x86.load(REGISTRY)
        lockable = [form for form in forms if form.get("lock")]
        operations = {form["op"] for form in lockable}
        self.assertLessEqual(operations, sdm)
        # The registry marks all of them (#198, #447, #451, #971). CMPXCHG16B
        # is the REX.W form of the cmpxchg8b operation, whose size is 32 or
        # 64 bits by REX.W, so it has no name of its own.
        self.assertEqual(operations, sdm - {"cmpxchg16b"})
        pair = [form for form in forms if form["op"] == "cmpxchg8b"]
        self.assertEqual([(f["map"], f["opcode"], f["digit"], f["size"], f.get("memory_only")) for f in pair],
                         [("0f", 0xC7, 1, "y", True)])
        # A form whose destination is a register, or the accumulator, cannot
        # lock, and neither can a form that only takes a register.
        self.assertEqual({form["enc"] for form in lockable}, {"rm_reg", "rm_imm", "rm"})
        self.assertFalse(any(form.get("register_only") for form in lockable))
        self.assertFalse(any(form.get("lock") for form in forms if form["op"] == "cmp"))
        for operation in ("add", "or", "adc", "sbb", "and", "sub", "xor"):
            encodings = {form["enc"]: bool(form.get("lock")) for form in forms if form["op"] == operation}
            self.assertEqual(encodings, {"rm_reg": True, "rm_imm": True, "reg_rm": False, "acc_imm": False},
                             operation)

    def test_a_group_locks_only_its_own_operations(self):
        self.rejects(REGISTRY.replace('lock = ["inc", "dec"]', 'lock = ["inc", "mul"]'), "not in the group")
        self.rejects(REGISTRY.replace('lock = ["bts", "btr", "btc"]', 'lock = ["bts", "shl"]'), "not in the group")

    def test_string_forms_are_the_five_string_operations_without_operands(self):
        _operations, forms, _lane_rules = generate_x86.load(REGISTRY)
        self.assertEqual({form["op"] for form in forms if form["enc"] == "string"},
                         {"movs", "stos", "lods", "scas", "cmps"})
        self.rejects(self.form('op = "movs"\nopcode = 0xD7\nenc = "string"\nsize = "b"\nimm = "ib"'), "not valid for string")
        self.rejects(self.form('op = "movs"\nopcode = 0xD7\nenc = "string"\nsize = "b"\nlock = true'), "LOCK needs a memory destination")

    def test_unknown_vocabulary_is_rejected(self):
        self.rejects(self.form('op = "frob"\nopcode = 0xD7\nenc = "none"\nsize = "n"'), "unknown op")
        self.rejects(self.form('op = "nop"\nopcode = 0xD7\nenc = "none"\nsize = "z"'), "unknown size")
        self.rejects(self.form('op = "nop"\nopcode = 0xD7\nenc = "none"\nsize = "n"\nextra = 1'), "unknown keys")

    def test_lane_binary_execution_rules_are_closed_and_generated(self):
        _operations, forms, lane_rules = generate_x86.load(REGISTRY)
        self.assertEqual(len(lane_rules), 44)
        covered = {rule["op"] for rule in lane_rules}
        self.assertIn("paddb", covered)
        self.assertIn("pmulld", covered)
        for rule in lane_rules:
            self.assertTrue(any(form["op"] == rule["op"] for form in forms), rule["op"])
            self.assertIsInstance(rule["neon"], int, rule["op"])
        rust = generate_x86.generate(_operations, forms, lane_rules)
        self.assertIn("pub enum LaneBinaryKind", rust)
        self.assertIn("pub const fn lane_binary_rule(op: Op)", rust)
        self.assertIn("Op::Pandn => Some(LaneBinaryRule", rust)
        self.assertIn("neon: Some((0x4e601c00, true))", rust)

    def test_lane_binary_execution_rules_are_validated(self):
        pand = 'op = "pand"\nbits = 128\nkind = "bit_and"\nneon = 0x4e201c00\n'
        duplicate = '[[lane_binary]]\n' + pand
        self.rejects(REGISTRY + "\n" + duplicate, "duplicate lane-binary")
        self.rejects(REGISTRY.replace(pand, pand.replace('kind = "bit_and"', 'kind = "mystery"'), 1),
                     "unknown kind")
        self.rejects(REGISTRY.replace(pand, pand.replace('bits = 128', 'bits = 8'), 1),
                     "bitwise rules use 128")
        self.rejects(REGISTRY.replace(pand, pand.replace('neon = 0x4e201c00', 'neon = 0x1_0000_0000'), 1),
                     "32-bit base word")
        paddb = 'op = "paddb"\nbits = 8\nkind = "add_wrap"\nneon = 0x4e208400\n'
        self.rejects(REGISTRY.replace(paddb, paddb.replace('neon = 0x4e208400', 'neon = 0x4e608400'), 1),
                     "NEON arrangement is 16-bit lanes")
        self.rejects(REGISTRY.replace(paddb, paddb + 'swap = "false"\n'), "swap must be true or false")
        no_neon = pand.replace('neon = 0x4e201c00', 'swap = true')
        self.rejects(REGISTRY.replace(pand, no_neon, 1), "swap needs a NEON")
        self.rejects(REGISTRY.replace(pand, pand.replace('op = "pand"', 'op = "nothing"'), 1),
                     "unknown op")

    def test_contradictory_effects_are_rejected(self):
        self.rejects(REGISTRY.replace('bt = { writes = "cf",', 'bt = { writes = "cf sf",', 1), "both written and undefined")
        self.rejects(REGISTRY.replace('clc = { writes = "cf"', 'clc = { writes = "cx"', 1), "unknown flag")
        self.rejects(REGISTRY.replace('ref = "sdm CLC"', 'ref = "blog CLC"', 1), "listed document")


if __name__ == "__main__":
    unittest.main()
