/// Slot 86: the console `CreatePipelineState` variant that takes a
/// `{SIZE_T Size; const void *pPipelineStateSubobjectStream;}` descriptor.
///
/// The stream is parsed structurally, its VS and PS containers are ingested by
/// the bounded console-shader frontend, and the fixed-function state plus input
/// layout are validated before any graphics object is created. A pipeline
/// handle is returned only after a native program was translated into an
/// executable Metal pipeline. A container that carries no native program, or a
/// state the bounded backend cannot execute, is rejected with a trace line that
/// names the rejected input instead of allocating a dummy pipeline.

// PHOENIX_COMPUTE_BATCH_V8: slot 62 is the six-argument extended compute
// creator, not the four-argument graphics stream method. Parse only the
// common compute descriptor prefix and never allocate an unusable PSO.
// SLOT86_NUMERIC_CACHE: memoize the numeric-container extraction in the
// slot-86 ingestion loop. The guest enumerates tens of thousands of PSO
// attempts (35,100 prepared in the PE boot) over only a few hundred
// distinct shader containers, and every attempt re-ran container parsing,
// XDAT census and code unpacking for both stages before any state gate
// was reached. The extraction is a pure function of (stage, container
// bytes) -- it reads no guest memory, no live backend and no env opt-in
// -- so an exact-content key is sound, following the V44 plan-cache
// precedent in `phoenix_v44_parts/plan_cache.rs`. Callers receive clones
// and may truncate `program.code`, so a hit can never be poisoned by an
// earlier caller's mutation. Only the extraction result is cached:
// container admission (V36/V33B acceptance), `phoenix_v70_capture_slot86`
// and native compilation still run per attempt, and failures of native
// creation are never memoized (a backend installed later must be able to
// turn an earlier unsupported attempt into a success). Bounded: at the
// entry cap the cache stops inserting (no eviction).
const SLOT86_NUMERIC_CACHE_MAX: usize = 4096;
static SLOT86_NUMERIC_CACHE: Mutex<
    BTreeMap<Vec<u8>, Result<Vec<crate::cci::PhoenixV3Program>, &'static str>>,
> = Mutex::new(BTreeMap::new());

fn slot86_numeric_cache_key(stage: crate::cci::ShaderStage, blob: &[u8]) -> Vec<u8> {
    let mut key = Vec::with_capacity(blob.len() + 16);
    key.extend_from_slice(stage.name().as_bytes());
    key.push(0);
    key.extend_from_slice(&(blob.len() as u64).to_le_bytes());
    key.extend_from_slice(blob);
    key
}

fn slot86_numeric_cache_get(
    key: &[u8],
) -> Option<Result<Vec<crate::cci::PhoenixV3Program>, &'static str>> {
    match SLOT86_NUMERIC_CACHE.lock() {
        Ok(cache) => cache.get(key).cloned(),
        Err(_) => None,
    }
}

fn slot86_numeric_cache_put(
    key: Vec<u8>,
    value: Result<Vec<crate::cci::PhoenixV3Program>, &'static str>,
) {
    if let Ok(mut cache) = SLOT86_NUMERIC_CACHE.lock() {
        if cache.len() < SLOT86_NUMERIC_CACHE_MAX {
            cache.insert(key, value);
        }
    }
}

fn slot86_extract_numeric_cached(
    blob: &[u8],
    expected: crate::cci::ShaderStage,
) -> Result<Vec<crate::cci::PhoenixV3Program>, &'static str> {
    let key = slot86_numeric_cache_key(expected, blob);
    if let Some(cached) = slot86_numeric_cache_get(&key) {
        return cached;
    }
    let result = crate::cci::phoenix_v3_extract_numeric_programs(blob, expected);
    slot86_numeric_cache_put(key, result.clone());
    result
}

