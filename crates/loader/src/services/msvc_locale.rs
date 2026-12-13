// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded Microsoft x64 classic locale lifetime.
//!
//! The pinned public Microsoft STL sources at commit
//! `0cabaf3c7e0a73fe3040aabce40cd8833e80392b` define the contract. In
//! `stl/inc/xlocale` the `locale` wrapper is a single `_Locimp*`; its default
//! constructor, copy constructor, assignment and destructor are inline and
//! reach the runtime only through `locale::_Init(bool)` and the virtual
//! reference-count methods on the implementation object. `stl/src/locale0.cpp`
//! defines the exported entry points: `_Init` creates the process global
//! locale and the classic wrapper lazily under the locale lock, shares one
//! implementation between them with one retained reference each, and answers
//! the implementation pointer; `_Getgloballocale` and `_Setgloballocale` are
//! the raw global cell; `classic()` initializes lazily and answers the
//! wrapper. `_New_Locimp` constructs implementation objects whose reference
//! count starts at one with an empty facet vector, and `_Locimp_ctor` copies
//! the source vector retaining each facet. `_Locimp_dtor` releases the vector
//! facets; the object storage is the caller's.
//!
//! The Microsoft x64 object facts below come from the public headers and the
//! clang `x86_64-pc-windows-msvc` emission for original callers; they are not
//! measurements of Windows. `_Facet_base` declares the virtual destructor
//! first, then `_Incref` and `_Decref`, so virtual-table slot 0 is the scalar
//! deleting destructor, slot 1 `_Incref` and slot 2 `_Decref`. `_Locimp`
//! inherits the layout of `facet`: virtual-table pointer at 0, the 32-bit
//! reference count at 8, then `_Facetvec` at 16, `_Facetcount` at 24,
//! `_Catmask` at 32, `_Xparent` at 36 and the `_Yarn` name at 40. `category`'s
//! `all` is 63.
//!
//! Copying the classic implementation constructs the C-locale facets through
//! `_Makeloc` in the real runtime; facet construction is separate evidence, so
//! a copy of the classic implementation stops the guest explicitly. Named
//! locales, facet queries, transparent locales and C locale changes remain
//! unsupported. Guest-derived facet overrides of the reference-counting
//! virtuals are not reachable here because nothing yet adds facets to these
//! implementation objects.

use std::sync::{Arc, Mutex};

use super::msvc_ios_lifecycle::field;
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, MemoryError, PROCESS_HEAP};

const MODULE: &str = "msvcp140.dll";
/// Xenora-private module for the guest-callable virtual-table slots. The
/// deleting destructor is reached only through the virtual table, and the
/// reference-count slots dispatch the same accounting the direct exports of
/// `facet` perform.
const VTABLE_MODULE: &str = "xenora_msvcp140_vtables.dll";
const INIT: &str = "?_Init@locale@std@@SAPEAV_Locimp@12@_N@Z";
const GETGLOBAL: &str = "?_Getgloballocale@locale@std@@SAPEAV_Locimp@12@XZ";
const SETGLOBAL: &str = "?_Setgloballocale@locale@std@@CAXPEAX@Z";
const CLASSIC: &str = "?classic@locale@std@@SAAEBV12@XZ";
const NEW_TRANSPARENT: &str = "?_New_Locimp@_Locimp@locale@std@@SAPEAV123@_N@Z";
const NEW_COPY: &str = "?_New_Locimp@_Locimp@locale@std@@SAPEAV123@AEBV123@@Z";
const LOCIMP_CTOR: &str = "?_Locimp_ctor@_Locimp@locale@std@@SAXPEAV123@AEBV123@@Z";
const LOCIMP_DTOR: &str = "?_Locimp_dtor@_Locimp@locale@std@@SAXPEAV123@@Z";
const DELETING_DTOR: &str = "??_G_Locimp@locale@std@@UEAAPEAXI@Z";
const INCREF_SLOT: &str = "?_Incref@facet@locale@std@@UEAAXXZ";
const DECREF_SLOT: &str = "?_Decref@facet@locale@std@@UEAAPEAV_Facet_base@3@XZ";

/// `_Locimp` field offsets. The reference count is a 32-bit `unsigned long`
/// in the Microsoft ABI.
const REFS: u64 = 8;
const FACETVEC: u64 = 16;
const FACETCOUNT: u64 = 24;
const CATMASK: u64 = 32;
const XPARENT: u64 = 36;
const NAME: u64 = 40;
/// Allocation size: the documented span is 48 bytes and the `_Yarn` tail is
/// padding-only here, so 64 covers it with slack.
const LOCIMP_SIZE: u64 = 64;
/// `category::all`.
const CATEGORY_ALL: u32 = 63;
/// Deleting-destructor flag: release the storage after destruction.
const DELETE_STORAGE: u32 = 1;
const LIMIT: ExitReason = ExitReason::IllegalInstruction(0xFE);

/// Process-local classic locale state. One implementation object is shared
/// between the global cell and the classic wrapper exactly as the public
/// runtime shares it; both are created lazily on the first `_Init` or
/// `classic()` call and live for the rest of the process.
pub(crate) struct LocaleState {
    /// The raw global locale cell behind `_Getgloballocale`.
    global: u64,
    /// The classic wrapper object: one pointer-sized slot holding the shared
    /// implementation, answering `classic()`'s reference.
    classic_wrapper: u64,
    /// The shared implementation object the wrapper holds (`_Clocptr`).
    classic_locimp: u64,
    /// Synthesized virtual table shared by every implementation object:
    /// slot 0 deleting destructor, slot 1 `_Incref`, slot 2 `_Decref`, with a
    /// zero type-information word before slot 0.
    vftable: u64,
    /// Guest entry points for the three synthesized virtual-table slots.
    entries: [u64; 3],
    /// Guest memory for the literal names `"C"` and `"*"`.
    name_c: u64,
    name_star: u64,
    id_counter: u64,
}

impl LocaleState {
    const fn new() -> Self {
        LocaleState {
            global: 0,
            classic_wrapper: 0,
            classic_locimp: 0,
            vftable: 0,
            entries: [0; 3],
            name_c: 0,
            name_star: 0,
            id_counter: 0,
        }
    }
}

pub(crate) type Shared = Arc<Mutex<LocaleState>>;

/// Create the process-local state shared by the locale exports and the stream
/// lifecycles that allocate and release `std::locale` wrappers.
pub(super) fn shared_state() -> Shared {
    Arc::new(Mutex::new(LocaleState::new()))
}

/// Read or adjust the 32-bit reference count at offset 8, the uniform facet
/// accounting the base implementation performs.
fn addref(memory: &mut GuestMemory, object: u64, delta: i64) -> Result<u32, ExitReason> {
    let address = field(object, REFS)?;
    let previous = memory.read_u32(address).map_err(ExitReason::MemoryFault)?;
    let next = previous.wrapping_add(delta as u32);
    memory
        .write_u32(address, next)
        .map_err(ExitReason::MemoryFault)?;
    Ok(next)
}

/// Construct one implementation object with the reference count at one and
/// an empty facet vector, exactly as the `_Locimp(bool)` constructor does.
fn new_locimp(
    memory: &mut GuestMemory,
    state: &mut LocaleState,
    transparent: bool,
) -> Result<u64, ExitReason> {
    let object = memory
        .map_heap_allocation(PROCESS_HEAP, LOCIMP_SIZE as usize)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u64(object, state.vftable)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u32(field(object, REFS)?, 1)
        .map_err(ExitReason::MemoryFault)?;
    // The vector pointer and count and the category mask are zero in the
    // fresh object, as the constructor's initializer list leaves them.
    memory
        .write_u64(field(object, FACETVEC)?, 0)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u64(field(object, FACETCOUNT)?, 0)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u32(field(object, CATMASK)?, 0)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u8(field(object, XPARENT)?, u8::from(transparent))
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u64(field(object, NAME)?, state.name_star)
        .map_err(ExitReason::MemoryFault)?;
    Ok(object)
}

/// `_Locimp_dtor`: release every facet the vector retains, then the vector.
/// The object storage belongs to the caller. Nothing yet adds facets to these
/// objects, so the loop is structural: it performs the base reference
/// accounting directly because every facet in the bounded contract carries
/// the unoverridden base implementation.
fn locimp_release_facets(memory: &mut GuestMemory, object: u64) -> Result<(), ExitReason> {
    let vec = memory
        .read_u64(field(object, FACETVEC)?)
        .map_err(ExitReason::MemoryFault)?;
    let count = memory
        .read_u64(field(object, FACETCOUNT)?)
        .map_err(ExitReason::MemoryFault)?;
    if count != 0 {
        facet_vector_bytes(count)?;
    }
    for index in 0..count {
        let facet = memory
            .read_u64(field(vec, index * 8)?)
            .map_err(ExitReason::MemoryFault)?;
        if facet != 0 && addref(memory, facet, -1)? == 0 {
            // The retained reference was the last one; the deleting
            // destructor would run here in the full runtime. No such facet
            // exists in the bounded contract, so stop rather than guess.
            return Err(LIMIT);
        }
    }
    if vec != 0 && !memory.release_heap_allocation(PROCESS_HEAP, vec) {
        return Err(ExitReason::MemoryFault(MemoryError::UnmappedAddress(vec)));
    }
    Ok(())
}

