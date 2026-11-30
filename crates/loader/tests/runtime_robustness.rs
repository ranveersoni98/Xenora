// SPDX-License-Identifier: GPL-3.0-or-later

//! Stable-toolchain replay of the `runtime_services` fuzz driver: seeded
//! pseudo-random call sequences against the standard service registry.

mod support;

use support::robustness::{ARG_ALL_ONES, ARG_REUSE_RESULT, ARG_WRITABLE, ARG_ZERO, Driver};

/// xorshift64*, so every run uses the same inputs.
fn inputs(seed: u64, count: usize, length: usize) -> impl Iterator<Item = Vec<u8>> {
    let mut state = seed;
    (0..count).map(move |_| {
        (0..length)
            .map(|_| {
                state ^= state >> 12;
                state ^= state << 25;
                state ^= state >> 27;
                (state.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 56) as u8
            })
            .collect()
    })
}

#[test]
fn random_service_sequences_keep_memory_and_register_invariants() {
    let driver = Driver::new();
    assert!(driver.service_count() > 150, "{}", driver.service_count());
    let mut total_calls = 0usize;
    let mut max_distinct = 0usize;
    for input in inputs(0x5EED_CAFE, 300, 1024) {
        let stats = driver.run(&input);
        total_calls += stats.calls;
        max_distinct = max_distinct.max(stats.distinct_services);
    }
    // With memory init no longer consuming the corpus, 1 KiB inputs must
    // reach the dispatch loop (each call needs 24 bytes plus a GS byte).
    assert!(
        total_calls >= 300 * 20,
        "expected handlers to run; total_calls={total_calls}"
    );
    assert!(
        max_distinct >= 8,
        "expected multi-service coverage; max_distinct={max_distinct}"
    );
    assert_eq!(driver.run(&[]).calls, 0);
}

#[test]
fn context_services_are_excluded_structurally() {
    let driver = Driver::new();
    for (module, symbol) in [
        ("kernel32.dll", "DebugBreak"),
        ("kernel32.dll", "RaiseException"),
        ("kernel32.dll", "RtlUnwindEx"),
        ("ucrtbase.dll", "__C_specific_handler"),
        ("ucrtbase.dll", "longjmp"),
    ] {
        assert_eq!(
            driver.service_index(module, symbol),
            None,
            "{module}!{symbol} is a context service"
        );
    }
    assert!(
        driver
            .service_index("kernel32.dll", "CloseHandle")
            .is_some(),
        "ordinary services keep the nonvolatile invariant"
    );
}

#[test]
fn encoded_sequences_invoke_handlers_and_reuse_handles() {
    let driver = Driver::new();
    let create = driver
        .service_index("kernel32.dll", "CreateEventW")
        .expect("CreateEventW");
    let close = driver
        .service_index("kernel32.dll", "CloseHandle")
        .expect("CloseHandle");
    let get_tick = driver
        .service_index("kernel32.dll", "GetTickCount64")
        .expect("GetTickCount64");
    let query = driver
        .service_index("kernel32.dll", "QueryPerformanceCounter")
        .expect("QueryPerformanceCounter");

    // CreateEventW(null, 0, 0, null) → CloseHandle(prior result) → GetTickCount64
    // → QueryPerformanceCounter(writable via mode 2 is not used; zeros ok).
    let zeros = [ARG_ZERO; 7];
    let mut close_args = [ARG_ZERO; 7];
    close_args[0] = ARG_REUSE_RESULT; // hObject from CreateEventW
    let input = driver.encode_sequence(&[
        (create, zeros),
        (close, close_args),
        (get_tick, zeros),
        (query, zeros),
    ]);
    let stats = driver.run(&input);
    assert_eq!(stats.calls, 4);
    assert_eq!(stats.distinct_services, 4);
}

#[test]
fn xmem_alloc_oom_artifact_fails_closed() {
    // libFuzzer OOM from a ~3.7 GiB XMemAlloc before the virtual budget gated
    // the mapping (fuzz/artifacts/runtime_services/oom-022d4084...).
    let driver = Driver::new();
    let stats = driver.run(&[242, 2, 24, 0, 248, 8, 9, 9, 8, 0, 0, 129, 191]);
    assert!(stats.calls >= 1, "{stats:?}");
}

/// Encode one call with explicit argument modes. Mode 1 supplies all ones and
/// mode 2 supplies an offset inside the writable region, so the same corpus
/// format as `Driver::encode_sequence` can carry adversarial pointers.
fn encoded_call(index: usize, args: [(u16, u8); 7]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(24);
    bytes.extend_from_slice(&(index as u16).to_le_bytes());
    for (offset, mode) in args {
        bytes.extend_from_slice(&offset.to_le_bytes());
        bytes.push(mode);
    }
    bytes.push(0); // gs_base selector
    bytes
}

#[test]
fn mutex_and_xmem_services_reject_hostile_pointer_arithmetic() {
    let driver = Driver::new();
    let mut input = Vec::new();
    let mut expected = 0;

    // Every Microsoft mutex field offset previously used unchecked addition.
    // An all-ones object pointer must fault in each service rather than wrap
    // into the low mapped regions or panic the driver.
    for symbol in [
        "_Mtx_init_in_situ",
        "_Mtx_lock",
        "_Mtx_trylock",
        "_Mtx_timedlock",
        "_Mtx_unlock",
        "_Mtx_current_owns",
        "_Mtx_getconcrtcs",
    ] {
        let index = driver
            .service_index("msvcp140.dll", symbol)
            .unwrap_or_else(|| panic!("missing {symbol}"));
        input.extend(encoded_call(index, [(0, ARG_ALL_ONES); 7]));
        expected += 1;
    }

    // The critical-section query used to return `mtx + 8` without even
    // checking guest memory. This pointer's whole 80-byte object crosses the
    // end of the writable region while the returned field would not.
    let index = driver
        .service_index("msvcp140.dll", "_Mtx_getconcrtcs")
        .expect("_Mtx_getconcrtcs");
    let mut partial = [(0, ARG_ZERO); 7];
    partial[0] = (65_457, ARG_WRITABLE); // writable_end - 79
    input.extend(encoded_call(index, partial));
    expected += 1;

    // The XMem statistics call took an arbitrary caller size and added the
    // loop index directly to a guest pointer. Both arguments being all ones
    // must fault before the loop instead of overflowing host arithmetic.
    let index = driver
        .service_index("xmem.dll", "XMemGetWorkingSetStatistics")
        .expect("XMemGetWorkingSetStatistics");
    input.extend(encoded_call(
        index,
        [
            (0, ARG_ALL_ONES),
            (0, ARG_ALL_ONES),
            (0, ARG_ALL_ONES),
            (0, ARG_ALL_ONES),
            (0, ARG_ALL_ONES),
            (0, ARG_ALL_ONES),
            (0, ARG_ALL_ONES),
        ],
    ));
    expected += 1;

    let stats = driver.run(&input);
    assert_eq!(stats.calls, expected, "{stats:?}");
}
