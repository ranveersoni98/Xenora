// SPDX-License-Identifier: GPL-3.0-or-later

//! Independent x86-TSO reference model for shared guest memory.
//!
//! The model is a small operational machine, not a wrapper around any
//! production implementation. Each modeled thread executes its own program in
//! order and owns a FIFO store buffer. A store enters that buffer; a load
//! takes each byte from the newest buffered store covering it, or from
//! committed memory. Buffered stores may propagate to memory one at a time, at
//! any point, always oldest first. A fence and a locked read-modify-write
//! operation wait for the thread's buffer to be empty; the locked operation
//! then executes indivisibly against memory. Any interleaving of instruction
//! steps and store propagations is legal, so exhaustive exploration yields
//! exactly the observations x86-TSO permits for a bounded program.
//!
//! Memory is a dense, byte-addressed writable region. Word accesses are
//! little-endian, naturally aligned 32- or 64-bit operations. The model is
//! intentionally bounded: callers give a state limit and receive
//! [`ModelError::StateLimit`] instead of an unbounded search.

use std::collections::{BTreeSet, HashSet, VecDeque};
use std::fmt;

/// Width of one modeled memory word.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum WordWidth {
    /// A 32-bit word.
    W32,
    /// A 64-bit word.
    W64,
}

impl WordWidth {
    /// Width in bytes.
    pub const fn bytes(self) -> u64 {
        match self {
            Self::W32 => 4,
            Self::W64 => 8,
        }
    }

    /// Mask of the bits the width carries.
    pub const fn mask(self) -> u64 {
        match self {
            Self::W32 => u32::MAX as u64,
            Self::W64 => u64::MAX,
        }
    }

    /// Reduce `value` to the bits the width carries.
    pub const fn truncate(self, value: u64) -> u64 {
        value & self.mask()
    }
}

/// A dense, byte-addressed writable region.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DenseRegion {
    base: u64,
    bytes: Vec<u8>,
}

impl DenseRegion {
    /// A zero-filled region of `len` bytes starting at `base`.
    pub fn zeroed(base: u64, len: usize) -> Self {
        Self {
            base,
            bytes: vec![0; len],
        }
    }

    /// First guest address the region covers.
    pub const fn base(&self) -> u64 {
        self.base
    }

    /// Length in bytes.
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// Whether the region covers no bytes.
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Byte offset of an aligned word access wholly inside the region.
    fn offset(&self, address: u64, width: WordWidth) -> Option<usize> {
        if !address.is_multiple_of(width.bytes()) {
            return None;
        }
        let offset = address.checked_sub(self.base)?;
        let end = offset.checked_add(width.bytes())?;
        if end > self.bytes.len() as u64 {
            return None;
        }
        usize::try_from(offset).ok()
    }

    /// Little-endian word read, or `None` when the access is unaligned or
    /// outside the region.
    pub fn read(&self, address: u64, width: WordWidth) -> Option<u64> {
        let offset = self.offset(address, width)?;
        let mut value = 0u64;
        for (index, byte) in self.bytes[offset..offset + width.bytes() as usize]
            .iter()
            .enumerate()
        {
            value |= u64::from(*byte) << (8 * index);
        }
        Some(value)
    }

    /// Little-endian word write, truncated to the width. Returns whether the
    /// access was aligned and inside the region.
    pub fn write(&mut self, address: u64, width: WordWidth, value: u64) -> bool {
        let Some(offset) = self.offset(address, width) else {
            return false;
        };
        let value = width.truncate(value);
        for index in 0..width.bytes() as usize {
            self.bytes[offset + index] = (value >> (8 * index)) as u8;
        }
        true
    }
}

