// SPDX-License-Identifier: GPL-3.0-or-later

//! CRT services that can call guest functions during sorting, searching,
//! initialization, cleanup and invalid-parameter handling.
//!
//! Callback tasks run comparators and initializers as ordinary translated
//! guest code, then continue the service when that code returns.

use super::ServicesState;
use super::crt::{EINVAL, set_errno};
use crate::cpu::ExitReason;
use crate::imports::{
    CallbackStart, CallbackStep, CallbackTask, ImportRegistry, ServiceStatus,
    callback_first_stack_argument,
};
use crate::memory::{GuestMemory, MemoryError, PROCESS_HEAP};
use std::sync::Arc;

const UCRT: &str = "ucrtbase.dll";
const CRT_RUNTIME_API: &str = "api-ms-win-crt-runtime-l1-1-0.dll";
/// The legacy CRT, served with the ucrtbase implementations as the
/// compatibility mapping documented in `xenora-import-gen`'s `apiset.rs`.
const MSVCRT: &str = "msvcrt.dll";
/// Bound the two permutation buffers separately from comparator work and
/// the two index arrays. Wide records need more bytes, not more callbacks.
const SORT_BUDGET: u64 = 64 * 1024 * 1024;
const MAX_SORT_RECORDS: u64 = 1_048_576;
/// Largest initializer table, in entries.
const MAX_INITIALIZERS: u64 = 65_536;

/// These callers do not dispatch the invalid-parameter handler implicitly.
fn unsupported<T>() -> Result<T, ExitReason> {
    Err(ExitReason::IllegalInstruction(0xFE))
}

fn fault(error: MemoryError) -> ExitReason {
    ExitReason::MemoryFault(error)
}

/// The comparator's `int` result.
fn ordering(result: u64) -> i32 {
    result as u32 as i32
}

/// Comparator arguments. The secure variants pass the caller's context first.
#[derive(Clone, Copy)]
struct Comparator {
    entry: u64,
    context: Option<u64>,
}

impl Comparator {
    fn call(self, left: u64, right: u64) -> CallbackStep {
        let args = match self.context {
            Some(context) => [context, left, right, 0],
            None => [left, right, 0, 0],
        };
        CallbackStep::Call {
            entry: self.entry,
            args,
        }
    }
}

/// Bottom-up stable merge sort over original element indices. Each pass
/// appends at most one index per element, without shifting an existing run.
/// Elements stay at their original guest addresses until the final write.
struct Sort {
    base: u64,
    width: u64,
    compare: Comparator,
    indices: Vec<u32>,
    merged: Vec<u32>,
    run_len: usize,
    left: usize,
    middle: usize,
    right: usize,
    end: usize,
}

impl Sort {
    fn element(&self, index: u32) -> u64 {
        self.base + u64::from(index) * self.width
    }

    fn probe(&self) -> CallbackStep {
        self.compare.call(
            self.element(self.indices[self.left]),
            self.element(self.indices[self.right]),
        )
    }

    fn permute(
        memory: &mut GuestMemory,
        base: u64,
        width: usize,
        indices: &[u32],
    ) -> Result<(), ExitReason> {
        let len = indices.len() * width;
        // The comparator has finished and may have changed the mapping.
        // Preserve the original read/write path if either check fails.
        if indices.iter().copied().eq(0..indices.len() as u32)
            && memory.can_read(base, len)
            && memory.can_write(base, len)
        {
            return Ok(());
        }

        let mut original = Vec::new();
        original.try_reserve_exact(len).map_err(|_| fault(MemoryError::AllocationFailed))?;
        original.resize(len, 0);
        memory.read_bytes(base, &mut original).map_err(fault)?;
        let mut ordered = Vec::new();
        ordered.try_reserve_exact(len).map_err(|_| fault(MemoryError::AllocationFailed))?;
        for &index in indices {
            let start = index as usize * width;
            ordered.extend_from_slice(&original[start..start + width]);
        }
        memory.write_bytes(base, &ordered).map_err(fault)
    }

    /// Finish pairs with an exhausted run, then prepare the next comparison.
    fn advance(&mut self, memory: &mut GuestMemory) -> Result<CallbackStep, ExitReason> {
        let count = self.indices.len();
        while self.left == self.middle || self.right == self.end {
            self.merged
                .extend_from_slice(&self.indices[self.left..self.middle]);
            self.merged
                .extend_from_slice(&self.indices[self.right..self.end]);

            let mut start = self.end;
            if start == count {
                std::mem::swap(&mut self.indices, &mut self.merged);
                self.run_len *= 2;
                if self.run_len >= count {
                    Self::permute(memory, self.base, self.width as usize, &self.indices)?;
                    return Ok(CallbackStep::Return(0));
                }
                self.merged.clear();
                start = 0;
            }
            self.left = start;
            self.middle = (start + self.run_len).min(count);
            self.right = self.middle;
            self.end = (self.middle + self.run_len).min(count);
        }
        Ok(self.probe())
    }
}

impl CallbackTask for Sort {
    fn register_only(&self) -> bool {
        true
    }

    fn resume(
        &mut self,
        result: u64,
        _: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        // Earlier runs win ties, preserving the order of equal keys.
        let cursor = if ordering(result) <= 0 {
            &mut self.left
        } else {
            &mut self.right
        };
        self.merged.push(self.indices[*cursor]);
        *cursor += 1;
        self.advance(memory)
    }
}

