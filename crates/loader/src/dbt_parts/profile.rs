// A native code cache is separate from guest XMem and is not a process RSS cap.
const JIT_MIB: usize = 1024 * 1024;
// Run slices already provide frequent safe points. Bound native chains in
// longer hosted runs too, so pressure is observed without polling per block.
const PRESSURE_POLL_INSTRUCTIONS: usize = 16_384;

fn hosted_jit_capacity(ram: Option<u64>, override_mib: Option<&str>) -> usize {
    // One 256th of physical memory, bounded to 8-128 MiB by default.
    let default = ram
        .map(|bytes| (bytes / 256 / JIT_MIB as u64).clamp(8, 128) as usize)
        .unwrap_or(16);
    let mib = override_mib
        .and_then(crate::dbt_pressure::normalized_jit_override)
        .unwrap_or(default);
    mib * JIT_MIB
}

fn profiled_jit_capacity(
    profile: MemoryProfile,
    ram: Option<u64>,
    override_mib: Option<&str>,
) -> usize {
    let ram = profile.effective_ram(ram);
    let requested = hosted_jit_capacity(ram, override_mib);
    if profile == MemoryProfile::Auto {
        requested
    } else {
        requested.min(hosted_jit_capacity(ram, None))
    }
}

#[cfg(target_os = "macos")]
fn hosted_ram_bytes() -> Option<u64> {
    let mut bytes = 0u64;
    let mut len = std::mem::size_of::<u64>();
    // SAFETY: read-only sysctl, valid output and length buffers.
    let result = unsafe {
        libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            (&mut bytes as *mut u64).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (result == 0 && len == std::mem::size_of::<u64>() && bytes != 0).then_some(bytes)
}

#[cfg(not(target_os = "macos"))]
fn hosted_ram_bytes() -> Option<u64> {
    None
}

/// Registered guest host-service handler function. Shared by reference so
/// sibling engines of one guest (see `DbtEngine::sibling`) dispatch the
/// same handlers without duplicating or moving them.
pub type HostServiceFn =
    std::sync::Arc<dyn Fn(&mut CpuState, &mut GuestMemory) -> Result<(), ExitReason> + Send + Sync>;

/// Diagnostic execution counters for DBT runtime profiling.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DbtMetrics {
    pub blocks_compiled: usize,
    pub cache_hits: usize,
    pub cache_misses: usize,
    /// Cached blocks discarded because the guest bytes they were translated
    /// from changed or became unreadable. Each also counts as a cache miss.
    pub blocks_invalidated: usize,
    pub native_bytes_emitted: usize,
    pub dbt_dispatches: usize,
    pub instructions_executed: usize,
    /// Instructions run by the shared Rust semantics instead of ARM64 code.
    pub interpreter_fallbacks: usize,
    pub service_calls: usize,
}

/// Execution-time counters separated from [`DbtMetrics`] because other tools
/// construct that public struct field by field.
///
/// Collection is opt-in with [`DbtEngine::set_profiling`]: diagnostic timing
/// must not tax normal guest execution. Times are accumulated with a monotonic
/// host clock around the dispatcher's own work and the native call. They
/// describe this process, not guest time, and are not comparable across hosts
/// or build configurations.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DbtProfile {
    /// Time selecting a cached or newly translated block, including source
    /// verification.
    pub block_selection_ns: u128,
    /// Time translating a block: decode, lower and emit into the code cache.
    pub translation_ns: u128,
    /// Portion of translation spent decoding guest instructions.
    pub decode_ns: u128,
    /// Portion of translation spent lowering and assembling ARM64 code.
    pub codegen_ns: u128,
    /// Portion of translation spent copying and invalidating the JIT cache.
    pub jit_publish_ns: u128,
    /// Time executing translated ARM64 code, including followed links.
    pub dispatch_ns: u128,
    /// Successful block translations, matching `DbtMetrics::blocks_compiled`.
    pub translations: u64,
    /// Guest instructions decoded by those translations.
    pub translated_guest_instructions: u64,
    /// Calls from translated code into the checked guest-memory helpers.
    pub guest_memory_helper_calls: u64,
    /// Cached guest source bytes compared to detect self-modifying code.
    /// Only bytes actually compared are counted: a hit in the epoch the
    /// block was last verified in compares nothing (see
    /// `epoch_skipped_verifications`).
    pub verified_cache_bytes: u64,
    /// Cache hits whose source comparison was skipped because the block
    /// was verified in the current epoch. Stores into code pages, service
    /// calls, faults and run starts advance the epoch, so an unchanged
    /// epoch proves no writer touched guest code since verification —
    /// the same proof a followed direct link relies on.
    pub epoch_skipped_verifications: u64,
    /// JIT-cache compactions run on exhaustion: the coldest quarter of
    /// cached native bytes was evicted and the survivors replayed into a
    /// retired buffer, instead of discarding every translation.
    pub jit_cache_compactions: u64,
    /// Cached blocks evicted (not replayed) by those compactions.
    pub blocks_evicted_by_compaction: u64,
}

