// Each bit is either known zero, known one or unconstrained.
#[derive(Clone, Copy)]
struct KnownBits {
    zero: u32,
    one: u32,
    values: Option<[u32; 2]>,
}

impl KnownBits {
    const UNKNOWN: Self = Self {
        zero: 0,
        one: 0,
        values: None,
    };

    fn constant(value: u32) -> Self {
        Self {
            zero: !value,
            one: value,
            values: Some([value; 2]),
        }
    }

    fn and(self, other: Self) -> Self {
        Self {
            zero: self.zero | other.zero,
            one: self.one & other.one,
            values: None,
        }
    }

    fn or(self, other: Self) -> Self {
        Self {
            zero: self.zero & other.zero,
            one: self.one | other.one,
            values: None,
        }
    }

    fn xor(self, other: Self) -> Self {
        Self {
            zero: (self.zero & other.zero) | (self.one & other.one),
            one: (self.zero & other.one) | (self.one & other.zero),
            values: None,
        }
    }
}

/// Conservative wave-uniformity proof for values in the lifted operation stream.
/// A value is uniform only when it is a constant, a wave mask, or pure arithmetic
/// of other proven-uniform values. Memory, lane identity and lane merges are
/// intentionally non-uniform even when a particular fixture happens to load the
/// same bits in every lane.
fn wave_uniform_values(operations: &[(usize, Op)]) -> Vec<bool> {
    let mut uniform = Vec::with_capacity(operations.len());
    let mut scratch: Vec<Value> = Vec::with_capacity(4);
    for operation in operations.iter().map(|(_, operation)| *operation) {
        uniform.push(match operation {
            Op::Constant(_) | Op::LaneMask { .. } | Op::CarryMask { .. } => true,
            Op::Load(_)
            | Op::LaneIndex
            | Op::BufferLoad { .. }
            | Op::BufferStore { .. }
            | Op::TypedBufferLoad { .. }
            | Op::TypedBufferStore { .. }
            | Op::BufferAtomicAdd { .. }
            | Op::BufferAtomicCmpSwap { .. }
            | Op::FlatLoad { .. }
            | Op::FlatStore { .. }
            | Op::ScratchLoad { .. }
            | Op::ScratchStore { .. }
            | Op::MergeLanes { .. }
            | Op::MergeRuntime { .. }
            | Op::VccArithmetic { .. }
            | Op::DsRead { .. }
            | Op::DsAtomic { returns: true, .. } => false,
            _ => {
                scratch.clear();
                operation.operands_into(&mut scratch);
                scratch.iter().all(|value| uniform[value.0])
            },
        });
    }
    uniform
}

/// Per-value proof that a dword's bits are always a finite binary32: the
/// exponent field is never all ones, whatever the inputs. Single forward
/// pass (operands precede their uses in the lifted stream); an operand
/// outside the proven prefix counts as unproven.
///
/// Sound productions and preservations only; every rule is a statement
/// about the exponent field of the result bits:
/// - a finite constant, and integer-to-binary32 conversions (the result
///   exponent is built from the magnitude's bit length and stays far
///   below all ones);
/// - a reuse of a finite value, and the binary32 rounding forms, which
///   pass a magnitude of at least 2^23 through unchanged and otherwise
///   round inside the same or the next binade, far below 0xff;
/// - `and` with a finite operand on either side: the result exponent can
///   be all ones only if both operand exponents are, so one finite side
///   suffices (this is the ABS input modifier the lifter emits as
///   `and x, 0x7fffffff`, whose mask alone is not finite);
/// - `or`/`xor` with a constant whose exponent bits are zero (the NEG
///   input modifier `xor x, 0x80000000`) of a finite value: the exponent
///   passes through unchanged;
/// - minimum/maximum/median and per-lane selects, whose result is always
///   one of their operands (the zero-pair cases of the float forms yield
///   a signed zero, also finite): finite when every operand is;
/// - scalar tests, whose result is the literal 0 or 1.
///
/// Arithmetic that can overflow a finite operand (`add.f32`, `mul.f32`,
/// the legacy product itself) and every load, mask, pack and bit-twiddling
/// integer operation is unproven: its bits can name an infinity or NaN.
fn finite_f32_values(operations: &[(usize, Op)]) -> Vec<bool> {
    fn finite(facts: &[bool], value: Value) -> bool {
        facts.get(value.0).copied().unwrap_or(false)
    }

    fn zero_exponent_constant(operations: &[(usize, Op)], value: Value) -> bool {
        matches!(
            operations.get(value.0).map(|(_, operation)| *operation),
            Some(Op::Constant(bits)) if bits & 0x7f80_0000 == 0
        )
    }

    let mut facts = Vec::with_capacity(operations.len());
    for operation in operations.iter().map(|(_, operation)| *operation) {
        facts.push(match operation {
            Op::Constant(bits) => finite_f32_bits(bits),
            Op::Reuse(source) => finite(&facts, source),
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
            Op::Binary(Binary::Vector(VectorBinary::And), left, right) => {
                finite(&facts, left) || finite(&facts, right)
            }
            Op::Binary(Binary::Vector(VectorBinary::Or | VectorBinary::Xor), left, right) => {
                (finite(&facts, left) && zero_exponent_constant(operations, right))
                    || (finite(&facts, right) && zero_exponent_constant(operations, left))
            }
            Op::Binary(
                Binary::Vector(
                    VectorBinary::MinF32
                    | VectorBinary::MaxF32
                    | VectorBinary::MinSigned
                    | VectorBinary::MinUnsigned
                    | VectorBinary::MaxSigned
                    | VectorBinary::MaxUnsigned,
                ),
                left,
                right,
            ) => finite(&facts, left) && finite(&facts, right),
            Op::Ternary(
                VectorTernary::Med3F32
                | VectorTernary::Min3I32
                | VectorTernary::Min3U32
                | VectorTernary::Max3I32
                | VectorTernary::Max3U32
                | VectorTernary::Med3I32
                | VectorTernary::Med3U32,
                first,
                second,
                third,
            ) => finite(&facts, first) && finite(&facts, second) && finite(&facts, third),
            Op::MergeLanes {
                active, inactive, ..
            }
            | Op::MergeRuntime {
                active, inactive, ..
            } => finite(&facts, active) && finite(&facts, inactive),
            Op::JoinRuntime {
                fallthrough, taken, ..
            } => finite(&facts, fallthrough) && finite(&facts, taken),
            Op::VccArithmetic {
                primitive: VectorVcc::Select,
                left,
                right,
                ..
            } => finite(&facts, left) && finite(&facts, right),
            Op::ScalarTest { .. } | Op::ScalarTest64Eq { .. } | Op::ScalarBitTest { .. } => true,
            _ => false,
        });
    }
    facts
}

/// Reject biased samples unless their coordinates are provably wave-uniform.
/// That is the bounded domain in which the derivative-computed LOD is zero, so
/// the leading instruction bias can be lowered as the explicit Metal level.
fn validate_bounded_sample_operations(operations: &[(usize, Op)]) -> Result<(), CompileError> {
    // Fast path: with no biased sample the uniformity proof (and its
    // allocation) is never observable — the loop below only rejects those.
    if !operations
        .iter()
        .any(|(_, operation)| matches!(operation, Op::Sample { biased: true, .. }))
    {
        return Ok(());
    }
    let uniform = wave_uniform_values(operations);
    for (offset, operation) in operations {
        if let Op::Sample {
            u, v, biased: true, ..
        } = operation
            && (!uniform[u.0] || !uniform[v.0])
        {
            return Err(CompileError::Verify {
                offset: *offset,
                reason: "biased image sample coordinates are not statically wave-uniform",
            });
        }
    }
    Ok(())
}

/// Compiles explicitly tagged raw machine code to a synthetic Metal compute kernel.
///
/// Bind disjoint input and output word buffers according to the returned
/// compute output contract, and dispatch one invocation per input word in
/// a one-dimensional grid. Equivalent to
/// [`compile_with`] using [`CompileOptions::default`].
pub fn compile(architecture: Architecture, bytes: &[u8]) -> Result<CompiledShader, CompileError> {
    compile_with(architecture, bytes, CompileOptions::default())
}

/// Compiles like [`compile`], with optional IR passes selected by `options`.
///
/// Results are memoized by (architecture, bytes, options, lifter
/// environment) in [`cached_translation`]: the same shader bytecode is
/// routinely recompiled for many pipelines, and the translation is pure.
pub fn compile_with(
    architecture: Architecture,
    bytes: &[u8],
    options: CompileOptions,
) -> Result<CompiledShader, CompileError> {
    // Stream the inputs through the digest hasher instead of building
    // a concatenated key copy: see `TranslationCache` in lib.rs.
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(crate::translation_architecture_tag(architecture));
    hasher.update([0u8]);
    hasher.update((bytes.len() as u32).to_le_bytes());
    hasher.update(bytes);
    hasher.update([u8::from(options.fold_constants)]);
    hasher.update([u8::from(options.eliminate_common_subexpressions)]);
    push_translation_cache_env(&mut hasher);
    cached_translation(hasher.finalize().into(), || {
        compile_with_uncached(architecture, bytes, options)
    })
}

fn compile_with_uncached(
    architecture: Architecture,
    bytes: &[u8],
    options: CompileOptions,
) -> Result<CompiledShader, CompileError> {
    let decoded = decode_fixture(architecture, bytes)?;
    let operations = verified_operations(&decoded, bytes.len(), options)?;
    emit_compute(&decoded, &operations)
}

fn verified_operations(
    decoded: &[DecodedInstruction],
    code_len: usize,
    options: CompileOptions,
) -> Result<Vec<(usize, Op)>, CompileError> {
    // Cheap decode-level rejection before lifting: one texture object cannot
    // expose both Metal sample and typed-read access, so a program mixing the
    // two is refused as a whole. The post-lift check below is authoritative;
    // this one runs first so the same refusal does not pay for the lifting
    // loop or the optional folding/CSE passes.
    let mut samples = false;
    let mut typed_images = false;
    for instruction in decoded {
        match instruction.instruction {
            Instruction::ImageSampleLz { .. }
            | Instruction::ImageSampleL { .. }
            | Instruction::ImageSampleB { .. }
            | Instruction::ImageSampleD { .. }
            | Instruction::ImageGather4 { .. } => samples = true,
            Instruction::ImageLoad { .. }
            | Instruction::ImageLoadMip { .. }
            | Instruction::ImageGetResInfo { .. }
            | Instruction::ImageStore { .. }
            | Instruction::ImageStoreMip { .. } => typed_images = true,
            _ => {}
        }
        if samples && typed_images {
            return Err(CompileError::Verify {
                offset: 0,
                reason: "typed image loads cannot be mixed with texture sampling",
            });
        }
    }
    let mut operations = lift(decoded, code_len)?;
    validate_bounded_sample_operations(&operations)?;
    if options.fold_constants {
        fold_constant_ops(&mut operations);
    }
    // Fold first so a constant expression is `const.u32` before reuse. CSE does
    // not fold, and it does not turn those constants back into arithmetic.
    if options.eliminate_common_subexpressions {
        eliminate_common_subexpressions(&mut operations);
    }
    Ok(operations)
}

