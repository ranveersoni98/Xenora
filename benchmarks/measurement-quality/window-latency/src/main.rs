// SPDX-License-Identifier: GPL-3.0-or-later

//! Measurement-quality probe for exclusive-window entry latency.
//!
//! The concurrent executor's quiescence gate lives in
//! `crates/loader/src/dbt_parts/access.rs`, which `dbt.rs` pulls in with
//! `include!`. Its `ExecutorGate`, `ExclusiveWindow` and `SharedPermit` are
//! crate-private, so there is no public API to drive from a benchmark. Like
//! `duplicate-work`, this harness instead includes that production source file
//! by path (read-only; nothing there is edited) inside a module that also
//! supplies inert compile shims for the `GuestMemory` / `SharedMemory` /
//! `MemoryError` names it refers to. The gate logic being timed is therefore
//! the real implementation, not a re-typed model. The memory shims are never
//! exercised.
//!
//! Each scenario measures a distribution over a fixed number of rounds:
//!
//! * **no contention** - the gate is idle; time `ExclusiveWindow::enter`.
//! * **one holder** - a holder owns the window; a second thread queues, the
//!   holder drops, and the sample is release -> grant.
//! * **holder + readers** - as above, but two readers hold live shared permits
//!   parked at block entries, so the window's quiescence test has to account
//!   for them.
//! * **timeout path** - a reader sits in a block past the gate's 250 ms
//!   timeout; time the refused `enter` and count the refusals.
//!
//! All counts and hold points are fixed; there is no randomness, no GPU work,
//! and every wait is bounded.

#![allow(dead_code)]

mod gate {
    //! Compile shims for the memory types `access.rs` names, then the real
    //! gate source, then driver bridges in the same module (so they can call
    //! its private constructors).

    #[derive(Default)]
    pub struct GuestMemory {
        bytes: Vec<u8>,
    }

    impl GuestMemory {
        pub fn new() -> Self {
            Self::default()
        }

        pub fn read_bytes(&self, address: u64, dst: &mut [u8]) -> Result<(), MemoryError> {
            let start = address as usize;
            let end = start.saturating_add(dst.len());
            match self.bytes.get(start..end) {
                Some(src) => {
                    dst.copy_from_slice(src);
                    Ok(())
                }
                None => Err(MemoryError),
            }
        }

        pub fn write_bytes(&mut self, address: u64, src: &[u8]) -> Result<(), MemoryError> {
            let start = address as usize;
            let end = start.saturating_add(src.len());
            match self.bytes.get_mut(start..end) {
                Some(dst) => {
                    dst.copy_from_slice(src);
                    Ok(())
                }
                None => Err(MemoryError),
            }
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct MemoryError;

    #[derive(Clone, Copy)]
    pub struct SharedMemory<'a> {
        memory: &'a GuestMemory,
    }

    impl<'a> SharedMemory<'a> {
        pub fn new(memory: &'a GuestMemory) -> Self {
            Self { memory }
        }

        pub fn read_bytes(&self, address: u64, dst: &mut [u8]) -> Result<(), MemoryError> {
            self.memory.read_bytes(address, dst)
        }

        pub fn write_bytes(&self, address: u64, src: &[u8]) -> Result<(), MemoryError> {
            // Production takes per-region locks here; the latency harness never
            // performs a memory access, so the shim stays inert.
            let _ = (address, src);
            Ok(())
        }
    }

    include!("../../../../crates/loader/src/dbt_parts/access.rs");

    // Driver bridges. These sit in the same module as the included source, so
    // they can reach its private `enter` constructors and gate state.
    pub fn enter_window() -> Option<ExclusiveWindow> {
        ExclusiveWindow::enter()
    }

    pub fn new_shared() -> SharedPermit {
        SharedPermit::enter()
    }

    pub fn enter_block(permit: &SharedPermit) -> BlockPermit {
        permit.enter_block()
    }

    pub fn window_timeout() -> std::time::Duration {
        EXCLUSIVE_WINDOW_TIMEOUT
    }

    /// Whether a thread's window request is queued in the gate.
    pub fn is_queued(id: std::thread::ThreadId) -> bool {
        EXECUTOR_GATE
            .lock()
            .window_waiters
            .iter()
            .any(|waiter| *waiter == id)
    }

    /// How many of a thread's shared permits are parked at a block entry.
    pub fn parked_permits(id: std::thread::ThreadId) -> usize {
        EXECUTOR_GATE
            .lock()
            .owners
            .iter()
            .find(|owner| owner.thread == id)
            .map_or(0, |owner| owner.parked)
    }

