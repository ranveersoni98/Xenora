// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest-local certificate records and cooperative WNF notification delivery.
//! Certificate validation is delegated only to an explicitly installed host
//! validator, never inferred from a successful allocation or hash comparison.
//! WNF's documented subscription ABI is bounded to untyped implicit scope;
//! delivery is via an explicit cooperative guest pump, not a host WNF service.
use super::ServicesState;
use crate::cpu::ExitReason;
use crate::imports::{
    CallbackStart, CallbackStep, CallbackTask, ImportRegistry, ServiceStatus, Win64Args,
};
use crate::memory::{GuestMemory, MemoryError, PROCESS_HEAP};
use sha1::Digest;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
const LIMIT: ExitReason = ExitReason::IllegalInstruction(0xfe);
const BAD: u64 = 0xc000000d;
const UNSUPPORTED: u64 = 0xc00000bb;
const NOT_FOUND: u64 = 0xc0000034;
const NO_MEMORY: u64 = 0xc0000017;
const MAX_CERT: usize = 65536;
fn fault(e: MemoryError) -> ExitReason {
    ExitReason::MemoryFault(e)
}
fn at(p: u64, n: u64) -> Result<u64, ExitReason> {
    p.checked_add(n).ok_or_else(|| fault(MemoryError::Overflow))
}
fn p32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}
fn p64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_le_bytes());
}

// Each element: certificate context, Windows trust error mask, information mask.
// The trusted embedding layer must actually validate the chain, including time
// and issuer signatures, using the provided DER snapshots. Returning None
// means validation is unavailable. This API is not accessible from guest code.
type Validator =
    Arc<dyn Fn(u64, Option<u64>, &[(u64, Vec<u8>)]) -> Option<Vec<(u64, u32, u32)>> + Send + Sync>;
struct Cert {
    der: Vec<u8>,
    info: u64,
    refs: u32,
    chain_refs: u32,
    store_refs200: u32,
}
struct Chain {
    members: Vec<u64>,
    search_store208: Option<u64>,
}
#[derive(Default)]
pub(super) struct Certificates {
    certs: BTreeMap<u64, Cert>,
    chains: BTreeMap<u64, Chain>,
    validator: Option<Validator>,
    stores200: BTreeMap<String, BTreeSet<u64>>,
    store_handles200: BTreeMap<u64, String>,
    store_next200: u64,
    meta201: BTreeMap<u64, Metadata201>,
}
impl ServicesState {
    /// Admit an externally decoded certificate to the guest context table.
    /// `info` is the provider-owned decoded x64 CERT_INFO and must remain
    /// valid for the entire context lifetime, including chain references.
    /// DER is copied into a guest-owned context allocation. This operation
    /// does not verify trust, install roots or grant any identity.
    pub fn provision_guest_certificate(
        &self,
        m: &mut GuestMemory,
        der: &[u8],
        info: u64,
    ) -> Result<u64, ExitReason> {
        if der.is_empty() || der.len() > MAX_CERT || info == 0 {
            return Err(LIMIT);
        }
        m.read_u8(info).map_err(fault)?;
        let mut t = self
            .phoenix_certificates
            .lock()
            .expect("guest certificates");
        if t.certs.len() >= 128 {
            return Err(LIMIT);
        }
        let size = 40 + der.len();
        let p = m.map_heap_allocation(PROCESS_HEAP, size).map_err(fault)?;
        let mut data = vec![0; size];
        p32(&mut data, 0, 1);
        p64(&mut data, 8, p + 40);
        p32(&mut data, 16, der.len() as u32);
        p64(&mut data, 24, info);
        data[40..].copy_from_slice(der);
        if let Err(e) = m.write_bytes(p, &data) {
            m.release_heap_allocation(PROCESS_HEAP, p);
            return Err(fault(e));
        }
        t.certs.insert(
            p,
            Cert {
                der: der.to_vec(),
                info,
                refs: 1,
                chain_refs: 0,
                store_refs200: 0,
            },
        );
        Ok(p)
    }
    pub fn set_guest_certificate_validator(
        &self,
        validator: impl Fn(u64, Option<u64>, &[(u64, Vec<u8>)]) -> Option<Vec<(u64, u32, u32)>>
        + Send
        + Sync
        + 'static,
    ) {
        self.phoenix_certificates
            .lock()
            .expect("guest certificates")
            .validator = Some(Arc::new(validator));
    }
}
fn intact(m: &GuestMemory, p: u64, c: &Cert) -> bool {
    if m.heap_allocation_size(PROCESS_HEAP, p) != Some(40 + c.der.len())
        || m.read_u32(p).ok() != Some(1)
        || m.read_u64(p + 8).ok() != Some(p + 40)
        || m.read_u32(p + 16).ok() != Some(c.der.len() as u32)
        || m.read_u64(p + 24).ok() != Some(c.info)
        || m.read_u64(p + 32).ok() != Some(0)
    {
        return false;
    }
    let mut bytes = vec![0; c.der.len()];
    m.read_bytes(p + 40, &mut bytes).is_ok() && bytes == c.der
}
fn release_if_unused(t: &mut Certificates, m: &mut GuestMemory, p: u64) -> Result<(), ExitReason> {
    if t.certs
        .get(&p)
        .is_some_and(|c| c.refs == 0 && c.chain_refs == 0 && c.store_refs200 == 0)
    {
        if !m.release_heap_allocation(PROCESS_HEAP, p) {
            return Err(LIMIT);
        }
        t.certs.remove(&p);
        t.meta201.remove(&p);
    }
    Ok(())
}
fn property(
    s: &ServicesState,
    a: &Win64Args,
    teb: u64,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if a.r9 == 0 {
        return s.fail(teb, 87, 0);
    }
    let bytes = {
        let t = s.phoenix_certificates.lock().expect("guest certificates");
        let Some(c) = t.certs.get(&a.rcx) else {
            return s.fail(teb, 87, 0);
        };
        if !intact(m, a.rcx, c) {
            return s.fail(teb, 87, 0);
        }
        match a.rdx as u32 {
            3 => sha1::Sha1::digest(&c.der).to_vec(),
            4 => md5::Md5::digest(&c.der).to_vec(),
            _ => return s.fail(teb, 0x80092004, 0),
        }
    };
    m.check_write(a.r9, 4).map_err(fault)?;
    if a.r8 == 0 {
        m.write_u32(a.r9, bytes.len() as u32).map_err(fault)?;
        return Ok(1);
    }
    let cap = m.read_u32(a.r9).map_err(fault)? as usize;
    if cap < bytes.len() {
        m.write_u32(a.r9, bytes.len() as u32).map_err(fault)?;
        return s.fail(teb, 234, 0);
    }
    m.check_write(a.r8, bytes.len()).map_err(fault)?;
    // Reject overlapping output and length storage; do not corrupt either.
    if a.r8 < at(a.r9, 4)? && a.r9 < at(a.r8, bytes.len() as u64)? {
        return s.fail(teb, 87, 0);
    }
    m.write_bytes(a.r8, &bytes).map_err(fault)?;
    m.write_u32(a.r9, bytes.len() as u32).map_err(fault)?;
    Ok(1)
}
fn build_chain(
    s: &ServicesState,
    a: &Win64Args,
    teb: u64,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let para = a.get(4, m).map_err(fault)?;
    let flags = a.get(5, m).map_err(fault)? as u32;
    let reserved = a.get(6, m).map_err(fault)?;
    let out = a.get(7, m).map_err(fault)?;
    build_chain_scalar(
        s, teb, m, a.rcx, a.rdx, a.r8, a.r9, para, flags, reserved, out,
    )
}