fn emit_compute(decoded: &[DecodedInstruction], operations: &[(usize, Op)]) -> Result<CompiledShader, CompileError> {
    // Single pass over the operation stream computing every feature flag
    // the header and helper blocks below need; previously each flag was
    // its own `operations.iter().any(...)` scan over the whole stream.
    #[derive(Default)]
    struct OpFlags {
        has_flat: bool,
        has_lane_index: bool,
        reads_grid: bool,
        samples: bool,
        image_loads: bool,
        image_stores: bool,
        uses_ds: bool,
        last_permute: Option<usize>,
        uses_scatter: bool,
        ternaries: bool,
        dots: bool,
        packed_f16: bool,
        half_conversion: bool,
        integer_to_half: bool,
        ds_add_f32: bool,
        med3_f16: bool,
        ldexp_f16: bool,
        half_binary: bool,
        pkrtz: bool,
        half_fract: bool,
        half_rounding: bool,
        f32_fract: bool,
        float_int: bool,
        saturating: bool,
        atomics: bool,
        scratch: bool,
        pragma: bool,
    }
    let mut flags = OpFlags::default();
    for (index, &(_, operation)) in operations.iter().enumerate() {
        if matches!(operation, Op::FlatLoad { .. } | Op::FlatStore { .. }) {
            flags.has_flat = true;
        }
        if matches!(operation, Op::LaneIndex) {
            flags.has_lane_index = true;
        }
        if matches!(
            operation,
            Op::LaneMask { .. }
                | Op::CarryMask { .. }
                | Op::DsPermute { .. }
                | Op::ScalarLoad { .. }
                | Op::BufferLoad { .. }
                | Op::BufferStore { .. }
                | Op::TypedBufferLoad { .. }
                | Op::TypedBufferStore { .. }
                | Op::BufferAtomicAdd { .. }
                | Op::BufferAtomicCmpSwap { .. }
                | Op::FlatLoad { .. }
                | Op::FlatStore { .. }
        ) {
            flags.reads_grid = true;
        }
        if matches!(
            operation,
            Op::Sample { .. } | Op::SampleD { .. } | Op::Gather4 { .. }
        ) {
            flags.samples = true;
        }
        if matches!(operation, Op::ImageLoad { .. } | Op::ImageGetResInfo { .. }) {
            flags.image_loads = true;
        }
        if matches!(operation, Op::ImageStore { .. }) {
            flags.image_stores = true;
        }
        if matches!(
            operation,
            Op::DsWrite { .. }
                | Op::DsWrite2 { .. }
                | Op::DsRead { .. }
                | Op::DsAtomic { .. }
                | Op::DsBarrier
        ) {
            flags.uses_ds = true;
        }
        if matches!(operation, Op::DsPermute { .. }) {
            flags.last_permute = Some(index);
        }
        if matches!(
            operation,
            Op::DsPermute {
                selection: DsLaneSelection::Indexed { scatter: true, .. },
                ..
            }
        ) {
            flags.uses_scatter = true;
        }
        if matches!(operation, Op::Ternary(_, _, _, _)) {
            flags.ternaries = true;
        }
        if matches!(operation, Op::PackedDot(..)) {
            flags.dots = true;
        }
        if matches!(operation, Op::PackedF16 { .. } | Op::PackedF16Fma { .. }) {
            flags.packed_f16 = true;
        }
        if matches!(
            operation,
            Op::Unary(
                VectorUnary::ConvertF16ToF32
                    | VectorUnary::ConvertF32ToF16
                    | VectorUnary::ConvertF16ToU16
                    | VectorUnary::ConvertF16ToI16,
                _
            )
        ) {
            flags.half_conversion = true;
        }
        if matches!(
            operation,
            Op::Unary(
                VectorUnary::ConvertU16ToF16 | VectorUnary::ConvertI16ToF16,
                _
            )
        ) {
            flags.integer_to_half = true;
        }
        if matches!(
            operation,
            Op::DsAtomic {
                kind: DsAtomicKind::AddF32,
                ..
            }
        ) {
            flags.ds_add_f32 = true;
        }
        if matches!(
            operation,
            Op::Ternary(VectorTernary::Med3F16, _, _, _)
        ) {
            flags.med3_f16 = true;
        }
        if matches!(
            operation,
            Op::Binary(Binary::Vector(operation), _, _) if operation.is_ldexp_f16()
        ) {
            flags.ldexp_f16 = true;
        }
        if match operation {
            Op::Binary(Binary::Vector(operation), _, _) => operation.is_f16(),
            Op::Ternary(
                VectorTernary::FmaF16 | VectorTernary::Min3F16 | VectorTernary::Max3F16,
                _,
                _,
                _,
            ) => true,
            _ => false,
        } {
            flags.half_binary = true;
        }
        if matches!(
            operation,
            Op::Binary(Binary::Vector(operation), _, _) if operation.is_pkrtz()
        ) {
            flags.pkrtz = true;
        }
        if matches!(
            operation,
            Op::Unary(
                VectorUnary::FractF16 | VectorUnary::FrexpMantF16 | VectorUnary::FrexpExpI16F16,
                _
            )
        ) {
            flags.half_fract = true;
        }
        if matches!(
            operation,
            Op::Unary(
                VectorUnary::TruncateF16
                    | VectorUnary::FloorF16
                    | VectorUnary::CeilingF16
                    | VectorUnary::RoundNearestEvenF16,
                _
            )
        ) {
            flags.half_rounding = true;
        }
        if matches!(
            operation,
            Op::Unary(
                VectorUnary::FractF32 | VectorUnary::FrexpMantF32 | VectorUnary::FrexpExpI32F32,
                _
            )
        ) {
            flags.f32_fract = true;
        }
        if matches!(
            operation,
            Op::Unary(
                VectorUnary::ConvertF32ToU32
                    | VectorUnary::ConvertF32ToI32
                    | VectorUnary::ConvertRpiF32ToI32
                    | VectorUnary::ConvertFlrF32ToI32
                    | VectorUnary::ConvertI4ToF32,
                _
            )
        ) {
            flags.float_int = true;
        }
        if matches!(
            operation,
            Op::Packed {
                select: PackedSelect { clamp: true, .. },
                ..
            } | Op::PackedMad {
                select: PackedSelect { clamp: true, .. },
                ..
            }
        ) {
            flags.saturating = true;
        }
        if matches!(
            operation,
            Op::BufferAtomicAdd { .. } | Op::BufferAtomicCmpSwap { .. }
        ) {
            flags.atomics = true;
        }
        if matches!(
            operation,
            Op::ScratchLoad { .. } | Op::ScratchStore { .. }
        ) {
            flags.scratch = true;
        }
        if matches!(
            operation,
            Op::Binary(
                Binary::Vector(
                    VectorBinary::AddF32
                        | VectorBinary::SubF32
                        | VectorBinary::MulF32
                        | VectorBinary::MulLegacyF32,
                ),
                _,
                _
            ) | Op::Sample { .. }
                | Op::SampleD { .. }
                | Op::Gather4 { .. }
                | Op::ImageStore { .. }
        ) {
            flags.pragma = true;
        }
    }
    let output_memory = if flags.has_flat {
        ComputeOutputMemory::FlatAperture
    } else if flags.has_lane_index {
        ComputeOutputMemory::SharedIndexed
    } else {
        ComputeOutputMemory::LaneLocal
    };
    let mut disassembly = String::with_capacity(decoded.len() * 40);
    for line in decoded {
        let _ = writeln!(disassembly, "{line}");
    }
    let mut ir = String::with_capacity(operations.len() * 48);
    let reads_grid = flags.reads_grid;
    let grid = if reads_grid {
        ",\n    uint grid [[threads_per_grid]]"
    } else {
        ""
    };
    let samples = flags.samples;
    let image_loads = flags.image_loads;
    let image_stores = flags.image_stores;
    if samples && (image_loads || image_stores) {
        // One texture object cannot expose both Metal sample and typed-read access.
        // The bounded fixtures keep the operations in separate programs.
        return Err(CompileError::Verify {
            offset: 0,
            reason: "typed image loads cannot be mixed with texture sampling",
        });
    }
    let uses_ds = flags.uses_ds;
    let last_permute = flags.last_permute;
    let uses_permute = last_permute.is_some();
    let uses_scatter = flags.uses_scatter;
    // A texture and sampler pair must precede the grid attribute, so the
    // parameter list is built in one piece instead of rewriting the signature.
    let sampled = if samples {
        "    texture2d<float, access::sample> tex0 [[texture(0)]],\n    sampler samp0 [[sampler(0)]],\n    device atomic_uint* fault [[buffer(2)]],\n"
    } else if image_stores {
        "    texture2d<float, access::read_write> tex0 [[texture(0)]],\n    device atomic_uint* fault [[buffer(2)]],\n"
    } else if image_loads {
        "    texture2d<float, access::read> tex0 [[texture(0)]],\n"
    } else {
        ""
    };
    let ternaries = flags.ternaries;
    let dots = flags.dots;
    // Helper blocks are emitted only when the operations need them, so a
    // shader that just widens binary16 does not carry the packed arithmetic and
    // packed templates.
    let packed_f16 = flags.packed_f16;
    let half_conversion = flags.half_conversion;
    let integer_to_half = flags.integer_to_half;
    let mut msl = String::with_capacity(operations.len() * 64 + 512);
    msl.push_str("#include <metal_stdlib>\nusing namespace metal;\n");
    if flags.ds_add_f32 {
        msl.push_str(include_str!("../lds_f32_add.metal"));
    }
    if ternaries {
        msl.push_str(MED3_F32_HELPERS);
    }
    if samples || image_stores {
        msl.push_str(SAMPLE_DOMAIN_HELPERS);
    }
    if image_stores {
        msl.push_str(IMAGE_STORE_HELPERS);
    }
    if dots {
        msl.push_str(DOT_HELPERS);
    }
    let med3_f16 = flags.med3_f16;
    let ldexp_f16 = flags.ldexp_f16;
    let half_binary = flags.half_binary;
    let pkrtz = flags.pkrtz;
    let half_fract = flags.half_fract;
    if packed_f16 || integer_to_half || half_fract || half_binary || med3_f16 {
        msl.push_str(F16_CLASSIFY_HELPERS);
    }
    if packed_f16 || half_binary || med3_f16 {
        msl.push_str(F16_ARITHMETIC_HELPERS);
    }
    if packed_f16 {
        msl.push_str(F16_PACKED_HELPERS);
    }
    if integer_to_half {
        msl.push_str(F16_INTEGER_HELPERS);
    }
    if half_conversion {
        msl.push_str(F16_CONVERSION_HELPERS);
    }
    let half_rounding = flags.half_rounding;
    if half_rounding {
        msl.push_str(F16_ROUNDING_HELPERS);
    }
    if half_fract {
        msl.push_str(F16_FRACT_HELPERS);
    }
    if pkrtz {
        msl.push_str(PKRTZ_HELPERS);
    }
    if ldexp_f16 {
        msl.push_str(F16_LDEXP_HELPERS);
    }
    if med3_f16 {
        msl.push_str(F16_MED3_HELPERS);
    }
    let f32_fract = flags.f32_fract;
    if f32_fract {
        msl.push_str(F32_FRACT_HELPERS);
    }
    let float_int = flags.float_int;
    if float_int {
        msl.push_str(FLOAT_INT_HELPERS);
    }
    let saturating = flags.saturating;
    if saturating {
        msl.push_str(PACKED_SAT_HELPERS);
    }
    let atomics = flags.atomics;
    let output_type = if atomics {
        "device atomic_uint* output"
    } else {
        "device uint* output"
    };
    let (thread_index, threadgroup_limit) = if uses_ds || uses_permute {
        (
            ",\n    uint thread_index [[thread_index_in_threadgroup]]",
            "[[max_total_threads_per_threadgroup(512)]]\n",
        )
    } else {
        ("", "")
    };
    let _ = write!(
        msl,
        "{threadgroup_limit}kernel void {ENTRY_POINT}(\n    device const uint* input [[buffer(0)]],\n    {output_type} [[buffer(1)]],\n{sampled}    uint index [[thread_position_in_grid]]{grid}{thread_index}) {{\n"
    );
    if uses_ds {
        // One synthetic workgroup is one RDNA wave. A Metal threadgroup may
        // contain several such waves, each with a disjoint 256-dword partition.
        // Sixteen partitions bound the static allocation to 4096 dwords.
        // Use atomic objects for every access: addresses come from inputs and
        // colliding lanes must not cause a Metal non-atomic data race.
        msl.push_str("    threadgroup atomic_uint xenora_lds[4096];\n    const uint xenora_ds_wave_base = (thread_index >> 5u) * 256u;\n    if ((thread_index & 31u) == 0u) {\n        for (uint ds_slot = 0u; ds_slot < 256u; ds_slot += 1u) {\n            atomic_store_explicit(&xenora_lds[xenora_ds_wave_base + ds_slot], 0u, memory_order_relaxed);\n        }\n    }\n    threadgroup_barrier(mem_flags::mem_threadgroup);\n");
    }
    if flags.scratch {
        msl.push_str(
            "    thread uchar xenora_scratch[64];
    for (uint xenora_scratch_index = 0u; xenora_scratch_index < 64u; xenora_scratch_index += 1u) {
        xenora_scratch[xenora_scratch_index] = 0u;
    }
",
        );
    }
    if uses_permute {
        msl.push_str("    threadgroup uint xenora_permute_data[512];\n    const uint xenora_permute_lane = thread_index & 31u;\n    const uint xenora_permute_local_base = thread_index - xenora_permute_lane;\n    const uint xenora_permute_grid_base = index - xenora_permute_lane;\n");
    }
    if uses_scatter {
        msl.push_str("    threadgroup atomic_uint xenora_permute_owner[512];\n");
    }
    if flags.pragma {
        msl.push_str("    #pragma clang fp contract(off)\n    #pragma clang fp reassociate(off)\n");
    }
    let ds_store = |index: String, value: String| {
        format!("atomic_store_explicit(&xenora_lds[{index}], {value}, memory_order_relaxed);")
    };
    let ds_load = |dest: String, index: String| {
        format!("uint {dest} = atomic_load_explicit(&xenora_lds[{index}], memory_order_relaxed);")
    };
    // Proven-finite binary32 operands let a legacy multiply drop its zero
    // test(s); see `finite_f32_values`. Unproven operands keep the dual
    // test byte for byte.
    let finite_facts = finite_f32_values(operations);
    // Wave-uniform values: identical in every lane of an RDNA wave.
    let mut uniform = Vec::with_capacity(operations.len());
    let mut operand_scratch: Vec<Value> = Vec::with_capacity(4);
    // Reused across wave-mask emissions instead of one fresh Vec per operation.
    let mut cone_scratch: Vec<bool> = Vec::new();
    for (index, &(offset, operation)) in operations.iter().enumerate() {
        let dest = Value(index);
        uniform.push(match operation {
            Op::Constant(_) | Op::LaneMask { .. } | Op::CarryMask { .. } => true,
            Op::Load(_)
            | Op::LaneIndex
            | Op::DsLaneAddress
            | Op::BufferLoad { .. }
            | Op::BufferStore { .. }
            | Op::BufferAtomicAdd { .. }
            | Op::BufferAtomicCmpSwap { .. }
            | Op::FlatLoad { .. }
            | Op::FlatStore { .. }
            | Op::MergeLanes { .. }
            | Op::MergeRuntime { .. }
            | Op::VccArithmetic { .. }
            | Op::DsRead { .. }
            | Op::DsPermute { .. }
            | Op::DsAtomic { returns: true, .. } => false,
            _ => {
                operand_scratch.clear();
                operation.operands_into(&mut operand_scratch);
                operand_scratch.iter().all(|value| uniform[value.0])
            },
        });
        let thread = |value: Value| Name::value(value);
        // Stream common assignments into both outputs without allocating a pair of lines.
        let mut assign = |step: fmt::Arguments<'_>, expression: fmt::Arguments<'_>| {
            let _ = writeln!(ir, "{offset:04x}: {dest} = {step}");
            let _ = writeln!(msl, "    uint {dest} = {expression};");
        };
        match operation {
            Op::Load(width) => {
                let mnemonic = match width {
                    BufferLoadWidth::U8 => "load.u8",
                    BufferLoadWidth::S8 => "load.s8",
                    BufferLoadWidth::U16 => "load.u16",
                    BufferLoadWidth::S16 => "load.s16",
                    BufferLoadWidth::Dword => "load.u32",
                    BufferLoadWidth::Dwordx2 | BufferLoadWidth::Dwordx4 => {
                        unreachable!("multiword loads lower to component operations")
                    }
                };
                assign(
                    format_args!("{mnemonic} input[index]"),
                    format_args!("{}", operation.expression(&thread, "index", "")),
                );
                continue;
            }
            Op::ScalarTest64Eq {
                not_equal,
                left_lo,
                left_hi,
                right_lo,
                right_hi,
            } => emit_lines(
                &mut ir,
                &mut msl,
                offset,
                format_args!(
                    "{dest} = test.uniform {}.u64 [{left_lo}, {left_hi}], [{right_lo}, {right_hi}]",
                    if not_equal { "NotEqual" } else { "Equal" }
                ),
                format_args!("uint {dest} = {};", operation.expression(&thread, "", "")),
            ),
            Op::ScalarBitTest {
                expected,
                low,
                high,
                bit_index,
            } => {
                let expected = u32::from(expected);
                if let Some(high) = high {
                    emit_lines(
                        &mut ir,
                        &mut msl,
                        offset,
                        format_args!(
                            "{dest} = bittest.uniform.{expected} [{low}, {high}], {bit_index}"
                        ),
                        format_args!("uint {dest} = {};", operation.expression(&thread, "", "")),
                    );
                } else {
                    emit_lines(
                        &mut ir,
                        &mut msl,
                        offset,
                        format_args!("{dest} = bittest.uniform.{expected} {low}, {bit_index}"),
                        format_args!("uint {dest} = {};", operation.expression(&thread, "", "")),
                    );
                }
            }
            Op::ScalarLoad { word, old } => emit_lines(
                &mut ir,
                &mut msl,
                offset,
                format_args!("{dest} = load.uniform.u32 input[{word}], {old}"),
                format_args!("uint {dest} = {};", operation.expression(&thread, "", "")),
            ),
            Op::Constant(value) => {
                assign(
                    format_args!("const.u32 0x{value:08x}"),
                    format_args!("0x{value:08x}u"),
                );
                continue;
            }
            Op::Unary(operator, source) => {
                let mnemonic = match operator {
                    VectorUnary::Not => "not.b32",
                    VectorUnary::ReverseBits => "brev.b32",
                    VectorUnary::FindHighUnsigned => "ffbh.u32",
                    VectorUnary::FindLow => "ffbl.b32",
                    VectorUnary::FindHighSigned => "ffbh.i32",
                    VectorUnary::TruncateF32 => "trunc.f32",
                    VectorUnary::CeilingF32 => "ceil.f32",
                    VectorUnary::RoundNearestEvenF32 => "rndne.f32",
                    VectorUnary::FloorF32 => "floor.f32",
                    VectorUnary::ConvertI32ToF32 => "cvt.f32.i32",
                    VectorUnary::ConvertU32ToF32 => "cvt.f32.u32",
                    VectorUnary::ConvertUbyte0ToF32 => "cvt.f32.ubyte0",
                    VectorUnary::ConvertUbyte1ToF32 => "cvt.f32.ubyte1",
                    VectorUnary::ConvertUbyte2ToF32 => "cvt.f32.ubyte2",
                    VectorUnary::ConvertUbyte3ToF32 => "cvt.f32.ubyte3",
                    VectorUnary::ConvertF16ToF32 => "cvt.f32.f16",
                    VectorUnary::ConvertF32ToF16 => "cvt.f16.f32",
                    VectorUnary::ConvertU16ToF16 => "cvt.f16.u16",
                    VectorUnary::ConvertI16ToF16 => "cvt.f16.i16",
                    VectorUnary::ConvertF16ToU16 => "cvt.u16.f16",
                    VectorUnary::ConvertF16ToI16 => "cvt.i16.f16",
                    VectorUnary::ConvertF32ToU32 => "cvt.u32.f32",
                    VectorUnary::ConvertF32ToI32 => "cvt.i32.f32",
                    VectorUnary::ConvertRpiF32ToI32 => "cvt.rpi.i32.f32",
                    VectorUnary::ConvertFlrF32ToI32 => "cvt.flr.i32.f32",
                    VectorUnary::ConvertI4ToF32 => "cvt.f32.i4",
                    VectorUnary::TruncateF16 => "trunc.f16",
                    VectorUnary::FloorF16 => "floor.f16",
                    VectorUnary::CeilingF16 => "ceil.f16",
                    VectorUnary::RoundNearestEvenF16 => "rndne.f16",
                    VectorUnary::SatPackU8I16 => "sat.pk.u8.i16",
                    VectorUnary::FractF16 => "fract.f16",
                    VectorUnary::FrexpMantF16 => "frexp.mant.f16",
                    VectorUnary::FrexpExpI16F16 => "frexp.exp.i16.f16",
                    VectorUnary::FractF32 => "fract.f32",
                    VectorUnary::FrexpMantF32 => "frexp.mant.f32",
                    VectorUnary::FrexpExpI32F32 => "frexp.exp.i32.f32",
                };
                assign(
                    format_args!("{mnemonic} {source}"),
                    format_args!("{}", operation.expression(&thread, "", "")),
                );
                continue;
            }
            Op::Binary(operator, left, right) => {
                let expression =
                    operation.expression_with_finite_facts(&thread, "", "", &|value| {
                        finite_facts.get(value.0).copied().unwrap_or(false)
                    });
                assign(
                    format_args!("{} {left}, {right}", operator.operator().0),
                    format_args!("{expression}"),
                );
                continue;
            }
            Op::Ternary(kind, first, second, third) => emit_lines(
                &mut ir,
                &mut msl,
                offset,
                format_args!(
                    "{dest} = {} {first}, {second}, {third}",
                    match kind {
                        VectorTernary::Med3F32 => "ternary.Med3F32",
                        VectorTernary::FmaF16 => "fmac.f16",
                        VectorTernary::Min3F16 => "min3.f16",
                        VectorTernary::Max3F16 => "max3.f16",
                        VectorTernary::Med3F16 => "med3.f16",
                        VectorTernary::BfeU32 => "ternary.BitfieldExtractU32",
                        VectorTernary::BfeI32 => "ternary.BitfieldExtractI32",
                        VectorTernary::BfiB32 => "ternary.BitfieldInsertB32",
                        VectorTernary::LshlAddU32 => "ternary.ShiftLeftAddU32",
                        VectorTernary::AddLshlU32 => "ternary.AddShiftLeftU32",
                        VectorTernary::Add3U32 => "ternary.Add3U32",
                        VectorTernary::LshlOrB32 => "ternary.ShiftLeftOrB32",
                        VectorTernary::AndOrB32 => "ternary.AndOrB32",
                        VectorTernary::Or3B32 => "ternary.Or3B32",
                        VectorTernary::AlignBitB32 => "ternary.AlignBitB32",
                        VectorTernary::AlignByteB32 => "ternary.AlignByteB32",
                        VectorTernary::Min3I32 => "ternary.Minimum3I32",
                        VectorTernary::Min3U32 => "ternary.Minimum3U32",
                        VectorTernary::Max3I32 => "ternary.Maximum3I32",
                        VectorTernary::Max3U32 => "ternary.Maximum3U32",
                        VectorTernary::Med3I32 => "ternary.Median3I32",
                        VectorTernary::Med3U32 => "ternary.Median3U32",
                    }
                ),
                format_args!("uint {dest} = {};", operation.expression(&thread, "", "")),
            ),
            Op::Packed {
                op,
                first,
                second,
                select,
            } => {
                let suffix = packed_select_ir_suffix(select);
                emit_lines(
                    &mut ir,
                    &mut msl,
                    offset,
                    format_args!(
                        "{dest} = packed.{} {first}, {second}{suffix}",
                        packed_ir_name(op)
                    ),
                    format_args!("uint {dest} = {};", operation.expression(&thread, "", "")),
                )
            }
            Op::PackedMad {
                op,
                first,
                second,
                third,
                select,
            } => {
                let suffix = packed_select_ir_suffix(select);
                emit_lines(
                    &mut ir,
                    &mut msl,
                    offset,
                    format_args!(
                        "{dest} = packed.{} {first}, {second}, {third}{suffix}",
                        packed_ir_name(op)
                    ),
                    format_args!("uint {dest} = {};", operation.expression(&thread, "", "")),
                )
            }
            Op::PackedDot(kind, first, second, third) => emit_lines(
                &mut ir,
                &mut msl,
                offset,
                format_args!(
                    "{dest} = packed.{} {first}, {second}, {third}",
                    packed_ir_name(kind)
                ),
                format_args!("uint {dest} = {};", operation.expression(&thread, "", "")),
            ),
            Op::PackedF16 {
                op,
                first,
                second,
                low_neg,
                high_neg,
                select,
            } => {
                let suffix =
                    packed_neg_suffix(low_neg, high_neg) + &packed_select_ir_suffix(select);
                emit_lines(
                    &mut ir,
                    &mut msl,
                    offset,
                    format_args!(
                        "{dest} = packed.{} {first}, {second}{suffix}",
                        packed_ir_name(op)
                    ),
                    format_args!("uint {dest} = {};", operation.expression(&thread, "", "")),
                )
            }
            Op::PackedF16Fma {
                op,
                first,
                second,
                third,
                low_neg,
                high_neg,
                select,
            } => {
                let suffix =
                    packed_neg_suffix(low_neg, high_neg) + &packed_select_ir_suffix(select);
                emit_lines(
                    &mut ir,
                    &mut msl,
                    offset,
                    format_args!(
                        "{dest} = packed.{} {first}, {second}, {third}{suffix}",
                        packed_ir_name(op)
                    ),
                    format_args!("uint {dest} = {};", operation.expression(&thread, "", "")),
                )
            }
            Op::ScalarBranch { target, taken } => {
                let _ = writeln!(
                    ir,
                    "{offset:04x}: branch.uniform 0x{target:04x} taken={taken}"
                );
                continue;
            }
            Op::RuntimeBranch { test, mask, target } => {
                let _ = writeln!(ir, "{offset:04x}: branch.{test} {mask} -> 0x{target:04x}");
                continue;
            }
            Op::RuntimeElse { target } => {
                let _ = writeln!(ir, "{offset:04x}: else -> 0x{target:04x}");
                continue;
            }
            Op::ScalarTest {
                relation,
                signed,
                left,
                right,
            } => emit_lines(
                &mut ir,
                &mut msl,
                offset,
                format_args!(
                    "{dest} = test.uniform {relation:?}.{} {left}, {right}",
                    if signed { "i32" } else { "u32" }
                ),
                format_args!("uint {dest} = {};", operation.expression(&thread, "", "")),
            ),
            Op::MergeRuntime {
                mask,
                active,
                inactive,
            } => emit_lines(
                &mut ir,
                &mut msl,
                offset,
                format_args!("{dest} = merge.runtime {mask}, {active}, {inactive}"),
                format_args!(
                    "uint {dest} = {};",
                    operation.expression(&thread, "", "(index & 31u)")
                ),
            ),
            Op::MergeLanes {
                mask,
                active,
                inactive,
            } => emit_lines(
                &mut ir,
                &mut msl,
                offset,
                format_args!("{dest} = merge.lanes mask=0x{mask:08x}, {active}, {inactive}"),
                format_args!(
                    "uint {dest} = {};",
                    operation.expression(&thread, "", "(index & 31u)")
                ),
            ),
            Op::JoinRuntime {
                test,
                mask,
                fallthrough,
                taken,
            } => emit_lines(
                &mut ir,
                &mut msl,
                offset,
                format_args!("{dest} = join.{test} {mask}, {fallthrough}, {taken}"),
                format_args!("uint {dest} = {};", operation.expression(&thread, "", "")),
            ),
            Op::VccArithmetic {
                primitive,
                left,
                right,
                mask,
                flag,
            } => emit_lines(
                &mut ir,
                &mut msl,
                offset,
                format_args!(
                    "{dest} = vcc.{primitive:?}{suffix} {left}, {right}, {mask}",
                    suffix = if flag { ".flag" } else { "" }
                ),
                format_args!(
                    "uint {dest} = {};",
                    operation.expression(&thread, "", "(index & 31u)")
                ),
            ),
            Op::CarryMask {
                flag,
                exec,
                exec_runtime,
            } => {
                let _ = writeln!(
                    ir,
                    "{offset:04x}: {dest} = wave.carry {flag} exec=0x{exec:08x}"
                );
                operand_scratch.clear();
                operand_scratch.push(flag);
                emit_lane_mask(
                    &mut msl,
                    operations,
                    &uniform,
                    &finite_facts,
                    index,
                    exec,
                    exec_runtime,
                    &mut cone_scratch,
                    &mut operand_scratch,
                    |name| name(flag).into_owned(),
                )?;
                continue;
            }
            Op::LaneMask {
                op,
                name,
                sdst,
                src0,
                src1,
                high,
                abs,
                neg,
                exec,
                exec_runtime,
            } => {
                let target = match sdst {
                    None => String::new(),
                    Some(VCC_LO) => " -> vcc_lo".to_string(),
                    Some(register) => format!(" -> s{register}"),
                };
                let (left, right) = if let Some((hi0, hi1)) = high {
                    (format!("{src0}:{hi0}"), format!("{src1}:{hi1}"))
                } else {
                    (src0.to_string(), src1.to_string())
                };
                let _ = writeln!(
                    ir,
                    "{offset:04x}: {dest} = wave.mask {name} {left}, {right}{target} exec=0x{exec:08x}"
                );
                operand_scratch.clear();
                if !matches!(
                    op.relation(),
                    xenora_decoder::CompareRelation::False | xenora_decoder::CompareRelation::True
                ) {
                    operation.operands_into(&mut operand_scratch);
                }
                emit_lane_mask(
                    &mut msl,
                    operations,
                    &uniform,
                    &finite_facts,
                    index,
                    exec,
                    exec_runtime,
                    &mut cone_scratch,
                    &mut operand_scratch,
                    |name| {
                        let (left, right) = if let Some((hi0, hi1)) = high {
                            let pair = |lo, hi| {
                                Name::heap(format!(
                                    "((ulong({}) << 32u) | ulong({}))",
                                    name(hi),
                                    name(lo)
                                ))
                            };
                            (pair(src0, hi0), pair(src1, hi1))
                        } else {
                            (name(src0), name(src1))
                        };
                        let modify = |value: Name, bit: u8| {
                            let abs = abs & (1 << bit) != 0;
                            let neg = neg & (1 << bit) != 0;
                            match (neg, abs) {
                                (false, false) => value,
                                (true, false) => Name::heap(format!("({value} ^ 0x80000000u)")),
                                (false, true) => Name::heap(format!("({value} & 0x7fffffffu)")),
                                (true, true) => Name::heap(format!(
                                    "(({value} & 0x7fffffffu) ^ 0x80000000u)"
                                )),
                            }
                        };
                        let (left, right) = (modify(left, 0), modify(right, 1));
                        format!("({}) ? 1u : 0u", compare_expression(op, &left, &right))
                    },
                )?;
                continue;
            }
            Op::FlatLoad {
                offset: byte_offset,
                component,
            } => {
                let word = format!("w{dest}");
                emit_lines(
                    &mut ir,
                    &mut msl,
                    offset,
                    format_args!(
                        "{dest} = flat.load.u32 input[({byte_offset} >> 2) + {component}]"
                    ),
                    format_args!(
                        "uint {word} = (({byte_offset}) >> 2) + {component}u;
    uint {dest} = {word} < grid ? input[{word}] : 0u;"
                    ),
                )
            }
            Op::FlatStore {
                offset: byte_offset,
                value,
                component,
            } => emit_lines(
                &mut ir,
                &mut msl,
                offset,
                format_args!("flat.store.u32 output[({byte_offset} >> 2) + {component}], {value}"),
                format_args!(
                    "{{ uint flatw{dest} = (({byte_offset}) >> 2) + {component}u; if (flatw{dest} < grid * 4u) {{ output[flatw{dest}] = {value}; }} }}"
                ),
            ),
            Op::ScratchLoad { kind, .. } => emit_lines(
                &mut ir,
                &mut msl,
                offset,
                format_args!("{dest} = scratch.load.{} private", kind.mnemonic()),
                format_args!("uint {dest} = {};", operation.expression(&thread, "", "")),
            ),
            Op::ScratchStore {
                offset: byte_offset,
                value,
                component,
                width_bytes,
                kind,
                imm,
            } => {
                let base = format!("(long({byte_offset}) + long({imm}))");
                let mut stores = String::new();
                for byte in 0..kind.bytes() {
                    let shift = byte * 8;
                    let index = u32::from(component) * 4 + u32::from(byte);
                    stores.push_str(&format!(
                        " xenora_scratch[uint({base} + {index})] = uchar(({value} >> {shift}u) & 0xffu);"
                    ));
                }
                emit_lines(
                    &mut ir,
                    &mut msl,
                    offset,
                    format_args!("scratch.store.{} private, {value}", kind.mnemonic()),
                    format_args!(
                        "if (long(0) <= {base} && {base} + {width_bytes} <= long(64)) {{{stores} }}"
                    ),
                )
            }
            Op::Store { value, width } => {
                let mnemonic = match width {
                    BufferStoreWidth::Byte => "store.u8",
                    BufferStoreWidth::Short => "store.u16",
                    BufferStoreWidth::Dword => "store.u32",
                    BufferStoreWidth::Dwordx2 | BufferStoreWidth::Dwordx4 => {
                        unreachable!("multiword stores lower to component operations")
                    }
                };
                let statement = if atomics {
                    let stored = match width {
                        BufferStoreWidth::Byte => format!(
                            "(atomic_load_explicit(&output[index], memory_order_relaxed) & 0xffffff00u) | ({value} & 0xffu)"
                        ),
                        BufferStoreWidth::Short => format!(
                            "(atomic_load_explicit(&output[index], memory_order_relaxed) & 0xffff0000u) | ({value} & 0xffffu)"
                        ),
                        BufferStoreWidth::Dword => value.to_string(),
                        BufferStoreWidth::Dwordx2 | BufferStoreWidth::Dwordx4 => {
                            unreachable!("multiword stores lower to component operations")
                        }
                    };
                    format!(
                        "atomic_store_explicit(&output[index], {stored}, memory_order_relaxed);"
                    )
                } else {
                    match width {
                        BufferStoreWidth::Byte => format!(
                            "output[index] = (output[index] & 0xffffff00u) | ({value} & 0xffu);"
                        ),
                        BufferStoreWidth::Short => format!(
                            "output[index] = (output[index] & 0xffff0000u) | ({value} & 0xffffu);"
                        ),
                        BufferStoreWidth::Dword => format!("output[index] = {value};"),
                        BufferStoreWidth::Dwordx2 | BufferStoreWidth::Dwordx4 => {
                            unreachable!("multiword stores lower to component operations")
                        }
                    }
                };
                emit_lines(
                    &mut ir,
                    &mut msl,
                    offset,
                    format_args!("{mnemonic} output[index], {value}"),
                    statement,
                )
            }
            Op::LaneIndex => emit_lines(
                &mut ir,
                &mut msl,
                offset,
                format_args!("{dest} = lane.index"),
                format_args!("uint {dest} = index;"),
            ),
            Op::DsLaneAddress => emit_lines(
                &mut ir,
                &mut msl,
                offset,
                format_args!("{dest} = ds.lane_byte_address"),
                format_args!(
                    "uint {dest} = {};",
                    operation.expression(&thread, "index", "")
                ),
            ),
            Op::BufferLoad { address, component } => emit_lines(
                &mut ir,
                &mut msl,
                offset,
                format_args!("{dest} = buffer.load.u32 input[{address} + {component}]"),
                format_args!("uint {dest} = {};", operation.expression(&thread, "", "")),
            ),
            Op::BufferStore {
                address,
                value,
                component,
            } => {
                let word = format!("(ulong({address}) + {component}ul)");
                let store = if atomics {
                    format!(
                        "atomic_store_explicit(&output[{word}], {value}, memory_order_relaxed);"
                    )
                } else {
                    format!("output[{word}] = {value};")
                };
                emit_lines(
                    &mut ir,
                    &mut msl,
                    offset,
                    format_args!("buffer.store.u32 output[{address} + {component}], {value}"),
                    format_args!("if ({word} < grid) {{ {store} }}"),
                )
            }
            Op::TypedBufferLoad {
                address, component, ..
            } => emit_lines(
                &mut ir,
                &mut msl,
                offset,
                format_args!("{dest} = tbuffer.load.u32 input[{address} + {component}]"),
                format_args!("uint {dest} = {};", operation.expression(&thread, "", "")),
            ),
            Op::TypedBufferStore {
                address,
                value,
                component,
                components,
            } => {
                let base = format!("ulong({address})");
                let word = format!("({base} + {component}ul)");
                let store = if atomics {
                    format!(
                        "atomic_store_explicit(&output[{word}], {value}, memory_order_relaxed);"
                    )
                } else {
                    format!("output[{word}] = {value};")
                };
                emit_lines(
                    &mut ir,
                    &mut msl,
                    offset,
                    format_args!("tbuffer.store.u32 output[{address} + {component}], {value}"),
                    format_args!("if ({base} + {components}ul <= ulong(grid)) {{ {store} }}"),
                )
            }
            Op::BufferAtomicAdd { address, value } => emit_lines(
                &mut ir,
                &mut msl,
                offset,
                format_args!("{dest} = buffer.atomic.add.u32 output[{address}], {value}"),
                format_args!(
                    "uint {dest} = 0u; if ({address} < grid) {{ {dest} = atomic_fetch_add_explicit(&output[{address}], {value}, memory_order_relaxed); }}"
                ),
            ),
            Op::BufferAtomicCmpSwap {
                address,
                source,
                compare,
            } => emit_lines(
                &mut ir,
                &mut msl,
                offset,
                format_args!(
                    "{dest} = buffer.atomic.cmpswap.u32 output[{address}], {source}, {compare}"
                ),
                format_args!(
                    "uint {dest} = 0u; if ({address} < grid) {{ uint expected = atomic_load_explicit(&output[{address}], memory_order_relaxed); while (expected == {compare}) {{ if (atomic_compare_exchange_weak_explicit(&output[{address}], &expected, {source}, memory_order_relaxed, memory_order_relaxed)) {{ break; }} }} {dest} = expected; }}"
                ),
            ),
            Op::DsWrite {
                address,
                value,
                offset: byte_offset,
                width,
            } => {
                let (step, ds) = match width {
                    None => (
                        format!("ds.write.b32 {address}, {value} offset={byte_offset}"),
                        ds_store(ds_index(address, u32::from(byte_offset)), value.to_string()),
                    ),
                    Some(DataShareWriteWidth::Byte) => (
                        format!("ds.write.b8 {address}, {value} offset={byte_offset}"),
                        emit_ds_narrow_store(
                            address,
                            value,
                            byte_offset,
                            DataShareWriteWidth::Byte,
                        ),
                    ),
                    Some(DataShareWriteWidth::Halfword) => (
                        format!("ds.write.b16 {address}, {value} offset={byte_offset}"),
                        emit_ds_narrow_store(
                            address,
                            value,
                            byte_offset,
                            DataShareWriteWidth::Halfword,
                        ),
                    ),
                };
                emit_lines(&mut ir, &mut msl, offset, step, ds)
            }
            Op::DsWrite2 {
                address,
                first,
                second,
                offset0,
                offset1,
                stride,
            } => emit_lines(
                &mut ir,
                &mut msl,
                offset,
                format_args!(
                    "ds.write2{}.b32 {address}, {first}, {second} offset0={offset0} offset1={offset1}",
                    if stride == DataSharePairStride::St64 {
                        "st64"
                    } else {
                        ""
                    }
                ),
                format_args!(
                    "{{ uint ds_a0 = {address} + {}u; uint ds_a1 = {address} + {}u; {}\n    if (ds_a0 != ds_a1) {{ {} }} }}",
                    stride.byte_offset(offset0),
                    stride.byte_offset(offset1),
                    ds_store(ds_index_expression("ds_a0"), first.to_string()),
                    ds_store(ds_index_expression("ds_a1"), second.to_string())
                ),
            ),
            Op::DsRead {
                address,
                offset: byte_offset,
                second,
                width,
            } => {
                if let Some(width) = width {
                    let label = match width {
                        DataShareReadWidth::U8 => "u8",
                        DataShareReadWidth::I8 => "i8",
                        DataShareReadWidth::U16 => "u16",
                        DataShareReadWidth::I16 => "i16",
                    };
                    emit_lines(
                        &mut ir,
                        &mut msl,
                        offset,
                        format_args!("{dest} = ds.read.{label} {address} offset={byte_offset}"),
                        emit_ds_narrow_load(dest, address, byte_offset, width),
                    )
                } else {
                    emit_lines(
                        &mut ir,
                        &mut msl,
                        offset,
                        format_args!(
                            "{dest} = ds.read{}.b32 {address} offset={byte_offset}",
                            if second { "2.second" } else { "" }
                        ),
                        ds_load(dest.to_string(), ds_index(address, u32::from(byte_offset))),
                    )
                }
            }
            Op::DsAtomic {
                kind,
                address,
                value,
                offset: byte_offset,
                returns,
            } => {
                let index = ds_index(address, u32::from(byte_offset));
                let suffix = if returns { ".rtn" } else { "" };
                let (step, statement) = match kind {
                    DsAtomicKind::Add => {
                        let step = format!(
                            "ds.atomic_add{suffix}.u32 {address}, {value} offset={byte_offset}"
                        );
                        let call = format!(
                            "atomic_fetch_add_explicit(&xenora_lds[{index}], {value}, memory_order_relaxed);"
                        );
                        let statement = if returns {
                            format!("uint {dest} = {call}")
                        } else {
                            call
                        };
                        (step, statement)
                    }
                    DsAtomicKind::AddF32 => {
                        let out = returns.then(|| dest.to_string());
                        (
                            format!(
                                "ds.atomic_add{suffix}.f32 {address}, {value} offset={byte_offset}"
                            ),
                            emit_ds_cas(
                                &index,
                                &value.to_string(),
                                "xenora_lds_f32_add(expected, operand)",
                                out.as_deref(),
                            ),
                        )
                    }
                    DsAtomicKind::Bitwise(bitwise) => {
                        let name = match bitwise {
                            DataShareBitwiseOp::And => "and",
                            DataShareBitwiseOp::Or => "or",
                            DataShareBitwiseOp::Xor => "xor",
                        };
                        let out = returns.then(|| dest.to_string());
                        (
                            format!(
                                "ds.atomic_{name}{suffix}.b32 {address}, {value} offset={byte_offset}"
                            ),
                            emit_ds_bitwise(bitwise, &index, &value.to_string(), out.as_deref()),
                        )
                    }
                    DsAtomicKind::MinMax(op) => {
                        use DataShareMinMaxOp::{MaxI32, MaxU32, MinI32, MinU32};
                        let (name, ty) = match op {
                            MinI32 => ("min", "i32"),
                            MaxI32 => ("max", "i32"),
                            MinU32 => ("min", "u32"),
                            MaxU32 => ("max", "u32"),
                        };
                        let out = returns.then(|| dest.to_string());
                        (
                            format!(
                                "ds.atomic_{name}{suffix}.{ty} {address}, {value} offset={byte_offset}"
                            ),
                            emit_ds_minmax(op, &index, &value.to_string(), out.as_deref()),
                        )
                    }
                    DsAtomicKind::Arithmetic(op) => {
                        let name = match op {
                            DataShareArithmeticOp::Sub => "sub",
                            DataShareArithmeticOp::Rsub => "rsub",
                            DataShareArithmeticOp::Inc => "inc",
                            DataShareArithmeticOp::Dec => "dec",
                        };
                        let out = returns.then(|| dest.to_string());
                        (
                            format!(
                                "ds.atomic_{name}{suffix}.u32 {address}, {value} offset={byte_offset}"
                            ),
                            emit_ds_arith(op, &index, &value.to_string(), out.as_deref()),
                        )
                    }
                    DsAtomicKind::Exchange(op, extra) => {
                        let name = match op {
                            DataShareExchangeOp::MaskedOr => "mskor",
                            DataShareExchangeOp::CompareStore => "cmpst",
                            DataShareExchangeOp::CompareStoreF32 => "cmpst.f32",
                            DataShareExchangeOp::Exchange => "wrxchg",
                        };
                        let out = returns.then(|| dest.to_string());
                        let data1 = extra.map(|value| value.to_string());
                        let operands = data1.as_deref().map_or_else(
                            || value.to_string(),
                            |second| format!("{value}, {second}"),
                        );
                        (
                            format!(
                                "ds.atomic_{name}{suffix}.b32 {address}, {operands} offset={byte_offset}"
                            ),
                            emit_ds_exchange(
                                op,
                                &index,
                                &value.to_string(),
                                data1.as_deref(),
                                out.as_deref(),
                            ),
                        )
                    }
                };
                emit_lines(&mut ir, &mut msl, offset, step, statement);
            }
            Op::DsPermute {
                selection,
                data,
                previous,
                exec,
            } => {
                let (step, selected, scatter) = match selection {
                    DsLaneSelection::Indexed {
                        address,
                        byte_offset,
                        scatter,
                    } => {
                        let name = if scatter { "ds.permute" } else { "ds.bpermute" };
                        (
                            format!(
                                "{dest} = {name}.b32 {address}, {data} offset={byte_offset} exec={exec:#x}"
                            ),
                            format!("(({address} + {byte_offset}u) >> 2u) & 31u"),
                            scatter,
                        )
                    }
                    DsLaneSelection::Swizzle(pattern) => (
                        format!(
                            "{dest} = ds.swizzle.b32 {data} pattern={pattern:#06x} exec={exec:#x}"
                        ),
                        swizzle_target_msl(pattern),
                        false,
                    ),
                };
                let previous = previous.map_or_else(|| "0u".to_owned(), |value| value.to_string());
                let mut body = format!(
                    "uint {dest} = {previous}; {{\n\
                     const bool enabled = (({exec}u >> xenora_permute_lane) & 1u) != 0u;\n\
                     const uint target = {selected};\n\
                     const uint slot = xenora_permute_local_base + target;\n\
                     const bool present = xenora_permute_grid_base + target < grid;\n\
                     xenora_permute_data[thread_index] = enabled ? {data} : 0u;\n"
                );
                if scatter {
                    body.push_str("atomic_store_explicit(&xenora_permute_owner[thread_index], 0u, memory_order_relaxed);\n");
                }
                body.push_str("threadgroup_barrier(mem_flags::mem_threadgroup);\n");
                if scatter {
                    body.push_str("if (enabled && present) { atomic_fetch_max_explicit(&xenora_permute_owner[slot], xenora_permute_lane + 1u, memory_order_relaxed); }\nthreadgroup_barrier(mem_flags::mem_threadgroup);\nconst uint owner = atomic_load_explicit(&xenora_permute_owner[thread_index], memory_order_relaxed);\n");
                    let _ = writeln!(
                        body,
                        "if (enabled) {{ {dest} = owner == 0u ? 0u : xenora_permute_data[xenora_permute_local_base + owner - 1u]; }}"
                    );
                } else {
                    let _ = writeln!(
                        body,
                        "if (enabled) {{ {dest} = present ? xenora_permute_data[slot] : 0u; }}"
                    );
                }
                // Preserve the staged values until every lane has read them.
                if Some(index) != last_permute {
                    body.push_str("threadgroup_barrier(mem_flags::mem_threadgroup);\n");
                }
                body.push('}');
                emit_lines(&mut ir, &mut msl, offset, step, body)
            }
            Op::DsBarrier => emit_lines(
                &mut ir,
                &mut msl,
                offset,
                "barrier.threadgroup",
                "threadgroup_barrier(mem_flags::mem_threadgroup);",
            ),
            Op::ImageStoreBarrier => emit_lines(
                &mut ir,
                &mut msl,
                offset,
                "barrier.texture",
                "threadgroup_barrier(mem_flags::mem_texture);",
            ),
            Op::Reuse(source) => emit_lines(
                &mut ir,
                &mut msl,
                offset,
                format_args!("{dest} = reuse.u32 {source}"),
                format_args!("uint {dest} = {source};"),
            ),
            Op::ImageStore {
                x,
                y,
                mip,
                components,
                dmask,
                explicit_mip,
                exec,
                ..
            } => {
                let active = if exec == u32::MAX {
                    String::new()
                } else {
                    format!(" && ((0x{exec:08x}u >> (index & 31u)) & 1u) != 0u")
                };
                let finite = components
                    .iter()
                    .enumerate()
                    .filter(|(component, _)| dmask & (1u8 << component) != 0)
                    .map(|(_, component)| format!("!xenora_finite({component})"))
                    .collect::<Vec<_>>()
                    .join(" || ");
                let channel = |component: usize| {
                    if dmask & (1u8 << component) != 0 {
                        format!("xenora_store_unorm8({})", components[component])
                    } else {
                        "0.0f".to_string()
                    }
                };
                let red = channel(0);
                let green = channel(1);
                let blue = channel(2);
                let alpha = channel(3);
                let form = if explicit_mip {
                    "image_store_mip"
                } else {
                    "image_store"
                };
                emit_lines(
                    &mut ir,
                    &mut msl,
                    offset,
                    format_args!("{form}.2d.rgba8 tex0, ({x}, {y}, {mip}) exec=0x{exec:08x}"),
                    format_args!(
                        "{{ uint bad = 0u; if (!((({mip}) < tex0.get_num_mip_levels()) && (({x}) < tex0.get_width({mip})) && (({y}) < tex0.get_height({mip})))) {{ bad |= {IMAGE_STORE_FAULT_BOUNDS}u; }} if ({finite}) {{ bad |= {IMAGE_STORE_FAULT_DATA}u; }} if (bad != 0u{active}) {{ atomic_fetch_or_explicit(fault, bad, memory_order_relaxed); }} if (bad == 0u{active}) {{ tex0.write(float4({red}, {green}, {blue}, {alpha}), uint2({x}, {y}), {mip}); }} }}"
                    ),
                )
            }
            Op::ImageLoad {
                component,
                explicit_mip,
                ..
            } => emit_lines(
                &mut ir,
                &mut msl,
                offset,
                format_args!(
                    "{dest} = image_load{}.2d.f32 tex0[{channel}]",
                    if explicit_mip { "_mip" } else { "" },
                    channel = ["r", "g", "b", "a"][usize::from(component)],
                ),
                format_args!("uint {dest} = {};", operation.expression(&thread, "", "")),
            ),
            Op::ImageGetResInfo { component, .. } => emit_lines(
                &mut ir,
                &mut msl,
                offset,
                format_args!(
                    "{dest} = image_get_resinfo.2d.u32 tex0[{name}]",
                    name = ["width", "height", "depth", "mip_count"][usize::from(component)],
                ),
                format_args!("uint {dest} = {};", operation.expression(&thread, "", "")),
            ),
            Op::Gather4 {
                u,
                v,
                component,
                gather_index,
                exec,
            } => {
                let channel = ["r", "g", "b", "a"][usize::from(component)];
                let active = if exec == u32::MAX {
                    String::new()
                } else {
                    format!(" && ((0x{exec:08x}u >> (index & 31u)) & 1u) != 0u")
                };
                emit_lines(
                    &mut ir,
                    &mut msl,
                    offset,
                    format_args!(
                        "gather4.2d.f32 tex0, samp0, ({u}, {v})[{channel}][{gather_index}] exec=0x{exec:08x}"
                    ),
                    format_args!(
                        "{{ uint bad = 0u; if (!xenora_finite({u}) || !xenora_finite({v})) {{ bad |= {SAMPLE_FAULT_COORDINATES}u; }} if (bad != 0u{active}) {{ atomic_fetch_or_explicit(fault, bad, memory_order_relaxed); }} }}
    uint {dest} = {};",
                        operation.expression(&thread, "", "")
                    ),
                )
            }
            Op::SampleD {
                dudx,
                dvdx,
                dudy,
                dvdy,
                u,
                v,
                component,
                exec,
            } => {
                let channel = ["r", "g", "b", "a"][usize::from(component)];
                let active = if exec == u32::MAX {
                    String::new()
                } else {
                    format!(" && ((0x{exec:08x}u >> (index & 31u)) & 1u) != 0u")
                };
                emit_lines(
                    &mut ir,
                    &mut msl,
                    offset,
                    format_args!(
                        "sample_d.2d.f32 tex0, samp0, ({dudx}, {dvdx}, {dudy}, {dvdy}, {u}, {v})[{channel}] exec=0x{exec:08x}"
                    ),
                    format_args!(
                        "uint sample_d_safe_mip_{dest} = 0u;\n    {{ uint bad = 0u; if (!xenora_finite({u}) || !xenora_finite({v})) {{ bad |= {SAMPLE_FAULT_COORDINATES}u; }} if (!xenora_finite({dudx}) || !xenora_finite({dvdx}) || !xenora_finite({dudy}) || !xenora_finite({dvdy})) {{ bad |= {SAMPLE_FAULT_LOD}u; }}
    float sample_d_f0 = max(abs(as_type<float>({dudx})) * float(tex0.get_width(0u)), abs(as_type<float>({dvdx})) * float(tex0.get_height(0u)));
    float sample_d_f1 = max(abs(as_type<float>({dudy})) * float(tex0.get_width(0u)), abs(as_type<float>({dvdy})) * float(tex0.get_height(0u)));
    uint sample_d_mip = xenora_power2_mip(as_type<uint>(max(sample_d_f0, sample_d_f1)), tex0.get_num_mip_levels());
    if (sample_d_mip == 0xffffffffu) {{ bad |= {SAMPLE_FAULT_LOD}u; }}
    sample_d_safe_mip_{dest} = sample_d_mip == 0xffffffffu ? 0u : sample_d_mip;
    if (bad != 0u{active}) {{ atomic_fetch_or_explicit(fault, bad, memory_order_relaxed); }}
    }}
    uint {dest} = {};",
                        operation
                            .expression(&thread, "", "")
                            .replace("sample_d_safe_mip", &format!("sample_d_safe_mip_{dest}"))
                    ),
                )
            }
            Op::Sample {
                u,
                v,
                lod,
                component,
                explicit_lod,
                biased,
                exec,
            } => {
                let channel = ["r", "g", "b", "a"][usize::from(component)];
                let (form, level, lod_check) = if explicit_lod {
                    (
                        if biased {
                            "sample_b.2d.f32"
                        } else {
                            "sample_l.2d.f32"
                        },
                        format!(", lod {lod}"),
                        format!(
                            " if (!xenora_whole_level({lod}, tex0.get_num_mip_levels())) {{ bad |= {SAMPLE_FAULT_LOD}u; }}"
                        ),
                    )
                } else {
                    ("sample_lz.2d.f32", String::new(), String::new())
                };
                let active = if exec == u32::MAX {
                    String::new()
                } else {
                    format!(" && ((0x{exec:08x}u >> (index & 31u)) & 1u) != 0u")
                };
                emit_lines(
                    &mut ir,
                    &mut msl,
                    offset,
                    format_args!(
                        "{form} tex0, samp0, ({u}, {v}){level}[{channel}] exec=0x{exec:08x}"
                    ),
                    format_args!(
                        "{{ uint bad = 0u; if (!xenora_finite({u}) || !xenora_finite({v})) {{ bad |= {SAMPLE_FAULT_COORDINATES}u; }}{lod_check} if (bad != 0u{active}) {{ atomic_fetch_or_explicit(fault, bad, memory_order_relaxed); }} }}\n    uint {dest} = {};",
                        operation.expression(&thread, "", "")
                    ),
                )
            }
        }
    }
    msl.push_str("}\n");
    Ok(CompiledShader {
        disassembly: disassembly.into(),
        ir: ir.into(),
        msl: msl.into(),
        compute_output: Some(output_memory),
        used_sampler_slots: Vec::new(),
    })
}

