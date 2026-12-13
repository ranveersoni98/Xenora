// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded memory observations for a single hosted PE worker.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::io::Write as _;
use std::marker::PhantomData;
use std::rc::Rc;
use std::time::{Duration, Instant};

use crate::dbt::DbtEngine;
use crate::dbt_pressure::{MIB, MemoryProfile, normalized_jit_override, observed_pressure};
use crate::host_memory::HostMemorySnapshot;
use crate::memory::GuestMemory;

const SAMPLE_INTERVAL: Duration = Duration::from_millis(250);

/// Reading from the Metal device that the worker actually uses for rendering.
#[derive(Clone, Copy, Debug)]
pub struct MetalMemoryReading {
    pub allocated_bytes: u64,
    pub recommended_working_set_bytes: u64,
    pub max_buffer_length_bytes: u64,
    pub unified_memory: bool,
    pub highest_known_apple_family: Option<u16>,
    pub metal4_family_supported: bool,
    pub argument_buffer_tier: Option<u8>,
    pub bc_texture_compression_supported: bool,
    /// Maximum threads along the x, y and z axes, respectively.
    pub max_threads_per_threadgroup: [u64; 3],
    pub max_threadgroup_memory_bytes: u64,
}

/// Owns the worker-local ledger and writes its summary to stderr on drop.
/// The guard is bound to the thread that drives the guest scheduler.
#[must_use]
pub struct MemoryLedgerScope {
    active: bool,
    thread: PhantomData<Rc<()>>,
}

thread_local! {
    static LEDGER: RefCell<Option<Ledger>> = const { RefCell::new(None) };
}

impl MemoryLedgerScope {
    /// Enable through `XENORA_MEMORY_LEDGER=1`. A nested scope leaves the
    /// worker's existing measurement in place.
    pub fn from_environment() -> Self {
        let requested = std::env::var_os("XENORA_MEMORY_LEDGER").is_some_and(|value| value == "1");
        let active = requested
            && LEDGER.with(|cell| {
                let Ok(mut slot) = cell.try_borrow_mut() else {
                    return false;
                };
                if slot.is_some() {
                    return false;
                }
                *slot = Some(Ledger::new());
                true
            });
        Self {
            active,
            thread: PhantomData,
        }
    }
}

impl Drop for MemoryLedgerScope {
    fn drop(&mut self) {
        if self.active {
            let ledger = LEDGER.with(|cell| cell.borrow_mut().take());
            if let Some(report) = ledger.map(Ledger::finish) {
                let _ = writeln!(std::io::stderr().lock(), "memory-ledger {report}");
            }
        }
    }
}

/// Whether the current worker thread is collecting memory observations.
pub fn is_active() -> bool {
    LEDGER.with(|cell| cell.try_borrow().is_ok_and(|slot| slot.is_some()))
}

/// Register a reading of the installed device without extending its lifetime.
/// The callback is only kept inside the current thread's opted-in scope.
pub fn register_metal_device(probe: impl Fn() -> Option<MetalMemoryReading> + 'static) {
    LEDGER.with(|cell| {
        if let Ok(mut slot) = cell.try_borrow_mut()
            && let Some(ledger) = slot.as_mut()
        {
            ledger.metal_probe = Some(Box::new(probe));
        }
    });
}

/// Read the live CPU-side resource shadows from the current worker's graphics context.
/// An unavailable context or a contended lock must return `None`.
pub fn register_graphics_payload(probe: impl Fn() -> Option<u64> + 'static) {
    LEDGER.with(|cell| {
        if let Ok(mut slot) = cell.try_borrow_mut()
            && let Some(ledger) = slot.as_mut()
        {
            ledger.graphics_payload_probe = Some(Box::new(probe));
        }
    });
}

/// Record the graphics-only observation during the first validated frame.
/// Host and Metal diagnostics stay at their existing worker boundaries.
pub fn sample_first_completed_frame() {
    LEDGER.with(|cell| {
        if let Ok(mut slot) = cell.try_borrow_mut()
            && let Some(ledger) = slot.as_mut()
        {
            ledger.record_first_completed_frame();
        }
    });
}

/// Record the initial hosted engine policy once for the current worker.
pub(crate) fn record_hosted_jit_policy(
    profile: MemoryProfile,
    detected_ram: Option<u64>,
    requested_override: Option<&OsStr>,
    mapping_capacity: usize,
    observer_registered: bool,
) {
    LEDGER.with(|cell| {
        if let Ok(mut slot) = cell.try_borrow_mut()
            && let Some(ledger) = slot.as_mut()
        {
            ledger.jit_policy.get_or_insert_with(|| {
                HostedJitPolicy::new(
                    profile,
                    detected_ram,
                    requested_override,
                    mapping_capacity,
                    observer_registered,
                )
            });
        }
    });
}

