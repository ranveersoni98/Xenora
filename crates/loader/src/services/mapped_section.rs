// SPDX-License-Identifier: GPL-3.0-or-later

//! Candidate data backing for Win32 mapped sections. Views operate on checked
//! offsets, not guest pointers. Runtime handle lookup, guest placement and
//! integration with its file and memory ownership remain outside this model.

use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const PAGE: u64 = 4096;
const GRANULARITY: u64 = 65536;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Protection {
    ReadOnly,
    ReadWrite,
    WriteCopy,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Access {
    Read,
    SharedWrite,
    Copy,
}

#[derive(Debug)]
pub enum Error {
    InvalidSize,
    InvalidOffset,
    OutOfRange,
    AccessDenied,
    CommitmentLimit,
    Allocation,
    Io(io::Error),
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Debug)]
struct BudgetState {
    limit: u64,
    used: AtomicU64,
}

/// Shared logical commitment accounting. The host chooses the budget; a
/// successful charge does not itself create host page storage.
#[derive(Clone, Debug)]
pub struct CommitmentBudget(Arc<BudgetState>);

impl CommitmentBudget {
    pub fn new(limit: u64) -> Self {
        Self(Arc::new(BudgetState {
            limit,
            used: AtomicU64::new(0),
        }))
    }

    /// Bound logical commitment by physical RAM minus host headroom and an
    /// administrator-selected ceiling. The caller must supply measured host
    /// capacity, and must separately account for current pressure, Metal and
    /// other guest allocations before using this as a machine-wide budget.
    pub fn from_host_capacity(physical_bytes: u64, headroom: u64, ceiling: u64) -> Self {
        let available = physical_bytes.saturating_sub(headroom).min(ceiling);
        Self::new(available & !(PAGE - 1))
    }

    pub fn limit(&self) -> u64 {
        self.0.limit
    }

    pub fn used(&self) -> u64 {
        self.0.used.load(Ordering::Acquire)
    }

    fn charge(&self, bytes: u64) -> Result<Charge, Error> {
        let amount = bytes
            .checked_next_multiple_of(PAGE)
            .ok_or(Error::CommitmentLimit)?;
        self.0
            .used
            .try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                used.checked_add(amount)
                    .filter(|&next| next <= self.0.limit)
            })
            .map_err(|_| Error::CommitmentLimit)?;
        Ok(Charge {
            budget: self.clone(),
            amount,
        })
    }
}

#[derive(Debug)]
struct Charge {
    budget: CommitmentBudget,
    amount: u64,
}

impl Drop for Charge {
    fn drop(&mut self) {
        let previous = self.budget.0.used.fetch_sub(self.amount, Ordering::AcqRel);
        debug_assert!(previous >= self.amount);
    }
}

#[derive(Default, Debug)]
struct SparsePages {
    pages: BTreeMap<u64, Box<[u8]>>,
}

impl SparsePages {
    /// Prepare all missing pages before mutating any content, so a failed
    /// allocation or initializer leaves the previous bytes untouched. This
    /// covers recoverable errors, not process-wide allocator termination.
    fn prepare(
        &mut self,
        offset: u64,
        length: usize,
        mut initialize: impl FnMut(u64, &mut [u8]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        if length == 0 {
            return Ok(());
        }
        let mut pending = Vec::new();
        let first = offset / PAGE;
        let last = (offset + length as u64 - 1) / PAGE;
        for index in first..=last {
            if self.pages.contains_key(&index) {
                continue;
            }
            let mut page = Vec::new();
            page.try_reserve_exact(PAGE as usize)
                .map_err(|_| Error::Allocation)?;
            page.resize(PAGE as usize, 0);
            initialize(index * PAGE, &mut page)?;
            pending.try_reserve(1).map_err(|_| Error::Allocation)?;
            pending.push((index, page.into_boxed_slice()));
        }
        self.pages.extend(pending);
        Ok(())
    }

    fn read(&self, mut offset: u64, mut output: &mut [u8]) {
        while !output.is_empty() {
            let (index, within, count) = fragment(offset, output.len());
            let (head, tail) = output.split_at_mut(count);
            match self.pages.get(&index) {
                Some(page) => head.copy_from_slice(&page[within..within + count]),
                None => head.fill(0),
            }
            offset += count as u64;
            output = tail;
        }
    }

    fn write_prepared(&mut self, mut offset: u64, mut input: &[u8]) {
        while !input.is_empty() {
            let (index, within, count) = fragment(offset, input.len());
            let page = self.pages.get_mut(&index).expect("prepared page");
            page[within..within + count].copy_from_slice(&input[..count]);
            offset += count as u64;
            input = &input[count..];
        }
    }
}

fn fragment(offset: u64, remaining: usize) -> (u64, usize, usize) {
    let within = (offset % PAGE) as usize;
    (offset / PAGE, within, remaining.min(PAGE as usize - within))
}

#[derive(Debug)]
enum Storage {
    Anonymous(SparsePages),
    File(File),
}

impl Storage {
    fn read(&self, offset: u64, output: &mut [u8]) -> Result<(), Error> {
        match self {
            Self::Anonymous(pages) => pages.read(offset, output),
            Self::File(file) => file.read_exact_at(output, offset)?,
        }
        Ok(())
    }