/// Append one lifted operation to the IR and MSL buffers in place. Both
/// buffers are pre-sized for the operation count, so this avoids the
/// per-operation temporary `String` pair the match below used to build.
fn emit_lines(
    ir: &mut String,
    msl: &mut String,
    offset: impl fmt::LowerHex,
    step: impl fmt::Display,
    statement: impl fmt::Display,
) {
    let _ = writeln!(ir, "{offset:04x}: {step}");
    let _ = writeln!(msl, "    {statement}");
}

/// Wave32 source lane selected by the immediate in AMD guide section 12.13.1.
fn swizzle_target_msl(pattern: u16) -> String {
    let lane = "xenora_permute_lane";
    match pattern {
        0..=0x7fff => {
            let and_mask = pattern & 31;
            let or_mask = (pattern >> 5) & 31;
            let xor_mask = (pattern >> 10) & 31;
            format!("((({lane} & {and_mask}u) | {or_mask}u) ^ {xor_mask}u)")
        }
        0x8000..=0xbfff => {
            let fields = pattern & 255;
            format!("(({lane} & 28u) | (({fields}u >> (2u * ({lane} & 3u))) & 3u))")
        }
        0xc000..=0xdfff => {
            let count = (pattern >> 5) & 31;
            let delta = if pattern & 0x400 == 0 {
                count
            } else {
                (32 - count) & 31
            };
            format!("(({lane} + {delta}u) & 31u)")
        }
        _ => {
            let mask = pattern & 31;
            let shift = mask.count_ones();
            format!("(((reverse_bits({lane}) >> 27u) >> {shift}u) | ({lane} & {mask}u))")
        }
    }
}