/// A single comparison determines the permutation without either merge buffer.
struct SortPair {
    base: u64,
    width: usize,
}

impl CallbackTask for SortPair {
    fn register_only(&self) -> bool {
        true
    }

    fn resume(
        &mut self,
        result: u64,
        _: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        let indices = if ordering(result) > 0 { [1, 0] } else { [0, 1] };
        Sort::permute(memory, self.base, self.width, &indices)?;
        Ok(CallbackStep::Return(0))
    }
}

fn start_sort(
    memory: &mut GuestMemory,
    base: u64,
    count: u64,
    width: u64,
    compare: Comparator,
) -> Result<CallbackStart, ExitReason> {
    if count > 0 && (base == 0 || width == 0) || compare.entry == 0 {
        return unsupported();
    }
    if count < 2 {
        return Ok(CallbackStart::Return(0));
    }
    let Some(bytes) = count
        .checked_mul(width)
        .filter(|&bytes| count <= MAX_SORT_RECORDS && bytes <= SORT_BUDGET)
    else {
        return unsupported();
    };
    base.checked_add(bytes)
        .ok_or(fault(MemoryError::Overflow))?;
    memory.check_write(base, bytes as usize).map_err(fault)?;
    if count == 2 {
        let CallbackStep::Call { entry, args } = compare.call(base, base + width) else {
            unreachable!("a comparator always produces a call");
        };
        return Ok(CallbackStart::Call {
            task: Box::new(SortPair {
                base,
                width: width as usize,
            }),
            entry,
            args,
        });
    }
    let sort = Sort {
        base,
        width,
        compare,
        // MAX_SORT_RECORDS bounds both index arrays and fits u32.
        indices: (0..count as u32).collect(),
        merged: Vec::with_capacity(count as usize),
        run_len: 1,
        left: 0,
        middle: 1,
        right: 1,
        end: 2,
    };
    let CallbackStep::Call { entry, args } = sort.probe() else {
        unreachable!("a probe always calls the comparator");
    };
    Ok(CallbackStart::Call {
        task: Box::new(sort),
        entry,
        args,
    })
}

struct Search {
    key: u64,
    base: u64,
    width: u64,
    compare: Comparator,
    low: u64,
    high: u64,
}

impl Search {
    fn middle(&self) -> u64 {
        self.low + (self.high - self.low) / 2
    }

    fn probe(&self) -> CallbackStep {
        self.compare
            .call(self.key, self.base + self.middle() * self.width)
    }
}

impl CallbackTask for Search {
    fn register_only(&self) -> bool {
        true
    }

    fn resume(
        &mut self,
        result: u64,
        _: u64,
        _: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        let middle = self.middle();
        match ordering(result) {
            0 => return Ok(CallbackStep::Return(self.base + middle * self.width)),
            order if order < 0 => self.high = middle,
            _ => self.low = middle + 1,
        }
        if self.low < self.high {
            Ok(self.probe())
        } else {
            Ok(CallbackStep::Return(0))
        }
    }
}

fn start_search(
    key: u64,
    base: u64,
    count: u64,
    width: u64,
    compare: Comparator,
) -> Result<CallbackStart, ExitReason> {
    if compare.entry == 0 || count > 0 && (base == 0 || width == 0) {
        return unsupported();
    }
    if count == 0 {
        return Ok(CallbackStart::Return(0));
    }
    count
        .checked_mul(width)
        .and_then(|bytes| base.checked_add(bytes))
        .ok_or(fault(MemoryError::Overflow))?;
    let search = Search {
        key,
        base,
        width,
        compare,
        low: 0,
        high: count,
    };
    let CallbackStep::Call { entry, args } = search.probe() else {
        unreachable!("a probe always calls the comparator");
    };
    Ok(CallbackStart::Call {
        task: Box::new(search),
        entry,
        args,
    })
}

/// Calls each nonnull function pointer in `[cursor, end)` in order.
/// `_initterm_e` stops at the first initializer that returns nonzero.
struct Initializers {
    cursor: u64,
    end: u64,
    stop_on_error: bool,
}

impl Initializers {
    fn next(&mut self, memory: &GuestMemory) -> Result<CallbackStep, ExitReason> {
        while self.cursor < self.end {
            let entry = memory.read_u64(self.cursor).map_err(fault)?;
            self.cursor += 8;
            if entry != 0 {
                return Ok(CallbackStep::Call {
                    entry,
                    args: [0; 4],
                });
            }
        }
        Ok(CallbackStep::Return(0))
    }
}

impl CallbackTask for Initializers {
    fn resume(
        &mut self,
        result: u64,
        _: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        let status = result as u32;
        if self.stop_on_error && status != 0 {
            return Ok(CallbackStep::Return(u64::from(status)));
        }
        self.next(memory)
    }
}

fn start_initializers(
    memory: &mut GuestMemory,
    first: u64,
    last: u64,
    stop_on_error: bool,
) -> Result<CallbackStart, ExitReason> {
    let Some(span) = last.checked_sub(first) else {
        return unsupported();
    };
    if !span.is_multiple_of(8) || span / 8 > MAX_INITIALIZERS {
        return unsupported();
    }
    let mut table = Initializers {
        cursor: first,
        end: last,
        stop_on_error,
    };
    Ok(match table.next(memory)? {
        CallbackStep::Call { entry, args } => CallbackStart::Call {
            task: Box::new(table),
            entry,
            args,
        },
        CallbackStep::Return(value) => CallbackStart::Return(value),
    })
}

