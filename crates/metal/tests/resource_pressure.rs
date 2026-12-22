// SPDX-License-Identifier: GPL-3.0-or-later

//! Resource pressure and cancellation tests.
//!
//! These tests model the lifetime rule every Metal resource must obey:
//! a resource stays valid until its *final* consumer (a queued command
//! buffer, a presentation packet, an asynchronous ticket) has completed,
//! and is then reclaimed exactly once. The bookkeeping under test is the
//! CPU-side one: a generation-stamped reference table driven by fence
//! completion, plus the real CPU-testable seams in this crate:
//!
//! * [`xenora_metal::timeline::FenceEpochChain`] plans the completion
//!   signal a dropped presentation packet waits on.
//! * [`xenora_metal::presentation`] validates resize extents and computes
//!   drawable and letterbox geometry for a resize burst.
//! * [`xenora_metal::encoder_status`] parses a failed command buffer report.
//! * [`xenora_metal::resource_state_encoder`] refuses out-of-range sparse
//!   mappings and bounds one encoder's operation log; a refused mapping
//!   must leave the texture's mapping state untouched.
//!
//! The GPU-dependent cases are `#[ignore]`d at the bottom of this file
//! because they need a native Metal device; the exact command is in each
//! ignore reason. Everything else is CPU-only.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use xenora_metal::encoder_status::{
    CommandBufferFailure, EncoderExecutionState, EncoderStatus, ReportLimits, failure_summary,
};
use xenora_metal::presentation::{
    MAX_PRESENT_DIMENSION, PresentationPreset, PresentationResolution, fit_aspect_rect,
    retina_drawable_extent,
};
use xenora_metal::resource_state_encoder::{
    MAX_ENCODER_OPERATIONS, MAX_SPARSE_TEXTURE_LAYERS, PixelRegion, ResourceStateLog,
    ResourceStateOp, SparseMappingMode, SparseTextureDesc, SparseTextureSet, SparseTextureState,
    TextureCompatibility, TileExtent,
};
use xenora_metal::timeline::{FenceEpochChain, TimelineSharedEvent};

/// Frames the presenter may keep in flight (`MAX_PRESENT_FRAMES_IN_FLIGHT`
/// is three; the default flight limit is two). The model uses three.
const FLIGHT_LIMIT: usize = 3;

// ---------------------------------------------------------------------------
// CPU-side lifetime model
// ---------------------------------------------------------------------------

/// A checked handle: the slot index plus the generation that issued it.
/// A handle from an older generation of the same slot must be refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Handle {
    slot: usize,
    generation: u64,
}

#[derive(Debug, Default)]
struct Slot {
    generation: u64,
    live: bool,
    /// Outstanding references: the host handle plus one per queued consumer.
    refs: usize,
    /// Fence value after which no queued consumer may still read the resource.
    retire_at: Option<u64>,
    kind: &'static str,
}

/// Reference table with generation checks and exactly-once reclamation.
///
/// A resource is reclaimed when its reference count reaches zero *and* every
/// fence it was retired behind has completed. Releasing it earlier is a
/// lifetime violation (the use-after-free case), recorded rather than
/// silently ignored. Reusing a slot bumps its generation, so a stale handle
/// can never touch the new resource.
#[derive(Debug, Default)]
struct PressureTable {
    slots: Vec<Slot>,
    /// Consumers released when their fence completes, keyed by fence value.
    queued: BTreeMap<u64, Vec<Handle>>,
    /// Highest completed fence value (timeline watermarks are monotonic).
    completed: u64,
    allocations: u64,
    retires: u64,
    reuses: u64,
    reclaims: u64,
    max_live: usize,
    violations: Vec<String>,
}