/// Threadgroup-memory dword index of an effective byte address in the wave's
/// bounded LDS partition. Verification has already proved alignment and bounds.
fn ds_index(address: Value, offset: u32) -> String {
    if offset == 0 {
        ds_index_expression(&format!("{address}"))
    } else {
        ds_index_expression(&format!("({address} + {offset}u)"))
    }
}

fn ds_index_expression(address: &str) -> String {
    format!("xenora_ds_wave_base + (({address}) >> 2u)")
}

/// Emit a Wave32 predicate mask without any cross-thread operation: the thread
/// recomputes the lane-dependent operands of each lane of its own RDNA wave
/// (dispatch indices `(index & ~31) + n`) from those lanes' input words.
/// Absent lanes of a final partial wave contribute 0.
#[allow(clippy::too_many_arguments)]
fn emit_lane_mask(
    msl: &mut String,
    operations: &[(usize, Op)],
    uniform: &[bool],
    finite_facts: &[bool],
    index: usize,
    exec: u32,
    exec_runtime: Option<Value>,
    cone: &mut Vec<bool>,
    pending: &mut Vec<Value>,
    predicate: impl FnOnce(&dyn Fn(Value) -> Name) -> String,
) -> Result<(), CompileError> {
    cone.clear();
    cone.resize(index, false);
    while let Some(value) = pending.pop() {
        if uniform[value.0] || cone[value.0] {
            continue;
        }
        let operation = operations[value.0].1;
        if matches!(
            operation,
            Op::BufferAtomicAdd { .. }
                | Op::BufferAtomicCmpSwap { .. }
                | Op::BufferStore { .. }
                | Op::FlatStore { .. }
                | Op::DsRead { .. }
                | Op::DsAtomic { .. }
                | Op::DsWrite { .. }
                | Op::DsWrite2 { .. }
                | Op::DsBarrier
                | Op::ImageStoreBarrier
        ) {
            return Err(CompileError::Verify {
                offset: operations[index].0,
                reason: "wave-mask recomputation cannot replay a mutable memory operation",
            });
        }
        cone[value.0] = true;
        operation.operands_into(pending);
    }
    let name = |value: Value| {
        if cone[value.0] {
            Name::lane(value.0)
        } else {
            Name::value(value)
        }
    };
    let dest = Value(index);
    let _ = writeln!(msl, "    uint {dest} = 0u;");
    let _ = writeln!(
        msl,
        "    for (uint lane = 0u; lane < 32u; ++lane) {{\n        uint lane_index = (index & ~31u) + lane;\n        if (lane_index >= grid) {{ break; }}"
    );
    for (position, &(_, operation)) in operations[..index].iter().enumerate() {
        if cone[position] {
            let _ = writeln!(
                msl,
                "        uint l{position} = {};",
                operation.expression_with_finite_facts(&name, "lane_index", "lane", &|value| {
                    finite_facts.get(value.0).copied().unwrap_or(false)
                },)
            );
        }
    }
    let pass = predicate(&name);
    match exec_runtime {
        Some(mask) => {
            let _ = writeln!(
                msl,
                "        uint pass = {pass};\n        {dest} |= (({mask} >> lane) & pass) << lane;\n    }}"
            );
        }
        None => {
            let _ = writeln!(
                msl,
                "        uint pass = {pass};\n        {dest} |= ((0x{exec:08x}u >> lane) & pass) << lane;\n    }}"
            );
        }
    }
    Ok(())
}

