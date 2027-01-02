const ENTRY: u64 = 0x1000;

#[test]
fn dword_regions_match_interpreter_at_wrap_alias_and_width_boundaries() {
    for tail in [[0x01, 0xc0], [0x2b, 0xc0], [0x03, 0xc1], [0x29, 0xc8]] {
        let mut code = vec![
            0x83, 0xc0, 1, // add eax, 1
            0x83, 0xe8, 2, // sub eax, 2
        ];
        code.extend(tail);
        code.extend([0x48, 0x83, 0xc0, 1, 0x48, 0x8b, 0x1a]); // add rax,1; mov rbx,[rdx]
        for budget in 1..=5 {
            let run = |regions: Option<bool>| {
                let (mut engine, mut cpu, mut memory) = fixture(&code);
                cpu.set(Register::Rax, u64::MAX);
                cpu.set(Register::Rcx, 0x8000_0001);
                if let Some(enabled) = regions {
                    engine.integer_regions = enabled;
                    engine.run(&mut cpu, &mut memory, budget)
                } else {
                    crate::cpu::Interpreter::new(cpu, &mut memory, budget).run()
                }
            };
            let expected = run(None);
            for enabled in [false, true] {
                let actual = run(Some(enabled));
                assert_eq!(actual.instructions_executed, expected.instructions_executed);
                assert_eq!(actual.exit_reason, expected.exit_reason);
                assert_eq!(actual.final_state, expected.final_state);
            }
        }
    }
}

#[test]
fn integer_regions_preserve_budget_cuts_wrap_and_fault_state() {
    let mut code = [0x48, 0x83, 0xc0, 1].repeat(17); // add rax, 1
    code.extend_from_slice(&[0x48, 0x2d, 2, 0, 0, 0]); // sub rax, 2
    code.extend_from_slice(&[0x48, 0x8b, 0x19]); // mov rbx, [rcx] (unmapped)
    for budget in 1..=19 {
        let run = |enabled| {
            let (mut engine, mut cpu, mut memory) = fixture(&code);
            engine.integer_regions = enabled;
            cpu.set(Register::Rax, u64::MAX - 15);
            let result = engine.run(&mut cpu, &mut memory, budget);
            (result, engine.metrics.native_bytes_emitted)
        };
        let (baseline, original_bytes) = run(false);
        let (actual, region_bytes) = run(true);
        assert_eq!(actual.exit_reason, baseline.exit_reason, "budget {budget}");
        assert_eq!(actual.final_state, baseline.final_state, "budget {budget}");
        assert_eq!(actual.instructions_executed, budget.min(18));
        if budget == 19 {
            assert!(matches!(actual.exit_reason, ExitReason::MemoryFault(_)));
            assert_eq!(actual.final_state.get(Register::Rax), u64::MAX);
            assert_eq!(actual.final_state.rip, ENTRY + 74);
            if wait_trace_ranges().is_empty() {
                assert!(region_bytes < original_bytes);
            }
        }
    }
}

#[test]
fn integer_region_loop_preserves_branch_flags_and_linked_execution() {
    let code = [
        0x48, 0x83, 0xe8, 1, // sub rax, 1
        0x48, 0x83, 0xe8, 1, // sub rax, 1
        0x75, 0xf6, // jnz entry
        0xf4,
    ];
    let (mut engine, mut cpu, mut memory) = fixture(&code);
    engine.integer_regions = true;
    cpu.set(Register::Rax, 200);
    let result = engine.run(&mut cpu, &mut memory, 1024);
    assert_eq!(result.exit_reason, ExitReason::Halt);
    assert_eq!(result.instructions_executed, 301);
    assert_eq!(cpu.get(Register::Rax), 0);
}

fn fixture(code: &[u8]) -> (DbtEngine, CpuState, GuestMemory) {
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(ENTRY, code.len(), MemoryPermissions::READ_EXECUTE, code)
        .unwrap();
    (
        DbtEngine::new(64 * 1024).unwrap(),
        CpuState::new(ENTRY, 0),
        memory,
    )
}

/// `mov eax, imm32; hlt`, with the immediate at `ENTRY + 1`.
fn mov_eax(imm: u8) -> [u8; 6] {
    [0xB8, imm, 0x00, 0x00, 0x00, 0xF4]
}

fn writable_fixture(code: &[u8]) -> (DbtEngine, GuestMemory) {
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(
            ENTRY,
            code.len(),
            MemoryPermissions::READ_WRITE_EXECUTE,
            code,
        )
        .unwrap();
    (DbtEngine::new(64 * 1024).unwrap(), memory)
}

fn rax_after_run(engine: &mut DbtEngine, memory: &mut GuestMemory, limit: usize) -> u64 {
    let mut cpu = CpuState::new(ENTRY, 0);
    let result = engine.run(&mut cpu, memory, limit);
    assert_eq!(result.exit_reason, ExitReason::Halt);
    cpu.get(Register::Rax)
}

#[test]
fn exclusive_retry_fetches_only_the_live_instruction() {
    let mut dense = [0x90; 32];
    dense[..4].copy_from_slice(&[0xf0, 0x0f, 0xc1, 0x08]);
    let (_, _, image) = fixture(&dense);
    let locked = decode_exclusive_retry(&image, ENTRY).unwrap();
    assert!(locked.lock);
    assert_eq!(locked.next_rip(), ENTRY + 4);

    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(ENTRY, 1, MemoryPermissions::READ_EXECUTE, &[0x0f])
        .unwrap();
    assert!(matches!(
        decode_exclusive_retry(&memory, ENTRY),
        Err(ExitReason::MemoryFault(MemoryError::UnmappedAddress(a))) if a == ENTRY + 1
    ));
    memory
        .map_region_with_data(ENTRY + 1, 1, MemoryPermissions::READ_EXECUTE, &[0x31])
        .unwrap();
    let insn = decode_exclusive_retry(&memory, ENTRY).unwrap();
    assert_eq!(insn.op, Op::Rdtsc);
    assert_eq!(insn.next_rip(), ENTRY + 2);
}

#[test]
#[ignore = "manual release timing for exclusive retry decoding"]
fn exclusive_retry_decode_timing() {
    use std::hint::black_box;
    let mut dense = [0x90; 64];
    dense[..4].copy_from_slice(&[0xf0, 0x0f, 0xc1, 0x08]);
    dense[16..18].copy_from_slice(&[0x0f, 0x31]);
    let (_, _, memory) = fixture(&dense);
    for block in [true, false] {
        let mut samples = Vec::new();
        for _ in 0..11 {
            let start = std::time::Instant::now();
            for i in 0..100_000 {
                let rip = black_box(ENTRY + (i & 1) * 16);
                let insn = if block {
                    let mut insns = Vec::new();
                    decode_block(&memory, rip, 1, &mut insns).unwrap();
                    insns[0]
                } else {
                    decode_exclusive_retry(&memory, rip).unwrap()
                };
                black_box(insn);
            }
            samples.push(start.elapsed().as_nanos() as f64 / 100_000.0);
        }
        samples.sort_by(f64::total_cmp);
        println!("block={block} median {} ns/decode", samples[5]);
    }
}

#[test]
fn decode_block_captures_only_the_complete_instructions_in_its_budget() {
    let mov_rax = [0x48, 0xB8, 1, 2, 3, 4, 5, 6, 7, 8];
    let mut code = mov_rax.repeat(MAX_BLOCK_INSTRUCTIONS);
    code.extend_from_slice(&mov_rax[..4]);
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(ENTRY, code.len(), MemoryPermissions::READ_EXECUTE, &code)
        .unwrap();

    let mut insns = Vec::new();
    for limit in [1, MAX_BLOCK_INSTRUCTIONS] {
        let block = decode_block(&memory, ENTRY, limit, &mut insns).unwrap();
        let len = limit * mov_rax.len();
        assert_eq!(insns.len(), limit);
        assert_eq!(block.next_rip, ENTRY + len as u64);
        assert_eq!(block.source.as_ref(), &code[..len]);
    }

    let partial = ENTRY + (MAX_BLOCK_INSTRUCTIONS * mov_rax.len()) as u64;
    assert!(matches!(
        decode_block(&memory, partial, 1, &mut insns),
        Err(ExitReason::MemoryFault(MemoryError::UnmappedAddress(address)))
            if address == ENTRY + code.len() as u64
    ));
}

#[test]
fn decode_block_reuses_a_dense_span_only_inside_its_region() {
    // One continuous instruction stream split over two adjacent executable
    // regions: the decoder may keep the first region's host span while
    // instruction starts stay inside it, but must resolve the next region at
    // the boundary instead of reading past the first region's storage.
    let mut code = [0x90u8; 20].to_vec();
    code.extend_from_slice(&[0x90; 10]);
    code.extend_from_slice(&mov_eax(7));
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(ENTRY, 20, MemoryPermissions::READ_EXECUTE, &code[..20])
        .unwrap();
    memory
        .map_region_with_data(
            ENTRY + 20,
            code.len() - 20,
            MemoryPermissions::READ_EXECUTE,
            &code[20..],
        )
        .unwrap();

    let mut insns = Vec::new();
    let block = decode_block(&memory, ENTRY, MAX_BLOCK_INSTRUCTIONS, &mut insns).unwrap();
    // Thirty NOPs, `mov eax, imm32` and `hlt`.
    assert_eq!(insns.len(), 32);
    assert_eq!(block.next_rip, ENTRY + code.len() as u64);
    assert_eq!(block.source.as_ref(), code.as_slice());
    assert_eq!(insns.last().map(|insn| insn.op), Some(Op::Hlt));
}

#[test]
fn dense_code_comparison_distinguishes_mismatch_from_ineligible_span() {
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(ENTRY, 0x1000, MemoryPermissions::READ_EXECUTE, &[1, 2, 3])
        .unwrap();
    let compare = |address, bytes: &[u8]| memory.contiguous_code_matches::<3>(address, bytes);
    assert_eq!(compare(ENTRY, &[1, 2, 3]), Some(true));
    assert_eq!(compare(ENTRY, &[1, 2, 4]), Some(false));
    assert_eq!(compare(ENTRY + 1, &[2, 3]), Some(true));
    assert_eq!(compare(ENTRY, &[1, 2, 3, 0]), None);
    assert_eq!(compare(ENTRY + 0xfff, &[0, 0]), None);
    assert_eq!(compare(u64::MAX, &[0]), None);
    assert_eq!(compare(ENTRY, &[]), None);
}

#[test]
fn cached_block_rechecks_execute_and_guard_on_byte_identical_mappings() {
    let code = mov_eax(7);
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(ENTRY, 0x1000, MemoryPermissions::READ_EXECUTE, &code)
        .unwrap();
    let mut engine = DbtEngine::new(64 * 1024).unwrap();
    assert_eq!(rax_after_run(&mut engine, &mut memory, 16), 7);
    assert_eq!(rax_after_run(&mut engine, &mut memory, 16), 7);

    let execute_only = MemoryPermissions {
        read: false,
        ..MemoryPermissions::READ_EXECUTE
    };
    let end = ENTRY + 0x1000;
    memory
        .protect_committed_range(ENTRY, end, execute_only)
        .unwrap();
    assert_eq!(rax_after_run(&mut engine, &mut memory, 16), 7);
    assert_eq!(engine.metrics.cache_hits, 2);

    for (permissions, guard, required) in [
        (MemoryPermissions::READ_EXECUTE, true, "guard"),
        (MemoryPermissions::READ_ONLY, false, "execute"),
    ] {
        memory
            .protect_committed_range_with_guard(ENTRY, end, permissions, guard)
            .unwrap();
        let mut cpu = CpuState::new(ENTRY, 0);
        let result = engine.run(&mut cpu, &mut memory, 16);
        assert_eq!(result.instructions_executed, 0);
        assert_eq!(
            result.exit_reason,
            ExitReason::MemoryFault(MemoryError::PermissionViolation {
                address: ENTRY,
                required,
            })
        );
    }
    assert_eq!(engine.metrics.cache_hits, 2);
}

#[test]
fn cached_block_rechecks_execute_after_first_overlapping_mapping_ends() {
    use crate::memory::PROCESS_HEAP;

    const BASE: u64 = 0x0000_0003_0000_0000;
    let code = mov_eax(7);
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(BASE, 2, MemoryPermissions::READ_EXECUTE, &code[..2])
        .unwrap();
    memory
        .map_region_with_data(
            BASE + 2,
            code.len() - 2,
            MemoryPermissions::READ_EXECUTE,
            &code[2..],
        )
        .unwrap();

    let mut engine = DbtEngine::new(64 * 1024).unwrap();
    for _ in 0..2 {
        let mut cpu = CpuState::new(BASE, 0);
        let result = engine.run(&mut cpu, &mut memory, 16);
        assert_eq!(result.exit_reason, ExitReason::Halt);
        assert_eq!(cpu.get(Register::Rax), 7);
    }
    assert_eq!(engine.metrics.cache_hits, 1);

    // Growing an empty heap block at a shared base leaves the first mapping
    // in place. The heap supplies the byte-identical tail without execute
    // permission.
    let mut overlap = GuestMemory::new();
    overlap
        .map_region(ENTRY, 1, MemoryPermissions::NO_ACCESS)
        .unwrap();
    overlap
        .map_region_with_data(BASE, 2, MemoryPermissions::READ_EXECUTE, &code[..2])
        .unwrap();
    assert_eq!(overlap.map_heap_allocation(PROCESS_HEAP, 0), Ok(BASE));
    assert_eq!(
        overlap.resize_heap_allocation(PROCESS_HEAP, BASE, code.len(), true),
        Ok(BASE)
    );
    overlap.write_bytes(BASE + 2, &code[2..]).unwrap();
    let mut bytes = [0; 6];
    overlap.read_bytes(BASE, &mut bytes).unwrap();
    assert_eq!(bytes, code);

    let mut cpu = CpuState::new(BASE, 0);
    let result = engine.run(&mut cpu, &mut overlap, 16);
    assert_eq!(result.instructions_executed, 0);
    assert_eq!(
        result.exit_reason,
        ExitReason::MemoryFault(MemoryError::PermissionViolation {
            address: BASE + 2,
            required: "execute",
        })
    );
    assert_eq!(engine.metrics.cache_hits, 1);
}

#[test]
fn profile_reports_translation_cache_and_native_activity() {
    let (mut engine, mut memory) = writable_fixture(&mov_eax(1));
    engine.set_profiling(true);
    assert_eq!(rax_after_run(&mut engine, &mut memory, 16), 1);
    assert_eq!(rax_after_run(&mut engine, &mut memory, 16), 1);
    let profile = engine.profile();
    assert_eq!(profile.translations, 1);
    assert_eq!(
        engine.metrics.blocks_compiled,
        profile.translations as usize
    );
    assert_eq!(profile.translated_guest_instructions, 2);
    assert_eq!(profile.verified_cache_bytes, mov_eax(1).len() as u64);
    assert_eq!(profile.guest_memory_helper_calls, 0);
    assert!(profile.block_selection_ns >= profile.translation_ns);
    assert!(
        profile.translation_ns >= profile.decode_ns + profile.codegen_ns + profile.jit_publish_ns
    );
    assert!(profile.translation_ns > 0);
    // Very short native dispatches can fall below clock resolution.
    // Accumulate additional verified executions before requiring
    // a nonzero elapsed duration.
    for _ in 0..1024 {
        if engine.profile().dispatch_ns > 0 {
            break;
        }
        assert_eq!(rax_after_run(&mut engine, &mut memory, 16), 1);
    }
    assert!(engine.profile().dispatch_ns > 0);
}

/// `mov eax, 1`: no helper call, memory operand or static successor. With
/// a one-instruction block limit the emitted code is position-independent
/// and safe to persist.
fn portable_program() -> [u8; 5] {
    [0xB8, 1, 0, 0, 0]
}

fn portable_result(engine: &mut DbtEngine, memory: &mut GuestMemory) -> ExecutionResult {
    let mut cpu = CpuState::new(ENTRY, 0);
    let result = engine.run(&mut cpu, memory, 1);
    assert_eq!(result.exit_reason, ExitReason::StepLimitExceeded);
    assert_eq!(result.instructions_executed, 1);
    assert_eq!(cpu.get(Register::Rax), 1);
    result
}

fn cache_root(name: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "xenora-dbt-engine-cache-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&path);
    path
}

#[test]
fn persistent_cache_restores_a_verified_block_with_equal_results() {
    let root = cache_root("warm-equivalence");
    let code = portable_program();
    let identity = default_identity(&code);
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(ENTRY, code.len(), MemoryPermissions::READ_EXECUTE, &code)
        .unwrap();
    let mut cold = DbtEngine::new(64 * 1024).unwrap();
    cold.attach_persistent_cache(
        PersistentTranslationCache::open(&root, CacheLimits::default()).unwrap(),
        identity.clone(),
    );
    let cold_result = portable_result(&mut cold, &mut memory);
    assert_eq!(cold.persistent_cache_snapshot().unwrap().writes, 1);

    let mut warm = DbtEngine::new(64 * 1024).unwrap();
    warm.attach_persistent_cache(
        PersistentTranslationCache::open(&root, CacheLimits::default()).unwrap(),
        identity,
    );
    let warm_result = portable_result(&mut warm, &mut memory);
    assert_eq!(warm_result.exit_reason, cold_result.exit_reason);
    assert_eq!(
        warm_result.instructions_executed,
        cold_result.instructions_executed
    );
    assert_eq!(warm.persistent_cache_snapshot().unwrap().hits, 1);
    assert_eq!(warm.persistent_cache_snapshot().unwrap().writes, 0);
    std::fs::remove_dir_all(root).unwrap();
}

/// Opt-in timing for the persistent translation cache: the same set of
/// distinct blocks is translated with no cache, translated with a cold
/// cache (translation + insert), and re-selected with a warm cache
/// (lookup + verification + publication). Run in release on an idle
/// host:
///
/// ```text
/// cargo test --release -p xenora-loader --lib persistent_cache_timing -- --ignored --nocapture
/// ```
///
/// Every block is checked: each run must halt after executing its own
/// two instructions, and the cache counters must show exactly the
/// expected writes and hits.
#[test]
#[ignore = "manual persistent-cache timing run; release build on an otherwise idle host"]
fn persistent_cache_timing() {
    use std::time::Instant;

    const BLOCKS: usize = 512;
    // One `mov eax, imm32` per page-sized region: a single-instruction
    // block whose emitted code is portable (no helper call, memory
    // operand, static successor or host exit address), exactly the
    // `portable_program` shape the cache accepts.
    let mut memory = GuestMemory::new();
    let mut code = Vec::with_capacity(BLOCKS * 5);
    for index in 0..BLOCKS {
        let mut block = [0xB8, 0x00, 0x00, 0x00, 0x00];
        block[1..5].copy_from_slice(&(index as u32).to_le_bytes());
        code.extend_from_slice(&block);
        memory
            .map_region_with_data(
                ENTRY + (index as u64) * 0x1000,
                block.len(),
                MemoryPermissions::READ_EXECUTE,
                &block,
            )
            .unwrap();
    }
    let identity = default_identity(&code);

    let run_all = |engine: &mut DbtEngine, memory: &mut GuestMemory| {
        for index in 0..BLOCKS {
            let mut cpu = CpuState::new(ENTRY + (index as u64) * 0x1000, 0);
            let result = engine.run(&mut cpu, memory, 1);
            assert_eq!(
                result.exit_reason,
                ExitReason::StepLimitExceeded,
                "block {index}"
            );
            assert_eq!(result.instructions_executed, 1, "block {index}");
            assert_eq!(cpu.get(Register::Rax), index as u64, "block {index}");
        }
    };
    let median = |mut samples: Vec<f64>| {
        samples.sort_by(f64::total_cmp);
        samples[samples.len() / 2]
    };

    let mut plain_samples = Vec::new();
    let mut cold_samples = Vec::new();
    let mut warm_samples = Vec::new();
    for sample in 0..5 {
        let started = Instant::now();
        let mut plain = DbtEngine::new(4 * 1024 * 1024).unwrap();
        run_all(&mut plain, &mut memory);
        plain_samples.push(started.elapsed().as_nanos() as f64 / BLOCKS as f64);

        let root = cache_root(&format!("timing-cold-{sample}"));
        let started = Instant::now();
        let mut cold = DbtEngine::new(4 * 1024 * 1024).unwrap();
        cold.attach_persistent_cache(
            PersistentTranslationCache::open(&root, CacheLimits::default()).unwrap(),
            identity.clone(),
        );
        run_all(&mut cold, &mut memory);
        cold_samples.push(started.elapsed().as_nanos() as f64 / BLOCKS as f64);
        assert_eq!(
            cold.persistent_cache_snapshot().unwrap().writes,
            BLOCKS as u64
        );

        let started = Instant::now();
        let mut warm = DbtEngine::new(4 * 1024 * 1024).unwrap();
        warm.attach_persistent_cache(
            PersistentTranslationCache::open(&root, CacheLimits::default()).unwrap(),
            identity.clone(),
        );
        run_all(&mut warm, &mut memory);
        warm_samples.push(started.elapsed().as_nanos() as f64 / BLOCKS as f64);
        let snapshot = warm.persistent_cache_snapshot().unwrap();
        assert_eq!(snapshot.hits, BLOCKS as u64);
        assert_eq!(snapshot.writes, 0);
        std::fs::remove_dir_all(root).unwrap();
    }
    let (plain, cold_insert, warm_hit) = (
        median(plain_samples),
        median(cold_samples),
        median(warm_samples),
    );
    println!(
        "dbt-cache blocks={BLOCKS} plain_ns_per_block={plain:.0} cold_insert_ns_per_block={cold_insert:.0} warm_hit_ns_per_block={warm_hit:.0} warm_vs_plain={:.3} warm_vs_cold_insert={:.3}",
        warm_hit / plain,
        warm_hit / cold_insert,
    );
}

#[test]
fn modified_guest_code_rejects_the_cached_block() {
    let root = cache_root("modified-code");
    let code = portable_program();
    let identity = default_identity(&code);
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(
            ENTRY,
            code.len(),
            MemoryPermissions::READ_WRITE_EXECUTE,
            &code,
        )
        .unwrap();
    let mut cold = DbtEngine::new(64 * 1024).unwrap();
    cold.attach_persistent_cache(
        PersistentTranslationCache::open(&root, CacheLimits::default()).unwrap(),
        identity.clone(),
    );
    portable_result(&mut cold, &mut memory);
    memory.write_u8(ENTRY, 0x90).unwrap();

    let mut warm = DbtEngine::new(64 * 1024).unwrap();
    warm.attach_persistent_cache(
        PersistentTranslationCache::open(&root, CacheLimits::default()).unwrap(),
        identity,
    );
    let mut cpu = CpuState::new(ENTRY, 0);
    assert_eq!(
        warm.run(&mut cpu, &mut memory, 1).exit_reason,
        ExitReason::PersistentCacheRejected
    );
    assert!(warm.persistent_cache_error().unwrap().contains("changed"));
    assert_eq!(warm.persistent_cache_snapshot().unwrap().rejections, 1);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn corrupt_cached_code_is_rejected_instead_of_executed() {
    let root = cache_root("corrupt-code");
    let code = portable_program();
    let identity = default_identity(&code);
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(ENTRY, code.len(), MemoryPermissions::READ_EXECUTE, &code)
        .unwrap();
    let mut cold = DbtEngine::new(64 * 1024).unwrap();
    cold.attach_persistent_cache(
        PersistentTranslationCache::open(&root, CacheLimits::default()).unwrap(),
        identity.clone(),
    );
    portable_result(&mut cold, &mut memory);
    let cache = PersistentTranslationCache::open(&root, CacheLimits::default()).unwrap();
    let mut bytes = cache.test_last_entry_payload().expect("stored entry");
    *bytes.last_mut().unwrap() ^= 1;
    assert!(cache.test_overwrite_last_entry_payload(&bytes));

    let mut warm = DbtEngine::new(64 * 1024).unwrap();
    warm.attach_persistent_cache(
        PersistentTranslationCache::open(&root, CacheLimits::default()).unwrap(),
        identity,
    );
    let mut cpu = CpuState::new(ENTRY, 0);
    assert_eq!(
        warm.run(&mut cpu, &mut memory, 1).exit_reason,
        ExitReason::PersistentCacheRejected
    );
    assert!(warm.persistent_cache_error().unwrap().contains("malformed"));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn tampered_native_words_with_recomputed_digests_are_not_executed() {
    let root = cache_root("tampered-recomputed");
    let code = portable_program();
    let identity = default_identity(&code);
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(ENTRY, code.len(), MemoryPermissions::READ_EXECUTE, &code)
        .unwrap();
    let mut cold = DbtEngine::new(64 * 1024).unwrap();
    cold.attach_persistent_cache(
        PersistentTranslationCache::open(&root, CacheLimits::default()).unwrap(),
        identity.clone(),
    );
    portable_result(&mut cold, &mut memory);
    let cache = PersistentTranslationCache::open(&root, CacheLimits::default()).unwrap();
    let mut bytes = cache.test_last_entry_payload().expect("stored entry");
    tamper_native_with_valid_digests(&mut bytes);
    assert!(cache.test_overwrite_last_entry_payload(&bytes));

    let mut warm = DbtEngine::new(64 * 1024).unwrap();
    warm.attach_persistent_cache(
        PersistentTranslationCache::open(&root, CacheLimits::default()).unwrap(),
        identity,
    );
    let mut cpu = CpuState::new(ENTRY, 0);
    let result = warm.run(&mut cpu, &mut memory, 1);
    assert_eq!(result.exit_reason, ExitReason::PersistentCacheRejected);
    assert_eq!(result.instructions_executed, 0);
    assert!(
        warm.persistent_cache_error()
            .unwrap()
            .contains("fresh translation")
    );
    let snapshot = warm.persistent_cache_snapshot().unwrap();
    assert_eq!(snapshot.hits, 0);
    assert_eq!(snapshot.rejections, 1);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn blocks_with_host_helpers_are_not_persisted() {
    // mov eax, [0x2000]; add eax, 1; mov [0x2000], eax; hlt. Every
    // guest-memory access calls a host helper, so the emitted words hold
    // host code pointers and cannot be written to the portable cache.
    let root = cache_root("helpers");
    let code = [
        0x8B, 0x05, 0xFA, 0x0F, 0x00, 0x00, 0x83, 0xC0, 0x01, 0x89, 0x05, 0xF1, 0x0F, 0x00, 0x00,
        0xF4,
    ];
    let identity = default_identity(&code);
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(ENTRY, code.len(), MemoryPermissions::READ_EXECUTE, &code)
        .unwrap();
    memory
        .map_region(0x2000, 4, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory.write_u32(0x2000, 0x1122_3344).unwrap();
    let mut engine = DbtEngine::new(64 * 1024).unwrap();
    engine.attach_persistent_cache(
        PersistentTranslationCache::open(&root, CacheLimits::default()).unwrap(),
        identity,
    );
    let mut cpu = CpuState::new(ENTRY, 0);
    let result = engine.run(&mut cpu, &mut memory, 16);
    assert_eq!(result.exit_reason, ExitReason::Halt);
    assert_eq!(cpu.get(Register::Rax), 0x1122_3345);
    assert_eq!(engine.persistent_cache_snapshot().unwrap().writes, 0);
    assert_eq!(engine.persistent_cache_error(), None);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn profile_counts_each_checked_guest_memory_helper_once() {
    // mov eax, [0x2000]; add eax, 1; mov [0x2000], eax; hlt.
    let code = [
        0x8B, 0x05, 0xFA, 0x0F, 0x00, 0x00, 0x83, 0xC0, 0x01, 0x89, 0x05, 0xF1, 0x0F, 0x00, 0x00,
        0xF4,
    ];
    let (mut engine, mut memory) = writable_fixture(&code);
    engine.set_profiling(true);
    memory
        .map_region(0x2000, 4, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory.write_u32(0x2000, 0x1122_3344).unwrap();
    assert_eq!(rax_after_run(&mut engine, &mut memory, 16), 0x1122_3345);
    assert_eq!(memory.read_u32(0x2000).unwrap(), 0x1122_3345);
    assert_eq!(rax_after_run(&mut engine, &mut memory, 16), 0x1122_3346);
    let profile = engine.profile();
    assert_eq!(profile.guest_memory_helper_calls, 4);
    assert_eq!(profile.translations, 1);
    assert_eq!(profile.translated_guest_instructions, 4);
    assert_eq!(profile.verified_cache_bytes, code.len() as u64);
}

/// Two mirrored spans keep alternating loads inline: the first access to
/// each region calls the probe once, and every later access alternates
/// between the two mirror entries without a helper call. A single-entry
/// mirror would call the probe on all four loads.
#[test]
fn alternating_loads_hit_both_mirrored_spans_inline() {
    let _exclusive = crate::scheduler::ConcurrentOverride::set(false);
    // mov eax, [0x2000]; mov ebx, [0x3000]; mov ecx, [0x2000];
    // mov edx, [0x3000]; hlt  (absolute SIB addressing).
    let code = [
        0x8B, 0x04, 0x25, 0x00, 0x20, 0x00, 0x00, 0x8B, 0x1C, 0x25, 0x00, 0x30, 0x00, 0x00, 0x8B,
        0x0C, 0x25, 0x00, 0x20, 0x00, 0x00, 0x8B, 0x14, 0x25, 0x00, 0x30, 0x00, 0x00, 0xF4,
    ];
    let (mut engine, mut memory) = writable_fixture(&code);
    engine.set_profiling(true);
    memory
        .map_region_with_data(0x2000, 16, MemoryPermissions::READ_WRITE, &[0x11; 16])
        .unwrap();
    memory
        .map_region_with_data(0x3000, 16, MemoryPermissions::READ_WRITE, &[0x22; 16])
        .unwrap();
    let mut cpu = CpuState::new(ENTRY, 0);
    let result = engine.run(&mut cpu, &mut memory, 16);
    assert_eq!(result.exit_reason, ExitReason::Halt);
    assert_eq!(cpu.get(Register::Rax), 0x1111_1111);
    assert_eq!(cpu.get(Register::Rbx), 0x2222_2222);
    assert_eq!(cpu.get(Register::Rcx), 0x1111_1111);
    assert_eq!(cpu.get(Register::Rdx), 0x2222_2222);
    assert_eq!(
        engine.profile().guest_memory_helper_calls, 2,
        "one probe per region; the alternating repeats must hit the mirror"
    );
}

#[test]
fn profile_ratios_match_the_code_cache_and_emitted_bytes() {
    let (mut engine, mut memory) = writable_fixture(&mov_eax(7));
    engine.set_profiling(true);
    assert_eq!(rax_after_run(&mut engine, &mut memory, 16), 7);
    let profile = engine.profile();
    let used = engine.jit.used();
    let capacity = engine.jit.capacity();
    assert_eq!(profile.code_cache_used_bytes, used);
    assert_eq!(profile.code_cache_capacity_bytes, capacity);
    assert_eq!(
        profile.code_cache_utilization_ppm,
        (u128::from(used as u64) * 1_000_000 / u128::from(capacity as u64)) as u64
    );
    assert_eq!(
        profile.emitted_native_bytes_per_guest_instruction_ppm,
        (u128::from(engine.metrics.native_bytes_emitted as u64) * 1_000_000 / 2) as u64
    );
}

#[test]
fn timing_collection_is_opt_in() {
    let (mut engine, mut memory) = writable_fixture(&mov_eax(1));
    assert_eq!(rax_after_run(&mut engine, &mut memory, 16), 1);
    let profile = engine.profile();
    assert_eq!(profile.block_selection_ns, 0);
    assert_eq!(profile.translation_ns, 0);
    assert_eq!(profile.dispatch_ns, 0);
    assert_eq!(profile.guest_memory_helper_calls, 0);
    assert_eq!(profile.translations, 1);
}

#[test]
fn unchanged_code_stays_cached() {
    let (mut engine, mut memory) = writable_fixture(&mov_eax(1));
    assert_eq!(rax_after_run(&mut engine, &mut memory, 16), 1);
    assert_eq!(rax_after_run(&mut engine, &mut memory, 16), 1);
    assert_eq!(engine.metrics.blocks_compiled, 1);
    assert_eq!(engine.metrics.cache_hits, 1);
    assert_eq!(engine.metrics.blocks_invalidated, 0);
}

#[test]
fn hot_block_profiling_is_opt_in_and_resettable() {
    let (mut engine, mut memory) = writable_fixture(&mov_eax(1));
    assert_eq!(
        rax_after_run(&mut engine, &mut memory, MAX_BLOCK_INSTRUCTIONS),
        1
    );
    let profile = engine.hot_block_profile();
    assert!(!profile.enabled);
    assert_eq!(profile.recorded_dispatches, 0);
    assert!(profile.blocks.is_empty());

    engine.set_hot_block_profiling(true);
    engine.reset_hot_block_profile();
    assert_eq!(
        rax_after_run(&mut engine, &mut memory, MAX_BLOCK_INSTRUCTIONS),
        1
    );
    let profile = engine.hot_block_profile();
    assert!(profile.enabled);
    assert_eq!(profile.recorded_dispatches, 1);
    assert_eq!(profile.recorded_guest_instructions, 2);
    assert_eq!(profile.untracked_dispatches, 0);
    assert_eq!(profile.evicted_blocks, 0);
    assert_eq!(profile.blocks.len(), 1);
    let entry = profile.blocks[0];
    assert_eq!(entry.start_rip, ENTRY);
    assert_eq!(entry.block_limit, MAX_BLOCK_INSTRUCTIONS);
    assert_eq!(entry.executions, 1);
    assert_eq!(entry.guest_instructions, 2);
    assert_eq!(entry.source_bytes, mov_eax(1).len());
    assert!(entry.native_bytes > 0);

    engine.reset_hot_block_profile();
    let reset = engine.hot_block_profile();
    assert!(reset.enabled);
    assert_eq!(reset.recorded_dispatches, 0);
    assert!(reset.blocks.is_empty());
}

#[test]
fn hot_block_profiling_counts_every_block_in_a_loop() {
    let code = counted_loop(200);
    let expected = interpreted(&code, MemoryPermissions::READ_EXECUTE, 10_000);
    let mut memory = link_memory(&code, MemoryPermissions::READ_EXECUTE);
    let mut engine = DbtEngine::new(256 * 1024).unwrap();
    engine.set_block_linking(true);
    engine.set_hot_block_profiling(true);
    let mut cpu = link_cpu();
    let result = engine.run(&mut cpu, &mut memory, 10_000);
    assert_eq!(outcome(result, &memory), expected);
    assert_eq!(engine.link_metrics.links_followed, 0);
    assert_eq!(engine.link_metrics.links_installed, 0);

    let profile = engine.hot_block_profile();
    assert_eq!(engine.metrics.dbt_dispatches, 201);
    assert_eq!(
        profile.recorded_dispatches,
        engine.metrics.dbt_dispatches as u64
    );
    assert_eq!(profile.recorded_guest_instructions, 603);
    assert_eq!(profile.untracked_dispatches, 0);
    assert_eq!(profile.evicted_blocks, 0);
    assert_eq!(profile.blocks.len(), 3);
    assert_eq!(profile.blocks[0].start_rip, ENTRY + 7);
    assert_eq!(profile.blocks[0].executions, 199);
    assert_eq!(profile.blocks[0].guest_instructions, 597);
    assert_eq!(profile.blocks[0].source_bytes, 10);
    for pair in profile.blocks.windows(2) {
        assert!(pair[0].score() >= pair[1].score());
    }
}

#[test]
fn hot_block_profile_is_bounded_and_sorted() {
    let count = HOT_BLOCK_PROFILE_CAPACITY + 8;
    let mut code = Vec::new();
    for _ in 0..count {
        code.extend_from_slice(&[0xE9, 0, 0, 0, 0]);
    }
    code.push(0xF4);
    for index in 0..count {
        let next = ENTRY + ((index + 1) * 5) as u64;
        let next_ip = ENTRY + (index * 5 + 5) as u64;
        let displacement = (next as i64 - next_ip as i64) as i32;
        code[index * 5 + 1..index * 5 + 5].copy_from_slice(&displacement.to_le_bytes());
    }

    let (mut engine, mut memory) = writable_fixture(&code);
    engine.set_hot_block_profiling(true);
    let mut cpu = CpuState::new(ENTRY, 0);
    let result = engine.run(&mut cpu, &mut memory, count + 1);
    assert_eq!(result.exit_reason, ExitReason::Halt);
    assert_eq!(result.instructions_executed, count + 1);

    let profile = engine.hot_block_profile();
    assert_eq!(profile.recorded_dispatches, (count + 1) as u64);
    assert_eq!(profile.recorded_guest_instructions, (count + 1) as u64);
    assert_eq!(profile.blocks.len(), HOT_BLOCK_PROFILE_CAPACITY);
    assert_eq!(profile.evicted_blocks, 9);
    assert_eq!(profile.untracked_dispatches, 0);
    for pair in profile.blocks.windows(2) {
        assert!(pair[0].score() >= pair[1].score());
    }
}

#[test]
fn hot_block_profiling_follows_retranslation_at_the_same_address() {
    let (mut engine, mut memory) = writable_fixture(&mov_eax(1));
    engine.set_hot_block_profiling(true);
    assert_eq!(rax_after_run(&mut engine, &mut memory, 16), 1);
    memory.write_bytes(ENTRY + 1, &[2]).unwrap();
    assert_eq!(rax_after_run(&mut engine, &mut memory, 16), 2);
    assert_eq!(engine.metrics.blocks_compiled, 2);
    assert_eq!(engine.metrics.blocks_invalidated, 1);

    let profile = engine.hot_block_profile();
    assert_eq!(profile.recorded_dispatches, 2);
    assert_eq!(profile.recorded_guest_instructions, 4);
    assert_eq!(profile.blocks.len(), 1);
    assert_eq!(profile.blocks[0].executions, 2);
    assert_eq!(profile.blocks[0].guest_instructions, 4);
    assert_eq!(profile.blocks[0].source_bytes, mov_eax(1).len());
}

#[test]
fn hot_block_profiling_restores_the_linking_preference() {
    let code = counted_loop(200);
    let (mut engine, mut memory) = writable_fixture(&code);
    engine.set_hot_block_profiling(true);
    let result = engine.run(&mut CpuState::new(ENTRY, 0), &mut memory, 10_000);
    assert_eq!(result.exit_reason, ExitReason::Halt);
    assert_eq!(engine.link_metrics.links_followed, 0);
    assert_eq!(engine.link_metrics.links_installed, 0);

    engine.set_hot_block_profiling(false);
    let result = engine.run(&mut CpuState::new(ENTRY, 0), &mut memory, 10_000);
    assert_eq!(result.exit_reason, ExitReason::Halt);
    assert!(
        engine.link_metrics.links_followed >= 190,
        "{:?}",
        engine.link_metrics
    );
}

#[test]
fn fault_guard_scratch_capacity_is_reused_without_stale_positions() {
    // mov eax, [rip + 0]; hlt. The memory access emits a fault guard.
    let code = [0x8B, 0x05, 0, 0, 0, 0, 0xF4];
    let (mut engine, memory) = writable_fixture(&code);
    assert_eq!(engine.fault_guard_scratch.len(), 0);
    let first = engine.compile_block(ENTRY, &memory, 16).unwrap();
    let capacity = engine.fault_guard_scratch.capacity();
    assert!(capacity > 0);
    assert_eq!(engine.fault_guard_scratch.len(), 0);

    let second = engine.compile_block(ENTRY, &memory, 16).unwrap();
    assert_eq!(engine.fault_guard_scratch.capacity(), capacity);
    assert_eq!(engine.fault_guard_scratch.len(), 0);
    assert_eq!(first.start, second.start);
}

#[test]
fn rewritten_code_is_translated_again() {
    let (mut engine, mut memory) = writable_fixture(&mov_eax(1));
    assert_eq!(rax_after_run(&mut engine, &mut memory, 16), 1);
    memory.write_bytes(ENTRY + 1, &[2]).unwrap();
    assert_eq!(rax_after_run(&mut engine, &mut memory, 16), 2);
    assert_eq!(engine.metrics.blocks_compiled, 2);
    assert_eq!(engine.metrics.blocks_invalidated, 1);
    // The new translation is cached in turn.
    assert_eq!(rax_after_run(&mut engine, &mut memory, 16), 2);
    assert_eq!(engine.metrics.blocks_compiled, 2);
}

#[test]
fn rewriting_the_last_byte_of_a_block_is_detected() {
    let (mut engine, mut memory) = writable_fixture(&mov_eax(1));
    assert_eq!(rax_after_run(&mut engine, &mut memory, 16), 1);
    // HLT becomes NOP, so the block now runs off the end of the mapping.
    memory.write_bytes(ENTRY + 5, &[0x90]).unwrap();
    let mut cpu = CpuState::new(ENTRY, 0);
    let result = engine.run(&mut cpu, &mut memory, 16);
    assert!(matches!(result.exit_reason, ExitReason::MemoryFault(_)));
    assert_eq!(engine.metrics.blocks_invalidated, 1);
}

#[test]
fn budget_limited_block_is_checked_against_current_bytes() {
    let (mut engine, mut memory) = writable_fixture(&mov_eax(1));
    for expected in [1, 3] {
        let mut cpu = CpuState::new(ENTRY, 0);
        let result = engine.run(&mut cpu, &mut memory, 1);
        assert_eq!(result.exit_reason, ExitReason::StepLimitExceeded);
        assert_eq!(cpu.get(Register::Rax), expected);
        memory.write_bytes(ENTRY + 1, &[3]).unwrap();
    }
    assert_eq!(engine.metrics.blocks_invalidated, 1);
}

#[test]
fn another_address_space_does_not_reuse_a_block() {
    let (mut engine, mut first) = writable_fixture(&mov_eax(1));
    let (_, mut second) = writable_fixture(&mov_eax(7));
    assert_eq!(rax_after_run(&mut engine, &mut first, 16), 1);
    assert_eq!(rax_after_run(&mut engine, &mut second, 16), 7);

    let mut unmapped = GuestMemory::new();
    let mut cpu = CpuState::new(ENTRY, 0);
    let result = engine.run(&mut cpu, &mut unmapped, 16);
    assert!(matches!(result.exit_reason, ExitReason::MemoryFault(_)));
}

#[test]
fn cached_block_obeys_remaining_budget() {
    let code = [
        0x48, 0x83, 0xC0, 0x80, // add rax, -128
        0x48, 0x83, 0xE8, 0xFF, // sub rax, -1
        0x48, 0x83, 0xE8, 0x02, // sub rax, 2
        0xF4, // hlt
    ];
    let (mut engine, initial, mut memory) = fixture(&code);

    let whole = engine.run(&mut initial.clone(), &mut memory, 16);
    assert_eq!(whole.instructions_executed, 4);
    assert_eq!(whole.exit_reason, ExitReason::Halt);
    assert_eq!(whole.final_state.get(Register::Rax), (-129_i64) as u64);

    for _ in 0..2 {
        let mut cpu = initial.clone();
        let limited = engine.run(&mut cpu, &mut memory, 2);
        assert_eq!(limited.instructions_executed, 2);
        assert_eq!(limited.exit_reason, ExitReason::StepLimitExceeded);
        assert_eq!(cpu.rip, ENTRY + 8);
        assert_eq!(cpu.get(Register::Rax), (-127_i64) as u64);

        let resumed = engine.run(&mut cpu, &mut memory, 2);
        assert_eq!(resumed.instructions_executed, 2);
        assert_eq!(resumed.exit_reason, ExitReason::Halt);
        assert_eq!(resumed.final_state, whole.final_state);
    }
    assert_eq!(engine.metrics.blocks_compiled, 3);
    assert_eq!(engine.metrics.cache_misses, 3);
    assert_eq!(engine.metrics.cache_hits, 2);
}

#[test]
fn budget_does_not_decode_a_later_unsupported_opcode() {
    let code = [
        0x48, 0x83, 0xC0, 0x01, // add rax, 1
        0xCC, // int3 (unsupported)
    ];
    let (mut engine, mut cpu, mut memory) = fixture(&code);
    let limited = engine.run(&mut cpu, &mut memory, 1);
    assert_eq!(limited.exit_reason, ExitReason::StepLimitExceeded);
    assert_eq!(limited.instructions_executed, 1);
    assert_eq!(cpu.rip, ENTRY + 4);
    assert_eq!(cpu.get(Register::Rax), 1);
    let unsupported = engine.run(&mut cpu, &mut memory, 1);
    assert_eq!(
        unsupported.exit_reason,
        ExitReason::IllegalInstruction(0xCC)
    );
    assert_eq!(unsupported.instructions_executed, 0);
}

#[test]
fn breakpoint_fault_context_is_checked_and_does_not_change_execution() {
    let (mut engine, mut cpu, mut memory) = fixture(&[0xcc]);
    memory
        .map_region(0x3000, 16, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory.write_u64(0x3000, 0x1234).unwrap();
    memory.write_u64(0x3008, 0x5678).unwrap();
    cpu.set(Register::Rsp, 0x3000);
    cpu.set(Register::Rax, 0x8004_0154);
    cpu.set(Register::Rcx, 0x42);
    let report = guest_fault_context(&cpu, &memory);
    assert!(report.contains("rip=0x1000 rsp=0x3000 rax=0x80040154"));
    assert!(report.contains("rcx=0x42"));
    assert!(report.contains("stack=[0x1234,0x5678,unreadable,unreadable]"));
    let result = engine.run(&mut cpu, &mut memory, 1);
    assert_eq!(result.exit_reason, ExitReason::IllegalInstruction(0xcc));
    assert_eq!(cpu.rip, ENTRY);
}

#[test]
fn completed_store_survives_the_next_fault_or_budget_boundary() {
    for native in [false, true] {
        for (tail, fault) in [
            (&[0xcc][..], ExitReason::IllegalInstruction(0xcc)),
            (
                &[0xb8, 1][..],
                ExitReason::MemoryFault(MemoryError::UnmappedAddress(ENTRY + 5)),
            ),
            (
                &[0x48, 0x8b, 0x02, 0xf4][..],
                ExitReason::MemoryFault(MemoryError::UnmappedAddress(0x4000)),
            ),
        ] {
            for budget in [0, 1, 16] {
                // mov [rcx], rax; then an illegal, truncated or faulting instruction.
                let code = [&[0x48, 0x89, 0x01][..], tail].concat();
                let (mut engine, mut cpu, mut memory) = fixture(&code);
                memory
                    .map_region(0x3000, 8, MemoryPermissions::READ_WRITE)
                    .unwrap();
                cpu.set(Register::Rax, 0x1234);
                cpu.set(Register::Rcx, 0x3000);
                cpu.set(Register::Rdx, 0x4000);
                let mut expected = cpu.clone();
                if budget > 0 {
                    expected.rip += 3;
                }
                let result = if native {
                    engine.run(&mut cpu, &mut memory, budget)
                } else {
                    crate::cpu::Interpreter::new(cpu, &mut memory, budget).run()
                };
                assert_eq!(result.instructions_executed, budget.min(1));
                assert_eq!(
                    result.exit_reason,
                    if budget <= 1 {
                        ExitReason::StepLimitExceeded
                    } else {
                        fault
                    }
                );
                assert_eq!(result.final_state, expected);
                assert_eq!(
                    memory.read_u64(0x3000).unwrap(),
                    if budget == 0 { 0 } else { 0x1234 }
                );
            }
        }
    }
}

#[test]
fn hlt_preserves_first_memory_fault() {
    let code = [
        0x48, 0x8B, 0x01, // mov rax, [rcx]
        0x48, 0x8B, 0x02, // mov rax, [rdx]
        0xF4, // hlt
    ];
    let (mut engine, mut cpu, mut memory) = fixture(&code);
    cpu.set(Register::Rcx, 0x2000);
    cpu.set(Register::Rdx, 0x3000);
    let result = engine.run(&mut cpu, &mut memory, 16);
    assert_eq!(
        result.exit_reason,
        ExitReason::MemoryFault(MemoryError::UnmappedAddress(0x2000))
    );
}

#[test]
fn no_base_sib_computes_displacement_without_base() {
    // mov rax, [0x2000]; hlt
    let code = [
        0x48, 0x8B, 0x04, 0x25, 0x00, 0x20, 0, 0,    // mov rax, [0x2000]
        0xF4, // hlt
    ];
    let (mut engine, mut cpu, mut memory) = fixture(&code);
    memory
        .map_region(0x2000, 16, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory.write_u64(0x2000, 0x1122_3344_5566_7788).unwrap();
    let result = engine.run(&mut cpu, &mut memory, 16);
    assert_eq!(result.exit_reason, ExitReason::Halt);
    assert_eq!(cpu.get(Register::Rax), 0x1122_3344_5566_7788);
}

#[test]
fn sib_store_executes_through_the_native_dbt() {
    // mov [rsp + 0x20], rbx; hlt. The SIB store form that the static
    // probe used to report as a startup blocker.
    let code = [
        0x48, 0x89, 0x5c, 0x24, 0x20, // mov [rsp + 0x20], rbx
        0xF4, // hlt
    ];
    let (mut engine, mut cpu, mut memory) = fixture(&code);
    const STACK: u64 = 0x4000;
    const STORED_ADDR: u64 = 0x4020;
    const STORED_VALUE: u64 = 0x1122_3344_5566_7788;
    cpu.set(Register::Rsp, STACK);
    cpu.set(Register::Rbx, STORED_VALUE);
    memory
        .map_region(STACK, 0x100, MemoryPermissions::READ_WRITE)
        .unwrap();
    let result = engine.run(&mut cpu, &mut memory, 16);
    assert_eq!(result.exit_reason, ExitReason::Halt);
    assert_eq!(memory.read_u64(STORED_ADDR).unwrap(), STORED_VALUE);
}

/// A 32-bit MOVSX destination holds a 32-bit result, so the upper half of
/// the register must be cleared.
///
/// The encodings are `movsbl eax, bl` (0F BE C3) and
/// `movsbq rdx, bl` (48 0F BE D3), as produced by LLVM 23.1.6
/// `llvm-mc -show-encoding`. With `bl = 0xFF` the 32-bit destination holds
/// 0x00000000ffffffff while the 64-bit destination holds the sign
/// extension across all 64 bits.
///
/// Per Intel SDM Volume 1, "Address Calculations in 64-Bit Mode": "32-bit
/// operands generate a 32-bit result, zero-extended to a 64-bit result in
/// the destination general-purpose register."
#[test]
fn movsx_to_a_32_bit_destination_clears_the_upper_half() {
    // mov rbx, 0xffffffffffffffff (48 BB <imm64>)
    // movsbl eax, bl (0F BE C3)
    // movsbq rdx, bl (48 0F BE D3)
    let mut code = vec![0x48, 0xBB];
    code.extend_from_slice(&u64::MAX.to_le_bytes());
    code.extend_from_slice(&[0x0F, 0xBE, 0xC3]);
    code.extend_from_slice(&[0x48, 0x0F, 0xBE, 0xD3]);
    code.push(0xF4); // hlt

    let (mut engine, mut cpu, mut memory) = fixture(&code);
    cpu.set(Register::Rbx, u64::MAX);
    let result = engine.run(&mut cpu, &mut memory, 16);

    assert_eq!(result.exit_reason, ExitReason::Halt);
    assert_eq!(result.final_state.get(Register::Rax), 0x0000_0000_ffff_ffff);
    assert_eq!(result.final_state.get(Register::Rdx), 0xffff_ffff_ffff_ffff);
}

/// A 32-bit MOVSX destination from a 16-bit source also holds a 32-bit
/// result.
///
/// The encodings are `movswl eax, bx` (0F BF C3) and
/// `movswq rdx, bx` (48 0F BF D3), as produced by LLVM 23.1.6
/// `llvm-mc -show-encoding`.
#[test]
fn movsx_from_a_word_to_a_32_bit_destination_clears_the_upper_half() {
    // mov rbx, 0xffffffffffffffff (48 BB <imm64>)
    // movswl eax, bx (0F BF C3)
    // movswq rdx, bx (48 0F BF D3)
    let mut code = vec![0x48, 0xBB];
    code.extend_from_slice(&u64::MAX.to_le_bytes());
    code.extend_from_slice(&[0x0F, 0xBF, 0xC3]);
    code.extend_from_slice(&[0x48, 0x0F, 0xBF, 0xD3]);
    code.push(0xF4); // hlt

    let (mut engine, mut cpu, mut memory) = fixture(&code);
    cpu.set(Register::Rbx, u64::MAX);
    let result = engine.run(&mut cpu, &mut memory, 16);

    assert_eq!(result.exit_reason, ExitReason::Halt);
    assert_eq!(result.final_state.get(Register::Rax), 0x0000_0000_ffff_ffff);
    assert_eq!(result.final_state.get(Register::Rdx), 0xffff_ffff_ffff_ffff);
}

/// The same 32-bit destination rule applies to the memory source forms.
///
/// The encodings are `movsbl eax, byte [rdi]` (0F BE 07) and
/// `movsbq rdx, byte [rdi]` (48 0F BE 17), as produced by LLVM 23.1.6
/// `llvm-mc -show-encoding`.
#[test]
fn movsx_from_memory_to_a_32_bit_destination_clears_the_upper_half() {
    // mov rdi, 0x4000 (48 BF <imm64>)
    // movsbl eax, byte [rdi] (0F BE 07)
    // movsbq rdx, byte [rdi] (48 0F BE 17)
    let mut code = vec![0x48, 0xBF];
    code.extend_from_slice(&0x4000u64.to_le_bytes());
    code.extend_from_slice(&[0x0F, 0xBE, 0x07]);
    code.extend_from_slice(&[0x48, 0x0F, 0xBE, 0x17]);
    code.push(0xF4); // hlt

    let (mut engine, mut cpu, mut memory) = fixture(&code);
    memory
        .map_region(0x4000, 0x100, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory.write_u8(0x4000, 0xFF).unwrap();
    let result = engine.run(&mut cpu, &mut memory, 16);

    assert_eq!(result.exit_reason, ExitReason::Halt);
    assert_eq!(result.final_state.get(Register::Rax), 0x0000_0000_ffff_ffff);
    assert_eq!(result.final_state.get(Register::Rdx), 0xffff_ffff_ffff_ffff);
}

#[test]
fn indirect_call_target_fault_leaves_guest_stack_unchanged() {
    // call qword ptr [rip + 0x1000]; hlt. The IAT slot is outside the
    // mapped code region, so the read must fault before the push.
    let code = [0xFF, 0x15, 0x00, 0x10, 0x00, 0x00, 0xF4];
    let (mut engine, mut cpu, mut memory) = fixture(&code);
    memory
        .map_region(0x3000, 0x100, MemoryPermissions::READ_WRITE)
        .unwrap();
    cpu.set(Register::Rsp, 0x3080);
    let result = engine.run(&mut cpu, &mut memory, 16);
    assert_eq!(
        result.exit_reason,
        ExitReason::MemoryFault(MemoryError::UnmappedAddress(ENTRY + 0x1006))
    );
    assert_eq!(cpu.get(Register::Rsp), 0x3080);
}

#[test]
fn indirect_register_call_preserves_stack_and_target() {
    // mov rax, 0x2000; call rax; hlt. 0x2000 is unmapped in this fixture,
    // so the translated call must fault after pushing and leave RIP at the
    // trampoline rather than executing translated bytes at an unknown address.
    let code = [
        0x48, 0xB8, 0x00, 0x20, 0, 0, 0, 0, 0, 0, // mov rax, 0x2000
        0xFF, 0xD0, // call rax
        0xF4, // hlt
    ];
    let (mut engine, mut cpu, mut memory) = fixture(&code);
    memory
        .map_region(0x3000, 0x100, MemoryPermissions::READ_WRITE)
        .unwrap();
    cpu.set(Register::Rsp, 0x3080);
    let result = engine.run(&mut cpu, &mut memory, 16);
    // The call itself succeeds; the next dispatch faults on unmapped code.
    assert!(
        matches!(result.exit_reason, ExitReason::MemoryFault(_)),
        "unexpected exit: {:?}",
        result.exit_reason
    );
    assert_eq!(cpu.get(Register::Rsp), 0x3078);
    assert_eq!(memory.read_u64(0x3078).unwrap(), ENTRY + 12);
}

#[test]
fn wave55_hosted_capacity_is_bounded_and_configurable() {
    assert_eq!(hosted_jit_capacity(Some(8u64 << 30), None), 32 * JIT_MIB);
    assert_eq!(hosted_jit_capacity(Some(16u64 << 30), None), 64 * JIT_MIB);
    assert_eq!(hosted_jit_capacity(Some(24u64 << 30), None), 96 * JIT_MIB);
    assert_eq!(hosted_jit_capacity(Some(64u64 << 30), None), 128 * JIT_MIB);
    assert_eq!(hosted_jit_capacity(Some(1), None), 8 * JIT_MIB);
    assert_eq!(hosted_jit_capacity(None, None), 16 * JIT_MIB);
    assert_eq!(hosted_jit_capacity(None, Some("1")), JIT_MIB);
    assert_eq!(hosted_jit_capacity(None, Some("256")), 256 * JIT_MIB);
    assert_eq!(hosted_jit_capacity(None, Some("257")), 257 * JIT_MIB);
    assert_eq!(hosted_jit_capacity(None, Some("1024")), 1024 * JIT_MIB);
    for invalid in ["0", "1025", "garbage", "-1"] {
        assert_eq!(hosted_jit_capacity(None, Some(invalid)), 16 * JIT_MIB);
    }
}

#[test]
fn dbt_pressure_explicit_profile_caps_host_and_override() {
    use std::ffi::OsStr;
    for (requested, capacity_mib) in [("8gib", 32), ("16gib", 64), ("24gib", 96)] {
        let profile = MemoryProfile::parse(Some(OsStr::new(requested))).unwrap();
        assert_eq!(
            profiled_jit_capacity(profile, Some(32 << 30), Some("256")),
            capacity_mib * JIT_MIB
        );
        assert_eq!(
            profiled_jit_capacity(profile, Some(6 << 30), None),
            24 * JIT_MIB
        );
        assert_eq!(profiled_jit_capacity(profile, None, None), 16 * JIT_MIB);
        assert_eq!(
            profiled_jit_capacity(profile, Some(32 << 30), Some("1")),
            JIT_MIB
        );
    }
    assert_eq!(
        MemoryProfile::parse(Some(OsStr::new("8gb"))),
        Err(JitError::InvalidMemoryProfile)
    );
    assert_eq!(
        profiled_jit_capacity(MemoryProfile::Auto, Some(48 << 30), Some("256")),
        256 * JIT_MIB
    );
}

#[test]
fn dbt_pressure_retires_and_rebuilds_linked_native_guest_code() {
    use crate::dbt_pressure::Pressure;
    use std::time::Duration;

    let code = counted_loop(10_000);
    let (_, initial, mut memory) = fixture(&code);
    let budget = 60_000;
    let expected = interpreted_with_cpu(
        initial.clone(),
        &code,
        MemoryPermissions::READ_EXECUTE,
        budget,
    );
    assert_eq!(expected.final_state.get(Register::Rax), 30_000);
    let mut engine = DbtEngine::new_with_native_branch_publication(4 * JIT_MIB).unwrap();
    let initial_pressure = PressureSample::default();
    let now = Instant::now();
    engine.cache_pressure = Some(CachePressure::new(initial_pressure));
    let warning = initial_pressure.record(Pressure::Warning);
    engine.simulated_pressure = [(initial_pressure, now), (warning, now)].into();

    let mut cpu = initial.clone();
    let first = engine.run(&mut cpu, &mut memory, budget);
    assert_eq!(first.exit_reason, ExitReason::Halt);
    assert_eq!(first.final_state, expected.final_state);
    assert!(engine.link_metrics.links_followed > 0);
    assert!(engine.native_branch_publications() > 0);
    assert!(
        engine.pressure_polls > 1,
        "long linked chains need safe points"
    );
    assert!(engine.pressure_retires_pending_link);
    assert_eq!(engine.jit_recycles(), 1);

    let mut cpu = initial.clone();
    let rebuilt = engine.run(&mut cpu, &mut memory, budget);
    assert_eq!(
        engine.profile().code_cache_publication_limit_bytes,
        2 * JIT_MIB
    );
    assert_eq!(engine.jit_recycles(), 1);
    assert_eq!(rebuilt.exit_reason, first.exit_reason);
    assert_eq!(rebuilt.final_state, first.final_state);
    assert_eq!(rebuilt.instructions_executed, first.instructions_executed);

    let critical = warning.record(Pressure::Critical);
    let mut cpu = initial.clone();
    engine.simulated_pressure = [(critical, now)].into();
    let stopped = engine.run_slice(&mut cpu, GuestAccess::Exclusive(&mut memory), 5);
    assert_eq!(stopped.exit_reason, ExitReason::StepLimitExceeded);
    assert_eq!(engine.profile().code_cache_publication_limit_bytes, JIT_MIB);
    assert_eq!(engine.jit_recycles(), 2);

    let normal = critical.record(Pressure::Normal);
    engine.simulated_pressure = [(normal, now)].into();
    let _ = engine.run_slice(&mut cpu, GuestAccess::Exclusive(&mut memory), 5);
    assert_eq!(engine.profile().code_cache_publication_limit_bytes, JIT_MIB);

    let mut cpu = initial;
    engine.simulated_pressure = [(normal, now + Duration::from_secs(30))].into();
    let recovered = engine.run(&mut cpu, &mut memory, budget);
    assert_eq!(engine.jit_recycles(), 2);
    assert_eq!(
        engine.profile().code_cache_publication_limit_bytes,
        4 * JIT_MIB
    );
    assert_eq!(recovered.exit_reason, first.exit_reason);
    assert_eq!(recovered.final_state, first.final_state);
    assert_eq!(recovered.instructions_executed, first.instructions_executed);
}

#[test]
fn dbt_pressure_preserves_current_epoch_when_inactive_pages_can_be_advised() {
    use crate::dbt_pressure::Pressure;

    // div rcx; hlt -- register-only shared semantics (still a
    // fallback; 8-bit ADD became native with the narrow-ALU
    // lowering). RAX holds the dividend, RCX the divisor.
    let (_, initial, mut memory) = fixture(&[0x48, 0xF7, 0xF1, 0xF4]);
    let mut engine = DbtEngine::new_with_native_branch_publication(4 * JIT_MIB).unwrap();
    // A large prior epoch leaves written pages behind after ordinary
    // recycling. Its padding is never entered.
    engine
        .jit
        .emit_block(&vec![0xD503_201F; engine.jit.capacity() / size_of::<u32>()])
        .unwrap();
    // Recreate the pre-discard recycle residue this test is about:
    // plain `clear()` retires the epoch but leaves
    // `written_since_discard` at the large prior-epoch value, so the
    // inactive suffix still spans (used, capacity). Production
    // `recycle_jit` now advises MADV_FREE itself via `discard_code`,
    // which resets that counter — the residue is set up directly.
    engine.retire_translations();
    engine.jit.clear();
    engine
        .select_block(ENTRY, &memory, MAX_BLOCK_INSTRUCTIONS)
        .unwrap();
    let cached = engine.block_cache.get(&ENTRY).unwrap();
    let links = cached.links;
    let code = cached.code;
    assert!(!links.is_null());
    // SAFETY: the link record belongs to the current epoch.
    let handle = unsafe { (*links).target.native_block.unwrap() };
    let operands = engine.links.records().decoded_blocks[0].as_ptr();
    let used = engine.jit.used();

    let initial_pressure = PressureSample::default();
    engine.cache_pressure = Some(CachePressure::new(initial_pressure));
    let warning = initial_pressure.record(Pressure::Warning);
    let now = Instant::now();
    // SAFETY: the current cached block owns this slot, just as on a
    // dispatcher miss. The raw pointer is never dereferenced after retire.
    let mut missed = unsafe { &raw mut (*links).slots[0] };
    let live_slot = missed;
    engine.apply_cache_pressure(warning, || now, &mut missed);

    assert_eq!(missed, live_slot);
    assert_eq!(engine.jit.publication_limit(), 2 * JIT_MIB);
    assert_eq!(engine.jit_recycles(), 1);
    assert_eq!(engine.jit.used(), used);
    assert_eq!(engine.jit.entry_ptr(handle), Ok(code));
    assert_eq!(engine.block_cache.get(&ENTRY).unwrap().links, links);
    assert_eq!(engine.links.records().decoded_blocks[0].as_ptr(), operands);

    // Poll the same pressure through run, so no host notification can
    // interfere with the test.
    engine.simulated_pressure = [(warning, now)].into();
    let mut cpu = initial.clone();
    cpu.set(Register::Rax, 84);
    cpu.set(Register::Rcx, 2);
    let hits = engine.metrics.cache_hits;
    let outcome = engine.run(&mut cpu, &mut memory, 100);
    assert_eq!(outcome.exit_reason, ExitReason::Halt);
    assert_eq!(outcome.instructions_executed, 2);
    assert_eq!(outcome.final_state.get(Register::Rax), 42);
    assert_eq!(engine.metrics.cache_hits, hits + 1);

    // The prior suffix is gone. Escalation takes the full retirement
    // path and must invalidate all routes into the old epoch.
    let critical = warning.record(Pressure::Critical);
    engine.apply_cache_pressure(critical, || now, &mut missed);
    assert!(missed.is_null());
    assert_eq!(engine.jit.publication_limit(), JIT_MIB);
    assert_eq!(engine.jit_recycles(), 2);
    assert!(engine.block_cache.is_empty());
    assert!(engine.links.chunks_len() == 0);
    assert!(engine.links.records().decoded_blocks.is_empty());
    assert_eq!(
        engine.jit.entry_ptr(handle),
        Err(JitError::InvalidCodeHandle)
    );

    engine.simulated_pressure = [(critical, now)].into();
    let mut cpu = initial;
    cpu.set(Register::Rax, 84);
    cpu.set(Register::Rcx, 2);
    let rebuilt = engine.run(&mut cpu, &mut memory, 100);
    assert_eq!(rebuilt.exit_reason, outcome.exit_reason);
    assert_eq!(rebuilt.instructions_executed, outcome.instructions_executed);
    assert_eq!(rebuilt.final_state, outcome.final_state);
    assert_eq!(
        engine.jit.entry_ptr(handle),
        Err(JitError::InvalidCodeHandle)
    );
}

#[test]
fn failed_publication_preserves_a_siblings_newer_link_record() {
    let arena = SharedLinkArena::new();
    let sibling = arena.clone();
    for start in 0..LINK_CHUNK - 1 {
        arena.allocate(start as u64, false);
    }
    let older = arena.allocate(0x1000, false);
    let newer = sibling.allocate(0x2000, false);
    sibling.finish_publication(newer, Ok(())).unwrap();
    assert!(matches!(
        arena.finish_publication::<()>(older, Err(JitError::InvalidCodeHandle)),
        Err(ExitReason::JitCacheExhausted)
    ));
    assert_eq!(arena.chunks_len(), 2);
    assert_eq!(arena.used(), 1);
    assert_ne!(arena.allocate(0x3000, false), newer);
    // SAFETY: the published record remains owned by the live arena.
    assert_eq!(unsafe { (*newer).target.start }, 0x2000);
}

#[test]
fn cached_helper_survives_translating_worker_exit() {
    let (mut engine, mut cpu, mut memory) = fixture(&[0x48, 0xf7, 0xf1, 0xf4]);
    let mut worker = engine.sibling();
    worker
        .select_block(ENTRY, &memory, MAX_BLOCK_INSTRUCTIONS)
        .unwrap();
    let operands = worker.links.records().decoded_blocks[0].as_ptr();
    drop(worker);
    assert_eq!(engine.links.records().decoded_blocks[0].as_ptr(), operands);
    cpu.set(Register::Rax, 84);
    cpu.set(Register::Rcx, 2);
    let result = engine.run(&mut cpu, &mut memory, 100);
    assert_eq!(result.exit_reason, ExitReason::Halt);
    assert_eq!(result.instructions_executed, 2);
    assert_eq!(result.final_state.get(Register::Rax), 42);
    assert_eq!(engine.metrics.cache_hits, 1);
}

#[test]
fn decode_scratch_survives_retry_without_overwriting_helper_operands() {
    let code = [
        0xB8, 7, 0, 0, 0, 0xF4, // mov eax, 7; hlt
        0x48, 0xF7, 0xF1, 0xF4, // shared div rcx; hlt
        0x90, 0x48, 0xB8, 1, // nop; truncated mov rax, imm64
    ];
    let helper = ENTRY + 6;
    let retry = ENTRY + 10;
    let tail = ENTRY + code.len() as u64;
    let (mut engine, _, mut memory) = fixture(&code);
    engine
        .select_block(ENTRY, &memory, MAX_BLOCK_INSTRUCTIONS)
        .unwrap();
    let scratch = engine.decode_scratch.as_ptr();
    assert!(engine.links.records().decoded_blocks.is_empty());

    let code_used = engine.jit.used();
    engine.jit.set_publication_limit(code_used);
    assert!(matches!(
        engine.select_block(helper, &memory, MAX_BLOCK_INSTRUCTIONS),
        Err(ExitReason::JitCacheExhausted)
    ));
    assert!(engine.links.records().decoded_blocks.is_empty());
    assert_eq!(engine.jit.used(), code_used);
    engine.jit.set_publication_limit(engine.jit.capacity());
    engine
        .select_block(helper, &memory, MAX_BLOCK_INSTRUCTIONS)
        .unwrap();
    assert_eq!(engine.decode_scratch.as_ptr(), scratch);
    assert_eq!(engine.links.records().decoded_blocks.len(), 1);
    let operands = engine.links.records().decoded_blocks[0].as_ptr();
    assert_ne!(operands, scratch);

    assert!(matches!(
        engine.select_block(retry, &memory, MAX_BLOCK_INSTRUCTIONS),
        Err(ExitReason::MemoryFault(MemoryError::UnmappedAddress(address))) if address == tail
    ));
    assert_eq!(engine.decode_scratch.as_ptr(), scratch);
    assert_eq!(engine.decode_scratch.len(), 1);

    let remainder = [0, 0, 0, 0, 0, 0, 0, 0xF4];
    memory
        .map_region_with_data(
            tail,
            remainder.len(),
            MemoryPermissions::READ_EXECUTE,
            &remainder,
        )
        .unwrap();
    let mut cpu = CpuState::new(retry, 0);
    let result = engine.run(&mut cpu, &mut memory, 100);
    assert_eq!(result.exit_reason, ExitReason::Halt);
    assert_eq!(result.instructions_executed, 3);
    assert_eq!(result.final_state.get(Register::Rax), 1);
    assert_eq!(engine.decode_scratch.as_ptr(), scratch);

    let mut cpu = CpuState::new(helper, 0);
    cpu.set(Register::Rax, 84);
    cpu.set(Register::Rcx, 2);
    let hits = engine.metrics.cache_hits;
    let result = engine.run(&mut cpu, &mut memory, 100);
    assert_eq!(result.exit_reason, ExitReason::Halt);
    assert_eq!(result.instructions_executed, 2);
    assert_eq!(result.final_state.get(Register::Rax), 42);
    assert_eq!(engine.metrics.cache_hits, hits + 1);
    assert_eq!(engine.links.records().decoded_blocks.len(), 1);
    assert_eq!(engine.links.records().decoded_blocks[0].as_ptr(), operands);
}

#[test]
fn only_shared_semantics_blocks_keep_decoded_instructions() {
    // A linkable native block with a checked read, followed by a block whose
    // register-only DIV calls the shared semantics with an instruction
    // pointer (8-bit ADD is native now). RCX=2 preset: 41 / 2 = 20.
    let code = [
        0x48, 0x8B, 0x05, 0x06, 0, 0, 0, // mov rax, [rip + 6]
        0xEB, 0x00, // jmp to the next instruction
        0x48, 0xF7, 0xF1, // div rcx
        0xF4, // hlt
        41, 0, 0, 0, 0, 0, 0, 0, // data
    ];
    let (mut engine, mut initial, mut memory) = fixture(&code);
    initial.set(Register::Rcx, 2);
    let expected =
        interpreted_with_cpu(initial.clone(), &code, MemoryPermissions::READ_EXECUTE, 100);
    assert_eq!(expected.exit_reason, ExitReason::Halt);
    assert_eq!(expected.final_state.get(Register::Rax), 20);
    for _ in 0..2 {
        let mut cpu = initial.clone();
        let actual = engine.run(&mut cpu, &mut memory, 100);
        assert_eq!(actual.exit_reason, expected.exit_reason);
        assert_eq!(actual.final_state, expected.final_state);
        assert_eq!(actual.instructions_executed, 4);
        let profile = engine.profile();
        assert_eq!(profile.cached_source_bytes, 13);
        // Only the shared DIV embeds its instruction address; the native HLT
        // beside it is not retained.
        assert_eq!(profile.retained_instruction_bytes, size_of::<Insn>());
    }
    assert_eq!(engine.metrics.blocks_compiled, 2);
    assert_eq!(engine.metrics.interpreter_fallbacks, 2);

    engine.recycle_jit();
    assert_eq!(engine.profile().retained_instruction_bytes, 0);
    assert_eq!(engine.profile().cached_source_bytes, 0);
    let mut cpu = initial;
    let actual = engine.run(&mut cpu, &mut memory, 100);
    assert_eq!(actual.exit_reason, expected.exit_reason);
    assert_eq!(actual.final_state, expected.final_state);
    assert_eq!(actual.instructions_executed, 4);
}

#[test]
fn retained_helper_instructions_exclude_native_neighbours() {
    // One block: 62 native NOPs, a shared DIV, and HLT. Only the DIV embeds
    // its instruction address, so only it may be retained; copying the whole
    // block would pin all 64 instructions for the engine's life.
    let mut code = vec![0x90u8; 62];
    code.extend_from_slice(&[0x48, 0xF7, 0xF1, 0xF4]); // div rcx; hlt
    let (mut engine, _, memory) = fixture(&code);
    engine
        .select_block(ENTRY, &memory, MAX_BLOCK_INSTRUCTIONS)
        .unwrap();
    let profile = engine.profile();
    assert_eq!(profile.retained_instruction_bytes, size_of::<Insn>());
    assert_eq!(engine.links.records().decoded_blocks.len(), 1);
    assert_eq!(engine.links.records().decoded_blocks[0].len(), 1);
}

#[test]
fn wave55_recycle_discards_link_targets_and_recompiles() {
    let code = counted_loop(200);
    let (mut engine, mut cpu, mut memory) = fixture(&code);
    let first = engine.run(&mut cpu, &mut memory, 10_000);
    assert_eq!(first.exit_reason, ExitReason::Halt);
    assert_eq!(cpu.get(Register::Rax), 600);
    assert!(engine.link_metrics.links_followed > 0);
    engine.recycle_jit();
    assert!(engine.block_cache.is_empty());
    assert!(engine.limited_block_cache.is_empty());
    assert!(engine.links.records().decoded_blocks.is_empty());
    assert!(engine.links.chunks_len() == 0);
    assert!(engine.code_pages.runs.is_empty());
    assert_eq!(engine.jit.used(), 0);
    let mut fresh = CpuState::new(ENTRY, 0);
    let second = engine.run(&mut fresh, &mut memory, 10_000);
    assert_eq!(second.exit_reason, ExitReason::Halt);
    assert_eq!(second.final_state, first.final_state);
    assert_eq!(second.instructions_executed, first.instructions_executed);
}

#[test]
fn failed_publications_release_only_unpublished_link_records() {
    // Each block ends at a conditional jump with two distinct static
    // successors. Outgoing links exercise the native branch emitter.
    const BLOCK: [u8; 9] = [0xB8, 7, 0, 0, 0, 0x74, 1, 0x90, 0xF4];
    let code = BLOCK.repeat(LINK_CHUNK + 1);
    for native in [false, true] {
        let (mut engine, mut cpu, mut memory) = fixture(&code);
        engine.native_branch_publication = native;
        let hard_limit = engine.jit.capacity();
        for published in [0, 1, LINK_CHUNK] {
            engine.jit.set_publication_limit(hard_limit);
            for index in 0..published {
                let address = ENTRY + (index * BLOCK.len()) as u64;
                assert!(
                    engine
                        .select_block(address, &memory, MAX_BLOCK_INSTRUCTIONS)
                        .is_ok()
                );
            }
            let chunks = engine.links.chunks_len();
            let used = engine.links.used();
            let jit_used = engine.jit.used();
            let existing = engine.block_cache.get(&ENTRY).map(|block| block.links);
            let failed_address = ENTRY + (published * BLOCK.len()) as u64;
            engine.jit.set_publication_limit(jit_used);
            for _ in 0..=LINK_CHUNK {
                assert!(matches!(
                    engine.select_block(failed_address, &memory, MAX_BLOCK_INSTRUCTIONS),
                    Err(ExitReason::JitCacheExhausted)
                ));
                assert_eq!(
                    (engine.links.chunks_len(), engine.links.used()),
                    (chunks, used)
                );
                assert_eq!(engine.jit.used(), jit_used);
                assert!(!engine.block_cache.contains_key(&failed_address));
                assert_eq!(
                    engine.block_cache.get(&ENTRY).map(|block| block.links),
                    existing
                );
            }
        }

        engine.jit.set_publication_limit(hard_limit);
        cpu.rip = ENTRY + (LINK_CHUNK * BLOCK.len()) as u64;
        let budget = MAX_BLOCK_INSTRUCTIONS * 2;
        let result = engine.run(&mut cpu, &mut memory, budget);
        assert_eq!(result.exit_reason, ExitReason::Halt);
        assert_eq!(result.final_state.get(Register::Rax), 7);
        let mut first = CpuState::new(ENTRY, 0);
        let cache_hits = engine.metrics.cache_hits;
        let result = engine.run(&mut first, &mut memory, budget);
        assert_eq!(result.exit_reason, ExitReason::Halt);
        assert_eq!(result.final_state.get(Register::Rax), 7);
        assert!(engine.metrics.cache_hits > cache_hits);
    }
}

#[test]
fn wave55_recycles_small_cache_without_losing_guest_state() {
    const BLOCKS: usize = 128;
    const ADDS: usize = 16;
    let block_len = ADDS * 4 + 5;
    let mut code = vec![0u8; BLOCKS * block_len];
    for block in 0..BLOCKS {
        let start = block * block_len;
        for add in 0..ADDS {
            let at = start + add * 4;
            code[at..at + 4].copy_from_slice(&[0x48, 0x83, 0xC0, 0x01]);
        }
        let at = start + ADDS * 4;
        if block + 1 == BLOCKS {
            code[at] = 0xF4;
        } else {
            let next = (block + 1) * block_len;
            let rel = next as i32 - (at + 5) as i32;
            code[at] = 0xE9;
            code[at + 1..at + 5].copy_from_slice(&rel.to_le_bytes());
        }
    }
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(ENTRY, code.len(), MemoryPermissions::READ_EXECUTE, &code)
        .unwrap();
    let mut engine = DbtEngine::new(16 * 1024).unwrap();
    engine.set_jit_recycling(true);
    let mut cpu = CpuState::new(ENTRY, 0);
    let result = engine.run(&mut cpu, &mut memory, BLOCKS * ADDS * 2);
    assert_eq!(result.exit_reason, ExitReason::Halt);
    assert_eq!(cpu.get(Register::Rax), (BLOCKS * ADDS) as u64);
    assert!(engine.jit_recycles() > 0);
    assert!(engine.jit.used() <= engine.jit.capacity());
}

// Finite independently authored workload, no commercial program input.
fn wave104_finite_counted_workload(count: u32) {
    let mut code = counted_loop(1);
    code[1..5].copy_from_slice(&count.to_le_bytes());
    let expected = 3 * count as usize + 3;
    let (mut engine, mut cpu, mut memory) = fixture(&code);
    let result = engine.run(&mut cpu, &mut memory, expected + 1);
    assert_eq!(result.exit_reason, ExitReason::Halt);
    assert_eq!(result.instructions_executed, expected);
    assert_eq!(cpu.get(Register::Rax), u64::from(count) * 3);
    assert_eq!(cpu.get(Register::Rcx), 0);
    eprintln!("wave104-retired={}", result.instructions_executed);
}

#[test]
fn wave104_finite_counter_correctness() {
    wave104_finite_counted_workload(10000);
}

#[test]
#[ignore = "manual finite 186M-instruction software CPU stress test"]
fn wave104_long_retirement_stress() {
    wave104_finite_counted_workload(62_000_000);
}

#[test]
fn wave90_native_branch_recycling_preserves_guest_state() {
    let code = counted_loop(200);
    let (mut engine, mut cpu, mut memory) = fixture(&code);
    engine.native_branch_publication = true;
    let first = engine.run(&mut cpu, &mut memory, 10_000);
    assert_eq!(first.exit_reason, ExitReason::Halt);
    assert_eq!(cpu.get(Register::Rax), 600);
    assert!(engine.link_metrics.links_followed > 0);
    assert!(engine.native_branch_publications() > 0);
    engine.recycle_jit();
    assert!(engine.block_cache.is_empty());
    assert!(engine.limited_block_cache.is_empty());
    assert!(engine.links.records().decoded_blocks.is_empty());
    assert!(engine.links.chunks_len() == 0);
    assert!(engine.code_pages.runs.is_empty());
    assert_eq!(engine.jit.used(), 0);
    let mut fresh = CpuState::new(ENTRY, 0);
    let second = engine.run(&mut fresh, &mut memory, 10_000);
    assert_eq!(second.exit_reason, ExitReason::Halt);
    assert_eq!(second.final_state, first.final_state);
    assert_eq!(second.instructions_executed, first.instructions_executed);
}

#[test]
fn exhausted_code_cache_reports_a_distinct_exit_reason() {
    const BLOCKS: usize = 128;
    const ADDS: usize = 16;
    let block_len = ADDS * 4 + 5;
    let mut code = vec![0u8; BLOCKS * block_len];
    for block in 0..BLOCKS {
        let start = block * block_len;
        for add in 0..ADDS {
            let at = start + add * 4;
            code[at..at + 4].copy_from_slice(&[0x48, 0x83, 0xC0, 0x01]);
        }
        let at = start + ADDS * 4;
        if block + 1 == BLOCKS {
            code[at] = 0xF4;
        } else {
            let next = (block + 1) * block_len;
            let rel = next as i32 - (at + 5) as i32;
            code[at] = 0xE9;
            code[at + 1..at + 5].copy_from_slice(&rel.to_le_bytes());
        }
    }
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(ENTRY, code.len(), MemoryPermissions::READ_EXECUTE, &code)
        .unwrap();
    let mut engine = DbtEngine::new(16 * 1024).unwrap();
    let mut cpu = CpuState::new(ENTRY, 0);
    let result = engine.run(&mut cpu, &mut memory, BLOCKS * ADDS * 2);
    assert_eq!(result.exit_reason, ExitReason::JitCacheExhausted);
    assert!(engine.metrics.blocks_compiled < BLOCKS);
}

#[test]
fn translated_blocks_balance_a_48_byte_frame() {
    let code = [0x48, 0x83, 0xC0, 0x01, 0xF4]; // add rax, 1; hlt
    let (mut engine, mut cpu, mut memory) = fixture(&code);
    let result = engine.run(&mut cpu, &mut memory, 16);
    assert_eq!(result.exit_reason, ExitReason::Halt);
    let emitted = engine.assembler.instructions();
    assert_eq!(emitted[0], 0xa9bd7bfd); // stp x29, x30, [sp, #-48]!
    assert_eq!(emitted[emitted.len() - 2], 0xa8c37bfd); // ldp x29, x30, [sp], #48
    assert_eq!(*emitted.last().unwrap(), 0xd65f03c0); // ret
}

#[test]
fn phoenix_cxxxviii_clwb_execution() {
    // mov r9, ENTRY; clwb [r9]; sfence; hlt
    let mut code = vec![0x49, 0xB9];
    code.extend_from_slice(&ENTRY.to_le_bytes());
    code.extend_from_slice(&[0x66, 0x41, 0x0F, 0xAE, 0x31, 0x0F, 0xAE, 0xF8, 0xF4]);

    let (mut engine, mut cpu, mut memory) = fixture(&code);
    let outcome = engine.run(&mut cpu, &mut memory, 16);

    assert_eq!(outcome.exit_reason, ExitReason::Halt);
    assert_eq!(outcome.instructions_executed, 4);
    assert_eq!(cpu.get(Register::R9), ENTRY);

    agree_three_ways(&code, MemoryPermissions::READ_EXECUTE, 16);
}

#[test]
fn phoenix_cxxxix_clflushopt_execution() {
    // mov r9, ENTRY; clflushopt [r9]; sfence; hlt
    let mut code = vec![0x49, 0xB9];
    code.extend_from_slice(&ENTRY.to_le_bytes());
    code.extend_from_slice(&[0x66, 0x41, 0x0F, 0xAE, 0x39, 0x0F, 0xAE, 0xF8, 0xF4]);

    let (mut engine, mut cpu, mut memory) = fixture(&code);
    let outcome = engine.run(&mut cpu, &mut memory, 16);

    assert_eq!(outcome.exit_reason, ExitReason::Halt);
    assert_eq!(outcome.instructions_executed, 4);
    assert_eq!(cpu.get(Register::R9), ENTRY);
    assert_eq!(engine.metrics.interpreter_fallbacks, 1);

    agree_three_ways(&code, MemoryPermissions::READ_EXECUTE, 16);
}

#[test]
fn phoenix_cxxxix_clflushopt_unmapped_fault() {
    let code = [
        0x49, 0xB9, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x66, 0x41, 0x0F, 0xAE, 0x39,
        0xF4,
    ];
    let (mut engine, mut cpu, mut memory) = fixture(&code);
    let outcome = engine.run(&mut cpu, &mut memory, 16);

    assert!(matches!(outcome.exit_reason, ExitReason::MemoryFault(_)));
}

#[test]
fn phoenix_cxxxviii_clwb_unmapped_fault() {
    let code = [
        0x49, 0xB9, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x66, 0x41, 0x0F, 0xAE, 0x31,
        0xF4,
    ];
    let (mut engine, mut cpu, mut memory) = fixture(&code);
    let outcome = engine.run(&mut cpu, &mut memory, 16);

    assert!(matches!(outcome.exit_reason, ExitReason::MemoryFault(_)));
}

#[test]
fn zen_wait_hints_do_not_end_short_slices() {
    let code = [0x0f, 1, 0xfa, 0xf3, 0x90, 0x0f, 1, 0xfb, 0xf4];
    let (mut engine, mut cpu, mut memory) = fixture(&code);
    // MONITORX/PAUSE/MWAITX below the coalescing threshold do not
    // end the slice: it runs through to the halt (4 instructions).
    let result = engine.run_slice(&mut cpu, GuestAccess::Exclusive(&mut memory), 32);
    assert_eq!(result.exit_reason, ExitReason::Halt);
    assert_eq!(result.instructions_executed, 4);
    assert_eq!(cpu.rip, ENTRY + 9);
    cpu.rip = ENTRY;
    let result = engine.run(&mut cpu, &mut memory, 32);
    assert_eq!(result.exit_reason, ExitReason::Halt);
    assert_eq!(result.instructions_executed, 4);
    assert_eq!(engine.metrics.interpreter_fallbacks, 0);
}

#[test]
fn self_looping_block_exhausts_slice_budget_and_exits() {
    // jmp to self: a one-instruction self-linked block.
    let code = [0xEB, 0xFE];
    let (mut engine, mut cpu, mut memory) = fixture(&code);
    let first = engine.run_slice(&mut cpu, GuestAccess::Exclusive(&mut memory), 100);
    assert_eq!(first.exit_reason, ExitReason::StepLimitExceeded);
    assert_eq!(first.instructions_executed, 100);
    assert_eq!(cpu.rip, ENTRY);
    assert!(engine.link_metrics.links_followed > 0);
    // The exit state is resumable: the next slice spins on.
    let second = engine.run_slice(&mut cpu, GuestAccess::Exclusive(&mut memory), 37);
    assert_eq!(second.exit_reason, ExitReason::StepLimitExceeded);
    assert_eq!(second.instructions_executed, 37);
    assert_eq!(cpu.rip, ENTRY);
}

#[test]
fn self_looping_block_returns_to_dispatcher_past_chained_backedge_bound() {
    let code = [0xEB, 0xFE];
    let (mut engine, mut cpu, mut memory) = fixture(&code);
    let budget = MAX_CHAINED_BACKEDGES_PER_DISPATCH as usize * 3 + 17;
    let result = engine.run(&mut cpu, &mut memory, budget);
    assert_eq!(result.exit_reason, ExitReason::StepLimitExceeded);
    assert_eq!(result.instructions_executed, budget);
    assert_eq!(cpu.rip, ENTRY);
    // Not one native call consuming the whole exact budget: the
    // backedge bound returns to the dispatcher periodically.
    assert!(engine.metrics.dbt_dispatches > 3, "{:?}", engine.metrics);
    assert!(engine.link_metrics.links_followed > 0);
}

#[test]
fn pause_spin_loop_slice_breaks_after_minimum_work() {
    // L: pause; jmp L. Hints below WAIT_HINT_MIN_SLICE_INSTRUCTIONS
    // are coalesced, so a slice executes at least that many guest
    // instructions before the hint break lands it at the pause exit.
    let code = [0xF3, 0x90, 0xEB, 0xFC];
    let (mut engine, mut cpu, mut memory) = fixture(&code);
    for _ in 0..3 {
        // Budget 65, not 64: at exactly 64 the exact-budget stop
        // lands on the loop head (ENTRY) after a jmp; the hint
        // break needs the next pause (65th) to fire at ENTRY + 2.
        let result = engine.run_slice(&mut cpu, GuestAccess::Exclusive(&mut memory), 65);
        assert_eq!(result.exit_reason, ExitReason::StepLimitExceeded);
        assert!(
            result.instructions_executed >= WAIT_HINT_MIN_SLICE_INSTRUCTIONS,
            "{result:?}"
        );
        assert_eq!(cpu.rip, ENTRY + 2);
    }
    // Exact runs are not scheduler slices: the budget stops them.
    cpu.rip = ENTRY;
    let exact = engine.run(&mut cpu, &mut memory, 7);
    assert_eq!(exact.exit_reason, ExitReason::StepLimitExceeded);
    assert_eq!(exact.instructions_executed, 7);
    assert_eq!(cpu.rip, ENTRY + 2);
}

#[test]
fn pause_and_mwaitx_lower_to_arm_yield() {
    // PAUSE and MWAITX are the host spin-loop hints: each native block
    // carries ARM64 YIELD (HINT #1, 0xD503203F) and still ends the
    // slice. The title's spinlocks use MONITORX/MWAITX, and a monitor
    // wait that never yields would keep the core from the lock owner
    // under the cooperative scheduler.
    fn cached_words(engine: &DbtEngine) -> Vec<u32> {
        let cached = engine.block_cache.get(&ENTRY).expect("pause/mwaitx block");
        // SAFETY: the cached block is live and `native_bytes` long;
        // no guest code is executing while the test reads it.
        (0..cached.native_bytes / 4)
            .map(|word| unsafe { cached.code.add(word * 4).cast::<u32>().read_unaligned() })
            .collect()
    }

    let (mut engine, mut cpu, mut memory) = fixture(&[0xF3, 0x90, 0xF4]);
    // Below the coalescing threshold the hint does not end the
    // slice; it runs into the halt.
    let result = engine.run_slice(&mut cpu, GuestAccess::Exclusive(&mut memory), 32);
    assert_eq!(result.exit_reason, ExitReason::Halt);
    assert_eq!(result.instructions_executed, 2);
    assert_eq!(cpu.rip, ENTRY + 3);
    assert_eq!(engine.metrics.interpreter_fallbacks, 0);
    assert!(
        cached_words(&engine).contains(&ARM64_YIELD),
        "pause block must emit ARM64 yield"
    );

    let (mut engine, mut cpu, mut memory) = fixture(&[0x0F, 0x01, 0xFB, 0xF4]);
    let result = engine.run_slice(&mut cpu, GuestAccess::Exclusive(&mut memory), 32);
    assert_eq!(result.exit_reason, ExitReason::Halt);
    assert_eq!(result.instructions_executed, 2);
    assert_eq!(cpu.rip, ENTRY + 4);
    assert_eq!(engine.metrics.interpreter_fallbacks, 0);
    assert!(
        cached_words(&engine).contains(&ARM64_YIELD),
        "mwaitx block must emit ARM64 yield"
    );
}

#[test]
fn lock_spin_phase_shape_counts_down_across_slices() {
    // The guest critical-section spin phase (0x140004b40 in the title
    // image): try `lock cmpxchg` against the free word, call a
    // pause-only stub on failure, decrement the spin count, retry;
    // fall through to the parking path when the count runs out.
    //   spin: mov rax, r14
    //         lock cmpxchg r15, [rsi]
    //         je done
    //         call pause_stub
    //         dec ebp
    //         jne spin
    //         mov eax, 0x2A; hlt        ; spin exhausted: park path
    //   done: mov eax, 0x11; hlt        ; acquired in the spin phase
    //   pause_stub: pause; ret
    let code = [
        0x4C, 0x89, 0xF0, // mov rax, r14
        0xF0, 0x4C, 0x0F, 0xB1, 0x3E, // lock cmpxchg r15, [rsi]
        0x74, 0x0F, // je done
        0xE8, 0x10, 0x00, 0x00, 0x00, // call pause_stub
        0xFF, 0xCD, // dec ebp
        0x75, 0xED, // jne spin
        0xB8, 0x2A, 0x00, 0x00, 0x00, // mov eax, 0x2A
        0xF4, // hlt
        0xB8, 0x11, 0x00, 0x00, 0x00, // done: mov eax, 0x11
        0xF4, // hlt
        0xF3, 0x90, 0xC3, // pause_stub: pause; ret
    ];
    let lock = 0x4000;
    let expected_free = 0xFFFF_FFFF_0000_0000u64;
    let desired = 0x0000_002A_0000_0001u64;
    let contended = 0x0000_0007_0000_0001u64;
    for (word, want_eax, want_ebp, want_word) in [
        // Contended: every compare-exchange fails, the spin count
        // drains across slices, then execution falls through to the
        // park-path marker with the lock word untouched.
        (contended, 0x2Au64, 0u64, contended),
        // Free: the first compare-exchange succeeds and writes the
        // desired word; the spin count is never decremented.
        (expected_free, 0x11, 3, desired),
    ] {
        let (mut engine, mut cpu, mut memory) = fixture(&code);
        memory
            .map_region_with_data(lock, 16, MemoryPermissions::READ_WRITE, &[0u8; 16])
            .unwrap();
        memory
            .map_region_with_data(
                0x8000,
                0x1000,
                MemoryPermissions::READ_WRITE,
                &[0u8; 0x1000],
            )
            .unwrap();
        memory.write_u64(lock, word).unwrap();
        cpu.set(Register::Rsi, lock);
        cpu.set(Register::Rbp, 3);
        cpu.set(Register::R14, expected_free);
        cpu.set(Register::R15, desired);
        cpu.set(Register::Rsp, 0x8800);
        let mut slices = 0;
        let result = loop {
            let result = engine.run_slice(&mut cpu, GuestAccess::Exclusive(&mut memory), 1024);
            slices += 1;
            assert!(slices < 100, "spin phase did not terminate");
            if result.exit_reason == ExitReason::Halt {
                break result;
            }
            assert_eq!(result.exit_reason, ExitReason::StepLimitExceeded);
        };
        assert_eq!(cpu.get(Register::Rax), want_eax, "word {word:#x}");
        assert_eq!(cpu.get(Register::Rbp), want_ebp, "word {word:#x}");
        assert_eq!(memory.read_u64(lock).unwrap(), want_word, "word {word:#x}");
        assert!(result.instructions_executed > 0);
    }
}

#[test]
fn lock_cmpxchgq_cmp_aftermath_matches_the_interpreter() {
    // The guest futex wake helper's CAS aftermath (0x140006335):
    //   mov rax, r9
    //   lock cmpxchgq r11, [rcx]
    //   cmpq %rax, %r9        ; exchanged == expected?
    //   je success            ; movb $1, %al; hlt
    //   mov %rax, [r8]        ; failure: publish the exchanged word
    //   xor eax, eax; hlt
    // plus the RIP-relative form from the ticket-lock claim
    // (0x143a1a569): lock cmpxchgq %r8, disp(%rip) with the word at
    // a fixed data address and the same cmp/je aftermath.
    let lock = 0x4000;
    let saved = 0x5000;
    let expected = 0xFFFF_FFFF_0000_0007u64;
    let desired = 0x0000_0000_0000_0005u64;
    let other = 0x1234_5678_9ABC_DEF0u64;

    // Register-indirect helper shape.
    let code = [
        0x4C, 0x89, 0xC8, // mov rax, r9
        0xF0, 0x4C, 0x0F, 0xB1, 0x19, // lock cmpxchgq r11, [rcx]
        0x49, 0x39, 0xC1, // cmpq %rax, %r9
        0x74, 0x06, // je success
        0x49, 0x89, 0x00, // mov [r8], rax
        0x31, 0xC0, // xor eax, eax
        0xF4, // hlt
        0xB0, 0x01, // success: movb $1, %al
        0xF4, // hlt
    ];
    for hit in [true, false] {
        let word = if hit { expected } else { other };
        let run = |dbt: bool| {
            let (mut engine, mut cpu, mut memory) = fixture(&code);
            memory
                .map_region_with_data(lock, 16, MemoryPermissions::READ_WRITE, &[0u8; 16])
                .unwrap();
            memory
                .map_region_with_data(saved, 16, MemoryPermissions::READ_WRITE, &[0u8; 16])
                .unwrap();
            memory.write_u64(lock, word).unwrap();
            cpu.set(Register::Rcx, lock);
            cpu.set(Register::R8, saved);
            cpu.set(Register::R9, expected);
            cpu.set(Register::R11, desired);
            cpu.set(Register::Rsp, 0x8800);
            let outcome = if dbt {
                engine.run(&mut cpu, &mut memory, 64)
            } else {
                let _unused = &mut engine;
                crate::cpu::Interpreter::new(cpu, &mut memory, 64).run()
            };
            assert_eq!(outcome.exit_reason, ExitReason::Halt, "hit={hit} dbt={dbt}");
            (
                memory.read_u64(lock).unwrap(),
                memory.read_u64(saved).unwrap(),
                outcome.final_state.get(Register::Rax),
            )
        };
        let native = run(true);
        let interpreted = run(false);
        assert_eq!(native, interpreted, "hit={hit}");
        if hit {
            assert_eq!(native.0, desired);
            assert_eq!(native.2 & 0xff, 1);
        } else {
            assert_eq!(native.0, other);
            assert_eq!(native.1, other);
            assert_eq!(native.2, 0);
        }
    }

    // RIP-relative claim shape with distinct regs (r10 desired,
    // r11 saved-word pointer):
    //   mov rax, r9
    //   lock cmpxchgq r10, [rip+disp]
    //   cmpq %rax, %r9
    //   je success
    //   mov [r11], rax
    //   xor eax, eax; hlt
    //   success: movb $1, %al; hlt
    let word_addr = lock;
    let next_rip = ENTRY + 3 + 9;
    let disp = word_addr as i64 - next_rip as i64;
    let mut rip_code = vec![
        0x4C, 0x89, 0xC8, // mov rax, r9
        0xF0, 0x4C, 0x0F, 0xB1, 0x15, // lock cmpxchgq r10, [rip+disp]
    ];
    rip_code.extend_from_slice(&(disp as i32).to_le_bytes());
    rip_code.extend_from_slice(&[
        0x49, 0x39, 0xC1, // cmpq %rax, %r9
        0x74, 0x06, // je success
        0x49, 0x89, 0x03, // mov [r11], rax
        0x31, 0xC0, 0xF4, // xor eax, eax; hlt
        0xB0, 0x01, 0xF4, // success: movb $1, %al; hlt
    ]);
    for hit in [true, false] {
        let word = if hit { expected } else { other };
        let run = |dbt: bool| {
            let (mut engine, mut cpu, mut memory) = fixture(&rip_code);
            memory
                .map_region_with_data(lock, 16, MemoryPermissions::READ_WRITE, &[0u8; 16])
                .unwrap();
            memory
                .map_region_with_data(saved, 16, MemoryPermissions::READ_WRITE, &[0u8; 16])
                .unwrap();
            memory.write_u64(lock, word).unwrap();
            cpu.set(Register::R9, expected);
            cpu.set(Register::R10, desired);
            cpu.set(Register::R11, saved);
            cpu.set(Register::Rsp, 0x8800);
            let outcome = if dbt {
                engine.run(&mut cpu, &mut memory, 64)
            } else {
                crate::cpu::Interpreter::new(cpu, &mut memory, 64).run()
            };
            assert_eq!(
                outcome.exit_reason,
                ExitReason::Halt,
                "rip hit={hit} dbt={dbt}"
            );
            (
                memory.read_u64(lock).unwrap(),
                memory.read_u64(saved).unwrap(),
                outcome.final_state.get(Register::Rax),
            )
        };
        let native = run(true);
        let interpreted = run(false);
        assert_eq!(native, interpreted, "rip hit={hit}");
        if hit {
            assert_eq!(native.0, desired);
            assert_eq!(native.2 & 0xff, 1);
        } else {
            assert_eq!(native.0, other);
            assert_eq!(native.1, other);
            assert_eq!(native.2, 0);
        }
    }
}

#[test]
fn lock_cmpxchgq_retry_loop_matches_the_interpreter() {
    // The wake-helper retry shape as a backedge loop: first
    // compare-exchange misses (expected != word), the exchanged
    // word is stored and adopted as the new expected value, and
    // the retry hits. Exercises the locked-RMW path inside a
    // spin backedge, where the emitter substitutes the helper
    // call for the inline CAS.
    //   loop: mov rax, r9
    //         lock cmpxchgq r11, [rcx]
    //         cmpq %rax, %r9
    //         je done
    //         mov [r8], rax
    //         mov r9, rax
    //         pause
    //         dec ebp
    //         jne loop
    //         xor eax, eax; hlt
    //   done: movb $1, %al; hlt
    let code = [
        0x4C, 0x89, 0xC8, // loop: mov rax, r9
        0xF0, 0x4C, 0x0F, 0xB1, 0x19, // lock cmpxchgq r11, [rcx]
        0x49, 0x39, 0xC1, // cmpq %rax, %r9
        0x74, 0x0F, // je done
        0x49, 0x89, 0x00, // mov [r8], rax
        0x49, 0x89, 0xC1, // mov r9, rax
        0xF3, 0x90, // pause
        0xFF, 0xCD, // dec ebp
        0x75, 0xE7, // jne loop
        0x31, 0xC0, // xor eax, eax
        0xF4, // hlt
        0xB0, 0x01, 0xF4, // done: movb $1, %al; hlt
    ];
    let lock = 0x4000;
    let saved = 0x5000;
    let expected = 0xFFFF_FFFF_0000_0007u64;
    let desired = 0x0000_0000_0000_0005u64;
    let other = 0x1234_5678_9ABC_DEF0u64;
    let run = |dbt: bool| {
        let (mut engine, mut cpu, mut memory) = fixture(&code);
        memory
            .map_region_with_data(lock, 16, MemoryPermissions::READ_WRITE, &[0u8; 16])
            .unwrap();
        memory
            .map_region_with_data(saved, 16, MemoryPermissions::READ_WRITE, &[0u8; 16])
            .unwrap();
        memory.write_u64(lock, other).unwrap();
        cpu.set(Register::Rcx, lock);
        cpu.set(Register::R8, saved);
        cpu.set(Register::R9, expected);
        cpu.set(Register::R11, desired);
        cpu.set(Register::Rbp, 10);
        cpu.set(Register::Rsp, 0x8800);
        let outcome = if dbt {
            engine.run(&mut cpu, &mut memory, 64)
        } else {
            crate::cpu::Interpreter::new(cpu, &mut memory, 64).run()
        };
        assert_eq!(outcome.exit_reason, ExitReason::Halt, "dbt={dbt}");
        (
            memory.read_u64(lock).unwrap(),
            memory.read_u64(saved).unwrap(),
            outcome.final_state.get(Register::Rax),
            outcome.final_state.get(Register::Rbp),
            outcome.final_state.get(Register::R9),
        )
    };
    let native = run(true);
    let interpreted = run(false);
    assert_eq!(native, interpreted);
    assert_eq!(
        native.0, desired,
        "second CAS must publish the desired word"
    );
    assert_eq!(native.1, other, "miss must publish the exchanged word");
    assert_eq!(native.2 & 0xff, 1, "retry hit must report success in AL");
    assert_eq!(native.3, 9, "exactly one miss decrements the retry count");
}

#[test]
fn park_loop_shape_blocks_then_resumes_at_the_return_site() {
    // The guest futex-park loop (0x1400569f0 in the title image):
    //   mov rdi, rcx; mov esi, edx
    //   loop: mov rcx, rdi; mov edx, -1; call *rbx   ; Wait(INFINITE)
    //         dec esi; jne loop
    //         mov eax, 7; hlt
    // The service blocks the first call and succeeds afterwards;
    // resumption must land on the `dec esi` after the call (the
    // return address the call pushed), decrement the count there,
    // and exit through the fall-through — never re-park at the
    // call site or skip the decrement.
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    const SERVICE: u64 = 0x1800;
    let code = [
        0x48, 0x89, 0xCF, // mov rdi, rcx
        0x89, 0xD6, // mov esi, edx
        0x48, 0x89, 0xF9, // loop: mov rcx, rdi
        0xBA, 0xFF, 0xFF, 0xFF, 0xFF, // mov edx, -1
        0xFF, 0xD3, // call rbx
        0xFF, 0xCE, // dec esi
        0x75, 0xF2, // jne loop
        0xB8, 0x07, 0x00, 0x00, 0x00, // mov eax, 7
        0xF4, // hlt
    ];
    let (_engine, mut cpu, mut memory) = fixture(&code);
    let mut engine = _engine;
    memory
        .map_region_with_data(
            0x8000,
            0x1000,
            MemoryPermissions::READ_WRITE,
            &[0u8; 0x1000],
        )
        .unwrap();
    let released = std::sync::Arc::new(AtomicBool::new(false));
    let calls = std::sync::Arc::new(AtomicUsize::new(0));
    engine.register_service(SERVICE, {
        let released = released.clone();
        let calls = calls.clone();
        move |cpu, memory| {
            calls.fetch_add(1, Ordering::SeqCst);
            if !released.load(Ordering::SeqCst) {
                // Still parked: leave RIP at the service, as a
                // blocking trampoline dispatch does.
                return Err(ExitReason::GuestBlocked);
            }
            let rsp = cpu.get(Register::Rsp);
            cpu.rip = memory.read_u64(rsp).map_err(ExitReason::MemoryFault)?;
            cpu.set(Register::Rsp, rsp + 8);
            cpu.set(Register::Rax, 0);
            Ok(())
        }
    });
    cpu.set(Register::Rcx, 0x1234);
    cpu.set(Register::Rdx, 2);
    cpu.set(Register::Rbx, SERVICE);
    cpu.set(Register::Rsp, 0x8800);

    let blocked = engine.run_slice(&mut cpu, GuestAccess::Exclusive(&mut memory), 1024);
    assert_eq!(blocked.exit_reason, ExitReason::GuestBlocked);
    assert_eq!(cpu.rip, SERVICE);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    // The call pushed its return site, the `dec esi` at ENTRY+15.
    assert_eq!(memory.read_u64(cpu.get(Register::Rsp)).unwrap(), ENTRY + 15);

    released.store(true, Ordering::SeqCst);
    let done = engine.run_slice(&mut cpu, GuestAccess::Exclusive(&mut memory), 1024);
    assert_eq!(done.exit_reason, ExitReason::Halt);
    assert_eq!(cpu.get(Register::Rax), 7);
    // One blocked dispatch plus one successful dispatch per loop
    // iteration (count 2): the resumed decrement ran the loop exit.
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert_eq!(cpu.get(Register::Rsi) & 0xFFFF_FFFF, 0);
}

#[test]
fn plain_load_spin_loop_slice_breaks_after_minimum_work() {
    // L: mov eax, [rcx]; cmp eax, 8; jne L; hlt
    // No PAUSE: only an external writer can end this loop.
    let code = [0x8B, 0x01, 0x83, 0xF8, 0x08, 0x75, 0xF9, 0xF4];
    let (mut engine, mut cpu, mut memory) = fixture(&code);
    let data = 0x4000;
    memory
        .map_region_with_data(data, 16, MemoryPermissions::READ_WRITE, &[0u8; 16])
        .unwrap();
    cpu.gpr[Register::Rcx as usize] = data;
    // Each scheduled slice polls until the coalescing threshold, then
    // ends at the backedge, so the scheduler turn boundary intervenes
    // instead of the block chaining against itself until the quantum
    // is spent. The load is re-executed every iteration.
    for _ in 0..2 {
        let result = engine.run_slice(&mut cpu, GuestAccess::Exclusive(&mut memory), 64);
        assert_eq!(result.exit_reason, ExitReason::StepLimitExceeded);
        // Coalesced below the threshold: the slice polls until it
        // has executed at least WAIT_HINT_MIN_SLICE_INSTRUCTIONS,
        // re-reading the cell every iteration, then breaks at the
        // backedge.
        assert!(
            result.instructions_executed >= WAIT_HINT_MIN_SLICE_INSTRUCTIONS,
            "{result:?}"
        );
        assert_eq!(cpu.rip, ENTRY);
        assert_eq!(cpu.get(Register::Rax), 0);
    }
    // An external write between slices is observed by the next poll:
    // the loop exits and the slice runs into the halt.
    memory.write_u32(data, 8).unwrap();
    let result = engine.run_slice(&mut cpu, GuestAccess::Exclusive(&mut memory), 64);
    assert_eq!(result.exit_reason, ExitReason::Halt);
    assert_eq!(result.instructions_executed, 4, "{result:?}");
    assert_eq!(cpu.get(Register::Rax), 8);
    // The spin block never chains to itself.
    assert_eq!(engine.link_metrics.links_followed, 0);
    // Exact runs ignore the slice hint: the budget stops them, and the
    // poll still re-reads the cell on every iteration.
    memory.write_u32(data, 0).unwrap();
    cpu.rip = ENTRY;
    let exact = engine.run(&mut cpu, &mut memory, 7);
    assert_eq!(exact.exit_reason, ExitReason::StepLimitExceeded);
    assert_eq!(exact.instructions_executed, 7);
    assert_eq!(cpu.rip, ENTRY + 2);
}

#[test]
fn polling_loop_classifier_accepts_only_load_only_backedges() {
    fn classified(code: &[u8]) -> Option<u64> {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(ENTRY, code.len(), MemoryPermissions::READ_EXECUTE, code)
            .unwrap();
        let mut insns = Vec::new();
        decode_block(&memory, ENTRY, MAX_BLOCK_INSTRUCTIONS, &mut insns).unwrap();
        polling_loop_backedge(&insns)
    }
    // mov eax, [rcx]; cmp eax, 8; jne L
    assert_eq!(
        classified(&[0x8B, 0x01, 0x83, 0xF8, 0x08, 0x75, 0xF9, 0xF4]),
        Some(ENTRY)
    );
    // movzx eax, byte [rcx]; test al, al; jne L
    assert_eq!(
        classified(&[0x0F, 0xB6, 0x01, 0x84, 0xC0, 0x75, 0xF9, 0xF4]),
        Some(ENTRY)
    );
    // A store in the body can change the loop outcome itself.
    assert_eq!(
        classified(&[0x89, 0x01, 0x83, 0xF8, 0x08, 0x75, 0xF9, 0xF4]),
        None
    );
    // Arithmetic in the body carries loop state between iterations.
    assert_eq!(
        classified(&[0x8B, 0x01, 0xFF, 0xC0, 0x83, 0xF8, 0x08, 0x75, 0xF7, 0xF4]),
        None
    );
    // No load: nothing external can end this loop.
    assert_eq!(classified(&[0x83, 0xF8, 0x08, 0x75, 0xFB, 0xF4]), None);
    // A forward exit branch is not a backedge.
    assert_eq!(
        classified(&[0x8B, 0x01, 0x83, 0xF8, 0x08, 0x74, 0x02, 0xF4]),
        None
    );
    // A call ends the block long before any backedge.
    assert_eq!(
        classified(&[0x8B, 0x01, 0xE8, 0x00, 0x00, 0x00, 0x00, 0xF4]),
        None
    );
}

#[test]
fn zen_native_counters_and_sse4a() {
    use crate::services::{Clock, SystemClock};
    let code = [0x0f, 1, 0xfd, 0xf3, 0x41, 0x0f, 0xc7, 0xf9, 0xf4];
    let (mut engine, mut cpu, mut memory) = fixture(&code);
    cpu.gpr[9] = u64::MAX;
    let start = SystemClock.performance_count();
    let result = engine.run(&mut cpu, &mut memory, 8);
    assert_eq!(result.exit_reason, ExitReason::Halt);
    let value = cpu.get(Register::Rax) | (cpu.get(Register::Rdx) << 32);
    assert!((start..=SystemClock.performance_count()).contains(&value));
    assert_eq!(cpu.gpr[9], 0);
    assert_eq!(engine.metrics.interpreter_fallbacks, 0);
    for (bytes, src, expected) in [
        (&[0x66, 0x0f, 0x78, 0xc3, 4, 8, 0xf4][..], 0, 0xb),
        (&[0x66, 0x0f, 0x79, 0xd9, 0xf4], 0x0804, 0xb),
        (&[0xf2, 0x0f, 0x78, 0xd9, 4, 8, 0xf4], 5, 0xa5cd),
        (
            &[0xf2, 0x0f, 0x79, 0xd9, 0xf4],
            (0x0804u128 << 64) | 5,
            0xa5cd,
        ),
        (&[0x66, 0x0f, 0x78, 0xc3, 0, 0, 0xf4], 0, 0xabcd),
    ] {
        let (mut dbt, mut cpu, mut memory) = fixture(bytes);
        cpu.xmm[1] = src;
        cpu.xmm[3] = (1 << 127) | 0xabcd;
        cpu.ymm_high[3] = 123;
        assert_eq!(
            dbt.run(&mut cpu, &mut memory, 8).exit_reason,
            ExitReason::Halt
        );
        assert_eq!(cpu.xmm[3], expected);
        assert_eq!(cpu.ymm_high[3], 123);
        assert_eq!(dbt.metrics.interpreter_fallbacks, 0);
    }
}

// PHOENIX_V25_CLZERO: actual DBT guest loop, shared semantics.
#[test]
fn phoenix_v25_clzero_dbt_loop() {
    let code = [
        0x0f, 0x01, 0xfc, // clzero [rax] (implicit)
        0x48, 0x83, 0xc0, 0x40, // add rax, 64
        0x48, 0x39, 0xd0, // cmp rax, rdx
        0x72, 0xf4, // jb -12
        0xf4, // hlt
    ];
    let (mut engine, mut cpu, mut memory) = fixture(&code);
    let data = 0x4000_0000;
    memory
        .map_region_with_data(data, 0x1000, MemoryPermissions::READ_WRITE, &[0x5a; 0x1000])
        .unwrap();
    cpu.gpr[Register::Rax as usize] = data + 64;
    cpu.gpr[Register::Rdx as usize] = data + 192;
    let result = engine.run(&mut cpu, &mut memory, 32);
    assert_eq!(result.exit_reason, ExitReason::Halt);
    assert_eq!(result.instructions_executed, 9);
    assert_eq!(cpu.gpr[Register::Rax as usize], data + 192);
    let mut bytes = [0u8; 256];
    memory.read_bytes(data, &mut bytes).unwrap();
    assert_eq!(&bytes[..64], &[0x5a; 64]);
    assert_eq!(&bytes[64..192], &[0; 128]);
    assert_eq!(&bytes[192..], &[0x5a; 64]);
}

#[test]
fn fences_lower_to_inner_shareable_barriers_without_fallbacks() {
    let code = [
        0x0F, 0xAE, 0xF0, // mfence
        0x0F, 0xAE, 0xE8, // lfence
        0x0F, 0xAE, 0xF8, // sfence
        0xF4, // hlt
    ];
    let (mut engine, mut cpu, mut memory) = fixture(&code);
    let before = cpu.clone();
    let result = engine.run(&mut cpu, &mut memory, 16);
    assert_eq!(result.exit_reason, ExitReason::Halt);
    assert_eq!(result.instructions_executed, 4);
    assert_eq!(engine.metrics.interpreter_fallbacks, 0);
    let mut expected = before;
    expected.rip = ENTRY + code.len() as u64;
    assert_eq!(cpu, expected);
    assert_eq!(
        engine
            .assembler
            .instructions()
            .iter()
            .filter(|word| **word == 0xd5033bbf)
            .count(),
        3,
        "each fence lowers to one DMB ISH"
    );
}

#[test]
fn faulting_push_leaves_rsp_and_guest_memory_unchanged() {
    // push rax with RSP aimed at an unmapped page. x86 raises the fault
    // without decrementing RSP or writing the stack.
    let code = [0x50, 0xF4]; // push rax; hlt
    let (mut engine, mut cpu, mut memory) = fixture(&code);
    cpu.set(Register::Rax, 0x1234_5678);
    cpu.set(Register::Rsp, 0x9000);
    let result = engine.run(&mut cpu, &mut memory, 16);
    assert_eq!(
        result.exit_reason,
        ExitReason::MemoryFault(MemoryError::UnmappedAddress(0x8FF8))
    );
    assert_eq!(cpu.get(Register::Rsp), 0x9000);
    assert_eq!(cpu.rip, ENTRY);
    assert_eq!(result.instructions_executed, 0);
}

#[test]
fn mid_block_fault_reports_only_completed_instructions() {
    let code = [
        0x48, 0x83, 0xC0, 0x01, // add rax, 1
        0x48, 0x8B, 0x01, // mov rax, [rcx] (unmapped)
        0x48, 0x83, 0xC0, 0x01, // add rax, 1 (must not run)
        0xF4, // hlt
    ];
    let (mut engine, mut cpu, mut memory) = fixture(&code);
    cpu.set(Register::Rcx, 0x9000);
    let result = engine.run(&mut cpu, &mut memory, 16);
    assert_eq!(
        result.exit_reason,
        ExitReason::MemoryFault(MemoryError::UnmappedAddress(0x9000))
    );
    assert_eq!(result.instructions_executed, 1);
    assert_eq!(cpu.get(Register::Rax), 1);
    assert_eq!(cpu.rip, ENTRY + 4);
}

#[test]
fn rip_relative_immediate_store_uses_end_of_instruction() {
    let code = [
        0x48, 0xC7, 0x05, 0xFA, 0x0F, 0, 0, 0xEF, 0xFF, 0xFF, 0xFF, // mov [rip+0xffa], -17
        0xF4, // hlt
    ];
    let (mut engine, mut cpu, mut memory) = fixture(&code);
    memory
        .map_region(0x2000, 16, MemoryPermissions::READ_WRITE)
        .unwrap();
    let result = engine.run(&mut cpu, &mut memory, 2);
    assert_eq!(result.exit_reason, ExitReason::Halt);
    let mut stored = [0; 16];
    memory.read_bytes(0x2000, &mut stored).unwrap();
    assert_eq!(
        stored,
        [
            0, 0, 0, 0, 0, 0xEF, 255, 255, 255, 255, 255, 255, 255, 0, 0, 0
        ]
    );
}

/// Run one original fixture on the native DBT and on the interpreter, and
/// require the same architectural state and a clean halt from both.
fn assert_both_engines(code: &[u8], setup: impl Fn(&mut CpuState)) -> CpuState {
    let (mut engine, mut native, mut native_memory) = fixture(code);
    setup(&mut native);
    let translated = engine.run(&mut native, &mut native_memory, 16);
    assert_eq!(translated.exit_reason, ExitReason::Halt);

    let (_, mut interpreted, mut memory) = fixture(code);
    setup(&mut interpreted);
    let result = crate::cpu::Interpreter::new(interpreted, &mut memory, 16).run();
    assert_eq!(result.exit_reason, ExitReason::Halt);
    assert_eq!(result.final_state, translated.final_state);
    translated.final_state
}

/// Run one BMI2 lowering natively and through the interpreter. Unlike the
/// generic agreement helper, this requires that the instruction did not
/// fall back to the shared semantics.
fn assert_native_bmi(code: &[u8], setup: impl Fn(&mut CpuState, &mut GuestMemory)) -> CpuState {
    let (mut engine, mut native, mut native_memory) = fixture(code);
    setup(&mut native, &mut native_memory);
    let translated = engine.run(&mut native, &mut native_memory, 16);
    assert_eq!(translated.exit_reason, ExitReason::Halt);
    assert_eq!(engine.metrics.interpreter_fallbacks, 0);

    let (_, mut interpreted, mut memory) = fixture(code);
    setup(&mut interpreted, &mut memory);
    let result = crate::cpu::Interpreter::new(interpreted, &mut memory, 16).run();
    assert_eq!(result.exit_reason, ExitReason::Halt);
    assert_eq!(result.final_state, translated.final_state);
    translated.final_state
}

#[test]
fn bmi2_variable_shifts_and_rotates_are_native_and_match_the_interpreter() {
    // shlx ebx, r9d, ecx: the 32-bit count masks to 33 & 31 = 1.
    let state = assert_native_bmi(&[0xC4, 0xC2, 0x71, 0xF7, 0xD9, 0xF4], |cpu, _| {
        cpu.set(Register::R9, 0x1234_5678);
        cpu.set(Register::Rcx, 33);
    });
    assert_eq!(state.get(Register::Rbx), 0x2468_ACF0);

    // shrx ebx, r9d, ecx.
    let state = assert_native_bmi(&[0xC4, 0xC2, 0x73, 0xF7, 0xD9, 0xF4], |cpu, _| {
        cpu.set(Register::R9, 0x1234_5678);
        cpu.set(Register::Rcx, 33);
    });
    assert_eq!(state.get(Register::Rbx), 0x091A_2B3C);

    // sarx ebx, r9d, ecx: arithmetic sign extension occurs inside the
    // 32-bit result, which then zero-extends into RBX.
    let state = assert_native_bmi(&[0xC4, 0xC2, 0x72, 0xF7, 0xD9, 0xF4], |cpu, _| {
        cpu.set(Register::R9, 0x0000_0000_EDCB_A988);
        cpu.set(Register::Rcx, 33);
    });
    assert_eq!(state.get(Register::Rbx), 0xF6E5_D4C4);

    // rorx ebx, r9d, 37: the immediate count is reduced modulo 32.
    let state = assert_native_bmi(&[0xC4, 0xC3, 0x7B, 0xF0, 0xD9, 0x25, 0xF4], |cpu, _| {
        cpu.set(Register::R9, 0x1234_5678)
    });
    assert_eq!(state.get(Register::Rbx), 0xC091_A2B3);

    // shlx rbx, r9, rcx: the 64-bit count masks to 65 & 63 = 1.
    let state = assert_native_bmi(&[0xC4, 0xC2, 0xF1, 0xF7, 0xD9, 0xF4], |cpu, _| {
        cpu.set(Register::R9, 0x1234_5678_9ABC_DEF0);
        cpu.set(Register::Rcx, 65);
    });
    assert_eq!(state.get(Register::Rbx), 0x2468_ACF1_3579_BDE0);

    // shrx rbx, r9, rcx.
    let state = assert_native_bmi(&[0xC4, 0xC2, 0xF3, 0xF7, 0xD9, 0xF4], |cpu, _| {
        cpu.set(Register::R9, 0x1234_5678_9ABC_DEF0);
        cpu.set(Register::Rcx, 65);
    });
    assert_eq!(state.get(Register::Rbx), 0x091A_2B3C_4D5E_6F78);

    // sarx rbx, r9, rcx: a negative 64-bit source keeps its sign through
    // the arithmetic shift.
    let state = assert_native_bmi(&[0xC4, 0xC2, 0xF2, 0xF7, 0xD9, 0xF4], |cpu, _| {
        cpu.set(Register::R9, 0xEDCB_A987_6543_2110);
        cpu.set(Register::Rcx, 65);
    });
    assert_eq!(state.get(Register::Rbx), 0xF6E5_D4C3_B2A1_9088);

    // rorx rbx, r9, 69 rotates by 69 & 63 = 5.
    let state = assert_native_bmi(&[0xC4, 0xC3, 0xFB, 0xF0, 0xD9, 0x45, 0xF4], |cpu, _| {
        cpu.set(Register::R9, 0x1234_5678_9ABC_DEF0)
    });
    assert_eq!(state.get(Register::Rbx), 0x8091_A2B3_C4D5_E6F7);
}

#[test]
fn cmp_sbb_orb_slot_selection_matches_the_interpreter() {
    // The guest futex wake helper's slot pick (0x14000630c):
    // edx = ~low & 0x7f; cmp edx,1; sbb edx,edx; or dl,al where
    // al = low & 0x7f — slot is low&0x7f, or 0xff when low&0x7f is
    // 0x7f. Exercises guest-CF delivery into SBB in DBT.
    let code = [
        0x44, 0x89, 0xca, // mov edx, r9d
        0x44, 0x89, 0xc8, // mov eax, r9d
        0xf7, 0xd2, // not edx
        0x24, 0x7f, // and al, 0x7f
        0x83, 0xe2, 0x7f, // and edx, 0x7f
        0x83, 0xfa, 0x01, // cmp edx, 1
        0x19, 0xd2, // sbb edx, edx
        0x08, 0xc2, // or dl, al
        0xf4,
    ];
    for (low, want_dl) in [
        (0x05u64, 0x05u8),
        (0x7f, 0xff),
        (0x00, 0x00),
        (0x1234_5605, 0x05),
    ] {
        let state = assert_native_shift(&code, |cpu, _| cpu.set(Register::R9, low));
        assert_eq!(state.get(Register::Rdx) as u8, want_dl, "low={low:#x}");
    }
}

#[test]
fn bmi2_variable_shift_aliases_destination_source_and_count() {
    // shlx edx, edx, edx. Starting at one, the count and source are both
    // one, so the result is two even though all three operands alias.
    let state = assert_native_bmi(&[0xC4, 0xE2, 0x69, 0xF7, 0xD2, 0xF4], |cpu, _| {
        cpu.set(Register::Rdx, 1);
    });
    assert_eq!(state.get(Register::Rdx), 2);
}

/// Run one classic shift/rotate lowering natively and through the
/// interpreter, requiring zero interpreter fallbacks (the same shape
/// as `assert_native_bmi`).
fn assert_native_shift(code: &[u8], setup: impl Fn(&mut CpuState, &mut GuestMemory)) -> CpuState {
    let (mut engine, mut native, mut native_memory) = fixture(code);
    setup(&mut native, &mut native_memory);
    let translated = engine.run(&mut native, &mut native_memory, 16);
    assert_eq!(translated.exit_reason, ExitReason::Halt);
    assert_eq!(engine.metrics.interpreter_fallbacks, 0);

    let (_, mut interpreted, mut memory) = fixture(code);
    setup(&mut interpreted, &mut memory);
    let result = crate::cpu::Interpreter::new(interpreted, &mut memory, 16).run();
    assert_eq!(result.exit_reason, ExitReason::Halt);
    assert_eq!(result.final_state, translated.final_state);
    translated.final_state
}

#[test]
fn classic_shifts_and_rotates_are_native_with_exact_flags() {
    // shl eax, 1 with the sign bit set: result zero, the bit shifted
    // out is CF, OF compares the result sign against the new CF.
    let state = assert_native_shift(
        &[0xB8, 0x00, 0x00, 0x00, 0x80, 0xC1, 0xE0, 0x01, 0xF4],
        |_, _| {},
    );
    assert_eq!(state.get(Register::Rax), 0);
    assert!(state.flags.cf && state.flags.zf && state.flags.of);
    assert!(state.flags.pf && !state.flags.sf && !state.flags.af);

    // shr eax, 1: CF is the bit shifted out, OF is the old sign bit.
    let state = assert_native_shift(
        &[0xB8, 0x01, 0x00, 0x00, 0x80, 0xC1, 0xE8, 0x01, 0xF4],
        |_, _| {},
    );
    assert_eq!(state.get(Register::Rax), 0x4000_0000);
    assert!(state.flags.cf && state.flags.of && state.flags.pf);
    assert!(!state.flags.zf && !state.flags.sf);

    // sar eax, 1 sign-fills, and OF is defined clear at count one.
    let state = assert_native_shift(
        &[0xB8, 0x01, 0x00, 0x00, 0x80, 0xC1, 0xF8, 0x01, 0xF4],
        |cpu, _| cpu.flags.of = true,
    );
    assert_eq!(state.get(Register::Rax), 0xC000_0000);
    assert!(state.flags.cf && state.flags.sf && !state.flags.of);

    // rol eax, 1 wraps the sign bit into CF; OF is msb(result) != CF.
    let state = assert_native_shift(
        &[0xB8, 0x00, 0x00, 0x00, 0x80, 0xC1, 0xC0, 0x01, 0xF4],
        |_, _| {},
    );
    assert_eq!(state.get(Register::Rax), 1);
    assert!(state.flags.cf && state.flags.of && !state.flags.zf);

    // ror eax, 1 wraps bit 0 into the sign bit; CF is the new sign bit
    // and OF compares the top two result bits.
    let state = assert_native_shift(
        &[0xB8, 0x01, 0x00, 0x00, 0x00, 0xC1, 0xC8, 0x01, 0xF4],
        |_, _| {},
    );
    assert_eq!(state.get(Register::Rax), 0x8000_0000);
    assert!(state.flags.cf && state.flags.of);

    // rcl eax, 1 with CF set on an all-ones operand rotates the carry
    // through bit 0 and back out of the sign bit.
    let state = assert_native_shift(
        &[0xB8, 0xFF, 0xFF, 0xFF, 0xFF, 0xC1, 0xD0, 0x01, 0xF4],
        |cpu, _| cpu.flags.cf = true,
    );
    assert_eq!(state.get(Register::Rax), 0xFFFF_FFFF);
    assert!(state.flags.cf && !state.flags.of);

    // rcr eax, 1 with CF set on zero moves the carry into the sign bit.
    let state = assert_native_shift(
        &[0xB8, 0x00, 0x00, 0x00, 0x00, 0xC1, 0xD8, 0x01, 0xF4],
        |cpu, _| cpu.flags.cf = true,
    );
    assert_eq!(state.get(Register::Rax), 0x8000_0000);
    assert!(!state.flags.cf && state.flags.of);

    // shl rax, cl masks the count to 6 bits: 65 behaves as 1.
    let state = assert_native_shift(
        &[
            0x48, 0xB8, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xD3, 0xE0, 0xF4,
        ],
        |cpu, _| cpu.set(Register::Rcx, 65),
    );
    assert_eq!(state.get(Register::Rax), 2);

    // shl al, cl at count 9 (>= the 8-bit width) keeps the previous CF
    // under the shared semantics' undefined-flag rule.
    let state = assert_native_shift(
        &[0xB0, 0x81, 0xB9, 0x09, 0x00, 0x00, 0x00, 0xD2, 0xE0, 0xF4],
        |cpu, _| cpu.flags.cf = true,
    );
    assert_eq!(state.get(Register::Rax) & 0xFF, 0);
    assert!(state.flags.cf && state.flags.zf);
}

#[test]
fn classic_shift_zero_count_and_memory_forms_commit_nothing_on_fault() {
    // shl eax, cl with CL=32 masks to zero at 32-bit width: the operand
    // and every flag keep the values xor edx, edx established.
    let state = assert_native_shift(
        &[
            0xB8, 0x78, 0x56, 0x34, 0x12, // mov eax, 0x12345678
            0x31, 0xD2, // xor edx, edx
            0xD3, 0xE0, // shl eax, cl
            0xF4,
        ],
        |cpu, _| cpu.set(Register::Rcx, 32),
    );
    assert_eq!(state.get(Register::Rax), 0x1234_5678);
    assert!(state.flags.zf && state.flags.pf);
    assert!(!state.flags.cf && !state.flags.sf && !state.flags.of);

    // shl dword [rbx], 8 through checked guest memory.
    let code = [0xC1, 0x23, 0x08, 0xF4];
    let setup = |cpu: &mut CpuState, memory: &mut GuestMemory| {
        cpu.set(Register::Rbx, 0x4000);
        cpu.flags.cf = true;
        memory
            .map_region(0x4000, 0x100, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_u32(0x4000, 0x1234_5678).unwrap();
    };
    assert_native_shift(&code, setup);
    let (mut engine, mut cpu, mut dbt_memory) = fixture(&code);
    setup(&mut cpu, &mut dbt_memory);
    assert_eq!(
        engine.run(&mut cpu, &mut dbt_memory, 16).exit_reason,
        ExitReason::Halt
    );
    assert_eq!(engine.metrics.interpreter_fallbacks, 0);
    assert_eq!(dbt_memory.read_u32(0x4000).unwrap(), 0x3456_7800);
    assert!(!cpu.flags.cf && !cpu.flags.zf && !cpu.flags.sf);

    // The same shift at an unmapped address faults before the memory or
    // any flag changes, and never falls back.
    let (mut engine, mut cpu, mut memory) = fixture(&code);
    cpu.set(Register::Rbx, 0x8000);
    cpu.flags.cf = true;
    cpu.flags.zf = true;
    assert!(matches!(
        engine.run(&mut cpu, &mut memory, 16).exit_reason,
        ExitReason::MemoryFault(_)
    ));
    assert_eq!(engine.metrics.interpreter_fallbacks, 0);
    assert!(cpu.flags.cf && cpu.flags.zf);
}

#[test]
fn double_shifts_are_native_with_exact_flags() {
    // shld eax, ebx, 1: the source bit enters bit 0, CF is the bit
    // shifted out of the destination, OF is set: the sign changed.
    let state = assert_native_shift(&[0x0F, 0xA4, 0xD8, 0x01, 0xF4], |cpu, _| {
        cpu.set(Register::Rax, 0x4000_0000);
        cpu.set(Register::Rbx, 0x8000_0000);
    });
    assert_eq!(state.get(Register::Rax), 0x8000_0001);
    assert!(!state.flags.cf && state.flags.sf && state.flags.of);
    assert!(!state.flags.zf && !state.flags.pf);

    // shrd eax, ebx, 8 (SDM known answer).
    let state = assert_native_shift(&[0x0F, 0xAC, 0xD8, 0x08, 0xF4], |cpu, _| {
        cpu.set(Register::Rax, 0x1234_56F0);
        cpu.set(Register::Rbx, 0x9ABC_DE77);
    });
    assert_eq!(state.get(Register::Rax), 0x7712_3456);
    assert!(state.flags.cf && !state.flags.zf);

    // shld eax, ebx, cl with CL=32 masks to zero: nothing changes.
    let state = assert_native_shift(&[0x0F, 0xA5, 0xD8, 0xF4], |cpu, _| {
        cpu.set(Register::Rax, 0x1234_5678);
        cpu.set(Register::Rbx, 0xFFFF_FFFF);
        cpu.set(Register::Rcx, 32);
        cpu.flags.cf = true;
        cpu.flags.zf = true;
    });
    assert_eq!(state.get(Register::Rax), 0x1234_5678);
    assert!(state.flags.cf && state.flags.zf);

    // shld ax, bx, 17 exceeds the 16-bit width: the shared semantics
    // write the 32-bit-concatenated result and keep every flag.
    let state = assert_native_shift(&[0x66, 0x0F, 0xA4, 0xD8, 0x11, 0xF4], |cpu, _| {
        cpu.set(Register::Rax, 0x1122_3344_5566_8001);
        cpu.set(Register::Rbx, 0x8002);
        cpu.flags.cf = true;
        cpu.flags.zf = true;
    });
    assert_eq!(state.get(Register::Rax), 0x1122_3344_5566_0004);
    assert!(state.flags.cf && state.flags.zf);
}

#[test]
fn bmi2_memory_sources_use_checked_accesses_and_match_the_interpreter() {
    // shlx r10d, dword [rsi + rdi*4 + 16], r12d.
    let state = assert_native_bmi(
        &[0xC4, 0x62, 0x19, 0xF7, 0x54, 0xBE, 0x10, 0xF4],
        |cpu, memory| {
            cpu.set(Register::Rsi, 0x1FF0);
            cpu.set(Register::Rdi, 0);
            cpu.set(Register::R12, 5);
            memory
                .map_region(0x2000, 0x100, MemoryPermissions::READ_WRITE)
                .unwrap();
            memory.write_u32(0x2000, 0x1234_5678).unwrap();
        },
    );
    assert_eq!(state.get(Register::R10), 0x468A_CF00);

    // sarx r10, qword [rsi + rdi*4 + 16], r12.
    let state = assert_native_bmi(
        &[0xC4, 0x62, 0x9A, 0xF7, 0x54, 0xBE, 0x10, 0xF4],
        |cpu, memory| {
            cpu.set(Register::Rsi, 0x1FF0);
            cpu.set(Register::Rdi, 0);
            cpu.set(Register::R12, 13);
            memory
                .map_region(0x2000, 0x100, MemoryPermissions::READ_WRITE)
                .unwrap();
            memory.write_u64(0x2000, 0xEDCB_A987_6543_2110).unwrap();
        },
    );
    assert_eq!(state.get(Register::R10), 0xFFFF_6E5D_4C3B_2A19);

    // rorx r10d, dword [rsi + rdi*4 + 16], 37.
    let state = assert_native_bmi(
        &[0xC4, 0x63, 0x7B, 0xF0, 0x54, 0xBE, 0x10, 0x25, 0xF4],
        |cpu, memory| {
            cpu.set(Register::Rsi, 0x1FF0);
            cpu.set(Register::Rdi, 0);
            memory
                .map_region(0x2000, 0x100, MemoryPermissions::READ_WRITE)
                .unwrap();
            memory.write_u32(0x2000, 0x1234_5678).unwrap();
        },
    );
    assert_eq!(state.get(Register::R10), 0xC091_A2B3);
}

#[test]
fn mulx_is_native_and_matches_the_interpreter() {
    // mulx ebx, r9d, ecx. High bits of the implicit EDX multiplier and
    // ECX multiplicand do not participate in the 32-bit product.
    let state = assert_native_bmi(&[0xC4, 0xE2, 0x33, 0xF6, 0xD9, 0xF4], |cpu, _| {
        cpu.set(Register::Rdx, 0xAAAA_AAAA_FFFF_FFFF);
        cpu.set(Register::Rcx, 0x5555_5555_FFFF_FFFF);
    });
    assert_eq!(state.get(Register::R9), 1);
    assert_eq!(state.get(Register::Rbx), 0xFFFF_FFFE);

    // mulx rbx, r9, rcx: RBX receives the high half and R9 the low half.
    let state = assert_native_bmi(&[0xC4, 0xE2, 0xB3, 0xF6, 0xD9, 0xF4], |cpu, _| {
        cpu.set(Register::Rdx, u64::MAX);
        cpu.set(Register::Rcx, u64::MAX);
    });
    assert_eq!(state.get(Register::R9), 1);
    assert_eq!(state.get(Register::Rbx), u64::MAX - 1);
}

#[test]
fn mulx_aliased_destinations_write_low_before_high() {
    // mulx ebx, ebx, ecx. When both destinations are EBX, the low write
    // happens first and the high half remains visible.
    let state = assert_native_bmi(&[0xC4, 0xE2, 0x63, 0xF6, 0xD9, 0xF4], |cpu, _| {
        cpu.set(Register::Rdx, u64::MAX);
        cpu.set(Register::Rcx, u64::MAX);
    });
    assert_eq!(state.get(Register::Rbx), 0xFFFF_FFFE);
}

#[test]
fn mulx_memory_sources_are_checked_before_any_destination_write() {
    // mulx r10d, r12d, dword [rsi + rdi*4 + 16].
    let code = [0xC4, 0x62, 0x1B, 0xF6, 0x54, 0xBE, 0x10, 0xF4];
    let state = assert_native_bmi(&code, |cpu, memory| {
        cpu.set(Register::Rsi, 0x1FF0);
        cpu.set(Register::Rdi, 0);
        cpu.set(Register::Rdx, 0xAAAA_AAAA_FFFF_FFFF);
        memory
            .map_region(0x2000, 0x100, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_u32(0x2000, 0xFFFF_FFFF).unwrap();
    });
    assert_eq!(state.get(Register::R12), 1);
    assert_eq!(state.get(Register::R10), 0xFFFF_FFFE);

    let (mut engine, mut cpu, mut memory) = fixture(&code);
    cpu.set(Register::Rsi, 0x1FF0);
    cpu.set(Register::Rdi, 0);
    cpu.set(Register::Rdx, u64::MAX);
    cpu.set(Register::R10, 0x1111_2222_3333_4444);
    cpu.set(Register::R12, 0x5555_6666_7777_8888);
    let result = engine.run(&mut cpu, &mut memory, 16);
    assert_eq!(
        result.exit_reason,
        ExitReason::MemoryFault(MemoryError::UnmappedAddress(0x2000))
    );
    assert_eq!(engine.metrics.interpreter_fallbacks, 0);
    assert_eq!(result.final_state.get(Register::R10), 0x1111_2222_3333_4444);
    assert_eq!(result.final_state.get(Register::R12), 0x5555_6666_7777_8888);
}

#[test]
fn pdep_pext_edge_masks_are_native_and_match_the_interpreter() {
    // pdep ebx, r9d, ecx: low source bits deposit into the sparse mask.
    let state = assert_native_bmi(&[0xC4, 0xE2, 0x33, 0xF5, 0xD9, 0xF4], |cpu, _| {
        cpu.set(Register::R9, 0xFFFF_FFFF);
        cpu.set(Register::Rcx, 0xAAAA_AAAA);
    });
    assert_eq!(state.get(Register::Rbx), 0xAAAA_AAAA);

    // pext ebx, r9d, ecx compresses the alternating masked bits.
    let state = assert_native_bmi(&[0xC4, 0xE2, 0x32, 0xF5, 0xD9, 0xF4], |cpu, _| {
        cpu.set(Register::R9, 0xFFFF_FFFF);
        cpu.set(Register::Rcx, 0xAAAA_AAAA);
    });
    assert_eq!(state.get(Register::Rbx), 0xFFFF);

    // pdep rbx, r9, rcx: the low source bit reaches the top mask bit.
    let state = assert_native_bmi(&[0xC4, 0xE2, 0xB3, 0xF5, 0xD9, 0xF4], |cpu, _| {
        cpu.set(Register::R9, 1);
        cpu.set(Register::Rcx, 0x8000_0000_0000_0000);
    });
    assert_eq!(state.get(Register::Rbx), 0x8000_0000_0000_0000);

    // pext rbx, r9, rcx: the top masked source bit compresses to bit zero.
    let state = assert_native_bmi(&[0xC4, 0xE2, 0xB2, 0xF5, 0xD9, 0xF4], |cpu, _| {
        cpu.set(Register::R9, 0x8000_0000_0000_0000);
        cpu.set(Register::Rcx, 0x8000_0000_0000_0000);
    });
    assert_eq!(state.get(Register::Rbx), 1);

    // A zero mask terminates either loop without touching flags or writing
    // a nonzero destination.
    for op in [0x33, 0x32] {
        let state = assert_native_bmi(&[0xC4, 0xE2, op, 0xF5, 0xD9, 0xF4], |cpu, _| {
            cpu.set(Register::R9, u64::MAX);
            cpu.set(Register::Rcx, 0);
            cpu.set(Register::Rbx, 0xFFFF_FFFF);
        });
        assert_eq!(state.get(Register::Rbx), 0);
    }
}

#[test]
fn pdep_pext_alias_and_memory_mask_are_native() {
    // pdep edx, edx, edx. The all-equal source/mask reads happen before the
    // one destination write.
    let state = assert_native_bmi(&[0xC4, 0xE2, 0x6B, 0xF5, 0xD2, 0xF4], |cpu, _| {
        cpu.set(Register::Rdx, 0xF0);
    });
    assert_eq!(state.get(Register::Rdx), 0);

    // pext edx, edx, edx compresses the four set bits to 0xF.
    let state = assert_native_bmi(&[0xC4, 0xE2, 0x6A, 0xF5, 0xD2, 0xF4], |cpu, _| {
        cpu.set(Register::Rdx, 0xF0);
    });
    assert_eq!(state.get(Register::Rdx), 0xF);

    // pext r10d, r12d, dword [rsi + rdi*4 + 16]. The checked memory mask is
    // read before the destination write.
    let state = assert_native_bmi(
        &[0xC4, 0x62, 0x1A, 0xF5, 0x54, 0xBE, 0x10, 0xF4],
        |cpu, memory| {
            cpu.set(Register::Rsi, 0x1FF0);
            cpu.set(Register::Rdi, 0);
            cpu.set(Register::R12, 0xB);
            memory
                .map_region(0x2000, 0x100, MemoryPermissions::READ_WRITE)
                .unwrap();
            memory.write_u32(0x2000, 5).unwrap();
        },
    );
    assert_eq!(state.get(Register::R10), 1);
}

#[test]
fn tzcnt_lzcnt_widths_zero_sources_and_flags_are_native() {
    // tzcnt ebx, r9d: only the low 32 bits participate; their bit 4 gives
    // count 4, so CF and ZF both clear.
    let state = assert_native_bmi(&[0xF3, 0x41, 0x0F, 0xBC, 0xD9, 0xF4], |cpu, _| {
        cpu.set(Register::R9, 0xFFFF_FFFF_0000_0010);
    });
    assert_eq!(state.get(Register::Rbx), 4);
    assert!(!state.flags.cf && !state.flags.zf);

    // A zero low 32-bit source clamps the count to the operand width and
    // sets CF. Bits above the operand must not make the source nonzero.
    let state = assert_native_bmi(&[0xF3, 0x41, 0x0F, 0xBC, 0xD9, 0xF4], |cpu, _| {
        cpu.set(Register::R9, 1u64 << 32);
    });
    assert_eq!(state.get(Register::Rbx), 32);
    assert!(state.flags.cf && !state.flags.zf);

    // lzcnt bx, r9w counts in exactly 16 bits and preserves the upper 48
    // destination bits, as a 16-bit register write requires.
    let state = assert_native_bmi(&[0x66, 0xF3, 0x41, 0x0F, 0xBD, 0xD9, 0xF4], |cpu, _| {
        cpu.set(Register::R9, 0x1_0000_0008);
        cpu.set(Register::Rbx, 0x1122_3344_5566_AAAA);
    });
    assert_eq!(state.get(Register::Rbx), 0x1122_3344_5566_000C);
    assert!(!state.flags.cf && !state.flags.zf);

    // lzcnt rbx, r9 with the top bit set has count zero, so ZF is set and
    // CF remains clear.
    let state = assert_native_bmi(&[0xF3, 0x49, 0x0F, 0xBD, 0xD9, 0xF4], |cpu, _| {
        cpu.set(Register::R9, 1u64 << 63);
    });
    assert_eq!(state.get(Register::Rbx), 0);
    assert!(!state.flags.cf && state.flags.zf);

    // A zero 64-bit source counts the whole width and sets CF.
    let state = assert_native_bmi(&[0xF3, 0x49, 0x0F, 0xBC, 0xD9, 0xF4], |cpu, _| {
        cpu.set(Register::R9, 0);
    });
    assert_eq!(state.get(Register::Rbx), 64);
    assert!(state.flags.cf && !state.flags.zf);
}

#[test]
fn tzcnt_memory_source_is_checked_before_any_commit() {
    // tzcnt r10, qword [rsi + rdi*4 + 16].
    let state = assert_native_bmi(
        &[0xF3, 0x4C, 0x0F, 0xBC, 0x54, 0xBE, 0x10, 0xF4],
        |cpu, memory| {
            cpu.set(Register::Rsi, 0x1FF0);
            cpu.set(Register::Rdi, 0);
            memory
                .map_region(0x2000, 0x100, MemoryPermissions::READ_WRITE)
                .unwrap();
            memory.write_u64(0x2000, 0x8000).unwrap();
        },
    );
    assert_eq!(state.get(Register::R10), 15);
    assert!(!state.flags.cf && !state.flags.zf);

    // The same form at an unmapped address faults before the destination
    // or flags change.
    let code = [0xF3, 0x4C, 0x0F, 0xBC, 0x54, 0xBE, 0x10, 0xF4];
    let (mut engine, mut cpu, mut memory) = fixture(&code);
    cpu.set(Register::Rsi, 0x8FF0);
    cpu.set(Register::Rdi, 0);
    cpu.set(Register::R10, 0x1122);
    cpu.flags.cf = false;
    cpu.flags.zf = false;
    let result = engine.run(&mut cpu, &mut memory, 16);
    assert!(matches!(result.exit_reason, ExitReason::MemoryFault(_)));
    assert_eq!(cpu.get(Register::R10), 0x1122);
    assert!(!cpu.flags.cf && !cpu.flags.zf);
    assert_eq!(engine.metrics.interpreter_fallbacks, 0);
}

#[test]
fn popcnt_widths_dense_zero_sources_and_flags_are_native() {
    // popcnt ebx, r9d: only the low 32 dense bits count, even when the
    // architectural register has one bits above them.
    let state = assert_native_bmi(&[0xF3, 0x41, 0x0F, 0xB8, 0xD9, 0xF4], |cpu, _| {
        cpu.set(Register::R9, u64::MAX);
        cpu.flags.cf = true;
        cpu.flags.of = true;
        cpu.flags.sf = true;
        cpu.flags.pf = true;
        cpu.flags.af = true;
    });
    assert_eq!(state.get(Register::Rbx), 32);
    assert!(!state.flags.zf);
    assert!(!state.flags.cf && !state.flags.of && !state.flags.sf);
    assert!(!state.flags.pf && !state.flags.af);

    // A zero low 32-bit source counts zero, sets ZF, and clears the other
    // five flags even though the high register bits are nonzero.
    let state = assert_native_bmi(&[0xF3, 0x41, 0x0F, 0xB8, 0xD9, 0xF4], |cpu, _| {
        cpu.set(Register::R9, u64::MAX << 32);
        cpu.flags.cf = true;
        cpu.flags.zf = false;
    });
    assert_eq!(state.get(Register::Rbx), 0);
    assert!(state.flags.zf && !state.flags.cf);

    // popcnt bx, r9w counts exactly 16 bits and preserves the upper 48
    // destination bits.
    let state = assert_native_bmi(&[0x66, 0xF3, 0x41, 0x0F, 0xB8, 0xD9, 0xF4], |cpu, _| {
        cpu.set(Register::R9, 0x1_0000_F00F);
        cpu.set(Register::Rbx, 0x1122_3344_5566_AAAA);
    });
    assert_eq!(state.get(Register::Rbx), 0x1122_3344_5566_0008);

    // popcnt rbx, r9 counts both the low and high set bits of a 64-bit
    // sparse source.
    let state = assert_native_bmi(&[0xF3, 0x49, 0x0F, 0xB8, 0xD9, 0xF4], |cpu, _| {
        cpu.set(Register::R9, (1u64 << 63) | 1);
    });
    assert_eq!(state.get(Register::Rbx), 2);
    assert!(!state.flags.zf);
}

#[test]
fn popcnt_memory_source_is_checked_before_any_commit() {
    // popcnt r10, qword [rsi + rdi*4 + 16].
    let state = assert_native_bmi(
        &[0xF3, 0x4C, 0x0F, 0xB8, 0x54, 0xBE, 0x10, 0xF4],
        |cpu, memory| {
            cpu.set(Register::Rsi, 0x1FF0);
            cpu.set(Register::Rdi, 0);
            memory
                .map_region(0x2000, 0x100, MemoryPermissions::READ_WRITE)
                .unwrap();
            memory.write_u64(0x2000, 0xF0F0_F0F0_F0F0_F0F0).unwrap();
        },
    );
    assert_eq!(state.get(Register::R10), 32);

    // An unmapped source leaves the destination and every flag unchanged.
    let code = [0xF3, 0x4C, 0x0F, 0xB8, 0x54, 0xBE, 0x10, 0xF4];
    let (mut engine, mut cpu, mut memory) = fixture(&code);
    cpu.set(Register::Rsi, 0x8FF0);
    cpu.set(Register::Rdi, 0);
    cpu.set(Register::R10, 0x1122);
    cpu.flags.cf = true;
    cpu.flags.zf = false;
    let result = engine.run(&mut cpu, &mut memory, 16);
    assert!(matches!(result.exit_reason, ExitReason::MemoryFault(_)));
    assert_eq!(cpu.get(Register::R10), 0x1122);
    assert!(cpu.flags.cf && !cpu.flags.zf);
    assert_eq!(engine.metrics.interpreter_fallbacks, 0);
}

#[test]
fn andn_register_memory_alias_widths_and_flags_are_native() {
    // andn ebx, r9d, ecx = ~r9d & ecx.
    let state = assert_native_bmi(&[0xC4, 0xE2, 0x30, 0xF2, 0xD9, 0xF4], |cpu, _| {
        cpu.set(Register::R9, 0xFFFF_FFFF_0000_00F0);
        cpu.set(Register::Rcx, 0x0000_0000_0000_0FFF);
        cpu.flags.cf = true;
        cpu.flags.of = true;
    });
    assert_eq!(state.get(Register::Rbx), 0xF0F);
    assert!(!state.flags.cf && !state.flags.of);
    assert!(!state.flags.zf && !state.flags.sf);

    // The same-register alias still uses the original value for both
    // inputs, so the result is zero and ZF is set.
    let state = assert_native_bmi(&[0xC4, 0xE2, 0x68, 0xF2, 0xD2, 0xF4], |cpu, _| {
        cpu.set(Register::Rdx, 0x1234_5678);
    });
    assert_eq!(state.get(Register::Rdx), 0);
    assert!(state.flags.zf && !state.flags.sf);

    // andn r10, r12, qword [rsi + rdi*4 + 16].
    let state = assert_native_bmi(
        &[0xC4, 0x62, 0x98, 0xF2, 0x54, 0xBE, 0x10, 0xF4],
        |cpu, memory| {
            cpu.set(Register::R12, 0x00FF_00FF_00FF_00FF);
            cpu.set(Register::Rsi, 0x1FF0);
            cpu.set(Register::Rdi, 0);
            memory
                .map_region(0x2000, 0x100, MemoryPermissions::READ_WRITE)
                .unwrap();
            memory.write_u64(0x2000, 0x8000_0000_F0F0_F0F0).unwrap();
        },
    );
    assert_eq!(state.get(Register::R10), 0x8000_0000_F000_F000);
    assert!(state.flags.sf && !state.flags.zf);
}

#[test]
fn bls_operations_flags_widths_alias_and_memory_are_native() {
    // blsi ebx, r9d isolates bit 3 of 0x18 and sets CF for nonzero input.
    let state = assert_native_bmi(&[0xC4, 0xC2, 0x60, 0xF3, 0xD9, 0xF4], |cpu, _| {
        cpu.set(Register::R9, 0x18);
    });
    assert_eq!(state.get(Register::Rbx), 8);
    assert!(state.flags.cf && !state.flags.zf && !state.flags.sf && !state.flags.of);

    // blsmsk ebx, r9d forms (source-1)^source. Its ZF is architecturally
    // clear even though the operation is in the same group.
    let state = assert_native_bmi(&[0xC4, 0xC2, 0x60, 0xF3, 0xD1, 0xF4], |cpu, _| {
        cpu.set(Register::R9, 8);
        cpu.flags.cf = false;
        cpu.flags.zf = true;
    });
    assert_eq!(state.get(Register::Rbx), 15);
    assert!(!state.flags.cf && !state.flags.zf && !state.flags.sf);

    // blsr ebx, r9d with a zero input produces zero, sets both CF and ZF,
    // and respects the low 32 input bits rather than high register bits.
    let state = assert_native_bmi(&[0xC4, 0xC2, 0x60, 0xF3, 0xC9, 0xF4], |cpu, _| {
        cpu.set(Register::R9, 1u64 << 32);
    });
    assert_eq!(state.get(Register::Rbx), 0);
    assert!(state.flags.cf && state.flags.zf && !state.flags.sf);

    // blsi rbx, r9 keeps the full 64-bit high bit and reports it in SF.
    let state = assert_native_bmi(&[0xC4, 0xC2, 0xE0, 0xF3, 0xD9, 0xF4], |cpu, _| {
        cpu.set(Register::R9, 1u64 << 63);
    });
    assert_eq!(state.get(Register::Rbx), 1u64 << 63);
    assert!(state.flags.cf && !state.flags.zf && state.flags.sf);

    // blsr edx, edx reads its source before overwriting the same register.
    let state = assert_native_bmi(&[0xC4, 0xE2, 0x68, 0xF3, 0xCA, 0xF4], |cpu, _| {
        cpu.set(Register::Rdx, 8);
    });
    assert_eq!(state.get(Register::Rdx), 0);
    assert!(!state.flags.cf && state.flags.zf);

    // blsi r10, qword [rsi + rdi*4 + 16] uses the checked memory source.
    let state = assert_native_bmi(
        &[0xC4, 0xE2, 0xA8, 0xF3, 0x5C, 0xBE, 0x10, 0xF4],
        |cpu, memory| {
            cpu.set(Register::Rsi, 0x1FF0);
            cpu.set(Register::Rdi, 0);
            memory
                .map_region(0x2000, 0x100, MemoryPermissions::READ_WRITE)
                .unwrap();
            memory.write_u64(0x2000, 0x30).unwrap();
        },
    );
    assert_eq!(state.get(Register::R10), 0x10);
    assert!(state.flags.cf && !state.flags.zf);
}

#[test]
fn bextr_bzhi_boundaries_flags_memory_and_alias_are_native() {
    // bextr ebx, r9d, ecx with START=4 and LENGTH=8 extracts the low
    // byte beginning at bit 4.
    let state = assert_native_bmi(&[0xC4, 0xC2, 0x70, 0xF7, 0xD9, 0xF4], |cpu, _| {
        cpu.set(Register::R9, 0xABCD_EF12);
        cpu.set(Register::Rcx, 0x0804);
        cpu.flags.cf = true;
        cpu.flags.of = true;
        cpu.flags.sf = true;
    });
    assert_eq!(state.get(Register::Rbx), 0xF1);
    assert!(!state.flags.cf && !state.flags.of && !state.flags.zf);
    assert!(state.flags.sf, "BEXTR does not write SF");

    // LENGTH zero is an empty extraction: zero result and ZF, with CF/OF
    // clear regardless of the source.
    let state = assert_native_bmi(&[0xC4, 0xC2, 0x70, 0xF7, 0xD9, 0xF4], |cpu, _| {
        cpu.set(Register::R9, u64::MAX);
        cpu.set(Register::Rcx, 0x0004);
    });
    assert_eq!(state.get(Register::Rbx), 0);
    assert!(state.flags.zf && !state.flags.cf && !state.flags.of);

    // bzhi ebx, r9d, ecx with index 8 keeps exactly the low byte.
    let state = assert_native_bmi(&[0xC4, 0xC2, 0x70, 0xF5, 0xD9, 0xF4], |cpu, _| {
        cpu.set(Register::R9, 0xABCD_EF12);
        cpu.set(Register::Rcx, 8);
    });
    assert_eq!(state.get(Register::Rbx), 0x12);
    assert!(!state.flags.cf && !state.flags.zf && !state.flags.sf);

    // Index zero clears every bit in range without setting CF.
    let state = assert_native_bmi(&[0xC4, 0xC2, 0x70, 0xF5, 0xD9, 0xF4], |cpu, _| {
        cpu.set(Register::R9, u64::MAX);
        cpu.set(Register::Rcx, 0);
    });
    assert_eq!(state.get(Register::Rbx), 0);
    assert!(!state.flags.cf && state.flags.zf);

    // Index 40 is outside a 32-bit operand, so the source is unchanged
    // and CF is set.
    let state = assert_native_bmi(&[0xC4, 0xC2, 0x70, 0xF5, 0xD9, 0xF4], |cpu, _| {
        cpu.set(Register::R9, 0x8000_0001);
        cpu.set(Register::Rcx, 40);
    });
    assert_eq!(state.get(Register::Rbx), 0x8000_0001);
    assert!(state.flags.cf && !state.flags.zf && state.flags.sf);

    // bextr edx, edx, edx reads source and control before overwriting the
    // shared destination.
    let state = assert_native_bmi(&[0xC4, 0xE2, 0x68, 0xF7, 0xD2, 0xF4], |cpu, _| {
        cpu.set(Register::Rdx, 0x0804);
    });
    assert_eq!(state.get(Register::Rdx), 0x80);

    // bzhi r10, qword [rsi + rdi*4 + 16], r12 uses a checked memory source.
    let state = assert_native_bmi(
        &[0xC4, 0x62, 0x98, 0xF5, 0x54, 0xBE, 0x10, 0xF4],
        |cpu, memory| {
            cpu.set(Register::Rsi, 0x1FF0);
            cpu.set(Register::Rdi, 0);
            cpu.set(Register::R12, 16);
            memory
                .map_region(0x2000, 0x100, MemoryPermissions::READ_WRITE)
                .unwrap();
            memory.write_u64(0x2000, 0x0000_0000_0001_2345).unwrap();
        },
    );
    assert_eq!(state.get(Register::R10), 0x2345);
    assert!(!state.flags.cf && !state.flags.zf);
}

#[test]
fn crc32_widths_initial_values_aliases_and_memory_are_native() {
    if !crc32_native_available() {
        return;
    }

    // crc32 ebx, r9b uses only the low source byte and the low 32 bits of
    // the initial destination CRC.
    let state = assert_native_bmi(&[0xF2, 0x41, 0x0F, 0x38, 0xF0, 0xD9, 0xF4], |cpu, _| {
        cpu.set(Register::Rbx, 0xFFFF_FFFF_1234_5678);
        cpu.set(Register::R9, 0xFFFF_FFFF_FFFF_FF9A);
    });
    assert_eq!(state.get(Register::Rbx), 0x0219_ECBB);

    // crc32 ebx, r9w consumes the word low byte first.
    let state = assert_native_bmi(
        &[0x66, 0xF2, 0x41, 0x0F, 0x38, 0xF1, 0xD9, 0xF4],
        |cpu, _| {
            cpu.set(Register::Rbx, 0x89AB_CDEF);
            cpu.set(Register::R9, 0xFFFF_0000_BEAF);
        },
    );
    assert_eq!(state.get(Register::Rbx), 0x9DDF_E856);

    // crc32 ebx, r9d consumes all four bytes little-endian.
    let state = assert_native_bmi(&[0xF2, 0x41, 0x0F, 0x38, 0xF1, 0xD9, 0xF4], |cpu, _| {
        cpu.set(Register::Rbx, u64::from(u32::MAX));
        cpu.set(Register::R9, 0x1234_5678);
    });
    assert_eq!(state.get(Register::Rbx), 0x4DEC_E20C);

    // crc32 rbx, r9 consumes eight bytes and zero-extends the 32-bit CRC
    // into the 64-bit destination.
    let state = assert_native_bmi(&[0xF2, 0x49, 0x0F, 0x38, 0xF1, 0xD9, 0xF4], |cpu, _| {
        cpu.set(Register::Rbx, 0xFFFF_FFFF_1234_5678);
        cpu.set(Register::R9, 0x0123_4567_89AB_CDEF);
    });
    assert_eq!(state.get(Register::Rbx), 0xA3D2_07BE);

    // crc32 edx, edx reads the initial CRC and source before overwriting
    // the shared register.
    let state = assert_native_bmi(&[0xF2, 0x0F, 0x38, 0xF1, 0xD2, 0xF4], |cpu, _| {
        cpu.set(Register::Rdx, 0x1234_5678);
    });
    assert_eq!(state.get(Register::Rdx), 0);

    // crc32 ebx, ah exercises the high-byte register path before masking.
    let state = assert_native_bmi(&[0xF2, 0x0F, 0x38, 0xF0, 0xDC, 0xF4], |cpu, _| {
        cpu.set(Register::Rbx, 0);
        cpu.set(Register::Rax, 0x7700);
    });
    assert_eq!(state.get(Register::Rbx), 0xA552_30E6);

    // crc32 r10, qword [rsi + rdi*4 + 16] uses the checked memory source.
    let state = assert_native_bmi(
        &[0xF2, 0x4C, 0x0F, 0x38, 0xF1, 0x54, 0xBE, 0x10, 0xF4],
        |cpu, memory| {
            cpu.set(Register::R10, 0);
            cpu.set(Register::Rsi, 0x1FF0);
            cpu.set(Register::Rdi, 0);
            memory
                .map_region(0x2000, 0x100, MemoryPermissions::READ_WRITE)
                .unwrap();
            memory.write_u64(0x2000, 0x0123_4567_89AB_CDEF).unwrap();
        },
    );
    assert_eq!(state.get(Register::R10), 0xE998_6AA9);
}

#[test]
fn register_cmpxchg_widths_aliases_and_high_bytes_are_native() {
    // cmpxchg ebx, ecx: mismatch loads the old destination into EAX.
    let state = assert_native_bmi(&[0x0F, 0xB1, 0xCB, 0xF4], |cpu, _| {
        cpu.set(Register::Rax, 0x1000);
        cpu.set(Register::Rbx, 0x2000);
        cpu.set(Register::Rcx, 0xDEAD_BEEF);
    });
    assert_eq!(state.get(Register::Rax), 0x2000);
    assert_eq!(state.get(Register::Rbx), 0x2000);
    assert!(!state.flags.zf);

    // cmpxchg ebx, ecx: equality stores the source and sets ZF.
    let state = assert_native_bmi(&[0x0F, 0xB1, 0xCB, 0xF4], |cpu, _| {
        cpu.set(Register::Rax, 0x2000);
        cpu.set(Register::Rbx, 0x2000);
        cpu.set(Register::Rcx, 0xDEAD_BEEF);
    });
    assert_eq!(state.get(Register::Rax), 0x2000);
    assert_eq!(state.get(Register::Rbx), 0xDEAD_BEEF);
    assert!(state.flags.zf);

    // cmpxchg rbx, rcx: a 64-bit boundary comparison exercises SF/OF.
    let state = assert_native_bmi(&[0x48, 0x0F, 0xB1, 0xCB, 0xF4], |cpu, _| {
        cpu.set(Register::Rax, 0x8000_0000_0000_0000);
        cpu.set(Register::Rbx, 1);
        cpu.set(Register::Rcx, 0x1234_5678_9ABC_DEF0);
    });
    assert_eq!(state.get(Register::Rax), 1);
    assert_eq!(state.get(Register::Rbx), 1);
    assert!(!state.flags.sf);
    assert!(state.flags.of);

    // cmpxchg bx, cx: word sign/overflow come from bit 15, not bit 31.
    assert_native_bmi(&[0x66, 0x0F, 0xB1, 0xCB, 0xF4], |cpu, _| {
        cpu.set(Register::Rax, 0x8000);
        cpu.set(Register::Rbx, 1);
        cpu.set(Register::Rcx, 0xBEEF);
    });

    // cmpxchg ah, bl: the accumulator is AL while the destination is the
    // high byte of RAX. The comparison and partial writes must stay apart.
    let state = assert_native_bmi(&[0x0F, 0xB0, 0xDC, 0xF4], |cpu, _| {
        cpu.set(Register::Rax, 0x1122_3344_5566_7777);
        cpu.set(Register::Rbx, 0x99);
    });
    assert_eq!(state.get(Register::Rax), 0x1122_3344_5566_9977);
    assert!(state.flags.zf);

    // cmpxchg eax, edx aliases the accumulator and destination. Equality is
    // certain and the shared register must end as the source, not the old
    // accumulator value.
    let state = assert_native_bmi(&[0x0F, 0xB1, 0xD0, 0xF4], |cpu, _| {
        cpu.set(Register::Rax, 0x1234_5678);
        cpu.set(Register::Rdx, 0xCAFE_BABE);
    });
    assert_eq!(state.get(Register::Rax), 0xCAFE_BABE);
    assert!(state.flags.zf);

    // Memory cmpxchg is native now (locked-RMW CAS path). DIV
    // keeps the shared semantics (no native lowering yet).
    let bytes = [0xF7, 0x30]; // div dword [rax]
    let memory_insn = decode(ENTRY, |address| {
        bytes.get((address - ENTRY) as usize).copied().ok_or(())
    })
    .unwrap();
    assert!(!is_native(&memory_insn));
}

/// `xchg [rax], rax` names its own destination through the register it
/// replaces: the memory address is RAX's old value, the memory receives the
/// old RAX, and RAX receives the old memory word. The plain memory form is
/// implicitly atomic on x86 and lowers through the locked-RMW path like the
/// LOCK-prefixed form.
#[test]
fn xchg_memory_with_its_own_address_register_uses_the_old_address() {
    let code = [0x48, 0x87, 0x00, 0xF4]; // xchg qword ptr [rax], rax; hlt
    let word = 0xDEAD_BEEF_0123_4567;
    let (mut engine, mut native, mut native_memory) = fixture(&code);
    native_memory
        .map_region(0x2000, 0x1000, MemoryPermissions::READ_WRITE)
        .unwrap();
    native.set(Register::Rax, 0x2000);
    native_memory.write_u64(0x2000, word).unwrap();
    let translated = engine.run(&mut native, &mut native_memory, 16);
    assert_eq!(translated.exit_reason, ExitReason::Halt);
    assert_eq!(engine.metrics.interpreter_fallbacks, 0);

    let (_, mut interpreted, mut memory) = fixture(&code);
    memory
        .map_region(0x2000, 0x1000, MemoryPermissions::READ_WRITE)
        .unwrap();
    interpreted.set(Register::Rax, 0x2000);
    memory.write_u64(0x2000, word).unwrap();
    let result = crate::cpu::Interpreter::new(interpreted, &mut memory, 16).run();
    assert_eq!(result.exit_reason, ExitReason::Halt);
    assert_eq!(result.final_state, translated.final_state);
    assert_eq!(
        native_memory.read_u64(0x2000).unwrap(),
        memory.read_u64(0x2000).unwrap()
    );
    assert_eq!(translated.final_state.get(Register::Rax), word);
    assert_eq!(native_memory.read_u64(0x2000).unwrap(), 0x2000);
}

#[test]
fn cmpxchg32_accumulator_upper_half_hit_and_miss() {
    // cmpxchg ebx, ecx (32-bit): success leaves RAX entirely unchanged,
    // including the upper 32 bits; failure loads only EAX (zero-extended)
    // with the old destination.
    let state = assert_native_bmi(&[0x0F, 0xB1, 0xCB, 0xF4], |cpu, _| {
        cpu.set(Register::Rax, 0xDEAD_BEEF_1234_5678);
        cpu.set(Register::Rbx, 0x1234_5678);
        cpu.set(Register::Rcx, 0xCAFE_BABE);
    });
    assert_eq!(state.get(Register::Rax), 0xDEAD_BEEF_1234_5678);
    assert_eq!(state.get(Register::Rbx), 0xCAFE_BABE);
    assert!(state.flags.zf);

    let state = assert_native_bmi(&[0x0F, 0xB1, 0xCB, 0xF4], |cpu, _| {
        cpu.set(Register::Rax, 0xDEAD_BEEF_9999_8888);
        cpu.set(Register::Rbx, 0x1234_5678);
        cpu.set(Register::Rcx, 0xCAFE_BABE);
    });
    assert_eq!(state.get(Register::Rax), 0x1234_5678);
    assert_eq!(state.get(Register::Rbx), 0x1234_5678);
    assert!(!state.flags.zf);

    // Memory destination (cmpxchg [rbx], ecx) runs on the shared
    // semantics; the same accumulator rule applies there.
    let code = [0x0F, 0xB1, 0x0B, 0xF4];
    for hit in [true, false] {
        let (mut engine, mut cpu, mut memory) = fixture(&code);
        memory
            .map_region_with_data(
                0x2000,
                8,
                MemoryPermissions::READ_WRITE,
                &0x1122_3344u32.to_le_bytes(),
            )
            .unwrap();
        cpu.set(Register::Rbx, 0x2000);
        cpu.set(
            Register::Rax,
            if hit {
                0xDEAD_0000_1122_3344
            } else {
                0xDEAD_0000_9999_8888
            },
        );
        cpu.set(Register::Rcx, 0xCAFE_BABE);
        let result = engine.run(&mut cpu, &mut memory, 16);
        assert_eq!(result.exit_reason, ExitReason::Halt);
        let expected_mem = if hit { 0xCAFE_BABE } else { 0x1122_3344 };
        assert_eq!(memory.read_u32(0x2000).unwrap(), expected_mem);
        let expected_rax = if hit {
            0xDEAD_0000_1122_3344
        } else {
            0x1122_3344
        };
        assert_eq!(cpu.get(Register::Rax), expected_rax, "hit={hit}");
        assert_eq!(cpu.flags.zf, hit);
    }
}

#[test]
fn lea_widths_sib_and_segment_override_match_the_interpreter() {
    // lea eax, [rbx+rcx*4-0x80]
    let state = assert_both_engines(&[0x8D, 0x44, 0x8B, 0x80, 0xF4], |cpu| {
        cpu.set(Register::Rax, u64::MAX);
        cpu.set(Register::Rbx, 0x1000);
        cpu.set(Register::Rcx, 3);
    });
    assert_eq!(state.get(Register::Rax), 0xF8C);

    // lea ax, [rbx+rcx*8+0x1234]; the upper 48 bits are preserved.
    let state = assert_both_engines(&[0x66, 0x8D, 0x84, 0xCB, 0x34, 0x12, 0, 0, 0xF4], |cpu| {
        cpu.set(Register::Rax, 0x1122_3333_5555_AAAA);
        cpu.set(Register::Rbx, 0x1000);
        cpu.set(Register::Rcx, 2);
    });
    assert_eq!(state.get(Register::Rax), 0x1122_3333_5555_2244);

    // lea rax, [r13+r12*4+0x10]: REX.X and REX.B extend the SIB indexes.
    let state = assert_both_engines(&[0x4B, 0x8D, 0x44, 0xA5, 0x10, 0xF4], |cpu| {
        cpu.set(Register::R12, 0x10);
        cpu.set(Register::R13, 0x2000);
    });
    assert_eq!(state.get(Register::Rax), 0x2050);

    // lea rax, fs:[rbx-0x10]: LEA computes an effective address and so
    // ignores the segment base that a memory access would add.
    let state = assert_both_engines(&[0x64, 0x48, 0x8D, 0x43, 0xF0, 0xF4], |cpu| {
        cpu.set(Register::Rbx, 0x3000);
        cpu.fs_base = 0x4000;
    });
    assert_eq!(state.get(Register::Rax), 0x2FF0);
}

#[test]
fn rip_relative_lea_uses_the_end_of_the_instruction_for_either_displacement() {
    // lea rax, [rip+0x10]: end ENTRY+7, positive displacement.
    let state = assert_both_engines(&[0x48, 0x8D, 0x05, 0x10, 0, 0, 0, 0xF4], |_| {});
    assert_eq!(state.get(Register::Rax), ENTRY + 7 + 0x10);

    // lea rax, [rip-0x10]: the sign-extended disp32 wraps below ENTRY.
    let state = assert_both_engines(&[0x48, 0x8D, 0x05, 0xF0, 0xFF, 0xFF, 0xFF, 0xF4], |_| {});
    assert_eq!(state.get(Register::Rax), ENTRY + 7 - 0x10);

    // lea eax, [rip-8]: the 32-bit result zero-extends the wrapped address.
    let state = assert_both_engines(&[0x8D, 0x05, 0xF8, 0xFF, 0xFF, 0xFF, 0xF4], |_| {});
    assert_eq!(state.get(Register::Rax), ENTRY + 6 - 8);

    // lea ax, [rip-0x200]: a 16-bit write keeps the upper 48 bits.
    let state = assert_both_engines(&[0x66, 0x8D, 0x05, 0x00, 0xFE, 0xFF, 0xFF, 0xF4], |cpu| {
        cpu.set(Register::Rax, 0x1122_3333_5555_AAAA)
    });
    assert_eq!(
        state.get(Register::Rax),
        0x1122_3333_5555_0000 | (ENTRY + 7 - 0x200)
    );
}

// FS/GS segment override regression tests from #280 (#72), restored after a
// merge-conflict resolution dropped them.
/// A segment-relative store and load through the FS base.
///
/// The encodings are `mov [fs:0x8], rbx` (64 48 89 1C 25 08 00 00 00)
/// and `mov rdx, [fs:0x8]` (64 48 8B 14 25 08 00 00 00), as produced by
/// LLVM 23.1.6 `llvm-mc -show-encoding`. The SIB byte 0x25 selects "no
/// index" and "no base", so the address is the FS base plus the
/// displacement 8.
///
/// Per Intel SDM Volume 3A section 3.4.4 the linear address is
/// `(FS or GS).base + index + displacement`, so the store must land at
/// `FS_BASE + 8`.
#[test]
fn fs_segment_override_adds_the_fs_base_to_the_address() {
    let code = [
        0x64, 0x48, 0x89, 0x1C, 0x25, 0x08, 0x00, 0x00, 0x00, // mov [fs:0x8], rbx
        0x64, 0x48, 0x8B, 0x14, 0x25, 0x08, 0x00, 0x00, 0x00, // mov rdx, [fs:0x8]
        0xF4, // hlt
    ];
    let (mut engine, mut cpu, mut memory) = fixture(&code);
    const FS_BASE: u64 = 0x7000;
    const GS_BASE: u64 = 0x8000;
    const STORED_VALUE: u64 = 0x1122_3344_5566_7788;
    cpu.fs_base = FS_BASE;
    cpu.gs_base = GS_BASE;
    cpu.set(Register::Rbx, STORED_VALUE);
    memory
        .map_region(FS_BASE, 0x100, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory
        .map_region(GS_BASE, 0x100, MemoryPermissions::READ_WRITE)
        .unwrap();

    let result = engine.run(&mut cpu, &mut memory, 16);
    assert_eq!(result.exit_reason, ExitReason::Halt);
    // The store landed at the FS base plus the displacement, not at the
    // bare displacement and not at the GS base. The bare displacement
    // address 8 is not mapped at all, so reaching it would have faulted.
    assert_eq!(memory.read_u64(FS_BASE + 8).unwrap(), STORED_VALUE);
    assert_eq!(memory.read_u64(GS_BASE + 8).unwrap(), 0);
    // The load read back the same location.
    assert_eq!(result.final_state.get(Register::Rdx), STORED_VALUE);
}

/// A RIP-relative segment-relative store adds the segment base too.
///
/// The encoding is `mov [fs:(%rip)], rbx` (64 48 89 1D 00 00 00 00), as
/// produced by LLVM 23.1.6 `llvm-mc -show-encoding`. The displacement is
/// zero, so the address is the address of the next instruction plus the
/// FS base.
///
/// The segment base is added to the effective address for every addressing
/// form, so this must land at `FS_BASE + ENTRY + 8` and not at the bare
/// RIP-relative address.
#[test]
fn rip_relative_segment_override_adds_the_segment_base() {
    let code = [
        0x64, 0x48, 0x89, 0x1D, 0x00, 0x00, 0x00, 0x00, // mov [fs:(%rip)], rbx
        0xF4, // hlt
    ];
    let (mut engine, mut cpu, mut memory) = fixture(&code);
    const FS_BASE: u64 = 0x7000;
    const STORED_VALUE: u64 = 0x1122_3344_5566_7788;
    cpu.fs_base = FS_BASE;
    cpu.set(Register::Rbx, STORED_VALUE);
    // The segment-adjusted address is FS_BASE + ENTRY + 8, so the region
    // has to reach that far.
    memory
        .map_region(FS_BASE, 0x2000, MemoryPermissions::READ_WRITE)
        .unwrap();

    let result = engine.run(&mut cpu, &mut memory, 16);
    assert_eq!(result.exit_reason, ExitReason::Halt);
    // The instruction is 8 bytes long, so the next instruction is at
    // ENTRY + 8 and the displacement of zero makes that the offset.
    assert_eq!(memory.read_u64(FS_BASE + ENTRY + 8).unwrap(), STORED_VALUE);
}

/// The two execution paths must agree on segment-relative addressing.
///
/// The native DBT translator and the software interpreter are separate
/// implementations of the same guest semantics, so a program that uses a
/// segment override must produce the same result and the same memory
/// writes under both.
///
/// The encodings are `mov [fs:0x8], rbx` (64 48 89 1C 25 08 00 00 00),
/// `mov [gs:0x10], rbx` (65 48 89 1C 25 10 00 00 00),
/// `mov rdx, [fs:0x8]` (64 48 8B 14 25 08 00 00 00) and
/// `mov rsi, [gs:0x10]` (65 48 8B 34 25 10 00 00 00), as produced by
/// LLVM 23.1.6 `llvm-mc -show-encoding`.
#[test]
fn interpreter_and_native_dbt_agree_on_segment_relative_addressing() {
    const CODE: [u8; 37] = [
        0x64, 0x48, 0x89, 0x1C, 0x25, 0x08, 0x00, 0x00, 0x00, // mov [fs:0x8], rbx
        0x65, 0x48, 0x89, 0x1C, 0x25, 0x10, 0x00, 0x00, 0x00, // mov [gs:0x10], rbx
        0x64, 0x48, 0x8B, 0x14, 0x25, 0x08, 0x00, 0x00, 0x00, // mov rdx, [fs:0x8]
        0x65, 0x48, 0x8B, 0x34, 0x25, 0x10, 0x00, 0x00, 0x00, // mov rsi, [gs:0x10]
        0xF4, // hlt
    ];
    const FS_BASE: u64 = 0x7000;
    const GS_BASE: u64 = 0x8000;
    const STORED_VALUE: u64 = 0x1122_3344_5566_7788;

    // The native DBT path.
    let (mut engine, mut cpu, mut memory) = fixture(&CODE);
    cpu.fs_base = FS_BASE;
    cpu.gs_base = GS_BASE;
    cpu.set(Register::Rbx, STORED_VALUE);
    memory
        .map_region(FS_BASE, 0x100, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory
        .map_region(GS_BASE, 0x100, MemoryPermissions::READ_WRITE)
        .unwrap();
    let native = engine.run(&mut cpu, &mut memory, 16);
    assert_eq!(native.exit_reason, ExitReason::Halt);
    let native_memory = memory;

    // The software interpreter path over the same program.
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(ENTRY, CODE.len(), MemoryPermissions::READ_EXECUTE, &CODE)
        .unwrap();
    memory
        .map_region(FS_BASE, 0x100, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory
        .map_region(GS_BASE, 0x100, MemoryPermissions::READ_WRITE)
        .unwrap();
    let mut cpu = CpuState::new(ENTRY, 0);
    cpu.fs_base = FS_BASE;
    cpu.gs_base = GS_BASE;
    cpu.set(Register::Rbx, STORED_VALUE);
    let mut interp = crate::cpu::Interpreter::new(cpu, &mut memory, 16);
    let interpreted = interp.run();

    assert_eq!(interpreted.exit_reason, native.exit_reason);
    assert_eq!(interpreted.final_state, native.final_state);
    assert_eq!(
        memory.read_u64(FS_BASE + 8).unwrap(),
        native.final_state.get(Register::Rbx)
    );
    assert_eq!(
        memory.read_u64(GS_BASE + 0x10).unwrap(),
        native.final_state.get(Register::Rbx)
    );
    // The bytes each path left in guest memory must be identical, not only the
    // two words checked above.
    for base in [FS_BASE, GS_BASE] {
        assert_eq!(
            region_bytes(&native_memory, base, 0x100),
            region_bytes(&memory, base, 0x100),
            "segment region at {base:#x}"
        );
    }
}

fn region_bytes(memory: &GuestMemory, base: u64, len: usize) -> Vec<u8> {
    let mut bytes = vec![0; len];
    memory.read_bytes(base, &mut bytes).unwrap();
    bytes
}

/// FS and GS RIP-relative loads and stores with positive and negative
/// displacements. The effective address is the segment base plus the address of
/// the next instruction plus the signed disp32 (AMD64 APM vol. 1, RIP-relative
/// addressing; FS/GS overrides still apply in 64-bit mode). Each expected address
/// below is worked out by hand from that rule.
const RIP_CODE: [u8; 33] = [
    // 0x1000: mov fs:[rip - 0x100], rbx   -> FS + 0x1008 - 0x100 = FS + 0x0F08
    0x64, 0x48, 0x89, 0x1D, 0x00, 0xFF, 0xFF, 0xFF,
    // 0x1008: mov gs:[rip + 0x40], rbx    -> GS + 0x1010 + 0x40 = GS + 0x1050
    0x65, 0x48, 0x89, 0x1D, 0x40, 0x00, 0x00, 0x00,
    // 0x1010: mov rdx, fs:[rip - 0x28]    -> FS + 0x1018 - 0x28 = FS + 0x0FF0
    0x64, 0x48, 0x8B, 0x15, 0xD8, 0xFF, 0xFF, 0xFF,
    // 0x1018: mov rsi, gs:[rip + 0x20]    -> GS + 0x1020 + 0x20 = GS + 0x1040
    0x65, 0x48, 0x8B, 0x35, 0x20, 0x00, 0x00, 0x00, // 0x1020: hlt
    0xF4,
];
const RIP_FS: u64 = 0x10_0000;
const RIP_GS: u64 = 0x20_0000;
const RIP_STORED: u64 = 0x0102_0304_0506_0708;
const RIP_FS_SEED: u64 = 0xA1A2_A3A4_A5A6_A7A8;
const RIP_GS_SEED: u64 = 0xB1B2_B3B4_B5B6_B7B8;

fn rip_setup(cpu: &mut CpuState, memory: &mut GuestMemory) {
    cpu.fs_base = RIP_FS;
    cpu.gs_base = RIP_GS;
    cpu.set(Register::Rbx, RIP_STORED);
    for base in [RIP_FS, RIP_GS] {
        memory
            .map_region(base, 0x2000, MemoryPermissions::READ_WRITE)
            .unwrap();
    }
    memory.write_u64(RIP_FS + 0x0FF0, RIP_FS_SEED).unwrap();
    memory.write_u64(RIP_GS + 0x1040, RIP_GS_SEED).unwrap();
}

fn check_rip_results(state: &CpuState, memory: &GuestMemory, path: &str) {
    assert_eq!(
        memory.read_u64(RIP_FS + 0x0F08).unwrap(),
        RIP_STORED,
        "{path}: FS store, negative disp"
    );
    assert_eq!(
        memory.read_u64(RIP_GS + 0x1050).unwrap(),
        RIP_STORED,
        "{path}: GS store, positive disp"
    );
    assert_eq!(
        state.get(Register::Rdx),
        RIP_FS_SEED,
        "{path}: FS load, negative disp"
    );
    assert_eq!(
        state.get(Register::Rsi),
        RIP_GS_SEED,
        "{path}: GS load, positive disp"
    );
}

#[test]
fn fs_and_gs_rip_relative_loads_and_stores_use_the_segment_base() {
    let (mut engine, mut cpu, mut memory) = fixture(&RIP_CODE);
    rip_setup(&mut cpu, &mut memory);
    let native = engine.run(&mut cpu, &mut memory, 16);
    assert_eq!(native.exit_reason, ExitReason::Halt);
    check_rip_results(&native.final_state, &memory, "native DBT");
}

#[test]
fn interpreter_and_native_dbt_agree_on_rip_relative_segment_accesses() {
    let (mut engine, mut cpu, mut native_memory) = fixture(&RIP_CODE);
    rip_setup(&mut cpu, &mut native_memory);
    let native = engine.run(&mut cpu, &mut native_memory, 16);

    let (_, mut cpu, mut memory) = fixture(&RIP_CODE);
    rip_setup(&mut cpu, &mut memory);
    let interpreted = crate::cpu::Interpreter::new(cpu, &mut memory, 16).run();

    assert_eq!(interpreted.exit_reason, native.exit_reason);
    assert_eq!(interpreted.final_state, native.final_state);
    check_rip_results(&interpreted.final_state, &memory, "interpreter");
    for base in [RIP_FS, RIP_GS] {
        assert_eq!(
            region_bytes(&native_memory, base, 0x2000),
            region_bytes(&memory, base, 0x2000),
            "segment region at {base:#x}"
        );
    }
}

#[test]
fn rip_relative_segment_faults_report_the_segment_adjusted_address() {
    // One instruction per case, with nothing mapped at either segment base.
    let cases: [(&[u8], u64); 4] = [
        // mov fs:[rip - 0x10], rbx   -> FS + 0x1008 - 0x10
        (
            &[0x64, 0x48, 0x89, 0x1D, 0xF0, 0xFF, 0xFF, 0xFF, 0xF4],
            RIP_FS + 0x0FF8,
        ),
        // mov gs:[rip + 0x30], rbx   -> GS + 0x1008 + 0x30
        (
            &[0x65, 0x48, 0x89, 0x1D, 0x30, 0x00, 0x00, 0x00, 0xF4],
            RIP_GS + 0x1038,
        ),
        // mov rdx, fs:[rip - 0x800]  -> FS + 0x1008 - 0x800
        (
            &[0x64, 0x48, 0x8B, 0x15, 0x00, 0xF8, 0xFF, 0xFF, 0xF4],
            RIP_FS + 0x0808,
        ),
        // mov rsi, gs:[rip + 0x8]    -> GS + 0x1008 + 0x8
        (
            &[0x65, 0x48, 0x8B, 0x35, 0x08, 0x00, 0x00, 0x00, 0xF4],
            RIP_GS + 0x1010,
        ),
    ];
    for (code, fault) in cases {
        let expected = ExitReason::MemoryFault(MemoryError::UnmappedAddress(fault));
        let (mut engine, mut cpu, mut memory) = fixture(code);
        cpu.fs_base = RIP_FS;
        cpu.gs_base = RIP_GS;
        let native = engine.run(&mut cpu, &mut memory, 16);
        assert_eq!(
            native.exit_reason, expected,
            "native DBT, fault at {fault:#x}"
        );

        let (_, mut cpu, mut memory) = fixture(code);
        cpu.fs_base = RIP_FS;
        cpu.gs_base = RIP_GS;
        let interpreted = crate::cpu::Interpreter::new(cpu, &mut memory, 16).run();
        assert_eq!(
            interpreted.exit_reason, expected,
            "interpreter, fault at {fault:#x}"
        );
    }
}

/// Both execution paths must agree when an instruction carries an FS and
/// a GS override together.
///
/// The Intel SDM states that "the effect of redundant prefixes (more than
/// one prefix from a group) is undefined", and FS and GS are in the same
/// prefix group. The architecture therefore does not define which base
/// applies, so this test pins the local rule instead: both paths prefer
/// GS, and they must agree with each other.
///
/// The encoding is `mov [fs:0x8], rbx` preceded by a GS override
/// (65 64 48 89 1C 25 08 00 00 00).
#[test]
fn redundant_fs_and_gs_overrides_are_handled_the_same_by_both_paths() {
    const CODE: [u8; 11] = [
        0x65, 0x64, 0x48, 0x89, 0x1C, 0x25, 0x08, 0x00, 0x00, 0x00, // mov [fs:0x8], rbx
        0xF4, // hlt
    ];
    const FS_BASE: u64 = 0x7000;
    const GS_BASE: u64 = 0x8000;
    const STORED_VALUE: u64 = 0x1122_3344_5566_7788;

    let (mut engine, mut cpu, mut memory) = fixture(&CODE);
    cpu.fs_base = FS_BASE;
    cpu.gs_base = GS_BASE;
    cpu.set(Register::Rbx, STORED_VALUE);
    memory
        .map_region(FS_BASE, 0x100, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory
        .map_region(GS_BASE, 0x100, MemoryPermissions::READ_WRITE)
        .unwrap();
    let native = engine.run(&mut cpu, &mut memory, 16);
    assert_eq!(native.exit_reason, ExitReason::Halt);

    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(ENTRY, CODE.len(), MemoryPermissions::READ_EXECUTE, &CODE)
        .unwrap();
    memory
        .map_region(FS_BASE, 0x100, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory
        .map_region(GS_BASE, 0x100, MemoryPermissions::READ_WRITE)
        .unwrap();
    let mut cpu = CpuState::new(ENTRY, 0);
    cpu.fs_base = FS_BASE;
    cpu.gs_base = GS_BASE;
    cpu.set(Register::Rbx, STORED_VALUE);
    let mut interp = crate::cpu::Interpreter::new(cpu, &mut memory, 16);
    let interpreted = interp.run();

    assert_eq!(interpreted.exit_reason, native.exit_reason);
    assert_eq!(interpreted.final_state, native.final_state);
    // The local rule prefers GS, so the store landed at the GS base.
    assert_eq!(memory.read_u64(GS_BASE + 8).unwrap(), STORED_VALUE);
    assert_eq!(memory.read_u64(FS_BASE + 8).unwrap(), 0);
}

/// The GS segment override adds the GS base, and distinct FS and GS bases
/// must not be confused with each other.
///
/// The encodings are `mov [gs:0x8], rbx` (65 48 89 1C 25 08 00 00 00)
/// and `mov rdx, [gs:0x8]` (65 48 8B 14 25 08 00 00 00), as produced by
/// LLVM 23.1.6 `llvm-mc -show-encoding`.
#[test]
fn gs_segment_override_adds_the_gs_base_to_the_address() {
    let code = [
        0x65, 0x48, 0x89, 0x1C, 0x25, 0x08, 0x00, 0x00, 0x00, // mov [gs:0x8], rbx
        0x65, 0x48, 0x8B, 0x14, 0x25, 0x08, 0x00, 0x00, 0x00, // mov rdx, [gs:0x8]
        0xF4, // hlt
    ];
    let (mut engine, mut cpu, mut memory) = fixture(&code);
    const FS_BASE: u64 = 0x7000;
    const GS_BASE: u64 = 0x8000;
    const STORED_VALUE: u64 = 0x1122_3344_5566_7788;
    cpu.fs_base = FS_BASE;
    cpu.gs_base = GS_BASE;
    cpu.set(Register::Rbx, STORED_VALUE);
    memory
        .map_region(FS_BASE, 0x100, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory
        .map_region(GS_BASE, 0x100, MemoryPermissions::READ_WRITE)
        .unwrap();

    let result = engine.run(&mut cpu, &mut memory, 16);
    assert_eq!(result.exit_reason, ExitReason::Halt);
    assert_eq!(memory.read_u64(GS_BASE + 8).unwrap(), STORED_VALUE);
    // The FS base must be untouched.
    assert_eq!(memory.read_u64(FS_BASE + 8).unwrap(), 0);
    assert_eq!(result.final_state.get(Register::Rdx), STORED_VALUE);
}

/// A segment-relative access to an unmapped address must fault, and the
/// fault must report the segment-adjusted address.
///
/// The encoding is `mov [fs:0x8], rbx` (64 48 89 1C 25 08 00 00 00).
/// The FS base points outside every mapped region, so the store faults at
/// `FS_BASE + 8`.
#[test]
fn segment_relative_access_to_an_unmapped_address_faults() {
    let code = [
        0x64, 0x48, 0x89, 0x1C, 0x25, 0x08, 0x00, 0x00, 0x00, // mov [fs:0x8], rbx
        0xF4, // hlt
    ];
    let (mut engine, mut cpu, mut memory) = fixture(&code);
    const FS_BASE: u64 = 0x7000;
    cpu.fs_base = FS_BASE;
    cpu.set(Register::Rbx, 0x1122_3344_5566_7788);
    // No region is mapped at FS_BASE, so the segment-adjusted address
    // FS_BASE + 8 is unmapped.

    let result = engine.run(&mut cpu, &mut memory, 16);
    assert_eq!(
        result.exit_reason,
        ExitReason::MemoryFault(MemoryError::UnmappedAddress(FS_BASE + 8))
    );
}

/// Intel SDM Volume 1, section 3.4.3.1: for `SUB` and `CMP`, `CF` is the
/// borrow out of the most significant bit. `JB` is `CF = 1`, `JAE` is
/// `CF = 0`, `JBE` is `CF = 1 or ZF = 1` and `JA` is `CF = 0 and ZF = 0`.
///
/// ARM64 reports the inverse: `SUBS` sets `C` when the subtraction does
/// *not* borrow, and its `HI`/`LS` conditions are defined on that same
/// inverted carry. These four x86 conditions therefore cannot be taken
/// from an ARM64 condition code without translating the borrow first,
/// which makes them the ones to pin at the boundaries.
/// One unsigned condition: the low nibble pair as encoded in the `0x70`
/// block, and the rule that decides it from CF and ZF.
type UnsignedCondition = (u8, fn(bool, bool) -> bool);

const UNSIGNED_CONDITIONS: [UnsignedCondition; 4] = [
    (0x72, |cf, _zf| cf),        // JB, JC, JNAE
    (0x73, |cf, _zf| !cf),       // JAE, JNB, JNC
    (0x76, |cf, zf| cf || zf),   // JBE, JNA
    (0x77, |cf, zf| !cf && !zf), // JA, JNBE
];

/// Build `<op> eax, ebx` (or `rax, rbx`) followed by the short or near form
/// of `condition`. The not-taken path writes 1 to `ECX` and halts, the
/// taken path writes 2. A near branch targets offset 140, which a `disp8`
/// cannot reach, so the two encodings are exercised separately.
fn unsigned_branch_program(op: [u8; 2], condition: u8, wide: bool, near: bool) -> Vec<u8> {
    let mut code = Vec::new();
    if wide {
        code.push(0x48); // REX.W
    }
    code.extend_from_slice(&op); // cmp/sub eax, ebx
    let jcc = code.len();
    if near {
        // The near form is `0F 8x`, where x is the low nibble of the
        // short form's opcode.
        code.extend_from_slice(&[0x0F, 0x80 | (condition & 0x0F), 0, 0, 0, 0]);
    } else {
        code.extend_from_slice(&[condition, 0]);
    }
    code.extend_from_slice(&[0xB9, 1, 0, 0, 0]); // mov ecx, 1
    code.push(0xF4); // hlt
    let target = if near { 140 } else { code.len() };
    while code.len() < target {
        code.push(0x90); // nop
    }
    code.extend_from_slice(&[0xB9, 2, 0, 0, 0]); // mov ecx, 2
    code.push(0xF4); // hlt
    let next = jcc + if near { 6 } else { 2 };
    let displacement = target as i64 - next as i64;
    if near {
        code[jcc + 2..jcc + 6].copy_from_slice(&(displacement as i32).to_le_bytes());
    } else {
        code[jcc + 1] = displacement as i8 as u8;
    }
    code
}

/// Run one branch program and return `(ecx, cf, zf)`.
fn run_unsigned_branch(code: &[u8], left: u64, right: u64) -> (u64, bool, bool) {
    let (mut engine, mut cpu, mut memory) = fixture(code);
    cpu.set(Register::Rax, left);
    cpu.set(Register::Rbx, right);
    let result = engine.run(&mut cpu, &mut memory, 32);
    assert_eq!(result.exit_reason, ExitReason::Halt);
    // Either the two-instruction taken path or the two-instruction
    // not-taken path runs after the compare and the branch.
    assert_eq!(result.instructions_executed, 4);
    // The compare, the branch and the halting move all run as translated
    // ARM64, not through the shared interpreter.
    assert_eq!(engine.metrics.interpreter_fallbacks, 0);
    (cpu.get(Register::Rcx), cpu.flags.cf, cpu.flags.zf)
}

/// The four unsigned conditions, at both ends of the 32-bit and 64-bit
/// ranges, in the short and the near encoding. Expected flags and
/// outcomes come from the SDM rules above, not from the lowering.
#[test]
fn unsigned_branch_conditions_follow_the_borrow_at_every_boundary() {
    const CMP: [u8; 2] = [0x39, 0xD8];
    let cases: &[(bool, u64, u64)] = &[
        // 32-bit: zero, one, equal operands, both ends of the range, and
        // the pair where the sign bit flips but the unsigned order holds.
        (false, 0, 0),
        (false, 0, 1),
        (false, 1, 0),
        (false, 0xFFFF_FFFF, 0xFFFF_FFFF),
        (false, 0xFFFF_FFFF, 0),
        (false, 0, 0xFFFF_FFFF),
        (false, 0x7FFF_FFFF, 0x8000_0000),
        (false, 0x8000_0000, 0x7FFF_FFFF),
        // The same boundaries at 64 bits, plus a subtraction that clears
        // the sign bit without borrowing.
        (true, 0, 0),
        (true, 0, 1),
        (true, 1, 0),
        (true, u64::MAX, u64::MAX),
        (true, u64::MAX, 0),
        (true, 0, u64::MAX),
        (true, 0x7FFF_FFFF_FFFF_FFFF, 0x8000_0000_0000_0000),
        (true, 0x8000_0000_0000_0000, 0x7FFF_FFFF_FFFF_FFFF),
        (true, 0x8000_0000_0000_0000, 1),
    ];

    for &(wide, left, right) in cases {
        let mask = if wide { u64::MAX } else { u64::from(u32::MAX) };
        let (left, right) = (left & mask, right & mask);
        // SDM: CF is the borrow out of the most significant bit, ZF is a
        // zero result. Both follow from the operands alone.
        let (cf, zf) = (left < right, left == right);
        for &(condition, holds) in &UNSIGNED_CONDITIONS {
            let taken = holds(cf, zf);
            for &near in &[false, true] {
                let code = unsigned_branch_program(CMP, condition, wide, near);
                let (ecx, got_cf, got_zf) = run_unsigned_branch(&code, left, right);
                let case = format!(
                    "{condition:#04x} {:#x} {:#x} {}",
                    left,
                    right,
                    if near { "near" } else { "short" }
                );
                assert_eq!(got_cf, cf, "{case}: CF");
                assert_eq!(got_zf, zf, "{case}: ZF");
                assert_eq!(ecx, if taken { 2 } else { 1 }, "{case}: branch outcome");
            }
        }
    }
}

/// `SUB` is the other producer of the carry these conditions read, and the
/// one where the ARM64 carry is inverted: `0 - 1` borrows, while
/// `0x8000_0000_0000_0000 - 1` does not borrow even though it clears the
/// sign bit.
#[test]
fn subtract_borrow_into_and_out_of_the_high_bit_feeds_the_unsigned_branches() {
    const SUB: [u8; 2] = [0x29, 0xD8];
    let cases: &[(bool, u64, u64)] = &[
        (false, 0, 1),
        (false, 0x8000_0000, 1),
        (true, 0, 1),
        (true, 0x8000_0000_0000_0000, 1),
    ];

    for &(wide, left, right) in cases {
        let mask = if wide { u64::MAX } else { u64::from(u32::MAX) };
        let (left, right) = (left & mask, right & mask);
        let (cf, zf) = (left < right, left == right);
        for &(condition, holds) in &UNSIGNED_CONDITIONS {
            let taken = holds(cf, zf);
            for &near in &[false, true] {
                let code = unsigned_branch_program(SUB, condition, wide, near);
                let (ecx, got_cf, got_zf) = run_unsigned_branch(&code, left, right);
                let case = format!(
                    "{condition:#04x} {:#x} {:#x} {}",
                    left,
                    right,
                    if near { "near" } else { "short" }
                );
                assert_eq!(got_cf, cf, "{case}: CF");
                assert_eq!(got_zf, zf, "{case}: ZF");
                assert_eq!(ecx, if taken { 2 } else { 1 }, "{case}: branch outcome");
            }
        }
    }
}

/// The carry these conditions read is produced in one translated block and
/// consumed in the next. A lowering that left it in the host's condition
/// flags would pass the single-block cases above and fail here.
#[test]
fn unsigned_branch_reads_flags_stored_by_a_previous_block() {
    const CMP: [u8; 2] = [0x39, 0xD8];
    let cases: &[(bool, u64, u64)] = &[
        (false, 0, 0),                    // CF = 0, ZF = 1
        (false, 0, 1),                    // CF = 1, ZF = 0
        (false, 0xFFFF_FFFF, 0),          // CF = 0, ZF = 0
        (true, 0x8000_0000_0000_0000, 1), // CF = 0 although the sign bit clears
    ];

    for &(wide, left, right) in cases {
        let (cf, zf) = (left < right, left == right);
        for &(condition, holds) in &UNSIGNED_CONDITIONS {
            let taken = holds(cf, zf);
            let code = unsigned_branch_program(CMP, condition, wide, false);
            let (mut engine, mut cpu, mut memory) = fixture(&code);
            cpu.set(Register::Rax, left);
            cpu.set(Register::Rbx, right);

            // One instruction per run: the compare is translated as a
            // one-instruction block, so the branch is compiled separately
            // and can only read the flags the first block stored.
            let first = engine.run(&mut cpu, &mut memory, 1);
            assert_eq!(first.exit_reason, ExitReason::StepLimitExceeded);
            assert_eq!(cpu.rip, ENTRY + if wide { 3 } else { 2 });
            assert_eq!((cpu.flags.cf, cpu.flags.zf), (cf, zf));

            let second = engine.run(&mut cpu, &mut memory, 8);
            assert_eq!(second.exit_reason, ExitReason::Halt);
            assert_eq!(second.instructions_executed, 3);
            assert_eq!(cpu.get(Register::Rcx), if taken { 2 } else { 1 });
            assert_eq!(engine.metrics.interpreter_fallbacks, 0);
        }
    }
}

// Direct block linking. Every program below is written for these tests;
// each runs on the interpreter and on fresh engines with and without links.

const LINK_DATA: u64 = 0x8000;
const LINK_DATA_LEN: usize = 0x40;
const LINK_STACK_TOP: u64 = 0x3_0000;

/// `code` at ENTRY, a small data region and a stack, all outside the code.
fn link_memory(code: &[u8], permissions: MemoryPermissions) -> GuestMemory {
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(ENTRY, code.len(), permissions, code)
        .unwrap();
    let data: Vec<u8> = (0..LINK_DATA_LEN as u8).collect();
    memory
        .map_region_with_data(
            LINK_DATA,
            LINK_DATA_LEN,
            MemoryPermissions::READ_WRITE,
            &data,
        )
        .unwrap();
    memory
        .map_region(
            LINK_STACK_TOP - 0x1000,
            0x1000,
            MemoryPermissions::READ_WRITE,
        )
        .unwrap();
    memory
}

/// One engine's run: its result, the data and stack bytes, and the link
/// counters (all zero for the interpreter).
#[derive(Debug, PartialEq)]
struct Outcome {
    exit_reason: ExitReason,
    instructions_executed: usize,
    final_state: CpuState,
    data: Vec<u8>,
    stack: Vec<u8>,
}

fn outcome(result: ExecutionResult, memory: &GuestMemory) -> Outcome {
    Outcome {
        exit_reason: result.exit_reason,
        instructions_executed: result.instructions_executed,
        final_state: result.final_state,
        data: region_bytes(memory, LINK_DATA, LINK_DATA_LEN),
        stack: region_bytes(memory, LINK_STACK_TOP - 0x1000, 0x1000),
    }
}

fn link_cpu() -> CpuState {
    CpuState::new(ENTRY, LINK_STACK_TOP)
}

fn interpreted(code: &[u8], permissions: MemoryPermissions, budget: usize) -> Outcome {
    let mut memory = link_memory(code, permissions);
    let result = crate::cpu::Interpreter::new(link_cpu(), &mut memory, budget).run();
    outcome(result, &memory)
}

fn interpreted_with_cpu(
    cpu: CpuState,
    code: &[u8],
    permissions: MemoryPermissions,
    budget: usize,
) -> Outcome {
    let mut memory = link_memory(code, permissions);
    let result = crate::cpu::Interpreter::new(cpu, &mut memory, budget).run();
    outcome(result, &memory)
}

fn translated(
    code: &[u8],
    permissions: MemoryPermissions,
    budget: usize,
    linking: bool,
) -> (Outcome, DbtEngine) {
    translated_with_cpu(link_cpu(), code, permissions, budget, linking)
}

fn translated_with_cpu(
    cpu: CpuState,
    code: &[u8],
    permissions: MemoryPermissions,
    budget: usize,
    linking: bool,
) -> (Outcome, DbtEngine) {
    let mut memory = link_memory(code, permissions);
    let mut engine = DbtEngine::new(256 * 1024).unwrap();
    engine.set_block_linking(linking);
    let mut cpu = cpu;
    let result = engine.run(&mut cpu, &mut memory, budget);
    (outcome(result, &memory), engine)
}

/// Run `code` three ways, check that they agree, and return the linked
/// engine.
fn agree_three_ways(code: &[u8], permissions: MemoryPermissions, budget: usize) -> DbtEngine {
    let expected = interpreted(code, permissions, budget);
    let (unlinked, unlinked_engine) = translated(code, permissions, budget, false);
    let (linked, linked_engine) = translated(code, permissions, budget, true);
    assert_eq!(unlinked, expected, "unlinked DBT, budget {budget}");
    assert_eq!(linked, expected, "linked DBT, budget {budget}");
    assert_eq!(unlinked_engine.link_metrics.links_followed, 0);
    assert_eq!(unlinked_engine.link_metrics.links_installed, 0);
    linked_engine
}

/// `rel8` from the end of an instruction at `next` to `target`.
fn rel8(next: u64, target: u64) -> u8 {
    let offset = target.wrapping_sub(next) as i64;
    assert!((-128..=127).contains(&offset));
    offset as i8 as u8
}

/// mov ecx, count; xor eax, eax; L: add rax, 3; sub rcx, 1; jnz L; hlt.
/// 2 + 3 * count + 1 instructions.
fn counted_loop(count: u32) -> Vec<u8> {
    let mut code = vec![0xB9];
    code.extend_from_slice(&count.to_le_bytes());
    code.extend_from_slice(&[0x31, 0xC0]);
    let head = ENTRY + code.len() as u64;
    code.extend_from_slice(&[0x48, 0x83, 0xC0, 0x03, 0x48, 0x83, 0xE9, 0x01, 0x75]);
    let next = ENTRY + code.len() as u64 + 1;
    code.push(rel8(next, head));
    code.push(0xF4);
    code
}

#[test]
fn wave89_native_branch_publication_obeys_exact_budget_and_rewrite() {
    let code = [0xEB, 0xFE]; // jmp to self
    let rwx = MemoryPermissions::READ_WRITE_EXECUTE;
    let mut engine = DbtEngine::new_with_native_branch_publication(256 * 1024).unwrap();
    let mut memory = link_memory(&code, rwx);
    for budget in [256, 17, 16, 1, 513] {
        let actual = engine.run(&mut link_cpu(), &mut memory, budget);
        assert_eq!(outcome(actual, &memory), interpreted(&code, rwx, budget));
    }
    assert!(engine.native_branch_publications() > 0);
    assert!(engine.link_metrics.links_followed > 0);
    memory.write_bytes(ENTRY, &[0xF4]).unwrap();
    let actual = engine.run(&mut link_cpu(), &mut memory, 256);
    assert_eq!(
        outcome(actual, &memory),
        interpreted(&[0xF4, 0xFE], rwx, 256)
    );
    assert!(engine.link_metrics.targets_retired > 0);
}

// XOR EAX,1; JNZ taken; ADD EBX,2; JMP entry;
// taken: ADD EBX,3; JMP entry. Both successors execute repeatedly.
const WAVE89B_CONDITIONAL: [u8; 15] = [
    0x83, 0xF0, 1, 0x75, 5, 0x83, 0xC3, 2, 0xEB, 0xF6, 0x83, 0xC3, 3, 0xEB, 0xF1,
];

fn wave89b_published_words(engine: &DbtEngine) -> [u32; 2] {
    let cached = engine.block_cache.get(&ENTRY).unwrap();
    assert!(!cached.links.is_null());
    // SAFETY: engine owns this live link record; no guest is executing.
    let records = unsafe { &*cached.links };
    std::array::from_fn(|index| {
        let word = records.branch_words[index].unwrap();
        assert!(records.slots[index].branch_site.is_some());
        assert_ne!(records.slots[index].target, 0);
        assert!(word < cached.native_bytes / 4);
        // SAFETY: reserved instruction is within the live emitted block.
        let instruction = unsafe { cached.code.add(word * 4).cast::<u32>().read_unaligned() };
        assert_eq!(instruction & 0xFC00_0000, 0x1400_0000);
        instruction
    })
}

// Manual timing only: run in release mode on an otherwise idle ARM64 host.
// Each sample verifies the full guest outcome outside the timed interval.
#[test]
#[ignore = "manual correctness-gated native branch publication benchmark"]
#[allow(clippy::needless_range_loop)] // one sample index feeds both mode arrays
fn wave89c_native_publication_benchmark() {
    const BUDGET: usize = 300_000;
    const SAMPLES: usize = 9;
    let permissions = MemoryPermissions::READ_EXECUTE;
    let mut counted = counted_loop(1);
    counted[1..5].copy_from_slice(&90_000u32.to_le_bytes());
    let cases: [(&str, &[u8]); 3] = [
        ("single_successor", &[0xEB, 0xFE]),
        ("alternating_successors", &WAVE89B_CONDITIONAL),
        ("counted_loop", &counted),
    ];
    for (name, code) in cases {
        let expected = interpreted(code, permissions, BUDGET);
        let mut engines = [
            DbtEngine::new(1024 * 1024).unwrap(),
            DbtEngine::new_with_native_branch_publication(1024 * 1024).unwrap(),
        ];
        let mut memories = [
            link_memory(code, permissions),
            link_memory(code, permissions),
        ];
        for mode in 0..2 {
            for _ in 0..2 {
                let result = engines[mode].run(&mut link_cpu(), &mut memories[mode], BUDGET);
                assert_eq!(
                    outcome(result, &memories[mode]),
                    expected,
                    "{name} warmup mode {mode}"
                );
            }
            assert!(engines[mode].link_metrics.links_followed > 0);
        }
        assert_eq!(engines[0].native_branch_publications(), 0);
        assert!(engines[1].native_branch_publications() > 0);
        let before = [engines[0].metrics, engines[1].metrics];
        let followed_before = [
            engines[0].link_metrics.links_followed,
            engines[1].link_metrics.links_followed,
        ];
        let mut samples = [[0u128; SAMPLES]; 2];
        for sample in 0..SAMPLES {
            // Alternate order to reduce systematic warmup and thermal bias.
            for mode in [sample % 2, 1 - sample % 2] {
                let mut cpu = link_cpu();
                let started = Instant::now();
                let result = engines[mode].run(&mut cpu, &mut memories[mode], BUDGET);
                samples[mode][sample] = started.elapsed().as_nanos();
                assert_eq!(
                    outcome(result, &memories[mode]),
                    expected,
                    "{name} sample {sample} mode {mode}"
                );
            }
        }
        for mode in 0..2 {
            samples[mode].sort_unstable();
            let median = samples[mode][SAMPLES / 2];
            let metrics = engines[mode].metrics;
            assert_eq!(
                metrics.blocks_compiled, before[mode].blocks_compiled,
                "{name} mode {mode} was not warm"
            );
            println!(
                "WAVE89C case={name} mode={} steps={} samples={} min_ns={} median_ns={} max_ns={} dispatches={} followed={} publications={}",
                if mode == 0 { "indirect" } else { "native" },
                expected.instructions_executed,
                SAMPLES,
                samples[mode][0],
                median,
                samples[mode][SAMPLES - 1],
                metrics.dbt_dispatches - before[mode].dbt_dispatches,
                engines[mode].link_metrics.links_followed - followed_before[mode],
                engines[mode].native_branch_publications()
            );
        }
        println!(
            "WAVE89C case={name} speedup={:.4}x",
            samples[0][SAMPLES / 2] as f64 / samples[1][SAMPLES / 2].max(1) as f64
        );
    }
}

#[test]
fn wave89b_conditional_native_branches_match_interpreter_at_every_budget() {
    let code = WAVE89B_CONDITIONAL;
    let permissions = MemoryPermissions::READ_EXECUTE;
    let mut engine = DbtEngine::new_with_native_branch_publication(1024 * 1024).unwrap();
    let mut memory = link_memory(&code, permissions);
    let warm = engine.run(&mut link_cpu(), &mut memory, 256);
    assert_eq!(outcome(warm, &memory), interpreted(&code, permissions, 256));
    let _ = wave89b_published_words(&engine);
    for budget in 0..=80 {
        let actual = engine.run(&mut link_cpu(), &mut memory, budget);
        assert_eq!(
            outcome(actual, &memory),
            interpreted(&code, permissions, budget),
            "budget {budget}"
        );
    }
    let before = engine.link_metrics.links_followed;
    engine.set_block_linking(false);
    let actual = engine.run(&mut link_cpu(), &mut memory, 256);
    assert_eq!(
        outcome(actual, &memory),
        interpreted(&code, permissions, 256)
    );
    assert_eq!(engine.link_metrics.links_followed, before);
}

#[test]
fn wave89b_conditional_successors_retarget_independently() {
    let mut code = WAVE89B_CONDITIONAL;
    let permissions = MemoryPermissions::READ_WRITE_EXECUTE;
    let mut engine = DbtEngine::new_with_native_branch_publication(1024 * 1024).unwrap();
    let mut memory = link_memory(&code, permissions);
    let actual = engine.run(&mut link_cpu(), &mut memory, 256);
    assert_eq!(
        outcome(actual, &memory),
        interpreted(&code, permissions, 256)
    );
    let mut previous = wave89b_published_words(&engine);
    // The taken edge is slot zero; the fallthrough edge is slot one.
    for (offset, value, slot) in [(12usize, 9u8, 0usize), (7, 5, 1)] {
        code[offset] = value;
        memory.write_bytes(ENTRY + offset as u64, &[value]).unwrap();
        let actual = engine.run(&mut link_cpu(), &mut memory, 256);
        assert_eq!(
            outcome(actual, &memory),
            interpreted(&code, permissions, 256)
        );
        let current = wave89b_published_words(&engine);
        assert_ne!(current[slot], previous[slot]);
        assert_eq!(current[1 - slot], previous[1 - slot]);
        previous = current;
    }
    assert!(engine.link_metrics.targets_retired >= 2);
}

#[test]
fn wave89_native_branch_retargets_after_guest_source_changes() {
    let rwx = MemoryPermissions::READ_WRITE_EXECUTE;
    // jmp +0; add rax, K; jmp back to the entry.
    let mut code = [0xEB, 0x00, 0x48, 0x83, 0xC0, 1, 0xEB, 0xF8];
    let mut engine = DbtEngine::new_with_native_branch_publication(256 * 1024).unwrap();
    let mut memory = link_memory(&code, rwx);
    for value in [1, 5, 2] {
        code[5] = value;
        memory.write_bytes(ENTRY + 5, &[value]).unwrap();
        let before = engine.native_branch_publications();
        let actual = engine.run(&mut link_cpu(), &mut memory, 300);
        assert_eq!(outcome(actual, &memory), interpreted(&code, rwx, 300));
        assert!(engine.native_branch_publications() > before);
    }
    assert!(engine.link_metrics.targets_retired >= 2);
}

#[test]
fn linked_loop_agrees_with_the_interpreter_and_the_unlinked_dbt() {
    let code = counted_loop(200);
    let engine = agree_three_ways(&code, MemoryPermissions::READ_EXECUTE, 10_000);
    let links = engine.link_metrics;
    // The loop block links to itself once the dispatcher has installed
    // that link: every later iteration but the last two, whose budget
    // or exit leaves through the dispatcher, follows it.
    assert!(links.links_followed >= 190, "{links:?}");
    assert!(links.links_installed >= 1, "{links:?}");
    assert_eq!(engine.metrics.interpreter_fallbacks, 0);
    // Followed links skip the dispatcher, so it entered native code far
    // fewer times than blocks ran.
    assert!(engine.metrics.dbt_dispatches < 20, "{:?}", engine.metrics);
}

#[test]
fn register_packed_float_helpers_keep_verified_loop_links() {
    let permissions = MemoryPermissions::READ_EXECUTE;
    let mut cpu = link_cpu();
    cpu.gpr[Register::Rcx as usize] = 200;
    cpu.gpr[Register::Rdx as usize] = ENTRY + 32;
    cpu.xmm[1] = 0x3f80_0000_3f80_0000_3f80_0000_3f80_0000;
    for (source, register_source) in [(0xc1, true), (0x02, false)] {
        // ADDPS and MULPS read XMM1 or an aligned constant at [RDX].
        // SUB ECX,1; JNZ back to ADDPS; HLT.
        let mut code = vec![
            0x0f, 0x58, source, 0x0f, 0x59, source, 0x83, 0xe9, 0x01, 0x75, 0xf5, 0xf4,
        ];
        code.resize(32, 0);
        code.extend_from_slice(&cpu.xmm[1].to_le_bytes());

        let expected = interpreted_with_cpu(cpu.clone(), &code, permissions, 10_000);
        assert_eq!(expected.exit_reason, ExitReason::Halt);
        assert_eq!(expected.instructions_executed, 801);
        assert_eq!(expected.final_state.rip, ENTRY + 12);
        assert_eq!(expected.final_state.gpr[Register::Rcx as usize], 0);
        assert_eq!(
            expected.final_state.xmm[0],
            0x4348_0000_4348_0000_4348_0000_4348_0000
        );
        assert_eq!(expected.final_state.mxcsr, cpu.mxcsr);
        assert_eq!(
            expected.final_state.flags,
            RFlags {
                zf: true,
                pf: true,
                ..RFlags::default()
            }
        );
        for linking in [false, true] {
            let (actual, engine) =
                translated_with_cpu(cpu.clone(), &code, permissions, 10_000, linking);
            assert_eq!(actual, expected);
            assert_eq!(engine.metrics.interpreter_fallbacks, 400);
            let links = engine.link_metrics.links_followed;
            if linking && register_source {
                assert!(links >= 190, "{links}");
            } else {
                assert_eq!(links, 0);
            }
        }
    }
}

#[test]
fn pushfq_and_popfq_run_natively() {
    let mut cpu = link_cpu();
    cpu.flags = RFlags {
        cf: true,
        pf: true,
        af: false,
        zf: true,
        sf: false,
        of: true,
    };
    cpu.df = true;

    // PUSHFQ; POP RAX; HLT. Bit 1 and the six modelled status flags plus
    // DF are visible in the pushed word; unmodelled bits read as zero.
    let push_word = [0x9c, 0x58, 0xf4];
    let expected =
        interpreted_with_cpu(cpu.clone(), &push_word, MemoryPermissions::READ_EXECUTE, 8);
    assert_eq!(expected.final_state.get(Register::Rax), 0xc47);
    for linking in [false, true] {
        let (got, engine) = translated_with_cpu(
            cpu.clone(),
            &push_word,
            MemoryPermissions::READ_EXECUTE,
            8,
            linking,
        );
        assert_eq!(got, expected, "PUSHFQ with linking {linking}");
        assert_eq!(engine.metrics.interpreter_fallbacks, 0);
    }

    // PUSHFQ; POPFQ; HLT. The modelled status flags and DF round-trip, and
    // neither the stack pointer nor any other guest register changes.
    let round_trip = [0x9c, 0x9d, 0xf4];
    let expected =
        interpreted_with_cpu(cpu.clone(), &round_trip, MemoryPermissions::READ_EXECUTE, 8);
    assert_eq!(expected.final_state.flags, cpu.flags);
    assert_eq!(expected.final_state.df, cpu.df);
    assert_eq!(
        expected.final_state.get(Register::Rsp),
        cpu.get(Register::Rsp)
    );
    for linking in [false, true] {
        let (got, engine) = translated_with_cpu(
            cpu.clone(),
            &round_trip,
            MemoryPermissions::READ_EXECUTE,
            8,
            linking,
        );
        assert_eq!(got, expected, "POPFQ with linking {linking}");
        assert_eq!(engine.metrics.interpreter_fallbacks, 0);
    }
}

#[test]
fn a_faulting_popfq_keeps_the_flags_of_the_previous_instruction() {
    // ADD EAX, EAX; POPFQ; HLT with RSP unmapped. POPFQ writes every
    // status flag, but it faults before writing any, so the flags ADD
    // produced must still be stored when the block stops.
    let mut cpu = link_cpu();
    cpu.set(Register::Rax, 0x8000_0000);
    cpu.set(Register::Rsp, 0x4000_0000);
    let code = [0x01, 0xc0, 0x9d, 0xf4];
    let expected = interpreted_with_cpu(cpu.clone(), &code, MemoryPermissions::READ_EXECUTE, 8);
    assert_eq!(
        expected.exit_reason,
        ExitReason::MemoryFault(MemoryError::UnmappedAddress(0x4000_0000))
    );
    assert_eq!(expected.final_state.rip, ENTRY + 2);
    assert_eq!(
        expected.final_state.get(Register::Rsp),
        cpu.get(Register::Rsp)
    );
    assert_eq!(expected.final_state.get(Register::Rax), 0);
    assert_eq!(
        expected.final_state.flags,
        RFlags {
            cf: true,
            pf: true,
            af: false,
            zf: true,
            sf: false,
            of: true,
        }
    );
    for linking in [false, true] {
        let (got, _) = translated_with_cpu(
            cpu.clone(),
            &code,
            MemoryPermissions::READ_EXECUTE,
            8,
            linking,
        );
        assert_eq!(got, expected, "POPFQ fault with linking {linking}");
    }
}

#[test]
fn links_respect_every_exact_budget() {
    let code = counted_loop(50);
    let total = 2 + 3 * 50 + 1;
    for budget in 0..=total + 3 {
        let engine = agree_three_ways(&code, MemoryPermissions::READ_EXECUTE, budget);
        if budget >= 2 * MAX_BLOCK_INSTRUCTIONS {
            assert!(engine.link_metrics.links_followed > 0, "budget {budget}");
        }
    }
}

#[test]
fn a_run_cut_by_the_budget_resumes_to_the_uncut_result() {
    let code = counted_loop(30);
    let mut memory = link_memory(&code, MemoryPermissions::READ_EXECUTE);
    let mut engine = DbtEngine::new(256 * 1024).unwrap();
    let whole = engine.run(&mut link_cpu(), &mut memory, 1_000);
    assert_eq!(whole.exit_reason, ExitReason::Halt);
    for cut in [1, 15, 16, 17, 31, 32, 33, 50, 64, 80] {
        let mut cpu = link_cpu();
        let first = engine.run(&mut cpu, &mut memory, cut);
        assert_eq!(first.exit_reason, ExitReason::StepLimitExceeded);
        assert_eq!(first.instructions_executed, cut);
        let rest = engine.run(&mut cpu, &mut memory, 1_000);
        assert_eq!(rest.exit_reason, ExitReason::Halt);
        assert_eq!(
            cut + rest.instructions_executed,
            whole.instructions_executed
        );
        assert_eq!(rest.final_state, whole.final_state);
    }
    assert!(engine.link_metrics.links_followed > 0);
}

#[test]
fn linked_slices_stop_where_unlinked_slices_stop() {
    let code = counted_loop(30);
    for budget in 1..=100 {
        let mut results = [true, false].map(|linking| {
            let mut memory = link_memory(&code, MemoryPermissions::READ_EXECUTE);
            let mut engine = DbtEngine::new(256 * 1024).unwrap();
            engine.set_block_linking(linking);
            let result =
                engine.run_slice(&mut link_cpu(), GuestAccess::Exclusive(&mut memory), budget);
            assert!(result.instructions_executed < budget + MAX_BLOCK_INSTRUCTIONS);
            (outcome(result, &memory), engine.link_metrics.links_followed)
        });
        assert_eq!(results[1].1, 0);
        // The loop block's link to itself is installed when the
        // dispatcher selects that block again, on the third pass, and
        // followed at its end, 5 + 3 + 3 instructions in.
        if budget > 11 {
            assert!(results[0].1 > 0, "budget {budget}");
        }
        results[0].1 = 0;
        assert_eq!(results[0], results[1], "budget {budget}");
    }
}

#[test]
fn static_successors_cover_quota_jumps_calls_and_both_branch_sides() {
    fn successors(code: &[u8]) -> Vec<u64> {
        let fetch = |address: u64| {
            let offset = address.wrapping_sub(ENTRY) as usize;
            code.get(offset)
                .copied()
                .ok_or(MemoryError::UnmappedAddress(address))
        };
        let insn = decode(ENTRY, fetch).unwrap();
        let (successors, count) = static_successors(&[insn], insn.next_rip());
        successors[..count].to_vec()
    }
    let next = |len: u64| ENTRY + len;
    assert_eq!(successors(&[0x48, 0x83, 0xC0, 0x01]), [next(4)]); // add rax, 1
    assert_eq!(successors(&[0xEB, 0x10]), [next(2) + 0x10]); // jmp +16
    assert_eq!(successors(&[0x75, 0xF0]), [next(2) - 0x10, next(2)]); // jnz -16
    assert_eq!(successors(&[0x74, 0x00]), [next(2)]); // jz to the next insn
    assert_eq!(successors(&[0xE8, 0x20, 0, 0, 0]), [next(5) + 0x20]); // call +32
    assert!(successors(&[0xC3]).is_empty()); // ret
    assert!(successors(&[0xFF, 0xE0]).is_empty()); // jmp rax
    assert!(successors(&[0xFF, 0xD0]).is_empty()); // call rax
    assert!(successors(&[0xF4]).is_empty()); // hlt
}

#[test]
fn repeated_native_returns_chain_with_exact_budget() {
    // call F; jmp entry; F: ret. Only two of every three edges are static.
    let code = [0xe8, 2, 0, 0, 0, 0xeb, 0xf9, 0xc3];
    for budget in [63, 64, 65, 66, 67, 300, 301, 302] {
        let engine = agree_three_ways(&code, MemoryPermissions::READ_EXECUTE, budget);
        if budget >= 300 {
            assert!(engine.link_metrics.links_followed > 202);
        }
    }
}

#[test]
fn native_return_rechecks_destination_and_faults_before_linking() {
    // Both calls reach the same RET. Its first continuation is still
    // verified when the second call pushes a different return address.
    // Finally jump to RET with an empty stack and a populated link.
    let code = [0xe8, 7, 0, 0, 0, 0xe8, 2, 0, 0, 0, 0xeb, 0, 0xc3];
    let permissions = MemoryPermissions::READ_EXECUTE;
    let expected = interpreted(&code, permissions, 256);
    assert!(matches!(expected.exit_reason, ExitReason::MemoryFault(_)));
    assert_eq!(expected.instructions_executed, 5);
    agree_three_ways(&code, permissions, 256);
}

#[test]
fn quota_fallthrough_and_relative_calls_are_linked() {
    // mov ecx, 5
    // L: add rax, 1 (20 times; the loop body spans a block quota)
    //    call F; sub rcx, 1; jnz L; hlt
    // F: add rbx, 2; ret
    let mut code = vec![0xB9, 5, 0, 0, 0];
    let head = ENTRY + code.len() as u64;
    for _ in 0..20 {
        code.extend_from_slice(&[0x48, 0x83, 0xC0, 0x01]);
    }
    let call = code.len();
    code.extend_from_slice(&[0xE8, 0, 0, 0, 0, 0x48, 0x83, 0xE9, 0x01, 0x75]);
    let jnz_next = ENTRY + code.len() as u64 + 1;
    code.push(rel8(jnz_next, head));
    code.push(0xF4);
    let function = code.len() as u32;
    code[call + 1..call + 5].copy_from_slice(&(function - (call as u32 + 5)).to_le_bytes());
    code.extend_from_slice(&[0x48, 0x83, 0xC3, 0x02, 0xC3]);

    let engine = agree_three_ways(&code, MemoryPermissions::READ_EXECUTE, 10_000);
    let expected = interpreted(&code, MemoryPermissions::READ_EXECUTE, 10_000);
    assert_eq!(expected.final_state.get(Register::Rax), 100);
    assert_eq!(expected.final_state.get(Register::Rbx), 10);
    // The quota fallthrough, call, return and taken branch can all link.
    assert!(
        engine.link_metrics.links_followed >= 5,
        "{:?}",
        engine.link_metrics
    );
}

#[test]
fn stack_stores_outside_translated_code_keep_links() {
    // mov ecx, 10; L: push rcx; pop rbx; add rax, rbx; sub rcx, 1; jnz L; hlt
    let mut code = vec![0xB9, 10, 0, 0, 0];
    let head = ENTRY + code.len() as u64;
    code.extend_from_slice(&[0x51, 0x5B, 0x48, 0x01, 0xD8, 0x48, 0x83, 0xE9, 0x01, 0x75]);
    let next = ENTRY + code.len() as u64 + 1;
    code.push(rel8(next, head));
    code.push(0xF4);
    let engine = agree_three_ways(&code, MemoryPermissions::READ_EXECUTE, 1_000);
    // The first pass runs in the entry block, the second installs the
    // loop block's link to itself, and passes 4 to 10 enter through it.
    assert_eq!(
        engine.link_metrics.links_followed, 7,
        "{:?}",
        engine.link_metrics
    );
}

/// A second code page above the stack, so the hull of all translated
/// code spans the stack once both regions are cached.
const UPPER_CODE: u64 = 0x4_0000;

/// [`link_memory`] plus `upper` mapped at [`UPPER_CODE`].
fn split_code_memory(code: &[u8], upper: &[u8], permissions: MemoryPermissions) -> GuestMemory {
    let mut memory = link_memory(code, permissions);
    memory
        .map_region_with_data(UPPER_CODE, upper.len(), permissions, upper)
        .unwrap();
    memory
}

/// `rel32` from the end of an instruction at `next` to `target`.
fn rel32(next: u64, target: u64) -> [u8; 4] {
    let offset = i32::try_from(target.wrapping_sub(next) as i64).unwrap();
    offset.to_le_bytes()
}

/// Run `code` and `upper` on the interpreter and twice on one DBT engine,
/// each time in fresh guest memory, and return the engine's link counters
/// for the cold and the warm run.
fn cold_and_warm(
    code: &[u8],
    upper: &[u8],
    permissions: MemoryPermissions,
) -> (Outcome, LinkMetrics, LinkMetrics) {
    let mut memory = split_code_memory(code, upper, permissions);
    let result = crate::cpu::Interpreter::new(link_cpu(), &mut memory, 10_000).run();
    let expected = outcome(result, &memory);
    let mut engine = DbtEngine::new(256 * 1024).unwrap();
    let mut runs = Vec::new();
    for run in ["cold", "warm"] {
        let before = engine.link_metrics;
        let mut memory = split_code_memory(code, upper, permissions);
        let result = engine.run(&mut link_cpu(), &mut memory, 10_000);
        assert_eq!(outcome(result, &memory), expected, "{run} DBT run");
        let after = engine.link_metrics;
        runs.push(LinkMetrics {
            links_installed: after.links_installed - before.links_installed,
            links_followed: after.links_followed - before.links_followed,
            link_fallbacks: after.link_fallbacks - before.link_fallbacks,
            epochs: after.epochs - before.epochs,
            targets_retired: after.targets_retired - before.targets_retired,
            bytes_verified: after.bytes_verified - before.bytes_verified,
        });
    }
    (expected, runs[0], runs[1])
}

#[test]
fn a_warm_engine_keeps_links_when_code_lies_on_both_sides_of_the_stack() {
    // mov ecx, 10; L: push rcx; pop rbx; add rax, rbx; sub rcx, 1; jnz L
    // jmp UPPER; UPPER: hlt. Once UPPER is cached, the hull of all
    // translated code covers the stack between the two regions (#1666).
    let mut code = vec![0xB9, 10, 0, 0, 0];
    let head = ENTRY + code.len() as u64;
    code.extend_from_slice(&[0x51, 0x5B, 0x48, 0x01, 0xD8, 0x48, 0x83, 0xE9, 0x01, 0x75]);
    let next = ENTRY + code.len() as u64 + 1;
    code.push(rel8(next, head));
    code.push(0xE9);
    let next = ENTRY + code.len() as u64 + 4;
    code.extend_from_slice(&rel32(next, UPPER_CODE));

    let (expected, cold, warm) = cold_and_warm(&code, &[0xF4], MemoryPermissions::READ_EXECUTE);
    assert_eq!(expected.final_state.get(Register::Rax), 55);
    assert_eq!(expected.exit_reason, ExitReason::Halt);
    assert!(cold.links_followed >= 7, "cold {cold:?}");
    // Stack stores do not touch a translated page, so the warm run
    // follows at least the links the cold run followed.
    assert!(
        warm.links_followed >= cold.links_followed,
        "cold {cold:?}, warm {warm:?}"
    );
    assert!(warm.epochs <= cold.epochs, "cold {cold:?}, warm {warm:?}");
}

#[test]
fn a_warm_engine_retranslates_code_stored_on_a_page_above_the_stack() {
    // mov ecx, 4; mov edi, UPPER + 3; xor eax, eax
    // L: call UPPER; mov [rdi], cl; sub rcx, 1; jnz L; hlt
    // UPPER: add rax, imm8; ret
    // Each pass rewrites the immediate the next call adds.
    let mut code = vec![0xB9, 4, 0, 0, 0, 0xBF];
    code.extend_from_slice(&((UPPER_CODE + 3) as u32).to_le_bytes());
    code.extend_from_slice(&[0x31, 0xC0]);
    let head = ENTRY + code.len() as u64;
    code.push(0xE8);
    let next = ENTRY + code.len() as u64 + 4;
    code.extend_from_slice(&rel32(next, UPPER_CODE));
    code.extend_from_slice(&[0x88, 0x0F, 0x48, 0x83, 0xE9, 0x01, 0x75]);
    let next = ENTRY + code.len() as u64 + 1;
    code.push(rel8(next, head));
    code.push(0xF4);
    let upper = [0x48, 0x83, 0xC0, 0x01, 0xC3];

    let (expected, cold, warm) =
        cold_and_warm(&code, &upper, MemoryPermissions::READ_WRITE_EXECUTE);
    // 1 + 4 + 3 + 2: every call used the immediate the previous pass wrote.
    assert_eq!(expected.final_state.get(Register::Rax), 10);
    assert!(cold.targets_retired >= 2, "cold {cold:?}");
    assert!(warm.targets_retired >= 2, "warm {warm:?}");
}

#[test]
fn family_code_pages_refresh_only_for_new_coverage() {
    let family = FamilyCodePages {
        pages: std::sync::Mutex::new(CodePages::default()),
        version: std::sync::atomic::AtomicU64::new(1),
    };
    let version = || family.version.load(std::sync::atomic::Ordering::Acquire);
    family.record(0x1000, 0);
    assert_eq!(version(), 1);
    family.record(0x1000, 1);
    family.record(0x1fff, 1);
    assert_eq!(version(), 2);
    family.record(0x1fff, 2);
    assert_eq!(version(), 3);
    assert_eq!(family.pages.lock().unwrap().runs, [(1, 3)]);
}

#[test]
fn code_pages_merge_and_answer_page_granular_stores() {
    let mut pages = CodePages::default();
    pages.insert(0x1ffe, 4); // pages 1 and 2
    pages.insert(0x5000, 1); // page 5
    assert_eq!(pages.runs, [(1, 3), (5, 6)]);
    pages.insert(0x3000, 0); // empty: nothing recorded
    assert_eq!(pages.runs, [(1, 3), (5, 6)]);
    pages.insert(0x3fff, 1); // page 3 touches the first run
    assert_eq!(pages.runs, [(1, 4), (5, 6)]);
    pages.insert(0x4000, 0x1000); // page 4 joins both runs
    assert_eq!(pages.runs, [(1, 6)]);
    pages.insert(0x9000, 0x10);
    pages.insert(0x7000, 0x10);
    assert_eq!(pages.runs, [(1, 6), (7, 8), (9, 10)]);

    let runs = &pages.runs;
    assert!(!CodePages::touches(runs, 0x1001, 0));
    assert!(!CodePages::touches(runs, 0x0fff, 1));
    // A store that straddles into a code page touches it.
    assert!(CodePages::touches(runs, 0x0fff, 2));
    assert!(CodePages::touches(runs, 0x5fff, 1));
    assert!(!CodePages::touches(runs, 0x6000, 8));
    assert!(CodePages::touches(runs, 0x6ffc, 8));
    assert!(!CodePages::touches(runs, 0x8000, 16));
    assert!(CodePages::touches(runs, 0x9800, 1));
    assert!(!CodePages::touches(runs, 0xa000, 1));
    assert!(!CodePages::touches(runs, u64::MAX, 8));

    // The last page of the address space is representable.
    pages.insert(u64::MAX, 1);
    pages.insert(u64::MAX - 1, 16);
    assert_eq!(
        pages.runs.last(),
        Some(&(u64::MAX >> 12, (u64::MAX >> 12) + 1))
    );
    assert!(CodePages::touches(&pages.runs, u64::MAX, 8));
    assert!(CodePages::touches(&pages.runs, u64::MAX - 0xfff, 1));
}

#[test]
fn shared_semantics_instruction_ends_every_chain() {
    // mov ecx, 10; L: sqrtps xmm0, xmm0; sub rcx, 1; jnz L; hlt.
    // This SIMD fallback is conservatively classified as stopping the epoch.
    let mut code = vec![0xB9, 10, 0, 0, 0];
    let head = ENTRY + code.len() as u64;
    code.extend_from_slice(&[0x0F, 0x51, 0xC0, 0x48, 0x83, 0xE9, 0x01, 0x75]);
    let next = ENTRY + code.len() as u64 + 1;
    code.push(rel8(next, head));
    code.push(0xF4);
    let engine = agree_three_ways(&code, MemoryPermissions::READ_EXECUTE, 1_000);
    assert_eq!(engine.metrics.interpreter_fallbacks, 10);
    assert_eq!(engine.link_metrics.links_followed, 0);
}

#[test]
fn register_only_shared_semantics_can_follow_links() {
    // Keep the original register-only loop covered as well: it must
    // agree with both reference engines while preserving the epoch.
    let mut code = vec![0xB9, 10, 0, 0, 0];
    let head = ENTRY + code.len() as u64;
    // div rcx (register-only shared semantics, epoch preserved):
    // quotient 0 for RAX=0 dividends, RCX divisor untouched.
    code.extend_from_slice(&[0x48, 0xF7, 0xF1, 0x48, 0x83, 0xE9, 0x01, 0x75]);
    let next = ENTRY + code.len() as u64 + 1;
    code.push(rel8(next, head));
    code.push(0xF4);
    let engine = agree_three_ways(&code, MemoryPermissions::READ_EXECUTE, 1_000);
    assert_eq!(engine.metrics.interpreter_fallbacks, 10);
    assert!(engine.link_metrics.links_followed > 0);
}

#[test]
fn store_into_a_linked_block_is_translated_again() {
    // mov ecx, 4; mov edi, IMM; xor eax, eax
    // B: add rax, imm8 (at IMM); jmp C
    // C: mov [rdi], cl; sub rcx, 1; jnz B; hlt
    // Each pass rewrites B's immediate with the counter, then branches
    // back to B, which the dispatcher verified in the current epoch.
    for register_helper in [false, true] {
        let b = ENTRY + 12;
        let mut code = vec![0xB9, 4, 0, 0, 0, 0xBF];
        code.extend_from_slice(&((b + 3) as u32).to_le_bytes());
        code.extend_from_slice(&[0x31, 0xC0, 0x48, 0x83, 0xC0, 0x01, 0xEB, 0x00]);
        code.extend_from_slice(&[0x88, 0x0F]);
        if register_helper {
            // ADDPS XMM0,XMM0 follows the code-writing store in C.
            code.extend_from_slice(&[0x0F, 0x58, 0xC0]);
        }
        code.extend_from_slice(&[0x48, 0x83, 0xE9, 0x01, 0x75]);
        let next = ENTRY + code.len() as u64 + 1;
        code.push(rel8(next, b));
        code.push(0xF4);

        let rwx = MemoryPermissions::READ_WRITE_EXECUTE;
        let engine = agree_three_ways(&code, rwx, 1_000);
        let expected = interpreted(&code, rwx, 1_000);
        // 1 + 4 + 3 + 2: every pass used the immediate the previous one wrote.
        assert_eq!(expected.final_state.get(Register::Rax), 10);
        assert_eq!(
            engine.metrics.interpreter_fallbacks,
            if register_helper { 4 } else { 0 }
        );
        assert!(
            engine.link_metrics.targets_retired >= 2,
            "{:?}",
            engine.link_metrics
        );
    }
}

#[test]
fn link_into_another_address_space_is_not_followed() {
    // mov ecx, 10; xor eax, eax; jmp L; L: add rax, K; sub rcx, 1; jnz L; hlt
    let program = |k: u8| {
        let mut code = vec![0xB9, 10, 0, 0, 0, 0x31, 0xC0, 0xEB, 0x00];
        let head = ENTRY + code.len() as u64;
        code.extend_from_slice(&[0x48, 0x83, 0xC0, k, 0x48, 0x83, 0xE9, 0x01, 0x75]);
        let next = ENTRY + code.len() as u64 + 1;
        code.push(rel8(next, head));
        code.push(0xF4);
        code
    };
    let mut engine = DbtEngine::new(256 * 1024).unwrap();
    for k in [1, 5, 1] {
        let code = program(k);
        let mut memory = link_memory(&code, MemoryPermissions::READ_EXECUTE);
        let followed = engine.link_metrics.links_followed;
        let result = engine.run(&mut link_cpu(), &mut memory, 1_000);
        assert_eq!(
            outcome(result, &memory),
            interpreted(&code, MemoryPermissions::READ_EXECUTE, 1_000)
        );
        assert_eq!(memory.read_u8(ENTRY + 12).unwrap(), k);
        assert!(engine.link_metrics.links_followed > followed);
    }
    // The entry block is the same in both programs; its link to the loop
    // block was refused, and the loop block was translated again, twice.
    assert_eq!(engine.link_metrics.targets_retired, 2);
}

#[test]
fn host_write_between_runs_is_seen_through_a_link() {
    // mov ecx, 50; A: add rax, 1; jmp B; B: add rbx, K; sub rcx, 1; jnz A; hlt
    let code = [
        0xB9, 50, 0, 0, 0, // mov ecx, 50
        0x48, 0x83, 0xC0, 0x01, // A: add rax, 1
        0xEB, 0x00, // jmp B
        0x48, 0x83, 0xC3, 0x02, // B: add rbx, K
        0x48, 0x83, 0xE9, 0x01, // sub rcx, 1
        0x75, 0xF0, // jnz A
        0xF4, // hlt
    ];
    let immediate = ENTRY + 14;
    let rwx = MemoryPermissions::READ_WRITE_EXECUTE;
    // Entry instruction, then loop passes of 5 instructions each. The
    // cut lands past two full 64-instruction blocks (a link is only
    // followed with >=64 instructions of headroom remaining), at the
    // jnz of iteration 27.
    let cut = 140;

    let mut memory = link_memory(&code, rwx);
    let first = crate::cpu::Interpreter::new(link_cpu(), &mut memory, cut).run();
    memory.write_bytes(immediate, &[7]).unwrap();
    let second = crate::cpu::Interpreter::new(first.final_state, &mut memory, 1_000).run();
    let expected = outcome(second, &memory);

    let mut memory = link_memory(&code, rwx);
    let mut engine = DbtEngine::new(256 * 1024).unwrap();
    let mut cpu = link_cpu();
    let first = engine.run(&mut cpu, &mut memory, cut);
    assert_eq!(first.exit_reason, ExitReason::StepLimitExceeded);
    assert_eq!(cpu.rip, ENTRY + 19);
    assert!(engine.link_metrics.links_followed > 0);
    // The host rewrites B while the engine is between runs.
    memory.write_bytes(immediate, &[7]).unwrap();
    let second = engine.run(&mut cpu, &mut memory, 1_000);
    assert_eq!(outcome(second, &memory), expected);
    assert_eq!(engine.link_metrics.targets_retired, 1);
}

#[test]
fn service_registered_at_a_linked_target_runs() {
    // mov ecx, 3; L: add rax, 1; jmp S; S: sub rcx, 1; jnz L; hlt
    let code = [
        0xB9, 3, 0, 0, 0, // mov ecx, 3
        0x48, 0x83, 0xC0, 0x01, // L: add rax, 1
        0xEB, 0x00, // jmp S
        0x48, 0x83, 0xE9, 0x01, // S: sub rcx, 1
        0x75, 0xF4, // jnz L
        0xF4, // hlt
    ];
    let service = ENTRY + 11;
    let hlt = ENTRY + 17;
    let mut memory = link_memory(&code, MemoryPermissions::READ_EXECUTE);
    let mut engine = DbtEngine::new(256 * 1024).unwrap();
    let first = engine.run(&mut link_cpu(), &mut memory, 1_000);
    assert_eq!(first.final_state.get(Register::Rax), 3);
    assert!(engine.link_metrics.links_followed > 0);

    engine.register_service(service, move |cpu, _| {
        cpu.set(Register::Rbx, 0x5E);
        cpu.rip = hlt;
        Ok(())
    });
    let second = engine.run(&mut link_cpu(), &mut memory, 1_000);
    assert_eq!(second.exit_reason, ExitReason::Halt);
    assert_eq!(second.final_state.get(Register::Rax), 1);
    assert_eq!(second.final_state.get(Register::Rbx), 0x5E);
    assert_eq!(engine.metrics.service_calls, 1);
}

#[test]
fn service_that_rewrites_code_ends_the_epoch() {
    // mov ecx, 5; B: add rbx, K; call SVC; R: sub rcx, 1; jnz B; hlt.
    // The service returns to R and increments K, the immediate of B,
    // which R's link enters next.
    const SERVICE: u64 = 0x1100;
    let mut code = vec![0xB9, 5, 0, 0, 0, 0x48, 0x83, 0xC3, 0x01, 0xE8];
    let call_next = ENTRY + code.len() as u64 + 4;
    code.extend_from_slice(&(SERVICE.wrapping_sub(call_next) as u32).to_le_bytes());
    code.extend_from_slice(&[0x48, 0x83, 0xE9, 0x01, 0x75]);
    let next = ENTRY + code.len() as u64 + 1;
    code.push(rel8(next, ENTRY + 5));
    code.push(0xF4);
    let immediate = ENTRY + 8;

    for linking in [true, false] {
        let mut memory = link_memory(&code, MemoryPermissions::READ_WRITE_EXECUTE);
        let mut engine = DbtEngine::new(256 * 1024).unwrap();
        engine.set_block_linking(linking);
        engine.register_service(SERVICE, move |cpu, memory| {
            let rsp = cpu.get(Register::Rsp);
            cpu.rip = memory.read_u64(rsp).map_err(ExitReason::MemoryFault)?;
            cpu.set(Register::Rsp, rsp + 8);
            let k = memory.read_u8(immediate).map_err(ExitReason::MemoryFault)?;
            memory
                .write_bytes(immediate, &[k + 1])
                .map_err(ExitReason::MemoryFault)?;
            Ok(())
        });
        let result = engine.run(&mut link_cpu(), &mut memory, 1_000);
        assert_eq!(result.exit_reason, ExitReason::Halt);
        // 1 + 2 + 3 + 4 + 5: every pass saw the immediate the service wrote.
        assert_eq!(
            result.final_state.get(Register::Rbx),
            15,
            "linking {linking}"
        );
        assert_eq!(engine.metrics.service_calls, 5);
    }
}

#[test]
fn fault_inside_a_chain_reports_the_completed_instructions() {
    // mov esi, LINK_DATA; L: mov rax, [rsi]; add rsi, 8; jmp L. The ninth
    // load leaves the data region.
    let code = [
        0xBE, 0x00, 0x80, 0x00, 0x00, // mov esi, 0x8000
        0x48, 0x8B, 0x06, // L: mov rax, [rsi]
        0x48, 0x83, 0xC6, 0x08, // add rsi, 8
        0xEB, 0xF7, // jmp L
    ];
    let engine = agree_three_ways(&code, MemoryPermissions::READ_EXECUTE, 1_000);
    let expected = interpreted(&code, MemoryPermissions::READ_EXECUTE, 1_000);
    assert!(matches!(expected.exit_reason, ExitReason::MemoryFault(_)));
    assert_eq!(expected.instructions_executed, 1 + 8 * 3);
    assert_eq!(expected.final_state.rip, ENTRY + 5);
    assert!(
        engine.link_metrics.links_followed >= 6,
        "{:?}",
        engine.link_metrics
    );
}

#[test]
fn retranslation_does_not_rewrite_emitted_code() {
    // Linking only writes host data: a warm run emits nothing and keeps
    // the code cache's committed size.
    let code = counted_loop(50);
    let mut memory = link_memory(&code, MemoryPermissions::READ_EXECUTE);
    let mut engine = DbtEngine::new(256 * 1024).unwrap();
    engine.run(&mut link_cpu(), &mut memory, 1_000);
    let (used, emitted) = (engine.jit.used(), engine.metrics.native_bytes_emitted);
    let followed = engine.link_metrics.links_followed;
    engine.run(&mut link_cpu(), &mut memory, 1_000);
    assert_eq!(engine.jit.used(), used);
    assert_eq!(engine.metrics.native_bytes_emitted, emitted);
    assert!(engine.link_metrics.links_followed > followed);
}

/// Legacy and VEX RIP-relative operands must both use the end of their own
/// instruction. The four displacements below are derived from each
/// instruction's byte length, not copied from the emitter:
///
/// - `mov rax, [rip-0x807]` at 0x1000 ends at 0x1007 and loads 0x0800.
/// - `mov [rip+0xffa], rbx` at 0x1007 ends at 0x100e and stores 0x2008.
/// - `vmovaps ymm1, [rip-0x816]` at 0x100e ends at 0x1016 and loads 0x0800.
/// - `vmovaps [rip+0x7e2], ymm0` at 0x1016 ends at 0x101e and stores 0x1800.
///
/// The load region is 32-byte aligned and the legacy store region is
/// 8-byte aligned, so a miscomputed end RIP would fault or read the wrong
/// bytes instead of silently passing.
#[test]
fn rip_relative_legacy_and_vex_operands_use_instruction_end() {
    const CODE: [u8; 31] = [
        0x48, 0x8B, 0x05, 0xF9, 0xF7, 0xFF, 0xFF, // mov rax, [rip-0x807]
        0x48, 0x89, 0x1D, 0xFA, 0x0F, 0x00, 0x00, // mov [rip+0xffa], rbx
        0xC5, 0xFC, 0x28, 0x0D, 0xEA, 0xF7, 0xFF, 0xFF, // vmovaps ymm1, [rip-0x816]
        0xC5, 0xFC, 0x29, 0x05, 0xE2, 0x07, 0x00, 0x00, // vmovaps [rip+0x7e2], ymm0
        0xF4, // hlt
    ];
    const LOAD: u64 = 0x0800;
    const LEGACY_STORE: u64 = 0x2008;
    const VEX_STORE: u64 = 0x1800;
    const STORED: u64 = 0xAABB_CCDD_EEFF_0011;
    const SEED: [u64; 4] = [
        0x0807_0605_0403_0201,
        0x100F_0E0D_0C0B_0A09,
        0x1817_1615_1413_1211,
        0x201F_1E1D_1C1B_1A19,
    ];
    const STORE_WORDS: [u64; 4] = [
        0xA0A1_A2A3_A4A5_A6A7,
        0xB0B1_B2B3_B4B5_B6B7,
        0xC0C1_C2C3_C4C5_C6C7,
        0xD0D1_D2D3_D4D5_D6D7,
    ];
    let seed_vector = [
        u128::from(SEED[0]) | u128::from(SEED[1]) << 64,
        u128::from(SEED[2]) | u128::from(SEED[3]) << 64,
    ];
    let store_vector = [
        u128::from(STORE_WORDS[0]) | u128::from(STORE_WORDS[1]) << 64,
        u128::from(STORE_WORDS[2]) | u128::from(STORE_WORDS[3]) << 64,
    ];
    let store_bytes: Vec<u8> = STORE_WORDS.iter().flat_map(|w| w.to_le_bytes()).collect();

    let setup = |cpu: &mut CpuState, memory: &mut GuestMemory| {
        cpu.set(Register::Rbx, STORED);
        cpu.xmm[0] = store_vector[0];
        cpu.ymm_high[0] = store_vector[1];
        cpu.xmm[1] = u128::MAX;
        cpu.ymm_high[1] = u128::MAX;
        for base in [LOAD, VEX_STORE, LEGACY_STORE & !7] {
            memory
                .map_region(base, 0x100, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        for (index, word) in SEED.iter().enumerate() {
            memory.write_u64(LOAD + index as u64 * 8, *word).unwrap();
        }
    };
    let check = |state: &CpuState, memory: &GuestMemory, path: &str| {
        assert_eq!(state.get(Register::Rax), SEED[0], "{path}: legacy load");
        assert_eq!(state.get(Register::Rbx), STORED, "{path}: store source");
        assert_eq!(state.xmm[0], store_vector[0], "{path}: YMM0 low");
        assert_eq!(state.ymm_high[0], store_vector[1], "{path}: YMM0 high");
        assert_eq!(state.xmm[1], seed_vector[0], "{path}: VEX load low");
        assert_eq!(state.ymm_high[1], seed_vector[1], "{path}: VEX load high");
        assert_eq!(
            memory.read_u64(LEGACY_STORE).unwrap(),
            STORED,
            "{path}: legacy store"
        );
        assert_eq!(
            region_bytes(memory, VEX_STORE, 32),
            store_bytes,
            "{path}: VEX store"
        );
    };

    let (mut engine, mut native_cpu, mut native_memory) = fixture(&CODE);
    setup(&mut native_cpu, &mut native_memory);
    let native = engine.run(&mut native_cpu, &mut native_memory, 16);
    assert_eq!(native.exit_reason, ExitReason::Halt);
    check(&native.final_state, &native_memory, "native DBT");

    let (_, mut interpreted_cpu, mut interpreted_memory) = fixture(&CODE);
    setup(&mut interpreted_cpu, &mut interpreted_memory);
    let interpreted =
        crate::cpu::Interpreter::new(interpreted_cpu, &mut interpreted_memory, 16).run();
    assert_eq!(interpreted.exit_reason, ExitReason::Halt);
    assert_eq!(interpreted.final_state, native.final_state);
    check(&interpreted.final_state, &interpreted_memory, "interpreter");

    for base in [LOAD, VEX_STORE, LEGACY_STORE & !7] {
        assert_eq!(
            region_bytes(&native_memory, base, 0x100),
            region_bytes(&interpreted_memory, base, 0x100),
            "RIP-relative data region at {base:#x}"
        );
    }
}

/// The Bink writeback watch runs at DBT block entries too: a guest
/// `call` to the writeback function executes under the DBT, arms at
/// the entry RIP (one-instruction block, so no link target is ever
/// installed for it), returns through the dispatcher loop top, and
/// queues spans for the present planes. A second run over the cached
/// translations queues the same spans again, pinning that block
/// linking cannot skip the watch on warm blocks.
#[test]
fn dbt_bink_writeback_watch_queues_planes_on_return() {
    const FUNC_VA: u64 = 0x1453_2F140;
    const FUNC_REGION: u64 = 0x1453_2F000;
    const CALLER_BASE: u64 = 0x1453_00000;
    const PLAYER: u64 = 0x500000;
    const PLANE0_BUFFER: u64 = 0x600000;
    const PLANE3_BUFFER: u64 = 0x610000;
    const ALLOC: u64 = 0x620000;
    const STACK_BASE: u64 = 0x8000000;

    let mut memory = GuestMemory::new();
    memory
        .map_region(FUNC_REGION, 0x2000, MemoryPermissions::READ_WRITE_EXECUTE)
        .unwrap();
    memory
        .write_bytes(
            FUNC_VA,
            &[
                0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x20, // push rsi/rdi/rbx; sub rsp,0x20
                0x48, 0x83, 0xC4, 0x20, // add rsp,0x20
                0x5B, 0x5F, 0x5E, 0xC3, // pop rbx/rdi/rsi; ret
            ],
        )
        .unwrap();
    assert_eq!(memory.read_u8(FUNC_VA).unwrap(), 0x56);

    let mut caller = vec![0x48, 0xB9];
    caller.extend_from_slice(&PLAYER.to_le_bytes());
    let rel = (i64::try_from(FUNC_VA).unwrap() - i64::try_from(CALLER_BASE + 15).unwrap()) as i32;
    caller.push(0xE8);
    caller.extend_from_slice(&rel.to_le_bytes());
    caller.push(0xF4); // hlt
    memory
        .map_region_with_data(
            CALLER_BASE,
            0x1000,
            MemoryPermissions::READ_WRITE_EXECUTE,
            &caller,
        )
        .unwrap();

    memory
        .map_region(PLAYER, 0x1000, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory.write_u32(PLAYER + 108, 1).unwrap(); // set 1
    let set1 = PLAYER + 112 + 80;
    memory.write_u64(set1, PLANE0_BUFFER).unwrap();
    memory.write_u64(set1 + 8, ALLOC).unwrap();
    memory.write_u64(set1 + 48, PLANE3_BUFFER).unwrap();
    memory.write_u64(set1 + 56, ALLOC).unwrap();
    memory.write_bytes(PLAYER + 408, &[0]).unwrap();
    memory.write_u32(PLAYER + 452, 9).unwrap(); // playing
    for base in [PLANE0_BUFFER, PLANE3_BUFFER, ALLOC] {
        memory
            .map_region(base, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
    }
    memory
        .map_region(STACK_BASE, 0x10000, MemoryPermissions::READ_WRITE)
        .unwrap();

    crate::cpu::force_bink_writeback_watch_enabled_for_test();
    let mut engine = DbtEngine::new(64 * 1024).unwrap();
    let want = vec![
        crate::cpu::BinkPlaneSpan {
            address: PLANE0_BUFFER,
            len: 1,
            pitch: 0,
            plane: 0,
        },
        crate::cpu::BinkPlaneSpan {
            address: PLANE3_BUFFER,
            len: 1,
            pitch: 0,
            plane: 3,
        },
    ];
    for run in 0..2 {
        let _ = crate::cpu::take_bink_writeback_spans();
        let mut cpu = CpuState::new(CALLER_BASE, STACK_BASE + 0x8000);
        let result = engine.run(&mut cpu, &mut memory, 64);
        assert_eq!(result.exit_reason, ExitReason::Halt, "run {run}");
        assert_eq!(
            cpu.get(Register::Rcx),
            PLAYER,
            "run {run}: player argument preserved"
        );
        assert_eq!(
            crate::cpu::take_bink_writeback_spans(),
            want,
            "run {run}: DBT-executed writeback queues present-plane spans"
        );
    }
}

/// DBT store helpers route through the counted `GuestMemory` write
/// entries, so a DBT store to a bound plane inside
/// `with_guest_write_epochs` publishes a guest-write epoch bump at
/// scope exit — the counted-store channel the span drain complements.
#[test]
fn dbt_store_inside_counted_scope_bumps_guest_write_epoch() {
    const PLANE: u64 = 0x11000;
    // mov rax, PLANE; mov dword [rax], 0x11223344; hlt
    let mut code = vec![0x48, 0xB8];
    code.extend_from_slice(&PLANE.to_le_bytes());
    code.extend_from_slice(&[0xC7, 0x00, 0x44, 0x33, 0x22, 0x11, 0xF4]);
    let (mut engine, mut memory) = writable_fixture(&code);
    memory
        .map_region(PLANE, 0x1000, MemoryPermissions::READ_WRITE)
        .unwrap();

    let mut graphics = crate::graphics::GraphicsContext::new();
    let device = graphics.create_device().unwrap();
    let texture = graphics
        .create_committed_texture2d(
            device,
            2,
            2,
            28,
            crate::graphics::ResourceStates::COMMON,
            Some(PLANE),
        )
        .unwrap();
    let graphics = std::sync::Mutex::new(graphics);

    let mut cpu = CpuState::new(ENTRY, 0);
    let result =
        crate::graphics::GraphicsContext::with_guest_write_epochs(&graphics, &mut memory, |m| {
            engine.run(&mut cpu, m, 16)
        });
    assert_eq!(result.exit_reason, ExitReason::Halt);
    assert_eq!(memory.read_u32(PLANE).unwrap(), 0x1122_3344);
    assert_eq!(
        graphics.lock().unwrap().guest_write_epoch(texture),
        Some(1),
        "DBT helper store counts in the guest-write epoch scope"
    );
}

fn checked_watch_line(line: &str) -> String {
    if line.starts_with("[watch-va] ") && line.contains(" kind=") {
        let timed = line.strip_prefix("[watch-va] ms=").unwrap();
        let (ms, rest) = timed.split_once(" thread=").unwrap();
        ms.parse::<u128>().unwrap();
        let (thread, event) = rest.split_once(' ').unwrap();
        assert_eq!(Some(thread), std::thread::current().name());
        format!("[watch-va] {event}")
    } else {
        line.to_owned()
    }
}

#[test]
fn watch_va_fixture() {
    if std::env::var_os("XENORA_WATCH_FIXTURE_CHILD").is_some() {
        let (mut engine, mut cpu, mut memory) = fixture(&[
            0x8b, 0x03, // mov eax,[rbx] (probe)
            0x8b, 0x0b, // mov ecx,[rbx] (inline hit)
            0x89, 0x4b, 0x20, // mov [rbx+32],ecx
            0x8b, 0x43, 0x04, // mov eax,[rbx+4] (outside ranges)
            0xc5, 0xfe, 0x6f, 0x03, // vmovdqu ymm0,[rbx]
            0xc5, 0xfe, 0x7f, 0x43, 0x20, // vmovdqu [rbx+32],ymm0
            0x8b, 0x03, 0xf4, // mov eax,[rbx] (past cap), hlt
        ]);
        let mut data = [0u8; 64];
        for (i, byte) in data[..32].iter_mut().enumerate() {
            *byte = i as u8;
        }
        memory
            .map_region_with_data(0x4000, 64, MemoryPermissions::READ_WRITE, &data)
            .unwrap();
        cpu.set(Register::Rbx, 0x4000);
        engine.set_profiling(true);
        assert_eq!(
            engine.run(&mut cpu, &mut memory, 16).exit_reason,
            ExitReason::Halt
        );
        // Cooperative: one probe, one scalar store, two vector helpers
        // and three inline hits. Direct mode checks all seven transfers.
        let helpers = match std::env::var("XENORA_THREADS").unwrap().as_str() {
            "cooperative" => 4,
            "direct" => 7,
            mode => panic!("unexpected mode {mode}"),
        };
        assert_eq!(engine.profile().guest_memory_helper_calls, helpers);
        let mut copied = [0; 32];
        memory.read_bytes(0x4020, &mut copied).unwrap();
        assert_eq!(copied, data[..32]);
        return;
    }

    for mode in ["cooperative", "direct"] {
        check_watch_va_fixture(mode);
    }
}

fn check_watch_va_fixture(mode: &str) {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "dbt::tests::watch_va_fixture", "--nocapture"])
        .env("XENORA_THREADS", mode)
        .env("XENORA_WATCH_FIXTURE_CHILD", "1")
        .env("XENORA_WATCH_VA", "0x3fff:0x4000,0x4020:0x4020")
        .env("XENORA_WATCH_CAP", "5")
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    eprint!("{stderr}");
    assert!(output.status.success(), "{stderr}");
    let lines: Vec<_> = stderr
        .lines()
        .filter(|s| s.starts_with("[watch-va]"))
        .map(checked_watch_line)
        .collect();
    assert_eq!(
        lines,
        [
            "[watch-va] coverage=dbt-inline,dbt-probe,dbt-helpers interp=covered (including fallback) transfers=successful-only cap=5",
            "[watch-va] pc=0x1000 kind=load size=4 ea=0x4000 bytes=00010203 via=dbt",
            "[watch-va] pc=0x1002 kind=load size=4 ea=0x4000 bytes=00010203 via=dbt",
            "[watch-va] pc=0x1004 kind=store size=4 ea=0x4020 bytes=00010203 via=dbt",
            "[watch-va] pc=0x100a kind=load size=32 ea=0x4000 bytes=000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f via=dbt",
            "[watch-va] pc=0x100e kind=store size=32 ea=0x4020 bytes=000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f via=dbt",
            "[watch-va] cap-reached",
        ]
    );
}

#[test]
fn fallback_histogram_counts_div_and_native_shift_mul() {
    if std::env::var_os("XENORA_DBT_FALLBACK_HIST_CHILD").is_some() {
        assert_eq!(FALLBACK_HISTOGRAM_NAMES[1], "mul_imul");
        assert_eq!(FALLBACK_HISTOGRAM_NAMES[2], "div_idiv");
        assert_eq!(FALLBACK_HISTOGRAM_NAMES[3], "shift_rotate");
        // DIV still runs through the shared semantics: one fallback,
        // counted in the div_idiv class.
        let (mut engine, mut cpu, mut memory) = fixture(&[
            0xB8, 0x2A, 0, 0, 0, // mov eax, 42
            0x31, 0xD2, // xor edx, edx
            0xB9, 3, 0, 0, 0, // mov ecx, 3
            0xF7, 0xF1, // div ecx
            0xF4,
        ]);
        assert_eq!(
            engine.run(&mut cpu, &mut memory, 16).exit_reason,
            ExitReason::Halt
        );
        assert_eq!(engine.metrics.interpreter_fallbacks, 1);
        let div_hist = engine.fallback_histogram_snapshot();
        assert_eq!(div_hist[2], 1);
        // SHL by immediate is native now: no fallback and no
        // shift_rotate histogram count.
        let (mut engine, mut cpu, mut memory) = fixture(&[
            0xB8, 1, 0, 0, 0, // mov eax, 1
            0xC1, 0xE0, 3, // shl eax, 3
            0xF4,
        ]);
        assert_eq!(
            engine.run(&mut cpu, &mut memory, 16).exit_reason,
            ExitReason::Halt
        );
        assert_eq!(engine.metrics.interpreter_fallbacks, 0);
        let shift_hist = engine.fallback_histogram_snapshot();
        assert_eq!(shift_hist[3], 0);
        // MUL is native now: no fallback and no mul_imul histogram count.
        let (mut engine, mut cpu, mut memory) = fixture(&[
            0xB8, 3, 0, 0, 0, // mov eax, 3
            0xB9, 4, 0, 0, 0, // mov ecx, 4
            0xF7, 0xE1, // mul ecx
            0xF4,
        ]);
        assert_eq!(
            engine.run(&mut cpu, &mut memory, 16).exit_reason,
            ExitReason::Halt
        );
        assert_eq!(engine.metrics.interpreter_fallbacks, 0);
        let mul_hist = engine.fallback_histogram_snapshot();
        assert_eq!(mul_hist[1], 0);
        eprintln!(
            "[fallback-hist] div={} shift={} mul={}",
            div_hist[2], shift_hist[3], mul_hist[1]
        );
        return;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "dbt::tests::fallback_histogram_counts_div_and_native_shift_mul",
            "--nocapture",
        ])
        .env("XENORA_DBT_FALLBACK_HIST_CHILD", "1")
        .env("XENORA_DBT_FALLBACK_HIST", "1")
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    eprint!("{stderr}");
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains("[fallback-hist] div=1 shift=0 mul=0"),
        "{stderr}"
    );
}

#[test]
fn watch_va_interpreter_and_fallback() {
    if std::env::var_os("XENORA_WATCH_INTERP_CHILD").is_some() {
        // Split both operands across mappings. The final load faults
        // after two mapped bytes and must not produce a partial event.
        let (_, mut cpu, mut memory) = fixture(&[
            0x8b, 0x03, // mov eax,[rbx]
            0x89, 0x43, 0x04, // mov [rbx+4],eax
            0x8b, 0x43, 0x06, // mov eax,[rbx+6]
        ]);
        for (i, pair) in [[1, 2], [3, 4], [0, 0], [0, 0]].iter().enumerate() {
            memory
                .map_region_with_data(
                    0x4000 + 2 * i as u64,
                    2,
                    MemoryPermissions::READ_WRITE,
                    pair,
                )
                .unwrap();
        }
        cpu.set(Register::Rbx, 0x4000);
        let outcome = crate::cpu::Interpreter::new(cpu, &mut memory, 8).run();
        assert!(matches!(outcome.exit_reason, ExitReason::MemoryFault(_)));
        // Host reads after the error must not inherit the faulting PC.
        assert_eq!(memory.read_u32(0x4004).unwrap(), 0x04030201);

        let (mut engine, mut cpu, mut memory) = fixture(&[
            0x8b, 0x03, // native mov eax,[rbx]
            0xa5, // fallback movsd
            0xf0, 0x83, 0x43, 0x04,
            0x01, // native lock add dword [rbx+4],1 (locked-RMW CAS path)
            0x8b, 0x43, 0x04, // native load past cap
            0xf4,
        ]);
        memory
            .map_region_with_data(
                0x4000,
                8,
                MemoryPermissions::READ_WRITE,
                &[5, 6, 7, 8, 0, 0, 0, 0],
            )
            .unwrap();
        cpu.set(Register::Rbx, 0x4000);
        cpu.set(Register::Rsi, 0x4000);
        cpu.set(Register::Rdi, 0x4004);
        let outcome = engine.run(&mut cpu, &mut memory, 16);
        assert_eq!(outcome.exit_reason, ExitReason::Halt);
        assert_eq!(engine.metrics.interpreter_fallbacks, 1);
        assert_eq!(cpu.get(Register::Rax), 0x08070606);
        return;
    }

    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "dbt::tests::watch_va_interpreter_and_fallback",
            "--nocapture",
        ])
        .env("XENORA_WATCH_INTERP_CHILD", "1")
        .env("XENORA_WATCH_VA", "0x4000:0x400f")
        .env("XENORA_WATCH_CAP", "7")
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    eprint!("{stderr}");
    assert!(output.status.success(), "{stderr}");
    let lines: Vec<_> = stderr
        .lines()
        .filter(|s| s.starts_with("[watch-va]"))
        .map(checked_watch_line)
        .collect();
    assert_eq!(
        lines,
        [
            "[watch-va] coverage=dbt-inline,dbt-probe,dbt-helpers interp=covered (including fallback) transfers=successful-only cap=7",
            "[watch-va] pc=0x1000 kind=load size=4 ea=0x4000 bytes=01020304 via=interp",
            "[watch-va] pc=0x1002 kind=store size=4 ea=0x4004 bytes=01020304 via=interp",
            "[watch-va] pc=0x1000 kind=load size=4 ea=0x4000 bytes=05060708 via=dbt",
            "[watch-va] pc=0x1002 kind=load size=4 ea=0x4000 bytes=05060708 via=interp",
            "[watch-va] pc=0x1002 kind=store size=4 ea=0x4004 bytes=05060708 via=interp",
            "[watch-va] pc=0x1003 kind=load size=4 ea=0x4004 bytes=05060708 via=dbt",
            "[watch-va] pc=0x1003 kind=store size=4 ea=0x4004 bytes=06060708 via=dbt",
            "[watch-va] cap-reached",
        ]
    );
}

/// `mov ecx,3; L: call sub; sub ecx,1; jnz L; hlt; sub: add eax,1; ret`
/// at ENTRY, with a stack mapped for the calls.
fn watch_pc_fixture() -> (DbtEngine, CpuState, GuestMemory) {
    let code = [
        0xB9, 0x03, 0x00, 0x00, 0x00, // mov ecx, 3
        0xE8, 0x06, 0x00, 0x00, 0x00, // call sub (ENTRY+0x10)
        0x83, 0xE9, 0x01, // sub ecx, 1
        0x75, 0xF6, // jnz call site
        0xF4, // hlt
        0x83, 0xC0, 0x01, // sub: add eax, 1
        0xC3, // ret
    ];
    let (engine, mut cpu, mut memory) = fixture(&code);
    memory
        .map_region_with_data(
            0x8000,
            0x1000,
            MemoryPermissions::READ_WRITE,
            &[0u8; 0x1000],
        )
        .unwrap();
    cpu.set(Register::Rsp, 0x8800);
    (engine, cpu, memory)
}

#[test]
fn watch_pc_dbt_block_entries_and_dedup() {
    if std::env::var_os("XENORA_WATCH_PC_CHILD").is_some() {
        let (mut engine, mut cpu, mut memory) = watch_pc_fixture();
        assert_eq!(
            engine.run(&mut cpu, &mut memory, 64).exit_reason,
            ExitReason::Halt
        );
        assert_eq!(cpu.get(Register::Rax), 3);
        assert_eq!(cpu.get(Register::Rcx), 0);
        return;
    }

    // Block entries for the fixture above, in execution order: the
    // entry block, the subroutine (re-entered per call), the loop
    // tail, the call site, and finally the halt block.
    let entries = [
        "0x1000", "0x1010", "0x100a", "0x1005", "0x1010", "0x100a", "0x1005", "0x1010", "0x100a",
        "0x100f",
    ];
    let pc_lines = |pcs: &[&str]| {
        pcs.iter()
            .map(|pc| format!("[watch-pc] pc={pc} via=dbt"))
            .collect::<Vec<_>>()
    };
    let unique: Vec<&str> = ["0x1000", "0x1010", "0x100a", "0x1005", "0x100f"].to_vec();
    let cases: Vec<(&str, Option<&str>, Vec<String>)> = vec![
            (
                "100",
                None,
                std::iter::once("[watch-pc] coverage=dbt=block-entry interp=per-instruction fallback-inside-dbt=block-entry-only mid-block-dbt=uncovered cap=100 dedup=off".to_string())
                    .chain(pc_lines(&entries))
                    .collect(),
            ),
            (
                "100",
                Some("1"),
                std::iter::once("[watch-pc] coverage=dbt=block-entry interp=per-instruction fallback-inside-dbt=block-entry-only mid-block-dbt=uncovered cap=100 dedup=on".to_string())
                    .chain(pc_lines(&unique))
                    .collect(),
            ),
            (
                "5",
                Some("1"),
                std::iter::once("[watch-pc] coverage=dbt=block-entry interp=per-instruction fallback-inside-dbt=block-entry-only mid-block-dbt=uncovered cap=5 dedup=on".to_string())
                    .chain(pc_lines(&unique))
                    .chain(std::iter::once("[watch-pc] cap-reached suppressed=5".to_string()))
                    .collect(),
            ),
        ];
    for (cap, dedup, want) in cases {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "dbt::tests::watch_pc_dbt_block_entries_and_dedup",
                "--nocapture",
            ])
            .env("XENORA_WATCH_PC_CHILD", "1")
            .env("XENORA_WATCH_PC", "0x1000:0x1013")
            .env("XENORA_WATCH_CAP", cap)
            .env_remove("XENORA_WATCH_VA")
            .env_remove("XENORA_WATCH_PC_DEDUP");
        if let Some(dedup) = dedup {
            command.env("XENORA_WATCH_PC_DEDUP", dedup);
        }
        let output = command.output().unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        eprint!("{stderr}");
        assert!(output.status.success(), "{stderr}");
        let lines: Vec<&str> = stderr
            .lines()
            .filter(|s| s.starts_with("[watch-pc]"))
            .collect();
        assert_eq!(lines, want.iter().map(String::as_str).collect::<Vec<_>>());
    }
}

#[test]
fn watch_pc_interpreter_instructions() {
    if std::env::var_os("XENORA_WATCH_PC_INTERP_CHILD").is_some() {
        let (_, cpu, mut memory) = watch_pc_fixture();
        let outcome = crate::cpu::Interpreter::new(cpu, &mut memory, 64).run();
        assert_eq!(outcome.exit_reason, ExitReason::Halt);
        assert_eq!(outcome.final_state.get(Register::Rax), 3);
        return;
    }

    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "dbt::tests::watch_pc_interpreter_instructions",
            "--nocapture",
        ])
        .env("XENORA_WATCH_PC_INTERP_CHILD", "1")
        .env("XENORA_WATCH_PC", "0x1010:0x1013,0x1000:0x100f")
        .env("XENORA_WATCH_CAP", "100")
        .env_remove("XENORA_WATCH_VA")
        .env_remove("XENORA_WATCH_PC_DEDUP")
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    eprint!("{stderr}");
    assert!(output.status.success(), "{stderr}");
    let lines: Vec<_> = stderr
        .lines()
        .filter(|s| s.starts_with("[watch-pc]"))
        .collect();
    let mut want = vec!["[watch-pc] coverage=dbt=block-entry interp=per-instruction fallback-inside-dbt=block-entry-only mid-block-dbt=uncovered cap=100 dedup=off".to_string()];
    for pc in [
        "0x1000", "0x1005", "0x1010", "0x1013", "0x100a", "0x100d", "0x1005", "0x1010", "0x1013",
        "0x100a", "0x100d", "0x1005", "0x1010", "0x1013", "0x100a", "0x100d", "0x100f",
    ] {
        want.push(format!("[watch-pc] pc={pc} via=interp"));
    }
    assert_eq!(lines, want.iter().map(String::as_str).collect::<Vec<_>>());
}

#[test]
fn watch_pc_shared_cap_with_va() {
    if std::env::var_os("XENORA_WATCH_PC_SHARED_CHILD").is_some() {
        // mov ecx,3; L: mov eax,[rbx]; sub ecx,1; jnz L;
        // mov edx,[rbx]; hlt
        let (mut engine, mut cpu, mut memory) = fixture(&[
            0xB9, 0x03, 0x00, 0x00, 0x00, 0x8B, 0x03, 0x83, 0xE9, 0x01, 0x75, 0xF9, 0x8B, 0x13,
            0xF4,
        ]);
        memory
            .map_region_with_data(0x4000, 4, MemoryPermissions::READ_WRITE, &[1, 2, 3, 4])
            .unwrap();
        cpu.set(Register::Rbx, 0x4000);
        assert_eq!(
            engine.run(&mut cpu, &mut memory, 64).exit_reason,
            ExitReason::Halt
        );
        assert_eq!(cpu.get(Register::Rdx), 0x0403_0201);
        return;
    }

    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "dbt::tests::watch_pc_shared_cap_with_va",
            "--nocapture",
        ])
        .env("XENORA_WATCH_PC_SHARED_CHILD", "1")
        .env("XENORA_WATCH_VA", "0x4000:0x4003")
        .env("XENORA_WATCH_PC", "0x1000:0x100e")
        .env("XENORA_WATCH_CAP", "7")
        .env_remove("XENORA_WATCH_PC_DEDUP")
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    eprint!("{stderr}");
    assert!(output.status.success(), "{stderr}");
    // One shared budget of 7: three block entries before the loop
    // block, three loads and the final block entry spend it; the
    // load in that last block is then suppressed, and exactly one
    // cap-reached marker (either prefix) is printed in total.
    assert_eq!(stderr.matches("cap-reached").count(), 1, "{stderr}");
    let lines: Vec<_> = stderr
        .lines()
        .filter(|s| s.starts_with("[watch-va]") || s.starts_with("[watch-pc]"))
        .map(checked_watch_line)
        .collect();
    assert_eq!(
        lines,
        [
            "[watch-va] coverage=dbt-inline,dbt-probe,dbt-helpers interp=covered (including fallback) transfers=successful-only cap=7",
            "[watch-pc] coverage=dbt=block-entry interp=per-instruction fallback-inside-dbt=block-entry-only mid-block-dbt=uncovered cap=7 dedup=off",
            "[watch-pc] pc=0x1000 via=dbt",
            // The loop-body loads are forced to the shared semantics, so
            // their EA events keep the existing fallback `via=interp`
            // label while their PCs stay at DBT block-entry granularity.
            "[watch-va] pc=0x1005 kind=load size=4 ea=0x4000 bytes=01020304 via=interp",
            "[watch-pc] pc=0x1005 via=dbt",
            "[watch-va] pc=0x1005 kind=load size=4 ea=0x4000 bytes=01020304 via=interp",
            "[watch-pc] pc=0x1005 via=dbt",
            "[watch-va] pc=0x1005 kind=load size=4 ea=0x4000 bytes=01020304 via=interp",
            "[watch-pc] pc=0x100c via=dbt",
            "[watch-pc] cap-reached",
        ]
    );
}

/// The waiter trace is emitted into the instruction stream, so it counts a
/// mid-block instruction exactly once per execution. The block-entry watch
/// on the same RIP stays at zero: once blocks are linked (or simply because
/// the RIP is mid-block) it is a lower bound, not a count.
#[test]
fn wait_trace_counts_mid_block_instructions_behind_links() {
    if std::env::var_os("XENORA_WAIT_TRACE_CHILD").is_some() {
        // mov ecx,3; L: sub ecx,1; jnz L; hlt  (the loop body runs 3 times)
        let (mut engine, mut cpu, mut memory) = fixture(&[
            0xB9, 0x03, 0x00, 0x00, 0x00, // 1000: mov ecx, 3
            0x83, 0xE9, 0x01, // 1005: sub ecx, 1
            0x75, 0xFB, // 1008: jnz 1005
            0xF4, // 100a: hlt
        ]);
        assert_eq!(
            engine.run(&mut cpu, &mut memory, 64).exit_reason,
            ExitReason::Halt
        );
        assert_eq!(cpu.get(Register::Rcx), 0);
        return;
    }

    for spec in ["0x1008", "0x1007:0x1009"] {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "dbt::tests::wait_trace_counts_mid_block_instructions_behind_links",
                "--nocapture",
            ])
            .env("XENORA_WAIT_TRACE_CHILD", "1")
            .env("XENORA_WAIT_TRACE_RIP", spec)
            .env("XENORA_WAIT_TRACE_MAX", "16")
            .env("XENORA_WATCH_RIPS", "0x1008")
            .env_remove("XENORA_WATCH_PC")
            .env_remove("XENORA_WATCH_VA")
            .output()
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        eprint!("{stderr}");
        assert!(output.status.success(), "{stderr}");
        assert_eq!(
            stderr
                .lines()
                .filter(|line| line.starts_with("[wait-trace] rip="))
                .count(),
            3,
            "spec {spec}: {stderr}"
        );
        assert!(!stderr.contains("[watch-rip] rip=0x1008"), "{stderr}");
    }
}

#[test]
fn watch_pc_unset_env_silent() {
    if std::env::var_os("XENORA_WATCH_PC_UNSET_CHILD").is_some() {
        let (mut engine, mut cpu, mut memory) = watch_pc_fixture();
        assert_eq!(
            engine.run(&mut cpu, &mut memory, 64).exit_reason,
            ExitReason::Halt
        );
        let (_, cpu, mut memory) = watch_pc_fixture();
        let outcome = crate::cpu::Interpreter::new(cpu, &mut memory, 64).run();
        assert_eq!(outcome.exit_reason, ExitReason::Halt);
        return;
    }

    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "dbt::tests::watch_pc_unset_env_silent",
            "--nocapture",
        ])
        .env("XENORA_WATCH_PC_UNSET_CHILD", "1")
        .env_remove("XENORA_WATCH_VA")
        .env_remove("XENORA_WATCH_PC")
        .env_remove("XENORA_WATCH_PC_DEDUP")
        .env_remove("XENORA_WATCH_CAP")
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    eprint!("{stderr}");
    assert!(output.status.success(), "{stderr}");
    assert!(
        !stderr
            .lines()
            .any(|s| s.starts_with("[watch-pc]") || s.starts_with("[watch-va]")),
        "unset watch env must be silent:\n{stderr}"
    );
}

/// The slice-start hook snapshot (`BlockEntryHooks`) must keep the
/// block-entry hooks firing at the same RIPs as the former per-block
/// env/atomic reads: with `XENORA_BINK_WRITEBACK_WATCH=0` and an unset
/// `XENORA_PREDICATE_TRACE`, the latched Bink and predicate gates
/// snapshot as disabled. Runs in a child process so the process-wide
/// env latches start unset and the child env alone decides the capture.
#[test]
fn dbt_hook_snapshot_gates_block_entry_hooks() {
    if std::env::var_os("XENORA_HOOK_SNAPSHOT_CHILD").is_some() {
        let hooks = BlockEntryHooks::capture();
        assert!(
            !hooks.bink_writeback_watch,
            "XENORA_BINK_WRITEBACK_WATCH=0 must disarm the snapshot"
        );
        assert!(
            !hooks.predicate_trace,
            "unset XENORA_PREDICATE_TRACE must leave the snapshot disarmed"
        );
        return;
    }

    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "dbt::tests::dbt_hook_snapshot_gates_block_entry_hooks",
            "--nocapture",
        ])
        .env("XENORA_HOOK_SNAPSHOT_CHILD", "1")
        .env("XENORA_BINK_WRITEBACK_WATCH", "0")
        .env_remove("XENORA_PREDICATE_TRACE")
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    eprint!("{stderr}");
    assert!(output.status.success(), "{stderr}");
}

// Suspect guest loop shapes behind the node 0xb8d56eb tail stall:
// (a) cmpq imm8 against an incq counter after a decb, (b) an incq
// zeroing loop whose ZF alone steers the jne, and (c) a locked
// xadd/decw sequence whose CF must survive decl. Each shape runs the
// same bytes on the interpreter and on fresh DBT engines with linking
// off and on; Outcome compares exit, every register and flag in the
// final state, and the data+stack bytes. Encodings were checked
// against clang -target x86_64 (llvm-mc equivalent) output.

fn suspect_memory(code: &[u8]) -> GuestMemory {
    let mut memory = link_memory(code, MemoryPermissions::READ_EXECUTE);
    // Non-zero fill so zeroing stores (shape b) are observable.
    memory
        .write_bytes(LINK_STACK_TOP - 0x1000, &[0xA5u8; 0x1000])
        .unwrap();
    memory
}

fn suspect_agree(
    code: &[u8],
    cpu: &CpuState,
    budget: usize,
    setup: &dyn Fn(&mut GuestMemory),
    label: &str,
) {
    let mut interp_memory = suspect_memory(code);
    setup(&mut interp_memory);
    let expected = outcome(
        crate::cpu::Interpreter::new(cpu.clone(), &mut interp_memory, budget).run(),
        &interp_memory,
    );
    for linking in [false, true] {
        let mut memory = suspect_memory(code);
        setup(&mut memory);
        let mut engine = DbtEngine::new(256 * 1024).unwrap();
        engine.set_block_linking(linking);
        let mut translated = cpu.clone();
        let actual = outcome(engine.run(&mut translated, &mut memory, budget), &memory);
        assert_eq!(
            actual, expected,
            "{label} linking={linking} budget={budget} code={code:02x?} initial={cpu:?}"
        );
    }
}

// (a) L: mov al, [rsi+r8]; dec al; mov [rdi+r8], al; inc r8;
//     cmp r8, imm8; jne L; hlt. 19 bytes per iteration.
fn suspect_shape_a(imm8: u8) -> Vec<u8> {
    vec![
        0x42, 0x8A, 0x04, 0x06, // mov al, [rsi + r8]
        0xFE, 0xC8, // dec al
        0x42, 0x88, 0x04, 0x07, // mov [rdi + r8], al
        0x49, 0xFF, 0xC0, // inc r8
        0x49, 0x83, 0xF8, imm8, // cmp r8, imm8 (sign-extended)
        0x75, 0xED, // jne L (-19)
        0xF4,
    ]
}

fn suspect_shape_a_cpu(r8: u64, rsi: u64, rdi: u64) -> CpuState {
    let mut cpu = link_cpu();
    cpu.set(Register::R8, r8);
    cpu.set(Register::Rsi, rsi);
    cpu.set(Register::Rdi, rdi);
    cpu.flags = RFlags {
        cf: true,
        pf: true,
        af: true,
        zf: false,
        sf: true,
        of: true,
    };
    cpu
}

#[test]
fn suspect_loop_a_byte_transform_cmp_imm8_cases() {
    let edge_bytes: &[u8] = &[0x00, 0x01, 0x7F, 0x80, 0xFF, 0x41, 0xFE, 0x02];
    let setup = |memory: &mut GuestMemory| {
        memory.write_bytes(LINK_DATA, edge_bytes).unwrap();
    };
    // Exact-boundary trip counts against cmp imm8 = 8 (do-while).
    for (label, start) in [("a trips=1", 7u64), ("a trips=5", 3), ("a trips=8", 0)] {
        let cpu = suspect_shape_a_cpu(start, LINK_DATA, LINK_DATA + 0x20);
        suspect_agree(&suspect_shape_a(8), &cpu, 4096, &setup, label);
    }
    // trips=0 in a do-while: start == bound still executes the body
    // once per iteration; compare the partial state at a fixed budget
    // (4 full iterations plus load/dec/store of the fifth) instead of
    // demanding a halt the guest shape cannot reach promptly.
    let cpu = suspect_shape_a_cpu(8, LINK_DATA, LINK_DATA + 0x20);
    suspect_agree(&suspect_shape_a(8), &cpu, 23, &setup, "a trips=0 do-while");
    // Wrap: imm8 = -1 sign-extends to u64::MAX. Starting at MAX-2, the
    // [reg+r8] addresses wrap to LINK_DATA+0/+1 and the second inc
    // lands exactly on the bound. A zero-extended imm (255) never
    // compares equal here until it wraps through 0.
    let cpu = suspect_shape_a_cpu(u64::MAX - 2, LINK_DATA + 2, LINK_DATA + 0x22);
    suspect_agree(
        &suspect_shape_a(0xFF),
        &cpu,
        4096,
        &setup,
        "a imm=-1 wrap trips=2",
    );
    // imm8 = -128 (0x80) is the sign-extension edge: one trip from
    // bound-1, effective addresses wrap below the stack pointers.
    let stack_base = LINK_STACK_TOP - 0x1000;
    let cpu = suspect_shape_a_cpu((-128i64 as u64) - 1, stack_base + 0x100, stack_base + 0x180);
    suspect_agree(
        &suspect_shape_a(0x80),
        &cpu,
        4096,
        &|_memory: &mut GuestMemory| {},
        "a imm=-128 trips=1",
    );
    // Largest positive imm8, one exact trip.
    let cpu = suspect_shape_a_cpu(126, stack_base + 0x200, stack_base + 0x280);
    suspect_agree(
        &suspect_shape_a(127),
        &cpu,
        4096,
        &|_memory: &mut GuestMemory| {},
        "a imm=127 trips=1",
    );
}

#[test]
fn suspect_loop_a_every_budget_flags() {
    // 4 trips * 5 instructions + hlt = 21 retired; budgets past the
    // halt expose the same final state. Input bytes at the first
    // offsets are dec-edges (0x00 wraps to 0xFF with OF, 0x80 -> 0x7F
    // with OF), so a budget cut right after dec/inc must still show
    // CF preserved from the initial state until cmp overwrites it.
    let setup = |memory: &mut GuestMemory| {
        memory
            .write_bytes(LINK_DATA + 4, &[0x00, 0x80, 0x01, 0x7F])
            .unwrap();
    };
    let code = suspect_shape_a(8);
    let cpu = suspect_shape_a_cpu(4, LINK_DATA, LINK_DATA + 0x20);
    for budget in 1..=22 {
        suspect_agree(&code, &cpu, budget, &setup, "a every-budget");
    }
}

// (b) mov rax, -N; L: movb $0, [rsp+rax+disp8]; inc rax; jne L; hlt.
fn suspect_shape_b(n: i32, disp8: i8) -> Vec<u8> {
    let mut code = vec![0x48, 0xC7, 0xC0]; // mov rax, sign-extended imm32
    code.extend_from_slice(&(-n).to_le_bytes());
    code.extend_from_slice(&[
        0xC6,
        0x44,
        0x04,
        disp8 as u8,
        0x00, // mov byte [rsp + rax + disp], 0
        0x48,
        0xFF,
        0xC0, // inc rax
        0x75,
        0xF6, // jne L (-10)
        0xF4,
    ]);
    code
}

fn suspect_shape_b_cpu(initial_cf: bool) -> CpuState {
    let mut cpu = link_cpu();
    // Zeroing ends at rsp+disp-1; keep the whole span (including the
    // forward walk of the trips=0 case) inside the mapped stack.
    cpu.set(Register::Rsp, LINK_STACK_TOP - 0x100);
    cpu.flags = RFlags {
        cf: initial_cf,
        pf: true,
        af: true,
        zf: false,
        sf: true,
        of: true,
    };
    cpu
}

#[test]
fn suspect_loop_b_zeroing_inc_jne_cases() {
    let noop = |_memory: &mut GuestMemory| {};
    // CF starts clear: the terminating inc (-1 -> 0) carries out of
    // bit 63 on the host, so a dec/inc lowering that let host C leak
    // into guest CF would halt with CF=1 instead of 0.
    for (label, n) in [
        ("b trips=1 wrap-to-zero", 1i32),
        ("b trips=5", 5),
        ("b trips=16", 16),
    ] {
        let cpu = suspect_shape_b_cpu(false);
        suspect_agree(&suspect_shape_b(n, 0x40), &cpu, 4096, &noop, label);
    }
    // CF starts set and inc must preserve it to the halt.
    let cpu = suspect_shape_b_cpu(true);
    suspect_agree(
        &suspect_shape_b(3, 0x40),
        &cpu,
        4096,
        &noop,
        "b cf-preserved trips=3",
    );
    // Negative disp8 form.
    let cpu = suspect_shape_b_cpu(false);
    suspect_agree(
        &suspect_shape_b(3, -0x10),
        &cpu,
        4096,
        &noop,
        "b disp=-16 trips=3",
    );
    // trips=0 for this do-while: rax=0, inc -> 1, jne always taken.
    // Compare partial state after mov + 3 iterations + 1 store;
    // the stores walk forward from rsp+0x40 inside the stack region.
    let cpu = suspect_shape_b_cpu(false);
    suspect_agree(
        &suspect_shape_b(0, 0x40),
        &cpu,
        11,
        &noop,
        "b trips=0 do-while",
    );
}

#[test]
fn suspect_loop_b_every_budget_flags() {
    // mov + 3 * (store, inc, jne) + hlt = 11 retired instructions.
    // A cut after each inc must show ZF steering the jne and CF
    // still clear (only the final inc produces host carry-out).
    let code = suspect_shape_b(3, 0x40);
    let cpu = suspect_shape_b_cpu(false);
    let noop = |_memory: &mut GuestMemory| {};
    for budget in 1..=12 {
        suspect_agree(&code, &cpu, budget, &noop, "b every-budget");
    }
}

// (c) L: lock xaddl [rdi], eax; add eax, -4; lock decw [rdi+4];
//     decl ecx; jne L; hlt.
const SUSPECT_SHAPE_C: [u8; 17] = [
    0xF0, 0x0F, 0xC1, 0x07, // lock xadd [rdi], eax
    0x83, 0xC0, 0xFC, // add eax, -4
    0x66, 0xF0, 0xFF, 0x4F, 0x04, // lock decw [rdi + 4]
    0xFF, 0xC9, // dec ecx
    0x75, 0xF0, // jne L (-16)
    0xF4,
];

fn suspect_shape_c_cpu(trips_ecx: u32, eax: u32) -> CpuState {
    let mut cpu = link_cpu();
    cpu.set(Register::Rdi, LINK_DATA);
    cpu.set(Register::Rcx, u64::from(trips_ecx));
    cpu.set(Register::Rax, u64::from(eax));
    cpu.flags = RFlags {
        cf: false,
        pf: true,
        af: true,
        zf: false,
        sf: true,
        of: true,
    };
    cpu
}

fn suspect_shape_c_setup(mem_dword: u32, mem_word: u16) -> impl Fn(&mut GuestMemory) {
    move |memory: &mut GuestMemory| {
        memory.write_u32(LINK_DATA, mem_dword).unwrap();
        memory.write_u16(LINK_DATA + 4, mem_word).unwrap();
    }
}

#[test]
fn suspect_loop_c_locked_rmw_cases() {
    // trips=1, no borrow: add sets CF=0; both decs must leave it 0.
    let cpu = suspect_shape_c_cpu(1, 12);
    suspect_agree(
        &SUSPECT_SHAPE_C,
        &cpu,
        4096,
        &suspect_shape_c_setup(100, 10),
        "c trips=1",
    );
    // trips=1, add borrows (2-4): CF=1 from add must survive
    // lock decw (1 -> 0) and decl (1 -> 0) to the halt.
    let cpu = suspect_shape_c_cpu(1, 7);
    suspect_agree(
        &SUSPECT_SHAPE_C,
        &cpu,
        4096,
        &suspect_shape_c_setup(2, 1),
        "c trips=1 add-borrow cf-survives",
    );
    // Exact-boundary multi-trip run.
    let cpu = suspect_shape_c_cpu(5, 24);
    suspect_agree(
        &SUSPECT_SHAPE_C,
        &cpu,
        4096,
        &suspect_shape_c_setup(100, 10),
        "c trips=5",
    );
    // Wrap: xadd operand goes negative (u32 FFFFFFFE...) and the
    // memory dword wraps 3 + 0xFFFFFFFE = 1, then 1 + 0xFFFFFFFF = 0.
    let cpu = suspect_shape_c_cpu(3, 1);
    suspect_agree(
        &SUSPECT_SHAPE_C,
        &cpu,
        4096,
        &suspect_shape_c_setup(2, 3),
        "c trips=3 wrap",
    );
    // trips=0: decl wraps ecx 0 -> 0xFFFFFFFF (32-bit, zero-extended),
    // jne-loop is unbounded; compare at a fixed budget (2 full
    // iterations plus xadd/add/decw of the third).
    let cpu = suspect_shape_c_cpu(0, 20);
    suspect_agree(
        &SUSPECT_SHAPE_C,
        &cpu,
        13,
        &suspect_shape_c_setup(50, 10),
        "c trips=0 decl-wrap",
    );
}

#[test]
fn suspect_loop_c_every_budget_flags() {
    // 3 trips * 5 instructions + hlt = 16 retired. Every cut sits
    // after some prefix of xadd/add/decw/decl, so the flags each
    // locked step leaves (and the CF both decs must preserve from
    // the borrowing add) are compared, not just the halt state.
    let cpu = suspect_shape_c_cpu(3, 1);
    let setup = suspect_shape_c_setup(2, 3);
    for budget in 1..=17 {
        suspect_agree(&SUSPECT_SHAPE_C, &cpu, budget, &setup, "c every-budget");
    }
}

#[test]
fn suspect_loop_d_cmpxchgq_retry_loop() {
    // The guest wake-helper retry shape as a loop (0x140006335):
    //   L: mov rax, r9
    //      lock cmpxchgq r11, [rcx]
    //      cmpq %rax, %r9
    //      je done
    //      mov r9, rax
    //      inc r11
    //      jmp L
    //   done: hlt
    // Iteration 1 misses (stale expected), adopts the exchanged
    // word; iteration 2 hits. With linking on, iteration 2 takes
    // the inline CASAL path inside the chained native call; with
    // linking off every iteration takes the helper. Both must
    // agree with the interpreter on full final state + memory at
    // every budget, cutting between CAS/cmp/je boundaries.
    const CODE: [u8; 22] = [
        0x4C, 0x89, 0xC8, // L: mov rax, r9
        0xF0, 0x4C, 0x0F, 0xB1, 0x19, // lock cmpxchgq r11, [rcx]
        0x49, 0x39, 0xC1, // cmpq %rax, %r9
        0x74, 0x08, // je done
        0x49, 0x89, 0xC1, // mov r9, rax
        0x49, 0xFF, 0xC3, // inc r11
        0xEB, 0xEB, // jmp L (-21)
        0xF4, // done: hlt
    ];
    let mut cpu = link_cpu();
    cpu.set(Register::Rcx, LINK_DATA);
    cpu.set(Register::R9, 0x0FF0);
    cpu.set(Register::R11, 0x0FF1);
    let setup = |memory: &mut GuestMemory| {
        memory.write_u64(LINK_DATA, 0x1000).unwrap();
    };
    // Full run: miss then hit; word ends at the second desired
    // value, RAX still holds the exchanged word from iteration 1.
    suspect_agree(&CODE, &cpu, 4096, &setup, "d full");
    // 12 retired to halt: every budget cut compares full state.
    for budget in 1..=13 {
        suspect_agree(&CODE, &cpu, budget, &setup, "d every-budget");
    }
}

#[test]
fn engines_sharing_arenas_reuse_each_others_translations() {
    // Two per-guest-thread engines over one code arena, link arena and
    // block cache: a block translated by the first is executed by the
    // second without retranslating (same published code pointer).
    let code = [0xB8, 0x01, 0x00, 0x00, 0x00, 0xF4]; // mov eax, 1; hlt
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(ENTRY, code.len(), MemoryPermissions::READ_EXECUTE, &code)
        .unwrap();
    let mut first = DbtEngine::new(64 * 1024).unwrap();
    let mut second = first.sibling();
    let published = first
        .select_block(ENTRY, &memory, MAX_BLOCK_INSTRUCTIONS)
        .unwrap()
        .code;
    let second_code = second
        .select_block(ENTRY, &memory, MAX_BLOCK_INSTRUCTIONS)
        .unwrap()
        .code;
    assert_eq!(
        second_code, published,
        "the second engine must reuse the first engine's published translation"
    );
    let mut cpu = CpuState::new(ENTRY, 0);
    let result = second.run(&mut cpu, &mut memory, 8);
    assert_eq!(result.exit_reason, ExitReason::Halt);
    assert_eq!(cpu.get(Register::Rax), 1);
}

#[test]
fn a_sibling_epoch_advance_reverifies_shared_translations() {
    // The shared block cache stamps each entry with the verifying engine's
    // epoch. With private epoch counters two engines would produce the same
    // numbers by coincidence and each would trust the other's verification
    // of possibly stale code; the shared counter makes the two engines'
    // epochs distinct and lets an engine notice a sibling's advance.
    let code = [0xB8, 0x01, 0x00, 0x00, 0x00, 0xF4]; // mov eax, 1; hlt
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(
            ENTRY,
            code.len(),
            MemoryPermissions::READ_WRITE_EXECUTE,
            &code,
        )
        .unwrap();
    let mut first = DbtEngine::new(64 * 1024).unwrap();
    let mut second = first.sibling();
    // A slice boundary gives each engine a live epoch, as in `run`.
    first.advance_epoch();
    second.advance_epoch();
    assert_ne!(
        first.epoch, second.epoch,
        "sibling epochs must come from one counter, never collide"
    );
    // First publishes a translation under its epoch.
    let published = first
        .select_block(ENTRY, &memory, MAX_BLOCK_INSTRUCTIONS)
        .unwrap()
        .code;
    // Second rewrites the guest bytes and advances (a code-page store does
    // both in the dispatcher): the shared entry is now stale.
    memory
        .write_bytes(ENTRY, &[0xB8, 0x02, 0x00, 0x00, 0x00])
        .unwrap();
    second.advance_epoch();
    // First must adopt the sibling's epoch before selecting again; without
    // it, first still considers its own older epoch current and executes
    // the stale `mov eax, 1`.
    first.observe_shared_epoch();
    assert_eq!(first.epoch, second.epoch);
    let second_code = first
        .select_block(ENTRY, &memory, MAX_BLOCK_INSTRUCTIONS)
        .unwrap()
        .code;
    assert_ne!(
        second_code, published,
        "a sibling's epoch advance must force re-verification of the shared entry"
    );
    let mut cpu = CpuState::new(ENTRY, 0);
    let result = first.run(&mut cpu, &mut memory, 8);
    assert_eq!(result.exit_reason, ExitReason::Halt);
    assert_eq!(cpu.get(Register::Rax), 2);
}

/// A lone engine increments its epoch locally (no atomic RMW); creating a
/// sibling publishes that epoch into the shared counter first, so the
/// sibling can never reuse a number the lone engine already verified
/// blocks under.
#[test]
fn lone_engine_epoch_increments_are_published_before_a_sibling_runs() {
    let mut first = DbtEngine::new(64 * 1024).unwrap();
    first.advance_epoch();
    first.advance_epoch();
    let lone = first.epoch;
    assert_eq!(lone, 2, "two local increments from RETIRED_EPOCH");
    let mut second = first.sibling();
    second.observe_shared_epoch();
    assert_eq!(
        second.epoch, lone,
        "the sibling adopts the published lone epoch, never an older counter"
    );
    second.advance_epoch();
    assert_eq!(second.epoch, lone + 1);
    first.advance_epoch();
    assert_eq!(
        first.epoch,
        lone + 2,
        "the parent now draws from the shared counter too"
    );
}

/// Data page for the repeated string-operation tests. The page after it
/// stays unmapped, so a pointer running off the end faults exactly where the
/// byte count says it should.
const STRING_DATA: u64 = 0x8000;

fn string_fixture(code: &[u8]) -> (DbtEngine, CpuState, GuestMemory) {
    let (engine, cpu, mut memory) = fixture(code);
    memory
        .map_region(STRING_DATA, 0x1000, MemoryPermissions::READ_WRITE)
        .unwrap();
    (engine, cpu, memory)
}

/// Run one string program on the native DBT and on the interpreter from
/// identical CPU and memory state, require the same final state, exit reason
/// and data page, and return the DBT's. The DBT must reach the repeat as one
/// shared-semantics step: without the bulk lowering every element would be
/// its own fallback.
fn assert_rep_string_agrees(
    code: &[u8],
    setup: impl Fn(&mut CpuState, &mut GuestMemory),
) -> (CpuState, ExitReason, Vec<u8>) {
    let (mut engine, mut native, mut native_memory) = string_fixture(code);
    setup(&mut native, &mut native_memory);
    let translated = engine.run(&mut native, &mut native_memory, 10_000);
    assert_eq!(
        engine.metrics.interpreter_fallbacks, 1,
        "the whole repeat must run as one shared-semantics step"
    );

    let (_, mut interpreted, mut memory) = string_fixture(code);
    setup(&mut interpreted, &mut memory);
    let result = crate::cpu::Interpreter::new(interpreted, &mut memory, 10_000).run();

    assert_eq!(result.exit_reason, translated.exit_reason);
    assert_eq!(
        result.instructions_executed, translated.instructions_executed,
        "instructions retired"
    );
    assert_eq!(result.final_state, translated.final_state);
    let mut native_data = vec![0u8; 0x1000];
    native_memory
        .read_bytes(STRING_DATA, &mut native_data)
        .unwrap();
    let mut interpreted_data = vec![0u8; 0x1000];
    memory.read_bytes(STRING_DATA, &mut interpreted_data).unwrap();
    assert_eq!(native_data, interpreted_data, "data page");
    (translated.final_state, translated.exit_reason, native_data)
}

#[test]
fn rep_movs_bulk_lowering_matches_the_interpreter() {
    let pattern: Vec<u8> = (0..0x200u32).map(|i| (i * 7 + 3) as u8).collect();
    let fill = |memory: &mut GuestMemory| {
        let mut page = vec![0u8; 0x1000];
        page[..pattern.len()].copy_from_slice(&pattern);
        memory.write_bytes(STRING_DATA, &page).unwrap();
    };

    // Forward MOVSB: 40 bytes from DATA+0x10 to DATA+0x100.
    let (state, exit, data) = assert_rep_string_agrees(&[0xF3, 0xA4, 0xF4], |cpu, memory| {
        cpu.set(Register::Rcx, 40);
        cpu.set(Register::Rsi, STRING_DATA + 0x10);
        cpu.set(Register::Rdi, STRING_DATA + 0x100);
        fill(memory);
    });
    assert_eq!(exit, ExitReason::Halt);
    assert_eq!(state.get(Register::Rcx), 0);
    assert_eq!(state.get(Register::Rsi), STRING_DATA + 0x38);
    assert_eq!(state.get(Register::Rdi), STRING_DATA + 0x128);
    assert_eq!(&data[0x100..0x128], &pattern[0x10..0x38]);

    // Backward MOVSQ (DF=1): four qwords step down.
    let (state, exit, data) = assert_rep_string_agrees(&[0xF3, 0x48, 0xA5, 0xF4], |cpu, memory| {
        cpu.df = true;
        cpu.set(Register::Rcx, 4);
        cpu.set(Register::Rsi, STRING_DATA + 0x48);
        cpu.set(Register::Rdi, STRING_DATA + 0x148);
        fill(memory);
    });
    assert_eq!(exit, ExitReason::Halt);
    assert_eq!(state.get(Register::Rcx), 0);
    assert_eq!(state.get(Register::Rsi), STRING_DATA + 0x28);
    assert_eq!(state.get(Register::Rdi), STRING_DATA + 0x128);
    assert_eq!(&data[0x128..0x148], &pattern[0x28..0x48]);

    // Overlapping ranges: destination inside source and source inside
    // destination, each forward and backward, byte and qword wide. Each case
    // must propagate element by element exactly as the interpreter does.
    for code in [&[0xF3, 0xA4, 0xF4][..], &[0xF3, 0x48, 0xA5, 0xF4][..]] {
        for backward in [false, true] {
            for offset in [-0x18i64, 0x18] {
                let (state, exit, _) = assert_rep_string_agrees(&code, |cpu, memory| {
                    cpu.df = backward;
                    cpu.set(Register::Rcx, 0x40);
                    // The whole window, 0x40 elements either way from the
                    // middle of the page, stays mapped for the widest element.
                    cpu.set(Register::Rsi, STRING_DATA + 0x400);
                    cpu.set(
                        Register::Rdi,
                        (STRING_DATA + 0x400).wrapping_add_signed(offset),
                    );
                    fill(memory);
                });
                assert_eq!(
                    exit, ExitReason::Halt,
                    "{code:02X?} backward={backward} offset={offset:#x}"
                );
                assert_eq!(state.get(Register::Rcx), 0);
            }
        }
    }

    // FS overrides the source only: the bytes come from FS:RSI, while RSI
    // itself still moves by the element size.
    let (state, exit, data) = assert_rep_string_agrees(&[0xF3, 0x64, 0xA4, 0xF4], |cpu, memory| {
        cpu.fs_base = STRING_DATA;
        cpu.set(Register::Rcx, 16);
        cpu.set(Register::Rsi, 0x10);
        cpu.set(Register::Rdi, STRING_DATA + 0x300);
        fill(memory);
    });
    assert_eq!(exit, ExitReason::Halt);
    assert_eq!(state.get(Register::Rsi), 0x20);
    assert_eq!(&data[0x300..0x310], &pattern[0x10..0x20]);

    // A zero count touches nothing, not even an unmapped pointer pair.
    let (state, exit, _) = assert_rep_string_agrees(&[0xF3, 0xA4, 0xF4], |cpu, memory| {
        cpu.set(Register::Rcx, 0);
        cpu.set(Register::Rsi, STRING_DATA + 0x2000);
        cpu.set(Register::Rdi, STRING_DATA + 0x2000);
        fill(memory);
    });
    assert_eq!(exit, ExitReason::Halt);
    assert_eq!(state.get(Register::Rsi), STRING_DATA + 0x2000);
    assert_eq!(state.get(Register::Rdi), STRING_DATA + 0x2000);
    assert_eq!(state.get(Register::Rcx), 0);
}

#[test]
fn rep_stos_bulk_lowering_matches_the_interpreter() {
    let fill = |memory: &mut GuestMemory| {
        let page: Vec<u8> = (0..0x1000u32).map(|i| i as u8).collect();
        memory.write_bytes(STRING_DATA, &page).unwrap();
    };

    // Forward STOSD repeats the low 32 bits of RAX.
    let (state, exit, data) = assert_rep_string_agrees(&[0xF3, 0xAB, 0xF4], |cpu, memory| {
        cpu.set(Register::Rax, 0xFFFF_FFFF_1122_3344);
        cpu.set(Register::Rcx, 5);
        cpu.set(Register::Rdi, STRING_DATA + 0x200);
        fill(memory);
    });
    assert_eq!(exit, ExitReason::Halt);
    assert_eq!(state.get(Register::Rcx), 0);
    assert_eq!(state.get(Register::Rdi), STRING_DATA + 0x214);
    assert_eq!(&data[0x200..0x214], [0x44, 0x33, 0x22, 0x11].repeat(5));

    // Backward STOSW walks down and writes the low 16 bits of RAX.
    let (state, exit, data) = assert_rep_string_agrees(&[0xF3, 0x66, 0xAB, 0xF4], |cpu, memory| {
        cpu.df = true;
        cpu.set(Register::Rax, 0xBEEF);
        cpu.set(Register::Rcx, 3);
        cpu.set(Register::Rdi, STRING_DATA + 0x105);
        fill(memory);
    });
    assert_eq!(exit, ExitReason::Halt);
    assert_eq!(state.get(Register::Rdi), STRING_DATA + 0xFF);
    assert_eq!(&data[0x101..0x107], [0xEF, 0xBE].repeat(3));
    assert_eq!((data[0xFF], data[0x100]), (0xFF, 0x00), "untouched");

    // A zero count leaves the destination pointer and the page alone.
    let (state, exit, data) = assert_rep_string_agrees(&[0xF3, 0xAA, 0xF4], |cpu, memory| {
        cpu.set(Register::Rax, 0x5A);
        cpu.set(Register::Rcx, 0);
        cpu.set(Register::Rdi, STRING_DATA + 0x2000);
        fill(memory);
    });
    assert_eq!(exit, ExitReason::Halt);
    assert_eq!(state.get(Register::Rdi), STRING_DATA + 0x2000);
    assert_eq!(data[..], (0..0x1000u32).map(|i| i as u8).collect::<Vec<_>>());
}

#[test]
fn rep_string_fault_keeps_exact_partial_progress() {
    let fill = |memory: &mut GuestMemory| {
        let page: Vec<u8> = (0..0x1000u32).map(|i| i as u8).collect();
        memory.write_bytes(STRING_DATA, &page).unwrap();
    };

    // REP MOVSB: the source stays mapped, the destination runs off the page
    // after 0x100 elements. RCX, RSI and RDI describe the faulting element.
    let (state, exit, _) = assert_rep_string_agrees(&[0xF3, 0xA4, 0xF4], |cpu, memory| {
        cpu.set(Register::Rcx, 0x200);
        cpu.set(Register::Rsi, STRING_DATA);
        cpu.set(Register::Rdi, STRING_DATA + 0xF00);
        fill(memory);
    });
    assert_eq!(
        exit,
        ExitReason::MemoryFault(MemoryError::UnmappedAddress(STRING_DATA + 0x1000))
    );
    assert_eq!(state.rip, ENTRY, "a fault stays on the instruction");
    assert_eq!(state.get(Register::Rcx), 0x100);
    assert_eq!(state.get(Register::Rsi), STRING_DATA + 0x100);
    assert_eq!(state.get(Register::Rdi), STRING_DATA + 0x1000);

    // REP MOVSQ with the source running off instead: the read faults, so
    // no destination byte of the faulting element is written.
    let (state, exit, _) = assert_rep_string_agrees(&[0xF3, 0x48, 0xA5, 0xF4], |cpu, memory| {
        cpu.set(Register::Rcx, 0x100);
        cpu.set(Register::Rsi, STRING_DATA + 0xFF0);
        cpu.set(Register::Rdi, STRING_DATA + 0x800);
        fill(memory);
    });
    assert_eq!(
        exit,
        ExitReason::MemoryFault(MemoryError::UnmappedAddress(STRING_DATA + 0x1000))
    );
    assert_eq!(state.get(Register::Rcx), 0xFE);
    assert_eq!(state.get(Register::Rsi), STRING_DATA + 0x1000);
    assert_eq!(state.get(Register::Rdi), STRING_DATA + 0x810);

    // REP STOSD: four dwords fit before the page ends.
    let (state, exit, _) = assert_rep_string_agrees(&[0xF3, 0xAB, 0xF4], |cpu, memory| {
        cpu.set(Register::Rax, 0x1122_3344);
        cpu.set(Register::Rcx, 100);
        cpu.set(Register::Rdi, STRING_DATA + 0xFF0);
        fill(memory);
    });
    assert_eq!(
        exit,
        ExitReason::MemoryFault(MemoryError::UnmappedAddress(STRING_DATA + 0x1000))
    );
    assert_eq!(state.get(Register::Rcx), 96);
    assert_eq!(state.get(Register::Rdi), STRING_DATA + 0x1000);

    // Backward REP STOSQ: two qwords fit at the start of the page, then
    // the write would leave it.
    let (state, exit, _) = assert_rep_string_agrees(&[0xF3, 0x48, 0xAB, 0xF4], |cpu, memory| {
        cpu.df = true;
        cpu.set(Register::Rax, 0x1122_3344_5566_7788);
        cpu.set(Register::Rcx, 5);
        cpu.set(Register::Rdi, STRING_DATA + 0x0F);
        fill(memory);
    });
    assert_eq!(
        exit,
        ExitReason::MemoryFault(MemoryError::UnmappedAddress(STRING_DATA - 1))
    );
    assert_eq!(state.get(Register::Rcx), 3);
    assert_eq!(state.get(Register::Rdi), STRING_DATA - 1);
}

#[test]
fn bt_immediate_matches_the_interpreter() {
    // BT r/m, imm8 (0F BA /4): the bit offset is the immediate, masked to the
    // operand width when the bit base is a register (Intel SDM Vol. 2B, "BT").
    // Each case is `bt <reg>, imm8; hlt`.
    let cases: &[(&[u8], Register, &[u64])] = &[
        // bt ecx, 13
        (
            &[0x0F, 0xBA, 0xE1, 0x0D, 0xF4],
            Register::Rcx,
            &[0, 1 << 13, 1 << 12, 1 << 31, u64::from(u32::MAX)],
        ),
        // bt ecx, 45: 45 & 31 == 13, the same bit as above.
        (
            &[0x0F, 0xBA, 0xE1, 0x2D, 0xF4],
            Register::Rcx,
            &[0, 1 << 13, 1 << 12],
        ),
        // bt ecx, -19: 0xED & 31 == 13.
        (
            &[0x0F, 0xBA, 0xE1, 0xED, 0xF4],
            Register::Rcx,
            &[0, 1 << 13, 1 << 12],
        ),
        // bt ecx, 0
        (
            &[0x0F, 0xBA, 0xE1, 0x00, 0xF4],
            Register::Rcx,
            &[0, 1, 2],
        ),
        // bt cx, 29: the 16-bit width masks 29 to 13.
        (
            &[0x66, 0x0F, 0xBA, 0xE1, 0x1D, 0xF4],
            Register::Rcx,
            &[0, 1 << 13, 1 << 12],
        ),
        // bt rcx, 65: the 64-bit width masks 65 to 1.
        (
            &[0x48, 0x0F, 0xBA, 0xE1, 0x41, 0xF4],
            Register::Rcx,
            &[0, 2, 1, 1 << 63],
        ),
    ];
    for &(code, reg, values) in cases {
        for &value in values {
            let run = |dbt: bool| {
                let (mut engine, mut cpu, mut memory) = fixture(code);
                cpu.set(reg, value);
                let outcome = if dbt {
                    let outcome = engine.run(&mut cpu, &mut memory, 64);
                    // The point of the test is the native lowering, not a
                    // matching fallback: BT must not reach the shared
                    // semantics.
                    assert_eq!(engine.metrics.interpreter_fallbacks, 0, "code={code:02x?}");
                    outcome
                } else {
                    let _unused = &mut engine;
                    crate::cpu::Interpreter::new(cpu, &mut memory, 64).run()
                };
                assert_eq!(outcome.exit_reason, ExitReason::Halt, "code={code:02x?}");
                (outcome.final_state.flags, outcome.final_state.get(reg))
            };
            let native = run(true);
            let interpreted = run(false);
            assert_eq!(
                native, interpreted,
                "code={code:02x?} value={value:#x}"
            );
        }
    }
}

#[test]
fn vex_shuffle_register_splats() {
    for code in [
        [0xc5, 0xe8, 0xc6, 0xd4, 0x00], // distinct sources
        [0xc5, 0xf0, 0xc6, 0xc9, 0x11], // distinct selectors
    ] {
        let insn = decode(ENTRY, |address| {
            code.get(address.wrapping_sub(ENTRY) as usize)
                .copied()
                .ok_or(MemoryError::UnmappedAddress(address))
        })
        .unwrap();
        assert!(!vex_vector_native(&insn));
    }
    for (code, dst, lane) in [
        ([0xc5, 0xf0, 0xc6, 0xc9, 0x55], 1, 1u128),
        ([0xc5, 0xf0, 0xc6, 0xd1, 0xaa], 2, 2),
        ([0xc5, 0xf0, 0xc6, 0xc9, 0xff], 1, 3),
    ] {
        let (mut engine, mut cpu, mut memory) = fixture(&code);
        cpu.xmm[1] = 0x00000003_00000002_00000001_00000000;
        cpu.ymm_high[dst] = u128::MAX;
        let result = engine.run_slice(&mut cpu, GuestAccess::Exclusive(&mut memory), 1);
        assert_eq!(result.instructions_executed, 1);
        assert_eq!(cpu.rip, ENTRY + 5);
        assert_eq!(cpu.xmm[dst], lane * 0x00000001_00000001_00000001_00000001);
        assert_eq!(cpu.ymm_high[dst], 0);
        assert_eq!(engine.metrics.interpreter_fallbacks, 0);
    }
}

#[test]
fn vex_register_unpack_emits_zip_per_half() {
    // Destination aliases the second source. Each byte identifies its source
    // and position; interleave the selected eight bytes in element-sized chunks.
    for (opcode, size, start, zip) in [
        (0x60, 1, 0, 0x4e01_3800),
        (0x61, 2, 0, 0x4e41_3800),
        (0x62, 4, 0, 0x4e81_3800),
        (0x6c, 8, 0, 0x4ec1_3800),
        (0x68, 1, 8, 0x4e01_7800),
        (0x69, 2, 8, 0x4e41_7800),
        (0x6a, 4, 8, 0x4e81_7800),
        (0x6d, 8, 8, 0x4ec1_7800),
    ] {
        for wide in [false, true] {
            let prefix = if wide { 0xf5 } else { 0xf1 };
            let (mut engine, mut cpu, mut memory) = fixture(&[0xc5, prefix, opcode, 0xd2, 0xf4]);
            let bytes = |base: u8| u128::from_le_bytes(std::array::from_fn(|i| base + i as u8));
            cpu.xmm[1] = bytes(0);
            cpu.xmm[2] = bytes(32);
            cpu.ymm_high[1] = bytes(16);
            cpu.ymm_high[2] = bytes(48);
            cpu.flags.cf = true;
            cpu.flags.of = true;
            let flags = cpu.flags;
            let expected = |base: usize| {
                u128::from_le_bytes(std::array::from_fn(|i| {
                    (base + start + i / (2 * size) * size + i % size + (i / size % 2) * 32) as u8
                }))
            };
            let result = engine.run_slice(&mut cpu, GuestAccess::Exclusive(&mut memory), 8);
            assert_eq!(result.exit_reason, ExitReason::Halt);
            assert_eq!(result.instructions_executed, 2);
            assert_eq!(engine.metrics.interpreter_fallbacks, 0);
            assert_eq!(cpu.flags, flags);
            let block = engine.block_cache.get(&ENTRY).unwrap();
            // SAFETY: the cache owns this complete, idle block throughout the read.
            let words = unsafe {
                std::slice::from_raw_parts(block.code.cast::<u32>(), block.native_bytes / 4)
            };
            assert!(words.contains(&zip), "{opcode:x} {wide} {words:x?}");
            assert_eq!(words.contains(&(zip + 0x0002_0042)), wide);
            assert_eq!(cpu.xmm[2], expected(0), "{opcode:x} {wide} {words:x?}");
            assert_eq!(cpu.ymm_high[2], if wide { expected(16) } else { 0 });
        }
    }
}

/// The VEX prologue forms the DXIL decode loop repeats per pipeline: byte and
/// quadword broadcasts (128- and 256-bit) and VMOVQ. Each case runs on the
/// interpreter and on the DBT from the same CPU state; the final vector state
/// must agree and the native forms must not reach the shared semantics.
/// VPBROADCASTW is the negative control: it still falls back, and it must
/// still produce the same result.
#[test]
fn vex_broadcast_and_vmovq_lower_natively_and_match_the_interpreter() {
    let permissions = MemoryPermissions::READ_EXECUTE;
    let mut cpu = link_cpu();
    cpu.xmm[2] = 0x8877_6655_4433_2211_aabb_ccdd_eeff_0011;
    cpu.xmm[5] = 0x0123_4567_89ab_cdef_fedc_ba98_7654_3210;
    cpu.xmm[3] = 0xdead_beef_cafe_babe_1122_3344_5566_7788;
    cpu.set(Register::Rax, 0x1122_3344_5566_7788);
    // LINK_DATA holds bytes 0..64, so offset 5 starts at 5.
    cpu.set(Register::Rbx, LINK_DATA + 5);

    // (code, expected interpreter fallbacks)
    let cases: &[(&[u8], usize)] = &[
        // vpbroadcastb xmm1, xmm2
        (&[0xC4, 0xE2, 0x79, 0x78, 0xCA, 0xF4], 0),
        // vpbroadcastq xmm4, xmm5
        (&[0xC4, 0xE2, 0x79, 0x59, 0xE5, 0xF4], 0),
        // vpbroadcastb xmm1, byte ptr [rbx]
        (&[0xC4, 0xE2, 0x79, 0x78, 0x0B, 0xF4], 0),
        // vpbroadcastq xmm1, qword ptr [rbx]
        (&[0xC4, 0xE2, 0x79, 0x59, 0x0B, 0xF4], 0),
        // vpbroadcastb ymm1, xmm2
        (&[0xC4, 0xE2, 0x7D, 0x78, 0xCA, 0xF4], 0),
        // vpbroadcastq ymm0, xmm0
        (&[0xC4, 0xE2, 0x7D, 0x59, 0xC0, 0xF4], 0),
        // vpbroadcastb ymm1, byte ptr [rbx]
        (&[0xC4, 0xE2, 0x7D, 0x78, 0x0B, 0xF4], 0),
        // vmovq xmm7, rax
        (&[0xC4, 0xE1, 0xF9, 0x6E, 0xF8, 0xF4], 0),
        // vmovq xmm2, xmm3
        (&[0xC4, 0xE1, 0x7A, 0x7E, 0xD3, 0xF4], 0),
        // vmovq xmm2, qword ptr [rbx]
        (&[0xC4, 0xE1, 0x7A, 0x7E, 0x13, 0xF4], 0),
        // Negative control: vpbroadcastw xmm1, xmm2 is not lowered yet.
        (&[0xC4, 0xE2, 0x79, 0x79, 0xCA, 0xF4], 1),
    ];
    for &(code, fallbacks) in cases {
        let expected = interpreted_with_cpu(cpu.clone(), code, permissions, 8);
        assert_eq!(expected.exit_reason, ExitReason::Halt, "code={code:02x?}");
        let (actual, engine) = translated_with_cpu(cpu.clone(), code, permissions, 8, false);
        assert_eq!(actual, expected, "code={code:02x?}");
        assert_eq!(
            engine.metrics.interpreter_fallbacks, fallbacks,
            "code={code:02x?}"
        );
    }
    // The broadcast result is the low source element replicated, not any
    // other lane: check it against the SDM semantics directly.
    let xmm_after = |code: &[u8]| -> u128 {
        let expected = interpreted_with_cpu(cpu.clone(), code, permissions, 8);
        expected.final_state.xmm[1]
    };
    assert_eq!(
        xmm_after(&[0xC4, 0xE2, 0x79, 0x78, 0xCA, 0xF4]),
        u128::from(cpu.xmm[2] as u8) * 0x0101_0101_0101_0101_0101_0101_0101_0101
    );
}
