// SPDX-License-Identifier: GPL-3.0-or-later
//! Original MSL generation for the bounded DXBC reference profile.
//!
//! The source is specialized to an exact word extent and threadgroup width.
//! Callers must first validate concrete inputs with the reference executor.

use std::fmt::Write;

use crate::DxbcError;
use crate::decode::{Instruction, Operand, OperandModifier, Shader, ShaderStage};
use crate::interp::{
    self, LOOP_LIMIT, Layout, MAX_STEPS, channels, declaration, error, integer_operands,
    literal_index, mask,
};

const HEADER: &str = r#"#include <metal_stdlib>
using namespace metal;
inline uint dxbc_ftoi(float v) {
    if (isnan(v)) return 0u;
    if (v >= 2147483648.0f) return 0x7fffffffu;
    if (v <= -2147483648.0f) return 0x80000000u;
    return as_type<uint>(int(v));
}
inline uint dxbc_ftou(float v) {
    if (isnan(v) || v <= 0.0f) return 0u;
    if (v >= 4294967296.0f) return 0xffffffffu;
    return uint(v);
}
inline uint4 dxbc_cb(device const uint* cb, ulong i, uint count, thread bool& valid) {
    if (i >= count) { valid = false; return uint4(0u); }
    return uint4(cb[i * 4], cb[i * 4 + 1], cb[i * 4 + 2], cb[i * 4 + 3]);
}
"#;

fn emit(source: &mut String, text: std::fmt::Arguments<'_>) {
    source.write_fmt(text).expect("String writes cannot fail");
}

fn component(index: usize) -> char {
    ['x', 'y', 'z', 'w'][index]
}

fn words(values: &[u32]) -> String {
    if values.len() == 1 {
        return format!("uint4({}u)", values[0]);
    }
    format!(
        "uint4({}u, {}u, {}u, {}u)",
        values[0], values[1], values[2], values[3]
    )
}

fn read(
    instruction: &Instruction,
    operand: &Operand,
    layout: &Layout,
    integer: bool,
) -> Result<String, DxbcError> {
    let index = literal_index(operand, 0).unwrap_or(0);
    let raw = match operand.kind {
        0 => format!("r[{index}]"),
        1 => format!("v[{index}]"),
        2 => format!("o[{index}]"),
        4 => words(&operand.immediate),
        8 => {
            let index = &operand.indices[1];
            let immediate = index.immediate.unwrap_or(0);
            let vector = match &index.relative {
                Some(relative) => format!(
                    "{immediate}ul + ulong(({}).x)",
                    read(instruction, relative, layout, true)?
                ),
                None => format!("{immediate}ul"),
            };
            format!("dxbc_cb(cb, {vector}, {}u, valid)", layout.cbv)
        }
        32 => "uint4(tid, 0u)".into(),
        33 => "uint4(gid, 0u)".into(),
        34 => "uint4(lid, 0u)".into(),
        36 => "uint4(lid.x, 0u, 0u, 0u)".into(),
        _ => return Err(error(instruction, "resource in numeric MSL operand")),
    };
    let swizzle: String = channels(operand).map(component).into_iter().collect();
    let selected = format!("({raw}).{swizzle}");
    let expression = if integer {
        match operand.modifier {
            OperandModifier::None => selected,
            OperandModifier::Neg => format!("(uint4(0u) - ({selected}))"),
            OperandModifier::Abs => format!("as_type<uint4>(abs(as_type<int4>({selected})))"),
            OperandModifier::AbsNeg => {
                format!("(uint4(0u) - as_type<uint4>(abs(as_type<int4>({selected}))))")
            }
        }
    } else {
        match operand.modifier {
            OperandModifier::None => selected,
            OperandModifier::Neg => format!("(({selected}) ^ uint4(0x80000000u))"),
            OperandModifier::Abs => format!("(({selected}) & uint4(0x7fffffffu))"),
            OperandModifier::AbsNeg => format!("(({selected}) | uint4(0x80000000u))"),
        }
    };
    Ok(expression)
}

fn destination(source: &mut String, instruction: &Instruction, operand: &Operand, value: &str) {
    if operand.kind == 13 {
        return;
    }
    let index = literal_index(operand, 0).unwrap_or(0);
    let file = if operand.kind == 0 { "r" } else { "o" };
    for i in 0..4 {
        if mask(operand) & (1 << i) == 0 {
            continue;
        }
        let c = component(i);
        if instruction.controls & (1 << 13) != 0 {
            emit(
                source,
                format_args!(
                    "    {file}[{index}].{c} = as_type<uint>(saturate(as_type<float>({value}.{c})));\n"
                ),
            );
        } else {
            emit(
                source,
                format_args!("    {file}[{index}].{c} = {value}.{c};\n"),
            );
        }
    }
}

