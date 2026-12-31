// === BEGIN PHOENIX-COMPUTE-SPLIT REGION ===
// Owned region for the `CS_TemporalResolve2_Opaque_FrameStatistics`
// (hash `71883e40620a567a`) investigation: compute-dispatch *argument*
// handling in this file only. Nothing outside the marked regions in
// `crates/loader/src/graphics/recording.rs` is owned or changed here.
//
// Why this exists: the reference implementation (larp, not vendored)
// runs that shader's indirect dispatch in parts because D3D12 caps a
// dispatch dimension at 65,535 groups while the title asks for 129,600
// groups in x at 2160p (`larp-gpu/src/indirect.rs`: `OVER` entry
// `71883e40620a567a`, `SPLIT = 4`, `PART = 65_535`, the clamp shader's
// split branch, and `bound_split`). Each part after the first carries
// `group_base_x = part * 65_535`, which the translated shader adds to
// its group id (`USER_GROUP_BASE` in larp-shader's lowering).
//
// Xenora has no compute execution to split *for* yet: the execution
// arm for `GraphicsCommand::Dispatch` exists in `submit_sync.rs`
// (`phoenix_v36_apply_dispatch`), but no compute program exists for it
// to run — compute PSO creation in the service layer records a
// deferred pipeline wrapping a null graphics handle and compiles
// nothing, and a guest dispatch reaches the arm only when a bound
// pipeline was recorded for it (the `ListDispatch` slot resolves the
// last `SetRdna2Pipeline` on the list via
// `cmd_dispatch_with_bound_pipeline`; unbound dispatches are counted
// at record time instead of being recorded) — so the arm
// counted-drops the dispatch with a per-drop diagnostic instead of
// running it. `ExecuteIndirect` is likewise
// unsupported. Metal itself does not impose the 65,535 cap, so the
// split below is *not* a claim that Metal needs it: it preserves the
// exact argument arithmetic a future executor must apply if it
// honours the D3D12/console 65,535-per-dispatch limit.
// `cmd_dispatch` records the guest's counts verbatim, unsplit; the
// split is computed by the execution arm (currently only to report
// the parts in its drop diagnostic). It does not fix the shader-side
// idle-LDS-read handling, which lives in the shader compiler
// (`crates/shader`), outside this region.

/// Most groups in x one dispatch part may ask for (larp `PART`).
pub const COMPUTE_DISPATCH_PART_MAX_GROUPS_X: u32 = 65_535;

/// Most parts one split dispatch is written as (larp `SPLIT`).
pub const COMPUTE_DISPATCH_MAX_PARTS: usize = 4;

/// Per-dispatch group budget of the larp clamp (`GROUPS`, 2^20):
/// a clamped record whose `x * y` exceeds `GROUPS / z` runs empty.
const COMPUTE_DISPATCH_MAX_GROUPS: u32 = 1 << 20;

/// One part of a split compute dispatch: the group counts to dispatch
/// and the group-id-x base a `USER_GROUP_BASE`-style shader adds to
/// the part-local group id to recover the unsplit dispatch's id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ComputeDispatchPart {
    pub groups: [u32; 3],
    pub group_base_x: u32,
}

/// Split a compute dispatch of `x` x `y` x `z` groups into at most
/// [`COMPUTE_DISPATCH_MAX_PARTS`] parts of at most
/// [`COMPUTE_DISPATCH_PART_MAX_GROUPS_X`] groups in x, mirroring the
/// larp clamp's dispatch branch:
///
/// * dimensions are first clamped to 65,535 each;
/// * only a one-dimensional dispatch (`y` and `z` at most 1 after
///   clamping) whose requested `x` fits the parts
///   (`x <= 4 * 65_535`) is split whole, part `i` covering the x
///   range starting at `i * 65_535` (`group_base_x`) with `y`/`z`
///   repeated, empty parts keeping `y`/`z` and `x = 0`;
/// * any other dispatch runs only its first clamped part in x
///   (the rest have `x = 0`), so an over-large or garbage record
///   (e.g. an unwritten all-ones slot) cannot expand without bound;
/// * a clamped record over the per-dispatch group budget runs
///   nothing: every part is `(0, 0, 0)` at base 0.
pub fn split_compute_dispatch(
    x: u32,
    y: u32,
    z: u32,
) -> [ComputeDispatchPart; COMPUTE_DISPATCH_MAX_PARTS] {
    let part_max = COMPUTE_DISPATCH_PART_MAX_GROUPS_X;
    let clamped = [x.min(part_max), y.min(part_max), z.min(part_max)];
    let over_budget = clamped[2] != 0
        && u64::from(clamped[0]) * u64::from(clamped[1])
            > u64::from(COMPUTE_DISPATCH_MAX_GROUPS) / u64::from(clamped[2]);
    if over_budget {
        return [ComputeDispatchPart {
            groups: [0, 0, 0],
            group_base_x: 0,
        }; COMPUTE_DISPATCH_MAX_PARTS];
    }
    let split_eligible =
        clamped[1] <= 1 && clamped[2] <= 1 && x <= part_max * COMPUTE_DISPATCH_MAX_PARTS as u32;
    let total_x = if split_eligible { x } else { clamped[0] };
    std::array::from_fn(|part| {
        let before = part as u32 * part_max;
        let part_x = if total_x > before {
            (total_x - before).min(part_max)
        } else {
            0
        };
        ComputeDispatchPart {
            groups: [part_x, clamped[1], clamped[2]],
            group_base_x: before,
        }
    })
}

/// Console `DispatchX` flag bit (0x20, `USE_THREAD_DIMENSIONS` per
/// Xbox/AMD PM4 research): the dispatch arguments are thread counts,
/// not thread-group counts.
///
/// No `DispatchX` service slot exists in-tree today (grep of
/// `crates/loader/src/services` finds no `DispatchX` entry; the only
/// in-tree mentions are unrelated DBT comments), so no caller feeds
/// flags through this yet — this constant and
/// [`console_dispatchx_groups`] are the conversion a future slot must
/// use instead of recording thread counts as groups.
pub const CONSOLE_DISPATCHX_USE_THREAD_DIMENSIONS: u32 = 0x20;

/// Convert console `DispatchX` dimensions to thread-group counts.
///
/// Without [`CONSOLE_DISPATCHX_USE_THREAD_DIMENSIONS`] the dimensions
/// are already group counts and pass through verbatim. With the bit
/// set they are thread counts, converted per axis by ceiling division
/// by that axis's PSO numthreads (`ceil(count / threads)`, so a
/// partial final group still runs: 100 threads at 32 threads/group is
/// 4 groups). Unknown numthreads (`None`) or a zero numthreads axis
/// fails closed with `None`: the caller must not record the dispatch
/// (counted-drop and log instead), never guess a group size. The
/// converted counts are ordinary group counts afterwards, so a
/// >65,535-group result lands in the same verbatim recording and
/// [`split_compute_dispatch`] execution arithmetic as `Dispatch`.
pub fn console_dispatchx_groups(
    counts: [u32; 3],
    flags: u32,
    numthreads: Option<[u32; 3]>,
) -> Option<[u32; 3]> {
    if flags & CONSOLE_DISPATCHX_USE_THREAD_DIMENSIONS == 0 {
        return Some(counts);
    }
    let threads = numthreads?;
    if threads.iter().any(|&n| n == 0) {
        return None;
    }
    let mut groups = [0u32; 3];
    for axis in 0..3 {
        let ceil = (u64::from(counts[axis]) + u64::from(threads[axis]) - 1)
            / u64::from(threads[axis]);
        groups[axis] = u32::try_from(ceil).ok()?;
    }
    Some(groups)
}
// === END PHOENIX-COMPUTE-SPLIT REGION (arguments) ===

/// Outcome of [`GraphicsContext::cmd_dispatch_with_bound_pipeline`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoundDispatchOutcome {
    /// A `Dispatch` command naming the bound pipeline was recorded
    /// with the guest's verbatim group counts.
    Recorded,
    /// No pipeline was bound on the list (no recorded
    /// `SetRdna2Pipeline`, or a provisioned-DXIL pipeline bind was the
    /// latest pipeline bind): nothing was recorded. A nonzero dispatch
    /// was counted and logged at record time by
    /// `GraphicsContext::note_record_time_unbound_dispatch`; a
    /// zero-group dispatch is a no-op and is not counted, mirroring
    /// the execution arm.
    Unbound,
}

/// Unrestricted depth bounds: every fragment depth in `[0.0, 1.0]` passes,
/// which is the default recorded by `cmd_set_depth_bounds` callers and the
/// [`PhoenixV36ExecState`] initial value (`PhoenixV374DepthBounds` is only
/// recorded once a list sets bounds explicitly).
pub const DEPTH_BOUNDS_UNRESTRICTED: (f32, f32) = (0.0, 1.0);

/// Whether depth bounds narrower than the unrestricted range actually
/// restrict any fragment. Recorded bounds are validated finite with
/// `min <= max` by [`GraphicsContext::cmd_set_depth_bounds`], so this is a
/// plain comparison against [`DEPTH_BOUNDS_UNRESTRICTED`].
#[must_use]
pub fn depth_bounds_restricts(min_depth: f32, max_depth: f32) -> bool {
    (min_depth, max_depth) != DEPTH_BOUNDS_UNRESTRICTED
}

/// Depth-bounds pass predicate for a fragment's *incoming* depth: the
/// fragment passes iff `min_depth <= depth <= max_depth`.
///
/// This is the discard-based approximation of `OMSetDepthBounds` for
/// translators that already have the fragment depth available (the
/// interpolated `SV_Position.z`, e.g. a Metal stage-in `position.z`):
/// such a translator discards when this returns `false`. It is deliberately
/// *not* a test against the stored depth attachment: unlike the depth
/// test itself, the bounds test in D3D12 gates the incoming fragment.
/// Non-finite inputs fail closed (no fragment passes).
///
/// Metal has no depth-bounds test in `MTLRenderPipelineDescriptor`
/// (verified against the macOS SDK headers: the descriptor carries only
/// `depthAttachmentPixelFormat`), so the native route is the encoder
/// method `setDepthTestMinBound:maxBound:` (`macOS 26.0+`) in the Metal
/// crate, with this predicate as the pre-26 / no-encoder approximation
/// where a translator already carries fragment depth. Neither consumer
/// exists yet, so the DXIL service handler counts restricting bounds as
/// recorded-but-unapplied instead of dropping them silently (see
/// `dxil_depth_bounds_method` in `services/d3d12_device/dxil.rs`).
#[must_use]
pub fn depth_bounds_allows_fragment(min_depth: f32, max_depth: f32, depth: f32) -> bool {
    min_depth.is_finite()
        && max_depth.is_finite()
        && depth.is_finite()
        && min_depth <= depth
        && depth <= max_depth
}

fn reserved_texture_payload(width: u32, height: u32, levels: u16, format: u32) -> Option<u64> {
    if !(1..=16384).contains(&width) || !(1..=16384).contains(&height)
        || levels == 0 || u32::from(levels) > width.max(height).ilog2() + 1
    {
        return None;
    }
    let mut bytes = 0u64;
    for level in 0..levels {
        let (w, h) = TextureFormat::level_extent(width, height, u32::from(level));
        let blocks = u64::from(w.div_ceil(4)) * u64::from(h.div_ceil(4));
        bytes += match format {
            71 | 72 | 80 | 81 => blocks * 8,
            74 | 75 | 77 | 78 | 83 | 84 | 95 | 96 | 98 | 99 => blocks * 16,
            // Metadata only: preserve the original DXGI code, including
            // BGRA/BGRX channel order and sRGB transfer characteristics.
            6..=8 => u64::from(w) * u64::from(h) * 12,
            67 | 87..=89 | 91 | 93 => u64::from(w) * u64::from(h) * 4,
            85 | 86 | 115 => u64::from(w) * u64::from(h) * 2,
            21 | 22 => return None,
            _ => TextureFormat::from_dxgi(format)?.level_size(w, h) as u64,
        };
    }
    Some(bytes)
}

#[test]
fn block_texture_payload_rounds_each_mip_and_rejects_typeless() {
    assert_eq!(reserved_texture_payload(256, 256, 1, 98), Some(65536));
    assert_eq!(reserved_texture_payload(5, 3, 3, 71), Some(32));
    assert_eq!(reserved_texture_payload(5, 3, 4, 71), None);
    assert_eq!(reserved_texture_payload(256, 256, 1, 97), None);
    assert_eq!(reserved_texture_payload(0, 1, 1, 98), None);
    assert_eq!(reserved_texture_payload(64, 256, 1, 29), Some(65536));
    assert_eq!(reserved_texture_payload(64, 256, 2, 29), Some(81920));
    assert_eq!(reserved_texture_payload(64, 256, 1, 21), None);
    assert_eq!(reserved_texture_payload(256, 16, 1, 87), Some(16384));
    assert_eq!(reserved_texture_payload(256, 16, 1, 91), Some(16384));
    assert_eq!(reserved_texture_payload(256, 16, 1, 90), None);
    assert_eq!(reserved_texture_payload(5, 3, 1, 85), Some(30));
    assert_eq!(reserved_texture_payload(5, 3, 1, 6), Some(180));
}

// Volume depth shrinks with each mip, unlike the layer count of a 2D array.
fn reserved_volume_payload(width: u32, height: u32, depth: u16, levels: u16, format: u32) -> Option<u64> {
    if matches!(format, 70..=84 | 94..=99) {
        return None;
    }
    volume_mip_bytes(width, height, depth, levels, format)
}

fn compressed_volume_payload(width: u32, height: u32, depth: u16, levels: u16, format: u32) -> Option<u64> {
    if !matches!(format, 70..=84 | 94..=99) || width % 4 != 0 || height % 4 != 0 {
        return None;
    }
    volume_mip_bytes(width, height, depth, levels, format)
}

// BC blocks span 4x4 texels in one slice. Keep depth in slices, including
// the mip tail where each slice occupies at least one complete block.
fn volume_mip_bytes(width: u32, height: u32, depth: u16, levels: u16, format: u32) -> Option<u64> {
    let depth = u32::from(depth);
    if ![width, height, depth].iter().all(|n| (1..=2048).contains(n))
        || levels == 0 || u32::from(levels) > width.max(height).max(depth).ilog2() + 1
    {
        return None;
    }
    let mut bytes = 0u64;
    for level in 0..levels {
        let w = (width >> level).max(1);
        let h = (height >> level).max(1);
        let d = u64::from((depth >> level).max(1));
        bytes += reserved_texture_payload(w, h, 1, format)? * d;
    }
    Some(bytes)
}

#[test]
fn compressed_volume_large_chains_and_non_cubic_extents() {
    for (side, levels, bytes) in [
        (256, 9, 19_174_000u64),
        (512, 10, 153_391_728),
        (1024, 11, 1_227_133_552),
        (2048, 12, 9_817_068_144),
    ] {
        for format in [74, 75, 77, 78, 83, 84, 95, 96, 98, 99] {
            assert_eq!(compressed_volume_payload(side, side, side as u16, levels, format), Some(bytes));
        }
        for format in [71, 72, 80, 81] {
            assert_eq!(compressed_volume_payload(side, side, side as u16, levels, format), Some(bytes / 2));
        }
    }
    assert_eq!(compressed_volume_payload(256, 64, 16, 1, 83), Some(262_144));
    assert_eq!(compressed_volume_payload(4096, 64, 16, 1, 83), None);
}

#[test]
fn compressed_volume_mip_bytes_keep_depth_in_slices() {
    assert_eq!(compressed_volume_payload(128, 128, 128, 8, 83), Some(2_396_784));
    assert_eq!(compressed_volume_payload(127, 128, 128, 8, 83), None);
    assert_eq!(volume_mip_bytes(4, 4, 4, 3, 71), Some(56));
    assert_eq!(volume_mip_bytes(128, 128, 128, 9, 83), None);
    assert_eq!(volume_mip_bytes(128, 128, 128, 8, 82), None);
}

#[test]
fn reserved_volume_payload_reduces_depth_and_bounds_levels() {
    assert_eq!(reserved_volume_payload(17, 17, 17, 1, 10), Some(39304));
    assert_eq!(reserved_volume_payload(4, 2, 8, 4, 28), Some(300));
    assert_eq!(reserved_volume_payload(4, 2, 8, 5, 28), None);
    assert_eq!(reserved_volume_payload(4, 2, 8, 1, 98), None);
    assert_eq!(reserved_volume_payload(4, 2, 0, 1, 28), None);
}

fn reserved_texture_slices(
    dimension: u32, layers: u16, width: u32, height: u32, first: u32, count: u32,
) -> Option<u32> {
    if !(1..=2048).contains(&layers) || count == 0 {
        return None;
    }
    let slices = match dimension {
        4 if layers == 1 && first == 0 && count == 1 => 1,
        5 => count,
        9 if width == height && first == 0 && count == 1 => 6,
        10 if width == height && first % 6 == 0 => count.checked_mul(6)?,
        _ => return None,
    };
    (first.checked_add(slices)? <= u32::from(layers)).then_some(slices)
}

#[test]
fn reserved_texture_array_bounds_and_cube_units() {
    assert_eq!(reserved_texture_slices(5, 53, 32, 32, 0, 53), Some(53));
    assert_eq!(reserved_texture_payload(32, 32, 4, 98), Some(1360));
    assert_eq!(reserved_texture_slices(5, 53, 32, 32, 1, 53), None);
    assert_eq!(reserved_texture_slices(5, 53, 32, 32, 0, 0), None);
    assert_eq!(reserved_texture_slices(10, 18, 32, 32, 6, 2), Some(12));
    assert_eq!(reserved_texture_slices(10, 12, 32, 32, 6, 2), None);
    assert_eq!(reserved_texture_slices(10, 12, 32, 32, 0, u32::MAX), None);
    assert_eq!(reserved_texture_slices(9, 6, 32, 16, 0, 1), None);
}

impl GraphicsContext {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_reserved_texture(
        &mut self, device: GraphicsHandle, memory: &GuestMemory, address: u64,
        format: u32, width: u32, height: u32, levels: u16, first: u32, count: u32,
        dimension: u32, layers: u16, first_slice: u32, view_count: u32,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        let (slice_count, bytes) = if dimension == 8 {
            if first_slice != 0 || view_count != 1 || first >= u32::from(levels) {
                return Err(GraphicsError::InvalidDescriptor);
            }
            let size = if matches!(format, 70..=84 | 94..=99) {
                compressed_volume_payload(width, height, layers, levels, format)
            } else {
                reserved_volume_payload(width, height, layers, levels, format)
            }.ok_or(GraphicsError::InvalidDescriptor)?;
            ((u32::from(layers) >> first).max(1), size)
        } else {
            let slices = reserved_texture_slices(dimension, layers, width, height, first_slice, view_count)
                .ok_or(GraphicsError::InvalidDescriptor)?;
            let size = reserved_texture_payload(width, height, levels, format)
                .and_then(|size| size.checked_mul(u64::from(layers)))
                .ok_or(GraphicsError::InvalidDescriptor)?;
            (slices, size)
        };
        if !self.devices.contains_key(&device) || address == 0 || address % 4096 != 0
            || count == 0 || first.checked_add(count).is_none_or(|end| end > u32::from(levels))
            || !memory.uncommitted_gpu_span(address, bytes)
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        self.write_descriptor(dest, DescriptorHeapType::CbvSrvUav,
            Descriptor::ReservedTexture { address, format, width, height, levels, first, count,
                dimension, layers, first_slice, slice_count },
            Some(device))
    }
}

impl GraphicsContext {
    /// Record resource barrier in command list.
    pub fn cmd_resource_barrier(
        &mut self,
        list: GraphicsHandle,
        resource: GraphicsHandle,
        before: ResourceStates,
        after: ResourceStates,
    ) -> Result<(), GraphicsError> {
        let cmd_list = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !cmd_list.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        if let Some(r) = self.phoenix_v16_msaa.get(&resource) {
            if r.device != cmd_list.device
                || before == after
                || (!matches!(after.0, 0 | 4 | 0x10 | 0x20 | 0x40 | 0x80 | 0xc0)
                    && !(after.0 == 0x2000
                        && !r.desc.depth
                        && r.desc.samples > 1
                        && std::env::var_os("XENORA_PHOENIX_V36_8_RESOLVE")
                            .is_some_and(|v| v == "1")))
                || (r.desc.depth && after.0 == 4)
                || (!r.desc.depth && matches!(after.0, 0x10 | 0x20))
            {
                return Err(GraphicsError::InvalidDescriptor);
            }
            // Coalesce a consecutive exact duplicate (all fields); see generic path.
            if matches!(cmd_list.commands.last(),Some(GraphicsCommand::ResourceBarrier{resource:named,before:last_before,after:last_after}) if *named==resource&&*last_before==before&&*last_after==after)
            {
                return Ok(());
            }
            cmd_list.commands.push(GraphicsCommand::ResourceBarrier {
                resource,
                before,
                after,
            });
            return Ok(());
        }
        let res = self
            .resources
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if res.device != cmd_list.device {
            return Err(GraphicsError::Unsupported(
                "barrier resource belongs to another device",
            ));
        }
        // Coalesce a consecutive exact duplicate at record time. Equality is
        // field-wise over the whole record (resource, before, after; this
        // representation has no flags/subresources), after the validation
        // above. Only the last command is compared: with no intervening
        // command there is nothing that could observe the second copy
        // separately from the first in Xenora's bookkeeping model, where
        // execution applies this transition in command order.
        if matches!(
            cmd_list.commands.last(),
            Some(GraphicsCommand::ResourceBarrier {
                resource: named,
                before: last_before,
                after: last_after,
            }) if *named == resource && *last_before == before && *last_after == after
        ) {
            return Ok(());
        }
        cmd_list.commands.push(GraphicsCommand::ResourceBarrier {
            resource,
            before,
            after,
        });
        Ok(())
    }

