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
        "msvcp_win.dll", "?id@?$collate@D@std@@2V0locale@2@A",
        ServiceStatus::Partial, |memory| memory.phoenix_locale_id_cell(0),
    );
    registry.register_runtime_data(
        "msvcp_win.dll", "?id@?$ctype@D@std@@2V0locale@2@A",
        ServiceStatus::Partial, |memory| memory.phoenix_locale_id_cell(1),
    );
    registry.register_with_status("msvcp_win.dll","?_Getcat@?$ctype@D@std@@SA_KPEAPEBVfacet@locale@2@PEBV42@@Z",ServiceStatus::Partial,|a,_,m|{
        // LC_CTYPE category query and already-constructed facet only.
        // Do not manufacture a ctype object when construction is requested.
        if a.rcx!=0 && m.read_u64(a.rcx).map_err(ExitReason::MemoryFault)?==0 {
            return Err(LIMIT);
        }
        Ok(2)
    });

    const PHX_FACET:&str="xenora_phoenix_facet.dll";
    registry.register_with_status(PHX_FACET,"Delete",ServiceStatus::Partial,|a,_,m|{
        let flags=a.rdx as u32;
        if flags & !1 != 0 {return Err(LIMIT);}
        m.validate_access(a.rcx,16,"read").map_err(ExitReason::MemoryFault)?;
        if flags&1!=0 && !m.release_heap_allocation(PROCESS_HEAP,a.rcx){return Err(LIMIT);}
        Ok(a.rcx)
    });
    registry.register_with_status(PHX_FACET,"Incref",ServiceStatus::Partial,|a,_,m|addref(m,a.rcx,1).map(|_|0));
    registry.register_with_status(PHX_FACET,"Decref",ServiceStatus::Partial,|a,_,m|{
        let n=m.read_u32(field(a.rcx,REFS)?).map_err(ExitReason::MemoryFault)?;
        if n==0{return Err(LIMIT);}
        Ok(if addref(m,a.rcx,-1)?==0{a.rcx}else{0})
    });
    let entries=["Delete","Incref","Decref"].map(|sym|{
        let i=registry.service_index(PHX_FACET,sym).expect("base facet slot");
        registry.dynamic_trampolines().expose(i)
    });
    let base_table=Arc::new(Mutex::new(0u64));
    let ctor_table=Arc::clone(&base_table);
    registry.register_with_status("msvcp_win.dll","??0facet@locale@std@@IEAA@_K@Z",ServiceStatus::Partial,move |a,_,m|{
        m.validate_access(a.rcx,16,"write").map_err(ExitReason::MemoryFault)?;
        let mut table=ctor_table.lock().expect("base facet vtable");
        if *table==0{
            let p=m.map_heap_allocation(PROCESS_HEAP,32).map_err(ExitReason::MemoryFault)?;
            for (i,v) in entries.into_iter().enumerate(){m.write_u64(p+8+8*i as u64,v).map_err(ExitReason::MemoryFault)?;}
            *table=p+8;
        }
        m.write_u64(a.rcx,*table).map_err(ExitReason::MemoryFault)?;
        m.write_u32(field(a.rcx,REFS)?,a.rdx as u32).map_err(ExitReason::MemoryFault)?;
        Ok(a.rcx)
    });
    registry.register_with_status("msvcp_win.dll","??1facet@locale@std@@MEAA@XZ",ServiceStatus::Partial,move |a,_,m|{
        // Base destructor owns no dynamic members; restore the base vptr.
        let mut table=base_table.lock().expect("base facet vtable");
        m.validate_access(a.rcx,16,"write").map_err(ExitReason::MemoryFault)?;
        if *table==0{
            let p=m.map_heap_allocation(PROCESS_HEAP,32).map_err(ExitReason::MemoryFault)?;
            for (i,v) in entries.into_iter().enumerate(){m.write_u64(p+8+8*i as u64,v).map_err(ExitReason::MemoryFault)?;}
            *table=p+8;
        }
        m.write_u64(a.rcx,*table).map_err(ExitReason::MemoryFault)?;
        Ok(a.rcx)
    });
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

    for symbol in [
        "?_Getcat@?$codecvt@DDU_Mbstatet@@@std@@SA_KPEAPEBVfacet@locale@2@PEBV42@@Z",
        "?_Getcat@?$ctype@_W@std@@SA_KPEAPEBVfacet@locale@2@PEBV42@@Z",
    ] {
        registry.register_with_status(MODULE, symbol, ServiceStatus::Partial, |args, _, memory| {
            if args.rcx != 0 && memory.read_u64(args.rcx).map_err(ExitReason::MemoryFault)? == 0 {
                return Err(LIMIT);
            }
            Ok(2)
        });
    }

    // A member returning a nontrivial locale by value receives its result
    // storage in RDX, following the Microsoft x64 member-call convention.
    let getloc_state = Arc::clone(&shared);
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
                .checked_add(8)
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
            memory
                .validate_access(args.rdx, 8, "write")
                .map_err(ExitReason::MemoryFault)?;
            let refs = memory
                .read_u32(field(implementation, REFS)?)
                .map_err(ExitReason::MemoryFault)?;
            if refs == 0 || refs == u32::MAX {
                return Err(LIMIT);
            }
            addref(memory, implementation, 1)?;
            memory
                .write_u64(args.rdx, implementation)
                .map_err(ExitReason::MemoryFault)?;
            Ok(args.rdx)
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