fn scalar(op: u16, x: &str, y: &str, z: &str) -> Option<String> {
    let f = format!("as_type<float>({x})");
    let g = format!("as_type<float>({y})");
    let h = format!("as_type<float>({z})");
    let a = format!("as_type<int>({x})");
    let b = format!("as_type<int>({y})");
    let float_bits = |expression: String| format!("as_type<uint>({expression})");
    let cmp = |expression: String| format!("(({expression}) ? 0xffffffffu : 0u)");
    Some(match op {
        0 => float_bits(format!("{f} + {g}")),
        1 => format!("{x} & {y}"),
        14 => float_bits(format!("{f} / {g}")),
        24 => cmp(format!("{f} == {g}")),
        26 => float_bits(format!("fract({f})")),
        27 => format!("dxbc_ftoi({f})"),
        28 => format!("dxbc_ftou({f})"),
        29 => cmp(format!("{f} >= {g}")),
        30 => format!("{x} + {y}"),
        32 => cmp(format!("{x} == {y}")),
        33 => cmp(format!("{a} >= {b}")),
        34 => cmp(format!("{a} < {b}")),
        35 | 82 => format!("{x} * {y} + {z}"),
        36 => format!("as_type<uint>(max({a}, {b}))"),
        37 => format!("as_type<uint>(min({a}, {b}))"),
        39 => cmp(format!("{x} != {y}")),
        40 => format!("0u - {x}"),
        41 => format!("{x} << ({y} & 31u)"),
        42 => format!("as_type<uint>({a} >> ({y} & 31u))"),
        43 => float_bits(format!("float({a})")),
        49 => cmp(format!("{f} < {g}")),
        50 => float_bits(format!("fma({f}, {g}, {h})")),
        51 => float_bits(format!("fmin({f}, {g})")),
        52 => float_bits(format!("fmax({f}, {g})")),
        54 => x.into(),
        55 => format!("({x} != 0u ? {y} : {z})"),
        56 => float_bits(format!("{f} * {g}")),
        57 => cmp(format!("{f} != {g}")),
        59 => format!("~{x}"),
        60 => format!("{x} | {y}"),
        64 => float_bits(format!("rint({f})")),
        65 => float_bits(format!("floor({f})")),
        66 => float_bits(format!("ceil({f})")),
        67 => float_bits(format!("trunc({f})")),
        68 => float_bits(format!("1.0f / sqrt({f})")),
        75 => float_bits(format!("sqrt({f})")),
        79 => cmp(format!("{x} < {y}")),
        80 => cmp(format!("{x} >= {y}")),
        83 => format!("max({x}, {y})"),
        84 => format!("min({x}, {y})"),
        85 => format!("{x} >> ({y} & 31u)"),
        86 => float_bits(format!("float({x})")),
        87 => format!("{x} ^ {y}"),
        129 => float_bits(format!("1.0f / {f}")),
        _ => return None,
    })
}

fn operand_variable(
    source: &mut String,
    instruction: &Instruction,
    layout: &Layout,
    index: usize,
    name: &str,
    integer: bool,
) -> Result<(), DxbcError> {
    let expression = read(instruction, &instruction.operands[index], layout, integer)?;
    emit(source, format_args!("    uint4 {name} = {expression};\n"));
    Ok(())
}

fn condition(instruction: &Instruction, layout: &Layout) -> Result<String, DxbcError> {
    let expression = read(instruction, &instruction.operands[0], layout, true)?;
    let compare = if instruction.controls & (1 << 18) != 0 {
        "!="
    } else {
        "=="
    };
    Ok(format!("({expression}).x {compare} 0u"))
}

fn shared_bounds(source: &mut String, layout: &Layout, address: &str) {
    emit(
        source,
        format_args!(
            "    if (({address} & 3u) != 0u || {address} / 4u >= {}u) valid = false;\n",
            layout.tgsm
        ),
    );
}

