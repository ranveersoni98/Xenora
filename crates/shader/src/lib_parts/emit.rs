/// One SSA operand's textual name (`t12`), formatted on the stack instead of
/// allocating a `String` per reference. `Heap` carries the rare composite text
/// the few callers that need it build with `format!`.
enum Name {
    Inline { bytes: [u8; 20], len: u8 },
    Heap(String),
}

impl Name {
    fn inline(prefix: u8, number: usize) -> Self {
        let mut digits = [0u8; 20];
        let mut count = 0;
        let mut rest = number;
        loop {
            digits[count] = b'0' + (rest % 10) as u8;
            count += 1;
            rest /= 10;
            if rest == 0 {
                break;
            }
        }
        let mut bytes = [0u8; 20];
        bytes[0] = prefix;
        for position in 0..count {
            bytes[1 + position] = digits[count - 1 - position];
        }
        Self::Inline {
            bytes,
            len: (count + 1) as u8,
        }
    }

    fn value(value: Value) -> Self {
        Self::inline(b't', value.0)
    }

    fn lane(index: usize) -> Self {
        Self::inline(b'l', index)
    }

    fn heap(text: String) -> Self {
        Self::Heap(text)
    }

    fn into_owned(self) -> String {
        match self {
            Self::Inline { .. } => self.to_string(),
            Self::Heap(text) => text,
        }
    }
}

impl std::ops::Deref for Name {
    type Target = str;

    fn deref(&self) -> &str {
        match self {
            Self::Inline { bytes, len } => {
                std::str::from_utf8(&bytes[..usize::from(*len)]).expect("ASCII name")
            }
            Self::Heap(text) => text,
        }
    }
}

impl fmt::Display for Name {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self)
    }
}

impl Op {
    /// Append this operation's operand values to `operands` without
    /// allocating; callers reuse one scratch buffer across operations.
    fn operands_into(self, operands: &mut Vec<Value>) {
        match self {
            Self::Load(_)
            | Self::LaneIndex
            | Self::DsLaneAddress
            | Self::Constant(_)
            | Self::ScalarBranch { .. }
            | Self::ImageStoreBarrier
            | Self::DsBarrier
            | Self::RuntimeElse { .. } => {}
            Self::BufferLoad { address, .. } => operands.push(address),
            Self::BufferStore { address, value, .. } => operands.extend([address, value]),
            Self::TypedBufferLoad { address, .. } => operands.push(address),
            Self::TypedBufferStore { address, value, .. } => {
                operands.extend([address, value]);
            }
            Self::BufferAtomicAdd { address, value } => operands.extend([address, value]),
            Self::BufferAtomicCmpSwap {
                address,
                source,
                compare,
            } => operands.extend([address, source, compare]),
            Self::FlatLoad { offset, .. } => operands.push(offset),
            Self::FlatStore { offset, value, .. } => operands.extend([offset, value]),
            Self::ScratchLoad { offset, .. } => operands.push(offset),
            Self::ScratchStore { offset, value, .. } => operands.extend([offset, value]),
            Self::ScalarLoad { old, .. } => operands.push(old),
            Self::Binary(_, left, right) => operands.extend([left, right]),
            Self::Ternary(_, first, second, third) => {
                operands.extend([first, second, third]);
            }
            Self::Packed { first, second, .. } => operands.extend([first, second]),
            Self::PackedMad {
                first,
                second,
                third,
                ..
            } => operands.extend([first, second, third]),
            Self::PackedDot(_, first, second, third) => {
                operands.extend([first, second, third]);
            }
            Self::PackedF16 { first, second, .. } => operands.extend([first, second]),
            Self::PackedF16Fma {
                first,
                second,
                third,
                ..
            } => operands.extend([first, second, third]),
            Self::Unary(_, source) => operands.push(source),
            Self::MergeLanes {
                active, inactive, ..
            } => operands.extend([active, inactive]),
            Self::MergeRuntime {
                mask,
                active,
                inactive,
            } => operands.extend([mask, active, inactive]),
            Self::Store { value, .. } => operands.push(value),
            Self::DsWrite { address, value, .. } => operands.extend([address, value]),
            Self::DsWrite2 {
                address,
                first,
                second,
                ..
            } => operands.extend([address, first, second]),
            Self::DsRead { address, .. } => operands.push(address),
            Self::DsPermute {
                selection,
                data,
                previous,
                ..
            } => {
                operands.push(data);
                if let DsLaneSelection::Indexed { address, .. } = selection {
                    operands.push(address);
                }
                operands.extend(previous);
            }
            Self::DsAtomic {
                kind,
                address,
                value,
                ..
            } => {
                operands.extend([address, value]);
                if let DsAtomicKind::Exchange(_, Some(extra)) = kind {
                    operands.push(extra);
                }
            }
            Self::LaneMask {
                src0,
                src1,
                high,
                exec_runtime,
                ..
            } => {
                operands.extend([src0, src1]);
                if let Some((left, right)) = high {
                    operands.extend([left, right]);
                }
                operands.extend(exec_runtime);
            }
            Self::RuntimeBranch { mask, .. } => operands.push(mask),
            Self::ScalarTest { left, right, .. } => operands.extend([left, right]),
            Self::ScalarTest64Eq {
                left_lo,
                left_hi,
                right_lo,
                right_hi,
                ..
            } => operands.extend([left_lo, left_hi, right_lo, right_hi]),
            Self::ScalarBitTest {
                low,
                high,
                bit_index,
                ..
            } => {
                operands.extend([low, bit_index]);
                if let Some(high) = high {
                    operands.push(high);
                }
            }
            Self::VccArithmetic {
                left, right, mask, ..
            } => operands.extend([left, right, mask]),
            Self::CarryMask {
                flag, exec_runtime, ..
            } => {
                operands.push(flag);
                operands.extend(exec_runtime);
            }
            Self::JoinRuntime {
                mask,
                fallthrough,
                taken,
                ..
            } => operands.extend([mask, fallthrough, taken]),
            Self::Reuse(source) => operands.push(source),
            Self::ImageLoad { x, y, mip, .. } => operands.extend([x, y, mip]),
            Self::ImageGetResInfo { mip, .. } => operands.push(mip),
            Self::ImageStore {
                x,
                y,
                mip,
                components,
                dmask,
                ..
            } => {
                operands.extend([x, y, mip]);
                operands.extend(
                    (0..4)
                        .filter(|&c| dmask & (1 << c) != 0)
                        .map(|c| components[c]),
                );
            }
            Self::Sample { u, v, lod, .. } => operands.extend([u, v, lod]),
            Self::SampleD {
                dudx,
                dvdx,
                dudy,
                dvdy,
                u,
                v,
                ..
            } => operands.extend([dudx, dvdx, dudy, dvdy, u, v]),
            Self::Gather4 { u, v, .. } => operands.extend([u, v]),
        }
    }