/// `_Init` once-only construction: the shared implementation starts with the
/// global cell's own reference, takes the "C" mask and name, then retains one
/// more reference for the classic wrapper.
fn initialize(
    memory: &mut GuestMemory,
    shared: &Shared,
    do_incref: bool,
) -> Result<u64, ExitReason> {
    let mut state = shared.lock().expect("Microsoft locale lock");
    if state.global == 0 {
        let object = new_locimp(memory, &mut state, false)?;
        memory
            .write_u32(field(object, CATMASK)?, CATEGORY_ALL)
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_u64(field(object, NAME)?, state.name_c)
            .map_err(ExitReason::MemoryFault)?;
        state.global = object;
        addref(memory, object, 1)?;
        let wrapper = memory
            .map_heap_allocation(PROCESS_HEAP, 8)
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_u64(wrapper, object)
            .map_err(ExitReason::MemoryFault)?;
        state.classic_wrapper = wrapper;
        state.classic_locimp = object;
    }
    if do_incref {
        addref(memory, state.global, 1)?;
    }
    Ok(state.global)
}

/// Allocate the public one-pointer `std::locale` object and default-construct
/// it. The constructor reaches `_Init(true)`, so the wrapper owns one
/// reference to the process-global implementation.
pub(super) fn new_default_locale(
    memory: &mut GuestMemory,
    shared: &Shared,
) -> Result<u64, ExitReason> {
    let wrapper = memory
        .map_heap_allocation(PROCESS_HEAP, 8)
        .map_err(ExitReason::MemoryFault)?;
    let implementation =
        match prepare(memory, shared).and_then(|()| initialize(memory, shared, true)) {
            Ok(implementation) => implementation,
            Err(error) => {
                memory.release_heap_allocation(PROCESS_HEAP, wrapper);
                return Err(error);
            }
        };
    memory
        .write_u64(wrapper, implementation)
        .map_err(ExitReason::MemoryFault)?;
    Ok(wrapper)
}

/// Release one reference counted by the base `_Decref` implementation. When
/// the count reaches zero, destroy and release the implementation exactly as
/// `delete _Ptr->_Decref()` does for the bounded non-overridden objects here.
fn release_locimp_reference(
    memory: &mut GuestMemory,
    implementation: u64,
) -> Result<(), ExitReason> {
    if addref(memory, implementation, -1)? == 0 {
        locimp_release_facets(memory, implementation)?;
        if !memory.release_heap_allocation(PROCESS_HEAP, implementation) {
            return Err(ExitReason::MemoryFault(MemoryError::UnmappedAddress(
                implementation,
            )));
        }
    }
    Ok(())
}

/// Destroy and delete the one-pointer `std::locale` object owned by an
/// `ios_base`. The implementation reference is released before the wrapper
/// storage, matching the inline destructor followed by CRT deallocation.
pub(super) fn delete_locale(memory: &mut GuestMemory, wrapper: u64) -> Result<(), ExitReason> {
    let implementation = memory.read_u64(wrapper).map_err(ExitReason::MemoryFault)?;
    if implementation != 0 {
        release_locimp_reference(memory, implementation)?;
    }
    if !memory.release_heap_allocation(PROCESS_HEAP, wrapper) {
        return Err(ExitReason::MemoryFault(MemoryError::UnmappedAddress(
            wrapper,
        )));
    }
    Ok(())
}

/// Materialize the shared virtual table and the two literal names once per
/// registry, before any service answers an object.
fn prepare(memory: &mut GuestMemory, shared: &Shared) -> Result<(), ExitReason> {
    let mut state = shared.lock().expect("Microsoft locale lock");
    if state.vftable != 0 {
        return Ok(());
    }
    let block = memory
        .map_heap_allocation(PROCESS_HEAP, 48)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u64(block, 0)
        .map_err(ExitReason::MemoryFault)?;
    for (index, entry) in state.entries.into_iter().enumerate() {
        memory
            .write_u64(block + 8 * (index as u64 + 1), entry)
            .map_err(ExitReason::MemoryFault)?;
    }
    let names = memory
        .map_heap_allocation(PROCESS_HEAP, 4)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_bytes(names, b"C\0*\0")
        .map_err(ExitReason::MemoryFault)?;
    state.vftable = block + 8;
    state.name_c = names;
    state.name_star = names + 2;
    Ok(())
}

