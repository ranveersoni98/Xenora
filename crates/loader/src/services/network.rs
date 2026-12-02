// SPDX-License-Identifier: GPL-3.0-or-later

//! Controlled loopback networking and IP Helper structure serialization.
//! Xenora has one software loopback adapter and no external route. Name
//! resolution therefore supports numeric IPv4 and localhost forms only.

use super::ServicesState;
use crate::cpu::ExitReason;
use crate::memory::{GuestMemory, MemoryError};
use crate::runtime::ServiceContext;
use std::collections::BTreeSet;
use std::net::Ipv6Addr;

const ERROR_SUCCESS: u32 = 0;
const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_INVALID_NAME: u32 = 123;
const ERROR_NOT_ENOUGH_MEMORY: u32 = 8;
const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_DEV_NOT_EXIST: u32 = 55;
const ERROR_NO_DATA: u32 = 232;
const ERROR_NOT_FOUND: u32 = 1168;
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
const ERROR_NOT_SUPPORTED: u32 = 50;
const WSAEINVAL: u32 = 10022;
const WSAHOST_NOT_FOUND: u32 = 11001;
const WSATYPE_NOT_FOUND: u32 = 10109;
const WSAEAFNOSUPPORT: u32 = 10047;
const STATUS_SUCCESS: u32 = 0;
const STATUS_INVALID_PARAMETER: u32 = 0xC000_000D;
const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
const LOOPBACK_INDEX: u32 = 1;
const LOOPBACK_LUID: u64 = ((IF_TYPE_SOFTWARE_LOOPBACK as u64) << 48) | LOOPBACK_INDEX as u64;
const LOOPBACK_GUID: [u8; 16] = [
    0x51, 0x37, 0x71, 0x58, 0x90, 0x74, 0x4e, 0x41, 0xa0, 0x58, 0x6c, 0x6f, 0x6f, 0x70, 0x00, 0x01,
];
const ADAPTER_SIZE: usize = 448;
const MIB_IFROW_SIZE: usize = 860;
const MIB_IFTABLE_SIZE: usize = 4 + MIB_IFROW_SIZE;
const IF_ADMIN_STATUS_UP: u32 = 1;
const IF_OPER_STATUS_OPERATIONAL: u32 = 5;
const IF_MAX_STRING_SIZE: usize = 256;
const LOOPBACK_NAME: &str = "loopback";
const LOOPBACK_ALIAS: &str = "Xenora loopback";
const LOOPBACK_DEVICE_NAME: &str = "\\DEVICE\\TCPIP_{58713751-7490-414E-A058-6C6F6F700001}";

fn fault(error: MemoryError) -> ExitReason {
    ExitReason::MemoryFault(error)
}
type Outcome<T> = Result<T, ExitReason>;

#[derive(Default)]
pub(crate) struct Network {
    heap: Option<u64>,
    allocations: BTreeSet<u64>,
}

fn network(state: &ServicesState) -> std::sync::MutexGuard<'_, Network> {
    state.network.lock().expect("network state")
}

fn allocate(state: &ServicesState, memory: &mut GuestMemory, bytes: usize) -> Option<u64> {
    let mut net = network(state);
    let heap = match net.heap.filter(|heap| memory.has_heap(*heap)) {
        Some(heap) => heap,
        None => {
            let heap = memory.create_private_heap(0)?;
            net.heap = Some(heap);
            heap
        }
    };
    let base = memory.map_heap_allocation(heap, bytes).ok()?;
    net.allocations.insert(base);
    Some(base)
}

fn free_allocation(state: &ServicesState, memory: &mut GuestMemory, base: u64) -> bool {
    let mut net = network(state);
    if !net.allocations.remove(&base) {
        return base == 0;
    }
    if let Some(heap) = net.heap.filter(|heap| memory.has_heap(*heap)) {
        memory.release_heap_allocation(heap, base);
    }
    true
}

fn write_wide(memory: &mut GuestMemory, address: u64, units: &[u16]) -> Outcome<()> {
    let mut bytes = Vec::with_capacity(2 * (units.len() + 1));
    for unit in units.iter().chain([0].iter()) {
        bytes.extend_from_slice(&unit.to_le_bytes())
    }
    memory.write_bytes(address, &bytes).map_err(fault)
}

fn write_narrow(memory: &mut GuestMemory, address: u64, bytes: &[u8]) -> Outcome<()> {
    let mut terminated = Vec::with_capacity(bytes.len() + 1);
    terminated.extend_from_slice(bytes);
    terminated.push(0);
    memory.write_bytes(address, &terminated).map_err(fault)
}

fn read_narrow(memory: &GuestMemory, address: u64, max: usize) -> Outcome<Vec<u8>> {
    if address == 0 {
        return Ok(Vec::new());
    }
    let mut bytes = Vec::new();
    for index in 0..max {
        let byte = memory.read_u8(address + index as u64).map_err(fault)?;
        if byte == 0 {
            return Ok(bytes);
        }
        bytes.push(byte);
    }
    Err(ExitReason::IllegalInstruction(0xfe))
}

fn read_wide(memory: &GuestMemory, address: u64, max: usize) -> Outcome<Vec<u16>> {
    if address == 0 {
        return Ok(Vec::new());
    }
    let mut units = Vec::new();
    for index in 0..max {
        let unit = memory.read_u16(address + 2 * index as u64).map_err(fault)?;
        if unit == 0 {
            return Ok(units);
        }
        units.push(unit);
    }
    Err(ExitReason::IllegalInstruction(0xfe))
}

fn parse_ipv4(units: &[u16]) -> Option<u32> {
    let text = String::from_utf16(units).ok()?;
    let mut parts = Vec::new();
    for part in text.split('.') {
        if part.is_empty() || part.len() > 3 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        parts.push(part.parse::<u8>().ok()?);
    }
    if parts.len() != 4 {
        return None;
    }
    Some(u32::from_be_bytes([parts[0], parts[1], parts[2], parts[3]]))
}

struct LegacyIpv4 {
    network: u32,
    terminator: usize,
}

fn ipv4_digit(unit: u16) -> bool {
    matches!(unit, 48..=57)
}

fn ipv4_hex_digit(unit: u16) -> bool {
    ipv4_digit(unit) || matches!(unit, 65..=70 | 97..=102)
}

fn scan_ipv4_number(units: &[u16], start: usize, strict: bool) -> Option<(u32, bool, usize)> {
    if !units.get(start).copied().is_some_and(ipv4_digit) {
        return None;
    }
    let mut end = start;
    let mut base = 10;
    if strict {
        while units.get(end).copied().is_some_and(ipv4_digit) {
            end += 1;
        }
        if end - start > 1 && units[start] == u16::from(b'0') {
            return None;
        }
    } else if units[start] == u16::from(b'0')
        && matches!(units.get(start + 1).copied(), Some(x) if x == u16::from(b'x') || x == u16::from(b'X'))
    {
        base = 16;
        end = start + 2;
        let digits = end;
        while units.get(end).copied().is_some_and(ipv4_hex_digit) {
            end += 1;
        }
        if end == digits {
            return None;
        }
    } else if units[start] == u16::from(b'0') {
        base = 8;
        while units
            .get(end)
            .is_some_and(|unit| matches!(*unit, x if x >= u16::from(b'0') && x <= u16::from(b'7')))
        {
            end += 1;
        }
    } else {
        while units.get(end).copied().is_some_and(ipv4_digit) {
            end += 1;
        }
    }

    let mut value = 0u32;
    let mut overflow = false;
    let digit_start = if base == 16 { start + 2 } else { start };
    for unit in &units[digit_start..end] {
        let digit = char::from_u32(u32::from(*unit))?.to_digit(base)?;
        let (scaled, scale_overflow) = value.overflowing_mul(base);
        let (added, add_overflow) = scaled.overflowing_add(digit);
        overflow |= scale_overflow || add_overflow;
        value = added;
    }
    Some((value, overflow, end))
}

