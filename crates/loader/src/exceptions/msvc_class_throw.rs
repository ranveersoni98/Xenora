// SPDX-License-Identifier: GPL-3.0-or-later
//! Standard class throws for Xenora's original EH3 runtime. The private
//! exception arena supports catch(...), matching catch-by-reference and the
//! `what()` vtable slot, not native class copy constructors or foreign C++
//! personalities.
//!
//! Public contracts: Microsoft STL `stl/src/xthrow.cpp`, `stl/src/thread0.cpp`,
//! `stl/inc/stdexcept`, `stl/inc/functional`,
//! `vcruntime_exception.h` and the Microsoft x64 EH ABI. The generic-category
//! codes are the public `std::errc` values, and `_Throw_C_error` follows the
//! documented `_Thrd_result` switch.
use super::{EXCEPTION_NONCONTINUABLE, at, fault, raise_record};
use crate::cpu::{CpuState, ExitReason};
use crate::imports::{ImportRegistry, ServiceStatus, Win64Args};
use crate::memory::{GuestMemory, PROCESS_HEAP};

const BAD: ExitReason = ExitReason::InvalidUnwind;
const PRIVATE: &str = "xenora_msvc_class_exception.dll";
const INFO: u64 = 40;
const VTABLE: u64 = 64;
const ARRAY: u64 = 96;
const TYPES: u64 = 128;
const NAMES: u64 = 256;
const ARENA_SIZE: usize = 640;
const MAX_MESSAGE: usize = 4096;
const MAX_LIVE: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    BadAlloc,
    BadFunction,
    InvalidArgument,
    Length,
    OutOfRange,
    Runtime,
    System(u32),
    Regex(u32),
}