/// One operation in a modeled thread's program.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Operation {
    /// Buffer a plain store.
    Store {
        /// Guest byte address.
        address: u64,
        /// Access width.
        width: WordWidth,
        /// Stored value, truncated to the width.
        value: u64,
    },
    /// Observe a plain load.
    Load {
        /// Guest byte address.
        address: u64,
        /// Access width.
        width: WordWidth,
    },
    /// Wait until the thread's store buffer is empty (x86 StoreLoad fence).
    Fence,
    /// Locked fetch-add; observes the previous word.
    AtomicAdd {
        /// Guest byte address.
        address: u64,
        /// Access width.
        width: WordWidth,
        /// Added value, truncated to the width.
        value: u64,
    },
    /// Locked compare-exchange; observes the previous word.
    AtomicCompareExchange {
        /// Guest byte address.
        address: u64,
        /// Access width.
        width: WordWidth,
        /// Expected previous value.
        expected: u64,
        /// Value written when the expectation matches.
        value: u64,
    },
}

impl Operation {
    /// A plain store.
    pub const fn store(address: u64, width: WordWidth, value: u64) -> Self {
        Self::Store {
            address,
            width,
            value,
        }
    }

    /// A plain load.
    pub const fn load(address: u64, width: WordWidth) -> Self {
        Self::Load { address, width }
    }

    /// The address and width of a memory operation, or `None` for a fence.
    pub const fn memory_access(self) -> Option<(u64, WordWidth)> {
        match self {
            Self::Fence => None,
            Self::Store { address, width, .. }
            | Self::Load { address, width }
            | Self::AtomicAdd { address, width, .. }
            | Self::AtomicCompareExchange { address, width, .. } => Some((address, width)),
        }
    }
}

/// A bounded multithreaded program: one in-order operation list per thread.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Program {
    threads: Vec<Vec<Operation>>,
}

impl Program {
    /// An empty program.
    pub fn new() -> Self {
        Self::default()
    }

    /// A program from complete thread programs.
    pub fn with_threads(threads: Vec<Vec<Operation>>) -> Self {
        Self { threads }
    }

    /// Append one thread and return the program for chaining.
    pub fn add_thread(&mut self, operations: impl IntoIterator<Item = Operation>) -> &mut Self {
        self.threads.push(operations.into_iter().collect());
        self
    }

    /// The thread programs.
    pub fn threads(&self) -> &[Vec<Operation>] {
        &self.threads
    }
}

/// One action a thread can take during a replay.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Action {
    /// Execute the next program instruction.
    Step(usize),
    /// Propagate the thread's oldest buffered store to memory.
    Drain(usize),
}

/// The values a program's loads observed, in per-thread program order.
///
/// Locked read-modify-write operations record their previous word here too,
/// because that is the value the instruction returns to the guest.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Outcome {
    observed: Vec<Vec<u64>>,
}

impl Outcome {
    /// An outcome from per-thread observation lists.
    pub fn new(observed: Vec<Vec<u64>>) -> Self {
        Self { observed }
    }

    /// One thread's observations.
    pub fn thread(&self, index: usize) -> &[u64] {
        &self.observed[index]
    }

    /// Every thread's observations.
    pub fn threads(&self) -> &[Vec<u64>] {
        &self.observed
    }
}

/// Why the model refused to produce a complete answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelError {
    /// A program accesses an address that is unaligned or outside the region.
    OutOfRange {
        /// The refused byte address.
        address: u64,
        /// The refused access width.
        width: WordWidth,
    },
    /// Exhaustive exploration exceeded the caller's state budget.
    StateLimit {
        /// The budget that was exceeded.
        limit: usize,
    },
    /// A schedule named a thread that does not exist.
    NoSuchThread {
        /// The named thread index.
        thread: usize,
    },
    /// A schedule did not run every thread to completion.
    IncompleteSchedule,
}

impl fmt::Display for ModelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutOfRange { address, width } => {
                write!(
                    f,
                    "modeled access at {address:#x} of {width:?} is out of range"
                )
            }
            Self::StateLimit { limit } => {
                write!(f, "TSO exploration exceeded its {limit}-state budget")
            }
            Self::NoSuchThread { thread } => write!(f, "schedule names missing thread {thread}"),
            Self::IncompleteSchedule => write!(f, "schedule did not complete every thread"),
        }
    }
}

impl std::error::Error for ModelError {}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct BufferedStore {
    address: u64,
    width: WordWidth,
    value: u64,
}

