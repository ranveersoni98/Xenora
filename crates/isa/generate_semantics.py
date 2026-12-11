#!/usr/bin/env python3
"""Validate the declarative gfx1030 semantic registry and generate its Rust tables.

  validate   check crates/isa/semantics/rdna2.toml (and the family files it
             includes) against its closed vocabulary
             and the pinned AMD XML snapshot (crates/isa/data/rdna2.jsonl)
  generate   validate, then write crates/isa/src/semantics_gen.rs
  --check    validate and regenerate in memory; exit 1 if the committed file
             differs. Never writes.

The registry is data only. Behaviour is chosen from a closed set of primitives
(crates/isa/src/primitive.rs) by the declared operation, signedness and SCC
effect, never from a mnemonic. Only the Python standard library is used
(tomllib needs Python 3.11 or newer). See docs/shaders/semantic-registry.md.
"""

import argparse
import json
import re
import sys
from pathlib import Path

try:
    import tomllib
except ModuleNotFoundError:  # pragma: no cover - depends on the interpreter
    sys.exit("generate_semantics.py needs Python 3.11 or newer (tomllib)")

ROOT = Path(__file__).resolve().parents[2]
REGISTRY = ROOT / "crates/isa/semantics/rdna2.toml"
SNAPSHOT = ROOT / "crates/isa/data/rdna2.jsonl"
RUST = ROOT / "crates/isa/src/semantics_gen.rs"

SCHEMA = 1
ARCHITECTURE = "gfx1030"

FORM_KEYS = {
    "name", "family", "opcode", "variant", "operation", "signedness", "carry_in",
    "width", "scc", "vcc", "exec", "wave", "operands", "spec", "verify",
}
TOP_KEYS = {
    "schema", "architecture", "source_sha256", "documents", "operand_rules", "form",
    "encoding_variant", "append_after_variants",
}
# An encoding variant is another encoding of a form already in the registry (for
# example the VOP3 `_e64` encoding of a VOP2 form): pure data that names the base
# form, the encoding family, its opcode there and the operand rule of that
# encoding. The rule may redirect the base form's mask to an explicit destination.
VARIANT_KEYS = {"of", "family", "opcode", "operands", "spec", "verify"}
# The assembler suffix LLVM prints for a variant's encoding family.
ASSEMBLY_SUFFIX = {"VOP3": "_e64", "VOP3SDST": "_e64"}

# Control effects select an existing typed instruction and its operand contract.
# The XML records SCC as a separate implicit input. VCC and EXEC predicates
# have fieldless mask inputs instead.
CONTROL_OPERATIONS = {
    "end_program": ("EndProgram", "sopp_end", None),
    "branch": ("Branch", "sopp_branch", None),
    "branch_scc_zero": ("BranchSccZero", "sopp_branch", None),
    "branch_vcc_zero": ("BranchVccZero", "sopp_branch", "OPR_VCC"),
    "branch_exec_zero": ("BranchExecZero", "sopp_branch", "OPR_SDST_EXEC"),
    "branch_exec_nonzero": ("BranchExecNonzero", "sopp_branch", "OPR_SDST_EXEC"),
    "wait_load": ("WaitLoad", "sopp_wait", None),
    "barrier_threadgroup": ("Barrier", "sopp_end", None),
}

# VOP1 integer to binary32 conversions (guide 12.8, pages 138-139; #785).
# The source is a signed or unsigned integer, or one unsigned byte of it.
CONVERSIONS = {
    "cvt_f32": "ConvertToF32",
    "cvt_f32_ubyte0": "ConvertByte0ToF32", "cvt_f32_ubyte1": "ConvertByte1ToF32",
    "cvt_f32_ubyte2": "ConvertByte2ToF32", "cvt_f32_ubyte3": "ConvertByte3ToF32",
}

OPERATIONS = {
    **{name: variant for name, (variant, _, _) in CONTROL_OPERATIONS.items()},
    "add": "Add", "sub": "Sub", "and": "And", "or": "Or", "xor": "Xor",
    "andn2": "AndNot", "orn2": "OrNot", "nand": "Nand", "nor": "Nor", "xnor": "Xnor",
    "andn1": "AndNot0", "orn1": "OrNot0",
    "lshl": "ShiftLeft", "lshr": "LogicalShiftRight", "ashr": "ArithmeticShiftRight",
    "compare": "Compare",
    "not": "Not", "brev": "ReverseBits", "bcnt0": "CountZeros", "bcnt1": "CountOnes",
    "ff0": "FindFirstZero", "ff1": "FindFirstOne", "flbit": "FindLastBit",
    "sext": "SignExtend", "abs": "Absolute",
    "min": "Minimum", "max": "Maximum", "cselect": "Select", "bfm": "BitfieldMask",
    # Masked bit count below the lane (guide 12.12, printed page 184).
    "mbcnt_lo": "MaskedBitCountLo", "mbcnt_hi": "MaskedBitCountHi",
    "mul": "Multiply", "mul_legacy": "MultiplyLegacy", "mul_hi": "MultiplyHigh", "mad": "MultiplyAdd",
    "dot2": "Dot2", "dot4": "Dot4", "dot8": "Dot8",
    "med3": "Median", "bfe": "BitfieldExtract",
    "absdiff": "AbsoluteDifference", "lshl_add": "ShiftLeftAdd",
    "add3": "Add3", "lshl_or": "ShiftLeftOr", "and_or": "AndOr", "or3": "Or3",
    "bfi": "BitfieldInsert", "lshl_add3": "ShiftLeftAdd3", "add_lshl": "AddShiftLeft",
    "alignbit": "AlignBit", "alignbyte": "AlignByte",
    "mul24": "Multiply24", "mul_hi24": "MultiplyHigh24",
    "mov": "Move", "cmov": "ConditionalMove", "swap": "Swap",
    "trunc": "Truncate", "ceil": "Ceiling", "rndne": "RoundNearestEven", "floor": "Floor",
    "bitcmp0": "BitCmp0", "bitcmp1": "BitCmp1",
    # MIMG image sample forms. They have no primitive.rs function: the
    # operation names the texture sample the decoder, reference, interpreters
    # and MSL lowering implement.
    "image_sample_lz": "ImageSampleLz",
    "image_sample_l": "ImageSampleL",
    "image_sample_b": "ImageSampleB",
    "image_sample_d": "ImageSampleD",
    "image_gather4": "ImageGather4",
    "image_load": "ImageLoad",
    "image_load_mip": "ImageLoadMip",
    "image_store": "ImageStore",
    "image_store_mip": "ImageStoreMip",
    "image_get_resinfo": "ImageGetResInfo",
    "ds_write": "DataShareWrite",
    "ds_write_addtid": "DataShareWriteAddTid",
    "ds_permute": "DataSharePermute",
    "ds_swizzle": "DataShareSwizzle",
    "ds_read_addtid": "DataShareReadAddTid",
    "ds_write2": "DataShareWrite2",
    "ds_read": "DataShareRead",
    "ds_read2": "DataShareRead2",
    "ds_atomic_add": "DataShareAtomicAdd",
    "ds_atomic_bitwise": "DataShareAtomicBitwise",
    "ds_atomic_min": "DataShareAtomicMin",
    "ds_atomic_max": "DataShareAtomicMax",
    "ds_atomic_sub": "DataShareAtomicSub",
    "ds_atomic_rsub": "DataShareAtomicRsub",
    "ds_atomic_inc": "DataShareAtomicInc",
    "ds_atomic_dec": "DataShareAtomicDec",
    "ds_atomic_mskor": "DataShareAtomicMskor",
    "ds_atomic_cmpst": "DataShareAtomicCmpst",
    "ds_atomic_exchange": "DataShareAtomicExchange",
    "ds_atomic_exchange2": "DataShareAtomicExchange2",
    # VOP1 integer to binary32 conversions (#785, coordination note on #215).
    **CONVERSIONS,
    # VOP1 half-precision conversions (#2201).
    "cvt_f32_f16": "ConvertF16ToF32",
    "cvt_f16_f32": "ConvertF32ToF16",
    "cvt_f16_u16": "ConvertU16ToF16",
    "cvt_f16_i16": "ConvertI16ToF16",
    # VOP1 FP16 to 16-bit integer conversions (#2201 extension).
    "cvt_u16_f16": "ConvertF16ToU16",
    "cvt_i16_f16": "ConvertF16ToI16",
    # VOP1 binary32 to integer and 4-bit offset conversions (#2209).
    "cvt_u32_f32": "ConvertF32ToU32",
    "cvt_i32_f32": "ConvertF32ToI32",
    "cvt_rpi_i32_f32": "ConvertRpiF32ToI32",
    "cvt_flr_i32_f32": "ConvertFlrF32ToI32",
    "cvt_off_f32_i4": "ConvertI4ToF32",
    # VOP1 binary16 rounding and packed saturation (#2219).
    "trunc_f16": "TruncateF16",
    "floor_f16": "FloorF16",
    "ceil_f16": "CeilingF16",
    "rndne_f16": "RoundNearestEvenF16",
    "sat_pk_u8_i16": "SatPackU8I16",
    # VOP1 binary16 fractional part and free exponent (#2221).
    "fract_f16": "FractF16",
    "frexp_mant_f16": "FrexpMantF16",
    "frexp_exp_i16_f16": "FrexpExpI16F16",
    # VOP1 binary32 fractional part and free exponent (#2223).
    "fract_f32": "FractF32",
    "frexp_mant_f32": "FrexpMantF32",
    "frexp_exp_i32_f32": "FrexpExpI32F32",
    # VOP2 binary16 arithmetic (#2226).
    "add_f16": "AddF16",
    "sub_f16": "SubF16",
    "mul_f16": "MulF16",
    "min_f16": "MinF16",
    "max_f16": "MaxF16",
    "fmac_f16": "FmacF16",
    "fma_f16": "FmaF16",
    "pack_b32_f16": "PackB32F16",
    "ldexp_f16": "LdexpF16",
    "min3_f16": "Min3F16",
    "max3_f16": "Max3F16",
    "med3_f16": "Med3F16",
    "cvt_pkrtz_f16_f32": "CvtPkrtzF16F32",
}
# MIMG image operations. Their operand rule has kind "image"; behaviour comes
# from the MIMG contract (docs/shaders/mimg.md), not from a primitive function.
IMAGE_OPERATIONS = {
    "image_sample_lz", "image_sample_l", "image_load", "image_load_mip",
    "image_store", "image_store_mip", "image_get_resinfo", "image_sample_b",
        "image_gather4", "image_sample_d",
}
# Unary operations read one source; they need an operand rule of the unary kind.
UNARY = {
    "not", "brev", "bcnt0", "bcnt1", "ff0", "ff1", "flbit", "sext", "abs",
    "trunc", "ceil", "rndne", "floor",
    *CONVERSIONS,
    "cvt_f32_f16", "cvt_f16_f32", "cvt_f16_u16", "cvt_f16_i16",
    "cvt_u16_f16", "cvt_i16_f16", "cvt_u32_f32", "cvt_i32_f32",
    "cvt_rpi_i32_f32", "cvt_flr_i32_f32", "cvt_off_f32_i4",
    "trunc_f16", "floor_f16", "ceil_f16", "rndne_f16", "sat_pk_u8_i16",
    "fract_f16", "frexp_mant_f16", "frexp_exp_i16_f16",
    "fract_f32", "frexp_mant_f32", "frexp_exp_i32_f32",
}
# Binary32 rounding to an integral value (guide 12.8). They take float operands only.
FLOAT_ROUNDING = {"trunc", "ceil", "rndne", "floor"}
# ---- VOP2 binary32 arithmetic (#784) ----
# V_ADD/SUB/SUBREV/MUL/MIN/MAX_F32 (guide 12.7, pages 131-133) reuse these
# operation names with signedness float; only the vop2_f32 rule takes them.
VOP2_FLOAT_ARITHMETIC = {"add", "sub", "mul", "mul_legacy", "min", "max"}
# ---- end VOP2 binary32 arithmetic (#784) ----
# Sign extension reads only the low source_bits of S0 (required for sext only).
SOURCE_BITS_KEY = "source_bits"
SOURCE_BITS = {8, 16}
# Compares take a relation (S0 on the left) and set SCC to whether it holds.
RELATION_KEY = "relation"
RELATIONS = {
    "eq": "Equal", "lg": "NotEqual", "gt": "Greater", "ge": "GreaterOrEqual",
    "lt": "Less", "le": "LessOrEqual", "f": "False", "t": "True",
    # ---- VOPC binary32 compares (#786): relations that exist only for floats ----
    # Guide 12.9 Table 61 (pages 152-153): O and U test for NaN operands; the N*
    # forms are the negations of LT..GE and so hold on unordered inputs.
    "o": "Ordered", "u": "Unordered", "nge": "NotGreaterOrEqual", "nlg": "NotLessOrGreater",
    "ngt": "NotGreater", "nle": "NotLessOrEqual", "neq": "NotEqualOrUnordered", "nlt": "NotLess",
}
# F and T exist only as VOPC compares (guide Table 59 offsets 0 and 7).
VECTOR_ONLY_RELATIONS = {"f", "t"}
# Guide 12.9 Tables 59 and 61: integer VOPC opcodes are the group base
# for the operand width and signedness plus the relation offset.
VOPC_INTEGER_BASES = {
    16: {"signed": 136, "unsigned": 168},
    32: {"signed": 128, "unsigned": 192},
    64: {"signed": 160, "unsigned": 224},
}
VOPC_RELATION_OFFSETS = {"f": 0, "lt": 1, "eq": 2, "le": 3, "gt": 4, "lg": 5, "ge": 6, "t": 7}
# ---- VOPC binary32 compares (#786) ----
# Guide 12.9 Table 61 (pages 152-153): V_CMP_*_F32 is opcode 0 + offset, with
# sixteen relations; TRU (offset 15) is declared as relation "t".
VOPC_F32_BASE = 0
VOPC_F32_RELATION_OFFSETS = {
    "f": 0, "lt": 1, "eq": 2, "le": 3, "gt": 4, "lg": 5, "ge": 6, "o": 7,
    "u": 8, "nge": 9, "nlg": 10, "ngt": 11, "nle": 12, "neq": 13, "nlt": 14, "t": 15,
}
# The operand rule of the float compares; the only rule whose forms are float compares.
VOPC_F32_RULE = "vopc_vcc_f32"
# The operand rules whose forms take binary32 operands, and the operations each
# of them takes: the VOP1 rounding set, the VOP2 binary32 arithmetic (#784) and
# the VOPC binary32 compares (#786). The rule decides, not the operation name:
# an integer add shares the operation name `add` with the binary32 one, and
# only the `vop2_f32` rule takes it.
FLOAT_RULE_OPERATIONS = {
    "vop1_f32": FLOAT_ROUNDING
    | {
        "cvt_f16_f32", "cvt_u32_f32", "cvt_i32_f32", "cvt_rpi_i32_f32",
        "cvt_flr_i32_f32",
        "fract_f32", "frexp_mant_f32", "frexp_exp_i32_f32",
    },
    "vop1_half_to_f32": {"cvt_f32_f16"},
    "vop1_half_round": {
        "trunc_f16", "floor_f16", "ceil_f16", "rndne_f16",
        "fract_f16", "frexp_mant_f16", "frexp_exp_i16_f16",
    },
    "vop1_half_from_f32": {"cvt_f16_f32"},
    "vop2_f32": VOP2_FLOAT_ARITHMETIC | {"cvt_pkrtz_f16_f32"},
    "vop2_f16": {
        "add_f16", "sub_f16", "mul_f16", "min_f16", "max_f16", "fmac_f16",
    },
    "vop2_f32_legacy": {"mul_legacy"},
    "vop3_f32_legacy": {"mul_legacy"},
    "vop3_f16": {
        "add_f16", "sub_f16", "mul_f16", "min_f16", "max_f16", "fmac_f16",
    },
    "vop3_f16_ternary": {"fma_f16", "min3_f16", "max3_f16", "med3_f16"},
    "vop3_pack_f16": {"pack_b32_f16"},
    "vop3_f16_ldexp": {"ldexp_f16"},
    "vop3_f32_ternary": {"med3"},
    VOPC_F32_RULE: {"compare"},
}
# (relation, signedness) -> primitive. Equality does not depend on signedness,
# so both declared signednesses of EQ and LG share one primitive.
COMPARE_PRIMITIVES = {
    ("eq", "signed"): "eq_b32", ("eq", "unsigned"): "eq_b32",
    ("lg", "signed"): "ne_b32", ("lg", "unsigned"): "ne_b32",
    ("gt", "signed"): "gt_i32", ("gt", "unsigned"): "gt_u32",
    ("ge", "signed"): "ge_i32", ("ge", "unsigned"): "ge_u32",
    ("lt", "signed"): "lt_i32", ("lt", "unsigned"): "lt_u32",
    ("le", "signed"): "le_i32", ("le", "unsigned"): "le_u32",
    ("f", "signed"): "false_b32", ("f", "unsigned"): "false_b32",
    ("t", "signed"): "true_b32", ("t", "unsigned"): "true_b32",
    # ---- VOPC binary32 compares (#786): IEEE 754 relations on the f32 bits ----
    ("f", "float"): "false_b32", ("lt", "float"): "lt_f32", ("eq", "float"): "eq_f32",
    ("le", "float"): "le_f32", ("gt", "float"): "gt_f32", ("lg", "float"): "lg_f32",
    ("ge", "float"): "ge_f32", ("o", "float"): "o_f32", ("u", "float"): "u_f32",
    ("nge", "float"): "nge_f32", ("nlg", "float"): "nlg_f32", ("ngt", "float"): "ngt_f32",
    ("nle", "float"): "nle_f32", ("neq", "float"): "neq_f32", ("nlt", "float"): "nlt_f32",
    ("t", "float"): "true_b32",
}
# Logical operations take untyped bits; arithmetic ones never do. Shifts take
# the signedness their primitive names, and their S1 is an unsigned count.
LOGICAL = {
    "and", "or", "xor", "andn2", "orn2", "nand", "nor", "xnor",
    "andn1", "orn1",
    "not", "brev", "bcnt0", "bcnt1", "ff0", "ff1", "cselect", "bfm", "swap",
    "bitcmp0", "bitcmp1",
}
ARITHMETIC = {
    "add", "sub", "min", "max", "mul", "mul_legacy", "mul_hi", "mad", "dot2", "dot4", "dot8",
    "med3", "bfe", "absdiff", "lshl_add", "mul24", "mul_hi24",
}
SHIFTS = {"lshl", "lshr", "ashr"}
# Operations whose S1 is an unsigned control word (a shift count, bit-field
# descriptor or bit index), so the XML gives it FMT_NUM_U32 whatever S0's width.
CONTROL_S1 = SHIFTS | {"bfe", "bitcmp0", "bitcmp1"}
# Width-limited control inputs whose XML operand is narrower than the data
# inputs. The alignment forms read only the low bits of SRC2, so requiring the
# XML U8 format keeps the reduced width explicit instead of silently widening it.
CONTROL_FIELD_BITS = {
    "alignbit": {"SRC2": 8},
    "alignbyte": {"SRC2": 8},
}