impl Kind {
    /// Decoration names from the Microsoft C++ ABI. The first entry is the
    /// most-derived class and each following entry is a public base.
    fn names(self) -> &'static [&'static [u8]] {
        const EX: &[u8] = b".?AVexception@std@@";
        const LOGIC: &[u8] = b".?AVlogic_error@std@@";
        match self {
            Self::BadAlloc => &[b".?AVbad_alloc@std@@", EX],
            Self::BadFunction => &[b".?AVbad_function_call@std@@", EX],
            Self::InvalidArgument => &[b".?AVinvalid_argument@std@@", LOGIC, EX],
            Self::Length => &[b".?AVlength_error@std@@", LOGIC, EX],
            Self::OutOfRange => &[b".?AVout_of_range@std@@", LOGIC, EX],
            Self::Runtime => &[b".?AVruntime_error@std@@", EX],
            Self::Regex(_) => &[b".?AVregex_error@std@@", b".?AVruntime_error@std@@", EX],
            Self::System(_) => &[
                b".?AVsystem_error@std@@",
                b".?AV_System_error@std@@",
                b".?AVruntime_error@std@@",
                EX,
            ],
        }
    }

    fn message(self, memory: &GuestMemory, ptr: u64) -> Result<Vec<u8>, ExitReason> {
        match self {
            Self::BadAlloc => return Ok(b"bad allocation".to_vec()),
            Self::BadFunction => return Ok(b"bad function call".to_vec()),
            Self::Regex(code) => {
                const MESSAGES: [&str; 15] = [
                    "Invalid collating element",
                    "Invalid character class",
                    "Invalid escape",
                    "Invalid back reference",
                    "Unmatched brackets",
                    "Unmatched parentheses",
                    "Unmatched braces",
                    "Invalid repetition range",
                    "Invalid character range",
                    "Insufficient regex storage",
                    "Invalid repetition",
                    "Regex complexity limit",
                    "Regex stack limit",
                    "Regex parse error",
                    "Regex syntax error",
                ];
                return MESSAGES
                    .get(code as usize)
                    .map(|s| s.as_bytes().to_vec())
                    .ok_or(BAD);
            }
            _ => {}
        }
        if ptr == 0 {
            return Err(BAD);
        }
        let mut bytes = Vec::new();
        for i in 0..MAX_MESSAGE {
            let byte = memory.read_u8(at(ptr, i as u64)?).map_err(fault)?;
            if byte == 0 {
                return Ok(bytes);
            }
            bytes.push(byte);
        }
        Err(BAD)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct RuntimeClassException {
    object: u64,
    teb: u64,
    kind: Kind,
    message: u64,
}

impl RuntimeClassException {
    pub(super) fn object(&self) -> u64 {
        self.object
    }

    pub(super) fn matches(&self, name: &[u8]) -> bool {
        self.kind.names().contains(&name)
    }
}

fn put32(bytes: &mut [u8], off: usize, value: u32) {
    bytes[off..off + 4].copy_from_slice(&value.to_le_bytes());
}

fn put64(bytes: &mut [u8], off: usize, value: u64) {
    bytes[off..off + 8].copy_from_slice(&value.to_le_bytes());
}

// A private arena contains a 24-byte Microsoft exception-compatible object,
// virtual slots, type names and image-relative descriptors. Its lifetime is
// managed by Xenora, not by guest copy/destructor RVAs. The zero native
// copy/destructor fields are deliberately NOT interpreted as a scalar class.
// This metadata may only be consumed by the dedicated EH3 path below.
fn arena(
    kind: Kind,
    object: u64,
    message: u64,
    vtable: [u64; 2],
) -> Result<[u8; ARENA_SIZE], ExitReason> {
    let mut bytes = [0u8; ARENA_SIZE];
    put64(&mut bytes, 0, at(object, VTABLE)?);
    put64(&mut bytes, 8, message);
    bytes[16] = 1; // __std_exception_data: owned message
    if let Kind::Regex(code) = kind {
        put32(&mut bytes, 24, code);
    }
    put64(&mut bytes, VTABLE as usize, vtable[0]);
    put64(&mut bytes, VTABLE as usize + 8, vtable[1]);
    put32(&mut bytes, INFO as usize + 12, ARRAY as u32);
    let names = kind.names();
    put32(&mut bytes, ARRAY as usize, names.len() as u32);
    for (i, name) in names.iter().enumerate() {
        let ct = TYPES as usize + i * 32;
        let td = NAMES as usize + i * 64;
        put32(&mut bytes, ARRAY as usize + 4 + i * 4, ct as u32);
        put32(&mut bytes, ct + 4, td as u32);
        put32(&mut bytes, ct + 12, u32::MAX); // nonvirtual primary base
        put32(
            &mut bytes,
            ct + 20,
            if matches!(kind, Kind::System(_)) && i < 2 {
                40
            } else if matches!(kind, Kind::Regex(_)) && i == 0 {
                32
            } else {
                24
            },
        );
        bytes[td + 16..td + 16 + name.len()].copy_from_slice(name);
    }
    Ok(bytes)
}

fn create(
    memory: &mut GuestMemory,
    teb: u64,
    kind: Kind,
    msg: &[u8],
    entries: [u64; 2],
) -> Result<u64, ExitReason> {
    if msg.len() >= MAX_MESSAGE
        || memory.msvc_exceptions.len() >= MAX_LIVE
        || memory
            .msvc_exceptions
            .values()
            .any(|exception| exception.teb == teb)
    {
        return Err(BAD);
    }
    let object = memory
        .map_heap_allocation(PROCESS_HEAP, ARENA_SIZE)
        .map_err(fault)?;
    let message = match memory.map_heap_allocation(PROCESS_HEAP, msg.len() + 1) {
        Ok(ptr) => ptr,
        Err(error) => {
            memory.release_heap_allocation(PROCESS_HEAP, object);
            return Err(fault(error));
        }
    };
    let result = (|| {
        memory.write_bytes(message, msg).map_err(fault)?;
        memory
            .write_u8(at(message, msg.len() as u64)?, 0)
            .map_err(fault)?;
        memory
            .write_bytes(object, &arena(kind, object, message, entries)?)
            .map_err(fault)?;
        Ok::<(), ExitReason>(())
    })();
    if let Err(error) = result {
        memory.release_heap_allocation(PROCESS_HEAP, message);
        memory.release_heap_allocation(PROCESS_HEAP, object);
        return Err(error);
    }
    memory.msvc_exceptions.insert(
        object,
        RuntimeClassException {
            object,
            teb,
            kind,
            message,
        },
    );
    Ok(object)
}

/// Recognise the private exception object raised by [`throw_class`] and
/// [`throw_system`]. An ordinary Windows C++ exception has no entry here.
pub(super) fn identify(
    memory: &GuestMemory,
    teb: u64,
    parameters: &[u64],
) -> Result<Option<RuntimeClassException>, ExitReason> {
    if parameters.len() != 4 {
        return Err(BAD);
    }
    let Some(exception) = memory.msvc_exceptions.get(&parameters[1]) else {
        return Ok(None);
    };
    if exception.teb != teb
        || parameters[0] != super::msvc_eh3_metadata::CXX_MAGIC
        || parameters[2] != at(exception.object, INFO)?
        || parameters[3] != exception.object
    {
        return Err(BAD);
    }
    Ok(Some(exception.clone()))
}

/// Release the private exception object and its owned message. The caller
/// must have confirmed that no live catch still refers to the object.
pub(super) fn retire(memory: &mut GuestMemory, teb: u64, object: u64) -> Result<(), ExitReason> {
    let exception = memory.msvc_exceptions.get(&object).ok_or(BAD)?;
    if exception.teb != teb {
        return Err(BAD);
    }
    let message = exception.message;
    // An explicit guest destruction of the live exception is unsupported.
    if !memory.release_heap_allocation(PROCESS_HEAP, message) {
        return Err(BAD);
    }
    if !memory.release_heap_allocation(PROCESS_HEAP, object) {
        return Err(BAD);
    }
    memory.msvc_exceptions.remove(&object);
    Ok(())
}

/// Retire an object only when no other catch record on this thread still
/// refers to it. Nested handlers of one object share its storage.
pub(super) fn retire_if_unused(
    memory: &mut GuestMemory,
    teb: u64,
    object: u64,
) -> Result<(), ExitReason> {
    if memory
        .eh3_catches
        .range((teb, 0)..=(teb, u64::MAX))
        .any(|(_, catch)| catch.runtime_object() == Some(object))
    {
        return Ok(());
    }
    retire(memory, teb, object)
}

fn throw_class(
    args: &Win64Args,
    cpu: &mut CpuState,
    memory: &mut GuestMemory,
    kind: Kind,
    entries: [u64; 2],
) -> Result<(), ExitReason> {
    let teb = cpu.gs_base;
    let range = (teb, 0)..=(teb, u64::MAX);
    if memory
        .exception_frames
        .range(range.clone())
        .next()
        .is_some()
        || memory.scope_frames.range(range.clone()).next().is_some()
        || memory.eh3_frames.range(range.clone()).next().is_some()
        || memory.eh3_catches.range(range).next().is_some()
    {
        return Err(BAD);
    }
    let msg = kind.message(memory, args.rcx)?;
    let object = create(memory, teb, kind, &msg, entries)?;
    let parameters = [
        super::msvc_eh3_metadata::CXX_MAGIC,
        object,
        at(object, INFO)?,
        object,
    ];
    // Do not turn an unhandled exception into a normal function return.
    // The existing dispatcher controls the continuation or terminal failure.
    raise_record(
        super::msvc_eh3_metadata::CXX_EXCEPTION,
        EXCEPTION_NONCONTINUABLE,
        &parameters,
        cpu,
        memory,
    )
}

pub(super) fn register(registry: &mut ImportRegistry) {
    // Direct destruction through the synthetic vtable is unsupported;
    // the owning catch continuation retires the object and its message.
    registry.register_with_status(
        PRIVATE,
        "DeletingDestructor",
        ServiceStatus::Partial,
        |_, _, _| Err(BAD),
    );
    registry.register_with_status(
        PRIVATE,
        "What",
        ServiceStatus::Partial,
        |args, cpu, memory| {
            let exception = memory.msvc_exceptions.get(&args.rcx).ok_or(BAD)?;
            if exception.teb != cpu.gs_base {
                return Err(BAD);
            }
            Ok(exception.message)
        },
    );
    let entries = ["DeletingDestructor", "What"].map(|symbol| {
        let i = registry
            .service_index(PRIVATE, symbol)
            .expect("class exception slot");
        registry.dynamic_trampolines().expose(i)
    });
    registry.register_context_service_with(
        "msvcp140.dll",
        "?_Xbad_alloc@std@@YAXXZ",
        ServiceStatus::Partial,
        move |a, c, m| throw_class(a, c, m, Kind::BadAlloc, entries),
    );
    registry.register_context_service_with(
        "msvcp140.dll",
        "?_Xbad_function_call@std@@YAXXZ",
        ServiceStatus::Partial,
        move |a, c, m| throw_class(a, c, m, Kind::BadFunction, entries),
    );
    registry.register_context_service_with(
        "msvcp140.dll",
        "?_Xinvalid_argument@std@@YAXPEBD@Z",
        ServiceStatus::Partial,
        move |a, c, m| throw_class(a, c, m, Kind::InvalidArgument, entries),
    );
    registry.register_context_service_with(
        "msvcp140.dll",
        "?_Xlength_error@std@@YAXPEBD@Z",
        ServiceStatus::Partial,
        move |a, c, m| throw_class(a, c, m, Kind::Length, entries),
    );
    registry.register_context_service_with(
        "msvcp140.dll",
        "?_Xout_of_range@std@@YAXPEBD@Z",
        ServiceStatus::Partial,
        move |a, c, m| throw_class(a, c, m, Kind::OutOfRange, entries),
    );
    registry.register_context_service_with(
        "msvcp140.dll",
        "?_Xruntime_error@std@@YAXPEBD@Z",
        ServiceStatus::Partial,
        move |a, c, m| throw_class(a, c, m, Kind::Runtime, entries),
    );
    registry.register_context_service_with(
        "msvcp_win.dll",
        "?_Xregex_error@std@@YAXW4error_type@regex_constants@1@@Z",
        ServiceStatus::Partial,
        move |a, c, m| throw_class(a, c, m, Kind::Regex(a.rcx as u32), entries),
    );
    register_system(registry, entries);
}

// system_error derives from _System_error, runtime_error and exception.
// The x64 error_code is {int value, padding, category pointer} at offset 24.
// Its generic category uses the public STL symbolic identity 3.
const CATEGORY: u64 = 512;
const CATEGORY_VTABLE: u64 = 528;
const CATEGORY_NAME: u64 = 576;
const CATEGORY_PRIVATE: &str = "xenora_msvc_error_category.dll";
const CATEGORY_SLOTS: [&str; 6] = [
    "Delete",
    "Name",
    "Message",
    "DefaultCondition",
    "EquivalentValue",
    "EquivalentCode",
];

/// `_Thrd_result` values: nomem, timedout, busy, error. Other values abort.
fn thread_error(code: u32) -> Option<u32> {
    match code {
        1 | 2 => Some(11), // resource_unavailable_try_again
        3 => Some(16),     // device_or_resource_busy
        4 => Some(22),     // invalid_argument
        _ => None,
    }
}

/// The public `errc` table at the front of Microsoft `thread0.cpp`'s
/// `_Throw_Cpp_error` arrays.
fn cpp_error(code: u32) -> Option<u32> {
    [16, 22, 3, 12, 1, 36, 11].get(code as usize).copied()
}

fn error_text(code: u32) -> Option<&'static [u8]> {
    Some(match code {
        11 => b"resource unavailable try again",
        16 => b"device or resource busy",
        22 => b"invalid argument",
        3 => b"no such process",
        12 => b"not enough memory",
        1 => b"operation not permitted",
        36 => b"resource deadlock would occur",
        _ => return None,
    })
}