fn lower(
    shader: &Shader,
    layout: &Layout,
    source: &mut String,
    word_count: usize,
) -> Result<(), DxbcError> {
    let declarations = shader
        .instructions
        .iter()
        .take_while(|instruction| declaration(instruction.opcode))
        .count();
    emit(source, format_args!("  steps = {declarations}u;\n"));
    let mut loops = Vec::new();
    for (pc, instruction) in shader.instructions.iter().enumerate() {
        let op = instruction.opcode;
        if declaration(op) {
            continue;
        }
        // Endloop is counted by the loop increment, including when a guest
        // continue transfers there. Else and endif count only the path that
        // reaches their closing brace. A fault never skips a group barrier.
        if op != 22 {
            emit(
                source,
                format_args!("  if (++steps > {MAX_STEPS}u) valid = false;\n"),
            );
        }
        match op {
            31 => {
                let test = condition(instruction, layout)?;
                emit(source, format_args!("  if ({test}) {{\n"));
            }
            18 => source.push_str("  } else {\n"),
            21 => source.push_str("  }\n"),
            48 => {
                loops.push(pc);
                emit(
                    source,
                    format_args!(
                        "  {{ uint loop_{pc} = 0u;\n  for (; loop_{pc} < {LOOP_LIMIT}u && valid && steps <= {MAX_STEPS}u; ++loop_{pc}, ++steps) {{\n"
                    ),
                );
            }
            22 => {
                let start = loops
                    .pop()
                    .ok_or_else(|| error(instruction, "missing loop start"))?;
                emit(
                    source,
                    format_args!(
                        "  }}\n  if (loop_{start} == {LOOP_LIMIT}u || steps > {MAX_STEPS}u) valid = false;\n  }}\n"
                    ),
                );
            }
            2 => source.push_str("  break;\n"),
            3 => {
                let test = condition(instruction, layout)?;
                emit(source, format_args!("  if ({test}) break;\n"));
            }
            7 => source.push_str("  continue;\n"),
            8 => {
                let test = condition(instruction, layout)?;
                emit(source, format_args!("  if ({test}) continue;\n"));
            }
            13 => {
                let test = condition(instruction, layout)?;
                emit(source, format_args!("  if ({test}) discard_fragment();\n"));
            }
            62 => {}
            190 => {
                let flags = if instruction.controls & 0x6000 != 0 {
                    "mem_flags::mem_threadgroup | mem_flags::mem_device"
                } else {
                    "mem_flags::mem_threadgroup"
                };
                emit(source, format_args!("  threadgroup_barrier({flags});\n"));
            }
            _ => {
                // All ordinary instructions have scoped intermediate values.
                // A fault suppresses memory operations but leaves top-level barriers reachable.
                source.push_str("  {\n");
                match op {
                    58 => {}
                    69 | 72 => {
                        operand_variable(source, instruction, layout, 1, "a", false)?;
                        let level = if op == 72 {
                            operand_variable(source, instruction, layout, 4, "lod", false)?;
                            source.push_str(
                                "    if (as_type<float>(lod.x) != 0.0f) valid = false;\n",
                            );
                            ", level(0.0f)"
                        } else {
                            ""
                        };
                        let swizzle: String = channels(&instruction.operands[2])
                            .map(component)
                            .into_iter()
                            .collect();
                        emit(
                            source,
                            format_args!(
                                "    uint4 result = as_type<uint4>(tex.sample(samp, as_type<float4>(a).xy{level})).{swizzle};\n"
                            ),
                        );
                        destination(source, instruction, &instruction.operands[0], "result");
                    }
                    165 => {
                        operand_variable(source, instruction, layout, 1, "a", true)?;
                        source.push_str("    uint4 result(0u);\n");
                        for i in 0..4 {
                            if mask(&instruction.operands[0]) & (1 << i) == 0 {
                                continue;
                            }
                            let c = component(i);
                            let offset = 4 * channels(&instruction.operands[2])[i];
                            emit(
                                source,
                                format_args!(
                                    "    if (a.x > 0xffffffffu - {offset}u) valid = false;\n    uint addr_{c} = a.x + {offset}u;\n"
                                ),
                            );
                            shared_bounds(source, layout, &format!("addr_{c}"));
                            emit(
                                source,
                                format_args!(
                                    "    if (valid) result.{c} = atomic_load_explicit(&tgsm[addr_{c} / 4u], memory_order_relaxed);\n"
                                ),
                            );
                        }
                        destination(source, instruction, &instruction.operands[0], "result");
                    }
                    166 => {
                        operand_variable(source, instruction, layout, 1, "a", true)?;
                        operand_variable(source, instruction, layout, 2, "b", true)?;
                        if instruction.operands[0].kind == 31 {
                            shared_bounds(source, layout, "a.x");
                            source.push_str("    if (valid) atomic_store_explicit(&tgsm[a.x / 4u], b.x, memory_order_relaxed);\n");
                        } else {
                            source.push_str("    if (a.x != tid.x * 4u) valid = false;\n    if (valid) { output[tid.x] = b.x; written = true; }\n");
                        }
                    }
                    167 => {
                        operand_variable(source, instruction, layout, 1, "a", true)?;
                        operand_variable(source, instruction, layout, 2, "b", true)?;
                        if (0..4).any(|i| {
                            mask(&instruction.operands[0]) & (1 << i) != 0
                                && channels(&instruction.operands[3])[i] != 0
                        }) {
                            return Err(error(
                                instruction,
                                "structured resource has a one-word record",
                            ));
                        }
                        if instruction.operands[3].kind == 30 {
                            source.push_str("    if (a.x != tid.x || b.x != 0u) valid = false;\n    uint4 result(valid ? output[tid.x] : 0u);\n");
                        } else {
                            emit(
                                source,
                                format_args!(
                                    "    if (a.x >= {word_count}u || b.x != 0u) valid = false;\n"
                                ),
                            );
                            source.push_str("    uint4 result(valid ? input[a.x] : 0u);\n");
                        }
                        destination(source, instruction, &instruction.operands[0], "result");
                    }
                    168 => {
                        operand_variable(source, instruction, layout, 1, "a", true)?;
                        operand_variable(source, instruction, layout, 2, "b", true)?;
                        operand_variable(source, instruction, layout, 3, "c", true)?;
                        source.push_str("    if (a.x != tid.x || b.x != 0u) valid = false;\n    if (valid) { output[tid.x] = c.x; written = true; }\n");
                    }
                    169..=177 => {
                        operand_variable(source, instruction, layout, 1, "a", true)?;
                        operand_variable(source, instruction, layout, 2, "b", true)?;
                        shared_bounds(source, layout, "a.x");
                        let atomic = match op {
                            169 => "and",
                            170 => "or",
                            171 => "xor",
                            173 => "add",
                            174 | 176 => "max",
                            175 | 177 => "min",
                            172 => "",
                            _ => unreachable!(),
                        };
                        if op == 172 {
                            operand_variable(source, instruction, layout, 3, "c", true)?;
                            // Weak compare exchange may fail spuriously; the bounded retry
                            // preserves atomic_cmp_store while treating contention as a fault.
                            source.push_str("    if (valid) {\n      uint expected = b.x;\n      uint attempts = 0u;\n      while (!atomic_compare_exchange_weak_explicit(&tgsm[a.x / 4u], &expected, c.x, memory_order_relaxed, memory_order_relaxed) && expected == b.x) {\n        if (++attempts == 256u) { valid = false; break; }\n      }\n    }\n");
                        } else if matches!(op, 174 | 175) {
                            emit(
                                source,
                                format_args!(
                                    "    if (valid) atomic_fetch_{atomic}_explicit((threadgroup atomic_int*)&tgsm[a.x / 4u], as_type<int>(b.x), memory_order_relaxed);\n"
                                ),
                            );
                        } else {
                            emit(
                                source,
                                format_args!(
                                    "    if (valid) atomic_fetch_{atomic}_explicit(&tgsm[a.x / 4u], b.x, memory_order_relaxed);\n"
                                ),
                            );
                        }
                    }
                    38 | 77 | 81 => {
                        operand_variable(source, instruction, layout, 2, "a", op != 77)?;
                        if op == 77 {
                            source.push_str("    uint4 high = as_type<uint4>(sin(as_type<float4>(a)));\n    uint4 low = as_type<uint4>(cos(as_type<float4>(a)));\n");
                        } else {
                            operand_variable(source, instruction, layout, 3, "b", true)?;
                            if op == 38 {
                                source.push_str("    ulong4 p = as_type<ulong4>(long4(as_type<int4>(a)) * long4(as_type<int4>(b)));\n");
                            } else {
                                source.push_str("    ulong4 p = ulong4(a) * ulong4(b);\n");
                            }
                            source.push_str(
                                "    uint4 high = uint4(p >> 32ul);\n    uint4 low = uint4(p);\n",
                            );
                        }
                        destination(source, instruction, &instruction.operands[0], "high");
                        destination(source, instruction, &instruction.operands[1], "low");
                    }
                    _ => {
                        // Evaluate all inputs before writes to preserve register aliasing.
                        for (i, name) in ["a", "b", "c"]
                            .into_iter()
                            .enumerate()
                            .take(instruction.operands.len() - 1)
                        {
                            operand_variable(
                                source,
                                instruction,
                                layout,
                                i + 1,
                                name,
                                integer_operands(op),
                            )?;
                        }
                        if matches!(op, 15..=17) {
                            let suffix = match op {
                                15 => ".xy",
                                16 => ".xyz",
                                _ => "",
                            };
                            emit(
                                source,
                                format_args!(
                                    "    uint4 result(as_type<uint>(dot(as_type<float4>(a){suffix}, as_type<float4>(b){suffix})));\n"
                                ),
                            );
                        } else {
                            let mut expressions = Vec::new();
                            for i in 0..4 {
                                let comp = component(i);
                                let expression = scalar(
                                    op,
                                    &format!("a.{comp}"),
                                    &format!("b.{comp}"),
                                    &format!("c.{comp}"),
                                )
                                .ok_or_else(|| error(instruction, "unsupported MSL opcode"))?;
                                expressions.push(expression);
                            }
                            emit(
                                source,
                                format_args!("    uint4 result({});\n", expressions.join(", ")),
                            );
                        }
                        destination(source, instruction, &instruction.operands[0], "result");
                    }
                }
                source.push_str("  }\n");
            }
        }
    }
    Ok(())
}