pub(super) fn register(registry: &mut ImportRegistry, shared: Shared) {
    registry.register_runtime_data(
        "msvcp_win.dll",
        "?id@?$collate@D@std@@2V0locale@2@A",
        ServiceStatus::Partial,
        |memory| memory.phoenix_locale_id_cell(0),
    );
    registry.register_runtime_data(
        "msvcp_win.dll",
        "?id@?$ctype@D@std@@2V0locale@2@A",
        ServiceStatus::Partial,
        |memory| memory.phoenix_locale_id_cell(1),
    );
    registry.register_with_status(
        "msvcp_win.dll",
        "?_Getcat@?$ctype@D@std@@SA_KPEAPEBVfacet@locale@2@PEBV42@@Z",
        ServiceStatus::Partial,
        |a, _, m| {
            // LC_CTYPE category query and already-constructed facet only.
            // Do not manufacture a ctype object when construction is requested.
            if a.rcx != 0 && m.read_u64(a.rcx).map_err(ExitReason::MemoryFault)? == 0 {
                return Err(LIMIT);
            }
            Ok(2)
        },
    );

    const PHX_FACET: &str = "xenora_phoenix_facet.dll";
    registry.register_with_status(PHX_FACET, "Delete", ServiceStatus::Partial, |a, _, m| {
        let flags = a.rdx as u32;
        if flags & !1 != 0 {
            return Err(LIMIT);
        }
        m.validate_access(a.rcx, 16, "read")
            .map_err(ExitReason::MemoryFault)?;
        if flags & 1 != 0 && !m.release_heap_allocation(PROCESS_HEAP, a.rcx) {
            return Err(LIMIT);
        }
        Ok(a.rcx)
    });
    registry.register_with_status(PHX_FACET, "Incref", ServiceStatus::Partial, |a, _, m| {
        addref(m, a.rcx, 1).map(|_| 0)
    });
    registry.register_with_status(PHX_FACET, "Decref", ServiceStatus::Partial, |a, _, m| {
        let n = m
            .read_u32(field(a.rcx, REFS)?)
            .map_err(ExitReason::MemoryFault)?;
        if n == 0 {
            return Err(LIMIT);
        }
        Ok(if addref(m, a.rcx, -1)? == 0 { a.rcx } else { 0 })
    });
    let entries = ["Delete", "Incref", "Decref"].map(|sym| {
        let i = registry
            .service_index(PHX_FACET, sym)
            .expect("base facet slot");
        registry.dynamic_trampolines().expose(i)
    });
    let base_table = Arc::new(Mutex::new(0u64));
    let ctor_table = Arc::clone(&base_table);
    registry.register_with_status(
        "msvcp_win.dll",
        "??0facet@locale@std@@IEAA@_K@Z",
        ServiceStatus::Partial,
        move |a, _, m| {
            m.validate_access(a.rcx, 16, "write")
                .map_err(ExitReason::MemoryFault)?;
            let mut table = ctor_table.lock().expect("base facet vtable");
            if *table == 0 {
                let p = m
                    .map_heap_allocation(PROCESS_HEAP, 32)
                    .map_err(ExitReason::MemoryFault)?;
                for (i, v) in entries.into_iter().enumerate() {
                    m.write_u64(p + 8 + 8 * i as u64, v)
                        .map_err(ExitReason::MemoryFault)?;
                }
                *table = p + 8;
            }
            m.write_u64(a.rcx, *table)
                .map_err(ExitReason::MemoryFault)?;
            m.write_u32(field(a.rcx, REFS)?, a.rdx as u32)
                .map_err(ExitReason::MemoryFault)?;
            Ok(a.rcx)
        },
    );
    registry.register_with_status(
        "msvcp_win.dll",
        "??1facet@locale@std@@MEAA@XZ",
        ServiceStatus::Partial,
        move |a, _, m| {
            // Base destructor owns no dynamic members; restore the base vptr.
            let mut table = base_table.lock().expect("base facet vtable");
            m.validate_access(a.rcx, 16, "write")
                .map_err(ExitReason::MemoryFault)?;
            if *table == 0 {
                let p = m
                    .map_heap_allocation(PROCESS_HEAP, 32)
                    .map_err(ExitReason::MemoryFault)?;
                for (i, v) in entries.into_iter().enumerate() {
                    m.write_u64(p + 8 + 8 * i as u64, v)
                        .map_err(ExitReason::MemoryFault)?;
                }
                *table = p + 8;
            }
            m.write_u64(a.rcx, *table)
                .map_err(ExitReason::MemoryFault)?;
            Ok(a.rcx)
        },
    );
    let counter_state = Arc::clone(&shared);
    registry.register_data(
        MODULE,
        "?_Id_cnt@id@locale@std@@0HA",
        ServiceStatus::Partial,
        move |memory| {
            let mut state = counter_state.lock().expect("Microsoft locale lock");
            if state.id_counter == 0 {
                let address = memory.map_heap_allocation(PROCESS_HEAP, 4)?;
                memory.write_u32(address, 0)?;
                state.id_counter = address;
            }
            Ok(state.id_counter)
        },
    );
    // _Makeloc category::none: no facet construction is requested. The
    // existing _Locinfo constructor represents its supported C locale by an
    // all-zero 64-byte object. Refuse foreign layouts and nonempty vectors.
    let wave24_locale = Arc::clone(&shared);
    registry.register_with_status(
        MODULE,
        "?_Makeloc@_Locimp@locale@std@@CAPEAV123@AEBV_Locinfo@3@HPEAV123@PEBV23@@Z",
        ServiceStatus::Partial,
        move |args, _, memory| {
            if args.rcx == 0 || args.r8 == 0 || args.rdx as u32 != 0 || args.r9 != 0 {
                return Err(LIMIT);
            }
            let mut locinfo = [0u8; 64];
            memory
                .read_bytes(args.rcx, &mut locinfo)
                .map_err(ExitReason::MemoryFault)?;
            if locinfo.iter().any(|&b| b != 0) {
                return Err(LIMIT);
            }
            prepare(memory, &wave24_locale)?;
            let state = wave24_locale.lock().expect("Microsoft locale lock");
            let p = args.r8;
            if p == state.classic_locimp
                || p == state.global
                || state.vftable == 0
                || memory.read_u64(p).map_err(ExitReason::MemoryFault)? != state.vftable
                || memory
                    .read_u32(field(p, REFS)?)
                    .map_err(ExitReason::MemoryFault)?
                    == 0
                || memory
                    .read_u64(field(p, FACETVEC)?)
                    .map_err(ExitReason::MemoryFault)?
                    != 0
                || memory
                    .read_u64(field(p, FACETCOUNT)?)
                    .map_err(ExitReason::MemoryFault)?
                    != 0
                || memory
                    .read_u32(field(p, CATMASK)?)
                    .map_err(ExitReason::MemoryFault)?
                    != 0
                || memory
                    .read_u8(field(p, XPARENT)?)
                    .map_err(ExitReason::MemoryFault)?
                    != 0
            {
                return Err(LIMIT);
            }
            memory
                .write_u64(field(p, NAME)?, state.name_c)
                .map_err(ExitReason::MemoryFault)?;
            Ok(p)
        },
    );

    // Bounded basic_ios::imbue: no streambuf or registered event callbacks.
    // The old wrapper's reference transfers to the returned locale; the
    // installed locale gains a reference. Other paths require pubimbue and
    // event dispatch and deliberately remain unsupported.
    let imbue_state = Arc::clone(&shared);
    registry.register_with_status(
        MODULE,
        "?imbue@?$basic_ios@DU?$char_traits@D@std@@@std@@QEAA?AVlocale@2@AEBV32@@Z",
        ServiceStatus::Partial,
        move |args, _, memory| {
            let (ios, result, incoming) = (args.rcx, args.rdx, args.r8);
            if ios == 0 || result == 0 || incoming == 0 {
                return Err(LIMIT);
            }
            memory
                .validate_access(ios, 96, "read")
                .map_err(ExitReason::MemoryFault)?;
            if memory
                .read_u64(field(ios, 56)?)
                .map_err(ExitReason::MemoryFault)?
                != 0
                || memory
                    .read_u64(field(ios, 72)?)
                    .map_err(ExitReason::MemoryFault)?
                    != 0
            {
                return Err(LIMIT);
            }
            let wrapper = memory
                .read_u64(field(ios, 64)?)
                .map_err(ExitReason::MemoryFault)?;
            if wrapper == 0 {
                return Err(LIMIT);
            }
            let old = memory.read_u64(wrapper).map_err(ExitReason::MemoryFault)?;
            let new = memory.read_u64(incoming).map_err(ExitReason::MemoryFault)?;
            if old == 0 || new == 0 {
                return Err(LIMIT);
            }
            let guard = imbue_state.lock().expect("locale imbue lock");
            if guard.vftable == 0 {
                return Err(LIMIT);
            }
            for object in [old, new] {
                if memory.read_u64(object).map_err(ExitReason::MemoryFault)? != guard.vftable
                    || memory
                        .read_u32(field(object, REFS)?)
                        .map_err(ExitReason::MemoryFault)?
                        == 0
                {
                    return Err(LIMIT);
                }
            }
            let result_end = field(result, 8)?;
            let wrapper_end = field(wrapper, 8)?;
            for (base, size) in [
                (ios, 96),
                (wrapper, 8),
                (incoming, 8),
                (old, LOCIMP_SIZE),
                (new, LOCIMP_SIZE),
            ] {
                if result < field(base, size)? && result_end > base {
                    return Err(LIMIT);
                }
            }
            // Reject corrupted wrapper pointers overlapping the object or implementations.
            for (base, size) in [(ios, 96), (old, LOCIMP_SIZE), (new, LOCIMP_SIZE)] {
                if wrapper < field(base, size)? && wrapper_end > base {
                    return Err(LIMIT);
                }
            }
            memory
                .validate_access(result, 8, "write")
                .map_err(ExitReason::MemoryFault)?;
            memory
                .validate_access(wrapper, 8, "write")
                .map_err(ExitReason::MemoryFault)?;
            let refs = memory
                .read_u32(field(new, REFS)?)
                .map_err(ExitReason::MemoryFault)?;
            if refs == u32::MAX {
                return Err(LIMIT);
            }
            addref(memory, new, 1)?;
            memory
                .write_u64(result, old)
                .map_err(ExitReason::MemoryFault)?;
            memory
                .write_u64(wrapper, new)
                .map_err(ExitReason::MemoryFault)?;
            Ok(result)
        },
    );

    let cii_codecvt = register_cii_codecvt(registry, Arc::clone(&shared), entries);
    register_xcvii_wide_ctype(registry, Arc::clone(&shared), entries, cii_codecvt);

    // A member returning a nontrivial locale by value receives its result
    // storage in RDX, following the Microsoft x64 member-call convention.
    let getloc_state = Arc::clone(&shared);
    let expanded_getloc = std::env::var_os("XENORA_MSVC_GETLOC_LAYOUT").as_deref()
        == Some(std::ffi::OsStr::new("ptr8"));
    registry.register_with_status(
        MODULE,
        "?getloc@ios_base@std@@QEBA?AVlocale@2@XZ",
        ServiceStatus::Partial,
        move |args, _, memory| {
            let wrapper = memory
                .read_u64(field(args.rcx, 64)?)
                .map_err(ExitReason::MemoryFault)?;
            if wrapper == 0 || args.rdx == 0 || args.rdx == wrapper {
                return Err(LIMIT);
            }
            let implementation = memory.read_u64(wrapper).map_err(ExitReason::MemoryFault)?;
            if implementation == 0 {
                return Err(LIMIT);
            }
            let state = getloc_state.lock().expect("locale copy lock");
            let vtable = memory
                .read_u64(implementation)
                .map_err(ExitReason::MemoryFault)?;
            // Only synthesized locale implementations are supported.
            if state.vftable == 0 || vtable != state.vftable {
                return Err(LIMIT);
            }
            let end = args
                .rdx
                .checked_add(if expanded_getloc { 16 } else { 8 })
                .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
            let imp_end = field(implementation, LOCIMP_SIZE)?;
            let ios_end = field(args.rcx, 72)?;
            let wrapper_end = field(wrapper, 8)?;
            if (args.rdx < imp_end && end > implementation)
                || (args.rdx < ios_end && end > args.rcx)
                || (args.rdx < wrapper_end && end > wrapper)
            {
                return Err(LIMIT);
            }
            let returned = finish_getloc_copy(memory, args.rdx, implementation, expanded_getloc)?;
            if expanded_getloc && std::env::var_os("XENORA_FAULT_TRACE").is_some() {
                eprintln!(
                    "[xcvi-getloc] result={returned:#x} implementation={implementation:#x} slot=+8"
                );
            }
            Ok(returned)
        },
    );

    let id_state = Arc::clone(&shared);
    registry.register_with_status(
        MODULE,
        "??Bid@locale@std@@QEAA_KXZ",
        ServiceStatus::Implemented,
        move |args, _, memory| {
            let mut state = id_state.lock().expect("Microsoft locale lock");
            let id = memory.read_u64(args.rcx).map_err(ExitReason::MemoryFault)?;
            if id != 0 {
                return Ok(id);
            }
            memory
                .validate_access(args.rcx, 8, "write")
                .map_err(ExitReason::MemoryFault)?;
            if state.id_counter == 0 {
                state.id_counter = memory
                    .map_heap_allocation(PROCESS_HEAP, 4)
                    .map_err(ExitReason::MemoryFault)?;
                memory
                    .write_u32(state.id_counter, 0)
                    .map_err(ExitReason::MemoryFault)?;
            }
            let counter = memory
                .read_u32(state.id_counter)
                .map_err(ExitReason::MemoryFault)?;
            let allocated = counter
                .checked_add(1)
                .filter(|n| *n <= i32::MAX as u32)
                .ok_or(LIMIT)?;
            memory
                .write_u32(state.id_counter, allocated)
                .map_err(ExitReason::MemoryFault)?;
            memory
                .write_u64(args.rcx, u64::from(allocated))
                .map_err(ExitReason::MemoryFault)?;
            Ok(u64::from(allocated))
        },
    );
    registry.register_with_status(
        VTABLE_MODULE,
        DELETING_DTOR,
        ServiceStatus::Partial,
        move |args, _, memory| {
            let flags = args.rdx as u32;
            if flags & !DELETE_STORAGE != 0 {
                return Err(LIMIT);
            }
            locimp_release_facets(memory, args.rcx)?;
            if flags & DELETE_STORAGE != 0
                && !memory.release_heap_allocation(PROCESS_HEAP, args.rcx)
            {
                return Err(ExitReason::MemoryFault(MemoryError::UnmappedAddress(
                    args.rcx,
                )));
            }
            Ok(args.rcx)
        },
    );
    // The reference-count slots dispatch the same accounting the direct
    // `facet` exports perform: increment in place, decrement answering the
    // object when the count reaches zero.
    registry.register_with_status(
        VTABLE_MODULE,
        INCREF_SLOT,
        ServiceStatus::Partial,
        move |args, _, memory| addref(memory, args.rcx, 1).map(|_| 0),
    );
    registry.register_with_status(
        VTABLE_MODULE,
        DECREF_SLOT,
        ServiceStatus::Partial,
        move |args, _, memory| {
            let next = addref(memory, args.rcx, -1)?;
            Ok(if next == 0 { args.rcx } else { 0 })
        },
    );
    let entries = [
        registry
            .service_index(VTABLE_MODULE, DELETING_DTOR)
            .expect("the _Locimp deleting destructor"),
        registry
            .service_index(VTABLE_MODULE, INCREF_SLOT)
            .expect("the facet increment slot"),
        registry
            .service_index(VTABLE_MODULE, DECREF_SLOT)
            .expect("the facet decrement slot"),
    ]
    .map(|index| registry.dynamic_trampolines().expose(index));
    shared.lock().expect("Microsoft locale lock").entries = entries;

    let state = Arc::clone(&shared);
    registry.register_with_status(
        MODULE,
        INIT,
        ServiceStatus::Partial,
        move |args, _, memory| {
            prepare(memory, &state)?;
            initialize(memory, &state, args.rcx as u8 != 0)
        },
    );
    let state = Arc::clone(&shared);
    registry.register_with_status(
        MODULE,
        "?_Init@locale@std@@CAPEAV_Locimp@12@_N@Z",
        ServiceStatus::Partial,
        move |args, _, memory| {
            prepare(memory, &state)?;
            initialize(memory, &state, args.rcx as u8 != 0)
        },
    );
    let state = Arc::clone(&shared);
    registry.register_with_status(
        MODULE,
        GETGLOBAL,
        ServiceStatus::Partial,
        move |_, _, memory| {
            prepare(memory, &state)?;
            Ok(state.lock().expect("Microsoft locale lock").global)
        },
    );
    let state = Arc::clone(&shared);
    registry.register_with_status(
        MODULE,
        "?_Getgloballocale@locale@std@@CAPEAV_Locimp@12@XZ",
        ServiceStatus::Partial,
        move |_, _, memory| {
            prepare(memory, &state)?;
            Ok(state.lock().expect("Microsoft locale lock").global)
        },
    );
    let state = Arc::clone(&shared);
    registry.register_with_status(
        MODULE,
        SETGLOBAL,
        ServiceStatus::Partial,
        move |args, _, memory| {
            prepare(memory, &state)?;
            state.lock().expect("Microsoft locale lock").global = args.rcx;
            Ok(0)
        },
    );
    let state = Arc::clone(&shared);
    registry.register_with_status(
        MODULE,
        CLASSIC,
        ServiceStatus::Partial,
        move |_, _, memory| {
            prepare(memory, &state)?;
            initialize(memory, &state, false)?;
            Ok(state.lock().expect("Microsoft locale lock").classic_wrapper)
        },
    );
    let state = Arc::clone(&shared);
    registry.register_with_status(
        MODULE,
        NEW_TRANSPARENT,
        ServiceStatus::Partial,
        move |args, _, memory| {
            prepare(memory, &state)?;
            let mut guard = state.lock().expect("Microsoft locale lock");
            new_locimp(memory, &mut guard, args.rcx as u8 != 0)
        },
    );
    let state = Arc::clone(&shared);
    registry.register_with_status(
        MODULE,
        "?_New_Locimp@_Locimp@locale@std@@CAPEAV123@_N@Z",
        ServiceStatus::Partial,
        move |args, _, memory| {
            prepare(memory, &state)?;
            let mut guard = state.lock().expect("Microsoft locale lock");
            new_locimp(memory, &mut guard, args.rcx as u8 != 0)
        },
    );
    let state = Arc::clone(&shared);
    registry.register_with_status(
        MODULE,
        NEW_COPY,
        ServiceStatus::Partial,
        move |args, _, memory| {
            prepare(memory, &state)?;
            let (classic, xparent, catmask, count, name) = {
                let guard = state.lock().expect("Microsoft locale lock");
                let classic = guard.classic_locimp;
                drop(guard);
                let count = memory
                    .read_u64(field(args.rcx, FACETCOUNT)?)
                    .map_err(ExitReason::MemoryFault)?;
                let catmask = memory
                    .read_u32(field(args.rcx, CATMASK)?)
                    .map_err(ExitReason::MemoryFault)?;
                let xparent = memory
                    .read_u8(field(args.rcx, XPARENT)?)
                    .map_err(ExitReason::MemoryFault)?;
                let name = memory
                    .read_u64(field(args.rcx, NAME)?)
                    .map_err(ExitReason::MemoryFault)?;
                (classic, xparent, catmask, count, name)
            };
            // Copying the classic implementation builds the C-locale facets in
            // the real runtime; facet construction is separate evidence.
            if args.rcx == classic && classic != 0 {
                return Err(LIMIT);
            }
            let mut guard = state.lock().expect("Microsoft locale lock");
            let object = new_locimp(memory, &mut guard, xparent != 0)?;
            memory
                .write_u32(field(object, CATMASK)?, catmask)
                .map_err(ExitReason::MemoryFault)?;
            memory
                .write_u64(field(object, FACETCOUNT)?, count)
                .map_err(ExitReason::MemoryFault)?;
            // The bounded names are immutable literals in synthesized storage,
            // so sharing the pointer copies the string exactly.
            memory
                .write_u64(field(object, NAME)?, name)
                .map_err(ExitReason::MemoryFault)?;
            locimp_copy_facets(memory, object, args.rcx)?;
            Ok(object)
        },
    );
    registry.register_with_status(
        MODULE,
        LOCIMP_CTOR,
        ServiceStatus::Partial,
        move |args, _, memory| locimp_copy_facets(memory, args.rcx, args.rdx).map(|_| 0),
    );
    registry.register_with_status(
        MODULE,
        LOCIMP_DTOR,
        ServiceStatus::Partial,
        move |args, _, memory| locimp_release_facets(memory, args.rcx).map(|_| 0),
    );
}

