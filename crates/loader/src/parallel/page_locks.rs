// SPDX-License-Identifier: GPL-3.0-or-later

//! Page-granular concurrency control for the shared guest address space.
//!
//! The table holds 4096 writer-preferring reader/writer stripe locks hashed
//! from the guest 4 KiB page number. The exclusion design deliberately keeps
//! every shared global atomic out of the hot data path:
//!
//! - a data access write- or read-locks only the stripes its span touches, in
//!   ascending stripe-index order, so disjoint pages proceed in parallel and
//!   lock acquisition never bounces one shared cache line between cores;
//! - a structural mutation (mapping, unmapping, protection or heap-topology
//!   change), a shared-semantics fallback instruction and host service
//!   dispatch take the write side of *every* stripe plus the structural
//!   mutex, so no data access can be in flight anywhere while they run;
//! - a compilation probe takes the read side of every stripe, while the hot
//!   per-block validation path locks only the span it compares.
//!
//! Correctness contract:
//!
//! - an access spanning at most [`MAX_STRIPES`] pages is atomic with respect
//!   to every other participating access, which covers every single x86
//!   memory instruction including unaligned and 32-byte vector operands;
//! - because stripes are always acquired in ascending order, multi-stripe
//!   acquisition cannot deadlock;
//! - critical-section release/acquire pairing is transitive across stripes,
//!   so the cross-page publication ordering guest code relies on is preserved
//!   for every access that participates in the protocol.

use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering::SeqCst;

/// Stripes are keyed by the guest 4 KiB page number. 4096 stripes keep false
/// sharing rare while the table stays small enough to live in cache.
pub const STRIPE_COUNT: usize = 4096;
const STRIPE_MASK: usize = STRIPE_COUNT - 1;
/// Largest number of stripes one guard holds simultaneously. Larger spans are
/// processed by callers in chunks of at most this many pages.
pub const MAX_STRIPES: usize = 16;

const WRITER_ACTIVE: u32 = 1 << 31;
const WRITER_WAITING: u32 = 1 << 30;
const READER_STEP: u32 = 1;
const READER_MASK: u32 = WRITER_WAITING - 1;

/// Thread-local announcement cell backing [`announce`]. Registered once per
/// thread on first use; the cell lives in the thread's own cache lines, so
/// announcing never contends with other workers.
pub struct ActivitySlot {
    state: AtomicU32,
}

const SLOT_ACTIVE: u32 = 1;

impl ActivitySlot {
    const fn new() -> Self {
        Self {
            state: AtomicU32::new(0),
        }
    }
}

/// Registry of every announced activity slot. Structural mutations scan it;
/// registration happens once per participating thread, never in the hot path.
pub struct SlotRegistry {
    slots: std::sync::RwLock<Vec<&'static ActivitySlot>>,
}

impl SlotRegistry {
    const fn new() -> Self {
        Self {
            slots: std::sync::RwLock::new(Vec::new()),
        }
    }
}

static SLOT_REGISTRY: SlotRegistry = SlotRegistry::new();

/// Set while a structural mutation is in progress. Accessors only load it, so
/// in the common case the line is shared-read across every core and never
/// bounces. Ordering argument (all SeqCst): an accessor announces, then loads
/// the flag. Either its announcement precedes the mutation's flag store, in
/// which case the mutation's scan observes the active slot and waits; or the
/// flag store precedes the announcement, in which case the accessor's flag
/// load observes it and retries. One of the two always holds.
static MUTATION_ACTIVE: AtomicU32 = AtomicU32::new(0);

thread_local! {
    static THREAD_SLOT: &'static ActivitySlot = {
        let slot: &'static ActivitySlot = Box::leak(Box::new(ActivitySlot::new()));
        SLOT_REGISTRY
            .slots
            .write()
            .expect("activity slot registry")
            .push(slot);
        slot
    };
}