impl PressureTable {
    fn allocate(&mut self, kind: &'static str) -> Handle {
        let index = match self.slots.iter().position(|slot| !slot.live) {
            Some(index) => index,
            None => {
                self.slots.push(Slot::default());
                self.slots.len() - 1
            }
        };
        let generation;
        {
            let slot = &mut self.slots[index];
            assert!(
                slot.retire_at.is_none(),
                "slot {index} is reused while still retired, before reclamation"
            );
            if slot.generation > 0 {
                self.reuses += 1;
            }
            slot.generation += 1;
            slot.live = true;
            slot.refs = 1;
            slot.retire_at = None;
            slot.kind = kind;
            generation = slot.generation;
        }
        self.allocations += 1;
        self.max_live = self.max_live.max(self.live_count());
        Handle {
            slot: index,
            generation,
        }
    }

    fn live_count(&self) -> usize {
        self.slots.iter().filter(|slot| slot.live).count()
    }

    fn is_valid(&self, handle: Handle) -> bool {
        self.slots
            .get(handle.slot)
            .is_some_and(|slot| slot.live && slot.generation == handle.generation)
    }

    fn check(&mut self, handle: Handle) -> bool {
        if self.is_valid(handle) {
            return true;
        }
        let kind = self
            .slots
            .get(handle.slot)
            .map_or("never issued", |slot| slot.kind);
        self.violations.push(format!(
            "stale handle {handle:?} ({kind}): used after reclamation or from an older generation"
        ));
        false
    }

    fn retain(&mut self, handle: Handle) -> Handle {
        assert!(self.check(handle), "retain of an invalid handle");
        self.slots[handle.slot].refs += 1;
        handle
    }

    /// A queued consumer: retains the resource and releases it at `fence`.
    fn submit(&mut self, handle: Handle, fence: u64) {
        let held = self.retain(handle);
        self.queued.entry(fence).or_default().push(held);
    }

    fn retire(&mut self, handle: Handle, fence: u64) {
        assert!(self.check(handle), "retire of an invalid handle");
        self.slots[handle.slot].retire_at = Some(fence);
        self.retires += 1;
        self.try_reclaim(handle.slot);
    }

    fn release(&mut self, handle: Handle) {
        if !self.check(handle) {
            return;
        }
        let slot = &mut self.slots[handle.slot];
        assert!(slot.refs > 0, "reference count underflow");
        slot.refs -= 1;
        if slot.refs != 0 {
            return;
        }
        match slot.retire_at {
            Some(fence) if self.completed >= fence => {}
            Some(fence) => self.violations.push(format!(
                "{} released with refs=0 before its final consumer completed (fence {fence}, completed {})",
                handle.slot, self.completed
            )),
            None => self.violations.push(format!(
                "{} released with refs=0 without ever being retired",
                handle.slot
            )),
        }
        // Reclaim even after a violation so the model terminates; the
        // verdict is FAIL either way.
        self.reclaim(handle.slot);
    }

    fn try_reclaim(&mut self, index: usize) {
        let slot = &self.slots[index];
        if slot.live
            && slot.refs == 0
            && slot.retire_at.is_some_and(|fence| fence <= self.completed)
        {
            self.reclaim(index);
        }
    }

    fn reclaim(&mut self, index: usize) {
        let slot = &mut self.slots[index];
        if !slot.live {
            return;
        }
        slot.live = false;
        slot.refs = 0;
        slot.retire_at = None;
        self.reclaims += 1;
    }

    /// Mark `fence` complete: release the consumers queued at or below it,
    /// then reclaim retired resources whose fence has now passed.
    fn complete(&mut self, fence: u64) {
        self.completed = self.completed.max(fence);
        let due: Vec<u64> = self
            .queued
            .range(..=fence)
            .map(|(value, _)| *value)
            .collect();
        for value in due {
            if let Some(handles) = self.queued.remove(&value) {
                for handle in handles {
                    self.release(handle);
                }
            }
        }
        let ready: Vec<usize> = (0..self.slots.len())
            .filter(|&index| {
                let slot = &self.slots[index];
                slot.live
                    && slot.refs == 0
                    && slot.retire_at.is_some_and(|fence| fence <= self.completed)
            })
            .collect();
        for index in ready {
            self.reclaim(index);
        }
    }

