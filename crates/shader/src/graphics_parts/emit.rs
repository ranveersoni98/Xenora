fn emit_values(stage: &StageIr, ir: &mut String, msl: &mut String) {
    if stage
        .values
        .iter()
        .any(|(_, op)| matches!(op, Op::Binary(..)))
    {
        msl.push_str("    #pragma clang fp contract(off)\n    #pragma clang fp reassociate(off)\n");
    }

    // Proven-finite binary32 operands let a legacy multiply drop its
    // zero test(s); see `graphics_finite_f32_values`. Unproven operands
    // keep the dual test byte for byte.
    let finite_facts = graphics_finite_f32_values(&stage.values);

    for (index, &(offset, op)) in stage.values.iter().enumerate() {
        let value = Value(index);
        // V77-D loop control ops emit statements, not value definitions.
        match op {
            Op::LoopPhi { init } => {
                if let Some(offset) = offset {
                    let _ = write!(ir, "{offset:04x}: ");
                }
                let _ = writeln!(ir, "{value} = loop.phi init {init}");
                let _ = writeln!(msl, "    float {value} = {init};");
                continue;
            }
            Op::LoopBegin => {
                if let Some(offset) = offset {
                    let _ = write!(ir, "{offset:04x}: ");
                }
                let _ = writeln!(ir, "{value} = loop.begin");
                let _ = writeln!(msl, "    do {{");
                continue;
            }
            Op::LoopUpdate { target, source } => {
                if let Some(offset) = offset {
                    let _ = write!(ir, "{offset:04x}: ");
                }
                let _ = writeln!(ir, "{value} = loop.update {target} <- {source}");
                let _ = writeln!(msl, "    {target} = {source};");
                continue;
            }
            Op::LoopBackedge { predicate, continue_when_nonzero } => {
                if let Some(offset) = offset {
                    let _ = write!(ir, "{offset:04x}: ");
                }
                let _ = writeln!(ir, "{value} = loop.backedge pred {predicate} continue_when_nonzero={continue_when_nonzero}");
                if continue_when_nonzero {
                    let _ = writeln!(msl, "    if (!({predicate} != 0.0f)) break;");
                } else {
                    let _ = writeln!(msl, "    if ({predicate} != 0.0f) break;");
                }
                let _ = writeln!(msl, "    }} while (false);");
                continue;
            }
            _ => {}
        }
        let (operation, expression) = match op {
            Op::VertexInput(input, component) => {
                let buffer = match input {
                    Float4Input::Position => "positions",
                    Float4Input::Color => "colors",
                };
                (
                    format!("load.vertex.f32 {buffer}[{component}]"),
                    format!("{buffer}[vertex_id][{component}]"),
                )
            }
            Op::VertexAttribute {
                buffer,
                stride,
                offset,
                format,
                component,
                step_rate,
            } => {
                let index = match step_rate {
                    InputRate::PerVertex => "vertex_id",
                    InputRate::PerInstance => "instance_id",
                };
                let stride_words = stride / 4;
                let word = offset / 4 + if format.is_packed_rgba8() { 0 } else { u32::from(component) };
                let load = format!(
                    "vertex_buffer{buffer}[{index} * {stride_words}u + {word}u]"
                );
                (
                    format!("load.vertex.{format:?} {load}"),
                    format.packed_rgba8_component_msl(&load, component).unwrap_or_else(|| format!("as_type<float>({load})")),
                )
            }
            Op::UniformConstant { slot, word } => (
                format!("load.uniform scalar_buffer{slot}[{word}]"),
                format!("as_type<float>(scalar_buffer{slot}[{word}])"),
            ),
            Op::ScalarAlu(op,left,right)=>{
                let a=format!("as_type<uint>({left})");let b=format!("as_type<uint>({right})");
                let raw=match op{
                    xenora_decoder::ScalarAluOp::LshlB32=>format!("({a} << ({b} & 31u))"),
                    xenora_decoder::ScalarAluOp::LshrB32=>format!("({a} >> ({b} & 31u))"),
                    xenora_decoder::ScalarAluOp::AshrI32=>format!("as_type<uint>(as_type<int>({a}) >> ({b} & 31u))"),
                    xenora_decoder::ScalarAluOp::AddU32=>format!("({a} + {b})"),
                    xenora_decoder::ScalarAluOp::AddI32=>format!("({a} + {b})"),
                    xenora_decoder::ScalarAluOp::SubU32=>format!("({a} - {b})"),
                    xenora_decoder::ScalarAluOp::SubI32=>format!("({a} - {b})"),
                    xenora_decoder::ScalarAluOp::AndB32=>format!("({a} & {b})"),
                    xenora_decoder::ScalarAluOp::OrB32=>format!("({a} | {b})"),
                    xenora_decoder::ScalarAluOp::XorB32=>format!("({a} ^ {b})"),
                    xenora_decoder::ScalarAluOp::Andn2B32=>format!("({a} & ~{b})"),
                    xenora_decoder::ScalarAluOp::MulI32=>format!("({a} * {b})"),
                    xenora_decoder::ScalarAluOp::MinU32=>format!("min({a}, {b})"),
                    xenora_decoder::ScalarAluOp::MaxU32=>format!("max({a}, {b})"),
                    xenora_decoder::ScalarAluOp::MinI32=>format!("as_type<uint>(min(as_type<int>({a}), as_type<int>({b})))"),
                    xenora_decoder::ScalarAluOp::MaxI32=>format!("as_type<uint>(max(as_type<int>({a}), as_type<int>({b})))"),
                    xenora_decoder::ScalarAluOp::Lshl1AddU32=>format!("(({a} << 1u) + {b})"),
                    xenora_decoder::ScalarAluOp::Lshl2AddU32=>format!("(({a} << 2u) + {b})"),
                    xenora_decoder::ScalarAluOp::Lshl3AddU32=>format!("(({a} << 3u) + {b})"),
                    xenora_decoder::ScalarAluOp::Lshl4AddU32=>format!("(({a} << 4u) + {b})"),
                    // SOP2 forms needing no SCC carry-in (isa::primitive).
                    // AddcU32/SubbU32/CselectB32 need SCC-in, which
                    // Op::ScalarAlu does not carry, so they stay unreachable.
                    xenora_decoder::ScalarAluOp::Orn2B32=>format!("({a} | ~{b})"),
                    xenora_decoder::ScalarAluOp::NandB32=>format!("~({a} & {b})"),
                    xenora_decoder::ScalarAluOp::NorB32=>format!("~({a} | {b})"),
                    xenora_decoder::ScalarAluOp::XnorB32=>format!("~({a} ^ {b})"),
                    xenora_decoder::ScalarAluOp::BfmB32=>format!("(((1u << ({a} & 31u)) - 1u) << ({b} & 31u))"),
                    xenora_decoder::ScalarAluOp::BfeU32=>{
                        let w=format!("((({b} >> 16u) & 127u))");
                        format!("({w} >= 32u ? ({a} >> ({b} & 31u)) : (({a} >> ({b} & 31u)) & ((1u << {w}) - 1u)))")
                    },
                    xenora_decoder::ScalarAluOp::BfeI32=>{
                        let w=format!("((({b} >> 16u) & 127u))");
                        let shifted=format!("as_type<uint>(as_type<int>({a}) >> ({b} & 31u))");
                        format!("({w} >= 32u ? {shifted} : ((({shifted} & ((1u << {w}) - 1u)) ^ (1u << (({w} + 31u) & 31u))) - (1u << (({w} + 31u) & 31u))))")
                    },
                    xenora_decoder::ScalarAluOp::AbsdiffI32=>format!("((as_type<int>({a} - {b}) >= 0) ? ({a} - {b}) : (0u - ({a} - {b})))"),
                    xenora_decoder::ScalarAluOp::MulHiU32=>format!("mulhi({a}, {b})"),
                    xenora_decoder::ScalarAluOp::MulHiI32=>format!("as_type<uint>(mulhi(as_type<int>({a}), as_type<int>({b})))"),
                    _=>unreachable!("V65 scalar op was not admitted; AddcU32/SubbU32/CselectB32 need SCC-in not carried by Op::ScalarAlu"),
                };
                (format!("scalar.{op:?} {left}, {right}"),format!("as_type<float>({raw})"))
            }
            Op::DynamicCbvWord{slot,byte_offset,displacement}=>{
                let addr=format!("(ulong(as_type<uint>({byte_offset}))+{displacement}ul)");
                (format!("s_buffer_load.dynamic slot={slot} offset={byte_offset}+{displacement}"),
                 format!("as_type<float>((({addr}&3ul)==0ul && {addr}<=65532ul) ? scalar_buffer{slot}[uint({addr}>>2)] : 0u)"))
            }
            Op::IndexedCbvLoad{slot,index,component}=>(
                format!("buffer_load_dwordx4.cbv scalar_buffer{slot}[{index}][{component}]"),
                format!("as_type<float>(as_type<uint>({index}) < 4096u ? scalar_buffer{slot}[as_type<uint>({index}) * 4u + {component}u] : 0u)"),
            ),
            Op::BufferLoad { slot, word } => (
                format!("s_buffer_load scalar_buffer{slot}[{word}]"),
                format!("as_type<float>(scalar_buffer{slot}[{word}])"),
            ),
            Op::Constant(bits) => (
                format!("const.f32 0x{bits:08x}"),
                format!("as_type<float>(0x{bits:08x}u)"),
            ),
            Op::ExportHalf(source, high) => {
                let shift = if high {16} else {0};
                (format!("unpack.export.f16 {source}, {shift}"),
                 format!("float(as_type<half>(ushort((as_type<uint>({source}) >> {shift}u) & 0xffffu)))"))
            }
            Op::Unary(operator, source) => (
                format!("unary.{operator:?} {source}"),
                format!(
                    "as_type<float>({})",
                    unary_expression(operator, &format!("as_type<uint>({source})"))
                ),
            ),
            Op::F16Min3(first, second, third) => (
                format!("min3.f16 {first}, {second}, {third}"),
                format!(
                    "as_type<float>(xenora_f16_min(xenora_f16_min(as_type<uint>({first}), as_type<uint>({second})), as_type<uint>({third})))"
                ),
            ),
            Op::F16Med3(first, second, third) => (
                format!("med3.f16 {first}, {second}, {third}"),
                format!(
                    "as_type<float>(xenora_f16_med3(as_type<uint>({first}), as_type<uint>({second}), as_type<uint>({third})))"
                ),
            ),
            Op::F16Max3(first, second, third) => (
                format!("max3.f16 {first}, {second}, {third}"),
                format!(
                    "as_type<float>(xenora_f16_max(xenora_f16_max(as_type<uint>({first}), as_type<uint>({second})), as_type<uint>({third})))"
                ),
            ),
            Op::F32Triple(a,b,c,mode,abs,neg)=>{
                let modifier=|value:Value,i:u8|{
                    let mut raw=format!("as_type<uint>({value})");
                    if abs&(1<<i)!=0{raw=format!("({raw} & 0x7fffffffu)");}
                    if neg&(1<<i)!=0{raw=format!("({raw} ^ 0x80000000u)");}
                    format!("as_type<float>({raw})")
                };
                let (a,b,c)=(modifier(a,0),modifier(b,1),modifier(c,2));
                let expr=match mode{0=>format!("fmin(fmin({a},{b}),{c})"),1=>format!("fmax(fmax({a},{b}),{c})"),_=>format!("fmax(fmin({a},{b}),fmin(fmax({a},{b}),{c}))")};
                (format!("triple.f32 mode={mode}"),expr)
            }
            Op::F32Reciprocal(a)=>(format!("rcp.f32 {a}"),format!("(1.0f / {a})")),
            Op::F32Sqrt(a)=>(format!("sqrt.f32 {a}"),format!("sqrt({a})")),
            Op::F32Cos(a)=>(format!("cos.f32 {a}"),format!("cos({a})")),
            Op::F32Sin(a)=>(format!("sin.f32 {a}"),format!("sin({a})")),
            Op::F32Exp2(a)=>(format!("exp2.f32 {a}"),format!("exp2({a})")),
            Op::F32Log2(a)=>(format!("log2.f32 {a}"),format!("log2({a})")),
            Op::F32ClampUnit(a)=>(format!("clamp.unit.f32 {a}"),format!("(isnan({a}) ? 0.0f : clamp({a}, 0.0f, 1.0f))")),
            Op::F32Predicate(op,a,b)=>{
                use xenora_decoder::VectorCompareOp::*;
                let test=match op{
                    CmpLtF32=>format!("({a} < {b})"),
                    CmpGtF32=>format!("({a} > {b})"),
                    CmpLgF32|CmpNeqF32=>format!("(({a} < {b}) || ({a} > {b}))"),
                    CmpEqF32=>format!("({a} == {b})"),
                    CmpLeF32=>format!("({a} <= {b})"),
                    CmpGeF32=>format!("({a} >= {b})"),
                    CmpNgeF32=>format!("!({a} >= {b})"),
                    CmpNleF32=>format!("!({a} <= {b})"),
                    CmpNltF32=>format!("!({a} < {b})"),
                    CmpNgtF32=>format!("!({a} > {b})"),
                    CmpNlgF32=>format!("!(({a} < {b}) || ({a} > {b}))"),
                    CmpOF32=>format!("({a} == {a} && {b} == {b})"),
                    CmpUF32=>format!("!({a} == {a} && {b} == {b})"),
                    CmpFF32=>format!("false"),
                    _=>unreachable!("unsupported lane predicate"),
                };
                (format!("compare.{op:?} {a}, {b}"),format!("({test} ? 1.0f : 0.0f)"))
            }
            Op::LaneSelect(p,a,b)=>(format!("select {p}, {a}, {b}"),format!("(({p} != 0.0f) ? {b} : {a})")),
            Op::LoopPhi { .. } | Op::LoopBegin | Op::LoopUpdate { .. } | Op::LoopBackedge { .. } => unreachable!("loop control ops emitted above"),
            Op::IntEquality(a,b)=>(
                format!("cmpx.eq.u32 {a}, {b}"),
                format!("((as_type<uint>({a}) == as_type<uint>({b})) ? 1.0f : 0.0f)"),
            ),
            Op::F32SourceModifier(value,abs,neg)=>{
                let mut bits=format!("as_type<uint>({value})");
                if abs{bits=format!("({bits} & 0x7fffffffu)");}
                if neg{bits=format!("({bits} ^ 0x80000000u)");}
                (format!("fp32.source.mod {value} abs={abs} neg={neg}"),format!("as_type<float>({bits})"))
            }
            Op::F32Fma(a,b,c,abs,neg)=>{
                let modifier=|value:Value,i:u8|{
                    let mut raw=format!("as_type<uint>({value})");
                    if abs&(1<<i)!=0{raw=format!("({raw} & 0x7fffffffu)");}
                    if neg&(1<<i)!=0{raw=format!("({raw} ^ 0x80000000u)");}
                    format!("as_type<float>({raw})")
                };
                (format!("fma.f32 {a}, {b}, {c}"),format!("fma({}, {}, {})",modifier(a,0),modifier(b,1),modifier(c,2)))
            }
            Op::F16Fma(first, second, third) => (
                format!("fmac.f16 {first}, {second}, {third}"),
                format!(
                    "as_type<float>(xenora_f16_fma(as_type<uint>({first}), as_type<uint>({second}), as_type<uint>({third})))"
                ),
            ),
            Op::IntegerTernary(operator, a, b, c) => (
                format!("ternary.{operator:?} {a}, {b}, {c}"),
                format!("as_type<float>({})",super::native_wave64::ternary(operator,
                    &format!("(as_type<uint>({a}))"),&format!("(as_type<uint>({b}))"),&format!("(as_type<uint>({c}))"))
                    .expect("integer VOP3 decoder has a complete integer lowering")),
            ),
            Op::IntegerBinary(operator, left, right) => (
                format!("binary.{operator:?} {left}, {right}"),
                format!(
                    "as_type<float>({})",
                    graphics_vector_expression_with_finite_facts(
                        operator,
                        left,
                        right,
                        &|value| finite_facts.get(value.0).copied().unwrap_or(false),
                    )
                ),
            ),
            Op::PackedInteger {
                op,
                first,
                second,
                third,
                select,
            } => {
                let bits = |value: Value| format!("as_type<uint>({value})");
                let expression = match third {
                    Some(third) => super::packed_mad_expression(
                        op.lowering(),
                        &bits(first),
                        &bits(second),
                        &bits(third),
                        select,
                    ),
                    None => {
                        super::packed_expression(op.lowering(), &bits(first), &bits(second), select)
                    }
                };
                let operation = match third {
                    Some(third) => format!("packed.{op:?} {first}, {second}, {third}"),
                    None => format!("packed.{op:?} {first}, {second}"),
                };
                (operation, format!("as_type<float>({expression})"))
            }
            Op::PackedDot(op, first, second, third) => (
                format!("dot.{op:?} {first}, {second}, {third}"),
                format!(
                    "as_type<float>(xenora_{}(as_type<uint>({first}), as_type<uint>({second}), as_type<uint>({third})))",
                    super::dot_helper_name(op.lowering())
                ),
            ),
            Op::PackedF16 {
                op,
                first,
                second,
                third,
                low_neg,
                high_neg,
                select,
            } => {
                let name = match op {
                    VectorPackedOp::AddF16 => "add",
                    VectorPackedOp::MulF16 => "mul",
                    VectorPackedOp::MinF16 => "min",
                    VectorPackedOp::MaxF16 => "max",
                    VectorPackedOp::FmaF16 => "fma",
                    _ => unreachable!("graphics lift accepts only the binary16 packed forms"),
                };
                let mnemonic = format!("packed.{name}.f16");
                let expression = match third {
                    Some(third) => format!(
                        "as_type<float>(xenora_pk_f16_fma(as_type<uint>({first}), as_type<uint>({second}), as_type<uint>({third}), {}u, {}u, {}u, {}u, {}u))",
                        low_neg,
                        high_neg,
                        select.low,
                        select.high,
                        if select.clamp { 1 } else { 0 }
                    ),
                    None => format!(
                        "as_type<float>(xenora_pk_f16_{name}(as_type<uint>({first}), as_type<uint>({second}), {}u, {}u, {}u, {}u, {}u))",
                        low_neg,
                        high_neg,
                        select.low,
                        select.high,
                        if select.clamp { 1 } else { 0 }
                    ),
                };
                let operation = match third {
                    Some(third) => format!("{mnemonic} {first}, {second}, {third}"),
                    None => format!("{mnemonic} {first}, {second}"),
                };
                (operation, expression)
            }
            Op::Binary(operator, left, right) => {
                let (mnemonic, symbol) = operator.operator();
                if let Binary::Vector(operation) = operator
                    && (operation.is_f16() || operation.is_pack_f16())
                {
                    (
                        format!("{mnemonic} {left}, {right}"),
                        format!(
                            "as_type<float>({})",
                            vector_expression(
                                operation,
                                &format!("as_type<uint>({left})"),
                                &format!("as_type<uint>({right})")
                            )
                        ),
                    )
                } else {
                    (
                        format!("{mnemonic} {left}, {right}"),
                        format!("{left} {symbol} {right}"),
                    )
                }
            }
            Op::Interpolate(attribute, component) => (
                format!("interpolate.center_perspective.f32 attr{attribute}[{component}]"),
                format!("input.parameter{attribute}[{component}]"),
            ),
            // Split flat copy (see the link-stage rewrite in decode.rs):
            // reads the `<attribute>_flat` field the vertex stage writes
            // with the perspective field's values.
            Op::InterpolateFlat(attribute, component) => (
                format!("interpolate.flat.f32 attr{attribute}[{component}]"),
                format!("input.parameter{attribute}_flat[{component}]"),
            ),
            Op::Barycentric(component) => (
                format!("barycentric.f32 {component}"),
                format!("barycentric[{component}]"),
            ),
            Op::Sample2d {
                u,
                v,
                lod,
                texture_index,
                sampler_index,
            } => {
                let operands = format!("tex{texture_index}, samp{sampler_index}, ({u}, {v})");
                let (description, level) = match lod {
                    // PHOENIX_V46_EXPLICIT_LOD: the guest LOD is clamped to
                    // the uploaded texture's mip range. The V46 upload is a
                    // single SRV-selected level, so this yields level 0 —
                    // exact for a single-level guest view (the splash/UI
                    // shape), and the same single-mip approximation implicit
                    // sampling already makes on this path. The unclamped
                    // LOD value remains named in the IR description.
                    Some(value) => (
                        format!("sample_l.2d.f32 {operands}, {value}"),
                        format!(
                            "(isnan({value}) ? 0.0f : clamp({value}, 0.0f, float(tex{texture_index}.get_num_mip_levels() - 1u)))"
                        ),
                    ),
                    None => (format!("sample_lz.2d.f32 {operands}"), String::from("0.0f")),
                };
                (
                    description,
                    format!(
                        "tex{texture_index}.sample(samp{sampler_index}, float2({u}, {v}), level({level}))"
                    ),
                )
            }
            Op::Sample2dImplicit{u,v,texture_index,sampler_index} => (
                format!("sample.2d.f32 tex{texture_index}, samp{sampler_index}, ({u}, {v})"),
                format!("tex{texture_index}.sample(samp{sampler_index}, float2({u}, {v}))"),
            ),
            Op::Sample2dArray{u,v,array,texture_index,sampler_index} => (
                format!("sample.2darray.f32 tex{texture_index}, samp{sampler_index}, ({u}, {v}, {array})"),
                format!("tex{texture_index}.sample(samp{sampler_index}, float3({u}, {v}, float({array})))"),
            ),
            Op::TexelLoad{u,v,slice,texture_index} => (
                format!("image_load.2d tex{texture_index}, ({u}, {v})"),
                match slice {
                    None => format!("((as_type<uint>({u}) < tex{texture_index}.get_width() && as_type<uint>({v}) < tex{texture_index}.get_height()) ? tex{texture_index}.read(uint2(as_type<uint>({u}), as_type<uint>({v}))) : float4(0.0f))"),
                    // DIM5 array load: the texture is declared
                    // texture2d_array (see phoenix_v374_sample_parameters),
                    // whose slice bound is get_array_size(), not get_depth().
                    Some(z) => format!("((as_type<uint>({u}) < tex{texture_index}.get_width() && as_type<uint>({v}) < tex{texture_index}.get_height() && as_type<uint>({z}) < tex{texture_index}.get_array_size()) ? tex{texture_index}.read(uint2(as_type<uint>({u}), as_type<uint>({v})), as_type<uint>({z})) : float4(0.0f))"),
                },
            ),
            Op::TexelLoadFail{u,v,slice,texture_index} => (
                format!("image_load.tfe tex{texture_index}, ({u}, {v}, {slice})"),
                format!("((as_type<uint>({u}) >= tex{texture_index}.get_width() || as_type<uint>({v}) >= tex{texture_index}.get_height() || as_type<uint>({slice}) >= tex{texture_index}.get_array_size()) ? 1.0f : 0.0f)"),
            ),
            Op::SampleChannel { sample, component } => (
                format!("extract.f32 {sample}[{component}]"),
                format!("{sample}[{component}]"),
            ),
        };
        if let Some(offset) = offset {
            let _ = write!(ir, "{offset:04x}: ");
        }
        let _ = writeln!(ir, "{value} = {operation}");
        let ty = if matches!(op, Op::Sample2d { .. } | Op::Sample2dImplicit { .. } | Op::Sample2dArray { .. } | Op::TexelLoad { .. }) {
            "float4"
        } else {
            "float"
        };
        let _ = writeln!(msl, "    {ty} {value} = {expression};");
    }
}