    /// Whether an exclusive window is currently held.
    pub fn exclusive_held() -> bool {
        EXECUTOR_GATE.lock().exclusive
    }
}

use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// Rounds for the fast scenarios.
const ROUNDS: usize = 200;
/// Rounds for the timeout path; each round costs the gate's full timeout.
const TIMEOUT_ROUNDS: usize = 6;
/// Parked readers in the holder-plus-readers scenario.
const READERS: usize = 2;
/// Upper bound on any single gate-state wait in the harness.
const GATE_WAIT: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------------------
// Statistics

struct Stats {
    samples: usize,
    median: Duration,
    p95: Duration,
    p99: Duration,
    max: Duration,
}

/// Nearest-rank percentile over an ascending slice.
fn percentile(sorted: &[Duration], percent: f64) -> Duration {
    if sorted.is_empty() {
        return Duration::ZERO;
    }
    let rank = ((percent / 100.0) * sorted.len() as f64).ceil() as usize;
    let index = rank.saturating_sub(1).min(sorted.len() - 1);
    sorted[index]
}

fn summarize(mut values: Vec<Duration>) -> Stats {
    values.sort_unstable();
    Stats {
        samples: values.len(),
        median: percentile(&values, 50.0),
        p95: percentile(&values, 95.0),
        p99: percentile(&values, 99.0),
        max: values.last().copied().unwrap_or_default(),
    }
}

fn micros(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1e6
}

fn header() {
    println!(
        "{:<46} {:>7} {:>11} {:>11} {:>11} {:>11} {:>9}",
        "scenario", "rounds", "median us", "p95 us", "p99 us", "max us", "timeouts"
    );
    println!("{}", "-".repeat(113));
}

fn row(name: &str, stats: &Stats, timeouts: usize) {
    println!(
        "{:<46} {:>7} {:>11.3} {:>11.3} {:>11.3} {:>11.3} {:>9}",
        name,
        stats.samples,
        micros(stats.median),
        micros(stats.p95),
        micros(stats.p99),
        micros(stats.max),
        timeouts,
    );
}

// ---------------------------------------------------------------------------
// Coordination helpers

/// Spin (briefly locking the gate to re-check) until `condition` holds or the
/// bound expires.
fn spin_until(mut condition: impl FnMut() -> bool, what: &str) {
    let deadline = Instant::now() + GATE_WAIT;
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::hint::spin_loop();
    }
}

/// Whether a window is held anywhere, used to confirm setup before timing.
fn assert_exclusive_held(held: bool) {
    assert_eq!(gate::exclusive_held(), held, "unexpected gate state");
}

// ---------------------------------------------------------------------------
// Scenarios

/// Time an uncontended `enter` on an idle gate.
fn no_contention(rounds: usize) -> Vec<Duration> {
    let mut samples = Vec::with_capacity(rounds);
    for _ in 0..rounds {
        assert_exclusive_held(false);
        let start = Instant::now();
        let window = gate::enter_window().expect("an idle gate grants a window");
        samples.push(start.elapsed());
        drop(window);
    }
    samples
}

