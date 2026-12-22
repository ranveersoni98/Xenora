// SPDX-License-Identifier: GPL-3.0-or-later

//! Independent state-machine model of the present-resolve destination ring.
//!
//! This file is a CPU-only proof about ownership rules; it never creates a
//! Metal device and says nothing about GPU execution. It exists because the
//! short arithmetic argument in `crates/cli/src/runner_graphics.rs`
//! (`present_resolve_ring_never_reuses_a_slot_with_a_live_consumer`) assumes
//! that at most `PRESENT_RESOLVE_MAX_OUTSTANDING` packets can still reference a
//! slot, and that this live set is a contiguous suffix of packet numbers. The
//! model below makes every participant explicit and checks the invariants
//! against arbitrary, non-contiguous live sets.
//!
//! # States
//!
//! A packet walks through [`Phase`]:
//!
//! ```text
//! Resolving --publish--> Queued --present--> Presenting --complete--> Done
//!     |                    |                    |
//!     +--------------------+--------------------+--drop/cancel--> Dropped
//! ```
//!
//! `Resolving` means the resolve/copy command was submitted but may not have
//! completed. Publishing to the mailbox does **not** wait for resolve
//! completion (in the production path the packet is queued after the resolve
//! is committed, not after it completes). A `Generation` is the texel
//! content written by one resolve; it is referenced by its ring slot and by
//! every packet that has not retired yet. A slot may be handed to a new
//! generation only when its reuse gate allows it.
//!
//! # Reuse gates
//!
//! * [`Policy::CurrentResolveOnly`]: what `present_resolve_dst_for` does
//!   today -- wait for the slot's previous resolve command, nothing else.
//! * [`Policy::OracleFinalConsumer`]: wait for the resolve **and** until the
//!   final packet referencing the previous contents has completed. The
//!   oracle additionally refuses to submit a presentation before that
//!   packet's resolve completed, modelling the cross-queue dependency the
//!   current ring does not have.
//!
//! # Invariants checked
//!
//! 1. no sampling before producer (resolve) completion;
//! 2. no overwrite before the final consumer of the old contents completes;
//! 3. no permanently stranded slot at shutdown;
//! 4. no double retirement of a packet (or double reclamation of a
//!    generation);
//! 5. no unbounded resource growth: a slot never aliases more than one live
//!    generation in the oracle (the current ring does, and the count grows
//!    with delayed consumers);
//! 6. forward progress under delayed consumers.
//!
//! The same event scripts run on both policies. The oracle must stay clean;
//! the current ring must violate the safety invariants on the same script.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Ring slots in the model. Deliberately not the production constant: the
/// proof is that no fixed ring size saves a resolve-only reuse gate when a
/// consumer may be delayed arbitrarily.
const RING_SLOTS: usize = 4;
/// Mailbox capacity (queued packets).
const MAILBOX_CAP: usize = 6;
/// Presentation command buffers allowed in flight.
const FLIGHT_LIMIT: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Policy {
    /// Reuse after the slot's resolve token completes (production today).
    CurrentResolveOnly,
    /// Reuse after the resolve and the final consumer of the old contents.
    OracleFinalConsumer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Resolving,
    Queued,
    Presenting,
    Done,
    Dropped,
}

impl Phase {
    fn terminal(self) -> bool {
        matches!(self, Self::Done | Self::Dropped)
    }
}

struct Packet {
    generation: u64,
    slot: usize,
    /// Ring epoch the packet's texture belongs to. A resolution change starts
    /// a new epoch; packets from an old epoch keep their own texture and can
    /// no longer be overwritten by the new ring.
    epoch: u64,
    phase: Phase,
}

struct Generation {
    origin_slot: usize,
    epoch: u64,
    /// The ring slot still references these texels.
    slot_ref: bool,
    /// Packets that have not retired and still need these texels.
    consumers: BTreeSet<u64>,
    /// The resolve that wrote these texels completed.
    resolved: bool,
    freed: bool,
}