fn emit_export(export: &Export, target: &str, field: &str, ir: &mut String, msl: &mut String) {
    let [a, b, c, d] = export.values;
    let offset = export.offset;
    let _ = writeln!(
        ir,
        "{offset:04x}: export.f32x4 {target}, {a}, {b}, {c}, {d}"
    );
    let _ = writeln!(msl, "    {field} = float4({a}, {b}, {c}, {d});");
}

/// Per-value proof that a graphics dword's bits are always a finite
/// binary32 (the exponent field is never all ones), mirroring the
/// compute compiler's `finite_f32_values` over this stage's `Op`
/// stream. Definition lookup is the stream itself: `Value(i)` is
/// entry `i` and operands precede their uses, so one forward pass
/// suffices and an operand outside the proven prefix is unproven.
///
/// Sound productions only, each a statement about the exponent field:
/// - a finite `Constant`, and integer-to-binary32 `Unary` conversions
///   (the result exponent is built from the magnitude and stays far
///   below all ones);
/// - the binary32 rounding `Unary` forms of a finite source;
/// - `F32SourceModifier`: abs clears and neg flips only the sign
///   bit, so finiteness is exactly the source's (the lifter wraps
///   every operand of the VOP3 legacy multiply in this form);
/// - dword `And` with a finite operand on either side (an all-ones
///   result exponent needs both sides), and `Or`/`Xor` (including
///   the scalar ALU forms) with a zero-exponent constant on the
///   other side: the exponent passes through unchanged;
/// - operand-selecting forms with every operand finite, whose
///   result bits are always one of their operands: dword
///   `MinF32`/`MaxF32` and integer min/max, scalar ALU min/max,
///   integer min3/max3/med3, `F32Triple` (fmin/fmax/median of the
///   sign-modified operands, which keep their exponents), and
///   `LaneSelect`;
/// - literal-bounded results, independent of the operands: the
///   float and integer predicates and the texel-load fail flag
///   (each `1.0f` or `0.0f`), and `F32ClampUnit` (the `isnan` guard
///   or `clamp(x, 0.0f, 1.0f)`).
///
/// Everything else is unproven: loads, samples and other inputs,
/// packed and binary16 forms, transcendentals, and arithmetic that
/// can overflow a finite operand (`AddF32`, `MulF32`, the legacy
/// product itself). Loop values stay unproven: a `LoopPhi` variable
/// is reassigned by `LoopUpdate`, so a fact taken at its definition
/// would not describe reads after the backedge. `Binary` float
/// forms are not propagated: the lifter routes min/max and the
/// legacy multiply to `IntegerBinary`, and the `Binary` arm emits
/// only plain `+`/`-`/`*` symbols.
fn graphics_finite_f32_values(values: &[(Option<usize>, Op)]) -> Vec<bool> {
    fn finite(facts: &[bool], value: Value) -> bool {
        facts.get(value.0).copied().unwrap_or(false)
    }

    fn zero_exponent_constant(values: &[(Option<usize>, Op)], value: Value) -> bool {
        matches!(
            values.get(value.0).map(|(_, operation)| *operation),
            Some(Op::Constant(bits)) if bits & 0x7f80_0000 == 0
        )
    }

    let mut facts = Vec::with_capacity(values.len());
    for (_, operation) in values.iter() {
        facts.push(match *operation {
            Op::Constant(bits) => bits & 0x7f80_0000 != 0x7f80_0000,
            Op::Unary(
                VectorUnary::ConvertI32ToF32
                | VectorUnary::ConvertU32ToF32
                | VectorUnary::ConvertUbyte0ToF32
                | VectorUnary::ConvertUbyte1ToF32
                | VectorUnary::ConvertUbyte2ToF32
                | VectorUnary::ConvertUbyte3ToF32
                | VectorUnary::ConvertI4ToF32,
                _,
            ) => true,
            Op::Unary(
                VectorUnary::TruncateF32
                | VectorUnary::CeilingF32
                | VectorUnary::FloorF32
                | VectorUnary::RoundNearestEvenF32,
                source,
            ) => finite(&facts, source),
            Op::F32SourceModifier(source, _, _) => finite(&facts, source),
            Op::IntegerBinary(VectorBinary::And, left, right) => {
                finite(&facts, left) || finite(&facts, right)
            }
            Op::IntegerBinary(VectorBinary::Or | VectorBinary::Xor, left, right) => {
                (finite(&facts, left) && zero_exponent_constant(values, right))
                    || (finite(&facts, right) && zero_exponent_constant(values, left))
            }
            Op::IntegerBinary(
                VectorBinary::MinF32
                | VectorBinary::MaxF32
                | VectorBinary::MinSigned
                | VectorBinary::MinUnsigned
                | VectorBinary::MaxSigned
                | VectorBinary::MaxUnsigned,
                left,
                right,
            ) => finite(&facts, left) && finite(&facts, right),
            Op::ScalarAlu(xenora_decoder::ScalarAluOp::AndB32, left, right) => {
                finite(&facts, left) || finite(&facts, right)
            }
            Op::ScalarAlu(
                xenora_decoder::ScalarAluOp::OrB32 | xenora_decoder::ScalarAluOp::XorB32,
                left,
                right,
            ) => {
                (finite(&facts, left) && zero_exponent_constant(values, right))
                    || (finite(&facts, right) && zero_exponent_constant(values, left))
            }
            Op::ScalarAlu(
                xenora_decoder::ScalarAluOp::MinU32
                | xenora_decoder::ScalarAluOp::MaxU32
                | xenora_decoder::ScalarAluOp::MinI32
                | xenora_decoder::ScalarAluOp::MaxI32,
                left,
                right,
            ) => finite(&facts, left) && finite(&facts, right),
            Op::IntegerTernary(
                super::VectorTernary::Min3I32
                | super::VectorTernary::Min3U32
                | super::VectorTernary::Max3I32
                | super::VectorTernary::Max3U32
                | super::VectorTernary::Med3I32
                | super::VectorTernary::Med3U32,
                first,
                second,
                third,
            ) => finite(&facts, first) && finite(&facts, second) && finite(&facts, third),
            Op::F32Triple(first, second, third, _, _, _) => {
                finite(&facts, first) && finite(&facts, second) && finite(&facts, third)
            }
            Op::LaneSelect(_, active, inactive) => {
                finite(&facts, active) && finite(&facts, inactive)
            }
            Op::F32Predicate(..) | Op::IntEquality(..) | Op::TexelLoadFail { .. } => true,
            Op::F32ClampUnit(_) => true,
            _ => false,
        });
    }
    facts
}