/// `_Locimp_ctor` without the classic special case: copy the source vector
/// retaining each facet through the base accounting. The caller has already
/// placed the count on the destination; the vector is allocated here exactly
/// The byte length of a facet vector holding `count` pointers, or a guest
/// memory fault when the guest-controlled count cannot be represented. The
/// multiplication is checked once here so the per-index arithmetic below and
/// the allocation stay inside the representable span.
fn facet_vector_bytes(count: u64) -> Result<usize, ExitReason> {
    count
        .checked_mul(8)
        .and_then(|bytes| usize::try_from(bytes).ok())
        .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))
}

/// as the public runtime allocates it.
fn locimp_copy_facets(memory: &mut GuestMemory, this: u64, source: u64) -> Result<(), ExitReason> {
    let count = memory
        .read_u64(field(this, FACETCOUNT)?)
        .map_err(ExitReason::MemoryFault)?;
    if count == 0 {
        return Ok(());
    }
    let vec = memory
        .map_heap_allocation(PROCESS_HEAP, facet_vector_bytes(count)?)
        .map_err(ExitReason::MemoryFault)?;
    let source_vec = memory
        .read_u64(field(source, FACETVEC)?)
        .map_err(ExitReason::MemoryFault)?;
    for index in 0..count {
        let facet = memory
            .read_u64(field(source_vec, index * 8)?)
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_u64(field(vec, index * 8)?, facet)
            .map_err(ExitReason::MemoryFault)?;
        if facet != 0 {
            addref(memory, facet, 1)?;
        }
    }
    memory
        .write_u64(field(this, FACETVEC)?, vec)
        .map_err(ExitReason::MemoryFault)?;
    Ok(())
}