struct Resolve {
    packet: u64,
    generation: u64,
    /// Contents the resolve overwrites (and therefore must not still serve).
    previous: Option<u64>,
    completed: bool,
}

#[derive(Default)]
struct Slot {
    /// Generation the ring slot is currently assigned to.
    current: Option<u64>,
    /// Texels physically stored in the slot (last completed resolve).
    contents: Option<u64>,
    resolve: Option<Resolve>,
}

/// Violations are counters, not booleans, so a test can name the exact
/// invariant a trace breaks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Violations {
    reuse_while_consumer_live: usize,
    overwrite_before_final_consumer: usize,
    sampling_before_resolve_completion: usize,
    consumer_observed_wrong_generation: usize,
    double_retirement: usize,
    double_reclamation: usize,
    stranded_at_shutdown: usize,
}

impl Violations {
    fn total(self) -> usize {
        self.reuse_while_consumer_live
            + self.overwrite_before_final_consumer
            + self.sampling_before_resolve_completion
            + self.consumer_observed_wrong_generation
            + self.double_retirement
            + self.double_reclamation
            + self.stranded_at_shutdown
    }
}

#[derive(Clone, Copy, Debug)]
enum Op {
    Produce,
    CompleteResolve,
    Publish,
    Present(usize),
    CompletePresent(usize),
    Drop(usize),
    ChangeResolution,
    Cancel,
}

struct Model {
    policy: Policy,
    slots: Vec<Slot>,
    packets: BTreeMap<u64, Packet>,
    generations: BTreeMap<u64, Generation>,
    mailbox: VecDeque<u64>,
    inflight: Vec<u64>,
    /// Resolves whose ring was evicted by a resolution change.
    orphaned: Vec<Resolve>,
    next_packet: u64,
    next_slot: usize,
    epoch: u64,
    violations: Violations,
    /// Largest number of live generations ever sharing one slot.
    max_aliases_per_slot: usize,
    /// Largest number of live generations overall.
    max_live_generations: usize,
    /// Largest number of non-terminal packets overall.
    max_live_packets: usize,
}

impl Model {
    fn new(policy: Policy) -> Self {
        Self {
            policy,
            slots: (0..RING_SLOTS).map(|_| Slot::default()).collect(),
            packets: BTreeMap::new(),
            generations: BTreeMap::new(),
            mailbox: VecDeque::new(),
            inflight: Vec::new(),
            orphaned: Vec::new(),
            next_packet: 0,
            next_slot: 0,
            epoch: 0,
            violations: Violations::default(),
            max_aliases_per_slot: 0,
            max_live_generations: 0,
            max_live_packets: 0,
        }
    }

    fn apply(&mut self, op: Op) {
        match op {
            Op::Produce => {
                self.produce();
            }
            Op::CompleteResolve => {
                self.complete_resolve();
            }
            Op::Publish => {
                self.publish();
            }
            Op::Present(index) => {
                self.present(index);
            }
            Op::CompletePresent(index) => {
                self.complete_present(index);
            }
            Op::Drop(index) => {
                self.drop_queued(index);
            }
            Op::ChangeResolution => self.change_resolution(),
            Op::Cancel => self.cancel_queued(),
        }
        self.measure();
    }

    fn measure(&mut self) {
        let mut per_slot = [0usize; RING_SLOTS];
        let mut live = 0usize;
        for generation in self.generations.values() {
            if generation.freed {
                continue;
            }
            live += 1;
            if generation.epoch == self.epoch {
                per_slot[generation.origin_slot] += 1;
            }
        }
        self.max_live_generations = self.max_live_generations.max(live);
        let live_packets = self
            .packets
            .values()
            .filter(|packet| !packet.phase.terminal())
            .count();
        self.max_live_packets = self.max_live_packets.max(live_packets);
        self.max_aliases_per_slot = self
            .max_aliases_per_slot
            .max(per_slot.into_iter().max().unwrap_or(0));
    }