    fn write(&mut self, offset: u64, input: &[u8]) -> Result<(), Error> {
        match self {
            Self::Anonymous(pages) => {
                pages.prepare(offset, input.len(), |_, _| Ok(()))?;
                pages.write_prepared(offset, input);
            }
            // Positional writes make shared views immediately coherent. An
            // underlying I/O failure is explicit and may have written a prefix.
            Self::File(file) => file.write_all_at(input, offset)?,
        }
        Ok(())
    }
}

#[derive(Debug)]
struct SectionState {
    size: u64,
    protection: Protection,
    storage: Mutex<Storage>,
    budget: CommitmentBudget,
    _commitment: Option<Charge>,
}

/// Clones model additional handles to one section. A view retains the section,
/// which keeps its storage and charge alive until its final reference drops.
#[derive(Clone, Debug)]
pub struct Section(Arc<SectionState>);

impl Section {
    /// Default paging-file-backed (SEC_COMMIT) data section. The entire
    /// logical size is charged, although absent pages remain zero and consume
    /// no payload storage until a shared write actually materializes them.
    pub fn anonymous(
        size: u64,
        protection: Protection,
        budget: CommitmentBudget,
    ) -> Result<Self, Error> {
        if size == 0 {
            return Err(Error::InvalidSize);
        }
        let charge = budget.charge(size)?;
        Ok(Self(Arc::new(SectionState {
            size,
            protection,
            storage: Mutex::new(Storage::Anonymous(SparsePages::default())),
            budget,
            _commitment: Some(charge),
        })))
    }

    /// A caller-provided, already authorized regular file. No host paths are
    /// resolved here. Zero size uses the present file length; a larger size
    /// extends only a read/write section. File I/O is native positional I/O;
    /// visibility through ordinary file reads is a host behavior. The caller
    /// must coordinate other descriptors, especially flag changes and external
    /// truncation. Extension contents follow the host filesystem.
    pub fn file(
        file: File,
        requested: u64,
        protection: Protection,
        budget: CommitmentBudget,
    ) -> Result<Self, Error> {
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(Error::AccessDenied);
        }
        // SAFETY: F_GETFL takes an open descriptor and no extra argument. File
        // retains ownership of the descriptor throughout this call.
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error().into());
        }
        let mode = flags & libc::O_ACCMODE;
        if !matches!(mode, libc::O_RDONLY | libc::O_RDWR)
            || (protection == Protection::ReadWrite
                && (mode != libc::O_RDWR || flags & libc::O_APPEND != 0))
        {
            return Err(Error::AccessDenied);
        }
        let size = if requested == 0 {
            metadata.len()
        } else {
            requested
        };
        if size == 0 || size > i64::MAX as u64 {
            return Err(Error::InvalidSize);
        }
        if size > metadata.len() {
            if protection != Protection::ReadWrite {
                return Err(Error::AccessDenied);
            }
            file.set_len(size)?;
        }
        Ok(Self(Arc::new(SectionState {
            size,
            protection,
            storage: Mutex::new(Storage::File(file)),
            budget,
            _commitment: None,
        })))
    }

    pub fn size(&self) -> u64 {
        self.0.size
    }

    /// Owned anonymous payload pages, excluding file-system cache and private
    /// copies. This is not a process RSS measurement.
    pub fn anonymous_pages(&self) -> usize {
        match &*self.0.storage.lock().expect("section storage") {
            Storage::Anonymous(pages) => pages.pages.len(),
            Storage::File(_) => 0,
        }
    }

    /// `offset` is the combined 64-bit file offset. The view may extend from
    /// there to the end (`requested == 0`). Access is data-only. The whole
    /// possible private copy is charged before a FILE_MAP_COPY view succeeds.
    pub fn view(&self, offset: u64, requested: u64, access: Access) -> Result<View, Error> {
        if !offset.is_multiple_of(GRANULARITY) {
            return Err(Error::InvalidOffset);
        }
        if offset >= self.0.size {
            return Err(Error::OutOfRange);
        }
        let remaining = self.0.size - offset;
        let length = if requested == 0 { remaining } else { requested };
        if length > remaining {
            return Err(Error::OutOfRange);
        }
        // CreateFileMapping documents PAGE_WRITECOPY as equivalent to
        // PAGE_READONLY for compatible read and copy views.
        if access == Access::SharedWrite && self.0.protection != Protection::ReadWrite {
            return Err(Error::AccessDenied);
        }
        let commitment = if access == Access::Copy {
            Some(self.0.budget.charge(length)?)
        } else {
            None
        };
        Ok(View {
            section: self.clone(),
            offset,
            length,
            access,
            private: SparsePages::default(),
            _commitment: commitment,
        })
    }
}

