// SPDX-License-Identifier: GPL-3.0-or-later
// PHOENIX_V44_EXPLICIT_NATIVE. This file is included in graphics.rs.
// Typed, independently declared resource identities; no private descriptor
// interpretation, arbitrary pointer chasing, or success-handle fallback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhoenixV44Source {
    Constants {
        parameter: usize,
        register: u32,
        space: u32,
        first: u32,
    },
    /// `dynamic`: PHOENIX_V66 register-offset SMEM reads a 64 KiB window of
    /// the live root; only the guest resource's real bytes are copied.
    Direct {
        parameter: usize,
        register: u32,
        space: u32,
        kind: u32,
        dynamic: bool,
    },
    /// A CBV reached through a descriptor table. `offset` is the descriptor
    /// slot inside the bound table, resolved from the numeric record and then
    /// checked against the root signature's CBV range.
    TableCbv {
        parameter: usize,
        register: u32,
        space: u32,
        offset: u32,
    },
    // Numeric-only bindings preserve native slot identity separately from
    // public register/space bindings. No sentinel register spaces.
    NativeTableCbv {
        parameter: usize,
        offset: u32,
    },
    NativeTableCbvIndexed {
        parameter: usize,
        offset: u32,
        required_bytes: u32,
    },
    NativeTableSrv {
        parameter: usize,
        offset: u32,
    },
    /// PHOENIX_V66_DYNAMIC_DESCRIPTORS: the CBV whose buffer descriptor the
    /// shader selects with a uniform scalar index. `index` is evaluated at
    /// draw time from live root constants; `offset` is the SMEM immediate.
    NativeTableCbvDynamic {
        parameter: usize,
        offset: u32,
        index: xenora_shader::PhoenixV66Index,
        required_bytes: u32,
    },
    /// PHOENIX_V66_DYNAMIC_DESCRIPTORS (SRV form): an 8-dword SRV descriptor
    /// the shader selects with a uniform scalar index. Unlike the CBV form it
    /// is a texture source resolved from the SRV heap at draw time, never a
    /// 64 KiB constant-buffer window, so it carries no `required_bytes`.
    NativeTableSrvDynamic {
        parameter: usize,
        offset: u32,
        index: xenora_shader::PhoenixV66Index,
    },
    /// PHOENIX_V60_INDEXED_CBV: live CBV with an indexed 16-byte element ABI.
    TableCbvIndexed {
        parameter: usize,
        register: u32,
        space: u32,
        offset: u32,
        required_bytes: u32,
    },
    /// An SRV reached through a descriptor table. `offset` is the descriptor
    /// slot inside the bound table; `kind` is the D3D12 range type the numeric
    /// record declared and `dimension` the translated texture kind.
    TableSrv {
        parameter: usize,
        register: u32,
        space: u32,
        offset: u32,
        kind: u32,
        dimension: u32,
    },
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhoenixV44Binding {
    pub metal: u8,
    pub bytes: u32,
    pub visibility: u32,
    pub source: PhoenixV44Source,
}
/// A sampled 2D texture and sampler reached through a descriptor table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhoenixV44Texture {
    /// Metal texture slot inside the owning stage.
    pub texture: u8,
    /// Metal sampler slot inside the owning stage.
    pub sampler: u8,
    pub visibility: u32,
    pub source: PhoenixV44Source,
    pub sampler_source: PhoenixV46SamplerSource,
}
#[derive(Clone, Debug)]
struct PhoenixV44Plan {
    root: GraphicsHandle,
    bindings: Vec<PhoenixV44Binding>,
    textures: Vec<PhoenixV44Texture>,
    color: u32,
    depth: u32,
    depth_state: [u32; 2],
    stencil: [u32; 7],
}
pub struct PhoenixV44Draw<'a> {
    pub prepared: &'a Arc<dyn std::any::Any + Send + Sync>,
    pub vertex_buffers: &'a [AbiBufferStream],
    pub constant_buffers: &'a [AbiBufferStream],
    /// Resolved texture bytes in the translated stage namespace.
    pub textures: &'a [PhoenixV44ResolvedTexture<'a>],
    /// Resolved sampler state in the translated stage namespace.
    pub samplers: &'a [PhoenixV44ResolvedSampler<'a>],
    pub vertex_count: u32,
    pub viewport: (usize, usize),
    pub initial: Option<&'a [u8]>,
    pub clear: [u8; 4],
    pub depth: Option<&'a PhoenixV16MsaaToken>,
    pub depth_state: [u32; 2],
    pub stencil: [u32; 7],
    pub stencil_reference: u32,
}
/// A texture resolved at draw time: format, extent, bytes and stage slot.
pub struct PhoenixV44ResolvedTexture<'a> {
    pub visibility: u32,
    pub slot: u8,
    pub format: TextureFormat,
    pub width: u32,
    pub height: u32,
    pub bytes: &'a [u8],
}
/// A sampler resolved at draw time.
pub struct PhoenixV44ResolvedSampler<'a> {
    pub visibility: u32,
    pub slot: u8,
    pub desc: &'a SamplerDesc,
}
type PhoenixV44Compiler = Arc<
    dyn Fn(
            &[u8],
            &[u8],
            &GraphicsAbi,
            &GraphicsAbi,
            u32,
            u32,
            [u8; 8],
        ) -> Result<CompiledRdna2Pipeline, GraphicsError>
        + Send
        + Sync,