/// `_onexit_table_t` from corecrt_startup.h: `_first`, `_last` and `_end`
/// pointers to an array of function pointers.
const ONEXIT_TABLE_SIZE: usize = 24;
const ONEXIT_INITIAL_ENTRIES: u64 = 32;
const MAX_ONEXIT_ENTRIES: u64 = 65_536;
const CRT_FAILURE: u64 = u32::MAX as u64;

fn read_onexit_table(memory: &GuestMemory, table: u64) -> Result<[u64; 3], ExitReason> {
    let mut bytes = [0; ONEXIT_TABLE_SIZE];
    memory.read_bytes(table, &mut bytes).map_err(fault)?;
    Ok(std::array::from_fn(|index| {
        u64::from_le_bytes(bytes[8 * index..8 * index + 8].try_into().unwrap())
    }))
}

fn write_onexit_table(
    memory: &mut GuestMemory,
    table: u64,
    pointers: [u64; 3],
) -> Result<(), ExitReason> {
    let mut bytes = [0; ONEXIT_TABLE_SIZE];
    for (chunk, pointer) in bytes.as_chunks_mut::<8>().0.iter_mut().zip(pointers) {
        *chunk = pointer.to_le_bytes();
    }
    memory.write_bytes(table, &bytes).map_err(fault)
}

/// Append `function`, growing the table's storage on the default process heap.
/// Returns false when the storage cannot grow.
fn register_onexit(
    memory: &mut GuestMemory,
    table: u64,
    function: u64,
) -> Result<bool, ExitReason> {
    let [mut first, mut last, mut end] = read_onexit_table(memory, table)?;
    if first == 0 {
        let bytes = (ONEXIT_INITIAL_ENTRIES * 8) as usize;
        let Ok(storage) = memory.map_heap_allocation(PROCESS_HEAP, bytes) else {
            return Ok(false);
        };
        (first, last, end) = (storage, storage, storage + bytes as u64);
    }
    if last < first || end < last || !(end - first).is_multiple_of(8) {
        return unsupported();
    }
    if last == end {
        let capacity = (end - first) / 8;
        if capacity >= MAX_ONEXIT_ENTRIES {
            return Ok(false);
        }
        let bytes = (capacity * 2 * 8) as usize;
        let Ok(storage) = memory.resize_heap_allocation(PROCESS_HEAP, first, bytes, false) else {
            return Ok(false);
        };
        (first, last, end) = (storage, storage + capacity * 8, storage + bytes as u64);
    }
    memory.write_u64(last, function).map_err(fault)?;
    write_onexit_table(memory, table, [first, last + 8, end])?;
    Ok(true)
}

/// Runs registered functions in reverse order of registration.
struct ExitFunctions {
    pending: Vec<u64>,
}

impl ExitFunctions {
    fn next(&mut self) -> CallbackStep {
        match self.pending.pop() {
            Some(entry) => CallbackStep::Call {
                entry,
                args: [0; 4],
            },
            None => CallbackStep::Return(0),
        }
    }

    fn start(mut self) -> CallbackStart {
        match self.next() {
            CallbackStep::Call { entry, args } => CallbackStart::Call {
                task: Box::new(self),
                entry,
                args,
            },
            CallbackStep::Return(value) => CallbackStart::Return(value),
        }
    }
}

impl CallbackTask for ExitFunctions {
    fn resume(&mut self, _: u64, _: u64, _: &mut GuestMemory) -> Result<CallbackStep, ExitReason> {
        Ok(self.next())
    }
}

/// `exit`: calls the functions registered with `atexit` and `_crt_atexit`,
/// most recently registered first, and then ends the guest process.
///
/// It takes one function at a time from the shared list. A function that is
/// registered while `exit` runs is therefore called next, before the older
/// ones that have not run yet, as ISO C requires (7.22.4.2, 7.22.4.4). A
/// registered function that calls `exit` again, which ISO C leaves undefined,
/// starts a second task on the same list: the remaining functions run once
/// each and the process ends with the later status.
struct Exit {
    state: Arc<ServicesState>,
    status: u32,
}

impl Exit {
    fn next(&mut self) -> Result<CallbackStep, ExitReason> {
        let tls = self
            .state
            .exe_tls_exit
            .lock()
            .expect("EXE TLS exit callback")
            .1
            .take();
        if let Some(entry) = tls {
            return Ok(CallbackStep::Call {
                entry,
                args: [0; 4],
            });
        }
        let function = self
            .state
            .atexit
            .lock()
            .expect("guest atexit functions")
            .pop();
        match function {
            Some(entry) => Ok(CallbackStep::Call {
                entry,
                args: [0; 4],
            }),
            None => Err(ExitReason::ProcessExit(
                self.state.exit_process(self.status),
            )),
        }
    }

    fn start(mut self) -> Result<CallbackStart, ExitReason> {
        match self.next()? {
            CallbackStep::Call { entry, args } => Ok(CallbackStart::Call {
                task: Box::new(self),
                entry,
                args,
            }),
            CallbackStep::Return(value) => Ok(CallbackStart::Return(value)),
        }
    }
}

impl CallbackTask for Exit {
    fn resume(&mut self, _: u64, _: u64, _: &mut GuestMemory) -> Result<CallbackStep, ExitReason> {
        self.next()
    }
}