    /// The MSL expression of a per-thread value, with operand names, the
    /// dispatch index and the lane given by the caller.
    fn expression(self, name: &dyn Fn(Value) -> Name, index: &str, lane: &str) -> String {
        match self {
            Self::Load(width) => {
                let word = format!("input[{index}]");
                match width {
                    BufferLoadWidth::U8 => format!("({word} & 0xffu)"),
                    BufferLoadWidth::S8 => format!(
                        "((({word} & 0x80u) != 0u) ? (({word} & 0xffu) | 0xffffff00u) : ({word} & 0xffu))"
                    ),
                    BufferLoadWidth::U16 => format!("({word} & 0xffffu)"),
                    BufferLoadWidth::S16 => format!(
                        "((({word} & 0x8000u) != 0u) ? (({word} & 0xffffu) | 0xffff0000u) : ({word} & 0xffffu))"
                    ),
                    BufferLoadWidth::Dword
                    | BufferLoadWidth::Dwordx2
                    | BufferLoadWidth::Dwordx4 => word,
                }
            }
            Self::LaneIndex => index.to_string(),
            Self::DsLaneAddress => format!("(({index} & 31u) << 2u)"),
            Self::BufferLoad { address, component } => {
                let word = format!("(ulong({}) + {component}ul)", name(address));
                format!("{word} < grid ? input[{word}] : 0u")
            }
            Self::TypedBufferLoad {
                address,
                component,
                components,
            } => {
                let base = format!("ulong({})", name(address));
                let word = format!("({base} + {component}ul)");
                format!("{base} + {components}ul <= ulong(grid) ? input[{word}] : 0u")
            }
            Self::TypedBufferStore { .. }
            | Self::BufferStore { .. }
            | Self::BufferAtomicAdd { .. }
            | Self::BufferAtomicCmpSwap { .. } => {
                unreachable!("output memory writes have no pure expression")
            }
            Self::FlatLoad { offset, component } => {
                let word = format!("(ulong({}) / 4ul + {component}ul)", name(offset));
                format!("{word} < grid ? input[{word}] : 0u")
            }
            Self::FlatStore { .. } => {
                unreachable!("flat memory writes have no pure expression")
            }
            Self::ScratchLoad {
                offset,
                component,
                width_bytes,
                kind,
                imm,
            } => {
                let base = format!("(long({}) + long({imm}))", name(offset));
                let in_range = format!("(long(0) <= {base} && {base} + {width_bytes} <= long(64))");
                let mut bytes = Vec::new();
                for byte in 0..kind.bytes() {
                    let index = format!(
                        "uint({base} + {})",
                        u32::from(component) * 4 + u32::from(byte)
                    );
                    bytes.push(format!("(uint(xenora_scratch[{index}]) << {}u)", byte * 8));
                }
                let raw = bytes.join(" | ");
                let value = match kind {
                    ScratchLoadKind::S8 => {
                        format!("((({raw}) & 0x80u) != 0u ? (({raw}) | 0xffffff00u) : ({raw}))")
                    }
                    ScratchLoadKind::S16 => {
                        format!("((({raw}) & 0x8000u) != 0u ? (({raw}) | 0xffff0000u) : ({raw}))")
                    }
                    ScratchLoadKind::U8 | ScratchLoadKind::U16 | ScratchLoadKind::Dword => raw,
                };
                format!("{in_range} ? ({value}) : 0u")
            }
            Self::ScratchStore { .. } => {
                unreachable!("scratch memory writes have no pure expression")
            }
            Self::ScalarLoad { word, old } => {
                format!("{word}u < grid ? input[{word}u] : {}", name(old))
            }
            Self::Constant(value) => format!("0x{value:08x}u"),
            Self::Unary(op, source) => unary_expression(op, &name(source)),
            Self::Binary(operator, left, right) => {
                let (left, right) = (name(left), name(right));
                let Binary::Vector(operation) = operator;
                vector_expression(operation, &left, &right)
            }
            Self::Ternary(operation, first, second, third) => {
                let (first, second, third) = (name(first), name(second), name(third));
                match operation {
                    VectorTernary::Med3F32 => {
                        format!("xenora_med3_f32({first}, {second}, {third})")
                    }
                    VectorTernary::BfeU32 => {
                        format!("(({first} >> ({second} & 31u)) & ((1u << ({third} & 31u)) - 1u))")
                    }
                    VectorTernary::BfeI32 => format!(
                        "(((as_type<uint>(as_type<int>({first}) >> ({second} & 31u)) & ((1u << ({third} & 31u)) - 1u)) ^ (1u << ((({third} & 31u) + 31u) & 31u))) - (1u << ((({third} & 31u) + 31u) & 31u)))"
                    ),
                    VectorTernary::BfiB32 => {
                        format!("(({first} & {second}) | (~{first} & {third}))")
                    }
                    VectorTernary::LshlAddU32 => {
                        format!("(({first} << ({second} & 31u)) + {third})")
                    }
                    VectorTernary::AddLshlU32 => {
                        format!("(({first} + {second}) << ({third} & 31u))")
                    }
                    VectorTernary::Add3U32 => format!("{first} + {second} + {third}"),
                    VectorTernary::LshlOrB32 => {
                        format!("(({first} << ({second} & 31u)) | {third})")
                    }
                    VectorTernary::AndOrB32 => format!("(({first} & {second}) | {third})"),
                    VectorTernary::Or3B32 => format!("({first} | {second} | {third})"),
                    VectorTernary::AlignBitB32 => format!(
                        "uint((((ulong({first}) << 32u) | ulong({second})) >> ({third} & 31u)))"
                    ),
                    VectorTernary::AlignByteB32 => format!(
                        "(8u * ({third} & 31u)) >= 64u ? 0u : uint((((ulong({first}) << 32u) | ulong({second})) >> min(8u * ({third} & 31u), 63u)))"
                    ),
                    VectorTernary::Min3I32 => format!(
                        "as_type<uint>(min(min(as_type<int>({first}), as_type<int>({second})), as_type<int>({third})))"
                    ),
                    VectorTernary::Min3U32 => format!("min(min({first}, {second}), {third})"),
                    VectorTernary::Max3I32 => format!(
                        "as_type<uint>(max(max(as_type<int>({first}), as_type<int>({second})), as_type<int>({third})))"
                    ),
                    VectorTernary::Max3U32 => format!("max(max({first}, {second}), {third})"),
                    VectorTernary::Med3I32 => {
                        let x = format!("min(as_type<int>({first}), as_type<int>({second}))");
                        let y = format!("max(as_type<int>({first}), as_type<int>({second}))");
                        format!("as_type<uint>(max({x}, min({y}, as_type<int>({third}))))")
                    }
                    VectorTernary::Med3U32 => {
                        let x = format!("min({first}, {second})");
                        let y = format!("max({first}, {second})");
                        format!("max({x}, min({y}, {third}))")
                    }
                    VectorTernary::FmaF16 => format!(
                        "xenora_f16_fma(({first}) & 0xffffu, ({second}) & 0xffffu, ({third}) & 0xffffu)"
                    ),
                    VectorTernary::Min3F16 => format!(
                        "xenora_f16_min(xenora_f16_min(({first}) & 0xffffu, ({second}) & 0xffffu), ({third}) & 0xffffu)"
                    ),
                    VectorTernary::Max3F16 => format!(
                        "xenora_f16_max(xenora_f16_max(({first}) & 0xffffu, ({second}) & 0xffffu), ({third}) & 0xffffu)"
                    ),
                    VectorTernary::Med3F16 => format!(
                        "xenora_f16_med3(({first}) & 0xffffu, ({second}) & 0xffffu, ({third}) & 0xffffu)"
                    ),
                }
            }
            Self::Packed {
                op,
                first,
                second,
                select,
            } => packed_expression(op, &name(first), &name(second), select),
            Self::PackedMad {
                op,
                first,
                second,
                third,
                select,
            } => packed_mad_expression(op, &name(first), &name(second), &name(third), select),
            Self::PackedDot(operation, first, second, third) => format!(
                "xenora_{}({}, {}, {})",
                dot_helper_name(operation),
                name(first),
                name(second),
                name(third)
            ),
            Self::PackedF16 {
                op,
                first,
                second,
                low_neg,
                high_neg,
                select,
            } => format!(
                "xenora_pk_f16_{}({}, {}, {}u, {}u, {}u, {}u, {}u)",
                f16_helper_name(op),
                name(first),
                name(second),
                low_neg,
                high_neg,
                select.low,
                select.high,
                if select.clamp { 1 } else { 0 }
            ),
            Self::PackedF16Fma {
                first,
                second,
                third,
                low_neg,
                high_neg,
                select,
                ..
            } => format!(
                "xenora_pk_f16_fma({}, {}, {}, {}u, {}u, {}u, {}u, {}u)",
                name(first),
                name(second),
                name(third),
                low_neg,
                high_neg,
                select.low,
                select.high,
                if select.clamp { 1 } else { 0 }
            ),
            Self::MergeLanes {
                mask,
                active,
                inactive,
            } => format!(
                "((0x{mask:08x}u >> {lane}) & 1u) != 0u ? {} : {}",
                name(active),
                name(inactive)
            ),
            Self::MergeRuntime {
                mask,
                active,
                inactive,
            } => format!(
                "(({} >> {lane}) & 1u) != 0u ? {} : {}",
                name(mask),
                name(active),
                name(inactive)
            ),
            Self::JoinRuntime {
                test,
                mask,
                fallthrough,
                taken,
            } => {
                // `execnz` is the only nonzero-taken test: for it a nonzero mask
                // selects the taken path instead of the fall-through.
                let (nonzero, zero) = if test == "execnz" || test == "scc1" || test == "vccnz" {
                    (name(taken), name(fallthrough))
                } else {
                    (name(fallthrough), name(taken))
                };
                format!("{} != 0u ? {} : {}", name(mask), nonzero, zero)
            }
            Self::ScalarTest64Eq {
                not_equal,
                left_lo,
                left_hi,
                right_lo,
                right_hi,
            } => {
                let (llo, lhi, rlo, rhi) =
                    (name(left_lo), name(left_hi), name(right_lo), name(right_hi));
                if not_equal {
                    format!("({llo} != {rlo} || {lhi} != {rhi}) ? 1u : 0u")
                } else {
                    format!("({llo} == {rlo} && {lhi} == {rhi}) ? 1u : 0u")
                }
            }
            Self::ScalarBitTest {
                expected,
                low,
                high,
                bit_index,
                ..
            } => {
                let low = name(low);
                let index = name(bit_index);
                let word = match high {
                    Some(high) => {
                        Name::heap(format!("((({index} & 32u) != 0u) ? {} : {low})", name(high)))
                    }
                    None => low,
                };
                format!(
                    "((({word} >> ({index} & 31u)) & 1u) == {}u) ? 1u : 0u",
                    u32::from(expected)
                )
            }
            Self::VccArithmetic {
                primitive,
                left,
                right,
                mask,
                flag,
            } => {
                let (left, right) = (name(left), name(right));
                let bit = format!("(({} >> {lane}) & 1u)", name(mask));
                // Guide 12.7: widen the carry/borrow check before adding the input bit.
                match (primitive, flag) {
                    (VectorVcc::Select, false) => format!("{bit} != 0u ? {right} : {left}"),
                    (VectorVcc::AddCarry, false) => format!("{left} + {right} + {bit}"),
                    (VectorVcc::AddCarry, true) => {
                        format!("uint((ulong({left}) + ulong({right}) + {bit}) >> 32u)")
                    }
                    (VectorVcc::SubtractBorrow, false) => format!("{left} - {right} - {bit}"),
                    (VectorVcc::SubtractBorrow, true) => {
                        format!("uint(ulong({right}) + {bit} > ulong({left}))")
                    }
                    _ => unreachable!("not a VCC arithmetic operation"),
                }
            }
            Self::Reuse(source) => name(source).into_owned(),
            Self::ImageLoad {
                x,
                y,
                mip,
                component,
                ..
            } => {
                let channel = ["r", "g", "b", "a"][usize::from(component)];
                let (x, y, mip) = (name(x), name(y), name(mip));
                format!(
                    "((({mip} < tex0.get_num_mip_levels()) && ({x} < tex0.get_width({mip})) && ({y} < tex0.get_height({mip}))) ? as_type<uint>(tex0.read(uint2({x}, {y}), {mip}).{channel}) : 0u)"
                )
            }
            Self::ImageGetResInfo { mip, component } => {
                let mip = name(mip);
                let valid = format!("({mip} < tex0.get_num_mip_levels())");
                let value = match component {
                    0 => format!("tex0.get_width({mip})"),
                    1 => format!("tex0.get_height({mip})"),
                    2 => "1u".to_string(),
                    3 => "tex0.get_num_mip_levels()".to_string(),
                    _ => unreachable!("resource-information component"),
                };
                format!("(({valid}) ? {value} : 0u)")
            }
            Self::Sample {
                u,
                v,
                lod,
                component,
                ..
            } => {
                let channel = ["r", "g", "b", "a"][usize::from(component)];
                format!(
                    "as_type<uint>(tex0.sample(samp0, float2(as_type<float>({}), as_type<float>({})), level(as_type<float>({}))).{channel})",
                    name(u),
                    name(v),
                    name(lod),
                )
            }
            Self::SampleD {
                u, v, component, ..
            } => {
                let channel = ["r", "g", "b", "a"][usize::from(component)];
                format!(
                    "as_type<uint>(tex0.sample(samp0, float2(as_type<float>({}), as_type<float>({})), level(float(sample_d_safe_mip))).{channel})",
                    name(u),
                    name(v),
                )
            }
            Self::Gather4 {
                u,
                v,
                component,
                gather_index,
                ..
            } => {
                let channel = ["x", "y", "z", "w"][usize::from(component)];
                let element = ["x", "y", "z", "w"][usize::from(gather_index)];
                format!(
                    "as_type<uint>(tex0.gather(samp0, float2(as_type<float>({}), as_type<float>({})), int2(0), component::{channel}).{element})",
                    name(u),
                    name(v),
                )
            }
            Self::ScalarTest {
                relation,
                signed,
                left,
                right,
            } => {
                let (left, right) = (name(left), name(right));
                let test = relation_expression(relation, signed, &left, &right);
                format!("({test}) ? 1u : 0u")
            }
            Self::Store { .. }
            | Self::DsWrite { .. }
            | Self::DsWrite2 { .. }
            | Self::DsRead { .. }
            | Self::DsPermute { .. }
            | Self::DsAtomic { .. }
            | Self::DsBarrier
            | Self::ScalarBranch { .. }
            | Self::CarryMask { .. }
            | Self::LaneMask { .. }
            | Self::RuntimeElse { .. }
            | Self::RuntimeBranch { .. }
            | Self::ImageStore { .. }
            | Self::ImageStoreBarrier => unreachable!("not a per-thread expression"),
        }
    }