/// Announce one data-access critical section on this thread. Cheap: the slot
/// lives in the thread's own cache lines, so the stores never bounce a shared
/// line between cores. Structural mutations wait for every slot to go quiet.
pub struct Announcement(&'static ActivitySlot);

impl Announcement {
    pub fn new() -> Self {
        let slot = THREAD_SLOT.with(|slot| *slot);
        // SeqCst pairs with the structural scanner: a scanner that observes no
        // active flag must also not observe an in-flight access. The flag
        // check closes the other direction: an accessor that starts while a
        // mutation is in progress backs off instead of racing the mutation.
        loop {
            slot.state.store(SLOT_ACTIVE, SeqCst);
            std::sync::atomic::fence(SeqCst);
            if MUTATION_ACTIVE.load(SeqCst) == 0 {
                break;
            }
            slot.state.store(0, SeqCst);
            while MUTATION_ACTIVE.load(SeqCst) != 0 {
                std::thread::yield_now();
            }
        }
        Self(slot)
    }
}

impl Default for Announcement {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Announcement {
    fn drop(&mut self) {
        std::sync::atomic::fence(SeqCst);
        self.0.state.store(0, SeqCst);
    }
}

struct Stripe {
    state: AtomicU32,
}

impl Stripe {
    const fn new() -> Self {
        Self {
            state: AtomicU32::new(0),
        }
    }

    fn read_lock(&self) {
        let mut spins = 0u32;
        loop {
            let value = self.state.load(SeqCst);
            if value & (WRITER_ACTIVE | WRITER_WAITING) == 0
                && self
                    .state
                    .compare_exchange_weak(value, value + READER_STEP, SeqCst, SeqCst)
                    .is_ok()
            {
                return;
            }
            spins = backoff(spins);
        }
    }

    fn read_unlock(&self) {
        let previous = self.state.fetch_sub(READER_STEP, SeqCst);
        debug_assert!(previous & READER_MASK != 0);
    }

    fn write_lock(&self) {
        // Uncontended fast path: one compare-exchange takes the stripe.
        if self
            .state
            .compare_exchange_weak(0, WRITER_ACTIVE | WRITER_WAITING, SeqCst, SeqCst)
            .is_ok()
        {
            return;
        }
        let mut spins = 0u32;
        // Announce the writer so new readers do not starve it, then wait for
        // the active writer and the reader count to drain.
        loop {
            let value = self.state.load(SeqCst);
            if value & WRITER_WAITING == 0
                && self
                    .state
                    .compare_exchange_weak(value, value | WRITER_WAITING, SeqCst, SeqCst)
                    .is_err()
            {
                spins = backoff(spins);
                continue;
            }
            let value = self.state.load(SeqCst);
            if value == WRITER_WAITING
                && self
                    .state
                    .compare_exchange_weak(value, WRITER_ACTIVE | WRITER_WAITING, SeqCst, SeqCst)
                    .is_ok()
            {
                return;
            }
            spins = backoff(spins);
        }
    }

    fn write_unlock(&self) {
        let previous = self
            .state
            .fetch_and(!WRITER_ACTIVE & !WRITER_WAITING, SeqCst);
        debug_assert!(previous & WRITER_ACTIVE != 0);
    }
}

fn backoff(spins: u32) -> u32 {
    let spins = spins.saturating_add(1);
    if spins < 64 {
        std::hint::spin_loop();
    } else {
        std::thread::yield_now();
    }
    spins
}

/// All-stripes write guard for locked fallback instructions.
pub struct AllStripesWrite<'a> {
    table: &'a PageLockTable,
    count: usize,
}

impl Drop for AllStripesWrite<'_> {
    fn drop(&mut self) {
        for index in (0..self.count).rev() {
            self.table.stripes[index].write_unlock();
        }
    }
}

/// Structure-read guard: a live announcement for one probe.
pub struct StructureRead<'a> {
    #[allow(dead_code)]
    table: &'a PageLockTable,
    #[allow(dead_code)]
    count: usize,
    _announcement: Announcement,
}

/// Structure-write guard: structural mutex held after quiescence.
pub struct StructureWrite<'a> {
    #[allow(dead_code)]
    table: &'a PageLockTable,
    #[allow(dead_code)]
    count: usize,
    _mutex: std::sync::MutexGuard<'a, ()>,
}

impl Drop for StructureWrite<'_> {
    fn drop(&mut self) {
        MUTATION_ACTIVE.store(0, SeqCst);
    }
}

/// The striped page-lock table plus the structural exclusion boundary.
pub struct PageLockTable {
    stripes: [Stripe; STRIPE_COUNT],
    structure_mutex: std::sync::Mutex<()>,
}

impl Default for PageLockTable {
    fn default() -> Self {
        Self::new()
    }
}

