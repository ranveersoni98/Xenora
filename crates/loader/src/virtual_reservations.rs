// SPDX-License-Identifier: GPL-3.0-or-later

//! Candidate metadata for sparse guest virtual memory. No guest byte storage
//! or host page mapping is created here. Integration with GuestMemory must
//! coordinate this state with its payload and all other address-space owners.

use std::collections::BTreeMap;

const PAGE: u64 = 4096;
const GRANULARITY: u64 = 65536;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Protection {
    NoAccess,
    ReadOnly,
    ReadWrite,
    GuardReadOnly,
    GuardReadWrite,
}

impl Protection {
    fn without_guard(self) -> Self {
        match self {
            Self::GuardReadOnly => Self::ReadOnly,
            Self::GuardReadWrite => Self::ReadWrite,
            other => other,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum State {
    Free,
    Reserved,
    Committed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Query {
    pub base: u64,
    pub size: u64,
    pub allocation_base: Option<u64>,
    pub allocation_protection: Option<Protection>,
    pub state: State,
    pub protection: Option<Protection>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    InvalidRange,
    AddressUnavailable,
    NotReserved,
    NotCommitted,
    CommitmentLimit,
    MetadataLimit,
    NotWriteWatch,
    NotWritable,
    InsufficientCapacity { required: usize },
}

/// Host-selected bounds. Charge committed bytes separately from metadata so
/// huge address reservations do not consume the commitment budget. At most
/// one run exists per committed page, so the commitment limit also bounds
/// the retained run metadata without blocking a decommit or guard split.
/// Write-watch metadata retains at most one dirty address per committed page. The
/// host must configure the limits using its storage and pressure policy.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub committed_bytes: u64,
    pub reservations: usize,
}

/// Data-only subset of the public `MEM_ADDRESS_REQUIREMENTS` structure.
/// A zero field leaves that restriction unspecified; the upper address is inclusive.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AddressRequirements {
    pub lowest: u64,
    pub highest: u64,
    pub alignment: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Run {
    start: u64,
    end: u64,
    protection: Protection,
}

#[derive(Debug)]
struct Reservation {
    end: u64,
    allocation_protection: Protection,
    runs: Box<[Run]>,
    // Present only for reservations created with write-watch enabled.
    // Sorted, unique page starts; storage grows with recorded writes.
    dirty_pages: Option<Vec<u64>>,
}

#[derive(Debug)]
pub struct Reservations {
    lower: u64,
    upper: u64,
    limits: Limits,
    committed: u64,
    run_count: usize,
    entries: BTreeMap<u64, Reservation>,
}

impl Reservations {
    /// The supplied half-open interval is available for virtual reservations.
    /// Both endpoints are guest addresses; the lower bound is also allocation
    /// granularity aligned. Other address-space owners are outside this model.
    pub fn new(lower: u64, upper: u64, limits: Limits) -> Result<Self, Error> {
        if lower == 0
            || !lower.is_multiple_of(GRANULARITY)
            || !upper.is_multiple_of(PAGE)
            || lower >= upper
        {
            return Err(Error::InvalidRange);
        }
        Ok(Self {
            lower,
            upper,
            limits,
            committed: 0,
            run_count: 0,
            entries: BTreeMap::new(),
        })
    }

    pub fn committed_bytes(&self) -> u64 {
        self.committed
    }

    pub fn reservation_count(&self) -> usize {
        self.entries.len()
    }

    pub fn committed_run_count(&self) -> usize {
        self.run_count
    }

    /// Reserve every page touched by the requested byte interval. An explicit
    /// base is rounded down to 64 KiB, and an automatic base is first-fit.
    pub fn reserve(
        &mut self,
        address: u64,
        size: u64,
        protection: Protection,
    ) -> Result<u64, Error> {
        if self.entries.len() >= self.limits.reservations {
            return Err(Error::MetadataLimit);
        }
        let (base, end) = if address == 0 {
            let span = checked_end(0, size)?;
            let base = self.first_fit(span)?;
            (base, base.checked_add(span).ok_or(Error::InvalidRange)?)
        } else {
            (address & !(GRANULARITY - 1), checked_end(address, size)?)
        };
        if base < self.lower || end > self.upper || self.overlaps(base, end) {
            return Err(Error::AddressUnavailable);
        }
        self.entries.insert(
            base,
            Reservation {
                end,
                allocation_protection: protection,
                runs: Box::default(),
                dirty_pages: None,
            },
        );
        Ok(base)
    }

    /// Reserve and commit in one transaction. The candidate commits the entire
    /// rounded reservation, including a granularity-expanded prefix for an
    /// explicit unaligned request; Windows comparison of that case is pending.
    /// On failure, the address remains available for a subsequent reservation.
    pub fn reserve_and_commit(
        &mut self,
        address: u64,
        size: u64,
        protection: Protection,
    ) -> Result<u64, Error> {
        let base = self.reserve(address, size, protection)?;
        let end = self.entries[&base].end;
        if let Err(error) = self.commit(base, end - base, protection) {
            self.entries.remove(&base);
            return Err(error);
        }
        Ok(base)
    }

    /// Reserve, or reserve and commit, with the address requirements of
    /// VirtualAlloc2. Unlike VirtualAlloc, an explicit address and the size
    /// must already satisfy the documented alignment rules. Other extended
    /// parameters and placeholder operations are outside this candidate.
    /// This table intersects the requested bounds with its managed window;
    /// the service must also validate the process-wide maximum address.
    pub fn reserve_with_requirements(
        &mut self,
        address: u64,
        size: u64,
        protection: Protection,
        requirements: AddressRequirements,
        commit: bool,
    ) -> Result<u64, Error> {
        if size == 0 || !size.is_multiple_of(PAGE) {
            return Err(Error::InvalidRange);
        }
        let base = if address == 0 {
            let (lower, upper, alignment) = self.requirement_bounds(requirements)?;
            self.first_fit_aligned(size, lower, upper, alignment)?
        } else {
            if requirements != AddressRequirements::default()
                || !address.is_multiple_of(GRANULARITY)
            {
                return Err(Error::InvalidRange);
            }
            address
        };
        if commit {
            self.reserve_and_commit(base, size, protection)
        } else {
            self.reserve(base, size, protection)
        }
    }

    /// Only previously reserved pages can be committed. Existing committed
    /// runs retain their protection, and only newly committed bytes are charged.
    /// Protection retention when the caller supplies a different protection
    /// on repeat commit is the candidate policy, awaiting Windows comparison.
    pub fn commit(
        &mut self,
        address: u64,
        size: u64,
        protection: Protection,
    ) -> Result<u64, Error> {
        let (start, end) = page_range(address, size)?;
        let base = self.containing(start, end)?;
        self.update(base, start, end, |old| old.or(Some(protection)))?;
        Ok(start)
    }

    /// Decommit all touched pages, possibly including already reserved pages.
    /// Size zero specifies the whole reservation at its original base.
    /// The candidate clears dirty addresses for decommitted pages; native
    /// Windows comparison of this policy is pending.
    pub fn decommit(&mut self, address: u64, size: u64) -> Result<(), Error> {
        let (base, start, end) = if size == 0 {
            let entry = self.entries.get(&address).ok_or(Error::NotReserved)?;
            (address, address, entry.end)
        } else {
            let (start, end) = page_range(address, size)?;
            (self.containing(start, end)?, start, end)
        };
        if start == base && end == self.entries[&base].end {
            let entry = self.entries.get_mut(&base).expect("validated reservation");
            self.committed -= run_bytes(&entry.runs);
            self.run_count -= entry.runs.len();
            entry.runs = Box::default();
            if let Some(pages) = &mut entry.dirty_pages {
                *pages = Vec::new();
            }
            return Ok(());
        }
        self.update(base, start, end, |_| None)?;
        if let Some(pages) = &mut self
            .entries
            .get_mut(&base)
            .expect("validated reservation")
            .dirty_pages
        {
            clear_dirty_range(pages, start, end);
        }
        Ok(())
    }

    /// Change protection only if every page is committed within one original
    /// reservation. Returns the first page's previous protection.
    pub fn protect(
        &mut self,
        address: u64,
        size: u64,
        protection: Protection,
    ) -> Result<Protection, Error> {
        let (start, end) = page_range(address, size)?;
        let base = self.containing(start, end)?;
        let mut cursor = start;
        let mut previous = None;
        for run in &self.entries[&base].runs {
            if run.end <= cursor {
                continue;
            }
            if run.start > cursor {
                break;
            }
            previous.get_or_insert(run.protection);
            cursor = run.end.min(end);
            if cursor == end {
                break;
            }
        }
        if cursor != end {
            return Err(Error::NotCommitted);
        }
        self.update(base, start, end, |_| Some(protection))?;
        previous.ok_or(Error::NotCommitted)
    }

    /// Consume a guard marker on a committed page. The caller must deliver the
    /// one-shot exception and apply the underlying access permissions on retry.
    /// This operation alone does not perform or authorize a memory access.
    /// Integration must ensure one-shot guard retirement even if the host
    /// cannot allocate metadata for a split.
    pub fn consume_guard(&mut self, address: u64) -> Result<bool, Error> {
        let query = self.query(address)?;
        let protection = query.protection.ok_or(Error::NotCommitted)?;
        let plain = protection.without_guard();
        if plain == protection {
            return Ok(false);
        }
        self.protect(query.base, PAGE, plain)?;
        Ok(true)
    }

    /// Release requires the original reservation base and size zero.
    pub fn release(&mut self, address: u64, size: u64) -> Result<(), Error> {
        if size != 0 {
            return Err(Error::InvalidRange);
        }
        let entry = self.entries.remove(&address).ok_or(Error::NotReserved)?;
        self.committed -= run_bytes(&entry.runs);
        self.run_count -= entry.runs.len();
        Ok(())
    }

    /// Query the suffix of an interval with uniform state/protection from the
    /// page containing `address`, bounded by the original allocation.
    pub fn query(&self, address: u64) -> Result<Query, Error> {
        let page = address & !(PAGE - 1);
        if page < self.lower || page >= self.upper {
            return Err(Error::InvalidRange);
        }
        if let Some((&base, entry)) = self.entries.range(..=page).next_back()
            && page < entry.end
        {
            let next = entry.runs.iter().find(|run| run.end > page);
            let (end, state, protection) = match next {
                Some(run) if run.start <= page => (run.end, State::Committed, Some(run.protection)),
                Some(run) => (run.start, State::Reserved, None),
                None => (entry.end, State::Reserved, None),
            };
            return Ok(Query {
                base: page,
                size: end - page,
                allocation_base: Some(base),
                allocation_protection: Some(entry.allocation_protection),
                state,
                protection,
            });
        }
        let end = self
            .entries
            .range(page..)
            .next()
            .map_or(self.upper, |(&base, _)| base);
        Ok(Query {
            base: page,
            size: end - page,
            allocation_base: None,
            allocation_protection: None,
            state: State::Free,
            protection: None,
        })
    }

    fn requirement_bounds(
        &self,
        requirements: AddressRequirements,
    ) -> Result<(u64, u64, u64), Error> {
        if !requirements.lowest.is_multiple_of(GRANULARITY) {
            return Err(Error::InvalidRange);
        }
        let upper = if requirements.highest == 0 {
            self.upper
        } else {
            let end = requirements
                .highest
                .checked_add(1)
                .ok_or(Error::InvalidRange)?;
            if !end.is_multiple_of(GRANULARITY) {
                return Err(Error::InvalidRange);
            }
            self.upper.min(end)
        };
        let alignment = if requirements.alignment == 0 {
            GRANULARITY
        } else {
            requirements.alignment
        };
        if alignment < GRANULARITY || !alignment.is_power_of_two() {
            return Err(Error::InvalidRange);
        }
        Ok((self.lower.max(requirements.lowest), upper, alignment))
    }

    fn first_fit(&self, size: u64) -> Result<u64, Error> {
        self.first_fit_aligned(size, self.lower, self.upper, GRANULARITY)
    }

    fn first_fit_aligned(
        &self,
        size: u64,
        lower: u64,
        upper: u64,
        alignment: u64,
    ) -> Result<u64, Error> {
        let mut start = lower
            .checked_next_multiple_of(alignment)
            .ok_or(Error::AddressUnavailable)?;
        for (&base, entry) in &self.entries {
            if entry.end <= start {
                continue;
            }
            if base >= upper {
                break;
            }
            if start <= base && size <= base - start {
                return Ok(start);
            }
            start = entry
                .end
                .checked_next_multiple_of(alignment)
                .ok_or(Error::AddressUnavailable)?;
        }
        if start <= upper && size <= upper - start {
            Ok(start)
        } else {
            Err(Error::AddressUnavailable)
        }
    }

    fn overlaps(&self, base: u64, end: u64) -> bool {
        self.entries
            .range(..end)
            .next_back()
            .is_some_and(|(_, entry)| entry.end > base)
    }

    fn containing(&self, start: u64, end: u64) -> Result<u64, Error> {
        self.entries
            .range(..=start)
            .next_back()
            .filter(|(_, entry)| end <= entry.end)
            .map(|(&base, _)| base)
            .ok_or(Error::NotReserved)
    }

    fn update(
        &mut self,
        base: u64,
        start: u64,
        end: u64,
        transform: impl Fn(Option<Protection>) -> Option<Protection>,
    ) -> Result<(), Error> {
        let entry = &self.entries[&base];
        let mut runs = Vec::new();
        // A rewrite can introduce at most two split boundaries and a new run
        // for each previously uncommitted gap. Allocate metadata fallibly.
        let capacity = entry.runs.len().saturating_mul(2).saturating_add(3);
        runs.try_reserve_exact(capacity)
            .map_err(|_| Error::MetadataLimit)?;
        let mut cursor = start;
        for run in &entry.runs {
            if run.end <= start {
                push_run(&mut runs, run.start, run.end, Some(run.protection));
                continue;
            }
            if run.start >= end {
                push_run(&mut runs, cursor, end, transform(None));
                cursor = end;
                push_run(&mut runs, run.start, run.end, Some(run.protection));
                continue;
            }
            let overlap_start = start.max(run.start);
            let overlap_end = end.min(run.end);
            push_run(&mut runs, run.start, overlap_start, Some(run.protection));
            push_run(&mut runs, cursor, overlap_start, transform(None));
            push_run(
                &mut runs,
                overlap_start,
                overlap_end,
                transform(Some(run.protection)),
            );
            push_run(&mut runs, overlap_end, run.end, Some(run.protection));
            cursor = overlap_end;
        }
        push_run(&mut runs, cursor, end, transform(None));

        let committed = self.committed - run_bytes(&entry.runs) + run_bytes(&runs);
        let run_count = self.run_count - entry.runs.len() + runs.len();
        if committed > self.limits.committed_bytes {
            return Err(Error::CommitmentLimit);
        }
        self.entries
            .get_mut(&base)
            .expect("validated reservation")
            .runs = runs.into_boxed_slice();
        self.committed = committed;
        self.run_count = run_count;
        Ok(())
    }
}

// This candidate is imported separately by the reservation-only and write-watch
// integration targets; only the latter exercises these entry points.
#[allow(
    dead_code,
    reason = "standalone candidate is compiled by separate integration targets"
)]
impl Reservations {
    /// Reserve a write-watched region, optionally committing it in one
    /// transaction. Tracking remains enabled until release, and initially no
    /// pages are dirty. The reservation uses the ordinary placement rules.
    pub fn reserve_write_watch(
        &mut self,
        address: u64,
        size: u64,
        protection: Protection,
        commit: bool,
    ) -> Result<u64, Error> {
        let base = if commit {
            self.reserve_and_commit(address, size, protection)?
        } else {
            self.reserve(address, size, protection)?
        };
        self.entries
            .get_mut(&base)
            .expect("validated reservation")
            .dirty_pages = Some(Vec::new());
        Ok(base)
    }