fn registers(source: &mut String, layout: &Layout) {
    emit(
        source,
        format_args!(
            "  uint4 r[{}] = {{}};\n  uint4 o[2] = {{}};\n  uint steps = 0u;\n  bool valid = true;\n",
            layout.temps.max(1)
        ),
    );
}

/// Translate a validated compute program for a complete one-dimensional dispatch.
/// The caller binds the same immutable input words at index zero and the
/// lane-owned output at index one, using the declared threadgroup width.
pub fn compute_msl(shader: &Shader, word_count: usize) -> Result<String, DxbcError> {
    if shader.stage != ShaderStage::Compute {
        return Err(DxbcError::new(0, "expected compute shader"));
    }
    let layout = interp::validate(shader)?;
    interp::validate_dispatch(&layout, word_count)?;
    compute_source(shader, &layout, word_count, word_count, false)
}

/// Translate the bound compute profile to an exact one-dimensional dispatch.
/// Bind distinct b0, t0 and initialized u0 buffers at Metal indices 0, 1
/// and 2. The host must supply buffers of the validated extents and first
/// execute the same snapshots through execute_compute_bound.
pub fn compute_msl_bound(
    shader: &Shader,
    constant_words: usize,
    structured_words: usize,
    uav_words: usize,
    groups: [u32; 3],
) -> Result<String, DxbcError> {
    if shader.stage != ShaderStage::Compute {
        return Err(DxbcError::new(0, "expected compute shader"));
    }
    let layout = interp::validate_with_profile(shader, true)?;
    let lanes = interp::validate_bound_dispatch(
        &layout,
        constant_words,
        structured_words,
        uav_words,
        groups,
    )?;
    compute_source(shader, &layout, lanes, structured_words, true)
}