struct InvalidParameter {
    state: Arc<ServicesState>,
    noreturn: bool,
}

impl InvalidParameter {
    fn terminate(state: &ServicesState) -> ExitReason {
        // Model the documented termination fallback without running Watson.
        const STATUS_INVALID_CRUNTIME_PARAMETER: u32 = 0xC000_0417;
        ExitReason::ProcessExit(state.exit_process(STATUS_INVALID_CRUNTIME_PARAMETER))
    }
}

impl CallbackTask for InvalidParameter {
    fn resume(&mut self, _: u64, _: u64, _: &mut GuestMemory) -> Result<CallbackStep, ExitReason> {
        if self.noreturn {
            return Err(Self::terminate(&self.state));
        }
        Ok(CallbackStep::Return(0))
    }
}

/// Invalid-parameter continuation for pointer-valued CRT functions such as
/// `_expand`: when the handler returns, the CRT sets errno to EINVAL and
/// answers a null pointer.
struct InvalidParameterNull {
    error: u32,
}

impl CallbackTask for InvalidParameterNull {
    fn resume(
        &mut self,
        _: u64,
        teb: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        set_errno(memory, teb, self.error)?;
        Ok(CallbackStep::Return(0))
    }
}

/// Invalid-parameter continuation for errno-valued secure CRT functions. The
/// handler's own return value is irrelevant; when it returns, the CRT sets
/// errno and returns the same error number.
struct InvalidParameterErrno {
    error: u32,
}

impl CallbackTask for InvalidParameterErrno {
    fn resume(
        &mut self,
        _: u64,
        teb: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        set_errno(memory, teb, self.error)?;
        Ok(CallbackStep::Return(u64::from(self.error)))
    }
}

pub(super) fn start_invalid_parameter(
    state: &Arc<ServicesState>,
    memory: &mut GuestMemory,
    scratch: u64,
    noreturn: bool,
) -> Result<CallbackStart, ExitReason> {
    let entry = state.crt_startup().invalid_parameter_handler();
    if entry == 0 {
        return Err(InvalidParameter::terminate(state));
    }
    // The Win64 stack slot for the fifth argument (reserved) is at callback
    // RSP+40, which is scratch-40 in this dispatcher's frame layout.
    let argument = callback_first_stack_argument(scratch).map_err(fault)?;
    memory.write_u64(argument, 0).map_err(fault)?;
    Ok(CallbackStart::Call {
        task: Box::new(InvalidParameter {
            state: Arc::clone(state),
            noreturn,
        }),
        entry,
        args: [0; 4],
    })
}

/// The same global invalid-parameter dispatch, for a secure CRT service whose
/// documented continuation is an errno value rather than plain zero/void.
pub(super) fn start_invalid_parameter_errno(
    state: &Arc<ServicesState>,
    memory: &mut GuestMemory,
    scratch: u64,
    error: u32,
) -> Result<CallbackStart, ExitReason> {
    let entry = state.crt_startup().invalid_parameter_handler();
    if entry == 0 {
        return Err(InvalidParameter::terminate(state));
    }
    let argument = callback_first_stack_argument(scratch).map_err(fault)?;
    memory.write_u64(argument, 0).map_err(fault)?;
    Ok(CallbackStart::Call {
        task: Box::new(InvalidParameterErrno { error }),
        entry,
        args: [0; 4],
    })
}

/// The same global invalid-parameter dispatch, for a pointer-valued CRT
/// service whose documented continuation is errno EINVAL plus a null answer.
pub(super) fn start_invalid_parameter_null(
    state: &Arc<ServicesState>,
    memory: &mut GuestMemory,
    scratch: u64,
) -> Result<CallbackStart, ExitReason> {
    let entry = state.crt_startup().invalid_parameter_handler();
    if entry == 0 {
        return Err(InvalidParameter::terminate(state));
    }
    let argument = callback_first_stack_argument(scratch).map_err(fault)?;
    memory.write_u64(argument, 0).map_err(fault)?;
    Ok(CallbackStart::Call {
        task: Box::new(InvalidParameterNull { error: EINVAL }),
        entry,
        args: [0; 4],
    })
}

fn register_invalid_parameter(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    for (symbol, noreturn) in [
        ("_invalid_parameter_noinfo", false),
        ("_invalid_parameter_noinfo_noreturn", true),
    ] {
        let state = Arc::clone(state);
        registry.register_callback_task(
            UCRT,
            symbol,
            ServiceStatus::Partial,
            move |_, _, memory, scratch| start_invalid_parameter(&state, memory, scratch, noreturn),
        );
        registry.alias(CRT_RUNTIME_API, UCRT, symbol);
    }
}

struct Wave12Cexit {
    state: Arc<ServicesState>,
    pending: Option<ExitFunctions>,
}
impl Wave12Cexit {
    fn next(&mut self) -> Result<CallbackStep, ExitReason> {
        let functions = self.pending.get_or_insert_with(|| ExitFunctions {
            pending: std::mem::take(
                &mut *self.state.atexit.lock().expect("guest atexit functions"),
            ),
        });
        Ok(functions.next())
    }
}
impl CallbackTask for Wave12Cexit {
    fn resume(&mut self, _: u64, _: u64, _: &mut GuestMemory) -> Result<CallbackStep, ExitReason> {
        self.next()
    }
}