/// The dword-bits text of an `IntegerBinary` operation, with the
/// compute path's facts contract: a legacy multiply whose operands
/// the caller proves finite drops the corresponding zero test(s),
/// and every other operation delegates to `vector_expression`
/// unchanged. An unproven legacy multiply therefore keeps the
/// previous dual-test text byte for byte.
fn graphics_vector_expression_with_finite_facts(
    operator: VectorBinary,
    left: Value,
    right: Value,
    finite: &dyn Fn(Value) -> bool,
) -> String {
    if matches!(operator, VectorBinary::MulLegacyF32) {
        let (left_finite, right_finite) = (finite(left), finite(right));
        let (left, right) = (
            format!("as_type<uint>({left})"),
            format!("as_type<uint>({right})"),
        );
        graphics_legacy_multiply_expression(&left, &right, left_finite, right_finite)
    } else {
        vector_expression(
            operator,
            &format!("as_type<uint>({left})"),
            &format!("as_type<uint>({right})"),
        )
    }
}

/// The compute emitter's legacy-product templates over the graphics
/// operand strings (`as_type<uint>(tN)`): both operands finite is
/// the plain product, one finite operand keeps only that operand's
/// zero test, and neither proven keeps the dual test. Kept in step
/// with `legacy_multiply_expression_with_facts` in the compute
/// emitter; the tests below pin the unproven arm byte for byte
/// against `vector_expression`.
fn graphics_legacy_multiply_expression(
    left: &str,
    right: &str,
    left_finite: bool,
    right_finite: bool,
) -> String {
    let product = format!("as_type<uint>(as_type<float>({left}) * as_type<float>({right}))");
    match (left_finite, right_finite) {
        (true, true) => product,
        (true, false) => format!(
            "(({left} & 0x7fffffffu) == 0u) ? (({left} ^ {right}) & 0x80000000u) : {product}"
        ),
        (false, true) => format!(
            "(({right} & 0x7fffffffu) == 0u) ? (({left} ^ {right}) & 0x80000000u) : {product}"
        ),
        (false, false) => format!(
            "(({left} & 0x7fffffffu) == 0u || ({right} & 0x7fffffffu) == 0u) ? (({left} ^ {right}) & 0x80000000u) : {product}"
        ),
    }
}