/// The `system_error` constructor receives the diagnostic as `what_arg`; the
/// category appends `": "` and its own message, which is the same text here.
fn system_message(code: u32) -> Result<Vec<u8>, ExitReason> {
    let text = error_text(code).ok_or(BAD)?;
    let mut msg = text.to_vec();
    msg.extend_from_slice(b": ");
    msg.extend_from_slice(text);
    Ok(msg)
}

fn fill_category(
    memory: &mut GuestMemory,
    object: u64,
    code: u32,
    slots: [u64; 6],
) -> Result<(), ExitReason> {
    memory.write_u32(at(object, 24)?, code).map_err(fault)?;
    memory
        .write_u64(at(object, 32)?, at(object, CATEGORY)?)
        .map_err(fault)?;
    memory
        .write_u64(at(object, CATEGORY)?, at(object, CATEGORY_VTABLE)?)
        .map_err(fault)?;
    memory
        .write_u64(at(object, CATEGORY + 8)?, 3)
        .map_err(fault)?;
    for (i, value) in slots.into_iter().enumerate() {
        memory
            .write_u64(at(object, CATEGORY_VTABLE + i as u64 * 8)?, value)
            .map_err(fault)?;
    }
    memory
        .write_bytes(at(object, CATEGORY_NAME)?, b"generic\0")
        .map_err(fault)?;
    Ok(())
}