    /// Like [`Self::expression`], but a legacy multiply whose operands the
    /// caller proves finite (the compute compiler's `finite_f32_values`)
    /// drops the corresponding zero test(s) exactly as a finite literal
    /// operand does. Every other operation delegates unchanged, so callers
    /// without SSA-level facts keep the previous text byte for byte.
    fn expression_with_finite_facts(
        self,
        name: &dyn Fn(Value) -> Name,
        index: &str,
        lane: &str,
        finite: &dyn Fn(Value) -> bool,
    ) -> String {
        match self {
            Self::Binary(Binary::Vector(VectorBinary::MulLegacyF32), left, right) => {
                let (left_finite, right_finite) = (finite(left), finite(right));
                let (left, right) = (name(left), name(right));
                legacy_multiply_expression_with_facts(&left, &right, left_finite, right_finite)
            }
            _ => self.expression(name, index, lane),
        }
    }
}

/// The MSL operator of a relation; `None` for F and T, which read no operand.
fn relation_symbol(relation: CompareRelation) -> Option<&'static str> {
    Some(match relation {
        CompareRelation::Less => "<",
        CompareRelation::Equal => "==",
        CompareRelation::LessOrEqual => "<=",
        CompareRelation::Greater => ">",
        CompareRelation::NotEqual => "!=",
        CompareRelation::GreaterOrEqual => ">=",
        // F and T read no operand; the float-only relations (#786) have no
        // single MSL operator and are lowered by `float_compare_expression`.
        CompareRelation::False
        | CompareRelation::True
        | CompareRelation::Ordered
        | CompareRelation::Unordered
        | CompareRelation::NotGreaterOrEqual
        | CompareRelation::NotLessOrGreater
        | CompareRelation::NotGreater
        | CompareRelation::NotLessOrEqual
        | CompareRelation::NotEqualOrUnordered
        | CompareRelation::NotLess => return None,
    })
}

