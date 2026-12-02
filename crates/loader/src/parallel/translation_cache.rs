// SPDX-License-Identifier: GPL-3.0-or-later

//! Candidate publication boundary for immutable in-process translations.
//!
//! The cache belongs to one guest address space. Dispatchers may execute
//! read-only translations concurrently. Every change to executable bytes or
//! their mapping must use the exclusive mutation gate. A block that might
//! modify guest code must leave the read-only path before the writing
//! instruction; it may not try to acquire the mutation gate while holding a
//! read lease. Direct links and the existing DBT's JIT arena are not connected
//! to this candidate.
//!
//! Acquire this gate before the guest-memory lock. A callback under the gate
//! must not reenter the cache, even on its read side: a queued writer can
//! make a recursive read deadlock. The mutation callback must apply only the
//! declared change. Every code or mapping writer must participate in the gate.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::RwLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TranslationKey {
    pub rip: u64,
    pub instruction_limit: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CodeRange {
    first: u64,
    last: u64,
}

impl CodeRange {
    /// Calculate an inclusive span without wrapping at the address-space end.
    pub fn new(start: u64, len: usize) -> Result<Self, CacheError<Infallible>> {
        let offset = len.checked_sub(1).ok_or(CacheError::InvalidSource)?;
        let last = start
            .checked_add(offset as u64)
            .ok_or(CacheError::RangeOverflow)?;
        Ok(Self { first: start, last })
    }

    fn intersects(self, other: Self) -> bool {
        self.first <= other.last && other.first <= self.last
    }
}

#[derive(Clone, Copy, Debug)]
pub enum CodeChange {
    Range(CodeRange),
    /// Use when the affected span cannot be proved (for example a new image).
    EntireAddressSpace,
}