fn decode_fixture(
    architecture: Architecture,
    bytes: &[u8],
) -> Result<Vec<DecodedInstruction>, CompileError> {
    if bytes.is_empty() || bytes.len() > MAX_CODE_BYTES || !bytes.len().is_multiple_of(4) {
        return Err(CompileError::InvalidLength { bytes: bytes.len() });
    }
    // PHOENIX_NATIVE_BATCH_V9: strip only an unreachable, decoded NOP suffix
    // after the final ENDPGM. Never ignore arbitrary words or branch targets.
    let mut decoded = xenora_decoder::decode(architecture, bytes).map_err(CompileError::Decode)?;
    if let Some(last) = decoded.iter().rposition(|d| !matches!(d.instruction,
        Instruction::ScalarNop { .. } | Instruction::VectorNop)) {
        if matches!(decoded[last].instruction, Instruction::EndProgram) && last + 1 < decoded.len() {
            let tail = decoded[last+1].offset;
            if !decoded[..=last].iter().any(|d| d.branch_target().is_some_and(|t| t >= tail)) {
                decoded.truncate(last+1);
            }
        }
    }
    Ok(decoded)
}

#[derive(Clone, Copy)]
enum ScalarValue {
    Uninitialized,
    Known(u32),
    RuntimeMask(Value),
    /// A wave-uniform value known only at run time.
    Runtime(Value),
    /// The destination of a scalar load without a completed wait.
    Pending(Value),
}

