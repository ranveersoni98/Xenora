    struct Status { refs: u32, identity: [u8;16], values: Vec<u64> }

    /// Lock-free publication mirror for one status array: one atomic
    /// cell per entry, published with a Release store from the drain
    /// finish path (`marker` in storage_batch_drain.rs) and observed
    /// with an Acquire load. The plain `Status::values` shadow above
    /// stays the Factory-lock-held canonical copy (the register poll
    /// handler reads it there); this mirror is what a poller holding
    /// the `Arc` handle observes without taking the Factory lock.
    /// Created at status creation, lazily on first publication for
    /// statuses inserted without one, and removed from the map when
    /// the last status reference drops (cloned handles keep the
    /// final values readable).
    type StatusPublication = Arc<[std::sync::atomic::AtomicU64]>;

    fn make_status_mirror(values: &[u64]) -> StatusPublication {
        Arc::from(
            values
                .iter()
                .map(|value| std::sync::atomic::AtomicU64::new(*value))
                .collect::<Vec<_>>(),
        )
    }

    /// Read one entry from a publication handle with an Acquire
    /// load: no Factory lock, no allocation. `None` for an
    /// out-of-range index (the locked read reports the same shape
    /// as a completed invalid-argument entry; see
    /// `status_is_complete_atomic`).
    // Lock-free poll entry points: production wiring (a poller that
    // clones the handle once and loads without the Factory lock)
    // lands with the register-side poll handler; exercised by the
    // drain tests today.
    #[allow(dead_code)]
    pub(super) fn status_value_atomic(
        publication: &StatusPublication,
        index: usize,
    ) -> Option<u64> {
        publication
            .get(index)
            .map(|cell| cell.load(std::sync::atomic::Ordering::Acquire))
    }

    /// Whether the entry has left `PENDING`, observed lock-free
    /// from a publication handle (`None` out of range).
    pub(super) fn status_is_complete_atomic(
        publication: &StatusPublication,
        index: usize,
    ) -> Option<bool> {
        status_value_atomic(publication, index).map(|value| value != PENDING)
    }

    // PHOENIX_STREAM_BATCH_V1: a request owns its file backing until it is
    // completed/cancelled. The destination is validated again at submission.
    enum Source {
        Memory(u64),
        File(Arc<ReadSource>, u64),
    }
    struct Transfer {
        source: Source,
        destination: u64,
        input: usize,
        output: usize,
        zlib: bool,
        // BCPack format number from options bits 1-4 (0: none).
        bcpack: u8,
        // Buffer size between a zlib stage and a following BCPack stage.
        intermediate: usize,
        tag: u64,
        // Structural held identity: PAGE_DESTINATION reads are held
        // for the guest's Submit / timed / poll / full-queue
        // release. Carried on the transfer itself so segregation,
        // prefix accounting and expiry never depend on a side
        // multiset keyed by a transfer tuple. For such requests
        // `destination` is a guest pointer to the page list (array
        // of u64 page bases, one per 4 KiB page touched, starting
        // at `page_offset` in the first page).
        page_destination: bool,
        // Low-16-bit page offset stripped from the request offset
        // for PAGE_DESTINATION requests (0 for plain requests).
        page_offset: usize,
    }

    // Runs the decompression stages of a compressed transfer and returns
    // the bytes produced (never more than `output`). Stage order follows
    // the console: zlib inflation first, BCPack unpacking second, so a
    // zlib+BCPack request inflates into an `intermediate`-sized buffer
    // (a stream ending short of it keeps only the bytes written) and
    // then unpacks those bytes. A lone zlib stream may likewise end
    // short of `output`; the unwritten tail is left untouched.
    fn decode_transfer_bytes(
        input: &[u8],
        output: usize,
        zlib: bool,
        bcpack: u8,
        intermediate: usize,
    ) -> Result<Vec<u8>, u64> {
        if bcpack != 0 {
            let inflated;
            let stage_src: &[u8] = if zlib {
                inflated = crate::zlib::decompress_zlib_at_most(input, intermediate)
                    .map_err(|_| DS_INVALID_DATA)?;
                &inflated
            } else {
                input
            };
            let mut decoded = vec![0; output];
            decode_bcp(bcpack, stage_src, &mut decoded).map_err(|_| DS_INVALID_DATA)?;
            Ok(decoded)
        } else if zlib {
            crate::zlib::decompress_zlib_at_most(input, output).map_err(|_| DS_INVALID_DATA)
        } else {
            Err(CIV_INVALIDARG)
        }
    }

    // Reused BCPack landing scratch for destinations that are not one
    // dense region (sparse/mapped/split spans cannot be decoded into
    // in place). Within the idle bound, length/capacity only ever grow
    // to the largest landing seen on this thread, so repeat landings
    // neither allocate nor re-zero. Capacity beyond the idle bound is
    // returned once a landing finishes, so a one-off large landing does
    // not pin its buffer for the thread's lifetime. `execute` runs on
    // the drain thread; file workers decode through
    // `decode_transfer_bytes` instead.
    std::thread_local! {
        static DS_DECODE_SCRATCH: std::cell::RefCell<Vec<u8>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    /// Idle capacity bound for `DS_DECODE_SCRATCH` (8 MiB): after a
    /// landing, retained capacity above this is released. The length is
    /// kept (truncated only to the bound) so repeat landings inside the
    /// bound hit the `len >= output` path and never re-zero.
    const DS_DECODE_SCRATCH_IDLE_BOUND: usize = 8 << 20;

    /// Runs `decode` over a zeroed scratch of `output` bytes, reusing
    /// this thread's landing buffer. After the landing finishes,
    /// capacity above `DS_DECODE_SCRATCH_IDLE_BOUND` is shrunk; at or
    /// below the bound the buffer is left untouched.
    fn with_decode_scratch<R>(
        output: usize,
        decode: impl FnOnce(&mut [u8]) -> Result<R, u64>,
    ) -> Result<R, u64> {
        DS_DECODE_SCRATCH.with(|cell| {
            let mut scratch = cell.borrow_mut();
            if scratch.capacity() < output {
                let missing = output - scratch.capacity();
                scratch.try_reserve_exact(missing).map_err(|_| E_OUTOFMEMORY)?;
            }
            if scratch.len() < output {
                scratch.resize(output, 0);
            }
            let result = decode(&mut scratch[..output]);
            if scratch.capacity() > DS_DECODE_SCRATCH_IDLE_BOUND {
                scratch.truncate(DS_DECODE_SCRATCH_IDLE_BOUND);
                scratch.shrink_to(DS_DECODE_SCRATCH_IDLE_BOUND);
            }
            result
        })
    }

    impl Transfer {
        fn cost(&self) -> usize { PENDING_REQUEST_BYTES }
        /// Structural held identity: this copy is a held
        /// PAGE_DESTINATION read (see `HeldPages` for the batch
        /// clock; the identity itself lives on the transfer).
        pub(super) fn is_held_page(&self) -> bool {
            self.page_destination
        }
        /// Staging bytes this transfer holds while it runs, charged
        /// against the staging budget (`StagingScheduler`): a file read
        /// holds its input bounce buffer, and a zlib stage feeding
        /// BCPack also holds the inflated intermediate alongside it.
        /// Memory-source transfers hold no staging (oracle parity).
        fn staging_bytes(&self) -> u64 {
            staging_charge(
                matches!(self.source, Source::File(..)),
                self.input,
                self.zlib,
                self.bcpack,
                self.intermediate,
            )
        }
        /// Size counted against the weighted-round-robin clocks when
        /// this transfer starts: the larger of its input/output sizes,
        /// at least one, as in the oracle's `start`.
        fn clock_size(&self) -> u64 {
            (self.input.max(self.output) as u64).max(1)
        }
        fn execute(&self, m: &mut GuestMemory, input: &mut Vec<u8>) -> Result<(), u64> {
            reserve_input(input, self.input)?;
            match &self.source {
                Source::Memory(ptr) => m.read_bytes(*ptr, input).map_err(|_| CIV_INVALIDARG)?,
                Source::File(file, offset) => {
                    file.read_at(*offset, input).map_err(|e| ds_read_hr(&e))?
                }
            }
            if self.bcpack != 0 {
                return self.execute_bcpack(m, input);
            }
            if self.zlib {
                // zlib-only: the inflate API owns its output buffer; the
                // copy into the guest below is the only landing copy.
                let decoded = crate::zlib::decompress_zlib_at_most(input, self.output)
                    .map_err(|_| DS_INVALID_DATA)?;
                return self.land(m, &decoded);
            }
            self.land(m, input)
        }

        /// BCPack landing for `execute`: a preceding zlib stage inflates
        /// into its own bounded buffer first (destination untouched on
        /// failure, as before), then BCPack unpacks. When the
        /// destination is one dense writable region, stage 2 writes
        /// straight into the guest backing — on Apple Silicon the guest
        /// destination is host memory, so the old staging `Vec`, its
        /// zero-fill and the copy into guest all disappear. The decode
        /// source is always the host `input` snapshot (or the inflated
        /// buffer), never guest memory, so in-place decode cannot alias
        /// it. Sparse/mapped/split destinations fall back to the reused
        /// scratch above plus the normal copy.
        fn execute_bcpack(&self, m: &mut GuestMemory, input: &[u8]) -> Result<(), u64> {
            // decode_bcp rejects empty outputs before writing anything.
            if self.output == 0 {
                return Err(DS_INVALID_DATA);
            }
            let inflated;
            let stage_src: &[u8] = if self.zlib {
                inflated = crate::zlib::decompress_zlib_at_most(input, self.intermediate)
                    .map_err(|_| DS_INVALID_DATA)?;
                &inflated
            } else {
                input
            };
            if !self.page_destination {
                if let Some((host_base, guest_base, _)) =
                    m.dense_read_span(self.destination, self.output as u64)
                {
                // dense_read_span proves one dense region wholly contains
                // the span and is readable; confirm the whole span is
                // writable before any decoded byte lands.
                m.validate_access(self.destination, self.output, "write")
                    .map_err(|_| CIV_INVALIDARG)?;
                // SAFETY: validate_access proved [destination, +output)
                // mapped, writable and non-guard, and dense_read_span
                // proved that span lies wholly inside one dense region's
                // allocation. No GuestMemory call runs while `dst` is
                // live, so the region cannot move or resize under it.
                // `stage_src` is a host buffer disjoint from guest backing.
                let dst = unsafe {
                    std::slice::from_raw_parts_mut(
                        host_base
                            .cast_mut()
                            .add((self.destination - guest_base) as usize),
                        self.output,
                    )
                };
                return decode_bcp(self.bcpack, stage_src, dst).map_err(|_| DS_INVALID_DATA);
                }
            }
            with_decode_scratch(self.output, |scratch| {
                decode_bcp(self.bcpack, stage_src, scratch)
                    .map_err(|_| DS_INVALID_DATA)?;
                self.land(m, scratch)
            })
        }

        /// Landing entry point: plain transfers write directly;
        /// PAGE_DESTINATION transfers scatter through the guest
        /// page list at `destination`.
        pub(super) fn land(&self, memory: &mut GuestMemory, bytes: &[u8]) -> Result<(), u64> {
            if bytes.len() > self.output {
                return Err(CIV_INVALIDARG);
            }
            if !self.page_destination {
                return self.write_output(memory, bytes);
            }
            self.scatter_pages(memory, bytes)
        }

        /// Scatter `bytes` (at most `output`) through the page list:
        /// `ceil((page_offset + bytes.len()) / 4096)` u64 page bases
        /// at `destination`, the first page entered at
        /// `page_offset`. The guest fills the list in its Submit
        /// path, so a list that still reads all-zero at landing
        /// time is re-read up to 8 times, 1 ms apart (the late-list
        /// retry); a list still zero after that fails this request
        /// with an error through its marker — never a hang.
        fn scatter_pages(
            &self,
            memory: &mut GuestMemory,
            bytes: &[u8],
        ) -> Result<(), u64> {
            if bytes.is_empty() || self.output == 0 {
                return Ok(());
            }
            const PAGE: usize = 4096;
            let pages_needed = (self.page_offset + bytes.len() + PAGE - 1) / PAGE;
            let mut bases: Vec<u64> = Vec::new();
            for attempt in 0..8 {
                bases.clear();
                let mut ready = true;
                for index in 0..pages_needed {
                    let at = self
                        .destination
                        .checked_add((index * 8) as u64)
                        .ok_or(CIV_INVALIDARG)?;
                    let mut raw = [0u8; 8];
                    memory.read_bytes(at, &mut raw).map_err(|_| CIV_INVALIDARG)?;
                    let base = u64::from_le_bytes(raw);
                    if base == 0 {
                        ready = false;
                    }
                    bases.push(base);
                }
                if ready {
                    break;
                }
                if attempt == 7 {
                    // Page list still incomplete after the late-list
                    // retries: keep the generic failure shape (Xenora
                    // implements the scatter larpcity refuses, so
                    // there is no upstream HRESULT to mirror here).
                    return Err(FAIL);
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            let mut done = 0usize;
            for (index, &base) in bases.iter().enumerate() {
                let in_page = if index == 0 { self.page_offset } else { 0 };
                let take = (PAGE - in_page).min(bytes.len() - done);
                let at = base.checked_add(in_page as u64).ok_or(CIV_INVALIDARG)?;
                memory
                    .write_bytes(at, &bytes[done..done + take])
                    .map_err(|_| CIV_INVALIDARG)?;
                done += take;
                if done >= bytes.len() {
                    break;
                }
            }
            Ok(())
        }

        fn write_output(&self, memory: &mut GuestMemory, bytes: &[u8]) -> Result<(), u64> {
            // Fewer bytes than `output` is a successful short transfer:
            // the tail of the destination stays unwritten. More bytes
            // than the destination holds is the only length failure.
            if bytes.len() > self.output {
                return Err(CIV_INVALIDARG);
            }
            if bytes.is_empty() {
                return Ok(());
            }
            // Validate the whole span before landing (the queue-core
            // contract: full destination validation precedes mutation).
            // A host-side landing failure must not record a guest
            // write fault: `write_bytes` sets `write_fault` on an
            // unmapped span, which would misattribute this refused
            // transfer as a faulting guest store; `validate_access`
            // is the side-effect-free pre-check that fails the
            // transfer with CIV_INVALIDARG instead.
            memory
                .validate_access(self.destination, bytes.len(), "write")
                .map_err(|_| CIV_INVALIDARG)?;
            memory.write_bytes(self.destination, bytes).map_err(|_| CIV_INVALIDARG)
        }
    }
    enum Command {
        Copy(Transfer),
        Failed { hr: u64, tag: u64 },
        SkippedFence,
        Marker(u64, usize),
        // SignalFence(fence object, value): enqueued in queue order, so
        // drain signals only after every earlier copy on this queue has
        // run. Holds one d3d12 reference on the fence from enqueue
        // until drain (see D3dFenceHandlers in the parent module).
        SignalFence(u64, u64),
        SetEvent(Arc<Mutex<Waitable>>),
    }

    fn retain_event(service: &ServicesState, handle: u64) -> Result<Arc<Mutex<Waitable>>, ExitReason> {
        let objects = service.objects.lock().expect("guest object state");
        let Some(GuestObject::Waitable { state, access }) = objects.handles.get(&handle) else {
            return Err(LIMIT);
        };
        if access & EVENT_MODIFY_STATE == 0
            || !matches!(&*state.lock().expect("guest waitable state"), Waitable::Event { .. })
        {
            return Err(LIMIT);
        }
        Ok(Arc::clone(state))
    }
    pub(super) struct Lane {
        refs: u32, identity: [u8;16], capacity: usize, memory_source: bool,
        priority: i8, name: u64, options: u64,
        closed: bool, commands: VecDeque<Command>, bytes: usize, first_failure: u64,
    }
    impl Lane {
        // Query reporting: the value Query presents as the
        // auto-submit threshold is the full capacity. The execution
        // gates themselves live in storage_batch_register's
        // pre-enqueue checks — half-full for automatic queues
        // (`drain_plain_prefix`, plain reads only), full for every
        // queue (usable capacity is capacity-1 there) — plus the
        // guest's explicit Submit. Bit zero of the descriptor options
        // word selects whether Query reports a threshold (and the
        // half-full gate applies) at all.
        fn auto_threshold(&self) -> Option<usize> {
            (self.options & 1 == 0).then_some(self.capacity)
        }
    }

    // --- Staging-budget scheduler (larp model) -------------------------
    // Weighted round robin over the four priority classes (low, normal,
    // high, real-time; about 10x per level, counted in bytes started),
    // gated by one staging byte budget shared by every lane: at most
    // `budget` staging bytes in flight in total, tracked per lane.
    // When the minimum-virtual-time winner's front request does not
    // fit, up to `MAX_HOL_BYPASS` smaller front requests from other
    // lanes may bypass it; after that, starts pause (the request stays
    // queued, its status entry stays PENDING) until in-flight staging
    // drains. A request larger than the whole budget still starts
    // when nothing is staged, so it can never deadlock.
    //
    // Integration contract for the drain/workers path, which owns
    // execution: before executing a `Copy`, either pick its lane with
    // `State::start_next_staging` over the lanes whose front command
    // is a `Copy`, or, for a lane-local drain, call
    // `State::try_reserve_staging(queue, priority,
    // transfer.staging_bytes(), transfer.clock_size())`; on `false`
    // leave the command queued for the next submit/poll instead of
    // allocating staging for it. Call `State::release_staging(queue,
    // bytes)` exactly once when the transfer finishes, on every path.
    // `take_starved` mirrors the oracle worker wakeup (a start waited
    // for staging since the last release); `starved_count` is the
    // monotonic diagnostic counter. The drain wires this up as a
    // reserve/execute/release loop: a refused `Copy` stays queued in
    // its lane (never dropped, marker never reached past it), and
    // once the in-flight holders release, the drain retries that
    // front request — counted in `starved_retries`, the successful
    // retry-start count paired with `starved_count`. Because every
    // holder is released synchronously by the drain that charged it,
    // budget always returns to `staged == 0` at drain boundaries in
    // production, where the oversized-first-request rule above
    // guarantees the retried front eventually starts; a refusal can
    // therefore never strand the guest pager permanently. Xenora divergences from the
    // oracle, kept deliberate: commands carry no submission sequence,
    // so a blocked front is identified by (lane, front staging bytes);
    // clocks saturate instead of wrapping; a zero-staging reservation
    // always fits in `try_reserve_staging` because it allocates no
    // staging (in `start_next_staging` the oracle fit rule is kept
    // exact).

    /// Default staging budget: the console's 32 MiB, matching
    /// `CIV_DEFAULT` in the parent module.
    pub(super) const STAGING_BUDGET_DEFAULT: u64 = 32 << 20;
    /// Priority weights per class (low, normal, high, real-time).
    pub(super) const PRIORITY_COST: [u64; 4] = [1000, 100, 10, 1];
    /// Maximum smaller requests that may bypass a blocked winner.
    pub(super) const MAX_HOL_BYPASS: usize = 4;

    fn staging_budget_from_env() -> u64 {
        match std::env::var("XENORA_DS_STAGING_BUDGET_MB") {
            Ok(value) => value
                .trim()
                .parse::<u64>()
                .map_or(STAGING_BUDGET_DEFAULT, |mb| mb.clamp(16, 512) << 20),
            Err(_) => STAGING_BUDGET_DEFAULT,
        }
    }

    /// Staging bytes a transfer holds while running: the file input
    /// bounce buffer, plus the inflated intermediate when zlib feeds
    /// BCPack. Factored out of `Transfer::staging_bytes` so the formula
    /// is testable without constructing a file backing.
    pub(super) fn staging_charge(
        file: bool,
        input: usize,
        zlib: bool,
        bcpack: u8,
        intermediate: usize,
    ) -> u64 {
        let two_stages = zlib && bcpack != 0;
        u64::from(file) * input as u64 + u64::from(two_stages) * intermediate as u64
    }

    fn priority_class(priority: i8) -> usize {
        priority.clamp(-1, 2).wrapping_add(1) as usize
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub(super) struct LaneBudget {
        /// Staging bytes charged to this lane and still in flight.
        pub(super) staged: u64,
        /// Bytes started on this lane, for round robin within its class.
        pub(super) clock: u64,
    }

    #[derive(Clone, Copy, Debug)]
    struct BlockedWinner {
        lane: u64,
        front_bytes: u64,
        bypasses: usize,
    }

    /// One lane's front `Copy`, offered to `start_next_staging`.
    /// `size` is the clock size (`Transfer::clock_size`); slice order
    /// is the submission-order tiebreak.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) struct FrontRequest {
        pub(super) queue: u64,
        pub(super) priority: i8,
        pub(super) staging_bytes: u64,
        pub(super) size: u64,
    }

    /// A started front request: the lane whose front `Copy` may run,
    /// and the staging bytes charged for it (`release_staging`).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) struct StartedRequest {
        pub(super) queue: u64,
        pub(super) staging_bytes: u64,
    }

    pub(super) struct StagingScheduler {
        /// Total in-flight staging limit (guest staging size, else the
        /// 32 MiB default or the env override).
        budget: u64,
        /// Bytes of staging held by running requests, all lanes.
        staged: u64,
        /// A start waited for staging space since the last release.
        starved: bool,
        /// Refused starts (budget gate), monotonic diagnostic.
        starved_count: u64,
        /// Starts admitted after a refusal (a queued read retried
        /// once staging freed), monotonic diagnostic.
        starved_retries: u64,
        /// Bypass starts granted past a blocked winner, diagnostic.
        bypass_count: u64,
        blocked: Option<BlockedWinner>,
        /// Per-class virtual time (bytes started x cost).
        clock: [u64; 4],
        /// Class clock at the last start, for idle-class catch-up.
        now: u64,
        /// Per-class lane clock at the last start in that class.
        lane_now: [u64; 4],
        lanes: BTreeMap<u64, LaneBudget>,
    }

    impl Default for StagingScheduler {
        fn default() -> Self {
            Self {
                budget: staging_budget_from_env(),
                staged: 0,
                starved: false,
                starved_count: 0,
                starved_retries: 0,
                bypass_count: 0,
                blocked: None,
                clock: [0; 4],
                now: 0,
                lane_now: [0; 4],
                lanes: BTreeMap::new(),
            }
        }
    }

    // Consumed by the drain's lane-local reserve/release gate and the
    // tests below; the cross-lane `start_next` pick is not wired yet.
    #[allow(dead_code)]
    impl StagingScheduler {
        pub(super) fn budget(&self) -> u64 {
            self.budget
        }
        pub(super) fn staged(&self) -> u64 {
            self.staged
        }
        pub(super) fn lane_staged(&self, queue: u64) -> u64 {
            self.lanes.get(&queue).map_or(0, |lane| lane.staged)
        }
        pub(super) fn starved_count(&self) -> u64 {
            self.starved_count
        }
        pub(super) fn starved_retries(&self) -> u64 {
            self.starved_retries
        }
        pub(super) fn bypass_count(&self) -> u64 {
            self.bypass_count
        }
        pub(super) fn is_starved(&self) -> bool {
            self.starved
        }
        /// Takes the starved flag, as the oracle workers do before
        /// notifying that staging space freed.
        pub(super) fn take_starved(&mut self) -> bool {
            std::mem::take(&mut self.starved)
        }
        pub(super) fn set_budget(&mut self, budget: u64) {
            self.budget = budget;
        }
        fn fits(&self, bytes: u64) -> bool {
            self.staged == 0 || self.staged.saturating_add(bytes) <= self.budget
        }
        fn lane_clock(&self, queue: u64) -> u64 {
            self.lanes.get(&queue).map_or(0, |lane| lane.clock)
        }
        fn key(&self, front: &FrontRequest, order: usize) -> (u64, usize, u64, usize) {
            let class = priority_class(front.priority);
            (
                self.clock[class],
                class,
                self.lane_clock(front.queue),
                order,
            )
        }
        fn charge(&mut self, queue: u64, priority: i8, staging_bytes: u64, size: u64) {
            // A staging-bearing start admitted while a refusal is
            // outstanding is the queued read's successful retry after
            // staging freed; count it and clear the starved flag, so
            // `starved_retries` pairs with `starved_count` as the
            // "guest pager never stranded" diagnostic. Zero-staging
            // starts need no freed budget and do not count.
            if staging_bytes != 0 && self.starved {
                self.starved_retries = self.starved_retries.saturating_add(1);
                self.starved = false;
            }
            let class = priority_class(priority);
            let lane = self.lanes.entry(queue).or_default();
            self.staged = self.staged.saturating_add(staging_bytes);
            lane.staged = lane.staged.saturating_add(staging_bytes);
            self.now = self.clock[class];
            self.clock[class] = self
                .clock[class]
                .saturating_add(size.max(1).saturating_mul(PRIORITY_COST[class]));
            self.lane_now[class] = lane.clock;
            lane.clock = lane.clock.saturating_add(size.max(1));
        }
        fn refuse(&mut self) {
            self.starved = true;
            self.starved_count = self.starved_count.saturating_add(1);
        }
        /// Reserves staging for one lane-local start. Zero-staging
        /// requests allocate nothing and always fit (their clocks
        /// still advance). On refusal nothing is charged and the
        /// starved diagnostic advances; the caller leaves the request
        /// queued.
        pub(super) fn reserve(
            &mut self,
            queue: u64,
            priority: i8,
            staging_bytes: u64,
            size: u64,
        ) -> bool {
            if staging_bytes != 0 && !self.fits(staging_bytes) {
                self.refuse();
                return false;
            }
            self.charge(queue, priority, staging_bytes, size);
            true
        }
        /// Releases one started request's staging charge. Saturating:
        /// a double release floors at zero rather than wrapping.
        pub(super) fn release(&mut self, queue: u64, staging_bytes: u64) {
            self.staged = self.staged.saturating_sub(staging_bytes);
            if let Some(lane) = self.lanes.get_mut(&queue) {
                lane.staged = lane.staged.saturating_sub(staging_bytes);
            }
        }
        /// Oracle `Lanes::start` over the offered fronts: picks the
        /// least-virtual-time front whose staging fits, or a fitting
        /// smaller front past a blocked winner (at most
        /// `MAX_HOL_BYPASS` bypasses). Charges the winner and advances
        /// its clocks; the caller pops and runs that lane's front
        /// `Copy` and releases on finish. `None` with no fronts is not
        /// starvation; `None` because of the budget sets the starved
        /// flag and counter.
        pub(super) fn start_next(
            &mut self,
            fronts: &[FrontRequest],
        ) -> Option<StartedRequest> {
            if let Some(blocked) = self.blocked {
                let still_front = fronts.iter().any(|front| {
                    front.queue == blocked.lane
                        && front.staging_bytes == blocked.front_bytes
                });
                if !still_front {
                    self.blocked = None;
                }
            }
            let (winner_order, winner) = fronts
                .iter()
                .enumerate()
                .min_by_key(|&(order, front)| self.key(front, order))?;
            if self.fits(winner.staging_bytes) {
                if self.blocked.is_some_and(|blocked| {
                    blocked.lane == winner.queue
                        && blocked.front_bytes == winner.staging_bytes
                }) {
                    self.blocked = None;
                }
                let started = StartedRequest {
                    queue: winner.queue,
                    staging_bytes: winner.staging_bytes,
                };
                self.charge(
                    winner.queue,
                    winner.priority,
                    winner.staging_bytes,
                    winner.size,
                );
                return Some(started);
            }
            // Preserve accumulated bypasses if another blocked leader
            // takes over while staging is held, so alternating leaders
            // cannot starve each other.
            let bypasses = self.blocked.map_or(0, |blocked| blocked.bypasses);
            if !self.blocked.is_some_and(|blocked| {
                blocked.lane == winner.queue
                    && blocked.front_bytes == winner.staging_bytes
            }) {
                self.blocked = Some(BlockedWinner {
                    lane: winner.queue,
                    front_bytes: winner.staging_bytes,
                    bypasses,
                });
            }
            if bypasses >= MAX_HOL_BYPASS {
                self.refuse();
                return None;
            }
            let (candidate_order, candidate) = fronts
                .iter()
                .enumerate()
                .filter(|(_, front)| self.fits(front.staging_bytes))
                .min_by_key(|&(order, front)| self.key(front, order))?;
            if let Some(blocked) = &mut self.blocked {
                blocked.bypasses += 1;
            }
            self.bypass_count = self.bypass_count.saturating_add(1);
            let started = StartedRequest {
                queue: candidate.queue,
                staging_bytes: candidate.staging_bytes,
            };
            self.charge(
                candidate.queue,
                candidate.priority,
                candidate.staging_bytes,
                candidate.size,
            );
            let _ = candidate_order;
            Some(started)
        }
        /// Idle catch-up on submit: a class or lane that had nothing
        /// waiting starts from the last start's clock, not from credit
        /// it left behind (oracle `submit`).
        pub(super) fn note_submit(
            &mut self,
            queue: u64,
            priority: i8,
            class_had_waiting: bool,
            lane_had_waiting: bool,
        ) {
            let class = priority_class(priority);
            if !class_had_waiting {
                self.clock[class] = self.clock[class].max(self.now);
            }
            if !lane_had_waiting {
                let lane_now = self.lane_now[class];
                let lane = self.lanes.entry(queue).or_default();
                lane.clock = lane.clock.max(lane_now);
            }
        }
        /// Fresh budget entry for a newly created lane (guest heap
        /// addresses are reused, so stale clocks/charges go).
        pub(super) fn register_lane(&mut self, queue: u64) {
            if let Some(old) = self.lanes.insert(queue, LaneBudget::default()) {
                self.staged = self.staged.saturating_sub(old.staged);
            }
        }
        /// Drops a lane's budget entry, returning its in-flight charge
        /// to the total. Call when the lane is destroyed.
        pub(super) fn forget_lane(&mut self, queue: u64) {
            if let Some(old) = self.lanes.remove(&queue) {
                self.staged = self.staged.saturating_sub(old.staged);
            }
        }
    }

    /// Held `PAGE_DESTINATION` batch clock on one lane: the guest
    /// fills its page lists in its own Submit path, after
    /// enqueueing, so held reads wait for Submit / timed expiry /
    /// the poll breaker. `since` is when the first read of the
    /// current held batch was enqueued. Which copies are held is
    /// structural (`Transfer::page_destination` on the queued
    /// command itself) — no side key multiset is kept; this map is
    /// only the per-lane batch clock the timed expiry reads.
    #[derive(Debug)]
    pub(super) struct HeldPages {
        pub(super) since: Instant,
    }

    /// One status entry's continuous pending-poll episode: first seen
    /// pending at `since`, polled `polls` times in this episode, and
    /// whether the lane-state line was already said for it.
    #[derive(Debug)]
    pub(super) struct PollEpisode {
        pub(super) since: Instant,
        pub(super) polls: u64,
        pub(super) reported: bool,
        /// Whether the always-on `[DS-POLL-STUCK]` snapshot was already
        /// emitted for this episode (it is taken at the first due poll,
        /// which may find no marker and therefore never set
        /// `reported`; this flag keeps that case to one line).
        stuck_reported: bool,
    }

    /// How long held page reads wait for the guest's Submit before they
    /// start anyway (`VICTORY_DSTORAGE_HOLD_MS`, default 2 s; an
    /// unparsable value also yields the default). Cached per process.
    pub(super) fn held_page_hold_delay() -> Duration {
        static DELAY: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
        *DELAY.get_or_init(|| {
            std::env::var("VICTORY_DSTORAGE_HOLD_MS")
                .ok()
                .and_then(|value| value.trim().parse::<u64>().ok())
                .map_or(Duration::from_secs(2), Duration::from_millis)
        })
    }

    #[derive(Default)]
    pub(super) struct State {
        statuses: BTreeMap<u64, Status>,
        /// Lock-free publication mirrors per status array address
        /// (see `StatusPublication`): kept in sync with the plain
        /// shadow by `publish_status_atomic` (drain finish) and by
        /// `clear_status_poll` (enqueue reset / completion paths).
        status_mirrors: BTreeMap<u64, StatusPublication>,
        pub(super) queues: BTreeMap<u64, Lane>,
        file_workers: FileWorkerConfig,
        workers: Option<FileWorkers>,
        staging_scheduler: StagingScheduler,
        /// Staging-size lock: latched by the first submit (see
        /// `note_guest_submit`); never cleared while this factory
        /// state lives. Opening files, creating queues/statuses and
        /// enqueueing commands do not latch it.
        submitted: bool,
        /// Held page reads per queue object address (removed on
        /// Submit/timed/poll release, cancel, close or final release).
        held_pages: BTreeMap<u64, HeldPages>,
        /// Continuous pending polls per `(status array, index)`; an
        /// episode starts at the first pending poll and is cleared
        /// when the entry completes, is re-enqueued, or is released.
        status_polls: BTreeMap<(u64, usize), PollEpisode>,
        /// `(status, index)` entries whose current completion a
        /// guest poll has observed at least once (see
        /// `note_status_observed`): the guest-observed leg of the
        /// `XENORA_DS_REQUEST_TRACE` discriminator. Cleared when the
        /// entry is re-enqueued, its array is created, or its last
        /// reference drops, so a reused address starts a fresh epoch.
        status_observed: std::collections::BTreeSet<(u64, usize)>,
        /// Lanes whose last drain ended staging/publish-deferred
        /// (copies/markers/fences/events requeued still pending).
        /// The held-batch watchdog retries these lanes on its 1 s
        /// tick: a guest that parks INFINITE on the fence/event
        /// behind a deferred publication makes no further DS call,
        /// so without a host retry its wait would never complete.
        deferred_lanes: BTreeMap<u64, Instant>,
    }

    impl State {
        pub(super) fn new(file_workers: FileWorkerConfig) -> Self {
            Self {
                file_workers,
                ..Self::default()
            }
        }

        fn prepare_file_workers(&mut self) -> Result<(), u64> {
            match self.file_workers {
                FileWorkerConfig::Inline => Ok(()),
                FileWorkerConfig::Invalid => {
                    eprintln!("[DS-CONFIG] XENORA_DS_FILE_WORKERS must be between 0 and {MAX_FILE_WORKERS}");
                    Err(CIV_INVALIDARG)
                }
                FileWorkerConfig::Parallel(count) => {
                    if self.workers.is_none() {
                        self.workers = Some(FileWorkers::new(count).map_err(|error| {
                            eprintln!("[DS-WORKER] could not start a file worker: {}", error.kind());
                            E_OUTOFMEMORY
                        })?);
                    }
                    Ok(())
                }
            }
        }

        /// Staging budget in bytes: the guest's staging size once it
        /// sets one, else the env override or the 32 MiB default.
        pub(super) fn staging_budget(&self) -> u64 {
            self.staging_scheduler.budget()
        }

        pub(super) fn set_staging_budget(&mut self, budget: u64) {
            self.staging_scheduler.set_budget(budget);
        }

        /// Whether the first submit has happened yet: the guest may
        /// resize staging freely until then (`civ_staging`), and every
        /// resize is refused from then on.
        pub(super) fn has_submitted(&self) -> bool {
            self.submitted
        }

        /// Latches the first submit, factory-wide. Called at the
        /// earliest of: (a) the first guest `QueueSubmit` on any lane
        /// (the queue handler sets it before draining, even when the
        /// lane is empty — the call itself is the submit), and (b)
        /// the first non-abort drain pass that extracts at least one
        /// queued command for execution (full/half auto-drain,
        /// poll/timed/watchdog release — submits in effect). Abort
        /// drains (close/final release cancelling unexecuted work)
        /// never latch it. Idempotent; once latched, `civ_staging`
        /// refuses every resize — including the current size and the
        /// zero release — with `CIV_INVALIDARG`, leaving the size and
        /// budget unchanged.
        pub(super) fn note_guest_submit(&mut self) {
            self.submitted = true;
        }

        /// Total staging bytes in flight across all lanes.
        pub(super) fn staging_staged(&self) -> u64 {
            self.staging_scheduler.staged()
        }

        /// Staging bytes in flight on one lane (0 if untracked).
        pub(super) fn lane_staged(&self, queue: u64) -> u64 {
            self.staging_scheduler.lane_staged(queue)
        }

        /// Diagnostic: starts refused by the staging budget so far.
        pub(super) fn staging_starved_count(&self) -> u64 {
            self.staging_scheduler.starved_count()
        }

        /// Diagnostic: refused starts later admitted after staging
        /// freed (the starved-retry count; see `StagingScheduler`).
        pub(super) fn staging_starved_retry_count(&self) -> u64 {
            self.staging_scheduler.starved_retries()
        }

        /// Whether a start is currently waiting on staging budget.
        pub(super) fn staging_is_starved(&self) -> bool {
            self.staging_scheduler.is_starved()
        }

        /// Diagnostic: bypass starts granted past a blocked winner.
        pub(super) fn staging_bypass_count(&self) -> u64 {
            self.staging_scheduler.bypass_count()
        }

        /// Takes the starved flag (a start waited for staging since
        /// the last release); the drain/workers path uses it as its
        /// wakeup-to-retry signal.
        pub(super) fn take_staging_starved(&mut self) -> bool {
            self.staging_scheduler.take_starved()
        }

        /// Lane-local gate: charge `staging_bytes` for `queue` if the
        /// budget admits it. On `false` the caller must leave the
        /// request queued (status stays PENDING) and release nothing.
        pub(super) fn try_reserve_staging(
            &mut self,
            queue: u64,
            priority: i8,
            staging_bytes: u64,
            size: u64,
        ) -> bool {
            self.staging_scheduler
                .reserve(queue, priority, staging_bytes, size)
        }

        /// Releases one started request's charge; pair every
        /// successful reserve/start with exactly one release.
        pub(super) fn release_staging(&mut self, queue: u64, staging_bytes: u64) {
            self.staging_scheduler.release(queue, staging_bytes);
        }

        /// Cross-lane weighted-round-robin pick; see
        /// `StagingScheduler::start_next`.
        pub(super) fn start_next_staging(
            &mut self,
            fronts: &[FrontRequest],
        ) -> Option<StartedRequest> {
            self.staging_scheduler.start_next(fronts)
        }

        /// Submit-time idle catch-up for `queue`, reading its stored
        /// priority. `class_had_waiting`/`lane_had_waiting` report
        /// whether any lane of the class / this lane already had
        /// submitted work waiting when this submit arrived.
        pub(super) fn note_staging_submit(
            &mut self,
            queue: u64,
            class_had_waiting: bool,
            lane_had_waiting: bool,
        ) {
            let Some(priority) = self.queues.get(&queue).map(|lane| lane.priority) else {
                return;
            };
            self.staging_scheduler
                .note_submit(queue, priority, class_had_waiting, lane_had_waiting);
        }

        pub(super) fn forget_staging_lane(&mut self, queue: u64) {
            self.staging_scheduler.forget_lane(queue);
        }
    }

    impl State {
        /// Records one newly enqueued held page read on `queue`:
        /// starts the batch clock if this is the batch's first.
        pub(super) fn note_held_page(&mut self, queue: u64, now: Instant) {
            self.held_pages
                .entry(queue)
                .or_insert(HeldPages { since: now });
        }

        fn has_held_page(&self, queue: u64) -> bool {
            self.queues.get(&queue).is_some_and(|lane| {
                lane.commands.iter().any(|command| {
                    matches!(command, Command::Copy(t) if t.is_held_page())
                })
            })
        }

        /// Number of held page reads currently queued on `queue`,
        /// counted structurally from the queued commands.
        pub(super) fn held_page_count(&self, queue: u64) -> usize {
            self.queues.get(&queue).map_or(0, |lane| {
                lane.commands
                    .iter()
                    .filter(|command| {
                        matches!(command, Command::Copy(t) if t.is_held_page())
                    })
                    .count()
            })
        }

        /// Whether `queue` has held page reads whose hold has expired
        /// by `now` under `hold` (the timed release).
        ///
        /// The clock is checked before the structural held count:
        /// the count scans every queued command on the lane, while
        /// the clock is one map lookup. Young polls/enqueues on a
        /// lane building a large held batch therefore cost O(1)
        /// here instead of O(queued commands) per guest call (the
        /// conjunction is unchanged: a count scan still runs, and
        /// still decides, once the clock is present and aged).
        pub(super) fn held_page_expired(&self, queue: u64, hold: Duration, now: Instant) -> bool {
            let Some(held) = self.held_pages.get(&queue) else {
                return false;
            };
            if now.checked_duration_since(held.since).unwrap_or_default() < hold {
                return false;
            }
            self.has_held_page(queue)
        }

        /// Queues whose held batch clock has expired by `now`:
        /// the timed-release candidates among the lanes carrying a
        /// held clock. Keys come from `held_pages` (one entry per
        /// lane with an open batch clock), so with the clock-first
        /// `held_page_expired` a non-expired result costs no
        /// per-lane command scan.
        pub(super) fn expired_held_queues(&self, hold: Duration, now: Instant) -> Vec<u64> {
            self.held_pages
                .keys()
                .copied()
                .filter(|&queue| self.held_page_expired(queue, hold, now))
                .collect()
        }

        /// Earliest held-batch expiry (`since + hold`) among lanes
        /// that still queue a held copy, for the watchdog's adaptive
        /// tick (`ds_watchdog_delay`): the watchdog sleeps until
        /// this instant instead of polling on a fixed period, so a
        /// batch releases promptly at expiry without an idle spin.
        /// Clocks whose lane queues no held copy any more (the
        /// structural count decides, as in `held_page_expired`) are
        /// skipped; the count scan runs only for clocks in expiry
        /// order until the first valid one, once per watchdog tick.
        /// `None` when no lane holds a batch clock with queued held
        /// copies.
        pub(super) fn next_held_expiry(&self, hold: Duration) -> Option<Instant> {
            let mut expiries: Vec<(Instant, u64)> = self
                .held_pages
                .iter()
                .filter_map(|(queue, held)| {
                    held.since.checked_add(hold).map(|expiry| (expiry, *queue))
                })
                .collect();
            expiries.sort_unstable();
            expiries
                .into_iter()
                .find(|(_, queue)| self.has_held_page(*queue))
                .map(|(expiry, _)| expiry)
        }

        /// Drops the batch clock when no held page read remains
        /// queued on `queue` (after a published release or a
        /// cancel), so a later batch starts a fresh hold window.
        /// Callers must only invoke this once the reads they ran
        /// actually left `PENDING` — a deferred drain requeues
        /// them, the structural count stays nonzero, and the clock
        /// (correctly) survives with them.
        pub(super) fn forget_held_page_if_none_queued(&mut self, queue: u64) {
            if !self.has_held_page(queue) {
                self.held_pages.remove(&queue);
            }
        }

        /// Forgets every held page read on `queue` (Submit, timed
        /// release, close, or final release ran/removed them all).
        pub(super) fn clear_held_pages(&mut self, queue: u64) {
            self.held_pages.remove(&queue);
        }

        /// Counts one pending poll of `(status, index)` in the current
        /// continuous episode, starting at `now` if none is open.
        /// Returns `(elapsed since the episode started, poll count,
        /// already reported)`.
        pub(super) fn note_status_poll(
            &mut self,
            status: u64,
            index: usize,
            now: Instant,
        ) -> (Duration, u64, bool) {
            let episode = self
                .status_polls
                .entry((status, index))
                .or_insert_with(|| PollEpisode {
                    since: now,
                    polls: 0,
                    reported: false,
                    stuck_reported: false,
                });
            episode.polls = episode.polls.saturating_add(1);
            let elapsed = now
                .checked_duration_since(episode.since)
                .unwrap_or_default();
            (elapsed, episode.polls, episode.reported)
        }

        /// Marks `(status, index)`'s poll episode as already reported,
        /// so the lane-state line is said once per episode.
        pub(super) fn mark_status_poll_reported(&mut self, status: u64, index: usize) {
            if let Some(episode) = self.status_polls.get_mut(&(status, index)) {
                episode.reported = true;
            }
        }

        /// Takes the once-per-episode `[DS-POLL-STUCK]` report flag:
        /// true exactly on the first call for an episode. Separate from
        /// `reported`, which gates the breaker's one-time widening: a
        /// due poll that finds no marker never sets that one, yet its
        /// snapshot must still be emitted only once.
        pub(super) fn note_status_stuck_report(&mut self, status: u64, index: usize) -> bool {
            match self.status_polls.get_mut(&(status, index)) {
                Some(episode) if !episode.stuck_reported => {
                    episode.stuck_reported = true;
                    true
                }
                _ => false,
            }
        }

        /// Clears `(status, index)`'s poll episode: the entry
        /// completed, was re-enqueued, or its held reads were released.
        /// Also syncs the lock-free mirror cell from the plain
        /// shadow: every plain mutation the register handlers make
        /// (enqueue reset to `PENDING`, a completed entry read back
        /// after a release drain) funnels through here, so mirror
        /// observers see the same value the locked poller reads.
        pub(super) fn clear_status_poll(&mut self, status: u64, index: usize) {
            self.status_polls.remove(&(status, index));
            let Some(plain) = self
                .statuses
                .get(&status)
                .and_then(|st| st.values.get(index).copied())
            else {
                return;
            };
            // Common case (mirror created at status creation): store
            // through the mapped handle without cloning the `Arc` —
            // this runs on every enqueue-status burst.
            match self.status_mirrors.get(&status) {
                Some(mirror) => {
                    if let Some(cell) = mirror.get(index) {
                        cell.store(plain, std::sync::atomic::Ordering::Release);
                    }
                }
                None => {
                    if let Some(mirror) = self.ensure_status_mirror(status)
                        && let Some(cell) = mirror.get(index)
                    {
                        cell.store(plain, std::sync::atomic::Ordering::Release);
                    }
                }
            }
        }

        /// The lock-free publication handle for `status`, cloned
        /// under the Factory lock: the caller may then poll entry
        /// completion with `status_value_atomic` /
        /// `status_is_complete_atomic` without taking the Factory
        /// lock again. `None` when no mirror exists yet (the first
        /// `publish_status_atomic` / `clear_status_poll` creates
        /// one from the plain shadow).
        #[allow(dead_code)]
        pub(super) fn status_publication_handle(
            &self,
            status: u64,
        ) -> Option<StatusPublication> {
            self.status_mirrors.get(&status).cloned()
        }

        /// Return `status`'s mirror, creating it from the plain
        /// shadow on first use. `None` when the status array itself
        /// does not exist.
        pub(super) fn ensure_status_mirror(
            &mut self,
            status: u64,
        ) -> Option<StatusPublication> {
            if let Some(mirror) = self.status_mirrors.get(&status) {
                return Some(Arc::clone(mirror));
            }
            let mirror = {
                let st = self.statuses.get(&status)?;
                make_status_mirror(&st.values)
            };
            self.status_mirrors.insert(status, Arc::clone(&mirror));
            Some(mirror)
        }

        /// Publish one completed entry (`hr`, or `ABORT`) to the
        /// lock-free mirror with a Release store, from the drain
        /// finish path. The plain shadow write in `marker` follows
        /// under the same Factory lock, so the two never disagree
        /// for a locked reader; a lock-free observer sees the
        /// completion as soon as this store lands. In-order
        /// first-failure semantics are unchanged: `marker` is only
        /// reached after every earlier command on the lane ran, with
        /// the lane's first failure already folded into `hr`.
        pub(super) fn publish_status_atomic(&mut self, status: u64, index: usize, hr: u64) {
            // Finish path: one map lookup + one Release store, no
            // `Arc` clone and no allocation in the common case
            // (mirror created at status creation); the lazy-create
            // branch runs only for directly-inserted statuses.
            match self.status_mirrors.get(&status) {
                Some(mirror) => {
                    if let Some(cell) = mirror.get(index) {
                        cell.store(hr, std::sync::atomic::Ordering::Release);
                    }
                }
                None => {
                    if let Some(mirror) = self.ensure_status_mirror(status)
                        && let Some(cell) = mirror.get(index)
                    {
                        cell.store(hr, std::sync::atomic::Ordering::Release);
                    }
                }
            }
        }

        /// Forget `status`'s mirror map entry (last reference
        /// dropped with the status array). Cloned handles keep the
        /// cells — and the final published values — alive.
        pub(super) fn forget_status_mirror(&mut self, status: u64) {
            self.status_mirrors.remove(&status);
        }

        /// Record whether `queue`'s last drain deferred (requeued
        /// still-pending commands). Called at every drain end: a
        /// non-deferred drain clears the lane so the watchdog does
        /// not retry work that already published.
        pub(super) fn note_deferred_requeue(&mut self, queue: u64, deferred: bool) {
            if deferred {
                self.deferred_lanes.insert(queue, Instant::now());
            } else {
                self.deferred_lanes.remove(&queue);
            }
        }

        /// Queues with a deferred drain awaiting watchdog retry.
        pub(super) fn deferred_queues(&self) -> Vec<u64> {
            self.deferred_lanes.keys().copied().collect()
        }

        /// Whether `queue` has work the held-batch watchdog could replay
        /// from a captured address-space snapshot: held page reads waiting
        /// for their release, or a deferred drain awaiting retry. A Submit
        /// with neither has no use for a fresh capture.
        pub(super) fn needs_watchdog_capture(&self, queue: u64) -> bool {
            self.has_held_page(queue) || self.deferred_lanes.contains_key(&queue)
        }

        /// Forget a lane's deferred flag (queue removed, cancelled
        /// to empty, or a fresh lane reusing the guest address).
        pub(super) fn forget_deferred(&mut self, queue: u64) {
            self.deferred_lanes.remove(&queue);
        }

        /// Records that a guest poll observed `(status, index)` at
        /// its current completion; returns true only for the first
        /// observation since the entry was last reset (enqueue,
        /// creation, or final drop), which is when the trace logs
        /// `[DS-STATUS-OBSERVED]`. The set is capped: at the bound
        /// it clears wholesale (a later poll may re-log — sampled,
        /// never wrong values, because the logged hr is read live).
        pub(super) fn note_status_observed(&mut self, status: u64, index: usize) -> bool {
            const MAX_TRACKED_STATUS_OBSERVED: usize = 16_384;
            if self.status_observed.len() >= MAX_TRACKED_STATUS_OBSERVED {
                self.status_observed.clear();
            }
            self.status_observed.insert((status, index))
        }

        /// Forgets `(status, index)`'s observed mark: the entry was
        /// re-enqueued (reset to PENDING), its array was created at
        /// this address, or its last reference dropped — the next
        /// completion here is a new epoch a poll may log again.
        pub(super) fn forget_status_observed(&mut self, status: u64, index: usize) {
            self.status_observed.remove(&(status, index));
        }
    }

    /// Log lane state for lanes a held release touches: one
    /// `[DS-HELD]` line per queue holding work, with the held count
    /// and its age. Mirrors the oracle's `say_lanes` at its
    /// poll-triggered release.
    pub(super) fn log_held_lanes(f: &Factory, why: &str) {
        for (queue, lane) in &f.storage_batch.queues {
            let held = f.storage_batch.held_page_count(*queue);
            if held == 0 && lane.commands.is_empty() {
                continue;
            }
            let held_ms = f
                .storage_batch
                .held_pages
                .get(queue)
                .and_then(|pages| Instant::now().checked_duration_since(pages.since))
                .map_or(0, |elapsed| elapsed.as_millis());
            eprintln!(
                "[DS-HELD] queue={queue:#x} why={why} held_pages={held} held_ms={held_ms} \
                 queued={} bytes={} capacity={} closed={} first_failure={:#x}",
                lane.commands.len(),
                lane.bytes,
                lane.capacity,
                lane.closed,
                lane.first_failure,
            );
        }
    }

    fn overlaps(a:u64,n:u64,b:u64,k:u64)->bool {
        match (a.checked_add(n),b.checked_add(k)) {
            (Some(ae),Some(be)) => a<be && b<ae,
            _ => true,
        }
    }
    pub(super) fn range_free(f:&Factory, base:u64, size:u64)->bool {
        base.checked_add(size).is_some()
            && (f.address == 0 || !overlaps(base,size,f.address,f.span))
            && !f.files.keys().any(|&p| overlaps(base,size,p,CVII_FILE_SPAN as u64))
            && !f.storage_batch.statuses.keys().any(|&p| overlaps(base,size,p,STATUS_SPAN as u64))
            && !f.storage_batch.queues.keys().any(|&p| overlaps(base,size,p,QUEUE_SPAN as u64))
    }
    fn configured_id(var:&str)->Option<[u8;16]> {
        let s=std::env::var(var).ok()?;
        if s.len()!=32 || !s.is_ascii() { return None; }
        let mut b=[0u8;16];
        for (i,x) in b.iter_mut().enumerate() { *x=u8::from_str_radix(&s[i*2..i*2+2],16).ok()?; }
        Some(b)
    }
    fn admitted(id:[u8;16],var:&str)->bool {
        id==UNKNOWN || configured_id(var)==Some(id)
    }
    fn read(m:&GuestMemory,p:u64,b:&mut[u8])->Result<(),ExitReason>{m.read_bytes(p,b).map_err(ExitReason::MemoryFault)}
    fn q(b:&[u8],p:usize)->u64 { u64::from_le_bytes(b[p..p+8].try_into().unwrap()) }
    fn w(b:&[u8],p:usize)->u32 { u32::from_le_bytes(b[p..p+4].try_into().unwrap()) }
    fn publish(m:&mut GuestMemory,out:u64,entries:&[u64])->Result<Option<u64>,ExitReason>{
        let span=8+8*entries.len();
        let p=match m.map_heap_allocation(PROCESS_HEAP,span){Ok(p)=>p,Err(_)=>return Ok(None)};
        let mut b=vec![0u8;span];
        b[..8].copy_from_slice(&(p+8).to_le_bytes());
        for (dst,v) in b[8..].as_chunks_mut::<8>().0.iter_mut().zip(entries){dst.copy_from_slice(&v.to_le_bytes());}
        let result=m.write_bytes(p,&b).and_then(|_|m.write_u64(out,p));
        if let Err(e)=result {m.release_heap_allocation(PROCESS_HEAP,p);return Err(ExitReason::MemoryFault(e));}
        Ok(Some(p))
    }
    pub(super) fn create_status(shared:&Arc<Mutex<Factory>>,a:&Win64Args,m:&mut GuestMemory,entries:&[u64;5])->Result<u64,ExitReason>{
        let mut f=shared.lock().expect("storage factory"); live(&f,a.rcx)?;
        let out=a.get(4,m).map_err(ExitReason::MemoryFault)?;
        if out==0{return Ok(E_POINTER)}
        let requested=if a.r9==0 {None}else{Some(iid(m,a.r9)?)};
        output(m,out,&f)?;m.write_u64(out,0).map_err(ExitReason::MemoryFault)?;
        let Some(identity)=requested else{return Ok(E_POINTER)};
        if !admitted(identity,"XENORA_DS_STATUS_IID_BYTES") {
            eprintln!("[DS-BATCH] unverified status IID={identity:02x?}");return Ok(E_NOINTERFACE)
        }
        if !(1..=MAX_STATUS as u64).contains(&a.rdx){return Ok(CIV_INVALIDARG)}
        if f.storage_batch.statuses.len() >= MAX_LIVE_STATUS_ARRAYS {
        eprintln!(
            "[DS-LIMIT] status arrays={} limit={MAX_LIVE_STATUS_ARRAYS}",
            f.storage_batch.statuses.len()
        );
        return Ok(E_OUTOFMEMORY);
    }
        let Some(p)=publish(m,out,entries)? else{return Ok(E_OUTOFMEMORY)};
        let values=vec![0;a.rdx as usize];
        let capacity=values.len();
        f.storage_batch.status_mirrors.insert(p,make_status_mirror(&values));
        f.storage_batch.statuses.insert(p,Status{refs:1,identity,values});
        // Fresh array at a possibly reused address: no completion
        // observed for a previous tenant counts here.
        for index in 0..capacity {
            f.storage_batch.forget_status_observed(p,index);
        }
        eprintln!("[DS-BATCH] status array={p:#x} capacity={}",a.rdx);Ok(0)
    }
    pub(super) fn create_queue(shared:&Arc<Mutex<Factory>>,a:&Win64Args,m:&mut GuestMemory,entries:&[u64;14],extended:bool)->Result<u64,ExitReason>{
        let mut f=shared.lock().expect("storage factory"); live(&f,a.rcx)?;
        if a.r9==0{return Ok(E_POINTER)}
        let requested=if a.r8==0{None}else{Some(iid(m,a.r8)?)};
        let mut b=[0u8;32];
        if a.rdx!=0{read(m,a.rdx,&mut b[..if extended{32}else{24}])?;}
        output(m,a.r9,&f)?;m.write_u64(a.r9,0).map_err(ExitReason::MemoryFault)?;
        let Some(identity)=requested else{return Ok(E_POINTER)};
        if a.rdx==0{return Ok(E_POINTER)}
        if !admitted(identity,"XENORA_DS_QUEUE_IID_BYTES") {
            eprintln!("[DS-BATCH] unverified queue IID={identity:02x?}");return Ok(E_NOINTERFACE)
        }
        let cap=u16::from_le_bytes(b[8..10].try_into().unwrap()) as usize;
        let priority=b[10] as i8;
        let options=q(&b,24);
        eprintln!(
            "[DS-QUEUE-DESC] source={} capacity={cap} priority={priority} options={options:#x} extended={extended}",
            q(&b,0)
        );

        if q(&b,0)>1 {
            eprintln!("[DS-QUEUE-REJECT] source type");
            return Ok(CIV_INVALIDARG);
        }

        let cap = cap.clamp(1, MAX_QUEUE);
        let priority = priority.clamp(-1, 2);
        // Preserve opaque descriptor bits for Query1. Only bit zero controls submission.
        if f.storage_batch.queues.len() >= MAX_LIVE_QUEUES {
        eprintln!(
            "[DS-LIMIT] live queues={} limit={MAX_LIVE_QUEUES}",
            f.storage_batch.queues.len()
        );
        return Ok(E_OUTOFMEMORY);
    }
        if q(&b, 0) == 0 && let Err(hr) = f.storage_batch.prepare_file_workers() {
            return Ok(hr);
        }
        let Some(p) = publish(m,a.r9,entries)? else {
        eprintln!("[DS-LIMIT] queue guest heap allocation failed");
        return Ok(E_OUTOFMEMORY);
    };
        f.storage_batch.staging_scheduler.register_lane(p);
        // A fresh lane reusing a guest address must not inherit a
        // stale deferred-retry flag from its previous tenant.
        f.storage_batch.forget_deferred(p);
        f.storage_batch.queues.insert(p,Lane{refs:1,identity,capacity:cap,memory_source:q(&b,0)==1,priority,name:q(&b,16),options,closed:false,commands:VecDeque::new(),bytes:0,first_failure:0});
        eprintln!("[DS-BATCH] queue={p:#x} source={} cap={cap} priority={priority} options={options:#x}",q(&b,0));Ok(0)
    }

    #[cfg(test)]
    mod staging_budget_tests {
        use super::*;

        fn front(queue: u64, priority: i8, staging_bytes: u64, size: u64) -> FrontRequest {
            FrontRequest {
                queue,
                priority,
                staging_bytes,
                size,
            }
        }

        fn scheduler(budget: u64) -> StagingScheduler {
            let mut scheduler = StagingScheduler::default();
            scheduler.set_budget(budget);
            scheduler
        }

        #[test]
        fn staging_charge_matches_oracle_formula() {
            // Plain file read: the input bounce buffer only.
            assert_eq!(staging_charge(true, 100, false, 0, 0), 100);
            // zlib+BCPack from a file: input plus the intermediate.
            assert_eq!(staging_charge(true, 100, true, 4, 40), 140);
            // zlib alone or BCPack alone: no second stage held.
            assert_eq!(staging_charge(true, 100, true, 0, 40), 100);
            assert_eq!(staging_charge(true, 100, false, 4, 40), 100);
            // Memory source: no staging, unless the two-stage term applies.
            assert_eq!(staging_charge(false, 100, false, 0, 0), 0);
            assert_eq!(staging_charge(false, 100, true, 4, 40), 40);
        }

        #[test]
        fn default_budget_is_the_console_32_mib() {
            assert_eq!(STAGING_BUDGET_DEFAULT, 32 << 20);
            assert_eq!(State::default().staging_budget(), STAGING_BUDGET_DEFAULT);
            assert_eq!(priority_class(-1), 0);
            assert_eq!(priority_class(0), 1);
            assert_eq!(priority_class(1), 2);
            assert_eq!(priority_class(2), 3);
            assert_eq!(priority_class(i8::MIN), 0);
            assert_eq!(priority_class(i8::MAX), 3);
        }

        #[test]
        fn reserve_gates_on_budget_and_release_readmits() {
            let mut scheduler = scheduler(16 << 20);
            assert!(scheduler.reserve(1, 0, 10 << 20, 10 << 20));
            assert_eq!(scheduler.staged(), 10 << 20);
            assert_eq!(scheduler.lane_staged(1), 10 << 20);
            assert_eq!(scheduler.lane_staged(2), 0);
            // 12 MiB on top of 10 MiB exceeds the 16 MiB budget: refused,
            // nothing charged, starved flag and counter advance.
            assert!(!scheduler.reserve(1, 0, 12 << 20, 12 << 20));
            assert_eq!(scheduler.staged(), 10 << 20);
            assert!(scheduler.is_starved());
            assert_eq!(scheduler.starved_count(), 1);
            assert!(scheduler.take_starved());
            assert!(!scheduler.take_starved());
            // A smaller request on another lane still fits.
            assert!(scheduler.reserve(2, 0, 4 << 20, 4 << 20));
            assert_eq!(scheduler.lane_staged(2), 4 << 20);
            scheduler.release(1, 10 << 20);
            assert_eq!(scheduler.staged(), 4 << 20);
            assert!(scheduler.reserve(1, 0, 12 << 20, 12 << 20));
            // Releases floor at zero instead of wrapping.
            scheduler.release(1, 99 << 20);
            scheduler.release(2, 4 << 20);
            assert_eq!(scheduler.staged(), 0);
            assert_eq!(scheduler.lane_staged(1), 0);
        }

        #[test]
        fn refused_start_counts_as_retry_only_when_readmitted_after_release() {
            let mut scheduler = scheduler(16 << 20);
            assert!(scheduler.reserve(1, 0, 10 << 20, 10 << 20));
            assert_eq!(scheduler.starved_retries(), 0);
            // Refused while the hold stands: starved, no retry yet.
            assert!(!scheduler.reserve(1, 0, 12 << 20, 12 << 20));
            assert!(scheduler.is_starved());
            assert_eq!(scheduler.starved_count(), 1);
            assert_eq!(scheduler.starved_retries(), 0);
            // The holder releases; the same queued read is retried and
            // admitted, which counts exactly one starved retry and
            // clears the flag.
            scheduler.release(1, 10 << 20);
            assert!(scheduler.reserve(1, 0, 12 << 20, 12 << 20));
            assert_eq!(scheduler.starved_retries(), 1);
            assert!(!scheduler.is_starved());
            // A zero-staging start while starved needs no freed budget
            // and must not count as the queued read's retry.
            assert!(!scheduler.reserve(2, 0, 8 << 20, 8 << 20));
            assert!(scheduler.is_starved());
            assert!(scheduler.reserve(2, 0, 0, 4096));
            assert_eq!(scheduler.starved_retries(), 1);
            assert!(scheduler.is_starved());
            scheduler.release(1, 12 << 20);
            assert!(scheduler.reserve(2, 0, 8 << 20, 8 << 20));
            assert_eq!(scheduler.starved_retries(), 2);
            assert_eq!(scheduler.starved_count(), 2);
        }

        #[test]
        fn reserve_allows_oversized_first_request_and_zero_staging() {
            let mut scheduler = scheduler(16 << 20);
            // Larger than the whole budget, but nothing staged yet.
            assert!(scheduler.reserve(1, 1, 20 << 20, 20 << 20));
            assert_eq!(scheduler.staged(), 20 << 20);
            // While oversized staging is held, positive charges refuse...
            assert!(!scheduler.reserve(2, 0, 1, 1));
            assert_eq!(scheduler.starved_count(), 1);
            // ...but a zero-staging (memory-source) request allocates
            // nothing and always fits.
            assert!(scheduler.reserve(2, 0, 0, 4096));
            assert_eq!(scheduler.staged(), 20 << 20);
            scheduler.release(1, 20 << 20);
            assert_eq!(scheduler.staged(), 0);
        }

        #[test]
        fn start_next_bypasses_head_of_line_up_to_four_then_starves() {
            let mut scheduler = scheduler(16 << 20);
            let hold = front(2, 0, 10 << 20, 10 << 20);
            assert_eq!(
                scheduler.start_next(&[hold]),
                Some(StartedRequest {
                    queue: 2,
                    staging_bytes: 10 << 20
                })
            );
            let large = front(1, 1, 12 << 20, 12 << 20);
            let mut bypasses = 0;
            for _ in 0..(MAX_HOL_BYPASS + 4) {
                let small = front(2, 0, 2 << 20, 2 << 20);
                match scheduler.start_next(&[large, small]) {
                    Some(started) => {
                        assert_eq!(started.queue, 2, "only fitting small fronts bypass");
                        bypasses += 1;
                        scheduler.release(started.queue, started.staging_bytes);
                    }
                    None => break,
                }
            }
            assert_eq!(bypasses, MAX_HOL_BYPASS);
            assert!(scheduler.is_starved());
            assert!(scheduler.starved_count() >= 1);
            assert_eq!(scheduler.bypass_count(), MAX_HOL_BYPASS as u64);
            // The blocked winner does not fit until the hold drains.
            assert_eq!(scheduler.start_next(&[large, front(2, 0, 2 << 20, 2 << 20)]), None);
            scheduler.release(2, 10 << 20);
            assert_eq!(
                scheduler.start_next(&[large, front(2, 0, 2 << 20, 2 << 20)]),
                Some(StartedRequest {
                    queue: 1,
                    staging_bytes: 12 << 20
                })
            );
            assert_eq!(scheduler.staged(), 12 << 20);
        }

        #[test]
        fn start_next_allows_first_oversized_request() {
            let mut scheduler = scheduler(16 << 20);
            let oversized = front(1, 1, 20 << 20, 20 << 20);
            let started = scheduler
                .start_next(&[oversized])
                .expect("first oversized request starts at staged == 0");
            assert_eq!(started.queue, 1);
            assert_eq!(scheduler.staged(), 20 << 20);
            // No fronts is empty, not starved.
            assert_eq!(scheduler.start_next(&[]), None);
            assert!(!scheduler.is_starved());
            assert_eq!(scheduler.starved_count(), 0);
        }

        #[test]
        fn start_next_realtime_wins_after_high_advances_its_clock() {
            let mut scheduler = scheduler(32 << 20);
            let high1 = front(1, 1, 1 << 20, 1 << 20);
            let high2 = front(2, 1, 1 << 20, 1 << 20);
            let realtime = front(3, 2, 1 << 20, 1 << 20);
            // Tie at zero virtual time: the lower class index (high)
            // starts first, as in the oracle; its class clock then
            // advances past real-time's untouched clock.
            let first = scheduler
                .start_next(&[high1, high2, realtime])
                .expect("high starts first");
            assert_eq!(first.queue, 1);
            scheduler.release(first.queue, first.staging_bytes);
            let second = scheduler
                .start_next(&[high2, realtime])
                .expect("real-time starts next");
            assert_eq!(second.queue, 3);
        }

        #[test]
        fn start_next_round_robins_lanes_within_a_class_by_bytes_started() {
            let mut scheduler = scheduler(32 << 20);
            let a = front(1, 0, 4 << 20, 4 << 20);
            let b = front(2, 0, 4 << 20, 4 << 20);
            let first = scheduler.start_next(&[a, b]).expect("first lane starts");
            assert_eq!(first.queue, 1);
            scheduler.release(first.queue, first.staging_bytes);
            // Lane 2 has started fewer bytes, so it goes next even
            // though the class clock is shared.
            let second = scheduler.start_next(&[a, b]).expect("second lane starts");
            assert_eq!(second.queue, 2);
            scheduler.release(second.queue, second.staging_bytes);
        }

        #[test]
        fn note_submit_lifts_idle_lane_clock_to_last_start() {
            let mut scheduler = scheduler(32 << 20);
            let a = front(1, 0, 4 << 20, 4 << 20);
            let started = scheduler.start_next(&[a]).expect("lane 1 starts");
            scheduler.release(started.queue, started.staging_bytes);
            // A different lane of a busy class keeps its own clock.
            scheduler.note_submit(2, 0, true, false);
            assert_eq!(scheduler.lane_clock(2), 0);
            // After lane 1 starts again, a fresh lane 2 submit with
            // nothing waiting catches up to lane 1's last-start clock
            // instead of restarting from zero credit.
            let started = scheduler.start_next(&[a]).expect("lane 1 starts again");
            scheduler.release(started.queue, started.staging_bytes);
            scheduler.note_submit(2, 0, true, false);
            assert_eq!(scheduler.lane_clock(2), 4 << 20);
            // A lane that already had work waiting is not lifted.
            scheduler.note_submit(2, 0, true, true);
            assert_eq!(scheduler.lane_clock(2), 4 << 20);
        }

        #[test]
        fn forget_lane_returns_its_charge_and_register_resets_stale_entry() {
            let mut scheduler = scheduler(32 << 20);
            assert!(scheduler.reserve(7, 0, 8 << 20, 8 << 20));
            scheduler.forget_lane(7);
            assert_eq!(scheduler.staged(), 0);
            assert_eq!(scheduler.lane_staged(7), 0);
            assert!(scheduler.reserve(7, 0, 8 << 20, 8 << 20));
            // A reused guest address registers fresh: the stale charge
            // returns to the total and the clock resets.
            scheduler.register_lane(7);
            assert_eq!(scheduler.staged(), 0);
            assert_eq!(scheduler.lane_clock(7), 0);
        }

        #[test]
        fn state_wrappers_gate_and_report_starvation() {
            let mut state = State::default();
            state.set_staging_budget(16 << 20);
            assert_eq!(state.staging_budget(), 16 << 20);
            assert!(state.try_reserve_staging(1, 0, 10 << 20, 10 << 20));
            assert!(!state.try_reserve_staging(1, 0, 12 << 20, 12 << 20));
            assert_eq!(state.staging_starved_count(), 1);
            assert!(state.staging_is_starved());
            assert_eq!(state.staging_starved_retry_count(), 0);
            state.release_staging(1, 10 << 20);
            // The refused start, retried after the release, is admitted
            // and counted; the starved flag clears with it.
            assert!(state.try_reserve_staging(1, 0, 12 << 20, 12 << 20));
            assert_eq!(state.staging_starved_retry_count(), 1);
            assert!(!state.staging_is_starved());
            state.release_staging(1, 12 << 20);
            assert_eq!(state.staging_staged(), 0);
            assert_eq!(state.lane_staged(1), 0);
            state.forget_staging_lane(1);
        }

        fn scratch_capacity() -> usize {
            DS_DECODE_SCRATCH.with(|cell| cell.borrow().capacity())
        }

        fn scratch_len() -> usize {
            DS_DECODE_SCRATCH.with(|cell| cell.borrow().len())
        }

        fn scratch_byte(index: usize) -> u8 {
            DS_DECODE_SCRATCH.with(|cell| cell.borrow()[index])
        }

        #[test]
        fn decode_scratch_is_capped_after_a_large_landing_and_does_not_regrow() {
            let bound = DS_DECODE_SCRATCH_IDLE_BOUND;
            assert_eq!(bound, 8 << 20);
            // Start from an empty buffer regardless of harness reuse.
            DS_DECODE_SCRATCH.with(|cell| {
                let mut scratch = cell.borrow_mut();
                scratch.clear();
                scratch.shrink_to_fit();
            });
            // One large landing (twice the bound) grows the scratch and
            // leaves a sentinel just inside the bound.
            let large = bound * 2;
            with_decode_scratch(large, |scratch| {
                assert_eq!(scratch.len(), large);
                scratch[0] = 0x11;
                scratch[bound - 1] = 0xAB;
                Ok(())
            })
            .expect("large landing decodes");
            // The landing finished: capacity above the bound is returned.
            let retained = scratch_capacity();
            assert!(
                retained <= bound,
                "retained capacity {retained} exceeds the {bound}-byte idle bound"
            );
            assert_eq!(scratch_byte(bound - 1), 0xAB, "shrink preserves contents");
            // Many small landings reuse the buffer: no regrowth and no
            // re-zeroing of the retained region beyond the requested
            // output slice.
            for round in 0..64 {
                with_decode_scratch(4096, |scratch| {
                    assert_eq!(scratch.len(), 4096);
                    scratch[0] = round as u8;
                    Ok(())
                })
                .expect("small landing decodes");
                let capacity = scratch_capacity();
                assert_eq!(capacity, retained, "small landing {round} regrew the scratch");
                assert!(capacity <= bound);
                assert_eq!(
                    scratch_byte(bound - 1),
                    0xAB,
                    "small landing {round} re-zeroed past its slice"
                );
            }
            assert_eq!(scratch_len(), bound);
        }
    }