fn parse_ipv4_legacy_prefix(units: &[u16], strict: bool) -> Option<LegacyIpv4> {
    let mut parts = Vec::new();
    let mut overflows = Vec::new();
    let mut at = 0;
    loop {
        if parts.len() == 4 {
            return None;
        }
        let (value, overflow, end) = scan_ipv4_number(units, at, strict)?;
        parts.push(value);
        overflows.push(overflow);
        at = end;
        if units.get(at) == Some(&u16::from(b'.')) {
            at += 1;
            continue;
        }
        break;
    }
    if parts.is_empty() {
        return None;
    }

    let exact = |index: usize| -> Option<u32> {
        if overflows[index] {
            None
        } else {
            Some(parts[index])
        }
    };
    let network = match parts.len() {
        4 => {
            let bytes: Option<Vec<u8>> = (0..4)
                .map(|index| u8::try_from(exact(index)?).ok())
                .collect();
            let bytes = bytes?;
            u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
        }
        3 => {
            let a = u8::try_from(exact(0)?).ok()?;
            let b = u8::try_from(exact(1)?).ok()?;
            let tail = u16::try_from(exact(2)?).ok()?;
            u32::from_be_bytes([a, b, (tail >> 8) as u8, tail as u8])
        }
        2 => {
            let a = u8::try_from(exact(0)?).ok()?;
            let tail = exact(1)?;
            if tail > 0x00ff_ffff {
                return None;
            }
            u32::from_be_bytes([a, (tail >> 16) as u8, (tail >> 8) as u8, tail as u8])
        }
        1 => exact(0)?,
        _ => return None,
    };
    Some(LegacyIpv4 {
        network,
        terminator: at,
    })
}

pub(super) fn parse_ipv4_legacy_exact(units: &[u16]) -> Option<[u8; 4]> {
    let parsed = parse_ipv4_legacy_prefix(units, false)?;
    (parsed.terminator == units.len()).then(|| parsed.network.to_be_bytes())
}

fn write_ipv4_network(memory: &mut GuestMemory, address: u64, network: u32) -> Outcome<()> {
    memory
        .write_u32(address, u32::from_le_bytes(network.to_be_bytes()))
        .map_err(fault)
}

fn parse_ipv4_ex_units(units: &[u16], strict: bool) -> Option<(u32, u16)> {
    let colon = units.iter().position(|unit| *unit == u16::from(b':'));
    let address_len = colon.unwrap_or(units.len());
    let parsed = parse_ipv4_legacy_prefix(units, strict)?;
    if parsed.terminator != address_len {
        return None;
    }
    let port = if let Some(colon) = colon {
        let digits = &units[colon + 1..];
        if digits.is_empty() || digits.len() > 5 || !digits.iter().copied().all(ipv4_digit) {
            return None;
        }
        let mut port = 0u32;
        for digit in digits {
            port = port * 10 + u32::from(*digit - u16::from(b'0'));
        }
        u16::try_from(port).ok()?
    } else {
        0
    };
    Some((parsed.network, port))
}

fn read_ipv4_bytes(memory: &GuestMemory, address: u64) -> Outcome<[u8; 4]> {
    let raw = memory.read_u32(address).map_err(fault)?;
    // in_addr stores the four bytes in network order in guest memory; read_u32
    // exposes them little-endian on x64, so convert through the raw bytes.
    Ok(raw.to_le_bytes())
}

fn ipv4_port_text(bytes: [u8; 4], port_host: u16) -> String {
    let mut text = format!("{}.{}.{}.{}", bytes[0], bytes[1], bytes[2], bytes[3]);
    if port_host != 0 {
        text.push_str(&format!(":{port_host}"));
    }
    text
}

fn ipv4_units(address: u32) -> Vec<u16> {
    address
        .to_be_bytes()
        .iter()
        .map(|b| b.to_string())
        .collect::<Vec<_>>()
        .join(".")
        .encode_utf16()
        .collect()
}

fn parse_ipv6_exact(units: &[u16]) -> Option<[u8; 16]> {
    let text = String::from_utf16(units).ok()?;
    text.parse::<Ipv6Addr>()
        .ok()
        .map(|address| address.octets())
}

fn hex_nibble(nibble: u8) -> u8 {
    match nibble {
        0..=9 => b'0' + nibble,
        _ => b'A' + nibble - 10,
    }
}

fn format_eui48(bytes: &[u8; 6]) -> [u8; 17] {
    let mut text = [0u8; 17];
    for (index, byte) in bytes.iter().enumerate() {
        let at = index * 3;
        text[at] = hex_nibble(byte >> 4);
        text[at + 1] = hex_nibble(byte & 0xf);
        if index != 5 {
            text[at + 2] = b'-';
        }
    }
    text
}

fn write_ethernet_text(
    memory: &mut GuestMemory,
    output: u64,
    text: &[u8; 17],
    wide: bool,
) -> Outcome<()> {
    if wide {
        for (index, byte) in text.iter().enumerate() {
            memory
                .write_u16(output + 2 * index as u64, u16::from(*byte))
                .map_err(fault)?;
        }
        memory.write_u16(output + 34, 0).map_err(fault)
    } else {
        memory.write_bytes(output, text).map_err(fault)?;
        memory.write_u8(output + 17, 0).map_err(fault)
    }
}

/// RtlEthernetAddressToStringA/W format an EUI-48 address in uppercase dash notation.
fn rtl_ethernet_address_to_string_impl(
    context: &mut ServiceContext<'_>,
    address: u64,
    output: u64,
    wide: u32,
) -> Outcome<u64> {
    let mut bytes = [0u8; 6];
    context
        .memory
        .read_bytes(address, &mut bytes)
        .map_err(fault)?;
    let text = format_eui48(&bytes);
    write_ethernet_text(context.memory, output, &text, wide != 0)?;
    Ok(output + if wide != 0 { 34 } else { 17 })
}

pub(crate) fn rtl_ethernet_address_to_string_a(
    context: &mut ServiceContext<'_>,
    address: u64,
    output: u64,
) -> Outcome<u64> {
    rtl_ethernet_address_to_string_impl(context, address, output, 0)
}

pub(crate) fn rtl_ethernet_address_to_string_w(
    context: &mut ServiceContext<'_>,
    address: u64,
    output: u64,
) -> Outcome<u64> {
    rtl_ethernet_address_to_string_impl(context, address, output, 1)
}

fn parse_eui48_units(units: &[u16]) -> Option<[u8; 6]> {
    if units.len() != 17 {
        return None;
    }
    let mut bytes = [0u8; 6];
    for (index, byte) in bytes.iter_mut().enumerate() {
        let at = index * 3;
        if index != 5 && units[at + 2] != u16::from(b'-') {
            return None;
        }
        let high = char::from_u32(u32::from(units[at]))?.to_digit(16)?;
        let low = char::from_u32(u32::from(units[at + 1]))?.to_digit(16)?;
        *byte = ((high << 4) | low) as u8;
    }
    Some(bytes)
}

/// RtlEthernetStringToAddressA/W parse the first complete dash-notation EUI-48 prefix.
fn rtl_ethernet_string_to_address_impl(
    context: &mut ServiceContext<'_>,
    text: u64,
    terminator: u64,
    address: u64,
    wide: u32,
) -> Outcome<u32> {
    if text == 0 || terminator == 0 || address == 0 {
        return Ok(STATUS_INVALID_PARAMETER);
    }
    let mut units = Vec::with_capacity(17);
    for index in 0..17u64 {
        let unit = if wide != 0 {
            context.memory.read_u16(text + 2 * index).map_err(fault)?
        } else {
            u16::from(context.memory.read_u8(text + index).map_err(fault)?)
        };
        if unit == 0 {
            context.memory.write_u64(terminator, text).map_err(fault)?;
            return Ok(STATUS_INVALID_PARAMETER);
        }
        units.push(unit);
    }
    let Some(bytes) = parse_eui48_units(&units) else {
        context.memory.write_u64(terminator, text).map_err(fault)?;
        return Ok(STATUS_INVALID_PARAMETER);
    };
    context.memory.write_bytes(address, &bytes).map_err(fault)?;
    let width = if wide != 0 { 2 } else { 1 };
    context
        .memory
        .write_u64(terminator, text + 17 * width)
        .map_err(fault)?;
    Ok(STATUS_SUCCESS)
}

pub(crate) fn rtl_ethernet_string_to_address_a(
    context: &mut ServiceContext<'_>,
    text: u64,
    terminator: u64,
    address: u64,
) -> Outcome<u32> {
    rtl_ethernet_string_to_address_impl(context, text, terminator, address, 0)
}

pub(crate) fn rtl_ethernet_string_to_address_w(
    context: &mut ServiceContext<'_>,
    text: u64,
    terminator: u64,
    address: u64,
) -> Outcome<u32> {
    rtl_ethernet_string_to_address_impl(context, text, terminator, address, 1)
}

fn ipv6_scoped_port_text(bytes: [u8; 16], scope: u32, port: u16) -> String {
    let address_text = format_ipv6_windows(bytes);
    let scope_host = u32::from_be(scope);
    let port_host = u16::from_be(port);
    let scoped = if scope_host == 0 {
        address_text
    } else {
        format!("{address_text}%{scope_host}")
    };
    if port_host == 0 {
        scoped
    } else {
        format!("[{scoped}]:{port_host}")
    }
}

fn narrow_units(bytes: &[u8]) -> Vec<u16> {
    bytes.iter().map(|byte| u16::from(*byte)).collect()
}

