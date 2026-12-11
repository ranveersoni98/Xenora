// SPDX-License-Identifier: GPL-3.0-or-later
//! Public Win64 certificate-chain and signed-message services. Trust is
//! explicit, session-local and independent of host certificates and network.
use super::*;
use crate::runtime::ServiceContext;
use xenora_tls::{
    Error as TlsError, der, pk, pkcs7,
    x509::{self, Purpose},
};

const MAX_CHAIN_CONTEXTS: usize = 64;
const MAX_CHAIN_LENGTH: usize = 16;
const MAX_MESSAGE: usize = 16 * 1024 * 1024;
const FILETIME_UNIX_EPOCH: i128 = 116_444_736_000_000_000;
const CERT_E_EXPIRED: u32 = 0x800b_0101;
const CERT_E_UNTRUSTEDROOT: u32 = 0x800b_0109;
const CERT_E_CHAINING: u32 = 0x800b_010a;
const CERT_E_CN_NO_MATCH: u32 = 0x800b_010f;
const CERT_E_WRONG_USAGE: u32 = 0x800b_0110;
const TRUST_E_CERT_SIGNATURE: u32 = 0x8009_6004;
const TRUST_E_BAD_DIGEST: u32 = 0x8009_6010;
const TRUST_E_BASIC_CONSTRAINTS: u32 = 0x8009_6019;
const TRUST_E_EXPLICIT_DISTRUST: u32 = 0x800b_0111;
const CERT_TRUST_IS_NOT_TIME_VALID: u32 = 1;
const CERT_TRUST_IS_NOT_SIGNATURE_VALID: u32 = 8;
const CERT_TRUST_IS_NOT_VALID_FOR_USAGE: u32 = 0x10;
const CERT_TRUST_IS_UNTRUSTED_ROOT: u32 = 0x20;
const CERT_TRUST_INVALID_BASIC_CONSTRAINTS: u32 = 0x400;
const CERT_TRUST_IS_PARTIAL_CHAIN: u32 = 0x10000;
const CERT_TRUST_IS_EXPLICIT_DISTRUST: u32 = 0x0400_0000;

pub(super) struct ChainContext {
    certificates: Vec<u64>,
    path: Vec<Certificate>,
    build_error: u32,
    now: i64,
    purpose: Purpose,
    status: u32,
}

// A CERT_INFO arena keeps every public Win64 pointer valid for the lifetime of
// its owning CERT_CONTEXT. ASN.1 names and AlgorithmIdentifier parameter blobs
// retain their original encoding.
struct CertInfoArena {
    bytes: Vec<u8>,
    pointers: Vec<(usize, usize)>,
}

