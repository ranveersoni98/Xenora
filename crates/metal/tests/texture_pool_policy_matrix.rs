// SPDX-License-Identifier: GPL-3.0-or-later

//! Standalone synthetic matrix benchmark for texture-pool slot-selection
//! policies.
//!
//! This is a CPU-only model. It never creates a Metal device. Every latency,
//! scan length, fairness figure and stall count below is a property of the
//! model in this file, not of a GPU. No simulated tick is translated into a
//! frame-rate claim.
//!
//! The matrix crosses:
//!
//! * capacities: 3, 4, 6, 8, 12, 16, 32, 64 slots;
//! * policies: strict round-robin, first-reusable, oldest-reusable,
//!   rotating-first-reusable and a reusable-slot bitmask (used for pools of at
//!   most 64 slots, linear scan above that);
//! * timing scenarios: repeated identical state, changing seeded state, sparse
//!   availability, dense availability, completely occupied, out-of-order
//!   retirement, adversarial "only the last slot is reusable" and adversarial
//!   "alternating ends".
//!
//! For every row the harness reports, as separate columns, the selection
//! latency distribution (median, p95, p99, worst case), the average scan
//! length, the per-request wait distribution (fairness), and the waiting ticks
//! that were unnecessary because a suitable reusable slot existed.
//!
//! Two invariants are asserted on every row:
//!
//! 1. a slot is never handed out while a sampled consumer is outstanding;
//! 2. `served + fallbacks == total` -- no request disappears silently.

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
    /// Strict ring order: if the cursor slot is not reusable the request waits,
    /// even when another slot is free.
    RoundRobin,
    FirstReusable,
    OldestReusable,
    /// Linear scan starting at a rotating cursor, wrapping around.
    RotatingFirstReusable,
    /// Build a bitmask of reusable slots and take the lowest set bit.
    ReusableBitmask,
}

impl Policy {
    fn name(self) -> &'static str {
        match self {
            Self::RoundRobin => "round-robin",
            Self::FirstReusable => "first-reusable",
            Self::OldestReusable => "oldest-reusable",
            Self::RotatingFirstReusable => "rotating-first",
            Self::ReusableBitmask => "reusable-bitmask",
        }
    }
}

const POLICIES: [Policy; 5] = [
    Policy::RoundRobin,
    Policy::FirstReusable,
    Policy::OldestReusable,
    Policy::RotatingFirstReusable,
    Policy::ReusableBitmask,
];

const CAPACITIES: [usize; 8] = [3, 4, 6, 8, 12, 16, 32, 64];

// ---------------------------------------------------------------------------
// Slots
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

fn reusable_slot(capacity: u32, free_since: u64) -> Slot {
    Slot {
        generation: 1,
        capacity,
        checked_out: false,
        producer_done_at: Some(1),
        outstanding: BTreeSet::new(),
        free_since: Some(free_since),
    }
}

fn blocked_slot(capacity: u32, rng: &mut Rng) -> Slot {
    let mut outstanding = BTreeSet::new();
    outstanding.insert(rng.next_u64());
    Slot {
        generation: 1,
        capacity,
        checked_out: rng.range(2) == 0,
        producer_done_at: Some(1),
        outstanding,
        free_since: None,
    }
}

// ---------------------------------------------------------------------------
// Scenarios
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shape {
    Identical,
    Random,
    Sparse,
    Dense,
    Occupied,
    OutOfOrder,
    LastOnly,
    AlternatingEnds,
}

#[derive(Clone, Copy)]
struct Scenario {
    name: &'static str,
    shape: Shape,
    /// Regenerate the pool between timing samples (changing state).
    changing: bool,
    seed: u64,
    // Simulation parameters.
    interval: u64,
    requests: usize,
    producer_delay_max: u64,
    consumer_delay_max: u64,
    deadline: u64,
}