fn register_exit_tables(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    // UCRT allows one EXE TLS destructor callback per process. It is called
    // before normal atexit handlers with (nullptr, DLL_PROCESS_DETACH, nullptr).
    let wave12_state = Arc::clone(state);
    registry.register_with_status(
        UCRT,
        "_register_thread_local_exe_atexit_callback",
        ServiceStatus::Partial,
        move |args, _, _| {
            let mut slot = wave12_state
                .exe_tls_exit
                .lock()
                .expect("EXE TLS exit callback");
            if args.rcx == 0 || slot.0 {
                return unsupported();
            }
            *slot = (true, Some(args.rcx));
            Ok(0)
        },
    );
    registry.alias(
        CRT_RUNTIME_API,
        UCRT,
        "_register_thread_local_exe_atexit_callback",
    );

    registry.register(UCRT, "_initialize_onexit_table", |args, _, mem| {
        let table = args.rcx;
        if table == 0 {
            return Ok(CRT_FAILURE);
        }
        // An initialized table keeps its registrations.
        if read_onexit_table(mem, table)?[0] == 0 {
            write_onexit_table(mem, table, [0; 3])?;
        }
        Ok(0)
    });

    registry.register(UCRT, "_register_onexit_function", |args, _, mem| {
        if args.rcx == 0 {
            return Ok(CRT_FAILURE);
        }
        Ok(if register_onexit(mem, args.rcx, args.rdx)? {
            0
        } else {
            CRT_FAILURE
        })
    });

    registry.register_callback_task(
        UCRT,
        "_execute_onexit_table",
        ServiceStatus::Partial,
        |args, _, mem, _| {
            let table = args.rcx;
            if table == 0 {
                return Ok(CallbackStart::Return(CRT_FAILURE));
            }
            let [first, last, _] = read_onexit_table(mem, table)?;
            if first == 0 {
                return Ok(CallbackStart::Return(0));
            }
            if last < first || !(last - first).is_multiple_of(8) {
                return unsupported();
            }
            let mut pending = Vec::with_capacity(((last - first) / 8) as usize);
            for slot in (first..last).step_by(8) {
                let entry = mem.read_u64(slot).map_err(fault)?;
                if entry != 0 {
                    pending.push(entry);
                }
            }
            // The table is reset before the functions run, so a function
            // registered while they run starts a new table.
            write_onexit_table(mem, table, [0; 3])?;
            mem.release_heap_allocation(PROCESS_HEAP, first);
            Ok(ExitFunctions { pending }.start())
        },
    );

    for symbol in ["atexit", "_crt_atexit"] {
        let s = Arc::clone(state);
        registry.register(UCRT, symbol, move |args, _, _| {
            let mut functions = s.atexit.lock().expect("guest atexit functions");
            if args.rcx == 0 || functions.len() as u64 >= MAX_ONEXIT_ENTRIES {
                return Ok(CRT_FAILURE);
            }
            functions.push(args.rcx);
            Ok(0)
        });
    }

    // `_onexit` is the same registration with the legacy contract: the
    // answer is the function pointer itself on success and zero on failure,
    // as the Microsoft page documents. busybox links it from msvcrt.dll;
    // the Universal CRT exports it as well.
    for module in [UCRT, "msvcrt.dll"] {
        let s = Arc::clone(state);
        registry.register(module, "_onexit", move |args, _, _| {
            let mut functions = s.atexit.lock().expect("guest atexit functions");
            if args.rcx == 0 || functions.len() as u64 >= MAX_ONEXIT_ENTRIES {
                return Ok(0);
            }
            functions.push(args.rcx);
            Ok(args.rcx)
        });
    }
    registry.alias("api-ms-win-crt-runtime-l1-1-0.dll", UCRT, "_onexit");

    // The void quick-cleanup form returns with exit registrations and open
    // streams intact. The hosted CRT has no additional quick-cleanup state.
    registry.register(UCRT, "_c_exit", |_, _, _| Ok(0));
    registry.alias(CRT_RUNTIME_API, UCRT, "_c_exit");

    for symbol in [
        "_initialize_onexit_table",
        "_register_onexit_function",
        "atexit",
        "_crt_atexit",
    ] {
        registry.set_status(UCRT, symbol, ServiceStatus::Partial);
    }
    for symbol in [
        "_initialize_onexit_table",
        "_register_onexit_function",
        "_execute_onexit_table",
        "_crt_atexit",
    ] {
        registry.alias(CRT_RUNTIME_API, UCRT, symbol);
    }
    registry.alias(CRT_RUNTIME_API, UCRT, "atexit");
    registry.alias(MSVCRT, UCRT, "atexit");
}

fn reject_search_sort_parameter(
    state: &Arc<ServicesState>,
    memory: &mut GuestMemory,
    teb: u64,
    scratch: u64,
) -> Result<CallbackStart, ExitReason> {
    set_errno(memory, teb, EINVAL)?;
    start_invalid_parameter(state, memory, scratch, false)
}

/// `_cexit`: run the registered exit functions in reverse order through the
/// task machinery, leaving the process alive.
pub(super) fn cexit_typed(state: &Arc<ServicesState>) -> Result<CallbackStart, ExitReason> {
    let tls = state
        .exe_tls_exit
        .lock()
        .expect("EXE TLS exit callback")
        .1
        .take();
    if let Some(entry) = tls {
        return Ok(CallbackStart::Call {
            task: Box::new(Wave12Cexit {
                state: Arc::clone(state),
                pending: None,
            }),
            entry,
            args: [0; 4],
        });
    }
    let pending = std::mem::take(&mut *state.atexit.lock().expect("guest atexit functions"));
    Ok(ExitFunctions { pending }.start())
}