/// SCC during translation.
#[derive(Clone, Copy)]
enum Scc {
    Uninitialized,
    Known(bool),
    /// A wave-uniform 0 or 1 known only at run time.
    Runtime(Value),
}

impl Scc {
    fn known(self, uninitialized: &'static str) -> Result<bool, &'static str> {
        match self {
            Self::Known(value) => Ok(value),
            Self::Runtime(_) => Err("instruction reads a run-time SCC"),
            Self::Uninitialized => Err(uninitialized),
        }
    }
}

/// The code a run-time branch may skip, and its `else` part if there is one.
struct Region {
    /// End of the part being translated, where the paths join after the last.
    end: usize,
    test: &'static str,
    mask: Value,
    /// The VGPRs at the branch.
    before: [Option<Value>; 256],
    /// The VGPRs after the fall-through part, while translating an `else`.
    fallthrough: Option<[Option<Value>; 256]>,
}

fn scalar_load_pending(scalars: &[ScalarValue]) -> bool {
    scalars
        .iter()
        .any(|value| matches!(value, ScalarValue::Pending(_)))
}

#[cfg(test)]
mod finite_legacy_tests {
    use super::{
        Binary, BufferLoadWidth, CompareRelation, Name, Op, Value, VectorBinary, VectorTernary,
        VectorUnary, finite_f32_values,
    };