fn check_category(memory: &GuestMemory, teb: u64, ptr: u64) -> Result<u64, ExitReason> {
    let object = ptr.checked_sub(CATEGORY).ok_or(BAD)?;
    let exception = memory.msvc_exceptions.get(&object).ok_or(BAD)?;
    if exception.teb != teb || !matches!(exception.kind, Kind::System(_)) {
        return Err(BAD);
    }
    Ok(object)
}

fn equivalent(memory: &GuestMemory, other: u64, value: u32) -> Result<u64, ExitReason> {
    if other == 0 {
        return Err(BAD);
    }
    let code = memory.read_u32(other).map_err(fault)?;
    let category = memory.read_u64(at(other, 8)?).map_err(fault)?;
    if category == 0 {
        return Err(BAD);
    }
    let identity = memory.read_u64(at(category, 8)?).map_err(fault)?;
    Ok(u64::from(code == value && identity == 3))
}

// Returned MSVC string: char buffer/pointer at 0, size at 16, reserve at 24.
// Keep the allocation below the large-allocation alignment threshold.
fn error_string(memory: &mut GuestMemory, out: u64, code: u32) -> Result<u64, ExitReason> {
    let msg = error_text(code).ok_or(BAD)?;
    memory.validate_access(out, 32, "write").map_err(fault)?;
    let mut s = [0u8; 32];
    put64(&mut s, 16, msg.len() as u64);
    let alloc = if msg.len() <= 15 {
        s[..msg.len()].copy_from_slice(msg);
        put64(&mut s, 24, 15);
        None
    } else {
        let capacity = msg.len() | 15;
        let p = memory
            .map_heap_allocation(PROCESS_HEAP, capacity + 1)
            .map_err(fault)?;
        if let Err(err) = memory
            .write_bytes(p, msg)
            .and_then(|()| memory.write_u8(p + msg.len() as u64, 0))
        {
            memory.release_heap_allocation(PROCESS_HEAP, p);
            return Err(fault(err));
        }
        put64(&mut s, 0, p);
        put64(&mut s, 24, capacity as u64);
        Some(p)
    };
    if let Err(err) = memory.write_bytes(out, &s) {
        if let Some(p) = alloc {
            memory.release_heap_allocation(PROCESS_HEAP, p);
        }
        return Err(fault(err));
    }
    Ok(out)
}