fn phoenix_v8_compute_pso(
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &mut GuestMemory,
    extended: bool,
) -> Result<u64, ExitReason> {
    const POINTER: u64 = 0x8000_4003;
    const NOTIMPL: u64 = 0x8000_4001;
    let (iid, out, extensions, extension_ptr) = if extended {
        let Ok(iid) = a.get(4, m) else {
            return Ok(POINTER);
        };
        let Ok(out) = a.get(5, m) else {
            return Ok(POINTER);
        };
        (iid, out, a.r8 as u32, a.r9)
    } else {
        (a.r8, a.r9, 0, 0)
    };
    if !objects
        .lock()
        .map_err(|_| FAULT)?
        .0
        .get(&a.rcx)
        .is_some_and(|o| o.kind == Kind::Device)
    {
        return Ok(INVALID);
    }
    if out == 0 || m.check_write(out, 8).is_err() {
        return Ok(POINTER);
    }
    let disjoint = |p: u64, n: u64, q: u64, k: u64| match (p.checked_add(n), q.checked_add(k)) {
        (Some(x), Some(y)) => x <= q || y <= p,
        _ => false,
    };
    if !disjoint(out, 8, a.rcx, 8)
        || (a.rdx != 0 && !disjoint(out, 8, a.rdx, 24))
        || (iid != 0 && !disjoint(out, 8, iid, 16))
    {
        return Ok(INVALID);
    }
    // Snapshot prefix/IID before clearing output; also reject overlap with
    // shader input bytes (never modify the caller's shader container).
    let mut desc = [0u8; 24];
    let desc_ok = a.rdx != 0 && m.read_bytes(a.rdx, &mut desc).is_ok();
    let read = |i: usize| u64::from_le_bytes(desc[i..i + 8].try_into().unwrap());
    let (root, code, size) = (read(0), read(8), read(16));
    if desc_ok
        && size != 0
        && (!disjoint(out, 8, code, size) || (root != 0 && !disjoint(out, 8, root, 8)))
    {
        return Ok(INVALID);
    }
    let iid_ok = matches!(read_iid(m,iid),Ok(Some(v)) if v==DXIL_PIPELINE);
    m.write_u64(out, 0).map_err(ExitReason::MemoryFault)?;
    if !iid_ok {
        return Ok(NO_INTERFACE);
    }
    if !desc_ok || code == 0 || size == 0 || size > crate::cci::MAX_CONTAINER_BYTES as u64 {
        return Ok(INVALID);
    }
    if root != 0
        && !objects
            .lock()
            .map_err(|_| FAULT)?
            .0
            .get(&root)
            .is_some_and(|o| {
                matches!(o.kind, Kind::RootSignature | Kind::EmptyRoot) && o.parent == Some(a.rcx)
            })
    {
        return Ok(INVALID);
    }
    if extensions > 64 || (extensions != 0 && extension_ptr == 0) {
        return Ok(INVALID);
    }
    let mut bytes = vec![0u8; size as usize];
    if m.read_bytes(code, &mut bytes).is_err() {
        return Ok(INVALID);
    }
    if crate::cci::DxbcContainer::parse(&bytes).is_err() {
        return Ok(INVALID);
    }
    if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
        eprintln!(
            "[PHOENIX-V8-COMPUTE] slot={} root={root:#x} code_bytes={size} extensions={extensions} out=null hr=0x80004001",
            if extended { 62 } else { 11 }
        );
        for l in crate::cci::structure_lines(&bytes) {
            eprintln!("[PHOENIX-V8-COMPUTE] {l}");
        }
        crate::cci::phoenix_v8_probe_native(&bytes, crate::cci::ShaderStage::Compute, true);
    }

    // V37.3: classify real compute resource requirements before the existing
    // E_NOTIMPL return. No compute handle is created until dispatch is wired.
    if std::env::var_os("XENORA_PHOENIX_V37_3_RESOURCE_TRACE").is_some_and(|v| v == "1") {
        match crate::cci::phoenix_v3_extract_numeric_programs(
            &bytes,
            crate::cci::ShaderStage::Compute,
        ) {
            Ok(programs) => {
                for p in programs {
                    eprintln!(
                        "[PHOENIX-V37.3-COMPUTE-PLAN] stage={} wave32={} plan={:?}",
                        p.record.slot,
                        p.record.wave32,
                        p.record.phoenix_v373_resource_plan()
                    );
                }
            }
            Err(e) => eprintln!("[PHOENIX-V37.3-COMPUTE-PLAN] extraction rejected: {e}"),
        }
    }
    // Correct failure contract until compute ABI, kernel resources and
    // command-list Dispatch are implemented together. No phantom handles.
    Ok(NOTIMPL)
}