    /// Record a UAV barrier in a command list.
    pub fn cmd_uav_barrier(
        &mut self,
        list: GraphicsHandle,
        resource: Option<GraphicsHandle>,
    ) -> Result<(), GraphicsError> {
        let cmd_list = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !cmd_list.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        if let Some(handle) = resource {
            let res = self
                .resources
                .get(&handle)
                .ok_or(GraphicsError::InvalidResourceHandle)?;
            if res.device != cmd_list.device {
                return Err(GraphicsError::Unsupported(
                    "barrier resource belongs to another device",
                ));
            }
        }
        // Coalesce a consecutive exact duplicate at record time, comparing
        // the whole `Option<GraphicsHandle>` (global `None` only equals
        // `None`). No global-to-scoped subsumption: a scoped barrier after
        // a global one (and vice versa) is a distinct record and is kept.
        if matches!(
            cmd_list.commands.last(),
            Some(GraphicsCommand::UavBarrier {
                resource: last_resource,
            }) if *last_resource == resource
        ) {
            return Ok(());
        }
        cmd_list
            .commands
            .push(GraphicsCommand::UavBarrier { resource });
        Ok(())
    }

    /// Record set render targets.
    pub fn cmd_set_render_targets(
        &mut self,
        list: GraphicsHandle,
        color_target: Option<GraphicsHandle>,
        clear_color: [u8; 4],
    ) -> Result<(), GraphicsError> {
        if color_target.is_some_and(|target| self.swizzle_modes.contains_key(&target)) {
            return Err(GraphicsError::Unsupported("tiled render target"));
        }
        let cmd_list = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !cmd_list.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        if let Some(target) = color_target {
            let res = self
                .resources
                .get(&target)
                .ok_or(GraphicsError::InvalidResourceHandle)?;
            if res.device != cmd_list.device {
                return Err(GraphicsError::Unsupported(
                    "render target belongs to another device",
                ));
            }
        }
        cmd_list.commands.push(GraphicsCommand::SetRenderTargets {
            additional: [None; 7],
            color_target,
            clear_color,
        });
        Ok(())
    }

    /// Record an explicit clear of a render target.
    ///
    /// The clear runs in command order when the list executes: it fills
    /// every texel of `target` with `color` at the point the command is
    /// reached. The scissor rectangle and the viewport do not limit it, and
    /// the draws recorded after it compose over the cleared texels. A clear
    /// of the target that is currently bound also replaces the frame the
    /// execution reports, so a list that only clears still shows the
    /// cleared colour.
    ///
    /// The target must be a nonempty, single-subresource `R8G8B8A8_UNORM`
    /// 2D texture on the list's device. Unsupported targets record nothing.
    /// Execution requires `RENDER_TARGET` state, including any preceding
    /// barriers. Rectangles, depth and stencil clears and float colours are
    /// outside this bounded command.
    pub fn cmd_clear_render_target(
        &mut self,
        list: GraphicsHandle,
        target: GraphicsHandle,
        color: [u8; 4],
    ) -> Result<(), GraphicsError> {
        if self.phoenix_v16_msaa.contains_key(&target) {
            return self.phoenix_v18_record_clear(list, target, PhoenixV18Clear::Color(color));
        }
        if self.swizzle_modes.contains_key(&target) {
            return Err(GraphicsError::Unsupported("tiled render target clear"));
        }
        let cmd_list = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !cmd_list.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        let resource = self
            .resources
            .get(&target)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if resource.device != cmd_list.device {
            return Err(GraphicsError::Unsupported(
                "clear target belongs to another device",
            ));
        }
        let desc = &resource.desc;
        let packed_len = usize::try_from(desc.width)
            .ok()
            .and_then(|width| width.checked_mul(desc.height as usize))
            .and_then(|pixels| pixels.checked_mul(4));
        if desc.dimension != ResourceDimension::Texture2D
            || resource.texture_format != Some(TextureFormat::Rgba8Unorm)
            || desc.width == 0
            || desc.height == 0
            || desc.depth_or_array_size != 1
            || desc.mip_levels != 1
            || packed_len != Some(resource.shadow_len as usize)
        {
            return Err(GraphicsError::Unsupported(
                "clear requires a nonempty single-subresource R8G8B8A8_UNORM 2D texture",
            ));
        }
        cmd_list
            .commands
            .push(GraphicsCommand::ClearRenderTarget { target, color });
        Ok(())
    }

    /// Record set viewport.
    pub fn cmd_set_viewport(
        &mut self,
        list: GraphicsHandle,
        width: usize,
        height: usize,
    ) -> Result<(), GraphicsError> {
        let cmd_list = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !cmd_list.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        if width == 0 || height == 0 || width > 4096 || height > 4096 {
            return Err(GraphicsError::InvalidViewport);
        }
        cmd_list
            .commands
            .push(GraphicsCommand::SetViewport { width, height });
        Ok(())
    }

    /// Record a scissor rectangle.
    ///
    /// The rectangle limits every later draw in the list to the pixels it
    /// covers. `left` and `top` are inclusive, `right` and `bottom` are
    /// exclusive, as in D3D12. A rectangle with `right < left` or
    /// `bottom < top` is refused and nothing is recorded.
    pub fn cmd_set_scissor_rect(
        &mut self,
        list: GraphicsHandle,
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    ) -> Result<(), GraphicsError> {
        let cmd_list = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !cmd_list.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        if right < left || bottom < top {
            return Err(GraphicsError::InvalidScissorRect);
        }
        cmd_list.commands.push(GraphicsCommand::SetScissorRect {
            left,
            top,
            right,
            bottom,
        });
        Ok(())
    }

    /// Record depth bounds (`OMSetDepthBounds`): only fragments whose
    /// incoming depth lies in `[min_depth, max_depth]` may pass the depth
    /// stage for later draws in this list. This is per-list dynamic state,
    /// recorded in command order like the viewport and scissor rectangle:
    /// execution carries it in `PhoenixV36ExecState::depth_bounds` and
    /// into every later `PhoenixV36GraphicsDraw`. The bounds are recorded
    /// verbatim (no clamping to `[0.0, 1.0]` here); a future consumer
    /// whose API requires that range (Metal's encoder depth-bounds test
    /// does) must clamp or reject at application time.
    ///
    /// Non-finite bounds, or `min_depth > max_depth`, are refused and
    /// nothing is recorded. A consecutive exact duplicate is coalesced at
    /// record time, comparing the whole recorded pair. No renderer applies
    /// this state yet (Metal has no pipeline-descriptor depth-bounds
    /// test): see [`depth_bounds_allows_fragment`] for the discard-based
    /// approximation and the counted diagnostic in the DXIL handler.
    pub fn cmd_set_depth_bounds(
        &mut self,
        list: GraphicsHandle,
        min_depth: f32,
        max_depth: f32,
    ) -> Result<(), GraphicsError> {
        let cmd_list = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !cmd_list.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        if !min_depth.is_finite() || !max_depth.is_finite() || min_depth > max_depth {
            return Err(GraphicsError::InvalidDescriptor);
        }
        // Coalesce a consecutive exact duplicate, as for barriers above:
        // only the last command is compared.
        if matches!(
            cmd_list.commands.last(),
            Some(GraphicsCommand::PhoenixV374DepthBounds {
                min: last_min,
                max: last_max,
            }) if *last_min == min_depth && *last_max == max_depth
        ) {
            return Ok(());
        }
        cmd_list
            .commands
            .push(GraphicsCommand::PhoenixV374DepthBounds {
                min: min_depth,
                max: max_depth,
            });
        Ok(())
    }

    /// Record a vertex-buffer binding backed by a buffer resource.
    pub fn cmd_set_vertex_buffer(
        &mut self,
        list: GraphicsHandle,
        resource: GraphicsHandle,
        offset: usize,
        stride: usize,
    ) -> Result<(), GraphicsError> {
        let cmd_list = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !cmd_list.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        let res = self
            .resources
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if res.device != cmd_list.device {
            return Err(GraphicsError::Unsupported(
                "vertex buffer belongs to another device",
            ));
        }
        if res.desc.dimension != ResourceDimension::Buffer {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let end = offset
            .checked_add(stride)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if end > res.shadow_len as usize && res.guest_backing_addr.is_none() {
            return Err(GraphicsError::InvalidDescriptor);
        }
        cmd_list.commands.push(GraphicsCommand::SetVertexBuffer {
            resource,
            offset,
            stride,
        });
        Ok(())
    }

    /// Record a copy of bytes between two buffers. The copy runs in command
    /// order, so the draws around it observe the copied bytes. Both buffers
    /// must be buffers, they must differ, the destination must not be backed
    /// by guest memory, and the range must lie inside both buffers.
    pub fn cmd_copy_buffer_region(
        &mut self,
        list: GraphicsHandle,
        dst: GraphicsHandle,
        dst_offset: u64,
        src: GraphicsHandle,
        src_offset: u64,
        num_bytes: u64,
    ) -> Result<(), GraphicsError> {
        self.phoenix_v27_record_buffer_copy(
            list, dst, dst_offset, src, src_offset, num_bytes, false,
        )
    }
    pub(crate) fn phoenix_v27_cmd_copy_buffer_region(
        &mut self,
        list: GraphicsHandle,
        dst: GraphicsHandle,
        dst_offset: u64,
        src: GraphicsHandle,
        src_offset: u64,
        num_bytes: u64,
    ) -> Result<(), GraphicsError> {
        self.phoenix_v27_record_buffer_copy(list, dst, dst_offset, src, src_offset, num_bytes, true)
    }
    fn phoenix_v27_record_buffer_copy(
        &mut self,
        list: GraphicsHandle,
        dst: GraphicsHandle,
        dst_offset: u64,
        src: GraphicsHandle,
        src_offset: u64,
        num_bytes: u64,
        live: bool,
    ) -> Result<(), GraphicsError> {
        // PHOENIX-DMA-COPY-TRACE: buffer-region copies record and execute
        // without any log line, so a DMA transport into a descriptor-heap
        // guest span (e.g. resource 600 at the rotating CBV cursor offset)
        // cannot be excluded from a run log alone. Log every recorded copy
        // under the same gate as the descriptor-copy traces.
        if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
            static DMA_COPY_TRACE: std::sync::atomic::AtomicUsize =
                std::sync::atomic::AtomicUsize::new(0);
            if DMA_COPY_TRACE.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 256 {
                eprintln!(
                    "[PHOENIX-DMACOPY] list={} dst={} dst_offset={} src={} src_offset={} bytes={} live={}",
                    list.id, dst.id, dst_offset, src.id, src_offset, num_bytes, live
                );
            }
        }
        let cmd_list = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !cmd_list.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        let dst_res = self
            .resources
            .get(&dst)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        let src_res = self
            .resources
            .get(&src)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if dst_res.device != cmd_list.device || src_res.device != cmd_list.device {
            return Err(GraphicsError::Unsupported(
                "copy buffers belong to another device",
            ));
        }
        if dst_res.desc.dimension != ResourceDimension::Buffer
            || src_res.desc.dimension != ResourceDimension::Buffer
        {
            return Err(GraphicsError::Unsupported(
                "copy between non-buffer resources",
            ));
        }
        if dst == src {
            return Err(GraphicsError::Unsupported("copy within one buffer"));
        }
        if dst_res.guest_backing_addr.is_some() && !live {
            return Err(GraphicsError::Unsupported(
                "copy into a guest-backed buffer",
            ));
        }
        let in_range = |offset: u64, len: usize| {
            offset
                .checked_add(num_bytes)
                .is_some_and(|end| end <= len as u64)
        };
        if !in_range(dst_offset, dst_res.shadow_len as usize)
            || !in_range(src_offset, src_res.shadow_len as usize)
        {
            return Err(GraphicsError::CopyOutOfRange);
        }
        cmd_list.commands.push(GraphicsCommand::CopyBufferRegion {
            dst,
            dst_offset,
            src,
            src_offset,
            num_bytes,
        });
        Ok(())
    }

    /// Record a copy of a whole resource into another resource. The copy runs
    /// in command order, so the draws around it observe the copied contents.
    /// Both resources must match in type, size and format, belong to the
    /// list's device, and be distinct nonempty buffers or single-subresource
    /// RGBA8 textures. The destination must not be backed by guest memory.
    /// Execution checks the copy-source and copy-destination states after
    /// preceding barriers.
    pub fn cmd_copy_resource(
        &mut self,
        list: GraphicsHandle,
        dst: GraphicsHandle,
        src: GraphicsHandle,
    ) -> Result<(), GraphicsError> {
        self.phoenix_v27_record_resource_copy(list, dst, src, false)
    }
    pub(crate) fn phoenix_v27_cmd_copy_resource(
        &mut self,
        list: GraphicsHandle,
        dst: GraphicsHandle,
        src: GraphicsHandle,
    ) -> Result<(), GraphicsError> {
        self.phoenix_v27_record_resource_copy(list, dst, src, true)
    }
    fn phoenix_v27_record_resource_copy(
        &mut self,
        list: GraphicsHandle,
        dst: GraphicsHandle,
        src: GraphicsHandle,
        live: bool,
    ) -> Result<(), GraphicsError> {
        if self.swizzle_modes.contains_key(&dst) || self.swizzle_modes.contains_key(&src) {
            return Err(GraphicsError::Unsupported("tiled full-resource copy"));
        }
        let cmd_list = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !cmd_list.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        let dst_res = self
            .resources
            .get(&dst)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        let src_res = self
            .resources
            .get(&src)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if dst_res.device != cmd_list.device || src_res.device != cmd_list.device {
            return Err(GraphicsError::Unsupported(
                "copy resources belong to another device",
            ));
        }
        if dst_res.desc.dimension != src_res.desc.dimension
            || dst_res.desc.width != src_res.desc.width
            || dst_res.desc.height != src_res.desc.height
            || dst_res.desc.depth_or_array_size != src_res.desc.depth_or_array_size
            || dst_res.desc.mip_levels != src_res.desc.mip_levels
            || dst_res.texture_format != src_res.texture_format
            || dst_res.shadow_len != src_res.shadow_len
        {
            return Err(GraphicsError::CopyResourceMismatch);
        }
        if dst == src {
            return Err(GraphicsError::Unsupported("copy within one resource"));
        }
        let valid_shape = |resource: &GraphicsResource| {
            let desc = &resource.desc;
            let width = usize::try_from(desc.width).ok();
            let size = match desc.dimension {
                ResourceDimension::Buffer
                    if desc.height == 1 && resource.texture_format.is_none() =>
                {
                    width
                }
                ResourceDimension::Texture2D
                    if resource.texture_format == Some(TextureFormat::Rgba8Unorm) =>
                {
                    width
                        .and_then(|width| width.checked_mul(desc.height as usize))
                        .and_then(|pixels| pixels.checked_mul(4))
                }
                _ => None,
            };
            desc.width != 0
                && desc.height != 0
                && desc.depth_or_array_size == 1
                && desc.mip_levels == 1
                && size == Some(resource.shadow_len as usize)
        };
        if !valid_shape(dst_res) || !valid_shape(src_res) {
            return Err(GraphicsError::Unsupported(
                "copy requires nonempty buffers or single-subresource R8G8B8A8_UNORM 2D textures",
            ));
        }
        if dst_res.guest_backing_addr.is_some()
            && (!live || dst_res.desc.dimension != ResourceDimension::Buffer)
        {
            return Err(GraphicsError::Unsupported(
                "copy into a guest-backed resource",
            ));
        }
        cmd_list
            .commands
            .push(GraphicsCommand::CopyResource { dst, src });
        Ok(())
    }

    /// Record a flat draw: a triangle list of `vertex_count_per_instance`
    /// vertices per instance, starting at `start_vertex_location`.
    /// Each vertex is a `float4` position read from the bound vertex buffer
    /// view at the view's stride, and every complete triangle of the list is
    /// drawn in order; a trailing partial triangle is discarded. A draw with
    /// fewer than three vertices or with no instance draws nothing. The flat
    /// path has no per-instance data, so every instance draws the same
    /// triangles and any instance count above zero gives the image of one.
    pub fn cmd_draw_instanced(
        &mut self,
        list: GraphicsHandle,
        vertex_count_per_instance: u32,
        instance_count: u32,
        start_vertex_location: u32,
        start_instance_location: u32,
    ) -> Result<(), GraphicsError> {
        let cmd_list = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !cmd_list.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        cmd_list.commands.push(GraphicsCommand::DrawInstanced {
            vertex_count_per_instance,
            instance_count,
            start_vertex_location,
            start_instance_location,
        });
        Ok(())
    }

    // === PHOENIX-COMPUTE-SPLIT REGION (recording method) ===
    // Superseded: the fail-closed `cmd_dispatch(list, x, y, z)` stub that
    // stood here was replaced by the real recording `cmd_dispatch` after
    // `cmd_draw_indexed_instanced` below, once `GraphicsCommand::Dispatch`
    // landed in `handles.rs` (as the stub's own doc anticipated). It
    // records the guest counts verbatim; [`split_compute_dispatch`] above
    // remains the split arithmetic for the future executor.
    // === END PHOENIX-COMPUTE-SPLIT REGION (recording method) ===

    /// Record an index-buffer binding backed by a buffer resource.
    /// `format` is a DXGI format code; only
    /// `R16_UINT` (57) and `R32_UINT` (42) are index formats.
    pub fn cmd_set_index_buffer(
        &mut self,
        list: GraphicsHandle,
        resource: GraphicsHandle,
        offset: usize,
        format: u32,
    ) -> Result<(), GraphicsError> {
        let cmd_list = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !cmd_list.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        let format =
            IndexFormat::from_dxgi(format).ok_or(GraphicsError::InvalidIndexFormat(format))?;
        let res = self
            .resources
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if res.device != cmd_list.device {
            return Err(GraphicsError::Unsupported(
                "index buffer belongs to another device",
            ));
        }
        if res.desc.dimension != ResourceDimension::Buffer
            || !offset.is_multiple_of(format.size())
            || offset > res.shadow_len as usize
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        cmd_list.commands.push(GraphicsCommand::SetIndexBuffer {
            resource,
            offset,
            format,
        });
        Ok(())
    }

    /// Record clearing the index-buffer binding (null index view). A later
    /// indexed draw without a rebind fails closed at execution.
    pub fn cmd_clear_index_buffer(&mut self, list: GraphicsHandle) -> Result<(), GraphicsError> {
        let cmd_list = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !cmd_list.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        cmd_list.commands.push(GraphicsCommand::ClearIndexBuffer);
        Ok(())
    }

    /// Record draw indexed instanced. Each draw renders a triangle list once:
    /// every complete group of three indices from the start index is one
    /// triangle, drawn in order, and a trailing partial triangle is
    /// discarded. Every triangle is fetched and checked before any is drawn.
    /// At execution the instance count must be 0 or 1 and the start instance
    /// 0, or the draw is rejected; fewer than three indices or no instance
    /// draws nothing. Index values are ordinary triangle-list indices
    /// (no primitive restart), range checked after adding the base vertex.
    /// With a textured root signature, both position and texture coordinates
    /// come from each resolved vertex.
    pub fn cmd_draw_indexed_instanced(
        &mut self,
        list: GraphicsHandle,
        index_count_per_instance: u32,
        instance_count: u32,
        start_index_location: u32,
        base_vertex_location: i32,
        start_instance_location: u32,
    ) -> Result<(), GraphicsError> {
        let cmd_list = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !cmd_list.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        cmd_list
            .commands
            .push(GraphicsCommand::DrawIndexedInstanced {
                index_count_per_instance,
                instance_count,
                start_index_location,
                base_vertex_location,
                start_instance_location,
            });
        Ok(())
    }