/// The batch173 witness contract governs this surface: structured-parameter
/// validation, output untouched on refusal, and verdicts delegated to the
/// installed certificate validator. Scalar form shared with the canonical
/// CertGetCertificateChain delegation.
pub(super) fn build_chain_scalar(
    s: &ServicesState,
    teb: u64,
    m: &mut GuestMemory,
    engine: u64,
    leaf: u64,
    time_ptr: u64,
    additional: u64,
    para: u64,
    flags: u32,
    reserved: u64,
    out: u64,
) -> Result<u64, ExitReason> {
    if para == 0 || out == 0 || reserved != 0 {
        return s.fail(teb, 87, 0);
    }
    m.check_write(out, 8).map_err(fault)?;
    // Only the default chain engine, no additional store, no requested usage,
    // no revocation flags, no extended policy parameters. Unsupported policy
    // requests are not silently relaxed to a weaker trust check.
    if engine != 0 || additional != 0 || flags != 0 {
        return s.fail(teb, 50, 0);
    }
    let size = m.read_u32(para).map_err(fault)? as usize;
    if !matches!(size, 32 | 96) {
        return s.fail(teb, 50, 0);
    }
    let mut parameters = vec![0; size];
    m.read_bytes(para, &mut parameters).map_err(fault)?;
    if parameters[4..].iter().any(|b| *b != 0) {
        return s.fail(teb, 50, 0);
    }
    let time = if time_ptr == 0 {
        None
    } else {
        Some(m.read_u64(time_ptr).map_err(fault)?)
    };
    let p = build_chain_core208(s, teb, m, leaf, time)?;
    if p == 0 {
        return Ok(0);
    }
    if let Err(e) = m.write_u64(out, p) {
        free_chain(s, m, p)?;
        return Err(fault(e));
    }
    Ok(1)
}
fn build_chain_core208(
    s: &ServicesState,
    teb: u64,
    m: &mut GuestMemory,
    leaf: u64,
    time: Option<u64>,
) -> Result<u64, ExitReason> {
    let (validator, certs) = {
        let t = s.phoenix_certificates.lock().expect("guest certificates");
        if !t.certs.get(&leaf).is_some_and(|c| intact(m, leaf, c)) {
            return s.fail(teb, 87, 0);
        }
        let Some(validator) = t.validator.clone() else {
            return s.fail(teb, 50, 0);
        };
        (
            validator,
            t.certs
                .iter()
                .filter(|(p, c)| intact(m, **p, c))
                .map(|(&p, c)| (p, c.der.clone()))
                .collect::<Vec<_>>(),
        )
    };
    let Some(elements) = validator(leaf, time, &certs) else {
        return s.fail(teb, 50, 0);
    };
    if elements.is_empty() || elements.len() > 16 || elements[0].0 != leaf {
        return s.fail(teb, 87, 0);
    }
    let mut t = s.phoenix_certificates.lock().expect("guest certificates");
    let mut seen = BTreeSet::new();
    if t.chains.len() >= 128 {
        return s.fail(teb, 8, 0);
    }
    for &(p, _, _) in &elements {
        if !seen.insert(p)
            || !t.certs.get(&p).is_some_and(|c| {
                c.chain_refs < u32::MAX
                    && intact(m, p, c)
                    && certs
                        .iter()
                        .any(|(id, der)| *id == p && der.as_slice() == c.der.as_slice())
            })
        {
            return s.fail(teb, 87, 0);
        }
    }
    // x64 CERT_CHAIN_CONTEXT (72), pointer array (8), CERT_SIMPLE_CHAIN (40),
    // element pointer array, and 56-byte CERT_CHAIN_ELEMENT records.
    let n = elements.len();
    let elem_start = 120 + 8 * n;
    let len = elem_start + 56 * n;
    let p = match m.map_heap_allocation(PROCESS_HEAP, len) {
        Ok(p) => p,
        Err(_) => return s.fail(teb, 8, 0),
    };
    let mut data = vec![0; len];
    let errors = elements.iter().fold(0, |v, e| v | e.1);
    p32(&mut data, 0, 72);
    p32(&mut data, 4, errors);
    p32(&mut data, 12, 1);
    p64(&mut data, 16, p + 72);
    p64(&mut data, 72, p + 80);
    p32(&mut data, 80, 40);
    p32(&mut data, 84, errors);
    p32(&mut data, 92, n as u32);
    p64(&mut data, 96, p + 120);
    for (i, &(cert, err, info)) in elements.iter().enumerate() {
        let o = elem_start + i * 56;
        p64(&mut data, 120 + 8 * i, p + o as u64);
        p32(&mut data, o, 56);
        p64(&mut data, o + 8, cert);
        p32(&mut data, o + 16, err);
        p32(&mut data, o + 20, info);
    }
    if let Err(e) = m.write_bytes(p, &data) {
        m.release_heap_allocation(PROCESS_HEAP, p);
        return Err(fault(e));
    }
    let members = elements.iter().map(|e| e.0).collect::<Vec<_>>();
    for id in &members {
        t.certs.get_mut(id).expect("validated context").chain_refs += 1;
    }
    t.chains.insert(
        p,
        Chain {
            members,
            search_store208: None,
        },
    );
    Ok(p)
}
pub(super) fn free_context(
    s: &ServicesState,
    teb: u64,
    m: &mut GuestMemory,
    p: u64,
) -> Result<u64, ExitReason> {
    if p == 0 {
        return Ok(1);
    }
    let mut t = s.phoenix_certificates.lock().expect("guest certificates");
    let Some(c) = t.certs.get_mut(&p) else {
        return s.fail(teb, 87, 0);
    };
    if c.refs == 0 || !intact(m, p, c) {
        return s.fail(teb, 87, 0);
    }
    c.refs -= 1;
    release_if_unused(&mut t, m, p)?;
    Ok(1)
}
pub(super) fn free_chain(
    s: &ServicesState,
    m: &mut GuestMemory,
    p: u64,
) -> Result<u64, ExitReason> {
    if p == 0 {
        return Ok(0);
    }
    let mut t = s.phoenix_certificates.lock().expect("guest certificates");
    let chain = t.chains.get(&p).ok_or(LIMIT)?;
    if m.heap_allocation_size(PROCESS_HEAP, p).is_none()
        || chain.members.iter().any(|id| {
            !t.certs
                .get(id)
                .is_some_and(|c| c.chain_refs > 0 && intact(m, *id, c))
        })
    {
        return Err(LIMIT);
    }
    if !m.release_heap_allocation(PROCESS_HEAP, p) {
        return Err(LIMIT);
    }
    let chain = t.chains.remove(&p).expect("validated chain");
    for id in chain.members {
        t.certs.get_mut(&id).expect("validated context").chain_refs -= 1;
        release_if_unused(&mut t, m, id)?;
    }
    Ok(0)
}

