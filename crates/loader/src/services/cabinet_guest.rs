// SPDX-License-Identifier: GPL-3.0-or-later
//! `cabinet.dll` File Decompression Interface (FDI) and File Compression
//! Interface (FCI) services that call back into the guest.
//!
//! Both interfaces are callback driven: the caller hands over allocation and
//! file-I/O routines (and, for FDI, a notification routine) and the library
//! does all of its reading, writing and reporting through them. Each service
//! here is a [`CallbackTask`] state machine that calls those guest routines
//! one at a time and carries on with the result.
//!
//! Layouts and constants follow the public `fdi.h` and `fci.h` declarations as
//! the author understands them for 64-bit Windows (natural alignment, no
//! packing). They were not compiled against the Windows SDK, and no Windows or
//! Xbox implementation was available to compare with, so the guest witness
//! (`fixtures/pe/cabinet-fci-fdi`) checks the same offsets from the C side but
//! shares this author's reading of the headers.
//!
//! Xenora-specific behaviour, all documented in `docs/runtime/cabinet-fci-fdi.md`:
//!
//! * `FDICreate` with all seven routines null selects the older bounded reader
//!   of the synthetic drive (see `cabinet.rs`); real FDI requires them.
//! * `FCIAddFile` with a null `pfnfcigoi` reads the source from the synthetic
//!   drive.
//! * Only single-cabinet archives with uncompressed or MSZIP folders are
//!   written, and cabinets are never split across disks.

use crate::cpu::ExitReason;
use crate::imports::{CallbackStart, CallbackStep, CallbackTask};
use crate::memory::GuestMemory;
use crate::runtime::ServiceContext;
use crate::services::ServicesState;
use crate::services::cabinet::{
    self, ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED, read_vfs_file,
};
use std::sync::Arc;
use xenora_compress::CompressError;
use xenora_compress::cab::{self, CabBuilder, CfData, Compression, FileMeta};

type Step = Result<CallbackStep, ExitReason>;

const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_NOT_ENOUGH_MEMORY: u32 = 8;
const ERROR_WRITE_FAULT: u32 = 29;
const ERROR_READ_FAULT: u32 = 30;
const ERROR_OPERATION_ABORTED: u32 = 995;
const ERROR_FILE_CORRUPT: u32 = 1392;

// FDIERROR values of the `ERF.erfOper` field.
const FDIERROR_CABINET_NOT_FOUND: i32 = 1;
const FDIERROR_NOT_A_CABINET: i32 = 2;
const FDIERROR_CORRUPT_CABINET: i32 = 4;
const FDIERROR_ALLOC_FAIL: i32 = 5;
const FDIERROR_BAD_COMPR_TYPE: i32 = 6;
const FDIERROR_TARGET_FILE: i32 = 8;
const FDIERROR_USER_ABORT: i32 = 11;

// FCIERR values of the `ERF.erfOper` field.
const FCIERR_OPEN_SRC: i32 = 1;
const FCIERR_READ_SRC: i32 = 2;
const FCIERR_ALLOC_FAIL: i32 = 3;
const FCIERR_TEMP_FILE: i32 = 4;
const FCIERR_BAD_COMPR_TYPE: i32 = 5;
const FCIERR_CAB_FILE: i32 = 6;
const FCIERR_USER_ABORT: i32 = 7;
const FCIERR_MCI_FAIL: i32 = 8;
const FCIERR_CAB_FORMAT_LIMIT: i32 = 9;

// FDI notification codes.
const FDINT_CABINET_INFO: u64 = 0;
const FDINT_COPY_FILE: u64 = 2;
const FDINT_CLOSE_FILE_INFO: u64 = 3;

// C runtime open flags the callbacks receive.
const O_RDONLY_BINARY: u64 = 0x8000;
const O_CREATE_RDWR_BINARY: u64 = 0x8302;
const MODE_READ_WRITE: u64 = 0x180;

const SEEK_SET: u64 = 0;
const SEEK_END: u64 = 2;

// The block a context allocates through the guest's own allocator. Its
// address is the FDI or FCI handle.
const CTX_SIZE: u64 = 0x9000;
const OFF_ERR: u64 = 0x10;
const OFF_DATE: u64 = 0x14;
const OFF_TIME: u64 = 0x16;
const OFF_ATTR: u64 = 0x18;
const OFF_NAME_A: u64 = 0x40;
const OFF_NAME_B: u64 = 0x440;
const OFF_NAME_C: u64 = 0x840;
const OFF_NOTIFY: u64 = 0xb80;
const OFF_CCAB: u64 = 0xc00;
const OFF_IO: u64 = 0x1000;
const IO_SIZE: usize = 0x8000;
const NAME_CAP: usize = 0x400;

/// `sizeof(CCAB)` on 64-bit Windows.
const CCAB_SIZE: usize = 804;
const CCAB_CB: usize = 0;
const CCAB_FOLDER_THRESH: usize = 4;
const CCAB_RESERVE: usize = 8;
const CCAB_I_CAB: usize = 20;
const CCAB_SET_ID: usize = 32;
const CCAB_CAB: usize = 290;
const CCAB_PATH: usize = 546;
const CCAB_STRING: usize = 256;

/// `sizeof(FDICABINETINFO)` on 64-bit Windows.
const CABINET_INFO_SIZE: usize = 24;

const DEFAULT_DATE: u16 = 0x0021; // 1980-01-01
const ATTR_EXEC: u16 = 0x40;

fn fault() -> ExitReason {
    ExitReason::MemoryFault(crate::memory::MemoryError::Overflow)
}

fn mem<T>(result: Result<T, crate::memory::MemoryError>) -> Result<T, ExitReason> {
    result.map_err(ExitReason::MemoryFault)
}

