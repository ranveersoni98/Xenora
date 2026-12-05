// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded local subset of `crypt32.dll`: string/binary conversion, local
//! DPAPI-style protection and an in-memory certificate store.
//!
//! Clean-room sources are the public Microsoft Learn reference pages for
//! wincrypt.h and dpapi.h. There is no macOS or Windows keychain access, no
//! system certificate store, no X.509 chain validation and no network
//! revocation checking. DPAPI protection is authenticated local encryption
//! scoped to this process session; it is not the Windows user or machine
//! credential store and protects nothing across host reboots.

#![allow(clippy::too_many_arguments)]

use super::ServicesState;
use crate::cpu::ExitReason;
use crate::memory::{GuestMemory, PROCESS_HEAP};
use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

const ERROR_INVALID_DATA: u32 = 13;
const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_NOT_ENOUGH_MEMORY: u32 = 8;
const ERROR_MORE_DATA: u32 = 234;
const ERROR_INVALID_USER_BUFFER: u32 = 1784;
const ERROR_NOT_SUPPORTED: u32 = 50;
const CRYPT_E_EXISTS: u32 = 0x8009_2005;
const CRYPT_E_PENDING_CLOSE: u32 = 0x8009_200F;

const CRYPT_STRING_BASE64HEADER: u32 = 0x0;
const CRYPT_STRING_BASE64: u32 = 0x1;
const CRYPT_STRING_BINARY: u32 = 0x2;
const CRYPT_STRING_BASE64REQUESTHEADER: u32 = 0x3;
const CRYPT_STRING_HEX: u32 = 0x4;
const CRYPT_STRING_HEXASCII: u32 = 0x5;
const CRYPT_STRING_BASE64_ANY: u32 = 0x6;
const CRYPT_STRING_ANY: u32 = 0x7;
const CRYPT_STRING_HEX_ANY: u32 = 0x8;
const CRYPT_STRING_BASE64X509CRLHEADER: u32 = 0x9;
const CRYPT_STRING_HEXADDR: u32 = 0xa;
const CRYPT_STRING_HEXASCIIADDR: u32 = 0xb;
const CRYPT_STRING_HEXRAW: u32 = 0xc;
const CRYPT_STRING_STRICT: u32 = 0x2000_0000;
const CRYPT_STRING_NOCRLF: u32 = 0x4000_0000;
const CRYPT_STRING_NOCR: u32 = 0x8000_0000;
const STRING_FORMAT_MASK: u32 = 0xff;
const STRING_FLAGS_MASK: u32 = CRYPT_STRING_STRICT | CRYPT_STRING_NOCRLF | CRYPT_STRING_NOCR;

const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;
const CRYPTPROTECT_LOCAL_MACHINE: u32 = 0x4;
const CRYPTPROTECT_CRED_SYNC: u32 = 0x8;
const CRYPTPROTECT_AUDIT: u32 = 0x10;
const CRYPTPROTECT_VERIFY_PROTECTION: u32 = 0x40;
const CRYPTPROTECT_MEMORY_FLAGS: u32 = 0x3;
const CRYPTPROTECTMEMORY_BLOCK_SIZE: u32 = 16;
const DPAPI_MAGIC: &[u8; 4] = b"XDP1";
const DPAPI_VERSION: u32 = 1;
const DPAPI_HEADER_BYTES: usize = 4 + 4 + 4 + 4 + 12;
const GCM_TAG_BYTES: usize = 16;
const MAX_DPAPI_BYTES: usize = 16 * 1024 * 1024;
const MAX_STRING_CHARS: usize = 64 * 1024 * 1024;

const CERT_STORE_PROV_MEMORY: u64 = 2;
const CERT_STORE_PROV_SYSTEM_A: u64 = 9;
const CERT_STORE_PROV_SYSTEM_W: u64 = 10;
const CERT_STORE_PROV_SYSTEM_REGISTRY_A: u64 = 12;
const CERT_STORE_PROV_SYSTEM_REGISTRY_W: u64 = 13;
const X509_ASN_ENCODING: u32 = 1;
const PKCS_7_ASN_ENCODING: u32 = 2;
const CERT_CLOSE_STORE_FORCE_FLAG: u32 = 0x1;
const CERT_CLOSE_STORE_CHECK_FLAG: u32 = 0x2;
const CERT_STORE_ADD_NEW: u32 = 1;
const CERT_STORE_ADD_USE_EXISTING: u32 = 2;
const CERT_STORE_ADD_REPLACE_EXISTING: u32 = 3;
const CERT_STORE_ADD_ALWAYS: u32 = 4;
const CERT_FIND_ANY: u32 = 0;
const CERT_FIND_SHA1_HASH: u32 = 0x1 << 16;
const CERT_CONTEXT_GUEST_BYTES: u64 = 40;
const MAX_CERT_STORES: usize = 64;
const MAX_CERTS_PER_STORE: usize = 256;
const MAX_CERT_BYTES: usize = 64 * 1024;
const MAX_CERT_CONTEXTS: usize = 512;
const FIRST_STORE_HANDLE: u64 = 0x4345_5254_5354_0001;
const MAX_OPEN_STORE_PROVIDERS: usize = MAX_CERT_STORES;

struct CertStore {
    #[allow(dead_code)]
    encoding: u32,
    certs: Vec<Vec<u8>>,
}

struct CertContext {
    store: u64,
    index: usize,
    #[allow(dead_code)]
    encoding: u32,
    der_guest: u64,
    #[allow(dead_code)]
    der_len: u32,
    references: u32,
}

pub(crate) struct Crypt32State {
    secret: Option<[u8; 32]>,
    next_store: u64,
    stores: BTreeMap<u64, CertStore>,
    contexts: BTreeMap<u64, CertContext>,
}

impl Default for Crypt32State {
    fn default() -> Self {
        Self {
            secret: None,
            next_store: FIRST_STORE_HANDLE,
            stores: BTreeMap::new(),
            contexts: BTreeMap::new(),
        }
    }
}

fn fill_random(bytes: &mut [u8]) -> Result<(), ()> {
    use std::io::Read;
    let mut source = std::fs::File::open("/dev/urandom").map_err(|_| ())?;
    source.read_exact(bytes).map_err(|_| ())
}

fn session_secret(state: &mut Crypt32State) -> Result<[u8; 32], ()> {
    if let Some(secret) = state.secret {
        return Ok(secret);
    }
    let mut secret = [0u8; 32];
    fill_random(&mut secret)?;
    state.secret = Some(secret);
    Ok(secret)
}