    /// Record a compute dispatch: `pipeline`'s compute program over
    /// `group_count_x` × `group_count_y` × `group_count_z` thread groups.
    ///
    /// The pipeline must exist and belong to the list's device; nothing is
    /// recorded otherwise. Whether the named pipeline is a compute pipeline
    /// is not decidable at record time today (`Rdna2PipelineEntry` carries
    /// no stage or kind), so this admits the handle and leaves stage
    /// classification to execution. Group counts are recorded verbatim
    /// (unsplit, however large), including zero, mirroring
    /// `cmd_draw_instanced`'s unchecked counts; there is no list-type
    /// restriction, also mirroring the draws. Splitting an over-cap
    /// dispatch into parts with a group base is the executor's step;
    /// [`split_compute_dispatch`] preserves that arithmetic.
    ///
    /// Recorded for now, counted-dropped at execution: no compute
    /// executor exists yet (a service-layer compute PSO is deferred
    /// and never becomes a compiled pipeline entry), so the execution
    /// arm in `submit_sync.rs` logs one `[compute-dispatch-dropped]`
    /// diagnostic per dispatch and increments the process-wide
    /// dropped-dispatch/group counters
    /// (`GraphicsContext::dropped_compute_dispatch_count`) instead of
    /// running the work — never a silent drop, and the rest of the
    /// list still executes. Root state is not captured: like
    /// `DrawInstanced`, the preceding `Set*` commands' bound state is
    /// read at execution.
    pub fn cmd_dispatch(
        &mut self,
        list: GraphicsHandle,
        pipeline: GraphicsHandle,
        group_count_x: u32,
        group_count_y: u32,
        group_count_z: u32,
    ) -> Result<(), GraphicsError> {
        let entry = self
            .rdna2_pipelines
            .get(&pipeline)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let pipeline_device = entry.device;
        let cl = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if pipeline_device != cl.device {
            return Err(GraphicsError::Unsupported(
                "pipeline belongs to another device",
            ));
        }
        if !cl.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        cl.commands.push(GraphicsCommand::Dispatch {
            pipeline,
            group_count_x,
            group_count_y,
            group_count_z,
        });
        Ok(())
    }

    /// Record a guest `Dispatch` (COM `ID3D12CommandList::Dispatch`:
    /// thread-group counts only, no pipeline argument) against the
    /// pipeline currently bound on `list`.
    ///
    /// The bound pipeline is the last pipeline bind recorded on the
    /// list, mirroring how the bound state reads at execution: a
    /// recorded `SetRdna2Pipeline` supplies the pipeline;
    /// `SetProvisionedDxilPipeline` is a bind too, but it names no
    /// `Rdna2PipelineEntry`, so a dispatch after only that bind is
    /// unbound here. Outcomes:
    ///
    /// * bound: delegates to [`Self::cmd_dispatch`] (same device and
    ///   recording validation, counts recorded verbatim, unsplit) and
    ///   returns [`BoundDispatchOutcome::Recorded`];
    /// * unbound: records nothing and returns
    ///   [`BoundDispatchOutcome::Unbound`]. A dispatch asking for work
    ///   (no zero dimension) is counted and logged at record time via
    ///   [`Self::note_record_time_unbound_dispatch`] — never a silent
    ///   drop, and never an error: the guest call succeeds and the
    ///   rest of the list still records and submits. A zero-group
    ///   dispatch asks for no work and is not counted, mirroring the
    ///   execution arm in `submit_sync.rs`;
    /// * unknown list or a list that is not recording: the same
    ///   `GraphicsError` [`Self::cmd_dispatch`] returns.
    pub fn cmd_dispatch_with_bound_pipeline(
        &mut self,
        list: GraphicsHandle,
        group_count_x: u32,
        group_count_y: u32,
        group_count_z: u32,
    ) -> Result<BoundDispatchOutcome, GraphicsError> {
        let bound = {
            let cl = self
                .command_lists
                .get(&list)
                .ok_or(GraphicsError::InvalidCommandListHandle)?;
            if !cl.is_recording {
                return Err(GraphicsError::CommandListNotRecording);
            }
            Self::bound_pipeline_bind(&cl.commands)
        };
        let Some(pipeline) = bound.flatten() else {
            if group_count_x != 0 && group_count_y != 0 && group_count_z != 0 {
                Self::note_record_time_unbound_dispatch(
                    list,
                    [group_count_x, group_count_y, group_count_z],
                );
            }
            return Ok(BoundDispatchOutcome::Unbound);
        };
        self.cmd_dispatch(list, pipeline, group_count_x, group_count_y, group_count_z)?;
        Ok(BoundDispatchOutcome::Recorded)
    }

    /// Last pipeline bind recorded on `commands`, as an outer `Some`
    /// when any pipeline bind exists: `Some(Some(pipeline))` for an
    /// Rdna2 bind, `Some(None)` when a provisioned-DXIL bind was
    /// latest (it names no `Rdna2PipelineEntry`). Shared by the bound
    /// dispatch and bound indirect snapshots so both read the same
    /// bound state the executor replays.
    fn bound_pipeline_bind(commands: &[GraphicsCommand]) -> Option<Option<GraphicsHandle>> {
        commands.iter().rev().find_map(|command| match command {
            GraphicsCommand::SetRdna2Pipeline { pipeline } => Some(Some(*pipeline)),
            GraphicsCommand::SetProvisionedDxilPipeline { .. } => Some(None),
            _ => None,
        })
    }

    /// Minimum stride (record bytes) for an admitted single-argument
    /// indirect signature kind, mirroring `clxxix_command_bytes` in
    /// `services/d3d12_device/query_signature.rs` (the only in-tree
    /// layout evidence): 0 draw 16, 1 indexed draw 20, 2 dispatch 12,
    /// 105 console dispatch 12, 10 dispatch mesh 12.
    fn indirect_record_bytes(kind: u32) -> Option<u32> {
        match kind {
            0 => Some(16),
            1 => Some(20),
            2 | 10 | 105 => Some(12),
            _ => None,
        }
    }

    /// Record a guest `ExecuteIndirect` verbatim (COM slots 59/61:
    /// `this, signature, max_count, arg_buffer, arg_offset,
    /// count_buffer, count_offset`). No argument or count bytes are
    /// read here: they may be written by earlier GPU work, so a
    /// CPU-time snapshot would be wrong. Execution reads them in list
    /// order (see `handles.rs` / `submit_sync.rs`).
    ///
    /// `signature` is the stored descriptor `[stride, kind, node]`;
    /// only the single-argument kinds admitted at creation
    /// (`indirect_record_bytes`) record. Multi-argument/root-signature
    /// signatures cannot reach here: creation refuses them, and their
    /// record layout is not provable in-tree, so none is invented.
    /// Buffer resources must exist, belong to the list's device and be
    /// buffers. The bound pipeline snapshot is the last recorded
    /// pipeline bind (`None` if none or a DXIL bind was latest); an
    /// unbound snapshot still records (the call is void like
    /// `Dispatch`) and execution counted-drops it loudly.
    #[allow(clippy::too_many_arguments)]
    pub fn cmd_execute_indirect(
        &mut self,
        list: GraphicsHandle,
        signature: [u32; 3],
        max_count: u32,
        arg_buffer: GraphicsHandle,
        arg_offset: u64,
        count_buffer: Option<(GraphicsHandle, u64)>,
        flags: u32,
    ) -> Result<(), GraphicsError> {
        let [stride, kind, _node] = signature;
        let cl = self
            .command_lists
            .get(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !cl.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        let device = cl.device;
        let bound_pipeline_snapshot = Self::bound_pipeline_bind(&cl.commands).flatten();
        let Some(record_bytes) = Self::indirect_record_bytes(kind) else {
            return Err(GraphicsError::Unsupported(
                "execute-indirect signature kind is not a single-argument admitted kind",
            ));
        };
        if stride < record_bytes || stride % 4 != 0 {
            return Err(GraphicsError::InvalidDescriptor);
        }
        for buffer in std::iter::once(arg_buffer).chain(count_buffer.map(|(b, _)| b)) {
            let res = self
                .resources
                .get(&buffer)
                .ok_or(GraphicsError::InvalidResourceHandle)?;
            if res.device != device {
                return Err(GraphicsError::Unsupported(
                    "indirect buffer belongs to another device",
                ));
            }
            if res.desc.dimension != ResourceDimension::Buffer {
                return Err(GraphicsError::InvalidDescriptor);
            }
        }
        let cl = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        cl.commands.push(GraphicsCommand::ExecuteIndirect {
            signature,
            max_count,
            arg_buffer,
            arg_offset,
            count_buffer,
            flags,
            bound_pipeline_snapshot,
        });
        Ok(())
    }

    /// Create a committed single-level 2D texture (`CreateCommittedResource`
    /// with a texture format). `format` is a DXGI code: `R8G8B8A8_UNORM` (28)
    /// or `BC1_UNORM` (71). BC1 sizes must be multiples of four.
    pub fn create_committed_texture2d(
        &mut self,
        device: GraphicsHandle,
        width: u32,
        height: u32,
        format: u32,
        initial_state: ResourceStates,
        guest_addr: Option<u64>,
    ) -> Result<GraphicsHandle, GraphicsError> {
        self.create_committed_texture2d_mips(
            device,
            width,
            height,
            1,
            format,
            initial_state,
            guest_addr,
        )
    }

    /// Create a committed 2D texture with `mip_levels` levels, at most
    /// [`MAX_TEXTURE_MIP_LEVELS`] and no more than the full chain. A guest
    /// backing holds every level tightly packed, level zero first. Every level
    /// of a BC1 texture must have dimensions that are multiples of four.
    #[allow(clippy::too_many_arguments)]
    pub fn create_committed_texture2d_mips(
        &mut self,
        device: GraphicsHandle,
        width: u32,
        height: u32,
        mip_levels: u32,
        format: u32,
        initial_state: ResourceStates,
        guest_addr: Option<u64>,
    ) -> Result<GraphicsHandle, GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        let format =
            TextureFormat::from_dxgi(format).ok_or(GraphicsError::Unsupported("texture format"))?;
        if !(1..=MAX_TEXTURE_DIMENSION).contains(&width)
            || !(1..=MAX_TEXTURE_DIMENSION).contains(&height)
        {
            return Err(GraphicsError::Unsupported("texture size"));
        }
        let full_chain = u32::BITS - width.max(height).leading_zeros();
        if mip_levels == 0 || mip_levels > MAX_TEXTURE_MIP_LEVELS.min(full_chain) {
            return Err(GraphicsError::Unsupported("mip levels"));
        }
        if matches!(
            format,
            TextureFormat::Bc1Unorm | TextureFormat::Bc3Unorm | TextureFormat::Bc7Unorm
        ) && (0..mip_levels).any(|level| {
            let (width, height) = TextureFormat::level_extent(width, height, level);
            !width.is_multiple_of(4) || !height.is_multiple_of(4)
        }) {
            return Err(GraphicsError::Unsupported(match format {
                TextureFormat::Bc1Unorm => "BC1 size not a multiple of four",
                TextureFormat::Bc3Unorm => "BC3 size not a multiple of four",
                TextureFormat::Bc7Unorm => "BC7 size not a multiple of four",
                _ => "BC size not a multiple of four",
            }));
        }
        let handle = self.allocate_handle();
        self.resources.insert(
            handle,
            GraphicsResource {
                handle,
                device,
                desc: ResourceDesc {
                    dimension: ResourceDimension::Texture2D,
                    width: u64::from(width),
                    height,
                    depth_or_array_size: 1,
                    mip_levels: mip_levels as u16,
                    format_rgba8: format == TextureFormat::Rgba8Unorm,
                },
                state: initial_state,
                guest_backing_addr: guest_addr,
                guest_borrowed: false,
                data: vec![0; format.level_offset(width, height, mip_levels)],
                shadow_len: format.level_offset(width, height, mip_levels) as u64,
                texture_format: Some(format),
                rendered_epoch: 0,
                guest_write_epoch: 0,
                phoenix_v36_4_clear_epoch: 0,
                presented_epoch: 0,
                presented_guest_epoch: 0,
                draw_count_since_present: 0,
                explicit_clear_since_present: false,
                last_submitted_ns: 0,
                last_gpu_completed_ns: 0,
                dxgi_format: match format {
                    TextureFormat::Rgba8Unorm => DXGI_FORMAT_R8G8B8A8_UNORM,
                    TextureFormat::R8Unorm => 61,
                    TextureFormat::A8Unorm => 65,
                    TextureFormat::R8Uint => 62,
                    TextureFormat::R32Uint => DXGI_FORMAT_R32_UINT,
                    TextureFormat::Bc1Unorm => DXGI_FORMAT_BC1_UNORM,
                    TextureFormat::Bc3Unorm => DXGI_FORMAT_BC3_UNORM,
                    TextureFormat::Bc7Unorm => DXGI_FORMAT_BC7_UNORM,
                    TextureFormat::Rgba16Float => 10,
                    TextureFormat::Rg16Float => 34,
                    TextureFormat::Rg16Unorm => 35,
                    TextureFormat::Rg32Float => 16,
                    TextureFormat::R32Float => 41,
                    TextureFormat::Rgba32Float => 2,
                    TextureFormat::Rgba32Uint => 3,
                    TextureFormat::Rgba32Sint => 4,
                    TextureFormat::Rgba16Unorm => 11,
                    TextureFormat::Rgba16Uint => 12,
                    TextureFormat::Rgba16Snorm => 13,
                    TextureFormat::Rgba16Sint => 14,
                    TextureFormat::Rg32Uint => 17,
                    TextureFormat::Rg32Sint => 18,
                    TextureFormat::Rgb10A2Unorm => 24,
                    TextureFormat::Rgb10A2Uint => 25,
                    TextureFormat::Rgba8UnormSrgb => 29,
                    TextureFormat::Rgba8Uint => 30,
                    TextureFormat::Rgba8Snorm => 31,
                    TextureFormat::Rgba8Sint => 32,
                    TextureFormat::Rg16Uint => 36,
                    TextureFormat::Rg16Snorm => 37,
                    TextureFormat::Rg16Sint => 38,
                    TextureFormat::R32Sint => 43,
                    TextureFormat::Rg8Unorm => 49,
                    TextureFormat::Rg8Uint => 50,
                    TextureFormat::Rg8Snorm => 51,
                    TextureFormat::Rg8Sint => 52,
                    TextureFormat::R16Float => 54,
                    TextureFormat::R16Unorm => 56,
                    TextureFormat::R16Uint => 57,
                    TextureFormat::R16Snorm => 58,
                    TextureFormat::R16Sint => 59,
                    TextureFormat::R8Snorm => 63,
                    TextureFormat::R8Sint => 64,
                    TextureFormat::R11G11B10Float => 26,
                    TextureFormat::R32FloatX8X24Typeless => 21,
                    TextureFormat::X32TypelessG8X24Uint => 22,
                },
            },
        );
        self.bump_range_table_version();
        Ok(handle)
    }

    /// Create a descriptor heap (`CreateDescriptorHeap`). `heap_type` is a
    /// `D3D12_DESCRIPTOR_HEAP_TYPE`; this public path creates shader-visible
    /// `CBV_SRV_UAV` and `SAMPLER` heaps up to [`MAX_DESCRIPTORS_PER_HEAP`].
    /// COM heaps have a separate capacity bound.
    pub fn create_descriptor_heap(
        &mut self,
        device: GraphicsHandle,
        heap_type: u32,
        num_descriptors: u32,
        shader_visible: bool,
    ) -> Result<GraphicsHandle, GraphicsError> {
        if !shader_visible {
            return Err(GraphicsError::Unsupported(
                "non-shader-visible descriptor heap",
            ));
        }
        if !(1..=MAX_DESCRIPTORS_PER_HEAP).contains(&num_descriptors) {
            return Err(GraphicsError::Unsupported("descriptor heap capacity"));
        }
        self.create_com_descriptor_heap(device, heap_type, num_descriptors, true)
    }

    pub(crate) fn create_com_descriptor_heap(
        &mut self,
        device: GraphicsHandle,
        heap_type: u32,
        num_descriptors: u32,
        shader_visible: bool,
    ) -> Result<GraphicsHandle, GraphicsError> {
        self.create_com_descriptor_heap_at(device, heap_type, num_descriptors, shader_visible, None)
    }