fn get_cstr(memory: &GuestMemory, address: u64, cap: usize) -> Result<Option<String>, ExitReason> {
    if address == 0 {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    for index in 0..cap as u64 {
        let mut byte = [0u8];
        mem(memory.read_bytes(address.checked_add(index).ok_or_else(fault)?, &mut byte))?;
        if byte[0] == 0 {
            return Ok(Some(String::from_utf8_lossy(&bytes).into_owned()));
        }
        bytes.push(byte[0]);
    }
    Ok(None)
}

fn put_cstr(memory: &mut GuestMemory, address: u64, text: &str) -> Result<bool, ExitReason> {
    if text.len() >= NAME_CAP {
        return Ok(false);
    }
    let mut bytes = text.as_bytes().to_vec();
    bytes.push(0);
    mem(memory.write_bytes(address, &bytes))?;
    Ok(true)
}

fn set_erf(memory: &mut GuestMemory, erf: u64, oper: i32, kind: i32) {
    if erf != 0 {
        let mut record = [0u8; 12];
        record[0..4].copy_from_slice(&oper.to_le_bytes());
        record[4..8].copy_from_slice(&kind.to_le_bytes());
        record[8..12].copy_from_slice(&1u32.to_le_bytes());
        // A bad ERF pointer is the guest's own error; the call still fails.
        let _ = memory.write_bytes(erf, &record);
    }
}

fn clear_erf(memory: &mut GuestMemory, erf: u64) {
    if erf != 0 {
        let _ = memory.write_bytes(erf, &[0u8; 12]);
    }
}

fn int(value: u64) -> i32 {
    value as u32 as i32
}

/// Prepare a guest call: the first four arguments travel in registers, the
/// rest are queued as stack arguments.
fn make_call(stack: &mut Vec<u64>, entry: u64, args: &[u64]) -> CallbackStep {
    let mut registers = [0u64; 4];
    for (slot, value) in registers.iter_mut().zip(args) {
        *slot = *value;
    }
    *stack = args.iter().skip(4).copied().collect();
    CallbackStep::Call {
        entry,
        args: registers,
    }
}

fn begin(task: impl CallbackTask + 'static, first: Step) -> Result<CallbackStart, ExitReason> {
    match first? {
        CallbackStep::Return(value) => Ok(CallbackStart::Return(value)),
        CallbackStep::Call { entry, args } => Ok(CallbackStart::Call {
            task: Box::new(task),
            entry,
            args,
        }),
    }
}

// ---------------------------------------------------------------------------
// Shared state
// ---------------------------------------------------------------------------

/// The routines an FDI caller supplied to `FDICreate`.
#[derive(Clone, Copy)]
pub(crate) struct FdiApi {
    free: u64,
    open: u64,
    read: u64,
    write: u64,
    close: u64,
    seek: u64,
    erf: u64,
}

/// The routines an FCI caller supplied to `FCICreate`.
#[derive(Clone, Copy)]
pub(crate) struct FciApi {
    file_placed: u64,
    free: u64,
    open: u64,
    read: u64,
    write: u64,
    close: u64,
    seek: u64,
    delete: u64,
    temp_file: u64,
    erf: u64,
    pv: u64,
}

#[derive(Clone)]
struct FciFile {
    name: String,
    size: u32,
    meta: FileMeta,
}

#[derive(Clone)]
struct OpenFolder {
    compression: Compression,
    data: Vec<u8>,
    files: Vec<FciFile>,
}

/// A folder already compressed and parked in a temporary file the guest owns.
#[derive(Clone)]
struct Staged {
    temp: String,
    compression: Compression,
    files: Vec<FciFile>,
}

pub(crate) struct FciContext {
    api: FciApi,
    ccab: Vec<u8>,
    folder: Option<OpenFolder>,
    staged: Vec<Staged>,
}

impl FciContext {
    fn u32_at(&self, offset: usize) -> u32 {
        u32::from_le_bytes(self.ccab[offset..offset + 4].try_into().unwrap())
    }

    fn string_at(&self, offset: usize) -> String {
        let field = &self.ccab[offset..offset + CCAB_STRING];
        let end = field.iter().position(|&b| b == 0).unwrap_or(CCAB_STRING);
        String::from_utf8_lossy(&field[..end]).into_owned()
    }

    fn cab_path(&self) -> String {
        format!("{}{}", self.string_at(CCAB_PATH), self.string_at(CCAB_CAB))
    }

    fn set_id(&self) -> u16 {
        u16::from_le_bytes(self.ccab[CCAB_SET_ID..CCAB_SET_ID + 2].try_into().unwrap())
    }
}

#[derive(Default)]
pub(crate) struct GuestCabinets {
    fdi: std::collections::BTreeMap<u64, FdiApi>,
    fci: std::collections::BTreeMap<u64, FciContext>,
}

fn guests(state: &ServicesState) -> std::sync::MutexGuard<'_, cabinet::CabinetState> {
    state.cabinet.lock().expect("cabinet state")
}

// ---------------------------------------------------------------------------
// FDI
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub(crate) fn fdi_create(
    state: &Arc<ServicesState>,
    memory: &mut GuestMemory,
    teb: u64,
    _scratch: u64,
    alloc: u64,
    free: u64,
    open: u64,
    read: u64,
    write: u64,
    close: u64,
    seek: u64,
    cpu_type: i32,
    erf: u64,
) -> Result<CallbackStart, ExitReason> {
    let routines = [alloc, free, open, read, write, close, seek];
    if routines.iter().all(|&r| r == 0) {
        // The older bounded reader of the synthetic drive.
        let mut context = ServiceContext { state, teb, memory };
        let handle = cabinet::fdi_create(&mut context, 0, 0, 0, 0, 0, 0, 0, cpu_type, erf)?;
        return Ok(CallbackStart::Return(handle));
    }
    if routines.contains(&0) || !(-1..=1).contains(&cpu_type) {
        state.set_last_error(teb, ERROR_INVALID_PARAMETER);
        return Ok(CallbackStart::Return(0));
    }
    clear_erf(memory, erf);
    let api = FdiApi {
        free,
        open,
        read,
        write,
        close,
        seek,
        erf,
    };
    let mut stack = Vec::new();
    let first = make_call(&mut stack, alloc, &[CTX_SIZE]);
    begin(
        FdiCreateTask {
            state: state.clone(),
            teb,
            api,
            stack,
        },
        Ok(first),
    )
}

struct FdiCreateTask {
    state: Arc<ServicesState>,
    teb: u64,
    api: FdiApi,
    stack: Vec<u64>,
}

impl CallbackTask for FdiCreateTask {
    fn stack_arguments(&self) -> &[u64] {
        &self.stack
    }

    fn resume(&mut self, result: u64, _teb: u64, memory: &mut GuestMemory) -> Step {
        if result == 0 {
            set_erf(memory, self.api.erf, FDIERROR_ALLOC_FAIL, 0);
            self.state.set_last_error(self.teb, ERROR_NOT_ENOUGH_MEMORY);
            return Ok(CallbackStep::Return(0));
        }
        guests(&self.state).guest.fdi.insert(result, self.api);
        Ok(CallbackStep::Return(result))
    }
}

pub(crate) fn fdi_destroy(
    state: &Arc<ServicesState>,
    memory: &mut GuestMemory,
    teb: u64,
    _scratch: u64,
    handle: u64,
) -> Result<CallbackStart, ExitReason> {
    let api = guests(state).guest.fdi.remove(&handle);
    let Some(api) = api else {
        let mut context = ServiceContext { state, teb, memory };
        let ok = cabinet::fdi_destroy(&mut context, handle)?;
        return Ok(CallbackStart::Return(u64::from(ok)));
    };
    let mut stack = Vec::new();
    let first = make_call(&mut stack, api.free, &[handle]);
    begin(ReturnTask { value: 1, stack }, Ok(first))
}

/// Calls one guest routine and then returns a fixed value.
struct ReturnTask {
    value: u64,
    stack: Vec<u64>,
}

impl CallbackTask for ReturnTask {
    fn stack_arguments(&self) -> &[u64] {
        &self.stack
    }

    fn resume(&mut self, _result: u64, _teb: u64, _memory: &mut GuestMemory) -> Step {
        Ok(CallbackStep::Return(self.value))
    }
}

pub(crate) fn fdi_is_cabinet(
    state: &Arc<ServicesState>,
    memory: &mut GuestMemory,
    teb: u64,
    _scratch: u64,
    fdi: u64,
    file: u64,
    output: u64,
) -> Result<CallbackStart, ExitReason> {
    let api = guests(state).guest.fdi.get(&fdi).copied();
    let Some(api) = api else {
        let mut context = ServiceContext { state, teb, memory };
        let ok = cabinet::fdi_is_cabinet(&mut context, fdi, file, output)?;
        return Ok(CallbackStart::Return(u64::from(ok)));
    };
    if output == 0 {
        state.set_last_error(teb, ERROR_INVALID_PARAMETER);
        return Ok(CallbackStart::Return(0));
    }
    clear_erf(memory, api.erf);
    let mut stack = Vec::new();
    let first = make_call(&mut stack, api.seek, &[file, 0, SEEK_SET]);
    begin(
        IsCabinetTask {
            state: state.clone(),
            teb,
            api,
            ctx: fdi,
            file,
            output,
            reading: false,
            stack,
        },
        Ok(first),
    )
}

struct IsCabinetTask {
    state: Arc<ServicesState>,
    teb: u64,
    api: FdiApi,
    ctx: u64,
    file: u64,
    output: u64,
    reading: bool,
    stack: Vec<u64>,
}

impl IsCabinetTask {
    fn reject(&self, memory: &mut GuestMemory, oper: i32) -> Step {
        set_erf(memory, self.api.erf, oper, 0);
        self.state.set_last_error(self.teb, ERROR_FILE_CORRUPT);
        Ok(CallbackStep::Return(0))
    }
}

impl CallbackTask for IsCabinetTask {
    fn stack_arguments(&self) -> &[u64] {
        &self.stack
    }