fn parse_ipv6_prefix(units: &[u16]) -> Option<([u8; 16], usize)> {
    let mut best = None;
    for len in 1..=units.len() {
        if let Some(bytes) = parse_ipv6_exact(&units[..len]) {
            best = Some((bytes, len));
        }
    }
    best
}

/// RtlIpv6AddressToStringW writes compressed IPv6 text and answers the terminator.
pub(crate) fn rtl_ipv6_address_to_string_w(
    context: &mut ServiceContext<'_>,
    address: u64,
    output: u64,
) -> Outcome<u64> {
    if address == 0 || output == 0 {
        return Err(fault(MemoryError::UnmappedAddress(address.max(output))));
    }
    let mut bytes = [0; 16];
    context
        .memory
        .read_bytes(address, &mut bytes)
        .map_err(fault)?;
    let units: Vec<u16> = format_ipv6_windows(bytes).encode_utf16().collect();
    write_wide(context.memory, output, &units)?;
    Ok(output + 2 * units.len() as u64)
}

pub(super) fn format_ipv6_windows(bytes: [u8; 16]) -> String {
    let segments: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|part| u16::from_be_bytes(*part))
        .collect();
    let embedded = u32::from_be_bytes(bytes[12..16].try_into().expect("IPv4 tail"));
    let ipv4_compatible = segments[..6].iter().all(|part| *part == 0) && embedded > 1;
    let ipv4_mapped = segments[..5].iter().all(|part| *part == 0) && segments[5] == 0xffff;
    let isatap = matches!(segments[4], 0 | 0x0200) && segments[5] == 0x5efe;
    let dotted = ipv4_compatible || ipv4_mapped || isatap;
    let hex_count = if dotted { 6 } else { 8 };
    let mut tokens: Vec<String> = segments[..hex_count]
        .iter()
        .map(|part| format!("{part:x}"))
        .collect();
    if dotted {
        tokens.push(format!(
            "{}.{}.{}.{}",
            bytes[12], bytes[13], bytes[14], bytes[15]
        ));
    }

    let mut best = (0usize, 0usize);
    let mut at = 0;
    while at < hex_count {
        if segments[at] != 0 {
            at += 1;
            continue;
        }
        let start = at;
        while at < hex_count && segments[at] == 0 {
            at += 1;
        }
        if at - start > best.1 - best.0 {
            best = (start, at);
        }
    }
    if best.1 - best.0 < 2 {
        return tokens.join(":");
    }
    let before = tokens[..best.0].join(":");
    let after = tokens[best.1..].join(":");
    match (before.is_empty(), after.is_empty()) {
        (true, true) => "::".to_string(),
        (true, false) => format!("::{after}"),
        (false, true) => format!("{before}::"),
        (false, false) => format!("{before}::{after}"),
    }
}

/// RtlIpv6StringToAddressW parses a complete numeric IPv6 string.
pub(crate) fn rtl_ipv6_string_to_address_w(
    context: &mut ServiceContext<'_>,
    input: u64,
    terminator: u64,
    address: u64,
) -> Outcome<u32> {
    if input == 0 || terminator == 0 || address == 0 {
        return Ok(STATUS_INVALID_PARAMETER);
    }
    let units = read_wide(context.memory, input, 46)?;
    let Some((bytes, consumed)) = parse_ipv6_prefix(&units) else {
        context.memory.write_u64(terminator, input).map_err(fault)?;
        return Ok(STATUS_INVALID_PARAMETER);
    };
    let end = input + 2 * consumed as u64;
    context.memory.write_u64(terminator, end).map_err(fault)?;
    context.memory.write_bytes(address, &bytes).map_err(fault)?;
    Ok(STATUS_SUCCESS)
}

fn parse_ipv6_ex(units: &[u16]) -> Option<([u8; 16], u32, u16)> {
    let text = String::from_utf16(units).ok()?;
    let (inner, port) = if let Some(rest) = text.strip_prefix('[') {
        let close = rest.find(']')?;
        let inner = &rest[..close];
        let tail = &rest[close + 1..];
        let port = if tail.is_empty() {
            0
        } else {
            let port = tail.strip_prefix(':')?;
            if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            port.parse().ok()?
        };
        (inner, port)
    } else {
        (text.as_str(), 0)
    };
    let (address_text, scope) = if let Some((address, scope)) = inner.split_once('%') {
        if scope.is_empty() || !scope.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        (address, scope.parse::<u32>().ok()?)
    } else {
        (inner, 0)
    };
    let address = address_text.parse::<Ipv6Addr>().ok()?.octets();
    Some((address, scope, port))
}

/// RtlIpv6StringToAddressExW parses numeric IPv6 text with optional numeric
/// scope and bracketed port suffix.
pub(crate) fn rtl_ipv6_string_to_address_ex_w(
    context: &mut ServiceContext<'_>,
    input: u64,
    address: u64,
    scope: u64,
    port: u64,
) -> Outcome<u32> {
    if input == 0 || address == 0 || scope == 0 || port == 0 {
        return Ok(STATUS_INVALID_PARAMETER);
    }
    let units = read_wide(context.memory, input, 74)?;
    let Some((address_bytes, scope_value, port_value)) = parse_ipv6_ex(&units) else {
        return Ok(STATUS_INVALID_PARAMETER);
    };
    context
        .memory
        .write_bytes(address, &address_bytes)
        .map_err(fault)?;
    context
        .memory
        .write_u32(scope, scope_value.to_be())
        .map_err(fault)?;
    context
        .memory
        .write_u16(port, port_value.to_be())
        .map_err(fault)?;
    Ok(STATUS_SUCCESS)
}

/// RtlIpv6AddressToStringExW formats a numeric IPv6 address with optional scope and port.
pub(crate) fn rtl_ipv6_address_to_string_ex_w(
    context: &mut ServiceContext<'_>,
    address: u64,
    scope: u32,
    port: u32,
    output: u64,
    length: u64,
) -> Outcome<u32> {
    if address == 0 || output == 0 || length == 0 {
        return Ok(STATUS_INVALID_PARAMETER);
    }
    let mut bytes = [0; 16];
    context
        .memory
        .read_bytes(address, &mut bytes)
        .map_err(fault)?;
    let text = ipv6_scoped_port_text(bytes, scope, port as u16);
    let units: Vec<_> = text.encode_utf16().collect();
    let required = units.len() as u32 + 1;
    let capacity = context.memory.read_u32(length).map_err(fault)?;
    if capacity < required {
        context.memory.write_u32(length, required).map_err(fault)?;
        return Ok(STATUS_INVALID_PARAMETER);
    }
    write_wide(context.memory, output, &units)?;
    context.memory.write_u32(length, required).map_err(fault)?;
    Ok(STATUS_SUCCESS)
}

/// RtlIpv6AddressToStringA writes ANSI compressed IPv6 text and answers the terminator.
pub(crate) fn rtl_ipv6_address_to_string_a(
    context: &mut ServiceContext<'_>,
    address: u64,
    output: u64,
) -> Outcome<u64> {
    if address == 0 || output == 0 {
        return Err(fault(MemoryError::UnmappedAddress(address.max(output))));
    }
    let mut bytes = [0; 16];
    context
        .memory
        .read_bytes(address, &mut bytes)
        .map_err(fault)?;
    let text = format_ipv6_windows(bytes);
    write_narrow(context.memory, output, text.as_bytes())?;
    Ok(output + text.len() as u64)
}

/// RtlIpv6AddressToStringExA formats ANSI IPv6 text with optional scope and port.
pub(crate) fn rtl_ipv6_address_to_string_ex_a(
    context: &mut ServiceContext<'_>,
    address: u64,
    scope: u32,
    port: u32,
    output: u64,
    length: u64,
) -> Outcome<u32> {
    if address == 0 || output == 0 || length == 0 {
        return Ok(STATUS_INVALID_PARAMETER);
    }
    let mut bytes = [0; 16];
    context
        .memory
        .read_bytes(address, &mut bytes)
        .map_err(fault)?;
    let text = ipv6_scoped_port_text(bytes, scope, port as u16);
    let required = text.len() as u32 + 1;
    let capacity = context.memory.read_u32(length).map_err(fault)?;
    if capacity < required {
        context.memory.write_u32(length, required).map_err(fault)?;
        return Ok(STATUS_INVALID_PARAMETER);
    }
    write_narrow(context.memory, output, text.as_bytes())?;
    context.memory.write_u32(length, required).map_err(fault)?;
    Ok(STATUS_SUCCESS)
}