// Cooperative WNF subscriptions; completion cancellation is bounded below.
#[derive(Clone, Copy)]
struct Sub {
    name: u64,
    stamp: u32,
    entry: u64,
    context: u64,
    owner: u64,
    active: bool,
}
#[derive(Default)]
pub(super) struct Subscriptions {
    next: u64,
    subs: BTreeMap<u64, Sub>,
    retired: Vec<u64>,
}
struct Delivery {
    state: Arc<ServicesState>,
    id: u64,
    stamp: u32,
    data: u64,
    done: bool,
}
impl Drop for Delivery {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let mut t = self
            .state
            .phoenix_wnf_subscriptions
            .lock()
            .expect("guest WNF subscriptions");
        if let Some(sub) = t.subs.get_mut(&self.id) {
            sub.active = false;
        }
        if self.data != 0 {
            t.retired.push(self.data);
        }
    }
}
impl CallbackTask for Delivery {
    fn resume(
        &mut self,
        result: u64,
        _: u64,
        m: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        if self.data != 0 && !m.release_heap_allocation(PROCESS_HEAP, self.data) {
            return Err(LIMIT);
        }
        // Already released: Drop must not enqueue the same allocation again.
        self.data = 0;
        let mut t = self
            .state
            .phoenix_wnf_subscriptions
            .lock()
            .expect("guest WNF subscriptions");
        let sub = t.subs.get_mut(&self.id).ok_or(LIMIT)?;
        sub.active = false;
        if result as u32 == 0 {
            sub.stamp = self.stamp;
        }
        self.done = true;
        Ok(CallbackStep::Return(result & 0xffff_ffff))
    }
}
fn subscribe(
    s: &ServicesState,
    a: &Win64Args,
    teb: u64,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let context = a.get(4, m).map_err(fault)?;
    let type_id = a.get(5, m).map_err(fault)?;
    let group = a.get(6, m).map_err(fault)? as u32;
    let flags = a.get(7, m).map_err(fault)? as u32;
    if a.rcx == 0 || a.rdx == 0 || a.r9 == 0 || m.fetch_instruction_byte(a.r9).is_err() {
        return Ok(BAD);
    }
    if type_id != 0 || group != 0 || flags != 0 {
        return Ok(UNSUPPORTED);
    }
    if !s
        .phoenix_wnf
        .lock()
        .expect("guest WNF")
        .contains_key(&a.rdx)
    {
        return Ok(NOT_FOUND);
    }
    m.check_write(a.rcx, 8).map_err(fault)?;
    let mut t = s
        .phoenix_wnf_subscriptions
        .lock()
        .expect("guest WNF subscriptions");
    if t.subs.len() >= 128 || t.next >= u32::MAX as u64 {
        return Ok(NO_MEMORY);
    }
    let id = 0x0000_7fe1_0000_0000 + t.next + 1;
    m.write_u64(a.rcx, id).map_err(fault)?;
    t.next += 1;
    t.subs.insert(
        id,
        Sub {
            name: a.rdx,
            stamp: a.r8 as u32,
            entry: a.r9,
            context,
            owner: teb,
            active: false,
        },
    );
    Ok(0)
}
fn pump(
    s: &Arc<ServicesState>,
    a: &Win64Args,
    teb: u64,
    m: &mut GuestMemory,
    scratch: u64,
) -> Result<CallbackStart, ExitReason> {
    let mut t = s
        .phoenix_wnf_subscriptions
        .lock()
        .expect("guest WNF subscriptions");
    // PHOENIX XI: retire only after successful release; retain unprocessed entries on failure.
    while let Some(&p) = t.retired.last() {
        if !m.release_heap_allocation(PROCESS_HEAP, p) {
            return Err(LIMIT);
        }
        t.retired.pop();
    }
    let Some(sub) = t.subs.get(&a.rcx).copied() else {
        return Ok(CallbackStart::Return(BAD));
    };
    if sub.owner != teb || sub.active {
        return Ok(CallbackStart::Return(UNSUPPORTED));
    }
    let snapshot = s
        .phoenix_wnf
        .lock()
        .expect("guest WNF")
        .get(&sub.name)
        .cloned();
    let Some((stamp, bytes)) = snapshot else {
        return Ok(CallbackStart::Return(NOT_FOUND));
    };
    if sub.stamp == stamp {
        return Ok(CallbackStart::Return(0));
    }
    m.fetch_instruction_byte(sub.entry).map_err(fault)?;
    m.check_write(scratch, 16).map_err(fault)?;
    let data = if bytes.is_empty() {
        0
    } else {
        m.map_heap_allocation(PROCESS_HEAP, bytes.len())
            .map_err(fault)?
    };
    if data != 0 {
        if let Err(e) = m.write_bytes(data, &bytes) {
            m.release_heap_allocation(PROCESS_HEAP, data);
            return Err(fault(e));
        }
    }
    let stack_result = m
        .write_u64(scratch, data)
        .and_then(|_| m.write_u64(scratch + 8, bytes.len() as u64));
    if let Err(e) = stack_result {
        if data != 0 {
            m.release_heap_allocation(PROCESS_HEAP, data);
        }
        return Err(fault(e));
    }
    t.subs
        .get_mut(&a.rcx)
        .expect("validated subscription")
        .active = true;
    // CallbackTask scratch at RSP+40 and RSP+48 carries args 5 and 6.
    Ok(CallbackStart::Call {
        task: Box::new(Delivery {
            state: Arc::clone(s),
            id: a.rcx,
            stamp,
            data,
            done: false,
        }),
        entry: sub.entry,
        args: [sub.name, u64::from(stamp), 0, sub.context],
    })
}