# Operations that always read SCC: the select condition. They need carry_in scc.
SCC_READERS = {"cselect", "cmov"}
# XML number formats a source may have for each declared signedness.
SOURCE_FORMATS = {
    "signed": {"FMT_NUM_I32"},
    "unsigned": {"FMT_NUM_U32"},
    "bitwise": {"FMT_NUM_U32", "FMT_NUM_B32"},
    "float": {"FMT_NUM_F32"},
}
# Source number formats for the conversion forms whose source width differs
# from the destination width or from the form signedness (guide 12.8).
SOURCE_FORMATS_BY_OPERATION = {
    "add_f16": {"FMT_NUM_F16"},
    "sub_f16": {"FMT_NUM_F16"},
    "mul_f16": {"FMT_NUM_F16"},
    "min_f16": {"FMT_NUM_F16"},
    "max_f16": {"FMT_NUM_F16"},
    "fmac_f16": {"FMT_NUM_F16"},
    "fma_f16": {"FMT_NUM_F16"},
    "pack_b32_f16": {"FMT_NUM_F16"},
    "ldexp_f16": {"FMT_NUM_F16"},
    "min3_f16": {"FMT_NUM_F16"},
    "max3_f16": {"FMT_NUM_F16"},
    "med3_f16": {"FMT_NUM_F16"},
    "cvt_f32_f16": {"FMT_NUM_F16"},
    "trunc_f16": {"FMT_NUM_F16"},
    "floor_f16": {"FMT_NUM_F16"},
    "ceil_f16": {"FMT_NUM_F16"},
    "rndne_f16": {"FMT_NUM_F16"},
    "sat_pk_u8_i16": {"FMT_NUM_PK2_I16"},
    "fract_f16": {"FMT_NUM_F16"},
    "frexp_mant_f16": {"FMT_NUM_F16"},
    "frexp_exp_i16_f16": {"FMT_NUM_F16"},
    "cvt_f16_u16": {"FMT_NUM_U16"},
    "cvt_f16_i16": {"FMT_NUM_I16"},
    "cvt_u16_f16": {"FMT_NUM_F16"},
    "cvt_i16_f16": {"FMT_NUM_F16"},
}
# Optional keys: required exactly when the condition holds.
SHIFT_KEY = "shift_count_bits"
# Shift-and-add declares its fixed S0 shift (required for lshl_add only).
SHIFT_AMOUNT_KEY = "shift_amount"
SHIFT_AMOUNTS = {1, 2, 3, 4}
# Vector forms whose guide pseudocode reads S1 before S0 (D = op(S1, S0))
# declare it; the XML records no operand order.
SOURCE_ORDER_KEY = "source_order"
SOURCE_ORDERS = {"reversed"}
SIGNEDNESS = {"unsigned": "Unsigned", "signed": "Signed", "bitwise": "Bitwise", "float": "Float"}
CARRY_IN = {"none": "None", "scc": "Scc", "vcc": "Vcc"}
SCC = {
    "unchanged": "Unchanged",
    "carry_out": "CarryOut",
    "borrow": "Borrow",
    "signed_overflow": "SignedOverflow",
    "nonzero": "Nonzero",
    "relation": "Relation",
    "selected_src0": "SelectedSrc0",
}
# lane_mask: the Wave32 compare or carry result written to VCC_LO.
# sdst_lane_mask: the Wave32 compare result written to explicit VOP3A SDST.
# EXEC writes such as v_cmpx have no contract, so exec must stay unchanged.
MASK = {"unchanged": "Unchanged", "lane_mask": "LaneMask", "sdst_lane_mask": "SdstLaneMask"}
# Effects on the EXEC mask. `exec_save` writes the combined result to EXEC_LO and
# leaves the previous EXEC_LO in the destination; `exec_write` writes the combined
# result to both EXEC_LO and the destination. Guide 12.3, printed pages 117-122.
EXEC = {"unchanged": "Unchanged", "exec_save": "ExecSave", "exec_write": "ExecWrite"}
# The operations that combine S0 with EXEC_LO. The EXEC operand is the second one,
# except for andn1 and orn1, which negate the first.
EXEC_COMBINE = {"and", "or", "xor", "andn2", "orn2", "nand", "nor", "xnor", "andn1", "orn1"}
WAVE = {"any": "Any", "wave32": "Wave32"}
# The synthetic compute fixture ABI fixes the wave size for these operand-rule
# kinds and for the VCC-reading VOP2 rule. Other forms declare "any".
DS_D16_READS = {
    "DS_READ_U8_D16": (8, "unsigned"),
    "DS_READ_U8_D16_HI": (8, "unsigned"),
    "DS_READ_I8_D16": (8, "signed"),
    "DS_READ_I8_D16_HI": (8, "signed"),
    "DS_READ_U16_D16": (16, "unsigned"),
    "DS_READ_U16_D16_HI": (16, "unsigned"),
}
DS_D16_WRITES = {"DS_WRITE_B8_D16_HI": 8, "DS_WRITE_B16_D16_HI": 16}
DS_NARROW_READS = {**DS_D16_READS, "DS_READ_I8": (8, "signed"), "DS_READ_U8": (8, "unsigned"), "DS_READ_I16": (16, "signed"), "DS_READ_U16": (16, "unsigned")}
DS_NARROW_WRITES = {**DS_D16_WRITES, "DS_WRITE_B8": 8, "DS_WRITE_B16": 16}
DS_ATOMIC_DUAL = {"ds_atomic_mskor", "ds_atomic_cmpst"}
DS_ATOMIC_FLOAT = {
    "ds_atomic_add": {"DS_ADD_F32", "DS_ADD_RTN_F32"},
    "ds_atomic_cmpst": {"DS_CMPST_F32", "DS_CMPST_RTN_F32"},
}
DS_ATOMIC_PAIR = "ds_atomic_exchange2"
DS_ATOMIC_BITWISE = {"ds_atomic_bitwise", "ds_atomic_exchange", DS_ATOMIC_PAIR} | DS_ATOMIC_DUAL
DS_ATOMIC_OPERATIONS = {
    "ds_atomic_add", "ds_atomic_sub", "ds_atomic_rsub", "ds_atomic_inc", "ds_atomic_dec",
    "ds_atomic_min", "ds_atomic_max",
} | DS_ATOMIC_BITWISE
DS_ADDTID_OPERATIONS = {"ds_read_addtid", "ds_write_addtid"}
DS_OPERATIONS = (
    {"ds_write", "ds_write2", "ds_read", "ds_read2", "ds_permute", "ds_swizzle"}
    | DS_ATOMIC_OPERATIONS | DS_ADDTID_OPERATIONS
)

WAVE_BY_KIND = {
    "control": "wave32",
    "vector_compare": "wave32",
    "vector_unary": "wave32",
    "vector_swap": "wave32",
    "image": "wave32",
    "data_share": "wave32",
    "vector_packed": "wave32",
}
VCC_VECTOR_PRIMITIVES = {
    ("cselect", "bitwise"): "Select",
    ("add", "unsigned"): "AddCarry",
    ("sub", "unsigned"): "SubtractBorrow",
}
EVIDENCE = {
    "reference": "Reference",
    "independent": "Independent",
    "metal": "Metal",
    "llvm_encoding": "LlvmEncoding",
}
DOCUMENTS = {"guide": "Guide", "xml": "Xml"}
# The public documents spec references may cite, pinned so a citation cannot
# silently point at another file.
PINNED_DOCUMENTS = {
    "guide": {
        "title": "AMD RDNA 2 Instruction Set Architecture Reference Guide",
        "file": "rdna2-shader-instruction-set-architecture.pdf",
        "pages": 291,
    },
    "xml": {
        "title": "AMD RDNA 2 machine-readable ISA (pinned XML)",
        "file": "amdgpu_isa_rdna2.xml",
    },
}

# (operation, signedness) -> (required SCC effect, primitive, takes carry-in).
# A form whose declaration is not a row here has no primitive and is rejected.
PRIMITIVES = {
    ("add", "unsigned"): ("carry_out", "add_carry_u32", True),
    ("sub", "unsigned"): ("borrow", "sub_borrow_u32", True),
    ("add", "signed"): ("signed_overflow", "add_overflow_i32", False),
    ("sub", "signed"): ("signed_overflow", "sub_overflow_i32", False),
    ("and", "bitwise"): ("nonzero", "and_nonzero_b32", False),
    ("or", "bitwise"): ("nonzero", "or_nonzero_b32", False),
    ("xor", "bitwise"): ("nonzero", "xor_nonzero_b32", False),
    ("andn2", "bitwise"): ("nonzero", "andn2_nonzero_b32", False),
    ("orn2", "bitwise"): ("nonzero", "orn2_nonzero_b32", False),
    ("andn1", "bitwise"): ("nonzero", "andn1_nonzero_b32", False),
    ("orn1", "bitwise"): ("nonzero", "orn1_nonzero_b32", False),
    ("nand", "bitwise"): ("nonzero", "nand_nonzero_b32", False),
    ("nor", "bitwise"): ("nonzero", "nor_nonzero_b32", False),
    ("xnor", "bitwise"): ("nonzero", "xnor_nonzero_b32", False),
    ("lshl", "bitwise"): ("nonzero", "lshl_nonzero_b32", False),
    ("lshr", "unsigned"): ("nonzero", "lshr_nonzero_b32", False),
    ("ashr", "signed"): ("nonzero", "ashr_nonzero_i32", False),
    ("mov", "bitwise"): ("unchanged", "mov_b32", False),
    ("not", "bitwise"): ("nonzero", "not_nonzero_b32", False),
    ("brev", "bitwise"): ("unchanged", "brev_b32", False),
    ("bcnt0", "bitwise"): ("nonzero", "bcnt0_nonzero_b32", False),
    ("bcnt1", "bitwise"): ("nonzero", "bcnt1_nonzero_b32", False),
    ("ff0", "bitwise"): ("unchanged", "ff0_b32", False),
    ("ff1", "bitwise"): ("unchanged", "ff1_b32", False),
    ("flbit", "bitwise"): ("unchanged", "flbit_b32", False),
    ("flbit", "signed"): ("unchanged", "flbit_i32", False),
    ("sext", "signed"): ("unchanged", "sext_i32", False),
    ("abs", "signed"): ("nonzero", "abs_nonzero_i32", False),
    ("min", "signed"): ("selected_src0", "min_i32", False),
    ("min", "unsigned"): ("selected_src0", "min_u32", False),
    ("max", "signed"): ("selected_src0", "max_i32", False),
    ("max", "unsigned"): ("selected_src0", "max_u32", False),
    ("cselect", "bitwise"): ("unchanged", "cselect_b32", True),
    ("bfm", "bitwise"): ("unchanged", "bfm_b32", False),
    ("mul", "signed"): ("unchanged", "mul_lo_i32", False),
    ("mul_hi", "unsigned"): ("unchanged", "mul_hi_u32", False),
    ("mul_hi", "signed"): ("unchanged", "mul_hi_i32", False),
    ("bfe", "unsigned"): ("nonzero", "bfe_nonzero_u32", False),
    ("bfe", "signed"): ("nonzero", "bfe_nonzero_i32", False),
    ("absdiff", "signed"): ("nonzero", "absdiff_nonzero_i32", False),
    ("lshl_add", "unsigned"): ("carry_out", "lshl_add_carry_u32", False),
}

# SOPK forms (operation, signedness) -> (SCC effect, primitive, reads SCC). D is
# SDST and the immediate is SIMM16 sign-extended (guide 12.2); `sext_simm16` is
# the sign extension, so a move or conditional move writes it unchanged.
IMMEDIATE_PRIMITIVES = {
    ("mov", "signed"): ("unchanged", "sext_simm16", False),
    ("cmov", "signed"): ("unchanged", "sext_simm16", True),
    ("add", "signed"): ("signed_overflow", "add_overflow_i32", False),
    ("mul", "signed"): ("unchanged", "mul_lo_i32", False),
}
# SOPK compares: the opcode is the group base (3 signed, 9 unsigned) plus the
# relation's index in this order (guide 13.1.2).
SOPK_COMPARE_BASES = {"signed": 3, "unsigned": 9}
SOPK_RELATION_ORDER = ["eq", "lg", "gt", "ge", "lt", "le"]
# Operand-rule kinds whose forms have a 16-bit immediate field.
IMMEDIATE_KINDS = {"immediate", "immediate_compare"}

# Vector (VOP2) forms: (operation, signedness) -> the per-lane VectorBinary their
# MSL lowering uses. They write no SCC, VCC or EXEC, so scc must be unchanged.
VECTOR_PRIMITIVES = {
    ("add", "unsigned"): "Add",
    ("sub", "unsigned"): "Sub",
    ("xnor", "bitwise"): "Xnor",
    # VOP2 binary16 arithmetic (#2226).
    ("add_f16", "float"): "AddF16",
    ("pack_b32_f16", "float"): "PackB32F16",
    ("ldexp_f16", "float"): "LdexpF16",
    ("sub_f16", "float"): "SubF16",
    ("mul_f16", "float"): "MulF16",
    ("min_f16", "float"): "MinF16",
    ("max_f16", "float"): "MaxF16",
    ("fmac_f16", "float"): "FmacF16",
    ("cvt_pkrtz_f16_f32", "float"): "CvtPkrtzF16F32",
    ("min", "signed"): "MinSigned",
    ("min", "unsigned"): "MinUnsigned",
    ("max", "signed"): "MaxSigned",
    ("max", "unsigned"): "MaxUnsigned",
    ("mul", "unsigned"): "MulUnsigned",
    ("mul_hi", "signed"): "MulHiSigned",
    ("mul_hi", "unsigned"): "MulHiUnsigned",
    ("mul24", "signed"): "Mul24Signed",
    ("mul24", "unsigned"): "Mul24Unsigned",
    ("mul_hi24", "signed"): "MulHi24Signed",
    ("mul_hi24", "unsigned"): "MulHi24Unsigned",
    ("and", "bitwise"): "And",
    ("or", "bitwise"): "Or",
    ("xor", "bitwise"): "Xor",
    ("lshl", "bitwise"): "ShiftLeft",
    ("lshr", "bitwise"): "ShiftRight",
    ("ashr", "signed"): "ArithmeticShiftRight",
    # ---- VOP2 binary32 arithmetic (#784) ----
    # V_SUBREV_F32 is ("sub", "float") with source_order = "reversed".
    ("add", "float"): "AddF32",
    ("sub", "float"): "SubF32",
    ("mul", "float"): "MulF32",
    ("mul_legacy", "float"): "MulLegacyF32",
    ("min", "float"): "MinF32",
    ("max", "float"): "MaxF32",
    # ---- end VOP2 binary32 arithmetic (#784) ----
}

# Masked bit count below the lane: (operation, signedness) -> VectorMbcnt.
# The result reads ThreadPosition, so it is not a per-lane ternary form.
VECTOR_MBCNT_PRIMITIVES = {
    ("mbcnt_lo", "unsigned"): "MbcntLo",
    ("mbcnt_hi", "unsigned"): "MbcntHi",
}

# VOP3 three-input float forms: (operation, signedness) -> VectorTernary.
VECTOR_TERNARY_PRIMITIVES = {
    ("med3", "float"): "Med3F32",
    ("min", "signed"): "Min3I32",
    ("min", "unsigned"): "Min3U32",
    ("max", "signed"): "Max3I32",
    ("max", "unsigned"): "Max3U32",
    ("med3", "signed"): "Med3I32",
    ("med3", "unsigned"): "Med3U32",
    ("bfe", "unsigned"): "BfeU32",
    ("bfe", "signed"): "BfeI32",
    ("bfi", "bitwise"): "BfiB32",
    ("lshl_add3", "unsigned"): "LshlAddU32",
    ("add_lshl", "unsigned"): "AddLshlU32",
    ("add3", "unsigned"): "Add3U32",
    ("lshl_or", "bitwise"): "LshlOrB32",
    ("and_or", "bitwise"): "AndOrB32",
    ("or3", "bitwise"): "Or3B32",
    ("alignbit", "bitwise"): "AlignBitB32",
    ("alignbyte", "bitwise"): "AlignByteB32",
    ("fma_f16", "float"): "FmaF16",
    ("min3_f16", "float"): "Min3F16",
    ("max3_f16", "float"): "Max3F16",
    ("med3_f16", "float"): "Med3F16",
}

# VOP3P packed 16-bit forms (#2160): (operation, signedness) -> VectorPacked.
# The lowering names the per-half operation its MSL template and the reference
# interpreters implement; the mnemonic never selects behaviour.
VECTOR_PACKED_PRIMITIVES = {
    ("add", "unsigned"): "AddU16",
    ("add", "signed"): "AddI16",
    ("sub", "unsigned"): "SubU16",
    ("sub", "signed"): "SubI16",
    ("mul", "unsigned"): "MultiplyLowU16",
    ("mad", "unsigned"): "MultiplyAddU16",
    ("mad", "signed"): "MultiplyAddI16",
    ("min", "unsigned"): "MinU16",
    ("min", "signed"): "MinI16",
    ("max", "unsigned"): "MaxU16",
    ("max", "signed"): "MaxI16",
    # Guide 12.10: LSHLREV/LSHRREV shift S1 by S0's per-half count; ASHRREV
    # shifts the signed S1 value arithmetically by the same per-half count.
    ("lshl", "unsigned"): "ShiftLeftB16",
    ("lshr", "unsigned"): "ShiftRightB16",
    ("ashr", "signed"): "ArithmeticShiftRightI16",
    # Integer dot products (#2173): the lane width and signedness select the
    # per-lane extractor and the 32-bit wrapping accumulation.
    ("dot2", "signed"): "Dot2I16",
    ("dot2", "unsigned"): "Dot2U16",
    ("dot4", "signed"): "Dot4I8",
    ("dot4", "unsigned"): "Dot4U8",
    ("dot8", "signed"): "Dot8I4",
    ("dot8", "unsigned"): "Dot8U4",
    # Packed binary16 forms (#2185): exact IEEE results on the pinned RNE and
    # allow-denormals modes.
    ("add", "float"): "AddF16",
    ("mul", "float"): "MulF16",
    ("min", "float"): "MinF16",
    ("max", "float"): "MaxF16",
    ("mad", "float"): "FmaF16",
}

# Packed-lane XML formats by operation and signedness (#2160, #2173). The
# dot forms read their lanes from SRC0/SRC1 and a plain 32-bit accumulator from
# SRC2, so the format check depends on the field, not just the signedness.
PACKED_SOURCE_FORMATS = {
    "signed": {"FMT_NUM_PK2_I16", "FMT_NUM_PK4_I8", "FMT_NUM_PK8_I4"},
    "unsigned": {"FMT_NUM_PK2_U16", "FMT_NUM_PK4_U8", "FMT_NUM_PK8_U4"},
    "bitwise": {"FMT_NUM_PK2_U16"},
    "float": {"FMT_NUM_PK2_F16"},
}
DOT_OPERATIONS = {"dot2", "dot4", "dot8"}
DOT_ACCUMULATOR_FORMATS = {"signed": "FMT_NUM_I32", "unsigned": "FMT_NUM_U32"}

# Operand rules the decoder implements, each exactly once. A registry rule must
# match one of these shapes; anything else is an unimplemented rule.
UNSUPPORTED_COMBOS = {
    "dst_vcc", "dst_exec", "dst_ttmp", "dst_m0", "dst_null", "src_vcc", "src_exec",
    "src_m0", "src_ttmp", "src_float_inline", "src_special", "two_literals",
}
# Every combo name a rule may list (VOP2 also names vcc_hi and NULL sources,
# which SOP2 groups under src_vcc and src_special).
# VOP3 rules also name source classes and encoding fields they refuse.
VOP3_COMBOS = {"src_sgpr", "src_inline", "src_literal", "modifiers", "output_modifiers", "op_sel", "src1", "src2"}
# src_nan: a NaN value in a float source, whose result depends on MODE.IEEE
# and MODE.DX10_CLAMP (guide 3.5); the translator does not model it.
ALL_COMBOS = UNSUPPORTED_COMBOS | {"src_vcc_hi", "src_null", "dst_vcc_hi", "src_nan"} | VOP3_COMBOS
VOP3_VGPR2_UNSUPPORTED = {
    "src_sgpr", "src_vcc", "src_exec", "src_m0", "src_ttmp", "src_null", "src_inline",
    "src_float_inline", "src_special", "src_literal", "modifiers", "src2",
}

VECTOR_UNARY_PRIMITIVES = {
    ("not", "bitwise"): "Not",
    ("brev", "bitwise"): "ReverseBits",
    ("flbit", "unsigned"): "FindHighUnsigned",
    ("ff1", "bitwise"): "FindLow",
    ("flbit", "signed"): "FindHighSigned",
    ("trunc", "float"): "TruncateF32",
    ("ceil", "float"): "CeilingF32",
    ("rndne", "float"): "RoundNearestEvenF32",
    ("floor", "float"): "FloorF32",
    # Integer to binary32 conversions (#785).
    ("cvt_f32", "signed"): "ConvertI32ToF32",
    ("cvt_f32", "unsigned"): "ConvertU32ToF32",
    ("cvt_f32_ubyte0", "unsigned"): "ConvertUbyte0ToF32",
    ("cvt_f32_ubyte1", "unsigned"): "ConvertUbyte1ToF32",
    ("cvt_f32_ubyte2", "unsigned"): "ConvertUbyte2ToF32",
    ("cvt_f32_ubyte3", "unsigned"): "ConvertUbyte3ToF32",
    # Half-precision conversions (#2201).
    ("cvt_f32_f16", "float"): "ConvertF16ToF32",
    ("cvt_f16_f32", "float"): "ConvertF32ToF16",
    ("cvt_f16_u16", "unsigned"): "ConvertU16ToF16",
    ("cvt_f16_i16", "signed"): "ConvertI16ToF16",
    ("cvt_u16_f16", "unsigned"): "ConvertF16ToU16",
    ("cvt_i16_f16", "signed"): "ConvertF16ToI16",
    ("cvt_u32_f32", "float"): "ConvertF32ToU32",
    ("cvt_i32_f32", "float"): "ConvertF32ToI32",
    ("cvt_rpi_i32_f32", "float"): "ConvertRpiF32ToI32",
    ("cvt_flr_i32_f32", "float"): "ConvertFlrF32ToI32",
    ("cvt_off_f32_i4", "signed"): "ConvertI4ToF32",
    ("trunc_f16", "float"): "TruncateF16",
    ("floor_f16", "float"): "FloorF16",
    ("ceil_f16", "float"): "CeilingF16",
    ("rndne_f16", "float"): "RoundNearestEvenF16",
    ("sat_pk_u8_i16", "signed"): "SatPackU8I16",
    ("fract_f16", "float"): "FractF16",
    ("frexp_mant_f16", "float"): "FrexpMantF16",
    ("frexp_exp_i16_f16", "float"): "FrexpExpI16F16",
    ("fract_f32", "float"): "FractF32",
    ("frexp_mant_f32", "float"): "FrexpMantF32",
    ("frexp_exp_i32_f32", "float"): "FrexpExpI32F32",
}

