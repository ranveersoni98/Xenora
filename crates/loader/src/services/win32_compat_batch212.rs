// SPDX-License-Identifier: GPL-3.0-or-later
//! Read-only guest queries backed by an independently trusted host provider.
//! No license data is synthesized, no signature success is inferred from
//! filenames, and no host path is opened on behalf of guest code.
use super::ServicesState;
use crate::{
    cpu::ExitReason,
    imports::{ImportRegistry, ServiceStatus, Win64Args},
    memory::GuestMemory,
};
use std::sync::Arc;

const INVALID: u32 = 0xc000000d;
const ACCESS: u32 = 0xc0000005;
const SMALL: u32 = 0xc0000023;
const NOT_SUPPORTED: u32 = 0xc00000bb;
const TRUST_PROVIDER_UNKNOWN: u32 = 0x800b0001;
const TRUST_ACTION_UNKNOWN: u32 = 0x800b0002;
const TRUST_SUBJECT_UNKNOWN: u32 = 0x800b0003;
const TRUST_NOT_TRUSTED: u32 = 0x800b0004;
const INVALID_ARG: u32 = 0x80070057;
const AUTHENTICODE: [u8; 16] = [
    0x6b, 0xc5, 0xaa, 0, 0x44, 0xcd, 0xd0, 0x11, 0x8c, 0xc2, 0, 0xc0, 0x4f, 0xc2, 0x95, 0xee,
];
const MAX_VALUE: usize = 65536;
const MAX_PATH: usize = 1024;

