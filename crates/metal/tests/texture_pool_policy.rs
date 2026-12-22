// SPDX-License-Identifier: GPL-3.0-or-later

//! Independent synthetic benchmark for texture-pool slot-selection policies.
//!
//! This is a CPU-only model. It never creates a Metal device and says nothing
//! about GPU execution; every number in its table is a property of the model
//! below, not of hardware.
//!
//! # Model
//!
//! A bounded pool holds texture slots. A request arrives, takes a slot, and
//! attaches one or more *consumers* (command buffers that sample the texture).
//! The producer (the host that filled the texture) finishes first; consumers
//! may finish much later and in a different order. A slot may be handed to a
//! new request only after **both** the producer and the last sampled consumer
//! have completed. That is the final-consumer rule this file checks.
//!
//! Four policies decide which reusable slot a request gets:
//!
//! * [`Policy::RoundRobin`] -- the next slot in ring order, strictly. If that
//!   slot is not reusable the request waits even when another slot is free.
//! * [`Policy::FirstReusable`] -- the lowest-indexed reusable slot.
//! * [`Policy::OldestReusable`] -- the reusable slot that has been free longest.
//! * [`Policy::ProducerDoneOnly`] -- deliberately unsafe: reuses a slot as soon
//!   as the producer is done, ignoring sampled consumers. It exists only to
//!   prove the checker catches the violation.
//!
//! Each scenario injects delayed consumers, out-of-order retirement, dropped
//! requests and resource pressure (a small slot budget with a stall deadline).
//! Requests that cannot be served before the deadline, or that are dropped
//! while still queued, are counted as *fallbacks*: they never disappear
//! silently.

use std::collections::{BTreeSet, VecDeque};
use std::hint::black_box;
use std::time::Instant;

// ---------------------------------------------------------------------------
// Policies
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Policy {
    RoundRobin,
    FirstReusable,
    OldestReusable,
    ProducerDoneOnly,
}

impl Policy {
    fn name(self) -> &'static str {
        match self {
            Self::RoundRobin => "round-robin",
            Self::FirstReusable => "first-reusable",
            Self::OldestReusable => "oldest-reusable",
            Self::ProducerDoneOnly => "producer-done-only",
        }
    }

    /// The unsafe policy is the only one allowed to break the reuse gate.
    fn is_safe(self) -> bool {
        !matches!(self, Self::ProducerDoneOnly)
    }
}

const SAFE_POLICIES: [Policy; 3] = [
    Policy::RoundRobin,
    Policy::FirstReusable,
    Policy::OldestReusable,
];

// ---------------------------------------------------------------------------
// Scenario description
// ---------------------------------------------------------------------------

struct Scenario {
    name: &'static str,
    /// Slots the pool may grow to before it is under pressure.
    budget_slots: usize,
    requests: usize,
    /// Ticks between consecutive arrivals.
    interval: u64,
    /// Ticks from arrival until the producer (host) is done with the slot.
    producer_delay: u64,
    /// Per-consumer completion offsets from arrival. Unsorted on purpose in
    /// the out-of-order scenario: a later-sampled consumer may finish first.
    consumer_delays: &'static [u64],
    /// Drop every n-th request (0 disables dropping).
    drop_every: usize,
    /// Ticks a request may wait before it is failed visibly.
    deadline: u64,
    /// Requested texture sizes in KiB, cycled.
    size_cycle: &'static [u32],
}