fn throw_system(
    a: &Win64Args,
    c: &mut CpuState,
    m: &mut GuestMemory,
    entries: [u64; 2],
    slots: [u64; 6],
    cpp: bool,
) -> Result<(), ExitReason> {
    let teb = c.gs_base;
    let range = (teb, 0)..=(teb, u64::MAX);
    if m.exception_frames.range(range.clone()).next().is_some()
        || m.scope_frames.range(range.clone()).next().is_some()
        || m.eh3_frames.range(range.clone()).next().is_some()
        || m.eh3_catches.range(range).next().is_some()
    {
        return Err(BAD);
    }
    let code = if cpp {
        cpp_error(a.rcx as u32).ok_or(BAD)?
    } else {
        match thread_error(a.rcx as u32) {
            Some(value) => value,
            None => return Err(ExitReason::ProcessExit(3)),
        }
    };
    let msg = system_message(code)?;
    let object = create(m, teb, Kind::System(code), &msg, entries)?;
    if let Err(err) = fill_category(m, object, code, slots) {
        retire(m, teb, object)?;
        return Err(err);
    }
    let parameters = [
        super::msvc_eh3_metadata::CXX_MAGIC,
        object,
        at(object, INFO)?,
        object,
    ];
    raise_record(
        super::msvc_eh3_metadata::CXX_EXCEPTION,
        EXCEPTION_NONCONTINUABLE,
        &parameters,
        c,
        m,
    )
}

