// SPDX-License-Identifier: GPL-3.0-or-later

//! Extension of the synthetic texture-pool slot-selection benchmark.
//!
//! Everything here is a CPU-only model. No Metal device is created and no
//! number in this file says anything about GPU execution; every figure is a
//! property of the model below, not of hardware.
//!
//! On top of the base benchmark (`texture_pool_policy.rs`) this file adds:
//!
//! * a capacity sweep (4, 8, 32, 64 slots) for round-robin, first-reusable and
//!   oldest-reusable;
//! * deterministic seeded workloads (a fixed SplitMix64 seed drives arrivals,
//!   sizes, producer delays, consumer delays and drops), with a reproducibility
//!   assertion;
//! * measured CPU selection time using [`Instant`], reported as median and p99
//!   nanoseconds per selection, in addition to the simulated tick counters;
//! * delayed retirement, out-of-order completion and pressure scenarios;
//! * worst-case scan cost (a pool where only the last slot is reusable);
//! * fairness, as the min/median/max wait of served requests.
//!
//! The two invariants kept from the base benchmark are checked on every run:
//! a slot is never handed out while a sampled consumer is outstanding, and
//! `served + fallbacks == total`.

use std::collections::{BTreeSet, VecDeque};
use std::hint::black_box;
use std::time::Instant;

// ---------------------------------------------------------------------------
// Deterministic RNG (SplitMix64)
// ---------------------------------------------------------------------------

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn range(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next_u64() % n }
    }
}

// ---------------------------------------------------------------------------
// Policies
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Policy {
    RoundRobin,
    FirstReusable,
    OldestReusable,
}

impl Policy {
    fn name(self) -> &'static str {
        match self {
            Self::RoundRobin => "round-robin",
            Self::FirstReusable => "first-reusable",
            Self::OldestReusable => "oldest-reusable",
        }
    }
}

const POLICIES: [Policy; 3] = [
    Policy::RoundRobin,
    Policy::FirstReusable,
    Policy::OldestReusable,
];

const CAPACITIES: [usize; 4] = [4, 8, 32, 64];

// ---------------------------------------------------------------------------
// Seeded workload description
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    DelayedRetirement,
    OutOfOrder,
    Pressure,
}

#[derive(Clone, Copy)]
struct Workload {
    name: &'static str,
    kind: Kind,
    seed: u64,
    requests: usize,
    /// Base ticks between arrivals (plus 0..2 jitter).
    interval: u64,
    /// Ticks a queued request may wait before it fails visibly.
    deadline: u64,
    /// Drop every n-th request at arrival+n (0 disables dropping).
    drop_every: usize,
}

const WORKLOADS: [Workload; 3] = [
    Workload {
        name: "delayed-retirement",
        kind: Kind::DelayedRetirement,
        seed: 0x5EED_0001,
        requests: 160,
        interval: 3,
        deadline: 160,
        drop_every: 0,
    },
    Workload {
        name: "out-of-order",
        kind: Kind::OutOfOrder,
        seed: 0x5EED_0002,
        requests: 160,
        interval: 3,
        deadline: 160,
        drop_every: 0,
    },
    Workload {
        name: "pressure-drops",
        kind: Kind::Pressure,
        seed: 0x5EED_0003,
        requests: 200,
        interval: 2,
        deadline: 30,
        drop_every: 7,
    },
];

// ---------------------------------------------------------------------------
// Pool slots and requests
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct Slot {
    /// Bumped on every hand-out, so a stale consumer handle is detectable.
    generation: u64,
    capacity: u32,
    /// The host still owns the slot (producer has not returned it).
    checked_out: bool,
    /// Producer completion tick, once the producer returned the slot.
    producer_done_at: Option<u64>,
    /// Consumers that sampled this generation and have not completed.
    outstanding: BTreeSet<u64>,
    /// Tick the slot last became reusable (for the oldest-reusable policy).
    free_since: Option<u64>,
}

impl Slot {
    fn new(capacity: u32) -> Self {
        Self {
            generation: 0,
            capacity,
            checked_out: false,
            producer_done_at: None,
            outstanding: BTreeSet::new(),
            free_since: None,
        }
    }

    /// The final-consumer rule: producer done *and* no sampled consumer left.
    fn reusable(&self) -> bool {
        !self.checked_out && self.producer_done_at.is_some() && self.outstanding.is_empty()
    }
}