    fn stream(operations: &[Op]) -> Vec<(usize, Op)> {
        operations
            .iter()
            .enumerate()
            .map(|(index, operation)| (index * 4, *operation))
            .collect()
    }

    /// Facts-aware text of `operations[index]` (a legacy multiply here).
    fn legacy_text(operations: &[(usize, Op)], index: usize) -> String {
        let facts = finite_f32_values(operations);
        let name = |value: Value| Name::value(value);
        operations[index]
            .1
            .expression_with_finite_facts(&name, "", "", &|value| {
                facts.get(value.0).copied().unwrap_or(false)
            })
    }

    /// The no-facts text the pre-existing `expression` entry produces.
    fn plain_text(operations: &[(usize, Op)], index: usize) -> String {
        let name = |value: Value| Name::value(value);
        operations[index].1.expression(&name, "", "")
    }

    #[test]
    fn finite_constant_operand_elides_to_single_test() {
        let operations = stream(&[
            Op::Constant(0x3f80_0000),
            Op::Load(BufferLoadWidth::Dword),
            Op::Binary(
                Binary::Vector(VectorBinary::MulLegacyF32),
                Value(0),
                Value(1),
            ),
        ]);
        assert_eq!(
            legacy_text(&operations, 2),
            "((t0 & 0x7fffffffu) == 0u) ? ((t0 ^ t1) & 0x80000000u) : \
             as_type<uint>(as_type<float>(t0) * as_type<float>(t1))"
        );
        // Mirror image: the finite operand is on the right.
        let operations = stream(&[
            Op::Load(BufferLoadWidth::Dword),
            Op::Constant(0x4000_0000),
            Op::Binary(
                Binary::Vector(VectorBinary::MulLegacyF32),
                Value(0),
                Value(1),
            ),
        ]);
        assert_eq!(
            legacy_text(&operations, 2),
            "((t1 & 0x7fffffffu) == 0u) ? ((t0 ^ t1) & 0x80000000u) : \
             as_type<uint>(as_type<float>(t0) * as_type<float>(t1))"
        );
    }

