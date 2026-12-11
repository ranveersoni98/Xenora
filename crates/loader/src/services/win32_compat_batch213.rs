// SPDX-License-Identifier: GPL-3.0-or-later
//! NDR32 Oif, explicit primitive binding, integer-only scalar calls.
//! Host-provisioned local endpoints only. No network, credentials, arbitrary
//! host dispatch, COM proxies, context handles, or NDR64.
use super::ServicesState;
use crate::{
    cpu::{CpuState, ExitReason, Register},
    imports::{ImportRegistry, ServiceStatus, Win64Args},
    memory::GuestMemory,
};
use std::{collections::BTreeMap, sync::Arc};

const BAD: u32 = 1783; // RPC_X_BAD_STUB_DATA
const UNSUPPORTED: u32 = 1730; // RPC_S_UNSUPPORTED_TRANS_SYN
const NO_SERVER: u32 = 1722;
const BAD_PROC: u32 = 1745;
const NDR32: [u8; 20] = [
    4, 0x5d, 0x88, 0x8a, 0xeb, 0x1c, 0xc9, 0x11, 0x9f, 0xe8, 8, 0, 0x2b, 0x10, 0x48, 0x60, 2, 0, 0,
    0,
];
const MAX_PARAMS: usize = 16;
type Endpoint = Arc<dyn Fn(&[u8]) -> Result<Vec<u8>, u32> + Send + Sync>;
#[derive(Default)]
pub(super) struct Rpc213 {
    next: u64,
    endpoints: BTreeMap<(u64, [u8; 20], u16), Endpoint>,
}
impl ServicesState {
    /// Install an explicitly selected local fixture endpoint for one interface
    /// and procedure. The returned opaque binding is session-local. The host
    /// callback receives only NDR32 scalar request bytes, never guest pointers.
    pub fn provision_local_ndr32_213(
        &self,
        interface: [u8; 20],
        procedure: u16,
        endpoint: impl Fn(&[u8]) -> Result<Vec<u8>, u32> + Send + Sync + 'static,
    ) -> Option<u64> {
        let mut rpc = self.rpc213.lock().expect("local RPC endpoints");
        if rpc.endpoints.len() >= 64 || interface == [0; 20] {
            return None;
        }
        rpc.next = rpc.next.checked_add(1).filter(|v| *v <= u32::MAX as u64)?;
        let h = 0x4e44_0000_0000_0000 | rpc.next;
        rpc.endpoints
            .insert((h, interface, procedure), Arc::new(endpoint));
        Some(h)
    }
}
fn plus(p: u64, off: u64) -> Result<u64, u32> {
    p.checked_add(off).ok_or(BAD)
}
fn bytes<const N: usize>(m: &GuestMemory, p: u64) -> Result<[u8; N], u32> {
    if p == 0 {
        return Err(BAD);
    }
    let mut out = [0; N];
    m.read_bytes(p, &mut out).map_err(|_| BAD)?;
    Ok(out)
}
fn q(m: &GuestMemory, p: u64, off: u64) -> Result<u64, u32> {
    Ok(u64::from_le_bytes(bytes(m, plus(p, off)?)?))
}
fn w(m: &GuestMemory, p: u64, off: u64) -> Result<u16, u32> {
    Ok(u16::from_le_bytes(bytes(m, plus(p, off)?)?))
}
fn arg(a: &Win64Args, m: &GuestMemory, off: usize) -> Result<u64, u32> {
    if off % 8 != 0 || off / 8 >= MAX_PARAMS {
        return Err(BAD);
    }
    a.get(3 + off / 8, m).map_err(|_| BAD)
}
fn dispatch(s: &ServicesState, a: &Win64Args, m: &GuestMemory) -> Result<u64, u32> {
    // Only one NDR32 syntax, scalar return in RAX, and non-object procedure.
    let proxy = a.rcx;
    let proc = a.rdx as u32;
    if proxy == 0 || a.r8 != 0 || proc > 255 {
        return Err(UNSUPPORTED);
    }
    let stub = q(m, proxy, 0)?;
    let syntaxes = q(m, proxy, 40)?;
    if stub == 0 || syntaxes == 0 || q(m, proxy, 32)? != 1 || bytes::<20>(m, syntaxes)? != NDR32 {
        return Err(UNSUPPORTED);
    }
    let iface = q(m, stub, 0)?;
    if iface == 0 {
        return Err(BAD);
    }
    // RPC_CLIENT_INTERFACE: length followed by interface/transfer syntax IDs.
    let size = u32::from_le_bytes(bytes(m, iface)?);
    if size != 96 {
        return Err(BAD);
    }
    let iid = bytes::<20>(m, plus(iface, 4)?)?;
    if bytes::<20>(m, plus(iface, 24)?)? != NDR32 {
        return Err(UNSUPPORTED);
    }
    let fmt = q(m, syntaxes, 32)?;
    let offsets = q(m, syntaxes, 40)?;
    if fmt == 0 || offsets == 0 {
        return Err(BAD);
    }
    let p = plus(fmt, u64::from(w(m, offsets, u64::from(proc) * 2)?))?;
    let old = bytes::<2>(m, p)?;
    if old[0] != 0 || !matches!(old[1], 0x40 | 0x48) {
        return Err(UNSUPPORTED);
    }
    let h = if old[1] == 0x48 {
        if bytes::<4>(m, plus(p, 2)?)? != [0; 4] {
            return Err(UNSUPPORTED);
        }
        6
    } else {
        2
    };
    if u32::from(w(m, p, h)?) != proc {
        return Err(BAD_PROC);
    }
    let stack = usize::from(w(m, p, h + 2)?);
    if stack < 16 || stack > MAX_PARAMS * 8 || stack % 8 != 0 {
        return Err(BAD);
    }
    let explicit = bytes::<4>(m, plus(p, h + 4)?)?;
    if explicit[0] != 0x32 || explicit[1] != 0 {
        return Err(UNSUPPORTED);
    }
    let binding_off = usize::from(u16::from_le_bytes([explicit[2], explicit[3]]));
    if binding_off >= stack - 8 {
        return Err(BAD);
    }
    let binding = arg(a, m, binding_off)?;
    let options = bytes::<6>(m, plus(p, h + 8)?)?;
    // No sizing, extension/correlation, pipe, async or complex return flags.
    if options[4] != 4 {
        return Err(UNSUPPORTED);
    }
    let n = usize::from(options[5]);
    if n == 0 || n > MAX_PARAMS {
        return Err(BAD);
    }
    let mut seen = [false; MAX_PARAMS];
    let mut wire = Vec::new();
    let mut ret = None;
    for i in 0..n {
        let d = bytes::<6>(m, plus(p, h + 14 + 6 * i as u64)?)?;
        let attrs = u16::from_le_bytes([d[0], d[1]]);
        let off = usize::from(u16::from_le_bytes([d[2], d[3]]));
        if off % 8 != 0 || off >= stack || seen[off / 8] || d[5] != 0 {
            return Err(BAD);
        }
        seen[off / 8] = true;
        if off == binding_off {
            if attrs != 0x48 || d[4] != 0x0f {
                return Err(UNSUPPORTED);
            }
            continue;
        }
        // FC_LONG / FC_ULONG, fixed-width LE NDR32. No pointers or outputs.
        if !matches!(d[4], 8 | 9) {
            return Err(UNSUPPORTED);
        }
        match attrs {
            0x48 if off < stack - 8 && ret.is_none() => {
                wire.extend_from_slice(&(arg(a, m, off)? as u32).to_le_bytes())
            }
            0x70 if off == stack - 8 && i + 1 == n && ret.is_none() => ret = Some(d[4]),
            _ => return Err(UNSUPPORTED),
        }
    }
    let ret = ret.ok_or(BAD)?;
    // The explicit binding may be absent from the marshaled descriptor list.
    seen[binding_off / 8] = true;
    if seen[..stack / 8].iter().any(|v| !*v) {
        return Err(BAD);
    }
    let endpoint = s
        .rpc213
        .lock()
        .expect("local RPC endpoints")
        .endpoints
        .get(&(binding, iid, proc as u16))
        .cloned()
        .ok_or(NO_SERVER)?;
    let reply = endpoint(&wire).map_err(|code| if code == 0 { BAD } else { code })?;
    let raw = u32::from_le_bytes(reply.as_slice().try_into().map_err(|_| BAD)?);
    Ok(if ret == 8 {
        raw as i32 as i64 as u64
    } else {
        u64::from(raw)
    })
}
pub(super) fn register(r: &mut ImportRegistry, s: &Arc<ServicesState>) {
    let st = s.clone();
    r.register_context_service_with(
        "rpcrt4.dll",
        "NdrClientCall3",
        ServiceStatus::Partial,
        move |a, c: &mut CpuState, m| {
            // Preflight the return address before the endpoint may run.
            let rip = m.read_u64(a.rsp).map_err(ExitReason::MemoryFault)?;
            let rsp = a.rsp.checked_add(8).ok_or(ExitReason::InvalidUnwind)?;
            match dispatch(&st, a, m) {
                Ok(value) => {
                    c.rip = rip;
                    c.set(Register::Rsp, rsp);
                    c.set(Register::Rax, value);
                    Ok(())
                }
                // RPC runtime errors are raised, not returned as a fabricated result.
                Err(code) => crate::exceptions::raise_record(code, 0, &[], c, m),
            }
        },
    );
}
