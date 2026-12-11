// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded ECDSA P-256 CNG key objects. No certificate or trust assertion.
use super::*;
use crate::imports::{ImportRegistry, ServiceStatus, Win64Args};
use p256::ecdsa::signature::hazmat::PrehashSigner;
use p256::ecdsa::{Signature, SigningKey, VerifyingKey};
use std::sync::Arc;

pub(super) enum Key209 {
    Pending,
    Public(VerifyingKey),
    Private(SigningKey),
}
static NEXT_KEY209: AtomicU64 = AtomicU64::new(0x4b45_5932_0000_0004);
const MAX_KEYS: usize = 128;
const PUB_MAGIC: u32 = 0x31534345;
const PRIV_MAGIC: u32 = 0x32534345;
const INVALID_STATE: u32 = 0xc0000184;
fn arg(a: &Win64Args, m: &GuestMemory, i: usize) -> Result<u64, u32> {
    a.get(i, m).map_err(|_| STATUS_INVALID_PARAMETER)
}
fn output(m: &mut GuestMemory, p: u64, v: u64) -> Result<(), u32> {
    if p == 0 || !m.can_write(p, 8) {
        return Err(STATUS_INVALID_PARAMETER);
    }
    m.write_u64(p, v).map_err(|_| STATUS_INVALID_PARAMETER)
}
fn key_id(c: &CngState) -> Result<u64, u32> {
    if c.keys209.len() >= MAX_KEYS {
        return Err(STATUS_NO_MEMORY);
    }
    next_token(&NEXT_KEY209)
}
fn ecc(c: &CngState, h: u64) -> Result<(), u32> {
    if provider(c, h)?.algorithm != CngAlgorithm::EcdsaP256 {
        return Err(STATUS_NOT_SUPPORTED);
    }
    Ok(())
}
fn public(k: &Key209) -> Result<&VerifyingKey, u32> {
    match k {
        Key209::Pending => Err(INVALID_STATE),
        Key209::Public(v) => Ok(v),
        Key209::Private(v) => Ok(v.verifying_key()),
    }
}
fn blob_kind(m: &GuestMemory, p: u64) -> Result<bool, u32> {
    match provider_name(m, p)?.as_str() {
        "ECCPUBLICBLOB" => Ok(false),
        "ECCPRIVATEBLOB" => Ok(true),
        _ => Err(STATUS_NOT_SUPPORTED),
    }
}
fn result_bytes(m: &mut GuestMemory, out: u64, cap: u32, n: u64, bytes: &[u8]) -> Result<(), u32> {
    if n == 0 || !m.can_write(n, 4) {
        return Err(STATUS_INVALID_PARAMETER);
    }
    m.write_u32(n, bytes.len() as u32)
        .map_err(|_| STATUS_INVALID_PARAMETER)?;
    if out == 0 {
        return Ok(());
    }
    if (cap as usize) < bytes.len() {
        return Err(STATUS_BUFFER_TOO_SMALL);
    }
    if !m.can_write(out, bytes.len()) {
        return Err(STATUS_INVALID_PARAMETER);
    }
    m.write_bytes(out, bytes)
        .map_err(|_| STATUS_INVALID_PARAMETER)
}
fn dispatch(s: &ServicesState, name: &str, a: &Win64Args, m: &mut GuestMemory) -> Result<(), u32> {
    if exiting(s) {
        return Err(STATUS_PROCESS_IS_TERMINATING);
    }
    let mut c = s.cng.lock().expect("CNG state");
    match name {
        "BCryptGenerateKeyPair" => {
            ecc(&c, a.rcx)?;
            if a.r8 as u32 != 256 || a.r9 as u32 != 0 {
                return Err(STATUS_INVALID_PARAMETER);
            }
            let id = key_id(&c)?;
            output(m, a.rdx, id)?;
            c.keys209.insert(id, Key209::Pending);
            Ok(())
        }
        "BCryptFinalizeKeyPair" => {
            if a.rdx as u32 != 0 {
                return Err(STATUS_INVALID_PARAMETER);
            }
            let k = c.keys209.get_mut(&a.rcx).ok_or(STATUS_INVALID_HANDLE)?;
            if !matches!(k, Key209::Pending) {
                return Err(INVALID_STATE);
            }
            // Rejection sampling from existing host CSPRNG; use zeroizing storage.
            let mut seed = zeroize::Zeroizing::new([0u8; 32]);
            for _ in 0..128 {
                fill_random(&mut seed[..]).map_err(|_| STATUS_UNSUCCESSFUL)?;
                if let Ok(sk) = SigningKey::from_slice(&seed[..]) {
                    *k = Key209::Private(sk);
                    return Ok(());
                }
            }
            Err(STATUS_UNSUCCESSFUL)
        }
        "BCryptDestroyKey" => {
            c.keys209.remove(&a.rcx).ok_or(STATUS_INVALID_HANDLE)?;
            Ok(())
        }
        "BCryptImportKeyPair" => {
            ecc(&c, a.rcx)?;
            if a.rdx != 0 || arg(a, m, 6)? as u32 != 0 {
                return Err(STATUS_NOT_SUPPORTED);
            }
            let private = blob_kind(m, a.r8)?;
            let input = arg(a, m, 4)?;
            let len = arg(a, m, 5)? as u32 as usize;
            let expected = if private { 104 } else { 72 };
            if len != expected || input == 0 || !m.can_read(input, len) {
                return Err(STATUS_INVALID_PARAMETER);
            }
            let mut b = zeroize::Zeroizing::new(vec![0u8; len]);
            m.read_bytes(input, &mut b[..])
                .map_err(|_| STATUS_INVALID_PARAMETER)?;
            let magic = u32::from_le_bytes(b[0..4].try_into().unwrap());
            if magic != (if private { PRIV_MAGIC } else { PUB_MAGIC })
                || u32::from_le_bytes(b[4..8].try_into().unwrap()) != 32
            {
                return Err(STATUS_INVALID_PARAMETER);
            }
            let mut point = [0u8; 65];
            point[0] = 4;
            point[1..].copy_from_slice(&b[8..72]);
            let vk = VerifyingKey::from_sec1_bytes(&point).map_err(|_| STATUS_INVALID_PARAMETER)?;
            let key = if private {
                let sk =
                    SigningKey::from_slice(&b[72..104]).map_err(|_| STATUS_INVALID_PARAMETER)?;
                if sk.verifying_key().to_encoded_point(false) != vk.to_encoded_point(false) {
                    return Err(STATUS_INVALID_PARAMETER);
                }
                Key209::Private(sk)
            } else {
                Key209::Public(vk)
            };
            let id = key_id(&c)?;
            output(m, a.r9, id)?;
            c.keys209.insert(id, key);
            Ok(())
        }
        "BCryptExportKey" => {
            if a.rdx != 0 || arg(a, m, 6)? as u32 != 0 {
                return Err(STATUS_NOT_SUPPORTED);
            }
            let private = blob_kind(m, a.r8)?;
            let k = c.keys209.get(&a.rcx).ok_or(STATUS_INVALID_HANDLE)?;
            let point = public(k)?.to_encoded_point(false);
            let mut b = zeroize::Zeroizing::new(Vec::with_capacity(104));
            b.extend_from_slice(&(if private { PRIV_MAGIC } else { PUB_MAGIC }).to_le_bytes());
            b.extend_from_slice(&32u32.to_le_bytes());
            b.extend_from_slice(&point.as_bytes()[1..]);
            if private {
                let Key209::Private(sk) = k else {
                    return Err(STATUS_NOT_SUPPORTED);
                };
                let d = zeroize::Zeroizing::new(sk.to_bytes());
                b.extend_from_slice(&d[..]);
            }
            let cap = arg(a, m, 4)? as u32;
            let n = arg(a, m, 5)?;
            result_bytes(m, a.r9, cap, n, &b[..])
        }
        "BCryptSignHash" => {
            if a.rdx != 0 || arg(a, m, 7)? as u32 != 0 {
                return Err(STATUS_NOT_SUPPORTED);
            }
            let k = c.keys209.get(&a.rcx).ok_or(STATUS_INVALID_HANDLE)?;
            let Key209::Private(sk) = k else {
                return Err(INVALID_STATE);
            };
            if a.r9 as u32 != 32 || a.r8 == 0 || !m.can_read(a.r8, 32) {
                return Err(STATUS_INVALID_PARAMETER);
            }
            let mut digest = [0u8; 32];
            m.read_bytes(a.r8, &mut digest)
                .map_err(|_| STATUS_INVALID_PARAMETER)?;
            let out = arg(a, m, 4)?;
            let cap = arg(a, m, 5)? as u32;
            let n = arg(a, m, 6)?;
            if n == 0 || !m.can_write(n, 4) {
                return Err(STATUS_INVALID_PARAMETER);
            }
            if out == 0 {
                m.write_u32(n, 64).map_err(|_| STATUS_INVALID_PARAMETER)?;
                return Ok(());
            }
            if cap < 64 {
                m.write_u32(n, 64).map_err(|_| STATUS_INVALID_PARAMETER)?;
                return Err(STATUS_BUFFER_TOO_SMALL);
            }
            if !m.can_write(out, 64) {
                return Err(STATUS_INVALID_PARAMETER);
            }
            let sig: Signature = sk.sign_prehash(&digest).map_err(|_| STATUS_UNSUCCESSFUL)?;
            result_bytes(m, out, cap, n, &sig.to_bytes()[..])
        }
        _ => Err(STATUS_NOT_SUPPORTED),
    }
}
pub(crate) fn register(r: &mut ImportRegistry, s: &Arc<ServicesState>) {
    for name in [
        "BCryptGenerateKeyPair",
        "BCryptFinalizeKeyPair",
        "BCryptDestroyKey",
        "BCryptImportKeyPair",
        "BCryptExportKey",
        "BCryptSignHash",
    ] {
        if r.binding("bcrypt.dll", name).is_none() {
            let st = s.clone();
            r.register_with_status(
                "bcrypt.dll",
                name,
                ServiceStatus::Partial,
                move |a, _, m| status(dispatch(&st, name, a, m).err().unwrap_or(STATUS_SUCCESS)),
            );
        }
    }
}
