// SPDX-License-Identifier: GPL-3.0-or-later

//! WinRT initialization, bounded activation and restricted-error propagation.
//!
//! Xenora explicitly registers one implementable runtime class,
//! `Windows.Storage.Streams.Buffer`. Unknown classes fail rather than
//! fabricating platform activation. Error objects are Xenora system objects;
//! foreign IRestrictedErrorInfo implementations are rejected.

use super::com_ext::{self, Data, Kind, RestrictedErrorData};
use super::{ServicesState, winrt};
use crate::cpu::ExitReason;
use crate::memory::{GuestMemory, MemoryError};
use crate::runtime::ServiceContext;

const S_OK: i32 = 0;
const S_FALSE: i32 = 1;
const E_INVALIDARG: i32 = 0x8007_0057u32 as i32;
const E_POINTER: i32 = 0x8000_4003u32 as i32;
const E_NOINTERFACE: i32 = 0x8000_4002u32 as i32;
const E_OUTOFMEMORY: i32 = 0x8007_000eu32 as i32;
const REGDB_E_CLASSNOTREG: i32 = 0x8004_0154u32 as i32;
const RPC_E_CHANGED_MODE: i32 = 0x8001_0106u32 as i32;
const RO_E_UNSUPPORTED_ERROR: i32 = 0x8000_4026u32 as i32;
const CO_E_NOTINITIALIZED: i32 = 0x8004_01f0u32 as i32;
const BUFFER_CLASS: &str = "Windows.Storage.Streams.Buffer";

fn fault(error: MemoryError) -> ExitReason {
    ExitReason::MemoryFault(error)
}
type Outcome<T> = Result<T, ExitReason>;

fn rt(state: &ServicesState) -> std::sync::MutexGuard<'_, winrt::WinRt> {
    winrt::winrt(state)
}

fn hstring_text(state: &ServicesState, memory: &GuestMemory, string: u64) -> Result<String, i32> {
    let units = winrt::units_of(state, memory, string)?;
    String::from_utf16(&units).map_err(|_| E_INVALIDARG)
}

fn read_guid(memory: &GuestMemory, address: u64) -> Outcome<[u8; 16]> {
    let mut guid = [0; 16];
    memory.read_bytes(address, &mut guid).map_err(fault)?;
    Ok(guid)
}

fn write_object(memory: &mut GuestMemory, output: u64, object: u64) -> Outcome<()> {
    memory.write_u64(output, object).map_err(fault)
}

fn initialized(state: &ServicesState, teb: u64) -> bool {
    rt(state).ro_apartments.contains_key(&teb)
}

/// RoInitialize records the WinRT apartment model of this guest thread.
pub(crate) fn ro_initialize(context: &mut ServiceContext<'_>, model: u32) -> Outcome<i32> {
    if model > 1 {
        return Ok(E_INVALIDARG);
    }
    let single = model == 0;
    let mut rt = rt(context.state);
    match rt.ro_apartments.get_mut(&context.teb) {
        Some((existing, references)) if *existing == single => {
            *references = references.saturating_add(1);
            Ok(S_FALSE)
        }
        Some(_) => Ok(RPC_E_CHANGED_MODE),
        None => {
            rt.ro_apartments.insert(context.teb, (single, 1));
            Ok(S_OK)
        }
    }
}

/// RoUninitialize releases one successful initialization.
pub(crate) fn ro_uninitialize(context: &mut ServiceContext<'_>) -> Outcome<()> {
    let mut rt = rt(context.state);
    if let Some((_, references)) = rt.ro_apartments.get_mut(&context.teb) {
        *references = references.saturating_sub(1);
        if *references == 0 {
            rt.ro_apartments.remove(&context.teb);
        }
    }
    Ok(())
}