/// RtlIpv6StringToAddressA parses a complete numeric ANSI IPv6 string.
pub(crate) fn rtl_ipv6_string_to_address_a(
    context: &mut ServiceContext<'_>,
    input: u64,
    terminator: u64,
    address: u64,
) -> Outcome<u32> {
    if input == 0 || terminator == 0 || address == 0 {
        return Ok(STATUS_INVALID_PARAMETER);
    }
    let bytes = read_narrow(context.memory, input, 46)?;
    let units = narrow_units(&bytes);
    let Some((address_bytes, consumed)) = parse_ipv6_prefix(&units) else {
        context.memory.write_u64(terminator, input).map_err(fault)?;
        return Ok(STATUS_INVALID_PARAMETER);
    };
    let end = input + consumed as u64;
    context.memory.write_u64(terminator, end).map_err(fault)?;
    context
        .memory
        .write_bytes(address, &address_bytes)
        .map_err(fault)?;
    Ok(STATUS_SUCCESS)
}

/// RtlIpv6StringToAddressExA parses ANSI IPv6 text with optional numeric scope and port.
pub(crate) fn rtl_ipv6_string_to_address_ex_a(
    context: &mut ServiceContext<'_>,
    input: u64,
    address: u64,
    scope: u64,
    port: u64,
) -> Outcome<u32> {
    if input == 0 || address == 0 || scope == 0 || port == 0 {
        return Ok(STATUS_INVALID_PARAMETER);
    }
    let bytes = read_narrow(context.memory, input, 74)?;
    let units = narrow_units(&bytes);
    let Some((address_bytes, scope_value, port_value)) = parse_ipv6_ex(&units) else {
        return Ok(STATUS_INVALID_PARAMETER);
    };
    context
        .memory
        .write_bytes(address, &address_bytes)
        .map_err(fault)?;
    context
        .memory
        .write_u32(scope, scope_value.to_be())
        .map_err(fault)?;
    context
        .memory
        .write_u16(port, port_value.to_be())
        .map_err(fault)?;
    Ok(STATUS_SUCCESS)
}

/// RtlIpv4AddressToStringExW formats dotted IPv4 with an optional network-order port.
pub(crate) fn rtl_ipv4_address_to_string_ex_w(
    context: &mut ServiceContext<'_>,
    address: u64,
    port: u32,
    output: u64,
    length: u64,
) -> Outcome<u32> {
    if address == 0 || output == 0 || length == 0 {
        return Ok(STATUS_INVALID_PARAMETER);
    }
    let bytes = read_ipv4_bytes(context.memory, address)?;
    let text = ipv4_port_text(bytes, u16::from_be(port as u16));
    let units: Vec<_> = text.encode_utf16().collect();
    let required = units.len() as u32 + 1;
    let capacity = context.memory.read_u32(length).map_err(fault)?;
    if capacity < required {
        context.memory.write_u32(length, required).map_err(fault)?;
        return Ok(STATUS_INVALID_PARAMETER);
    }
    write_wide(context.memory, output, &units)?;
    context.memory.write_u32(length, required).map_err(fault)?;
    Ok(STATUS_SUCCESS)
}

/// RtlIpv4AddressToStringW writes dotted decimal and answers the terminator address.
pub(crate) fn rtl_ipv4_address_to_string_w(
    context: &mut ServiceContext<'_>,
    address: u64,
    output: u64,
) -> Outcome<u64> {
    if address == 0 || output == 0 {
        return Ok(0);
    }
    let bytes = read_ipv4_bytes(context.memory, address)?;
    let text = ipv4_port_text(bytes, 0);
    let units: Vec<_> = text.encode_utf16().collect();
    write_wide(context.memory, output, &units)?;
    Ok(output + 2 * units.len() as u64)
}

/// RtlIpv4StringToAddressW parses a legacy IPv4 prefix and reports its terminator.
pub(crate) fn rtl_ipv4_string_to_address_w(
    context: &mut ServiceContext<'_>,
    text: u64,
    strict: u32,
    terminator: u64,
    address: u64,
) -> Outcome<u32> {
    if text == 0 || terminator == 0 || address == 0 {
        return Ok(STATUS_INVALID_PARAMETER);
    }
    let units = read_wide(context.memory, text, 64)?;
    let Some(parsed) = parse_ipv4_legacy_prefix(&units, strict != 0) else {
        context.memory.write_u64(terminator, text).map_err(fault)?;
        return Ok(STATUS_INVALID_PARAMETER);
    };
    context
        .memory
        .write_u64(terminator, text + 2 * parsed.terminator as u64)
        .map_err(fault)?;
    write_ipv4_network(context.memory, address, parsed.network)?;
    Ok(STATUS_SUCCESS)
}

/// RtlIpv4AddressToStringA writes ANSI dotted decimal and answers the terminator address.
pub(crate) fn rtl_ipv4_address_to_string_a(
    context: &mut ServiceContext<'_>,
    address: u64,
    output: u64,
) -> Outcome<u64> {
    if address == 0 || output == 0 {
        return Ok(0);
    }
    let bytes = read_ipv4_bytes(context.memory, address)?;
    let text = ipv4_port_text(bytes, 0);
    write_narrow(context.memory, output, text.as_bytes())?;
    Ok(output + text.len() as u64)
}

/// RtlIpv4AddressToStringExA formats ANSI dotted IPv4 with an optional network-order port.
pub(crate) fn rtl_ipv4_address_to_string_ex_a(
    context: &mut ServiceContext<'_>,
    address: u64,
    port: u32,
    output: u64,
    length: u64,
) -> Outcome<u32> {
    if address == 0 || output == 0 || length == 0 {
        return Ok(STATUS_INVALID_PARAMETER);
    }
    let bytes = read_ipv4_bytes(context.memory, address)?;
    let text = ipv4_port_text(bytes, u16::from_be(port as u16));
    let required = text.len() as u32 + 1;
    let capacity = context.memory.read_u32(length).map_err(fault)?;
    if capacity < required {
        context.memory.write_u32(length, required).map_err(fault)?;
        return Ok(STATUS_INVALID_PARAMETER);
    }
    write_narrow(context.memory, output, text.as_bytes())?;
    context.memory.write_u32(length, required).map_err(fault)?;
    Ok(STATUS_SUCCESS)
}

/// RtlIpv4StringToAddressA parses a legacy ANSI IPv4 prefix and reports its terminator.
pub(crate) fn rtl_ipv4_string_to_address_a(
    context: &mut ServiceContext<'_>,
    text: u64,
    strict: u32,
    terminator: u64,
    address: u64,
) -> Outcome<u32> {
    if text == 0 || terminator == 0 || address == 0 {
        return Ok(STATUS_INVALID_PARAMETER);
    }
    let bytes = read_narrow(context.memory, text, 64)?;
    let units: Vec<u16> = bytes.iter().map(|byte| u16::from(*byte)).collect();
    let Some(parsed) = parse_ipv4_legacy_prefix(&units, strict != 0) else {
        context.memory.write_u64(terminator, text).map_err(fault)?;
        return Ok(STATUS_INVALID_PARAMETER);
    };
    context
        .memory
        .write_u64(terminator, text + parsed.terminator as u64)
        .map_err(fault)?;
    write_ipv4_network(context.memory, address, parsed.network)?;
    Ok(STATUS_SUCCESS)
}

/// RtlIpv4StringToAddressExA parses ANSI IPv4 plus an optional port.
pub(crate) fn rtl_ipv4_string_to_address_ex_a(
    context: &mut ServiceContext<'_>,
    text: u64,
    strict: u32,
    address: u64,
    port: u64,
) -> Outcome<u32> {
    if text == 0 || address == 0 || port == 0 {
        return Ok(STATUS_INVALID_PARAMETER);
    }
    let bytes = read_narrow(context.memory, text, 64)?;
    let units: Vec<u16> = bytes.iter().map(|byte| u16::from(*byte)).collect();
    let Some((network, port_number)) = parse_ipv4_ex_units(&units, strict != 0) else {
        return Ok(STATUS_INVALID_PARAMETER);
    };
    write_ipv4_network(context.memory, address, network)?;
    context
        .memory
        .write_u16(port, port_number.to_be())
        .map_err(fault)?;
    Ok(STATUS_SUCCESS)
}

/// RtlIpv4StringToAddressExW parses dotted IPv4 plus an optional port.
pub(crate) fn rtl_ipv4_string_to_address_ex_w(
    context: &mut ServiceContext<'_>,
    text: u64,
    strict: u32,
    address: u64,
    port: u64,
) -> Outcome<u32> {
    if text == 0 || address == 0 || port == 0 {
        return Ok(STATUS_INVALID_PARAMETER);
    }
    let units = read_wide(context.memory, text, 64)?;
    let Some((network, port_number)) = parse_ipv4_ex_units(&units, strict != 0) else {
        return Ok(STATUS_INVALID_PARAMETER);
    };
    write_ipv4_network(context.memory, address, network)?;
    context
        .memory
        .write_u16(port, port_number.to_be())
        .map_err(fault)?;
    Ok(STATUS_SUCCESS)
}