    /// Submit a resolve into the next ring slot, if the reuse gate allows it.
    fn produce(&mut self) -> bool {
        let slot = self.next_slot % RING_SLOTS;
        if self.slots[slot]
            .resolve
            .as_ref()
            .is_some_and(|resolve| !resolve.completed)
        {
            // Both policies wait on the previous resolve token.
            return false;
        }
        if self.policy == Policy::OracleFinalConsumer
            && self.slots[slot]
                .current
                .and_then(|generation| self.generations.get(&generation))
                .is_some_and(|generation| !generation.consumers.is_empty())
        {
            return false;
        }
        let previous = self.slots[slot].current;
        if let Some(previous) = previous {
            if let Some(generation) = self.generations.get_mut(&previous) {
                generation.slot_ref = false;
                if generation.consumers.is_empty() {
                    if generation.freed {
                        self.violations.double_reclamation += 1;
                    } else {
                        generation.freed = true;
                    }
                } else {
                    // The slot is reclaimed while its old texels still have
                    // a live consumer: only the resolve-only gate gets here.
                    self.violations.reuse_while_consumer_live += 1;
                }
            }
        }
        self.slots[slot].resolve = None;
        let packet = self.next_packet;
        self.next_packet += 1;
        let generation = packet + 1;
        self.packets.insert(
            packet,
            Packet {
                generation,
                slot,
                epoch: self.epoch,
                phase: Phase::Resolving,
            },
        );
        self.generations.insert(
            generation,
            Generation {
                origin_slot: slot,
                epoch: self.epoch,
                slot_ref: true,
                consumers: BTreeSet::from([packet]),
                resolved: false,
                freed: false,
            },
        );
        self.slots[slot].current = Some(generation);
        self.slots[slot].resolve = Some(Resolve {
            packet,
            generation,
            previous,
            completed: false,
        });
        self.next_slot += 1;
        true
    }

    /// Complete the oldest outstanding resolve, wherever it lives.
    fn complete_resolve(&mut self) -> bool {
        enum Location {
            Slot(usize),
            Orphan(usize),
        }
        let mut oldest: Option<(u64, Location)> = None;
        for (index, slot) in self.slots.iter().enumerate() {
            if let Some(resolve) = &slot.resolve
                && !resolve.completed
                && oldest
                    .as_ref()
                    .is_none_or(|(packet, _)| resolve.packet < *packet)
            {
                oldest = Some((resolve.packet, Location::Slot(index)));
            }
        }
        for (index, resolve) in self.orphaned.iter().enumerate() {
            if !resolve.completed
                && oldest
                    .as_ref()
                    .is_none_or(|(packet, _)| resolve.packet < *packet)
            {
                oldest = Some((resolve.packet, Location::Orphan(index)));
            }
        }
        let Some((_, location)) = oldest else {
            return false;
        };
        let resolve = match location {
            Location::Slot(index) => self.slots[index].resolve.take().expect("located resolve"),
            Location::Orphan(index) => self.orphaned.remove(index),
        };
        if let Some(previous) = resolve.previous
            && self
                .generations
                .get(&previous)
                .is_some_and(|generation| !generation.consumers.is_empty())
        {
            // The write lands on texels a presentation may still sample.
            self.violations.overwrite_before_final_consumer += 1;
        }
        if let Some(generation) = self.generations.get_mut(&resolve.generation) {
            generation.resolved = true;
        }
        if let Location::Slot(index) = location {
            self.slots[index].contents = Some(resolve.generation);
            self.slots[index].resolve = Some(Resolve {
                completed: true,
                ..resolve
            });
        }
        true
    }

    /// Publish the oldest resolving packet to the mailbox. Publication only
    /// requires that the resolve was submitted, not that it completed.
    fn publish(&mut self) -> bool {
        let Some(packet) = self
            .packets
            .iter()
            .find(|(_, packet)| packet.phase == Phase::Resolving)
            .map(|(&packet, _)| packet)
        else {
            return false;
        };
        self.packets.get_mut(&packet).expect("packet").phase = Phase::Queued;
        self.mailbox.push_back(packet);
        if self.mailbox.len() > MAILBOX_CAP {
            let dropped = self.mailbox.pop_front().expect("over capacity");
            self.retire_packet(dropped, Phase::Dropped);
        }
        true
    }