#[cfg(test)]
mod finite_graphics_tests {
    use super::*;

    fn stage_ir(operations: &[Op]) -> StageIr {
        StageIr {
            values: operations.iter().map(|operation| (None, *operation)).collect(),
            ..Default::default()
        }
    }

    fn load() -> Op {
        Op::BufferLoad { slot: 1, word: 0 }
    }

    fn facts(operations: &[Op]) -> Vec<bool> {
        let values: Vec<(Option<usize>, Op)> =
            operations.iter().map(|operation| (None, *operation)).collect();
        graphics_finite_f32_values(&values)
    }

    fn value_line(operations: &[Op], index: usize) -> String {
        let stage = stage_ir(operations);
        let mut ir = String::new();
        let mut msl = String::new();
        emit_values(&stage, &mut ir, &mut msl);
        msl.lines()
            .find(|line| line.contains(&format!("float t{index} =")))
            .map(str::to_string)
            .unwrap_or_default()
    }

    /// The pre-existing emitted line of a legacy multiply on SSA
    /// operands: `vector_expression` over `as_type<uint>(tN)`
    /// strings, which carry no literal finiteness proof.
    fn plain_legacy_line(left: Value, right: Value, index: usize) -> String {
        format!(
            "    float t{index} = as_type<float>({});",
            vector_expression(
                VectorBinary::MulLegacyF32,
                &format!("as_type<uint>({left})"),
                &format!("as_type<uint>({right})")
            )
        )
    }