/// `exit`: run the exit functions and end the process. Partial: no stream is
/// flushed, and only the registered EXE TLS cleanup callback is run.
pub(super) fn exit_typed(
    state: &Arc<ServicesState>,
    status: u32,
) -> Result<CallbackStart, ExitReason> {
    // The status is an int, the low half of the first argument.
    Exit {
        state: Arc::clone(state),
        status,
    }
    .start()
}

/// `_initterm`/`_initterm_e`: walk the initializer table through the task
/// machinery, the `_e` form stopping at the first failure.
pub(super) fn initterm_typed(
    memory: &mut GuestMemory,
    first: u64,
    last: u64,
    stop_on_error: bool,
) -> Result<CallbackStart, ExitReason> {
    start_initializers(memory, first, last, stop_on_error)
}

/// `qsort`: sort in place through the caller's comparator, run inside the
/// task machinery. The null shapes the CRT leaves undefined stay exactly as
/// the handwritten service treated them.
pub(super) fn qsort_typed(
    memory: &mut GuestMemory,
    base: u64,
    count: u64,
    width: u64,
    compare: u64,
) -> Result<CallbackStart, ExitReason> {
    let compare = Comparator {
        entry: compare,
        context: None,
    };
    start_sort(memory, base, count, width, compare)
}

/// `qsort_s`: the context-carrying form, rejecting the documented null
/// shapes through the invalid-parameter machinery.
#[allow(clippy::too_many_arguments)] // Mirrors the guest callback ABI.
pub(super) fn qsort_s_typed(
    state: &Arc<ServicesState>,
    memory: &mut GuestMemory,
    teb: u64,
    scratch: u64,
    base: u64,
    count: u64,
    width: u64,
    compare: u64,
    context: u64,
) -> Result<CallbackStart, ExitReason> {
    if (base == 0 && count != 0) || width == 0 || compare == 0 {
        return reject_search_sort_parameter(state, memory, teb, scratch);
    }
    let compare = Comparator {
        entry: compare,
        context: Some(context),
    };
    start_sort(memory, base, count, width, compare)
}

/// `bsearch`: the binary search through the caller's comparator.
pub(super) fn bsearch_typed(
    _memory: &mut GuestMemory,
    key: u64,
    base: u64,
    count: u64,
    width: u64,
    compare: u64,
) -> Result<CallbackStart, ExitReason> {
    let compare = Comparator {
        entry: compare,
        context: None,
    };
    start_search(key, base, count, width, compare)
}