// Public x86 MinGW import definition: ...WaitForCompletion@4. This
// establishes one 32-bit stack word, consistent with a subscription pointer.
// The Win64 handle and NTSTATUS convention remain inferred from the related
// WNF APIs. The cooperative model can certify completion only when inactive.
// Never return success for a callback that is still running, and never
// block a callback on itself. Cross-thread waiting is outside this subset.
fn unsubscribe_completed(s: &ServicesState, id: u64, teb: u64) -> Result<u64, ExitReason> {
    let mut t = s
        .phoenix_wnf_subscriptions
        .lock()
        .expect("guest WNF subscriptions");
    let Some(sub) = t.subs.get(&id) else {
        return Ok(BAD);
    };
    if sub.owner != teb || sub.active {
        return Ok(UNSUPPORTED);
    }
    t.subs.remove(&id);
    Ok(0)
}

#[cfg(test)]
mod phoenix_wnf_completion_tests {
    use super::*;
    #[test]
    fn active_and_foreign_subscriptions_are_not_destroyed() {
        let s = ServicesState::new(Arc::new(super::super::MockClock::new(0)));
        let id = 123;
        s.phoenix_wnf_subscriptions.lock().unwrap().subs.insert(
            id,
            Sub {
                name: 1,
                stamp: 0,
                entry: 0,
                context: 0,
                owner: 7,
                active: true,
            },
        );
        assert_eq!(unsubscribe_completed(&s, id, 7).unwrap(), UNSUPPORTED);
        assert!(
            s.phoenix_wnf_subscriptions
                .lock()
                .unwrap()
                .subs
                .contains_key(&id)
        );
        s.phoenix_wnf_subscriptions
            .lock()
            .unwrap()
            .subs
            .get_mut(&id)
            .unwrap()
            .active = false;
        assert_eq!(unsubscribe_completed(&s, id, 8).unwrap(), UNSUPPORTED);
        assert_eq!(unsubscribe_completed(&s, id, 7).unwrap(), 0);
        assert_eq!(unsubscribe_completed(&s, id, 7).unwrap(), BAD);
    }
}

pub(super) fn register(r: &mut ImportRegistry, s: &Arc<ServicesState>) {
    let st = Arc::clone(s);
    r.register_with_status(
        "ntdll.dll",
        "RtlUnsubscribeWnfNotificationWaitForCompletion",
        ServiceStatus::Partial,
        move |a, c, _| unsubscribe_completed(&st, a.rcx, c.gs_base),
    );
    let st = Arc::clone(s);
    r.register_with_status(
        "crypt32.dll",
        "CertGetCertificateContextProperty",
        ServiceStatus::Partial,
        move |a, c, m| property(&st, a, c.gs_base, m),
    );
    if r.binding("crypt32.dll", "CertGetCertificateChain")
        .is_none()
    {
        let st = Arc::clone(s);
        r.register_with_status(
            "crypt32.dll",
            "CertGetCertificateChain",
            ServiceStatus::Partial,
            move |a, c, m| build_chain(&st, a, c.gs_base, m),
        );
    }
    if r.binding("crypt32.dll", "CertFreeCertificateContext")
        .is_none()
    {
        let st = Arc::clone(s);
        r.register_with_status(
            "crypt32.dll",
            "CertFreeCertificateContext",
            ServiceStatus::Partial,
            move |a, c, m| free_context(&st, c.gs_base, m, a.rcx),
        );
    }
    if r.binding("crypt32.dll", "CertFreeCertificateChain")
        .is_none()
    {
        let st = Arc::clone(s);
        r.register_with_status(
            "crypt32.dll",
            "CertFreeCertificateChain",
            ServiceStatus::Partial,
            move |a, _, m| free_chain(&st, m, a.rcx),
        );
    }
    let st = Arc::clone(s);
    r.register_with_status(
        "ntdll.dll",
        "RtlSubscribeWnfStateChangeNotification",
        ServiceStatus::Partial,
        move |a, c, m| subscribe(&st, a, c.gs_base, m),
    );
    let st = Arc::clone(s);
    r.register_with_status(
        "ntdll.dll",
        "RtlUnsubscribeWnfStateChangeNotification",
        ServiceStatus::Partial,
        move |a, c, _| {
            let mut t = st
                .phoenix_wnf_subscriptions
                .lock()
                .expect("guest WNF subscriptions");
            let Some(sub) = t.subs.get(&a.rcx) else {
                return Ok(BAD);
            };
            if sub.owner != c.gs_base || sub.active {
                return Ok(UNSUPPORTED);
            }
            t.subs.remove(&a.rcx);
            Ok(0)
        },
    );
    let st = Arc::clone(s);
    r.register_callback_task(
        "xenora_wnf.dll",
        "XenoraDispatchWnfNotification",
        ServiceStatus::Partial,
        move |a, teb, m, scratch| pump(&st, a, teb, m, scratch),
    );
}