fn slot86_create_pipeline_state(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    vt: &[u64],
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let trace = std::env::var_os("XENORA_SLOT86_TRACE").is_some();
    if a.r9 != 0 {
        m.check_write(a.r9, 8).map_err(ExitReason::MemoryFault)?;
        m.write_u64(a.r9, 0).map_err(ExitReason::MemoryFault)?;
    } else {
        // The pipeline handle has nowhere to go; refuse before compiling.
        if trace {
            eprintln!("[SLOT86] descriptor validation rejected: null output pointer");
        }
        return Ok(INVALID);
    }
    if read_iid(m, a.r8)? != Some(DXIL_PIPELINE) {
        if trace {
            eprintln!("[SLOT86] IID rejection: requested interface is not the pipeline-state IID");
        }
        return Ok(NO_INTERFACE);
    }
    if a.rdx == 0 {
        if trace {
            eprintln!("[SLOT86] descriptor validation rejected: null stream descriptor");
        }
        return Ok(INVALID);
    }
    let size = m.read_u64(a.rdx).map_err(ExitReason::MemoryFault)? as usize;
    let stream_at = m
        .read_u64(a.rdx.checked_add(8).ok_or(FAULT)?)
        .map_err(ExitReason::MemoryFault)?;
    if !(16..=crate::pipeline_stream::MAX_PIPELINE_STREAM_BYTES).contains(&size)
        || !size.is_multiple_of(8)
        || stream_at == 0
        || !m.can_read(stream_at, size)
    {
        if trace {
            eprintln!(
                "[SLOT86] descriptor validation rejected: size={size} stream={stream_at:#x} (size, alignment, pointer or readability)"
            );
        }
        return Ok(INVALID);
    }
    if a.r9 != 0 {
        let out_end = a.r9.checked_add(8).ok_or(FAULT)?;
        let stream_end = stream_at.checked_add(size as u64).ok_or(FAULT)?;
        if a.r9 < stream_end && stream_at < out_end {
            if trace {
                eprintln!(
                    "[SLOT86] descriptor validation rejected: output pointer overlaps pipeline stream"
                );
            }
            return Ok(INVALID);
        }
    }
    let mut raw = vec![0u8; size];
    m.read_bytes(stream_at, &mut raw)
        .map_err(ExitReason::MemoryFault)?;
    let parsed = match crate::pipeline_stream::PipelineStream::parse(&raw) {
        Ok(parsed) => parsed,
        Err(error) => {
            if trace {
                eprintln!("[SLOT86] pipeline stream rejected: {error}");
            }
            return Ok(INVALID);
        }
    };

    let mut shaders = Vec::new();
    for (slot, expected) in [
        (
            crate::pipeline_stream::ShaderStageSlot::Vertex,
            crate::cci::ShaderStage::Vertex,
        ),
        (
            crate::pipeline_stream::ShaderStageSlot::Pixel,
            crate::cci::ShaderStage::Pixel,
        ),
    ] {
        let Some(bytecode) = parsed.shader(slot) else {
            if trace {
                eprintln!("[SLOT86] pipeline stream has no {} shader", expected.name());
            }
            return Ok(INVALID);
        };
        if bytecode.pointer == 0 || !(16..=1024 * 1024).contains(&bytecode.length) {
            if trace {
                eprintln!(
                    "[SLOT86] {} shader descriptor pointer={:#x} length={} is out of range",
                    expected.name(),
                    bytecode.pointer,
                    bytecode.length
                );
            }
            return Ok(INVALID);
        }
        let mut blob = vec![0u8; bytecode.length as usize];
        m.read_bytes(bytecode.pointer, &mut blob)
            .map_err(ExitReason::MemoryFault)?;
        shaders.push((expected, blob));
    }

    let mut console = Vec::new();
    let mut rejected = false;
    let mut numeric = Vec::new();
    for (expected, blob) in &shaders {
        match crate::cci::ConsoleShader::parse(blob, *expected) {
            Ok(parsed) => {
                if trace {
                    eprintln!(
                        "[SLOT86] ingested {} container model={}.{} tags={:?} native={}",
                        expected.name(),
                        parsed.shader_model_major(),
                        parsed.shader_model_minor(),
                        parsed.entry_tags,
                        parsed.native.len()
                    );
                }
                console.push(parsed);
            }
            Err(error) => {
                // PHOENIX_V42_SLOT86_RESOURCE: failure of the authored parser
                // is not a container rejection if numeric ingestion succeeds.
                match slot86_extract_numeric_cached(blob, *expected) {
                    Ok(mut programs) if programs.len() == 1 => {
                        let mut program = programs.pop().unwrap();
                        // PHOENIX_V70_SLOT86_CAPTURE: record the numeric program
                        // exactly as the compiler will see it (pre-relocation,
                        // pre-fetch-link), deduplicated by content hash.
                        crate::cci::phoenix_v70_capture_slot86(
                            &program.code,
                            program.record.slot,
                            &program.record,
                        );
                        // Admit the numeric container for pair-wise V36 validation only.
                        // A handle is not allocated until actual native PSO preparation succeeds.
                        if !program.record.wave32
                            && std::env::var_os("XENORA_PHOENIX_V36_GRAPHICS")
                                .is_some_and(|v| v == "1")
                            && matches!(program.record.slot, "VS" | "PS")
                        {
                            if trace {
                                eprintln!(
                                    "[PHOENIX-V42-NUMERIC] stage={} wave32={} code_bytes={} roots={} used={} candidate=V36; PSO not yet compiled",
                                    expected.name(),
                                    program.record.wave32,
                                    program.code.len(),
                                    program.record.root_count,
                                    program.record.resource_count
                                );
                            }
                            numeric.push(program);
                            continue;
                        }
                        if program.record.roots.iter().all(|r| r.kind == 1)
                            && program.record.used.iter().all(|u| u.root_kind == 1)
                        {
                            match xenora_shader::phoenix_v33b_graphics_code(
                                &program.code,
                                program.record.wave32,
                            ) {
                                Ok(code) => {
                                    let len = code.len();
                                    program.code.truncate(len);
                                    if trace {
                                        eprintln!(
                                            "[PHOENIX-V33B-PSO] stage={} wave32={} admitted bounded graphics code bytes={len}; pipeline not yet compiled",
                                            expected.name(),
                                            program.record.wave32
                                        );
                                    }
                                    numeric.push(program);
                                    continue;
                                }
                                Err(reason) => {
                                    if trace {
                                        eprintln!(
                                            "[PHOENIX-V33B-PSO-REJECT] stage={} {reason}",
                                            expected.name()
                                        );
                                    }
                                }
                            }
                        }
                        if trace {
                            eprintln!(
                                "[PHOENIX-V18-PSO] stage={} decoded but native root/Wave64 ABI not yet executable",
                                expected.name()
                            );
                        }
                    }
                    _ => {}
                }
                rejected = true;
                if trace {
                    eprintln!(
                        "[SLOT86] {} container not admitted ({} bytes); authored parser: {error}",
                        expected.name(),
                        blob.len()
                    );
                    for line in crate::cci::structure_lines(blob) {
                        eprintln!("[SLOT86]   {} container structure: {line}", expected.name());
                    }
                    crate::cci::phoenix_v8_probe_native(blob, *expected, false);
                    match crate::cci::phoenix_v3_extract_numeric_programs(blob, *expected) {
                        Ok(programs) => {
                            for program in programs {
                                eprintln!(
                                    "[PHOENIX-V3-NATIVE] stage={} slot={} code_bytes={} wave32={} roots={} resources={} execution=unsupported",
                                    expected.name(),
                                    program.record.slot,
                                    program.code.len(),
                                    program.record.wave32,
                                    program.record.root_count,
                                    program.record.resource_count
                                );
                            }
                        }
                        Err(reason) => eprintln!(
                            "[PHOENIX-V3-NATIVE] stage={} rejected: {reason}",
                            expected.name()
                        ),
                    }
                }
            }
        }
    }
    if rejected {
        return Ok(UNSUPPORTED);
    }
    // Authored and numeric inputs must not silently mix different ABIs.
    let (vertex_code, pixel_code) = if numeric.len() == 2 && console.is_empty() {
        (numeric[0].code.as_slice(), numeric[1].code.as_slice())
    } else if console.len() == 2 && numeric.is_empty() {
        let (Some(v), Some(p)) = (
            console[0].code(crate::cci::ShaderStage::Vertex),
            console[1].code(crate::cci::ShaderStage::Pixel),
        ) else {
            return Ok(UNSUPPORTED);
        };
        (v, p)
    } else {
        return Ok(UNSUPPORTED);
    };

    let mut elements = Vec::new();
    match parsed.input_layout() {
        Ok(layout) => {
            if layout.count > 0 {
                let mut bytes = vec![0u8; layout.count as usize * 32];
                m.read_bytes(layout.pointer, &mut bytes)
                    .map_err(ExitReason::MemoryFault)?;
                for element in bytes.chunks_exact(32) {
                    let array: [u8; 32] = element.try_into().map_err(|_| FAULT)?;
                    match crate::graphics_pipeline::InputElement::parse(&array) {
                        Ok(element) => elements.push(element),
                        Err(error) => {
                            if trace {
                                eprintln!("[SLOT86] input element rejected: {error}");
                            }
                            return Ok(INVALID);
                        }
                    }
                }
            }
        }
        Err(error) => {
            if trace {
                eprintln!("[SLOT86] input layout rejected: {error}");
            }
            return Ok(INVALID);
        }
    }
    let mut user_sgprs = None;
    for shader in &console {
        if let Some(metadata) = shader.metadata {
            if metadata.architecture != 0x0000_1030 {
                if trace {
                    eprintln!(
                        "[SLOT86] native program names architecture {:#x}, not gfx1030",
                        metadata.architecture
                    );
                }
                return Ok(UNSUPPORTED);
            }
            if user_sgprs.is_some_and(|count| count != metadata.user_sgpr_count) {
                if trace {
                    eprintln!("[SLOT86] stages disagree on the user SGPR count");
                }
                return Ok(INVALID);
            }
            user_sgprs = Some(metadata.user_sgpr_count);
        }
    }
    let mut root_has_srv_sampler = false;
    let mut v36_root_signature = None;
    match parsed.root_signature() {
        None | Some(0) => {}
        Some(pointer) => {
            let root_handle = objects
                .lock()
                .map_err(|_| FAULT)?
                .0
                .get(&pointer)
                .filter(|object| {
                    matches!(object.kind, Kind::RootSignature | Kind::EmptyRoot)
                        && object.parent == Some(a.rcx)
                })
                .map(|object| object.handle);
            let Some(root_handle) = root_handle else {
                if trace {
                    eprintln!(
                        "[SLOT86] root signature {pointer:#x} is not a live object of this device"
                    );
                }
                return Ok(INVALID);
            };
            v36_root_signature = Some(root_handle);
            root_has_srv_sampler = state
                .graphics
                .lock()
                .map_err(|_| FAULT)?
                .root_signature_has_srv_and_sampler(root_handle);
        }
    }
    let v36_pair = numeric.len() == 2 && numeric.iter().all(|p| !p.record.wave32);
    let texture_bindings = if !v36_pair && root_has_srv_sampler && user_sgprs.unwrap_or(0) == 0 {
        vec![xenora_shader::TextureBinding {
            resource: 0,
            sampler: 8,
            texture: 0,
            sampler_index: 0,
        }]
    } else {
        Vec::new()
    };
    let mut spec = match crate::graphics_pipeline::PipelineSpec::derive_with_textures_v366(
        &parsed,
        crate::cci::ShaderStage::Vertex,
        user_sgprs.unwrap_or(0),
        &elements,
        texture_bindings,
        v36_pair && std::env::var_os("XENORA_PHOENIX_V36_6_FORMATS").is_some_and(|v| v == "1"),
    ) {
        Ok(spec) => spec,
        Err(error) => {
            if trace || std::env::var_os("XENORA_PHOENIX_V36_6_FORMATS").is_some_and(|v| v == "1") {
                eprintln!("[PHOENIX-V36.7-PSO-ROUTE] v36_pair={v36_pair}");
                eprintln!(
                    "[PHOENIX-V36.6-PSO-CENSUS] rt={:?} depth={:?} samples={:?} blend={:?} rasterizer={:?}",
                    parsed.render_target_formats(),
                    parsed.depth_stencil_format(),
                    parsed.sample_desc(),
                    parsed.blend(),
                    parsed.rasterizer()
                );
                for kind in [
                    crate::pipeline_stream::SubobjectKind::DepthStencil,
                    crate::pipeline_stream::SubobjectKind::DepthStencil1,
                ] {
                    if let Some(raw) = parsed.get(kind) {
                        eprintln!("[PHOENIX-V36.6-DEPTH-STATE] {kind:?} bytes={raw:02x?}");
                    }
                }
                eprintln!("[SLOT86] pipeline state rejected: {error}");
            }
            return Ok(UNSUPPORTED);
        }
    };

    // PHOENIX_V48_VERTEX_FETCH: change only the exact numeric vertex program
    // with a fully checked, explicit fetch contract. Ordinary numeric and
    // authored shaders continue to use their existing paths.
    let mut linked_vertex = None;
    if v36_pair && std::env::var_os("XENORA_PHOENIX_V48_FETCH").is_some_and(|v| v == "1") {
        let result = (|| -> Result<Option<(Vec<u8>, xenora_shader::GraphicsAbi)>, &'static str> {
            let Some(at) = xenora_shader::phoenix_v48_fetch_call(vertex_code)? else {
                return Ok(None);
            };
            let record = &numeric[0].record;
            if record.slot != "VS" || record.wave32 {
                return Err("V48 vertex stage identity");
            }
            // The link pair is clobbered by SWAPPC; no root or descriptor
            // may supply it as a data source in the ordinary graphics ABI.
            let overlaps = |base: u8, words: u32| {
                u32::from(base) < 6 && u32::from(base).saturating_add(words) > 4
            };
            if record.roots.iter().any(|r| overlaps(r.user_data, r.words))
                || record
                    .used
                    .iter()
                    .any(|u| overlaps(u.user_data, u32::from(u.descriptor_words)))
            {
                return Err("V48 fetch link pair overlaps resource metadata");
            }
            let (_, blob) = shaders
                .iter()
                .find(|(stage, _)| *stage == crate::cci::ShaderStage::Vertex)
                .ok_or("V48 vertex container absent")?;
            let fetched = crate::cci::phoenix_v48_fetch_inputs(blob, vertex_code)?;
            let layout = parsed.input_layout().map_err(|_| "V48 input layout")?;
            if layout.count as usize != elements.len() {
                return Err("V48 input layout count");
            }
            let mut names = Vec::new();
            for i in 0..elements.len() {
                let address = layout
                    .pointer
                    .checked_add((i * 32) as u64)
                    .ok_or("V48 input element address")?;
                let name = m
                    .read_u64(address)
                    .map_err(|_| "V48 input semantic pointer")?;
                names.push(phoenix_v48_semantic(m, name)?);
            }
            let abi = phoenix_v48_remap_fetch(&spec.abi, &elements, &names, &fetched)?;
            let code = xenora_shader::phoenix_v48_link_fetch(vertex_code, at, &abi)?;
            if trace {
                eprintln!(
                    "[PHOENIX-V48-FETCH-ABI] call_offset={at:#x} inputs={} attributes={:?} executable_bytes={}",
                    fetched.len(),
                    abi.vertex_attributes,
                    code.len()
                );
            }
            Ok(Some((code, abi)))
        })();
        match result {
            Ok(Some((code, abi))) => {
                spec.abi = abi;
                linked_vertex = Some(code);
            }
            Ok(None) => {}
            Err(reason) => {
                if trace {
                    eprintln!("[PHOENIX-V48-FETCH-REJECT] {reason}");
                    xenora_shader::phoenix_v52_census_report("VS", vertex_code);
                    xenora_shader::phoenix_v52_census_report("PS", pixel_code);
                }
                return Ok(UNSUPPORTED);
            }
        }
    }
    let vertex_code = linked_vertex.as_deref().unwrap_or(vertex_code);

    // SLOT86_HOLD: snapshot the device under a brief Objects lock, then drop
    // it before native compilation. Holding `objects` across translation
    // and Metal pipeline creation (the previous shape) stalled every other
    // object service -- FrameStatisticsX, Release, resource creation --
    // behind one pipeline's compile. This mirrors the larp split
    // (`pipeline/make.rs`): host pipelines are made without the
    // title-input lock held, and only a draw asking for that pipeline waits
    // (`ready`/`wait_for`); everything else proceeds. The guest call itself
    // still blocks until the native pipeline exists and no handle is
    // published before `create_*` succeeds below -- Xenora has no
    // per-pipeline pending object a draw could wait on, so deferring the
    // return (success before creation) would hand the guest a phantom.
    // The device is re-validated under a fresh Objects lock before
    // allocation, since another guest thread may release it while the
    // compile runs unlocked.
    let dev_handle = {
        let o = objects.lock().map_err(|_| FAULT)?;
        let Some(d) = o.0.get(&a.rcx).filter(|x| x.kind == Kind::Device) else {
            if trace {
                eprintln!("[SLOT86] device validation rejected: invalid device object");
            }
            return Ok(INVALID);
        };
        if d.references == u32::MAX {
            if trace {
                eprintln!(
                    "[SLOT86] pipeline ownership rejected: device reference count exhausted"
                );
            }
            return Ok(OUT_OF_MEMORY);
        }
        d.handle
    };
    let pipeline_handle = {
        let mut g = state.graphics.lock().map_err(|_| FAULT)?;
        let native_result = if numeric.len() == 2 && numeric.iter().any(|p| !p.record.wave32) {
            if !std::env::var_os("XENORA_PHOENIX_V36_GRAPHICS").is_some_and(|v| v == "1")
                || numeric.iter().any(|p| p.record.wave32)
            {
                Err(GraphicsError::Unsupported(
                    "V36 Wave64 graphics not enabled or mixed stage widths",
                ))
            } else if let Some(root) = v36_root_signature {
                match (
                    crate::graphics_pipeline::phoenix_v368_depth_state(&parsed),
                    crate::graphics_pipeline::phoenix_v371_stencil_state(&parsed),
                ) {
                    (Some(depth), Some(stencil)) => g.phoenix_v36_create_graphics_pipeline(
                        dev_handle,
                        vertex_code,
                        pixel_code,
                        &numeric[0].record,
                        &numeric[1].record,
                        root,
                        &spec,
                        depth,
                        stencil,
                    ),
                    _ => Err(GraphicsError::Unsupported(
                        "V46 invalid depth/stencil state",
                    )),
                }
            } else {
                Err(GraphicsError::Unsupported(
                    "V36 direct root signature missing",
                ))
            }
        } else if numeric.len() == 2 && numeric.iter().any(|p| !p.record.roots.is_empty()) {
            g.phoenix_v27_create_direct_pipeline(
                dev_handle,
                vertex_code,
                pixel_code,
                &numeric[0].record,
                &numeric[1].record,
                &spec.abi,
            )
        } else {
            g.create_rdna2_pipeline_from_native(dev_handle, vertex_code, pixel_code, &spec.abi)
        };
        match native_result {
            Ok(handle) => handle,
            Err(error) => {
                if trace {
                    let phase = match &error {
                        GraphicsError::BackendError(message)
                            if message.starts_with("graphics ABI:") =>
                        {
                            "unsupported ABI"
                        }
                        GraphicsError::BackendError(message)
                            if message.starts_with("RDNA2 ABI compile:") =>
                        {
                            "shader compilation"
                        }
                        GraphicsError::BackendError(_) => "native pipeline preparation or backend",
                        GraphicsError::Unsupported(_) => "unsupported pipeline backend",
                        _ => "pipeline creation",
                    };
                    eprintln!("[SLOT86] {phase} rejected: {error}");
                    eprintln!(
                        "[PHOENIX-V37.1-PSO-REJECT] native={error:?} vs_bytes={} ps_bytes={}",
                        vertex_code.len(),
                        pixel_code.len()
                    );
                }
                return Ok(UNSUPPORTED);
            }
        }
    };
    if trace {
        eprintln!(
            "[SLOT86] created pipeline handle={} vs={} ps={} rt={} abi_vb={}",
            pipeline_handle.to_u64(),
            vertex_code.len(),
            pixel_code.len(),
            spec.render_targets.count,
            spec.abi.vertex_buffers.len()
        );
    }
    // Re-validate the device and allocate under a fresh Objects lock (see
    // SLOT86_HOLD). The lock is dropped before the failure path takes the
    // graphics lock to destroy the just-created pipeline, so this call
    // never nests Objects -> graphics outside the compile above.
    let (device_live, allocated) = {
        let mut o = objects.lock().map_err(|_| FAULT)?;
        let device_live = o
            .0
            .get(&a.rcx)
            .is_some_and(|x| x.kind == Kind::Device && x.references != u32::MAX);
        let allocated = if device_live {
            allocate(
                m,
                &mut o,
                Kind::Rdna2Pipeline,
                pipeline_handle,
                Some(a.rcx),
                vt,
            )
        } else {
            Ok(None)
        };
        (device_live, allocated)
    };
    match allocated {
        Ok(Some(pointer)) => {
            m.write_u64(a.r9, pointer)
                .map_err(ExitReason::MemoryFault)?;
            Ok(0)
        }
        result => {
            if trace {
                if device_live {
                    eprintln!("[SLOT86] pipeline object allocation rejected: {result:?}");
                } else {
                    eprintln!(
                        "[SLOT86] device validation rejected: device released during pipeline compilation"
                    );
                }
            }
            let _ = state
                .graphics
                .lock()
                .map_err(|_| FAULT)?
                .destroy_rdna2_pipeline(pipeline_handle);
            match result {
                Err(error) => Err(error),
                _ if !device_live => Ok(INVALID),
                _ => Ok(OUT_OF_MEMORY),
            }
        }
    }
}