/// `bsearch_s`: the context-carrying form, rejecting the documented null
/// shapes through the invalid-parameter machinery.
#[allow(clippy::too_many_arguments)] // Mirrors the guest callback ABI.
pub(super) fn bsearch_s_typed(
    state: &Arc<ServicesState>,
    memory: &mut GuestMemory,
    teb: u64,
    scratch: u64,
    key: u64,
    base: u64,
    count: u64,
    width: u64,
    compare: u64,
    context: u64,
) -> Result<CallbackStart, ExitReason> {
    if key == 0 || (base == 0 && count != 0) || width == 0 || compare == 0 {
        return reject_search_sort_parameter(state, memory, teb, scratch);
    }
    let compare = Comparator {
        entry: compare,
        context: Some(context),
    };
    start_search(key, base, count, width, compare)
}

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    register_exit_tables(registry, state);
    register_invalid_parameter(registry, state);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::MemoryPermissions;

    const BASE: u64 = 0x1_0000;
    const COMPARE: Comparator = Comparator {
        entry: 0x2_0000,
        context: None,
    };
    const RECORDS: [u8; 8] = [7, 0, 0x12, 0x34, 7, 0, 0x56, 0x78];

    #[test]
    fn secure_comparators_keep_context_in_registers_across_probes() {
        let mut memory = GuestMemory::new();
        memory.map_region_with_data(BASE, 8, MemoryPermissions::READ_WRITE, &RECORDS).unwrap();
        let compare = Comparator { context: Some(99), ..COMPARE };
        for (start, first, next) in [
            (start_sort(&mut memory, BASE, 4, 2, compare), [BASE, BASE + 2], [BASE + 4, BASE + 6]),
            (start_search(42, BASE, 4, 2, compare), [42, BASE + 4], [42, BASE + 2]),
        ] {
            let CallbackStart::Call { mut task, args, .. } = start.unwrap() else {
                panic!("expected comparator");
            };
            assert!(task.register_only());
            assert!(task.stack_arguments().is_empty());
            assert_eq!(args, [99, first[0], first[1], 0]);
            let CallbackStep::Call { entry, args } = task.resume(u64::MAX, 0, &mut memory).unwrap() else {
                panic!("expected another comparison");
            };
            assert_eq!(entry, COMPARE.entry);
            assert_eq!(args, [99, next[0], next[1], 0]);
            assert!(task.stack_arguments().is_empty());
        }
    }

    #[test]
    fn qsort_wide_records_permute_after_guest_comparisons() {
        let mut memory = GuestMemory::new();
        let width = 564;
        let count = 2341;
        let mut records = vec![0u8; width * count];
        records[0] = 1;
        records[width - 1] = 91;
        memory.map_region_with_data(BASE, records.len(), MemoryPermissions::READ_WRITE, &records).unwrap();
        let CallbackStart::Call { mut task, mut args, .. } =
            start_sort(&mut memory, BASE, count as u64, width as u64, COMPARE).unwrap()
        else { panic!("expected guest comparator") };
        loop {
            let diff = i32::from(memory.read_u8(args[0]).unwrap())
                - i32::from(memory.read_u8(args[1]).unwrap());
            match task.resume(diff as u64, 0, &mut memory).unwrap() {
                CallbackStep::Call { args: next, .. } => args = next,
                CallbackStep::Return(0) => break,
                _ => panic!("unexpected comparator continuation"),
            }
        }
        let mut actual = vec![0; records.len()];
        memory.read_bytes(BASE, &mut actual).unwrap();
        records.rotate_left(width);
        assert_eq!(actual, records);
        assert!(start_sort(&mut memory, BASE, MAX_SORT_RECORDS + 1, 1, COMPARE).is_err());
        assert!(start_sort(&mut memory, BASE, 2, u64::MAX, COMPARE).is_err());
    }

    #[test]
    fn qsort_pair_permutates_post_comparison_bytes_once() {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(BASE, 8, MemoryPermissions::READ_WRITE, &RECORDS)
            .unwrap();
        let compare = Comparator {
            context: Some(99),
            ..COMPARE
        };
        let CallbackStart::Call { mut task, entry, args } =
            start_sort(&mut memory, BASE, 2, 4, compare).unwrap()
        else {
            panic!("expected guest comparator");
        };
        assert!(task.register_only());
        assert_eq!(entry, COMPARE.entry);
        assert_eq!(args, [99, BASE, BASE + 4, 0]);
        memory.write_bytes(BASE, &[8, 7, 6, 5, 4, 3, 2, 1]).unwrap();
        assert!(matches!(
            task.resume(0xffff_ffff_0000_0001, 0, &mut memory),
            Ok(CallbackStep::Return(0))
        ));
        let mut actual = [0; 8];
        memory.read_bytes(BASE, &mut actual).unwrap();
        assert_eq!(actual, [4, 3, 2, 1, 8, 7, 6, 5]);
    }

    #[test]
    fn qsort_identity_keeps_equal_records_in_original_order() {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(BASE, RECORDS.len(), MemoryPermissions::READ_WRITE, &RECORDS)
            .unwrap();
        let CallbackStart::Call {
            mut task,
            entry,
            args,
        } = start_sort(&mut memory, BASE, 2, 4, COMPARE).unwrap()
        else {
            panic!("qsort must call the comparator");
        };
        assert_eq!(entry, COMPARE.entry);
        assert_eq!(args, [BASE, BASE + 4, 0, 0]);
        assert!(matches!(
            task.resume(0, 0, &mut memory),
            Ok(CallbackStep::Return(0))
        ));
        let mut actual = [0; RECORDS.len()];
        memory.read_bytes(BASE, &mut actual).unwrap();
        assert_eq!(actual, RECORDS);
    }

    #[test]
    fn qsort_identity_still_faults_when_the_final_read_is_denied() {
        let mut memory = GuestMemory::new();
        let write_only = MemoryPermissions {
            write: true,
            ..MemoryPermissions::NO_ACCESS
        };
        memory
            .map_region_with_data(BASE, RECORDS.len(), write_only, &RECORDS)
            .unwrap();
        let CallbackStart::Call { mut task, .. } =
            start_sort(&mut memory, BASE, 2, 4, COMPARE).unwrap()
        else {
            panic!("qsort must call the comparator");
        };

        // A comparator can report a tie without reading the records.
        assert!(matches!(
            task.resume(0, 0, &mut memory),
            Err(ExitReason::MemoryFault(MemoryError::PermissionViolation {
                address: BASE,
                required: "read",
            }))
        ));
    }

    #[test]
    fn qsort_identity_still_faults_when_the_comparator_revokes_write_access() {
        const PAGE_BYTES: usize = 4096;
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(BASE, PAGE_BYTES, MemoryPermissions::READ_WRITE, &RECORDS)
            .unwrap();
        let CallbackStart::Call { mut task, .. } =
            start_sort(&mut memory, BASE, 2, 4, COMPARE).unwrap()
        else {
            panic!("qsort must call the comparator");
        };

        memory
            .protect_committed_range(BASE, BASE + PAGE_BYTES as u64, MemoryPermissions::READ_ONLY)
            .unwrap();
        assert!(matches!(
            task.resume(0, 0, &mut memory),
            Err(ExitReason::MemoryFault(MemoryError::PermissionViolation {
                address: BASE,
                required: "write",
            }))
        ));
        let mut actual = [0; RECORDS.len()];
        memory.read_bytes(BASE, &mut actual).unwrap();
        assert_eq!(actual, RECORDS);
    }
}