fn write_blob(
    memory: &mut GuestMemory,
    address: u64,
    len: u32,
    data: u64,
) -> Result<(), ExitReason> {
    memory
        .write_u32(address, len)
        .and_then(|_| memory.write_u32(address + 4, 0))
        .and_then(|_| memory.write_u64(address + 8, data))
        .map_err(ExitReason::MemoryFault)
}

fn read_guest(memory: &GuestMemory, address: u64, len: usize) -> Result<Vec<u8>, ExitReason> {
    let mut bytes = vec![0u8; len];
    if len != 0 {
        memory
            .read_bytes(address, &mut bytes)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(bytes)
}

fn read_guest_soft(memory: &GuestMemory, address: u64, len: usize) -> Option<Vec<u8>> {
    let mut bytes = vec![0u8; len];
    if len != 0 && memory.read_bytes(address, &mut bytes).is_err() {
        return None;
    }
    if len != 0 && address == 0 {
        return None;
    }
    Some(bytes)
}

fn read_blob_soft(memory: &GuestMemory, address: u64) -> Option<(u32, u64)> {
    let len = memory.read_u32(address).ok()?;
    let data = memory.read_u64(address + 8).ok()?;
    Some((len, data))
}

fn read_utf16z(
    memory: &GuestMemory,
    address: u64,
    max_units: usize,
) -> Result<Vec<u16>, ExitReason> {
    let mut units = Vec::new();
    for index in 0..max_units {
        let mut pair = [0u8; 2];
        memory
            .read_bytes(address + index as u64 * 2, &mut pair)
            .map_err(ExitReason::MemoryFault)?;
        let unit = u16::from_le_bytes(pair);
        if unit == 0 {
            return Ok(units);
        }
        units.push(unit);
    }
    Ok(units)
}

// ---------- string conversion ----------

fn newline(flags: u32) -> &'static str {
    if flags & CRYPT_STRING_NOCRLF != 0 {
        ""
    } else if flags & CRYPT_STRING_NOCR != 0 {
        "\n"
    } else {
        "\r\n"
    }
}