    fn assert_clean(&self, scenario: &str) {
        assert!(
            self.violations.is_empty(),
            "{scenario}: lifetime violations: {:?}",
            self.violations
        );
        assert_eq!(
            self.live_count(),
            0,
            "{scenario}: {} resources leaked",
            self.live_count()
        );
        assert_eq!(
            self.reclaims, self.allocations,
            "{scenario}: every allocation must be reclaimed exactly once"
        );
    }
}

// ---------------------------------------------------------------------------
// Table reporting
// ---------------------------------------------------------------------------

struct Row {
    scenario: &'static str,
    live: usize,
    retired: u64,
    reused: u64,
    leaked: usize,
    verdict: &'static str,
}

impl Row {
    fn from_table(scenario: &'static str, table: &PressureTable) -> Self {
        table.assert_clean(scenario);
        Self {
            scenario,
            live: table.live_count(),
            retired: table.retires,
            reused: table.reuses,
            leaked: table.live_count(),
            verdict: "PASS",
        }
    }
}

fn print_table(rows: &[Row]) {
    println!(
        "{:<46} | {:>14} | {:>7} | {:>6} | {:>6} | {}",
        "scenario", "resources live", "retired", "reused", "leaked", "verdict"
    );
    for row in rows {
        println!(
            "{:<46} | {:>14} | {:>7} | {:>6} | {:>6} | {}",
            row.scenario, row.live, row.retired, row.reused, row.leaked, row.verdict
        );
    }
}

// ---------------------------------------------------------------------------
// Scenario 1: window resize loop
// ---------------------------------------------------------------------------

fn resize_loop() -> Row {
    let mut table = PressureTable::default();
    let mut pending: Vec<u64> = Vec::new();
    let mut fence = 0u64;

    for step in 0..600 {
        // A resize burst alternates presets and odd custom extents.
        let resolution = match step % 3 {
            0 => PresentationResolution::Preset(PresentationPreset::P1080),
            1 => PresentationResolution::Preset(PresentationPreset::P1440),
            _ => PresentationResolution::Custom {
                width: 640 + (step % 17) * 32,
                height: 360 + (step % 13) * 18,
            },
        };
        resolution.validate().expect("resize extent is valid");
        let (width, height) = resolution.extent();
        // Cocoa points at 2x backing, clipped to the drawable bound.
        let (drawable_w, drawable_h) =
            retina_drawable_extent(width as f64 / 2.0, height as f64 / 2.0, 2.0);
        assert!(drawable_w > 0 && drawable_h > 0);
        assert!(drawable_w <= MAX_PRESENT_DIMENSION && drawable_h <= MAX_PRESENT_DIMENSION);
        let (x, y, fitted_w, fitted_h) = fit_aspect_rect(drawable_w, drawable_h, 16, 9);
        assert!(x + fitted_w <= drawable_w && y + fitted_h <= drawable_h);

        // The resize commits a new ring and retires the old one after the
        // frame that last used it.
        let ring = table.allocate("present-ring");
        fence += 1;
        table.submit(ring, fence);
        table.retire(ring, fence);
        table.release(ring);
        pending.push(fence);

        // Bounded frames in flight: drain the oldest before growing past
        // the limit.
        if pending.len() > FLIGHT_LIMIT {
            let done = pending.remove(0);
            table.complete(done);
        }
        assert!(
            table.live_count() <= FLIGHT_LIMIT + 1,
            "resize burst kept {} resources live",
            table.live_count()
        );
    }

    for done in pending {
        table.complete(done);
    }
    assert!(table.reuses > 0, "the resize loop never exercised reuse");
    Row::from_table("window resize loop", &table)
}

// ---------------------------------------------------------------------------
// Scenario 2: repeated resolution changes, including refused ones
// ---------------------------------------------------------------------------