#[cfg(test)]
mod pso_tests {
    use super::*;
    use crate::cpu::CpuState;
    use crate::graphics::CompiledRdna2Pipeline;
    use crate::memory::MemoryPermissions;
    use std::sync::atomic::{AtomicBool, Ordering};
    use xenora_shader::{Architecture, CompileError, GraphicsAbi};

    const VERTEX_CODE: &[u8] = include_bytes!("../../../../../fixtures/rdna2/x9-varying-vs.bin");
    const PIXEL_CODE: &[u8] = include_bytes!("../../../../../fixtures/rdna2/x9-varying-ps.bin");

    fn call(
        registry: &ImportRegistry,
        module: &str,
        name: &str,
        memory: &mut GuestMemory,
        args: [u64; 4],
    ) -> u64 {
        let binding = registry.binding(module, name).unwrap();
        let mut cpu = CpuState::new(0x1000, 0x8000);
        (binding.handler)(
            &Win64Args {
                rcx: args[0],
                rdx: args[1],
                r8: args[2],
                r9: args[3],
                rsp: 0x8000,
            },
            &mut cpu,
            memory,
        )
        .unwrap()
    }

    fn input_elements() -> [u8; 64] {
        let mut out = [0u8; 64];
        for (index, offset) in [(0usize, 0u32), (1, 16)] {
            let at = index * 32;
            out[at + 12..at + 16].copy_from_slice(&2u32.to_le_bytes());
            out[at + 16..at + 20].copy_from_slice(&0u32.to_le_bytes());
            out[at + 20..at + 24].copy_from_slice(&offset.to_le_bytes());
        }
        out
    }