    fn plain_product_line(left: Value, right: Value, index: usize) -> String {
        format!(
            "    float t{index} = as_type<float>(as_type<uint>(as_type<float>(as_type<uint>({left})) * as_type<float>(as_type<uint>({right}))));"
        )
    }

    #[test]
    fn finite_constant_operand_elides_to_single_test() {
        let operations = [
            Op::Constant(0x3f80_0000),
            load(),
            Op::IntegerBinary(VectorBinary::MulLegacyF32, Value(0), Value(1)),
        ];
        assert_eq!(facts(&operations), [true, false, false]);
        assert_eq!(
            value_line(&operations, 2),
            "    float t2 = as_type<float>(((as_type<uint>(t0) & 0x7fffffffu) == 0u) ? \
             ((as_type<uint>(t0) ^ as_type<uint>(t1)) & 0x80000000u) : \
             as_type<uint>(as_type<float>(as_type<uint>(t0)) * as_type<float>(as_type<uint>(t1))));"
        );
        // Mirror image: the finite operand is on the right.
        let operations = [
            load(),
            Op::Constant(0x4000_0000),
            Op::IntegerBinary(VectorBinary::MulLegacyF32, Value(0), Value(1)),
        ];
        assert_eq!(facts(&operations), [false, true, false]);
        assert_eq!(
            value_line(&operations, 2),
            "    float t2 = as_type<float>(((as_type<uint>(t1) & 0x7fffffffu) == 0u) ? \
             ((as_type<uint>(t0) ^ as_type<uint>(t1)) & 0x80000000u) : \
             as_type<uint>(as_type<float>(as_type<uint>(t0)) * as_type<float>(as_type<uint>(t1))));"
        );
    }