    /// Drain one mailbox packet (any index: the model does not assume FIFO or
    /// a contiguous suffix) and submit its presentation.
    fn present(&mut self, index: usize) -> bool {
        let Some(&packet) = self.mailbox.get(index) else {
            return false;
        };
        if self.inflight.len() >= FLIGHT_LIMIT {
            return false;
        }
        let resolved = self
            .packets
            .get(&packet)
            .and_then(|packet| self.generations.get(&packet.generation))
            .is_some_and(|generation| generation.resolved);
        if !resolved {
            if self.policy == Policy::OracleFinalConsumer {
                // A completion-safe consumer waits for the producing resolve.
                return false;
            }
            self.violations.sampling_before_resolve_completion += 1;
        }
        self.mailbox.remove(index);
        self.packets.get_mut(&packet).expect("packet").phase = Phase::Presenting;
        self.inflight.push(packet);
        true
    }

    /// Complete one in-flight presentation and check what it sampled.
    fn complete_present(&mut self, index: usize) -> bool {
        if index >= self.inflight.len() {
            return false;
        }
        let packet = self.inflight.remove(index);
        let entry = self.packets.get(&packet).expect("packet");
        // A packet from an evicted epoch owns its texture outright: the new
        // ring's slot at the same index is a different texture. Only a packet
        // in the current epoch can observe a slot's overwritten contents.
        let observed = if entry.epoch == self.epoch {
            self.slots[entry.slot].contents.unwrap_or(entry.generation)
        } else {
            entry.generation
        };
        if observed != entry.generation {
            self.violations.consumer_observed_wrong_generation += 1;
        }
        self.retire_packet(packet, Phase::Done);
        true
    }

    fn drop_queued(&mut self, index: usize) -> bool {
        if index >= self.mailbox.len() {
            return false;
        }
        let packet = self.mailbox.remove(index).expect("indexed packet");
        self.retire_packet(packet, Phase::Dropped);
        true
    }

    fn cancel_queued(&mut self) {
        while let Some(packet) = self.mailbox.pop_front() {
            self.retire_packet(packet, Phase::Dropped);
        }
    }

    /// Evict the current extent's ring. Packets retain their own generation
    /// references, exactly like the production Arc clones, so a live
    /// consumer keeps its texels; the ring's slot references are dropped.
    fn change_resolution(&mut self) {
        for slot in &mut self.slots {
            if let Some(generation) = slot.current.take()
                && let Some(entry) = self.generations.get_mut(&generation)
            {
                entry.slot_ref = false;
                if entry.consumers.is_empty() && !entry.freed {
                    entry.freed = true;
                }
            }
            if let Some(resolve) = slot.resolve.take() {
                self.orphaned.push(resolve);
            }
            slot.contents = None;
        }
        self.next_slot = 0;
        self.epoch += 1;
    }

    fn retire_packet(&mut self, packet: u64, phase: Phase) {
        let (generation, already) = {
            let entry = self.packets.get(&packet).expect("packet");
            (entry.generation, entry.phase.terminal())
        };
        if already {
            self.violations.double_retirement += 1;
            return;
        }
        self.packets.get_mut(&packet).expect("packet").phase = phase;
        if let Some(entry) = self.generations.get_mut(&generation) {
            entry.consumers.remove(&packet);
            if entry.consumers.is_empty() && !entry.slot_ref {
                if entry.freed {
                    self.violations.double_reclamation += 1;
                } else {
                    entry.freed = true;
                }
            }
        }
    }