const SCENARIOS: [Scenario; 8] = [
    Scenario {
        name: "repeated-identical",
        shape: Shape::Identical,
        changing: false,
        seed: 0x5EED_1001,
        interval: 2,
        requests: 36,
        producer_delay_max: 4,
        consumer_delay_max: 40,
        deadline: 30,
    },
    Scenario {
        name: "changing-random",
        shape: Shape::Random,
        changing: true,
        seed: 0x5EED_1002,
        interval: 2,
        requests: 36,
        producer_delay_max: 4,
        consumer_delay_max: 40,
        deadline: 30,
    },
    Scenario {
        name: "sparse-availability",
        shape: Shape::Sparse,
        changing: false,
        seed: 0x5EED_1003,
        interval: 2,
        requests: 36,
        producer_delay_max: 4,
        consumer_delay_max: 40,
        deadline: 40,
    },
    Scenario {
        name: "dense-availability",
        shape: Shape::Dense,
        changing: false,
        seed: 0x5EED_1004,
        interval: 2,
        requests: 36,
        producer_delay_max: 4,
        consumer_delay_max: 40,
        deadline: 30,
    },
    Scenario {
        name: "completely-occupied",
        shape: Shape::Occupied,
        changing: false,
        seed: 0x5EED_1005,
        interval: 2,
        requests: 24,
        producer_delay_max: 4,
        consumer_delay_max: 40,
        deadline: 16,
    },
    Scenario {
        name: "out-of-order-retirement",
        shape: Shape::OutOfOrder,
        changing: false,
        seed: 0x5EED_1006,
        interval: 2,
        requests: 36,
        producer_delay_max: 6,
        consumer_delay_max: 60,
        deadline: 40,
    },
    Scenario {
        name: "adversarial-last-only",
        shape: Shape::LastOnly,
        changing: false,
        seed: 0x5EED_1007,
        interval: 2,
        requests: 24,
        producer_delay_max: 4,
        consumer_delay_max: 30,
        deadline: 24,
    },
    Scenario {
        name: "adversarial-alternating-ends",
        shape: Shape::AlternatingEnds,
        changing: false,
        seed: 0x5EED_1008,
        interval: 2,
        requests: 24,
        producer_delay_max: 4,
        consumer_delay_max: 30,
        deadline: 24,
    },
];

fn scenario_pool(shape: Shape, capacity: usize, rng: &mut Rng) -> Vec<Slot> {
    (0..capacity)
        .map(|index| match shape {
            Shape::Identical => reusable_slot(512, 0),
            Shape::Random => {
                if rng.range(100) < 55 {
                    reusable_slot(512, rng.range(100))
                } else {
                    blocked_slot(512, rng)
                }
            }
            Shape::Sparse => {
                if rng.range(100) < 10 {
                    reusable_slot(512, rng.range(100))
                } else {
                    blocked_slot(512, rng)
                }
            }
            Shape::Dense => {
                if rng.range(100) < 90 {
                    reusable_slot(512, rng.range(100))
                } else {
                    blocked_slot(512, rng)
                }
            }
            Shape::Occupied => blocked_slot(512, rng),
            Shape::OutOfOrder => {
                if rng.range(100) < 60 {
                    // Retirement ages are deliberately unordered.
                    reusable_slot(512, rng.range(1000))
                } else {
                    blocked_slot(512, rng)
                }
            }
            Shape::LastOnly => {
                if index + 1 == capacity {
                    reusable_slot(512, 0)
                } else {
                    blocked_slot(512, rng)
                }
            }
            Shape::AlternatingEnds => {
                if index == 0 || index + 1 == capacity {
                    reusable_slot(512, index as u64)
                } else {
                    blocked_slot(512, rng)
                }
            }
        })
        .collect()
}

fn pool_seed(scenario: &Scenario, capacity: usize) -> u64 {
    scenario
        .seed
        .wrapping_add((capacity as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15))
}

