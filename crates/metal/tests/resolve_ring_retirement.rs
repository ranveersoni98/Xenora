// SPDX-License-Identifier: GPL-3.0-or-later

//! Synthetic CPU model of completion-safe retirement for the present-resolve
//! destination ring.
//!
//! The production ring has three textures
//! (`PRESENT_RESOLVE_DST_RING`, `crates/cli/src/runner_graphics.rs:148`) while
//! the window mailbox holds six packets
//! (`MAILBOX_QUEUE_CAPACITY`, `crates/cli/src/present_window.rs:201`). A ring
//! slot is handed out again once the resolve/copy command that wrote it
//! completed (`present_resolve_dst_for` waits only on `ring.pending[index]`,
//! `runner_graphics.rs:228-230`). The presenting command buffer that samples
//! the same texture is committed later, when the display link drains the
//! packet (`present_window.rs:1720-1727`), and `encode_present_texture`
//! requires the source not be rewritten until that buffer completes
//! (`crates/metal/src/presentation.rs:3427-3434`).
//!
//! This test is a CPU model of one FIFO command queue, not GPU execution, and
//! deliberately assumes the *strongest* ordering: the resolve for packet
//! `n + ring` is enqueued before the present of packet `n` (the present is
//! still sitting in the mailbox), so on one queue the newer texels are
//! written before the older packet reads them. Production has even less
//! ordering: the resolve commands run on the guest worker's `NativeCompute`
//! (`runner_graphics.rs:1629`) while the presenter owns a different
//! `NativeCompute` and queue (`present_window.rs:2398`), and the ring
//! textures are untracked placement-heap textures
//! (`runner_graphics.rs:213-218`, `crates/metal/src/resources.rs:840-842`), so
//! nothing synchronizes the write against the read. The second test states
//! the completion-safe rule the ring would need: retire a slot only after
//! every queued consumer of its previous contents has completed.

/// Mirrors `PRESENT_RESOLVE_DST_RING` (`runner_graphics.rs:148`).
const RING_SLOTS: usize = 3;
/// Mirrors `MAILBOX_QUEUE_CAPACITY` (`present_window.rs:201`).
const MAILBOX_DEPTH: usize = 6;

#[derive(Clone, Copy, Debug)]
enum CommandKind {
    /// A resolve/copy writes packet `generation` into `slot`.
    Resolve { slot: usize, generation: u64 },
    /// A present samples `slot` on behalf of `packet`.
    Present { slot: usize, packet: usize },
}

#[derive(Clone, Copy, Debug)]
struct Command {
    /// Monotonic completion value, exactly like a timeline fence value.
    value: u64,
    kind: CommandKind,
}

#[derive(Default)]
struct Slot {
    /// Completion value of the newest resolve into this slot.
    last_resolve: u64,
    /// Packets that reference this slot's contents but whose present has not
    /// completed yet: queued in the mailbox, encoded, or executing.
    live_consumers: usize,
    /// Texels currently stored; changed only when a resolve executes.
    contents: u64,
}

/// How a slot's readiness for reuse is decided.
#[derive(Clone, Copy)]
enum RetireRule {
    /// What `present_resolve_dst_for` does today: the slot is reusable as
    /// soon as its resolve completed. Queued presents are not consulted.
    ResolveOnly,
    /// Completion-safe: reuse only after the resolve and every consumer of
    /// the previous contents completed.
    ResolveAndPresent,
}

struct FifoQueueModel {
    slots: [Slot; RING_SLOTS],
    commands: Vec<Command>,
    completed_through: u64,
    next_value: u64,
    /// Generation observed by each present, indexed by packet.
    observed: Vec<Option<u64>>,
}

impl FifoQueueModel {
    fn new() -> Self {
        Self {
            slots: Default::default(),
            commands: Vec::new(),
            completed_through: 0,
            next_value: 1,
            observed: vec![None; MAILBOX_DEPTH],
        }
    }

    fn enqueue(&mut self, kind: CommandKind) -> u64 {
        let value = self.next_value;
        self.next_value += 1;
        self.commands.push(Command { value, kind });
        value
    }