    pub(crate) fn create_com_descriptor_heap_at(
        &mut self,
        device: GraphicsHandle,
        heap_type: u32,
        num_descriptors: u32,
        shader_visible: bool,
        cpu_base: Option<u64>,
    ) -> Result<GraphicsHandle, GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        let heap_type = DescriptorHeapType::from_d3d12(heap_type)
            .ok_or(GraphicsError::Unsupported("descriptor heap type"))?;
        if !(1..=MAX_COM_DESCRIPTORS_PER_HEAP).contains(&num_descriptors) {
            return Err(GraphicsError::Unsupported("descriptor heap capacity"));
        }
        let span = u64::from(num_descriptors) * u64::from(DESCRIPTOR_HANDLE_INCREMENT);
        if let Some(base) = cpu_base {
            if base == 0
                || base & GPU_DESCRIPTOR_SPACE != 0
                || base % u64::from(DESCRIPTOR_HANDLE_INCREMENT) != 0
                || base.checked_add(span).is_none()
                || self.descriptor_heaps.values().any(|heap| {
                    let other_base = heap.effective_cpu_base();
                    let other_end = other_base
                        + heap.slots.len() as u64 * u64::from(DESCRIPTOR_HANDLE_INCREMENT);
                    base < other_end && other_base < base + span
                })
            {
                return Err(GraphicsError::InvalidDescriptor);
            }
        }
        let slots = DescriptorSlots::new(num_descriptors)?;
        let handle = self.allocate_handle();
        if handle.id >= 1 << 31 {
            return Err(GraphicsError::Unsupported(
                "descriptor heap ID space exhausted",
            ));
        }
        // Assign a contiguous range from the shared shader-visible pool
        // (capacity SHARED_DESCRIPTOR_POOL_SLOTS): a bump over the live
        // ranges, so ranges are disjoint and creation-ordered. The heap
        // keeps the pool only if it fits whole and — for heaps without an
        // explicit guest CPU base, whose CPU-synthetic handles would live
        // at the pooled byte base — that byte range does not collide with
        // an existing explicitly addressed guest range. Otherwise it
        // falls back to its own `id << 32` space (the previous behavior)
        // and the fallback is logged once, at creation.
        let candidate = self
            .descriptor_heaps
            .values()
            .filter_map(|heap| heap.range_base.map(|base| base + heap.slots.len() as u32))
            .max()
            // A CPU-only heap without an explicit address must not mint
            // a null CPU handle. Shader-visible ranges retain GPU slot zero.
            .unwrap_or(u32::from(!shader_visible && cpu_base.is_none()));
        let pooled_byte_base = u64::from(candidate) * u64::from(DESCRIPTOR_HANDLE_INCREMENT);
        let pooled_byte_end = pooled_byte_base + span;
        let collides_guest_cpu = cpu_base.is_none()
            && self.descriptor_heaps.values().any(|heap| {
                heap.cpu_base.is_some_and(|base| {
                    let end =
                        base + heap.slots.len() as u64 * u64::from(DESCRIPTOR_HANDLE_INCREMENT);
                    pooled_byte_base < end && base < pooled_byte_end
                })
            });
        let range_base = match candidate
            .checked_add(num_descriptors)
            .filter(|&end| end <= SHARED_DESCRIPTOR_POOL_SLOTS)
            .filter(|_| !collides_guest_cpu)
        {
            Some(_) => Some(candidate),
            None => {
                // The fallback own space must still not collide with an
                // explicitly addressed guest range (the previous
                // creation-time rejection); a guest range parked exactly
                // on this heap's `id << 32` span leaves no legal space.
                let own_base = u64::from(handle.id) << 32;
                if cpu_base.is_none()
                    && self.descriptor_heaps.values().any(|heap| {
                        heap.cpu_base.is_some_and(|base| {
                            let end = base
                                + heap.slots.len() as u64 * u64::from(DESCRIPTOR_HANDLE_INCREMENT);
                            own_base < end && base < own_base + span
                        })
                    })
                {
                    return Err(GraphicsError::InvalidDescriptor);
                }
                eprintln!(
                    "[descriptor-pool] heap {} slots={num_descriptors} pool_next={candidate} \
                     collides_guest_cpu={collides_guest_cpu}: no shared range, keeping own \
                     id<<32 space",
                    handle.id
                );
                None
            }
        };
        if let Some(base) = cpu_base {
            self.cpu_heap_bases.insert(base, handle.id);
        }
        self.descriptor_heaps.insert(
            handle.id,
            DescriptorHeap {
                handle,
                device,
                heap_type,
                shader_visible,
                cpu_base,
                range_base,
                slots,
                revision: 0,
                guest_write_epoch: 0,
                mirror_records: HashMap::new(),
            },
        );
        self.bump_range_table_version();
        Ok(handle)
    }

    /// Return `(d3d12_heap_type, num_descriptors, shader_visible)` for a heap.
    pub(crate) fn descriptor_heap_info(
        &self,
        heap: GraphicsHandle,
    ) -> Result<(u32, u32, bool), GraphicsError> {
        let found = self.descriptor_heap(heap)?;
        let ty = match found.heap_type {
            DescriptorHeapType::CbvSrvUav => 0,
            DescriptorHeapType::Sampler => 1,
        };
        Ok((ty, found.slots.len() as u32, found.shader_visible))
    }

    fn descriptor_heap(&self, heap: GraphicsHandle) -> Result<&DescriptorHeap, GraphicsError> {
        self.descriptor_heaps
            .get(&heap.id)
            .filter(|found| found.handle == heap)
            .ok_or(GraphicsError::InvalidDescriptor)
    }

    /// `GetCPUDescriptorHandleForHeapStart`.
    pub fn cpu_descriptor_handle_for_heap_start(
        &self,
        heap: GraphicsHandle,
    ) -> Result<CpuDescriptorHandle, GraphicsError> {
        let found = self.descriptor_heap(heap)?;
        Ok(CpuDescriptorHandle(found.effective_cpu_base()))
    }

    /// `GetGPUDescriptorHandleForHeapStart`.
    pub fn gpu_descriptor_handle_for_heap_start(
        &self,
        heap: GraphicsHandle,
    ) -> Result<GpuDescriptorHandle, GraphicsError> {
        let h = self.descriptor_heap(heap)?;
        if !h.shader_visible {
            return Err(GraphicsError::Unsupported(
                "GPU descriptor handle for non-shader-visible heap",
            ));
        }
        // Pooled heaps encode the shared slot index; fallback heaps keep
        // their own `id << 32` space (see `DescriptorHeap::range_base`).
        Ok(GpuDescriptorHandle(
            GPU_DESCRIPTOR_SPACE | h.shared_byte_base().unwrap_or(u64::from(heap.id) << 32),
        ))
    }

    /// `GetDescriptorHandleIncrementSize` for a `D3D12_DESCRIPTOR_HEAP_TYPE`.
    pub fn descriptor_handle_increment_size(&self, heap_type: u32) -> Result<u32, GraphicsError> {
        DescriptorHeapType::from_d3d12(heap_type)
            .map(|_| DESCRIPTOR_HANDLE_INCREMENT)
            .ok_or(GraphicsError::Unsupported("descriptor heap type"))
    }

    /// Monotonic revision of a descriptor heap. It advances whenever a
    /// descriptor is written or copied, so a binding cache can invalidate the
    /// slots it derived from the previous contents.
    pub fn descriptor_heap_revision(&self, heap: GraphicsHandle) -> Result<u64, GraphicsError> {
        Ok(self.descriptor_heap(heap)?.revision)
    }

    /// Check that `count` descriptors beginning at `index` fit in `len` slots.
    fn checked_descriptor_range(
        index: u32,
        count: u32,
        len: usize,
    ) -> Result<std::ops::Range<usize>, GraphicsError> {
        let start = usize::try_from(index).map_err(|_| GraphicsError::InvalidDescriptor)?;
        let count = usize::try_from(count).map_err(|_| GraphicsError::InvalidDescriptor)?;
        let end = start
            .checked_add(count)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if end > len {
            return Err(GraphicsError::InvalidDescriptor);
        }
        Ok(start..end)
    }

    /// `CopyDescriptors` / `CopyDescriptorsSimple` for one contiguous range.
    ///
    /// Source and destination must name shader-visible heaps of the same
    /// type on the same device, and every slot must exist. A copy within one
    /// heap is allowed, including an overlapping range: the source is
    /// snapshot before the destination is written, so the result matches the
    /// public `CopyDescriptors` contract for non-overlapping ranges and is
    /// deterministic for overlapping ones instead of observing a partial
    /// write. A zero-length copy succeeds without advancing the revision.
    ///
    /// Copies through the shared index: the descriptor *value* is
    /// snapshotted into the destination slot, but both heaps' slots are
    /// addressed by their shared pool indices, so a later bind that names
    /// the destination slot by shared-index arithmetic (including
    /// arithmetic that crosses a heap range boundary) resolves to the
    /// copied value. What is deliberately not implemented is reference
    /// aliasing: the destination slot does not track later writes to the
    /// source slot (that would require slot storage shared between heaps
    /// and a bind-time indirection through every slot reader). Guest code
    /// that rewrites a source slot after copying and expects the
    /// destination to observe it without re-copying will read the stale
    /// copied value here. Same-heap overlapping copies keep the snapshot
    /// determinism above regardless of pool assignment.
    pub fn copy_descriptors(
        &mut self,
        dst_heap: GraphicsHandle,
        dst_index: u32,
        src_heap: GraphicsHandle,
        src_index: u32,
        count: u32,
    ) -> Result<(), GraphicsError> {
        if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
            static COPYDESC_TRACE: std::sync::atomic::AtomicUsize =
                std::sync::atomic::AtomicUsize::new(0);
            if COPYDESC_TRACE.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 256 {
                let src_kind = self
                    .descriptor_heaps
                    .get(&src_heap.id)
                    .and_then(|h| h.slots.get(src_index as usize));
                eprintln!(
                    "[PHOENIX-COPYDESC] dst=({}, {}) src=({}, {}) count={} src_kind={:?}",
                    dst_heap.id, dst_index, src_heap.id, src_index, count, src_kind
                );
            }
        }
        let source = self.descriptor_heap(src_heap)?;
        let source_len = source.slots.len();
        let source_type = source.heap_type;
        let source_device = source.device;
        let source_range = Self::checked_descriptor_range(src_index, count, source_len)?;
        let source_count = source_range.len();
        // Snapshot the source before any destination write (overlapping
        // same-heap copies must not observe partial writes). Small copies
        // — the common case — snapshot into a stack array instead of
        // allocating; only large ranges take the heap Vec.
        let mut copied_small = [None; 8];
        let mut copied: Vec<Option<Descriptor>> = Vec::new();
        if source_count <= copied_small.len() {
            for (slot, index) in copied_small.iter_mut().zip(source_range.clone()) {
                *slot = source.slots.get(index);
            }
        } else {
            copied
                .try_reserve_exact(source_count)
                .map_err(|_| GraphicsError::Unsupported("descriptor copy allocation failed"))?;
            for index in source_range {
                copied.push(source.slots.get(index));
            }
        }

        let destination = self
            .descriptor_heaps
            .get_mut(&dst_heap.id)
            .filter(|heap| heap.handle == dst_heap)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if destination.heap_type != source_type || destination.device != source_device {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let destination_range =
            Self::checked_descriptor_range(dst_index, count, destination.slots.len())?;
        if source_count == 0 {
            return Ok(());
        }
        if source_count <= copied_small.len() {
            for (index, value) in destination_range.zip(copied_small) {
                destination.slots.set(index, value)?;
                if let Some(previous) = destination.mirror_records.remove(&index) {
                    Self::mirror_index_forget(
                        &mut self.descriptor_mirror_index,
                        &previous,
                        dst_heap.id,
                        index,
                    );
                }
            }
        } else {
            for (index, value) in destination_range.zip(copied) {
                destination.slots.set(index, value)?;
                if let Some(previous) = destination.mirror_records.remove(&index) {
                    Self::mirror_index_forget(
                        &mut self.descriptor_mirror_index,
                        &previous,
                        dst_heap.id,
                        index,
                    );
                }
            }
        }
        destination.revision = destination.revision.saturating_add(1);
        Ok(())
    }

    /// `CopyDescriptorsSimple` within one heap.
    pub fn copy_descriptors_simple(
        &mut self,
        heap: GraphicsHandle,
        dst_index: u32,
        src_index: u32,
        count: u32,
    ) -> Result<(), GraphicsError> {
        self.copy_descriptors(heap, dst_index, heap, src_index, count)
    }

    /// Copy many single descriptors, materialising each resolved source
    /// descriptor before any destination is written.
    ///
    /// Every pair is validated first: both heaps must exist, share one
    /// heap kind and device, and name in-range slots. Heap kinds never
    /// mix, so a sampler record can never land in a view heap (or the
    /// reverse), and a rejected batch writes nothing. The resolved
    /// source descriptors are then snapshotted in full, so a batch whose
    /// destinations overlap its sources (for example a refresh copy
    /// within one heap) observes the pre-copy contents rather than
    /// partially overwritten slots, and each touched destination heap's
    /// revision advances exactly once. An empty batch is a no-op.
    /// Snapshots are values copied through the shared slot indices;
    /// destination slots do not alias later source writes (see
    /// [`Self::copy_descriptors`] for the precise remainder).
    pub fn copy_descriptors_multi(
        &mut self,
        copies: &[(GraphicsHandle, u32, GraphicsHandle, u32)],
    ) -> Result<(), GraphicsError> {
        if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
            static COPYMULTI_TRACE: std::sync::atomic::AtomicUsize =
                std::sync::atomic::AtomicUsize::new(0);
            for &(dh, di, sh, si) in copies {
                if COPYMULTI_TRACE.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 256 {
                    let src_kind = self
                        .descriptor_heaps
                        .get(&sh.id)
                        .and_then(|h| h.slots.get(si as usize));
                    eprintln!(
                        "[PHOENIX-COPYMULTI] dst=({}, {}) src=({}, {}) src_kind={:?}",
                        dh.id, di, sh.id, si, src_kind
                    );
                }
            }
        }
        if copies.is_empty() {
            return Ok(());
        }
        // Materialise first: validate every pair and snapshot every
        // resolved source descriptor before the first destination write.
        let mut materialised: Vec<Option<Descriptor>> = Vec::new();
        materialised
            .try_reserve_exact(copies.len())
            .map_err(|_| GraphicsError::Unsupported("descriptor copy allocation failed"))?;
        for &(dst_heap, dst_index, src_heap, src_index) in copies {
            let source = self.descriptor_heap(src_heap)?;
            if (src_index as usize) >= source.slots.len() {
                return Err(GraphicsError::InvalidDescriptor);
            }
            let destination = self.descriptor_heap(dst_heap)?;
            if destination.heap_type != source.heap_type
                || destination.device != source.device
                || (dst_index as usize) >= destination.slots.len()
            {
                return Err(GraphicsError::InvalidDescriptor);
            }
            materialised.push(source.slots.get(src_index as usize));
        }
        let mut touched: Vec<u32> = Vec::new();
        for (&(dst_heap, dst_index, ..), descriptor) in copies.iter().zip(materialised) {
            let destination = self
                .descriptor_heaps
                .get_mut(&dst_heap.id)
                .filter(|heap| heap.handle == dst_heap)
                .ok_or(GraphicsError::InvalidDescriptor)?;
            destination.slots.set(dst_index as usize, descriptor)?;
            if let Some(previous) = destination.mirror_records.remove(&(dst_index as usize)) {
                Self::mirror_index_forget(
                    &mut self.descriptor_mirror_index,
                    &previous,
                    dst_heap.id,
                    dst_index as usize,
                );
            }
            if !touched.contains(&dst_heap.id) {
                touched.push(dst_heap.id);
            }
        }
        for heap_id in touched {
            if let Some(heap) = self.descriptor_heaps.get_mut(&heap_id) {
                heap.revision = heap.revision.saturating_add(1);
            }
        }
        Ok(())
    }

    /// The heap ID and slot index a handle in the given space names, if it is
    /// increment-aligned. The heap itself is not checked.
    ///
    /// This stateless decode only understands the own-space
    /// (`id << 32 | slot * increment`) form. A pooled GPU handle carries
    /// only the shared slot index (high 32 bits zero), which no stateless
    /// decode can map back to its owning heap; the GPU branch therefore
    /// refuses the pooled shape and callers that resolve binds must use
    /// [`Self::decode_gpu_descriptor_handle`], which looks the shared
    /// index up in the live heap ranges. The CPU branch is only reached
    /// for fallback heaps after the shared CPU lookup in
    /// [`Self::decode_cpu_descriptor_handle`] has missed.
    fn decode_descriptor_handle(value: u64, gpu: bool) -> Option<(u32, usize)> {
        if (value & GPU_DESCRIPTOR_SPACE != 0) != gpu {
            return None;
        }
        let value = value & !GPU_DESCRIPTOR_SPACE;
        if gpu && value >> 32 == 0 {
            // Pooled shared-index shape; heap IDs start at 1, so a zero
            // high word cannot be an own-space handle.
            return None;
        }
        let offset = value as u32;
        if !offset.is_multiple_of(DESCRIPTOR_HANDLE_INCREMENT) {
            return None;
        }
        Some((
            (value >> 32) as u32,
            (offset / DESCRIPTOR_HANDLE_INCREMENT) as usize,
        ))
    }

    /// Decode a GPU descriptor handle through the shared pool: a pooled
    /// handle's shared slot index resolves to whichever live heap's range
    /// contains it (including a heap addressed by an explicit guest CPU
    /// base, whose GPU form is pooled), and an own-space handle resolves
    /// by heap ID to a fallback heap. Returns the owning heap and the
    /// local slot index. Cross-range arithmetic therefore lands in the
    /// heap that actually owns the addressed slot — the bind-time
    /// resolution the shared space exists for.
    pub(crate) fn decode_gpu_descriptor_handle(&self, value: u64) -> Option<(GraphicsHandle, u32)> {
        if value & GPU_DESCRIPTOR_SPACE == 0 {
            return None;
        }
        let bare = value & !GPU_DESCRIPTOR_SPACE;
        if !bare.is_multiple_of(u64::from(DESCRIPTOR_HANDLE_INCREMENT)) {
            return None;
        }
        let shared = bare / u64::from(DESCRIPTOR_HANDLE_INCREMENT);
        if bare >> 32 == 0 {
            // Live pooled ranges can overlap when a destroyed maximal
            // heap's range is reused by a later heap while a stale heap
            // still spans it; the segment with the largest range base at
            // or below the shared index is the current owner. (Observed
            // live: a table base in heap 1047 slot 18 decoded into heap
            // 601 slot 401272 by first-match iteration.)
            return self
                .descriptor_heaps
                .values()
                .filter(|heap| {
                    heap.range_base.is_some_and(|base| {
                        let base = u64::from(base);
                        shared >= base && shared < base + heap.slots.len() as u64
                    })
                })
                .max_by_key(|heap| heap.range_base.unwrap())
                .map(|heap| {
                    (
                        heap.handle,
                        (shared - u64::from(heap.range_base.unwrap())) as u32,
                    )
                });
        }
        let (id, index) = Self::decode_descriptor_handle(value, true)?;
        let heap = self.descriptor_heaps.get(&id)?;
        (heap.range_base.is_none() && index < heap.slots.len())
            .then_some((heap.handle, index as u32))
    }

    pub(crate) fn decode_cpu_descriptor_handle(&self, value: u64) -> Option<(GraphicsHandle, u32)> {
        // Creation rejects overlapping ranges. Only the nearest preceding
        // explicit base can cover this address. Gaps may hold synthetic IDs.
        if let Some((&base, id)) = self.cpu_heap_bases.range(..=value).next_back() {
            let heap = self.descriptor_heaps.get(id)?;
            let delta = value - base;
            if delta % u64::from(DESCRIPTOR_HANDLE_INCREMENT) == 0
                && delta / u64::from(DESCRIPTOR_HANDLE_INCREMENT) < heap.slots.len() as u64
            {
                return Some((
                    heap.handle,
                    (delta / u64::from(DESCRIPTOR_HANDLE_INCREMENT)) as u32,
                ));
            }
        }
        // Shared synthetic form: a pooled heap without an explicit guest
        // base mints CPU handles at its pooled byte base, so the shared
        // slot index resolves through the live ranges exactly as the GPU
        // form does. Pooled ranges are disjoint from guest bases by the
        // creation-time checks, and own-space handles (`id << 32`, high
        // bits set) cannot collide with the pooled byte range (< 2^26).
        if value & GPU_DESCRIPTOR_SPACE == 0
            && value.is_multiple_of(u64::from(DESCRIPTOR_HANDLE_INCREMENT))
        {
            let shared = value / u64::from(DESCRIPTOR_HANDLE_INCREMENT);
            if let Some(heap) = self
                .descriptor_heaps
                .values()
                .filter(|heap| {
                    heap.cpu_base.is_none()
                        && heap.range_base.is_some_and(|base| {
                            let base = u64::from(base);
                            shared >= base && shared < base + heap.slots.len() as u64
                        })
                })
                .max_by_key(|heap| heap.range_base.unwrap())
            {
                return Some((
                    heap.handle,
                    (shared - u64::from(heap.range_base.unwrap())) as u32,
                ));
            }
        }
        let (id, index) = Self::decode_descriptor_handle(value, false)?;
        let heap = self.descriptor_heaps.get(&id)?;
        (heap.cpu_base.is_none() && heap.range_base.is_none() && index < heap.slots.len())
            .then_some((heap.handle, index as u32))
    }

    pub(crate) fn cpu_descriptor_range_overlaps(&self, base: u64, span: u64) -> bool {
        self.descriptor_heaps.values().any(|heap| {
            let other_base = heap.effective_cpu_base();
            let other_end =
                other_base + heap.slots.len() as u64 * u64::from(DESCRIPTOR_HANDLE_INCREMENT);
            base < other_end && other_base < base.saturating_add(span)
        })
    }

    fn write_descriptor(
        &mut self,
        dest: CpuDescriptorHandle,
        heap_type: DescriptorHeapType,
        descriptor: Descriptor,
        viewed_device: Option<GraphicsHandle>,
    ) -> Result<(), GraphicsError> {
        let (handle, index) = self
            .decode_cpu_descriptor_handle(dest.0)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let heap = self
            .descriptor_heaps
            .get_mut(&handle.id)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if heap.heap_type != heap_type {
            return Err(GraphicsError::InvalidDescriptor);
        }
        if viewed_device.is_some_and(|device| device != heap.device) {
            return Err(GraphicsError::Unsupported(
                "descriptor heap and viewed resource belong to different devices",
            ));
        }
        heap.slots.set(index as usize, Some(descriptor))?;
        // The host slot changed under any guest record the re-mirror
        // associated with it; drop the association so the next draw
        // re-learns it from live guest bytes instead of adopting this
        // slot's old descriptor into a plain-store copy elsewhere.
        if let Some(previous) = heap.mirror_records.remove(&(index as usize)) {
            Self::mirror_index_forget(
                &mut self.descriptor_mirror_index,
                &previous,
                handle.id,
                index as usize,
            );
        }
        heap.revision = heap.revision.saturating_add(1);
        // SRV seeding (CBV seeding lives in its contract fn): associate
        // the slot with its encoded record so a plain-store copy of the
        // published record adopts this descriptor at the draw. Covers
        // texture SRVs (console encoding) and resource-backed buffer
        // SRVs (Xenora-private encoding); no-op for shapes with no
        // evidenced encoding.
        if matches!(
            descriptor,
            Descriptor::Srv { .. }
                | Descriptor::RawBufferSrv { .. }
                | Descriptor::R16UintBufferSrv { .. }
                | Descriptor::R32UintBufferSrv { .. }
                | Descriptor::TypedBufferSrv { .. }
                | Descriptor::R8UintBufferSrv { .. }
        ) {
            self.seed_descriptor_guest_record(dest);
        }
        Ok(())
    }

    /// `CreateShaderResourceView` of a single-level 2D texture into a
    /// `CBV_SRV_UAV` heap slot. The view format must equal the resource's.
    pub fn create_shader_resource_view(
        &mut self,
        resource: GraphicsHandle,
        desc: &ShaderResourceViewDesc,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        self.create_shader_resource_view_impl(
            resource,
            desc,
            dest,
            std::env::var_os("XENORA_CLI_LARGE_SRV").is_some_and(|v| v == "1"),
        )
    }

    fn create_shader_resource_view_impl(
        &mut self,
        resource: GraphicsHandle,
        desc: &ShaderResourceViewDesc,
        dest: CpuDescriptorHandle,
        allow_large: bool,
    ) -> Result<(), GraphicsError> {
        // BVH guard (MetalX lesson): an RT acceleration-structure SRV is
        // refused by name before any decode/dispatch attempt; counted
        // and sampled-logged in handles.rs.
        desc.view_dimension
            .refuse_raytracing_acceleration_structure()?;
        // PHOENIX_V70_PLACED_SRV: placed resources retained by the V16/V36.8
        // placement path live in phoenix_v16_msaa, not resources. Admit the
        // single-sample Texture2D view directly (MSAA views use the
        // dedicated phoenix_v17_create_msaa_srv path).
        if let Some(entry) = self.phoenix_v16_msaa.get(&resource) {
            if entry.desc.samples != 1 {
                return Err(GraphicsError::Unsupported(
                    "placed MSAA SRV uses the MSAA SRV path",
                ));
            }
            if desc.view_dimension != SrvDimension::Texture2D {
                return Err(GraphicsError::Unsupported(
                    "SRV dimension other than Texture2D",
                ));
            }
            // PHOENIX_V70_PLACED_SRV_MIPS: mipmapped placements (rerun #27:
            // fmt26 five-mip chain) take whole-resource and per-mip views
            // (rerun #28 creates SRVs starting at mip 1); the range must
            // fit inside the placed level count. Descriptor::Srv records
            // the starting level; sampling levels beyond 0 on placed
            // resources remains unsupported downstream.
            let mip_end_ok = desc.mip_levels == u32::MAX
                || desc
                    .most_detailed_mip
                    .checked_add(desc.mip_levels)
                    .is_some_and(|end| end <= entry.desc.mip_levels);
            if desc.mip_levels == 0
                || desc.most_detailed_mip >= entry.desc.mip_levels
                || !mip_end_ok
            {
                return Err(GraphicsError::Unsupported(
                    "SRV mip range outside the resource",
                ));
            }
            let placed_format = u32::from_le_bytes(entry.desc.clear[..4].try_into().unwrap());
            if placed_format == 67 || desc.format == 67 {
                if placed_format != desc.format || entry.desc.depth || entry.desc.mip_levels != 1 {
                    return Err(GraphicsError::InvalidDescriptor);
                }
                return self.write_descriptor(
                    dest,
                    DescriptorHeapType::CbvSrvUav,
                    Descriptor::SharedExponentSrv { resource },
                    Some(entry.device),
                );
            }
            let format = TextureFormat::from_dxgi(desc.format)
                .ok_or(GraphicsError::Unsupported("SRV format"))?;
            let device = entry.device;
            return self.write_descriptor(
                dest,
                DescriptorHeapType::CbvSrvUav,
                Descriptor::Srv {
                    resource,
                    format,
                    level: desc.most_detailed_mip,
                },
                Some(device),
            );
        }
        let res = self
            .resources
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if res.desc.dimension != ResourceDimension::Texture2D || res.desc.depth_or_array_size != 1 {
            return Err(GraphicsError::Unsupported(
                "SRV of a resource other than a single-slice 2D texture",
            ));
        }
        if desc.view_dimension != SrvDimension::Texture2D {
            return Err(GraphicsError::Unsupported(
                "SRV dimension other than Texture2D",
            ));
        }
        // `UINT32_MAX` levels takes every level from the most detailed one.
        let available = u32::from(res.desc.mip_levels).saturating_sub(desc.most_detailed_mip);
        if available == 0
            || desc.mip_levels == 0
            || (desc.mip_levels != u32::MAX && desc.mip_levels > available)
        {
            return Err(GraphicsError::Unsupported(
                "SRV mip range outside the resource",
            ));
        }
        let format = TextureFormat::from_dxgi(desc.format)
            .ok_or(GraphicsError::Unsupported("SRV format"))?;
        if res.texture_format != Some(format) {
            return Err(GraphicsError::Unsupported(
                "SRV format differs from the resource",
            ));
        }
        let max = u64::from(MAX_TEXTURE_DIMENSION);
        if !(1..=max).contains(&res.desc.width) || !(1..=max).contains(&u64::from(res.desc.height))
        {
            // Phoenix CLI: descriptor creation is independent
            // of the currently supported shader execution subset.
            if allow_large
                && format == TextureFormat::Rgba8Unorm
                && (1..=4096).contains(&res.desc.width)
                && (1..=4096).contains(&res.desc.height)
                && res.desc.mip_levels == 1
                && desc.most_detailed_mip == 0
                && matches!(desc.mip_levels, 1 | u32::MAX)
            {
                let bytes = res
                    .desc
                    .width
                    .checked_mul(u64::from(res.desc.height))
                    .and_then(|n| n.checked_mul(4))
                    .ok_or(GraphicsError::InvalidDescriptor)?;

                if bytes > res.shadow_len {
                    return Err(GraphicsError::InvalidDescriptor);
                }

                let device = res.device;
                let width = res.desc.width;
                let height = res.desc.height;

                self.write_descriptor(
                    dest,
                    DescriptorHeapType::CbvSrvUav,
                    Descriptor::LargeTextureSrv {
                        resource,
                        _format: format,
                        _first_mip: 0,
                        _mip_count: 1,
                    },
                    Some(device),
                )?;

                eprintln!(
                    "[CLI] LargeTextureSrv resource={resource:?} width={width} height={height} bytes={bytes} dest={:#x}",
                    dest.0
                );

                return Ok(());
            }

            return Err(GraphicsError::Unsupported("texture size"));
        }
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::Srv {
                resource,
                format,
                level: desc.most_detailed_mip,
            },
            Some(res.device),
        )
    }

    /// Admit only the observed singleton six-face allocation. This is a
    /// non-owning descriptor, and must be revalidated on any later consumption.
    pub(crate) fn phoenix_v19_create_cube_srv(
        &mut self,
        device: GraphicsHandle,
        memory: &GuestMemory,
        address: u64,
        dimension: u32,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        const BYTES: u64 = 24576;
        if !matches!(dimension, 5 | 9)
            || address == 0
            || address % 4096 != 0
            || address.checked_add(BYTES).is_none()
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        if !memory.cxxviii_is_physical_span(address, BYTES)
            && memory.clxxvii_sparse_backing(address, BYTES).is_none()
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        memory.validate_access(address, BYTES as usize, "read")?;
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::PhoenixV19CubeSrv {
                address,
                bytes: BYTES,
                dimension,
                faces: 6,
                format: 28,
            },
            Some(device),
        )
    }
    /// A validated whole-resource two-cube view. The descriptor is non-owning;
    /// subsequent consumers must validate the guest allocation again.
    pub(crate) fn phoenix_v20_create_cube_array_srv(
        &mut self,
        device: GraphicsHandle,
        memory: &GuestMemory,
        address: u64,
        dimension: u32,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        const BYTES: u64 = 12 * 4096;
        if !matches!(dimension, 5 | 10)
            || address == 0
            || address % 4096 != 0
            || address.checked_add(BYTES).is_none()
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        if !memory.cxxviii_is_physical_span(address, BYTES)
            && memory.clxxvii_sparse_backing(address, BYTES).is_none()
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        memory.validate_access(address, BYTES as usize, "read")?;
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::PhoenixV19CubeSrv {
                address,
                bytes: BYTES,
                dimension,
                faces: 12,
                format: 28,
            },
            Some(device),
        )
    }
    fn phoenix_v21_array_shape(dimension: u32, layers: u32) -> bool {
        (2..=64).contains(&layers)
            && match dimension {
                5 => true,
                9 => layers == 6,
                10 => layers >= 12 && layers % 6 == 0,
                _ => false,
            }
    }
    pub(crate) fn phoenix_v21_create_array_srv(
        &mut self,
        device: GraphicsHandle,
        memory: &GuestMemory,
        address: u64,
        dimension: u32,
        layers: u32,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        let bytes = u64::from(layers) * 4096;
        if !Self::phoenix_v21_array_shape(dimension, layers)
            || address == 0
            || address % 4096 != 0
            || address.checked_add(bytes).is_none()
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        if !memory.cxxviii_is_physical_span(address, bytes)
            && memory.clxxvii_sparse_backing(address, bytes).is_none()
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        memory.validate_access(address, bytes as usize, "read")?;
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::PhoenixV19CubeSrv {
                address,
                bytes,
                dimension,
                faces: layers,
                format: 28,
            },
            Some(device),
        )
    }
    /// Snapshot at consumption time, not at view creation: preserve array identity
    /// and observe subsequent guest writes. This is not an alias-coherence engine.
    pub fn phoenix_v21_array_snapshot(
        &self,
        device: GraphicsHandle,
        memory: &GuestMemory,
        src: CpuDescriptorHandle,
    ) -> Result<(u32, Vec<[u8; 4]>), GraphicsError> {
        let (h, i) = self
            .decode_cpu_descriptor_handle(src.0)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let heap = self.descriptor_heap(h)?;
        if heap.device != device {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let Some(Descriptor::PhoenixV19CubeSrv {
            address,
            bytes,
            dimension,
            faces,
            format: 28,
        }) = heap.slots.get(i as usize)
        else {
            return Err(GraphicsError::InvalidDescriptor);
        };
        if !Self::phoenix_v21_array_shape(dimension, faces)
            || bytes != u64::from(faces) * 4096
            || address % 4096 != 0
            || address.checked_add(bytes).is_none()
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        if !memory.cxxviii_is_physical_span(address, bytes)
            && memory.clxxvii_sparse_backing(address, bytes).is_none()
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        memory.validate_access(address, bytes as usize, "read")?;
        let mut out = vec![[0; 4]; faces as usize];
        for (i, p) in out.iter_mut().enumerate() {
            memory.read_bytes(address + i as u64 * 4096, p)?;
        }
        Ok((dimension, out))
    }
    pub(crate) fn phoenix_v22_create_srgb_1d_srv(
        &mut self,
        device: GraphicsHandle,
        memory: &GuestMemory,
        address: u64,
        width: u32,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        const BYTES: u64 = 65536;
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        if !(1..=16384).contains(&width)
            || address == 0
            || address % BYTES != 0
            || address.checked_add(BYTES).is_none()
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        if !memory.cxxviii_is_physical_span(address, BYTES)
            && memory.clxxvii_sparse_backing(address, BYTES).is_none()
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        memory.validate_access(address, BYTES as usize, "read")?;
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::PhoenixV22Srgb1d {
                address,
                width,
                bytes: BYTES,
            },
            Some(device),
        )
    }
    /// Encoded sRGB texels, not linearized colors. Revalidate the borrowed
    /// backing at consumption time. The native sampler must perform decoding.
    pub fn phoenix_v22_srgb_1d_snapshot(
        &self,
        device: GraphicsHandle,
        memory: &GuestMemory,
        src: CpuDescriptorHandle,
    ) -> Result<Vec<u8>, GraphicsError> {
        let (h, i) = self
            .decode_cpu_descriptor_handle(src.0)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let heap = self.descriptor_heap(h)?;
        if heap.device != device {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let Some(Descriptor::PhoenixV22Srgb1d {
            address,
            width,
            bytes,
        }) = heap.slots.get(i as usize)
        else {
            return Err(GraphicsError::InvalidDescriptor);
        };
        if !(1..=16384).contains(&width)
            || bytes != 65536
            || address == 0
            || address % bytes != 0
            || address.checked_add(bytes).is_none()
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        if !memory.cxxviii_is_physical_span(address, bytes)
            && memory.clxxvii_sparse_backing(address, bytes).is_none()
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        memory.validate_access(address, bytes as usize, "read")?;
        let mut out = vec![0; width as usize * 4];
        memory.read_bytes(address, &mut out)?;
        Ok(out)
    }
    pub(crate) fn phoenix_v23_structured_range(
        base: u64,
        width: u64,
        first: u64,
        count: u32,
        stride: u32,
    ) -> Option<(u64, u64)> {
        if base == 0
            || base % 4 != 0
            || width == 0
            || width > 64 * 1024 * 1024
            || count == 0
            || !(4..=2048).contains(&stride)
            || stride % 4 != 0
        {
            return None;
        }
        base.checked_add(width)?;
        let offset = first.checked_mul(u64::from(stride))?;
        let bytes = u64::from(count).checked_mul(u64::from(stride))?;
        if offset.checked_add(bytes)? > width {
            return None;
        }
        Some((base.checked_add(offset)?, bytes))
    }
    fn phoenix_v23_validate_structured_backing(
        memory: &GuestMemory,
        base: u64,
        width: u64,
    ) -> Result<(), GraphicsError> {
        if !memory.cxxviii_is_physical_span(base, width)
            && memory.clxxvii_sparse_backing(base, width).is_none()
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        memory.validate_access(
            base,
            usize::try_from(width).map_err(|_| GraphicsError::InvalidDescriptor)?,
            "read",
        )?;
        Ok(())
    }
    pub(crate) fn phoenix_v23_create_structured_srv(
        &mut self,
        device: GraphicsHandle,
        memory: &GuestMemory,
        base: u64,
        width: u64,
        first: u64,
        count: u32,
        stride: u32,
        extension: u32,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        Self::phoenix_v23_structured_range(base, width, first, count, stride)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        Self::phoenix_v23_validate_structured_backing(memory, base, width)?;
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::PhoenixV23Structured {
                base,
                width,
                first,
                count,
                stride,
                extension,
            },
            Some(device),
        )
    }
    /// Snapshot only the requested view; preserve count/stride and revalidate
    /// at use time. This does not assume any native T# descriptor encoding.
    pub fn phoenix_v23_structured_snapshot(
        &self,
        device: GraphicsHandle,
        memory: &GuestMemory,
        src: CpuDescriptorHandle,
    ) -> Result<(u32, u32, Vec<u8>), GraphicsError> {
        let (h, i) = self
            .decode_cpu_descriptor_handle(src.0)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let heap = self.descriptor_heap(h)?;
        if heap.device != device {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let Some(Descriptor::PhoenixV23Structured {
            base,
            width,
            first,
            count,
            stride,
            extension: _,
        }) = heap.slots.get(i as usize)
        else {
            return Err(GraphicsError::InvalidDescriptor);
        };
        let (address, bytes) =
            Self::phoenix_v23_structured_range(base, width, first, count, stride)
                .ok_or(GraphicsError::InvalidDescriptor)?;
        Self::phoenix_v23_validate_structured_backing(memory, base, width)?;
        let mut data = vec![0u8; bytes as usize];
        memory.read_bytes(address, &mut data)?;
        Ok((count, stride, data))
    }
    /// Resolve actual recorded direct root CBV/SRV and constants at a command
    /// boundary. Explicit spans are still required; table/heap roots, UAVs
    /// and nonzero register spaces fail closed per referenced root. Static
    /// sampler records are preserved and only matter when a root references
    /// one. No PSO created.
    pub fn phoenix_v23_recorded_roots(
        &self,
        list: GraphicsHandle,
        before: usize,
        record: &crate::cci::NativeRecordCensus,
        spans: &[crate::cci::V17DirectRoot],
        memory: &GuestMemory,
    ) -> Result<crate::cci::V18ResolvedBindings, &'static str> {
        use crate::cci::V14RootValue;
        let cl = self
            .command_lists
            .get(&list)
            .ok_or("unknown command list")?;
        if cl.list_type != CommandListType::Direct
            || before > cl.commands.len()
            || before > 1_000_000
        {
            return Err("command boundary");
        }
        let mut signature = None;
        let mut addresses = std::collections::BTreeMap::<u32, (u32, u64)>::new();
        let mut constants = std::collections::BTreeMap::<(u32, u32), u32>::new();
        for cmd in &cl.commands[..before] {
            match cmd {
                GraphicsCommand::SetGraphicsRootSignature { root_signature } => {
                    if signature != Some(*root_signature) {
                        addresses.clear();
                        constants.clear();
                    }
                    signature = Some(*root_signature);
                }
                GraphicsCommand::SetGraphicsRootConstantBufferView {
                    root_parameter_index,
                    buffer_location,
                } => {
                    addresses.insert(*root_parameter_index, (2, *buffer_location));
                }
                GraphicsCommand::SetGraphicsRootShaderResourceView {
                    root_parameter_index,
                    buffer_location,
                } => {
                    addresses.insert(*root_parameter_index, (3, *buffer_location));
                }
                GraphicsCommand::SetGraphicsRoot32BitConstants {
                    root_parameter_index,
                    dest_offset,
                    values,
                } => {
                    for (i, &v) in values.iter().enumerate() {
                        let at = dest_offset
                            .checked_add(i as u32)
                            .ok_or("root constant overflow")?;
                        if at >= 64 {
                            return Err("root constant bound");
                        }
                        constants.insert((*root_parameter_index, at), v);
                    }
                }
                _ => {}
            }
        }
        let root = self
            .root_signatures
            .get(&signature.ok_or("root signature not set")?)
            .ok_or("root signature not live")?;
        if root.device != cl.device {
            return Err("root signature ownership");
        }
        let visibility = match record.slot {
            "VS" => 1,
            "PS" => 5,
            _ => return Err("unsupported graphics stage"),
        };
        let mut values = Vec::with_capacity(record.roots.len());
        for r in &record.roots {
            let i = u32::from(r.root_slot);
            let p = root
                .model
                .parameters
                .get(i as usize)
                .ok_or("root slot outside signature")?;
            if p.visibility != 0 && p.visibility != visibility {
                return Err("root visibility");
            }
            let words = match (&p.binding, r.kind) {
                (
                    Binding::Descriptor {
                        kind,
                        register,
                        space: 0,
                        flags: 0,
                    },
                    1,
                ) if matches!(*kind, 2 | 3)
                    && *register == r.register
                    && r.words == 2
                    && r.table_offset_dwords == 0 =>
                {
                    let (bound_kind, address) =
                        addresses.get(&i).copied().ok_or("direct root not set")?;
                    if bound_kind != *kind
                        || address == 0
                        || address % (if *kind == 2 { 256 } else { 4 }) != 0
                    {
                        return Err("direct root kind/alignment");
                    }
                    if !spans.iter().any(|x| {
                        x.root_slot == r.root_slot
                            && x.register == r.register
                            && x.address == address
                            && !x.writable
                    }) {
                        return Err("direct root read extent unavailable");
                    }
                    vec![address as u32, (address >> 32) as u32]
                }
                (
                    Binding::Constants {
                        register,
                        space: 0,
                        count,
                    },
                    0,
                ) if *register == r.register && r.words > 0 => {
                    let end = r
                        .table_offset_dwords
                        .checked_add(u32::from(r.words))
                        .ok_or("root constant overflow")?;
                    if end > *count {
                        return Err("root constant extent");
                    }
                    (r.table_offset_dwords..end)
                        .map(|at| {
                            constants
                                .get(&(i, at))
                                .copied()
                                .ok_or("uninitialized root constant")
                        })
                        .collect::<Result<Vec<_>, _>>()?
                }
                _ => return Err("unsupported recorded root kind/register space"),
            };
            values.push(V14RootValue {
                root_slot: r.root_slot,
                table_offset_dwords: r.table_offset_dwords,
                register: r.register,
                words,
            });
        }
        record.resolve_v18_bindings(&values, &[], &[], spans, memory)
    }

    /// Resolve recorded direct CBV/SRV roots against actual live buffer
    /// resources. Required byte extents must come from the shader ABI; the
    /// allocator size alone is not a descriptor or an access proof.
    /// No synthetic resource, arbitrary sparse allocation, or CPU/GPU address
    /// alias is admitted. Existing V23 validation is retained at the end.
    pub fn phoenix_v26_recorded_live_roots(
        &self,
        list: GraphicsHandle,
        before: usize,
        record: &crate::cci::NativeRecordCensus,
        required: &[(u8, u32, u64)],
        memory: &GuestMemory,
    ) -> Result<crate::cci::V18ResolvedBindings, &'static str> {
        use crate::cci::V17DirectRoot;
        let cl = self
            .command_lists
            .get(&list)
            .ok_or("unknown command list")?;
        if cl.list_type != CommandListType::Direct
            || before > cl.commands.len()
            || before > 1_000_000
            || required.len() > 64
        {
            return Err("V26 command boundary or extent count");
        }
        let mut signature = None;
        let mut addresses = std::collections::BTreeMap::<u32, u64>::new();
        for cmd in &cl.commands[..before] {
            match cmd {
                GraphicsCommand::SetGraphicsRootSignature { root_signature } => {
                    if signature != Some(*root_signature) {
                        addresses.clear();
                    }
                    signature = Some(*root_signature);
                }
                GraphicsCommand::SetGraphicsRootConstantBufferView {
                    root_parameter_index,
                    buffer_location,
                }
                | GraphicsCommand::SetGraphicsRootShaderResourceView {
                    root_parameter_index,
                    buffer_location,
                } => {
                    if signature.is_none() {
                        return Err("V26 root set before signature");
                    }
                    addresses.insert(*root_parameter_index, *buffer_location);
                }
                _ => {}
            }
        }
        let mut spans = Vec::with_capacity(record.roots.len());
        for r in record.roots.iter().filter(|r| r.kind == 1) {
            let mut extents = required
                .iter()
                .filter(|e| e.0 == r.root_slot && e.1 == r.register);
            let &(_, _, bytes) = extents.next().ok_or("V26 missing shader-required extent")?;
            if extents.next().is_some() || bytes == 0 || bytes > 64 * 1024 * 1024 {
                return Err("V26 invalid required extent");
            }
            let address = *addresses
                .get(&u32::from(r.root_slot))
                .ok_or("V26 direct root not set")?;
            let end = address
                .checked_add(bytes)
                .ok_or("V26 direct extent overflow")?;
            // Require exactly one live same-device resource with the actual
            // guest backing. Reject partial or ambiguous alias overlap.
            let mut owner = None;
            for resource in self.resources.values() {
                let Some(base) = resource.guest_backing_addr else {
                    continue;
                };
                let capacity = resource.desc.width.min(resource.shadow_len);
                let Some(limit) = base.checked_add(capacity) else {
                    continue;
                };
                if address < limit && base < end {
                    if resource.device != cl.device
                        || resource.desc.dimension != ResourceDimension::Buffer
                        || base > address
                        || end > limit
                        || owner.is_some()
                    {
                        return Err("V26 conflicting live root resource");
                    }
                    owner = Some(resource.handle);
                }
            }
            if owner.is_none() {
                return Err("V26 root has no live buffer resource");
            }
            memory
                .validate_access(
                    address,
                    usize::try_from(bytes).map_err(|_| "V26 root size")?,
                    "read",
                )
                .map_err(|_| "V26 root backing not readable")?;
            spans.push(V17DirectRoot {
                root_slot: r.root_slot,
                register: r.register,
                address,
                bytes,
                writable: false,
            });
        }
        if required.len() != spans.len() {
            return Err("V26 unused or ambiguous required extent");
        }
        self.phoenix_v23_recorded_roots(list, before, record, &spans, memory)
    }

    /// Install a validated null SRV without inventing a backing resource.
    /// Creation records the declared dimension and format. Bind compatibility
    /// is enforced when a pipeline attempts to sample the view.
    pub fn create_null_shader_resource_view(
        &mut self,
        dimension: SrvDimension,
        format: u32,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::NullSrv { dimension, format },
            None,
        )
    }

    /// Install a validated null UAV without inventing a backing resource.
    pub fn create_null_unordered_access_view(
        &mut self,
        dimension: u32,
        format: u32,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::NullUav { dimension, format },
            None,
        )
    }

    /// A null CBV description creates the documented unbound descriptor.
    pub fn create_null_constant_buffer_view(
        &mut self,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::NullCbv,
            None,
        )
    }

    /// `CreateConstantBufferView` into a `CBV_SRV_UAV` heap slot.
    /// Create a validated raw buffer SRV over existing storage.
    pub(crate) fn create_structured_buffer_shader_resource_view(
        &mut self,
        resource: GraphicsHandle,
        first: u64,
        count: u32,
        stride: u32,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        let res = self
            .resources
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if res.desc.dimension != ResourceDimension::Buffer {
            return Err(GraphicsError::InvalidDescriptor);
        }
        if count == 0 || stride == 0 {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let start = first
            .checked_mul(u64::from(stride))
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let bytes = u64::from(count)
            .checked_mul(u64::from(stride))
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if start
            .checked_add(bytes)
            .is_none_or(|end| end > res.desc.width)
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let device = res.device;
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::StructuredBufferSrv {
                resource,
                first,
                count,
                stride,
            },
            Some(device),
        )
    }

    /// Find the retained MSAA-registry texture whose guest span contains
    /// `base..base+bytes` (placed textures carry no upload base in the
    /// service-layer ResourceInfo; the registry desc.base is the span).
    pub(crate) fn phoenix_v16_msaa_containing(
        &self,
        device: GraphicsHandle,
        base: u64,
        bytes: u64,
    ) -> Option<(GraphicsHandle, u64)> {
        self.phoenix_v16_msaa.iter().find_map(|(h, e)| {
            if e.device != device || e.desc.depth {
                return None;
            }
            let rel = base.checked_sub(e.desc.base)?;
            let end = rel.checked_add(bytes)?;
            (end <= e.desc.bytes).then_some((*h, rel))
        })
    }

    pub(crate) fn create_sparse_texture_srv(
        &mut self,
        device: GraphicsHandle,
        base: u64,
        bytes: u64,
        format: u32,
        dimension: u32,
        width: u32,
        height: u32,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        if bytes == 0 || width == 0 || height == 0 || base.checked_add(bytes).is_none() {
            return Err(GraphicsError::InvalidDescriptor);
        }
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::SparseTextureSrv {
                _address: base,
                _bytes: bytes,
                _format: format,
                _dimension: dimension,
                _width: width,
                _height: height,
            },
            Some(device),
        )
    }

    /// Unified backing lookup for console texture raw SRVs: MSAA registry
    /// span, then generic resources by guest backing span.
    pub(crate) fn phoenix_find_backing_texture(
        &self,
        device: GraphicsHandle,
        base: u64,
        bytes: u64,
    ) -> Option<(GraphicsHandle, u64)> {
        if let Some(found) = self.phoenix_v16_msaa_containing(device, base, bytes) {
            return Some(found);
        }
        self.resources.values().find_map(|res| {
            if res.device != device || res.desc.dimension == ResourceDimension::Buffer {
                return None;
            }
            let lo = res.guest_backing_addr?;
            let rel = base.checked_sub(lo)?;
            let end = rel.checked_add(bytes)?;
            let span = res.shadow_len;
            (span > 0 && end <= span).then_some((res.handle, rel))
        })
    }

    /// Raw buffer view over a texture resource's backing (console
    /// CreateRawSrvX with a TEXTURE2D description): the resource may live
    /// in the MSAA registry instead of the generic resource store.
    pub(crate) fn create_texture_raw_buffer_view(
        &mut self,
        resource: GraphicsHandle,
        offset: u64,
        element_count: u32,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        if element_count == 0 {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let device = self
            .resources
            .get(&resource)
            .map(|r| r.device)
            .or_else(|| self.phoenix_v16_msaa.get(&resource).map(|e| e.device))
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::RawBufferSrv {
                resource,
                _offset: offset,
                _element_count: element_count,
            },
            Some(device),
        )
    }

    pub(crate) fn create_raw_buffer_shader_resource_view(
        &mut self,
        resource: GraphicsHandle,
        offset: u64,
        element_count: u32,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        let res = self
            .resources
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;

        if res.desc.dimension != ResourceDimension::Buffer {
            return Err(GraphicsError::InvalidDescriptor);
        }

        if element_count == 0 || offset % 16 != 0 {
            return Err(GraphicsError::InvalidDescriptor);
        }

        let bytes = u64::from(element_count)
            .checked_mul(4)
            .ok_or(GraphicsError::InvalidDescriptor)?;

        let end = offset
            .checked_add(bytes)
            .ok_or(GraphicsError::InvalidDescriptor)?;

        if end > res.desc.width {
            return Err(GraphicsError::InvalidDescriptor);
        }

        let device = res.device;

        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::RawBufferSrv {
                resource,
                _offset: offset,
                _element_count: element_count,
            },
            Some(device),
        )
    }

    pub(crate) fn phoenix_v3_create_sparse_raw_srv(
        &mut self,
        device: GraphicsHandle,
        allocation_base: u64,
        allocation_size: u64,
        address: u64,
        element_count: u32,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        if !phoenix_v3_raw_range(allocation_base, allocation_size, address, element_count) {
            return Err(GraphicsError::InvalidDescriptor);
        }
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::SparseRawSrv {
                _allocation_base: allocation_base,
                _allocation_size: allocation_size,
                _address: address,
                _element_count: element_count,
            },
            Some(device),
        )
    }

    pub(crate) fn phoenix_v9_create_typed_texture_srv(
        &mut self,
        device: GraphicsHandle,
        memory: &GuestMemory,
        address: u64,
        bytes: u64,
        width: u32,
        height: u32,
        depth: u16,
        format: u32,
        dimension: u32,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        // PHOENIX_V79_TYPED_SRV_LINEAR: originally locked to the 1x1x4096
        // singleton witness. The placed linear0x100 class (fmt41 128x72/7mip,
        // bytes from the surface allocation, base at the Alloc2X-promised
        // 0x100 alignment) uses the same descriptor kind; backing existence
        // below still gates admission. The original 1x1 cases still pass.
        let volume = dimension == 4 && format == 10
            && (1..=2048).contains(&width) && (1..=2048).contains(&height)
            && (1..=2048).contains(&depth)
            && bytes == u64::from(width) * u64::from(height) * u64::from(depth) * 8;
        if !matches!(dimension, 3 | 4)
            || !(matches!(format, 29 | 30 | 41 | 42 | 43 | 87 | 91)
                || (dimension == 4 && format == 28) || volume)
            || address == 0
            || address % 0x100 != 0
            || bytes == 0
            || bytes > 128 * 1024 * 1024
            || width == 0
            || width > 16384
            || height == 0
            || height > 16384
            || address.checked_add(bytes).is_none()
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        if volume && memory.uncommitted_gpu_span(address, bytes) {
            eprintln!("[volume-srv] reserved metadata only {address:#x}+{bytes:#x}");
        } else {
            if !memory.cxxviii_is_physical_span(address, bytes)
                && memory.clxxvii_sparse_backing(address, bytes).is_none()
                && !(volume && memory.volume_allocation(address, bytes as usize))
            {
                return Err(GraphicsError::InvalidDescriptor);
            }
            memory.validate_access(address, bytes as usize, "read")?;
        }
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::SparseTypedTextureSrv {
                _format: format,
                _dimension: dimension,
                _address: address,
                _bytes: bytes,
                _width: width,
                _height: height,
                _depth: depth,
            },
            Some(device),
        )
    }

    pub(crate) fn record_r32f_1d_view(
        &mut self,
        device: GraphicsHandle,
        resource: GraphicsHandle,
        writable: bool,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        let r = self.resources.get(&resource).ok_or(GraphicsError::InvalidDescriptor)?;
        if r.device != device || r.dxgi_format != 41 || r.desc.dimension != ResourceDimension::Texture1D
            || r.desc.width != 4096 || r.desc.mip_levels != 1 || r.guest_backing_addr.is_none()
            || r.shadow_len != 65536
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::R32Float1DView { resource, _writable: writable },
            Some(device),
        )
    }

    pub(crate) fn record_rg16f_volume_view(
        &mut self,
        device: GraphicsHandle,
        resource: GraphicsHandle,
        slices: Option<(u16, u16)>,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        let r = self.resources.get(&resource).ok_or(GraphicsError::InvalidDescriptor)?;
        if r.device != device || r.dxgi_format != 34
            || r.desc.dimension != ResourceDimension::Texture3D
            || r.desc.mip_levels != 1 || r.guest_backing_addr.is_none()
            || slices.is_some_and(|(first, count)| {
                count == 0 || first.checked_add(count).is_none_or(|end| end > r.desc.depth_or_array_size)
            })
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::Rg16FloatVolumeView { resource, _uav_slices: slices },
            Some(device),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_lut_uav(
        &mut self,
        device: GraphicsHandle,
        memory: &GuestMemory,
        address: u64,
        edge: u16,
        first: u16,
        count: u16,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        let bytes = u64::from(edge).pow(3) * 8;
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        if !matches!(edge, 33 | 64) || address == 0 || address % 4096 != 0 || address.checked_add(bytes).is_none()
            || first >= edge || count == 0 || count > edge - first
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        if !memory.uncommitted_gpu_span(address, bytes) {
            if !memory.cxxviii_is_physical_span(address, bytes)
                && memory.clxxvii_sparse_backing(address, bytes).is_none()
                && !memory.volume_allocation(address, bytes as usize)
            {
                return Err(GraphicsError::InvalidDescriptor);
            }
            memory.validate_access(address, bytes as usize, "read")?;
            memory.validate_access(address, bytes as usize, "write")?;
        }
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::Rgba16FloatVolumeUav {
                _edge: edge,
                _address: address,
                _first_w: first,
                _w_size: count,
            },
            Some(device),
        )
    }

    pub(crate) fn clxxvii_create_sparse_r16_srv(
        &mut self,
        device: GraphicsHandle,
        allocation_base: u64,
        allocation_size: u64,
        address: u64,
        element_count: u32,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }

        if element_count == 0 || allocation_size == 0 || address % 2 != 0 {
            return Err(GraphicsError::InvalidDescriptor);
        }

        let bytes = u64::from(element_count)
            .checked_mul(2)
            .ok_or(GraphicsError::InvalidDescriptor)?;

        let end = address
            .checked_add(bytes)
            .ok_or(GraphicsError::InvalidDescriptor)?;

        let allocation_end = allocation_base
            .checked_add(allocation_size)
            .ok_or(GraphicsError::InvalidDescriptor)?;

        if address < allocation_base || end > allocation_end {
            return Err(GraphicsError::InvalidDescriptor);
        }

        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::SparseR16UintSrv {
                _allocation_base: allocation_base,
                _allocation_size: allocation_size,
                _address: address,
                _element_count: element_count,
            },
            Some(device),
        )
    }

    pub(crate) fn create_r16_uint_buffer_shader_resource_view(
        &mut self,
        resource: GraphicsHandle,
        offset: u64,
        element_count: u32,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        let res = self
            .resources
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;

        if res.desc.dimension != ResourceDimension::Buffer || element_count == 0 || offset % 2 != 0
        {
            return Err(GraphicsError::InvalidDescriptor);
        }

        let bytes = u64::from(element_count)
            .checked_mul(2)
            .ok_or(GraphicsError::InvalidDescriptor)?;

        let end = offset
            .checked_add(bytes)
            .ok_or(GraphicsError::InvalidDescriptor)?;

        if end > res.desc.width {
            return Err(GraphicsError::InvalidDescriptor);
        }

        let device = res.device;

        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::R16UintBufferSrv {
                resource,
                _offset: offset,
                _element_count: element_count,
            },
            Some(device),
        )
    }

    pub(crate) fn create_typed_buffer_uav(
        &mut self,
        resource: GraphicsHandle,
        format: u32,
        first: u64,
        count: u32,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        let res = self.resources.get(&resource).ok_or(GraphicsError::InvalidResourceHandle)?;
        let stride = typed_buffer_element_bytes(format).ok_or(GraphicsError::InvalidDescriptor)?;
        if res.desc.dimension != ResourceDimension::Buffer || count == 0
            || first.checked_add(u64::from(count)).is_none_or(|end| end > res.desc.width / stride)
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::TypedBufferUav { resource, format, offset: first * stride, count },
            Some(res.device),
        )
    }

    pub(crate) fn create_typed_buffer_shader_resource_view(
        &mut self,
        resource: GraphicsHandle,
        format: u32,
        offset: u64,
        element_count: u32,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        let stride = typed_buffer_element_bytes(format).ok_or(GraphicsError::InvalidDescriptor)?;
        let res = self
            .resources
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if res.desc.dimension != ResourceDimension::Buffer || element_count == 0 || offset % stride != 0
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let bytes = u64::from(element_count)
            .checked_mul(stride)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let end = offset
            .checked_add(bytes)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if end > res.desc.width {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let device = res.device;
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            match format {
                42 => Descriptor::R32UintBufferSrv {
                    resource, _offset: offset, _element_count: element_count,
                },
                57 => Descriptor::R16UintBufferSrv {
                    resource, _offset: offset, _element_count: element_count,
                },
                62 => Descriptor::R8UintBufferSrv {
                    resource, _offset: offset, _element_count: element_count,
                },
                _ => Descriptor::TypedBufferSrv {
                    resource, format, _offset: offset, _element_count: element_count,
                },
            },
            Some(device),
        )
    }

    pub(crate) fn create_r8_uint_buffer_shader_resource_view(
        &mut self,
        resource: GraphicsHandle,
        offset: u64,
        element_count: u32,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        let res = self
            .resources
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if res.desc.dimension != ResourceDimension::Buffer || element_count == 0 {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let bytes = u64::from(element_count);
        let end = offset
            .checked_add(bytes)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if end > res.desc.width {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let device = res.device;
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::R8UintBufferSrv {
                resource,
                _offset: offset,
                _element_count: element_count,
            },
            Some(device),
        )
    }

    pub(crate) fn clxxvii_create_sparse_r8_srv(
        &mut self,
        device: GraphicsHandle,
        allocation_base: u64,
        allocation_size: u64,
        address: u64,
        element_count: u32,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        if element_count == 0 || allocation_size == 0 {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let bytes = u64::from(element_count);
        let end = address
            .checked_add(bytes)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let allocation_end = allocation_base
            .checked_add(allocation_size)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if address < allocation_base || end > allocation_end {
            return Err(GraphicsError::InvalidDescriptor);
        }
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::SparseR8UintSrv {
                _allocation_base: allocation_base,
                _allocation_size: allocation_size,
                _address: address,
                _element_count: element_count,
            },
            Some(device),
        )
    }

    pub(crate) fn create_raw_buffer_unordered_access_view(
        &mut self,
        resource: GraphicsHandle,
        offset: u64,
        element_count: u32,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        let res = self
            .resources
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;

        if res.desc.dimension != ResourceDimension::Buffer {
            return Err(GraphicsError::InvalidDescriptor);
        }

        if element_count == 0 || offset % 16 != 0 {
            return Err(GraphicsError::InvalidDescriptor);
        }

        let bytes = u64::from(element_count)
            .checked_mul(4)
            .ok_or(GraphicsError::InvalidDescriptor)?;

        let end = offset
            .checked_add(bytes)
            .ok_or(GraphicsError::InvalidDescriptor)?;

        if end > res.desc.width {
            return Err(GraphicsError::InvalidDescriptor);
        }

        let device = res.device;

        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::RawBufferUav {
                resource,
                _offset: offset,
                _element_count: element_count,
            },
            Some(device),
        )
    }

    pub fn create_constant_buffer_view(
        &mut self,
        resource: GraphicsHandle,
        desc: &ConstantBufferViewDesc,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        self.create_constant_buffer_view_with_contract(resource, desc, dest, false, false)
    }

    /// Console CBV contract measured on the PE run: 16-byte-aligned
    /// address/size (stride-16 descriptor layout), actual struct size.
    pub(crate) fn create_console_constant_buffer_view_16(
        &mut self,
        resource: GraphicsHandle,
        desc: &ConstantBufferViewDesc,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        self.create_constant_buffer_view_with_contract(resource, desc, dest, false, true)
    }

    /// Experimental authored console contract. The logical view remains 128
    /// bytes; any native upload padding must be zero-filled by the backend.
    pub(crate) fn create_console_constant_buffer_view_128(
        &mut self,
        resource: GraphicsHandle,
        desc: &ConstantBufferViewDesc,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        self.create_constant_buffer_view_with_contract(resource, desc, dest, true, false)
    }

    fn create_constant_buffer_view_with_contract(
        &mut self,
        resource: GraphicsHandle,
        desc: &ConstantBufferViewDesc,
        dest: CpuDescriptorHandle,
        console_128: bool,
        console_16: bool,
    ) -> Result<(), GraphicsError> {
        let res = self
            .resources
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if res.desc.dimension != ResourceDimension::Buffer {
            return Err(GraphicsError::Unsupported("CBV of non-buffer resource"));
        }
        let valid_shape = if console_16 {
            desc.size_bytes != 0
                && desc.size_bytes.is_multiple_of(16)
                && desc.size_bytes <= 65536
                && desc.offset_bytes.is_multiple_of(16)
        } else if console_128 {
            desc.size_bytes == 128 && desc.offset_bytes.is_multiple_of(128)
        } else {
            desc.size_bytes != 0
                && desc.size_bytes.is_multiple_of(256)
                && desc.size_bytes <= 65536
                && desc.offset_bytes.is_multiple_of(256)
        };
        if !valid_shape {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let end = desc
            .offset_bytes
            .checked_add(u64::from(desc.size_bytes))
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if end > res.desc.width {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let device = res.device;
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::Cbv {
                resource,
                offset: desc.offset_bytes,
                size: desc.size_bytes,
            },
            Some(device),
        )?;
        // Seed the re-mirror association with the encoded console record
        // (handles.rs). This layer holds no guest memory, so it cannot
        // publish the record bytes themselves; the service layer that
        // owns the guest thread's memory writes them via
        // `descriptor_guest_record`. Seeding alone only makes a later
        // plain-store copy of this slot adoptable once its guest bytes
        // actually read back equal.
        self.seed_descriptor_guest_record(dest);
        Ok(())
    }

    /// `CreateUnorderedAccessView` into a `CBV_SRV_UAV` heap slot.
    pub fn create_unordered_access_view(
        &mut self,
        resource: GraphicsHandle,
        desc: &UnorderedAccessViewDesc,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        // PHOENIX_V70_PLACED_UAV: placed single-sample textures retained by
        // the V16/V36.8 placement path resolve here (see placed SRV).
        if let Some(entry) = self.phoenix_v16_msaa.get(&resource) {
            if entry.desc.samples != 1 {
                return Err(GraphicsError::Unsupported(
                    "placed MSAA UAV requires the sample-count-1 path",
                ));
            }
            if desc.element_count == 0 {
                return Err(GraphicsError::InvalidDescriptor);
            }
            let device = entry.device;
            return self.write_descriptor(
                dest,
                DescriptorHeapType::CbvSrvUav,
                Descriptor::Uav {
                    resource,
                    _element_count: desc.element_count,
                    _stride_bytes: desc.stride_bytes,
                },
                Some(device),
            );
        }
        let res = self
            .resources
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        match res.desc.dimension {
            ResourceDimension::Buffer => {
                if desc.element_count == 0 || desc.stride_bytes == 0 {
                    return Err(GraphicsError::InvalidDescriptor);
                }
                let total = u64::from(desc.element_count)
                    .checked_mul(u64::from(desc.stride_bytes))
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                if total > res.desc.width {
                    return Err(GraphicsError::InvalidDescriptor);
                }
            }
            ResourceDimension::Texture2D => {
                if desc.element_count == 0 || res.desc.depth_or_array_size != 1 {
                    return Err(GraphicsError::InvalidDescriptor);
                }
            }
            _ => return Err(GraphicsError::Unsupported("UAV resource dimension")),
        }
        let device = res.device;
        self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::Uav {
                resource,
                _element_count: desc.element_count,
                _stride_bytes: desc.stride_bytes,
            },
            Some(device),
        )
    }

    /// Create a COM root signature from an RTS0 model (allowing empty, root
    /// constants, CBV/SRV/UAV/Sampler tables).
    pub fn create_com_root_signature_model(
        &mut self,
        device: GraphicsHandle,
        model: Rts0RootSignature,
    ) -> Result<GraphicsHandle, GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        let root_signature = RootSignature::from_com_model(device, model)?;
        let handle = self.allocate_handle();
        self.root_signatures.insert(handle, root_signature);
        Ok(handle)
    }

    /// `CreateSampler` into a `SAMPLER` heap slot.

    pub(crate) fn clxxxiii_create_console_sampler(
        &mut self,
        device: GraphicsHandle,
        words: [u32; 21],
        arg4: u64,
        arg5: u64,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }

        // Argument 5 admission is bounded by the destination heap capacity;
        // see `clxxxiii_validate_console_sampler` for the observed contract.
        let (dest_heap, _) = self
            .decode_cpu_descriptor_handle(dest.0)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let dest_slot_count = self.descriptor_heap(dest_heap)?.slots.len();

        clxxxiii_validate_console_sampler(&words, arg4, arg5, dest_slot_count)?;

        // Existing write_descriptor enforces:
        // - live destination heap
        // - aligned, in-range descriptor slot
        // - SAMPLER heap type
        // - matching device ownership
        //
        // No synthetic native descriptor bytes are published.
        self.write_descriptor(
            dest,
            DescriptorHeapType::Sampler,
            Descriptor::ConsoleSampler {
                _words: words,
                _arg4: arg4,
                _arg5: arg5,
            },
            Some(device),
        )
    }

    /// The concise reason a console sampler admission is refused by the
    /// observed contract, or `None` when that contract admits it. Device and
    /// destination faults keep their existing `GraphicsError` reporting.
    pub(crate) fn clxxxiii_console_sampler_rejection(
        &self,
        words: &[u32; 21],
        arg4: u64,
        arg5: u64,
        dest: CpuDescriptorHandle,
    ) -> Option<String> {
        let capacity = self
            .decode_cpu_descriptor_handle(dest.0)
            .and_then(|(heap, _)| self.descriptor_heap(heap).ok())
            .map_or(0, |heap| heap.slots.len());
        clxxxiii_check_console_sampler(words, arg4, arg5, capacity)
            .err()
            .map(|rejection| rejection.reason())
    }

    pub fn create_sampler(
        &mut self,
        desc: &SamplerDesc,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        desc.validate()?;
        self.write_descriptor(
            dest,
            DescriptorHeapType::Sampler,
            Descriptor::Sampler(*desc),
            None,
        )
    }

    /// `CreateRootSignature` from an unserialized description. The validated
    /// layout must resolve the current shader ABI's pixel-stage `t0` and
    /// `s0` bindings; see `RootSignature::from_model` for the bounded table
    /// forms that are admitted.
    pub fn create_root_signature(
        &mut self,
        device: GraphicsHandle,
        desc: &RootSignatureDesc,
    ) -> Result<GraphicsHandle, GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        let root_signature = RootSignature::from_desc(device, desc)?;
        let handle = self.allocate_handle();
        self.root_signatures.insert(handle, root_signature);
        Ok(handle)
    }

    /// Create a bounded runtime root signature from a standalone RTS0
    /// payload. The payload is decoded and revalidated with the public codec.
    /// The current executable shader ABI still requires pixel-visible `t0`
    /// and `s0`, but either may come from a descriptor table (bounded
    /// multi-descriptor SRV or sampler ranges, including unused tables), a
    /// root SRV descriptor, or a validated static sampler record. Root CBV
    /// and root 32-bit constants are preserved for constant-buffer
    /// resolution. Unknown root or range flags still fail rather than being
    /// ignored.
    pub fn create_root_signature_rts0(
        &mut self,
        device: GraphicsHandle,
        payload: &[u8],
    ) -> Result<GraphicsHandle, GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        let root = root_signature_codec::RootSignature::decode_rts0(payload)
            .map_err(|_| GraphicsError::Unsupported("invalid RTS0 root signature payload"))?;
        let root_signature = RootSignature::from_model(device, root)?;
        let handle = self.allocate_handle();
        self.root_signatures.insert(handle, root_signature);
        Ok(handle)
    }

    /// Strict fixture admission, distinct from console wait recording.
    #[cfg(test)]
    pub(crate) fn phoenix_v30_record_wait(
        &mut self,
        list: GraphicsHandle,
        memory: &GuestMemory,
        address: u64,
        width: u8,
        comparison: u32,
        value: u64,
        mask: u64,
    ) -> Result<(), GraphicsError> {
        if !matches!(width, 4 | 8)
            || address == 0
            || address % u64::from(width) != 0
            || address.checked_add(u64::from(width)).is_none()
            || (width == 4 && (value > u64::from(u32::MAX) || mask > u64::from(u32::MAX)))
            || !memory.can_read(address, usize::from(width))
            || !(1..=8).contains(&comparison)
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        self.record_guest_wait(list, address, width, comparison, value, mask)
    }

    /// Console waits resolve their addresses when the queue reaches them.
    pub(crate) fn record_guest_wait(
        &mut self, list: GraphicsHandle, address: u64, width: u8,
        comparison: u32, value: u64, mask: u64,
    ) -> Result<(), GraphicsError> {
        if !matches!(width, 4 | 8) {
            return Err(GraphicsError::InvalidDescriptor);
        }
        self.recording_list(list)?
            .commands
            .push(GraphicsCommand::PhoenixV30WaitValue {
                address,
                width,
                comparison,
                value,
                mask,
            });
        Ok(())
    }

    /// A plain immediate store, ordered relative to other synchronous commands.
    pub(crate) fn phoenix_v30_record_write(
        &mut self,
        list: GraphicsHandle,
        memory: &GuestMemory,
        address: u64,
        width: u8,
        value: u64,
    ) -> Result<(), GraphicsError> {
        if !matches!(width, 4 | 8)
            || address == 0
            || address % u64::from(width) != 0
            || address.checked_add(u64::from(width)).is_none()
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        if width == 4 && value > u64::from(u32::MAX) {
            return Err(GraphicsError::InvalidDescriptor);
        }
        memory.check_write(address, usize::from(width))?;
        self.recording_list(list)?
            .commands
            .push(GraphicsCommand::PhoenixV30WriteValue {
                address,
                width,
                value,
            });
        Ok(())
    }

    fn recording_list(
        &mut self,
        list: GraphicsHandle,
    ) -> Result<&mut GraphicsCommandList, GraphicsError> {
        let cmd_list = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !cmd_list.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        Ok(cmd_list)
    }

    /// Destroy a shader-visible descriptor heap (`ID3D12DescriptorHeap`
    /// release).
    ///
    /// A heap still named by a live command list's `SetDescriptorHeaps` is
    /// held, so a list cannot later resolve a table through a destroyed heap.
    /// Destroying the heap clears every slot, which releases the shader
    /// resource views that were keeping textures alive.
    pub fn destroy_descriptor_heap(&mut self, heap: GraphicsHandle) -> Result<(), GraphicsError> {
        self.descriptor_heap(heap)?;
        let bound = self.command_lists.values().any(|list| {
            list.commands.iter().any(|command| {
                matches!(
                    command,
                    GraphicsCommand::SetDescriptorHeaps { heaps } if heaps.contains(&heap)
                )
            })
        });
        if bound {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        // Pooled ranges need no bookkeeping removal: shared decoders look
        // up live heap ranges. Destroying the maximal range lets the next
        // heap reuse it (see `DescriptorHeap::range_base`).
        if let Some(destroyed) = self.descriptor_heaps.remove(&heap.id) {
            // Purge this heap's mirror records from the reverse index so
            // a plain-store copy of a destroyed heap's record cannot
            // resolve through a dead (heap, slot) candidate. Other slots
            // holding the same bytes keep their candidate entries.
            for (slot, record) in &destroyed.mirror_records {
                Self::mirror_index_forget(
                    &mut self.descriptor_mirror_index,
                    record,
                    heap.id,
                    *slot,
                );
            }
            if let Some(base) = destroyed.cpu_base {
                self.cpu_heap_bases.remove(&base);
            }
        }
        self.bump_range_table_version();
        self.reap_address_r8_resources();
        Ok(())
    }

    /// Destroy a root signature (`ID3D12RootSignature` release).
    ///
    /// A signature still named by a live command list's
    /// `SetGraphicsRootSignature` is held.
    pub fn destroy_root_signature(
        &mut self,
        root_signature: GraphicsHandle,
    ) -> Result<(), GraphicsError> {
        if !self.root_signatures.contains_key(&root_signature) {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let bound = self.command_lists.values().any(|list| {
            list.commands.iter().any(|command| {
                matches!(
                    command,
                    GraphicsCommand::SetGraphicsRootSignature { root_signature: named }
                        if *named == root_signature
                )
            })
        });
        if bound {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        self.root_signatures.remove(&root_signature);
        Ok(())
    }

    /// Record `SetDescriptorHeaps`: at most one heap of each type.
    pub fn cmd_set_descriptor_heaps(
        &mut self,
        list: GraphicsHandle,
        heaps: &[GraphicsHandle],
    ) -> Result<(), GraphicsError> {
        let cl = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        // Duplicate-type tracking by bitmask instead of a heap Vec:
        // DescriptorHeapType has exactly two variants, and the exhaustive
        // match keeps this correct if a third is ever added. Heap lookup is
        // inlined field access (the same get/filter as `descriptor_heap`)
        // because `cl` already holds a mutable borrow of `command_lists`;
        // the disjoint `descriptor_heaps` field may still be read.
        let mut seen_types: u8 = 0;
        for &heap_handle in heaps {
            let heap = self
                .descriptor_heaps
                .get(&heap_handle.id)
                .filter(|found| found.handle == heap_handle)
                .ok_or(GraphicsError::InvalidDescriptor)?;
            if heap.device != cl.device {
                return Err(GraphicsError::Unsupported(
                    "descriptor heap belongs to another device",
                ));
            }
            if !heap.shader_visible {
                return Err(GraphicsError::InvalidDescriptor);
            }
            let type_bit = match heap.heap_type {
                DescriptorHeapType::CbvSrvUav => 0b01,
                DescriptorHeapType::Sampler => 0b10,
            };
            if seen_types & type_bit != 0 {
                return Err(GraphicsError::InvalidDescriptor);
            }
            seen_types |= type_bit;
        }
        if !cl.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        cl.commands.push(GraphicsCommand::SetDescriptorHeaps {
            heaps: heaps.to_vec(),
        });
        Ok(())
    }

    /// Record `SetGraphicsRootSignature`.
    pub fn cmd_set_graphics_root_signature(
        &mut self,
        list: GraphicsHandle,
        root_signature: GraphicsHandle,
    ) -> Result<(), GraphicsError> {
        let signature_device = self
            .root_signatures
            .get(&root_signature)
            .ok_or(GraphicsError::InvalidDescriptor)?
            .device;

        let cl = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if signature_device != cl.device {
            return Err(GraphicsError::Unsupported(
                "root signature belongs to another device",
            ));
        }
        if !cl.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        cl.commands
            .push(GraphicsCommand::SetGraphicsRootSignature { root_signature });
        Ok(())
    }

    /// Record `SetGraphicsRootConstantBufferView`.
    pub fn cmd_set_graphics_root_constant_buffer_view(
        &mut self,
        list: GraphicsHandle,
        root_parameter_index: u32,
        buffer_location: u64,
    ) -> Result<(), GraphicsError> {
        self.recording_list(list)?.commands.push(
            GraphicsCommand::SetGraphicsRootConstantBufferView {
                root_parameter_index,
                buffer_location,
            },
        );
        Ok(())
    }

    /// Record `SetGraphicsRootShaderResourceView`.
    pub fn cmd_set_graphics_root_shader_resource_view(
        &mut self,
        list: GraphicsHandle,
        root_parameter_index: u32,
        buffer_location: u64,
    ) -> Result<(), GraphicsError> {
        self.recording_list(list)?.commands.push(
            GraphicsCommand::SetGraphicsRootShaderResourceView {
                root_parameter_index,
                buffer_location,
            },
        );
        Ok(())
    }

    /// Record `SetGraphicsRootDescriptorTable`. When the list executes, the
    /// command checks the base against the bound root signature and the bound
    /// heap of the table's type. A draw then reads the descriptor it names.
    pub fn cmd_set_graphics_root_descriptor_table(
        &mut self,
        list: GraphicsHandle,
        root_parameter_index: u32,
        base: GpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        self.recording_list(list)?
            .commands
            .push(GraphicsCommand::SetGraphicsRootDescriptorTable {
                root_parameter_index,
                base,
            });
        Ok(())
    }

    /// Record `SetGraphicsRoot32BitConstant` / `SetGraphicsRoot32BitConstants`.
    pub fn cmd_set_graphics_root_32bit_constants(
        &mut self,
        list: GraphicsHandle,
        root_parameter_index: u32,
        dest_offset: u32,
        values: &[u32],
    ) -> Result<(), GraphicsError> {
        if values.is_empty() || values.len() > 64 {
            return Err(GraphicsError::InvalidDescriptor);
        }
        self.recording_list(list)?
            .commands
            .push(GraphicsCommand::SetGraphicsRoot32BitConstants {
                root_parameter_index,
                dest_offset,
                values: values.to_vec(),
            });
        Ok(())
    }

    /// Record a buffer-to-texture mip upload (`CopyTextureRegion` subset).
    pub fn cmd_copy_buffer_to_texture_mip(
        &mut self,
        list: GraphicsHandle,
        dst: GraphicsHandle,
        dst_mip: u32,
        src: GraphicsHandle,
        src_offset: u64,
        row_pitch: u32,
    ) -> Result<(), GraphicsError> {
        let cl = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !cl.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        let list_device = cl.device;
        let dst_res = self
            .resources
            .get(&dst)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        let src_res = self
            .resources
            .get(&src)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if dst_res.device != list_device || src_res.device != list_device {
            return Err(GraphicsError::Unsupported(
                "copy texture resource belongs to another device",
            ));
        }
        if dst_res.desc.dimension != ResourceDimension::Texture2D
            || src_res.desc.dimension != ResourceDimension::Buffer
            || dst_mip >= u32::from(dst_res.desc.mip_levels)
            || dst_res.texture_format.is_none()
            || row_pitch == 0
        {
            return Err(GraphicsError::Unsupported("invalid copy texture region"));
        }
        cl.commands.push(GraphicsCommand::CopyBufferToTextureMip {
            dst,
            dst_mip,
            src,
            src_offset,
            row_pitch,
        });
        Ok(())
    }

    /// Close command list.
    pub fn close_command_list(&mut self, list: GraphicsHandle) -> Result<(), GraphicsError> {
        let cmd_list = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if !cmd_list.is_recording {
            return Err(GraphicsError::CommandListAlreadyClosed);
        }
        cmd_list.is_recording = false;
        if std::env::var_os("XENORA_GRAPHICS_TRACE").is_some() {
            eprintln!(
                "[graphics-record] close list={list:?} teb={:#x}",
                crate::imports::current_teb()
            );
        }
        Ok(())
    }

    /// Reset command list with an allocator.
    ///
    /// The allocator must exist, belong to the list's device and have the
    /// list's type. The list adopts the allocator, clears its commands and
    /// returns to recording. A reset abandons any submission that failed
    /// before retirement.
    pub(crate) fn phoenix_v29_reset_closed_list(
        &mut self,
        list: GraphicsHandle,
        allocator: GraphicsHandle,
    ) -> Result<(), GraphicsError> {
        let l = self
            .command_lists
            .get(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if l.is_recording {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        if self
            .queues
            .values()
            .any(|q| q.in_flight.iter().any(|sub| sub.list == list))
        {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        self.reset_command_list(list, allocator)
    }
    pub fn reset_command_list(
        &mut self,
        list: GraphicsHandle,
        allocator: GraphicsHandle,
    ) -> Result<(), GraphicsError> {
        if self.signal_failed_for(list) {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        if self.queues.values().any(|q| {
            q.phoenix_v33_jobs
                .iter()
                .any(|j| matches!(j,PhoenixV33Job::List{list:l,..} if *l==list))
        }) {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        if self.phoenix_v36_references_list(list) {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        let alloc = self
            .allocators
            .get(&allocator)
            .ok_or(GraphicsError::InvalidAllocatorHandle)?;
        let (alloc_device, alloc_type) = (alloc.device, alloc.list_type);
        let cmd_list = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if cmd_list.device != alloc_device {
            return Err(GraphicsError::Unsupported(
                "command allocator belongs to another device",
            ));
        }
        if cmd_list.list_type != alloc_type {
            return Err(GraphicsError::Unsupported(
                "command allocator has a different list type",
            ));
        }
        cmd_list.allocator = allocator;
        cmd_list.commands.clear();
        cmd_list.is_recording = true;
        self.recording_owner_teb = Some(crate::imports::current_teb());
        if std::env::var_os("XENORA_GRAPHICS_TRACE").is_some() {
            eprintln!(
                "[graphics-record] reset list={list:?} teb={:#x}",
                crate::imports::current_teb()
            );
        }
        // The allocator now backs a recording list until it is reset.
        if let Some(alloc) = self.allocators.get_mut(&allocator) {
            alloc.is_reset = false;
        }
        // A reset abandons any submission that failed before retirement. The
        // synchronous executor cannot have left Native Metal work unaccounted
        // for: every backend call it made returned before the error. Its
        // in-flight attribution is therefore safe to drop with the commands.
        for queue in self.queues.values_mut() {
            queue.sent_lists.remove(&list);
            queue.in_flight.retain(|submission| submission.list != list);
        }
        self.reap_released_back_buffers();
        Ok(())
    }

    /// Reset a command allocator (`ID3D12CommandAllocator::Reset`).
    ///
    /// Every command list that uses the allocator must be closed, and no
    /// submission that names one of them may still be in flight. Resetting
    /// marks the allocator reusable; it does not touch recorded commands.
    pub fn reset_command_allocator(
        &mut self,
        allocator: GraphicsHandle,
    ) -> Result<(), GraphicsError> {
        if !self.allocators.contains_key(&allocator) {
            return Err(GraphicsError::InvalidAllocatorHandle);
        }
        let busy = self.command_lists.values().any(|list| {
            list.allocator == allocator
                && (list.is_recording
                    || self.signal_failed_for(list.handle)
                    || self.queues.values().any(|queue| {
                        queue
                            .in_flight
                            .iter()
                            .any(|submission| submission.list == list.handle)
                    })
                    || self.phoenix_v36_references_list(list.handle))
        });
        if busy {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        if let Some(alloc) = self.allocators.get_mut(&allocator) {
            alloc.is_reset = true;
        }
        Ok(())
    }
}

#[cfg(test)]
mod barrier_coalescing_tests {
    use super::*;

    #[test]
    fn consecutive_duplicate_barrier_collapse() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let res = g
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Buffer,
                    width: 256,
                    height: 1,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: false,
                },
                ResourceStates::COMMON,
                None,
            )
            .unwrap();
        let alloc = g
            .create_command_allocator(device, CommandListType::Direct)
            .unwrap();
        let list = g
            .create_command_list(device, alloc, CommandListType::Direct)
            .unwrap();
        let recorded = |g: &GraphicsContext| g.command_lists[&list].commands.len();

        // Exact consecutive duplicate: one record.
        g.cmd_resource_barrier(list, res, ResourceStates::COMMON, ResourceStates::COPY_DEST)
            .unwrap();
        g.cmd_resource_barrier(list, res, ResourceStates::COMMON, ResourceStates::COPY_DEST)
            .unwrap();
        assert_eq!(recorded(&g), 1);

        // Different after-state: kept.
        g.cmd_resource_barrier(
            list,
            res,
            ResourceStates::COMMON,
            ResourceStates::RENDER_TARGET,
        )
        .unwrap();
        assert_eq!(recorded(&g), 2);

        // Non-consecutive duplicate (draw intervenes): kept both times.
        g.cmd_draw_instanced(list, 3, 1, 0, 0).unwrap();
        g.cmd_resource_barrier(
            list,
            res,
            ResourceStates::COMMON,
            ResourceStates::RENDER_TARGET,
        )
        .unwrap();
        assert_eq!(recorded(&g), 4);

        // UAV barrier: exact consecutive duplicates collapse, scoped and
        // global (`None`) alike.
        g.cmd_uav_barrier(list, Some(res)).unwrap();
        g.cmd_uav_barrier(list, Some(res)).unwrap();
        assert_eq!(recorded(&g), 5);
        g.cmd_uav_barrier(list, None).unwrap();
        g.cmd_uav_barrier(list, None).unwrap();
        assert_eq!(recorded(&g), 6);

        // No global-to-scoped subsumption: scoped after global is kept.
        g.cmd_uav_barrier(list, Some(res)).unwrap();
        assert_eq!(recorded(&g), 7);
        assert!(matches!(
            g.command_lists[&list].commands.last(),
            Some(GraphicsCommand::UavBarrier {
                resource: Some(named),
            }) if *named == res
        ));
    }
}

#[cfg(test)]
mod dispatch_recording_tests {
    use super::*;

    fn insert_pipeline(g: &mut GraphicsContext, device: GraphicsHandle) -> GraphicsHandle {
        let handle = g.allocate_handle();
        g.rdna2_pipelines.insert(
            handle,
            Rdna2PipelineEntry {
                phoenix_v44: None,
                phoenix_v36_graphics: None,
                phoenix_v27_roots: None,
                device,
                compiled: None,
                abi: None,
            },
        );
        g.bump_rdna2_pipelines_version();
        handle
    }

    fn setup(
        g: &mut GraphicsContext,
    ) -> (
        GraphicsHandle,
        GraphicsHandle,
        GraphicsHandle,
        GraphicsHandle,
    ) {
        let device = g.create_device().unwrap();
        let other_device = g.create_device().unwrap();
        let pipeline = insert_pipeline(g, device);
        let foreign_pipeline = insert_pipeline(g, other_device);
        let alloc = g
            .create_command_allocator(device, CommandListType::Direct)
            .unwrap();
        let list = g
            .create_command_list(device, alloc, CommandListType::Direct)
            .unwrap();
        (list, pipeline, foreign_pipeline, device)
    }

    #[test]
    fn dispatch_records_pipeline_and_group_counts_verbatim() {
        let mut g = GraphicsContext::new();
        let (list, pipeline, _, _) = setup(&mut g);
        g.cmd_dispatch(list, pipeline, 2, 3, 4).unwrap();
        assert_eq!(g.command_lists[&list].commands.len(), 1);
        assert!(matches!(
            g.command_lists[&list].commands.last(),
            Some(GraphicsCommand::Dispatch {
                pipeline: named,
                group_count_x: 2,
                group_count_y: 3,
                group_count_z: 4,
            }) if *named == pipeline
        ));

        // Zero counts are recorded verbatim, like the draws' unchecked
        // counts; the execution arm treats a zero-group dispatch as a
        // no-op (not a counted drop).
        g.cmd_dispatch(list, pipeline, 0, 1, 1).unwrap();
        assert_eq!(g.command_lists[&list].commands.len(), 2);
        assert!(matches!(
            g.command_lists[&list].commands.last(),
            Some(GraphicsCommand::Dispatch {
                group_count_x: 0,
                group_count_y: 1,
                group_count_z: 1,
                ..
            })
        ));
    }

    #[test]
    fn dispatch_rejects_unknown_pipeline_and_foreign_device() {
        let mut g = GraphicsContext::new();
        let (list, _, foreign_pipeline, _) = setup(&mut g);
        let unknown = GraphicsHandle {
            id: 1 << 30,
            generation: 7,
        };
        assert_eq!(
            g.cmd_dispatch(list, unknown, 1, 1, 1),
            Err(GraphicsError::InvalidDescriptor)
        );
        assert_eq!(
            g.cmd_dispatch(list, foreign_pipeline, 1, 1, 1),
            Err(GraphicsError::Unsupported(
                "pipeline belongs to another device"
            ))
        );
        assert!(g.command_lists[&list].commands.is_empty());
    }

    #[test]
    fn dispatch_rejects_unknown_and_closed_lists() {
        let mut g = GraphicsContext::new();
        let (list, pipeline, _, _) = setup(&mut g);
        let unknown_list = GraphicsHandle {
            id: 1 << 30,
            generation: 9,
        };
        assert_eq!(
            g.cmd_dispatch(unknown_list, pipeline, 1, 1, 1),
            Err(GraphicsError::InvalidCommandListHandle)
        );
        assert_eq!(g.command_lists[&list].commands.len(), 0);

        g.close_command_list(list).unwrap();
        assert_eq!(
            g.cmd_dispatch(list, pipeline, 1, 1, 1),
            Err(GraphicsError::CommandListNotRecording)
        );
        assert!(g.command_lists[&list].commands.is_empty());
    }

    #[test]
    fn bound_dispatch_records_pipeline_and_verbatim_counts() {
        // The guest `ListDispatch` shape: counts only, pipeline from
        // the last recorded pipeline bind on the list.
        let mut g = GraphicsContext::new();
        let (list, pipeline, _, _) = setup(&mut g);
        g.cmd_set_pipeline_state(list, pipeline).unwrap();
        assert_eq!(
            g.cmd_dispatch_with_bound_pipeline(list, 129_600, 1, 1),
            Ok(BoundDispatchOutcome::Recorded)
        );
        assert_eq!(g.command_lists[&list].commands.len(), 2);
        assert!(matches!(
            g.command_lists[&list].commands.last(),
            Some(GraphicsCommand::Dispatch {
                pipeline: named,
                group_count_x: 129_600,
                group_count_y: 1,
                group_count_z: 1,
            }) if *named == pipeline
        ));
    }

    #[test]
    fn unbound_dispatch_is_counted_drop_not_error_and_records_nothing() {
        let mut g = GraphicsContext::new();
        let (list, pipeline, _, _) = setup(&mut g);
        let before = GraphicsContext::dropped_unbound_compute_dispatch_count();
        let groups_before = GraphicsContext::dropped_unbound_compute_group_count();

        // No pipeline bound: success (no fault), nothing recorded,
        // counted once with its 2*3*4 requested groups.
        assert_eq!(
            g.cmd_dispatch_with_bound_pipeline(list, 2, 3, 4),
            Ok(BoundDispatchOutcome::Unbound)
        );
        assert!(g.command_lists[&list].commands.is_empty());
        assert_eq!(
            GraphicsContext::dropped_unbound_compute_dispatch_count(),
            before + 1
        );
        assert_eq!(
            GraphicsContext::dropped_unbound_compute_group_count(),
            groups_before + 24
        );

        // Zero groups asks for no work: still unbound, not counted.
        assert_eq!(
            g.cmd_dispatch_with_bound_pipeline(list, 0, 1, 1),
            Ok(BoundDispatchOutcome::Unbound)
        );
        assert_eq!(
            GraphicsContext::dropped_unbound_compute_dispatch_count(),
            before + 1
        );

        // A provisioned-DXIL bind as the latest pipeline bind names no
        // Rdna2 pipeline, so an earlier Rdna2 bind does not revive it.
        g.cmd_set_pipeline_state(list, pipeline).unwrap();
        g.command_lists
            .get_mut(&list)
            .unwrap()
            .commands
            .push(GraphicsCommand::SetProvisionedDxilPipeline { id: 0 });
        let recorded = g.command_lists[&list].commands.len();
        assert_eq!(
            g.cmd_dispatch_with_bound_pipeline(list, 1, 1, 1),
            Ok(BoundDispatchOutcome::Unbound)
        );
        assert_eq!(g.command_lists[&list].commands.len(), recorded);

        // Unknown and closed lists keep the cmd_dispatch errors.
        assert_eq!(
            g.cmd_dispatch_with_bound_pipeline(GraphicsHandle::NULL, 1, 1, 1),
            Err(GraphicsError::InvalidCommandListHandle)
        );
        g.close_command_list(list).unwrap();
        assert_eq!(
            g.cmd_dispatch_with_bound_pipeline(list, 1, 1, 1),
            Err(GraphicsError::CommandListNotRecording)
        );
    }
}

#[cfg(test)]
mod execute_indirect_recording_tests {
    use super::*;

    fn buffer(g: &mut GraphicsContext, device: GraphicsHandle) -> GraphicsHandle {
        g.create_committed_resource(
            device,
            ResourceDesc {
                dimension: ResourceDimension::Buffer,
                width: 4096,
                height: 1,
                depth_or_array_size: 1,
                mip_levels: 1,
                format_rgba8: false,
            },
            ResourceStates::COMMON,
            None,
        )
        .unwrap()
    }

    fn setup(g: &mut GraphicsContext) -> (GraphicsHandle, GraphicsHandle) {
        let device = g.create_device().unwrap();
        let pipeline = g.allocate_handle();
        g.rdna2_pipelines.insert(
            pipeline,
            Rdna2PipelineEntry {
                phoenix_v44: None,
                phoenix_v36_graphics: None,
                phoenix_v27_roots: None,
                device,
                compiled: None,
                abi: None,
            },
        );
        g.bump_rdna2_pipelines_version();
        let alloc = g
            .create_command_allocator(device, CommandListType::Direct)
            .unwrap();
        let list = g
            .create_command_list(device, alloc, CommandListType::Direct)
            .unwrap();
        (list, pipeline)
    }

    #[test]
    fn execute_indirect_records_verbatim_with_bound_snapshot() {
        let mut g = GraphicsContext::new();
        let (list, pipeline) = setup(&mut g);
        let device = g.command_lists[&list].device;
        let args = buffer(&mut g, device);
        let count = buffer(&mut g, device);
        g.cmd_set_pipeline_state(list, pipeline).unwrap();
        g.cmd_execute_indirect(list, [20, 1, 0], 7, args, 32, Some((count, 8)), 0)
            .unwrap();
        assert!(matches!(
            g.command_lists[&list].commands.last(),
            Some(GraphicsCommand::ExecuteIndirect {
                signature: [20, 1, 0],
                max_count: 7,
                arg_buffer,
                arg_offset: 32,
                count_buffer: Some((count_buffer, 8)),
                flags: 0,
                bound_pipeline_snapshot: Some(snapshot),
            }) if *arg_buffer == args && *count_buffer == count && *snapshot == pipeline
        ));

        // No pipeline bound yet on a fresh list: snapshot is None, the
        // call still records (execution counted-drops it loudly).
        let mut g2 = GraphicsContext::new();
        let (list2, _) = setup(&mut g2);
        let device2 = g2.command_lists[&list2].device;
        let args2 = buffer(&mut g2, device2);
        g2.cmd_execute_indirect(list2, [12, 105, 0], 3, args2, 0, None, 5)
            .unwrap();
        assert!(matches!(
            g2.command_lists[&list2].commands.last(),
            Some(GraphicsCommand::ExecuteIndirect {
                signature: [12, 105, 0],
                flags: 5,
                bound_pipeline_snapshot: None,
                ..
            })
        ));
    }

    #[test]
    fn execute_indirect_rejects_unadmitted_shapes() {
        let mut g = GraphicsContext::new();
        let (list, _) = setup(&mut g);
        let device = g.command_lists[&list].device;
        let args = buffer(&mut g, device);
        // Unknown kind (multi-arg layouts have no in-tree record layout).
        assert!(
            g.cmd_execute_indirect(list, [16, 99, 0], 1, args, 0, None, 0)
                .is_err()
        );
        // Stride below the kind's record size.
        assert!(
            g.cmd_execute_indirect(list, [12, 0, 0], 1, args, 0, None, 0)
                .is_err()
        );
        // Unknown arg buffer.
        assert!(g
            .cmd_execute_indirect(list, [16, 0, 0], 1, GraphicsHandle::NULL, 0, None, 0)
            .is_err());
        assert!(g.command_lists[&list].commands.is_empty());
        g.close_command_list(list).unwrap();
        assert_eq!(
            g.cmd_execute_indirect(list, [16, 0, 0], 1, args, 0, None, 0),
            Err(GraphicsError::CommandListNotRecording)
        );
    }
}

// === PHOENIX-COMPUTE-SPLIT REGION (tests) ===
#[cfg(test)]
mod compute_dispatch_split_tests {
    use super::*;

    fn xs(parts: &[ComputeDispatchPart; COMPUTE_DISPATCH_MAX_PARTS]) -> [u32; 4] {
        std::array::from_fn(|i| parts[i].groups[0])
    }

    #[test]
    fn frame_statistics_2160p_dispatch_splits_129600() {
        // CS_TemporalResolve2_Opaque_FrameStatistics (71883e40620a567a):
        // 129,600 groups in x at 2160p, one in y and z.
        let parts = split_compute_dispatch(129_600, 1, 1);
        assert_eq!(xs(&parts), [65_535, 64_065, 0, 0]);
        assert_eq!(
            std::array::from_fn::<u32, 4, _>(|i| parts[i].group_base_x),
            [0, 65_535, 131_070, 196_605]
        );
        assert!(
            parts
                .iter()
                .all(|part| part.groups[1] == 1 && part.groups[2] == 1)
        );
        assert_eq!(xs(&parts).iter().sum::<u32>(), 129_600);
    }

    #[test]
    fn split_boundaries_and_garbage_guard() {
        let part = COMPUTE_DISPATCH_PART_MAX_GROUPS_X;
        // Around the first part boundary and the most the parts hold
        // (4 * 65,535 = 262,140): every group runs exactly once.
        for given in [0, 1, part, part + 1, 131_070, 262_140] {
            let parts = split_compute_dispatch(given, 1, 1);
            assert_eq!(xs(&parts).iter().sum::<u32>(), given, "given={given}");
            assert!(xs(&parts).iter().all(|&x| x <= part), "given={given}");
        }
        // Past what the parts hold, or a garbage all-ones record: only
        // the first clamped part runs (the larp clamp's behaviour),
        // never an unbounded expansion.
        for given in [262_141, u32::MAX] {
            let parts = split_compute_dispatch(given, 1, 1);
            assert_eq!(xs(&parts), [part, 0, 0, 0], "given={given}");
        }
    }

    #[test]
    fn non_one_dimensional_and_over_budget_dispatches_do_not_split() {
        // y or z above 1: not split-eligible, first clamped part only.
        let parts = split_compute_dispatch(129_600, 2, 1);
        assert_eq!(parts[0].groups, [65_535, 2, 1]);
        assert!(xs(&parts)[1..].iter().all(|&x| x == 0));

        let parts = split_compute_dispatch(129_600, 1, 2);
        assert_eq!(parts[0].groups, [65_535, 1, 2]);
        assert!(xs(&parts)[1..].iter().all(|&x| x == 0));

        // Clamped x*y over the 2^20 group budget: runs nothing.
        let parts = split_compute_dispatch(65_535, 65_535, 1);
        assert!(
            parts
                .iter()
                .all(|part| part.groups == [0, 0, 0] && part.group_base_x == 0)
        );
    }

    #[test]
    fn cmd_dispatch_records_unsplit_counts() {
        // Supersedes `cmd_dispatch_fails_closed_and_records_nothing`, which
        // predated the `GraphicsCommand::Dispatch` variant: recording now
        // stores the guest counts verbatim (the 129,600-group x at 2160p
        // included, unsplit). Splitting stays the future executor's job,
        // via `split_compute_dispatch` (covered by the tests above).
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let pipeline = g.allocate_handle();
        g.rdna2_pipelines.insert(
            pipeline,
            Rdna2PipelineEntry {
                phoenix_v44: None,
                phoenix_v36_graphics: None,
                phoenix_v27_roots: None,
                device,
                compiled: None,
                abi: None,
            },
        );
        g.bump_rdna2_pipelines_version();
        let alloc = g
            .create_command_allocator(device, CommandListType::Direct)
            .unwrap();
        let list = g
            .create_command_list(device, alloc, CommandListType::Direct)
            .unwrap();

        // Unknown list: the usual validation error.
        assert_eq!(
            g.cmd_dispatch(GraphicsHandle::NULL, pipeline, 129_600, 1, 1),
            Err(GraphicsError::InvalidCommandListHandle)
        );

        g.cmd_dispatch(list, pipeline, 129_600, 1, 1).unwrap();
        assert!(matches!(
            g.command_lists[&list].commands.last(),
            Some(GraphicsCommand::Dispatch {
                pipeline: named,
                group_count_x: 129_600,
                group_count_y: 1,
                group_count_z: 1,
            }) if *named == pipeline
        ));

        // Closed list: the usual not-recording error, nothing more recorded.
        g.close_command_list(list).unwrap();
        assert_eq!(
            g.cmd_dispatch(list, pipeline, 129_600, 1, 1),
            Err(GraphicsError::CommandListNotRecording)
        );
        assert_eq!(g.command_lists[&list].commands.len(), 1);
    }

    #[test]
    fn dispatchx_thread_dimensions_convert_by_ceiling_division() {
        // Hand-derived: 100 threads at 32 threads/group needs
        // ceil(100/32) = 4 groups (3 full groups cover 96 threads, the
        // 4th runs the tail); 1 thread needs 1 group on each other axis.
        assert_eq!(
            console_dispatchx_groups(
                [100, 1, 1],
                CONSOLE_DISPATCHX_USE_THREAD_DIMENSIONS,
                Some([32, 32, 32]),
            ),
            Some([4, 1, 1])
        );
        // Exact multiples convert exactly; zero threads stay zero groups.
        assert_eq!(
            console_dispatchx_groups(
                [64, 0, 33],
                CONSOLE_DISPATCHX_USE_THREAD_DIMENSIONS,
                Some([32, 32, 32]),
            ),
            Some([2, 0, 2])
        );
        // Without the flag the dimensions are already group counts,
        // verbatim, and numthreads is not consulted.
        assert_eq!(
            console_dispatchx_groups([100, 1, 1], 0, None),
            Some([100, 1, 1])
        );
        // With the flag, unknown numthreads fails closed, as does a zero
        // numthreads axis: the caller must not record the dispatch.
        assert_eq!(
            console_dispatchx_groups(
                [100, 1, 1],
                CONSOLE_DISPATCHX_USE_THREAD_DIMENSIONS,
                None,
            ),
            None
        );
        assert_eq!(
            console_dispatchx_groups(
                [100, 1, 1],
                CONSOLE_DISPATCHX_USE_THREAD_DIMENSIONS,
                Some([32, 0, 32]),
            ),
            None
        );
        // A converted result is an ordinary group count afterwards: a
        // 129,600-group result lands in the same split arithmetic
        // `cmd_dispatch` records verbatim (4 * 32,400 threads at 32 per
        // group is the 129,600-group shape from the tests above).
        let groups = console_dispatchx_groups(
            [4_147_200, 32, 32],
            CONSOLE_DISPATCHX_USE_THREAD_DIMENSIONS,
            Some([32, 32, 32]),
        )
        .unwrap();
        assert_eq!(groups, [129_600, 1, 1]);
        let parts = split_compute_dispatch(groups[0], groups[1], groups[2]);
        assert_eq!(xs(&parts)[..2], [65_535, 64_065]);
    }
}
// === END PHOENIX-COMPUTE-SPLIT REGION (tests) ===

#[cfg(test)]
mod depth_bounds_tests {
    use super::*;

    fn recording_list() -> (GraphicsContext, GraphicsHandle) {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let alloc = g
            .create_command_allocator(device, CommandListType::Direct)
            .unwrap();
        let list = g
            .create_command_list(device, alloc, CommandListType::Direct)
            .unwrap();
        (g, list)
    }

    #[test]
    fn depth_bounds_recorded_and_duplicate_coalesced() {
        let (mut g, list) = recording_list();
        g.cmd_set_depth_bounds(list, 0.25, 0.75).unwrap();
        // Consecutive exact duplicate: still one record.
        g.cmd_set_depth_bounds(list, 0.25, 0.75).unwrap();
        g.cmd_set_depth_bounds(list, 0.0, 1.0).unwrap();
        let commands = &g.command_lists[&list].commands;
        assert_eq!(commands.len(), 2);
        assert!(matches!(
            &commands[0],
            GraphicsCommand::PhoenixV374DepthBounds { min, max }
                if *min == 0.25 && *max == 0.75
        ));
        assert!(matches!(
            &commands[1],
            GraphicsCommand::PhoenixV374DepthBounds { min, max }
                if *min == 0.0 && *max == 1.0
        ));
    }

    #[test]
    fn depth_bounds_reject_inverted_nonfinite_and_closed_list() {
        let (mut g, list) = recording_list();
        assert_eq!(
            g.cmd_set_depth_bounds(list, 0.75, 0.25),
            Err(GraphicsError::InvalidDescriptor)
        );
        assert_eq!(
            g.cmd_set_depth_bounds(list, f32::NAN, 1.0),
            Err(GraphicsError::InvalidDescriptor)
        );
        assert_eq!(
            g.cmd_set_depth_bounds(list, 0.0, f32::INFINITY),
            Err(GraphicsError::InvalidDescriptor)
        );
        assert_eq!(
            g.cmd_set_depth_bounds(GraphicsHandle::NULL, 0.0, 1.0),
            Err(GraphicsError::InvalidCommandListHandle)
        );
        assert!(g.command_lists[&list].commands.is_empty());
        g.close_command_list(list).unwrap();
        assert_eq!(
            g.cmd_set_depth_bounds(list, 0.25, 0.75),
            Err(GraphicsError::CommandListNotRecording)
        );
    }

    #[test]
    fn depth_bounds_predicate_gates_incoming_depth() {
        assert!(depth_bounds_restricts(0.25, 0.75));
        assert!(!depth_bounds_restricts(0.0, 1.0));
        assert!(depth_bounds_allows_fragment(0.25, 0.75, 0.25));
        assert!(depth_bounds_allows_fragment(0.25, 0.75, 0.5));
        assert!(depth_bounds_allows_fragment(0.25, 0.75, 0.75));
        assert!(!depth_bounds_allows_fragment(0.25, 0.75, 0.24));
        assert!(!depth_bounds_allows_fragment(0.25, 0.75, 0.76));
        assert!(!depth_bounds_allows_fragment(0.25, 0.75, f32::NAN));
        assert!(!depth_bounds_allows_fragment(f32::NAN, 0.75, 0.5));
        assert!(depth_bounds_allows_fragment(0.0, 1.0, 1.0));
    }
}