impl BufferedStore {
    /// The byte this store holds at `address`, or `None` when the store does
    /// not cover it.
    fn byte_at(&self, address: u64) -> Option<u8> {
        let offset = address.checked_sub(self.address)?;
        if offset >= self.width.bytes() {
            return None;
        }
        Some((self.value >> (8 * offset)) as u8)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ThreadState {
    pc: usize,
    buffer: VecDeque<BufferedStore>,
    observed: Vec<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct State {
    memory: DenseRegion,
    threads: Vec<ThreadState>,
}

impl State {
    fn initial(program: &Program, region: &DenseRegion) -> Self {
        Self {
            memory: region.clone(),
            threads: program
                .threads()
                .iter()
                .map(|_| ThreadState {
                    pc: 0,
                    buffer: VecDeque::new(),
                    observed: Vec::new(),
                })
                .collect(),
        }
    }

    fn complete(&self, program: &Program) -> bool {
        self.threads
            .iter()
            .zip(program.threads())
            .all(|(thread, operations)| thread.pc == operations.len())
    }

    fn outcome(&self) -> Outcome {
        Outcome {
            observed: self
                .threads
                .iter()
                .map(|thread| thread.observed.clone())
                .collect(),
        }
    }
}

fn validate(program: &Program, region: &DenseRegion) -> Result<(), ModelError> {
    for operation in program.threads().iter().flatten() {
        if let Some((address, width)) = operation.memory_access()
            && region.read(address, width).is_none()
        {
            return Err(ModelError::OutOfRange { address, width });
        }
    }
    Ok(())
}

/// Propagate the oldest buffered store of `thread` to memory.
fn propagate(state: &State, thread: usize) -> Option<State> {
    let store = state.threads.get(thread)?.buffer.front()?.clone();
    let mut next = state.clone();
    next.threads[thread].buffer.pop_front();
    let written = next.memory.write(store.address, store.width, store.value);
    debug_assert!(written, "validated store must remain in range");
    Some(next)
}

/// Execute one instruction of `thread`, if that thread is not finished and
/// the instruction is not waiting for its store buffer to become empty.
fn step(program: &Program, state: &State, thread: usize) -> Option<State> {
    let operation = *program
        .threads()
        .get(thread)?
        .get(state.threads.get(thread)?.pc)?;
    let mut next = state.clone();
    match operation {
        Operation::Store {
            address,
            width,
            value,
        } => {
            next.threads[thread].buffer.push_back(BufferedStore {
                address,
                width,
                value: width.truncate(value),
            });
        }
        Operation::Load { address, width } => {
            // Memory first, then overwrite every byte the thread's own store
            // buffer holds. Forwarding is per byte: a 64-bit store feeds the
            // two 32-bit halves of an overlapping load, and two 32-bit stores
            // feed one 64-bit load.
            let mut value = next.memory.read(address, width)?;
            for index in 0..width.bytes() {
                let byte_address = address + index;
                if let Some(byte) = next.threads[thread]
                    .buffer
                    .iter()
                    .rev()
                    .find_map(|store| store.byte_at(byte_address))
                {
                    let shift = 8 * index;
                    value = (value & !(0xffu64 << shift)) | (u64::from(byte) << shift);
                }
            }
            next.threads[thread].observed.push(width.truncate(value));
        }
        Operation::Fence => {
            if !next.threads[thread].buffer.is_empty() {
                return None;
            }
        }
        Operation::AtomicAdd {
            address,
            width,
            value,
        } => {
            if !next.threads[thread].buffer.is_empty() {
                return None;
            }
            let previous = next.memory.read(address, width)?;
            next.memory
                .write(address, width, previous.wrapping_add(value));
            next.threads[thread].observed.push(previous);
        }
        Operation::AtomicCompareExchange {
            address,
            width,
            expected,
            value,
        } => {
            if !next.threads[thread].buffer.is_empty() {
                return None;
            }
            let previous = next.memory.read(address, width)?;
            if previous == width.truncate(expected) {
                next.memory.write(address, width, value);
            }
            next.threads[thread].observed.push(previous);
        }
    }
    next.threads[thread].pc += 1;
    Some(next)
}

/// Every outcome x86-TSO permits for `program` over `region`.
///
/// Exhaustive over thread interleavings and store-buffer states, deduplicated
/// by complete machine state. `state_limit` bounds the search; exceeding it is
/// an explicit [`ModelError::StateLimit`], never a partial answer.
pub fn allowed_outcomes(
    program: &Program,
    region: &DenseRegion,
    state_limit: usize,
) -> Result<BTreeSet<Outcome>, ModelError> {
    validate(program, region)?;
    let initial = State::initial(program, region);
    let mut seen = HashSet::new();
    seen.insert(initial.clone());
    let mut pending = vec![initial];
    let mut outcomes = BTreeSet::new();
    while let Some(state) = pending.pop() {
        if state.complete(program) {
            outcomes.insert(state.outcome());
            continue;
        }
        for thread in 0..state.threads.len() {
            for next in [step(program, &state, thread), propagate(&state, thread)]
                .into_iter()
                .flatten()
            {
                if seen.insert(next.clone()) {
                    if seen.len() > state_limit {
                        return Err(ModelError::StateLimit { limit: state_limit });
                    }
                    pending.push(next);
                }
            }
        }
    }
    Ok(outcomes)
}

/// Replay one explicit schedule of instruction steps and store propagations.
/// The schedule must run every thread to completion.
pub fn execute(
    program: &Program,
    region: &DenseRegion,
    schedule: &[Action],
) -> Result<Outcome, ModelError> {
    validate(program, region)?;
    let mut state = State::initial(program, region);
    for action in schedule {
        let (thread, next) = match *action {
            Action::Step(thread) => (thread, step(program, &state, thread)),
            Action::Drain(thread) => (thread, propagate(&state, thread)),
        };
        if thread >= state.threads.len() {
            return Err(ModelError::NoSuchThread { thread });
        }
        state = next.ok_or(ModelError::IncompleteSchedule)?;
    }
    if !state.complete(program) {
        return Err(ModelError::IncompleteSchedule);
    }
    Ok(state.outcome())
}

/// The classic store-buffering litmus: thread 0 stores word 0 then loads word
/// 1; thread 1 stores word 1 then loads word 0. With `fenced`, each thread
/// drains its store buffer between the store and the load.
pub fn store_buffering(width: WordWidth, fenced: bool) -> Program {
    store_buffering_at(0, width, fenced)
}

/// [`store_buffering`] with its two words placed at `base` and
/// `base + width.bytes()`.
pub fn store_buffering_at(base: u64, width: WordWidth, fenced: bool) -> Program {
    let second = base + width.bytes();
    let mut program = Program::new();
    for (own, other) in [(base, second), (second, base)] {
        let mut operations = vec![Operation::store(own, width, 1)];
        if fenced {
            operations.push(Operation::Fence);
        }
        operations.push(Operation::load(other, width));
        program.add_thread(operations);
    }
    program
}

/// The message-passing litmus: thread 0 stores data then flag; thread 1 loads
/// flag then data. With `fenced`, the writer drains between the two stores.
pub fn message_passing(width: WordWidth, fenced: bool) -> Program {
    let flag = width.bytes();
    let mut writer = vec![Operation::store(0, width, 1)];
    if fenced {
        writer.push(Operation::Fence);
    }
    writer.push(Operation::store(flag, width, 1));
    let mut program = Program::new();
    program.add_thread(writer);
    program.add_thread(vec![
        Operation::load(flag, width),
        Operation::load(0, width),
    ]);
    program
}

#[cfg(test)]
mod tests {
    use super::{
        Action, DenseRegion, ModelError, Operation, Program, WordWidth, allowed_outcomes, execute,
        message_passing, store_buffering,
    };

    const LIMIT: usize = 1_000_000;

    fn region(width: WordWidth) -> DenseRegion {
        DenseRegion::zeroed(0, 4 * width.bytes() as usize)
    }

    fn outcomes(program: &Program, width: WordWidth) -> Vec<Vec<u64>> {
        allowed_outcomes(program, &region(width), LIMIT)
            .expect("bounded program")
            .into_iter()
            .map(|outcome| outcome.threads().concat())
            .collect()
    }

    #[test]
    fn dense_region_round_trips_32_and_64_bit_words() {
        let mut region = DenseRegion::zeroed(0x1000, 16);
        assert!(region.write(0x1000, WordWidth::W32, 0x1122_3344_5566_7788));
        assert_eq!(region.read(0x1000, WordWidth::W32), Some(0x5566_7788));
        assert!(region.write(0x1008, WordWidth::W64, 0x1122_3344_5566_7788));
        assert_eq!(
            region.read(0x1008, WordWidth::W64),
            Some(0x1122_3344_5566_7788)
        );
        // The untouched neighbours stay zero.
        assert_eq!(region.read(0x1004, WordWidth::W32), Some(0));
        assert_eq!(region.read(0x1000, WordWidth::W64), Some(0x5566_7788));
    }

    #[test]
    fn dense_region_refuses_unaligned_and_out_of_range_words() {
        let mut region = DenseRegion::zeroed(0x1000, 8);
        assert_eq!(region.read(0x1002, WordWidth::W32), None);
        assert!(!region.write(0x1002, WordWidth::W32, 1));
        assert_eq!(region.read(0x1004, WordWidth::W64), None);
        assert!(!region.write(0x1004, WordWidth::W64, 1));
        assert_eq!(region.read(0x1000, WordWidth::W64), Some(0));
        assert_eq!(region.read(0xff8, WordWidth::W64), None);
    }

    #[test]
    fn store_buffering_without_a_fence_permits_both_loads_zero() {
        let observed = outcomes(&store_buffering(WordWidth::W32, false), WordWidth::W32);
        assert!(observed.contains(&vec![0, 0]), "{observed:?}");
        assert!(observed.contains(&vec![1, 1]), "{observed:?}");
    }

    #[test]
    fn store_buffering_with_a_fence_forbids_both_loads_zero() {
        for width in [WordWidth::W32, WordWidth::W64] {
            let observed = outcomes(&store_buffering(width, true), width);
            assert!(!observed.contains(&vec![0, 0]), "{width:?}: {observed:?}");
            assert!(observed.contains(&vec![0, 1]), "{width:?}: {observed:?}");
            assert!(observed.contains(&vec![1, 0]), "{width:?}: {observed:?}");
        }
    }

    #[test]
    fn message_passing_preserves_store_order_without_a_fence() {
        // x86-TSO keeps stores in order, so a reader that sees the flag must
        // also see the data store that preceded it. Unlike ARM, no fence is
        // needed for this shape.
        let observed = outcomes(&message_passing(WordWidth::W32, false), WordWidth::W32);
        assert!(!observed.contains(&vec![1, 0]), "{observed:?}");
        assert!(observed.contains(&vec![1, 1]), "{observed:?}");
    }

    #[test]
    fn message_passing_with_a_fence_forbids_stale_data() {
        for width in [WordWidth::W32, WordWidth::W64] {
            let observed = outcomes(&message_passing(width, true), width);
            assert!(!observed.contains(&vec![1, 0]), "{width:?}: {observed:?}");
            assert!(observed.contains(&vec![1, 1]), "{width:?}: {observed:?}");
        }
    }

    #[test]
    fn a_load_forwards_its_threads_own_buffered_store() {
        let mut program = Program::new();
        program.add_thread([
            Operation::store(0, WordWidth::W32, 7),
            Operation::load(0, WordWidth::W32),
        ]);
        assert_eq!(outcomes(&program, WordWidth::W32), vec![vec![7]]);
    }

    #[test]
    fn atomic_add_is_indivisible_and_64_bit_clean() {
        for width in [WordWidth::W32, WordWidth::W64] {
            let mut program = Program::new();
            for _ in 0..2 {
                program.add_thread([Operation::AtomicAdd {
                    address: 0,
                    width,
                    value: 1,
                }]);
            }
            let observed = outcomes(&program, width);
            // Each thread observes the word before its own add: one sees the
            // initial zero, the other sees one, and never both zero.
            assert_eq!(observed, vec![vec![0, 1], vec![1, 0]], "{width:?}");
        }
    }

    #[test]
    fn atomic_compare_exchange_reports_the_previous_word() {
        let mut program = Program::new();
        program.add_thread([
            Operation::AtomicCompareExchange {
                address: 0,
                width: WordWidth::W32,
                expected: 0,
                value: 9,
            },
            Operation::load(0, WordWidth::W32),
        ]);
        program.add_thread([Operation::AtomicCompareExchange {
            address: 0,
            width: WordWidth::W32,
            expected: 9,
            value: 5,
        }]);
        let allowed = allowed_outcomes(&program, &region(WordWidth::W32), LIMIT).unwrap();
        // Either the first exchange wins (old 0, later load 9, second old 9) or
        // the second runs first (old 0, first old 0, later load 9). The second
        // thread never observes 9 before the first thread has stored it.
        let flattened: std::collections::BTreeSet<Vec<u64>> = allowed
            .into_iter()
            .map(|outcome| outcome.threads().concat())
            .collect();
        assert_eq!(
            flattened,
            std::collections::BTreeSet::from([vec![0, 5, 9], vec![0, 9, 0], vec![0, 9, 9],])
        );
    }

    #[test]
    fn execute_replays_one_explicit_schedule() {
        let program = store_buffering(WordWidth::W32, false);
        // Both stores stay buffered: each load misses the other thread's store.
        let outcome = execute(
            &program,
            &region(WordWidth::W32),
            &[
                Action::Step(0),
                Action::Step(1),
                Action::Step(0),
                Action::Step(1),
            ],
        )
        .unwrap();
        assert_eq!(outcome.threads(), &[vec![0], vec![0]]);
        // Propagating thread 0's store first makes thread 1's load see it.
        let outcome = execute(
            &program,
            &region(WordWidth::W32),
            &[
                Action::Step(0),
                Action::Drain(0),
                Action::Step(1),
                Action::Step(0),
                Action::Step(1),
            ],
        )
        .unwrap();
        assert_eq!(outcome.threads(), &[vec![0], vec![1]]);
        assert_eq!(
            execute(
                &program,
                &region(WordWidth::W32),
                &[Action::Step(0), Action::Step(1)]
            ),
            Err(ModelError::IncompleteSchedule)
        );
    }

    #[test]
    fn overlapping_width_stores_forward_every_byte() {
        // A load must not be reordered before an older store that overlaps it
        // just because the widths differ. x86 forwards per byte, so the 32-bit
        // halves of a buffered 64-bit store are visible to narrower loads.
        let mut program = Program::new();
        program.add_thread([
            Operation::store(0, WordWidth::W64, 0x1122_3344_5566_7788),
            Operation::load(0, WordWidth::W32),
            Operation::load(4, WordWidth::W32),
        ]);
        assert_eq!(
            outcomes(&program, WordWidth::W32),
            vec![vec![0x5566_7788, 0x1122_3344]]
        );

        // The reverse: one wide load forwards from two narrower buffered
        // stores, newest store for the high half and oldest for the low half.
        let mut program = Program::new();
        program.add_thread([
            Operation::store(0, WordWidth::W32, 0xAAAA_BBBB),
            Operation::store(4, WordWidth::W32, 0xCCCC_DDDD),
            Operation::load(0, WordWidth::W64),
        ]);
        assert_eq!(
            outcomes(&program, WordWidth::W32),
            vec![vec![0xCCCC_DDDD_AAAA_BBBB]]
        );
    }

    #[test]
    fn exploration_reports_its_state_limit() {
        let program = store_buffering(WordWidth::W32, false);
        assert_eq!(
            allowed_outcomes(&program, &region(WordWidth::W32), 1),
            Err(ModelError::StateLimit { limit: 1 })
        );
    }
}