    /// Record all pages touched by a successful write to a watched region.
    /// The caller coordinates this metadata with the actual guest byte write.
    /// Guard consumption and fault delivery remain separate operations.
    pub fn mark_written(&mut self, address: u64, size: u64) -> Result<(), Error> {
        let (start, end) = page_range(address, size)?;
        let base = self.containing(start, end)?;
        let entry = self.entries.get_mut(&base).expect("validated reservation");
        let pages = entry.dirty_pages.as_mut().ok_or(Error::NotWriteWatch)?;
        let mut cursor = start;
        for run in &entry.runs {
            if run.end <= cursor {
                continue;
            }
            if run.start > cursor {
                break;
            }
            if run.protection != Protection::ReadWrite {
                return Err(Error::NotWritable);
            }
            cursor = run.end.min(end);
            if cursor == end {
                break;
            }
        }
        if cursor != end {
            return Err(Error::NotCommitted);
        }

        let range = dirty_range(pages, start, end);
        let count = usize::try_from((end - start) / PAGE).map_err(|_| Error::MetadataLimit)?;
        let additional = count - range.len();
        let new_len = pages
            .len()
            .checked_add(additional)
            .ok_or(Error::MetadataLimit)?;
        pages
            .try_reserve_exact(additional)
            .map_err(|_| Error::MetadataLimit)?;
        let old_len = pages.len();
        pages.resize(new_len, 0);
        pages.copy_within(range.end..old_len, range.end + additional);
        for (page, address) in pages[range.start..range.start + count]
            .iter_mut()
            .zip((start..end).step_by(PAGE as usize))
        {
            *page = address;
        }
        Ok(())
    }