/// A VOPC binary32 compare (#786) on the raw `uint` bits, with no float
/// arithmetic, so the result cannot depend on the Metal math mode: a NaN is an
/// exponent of all ones with a nonzero fraction (quiet or signalling), and an
/// ordered pair compares through a key that maps the binary32 order onto
/// unsigned order with both zeros mapped to one key (+0 == -0).
fn float_compare_expression(relation: CompareRelation, left: &str, right: &str) -> String {
    let nan = |v: &str| format!("(({v} & 0x7fffffffu) > 0x7f800000u)");
    let key = |v: &str| {
        format!(
            "((({v} << 1u) == 0u) ? 0x80000000u : ((({v} & 0x80000000u) != 0u) ? ~{v} : ({v} | 0x80000000u)))"
        )
    };
    let ordered = format!("!({} || {})", nan(left), nan(right));
    let holds = |symbol: &str| format!("({ordered} && {} {symbol} {})", key(left), key(right));
    match relation {
        CompareRelation::False => "false".to_string(),
        CompareRelation::True => "true".to_string(),
        CompareRelation::Less => holds("<"),
        CompareRelation::Equal => holds("=="),
        CompareRelation::LessOrEqual => holds("<="),
        CompareRelation::Greater => holds(">"),
        // LG: S0 < S1 || S0 > S1, false on unordered operands.
        CompareRelation::NotEqual => holds("!="),
        CompareRelation::GreaterOrEqual => holds(">="),
        CompareRelation::Ordered => format!("({ordered})"),
        CompareRelation::Unordered => format!("!({ordered})"),
        CompareRelation::NotGreaterOrEqual => format!("!{}", holds(">=")),
        CompareRelation::NotLessOrGreater => format!("!{}", holds("!=")),
        CompareRelation::NotGreater => format!("!{}", holds(">")),
        CompareRelation::NotLessOrEqual => format!("!{}", holds("<=")),
        CompareRelation::NotEqualOrUnordered => format!("!{}", holds("==")),
        CompareRelation::NotLess => format!("!{}", holds("<")),
    }
}

/// A 32-bit integer relation.
fn relation_expression(relation: CompareRelation, signed: bool, left: &str, right: &str) -> String {
    match relation_symbol(relation) {
        None => (relation == CompareRelation::True).to_string(),
        Some(symbol) if signed => {
            format!("as_type<int>({left}) {symbol} as_type<int>({right})")
        }
        Some(symbol) => format!("{left} {symbol} {right}"),
    }
}