pub(super) fn register_batch198(r: &mut ImportRegistry, s: &Arc<ServicesState>) {
    let st = Arc::clone(s);
    if r.binding("crypt32.dll", "CertDuplicateCertificateContext")
        .is_none()
    {
        r.register_with_status(
            "crypt32.dll",
            "CertDuplicateCertificateContext",
            ServiceStatus::Partial,
            move |a, c, m| duplicate_context200(&st, c.gs_base, m, a.rcx),
        );
    }
    // CertCompareCertificate compares issuer and serial, not certificate trust.
    // x64 CERT_INFO prefix: version at 0, serial blob at 8, issuer blob at 48.
    if r.binding("crypt32.dll", "CertCompareCertificate").is_none() {
        r.register_with_status(
            "crypt32.dll",
            "CertCompareCertificate",
            ServiceStatus::Partial,
            |a, _, m| {
                if a.rcx as u32 & 0xffff != 1 || a.rdx == 0 || a.r8 == 0 {
                    return Ok(0);
                }
                fn blob(m: &GuestMemory, p: u64, off: u64) -> Result<Option<Vec<u8>>, ExitReason> {
                    let p = at(p, off)?;
                    let n = m.read_u32(p).map_err(fault)? as usize;
                    let data = m.read_u64(at(p, 8)?).map_err(fault)?;
                    if n == 0 || n > MAX_CERT || data == 0 {
                        return Ok(None);
                    }
                    let mut v = vec![0; n];
                    m.read_bytes(data, &mut v).map_err(fault)?;
                    Ok(Some(v))
                }
                let (Some(mut sa), Some(mut sb), Some(ia), Some(ib)) = (
                    blob(m, a.rdx, 8)?,
                    blob(m, a.r8, 8)?,
                    blob(m, a.rdx, 48)?,
                    blob(m, a.r8, 48)?,
                ) else {
                    return Ok(0);
                };
                while sa.len() > 1 && sa.last() == Some(&0) {
                    sa.pop();
                }
                while sb.len() > 1 && sb.last() == Some(&0) {
                    sb.pop();
                }
                Ok(u64::from(sa == sb && ia == ib))
            },
        );
    }
}

// PHOENIX 200: isolated named stores. No system trust or host certificates
// are imported. A provisioned certificate's store reference retains it.
impl ServicesState {
    pub fn provision_certificate_store200(&self, m: &GuestMemory, name: &str, p: u64) -> bool {
        if name.is_empty() || name.len() > 128 {
            return false;
        }
        let mut t = self
            .phoenix_certificates
            .lock()
            .expect("guest certificates");
        let name = name.to_ascii_uppercase();
        if t.stores200.len() >= 32 && !t.stores200.contains_key(&name) {
            return false;
        }
        if t.stores200.get(&name).is_some_and(|v| v.contains(&p)) {
            return true;
        }
        let Some(c) = t.certs.get_mut(&p) else {
            return false;
        };
        if !intact(m, p, c) || c.refs == 0 || c.store_refs200 == u32::MAX {
            return false;
        }
        c.store_refs200 += 1;
        t.stores200.entry(name).or_default().insert(p);
        true
    }
}
pub(super) fn is_phoenix_cert(st: &ServicesState, p: u64) -> bool {
    st.phoenix_certificates
        .lock()
        .expect("guest certificates")
        .certs
        .contains_key(&p)
}

pub(super) fn duplicate_context200(
    st: &ServicesState,
    teb: u64,
    m: &GuestMemory,
    p: u64,
) -> Result<u64, ExitReason> {
    let mut t = st.phoenix_certificates.lock().expect("guest certificates");
    let Some(cert) = t.certs.get_mut(&p) else {
        return st.fail(teb, 87, 0);
    };
    if !intact(m, p, cert) || cert.refs == u32::MAX {
        return st.fail(teb, 87, 0);
    }
    cert.refs += 1;
    Ok(p)
}

pub(super) fn cert_close_store200(
    st: &ServicesState,
    teb: u64,
    store: u64,
    flags: u64,
) -> Result<u64, ExitReason> {
    if flags != 0 {
        return st.fail(teb, 50, 0);
    }
    if st
        .phoenix_certificates
        .lock()
        .expect("guest certificates")
        .store_handles200
        .remove(&store)
        .is_some()
    {
        Ok(1)
    } else {
        st.fail(teb, 6, 0)
    }
}

pub(super) fn is_store200(st: &ServicesState, handle: u64) -> bool {
    st.phoenix_certificates
        .lock()
        .expect("guest certificates")
        .store_handles200
        .contains_key(&handle)
}