/// A point-in-time view of [`DbtProfile`] with derived code-cache ratios.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DbtProfileSnapshot {
    pub block_selection_ns: u128,
    pub translation_ns: u128,
    pub decode_ns: u128,
    pub codegen_ns: u128,
    pub jit_publish_ns: u128,
    pub dispatch_ns: u128,
    pub translations: u64,
    pub translated_guest_instructions: u64,
    pub guest_memory_helper_calls: u64,
    pub verified_cache_bytes: u64,
    /// Cache hits accepted without a source comparison because the block
    /// was verified in the current epoch (see [`DbtProfile`]).
    pub epoch_skipped_verifications: u64,
    /// JIT-cache compactions run on exhaustion instead of recycle-all
    /// (see [`DbtProfile`]).
    pub jit_cache_compactions: u64,
    /// Cached blocks evicted by those compactions.
    pub blocks_evicted_by_compaction: u64,
    /// Occupied byte range of the W^X code cache, including alignment padding.
    /// This does not describe physical memory residency.
    pub code_cache_used_bytes: usize,
    /// Aligned capacity of that code cache.
    pub code_cache_capacity_bytes: usize,
    /// Maximum native code bytes admitted in the current pressure tier.
    pub code_cache_publication_limit_bytes: usize,
    /// Byte payload of the guest source copies stored in the lookup caches.
    pub cached_source_bytes: usize,
    /// Byte payload owned by published shared-semantics translations.
    pub retained_instruction_bytes: usize,
    /// `code_cache_used_bytes * 1_000_000 / code_cache_capacity_bytes`, or
    /// zero when capacity is zero.
    pub code_cache_utilization_ppm: u64,
    /// `native_bytes_emitted * 1_000_000 / translated_guest_instructions`,
    /// or zero before the first translation. Blocks are counted once even
    /// when the same guest bytes are translated again after a rewrite.
    pub emitted_native_bytes_per_guest_instruction_ppm: u64,
}

/// Counters for direct block linking.
///
/// They are kept apart from [`DbtMetrics`], whose fields other tools list one
/// by one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LinkMetrics {
    /// Links the dispatcher installed from a static successor of a block to
    /// the full block it selected next for that address.
    pub links_installed: usize,
    /// Block transitions made by following a link in native code, without
    /// returning to the dispatcher.
    pub links_followed: usize,
    /// Exits at a static successor that returned to the dispatcher instead:
    /// no link yet, a target not verified in the current epoch, too little
    /// budget left, or a chain that had to stop.
    pub link_fallbacks: usize,
    /// Times the verification epoch advanced. Each makes every link target
    /// unverified until the dispatcher selects and checks it again.
    pub epochs: usize,
    /// Link targets retired because their guest bytes changed. A retired
    /// target is never entered through a link again.
    pub targets_retired: usize,
    /// Guest code bytes the dispatcher compared to confirm its cache hits.
    /// A followed link, and a hit verified in the current epoch, skip this
    /// check.
    pub bytes_verified: usize,
}

/// Maximum number of blocks retained in a hot-block profile snapshot.
pub const HOT_BLOCK_PROFILE_CAPACITY: usize = 64;

/// One measured block in a hot-block profile.
///
/// The table ranks blocks by `guest_instructions`, the guest work attributed to
/// the block, and reports how many dispatcher entries produced that work. It
/// does not measure host nanoseconds: recording a timestamp on every block
/// entry would make the profiler itself a large part of short workloads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HotBlockEntry {
    /// Guest address of the block's first instruction.
    pub start_rip: u64,
    /// Dispatcher block limit, which distinguishes shortened blocks at a
    /// budget boundary from a full block at the same address.
    pub block_limit: usize,
    /// Dispatcher entries that selected this block.
    pub executions: u64,
    /// Guest instructions completed when this block was selected. A faulting
    /// block contributes only the instructions that completed before it.
    pub guest_instructions: u64,
    /// Guest code bytes the translation was made from.
    pub source_bytes: usize,
    /// Native bytes emitted for the translation.
    pub native_bytes: usize,
}