/// A holder owns the window while a second thread queues; the sample is the
/// delay from just before the holder's drop to the requester's grant.
fn one_holder(rounds: usize) -> Vec<Duration> {
    let mut samples = Vec::with_capacity(rounds);
    for _ in 0..rounds {
        let (held_tx, held_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (released_tx, released_rx) = mpsc::channel::<Instant>();
        let holder = thread::spawn(move || {
            let window = gate::enter_window().expect("holder gets a window");
            held_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            let released = Instant::now();
            drop(window);
            released_tx.send(released).unwrap();
        });
        held_rx.recv().unwrap();

        let (ready_tx, ready_rx) = mpsc::channel();
        let (acquired_tx, acquired_rx) = mpsc::channel::<(bool, Instant)>();
        let requester = thread::spawn(move || {
            ready_tx.send(()).unwrap();
            let window = gate::enter_window();
            let acquired = Instant::now();
            acquired_tx.send((window.is_some(), acquired)).unwrap();
            drop(window);
        });
        ready_rx.recv().unwrap();
        let requester_id = requester.thread().id();
        spin_until(|| gate::is_queued(requester_id), "the requester to queue");

        release_tx.send(()).unwrap();
        let released = released_rx.recv().unwrap();
        let (granted, acquired) = acquired_rx.recv().unwrap();
        holder.join().unwrap();
        requester.join().unwrap();

        assert!(granted, "the requester was refused after the holder released");
        samples.push(acquired.saturating_duration_since(released));
    }
    samples
}

/// As `one_holder`, but two readers hold live shared permits parked at block
/// entries, so the window's quiescence test must count them as blocked.
fn holder_plus_readers(rounds: usize) -> Vec<Duration> {
    let mut samples = Vec::with_capacity(rounds);
    for _ in 0..rounds {
        let mut reader_handles = Vec::with_capacity(READERS);
        let mut reader_ids = Vec::with_capacity(READERS);
        let mut ready_rxs = Vec::with_capacity(READERS);
        let mut go_txs = Vec::with_capacity(READERS);
        let mut exit_txs = Vec::with_capacity(READERS);
        for _ in 0..READERS {
            let (ready_tx, ready_rx) = mpsc::channel();
            let (go_tx, go_rx) = mpsc::channel::<()>();
            let (exit_tx, exit_rx) = mpsc::channel::<()>();
            let handle = thread::spawn(move || {
                let permit = gate::new_shared();
                ready_tx.send(()).unwrap();
                go_rx.recv().unwrap();
                // Parks while the holder owns the window.
                let block = gate::enter_block(&permit);
                exit_rx.recv().unwrap();
                drop(block);
                drop(permit);
            });
            reader_ids.push(handle.thread().id());
            reader_handles.push(handle);
            ready_rxs.push(ready_rx);
            go_txs.push(go_tx);
            exit_txs.push(exit_tx);
        }
        for ready_rx in &ready_rxs {
            ready_rx.recv().unwrap();
        }

        let (held_tx, held_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (released_tx, released_rx) = mpsc::channel::<Instant>();
        let holder = thread::spawn(move || {
            let window = gate::enter_window().expect("holder gets a window");
            held_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            let released = Instant::now();
            drop(window);
            released_tx.send(released).unwrap();
        });
        let holder_id = holder.thread().id();

        // Queue the holder first, then let the readers run into the gate: a
        // queued window has priority, so each reader parks at its block entry
        // instead of starting a block. Only then can the holder be granted.
        spin_until(|| gate::is_queued(holder_id), "the holder to queue");
        for go_tx in &go_txs {
            go_tx.send(()).unwrap();
        }
        for id in &reader_ids {
            spin_until(|| gate::parked_permits(*id) >= 1, "a reader to park");
        }
        held_rx.recv().unwrap();

        let (ready_tx, ready_rx) = mpsc::channel();
        let (acquired_tx, acquired_rx) = mpsc::channel::<(bool, Instant)>();
        let requester = thread::spawn(move || {
            ready_tx.send(()).unwrap();
            let window = gate::enter_window();
            let acquired = Instant::now();
            acquired_tx.send((window.is_some(), acquired)).unwrap();
            drop(window);
        });
        ready_rx.recv().unwrap();
        let requester_id = requester.thread().id();
        spin_until(|| gate::is_queued(requester_id), "the requester to queue");

        release_tx.send(()).unwrap();
        let released = released_rx.recv().unwrap();
        let (granted, acquired) = acquired_rx.recv().unwrap();
        holder.join().unwrap();
        requester.join().unwrap();

        for exit_tx in exit_txs {
            exit_tx.send(()).unwrap();
        }
        for handle in reader_handles {
            handle.join().unwrap();
        }

        assert!(granted, "the requester was refused while readers were parked");
        samples.push(acquired.saturating_duration_since(released));
    }
    samples
}

/// A reader holds a block past the gate's timeout, so `enter` is refused.
/// Returns the measured wait per round and how many rounds were refused.
fn timeout_path(rounds: usize) -> (Vec<Duration>, usize) {
    let mut samples = Vec::with_capacity(rounds);
    let mut timeouts = 0;
    for _ in 0..rounds {
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let reader = thread::spawn(move || {
            let permit = gate::new_shared();
            let block = gate::enter_block(&permit);
            started_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            drop(block);
            drop(permit);
        });
        started_rx.recv().unwrap();

        let start = Instant::now();
        let window = gate::enter_window();
        let elapsed = start.elapsed();
        if window.is_none() {
            timeouts += 1;
        }
        drop(window);

        release_tx.send(()).unwrap();
        reader.join().unwrap();
        samples.push(elapsed);
    }
    (samples, timeouts)
}

fn main() {
    println!(
        "profile={} rounds={ROUNDS} timeout_rounds={TIMEOUT_ROUNDS} readers={READERS} \
         gate_timeout={:?}",
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        },
        gate::window_timeout(),
    );
    println!(
        "gate source: crates/loader/src/dbt_parts/access.rs (included read-only; \
         memory shims inert)"
    );
    println!("latency unit: microseconds; percentiles are nearest-rank");
    println!();
    header();

    let no_contention = no_contention(ROUNDS);
    row("no contention (enter, idle gate)", &summarize(no_contention), 0);

    let one_holder = one_holder(ROUNDS);
    row(
        "one holder (release -> grant)",
        &summarize(one_holder),
        0,
    );

    let readers = holder_plus_readers(ROUNDS);
    row(
        "holder + 2 parked readers (release -> grant)",
        &summarize(readers),
        0,
    );

    let (timeout_samples, timeouts) = timeout_path(TIMEOUT_ROUNDS);
    row(
        "timeout path (enter, reader in block)",
        &summarize(timeout_samples),
        timeouts,
    );

    println!();
    println!(
        "timeout rounds refused: {timeouts}/{TIMEOUT_ROUNDS} \
         (gate timeout {:?})",
        gate::window_timeout()
    );
}