fn compare_expression(op: VectorCompareOp, left: &str, right: &str) -> String {
    if op.semantics().signedness == Signedness::Float {
        return float_compare_expression(op.relation(), left, right);
    }
    let Some(symbol) = relation_symbol(op.relation()) else {
        return (op.relation() == CompareRelation::True).to_string();
    };
    if op.semantics().width == 16 {
        // Guide §§6.2, 6.2.5 and 6.8: the e32 form reads the low half.
        let half = |value| {
            if op.signed() {
                format!("as_type<short>(ushort({value}))")
            } else {
                format!("ushort({value})")
            }
        };
        format!("{} {symbol} {}", half(left), half(right))
    } else if op.signed() && op.semantics().width == 64 {
        format!("as_type<long>({left}) {symbol} as_type<long>({right})")
    } else if op.semantics().width == 64 {
        format!("{left} {symbol} {right}")
    } else {
        relation_expression(op.relation(), op.signed(), left, right)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Binary {
    /// A registry VOP2 integer or binary32 operation (or a VOP3 integer
    /// encoding), lowered by its typed template.
    Vector(VectorBinary),
}

impl Binary {
    fn operator(self) -> (&'static str, &'static str) {
        match self {
            // The graphics path prints binary32 values with these symbols.
            Self::Vector(VectorBinary::AddF32) => ("add.f32", "+"),
            Self::Vector(VectorBinary::SubF32) => ("sub.f32", "-"),
            Self::Vector(VectorBinary::MulF32) => ("mul.f32", "*"),
            Self::Vector(VectorBinary::MulLegacyF32) => ("mul_legacy.f32", "*"),
            Self::Vector(operation) => (
                match operation {
                    VectorBinary::Add => "add.u32",
                    VectorBinary::Sub => "sub.u32",
                    VectorBinary::Xnor => "xnor.b32",
                    VectorBinary::MinSigned => "min.i32",
                    VectorBinary::MinUnsigned => "min.u32",
                    VectorBinary::MaxSigned => "max.i32",
                    VectorBinary::MaxUnsigned => "max.u32",
                    VectorBinary::Mul24Signed => "mul24.i32",
                    VectorBinary::Mul24Unsigned => "mul24.u32",
                    VectorBinary::MulHi24Signed => "mulhi24.i32",
                    VectorBinary::MulHi24Unsigned => "mulhi24.u32",
                    VectorBinary::MulUnsigned => "mul.u32",
                    VectorBinary::MulHiUnsigned => "mulhi.u32",
                    VectorBinary::MulHiSigned => "mulhi.i32",
                    VectorBinary::And => "and.b32",
                    VectorBinary::Or => "or.b32",
                    VectorBinary::Xor => "xor.b32",
                    VectorBinary::ShiftLeft => "lshl.b32",
                    VectorBinary::ShiftRight => "lshr.b32",
                    VectorBinary::ArithmeticShiftRight => "ashr.i32",
                    VectorBinary::MinF32 => "min.f32",
                    VectorBinary::MaxF32 => "max.f32",
                    VectorBinary::AddF16 => "add.f16",
                    VectorBinary::SubF16 => "sub.f16",
                    VectorBinary::MulF16 => "mul.f16",
                    VectorBinary::MinF16 => "min.f16",
                    VectorBinary::MaxF16 => "max.f16",
                    VectorBinary::FmacF16 => "fmac.f16",
                    VectorBinary::CvtPkrtzF16F32 => "cvt.pkrtz.f16.f32",
                    VectorBinary::PackB32F16 => "pack.b32.f16",
                    VectorBinary::LdexpF16 => "ldexp.f16",
                    VectorBinary::AddF32
                    | VectorBinary::SubF32
                    | VectorBinary::MulF32
                    | VectorBinary::MulLegacyF32 => {
                        unreachable!("binary32 arithmetic has a symbol")
                    }
                },
                "",
            ),
        }
    }
}

/// The MSL template of each per-lane registry operation. Integer arithmetic is
/// on `uint` (wrapping); signed forms reinterpret with `as_type`, and the
/// 24-bit forms sign-extend bit 23 with a shift pair or mask to 24 bits first.
/// The MSL expression of a one-source vector operation on the raw dword bits.
///
/// The compute and graphics emitters share this builder so the VOP1 unary
/// semantics have a single implementation; callers keep the value in a dword
/// slot and reinterpret it with `as_type` when a floating-point result is
/// needed.
pub(crate) fn unary_expression(operation: VectorUnary, src: &str) -> String {
    // AMD guide 12.8: all three scans return -1 if no bit matches.
    match operation {
        VectorUnary::Not => format!("~{src}"),
        VectorUnary::ReverseBits => format!("reverse_bits({src})"),
        VectorUnary::FindHighUnsigned => {
            format!("{src} == 0u ? 0xffffffffu : clz({src})")
        }
        VectorUnary::FindLow => format!("{src} == 0u ? 0xffffffffu : ctz({src})"),
        VectorUnary::FindHighSigned => format!(
            "({src} == 0u || {src} == 0xffffffffu) ? 0xffffffffu : clz({src} ^ (0u - ({src} >> 31u)))"
        ),
        VectorUnary::TruncateF32
        | VectorUnary::CeilingF32
        | VectorUnary::RoundNearestEvenF32
        | VectorUnary::FloorF32 => float_rounding_expression(operation, src),
        VectorUnary::ConvertI32ToF32
        | VectorUnary::ConvertU32ToF32
        | VectorUnary::ConvertUbyte0ToF32
        | VectorUnary::ConvertUbyte1ToF32
        | VectorUnary::ConvertUbyte2ToF32
        | VectorUnary::ConvertUbyte3ToF32 => int_to_f32_expression(operation, src),
        VectorUnary::ConvertF16ToF32 => format!("xenora_f16_to_f32({src})"),
        VectorUnary::ConvertF32ToF16 => format!("xenora_f32_to_f16({src})"),
        VectorUnary::ConvertU16ToF16 => format!("xenora_u16_to_f16({src})"),
        VectorUnary::ConvertI16ToF16 => format!("xenora_i16_to_f16({src})"),
        VectorUnary::ConvertF16ToU16 => format!("xenora_f16_to_u16({src})"),
        VectorUnary::ConvertF16ToI16 => format!("xenora_f16_to_i16({src})"),
        VectorUnary::ConvertF32ToU32 => format!("xenora_f32_to_u32({src})"),
        VectorUnary::ConvertF32ToI32 => format!("xenora_f32_to_i32({src})"),
        VectorUnary::ConvertRpiF32ToI32 => format!(
            "xenora_f32_to_i32({})",
            float_rounding_expression(VectorUnary::ConvertRpiF32ToI32, src)
        ),
        VectorUnary::ConvertFlrF32ToI32 => format!(
            "xenora_f32_to_i32({})",
            float_rounding_expression(VectorUnary::FloorF32, src)
        ),
        VectorUnary::ConvertI4ToF32 => format!("xenora_i4_to_f32({src})"),
        VectorUnary::TruncateF16 => format!("xenora_f16_integral({src}, 0u)"),
        VectorUnary::FloorF16 => format!("xenora_f16_integral({src}, 1u)"),
        VectorUnary::CeilingF16 => format!("xenora_f16_integral({src}, 2u)"),
        VectorUnary::RoundNearestEvenF16 => format!("xenora_f16_integral({src}, 3u)"),
        VectorUnary::SatPackU8I16 => format!(
            "(uint(as_type<uchar>(char(clamp(int(as_type<short>(ushort({src} & 0xffffu))), -128, 127)))) | (uint(as_type<uchar>(char(clamp(int(as_type<short>(ushort({src} >> 16u))), -128, 127)))) << 8u))"
        ),
        VectorUnary::FractF16 => format!("xenora_f16_fract({src})"),
        VectorUnary::FrexpMantF16 => format!("xenora_f16_frexp_mant({src})"),
        VectorUnary::FrexpExpI16F16 => format!("xenora_f16_frexp_exp({src})"),
        VectorUnary::FractF32 => format!("xenora_f32_fract({src})"),
        VectorUnary::FrexpMantF32 => format!("xenora_f32_frexp_mant({src})"),
        VectorUnary::FrexpExpI32F32 => format!("xenora_f32_frexp_exp({src})"),
    }
}

pub(crate) fn vector_expression(operation: VectorBinary, left: &str, right: &str) -> String {
    let f16 = |value: &str| format!("(({value}) & 0xffffu)");
    match operation {
        VectorBinary::AddF16 => {
            return format!("xenora_f16_add({}, {})", f16(left), f16(right));
        }
        VectorBinary::SubF16 => {
            return format!("xenora_f16_add({}, ({}) ^ 0x8000u)", f16(left), f16(right));
        }
        VectorBinary::MulF16 => {
            return format!("xenora_f16_mul({}, {})", f16(left), f16(right));
        }
        VectorBinary::MinF16 => {
            return format!("xenora_f16_min({}, {})", f16(left), f16(right));
        }
        VectorBinary::MaxF16 => {
            return format!("xenora_f16_max({}, {})", f16(left), f16(right));
        }
        VectorBinary::CvtPkrtzF16F32 => {
            return format!("xenora_pkrtz_f16({left}, {right})");
        }
        VectorBinary::PackB32F16 => {
            return format!("(({left}) & 0xffffu) | ((({right}) & 0xffffu) << 16u)");
        }
        VectorBinary::LdexpF16 => {
            return format!("xenora_f16_ldexp(({left}) & 0xffffu, ({right}) & 0xffffu)");
        }
        _ => {}
    }
    let int = |value: &str| format!("as_type<int>({value})");
    let i24 = |value: &str| format!("(as_type<int>({value} << 8u) >> 8)");
    let u24 = |value: &str| format!("({value} & 0x00ffffffu)");
    match operation {
        VectorBinary::AddF16
        | VectorBinary::SubF16
        | VectorBinary::MulF16
        | VectorBinary::MinF16
        | VectorBinary::MaxF16
        | VectorBinary::FmacF16
        | VectorBinary::CvtPkrtzF16F32
        | VectorBinary::PackB32F16
        | VectorBinary::LdexpF16 => unreachable!("binary16 operations are handled above"),
        VectorBinary::Add => format!("{left} + {right}"),
        VectorBinary::Sub => format!("{left} - {right}"),
        VectorBinary::Xnor => format!("~({left} ^ {right})"),
        VectorBinary::MinSigned => format!("as_type<uint>(min({}, {}))", int(left), int(right)),
        VectorBinary::MinUnsigned => format!("min({left}, {right})"),
        VectorBinary::MaxSigned => format!("as_type<uint>(max({}, {}))", int(left), int(right)),
        VectorBinary::MaxUnsigned => format!("max({left}, {right})"),
        // The low 32 bits of a product do not depend on signedness, so the
        // sign-extended factors multiply as wrapping uint.
        VectorBinary::Mul24Signed => format!(
            "as_type<uint>({}) * as_type<uint>({})",
            i24(left),
            i24(right)
        ),
        VectorBinary::Mul24Unsigned => format!("{} * {}", u24(left), u24(right)),
        VectorBinary::MulHi24Signed => {
            format!("as_type<uint>(mulhi({}, {}))", i24(left), i24(right))
        }
        VectorBinary::MulHi24Unsigned => format!("mulhi({}, {})", u24(left), u24(right)),
        VectorBinary::MulUnsigned => format!("{left} * {right}"),
        VectorBinary::MulHiUnsigned => format!("mulhi({left}, {right})"),
        VectorBinary::MulHiSigned => {
            format!("as_type<uint>(mulhi({}, {}))", int(left), int(right))
        }
        VectorBinary::And => format!("{left} & {right}"),
        VectorBinary::Or => format!("{left} | {right}"),
        VectorBinary::Xor => format!("{left} ^ {right}"),
        // MSL leaves shifts by 32 or more undefined; the guide reads S0[4:0].
        VectorBinary::ShiftLeft => format!("{left} << ({right} & 31u)"),
        VectorBinary::ShiftRight => format!("{left} >> ({right} & 31u)"),
        VectorBinary::ArithmeticShiftRight => {
            format!("as_type<uint>(as_type<int>({left}) >> ({right} & 31u))")
        }
        // Guide 12.7 page 131: IEEE binary32 arithmetic, rounded to nearest
        // even. The kernel turns off contraction and reassociation, and the
        // library is built in safe math mode. Metal flushes subnormal inputs
        // and results, which the interpreters refuse (vector-binary-f32.md).
        VectorBinary::AddF32 => float_arithmetic(left, "+", right),
        VectorBinary::SubF32 => float_arithmetic(left, "-", right),
        VectorBinary::MulF32 => float_arithmetic(left, "*", right),
        VectorBinary::MulLegacyF32 => legacy_multiply_expression(left, right),
        VectorBinary::MinF32 => float_select_expression(true, left, right),
        VectorBinary::MaxF32 => float_select_expression(false, left, right),
    }
}

/// One 16-bit lane of a dword operand: the low half, or the high half moved
/// down. The shift is on the unsigned word so the conversion only truncates.
fn packed_half(operand: &str, high: bool) -> String {
    if high {
        format!("ushort({operand} >> 16u)")
    } else {
        format!("ushort({operand})")
    }
}

/// The IR mnemonic of a packed operation (guide 12.10 naming).
fn packed_ir_name(operation: VectorPacked) -> &'static str {
    match operation {
        VectorPacked::AddU16 => "add.u16",
        VectorPacked::AddI16 => "add.i16",
        VectorPacked::SubU16 => "sub.u16",
        VectorPacked::SubI16 => "sub.i16",
        VectorPacked::MultiplyLowU16 => "mul_lo.u16",
        VectorPacked::MultiplyAddI16 => "mad.i16",
        VectorPacked::MultiplyAddU16 => "mad.u16",
        VectorPacked::MinU16 => "min.u16",
        VectorPacked::MinI16 => "min.i16",
        VectorPacked::MaxU16 => "max.u16",
        VectorPacked::MaxI16 => "max.i16",
        VectorPacked::ShiftLeftB16 => "lshlrev.b16",
        VectorPacked::ShiftRightB16 => "lshrrev.b16",
        VectorPacked::ArithmeticShiftRightI16 => "ashrrev.i16",
        VectorPacked::Dot2I16 => "dot2.i16",
        VectorPacked::Dot2U16 => "dot2.u16",
        VectorPacked::Dot4I8 => "dot4.i8",
        VectorPacked::Dot4U8 => "dot4.u8",
        VectorPacked::Dot8I4 => "dot8.i4",
        VectorPacked::Dot8U4 => "dot8.u4",
        VectorPacked::AddF16 => "add.f16",
        VectorPacked::MulF16 => "mul.f16",
        VectorPacked::MinF16 => "min.f16",
        VectorPacked::MaxF16 => "max.f16",
        VectorPacked::FmaF16 => "fma.f16",
    }
}

/// The extra IR text of a packed binary16 negate modifier pair, or nothing
/// when both masks are clear.
fn packed_neg_suffix(low_neg: u8, high_neg: u8) -> String {
    let mut suffix = String::new();
    if low_neg != 0 {
        suffix.push_str(&format!(" neg_lo={low_neg}"));
    }
    if high_neg != 0 {
        suffix.push_str(&format!(" neg_hi={high_neg}"));
    }
    suffix
}

/// The IR text of the non-default VOP3P selection and clamp fields.
fn packed_select_ir_suffix(select: PackedSelect) -> String {
    let mut suffix = String::new();
    if select.low != 0 {
        suffix.push_str(&format!(" sel_lo={}", select.low));
    }
    if select.high != 0b111 {
        suffix.push_str(&format!(" sel_hi={}", select.high));
    }
    if select.clamp {
        suffix.push_str(" clamp");
    }
    suffix
}

/// MSL helper suffix of a packed binary16 form (guide 12.10, page 164).
fn f16_helper_name(operation: VectorPacked) -> &'static str {
    match operation {
        VectorPacked::AddF16 => "add",
        VectorPacked::MulF16 => "mul",
        VectorPacked::MinF16 => "min",
        VectorPacked::MaxF16 => "max",
        VectorPacked::FmaF16 => "fma",
        _ => unreachable!("only the packed binary16 forms use the binary16 template"),
    }
}