// Only host integration code may install these providers; there is no guest
// setter. Provider errors are propagated, not converted into successful calls.
type LicenseReader = Arc<dyn Fn(&str) -> Result<(u32, Vec<u8>), u32> + Send + Sync>;
type TrustVerifier = Arc<dyn Fn(&[u8], u32, u32) -> Result<(), u32> + Send + Sync>;
#[derive(Default)]
pub(super) struct Providers212 {
    license: Option<LicenseReader>,
    trust: Option<TrustVerifier>,
}
impl ServicesState {
    /// Connect a read-only, independently authenticated licensing database.
    /// The provider must supply actual values for the current authorized
    /// environment, not inferred or fabricated entitlement records.
    pub fn install_license_reader212(
        &self,
        provider: impl Fn(&str) -> Result<(u32, Vec<u8>), u32> + Send + Sync + 'static,
    ) {
        self.providers212
            .lock()
            .expect("security providers")
            .license = Some(Arc::new(provider));
    }
    /// Connect an independent Authenticode verifier. It receives exact file
    /// bytes and the requested revocation options and provider flags. Ok(())
    /// requires verified signature, digest, chain, and applicable trust policy.
    /// Without such a provider, WinVerifyTrust cannot report success.
    pub fn install_authenticode_verifier212(
        &self,
        provider: impl Fn(&[u8], u32, u32) -> Result<(), u32> + Send + Sync + 'static,
    ) {
        self.providers212.lock().expect("security providers").trust = Some(Arc::new(provider));
    }
}
fn read_counted(m: &GuestMemory, p: u64) -> Option<String> {
    if p == 0 || !m.can_read(p, 16) {
        return None;
    }
    let n = m.read_u16(p).ok()? as usize;
    let max = m.read_u16(p + 2).ok()? as usize;
    let ptr = m.read_u64(p + 8).ok()?;
    if n == 0 || n % 2 != 0 || n > max || n > 2048 || ptr == 0 || !m.can_read(ptr, n) {
        return None;
    }
    let mut bytes = vec![0; n];
    m.read_bytes(ptr, &mut bytes).ok()?;
    let units = bytes
        .chunks_exact(2)
        .map(|v| u16::from_le_bytes([v[0], v[1]]))
        .collect::<Vec<_>>();
    let name = String::from_utf16(&units).ok()?;
    (!name.contains('\0')).then_some(name)
}
fn overlap(a: u64, an: usize, b: u64, bn: usize) -> bool {
    if an == 0 || bn == 0 {
        return false;
    }
    let (Some(ae), Some(be)) = (a.checked_add(an as u64), b.checked_add(bn as u64)) else {
        return true;
    };
    a < be && b < ae
}
fn license_query(s: &ServicesState, a: &Win64Args, m: &mut GuestMemory) -> Result<u64, ExitReason> {
    let Some(name) = read_counted(m, a.rcx) else {
        return Ok(INVALID as u64);
    };
    let result = a.get(4, m).map_err(ExitReason::MemoryFault)?;
    let cap = a.r9 as u32 as usize;
    if result == 0 || (a.r8 == 0 && cap != 0) {
        return Ok(INVALID as u64);
    }
    if !m.can_write(result, 4) || (a.rdx != 0 && !m.can_write(a.rdx, 4)) {
        return Ok(ACCESS as u64);
    }
    if a.rdx != 0 && overlap(result, 4, a.rdx, 4) {
        return Ok(INVALID as u64);
    }
    let provider = s
        .providers212
        .lock()
        .expect("security providers")
        .license
        .clone();
    let Some(provider) = provider else {
        return Ok(NOT_SUPPORTED as u64);
    };
    let (kind, data) = match provider(&name) {
        Ok(v) => v,
        Err(e) => return Ok(if e == 0 { NOT_SUPPORTED } else { e } as u64),
    };
    if data.len() > MAX_VALUE
        || !matches!(kind, 1 | 2 | 3 | 4 | 7 | 11)
        || (kind == 4 && data.len() != 4)
        || (kind == 11 && data.len() != 8)
    {
        return Ok(INVALID as u64);
    }
    let n = data.len();
    if n > cap {
        m.write_u32(result, n as u32)
            .map_err(ExitReason::MemoryFault)?;
        return Ok(SMALL as u64);
    }
    if n != 0 && (a.r8 == 0 || !m.can_write(a.r8, n)) {
        return Ok(ACCESS as u64);
    }
    if overlap(a.r8, n, result, 4) || (a.rdx != 0 && overlap(a.r8, n, a.rdx, 4)) {
        return Ok(INVALID as u64);
    }
    if n != 0 {
        m.write_bytes(a.r8, &data)
            .map_err(ExitReason::MemoryFault)?;
    }
    if a.rdx != 0 {
        m.write_u32(a.rdx, kind).map_err(ExitReason::MemoryFault)?;
    }
    m.write_u32(result, n as u32)
        .map_err(ExitReason::MemoryFault)?;
    Ok(0)
}
fn read_path(m: &GuestMemory, p: u64) -> Option<String> {
    if p == 0 {
        return None;
    }
    let mut units = Vec::new();
    for i in 0..MAX_PATH {
        let x = m.read_u16(p.checked_add(2 * i as u64)?).ok()?;
        if x == 0 {
            let path = String::from_utf16(&units).ok()?.replace('/', "\\");
            let rest = path
                .strip_prefix("C:\\")
                .or_else(|| path.strip_prefix("c:\\"))?;
            if rest.is_empty()
                || rest.split('\\').any(|c| {
                    c.is_empty()
                        || c == "."
                        || c == ".."
                        || c.contains(':')
                        || c.chars().any(char::is_control)
                })
            {
                return None;
            }
            return Some(path);
        }
        units.push(x);
    }
    None
}
fn verify(s: &ServicesState, a: &Win64Args, m: &GuestMemory) -> u32 {
    if a.rdx == 0 || a.r8 == 0 || !m.can_read(a.rdx, 16) || !m.can_read(a.r8, 4) {
        return INVALID_ARG;
    }
    let mut guid = [0; 16];
    if m.read_bytes(a.rdx, &mut guid).is_err() {
        return INVALID_ARG;
    }
    if guid != AUTHENTICODE {
        return TRUST_ACTION_UNKNOWN;
    }
    let p = a.r8;
    let Ok(size) = m.read_u32(p) else {
        return INVALID_ARG;
    };
    if !matches!(size, 80 | 88) || !m.can_read(p, size as usize) {
        return INVALID_ARG;
    }
    let u32at = |o| m.read_u32(p + o).ok();
    let u64at = |o| m.read_u64(p + o).ok();
    if !matches!(a.rcx, 0 | u64::MAX)
        || u64at(8) != Some(0)
        || u64at(16) != Some(0)
        || u32at(24) != Some(2)
        || u64at(56) != Some(0)
        || u64at(64) != Some(0)
        || u32at(76) != Some(0)
        || (size == 88 && u64at(80) != Some(0))
    {
        return TRUST_SUBJECT_UNKNOWN;
    }
    // Stateless file verification only. No catalog, signature selection,
    // UI, caller policy callbacks, state handles or policy-weakening flags.
    if u32at(32) != Some(1) || u32at(48) != Some(0) {
        return TRUST_SUBJECT_UNKNOWN;
    }
    let (Some(rev), Some(flags), Some(file)) = (u32at(28), u32at(72), u64at(40)) else {
        return INVALID_ARG;
    };
    const ACCEPT_FLAGS: u32 = 0x20 | 0x40 | 0x80 | 0x800 | 0x1000 | 0x2000 | 0x4000;
    if rev > 1 || flags & !ACCEPT_FLAGS != 0 || (flags & 0xe0).count_ones() > 1 {
        return TRUST_SUBJECT_UNKNOWN;
    }
    if file == 0
        || !m.can_read(file, 32)
        || m.read_u32(file).ok() != Some(32)
        || m.read_u64(file + 16).ok() != Some(0)
        || m.read_u64(file + 24).ok() != Some(0)
    {
        return TRUST_SUBJECT_UNKNOWN;
    }
    let Some(path) = m.read_u64(file + 8).ok().and_then(|ptr| read_path(m, ptr)) else {
        return INVALID_ARG;
    };
    let provider = s
        .providers212
        .lock()
        .expect("security providers")
        .trust
        .clone();
    let Some(provider) = provider else {
        return TRUST_PROVIDER_UNKNOWN;
    };
    let Some(bytes) = s.file_contents(&path) else {
        return 0x80070002;
    };
    match provider(&bytes, rev, flags) {
        Ok(()) => 0,
        Err(0) => TRUST_NOT_TRUSTED,
        Err(e) => e,
    }
}
pub(super) fn register(r: &mut ImportRegistry, s: &Arc<ServicesState>) {
    let st = s.clone();
    r.register_with_status(
        "ntdll.dll",
        "NtQueryLicenseValue",
        ServiceStatus::Partial,
        move |a, _, m| license_query(&st, a, m),
    );
    let st = s.clone();
    r.register_with_status(
        "wintrust.dll",
        "WinVerifyTrust",
        ServiceStatus::Partial,
        move |a, _, m| Ok(verify(&st, a, m) as u64),
    );
}