#[derive(Debug)]
pub struct View {
    section: Section,
    offset: u64,
    length: u64,
    access: Access,
    private: SparsePages,
    _commitment: Option<Charge>,
}

impl View {
    pub fn length(&self) -> u64 {
        self.length
    }

    pub fn private_pages(&self) -> usize {
        self.private.pages.len()
    }

    fn absolute(&self, offset: u64, length: u64) -> Result<u64, Error> {
        if offset > self.length || length > self.length - offset {
            return Err(Error::OutOfRange);
        }
        Ok(self.offset + offset)
    }

    /// A range/protection error is rejected before any data transfer. A host
    /// I/O error may leave a prefix of the output overwritten.
    pub fn read(&self, offset: u64, output: &mut [u8]) -> Result<(), Error> {
        let mut absolute = self.absolute(offset, output.len() as u64)?;
        let storage = self.section.0.storage.lock().expect("section storage");
        if self.access != Access::Copy {
            return storage.read(absolute, output);
        }
        let mut remaining = output;
        while !remaining.is_empty() {
            let (index, within, count) = fragment(absolute, remaining.len());
            let (head, tail) = remaining.split_at_mut(count);
            match self.private.pages.get(&index) {
                Some(page) => head.copy_from_slice(&page[within..within + count]),
                None => storage.read(absolute, head)?,
            }
            absolute += count as u64;
            remaining = tail;
        }
        Ok(())
    }

    pub fn write(&mut self, offset: u64, input: &[u8]) -> Result<(), Error> {
        let absolute = self.absolute(offset, input.len() as u64)?;
        if self.access == Access::Read {
            return Err(Error::AccessDenied);
        }
        let mut storage = self.section.0.storage.lock().expect("section storage");
        if self.access == Access::SharedWrite {
            return storage.write(absolute, input);
        }
        let section_size = self.section.0.size;
        self.private.prepare(absolute, input.len(), |page, bytes| {
            let count = (section_size - page).min(PAGE) as usize;
            storage.read(page, &mut bytes[..count])
        })?;
        self.private.write_prepared(absolute, input);
        Ok(())
    }

    /// Flush a checked subrange of a view; zero means the remainder. For a
    /// shared file view this model syncs the file's data (not just the range).
    /// Private and anonymous content never writes to a host file.
    pub fn flush(&self, offset: u64, length: u64) -> Result<(), Error> {
        if offset >= self.length {
            return Err(Error::OutOfRange);
        }
        self.absolute(offset, length)?;
        if self.access != Access::Copy
            && self.section.0.protection == Protection::ReadWrite
            && let Storage::File(file) = &*self.section.0.storage.lock().expect("section storage")
        {
            file.sync_data()?;
        }
        Ok(())
    }
}