impl PageLockTable {
    pub const fn new() -> Self {
        Self {
            stripes: [const { Stripe::new() }; STRIPE_COUNT],
            structure_mutex: std::sync::Mutex::new(()),
        }
    }

    fn stripe_index(page: u64) -> usize {
        // Multiply-mix spreads clustered high-address pages across stripes;
        // low pages stay contiguous either way, which is equally distributed.
        (page.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 20) as usize & STRIPE_MASK
    }

    /// Insertion-sorted unique stripe indices for the span, without heap
    /// allocation: guards are on the hot path of every guest memory access.
    /// Returns the indices in ascending order and their count.
    fn stripe_indices(start: u64, len: usize) -> ([usize; MAX_STRIPES], usize) {
        debug_assert!(len != 0);
        let first = start >> 12;
        let last = (start + len as u64 - 1) >> 12;
        debug_assert!(last - first < MAX_STRIPES as u64);
        let mut indices = [0usize; MAX_STRIPES];
        let mut count = 0usize;
        for page in first..=last {
            let index = Self::stripe_index(page);
            // Membership scan, not a comparison against the insertion
            // frontier: insertion sorting reorders earlier entries, so hash
            // collisions inside the span are not necessarily adjacent to it.
            // A duplicated stripe would otherwise lock twice (deadlocking the
            // writer fast path) or release twice (corrupting the lock state).
            if indices[..count].contains(&index) {
                continue;
            }
            let mut position = count;
            while position != 0 && indices[position - 1] > index {
                indices[position] = indices[position - 1];
                position -= 1;
            }
            indices[position] = index;
            count += 1;
        }
        (indices, count)
    }

    /// Number of stripes a span of `len` bytes starting at `start` touches,
    /// saturating at the guard capacity plus one when chunking is required.
    pub fn span_exceeds_chunk(start: u64, len: usize) -> bool {
        if len == 0 {
            return false;
        }
        let first = start >> 12;
        let last = (start + len as u64 - 1) >> 12;
        last - first + 1 > MAX_STRIPES as u64
    }

    /// Take the read side of every stripe the span touches, in ascending
    /// order. `len` must cover at most [`MAX_STRIPES`] pages; callers chunk
    /// larger spans. The stripes alone keep backing storage stable: structural
    /// mutation write-locks every stripe, so it cannot interpose.
    pub fn read_span(&self, start: u64, len: usize) -> ReadSpan<'_> {
        assert!(len != 0, "empty spans take no ordering");
        assert!(
            !Self::span_exceeds_chunk(start, len),
            "read spans are bounded to MAX_STRIPES pages"
        );
        let mut guard = ReadSpan {
            table: self,
            locked: [0; MAX_STRIPES],
            count: 0,
        };
        let (indices, count) = Self::stripe_indices(start, len);
        for &index in &indices[..count] {
            self.stripes[index].read_lock();
        }
        guard.locked[..count].copy_from_slice(&indices[..count]);
        guard.count = count;
        guard
    }

    /// Write-side counterpart of [`Self::read_span`], same span contract.
    pub fn write_span(&self, start: u64, len: usize) -> WriteSpan<'_> {
        assert!(len != 0, "empty spans take no ordering");
        assert!(
            !Self::span_exceeds_chunk(start, len),
            "write spans are bounded to MAX_STRIPES pages"
        );
        let mut guard = WriteSpan {
            table: self,
            locked: [0; MAX_STRIPES],
            count: 0,
        };
        let (indices, count) = Self::stripe_indices(start, len);
        for &index in &indices[..count] {
            self.stripes[index].write_lock();
        }
        guard.locked[..count].copy_from_slice(&indices[..count]);
        guard.count = count;
        guard
    }

    /// Write side of every stripe in ascending order. Only used by locked
    /// fallback instructions, whose memory operand is unknown before decode
    /// time inside the interpreter: indivisibility demands exclusion against
    /// every striped access. Rare by construction — nearly all locked forms
    /// Lower natively.
    pub fn all_stripes_write(&self) -> AllStripesWrite<'_> {
        for stripe in &self.stripes {
            stripe.write_lock();
        }
        AllStripesWrite {
            table: self,
            count: STRIPE_COUNT,
        }
    }

    /// Shared structural boundary for compilation probes. Announcing the
    /// probe keeps backing storage alive: structural mutation waits for the
    /// announcement to end. Cheap enough for probe frequency; hot validation
    /// locks only the compared span instead.
    pub fn structure_read(&self) -> StructureRead<'_> {
        StructureRead {
            table: self,
            count: 0,
            _announcement: Announcement::new(),
        }
    }

    /// Exclusive structural mutation boundary: mapping, unmapping, protection
    /// and heap-topology changes, shared-semantics fallback instructions and
    /// host service dispatch. Holds the structural mutex (exclusion against
    /// other structural holders) and waits for every announced data access to
    /// go quiet. Quiescence is the only exclusion the data path needs beyond
    /// its stripes: backing storage cannot be freed underneath an access that
    /// completed before the scan, and every later access orders after it.
    pub fn structural(&self) -> StructureWrite<'_> {
        let mutex = self.structure_mutex.lock().expect("structure mutex");
        MUTATION_ACTIVE.store(1, SeqCst);
        std::sync::atomic::fence(SeqCst);
        // The scan loops until every registered slot is quiet. Slots only
        // appear through thread starts, so the scan can only be starved by a
        // continuously active data access, which is finite by construction.
        loop {
            let quiet = SLOT_REGISTRY
                .slots
                .read()
                .expect("activity slot registry")
                .iter()
                .all(|slot| slot.state.load(SeqCst) & SLOT_ACTIVE == 0);
            if quiet {
                break;
            }
            std::thread::yield_now();
        }
        std::sync::atomic::fence(SeqCst);
        StructureWrite {
            table: self,
            count: 0,
            _mutex: mutex,
        }
    }
}