fn resolution_changes() -> Row {
    let mut table = PressureTable::default();
    let mut fence = 0u64;

    for step in 0..300 {
        if step % 2 == 0 {
            // Every refused resolution must allocate nothing at all.
            let bad = match step % 8 {
                0 => PresentationResolution::Custom {
                    width: 0,
                    height: 720,
                },
                2 => PresentationResolution::Custom {
                    width: MAX_PRESENT_DIMENSION + 1,
                    height: 1080,
                },
                4 => PresentationResolution::Custom {
                    width: 1920,
                    height: 0,
                },
                _ => PresentationResolution::Custom {
                    width: usize::MAX,
                    height: 1080,
                },
            };
            let before = table.allocations;
            assert!(bad.validate().is_err(), "{bad:?} must be refused");
            assert_eq!(
                table.allocations, before,
                "a refused resolution allocated a resource"
            );
            // Non-finite or negative logical extents collapse to zero, not
            // to a huge drawable.
            assert_eq!(retina_drawable_extent(f64::NAN, 720.0, 2.0), (0, 0));
            assert_eq!(retina_drawable_extent(-10.0, 720.0, 2.0), (0, 0));
            continue;
        }

        let resolution = PresentationResolution::Custom {
            width: 320 + step * 4,
            height: 180 + step * 2,
        };
        resolution.validate().expect("valid custom resolution");
        let surface = table.allocate("present-surface");
        fence += 1;
        table.submit(surface, fence);
        table.retire(surface, fence);
        table.release(surface);
        table.complete(fence);
    }

    Row::from_table("repeated resolution changes", &table)
}

// ---------------------------------------------------------------------------
// Scenario 3: dropped presentation packets
// ---------------------------------------------------------------------------

/// Stand-in shared event for fence planning, exactly as the timeline
/// module's own unit tests use. It proves planning, not GPU execution.
#[derive(Clone, Debug)]
struct FakeEvent(Arc<AtomicU64>);

impl FakeEvent {
    fn new(value: u64) -> Self {
        Self(Arc::new(AtomicU64::new(value)))
    }
}

impl TimelineSharedEvent for FakeEvent {
    fn signaled_value(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }

    fn set_signaled_value(&self, value: u64) {
        self.0.store(value, Ordering::SeqCst);
    }
}

fn dropped_packets() -> Row {
    let mut table = PressureTable::default();
    let mut chain = FenceEpochChain::new(FakeEvent::new(0), 0);

    for packet in 0..64u64 {
        let fence = packet + 1;
        let packet_resource = table.allocate("mailbox-packet");
        // The packet itself holds one reference for its queued present.
        let present = table.retain(packet_resource);
        let signals = chain
            .encode_signal(fence, || Some(FakeEvent::new(0)))
            .expect("plan the packet's completion signal");

        table.submit(packet_resource, fence);
        table.retire(packet_resource, fence);
        // The mailbox drops its handle and the packet is dropped before it
        // is ever presented. Neither may free the resource: the submitted
        // command still reads it.
        table.release(packet_resource);
        table.release(present);

        assert_eq!(
            table.live_count(),
            1,
            "submission must keep the packet alive"
        );
        assert!(!chain.wait_satisfied(fence), "fence landed too early");
        let reclaims_before = table.reclaims;

        for (event, raw) in &signals {
            event.set_signaled_value(*raw);
        }
        assert!(chain.wait_satisfied(fence));
        table.complete(fence);

        assert_eq!(
            table.reclaims,
            reclaims_before + 1,
            "reclaimed exactly once"
        );
        assert_eq!(table.live_count(), 0);
        assert!(!table.is_valid(packet_resource), "stale handle still valid");
        assert!(!table.is_valid(present), "stale handle still valid");
    }

    Row::from_table("dropped presentation packets", &table)
}

// ---------------------------------------------------------------------------
// Scenario 4: abandoned asynchronous requests
// ---------------------------------------------------------------------------