fn activation_factory(
    context: &mut ServiceContext<'_>,
    class: u64,
    iid: u64,
    output: u64,
) -> Outcome<i32> {
    if output == 0 {
        return Ok(E_POINTER);
    }
    write_object(context.memory, output, 0)?;
    if iid == 0 {
        return Ok(E_INVALIDARG);
    }
    if !initialized(context.state, context.teb) {
        return Ok(CO_E_NOTINITIALIZED);
    }
    let name = match hstring_text(context.state, context.memory, class) {
        Ok(name) => name,
        Err(error) => return Ok(error),
    };
    if name != BUFFER_CLASS {
        return Ok(REGDB_E_CLASSNOTREG);
    }
    let requested = read_guid(context.memory, iid)?;
    let object = com_ext::create_object(
        context.state,
        context.memory,
        Kind::ActivationFactory,
        Data::ActivationFactory,
    )?;
    if object == 0 {
        return Ok(E_OUTOFMEMORY);
    }
    let Some(pointer) =
        com_ext::interface_pointer(context.state, context.memory, object, &requested)?
    else {
        let _ = com_ext::release_object(context.state, context.memory, object)?;
        return Ok(E_NOINTERFACE);
    };
    if pointer == 0 {
        let _ = com_ext::release_object(context.state, context.memory, object)?;
        return Ok(E_OUTOFMEMORY);
    }
    write_object(context.memory, output, pointer)?;
    Ok(S_OK)
}

/// RoGetActivationFactory returns the explicit factory for the bounded Buffer class.
pub(crate) fn ro_get_activation_factory(
    context: &mut ServiceContext<'_>,
    class: u64,
    iid: u64,
    output: u64,
) -> Outcome<i32> {
    activation_factory(context, class, iid, output)
}

/// RoActivateInstance activates the bounded Buffer class through its explicit registration.
pub(crate) fn ro_activate_instance(
    context: &mut ServiceContext<'_>,
    class: u64,
    output: u64,
) -> Outcome<i32> {
    if output == 0 {
        return Ok(E_POINTER);
    }
    write_object(context.memory, output, 0)?;
    if !initialized(context.state, context.teb) {
        return Ok(CO_E_NOTINITIALIZED);
    }
    let name = match hstring_text(context.state, context.memory, class) {
        Ok(name) => name,
        Err(error) => return Ok(error),
    };
    if name != BUFFER_CLASS {
        return Ok(REGDB_E_CLASSNOTREG);
    }
    // Buffer has only the parameterized IBufferFactory::Create(capacity)
    // constructor. Its activation factory deliberately has no default object.
    Ok(0x8000_4001u32 as i32) // E_NOTIMPL
}

/// RoGetBufferMarshaler returns Xenora's bounded IMarshal object. Its IMarshal methods
/// intentionally report unsupported rather than inventing cross-context wire data.
pub(crate) fn ro_get_buffer_marshaler(
    context: &mut ServiceContext<'_>,
    output: u64,
) -> Outcome<i32> {
    if output == 0 {
        return Ok(E_POINTER);
    }
    write_object(context.memory, output, 0)?;
    let object = com_ext::create_object(
        context.state,
        context.memory,
        Kind::BufferMarshaler,
        Data::BufferMarshaler,
    )?;
    if object == 0 {
        return Ok(E_OUTOFMEMORY);
    }
    write_object(context.memory, output, object)?;
    Ok(S_OK)
}

fn truncate_error_units(mut units: Vec<u16>) -> Vec<u16> {
    if let Some(nul) = units.iter().position(|unit| *unit == 0) {
        units.truncate(nul);
    }
    units.truncate(511);
    units
}

fn originate(context: &mut ServiceContext<'_>, error: i32, units: Vec<u16>) -> u32 {
    if error >= 0 || units.is_empty() {
        return 0;
    }
    let data = RestrictedErrorData {
        error,
        description: truncate_error_units(units),
        capability_sid: Vec::new(),
    };
    rt(context.state)
        .restricted_errors
        .insert(context.teb, data);
    1
}

/// RoOriginateError records a failure HSTRING as restricted error information.
pub(crate) fn ro_originate_error(
    context: &mut ServiceContext<'_>,
    error: i32,
    message: u64,
) -> Outcome<u32> {
    if error >= 0 {
        return Ok(0);
    }
    let units = if message == 0 {
        "Error".encode_utf16().collect()
    } else {
        match winrt::units_of(context.state, context.memory, message) {
            Ok(units) => units,
            Err(_) => return Ok(0),
        }
    };
    Ok(originate(context, error, units))
}