const SCENARIOS: [Scenario; 4] = [
    Scenario {
        name: "steady-reuse",
        budget_slots: 12,
        requests: 120,
        interval: 3,
        producer_delay: 4,
        consumer_delays: &[9, 14, 6],
        drop_every: 0,
        deadline: 40,
        size_cycle: &[64, 128, 256, 64],
    },
    Scenario {
        name: "delayed-consumers",
        budget_slots: 12,
        requests: 120,
        interval: 3,
        producer_delay: 2,
        consumer_delays: &[60, 80, 45, 70],
        drop_every: 0,
        deadline: 120,
        size_cycle: &[128, 256, 64, 512],
    },
    Scenario {
        name: "out-of-order-retirement",
        budget_slots: 12,
        requests: 120,
        interval: 3,
        producer_delay: 5,
        consumer_delays: &[70, 12, 40, 6, 55],
        drop_every: 0,
        deadline: 120,
        size_cycle: &[256, 64, 128],
    },
    Scenario {
        name: "pressure-and-drops",
        budget_slots: 4,
        requests: 160,
        interval: 2,
        producer_delay: 3,
        consumer_delays: &[35, 50, 8, 44],
        drop_every: 7,
        deadline: 24,
        size_cycle: &[64, 256, 128, 512],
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
    /// Absolute completion tick; `None` means it is cancelled at a drop.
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
    fallback: bool,
}

fn build_requests(scenario: &Scenario) -> Vec<Request> {
    (0..scenario.requests)
        .map(|index| {
            let arrive = index as u64 * scenario.interval;
            let size = scenario.size_cycle[index % scenario.size_cycle.len()];
            let consumers = scenario
                .consumer_delays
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
            let drop_at = if scenario.drop_every > 0 && index % scenario.drop_every == 0 {
                Some(arrive + 6)
            } else {
                None
            };
            Request {
                id: index as u64,
                arrive,
                size,
                producer_done_tick: arrive + scenario.producer_delay,
                producer_fired: false,
                consumers,
                drop_at,
                dropped: false,
                slot: None,
                served: false,
                fallback: false,
            }
        })
        .collect()
}

fn horizon(requests: &[Request], scenario: &Scenario) -> u64 {
    let mut end = 0;
    for request in requests {
        end = end.max(request.arrive + scenario.deadline + 4);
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
            Policy::ProducerDoneOnly => {
                // Deliberately ignores `outstanding`: the unsafe policy.
                for (index, slot) in slots.iter().enumerate() {
                    if !slot.checked_out && slot.producer_done_at.is_some() && slot.capacity >= size
                    {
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
    peak_slots: usize,
    /// High-water mark of total slot capacity (KiB).
    pool_kib: u64,
    /// High-water mark of capacity held by non-reusable slots (KiB).
    live_kib: u64,
    fallbacks: u64,
    cancelled: u64,
    selections: u64,
    scanned: u64,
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

fn checkout(slots: &mut [Slot], index: usize, request: &mut Request, metrics: &mut Metrics) {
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

fn run(scenario: &Scenario, policy: Policy) -> Metrics {
    let mut requests = build_requests(scenario);
    let end = horizon(&requests, scenario);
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
                checkout(&mut slots, index, &mut requests[ri], &mut metrics);
                continue;
            }
            if slots.len() < scenario.budget_slots {
                slots.push(Slot::new(tier_for(size)));
                let index = slots.len() - 1;
                metrics.allocations += 1;
                checkout(&mut slots, index, &mut requests[ri], &mut metrics);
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
            if now >= requests[ri].arrive + scenario.deadline {
                fail_request(&mut requests[ri], &mut metrics);
            } else {
                still_waiting.push_back(ri);
            }
        }
        pending = still_waiting;

        // 7. Memory high-water marks.
        let pool: u64 = slots.iter().map(|slot| slot.capacity as u64).sum();
        let live: u64 = slots
            .iter()
            .filter(|slot| !slot.reusable())
            .map(|slot| slot.capacity as u64)
            .sum();
        metrics.peak_slots = metrics.peak_slots.max(slots.len());
        metrics.pool_kib = metrics.pool_kib.max(pool);
        metrics.live_kib = metrics.live_kib.max(live);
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
    metrics
}

// ---------------------------------------------------------------------------
// Selection-overhead microbenchmark
// ---------------------------------------------------------------------------

/// Reusable-only pool used to time a single selection without simulation noise.
fn selection_overhead_ns(policy: Policy) -> f64 {
    let slots: Vec<Slot> = (0..64)
        .map(|index| Slot {
            generation: 1,
            capacity: 512,
            checked_out: false,
            producer_done_at: Some(1),
            outstanding: BTreeSet::new(),
            free_since: Some(index as u64),
        })
        .collect();
    let mut selector = Selector::new(policy);
    for _ in 0..1_000 {
        black_box(selector.select(&slots, 64));
    }
    const ITERATIONS: u32 = 100_000;
    let start = Instant::now();
    let mut sink = 0usize;
    for _ in 0..ITERATIONS {
        sink += selector.select(&slots, 64).scanned;
    }
    let elapsed = start.elapsed();
    black_box(sink);
    elapsed.as_nanos() as f64 / f64::from(ITERATIONS)
}

// ---------------------------------------------------------------------------
// Reporting
// ---------------------------------------------------------------------------

struct Row {
    policy: &'static str,
    scenario: &'static str,
    allocations: u64,
    reuses: u64,
    unnecessary_stalls: u64,
    stall_ticks: u64,
    peak_slots: usize,
    pool_kib: u64,
    live_kib: u64,
    fallbacks: u64,
    cancelled: u64,
    avg_scan: f64,
    verdict: &'static str,
}

impl Row {
    fn new(policy: Policy, scenario: &Scenario, metrics: &Metrics) -> Self {
        Self {
            policy: policy.name(),
            scenario: scenario.name,
            allocations: metrics.allocations,
            reuses: metrics.reuses,
            unnecessary_stalls: metrics.unnecessary_stalls,
            stall_ticks: metrics.stall_ticks,
            peak_slots: metrics.peak_slots,
            pool_kib: metrics.pool_kib,
            live_kib: metrics.live_kib,
            fallbacks: metrics.fallbacks,
            cancelled: metrics.cancelled,
            avg_scan: metrics.avg_scan(),
            verdict: if metrics.violations.is_empty() {
                "PASS"
            } else {
                "VIOLATION"
            },
        }
    }
}

fn print_table(rows: &[Row]) {
    println!(
        "{:<18} {:<24} {:>6} {:>5} {:>6} {:>6} {:>5} {:>7} {:>7} {:>5} {:>4} {:>8} {}",
        "policy",
        "scenario",
        "alloc",
        "reuse",
        "unnec",
        "stall",
        "slots",
        "poolKiB",
        "liveKiB",
        "fall",
        "drop",
        "avgScan",
        "verdict"
    );
    for row in rows {
        println!(
            "{:<18} {:<24} {:>6} {:>5} {:>6} {:>6} {:>5} {:>7} {:>7} {:>5} {:>4} {:>8.1} {}",
            row.policy,
            row.scenario,
            row.allocations,
            row.reuses,
            row.unnecessary_stalls,
            row.stall_ticks,
            row.peak_slots,
            row.pool_kib,
            row.live_kib,
            row.fallbacks,
            row.cancelled,
            row.avg_scan,
            row.verdict
        );
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn pool_policies_preserve_final_consumer_completion() {
    println!("selection overhead (64-slot reusable pool, debug build):");
    for policy in SAFE_POLICIES {
        println!(
            "  {:<18} {:>8.1} ns/selection",
            policy.name(),
            selection_overhead_ns(policy)
        );
    }

    let mut rows = Vec::new();
    for scenario in &SCENARIOS {
        for policy in SAFE_POLICIES {
            let metrics = run(scenario, policy);
            assert!(
                metrics.violations.is_empty(),
                "{} / {}: {:?}",
                policy.name(),
                scenario.name,
                metrics.violations
            );
            assert_eq!(
                metrics.served + metrics.fallbacks,
                metrics.total,
                "{} / {}: a request vanished (served {} + fallbacks {} != {})",
                policy.name(),
                scenario.name,
                metrics.served,
                metrics.fallbacks,
                metrics.total
            );
            rows.push(Row::new(policy, scenario, &metrics));
        }
    }
    println!();
    print_table(&rows);

    // The strict policy must actually demonstrate the avoidable wait the
    // looser policies avoid, otherwise the benchmark is not measuring it.
    let strict_unnecessary: u64 = rows
        .iter()
        .filter(|row| row.policy == Policy::RoundRobin.name())
        .map(|row| row.unnecessary_stalls)
        .sum();
    assert!(
        strict_unnecessary > 0,
        "round-robin never stalled unnecessarily; the pressure scenario is too loose"
    );
}

#[test]
fn producer_only_reuse_is_caught() {
    let mut caught = 0;
    for scenario in &SCENARIOS {
        let metrics = run(scenario, Policy::ProducerDoneOnly);
        println!(
            "{} / {}: {} violation(s), {} fallback(s), {} reuse(s)",
            Policy::ProducerDoneOnly.name(),
            scenario.name,
            metrics.violations.len(),
            metrics.fallbacks,
            metrics.reuses
        );
        if !metrics.violations.is_empty() {
            caught += 1;
            println!("  first: {}", metrics.violations[0]);
        }
    }
    assert!(
        caught > 0,
        "the deliberately unsafe policy was never caught"
    );
    assert!(
        !Policy::ProducerDoneOnly.is_safe(),
        "the unsafe policy must not be treated as safe"
    );
}