    fn pipeline_stream(
        vertex: (u64, u64),
        pixel: (u64, u64),
        input_pointer: u64,
        input_count: u32,
    ) -> Vec<u8> {
        crate::pipeline_stream::PipelineStreamBuilder::new()
            .subobject(
                crate::pipeline_stream::SubobjectKind::RootSignature,
                &crate::pipeline_stream::root_signature_payload(0),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::VertexShader,
                &crate::pipeline_stream::shader_payload(vertex.0, vertex.1),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::PixelShader,
                &crate::pipeline_stream::shader_payload(pixel.0, pixel.1),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::Blend,
                &crate::pipeline_stream::blend_disabled_payload(&[0xf, 0, 0, 0, 0, 0, 0, 0]),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::SampleMask,
                &u32::MAX.to_le_bytes(),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::Rasterizer,
                &crate::pipeline_stream::rasterizer_payload(3, 1, true),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::SampleDesc,
                &crate::pipeline_stream::sample_desc_payload(1, 0),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::InputLayout,
                &crate::pipeline_stream::input_layout_payload(input_pointer, input_count),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::PrimitiveTopology,
                &3u32.to_le_bytes(),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::RenderTargetFormats,
                &crate::pipeline_stream::render_target_formats_payload(&[28]),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::DepthStencilFormat,
                &0u32.to_le_bytes(),
            )
            .build()
    }