fn phoenix_private_table(
    m: &mut GuestMemory,
    table: u64,
) -> Result<Option<(u64, [u64; 3])>, ExitReason> {
    m.validate_access(table, ONEXIT_TABLE_SIZE, "write")
        .map_err(fault)?;
    let p = read_onexit_table(m, table)?;
    let [first, last, end] = p;
    if first == 0 {
        if last != 0 || end != 0 {
            return unsupported();
        }
        return Ok(None);
    }
    let Some(heap) = m.phoenix_private_heap(false) else {
        return unsupported();
    };
    let Some(size) = m.heap_allocation_size(heap, first) else {
        return unsupported();
    };
    if size == 0
        || size as u64 > MAX_ONEXIT_ENTRIES * 8
        || size % 8 != 0
        || first.checked_add(size as u64) != Some(end)
        || last < first
        || last > end
        || (last - first) % 8 != 0
    {
        return unsupported();
    }
    Ok(Some((heap, p)))
}

struct PhoenixPrivateCexit {
    pending: Arc<std::sync::Mutex<Vec<u64>>>,
}
impl PhoenixPrivateCexit {
    fn next(&mut self) -> CallbackStep {
        match self.pending.lock().expect("private exit functions").pop() {
            Some(entry) => CallbackStep::Call {
                entry,
                args: [0; 4],
            },
            None => CallbackStep::Return(0),
        }
    }
    fn start(mut self) -> CallbackStart {
        match self.next() {
            CallbackStep::Call { entry, args } => CallbackStart::Call {
                task: Box::new(self),
                entry,
                args,
            },
            CallbackStep::Return(v) => CallbackStart::Return(v),
        }
    }
}
impl CallbackTask for PhoenixPrivateCexit {
    fn resume(&mut self, _: u64, _: u64, _: &mut GuestMemory) -> Result<CallbackStep, ExitReason> {
        Ok(self.next())
    }
}

pub(super) fn register_phoenix_private_cleanup(registry: &mut ImportRegistry) {
    const P: &str = "api-ms-win-crt-private-l1-1-0.dll";
    registry.register_with_status(
        P,
        "_o__initialize_onexit_table",
        ServiceStatus::Partial,
        |a, _, m| {
            if a.rcx == 0 {
                return Ok(CRT_FAILURE);
            }
            let p = read_onexit_table(m, a.rcx)?;
            // Preserve an already-initialized table; reset an empty header.
            if p[0] == 0 {
                write_onexit_table(m, a.rcx, [0; 3])?;
            } else {
                phoenix_private_table(m, a.rcx)?;
            }
            Ok(0)
        },
    );
    registry.register_with_status(
        P,
        "_o__register_onexit_function",
        ServiceStatus::Partial,
        |a, _, m| {
            if a.rcx == 0 || a.rdx == 0 {
                return Ok(CRT_FAILURE);
            }
            let prior = phoenix_private_table(m, a.rcx)?;
            let (heap, mut first, mut last, mut end) = if let Some((h, [f, l, e])) = prior {
                (h, f, l, e)
            } else {
                let Some(h) = m.phoenix_private_heap(false) else {
                    return Ok(CRT_FAILURE);
                };
                let n = (ONEXIT_INITIAL_ENTRIES * 8) as usize;
                let Ok(f) = m.map_heap_allocation(h, n) else {
                    return Ok(CRT_FAILURE);
                };
                (h, f, f, f + n as u64)
            };
            if last == end {
                let capacity = (end - first) / 8;
                if capacity >= MAX_ONEXIT_ENTRIES {
                    return Ok(CRT_FAILURE);
                }
                let n = (capacity * 2).min(MAX_ONEXIT_ENTRIES) * 8;
                let Ok(f) = m.resize_heap_allocation(heap, first, n as usize, false) else {
                    return Ok(CRT_FAILURE);
                };
                first = f;
                last = f + capacity * 8;
                end = f + n;
            }
            m.write_u64(last, a.rdx).map_err(fault)?;
            write_onexit_table(m, a.rcx, [first, last + 8, end])?;
            Ok(0)
        },
    );
    registry.register_callback_task(
        P,
        "_o__execute_onexit_table",
        ServiceStatus::Partial,
        |a, _, m, _| {
            if a.rcx == 0 {
                return Ok(CallbackStart::Return(CRT_FAILURE));
            }
            let Some((heap, [first, last, _])) = phoenix_private_table(m, a.rcx)? else {
                return Ok(CallbackStart::Return(0));
            };
            let mut pending = Vec::with_capacity(((last - first) / 8) as usize);
            for slot in (first..last).step_by(8) {
                let entry = m.read_u64(slot).map_err(fault)?;
                if entry != 0 {
                    pending.push(entry);
                }
            }
            write_onexit_table(m, a.rcx, [0; 3])?;
            if !m.release_heap_allocation(heap, first) {
                return unsupported();
            }
            Ok(ExitFunctions { pending }.start())
        },
    );
    let pending = Arc::new(std::sync::Mutex::new(Vec::<u64>::new()));
    let register = Arc::clone(&pending);
    registry.register_with_status(
        P,
        "_o__crt_atexit",
        ServiceStatus::Partial,
        move |a, _, _| {
            let mut list = register.lock().expect("private exit functions");
            if a.rcx == 0 || list.len() as u64 >= MAX_ONEXIT_ENTRIES {
                return Ok(CRT_FAILURE);
            }
            list.push(a.rcx);
            Ok(0)
        },
    );
    registry.register_callback_task(P, "_o__cexit", ServiceStatus::Partial, move |_, _, _, _| {
        // Standard streams are unbuffered in this model. Private TLS cleanup
        // registration is not part of this bounded exit-list contract.
        Ok(PhoenixPrivateCexit {
            pending: Arc::clone(&pending),
        }
        .start())
    });
}