fn compute_source(
    shader: &Shader,
    layout: &Layout,
    lane_count: usize,
    structured_words: usize,
    bound: bool,
) -> Result<String, DxbcError> {
    let mut source = HEADER.to_string();
    let parameters = if bound {
        "device const uint* cb [[buffer(0)]], device const uint* input [[buffer(1)]], device uint* output [[buffer(2)]]"
    } else {
        "device const uint* input [[buffer(0)]], device uint* output [[buffer(1)]]"
    };
    emit(
        &mut source,
        format_args!(
            "kernel void dxbc_compute({parameters}, uint3 tid [[thread_position_in_grid]], uint3 gid [[threadgroup_position_in_grid]], uint3 lid [[thread_position_in_threadgroup]], uint3 grid [[threads_per_grid]], uint3 group_size [[threads_per_threadgroup]]) {{\n"
        ),
    );
    // Mismatched geometry is rejected uniformly before any access or barrier.
    emit(
        &mut source,
        format_args!(
            "  if (any(grid != uint3({lane_count}u, 1u, 1u)) || any(group_size != uint3({}u, 1u, 1u))) return;\n",
            layout.group
        ),
    );
    if !bound {
        source.push_str("  device const uint* cb = input;\n");
    }
    source.push_str("  bool written = false;\n");
    registers(&mut source, layout);
    if layout.tgsm != 0 {
        emit(
            &mut source,
            format_args!(
                "  threadgroup atomic_uint tgsm[{}];\n  for (uint i = lid.x; i < {}u; i += {}u) atomic_store_explicit(&tgsm[i], 0u, memory_order_relaxed);\n  threadgroup_barrier(mem_flags::mem_threadgroup);\n",
                layout.tgsm, layout.tgsm, layout.group
            ),
        );
    }
    lower(shader, layout, &mut source, structured_words)?;
    source.push_str("  if (!valid || !written) output[tid.x] = 0xffffffffu;\n}\n");
    if source.len() > 64 * 1024 {
        return Err(DxbcError::new(
            0,
            "generated MSL exceeds the native source limit",
        ));
    }
    Ok(source)
}