    #[test]
    fn both_finite_operands_elide_to_plain_product() {
        let operations = [
            Op::Constant(0x3f80_0000),
            Op::Constant(0x4000_0000),
            Op::IntegerBinary(VectorBinary::MulLegacyF32, Value(0), Value(1)),
        ];
        assert_eq!(facts(&operations), [true, true, false]);
        assert_eq!(value_line(&operations, 2), plain_product_line(Value(0), Value(1), 2));
    }

    #[test]
    fn finite_abs_neg_derived_operands_elide() {
        // The lifter wraps every VOP3 legacy-multiply operand in an
        // `F32SourceModifier`; abs and neg touch only the sign bit.
        let operations = [
            Op::Constant(0xbf80_0000),
            Op::F32SourceModifier(Value(0), true, false),
            Op::F32SourceModifier(Value(0), false, true),
            Op::F32SourceModifier(Value(1), true, true),
            load(),
            Op::IntegerBinary(VectorBinary::MulLegacyF32, Value(2), Value(4)),
            Op::IntegerBinary(VectorBinary::MulLegacyF32, Value(3), Value(4)),
        ];
        assert_eq!(
            facts(&operations),
            [true, true, true, true, false, false, false]
        );
        assert_eq!(
            value_line(&operations, 5),
            "    float t5 = as_type<float>(((as_type<uint>(t2) & 0x7fffffffu) == 0u) ? \
             ((as_type<uint>(t2) ^ as_type<uint>(t4)) & 0x80000000u) : \
             as_type<uint>(as_type<float>(as_type<uint>(t2)) * as_type<float>(as_type<uint>(t4))));"
        );
        assert_eq!(
            value_line(&operations, 6),
            "    float t6 = as_type<float>(((as_type<uint>(t3) & 0x7fffffffu) == 0u) ? \
             ((as_type<uint>(t3) ^ as_type<uint>(t4)) & 0x80000000u) : \
             as_type<uint>(as_type<float>(as_type<uint>(t3)) * as_type<float>(as_type<uint>(t4))));"
        );
        // The dword forms the lifter emits for the same modifiers:
        // `and x, 0x7fffffff` (ABS) and `xor x, 0x80000000` (NEG) of
        // a finite constant stay finite.
        let operations = [
            Op::Constant(0xbf80_0000),
            Op::Constant(0x7fff_ffff),
            Op::IntegerBinary(VectorBinary::And, Value(0), Value(1)),
            Op::Constant(0x8000_0000),
            Op::IntegerBinary(VectorBinary::Xor, Value(2), Value(3)),
            load(),
            Op::IntegerBinary(VectorBinary::MulLegacyF32, Value(4), Value(5)),
        ];
        assert_eq!(
            facts(&operations),
            [true, false, true, true, true, false, false]
        );
        assert_eq!(
            value_line(&operations, 6),
            "    float t6 = as_type<float>(((as_type<uint>(t4) & 0x7fffffffu) == 0u) ? \
             ((as_type<uint>(t4) ^ as_type<uint>(t5)) & 0x80000000u) : \
             as_type<uint>(as_type<float>(as_type<uint>(t4)) * as_type<float>(as_type<uint>(t5))));"
        );
        // ABS of an unproven source stays unproven: the mask alone
        // is NaN bits, so the `and` rule needs the source side.
        let operations = [
            load(),
            Op::Constant(0x7fff_ffff),
            Op::IntegerBinary(VectorBinary::And, Value(0), Value(1)),
            Op::F32SourceModifier(Value(0), true, true),
        ];
        assert_eq!(facts(&operations), [false, false, false, false]);
    }

    #[test]
    fn unproven_operands_keep_dual_test_byte_for_byte() {
        let operations = [
            load(),
            load(),
            Op::IntegerBinary(VectorBinary::MulLegacyF32, Value(0), Value(1)),
        ];
        assert_eq!(facts(&operations), [false, false, false]);
        assert_eq!(value_line(&operations, 2), plain_legacy_line(Value(0), Value(1), 2));
        // Infinity and NaN constants are not finite either.
        for bits in [0x7f80_0000, 0x7fc0_0000] {
            let operations = [
                Op::Constant(bits),
                load(),
                Op::IntegerBinary(VectorBinary::MulLegacyF32, Value(0), Value(1)),
            ];
            assert_eq!(
                value_line(&operations, 2),
                plain_legacy_line(Value(0), Value(1), 2)
            );
        }
        // An operand outside the proven prefix is unproven.
        let operations = [
            load(),
            Op::IntegerBinary(VectorBinary::MulLegacyF32, Value(0), Value(9)),
        ];
        assert_eq!(facts(&operations), [false, false]);
        assert_eq!(value_line(&operations, 1), plain_legacy_line(Value(0), Value(9), 1));
    }

    #[test]
    fn finite_min_median_and_conversion_derivations_elide() {
        let operations = [
            Op::Constant(0x3f80_0000),
            Op::Constant(0x4000_0000),
            Op::IntegerBinary(VectorBinary::MinF32, Value(0), Value(1)),
            Op::IntegerTernary(
                super::super::VectorTernary::Min3U32,
                Value(0),
                Value(1),
                Value(2),
            ),
            Op::F32Triple(Value(0), Value(1), Value(2), 2, 0, 0),
            load(),
            Op::Unary(VectorUnary::ConvertU32ToF32, Value(5)),
            Op::Unary(VectorUnary::TruncateF32, Value(0)),
            Op::IntegerBinary(VectorBinary::MulLegacyF32, Value(4), Value(6)),
        ];
        assert_eq!(
            facts(&operations),
            [true, true, true, true, true, false, true, true, false]
        );
        assert_eq!(value_line(&operations, 8), plain_product_line(Value(4), Value(6), 8));
        // A minimum against an unproven operand is unproven: the
        // other operand can be -infinity and win the minimum.
        let operations = [
            Op::Constant(0x3f80_0000),
            load(),
            Op::IntegerBinary(VectorBinary::MinF32, Value(0), Value(1)),
            Op::IntegerBinary(VectorBinary::MulLegacyF32, Value(2), Value(1)),
        ];
        assert_eq!(facts(&operations), [true, false, false, false]);
        assert_eq!(value_line(&operations, 3), plain_legacy_line(Value(2), Value(1), 3));
    }

    #[test]
    fn finite_overflow_results_are_unproven() {
        // Finite operands can still overflow: neither the float add
        // nor the legacy product itself is a finiteness proof.
        let operations = [
            Op::Constant(0x3f80_0000),
            Op::Constant(0x4000_0000),
            Op::IntegerBinary(VectorBinary::AddF32, Value(0), Value(1)),
            Op::IntegerBinary(VectorBinary::MulLegacyF32, Value(0), Value(1)),
            load(),
            Op::IntegerBinary(VectorBinary::MulLegacyF32, Value(2), Value(4)),
        ];
        assert_eq!(
            facts(&operations),
            [true, true, false, false, false, false]
        );
        assert_eq!(value_line(&operations, 5), plain_legacy_line(Value(2), Value(4), 5));
    }