/// Bounded snapshot of the hottest translated blocks.
///
/// Blocks are ordered by guest instructions, then executions, then guest
/// address and block limit for a stable tie-break. Totals count every sampled
/// dispatch, including blocks that did not fit in the bounded table.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HotBlockProfile {
    /// Whether recording was enabled when the snapshot was taken.
    pub enabled: bool,
    /// Dispatcher entries included in the totals.
    pub recorded_dispatches: u64,
    /// Guest instructions included in the totals.
    pub recorded_guest_instructions: u64,
    /// Dispatcher entries whose block was not retained after evictions.
    pub untracked_dispatches: u64,
    /// Guest instructions from entries whose block was not retained.
    pub untracked_guest_instructions: u64,
    /// Bounded-table replacements made by lower-ranked incoming blocks.
    pub evicted_blocks: u64,
    /// At most [`HOT_BLOCK_PROFILE_CAPACITY`] blocks, hottest first.
    pub blocks: Vec<HotBlockEntry>,
}

impl HotBlockEntry {
    fn key(self) -> (u64, usize) {
        (self.start_rip, self.block_limit)
    }

    fn score(self) -> (u64, u64, u64, usize) {
        (
            self.guest_instructions,
            self.executions,
            self.start_rip,
            self.block_limit,
        )
    }
}

/// Open-addressed index over the hot-block slots. It maps a block key to
/// `slot + 1` (zero means empty), so a repeated dispatch finds its entry
/// without scanning the whole bounded table. Entries are only removed by
/// rebuilding the index after a slot changes, so there are no tombstones.
const HOT_BLOCK_INDEX_SIZE: usize = 2 * HOT_BLOCK_PROFILE_CAPACITY;

#[derive(Clone, Debug)]
struct HotBlockProfiler {
    enabled: bool,
    slots: Vec<Option<HotBlockEntry>>,
    index: Vec<u16>,
    recorded_dispatches: u64,
    recorded_guest_instructions: u64,
    untracked_dispatches: u64,
    untracked_guest_instructions: u64,
    evicted_blocks: u64,
}

impl Default for HotBlockProfiler {
    fn default() -> Self {
        Self {
            enabled: false,
            slots: vec![None; HOT_BLOCK_PROFILE_CAPACITY],
            index: vec![0; HOT_BLOCK_INDEX_SIZE],
            recorded_dispatches: 0,
            recorded_guest_instructions: 0,
            untracked_dispatches: 0,
            untracked_guest_instructions: 0,
            evicted_blocks: 0,
        }
    }
}