#[cfg(test)]
mod tests {
    use super::*;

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

fn phoenix_range(m:&GuestMemory,start:u64,end:u64)->Result<Vec<u8>,ExitReason>{
    let size=end.checked_sub(start).filter(|n|*n<=1_048_576).ok_or(LIMIT)? as usize;
    let mut bytes=vec![0u8;size];
    if size!=0 {m.read_bytes(start,&mut bytes).map_err(ExitReason::MemoryFault)?;}
    Ok(bytes)
}
fn phoenix_collvec(m:&GuestMemory,p:u64)->Result<(),ExitReason>{
    if p==0 {return Ok(());}
    let name=m.read_u64(field(p,8)?).map_err(ExitReason::MemoryFault)?;
    if name!=0 {return Err(LIMIT);}
    Ok(())
}
pub(super) fn register_phoenix_collation(registry:&mut ImportRegistry){
    const DLL:&str="msvcp_win.dll";
    registry.register_with_status(DLL,"?_Getcoll@_Locinfo@std@@QEBA?AU_Collvec@@XZ",ServiceStatus::Partial,|a,_,m|{
        // Member aggregate return: this in RCX, hidden result in RDX.
        let mut loc=[0u8;64];
        m.read_bytes(a.rcx,&mut loc).map_err(ExitReason::MemoryFault)?;
        if loc.iter().any(|v|*v!=0)||a.rdx==0 {return Err(LIMIT);}
        m.write_bytes(a.rdx,&[0;16]).map_err(ExitReason::MemoryFault)?;
        Ok(a.rdx)
    });
    registry.register_with_status(DLL,"_Strcoll",ServiceStatus::Partial,|a,_,m|{
        let vec=a.get(4,m).map_err(ExitReason::MemoryFault)?;
        phoenix_collvec(m,vec)?;
        let lhs=phoenix_range(m,a.rcx,a.rdx)?;
        let rhs=phoenix_range(m,a.r8,a.r9)?;
        Ok(match lhs.cmp(&rhs){std::cmp::Ordering::Less=>u32::MAX as u64,std::cmp::Ordering::Equal=>0,std::cmp::Ordering::Greater=>1})
    });
    registry.register_with_status(DLL,"_Strxfrm",ServiceStatus::Partial,|a,_,m|{
        let vec=a.get(4,m).map_err(ExitReason::MemoryFault)?;
        phoenix_collvec(m,vec)?;
        let bytes=phoenix_range(m,a.r8,a.r9)?;
        let cap=a.rdx.checked_sub(a.rcx).ok_or(LIMIT)?;
        // C-locale transformation preserves the byte range, no terminator.
        if cap>=bytes.len() as u64 && !bytes.is_empty(){
            m.write_bytes(a.rcx,&bytes).map_err(ExitReason::MemoryFault)?;
        }
        Ok(bytes.len() as u64)
    });
}