    #[test]
    fn finite_selects_and_literal_bounds_are_finite() {
        let operations = [
            Op::Constant(0x3f80_0000),
            Op::Constant(0x4000_0000),
            load(),
            Op::F32Predicate(xenora_decoder::VectorCompareOp::CmpLtF32, Value(0), Value(1)),
            Op::LaneSelect(Value(3), Value(0), Value(1)),
            Op::LaneSelect(Value(3), Value(0), Value(2)),
            Op::IntEquality(Value(0), Value(1)),
            Op::F32ClampUnit(Value(2)),
            Op::ScalarAlu(xenora_decoder::ScalarAluOp::MinU32, Value(0), Value(1)),
            Op::ScalarAlu(xenora_decoder::ScalarAluOp::AndB32, Value(2), Value(0)),
            Op::IntegerTernary(
                super::super::VectorTernary::Min3I32,
                Value(0),
                Value(1),
                Value(0),
            ),
            Op::TexelLoadFail {
                u: Value(0),
                v: Value(1),
                slice: Value(0),
                texture_index: 0,
            },
        ];
        assert_eq!(
            facts(&operations),
            [true, true, false, true, true, false, true, true, true, true, true, true]
        );
    }

    #[test]
    fn finite_loop_phi_stays_unproven() {
        // A loop-carried variable is reassigned at the backedge, so
        // its definition-time finiteness proves nothing about reads
        // after the update.
        let operations = [
            Op::Constant(0x3f80_0000),
            Op::LoopPhi { init: Value(0) },
            Op::LoopBegin,
            Op::LoopUpdate {
                target: Value(1),
                source: Value(0),
            },
            Op::LoopBackedge {
                predicate: Value(0),
                continue_when_nonzero: true,
            },
            Op::IntegerBinary(VectorBinary::MulLegacyF32, Value(1), Value(0)),
        ];
        assert_eq!(
            facts(&operations),
            [true, false, false, false, false, false]
        );
        // Only the constant operand is proven finite. Its zero test must
        // remain because the loop value can be non-finite.
        assert_eq!(
            value_line(&operations, 5),
            "    float t5 = as_type<float>(((as_type<uint>(t0) & 0x7fffffffu) == 0u) ? \
             ((as_type<uint>(t1) ^ as_type<uint>(t0)) & 0x80000000u) : \
             as_type<uint>(as_type<float>(as_type<uint>(t1)) * as_type<float>(as_type<uint>(t0))));"
        );
    }
}

/// DXGI depth format `D32_FLOAT_S8X24_UINT`: the only depth format for
/// which a quad mask variant may be taken (LARP
/// `crates/larp-gpu/src/pipeline/host.rs:170-172`).
#[allow(dead_code)] // pending decode-side wiring; see emit_quad_mask_kill
pub(crate) const QUAD_MASK_DEPTH_FORMAT: u32 = 20;
/// `D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE`: the only topology type for
/// which a quad mask variant may be taken (LARP host.rs:170-172).
#[allow(dead_code)] // pending decode-side wiring; see emit_quad_mask_kill
pub(crate) const QUAD_MASK_TOPOLOGY_TRIANGLES: u32 = 3;

/// Pipeline conditions under which a pixel shader may be emitted as its
/// quad mask variant. Mirrors LARP `GraphicsState::takes_quad_mask`
/// (host.rs:170-172): depth testing on, depth format 20, triangles, one
/// sample. The all-zero default takes no quad mask.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // pending decode-side wiring; see emit_quad_mask_kill
pub(crate) struct QuadMaskPipelineGate {
    pub depth_tested: bool,
    pub depth_format: u32,
    pub topology: u32,
    pub sample_count: u32,
}

impl QuadMaskPipelineGate {
    #[allow(dead_code)] // pending decode-side wiring; see emit_quad_mask_kill
    pub(crate) const fn takes_quad_mask(self) -> bool {
        self.depth_tested
            && self.depth_format == QUAD_MASK_DEPTH_FORMAT
            && self.topology == QUAD_MASK_TOPOLOGY_TRIANGLES
            && self.sample_count == 1
    }
}

/// Emits the quad mask kill for a pixel shader variant (LARP
/// `kill_by_quad_mask`, `crates/larp-shader/src/emit/shader.rs:826-850`):
/// discard the fragment when bit `(x & 1) | ((y & 1) << 1)` of `mask` is
/// clear, where `(x, y)` is the fragment window position.
///
/// `mask` is the already-folded shader mask: only its low four bits are
/// read. `position_xy` is an MSL expression yielding the fragment window
/// position's x and y components (for example `input.position.xy`); it
/// must be pure and must be declared by the entry signature the caller
/// emits. The caller must invoke this before any value or export
/// emission, so a killed fragment writes nothing (LARP lower.rs:6069-6074
/// inserts the kill at entry and suppresses early depth testing).
///
/// Returns `true` iff a discard was emitted. Nothing is emitted when the
/// gate rejects the pipeline, when `position_xy` is empty, or when all
/// four pixel bits are set (no fragment can be killed).
///
/// Blocker: `GraphicsAbi` carries no quad mask and the pixel entry
/// declares no window-position parameter, so no caller can supply these
/// yet; the decode-side wiring is outside emit.rs ownership.
#[allow(dead_code)] // pending decode-side wiring; see doc above
fn emit_quad_mask_kill(
    ir: &mut String,
    msl: &mut String,
    gate: QuadMaskPipelineGate,
    mask: u64,
    position_xy: &str,
) -> bool {
    let position_xy = position_xy.trim();
    let pixel_bits = mask & 0b1111;
    if !gate.takes_quad_mask() || position_xy.is_empty() || pixel_bits == 0b1111 {
        return false;
    }
    let _ = writeln!(ir, "quad_mask.kill mask=0x{pixel_bits:04x} bit=(x&1)|((y&1)<<1)");
    let _ = writeln!(ir, "quad_mask.discard");
    let _ = writeln!(
        msl,
        "    if (((0x{pixel_bits:04x}ul >> ((uint(({position_xy}).x) & 1u) | ((uint(({position_xy}).y) & 1u) << 1u))) & 1ul) == 0ul) {{ discard_fragment(); }}"
    );
    true
}

#[cfg(test)]
mod quad_mask_tests {
    use super::*;

    fn eligible_gate() -> QuadMaskPipelineGate {
        QuadMaskPipelineGate {
            depth_tested: true,
            depth_format: QUAD_MASK_DEPTH_FORMAT,
            topology: QUAD_MASK_TOPOLOGY_TRIANGLES,
            sample_count: 1,
        }
    }

    #[test]
    fn quad_gate_accepts_only_depth_tested_format20_triangles_one_sample() {
        assert!(eligible_gate().takes_quad_mask());
        assert!(!QuadMaskPipelineGate::default().takes_quad_mask());

        let mut gate = eligible_gate();
        gate.depth_tested = false;
        assert!(!gate.takes_quad_mask(), "depth test off");

        for depth_format in [0, 40] {
            let mut gate = eligible_gate();
            gate.depth_format = depth_format;
            assert!(!gate.takes_quad_mask(), "depth format {depth_format}");
        }

        for topology in [0, 1, 2, 4] {
            let mut gate = eligible_gate();
            gate.topology = topology;
            assert!(!gate.takes_quad_mask(), "topology type {topology}");
        }

        for sample_count in [0, 2, 4, 8] {
            let mut gate = eligible_gate();
            gate.sample_count = sample_count;
            assert!(!gate.takes_quad_mask(), "{sample_count} samples");
        }
    }