    /// Drain everything that can still make progress, then check quiescence.
    fn quiesce_and_shutdown(&mut self) {
        loop {
            let mut progress = false;
            while self.complete_resolve() {
                progress = true;
            }
            while self.publish() {
                progress = true;
            }
            while self.present(0) {
                progress = true;
            }
            while self.complete_present(0) {
                progress = true;
            }
            if !progress {
                break;
            }
        }
        self.measure();
        self.shutdown();
    }

    fn shutdown(&mut self) {
        for slot in &self.slots {
            if slot
                .resolve
                .as_ref()
                .is_some_and(|resolve| !resolve.completed)
            {
                self.violations.stranded_at_shutdown += 1;
            }
            if let Some(generation) = slot.current
                && self
                    .generations
                    .get(&generation)
                    .is_some_and(|entry| !entry.consumers.is_empty())
            {
                self.violations.stranded_at_shutdown += 1;
            }
        }
        for generation in self.generations.values() {
            if !generation.freed && generation.consumers.is_empty() && !generation.slot_ref {
                self.violations.stranded_at_shutdown += 1;
            }
        }
        for packet in self.packets.values() {
            if !packet.phase.terminal() {
                self.violations.stranded_at_shutdown += 1;
            }
        }
    }
}

/// Replay one script on both policies. The script is the interleaving: each
/// operation is offered to both models in the same order; an operation an
/// oracle policy refuses (because it would be unsafe) is simply a no-op
/// there, while the current policy performs it.
fn run(script: &[Op]) -> (Model, Model) {
    let mut current = Model::new(Policy::CurrentResolveOnly);
    let mut oracle = Model::new(Policy::OracleFinalConsumer);
    for &op in script {
        current.apply(op);
        oracle.apply(op);
    }
    current.quiesce_and_shutdown();
    oracle.quiesce_and_shutdown();
    (current, oracle)
}

fn assert_oracle_clean(oracle: &Model, context: &str) {
    assert_eq!(
        oracle.violations.total(),
        0,
        "{context}: the completion-gated oracle must satisfy every invariant, got {:?}",
        oracle.violations
    );
}

// ---------------------------------------------------------------------------
// Deterministic hand-written interleavings
// ---------------------------------------------------------------------------

#[test]
fn resolve_only_reuse_overwrites_texels_a_queued_present_still_needs() {
    // Fill three slots, publish all three, then leave packet 0 queued while
    // its slot is handed out again. The current gate only sees the resolve
    // token, which is already complete.
    let script = [
        Op::Produce,
        Op::CompleteResolve,
        Op::Publish,
        Op::Produce,
        Op::CompleteResolve,
        Op::Publish,
        Op::Produce,
        Op::CompleteResolve,
        Op::Publish,
        Op::Produce,
        Op::CompleteResolve,
        Op::Publish,
        // the next packet reuses slot 0
        Op::Produce,
        Op::CompleteResolve,
        Op::Publish,
        // packet 0's presentation samples the reused slot
        Op::Present(0),
        Op::CompletePresent(0),
    ];
    let (current, oracle) = run(&script);
    assert_oracle_clean(&oracle, "overwrite trace");
    assert!(current.violations.reuse_while_consumer_live >= 1);
    assert!(current.violations.overwrite_before_final_consumer >= 1);
    assert!(current.violations.consumer_observed_wrong_generation >= 1);
    assert_eq!(current.violations.sampling_before_resolve_completion, 0);
}

#[test]
fn presentation_can_be_submitted_before_the_resolve_completes() {
    // Publishing does not wait for resolve completion, so a present can be
    // encoded against texels the resolve has not written yet. The oracle
    // consumer waits; the current one does not.
    let script = [
        Op::Produce,
        Op::Publish,
        Op::Present(0),
        Op::CompleteResolve,
        Op::CompletePresent(0),
    ];
    let (current, oracle) = run(&script);
    assert_oracle_clean(&oracle, "early sampling trace");
    assert!(current.violations.sampling_before_resolve_completion >= 1);
}