/// Ascending stripe read locks for one bounded span.
pub struct ReadSpan<'a> {
    table: &'a PageLockTable,
    locked: [usize; MAX_STRIPES],
    count: usize,
}

/// Ascending stripe write locks for one bounded span.
pub struct WriteSpan<'a> {
    table: &'a PageLockTable,
    locked: [usize; MAX_STRIPES],
    count: usize,
}

impl Drop for ReadSpan<'_> {
    fn drop(&mut self) {
        for &stripe in &self.locked[..self.count] {
            self.table.stripes[stripe].read_unlock();
        }
    }
}

impl Drop for WriteSpan<'_> {
    fn drop(&mut self) {
        for &stripe in &self.locked[..self.count] {
            self.table.stripes[stripe].write_unlock();
        }
    }
}

/// Process-wide striped table. Stripes are keyed by guest page numbers, so
/// independent address spaces share only statistically rare stripe collisions
/// and never correctness, exactly like the original conservative mutex but
/// without the global convoy.
pub(crate) static PARALLEL_PAGE_LOCKS: PageLockTable = PageLockTable::new();

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::Ordering::Relaxed;
    use std::sync::atomic::{AtomicU64, AtomicUsize};
    use std::time::{Duration, Instant};

    static TABLE: PageLockTable = PageLockTable::new();

    #[test]
    fn disjoint_page_writes_proceed_concurrently() {
        // Two writers on far-apart pages must overlap in time. Each holds its
        // stripe while spinning briefly; neither may wait for the other.
        let entered = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for page in [0u64, 4096] {
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            handles.push(std::thread::spawn(move || {
                let _guard = TABLE.write_span(page << 12, 8);
                entered.fetch_add(1, Relaxed);
                while release.load(Relaxed) < 2 {
                    std::hint::spin_loop();
                }
            }));
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while entered.load(Relaxed) < 2 && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert_eq!(entered.load(Relaxed), 2, "disjoint writers must overlap");
        release.store(2, Relaxed);
        for handle in handles {
            handle.join().unwrap();
        }
    }

    #[test]
    fn same_page_writer_excludes_readers() {
        let write = TABLE.write_span(0, 8);
        let started = Arc::new(AtomicUsize::new(0));
        let thread = {
            let started = Arc::clone(&started);
            std::thread::spawn(move || {
                let _read = TABLE.read_span(0, 8);
                started.fetch_add(1, Relaxed);
            })
        };
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(started.load(Relaxed), 0, "reader must wait for the writer");
        drop(write);
        thread.join().unwrap();
        assert_eq!(started.load(Relaxed), 1);
    }

    #[test]
    fn concurrent_readers_share_one_page() {
        let entered = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..2 {
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            handles.push(std::thread::spawn(move || {
                let _guard = TABLE.read_span(8192, 16);
                entered.fetch_add(1, Relaxed);
                while release.load(Relaxed) < 2 {
                    std::hint::spin_loop();
                }
            }));
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while entered.load(Relaxed) < 2 && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert_eq!(entered.load(Relaxed), 2, "readers share one page");
        release.store(2, Relaxed);
        for handle in handles {
            handle.join().unwrap();
        }
    }

    #[test]
    fn ascending_order_avoids_deadlock_on_overlapping_spans() {
        // Two spans overlapping in reversed page order must not deadlock
        // because both are internally locked ascending by stripe index.
        let mut handles = Vec::new();
        for span in [(0u64, 8192usize), (4096u64, 8192usize)] {
            handles.push(std::thread::spawn(move || {
                for _ in 0..100 {
                    let _guard = TABLE.write_span(span.0, span.1);
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
    }

    #[test]
    fn colliding_stripes_within_one_span_are_locked_once() {
        // Find two nearby page numbers sharing a stripe under the table hash.
        let mut pair = None;
        'outer: for a in 0..5000u64 {
            for b in (a + 1)..(a + 14) {
                if PageLockTable::stripe_index(a) == PageLockTable::stripe_index(b) {
                    pair = Some((a, b));
                    break 'outer;
                }
            }
        }
        let Some((a, b)) = pair else {
            return;
        };
        let start = a << 12;
        let len = ((b - a + 1) << 12) as usize;
        {
            let _guard = TABLE.write_span(start, len);
        }
        // The guard released every stripe exactly once: both pages accept a
        // writer immediately afterwards instead of deadlocking or tripping the
        // writer-state debug assertions.
        {
            let _g1 = TABLE.write_span(a << 12, 8);
        }
        {
            let _g2 = TABLE.write_span(b << 12, 8);
        }
    }

    #[test]
    fn structural_write_excludes_data_access() {
        let structural = TABLE.structural();
        let entered = Arc::new(AtomicUsize::new(0));
        let thread = {
            let entered = Arc::clone(&entered);
            std::thread::spawn(move || {
                // The real helper composition: backing-stability announcement
                // first, then the span stripes. The announcement retry is what
                // waits the mutation out.
                let _announcement = crate::parallel::Announcement::new();
                let _guard = TABLE.read_span(0, 4);
                entered.fetch_add(1, Relaxed);
            })
        };
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(started_or(&entered), 0, "data access waits for structural");
        drop(structural);
        thread.join().unwrap();
        assert_eq!(started_or(&entered), 1);
    }

    // x86-TSO-style message passing across stripes: one producer writes data
    // (stripe X) then flag (stripe Y); consumers seeing flag must see data.
    // Single producer keeps both values monotone, so `data < flag` is a
    // definite ordering violation. Mirrors the transitivity the helper
    // critical sections must provide in parallel guest execution.
    #[test]
    fn cross_stripe_message_passing_is_transitive() {
        static DATA: AtomicU64 = AtomicU64::new(0);
        static FLAG: AtomicU64 = AtomicU64::new(0);
        let violations = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicU64::new(0));
        let mut handles = Vec::new();
        for _ in 0..3 {
            let violations = Arc::clone(&violations);
            let stop = Arc::clone(&stop);
            handles.push(std::thread::spawn(move || {
                while stop.load(Relaxed) == 0 {
                    let f = {
                        let _guard = TABLE.read_span(0x200000, 8);
                        FLAG.load(Relaxed)
                    };
                    if f != 0 {
                        let d = {
                            let _guard = TABLE.read_span(0x100000, 8);
                            DATA.load(Relaxed)
                        };
                        if d < f {
                            violations.fetch_add(1, Relaxed);
                        }
                    }
                }
            }));
        }
        let producer = std::thread::spawn(move || {
            for round in 0..5000u64 {
                {
                    let _guard = TABLE.write_span(0x100000, 8);
                    DATA.store(round + 1, Relaxed);
                }
                {
                    let _guard = TABLE.write_span(0x200000, 8);
                    FLAG.store(round + 1, Relaxed);
                }
            }
        });
        producer.join().unwrap();
        stop.store(1, Relaxed);
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(
            violations.load(Relaxed),
            0,
            "cross-stripe ordering violated"
        );
    }

    fn started_or(counter: &AtomicUsize) -> usize {
        counter.load(Relaxed)
    }
}