fn abandoned_async_requests() -> Row {
    let mut table = PressureTable::default();

    // A ticket abandoned while its submission is still executing.
    let fence = 7;
    let request = table.allocate("async-request");
    let ticket = table.retain(request);
    table.submit(request, fence);
    table.retire(request, fence);
    table.release(request);
    table.release(ticket);
    assert_eq!(
        table.live_count(),
        1,
        "the abandoned ticket was not the last reference"
    );
    assert_eq!(
        table.reclaims, 0,
        "reclaimed before the submission completed"
    );
    table.complete(fence);
    assert_eq!(table.reclaims, 1);
    assert_eq!(table.live_count(), 0);
    assert!(
        !table.is_valid(ticket),
        "the abandoned ticket must be stale"
    );

    // A ticket abandoned after its submission completed is the last
    // reference and reclaims immediately.
    let fence = fence + 1;
    let second = table.allocate("async-request");
    let late_ticket = table.retain(second);
    table.submit(second, fence);
    table.retire(second, fence);
    table.release(second);
    table.complete(fence);
    assert_eq!(table.live_count(), 1, "the ticket still owns the resource");
    assert_eq!(table.reclaims, 1);
    table.release(late_ticket);
    assert_eq!(table.live_count(), 0);
    assert_eq!(table.reclaims, 2);

    Row::from_table("abandoned async requests", &table)
}

// ---------------------------------------------------------------------------
// Scenario 5: failed GPU submissions
// ---------------------------------------------------------------------------

fn failed_submissions() -> Row {
    let mut table = PressureTable::default();
    let fence = 11;

    let failure = CommandBufferFailure {
        description: "Execution of the command buffer was aborted due to an error during execution. Caused GPU Address Fault.".to_owned(),
        encoders: vec![
            EncoderStatus::new("resolve", EncoderExecutionState::Completed),
            EncoderStatus::new("present", EncoderExecutionState::Faulted),
            EncoderStatus::new("mailbox", EncoderExecutionState::Pending),
        ],
        reported_encoders: 3,
    };
    let (index, encoder) = failure
        .failing_encoder()
        .expect("a faulted encoder must be reported");
    assert_eq!(index, 1);
    assert_eq!(encoder.state, EncoderExecutionState::Faulted);
    let limits = ReportLimits::default();
    let summary = failure.summary(&limits);
    assert!(summary.contains("faulted"), "{summary}");
    assert!(summary.len() <= limits.max_total_bytes);
    let bare = failure_summary(None, "command buffer failed", &limits);
    assert!(bare.contains("command buffer failed"));

    // A failed command buffer still signals completion: the resource is
    // retired behind the fence and reclaimed when the failure is delivered.
    let resource = table.allocate("failed-submission");
    table.submit(resource, fence);
    table.retire(resource, fence);
    table.release(resource);
    assert_eq!(table.live_count(), 1);

    table.complete(fence);
    assert_eq!(table.reclaims, 1);
    assert_eq!(table.live_count(), 0);

    // Delivering the same failure report twice must not retire twice.
    table.complete(fence);
    assert_eq!(
        table.reclaims, 1,
        "double retirement of a failed submission"
    );

    Row::from_table("failed GPU submissions", &table)
}

// ---------------------------------------------------------------------------
// Scenario 6: device resource allocation failures
// ---------------------------------------------------------------------------

fn sparse_desc() -> SparseTextureDesc {
    SparseTextureDesc {
        width: 256,
        height: 256,
        depth: 1,
        mips: 1,
        array_layers: 1,
        tile: TileExtent {
            width: 64,
            height: 64,
            depth: 1,
        },
        tile_bytes: 4096,
        first_mipmap_in_tail: None,
        heap: 7,
        compatibility: TextureCompatibility {
            pixel_format: 70,
            texture_type: 2,
            sample_count: 1,
            usage: 1,
            resource_options: 0,
        },
    }
}