/// MSL helper suffix of a dot product (guide 12.10, printed pages 164-165).
pub(crate) fn dot_helper_name(operation: VectorPacked) -> &'static str {
    match operation {
        VectorPacked::Dot2I16 => "dot2_i16",
        VectorPacked::Dot2U16 => "dot2_u16",
        VectorPacked::Dot4I8 => "dot4_i8",
        VectorPacked::Dot4U8 => "dot4_u8",
        VectorPacked::Dot8I4 => "dot8_i4",
        VectorPacked::Dot8U4 => "dot8_u4",
        _ => unreachable!("only the six dot products use the dot template"),
    }
}

/// The MSL expression of a two-source VOP3P packed operation on the raw dword
/// words, honouring the OP_SEL/OP_SEL_HI half selection and CLAMP.
///
/// Every half is computed on `ushort` or a wider integer, so the 16-bit
/// results wrap at 16 bits unless CLAMP is set, in which case the integer
/// add and subtract forms saturate to their signed or unsigned range (guide
/// 6.5, printed page 48). The shifts read the low-half count from S0[3:0] and
/// the high-half count from S0[19:16] of the selected count half.
pub(crate) fn packed_expression(
    operation: VectorPacked,
    left: &str,
    right: &str,
    select: PackedSelect,
) -> String {
    let half = |high: bool| {
        let mask = if high { select.high } else { select.low };
        let first = packed_half(left, mask & 1 != 0);
        let second = packed_half(right, (mask >> 1) & 1 != 0);
        match operation {
            VectorPacked::AddI16 => {
                if select.clamp {
                    format!(
                        "xenora_sat_i16(int(as_type<short>(ushort({first}))) + int(as_type<short>(ushort({second}))))"
                    )
                } else {
                    format!("ushort({first} + {second})")
                }
            }
            VectorPacked::AddU16 => {
                if select.clamp {
                    format!("xenora_sat_u16(ulong({first}) + ulong({second}))")
                } else {
                    format!("ushort({first} + {second})")
                }
            }
            VectorPacked::SubI16 => {
                if select.clamp {
                    format!(
                        "xenora_sat_i16(int(as_type<short>(ushort({first}))) - int(as_type<short>(ushort({second}))))"
                    )
                } else {
                    format!("ushort({first} - {second})")
                }
            }
            VectorPacked::SubU16 => {
                if select.clamp {
                    format!("xenora_sat_u16_signed(long({first}) - long({second}))")
                } else {
                    format!("ushort({first} - {second})")
                }
            }
            VectorPacked::MultiplyLowU16 => {
                format!("ushort(uint({first}) * uint({second}))")
            }
            // Guide 12.10: MIN keeps S0 on a strict compare, MAX keeps S0 when
            // S0 >= S1. The operands are 16-bit integers, so equal halves have
            // identical bits and the tie direction only matters as documentation.
            VectorPacked::MinU16 => format!("({first} < {second} ? {first} : {second})"),
            VectorPacked::MaxU16 => format!("({first} >= {second} ? {first} : {second})"),
            VectorPacked::MinI16 => {
                format!("as_type<short>({first}) < as_type<short>({second}) ? {first} : {second}")
            }
            VectorPacked::MaxI16 => {
                format!("as_type<short>({first}) >= as_type<short>({second}) ? {first} : {second}")
            }
            VectorPacked::ShiftLeftB16 => format!("ushort(uint({second}) << ({first} & 0xfu))"),
            VectorPacked::ShiftRightB16 => format!("ushort(uint({second}) >> ({first} & 0xfu))"),
            VectorPacked::ArithmeticShiftRightI16 => {
                format!("ushort(as_type<short>({second}) >> ({first} & 0xfu))")
            }
            VectorPacked::MultiplyAddI16
            | VectorPacked::MultiplyAddU16
            | VectorPacked::Dot2I16
            | VectorPacked::Dot2U16
            | VectorPacked::Dot4I8
            | VectorPacked::Dot4U8
            | VectorPacked::Dot8I4
            | VectorPacked::Dot8U4
            | VectorPacked::FmaF16
            | VectorPacked::AddF16
            | VectorPacked::MulF16
            | VectorPacked::MinF16
            | VectorPacked::MaxF16 => {
                unreachable!("this operation has a dedicated three-source or binary16 template")
            }
        }
    };
    format!("(uint({}) | (uint({}) << 16u))", half(false), half(true))
}