OPERAND_RULES = {
    "sopp_end": {
        "rust": "SoppEnd",
        "enum": "SoppControlOp",
        "shape": {"family": "SOPP", "src": [], "max_literals": 0, "immediate": 0},
        "unsupported": set(),
        "kind": "control",
    },
    "sopp_branch": {
        "rust": "SoppBranch",
        "enum": "SoppControlOp",
        "shape": {"family": "SOPP", "src": [{"field": "SIMM16", "class": "label"}], "max_literals": 0},
        "unsupported": set(),
        "kind": "control",
    },
    "sopp_wait": {
        "rust": "SoppWait",
        "enum": "SoppControlOp",
        "shape": {"family": "SOPP", "src": [{"field": "SIMM16", "class": "waitcnt"}],
                  "max_literals": 0, "immediate": 0x3f70},
        "unsupported": set(),
        "kind": "control",
    },
    "vop1_vgpr": {
        "rust": "Vop1Vgpr",
        "enum": "VectorUnaryOp",
        "shape": {
            "family": "VOP1",
            "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 255},
            "src": [{"field": "SRC0", "class": "vector_source"}],
            "max_literals": 1,
        },
        "unsupported": {
            "src_vcc_hi", "src_exec", "src_m0", "src_ttmp", "src_null", "src_float_inline",
            "src_special",
        },
        "kind": "vector_unary",
    },
    # Binary32 rounding: the guide does not say how a float operation reads an
    # integer inline constant, so only VGPR, SGPR, vcc_lo and literal SRC0 are kept.
    "vop1_f32": {
        "rust": "Vop1F32",
        "enum": "VectorUnaryOp",
        "shape": {
            "family": "VOP1",
            "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 255},
            "src": [{"field": "SRC0", "class": "vector_source"}],
            "max_literals": 1,
        },
        "unsupported": {
            "src_vcc_hi", "src_exec", "src_m0", "src_ttmp", "src_null", "src_inline",
            "src_float_inline", "src_special", "src_nan",
        },
        "kind": "vector_unary",
    },
    # Half-precision conversions: the destination width is 16 for the
    # half-destination forms and 32 for V_CVT_F32_F16. SRC0 uses the same
    # narrowed source domain as the binary32 forms.
    "vop1_half_to_f32": {
        "rust": "Vop1HalfToF32",
        "enum": "VectorUnaryOp",
        "shape": {
            "family": "VOP1",
            "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 255},
            "src": [{"field": "SRC0", "class": "vector_source"}],
            "max_literals": 1,
        },
        "unsupported": {
            "src_vcc_hi", "src_exec", "src_m0", "src_ttmp", "src_null", "src_inline",
            "src_float_inline", "src_special", "src_nan",
        },
        "kind": "vector_unary",
    },
    "vop1_half_from_f32": {
        "rust": "Vop1HalfFromF32",
        "enum": "VectorUnaryOp",
        "shape": {
            "family": "VOP1",
            "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 255},
            "src": [{"field": "SRC0", "class": "vector_source"}],
            "max_literals": 1,
        },
        "unsupported": {
            "src_vcc_hi", "src_exec", "src_m0", "src_ttmp", "src_null", "src_inline",
            "src_float_inline", "src_special", "src_nan",
        },
        "kind": "vector_unary",
        "width": 16,
    },
    "vop1_half_to_int": {
        "rust": "Vop1HalfToInt",
        "enum": "VectorUnaryOp",
        "shape": {
            "family": "VOP1",
            "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 255},
            "src": [{"field": "SRC0", "class": "vector_source"}],
            "max_literals": 1,
        },
        "unsupported": {
            "src_vcc_hi", "src_exec", "src_m0", "src_ttmp", "src_null", "src_inline",
            "src_float_inline", "src_special", "src_nan",
        },
        "kind": "vector_unary",
        "width": 16,
    },
    "vop1_half_from_int": {
        "rust": "Vop1HalfFromInt",
        "enum": "VectorUnaryOp",
        "shape": {
            "family": "VOP1",
            "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 255},
            "src": [{"field": "SRC0", "class": "vector_source"}],
            "max_literals": 1,
        },
        "unsupported": {
            "src_vcc_hi", "src_exec", "src_m0", "src_ttmp", "src_null",
            "src_float_inline", "src_special",
        },
        "kind": "vector_unary",
        "width": 16,
    },
    "vop1_half_round": {
        "rust": "Vop1HalfRound",
        "enum": "VectorUnaryOp",
        "shape": {
            "family": "VOP1",
            "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 255},
            "src": [{"field": "SRC0", "class": "vector_source"}],
            "max_literals": 1,
        },
        "unsupported": {
            "src_vcc_hi", "src_exec", "src_m0", "src_ttmp", "src_null", "src_inline",
            "src_float_inline", "src_special", "src_nan",
        },
        "kind": "vector_unary",
        "width": 16,
    },
    "vop1_packed_sat": {
        "rust": "Vop1PackedSat",
        "enum": "VectorUnaryOp",
        "shape": {
            "family": "VOP1",
            "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 255},
            "src": [{"field": "SRC0", "class": "vector_source"}],
            "max_literals": 1,
        },
        "unsupported": {
            "src_vcc_hi", "src_exec", "src_m0", "src_ttmp", "src_null",
            "src_float_inline", "src_special",
        },
        "kind": "vector_unary",
        "width": 16,
    },
    "vop1_swap": {
        "rust": "Vop1Swap",
        "enum": "VectorSwapOp",
        "shape": {
            "family": "VOP1",
            "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 255},
            "src": [{"field": "SRC0", "class": "vgpr"}],
            "max_literals": 0,
        },
        "unsupported": {
            "src_sgpr", "src_vcc", "src_exec", "src_m0", "src_ttmp", "src_null", "src_inline",
            "src_float_inline", "src_special", "src_literal",
        },
        "kind": "vector_swap",
    },
    "sop2_sgpr": {
        "rust": "Sop2Sgpr",
        "enum": "ScalarAluOp",
        "shape": {
            "family": "SOP2",
            "dst": {"field": "SDST", "class": "sgpr", "min": 0, "max": 105},
            "src": [
                {"field": "SSRC0", "class": "scalar_source"},
                {"field": "SSRC1", "class": "scalar_source"},
            ],
            "max_literals": 1,
        },
        # Every one of these is rejected by the decoder's SOP2 operand checks.
        "unsupported": UNSUPPORTED_COMBOS,
        "kind": "alu",
    },
    "sopc_scalar": {
        "rust": "SopcScalar",
        "enum": "ScalarCompareOp",
        "shape": {
            "family": "SOPC",
            "src": [
                {"field": "SSRC0", "class": "scalar_source"},
                {"field": "SSRC1", "class": "scalar_source"},
            ],
            "max_literals": 1,
        },
        # SOPC has no destination field; the decoder rejects these sources.
        "unsupported": {combo for combo in UNSUPPORTED_COMBOS if not combo.startswith("dst_")},
        "kind": "compare",
    },
    "sopc_sgpr": {
        "rust": "SopcSgpr",
        "enum": "ScalarBitTestOp",
        "shape": {
            "family": "SOPC",
            "src": [
                {"field": "SSRC0", "class": "sgpr", "min": 0, "max": 105},
                {"field": "SSRC1", "class": "sgpr", "min": 0, "max": 105},
            ],
            "max_literals": 0,
        },
        "unsupported": {
            combo for combo in UNSUPPORTED_COMBOS
            if not combo.startswith("dst_") and combo != "two_literals"
        } | {"src_inline", "src_literal"},
        "kind": "scalar_bit_test",
    },
    "sopc_sgpr_pair_bit": {
        "rust": "SopcSgprPairBit",
        "enum": "ScalarBitTestOp",
        "shape": {
            "family": "SOPC",
            "src": [
                {"field": "SSRC0", "class": "sgpr_pair", "min": 0, "max": 104},
                {"field": "SSRC1", "class": "sgpr", "min": 0, "max": 105},
            ],
            "max_literals": 0,
        },
        "unsupported": {
            combo for combo in UNSUPPORTED_COMBOS
            if not combo.startswith("dst_") and combo != "two_literals"
        } | {"src_inline", "src_literal"},
        "kind": "scalar_bit_test",
        "width": 64,
    },
    "sopc_sgpr_pair": {
        "rust": "SopcSgprPair",
        "enum": "ScalarCompareOp",
        "shape": {
            "family": "SOPC",
            "src": [
                {"field": "SSRC0", "class": "sgpr_pair", "min": 0, "max": 104},
                {"field": "SSRC1", "class": "sgpr_pair", "min": 0, "max": 104},
            ],
            "max_literals": 0,
        },
        "unsupported": {
            combo for combo in UNSUPPORTED_COMBOS
            if not combo.startswith("dst_") and combo != "two_literals"
        } | {"src_inline", "src_literal"},
        "kind": "compare",
        "width": 64,
    },
    "sop1_sgpr": {
        "rust": "Sop1Sgpr",
        "enum": "ScalarUnaryOp",
        "shape": {
            "family": "SOP1",
            "dst": {"field": "SDST", "class": "sgpr", "min": 0, "max": 105},
            "src": [{"field": "SSRC0", "class": "scalar_source"}],
            "max_literals": 1,
        },
        # One source, so two literals cannot occur; the rest are rejected.
        "unsupported": {combo for combo in UNSUPPORTED_COMBOS if combo != "two_literals"},
        "kind": "unary",
    },
    "sop1_move": {
        "rust": "Sop1Move",
        "enum": "ScalarUnaryOp",
        "shape": {
            "family": "SOP1",
            "dst": {"field": "SDST", "class": "sgpr_or_vcc_exec_m0"},
            "src": [{"field": "SSRC0", "class": "scalar_source"}],
            "max_literals": 1,
        },
        "unsupported": UNSUPPORTED_COMBOS - {"two_literals", "dst_vcc", "dst_exec", "dst_m0"},
        "kind": "unary",
    },
    "sop1_saveexec": {
        "rust": "Sop1SaveExec",
        "enum": "ScalarUnaryOp",
        "shape": {
            "family": "SOP1",
            "dst": {"field": "SDST", "class": "sgpr", "min": 0, "max": 105},
            "src": [{"field": "SSRC0", "class": "scalar_source"}],
            "max_literals": 1,
        },
        # One source, so two literals cannot occur; the rest are rejected.
        "unsupported": {combo for combo in UNSUPPORTED_COMBOS if combo != "two_literals"},
        "kind": "unary",
    },
    "sopk_sgpr": {
        "rust": "SopkSgpr",
        "enum": "ScalarImmediateOp",
        "shape": {
            "family": "SOPK",
            "dst": {"field": "SDST", "class": "sgpr", "min": 0, "max": 105},
            "src": [{"field": "SIMM16", "class": "simm16"}],
            "max_literals": 0,
        },
        # SOPK never takes a literal dword; the decoder rejects SDST 106-127.
        "unsupported": {combo for combo in UNSUPPORTED_COMBOS if combo.startswith("dst_")},
        "kind": "immediate",
    },
    "sopk_compare": {
        "rust": "SopkCompare",
        "enum": "ScalarImmediateCompareOp",
        "shape": {
            "family": "SOPK",
            "src": [
                {"field": "SDST", "class": "sgpr", "min": 0, "max": 105},
                {"field": "SIMM16", "class": "simm16"},
            ],
            "max_literals": 0,
        },
        # The compared register is SDST (S0); the decoder rejects SDST 106-127.
        "unsupported": {combo for combo in UNSUPPORTED_COMBOS if combo.startswith("dst_")},
        "kind": "immediate_compare",
    },
    "vopc_vcc": {
        "rust": "VopcVcc",
        "enum": "VectorCompareOp",
        "shape": {
            "family": "VOPC",
            "src": [
                {"field": "SRC0", "class": "vector_source"},
                {"field": "VSRC1", "class": "vgpr"},
            ],
            "max_literals": 1,
        },
        # The destination is implicitly vcc_lo; the decoder rejects these SRC0
        # selectors (the same vector_source as VOP2).
        "unsupported": {
            "src_vcc_hi", "src_exec", "src_m0", "src_ttmp", "src_null", "src_float_inline",
            "src_special",
        },
        "kind": "vector_compare",
    },
    "vopc_vcc_half": {
        "rust": "VopcVccHalf",
        "enum": "VectorCompareOp",
        "shape": {
            "family": "VOPC",
            "src": [
                {"field": "SRC0", "class": "vector_source"},
                {"field": "VSRC1", "class": "vgpr"},
            ],
            "max_literals": 0,
        },
        # The destination is implicitly vcc_lo; the decoder rejects these SRC0
        # selectors (the same vector_source as VOP2).
        "unsupported": {
            "src_literal", "src_vcc_hi", "src_exec", "src_m0", "src_ttmp", "src_null", "src_float_inline",
            "src_special",
        },
        "kind": "vector_compare",
        "width": 16,
    },
    # ---- VOPC binary32 compares (#786) ----
    # As vopc_vcc without integer inline constants: the guide does not say how
    # a float operation reads them (the vop1_f32 reading). NaN sources are
    # accepted: a compare returns a mask bit, never a quieted float.
    "vopc_vcc_f32": {
        "rust": "VopcVccF32",
        "enum": "VectorCompareOp",
        "shape": {
            "family": "VOPC",
            "src": [
                {"field": "SRC0", "class": "vector_source"},
                {"field": "VSRC1", "class": "vgpr"},
            ],
            "max_literals": 1,
        },
        "unsupported": {
            "src_vcc_hi", "src_exec", "src_m0", "src_ttmp", "src_null", "src_inline",
            "src_float_inline", "src_special",
        },
        "kind": "vector_compare",
        "width": 32,
    },
    "vopc_vcc_pair": {
        "rust": "VopcVccPair",
        "enum": "VectorCompareOp",
        "shape": {
            "family": "VOPC",
            "src": [
                {"field": "SRC0", "class": "vector_pair_or_inline_integer"},
                {"field": "VSRC1", "class": "vgpr_pair"},
            ],
            "max_literals": 0,
        },
        "unsupported": {
            "src_vcc", "src_literal", "src_exec", "src_m0", "src_ttmp", "src_null",
            "src_float_inline", "src_special",
        },
        "kind": "vector_compare",
        "width": 64,
    },
    "vop3_vgpr2": {
        "rust": "Vop3Vgpr2",
        "enum": "VectorAluOp",
        "shape": {
            "family": "VOP3",
            "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 255},
            "src": [
                {"field": "SRC0", "class": "vgpr"},
                {"field": "SRC1", "class": "vgpr"},
            ],
            "max_literals": 0,
            # Declared in the data, so every reader (the planner too) knows this
            # rule only re-encodes declared forms.
            "variant_only": True,
        },
        # Two VGPR sources only, with ABS, OP_SEL, CLAMP, OMOD and NEG clear and
        # SRC2 the assembler's unused inline zero; the decoder rejects the rest.
        "unsupported": VOP3_VGPR2_UNSUPPORTED,
        "kind": "vector_vop3",
        # Only encoding variants of forms whose rule has this kind may use it.
        "variant_of": "vector",
        # The generated enum of this rule's variants; base() maps to "enum".
        "variant_enum": "VectorAluVop3Op",
    },
    "vop3_int2_vgpr": {
        "rust": "Vop3Int2Vgpr",
        "enum": "VectorBinaryVop3Op",
        "shape": {
            "family": "VOP3",
            "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 255},
            "src": [
                {"field": "SRC0", "class": "vgpr"},
                {"field": "SRC1", "class": "vgpr"},
            ],
            "max_literals": 0,
        },
        "unsupported": VOP3_VGPR2_UNSUPPORTED,
        "kind": "vector",
    },
    "vop3_unary_vgpr": {
        "rust": "Vop3UnaryVgpr",
        "enum": "VectorUnaryOp",
        "shape": {
            "family": "VOP3",
            "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 255},
            "src": [{"field": "SRC0", "class": "vgpr"}],
            "max_literals": 0,
            "variant_only": True,
        },
        "unsupported": VOP3_VGPR2_UNSUPPORTED | {"src1"},
        "kind": "vector_unary",
        "variant_of": "vector_unary",
        "variant_enum": "VectorUnaryVop3Op",
    },
    "vop3_int3_vgpr": {
        "rust": "Vop3Int3Vgpr",
        "enum": "VectorIntegerTernaryVop3Op",
        "shape": {
            "family": "VOP3",
            "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 255},
            "src": [
                {"field": "SRC0", "class": "vgpr"},
                {"field": "SRC1", "class": "vgpr"},
                {"field": "SRC2", "class": "vgpr"},
            ],
            "max_literals": 0,
        },
        "unsupported": VOP3_VGPR2_UNSUPPORTED - {"src2"},
        "kind": "vector_ternary",
    },
    # Masked bit count (guide 12.12, printed page 184): the guide example
    # counts with SRC0 = -1 and SRC1 = 0, and guest code supplies ballot
    # masks in SGPRs or `exec_lo`/`exec_hi` directly, so both sources take
    # the integer domain VGPR / SGPR / vcc_lo / exec halves / inline
    # integer / one literal. Unused SRC2 is zero or inline zero and every
    # modifier field is clear, as for the other two-source VOP3 forms.
    "vop3_mbcnt": {
        "rust": "Vop3Mbcnt",
        "enum": "VectorMbcntOp",
        "shape": {
            "family": "VOP3",
            "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 255},
            "src": [
                {"field": "SRC0", "class": "vector_source_or_exec"},
                {"field": "SRC1", "class": "vector_source_or_exec"},
            ],
            "max_literals": 1,
        },
        "unsupported": {
            "src_vcc_hi", "src_m0", "src_ttmp", "src_null", "src_float_inline",
            "src_special", "modifiers", "output_modifiers", "op_sel", "src2",
        },
        "kind": "vector_mbcnt",
    },
    "vop3_cmp_vgpr2": {
        "rust": "Vop3CmpVgpr2",
        "enum": "VectorCompareOp",
        "shape": {
            "family": "VOP3",
            "dst": {"field": "VDST", "class": "sgpr", "min": 0, "max": 106},
            "src": [
                {"field": "SRC0", "class": "vgpr"},
                {"field": "SRC1", "class": "vgpr"},
            ],
            "max_literals": 0,
            "variant_only": True,
        },
        "unsupported": VOP3_VGPR2_UNSUPPORTED | {
            "dst_vcc_hi", "dst_exec", "dst_ttmp", "dst_m0", "dst_null",
        },
        "kind": "vector_compare_vop3",
        "variant_of": "vector_compare",
        "variant_enum": "VectorCompareVop3Op",
        "vcc_transition": ("lane_mask", "sdst_lane_mask"),
    },
    "vop3_cmp_pair": {
        "rust": "Vop3CmpPair",
        "enum": "VectorCompareOp",
        "shape": {
            "family": "VOP3",
            "dst": {"field": "VDST", "class": "sgpr", "min": 0, "max": 106},
            "src": [
                {"field": "SRC0", "class": "vgpr_pair"},
                {"field": "SRC1", "class": "vgpr_pair"},
            ],
            "max_literals": 0,
            "variant_only": True,
        },
        "unsupported": VOP3_VGPR2_UNSUPPORTED | {
            "dst_vcc_hi", "dst_exec", "dst_ttmp", "dst_m0", "dst_null",
        },
        "kind": "vector_compare_vop3_pair",
        "width": 64,
        "variant_of": "vector_compare",
        "variant_enum": "VectorCompareVop3PairOp",
        "vcc_transition": ("lane_mask", "sdst_lane_mask"),
    },
    "vop3_cndmask_vgpr": {
        "rust": "Vop3CndmaskVgpr",
        "enum": "VectorAluOp",
        "shape": {
            "family": "VOP3",
            "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 255},
            "src": [
                {"field": "SRC0", "class": "vgpr"},
                {"field": "SRC1", "class": "vgpr"},
                {"field": "SRC2", "class": "sgpr", "min": 106, "max": 106},
            ],
            "max_literals": 0,
            "variant_only": True,
        },
        # SRC2 is exactly vcc_lo; numeric SRC0/SRC1 remain VGPR-only. The broad
        # source-class combinations name what the narrowed encoding refuses.
        "unsupported": VOP3_VGPR2_UNSUPPORTED - {"src2", "src_vcc"},
        "kind": "vector_cndmask",
        "variant_of": "vector",
        "variant_enum": "VectorCndmaskVop3Op",
    },
    "vop3sdst_carry_vcc": {
        "rust": "Vop3SdstCarryVcc",
        "enum": "VectorAluOp",
        "shape": {
            "family": "VOP3SDST",
            "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 255},
            "sdst": {"field": "SDST", "class": "sgpr", "min": 106, "max": 106},
            "src": [
                {"field": "SRC0", "class": "vgpr"},
                {"field": "SRC1", "class": "vgpr"},
                {"field": "SRC2", "class": "sgpr", "min": 106, "max": 106},
            ],
            "max_literals": 0,
            "variant_only": True,
        },
        # SRC2 is exactly the vcc_lo carry input and SDST exactly the vcc_lo
        # carry output; numeric SRC0/SRC1 remain VGPR-only.
        "unsupported": VOP3_VGPR2_UNSUPPORTED - {"src2", "src_vcc"},
        "kind": "vector_carry_sdst",
        "variant_of": "vector",
        "variant_enum": "VectorCarryVop3Op",
        # SDST is constrained to vcc_lo, so the explicit destination preserves
        # the base form's lane-mask VCC contract exactly.
        "vcc_transition": ("lane_mask", "lane_mask"),
    },
    "vop2_vgpr": {
        "rust": "Vop2Vgpr",
        "enum": "VectorAluOp",
        "shape": {
            "family": "VOP2",
            "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 255},
            "src": [
                {"field": "SRC0", "class": "vector_source"},
                {"field": "VSRC1", "class": "vgpr"},
            ],
            "max_literals": 1,
        },
        # vector_source = VGPR, s0-s105, vcc_lo, inline integer -16..64 or a
        # literal; the decoder rejects these SRC0 selectors.
        "unsupported": {
            "src_vcc_hi", "src_exec", "src_m0", "src_ttmp", "src_null", "src_float_inline",
            "src_special",
        },
        "kind": "vector",
    },
    "vop2_vcc": {
        "rust": "Vop2Vcc",
        "enum": "VectorAluOp",
        "shape": {
            "family": "VOP2",
            "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 255},
            "src": [
                {"field": "SRC0", "class": "vector_source"},
                {"field": "VSRC1", "class": "vgpr"},
            ],
            "max_literals": 1,
        },
        "unsupported": {
            "src_vcc_hi", "src_exec", "src_m0", "src_ttmp", "src_null", "src_float_inline",
            "src_special",
        },
        "kind": "vector",
    },
    "vop2_vgpr2": {
        "rust": "Vop2Vgpr2",
        "enum": "VectorAluOp",
        "shape": {
            "family": "VOP2",
            "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 255},
            "src": [
                {"field": "SRC0", "class": "vgpr"},
                {"field": "VSRC1", "class": "vgpr"},
            ],
            "max_literals": 0,
        },
        # The subset the hand-written decoder accepted before the registry (#215
        # M27): SRC0 must select a VGPR (256-511); the decoder rejects the rest.
        "unsupported": {
            "src_sgpr", "src_vcc", "src_exec", "src_m0", "src_ttmp", "src_null", "src_inline",
            "src_float_inline", "src_special", "src_literal",
        },
        "kind": "vector",
    },
    # ---- VOP2 binary32 arithmetic (#784) ----
    # As vop1_f32: the guide does not say how a float operation reads an
    # integer inline constant, so SRC0 is a VGPR, normal SGPR, vcc_lo or a
    # literal; NaN source values are an unsupported variant.
    "vop2_f32": {
        "rust": "Vop2F32",
        "enum": "VectorAluOp",
        "shape": {
            "family": "VOP2",
            "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 255},
            "src": [
                {"field": "SRC0", "class": "vector_source"},
                {"field": "VSRC1", "class": "vgpr"},
            ],
            "max_literals": 1,
        },
        "unsupported": {
            "src_vcc_hi", "src_exec", "src_m0", "src_ttmp", "src_null", "src_inline",
            "src_float_inline", "src_special", "src_nan",
        },
        "kind": "vector",
    },
    # Binary16 VOP2 arithmetic: same operand shape as `vop2_f32`, with a 16-bit
    # destination and sources. SRC0 is a VGPR, normal SGPR, vcc_lo or literal.
    "vop2_f16": {
        "rust": "Vop2F16",
        "enum": "VectorAluOp",
        "shape": {
            "family": "VOP2",
            "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 255},
            "src": [
                {"field": "SRC0", "class": "vector_source"},
                {"field": "VSRC1", "class": "vgpr"},
            ],
            "max_literals": 1,
        },
        "unsupported": {
            "src_vcc_hi", "src_exec", "src_m0", "src_ttmp", "src_null", "src_inline",
            "src_float_inline", "src_special", "src_nan",
        },
        "kind": "vector",
        "width": 16,
    },
    # DX9 legacy binary32 multiply: same operand shape as `vop2_f32`, but NaN
    # sources are not ruled out because a zero operand still wins over NaN.
    "vop2_f32_legacy": {
        "rust": "Vop2F32Legacy",
        "enum": "VectorAluOp",
        "shape": {
            "family": "VOP2",
            "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 255},
            "src": [
                {"field": "SRC0", "class": "vector_source"},
                {"field": "VSRC1", "class": "vgpr"},
            ],
            "max_literals": 1,
        },
        "unsupported": {
            "src_vcc_hi", "src_exec", "src_m0", "src_ttmp", "src_null", "src_inline",
            "src_float_inline", "src_special",
        },
        "kind": "vector",
    },
    # VOP3 encoding of a binary32 form: SRC0/SRC1 use the same narrowed source
    # domain as the VOP2 float rule; ABS/NEG are decoded per source, while
    # OP_SEL, CLAMP, OMOD and the unused SRC2 stay refused.
    "vop3_f16": {
        "rust": "Vop3F16",
        "enum": "VectorAluOp",
        "shape": {
            "family": "VOP3",
            "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 255},
            "src": [
                {"field": "SRC0", "class": "vector_source"},
                {"field": "SRC1", "class": "vector_source"},
            ],
            "max_literals": 1,
            "variant_only": True,
        },
        "unsupported": {
            "src_vcc_hi", "src_exec", "src_m0", "src_ttmp", "src_null", "src_inline",
            "src_float_inline", "src_special", "output_modifiers", "op_sel", "src2",
        },
        "kind": "vector_vop3",
        "variant_of": "vector",
        "variant_enum": "VectorF16Vop3Op",
        "width": 16,
    },
    "vop3_f32_legacy": {
        "rust": "Vop3F32Legacy",
        "enum": "VectorAluOp",
        "shape": {
            "family": "VOP3",
            "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 255},
            "src": [
                {"field": "SRC0", "class": "vector_source"},
                {"field": "SRC1", "class": "vector_source"},
            ],
            "max_literals": 1,
            "variant_only": True,
        },
        "unsupported": {
            "src_vcc_hi", "src_exec", "src_m0", "src_ttmp", "src_null", "src_inline",
            "src_float_inline", "src_special", "output_modifiers", "op_sel", "src2",
        },
        "kind": "vector_vop3",
        "variant_of": "vector",
        "variant_enum": "VectorFloatAluVop3Op",
    },
    # Three-input binary16 VOP3 form with default modifier fields.
    "vop3_f16_ternary": {
        "rust": "Vop3F16Ternary",
        "enum": "VectorF16TernaryVop3Op",
        "shape": {
            "family": "VOP3",
            "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 255},
            "src": [
                {"field": "SRC0", "class": "vector_source"},
                {"field": "SRC1", "class": "vector_source"},
                {"field": "SRC2", "class": "vector_source"},
            ],
            "max_literals": 1,
        },
        "unsupported": {
            "src_vcc_hi", "src_exec", "src_m0", "src_ttmp", "src_null", "src_inline",
            "src_float_inline", "src_special", "output_modifiers", "op_sel",
        },
        "kind": "vector_ternary",
        "width": 16,
    },
    # Two binary16 sources packed bitwise into one binary32 VOP3 result.
    "vop3_pack_f16": {
        "rust": "Vop3PackF16",
        "enum": "VectorPackF16Vop3Op",
        "shape": {
            "family": "VOP3",
            "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 255},
            "src": [
                {"field": "SRC0", "class": "vector_source"},
                {"field": "SRC1", "class": "vector_source"},
            ],
            "max_literals": 1,
        },
        "unsupported": {
            "src_vcc_hi", "src_exec", "src_m0", "src_ttmp", "src_null", "src_inline",
            "src_float_inline", "src_special", "output_modifiers", "op_sel", "src2",
        },
        "kind": "vector",
        "width": 32,
    },
    # Binary16 multiply by a power of two; both sources are 16-bit.
    "vop3_f16_ldexp": {
        "rust": "Vop3F16Ldexp",
        "enum": "VectorLdexpF16Vop3Op",
        "shape": {
            "family": "VOP3",
            "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 255},
            "src": [
                {"field": "SRC0", "class": "vector_source"},
                {"field": "SRC1", "class": "vector_source"},
            ],
            "max_literals": 1,
        },
        "unsupported": {
            "src_vcc_hi", "src_exec", "src_m0", "src_ttmp", "src_null", "src_inline",
            "src_float_inline", "src_special", "output_modifiers", "op_sel", "src2",
        },
        "kind": "vector",
        "width": 16,
    },
    # Three-input binary32 VOP3 form. The source classes are narrowed as for
    # the legacy multiply, but SRC2 is a real input and all three ABS/NEG bits
    # are meaningful. OP_SEL, CLAMP and OMOD stay refused.
    "vop3_f32_ternary": {
        "rust": "Vop3F32Ternary",
        "enum": "VectorTernaryVop3Op",
        "shape": {
            "family": "VOP3",
            "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 255},
            "src": [
                {"field": "SRC0", "class": "vector_source"},
                {"field": "SRC1", "class": "vector_source"},
                {"field": "SRC2", "class": "vector_source"},
            ],
            "max_literals": 1,
        },
        "unsupported": {
            "src_vcc_hi", "src_exec", "src_m0", "src_ttmp", "src_null", "src_inline",
            "src_float_inline", "src_special", "output_modifiers", "op_sel",
        },
        "kind": "vector_ternary",
    },
    # ---- end VOP2 binary32 arithmetic (#784) ----
    # ---- VOP3P packed 16-bit integer arithmetic (#2160) ----
    # Guide 13.3.6: VDST is 8 bits, so any VGPR is representable. Both sources
    # are VGPRs at 256-511; scalar, inline, literal, NULL, trap and special
    # selectors are refused, as are OP_SEL, OP_SEL_HI/OP_SEL_HI2 half swaps,
    # CLAMP and the NEG/NEG_HI modifiers. The two-source rule also requires the
    # unused SRC2 field to select inline integer zero (128), as LLVM encodes it.
    "vop3p_vgpr2": {
        "rust": "Vop3pVgpr2",
        "enum": "VectorPackedOp",
        "shape": {
            "family": "VOP3P",
            "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 255},
            "src": [
                {"field": "SRC0", "class": "vgpr"},
                {"field": "SRC1", "class": "vgpr"},
            ],
            "max_literals": 0,
        },
        "unsupported": {
            "src_sgpr", "src_vcc", "src_exec", "src_m0", "src_ttmp", "src_null",
            "src_inline", "src_float_inline", "src_special", "src_literal",
            "modifiers", "output_modifiers", "op_sel", "src2",
        },
        "kind": "vector_packed",
    },
    "vop3p_vgpr3": {
        "rust": "Vop3pVgpr3",
        "enum": "VectorPackedOp",
        "shape": {
            "family": "VOP3P",
            "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 255},
            "src": [
                {"field": "SRC0", "class": "vgpr"},
                {"field": "SRC1", "class": "vgpr"},
                {"field": "SRC2", "class": "vgpr"},
            ],
            "max_literals": 0,
        },
        "unsupported": {
            "src_sgpr", "src_vcc", "src_exec", "src_m0", "src_ttmp", "src_null",
            "src_inline", "src_float_inline", "src_special", "src_literal",
            "modifiers", "output_modifiers", "op_sel",
        },
        "kind": "vector_packed",
    },
    # MIMG image sample (IMAGE_SAMPLE_LZ and IMAGE_SAMPLE_L). The image operand
    # structure (VDATA, VADDR, SRSRC, SSAMP, plus the DMASK, DIM, R128 and
    # modifier fields) does not fit the src/dst shape of the ALU rules, so the
    # shape declares no fields and the decoder validates the image encoding. The
    # generator emits a dedicated `from_word` for the split OP field.
    "ds_write": {
        "rust": "DsWrite", "enum": "DataShareOp",
        "shape": {"family": "DS", "src": [{"field": "ADDR", "class": "vgpr"}, {"field": "DATA0", "class": "vgpr"}], "max_literals": 0},
        "unsupported": set(), "kind": "data_share",
    },
    "ds_write2": {
        "rust": "DsWrite2", "enum": "DataShareOp",
        "shape": {"family": "DS", "src": [{"field": "ADDR", "class": "vgpr"}, {"field": "DATA0", "class": "vgpr"}, {"field": "DATA1", "class": "vgpr"}], "max_literals": 0},
        "unsupported": set(), "kind": "data_share",
    },
    "ds_read": {
        "rust": "DsRead", "enum": "DataShareOp",
        "shape": {"family": "DS", "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 255}, "src": [{"field": "ADDR", "class": "vgpr"}], "max_literals": 0},
        "unsupported": set(), "kind": "data_share",
    },
    "ds_swizzle": {
        "rust": "DsSwizzle", "enum": "DataShareOp",
        "shape": {"family": "DS", "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 255}, "src": [{"field": "ADDR", "class": "vgpr"}], "max_literals": 0},
        "unsupported": set(), "kind": "data_share",
    },
    "ds_permute": {
        "rust": "DsPermute", "enum": "DataShareOp",
        "shape": {"family": "DS", "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 255}, "src": [{"field": "ADDR", "class": "vgpr"}, {"field": "DATA0", "class": "vgpr"}], "max_literals": 0},
        "unsupported": set(), "kind": "data_share",
    },
    "ds_write_addtid": {
        "rust": "DsWriteAddTid", "enum": "DataShareOp",
        "shape": {"family": "DS", "src": [{"field": "DATA0", "class": "vgpr"}], "max_literals": 0},
        "unsupported": set(), "kind": "data_share",
    },
    "ds_read_addtid": {
        "rust": "DsReadAddTid", "enum": "DataShareOp",
        "shape": {"family": "DS", "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 255}, "src": [], "max_literals": 0},
        "unsupported": set(), "kind": "data_share",
    },
    "ds_read_b64": {
        "rust": "DsReadB64", "enum": "DataShareOp", "width": 64,
        "shape": {"family": "DS", "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 254}, "src": [{"field": "ADDR", "class": "vgpr"}], "max_literals": 0},
        "unsupported": set(), "kind": "data_share",
    },
    "ds_read_b96": {
        "rust": "DsReadB96", "enum": "DataShareOp", "width": 96,
        "shape": {"family": "DS", "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 253}, "src": [{"field": "ADDR", "class": "vgpr"}], "max_literals": 0},
        "unsupported": set(), "kind": "data_share",
    },
    "ds_read_b128": {
        "rust": "DsReadB128", "enum": "DataShareOp", "width": 128,
        "shape": {"family": "DS", "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 252}, "src": [{"field": "ADDR", "class": "vgpr"}], "max_literals": 0},
        "unsupported": set(), "kind": "data_share",
    },
    "ds_write_b64": {
        "rust": "DsWriteB64", "enum": "DataShareOp", "width": 64,
        "shape": {"family": "DS", "src": [{"field": "ADDR", "class": "vgpr"}, {"field": "DATA0", "class": "vgpr"}], "max_literals": 0},
        "unsupported": set(), "kind": "data_share",
    },
    "ds_write_b96": {
        "rust": "DsWriteB96", "enum": "DataShareOp", "width": 96,
        "shape": {"family": "DS", "src": [{"field": "ADDR", "class": "vgpr"}, {"field": "DATA0", "class": "vgpr"}], "max_literals": 0},
        "unsupported": set(), "kind": "data_share",
    },
    "ds_write_b128": {
        "rust": "DsWriteB128", "enum": "DataShareOp", "width": 128,
        "shape": {"family": "DS", "src": [{"field": "ADDR", "class": "vgpr"}, {"field": "DATA0", "class": "vgpr"}], "max_literals": 0},
        "unsupported": set(), "kind": "data_share",
    },
    "ds_read2": {
        "rust": "DsRead2", "enum": "DataShareOp",
        "shape": {"family": "DS", "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 254}, "src": [{"field": "ADDR", "class": "vgpr"}], "max_literals": 0},
        "unsupported": set(), "kind": "data_share",
    },
    "ds_write2_b64": {
        "rust": "DsWrite2B64", "enum": "DataShareOp", "width": 64,
        "shape": {"family": "DS", "src": [{"field": "ADDR", "class": "vgpr"}, {"field": "DATA0", "class": "vgpr"}, {"field": "DATA1", "class": "vgpr"}], "max_literals": 0},
        "unsupported": set(), "kind": "data_share",
    },
    "ds_read2_b64": {
        "rust": "DsRead2B64", "enum": "DataShareOp", "width": 64,
        "shape": {"family": "DS", "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 252}, "src": [{"field": "ADDR", "class": "vgpr"}], "max_literals": 0},
        "unsupported": set(), "kind": "data_share",
    },
    "ds_atomic_pair_return": {
        "rust": "DsAtomicPairReturn", "enum": "DataShareOp",
        "shape": {"family": "DS", "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 254}, "src": [{"field": "ADDR", "class": "vgpr"}, {"field": "DATA0", "class": "vgpr"}, {"field": "DATA1", "class": "vgpr"}], "max_literals": 0},
        "unsupported": set(), "kind": "data_share",
    },
    "ds_atomic_dual_return": {
        "rust": "DsAtomicDualReturn", "enum": "DataShareOp",
        "shape": {"family": "DS", "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 255}, "src": [{"field": "ADDR", "class": "vgpr"}, {"field": "DATA0", "class": "vgpr"}, {"field": "DATA1", "class": "vgpr"}], "max_literals": 0},
        "unsupported": set(), "kind": "data_share",
    },
    "ds_atomic_return": {
        "rust": "DsAtomicReturn", "enum": "DataShareOp",
        "shape": {"family": "DS", "dst": {"field": "VDST", "class": "vgpr", "min": 0, "max": 255}, "src": [{"field": "ADDR", "class": "vgpr"}, {"field": "DATA0", "class": "vgpr"}], "max_literals": 0},
        "unsupported": set(), "kind": "data_share",
    },
    # MIMG image sample (IMAGE_SAMPLE_LZ and IMAGE_SAMPLE_L). The image operand
    # structure (VDATA, VADDR, SRSRC, SSAMP, plus the DMASK, DIM, R128 and
    # modifier fields) does not fit the src/dst shape of the ALU rules, so the
    # shape declares no fields and the decoder validates the image encoding. The
    # generator emits a dedicated `from_word` for the split OP field.
    "mimg_2d": {
        "rust": "Mimg2D",
        "enum": "ImageSampleOp",
        "shape": {"family": "MIMG", "src": [], "max_literals": 0},
        "unsupported": set(),
        "kind": "image",
    },
}

VARIANT = re.compile(r"^[A-Z][A-Za-z0-9]*$")
RESERVED_VARIANTS = {"Self", "ALL"}
U16_MAX = 0xFFFF
NAME = re.compile(r"^[A-Z][A-Z0-9_]*$")
SECTION = re.compile(r"^[0-9]+(\.[0-9]+)*$")

class RegistryError(ValueError):
    """A registry file set that cannot be merged into one registry."""

# An include names a family file as `<root stem>/<lower-case family>.toml`.
INCLUDE = re.compile(r"^[a-z0-9_]+/[a-z0-9]+\.toml$")
# Keys a family file may hold; everything else lives in the root file.
FAMILY_FILE_KEYS = {"operand_rules", "form", "encoding_variant"}

def load_registry(path=REGISTRY):
    """Parse the root registry file and merge its family files into one dict.

    The root lists its family files under `include`, in order. Each family file
    holds only operand rules and forms of the one encoding family it is named
    after (`rdna2/vop2.toml` holds VOP2), so parallel work on different
    families never edits the same file. Forms keep the include order, so the
    merged registry is the same as one file with the parts concatenated.
    """
    path = Path(path)
    with open(path, "rb") as handle:
        registry = tomllib.load(handle)
    includes = registry.pop("include", [])
    if not isinstance(includes, list) or not all(isinstance(item, str) for item in includes):
        raise RegistryError(f"{path.name}: include must be a list of file names")
    # Family files live directly in the directory named after the root
    # (rdna2.toml -> rdna2/), as `<stem>/<family>.toml`; nothing else resolves.
    for include in includes:
        if not INCLUDE.match(include) or include.split("/", 1)[0] != path.stem:
            raise RegistryError(
                f"{path.name}: include {include!r} is not {path.stem}/<family>.toml"
            )
    if len(set(includes)) != len(includes):
        raise RegistryError(f"{path.name}: a family file is included twice")
    for key, kind, name in (("operand_rules", dict, "a table"), ("form", list, "an array"),
                            ("encoding_variant", list, "an array")):
        if not isinstance(registry.get(key, kind()), kind):
            raise RegistryError(f"{path.name}: {key} must be {name}")
    rules = registry.setdefault("operand_rules", {})
    forms = registry.setdefault("form", [])
    # A standalone registry (no includes) needs no family directory.
    if includes:
        if (path.parent / path.stem).is_symlink():
            raise RegistryError(f"{path.name}: the family directory {path.stem}/ is a link")
        try:
            directory = (path.parent / path.stem).resolve(strict=True)
        except (OSError, RuntimeError) as error:
            raise RegistryError(
                f"{path.name}: the family directory {path.stem}/ cannot be read: {error}"
            )
    identities = set()
    for include in includes:
        part_path = path.parent / include
        family = Path(include).stem.upper()
        if not part_path.is_file():
            raise RegistryError(f"{path.name}: included family file {include} does not exist")
        # A family file is a regular file directly in the registry directory,
        # not a link to data elsewhere (nor a second name for another include).
        if part_path.is_symlink() or part_path.resolve().parent != directory:
            raise RegistryError(f"{path.name}: included family file {include} is a link or outside {path.stem}/")
        status = part_path.stat()
        if (status.st_dev, status.st_ino) in identities:
            raise RegistryError(f"{path.name}: included family file {include} is another name for an included file")
        identities.add((status.st_dev, status.st_ino))
        with open(part_path, "rb") as handle:
            part = tomllib.load(handle)
        unknown = sorted(set(part) - FAMILY_FILE_KEYS)
        if unknown:
            raise RegistryError(f"{include}: keys {unknown} belong in the root file")
        for key, kind, name in (("operand_rules", dict, "a table"), ("form", list, "an array"),
                                ("encoding_variant", list, "an array")):
            if not isinstance(part.get(key, kind()), kind):
                raise RegistryError(f"{include}: {key} must be {name}")
        for name, rule in part.get("operand_rules", {}).items():
            if name in rules:
                raise RegistryError(f"{include}: operand rule {name} is declared twice")
            if not isinstance(rule, dict) or rule.get("family") != family:
                raise RegistryError(f"{include}: operand rule {name} is not a {family} rule")
            rules[name] = rule
        for index, form in enumerate(part.get("form", [])):
            if not isinstance(form, dict) or form.get("family") != family:
                label = form.get("name", f"form #{index}") if isinstance(form, dict) else index
                raise RegistryError(f"{include}: form {label} is not a {family} form")
            forms.append(form)
        for index, variant in enumerate(part.get("encoding_variant", [])):
            if not isinstance(variant, dict) or variant.get("family") != family:
                label = variant.get("of", f"#{index}") if isinstance(variant, dict) else index
                raise RegistryError(f"{include}: encoding variant {label} is not a {family} encoding")
            registry.setdefault("encoding_variant", []).append(variant)
    return registry

def load_snapshot(path=SNAPSHOT):
    """Index the normalised XML snapshot: source line, encodings, default variants."""
    source = None
    encodings = {}
    variants = {}
    with open(path, encoding="utf-8") as handle:
        for line in handle:
            record = json.loads(line)
            kind = record.get("kind")
            if kind == "source":
                source = record
            elif kind == "encoding":
                encodings[record["name"]] = record
            elif kind == "variant" and record.get("condition") == "default":
                variants[(record["instruction"], record["encoding"])] = record
    return {"source": source or {}, "encodings": encodings, "variants": variants}

def _family_encoding(family):
    return "VOP3_SDST_ENC" if family == "VOP3SDST" else "ENC_" + family


def _rust_family(family):
    return "Vop3Sdst" if family == "VOP3SDST" else family[0] + family[1:].lower()

def _check_rule(name, rule, errors):
    implemented = OPERAND_RULES.get(name)
    if implemented is None:
        errors.append(f"operand rule {name}: not implemented by the decoder")
        return
    unsupported = rule.get("unsupported", [])
    unknown = sorted(set(unsupported) - ALL_COMBOS)
    if unknown:
        errors.append(f"operand rule {name}: unknown unsupported combos {unknown}")
    if len(set(unsupported)) != len(unsupported):
        errors.append(f"operand rule {name}: duplicate unsupported combos")
    if set(unsupported) != implemented["unsupported"]:
        errors.append(
            f"operand rule {name}: unsupported combos differ from those the decoder rejects"
        )
    declared = {key: value for key, value in rule.items() if key != "unsupported"}
    if declared != implemented["shape"]:
        errors.append(
            f"operand rule {name}: declaration differs from the decoder's implemented rule"
        )

def _check_xml(form, rule, snapshot, errors):
    label = form["name"]
    encoding_name = _family_encoding(form["family"])
    encoding = snapshot["encodings"].get(encoding_name)
    if encoding is None:
        errors.append(f"{label}: family {form['family']} has no XML encoding {encoding_name}")
        return
    variant = snapshot["variants"].get((form["name"], encoding_name))
    if variant is None:
        errors.append(f"{label}: no default {encoding_name} variant in the XML snapshot")
        return
    if variant["opcode"] != form["opcode"]:
        errors.append(
            f"{label}: opcode {form['opcode']} disagrees with the XML opcode {variant['opcode']}"
        )
    if _identifier(encoding, form["opcode"]) not in encoding["identifiers"]:
        errors.append(f"{label}: opcode {form['opcode']} is not an identifier of {encoding_name}")
    operands = {}
    scc_in = scc_out = False
    implicit = set()
    vcc_operands = []
    exec_operands = []
    dsmem = []
    ds_addtid = form["operation"] in DS_ADDTID_OPERATIONS
    m0_inputs = 0
    control_mask = CONTROL_OPERATIONS.get(form["operation"], (None, None, None))[2]
    mask_inputs = 0
    for field, data_format, kind, size, is_input, is_output, is_implicit, encoded in variant["operands"]:
        if kind == "OPR_SSRC_SPECIAL_SCC":
            scc_in |= is_input
            scc_out |= is_output
        elif control_mask and (field, kind, data_format, size, is_input, is_output, is_implicit, encoded) == (
            "", control_mask, "FMT_NUM_M64", 64, True, False, True, True
        ):
            mask_inputs += 1
        elif field:
            operands[field] = (data_format, kind, size, is_input, is_output)
        elif kind == "OPR_VCC":
            vcc_operands.append((data_format, size, is_input, is_output))
        elif kind == "OPR_SDST_EXEC":
            # The EXEC mask is an implicit operand: the XML lists it as a read
            # and a write for the forms that update it.
            exec_operands.append((is_input, is_output))
        elif ds_addtid and (field, kind, data_format, size, is_input, is_output, is_implicit, encoded) == (
            "", "OPR_SDST_M0", "FMT_NUM_B32", 32, True, False, True, True
        ):
            m0_inputs += 1
        elif kind == "OPR_DSMEM" and _rule_kind(form) == "data_share":
            dsmem.append((data_format, size, is_input, is_output))
        else:
            implicit.add(kind)
    def exact_vcc(field):
        return (
            isinstance(field, dict)
            and field.get("class") == "sgpr"
            and field.get("min") == 106
            and field.get("max") == 106
        )

    well_formed = _well_formed(rule)
    explicit_vcc_input = bool(
        well_formed
        and any(
            exact_vcc(src)
            and operands.get(src["field"], (None, None, None, None, None))[:2]
            == ("FMT_NUM_M64", "OPR_SREG")
            and operands[src["field"]][3:]
            == (True, False)
            for src in rule["src"]
        )
    )
    explicit_vcc_output = bool(
        well_formed
        and exact_vcc(rule.get("sdst"))
        and isinstance(rule["sdst"].get("field"), str)
        and operands.get(rule["sdst"]["field"], (None, None, None, None, None))[:2]
        == ("FMT_NUM_M64", "OPR_SREG")
        and operands[rule["sdst"]["field"]][3:]
        == (False, True)
    )
    implicit_vcc_input = vcc_operands.count(("FMT_NUM_M64", 64, True, False))
    if form["carry_in"] == "vcc":
        if implicit_vcc_input + int(explicit_vcc_input) != 1:
            errors.append(f"{label}: carry_in vcc requires one implicit or explicit XML VCC input")
        if ("FMT_NUM_M64", 64, True, False) in vcc_operands:
            vcc_operands.remove(("FMT_NUM_M64", 64, True, False))
    implicit_vcc_output = vcc_operands.count(("FMT_NUM_M64", 64, False, True))
    if form["vcc"] == "lane_mask":
        if implicit_vcc_output + int(explicit_vcc_output) != 1:
            errors.append(f"{label}: vcc lane_mask but the XML has no implicit or explicit VCC output")
        if ("FMT_NUM_M64", 64, False, True) in vcc_operands:
            vcc_operands.remove(("FMT_NUM_M64", 64, False, True))
    if vcc_operands:
        implicit.add("OPR_VCC")
    if control_mask and mask_inputs != 1:
        errors.append(f"{label}: expected one implicit {control_mask} input in the XML")
    if implicit:
        errors.append(f"{label}: XML implicit operands {sorted(implicit)} are not declared")
    if scc_in != (form["carry_in"] == "scc"):
        errors.append(f"{label}: carry_in {form['carry_in']} contradicts the XML SCC input")
    if scc_out != (form["scc"] != "unchanged"):
        errors.append(f"{label}: scc {form['scc']} contradicts the XML SCC output")
    if form["exec"] == "unchanged":
        if exec_operands:
            errors.append(f"{label}: the XML has an implicit EXEC operand but no EXEC effect is declared")
    elif exec_operands.count((True, False)) != 1 or exec_operands.count((False, True)) != 1:
        errors.append(
            f"{label}: exec {form['exec']} needs one implicit EXEC read and one implicit EXEC write"
        )
    if _rule_kind(form) == "data_share":
        dsmem_directions = [(is_input, is_output) for _, _, is_input, is_output in dsmem]
        atomic = form["operation"] in DS_ATOMIC_OPERATIONS
        if atomic:
            expected_memory = [(False, True), (True, False)]
        else:
            expected_memory = {
                "ds_write": [(False, True)], "ds_write2": [(False, True)],
                "ds_read": [(True, False)], "ds_read2": [(True, False)],
                "ds_read_addtid": [(True, False)], "ds_write_addtid": [(False, True)],
                "ds_permute": [],
                "ds_swizzle": [],
            }[form["operation"]]
        if sorted(dsmem_directions) != sorted(expected_memory):
            errors.append(f"{label}: XML DSMEM direction does not match {form['operation']}")
        def vgpr(fmt, size, direction):
            return (fmt, "OPR_VGPR", size, *direction)
        if ds_addtid:
            read = form["operation"] == "ds_read_addtid"
            field = "VDST" if read else "DATA0"
            if m0_inputs != 1:
                errors.append(f"{label}: LDS ADDTID requires one implicit M0 input")
            if dsmem != [("FMT_NUM_B32", 32, read, not read)]:
                errors.append(f"{label}: XML DSMEM does not match the dword transfer")
            if operands != {field: vgpr("FMT_NUM_B32", 32, (not read, read))}:
                errors.append(f"{label}: XML explicit operands do not match the ADDTID rule")
            return
        narrow_read = form["operation"] == "ds_read" and form.get("name") in DS_NARROW_READS
        if narrow_read:
            width, _ = DS_NARROW_READS[form["name"]]
            expected_dsmem_fmt = {8: "FMT_NUM_B8", 16: "FMT_NUM_B16"}[width]
            for fmt, size, is_input, is_output in dsmem:
                if (is_input, is_output) == (True, False):
                    if fmt != expected_dsmem_fmt or size != width:
                        errors.append(f"{label}: XML DSMEM implicit read must be {expected_dsmem_fmt} at exact transfer width {width}")
            addr = operands.get("ADDR")
            if addr != vgpr("FMT_NUM_B32", 32, (True, False)):
                errors.append(f"{label}: XML explicit operands do not match the DS operand rule")
            vdst = operands.get("VDST")
            signed = form.get("signedness") == "signed"
            if form["name"] in DS_D16_READS:
                expected_vdst_fmt = "FMT_NUM_PK2_I16" if signed else "FMT_NUM_PK2_U16"
            else:
                expected_vdst_fmt = "FMT_NUM_I32" if signed else "FMT_NUM_U32"
            if vdst != vgpr(expected_vdst_fmt, 32, (False, True)):
                errors.append(f"{label}: XML explicit operands do not match the DS operand rule")
            if set(operands) != {"ADDR", "VDST"}:
                errors.append(f"{label}: XML explicit operands do not match the DS operand rule")
            return
        if form["operation"] == "ds_write" and form.get("name") in DS_NARROW_WRITES:
            narrow_width = DS_NARROW_WRITES[form["name"]]
            narrow_fmt = "FMT_NUM_B8" if narrow_width == 8 else "FMT_NUM_B16"
            expected_dsmem = [(narrow_fmt, narrow_width, False, True)]
            if dsmem != expected_dsmem:
                errors.append(f"{label}: XML implicit dsmem does not match the narrow DS write rule")
            data_fmt = narrow_fmt
            data_width = narrow_width
            if form["name"] in DS_D16_WRITES:
                data_fmt = "FMT_NUM_PK4_B8" if narrow_width == 8 else "FMT_NUM_PK2_B16"
                data_width = 32
            expected_operands = {
                "ADDR": vgpr("FMT_NUM_B32", 32, (True, False)),
                "DATA0": vgpr(data_fmt, data_width, (True, False)),
            }
            if operands != expected_operands:
                errors.append(f"{label}: XML explicit operands do not match the DS operand rule")
            return
        if form["operation"] in {"ds_read", "ds_write"} and form["width"] in (64, 96, 128):
            width = form["width"]
            fmt = f"FMT_NUM_B{width}"
            read = form["operation"] == "ds_read"
            if dsmem != [(fmt, width, read, not read)]:
                errors.append(f"{label}: XML DSMEM does not match the wide transfer")
            field = "VDST" if read else "DATA0"
            expected_operands = {
                "ADDR": vgpr("FMT_NUM_B32", 32, (True, False)),
                field: vgpr(fmt, width, (not read, read)),
            }
            if operands != expected_operands:
                errors.append(f"{label}: XML explicit operands do not match the wide DS operand rule")
            return
        if form["operation"] in {"ds_read2", "ds_write2"} and form["width"] == 64:
            read = form["operation"] == "ds_read2"
            if dsmem != [("FMT_NUM_B64", 64, read, not read)]:
                errors.append(f"{label}: XML DSMEM does not match the qword pair")
            expected_operands = {"ADDR": vgpr("FMT_NUM_B32", 32, (True, False))}
            if read:
                expected_operands["VDST"] = vgpr("FMT_NUM_PK2_B64", 128, (False, True))
            else:
                expected_operands.update((field, vgpr("FMT_NUM_B64", 64, (True, False))) for field in ("DATA0", "DATA1"))
            if operands != expected_operands:
                errors.append(f"{label}: XML explicit operands do not match the qword pair rule")
            return
        if atomic:
            fmt = {
                "signed": "FMT_NUM_I32",
                "unsigned": "FMT_NUM_U32",
                "bitwise": "FMT_NUM_B32",
                "float": "FMT_NUM_F32",
            }.get(form["signedness"])
            if fmt is None:
                errors.append(f"{label}: LDS atomic requires a 32-bit word")
                return
            if any(memory_fmt != fmt or size != 32 for memory_fmt, size, _, _ in dsmem):
                errors.append(f"{label}: XML DSMEM read and write must be {fmt} at width 32")
            expected_operands = {
                "ADDR": vgpr("FMT_NUM_B32", 32, (True, False)),
                "DATA0": vgpr(fmt, 32, (True, False)),
            }
            if form["operation"] in DS_ATOMIC_DUAL or form["operation"] == DS_ATOMIC_PAIR:
                expected_operands["DATA1"] = vgpr(fmt, 32, (True, False))
            if form["operation"] == DS_ATOMIC_PAIR:
                expected_operands["VDST"] = vgpr("FMT_NUM_PK2_B32", 64, (False, True))
            elif "dst" in rule:
                expected_operands["VDST"] = vgpr(fmt, 32, (False, True))
            if operands != expected_operands:
                errors.append(f"{label}: XML explicit operands do not match the DS atomic rule")
            return
        expected_operands = {
            "ds_swizzle": {
                "VDST": vgpr("FMT_NUM_B32", 32, (False, True)),
                "ADDR": vgpr("FMT_NUM_B32", 32, (True, False)),
            },
            "ds_permute": {
                "VDST": vgpr("FMT_NUM_B32", 32, (False, True)),
                "ADDR": vgpr("FMT_NUM_B32", 32, (True, False)),
                "DATA0": vgpr("FMT_NUM_B32", 32, (True, False)),
            },
            "ds_write": {"ADDR": vgpr("FMT_NUM_B32", 32, (True, False)), "DATA0": vgpr("FMT_NUM_B32", 32, (True, False))},
            "ds_write2": {"ADDR": vgpr("FMT_NUM_B32", 32, (True, False)), "DATA0": vgpr("FMT_NUM_B32", 32, (True, False)), "DATA1": vgpr("FMT_NUM_B32", 32, (True, False))},
            "ds_read": {"VDST": vgpr("FMT_NUM_B32", 32, (False, True)), "ADDR": vgpr("FMT_NUM_B32", 32, (True, False))},
            "ds_read2": {"VDST": vgpr("FMT_NUM_PK2_B32", 64, (False, True)), "ADDR": vgpr("FMT_NUM_B32", 32, (True, False))},
        }[form["operation"]]
        if operands != expected_operands:
            errors.append(f"{label}: XML explicit operands do not match the DS operand rule")
        return
    if _rule_kind(form) == "image":
        # The MIMG operand set is fixed by the image contract: a written VDATA,
        # a read address tuple and the read resource and sampler descriptors.
        # Their variable widths (VADDR is 2 or 3 f32 components, SRSRC 4 or 8
        # SGPRs) are validated by the decoder, not through the ALU field rules.
        actual = set(operands)
        if actual not in ({"VDATA", "VADDR", "SRSRC"}, {"VDATA", "VADDR", "SRSRC", "SSAMP"}):
            errors.append(f"{label}: XML image operands {sorted(actual)} are not VDATA/VADDR/SRSRC with an optional SSAMP")
        else:
            vdata_direction = (True, False) if form["operation"] in {"image_store", "image_store_mip"} else (False, True)
            if operands["VDATA"][:3] != ("FMT_ANY", "OPR_VGPR", 128) or operands["VDATA"][3:] != vdata_direction:
                errors.append(f"{label}: VDATA direction does not match {form['operation']}")
            if operands["VADDR"][3:] != (True, False):
                errors.append(f"{label}: VADDR must be a read address input")
            if operands["SRSRC"][1:] != ("OPR_SREG_NONULL", 256, True, False):
                errors.append(f"{label}: SRSRC must be a read 256-bit aligned SGPR")
            if "SSAMP" in operands and operands["SSAMP"][1:] != ("OPR_SREG_NONULL", 128, True, False):
                errors.append(f"{label}: SSAMP must be a read 128-bit aligned SGPR")
        return
    if rule is None:
        return
    if not _well_formed(rule):
        return  # the rule check already reported the malformed shape
    field_specs = {}
    if "dst" in rule:
        field_specs[rule["dst"]["field"]] = rule["dst"]
    if "sdst" in rule:
        field_specs[rule["sdst"]["field"]] = rule["sdst"]
    for src in rule["src"]:
        field_specs[src["field"]] = src
    fields = [(field, False) for field in list(field_specs)[: len(field_specs) - len(rule["src"])]]
    fields += [(src["field"], True) for src in rule["src"]]
    control_fields = set()
    if form["operation"] in CONTROL_S1 and len(rule["src"]) > 1:
        if form["operation"] == "bfe" and len(rule["src"]) >= 3:
            control_fields = {rule["src"][1]["field"], rule["src"][2]["field"]}
        else:
            # The shift count is S1, or S0 for a form that reads its sources reversed.
            control_fields = {rule["src"][0 if SOURCE_ORDER_KEY in form else 1]["field"]}
    for field, is_source in fields:
        if field not in operands:
            errors.append(f"{label}: XML has no operand {field}")
            continue
        data_format, kind, size, is_input, is_output = operands[field]
        if field == "SIMM16" and _rule_kind(form) == "control":
            expected_kind, expected_format = (
                ("OPR_LABEL", "FMT_NUM_I16") if form["operands"] == "sopp_branch"
                else ("OPR_WAITCNT", "FMT_NUM_B16")
            )
            if [field, expected_format, expected_kind, 16, True, False, False, True] not in variant["operands"]:
                errors.append(f"{label}: SIMM16 is not an encoded {expected_kind} input")
            continue
        if field == "SIMM16":
            # The 16-bit immediate: signed forms read it as FMT_NUM_I16 (sign
            # extended), unsigned compares as FMT_NUM_U16 (zero extended).
            wanted = "FMT_NUM_U16" if form["signedness"] == "unsigned" else "FMT_NUM_I16"
            if size != 16 or data_format != wanted:
                errors.append(f"{label}: SIMM16 is {size} bits {data_format} in the XML, expected 16 {wanted}")
            if (is_input, is_output) != (True, False):
                errors.append(f"{label}: {field} direction disagrees with the XML")
            continue
        field_spec = field_specs[field]
        mask_field = exact_vcc(field_spec)
        bits = form.get(SOURCE_BITS_KEY) if is_source else None
        control_bits = CONTROL_FIELD_BITS.get(form["operation"], {}).get(field)
        expected = 64 if mask_field else (32 if field in control_fields else (control_bits or (bits if type(bits) is int else form["width"])))

        if not is_source and form["vcc"] == "sdst_lane_mask":
            # The XML describes the Wave64 pair. The Wave32 ABI writes one SGPR.
            expected = 64
            if (kind, data_format) != ("OPR_SREG", "FMT_NUM_M64"):
                errors.append(f"{label}: {field} is not a scalar mask destination in the XML")
        if size != expected:
            errors.append(f"{label}: {field} is {size} bits in the XML, declared {expected}")
        # The XML marks both swap operands as outputs. Guide 12.8 also
        # reads both old values before assigning either result.
        direction = (False, True) if _rule_kind(form) == "vector_swap" else (is_source, not is_source)
        if (is_input, is_output) != direction:
            errors.append(f"{label}: {field} direction disagrees with the XML")
        if mask_field:
            if (kind, data_format) != ("OPR_SREG", "FMT_NUM_M64"):
                errors.append(f"{label}: {field} is not a scalar mask in the XML")
        elif control_bits:
            if data_format != f"FMT_NUM_U{control_bits}":
                errors.append(
                    f"{label}: control operand {field} has XML format {data_format}, not FMT_NUM_U{control_bits}"
                )
        elif field in control_fields:
            wanted = "FMT_NUM_PK2_U16" if _rule_kind(form) == "vector_packed" else "FMT_NUM_U32"
            if data_format != wanted:
                errors.append(
                    f"{label}: control operand {field} has XML format {data_format}, not {wanted}"
                )
        elif type(bits) is int and form["operation"] == "sext":
            if data_format != f"FMT_NUM_I{bits}":
                errors.append(f"{label}: {field} has XML format {data_format}, not FMT_NUM_I{bits}")
        elif is_source and data_format not in (
            {f"FMT_NUM_{'I' if form['signedness'] == 'signed' else 'U'}{form['width']}"}
            if form["operands"]
            in ("vopc_vcc_half", "vopc_vcc_pair", "sopc_sgpr_pair", "sopc_sgpr_pair_bit", "vop3_cmp_vgpr2", "vop3_cmp_pair")
            and form["signedness"] in ("signed", "unsigned", "bitwise")
            else SOURCE_FORMATS_BY_OPERATION.get(form["operation"], set())
            if form["operation"] in SOURCE_FORMATS_BY_OPERATION
            else {DOT_ACCUMULATOR_FORMATS[form["signedness"]]}
            if _rule_kind(form) == "vector_packed"
            and form["operation"] in DOT_OPERATIONS
            and field == "SRC2"
            else PACKED_SOURCE_FORMATS.get(form["signedness"], ())
            if _rule_kind(form) == "vector_packed"
            else SOURCE_FORMATS.get(form["signedness"], ())
        ):
            errors.append(
                f"{label}: signedness {form['signedness']} contradicts XML format {data_format}"
            )
    extra = sorted(set(operands) - {field for field, _ in fields})
    if extra:
        errors.append(f"{label}: XML operands {extra} are not covered by rule {form['operands']}")

def _identifier(encoding, opcode):
    fields = dict((name, ranges) for name, ranges in encoding["fields"])
    ranges = fields["OP"]
    base = encoding["identifiers"][0]
    if len(ranges) == 1:
        (offset, size), = ranges
        base &= ~(((1 << size) - 1) << offset)
        return base | (opcode << offset)
    # Split OP field (MIMG): the XML lists the ranges high-bits-first, so the
    # first range holds the low opcode bits and the second the high bit(s).
    (offset, size), (high_offset, high_size) = ranges
    base &= ~(((1 << size) - 1) << offset)
    base &= ~(((1 << high_size) - 1) << high_offset)
    low = opcode & ((1 << size) - 1)
    high = opcode >> size
    return base | (low << offset) | (high << high_offset)

def validate(registry, snapshot):
    """Return every error in the registry; an empty list means it is valid."""
    errors = []
    unknown = sorted(set(registry) - TOP_KEYS)
    if unknown:
        errors.append(f"unknown top-level keys {unknown}")
    if type(registry.get("schema")) is not int or registry["schema"] != SCHEMA:
        errors.append(f"schema {registry.get('schema')!r} is not {SCHEMA}")
    if registry.get("architecture") != ARCHITECTURE:
        errors.append(f"architecture {registry.get('architecture')!r} is not {ARCHITECTURE}")
    if registry.get("source_sha256") != snapshot["source"].get("sha256"):
        errors.append("source_sha256 does not match the XML snapshot")
    documents = registry.get("documents", {})
    for name, document in documents.items():
        if name not in DOCUMENTS:
            errors.append(f"unknown document {name}")
        elif document != PINNED_DOCUMENTS[name]:
            errors.append(f"document {name}: differs from the pinned public document")
    deferred = registry.get("append_after_variants", [])
    if not isinstance(deferred, list) or any(not isinstance(family, str) for family in deferred):
        errors.append("append_after_variants must be an array of family names")
    elif len(set(deferred)) != len(deferred):
        errors.append("append_after_variants names a family twice")
    else:
        declared_families = {form.get("family") for form in registry.get("form", [])}
        for family in deferred:
            if family not in declared_families:
                errors.append(f"append_after_variants: unknown family {family!r}")
    if "guide" not in documents:
        errors.append("the guide document is not declared")
    rules = registry.get("operand_rules", {})
    for name, rule in rules.items():
        _check_rule(name, rule, errors)
    forms = registry.get("form", [])
    if not forms:
        errors.append("the registry declares no forms")
    seen = {"name": set(), "opcode": set(), "variant": set()}
    for index, form in enumerate(forms):
        label = form.get("name", f"form #{index}")
        missing = sorted(FORM_KEYS - set(form))
        extra = sorted(
            set(form) - FORM_KEYS
            - {SHIFT_KEY, SHIFT_AMOUNT_KEY, RELATION_KEY, SOURCE_BITS_KEY, SOURCE_ORDER_KEY}
        )
        if missing:
            errors.append(f"{label}: incomplete, missing {missing}")
        if extra:
            errors.append(f"{label}: unknown keys {extra}")
        if missing:
            continue
        for key, vocabulary in (
            ("operation", OPERATIONS), ("signedness", SIGNEDNESS), ("carry_in", CARRY_IN),
            ("scc", SCC), ("vcc", MASK), ("exec", EXEC), ("wave", WAVE),
        ):
            if form[key] not in vocabulary:
                errors.append(f"{label}: unknown {key} {form[key]!r}")
        if not isinstance(form["name"], str) or not NAME.match(form["name"]):
            errors.append(f"{label}: invalid name")
        if not isinstance(form["variant"], str) or not VARIANT.match(form["variant"]):
            errors.append(f"{label}: invalid variant {form['variant']!r}")
        if form["variant"] in RESERVED_VARIANTS:
            errors.append(f"{label}: variant {form['variant']!r} is reserved")
        if type(form["opcode"]) is not int or not 0 <= form["opcode"] <= U16_MAX:
            errors.append(f"{label}: invalid opcode")
        reads_vcc = form["operands"] == "vop2_vcc"
        wave = "wave32" if reads_vcc else WAVE_BY_KIND.get(_rule_kind(form), "any")
        if (form["carry_in"] == "vcc") != reads_vcc:
            errors.append(f"{label}: implicit VCC input requires the vop2_vcc rule")
        if form["wave"] in WAVE and form["wave"] != wave:
            errors.append(f"{label}: wave {form['wave']} is not enforced for this rule (requires {wave})")
        lane_mask = _rule_kind(form) == "vector_compare" or (reads_vcc and form["operation"] != "cselect")
        vcc = "lane_mask" if lane_mask else "unchanged"
        if form["vcc"] in MASK and form["vcc"] != vcc:
            errors.append(
                f"{label}: vcc {form['vcc']} contradicts rule {form['operands']} "
                f"(requires {vcc})"
            )
        if form["exec"] != "unchanged":
            # The EXEC-writing forms are the Wave32 `_B32` SAVEEXEC and WREXEC
            # families of guide 12.3, printed pages 117-122. Each reads EXEC_LO,
            # writes the combined result back to EXEC_LO and sets SCC.
            if form["family"] != "SOP1" or form["width"] != 32:
                errors.append(f"{label}: exec {form['exec']} is only defined for 32-bit SOP1 forms")
            elif form["operands"] != "sop1_saveexec":
                errors.append(f"{label}: exec {form['exec']} requires the sop1_saveexec rule")
            elif form["operation"] not in EXEC_COMBINE:
                errors.append(
                    f"{label}: exec {form['exec']} requires one of the EXEC-combining operations"
                )
            elif form["scc"] != "nonzero":
                errors.append(f"{label}: exec {form['exec']} requires the nonzero SCC effect")
        if form["operation"] == "ds_read" and form.get("name") in DS_NARROW_READS:
            expected_width = DS_NARROW_READS[form["name"]][0]
            if type(form["width"]) is not int or form["width"] != expected_width:
                errors.append(f"{label}: width {form['width']} is not supported for narrow ds_read {form['name']}")
        elif form["operation"] == "ds_write" and form.get("name") in DS_NARROW_WRITES:
            expected_width = DS_NARROW_WRITES[form["name"]]
            if type(form["width"]) is not int or form["width"] != expected_width:
                errors.append(f"{label}: width {form['width']} is not supported for narrow ds_write {form['name']}")
        else:
            expected_width = (_implemented_rule(form) or {}).get("width", 32)
            if type(form["width"]) is not int or form["width"] != expected_width:
                errors.append(f"{label}: width {form['width']} is not supported")
        for key, value in (
            ("name", form["name"]),
            ("opcode", (form["family"], form["opcode"])),
            # Variants are names in their operand rule's enum.
            ("variant", (_rule_enum(form), form["variant"])),
        ):
            if value in seen[key]:
                shown = form["variant"] if key == "variant" else value
                errors.append(f"{label}: duplicate {key} {shown}")
            seen[key].add(value)
        if (
            # #818: an image sample operation carries no ALU signedness.
            form["operation"] not in IMAGE_OPERATIONS
            and (
                (form["operation"] in LOGICAL and form["signedness"] != "bitwise")
                or (form["operation"] in ARITHMETIC and form["signedness"] == "bitwise")
                # Float operands: the rounding set and the VOP2 binary32 arithmetic
                # (#784) admit float signedness, and the VOPC binary32 compares
                # (#786) require it. The operand rule decides, not the operation
                # name: an integer add shares the name `add` with the binary32 one.
                or (
                    _rule_kind(form) not in {"vector_packed", "data_share"}
                    and (form["operands"] in FLOAT_RULE_OPERATIONS)
                    != (form["signedness"] == "float")
                )
                # A binary32 rule names only the operations that rule takes.
                or (
                    form["operands"] in FLOAT_RULE_OPERATIONS
                    and form["operation"] not in FLOAT_RULE_OPERATIONS[form["operands"]]
                )
            )
        ):
            errors.append(
                f"{label}: signedness {form['signedness']} contradicts operation {form['operation']}"
            )
        if form["operation"] in SHIFTS:
            bits = form.get(SHIFT_KEY)
            if _rule_kind(form) == "vector_packed":
                # A packed dword holds two 16-bit lanes, so the per-half count
                # is four bits wide even though the XML operand is 32 bits.
                if type(bits) is not int or bits != 4:
                    errors.append(
                        f"{label}: {SHIFT_KEY} must be log2 of the packed lane width (16), got {bits!r}"
                    )
            elif type(bits) is not int or not 0 < bits < 32 or (1 << bits) != form["width"]:
                errors.append(
                    f"{label}: {SHIFT_KEY} must be log2 of the width ({form['width']}), got {bits!r}"
                )
        elif SHIFT_KEY in form:
            errors.append(f"{label}: {SHIFT_KEY} on a non-shift operation")
        if form["operation"] == "lshl_add":
            amount = form.get(SHIFT_AMOUNT_KEY)
            if type(amount) is not int or amount not in SHIFT_AMOUNTS:
                errors.append(
                    f"{label}: {SHIFT_AMOUNT_KEY} must be one of {sorted(SHIFT_AMOUNTS)}, got {amount!r}"
                )
        elif SHIFT_AMOUNT_KEY in form:
            errors.append(f"{label}: {SHIFT_AMOUNT_KEY} on a non-lshl_add operation")
        if SOURCE_ORDER_KEY in form:
            order = form[SOURCE_ORDER_KEY]
            if not isinstance(order, str) or order not in SOURCE_ORDERS:
                errors.append(f"{label}: unknown {SOURCE_ORDER_KEY} {order!r}")
            elif _rule_kind(form) not in ("vector", "vector_packed"):
                errors.append(f"{label}: {SOURCE_ORDER_KEY} on a non-vector form")
        if not reads_vcc and form["operation"] in SCC_READERS and form["carry_in"] != "scc":
            errors.append(f"{label}: operation {form['operation']} reads SCC (requires carry_in scc)")
        if form["operation"] == "sext":
            bits = form.get(SOURCE_BITS_KEY)
            if type(bits) is not int or bits not in SOURCE_BITS:
                errors.append(f"{label}: {SOURCE_BITS_KEY} must be one of {sorted(SOURCE_BITS)}, got {bits!r}")
        elif form["operation"] in (
            "cvt_f16_f32",
            "cvt_f32_f16",
            "sat_pk_u8_i16",
            "pack_b32_f16",
        ):
            bits = form.get(SOURCE_BITS_KEY)
            if type(bits) is not int or bits not in (16, 32):
                errors.append(
                    f"{label}: {SOURCE_BITS_KEY} must be 16 or 32 for a half conversion, got {bits!r}"
                )
        elif SOURCE_BITS_KEY in form:
            errors.append(f"{label}: {SOURCE_BITS_KEY} on a non-sext operation")
        if form["operation"] == "compare":
            relation = form.get(RELATION_KEY)
            if not isinstance(relation, str) or relation not in RELATIONS:
                errors.append(f"{label}: unknown or missing {RELATION_KEY} {relation!r}")
            elif (relation, form["signedness"]) not in COMPARE_PRIMITIVES:
                errors.append(f"{label}: no primitive implements {relation}/{form['signedness']}")
            elif relation in VECTOR_ONLY_RELATIONS and _rule_kind(form) != "vector_compare":
                errors.append(f"{label}: relation {relation} exists only for VOPC compares")
            elif _rule_kind(form) == "immediate_compare":
                base = SOPK_COMPARE_BASES.get(form["signedness"])
                expected = None if base is None else base + SOPK_RELATION_ORDER.index(relation) \
                    if relation in SOPK_RELATION_ORDER else None
                if form["opcode"] != expected:
                    errors.append(
                        f"{label}: relation {relation}/{form['signedness']} has SOPK opcode "
                        f"{expected} (guide 13.1.2), not {form['opcode']}"
                    )
            elif _rule_kind(form) == "vector_compare" and form["signedness"] == "float":
                # VOPC binary32 compares (#786): guide Table 61 offsets 0-15.
                expected = VOPC_F32_BASE + VOPC_F32_RELATION_OFFSETS[relation] \
                    if relation in VOPC_F32_RELATION_OFFSETS else None
                if form["opcode"] != expected:
                    errors.append(
                        f"{label}: relation {relation}/float has VOPC opcode "
                        f"{expected} (guide Table 61), not {form['opcode']}"
                    )
            elif _rule_kind(form) == "vector_compare":
                base = VOPC_INTEGER_BASES.get(expected_width, {}).get(form["signedness"])
                expected = None if base is None else base + VOPC_RELATION_OFFSETS[relation]
                if form["opcode"] != expected:
                    errors.append(
                        f"{label}: relation {relation}/{form['signedness']} has VOPC opcode "
                        f"{expected} (guide Table 59), not {form['opcode']}"
                    )
            # SOPC compares write SCC; VOPC compares write VCC and leave SCC.
            scc = "unchanged" if _rule_kind(form) == "vector_compare" else "relation"
            if form["scc"] != scc:
                errors.append(f"{label}: scc {form['scc']} contradicts compare (requires {scc})")
            if form["carry_in"] != "none":
                errors.append(f"{label}: carry_in {form['carry_in']} contradicts compare")
            primitive = (scc, None, False)
        elif form["operation"] in CONTROL_OPERATIONS:
            variant, operand_rule, _ = CONTROL_OPERATIONS[form["operation"]]
            signedness = "signed" if operand_rule == "sopp_branch" else "bitwise"
            if (form["variant"], form["operands"], form["signedness"]) != (variant, operand_rule, signedness):
                errors.append(f"{label}: control operation requires {variant}, {operand_rule}, {signedness}")
            if RELATION_KEY in form or form["width"] != 32:
                errors.append(f"{label}: control operation requires width 32 and no relation")
            primitive = ("unchanged", None, form["operation"] == "branch_scc_zero")
        elif _rule_kind(form) in (
            "vector", "vector_unary", "vector_swap", "vector_ternary", "vector_packed",
            "vector_mbcnt",
        ):
            if RELATION_KEY in form:
                errors.append(f"{label}: {RELATION_KEY} on a non-compare operation")
            key = (form["operation"], form["signedness"])
            table = {
                "vector": VCC_VECTOR_PRIMITIVES if reads_vcc else VECTOR_PRIMITIVES,
                "vector_unary": VECTOR_UNARY_PRIMITIVES,
                "vector_swap": {("swap", "bitwise"): "Swap"},
                "vector_ternary": VECTOR_TERNARY_PRIMITIVES,
                "vector_packed": VECTOR_PACKED_PRIMITIVES,
                "vector_mbcnt": VECTOR_MBCNT_PRIMITIVES,
            }[_rule_kind(form)]
            lowering = table.get(key)
            primitive = None if lowering is None else ("unchanged", lowering, False)
        elif _rule_kind(form) == "scalar_bit_test":
            if RELATION_KEY in form:
                errors.append(f"{label}: {RELATION_KEY} on a bit-test operation")
            if form["operation"] not in ("bitcmp0", "bitcmp1"):
                errors.append(f"{label}: bit-test rule requires bitcmp0 or bitcmp1")
            if form["carry_in"] != "none":
                errors.append(f"{label}: carry_in {form['carry_in']} contradicts bit-test")
            primitive = ("relation", None, False)
        elif _rule_kind(form) == "data_share":
            if RELATION_KEY in form:
                errors.append(f"{label}: {RELATION_KEY} on a data-share operation")
            if form["operation"] not in DS_OPERATIONS:
                errors.append(f"{label}: data-share rule requires a DS memory operation")
            if form["operation"] == "ds_read" and form.get("name") in DS_NARROW_READS:
                expected_signedness = DS_NARROW_READS[form["name"]][1]
                if form["signedness"] != expected_signedness:
                    errors.append(f"{label}: data-share ds_read operation requires {expected_signedness} signedness for narrow form {form['name']}")
            else:
                if form["name"] in DS_ATOMIC_FLOAT.get(form["operation"], ()):
                    expected_signedness = "float"
                elif form["operation"] in {"ds_atomic_min", "ds_atomic_max"}:
                    expected_signedness = "signed" if form["name"].endswith("_I32") else "unsigned"
                elif form["operation"] in DS_ATOMIC_OPERATIONS - DS_ATOMIC_BITWISE:
                    expected_signedness = "unsigned"
                else:
                    expected_signedness = "bitwise"
                if form["signedness"] != expected_signedness:
                    errors.append(f"{label}: data-share operation requires {expected_signedness} signedness")
            primitive = ("unchanged", None, False)
        elif _rule_kind(form) == "image":
            if RELATION_KEY in form:
                errors.append(f"{label}: {RELATION_KEY} on an image sample operation")
            if form["operation"] not in IMAGE_OPERATIONS:
                errors.append(f"{label}: image rule requires an image sample operation")
            expected_signedness = "unsigned" if form["operation"] == "image_get_resinfo" else "float"
            if form["signedness"] != expected_signedness:
                errors.append(f"{label}: image operation requires {expected_signedness} signedness")
            # Image samples write no SCC, VCC or EXEC and have no primitive.rs
            # function; behaviour is the MIMG contract, not a shared primitive.
            primitive = ("unchanged", None, False)
        else:
            if RELATION_KEY in form:
                errors.append(f"{label}: {RELATION_KEY} on a non-compare operation")
            table = IMMEDIATE_PRIMITIVES if _rule_kind(form) == "immediate" else PRIMITIVES
            primitive = table.get((form["operation"], form["signedness"]))
        if primitive is None:
            errors.append(f"{label}: no primitive implements {form['operation']}/{form['signedness']}")
        else:
            scc, _, takes_carry = primitive
            if form["scc"] != scc:
                errors.append(
                    f"{label}: scc {form['scc']} contradicts {form['operation']}/"
                    f"{form['signedness']} (requires {scc})"
                )
            if form["carry_in"] == "scc" and not takes_carry:
                errors.append(f"{label}: carry_in scc contradicts {form['operation']}/{form['signedness']}")
        rule = rules.get(form["operands"])
        if _implemented_rule(form) and "variant_of" in _implemented_rule(form):
            errors.append(f"{label}: operand rule {form['operands']} is only for encoding variants")
        if rule is None:
            errors.append(f"{label}: unknown operand rule {form['operands']!r}")
        elif rule.get("family") != form["family"]:
            errors.append(f"{label}: operand rule {form['operands']} is for {rule.get('family')}")
        elif form["operands"] in OPERAND_RULES and OPERAND_RULES[form["operands"]]["kind"] != (
            (_rule_kind(form) if _rule_kind(form) in ("vector_compare", "immediate_compare") else "compare")
            if form["operation"] == "compare"
            else "vector_swap" if form["operation"] == "swap"
            else "vector_unary" if _rule_kind(form) == "vector_unary" and form["operation"] in UNARY
            else "unary" if form["operation"] in UNARY or (
                form["operation"] == "mov" and form["family"] == "SOP1"
            ) or form["exec"] != "unchanged"
            else "vector_ternary" if _rule_kind(form) == "vector_ternary"
            else "vector_mbcnt" if _rule_kind(form) == "vector_mbcnt"
            else "vector_packed" if _rule_kind(form) == "vector_packed"
            else "vector" if _rule_kind(form) == "vector" and form["operation"] not in UNARY
            else "scalar_bit_test" if _rule_kind(form) == "scalar_bit_test"
            else "control" if form["operation"] in CONTROL_OPERATIONS
            else "immediate" if _rule_kind(form) == "immediate"
            else "image" if form["operation"] in IMAGE_OPERATIONS
            else "data_share" if form["operation"] in DS_OPERATIONS
            else "alu"
        ):
            errors.append(f"{label}: operation {form['operation']} does not fit rule {form['operands']}")
        _check_spec(label, form["spec"], documents, errors)
        verify = form["verify"]
        if not isinstance(verify, list) or not all(isinstance(item, str) for item in verify):
            errors.append(f"{label}: verify must be a list of evidence names")
            verify = []
        if not verify:
            errors.append(f"{label}: no verification requirement")
        if any(item not in EVIDENCE for item in verify):
            errors.append(f"{label}: unknown verification requirement in {verify}")
        if len(set(verify)) != len(verify):
            errors.append(f"{label}: duplicate verification requirement")
        _check_xml(form, rule, snapshot, errors)
    _check_variants(registry, rules, documents, snapshot, seen, errors)
    return errors

def _well_formed(rule):
    """Whether a rule has the dst/src shape the operand checks read."""
    return (
        isinstance(rule, dict)
        and isinstance(rule.get("src"), list)
        and all(isinstance(src, dict) and isinstance(src.get("field"), str) for src in rule["src"])
        and ("dst" not in rule or (isinstance(rule["dst"], dict) and isinstance(rule["dst"].get("field"), str)))
    )

def variant_row(registry, variant, base=None):
    """The base form re-encoded: its declaration with the variant's identity."""
    if base is None:
        base = next(form for form in registry["form"] if form.get("name") == variant["of"])
    _, vcc = OPERAND_RULES[variant["operands"]].get("vcc_transition", ("unchanged", "unchanged"))
    return dict(
        base, family=variant["family"], opcode=variant["opcode"], operands=variant["operands"],
        vcc=vcc, spec=variant["spec"], verify=variant["verify"],
    )

def _check_variants(registry, rules, documents, snapshot, seen, errors):
    forms = {form.get("name"): form for form in registry.get("form", [])}
    identities = {(form.get("name"), form.get("family")) for form in registry.get("form", [])}
    variants = registry.get("encoding_variant", [])
    if not isinstance(variants, list):
        errors.append("encoding_variant must be an array of tables")
        return
    for index, variant in enumerate(variants):
        if not isinstance(variant, dict):
            errors.append(f"encoding variant #{index}: must be a table, got {variant!r}")
            continue
        label = f"{variant.get('of', f'variant #{index}')!s} ({variant.get('family')!s})"
        missing = sorted(VARIANT_KEYS - set(variant))
        extra = sorted(set(variant) - VARIANT_KEYS)
        if missing:
            errors.append(f"{label}: incomplete encoding variant, missing {missing}")
        if extra:
            errors.append(f"{label}: unknown keys {extra}")
        if missing:
            continue
        malformed = [key for key in ("of", "family", "operands") if not isinstance(variant[key], str)]
        if malformed:
            errors.append(f"{label}: {malformed} must be strings")
            continue
        base = forms.get(variant["of"])
        if base is None:
            errors.append(f"{label}: encoding variant of an undeclared form")
            continue
        if type(variant["opcode"]) is not int or not 0 <= variant["opcode"] <= U16_MAX:
            errors.append(f"{label}: invalid opcode")
            continue
        if variant["family"] == base.get("family"):
            errors.append(f"{label}: an encoding variant must use another family than its form")
        identity = (variant["of"], variant["family"])
        if identity in identities:
            errors.append(f"{label}: duplicate encoding of {variant['of']}")
        identities.add(identity)
        if (variant["family"], variant["opcode"]) in seen["opcode"]:
            errors.append(f"{label}: duplicate opcode {(variant['family'], variant['opcode'])}")
        seen["opcode"].add((variant["family"], variant["opcode"]))
        implemented = OPERAND_RULES.get(variant["operands"]) if isinstance(variant["operands"], str) else None
        rule = rules.get(variant["operands"])
        if rule is None or implemented is None:
            errors.append(f"{label}: unknown operand rule {variant['operands']!r}")
            continue
        if rule.get("family") != variant["family"]:
            errors.append(f"{label}: operand rule {variant['operands']} is for {rule.get('family')}")
        if implemented.get("variant_of") != _rule_kind(base) or implemented["enum"] != _rule_enum(base):
            errors.append(
                f"{label}: operand rule {variant['operands']} cannot encode a {_rule_kind(base)} form"
            )
        _check_spec(label, variant["spec"], documents, errors)
        verify = variant["verify"]
        if (
            not isinstance(verify, list) or not all(isinstance(item, str) for item in verify)
            or not verify or any(item not in EVIDENCE for item in verify)
            or len(set(verify)) != len(verify)
        ):
            errors.append(f"{label}: invalid verification requirements {verify}")
        # The XML check runs on the re-encoded declaration, so the variant's
        # operands must agree with the base form's widths, signedness and effects.
        # An incomplete base form has its own diagnostic; checking its re-encoding
        # would only fail on the missing fields.
        if FORM_KEYS - set(base):
            errors.append(f"{label}: not checked, its form {variant['of']} is incomplete")
            continue
        base_vcc, _ = implemented.get("vcc_transition", ("unchanged", "unchanged"))
        if base["vcc"] != base_vcc:
            errors.append(
                f"{label}: operand rule {variant['operands']} requires a base "
                f"destination contract of {base_vcc}, got {base['vcc']}"
            )
        # The same base row as the completeness check above (with duplicate
        # declarations, the dict keeps the last one).
        _check_xml(variant_row(registry, variant, base), rule, snapshot, errors)
        # Explicit destinations and sources keep the base encoding's data format
        # in the same role. The implicit-to-explicit mask transition is checked
        # above and in _check_xml for each encoding.
        base_xml = snapshot["variants"].get((base["name"], _family_encoding(base["family"])))
        own_xml = snapshot["variants"].get((variant["of"], _family_encoding(variant["family"])))
        base_rule = rules.get(base.get("operands"))
        if base_xml and own_xml and _well_formed(base_rule) and _well_formed(rule):
            # Operands correspond by role, in rule order: the destination, then
            # each source (VSRC1 of VOP2 is SRC1 of VOP3).
            def roles(rule, record, explicit_dst):
                by_field = {row[0]: row[1] for row in record["operands"] if row[0]}
                fields = [rule["dst"]["field"]] if explicit_dst else []
                fields += [src["field"] for src in rule.get("src", [])]
                return [(field, by_field.get(field)) for field in fields]

            explicit_dst = "dst" in base_rule and "dst" in rule
            pairs = zip(roles(base_rule, base_xml, explicit_dst), roles(rule, own_xml, explicit_dst))
            for (base_field, base_format), (field, data_format) in pairs:
                if base_format != data_format:
                    errors.append(
                        f"{label}: XML {field} format {data_format} differs from the form's "
                        f"{base_field} format {base_format}"
                    )

def _implemented_rule(form):
    operands = form.get("operands")
    return OPERAND_RULES.get(operands) if isinstance(operands, str) else None

def _rule_kind(form):
    """The implemented kind of the form's operand rule, or None if unknown."""
    rule = _implemented_rule(form)
    return rule["kind"] if rule else None

def _rule_enum(form):
    """The generated enum of the form's operand rule, or None if unknown."""
    rule = _implemented_rule(form)
    return rule["enum"] if rule else None

def _check_spec(label, spec, documents, errors):
    has_guide = False
    if not isinstance(spec, list):
        errors.append(f"{label}: spec must be a list of references")
        return
    for ref in spec:
        if not isinstance(ref, dict) or set(ref) != {"document", "section", "page"}:
            errors.append(f"{label}: spec reference needs exactly document, section, page")
            continue
        if not isinstance(ref["document"], str):
            errors.append(f"{label}: spec document must be a name")
            continue
        if ref["document"] not in documents:
            errors.append(f"{label}: spec cites undeclared document {ref['document']!r}")
        if not SECTION.match(str(ref["section"])):
            errors.append(f"{label}: invalid spec section {ref['section']!r}")
        if type(ref["page"]) is not int or not 0 <= ref["page"] <= U16_MAX:
            errors.append(f"{label}: invalid spec page")
        if ref["document"] == "guide" and type(ref["page"]) is int and ref["page"] > 0:
            has_guide = True
    if not has_guide:
        errors.append(f"{label}: missing a guide section and page reference")

def render(registry, snapshot):
    """Return the complete generated Rust source. Requires a valid registry."""
    forms = registry["form"]
    # A family listed in append_after_variants is placed after the encoding
    # variants, so adding it does not move any pre-existing form or variant
    # index. Everything else keeps registry order.
    deferred = set(registry.get("append_after_variants", []))
    base_forms = [form for form in forms if form["family"] not in deferred]
    deferred_forms = [form for form in forms if form["family"] in deferred]
    enum_forms = base_forms + deferred_forms
    variants = registry.get("encoding_variant", [])
    variant_rows = [variant_row(registry, variant) for variant in variants]
    positions = {form["name"]: position for position, form in enumerate(base_forms)}
    for offset, form in enumerate(deferred_forms):
        positions[form["name"]] = len(base_forms) + len(variant_rows) + offset
    rule_names = sorted({form["operands"] for form in enum_forms})
    out = [
        "// @generated by crates/isa/generate_semantics.py from crates/isa/semantics/rdna2.toml.",
        "// Do not edit. Regenerate: python3 crates/isa/generate_semantics.py generate",
        "",
        "use crate::meta::EncodingFamily;",
        "use crate::primitive;",
        "use crate::semantics::{",
        "    CarryIn, Document, Evidence, FormSemantics, MaskEffect, Operation, OperandRule, SccEffect,",
        "    Signedness, SpecRef, VectorBinary, VectorLowering, VectorMbcnt, VectorPacked, VectorTernary,",
        "    VectorUnary, VectorVcc, Wave,"
        "};",
        "use crate::CompareRelation;",
        "",
        "/// Registry schema of the generated tables.",
        f"pub const GENERATED_SCHEMA: u32 = {registry['schema']};",
    ]
    # Rules that share a generated enum (VOP2 `vop2_vgpr` and `vop2_vgpr2`) render
    # it once, with the forms of all of them in registry order.
    rendered = set()
    for rule_name in rule_names:
        enum = OPERAND_RULES[rule_name]["enum"]
        if enum in rendered:
            continue
        rendered.add(enum)
        selected = [
            form for form in enum_forms if OPERAND_RULES[form["operands"]]["enum"] == enum
        ]
        out += _render_enum(rule_name, selected, snapshot, positions)
    variant_positions = {
        (variant["of"], variant["family"]): len(base_forms) + index
        for index, variant in enumerate(variants)
    }
    for rule_name in sorted({variant["operands"] for variant in variants}):
        selected = [variant for variant in variants if variant["operands"] == rule_name]
        out += _render_variants(rule_name, selected, registry, snapshot, variant_positions)
    # Encoding variants follow the forms, as rows of their own. Deferred
    # families are appended after them so pre-existing indices stay stable.
    forms = base_forms + variant_rows + deferred_forms
    out += [
        "",
        "/// Identity of every registry form and encoding variant; a family named in",
        "/// append_after_variants follows the encoding variants to keep existing",
        "/// positions stable, and the rest keep registry order.",
        f"pub const FORM_IDS: [(&str, EncodingFamily); {len(forms)}] = [",
    ]
    for form in forms:
        out.append(f"    (\"{form['name']}\", EncodingFamily::{_rust_family(form['family'])}),")
    out += [
        "];",
        "",
        "/// One validated row per registry form, in registry order.",
        f"pub static FORMS: [FormSemantics; {len(forms)}] = [",
    ]
    for form in forms:
        spec = ", ".join(
            f"SpecRef {{ document: Document::{DOCUMENTS[ref['document']]}, "
            f"section: \"{ref['section']}\", page: {ref['page']} }}"
            for ref in form["spec"]
        )
        verify = ", ".join(f"Evidence::{EVIDENCE[item]}" for item in form["verify"])
        out += [
            "    FormSemantics {",
            f"        name: \"{form['name']}\",",
            f"        family: EncodingFamily::{_rust_family(form['family'])},",
            f"        opcode: {form['opcode']},",
            f"        operation: Operation::{OPERATIONS[form['operation']]},",
            f"        signedness: Signedness::{SIGNEDNESS[form['signedness']]},",
            f"        carry_in: CarryIn::{CARRY_IN[form['carry_in']]},",
            f"        width: {form['width']},",
            f"        shift_count_bits: {form.get(SHIFT_KEY, 0)},",
            f"        shift_amount: {form.get(SHIFT_AMOUNT_KEY, 0)},",
            f"        swap_sources: {'true' if SOURCE_ORDER_KEY in form else 'false'},",
            f"        source_bits: {form.get(SOURCE_BITS_KEY, form['width'])},",
            "        relation: "
            + (f"Some(CompareRelation::{RELATIONS[form[RELATION_KEY]]})," if RELATION_KEY in form else "None,"),
            f"        scc: SccEffect::{SCC[form['scc']]},",
            f"        vcc: MaskEffect::{MASK[form['vcc']]},",
            f"        exec: MaskEffect::{EXEC[form['exec']]},",
            f"        wave: Wave::{WAVE[form['wave']]},",
            f"        operands: OperandRule::{OPERAND_RULES[form['operands']]['rust']},",
            f"        spec: &[{spec}],",
            f"        verify: &[{verify}],",
            "    },",
        ]
    out += ["];", ""]
    return "\n".join(out)

def _render_variants(rule_name, variants, registry, snapshot, positions):
    """One enum per variant rule: exactly its declared variants, with dispatch."""
    base_enum = OPERAND_RULES[rule_name]["enum"]
    enum = OPERAND_RULES[rule_name]["variant_enum"]
    family = variants[0]["family"]
    encoding = snapshot["encodings"][_family_encoding(family)]
    (offset, size), = dict((name, ranges) for name, ranges in encoding["fields"])["OP"]
    op_mask = ((1 << size) - 1) << offset
    fixed_mask = encoding["identifier_mask"] & ~op_mask
    fixed_bits = encoding["identifiers"][0] & fixed_mask
    if any(identifier & fixed_mask != fixed_bits for identifier in encoding["identifiers"]):
        raise ValueError(f"{family}: identifiers do not split into fixed bits and OP")
    variant_of = {form["name"]: form["variant"] for form in registry["form"]}
    rows = sorted(variants, key=lambda variant: variant["opcode"])
    suffix = ASSEMBLY_SUFFIX[family]
    out = [
        "",
        f"/// {family} encodings of registry forms (operand rule `{rule_name}`).",
        "#[derive(Clone, Copy, Debug, Eq, PartialEq)]",
        f"pub enum {enum} {{",
    ]
    for variant in variants:
        out += [
            f"    /// `{variant['of'].lower()}{suffix}` ({family} opcode {variant['opcode']}).",
            f"    {variant_of[variant['of']]},",
        ]
    out += [
        "}",
        "",
        f"impl {enum} {{",
        "    /// Every variant, in registry order.",
        f"    pub const ALL: [Self; {len(variants)}] = [",
    ]
    out += [f"        Self::{variant_of[variant['of']]}," for variant in variants]
    out += [
        "    ];",
        "",
        f"    /// Selects the variant from the first word of its {family} encoding: the",
        f"    /// encoding bits (mask 0x{fixed_mask:09_x}) and then the OP field (bits",
        f"    /// {offset}-{offset + size - 1}). `None` for undeclared opcodes.",
        "    pub const fn from_word(word: u32) -> Option<Self> {",
        f"        if word & 0x{fixed_mask:09_x} != 0x{fixed_bits:09_x} {{",
        "            return None;",
        "        }",
        f"        match (word >> {offset}) & 0x{(1 << size) - 1:x} {{",
    ]
    out += [f"            {row['opcode']} => Some(Self::{variant_of[row['of']]})," for row in rows]
    out += [
        "            _ => None,",
        "        }",
        "    }",
        "",
        "    /// The form this encodes, whose declaration it inherits.",
        f"    pub const fn base(self) -> {base_enum} {{",
        "        match self {",
    ]
    out += [
        f"            Self::{variant_of[variant['of']]} => {base_enum}::{variant_of[variant['of']]},"
        for variant in variants
    ]
    out += [
        "        }",
        "    }",
        "",
        f"    /// Assembler name of the {family} encoding, as LLVM prints it.",
        "    pub const fn assembly_name(self) -> &'static str {",
        "        match self {",
    ]
    out += [
        f"            Self::{variant_of[variant['of']]} => \"{variant['of'].lower()}{suffix}\","
        for variant in variants
    ]
    out += [
        "        }",
        "    }",
        "",
        "    /// The validated registry row of this encoding.",
        "    pub fn semantics(self) -> &'static FormSemantics {",
        "        &FORMS[match self {",
    ]
    out += [
        f"            Self::{variant_of[variant['of']]} => {positions[(variant['of'], variant['family'])]},"
        for variant in variants
    ]
    out += ["        }]", "    }", "}"]
    return out

def _render_image_enum(rule_name, forms, snapshot, positions):
    """One MIMG image-sample enum with the split OP field and the fixed 2D bits.

    MIMG spreads its 8-bit opcode across bit 0 (the high bit) and bits 24:18
    (the low seven bits), so the generic `from_word` that reads a contiguous OP
    field does not apply. The bounded scope fixes NSA, DIM, R128 and every
    cache/modifier flag; DMASK stays a variable field the decoder validates.
    """
    enum = OPERAND_RULES[rule_name]["enum"]
    family = forms[0]["family"]
    encoding = snapshot["encodings"][_family_encoding(family)]
    (offset, size), (low_offset, low_size) = dict(
        (name, ranges) for name, ranges in encoding["fields"]
    )["OP"]
    if (offset, size, low_offset, low_size) != (18, 7, 0, 1):
        raise ValueError(f"{family}: unexpected split OP field {encoding['fields']['OP']!r}")
    # The generic `from_word` reads a contiguous OP field; MIMG instead spreads
    # its opcode across bit 0 (the high bit) and bits 24:18 (the low seven
    # bits). `from_word` matches only the ENCODING bits and dispatches on the
    # opcode; the DIM, R128, NSA, DMASK and modifier flags are validated by the
    # decoder's image operand rule, so a wrong dimension stays `UnsupportedForm`.
    fixed_mask = 0xFC00_0000
    fixed_bits = 0xF000_0000
    out = [
        "",
        f"/// {family} image samples declared in the semantic registry (operand rule `{rule_name}`).",
        "#[derive(Clone, Copy, Debug, Eq, PartialEq)]",
        f"pub enum {enum} {{",
    ]
    for form in forms:
        out += [
            f"    /// `{form['name'].lower()}` ({family} opcode {form['opcode']}).",
            f"    {form['variant']},",
        ]
    by_opcode = {form["opcode"]: form["variant"] for form in forms}
    out += [
        "}",
        "",
        f"impl {enum} {{",
        f"    /// Every operation, in registry order.",
        f"    pub const ALL: [Self; {len(forms)}] = [",
    ]
    out += [f"        Self::{form['variant']}," for form in forms]
    out += [
        "    ];",
        "",
        f"    /// Selects the operation from the first word of its {family} encoding:",
        f"    /// the encoding bits (mask 0x{fixed_mask:09_x}) and then the split OP field",
        f"    /// (bits {offset}-{offset + size - 1} for the low bits and bit",
        f"    /// {low_offset} for the high bit). `None` for undeclared opcodes. The DIM,",
        "    /// R128, NSA, DMASK and modifier flags are checked separately by the decoder.",
        "    pub const fn from_word(word: u32) -> Option<Self> {",
        f"        if word & 0x{fixed_mask:09_x} != 0x{fixed_bits:09_x} {{",
        "            return None;",
        "        }",
        f"        let opcode = ((word >> {offset}) & 0x{(1 << size) - 1:x})",
        f"            | ((word & 0x{(1 << low_size) - 1:x}) << {size});",
        "        match opcode {",
    ]
    for form in sorted(forms, key=lambda form: form["opcode"]):
        out.append(f"            {form['opcode']} => Some(Self::{form['variant']}),")
    out += [
        "            _ => None,",
        "        }",
        "    }",
        "",
        "    /// Lower-case mnemonic.",
        "    pub const fn mnemonic(self) -> &'static str {",
        "        match self {",
    ]
    out += [f"            Self::{form['variant']} => \"{form['name'].lower()}\"," for form in forms]
    out += [
        "        }",
        "    }",
        "",
        "    /// The validated registry row.",
        "    pub fn semantics(self) -> &'static FormSemantics {",
        "        &FORMS[match self {",
    ]
    out += [f"            Self::{form['variant']} => {positions[form['name']]}," for form in forms]
    out += [
        "        }]",
        "    }",
        "}",
    ]
    return out

def _render_enum(rule_name, forms, snapshot, positions):
    enum = OPERAND_RULES[rule_name]["enum"]
    kind = OPERAND_RULES[rule_name]["kind"]
    if kind == "image":
        return _render_image_enum(rule_name, forms, snapshot, positions)
    rules = sorted({form["operands"] for form in forms})
    if any(OPERAND_RULES[name]["kind"] != kind for name in rules):
        raise ValueError(f"{enum}: operand rules {rules} of one enum differ in kind")
    table = re.sub(r"(?<!^)(?=[A-Z])", "_", enum).upper() + "_BY_OPCODE"
    family = forms[0]["family"]
    encoding = snapshot["encodings"][_family_encoding(family)]
    mask = encoding["identifier_mask"]
    (offset, size), = dict((name, ranges) for name, ranges in encoding["fields"])["OP"]
    op_mask = ((1 << size) - 1) << offset
    fixed_mask = mask & ~op_mask
    fixed_bits = encoding["identifiers"][0] & fixed_mask
    # Every identifier of the family must share the fixed bits, or the split
    # into an encoding test plus an OP match would change which words match.
    if any(identifier & fixed_mask != fixed_bits for identifier in encoding["identifiers"]) or (
        mask & op_mask != op_mask
    ):
        raise ValueError(f"{family}: identifiers do not split into fixed bits and OP")
    out = [
        "",
        f"/// {family} operations declared in the semantic registry (operand rule"
        f"{'s' if len(rules) > 1 else ''} {', '.join(f'`{name}`' for name in rules)}).",
        "#[derive(Clone, Copy, Debug, Eq, PartialEq)]",
        f"pub enum {enum} {{",
    ]
    for form in forms:
        carry = {"scc": " plus SCC", "vcc": " with VCC input"}.get(form["carry_in"], "")
        what = f"compare {form[RELATION_KEY]}" if RELATION_KEY in form else form["operation"]
        effect = f"VCC = {form['vcc']}" if form["vcc"] != "unchanged" else f"SCC = {form['scc']}"
        out += [
            f"    /// `{form['name'].lower()}` ({family} opcode {form['opcode']}): "
            f"{form['signedness']} {what}{carry}, {effect}.",
            f"    {form['variant']},",
        ]
    by_opcode = {form["opcode"]: form["variant"] for form in forms}
    out += [
        "}",
        "",
        f"/// {enum} by {family} OP field value; `None` for undeclared opcodes.",
        f"const {table}: [Option<{enum}>; {1 << size}] = [",
    ]
    out += [
        f"    Some({enum}::{by_opcode[opcode]})," if opcode in by_opcode else "    None,"
        for opcode in range(1 << size)
    ]
    out += [
        "];",
        "",
        f"impl {enum} {{",
        "    /// Every operation, in registry order.",
        f"    pub const ALL: [Self; {len(forms)}] = [",
    ]
    out += [f"        Self::{form['variant']}," for form in forms]
    out += [
        "    ];",
        "",
        f"    /// Selects the operation from a first instruction word: the {family} encoding",
        f"    /// bits (mask 0x{fixed_mask:09_x}) and then the OP field (bits {offset}-{offset + size - 1}).",
        "    pub const fn from_word(word: u32) -> Option<Self> {",
        f"        if word & 0x{fixed_mask:09_x} != 0x{fixed_bits:09_x} {{",
        "            return None;",
        "        }",
        f"        {table}[((word >> {offset}) & 0x{(1 << size) - 1:x}) as usize]",
        "    }",
        "",
        "    /// Lower-case mnemonic.",
        "    pub const fn mnemonic(self) -> &'static str {",
        "        match self {",
    ]
    out += [f"            Self::{form['variant']} => \"{form['name'].lower()}\"," for form in forms]
    out += [
        "        }",
        "    }",
        "",
        "    /// The validated registry row.",
        "    pub fn semantics(self) -> &'static FormSemantics {",
        "        &FORMS[match self {",
    ]
    out += [f"            Self::{form['variant']} => {positions[form['name']]}," for form in forms]
    out += [
        "        }]",
        "    }",
    ]
    if kind == "control":
        out += [
            "",
            "    /// Exact SIMM16 required by the fixture, or None for a displacement.",
            "    pub const fn required_immediate(self) -> Option<u16> {",
            "        match self {",
        ]
        for form in forms:
            exact = OPERAND_RULES[form["operands"]]["shape"].get("immediate")
            value = "None" if exact is None else f"Some({exact:#x})"
            out.append(f"            Self::{form['variant']} => {value},")
        out += [
            "        }",
            "    }",
            "",
            "    /// Constructs the existing decoded instruction, resolving a target only for a branch.",
            "    pub fn decode<E>(",
            "        self,",
            "        target: impl FnOnce() -> Result<usize, E>,",
            "    ) -> Result<crate::Instruction, E> {",
            "        Ok(match self {",
        ]
        for form in forms:
            variant = form["variant"]
            fields = " { target: target()? }" if form["operands"] == "sopp_branch" else ""
            out.append(f"            Self::{variant} => crate::Instruction::{variant}{fields},")
        out += ["        })", "    }", "}", "", "impl crate::Instruction {",
                "    /// The registry operation corresponding to a decoded SOPP control.",
                f"    pub const fn sopp_control(self) -> Option<{enum}> {{",
                "        match self {"]
        for form in forms:
            variant = form["variant"]
            fields = " { .. }" if form["operands"] == "sopp_branch" else ""
            out.append(f"            Self::{variant}{fields} => Some({enum}::{variant}),")
        out += ["            _ => None,", "        }", "    }", "}"]
        return out
    if kind == "data_share":
        return out + ["}"]
    if kind in ("vector_unary", "vector_swap"):
        out += [
            "",
            "    /// Assembler name of the 32-bit VOP1 encoding.",
            "    pub const fn assembly_name(self) -> &'static str {",
            "        match self {",
        ]
        suffix = "_e32" if kind == "vector_unary" else ""
        out += [f"            Self::{form['variant']} => \"{form['name'].lower()}{suffix}\"," for form in forms]
        out += ["        }", "    }"]
    if kind == "vector_swap":
        return out + ["}"]
    if kind == "vector_unary":
        out += [
            "",
            "    /// Per-lane integer operation selected by the registry.",
            "    pub const fn lowering(self) -> VectorUnary {",
            "        match self {",
        ]
        out += [
            f"            Self::{form['variant']} => "
            f"VectorUnary::{VECTOR_UNARY_PRIMITIVES[(form['operation'], form['signedness'])]},"
            for form in forms
        ]
        return out + ["        }", "    }", "}"]
    if kind == "immediate":
        out += [
            "",
            "    /// Whether the operation reads SCC (the conditional move's condition).",
            "    pub const fn reads_scc(self) -> bool {",
            "        match self {",
        ]
        out += [
            f"            Self::{form['variant']} => {'true' if form['carry_in'] == 'scc' else 'false'},"
            for form in forms
        ]
        out += [
            "        }",
            "    }",
            "",
            "    /// Whether the operation writes SCC.",
            "    pub const fn writes_scc(self) -> bool {",
            "        match self {",
        ]
        out += [
            f"            Self::{form['variant']} => {'false' if form['scc'] == 'unchanged' else 'true'},"
            for form in forms
        ]
        out += [
            "        }",
            "    }",
            "",
            "    /// Whether the operation always reads the old SDST (`D = D op imm`).",
            "    pub const fn reads_dst(self) -> bool {",
            "        match self {",
        ]
        out += [
            f"            Self::{form['variant']} => {'true' if form['operation'] in ('add', 'mul') else 'false'},"
            for form in forms
        ]
        out += [
            "        }",
            "    }",
            "",
            "    /// The new SDST (`None` leaves it unchanged) and, for forms that write it, the",
            "    /// new SCC (`None` leaves SCC unchanged). `dst` is the old SDST (ignored by",
            "    /// forms that do not read it) and `scc_in` the SCC read by the conditional move.",
            "    pub const fn evaluate(self, dst: u32, simm16: u16, scc_in: bool) -> (Option<u32>, Option<bool>) {",
            "        match self {",
        ]
        for form in forms:
            _, function, _ = IMMEDIATE_PRIMITIVES[(form["operation"], form["signedness"])]
            immediate = "primitive::sext_simm16(simm16)"
            variant = form["variant"]
            if form["operation"] == "mov":
                out.append(f"            Self::{variant} => (Some({immediate}), None),")
            elif form["operation"] == "cmov":
                out.append(
                    f"            Self::{variant} => (if scc_in {{ Some({immediate}) }} else {{ None }}, None),"
                )
            elif form["scc"] == "unchanged":
                out.append(f"            Self::{variant} => (Some(primitive::{function}(dst, {immediate})), None),")
            else:
                out += [
                    f"            Self::{variant} => {{",
                    f"                let (value, scc) = primitive::{function}(dst, {immediate});",
                    "                (Some(value), Some(scc))",
                    "            }",
                ]
        out += ["        }", "    }", "}"]
        return out
    if kind == "immediate_compare":
        out += [
            "",
            "    /// The relation tested, with SDST (S0) on the left.",
            "    pub const fn relation(self) -> CompareRelation {",
            "        match self {",
        ]
        out += [
            f"            Self::{form['variant']} => CompareRelation::{RELATIONS[form[RELATION_KEY]]},"
            for form in forms
        ]
        out += [
            "        }",
            "    }",
            "",
            "    /// The SCC: whether the relation holds for SDST and SIMM16, which signed forms",
            "    /// sign-extend and unsigned forms zero-extend.",
            "    pub const fn test(self, dst: u32, simm16: u16) -> bool {",
            "        match self {",
        ]
        for form in forms:
            function = COMPARE_PRIMITIVES[(form[RELATION_KEY], form["signedness"])]
            immediate = "primitive::sext_simm16(simm16)" if form["signedness"] == "signed" else "simm16 as u32"
            out.append(f"            Self::{form['variant']} => primitive::{function}(dst, {immediate}),")
        out += ["        }", "    }", "}"]
        return out
    if kind == "unary":
        out += [
            "",
            "    /// Whether the operation writes SCC.",
            "    pub const fn writes_scc(self) -> bool {",
            "        match self {",
        ]
        out += [
            f"            Self::{form['variant']} => {'false' if form['scc'] == 'unchanged' else 'true'},"
            for form in forms
        ]
        out += [
            "        }",
            "    }",
            "",
            "    /// Whether the operation writes the EXEC mask.",
            "    pub const fn writes_exec(self) -> bool {",
            "        match self {",
        ]
        out += [
            f"            Self::{form['variant']} => {'false' if form['exec'] == 'unchanged' else 'true'},"
            for form in forms
        ]
        out += [
            "        }",
            "    }",
            "",
            "    /// The destination value, the new EXEC mask and, for forms that write it,",
            "    /// the new SCC (`None` leaves SCC unchanged).",
            "    ///",
            "    /// EXEC is an implicit operand of the forms that write it: they combine",
            "    /// the source with the current mask. For every other form the mask is",
            "    /// returned unchanged.",
            "    pub const fn evaluate(self, src: u32, exec: u32) -> (u32, u32, Option<bool>) {",
            "        match self {",
        ]
        for form in forms:
            _, function, _ = PRIMITIVES[(form["operation"], form["signedness"])]
            if form["exec"] != "unchanged":
                # The combine primitives take the source and the mask, and return
                # the combined mask with the flag for it.
                combine = f"primitive::{function}(src, exec)"
                if form["exec"] == "exec_save":
                    # The destination receives the previous mask.
                    destination = "exec"
                else:
                    # The destination receives the new mask.
                    destination = "value"
                out += [
                    f"            Self::{form['variant']} => {{",
                    f"                let (value, scc) = {combine};",
                    f"                ({destination}, value, Some(scc))",
                    "            }",
                ]
                continue
            if form["operation"] == "sext":
                value = f"primitive::{function}(src, {form[SOURCE_BITS_KEY]})"
            else:
                value = f"primitive::{function}(src)"
            if form["scc"] == "unchanged":
                out.append(f"            Self::{form['variant']} => ({value}, exec, None),")
            else:
                out += [
                    f"            Self::{form['variant']} => {{",
                    f"                let (value, scc) = {value};",
                    "                (value, exec, Some(scc))",
                    "            }",
                ]
        out += ["        }", "    }", "}"]
        return out
    if kind == "vector_packed":
        out += [
            "",
            "    /// Assembler name of the VOP3P encoding, as LLVM prints it.",
            "    pub const fn assembly_name(self) -> &'static str {",
            "        match self {",
        ]
        out += [f"            Self::{form['variant']} => \"{form['name'].lower()}\"," for form in forms]
        out += [
            "        }",
            "    }",
            "",
            "    /// The per-half operation its MSL lowering uses.",
            "    pub const fn lowering(self) -> VectorPacked {",
            "        match self {",
        ]
        out += [
            f"            Self::{form['variant']} => "
            f"VectorPacked::{VECTOR_PACKED_PRIMITIVES[(form['operation'], form['signedness'])]},"
            for form in forms
        ]
        out += [
            "        }",
            "    }",
            "",
            "    /// Number of source operands the form reads (two, or three for the",
            "    /// packed multiply-add forms).",
            "    pub const fn source_operands(self) -> u8 {",
            "        match self {",
        ]
        for form in forms:
            count = len(OPERAND_RULES[form["operands"]]["shape"]["src"])
            out.append(f"            Self::{form['variant']} => {count},")
        out += ["        }", "    }"]
        return out + ["}"]
    if kind == "vector_mbcnt":
        out += [
            "",
            "    /// Assembler name of the VOP3 encoding, as LLVM prints it.",
            "    pub const fn assembly_name(self) -> &'static str {",
            "        match self {",
        ]
        out += [f"            Self::{form['variant']} => \"{form['name'].lower()}\"," for form in forms]
        out += [
            "        }",
            "    }",
            "",
            "    /// The cross-lane masked bit count the form performs (guide 12.12);",
            "    /// it reads ThreadPosition in addition to its two sources.",
            "    pub const fn lowering(self) -> VectorMbcnt {",
            "        match self {",
        ]
        out += [
            f"            Self::{form['variant']} => VectorMbcnt::{VECTOR_MBCNT_PRIMITIVES[(form['operation'], form['signedness'])]},"
            for form in forms
        ]
        out += [
            "        }",
            "    }",
            "",
            "    /// The operand rule the decoder applies.",
            "    pub const fn operand_rule(self) -> OperandRule {",
            "        match self {",
        ]
        out += [
            f"            Self::{form['variant']} => OperandRule::{OPERAND_RULES[form['operands']]['rust']},"
            for form in forms
        ]
        out += ["        }", "    }", "}"]
        return out
    if kind == "vector_ternary":
        out += [
            "",
            "    /// Assembler name of the VOP3 encoding, as LLVM prints it.",
            "    pub const fn assembly_name(self) -> &'static str {",
            "        match self {",
        ]
        out += [f"            Self::{form['variant']} => \"{form['name'].lower()}\"," for form in forms]
        out += [
            "        }",
            "    }",
            "",
            "    /// The per-lane three-input operation its MSL lowering uses.",
            "    pub const fn lowering(self) -> VectorTernary {",
            "        match self {",
        ]
        out += [
            f"            Self::{form['variant']} => VectorTernary::{VECTOR_TERNARY_PRIMITIVES[(form['operation'], form['signedness'])]},"
            for form in forms
        ]
        out += [
            "        }",
            "    }",
            "",
            "    /// The operand rule the decoder applies.",
            "    pub const fn operand_rule(self) -> OperandRule {",
            "        match self {",
        ]
        out += [
            f"            Self::{form['variant']} => OperandRule::{OPERAND_RULES[form['operands']]['rust']},"
            for form in forms
        ]
        out += ["        }", "    }", "}"]
        return out
    if kind == "vector":
        suffix = "" if family == "VOP3" else "_e32"
        label = "VOP3" if family == "VOP3" else "32-bit (VOP2)"
        out += [
            "",
            f"    /// Assembler name of the {label} encoding, as LLVM prints it.",
            "    pub const fn assembly_name(self) -> &'static str {",
            "        match self {",
        ]
        out += [f"            Self::{form['variant']} => \"{form['name'].lower()}{suffix}\"," for form in forms]
        out += [
            "        }",
            "    }",
            "",
            "    /// The per-lane operation its MSL lowering uses.",
            "    pub const fn lowering(self) -> VectorLowering {",
            "        match self {",
        ]
        for form in forms:
            key = (form["operation"], form["signedness"])
            if form["operands"] == "vop2_vcc":
                lowering = f"Vcc(VectorVcc::{VCC_VECTOR_PRIMITIVES[key]})"
            else:
                lowering = f"Binary(VectorBinary::{VECTOR_PRIMITIVES[key]})"
            out.append(f"            Self::{form['variant']} => VectorLowering::{lowering},")
        out += [
            "        }",
            "    }",
            "",
            "    /// Whether the operation reads its sources reversed (`D = op(S1, S0)`).",
            "    pub const fn swaps_sources(self) -> bool {",
            "        match self {",
        ]
        out += [
            f"            Self::{form['variant']} => {'true' if SOURCE_ORDER_KEY in form else 'false'},"
            for form in forms
        ]
        out += [
            "        }",
            "    }",
            "",
            "    /// The operand rule the decoder applies to the 32-bit encoding.",
            "    pub const fn operand_rule(self) -> OperandRule {",
            "        match self {",
        ]
        out += [
            f"            Self::{form['variant']} => OperandRule::{OPERAND_RULES[form['operands']]['rust']},"
            for form in forms
        ]
        out += ["        }", "    }", "}"]
        return out
    if kind == "vector_compare":
        out += [
            "",
            "    /// Assembler name of the 32-bit (VOPC) encoding, as LLVM prints it.",
            "    pub const fn assembly_name(self) -> &'static str {",
            "        match self {",
        ]
        out += [f"            Self::{form['variant']} => \"{form['name'].lower()}_e32\"," for form in forms]
        out += [
            "        }",
            "    }",
            "",
            "    /// Whether the operands compare as two's-complement values.",
            "    pub const fn signed(self) -> bool {",
            "        match self {",
        ]
        out += [
            f"            Self::{form['variant']} => {'true' if form['signedness'] == 'signed' else 'false'},"
            for form in forms
        ]
        out += ["        }", "    }"]
    if kind == "scalar_bit_test":
        out += [
            "",
            "    /// Operand width of S0 in bits (`32` or `64`).",
            "    pub const fn width(self) -> u8 {",
            "        match self {",
            *[f"            Self::{form['variant']} => {form['width']}," for form in forms],
            "        }",
            "    }",
            "",
            "    /// Whether SCC becomes set when the selected bit is `1` (`true`) or `0` (`false`).",
            "    pub const fn expected_bit(self) -> bool {",
            "        match self {",
            *[
                f"            Self::{form['variant']} => {'true' if form['operation'] == 'bitcmp1' else 'false'},"
                for form in forms
            ],
            "        }",
            "    }",
            "",
            "    /// The SCC: whether the masked bit of `src0` equals `expected_bit()`.",
            "    pub const fn test_bits(self, src0: u64, bit_index: u32) -> bool {",
            "        let shift = bit_index & (if self.width() == 64 { 63 } else { 31 });",
            "        ((src0 >> shift) & 1 != 0) == self.expected_bit()",
            "    }",
            "}",
        ]
        return out
    if kind in ("compare", "vector_compare"):
        result = "SCC" if kind == "compare" else "per-lane result"
        has_pairs = any(form["width"] == 64 for form in forms)
        out += [
            "",
            "    /// Operand width in bits (`16`, `32`, or `64`).",
            "    pub const fn width(self) -> u8 {",
            "        match self {",
            *[f"            Self::{form['variant']} => {form['width']}," for form in forms],
            "        }",
            "    }",
            "",
            "    /// The relation tested, with S0 on the left.",
            "    pub const fn relation(self) -> CompareRelation {",
            "        match self {",
        ]
        out += [
            f"            Self::{form['variant']} => CompareRelation::{RELATIONS[form[RELATION_KEY]]},"
            for form in forms
        ]
        out += [
            "        }",
            "    }",
            "",
            f"    /// The {result}: whether the relation holds for S0 and S1.",
            "    pub const fn test(self, src0: u32, src1: u32) -> bool {",
        ]
        if has_pairs:
            out += [
                "        self.test_bits(src0 as u64, src1 as u64)",
                "    }",
                "",
                "    /// Test raw operand bits at the width declared by this compare form.",
                "    pub const fn test_bits(self, src0: u64, src1: u64) -> bool {",
            ]
        out += ["        match self {"]
        for form in forms:
            relation = form[RELATION_KEY]
            if form["width"] in (16, 64) and relation not in VECTOR_ONLY_RELATIONS:
                symbol = {"lt": "<", "eq": "==", "le": "<=", "gt": ">", "lg": "!=", "ge": ">="}[relation]
                width = form["width"]
                if width == 64 and form["signedness"] == "unsigned":
                    left, right = "src0", "src1"
                else:
                    cast = f"{'i' if form['signedness'] == 'signed' else 'u'}{width}"
                    left, right = f"(src0 as {cast})", f"(src1 as {cast})"
                expression = f"{left} {symbol} {right}"
            else:
                function = COMPARE_PRIMITIVES[(relation, form["signedness"])]
                args = "src0 as u32, src1 as u32" if has_pairs else "src0, src1"
                expression = f"primitive::{function}({args})"
            out.append(f"            Self::{form['variant']} => {expression},")
        out += ["        }", "    }", "}"]
        return out
    out += [
        "",
        "    /// Whether the operation reads SCC (carry-in, borrow-in or select condition).",
        "    pub const fn reads_scc(self) -> bool {",
        "        match self {",
    ]
    out += [
        f"            Self::{form['variant']} => {'true' if form['carry_in'] == 'scc' else 'false'},"
        for form in forms
    ]
    out += [
        "        }",
        "    }",
        "",
        "    /// Whether the operation writes SCC.",
        "    pub const fn writes_scc(self) -> bool {",
        "        match self {",
    ]
    out += [
        f"            Self::{form['variant']} => {'false' if form['scc'] == 'unchanged' else 'true'},"
        for form in forms
    ]
    out += [
        "        }",
        "    }",
        "",
        "    /// The result and, for forms that write it, the new SCC (`None` leaves SCC",
        "    /// unchanged). `scc_in` is the SCC read by forms that consume it (ignored by",
        "    /// the others).",
        "    pub const fn evaluate(self, src0: u32, src1: u32, scc_in: bool) -> (u32, Option<bool>) {",
        "        match self {",
    ]
    for form in forms:
        _, function, takes_carry = PRIMITIVES[(form["operation"], form["signedness"])]
        if takes_carry:
            argument = "scc_in" if form["carry_in"] == "scc" else "false"
            call = f"primitive::{function}(src0, src1, {argument})"
        elif form["operation"] in SHIFTS:
            mask = (1 << form[SHIFT_KEY]) - 1
            call = f"primitive::{function}(src0, src1 & 0x{mask:x})"
        elif form["operation"] == "lshl_add":
            call = f"primitive::{function}(src0, src1, {form[SHIFT_AMOUNT_KEY]})"
        else:
            call = f"primitive::{function}(src0, src1)"
        if form["scc"] == "unchanged":
            out.append(f"            Self::{form['variant']} => ({call}, None),")
        else:
            out += [
                f"            Self::{form['variant']} => {{",
                f"                let (value, scc) = {call};",
                "                (value, Some(scc))",
                "            }",
            ]
    out += ["        }", "    }", "}"]
    return out

def _display(path):
    try:
        return path.resolve().relative_to(ROOT)
    except ValueError:
        return path

def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("mode", nargs="?", choices=("generate", "validate"))
    parser.add_argument("--check", action="store_true", help="fail if the committed file is stale")
    parser.add_argument("--registry", type=Path, default=REGISTRY)
    parser.add_argument("--snapshot", type=Path, default=SNAPSHOT)
    parser.add_argument("--output", type=Path, default=RUST)
    arguments = parser.parse_args()
    if bool(arguments.mode) == arguments.check:
        parser.error("choose exactly one of generate, validate or --check")
    try:
        registry = load_registry(arguments.registry)
    except RegistryError as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    snapshot = load_snapshot(arguments.snapshot)
    errors = validate(registry, snapshot)
    if errors:
        for error in errors:
            print(f"error: {error}", file=sys.stderr)
        return 1
    count = len(registry["form"])
    if arguments.mode == "validate":
        print(f"registry valid: {count} forms")
        return 0
    text = render(registry, snapshot)
    if arguments.check:
        current = arguments.output.read_text(encoding="utf-8") if arguments.output.exists() else ""
        if current != text:
            print(f"{_display(arguments.output)} is stale; run generate", file=sys.stderr)
            return 1
        print(f"registry valid and generated code current: {count} forms")
        return 0
    arguments.output.write_text(text, encoding="utf-8")
    print(f"wrote {_display(arguments.output)}: {count} forms")
    return 0

if __name__ == "__main__":
    sys.exit(main())
