fn emit_values(stage: &StageIr, ir: &mut String, msl: &mut String) {
    if stage
        .values
        .iter()
        .any(|(_, op)| matches!(op, Op::Binary(..)))
    {
        msl.push_str("    #pragma clang fp contract(off)\n    #pragma clang fp reassociate(off)\n");
    }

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
                    _=>unreachable!("V65 scalar op was not admitted"),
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
                    vector_expression(
                        operator,
                        &format!("as_type<uint>({left})"),
                        &format!("as_type<uint>({right})")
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
                    Some(value) => (
                        format!("sample_l.2d.f32 {operands}, {value}"),
                        value.to_string(),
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