    #[test]
    fn pso_numeric_cache_get_put_clones_and_stage_key() {
        let program = crate::cci::PhoenixV3Program {
            record: crate::cci::NativeRecordCensus {
                slot: "VS",
                code_offset: 0,
                code_size: 4,
                wave32: false,
                root_count: 0,
                resource_count: 0,
                roots: Vec::new(),
                used: Vec::new(),
                vgprs: 0,
            },
            code: vec![1, 2, 3, 4],
        };
        let key = slot86_numeric_cache_key(
            crate::cci::ShaderStage::Vertex,
            b"pso-cache-test-blob",
        );
        slot86_numeric_cache_put(key.clone(), Ok(vec![program.clone()]));
        let mut got = slot86_numeric_cache_get(&key)
            .expect("cache hit")
            .expect("cached Ok");
        assert_eq!(got, vec![program]);
        // Callers truncate the returned code (the V33B admission path); the
        // cached entry must keep the full extraction.
        got[0].code.truncate(2);
        let again = slot86_numeric_cache_get(&key)
            .expect("cache hit")
            .expect("cached Ok");
        assert_eq!(again[0].code, vec![1, 2, 3, 4]);

        // The stage is part of the key: the same bytes as a pixel container
        // are a different extraction.
        let pixel_key = slot86_numeric_cache_key(
            crate::cci::ShaderStage::Pixel,
            b"pso-cache-test-blob",
        );
        assert_ne!(key, pixel_key);
        assert!(slot86_numeric_cache_get(&pixel_key).is_none());

        // Extraction failures cache as failures (pure parse of identical
        // bytes), distinct from a miss.
        let err_key = slot86_numeric_cache_key(
            crate::cci::ShaderStage::Vertex,
            b"pso-cache-test-err",
        );
        slot86_numeric_cache_put(err_key.clone(), Err("synthetic"));
        assert_eq!(
            slot86_numeric_cache_get(&err_key),
            Some(Err("synthetic"))
        );
    }

