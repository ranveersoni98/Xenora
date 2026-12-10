/// The verification epoch of a retired link target. Live epochs start at 1.
const RETIRED_EPOCH: u64 = 0;

/// The epoch a chain takes once no further link may be followed. No target
/// is ever verified in it.
const STOPPED_EPOCH: u64 = u64::MAX;

/// Where a link enters a translated full block. Read by the exit stubs of the
/// blocks linked to it.
#[repr(C)]
struct LinkTarget {
    /// The engine epoch in which the dispatcher last selected this block for
    /// `start` and found its guest bytes unchanged, or [`RETIRED_EPOCH`].
    verified_epoch: u64,
    /// Guest address of the block's first instruction.
    start: u64,
    /// Host address of the block's first instruction after the prologue.
    body: u64,
    native_block: Option<JitBlock>,
    body_word: usize,
}

/// One static successor of a block: the guest address control reaches and the
/// target installed for it, or 0.
#[repr(C)]
struct LinkSlot {
    target: u64,
    rip: u64,
    branch_site: Option<JitBranchSite>,
}

const TARGET_EPOCH_OFFSET: u32 = std::mem::offset_of!(LinkTarget, verified_epoch) as u32;
const TARGET_START_OFFSET: u32 = std::mem::offset_of!(LinkTarget, start) as u32;
const TARGET_BODY_OFFSET: u32 = std::mem::offset_of!(LinkTarget, body) as u32;
const SLOT_TARGET_OFFSET: u32 = std::mem::offset_of!(LinkSlot, target) as u32;

/// The link records of one translated full block.
struct BlockLinks {
    target: LinkTarget,
    /// A block has at most two static successors, both sides of a `Jcc`.
    slots: [LinkSlot; 2],
    native_branch_publication: bool,
    branch_words: [Option<usize>; 2],
}

impl BlockLinks {
    fn vacant() -> Self {
        Self {
            target: LinkTarget {
                verified_epoch: RETIRED_EPOCH,
                start: 0,
                body: 0,
                native_block: None,
                body_word: 0,
            },
            slots: std::array::from_fn(|_| LinkSlot {
                target: 0,
                rip: 0,
                branch_site: None,
            }),
            native_branch_publication: false,
            branch_words: [None; 2],
        }
    }
}

/// Owner of every [`BlockLinks`]. Emitted code embeds their host addresses and
/// slots point at them, so each lives at a fixed address until the engine,
/// with its code cache, is dropped. They are allocated in chunks, so
/// translating a block does not allocate.
#[derive(Default)]
struct LinkArena {
    chunks: Vec<*mut [BlockLinks]>,
    /// Records handed out from the last chunk.
    used: usize,
}

const LINK_CHUNK: usize = 64;

impl LinkArena {
    fn allocate(&mut self, start: u64, native_branch_publication: bool) -> *mut BlockLinks {
        if self.chunks.is_empty() || self.used == LINK_CHUNK {
            let chunk: Box<[BlockLinks]> = (0..LINK_CHUNK).map(|_| BlockLinks::vacant()).collect();
            self.chunks.push(Box::into_raw(chunk));
            self.used = 0;
        }
        let chunk = self.chunks[self.chunks.len() - 1];
        // SAFETY: `used` < LINK_CHUNK, so the record is inside the chunk,
        // and no other pointer to it has been handed out.
        unsafe {
            let links = chunk.cast::<BlockLinks>().add(self.used);
            (*links).target.start = start;
            (*links).native_branch_publication = native_branch_publication;
            self.used += 1;
            links
        }
    }

    /// Resolve a publication attempt. An error from the emitter comes before
    /// any native bytes are published, so no code can hold this tail record.
    /// Once the emitter succeeds, keep the record even if a later step fails.
    fn finish_publication<T>(
        &mut self,
        links: *mut BlockLinks,
        publication: Result<T, JitError>,
    ) -> Result<T, ExitReason> {
        publication.map_err(|_| {
            if !links.is_null() {
                let chunk = *self.chunks.last().expect("unpublished link chunk");
                let index = self.used - 1;
                // SAFETY: Allocation handed out this final slot and the
                // failed emitter did not publish code referring to it.
                unsafe {
                    assert_eq!(links, chunk.cast::<BlockLinks>().add(index));
                    if index == 0 {
                        let chunk = self.chunks.pop().expect("tail link chunk");
                        drop(Box::from_raw(chunk));
                        self.used = if self.chunks.is_empty() {
                            0
                        } else {
                            LINK_CHUNK
                        };
                    } else {
                        *links = BlockLinks::vacant();
                        self.used = index;
                    }
                }
            }
            ExitReason::JitCacheExhausted
        })
    }
}