    #[test]
    fn quad_kill_emits_discard_for_clear_pixel_bit() {
        let mut ir = String::new();
        let mut msl = String::new();
        // Bits 0 and 2 set: pixels with x odd are killed.
        let emitted = emit_quad_mask_kill(
            &mut ir,
            &mut msl,
            eligible_gate(),
            0b0101,
            "input.position.xy",
        );
        assert!(emitted);
        assert!(ir.contains("quad_mask.kill mask=0x0005"));
        assert!(ir.contains("quad_mask.discard"));
        assert!(msl.contains("discard_fragment();"));
        assert!(msl.contains("0x0005ul"));
        assert!(msl.contains("uint((input.position.xy).x) & 1u"));
        assert!(msl.contains("uint((input.position.xy).y) & 1u) << 1u"));
    }

    #[test]
    fn quad_kill_emits_nothing_when_gate_rejects_pipeline() {
        let mut gate = eligible_gate();
        gate.depth_format = 40;
        let mut ir = String::new();
        let mut msl = String::new();
        assert!(!emit_quad_mask_kill(
            &mut ir,
            &mut msl,
            gate,
            0,
            "input.position.xy",
        ));
        assert!(ir.is_empty());
        assert!(msl.is_empty());
    }

    #[test]
    fn quad_kill_emits_nothing_when_all_pixel_bits_set() {
        for mask in [0b1111, u64::MAX] {
            let mut ir = String::new();
            let mut msl = String::new();
            assert!(!emit_quad_mask_kill(
                &mut ir,
                &mut msl,
                eligible_gate(),
                mask,
                "input.position.xy",
            ));
            assert!(ir.is_empty() && msl.is_empty(), "mask {mask:#x}");
        }
    }

    #[test]
    fn quad_kill_reads_only_low_four_mask_bits() {
        let mut ir = String::new();
        let mut msl = String::new();
        let emitted = emit_quad_mask_kill(
            &mut ir,
            &mut msl,
            eligible_gate(),
            0xffff_ffff_ffff_fff0 | 0b0010,
            "pos.xy",
        );
        assert!(emitted);
        assert!(msl.contains("0x0002ul"));
        assert!(ir.contains("mask=0x0002"));
    }
}

#[cfg(test)]
mod emit_scalar_alu_missing_ops_tests {
    use super::*;
    use xenora_decoder::ScalarAluOp;

    fn emit_one(op: ScalarAluOp) -> (String, String) {
        let mut stage = StageIr::default();
        let a = stage.push(Some(0), Op::Constant(0xdead_beef));
        let b = stage.push(Some(4), Op::Constant(0x0010_0004));
        stage.push(Some(8), Op::ScalarAlu(op, a, b));
        let (mut ir, mut msl) = (String::new(), String::new());
        emit_values(&stage, &mut ir, &mut msl);
        // Every emitted expression must be parenthesis-balanced.
        let line = msl.lines().last().unwrap();
        let opens = line.matches('(').count();
        let closes = line.matches(')').count();
        assert_eq!(opens, closes, "unbalanced MSL for {op:?}: {line}");
        (ir, msl)
    }

    #[test]
    fn scalar_alu_bitwise_and_mask_ops_emit() {
        for (op, needle) in [
            (ScalarAluOp::Orn2B32, "as_type<uint>(t0) | ~as_type<uint>(t1)"),
            (ScalarAluOp::NandB32, "~(as_type<uint>(t0) & as_type<uint>(t1))"),
            (ScalarAluOp::NorB32, "~(as_type<uint>(t0) | as_type<uint>(t1))"),
            (ScalarAluOp::XnorB32, "~(as_type<uint>(t0) ^ as_type<uint>(t1))"),
            (
                ScalarAluOp::BfmB32,
                "((1u << (as_type<uint>(t0) & 31u)) - 1u) << (as_type<uint>(t1) & 31u)",
            ),
        ] {
            let (ir, msl) = emit_one(op);
            assert!(ir.contains(&format!("scalar.{op:?} t0, t1")), "{ir}");
            assert!(msl.contains(needle), "{op:?}: {msl}");
            assert!(msl.contains("as_type<float>("), "{msl}");
        }
    }

    #[test]
    fn scalar_alu_field_and_multiply_high_ops_emit() {
        for (op, needle) in [
            (
                ScalarAluOp::BfeU32,
                ">= 32u ? (as_type<uint>(t0) >> (as_type<uint>(t1) & 31u))",
            ),
            (
                ScalarAluOp::BfeI32,
                ">= 32u ? as_type<uint>(as_type<int>(as_type<uint>(t0))",
            ),
            (
                ScalarAluOp::AbsdiffI32,
                "(as_type<int>(as_type<uint>(t0) - as_type<uint>(t1)) >= 0)",
            ),
            (
                ScalarAluOp::MulHiU32,
                "mulhi(as_type<uint>(t0), as_type<uint>(t1))",
            ),
            (
                ScalarAluOp::MulHiI32,
                "mulhi(as_type<int>(as_type<uint>(t0)), as_type<int>(as_type<uint>(t1)))",
            ),
        ] {
            let (ir, msl) = emit_one(op);
            assert!(ir.contains(&format!("scalar.{op:?} t0, t1")), "{ir}");
            assert!(msl.contains(needle), "{op:?}: {msl}");
        }
        // Descriptor width is bits 22:16 of the second operand.
        let (_, msl) = emit_one(ScalarAluOp::BfeU32);
        assert!(msl.contains(">> 16u) & 127u"), "{msl}");
    }
}

#[cfg(test)]
mod emit_sample_lod_clamp_tests {
    use super::*;

    fn emit_sample(explicit: bool) -> (String, String) {
        let mut stage = StageIr::default();
        let u = stage.push(Some(0), Op::Constant(0x3e80_0000));
        let v = stage.push(Some(4), Op::Constant(0x3f00_0000));
        let lod = explicit.then(|| stage.push(Some(8), Op::Constant(0)));
        stage.push(
            Some(12),
            Op::Sample2d {
                lod,
                u,
                v,
                texture_index: 2,
                sampler_index: 1,
            },
        );
        let (mut ir, mut msl) = (String::new(), String::new());
        emit_values(&stage, &mut ir, &mut msl);
        (ir, msl)
    }

    #[test]
    fn explicit_lod_is_clamped_to_the_uploaded_mip_range() {
        let (ir, msl) = emit_sample(true);
        assert!(ir.contains("sample_l.2d.f32"), "{ir}");
        assert!(
            msl.contains(
                "level((isnan(t2) ? 0.0f : clamp(t2, 0.0f, float(tex2.get_num_mip_levels() - 1u))))"
            ),
            "{msl}"
        );
        let (ir, msl) = emit_sample(false);
        assert!(ir.contains("sample_lz.2d.f32"), "{ir}");
        assert!(msl.contains("level(0.0f)"), "{msl}");
        assert!(!msl.contains("clamp("), "{msl}");
    }
}