fn allocation_failures() -> Row {
    let mut table = PressureTable::default();
    let fence = 3;
    let texture = table.allocate("sparse-texture");
    table.submit(texture, fence);
    table.retire(texture, fence);
    table.release(texture);

    let desc = sparse_desc();
    let full = PixelRegion::new([0, 0, 0], [256, 256, 1]);
    let mut state = SparseTextureState::new(desc).expect("valid sparse descriptor");
    let mapped = state
        .apply_mapping(SparseMappingMode::Map, 0, 0, full)
        .expect("in-range mapping");
    assert!(mapped > 0);
    let after_map = state.mapped_tile_count();
    assert!(after_map > 0);

    // Injected failures at the existing validation seams: every refused
    // mapping must leave the texture exactly as it was.
    let refused = [
        (0usize, 9u32, full),                                  // level out of range
        (4, 0, full),                                          // slice out of range
        (0, 0, PixelRegion::new([1024, 0, 0], [256, 256, 1])), // region outside
        (0, 0, PixelRegion::new([0, 0, 0], [0, 256, 1])),      // zero extent
        (0, 0, PixelRegion::new([8, 0, 0], [256, 256, 1])),    // unaligned origin
    ];
    for (slice, level, region) in refused {
        let error = state
            .apply_mapping(SparseMappingMode::Map, slice, level, region)
            .expect_err("out-of-contract mapping must be refused");
        assert_eq!(
            state.mapped_tile_count(),
            after_map,
            "a refused mapping changed state: {error}"
        );
    }

    assert!(
        state
            .apply_mapping(SparseMappingMode::Unmap, 0, 0, full)
            .expect("in-range unmap")
            > 0
    );
    assert_eq!(state.mapped_tile_count(), 0);

    // Descriptor refusals happen before any state exists.
    let mut zero = desc;
    zero.width = 0;
    assert!(SparseTextureState::new(zero).is_err());
    let mut too_many_layers = desc;
    too_many_layers.array_layers = MAX_SPARSE_TEXTURE_LAYERS + 1;
    assert!(SparseTextureState::new(too_many_layers).is_err());

    // One encoder's log is bounded; the refused push keeps the log intact.
    let mut log = ResourceStateLog::new();
    let op = ResourceStateOp::UpdateFence { fence: 1 };
    for _ in 0..MAX_ENCODER_OPERATIONS {
        log.push(op).expect("within the bound");
    }
    assert!(log.push(op).is_err());
    assert_eq!(log.len(), MAX_ENCODER_OPERATIONS);

    // Replay is against a copy: a successful replay does not mutate the
    // source set, and an unknown texture fails without side effects.
    let mut set = SparseTextureSet::default();
    set.insert(1, desc).expect("register sparse texture");
    let mut replay_log = ResourceStateLog::new();
    replay_log
        .push(ResourceStateOp::UpdateMapping {
            texture: 1,
            mode: SparseMappingMode::Map,
            slice: 0,
            level: 0,
            region: full,
        })
        .expect("within the bound");
    let outcome = replay_log.replay(&set).expect("valid replay");
    assert!(outcome.tiles_mapped > 0);
    assert_eq!(
        set.get(1).expect("texture").mapped_tile_count(),
        0,
        "replay mutated its input set"
    );
    let mut unknown = ResourceStateLog::new();
    unknown
        .push(ResourceStateOp::UpdateMapping {
            texture: 99,
            mode: SparseMappingMode::Map,
            slice: 0,
            level: 0,
            region: full,
        })
        .expect("within the bound");
    assert!(unknown.replay(&set).is_err());
    assert_eq!(set.len(), 1);

    table.complete(fence);
    Row::from_table("allocation failures", &table)
}

// ---------------------------------------------------------------------------
// Scenario 7: shutdown with outstanding work
// ---------------------------------------------------------------------------