impl HotBlockProfiler {
    fn index_hash(key: (u64, usize)) -> usize {
        let mut hash = key.0 ^ (key.1 as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        hash ^= hash >> 33;
        hash = hash.wrapping_mul(0xFF51_AFD7_ED55_8CCD);
        hash ^= hash >> 33;
        hash as usize & (HOT_BLOCK_INDEX_SIZE - 1)
    }

    /// Rebuild the key index from the slots. Called only when a slot changes
    /// (a first insertion or an eviction), not on the repeated-dispatch path.
    fn rebuild_index(&mut self) {
        self.index.fill(0);
        for (slot, entry) in self.slots.iter().enumerate() {
            let Some(entry) = entry else {
                continue;
            };
            let mut probe = Self::index_hash(entry.key());
            while self.index[probe] != 0 {
                probe = (probe + 1) & (HOT_BLOCK_INDEX_SIZE - 1);
            }
            self.index[probe] = (slot + 1) as u16;
        }
    }

    fn indexed_slot(&self, key: (u64, usize)) -> Option<usize> {
        let mut probe = Self::index_hash(key);
        loop {
            match self.index[probe] {
                0 => return None,
                value => {
                    let slot = usize::from(value) - 1;
                    if self.slots[slot].is_some_and(|entry| entry.key() == key) {
                        return Some(slot);
                    }
                }
            }
            probe = (probe + 1) & (HOT_BLOCK_INDEX_SIZE - 1);
        }
    }

    #[inline]
    fn record(
        &mut self,
        key: (u64, usize),
        executed: usize,
        source_bytes: usize,
        native_bytes: usize,
    ) {
        if !self.enabled {
            return;
        }
        let executed = executed as u64;
        self.recorded_dispatches += 1;
        self.recorded_guest_instructions += executed;

        if let Some(slot) = self.indexed_slot(key) {
            let entry = self.slots[slot]
                .as_mut()
                .expect("index points at a retained block");
            entry.executions += 1;
            entry.guest_instructions += executed;
            entry.source_bytes = source_bytes;
            entry.native_bytes = native_bytes;
            return;
        }

        let incoming = HotBlockEntry {
            start_rip: key.0,
            block_limit: key.1,
            executions: 1,
            guest_instructions: executed,
            source_bytes,
            native_bytes,
        };
        if let Some(empty) = self.slots.iter_mut().find(|slot| slot.is_none()) {
            *empty = Some(incoming);
            self.rebuild_index();
            return;
        }

        let least = self
            .slots
            .iter()
            .enumerate()
            .filter_map(|(index, slot)| slot.map(|entry| (index, entry.score())))
            .min_by_key(|&(_, score)| score);
        if let Some((index, least_score)) = least
            && incoming.score() > least_score
        {
            self.slots[index] = Some(incoming);
            self.evicted_blocks += 1;
            self.rebuild_index();
        } else {
            self.untracked_dispatches += 1;
            self.untracked_guest_instructions += executed;
        }
    }

    fn reset(&mut self) {
        self.slots.fill(None);
        self.index.fill(0);
        self.recorded_dispatches = 0;
        self.recorded_guest_instructions = 0;
        self.untracked_dispatches = 0;
        self.untracked_guest_instructions = 0;
        self.evicted_blocks = 0;
    }

    fn snapshot(&self, enabled: bool) -> HotBlockProfile {
        let mut blocks = self.slots.iter().flatten().copied().collect::<Vec<_>>();
        blocks.sort_unstable_by_key(|entry| Reverse(entry.score()));
        HotBlockProfile {
            enabled,
            recorded_dispatches: self.recorded_dispatches,
            recorded_guest_instructions: self.recorded_guest_instructions,
            untracked_dispatches: self.untracked_dispatches,
            untracked_guest_instructions: self.untracked_guest_instructions,
            evicted_blocks: self.evicted_blocks,
            blocks,
        }
    }
}

#[cfg(test)]
mod hot_block_index_tests {
    use super::*;

    /// The pre-index bounded table, kept as an independent model: linear
    /// lookup, first empty slot, then the least-scoring entry.
    struct Reference {
        slots: Vec<Option<HotBlockEntry>>,
        recorded_dispatches: u64,
        recorded_guest_instructions: u64,
        untracked_dispatches: u64,
        untracked_guest_instructions: u64,
        evicted_blocks: u64,
    }

    impl Reference {
        fn new() -> Self {
            Self {
                slots: vec![None; HOT_BLOCK_PROFILE_CAPACITY],
                recorded_dispatches: 0,
                recorded_guest_instructions: 0,
                untracked_dispatches: 0,
                untracked_guest_instructions: 0,
                evicted_blocks: 0,
            }
        }

        fn record(
            &mut self,
            key: (u64, usize),
            executed: usize,
            source_bytes: usize,
            native_bytes: usize,
        ) {
            let executed = executed as u64;
            self.recorded_dispatches += 1;
            self.recorded_guest_instructions += executed;
            if let Some(entry) = self
                .slots
                .iter_mut()
                .find_map(|slot| slot.as_mut().filter(|entry| entry.key() == key))
            {
                entry.executions += 1;
                entry.guest_instructions += executed;
                entry.source_bytes = source_bytes;
                entry.native_bytes = native_bytes;
                return;
            }
            let incoming = HotBlockEntry {
                start_rip: key.0,
                block_limit: key.1,
                executions: 1,
                guest_instructions: executed,
                source_bytes,
                native_bytes,
            };
            if let Some(empty) = self.slots.iter_mut().find(|slot| slot.is_none()) {
                *empty = Some(incoming);
                return;
            }
            let least = self
                .slots
                .iter()
                .enumerate()
                .filter_map(|(index, slot)| slot.map(|entry| (index, entry.score())))
                .min_by_key(|&(_, score)| score);
            if let Some((index, least_score)) = least
                && incoming.score() > least_score
            {
                self.slots[index] = Some(incoming);
                self.evicted_blocks += 1;
            } else {
                self.untracked_dispatches += 1;
                self.untracked_guest_instructions += executed;
            }
        }