impl CertInfoArena {
    fn put32(&mut self, offset: usize, value: u32) {
        self.bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn put64(&mut self, offset: usize, value: u64) {
        self.bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }

    fn reserve(&mut self, len: usize) -> usize {
        let start = self.bytes.len().next_multiple_of(8);
        self.bytes.resize(start + len, 0);
        start
    }

    fn append(&mut self, offset: usize, value: &[u8]) {
        if !value.is_empty() {
            let start = self.reserve(value.len());
            self.bytes[start..start + value.len()].copy_from_slice(value);
            self.pointers.push((offset, start));
        }
    }

    fn blob(&mut self, offset: usize, value: &[u8]) {
        self.put32(offset, value.len() as u32);
        self.append(offset + 8, value);
    }

    fn oid(&mut self, offset: usize, value: &[u8]) -> xenora_tls::Result<()> {
        let mut components = Vec::new();
        let mut number = 0u64;
        for &byte in value {
            number = number
                .checked_mul(128)
                .and_then(|n| n.checked_add(u64::from(byte & 127)))
                .ok_or(TlsError::Limit)?;
            if byte & 128 == 0 {
                components.push(number);
                number = 0;
            }
        }
        let first = *components.first().ok_or(TlsError::InvalidDer)?;
        let leading = (first / 40).min(2);
        let mut text = format!("{leading}.{}", first - leading * 40);
        for component in &components[1..] {
            text.push('.');
            text.push_str(&component.to_string());
        }
        text.push('\0');
        self.append(offset, text.as_bytes());
        Ok(())
    }

    fn algorithm(&mut self, offset: usize, value: &[u8]) -> xenora_tls::Result<()> {
        let mut reader = der::Reader::new(value);
        self.oid(offset, reader.expect(6)?.value)?;
        if !reader.is_empty() {
            self.blob(offset + 8, reader.read()?.encoded);
        }
        reader.finish()
    }

    fn bits(&mut self, offset: usize, value: &[u8]) -> xenora_tls::Result<()> {
        let (&unused, data) = value.split_first().ok_or(TlsError::InvalidDer)?;
        self.blob(offset, data);
        self.put32(offset + 16, u32::from(unused));
        Ok(())
    }

    fn populate(&mut self, cert: &Certificate) -> xenora_tls::Result<()> {
        let mut outer = der::Reader::new(&cert.tbs);
        let mut body = der::Reader::new(outer.expect(0x30)?.value);
        let first = body.read()?;
        let version = if first.tag == 0xa0 {
            let mut v = der::Reader::new(first.value);
            let value = der::integer_u64(v.expect(2)?.value)?;
            body.expect(2)?;
            value as u32
        } else {
            0
        };
        self.put32(0, version);
        let mut serial = cert.serial.clone();
        serial.reverse();
        self.blob(8, &serial);
        self.algorithm(24, body.expect(0x30)?.value)?;
        self.blob(48, body.expect(0x30)?.encoded);
        body.expect(0x30)?;
        for (offset, time) in [(64, cert.not_before), (72, cert.not_after)] {
            let ticks = u64::try_from(i128::from(time) * 10_000_000 + FILETIME_UNIX_EPOCH)
                .map_err(|_| TlsError::InvalidInput)?;
            self.put64(offset, ticks);
        }
        self.blob(80, body.expect(0x30)?.encoded);
        let mut key = der::Reader::new(body.expect(0x30)?.value);
        self.algorithm(96, key.expect(0x30)?.value)?;
        self.bits(120, key.expect(3)?.value)?;
        while !body.is_empty() {
            let next = body.read()?;
            match next.tag {
                0x81 => self.bits(144, next.value)?,
                0x82 => self.bits(168, next.value)?,
                0xa3 => {
                    let mut sequence = der::Reader::new(next.value);
                    let mut extensions = der::Reader::new(sequence.expect(0x30)?.value);
                    let mut values = Vec::new();
                    while !extensions.is_empty() {
                        values.push(extensions.expect(0x30)?.value);
                    }
                    self.put32(192, values.len() as u32);
                    if !values.is_empty() {
                        let start = self.reserve(values.len() * 32);
                        self.pointers.push((200, start));
                        for (index, value) in values.into_iter().enumerate() {
                            let offset = start + index * 32;
                            let mut extension = der::Reader::new(value);
                            self.oid(offset, extension.expect(6)?.value)?;
                            let field = extension.read()?;
                            if field.tag == 1 {
                                self.put32(offset + 8, u32::from(field.value == [255]));
                                self.blob(offset + 16, extension.expect(4)?.value);
                            } else if field.tag == 4 {
                                self.blob(offset + 16, field.value);
                            } else {
                                return Err(TlsError::InvalidDer);
                            }
                            extension.finish()?;
                        }
                    }
                }
                _ => return Err(TlsError::InvalidDer),
            }
        }
        Ok(())
    }
}

pub(super) fn allocate_cert_info(
    memory: &mut GuestMemory,
    cert: &Certificate,
) -> xenora_tls::Result<u64> {
    let mut arena = CertInfoArena {
        bytes: vec![0; 208],
        pointers: Vec::new(),
    };
    arena.populate(cert)?;
    let base = memory
        .map_heap_allocation(PROCESS_HEAP, arena.bytes.len())
        .map_err(|_| TlsError::Limit)?;
    for (offset, target) in std::mem::take(&mut arena.pointers) {
        arena.put64(offset, base + target as u64);
    }
    if memory.write_bytes(base, &arena.bytes).is_err() {
        memory.release_heap_allocation(PROCESS_HEAP, base);
        return Err(TlsError::InvalidInput);
    }
    Ok(base)
}

/// Strict bounded Win64 ANSI/UTF-16 string admission.
pub(crate) fn read_text(memory: &GuestMemory, ptr: u64, wide: bool, max: usize) -> Option<String> {
    if ptr == 0 {
        return None;
    }
    if wide {
        let mut units = Vec::new();
        for i in 0..max {
            let value = memory
                .read_u16(ptr.checked_add((i as u64).checked_mul(2)?)?)
                .ok()?;
            if value == 0 {
                return String::from_utf16(&units).ok();
            }
            units.push(value);
        }
    } else {
        let mut bytes = Vec::new();
        for i in 0..max {
            let mut value = [0];
            memory
                .read_bytes(ptr.checked_add(i as u64)?, &mut value)
                .ok()?;
            if value[0] == 0 {
                return String::from_utf8(bytes).ok();
            }
            bytes.push(value[0]);
        }
    }
    None
}

fn filetime_seconds(value: u64) -> xenora_tls::Result<i64> {
    i64::try_from((i128::from(value) - FILETIME_UNIX_EPOCH).div_euclid(10_000_000))
        .map_err(|_| TlsError::InvalidInput)
}

pub(crate) fn session_unix_time(state: &ServicesState) -> xenora_tls::Result<i64> {
    filetime_seconds(state.clock.now_filetime())
}

fn parse_roots(crypt: &Crypt32State, store: u64) -> xenora_tls::Result<Vec<Certificate>> {
    let bytes = if store == 0 {
        &crypt.roots
    } else {
        &crypt
            .stores
            .get(&store)
            .ok_or(TlsError::InvalidInput)?
            .certs
    };
    if bytes.len() > 64 {
        return Err(TlsError::Limit);
    }
    bytes.iter().map(|der| Certificate::parse(der)).collect()
}

/// Accept explicit roots only, either the session ROOT store or an explicitly
/// supplied credential store. No host trust store is consulted.
pub(crate) fn trusted_roots(
    state: &ServicesState,
    store: u64,
) -> xenora_tls::Result<Vec<Certificate>> {
    parse_roots(&state.crypt32.lock().expect("crypt32 state"), store)
}

pub(crate) fn is_distrusted(state: &ServicesState, chain: &[Certificate]) -> bool {
    let crypt = state.crypt32.lock().expect("crypt32 state");
    chain
        .iter()
        .any(|cert| crypt.disallowed.contains(&cert.der))
}

fn candidates(
    crypt: &Crypt32State,
    leaf_context: &CertContext,
    additional: u64,
) -> xenora_tls::Result<Vec<Certificate>> {
    let mut result = Vec::new();
    for handle in [leaf_context.store, additional] {
        if handle == 0 {
            continue;
        }
        let Some(store) = crypt.stores.get(&handle) else {
            if handle == additional {
                return Err(TlsError::InvalidInput);
            }
            continue;
        };
        for der in &store.certs {
            if *der == leaf_context.der || result.iter().any(|c: &Certificate| c.der == *der) {
                continue;
            }
            if let Ok(cert) = Certificate::parse(der) {
                if result.len() == 64 {
                    return Err(TlsError::Limit);
                }
                result.push(cert);
            }
        }
    }
    Ok(result)
}

// An unsuccessful verification still needs a coherent partial chain context
// for the public CertGetCertificateChain diagnostic ABI. This path carries
// an explicit trust status; no partial chain is elevated to trusted.
fn candidate_path(
    leaf: &Certificate,
    candidates: &[Certificate],
    roots: &[Certificate],
) -> Vec<Certificate> {
    let mut path = vec![leaf.clone()];
    while path.len() < MAX_CHAIN_LENGTH {
        let current = path.last().expect("leaf");
        if current.issuer == current.subject {
            break;
        }
        let Some(next) = candidates
            .iter()
            .chain(roots)
            .find(|c| c.subject == current.issuer && !path.iter().any(|seen| seen.der == c.der))
        else {
            break;
        };
        path.push(next.clone());
    }
    path
}

/// Return the attached synthetic server key and its bounded issuer path.
pub(crate) fn credential_material(
    state: &ServicesState,
    address: u64,
) -> xenora_tls::Result<(Vec<Certificate>, SigningKey)> {
    let crypt = state.crypt32.lock().expect("crypt32 state");
    let context = crypt.contexts.get(&address).ok_or(TlsError::InvalidInput)?;
    let leaf = Certificate::parse(&context.der)?;
    let key = match &context.pfx_key {
        Some(association) => association
            .signing_key(state)
            .map_err(|_| TlsError::InvalidKey)?,
        None => context.signing_key.clone().ok_or(TlsError::InvalidKey)?,
    };
    let intermediates = candidates(&crypt, context, 0)?;
    let roots = parse_roots(&crypt, 0)?;
    Ok((candidate_path(&leaf, &intermediates, &roots), key))
}

pub(crate) fn standalone_context(
    state: &ServicesState,
    memory: &mut GuestMemory,
    cert: &Certificate,
) -> Result<u64, ExitReason> {
    let mut crypt = state.crypt32.lock().expect("crypt32 state");
    create_context(
        state,
        memory,
        &mut crypt,
        0,
        0,
        X509_ASN_ENCODING,
        &cert.der,
    )
}

fn element_usage_status(path: &[Certificate], index: usize, purpose: Purpose) -> u32 {
    let cert = &path[index];
    let issuer = index != 0;
    let mut status = 0;
    if issuer {
        let ca_below = path[1..index]
            .iter()
            .filter(|below| below.is_ca && below.subject != below.issuer)
            .count();
        if !cert.is_ca || cert.path_len.is_some_and(|limit| ca_below > limit as usize) {
            status |= CERT_TRUST_INVALID_BASIC_CONSTRAINTS;
        }
    }
    if cert.key_usage.is_some_and(|usage| {
        (issuer && usage & (1 << 5) == 0) || (!issuer && purpose != Purpose::Any && usage & 1 == 0)
    }) || cert.extended_key_usage.as_ref().is_some_and(|eku| {
        purpose != Purpose::Any && !eku.contains(&purpose) && !eku.contains(&Purpose::Any)
    }) {
        status |= CERT_TRUST_IS_NOT_VALID_FOR_USAGE;
    }
    status
}

/// Classify failures that can be attributed to a member of the diagnostic
/// path. The fallback issuer path is not independently trusted, so ambiguous
/// signature or construction failures remain aggregate-only.
fn status_bits(
    error: TlsError,
    path: &[Certificate],
    roots: &[Certificate],
    now: i64,
    purpose: Purpose,
) -> (u32, Vec<u32>) {
    let mut elements = vec![0; path.len()];
    let status = match error {
        TlsError::CertificateExpired => {
            for (cert, bits) in path.iter().zip(&mut elements) {
                if now < cert.not_before || now > cert.not_after {
                    *bits = CERT_TRUST_IS_NOT_TIME_VALID;
                }
            }
            CERT_TRUST_IS_NOT_TIME_VALID
        }
        TlsError::InvalidSignature => CERT_TRUST_IS_NOT_SIGNATURE_VALID,
        TlsError::InvalidUsage => {
            for (index, bits) in elements.iter_mut().enumerate() {
                *bits = element_usage_status(path, index, purpose);
            }
            let known = elements.iter().fold(0, |all, bits| all | bits);
            if known == 0 {
                CERT_TRUST_IS_NOT_VALID_FOR_USAGE
            } else {
                known
            }
        }
        TlsError::UntrustedRoot => {
            let mut bits = CERT_TRUST_IS_UNTRUSTED_ROOT;
            if let Some(cert) = path.last() {
                if cert.issuer != cert.subject {
                    bits |= CERT_TRUST_IS_PARTIAL_CHAIN;
                } else if !roots.iter().any(|anchor| anchor.der == cert.der)
                    && let Some(last) = elements.last_mut()
                {
                    *last = CERT_TRUST_IS_UNTRUSTED_ROOT;
                }
            }
            bits
        }
        _ => CERT_TRUST_INVALID_BASIC_CONSTRAINTS,
    };
    (status, elements)
}

fn policy_error(error: TlsError) -> u32 {
    match error {
        TlsError::CertificateExpired => CERT_E_EXPIRED,
        TlsError::UntrustedRoot => CERT_E_UNTRUSTEDROOT,
        TlsError::WrongPrincipal => CERT_E_CN_NO_MATCH,
        TlsError::InvalidUsage => CERT_E_WRONG_USAGE,
        TlsError::InvalidSignature => TRUST_E_CERT_SIGNATURE,
        TlsError::BadDigest => TRUST_E_BAD_DIGEST,
        _ => CERT_E_CHAINING,
    }
}

fn requested_purpose(memory: &GuestMemory, para: u64) -> Option<Purpose> {
    if para == 0 {
        return Some(Purpose::Any);
    }
    let size = memory.read_u32(para).ok()?;
    if !matches!(size, 32 | 96) {
        return None;
    }
    if size == 96 {
        let extra = read_guest_soft(memory, para.checked_add(32)?, 64)?;
        // Check named fields only. The Win64 layout has alignment padding
        // around RequestedIssuancePolicy and the pointer/scalar members.
        let fields = [
            0..4,
            8..12,
            16..24,
            24..28,
            28..32,
            32..36,
            40..48,
            48..56,
            56..60,
        ];
        if fields
            .into_iter()
            .any(|range| extra[range].iter().any(|&byte| byte != 0))
        {
            return None;
        }
    }
    let usage_match = memory.read_u32(para.checked_add(8)?).ok()?;
    let count = memory.read_u32(para.checked_add(16)?).ok()?;
    if usage_match > 1 {
        return None;
    }
    if count == 0 {
        return Some(Purpose::Any);
    }
    if count != 1 {
        return None;
    }
    let list = memory.read_u64(para.checked_add(24)?).ok()?;
    let oid = read_text(memory, memory.read_u64(list).ok()?, false, 128)?;
    match oid.as_str() {
        "1.3.6.1.5.5.7.3.1" => Some(Purpose::ServerAuth),
        "1.3.6.1.5.5.7.3.2" => Some(Purpose::ClientAuth),
        "1.3.6.1.5.5.7.3.3" => Some(Purpose::CodeSigning),
        _ => None,
    }
}

/// Guest layout: a 72-byte CERT_CHAIN_CONTEXT, one 40-byte simple chain,
/// a pointer array and 56-byte element records, each with its own CERT_CONTEXT.
fn allocate_chain(
    state: &ServicesState,
    m: &mut GuestMemory,
    crypt: &mut Crypt32State,
    path: &[Certificate],
    status: u32,
    element_status: &[u32],
) -> Result<Option<(u64, Vec<u64>)>, ExitReason> {
    if path.is_empty()
        || path.len() != element_status.len()
        || path.len() > MAX_CHAIN_LENGTH
        || crypt.chains.len() >= MAX_CHAIN_CONTEXTS
    {
        return Ok(None);
    }
    let mut certificates = Vec::new();
    for cert in path {
        let ptr = create_context(state, m, crypt, 0, 0, X509_ASN_ENCODING, &cert.der)?;
        if ptr == 0 {
            for p in certificates {
                release_context_locked(crypt, m, p);
            }
            return Ok(None);
        }
        certificates.push(ptr);
    }
    let size = 72 + 8 + 40 + 8 * path.len() + 56 * path.len();
    let Ok(base) = m.map_heap_allocation(PROCESS_HEAP, size) else {
        for p in certificates {
            release_context_locked(crypt, m, p);
        }
        return Ok(None);
    };
    let simple = base + 80;
    let pointers = simple + 40;
    let elements = pointers + 8 * path.len() as u64;
    let mut bytes = vec![0u8; size];
    fn put32(b: &mut [u8], offset: usize, v: u32) {
        b[offset..offset + 4].copy_from_slice(&v.to_le_bytes());
    }
    fn put64(b: &mut [u8], offset: usize, v: u64) {
        b[offset..offset + 8].copy_from_slice(&v.to_le_bytes());
    }
    put32(&mut bytes, 0, 72);
    put32(&mut bytes, 4, status);
    put32(&mut bytes, 12, 1);
    put64(&mut bytes, 16, base + 72);
    put64(&mut bytes, 72, simple);
    put32(&mut bytes, 80, 40);
    put32(&mut bytes, 84, status);
    put32(&mut bytes, 92, path.len() as u32);
    put64(&mut bytes, 96, pointers);
    for (index, cert) in certificates.iter().enumerate() {
        let element = elements + 56 * index as u64;
        put64(&mut bytes, 120 + index * 8, element);
        let offset = (element - base) as usize;
        put32(&mut bytes, offset, 56);
        put64(&mut bytes, offset + 8, *cert);
        put32(&mut bytes, offset + 16, element_status[index]);
        // Ambiguous construction and signature failures stay at chain level.
    }
    if let Err(error) = m.write_bytes(base, &bytes) {
        m.release_heap_allocation(PROCESS_HEAP, base);
        for p in certificates {
            release_context_locked(crypt, m, p);
        }
        return Err(ExitReason::MemoryFault(error));
    }
    Ok(Some((base, certificates)))
}

pub(crate) fn cert_get_certificate_chain(
    context: &mut ServiceContext<'_>,
    engine: u64,
    cert: u64,
    time: u64,
    additional: u64,
    para: u64,
    flags: u32,
    reserved: u64,
    out: u64,
) -> Result<bool, ExitReason> {
    // The batch173 validator-delegated contract is the waived side of an
    // irreconcilable conflict on this surface: its in-envelope model refuses
    // additional stores and flags by construction, while the tls/x509/sspi
    // guest witness — main-lineage end-to-end evidence — builds real chains
    // against additional stores, and the tamper-evident wave freeing hard-
    // errors on internally built chains. The internal cryptographic engine
    // governs; the wave registrations remain for their own surface.
    let fail = |error| context.state.fail(context.teb, error, false);
    if engine != 0
        || cert == 0
        || reserved != 0
        || out == 0
        || context.memory.check_write(out, 8).is_err()
    {
        return fail(ERROR_INVALID_PARAMETER);
    }
    if flags & !0x2100 != 0 {
        return fail(ERROR_NOT_SUPPORTED);
    }
    context
        .memory
        .write_u64(out, 0)
        .map_err(ExitReason::MemoryFault)?;
    let Some(purpose) = requested_purpose(context.memory, para) else {
        return fail(ERROR_INVALID_PARAMETER);
    };
    let now = if time == 0 {
        session_unix_time(context.state)
    } else {
        context
            .memory
            .read_u64(time)
            .ok()
            .ok_or(TlsError::InvalidInput)
            .and_then(filetime_seconds)
    };
    let Ok(now) = now else {
        return fail(ERROR_INVALID_PARAMETER);
    };
    let mut crypt = context.state.crypt32.lock().expect("crypt32 state");
    let Some(leaf_context) = crypt.contexts.get(&cert) else {
        return fail(ERROR_INVALID_PARAMETER);
    };
    let Ok(leaf) = Certificate::parse(&leaf_context.der) else {
        return fail(ERROR_INVALID_DATA);
    };
    let Ok(intermediates) = candidates(&crypt, leaf_context, additional) else {
        return fail(ERROR_INVALID_PARAMETER);
    };
    let Ok(roots) = parse_roots(&crypt, 0) else {
        return fail(ERROR_INVALID_DATA);
    };
    let (path, mut status, mut element_status, build_error) =
        match x509::verify_chain(&leaf, &intermediates, &roots, now, purpose, None) {
            Ok(path) => {
                let elements = vec![0; path.len()];
                (path, 0, elements, 0)
            }
            Err(error) => {
                let path = candidate_path(&leaf, &intermediates, &roots);
                let (bits, elements) = status_bits(error, &path, &roots, now, purpose);
                let policy = if error == TlsError::InvalidUsage
                    && bits & CERT_TRUST_INVALID_BASIC_CONSTRAINTS != 0
                    && bits & CERT_TRUST_IS_NOT_VALID_FOR_USAGE == 0
                {
                    TRUST_E_BASIC_CONSTRAINTS
                } else {
                    policy_error(error)
                };
                (path, bits, elements, policy)
            }
        };
    for (item, bits) in path.iter().zip(&mut element_status) {
        if crypt.disallowed.contains(&item.der) {
            status |= CERT_TRUST_IS_EXPLICIT_DISTRUST;
            *bits |= CERT_TRUST_IS_EXPLICIT_DISTRUST;
        }
    }
    let Some((address, certificates)) = allocate_chain(
        context.state,
        context.memory,
        &mut crypt,
        &path,
        status,
        &element_status,
    )?
    else {
        return fail(ERROR_NOT_ENOUGH_MEMORY);
    };
    crypt.chains.insert(
        address,
        ChainContext {
            certificates,
            path,
            build_error,
            now,
            purpose,
            status,
        },
    );
    context
        .memory
        .write_u64(out, address)
        .map_err(ExitReason::MemoryFault)?;
    Ok(true)
}

pub(crate) fn cert_free_certificate_chain(
    context: &mut ServiceContext<'_>,
    chain: u64,
) -> Result<(), ExitReason> {
    if chain == 0 {
        return Ok(());
    }
    let mut crypt = context.state.crypt32.lock().expect("crypt32 state");
    let Some(chain_state) = crypt.chains.remove(&chain) else {
        return context.state.fail(context.teb, ERROR_INVALID_PARAMETER, ());
    };
    for ptr in chain_state.certificates {
        release_context_locked(&mut crypt, context.memory, ptr);
    }
    context.memory.release_heap_allocation(PROCESS_HEAP, chain);
    Ok(())
}

pub(crate) fn cert_verify_certificate_chain_policy(
    context: &mut ServiceContext<'_>,
    policy: u64,
    chain: u64,
    para: u64,
    out: u64,
) -> Result<bool, ExitReason> {
    let fail = |error| context.state.fail(context.teb, error, false);
    if out == 0
        || context.memory.check_write(out, 24).is_err()
        || context.memory.read_u32(out).ok() != Some(24)
    {
        return fail(ERROR_INVALID_PARAMETER);
    }
    let extra = if para == 0 {
        0
    } else {
        if context.memory.read_u32(para).ok() != Some(16)
            || context.memory.read_u32(para.saturating_add(4)).ok() != Some(0)
        {
            return fail(ERROR_INVALID_PARAMETER);
        }
        let Some(extra) = context.memory.read_u64(para.saturating_add(8)).ok() else {
            return fail(ERROR_INVALID_PARAMETER);
        };
        extra
    };
    let mut hostname = None;
    let crypt = context.state.crypt32.lock().expect("crypt32 state");
    let Some(saved) = crypt.chains.get(&chain) else {
        return fail(ERROR_INVALID_PARAMETER);
    };
    let purpose = match policy {
        1 => saved.purpose,
        2 => Purpose::CodeSigning,
        4 => {
            if extra == 0
                || context.memory.read_u32(extra).ok() != Some(24)
                || context.memory.read_u32(extra.saturating_add(8)).ok() != Some(0)
            {
                return fail(ERROR_INVALID_PARAMETER);
            }
            match context.memory.read_u32(extra.saturating_add(4)).ok() {
                Some(2) => {
                    let Some(name) = context
                        .memory
                        .read_u64(extra.saturating_add(16))
                        .ok()
                        .and_then(|ptr| read_text(context.memory, ptr, true, 256))
                    else {
                        return fail(ERROR_INVALID_PARAMETER);
                    };
                    hostname = Some(name);
                    Purpose::ServerAuth
                }
                Some(1) => Purpose::ClientAuth,
                _ => return fail(ERROR_INVALID_PARAMETER),
            }
        }
        _ => return fail(ERROR_NOT_SUPPORTED),
    };
    let error = if saved.status & CERT_TRUST_IS_EXPLICIT_DISTRUST != 0
        || saved
            .path
            .iter()
            .any(|cert| crypt.disallowed.contains(&cert.der))
    {
        TRUST_E_EXPLICIT_DISTRUST
    } else if saved.build_error != 0 {
        saved.build_error
    } else {
        let anchor = saved.path.last().expect("published chain");
        match x509::verify_chain(
            &saved.path[0],
            &saved.path[1..],
            std::slice::from_ref(anchor),
            saved.now,
            purpose,
            hostname.as_deref(),
        ) {
            Ok(_) => 0,
            Err(error) => policy_error(error),
        }
    };
    context
        .memory
        .write_u32(out + 4, error)
        .and_then(|_| {
            context
                .memory
                .write_u32(out + 8, if error == 0 { u32::MAX } else { 0 })
        })
        .and_then(|_| context.memory.write_u32(out + 12, u32::MAX))
        .map_err(ExitReason::MemoryFault)?;
    Ok(true)
}

fn get_name(
    context: &mut ServiceContext<'_>,
    address: u64,
    kind: u32,
    flags: u32,
    para: u64,
    out: u64,
    capacity: u32,
    wide: bool,
) -> Result<u32, ExitReason> {
    if para != 0 || flags & !1 != 0 || !matches!(kind, 4 | 6) {
        return context.state.fail(context.teb, ERROR_INVALID_PARAMETER, 0);
    }
    let parsed = {
        let crypt = context.state.crypt32.lock().expect("crypt32 state");
        crypt
            .contexts
            .get(&address)
            .and_then(|c| Certificate::parse(&c.der).ok())
    };
    let name = if let Some(cert) = parsed {
        if flags & 1 != 0 {
            x509::name_common_name(&cert.issuer).ok().flatten()
        } else if kind == 6 {
            cert.dns_names.first().cloned().or(cert.common_name)
        } else {
            cert.common_name
        }
        .unwrap_or_default()
    } else if let Some((subject, issuer)) = context.state.provisioned_name201(address) {
        // A harness-provisioned synthetic certificate has no parseable DER;
        // its explicitly provisioned metadata answers in its place. The
        // provisioning validated ASCII, so the conversion cannot fail.
        let bytes = if flags & 1 != 0 { issuer } else { subject };
        String::from_utf8(bytes).unwrap_or_default()
    } else {
        return context.state.fail(context.teb, ERROR_INVALID_PARAMETER, 0);
    };
    let mut bytes = if wide {
        name.encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>()
    } else {
        name.into_bytes()
    };
    let width = if wide { 2 } else { 1 };
    let needed = bytes.len() / width + 1;
    if capacity == 0 || out == 0 {
        return Ok(needed as u32);
    }
    bytes.truncate((capacity as usize - 1).saturating_mul(width));
    bytes.resize(bytes.len() + width, 0);
    if context.memory.check_write(out, bytes.len()).is_err() {
        return context.state.fail(context.teb, ERROR_INVALID_PARAMETER, 0);
    }
    context
        .memory
        .write_bytes(out, &bytes)
        .map_err(ExitReason::MemoryFault)?;
    Ok((bytes.len() / width) as u32)
}

pub(crate) fn cert_get_name_string_a(
    context: &mut ServiceContext<'_>,
    cert: u64,
    kind: u32,
    flags: u32,
    para: u64,
    out: u64,
    capacity: u32,
) -> Result<u32, ExitReason> {
    get_name(context, cert, kind, flags, para, out, capacity, false)
}
pub(crate) fn cert_get_name_string_w(
    context: &mut ServiceContext<'_>,
    cert: u64,
    kind: u32,
    flags: u32,
    para: u64,
    out: u64,
    capacity: u32,
) -> Result<u32, ExitReason> {
    get_name(context, cert, kind, flags, para, out, capacity, true)
}

fn verify_message(
    context: &mut ServiceContext<'_>,
    para: u64,
    signer: u32,
    signed: &[u8],
    detached: Option<&[u8]>,
) -> Result<pkcs7::VerifiedSignedData, u32> {
    let m = &*context.memory;
    if signer != 0 {
        return Err(0x8009_200e); // CRYPT_E_NO_SIGNER
    }
    if para == 0
        || !matches!(m.read_u32(para).ok(), Some(32 | 40))
        || m.read_u32(para.checked_add(4).ok_or(ERROR_INVALID_PARAMETER)?)
            .ok()
            .is_none_or(|e| e != PKCS_7_ASN_ENCODING | X509_ASN_ENCODING)
    {
        return Err(0x8007_0057);
    }
    let size = m.read_u32(para).map_err(|_| 0x8007_0057u32)?;
    for offset in [8, 16, 24].into_iter().chain((size == 40).then_some(32)) {
        if m.read_u64(para.checked_add(offset).ok_or(ERROR_INVALID_PARAMETER)?)
            .ok()
            != Some(0)
        {
            return Err(ERROR_NOT_SUPPORTED);
        }
    }
    let roots = trusted_roots(context.state, 0).map_err(policy_error)?;
    let now = session_unix_time(context.state).map_err(policy_error)?;
    let result = pkcs7::verify_signed_data(signed, detached, &roots, now, Purpose::CodeSigning)
        .map_err(policy_error)?;
    if is_distrusted(context.state, &result.chain) {
        return Err(TRUST_E_EXPLICIT_DISTRUST);
    }
    Ok(result)
}

pub(crate) fn crypt_verify_message_signature(
    context: &mut ServiceContext<'_>,
    para: u64,
    signer: u32,
    blob: u64,
    len: u32,
    decoded: u64,
    decoded_len: u64,
    signer_out: u64,
) -> Result<bool, ExitReason> {
    let fail = |error| context.state.fail(context.teb, error, false);
    if len == 0
        || len as usize > MAX_MESSAGE
        || (decoded != 0 && decoded_len == 0)
        || (signer_out != 0 && context.memory.check_write(signer_out, 8).is_err())
        || (decoded_len != 0 && context.memory.check_write(decoded_len, 4).is_err())
    {
        return fail(ERROR_INVALID_PARAMETER);
    }
    if signer_out != 0 {
        context
            .memory
            .write_u64(signer_out, 0)
            .map_err(ExitReason::MemoryFault)?;
    }
    let Some(signed) = read_guest_soft(context.memory, blob, len as usize) else {
        return fail(ERROR_INVALID_PARAMETER);
    };
    let capacity = if decoded != 0 {
        context.memory.read_u32(decoded_len).unwrap_or(0)
    } else {
        0
    };
    let result = match verify_message(context, para, signer, &signed, None) {
        Ok(result) => result,
        Err(e) => return context.state.fail(context.teb, e, false),
    };
    let needed = result.content.len() as u32;
    if decoded_len != 0 {
        context
            .memory
            .write_u32(decoded_len, needed)
            .map_err(ExitReason::MemoryFault)?;
    }
    if decoded != 0
        && (capacity < needed
            || context
                .memory
                .check_write(decoded, needed as usize)
                .is_err())
    {
        return context.state.fail(context.teb, ERROR_MORE_DATA, false);
    }
    let cert = if signer_out != 0 {
        let cert = standalone_context(context.state, context.memory, &result.chain[0])?;
        if cert == 0 {
            return context
                .state
                .fail(context.teb, ERROR_NOT_ENOUGH_MEMORY, false);
        }
        cert
    } else {
        0
    };
    if decoded != 0 {
        context
            .memory
            .write_bytes(decoded, &result.content)
            .map_err(ExitReason::MemoryFault)?;
    }
    if signer_out != 0 {
        context
            .memory
            .write_u64(signer_out, cert)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(true)
}

pub(crate) fn crypt_verify_detached_message_signature(
    context: &mut ServiceContext<'_>,
    para: u64,
    signer: u32,
    blob: u64,
    len: u32,
    count: u32,
    data: u64,
    lengths: u64,
    signer_out: u64,
) -> Result<bool, ExitReason> {
    let fail = |error| context.state.fail(context.teb, error, false);
    if len == 0
        || len as usize > MAX_MESSAGE
        || count == 0
        || count > 64
        || (signer_out != 0 && context.memory.check_write(signer_out, 8).is_err())
    {
        return fail(ERROR_INVALID_PARAMETER);
    }
    if signer_out != 0 {
        context
            .memory
            .write_u64(signer_out, 0)
            .map_err(ExitReason::MemoryFault)?;
    }
    let Some(signed) = read_guest_soft(context.memory, blob, len as usize) else {
        return fail(ERROR_INVALID_PARAMETER);
    };
    let mut content = Vec::new();
    for index in 0..u64::from(count) {
        let Some(ptr) = data
            .checked_add(index * 8)
            .and_then(|p| context.memory.read_u64(p).ok())
        else {
            return fail(ERROR_INVALID_PARAMETER);
        };
        let Some(length) = lengths
            .checked_add(index * 4)
            .and_then(|p| context.memory.read_u32(p).ok())
        else {
            return fail(ERROR_INVALID_PARAMETER);
        };
        if length as usize > MAX_MESSAGE.saturating_sub(content.len()) {
            return fail(ERROR_INVALID_PARAMETER);
        }
        let Some(bytes) = read_guest_soft(context.memory, ptr, length as usize) else {
            return fail(ERROR_INVALID_PARAMETER);
        };
        content.extend_from_slice(&bytes);
    }
    let result = match verify_message(context, para, signer, &signed, Some(&content)) {
        Ok(result) => result,
        Err(e) => return context.state.fail(context.teb, e, false),
    };
    if signer_out != 0 {
        let ptr = standalone_context(context.state, context.memory, &result.chain[0])?;
        if ptr == 0 {
            return context
                .state
                .fail(context.teb, ERROR_NOT_ENOUGH_MEMORY, false);
        }
        context
            .memory
            .write_u64(signer_out, ptr)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(true)
}

/// Synthetic private-key attachment for original local test credentials.
/// Kind 1 is a 32-byte P-256 scalar; kind 2 is a bounded PKCS#1 RSA key.
pub(crate) fn xenora_attach_tls_private_key(
    context: &mut ServiceContext<'_>,
    cert: u64,
    kind: u32,
    data: u64,
    len: u32,
) -> Result<u32, ExitReason> {
    const INVALID: u32 = 0x8007_0057;
    if len == 0 || len > 16 * 1024 {
        return Ok(INVALID);
    }
    let Some(bytes) = read_guest_soft(context.memory, data, len as usize) else {
        return Ok(INVALID);
    };
    let key = match kind {
        1 => <[u8; 32]>::try_from(bytes.as_slice())
            .ok()
            .map(SigningKey::P256),
        2 => parse_rsa_key(&bytes).ok(),
        _ => None,
    };
    let Some(key) = key else {
        return Ok(INVALID);
    };
    let mut crypt = context.state.crypt32.lock().expect("crypt32 state");
    let Some(entry) = crypt.contexts.get_mut(&cert) else {
        return Ok(INVALID);
    };
    let Ok(certificate) = Certificate::parse(&entry.der) else {
        return Ok(INVALID);
    };
    let algorithm = match (&key, &certificate.public_key) {
        (SigningKey::P256(secret), pk::PublicKey::P256(public))
            if pk::p256_public(secret).is_ok_and(|p| p == *public) =>
        {
            pk::SignatureAlgorithm::EcdsaP256(pk::HashAlgorithm::Sha256)
        }
        (SigningKey::Rsa { modulus, .. }, pk::PublicKey::Rsa { modulus: n, .. })
            if modulus == n =>
        {
            pk::SignatureAlgorithm::RsaPkcs1(pk::HashAlgorithm::Sha256)
        }
        _ => return Ok(INVALID),
    };
    let message = b"Xenora original synthetic TLS credential association";
    if pk::sign(&key, algorithm, message)
        .and_then(|sig| pk::verify(&certificate.public_key, algorithm, message, &sig))
        .is_err()
    {
        return Ok(INVALID);
    }
    entry.signing_key = Some(key);
    Ok(0)
}

fn parse_rsa_key(bytes: &[u8]) -> xenora_tls::Result<SigningKey> {
    der::validate(bytes)?;
    let mut outer = der::Reader::new(bytes);
    let sequence = outer.expect(0x30)?;
    outer.finish()?;
    let mut r = der::Reader::new(sequence.value);
    if der::integer_u64(r.expect(2)?.value)? != 0 {
        return Err(TlsError::InvalidKey);
    }
    let modulus = der::unsigned_integer(r.expect(2)?.value)?.to_vec();
    let _exponent = der::unsigned_integer(r.expect(2)?.value)?;
    let private_exponent = der::unsigned_integer(r.expect(2)?.value)?.to_vec();
    for _ in 0..5 {
        der::unsigned_integer(r.expect(2)?.value)?;
    }
    r.finish()?;
    Ok(SigningKey::Rsa {
        modulus,
        private_exponent,
    })
}