fn base64_encode(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let value = u32::from(chunk[0]) << 16
            | u32::from(*chunk.get(1).unwrap_or(&0)) << 8
            | u32::from(*chunk.get(2).unwrap_or(&0));
        out.push(ALPHABET[(value >> 18) as usize & 63] as char);
        out.push(ALPHABET[(value >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(value >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[value as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

fn base64_decode_unit(byte: u8) -> Option<u32> {
    match byte {
        b'A'..=b'Z' => Some(u32::from(byte - b'A')),
        b'a'..=b'z' => Some(u32::from(byte - b'a') + 26),
        b'0'..=b'9' => Some(u32::from(byte - b'0') + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// Decode base64 with whitespace skipped, strict alphabet and correct padding.
fn base64_decode(text: &[u8]) -> Result<Vec<u8>, ()> {
    let mut values = Vec::new();
    let mut padding = 0usize;
    let mut seen_padding = false;
    for &byte in text {
        if byte.is_ascii_whitespace() {
            continue;
        }
        if byte == b'=' {
            seen_padding = true;
            padding += 1;
            if padding > 2 {
                return Err(());
            }
            values.push(None);
            continue;
        }
        if seen_padding {
            return Err(());
        }
        let Some(value) = base64_decode_unit(byte) else {
            return Err(());
        };
        values.push(Some(value));
    }
    if values.len() % 4 != 0 {
        return Err(());
    }
    let mut out = Vec::with_capacity(values.len() / 4 * 3);
    for group in values.chunks(4) {
        if group.len() != 4 {
            return Err(());
        }
        let pads = group.iter().filter(|unit| unit.is_none()).count();
        if pads > 0 && group[2].is_none() && group[3].is_none() {
            // "xx=="
            let word = group[0].unwrap() << 18 | group[1].unwrap() << 12;
            out.push((word >> 16) as u8);
        } else if pads == 1 && group[3].is_none() && group[2].is_some() {
            let word = group[0].unwrap() << 18 | group[1].unwrap() << 12 | group[2].unwrap() << 6;
            out.push((word >> 16) as u8);
            out.push((word >> 8) as u8);
        } else if pads == 0 {
            let word = group[0].unwrap() << 18
                | group[1].unwrap() << 12
                | group[2].unwrap() << 6
                | group[3].unwrap();
            out.push((word >> 16) as u8);
            out.push((word >> 8) as u8);
            out.push(word as u8);
        } else {
            return Err(());
        }
    }
    Ok(out)
}

fn hex_digit(value: u8) -> u8 {
    match value {
        0..=9 => b'0' + value,
        _ => b'A' + value - 10,
    }
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn printable(byte: u8) -> char {
    if (0x20..=0x7e).contains(&byte) {
        byte as char
    } else {
        '.'
    }
}

/// Xenora's canonical hex-dump layout for the address/ASCII formats. Microsoft
/// Learn names the formats but does not publish their column layout, so this
/// implementation documents its own: lines of sixteen bytes, an optional
/// lowercase four-digit offset column, uppercase byte pairs separated by one
/// space, then two spaces and the ASCII
/// rendering with dots for nonprintable bytes.
fn hex_dump_line(out: &mut String, offset: usize, line: &[u8], address: bool, ascii: bool) {
    if address {
        out.push_str(&format!("{offset:04x}  "));
    }
    for index in 0..16 {
        if index != 0 {
            out.push(' ');
        }
        if let Some(&byte) = line.get(index) {
            out.push(hex_digit(byte >> 4) as char);
            out.push(hex_digit(byte & 15) as char);
        } else {
            out.push_str("  ");
        }
    }
    if ascii {
        out.push_str("  ");
        for index in 0..16 {
            out.push(line.get(index).map_or(' ', |&byte| printable(byte)));
        }
    }
}

fn encode_binary(data: &[u8], format: u32, flags: u32) -> Result<Vec<u8>, ()> {
    let nl = newline(flags);
    let mut out = String::new();
    match format {
        CRYPT_STRING_BINARY => return Ok(data.to_vec()),
        CRYPT_STRING_BASE64
        | CRYPT_STRING_BASE64HEADER
        | CRYPT_STRING_BASE64REQUESTHEADER
        | CRYPT_STRING_BASE64X509CRLHEADER => {
            let body = base64_encode(data);
            let (begin, end) = match format {
                CRYPT_STRING_BASE64HEADER => {
                    ("-----BEGIN CERTIFICATE-----", "-----END CERTIFICATE-----")
                }
                CRYPT_STRING_BASE64REQUESTHEADER => (
                    "-----BEGIN NEW CERTIFICATE REQUEST-----",
                    "-----END NEW CERTIFICATE REQUEST-----",
                ),
                CRYPT_STRING_BASE64X509CRLHEADER => {
                    ("-----BEGIN X509 CRL-----", "-----END X509 CRL-----")
                }
                _ => ("", ""),
            };
            if !begin.is_empty() {
                out.push_str(begin);
                out.push_str(nl);
            }
            if format == CRYPT_STRING_BASE64 {
                out.push_str(&body);
            } else {
                for chunk in body.as_bytes().chunks(64) {
                    out.push_str(std::str::from_utf8(chunk).map_err(|_| ())?);
                    out.push_str(nl);
                }
            }
            if format == CRYPT_STRING_BASE64 {
                out.push_str(nl);
            }
            if !end.is_empty() {
                out.push_str(end);
                out.push_str(nl);
            }
        }
        CRYPT_STRING_HEXRAW => {
            for &byte in data {
                out.push(hex_digit(byte >> 4) as char);
                out.push(hex_digit(byte & 15) as char);
            }
            out.push_str(nl);
        }
        CRYPT_STRING_HEX => {
            for (index, &byte) in data.iter().enumerate() {
                if index != 0 {
                    out.push(' ');
                }
                out.push(hex_digit(byte >> 4) as char);
                out.push(hex_digit(byte & 15) as char);
            }
            out.push_str(nl);
        }
        CRYPT_STRING_HEXADDR | CRYPT_STRING_HEXASCII | CRYPT_STRING_HEXASCIIADDR => {
            let address = format != CRYPT_STRING_HEXASCII;
            let ascii = format != CRYPT_STRING_HEXADDR;
            for (line_index, chunk) in data.chunks(16).enumerate() {
                hex_dump_line(&mut out, line_index * 16, chunk, address, ascii);
                out.push_str(nl);
            }
        }
        _ => return Err(()),
    }
    Ok(out.into_bytes())
}

fn strip_base64_headers(text: &[u8]) -> Vec<u8> {
    // Base64 material never contains '-'; header lines do. Removing every
    // line that consists of dashes, letters and spaces yields exactly the
    // encoded body for the documented BEGIN/END envelope forms.
    let mut body = Vec::new();
    for line in text.split(|&byte| byte == b'\n') {
        let trimmed: Vec<u8> = line
            .iter()
            .copied()
            .filter(|byte| !byte.is_ascii_whitespace())
            .collect();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.first() == Some(&b'-') {
            continue;
        }
        body.extend_from_slice(line);
        body.push(b'\n');
    }
    body
}

fn decode_hex_stream(text: &[u8], raw: bool) -> Result<Vec<u8>, ()> {
    let compact: Vec<u8> = text
        .iter()
        .copied()
        .filter(|byte| !byte.is_ascii_whitespace())
        .collect();
    if raw {
        if !compact.len().is_multiple_of(2) {
            return Err(());
        }
        let mut out = Vec::with_capacity(compact.len() / 2);
        for pair in compact.chunks(2) {
            let (Some(high), Some(low)) = (hex_value(pair[0]), hex_value(pair[1])) else {
                return Err(());
            };
            out.push(high << 4 | low);
        }
        return Ok(out);
    }
    // Structured hex: parse per line. A leading lowercase-or-uppercase
    // four-digit offset column is skipped when followed by two spaces; byte
    // pairs follow separated by single spaces; a run of two spaces or the
    // first non-hex column ends the byte region, so the ASCII column of the
    // dump formats never contributes phantom bytes.
    let mut out = Vec::new();
    for line in text.split(|&byte| byte == b'\n') {
        let mut index = 0usize;
        let len = line.len();
        let is_offset = |at: usize| -> bool {
            at + 5 < len
                && line[at..at + 4].iter().all(|&b| hex_value(b).is_some())
                && line[at + 4] == b' '
                && line[at + 5] == b' '
        };
        if len >= 6 && is_offset(index) {
            index += 6;
        }
        let mut high: Option<u8> = None;
        let mut pos = index;
        while pos < len {
            let byte = line[pos];
            if byte == b'\r' {
                break;
            }
            if byte == b' ' {
                // A double space ends the byte region unless it separates the
                // eighth pair inside the hex column; both readings are safe
                // because pair parsing resumes only on hex digits in pair
                // positions of this same line before the ASCII column.
                if pos + 1 < len && line[pos + 1] == b' ' {
                    break;
                }
                if high.is_some() {
                    return Err(());
                }
                pos += 1;
                continue;
            }
            let Some(nibble) = hex_value(byte) else {
                break;
            };
            match high {
                None => high = Some(nibble),
                Some(h) => {
                    out.push(h << 4 | nibble);
                    high = None;
                }
            }
            pos += 1;
        }
        if high.is_some() {
            return Err(());
        }
    }
    Ok(out)
}

fn decode_string(text: &[u8], format: u32) -> Result<Vec<u8>, ()> {
    match format {
        CRYPT_STRING_BINARY => Ok(text.to_vec()),
        CRYPT_STRING_BASE64
        | CRYPT_STRING_BASE64HEADER
        | CRYPT_STRING_BASE64REQUESTHEADER
        | CRYPT_STRING_BASE64X509CRLHEADER
        | CRYPT_STRING_BASE64_ANY
        | CRYPT_STRING_ANY => {
            let body = if format == CRYPT_STRING_BASE64 {
                text.to_vec()
            } else {
                strip_base64_headers(text)
            };
            base64_decode(&body)
        }
        CRYPT_STRING_HEXRAW => decode_hex_stream(text, true),
        CRYPT_STRING_HEX
        | CRYPT_STRING_HEXASCII
        | CRYPT_STRING_HEXADDR
        | CRYPT_STRING_HEXASCIIADDR
        | CRYPT_STRING_HEX_ANY => decode_hex_stream(text, false),
        _ => Err(()),
    }
}

fn string_format(flags: u32) -> Option<u32> {
    if flags & !STRING_FLAGS_MASK & !STRING_FORMAT_MASK != 0 {
        return None;
    }
    Some(flags & STRING_FORMAT_MASK)
}

fn binary_to_string(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    wide: bool,
    binary: u64,
    binary_len: u64,
    flags: u64,
    string: u64,
    string_len_ptr: u64,
) -> Result<bool, ExitReason> {
    let fail = |error| state.fail(teb, error, false);
    let Some(format) = string_format(flags as u32) else {
        return fail(ERROR_INVALID_PARAMETER);
    };
    // Encoding directions accept only the concrete formats.
    if matches!(
        format,
        CRYPT_STRING_BASE64_ANY | CRYPT_STRING_ANY | CRYPT_STRING_HEX_ANY
    ) {
        return fail(ERROR_INVALID_PARAMETER);
    }
    if binary_len as usize > MAX_STRING_CHARS || string_len_ptr == 0 {
        return fail(ERROR_INVALID_PARAMETER);
    }
    let data = read_guest(memory, binary, binary_len as usize)?;
    let encoded = match encode_binary(&data, format, flags as u32) {
        Ok(encoded) => encoded,
        Err(()) => return fail(ERROR_INVALID_DATA),
    };
    let units: Vec<u16> = if wide {
        encoded.iter().map(|&byte| u16::from(byte)).collect()
    } else {
        Vec::new()
    };
    let chars = if wide { units.len() } else { encoded.len() };
    let required = chars as u64 + 1;
    let capacity = memory
        .read_u32(string_len_ptr)
        .map_err(ExitReason::MemoryFault)? as u64;
    if string == 0 {
        memory
            .write_u32(string_len_ptr, required as u32)
            .map_err(ExitReason::MemoryFault)?;
        return Ok(true);
    }
    if capacity < required {
        memory
            .write_u32(string_len_ptr, required as u32)
            .map_err(ExitReason::MemoryFault)?;
        return fail(ERROR_MORE_DATA);
    }
    if wide {
        for (index, &unit) in units.iter().enumerate() {
            memory
                .write_bytes(string + index as u64 * 2, &unit.to_le_bytes())
                .map_err(ExitReason::MemoryFault)?;
        }
        memory
            .write_bytes(string + units.len() as u64 * 2, &[0, 0])
            .map_err(ExitReason::MemoryFault)?;
    } else {
        memory
            .write_bytes(string, &encoded)
            .and_then(|_| memory.write_bytes(string + encoded.len() as u64, &[0]))
            .map_err(ExitReason::MemoryFault)?;
    }
    memory
        .write_u32(string_len_ptr, chars as u32)
        .map_err(ExitReason::MemoryFault)?;
    Ok(true)
}

fn string_to_binary(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    wide: bool,
    string: u64,
    string_len: u64,
    flags: u64,
    binary: u64,
    binary_len_ptr: u64,
    skip_ptr: u64,
    out_flags_ptr: u64,
) -> Result<bool, ExitReason> {
    let fail = |error| state.fail(teb, error, false);
    let Some(format) = string_format(flags as u32) else {
        return fail(ERROR_INVALID_PARAMETER);
    };
    if binary_len_ptr == 0 || string_len as usize > MAX_STRING_CHARS {
        return fail(ERROR_INVALID_PARAMETER);
    }
    let text_bytes = if wide {
        let units = if string_len == 0 {
            read_utf16z(memory, string, MAX_STRING_CHARS)?
        } else {
            let mut units = Vec::with_capacity(string_len as usize);
            for index in 0..string_len as usize {
                let mut pair = [0u8; 2];
                memory
                    .read_bytes(string + index as u64 * 2, &mut pair)
                    .map_err(ExitReason::MemoryFault)?;
                units.push(u16::from_le_bytes(pair));
            }
            units
        };
        units.iter().map(|&unit| unit as u8).collect::<Vec<u8>>()
    } else if string_len == 0 {
        let mut bytes = Vec::new();
        for index in 0..MAX_STRING_CHARS {
            let mut byte = [0u8; 1];
            memory
                .read_bytes(string + index as u64, &mut byte)
                .map_err(ExitReason::MemoryFault)?;
            if byte[0] == 0 {
                break;
            }
            bytes.push(byte[0]);
        }
        bytes
    } else {
        read_guest(memory, string, string_len as usize)?
    };
    let decoded = match decode_string(&text_bytes, format) {
        Ok(decoded) => decoded,
        Err(()) => return fail(ERROR_INVALID_DATA),
    };
    let required = decoded.len() as u64;
    let capacity = memory
        .read_u32(binary_len_ptr)
        .map_err(ExitReason::MemoryFault)? as u64;
    if binary == 0 {
        memory
            .write_u32(binary_len_ptr, required as u32)
            .map_err(ExitReason::MemoryFault)?;
    } else if capacity < required {
        memory
            .write_u32(binary_len_ptr, required as u32)
            .map_err(ExitReason::MemoryFault)?;
        return fail(ERROR_MORE_DATA);
    } else {
        memory
            .write_bytes(binary, &decoded)
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_u32(binary_len_ptr, required as u32)
            .map_err(ExitReason::MemoryFault)?;
    }
    if skip_ptr != 0 {
        memory
            .write_u32(skip_ptr, 0)
            .map_err(ExitReason::MemoryFault)?;
    }
    if out_flags_ptr != 0 {
        memory
            .write_u32(out_flags_ptr, format)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(true)
}

macro_rules! string_services {
    ($encode:ident, $decode:ident, $wide:expr) => {
        pub(crate) fn $encode(
            state: &ServicesState,
            memory: &mut GuestMemory,
            teb: u64,
            binary: u64,
            binary_len: u64,
            flags: u64,
            string: u64,
            string_len_ptr: u64,
        ) -> Result<bool, ExitReason> {
            binary_to_string(
                state,
                memory,
                teb,
                $wide,
                binary,
                binary_len,
                flags,
                string,
                string_len_ptr,
            )
        }

        pub(crate) fn $decode(
            state: &ServicesState,
            memory: &mut GuestMemory,
            teb: u64,
            string: u64,
            string_len: u64,
            flags: u64,
            binary: u64,
            binary_len_ptr: u64,
            skip_ptr: u64,
            out_flags_ptr: u64,
        ) -> Result<bool, ExitReason> {
            string_to_binary(
                state,
                memory,
                teb,
                $wide,
                string,
                string_len,
                flags,
                binary,
                binary_len_ptr,
                skip_ptr,
                out_flags_ptr,
            )
        }
    };
}

string_services!(
    crypt_binary_to_string_a_typed,
    crypt_string_to_binary_a_typed,
    false
);
string_services!(
    crypt_binary_to_string_w_typed,
    crypt_string_to_binary_w_typed,
    true
);

// ---------- local DPAPI ----------

fn dpapi_key(secret: &[u8; 32], entropy: &[u8]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"xenora-dpapi-v1");
    hash.update(secret);
    hash.update((entropy.len() as u64).to_le_bytes());
    hash.update(entropy);
    hash.finalize().into()
}

fn entropy_blob(memory: &GuestMemory, address: u64) -> Result<Vec<u8>, ExitReason> {
    if address == 0 {
        return Ok(Vec::new());
    }
    let Some((len, data)) = read_blob_soft(memory, address) else {
        return Ok(vec![0xfe]);
    };
    if len as usize > MAX_DPAPI_BYTES {
        return Ok(vec![0xff]); // oversized entropy still participates but never matches an empty read
    }
    Ok(read_guest_soft(memory, data, len as usize).unwrap_or(vec![0xfd]))
}

pub(crate) fn crypt_protect_data_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    input: u64,
    descr: u64,
    entropy: u64,
    reserved: u64,
    prompt: u64,
    flags: u64,
    output: u64,
) -> Result<bool, ExitReason> {
    let fail = |error| state.fail(teb, error, false);
    let flags32 = flags as u32;
    let known = CRYPTPROTECT_UI_FORBIDDEN
        | CRYPTPROTECT_LOCAL_MACHINE
        | CRYPTPROTECT_CRED_SYNC
        | CRYPTPROTECT_AUDIT
        | CRYPTPROTECT_VERIFY_PROTECTION;
    if input == 0 || output == 0 || reserved != 0 || prompt != 0 || flags32 & !known != 0 {
        return fail(ERROR_INVALID_PARAMETER);
    }
    let Some((plain_len, plain_ptr)) = read_blob_soft(memory, input) else {
        return fail(ERROR_INVALID_PARAMETER);
    };
    if plain_len as usize > MAX_DPAPI_BYTES || (plain_len != 0 && plain_ptr == 0) {
        return fail(ERROR_INVALID_PARAMETER);
    }
    let Some(plain) = read_guest_soft(memory, plain_ptr, plain_len as usize) else {
        return fail(ERROR_INVALID_PARAMETER);
    };
    let entropy_bytes = entropy_blob(memory, entropy)?;
    let descr_units = if descr == 0 {
        Vec::new()
    } else {
        read_utf16z(memory, descr, 4096)?
    };
    let mut descr_bytes = Vec::with_capacity(descr_units.len() * 2);
    for unit in &descr_units {
        descr_bytes.extend_from_slice(&unit.to_le_bytes());
    }
    let secret = {
        let mut crypt = state.crypt32.lock().expect("crypt32 state");
        match session_secret(&mut crypt) {
            Ok(secret) => secret,
            Err(()) => return fail(ERROR_NOT_ENOUGH_MEMORY),
        }
    };
    let key = dpapi_key(&secret, &entropy_bytes);
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&key));
    let mut nonce_bytes = [0u8; 12];
    if fill_random(&mut nonce_bytes).is_err() {
        return fail(ERROR_NOT_ENOUGH_MEMORY);
    }
    let mut aad = Vec::new();
    aad.extend_from_slice(DPAPI_MAGIC);
    aad.extend_from_slice(&flags32.to_le_bytes());
    aad.extend_from_slice(&(descr_bytes.len() as u32).to_le_bytes());
    aad.extend_from_slice(&descr_bytes);
    let ciphertext = match cipher.encrypt(
        Nonce::from_slice(&nonce_bytes),
        aes_gcm::aead::Payload {
            msg: &plain,
            aad: &aad,
        },
    ) {
        Ok(ciphertext) => ciphertext,
        Err(_) => return fail(ERROR_INVALID_DATA),
    };
    let body_len = ciphertext.len() - GCM_TAG_BYTES;
    let total = DPAPI_HEADER_BYTES + descr_bytes.len() + ciphertext.len();
    let guest = memory
        .map_heap_allocation(PROCESS_HEAP, total.max(1))
        .unwrap_or(0);
    if guest == 0 {
        return fail(ERROR_NOT_ENOUGH_MEMORY);
    }
    let mut envelope = Vec::with_capacity(total);
    envelope.extend_from_slice(DPAPI_MAGIC);
    envelope.extend_from_slice(&DPAPI_VERSION.to_le_bytes());
    envelope.extend_from_slice(&flags32.to_le_bytes());
    envelope.extend_from_slice(&(descr_bytes.len() as u32).to_le_bytes());
    envelope.extend_from_slice(&nonce_bytes);
    envelope.extend_from_slice(&descr_bytes);
    envelope.extend_from_slice(&ciphertext[..body_len]);
    envelope.extend_from_slice(&ciphertext[body_len..]);
    memory
        .write_bytes(guest, &envelope)
        .map_err(ExitReason::MemoryFault)?;
    write_blob(memory, output, total as u32, guest)?;
    Ok(true)
}

pub(crate) fn crypt_unprotect_data_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    input: u64,
    descr_out: u64,
    entropy: u64,
    reserved: u64,
    prompt: u64,
    flags: u64,
    output: u64,
) -> Result<bool, ExitReason> {
    let fail = |error| state.fail(teb, error, false);
    let flags32 = flags as u32;
    let known = CRYPTPROTECT_UI_FORBIDDEN
        | CRYPTPROTECT_LOCAL_MACHINE
        | CRYPTPROTECT_CRED_SYNC
        | CRYPTPROTECT_AUDIT
        | CRYPTPROTECT_VERIFY_PROTECTION;
    if input == 0 || output == 0 || reserved != 0 || prompt != 0 || flags32 & !known != 0 {
        return fail(ERROR_INVALID_PARAMETER);
    }
    let Some((cipher_len, cipher_ptr)) = read_blob_soft(memory, input) else {
        return fail(ERROR_INVALID_PARAMETER);
    };
    if cipher_len as usize > MAX_DPAPI_BYTES || (cipher_len != 0 && cipher_ptr == 0) {
        return fail(ERROR_INVALID_PARAMETER);
    }
    let Some(envelope) = read_guest_soft(memory, cipher_ptr, cipher_len as usize) else {
        return fail(ERROR_INVALID_PARAMETER);
    };
    if envelope.len() < DPAPI_HEADER_BYTES + GCM_TAG_BYTES
        || envelope[..4] != DPAPI_MAGIC[..]
        || u32::from_le_bytes(envelope[4..8].try_into().unwrap()) != DPAPI_VERSION
    {
        return fail(ERROR_INVALID_DATA);
    }
    let stored_flags = u32::from_le_bytes(envelope[8..12].try_into().unwrap());
    let descr_len = u32::from_le_bytes(envelope[12..16].try_into().unwrap()) as usize;
    let nonce = &envelope[16..28];
    let body_start = DPAPI_HEADER_BYTES + descr_len;
    if envelope.len() < body_start + GCM_TAG_BYTES {
        return fail(ERROR_INVALID_DATA);
    }
    let descr_bytes = envelope[DPAPI_HEADER_BYTES..body_start].to_vec();
    let payload = &envelope[body_start..];
    let entropy_bytes = entropy_blob(memory, entropy)?;
    let secret = {
        let mut crypt = state.crypt32.lock().expect("crypt32 state");
        match session_secret(&mut crypt) {
            Ok(secret) => secret,
            Err(()) => return fail(ERROR_NOT_ENOUGH_MEMORY),
        }
    };
    let key = dpapi_key(&secret, &entropy_bytes);
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&key));
    let mut aad = Vec::new();
    aad.extend_from_slice(DPAPI_MAGIC);
    aad.extend_from_slice(&stored_flags.to_le_bytes());
    aad.extend_from_slice(&(descr_bytes.len() as u32).to_le_bytes());
    aad.extend_from_slice(&descr_bytes);
    let plain = match cipher.decrypt(
        Nonce::from_slice(nonce),
        aes_gcm::aead::Payload {
            msg: payload,
            aad: &aad,
        },
    ) {
        Ok(plain) => plain,
        Err(_) => return fail(ERROR_INVALID_DATA),
    };
    let guest = memory
        .map_heap_allocation(PROCESS_HEAP, plain.len().max(1))
        .unwrap_or(0);
    if guest == 0 {
        return fail(ERROR_NOT_ENOUGH_MEMORY);
    }
    memory
        .write_bytes(guest, &plain)
        .map_err(ExitReason::MemoryFault)?;
    write_blob(memory, output, plain.len() as u32, guest)?;
    if descr_out != 0 {
        if descr_bytes.is_empty() {
            memory
                .write_u64(descr_out, 0)
                .map_err(ExitReason::MemoryFault)?;
        } else {
            let chars = descr_bytes.len() / 2 + 1;
            let wide_guest = memory
                .map_heap_allocation(PROCESS_HEAP, chars * 2)
                .unwrap_or(0);
            if wide_guest == 0 {
                return fail(ERROR_NOT_ENOUGH_MEMORY);
            }
            memory
                .write_bytes(wide_guest, &descr_bytes)
                .and_then(|_| memory.write_bytes(wide_guest + descr_bytes.len() as u64, &[0, 0]))
                .map_err(ExitReason::MemoryFault)?;
            memory
                .write_u64(descr_out, wide_guest)
                .map_err(ExitReason::MemoryFault)?;
        }
    }
    Ok(true)
}

fn memory_keystream(secret: &[u8; 32], flags: u32, len: u32) -> Vec<u8> {
    let mut hash = Sha256::new();
    hash.update(b"xenora-memprotect-v1");
    hash.update(secret);
    hash.update(flags.to_le_bytes());
    hash.update(len.to_le_bytes());
    let key: [u8; 32] = hash.finalize().into();
    let mut stream = Vec::with_capacity(len as usize);
    let mut counter = 0u64;
    while stream.len() < len as usize {
        let mut round = Sha256::new();
        round.update(key);
        round.update(counter.to_le_bytes());
        stream.extend_from_slice(&round.finalize());
        counter += 1;
    }
    stream.truncate(len as usize);
    stream
}

fn protect_memory(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    data: u64,
    len: u64,
    flags: u64,
) -> Result<bool, ExitReason> {
    let fail = |error| state.fail(teb, error, false);
    let len32 = len as u32;
    if data == 0
        || len32 == 0
        || len32 as u64 != len
        || flags & !u64::from(CRYPTPROTECT_MEMORY_FLAGS) != 0
    {
        return fail(ERROR_INVALID_PARAMETER);
    }
    if !len32.is_multiple_of(CRYPTPROTECTMEMORY_BLOCK_SIZE) {
        return fail(ERROR_INVALID_USER_BUFFER);
    }
    if len32 as usize > MAX_DPAPI_BYTES {
        return fail(ERROR_INVALID_PARAMETER);
    }
    let secret = {
        let mut crypt = state.crypt32.lock().expect("crypt32 state");
        match session_secret(&mut crypt) {
            Ok(secret) => secret,
            Err(()) => return fail(ERROR_NOT_ENOUGH_MEMORY),
        }
    };
    let stream = memory_keystream(&secret, flags as u32, len32);
    let mut bytes = read_guest(memory, data, len32 as usize)?;
    for (byte, mask) in bytes.iter_mut().zip(stream) {
        *byte ^= mask;
    }
    memory
        .write_bytes(data, &bytes)
        .map_err(ExitReason::MemoryFault)?;
    Ok(true)
}

pub(crate) fn crypt_protect_memory_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    data: u64,
    len: u64,
    flags: u64,
) -> Result<bool, ExitReason> {
    protect_memory(state, memory, teb, data, len, flags)
}

pub(crate) fn crypt_unprotect_memory_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    data: u64,
    len: u64,
    flags: u64,
) -> Result<bool, ExitReason> {
    protect_memory(state, memory, teb, data, len, flags)
}

// ---------- in-memory certificate store ----------

fn basic_der_shape(der: &[u8]) -> bool {
    // Minimal honest validation: a DER certificate is a SEQUENCE with a
    // definite length covering the whole input. No X.509 semantic or chain
    // validation is performed or claimed.
    if der.len() < 4 || der[0] != 0x30 {
        return false;
    }
    let (len, header) = if der[1] & 0x80 == 0 {
        (usize::from(der[1]), 2)
    } else {
        let count = usize::from(der[1] & 0x7f);
        if count == 0 || count > 4 || der.len() < 2 + count {
            return false;
        }
        let mut len = 0usize;
        for index in 0..count {
            len = len << 8 | usize::from(der[2 + index]);
        }
        (len, 2 + count)
    };
    header + len == der.len()
}

fn read_cstring(memory: &GuestMemory, address: u64, max: usize) -> Result<Vec<u8>, ExitReason> {
    let mut bytes = Vec::new();
    for index in 0..max {
        let mut byte = [0u8];
        memory
            .read_bytes(address + index as u64, &mut byte)
            .map_err(ExitReason::MemoryFault)?;
        if byte[0] == 0 {
            return Ok(bytes);
        }
        bytes.push(byte[0]);
    }
    Ok(bytes)
}

pub(crate) fn cert_open_store_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    provider: u64,
    encoding: u64,
    crypt_prov: u64,
    flags: u64,
    para: u64,
) -> Result<u64, ExitReason> {
    let fail = |error| state.fail(teb, error, 0);
    if para != 0 || crypt_prov != 0 {
        return fail(ERROR_INVALID_PARAMETER);
    }
    let memory_provider = if provider < 0x1_0000 {
        matches!(
            provider,
            CERT_STORE_PROV_MEMORY
                | CERT_STORE_PROV_SYSTEM_A
                | CERT_STORE_PROV_SYSTEM_W
                | CERT_STORE_PROV_SYSTEM_REGISTRY_A
                | CERT_STORE_PROV_SYSTEM_REGISTRY_W
        )
    } else {
        let name = read_cstring(memory, provider, 64)?;
        name.eq_ignore_ascii_case(b"Memory")
    };
    if !memory_provider {
        return fail(ERROR_NOT_SUPPORTED);
    }
    if flags != 0 && flags & 0xffff == 0 && flags > 0xffff {
        return fail(ERROR_INVALID_PARAMETER);
    }
    let mut crypt = state.crypt32.lock().expect("crypt32 state");
    if crypt.stores.len() >= MAX_OPEN_STORE_PROVIDERS {
        return fail(ERROR_NOT_ENOUGH_MEMORY);
    }
    let handle = crypt.next_store;
    crypt.next_store += 1;
    // System providers are empty local memory stores: Xenora exposes no macOS
    // or Windows system certificate databases.
    crypt.stores.insert(
        handle,
        CertStore {
            encoding: encoding as u32,
            certs: Vec::new(),
        },
    );
    Ok(handle)
}

fn live_contexts_in_store(crypt: &Crypt32State, store: u64) -> usize {
    crypt
        .contexts
        .values()
        .filter(|context| context.store == store)
        .count()
}

pub(crate) fn cert_close_store_typed(
    state: &ServicesState,
    teb: u64,
    store: u64,
    flags: u64,
) -> Result<bool, ExitReason> {
    let fail = |error| state.fail(teb, error, false);
    let mut crypt = state.crypt32.lock().expect("crypt32 state");
    if store == 0 {
        return Ok(true);
    }
    if crypt.stores.remove(&store).is_none() {
        return fail(ERROR_INVALID_PARAMETER);
    }
    let flags32 = flags as u32;
    if flags32 & CERT_CLOSE_STORE_FORCE_FLAG != 0 {
        crypt.contexts.retain(|_, context| context.store != store);
        return Ok(true);
    }
    // Contexts keep their own copies and stay valid; the store object itself
    // is always closed, as the public documentation requires.
    if flags32 & CERT_CLOSE_STORE_CHECK_FLAG != 0 && live_contexts_in_store(&crypt, store) != 0 {
        return state.fail(teb, CRYPT_E_PENDING_CLOSE, false);
    }
    Ok(true)
}

fn create_context(
    state: &ServicesState,
    memory: &mut GuestMemory,
    crypt: &mut Crypt32State,
    store: u64,
    index: usize,
    encoding: u32,
    der: &[u8],
) -> Result<u64, ExitReason> {
    if crypt.contexts.len() >= MAX_CERT_CONTEXTS {
        return Ok(0);
    }
    let der_guest = memory
        .map_heap_allocation(PROCESS_HEAP, der.len().max(1))
        .unwrap_or(0);
    if der_guest == 0 {
        return Ok(0);
    }
    let context_guest = memory
        .map_heap_allocation(PROCESS_HEAP, CERT_CONTEXT_GUEST_BYTES as usize)
        .unwrap_or(0);
    if context_guest == 0 {
        memory.release_heap_allocation(PROCESS_HEAP, der_guest);
        return Ok(0);
    }
    memory
        .write_bytes(der_guest, der)
        .and_then(|_| memory.write_u32(context_guest, encoding))
        .and_then(|_| memory.write_u32(context_guest + 4, 0))
        .and_then(|_| memory.write_u64(context_guest + 8, der_guest))
        .and_then(|_| memory.write_u32(context_guest + 16, der.len() as u32))
        .and_then(|_| memory.write_u32(context_guest + 20, 0))
        .and_then(|_| memory.write_u64(context_guest + 24, 0))
        .and_then(|_| memory.write_u64(context_guest + 32, store))
        .map_err(ExitReason::MemoryFault)?;
    crypt.contexts.insert(
        context_guest,
        CertContext {
            store,
            index,
            encoding,
            der_guest,
            der_len: der.len() as u32,
            references: 1,
        },
    );
    let _ = state;
    Ok(context_guest)
}

fn free_context_memory(memory: &mut GuestMemory, context_guest: u64, der_guest: u64) {
    memory.release_heap_allocation(PROCESS_HEAP, context_guest);
    memory.release_heap_allocation(PROCESS_HEAP, der_guest);
}

pub(crate) fn cert_add_encoded_certificate_to_store_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    store: u64,
    encoding: u64,
    encoded: u64,
    encoded_len: u64,
    disposition: u64,
    context_out: u64,
) -> Result<bool, ExitReason> {
    let fail = |error| state.fail(teb, error, false);
    if encoded == 0 || encoded_len == 0 || encoded_len as usize > MAX_CERT_BYTES {
        return fail(ERROR_INVALID_PARAMETER);
    }
    let encoding32 = encoding as u32;
    if encoding32 & X509_ASN_ENCODING == 0 {
        return fail(ERROR_INVALID_PARAMETER);
    }
    let Some(der) = read_guest_soft(memory, encoded, encoded_len as usize) else {
        return fail(ERROR_INVALID_PARAMETER);
    };
    if !basic_der_shape(&der) {
        return fail(ERROR_INVALID_DATA);
    }
    let mut crypt = state.crypt32.lock().expect("crypt32 state");
    let position = {
        let Some(entry) = crypt.stores.get(&store) else {
            return fail(ERROR_INVALID_PARAMETER);
        };
        entry.certs.iter().position(|existing| *existing == der)
    };
    let add_index = {
        let entry = crypt.stores.get_mut(&store).expect("store checked");
        let exists = position.is_some();
        match disposition as u32 {
            CERT_STORE_ADD_ALWAYS => {
                if entry.certs.len() >= MAX_CERTS_PER_STORE {
                    return fail(ERROR_NOT_ENOUGH_MEMORY);
                }
                entry.certs.push(der.clone());
                entry.certs.len() - 1
            }
            CERT_STORE_ADD_NEW => {
                if exists {
                    return state.fail(teb, CRYPT_E_EXISTS, false);
                }
                if entry.certs.len() >= MAX_CERTS_PER_STORE {
                    return fail(ERROR_NOT_ENOUGH_MEMORY);
                }
                entry.certs.push(der.clone());
                entry.certs.len() - 1
            }
            CERT_STORE_ADD_REPLACE_EXISTING | CERT_STORE_ADD_USE_EXISTING | 0 => {
                if exists {
                    position.unwrap()
                } else {
                    if entry.certs.len() >= MAX_CERTS_PER_STORE {
                        return fail(ERROR_NOT_ENOUGH_MEMORY);
                    }
                    entry.certs.push(der.clone());
                    entry.certs.len() - 1
                }
            }
            _ => return fail(ERROR_INVALID_PARAMETER),
        }
    };
    if context_out != 0 {
        let context = create_context(
            state, memory, &mut crypt, store, add_index, encoding32, &der,
        )?;
        if context == 0 {
            return fail(ERROR_NOT_ENOUGH_MEMORY);
        }
        memory
            .write_u64(context_out, context)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(true)
}

fn enum_or_find(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    store: u64,
    find_type: u32,
    find_para: u64,
    prev: u64,
    encoding_filter: u32,
) -> Result<u64, ExitReason> {
    let fail = |error| state.fail(teb, error, 0);
    let mut crypt = state.crypt32.lock().expect("crypt32 state");
    if !crypt.stores.contains_key(&store) {
        return fail(ERROR_INVALID_PARAMETER);
    }
    let start = if prev == 0 {
        0
    } else {
        let Some(context) = crypt.contexts.get(&prev) else {
            return fail(ERROR_INVALID_PARAMETER);
        };
        if context.store != store {
            return fail(ERROR_INVALID_PARAMETER);
        }
        context.index + 1
    };
    let hash_wanted = if find_type == CERT_FIND_SHA1_HASH {
        if find_para == 0 {
            return fail(ERROR_INVALID_PARAMETER);
        }
        let Some((len, data)) = read_blob_soft(memory, find_para) else {
            return fail(ERROR_INVALID_PARAMETER);
        };
        if len != 20 {
            return fail(ERROR_INVALID_PARAMETER);
        }
        let Some(hash) = read_guest_soft(memory, data, 20) else {
            return fail(ERROR_INVALID_PARAMETER);
        };
        Some(hash)
    } else if find_type == CERT_FIND_ANY {
        None
    } else {
        return fail(ERROR_NOT_SUPPORTED);
    };
    let found = {
        let entry = crypt.stores.get(&store).expect("store checked");
        (start..entry.certs.len()).find(|&index| {
            hash_wanted.as_ref().is_none_or(|hash| {
                use sha1::Digest as _;
                let digest: [u8; 20] = sha1::Sha1::digest(&entry.certs[index]).into();
                digest[..] == hash[..]
            })
        })
    };
    // Enumeration and find consume the previous context exactly as documented.
    if prev != 0
        && let Some(context) = crypt.contexts.remove(&prev)
    {
        free_context_memory(memory, prev, context.der_guest);
    }
    let Some(index) = found else {
        return Ok(0);
    };
    let der = crypt.stores.get(&store).expect("store").certs[index].clone();
    create_context(
        state,
        memory,
        &mut crypt,
        store,
        index,
        encoding_filter,
        &der,
    )
}

pub(crate) fn cert_enum_certificates_in_store_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    store: u64,
    prev: u64,
) -> Result<u64, ExitReason> {
    enum_or_find(
        state,
        memory,
        teb,
        store,
        CERT_FIND_ANY,
        0,
        prev,
        X509_ASN_ENCODING,
    )
}

