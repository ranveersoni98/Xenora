// SPDX-License-Identifier: GPL-3.0-or-later
//! Tagged fixture contracts, NOT an Xbox D3D12 device ABI.
use super::ServicesState;
use crate::cpu::ExitReason;
use crate::graphics::GraphicsHandle;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, PROCESS_HEAP};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

const DLL: &str = "d3d12_xs.dll";
const FIX: &str = "xenora_d3d12_xs_fixture.dll";
const VM_TAG: u32 = 0x314d5658; // XVM1
const DEVICE_TAG: u32 = 0x31445658; // XVD1
const ALIGN: u64 = 65536;
const MAX_WINDOW: u64 = 256 * 1024 * 1024;
const MAX_OBJECTS: usize = 32;
const INVALID: u64 = 0x80070057;
const POINTER: u64 = 0x80004003;
const NOINTERFACE: u64 = 0x80004002;
const UNSUPPORTED: u64 = 0x80004001;
const BUSY: u64 = 0x800700aa;
const OOM: u64 = 0x8007000e;
const FAIL: u64 = 0x80004005;
const LIMIT: ExitReason = ExitReason::IllegalInstruction(0xfe);
const UNKNOWN: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46];
const SLOTS: [&str; 3] = ["QueryInterface", "AddRef", "Release"];