#[test]
fn outstanding_consumers_need_not_form_a_contiguous_suffix() {
    // Complete the presentations of packets 1 and 2 while 0 and 3 stay live.
    // The live set {0, 3} has a hole, so any argument that only reasons about
    // "the last N packets" is not modelling this state.
    let mut current = Model::new(Policy::CurrentResolveOnly);
    let mut oracle = Model::new(Policy::OracleFinalConsumer);
    let mut script = Vec::new();
    for _ in 0..RING_SLOTS {
        script.push(Op::Produce);
        script.push(Op::CompleteResolve);
        script.push(Op::Publish);
    }
    script.extend([
        Op::Present(1),
        Op::CompletePresent(0),
        Op::Present(1), // mailbox is now [0, 2, 3]; index 1 is packet 2
        Op::CompletePresent(0),
    ]);
    for &op in &script {
        current.apply(op);
        oracle.apply(op);
    }
    // The oracle's live consumers are exactly the mailbox, with holes where
    // packets 1 and 2 retired.
    let live: BTreeSet<u64> = oracle.mailbox.iter().copied().collect();
    assert_eq!(live, BTreeSet::from([0, 3]));
    assert!(!live.is_empty());
    assert!(
        *live.iter().max().expect("nonempty") - *live.iter().min().expect("nonempty") + 1
            > live.len() as u64,
        "the live set must contain a hole for this test to mean anything"
    );
    // Even with holes, the current ring is willing to reuse a slot (the next
    // slot in rotation is slot 0, whose packet 0 is still live).
    current.apply(Op::Produce);
    current.apply(Op::CompleteResolve);
    assert!(current.violations.reuse_while_consumer_live >= 1);
    assert!(current.violations.overwrite_before_final_consumer >= 1);
    current.quiesce_and_shutdown();
    oracle.quiesce_and_shutdown();
    assert_oracle_clean(&oracle, "non-contiguous trace");
}

#[test]
fn resolution_change_keeps_live_generations_reachable() {
    // A resolution change evicts the ring while a packet is still queued.
    // The packet retains its texels (Arc clone), and when it completes the
    // generation is reclaimed exactly once -- no strand, no double free.
    let script = [
        Op::Produce,
        Op::CompleteResolve,
        Op::Publish,
        Op::Produce,
        Op::CompleteResolve,
        Op::Publish,
        Op::ChangeResolution,
        Op::Present(0),
        Op::CompletePresent(0),
        Op::Present(0),
        Op::CompletePresent(0),
    ];
    let (current, oracle) = run(&script);
    assert_oracle_clean(&oracle, "resolution-change trace");
    assert_oracle_clean(&current, "resolution-change trace (no overwrite occurred)");
}

#[test]
fn cancellation_and_supersession_release_consumers() {
    // A dropped packet stops being a consumer, so the oracle can reuse its
    // slot afterwards instead of waiting forever for a present that will
    // never come.
    let script = [
        Op::Produce,
        Op::CompleteResolve,
        Op::Publish,
        Op::Drop(0),
        Op::Produce,
        Op::CompleteResolve,
        Op::Publish,
        Op::Cancel,
    ];
    let (current, oracle) = run(&script);
    assert_oracle_clean(&oracle, "cancellation trace");
    assert_oracle_clean(&current, "cancellation trace");
}