// PHOENIX XCVI: opt-in getloc result layout.
// Internal locale wrappers remain one pointer. Only an explicitly selected
// caller-return layout places the retained pointer in the second word.
fn getloc_result_slot(result: u64, expanded: bool) -> Result<u64, ExitReason> {
    field(result, if expanded { 8 } else { 0 })
}

fn finish_getloc_copy(
    memory: &mut GuestMemory,
    result: u64,
    implementation: u64,
    expanded: bool,
) -> Result<u64, ExitReason> {
    let slot = getloc_result_slot(result, expanded)?;
    memory
        .validate_access(slot, 8, "write")
        .map_err(ExitReason::MemoryFault)?;
    let refs = memory
        .read_u32(field(implementation, REFS)?)
        .map_err(ExitReason::MemoryFault)?;
    if refs == 0 || refs == u32::MAX {
        return Err(LIMIT);
    }
    addref(memory, implementation, 1)?;
    memory
        .write_u64(slot, implementation)
        .map_err(ExitReason::MemoryFault)?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phoenix_xcvi_getloc_retains_once_and_preserves_adjacent_words() {
        for expanded in [false, true] {
            let mut memory = GuestMemory::new();
            let implementation = memory.map_heap_allocation(PROCESS_HEAP, 64).unwrap();
            let result = memory.map_heap_allocation(PROCESS_HEAP, 24).unwrap();
            memory.write_u32(implementation + REFS, 2).unwrap();
            for offset in [0, 8, 16] {
                memory
                    .write_u64(result + offset, 0xA5A5_0000_0000_0000 | offset)
                    .unwrap();
            }
            assert_eq!(
                finish_getloc_copy(&mut memory, result, implementation, expanded),
                Ok(result)
            );
            let slot = if expanded { 8 } else { 0 };
            for offset in [0, 8, 16] {
                assert_eq!(
                    memory.read_u64(result + offset).unwrap(),
                    if offset == slot {
                        implementation
                    } else {
                        0xA5A5_0000_0000_0000 | offset
                    }
                );
            }
            assert_eq!(memory.read_u32(implementation + REFS).unwrap(), 3);
            assert_eq!(addref(&mut memory, implementation, -1).unwrap(), 2);
        }
    }

    fn object_with_count(memory: &mut GuestMemory, count: u64) -> u64 {
        let object = memory.map_heap_allocation(PROCESS_HEAP, 32).unwrap();
        memory.write_u64(object + FACETCOUNT, count).unwrap();
        object
    }

    #[test]
    fn overflowing_facet_count_is_a_guest_fault_in_copy_and_release() {
        let mut memory = GuestMemory::new();
        let huge = u64::MAX / 4;
        let object = object_with_count(&mut memory, huge);
        assert_eq!(
            locimp_copy_facets(&mut memory, object, object),
            Err(ExitReason::MemoryFault(MemoryError::Overflow))
        );
        assert_eq!(
            locimp_release_facets(&mut memory, object),
            Err(ExitReason::MemoryFault(MemoryError::Overflow))
        );
    }

    #[test]
    fn empty_facet_vector_still_succeeds() {
        let mut memory = GuestMemory::new();
        let object = object_with_count(&mut memory, 0);
        assert_eq!(locimp_copy_facets(&mut memory, object, object), Ok(()));
        assert_eq!(locimp_release_facets(&mut memory, object), Ok(()));
    }
}