pub(super) fn cert_find_in_store200(
    st: &ServicesState,
    teb: u64,
    m: &mut GuestMemory,
    store: u64,
    encoding: u64,
    find_flags: u64,
    find_type: u64,
    para: u64,
    prev: u64,
) -> Result<u64, ExitReason> {
    let mut t = st.phoenix_certificates.lock().expect("guest certificates");
    let Some(name) = t.store_handles200.get(&store).cloned() else {
        return st.fail(teb, 6, 0);
    };
    let members = t.stores200.get(&name).cloned().unwrap_or_default();
    if prev != 0 {
        if !members.contains(&prev)
            || !t
                .certs
                .get(&prev)
                .is_some_and(|v| v.refs > 0 && intact(m, prev, v))
        {
            return st.fail(teb, 87, 0);
        }
        t.certs.get_mut(&prev).unwrap().refs -= 1;
        release_if_unused(&mut t, m, prev)?;
    }
    if encoding as u32 & 1 == 0 || find_flags != 0 {
        return st.fail(teb, 87, 0);
    }
    let hash = match find_type as u32 {
        0 => None,
        0x10000 => {
            if para == 0 || m.read_u32(para).map_err(fault)? != 20 {
                return st.fail(teb, 87, 0);
            }
            let ptr = m.read_u64(at(para, 8)?).map_err(fault)?;
            let mut b = [0; 20];
            m.read_bytes(ptr, &mut b).map_err(fault)?;
            Some(b)
        }
        _ => return st.fail(teb, 50, 0),
    };
    let found = members.into_iter().filter(|p| *p > prev).find(|p| {
        t.certs.get(p).is_some_and(|v| {
            intact(m, *p, v)
                && v.refs < u32::MAX
                && hash.is_none_or(|h| sha1::Sha1::digest(&v.der)[..] == h[..])
        })
    });
    let Some(p) = found else {
        return st.fail(teb, 0x80092004, 0);
    };
    t.certs.get_mut(&p).unwrap().refs += 1;
    Ok(p)
}

pub(super) fn register_stores200(r: &mut ImportRegistry, s: &Arc<ServicesState>) {
    macro_rules! bind {
        ($n:expr,$f:expr) => {
            if r.binding("crypt32.dll", $n).is_none() {
                r.register_with_status("crypt32.dll", $n, ServiceStatus::Partial, $f);
            }
        };
    }
    let st = Arc::clone(s);
    bind!("CertOpenSystemStoreW", move |a, c, m| {
        if a.rcx != 0 || a.rdx == 0 {
            return st.fail(c.gs_base, 87, 0);
        }
        let mut units = Vec::new();
        let mut end = false;
        for i in 0..128u64 {
            let x = m.read_u16(at(a.rdx, 2 * i)?).map_err(fault)?;
            if x == 0 {
                end = true;
                break;
            }
            units.push(x);
        }
        let Ok(name) = String::from_utf16(&units) else {
            return st.fail(c.gs_base, 87, 0);
        };
        if !end || name.is_empty() {
            return st.fail(c.gs_base, 87, 0);
        }
        let name = name.to_ascii_uppercase();
        let mut t = st.phoenix_certificates.lock().expect("guest certificates");
        if t.store_handles200.len() >= 128
            || t.stores200.len() >= 32 && !t.stores200.contains_key(&name)
        {
            return st.fail(c.gs_base, 8, 0);
        }
        let Some(next) = t.store_next200.checked_add(1) else {
            return st.fail(c.gs_base, 8, 0);
        };
        let Some(h) = 0x0000_7fe2_0000_0000u64.checked_add(next) else {
            return st.fail(c.gs_base, 8, 0);
        };
        t.store_next200 = next;
        t.stores200.entry(name.clone()).or_default();
        t.store_handles200.insert(h, name);
        Ok(h)
    });
    let st = Arc::clone(s);
    bind!("CertCloseStore", move |a, c, _| {
        cert_close_store200(&st, c.gs_base, a.rcx, a.rdx)
    });
    let st = Arc::clone(s);
    bind!("CertFindCertificateInStore", move |a, c, m| {
        let para = a.get(4, m).map_err(fault)?;
        let prev = a.get(5, m).map_err(fault)?;
        cert_find_in_store200(&st, c.gs_base, m, a.rcx, a.rdx, a.r8, a.r9, para, prev)
    });
}