fn shutdown_with_outstanding_work() -> Row {
    let mut table = PressureTable::default();
    let mut handles = Vec::new();
    const QUEUED: usize = 200;

    for index in 0..QUEUED {
        let resource = table.allocate("shutdown-queued");
        let fence = (index as u64 % 13) + 1;
        table.submit(resource, fence);
        table.retire(resource, fence);
        if index % 3 == 0 {
            table.release(resource);
        } else {
            handles.push(resource);
        }
    }

    // Shutdown begins: no new work may be accepted, and nothing may be
    // reclaimed before its fence lands.
    assert_eq!(table.live_count(), QUEUED);
    assert_eq!(table.reclaims, 0);

    // Fences complete in a scrambled order, as a real driver may deliver
    // them.
    let order = [7u64, 1, 13, 4, 10, 2, 12, 5, 9, 3, 11, 6, 8];
    for fence in order {
        table.complete(fence);
    }

    // The host drops whatever handles it still holds.
    for handle in handles {
        table.release(handle);
    }

    assert_eq!(table.reclaims, QUEUED as u64);
    Row::from_table("shutdown with outstanding work", &table)
}

// ---------------------------------------------------------------------------
// The table
// ---------------------------------------------------------------------------

#[test]
fn resource_pressure_and_cancellation() {
    let rows = vec![
        resize_loop(),
        resolution_changes(),
        dropped_packets(),
        abandoned_async_requests(),
        failed_submissions(),
        allocation_failures(),
        shutdown_with_outstanding_work(),
    ];
    print_table(&rows);
    for row in &rows {
        assert_eq!(row.verdict, "PASS", "{} failed", row.scenario);
    }
}

// ---------------------------------------------------------------------------
// GPU-dependent cases (ignored without a native Metal device)
// ---------------------------------------------------------------------------

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
mod gpu {
    use xenora_metal::{GuestGpuAddress, HeapArena, HeapConfig, MetalError, NativeCompute};

    fn context() -> NativeCompute {
        NativeCompute::new().expect("native Metal device and queue")
    }

    fn native<T>(result: Result<T, MetalError>) -> T {
        result.unwrap_or_else(|error| {
            if error.is_capability_unavailable() {
                panic!(
                    "CAPABILITY UNAVAILABLE on this device, not an implementation failure: {error}"
                );
            }
            panic!("IMPLEMENTATION FAILURE: {error}");
        })
    }

    /// A placement heap must return to its baseline after a burst of
    /// allocations, and a released handle must be refused, never reused.
    #[test]
    #[ignore = "requires a native Metal GPU; run with: cargo test -p xenora-metal \
                --test resource_pressure -- --ignored"]
    fn heap_arena_returns_to_baseline_after_pressure() {
        let gpu = context();
        let arena = native(HeapArena::new(&gpu, HeapConfig::native_shared(256 * 1024)));
        let baseline = arena.stats();

        for round in 0..32u64 {
            let address = GuestGpuAddress(0x1_0000_0000 + (round % 8) * 0x1000);
            let buffer = native(arena.allocate_buffer(address, 256));
            let id = buffer.id();
            assert_eq!(native(arena.guest_address_of(id)), address);
            drop(buffer);
            assert!(
                arena.guest_address_of(id).is_err(),
                "released heap handle still resolves"
            );
        }

        let after = arena.stats();
        assert_eq!(after.used_bytes, baseline.used_bytes);
        assert_eq!(after.active_allocations, 0);
    }

    /// Repeated resolution changes on a real presenter must stay bounded and
    /// end at the requested extent.
    #[test]
    #[ignore = "requires a native Metal GPU; run with: cargo test -p xenora-metal \
                --test resource_pressure -- --ignored"]
    fn presenter_resize_loop_is_bounded() {
        let gpu = context();
        let mut presenter = native(gpu.new_headless_presenter(320, 180));
        let extents = [(640, 360), (800, 600), (1920, 1080), (320, 180)];
        for round in 0..16 {
            let (width, height) = extents[round % extents.len()];
            native(presenter.resize(width, height));
            assert_eq!(presenter.extent(), (width, height));
        }
        assert_eq!(presenter.stats().resizes, 16);
    }
}