/// The MSL expression of a VOP3P packed multiply-add, honouring OP_SEL and
/// CLAMP. The product and the sum wrap at 16 bits, or saturate to the signed or
/// unsigned 16-bit range when CLAMP is set.
pub(crate) fn packed_mad_expression(
    operation: VectorPacked,
    first: &str,
    second: &str,
    third: &str,
    select: PackedSelect,
) -> String {
    debug_assert!(operation.is_multiply_add());
    let signed = matches!(operation, VectorPacked::MultiplyAddI16);
    let half = |high: bool| {
        let mask = if high { select.high } else { select.low };
        let a = packed_half(first, mask & 1 != 0);
        let b = packed_half(second, (mask >> 1) & 1 != 0);
        let c = packed_half(third, (mask >> 2) & 1 != 0);
        if select.clamp {
            if signed {
                format!(
                    "xenora_sat_i16(int(as_type<short>(ushort({a}))) * int(as_type<short>(ushort({b}))) + int(as_type<short>(ushort({c}))))"
                )
            } else {
                format!("xenora_sat_u16(ulong({a}) * ulong({b}) + ulong({c}))")
            }
        } else {
            format!("ushort(uint({a}) * uint({b}) + uint({c}))")
        }
    };
    format!("(uint({}) | (uint({}) << 16u))", half(false), half(true))
}