impl Drop for LinkArena {
    fn drop(&mut self) {
        for chunk in self.chunks.drain(..) {
            // SAFETY: each chunk came from `Box::into_raw` and is freed once.
            drop(unsafe { Box::from_raw(chunk) });
        }
    }
}

/// Pages are 4 KiB, the smallest x86-64 page; a store can only write
/// translated bytes on a page that holds some.
const CODE_PAGE_SHIFT: u32 = 12;

/// The guest pages that hold bytes of cached translations, as sorted,
/// disjoint and non-adjacent half-open runs of page numbers.
#[derive(Default)]
struct CodePages {
    runs: Vec<(u64, u64)>,
}

impl CodePages {
    /// Record the pages of `len` translated bytes from `start`. A range that
    /// would pass the end of the address space is clamped to its last page.
    fn insert(&mut self, start: u64, len: u64) {
        let Some(last_byte) = len.checked_sub(1) else {
            return;
        };
        let first = start >> CODE_PAGE_SHIFT;
        let end = (start.saturating_add(last_byte) >> CODE_PAGE_SHIFT) + 1;
        // Runs that overlap or touch [first, end) merge into one.
        let from = self.runs.partition_point(|&(_, run_end)| run_end < first);
        let to = from + self.runs[from..].partition_point(|&(run_start, _)| run_start <= end);
        let merged = self.runs[from..to]
            .iter()
            .fold((first, end), |(low, high), &(run_start, run_end)| {
                (low.min(run_start), high.max(run_end))
            });
        self.runs.splice(from..to, [merged]);
    }

    /// Whether a store of `size` bytes at `address` touches any of `runs`.
    fn touches(runs: &[(u64, u64)], address: u64, size: u64) -> bool {
        let first = address >> CODE_PAGE_SHIFT;
        let last = address.saturating_add(size.saturating_sub(1)) >> CODE_PAGE_SHIFT;
        let index = runs.partition_point(|&(_, run_end)| run_end <= first);
        runs.get(index)
            .is_some_and(|&(run_start, _)| run_start <= last)
    }
}

/// A translated block and the guest bytes it was translated from.
///
/// A cached block is only valid while those bytes are still executable at the
/// same address. Guest stores into code (Intel SDM Vol. 3A 11.6) and a different
/// address space at the same address both change them.
struct CachedBlock {
    code: *const u8,
    start: u64,
    source: Box<[u8]>,
    /// Link records of a full block; null for a budget-limited one.
    links: *mut BlockLinks,
    /// Native bytes emitted for this translation, for hot-block reporting.
    native_bytes: usize,
}

/// One decoded basic block and exactly the guest bytes its decoder consumed.
struct DecodedBlock {
    next_rip: u64,
    source: Box<[u8]>,
}

/// Result of translating decoded instructions into ARM64 words.
///
/// The same emission path serves a cold translation and the fresh translation
/// that validates a persistent-cache entry. Validation passes no link records,
/// so it rejects any entry whose words would require host addresses.
struct EmittedWords {
    /// Word offset of the first guest instruction, for a link target body.
    body: usize,
    /// Whether every emitted word is free of host pointers and direct links.
    portable: bool,
    /// Exact-length storage whose instruction addresses are used by helpers.
    helper_insns: Option<Box<[Insn]>>,
}

/// A block the dispatcher selected: its entry point, link records and the
/// identity and translation sizes needed by optional profiling.
struct SelectedBlock {
    code: *const u8,
    links: *mut BlockLinks,
    key: (u64, usize),
    source_len: usize,
    native_bytes: usize,
}

impl CachedBlock {
    fn is_current(&self, memory: &GuestMemory) -> bool {
        // Use the same first mapping that instruction fetch would select.
        // If it covers the entire span, read_bytes checks the guard bit and
        // copies directly from that mapping without allocating.
        const MAX_SOURCE_LEN: usize = MAX_BLOCK_INSTRUCTIONS * MAX_INSTRUCTION_LEN;
        let len = self.source.len();
        if (1..=MAX_SOURCE_LEN).contains(&len)
            && let Some(end) = self.start.checked_add(len as u64)
            && let Some(region) = memory.committed_region_info(self.start)
            && end <= region.end
            && region.permissions.read
            && region.permissions.execute
        {
            let mut bytes = [0; MAX_SOURCE_LEN];
            let bytes = &mut bytes[..len];
            if memory.read_bytes(self.start, bytes).is_ok() {
                return bytes == self.source.as_ref();
            }
        }

        self.source.iter().enumerate().all(|(offset, &byte)| {
            let address = self.start.wrapping_add(offset as u64);
            matches!(memory.fetch_instruction_byte(address), Ok(current) if current == byte)
        })
    }
}