    /// Produce packet `packet`: select the ring slot the way
    /// `ring.next % ring.dsts.len()` does, check whether the slot may be
    /// reused under `rule`, then enqueue the resolve and queue one consumer.
    fn produce(&mut self, packet: usize, rule: RetireRule) -> Result<(), &'static str> {
        assert!(packet < MAILBOX_DEPTH, "packet must fit the mailbox");
        let slot = packet % RING_SLOTS;
        let entry = &self.slots[slot];
        let resolve_done = entry.last_resolve <= self.completed_through;
        match rule {
            RetireRule::ResolveOnly if !resolve_done => return Err("resolve still pending"),
            RetireRule::ResolveAndPresent if !(resolve_done && entry.live_consumers == 0) => {
                return Err("a queued consumer still needs the previous contents");
            }
            _ => {}
        }
        let generation = packet as u64 + 1;
        let value = self.enqueue(CommandKind::Resolve { slot, generation });
        self.slots[slot].last_resolve = value;
        self.slots[slot].live_consumers += 1;
        Ok(())
    }

    /// Drain packet `packet` from the mailbox and commit its present.
    fn present(&mut self, packet: usize) {
        let slot = packet % RING_SLOTS;
        self.enqueue(CommandKind::Present { slot, packet });
    }

    /// Execute commands in completion order up to `value` (inclusive).
    fn complete_through(&mut self, value: u64) {
        while self.completed_through < value {
            let next_value = self.completed_through + 1;
            let command = self
                .commands
                .iter()
                .find(|command| command.value == next_value)
                .copied()
                .expect("commands complete contiguously");
            match command.kind {
                CommandKind::Resolve { slot, generation } => {
                    self.slots[slot].contents = generation;
                }
                CommandKind::Present { slot, packet } => {
                    self.observed[packet] = Some(self.slots[slot].contents);
                    self.slots[slot].live_consumers -= 1;
                }
            }
            self.completed_through = command.value;
        }
    }

    fn complete_all(&mut self) {
        if let Some(last) = self.commands.last().map(|command| command.value) {
            self.complete_through(last);
        }
    }
}

#[test]
fn mailbox_is_deeper_than_the_resolve_ring() {
    // The hazard exists because a burst can queue more packets than the ring
    // has slots; if this ever stops holding the finding is gone.
    assert!(MAILBOX_DEPTH > RING_SLOTS);
}

#[test]
fn resolve_only_retirement_lets_a_queued_present_observe_a_newer_packet() {
    let mut model = FifoQueueModel::new();
    // Three packets occupy one ring slot each; all three are still queued.
    for packet in 0..3 {
        model
            .produce(packet, RetireRule::ResolveOnly)
            .expect("first use of each slot");
    }
    // Only packet 0's resolve has completed; its present is still queued.
    let first_resolve = model.slots[0].last_resolve;
    model.complete_through(first_resolve);
    assert_eq!(model.observed[0], None, "packet 0 has not presented yet");

    // Packet 3 reuses slot 0, whose present for packet 0 is still queued.
    model
        .produce(3, RetireRule::ResolveOnly)
        .expect("slot 0 is considered reusable after the resolve alone");
    // The present of packet 0 is committed only now, after packet 3's write.
    model.present(0);
    model.complete_all();

    // FIFO execution: packet 3's resolve ran before packet 0's present, so
    // packet 0 presented packet 3's texels.
    assert_eq!(model.observed[0], Some(4));
    assert_ne!(
        model.observed[0],
        Some(1),
        "packet 0 observed a generation it never produced"
    );
}

#[test]
fn retiring_after_the_queued_present_keeps_each_packet_on_its_own_texels() {
    let mut model = FifoQueueModel::new();
    for packet in 0..3 {
        model
            .produce(packet, RetireRule::ResolveAndPresent)
            .expect("first use of each slot");
    }
    let first_resolve = model.slots[0].last_resolve;
    model.complete_through(first_resolve);

    // The resolve is done, but packet 0's present has not even been committed:
    // a completion-safe ring must refuse to reuse slot 0 here.
    assert_eq!(
        model.produce(3, RetireRule::ResolveAndPresent),
        Err("a queued consumer still needs the previous contents")
    );

    // Drain and complete packet 0's present, then the slot is safe.
    model.present(0);
    let first_present = model
        .commands
        .iter()
        .find(|command| matches!(command.kind, CommandKind::Present { .. }))
        .expect("present enqueued")
        .value;
    model.complete_through(first_present);
    assert_eq!(model.observed[0], Some(1));

    model
        .produce(3, RetireRule::ResolveAndPresent)
        .expect("slot 0 is retired only after its consumer completed");
    model.complete_all();
    assert_eq!(model.observed[0], Some(1));
}