    #[test]
    fn pso_compile_runs_without_holding_objects_lock() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let mut m = GuestMemory::new();
        for base in [0x8000u64, 0x10000, 0x20000] {
            m.map_region(base, 0x2000, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        m.write_bytes(0x10000, &DEVICE).unwrap();
        assert_eq!(
            call(
                &mut registry,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let device = m.read_u64(0x10100).unwrap();
        m.write_bytes(0x20900, &DXIL_PIPELINE).unwrap();
        m.write_bytes(0x20400, &input_elements()).unwrap();

        // Backend whose compiler probes the Objects lock from inside the
        // compile: success is possible only if slot 86 dropped the lock
        // before calling into the graphics backend (SLOT86_HOLD). The call
        // must still complete synchronously with a real pipeline object.
        let probe_objects = Arc::clone(&objects);
        let objects_free = Arc::new(AtomicBool::new(false));
        let objects_free_probe = Arc::clone(&objects_free);
        state
            .graphics
            .lock()
            .unwrap()
            .set_rdna2_abi_pipeline_backend(
                move |vs, ps, abi: &GraphicsAbi| {
                    if let Ok(_held) = probe_objects.try_lock() {
                        objects_free_probe.store(true, Ordering::SeqCst);
                    }
                    let compiled = xenora_shader::compile_graphics_with_abi(
                        Architecture::Gfx1030,
                        vs,
                        ps,
                        abi,
                    )
                    .map_err(|error: CompileError| {
                        GraphicsError::BackendError(error.to_string())
                    })?;
                    Ok(CompiledRdna2Pipeline {
                        uses_textures: false,
                        msl: compiled.msl,
                        prepared: None,
                    })
                },
                |_| Err(GraphicsError::Unsupported("test renderer")),
            );

        let vs =
            crate::cci::build_console_shader(crate::cci::ShaderStage::Vertex, 6, VERTEX_CODE, 0, 0);
        let ps =
            crate::cci::build_console_shader(crate::cci::ShaderStage::Pixel, 6, PIXEL_CODE, 0, 0);
        let ps_at = (0x20000 + vs.len() as u64 + 3) & !3;
        m.write_bytes(0x20000, &vs).unwrap();
        m.write_bytes(ps_at, &ps).unwrap();
        let stream = pipeline_stream(
            (0x20000, vs.len() as u64),
            (ps_at, ps.len() as u64),
            0x20400,
            2,
        );
        m.write_bytes(0x21000, &stream).unwrap();
        m.write_u64(0x20800, stream.len() as u64).unwrap();
        m.write_u64(0x20808, 0x21000).unwrap();
        m.write_u64(0x20920, 0xdead_beef).unwrap();
        assert_eq!(
            call(
                &mut registry,
                PRIVATE,
                "CreatePipelineStateX",
                &mut m,
                [device, 0x20800, 0x20900, 0x20920]
            ),
            0
        );
        assert!(
            objects_free.load(Ordering::SeqCst),
            "native compilation ran while the Objects lock was held"
        );
        let pointer = m.read_u64(0x20920).unwrap();
        assert_ne!(pointer, 0);
        let (kind, handle) = {
            let objects = objects.lock().unwrap();
            let object = objects.0.get(&pointer).expect("the pipeline object");
            (object.kind, object.handle)
        };
        assert_eq!(kind, Kind::Rdna2Pipeline);
        state
            .graphics
            .lock()
            .unwrap()
            .destroy_rdna2_pipeline(handle)
            .expect("the pipeline was executable");
    }
}