/// Translate the fixed one-triangle vertex/fragment stage contract.
/// Vertex buffer zero stores positions; buffer one stores the auxiliary
/// three-vector input and constant aperture. Fragment texture/sampler zero
/// are point/clamp RGBA8. The caller validates concrete inputs on the CPU.
pub fn graphics_msl(vertex: &Shader, pixel: &Shader) -> Result<String, DxbcError> {
    graphics_msl_profile(vertex, pixel, false)
}

/// Translate a bounded triangle-list pipeline with separate vertex positions
/// at buffer 0, attributes at buffer 1, and vertex CBV at buffer 2. The
/// fragment texture/sampler bindings remain texture(0) and sampler(0).
/// The caller supplies and validates attachments, state, and shader inputs.
pub fn graphics_msl_bound(vertex: &Shader, pixel: &Shader) -> Result<String, DxbcError> {
    graphics_msl_profile(vertex, pixel, true)
}

fn graphics_msl_profile(vertex: &Shader, pixel: &Shader, bound: bool) -> Result<String, DxbcError> {
    if vertex.stage != ShaderStage::Vertex || pixel.stage != ShaderStage::Pixel {
        return Err(DxbcError::new(0, "expected vertex and pixel stages"));
    }
    let vs = interp::validate(vertex)?;
    let ps = interp::validate(pixel)?;
    if !bound && vs.cbv > 3 {
        return Err(DxbcError::new(
            0,
            "legacy vertex constant aperture holds three vectors",
        ));
    }
    let mut source = HEADER.to_string();
    let interpolation = if ps.perspective {
        "center_perspective"
    } else {
        "center_no_perspective"
    };
    emit(
        &mut source,
        format_args!(
            "struct DxbcVertex {{ float4 position [[position]]; float4 varying [[{interpolation}]]; }};\n"
        ),
    );
    source.push_str("vertex DxbcVertex dxbc_vertex(uint id [[vertex_id]], uint instance [[instance_id]], device const float4* positions [[buffer(0)]], device const float4* auxiliary [[buffer(1)]]");
    if bound {
        source.push_str(", device const uint* cb [[buffer(2)]]");
    }
    source.push_str(
        ") {\n  uint4 v[3] = { as_type<uint4>(positions[id]), as_type<uint4>(auxiliary[id]), uint4(instance, 0u, 0u, 0u) };\n",
    );
    if !bound {
        source.push_str("  device const uint* cb = (device const uint*)auxiliary;\n");
    }
    registers(&mut source, &vs);
    lower(vertex, &vs, &mut source, 0)?;
    source.push_str("  if (!valid) return DxbcVertex{float4(0.0f), float4(0.0f)};\n  return DxbcVertex{as_type<float4>(o[0]), as_type<float4>(o[1])};\n}\n");
    source.push_str("fragment float4 dxbc_fragment(DxbcVertex in [[stage_in]]");
    if ps.texture {
        source.push_str(", texture2d<float> tex [[texture(0)]]");
    }
    if ps.sampler {
        source.push_str(", sampler samp [[sampler(0)]]");
    }
    source.push_str(") {\n  uint4 v[1] = { as_type<uint4>(in.varying) };\n");
    registers(&mut source, &ps);
    lower(pixel, &ps, &mut source, 0)?;
    source.push_str("  if (!valid) discard_fragment();\n  return as_type<float4>(o[0]);\n}\n");
    if source.len() > 64 * 1024 {
        return Err(DxbcError::new(
            0,
            "generated MSL exceeds the native source limit",
        ));
    }
    Ok(source)
}