fn register_system(registry: &mut ImportRegistry, entries: [u64; 2]) {
    for (index, symbol) in CATEGORY_SLOTS.into_iter().enumerate() {
        registry.register_with_status(
            CATEGORY_PRIVATE,
            symbol,
            ServiceStatus::Partial,
            move |a, c, m| {
                let object = check_category(m, c.gs_base, a.rcx)?;
                match index {
                    0 => Err(BAD),
                    1 => at(object, CATEGORY_NAME),
                    2 => error_string(m, a.rdx, a.r8 as u32),
                    3 => {
                        let mut condition = [0u8; 16];
                        put32(&mut condition, 0, a.r8 as u32);
                        put64(&mut condition, 8, a.rcx);
                        m.write_bytes(a.rdx, &condition).map_err(fault)?;
                        Ok(a.rdx)
                    }
                    4 => equivalent(m, a.r8, a.rdx as u32),
                    5 => equivalent(m, a.rdx, a.r8 as u32),
                    _ => Err(BAD),
                }
            },
        );
    }
    let slots = CATEGORY_SLOTS.map(|symbol| {
        registry.dynamic_trampolines().expose(
            registry
                .service_index(CATEGORY_PRIVATE, symbol)
                .expect("error category slot"),
        )
    });
    registry.register_context_service_with(
        "msvcp140.dll",
        "?_Throw_C_error@std@@YAXH@Z",
        ServiceStatus::Partial,
        move |a, c, m| throw_system(a, c, m, entries, slots, false),
    );
    registry.register_context_service_with(
        "msvcp140.dll",
        "?_Throw_Cpp_error@std@@YAXH@Z",
        ServiceStatus::Partial,
        move |a, c, m| throw_system(a, c, m, entries, slots, true),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu::Register;
    use crate::memory::MemoryPermissions;

    #[test]
    fn all_six_class_hierarchies_are_decorated_correctly() {
        for kind in [
            Kind::BadAlloc,
            Kind::BadFunction,
            Kind::InvalidArgument,
            Kind::Length,
            Kind::OutOfRange,
            Kind::Runtime,
        ] {
            let names = kind.names();
            assert!(names.len() >= 2);
            assert_eq!(
                names.last().copied(),
                Some(b".?AVexception@std@@".as_slice())
            );
            let bytes = arena(kind, 0x10000, 0x20000, [0x30000, 0x40000]).unwrap();
            assert_eq!(u64::from_le_bytes(bytes[0..8].try_into().unwrap()), 0x10040);
            assert_eq!(
                u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
                0x20000
            );
            assert_eq!(
                u32::from_le_bytes(bytes[96..100].try_into().unwrap()),
                names.len() as u32
            );
        }
        assert!(
            Kind::InvalidArgument
                .names()
                .contains(&b".?AVlogic_error@std@@".as_slice())
        );
        assert!(
            !Kind::Runtime
                .names()
                .contains(&b".?AVlogic_error@std@@".as_slice())
        );
    }

    #[test]
    fn message_storage_and_retirement_are_bounded() {
        let mut memory = GuestMemory::new();
        let object = create(&mut memory, 1, Kind::Runtime, b"test message", [100, 200]).unwrap();
        let exception = memory.msvc_exceptions.get(&object).unwrap();
        let message = exception.message;
        let mut bytes = [0; 13];
        memory.read_bytes(message, &mut bytes).unwrap();
        assert_eq!(&bytes, b"test message\0");
        assert_eq!(memory.read_u64(object + 8).unwrap(), message);
        assert_eq!(
            Kind::Runtime.message(&memory, message).unwrap(),
            b"test message"
        );
        assert!(create(&mut memory, 1, Kind::Length, b"other", [100, 200]).is_err());
        assert!(retire(&mut memory, 2, object).is_err());
        retire(&mut memory, 1, object).unwrap();
        assert!(!memory.msvc_exceptions.contains_key(&object));
        assert!(memory.read_u8(message).is_err());
        assert!(memory.read_u8(object).is_err());
    }

    #[test]
    fn record_identity_and_inheritance_match() {
        let mut memory = GuestMemory::new();
        let object = create(&mut memory, 7, Kind::OutOfRange, b"bounds", [100, 200]).unwrap();
        let parameters = [
            super::super::msvc_eh3_metadata::CXX_MAGIC,
            object,
            object + INFO,
            object,
        ];
        let exception = identify(&memory, 7, &parameters).unwrap().unwrap();
        assert!(exception.matches(b".?AVout_of_range@std@@"));
        assert!(exception.matches(b".?AVlogic_error@std@@"));
        assert!(exception.matches(b".?AVexception@std@@"));
        assert!(!exception.matches(b".?AVruntime_error@std@@"));
        assert!(identify(&memory, 8, &parameters).is_err());
        let mut bad = parameters;
        bad[2] += 1;
        assert!(identify(&memory, 7, &bad).is_err());
        let mut ordinary = parameters;
        ordinary[1] = 0;
        assert!(identify(&memory, 7, &ordinary).unwrap().is_none());
        retire(&mut memory, 7, object).unwrap();
    }

    #[test]
    fn all_helpers_raise_a_real_exception_record() {
        const IMAGE: u64 = 0x140000000;
        const STACK: u64 = 0x90000;
        const TOP: u64 = STACK + 0x3000;
        for kind in [
            Kind::BadAlloc,
            Kind::BadFunction,
            Kind::InvalidArgument,
            Kind::Length,
            Kind::OutOfRange,
            Kind::Runtime,
            Kind::Regex(4),
        ] {
            let mut memory = GuestMemory::new();
            memory
                .map_region(STACK, 0x4000, MemoryPermissions::READ_WRITE)
                .unwrap();
            memory.function_tables.push(super::super::FunctionTable {
                base: IMAGE,
                size: 0x1000,
                table: 0,
                count: 0,
            });
            memory.write_u64(TOP, IMAGE + 0x100).unwrap();
            memory.write_u64(TOP + 8, 0).unwrap();
            let message = STACK + 0x3e00;
            memory
                .write_bytes(message, b"original class error\0")
                .unwrap();
            let mut cpu = CpuState::new(IMAGE + 0x200, TOP);
            cpu.gs_base = 1;
            cpu.set(Register::Rcx, message);
            let args = Win64Args {
                rcx: message,
                rdx: 0,
                r8: 0,
                r9: 0,
                rsp: TOP,
            };
            assert_eq!(
                throw_class(&args, &mut cpu, &mut memory, kind, [100, 200]),
                Err(ExitReason::ProcessExit(0xE06D7363))
            );
            let exception = memory.msvc_exceptions.values().next().unwrap();
            assert_eq!(exception.kind, kind);
            if let Kind::Regex(code) = kind {
                assert_eq!(memory.read_u32(exception.object() + 24).unwrap(), code);
                assert!(exception.matches(b".?AVregex_error@std@@"));
                assert!(exception.matches(b".?AVruntime_error@std@@"));
            }
        }
    }

    #[test]
    fn fixed_and_invalid_messages_are_distinguished() {
        let memory = GuestMemory::new();
        assert_eq!(
            Kind::BadAlloc.message(&memory, 0).unwrap(),
            b"bad allocation"
        );
        assert_eq!(
            Kind::BadFunction.message(&memory, 0).unwrap(),
            b"bad function call"
        );
        assert!(Kind::Length.message(&memory, 0).is_err());
        assert!(Kind::Length.message(&memory, u64::MAX).is_err());
    }

    #[test]
    fn thread_and_cpp_error_codes_follow_the_public_switch() {
        assert_eq!(
            (0..6).map(thread_error).collect::<Vec<_>>(),
            vec![None, Some(11), Some(11), Some(16), Some(22), None]
        );
        assert_eq!(
            (0..7).map(cpp_error).collect::<Vec<_>>(),
            vec![
                Some(16),
                Some(22),
                Some(3),
                Some(12),
                Some(1),
                Some(36),
                Some(11)
            ]
        );
        assert_eq!(cpp_error(7), None);
    }

    #[test]
    fn system_error_object_and_generic_category_are_bounded() {
        let mut memory = GuestMemory::new();
        let object = create(
            &mut memory,
            1,
            Kind::System(16),
            &system_message(16).unwrap(),
            [100, 200],
        )
        .unwrap();
        fill_category(&mut memory, object, 16, [1, 2, 3, 4, 5, 6]).unwrap();
        assert_eq!(memory.read_u32(object + 24).unwrap(), 16);
        assert_eq!(memory.read_u64(object + 32).unwrap(), object + CATEGORY);
        assert_eq!(memory.read_u64(object + CATEGORY + 8).unwrap(), 3);
        assert_eq!(memory.read_u64(object + CATEGORY_VTABLE + 40).unwrap(), 6);
        let exception = memory.msvc_exceptions.get(&object).unwrap();
        assert!(exception.matches(b".?AVsystem_error@std@@"));
        assert!(exception.matches(b".?AVruntime_error@std@@"));
        assert!(!exception.matches(b".?AVlogic_error@std@@"));
        assert_eq!(equivalent(&memory, object + 24, 16).unwrap(), 1);
        assert_eq!(equivalent(&memory, object + 24, 11).unwrap(), 0);
        assert_eq!(
            check_category(&memory, 1, object + CATEGORY).unwrap(),
            object
        );
        assert!(check_category(&memory, 2, object + CATEGORY).is_err());
        retire(&mut memory, 1, object).unwrap();
        assert!(check_category(&memory, 1, object + CATEGORY).is_err());
    }

    #[test]
    fn system_error_string_struct_has_msvc_layout() {
        let mut memory = GuestMemory::new();
        let p = memory.map_heap_allocation(PROCESS_HEAP, 32).unwrap();
        error_string(&mut memory, p, 3).unwrap();
        assert_eq!(memory.read_u64(p + 16).unwrap(), 15);
        assert_eq!(memory.read_u64(p + 24).unwrap(), 15);
        error_string(&mut memory, p, 16).unwrap();
        let len = memory.read_u64(p + 16).unwrap() as usize;
        let q = memory.read_u64(p).unwrap();
        let mut msg = vec![0; len];
        memory.read_bytes(q, &mut msg).unwrap();
        assert_eq!(msg, b"device or resource busy");
        assert!(memory.release_heap_allocation(PROCESS_HEAP, q));
    }

    #[test]
    fn system_messages_match_the_thread0_table() {
        assert_eq!(
            system_message(22).unwrap(),
            b"invalid argument: invalid argument"
        );
        assert!(system_message(999).is_err());
    }
}
