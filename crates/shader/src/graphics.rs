// SPDX-License-Identifier: GPL-3.0-or-later

use std::fmt::Write;

#[path = "graphics_parts/direct.rs"]
pub mod direct;

use xenora_decoder::{
    DecodedInstruction, ExportTarget, Instruction, InterpolationPhase, PackedSelect,
    VectorF16TernaryVop3Op, VectorF16Vop3Op, VectorPackedOp, VectorSource, VectorUnaryOp,
};

use super::{
    Architecture, Binary, CompileError, CompiledShader, Value, VectorBinary, VectorLowering,
    VectorUnary, cached_translation, decode_fixture, push_translation_cache_env, unary_expression,
    vector_expression,
};

include!("graphics_parts/decode.rs");
include!("graphics_parts/varying.rs");
include!("graphics_parts/lift.rs");
include!("graphics_parts/emit.rs");
include!("graphics_parts/tests.rs");