>;
type PhoenixV44Renderer =
    Arc<dyn Fn(&PhoenixV44Draw<'_>) -> Result<Vec<u8>, GraphicsError> + Send + Sync>;

/// One D3D12 descriptor occupies eight dwords. The numeric record states table
/// positions in descriptor dwords, so this is the only conversion used when a
/// root-signature table range agrees with that position.
const PHOENIX_V44_DESCRIPTOR_DWORDS: u32 = 8;

fn phoenix_v44_parameter(b: &PhoenixV44Binding) -> usize {
    match b.source {
        PhoenixV44Source::Constants { parameter, .. }
        | PhoenixV44Source::Direct { parameter, .. }
        | PhoenixV44Source::TableCbv { parameter, .. }
        | PhoenixV44Source::TableCbvIndexed { parameter, .. }
        | PhoenixV44Source::TableSrv { parameter, .. }
        | PhoenixV44Source::NativeTableCbv { parameter, .. }
        | PhoenixV44Source::NativeTableCbvIndexed { parameter, .. }
        | PhoenixV44Source::NativeTableSrv { parameter, .. }
        | PhoenixV44Source::NativeTableCbvDynamic { parameter, .. }
        | PhoenixV44Source::NativeTableSrvDynamic { parameter, .. } => parameter,
    }
}

fn phoenix_v44_unsupported(detail: &str) -> GraphicsError {
    GraphicsError::BackendError(format!("V44 native resource contract unresolved: {detail}"))
}

// PHOENIX_V70_DIAGNOSTICS: per-category rejection totals are always
// preserved; detailed lines are deduplicated by (category, shader identity,
// reason) so repeated pipeline attempts with the same pair and reason log
// once. Categories: 0=DECODE 1=RELOCATE 2=POINTER 3=RESOURCE 4=EXECUTION
// 5=INTERPOLATION.
const PHOENIX_V70_DIAG_NAMES: [&str; 6] = [
    "DECODE",
    "RELOCATE",
    "POINTER",
    "RESOURCE",
    "EXECUTION",
    "INTERPOLATION",
];
struct PhoenixV70Diag {
    total: std::sync::atomic::AtomicUsize,
    seen: std::sync::Mutex<std::collections::BTreeSet<u64>>,
}
impl PhoenixV70Diag {
    const fn new() -> Self {
        Self {
            total: std::sync::atomic::AtomicUsize::new(0),
            seen: std::sync::Mutex::new(std::collections::BTreeSet::new()),
        }
    }
}
static PHOENIX_V70_DIAGS: [PhoenixV70Diag; 6] = [
    PhoenixV70Diag::new(),
    PhoenixV70Diag::new(),
    PhoenixV70Diag::new(),
    PhoenixV70Diag::new(),
    PhoenixV70Diag::new(),
    PhoenixV70Diag::new(),
];
/// Record one rejection in `category` for shader pair identity `identity`.
/// The total always increments. A detailed line is emitted (under
/// XENORA_SLOT86_TRACE) only for the first occurrence of each distinct
/// (identity, reason) key in that category, up to a bounded distinct-key
/// budget per category; suppressed repeats still advance the total, which
/// is reported in a periodic counter line.
fn phoenix_v70_diag(category: usize, identity: u64, reason: &str) {
    use std::hash::{Hash, Hasher};
    use std::sync::atomic::Ordering;
    let diag = &PHOENIX_V70_DIAGS[category];
    let total = diag.total.fetch_add(1, Ordering::Relaxed) + 1;
    if std::env::var_os("XENORA_SLOT86_TRACE").is_none() {
        return;
    }
    let mut hasher = std::hash::DefaultHasher::new();
    category.hash(&mut hasher);
    identity.hash(&mut hasher);
    reason.hash(&mut hasher);
    let key = hasher.finish();
    let fresh = match diag.seen.lock() {
        Ok(mut seen) => seen.len() < 1024 && seen.insert(key),
        Err(_) => false,
    };
    if fresh {
        eprintln!(
            "[PHOENIX-V70-{}] identity={identity:#x} total={total} reason={reason}",
            PHOENIX_V70_DIAG_NAMES[category]
        );
    } else if total % 1024 == 0 {
        phoenix_v70_diag_totals();
    }
}

/// Current per-category rejection totals. Totals always advance, including
/// for rejections whose detailed line was deduplicated away above.
pub fn phoenix_v70_diag_totals() {
    use std::sync::atomic::Ordering;
    let mut line = String::from("[PHOENIX-V70-TOTALS]");
    for (i, diag) in PHOENIX_V70_DIAGS.iter().enumerate() {
        line.push_str(&format!(
            " {}={}",
            PHOENIX_V70_DIAG_NAMES[i],
            diag.total.load(Ordering::Relaxed)
        ));
    }
    eprintln!("{line}");
}
fn phoenix_v70_identity(vertex: &[u8], pixel: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::hash::DefaultHasher::new();
    vertex.hash(&mut hasher);
    pixel.hash(&mut hasher);
    hasher.finish()
}

// A table offset is in *public descriptor slots*, not native metadata dwords.
// Find the exact CBV register and register space; APPEND is handled by RTS0.
// Only the authored explicit path uses register lookup; numeric records state
// the descriptor slot, which is disambiguated by `phoenix_v44_cbv_slot`.
#[cfg(test)]
fn phoenix_v44_cbv_offset(
    ranges: &[Rts0Range],
    register: u32,
    space: u32,
) -> Result<u32, GraphicsError> {
    let offsets = RootSignature::table_offsets(ranges)?;
    let mut found = None;
    for (r, base) in ranges.iter().zip(offsets) {
        if r.kind != 2 || r.space != space || r.flags & !1 != 0 {
            continue;
        }
        let Some(delta) = register.checked_sub(r.register) else {
            continue;
        };
        if delta >= r.count {
            continue;
        }
        let offset = base
            .checked_add(delta)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if found.replace(offset).is_some() {
            return Err(GraphicsError::InvalidDescriptor);
        }
    }
    found.ok_or(GraphicsError::InvalidDescriptor)
}

// Validate a descriptor slot against the CBV ranges and recover the register
// space the range declares. Both the slot and the numeric register must agree;
// a register alone is not enough because a table can expose the same register
// in more than one range.
fn phoenix_v44_cbv_slot(
    ranges: &[Rts0Range],
    offset: u32,
    register: u32,
) -> Result<u32, GraphicsError> {
    let offsets = RootSignature::table_offsets(ranges)?;
    let mut found = None;
    for (r, base) in ranges.iter().zip(offsets) {
        if r.kind != 2 || r.flags & !1 != 0 {
            continue;
        }
        let end = base
            .checked_add(r.count)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if offset < base || offset >= end {
            continue;
        }
        if r.register.checked_add(offset - base) != Some(register) {
            continue;
        }
        if found.replace(r.space).is_some() {
            return Err(GraphicsError::InvalidDescriptor);
        }
    }
    found.ok_or(GraphicsError::InvalidDescriptor)
}

fn phoenix_v44_check_binding(
    layout: &RootSignature,
    b: &PhoenixV44Binding,
) -> Result<Option<u32>, GraphicsError> {
    if b.metal == 0
        || b.metal >= 30
        || b.bytes == 0
        || b.bytes % 4 != 0
        || b.bytes > 65536
        || !matches!(b.visibility, 1 | 5)
    {
        return Err(GraphicsError::InvalidDescriptor);
    }
    let p = layout
        .model
        .parameters
        .get(phoenix_v44_parameter(b))
        .ok_or(GraphicsError::InvalidDescriptor)?;
    if p.visibility != 0 && u32::from(p.visibility) != b.visibility {
        return Err(GraphicsError::InvalidDescriptor);
    }
    match (&p.binding, &b.source) {
        (
            Binding::Constants {
                register,
                space,
                count,
            },
            PhoenixV44Source::Constants {
                register: r,
                space: s,
                first,
                ..
            },
        ) if register == r
            && space == s
            && first
                .checked_add(b.bytes / 4)
                .is_some_and(|end| end <= *count) =>
        {
            Ok(None)
        }
        (
            Binding::Descriptor {
                kind,
                register,
                space,
                flags: 0,
            },
            PhoenixV44Source::Direct {
                kind: k,
                register: r,
                space: s,
                ..
            },
        ) if kind == k && register == r && space == s && matches!(*kind, 2 | 3) => Ok(None),
        (Binding::Table(_), PhoenixV44Source::NativeTableCbv { parameter, offset })
        | (
            Binding::Table(_),
            PhoenixV44Source::NativeTableCbvIndexed {
                parameter, offset, ..
            },
        ) => {
            phoenix_v64_validate_slot(layout, *parameter, *offset, b.visibility, false)?;
            Ok(Some(*offset))
        }
        (Binding::Table(_), PhoenixV44Source::NativeTableCbvDynamic { .. }) => {
            if !phoenix_v64_enabled() {
                return Err(GraphicsError::Unsupported(
                    "V66 dynamic descriptor requires the V64 native table path",
                ));
            }
            if b.bytes != 65536 {
                return Err(GraphicsError::InvalidDescriptor);
            }
            Ok(None)
        }
        // SRV counterpart of the dynamic CBV arm: same native-table gate, but
        // the descriptor is resolved from the SRV heap (sampler=false) by the
        // texture plan at draw time, so there is no 64 KiB buffer extent to
        // require here. It must never be admitted as a CBV binding.
        (Binding::Table(_), PhoenixV44Source::NativeTableSrvDynamic { .. }) => {
            if !phoenix_v64_enabled() {
                return Err(GraphicsError::Unsupported(
                    "V66 dynamic descriptor requires the V64 native table path",
                ));
            }
            Ok(None)
        }
        (
            Binding::Table(ranges),
            PhoenixV44Source::TableCbv {
                register,
                space,
                offset,
                ..
            },
        )
        | (
            Binding::Table(ranges),
            PhoenixV44Source::TableCbvIndexed {
                register,
                space,
                offset,
                ..
            },
        ) => {
            if phoenix_v44_cbv_slot(ranges, *offset, *register)? != *space {
                return Err(GraphicsError::InvalidDescriptor);
            }
            Ok(Some(*offset))
        }
        _ => Err(GraphicsError::InvalidDescriptor),
    }
}

impl GraphicsContext {
    pub fn set_phoenix_v44_backend<C, R>(&mut self, compiler: C, renderer: R)
    where
        C: Fn(
                &[u8],
                &[u8],
                &GraphicsAbi,
                &GraphicsAbi,
                u32,
                u32,
                [u8; 8],
            ) -> Result<CompiledRdna2Pipeline, GraphicsError>
            + Send
            + Sync
            + 'static,
        R: Fn(&PhoenixV44Draw<'_>) -> Result<Vec<u8>, GraphicsError> + Send + Sync + 'static,
    {
        self.phoenix_v44_compiler = Some(Arc::new(compiler));
        self.phoenix_v44_renderer = Some(Arc::new(renderer));
        self.backend_id = GraphicsBackendId::MetalNative;
        if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
            eprintln!("[PHOENIX-V46-BACKEND] explicit native compiler/renderer installed");
        }
    }

    // Derive only the established direct-pointer, literal-root and
    // descriptor-table-CBV contracts. Any other numeric root/used form is
    // rejected with the exact evidence, never guessed.
    #[cfg(test)]
    fn phoenix_v44_stage(
        code: &[u8],
        record: &crate::cci::NativeRecordCensus,
        layout: &RootSignature,
        base: &GraphicsAbi,
        next: &mut u8,
        bindings: &mut Vec<PhoenixV44Binding>,
    ) -> Result<GraphicsAbi, GraphicsError> {
        Self::phoenix_v66_stage(code, record, layout, base, next, bindings, &[], &[])
    }

    /// The V44 stage contract plus PHOENIX_V66 dynamic descriptor transfers
    /// proven by [`xenora_shader::phoenix_v66_dynamic_table_loads`].
    fn phoenix_v66_stage(
        code: &[u8],
        record: &crate::cci::NativeRecordCensus,
        layout: &RootSignature,
        base: &GraphicsAbi,
        next: &mut u8,
        bindings: &mut Vec<PhoenixV44Binding>,
        dynamic: &[xenora_shader::PhoenixV66DynamicTransfer],
        origin_of_used: &[Option<u8>],
    ) -> Result<GraphicsAbi, GraphicsError> {
        let visibility = match record.slot {
            "VS" => 1,
            "PS" => 5,
            _ => return Err(GraphicsError::InvalidDescriptor),
        };
        if record.roots.len() != record.root_count as usize
            || record.used.len() != record.resource_count as usize
            || record.roots.len() > 64
            || record.used.len() > 64
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        // A descriptor-table stage legitimately performs `s_buffer_load` reads.
        // A stage that names no table root must still present raw pointer loads.
        let allow_descriptors = record.roots.iter().any(|r| matches!(r.kind, 3 | 5));
        let code = xenora_shader::phoenix_v33b_graphics_code(code, record.wave32)
            .map_err(GraphicsError::Unsupported)?;
        let (mut extents, mut dynamic_roots) = xenora_shader::phoenix_v66_stage_pointers(
            code,
            allow_descriptors,
            phoenix_v66_dynamic_smem_enabled(),
        )
        .map_err(GraphicsError::Unsupported)?;
        // PHOENIX_V65_SCALAR_SSA: only the numeric native table path opts in.
        let (mut descriptor_loads, mut dynamic_cbvs) =
            xenora_shader::phoenix_v65_descriptor_contract(code, phoenix_v64_enabled())
                .map_err(GraphicsError::Unsupported)?;
        let mut indexed = xenora_shader::phoenix_v60_indexed_resources(code)
            .map_err(GraphicsError::Unsupported)?;
        let mut abi = base.clone();
        if visibility == 5 {
            abi.vertex_buffers.clear();
            abi.vertex_attributes.clear();
        }
        // Pass 1: literal-root constants and direct descriptor roots.
        for r in &record.roots {
            // Static-sampler records are not public root parameters.
            if matches!(r.kind, 4 | 6) {
                continue;
            }
            let parameter = usize::from(r.root_slot);
            let p = layout
                .model
                .parameters
                .get(parameter)
                .ok_or(GraphicsError::InvalidDescriptor)?;
            let (bytes, source) = match (&p.binding, r.kind) {
                (
                    Binding::Constants {
                        register,
                        space,
                        count,
                    },
                    0,
                ) if *register == r.register
                    && r.words > 0
                    && r.words <= 32
                    && r.table_offset_dwords
                        .checked_add(r.words)
                        .is_some_and(|end| end <= *count) =>
                {
                    if u32::from(r.user_data) + r.words > 106 {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    (
                        r.words * 4,
                        PhoenixV44Source::Constants {
                            parameter,
                            register: *register,
                            space: *space,
                            first: r.table_offset_dwords,
                        },
                    )
                }
                (
                    Binding::Descriptor {
                        kind,
                        register,
                        space,
                        flags: 0,
                    },
                    1,
                ) if matches!(*kind, 2 | 3)
                    && *register == r.register
                    && r.words == 2
                    && r.table_offset_dwords == 0 =>
                {
                    let Some(bytes) = extents.remove(&r.user_data) else {
                        if record
                            .used
                            .iter()
                            .any(|u| u.root_slot == r.root_slot && u.register == r.register)
                        {
                            return Err(GraphicsError::Unsupported(
                                "V44 direct resource without static extent",
                            ));
                        }
                        continue;
                    };
                    let dynamic = dynamic_roots.remove(&r.user_data);
                    if dynamic && bytes != 65536 {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    (
                        bytes,
                        PhoenixV44Source::Direct {
                            parameter,
                            register: *register,
                            space: *space,
                            kind: *kind,
                            dynamic,
                        },
                    )
                }
                // Table CBVs are derived once per used record, below.
                (Binding::Table(_), 3 | 5) => continue,
                // Sampler heaps carry no CBV; reject only when referenced.
                (_, 6) => continue,
                _ => {
                    return Err(phoenix_v44_unsupported(&format!(
                        "root kind={} root_slot={} register={} words={} binding={:?}",
                        r.kind, r.root_slot, r.register, r.words, p.binding
                    )));
                }
            };
            Self::phoenix_v44_push_binding(
                layout,
                &mut abi,
                bindings,
                next,
                visibility,
                bytes,
                r.user_data,
                r.words,
                source,
            )?;
        }
        // Pass 2: descriptor-table CBVs. Each used CBV names a table register;
        // the numeric `table_offset_dwords` and the root-signature range must
        // agree on the same descriptor slot.
        for (ui, u) in record.used.iter().enumerate() {
            match (u.root_kind, u.kind) {
                (1, 0 | 2) => {
                    phoenix_v46_matching_root(record, u)?;
                    if u.descriptor_words!=4 || !bindings.iter().any(|b|b.visibility==visibility&&matches!(b.source,PhoenixV44Source::Direct{parameter,register,..} if parameter==usize::from(u.root_slot)&&register==u.register)){return Err(GraphicsError::InvalidDescriptor);}
                    continue;
                }
                (0, 2) => {
                    // PHOENIX_V51_MASK_RESOURCE: root kind 0 is accepted only
                    // when the exact public declaration is literal constants.
                    // No descriptor loads or raw pointers may alias this span.
                    let r = phoenix_v46_matching_root(record, u)?;
                    let p = layout
                        .model
                        .parameters
                        .get(usize::from(r.root_slot))
                        .ok_or(GraphicsError::InvalidDescriptor)?;
                    let Binding::Constants {
                        register,
                        space: _,
                        count,
                    } = &p.binding
                    else {
                        return Err(GraphicsError::InvalidDescriptor);
                    };
                    if *register != r.register
                        || r.words == 0
                        || r.words > 32
                        || r.table_offset_dwords
                            .checked_add(r.words)
                            .is_none_or(|e| e > *count)
                    {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    let start = u16::from(r.user_data);
                    let end = start + r.words as u16;
                    let aliases = |base: u8, width: u16| {
                        u16::from(base) < end && start < u16::from(base) + width
                    };
                    if end > 106
                        || extents.keys().any(|&base| aliases(base, 2))
                        || descriptor_loads.keys().any(|&base| aliases(base, 4))
                    {
                        return Err(phoenix_v44_unsupported(
                            "V51 literal root used as pointer or descriptor",
                        ));
                    }
                    if !(start..end).all(|reg| {
                        abi.scalar_constants
                            .iter()
                            .any(|c| u16::from(c.sgpr) == reg)
                    }) {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    // Actual register reads are verified by the graphics SSA
                    // lifter, and live root dwords by phoenix_v44_constants.
                    continue;
                }
                (3 | 5, 2) => {
                    let parameter = usize::from(u.root_slot);
                    let p = layout
                        .model
                        .parameters
                        .get(parameter)
                        .ok_or(GraphicsError::InvalidDescriptor)?;
                    let Binding::Table(ranges) = &p.binding else {
                        return Err(GraphicsError::InvalidDescriptor);
                    };
                    // The used record must name exactly one matching table root.
                    let r = phoenix_v46_matching_root(record, u)?;
                    if !matches!(r.words, 1 | 2) || u.descriptor_words != 4 {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    // PHOENIX_V66: a CBV the shader selects dynamically from
                    // this table is bound below by its dynamic transfer.
                    if u.user_data == r.user_data
                        && dynamic
                            .iter()
                            .any(|t| t.root == r.user_data && t.dwords == 4)
                    {
                        continue;
                    }
                    let native = phoenix_v64_enabled();
                    let offset = if native {
                        phoenix_v64_native_slot(
                            layout,
                            parameter,
                            u.table_offset_dwords,
                            visibility,
                            false,
                        )?
                    } else {
                        phoenix_v61_table_slot(ranges, u.table_offset_dwords, u.register, 2)?
                    };
                    if native {
                        phoenix_v64_trace(record.slot, u, offset);
                    }
                    // The shader must actually perform the scalar-buffer load
                    // that this record claims; otherwise the binding is inert.
                    let scalar_extent = descriptor_loads.remove(&u.user_data);
                    let is_indexed = indexed.remove(&u.user_data);
                    let is_dynamic = dynamic_cbvs.remove(&u.user_data);
                    if is_indexed || is_dynamic {
                        // A nonzero native stride is direct evidence. Zero is
                        // unspecified; the canonical float4 CBV layout is a
                        // deliberately opt-in experiment, never a silent guess.
                        if is_indexed
                            && u.stride != 16
                            && !(u.stride == 0
                                && std::env::var_os("XENORA_PHOENIX_V60_CBV_STRIDE16")
                                    .is_some_and(|v| v == "1"))
                        {
                            return Err(phoenix_v44_unsupported(&format!(
                                "V60 indexed CBV stride={} sgpr={} register={}",
                                u.stride, u.user_data, u.register
                            )));
                        }
                        let required_bytes = scalar_extent.unwrap_or(0);
                        let source = if native {
                            PhoenixV44Source::NativeTableCbvIndexed {
                                parameter,
                                offset,
                                required_bytes,
                            }
                        } else {
                            let space = phoenix_v44_cbv_slot(ranges, offset, u.register)?;
                            PhoenixV44Source::TableCbvIndexed {
                                parameter,
                                register: u.register,
                                space,
                                offset,
                                required_bytes,
                            }
                        };
                        Self::phoenix_v44_push_binding(
                            layout,
                            &mut abi,
                            bindings,
                            next,
                            visibility,
                            65536,
                            u.user_data,
                            4,
                            source,
                        )?;
                        if let Some(Some(oi)) = origin_of_used.get(ui) {
                            if let Some(b) = bindings.last() {
                                abi.descriptor_origin_slots
                                    .push((u.user_data, *oi, b.metal));
                            }
                        }
                        if is_indexed {
                            abi.indexed_cbvs.push(u.user_data);
                        }
                        if is_dynamic && std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                            static COUNT: std::sync::atomic::AtomicUsize =
                                std::sync::atomic::AtomicUsize::new(0);
                            if COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 64 {
                                eprintln!(
                                    "[PHOENIX-V65-DYNAMIC-CBV] stage={} sgpr={} table_dw={}",
                                    record.slot, u.user_data, u.table_offset_dwords
                                );
                            }
                        }
                        if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                            static COUNT: std::sync::atomic::AtomicUsize =
                                std::sync::atomic::AtomicUsize::new(0);
                            if COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 64 {
                                eprintln!(
                                    "[PHOENIX-V60-INDEXED-CBV] stage={} sgpr={} table_dw={} stride_meta={} stride=16",
                                    record.slot, u.user_data, u.table_offset_dwords, u.stride
                                );
                            }
                        }
                        continue;
                    }
                    let Some(bytes) = scalar_extent else {
                        return Err(phoenix_v44_unsupported(&format!(
                            "table CBV used without unique s_buffer_load sgpr={} register={}",
                            u.user_data, u.register
                        )));
                    };
                    // Four descriptor dwords encode a view, not its byte extent.
                    let source = if native {
                        PhoenixV44Source::NativeTableCbv { parameter, offset }
                    } else {
                        let space = phoenix_v44_cbv_slot(ranges, offset, u.register)?;
                        PhoenixV44Source::TableCbv {
                            parameter,
                            register: u.register,
                            space,
                            offset,
                        }
                    };
                    Self::phoenix_v44_push_binding(
                        layout,
                        &mut abi,
                        bindings,
                        next,
                        visibility,
                        bytes,
                        u.user_data,
                        4,
                        source,
                    )?;
                    if let Some(Some(oi)) = origin_of_used.get(ui) {
                        if let Some(b) = bindings.last() {
                            abi.descriptor_origin_slots
                                .push((u.user_data, *oi, b.metal));
                        }
                    }
                }
                // PHOENIX_V63_ROOT_LIFETIME: administrative used record for
                // an explicitly bound literal root; preserve its actual extent.
                (0, 2) => {
                    let r = phoenix_v46_matching_root(record, u)?;
                    let parameter = usize::from(u.root_slot);
                    let p = layout
                        .model
                        .parameters
                        .get(parameter)
                        .ok_or(GraphicsError::InvalidDescriptor)?;
                    let Binding::Constants {
                        register, count, ..
                    } = &p.binding
                    else {
                        return Err(GraphicsError::InvalidDescriptor);
                    };
                    if *register!=u.register||r.words==0||r.table_offset_dwords.checked_add(r.words).is_none_or(|n|n>*count)||u.descriptor_words!=4||
                        !bindings.iter().any(|b|b.visibility==visibility&&matches!(b.source,PhoenixV44Source::Constants{parameter:p,register,first,..} if p==parameter&&register==u.register&&first==r.table_offset_dwords)&&b.bytes==r.words*4){
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    continue;
                }
                (3 | 5, 0 | 1) | (4, 1) => continue, // separately resolved by V46 sample plan
                (3, k) => {
                    return Err(phoenix_v44_unsupported(&format!(
                        "descriptor-table used kind={k} (Srv/Sampler/Uav) root_slot={} register={}",
                        u.root_slot, u.register
                    )));
                }
                (6, k) => {
                    return Err(phoenix_v44_unsupported(&format!(
                        "sampler-heap used kind={k} root_slot={} register={}",
                        u.root_slot, u.register
                    )));
                }
                (rk, k) => {
                    return Err(phoenix_v44_unsupported(&format!(
                        "used kind={k} root_kind={rk} root_slot={} register={}",
                        u.root_slot, u.register
                    )));
                }
            }
        }
        // PHOENIX_V70_DESC_LIFETIME: per-destination sequence over the full
        // transfer list (matching the tag encoding in relocation); kind-6
        // sampler transfers are skipped here and planned by the texture plan.
        let mut dyn_seq: std::collections::BTreeMap<u8, u8> = std::collections::BTreeMap::new();
        for t in dynamic {
            let seq = {
                let e = dyn_seq.entry(t.dst).or_insert(0);
                let v = *e;
                *e += 1;
                v
            };
            if record
                .roots
                .iter()
                .any(|r| r.kind == 6 && r.user_data == t.root)
            {
                continue;
            }
            if !phoenix_v64_enabled() {
                return Err(phoenix_v44_unsupported(
                    "V66 dynamic descriptor requires the V64 native table path",
                ));
            }
            let mut roots = record
                .roots
                .iter()
                .filter(|r| matches!(r.kind, 3 | 5) && r.user_data == t.root);
            let r = roots.next().ok_or(GraphicsError::InvalidDescriptor)?;
            if roots.next().is_some() || !matches!(r.words, 1 | 2) {
                return Err(GraphicsError::InvalidDescriptor);
            }
            let parameter = usize::from(r.root_slot);
            if !matches!(
                layout.model.parameters.get(parameter).map(|p| &p.binding),
                Some(Binding::Table(_))
            ) {
                return Err(GraphicsError::InvalidDescriptor);
            }
            if !matches!(t.dwords, 4 | 8) {
                return Err(GraphicsError::InvalidDescriptor);
            }
            if t.dwords == 8 {
                // An 8-dword transfer is a dynamically selected SRV descriptor,
                // not a CBV: it binds through the texture plan/sampled path,
                // never as a constant-buffer binding here. Root identity and
                // width were validated above; a non-kind-3 root or unaligned
                // destination remains a hard reject.
                if r.kind != 3 || t.dst % 4 != 0 {
                    return Err(GraphicsError::InvalidDescriptor);
                }
                if indexed.contains(&t.dst) {
                    return Err(phoenix_v44_unsupported(&format!(
                        "V66 dynamic SRV descriptor s{} is read by buffer_load, not image_sample",
                        t.dst
                    )));
                }
                continue;
            }
            if indexed.contains(&t.dst) {
                return Err(phoenix_v44_unsupported(&format!(
                    "V66 dynamic descriptor s{} is read by buffer_load, not s_buffer_load",
                    t.dst
                )));
            }
            let index = t
                .index
                .bind_entries(|sgpr| {
                    abi.scalar_constants
                        .iter()
                        .find(|c| c.sgpr == sgpr)
                        .map(|c| (c.slot, c.word))
                })
                .map_err(|sgpr| {
                    phoenix_v44_unsupported(&format!(
                        "V66 descriptor index reads s{sgpr}, which is not a bound root constant"
                    ))
                })?;
            let required_bytes = descriptor_loads.remove(&t.dst).unwrap_or(0);
            dynamic_cbvs.remove(&t.dst);
            if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                eprintln!(
                    "[PHOENIX-V66-DYNAMIC-DESCRIPTOR] stage={} root=s{} parameter={parameter} dst=s{} offset={:#x} index={:?}",
                    record.slot,
                    t.root,
                    t.dst,
                    t.offset,
                    index.steps()
                );
            }
            Self::phoenix_v44_push_binding(
                layout,
                &mut abi,
                bindings,
                next,
                visibility,
                65536,
                t.dst,
                4,
                PhoenixV44Source::NativeTableCbvDynamic {
                    parameter,
                    offset: t.offset,
                    index,
                    required_bytes,
                },
            )?;
            if let Some(b) = bindings.last() {
                abi.descriptor_origin_slots.push((t.dst, 8 + seq, b.metal));
            }
        }
        if !dynamic_roots.is_empty() {
            return Err(phoenix_v44_unsupported(&format!(
                "V66 dynamic SMEM root is not a direct CBV/SRV: {dynamic_roots:?}"
            )));
        }
        if !extents.is_empty() {
            return Err(GraphicsError::Unsupported("V44 unbound scalar pointer"));
        }
        if !descriptor_loads.is_empty() {
            return Err(GraphicsError::Unsupported(
                "V46 unbound scalar descriptor load",
            ));
        }
        if !indexed.is_empty() {
            return Err(phoenix_v44_unsupported(&format!(
                "V60 indexed buffer lacks typed CBV: {indexed:?}"
            )));
        }
        if !dynamic_cbvs.is_empty() {
            return Err(phoenix_v44_unsupported(&format!(
                "V65 dynamic scalar load lacks typed CBV: {dynamic_cbvs:?}"
            )));
        }
        xenora_shader::validate_graphics_abi(&abi)
            .map_err(|e| GraphicsError::BackendError(format!("V44 stage ABI: {e}")))?;
        Ok(abi)
    }

    fn phoenix_v44_push_binding(
        layout: &RootSignature,
        abi: &mut GraphicsAbi,
        bindings: &mut Vec<PhoenixV44Binding>,
        next: &mut u8,
        visibility: u32,
        bytes: u32,
        user_data: u8,
        words: u32,
        source: PhoenixV44Source,
    ) -> Result<(), GraphicsError> {
        if *next >= 30 {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let metal = *next;
        *next += 1;
        let b = PhoenixV44Binding {
            metal,
            bytes,
            visibility,
            source,
        };
        phoenix_v44_check_binding(layout, &b)?;
        if abi.constant_buffers.iter().any(|c| c.slot == metal) {
            return Err(GraphicsError::InvalidDescriptor);
        }
        abi.constant_buffers.push(xenora_shader::ConstantBuffer {
            slot: metal,
            size: bytes,
        });
        if matches!(source, PhoenixV44Source::Constants { .. }) {
            if bytes / 4 != words
                || u32::from(user_data)
                    .checked_add(words)
                    .is_none_or(|end| end > 106)
            {
                return Err(GraphicsError::InvalidDescriptor);
            }
            for word in 0..words {
                abi.scalar_constants.push(xenora_shader::ScalarConstant {
                    sgpr: user_data + word as u8,
                    slot: metal,
                    word,
                });
            }
        } else {
            abi.scalar_buffers.push(xenora_shader::ScalarBuffer {
                sgpr: user_data,
                slot: metal,
            });
        }
        bindings.push(b);
        Ok(())
    }

    fn phoenix_v44_create_numeric(
        &mut self,
        device: GraphicsHandle,
        vertex: &[u8],
        pixel: &[u8],
        vs: &crate::cci::NativeRecordCensus,
        ps: &crate::cci::NativeRecordCensus,
        root: GraphicsHandle,
        spec: &crate::graphics_pipeline::PipelineSpec,
        depth_state: [u32; 2],
        stencil: [u32; 7],
    ) -> Result<GraphicsHandle, GraphicsError> {
        if vs.slot != "VS"
            || ps.slot != "PS"
            || !spec.abi.scalar_constants.is_empty()
            || !spec.abi.scalar_buffers.is_empty()
            || !spec.abi.constant_buffers.is_empty()
            || !spec.abi.texture_bindings.is_empty()
        {
            return Err(phoenix_v61_invalid());
        }
        let layout = self
            .root_signatures
            .get(&root)
            .ok_or_else(|| phoenix_v61_invalid())?;
        // Exact-key hit: skip extent/relocate/stage/sample/texture planning
        // and go straight to the explicit create below, which still applies
        // the device and render-target gates to this attempt's own state.
        let plan_cache_key = phoenix_v44_plan_cache_key(vertex, pixel, vs, ps, layout, &spec.abi);
        if let Some(cached) = phoenix_v44_plan_cache_get(&plan_cache_key) {
            return self.phoenix_v46_create_explicit(
                device,
                &cached.vertex,
                &cached.pixel,
                root,
                spec,
                &cached.vertex_abi,
                &cached.pixel_abi,
                cached.bindings,
                cached.textures,
                depth_state,
                stencil,
            );
        }
        // PHOENIX_V47_SHADER_EXECUTION: both stages use one executable extent.
        // PHOENIX_V70_DIAGNOSTICS: per-category totals with (identity,
        // reason) deduplication, alongside the existing V46/V37.1 lines.
        let v70_id = phoenix_v70_identity(vertex, pixel);
        let vertex = xenora_shader::phoenix_v47_graphics_extent(vertex).map_err(|e| {
            phoenix_v70_diag(0, v70_id, &format!("stage=VS {e}"));
            GraphicsError::BackendError(format!("V47 VS decode: {e}"))
        })?;
        let pixel = xenora_shader::phoenix_v47_graphics_extent(pixel).map_err(|e| {
            phoenix_v70_diag(0, v70_id, &format!("stage=PS {e}"));
            GraphicsError::BackendError(format!("V47 PS decode: {e}"))
        })?;
        let (vcode, vrecord, vdynamic, vorigins) =
            phoenix_v50_relocate_stage(vertex, vs).map_err(|e| {
                phoenix_v70_diag(1, v70_id, &format!("stage=VS {e:?}"));
                e
            })?;
        let (pcode, precord, pdynamic, porigins) =
            phoenix_v50_relocate_stage(pixel, ps).map_err(|e| {
                phoenix_v70_diag(1, v70_id, &format!("stage=PS {e:?}"));
                e
            })?;
        // PHOENIX_V70_DYNAMIC_SAMPLER: split proven dynamic transfers by
        // entry-root kind before the records are shadowed by relocated ones.
        let (_vdynamic_cbv, vdynamic_samplers, vdynamic_srvs) =
            phoenix_v70_partition_dynamic(vs, &vdynamic)?;
        let (_pdynamic_cbv, pdynamic_samplers, pdynamic_srvs) =
            phoenix_v70_partition_dynamic(ps, &pdynamic)?;
        let (vertex, pixel, vs, ps) = (vcode.as_slice(), pcode.as_slice(), &vrecord, &precord);
        let mut next = 1;
        let mut bindings = Vec::new();
        phoenix_v62_root_contract(root, vs, layout);
        phoenix_v62_root_contract(root, ps, layout);
        let v = Self::phoenix_v66_stage(
            vertex,
            vs,
            layout,
            &spec.abi,
            &mut next,
            &mut bindings,
            &vdynamic,
            &vorigins,
        )
        .map_err(|e| {
            let m = if format!("{e:?}").contains("SMEM") || format!("{e:?}").contains("pointer") {
                2
            } else {
                3
            };
            phoenix_v70_diag(m, v70_id, &format!("stage=VS {e:?}"));
            phoenix_v63_stage_error("VS", vs, e)
        })?;
        let mut p = Self::phoenix_v66_stage(
            pixel,
            ps,
            layout,
            &spec.abi,
            &mut next,
            &mut bindings,
            &pdynamic,
            &porigins,
        )
        .map_err(|e| {
            let m = if format!("{e:?}").contains("SMEM") || format!("{e:?}").contains("pointer") {
                2
            } else {
                3
            };
            phoenix_v70_diag(m, v70_id, &format!("stage=PS {e:?}"));
            phoenix_v63_stage_error("PS", ps, e)
        })?;
        let pairs =
            xenora_shader::phoenix_v46_sample_pairs(pixel).map_err(GraphicsError::Unsupported)?;
        let vpairs =
            xenora_shader::phoenix_v46_sample_pairs(vertex).map_err(GraphicsError::Unsupported)?;
        // Bind dynamic sampler indices against each stage's own scalar
        // constants: the index program reads that stage's entry user data,
        // so a vertex-stage index must never resolve through pixel bindings.
        let bind_dynamic_samplers =
            |list: &[PhoenixV70DynamicSampler],
             abi: &xenora_shader::GraphicsAbi,
             stage: &str|
             -> Result<Vec<PhoenixV70DynamicSampler>, GraphicsError> {
                let mut out = Vec::with_capacity(list.len());
                for d in list {
                    let index=d.index.bind_entries(|sgpr|abi.scalar_constants.iter().find(|c|c.sgpr==sgpr).map(|c|(c.slot,c.word)))
                    .map_err(|sgpr|phoenix_v44_unsupported(&format!("V70 dynamic sampler index ({stage}) reads s{sgpr}, which is not a bound root constant")))?;
                    out.push(PhoenixV70DynamicSampler { index, ..*d });
                }
                Ok(out)
            };
        let vdynamic_samplers = bind_dynamic_samplers(&vdynamic_samplers, &v, "VS")?;
        let pdynamic_samplers = bind_dynamic_samplers(&pdynamic_samplers, &p, "PS")?;
        // Same per-stage binding for dynamic SRV indices (see above).
        let bind_dynamic_srvs = |list: &[PhoenixV70DynamicSrv],
                                 abi: &xenora_shader::GraphicsAbi,
                                 stage: &str|
         -> Result<Vec<PhoenixV70DynamicSrv>, GraphicsError> {
            let mut out = Vec::with_capacity(list.len());
            for d in list {
                let index=d.index.bind_entries(|sgpr|abi.scalar_constants.iter().find(|c|c.sgpr==sgpr).map(|c|(c.slot,c.word)))
                    .map_err(|sgpr|phoenix_v44_unsupported(&format!("V70 dynamic SRV index ({stage}) reads s{sgpr}, which is not a bound root constant")))?;
                out.push(PhoenixV70DynamicSrv { index, ..*d });
            }
            Ok(out)
        };
        let vdynamic_srvs = bind_dynamic_srvs(&vdynamic_srvs, &v, "VS")?;
        let pdynamic_srvs = bind_dynamic_srvs(&pdynamic_srvs, &p, "PS")?;
        let vloads = xenora_shader::phoenix_v70_load_resources(vertex)
            .map_err(GraphicsError::Unsupported)?;
        let ploads =
            xenora_shader::phoenix_v70_load_resources(pixel).map_err(GraphicsError::Unsupported)?;
        phoenix_v46_texture_plan(
            vs,
            layout,
            &vpairs,
            &vdynamic_samplers,
            &vdynamic_srvs,
            &vloads,
            &vorigins,
        )
        .map_err(|e| phoenix_v61_context("VS texture plan", vs, layout, e))?;
        let (texture_abi, textures, texture_origin_slots) = phoenix_v46_texture_plan(
            ps,
            layout,
            &pairs,
            &pdynamic_samplers,
            &pdynamic_srvs,
            &ploads,
            &porigins,
        )
        .map_err(|e| phoenix_v61_context("PS texture plan", ps, layout, e))?;
        p.descriptor_origin_slots.extend(texture_origin_slots);
        for &(r, s) in &pairs {
            for (base, len) in [(u16::from(r), 8u16), (u16::from(s), 4u16)] {
                let constants_overlap = p
                    .scalar_constants
                    .iter()
                    .any(|c| (base..base + len).contains(&u16::from(c.sgpr)));
                let buffers_overlap = p
                    .scalar_buffers
                    .iter()
                    .any(|b| u16::from(b.sgpr) < base + len && base < u16::from(b.sgpr) + 4);
                // PHOENIX_V70_DESC_LIFETIME: a CBV quad overlapping the sample
                // span is sequential reuse when the timed tag proves the
                // sample span materialized before this sample (the V63
                // timed-texture contract), same as the constants case.
                if (buffers_overlap || constants_overlap)
                    && !xenora_shader::phoenix_v63_timed_sample_span(pixel, base as u8, len as u8)
                        .map_err(GraphicsError::Unsupported)?
                {
                    return Err(GraphicsError::InvalidDescriptor);
                }
                if constants_overlap {
                    eprintln!("[PHOENIX-V63-TIMED-TEXTURE] base={base} words={len}");
                }
            }
        }
        p.texture_bindings = texture_abi;
        xenora_shader::validate_graphics_abi(&p)
            .map_err(|e| GraphicsError::BackendError(format!("V46 sample ABI: {e}")))?;
        let vertex = xenora_shader::phoenix_v33b_graphics_code(vertex, vs.wave32)
            .map_err(GraphicsError::Unsupported)?;
        let pixel = xenora_shader::phoenix_v33b_graphics_code(pixel, ps.wave32)
            .map_err(GraphicsError::Unsupported)?;
        // Cache the successful plan before the explicit create: downstream
        // gate/compile rejections must not discard it, because the next
        // attempt (e.g. another render-target format) reuses this plan.
        phoenix_v44_plan_cache_put(
            plan_cache_key,
            PhoenixV44CachedPlan {
                vertex: vertex.to_vec(),
                pixel: pixel.to_vec(),
                vertex_abi: v.clone(),
                pixel_abi: p.clone(),
                bindings: bindings.clone(),
                textures: textures.clone(),
            },
        );
        self.phoenix_v46_create_explicit(
            device,
            vertex,
            pixel,
            root,
            spec,
            &v,
            &p,
            bindings,
            textures,
            depth_state,
            stencil,
        )
    }

    /// Public typed ABI for authored fixtures. Table CBVs are explicitly
    /// named here, not inferred from an opaque numeric XDAT resource record.
    #[allow(clippy::too_many_arguments)]
    pub fn phoenix_v44_create_explicit(
        &mut self,
        device: GraphicsHandle,
        vertex: &[u8],
        pixel: &[u8],
        root: GraphicsHandle,
        spec: &crate::graphics_pipeline::PipelineSpec,
        v: &GraphicsAbi,
        p: &GraphicsAbi,
        bindings: Vec<PhoenixV44Binding>,
        depth_state: [u32; 2],
        stencil: [u32; 7],
    ) -> Result<GraphicsHandle, GraphicsError> {
        self.phoenix_v46_create_explicit(
            device,
            vertex,
            pixel,
            root,
            spec,
            v,
            p,
            bindings,
            Vec::new(),
            depth_state,
            stencil,
        )
    }
    #[allow(clippy::too_many_arguments)]
    fn phoenix_v46_create_explicit(
        &mut self,
        device: GraphicsHandle,
        vertex: &[u8],
        pixel: &[u8],
        root: GraphicsHandle,
        spec: &crate::graphics_pipeline::PipelineSpec,
        v: &GraphicsAbi,
        p: &GraphicsAbi,
        bindings: Vec<PhoenixV44Binding>,
        textures: Vec<PhoenixV44Texture>,
        depth_state: [u32; 2],
        stencil: [u32; 7],
    ) -> Result<GraphicsHandle, GraphicsError> {
        let layout = self
            .root_signatures
            .get(&root)
            .ok_or_else(|| phoenix_v61_invalid())?;
        // Per-conjunct diagnostics for the explicit subset gate below:
        // same acceptance semantics and evaluation order as the former
        // single opaque rejection, with the failing conjunct named.
        if layout.device != device || !self.devices.contains_key(&device) {
            return Err(GraphicsError::Unsupported("V44 explicit device mismatch"));
        }
        if spec.render_targets.count != 1 {
            return Err(GraphicsError::Unsupported(
                "V44 explicit render target count",
            ));
        }
        if !matches!(
            spec.render_targets.active()[0],
            28 | 87 | 10 | 24 | 29 | 61 | 91
        ) {
            return Err(GraphicsError::Unsupported(
                "V44 explicit render target format",
            ));
        }
        if !matches!(spec.depth_format, 0 | 20) {
            return Err(GraphicsError::Unsupported("V44 explicit depth format"));
        }
        if spec.sample.count != 1 || spec.sample_mask != u32::MAX {
            return Err(GraphicsError::Unsupported("V44 explicit sample state"));
        }
        if spec.topology != crate::pipeline_stream::PrimitiveTopology::Triangle {
            return Err(GraphicsError::Unsupported("V44 explicit topology"));
        }
        if spec.rasterizer.fill_mode != 3
            || spec.rasterizer.cull_mode != 1
            || spec.rasterizer.depth_bias != 0
            || spec.rasterizer.depth_bias_clamp != 0.0
            || spec.rasterizer.slope_scaled_depth_bias != 0.0
            || spec.rasterizer.forced_sample_count != 0
            || spec.rasterizer.conservative_raster != 0
            || !spec.rasterizer.depth_clip_enable
            || spec.rasterizer.multisample_enable
            || spec.rasterizer.antialiased_line_enable
        {
            return Err(GraphicsError::Unsupported("V44 explicit rasterizer state"));
        }
        if !matches!(depth_state[0], 1..=8)
            || depth_state[1] > 1
            || stencil[0] > 1
            || (spec.depth_format == 0 && (depth_state != [8, 0] || stencil[0] != 0))
        {
            return Err(GraphicsError::Unsupported(
                "V44 explicit depth/stencil state",
            ));
        }
        if v.vertex_buffers.len() != 1
            || v.vertex_buffers[0].slot != 0
            || v.vertex_buffers[0].step_rate != xenora_shader::InputRate::PerVertex
        {
            return Err(GraphicsError::Unsupported(
                "V44 explicit vertex buffer layout",
            ));
        }
        if v.vertex_attributes.is_empty() {
            return Err(GraphicsError::Unsupported("V44 explicit vertex attributes"));
        }
        if v.vertex_buffers != spec.abi.vertex_buffers
            || v.vertex_attributes != spec.abi.vertex_attributes
            || !p.vertex_buffers.is_empty()
            || !p.vertex_attributes.is_empty()
        {
            return Err(GraphicsError::Unsupported(
                "V44 explicit stage ABI mismatch",
            ));
        }
        if !v.texture_bindings.is_empty() || p.texture_bindings.len() != textures.len() {
            return Err(GraphicsError::Unsupported("V44 explicit texture bindings"));
        }
        for abi in [v, p] {
            xenora_shader::validate_graphics_abi(abi)
                .map_err(|e| GraphicsError::BackendError(format!("V44 graphics ABI: {e}")))?;
        }
        let mut draw = GraphicsAbi {
            indexed_cbvs: Vec::new(),
            vertex_buffers: v.vertex_buffers.clone(),
            vertex_attributes: v.vertex_attributes.clone(),
            ..GraphicsAbi::default()
        };
        for (abi, vis) in [(v, 1u32), (p, 5u32)] {
            for cb in &abi.constant_buffers {
                if bindings
                    .iter()
                    .filter(|b| b.metal == cb.slot && b.bytes == cb.size && b.visibility == vis)
                    .count()
                    != 1
                    || draw.constant_buffers.iter().any(|b| b.slot == cb.slot)
                {
                    return Err(phoenix_v61_invalid());
                }
                draw.constant_buffers.push(*cb);
            }
        }
        if draw.constant_buffers.len() != bindings.len() {
            return Err(phoenix_v61_invalid());
        }
        for b in &bindings {
            phoenix_v44_check_binding(layout, b)?;
        }
        let blend = crate::graphics_pipeline::phoenix_v371_blend(&spec.blend)
            .ok_or_else(|| phoenix_v61_invalid())?;
        let color = spec.render_targets.active()[0];
        let compiler = self
            .phoenix_v44_compiler
            .as_ref()
            .ok_or(GraphicsError::NativeMetalRequired)?;
        if self.phoenix_v44_renderer.is_none() {
            return Err(GraphicsError::NativeMetalRequired);
        }
        let compiled =
            compiler(vertex, pixel, v, p, color, spec.depth_format, blend).map_err(|e| {
                phoenix_v70_diag(
                    4,
                    phoenix_v70_identity(vertex, pixel),
                    &format!("native compile {e:?}"),
                );
                e
            })?;
        if compiled.prepared.is_none() || compiled.uses_textures != !textures.is_empty() {
            return Err(GraphicsError::NativeMetalRequired);
        }
        let plan = PhoenixV44Plan {
            root,
            bindings,
            textures,
            color,
            depth: spec.depth_format,
            depth_state,
            stencil,
        };
        let handle = self.allocate_handle();
        self.rdna2_pipelines.insert(
            handle,
            Rdna2PipelineEntry {
                device,
                compiled: Some(compiled),
                abi: Some(draw),
                phoenix_v27_roots: None,
                phoenix_v36_graphics: None,
                phoenix_v44: Some(plan),
            },
        );
        eprintln!(
            "[PHOENIX-V44-PSO] prepared native explicit pipeline handle={} color={color}",
            handle.to_u64()
        );
        Ok(handle)
    }

    fn phoenix_v44_buffer(
        &self,
        memory: &GuestMemory,
        device: GraphicsHandle,
        handle: GraphicsHandle,
        offset: usize,
        bytes: u32,
        required: u32,
    ) -> Result<Vec<u8>, GraphicsError> {
        let r = self
            .resources
            .get(&handle)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if r.device != device
            || r.desc.dimension != ResourceDimension::Buffer
            || (r.state.0 != 0 && (r.state.0 & !READ_STATES != 0 || r.state.0 & required == 0))
        {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        let mut out = vec![0; bytes as usize];
        Self::read_resource(r, memory, offset, &mut out)?;
        Ok(out)
    }
    fn phoenix_v44_constants(
        &self,
        st: &PhoenixV36ExecState,
        plan: &PhoenixV44Plan,
        device: GraphicsHandle,
        memory: &GuestMemory,
    ) -> Result<Vec<AbiBufferStream>, GraphicsError> {
        let (root, layout) = st
            .bindings
            .root_signature
            .as_ref()
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if *root != plan.root || layout.device != device {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let mut streams = Vec::new();
        let mut deferred = Vec::new();
        for b in &plan.bindings {
            let table_offset = phoenix_v44_check_binding(layout, b)?;
            let bytes = match b.source {
                // Resolved below, once every root-constant stream exists.
                PhoenixV44Source::NativeTableCbvDynamic { .. } => {
                    deferred.push(streams.len());
                    Vec::new()
                }
                PhoenixV44Source::Constants {
                    parameter, first, ..
                } => {
                    let words = st
                        .bindings
                        .root_constants
                        .get(&parameter)
                        .ok_or(GraphicsError::InvalidDescriptor)?;
                    let written = st
                        .bindings
                        .phoenix_v44_written
                        .get(&parameter)
                        .ok_or(GraphicsError::InvalidDescriptor)?;
                    let end = first
                        .checked_add(b.bytes / 4)
                        .ok_or(GraphicsError::InvalidDescriptor)?;
                    if !(first..end).all(|i| written.contains(&i)) {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    words
                        .get(first as usize..end as usize)
                        .ok_or(GraphicsError::InvalidDescriptor)?
                        .iter()
                        .flat_map(|w| w.to_le_bytes())
                        .collect()
                }
                PhoenixV44Source::Direct {
                    parameter,
                    kind,
                    dynamic,
                    ..
                } => {
                    let (addr, align, required) = if kind == 2 {
                        (
                            st.bindings.root_cbvs.get(&parameter),
                            256,
                            ResourceStates::VERTEX_AND_CONSTANT_BUFFER.0,
                        )
                    } else {
                        (
                            st.bindings.root_srvs.get(&parameter),
                            4,
                            if b.visibility == 1 {
                                ResourceStates::NON_PIXEL_SHADER_RESOURCE.0
                            } else {
                                ResourceStates::PIXEL_SHADER_RESOURCE.0
                            },
                        )
                    };
                    let addr = *addr.ok_or(GraphicsError::InvalidDescriptor)?;
                    if addr == 0 || addr % align != 0 {
                        return Err(GraphicsError::InvalidGpuAddress);
                    }
                    if dynamic {
                        // The offset is only known on the GPU. Copy the root's
                        // real bytes (at most 64 KiB) and never read neighbouring
                        // guest memory; the shader bounds-checks the window.
                        let (handle, off) = self.translate_gpu_address(device, addr, 4)?;
                        let len = self
                            .resources
                            .get(&handle)
                            .ok_or(GraphicsError::InvalidResourceHandle)?
                            .data
                            .len();
                        let available = u32::try_from(len.saturating_sub(off).min(65536))
                            .map_err(|_| GraphicsError::InvalidDescriptor)?
                            & !3;
                        if available == 0 || b.bytes != 65536 {
                            return Err(GraphicsError::InvalidDescriptor);
                        }
                        let mut window = self
                            .phoenix_v44_buffer(memory, device, handle, off, available, required)?;
                        window.resize(65536, 0);
                        window
                    } else {
                        let (handle, off) =
                            self.translate_gpu_address(device, addr, u64::from(b.bytes))?;
                        self.phoenix_v44_buffer(memory, device, handle, off, b.bytes, required)?
                    }
                }
                PhoenixV44Source::TableCbvIndexed {
                    parameter,
                    required_bytes,
                    ..
                }
                | PhoenixV44Source::NativeTableCbvIndexed {
                    parameter,
                    required_bytes,
                    ..
                } => {
                    let heap_id = st
                        .bindings
                        .srv_heap
                        .ok_or(GraphicsError::InvalidDescriptor)?;
                    if self
                        .descriptor_heaps
                        .get(&heap_id)
                        .is_none_or(|h| h.device != device)
                    {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    let d = self.resolve_table(
                        &st.bindings,
                        RequiredTableBinding {
                            parameter,
                            descriptor_offset: table_offset
                                .ok_or(GraphicsError::InvalidDescriptor)?,
                        },
                        Some(heap_id),
                    )?;
                    let Descriptor::Cbv {
                        resource,
                        offset,
                        size,
                    } = d
                    else {
                        return Err(GraphicsError::InvalidDescriptor);
                    };
                    if size == 0
                        || size % 16 != 0
                        || size > 65536
                        || size < required_bytes
                        || b.bytes != 65536
                    {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    let mut snapshot = self.phoenix_v44_buffer(
                        memory,
                        device,
                        resource,
                        usize::try_from(offset).map_err(|_| GraphicsError::InvalidDescriptor)?,
                        size,
                        ResourceStates::VERTEX_AND_CONSTANT_BUFFER.0,
                    )?;
                    // Snapshot only actual view bytes, never read neighboring memory.
                    snapshot.resize(65536, 0);
                    snapshot
                }
                PhoenixV44Source::TableCbv { parameter, .. }
                | PhoenixV44Source::NativeTableCbv { parameter, .. } => {
                    let heap_id = st
                        .bindings
                        .srv_heap
                        .ok_or(GraphicsError::InvalidDescriptor)?;
                    if self
                        .descriptor_heaps
                        .get(&heap_id)
                        .is_none_or(|h| h.device != device)
                    {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    let d = self.resolve_table(
                        &st.bindings,
                        RequiredTableBinding {
                            parameter,
                            descriptor_offset: table_offset
                                .ok_or(GraphicsError::InvalidDescriptor)?,
                        },
                        Some(heap_id),
                    )?;
                    let Descriptor::Cbv {
                        resource,
                        offset,
                        size,
                    } = d
                    else {
                        return Err(GraphicsError::InvalidDescriptor);
                    };
                    if size < b.bytes {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    self.phoenix_v44_buffer(
                        memory,
                        device,
                        resource,
                        usize::try_from(offset).map_err(|_| GraphicsError::InvalidDescriptor)?,
                        b.bytes,
                        ResourceStates::VERTEX_AND_CONSTANT_BUFFER.0,
                    )?
                }
                PhoenixV44Source::TableSrv { .. }
                | PhoenixV44Source::NativeTableSrv { .. }
                | PhoenixV44Source::NativeTableSrvDynamic { .. } => {
                    return Err(GraphicsError::InvalidDescriptor);
                }
            };
            streams.push(AbiBufferStream {
                slot: b.metal,
                bytes,
            });
        }
        // PHOENIX_V66_DYNAMIC_DESCRIPTORS: evaluate the proven scalar index
        // from the live root constants, then resolve that exact descriptor
        // from the bound heap. No fallback slot is ever substituted.
        for i in deferred {
            let b = &plan.bindings[i];
            let PhoenixV44Source::NativeTableCbvDynamic {
                parameter,
                offset,
                index,
                required_bytes,
            } = b.source
            else {
                return Err(GraphicsError::InvalidDescriptor);
            };
            let value = index
                .eval(|slot, word| {
                    let stream = streams.iter().find(|s| s.slot == slot)?;
                    let at = usize::try_from(word).ok()?.checked_mul(4)?;
                    stream
                        .bytes
                        .get(at..at.checked_add(4)?)
                        .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
                })
                .map_err(|e| GraphicsError::BackendError(format!("V66 descriptor index: {e}")))?;
            let byte = offset
                .checked_add(value)
                .ok_or(GraphicsError::InvalidDescriptor)?;
            if byte % 4 != 0 {
                return Err(GraphicsError::InvalidDescriptor);
            }
            let slot = phoenix_v64_native_slot(layout, parameter, byte / 4, b.visibility, false)?;
            let heap_id = st
                .bindings
                .srv_heap
                .ok_or(GraphicsError::InvalidDescriptor)?;
            if self
                .descriptor_heaps
                .get(&heap_id)
                .is_none_or(|h| h.device != device)
            {
                return Err(GraphicsError::InvalidDescriptor);
            }
            let d = self.resolve_table(
                &st.bindings,
                RequiredTableBinding {
                    parameter,
                    descriptor_offset: slot,
                },
                Some(heap_id),
            )?;
            let Descriptor::Cbv {
                resource,
                offset: view,
                size,
            } = d
            else {
                return Err(GraphicsError::InvalidDescriptor);
            };
            if size == 0 || size > 65536 || size < required_bytes || b.bytes != 65536 {
                return Err(GraphicsError::InvalidDescriptor);
            }
            let mut window = self.phoenix_v44_buffer(
                memory,
                device,
                resource,
                usize::try_from(view).map_err(|_| GraphicsError::InvalidDescriptor)?,
                size,
                ResourceStates::VERTEX_AND_CONSTANT_BUFFER.0,
            )?;
            // Only actual view bytes; the shader bounds-checks the window.
            window.resize(65536, 0);
            if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                static COUNT: std::sync::atomic::AtomicUsize =
                    std::sync::atomic::AtomicUsize::new(0);
                if COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 64 {
                    eprintln!(
                        "[PHOENIX-V66-DYNAMIC-DRAW] parameter={parameter} index={value:#x} byte={byte:#x} slot={slot} size={size}"
                    );
                }
            }
            streams[i].bytes = window;
        }
        Ok(streams)
    }

    fn phoenix_v44_draw_explicit(
        &mut self,
        st: &mut PhoenixV36ExecState,
        entry: &Rdna2PipelineEntry,
        memory: &GuestMemory,
        device: GraphicsHandle,
        count: u32,
        first: u32,
        indexed: Option<(u32, i32)>,
    ) -> Result<(), GraphicsError> {
        let plan = entry
            .phoenix_v44
            .as_ref()
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let abi = entry.abi.as_ref().ok_or(GraphicsError::InvalidDescriptor)?;
        if entry.device != device || count == 0 || count % 3 != 0 || count > 65535 {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let vb = abi
            .vertex_buffers
            .first()
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let stride = vb.stride as usize;
        if stride == 0 || st.vertex_stride < stride {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let vh = st
            .vertex_resource
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        let vr = self
            .resources
            .get(&vh)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if vr.device != device
            || vr.desc.dimension != ResourceDimension::Buffer
            || st.target_handle == Some(vh)
            || (vr.state.0 != 0
                && (vr.state.0 & !READ_STATES != 0
                    || vr.state.0 & ResourceStates::VERTEX_AND_CONSTANT_BUFFER.0 == 0))
        {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        let mut ids = Vec::with_capacity(count as usize);
        if let Some((start, base)) = indexed {
            let (ih, offset, format) = st
                .index_buffer
                .ok_or(GraphicsError::InvalidResourceHandle)?;
            let ir = self
                .resources
                .get(&ih)
                .ok_or(GraphicsError::InvalidResourceHandle)?;
            if ir.device != device
                || ir.desc.dimension != ResourceDimension::Buffer
                || st.target_handle == Some(ih)
                || (ir.state.0 != 0
                    && (ir.state.0 & !READ_STATES != 0
                        || ir.state.0 & ResourceStates::INDEX_BUFFER.0 == 0))
            {
                return Err(GraphicsError::ResourceLifetimeViolation);
            }
            for t in 0..count / 3 {
                ids.extend(Self::resolve_triangle_indices(
                    memory,
                    (ir, offset, format),
                    (
                        start
                            .checked_add(t * 3)
                            .ok_or(GraphicsError::IndexOutOfRange)?,
                        base,
                    ),
                )?);
            }
        } else {
            let end = first
                .checked_add(count)
                .ok_or(GraphicsError::IndexOutOfRange)?;
            ids.extend((first..end).map(|i| i as usize));
        }
        let n = (count as usize)
            .checked_mul(stride)
            .filter(|n| *n <= 64 * 1024 * 1024)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let mut vertices = vec![0; n];
        for (id, dest) in ids.into_iter().zip(vertices.chunks_exact_mut(stride)) {
            let off = id
                .checked_mul(st.vertex_stride)
                .and_then(|n| n.checked_add(st.vertex_offset))
                .ok_or(GraphicsError::IndexOutOfRange)?;
            Self::read_resource(vr, memory, off, dest)?;
        }
        let vertices = [AbiBufferStream {
            slot: 0,
            bytes: vertices,
        }];
        let constants = self
            .phoenix_v44_constants(st, plan, device, memory)
            .map_err(|e| phoenix_v64_draw_error("live constant views", e))?;
        let sampled = self
            .phoenix_v46_sampled(st, plan, device, memory, &constants)
            .map_err(|e| phoenix_v64_draw_error("live sampled views", e))?;
        let textures: Vec<_> = sampled
            .iter()
            .map(|(t, _, format, w, h, bytes, _)| PhoenixV44ResolvedTexture {
                visibility: 5,
                slot: *t,
                format: *format,
                width: *w,
                height: *h,
                bytes,
            })
            .collect();
        let samplers: Vec<_> = sampled
            .iter()
            .map(|(_, s, _, _, _, _, desc)| PhoenixV44ResolvedSampler {
                visibility: 5,
                slot: *s,
                desc,
            })
            .collect();
        let (w, h) = st.viewport;
        let color_bpp = crate::graphics_pipeline::phoenix_v36_6_color_bpp(plan.color)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let total = w
            .checked_mul(h)
            .and_then(|n| n.checked_mul(color_bpp))
            .filter(|n| *n > 0 && *n <= 128 * 1024 * 1024)
            .ok_or(GraphicsError::InvalidViewport)?;
        if st.scissor.is_some_and(|r| r != (0, 0, w as i32, h as i32)) {
            return Err(GraphicsError::Unsupported("V44 non-full scissor"));
        }
        let depth = self.phoenix_v368_depth_for_draw(
            st.depth_target,
            device,
            plan.depth,
            [
                plan.depth_state[0],
                u32::from(
                    plan.depth_state[1] != 0
                        || (plan.stencil[0] != 0
                            && plan.stencil[2] != 0
                            && plan.stencil[3..6].iter().any(|&op| op != 1)),
                ),
            ],
            st.viewport,
            memory,
        )?;
        let target = st
            .target_handle
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        let prepared = entry
            .compiled
            .as_ref()
            .and_then(|c| c.prepared.as_ref())
            .ok_or(GraphicsError::NativeMetalRequired)?;
        let renderer = self
            .phoenix_v44_renderer
            .clone()
            .ok_or(GraphicsError::NativeMetalRequired)?;
        let render = |initial: Option<&[u8]>| {
            renderer(&PhoenixV44Draw {
                prepared,
                vertex_buffers: &vertices,
                constant_buffers: &constants,
                textures: &textures,
                samplers: &samplers,
                vertex_count: count,
                viewport: st.viewport,
                initial,
                clear: st.clear_color,
                depth: depth.as_ref(),
                depth_state: plan.depth_state,
                stencil: plan.stencil,
                stencil_reference: st.stencil_reference,
            })
        };
        if plan.color == 87 {
            let r = self.phoenix_v370_color_entry(target, 87)?;
            if r.device != device
                || r.state != ResourceStates::RENDER_TARGET
                || r.phoenix_v368_clear_mask & 4 == 0
                || (r.desc.width, r.desc.height) != (w, h)
                || (!memory.cxxviii_is_physical_span(r.desc.base, r.desc.bytes)
                    && memory
                        .clxxvii_sparse_backing(r.desc.base, r.desc.bytes)
                        .is_none())
                || self.phoenix_v16_msaa.iter().any(|(key, x)| {
                    *key != target && x.device == device && x.desc.base == r.desc.base
                })
            {
                return Err(GraphicsError::ResourceLifetimeViolation);
            }
            let token = r.token.clone();
            let initial = self
                .phoenix_v369_alpha_read
                .as_ref()
                .ok_or(GraphicsError::NativeMetalRequired)?(&token)?;
            if initial.len() != total {
                return Err(GraphicsError::InvalidDescriptor);
            }
            let pixels = render(Some(&initial))?;
            if pixels.len() != total {
                return Err(GraphicsError::InvalidDescriptor);
            }
            self.phoenix_v370_bgra_write
                .as_ref()
                .ok_or(GraphicsError::NativeMetalRequired)?(&token, &pixels)?;
            st.rendered_output = None;
            st.pending_clear = false;
            st.phoenix_v18_attachment_work = true;
            eprintln!(
                "[PHOENIX-V44-BGRA] completed vertices={count} changed={}",
                pixels != initial
            );
        } else if plan.color != 28 {
            // Raw-format targets (10/24/29/61/91): byte-exact writeback
            // without the RGBA8 presentable commit. The target must
            // carry the plan's DXGI format (loud reject otherwise).
            let pixels = {
                let r = self
                    .resources
                    .get(&target)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                if r.device != device
                    || r.dxgi_format != plan.color
                    || r.state != ResourceStates::RENDER_TARGET
                    || r.desc.dimension != ResourceDimension::Texture2D
                    || r.desc.depth_or_array_size != 1
                    || r.desc.mip_levels != 1
                    || r.desc.width != w as u64
                    || r.desc.height as usize != h
                    || r.data.len() != total
                    || r.guest_backing_addr.is_some()
                    || self.swizzle_modes.contains_key(&target)
                {
                    return Err(GraphicsError::InvalidDescriptor);
                }
                render((!st.pending_clear).then_some(r.data.as_slice()))?
            };
            if pixels.len() != total {
                return Err(GraphicsError::InvalidDescriptor);
            }
            let r = self
                .resources
                .get_mut(&target)
                .ok_or(GraphicsError::InvalidResourceHandle)?;
            r.data.copy_from_slice(&pixels);
            st.rendered_output = None;
            st.pending_clear = false;
            st.phoenix_v18_attachment_work = true;
        } else {
            let r = self
                .resources
                .get(&target)
                .ok_or(GraphicsError::InvalidResourceHandle)?;
            if r.device != device
                || r.dxgi_format != 28
                || r.texture_format != Some(TextureFormat::Rgba8Unorm)
                || r.state != ResourceStates::RENDER_TARGET
                || r.desc.dimension != ResourceDimension::Texture2D
                || r.desc.depth_or_array_size != 1
                || r.desc.mip_levels != 1
                || r.desc.width != w as u64
                || r.desc.height as usize != h
                || r.data.len() != total
                || r.guest_backing_addr.is_some()
                || self.swizzle_modes.contains_key(&target)
            {
                return Err(GraphicsError::InvalidDescriptor);
            }
            let pixels = render((!st.pending_clear).then_some(r.data.as_slice()))?;
            if pixels.len() != total {
                return Err(GraphicsError::InvalidDescriptor);
            }
            Self::phoenix_v36_commit_draw(
                &mut self.resources,
                st.viewport,
                st.scissor,
                st.clear_color,
                st.target_handle,
                &mut st.rendered_output,
                &mut st.pending_clear,
                &pixels,
                &vec![true; w * h],
            )?;
        }
        st.draw_count += 1;
        eprintln!(
            "[PHOENIX-V44-DRAW] completed native draw vertices={count} indexed={} color={} textures={}",
            indexed.is_some(),
            plan.color,
            textures.len()
        );
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn phoenix_v44_exact_table_and_root_identity() {
    let ranges = vec![
        Rts0Range {
            kind: 0,
            count: 4,
            register: 0,
            space: 0,
            flags: 0,
            offset: 0,
        },
        Rts0Range {
            kind: 2,
            count: 3,
            register: 7,
            space: 3,
            flags: 0,
            offset: DESCRIPTOR_RANGE_OFFSET_APPEND,
        },
    ];
    assert_eq!(phoenix_v44_cbv_offset(&ranges, 8, 3).unwrap(), 5);
    assert!(phoenix_v44_cbv_offset(&ranges, 8, 0).is_err());
    assert!(phoenix_v44_cbv_offset(&ranges, 10, 3).is_err());
    // Slot-first lookup disambiguates the descriptor dword position.
    assert_eq!(phoenix_v44_cbv_slot(&ranges, 5, 8).unwrap(), 3);
    assert!(phoenix_v44_cbv_slot(&ranges, 5, 7).is_err());
    assert!(phoenix_v44_cbv_slot(&ranges, 3, 8).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v44_root_constants_are_not_invented() {
    let mut g = GraphicsContext::new();
    let device = g.create_device().unwrap();
    let model = Rts0RootSignature {
        version: 2,
        flags: 0,
        static_samplers: vec![],
        parameters: vec![Rts0Parameter {
            visibility: 1,
            binding: Binding::Constants {
                register: 5,
                space: 0,
                count: 4,
            },
        }],
    };
    let root = g.create_com_root_signature_model(device, model).unwrap();
    let mut st = PhoenixV36ExecState::new();
    st.bindings.root_signature = Some((root, g.root_signatures[&root].clone()));
    let mut plan = PhoenixV44Plan {
        root,
        bindings: vec![PhoenixV44Binding {
            metal: 1,
            bytes: 8,
            visibility: 1,
            source: PhoenixV44Source::Constants {
                parameter: 0,
                register: 5,
                space: 0,
                first: 1,
            },
        }],
        textures: Vec::new(),
        color: 28,
        depth: 0,
        depth_state: [8, 0],
        stencil: [0; 7],
    };
    let m = GuestMemory::new();
    st.bindings.root_constants.insert(0, vec![0, 7, 9, 0]);
    st.bindings
        .phoenix_v44_written
        .entry(0)
        .or_default()
        .insert(1);
    assert!(g.phoenix_v44_constants(&st, &plan, device, &m).is_err());
    st.bindings
        .phoenix_v44_written
        .entry(0)
        .or_default()
        .insert(2);
    let streams = g.phoenix_v44_constants(&st, &plan, device, &m).unwrap();
    assert_eq!(streams[0].slot, 1);
    assert_eq!(
        streams[0].bytes,
        [7u32.to_le_bytes(), 9u32.to_le_bytes()].concat()
    );
    plan.bindings[0].visibility = 5;
    assert!(g.phoenix_v44_constants(&st, &plan, device, &m).is_err());
    st.bindings.clear_root_bindings();
    assert!(st.bindings.phoenix_v44_written.is_empty());
}

#[cfg(test)]
#[test]
fn phoenix_v66_dynamic_root_window_copies_only_resource_bytes() {
    let mut g = GraphicsContext::new();
    let device = g.create_device().unwrap();
    let model = Rts0RootSignature {
        version: 2,
        flags: 0,
        static_samplers: vec![],
        parameters: vec![Rts0Parameter {
            visibility: 5,
            binding: Binding::Descriptor {
                kind: 2,
                register: 0,
                space: 0,
                flags: 0,
            },
        }],
    };
    let root = g.create_com_root_signature_model(device, model).unwrap();
    let buffer = g
        .create_committed_resource(
            device,
            ResourceDesc {
                dimension: ResourceDimension::Buffer,
                width: 512,
                height: 1,
                depth_or_array_size: 1,
                mip_levels: 1,
                format_rgba8: false,
            },
            ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
            None,
        )
        .unwrap();
    let len = g.resources[&buffer].data.len();
    for (i, b) in g
        .resources
        .get_mut(&buffer)
        .unwrap()
        .data
        .iter_mut()
        .enumerate()
    {
        *b = (i % 251) as u8 + 1;
    }
    let base = 0x1_0000_0000u64;
    g.reserve_gpu_address(device, base, len as u64).unwrap();
    g.map_gpu_address(device, base, len as u64, buffer, 0)
        .unwrap();
    let mut st = PhoenixV36ExecState::new();
    st.bindings.root_signature = Some((root, g.root_signatures[&root].clone()));
    st.bindings.root_cbvs.insert(0, base);
    let source = PhoenixV44Source::Direct {
        parameter: 0,
        register: 0,
        space: 0,
        kind: 2,
        dynamic: true,
    };
    let mut plan = PhoenixV44Plan {
        root,
        bindings: vec![PhoenixV44Binding {
            metal: 1,
            bytes: 65536,
            visibility: 5,
            source,
        }],
        textures: Vec::new(),
        color: 28,
        depth: 0,
        depth_state: [8, 0],
        stencil: [0; 7],
    };
    let m = GuestMemory::new();
    let streams = g.phoenix_v44_constants(&st, &plan, device, &m).unwrap();
    let window = &streams[0].bytes;
    assert_eq!(window.len(), 65536);
    assert_eq!(&window[..len], &g.resources[&buffer].data[..]);
    assert!(window[len..].iter().all(|b| *b == 0));
    // Without the dynamic contract the same 64 KiB extent must not be read.
    plan.bindings[0].source = PhoenixV44Source::Direct {
        parameter: 0,
        register: 0,
        space: 0,
        kind: 2,
        dynamic: false,
    };
    assert!(g.phoenix_v44_constants(&st, &plan, device, &m).is_err());
    // A dynamic root must be declared with the full window.
    plan.bindings[0].source = source;
    plan.bindings[0].bytes = 256;
    assert!(g.phoenix_v44_constants(&st, &plan, device, &m).is_err());
}

// PHOENIX_V46_FIRST_DRAW_RECOVERY: typed sampled resources. Only numeric
// records that name exactly the descriptor SGPR used by a decoded instruction
// are admitted here. A table pointer is not itself an image or sampler quad.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhoenixV46SamplerSource {
    Table {
        parameter: usize,
        offset: u32,
        register: u32,
        space: u32,
    },
    Static {
        index: usize,
        register: u32,
        space: u32,
    },
    NativeTable {
        parameter: usize,
        offset: u32,
    },
    // PHOENIX_V70_DYNAMIC_SAMPLER: descriptor selected by a proven scalar
    // index program evaluated from live root constants at draw time.
    DynamicTable {
        parameter: usize,
        offset: u32,
        index: xenora_shader::PhoenixV66Index,
    },
    // PHOENIX_V70_IMAGE_LOAD: texel-load-only texture; no sampler consumer
    // exists, so draw resolution supplies the canonical point/clamp state
    // for the (unused) Metal sampler slot instead of a heap descriptor.
    LoadOnly,
}

/// One proven dynamic sampler transfer, bound for the texture plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhoenixV70DynamicSampler {
    pub dst: u8,
    pub parameter: usize,
    pub offset: u32,
    pub index: xenora_shader::PhoenixV66Index,
}

/// One proven dynamic SRV transfer, bound for the texture plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhoenixV70DynamicSrv {
    pub dst: u8,
    pub parameter: usize,
    pub offset: u32,
    pub index: xenora_shader::PhoenixV66Index,
}

/// Partition proven dynamic transfers by the kind of their entry root:
/// kind-3 table roots split by transfer width (4 dwords keep the existing
/// CBV path, 8 dwords become dynamic SRV descriptors); kind-6 compact roots
/// become dynamic sampler descriptors. Any other root kind, and any other
/// width for a kind-3 root, is rejected.
fn phoenix_v70_partition_dynamic(
    record: &crate::cci::NativeRecordCensus,
    transfers: &[xenora_shader::PhoenixV66DynamicTransfer],
) -> Result<
    (
        Vec<xenora_shader::PhoenixV66DynamicTransfer>,
        Vec<PhoenixV70DynamicSampler>,
        Vec<PhoenixV70DynamicSrv>,
    ),
    GraphicsError,
> {
    let mut cbv = Vec::new();
    let mut samplers = Vec::new();
    let mut srvs = Vec::new();
    for t in transfers {
        let mut roots = record.roots.iter().filter(|r| r.user_data == t.root);
        let root = roots.next().ok_or(GraphicsError::InvalidDescriptor)?;
        if roots.next().is_some() {
            return Err(GraphicsError::InvalidDescriptor);
        }
        match root.kind {
            3 => match t.dwords {
                4 => cbv.push(*t),
                8 => srvs.push(PhoenixV70DynamicSrv {
                    dst: t.dst,
                    parameter: usize::from(root.root_slot),
                    offset: t.offset,
                    index: t.index,
                }),
                w => {
                    return Err(phoenix_v44_unsupported(&format!(
                        "V70 dynamic descriptor root kind=3 dwords={w} sgpr={}",
                        t.root
                    )));
                }
            },
            6 => {
                if t.dwords != 4 {
                    return Err(phoenix_v44_unsupported(&format!(
                        "V70 dynamic sampler descriptor dwords={} sgpr={}",
                        t.dwords, t.root
                    )));
                }
                samplers.push(PhoenixV70DynamicSampler {
                    dst: t.dst,
                    parameter: usize::from(root.root_slot),
                    offset: t.offset,
                    index: t.index,
                })
            }
            k => {
                return Err(phoenix_v44_unsupported(&format!(
                    "V70 dynamic descriptor root kind={k} sgpr={}",
                    t.root
                )));
            }
        }
    }
    Ok((cbv, samplers, srvs))
}

fn phoenix_v46_table_space(
    layout: &RootSignature,
    parameter: usize,
    offset: u32,
    register: u32,
    kind: u32,
    visibility: u32,
) -> Result<u32, GraphicsError> {
    let p = layout
        .model
        .parameters
        .get(parameter)
        .ok_or(GraphicsError::InvalidDescriptor)?;
    if p.visibility != 0 && p.visibility != visibility {
        return Err(GraphicsError::InvalidDescriptor);
    }
    let Binding::Table(ranges) = &p.binding else {
        return Err(GraphicsError::InvalidDescriptor);
    };
    let offsets = RootSignature::table_offsets(ranges)?;
    let mut found = None;
    for (r, base) in ranges.iter().zip(offsets) {
        if r.kind != kind || r.flags & !1 != 0 {
            continue;
        }
        if let Some(delta) = offset.checked_sub(base) {
            if delta < r.count && r.register.checked_add(delta) == Some(register) {
                if found.replace(r.space).is_some() {
                    return Err(GraphicsError::InvalidDescriptor);
                }
            }
        }
    }
    found.ok_or(GraphicsError::InvalidDescriptor)
}

fn phoenix_v46_matching_root<'a>(
    record: &'a crate::cci::NativeRecordCensus,
    u: &crate::cci::NativeUsedBinding,
) -> Result<&'a crate::cci::NativeRootBinding, GraphicsError> {
    let mut roots = record.roots.iter().filter(|r| {
        r.kind == u32::from(u.root_kind)
            && r.root_slot == u.root_slot
            && r.register == u.register
            && r.table_offset_dwords == u.table_offset_dwords
            && r.user_data == u.user_data
    });
    let root = roots.next().ok_or(GraphicsError::InvalidDescriptor)?;
    if roots.next().is_some() {
        return Err(GraphicsError::InvalidDescriptor);
    }
    Ok(root)
}

fn phoenix_v46_static_sampler(words: &[u32; 13]) -> Result<SamplerDesc, GraphicsError> {
    // Public D3D12_STATIC_SAMPLER_DESC, not a private sampler bitstream.
    let desc = SamplerDesc {
        filter: words[0],
        address_u: words[1],
        address_v: words[2],
        address_w: words[3],
        mip_lod_bias: f32::from_bits(words[4]),
        min_lod: f32::from_bits(words[8]),
        max_lod: f32::from_bits(words[9]),
        border_color: match words[7] {
            0 => [0., 0., 0., 0.],
            1 => [0., 0., 0., 1.],
            2 => [1.; 4],
            _ => return Err(GraphicsError::InvalidDescriptor),
        },
    };
    phoenix_v46_validate_sampler(&desc)?;
    Ok(desc)
}
fn phoenix_v46_validate_sampler(s: &SamplerDesc) -> Result<(), GraphicsError> {
    // Ordinary non-comparison, non-anisotropic point/linear filters only.
    if s.filter & !0x15 != 0
        || s.mip_lod_bias != 0.
        || s.min_lod != 0.
        || s.max_lod.is_nan()
        || s.max_lod < 0.
        || ![s.address_u, s.address_v, s.address_w]
            .iter()
            .all(|x| (1..=5).contains(x))
        || ([s.address_u, s.address_v, s.address_w].contains(&4)
            && !s.border_color_is_representable())
    {
        return Err(GraphicsError::Unsupported("V46 sampler contract"));
    }
    Ok(())
}

/// Resolve every SRV used-record behind a decoded resource SGPR, in used
/// order. PHOENIX_V70_DESC_LIFETIME: one quad may be rematerialized with
/// several origins sequentially (timed tags rebind it), so uniqueness is
/// per-origin, not per-SGPR. Returns (used index, origin index, source).
fn phoenix_v46_srv_sources(
    record: &crate::cci::NativeRecordCensus,
    layout: &RootSignature,
    resource: u8,
    origin_of_used: &[Option<u8>],
) -> Result<Vec<(usize, Option<u8>, PhoenixV44Source)>, GraphicsError> {
    let mut out = Vec::new();
    for (si, srv) in record.used.iter().enumerate().filter(|(_, u)| {
        u.kind == 0 && u.root_kind == 3 && u.user_data == resource && u.descriptor_words == 8
    }) {
        let sr = phoenix_v46_matching_root(record, srv)?;
        if !matches!(sr.words, 1 | 2) {
            return Err(phoenix_v61_invalid());
        }
        let parameter = usize::from(srv.root_slot);
        let native = phoenix_v64_enabled();
        let offset = if native {
            phoenix_v64_native_slot(layout, parameter, srv.table_offset_dwords, 5, false)?
        } else {
            phoenix_v61_layout_slot(layout, parameter, srv.table_offset_dwords, srv.register, 0)?
        };
        let source = if native {
            phoenix_v64_trace(record.slot, srv, offset);
            PhoenixV44Source::NativeTableSrv { parameter, offset }
        } else {
            let space = phoenix_v46_table_space(layout, parameter, offset, srv.register, 0, 5)?;
            PhoenixV44Source::TableSrv {
                parameter,
                register: srv.register,
                space,
                offset,
                kind: 0,
                dimension: 4,
            }
        };
        out.push((si, origin_of_used.get(si).copied().flatten(), source));
    }
    if out.is_empty() {
        return Err(phoenix_v44_unsupported(
            "V46 no unique image descriptor SGPR provenance",
        ));
    }
    Ok(out)
}

fn phoenix_v46_texture_plan(
    record: &crate::cci::NativeRecordCensus,
    layout: &RootSignature,
    pairs: &[(u8, u8)],
    dynamic_samplers: &[PhoenixV70DynamicSampler],
    dynamic_srvs: &[PhoenixV70DynamicSrv],
    load_resources: &[u8],
    origin_of_used: &[Option<u8>],
) -> Result<
    (
        Vec<xenora_shader::TextureBinding>,
        Vec<PhoenixV44Texture>,
        Vec<(u8, u8, u8)>,
    ),
    GraphicsError,
> {
    if pairs.len() > 16
        || (!pairs.is_empty() && record.slot != "PS")
        || (!load_resources.is_empty() && record.slot != "PS")
    {
        return Err(GraphicsError::Unsupported("V46 sample stage/count"));
    }
    let mut abi = Vec::new();
    let mut plans = Vec::new();
    let mut origin_slots: Vec<(u8, u8, u8)> = Vec::new();
    let mut bound_origins: std::collections::BTreeSet<(u8, Option<u8>)> =
        std::collections::BTreeSet::new();
    let mut identities = std::collections::BTreeSet::new();
    let mut used_dynamic = std::collections::BTreeSet::new();
    let mut used_dynamic_srvs = std::collections::BTreeSet::new();
    for &(resource, sampler) in pairs {
        if resource % 4 != 0
            || sampler % 4 != 0
            || u16::from(resource) + 8 > 106
            || u16::from(sampler) + 4 > 106
            || (u16::from(resource) < u16::from(sampler) + 4
                && u16::from(sampler) < u16::from(resource) + 8)
        {
            return Err(phoenix_v61_invalid());
        }
        let native = phoenix_v64_enabled();
        // PHOENIX_V70_DYNAMIC_SRV: a proven 8-dword dynamic transfer into
        // this resource SGPR takes precedence over the static SRV origin.
        let dynamic_srv = dynamic_srvs
            .iter()
            .position(|d| d.dst == resource)
            .map(|di| {
                used_dynamic_srvs.insert(di);
                dynamic_srvs[di]
            });
        // Static origins are still validated and consumed when a matching
        // kind-0 used record exists; a purely dynamic resource may have none.
        let origins = if dynamic_srv.is_some()
            && !record.used.iter().any(|u| {
                u.kind == 0
                    && u.root_kind == 3
                    && u.user_data == resource
                    && u.descriptor_words == 8
            }) {
            Vec::new()
        } else {
            phoenix_v46_srv_sources(record, layout, resource, origin_of_used)?
        };
        // PHOENIX_V70_DYNAMIC_SAMPLER: a proven dynamic transfer into this
        // sampler SGPR takes precedence; no static used record exists for it.
        let sampler_source = if let Some(di) =
            dynamic_samplers.iter().position(|d| d.dst == sampler)
        {
            let d = dynamic_samplers[di];
            used_dynamic.insert(di);
            identities.insert(usize::MAX - di);
            PhoenixV46SamplerSource::DynamicTable {
                parameter: d.parameter,
                offset: d.offset,
                index: d.index,
            }
        } else {
            let mut samplers = record.used.iter().enumerate().filter(|(_, u)| {
                u.kind == 1
                    && matches!(u.root_kind, 3 | 4)
                    && u.user_data == sampler
                    && u.descriptor_words == 4
            });
            let (mi, samp) = samplers.next().ok_or_else(|| {
                phoenix_v44_unsupported("V46 no unique sampler descriptor SGPR provenance")
            })?;
            if samplers.next().is_some() {
                return Err(phoenix_v61_invalid());
            }
            let mr = phoenix_v46_matching_root(record, samp)?;
            let static_source = if samp.root_kind == 3 {
                if !matches!(mr.words, 1 | 2) {
                    return Err(phoenix_v61_invalid());
                }
                let parameter = usize::from(samp.root_slot);
                let offset = if native {
                    phoenix_v64_native_slot(layout, parameter, samp.table_offset_dwords, 5, true)?
                } else {
                    phoenix_v61_layout_slot(
                        layout,
                        parameter,
                        samp.table_offset_dwords,
                        samp.register,
                        3,
                    )?
                };
                if native {
                    phoenix_v64_trace(record.slot, samp, offset);
                    PhoenixV46SamplerSource::NativeTable { parameter, offset }
                } else {
                    let space =
                        phoenix_v46_table_space(layout, parameter, offset, samp.register, 3, 5)?;
                    PhoenixV46SamplerSource::Table {
                        parameter,
                        offset,
                        register: samp.register,
                        space,
                    }
                }
            } else {
                if mr.words != 0 || samp.table_offset_dwords != 0 {
                    return Err(phoenix_v61_invalid());
                }
                let mut matches = layout
                    .model
                    .static_samplers
                    .iter()
                    .enumerate()
                    .filter(|(_, w)| w[10] == samp.register && matches!(w[12], 0 | 5));
                let (index, words) = matches.next().ok_or_else(|| phoenix_v61_invalid())?;
                if matches.next().is_some() {
                    return Err(phoenix_v61_invalid());
                }
                phoenix_v46_static_sampler(words)?;
                PhoenixV46SamplerSource::Static {
                    index,
                    register: words[10],
                    space: words[11],
                }
            };
            identities.insert(mi);
            static_source
        };
        if let Some(d) = dynamic_srv {
            // Consume the matching kind-0 used identity, but create no
            // static-origin slot: exactly one dynamic texture slot is bound.
            bound_origins.insert((resource, None));
            for (si, oi, _) in &origins {
                identities.insert(*si);
                bound_origins.insert((resource, *oi));
            }
            let slot = abi.len() as u8;
            abi.push(xenora_shader::TextureBinding {
                resource,
                sampler,
                texture: slot,
                sampler_index: slot,
            });
            plans.push(PhoenixV44Texture {
                texture: slot,
                sampler: slot,
                visibility: 5,
                source: PhoenixV44Source::NativeTableSrvDynamic {
                    parameter: d.parameter,
                    offset: d.offset,
                    index: d.index,
                },
                sampler_source,
            });
            continue;
        }
        // PHOENIX_V70_DESC_LIFETIME: one texture slot per materialized SRV
        // origin for this resource SGPR (timed tags rebind between them);
        // the pair's sampler slot is shared across those origins.
        let mut sampler_slot: Option<u8> = None;
        for (si, oi, source) in &origins {
            identities.insert(*si);
            bound_origins.insert((resource, *oi));
            let slot = abi.len() as u8;
            let ss = *sampler_slot.get_or_insert(slot);
            abi.push(xenora_shader::TextureBinding {
                resource,
                sampler,
                texture: slot,
                sampler_index: ss,
            });
            plans.push(PhoenixV44Texture {
                texture: slot,
                sampler: ss,
                visibility: 5,
                source: *source,
                sampler_source,
            });
            if let Some(code) = oi {
                origin_slots.push((resource, *code, slot));
            }
        }
    }
    // PHOENIX_V70_IMAGE_LOAD: texel-load resources get a texture binding
    // with no sampler consumer. A resource already bound for sampling
    // reuses that slot; the SRV identity is consumed either way.
    for &resource in load_resources {
        if resource % 4 != 0 || u16::from(resource) + 8 > 106 {
            return Err(phoenix_v61_invalid());
        }
        if let Some(di) = dynamic_srvs.iter().position(|d| d.dst == resource) {
            let d = dynamic_srvs[di];
            used_dynamic_srvs.insert(di);
            if !bound_origins.insert((resource, None)) {
                continue;
            }
            if record.used.iter().any(|u| {
                u.kind == 0
                    && u.root_kind == 3
                    && u.user_data == resource
                    && u.descriptor_words == 8
            }) {
                for (si, _, _) in phoenix_v46_srv_sources(record, layout, resource, origin_of_used)?
                {
                    identities.insert(si);
                }
            }
            let slot = abi.len() as u8;
            abi.push(xenora_shader::TextureBinding {
                resource,
                sampler: 255,
                texture: slot,
                sampler_index: slot,
            });
            plans.push(PhoenixV44Texture {
                texture: slot,
                sampler: slot,
                visibility: 5,
                source: PhoenixV44Source::NativeTableSrvDynamic {
                    parameter: d.parameter,
                    offset: d.offset,
                    index: d.index,
                },
                sampler_source: PhoenixV46SamplerSource::LoadOnly,
            });
            continue;
        }
        for (si, oi, source) in phoenix_v46_srv_sources(record, layout, resource, origin_of_used)? {
            identities.insert(si);
            if !bound_origins.insert((resource, oi)) {
                continue;
            }
            let slot = abi.len() as u8;
            abi.push(xenora_shader::TextureBinding {
                resource,
                sampler: 255,
                texture: slot,
                sampler_index: slot,
            });
            plans.push(PhoenixV44Texture {
                texture: slot,
                sampler: slot,
                visibility: 5,
                source,
                sampler_source: PhoenixV46SamplerSource::LoadOnly,
            });
            if let Some(code) = oi {
                origin_slots.push((resource, code, slot));
            }
        }
    }
    if used_dynamic.len() != dynamic_samplers.len() {
        return Err(phoenix_v44_unsupported(
            "V70 dynamic sampler descriptor has no matching sample instruction",
        ));
    }
    if used_dynamic_srvs.len() != dynamic_srvs.len() {
        return Err(phoenix_v44_unsupported(
            "V70 dynamic SRV descriptor has no matching sample instruction",
        ));
    }
    // Do not silently ignore a declared image/sampler not consumed by this plan.
    for (i, u) in record.used.iter().enumerate() {
        if (u.kind == 0 && u.root_kind == 3 || u.kind == 1 && matches!(u.root_kind, 3 | 4))
            && !identities.contains(&i)
        {
            return Err(phoenix_v44_unsupported(
                "V46 declared sampled resource has no matching decoded instruction",
            ));
        }
    }
    Ok((abi, plans, origin_slots))
}

impl GraphicsContext {
    fn phoenix_v46_live_table(
        &self,
        st: &PhoenixV36ExecState,
        device: GraphicsHandle,
        parameter: usize,
        offset: u32,
        sampler: bool,
    ) -> Result<Descriptor, GraphicsError> {
        let heap = if sampler {
            st.bindings.sampler_heap
        } else {
            st.bindings.srv_heap
        }
        .ok_or(GraphicsError::InvalidDescriptor)?;
        if self
            .descriptor_heaps
            .get(&heap)
            .is_none_or(|h| h.device != device)
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        self.resolve_table(
            &st.bindings,
            RequiredTableBinding {
                parameter,
                descriptor_offset: offset,
            },
            Some(heap),
        )
    }

    fn phoenix_v46_sampled(
        &self,
        st: &PhoenixV36ExecState,
        plan: &PhoenixV44Plan,
        device: GraphicsHandle,
        memory: &GuestMemory,
        constants: &[AbiBufferStream],
    ) -> Result<Vec<(u8, u8, TextureFormat, u32, u32, Vec<u8>, SamplerDesc)>, GraphicsError> {
        if plan.textures.is_empty() {
            return Ok(Vec::new());
        }
        let (root, layout) = st
            .bindings
            .root_signature
            .as_ref()
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if *root != plan.root || layout.device != device {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let mut out = Vec::new();
        let mut total = 0usize;
        for b in &plan.textures {
            if b.visibility != 5 {
                return Err(GraphicsError::InvalidDescriptor);
            }
            let srv = match b.source {
                PhoenixV44Source::NativeTableSrv { parameter, offset } => {
                    phoenix_v64_validate_slot(layout, parameter, offset, 5, false)?;
                    self.phoenix_v46_live_table(st, device, parameter, offset, false)?
                }
                PhoenixV44Source::TableSrv {
                    parameter,
                    offset,
                    register,
                    space,
                    kind: 0,
                    dimension: 4,
                } => {
                    if phoenix_v46_table_space(layout, parameter, offset, register, 0, 5)? != space
                    {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    self.phoenix_v46_live_table(st, device, parameter, offset, false)?
                }
                // PHOENIX_V70_DYNAMIC_SRV: evaluate the proven index from the
                // live constant streams, then resolve that exact SRV descriptor
                // from the bound SRV heap. No fallback slot is ever substituted.
                PhoenixV44Source::NativeTableSrvDynamic {
                    parameter,
                    offset,
                    index,
                } => {
                    let value = index
                        .eval(|slot, word| {
                            let stream = constants.iter().find(|s| s.slot == slot)?;
                            let at = usize::try_from(word).ok()?.checked_mul(4)?;
                            stream
                                .bytes
                                .get(at..at.checked_add(4)?)
                                .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
                        })
                        .map_err(|e| {
                            GraphicsError::BackendError(format!("V70 dynamic SRV index: {e}"))
                        })?;
                    let byte = offset
                        .checked_add(value)
                        .ok_or(GraphicsError::InvalidDescriptor)?;
                    if byte % 4 != 0 {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    let slot = phoenix_v64_native_slot(layout, parameter, byte / 4, 5, false)?;
                    phoenix_v64_validate_slot(layout, parameter, slot, 5, false)?;
                    let srv = self.phoenix_v46_live_table(st, device, parameter, slot, false)?;
                    if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                        static COUNT: std::sync::atomic::AtomicUsize =
                            std::sync::atomic::AtomicUsize::new(0);
                        if COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 64 {
                            eprintln!(
                                "[PHOENIX-V70-DYNAMIC-SRV] parameter={parameter} index={value:#x} byte={byte:#x} slot={slot}"
                            );
                        }
                    }
                    match srv {
                        Descriptor::Srv { .. } | Descriptor::PhoenixV17MsaaSrv { .. } => srv,
                        _ => return Err(GraphicsError::InvalidDescriptor),
                    }
                }
                _ => return Err(GraphicsError::InvalidDescriptor),
            };
            let sampler = match b.sampler_source {
                PhoenixV46SamplerSource::Table {
                    parameter,
                    offset,
                    register,
                    space,
                } => {
                    if phoenix_v46_table_space(layout, parameter, offset, register, 3, 5)? != space
                    {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    let Descriptor::Sampler(desc) =
                        self.phoenix_v46_live_table(st, device, parameter, offset, true)?
                    else {
                        return Err(GraphicsError::InvalidDescriptor);
                    };
                    desc
                }
                PhoenixV46SamplerSource::NativeTable { parameter, offset } => {
                    phoenix_v64_validate_slot(layout, parameter, offset, 5, true)?;
                    let Descriptor::Sampler(desc) =
                        self.phoenix_v46_live_table(st, device, parameter, offset, true)?
                    else {
                        return Err(GraphicsError::InvalidDescriptor);
                    };
                    desc
                }
                PhoenixV46SamplerSource::Static {
                    index,
                    register,
                    space,
                } => {
                    let w = layout
                        .model
                        .static_samplers
                        .get(index)
                        .ok_or(GraphicsError::InvalidDescriptor)?;
                    if w[10] != register || w[11] != space || !matches!(w[12], 0 | 5) {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    phoenix_v46_static_sampler(w)?
                }
                PhoenixV46SamplerSource::LoadOnly => SamplerDesc::point_clamp(),
                // PHOENIX_V70_DYNAMIC_SAMPLER: evaluate the proven index from
                // the live constant streams, then resolve that exact sampler
                // descriptor from the bound sampler heap. No fallback slot.
                PhoenixV46SamplerSource::DynamicTable {
                    parameter,
                    offset,
                    index,
                } => {
                    let value = index
                        .eval(|slot, word| {
                            let stream = constants.iter().find(|s| s.slot == slot)?;
                            let at = usize::try_from(word).ok()?.checked_mul(4)?;
                            stream
                                .bytes
                                .get(at..at.checked_add(4)?)
                                .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
                        })
                        .map_err(|e| {
                            GraphicsError::BackendError(format!("V70 dynamic sampler index: {e}"))
                        })?;
                    let byte = offset
                        .checked_add(value)
                        .ok_or(GraphicsError::InvalidDescriptor)?;
                    if byte % 4 != 0 {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    let slot = phoenix_v64_native_slot(layout, parameter, byte / 4, 5, true)?;
                    phoenix_v64_validate_slot(layout, parameter, slot, 5, true)?;
                    let Descriptor::Sampler(desc) =
                        self.phoenix_v46_live_table(st, device, parameter, slot, true)?
                    else {
                        return Err(GraphicsError::InvalidDescriptor);
                    };
                    if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                        static COUNT: std::sync::atomic::AtomicUsize =
                            std::sync::atomic::AtomicUsize::new(0);
                        if COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 64 {
                            eprintln!(
                                "[PHOENIX-V70-DYNAMIC-SAMPLER] parameter={parameter} index={value:#x} byte={byte:#x} slot={slot}"
                            );
                        }
                    }
                    desc
                }
            };
            phoenix_v46_validate_sampler(&sampler)?;
            let (format, width, height, bytes) = match srv {
                Descriptor::Srv {
                    resource,
                    format,
                    level,
                } => {
                    if st.target_handle == Some(resource) || st.depth_target == Some(resource) {
                        return Err(GraphicsError::ResourceLifetimeViolation);
                    }
                    let r = self
                        .resources
                        .get(&resource)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    if r.device != device
                        || (r.state.0 != 0
                            && (r.state.0 & ResourceStates::PIXEL_SHADER_RESOURCE.0 == 0
                                || r.state.0 & !READ_STATES != 0))
                    {
                        return Err(GraphicsError::ResourceLifetimeViolation);
                    }
                    self.read_sampled_texture_level(resource, memory, format, level)?
                }
                Descriptor::PhoenixV17MsaaSrv {
                    resource,
                    format: 87,
                } => {
                    if st.target_handle == Some(resource) || st.depth_target == Some(resource) {
                        return Err(GraphicsError::ResourceLifetimeViolation);
                    }
                    self.phoenix_v370_sample_bgra(resource, device, memory)?
                }
                Descriptor::PhoenixV17MsaaSrv {
                    resource,
                    format: 65,
                } => {
                    if st.target_handle == Some(resource) || st.depth_target == Some(resource) {
                        return Err(GraphicsError::ResourceLifetimeViolation);
                    }
                    self.phoenix_v369_sample_alpha(resource, device, memory)?
                }
                // A real null SRV has specific per-format behavior. No fake
                // black texture is substituted for unknown/missing views.
                _ => return Err(GraphicsError::Unsupported("V46 unsupported sampled view")),
            };
            if !matches!(
                format,
                TextureFormat::Rgba8Unorm | TextureFormat::R8Unorm | TextureFormat::Rgba16Float
            ) || width == 0
                || height == 0
                || width > 4096
                || height > 4096
                || bytes.len() != format.level_size(width, height)
            {
                return Err(GraphicsError::InvalidDescriptor);
            }
            total = total
                .checked_add(bytes.len())
                .filter(|v| *v <= 128 * 1024 * 1024)
                .ok_or(GraphicsError::InvalidDescriptor)?;
            out.push((b.texture, b.sampler, format, width, height, bytes, sampler));
        }
        Ok(out)
    }
}

#[cfg(test)]
#[test]
fn phoenix_v46_descriptor_width_is_not_cbv_size() {
    use crate::cci::{NativeRecordCensus, NativeRootBinding, NativeUsedBinding};
    let mut g = GraphicsContext::new();
    let dev = g.create_device().unwrap();
    let model = Rts0RootSignature {
        version: 2,
        flags: 0,
        static_samplers: vec![],
        parameters: vec![Rts0Parameter {
            visibility: 1,
            binding: Binding::Table(vec![Rts0Range {
                kind: 2,
                count: 1,
                register: 2,
                space: 0,
                flags: 0,
                offset: 0,
            }]),
        }],
    };
    let h = g.create_com_root_signature_model(dev, model).unwrap();
    let layout = &g.root_signatures[&h];
    // Authored scalar-buffer load, 16 bytes at offset 64; descriptor itself
    // remains four dwords. Decoder supplies the required resource extent.
    let code: Vec<u8> = [0xf4280000u32, 0xfa000040, 0xbf8cc07f, 0xbf810000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    let r = NativeRecordCensus {
        slot: "VS",
        code_offset: 0,
        code_size: 16,
        wave32: false,
        root_count: 1,
        resource_count: 1,
        vgprs: 8,
        roots: vec![NativeRootBinding {
            kind: 3,
            table_offset_dwords: 0,
            words: 1,
            register: 2,
            user_data: 0,
            root_slot: 0,
        }],
        used: vec![NativeUsedBinding {
            kind: 2,
            root_kind: 3,
            table_offset_dwords: 0,
            register: 2,
            stride: 0,
            descriptor_words: 4,
            user_data: 0,
            root_slot: 0,
        }],
    };
    let extent = xenora_shader::phoenix_v45_descriptor_loads(&code).unwrap();
    assert_eq!(extent.get(&0), Some(&80));
    let mut next = 1;
    let mut bindings = Vec::new();
    let abi = GraphicsContext::phoenix_v44_stage(
        &code,
        &r,
        layout,
        &GraphicsAbi::default(),
        &mut next,
        &mut bindings,
    )
    .unwrap();
    assert_eq!(abi.constant_buffers[0].size, 80);
    assert_eq!(bindings[0].bytes, 80);
    let mut bad = r.clone();
    bad.used[0].descriptor_words = 64;
    assert!(
        GraphicsContext::phoenix_v44_stage(
            &code,
            &bad,
            layout,
            &GraphicsAbi::default(),
            &mut 1,
            &mut Vec::new()
        )
        .is_err()
    );
    bad = r.clone();
    bad.used[0].user_data = 4;
    assert!(
        GraphicsContext::phoenix_v44_stage(
            &code,
            &bad,
            layout,
            &GraphicsAbi::default(),
            &mut 1,
            &mut Vec::new()
        )
        .is_err()
    );
}

#[cfg(test)]
#[test]
fn phoenix_v46_sample_plan_static_and_dynamic() {
    use crate::cci::{NativeRecordCensus, NativeRootBinding, NativeUsedBinding};
    let mut g = GraphicsContext::new();
    let dev = g.create_device().unwrap();
    let sampler = [0, 3, 3, 3, 0, 1, 8, 0, 0, 0, 3, 2, 5];
    let model = Rts0RootSignature {
        version: 2,
        flags: 0,
        static_samplers: vec![sampler],
        parameters: vec![
            Rts0Parameter {
                visibility: 5,
                binding: Binding::Table(vec![Rts0Range {
                    kind: 0,
                    count: 2,
                    register: 4,
                    space: 1,
                    flags: 0,
                    offset: 0,
                }]),
            },
            Rts0Parameter {
                visibility: 5,
                binding: Binding::Table(vec![Rts0Range {
                    kind: 3,
                    count: 1,
                    register: 7,
                    space: 2,
                    flags: 0,
                    offset: 0,
                }]),
            },
        ],
    };
    let h = g.create_com_root_signature_model(dev, model).unwrap();
    let layout = &g.root_signatures[&h];
    let u = vec![
        NativeUsedBinding {
            kind: 0,
            root_kind: 3,
            table_offset_dwords: 0,
            register: 4,
            stride: 0,
            descriptor_words: 8,
            user_data: 0,
            root_slot: 0,
        },
        NativeUsedBinding {
            kind: 1,
            root_kind: 4,
            table_offset_dwords: 0,
            register: 3,
            stride: 0,
            descriptor_words: 4,
            user_data: 8,
            root_slot: 0,
        },
        NativeUsedBinding {
            kind: 0,
            root_kind: 3,
            table_offset_dwords: 8,
            register: 5,
            stride: 0,
            descriptor_words: 8,
            user_data: 12,
            root_slot: 0,
        },
        NativeUsedBinding {
            kind: 1,
            root_kind: 3,
            table_offset_dwords: 0,
            register: 7,
            stride: 0,
            descriptor_words: 4,
            user_data: 20,
            root_slot: 1,
        },
    ];
    let r = NativeRecordCensus {
        slot: "PS",
        code_offset: 0,
        code_size: 4,
        wave32: false,
        root_count: 4,
        resource_count: 4,
        vgprs: 8,
        roots: u
            .iter()
            .map(|x| NativeRootBinding {
                kind: u32::from(x.root_kind),
                table_offset_dwords: x.table_offset_dwords,
                words: if x.root_kind == 4 { 0 } else { 1 },
                register: x.register,
                user_data: x.user_data,
                root_slot: x.root_slot,
            })
            .collect(),
        used: u,
    };
    let (abi, plan, _) =
        phoenix_v46_texture_plan(&r, layout, &[(0, 8), (12, 20)], &[], &[], &[], &[]).unwrap();
    assert_eq!(abi.len(), 2);
    assert_eq!(plan[1].texture, 1);
    assert!(matches!(
        plan[0].sampler_source,
        PhoenixV46SamplerSource::Static {
            register: 3,
            space: 2,
            ..
        }
    ));
    assert!(matches!(
        plan[1].sampler_source,
        PhoenixV46SamplerSource::Table {
            register: 7,
            space: 2,
            ..
        }
    ));
    assert!(phoenix_v46_texture_plan(&r, layout, &[(0, 8)], &[], &[], &[], &[]).is_err());
    let mut bad = r.clone();
    bad.used[0].register = 99;
    assert!(
        phoenix_v46_texture_plan(&bad, layout, &[(0, 8), (12, 20)], &[], &[], &[], &[]).is_err()
    );
    let mut bad = r.clone();
    bad.roots[0].user_data = 4;
    assert!(
        phoenix_v46_texture_plan(&bad, layout, &[(0, 8), (12, 20)], &[], &[], &[], &[]).is_err()
    );
}

// PHOENIX_V50_SHADER_RESOURCE_RECOVERY
fn phoenix_v50_relocate_stage(
    code: &[u8],
    record: &crate::cci::NativeRecordCensus,
) -> Result<
    (
        Vec<u8>,
        crate::cci::NativeRecordCensus,
        Vec<xenora_shader::PhoenixV66DynamicTransfer>,
        Vec<Option<u8>>,
    ),
    GraphicsError,
> {
    let mut ids = Vec::new();
    let mut origins = Vec::new();
    // PHOENIX_V70_DESC_LIFETIME: origin index per used record (None when the
    // record is not a kind-3 descriptor-table origin), encoded in timed tags.
    let mut origin_of_used: Vec<Option<u8>> = vec![None; record.used.len()];
    // PHOENIX_V57_COMPACT_ROOT: use actual metadata, not a guessed address.
    let mut compact_roots = Vec::new();
    for (i, u) in record.used.iter().enumerate() {
        if !matches!(u.root_kind, 3 | 5) || !matches!(u.kind, 0 | 1 | 2) {
            continue;
        }
        let r = phoenix_v46_matching_root(record, u)?;
        if !matches!(r.words, 1 | 2) || !matches!(u.descriptor_words, 4 | 8) {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let offset = u
            .table_offset_dwords
            .checked_mul(4)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        origin_of_used[i] = Some(origins.len() as u8);
        ids.push(i);
        origins.push(xenora_shader::PhoenixV50DescriptorOrigin {
            base: r.user_data,
            byte_offset: offset,
            words: u.descriptor_words,
        });
        if r.words == 1 && !compact_roots.contains(&r.user_data) {
            compact_roots.push(r.user_data);
        }
        if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
            static TRACE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            if TRACE.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 64 {
                eprintln!(
                    "[PHOENIX-V57-ROOT-META] stage={} sgpr={} root_words={} table_dw={} descriptor_words={}",
                    record.slot, r.user_data, r.words, u.table_offset_dwords, u.descriptor_words
                );
            }
        }
    }
    if compact_roots.iter().any(|&r| {
        record
            .roots
            .iter()
            .any(|p| matches!(p.kind, 3 | 5) && p.user_data == r && p.words != 1)
    }) {
        return Err(GraphicsError::InvalidDescriptor);
    }
    // PHOENIX_V66_DYNAMIC_DESCRIPTORS: prove dynamic table loads on the
    // original stream, before V58 rewrites any static transfer.
    let table_roots: Vec<u8> = record
        .roots
        .iter()
        .filter(|r| matches!(r.kind, 3 | 5) && matches!(r.words, 1 | 2))
        .map(|r| r.user_data)
        .collect();
    let compact_table_roots: Vec<u8> = record
        .roots
        .iter()
        .filter(|r| matches!(r.kind, 3 | 5) && r.words == 1)
        .map(|r| r.user_data)
        .collect();
    let mut dynamic =
        xenora_shader::phoenix_v66_dynamic_table_loads(code, &table_roots, &compact_table_roots)
            .map_err(|e| {
                GraphicsError::BackendError(format!("V66 {} dynamic descriptor: {e}", record.slot))
            })?;
    // PHOENIX_V70_DYNAMIC_SAMPLER: guest pixel shaders select sampler
    // descriptors dynamically through a compact one-word kind-6 root
    // (`s_mov_b32 sX, sRoot; s_mov_b32 sX+1, 0; s_load_dwordx4 …, s[X:X+1],
    // sIdx`). The same provenance proof applies; the loader partitions
    // these transfers by root kind below and resolves them from the
    // sampler heap at draw time instead of the CBV/SRV heap.
    let sampler_roots: Vec<u8> = record
        .roots
        .iter()
        .filter(|r| r.kind == 6 && matches!(r.words, 1 | 2))
        .map(|r| r.user_data)
        .collect();
    if !sampler_roots.is_empty() {
        let sampler_compact: Vec<u8> = record
            .roots
            .iter()
            .filter(|r| r.kind == 6 && r.words == 1)
            .map(|r| r.user_data)
            .collect();
        let extra =
            xenora_shader::phoenix_v66_dynamic_table_loads(code, &sampler_roots, &sampler_compact)
                .map_err(|e| {
                    GraphicsError::BackendError(format!(
                        "V70 {} dynamic sampler descriptor: {e}",
                        record.slot
                    ))
                })?;
        for t in extra {
            if !dynamic.iter().any(|d| d.at == t.at) {
                dynamic.push(t);
            }
        }
    }
    let (mut code,map)=/* PHOENIX_V58_DESCRIPTOR_LIFETIME */ xenora_shader::phoenix_v58_descriptor_origins(code,&origins,&compact_roots).map_err(|e|GraphicsError::BackendError(format!("V50 {} descriptor materialization: {e}",record.slot)))?;
    let mut relocated = record.clone();
    for (j, dst) in map.into_iter().enumerate() {
        let Some(dst) = dst else {
            continue;
        };
        let i = ids[j];
        let u = &record.used[i];
        let mut matches = record.roots.iter().enumerate().filter(|(_, r)| {
            r.kind == 3
                && r.root_slot == u.root_slot
                && r.register == u.register
                && r.table_offset_dwords == u.table_offset_dwords
                && r.user_data == u.user_data
        });
        let (index, _) = matches.next().ok_or(GraphicsError::InvalidDescriptor)?;
        if matches.next().is_some() {
            return Err(GraphicsError::InvalidDescriptor);
        }
        relocated.roots[index].user_data = dst;
        relocated.used[i].user_data = dst;
        if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
            eprintln!(
                "[PHOENIX-V50-RESOURCE] stage={} root={} register={} table_dw={} descriptor_sgpr={dst}",
                record.slot, u.root_slot, u.register, u.table_offset_dwords
            );
        }
    }
    let dynamic =
        xenora_shader::phoenix_v66_apply_dynamic_transfers(&mut code, &dynamic).map_err(|e| {
            GraphicsError::BackendError(format!("V66 {} dynamic descriptor: {e}", record.slot))
        })?;
    Ok((code, relocated, dynamic, origin_of_used))
}

#[cfg(test)]
#[test]
fn phoenix_v51_volatile_table_exact_identity() {
    let mut ranges = [Rts0Range {
        kind: 2,
        count: 2,
        register: 7,
        space: 1,
        flags: 1,
        offset: 0,
    }];
    assert_eq!(phoenix_v44_cbv_slot(&ranges, 1, 8).unwrap(), 1);
    assert!(phoenix_v44_cbv_slot(&ranges, 1, 7).is_err());
    ranges[0].flags = 2;
    assert!(phoenix_v44_cbv_slot(&ranges, 1, 8).is_err());
}

// PHOENIX_V61_PACKED_TABLE: public heap slots are not native descriptor DWORDs.
// Test both established per-kind scaling and a contiguous mixed-width layout.
// Accept only a unique slot/register/space identity; never substitute a different
// resource just because it occupies a nearby slot. The packed fallback is opt-in.
fn phoenix_v61_table_slot(
    ranges: &[Rts0Range],
    native_dw: u32,
    register: u32,
    kind: u32,
) -> Result<u32, GraphicsError> {
    let offsets = RootSignature::table_offsets(ranges)?;
    let width = match kind {
        0 => 8,
        2 | 3 => 4,
        _ => return Err(GraphicsError::InvalidDescriptor),
    };
    let mut candidates = std::collections::BTreeSet::<(u32, u32)>::new();
    let packed = std::env::var_os("XENORA_PHOENIX_V61_PACKED_TABLE").is_some_and(|v| v == "1");
    let mut ordered: Vec<_> = ranges.iter().zip(offsets.iter().copied()).collect();
    ordered.sort_by_key(|(_, slot)| *slot);
    let mut cursor_slot = 0u32;
    let mut cursor_dw = 0u32;
    let mut packed_valid = packed;
    let mut packed_candidates = std::collections::BTreeSet::new();
    for (r, slot) in ordered {
        let end = slot
            .checked_add(r.count)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if r.kind == kind && matches!(r.flags, 0 | 1) {
            if let Some(delta) = register.checked_sub(r.register).filter(|d| *d < r.count) {
                let target = slot
                    .checked_add(delta)
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                if native_dw % width == 0 && native_dw / width == target {
                    candidates.insert((target, r.space));
                }
                // PHOENIX_V62_ROOT_CONTRACT: alternate padded native slots.
                if std::env::var_os("XENORA_PHOENIX_V62_PADDED_TABLE").is_some_and(|v| v == "1")
                    && native_dw % 8 == 0
                    && native_dw / 8 == target
                {
                    candidates.insert((target, r.space));
                }
                if packed_valid
                    && slot == cursor_slot
                    && cursor_dw.checked_add(
                        delta
                            .checked_mul(width)
                            .ok_or(GraphicsError::InvalidDescriptor)?,
                    ) == Some(native_dw)
                {
                    packed_candidates.insert((target, r.space));
                }
            }
        }
        // Unknown descriptor widths, gaps or aliases invalidate the packed
        // interpretation. The legacy candidate is still independently checked.
        if slot != cursor_slot {
            packed_valid = false;
        }
        let w = match r.kind {
            0 => 8,
            2 | 3 => 4,
            _ => {
                packed_valid = false;
                0
            }
        };
        cursor_dw = cursor_dw
            .checked_add(
                r.count
                    .checked_mul(w)
                    .ok_or(GraphicsError::InvalidDescriptor)?,
            )
            .ok_or(GraphicsError::InvalidDescriptor)?;
        cursor_slot = end;
    }
    if packed_valid {
        candidates.extend(packed_candidates);
    }
    if candidates.len() != 1 {
        static COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        if COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 48 {
            eprintln!(
                "[PHOENIX-V61-TABLE-MISMATCH] kind={kind} reg={register} native_dw={native_dw} candidates={candidates:?} ranges={ranges:?}"
            );
        }
        return Err(GraphicsError::InvalidDescriptor);
    }
    let (slot, space) = *candidates.iter().next().unwrap();
    if native_dw % width != 0 || native_dw / width != slot {
        static COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        if COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 48 {
            eprintln!(
                "[PHOENIX-V61-PACKED-TABLE] kind={kind} reg={register} space={space} native_dw={native_dw} public_slot={slot}"
            );
        }
    }
    Ok(slot)
}

fn phoenix_v61_layout_slot(
    layout: &RootSignature,
    parameter: usize,
    dw: u32,
    register: u32,
    kind: u32,
) -> Result<u32, GraphicsError> {
    let p = layout
        .model
        .parameters
        .get(parameter)
        .ok_or(GraphicsError::InvalidDescriptor)?;
    let Binding::Table(ranges) = &p.binding else {
        return Err(GraphicsError::InvalidDescriptor);
    };
    phoenix_v61_table_slot(ranges, dw, register, kind)
}

// Report actual rejection site without changing its admission requirements.
#[track_caller]
fn phoenix_v61_invalid() -> GraphicsError {
    let site = std::panic::Location::caller();
    static SITES: std::sync::Mutex<std::collections::BTreeSet<u32>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    if let Ok(mut sites) = SITES.lock() {
        if sites.insert(site.line()) {
            eprintln!("[PHOENIX-V61-INVALID] {}:{}", site.file(), site.line());
        }
    }
    GraphicsError::InvalidDescriptor
}

fn phoenix_v61_context(
    label: &str,
    record: &crate::cci::NativeRecordCensus,
    layout: &RootSignature,
    e: GraphicsError,
) -> GraphicsError {
    static COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    if COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 96 {
        eprintln!(
            "[PHOENIX-V61-REJECT] path={label} stage={} error={e:?} roots={:?} used={:?} layout={:?}",
            record.slot, record.roots, record.used, layout.model.parameters
        );
    }
    e
}

#[cfg(test)]
#[test]
fn phoenix_v61_legacy_slot_identity() {
    let ranges = [
        Rts0Range {
            kind: 0,
            count: 2,
            register: 4,
            space: 1,
            flags: 0,
            offset: 0,
        },
        Rts0Range {
            kind: 2,
            count: 1,
            register: 7,
            space: 1,
            flags: 0,
            offset: u32::MAX,
        },
    ];
    assert_eq!(phoenix_v61_table_slot(&ranges, 8, 5, 0).unwrap(), 1);
    assert!(phoenix_v61_table_slot(&ranges, 8, 99, 0).is_err());
    assert_eq!(phoenix_v61_table_slot(&ranges, 8, 7, 2).unwrap(), 2);
}

fn phoenix_v62_root_contract(
    root: GraphicsHandle,
    record: &crate::cci::NativeRecordCensus,
    layout: &RootSignature,
) {
    if std::env::var_os("XENORA_SLOT86_TRACE").is_none() {
        return;
    }
    let key = format!(
        "root_handle={} stage={} roots={:?} used={:?} parameters={:?} static_samplers={:?}",
        root.to_u64(),
        record.slot,
        record.roots,
        record.used,
        layout.model.parameters,
        layout.model.static_samplers
    );
    static SEEN: std::sync::Mutex<std::collections::BTreeSet<String>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    if let Ok(mut seen) = SEEN.lock() {
        if seen.len() < 128 && seen.insert(key.clone()) {
            eprintln!("[PHOENIX-V62-ROOT-CONTRACT] {key}");
        }
    }
}

fn phoenix_v63_stage_error(
    stage: &str,
    r: &crate::cci::NativeRecordCensus,
    e: GraphicsError,
) -> GraphicsError {
    static SEEN: std::sync::Mutex<std::collections::BTreeSet<String>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    let key = format!(
        "stage={stage} error={e:?} roots={:?} used={:?}",
        r.roots, r.used
    );
    if let Ok(mut seen) = SEEN.lock() {
        if seen.len() < 160 && seen.insert(key.clone()) {
            eprintln!("[PHOENIX-V63-STAGE-REJECT] {key}");
        }
    }
    e
}

// PHOENIX_V64_NATIVE_TABLES: native table metadata specifies a byte
// displacement, not a public D3D register-range index. Only numeric stages
// opt in. Actual descriptor type, device, bounds and resource state are
// checked against the current heap by the existing draw-time path.
/// PHOENIX_V66_DYNAMIC_SMEM: on by default; `XENORA_PHOENIX_V66_DYNAMIC_SMEM=0` restores V65 rejection.
fn phoenix_v66_dynamic_smem_enabled() -> bool {
    !std::env::var_os("XENORA_PHOENIX_V66_DYNAMIC_SMEM").is_some_and(|v| v == "0")
}

#[cfg(test)]
thread_local! {static PHOENIX_V64_TEST_ENABLED:std::cell::Cell<bool>=const{std::cell::Cell::new(false)};}
fn phoenix_v64_enabled() -> bool {
    // Tests opt in per thread instead of mutating the process environment.
    #[cfg(test)]
    if PHOENIX_V64_TEST_ENABLED.with(|c| c.get()) {
        return true;
    }
    std::env::var_os("XENORA_PHOENIX_V64_NATIVE_TABLES").is_some_and(|v| v == "1")
}
fn phoenix_v64_native_slot(
    layout: &RootSignature,
    parameter: usize,
    dw: u32,
    visibility: u32,
    sampler: bool,
) -> Result<u32, GraphicsError> {
    let p = layout
        .model
        .parameters
        .get(parameter)
        .ok_or(GraphicsError::InvalidDescriptor)?;
    if parameter >= 64 || (p.visibility != 0 && u32::from(p.visibility) != visibility) {
        return Err(GraphicsError::InvalidDescriptor);
    }
    let Binding::Table(ranges) = &p.binding else {
        return Err(GraphicsError::InvalidDescriptor);
    };
    if ranges.is_empty()
        || !ranges.iter().all(|r| {
            if sampler {
                r.kind == 3
            } else {
                matches!(r.kind, 0 | 1 | 2)
            }
        })
    {
        return Err(GraphicsError::InvalidDescriptor);
    }
    // View descriptors occupy 32 guest bytes; sampler descriptors occupy 16
    // native bytes but are represented as logical slots by Xenora's handles.
    let width = if sampler { 4 } else { 8 };
    if dw % width != 0 {
        return Err(GraphicsError::InvalidDescriptor);
    }
    let slot = dw / width;
    // Do not limit to the *declared table range*; the actual bound heap's
    // capacity is checked by resolve_table at draw time. Still bound the
    // logical slot using the runtime's own supported heap capacity.
    if slot >= MAX_DESCRIPTORS_PER_HEAP {
        return Err(GraphicsError::InvalidDescriptor);
    }
    Ok(slot)
}
fn phoenix_v64_validate_slot(
    layout: &RootSignature,
    parameter: usize,
    slot: u32,
    visibility: u32,
    sampler: bool,
) -> Result<(), GraphicsError> {
    if !phoenix_v64_enabled() {
        return Err(GraphicsError::Unsupported("V64 native table path disabled"));
    }
    let dw = slot
        .checked_mul(if sampler { 4 } else { 8 })
        .ok_or(GraphicsError::InvalidDescriptor)?;
    if phoenix_v64_native_slot(layout, parameter, dw, visibility, sampler)? != slot {
        return Err(GraphicsError::InvalidDescriptor);
    }
    Ok(())
}
fn phoenix_v64_trace(stage: &str, u: &crate::cci::NativeUsedBinding, slot: u32) {
    if std::env::var_os("XENORA_SLOT86_TRACE").is_none() {
        return;
    }
    static SEEN: std::sync::Mutex<std::collections::BTreeSet<String>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    let key = format!(
        "stage={stage} root={} native_dw={} slot={slot} kind={} register={} sgpr={}",
        u.root_slot, u.table_offset_dwords, u.kind, u.register, u.user_data
    );
    if let Ok(mut seen) = SEEN.lock() {
        if seen.len() < 256 && seen.insert(key.clone()) {
            eprintln!("[PHOENIX-V64-NATIVE-TABLE] {key}");
        }
    }
}
fn phoenix_v64_draw_error(stage: &str, e: GraphicsError) -> GraphicsError {
    if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
        static SEEN: std::sync::Mutex<std::collections::BTreeSet<String>> =
            std::sync::Mutex::new(std::collections::BTreeSet::new());
        let key = format!("{stage}: {e:?}");
        if let Ok(mut seen) = SEEN.lock() {
            if seen.len() < 128 && seen.insert(key.clone()) {
                eprintln!("[PHOENIX-V64-DRAW-REJECT] {key}");
            }
        }
    }
    e
}
#[cfg(test)]
#[test]
fn phoenix_v64_native_offsets_respect_heap_kind_and_root_visibility() {
    let mut g = GraphicsContext::new();
    let dev = g.create_device().unwrap();
    let model = Rts0RootSignature {
        version: 2,
        flags: 0,
        static_samplers: vec![],
        parameters: vec![
            Rts0Parameter {
                visibility: 1,
                binding: Binding::Table(vec![
                    Rts0Range {
                        kind: 0,
                        count: 1,
                        register: 2,
                        space: 1,
                        flags: 1,
                        offset: u32::MAX,
                    },
                    Rts0Range {
                        kind: 2,
                        count: 1,
                        register: 0,
                        space: 1,
                        flags: 1,
                        offset: u32::MAX,
                    },
                ]),
            },
            Rts0Parameter {
                visibility: 5,
                binding: Binding::Table(vec![Rts0Range {
                    kind: 3,
                    count: 1,
                    register: 0,
                    space: 0,
                    flags: 0,
                    offset: 0,
                }]),
            },
        ],
    };
    let h = g.create_com_root_signature_model(dev, model).unwrap();
    let layout = &g.root_signatures[&h];
    assert_eq!(phoenix_v64_native_slot(layout, 0, 16, 1, false).unwrap(), 2);
    assert_eq!(phoenix_v64_native_slot(layout, 0, 24, 1, false).unwrap(), 3);
    assert!(phoenix_v64_native_slot(layout, 0, 4, 1, false).is_err());
    assert!(phoenix_v64_native_slot(layout, 0, 16, 5, false).is_err());
    assert!(phoenix_v64_native_slot(layout, 0, 16, 1, true).is_err());
    assert!(phoenix_v64_native_slot(layout, 0, u32::MAX, 1, false).is_err());
    assert_eq!(phoenix_v64_native_slot(layout, 1, 4, 5, true).unwrap(), 1);
}

// PHOENIX_V66_DYNAMIC_DESCRIPTORS
#[cfg(test)]
const PHOENIX_V66_TEST_PROGRAM: [u32; 9] = [
    0x8f0e8502, // s_lshl_b32 s14, s2, 5
    0xf4080108, 0x1c000020, // s_load_dwordx4 s[4:7], s[16:17], s14 offset:0x20
    0xbf8cc07f, // s_waitcnt lgkmcnt(0)
    0xf4280202, 0xfa000040, // s_buffer_load_dwordx4 s[8:11], s[4:7], 0x40
    0xbf8cc07f, 0xbf810000, 0xbf9f0000,
];

#[cfg(test)]
fn phoenix_v66_test_layout(g: &mut GraphicsContext, dev: GraphicsHandle) -> GraphicsHandle {
    let model = Rts0RootSignature {
        version: 2,
        flags: 0,
        static_samplers: vec![],
        parameters: vec![
            Rts0Parameter {
                visibility: 0,
                binding: Binding::Constants {
                    register: 0,
                    space: 0,
                    count: 4,
                },
            },
            Rts0Parameter {
                visibility: 0,
                binding: Binding::Table(vec![Rts0Range {
                    kind: 2,
                    count: 8,
                    register: 0,
                    space: 0,
                    flags: 0,
                    offset: 0,
                }]),
            },
        ],
    };
    g.create_com_root_signature_model(dev, model).unwrap()
}

#[cfg(test)]
#[test]
fn phoenix_v66_dynamic_descriptor_stage_contract() {
    use crate::cci::{NativeRecordCensus, NativeRootBinding, NativeUsedBinding};
    PHOENIX_V64_TEST_ENABLED.with(|c| c.set(true));
    let mut g = GraphicsContext::new();
    let dev = g.create_device().unwrap();
    let h = phoenix_v66_test_layout(&mut g, dev);
    let layout = &g.root_signatures[&h];
    let code: Vec<u8> = PHOENIX_V66_TEST_PROGRAM
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    let r = NativeRecordCensus {
        slot: "VS",
        code_offset: 0,
        code_size: code.len(),
        wave32: false,
        root_count: 2,
        resource_count: 1,
        vgprs: 8,
        roots: vec![
            NativeRootBinding {
                kind: 0,
                table_offset_dwords: 0,
                words: 1,
                register: 0,
                user_data: 2,
                root_slot: 0,
            },
            NativeRootBinding {
                kind: 3,
                table_offset_dwords: 0,
                words: 2,
                register: 0,
                user_data: 16,
                root_slot: 1,
            },
        ],
        used: vec![NativeUsedBinding {
            kind: 2,
            root_kind: 3,
            table_offset_dwords: 0,
            register: 0,
            stride: 0,
            descriptor_words: 4,
            user_data: 16,
            root_slot: 1,
        }],
    };
    let extent = xenora_shader::phoenix_v47_graphics_extent(&code).unwrap();
    let (relocated, record, dynamic, origins) = phoenix_v50_relocate_stage(extent, &r).unwrap();
    assert_eq!(dynamic.len(), 1);
    // The SMEM instruction became a typed transfer; the guest index stays.
    assert_eq!(
        &relocated[4..12],
        &[0xbf808204u32, 0xbf800008]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<u8>>()[..]
    ); // second word: dynamic code 8+seq0
    let mut next = 1;
    let mut bindings = Vec::new();
    let abi = GraphicsContext::phoenix_v66_stage(
        &relocated,
        &record,
        layout,
        &GraphicsAbi::default(),
        &mut next,
        &mut bindings,
        &dynamic,
        &origins,
    )
    .unwrap();
    let b = bindings
        .iter()
        .find(|b| matches!(b.source, PhoenixV44Source::NativeTableCbvDynamic { .. }))
        .unwrap();
    let PhoenixV44Source::NativeTableCbvDynamic {
        parameter,
        offset,
        index,
        required_bytes,
    } = b.source
    else {
        unreachable!()
    };
    assert_eq!(
        (parameter, offset, required_bytes, b.bytes),
        (1, 0x20, 80, 65536)
    );
    let constant = abi.scalar_constants.iter().find(|c| c.sgpr == 2).unwrap();
    assert_eq!(
        index.steps()[0],
        xenora_shader::PhoenixV66Step::Uniform {
            slot: constant.slot,
            word: constant.word
        }
    );
    assert!(
        abi.scalar_buffers
            .iter()
            .any(|s| s.sgpr == 4 && s.slot == b.metal)
    );
    // An index that reads a register with no bound root constant is refused.
    let mut unbound = record.clone();
    unbound.roots[0].user_data = 3;
    assert!(
        GraphicsContext::phoenix_v66_stage(
            &relocated,
            &unbound,
            layout,
            &GraphicsAbi::default(),
            &mut 1,
            &mut Vec::new(),
            &dynamic,
            &origins
        )
        .is_err()
    );
    PHOENIX_V64_TEST_ENABLED.with(|c| c.set(false));
    assert!(
        GraphicsContext::phoenix_v66_stage(
            &relocated,
            &record,
            layout,
            &GraphicsAbi::default(),
            &mut 1,
            &mut Vec::new(),
            &dynamic,
            &origins
        )
        .is_err()
    );
}

// PHOENIX_V70_DYNAMIC_SAMPLER: guest pixel-shader pattern selecting a
// sampler descriptor through a compact one-word kind-6 root, proven by
// relocation, partitioned away from CBV transfers, bound against the
// pixel stage constants, and planned as a draw-time dynamic sampler.
#[cfg(test)]
#[test]
fn phoenix_v70_dynamic_sampler_plan_and_refusals() {
    use crate::cci::{NativeRecordCensus, NativeRootBinding, NativeUsedBinding};
    PHOENIX_V64_TEST_ENABLED.with(|c| c.set(true));
    let mut g = GraphicsContext::new();
    let dev = g.create_device().unwrap();
    let model = Rts0RootSignature {
        version: 2,
        flags: 0,
        static_samplers: vec![],
        parameters: vec![
            Rts0Parameter {
                visibility: 5,
                binding: Binding::Table(vec![Rts0Range {
                    kind: 0,
                    count: 1,
                    register: 2,
                    space: 0,
                    flags: 0,
                    offset: 0,
                }]),
            },
            Rts0Parameter {
                visibility: 0,
                binding: Binding::Constants {
                    register: 500,
                    space: 0,
                    count: 2,
                },
            },
            Rts0Parameter {
                visibility: 5,
                binding: Binding::Table(vec![Rts0Range {
                    kind: 3,
                    count: 4,
                    register: 0,
                    space: 0,
                    flags: 0,
                    offset: 0,
                }]),
            },
        ],
    };
    let h = g.create_com_root_signature_model(dev, model).unwrap();
    let layout = &g.root_signatures[&h];
    let words: Vec<u32> = vec![
        0xbe820309, // s_mov_b32 s2, s9
        0xbe890380, // s_mov_b32 s9, 0
        0xbe90030b, // s_mov_b32 s16, s11 (compact lo from kind-6 root)
        0xbe910380, // s_mov_b32 s17, 0 (compact hi)
        0xf40c0104, 0xfa000000, // s_load_dwordx8 s[4:11], s[8:9], 0 (SRV transfer)
        0x8f0e8402, // s_lshl_b32 s14, s2, 4
        0xf4080008, 0x1c000000, // s_load_dwordx4 s[0:3], s[16:17], s14 (dynamic sampler)
        0xbf8cc07f, // s_waitcnt lgkmcnt(0)
        0xf0800f08, 0x00010002, // image_sample at v[2:3], s[4:11], s[0:3]
        0xf8001c0f, 0x00000504, // compressed export
        0xbf810000,
    ];
    let code: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let record = NativeRecordCensus {
        slot: "PS",
        code_offset: 0,
        code_size: code.len(),
        wave32: false,
        root_count: 3,
        resource_count: 2,
        vgprs: 16,
        roots: vec![
            NativeRootBinding {
                kind: 3,
                table_offset_dwords: 0,
                words: 1,
                register: 2,
                user_data: 8,
                root_slot: 0,
            },
            NativeRootBinding {
                kind: 0,
                table_offset_dwords: 0,
                words: 2,
                register: 500,
                user_data: 9,
                root_slot: 1,
            },
            NativeRootBinding {
                kind: 6,
                table_offset_dwords: 0,
                words: 1,
                register: 0,
                user_data: 11,
                root_slot: 2,
            },
        ],
        used: vec![
            NativeUsedBinding {
                kind: 0,
                root_kind: 3,
                table_offset_dwords: 0,
                register: 2,
                stride: 4,
                descriptor_words: 8,
                user_data: 8,
                root_slot: 0,
            },
            NativeUsedBinding {
                kind: 2,
                root_kind: 0,
                table_offset_dwords: 0,
                register: 500,
                stride: 0,
                descriptor_words: 4,
                user_data: 9,
                root_slot: 1,
            },
        ],
    };
    let extent = xenora_shader::phoenix_v47_graphics_extent(&code).unwrap();
    let (relocated, rrecord, dynamic, origins) =
        phoenix_v50_relocate_stage(extent, &record).unwrap();
    assert_eq!(dynamic.len(), 1);
    assert_eq!(
        (dynamic[0].dst, dynamic[0].root, dynamic[0].offset),
        (0, 11, 0)
    );
    // Both transfers (static SRV + dynamic sampler) became typed tags.
    assert!(
        !relocated
            .windows(4)
            .any(|w| w == 0xf4080008u32.to_le_bytes())
    );
    let (cbv, samplers, srvs) = phoenix_v70_partition_dynamic(&record, &dynamic).unwrap();
    assert!(cbv.is_empty());
    assert_eq!(samplers.len(), 1);
    assert!(srvs.is_empty());
    assert_eq!(
        (samplers[0].dst, samplers[0].parameter, samplers[0].offset),
        (0, 2, 0)
    );
    let mut next = 1;
    let mut bindings = Vec::new();
    let abi = GraphicsContext::phoenix_v66_stage(
        &relocated,
        &rrecord,
        layout,
        &GraphicsAbi::default(),
        &mut next,
        &mut bindings,
        &dynamic,
        &origins,
    )
    .unwrap();
    let constant = abi.scalar_constants.iter().find(|c| c.sgpr == 9).unwrap();
    let index = samplers[0]
        .index
        .bind_entries(|sgpr| {
            abi.scalar_constants
                .iter()
                .find(|c| c.sgpr == sgpr)
                .map(|c| (c.slot, c.word))
        })
        .unwrap();
    assert_eq!(index.steps().len(), 3);
    assert_eq!(
        index.steps()[0],
        xenora_shader::PhoenixV66Step::Uniform {
            slot: constant.slot,
            word: 0
        }
    );
    assert_eq!(index.steps()[1], xenora_shader::PhoenixV66Step::Const(4));
    assert!(matches!(
        index.steps()[2],
        xenora_shader::PhoenixV66Step::Alu(_)
    ));
    // The index is draw-uniform: a pure function of the bound root constant.
    assert_eq!(
        index
            .eval(|slot, word| (slot == constant.slot && word == 0).then_some(3))
            .unwrap(),
        48
    );
    let bound = vec![PhoenixV70DynamicSampler {
        index,
        ..samplers[0]
    }];
    let pairs = xenora_shader::phoenix_v46_sample_pairs(&relocated).unwrap();
    assert_eq!(pairs, vec![(4, 0)]);
    let (tabi, plan, _) =
        phoenix_v46_texture_plan(&rrecord, layout, &pairs, &bound, &[], &[], &origins).unwrap();
    assert_eq!(tabi.len(), 1);
    assert!(matches!(
        plan[0].source,
        PhoenixV44Source::NativeTableSrv {
            parameter: 0,
            offset: 0
        }
    ));
    assert!(matches!(
        plan[0].sampler_source,
        PhoenixV46SamplerSource::DynamicTable {
            parameter: 2,
            offset: 0,
            ..
        }
    ));
    // An unclaimed dynamic sampler transfer is refused, never dropped.
    let mut extra = bound.clone();
    extra.push(PhoenixV70DynamicSampler {
        dst: 12,
        ..bound[0]
    });
    assert!(
        phoenix_v46_texture_plan(&rrecord, layout, &pairs, &extra, &[], &[], &origins).is_err()
    );
    // Producer-consumer audit: overwriting the compact high word with a
    // nonzero value destroys the proof; the load is left untouched and
    // stage analysis then refuses the derived base precisely.
    let mut bad_words = words.clone();
    bad_words[3] = 0xbe91_0385; // s_mov_b32 s17, 5
    let bad_code: Vec<u8> = bad_words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let bad_extent = xenora_shader::phoenix_v47_graphics_extent(&bad_code).unwrap();
    let (bad_relocated, _, bad_dynamic, _) =
        phoenix_v50_relocate_stage(bad_extent, &record).unwrap();
    assert!(bad_dynamic.is_empty());
    assert_eq!(
        xenora_shader::phoenix_v66_stage_pointers(&bad_relocated, true, true).unwrap_err(),
        "V66 dynamic SMEM base is a derived pointer, not an entry root"
    );
    // A transfer whose root is neither kind-3 nor kind-6 is refused.
    let mut kind5 = record.clone();
    kind5.roots[2].kind = 5;
    assert!(phoenix_v70_partition_dynamic(&kind5, &dynamic).is_err());
    PHOENIX_V64_TEST_ENABLED.with(|c| c.set(false));
}

// PHOENIX_V70_DYNAMIC_SRV: an 8-dword transfer from a kind-3 root is a
// dynamically selected SRV descriptor. It partitions away from CBVs, binds
// no CBV in the stage, and plans as exactly one dynamic texture slot with
// no static-origin slot. The transfer below is a width/root mutation of the
// proven dynamic-sampler transfer (loader-level shape only; the shader-side
// dwordx8 proof is the sibling gate).
#[cfg(test)]
#[test]
fn phoenix_v70_dynamic_srv_plan_and_refusals() {
    use crate::cci::{NativeRecordCensus, NativeRootBinding, NativeUsedBinding};
    PHOENIX_V64_TEST_ENABLED.with(|c| c.set(true));
    let mut g = GraphicsContext::new();
    let dev = g.create_device().unwrap();
    let model = Rts0RootSignature {
        version: 2,
        flags: 0,
        static_samplers: vec![],
        parameters: vec![
            Rts0Parameter {
                visibility: 5,
                binding: Binding::Table(vec![Rts0Range {
                    kind: 0,
                    count: 1,
                    register: 2,
                    space: 0,
                    flags: 0,
                    offset: 0,
                }]),
            },
            Rts0Parameter {
                visibility: 0,
                binding: Binding::Constants {
                    register: 500,
                    space: 0,
                    count: 2,
                },
            },
            Rts0Parameter {
                visibility: 5,
                binding: Binding::Table(vec![Rts0Range {
                    kind: 3,
                    count: 4,
                    register: 0,
                    space: 0,
                    flags: 0,
                    offset: 0,
                }]),
            },
        ],
    };
    let h = g.create_com_root_signature_model(dev, model).unwrap();
    let layout = &g.root_signatures[&h];
    let words: Vec<u32> = vec![
        0xbe820309, // s_mov_b32 s2, s9
        0xbe890380, // s_mov_b32 s9, 0
        0xbe90030b, // s_mov_b32 s16, s11 (compact lo from kind-6 root)
        0xbe910380, // s_mov_b32 s17, 0 (compact hi)
        0xf40c0104, 0xfa000000, // s_load_dwordx8 s[4:11], s[8:9], 0 (SRV transfer)
        0x8f0e8402, // s_lshl_b32 s14, s2, 4
        0xf4080008, 0x1c000000, // s_load_dwordx4 s[0:3], s[16:17], s14 (dynamic sampler)
        0xbf8cc07f, // s_waitcnt lgkmcnt(0)
        0xf0800f08, 0x00010002, // image_sample at v[2:3], s[4:11], s[0:3]
        0xf8001c0f, 0x00000504, // compressed export
        0xbf810000,
    ];
    let code: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let record = NativeRecordCensus {
        slot: "PS",
        code_offset: 0,
        code_size: code.len(),
        wave32: false,
        root_count: 3,
        resource_count: 2,
        vgprs: 16,
        roots: vec![
            NativeRootBinding {
                kind: 3,
                table_offset_dwords: 0,
                words: 1,
                register: 2,
                user_data: 8,
                root_slot: 0,
            },
            NativeRootBinding {
                kind: 0,
                table_offset_dwords: 0,
                words: 2,
                register: 500,
                user_data: 9,
                root_slot: 1,
            },
            NativeRootBinding {
                kind: 6,
                table_offset_dwords: 0,
                words: 1,
                register: 0,
                user_data: 11,
                root_slot: 2,
            },
        ],
        used: vec![
            NativeUsedBinding {
                kind: 0,
                root_kind: 3,
                table_offset_dwords: 0,
                register: 2,
                stride: 4,
                descriptor_words: 8,
                user_data: 8,
                root_slot: 0,
            },
            NativeUsedBinding {
                kind: 2,
                root_kind: 0,
                table_offset_dwords: 0,
                register: 500,
                stride: 0,
                descriptor_words: 4,
                user_data: 9,
                root_slot: 1,
            },
        ],
    };
    let extent = xenora_shader::phoenix_v47_graphics_extent(&code).unwrap();
    let (relocated, rrecord, dynamic, origins) =
        phoenix_v50_relocate_stage(extent, &record).unwrap();
    assert_eq!(dynamic.len(), 1);
    // 8-dword kind-3 transfer targeting the image resource SGPR s4.
    let mut srv_transfer = dynamic[0];
    srv_transfer.root = record.roots[0].user_data;
    srv_transfer.dst = 4;
    srv_transfer.dwords = 8;
    let (cbv, samplers, srvs) = phoenix_v70_partition_dynamic(&record, &[srv_transfer]).unwrap();
    assert!(cbv.is_empty());
    assert!(samplers.is_empty());
    assert_eq!(srvs.len(), 1);
    assert_eq!(
        (srvs[0].dst, srvs[0].parameter, srvs[0].offset),
        (4, 0, srv_transfer.offset)
    );
    // Width split is exact: 4 dwords on the same root stay a CBV, 16 refuse.
    let mut narrow = srv_transfer;
    narrow.dwords = 4;
    assert_eq!(
        phoenix_v70_partition_dynamic(&record, &[narrow])
            .unwrap()
            .0
            .len(),
        1
    );
    let mut wide = srv_transfer;
    wide.dwords = 16;
    assert!(phoenix_v70_partition_dynamic(&record, &[wide]).is_err());
    // The stage must not bind an 8-dword transfer as a CBV.
    let mut stage_transfer = srv_transfer;
    stage_transfer.root = rrecord.roots[0].user_data;
    let mut next = 1;
    let mut bindings = Vec::new();
    let abi = GraphicsContext::phoenix_v66_stage(
        &relocated,
        &rrecord,
        layout,
        &GraphicsAbi::default(),
        &mut next,
        &mut bindings,
        &[stage_transfer],
        &origins,
    )
    .unwrap();
    assert!(
        !bindings
            .iter()
            .any(|b| matches!(b.source, PhoenixV44Source::NativeTableCbvDynamic { .. }))
    );
    assert!(!abi.scalar_buffers.iter().any(|s| s.sgpr == 4));
    // Bind both dynamic indices against this stage's root constants.
    let sampler_index = dynamic[0]
        .index
        .bind_entries(|sgpr| {
            abi.scalar_constants
                .iter()
                .find(|c| c.sgpr == sgpr)
                .map(|c| (c.slot, c.word))
        })
        .unwrap();
    let bound_samplers = vec![PhoenixV70DynamicSampler {
        dst: dynamic[0].dst,
        parameter: 2,
        offset: dynamic[0].offset,
        index: sampler_index,
    }];
    let srv_index = srvs[0]
        .index
        .bind_entries(|sgpr| {
            abi.scalar_constants
                .iter()
                .find(|c| c.sgpr == sgpr)
                .map(|c| (c.slot, c.word))
        })
        .unwrap();
    let bound_srvs = vec![PhoenixV70DynamicSrv {
        index: srv_index,
        ..srvs[0]
    }];
    // The SRV-heap binding check admits the native dynamic source.
    let srv_binding = PhoenixV44Binding {
        metal: 1,
        bytes: 32,
        visibility: 5,
        source: PhoenixV44Source::NativeTableSrvDynamic {
            parameter: 0,
            offset: 0,
            index: srv_index,
        },
    };
    assert_eq!(
        phoenix_v44_check_binding(layout, &srv_binding).unwrap(),
        None
    );
    let pairs = xenora_shader::phoenix_v46_sample_pairs(&relocated).unwrap();
    assert_eq!(pairs, vec![(4, 0)]);
    let (tabi, plan, origin_slots) = phoenix_v46_texture_plan(
        &rrecord,
        layout,
        &pairs,
        &bound_samplers,
        &bound_srvs,
        &[],
        &origins,
    )
    .unwrap();
    assert_eq!(tabi.len(), 1);
    assert!(matches!(
        plan[0].source,
        PhoenixV44Source::NativeTableSrvDynamic {
            parameter: 0,
            offset: 0,
            ..
        }
    ));
    assert!(matches!(
        plan[0].sampler_source,
        PhoenixV46SamplerSource::DynamicTable {
            parameter: 2,
            offset: 0,
            ..
        }
    ));
    assert!(origin_slots.is_empty());
    // An unclaimed dynamic SRV transfer is refused, never dropped.
    let mut extra = bound_srvs.clone();
    extra.push(PhoenixV70DynamicSrv {
        dst: 12,
        ..bound_srvs[0]
    });
    assert!(
        phoenix_v46_texture_plan(
            &rrecord,
            layout,
            &pairs,
            &bound_samplers,
            &extra,
            &[],
            &origins
        )
        .is_err()
    );
    // A mismatched SRV table root is a hard reject.
    let mut bad = rrecord.clone();
    bad.roots[0].user_data = 99;
    assert!(
        phoenix_v46_texture_plan(
            &bad,
            layout,
            &pairs,
            &bound_samplers,
            &bound_srvs,
            &[],
            &origins
        )
        .is_err()
    );
    PHOENIX_V64_TEST_ENABLED.with(|c| c.set(false));
}

#[cfg(test)]
#[test]
fn phoenix_v66_dynamic_descriptor_resolves_live_slot() {
    PHOENIX_V64_TEST_ENABLED.with(|c| c.set(true));
    let mut g = GraphicsContext::new();
    let device = g.create_device().unwrap();
    let root = phoenix_v66_test_layout(&mut g, device);
    let heap = g.create_descriptor_heap(device, 0, 16, true).unwrap();
    let buffer = g
        .create_committed_resource(
            device,
            ResourceDesc {
                dimension: ResourceDimension::Buffer,
                width: 1024,
                height: 1,
                depth_or_array_size: 1,
                mip_levels: 1,
                format_rgba8: false,
            },
            ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
            None,
        )
        .unwrap();
    for (i, b) in g
        .resources
        .get_mut(&buffer)
        .unwrap()
        .data
        .iter_mut()
        .enumerate()
    {
        *b = (i % 253) as u8 + 1;
    }
    let cpu = g.cpu_descriptor_handle_for_heap_start(heap).unwrap();
    g.create_constant_buffer_view(
        buffer,
        &ConstantBufferViewDesc {
            offset_bytes: 256,
            size_bytes: 512,
        },
        cpu.offset(3).unwrap(),
    )
    .unwrap();
    let mut st = PhoenixV36ExecState::new();
    st.bindings.root_signature = Some((root, g.root_signatures[&root].clone()));
    st.bindings.srv_heap = Some(heap.id);
    st.bindings.tables[1] = Some(g.gpu_descriptor_handle_for_heap_start(heap).unwrap());
    st.bindings.table_revisions[1] = Some(g.descriptor_heaps[&heap.id].revision);
    st.bindings.root_constants.insert(0, vec![2, 0, 0, 0]);
    st.bindings
        .phoenix_v44_written
        .entry(0)
        .or_default()
        .insert(0);
    let code: Vec<u8> = PHOENIX_V66_TEST_PROGRAM
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    let t = xenora_shader::phoenix_v66_dynamic_table_loads(&code, &[16], &[]).unwrap();
    let index = t[0]
        .index
        .bind_entries(|r| (r == 2).then_some((1, 0)))
        .unwrap();
    let plan = PhoenixV44Plan {
        root,
        bindings: vec![
            PhoenixV44Binding {
                metal: 1,
                bytes: 4,
                visibility: 5,
                source: PhoenixV44Source::Constants {
                    parameter: 0,
                    register: 0,
                    space: 0,
                    first: 0,
                },
            },
            PhoenixV44Binding {
                metal: 2,
                bytes: 65536,
                visibility: 5,
                source: PhoenixV44Source::NativeTableCbvDynamic {
                    parameter: 1,
                    offset: 0x20,
                    index,
                    required_bytes: 80,
                },
            },
        ],
        textures: Vec::new(),
        color: 28,
        depth: 0,
        depth_state: [8, 0],
        stencil: [0; 7],
    };
    let m = GuestMemory::new();
    // index = 2 << 5 = 64; byte 0x20 + 64 = 96 = native dword 24 = slot 3.
    let streams = g.phoenix_v44_constants(&st, &plan, device, &m).unwrap();
    let window = &streams[1].bytes;
    assert_eq!(window.len(), 65536);
    assert_eq!(&window[..512], &g.resources[&buffer].data[256..768]);
    assert!(window[512..].iter().all(|b| *b == 0));
    // A different live index selects slot 4, which holds no CBV: refused,
    // never substituted with a neighbouring descriptor.
    st.bindings.root_constants.insert(0, vec![3, 0, 0, 0]);
    assert!(g.phoenix_v44_constants(&st, &plan, device, &m).is_err());
    // An index that is not descriptor aligned is refused.
    st.bindings.root_constants.insert(0, vec![0, 0, 0, 0]);
    let mut odd = plan.clone();
    if let PhoenixV44Source::NativeTableCbvDynamic { ref mut offset, .. } = odd.bindings[1].source {
        *offset = 0x24;
    }
    assert!(g.phoenix_v44_constants(&st, &odd, device, &m).is_err());
    PHOENIX_V64_TEST_ENABLED.with(|c| c.set(false));
}

// PHOENIX_V44_PLAN_CACHE: exact-key memoization of the pure planning half
// of phoenix_v44_create_numeric (extent, relocation, both stage plans,
// sample pairs/loads, texture plan). Planning reads only the supplied code
// slices, census records, the already-parsed root-signature model, the
// base ABI and the env opt-ins encoded in the key; it never reads guest
// memory or live descriptor contents (those resolve at draw time), so a
// content key is sound. Only successful plans are cached: planning errors
// keep their diagnostic side effects (phoenix_v70_diag totals) on every
// attempt. The explicit create (device/render-target gates, compile)
// still runs per attempt, so gate-versus-planning ordering is unchanged.
// Bounded: at the entry cap the cache stops inserting (no eviction).
const PHOENIX_V44_PLAN_CACHE_MAX: usize = 4096;
#[derive(Clone)]
struct PhoenixV44CachedPlan {
    vertex: Vec<u8>,
    pixel: Vec<u8>,
    vertex_abi: GraphicsAbi,
    pixel_abi: GraphicsAbi,
    bindings: Vec<PhoenixV44Binding>,
    textures: Vec<PhoenixV44Texture>,
}
static PHOENIX_V44_PLAN_CACHE: std::sync::Mutex<
    std::collections::BTreeMap<Vec<u8>, PhoenixV44CachedPlan>,
> = std::sync::Mutex::new(std::collections::BTreeMap::new());

fn phoenix_v44_plan_cache_get(key: &[u8]) -> Option<PhoenixV44CachedPlan> {
    match PHOENIX_V44_PLAN_CACHE.lock() {
        Ok(cache) => cache.get(key).cloned(),
        Err(_) => None,
    }
}
fn phoenix_v44_plan_cache_put(key: Vec<u8>, plan: PhoenixV44CachedPlan) {
    if let Ok(mut cache) = PHOENIX_V44_PLAN_CACHE.lock() {
        if cache.len() < PHOENIX_V44_PLAN_CACHE_MAX {
            cache.insert(key, plan);
        }
    }
}
fn phoenix_v44_cache_u32(key: &mut Vec<u8>, value: u32) {
    key.extend_from_slice(&value.to_le_bytes());
}
fn phoenix_v44_cache_usize(key: &mut Vec<u8>, value: usize) {
    key.extend_from_slice(&(value as u64).to_le_bytes());
}
fn phoenix_v44_cache_bytes(key: &mut Vec<u8>, bytes: &[u8]) {
    phoenix_v44_cache_usize(key, bytes.len());
    key.extend_from_slice(bytes);
}
fn phoenix_v44_cache_bool(key: &mut Vec<u8>, value: bool) {
    key.push(u8::from(value));
}
fn phoenix_v44_cache_record(key: &mut Vec<u8>, record: &crate::cci::NativeRecordCensus) {
    phoenix_v44_cache_bytes(key, record.slot.as_bytes());
    phoenix_v44_cache_usize(key, record.code_offset);
    phoenix_v44_cache_usize(key, record.code_size);
    phoenix_v44_cache_bool(key, record.wave32);
    phoenix_v44_cache_u32(key, record.root_count);
    phoenix_v44_cache_u32(key, record.resource_count);
    phoenix_v44_cache_usize(key, record.roots.len());
    for r in &record.roots {
        phoenix_v44_cache_u32(key, r.kind);
        phoenix_v44_cache_u32(key, r.table_offset_dwords);
        phoenix_v44_cache_u32(key, r.words);
        phoenix_v44_cache_u32(key, r.register);
        key.push(r.user_data);
        key.push(r.root_slot);
    }
    phoenix_v44_cache_usize(key, record.used.len());
    for u in &record.used {
        key.push(u.kind);
        key.push(u.root_kind);
        phoenix_v44_cache_u32(key, u.table_offset_dwords);
        phoenix_v44_cache_u32(key, u.register);
        phoenix_v44_cache_u32(key, u.stride);
        key.push(u.descriptor_words);
        key.push(u.user_data);
        key.push(u.root_slot);
    }
    phoenix_v44_cache_u32(key, record.vgprs);
}
fn phoenix_v44_cache_abi(key: &mut Vec<u8>, abi: &GraphicsAbi) {
    use xenora_shader::{InputRate, VertexFormat};
    phoenix_v44_cache_usize(key, abi.vertex_buffers.len());
    for b in &abi.vertex_buffers {
        key.push(b.slot);
        phoenix_v44_cache_u32(key, b.stride);
        key.push(match b.step_rate {
            InputRate::PerVertex => 0,
            InputRate::PerInstance => 1,
        });
    }
    phoenix_v44_cache_usize(key, abi.vertex_attributes.len());
    for a in &abi.vertex_attributes {
        key.push(a.vgpr);
        key.push(a.buffer);
        phoenix_v44_cache_u32(key, a.offset);
        key.push(match a.format {
            VertexFormat::Float32 => 0,
            VertexFormat::Float32x2 => 1,
            VertexFormat::Float32x3 => 2,
            VertexFormat::Float32x4 => 3,
            VertexFormat::Uint32 => 4,
            VertexFormat::Uint32x2 => 5,
            VertexFormat::Uint32x3 => 6,
            VertexFormat::Uint32x4 => 7,
            VertexFormat::Unorm8x4 => 8,
            VertexFormat::Uint8x4 => 9,
            VertexFormat::Snorm8x4 => 10,
            VertexFormat::Sint8x4 => 11,
        });
    }
    phoenix_v44_cache_usize(key, abi.constant_buffers.len());
    for c in &abi.constant_buffers {
        key.push(c.slot);
        phoenix_v44_cache_u32(key, c.size);
    }
    phoenix_v44_cache_usize(key, abi.scalar_constants.len());
    for c in &abi.scalar_constants {
        key.push(c.sgpr);
        key.push(c.slot);
        phoenix_v44_cache_u32(key, c.word);
    }
    phoenix_v44_cache_usize(key, abi.scalar_buffers.len());
    for b in &abi.scalar_buffers {
        key.push(b.sgpr);
        key.push(b.slot);
    }
    phoenix_v44_cache_bytes(key, &abi.indexed_cbvs);
    phoenix_v44_cache_usize(key, abi.texture_bindings.len());
    for t in &abi.texture_bindings {
        key.push(t.resource);
        key.push(t.sampler);
        key.push(t.texture);
        key.push(t.sampler_index);
    }
    phoenix_v44_cache_usize(key, abi.descriptor_origin_slots.len());
    for &(a, b, c) in &abi.descriptor_origin_slots {
        key.push(a);
        key.push(b);
        key.push(c);
    }
}
fn phoenix_v44_cache_layout(key: &mut Vec<u8>, layout: &RootSignature) {
    key.extend_from_slice(&layout.device.to_u64().to_le_bytes());
    phoenix_v44_cache_u32(key, layout.model.version);
    phoenix_v44_cache_u32(key, layout.model.flags);
    phoenix_v44_cache_usize(key, layout.model.parameters.len());
    for p in &layout.model.parameters {
        phoenix_v44_cache_u32(key, p.visibility);
        match &p.binding {
            Binding::Table(ranges) => {
                key.push(0);
                phoenix_v44_cache_usize(key, ranges.len());
                for r in ranges {
                    phoenix_v44_cache_u32(key, r.kind);
                    phoenix_v44_cache_u32(key, r.count);
                    phoenix_v44_cache_u32(key, r.register);
                    phoenix_v44_cache_u32(key, r.space);
                    phoenix_v44_cache_u32(key, r.flags);
                    phoenix_v44_cache_u32(key, r.offset);
                }
            }
            Binding::Constants {
                register,
                space,
                count,
            } => {
                key.push(1);
                phoenix_v44_cache_u32(key, *register);
                phoenix_v44_cache_u32(key, *space);
                phoenix_v44_cache_u32(key, *count);
            }
            Binding::Descriptor {
                kind,
                register,
                space,
                flags,
            } => {
                key.push(2);
                phoenix_v44_cache_u32(key, *kind);
                phoenix_v44_cache_u32(key, *register);
                phoenix_v44_cache_u32(key, *space);
                phoenix_v44_cache_u32(key, *flags);
            }
        }
    }
    phoenix_v44_cache_usize(key, layout.model.static_samplers.len());
    for sampler in &layout.model.static_samplers {
        for word in sampler {
            phoenix_v44_cache_u32(key, *word);
        }
    }
    for slot in [&layout.srv, &layout.sampler] {
        match slot {
            None => key.push(0),
            Some(b) => {
                key.push(1);
                phoenix_v44_cache_usize(key, b.parameter);
                phoenix_v44_cache_u32(key, b.descriptor_offset);
            }
        }
    }
}
fn phoenix_v44_plan_cache_key(
    vertex: &[u8],
    pixel: &[u8],
    vs: &crate::cci::NativeRecordCensus,
    ps: &crate::cci::NativeRecordCensus,
    layout: &RootSignature,
    base_abi: &GraphicsAbi,
) -> Vec<u8> {
    let mut key = Vec::new();
    // Planning opt-ins that change acceptance or the plan itself. The
    // logging-only XENORA_SLOT86_TRACE switch is deliberately excluded.
    phoenix_v44_cache_bool(&mut key, phoenix_v64_enabled());
    phoenix_v44_cache_bool(&mut key, phoenix_v66_dynamic_smem_enabled());
    phoenix_v44_cache_bool(
        &mut key,
        std::env::var_os("XENORA_PHOENIX_V60_CBV_STRIDE16").is_some_and(|v| v == "1"),
    );
    phoenix_v44_cache_bool(
        &mut key,
        std::env::var_os("XENORA_PHOENIX_V61_PACKED_TABLE").is_some_and(|v| v == "1"),
    );
    phoenix_v44_cache_bool(
        &mut key,
        std::env::var_os("XENORA_PHOENIX_V62_PADDED_TABLE").is_some_and(|v| v == "1"),
    );
    phoenix_v44_cache_bool(
        &mut key,
        std::env::var_os("XENORA_PHOENIX_V63_INTERP_M0").is_some_and(|v| v == "1"),
    );
    phoenix_v44_cache_bytes(&mut key, vertex);
    phoenix_v44_cache_bytes(&mut key, pixel);
    phoenix_v44_cache_record(&mut key, vs);
    phoenix_v44_cache_record(&mut key, ps);
    phoenix_v44_cache_layout(&mut key, layout);
    phoenix_v44_cache_abi(&mut key, base_abi);
    key
}