fn phoenix_range(m: &GuestMemory, start: u64, end: u64) -> Result<Vec<u8>, ExitReason> {
    let size = end
        .checked_sub(start)
        .filter(|n| *n <= 1_048_576)
        .ok_or(LIMIT)? as usize;
    let mut bytes = vec![0u8; size];
    if size != 0 {
        m.read_bytes(start, &mut bytes)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(bytes)
}
fn phoenix_collvec(m: &GuestMemory, p: u64) -> Result<(), ExitReason> {
    if p == 0 {
        return Ok(());
    }
    let name = m.read_u64(field(p, 8)?).map_err(ExitReason::MemoryFault)?;
    if name != 0 {
        return Err(LIMIT);
    }
    Ok(())
}
pub(super) fn register_phoenix_collation(registry: &mut ImportRegistry) {
    const DLL: &str = "msvcp_win.dll";
    registry.register_with_status(
        DLL,
        "?_Getcoll@_Locinfo@std@@QEBA?AU_Collvec@@XZ",
        ServiceStatus::Partial,
        |a, _, m| {
            // Member aggregate return: this in RCX, hidden result in RDX.
            let mut loc = [0u8; 64];
            m.read_bytes(a.rcx, &mut loc)
                .map_err(ExitReason::MemoryFault)?;
            if loc.iter().any(|v| *v != 0) || a.rdx == 0 {
                return Err(LIMIT);
            }
            m.write_bytes(a.rdx, &[0; 16])
                .map_err(ExitReason::MemoryFault)?;
            Ok(a.rdx)
        },
    );
    registry.register_with_status(DLL, "_Strcoll", ServiceStatus::Partial, |a, _, m| {
        let vec = a.get(4, m).map_err(ExitReason::MemoryFault)?;
        phoenix_collvec(m, vec)?;
        let lhs = phoenix_range(m, a.rcx, a.rdx)?;
        let rhs = phoenix_range(m, a.r8, a.r9)?;
        Ok(match lhs.cmp(&rhs) {
            std::cmp::Ordering::Less => u32::MAX as u64,
            std::cmp::Ordering::Equal => 0,
            std::cmp::Ordering::Greater => 1,
        })
    });
    registry.register_with_status(DLL, "_Strxfrm", ServiceStatus::Partial, |a, _, m| {
        let vec = a.get(4, m).map_err(ExitReason::MemoryFault)?;
        phoenix_collvec(m, vec)?;
        let bytes = phoenix_range(m, a.r8, a.r9)?;
        let cap = a.rdx.checked_sub(a.rcx).ok_or(LIMIT)?;
        // C-locale transformation preserves the byte range, no terminator.
        if cap >= bytes.len() as u64 && !bytes.is_empty() {
            m.write_bytes(a.rcx, &bytes)
                .map_err(ExitReason::MemoryFault)?;
        }
        Ok(bytes.len() as u64)
    });
}

// PHOENIX XCVII: bounded classic wide ctype facet.
// Microsoft x64 slot ordering independently checked with an authored clang
// vtable witness: overloaded virtuals are emitted in reverse declaration order.
// This is a synthetic C-locale facet, not the complete MSVC object layout.
const XCVII_WIDE_MODULE: &str = "xenora_phoenix_wide_ctype.dll";
const XCVII_WIDE_SLOTS: [&str; 12] = [
    "IsRange",
    "IsScalar",
    "ScanIs",
    "ScanNot",
    "LowerRange",
    "LowerScalar",
    "UpperRange",
    "UpperScalar",
    "WidenRange",
    "WidenScalar",
    "NarrowRange",
    "NarrowScalar",
];

fn xcvii_widen(byte: u8) -> Result<u16, ExitReason> {
    if byte.is_ascii() {
        Ok(u16::from(byte))
    } else {
        Err(LIMIT)
    }
}

fn xcvii_narrow(word: u16, fallback: u8) -> u8 {
    if word <= 0x7f { word as u8 } else { fallback }
}

fn xcvii_case(word: u16, upper: bool) -> Result<u16, ExitReason> {
    let byte = u8::try_from(word)
        .ok()
        .filter(|v| v.is_ascii())
        .ok_or(LIMIT)?;
    Ok(u16::from(if upper {
        byte.to_ascii_uppercase()
    } else {
        byte.to_ascii_lowercase()
    }))
}

fn xcvii_make_facet(memory: &mut GuestMemory, vtable: u64) -> Result<u64, ExitReason> {
    let object = memory
        .map_heap_allocation(PROCESS_HEAP, 16)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u64(object, vtable)
        .map_err(ExitReason::MemoryFault)?;
    // _Getcat creates a facet with zero references; the caller retains it.
    memory
        .write_u64(field(object, REFS)?, 0)
        .map_err(ExitReason::MemoryFault)?;
    Ok(object)
}

fn register_xcvii_wide_ctype(
    registry: &mut ImportRegistry,
    shared: Shared,
    base: [u64; 3],
    codecvt: Arc<Mutex<u64>>,
) {
    let table = Arc::new(Mutex::new(0u64));
    for (index, symbol) in XCVII_WIDE_SLOTS.into_iter().enumerate() {
        let owner = Arc::clone(&table);
        registry.register_with_status(
            XCVII_WIDE_MODULE,
            symbol,
            ServiceStatus::Partial,
            move |a, _, m| {
                let expected = *owner.lock().expect("wide ctype table");
                if expected == 0 || m.read_u64(a.rcx).map_err(ExitReason::MemoryFault)? != expected
                {
                    return Err(LIMIT);
                }
                let result = xcviii_ctype_method(index, a, m);
                if std::env::var_os("XENORA_FAULT_TRACE").is_some() {
                    eprintln!("[xcvii-ctype] method={symbol} result={result:?}");
                }
                result
            },
        );
    }
    let methods = XCVII_WIDE_SLOTS.map(|symbol| {
        let index = registry
            .service_index(XCVII_WIDE_MODULE, symbol)
            .expect("wide ctype slot");
        registry.dynamic_trampolines().expose(index)
    });
    let enabled = std::env::var_os("XENORA_MSVC_GETLOC_LAYOUT").as_deref()
        == Some(std::ffi::OsStr::new("ptr8"));
    if enabled {
        register_xcviii_lazy_facet(registry, Arc::clone(&table), codecvt);
    }
    registry.register_with_status(
        MODULE,
        "?_Getcat@?$ctype@_W@std@@SA_KPEAPEBVfacet@locale@2@PEBV42@@Z",
        ServiceStatus::Partial,
        move |a, _, m| {
            if a.rcx == 0 {
                return Ok(2);
            }
            if m.read_u64(a.rcx).map_err(ExitReason::MemoryFault)? != 0 {
                return Ok(2);
            }
            if !enabled || a.rdx == 0 {
                return Err(LIMIT);
            }
            let implementation = m
                .read_u64(field(a.rdx, 8)?)
                .map_err(ExitReason::MemoryFault)?;
            let state = shared.lock().expect("Microsoft locale lock");
            // Only the known classic implementation is supported; named and
            // foreign locales must not acquire a synthetic C facet.
            if implementation == 0 || implementation != state.classic_locimp {
                return Err(LIMIT);
            }
            drop(state);
            m.validate_access(a.rcx, 8, "write")
                .map_err(ExitReason::MemoryFault)?;
            let mut vtable = table.lock().expect("wide ctype table");
            if *vtable == 0 {
                let allocation = m
                    .map_heap_allocation(PROCESS_HEAP, 16 * 8)
                    .map_err(ExitReason::MemoryFault)?;
                m.write_u64(allocation, 0)
                    .map_err(ExitReason::MemoryFault)?;
                let address = field(allocation, 8)?;
                for (i, entry) in base.into_iter().chain(methods).enumerate() {
                    m.write_u64(field(address, i as u64 * 8)?, entry)
                        .map_err(ExitReason::MemoryFault)?;
                }
                *vtable = address;
            }
            let facet = xcvii_make_facet(m, *vtable)?;
            m.write_u64(a.rcx, facet).map_err(ExitReason::MemoryFault)?;
            if std::env::var_os("XENORA_FAULT_TRACE").is_some() {
                eprintln!(
                    "[xcvii-ctype] Getcat classic facet={facet:#x} vtable={:#x}",
                    *vtable
                );
            }
            Ok(2)
        },
    );
}

#[cfg(test)]
mod phoenix_xcvii_tests {
    use super::*;
    #[test]
    fn bounded_ascii_and_slot_order() {
        assert_eq!(XCVII_WIDE_SLOTS[9], "WidenScalar");
        assert_eq!(XCVII_WIDE_SLOTS[8], "WidenRange");
        for byte in 0..=127u8 {
            assert_eq!(xcvii_widen(byte), Ok(u16::from(byte)));
        }
        assert_eq!(xcvii_widen(0x80), Err(LIMIT));
        assert_eq!(xcvii_case(b'A' as u16, false), Ok(b'a' as u16));
        assert_eq!(xcvii_case(b'z' as u16, true), Ok(b'Z' as u16));
        assert_eq!(xcvii_narrow(0x100, b'?'), b'?');
    }
    #[test]
    fn facet_initial_reference_is_zero() {
        let mut memory = GuestMemory::new();
        let table = memory.map_heap_allocation(PROCESS_HEAP, 128).unwrap();
        let object = xcvii_make_facet(&mut memory, table).unwrap();
        assert_eq!(memory.read_u64(object).unwrap(), table);
        assert_eq!(memory.read_u32(object + REFS).unwrap(), 0);
        assert_eq!(addref(&mut memory, object, 1).unwrap(), 1);
        assert_eq!(addref(&mut memory, object, -1).unwrap(), 0);
    }
}

// PHOENIX XCVIII: bounded classic-locale wide ctype range operations.
// Match the existing classic ASCII table in msvc_ctype.rs. Non-ASCII
// classification/case conversion is deliberately outside this facet model.
fn xcviii_mask(word: u16) -> Result<u16, ExitReason> {
    let c = u8::try_from(word)
        .ok()
        .filter(|v| v.is_ascii())
        .ok_or(LIMIT)?;
    Ok(match c {
        0..=8 | 14..=31 | 127 => 0x20,
        9..=13 => 0x20 | 0x08,
        b' ' => 0x08 | 0x40,
        b'0'..=b'9' => 0x04 | 0x80,
        b'A'..=b'F' => 0x01 | 0x80,
        b'G'..=b'Z' => 0x01,
        b'a'..=b'f' => 0x02 | 0x80,
        b'g'..=b'z' => 0x02,
        33..=47 | 58..=64 | 91..=96 | 123..=126 => 0x10,
        _ => 0,
    })
}

fn xcviii_wide_words(m: &GuestMemory, first: u64, last: u64) -> Result<Vec<u16>, ExitReason> {
    let bytes = last
        .checked_sub(first)
        .filter(|n| *n <= 131072 && *n % 2 == 0)
        .ok_or(LIMIT)? as usize;
    if bytes == 0 {
        return Ok(Vec::new());
    }
    let mut input = vec![0u8; bytes];
    m.read_bytes(first, &mut input)
        .map_err(ExitReason::MemoryFault)?;
    Ok(input
        .chunks_exact(2)
        .map(|v| u16::from_le_bytes([v[0], v[1]]))
        .collect())
}

fn xcviii_write_words(m: &mut GuestMemory, dest: u64, words: &[u16]) -> Result<(), ExitReason> {
    if words.is_empty() {
        return Ok(());
    }
    let mut bytes = Vec::with_capacity(words.len() * 2);
    for word in words {
        bytes.extend_from_slice(&word.to_le_bytes());
    }
    m.validate_access(dest, bytes.len(), "write")
        .map_err(ExitReason::MemoryFault)?;
    m.write_bytes(dest, &bytes).map_err(ExitReason::MemoryFault)
}

fn xcviii_ctype_method(
    index: usize,
    a: &crate::imports::Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    // Scalar-shaped calls landing on Range slots (wr18: guest
    // WidenScalar call reached WidenRange with rdx=ch, r8=0): the
    // guest facet vtable layout is one slot narrower than our base
    // table, so scalar calls shift onto the preceding Range slot.
    // A range call always carries a nonzero end pointer, so r8 == 0
    // is unambiguous: delegate to the Scalar logic.
    if a.r8 == 0 {
        match index {
            4 => return xcvii_case(a.rdx as u16, false).map(u64::from),
            6 => return xcvii_case(a.rdx as u16, true).map(u64::from),
            8 => return xcvii_widen(a.rdx as u8).map(u64::from),
            _ => {}
        }
    }
    match index {
        0 => {
            // is(first,last,mask_destination)
            let words = xcviii_wide_words(m, a.rdx, a.r8)?;
            let masks = words
                .into_iter()
                .map(xcviii_mask)
                .collect::<Result<Vec<_>, _>>()?;
            xcviii_write_words(m, a.r9, &masks)?;
            Ok(a.r8)
        }
        1 => Ok(u64::from(xcviii_mask(a.r8 as u16)? & a.rdx as u16 != 0)),
        2 | 3 => {
            // scan_is / scan_not(mask,first,last)
            let words = xcviii_wide_words(m, a.r8, a.r9)?;
            for (i, word) in words.into_iter().enumerate() {
                let matches = xcviii_mask(word)? & a.rdx as u16 != 0;
                if matches == (index == 2) {
                    return field(a.r8, (i as u64) * 2);
                }
            }
            Ok(a.r9)
        }
        4 | 6 => {
            // in-place case conversion
            let words = xcviii_wide_words(m, a.rdx, a.r8)?;
            let converted = words
                .into_iter()
                .map(|v| xcvii_case(v, index == 6))
                .collect::<Result<Vec<_>, _>>()?;
            xcviii_write_words(m, a.rdx, &converted)?;
            Ok(a.r8)
        }
        5 => xcvii_case(a.rdx as u16, false).map(u64::from),
        7 => xcvii_case(a.rdx as u16, true).map(u64::from),
        8 => {
            let count =
                a.r8.checked_sub(a.rdx)
                    .filter(|n| *n <= 65536)
                    .ok_or(LIMIT)? as usize;
            if count == 0 {
                return Ok(a.r8);
            }
            let mut input = vec![0u8; count];
            m.read_bytes(a.rdx, &mut input)
                .map_err(ExitReason::MemoryFault)?;
            let output = input
                .into_iter()
                .map(xcvii_widen)
                .collect::<Result<Vec<_>, _>>()?;
            xcviii_write_words(m, a.r9, &output)?;
            Ok(a.r8)
        }
        9 => xcvii_widen(a.rdx as u8).map(u64::from),
        10 => {
            // narrow(first,last,fallback,destination): fifth ABI arg on stack
            let words = xcviii_wide_words(m, a.rdx, a.r8)?;
            if words.is_empty() {
                return Ok(a.r8);
            }
            let dest = a.get(4, m).map_err(ExitReason::MemoryFault)?;
            let output = words
                .into_iter()
                .map(|v| xcvii_narrow(v, a.r9 as u8))
                .collect::<Vec<_>>();
            m.validate_access(dest, output.len(), "write")
                .map_err(ExitReason::MemoryFault)?;
            m.write_bytes(dest, &output)
                .map_err(ExitReason::MemoryFault)?;
            Ok(a.r8)
        }
        11 => Ok(u64::from(xcvii_narrow(a.rdx as u16, a.r8 as u8))),
        _ => Err(LIMIT),
    }
}

// The public MS STL lazy-facet register queues a facet, and the caller
// subsequently retains it. The synthetic facet has no external resources.
// The queue is process-local, discarded with guest memory; CRT detach-time
// destructor dispatch is not implemented by this bounded slice.
fn xcviii_queue_facet(
    m: &GuestMemory,
    table: u64,
    object: u64,
    pending: &mut Vec<u64>,
) -> Result<u64, ExitReason> {
    if table == 0 || object == 0 || pending.contains(&object) || pending.len() >= 4096 {
        return Err(LIMIT);
    }
    if m.read_u64(object).map_err(ExitReason::MemoryFault)? != table
        || m.read_u32(field(object, REFS)?)
            .map_err(ExitReason::MemoryFault)?
            != 0
    {
        return Err(LIMIT);
    }
    pending.push(object);
    Ok(0)
}

fn register_xcviii_lazy_facet(
    registry: &mut ImportRegistry,
    table: Arc<Mutex<u64>>,
    codecvt: Arc<Mutex<u64>>,
) {
    let pending = Arc::new(Mutex::new(Vec::<u64>::new()));
    let symbol = "?_Facet_Register@std@@YAXPEAV_Facet_base@1@@Z";
    let installed = registry.xcviii_register_or_replace_stub(MODULE, symbol, move |a, _, m| {
        let wide = *table.lock().expect("wide ctype table");
        let narrow = *codecvt.lock().expect("codecvt table");
        let actual = m.read_u64(a.rcx).map_err(ExitReason::MemoryFault)?;
        let expected = if actual == wide && wide != 0 {
            wide
        } else if actual == narrow && narrow != 0 {
            narrow
        } else {
            return Err(LIMIT);
        };
        let mut queue = pending.lock().expect("lazy facet queue");
        let result = xcviii_queue_facet(m, expected, a.rcx, &mut queue);
        if std::env::var_os("XENORA_FAULT_TRACE").is_some() {
            eprintln!(
                "[xcviii-facet] register object={:#x} queue={} result={result:?}",
                a.rcx,
                queue.len()
            );
        }
        result
    });
    if !installed && std::env::var_os("XENORA_FAULT_TRACE").is_some() {
        eprintln!("[xcviii-facet] existing non-stub provider retained for {symbol}");
    }
}

#[cfg(test)]
mod phoenix_xcviii_tests {
    use super::*;
    use crate::imports::Win64Args;
    #[test]
    fn ascii_mask_and_range_methods() {
        assert_eq!(xcviii_mask(b'A' as u16), Ok(0x81));
        assert_eq!(xcviii_mask(b'9' as u16), Ok(0x84));
        assert_eq!(xcviii_mask(b' ' as u16), Ok(0x48));
        assert_eq!(xcviii_mask(0x100), Err(LIMIT));
        let mut m = GuestMemory::new();
        let start = m.map_heap_allocation(PROCESS_HEAP, 64).unwrap();
        let dest = start + 16;
        let stack = m.map_heap_allocation(PROCESS_HEAP, 64).unwrap();
        xcviii_write_words(&mut m, start, &[65, 98, 57]).unwrap();
        let mut a = Win64Args {
            rcx: 0,
            rdx: start,
            r8: start + 6,
            r9: dest,
            rsp: stack,
        };
        assert_eq!(xcviii_ctype_method(0, &a, &mut m), Ok(start + 6));
        assert_eq!(
            xcviii_wide_words(&m, dest, dest + 6).unwrap(),
            vec![0x81, 0x82, 0x84]
        );
        assert_eq!(xcviii_ctype_method(4, &a, &mut m), Ok(start + 6));
        assert_eq!(
            xcviii_wide_words(&m, start, start + 6).unwrap(),
            vec![97, 98, 57]
        );
        a.rdx = 4;
        a.r8 = start;
        a.r9 = start + 6;
        assert_eq!(xcviii_ctype_method(2, &a, &mut m), Ok(start + 4));
        assert_eq!(xcviii_ctype_method(3, &a, &mut m), Ok(start));
        a.rdx = start;
        a.r8 = start + 6;
        a.r9 = b'?' as u64;
        m.write_u64(stack + 40, dest).unwrap();
        assert_eq!(xcviii_ctype_method(10, &a, &mut m), Ok(start + 6));
        let mut bytes = [0; 3];
        m.read_bytes(dest, &mut bytes).unwrap();
        assert_eq!(&bytes, b"ab9");
        a.rdx = start;
        a.r8 = start + 1;
        assert_eq!(xcviii_ctype_method(4, &a, &mut m), Err(LIMIT));
    }
    #[test]
    fn lazy_registration_does_not_double_retain() {
        let mut m = GuestMemory::new();
        let table = m.map_heap_allocation(PROCESS_HEAP, 128).unwrap();
        let object = xcvii_make_facet(&mut m, table).unwrap();
        let mut pending = Vec::new();
        assert_eq!(xcviii_queue_facet(&m, table, object, &mut pending), Ok(0));
        assert_eq!(m.read_u32(object + REFS).unwrap(), 0);
        assert_eq!(
            xcviii_queue_facet(&m, table, object, &mut pending),
            Err(LIMIT)
        );
        assert_eq!(addref(&mut m, object, 1), Ok(1));
        assert_eq!(pending, vec![object]);
    }
}

// PHOENIX CII: streambuf locale ABI. Internal wrappers remain one word;
// the externally witnessed ptr8 ABI is selected by the existing option.
pub(super) fn cii_copy_stream_locale(
    memory: &mut GuestMemory,
    shared: &Shared,
    wrapper: u64,
    result: u64,
    object: u64,
    expanded: bool,
) -> Result<u64, ExitReason> {
    if wrapper == 0 || result == 0 {
        return Err(LIMIT);
    }
    let implementation = memory.read_u64(wrapper).map_err(ExitReason::MemoryFault)?;
    if implementation == 0 {
        return Err(LIMIT);
    }
    let table = shared.lock().expect("locale copy lock").vftable;
    if table == 0
        || memory
            .read_u64(implementation)
            .map_err(ExitReason::MemoryFault)?
            != table
    {
        return Err(LIMIT);
    }
    let end = field(result, if expanded { 16 } else { 8 })?;
    for (start, size) in [(wrapper, 8), (implementation, LOCIMP_SIZE), (object, 104)] {
        if result < field(start, size)? && start < end {
            return Err(LIMIT);
        }
    }
    finish_getloc_copy(memory, result, implementation, expanded)
}

const CII_CODECVT_MODULE: &str = "xenora_phoenix_codecvt_char.dll";
const CII_CODECVT_SLOTS: [&str; 7] = [
    "AlwaysNoConv",
    "MaxLength",
    "Encoding",
    "In",
    "Out",
    "Unshift",
    "Length",
];

fn cii_codecvt_method(
    index: usize,
    a: &crate::imports::Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    match index {
        0..=2 => Ok(1), // identity conversion, fixed one-byte encoding
        3 | 4 => {
            // this, state, from, from_end, from_next*, to, to_end, to_next*
            let from_next = a.get(4, m).map_err(ExitReason::MemoryFault)?;
            let to = a.get(5, m).map_err(ExitReason::MemoryFault)?;
            let to_end = a.get(6, m).map_err(ExitReason::MemoryFault)?;
            let to_next = a.get(7, m).map_err(ExitReason::MemoryFault)?;
            if a.r9 < a.r8 || to_end < to {
                return Err(LIMIT);
            }
            m.validate_access(from_next, 8, "write")
                .map_err(ExitReason::MemoryFault)?;
            m.validate_access(to_next, 8, "write")
                .map_err(ExitReason::MemoryFault)?;
            m.write_u64(from_next, a.r8)
                .map_err(ExitReason::MemoryFault)?;
            m.write_u64(to_next, to).map_err(ExitReason::MemoryFault)?;
            Ok(3) // noconv: no bytes copied, state unchanged
        }
        5 => {
            let next = a.get(4, m).map_err(ExitReason::MemoryFault)?;
            if a.r9 < a.r8 {
                return Err(LIMIT);
            }
            m.write_u64(next, a.r8).map_err(ExitReason::MemoryFault)?;
            Ok(3)
        }
        6 => {
            let count = a.get(4, m).map_err(ExitReason::MemoryFault)?;
            Ok(a.r9
                .checked_sub(a.r8)
                .ok_or(LIMIT)?
                .min(count)
                .min(i32::MAX as u64))
        }
        _ => Err(LIMIT),
    }
}

fn register_cii_codecvt(
    registry: &mut ImportRegistry,
    shared: Shared,
    base: [u64; 3],
) -> Arc<Mutex<u64>> {
    let table = Arc::new(Mutex::new(0u64));
    for (index, symbol) in CII_CODECVT_SLOTS.into_iter().enumerate() {
        let owner = Arc::clone(&table);
        registry.register_with_status(
            CII_CODECVT_MODULE,
            symbol,
            ServiceStatus::Partial,
            move |a, _, m| {
                let expected = *owner.lock().expect("codecvt table");
                if expected == 0 || m.read_u64(a.rcx).map_err(ExitReason::MemoryFault)? != expected
                {
                    return Err(LIMIT);
                }
                let answer = cii_codecvt_method(index, a, m);
                if std::env::var_os("XENORA_FAULT_TRACE").is_some() {
                    eprintln!("[phoenix-cii-codecvt] {symbol} {answer:?}");
                }
                answer
            },
        );
    }
    let methods = CII_CODECVT_SLOTS.map(|symbol| {
        let index = registry
            .service_index(CII_CODECVT_MODULE, symbol)
            .expect("codecvt slot");
        registry.dynamic_trampolines().expose(index)
    });
    let owner = Arc::clone(&table);
    let enabled = std::env::var_os("XENORA_MSVC_GETLOC_LAYOUT").as_deref()
        == Some(std::ffi::OsStr::new("ptr8"));
    registry.register_with_status(
        MODULE,
        "?_Getcat@?$codecvt@DDU_Mbstatet@@@std@@SA_KPEAPEBVfacet@locale@2@PEBV42@@Z",
        ServiceStatus::Partial,
        move |a, _, m| {
            if a.rcx == 0 || m.read_u64(a.rcx).map_err(ExitReason::MemoryFault)? != 0 {
                return Ok(2);
            }
            if !enabled || a.rdx == 0 {
                return Err(LIMIT);
            }
            let implementation = m
                .read_u64(field(a.rdx, 8)?)
                .map_err(ExitReason::MemoryFault)?;
            let state = shared.lock().expect("locale copy lock");
            if implementation == 0 || implementation != state.classic_locimp {
                return Err(LIMIT);
            }
            drop(state);
            m.validate_access(a.rcx, 8, "write")
                .map_err(ExitReason::MemoryFault)?;
            let mut vtable = owner.lock().expect("codecvt table");
            if *vtable == 0 {
                let allocation = m
                    .map_heap_allocation(PROCESS_HEAP, 11 * 8)
                    .map_err(ExitReason::MemoryFault)?;
                m.write_u64(allocation, 0)
                    .map_err(ExitReason::MemoryFault)?;
                let address = field(allocation, 8)?;
                for (i, entry) in base.into_iter().chain(methods).enumerate() {
                    m.write_u64(field(address, i as u64 * 8)?, entry)
                        .map_err(ExitReason::MemoryFault)?;
                }
                *vtable = address;
            }
            let facet = xcvii_make_facet(m, *vtable)?;
            m.write_u64(a.rcx, facet).map_err(ExitReason::MemoryFault)?;
            if std::env::var_os("XENORA_FAULT_TRACE").is_some() {
                eprintln!(
                    "[phoenix-cii-codecvt] created={facet:#x} vtable={:#x}",
                    *vtable
                );
            }
            Ok(2)
        },
    );
    table
}

#[cfg(test)]
mod phoenix_cii_tests {
    use super::*;
    use crate::imports::Win64Args;
    #[test]
    fn copy_retains_implementation_and_rejects_overlap() {
        for expanded in [false, true] {
            let mut m = GuestMemory::new();
            let state = shared_state();
            let table = m.map_heap_allocation(PROCESS_HEAP, 64).unwrap();
            state.lock().unwrap().vftable = table;
            let imp = m
                .map_heap_allocation(PROCESS_HEAP, LOCIMP_SIZE as usize)
                .unwrap();
            m.write_u64(imp, table).unwrap();
            m.write_u32(imp + REFS, 2).unwrap();
            let wrapper = m.map_heap_allocation(PROCESS_HEAP, 8).unwrap();
            m.write_u64(wrapper, imp).unwrap();
            let object = m.map_heap_allocation(PROCESS_HEAP, 104).unwrap();
            let ret = m.map_heap_allocation(PROCESS_HEAP, 24).unwrap();
            m.write_u64(ret, 0xabc).unwrap();
            m.write_u64(ret + 8, 0xdef).unwrap();
            assert_eq!(
                cii_copy_stream_locale(&mut m, &state, wrapper, ret, object, expanded),
                Ok(ret)
            );
            assert_eq!(m.read_u64(ret + if expanded { 8 } else { 0 }).unwrap(), imp);
            assert_eq!(
                m.read_u64(ret + if expanded { 0 } else { 8 }).unwrap(),
                if expanded { 0xabc } else { 0xdef }
            );
            assert_eq!(m.read_u32(imp + REFS).unwrap(), 3);
            assert_eq!(
                cii_copy_stream_locale(&mut m, &state, wrapper, object, object, expanded),
                Err(LIMIT)
            );
            assert_eq!(m.read_u32(imp + REFS).unwrap(), 3);
        }
    }
    #[test]
    fn identity_codecvt_contract() {
        let mut m = GuestMemory::new();
        let stack = m.map_heap_allocation(PROCESS_HEAP, 128).unwrap();
        let buf = m.map_heap_allocation(PROCESS_HEAP, 64).unwrap();
        let mut a = Win64Args {
            rcx: 0,
            rdx: 0,
            r8: buf,
            r9: buf + 4,
            rsp: stack,
        };
        for i in 0..3 {
            assert_eq!(cii_codecvt_method(i, &a, &mut m), Ok(1));
        }
        m.write_u64(stack + 40, buf + 32).unwrap();
        m.write_u64(stack + 48, buf + 16).unwrap();
        m.write_u64(stack + 56, buf + 20).unwrap();
        m.write_u64(stack + 64, buf + 40).unwrap();
        m.write_u32(buf + 16, 0xaabbccdd).unwrap();
        for i in [3, 4] {
            assert_eq!(cii_codecvt_method(i, &a, &mut m), Ok(3));
            assert_eq!(m.read_u64(buf + 32).unwrap(), buf);
            assert_eq!(m.read_u64(buf + 40).unwrap(), buf + 16);
            assert_eq!(m.read_u32(buf + 16).unwrap(), 0xaabbccdd);
        }
        assert_eq!(cii_codecvt_method(5, &a, &mut m), Ok(3));
        m.write_u64(stack + 40, 2).unwrap();
        assert_eq!(cii_codecvt_method(6, &a, &mut m), Ok(2));
        a.r9 = buf - 1;
        assert_eq!(cii_codecvt_method(6, &a, &mut m), Err(LIMIT));
    }
}