// PHOENIX 201: explicitly decoded metadata from the same provider that admits CERT_INFO.
#[derive(Default)]
struct Metadata201 {
    subject: Vec<u8>,
    issuer: Vec<u8>,
    eku: Option<Vec<String>>,
}
impl ServicesState {
    pub fn provision_certificate_metadata201(
        &self,
        m: &GuestMemory,
        cert: u64,
        subject: &str,
        issuer: &str,
        eku: Option<Vec<String>>,
    ) -> bool {
        if [subject, issuer]
            .iter()
            .any(|x| x.len() > 4096 || !x.is_ascii() || x.contains('\0'))
        {
            return false;
        }
        if eku.as_ref().is_some_and(|v| {
            v.len() > 64
                || v.iter().any(|x| {
                    x.len() > 128
                        || x.is_empty()
                        || x.split('.').count() < 2
                        || x.split('.')
                            .any(|p| p.is_empty() || p.parse::<u32>().is_err())
                })
        }) {
            return false;
        }
        let mut t = self
            .phoenix_certificates
            .lock()
            .expect("guest certificates");
        if !t.certs.get(&cert).is_some_and(|c| intact(m, cert, c)) {
            return false;
        }
        t.meta201.insert(
            cert,
            Metadata201 {
                subject: subject.as_bytes().to_vec(),
                issuer: issuer.as_bytes().to_vec(),
                eku,
            },
        );
        true
    }
}
impl ServicesState {
    /// The provisioned batch-201 metadata of a synthetic certificate, when the
    /// address is one the harness provisioned: subject and issuer as stored.
    /// The typed crypt32 path consults this for certificates that never had
    /// parseable DER, which the provisioning primitive exists to replace.
    pub(crate) fn provisioned_name201(&self, cert: u64) -> Option<(Vec<u8>, Vec<u8>)> {
        let t = self
            .phoenix_certificates
            .lock()
            .expect("guest certificates");
        let meta = t.meta201.get(&cert)?;
        Some((meta.subject.clone(), meta.issuer.clone()))
    }
}
pub(super) fn register_metadata201(r: &mut ImportRegistry, s: &Arc<ServicesState>) {
    let st = s.clone();
    if r.binding("crypt32.dll", "CertGetNameStringA").is_none() {
        r.register_with_status(
            "crypt32.dll",
            "CertGetNameStringA",
            ServiceStatus::Partial,
            move |a, c, m| {
                let out = a.get(4, m).map_err(fault)?;
                let cap = a.get(5, m).map_err(fault)? as u32 as usize;
                if a.rdx as u32 != 4 || a.r8 as u32 & !1 != 0 || a.r9 != 0 {
                    return st.fail(c.gs_base, 50, 0);
                }
                let t = st.phoenix_certificates.lock().expect("guest certificates");
                if !t.certs.get(&a.rcx).is_some_and(|x| intact(m, a.rcx, x)) {
                    return st.fail(c.gs_base, 87, 0);
                }
                let Some(meta) = t.meta201.get(&a.rcx) else {
                    return st.fail(c.gs_base, 50, 0);
                };
                let text = if a.r8 & 1 != 0 {
                    &meta.issuer
                } else {
                    &meta.subject
                };
                if out == 0 || cap == 0 {
                    return Ok((text.len() + 1) as u64);
                }
                let n = text.len().min(cap - 1);
                let mut b = text[..n].to_vec();
                b.push(0);
                m.write_bytes(out, &b).map_err(fault)?;
                Ok(b.len() as u64)
            },
        );
    }
    let st = s.clone();
    if r.binding("crypt32.dll", "CertGetEnhancedKeyUsage")
        .is_none()
    {
        r.register_with_status(
            "crypt32.dll",
            "CertGetEnhancedKeyUsage",
            ServiceStatus::Partial,
            move |a, c, m| {
                if a.r9 == 0 || !matches!(a.rdx as u32, 0 | 2) {
                    return st.fail(c.gs_base, 87, 0);
                }
                let t = st.phoenix_certificates.lock().expect("guest certificates");
                if !t.certs.get(&a.rcx).is_some_and(|x| intact(m, a.rcx, x)) {
                    return st.fail(c.gs_base, 87, 0);
                }
                let Some(meta) = t.meta201.get(&a.rcx) else {
                    return st.fail(c.gs_base, 50, 0);
                };
                let Some(eku) = &meta.eku else {
                    return st.fail(c.gs_base, 0x80092004, 0);
                };
                let need = 16 + 8 * eku.len() + eku.iter().map(|x| x.len() + 1).sum::<usize>();
                let cap = m.read_u32(a.r9).map_err(fault)? as usize;
                m.check_write(a.r9, 4).map_err(fault)?;
                if a.r8 == 0 {
                    m.write_u32(a.r9, need as u32).map_err(fault)?;
                    return Ok(1);
                }
                if cap < need {
                    m.write_u32(a.r9, need as u32).map_err(fault)?;
                    return st.fail(c.gs_base, 234, 0);
                }
                m.check_write(a.r8, need).map_err(fault)?;
                let mut bytes = vec![0; need];
                p32(&mut bytes, 0, eku.len() as u32);
                if !eku.is_empty() {
                    p64(&mut bytes, 8, at(a.r8, 16)?);
                }
                let mut offset = 16 + 8 * eku.len();
                for (i, oid) in eku.iter().enumerate() {
                    p64(&mut bytes, 16 + 8 * i, at(a.r8, offset as u64)?);
                    bytes[offset..offset + oid.len()].copy_from_slice(oid.as_bytes());
                    offset += oid.len() + 1;
                }
                m.write_bytes(a.r8, &bytes).map_err(fault)?;
                m.write_u32(a.r9, need as u32).map_err(fault)?;
                Ok(1)
            },
        );
    }
    // Binary blob query for a certificate already admitted by the decoder.
    // Unknown blobs are not declared certificates, and no trust is asserted.
    let st = s.clone();
    if r.binding("crypt32.dll", "CryptQueryObject").is_none() {
        r.register_with_status(
            "crypt32.dll",
            "CryptQueryObject",
            ServiceStatus::Partial,
            move |a, c, m| {
                let flags = a.get(4, m).map_err(fault)?;
                let enc = a.get(5, m).map_err(fault)?;
                let kind = a.get(6, m).map_err(fault)?;
                let fmt = a.get(7, m).map_err(fault)?;
                let store = a.get(8, m).map_err(fault)?;
                let msg = a.get(9, m).map_err(fault)?;
                let out = a.get(10, m).map_err(fault)?;
                if a.rcx as u32 != 2
                    || a.rdx == 0
                    || a.r8 & 2 == 0
                    || a.r9 & 2 == 0
                    || flags != 0
                    || store != 0
                {
                    return st.fail(c.gs_base, 50, 0);
                }
                let n = m.read_u32(a.rdx).map_err(fault)? as usize;
                if n == 0 || n > MAX_CERT {
                    return st.fail(c.gs_base, 87, 0);
                }
                let p = m.read_u64(at(a.rdx, 8)?).map_err(fault)?;
                let mut der = vec![0; n];
                m.read_bytes(p, &mut der).map_err(fault)?;
                let mut t = st.phoenix_certificates.lock().expect("guest certificates");
                let Some(cert) = t
                    .certs
                    .iter()
                    .find(|(p, v)| v.der == der && v.refs < u32::MAX && intact(m, **p, v))
                    .map(|(&p, _)| p)
                else {
                    return st.fail(c.gs_base, 0x80092009, 0);
                };
                for (p, n) in [(enc, 4), (kind, 4), (fmt, 4), (msg, 8), (out, 8)] {
                    if p != 0 {
                        m.check_write(p, n).map_err(fault)?;
                    }
                }
                if enc != 0 {
                    m.write_u32(enc, 1).map_err(fault)?;
                }
                if kind != 0 {
                    m.write_u32(kind, 1).map_err(fault)?;
                }
                if fmt != 0 {
                    m.write_u32(fmt, 1).map_err(fault)?;
                }
                if msg != 0 {
                    m.write_u64(msg, 0).map_err(fault)?;
                }
                if out != 0 {
                    m.write_u64(out, cert).map_err(fault)?;
                    t.certs.get_mut(&cert).unwrap().refs += 1;
                }
                Ok(1)
            },
        );
    }
}