fn float_arithmetic(left: &str, symbol: &str, right: &str) -> String {
    format!("as_type<uint>(as_type<float>({left}) {symbol} as_type<float>({right}))")
}

/// Guide 12.7 page 131 V_MUL_LEGACY_F32: the DX9 rule makes zero times any
/// operand zero, so a zero input wins even against NaN or infinity. The guide
/// does not pin the exact zero sign; the lowering keeps the multiplication
/// sign bit, and the independent tests do not treat that sign as specified.
///
/// The dual mask test differs from a plain multiply exactly when one operand
/// is zero and the other is infinite or NaN, which proves three sound
/// elisions. Both operands finite: plain multiply, because a zero times a
/// finite operand is the same signed zero the mask test forces. One operand
/// finite: keep only that operand's test, because when it is nonzero a zero
/// other operand still yields that signed zero from the plain product;
/// keeping only the unproven operand's test would be unsound (zero times
/// NaN must stay zero). Neither proven: the dual test, unchanged.
///
/// Operands reach this layer as MSL expression strings, so the only sound
/// finiteness proof available here is a literal with a non-all-ones
/// exponent (`finite_f32_literal_bits`); SSA names carry no definition here.
/// The compute compiler supplies SSA-level proofs through
/// [`legacy_multiply_expression_with_facts`] instead of literal text; both
/// entries share the one implementation below.
fn legacy_multiply_expression(left: &str, right: &str) -> String {
    legacy_multiply_expression_with_facts(
        left,
        right,
        finite_f32_literal_bits(left).is_some(),
        finite_f32_literal_bits(right).is_some(),
    )
}

/// [`legacy_multiply_expression`] with caller-proven operand finiteness: a
/// proven-finite operand selects the same arm as a finite literal, and an
/// unproven operand keeps its test. When neither operand is proven the
/// result is the dual-test form, byte for byte.
fn legacy_multiply_expression_with_facts(
    left: &str,
    right: &str,
    left_finite: bool,
    right_finite: bool,
) -> String {
    let product = float_arithmetic(left, "*", right);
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

/// The bits of `value` when it is exactly a generated `0x........u` uint
/// literal naming a finite binary32 (exponent not all ones), optionally
/// under identity parentheses or `as_type<uint>(...)` wraps. Anything else
/// (SSA names, compound expressions) returns `None`: no finiteness proof is
/// attempted on derived-value expression text.
fn finite_f32_literal_bits(value: &str) -> Option<u32> {
    let mut inner = value;
    loop {
        if inner.len() >= 2 && inner.starts_with('(') && inner.ends_with(')') {
            inner = &inner[1..inner.len() - 1];
        } else if let Some(rest) = inner
            .strip_prefix("as_type<uint>(")
            .and_then(|rest| rest.strip_suffix(')'))
        {
            inner = rest;
        } else {
            break;
        }
    }
    let hex = inner.strip_prefix("0x")?.strip_suffix('u')?;
    if hex.len() != 8 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let bits = u32::from_str_radix(hex, 16).ok()?;
    finite_f32_bits(bits).then_some(bits)
}

/// Whether a dword's bits name a finite binary32 (exponent not all ones).
fn finite_f32_bits(bits: u32) -> bool {
    bits & 0x7f80_0000 != 0x7f80_0000
}

/// Guide 12.7 V_MIN_F32 (page 132) and V_MAX_F32 (page 133) on the register
/// bits, with no Metal float operation (`fmin` and `fmax` differ on signed
/// zeros): a NaN operand gives the other operand (S1 when both are NaN; the
/// interpreters refuse signalling NaNs), a +0/-0 pair gives -0 for MIN and +0
/// for MAX, and otherwise the sign-magnitude words are compared as ordered
/// keys (S0 < S1 ? S0 : S1, or S0 >= S1 ? S0 : S1).
fn float_select_expression(minimum: bool, left: &str, right: &str) -> String {
    let nan = |value: &str| format!("({value} & 0x7fffffffu) > 0x7f800000u");
    let key = |value: &str| {
        format!("({value} ^ (as_type<uint>(as_type<int>({value}) >> 31) | 0x80000000u))")
    };
    let (zeros, order) = if minimum {
        (format!("{left} | {right}"), "<")
    } else {
        (format!("{left} & {right}"), ">=")
    };
    format!(
        "{} ? {right} : {} ? {left} : (({left} | {right}) & 0x7fffffffu) == 0u ? ({zeros}) : {} {order} {} ? {left} : {right}",
        nan(left),
        nan(right),
        key(left),
        key(right)
    )
}