impl CodeChange {
    fn affects(self, range: CodeRange) -> bool {
        match self {
            Self::Range(changed) => changed.intersects(range),
            Self::EntireAddressSpace => true,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum CacheError<E> {
    Poisoned,
    InvalidCapacity,
    InvalidKey,
    InvalidSource,
    RangeOverflow,
    Capacity,
    EpochExhausted,
    StaleCandidate,
    SourceMismatch,
    /// The caller's checked source read or memory mutation failed.
    Memory(E),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Publication {
    Published,
    AlreadyPublished,
}

struct Entry<T> {
    range: CodeRange,
    source: Box<[u8]>,
    payload: T,
}

struct State<T> {
    epoch: u64,
    source_bytes: usize,
    entries: HashMap<TranslationKey, Entry<T>>,
}

/// A bounded cache and shared/exclusive code gate. Limits apply to resident
/// entries and their source bytes, plus the source size of any single ticket.
/// Worker count and allocation quotas must separately bound simultaneous
/// compilation candidates and their payloads, including retired payloads
/// whose destructors have yet to finish. Payloads must own immutable
/// dependencies through the read lease. There is no unsafe Send/Sync
/// implementation for native code pointers.
pub struct TranslationCache<T> {
    max_entries: usize,
    max_source_bytes: usize,
    state: RwLock<State<T>>,
}

/// Source captured under the cache gate. Compilation may run outside the
/// gate; a changed epoch makes later publication fail explicitly.
pub struct Candidate<'a, T> {
    cache: &'a TranslationCache<T>,
    key: TranslationKey,
    epoch: u64,
    range: CodeRange,
    source: Box<[u8]>,
}

impl<T> TranslationCache<T> {
    pub fn new(
        max_entries: usize,
        max_source_bytes: usize,
    ) -> Result<Self, CacheError<Infallible>> {
        if max_entries == 0 || max_source_bytes == 0 {
            return Err(CacheError::InvalidCapacity);
        }
        Ok(Self {
            max_entries,
            max_source_bytes,
            state: RwLock::new(State {
                epoch: 0,
                source_bytes: 0,
                entries: HashMap::new(),
            }),
        })
    }

    /// Capture exactly the bytes consumed by a decoder while code mutations
    /// are excluded. The capture must use the checked executable fetch path.
    pub fn prepare<E>(
        &self,
        key: TranslationKey,
        capture: impl FnOnce() -> Result<Box<[u8]>, E>,
    ) -> Result<Candidate<'_, T>, CacheError<E>> {
        if key.instruction_limit == 0 {
            return Err(CacheError::InvalidKey);
        }
        let state = self.state.read().map_err(|_| CacheError::Poisoned)?;
        let source = capture().map_err(CacheError::Memory)?;
        let len = source.len();
        if len == 0 {
            return Err(CacheError::InvalidSource);
        }
        if len > self.max_source_bytes {
            return Err(CacheError::Capacity);
        }
        let range = CodeRange {
            first: key.rip,
            last: key
                .rip
                .checked_add((len - 1) as u64)
                .ok_or(CacheError::RangeOverflow)?,
        };
        Ok(Candidate {
            cache: self,
            key,
            epoch: state.epoch,
            range,
            source,
        })
    }

    /// Re-check the source and execute a read-only translation under a shared
    /// lease. The reader must check execute permission and return current
    /// guest bytes. Neither callback may reenter this cache. Do not retain
    /// code pointers or executable dependencies for use beyond the callback.
    pub fn with_readonly<E, R>(
        &self,
        key: TranslationKey,
        read_source: impl FnOnce(u64, usize) -> Result<Box<[u8]>, E>,
        execute: impl FnOnce(&T) -> R,
    ) -> Result<Option<R>, CacheError<E>> {
        let state = self.state.read().map_err(|_| CacheError::Poisoned)?;
        let Some(entry) = state.entries.get(&key) else {
            return Ok(None);
        };
        let current = read_source(key.rip, entry.source.len()).map_err(CacheError::Memory)?;
        if current != entry.source {
            return Err(CacheError::SourceMismatch);
        }
        Ok(Some(execute(&entry.payload)))
    }

    /// Wait for active read-only executions, retire intersecting entries and
    /// perform a checked code or mapping change while new leases are excluded.
    /// A failed mutation still retires its range conservatively. Any outstanding
    /// compilation ticket becomes stale, including tickets for disjoint ranges.
    pub fn mutate_code<E, R>(
        &self,
        changed: CodeChange,
        mutation: impl FnOnce() -> Result<R, E>,
    ) -> Result<R, CacheError<E>> {
        // Keep retired payloads alive until the gate is released, including
        // during unwinding, so their destructors cannot reenter a held gate.
        let mut retired = Vec::new();
        let result = {
            let mut state = self.state.write().map_err(|_| CacheError::Poisoned)?;
            state.epoch = state
                .epoch
                .checked_add(1)
                .ok_or(CacheError::EpochExhausted)?;
            retired.extend(
                state
                    .entries
                    .extract_if(|_, entry| changed.affects(entry.range)),
            );
            state.source_bytes -= retired
                .iter()
                .map(|(_, entry)| entry.source.len())
                .sum::<usize>();
            mutation().map_err(CacheError::Memory)
        };
        drop(retired);
        result
    }
}

impl<T> Candidate<'_, T> {
    pub fn source(&self) -> &[u8] {
        &self.source
    }

    /// Publish one immutable translation. A second compiler for the same key
    /// and source wins no replacement; its payload is discarded. A change
    /// to the source epoch forces the caller to capture from guest memory again.
    pub fn publish(self, payload: T) -> Result<Publication, CacheError<Infallible>> {
        let mut state = self.cache.state.write().map_err(|_| CacheError::Poisoned)?;
        if state.epoch != self.epoch {
            return Err(CacheError::StaleCandidate);
        }
        if let Some(existing) = state.entries.get(&self.key) {
            if existing.source != self.source {
                return Err(CacheError::SourceMismatch);
            }
            return Ok(Publication::AlreadyPublished);
        }
        if state.entries.len() == self.cache.max_entries
            || self.source.len() > self.cache.max_source_bytes - state.source_bytes
        {
            return Err(CacheError::Capacity);
        }
        state.source_bytes += self.source.len();
        state.entries.insert(
            self.key,
            Entry {
                range: self.range,
                source: self.source,
                payload,
            },
        );
        Ok(Publication::Published)
    }
}