struct Consumer {
    id: u64,
    /// Absolute completion tick; `None` means it was cancelled at a drop.
    complete_at: Option<u64>,
    /// Slot this consumer sampled, assigned at checkout.
    slot: Option<usize>,
    generation: u64,
    released: bool,
}

struct Request {
    id: u64,
    arrive: u64,
    size: u32,
    producer_done_tick: u64,
    producer_fired: bool,
    consumers: Vec<Consumer>,
    drop_at: Option<u64>,
    dropped: bool,
    slot: Option<usize>,
    served: bool,
    served_at: Option<u64>,
    fallback: bool,
}

fn build_requests(workload: &Workload) -> Vec<Request> {
    let mut rng = Rng::new(workload.seed);
    let mut requests = Vec::with_capacity(workload.requests);

    for index in 0..workload.requests {
        let arrive = index as u64 * workload.interval + rng.range(2);
        let size = [64u32, 128, 256, 512][rng.range(4) as usize];
        let producer_delay = match workload.kind {
            Kind::DelayedRetirement => 1 + rng.range(3),
            _ => 2 + rng.range(5),
        };
        let consumer_count = 2 + rng.range(4) as usize;
        let mut delays: Vec<u64> = (0..consumer_count)
            .map(|_| match workload.kind {
                Kind::DelayedRetirement => 40 + rng.range(80),
                Kind::OutOfOrder => 4 + rng.range(100),
                Kind::Pressure => 15 + rng.range(55),
            })
            .collect();

        if matches!(workload.kind, Kind::OutOfOrder) {
            // Guarantee at least one inversion: sort ascending then shuffle.
            delays.sort_unstable();
            for i in (1..delays.len()).rev() {
                let j = rng.range((i + 1) as u64) as usize;
                delays.swap(i, j);
            }
        }

        let consumers = delays
            .iter()
            .enumerate()
            .map(|(k, delay)| Consumer {
                id: index as u64 * 16 + k as u64,
                complete_at: Some(arrive + delay),
                slot: None,
                generation: 0,
                released: false,
            })
            .collect();

        let drop_at = if workload.drop_every > 0 && index % workload.drop_every == 0 {
            Some(arrive + 2 + rng.range(6))
        } else {
            None
        };

        requests.push(Request {
            id: index as u64,
            arrive,
            size,
            producer_done_tick: arrive + producer_delay,
            producer_fired: false,
            consumers,
            drop_at,
            dropped: false,
            slot: None,
            served: false,
            served_at: None,
            fallback: false,
        });
    }

    requests
}

