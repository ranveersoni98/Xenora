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
    /// Pipeline primitive topology (triangle list or rectangle list).
    topology: crate::pipeline_stream::PrimitiveTopology,
    root: GraphicsHandle,
    bindings: Vec<PhoenixV44Binding>,
    textures: Vec<PhoenixV44Texture>,
    color: u32,
    additional_formats: Vec<u32>,
    depth: u32,
    depth_state: [u32; 2],
    stencil: [u32; 7],
}
pub struct PhoenixV44Draw<'a> {
    /// Live prepared pipeline state, or `None` when the loader released
    /// it at a present boundary because `prepared_desc` can rebuild it.
    pub prepared: Option<&'a Arc<dyn std::any::Any + Send + Sync>>,
    /// Descriptor the prepared state was built from; the backend
    /// re-prepares from it when `prepared` is `None`.
    pub prepared_desc: Option<&'a xenora_metal::PreparedPipelineDesc>,
    pub vertex_buffers: &'a [AbiBufferStream],
    pub constant_buffers: &'a [AbiBufferStream],
    /// Resolved texture bytes in the translated stage namespace.
    pub textures: &'a [PhoenixV44ResolvedTexture<'a>],
    /// Resolved sampler state in the translated stage namespace.
    pub samplers: &'a [PhoenixV44ResolvedSampler<'a>],
    pub vertex_count: u32,
    pub viewport: (usize, usize),
    pub initial: Option<&'a [u8]>,
    pub additional: &'a [&'a [u8]],
    pub clear: [u8; 4],
    pub depth: Option<&'a PhoenixV16MsaaToken>,
    pub depth_state: [u32; 2],
    pub stencil: [u32; 7],
    pub stencil_reference: u32,
    /// Retained color token to render into in place (Metal
    /// `MTLLoadAction::Load`, no seed upload, no readback);
    /// `Some` only for the single-attachment token branches when
    /// `XENORA_RETAINED_DRAWS=1` admits it. `initial` is then
    /// `None`: a backend that does not implement the retained
    /// branch must refuse rather than clear-load, so loaders never
    /// pass `Some(token)` together with a seed.
    pub retained_target: Option<&'a PhoenixV16MsaaToken>,
}
/// A texture resolved at draw time: format, extent, bytes and stage slot.
pub struct PhoenixV44ResolvedTexture<'a> {
    pub visibility: u32,
    pub slot: u8,
    pub format: TextureFormat,
    pub width: u32,
    pub height: u32,
    pub bytes: &'a [u8],
    /// Loader content hash of `bytes` from the sampled read, when it
    /// computed one (see `TextureView::content_hash`); `None` for
    /// bytes constructed outside that read. Backends should key
    /// sampled-texture caches on it instead of rehashing `bytes`.
    pub content_hash: Option<(u64, u64)>,
}

impl<'a> PhoenixV44ResolvedTexture<'a> {
    /// The loader-computed content hash of `bytes`, when available.
    pub fn sampled_content_hash(&self) -> Option<(u64, u64)> {
        self.content_hash
    }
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
            &[(u32, [u8; 8])],
            u32,
        ) -> Result<CompiledRdna2Pipeline, GraphicsError>
        + Send
        + Sync,
>;
type PhoenixV44Renderer =
    Arc<dyn Fn(&PhoenixV44Draw<'_>) -> Result<Vec<Vec<u8>>, GraphicsError> + Send + Sync>;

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