/// ConvertInterfaceIndexToLuid builds the documented bit layout for the loopback interface.
pub(crate) fn convert_interface_index_to_luid(
    context: &mut ServiceContext<'_>,
    index: u32,
    luid: u64,
) -> Outcome<u32> {
    if luid == 0 {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    if index != LOOPBACK_INDEX {
        return Ok(ERROR_FILE_NOT_FOUND);
    }
    context
        .memory
        .write_u64(luid, LOOPBACK_LUID)
        .map_err(fault)?;
    Ok(ERROR_SUCCESS)
}

/// ConvertInterfaceLuidToGuid returns Xenora's stable synthetic loopback interface GUID.
pub(crate) fn convert_interface_luid_to_guid(
    context: &mut ServiceContext<'_>,
    luid: u64,
    guid_out: u64,
) -> Outcome<u32> {
    if luid == 0 || guid_out == 0 {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    if context.memory.read_u64(luid).map_err(fault)? != LOOPBACK_LUID {
        return Ok(ERROR_FILE_NOT_FOUND);
    }
    context
        .memory
        .write_bytes(guid_out, &LOOPBACK_GUID)
        .map_err(fault)?;
    Ok(ERROR_SUCCESS)
}

/// ConvertInterfaceLuidToIndex reverses the loopback LUID conversion.
pub(crate) fn convert_interface_luid_to_index(
    context: &mut ServiceContext<'_>,
    luid: u64,
    index_out: u64,
) -> Outcome<u32> {
    if luid == 0 || index_out == 0 {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    if context.memory.read_u64(luid).map_err(fault)? != LOOPBACK_LUID {
        context.memory.write_u32(index_out, 0).map_err(fault)?;
        return Ok(ERROR_INVALID_PARAMETER);
    }
    context
        .memory
        .write_u32(index_out, LOOPBACK_INDEX)
        .map_err(fault)?;
    Ok(ERROR_SUCCESS)
}

/// ConvertInterfaceLuidToNameW writes Xenora's loopback interface name as UTF-16.
pub(crate) fn convert_interface_luid_to_name_w(
    context: &mut ServiceContext<'_>,
    luid: u64,
    name: u64,
    length: u64,
) -> Outcome<u32> {
    if luid == 0 || name == 0 {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    if context.memory.read_u64(luid).map_err(fault)? != LOOPBACK_LUID {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    let units: Vec<_> = LOOPBACK_NAME.encode_utf16().collect();
    if length <= units.len() as u64 {
        return Ok(ERROR_NOT_ENOUGH_MEMORY);
    }
    write_wide(context.memory, name, &units)?;
    Ok(ERROR_SUCCESS)
}

/// ConvertInterfaceLuidToNameA writes Xenora's ASCII loopback interface name.
pub(crate) fn convert_interface_luid_to_name_a(
    context: &mut ServiceContext<'_>,
    luid: u64,
    name: u64,
    length: u64,
) -> Outcome<u32> {
    if luid == 0 || name == 0 {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    if context.memory.read_u64(luid).map_err(fault)? != LOOPBACK_LUID {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    if length <= LOOPBACK_NAME.len() as u64 {
        return Ok(ERROR_NOT_ENOUGH_MEMORY);
    }
    let mut bytes = LOOPBACK_NAME.as_bytes().to_vec();
    bytes.push(0);
    context.memory.write_bytes(name, &bytes).map_err(fault)?;
    Ok(ERROR_SUCCESS)
}

/// ConvertInterfaceNameToLuidW resolves Xenora's exact loopback interface name.
pub(crate) fn convert_interface_name_to_luid_w(
    context: &mut ServiceContext<'_>,
    name: u64,
    luid_out: u64,
) -> Outcome<u32> {
    if luid_out == 0 {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    if name == 0 {
        return Ok(ERROR_INVALID_NAME);
    }
    let mut units = Vec::new();
    let mut terminated = false;
    for index in 0..=IF_MAX_STRING_SIZE {
        let unit = context
            .memory
            .read_u16(name + 2 * index as u64)
            .map_err(fault)?;
        if unit == 0 {
            terminated = true;
            break;
        }
        units.push(unit);
    }
    if !terminated || units.len() > IF_MAX_STRING_SIZE {
        return Ok(ERROR_INVALID_NAME);
    }
    if String::from_utf16(&units).ok().as_deref() != Some(LOOPBACK_NAME) {
        return Ok(ERROR_INVALID_NAME);
    }
    context
        .memory
        .write_u64(luid_out, LOOPBACK_LUID)
        .map_err(fault)?;
    Ok(ERROR_SUCCESS)
}

/// ConvertInterfaceNameToLuidA resolves Xenora's exact ASCII loopback interface name.
pub(crate) fn convert_interface_name_to_luid_a(
    context: &mut ServiceContext<'_>,
    name: u64,
    luid_out: u64,
) -> Outcome<u32> {
    if luid_out == 0 {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    if name == 0 {
        return Ok(ERROR_INVALID_NAME);
    }
    let mut bytes = Vec::new();
    let mut terminated = false;
    for index in 0..=IF_MAX_STRING_SIZE {
        let byte = context.memory.read_u8(name + index as u64).map_err(fault)?;
        if byte == 0 {
            terminated = true;
            break;
        }
        bytes.push(byte);
    }
    if !terminated || bytes.len() > IF_MAX_STRING_SIZE || bytes != LOOPBACK_NAME.as_bytes() {
        return Ok(ERROR_INVALID_NAME);
    }
    context
        .memory
        .write_u64(luid_out, LOOPBACK_LUID)
        .map_err(fault)?;
    Ok(ERROR_SUCCESS)
}

/// ConvertInterfaceLuidToAlias writes Xenora's loopback interface alias as UTF-16.
pub(crate) fn convert_interface_luid_to_alias(
    context: &mut ServiceContext<'_>,
    luid: u64,
    alias: u64,
    length: u64,
) -> Outcome<u32> {
    if luid == 0 || alias == 0 {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    if context.memory.read_u64(luid).map_err(fault)? != LOOPBACK_LUID {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    let units: Vec<_> = LOOPBACK_ALIAS.encode_utf16().collect();
    if length <= units.len() as u64 {
        return Ok(ERROR_NOT_ENOUGH_MEMORY);
    }
    write_wide(context.memory, alias, &units)?;
    Ok(ERROR_SUCCESS)
}

/// ConvertInterfaceAliasToLuid resolves Xenora's exact loopback interface alias.
pub(crate) fn convert_interface_alias_to_luid(
    context: &mut ServiceContext<'_>,
    alias: u64,
    luid_out: u64,
) -> Outcome<u32> {
    if luid_out == 0 {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    if alias == 0 {
        context.memory.write_u64(luid_out, 0).map_err(fault)?;
        return Ok(ERROR_INVALID_PARAMETER);
    }
    let mut units = Vec::new();
    let mut terminated = false;
    for index in 0..=IF_MAX_STRING_SIZE {
        let unit = context
            .memory
            .read_u16(alias + 2 * index as u64)
            .map_err(fault)?;
        if unit == 0 {
            terminated = true;
            break;
        }
        units.push(unit);
    }
    if !terminated || String::from_utf16(&units).ok().as_deref() != Some(LOOPBACK_ALIAS) {
        context.memory.write_u64(luid_out, 0).map_err(fault)?;
        return Ok(ERROR_INVALID_PARAMETER);
    }
    context
        .memory
        .write_u64(luid_out, LOOPBACK_LUID)
        .map_err(fault)?;
    Ok(ERROR_SUCCESS)
}

/// if_indextoname writes the RFC 2553 ANSI loopback interface name.
pub(crate) fn if_indextoname(
    context: &mut ServiceContext<'_>,
    index: u32,
    name: u64,
) -> Outcome<u64> {
    if index != LOOPBACK_INDEX || name == 0 {
        return Ok(0);
    }
    let mut bytes = LOOPBACK_NAME.as_bytes().to_vec();
    bytes.push(0);
    context.memory.write_bytes(name, &bytes).map_err(fault)?;
    Ok(name)
}

/// if_nametoindex resolves the RFC 2553 ANSI loopback interface name.
pub(crate) fn if_nametoindex(context: &mut ServiceContext<'_>, name: u64) -> Outcome<u32> {
    if name == 0 {
        return Ok(0);
    }
    let mut bytes = Vec::new();
    let mut terminated = false;
    for index in 0..=IF_MAX_STRING_SIZE {
        let byte = context.memory.read_u8(name + index as u64).map_err(fault)?;
        if byte == 0 {
            terminated = true;
            break;
        }
        bytes.push(byte);
    }
    if !terminated || bytes != LOOPBACK_NAME.as_bytes() {
        return Ok(0);
    }
    Ok(LOOPBACK_INDEX)
}

/// ConvertLengthToIpv4Mask converts a prefix length to the API's network-order mask value.
pub(crate) fn convert_length_to_ipv4_mask(
    context: &mut ServiceContext<'_>,
    length: u32,
    mask_out: u64,
) -> Outcome<u32> {
    if mask_out == 0 {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    if length > 32 {
        context
            .memory
            .write_u32(mask_out, u32::MAX)
            .map_err(fault)?;
        return Ok(ERROR_INVALID_PARAMETER);
    }
    let host = if length == 0 {
        0
    } else {
        u32::MAX << (32 - length)
    };
    context
        .memory
        .write_u32(mask_out, host.swap_bytes())
        .map_err(fault)?;
    Ok(ERROR_SUCCESS)
}

/// ConvertIpv4MaskToLength validates a contiguous network-order mask.
pub(crate) fn convert_ipv4_mask_to_length(
    context: &mut ServiceContext<'_>,
    mask: u32,
    length_out: u64,
) -> Outcome<u32> {
    if length_out == 0 {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    let host = mask.swap_bytes();
    let contiguous = host == 0 || (host | host.wrapping_sub(1)) == u32::MAX;
    if !contiguous {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    context
        .memory
        .write_bytes(length_out, &[host.count_ones() as u8])
        .map_err(fault)?;
    Ok(ERROR_SUCCESS)
}

/// ConvertInterfaceGuidToLuid reverses the stable loopback GUID conversion.
pub(crate) fn convert_interface_guid_to_luid(
    context: &mut ServiceContext<'_>,
    guid: u64,
    luid_out: u64,
) -> Outcome<u32> {
    if guid == 0 || luid_out == 0 {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    let mut bytes = [0; 16];
    context.memory.read_bytes(guid, &mut bytes).map_err(fault)?;
    if bytes != LOOPBACK_GUID {
        context.memory.write_u64(luid_out, 0).map_err(fault)?;
        return Ok(ERROR_INVALID_PARAMETER);
    }
    context
        .memory
        .write_u64(luid_out, LOOPBACK_LUID)
        .map_err(fault)?;
    Ok(ERROR_SUCCESS)
}

/// GetIpAddrTable serializes the one loopback IPv4 row.
/// GetIpNetTable honestly reports an empty ARP/neighbor table on the loopback-only machine.
pub(crate) fn get_ip_net_table(
    context: &mut ServiceContext<'_>,
    table: u64,
    size: u64,
    _sort: u32,
) -> Outcome<u32> {
    if size == 0 {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    let capacity = context.memory.read_u32(size).map_err(fault)?;
    const REQUIRED: u32 = 4;
    if table == 0 || capacity < REQUIRED {
        context.memory.write_u32(size, REQUIRED).map_err(fault)?;
        return Ok(ERROR_INSUFFICIENT_BUFFER);
    }
    context.memory.write_u32(table, 0).map_err(fault)?;
    Ok(ERROR_NO_DATA)
}

pub(crate) fn get_ip_addr_table(
    context: &mut ServiceContext<'_>,
    table: u64,
    size: u64,
    sorted: u32,
) -> Outcome<u32> {
    let _ = sorted;
    if size == 0 {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    let required = 4 + 24;
    if table == 0 || context.memory.read_u32(size).map_err(fault)? < required as u32 {
        context
            .memory
            .write_u32(size, required as u32)
            .map_err(fault)?;
        return Ok(ERROR_INSUFFICIENT_BUFFER);
    }
    let mut image = vec![0u8; required];
    image[..4].copy_from_slice(&1u32.to_le_bytes());
    // addr, index, mask, broadcast, reassembly size, type, padding.
    image[4..8].copy_from_slice(&[127, 0, 0, 1]);
    image[8..12].copy_from_slice(&LOOPBACK_INDEX.to_le_bytes());
    image[12..16].copy_from_slice(&[255, 0, 0, 0]);
    image[20..24].copy_from_slice(&0xffffu32.to_le_bytes());
    image[24..26].copy_from_slice(&4u16.to_le_bytes()); // MIB_IPADDR_PRIMARY
    // Rows begin immediately after the count; repack at offset 4 correctly.
    let mut packed = vec![0u8; required];
    packed[..4].copy_from_slice(&1u32.to_le_bytes());
    packed[4..8].copy_from_slice(&[127, 0, 0, 1]);
    packed[8..12].copy_from_slice(&LOOPBACK_INDEX.to_le_bytes());
    packed[12..16].copy_from_slice(&[255, 0, 0, 0]);
    packed[20..24].copy_from_slice(&0xffffu32.to_le_bytes());
    packed[26..28].copy_from_slice(&1u16.to_le_bytes()); // MIB_IPADDR_PRIMARY
    context
        .memory
        .write_bytes(table, &packed[..required])
        .map_err(fault)?;
    Ok(ERROR_SUCCESS)
}

fn loopback_if_row() -> Vec<u8> {
    let mut row = vec![0u8; MIB_IFROW_SIZE];
    let name = LOOPBACK_DEVICE_NAME;
    for (index, unit) in name.encode_utf16().enumerate() {
        row[2 * index..2 * index + 2].copy_from_slice(&unit.to_le_bytes());
    }
    let put32 = |row: &mut [u8], offset: usize, value: u32| {
        row[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    };
    put32(&mut row, 512, LOOPBACK_INDEX);
    put32(&mut row, 516, IF_TYPE_SOFTWARE_LOOPBACK);
    put32(&mut row, 520, 65_535);
    // Speed and physical address are not meaningful for the synthetic adapter.
    put32(&mut row, 540, IF_ADMIN_STATUS_UP);
    put32(&mut row, 544, IF_OPER_STATUS_OPERATIONAL);
    let description = LOOPBACK_ALIAS.as_bytes();
    put32(&mut row, 600, description.len() as u32);
    row[604..604 + description.len()].copy_from_slice(description);
    row
}

/// InitializeUnicastIpAddressEntry writes the documented default MIB row.
pub(crate) fn initialize_unicast_ip_address_entry(
    context: &mut ServiceContext<'_>,
    row: u64,
) -> Outcome<()> {
    // x64 MIB_UNICASTIPADDRESS_ROW is 80 bytes: SOCKADDR_INET occupies 28,
    // padding precedes the eight-byte interface LUID, and the creation timestamp
    // finishes at offset 79.
    let mut bytes = [0u8; 80];
    bytes[44..48].copy_from_slice(&16u32.to_le_bytes()); // IpPrefixOriginUnchanged
    bytes[48..52].copy_from_slice(&16u32.to_le_bytes()); // IpSuffixOriginUnchanged
    bytes[52..56].copy_from_slice(&u32::MAX.to_le_bytes()); // infinite valid lifetime
    bytes[56..60].copy_from_slice(&u32::MAX.to_le_bytes()); // infinite preferred lifetime
    bytes[60] = 0xff; // illegal prefix-length sentinel
    context.memory.write_bytes(row, &bytes).map_err(fault)
}

fn valid_guid_text(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() != 38 || bytes[0] != b'{' || bytes[37] != b'}' {
        return false;
    }
    for (index, byte) in bytes[1..37].iter().enumerate() {
        let hyphen = matches!(index, 8 | 13 | 18 | 23);
        if hyphen {
            if *byte != b'-' {
                return false;
            }
        } else if !byte.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

fn read_bounded_wide_text(
    memory: &GuestMemory,
    address: u64,
    maximum: usize,
) -> Outcome<Option<String>> {
    let mut units = Vec::new();
    for index in 0..maximum {
        let unit = memory.read_u16(address + 2 * index as u64).map_err(fault)?;
        if unit == 0 {
            return Ok(String::from_utf16(&units).ok());
        }
        units.push(unit);
    }
    Ok(None)
}

/// GetAdapterIndex resolves the canonical device name of Xenora's one loopback adapter.
pub(crate) fn get_adapter_index(
    context: &mut ServiceContext<'_>,
    name: u64,
    index_out: u64,
) -> Outcome<u32> {
    if name == 0 || index_out == 0 {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    let Some(text) = read_bounded_wide_text(context.memory, name, 128)? else {
        return Ok(ERROR_INVALID_PARAMETER);
    };
    let prefix = r"\DEVICE\TCPIP_";
    if !text.starts_with(prefix) {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    let guid = &text[prefix.len()..];
    if !valid_guid_text(guid) {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    if !text.eq_ignore_ascii_case(LOOPBACK_DEVICE_NAME) {
        return Ok(ERROR_DEV_NOT_EXIST);
    }
    context
        .memory
        .write_u32(index_out, LOOPBACK_INDEX)
        .map_err(fault)?;
    Ok(ERROR_SUCCESS)
}

/// GetFriendlyIfIndex returns the backward-compatible lower 24 interface-index bits.
pub(crate) fn get_friendly_if_index(_context: &mut ServiceContext<'_>, index: u32) -> Outcome<u32> {
    Ok(index & 0x00ff_ffff)
}

/// GetNumberOfInterfaces reports Xenora's one loopback interface.
pub(crate) fn get_number_of_interfaces(
    context: &mut ServiceContext<'_>,
    count: u64,
) -> Outcome<u32> {
    if count == 0 {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    context.memory.write_u32(count, 1).map_err(fault)?;
    Ok(ERROR_SUCCESS)
}

fn loopback_route_result(
    out: u64,
    matches: bool,
    context: &mut ServiceContext<'_>,
) -> Outcome<u32> {
    if out == 0 {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    if !matches {
        return Ok(ERROR_NOT_FOUND);
    }
    context
        .memory
        .write_u32(out, LOOPBACK_INDEX)
        .map_err(fault)?;
    Ok(ERROR_SUCCESS)
}

/// GetBestInterface selects the only IPv4 route existing in Xenora: exact loopback.
pub(crate) fn get_best_interface(
    context: &mut ServiceContext<'_>,
    destination: u32,
    out: u64,
) -> Outcome<u32> {
    let loopback = destination == u32::from_le_bytes([127, 0, 0, 1]);
    loopback_route_result(out, loopback, context)
}

/// GetBestInterfaceEx selects the loopback interface for exact IPv4/IPv6 loopback destinations.
pub(crate) fn get_best_interface_ex(
    context: &mut ServiceContext<'_>,
    destination: u64,
    out: u64,
) -> Outcome<u32> {
    if destination == 0 {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    let family = context.memory.read_u16(destination).map_err(fault)?;
    let matches = match family {
        2 => {
            let mut bytes = [0; 4];
            context
                .memory
                .read_bytes(destination + 4, &mut bytes)
                .map_err(fault)?;
            bytes == [127, 0, 0, 1]
        }
        23 => {
            let mut bytes = [0; 16];
            context
                .memory
                .read_bytes(destination + 8, &mut bytes)
                .map_err(fault)?;
            bytes == Ipv6Addr::LOCALHOST.octets()
        }
        _ => return Ok(ERROR_INVALID_PARAMETER),
    };
    loopback_route_result(out, matches, context)
}

/// GetIfTable serializes the one-row MIB-II interface table.
pub(crate) fn get_if_table(
    context: &mut ServiceContext<'_>,
    table: u64,
    size: u64,
    sorted: u32,
) -> Outcome<u32> {
    let _ = sorted;
    if size == 0 {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    let required = MIB_IFTABLE_SIZE as u32;
    if table == 0 || context.memory.read_u32(size).map_err(fault)? < required {
        context.memory.write_u32(size, required).map_err(fault)?;
        return Ok(ERROR_INSUFFICIENT_BUFFER);
    }
    let mut image = vec![0u8; MIB_IFTABLE_SIZE];
    image[..4].copy_from_slice(&1u32.to_le_bytes());
    image[4..].copy_from_slice(&loopback_if_row());
    context.memory.write_bytes(table, &image).map_err(fault)?;
    Ok(ERROR_SUCCESS)
}

/// GetIfEntry fills the MIB-II row for the loopback interface index.
pub(crate) fn get_if_entry(context: &mut ServiceContext<'_>, row: u64) -> Outcome<u32> {
    if row == 0 {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    if context.memory.read_u32(row + 512).map_err(fault)? != LOOPBACK_INDEX {
        return Ok(ERROR_FILE_NOT_FOUND);
    }
    context
        .memory
        .write_bytes(row, &loopback_if_row())
        .map_err(fault)?;
    Ok(ERROR_SUCCESS)
}

fn parse_port(units: &[u16]) -> Option<u16> {
    let text = String::from_utf16(units).ok()?;
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

fn sockaddr_ipv4(memory: &GuestMemory, address: u64) -> Outcome<(u32, u16)> {
    let family = memory.read_u16(address).map_err(fault)?;
    if family != 2 {
        return Err(ExitReason::IllegalInstruction(0xfe));
    }
    let port = u16::from_be(memory.read_u16(address + 2).map_err(fault)?);
    let mut raw = [0; 4];
    memory.read_bytes(address + 4, &mut raw).map_err(fault)?;
    Ok((u32::from_be_bytes(raw), port))
}

/// GetAddrInfoW resolves numeric IPv4/IPv6 and localhost into guest-owned serialized results.
pub(crate) fn get_addr_info_w(
    context: &mut ServiceContext<'_>,
    node: u64,
    service: u64,
    hints: u64,
    result: u64,
) -> Outcome<u32> {
    if result == 0 {
        return Ok(WSAEINVAL);
    }
    context.memory.write_u64(result, 0).map_err(fault)?;
    if node == 0 && service == 0 {
        return Ok(WSAHOST_NOT_FOUND);
    }
    let mut hint_family = 0;
    let mut socktype = 0;
    if hints != 0 {
        hint_family = context.memory.read_u32(hints + 4).map_err(fault)?;
        if ![0, 2, 23].contains(&hint_family) {
            return Ok(WSAEAFNOSUPPORT);
        }
        socktype = context.memory.read_u32(hints + 8).map_err(fault)?;
        if socktype > 3 {
            return Ok(WSATYPE_NOT_FOUND);
        }
    }
    let node_units = read_wide(context.memory, node, 256)?;
    let localhost = String::from_utf16(&node_units)
        .map(|name| name.eq_ignore_ascii_case("localhost"))
        .unwrap_or(false);
    let ipv4 = parse_ipv4(&node_units);
    let ipv6 = parse_ipv6_exact(&node_units);
    let (family, address4, address6): (u32, u32, [u8; 16]) = if node == 0 || localhost {
        if hint_family == 23 {
            (23, 0, Ipv6Addr::LOCALHOST.octets())
        } else {
            (2, u32::from_be_bytes([127, 0, 0, 1]), [0; 16])
        }
    } else if let Some(address) = ipv4 {
        if hint_family == 23 {
            return Ok(WSAHOST_NOT_FOUND);
        }
        (2, address, [0; 16])
    } else if let Some(address) = ipv6 {
        if hint_family == 2 {
            return Ok(WSAHOST_NOT_FOUND);
        }
        (23, 0, address)
    } else {
        return Ok(WSAHOST_NOT_FOUND);
    };
    let service_units = read_wide(context.memory, service, 64)?;
    let port = if service == 0 {
        0
    } else if let Some(port) = parse_port(&service_units) {
        port
    } else {
        return Ok(WSATYPE_NOT_FOUND);
    };
    let Some(allocation) = allocate(context.state, context.memory, 160) else {
        return Ok(WSAEINVAL);
    };
    let addrinfo = allocation;
    let sockaddr = allocation + 48;
    let canon = allocation + 80;
    let host_units = if family == 2 {
        ipv4_units(address4)
    } else {
        Ipv6Addr::from(address6)
            .to_string()
            .encode_utf16()
            .collect()
    };
    write_wide(context.memory, canon, &host_units)?;
    let sockaddr_len = if family == 2 { 16u64 } else { 28u64 };
    let mut packed = [0u8; 48];
    packed[4..8].copy_from_slice(&family.to_le_bytes());
    packed[8..12].copy_from_slice(&socktype.to_le_bytes());
    let protocol = if socktype == 0 {
        0
    } else if socktype == 1 {
        6u32
    } else {
        17u32
    };
    packed[12..16].copy_from_slice(&protocol.to_le_bytes());
    packed[16..24].copy_from_slice(&sockaddr_len.to_le_bytes());
    packed[24..32].copy_from_slice(&canon.to_le_bytes());
    packed[32..40].copy_from_slice(&sockaddr.to_le_bytes());
    context
        .memory
        .write_bytes(addrinfo, &packed)
        .map_err(fault)?;
    let mut sa = [0u8; 28];
    sa[..2].copy_from_slice(&(family as u16).to_le_bytes());
    sa[2..4].copy_from_slice(&port.to_be_bytes());
    if family == 2 {
        sa[4..8].copy_from_slice(&address4.to_be_bytes());
    } else {
        sa[8..24].copy_from_slice(&address6);
    }
    context.memory.write_bytes(sockaddr, &sa).map_err(fault)?;
    context.memory.write_u64(result, addrinfo).map_err(fault)?;
    Ok(0)
}

/// FreeAddrInfoW releases the allocation owned by GetAddrInfoW.
pub(crate) fn free_addr_info_w(context: &mut ServiceContext<'_>, address: u64) -> Outcome<()> {
    if !free_allocation(context.state, context.memory, address) {
        return Err(fault(MemoryError::UnmappedAddress(address)));
    }
    Ok(())
}

/// GetNameInfoW performs numeric IPv4 reverse formatting for the loopback-only machine.
#[allow(clippy::too_many_arguments)] // Preserves the documented Win64 ABI.
pub(crate) fn get_name_info_w(
    context: &mut ServiceContext<'_>,
    sockaddr: u64,
    sockaddr_len: u32,
    host: u64,
    host_len: u32,
    service: u64,
    service_len: u32,
    flags: u32,
) -> Outcome<u32> {
    if sockaddr == 0 || sockaddr_len < 16 {
        return Ok(WSAEINVAL);
    }
    let family = context.memory.read_u16(sockaddr).map_err(fault)?;
    let port = u16::from_be(context.memory.read_u16(sockaddr + 2).map_err(fault)?);
    let host_units: Vec<u16> = if family == 2 {
        let (address, _) = sockaddr_ipv4(context.memory, sockaddr)?;
        ipv4_units(address)
    } else if family == 23 && sockaddr_len >= 28 {
        let mut raw = [0; 16];
        context
            .memory
            .read_bytes(sockaddr + 8, &mut raw)
            .map_err(fault)?;
        format_ipv6_windows(raw).encode_utf16().collect()
    } else {
        return Ok(WSAEAFNOSUPPORT);
    };
    if host != 0 {
        if host_len as usize <= host_units.len() {
            return Ok(WSAEINVAL);
        }
        write_wide(context.memory, host, &host_units)?;
    }
    if service != 0 {
        let units: Vec<_> = port.to_string().encode_utf16().collect();
        if service_len as usize <= units.len() {
            return Ok(WSAEINVAL);
        }
        write_wide(context.memory, service, &units)?;
    }
    let _ = flags;
    Ok(0)
}

/// GetAdaptersAddresses serializes Xenora's one loopback adapter with no external routes.
pub(crate) fn get_adapters_addresses(
    context: &mut ServiceContext<'_>,
    family: u32,
    flags: u32,
    _reserved: u64,
    output: u64,
    size: u64,
) -> Outcome<u32> {
    if size == 0 || ![0, 2, 23].contains(&family) {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    if flags & !0x7ff != 0 {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    let include_unicast = flags & 1 == 0;
    let include_prefix = family != 23 && flags & 0x10 != 0;
    let prefix_bytes = if include_prefix { 56 } else { 0 };
    let ipv6 = family == 23;
    let unicast_bytes = if include_unicast {
        if ipv6 { 96 } else { 80 }
    } else {
        0
    };
    let required = ADAPTER_SIZE + prefix_bytes + unicast_bytes + 64;
    if output == 0 || context.memory.read_u32(size).map_err(fault)? < required as u32 {
        context
            .memory
            .write_u32(size, required as u32)
            .map_err(fault)?;
        return Ok(ERROR_INSUFFICIENT_BUFFER);
    }
    let mut packed = vec![0u8; required];
    packed[0..4].copy_from_slice(&(ADAPTER_SIZE as u32).to_le_bytes());
    packed[4..8].copy_from_slice(&LOOPBACK_INDEX.to_le_bytes());
    let strings = output + (ADAPTER_SIZE + prefix_bytes + unicast_bytes) as u64;
    if include_prefix {
        let prefix = output + ADAPTER_SIZE as u64;
        let prefix_sa = prefix + 40;
        packed[176..184].copy_from_slice(&prefix.to_le_bytes());
        let p = ADAPTER_SIZE;
        packed[p..p + 4].copy_from_slice(&40u32.to_le_bytes());
        packed[p + 16..p + 24].copy_from_slice(&prefix_sa.to_le_bytes());
        packed[p + 24..p + 28].copy_from_slice(&16u32.to_le_bytes());
        packed[p + 32..p + 36].copy_from_slice(&8u32.to_le_bytes());
        let sa = p + 40;
        packed[sa..sa + 2].copy_from_slice(&2u16.to_le_bytes());
        packed[sa + 4..sa + 8].copy_from_slice(&[127, 0, 0, 0]);
    }
    if include_unicast {
        let unicast = output + (ADAPTER_SIZE + prefix_bytes) as u64;
        let sockaddr = unicast + 64;
        packed[24..32].copy_from_slice(&unicast.to_le_bytes());
        let u = ADAPTER_SIZE + prefix_bytes;
        packed[u..u + 4].copy_from_slice(&64u32.to_le_bytes());
        packed[u + 16..u + 24].copy_from_slice(&sockaddr.to_le_bytes());
        packed[u + 24..u + 28].copy_from_slice(&(if ipv6 { 28u32 } else { 16u32 }).to_le_bytes());
        packed[u + 40..u + 44].copy_from_slice(&5u32.to_le_bytes()); // NL_DAD_STATE Preferred
        packed[u + 44..u + 56].copy_from_slice(&u32::MAX.to_le_bytes().repeat(3));
        packed[u + 56] = if ipv6 { 128 } else { 8 };
        let sa = u + 64;
        packed[sa..sa + 2].copy_from_slice(&(if ipv6 { 23u16 } else { 2u16 }).to_le_bytes());
        if ipv6 {
            packed[sa + 8..sa + 24].copy_from_slice(&Ipv6Addr::LOCALHOST.octets());
        } else {
            packed[sa + 4..sa + 8].copy_from_slice(&[127, 0, 0, 1]);
        }
    }
    packed[16..24].copy_from_slice(&strings.to_le_bytes());
    packed[64..72].copy_from_slice(&(strings + 24).to_le_bytes());
    packed[72..80].copy_from_slice(&(strings + 24).to_le_bytes());
    packed[88..92].copy_from_slice(&0u32.to_le_bytes());
    packed[96..100].copy_from_slice(&(1u32 << 7).to_le_bytes()); // IPv4 enabled, no multicast/DHCP claims.
    packed[100..104].copy_from_slice(&1500u32.to_le_bytes());
    packed[104..108].copy_from_slice(&IF_TYPE_SOFTWARE_LOOPBACK.to_le_bytes());
    packed[108..112].copy_from_slice(&1u32.to_le_bytes()); // IfOperStatusUp
    packed[112..116].copy_from_slice(&LOOPBACK_INDEX.to_le_bytes());
    packed[184..192].copy_from_slice(&u64::MAX.to_le_bytes());
    packed[192..200].copy_from_slice(&u64::MAX.to_le_bytes());
    context.memory.write_bytes(output, &packed).map_err(fault)?;
    context
        .memory
        .write_bytes(strings, b"loopback\0")
        .map_err(fault)?;
    write_wide(
        context.memory,
        strings + 24,
        &LOOPBACK_ALIAS.encode_utf16().collect::<Vec<_>>(),
    )?;
    context
        .memory
        .write_u32(size, required as u32)
        .map_err(fault)?;
    Ok(ERROR_SUCCESS)
}

/// GetExtendedUdpTable serializes the live loopback UDP socket table.
pub(crate) fn get_extended_udp_table(
    context: &mut ServiceContext<'_>,
    table: u64,
    size: u64,
    order: u32,
    family: u32,
    table_class: u32,
    reserved: u32,
) -> Outcome<u32> {
    if size == 0 || family != 2 || table_class != 1 || reserved != 0 {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    let mut ports = context.state.winsock().udp_ports();
    if order != 0 {
        ports.sort_unstable()
    }
    let required = 4 + ports.len() * 12;
    let Some(allocation) = allocate(context.state, context.memory, required.max(4)) else {
        return Ok(ERROR_NOT_SUPPORTED);
    };
    let mut packed = vec![0u8; required.max(4)];
    packed[..4].copy_from_slice(&(ports.len() as u32).to_le_bytes());
    for (index, port) in ports.iter().enumerate() {
        let row = 4 + index * 12;
        packed[row..row + 4].copy_from_slice(&0u32.to_le_bytes()); // IPv4 any/loopback bind boundary
        packed[row + 4..row + 8].copy_from_slice(&(u32::from(*port) << 16).to_le_bytes());
        packed[row + 8..row + 12].copy_from_slice(&context.state.process_id.to_le_bytes());
    }
    context
        .memory
        .write_bytes(allocation, &packed)
        .map_err(fault)?;
    if table != 0 {
        context.memory.write_u64(table, allocation).map_err(fault)?;
    }
    context
        .memory
        .write_u32(size, required as u32)
        .map_err(fault)?;
    Ok(ERROR_SUCCESS)
}

/// FreeMibTable releases allocations Xenora made for extended MIB tables.
pub(crate) fn free_mib_table(context: &mut ServiceContext<'_>, address: u64) -> Outcome<()> {
    if !free_allocation(context.state, context.memory, address) {
        return Err(fault(MemoryError::UnmappedAddress(address)));
    }
    Ok(())
}