#[test]
fn forward_progress_under_delayed_consumers() {
    // The oracle blocks while every slot has a live consumer, then proceeds
    // as soon as one consumer completes. A delayed consumer delays, but does
    // not deadlock, the producer.
    let mut oracle = Model::new(Policy::OracleFinalConsumer);
    for _ in 0..RING_SLOTS {
        oracle.apply(Op::Produce);
        oracle.apply(Op::CompleteResolve);
        oracle.apply(Op::Publish);
    }
    let before = oracle.next_packet;
    oracle.apply(Op::Produce);
    assert_eq!(
        oracle.next_packet, before,
        "all slots are live: the completion-gated ring must wait"
    );
    // Delay: complete a different packet first. Its slot is free, but the
    // producer's next slot in rotation is still held, so it keeps waiting
    // rather than skipping ahead (the production ring is round-robin).
    oracle.apply(Op::Present(1));
    oracle.apply(Op::CompletePresent(0));
    oracle.apply(Op::Produce);
    assert_eq!(oracle.next_packet, before);
    // Completing the delayed consumer in the next slot unblocks it.
    oracle.apply(Op::Present(0));
    oracle.apply(Op::CompletePresent(0));
    oracle.apply(Op::Produce);
    assert_eq!(
        oracle.next_packet,
        before + 1,
        "after the final consumer completes, a slot is reusable"
    );
    oracle.quiesce_and_shutdown();
    assert_oracle_clean(&oracle, "progress trace");
}

#[test]
fn aliasing_growth_is_unbounded_in_the_current_ring() {
    // Keep one packet alive without ever publishing it, then keep producing:
    // every reuse of its slot aliases another live generation onto the same
    // texture. The count grows with the number of delayed consumers, not
    // with the ring size. The oracle cannot enter this state.
    let mut script = Vec::new();
    for _ in 0..40 {
        script.push(Op::Produce);
        script.push(Op::CompleteResolve);
    }
    let (current, oracle) = run(&script);
    assert_oracle_clean(&oracle, "aliasing trace");
    assert_eq!(
        oracle.max_aliases_per_slot, 1,
        "the oracle holds at most one live generation per slot"
    );
    assert!(
        current.max_aliases_per_slot >= 10,
        "the current ring aliases many generations per slot, got {}",
        current.max_aliases_per_slot
    );
    assert!(current.violations.reuse_while_consumer_live >= 10);
}

// ---------------------------------------------------------------------------
// Seeded randomized interleavings
// ---------------------------------------------------------------------------

/// Deterministic PRNG (SplitMix64) so the random schedules are reproducible
/// without a dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        value ^ (value >> 31)
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }
}

fn random_script(seed: u64, length: usize) -> Vec<Op> {
    let mut rng = Rng(seed);
    let mut script = Vec::with_capacity(length);
    for _ in 0..length {
        // Weights: production and completion dominate, with occasional
        // cancellation, dropping and resolution changes.
        let op = match rng.below(100) {
            0..=29 => Op::Produce,
            30..=52 => Op::CompleteResolve,
            53..=71 => Op::Publish,
            72..=81 => Op::Present(rng.below(RING_SLOTS)),
            82..=91 => Op::CompletePresent(rng.below(FLIGHT_LIMIT)),
            92..=95 => Op::Drop(rng.below(MAILBOX_CAP)),
            96..=97 => Op::ChangeResolution,
            98..=99 => Op::Cancel,
            _ => unreachable!(),
        };
        script.push(op);
    }
    script
}

#[test]
fn seeded_random_interleavings_separate_the_two_rings() {
    let seeds: Vec<u64> = (0..32).collect();
    let mut violating_seeds = 0;
    for seed in seeds {
        let script = random_script(seed, 160);
        let (current, oracle) = run(&script);
        assert_oracle_clean(&oracle, &format!("random seed {seed}"));
        if current.violations.total() > 0 {
            violating_seeds += 1;
        }
        // Conservation: every live generation is either held by a slot or
        // by at least one live packet, so resources never exceed
        // slots + consumers. Neither model leaks at shutdown.
        assert!(current.max_live_generations <= RING_SLOTS + current.max_live_packets);
        assert!(oracle.max_live_generations <= RING_SLOTS + oracle.max_live_packets);
        assert_eq!(current.violations.stranded_at_shutdown, 0);
        assert_eq!(oracle.violations.stranded_at_shutdown, 0);
        assert_eq!(current.violations.double_retirement, 0);
        assert_eq!(current.violations.double_reclamation, 0);
    }
    assert!(
        violating_seeds >= 8,
        "expected the current ring to violate safety on several seeds, got {violating_seeds}/32"
    );
}
