// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest-only allocator, CRT callback and diagnostic services. No host identity or trust grants.
use super::ServicesState;
use crate::{
    cpu::ExitReason,
    imports::{CallbackStart, CallbackStep, CallbackTask, ImportRegistry, ServiceStatus},
    memory::{GuestMemory, MemoryError, PROCESS_HEAP},
};
use std::sync::{Arc, Mutex};
const COM: &str = "api-ms-win-core-com-l1-1-0.dll";
const CRT: &str = "api-ms-win-crt-heap-l1-1-0.dll";
const ALLOC: &str = "xenora_malloc201.dll";
const IID_MALLOC: [u8; 16] = [2, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46];
const IID_UNKNOWN: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46];
fn fault(e: MemoryError) -> ExitReason {
    ExitReason::MemoryFault(e)
}
fn at(p: u64, n: u64) -> Result<u64, ExitReason> {
    p.checked_add(n).ok_or_else(|| fault(MemoryError::Overflow))
}
struct NewResult;
impl CallbackTask for NewResult {
    fn resume(&mut self, v: u64, _: u64, _: &mut GuestMemory) -> Result<CallbackStep, ExitReason> {
        Ok(CallbackStep::Return(u64::from(v as u32 != 0)))
    }
}
#[derive(Default)]
struct Allocator {
    object: u64,
    refs: u32,
}
fn valid(t: &Allocator, m: &GuestMemory, p: u64) -> bool {
    p != 0
        && p == t.object
        && t.refs > 0
        && m.heap_allocation_size(PROCESS_HEAP, p) == Some(80)
        && m.read_u64(p).ok() == Some(p + 8)
}
struct Source<'a> {
    m: &'a GuestMemory,
    args: &'a crate::imports::Win64Args,
    index: usize,
}
impl super::crt_format::Source for Source<'_> {
    fn argument(&mut self) -> Result<u64, MemoryError> {
        if self.index >= 64 {
            return Err(MemoryError::Overflow);
        }
        let v = self.args.get(self.index, self.m)?;
        self.index += 1;
        Ok(v)
    }
    fn string(&mut self, address: u64, limit: usize) -> Result<Vec<u8>, MemoryError> {
        let mut b = Vec::new();
        for i in 0..limit.min(65536) {
            let p = address.checked_add(i as u64).ok_or(MemoryError::Overflow)?;
            let x = self.m.read_u8(p)?;
            if x == 0 {
                break;
            }
            b.push(x);
        }
        Ok(b)
    }
}
pub(super) fn register(r: &mut ImportRegistry, s: &Arc<ServicesState>) {
    macro_rules! bind {
        ($m:expr,$n:expr,$f:expr) => {
            if r.binding($m, $n).is_none() {
                r.register_with_status($m, $n, ServiceStatus::Partial, $f);
            }
        };
    }
    // Public CRT handler is independent of the private CRT instance.
    let handler = Arc::new(Mutex::new(0u64));
    let h = handler.clone();
    bind!("ucrtbase.dll", "_set_new_handler", move |a, _, m| {
        if a.rcx != 0 && m.fetch_instruction_byte(a.rcx).is_err() {
            return Err(ExitReason::IllegalInstruction(0xfe));
        }
        Ok(std::mem::replace(
            &mut *h.lock().expect("new handler"),
            a.rcx,
        ))
    });
    let h = handler.clone();
    bind!("ucrtbase.dll", "_query_new_handler", move |_, _, _| Ok(*h
        .lock()
        .expect("new handler")));
    if r.binding(CRT, "_callnewh").is_none() {
        r.register_callback_task(
            CRT,
            "_callnewh",
            ServiceStatus::Partial,
            move |a, _, m, _| {
                let entry = *handler.lock().expect("new handler");
                if entry == 0 {
                    return Ok(CallbackStart::Return(0));
                }
                if m.fetch_instruction_byte(entry).is_err() {
                    return Err(ExitReason::IllegalInstruction(0xfe));
                }
                Ok(CallbackStart::Call {
                    task: Box::new(NewResult),
                    entry,
                    args: [a.rcx, 0, 0, 0],
                })
            },
        );
    }
    // Match the existing synthetic desktop profile (GetVersionEx: 10.0.19041).
    bind!("ntdll.dll", "RtlGetDeviceFamilyInfoEnum", |a, _, m| {
        for (p, n) in [(a.rcx, 8), (a.rdx, 4), (a.r8, 4)] {
            if p != 0 {
                m.check_write(p, n).map_err(fault)?;
            }
        }
        if a.rcx != 0 {
            m.write_u64(a.rcx, (10u64 << 48) | (19041u64 << 16))
                .map_err(fault)?;
        }
        if a.rdx != 0 {
            m.write_u32(a.rdx, 3).map_err(fault)?;
        }
        if a.r8 != 0 {
            m.write_u32(a.r8, 0).map_err(fault)?;
        }
        Ok(0)
    });
    // Format guest data through the existing bounded formatter, never as a host format string.
    bind!("ntdll.dll", "DbgPrintEx", |a, _, m| {
        if a.r8 == 0 {
            return Ok(0xc000000d);
        }
        let mut fmt = Vec::new();
        let mut ended = false;
        for i in 0..4096 {
            let b = m.read_u8(at(a.r8, i)?).map_err(fault)?;
            if b == 0 {
                ended = true;
                break;
            }
            fmt.push(b);
        }
        if !ended {
            return Ok(0xc000000d);
        }
        let mut source = Source {
            m,
            args: a,
            index: 3,
        };
        let result = super::crt_format::format(
            &fmt,
            &mut source,
            super::crt_format::Floats {
                three_digit_exponents: false,
                standard_rounding: true,
            },
        );
        match result {
            Ok(b) => {
                if std::env::var_os("XENORA_GUEST_DEBUG_PRINT").is_some() {
                    eprintln!(
                        "[guest-debug {}:{}] {:?}",
                        a.rcx as u32,
                        a.rdx as u32,
                        String::from_utf8_lossy(&b[..b.len().min(512)])
                    );
                }
                Ok(0)
            }
            Err(super::crt_format::FormatError::Fault(e)) => Err(fault(e)),
            Err(_) => Ok(0xc000000d),
        }
    });
    // IMalloc shares the existing task allocator heap and has real IUnknown lifetime.
    let obj = Arc::new(Mutex::new(Allocator::default()));
    let t = obj.clone();
    bind!(ALLOC, "QueryInterface", move |a, _, m| {
        let mut t = t.lock().expect("IMalloc");
        if !valid(&t, m, a.rcx) || a.rdx == 0 || a.r8 == 0 {
            return Ok(0x80070057);
        }
        m.check_write(a.r8, 8).map_err(fault)?;
        let mut iid = [0; 16];
        m.read_bytes(a.rdx, &mut iid).map_err(fault)?;
        if iid != IID_UNKNOWN && iid != IID_MALLOC {
            m.write_u64(a.r8, 0).map_err(fault)?;
            return Ok(0x80004002);
        }
        let Some(n) = t.refs.checked_add(1) else {
            return Ok(0x8007000e);
        };
        m.write_u64(a.r8, a.rcx).map_err(fault)?;
        t.refs = n;
        Ok(0)
    });
    let t = obj.clone();
    bind!(ALLOC, "AddRef", move |a, _, m| {
        let mut t = t.lock().expect("IMalloc");
        if !valid(&t, m, a.rcx) {
            return Err(ExitReason::IllegalInstruction(0xfe));
        }
        t.refs = t
            .refs
            .checked_add(1)
            .ok_or(ExitReason::IllegalInstruction(0xfe))?;
        Ok(t.refs as u64)
    });
    let t = obj.clone();
    bind!(ALLOC, "Release", move |a, _, m| {
        let mut t = t.lock().expect("IMalloc");
        if !valid(&t, m, a.rcx) {
            return Err(ExitReason::IllegalInstruction(0xfe));
        }
        t.refs -= 1;
        if t.refs == 0 {
            if !m.release_heap_allocation(PROCESS_HEAP, t.object) {
                return Err(ExitReason::IllegalInstruction(0xfe));
            }
            t.object = 0;
        }
        Ok(t.refs as u64)
    });
    for name in [
        "Alloc",
        "Realloc",
        "Free",
        "GetSize",
        "DidAlloc",
        "HeapMinimize",
    ] {
        let t = obj.clone();
        let st = s.clone();
        bind!(ALLOC, name, move |a, c, m| {
            if !valid(&t.lock().expect("IMalloc"), m, a.rcx) {
                return Err(ExitReason::IllegalInstruction(0xfe));
            }
            let mut ctx = crate::runtime::ServiceContext {
                state: &st,
                teb: c.gs_base,
                memory: m,
            };
            match name {
                "Alloc" => super::com::co_task_mem_alloc(&mut ctx, a.rdx),
                "Realloc" => super::com::co_task_mem_realloc(&mut ctx, a.rdx, a.r8),
                "Free" => {
                    super::com::co_task_mem_free(&mut ctx, a.rdx)?;
                    Ok(0)
                }
                "GetSize" | "DidAlloc" => {
                    let size = super::com::task_heap(&st, ctx.memory)
                        .and_then(|h| ctx.memory.heap_allocation_size(h, a.rdx));
                    Ok(if name == "GetSize" {
                        size.map_or(u64::MAX, |n| n as u64)
                    } else {
                        u64::from(size.is_some())
                    })
                }
                _ => Ok(0),
            }
        });
    }
    let tramp = r.dynamic_trampolines();
    let mut methods = Vec::new();
    for n in [
        "QueryInterface",
        "AddRef",
        "Release",
        "Alloc",
        "Realloc",
        "Free",
        "GetSize",
        "DidAlloc",
        "HeapMinimize",
    ] {
        let i = r.service_index(ALLOC, n).expect("IMalloc method");
        methods.push(tramp.expose(i));
    }
    let st = s.clone();
    bind!(COM, "CoGetMalloc", move |a, c, m| {
        if a.rcx as u32 != 1 || a.rdx == 0 {
            return Ok(0x80070057);
        }
        m.check_write(a.rdx, 8).map_err(fault)?;
        if st.com().apartment_type(c.gs_base).is_none() {
            m.write_u64(a.rdx, 0).map_err(fault)?;
            return Ok(0x800401f0);
        }
        let mut t = obj.lock().expect("IMalloc");
        if t.refs == 0 {
            let Ok(p) = m.map_heap_allocation(PROCESS_HEAP, 80) else {
                return Ok(0x8007000e);
            };
            let mut bytes = (p + 8).to_le_bytes().to_vec();
            for v in &methods {
                bytes.extend(v.to_le_bytes());
            }
            if let Err(e) = m.write_bytes(p, &bytes) {
                m.release_heap_allocation(PROCESS_HEAP, p);
                return Err(fault(e));
            }
            t.object = p;
        } else if !valid(&t, m, t.object) {
            return Err(ExitReason::IllegalInstruction(0xfe));
        }
        let Some(n) = t.refs.checked_add(1) else {
            return Ok(0x8007000e);
        };
        m.write_u64(a.rdx, t.object).map_err(fault)?;
        t.refs = n;
        Ok(0)
    });
}