// PHOENIX 208: search the explicitly provisioned store without requiring a
// private key, using the existing independent chain validator and trust masks.
// No-key mode is a documented search criterion, not a verification override.
fn find_chain208(
    s: &ServicesState,
    a: &Win64Args,
    teb: u64,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let para = a.get(4, m).map_err(fault)?;
    let prev = a.get(5, m).map_err(fault)?;
    let after = if prev != 0 {
        let origin = {
            let t = s.phoenix_certificates.lock().expect("guest certificates");
            t.chains
                .get(&prev)
                .map(|c| (c.search_store208, c.members.first().copied()))
        };
        let Some((store, Some(leaf))) = origin else {
            return s.fail(teb, 87, 0);
        };
        free_chain(s, m, prev)?;
        if store != Some(a.rcx) {
            return s.fail(teb, 87, 0);
        }
        leaf
    } else {
        0
    };
    let members = {
        let t = s.phoenix_certificates.lock().expect("guest certificates");
        let Some(name) = t.store_handles200.get(&a.rcx) else {
            return s.fail(teb, 6, 0);
        };
        t.stores200.get(name).cloned().unwrap_or_default()
    };
    if a.rdx as u32 & 0xffff != 1 || a.r9 as u32 != 1 || para == 0 {
        return s.fail(teb, 87, 0);
    }
    let flags = a.r8 as u32;
    // No available private-key association in this runtime. Do not claim one.
    if flags & 0x4000 == 0 {
        return s.fail(teb, 0x80092004, 0);
    }
    if flags & !0x4000 != 0 {
        return s.fail(teb, 50, 0);
    }
    let size = m.read_u32(para).map_err(fault)? as usize;
    if !matches!(size, 56 | 72) {
        return s.fail(teb, 50, 0);
    }
    let mut buf = vec![0; size];
    m.read_bytes(para, &mut buf).map_err(fault)?;
    // All-issuer/all-usage query only; do not silently drop requested filters.
    // x64 fields: cbSize, padding, usage, keySpec, acquireFlags, cIssuer,
    // padding, rgIssuer, callback, callbackArg (56 bytes with alignment).
    if buf[4..].iter().any(|b| *b != 0) {
        return s.fail(teb, 50, 0);
    }
    for leaf in members.into_iter().filter(|p| *p > after) {
        let valid = {
            let t = s.phoenix_certificates.lock().expect("guest certificates");
            t.certs.get(&leaf).is_some_and(|c| intact(m, leaf, c))
        };
        if !valid {
            continue;
        }
        let chain = build_chain_core208(s, teb, m, leaf, None)?;
        if chain == 0 {
            return Ok(0);
        }
        s.phoenix_certificates
            .lock()
            .expect("guest certificates")
            .chains
            .get_mut(&chain)
            .expect("new chain")
            .search_store208 = Some(a.rcx);
        return Ok(chain);
    }
    s.fail(teb, 0x80092004, 0)
}
pub(super) fn register_find208(r: &mut ImportRegistry, s: &Arc<ServicesState>) {
    let st = s.clone();
    r.register_with_status(
        "crypt32.dll",
        "CertFindChainInStore",
        ServiceStatus::Partial,
        move |a, c, m| find_chain208(&st, a, c.gs_base, m),
    );
}

#[cfg(test)]
mod phoenix_lxiv_wnf_delivery_tests {
    use super::*;
    use crate::memory::MemoryPermissions;

    #[test]
    fn authored_publication_delivery_retry_and_cleanup() {
        let s = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        m.map_region_with_data(0x20000, 4096, MemoryPermissions::READ_EXECUTE, &[0xc3])
            .unwrap();
        let name = 0x1234u64; // Original fixture state, not a system state name.
        let teb = 7;
        let context = 0x4567;
        assert_eq!(s.publish_guest_wnf_next(name, b"initial"), Some(1));
        let rsp = 0x10100;
        m.write_u64(rsp + 40, context).unwrap();
        for offset in [48, 56, 64] {
            m.write_u64(rsp + offset, 0).unwrap();
        }
        let a = Win64Args {
            rcx: 0x10000,
            rdx: name,
            r8: 1,
            r9: 0x20000,
            rsp,
        };
        assert_eq!(subscribe(&s, &a, teb, &mut m).unwrap(), 0);
        let id = m.read_u64(0x10000).unwrap();
        let args = Win64Args {
            rcx: id,
            rdx: 0,
            r8: 0,
            r9: 0,
            rsp,
        };
        let scratch = 0x10200;
        assert!(matches!(
            pump(&s, &args, teb, &mut m, scratch).unwrap(),
            CallbackStart::Return(0)
        ));
        assert_eq!(s.publish_guest_wnf_next(name, b"updated"), Some(2));
        assert!(matches!(
            pump(&s, &args, teb + 1, &mut m, scratch).unwrap(),
            CallbackStart::Return(UNSUPPORTED)
        ));
        for status in [BAD, 0] {
            let CallbackStart::Call {
                mut task,
                entry,
                args: actual,
            } = pump(&s, &args, teb, &mut m, scratch).unwrap()
            else {
                panic!("expected delivery");
            };
            assert_eq!(entry, 0x20000);
            assert_eq!(actual, [name, 2, 0, context]);
            let ptr = m.read_u64(scratch).unwrap();
            assert_eq!(m.read_u64(scratch + 8).unwrap(), 7);
            let mut data = [0; 7];
            m.read_bytes(ptr, &mut data).unwrap();
            assert_eq!(&data, b"updated");
            assert_eq!(unsubscribe_completed(&s, id, teb).unwrap(), UNSUPPORTED);
            assert!(
                matches!(task.resume(status, 0, &mut m).unwrap(), CallbackStep::Return(v) if v == status)
            );
            assert_eq!(m.heap_allocation_size(PROCESS_HEAP, ptr), None);
        }
        assert!(matches!(
            pump(&s, &args, teb, &mut m, scratch).unwrap(),
            CallbackStart::Return(0)
        ));
        assert_eq!(unsubscribe_completed(&s, id, teb).unwrap(), 0);
        assert!(matches!(
            pump(&s, &args, teb, &mut m, scratch).unwrap(),
            CallbackStart::Return(BAD)
        ));
    }
}