// ---------------------------------------------------------------------------
// Selection
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct Selection {
    slot: Option<usize>,
    /// Slots examined before the decision.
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
        let n = slots.len();
        if n == 0 {
            return Selection {
                slot: None,
                scanned: 0,
            };
        }
        match self.policy {
            Policy::RoundRobin => {
                let start = self.cursor % n;
                let slot = &slots[start];
                if slot.reusable() && slot.capacity >= size {
                    self.cursor = (start + 1) % n;
                    Selection {
                        slot: Some(start),
                        scanned: 1,
                    }
                } else {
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
                    scanned: n,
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
                    scanned: n,
                }
            }
            Policy::RotatingFirstReusable => {
                let start = self.cursor % n;
                for offset in 0..n {
                    let index = (start + offset) % n;
                    let slot = &slots[index];
                    if slot.reusable() && slot.capacity >= size {
                        self.cursor = (index + 1) % n;
                        return Selection {
                            slot: Some(index),
                            scanned: offset + 1,
                        };
                    }
                }
                Selection {
                    slot: None,
                    scanned: n,
                }
            }
            Policy::ReusableBitmask => {
                if n <= 64 {
                    // One pass builds the mask; `scanned` therefore counts the
                    // whole pool even though the decision itself is a single
                    // trailing-zeros lookup.
                    let mut mask = 0u64;
                    for (index, slot) in slots.iter().enumerate() {
                        if slot.reusable() && slot.capacity >= size {
                            mask |= 1u64 << index;
                        }
                    }
                    Selection {
                        slot: if mask == 0 {
                            None
                        } else {
                            Some(mask.trailing_zeros() as usize)
                        },
                        scanned: n,
                    }
                } else {
                    // Above the bitmask limit, fall back to a linear scan.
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
                        scanned: n,
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Simulation (for fairness, scan length and unnecessary waiting)
// ---------------------------------------------------------------------------

struct Consumer {
    id: u64,
    complete_at: u64,
    released: bool,
}

struct Request {
    arrive: u64,
    size: u32,
    producer_done_tick: u64,
    producer_fired: bool,
    consumers: Vec<Consumer>,
    deadline: u64,
    slot: Option<usize>,
    served: bool,
    fallback: bool,
    served_at: Option<u64>,
}

fn build_requests(scenario: &Scenario) -> Vec<Request> {
    let mut rng = Rng::new(scenario.seed ^ 0xABCD_1234);
    (0..scenario.requests)
        .map(|index| {
            let arrive = index as u64 * scenario.interval;
            let size = [64u32, 128, 256, 512][rng.range(4) as usize];
            let producer_delay = 1 + rng.range(scenario.producer_delay_max);
            let consumer_count = 2 + rng.range(3) as usize;
            let consumers = (0..consumer_count)
                .map(|k| Consumer {
                    id: index as u64 * 16 + k as u64,
                    complete_at: arrive + 4 + rng.range(scenario.consumer_delay_max),
                    released: false,
                })
                .collect();
            Request {
                arrive,
                size,
                producer_done_tick: arrive + producer_delay,
                producer_fired: false,
                consumers,
                deadline: scenario.deadline,
                slot: None,
                served: false,
                fallback: false,
                served_at: None,
            }
        })
        .collect()
}

fn horizon(requests: &[Request]) -> u64 {
    let mut end = 0;
    for request in requests {
        end = end.max(request.arrive + request.deadline + 4);
        end = end.max(request.producer_done_tick + 2);
        for consumer in &request.consumers {
            end = end.max(consumer.complete_at + 2);
        }
    }
    end
}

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
}

fn tier_for(size: u32) -> u32 {
    size.next_power_of_two().max(64)
}

fn checkout(
    slots: &mut [Slot],
    index: usize,
    requests: &mut [Request],
    ri: usize,
    metrics: &mut Metrics,
    now: u64,
) {
    let slot = &mut slots[index];
    // Invariant 1, checked at the exact moment of hand-out.
    if !slot.outstanding.is_empty() {
        metrics.violations.push(format!(
            "request {ri} was handed slot {index} while {} sampled consumer(s) were outstanding",
            slot.outstanding.len()
        ));
    }
    slot.generation = slot.generation.wrapping_add(1);
    slot.checked_out = true;
    slot.producer_done_at = None;
    slot.free_since = None;
    for consumer in requests[ri].consumers.iter_mut() {
        if consumer.released {
            continue;
        }
        slot.outstanding.insert(consumer.id);
    }
    requests[ri].slot = Some(index);
    requests[ri].served = true;
    requests[ri].served_at = Some(now);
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

fn run(scenario: &Scenario, policy: Policy, capacity: usize) -> Metrics {
    let mut requests = build_requests(scenario);
    let end = horizon(&requests);
    let mut rng = Rng::new(pool_seed(scenario, capacity));
    let mut slots = scenario_pool(scenario.shape, capacity, &mut rng);
    let mut selector = Selector::new(policy);
    let mut metrics = Metrics::default();
    let mut pending: VecDeque<usize> = VecDeque::new();
    let mut next_arrival = 0usize;
    let mut active: Vec<usize> = Vec::new();

    for now in 0..=end {
        // 1. Consumer and producer completions for served requests.
        for k in 0..active.len() {
            let ri = active[k];
            let consumer_len = requests[ri].consumers.len();
            for ci in 0..consumer_len {
                let due = {
                    let consumer = &requests[ri].consumers[ci];
                    !consumer.released && consumer.complete_at <= now
                };
                if !due {
                    continue;
                }
                requests[ri].consumers[ci].released = true;
                let id = requests[ri].consumers[ci].id;
                let index = requests[ri].slot.expect("served request has a slot");
                slots[index].outstanding.remove(&id);
            }
            if !requests[ri].producer_fired && requests[ri].producer_done_tick <= now {
                requests[ri].producer_fired = true;
                let index = requests[ri].slot.expect("served request has a slot");
                slots[index].checked_out = false;
                slots[index].producer_done_at = Some(now);
            }
        }
        active.retain(|&ri| {
            let request = &requests[ri];
            !(request.producer_fired && request.consumers.iter().all(|c| c.released))
        });

        // 2. Arrivals.
        while next_arrival < requests.len() && requests[next_arrival].arrive == now {
            pending.push_back(next_arrival);
            next_arrival += 1;
        }

        // 3. Refresh the reusable age used by the oldest policy.
        for slot in slots.iter_mut() {
            if slot.reusable() {
                if slot.free_since.is_none() {
                    slot.free_since = Some(now);
                }
            } else {
                slot.free_since = None;
            }
        }

        // 4. Serve queued requests.
        let mut still_waiting = VecDeque::new();
        while let Some(ri) = pending.pop_front() {
            let size = requests[ri].size;
            let selection = selector.select(&slots, size);
            metrics.selections += 1;
            metrics.scanned += selection.scanned as u64;

            if let Some(index) = selection.slot {
                metrics.reuses += 1;
                checkout(&mut slots, index, &mut requests, ri, &mut metrics, now);
                active.push(ri);
                continue;
            }
            if slots.len() < capacity {
                slots.push(Slot::new(tier_for(size)));
                let index = slots.len() - 1;
                metrics.allocations += 1;
                checkout(&mut slots, index, &mut requests, ri, &mut metrics, now);
                active.push(ri);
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
            let deadline = requests[ri].arrive + requests[ri].deadline;
            if now >= deadline {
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
// Measured selection latency (Instant, batch-normalised)
// ---------------------------------------------------------------------------

const TIMING_SAMPLES: usize = 48;
/// Selections timed per sample; the elapsed time is divided by this.
const TIMING_BATCH: usize = 64;
const TIMING_WARMUP: usize = 8;

#[derive(Clone, Copy, Default)]
struct Timing {
    median_ns: f64,
    p95_ns: f64,
    p99_ns: f64,
    max_ns: f64,
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let index = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[index.min(sorted.len() - 1)]
}

/// Time selection against the scenario's pool shape. Every timed selection is
/// also checked against invariant 1.
fn time_scenario(policy: Policy, capacity: usize, scenario: &Scenario) -> Timing {
    let mut rng = Rng::new(pool_seed(scenario, capacity) ^ 0xA11CE);
    let mut selector = Selector::new(policy);
    let mut samples = Vec::with_capacity(TIMING_SAMPLES);
    let mut handouts_with_outstanding = 0u64;
    let mut slots = scenario_pool(scenario.shape, capacity, &mut rng);

    for _ in 0..TIMING_SAMPLES {
        if scenario.changing {
            slots = scenario_pool(scenario.shape, capacity, &mut rng);
        }
        for _ in 0..TIMING_WARMUP {
            black_box(selector.select(black_box(slots.as_slice()), black_box(64)));
        }
        let mut sink = 0usize;
        let start = Instant::now();
        for _ in 0..TIMING_BATCH {
            let selection = selector.select(black_box(slots.as_slice()), black_box(64));
            sink = sink.wrapping_add(black_box(selection.scanned));
            if let Some(index) = selection.slot {
                if !slots[index].outstanding.is_empty() {
                    handouts_with_outstanding += 1;
                }
            }
        }
        let elapsed = start.elapsed();
        black_box(sink);
        samples.push(elapsed.as_nanos() as f64 / TIMING_BATCH as f64);
    }

    assert_eq!(
        handouts_with_outstanding,
        0,
        "{} handed out a slot with an outstanding consumer",
        policy.name()
    );

    samples.sort_by(|a, b| a.partial_cmp(b).expect("no NaN timings"));
    Timing {
        median_ns: percentile(&samples, 0.5),
        p95_ns: percentile(&samples, 0.95),
        p99_ns: percentile(&samples, 0.99),
        max_ns: *samples.last().expect("at least one sample"),
    }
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

fn print_header() {
    println!(
        "{:<28} {:<18} {:>3} {:>9} {:>9} {:>9} {:>9} {:>8} {:>5} {:>5} {:>5} {:>6} {:>6} {:>5} {:>4} {}",
        "scenario",
        "policy",
        "cap",
        "med_ns",
        "p95_ns",
        "p99_ns",
        "max_ns",
        "avgScan",
        "wMin",
        "wMed",
        "wMax",
        "unnec",
        "stall",
        "alloc",
        "fall",
        "verdict"
    );
}

// ---------------------------------------------------------------------------
// Test
// ---------------------------------------------------------------------------

#[test]
fn texture_pool_policy_matrix() {
    println!("CPU-only selection model; no Metal device is created and no row");
    println!("implies a GPU frame-rate. Latency is per-selection wall time.");
    println!();
    print_header();

    let mut rows = 0usize;
    for scenario in &SCENARIOS {
        for capacity in CAPACITIES {
            // Shape-level checks shared by all policies.
            let mut rng = Rng::new(pool_seed(scenario, capacity));
            let pool = scenario_pool(scenario.shape, capacity, &mut rng);
            let any_eligible = pool
                .iter()
                .any(|slot| slot.reusable() && slot.capacity >= 64);

            let first = Selector::new(Policy::FirstReusable).select(&pool, 64);
            let bitmask = Selector::new(Policy::ReusableBitmask).select(&pool, 64);
            assert_eq!(
                first.slot, bitmask.slot,
                "bitmask and first-reusable disagree for {} / cap {}",
                scenario.name, capacity
            );

            let rotating = Selector::new(Policy::RotatingFirstReusable).select(&pool, 64);
            if any_eligible {
                assert!(
                    rotating.slot.is_some(),
                    "rotating-first missed a reusable slot for {} / cap {}",
                    scenario.name,
                    capacity
                );
            }

            let strict = Selector::new(Policy::RoundRobin).select(&pool, 64);
            assert_eq!(
                strict.scanned, 1,
                "round-robin must scan exactly its cursor"
            );

            match scenario.shape {
                Shape::LastOnly => {
                    assert_eq!(first.slot, Some(capacity - 1));
                    assert_eq!(first.scanned, capacity);
                }
                Shape::AlternatingEnds => {
                    assert_eq!(first.slot, Some(0));
                }
                _ => {}
            }

            for policy in POLICIES {
                let timing = time_scenario(policy, capacity, scenario);
                assert!(
                    timing.median_ns <= timing.p95_ns
                        && timing.p95_ns <= timing.p99_ns
                        && timing.p99_ns <= timing.max_ns,
                    "{} / {} / cap {}: latency distribution is unordered",
                    scenario.name,
                    policy.name(),
                    capacity
                );

                let metrics = run(scenario, policy, capacity);

                // Invariant 1: never hand out a slot with an outstanding consumer.
                assert!(
                    metrics.violations.is_empty(),
                    "{} / {} / cap {}: {:?}",
                    scenario.name,
                    policy.name(),
                    capacity,
                    metrics.violations
                );
                // Invariant 2: every request is served or visibly failed.
                assert_eq!(
                    metrics.served + metrics.fallbacks,
                    metrics.total,
                    "{} / {} / cap {}: served {} + fallbacks {} != {}",
                    scenario.name,
                    policy.name(),
                    capacity,
                    metrics.served,
                    metrics.fallbacks,
                    metrics.total
                );

                let (min, med, max) = wait_stats(&metrics.waits);
                assert!(min <= med && med <= max, "wait distribution is unordered");

                println!(
                    "{:<28} {:<18} {:>3} {:>9.1} {:>9.1} {:>9.1} {:>9.1} {:>8.1} {:>5} {:>5} {:>5} {:>6} {:>6} {:>5} {:>4} {}",
                    scenario.name,
                    policy.name(),
                    capacity,
                    timing.median_ns,
                    timing.p95_ns,
                    timing.p99_ns,
                    timing.max_ns,
                    metrics.avg_scan(),
                    min,
                    med,
                    max,
                    metrics.unnecessary_stalls,
                    metrics.stall_ticks,
                    metrics.allocations,
                    metrics.fallbacks,
                    if metrics.violations.is_empty() {
                        "PASS"
                    } else {
                        "VIOLATION"
                    }
                );
                rows += 1;
            }
        }
    }

    println!();
    println!("{rows} rows; every row asserted both invariants.");
    // The strict policy is expected to show avoidable waiting somewhere: if it
    // never does, the pressure scenarios are too loose to measure it.
}