        fn snapshot(&self) -> HotBlockProfile {
            let mut blocks = self.slots.iter().flatten().copied().collect::<Vec<_>>();
            blocks.sort_unstable_by_key(|entry| Reverse(entry.score()));
            HotBlockProfile {
                enabled: true,
                recorded_dispatches: self.recorded_dispatches,
                recorded_guest_instructions: self.recorded_guest_instructions,
                untracked_dispatches: self.untracked_dispatches,
                untracked_guest_instructions: self.untracked_guest_instructions,
                evicted_blocks: self.evicted_blocks,
                blocks,
            }
        }
    }

    #[test]
    fn indexed_table_matches_the_linear_reference() {
        let mut profiler = HotBlockProfiler::default();
        profiler.enabled = true;
        let mut reference = Reference::new();
        // Deterministic LCG; more distinct keys than capacity so the run
        // exercises hits, empties, evictions and untracked dispatches.
        let mut seed = 0x1234_5678_9ABC_DEF0u64;
        let mut next = || {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            seed
        };
        for step in 0..5_000 {
            let key = (0x1521_57000 + (next() % 80) * 4, 64);
            let executed = 1 + (next() % 500) as usize;
            let source_bytes = (next() % 100) as usize;
            let native_bytes = (next() % 4000) as usize;
            profiler.record(key, executed, source_bytes, native_bytes);
            reference.record(key, executed, source_bytes, native_bytes);
            if step % 97 == 0 {
                assert_eq!(profiler.snapshot(true), reference.snapshot(), "step {step}");
            }
        }
        // Fill every remaining slot, then force evictions: every retained
        // entry scores at least one executed instruction, and the newcomer
        // executes far more than that.
        for step in 0..HOT_BLOCK_PROFILE_CAPACITY {
            let key = (0x1540_00000u64 + step as u64 * 8, 64);
            profiler.record(key, 1, 8, 8);
            reference.record(key, 1, 8, 8);
        }
        for step in 0..16 {
            let key = (0x1530_00000u64 + step as u64 * 8, 64);
            profiler.record(key, 10_000_000, 8, 8);
            reference.record(key, 10_000_000, 8, 8);
        }
        // A one-instruction newcomer cannot outrank the forced entries, so
        // it is counted as untracked instead.
        profiler.record((0x1000, 64), 1, 8, 8);
        reference.record((0x1000, 64), 1, 8, 8);
        assert_eq!(profiler.snapshot(true), reference.snapshot());
        assert!(profiler.evicted_blocks > 0);
        assert!(profiler.untracked_dispatches > 0);
    }

    #[test]
    fn hot_block_profiling_matches_the_interpreter() {
        // mov ecx, 5; xor eax, eax; L: add eax, 3; sub ecx, 1; jnz L; hlt.
        let mut code = vec![0xB9, 5, 0, 0, 0, 0x31, 0xC0];
        let head = 0x1000 + code.len() as u64;
        code.extend_from_slice(&[0x83, 0xC0, 0x03, 0x83, 0xE9, 0x01, 0x75]);
        let next = 0x1000 + code.len() as u64 + 1;
        code.push((head.wrapping_sub(next) as i64) as i8 as u8);
        code.push(0xF4);

        let mut dbt_memory = GuestMemory::new();
        dbt_memory
            .map_region_with_data(0x1000, code.len(), MemoryPermissions::READ_EXECUTE, &code)
            .unwrap();
        let mut interpreter_memory = GuestMemory::new();
        interpreter_memory
            .map_region_with_data(0x1000, code.len(), MemoryPermissions::READ_EXECUTE, &code)
            .unwrap();

        let mut engine = DbtEngine::new(64 * 1024).unwrap();
        engine.set_hot_block_profiling(true);
        let dbt = engine.run(&mut CpuState::new(0x1000, 0), &mut dbt_memory, 10_000);
        let interpreted =
            crate::cpu::Interpreter::new(CpuState::new(0x1000, 0), &mut interpreter_memory, 10_000)
                .run();

        assert_eq!(dbt.exit_reason, interpreted.exit_reason);
        assert_eq!(dbt.instructions_executed, interpreted.instructions_executed);
        assert_eq!(dbt.final_state, interpreted.final_state);
        assert_eq!(engine.metrics.interpreter_fallbacks, 0);
        let profile = engine.hot_block_profile();
        assert!(profile.enabled);
        assert_eq!(
            profile.recorded_dispatches,
            engine.metrics.dbt_dispatches as u64
        );
        assert_eq!(
            profile.recorded_guest_instructions,
            engine.metrics.instructions_executed as u64
        );
        assert!(!profile.blocks.is_empty());
    }
}