pub(crate) fn cert_find_certificate_in_store_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    store: u64,
    encoding: u64,
    find_flags: u64,
    find_type: u64,
    find_para: u64,
    prev: u64,
) -> Result<u64, ExitReason> {
    let _ = encoding;
    if find_flags != 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    enum_or_find(
        state,
        memory,
        teb,
        store,
        find_type as u32,
        find_para,
        prev,
        X509_ASN_ENCODING,
    )
}

pub(crate) fn cert_duplicate_certificate_context_typed(
    state: &ServicesState,
    teb: u64,
    context_guest: u64,
) -> Result<u64, ExitReason> {
    if context_guest == 0 {
        return Ok(0);
    }
    let mut crypt = state.crypt32.lock().expect("crypt32 state");
    let Some(context) = crypt.contexts.get_mut(&context_guest) else {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    };
    context.references = context.references.saturating_add(1);
    Ok(context_guest)
}

pub(crate) fn cert_free_certificate_context_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    context_guest: u64,
) -> Result<bool, ExitReason> {
    if context_guest == 0 {
        return Ok(true);
    }
    let mut crypt = state.crypt32.lock().expect("crypt32 state");
    let Some(context) = crypt.contexts.get_mut(&context_guest) else {
        return Ok(true);
    };
    context.references = context.references.saturating_sub(1);
    if context.references == 0 {
        let context = crypt.contexts.remove(&context_guest).expect("context");
        free_context_memory(memory, context_guest, context.der_guest);
    }
    Ok(true)
}

// The PKCS#7 message encoding bit is accepted in encoding-type fields but no
// PKCS#7 decoding exists; it is documented rather than rejected because the
// public contract treats the pair as a bitmask.
const _: u32 = PKCS_7_ASN_ENCODING;
const _: u32 = CRYPT_STRING_STRICT;