pub(crate) fn sample(engine: &DbtEngine, memory: &GuestMemory, process_exit: bool) {
    LEDGER.with(|cell| {
        let Ok(mut slot) = cell.try_borrow_mut() else {
            return;
        };
        let Some(ledger) = slot.as_mut() else { return };
        let now = Instant::now();
        if ledger
            .last_sample
            .is_some_and(|last| now.duration_since(last) < SAMPLE_INTERVAL)
            && !process_exit
        {
            return;
        }
        ledger.last_sample = Some(now);
        ledger.sample_boundaries += 1;
        ledger.record_host();
        ledger.record_guest(memory);
        ledger.record_jit(engine);
        ledger.record_metal();
        ledger.record_graphics_payload();
    });
}

struct Ledger {
    start: Instant,
    last_sample: Option<Instant>,
    sample_boundaries: u64,
    guest_boundaries: u64,
    jit_policy: Option<HostedJitPolicy>,
    metrics: BTreeMap<&'static str, Reading>,
    metal_probe: Option<Box<dyn Fn() -> Option<MetalMemoryReading>>>,
    graphics_payload_probe: Option<Box<dyn Fn() -> Option<u64>>>,
    first_completed_frame_seen: bool,
    metal: Option<MetalMemoryReading>,
    pressure: &'static str,
}

struct HostedJitPolicy {
    profile: MemoryProfile,
    detected_ram: Option<u64>,
    normalized_override_mib: Option<usize>,
    override_status: &'static str,
    mapping_capacity: usize,
    observer_registered: bool,
}

impl HostedJitPolicy {
    fn new(
        profile: MemoryProfile,
        detected_ram: Option<u64>,
        requested_override: Option<&OsStr>,
        mapping_capacity: usize,
        observer_registered: bool,
    ) -> Self {
        let normalized_override_mib = requested_override
            .and_then(OsStr::to_str)
            .and_then(normalized_jit_override);
        let override_status = match normalized_override_mib {
            Some(mib) if mib * MIB > mapping_capacity => "clamped",
            Some(_) => "applied",
            None if requested_override.is_some() => "ignored_invalid",
            None => "unset",
        };
        Self {
            profile,
            detected_ram,
            normalized_override_mib,
            override_status,
            mapping_capacity,
            observer_registered,
        }
    }
}

#[derive(Default)]
struct Reading {
    count: u64,
    first: Option<u64>,
    latest_observation: Option<u64>,
    sampled_peak: Option<u64>,
}

impl Reading {
    fn record(&mut self, value: Option<u64>) {
        self.latest_observation = value;
        if let Some(value) = value {
            self.count += 1;
            self.first.get_or_insert(value);
            self.sampled_peak = self.sampled_peak.max(Some(value));
        }
    }
}

impl Ledger {
    fn new() -> Self {
        let mut ledger = Self {
            start: Instant::now(),
            last_sample: None,
            sample_boundaries: 1,
            guest_boundaries: 0,
            jit_policy: None,
            metrics: BTreeMap::new(),
            metal_probe: None,
            graphics_payload_probe: None,
            first_completed_frame_seen: false,
            metal: None,
            pressure: "unknown",
        };
        ledger.record_host();
        ledger
    }