/// RoOriginateErrorW records a caller-width UTF-16 failure string.
pub(crate) fn ro_originate_error_w(
    context: &mut ServiceContext<'_>,
    error: i32,
    max_chars: u32,
    message: u64,
) -> Outcome<u32> {
    if error >= 0 {
        return Ok(0);
    }
    if message == 0 {
        return Ok(originate(context, error, "Error".encode_utf16().collect()));
    }
    let limit = if max_chars == 0 {
        512
    } else {
        max_chars.min(512)
    };
    let mut units = Vec::new();
    for index in 0..limit {
        let unit = context
            .memory
            .read_u16(message + 2 * u64::from(index))
            .map_err(fault)?;
        if unit == 0 {
            break;
        }
        units.push(unit);
    }
    Ok(originate(context, error, units))
}

/// RoTransformError replaces the error code when the transformation is meaningful.
pub(crate) fn ro_transform_error(
    context: &mut ServiceContext<'_>,
    old_error: i32,
    new_error: i32,
    message: u64,
) -> Outcome<u32> {
    if old_error == new_error || (old_error >= 0 && new_error >= 0) {
        return Ok(0);
    }
    ro_originate_error(context, new_error, message)
}

fn error_object(
    context: &mut ServiceContext<'_>,
    data: RestrictedErrorData,
    output: u64,
) -> Outcome<i32> {
    let object = com_ext::create_object(
        context.state,
        context.memory,
        Kind::RestrictedError,
        Data::RestrictedError(data),
    )?;
    if object == 0 {
        return Ok(E_OUTOFMEMORY);
    }
    write_object(context.memory, output, object)?;
    Ok(S_OK)
}

/// GetRestrictedErrorInfo transfers and clears the current thread's error object.
pub(crate) fn get_restricted_error_info(
    context: &mut ServiceContext<'_>,
    output: u64,
) -> Outcome<i32> {
    if output == 0 {
        return Ok(E_POINTER);
    }
    write_object(context.memory, output, 0)?;
    let Some(data) = rt(context.state).restricted_errors.remove(&context.teb) else {
        return Ok(S_FALSE);
    };
    error_object(context, data, output)
}

/// SetRestrictedErrorInfo accepts only Xenora's system error objects.
pub(crate) fn set_restricted_error_info(
    context: &mut ServiceContext<'_>,
    object: u64,
) -> Outcome<i32> {
    let Some((kind, data)) = com_ext::object_data(context.state, object) else {
        return Ok(E_INVALIDARG);
    };
    if kind != Kind::RestrictedError {
        return Ok(RO_E_UNSUPPORTED_ERROR);
    }
    let Data::RestrictedError(data) = data else {
        return Ok(RO_E_UNSUPPORTED_ERROR);
    };
    rt(context.state)
        .restricted_errors
        .insert(context.teb, data);
    Ok(S_OK)
}

/// RoGetMatchingRestrictedErrorInfo returns the current thread object when its HRESULT matches.
pub(crate) fn ro_get_matching_restricted_error_info(
    context: &mut ServiceContext<'_>,
    error: i32,
    output: u64,
) -> Outcome<i32> {
    if output == 0 {
        return Ok(E_POINTER);
    }
    write_object(context.memory, output, 0)?;
    let Some(data) = rt(context.state)
        .restricted_errors
        .get(&context.teb)
        .cloned()
    else {
        return Ok(S_FALSE);
    };
    if data.error != error {
        return Ok(S_FALSE);
    }
    error_object(context, data, output)
}

/// Modern Windows enables error propagation; Xenora follows the Windows 8.1+ behavior.
pub(crate) fn is_error_propagation_enabled(_context: &mut ServiceContext<'_>) -> Outcome<u32> {
    Ok(1)
}

/// RoReportFailedDelegate validates the restricted error object. There is no global
/// error handler in Xenora, so after validation reporting has no observable payload.
pub(crate) fn ro_report_failed_delegate(
    context: &mut ServiceContext<'_>,
    _delegate: u64,
    restricted: u64,
) -> Outcome<i32> {
    match com_ext::object_data(context.state, restricted) {
        Some((Kind::RestrictedError, _)) => Ok(S_OK),
        Some(_) => Ok(RO_E_UNSUPPORTED_ERROR),
        None => Ok(E_INVALIDARG),
    }
}