    fn resume(&mut self, result: u64, _teb: u64, memory: &mut GuestMemory) -> Step {
        if !self.reading {
            if int(result) < 0 {
                return self.reject(memory, FDIERROR_NOT_A_CABINET);
            }
            self.reading = true;
            return Ok(make_call(
                &mut self.stack,
                self.api.read,
                &[self.file, self.ctx + OFF_IO, 36],
            ));
        }
        if result as u32 != 36 {
            return self.reject(memory, FDIERROR_NOT_A_CABINET);
        }
        let mut header = [0u8; 36];
        mem(memory.read_bytes(self.ctx + OFF_IO, &mut header))?;
        // Signature, and major version 1 (minor 3 is the one in use).
        if &header[..4] != b"MSCF" || header[25] != 1 {
            return self.reject(memory, FDIERROR_NOT_A_CABINET);
        }
        let flags = u16::from_le_bytes([header[30], header[31]]);
        let mut record = [0u8; CABINET_INFO_SIZE];
        record[0..4].copy_from_slice(&header[8..12]); // cbCabinet
        record[4..6].copy_from_slice(&header[26..28]); // cFolders
        record[6..8].copy_from_slice(&header[28..30]); // cFiles
        record[8..10].copy_from_slice(&header[32..34]); // setID
        record[10..12].copy_from_slice(&header[34..36]); // iCabinet
        record[12..16].copy_from_slice(&u32::from(flags & 0x4 != 0).to_le_bytes());
        record[16..20].copy_from_slice(&u32::from(flags & 0x1 != 0).to_le_bytes());
        record[20..24].copy_from_slice(&u32::from(flags & 0x2 != 0).to_le_bytes());
        mem(memory.write_bytes(self.output, &record))?;
        Ok(CallbackStep::Return(1))
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn fdi_copy(
    state: &Arc<ServicesState>,
    memory: &mut GuestMemory,
    teb: u64,
    _scratch: u64,
    fdi: u64,
    cabinet_name: u64,
    cabinet_path: u64,
    flags: i32,
    notify: u64,
    decrypt: u64,
    user: u64,
) -> Result<CallbackStart, ExitReason> {
    let api = guests(state).guest.fdi.get(&fdi).copied();
    let Some(api) = api else {
        let mut context = ServiceContext { state, teb, memory };
        let ok = cabinet::fdi_copy(
            &mut context,
            fdi,
            cabinet_name,
            cabinet_path,
            flags,
            notify,
            decrypt,
            user,
        )?;
        return Ok(CallbackStart::Return(u64::from(ok)));
    };
    clear_erf(memory, api.erf);
    let name = get_cstr(memory, cabinet_name, 520)?;
    let path = get_cstr(memory, cabinet_path, 520)?;
    let (Some(name), true) = (name, notify != 0) else {
        state.set_last_error(teb, ERROR_INVALID_PARAMETER);
        return Ok(CallbackStart::Return(0));
    };
    let directory = path.unwrap_or_default();
    // FDI joins the two strings as given: a directory that does not end in a
    // separator is the caller's mistake.
    let full = format!("{directory}{name}");
    let mut task = FdiCopyTask {
        state: state.clone(),
        teb,
        api,
        ctx: fdi,
        notify,
        user,
        directory,
        phase: FdiPhase::Open,
        stack: Vec::new(),
        bytes: Vec::new(),
        size: 0,
        hf: 0,
        cabinet: None,
        index: 0,
        file: None,
    };
    if !put_cstr(memory, fdi + OFF_NAME_A, &full)? {
        state.set_last_error(teb, ERROR_INVALID_PARAMETER);
        return Ok(CallbackStart::Return(0));
    }
    let first = make_call(
        &mut task.stack,
        api.open,
        &[fdi + OFF_NAME_A, O_RDONLY_BINARY, 0],
    );
    begin(task, Ok(first))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FdiPhase {
    Open,
    SeekEnd,
    SeekStart,
    Read,
    Close,
    InfoNotify,
    CopyNotify,
    Write,
    CloseNotify,
}

struct OpenTarget {
    handle: u64,
    data: Vec<u8>,
    offset: usize,
    chunk: usize,
}

struct FdiCopyTask {
    state: Arc<ServicesState>,
    teb: u64,
    api: FdiApi,
    ctx: u64,
    notify: u64,
    user: u64,
    directory: String,
    phase: FdiPhase,
    stack: Vec<u64>,
    bytes: Vec<u8>,
    size: usize,
    hf: u64,
    cabinet: Option<cab::Cabinet>,
    index: usize,
    file: Option<OpenTarget>,
}

/// The `FDINOTIFICATION` record handed to the notification routine.
#[derive(Default)]
struct Notification {
    cb: i32,
    psz1: u64,
    psz2: u64,
    psz3: u64,
    pv: u64,
    hf: u64,
    date: u16,
    time: u16,
    attribs: u16,
    set_id: u16,
    cabinet: u16,
    folder: u16,
}

impl Notification {
    fn write(&self, memory: &mut GuestMemory, at: u64) -> Result<(), ExitReason> {
        let mut record = [0u8; 64];
        record[0..4].copy_from_slice(&self.cb.to_le_bytes());
        record[8..16].copy_from_slice(&self.psz1.to_le_bytes());
        record[16..24].copy_from_slice(&self.psz2.to_le_bytes());
        record[24..32].copy_from_slice(&self.psz3.to_le_bytes());
        record[32..40].copy_from_slice(&self.pv.to_le_bytes());
        record[40..48].copy_from_slice(&self.hf.to_le_bytes());
        record[48..50].copy_from_slice(&self.date.to_le_bytes());
        record[50..52].copy_from_slice(&self.time.to_le_bytes());
        record[52..54].copy_from_slice(&self.attribs.to_le_bytes());
        record[54..56].copy_from_slice(&self.set_id.to_le_bytes());
        record[56..58].copy_from_slice(&self.cabinet.to_le_bytes());
        record[58..60].copy_from_slice(&self.folder.to_le_bytes());
        mem(memory.write_bytes(at, &record))
    }
}

impl FdiCopyTask {
    fn fail(&self, memory: &mut GuestMemory, oper: i32, error: u32) -> Step {
        set_erf(memory, self.api.erf, oper, 0);
        self.state.set_last_error(self.teb, error);
        Ok(CallbackStep::Return(0))
    }

    fn notify_call(&mut self, memory: &mut GuestMemory, code: u64, n: &Notification) -> Step {
        n.write(memory, self.ctx + OFF_NOTIFY)?;
        Ok(make_call(
            &mut self.stack,
            self.notify,
            &[code, self.ctx + OFF_NOTIFY],
        ))
    }

    fn next_file(&mut self, memory: &mut GuestMemory) -> Step {
        let Some(cabinet) = &self.cabinet else {
            return self.fail(memory, FDIERROR_CORRUPT_CABINET, ERROR_FILE_CORRUPT);
        };
        let Some(file) = cabinet.files.get(self.index).cloned() else {
            return Ok(CallbackStep::Return(1));
        };
        let (set_id, cabinet_index) = (cabinet.set_id, cabinet.cabinet_index);
        if !put_cstr(memory, self.ctx + OFF_NAME_A, &file.name)? {
            return self.fail(memory, FDIERROR_CORRUPT_CABINET, ERROR_FILE_CORRUPT);
        }
        self.phase = FdiPhase::CopyNotify;
        let notification = Notification {
            cb: file.size as i32,
            psz1: self.ctx + OFF_NAME_A,
            pv: self.user,
            date: file.date,
            time: file.time,
            attribs: file.attributes,
            set_id,
            cabinet: cabinet_index,
            folder: file.folder_index,
            ..Notification::default()
        };
        self.notify_call(memory, FDINT_COPY_FILE, &notification)
    }

    fn close_notification(&self, handle: u64) -> Notification {
        let (file, cabinet) = (
            &self.cabinet.as_ref().expect("parsed cabinet").files[self.index],
            self.cabinet.as_ref().expect("parsed cabinet"),
        );
        Notification {
            psz1: self.ctx + OFF_NAME_A,
            pv: self.user,
            hf: handle,
            date: file.date,
            time: file.time,
            attribs: file.attributes,
            set_id: cabinet.set_id,
            cabinet: cabinet.cabinet_index,
            folder: file.folder_index,
            ..Notification::default()
        }
    }

    fn write_next(&mut self, memory: &mut GuestMemory) -> Step {
        let target = self.file.as_mut().expect("an open target");
        if target.offset >= target.data.len() {
            let handle = target.handle;
            self.phase = FdiPhase::CloseNotify;
            let notification = self.close_notification(handle);
            return self.notify_call(memory, FDINT_CLOSE_FILE_INFO, &notification);
        }
        let chunk = (target.data.len() - target.offset).min(IO_SIZE);
        target.chunk = chunk;
        let bytes = &target.data[target.offset..target.offset + chunk];
        mem(memory.write_bytes(self.ctx + OFF_IO, bytes))?;
        let handle = target.handle;
        self.phase = FdiPhase::Write;
        Ok(make_call(
            &mut self.stack,
            self.api.write,
            &[handle, self.ctx + OFF_IO, chunk as u64],
        ))
    }
}

impl CallbackTask for FdiCopyTask {
    fn stack_arguments(&self) -> &[u64] {
        &self.stack
    }

    fn resume(&mut self, result: u64, _teb: u64, memory: &mut GuestMemory) -> Step {
        match self.phase {
            FdiPhase::Open => {
                if result as i64 == -1 {
                    return self.fail(memory, FDIERROR_CABINET_NOT_FOUND, ERROR_FILE_NOT_FOUND);
                }
                self.hf = result;
                self.phase = FdiPhase::SeekEnd;
                Ok(make_call(
                    &mut self.stack,
                    self.api.seek,
                    &[self.hf, 0, SEEK_END],
                ))
            }
            FdiPhase::SeekEnd => {
                let size = int(result);
                if size <= 0 || size as usize > xenora_compress::MAX_INPUT {
                    return self.fail(memory, FDIERROR_NOT_A_CABINET, ERROR_FILE_CORRUPT);
                }
                self.size = size as usize;
                self.phase = FdiPhase::SeekStart;
                Ok(make_call(
                    &mut self.stack,
                    self.api.seek,
                    &[self.hf, 0, SEEK_SET],
                ))
            }
            FdiPhase::SeekStart => {
                if int(result) != 0 {
                    return self.fail(memory, FDIERROR_CORRUPT_CABINET, ERROR_READ_FAULT);
                }
                self.phase = FdiPhase::Read;
                let want = self.size.min(IO_SIZE) as u64;
                Ok(make_call(
                    &mut self.stack,
                    self.api.read,
                    &[self.hf, self.ctx + OFF_IO, want],
                ))
            }
            FdiPhase::Read => {
                let count = result as u32;
                let want = (self.size - self.bytes.len()).min(IO_SIZE);
                if count == u32::MAX || count == 0 || count as usize > want {
                    return self.fail(memory, FDIERROR_CORRUPT_CABINET, ERROR_READ_FAULT);
                }
                let mut chunk = vec![0u8; count as usize];
                mem(memory.read_bytes(self.ctx + OFF_IO, &mut chunk))?;
                self.bytes.extend_from_slice(&chunk);
                if self.bytes.len() < self.size {
                    let want = (self.size - self.bytes.len()).min(IO_SIZE) as u64;
                    return Ok(make_call(
                        &mut self.stack,
                        self.api.read,
                        &[self.hf, self.ctx + OFF_IO, want],
                    ));
                }
                self.phase = FdiPhase::Close;
                Ok(make_call(&mut self.stack, self.api.close, &[self.hf]))
            }
            FdiPhase::Close => {
                // The result of closing the cabinet does not change the copy.
                let cabinet = match cab::parse(&self.bytes) {
                    Ok(cabinet) => cabinet,
                    Err(CompressError::Unsupported) => {
                        return self.fail(memory, FDIERROR_BAD_COMPR_TYPE, ERROR_NOT_SUPPORTED);
                    }
                    Err(CompressError::Corrupt | CompressError::CrcMismatch)
                        if self.bytes.get(..4) != Some(b"MSCF") =>
                    {
                        return self.fail(memory, FDIERROR_NOT_A_CABINET, ERROR_FILE_CORRUPT);
                    }
                    Err(_) => {
                        return self.fail(memory, FDIERROR_CORRUPT_CABINET, ERROR_FILE_CORRUPT);
                    }
                };
                let notification = Notification {
                    psz1: self.ctx + OFF_NAME_A,
                    psz2: self.ctx + OFF_NAME_B,
                    psz3: self.ctx + OFF_NAME_C,
                    pv: self.user,
                    set_id: cabinet.set_id,
                    cabinet: cabinet.cabinet_index,
                    cb: cabinet.cabinet_size as i32,
                    ..Notification::default()
                };
                // No next cabinet: both names are empty. The third string is
                // the directory the cabinet was found in.
                mem(memory.write_bytes(self.ctx + OFF_NAME_A, &[0]))?;
                mem(memory.write_bytes(self.ctx + OFF_NAME_B, &[0]))?;
                if !put_cstr(memory, self.ctx + OFF_NAME_C, &self.directory)? {
                    return self.fail(memory, FDIERROR_CORRUPT_CABINET, ERROR_INVALID_PARAMETER);
                }
                self.cabinet = Some(cabinet);
                self.phase = FdiPhase::InfoNotify;
                self.notify_call(memory, FDINT_CABINET_INFO, &notification)
            }
            FdiPhase::InfoNotify => {
                if result as i64 == -1 {
                    return self.fail(memory, FDIERROR_USER_ABORT, ERROR_OPERATION_ABORTED);
                }
                self.next_file(memory)
            }
            FdiPhase::CopyNotify => {
                match result as i64 {
                    -1 => self.fail(memory, FDIERROR_USER_ABORT, ERROR_OPERATION_ABORTED),
                    0 => {
                        // The caller does not want this file.
                        self.index += 1;
                        self.next_file(memory)
                    }
                    handle => {
                        let name = self.cabinet.as_ref().expect("parsed cabinet").files[self.index]
                            .name
                            .clone();
                        let data = match self.cabinet.as_ref().expect("parsed").extract(&name) {
                            Ok(data) => data,
                            Err(CompressError::Unsupported) => {
                                return self.fail(
                                    memory,
                                    FDIERROR_BAD_COMPR_TYPE,
                                    ERROR_NOT_SUPPORTED,
                                );
                            }
                            Err(_) => {
                                return self.fail(
                                    memory,
                                    FDIERROR_CORRUPT_CABINET,
                                    ERROR_FILE_CORRUPT,
                                );
                            }
                        };
                        self.file = Some(OpenTarget {
                            handle: handle as u64,
                            data,
                            offset: 0,
                            chunk: 0,
                        });
                        self.write_next(memory)
                    }
                }
            }
            FdiPhase::Write => {
                let target = self.file.as_mut().expect("an open target");
                if result as u32 as usize != target.chunk {
                    return self.fail(memory, FDIERROR_TARGET_FILE, ERROR_WRITE_FAULT);
                }
                target.offset += target.chunk;
                self.write_next(memory)
            }
            FdiPhase::CloseNotify => {
                if result as i64 == 0 || result as i64 == -1 {
                    return self.fail(memory, FDIERROR_USER_ABORT, ERROR_OPERATION_ABORTED);
                }
                self.file = None;
                self.index += 1;
                self.next_file(memory)
            }
        }
    }
}

// ---------------------------------------------------------------------------
// FCI
// ---------------------------------------------------------------------------

fn valid_member_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty() && bytes.len() <= 255 && !bytes.iter().any(|&b| b < 0x20 || b == 0x7f)
}

fn compression_of(type_compress: u64) -> Option<Compression> {
    match type_compress & 0xf {
        0 => Some(Compression::None),
        1 => Some(Compression::MsZip),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn fci_create(
    state: &Arc<ServicesState>,
    memory: &mut GuestMemory,
    teb: u64,
    _scratch: u64,
    erf: u64,
    file_placed: u64,
    alloc: u64,
    free: u64,
    open: u64,
    read: u64,
    write: u64,
    close: u64,
    seek: u64,
    delete: u64,
    temp_file: u64,
    ccab: u64,
    pv: u64,
) -> Result<CallbackStart, ExitReason> {
    let routines = [
        file_placed,
        alloc,
        free,
        open,
        read,
        write,
        close,
        seek,
        delete,
        temp_file,
    ];
    if routines.contains(&0) || ccab == 0 {
        state.set_last_error(teb, ERROR_INVALID_PARAMETER);
        return Ok(CallbackStart::Return(0));
    }
    clear_erf(memory, erf);
    let mut raw = vec![0u8; CCAB_SIZE];
    mem(memory.read_bytes(ccab, &mut raw))?;
    let reserved = (0..3).any(|i| {
        let at = CCAB_RESERVE + 4 * i;
        u32::from_le_bytes(raw[at..at + 4].try_into().unwrap()) != 0
    });
    // `CCAB.iCab` numbers the cabinet within a set. Only a set of one can be
    // written, so the first cabinet (0 or 1, depending on the caller's
    // convention) is accepted and any later one is refused.
    let later_cabinet = u32::from_le_bytes(raw[CCAB_I_CAB..CCAB_I_CAB + 4].try_into().unwrap()) > 1;
    if reserved || later_cabinet {
        // Reserved header, folder and data bytes, and chained cabinets, are
        // not written.
        set_erf(memory, erf, FCIERR_CAB_FORMAT_LIMIT, 0);
        state.set_last_error(teb, ERROR_NOT_SUPPORTED);
        return Ok(CallbackStart::Return(0));
    }
    let api = FciApi {
        file_placed,
        free,
        open,
        read,
        write,
        close,
        seek,
        delete,
        temp_file,
        erf,
        pv,
    };
    let mut task = FciCreateTask {
        state: state.clone(),
        teb,
        api,
        ccab: raw,
        stack: Vec::new(),
    };
    let first = make_call(&mut task.stack, alloc, &[CTX_SIZE]);
    begin(task, Ok(first))
}

struct FciCreateTask {
    state: Arc<ServicesState>,
    teb: u64,
    api: FciApi,
    ccab: Vec<u8>,
    stack: Vec<u64>,
}

impl CallbackTask for FciCreateTask {
    fn stack_arguments(&self) -> &[u64] {
        &self.stack
    }

    fn resume(&mut self, result: u64, _teb: u64, memory: &mut GuestMemory) -> Step {
        if result == 0 {
            set_erf(memory, self.api.erf, FCIERR_ALLOC_FAIL, 0);
            self.state.set_last_error(self.teb, ERROR_NOT_ENOUGH_MEMORY);
            return Ok(CallbackStep::Return(0));
        }
        guests(&self.state).guest.fci.insert(
            result,
            FciContext {
                api: self.api,
                ccab: std::mem::take(&mut self.ccab),
                folder: None,
                staged: Vec::new(),
            },
        );
        Ok(CallbackStep::Return(result))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Then {
    Return,
    AddFile,
    FlushCabinet,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    // FCIAddFile
    GoiOpen,
    SrcRead,
    SrcClose,
    // Compressing the current folder into a temporary file.
    StageStatus(usize),
    StageTempName,
    StageTempOpen,
    StageTempWrite,
    StageTempClose,
    // FCIFlushCabinet
    ReadOpen,
    ReadSeekEnd,
    ReadSeekStart,
    ReadData,
    ReadClose,
    ReadDelete,
    FolderStatus,
    OutOpen,
    OutWrite,
    OutClose,
    Placed(usize),
    CabStatus,
    NextCabinet,
    // FCIDestroy
    DestroyDelete(usize),
    DestroyFree,
}

struct FciTask {
    state: Arc<ServicesState>,
    teb: u64,
    ctx: u64,
    api: FciApi,
    phase: Phase,
    then: Then,
    stack: Vec<u64>,
    status: u64,
    next_cabinet: u64,
    get_next: bool,
    // FCIAddFile
    source: String,
    name: String,
    execute: bool,
    compression: Compression,
    get_open_info: u64,
    src_handle: u64,
    src_data: Vec<u8>,
    meta: FileMeta,
    // Staging the current folder.
    staging: Option<OpenFolder>,
    blocks: Vec<CfData>,
    blob: Vec<u8>,
    offset: usize,
    chunk: usize,
    temp_name: String,
    temp_handle: u64,
    // FlushCabinet
    parked: Vec<Staged>,
    loaded: Vec<(Staged, Vec<CfData>)>,
    read_size: usize,
    cabinet: Vec<u8>,
    placed: Vec<(String, u32)>,
}

impl FciTask {
    fn new(state: &Arc<ServicesState>, teb: u64, ctx: u64, api: FciApi) -> Self {
        Self {
            state: state.clone(),
            teb,
            ctx,
            api,
            phase: Phase::GoiOpen,
            then: Then::Return,
            stack: Vec::new(),
            status: 0,
            next_cabinet: 0,
            get_next: false,
            source: String::new(),
            name: String::new(),
            execute: false,
            compression: Compression::None,
            get_open_info: 0,
            src_handle: 0,
            src_data: Vec::new(),
            meta: FileMeta::default(),
            staging: None,
            blocks: Vec::new(),
            blob: Vec::new(),
            offset: 0,
            chunk: 0,
            temp_name: String::new(),
            temp_handle: 0,
            parked: Vec::new(),
            loaded: Vec::new(),
            read_size: 0,
            cabinet: Vec::new(),
            placed: Vec::new(),
        }
    }

    fn err_ptr(&self) -> u64 {
        self.ctx + OFF_ERR
    }

    fn io_ptr(&self) -> u64 {
        self.ctx + OFF_IO
    }

    fn call(&mut self, entry: u64, args: &[u64]) -> Step {
        Ok(make_call(&mut self.stack, entry, args))
    }

    /// Call an I/O routine whose last two arguments are `&err, pv`.
    fn io_call(&mut self, memory: &mut GuestMemory, entry: u64, head: &[u64]) -> Step {
        mem(memory.write_u32(self.err_ptr(), 0))?;
        let mut args = head.to_vec();
        args.push(self.err_ptr());
        args.push(self.api.pv);
        self.call(entry, &args)
    }

    fn fail(&mut self, memory: &mut GuestMemory, oper: i32, error: u32) -> Step {
        let kind = memory.read_u32(self.err_ptr()).unwrap_or(0) as i32;
        set_erf(memory, self.api.erf, oper, kind);
        self.state.set_last_error(self.teb, error);
        Ok(CallbackStep::Return(0))
    }

    fn abort(&mut self, memory: &mut GuestMemory) -> Step {
        self.fail(memory, FCIERR_USER_ABORT, ERROR_OPERATION_ABORTED)
    }

    // ----- FCIAddFile -----

    fn begin_add(&mut self, memory: &mut GuestMemory) -> Step {
        if self.get_open_info == 0 {
            // Xenora extension: read the source from the synthetic drive.
            let Some(data) = read_vfs_file(&self.state, &self.source) else {
                return self.fail(memory, FCIERR_OPEN_SRC, ERROR_FILE_NOT_FOUND);
            };
            self.src_data = data;
            self.meta = FileMeta {
                attributes: cab::ATTR_ARCHIVE,
                date: DEFAULT_DATE,
                time: 0,
            };
            return self.finish_add(memory);
        }
        if !put_cstr(memory, self.ctx + OFF_NAME_A, &self.source)? {
            return self.fail(memory, FCIERR_OPEN_SRC, ERROR_INVALID_PARAMETER);
        }
        mem(memory.write_bytes(self.ctx + OFF_DATE, &[0; 6]))?;
        self.phase = Phase::GoiOpen;
        self.io_call(
            memory,
            self.get_open_info,
            &[
                self.ctx + OFF_NAME_A,
                self.ctx + OFF_DATE,
                self.ctx + OFF_TIME,
                self.ctx + OFF_ATTR,
            ],
        )
    }

    fn read_source(&mut self, memory: &mut GuestMemory) -> Step {
        self.phase = Phase::SrcRead;
        self.io_call(
            memory,
            self.api.read,
            &[self.src_handle, self.io_ptr(), IO_SIZE as u64],
        )
    }

    fn finish_add(&mut self, memory: &mut GuestMemory) -> Step {
        let size = self.src_data.len();
        let mut guard = guests(&self.state);
        let Some(context) = guard.guest.fci.get_mut(&self.ctx) else {
            drop(guard);
            self.state.set_last_error(self.teb, ERROR_INVALID_HANDLE);
            return Ok(CallbackStep::Return(0));
        };
        let folder = context.folder.get_or_insert_with(|| OpenFolder {
            compression: self.compression,
            data: Vec::new(),
            files: Vec::new(),
        });
        if size > u32::MAX as usize
            || folder.data.len() + size > xenora_compress::MAX_INPUT
            || folder.files.len() >= 1024
        {
            drop(guard);
            return self.fail(memory, FCIERR_CAB_FORMAT_LIMIT, ERROR_NOT_SUPPORTED);
        }
        let mut meta = self.meta;
        if self.execute {
            meta.attributes |= ATTR_EXEC;
        }
        folder.data.extend_from_slice(&self.src_data);
        folder.files.push(FciFile {
            name: self.name.clone(),
            size: size as u32,
            meta,
        });
        drop(guard);
        self.src_data = Vec::new();
        Ok(CallbackStep::Return(1))
    }

    // ----- staging the current folder -----

    fn begin_stage(&mut self, memory: &mut GuestMemory, folder: OpenFolder) -> Step {
        let blocks = match cab::compress_blocks(folder.compression, &folder.data) {
            Ok(blocks) => blocks,
            Err(_) => return self.fail(memory, FCIERR_MCI_FAIL, ERROR_NOT_SUPPORTED),
        };
        self.blob = Vec::new();
        for block in &blocks {
            self.blob
                .extend_from_slice(&(block.payload.len() as u16).to_le_bytes());
            self.blob
                .extend_from_slice(&block.uncompressed.to_le_bytes());
            self.blob.extend_from_slice(&block.payload);
        }
        self.blocks = blocks;
        self.staging = Some(folder);
        self.stage_status(memory, 0)
    }

    /// Report block `index` (and the ones after it) as compressed, then move
    /// on to the temporary file.
    fn stage_status(&mut self, memory: &mut GuestMemory, index: usize) -> Step {
        if self.status != 0
            && let Some(block) = self.blocks.get(index)
        {
            self.phase = Phase::StageStatus(index);
            let args = [
                0,
                block.payload.len() as u64,
                u64::from(block.uncompressed),
                self.api.pv,
            ];
            return self.call(self.status, &args);
        }
        self.phase = Phase::StageTempName;
        mem(memory.write_bytes(self.ctx + OFF_NAME_B, &[0]))?;
        self.call(
            self.api.temp_file,
            &[self.ctx + OFF_NAME_B, 256, self.api.pv],
        )
    }

    fn stage_write(&mut self, memory: &mut GuestMemory) -> Step {
        if self.offset >= self.blob.len() {
            self.phase = Phase::StageTempClose;
            return self.io_call(memory, self.api.close, &[self.temp_handle]);
        }
        self.chunk = (self.blob.len() - self.offset).min(IO_SIZE);
        mem(memory.write_bytes(
            self.io_ptr(),
            &self.blob[self.offset..self.offset + self.chunk],
        ))?;
        self.phase = Phase::StageTempWrite;
        self.io_call(
            memory,
            self.api.write,
            &[self.temp_handle, self.io_ptr(), self.chunk as u64],
        )
    }

    fn after_stage(&mut self, memory: &mut GuestMemory) -> Step {
        let folder = self.staging.take().expect("a staged folder");
        {
            let mut guard = guests(&self.state);
            if let Some(context) = guard.guest.fci.get_mut(&self.ctx) {
                context.staged.push(Staged {
                    temp: std::mem::take(&mut self.temp_name),
                    compression: folder.compression,
                    files: folder.files,
                });
            }
        }
        self.blocks = Vec::new();
        self.blob = Vec::new();
        match self.then {
            Then::Return => Ok(CallbackStep::Return(1)),
            Then::AddFile => self.begin_add(memory),
            Then::FlushCabinet => self.begin_cabinet(memory),
        }
    }

    // ----- FCIFlushCabinet -----

    fn begin_cabinet(&mut self, memory: &mut GuestMemory) -> Step {
        let staged = {
            let guard = guests(&self.state);
            let Some(context) = guard.guest.fci.get(&self.ctx) else {
                drop(guard);
                self.state.set_last_error(self.teb, ERROR_INVALID_HANDLE);
                return Ok(CallbackStep::Return(0));
            };
            context.staged.clone()
        };
        if staged.is_empty() {
            return Ok(CallbackStep::Return(1));
        }
        self.parked = staged;
        self.loaded = Vec::new();
        self.load_folder(memory)
    }

    fn load_folder(&mut self, memory: &mut GuestMemory) -> Step {
        let Some(next) = self.parked.get(self.loaded.len()) else {
            return self.write_cabinet(memory);
        };
        let temp = next.temp.clone();
        if !put_cstr(memory, self.ctx + OFF_NAME_B, &temp)? {
            return self.fail(memory, FCIERR_TEMP_FILE, ERROR_INVALID_PARAMETER);
        }
        self.blob = Vec::new();
        self.phase = Phase::ReadOpen;
        self.io_call(
            memory,
            self.api.open,
            &[self.ctx + OFF_NAME_B, O_RDONLY_BINARY, 0],
        )
    }

    fn read_more(&mut self, memory: &mut GuestMemory) -> Step {
        let want = (self.read_size - self.blob.len()).min(IO_SIZE);
        self.phase = Phase::ReadData;
        self.io_call(
            memory,
            self.api.read,
            &[self.temp_handle, self.io_ptr(), want as u64],
        )
    }

    fn write_cabinet(&mut self, memory: &mut GuestMemory) -> Step {
        let (set_id, limit, path) = {
            let guard = guests(&self.state);
            let context = guard.guest.fci.get(&self.ctx).expect("an FCI context");
            (
                context.set_id(),
                context.u32_at(CCAB_CB),
                context.cab_path(),
            )
        };
        // The header's cabinet number stays 0: these services never chain
        // cabinets, so each one is the whole of its set.
        let mut builder = CabBuilder::new(set_id);
        self.placed.clear();
        for (staged, blocks) in std::mem::take(&mut self.loaded) {
            let entries: Vec<(&str, u32, FileMeta)> = staged
                .files
                .iter()
                .map(|f| (f.name.as_str(), f.size, f.meta))
                .collect();
            for file in &staged.files {
                self.placed.push((file.name.clone(), file.size));
            }
            if builder
                .add_precompressed_folder(cab::type_word_of(staged.compression), blocks, &entries)
                .is_err()
            {
                return self.fail(memory, FCIERR_CAB_FORMAT_LIMIT, ERROR_NOT_SUPPORTED);
            }
        }
        let bytes = match builder.finish() {
            Ok(bytes) => bytes,
            Err(CompressError::Unsupported) => {
                return self.fail(memory, FCIERR_CAB_FORMAT_LIMIT, ERROR_NOT_SUPPORTED);
            }
            Err(_) => return self.fail(memory, FCIERR_MCI_FAIL, ERROR_FILE_CORRUPT),
        };
        // One cabinet only: a set that would not fit is refused, not split.
        if limit != 0 && bytes.len() as u64 > u64::from(limit) {
            return self.fail(memory, FCIERR_CAB_FORMAT_LIMIT, ERROR_NOT_SUPPORTED);
        }
        if !put_cstr(memory, self.ctx + OFF_NAME_A, &path)? {
            return self.fail(memory, FCIERR_CAB_FILE, ERROR_INVALID_PARAMETER);
        }
        self.cabinet = bytes;
        self.offset = 0;
        self.phase = Phase::OutOpen;
        self.io_call(
            memory,
            self.api.open,
            &[self.ctx + OFF_NAME_A, O_CREATE_RDWR_BINARY, MODE_READ_WRITE],
        )
    }

    fn write_out(&mut self, memory: &mut GuestMemory) -> Step {
        if self.offset >= self.cabinet.len() {
            self.phase = Phase::OutClose;
            return self.io_call(memory, self.api.close, &[self.temp_handle]);
        }
        self.chunk = (self.cabinet.len() - self.offset).min(IO_SIZE);
        mem(memory.write_bytes(
            self.io_ptr(),
            &self.cabinet[self.offset..self.offset + self.chunk],
        ))?;
        self.phase = Phase::OutWrite;
        self.io_call(
            memory,
            self.api.write,
            &[self.temp_handle, self.io_ptr(), self.chunk as u64],
        )
    }

    fn place_next(&mut self, memory: &mut GuestMemory, index: usize) -> Step {
        let Some((name, size)) = self.placed.get(index).cloned() else {
            self.phase = Phase::CabStatus;
            if self.status == 0 {
                return self.after_cabinet(memory);
            }
            let size = self.cabinet.len() as u64;
            return self.call(self.status, &[2, size, size, self.api.pv]);
        };
        if !put_cstr(memory, self.ctx + OFF_NAME_A, &name)? {
            return self.fail(memory, FCIERR_CAB_FILE, ERROR_INVALID_PARAMETER);
        }
        let ccab = guests(&self.state)
            .guest
            .fci
            .get(&self.ctx)
            .map(|c| c.ccab.clone())
            .unwrap_or_default();
        mem(memory.write_bytes(self.ctx + OFF_CCAB, &ccab))?;
        self.phase = Phase::Placed(index);
        self.call(
            self.api.file_placed,
            &[
                self.ctx + OFF_CCAB,
                self.ctx + OFF_NAME_A,
                u64::from(size),
                0,
                self.api.pv,
            ],
        )
    }

    fn after_cabinet(&mut self, memory: &mut GuestMemory) -> Step {
        if let Some(context) = guests(&self.state).guest.fci.get_mut(&self.ctx) {
            context.staged.clear();
        }
        if !self.get_next || self.next_cabinet == 0 {
            return Ok(CallbackStep::Return(1));
        }
        // Let the caller describe the next cabinet of the set.
        let ccab = guests(&self.state)
            .guest
            .fci
            .get(&self.ctx)
            .map(|c| c.ccab.clone())
            .unwrap_or_default();
        mem(memory.write_bytes(self.ctx + OFF_CCAB, &ccab))?;
        self.phase = Phase::NextCabinet;
        let size = self.cabinet.len() as u64;
        self.call(self.next_cabinet, &[self.ctx + OFF_CCAB, size, self.api.pv])
    }

    // ----- FCIDestroy -----

    fn destroy_next(&mut self, memory: &mut GuestMemory, index: usize) -> Step {
        let Some(staged) = self.parked.get(index) else {
            self.phase = Phase::DestroyFree;
            return self.call(self.api.free, &[self.ctx]);
        };
        let temp = staged.temp.clone();
        if put_cstr(memory, self.ctx + OFF_NAME_B, &temp)? {
            self.phase = Phase::DestroyDelete(index);
            return self.io_call(memory, self.api.delete, &[self.ctx + OFF_NAME_B]);
        }
        self.destroy_next(memory, index + 1)
    }
}

impl CallbackTask for FciTask {
    fn stack_arguments(&self) -> &[u64] {
        &self.stack
    }

    fn resume(&mut self, result: u64, _teb: u64, memory: &mut GuestMemory) -> Step {
        match self.phase {
            Phase::GoiOpen => {
                if result as i64 == -1 {
                    return self.fail(memory, FCIERR_OPEN_SRC, ERROR_FILE_NOT_FOUND);
                }
                self.src_handle = result;
                self.meta = FileMeta {
                    attributes: mem(memory.read_u16(self.ctx + OFF_ATTR))?,
                    date: mem(memory.read_u16(self.ctx + OFF_DATE))?,
                    time: mem(memory.read_u16(self.ctx + OFF_TIME))?,
                };
                self.src_data = Vec::new();
                self.read_source(memory)
            }
            Phase::SrcRead => {
                let count = result as u32;
                if count == u32::MAX || count as usize > IO_SIZE {
                    return self.fail(memory, FCIERR_READ_SRC, ERROR_READ_FAULT);
                }
                if count == 0 {
                    self.phase = Phase::SrcClose;
                    return self.io_call(memory, self.api.close, &[self.src_handle]);
                }
                let mut chunk = vec![0u8; count as usize];
                mem(memory.read_bytes(self.io_ptr(), &mut chunk))?;
                self.src_data.extend_from_slice(&chunk);
                if self.src_data.len() > xenora_compress::MAX_INPUT {
                    return self.fail(memory, FCIERR_CAB_FORMAT_LIMIT, ERROR_NOT_SUPPORTED);
                }
                self.read_source(memory)
            }
            Phase::SrcClose => self.finish_add(memory),
            Phase::StageStatus(index) => {
                if int(result) == -1 {
                    return self.abort(memory);
                }
                self.stage_status(memory, index + 1)
            }
            Phase::StageTempName => {
                if int(result) == 0 {
                    return self.fail(memory, FCIERR_TEMP_FILE, ERROR_INVALID_PARAMETER);
                }
                let Some(name) = get_cstr(memory, self.ctx + OFF_NAME_B, 256)? else {
                    return self.fail(memory, FCIERR_TEMP_FILE, ERROR_INVALID_PARAMETER);
                };
                self.temp_name = name;
                self.phase = Phase::StageTempOpen;
                self.io_call(
                    memory,
                    self.api.open,
                    &[self.ctx + OFF_NAME_B, O_CREATE_RDWR_BINARY, MODE_READ_WRITE],
                )
            }
            Phase::StageTempOpen => {
                if result as i64 == -1 {
                    return self.fail(memory, FCIERR_TEMP_FILE, ERROR_FILE_NOT_FOUND);
                }
                self.temp_handle = result;
                self.offset = 0;
                self.stage_write(memory)
            }
            Phase::StageTempWrite => {
                if result as u32 as usize != self.chunk {
                    return self.fail(memory, FCIERR_TEMP_FILE, ERROR_WRITE_FAULT);
                }
                self.offset += self.chunk;
                self.stage_write(memory)
            }
            Phase::StageTempClose => {
                if int(result) != 0 {
                    return self.fail(memory, FCIERR_TEMP_FILE, ERROR_WRITE_FAULT);
                }
                self.after_stage(memory)
            }
            Phase::ReadOpen => {
                if result as i64 == -1 {
                    return self.fail(memory, FCIERR_TEMP_FILE, ERROR_FILE_NOT_FOUND);
                }
                self.temp_handle = result;
                self.phase = Phase::ReadSeekEnd;
                self.io_call(memory, self.api.seek, &[self.temp_handle, 0, SEEK_END])
            }
            Phase::ReadSeekEnd => {
                let size = int(result);
                if size < 0 || size as usize > xenora_compress::MAX_INPUT {
                    return self.fail(memory, FCIERR_TEMP_FILE, ERROR_READ_FAULT);
                }
                self.read_size = size as usize;
                self.phase = Phase::ReadSeekStart;
                self.io_call(memory, self.api.seek, &[self.temp_handle, 0, SEEK_SET])
            }
            Phase::ReadSeekStart => {
                if int(result) != 0 {
                    return self.fail(memory, FCIERR_TEMP_FILE, ERROR_READ_FAULT);
                }
                if self.read_size == 0 {
                    self.phase = Phase::ReadClose;
                    return self.io_call(memory, self.api.close, &[self.temp_handle]);
                }
                self.read_more(memory)
            }
            Phase::ReadData => {
                let want = (self.read_size - self.blob.len()).min(IO_SIZE);
                let count = result as u32;
                if count == u32::MAX || count == 0 || count as usize > want {
                    return self.fail(memory, FCIERR_TEMP_FILE, ERROR_READ_FAULT);
                }
                let mut chunk = vec![0u8; count as usize];
                mem(memory.read_bytes(self.io_ptr(), &mut chunk))?;
                self.blob.extend_from_slice(&chunk);
                if self.blob.len() < self.read_size {
                    return self.read_more(memory);
                }
                self.phase = Phase::ReadClose;
                self.io_call(memory, self.api.close, &[self.temp_handle])
            }
            Phase::ReadClose => {
                let mut blocks = Vec::new();
                let mut at = 0;
                while at + 4 <= self.blob.len() {
                    let length =
                        usize::from(u16::from_le_bytes([self.blob[at], self.blob[at + 1]]));
                    let uncompressed = u16::from_le_bytes([self.blob[at + 2], self.blob[at + 3]]);
                    let Some(payload) = self.blob.get(at + 4..at + 4 + length) else {
                        return self.fail(memory, FCIERR_TEMP_FILE, ERROR_FILE_CORRUPT);
                    };
                    blocks.push(CfData {
                        payload: payload.to_vec(),
                        uncompressed,
                    });
                    at += 4 + length;
                }
                if at != self.blob.len() {
                    return self.fail(memory, FCIERR_TEMP_FILE, ERROR_FILE_CORRUPT);
                }
                let staged = self.parked[self.loaded.len()].clone();
                self.loaded.push((staged, blocks));
                self.phase = Phase::ReadDelete;
                let name = self.parked[self.loaded.len() - 1].temp.clone();
                if !put_cstr(memory, self.ctx + OFF_NAME_B, &name)? {
                    return self.fail(memory, FCIERR_TEMP_FILE, ERROR_INVALID_PARAMETER);
                }
                self.io_call(memory, self.api.delete, &[self.ctx + OFF_NAME_B])
            }
            Phase::ReadDelete => {
                if self.status == 0 {
                    return self.load_folder(memory);
                }
                // Report the folder just copied in as complete.
                let total = self.blob.len() as u64;
                self.phase = Phase::FolderStatus;
                self.call(self.status, &[1, total, total, self.api.pv])
            }
            Phase::FolderStatus => {
                if int(result) == -1 {
                    return self.abort(memory);
                }
                self.load_folder(memory)
            }
            Phase::OutOpen => {
                if result as i64 == -1 {
                    return self.fail(memory, FCIERR_CAB_FILE, ERROR_FILE_NOT_FOUND);
                }
                self.temp_handle = result;
                self.write_out(memory)
            }
            Phase::OutWrite => {
                if result as u32 as usize != self.chunk {
                    return self.fail(memory, FCIERR_CAB_FILE, ERROR_WRITE_FAULT);
                }
                self.offset += self.chunk;
                self.write_out(memory)
            }
            Phase::OutClose => {
                if int(result) != 0 {
                    return self.fail(memory, FCIERR_CAB_FILE, ERROR_WRITE_FAULT);
                }
                self.place_next(memory, 0)
            }
            Phase::Placed(index) => {
                if int(result) == -1 {
                    return self.abort(memory);
                }
                self.place_next(memory, index + 1)
            }
            Phase::CabStatus => {
                if int(result) == -1 {
                    return self.abort(memory);
                }
                self.after_cabinet(memory)
            }
            Phase::NextCabinet => {
                if int(result) == 0 {
                    return self.abort(memory);
                }
                let mut ccab = vec![0u8; CCAB_SIZE];
                mem(memory.read_bytes(self.ctx + OFF_CCAB, &mut ccab))?;
                if let Some(context) = guests(&self.state).guest.fci.get_mut(&self.ctx) {
                    context.ccab = ccab;
                }
                Ok(CallbackStep::Return(1))
            }
            Phase::DestroyDelete(index) => self.destroy_next(memory, index + 1),
            Phase::DestroyFree => Ok(CallbackStep::Return(1)),
        }
    }
}

fn fci_context(state: &ServicesState, handle: u64) -> Option<FciApi> {
    guests(state).guest.fci.get(&handle).map(|c| c.api)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn fci_add_file(
    state: &Arc<ServicesState>,
    memory: &mut GuestMemory,
    teb: u64,
    _scratch: u64,
    handle: u64,
    source: u64,
    name: u64,
    execute: i32,
    next_cabinet: u64,
    status: u64,
    get_open_info: u64,
    type_compress: u32,
) -> Result<CallbackStart, ExitReason> {
    let Some(api) = fci_context(state, handle) else {
        state.set_last_error(teb, ERROR_INVALID_HANDLE);
        return Ok(CallbackStart::Return(0));
    };
    clear_erf(memory, api.erf);
    let (Some(source), Some(member)) =
        (get_cstr(memory, source, 520)?, get_cstr(memory, name, 260)?)
    else {
        state.set_last_error(teb, ERROR_INVALID_PARAMETER);
        return Ok(CallbackStart::Return(0));
    };
    if !valid_member_name(&member) {
        state.set_last_error(teb, ERROR_INVALID_PARAMETER);
        return Ok(CallbackStart::Return(0));
    }
    let Some(compression) = compression_of(u64::from(type_compress)) else {
        set_erf(memory, api.erf, FCIERR_BAD_COMPR_TYPE, 0);
        state.set_last_error(teb, ERROR_NOT_SUPPORTED);
        return Ok(CallbackStart::Return(0));
    };
    let mut task = FciTask::new(state, teb, handle, api);
    task.source = source;
    task.name = member;
    task.execute = execute != 0;
    task.compression = compression;
    task.get_open_info = get_open_info;
    task.status = status;
    task.next_cabinet = next_cabinet;
    // A folder holds one compression type and is closed once it reaches the
    // size the caller asked for.
    let flush = {
        let mut guard = guests(state);
        let context = guard.guest.fci.get_mut(&handle).expect("checked above");
        let threshold = context.u32_at(CCAB_FOLDER_THRESH) as usize;
        let full = context.folder.as_ref().is_some_and(|folder| {
            folder.compression != compression || (threshold != 0 && folder.data.len() >= threshold)
        });
        if full { context.folder.take() } else { None }
    };
    let first = match flush {
        Some(folder) => {
            task.then = Then::AddFile;
            task.begin_stage(memory, folder)
        }
        None => task.begin_add(memory),
    };
    begin(task, first)
}

pub(crate) fn fci_flush_folder(
    state: &Arc<ServicesState>,
    memory: &mut GuestMemory,
    teb: u64,
    _scratch: u64,
    handle: u64,
    next_cabinet: u64,
    status: u64,
) -> Result<CallbackStart, ExitReason> {
    let Some(api) = fci_context(state, handle) else {
        state.set_last_error(teb, ERROR_INVALID_HANDLE);
        return Ok(CallbackStart::Return(0));
    };
    clear_erf(memory, api.erf);
    let folder = guests(state)
        .guest
        .fci
        .get_mut(&handle)
        .and_then(|c| c.folder.take());
    let Some(folder) = folder else {
        return Ok(CallbackStart::Return(1));
    };
    let mut task = FciTask::new(state, teb, handle, api);
    task.status = status;
    task.next_cabinet = next_cabinet;
    task.then = Then::Return;
    let first = task.begin_stage(memory, folder);
    begin(task, first)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn fci_flush_cabinet(
    state: &Arc<ServicesState>,
    memory: &mut GuestMemory,
    teb: u64,
    _scratch: u64,
    handle: u64,
    get_next: i32,
    next_cabinet: u64,
    status: u64,
) -> Result<CallbackStart, ExitReason> {
    let Some(api) = fci_context(state, handle) else {
        state.set_last_error(teb, ERROR_INVALID_HANDLE);
        return Ok(CallbackStart::Return(0));
    };
    clear_erf(memory, api.erf);
    let folder = guests(state)
        .guest
        .fci
        .get_mut(&handle)
        .and_then(|c| c.folder.take());
    let mut task = FciTask::new(state, teb, handle, api);
    task.status = status;
    task.next_cabinet = next_cabinet;
    task.get_next = get_next != 0;
    task.then = Then::FlushCabinet;
    let first = match folder {
        Some(folder) => task.begin_stage(memory, folder),
        None => task.begin_cabinet(memory),
    };
    begin(task, first)
}

pub(crate) fn fci_destroy(
    state: &Arc<ServicesState>,
    memory: &mut GuestMemory,
    teb: u64,
    _scratch: u64,
    handle: u64,
) -> Result<CallbackStart, ExitReason> {
    let context = guests(state).guest.fci.remove(&handle);
    let Some(context) = context else {
        state.set_last_error(teb, ERROR_INVALID_HANDLE);
        return Ok(CallbackStart::Return(0));
    };
    // Folders that were never put into a cabinet leave temporary files.
    let mut task = FciTask::new(state, teb, handle, context.api);
    task.parked = context.staged;
    let first = task.destroy_next(memory, 0);
    begin(task, first)
}