    fn record(&mut self, metrics: &[(&'static str, Option<u64>)]) {
        for &(name, value) in metrics {
            self.metrics.entry(name).or_default().record(value);
        }
    }

    fn record_host(&mut self) {
        let host = HostMemorySnapshot::capture();
        self.pressure = observed_pressure();
        self.record(&[
            ("process_resident_bytes", host.resident_bytes),
            (
                "process_physical_footprint_bytes",
                host.physical_footprint_bytes,
            ),
            ("process_compressed_attributed_bytes", host.compressed_bytes),
            ("process_anonymous_attributed_bytes", host.anonymous_bytes),
            (
                "process_purgeable_volatile_resident_bytes",
                host.purgeable_volatile_resident_bytes,
            ),
            (
                "process_ledger_phys_footprint_peak_bytes",
                host.ledger_phys_footprint_peak_bytes,
            ),
            (
                "process_ledger_purgeable_nonvolatile_bytes",
                host.ledger_purgeable_nonvolatile_bytes,
            ),
            (
                "process_ledger_purgeable_volatile_bytes",
                host.ledger_purgeable_volatile_bytes,
            ),
            (
                "system_compressor_storage_bytes",
                host.system_compressor_bytes,
            ),
            ("system_swap_used_bytes", host.system_swap_used_bytes),
        ]);
    }

    fn record_guest(&mut self, memory: &GuestMemory) {
        let occupied = memory
            .occupied_intervals()
            .into_iter()
            .map(|(start, end)| end - start)
            .sum();
        let (mapped, virtual_allocations, heap) = memory.usage();
        let (xmem_mapped, xmem_backing) = memory.wave50_xmem_usage();
        self.guest_boundaries += 1;
        self.record(&[
            ("guest_occupied_virtual_union_bytes", Some(occupied)),
            ("guest_mapping_length_sum_bytes", Some(mapped)),
            (
                "guest_virtual_and_xmem_mapping_length_sum_bytes",
                Some(virtual_allocations),
            ),
            ("guest_heap_mapping_length_sum_bytes", Some(heap)),
            (
                "guest_xmem_sparse_mapping_length_sum_bytes",
                Some(xmem_mapped),
            ),
            ("guest_xmem_sparse_unique_payload_bytes", Some(xmem_backing)),
        ]);
    }

    fn record_jit(&mut self, engine: &DbtEngine) {
        let jit = engine.profile();
        self.record(&[
            (
                "jit_mapping_capacity_bytes",
                Some(jit.code_cache_capacity_bytes as u64),
            ),
            (
                "jit_occupied_code_bytes",
                Some(jit.code_cache_used_bytes as u64),
            ),
            (
                "jit_publication_limit_bytes",
                Some(jit.code_cache_publication_limit_bytes as u64),
            ),
            (
                "jit_cached_guest_source_bytes",
                Some(jit.cached_source_bytes as u64),
            ),
            (
                "jit_retained_decoded_instruction_bytes",
                Some(jit.retained_instruction_bytes as u64),
            ),
        ]);
    }

    fn record_metal(&mut self) {
        let reading = self.metal_probe.as_ref().and_then(|probe| probe());
        if reading.is_some() {
            self.metal = reading;
        }
        self.record(&[(
            "metal_device_allocated_bytes",
            reading.map(|value| value.allocated_bytes),
        )]);
    }

    fn record_graphics_payload(&mut self) {
        let reading = self
            .graphics_payload_probe
            .as_ref()
            .and_then(|probe| probe());
        self.record(&[("graphics_live_resource_vec_payload_bytes", reading)]);
    }

    fn record_first_completed_frame(&mut self) {
        if !self.first_completed_frame_seen {
            self.first_completed_frame_seen = true;
            self.sample_boundaries += 1;
            self.record_graphics_payload();
        }
    }

    fn finish(mut self) -> String {
        self.sample_boundaries += 1;
        self.record_host();
        self.record_metal();
        self.record_graphics_payload();
        self.json()
    }

    fn json(&self) -> String {
        fn number(out: &mut String, value: Option<u64>) {
            if let Some(value) = value {
                let _ = write!(out, "{value}");
            } else {
                out.push_str("null");
            }
        }

        let mut out = String::new();
        let _ = write!(
            out,
            "{{\"schema_version\":1,\"scope\":\"hosted_pe_worker\",\"sample_boundaries\":{},\"guest_sample_boundaries\":{},\"elapsed_ns\":{},\"latest_os_pressure_event\":\"{}\",\"metal_device\":",
            self.sample_boundaries,
            self.guest_boundaries,
            self.start.elapsed().as_nanos(),
            self.pressure
        );
        if let Some(metal) = self.metal {
            let _ = write!(
                out,
                "{{\"recommended_working_set_bytes\":{},\"max_buffer_length_bytes\":{},\"unified_memory\":{},\"metal4_family_supported\":{},\"highest_known_apple_family\":",
                metal.recommended_working_set_bytes,
                metal.max_buffer_length_bytes,
                metal.unified_memory,
                metal.metal4_family_supported
            );
            number(&mut out, metal.highest_known_apple_family.map(u64::from));
            out.push_str(",\"argument_buffer_tier\":");
            number(&mut out, metal.argument_buffer_tier.map(u64::from));
            let [x, y, z] = metal.max_threads_per_threadgroup;
            let _ = write!(
                out,
                ",\"bc_texture_compression_supported\":{},\"max_threads_per_threadgroup\":{{\"x\":{},\"y\":{},\"z\":{}}},\"max_threadgroup_memory_bytes\":{}}}",
                metal.bc_texture_compression_supported, x, y, z, metal.max_threadgroup_memory_bytes
            );
        } else {
            out.push_str("null");
        }
        out.push_str(",\"jit_policy\":");
        if let Some(policy) = &self.jit_policy {
            let _ = write!(
                out,
                "{{\"requested_profile\":\"{}\",\"detected_ram_bytes\":",
                policy.profile.name()
            );
            number(&mut out, policy.detected_ram);
            out.push_str(",\"effective_ram_bytes\":");
            number(&mut out, policy.profile.effective_ram(policy.detected_ram));
            out.push_str(",\"normalized_override_mib\":");
            number(
                &mut out,
                policy.normalized_override_mib.map(|mib| mib as u64),
            );
            let _ = write!(
                out,
                ",\"override_status\":\"{}\",\"hard_mapping_capacity_bytes\":{},\"pressure_observer_registered\":{}}}",
                policy.override_status, policy.mapping_capacity, policy.observer_registered
            );
        } else {
            out.push_str("null");
        }
        out.push_str(",\"readings\":{");
        for (index, (name, value)) in self.metrics.iter().enumerate() {
            if index != 0 {
                out.push(',');
            }
            let _ = write!(
                out,
                "\"{name}\":{{\"available_samples\":{},\"first\":",
                value.count
            );
            number(&mut out, value.first);
            out.push_str(",\"latest_observation\":");
            number(&mut out, value.latest_observation);
            out.push_str(",\"sampled_peak\":");
            number(&mut out, value.sampled_peak);
            out.push('}');
        }
        out.push_str("}}");
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::MemoryPermissions;

    #[test]
    fn memory_ledger_keeps_only_the_initial_hosted_jit_policy_in_its_scope() {
        let mut ledger = Ledger::new();
        // Directly constructed engines have no hosted policy to report.
        assert!(ledger.json().contains("\"jit_policy\":null"));
        LEDGER.with(|cell| assert!(cell.borrow_mut().replace(ledger).is_none()));

        record_hosted_jit_policy(
            MemoryProfile::GiB8,
            None,
            Some(OsStr::new("256")),
            16 * MIB,
            false,
        );
        record_hosted_jit_policy(MemoryProfile::Auto, Some(32 << 30), None, 128 * MIB, true);
        ledger = LEDGER.with(|cell| cell.borrow_mut().take().unwrap());

        let report = ledger.json();
        assert!(report.contains(concat!(
            "\"jit_policy\":{\"requested_profile\":\"8gib\",",
            "\"detected_ram_bytes\":null,\"effective_ram_bytes\":null,",
            "\"normalized_override_mib\":256,\"override_status\":\"clamped\",",
            "\"hard_mapping_capacity_bytes\":16777216,\"pressure_observer_registered\":false}"
        )));
        assert!(Ledger::new().json().contains("\"jit_policy\":null"));
    }

    #[test]
    fn memory_ledger_reports_normalized_jit_overrides_without_raw_input() {
        let mut ledger = Ledger::new();
        let raw = "invalid/private/path";
        for (requested, capacity, normalized, status) in [
            (None, 64 * MIB, None, "unset"),
            (Some(raw), 64 * MIB, None, "ignored_invalid"),
            (Some("01"), MIB, Some(1), "applied"),
        ] {
            let policy = HostedJitPolicy::new(
                MemoryProfile::GiB16,
                Some(32 << 30),
                requested.map(OsStr::new),
                capacity,
                true,
            );
            assert_eq!(policy.normalized_override_mib, normalized);
            assert_eq!(policy.override_status, status);
            ledger.jit_policy = Some(policy);
            let report = ledger.json();
            assert!(report.contains("\"detected_ram_bytes\":34359738368"));
            assert!(report.contains("\"effective_ram_bytes\":17179869184"));
            assert!(!report.contains(raw));
        }
    }

    #[test]
    fn memory_ledger_distinguishes_unavailable_readings_from_zero() {
        let mut ledger = Ledger::new();
        ledger.record(&[("test_bytes", None)]);
        ledger.record(&[("test_bytes", Some(0))]);
        ledger.record(&[("test_bytes", Some(8))]);
        ledger.record(&[("test_bytes", Some(3))]);
        ledger.record(&[("test_bytes", None)]);
        assert!(ledger.json().contains(
            "\"test_bytes\":{\"available_samples\":3,\"first\":0,\"latest_observation\":null,\"sampled_peak\":8}"
        ));
    }

    #[test]
    fn memory_ledger_samples_live_graphics_payload_once_at_first_frame() {
        use std::cell::Cell;

        const METRIC: &str = "graphics_live_resource_vec_payload_bytes";
        let live_bytes = Rc::new(Cell::new(None));
        let mut ledger = Ledger::new();
        let probe_bytes = Rc::clone(&live_bytes);
        ledger.graphics_payload_probe = Some(Box::new(move || probe_bytes.get()));

        ledger.record_graphics_payload();
        assert_eq!(ledger.metrics[METRIC].latest_observation, None);
        live_bytes.set(Some(144));
        ledger.record_first_completed_frame();
        live_bytes.set(Some(200));
        ledger.record_first_completed_frame();
        assert_eq!(ledger.metrics[METRIC].count, 1);
        assert_eq!(ledger.metrics[METRIC].sampled_peak, Some(144));
        live_bytes.set(Some(0));
        ledger.record_graphics_payload();
        assert_eq!(ledger.metrics[METRIC].latest_observation, Some(0));
        assert_eq!(ledger.metrics[METRIC].sampled_peak, Some(144));
    }

    #[test]
    fn memory_ledger_renders_native_device_metadata_separately() {
        let mut ledger = Ledger::new();
        ledger.metal_probe = Some(Box::new(|| {
            Some(MetalMemoryReading {
                allocated_bytes: 4096,
                recommended_working_set_bytes: 32768,
                max_buffer_length_bytes: 16384,
                unified_memory: true,
                highest_known_apple_family: Some(7),
                metal4_family_supported: false,
                argument_buffer_tier: Some(2),
                bc_texture_compression_supported: true,
                max_threads_per_threadgroup: [1024, 512, 64],
                max_threadgroup_memory_bytes: 32768,
            })
        }));
        ledger.record_metal();
        let report = ledger.json();
        assert!(
            report.contains(
                "\"metal_device_allocated_bytes\":{\"available_samples\":1,\"first\":4096"
            )
        );
        assert!(report.contains("\"recommended_working_set_bytes\":32768"));
        assert!(report.contains("\"highest_known_apple_family\":7"));
        assert!(report.contains("\"argument_buffer_tier\":2"));
        assert!(report.contains("\"bc_texture_compression_supported\":true"));
        assert!(report.contains("\"max_threads_per_threadgroup\":{\"x\":1024,\"y\":512,\"z\":64}"));
        assert!(report.contains("\"max_threadgroup_memory_bytes\":32768"));
        assert!(!report.contains("total_bytes"));

        ledger.metal.as_mut().unwrap().argument_buffer_tier = None;
        assert!(ledger.json().contains("\"argument_buffer_tier\":null"));
    }

    #[test]
    fn memory_ledger_keeps_aliased_virtual_spans_and_one_sparse_payload() {
        const PAGE: u64 = 65_536;
        const SCRATCH: u64 = 0x100000;
        let mut memory = GuestMemory::new();
        memory.wave48_configure_gpu_va(4).unwrap();
        memory
            .map_region(SCRATCH, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_u64(SCRATCH, 1).unwrap();
        memory
            .cxiv_allocate_pages(0x280, SCRATCH, SCRATCH + 8)
            .unwrap();
        let token = memory.read_u64(SCRATCH + 8).unwrap();
        let alias = memory.wave48_reserve_gpu_va(0, 3 * PAGE).unwrap();
        memory.write_u64(SCRATCH + 16, alias).unwrap();
        memory.write_u64(SCRATCH + 24, alias + PAGE).unwrap();
        memory.write_u64(SCRATCH + 32, token).unwrap();
        memory.write_u64(SCRATCH + 40, token).unwrap();
        assert_eq!(
            memory.phoenix_scatter_map(SCRATCH + 16, 2, SCRATCH + 32),
            Ok(())
        );
        memory.write_u8(alias, 0x42).unwrap();
        assert_eq!(memory.read_u8(alias + PAGE), Ok(0x42));

        let mut ledger = Ledger::new();
        ledger.record_guest(&memory);
        let observed = |name| ledger.metrics[name].latest_observation.unwrap();
        assert_eq!(
            observed("guest_occupied_virtual_union_bytes"),
            4096 + 3 * PAGE
        );
        assert_eq!(observed("guest_mapping_length_sum_bytes"), 4096 + 2 * PAGE);
        // R5: the Wave50 logical charge counts each unique physical
        // token once, however many alias windows map it (both scatter
        // slots name the same token), so the sparse logical total is
        // one PAGE while the mapping-length sum above keeps both.
        assert_eq!(observed("guest_xmem_sparse_mapping_length_sum_bytes"), PAGE);
        assert_eq!(observed("guest_xmem_sparse_unique_payload_bytes"), 4096);
    }
}