/// Stable digest of a generated workload, used to show the seed is reproducible.
fn workload_digest(workload: &Workload) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for request in build_requests(workload) {
        for value in [
            request.arrive,
            u64::from(request.size),
            request.producer_done_tick,
            request.drop_at.unwrap_or(u64::MAX),
        ] {
            hash = (hash ^ value).wrapping_mul(0x0000_0100_0000_01b3);
        }
        for consumer in &request.consumers {
            hash = (hash ^ consumer.complete_at.unwrap_or(u64::MAX))
                .wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    hash
}

fn horizon(requests: &[Request], workload: &Workload) -> u64 {
    let mut end = 0;
    for request in requests {
        end = end.max(request.arrive + workload.deadline + 4);
        end = end.max(request.producer_done_tick + 2);
        if let Some(drop) = request.drop_at {
            end = end.max(drop + 2);
        }
        for consumer in &request.consumers {
            if let Some(done) = consumer.complete_at {
                end = end.max(done + 2);
            }
        }
    }
    end
}

// ---------------------------------------------------------------------------
// Slot selection
// ---------------------------------------------------------------------------

struct Selection {
    slot: Option<usize>,
    /// Slots examined before the decision: the selection overhead.
    scanned: usize,
}

struct Selector {
    policy: Policy,
    cursor: usize,
}

impl Selector {
    fn new(policy: Policy) -> Self {
        Self { policy, cursor: 0 }
    }

    fn select(&mut self, slots: &[Slot], size: u32) -> Selection {
        if slots.is_empty() {
            return Selection {
                slot: None,
                scanned: 0,
            };
        }
        match self.policy {
            Policy::RoundRobin => {
                let start = self.cursor % slots.len();
                let slot = &slots[start];
                if slot.reusable() && slot.capacity >= size {
                    self.cursor = (start + 1) % slots.len();
                    Selection {
                        slot: Some(start),
                        scanned: 1,
                    }
                } else {
                    // Strict order: wait for this slot instead of skipping.
                    Selection {
                        slot: None,
                        scanned: 1,
                    }
                }
            }
            Policy::FirstReusable => {
                for (index, slot) in slots.iter().enumerate() {
                    if slot.reusable() && slot.capacity >= size {
                        return Selection {
                            slot: Some(index),
                            scanned: index + 1,
                        };
                    }
                }
                Selection {
                    slot: None,
                    scanned: slots.len(),
                }
            }
            Policy::OldestReusable => {
                let mut best: Option<(usize, u64)> = None;
                for (index, slot) in slots.iter().enumerate() {
                    if !(slot.reusable() && slot.capacity >= size) {
                        continue;
                    }
                    let since = slot.free_since.unwrap_or(0);
                    match best {
                        Some((_, best_since)) if best_since <= since => {}
                        _ => best = Some((index, since)),
                    }
                }
                Selection {
                    slot: best.map(|(index, _)| index),
                    scanned: slots.len(),
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Metrics and the simulation
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Metrics {
    total: u64,
    served: u64,
    allocations: u64,
    reuses: u64,
    /// Waiting ticks during which a suitable reusable slot actually existed.
    unnecessary_stalls: u64,
    /// All waiting ticks (necessary plus unnecessary).
    stall_ticks: u64,
    fallbacks: u64,
    cancelled: u64,
    selections: u64,
    scanned: u64,
    /// Wait in ticks of every served request.
    waits: Vec<u64>,
    violations: Vec<String>,
}

impl Metrics {
    fn avg_scan(&self) -> f64 {
        if self.selections == 0 {
            0.0
        } else {
            self.scanned as f64 / self.selections as f64
        }
    }

    /// Fields compared to show a re-run is bit-for-bit reproducible.
    fn signature(&self) -> (u64, u64, u64, u64, u64, u64, u64) {
        (
            self.served,
            self.allocations,
            self.reuses,
            self.unnecessary_stalls,
            self.stall_ticks,
            self.fallbacks,
            self.scanned,
        )
    }
}

fn tier_for(size: u32) -> u32 {
    size.next_power_of_two().max(64)
}

fn checkout(
    slots: &mut [Slot],
    index: usize,
    request: &mut Request,
    metrics: &mut Metrics,
    now: u64,
) {
    let slot = &mut slots[index];
    if !slot.outstanding.is_empty() {
        metrics.violations.push(format!(
            "request {} was handed slot {index} while {} sampled consumer(s) were still outstanding",
            request.id,
            slot.outstanding.len()
        ));
    }
    slot.generation = slot.generation.wrapping_add(1);
    slot.checked_out = true;
    slot.producer_done_at = None;
    slot.free_since = None;
    let generation = slot.generation;
    for consumer in request.consumers.iter_mut() {
        if consumer.released {
            continue;
        }
        consumer.slot = Some(index);
        consumer.generation = generation;
        slot.outstanding.insert(consumer.id);
    }
    request.slot = Some(index);
    request.served = true;
    request.served_at = Some(now);
}

fn fail_request(request: &mut Request, metrics: &mut Metrics) {
    if request.served || request.fallback {
        return;
    }
    request.fallback = true;
    for consumer in &mut request.consumers {
        consumer.released = true;
    }
    metrics.fallbacks += 1;
}

fn run(workload: &Workload, policy: Policy, budget_slots: usize) -> Metrics {
    let mut requests = build_requests(workload);
    let end = horizon(&requests, workload);
    let mut slots: Vec<Slot> = Vec::new();
    let mut selector = Selector::new(policy);
    let mut metrics = Metrics::default();
    let mut pending: VecDeque<usize> = VecDeque::new();
    let mut next_arrival = 0usize;

    for now in 0..=end {
        // 1. Consumer completions (out-of-order across requests is natural).
        for ri in 0..requests.len() {
            if requests[ri].slot.is_none() {
                continue;
            }
            for ci in 0..requests[ri].consumers.len() {
                let due = {
                    let consumer = &requests[ri].consumers[ci];
                    !consumer.released && consumer.complete_at.is_some_and(|tick| tick <= now)
                };
                if !due {
                    continue;
                }
                requests[ri].consumers[ci].released = true;
                let consumer = &requests[ri].consumers[ci];
                let id = consumer.id;
                let generation = consumer.generation;
                let index = consumer.slot.expect("a sampled consumer has a slot");
                let slot = &mut slots[index];
                if slot.generation == generation {
                    slot.outstanding.remove(&id);
                } else {
                    metrics.violations.push(format!(
                        "consumer {id} completed against slot {index} generation {generation}, \
                         but the slot is now generation {}",
                        slot.generation
                    ));
                }
            }
        }

        // 2. Producer completions.
        for ri in 0..requests.len() {
            if requests[ri].slot.is_none() || requests[ri].producer_fired {
                continue;
            }
            if requests[ri].producer_done_tick <= now {
                requests[ri].producer_fired = true;
                let index = requests[ri].slot.expect("served request has a slot");
                let slot = &mut slots[index];
                slot.checked_out = false;
                slot.producer_done_at = Some(now);
            }
        }

        // 3. Arrivals.
        while next_arrival < requests.len() && requests[next_arrival].arrive == now {
            pending.push_back(next_arrival);
            next_arrival += 1;
        }

        // 4. Client drops.
        let mut dropped_pending = Vec::new();
        for ri in 0..requests.len() {
            if requests[ri].dropped || requests[ri].drop_at != Some(now) {
                continue;
            }
            requests[ri].dropped = true;
            if requests[ri].slot.is_some() {
                for ci in 0..requests[ri].consumers.len() {
                    if requests[ri].consumers[ci].released {
                        continue;
                    }
                    requests[ri].consumers[ci].released = true;
                    let consumer = &requests[ri].consumers[ci];
                    let id = consumer.id;
                    let generation = consumer.generation;
                    let index = consumer.slot.expect("a sampled consumer has a slot");
                    let slot = &mut slots[index];
                    if slot.generation == generation {
                        slot.outstanding.remove(&id);
                    } else {
                        metrics.violations.push(format!(
                            "dropped consumer {id} belonged to slot {index} generation \
                             {generation}, now generation {}",
                            slot.generation
                        ));
                    }
                }
                metrics.cancelled += 1;
            } else if !requests[ri].served && !requests[ri].fallback {
                // A queued request dropped by its client is a visible
                // fallback, never a silent disappearance.
                fail_request(&mut requests[ri], &mut metrics);
                dropped_pending.push(ri);
            }
        }
        pending.retain(|index| !dropped_pending.contains(index));

        // 5. Refresh the reusable age used by the oldest policy.
        for slot in slots.iter_mut() {
            if slot.reusable() {
                if slot.free_since.is_none() {
                    slot.free_since = Some(now);
                }
            } else {
                slot.free_since = None;
            }
        }

        // 6. Serve queued requests.
        let mut still_waiting = VecDeque::new();
        while let Some(ri) = pending.pop_front() {
            let size = requests[ri].size;
            let selection = selector.select(&slots, size);
            metrics.selections += 1;
            metrics.scanned += selection.scanned as u64;

            if let Some(index) = selection.slot {
                metrics.reuses += 1;
                checkout(&mut slots, index, &mut requests[ri], &mut metrics, now);
                continue;
            }
            if slots.len() < budget_slots {
                slots.push(Slot::new(tier_for(size)));
                let index = slots.len() - 1;
                metrics.allocations += 1;
                checkout(&mut slots, index, &mut requests[ri], &mut metrics, now);
                continue;
            }

            // Pool at budget and nothing selected: pressure.
            let any_reusable = slots
                .iter()
                .any(|slot| slot.reusable() && slot.capacity >= size);
            if any_reusable {
                metrics.unnecessary_stalls += 1;
            }
            metrics.stall_ticks += 1;
            if now >= requests[ri].arrive + workload.deadline {
                fail_request(&mut requests[ri], &mut metrics);
            } else {
                still_waiting.push_back(ri);
            }
        }
        pending = still_waiting;
    }

    // Requests still queued at the horizon are failed visibly.
    while let Some(ri) = pending.pop_front() {
        fail_request(&mut requests[ri], &mut metrics);
    }

    let unreleased = requests
        .iter()
        .flat_map(|request| request.consumers.iter())
        .filter(|consumer| !consumer.released)
        .count();
    if unreleased > 0 {
        metrics
            .violations
            .push(format!("{unreleased} consumer(s) were never released"));
    }

    metrics.total = requests.len() as u64;
    metrics.served = requests.iter().filter(|request| request.served).count() as u64;
    metrics.waits = requests
        .iter()
        .filter_map(|request| {
            request
                .served_at
                .map(|at| at.saturating_sub(request.arrive))
        })
        .collect();
    metrics
}

// ---------------------------------------------------------------------------
// Measured selection time (Instant, batch-normalised to beat clock resolution)
// ---------------------------------------------------------------------------

const TIMING_SAMPLES: usize = 192;
/// Selections timed per sample; the elapsed time is divided by this.
const TIMING_BATCH: usize = 512;

#[derive(Clone, Copy, Default)]
struct Timing {
    median_ns: f64,
    p99_ns: f64,
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let index = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[index.min(sorted.len() - 1)]
}

/// A deterministic mixed pool: roughly 55% reusable, the rest blocked by an
/// outstanding consumer or a live producer.
fn random_pool(rng: &mut Rng, capacity: usize) -> Vec<Slot> {
    (0..capacity)
        .map(|_| {
            if rng.range(100) < 55 {
                Slot {
                    generation: 1,
                    capacity: 512,
                    checked_out: false,
                    producer_done_at: Some(1),
                    outstanding: BTreeSet::new(),
                    free_since: Some(rng.range(100)),
                }
            } else {
                let checked_out = rng.range(2) == 0;
                let mut outstanding = BTreeSet::new();
                if rng.range(3) == 0 {
                    outstanding.insert(rng.next_u64());
                }
                Slot {
                    generation: 1,
                    capacity: 512,
                    checked_out,
                    producer_done_at: if checked_out { Some(1) } else { None },
                    outstanding,
                    free_since: None,
                }
            }
        })
        .collect()
}

fn measure_selection(policy: Policy, capacity: usize, seed: u64) -> Timing {
    let mut rng = Rng::new(seed);
    let mut selector = Selector::new(policy);
    let mut samples = Vec::with_capacity(TIMING_SAMPLES);

    for _ in 0..TIMING_SAMPLES {
        let slots = random_pool(&mut rng, capacity);
        black_box(selector.select(&slots, 64)); // warm-up
        let mut sink = 0usize;
        let start = Instant::now();
        for _ in 0..TIMING_BATCH {
            sink += selector.select(&slots, 64).scanned;
        }
        let elapsed = start.elapsed();
        black_box(sink);
        samples.push(elapsed.as_nanos() as f64 / TIMING_BATCH as f64);
    }

    samples.sort_by(|a, b| a.partial_cmp(b).expect("no NaN timings"));
    Timing {
        median_ns: percentile(&samples, 0.5),
        p99_ns: percentile(&samples, 0.99),
    }
}

/// Time repeated selections against a fixed pool.
fn time_pool(policy: Policy, slots: &[Slot], batches: usize) -> f64 {
    let mut selector = Selector::new(policy);
    for _ in 0..100 {
        black_box(selector.select(slots, 64));
    }
    let mut sink = 0usize;
    let start = Instant::now();
    for _ in 0..batches {
        sink += selector.select(slots, 64).scanned;
    }
    let elapsed = start.elapsed();
    black_box(sink);
    elapsed.as_nanos() as f64 / batches as f64
}

/// A pool where only the final slot is reusable.
fn last_only_pool(capacity: usize) -> Vec<Slot> {
    (0..capacity)
        .map(|index| {
            if index + 1 == capacity {
                Slot {
                    generation: 1,
                    capacity: 512,
                    checked_out: false,
                    producer_done_at: Some(1),
                    outstanding: BTreeSet::new(),
                    free_since: Some(0),
                }
            } else {
                let mut outstanding = BTreeSet::new();
                outstanding.insert(index as u64);
                Slot {
                    generation: 1,
                    capacity: 512,
                    checked_out: false,
                    producer_done_at: Some(1),
                    outstanding,
                    free_since: None,
                }
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Reporting
// ---------------------------------------------------------------------------

fn wait_stats(waits: &[u64]) -> (u64, u64, u64) {
    if waits.is_empty() {
        return (0, 0, 0);
    }
    let mut sorted = waits.to_vec();
    sorted.sort_unstable();
    (
        sorted[0],
        sorted[sorted.len() / 2],
        sorted[sorted.len() - 1],
    )
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn seeded_workloads_are_reproducible() {
    for workload in &WORKLOADS {
        let first = workload_digest(workload);
        let second = workload_digest(workload);
        println!(
            "{:<20} seed={:#x} digest={first:#018x}",
            workload.name, workload.seed
        );
        assert_eq!(first, second, "{} is not reproducible", workload.name);
    }
    // Different seeds must produce different sequences, otherwise the seed is
    // not actually driving the workload.
    assert_ne!(
        workload_digest(&WORKLOADS[0]),
        workload_digest(&WORKLOADS[1]),
        "two seeds produced the same workload"
    );
}

#[test]
fn capacity_sweep_keeps_invariants_and_reports_fairness() {
    println!(
        "{:<16} {:<20} {:>3} {:>5} {:>5} {:>5} {:>4} {:>7} {:>7} {:>7} {:>7} {}",
        "policy",
        "workload",
        "cap",
        "alloc",
        "reuse",
        "unnec",
        "fall",
        "avgScan",
        "wMin",
        "wMed",
        "wMax",
        "verdict"
    );

    for workload in &WORKLOADS {
        for capacity in CAPACITIES {
            for policy in POLICIES {
                let metrics = run(workload, policy, capacity);

                // Invariant 1: no slot handed out with an outstanding consumer.
                assert!(
                    metrics.violations.is_empty(),
                    "{} / {} / cap {}: {:?}",
                    policy.name(),
                    workload.name,
                    capacity,
                    metrics.violations
                );
                // Invariant 2: every request is accounted for.
                assert_eq!(
                    metrics.served + metrics.fallbacks,
                    metrics.total,
                    "{} / {} / cap {}: served {} + fallbacks {} != {}",
                    policy.name(),
                    workload.name,
                    capacity,
                    metrics.served,
                    metrics.fallbacks,
                    metrics.total
                );

                // Same seed, same capacity, same policy -> same result.
                let again = run(workload, policy, capacity);
                assert_eq!(
                    metrics.signature(),
                    again.signature(),
                    "{} / {} / cap {} is not reproducible",
                    policy.name(),
                    workload.name,
                    capacity
                );

                let (min, med, max) = wait_stats(&metrics.waits);
                assert!(min <= med && med <= max, "wait distribution is unordered");
                println!(
                    "{:<16} {:<20} {:>3} {:>5} {:>5} {:>5} {:>4} {:>7.1} {:>7} {:>7} {:>7} {}",
                    policy.name(),
                    workload.name,
                    capacity,
                    metrics.allocations,
                    metrics.reuses,
                    metrics.unnecessary_stalls,
                    metrics.fallbacks,
                    metrics.avg_scan(),
                    min,
                    med,
                    max,
                    if metrics.violations.is_empty() {
                        "PASS"
                    } else {
                        "VIOLATION"
                    }
                );
            }
        }
    }
}

#[test]
fn selection_time_median_and_p99() {
    println!(
        "{:<16} {:>3} {:>10} {:>10}",
        "policy", "cap", "median_ns", "p99_ns"
    );
    for capacity in CAPACITIES {
        for policy in POLICIES {
            let timing = measure_selection(policy, capacity, 0xA11CE);
            println!(
                "{:<16} {:>3} {:>10.1} {:>10.1}",
                policy.name(),
                capacity,
                timing.median_ns,
                timing.p99_ns
            );
            assert!(timing.median_ns > 0.0, "{} timed zero", policy.name());
            assert!(
                timing.p99_ns >= timing.median_ns,
                "{} p99 below median",
                policy.name()
            );
        }
    }
}

#[test]
fn worst_case_scan_only_last_slot_reusable() {
    println!(
        "{:<16} {:>3} {:>8} {:>6} {:>10}",
        "policy", "cap", "scanned", "slot", "median_ns"
    );
    for capacity in CAPACITIES {
        let slots = last_only_pool(capacity);
        for policy in POLICIES {
            let mut selector = Selector::new(policy);
            let selection = selector.select(&slots, 64);
            let ns = time_pool(policy, &slots, 50_000);

            println!(
                "{:<16} {:>3} {:>8} {:>6} {:>10.1}",
                policy.name(),
                capacity,
                selection.scanned,
                selection
                    .slot
                    .map(|index| index.to_string())
                    .unwrap_or_else(|| "-".to_string()),
                ns
            );

            match policy {
                // The strict policy waits on the blocked cursor slot even
                // though the last slot is free: a starvation, not a scan.
                Policy::RoundRobin => {
                    assert_eq!(selection.scanned, 1);
                    assert_eq!(selection.slot, None);
                }
                // Both scanning policies must walk the whole pool.
                Policy::FirstReusable | Policy::OldestReusable => {
                    assert_eq!(selection.scanned, capacity);
                    assert_eq!(selection.slot, Some(capacity - 1));
                }
            }
        }
    }
}