    #[test]
    fn both_finite_operands_elide_to_plain_product() {
        let operations = stream(&[
            Op::Constant(0x3f80_0000),
            Op::Constant(0x4000_0000),
            Op::Binary(
                Binary::Vector(VectorBinary::MulLegacyF32),
                Value(0),
                Value(1),
            ),
        ]);
        assert_eq!(
            legacy_text(&operations, 2),
            "as_type<uint>(as_type<float>(t0) * as_type<float>(t1))"
        );
    }

    #[test]
    fn derived_abs_neg_operands_elide() {
        // The lifter's ABS/NEG input modifiers are `and x, 0x7fffffff` and
        // `xor x, 0x80000000`; applied to a finite constant both stay finite.
        let operations = stream(&[
            Op::Constant(0xbf80_0000),
            Op::Constant(0x7fff_ffff),
            Op::Binary(Binary::Vector(VectorBinary::And), Value(0), Value(1)),
            Op::Constant(0x8000_0000),
            Op::Binary(Binary::Vector(VectorBinary::Xor), Value(2), Value(3)),
            Op::Load(BufferLoadWidth::Dword),
            Op::Binary(
                Binary::Vector(VectorBinary::MulLegacyF32),
                Value(4),
                Value(5),
            ),
        ]);
        assert_eq!(
            finite_f32_values(&operations),
            [true, false, true, true, true, false, false]
        );
        assert_eq!(
            legacy_text(&operations, 6),
            "((t4 & 0x7fffffffu) == 0u) ? ((t4 ^ t5) & 0x80000000u) : \
             as_type<uint>(as_type<float>(t4) * as_type<float>(t5))"
        );
        // ABS of an unproven source stays unproven: the mask alone is NaN
        // bits, so the `and` rule needs the source side.
        let operations = stream(&[
            Op::Load(BufferLoadWidth::Dword),
            Op::Constant(0x7fff_ffff),
            Op::Binary(Binary::Vector(VectorBinary::And), Value(0), Value(1)),
        ]);
        assert_eq!(finite_f32_values(&operations), [false, false, false]);
    }

    #[test]
    fn unproven_operands_keep_dual_test_byte_for_byte() {
        let operations = stream(&[
            Op::Load(BufferLoadWidth::Dword),
            Op::Load(BufferLoadWidth::Dword),
            Op::Binary(
                Binary::Vector(VectorBinary::MulLegacyF32),
                Value(0),
                Value(1),
            ),
        ]);
        assert_eq!(
            legacy_text(&operations, 2),
            "((t0 & 0x7fffffffu) == 0u || (t1 & 0x7fffffffu) == 0u) ? \
             ((t0 ^ t1) & 0x80000000u) : \
             as_type<uint>(as_type<float>(t0) * as_type<float>(t1))"
        );
        assert_eq!(legacy_text(&operations, 2), plain_text(&operations, 2));
        // Infinity and NaN constants are not finite either.
        for bits in [0x7f80_0000, 0x7fc0_0000] {
            let operations = stream(&[
                Op::Constant(bits),
                Op::Load(BufferLoadWidth::Dword),
                Op::Binary(
                    Binary::Vector(VectorBinary::MulLegacyF32),
                    Value(0),
                    Value(1),
                ),
            ]);
            assert_eq!(legacy_text(&operations, 2), plain_text(&operations, 2));
        }
    }

    #[test]
    fn min_median_and_conversion_derivations_elide() {
        let operations = stream(&[
            Op::Constant(0x3f80_0000),
            Op::Constant(0x4000_0000),
            Op::Binary(Binary::Vector(VectorBinary::MinF32), Value(0), Value(1)),
            Op::Ternary(VectorTernary::Med3F32, Value(0), Value(1), Value(2)),
            Op::Load(BufferLoadWidth::Dword),
            Op::Unary(VectorUnary::ConvertU32ToF32, Value(4)),
            Op::Unary(VectorUnary::TruncateF32, Value(0)),
            Op::Binary(
                Binary::Vector(VectorBinary::MulLegacyF32),
                Value(3),
                Value(5),
            ),
        ]);
        assert_eq!(
            finite_f32_values(&operations),
            [true, true, true, true, false, true, true, false]
        );
        assert_eq!(
            legacy_text(&operations, 7),
            "as_type<uint>(as_type<float>(t3) * as_type<float>(t5))"
        );
        // A minimum against an unproven operand is unproven: the other
        // operand can be -infinity and win the minimum.
        let operations = stream(&[
            Op::Constant(0x3f80_0000),
            Op::Load(BufferLoadWidth::Dword),
            Op::Binary(Binary::Vector(VectorBinary::MinF32), Value(0), Value(1)),
            Op::Binary(
                Binary::Vector(VectorBinary::MulLegacyF32),
                Value(2),
                Value(1),
            ),
        ]);
        assert_eq!(finite_f32_values(&operations), [true, false, false, false]);
        assert_eq!(legacy_text(&operations, 3), plain_text(&operations, 3));
    }

    #[test]
    fn overflow_results_are_unproven() {
        // Finite operands can still overflow: neither the float add nor
        // the legacy product itself is a finiteness proof.
        let operations = stream(&[
            Op::Constant(0x3f80_0000),
            Op::Constant(0x4000_0000),
            Op::Binary(Binary::Vector(VectorBinary::AddF32), Value(0), Value(1)),
            Op::Binary(
                Binary::Vector(VectorBinary::MulLegacyF32),
                Value(0),
                Value(1),
            ),
            Op::Binary(
                Binary::Vector(VectorBinary::MulLegacyF32),
                Value(2),
                Value(3),
            ),
        ]);
        assert_eq!(
            finite_f32_values(&operations),
            [true, true, false, false, false]
        );
        assert_eq!(legacy_text(&operations, 4), plain_text(&operations, 4));
    }

    #[test]
    fn selects_of_finites_are_finite() {
        let operations = stream(&[
            Op::Constant(0x3f80_0000),
            Op::Constant(0x4000_0000),
            Op::MergeLanes {
                mask: 0,
                active: Value(0),
                inactive: Value(1),
            },
            Op::Load(BufferLoadWidth::Dword),
            Op::MergeRuntime {
                mask: Value(3),
                active: Value(0),
                inactive: Value(1),
            },
            Op::MergeLanes {
                mask: 0,
                active: Value(3),
                inactive: Value(1),
            },
            Op::ScalarTest {
                relation: CompareRelation::Less,
                signed: false,
                left: Value(0),
                right: Value(1),
            },
            Op::Reuse(Value(0)),
        ]);
        assert_eq!(
            finite_f32_values(&operations),
            [true, true, true, false, true, false, true, true]
        );
    }
}