    /// Return dirty page starts in ascending order for the touched pages of
    /// a byte range within one watched reservation, including reserved gaps.
    /// The candidate reports insufficient capacity with the required count
    /// and leaves tracking intact; native Windows comparison is pending.
    /// With reset enabled only the returned range is cleared on success.
    pub fn get_write_watch(
        &mut self,
        address: u64,
        size: u64,
        capacity: usize,
        reset: bool,
    ) -> Result<Vec<u64>, Error> {
        let (start, end) = page_range(address, size)?;
        let base = self.containing(start, end)?;
        let pages = self
            .entries
            .get_mut(&base)
            .expect("validated reservation")
            .dirty_pages
            .as_mut()
            .ok_or(Error::NotWriteWatch)?;
        let range = dirty_range(pages, start, end);
        if range.len() > capacity {
            return Err(Error::InsufficientCapacity {
                required: range.len(),
            });
        }
        let mut written = Vec::new();
        written
            .try_reserve_exact(range.len())
            .map_err(|_| Error::MetadataLimit)?;
        written.extend_from_slice(&pages[range.clone()]);
        if reset {
            pages.drain(range);
            pages.shrink_to_fit();
        }
        Ok(written)
    }

    /// Clear the tracked writes in the exact page-rounded range within one
    /// watched reservation. Tracking remains enabled.
    pub fn reset_write_watch(&mut self, address: u64, size: u64) -> Result<(), Error> {
        let (start, end) = page_range(address, size)?;
        let base = self.containing(start, end)?;
        let pages = self
            .entries
            .get_mut(&base)
            .expect("validated reservation")
            .dirty_pages
            .as_mut()
            .ok_or(Error::NotWriteWatch)?;
        clear_dirty_range(pages, start, end);
        Ok(())
    }
}

fn checked_end(address: u64, size: u64) -> Result<u64, Error> {
    if size == 0 {
        return Err(Error::InvalidRange);
    }
    address
        .checked_add(size)
        .and_then(|end| end.checked_next_multiple_of(PAGE))
        .ok_or(Error::InvalidRange)
}

fn page_range(address: u64, size: u64) -> Result<(u64, u64), Error> {
    Ok((address & !(PAGE - 1), checked_end(address, size)?))
}

fn dirty_range(pages: &[u64], start: u64, end: u64) -> std::ops::Range<usize> {
    pages.partition_point(|&page| page < start)..pages.partition_point(|&page| page < end)
}

fn clear_dirty_range(pages: &mut Vec<u64>, start: u64, end: u64) {
    pages.drain(dirty_range(pages, start, end));
    pages.shrink_to_fit();
}

fn run_bytes(runs: &[Run]) -> u64 {
    runs.iter().map(|run| run.end - run.start).sum()
}

fn push_run(runs: &mut Vec<Run>, start: u64, end: u64, protection: Option<Protection>) {
    if let Some(protection) = protection
        && start < end
    {
        if let Some(last) = runs.last_mut()
            && last.end == start
            && last.protection == protection
        {
            last.end = end;
        } else {
            runs.push(Run {
                start,
                end,
                protection,
            });
        }
    }
}