fn word(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn qword(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}
fn readable(m: &GuestMemory, p: u64, n: usize) -> bool {
    p != 0 && p.checked_add(n as u64).is_some() && m.validate_access(p, n, "read").is_ok()
}
fn writable(m: &GuestMemory, p: u64, n: usize) -> bool {
    p != 0 && p.checked_add(n as u64).is_some() && m.validate_access(p, n, "write").is_ok()
}
fn disjoint(a: u64, n: u64, b: u64, m: u64) -> bool {
    match (a.checked_add(n), b.checked_add(m)) {
        (Some(x), Some(y)) => x <= b || y <= a,
        _ => false,
    }
}
fn fault(e: crate::memory::MemoryError) -> ExitReason {
    ExitReason::MemoryFault(e)
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Window {
    base: u64,
    size: u64,
}
fn parse_window(b: &[u8; 24]) -> Result<Window, u64> {
    if word(b, 0) != VM_TAG || word(b, 4) != 0 {
        return Err(UNSUPPORTED);
    }
    let (base, size) = (qword(b, 8), qword(b, 16));
    if base == 0
        || base % ALIGN != 0
        || size == 0
        || size % ALIGN != 0
        || size > MAX_WINDOW
        || base.checked_add(size).is_none_or(|end| end > 1u64 << 48)
    {
        return Err(INVALID);
    }
    Ok(Window { base, size })
}
struct Device {
    handle: GraphicsHandle,
    refs: u32,
    va: u64,
}
#[derive(Default)]
struct State {
    window: Option<Window>,
    devices: BTreeMap<u64, Device>,
}
impl State {
    fn configure(&mut self, w: Window) -> Result<(), u64> {
        if self.window == Some(w) {
            return Ok(());
        }
        if !self.devices.is_empty() {
            return Err(BUSY);
        }
        self.window = Some(w);
        Ok(())
    }
    fn reserve(&self) -> Result<u64, u64> {
        let w = self.window.ok_or(INVALID)?;
        if self.devices.len() >= MAX_OBJECTS {
            return Err(OOM);
        }
        (0..w.size / ALIGN)
            .map(|i| w.base + i * ALIGN)
            .find(|va| !self.devices.values().any(|d| d.va == *va))
            .ok_or(OOM)
    }
    fn valid_out(&self, m: &GuestMemory, out: u64) -> bool {
        writable(m, out, 8) && self.devices.keys().all(|p| disjoint(*p, 32, out, 8))
    }
}

fn wave48_configure_native(m: &mut GuestMemory, p: u64) -> Result<u64, ExitReason> {
    if !readable(m, p, 32) || !writable(m, p + 16, 16) {
        return Ok(INVALID);
    }
    let mut b = [0; 32];
    m.read_bytes(p, &mut b).map_err(fault)?;
    if word(&b, 0) != 0 || word(&b, 8) != 0 {
        return Ok(UNSUPPORTED);
    }
    let (low, high) = match m.wave48_configure_gpu_va(word(&b, 4)) {
        Ok(bounds) => bounds,
        Err(hr) => return Ok(u64::from(hr)),
    };
    let mut bounds = [0; 16];
    bounds[..8].copy_from_slice(&low.to_le_bytes());
    bounds[8..].copy_from_slice(&high.to_le_bytes());
    m.write_bytes(p + 16, &bounds).map_err(fault)?;
    Ok(0)
}

pub(super) fn register_with_objects(
    registry: &mut ImportRegistry,
    host: &Arc<ServicesState>,
    d3d_objects: &Arc<Mutex<super::d3d12_device::Objects>>,
) {
    register_inner(registry, host, Some(Arc::clone(d3d_objects)));
}

fn register_inner(
    registry: &mut ImportRegistry,
    host: &Arc<ServicesState>,
    d3d_objects: Option<Arc<Mutex<super::d3d12_device::Objects>>>,
) {
    registry.register_with_status(
        FIX,
        "ConfigureSparseFixture",
        ServiceStatus::Partial,
        |a, _, m| {
            if a.rcx != u64::from(VM_TAG) {
                return Ok(INVALID);
            }
            let Ok(count) = u32::try_from(a.rdx) else {
                return Ok(INVALID);
            };
            Ok(match m.wave48_configure_gpu_va(count) {
                Ok(_) => 0,
                Err(hr) => u64::from(hr),
            })
        },
    );
    // Explicit fixture ABI: (XVM1 tag, count, output[2] u64).
    // Validate and write the entire output before committing configuration.
    registry.register_with_status(
        FIX,
        "ConfigureSparseBoundsFixture",
        ServiceStatus::Partial,
        |a, _, m| {
            if a.rcx != u64::from(VM_TAG) || !writable(m, a.r8, 16) {
                return Ok(INVALID);
            }
            let Ok(count) = u32::try_from(a.rdx) else {
                return Ok(INVALID);
            };
            let (low, high) = match m.wave107_sparse_bounds_preflight(count) {
                Ok(bounds) => bounds,
                Err(hr) => return Ok(u64::from(hr)),
            };
            let mut output = [0u8; 16];
            output[..8].copy_from_slice(&low.to_le_bytes());
            output[8..].copy_from_slice(&high.to_le_bytes());
            m.write_bytes(a.r8, &output).map_err(fault)?;
            // The exclusive memory borrow ensures preflight remains valid.
            Ok(match m.wave48_configure_gpu_va(count) {
                Ok(_) => 0,
                Err(hr) => u64::from(hr),
            })
        },
    );
    registry.register_with_status(
        FIX,
        "ReserveSparseFixture",
        ServiceStatus::Partial,
        |a, _, m| Ok(m.wave48_reserve_gpu_va(a.rcx, a.rdx).unwrap_or(0)),
    );
    registry.register_with_status(
        FIX,
        "CommitSparseFixture",
        ServiceStatus::Partial,
        |a, _, m| Ok(m.wave49_commit_gpu_va(a.rcx).unwrap_or(0)),
    );
    // Xenora-owned fixture ABI: promote an exact software reservation.
    registry.register_with_status(
        FIX,
        "CommitReservedSparseFixture",
        ServiceStatus::Partial,
        |a, _, m| Ok(m.wave101_commit_reserved_gpu_va(a.rcx).unwrap_or(0)),
    );
    registry.register_with_status(
        FIX,
        "DecommitSparseFixture",
        ServiceStatus::Partial,
        |a, _, m| Ok(u64::from(m.wave103_decommit_to_reservation(a.rcx))),
    );
    // Two little-endian u64 values: logical committed bytes, resident
    // software page payload bytes. Neither value is host GPU memory usage.
    registry.register_with_status(
        FIX,
        "QuerySparseUsageFixture",
        ServiceStatus::Partial,
        |a, _, m| {
            if !writable(m, a.rcx, 16) {
                return Ok(INVALID);
            }
            let (logical, resident) = m.wave50_xmem_usage();
            let mut output = [0u8; 16];
            output[..8].copy_from_slice(&logical.to_le_bytes());
            output[8..].copy_from_slice(&resident.to_le_bytes());
            m.write_bytes(a.rcx, &output).map_err(fault)?;
            Ok(0)
        },
    );
    registry.register_with_status(
        FIX,
        "ReleaseSparseReservation",
        ServiceStatus::Partial,
        |a, _, m| {
            Ok(u64::from(
                m.wave48_release_gpu_va(a.rcx) || m.wave49_release_gpu_va(a.rcx),
            ))
        },
    );
    registry.register_with_status(
        FIX,
        "FillGuestMemoryFixture",
        ServiceStatus::Partial,
        |a, _, m| {
            let Ok(byte) = u8::try_from(a.r8) else {
                return Ok(INVALID);
            };
            m.wave51_fill_bytes(a.rcx, a.rdx, byte).map_err(fault)?;
            Ok(0)
        },
    );

    let shared = Arc::new(Mutex::new(State::default()));
    let s = Arc::clone(&shared);
    registry.register_with_status(
        DLL,
        "D3D12ConfigureVirtualMemoryX",
        ServiceStatus::Partial,
        move |a, _, m| {
            if a.rcx == 0 {
                return Ok(POINTER);
            }
            if !readable(m, a.rcx, 4) {
                return Ok(INVALID);
            }
            if std::env::var_os("XENORA_VM_TRACE").is_some() {
                eprintln!("[vm-config] ptr={:#x}", a.rcx);
                for offset in (0u64..32).step_by(4) {
                    eprintln!(
                        "[vm-config] offset={:#04x} value={:?}",
                        offset,
                        m.read_u32(a.rcx + offset)
                    );
                }
            }
            if m.read_u32(a.rcx).map_err(fault)? != VM_TAG {
                return wave48_configure_native(m, a.rcx);
            }
            let mut b = [0; 24];
            if !readable(m, a.rcx, b.len()) {
                return Ok(INVALID);
            }
            m.read_bytes(a.rcx, &mut b).map_err(fault)?;
            let w = match parse_window(&b) {
                Ok(w) => w,
                Err(e) => return Ok(e),
            };
            let mut st = s.lock().map_err(|_| LIMIT)?;
            Ok(st.configure(w).err().unwrap_or(0))
        },
    );
    for (slot, name) in SLOTS.into_iter().enumerate() {
        let s = Arc::clone(&shared);
        let h = Arc::clone(host);
        registry.register_with_status(FIX, name, ServiceStatus::Partial, move |a, _, m| {
            let mut st = s.lock().map_err(|_| LIMIT)?;
            if !st.devices.contains_key(&a.rcx) || !readable(m, a.rcx, 32) {
                return Err(LIMIT);
            }
            match slot {
                0 => {
                    if a.r8 == 0 {
                        return Ok(POINTER);
                    }
                    if !st.valid_out(m, a.r8)
                        || !readable(m, a.rdx, 16)
                        || !disjoint(a.rdx, 16, a.r8, 8)
                    {
                        return Ok(INVALID);
                    }
                    let mut iid = [0; 16];
                    m.read_bytes(a.rdx, &mut iid).map_err(fault)?;
                    if iid != UNKNOWN {
                        m.write_u64(a.r8, 0).map_err(fault)?;
                        return Ok(NOINTERFACE);
                    }
                    let d = st.devices.get_mut(&a.rcx).ok_or(LIMIT)?;
                    let next = d.refs.checked_add(1).ok_or(LIMIT)?;
                    m.write_u64(a.r8, a.rcx).map_err(fault)?;
                    d.refs = next;
                    Ok(0)
                }
                1 => {
                    let d = st.devices.get_mut(&a.rcx).ok_or(LIMIT)?;
                    d.refs = d.refs.checked_add(1).ok_or(LIMIT)?;
                    Ok(u64::from(d.refs))
                }
                2 => {
                    let d = st.devices.get_mut(&a.rcx).ok_or(LIMIT)?;
                    if d.refs > 1 {
                        d.refs -= 1;
                        return Ok(u64::from(d.refs));
                    }
                    // Do not silently destroy a graphics device with live children.
                    h.graphics
                        .lock()
                        .map_err(|_| LIMIT)?
                        .destroy_device(d.handle)
                        .map_err(|_| LIMIT)?;
                    st.devices.remove(&a.rcx);
                    if !m.release_heap_allocation(PROCESS_HEAP, a.rcx) {
                        return Err(LIMIT);
                    }
                    Ok(0)
                }
                _ => Err(LIMIT),
            }
        });
    }
    let entries = SLOTS.map(|name| {
        registry
            .dynamic_trampolines()
            .expose(registry.service_index(FIX, name).expect("D3D fixture slot"))
    });
    let s = Arc::clone(&shared);
    let h = Arc::clone(host);
    let d3d_objs = d3d_objects.clone();
    registry.register_with_status(
        DLL,
        "D3D12XboxCreateDevice",
        ServiceStatus::Partial,
        move |a, _, m| {
            // Public argument order: adapter, parameters, RIID, ppDevice.
            if std::env::var_os("XENORA_CXV_WINDOW_TRACE").is_some() {
                eprintln!("[phoenix-cxv] D3D12XboxCreateDevice adapter={:#x} params={:#x} iid={:#x} out={:#x}", a.rcx, a.rdx, a.r8, a.r9);
            }
            if a.r9 == 0 || a.r8 == 0 || a.rdx == 0 {
                return Ok(POINTER);
            }
            let mut st = s.lock().map_err(|_| LIMIT)?;
            if !st.valid_out(m, a.r9)
                || !disjoint(a.rdx, 8, a.r9, 8)
                || !disjoint(a.r8, 16, a.r9, 8)
            {
                return Ok(INVALID);
            }
            if !readable(m, a.rdx, 4) || !readable(m, a.r8, 16) {
                return Ok(INVALID);
            }
            let tag_or_version = m.read_u32(a.rdx).map_err(fault)?;
            if tag_or_version != DEVICE_TAG {
                m.write_u64(a.r9, 0).map_err(fault)?;
                let valid_xs_version = (0x0002_0000..=0x0002_0004).contains(&tag_or_version);
                if !valid_xs_version {
                    return Ok(UNSUPPORTED);
                }
                let Some(ref objs) = d3d_objs else {
                    return Ok(UNSUPPORTED);
                };
                if a.rcx != 0 {
                    let guard = objs.lock().map_err(|_| LIMIT)?;
                    let valid_adapter = guard
                        .0
                        .get(&a.rcx)
                        .is_some_and(|obj| obj.kind == super::d3d12_device::Kind::DxgiAdapter);
                    if !valid_adapter {
                        return Ok(UNSUPPORTED);
                    }
                }
                let mut iid = [0; 16];
                m.read_bytes(a.r8, &mut iid).map_err(fault)?;
                let result = super::d3d12_device::create_xbox_device_object(&h, objs, m, &iid, a.r9);
                if std::env::var_os("XENORA_CXV_WINDOW_TRACE").is_some() {
                    eprintln!("[phoenix-cxv] D3D12XboxCreateDevice version={tag_or_version:#x} iid={iid:02x?} result={result:?} out={:?}", m.read_u64(a.r9));
                }
                return result;
            }
            if !readable(m, a.rdx, 8) {
                return Ok(INVALID);
            }
            let mut iid = [0; 16];
            m.read_bytes(a.r8, &mut iid).map_err(fault)?;
            m.write_u64(a.r9, 0).map_err(fault)?;
            if a.rcx != 0 || m.read_u32(a.rdx + 4).map_err(fault)? != 0 {
                return Ok(UNSUPPORTED);
            }
            if iid != UNKNOWN {
                return Ok(NOINTERFACE);
            }
            let va = match st.reserve() {
                Ok(v) => v,
                Err(e) => return Ok(e),
            };
            let object = match m.map_heap_allocation(PROCESS_HEAP, 32) {
                Ok(p) => p,
                Err(_) => return Ok(OOM),
            };
            let mut bytes = Vec::with_capacity(32);
            bytes.extend_from_slice(&(object + 8).to_le_bytes());
            for e in entries {
                bytes.extend_from_slice(&e.to_le_bytes());
            }
            if let Err(e) = m.write_bytes(object, &bytes) {
                m.release_heap_allocation(PROCESS_HEAP, object);
                return Err(fault(e));
            }
            let mut gfx = h.graphics.lock().map_err(|_| LIMIT)?;
            let handle = match gfx.create_device() {
                Ok(d) => d,
                Err(_) => {
                    m.release_heap_allocation(PROCESS_HEAP, object);
                    return Ok(FAIL);
                }
            };
            if let Err(e) = m.write_u64(a.r9, object) {
                let _ = gfx.destroy_device(handle);
                m.release_heap_allocation(PROCESS_HEAP, object);
                return Err(fault(e));
            }
            st.devices.insert(
                object,
                Device {
                    handle,
                    refs: 1,
                    va,
                },
            );
            Ok(0)
        },
    );
    // Explicit fixture-only way to connect to the existing graphics ABI.
    let s = Arc::clone(&shared);
    registry.register_with_status(
        FIX,
        "GetGraphicsHandle",
        ServiceStatus::Partial,
        move |a, _, m| {
            let st = s.lock().map_err(|_| LIMIT)?;
            let Some(d) = st.devices.get(&a.rcx) else {
                return Ok(INVALID);
            };
            if !st.valid_out(m, a.rdx) {
                return Ok(INVALID);
            }
            m.write_u64(a.rdx, d.handle.to_u64()).map_err(fault)?;
            Ok(0)
        },
    );
    registry.register_with_status(
        FIX,
        "GetLogicalVa",
        ServiceStatus::Partial,
        move |a, _, m| {
            let st = shared.lock().map_err(|_| LIMIT)?;
            let Some(d) = st.devices.get(&a.rcx) else {
                return Ok(INVALID);
            };
            if !st.valid_out(m, a.rdx) {
                return Ok(INVALID);
            }
            m.write_u64(a.rdx, d.va).map_err(fault)?;
            Ok(0)
        },
    );
}
#[cfg(test)]
mod tests {
    use super::*;
    fn desc(base: u64, size: u64) -> [u8; 24] {
        let mut b = [0; 24];
        b[..4].copy_from_slice(&VM_TAG.to_le_bytes());
        b[8..16].copy_from_slice(&base.to_le_bytes());
        b[16..].copy_from_slice(&size.to_le_bytes());
        b
    }
    #[test]
    fn wave42_window_bounds() {
        assert_eq!(
            parse_window(&desc(ALIGN, ALIGN)),
            Ok(Window {
                base: ALIGN,
                size: ALIGN
            })
        );
        assert_eq!(parse_window(&desc(1, ALIGN)), Err(INVALID));
        assert_eq!(parse_window(&desc(ALIGN, 0)), Err(INVALID));
        assert_eq!(
            parse_window(&desc(u64::MAX - ALIGN + 1, ALIGN)),
            Err(INVALID)
        );
        assert_eq!(parse_window(&[0; 24]), Err(UNSUPPORTED));
    }
    #[test]
    fn wave42_reservation_lifecycle() {
        let mut s = State::default();
        assert_eq!(s.reserve(), Err(INVALID));
        let w = Window {
            base: ALIGN,
            size: ALIGN,
        };
        s.configure(w).unwrap();
        assert_eq!(s.reserve(), Ok(ALIGN));
        s.devices.insert(
            1,
            Device {
                handle: GraphicsHandle::from_u64(1),
                refs: 1,
                va: ALIGN,
            },
        );
        assert_eq!(s.reserve(), Err(OOM));
        assert_eq!(s.configure(w), Ok(()));
        assert_eq!(
            s.configure(Window {
                base: 2 * ALIGN,
                size: ALIGN
            }),
            Err(BUSY)
        );
        s.devices.clear();
        assert_eq!(s.reserve(), Ok(ALIGN));
    }
}

// Historical software-model regression evidence. Not a console ABI claim.
// No guest imports expose these helpers and they are absent from release builds.
#[cfg(test)]
mod wave111_historical_software_model {
    use super::*;
    use crate::memory::MemoryPermissions;

    fn configure(m: &mut GuestMemory, p: u64) -> Result<u64, ExitReason> {
        let Some(out) = p.checked_add(16) else {
            return Ok(INVALID);
        };
        if !readable(m, p, 32) || !writable(m, out, 16) {
            return Ok(INVALID);
        }
        let mut b = [0u8; 32];
        m.read_bytes(p, &mut b).map_err(fault)?;
        if word(&b, 0) != 0 || word(&b, 8) != 0 {
            return Ok(UNSUPPORTED);
        }
        let count = word(&b, 4);
        let (low, high) = match m.wave107_sparse_bounds_preflight(count) {
            Ok(bounds) => bounds,
            Err(hr) => return Ok(u64::from(hr)),
        };
        let mut bounds = [0u8; 16];
        bounds[..8].copy_from_slice(&low.to_le_bytes());
        bounds[8..].copy_from_slice(&high.to_le_bytes());
        m.write_bytes(out, &bounds).map_err(fault)?;
        Ok(match m.wave48_configure_gpu_va(count) {
            Ok(_) => 0,
            Err(hr) => u64::from(hr),
        })
    }

    // These modes describe the old software model, not native memory flags.
    #[derive(Clone, Copy)]
    enum Mode {
        Reserve,
        Commit,
    }
    fn allocate(m: &mut GuestMemory, mode: Mode, size: u64) -> u64 {
        match mode {
            Mode::Reserve => m.wave48_reserve_gpu_va(0, size).unwrap_or(0),
            Mode::Commit => m.wave49_commit_gpu_va(size).unwrap_or(0),
        }
    }

    const P: u64 = 0x10000;
    const SLOT: u64 = 65536;
    fn guest() -> GuestMemory {
        let mut m = GuestMemory::new();
        m.map_region(P, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        m
    }
    fn descriptor(m: &mut GuestMemory, count: u32) {
        let mut b = [0u8; 40];
        b[4..8].copy_from_slice(&count.to_le_bytes());
        b[16..].fill(0x5a);
        m.write_bytes(P, &b).unwrap();
    }

    #[test]
    fn wave111_old_descriptor_transaction() {
        let mut m = guest();
        descriptor(&mut m, 5);
        assert_eq!(configure(&mut m, P).unwrap(), UNSUPPORTED);
        assert_eq!(m.read_u64(P + 16).unwrap(), 0x5a5a5a5a5a5a5a5a);
        assert_eq!(allocate(&mut m, Mode::Reserve, SLOT), 0);
        assert_eq!(configure(&mut m, u64::MAX - 7).unwrap(), INVALID);
        descriptor(&mut m, 4);
        assert_eq!(configure(&mut m, P).unwrap(), 0);
        let low = m.read_u64(P + 16).unwrap();
        let high = m.read_u64(P + 24).unwrap();
        assert_eq!((low, high), (0x10_0000_0000, 0x20_0000_0000 - 1));
        assert_eq!(m.read_u64(P + 32).unwrap(), 0x5a5a5a5a5a5a5a5a);
        m.write_u32(P + 4, 3).unwrap();
        assert_eq!(configure(&mut m, P).unwrap(), BUSY);
        assert_eq!(m.read_u64(P + 16).unwrap(), low);
        assert_eq!(m.read_u64(P + 24).unwrap(), high);
    }

    #[test]
    fn wave111_old_reservation_and_commit_lifecycle() {
        let mut m = guest();
        assert_eq!(allocate(&mut m, Mode::Commit, SLOT), 0);
        descriptor(&mut m, 4);
        assert_eq!(configure(&mut m, P).unwrap(), 0);
        let a = allocate(&mut m, Mode::Reserve, SLOT);
        let b = allocate(&mut m, Mode::Reserve, SLOT);
        let c = allocate(&mut m, Mode::Commit, SLOT);
        let d = allocate(&mut m, Mode::Commit, SLOT);
        assert_ne!(a, 0);
        assert_ne!(b, 0);
        assert_ne!(c, 0);
        assert_ne!(d, 0);
        let mut unique = [a, b, c, d];
        unique.sort_unstable();
        assert!(unique.windows(2).all(|w| w[1] - w[0] >= SLOT));
        assert!(m.read_u8(a).is_err());
        assert!(m.read_u8(b).is_err());
        assert_eq!(m.read_u64(c).unwrap(), 0);
        m.write_u64(c + 4093, 0x123456789abcdef0).unwrap();
        assert_eq!(m.read_u64(c + 4093).unwrap(), 0x123456789abcdef0);
        assert_eq!(m.read_u64(d + 4093).unwrap(), 0);
        m.wave51_fill_bytes(c, SLOT, 0).unwrap();
        assert_eq!(m.read_u64(c + 4093).unwrap(), 0);
        assert!(!m.wave49_release_gpu_va(c + 1));
        assert!(m.wave49_release_gpu_va(c));
        assert!(m.read_u8(c).is_err());
        assert!(!m.wave49_release_gpu_va(c));
        assert!(m.wave49_release_gpu_va(d));
        assert!(m.wave48_release_gpu_va(a));
        assert!(m.wave48_release_gpu_va(b));
        assert_eq!(m.wave50_xmem_usage(), (0, 0));
    }
}
