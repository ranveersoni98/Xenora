/// Extract the memory error of a variable-cell operation. The cell providers
/// only fail through memory faults, so any other exit reason is unreachable;
/// it maps to `Overflow` rather than panic because a loader must not crash on
/// guest state corruption.
fn cell_memory(result: Result<u64, ExitReason>) -> Result<u64, MemoryError> {
    result.map_err(|error| match error {
        ExitReason::MemoryFault(memory) => memory,
        _ => MemoryError::Overflow,
    })
}

/// `XMemAlloc` allocation attributes: the requested alignment is log2 in
/// bits 24-28 (Victory `crates/victory-hle/src/modules/xmem.rs`, corroborated
/// by XSEmu `xalloc.rs`). Codes below 4 mean the allocator default of
/// 16 bytes. Bit 33 requests a 32-bit-address block.
fn xmem_alignment(attributes: u64) -> u64 {
    1u64 << ((attributes >> 24) & 0x1f).max(4)
}

/// Shared placement for the `XMemAlloc`/`XMemAllocDefault` handlers.
/// 32-bit-address blocks are searched below 4 GiB (the bump and dynamic
/// arenas both sit above it; the first page stays unmapped). Alignment
/// above one page goes through the aligned dynamic-arena search. Anything
/// else keeps the existing placement: the sequential bump arena, or the
/// dynamic arena when `arena` is set. Bump addresses are page multiples
/// from a page-aligned start, so they honour every alignment up to a page.
fn xmem_allocate(
    mem: &mut GuestMemory,
    next_alloc_addr: &std::sync::atomic::AtomicU64,
    aligned_size: usize,
    attributes: u64,
    arena: bool,
) -> Result<u64, MemoryError> {
    if attributes & (1 << 33) != 0 {
        let base = mem.find_free_span(
            aligned_size as u64,
            0x1_0000,
            0x1_0000_0000,
            xmem_alignment(attributes),
        )?;
        return mem.map_xmem_allocation(base, aligned_size, MemoryPermissions::READ_WRITE);
    }
    if xmem_alignment(attributes) > 4096 {
        return mem.map_xmem_allocation_aligned(
            aligned_size,
            MemoryPermissions::READ_WRITE,
            xmem_alignment(attributes),
        );
    }
    if arena {
        return mem.map_xmem_allocation(0, aligned_size, MemoryPermissions::READ_WRITE);
    }
    let alloc_addr = next_alloc_addr.fetch_add(aligned_size as u64, Ordering::SeqCst);
    mem.map_xmem_allocation(alloc_addr, aligned_size, MemoryPermissions::READ_WRITE)
}

/// Guest return address of a service call: the word at the entry stack
/// pointer, when it is readable. Names the allocating code (title
/// image, Bink DLL, or a title allocator callback calling back into a
/// heap service) for the capped large-allocation trace.
fn xmem_caller_pc(args: &crate::imports::Win64Args, mem: &GuestMemory) -> Option<u64> {
    if mem.can_read(args.rsp, 8) {
        mem.read_u64(args.rsp).ok()
    } else {
        None
    }
}

/// The guest keyboard stand-in behind the `user32` key-state services below.
///
/// Xenora captures no physical keyboard: host keys reach the guest only as
/// XInput snapshots (the app's keyboard-to-pad translator, or `--controller
/// auto`). A guest that polls the keyboard instead of the pad -- the Win32
/// `GetAsyncKeyState` pattern -- therefore saw no input at all, and a title
/// waiting on its start screen for Enter/Escape could never advance. This
/// stand-in derives virtual keys from the most recent XInput publication,
/// the inverse of LARP's keyboard stand-in pad (`FALLBACK_BUTTONS` and
/// `fallback()` in larp's `gameinput.rs`): A reads as Return/Space, B as
/// Backspace, Start/Menu as Escape/Tab, View as V, the face buttons as the
/// X/Y letters, shoulders as Q/E, triggers past half way as Z/C, stick
/// clicks as the shifts, the D-pad as the arrows, and stick deflection past
/// half travel as WASD (left) and IJKL (right). Every other virtual key
/// reads up, toggle state reads off, and `XInputEnable(false)` reads as no
/// keys, matching the neutral state `XInputGetState` returns then.
/// `XENORA_KEYBOARD_STANDIN=0` suppresses the whole echo (see
/// `gameinput_v0::keyboard_standin_enabled`) for an Xbox-only
/// presentation. A press
/// and release that both fall between two guest queries is missed: like the
/// pad snapshot itself, this is sampled state, not an event queue.
struct GuestKeyboard {
    down: [bool; 256],
    /// Raised edges not yet reported (and cleared) by `GetAsyncKeyState`.
    pressed_since: [bool; 256],
}

impl GuestKeyboard {
    fn refresh(&mut self, state: &ServicesState) {
        let now = guest_keyboard_down(state);
        for (pressed, (was, is)) in self
            .pressed_since
            .iter_mut()
            .zip(self.down.iter().zip(now.iter()))
        {
            if *is && !*was {
                *pressed = true;
            }
        }
        self.down = now;
    }
}

fn guest_keyboard_down(state: &ServicesState) -> [bool; 256] {
    let mut down = [false; 256];
    if !gameinput_v0::keyboard_standin_enabled() {
        return down;
    }
    if !state.xinput_input_enabled() {
        return down;
    }
    let Some(publication) = state.xinput_publication(None) else {
        return down;
    };
    let pad = publication.gamepad;
    // Public XInput button bits (Win32 XInput.h assignments).
    const DPAD_UP: u16 = 0x0001;
    const DPAD_DOWN: u16 = 0x0002;
    const DPAD_LEFT: u16 = 0x0004;
    const DPAD_RIGHT: u16 = 0x0008;
    const START: u16 = 0x0010;
    const BACK: u16 = 0x0020;
    const LEFT_THUMB: u16 = 0x0040;
    const RIGHT_THUMB: u16 = 0x0080;
    const LEFT_SHOULDER: u16 = 0x0100;
    const RIGHT_SHOULDER: u16 = 0x0200;
    const A: u16 = 0x1000;
    const B: u16 = 0x2000;
    const X: u16 = 0x4000;
    const Y: u16 = 0x8000;
    // Virtual keys (WinUser.h).
    const VK_BACK: usize = 0x08;
    const VK_TAB: usize = 0x09;
    const VK_RETURN: usize = 0x0D;
    const VK_SHIFT_LEFT: usize = 0xA0;
    const VK_SHIFT_RIGHT: usize = 0xA1;
    const VK_ESCAPE: usize = 0x1B;
    const VK_SPACE: usize = 0x20;
    const VK_LEFT: usize = 0x25;
    const VK_UP: usize = 0x26;
    const VK_RIGHT: usize = 0x27;
    const VK_DOWN: usize = 0x28;
    let held = |bit: u16, vk: usize, down: &mut [bool; 256]| {
        if pad.buttons & bit != 0 {
            down[vk] = true;
        }
    };
    held(A, VK_RETURN, &mut down);
    held(A, VK_SPACE, &mut down);
    held(B, VK_BACK, &mut down);
    held(X, usize::from(b'X'), &mut down);
    held(Y, usize::from(b'Y'), &mut down);
    held(START, VK_ESCAPE, &mut down);
    held(START, VK_TAB, &mut down);
    held(BACK, usize::from(b'V'), &mut down);
    held(DPAD_UP, VK_UP, &mut down);
    held(DPAD_DOWN, VK_DOWN, &mut down);
    held(DPAD_LEFT, VK_LEFT, &mut down);
    held(DPAD_RIGHT, VK_RIGHT, &mut down);
    held(LEFT_SHOULDER, usize::from(b'Q'), &mut down);
    held(RIGHT_SHOULDER, usize::from(b'E'), &mut down);
    held(LEFT_THUMB, VK_SHIFT_LEFT, &mut down);
    held(RIGHT_THUMB, VK_SHIFT_RIGHT, &mut down);
    // Triggers past half way count as down, as LARP's host edge lines do.
    if pad.left_trigger >= 128 {
        down[usize::from(b'Z')] = true;
    }
    if pad.right_trigger >= 128 {
        down[usize::from(b'C')] = true;
    }
    // Stick deflection past half travel reads as WASD / IJKL.
    const HALF: i16 = 16384;
    if pad.left_x > HALF {
        down[usize::from(b'D')] = true;
    } else if pad.left_x < -HALF {
        down[usize::from(b'A')] = true;
    }
    if pad.left_y > HALF {
        down[usize::from(b'W')] = true;
    } else if pad.left_y < -HALF {
        down[usize::from(b'S')] = true;
    }
    if pad.right_x > HALF {
        down[usize::from(b'L')] = true;
    } else if pad.right_x < -HALF {
        down[usize::from(b'J')] = true;
    }
    if pad.right_y > HALF {
        down[usize::from(b'I')] = true;
    } else if pad.right_y < -HALF {
        down[usize::from(b'K')] = true;
    }
    down
}

/// Register the stand-in keyboard's three polling services. All three are
/// `Partial`: the state is derived from pad snapshots (see [`GuestKeyboard`]),
/// not captured from a physical keyboard, and there is no message-queue
/// key state behind `GetKeyState`.
fn register_guest_keyboard(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let keyboard = Arc::new(Mutex::new(GuestKeyboard {
        down: [false; 256],
        pressed_since: [false; 256],
    }));

    let keys = Arc::clone(&keyboard);
    let host = Arc::clone(state);
    registry.register_with_status(
        "user32.dll",
        "GetAsyncKeyState",
        ServiceStatus::Partial,
        move |args, _, _| {
            let vk = args.rcx as u32 as usize;
            if vk > 0xff {
                return Ok(0);
            }
            let mut keys = keys.lock().expect("guest keyboard state");
            keys.refresh(&host);
            let pressed = keys.pressed_since[vk];
            keys.pressed_since[vk] = false;
            let down = u16::from(keys.down[vk]) << 15;
            Ok(u64::from(down | u16::from(pressed)))
        },
    );

    let keys = Arc::clone(&keyboard);
    let host = Arc::clone(state);
    registry.register_with_status(
        "user32.dll",
        "GetKeyState",
        ServiceStatus::Partial,
        move |args, _, _| {
            let vk = args.rcx as u32 as usize;
            if vk > 0xff {
                return Ok(0);
            }
            let mut keys = keys.lock().expect("guest keyboard state");
            keys.refresh(&host);
            // The low toggle bit stays clear: no key of the stand-in toggles.
            Ok(u64::from(u16::from(keys.down[vk]) << 15))
        },
    );

    let keys = Arc::clone(&keyboard);
    let host = Arc::clone(state);
    registry.register_with_status(
        "user32.dll",
        "GetKeyboardState",
        ServiceStatus::Partial,
        move |args, cpu, mem| {
            let output = args.rcx;
            if output == 0 || !mem.can_write(output, 256) {
                return host.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            let mut keys = keys.lock().expect("guest keyboard state");
            keys.refresh(&host);
            let mut bytes = [0u8; 256];
            for (slot, down) in bytes.iter_mut().zip(keys.down.iter()) {
                *slot = u8::from(*down) << 7;
            }
            if mem.write_bytes(output, &bytes).is_err() {
                return host.fail(cpu.gs_base, ERROR_NOACCESS, 0);
            }
            Ok(1)
        },
    );
}

/// Register the services generated from `runtime/services.txt` and the
/// hand-written fixture services.
pub fn register_standard_services(registry: &mut ImportRegistry, state: Arc<ServicesState>) {
    // Model the default terminate/abort path only, never return to the caller.
    let wave12_terminate = Arc::clone(&state);
    registry.register_with_status(
        "vcruntime140.dll",
        "__std_terminate",
        crate::imports::ServiceStatus::Partial,
        move |_, _, _| {
            Err(crate::cpu::ExitReason::ProcessExit(
                wave12_terminate.exit_process(3),
            ))
        },
    );

    msvc_exception_query::register(registry);
    msvc_exception_data::register(registry);
    msvc_rtti::register(registry);
    crate::runtime_table::register(registry, &state);
    xuser::register(registry, &state);
    xgamesave::register(registry, &state);
    com_ext::register_object_methods(registry, &state);
    xaudio2::register(registry, &state);
    wasapi::register(registry, &state);
    bink_workers::register(registry);
    bink_playback_fixture::register(registry, &state);
    apu_memory::register(registry);
    chad_dsp::register(registry);
    xapu_queue::register(registry, &state);
    audio_hal_fixture::register(registry);
    gameinput_v0::register(registry, &state);
    d3d_root_blob::register(registry);
    let d3d_objects = d3d12_device::register_objects(registry, &state);
    d3d12_xs_fixture::register_with_objects(registry, &state, &d3d_objects);
    dxgi::register(registry, &state, &d3d_objects);
    xg_linear_computer::register(registry);
    bvh_fixture_bridge::register_with_device_context(registry, &state, &d3d_objects);
    if registry
        .service_index("d3d12_xs.dll", "D3D12SerializeVersionedRootSignature")
        .is_none()
    {
        registry.alias(
            "d3d12_xs.dll",
            "d3d12.dll",
            "D3D12SerializeVersionedRootSignature",
        );
    }
    registry.hooks = Some(Arc::clone(&state.hooks));
    threads::register(registry, &state);
    static_cxx::register(registry);
    msvc_stl::register(registry, &state);
    msvc_thread::register(registry, &state);
    msvc_mutex::register(registry, &state);
    msvc_condition::register(registry, &state);
    msvc_thread_create::register(registry, &state);
    msvc_xnotify::register(registry, &state);
    let locale_state = Arc::clone(&state.msvc_locale_shared);
    let ios_storage = Arc::clone(&state.msvc_ios_storage);
    msvc_ios_lifecycle::register_vftables(registry, &ios_storage);
    msvc_locale::register(registry, Arc::clone(&locale_state));
    msvc_ostream_lifecycle::register(registry, Arc::clone(&locale_state), &ios_storage);
    msvc_ostream_insert::register_wide(registry);
    msvc_streambuf::register(registry, locale_state);
    crate::exceptions::register(registry);
    crt_jump::register(registry);

    let s = state.clone();
    registry.register(KERNEL32, "GetThreadId", move |args, cpu, mem| {
        let handle = args.get(0, mem).map_err(ExitReason::MemoryFault)?;
        if handle == CURRENT_THREAD {
            return Ok(u64::from(s.thread_id_of(cpu.gs_base)));
        }
        let thread = s.objects.lock().expect("guest object state");
        if let Some(GuestObject::Waitable { state, access }) = thread.handles.get(&handle)
            && let events::Waitable::Thread { id, .. } =
                &*state.lock().expect("guest waitable state")
        {
            return if access & THREAD_QUERY_RIGHTS == 0 {
                s.fail(cpu.gs_base, ERROR_ACCESS_DENIED, 0)
            } else {
                Ok(u64::from(*id))
            };
        }
        if let Err(error) = thread.check_access(handle, THREAD_QUERY_RIGHTS) {
            return s.fail(cpu.gs_base, error, 0);
        }
        Ok(u64::from(s.thread_id))
    });

    registry.alias(PROCESS_THREADS_V1, KERNEL32, "GetThreadId");
    registry.set_status(KERNEL32, "GetThreadId", ServiceStatus::Partial);

    let s = state.clone();
    registry.register(KERNEL32, "DuplicateHandle", move |args, cpu, mem| {
        let source_process = args.get(0, mem).map_err(ExitReason::MemoryFault)?;
        let source = args.get(1, mem).map_err(ExitReason::MemoryFault)?;
        let target_process = args.get(2, mem).map_err(ExitReason::MemoryFault)?;
        let output = args.get(3, mem).map_err(ExitReason::MemoryFault)?;
        let desired = args.get(4, mem).map_err(ExitReason::MemoryFault)? as u32;
        let inherit = args.get(5, mem).map_err(ExitReason::MemoryFault)? as u32;
        let options = args.get(6, mem).map_err(ExitReason::MemoryFault)? as u32;

        if source_process != CURRENT_PROCESS || target_process != CURRENT_PROCESS {
            return s.fail(cpu.gs_base, ERROR_INVALID_HANDLE, 0);
        }
        if inherit != 0 || options & !DUPLICATE_SAME_ACCESS != 0 || source == CURRENT_PROCESS {
            return s.fail(cpu.gs_base, ERROR_NOT_SUPPORTED, 0);
        }
        let worker = s.current_worker(cpu.gs_base);
        let mut thread = s.objects.lock().expect("guest object state");
        let (granted, mut object) = if let (CURRENT_THREAD, Some(state)) = (source, worker) {
            let access = threads::THREAD_ALL_ACCESS;
            (access, GuestObject::Waitable { state, access })
        } else if source == CURRENT_THREAD {
            (
                THREAD_SUPPORTED_RIGHTS,
                GuestObject::Thread(THREAD_SUPPORTED_RIGHTS),
            )
        } else {
            match thread.handles.get(&source) {
                Some(GuestObject::Thread(rights)) => (*rights, GuestObject::Thread(*rights)),
                Some(GuestObject::Process) => (0, GuestObject::Process),
                Some(GuestObject::Waitable { state, access }) => (
                    *access,
                    GuestObject::Waitable {
                        state: Arc::clone(state),
                        access: *access,
                    },
                ),
                Some(GuestObject::File(file)) => (file.access, GuestObject::File(file.clone())),
                Some(GuestObject::Pipe { state, write }) => (
                    0,
                    GuestObject::Pipe {
                        state: Arc::clone(state),
                        write: *write,
                    },
                ),
                Some(GuestObject::ChildProcess(process)) => {
                    (0, GuestObject::ChildProcess(Arc::clone(process)))
                }
                Some(GuestObject::CompletionPort(port)) => {
                    (0, GuestObject::CompletionPort(Arc::clone(port)))
                }
                Some(
                    GuestObject::Search(_)
                    | GuestObject::FileMapping { .. }
                    | GuestObject::Snapshot
                    | GuestObject::ConsoleBuffer(_),
                ) => {
                    return s.fail(cpu.gs_base, ERROR_NOT_SUPPORTED, 0);
                }
                None => return s.fail(cpu.gs_base, ERROR_INVALID_HANDLE, 0),
            }
        };
        let access = if options & DUPLICATE_SAME_ACCESS != 0 {
            granted
        } else if desired & !granted == 0 {
            desired
        } else {
            return s.fail(cpu.gs_base, ERROR_ACCESS_DENIED, 0);
        };
        let Some(handle) = thread.next_handle() else {
            return s.fail(cpu.gs_base, ERROR_NOT_ENOUGH_MEMORY, 0);
        };
        if output == 0 || mem.write_u64(output, handle).is_err() {
            return s.fail(cpu.gs_base, ERROR_NOACCESS, 0);
        }
        match &mut object {
            GuestObject::Thread(rights) | GuestObject::Waitable { access: rights, .. } => {
                *rights = access
            }
            GuestObject::File(file) => file.access = access,
            // A pipe end's rights are positional: its read or write end decides
            // what the handle can do, not the duplication rights. An exited
            // child's rights are as fixed: terminated processes stay waitable
            // and readable however the handle is duplicated.
            GuestObject::Pipe { .. }
            | GuestObject::ChildProcess(_)
            | GuestObject::CompletionPort(_) => {}
            GuestObject::Search(_)
            | GuestObject::FileMapping { .. }
            | GuestObject::Snapshot
            | GuestObject::ConsoleBuffer(_)
            | GuestObject::Process => unreachable!("these handles cannot be duplicated"),
        }
        thread.insert_handle(handle, object);
        Ok(1)
    });
    registry.alias(HANDLE_API, KERNEL32, "DuplicateHandle");
    registry.set_status(KERNEL32, "DuplicateHandle", ServiceStatus::Partial);

    synch::register(registry, &state);
    graphics::register(registry, &state);
    graphics_frame::register(registry, &state);
    ffx_loader_public::register(registry);
    dstorage_identity::register(registry, &state);
    xg_linear::register(registry);
    texture_layout_fixture::register(registry);
    msvc_stl::register_vcruntime_memory(registry);
    crt::register_heap(registry, &state);
    crt_float::register(registry);

    crt::register_utilities(registry);
    files::register(registry, &state);
    crt_fpenv::register(registry);
    crt::register_directories(registry, &state);
    crt_callbacks::register(registry, &state);
    errors::register(registry, &state);
    user32::register(registry, &state);
    register_guest_keyboard(registry, &state);
    xinput::register(registry, &state);
    iocp::register(registry, &state);
    // The legacy CRT's printf family, which the variadic calling convention
    // keeps out of the typed table (#459).
    crt_streams::register_legacy(registry, &state);
    crt_legacy::register(registry, &state);
    heap::register(registry, &state);
    cxx::register(registry, &state);

    let s = state.clone();
    registry.register(
        KERNEL32,
        "QueryPerformanceCounter",
        move |args, cpu, mem| {
            let ptr = args.get(0, mem).map_err(ExitReason::MemoryFault)?;
            if ptr == 0 || mem.write_u64(ptr, s.clock.performance_count()).is_err() {
                return s.fail(cpu.gs_base, ERROR_NOACCESS, 0);
            }
            Ok(1)
        },
    );
    let s = state.clone();
    registry.set_shared_handler(
        KERNEL32,
        "QueryPerformanceCounter",
        move |args, cpu, mem| {
            let ptr = args.rcx;
            if ptr == 0 || mem.write_u64(ptr, s.clock.performance_count()).is_err() {
                return s.fail(cpu.gs_base, ERROR_NOACCESS, 0);
            }
            Ok(1)
        },
    );

    let s = state.clone();
    registry.set_shared_handler(KERNEL32, "GetCurrentThreadId", move |_, cpu, mem| {
        Ok(u64::from(s.thread_id_shared(cpu.gs_base, mem)))
    });

    let s = state.clone();
    registry.set_shared_handler(KERNEL32, "ReleaseSemaphore", move |args, cpu, mem| {
        events::release_semaphore_shared(&s, mem, cpu.gs_base, args.rcx, args.rdx as i32, args.r8)
    });
    // The handle is register-only. The typed release holds the object and
    // waitable locks through the final wake and never accesses guest memory.
    let s = state.clone();
    registry.set_shared_handler(KERNEL32, "ReleaseMutex", move |args, cpu, _| {
        events::release_mutex_typed(&s, cpu.gs_base, args.rcx)
    });
    let s = state.clone();
    registry.set_shared_handler(KERNEL32, "WaitForSingleObject", move |args, cpu, mem| {
        events::trace_shared_wait(&s, cpu, mem, args.rcx, args.rdx as u32);
        events::wait_for_single_shared(&s, cpu.gs_base, args.rcx, args.rdx as u32)
    });

    let s = state.clone();
    registry.set_shared_handler(
        KERNEL32,
        "WakeAllConditionVariable",
        move |args, _, mem| {
            synch::wake_all_condition_variable_shared(&s, mem, args.rcx)?;
            Ok(0)
        },
    );

    let s = state.clone();
    registry.set_shared_handler(KERNEL32, "EnterCriticalSection", move |args, cpu, mem| {
        synch::enter_critical_section_shared(&s, mem, cpu.gs_base, args.rcx)?;
        Ok(0)
    });

    let s = state.clone();
    registry.set_shared_handler(KERNEL32, "LeaveCriticalSection", move |args, cpu, mem| {
        synch::leave_critical_section_shared(&s, mem, cpu.gs_base, args.rcx)?;
        Ok(0)
    });

    let s = state.clone();
    registry.set_shared_handler(KERNEL32, "Sleep", move |args, cpu, _| {
        sysinfo::sleep_typed(&s, cpu.gs_base, args.rcx as u32)
    });

    let s = state.clone();
    registry.set_shared_handler(
        KERNEL32,
        "SleepConditionVariableCS",
        move |args, cpu, mem| {
            synch::sleep_condition_variable_cs_shared(
                &s,
                mem,
                cpu.gs_base,
                args.rcx,
                args.rdx,
                args.r8 as u32,
            )
        },
    );

    registry.set_shared_handler("ucrtbase.dll", "sinf", |_, cpu, _| {
        let x = crate::runtime::Float32(cpu.xmm[0] as u32);
        let result = crt_math::result32(&[x], crt_math::value32(x).sin());
        Ok(crate::runtime::Return::place(result, cpu))
    });
    registry.set_shared_handler("ucrtbase.dll", "cosf", |_, cpu, _| {
        let x = crate::runtime::Float32(cpu.xmm[0] as u32);
        let result = crt_math::result32(&[x], crt_math::value32(x).cos());
        Ok(crate::runtime::Return::place(result, cpu))
    });
    registry.set_shared_handler("ucrtbase.dll", "tanf", |_, cpu, _| {
        let x = crate::runtime::Float32(cpu.xmm[0] as u32);
        let result = crt_math::result32(&[x], crt_math::value32(x).tan());
        Ok(crate::runtime::Return::place(result, cpu))
    });
    registry.set_shared_handler("ucrtbase.dll", "atan2f", |_, cpu, _| {
        let x = crate::runtime::Float32(cpu.xmm[0] as u32);
        let y = crate::runtime::Float32(cpu.xmm[1] as u32);
        let result = crt_math::result32(&[x, y], crt_math::value32(x).atan2(crt_math::value32(y)));
        Ok(crate::runtime::Return::place(result, cpu))
    });

    registry.set_shared_handler("ucrtbase.dll", "strlen", |args, _, mem| {
        crt::crt_strlen_shared(mem, args.rcx)
    });
    registry.set_shared_handler("ucrtbase.dll", "strcmp", |args, _, mem| {
        crt::crt_strcmp_shared(mem, args.rcx, args.rdx)
    });
    registry.set_shared_handler("ucrtbase.dll", "_strnicmp", |args, _, mem| {
        crt::crt_strnicmp_shared(mem, args.rcx, args.rdx, args.r8)
    });
    registry.set_shared_handler("ucrtbase.dll", "memset", |args, _, mem| {
        crt::crt_memset_shared(mem, args.rcx, args.rdx, args.r8)
    });
    registry.set_shared_handler("ucrtbase.dll", "memcpy", |args, _, mem| {
        crt::crt_memcpy_shared(mem, args.rcx, args.rdx, args.r8)
    });
    registry.set_shared_handler("ucrtbase.dll", "memmove", |args, _, mem| {
        crt::crt_memcpy_shared(mem, args.rcx, args.rdx, args.r8)
    });

    let s = state.clone();
    registry.register(
        KERNEL32,
        "QueryPerformanceFrequency",
        move |args, cpu, mem| {
            let ptr = args.get(0, mem).map_err(ExitReason::MemoryFault)?;
            if ptr == 0 || mem.write_u64(ptr, PERFORMANCE_FREQUENCY).is_err() {
                return s.fail(cpu.gs_base, ERROR_NOACCESS, 0);
            }
            Ok(1)
        },
    );

    for symbol in ["QueryPerformanceCounter", "QueryPerformanceFrequency"] {
        registry.alias("api-ms-win-core-profile-l1-1-0.dll", KERNEL32, symbol);
    }

    let s = state.clone();
    registry.register(KERNEL32, "GetTickCount", move |_, _, _| {
        Ok(u64::from(s.uptime_millis() as u32))
    });

    let s = state.clone();
    registry.register(KERNEL32, "GetTickCount64", move |_, _, _| {
        Ok(s.uptime_millis())
    });

    for symbol in ["GetTickCount", "GetTickCount64"] {
        registry.alias(SYSINFO_API, KERNEL32, symbol);
    }

    // 8. XMemAlloc(dwSize, dwAllocAttributes) -> LPVOID (Xbox Scarlett allocator in xmem.dll)
    let s = state.clone();
    let handler = move |args: &crate::imports::Win64Args,
                        _cpu: &mut crate::cpu::CpuState,
                        mem: &mut GuestMemory|
          -> Result<u64, ExitReason> {
        let size = args.get(0, mem).map_err(ExitReason::MemoryFault)? as usize;
        let attr = args.get(1, mem).map_err(ExitReason::MemoryFault)?;

        if size == 0 {
            return Ok(0);
        }

        let page_size = 4096usize;
        // Huge or overflowing sizes fail closed. Unbounded map_region would
        // try to malloc multi-gigabyte host buffers (libFuzzer OOM on
        // ~3.7 GiB); route through the virtual budget instead.
        let Some(aligned_size) = size
            .checked_add(page_size - 1)
            .map(|rounded| rounded & !(page_size - 1))
            .filter(|&aligned| aligned != 0)
        else {
            return Ok(0);
        };
        // Attribute alignment (bits 24-28) and the 32-bit-address bit (33)
        // are honoured by the shared placement helper; memory-type and
        // page-size bits remain unmodelled (dense host-backed pages).
        let result = xmem_allocate(mem, &s.next_alloc_addr, aligned_size, attr, false).unwrap_or(0);
        crate::memory::trace_large_guest_allocation(
            "xmem-alloc",
            aligned_size as u64,
            xmem_caller_pc(args, mem),
            result,
        );
        Ok(result)
    };
    registry.register("xmem.dll", "XMemAlloc", handler);
    registry.set_status("xmem.dll", "XMemAlloc", ServiceStatus::Partial);

    // 9. XMemFree(pAddress, dwAllocAttributes) -> VOID (Xbox Scarlett in xmem.dll)
    // The public contract has no error return, so failures cannot be
    // reported to the guest: post-latch init frees through a TLS-cached
    // allocator dispatch that can hand back blocks from another allocator
    // (or free the same base twice on teardown), and the guest has no null
    // check to fall back on for a void call. Xenora therefore releases only
    // the exact base of an allocation its XMemAlloc service created and
    // tolerates everything else -- null (a no-op in the reference model,
    // `XMemFreeDefault` returns immediately), foreign, interior and repeat
    // frees -- as a void no-op instead of trapping the guest thread.
    // Release is by exact base, so the attribute word is not needed to find
    // the owning allocation.
    let handler = move |args: &crate::imports::Win64Args,
                        _cpu: &mut crate::cpu::CpuState,
                        mem: &mut GuestMemory|
          -> Result<u64, ExitReason> {
        let addr = args.get(0, mem).map_err(ExitReason::MemoryFault)?;
        let _attr = args.get(1, mem).map_err(ExitReason::MemoryFault)?;
        if addr != 0 && !mem.release_xmem_allocation(addr) {
            eprintln!("[CLXIV] XMemFree untracked ptr={addr:#x} ignored");
        }
        Ok(0)
    };
    registry.register("xmem.dll", "XMemFree", handler);
    registry.set_status("xmem.dll", "XMemFree", ServiceStatus::Partial);

    // Probe 220445 bounded XMem surface: partial/synthetic, no physical page backing,
    // no tools memory, no scatter-map semantics beyond explicit failure.
    let xmem_s = state.clone();
    registry.register_with_status(
        "xmem.dll",
        "XMemAllocDefault",
        ServiceStatus::Partial,
        move |args, _cpu, mem| {
            let size = args.get(0, mem).map_err(ExitReason::MemoryFault)? as usize;
            let attr = args.get(1, mem).map_err(ExitReason::MemoryFault)?;
            if size == 0 {
                return Ok(0);
            }
            let page_size = 4096usize;
            let Some(aligned_size) = size
                .checked_add(page_size - 1)
                .map(|r| r & !(page_size - 1))
                .filter(|&a| a != 0)
            else {
                return Ok(0);
            };
            let result = if std::env::var_os("XENORA_CLXVI_RESOURCE_ARENA").is_some_and(|v| v == "1") {
                let usage = mem.usage();

                let mapped = xmem_allocate(
                    mem,
                    &xmem_s.next_alloc_addr,
                    aligned_size,
                    attr,
                    true,
                );

                match mapped {
                    Ok(base) => {
                        eprintln!(
                            "[CLXVII] XMemAllocDefault mapped base={base:#x} size={aligned_size:#x} attr={attr:#x} usage_before={usage:?}"
                        );
                        base
                    }
                    Err(error) => {
                        eprintln!(
                            "[CLXVII] XMemAllocDefault failed size={aligned_size:#x} attr={attr:#x} usage={usage:?} error={error:?}"
                        );
                        0
                    }
                }
            } else {
                xmem_allocate(mem, &xmem_s.next_alloc_addr, aligned_size, attr, false)
                    .unwrap_or(0)
            };
            crate::memory::trace_large_guest_allocation(
                "xmem-alloc-default",
                aligned_size as u64,
                xmem_caller_pc(args, mem),
                result,
            );
            Ok(result)
        },
    );
    let xmem_s = state.clone();
    registry.register_with_status(
        "xmem.dll",
        "XMemFreeDefault",
        ServiceStatus::Partial,
        move |args, _cpu, mem| {
            let addr = args.get(0, mem).map_err(ExitReason::MemoryFault)?;
            let _attr = args.get(1, mem).map_err(ExitReason::MemoryFault)?;
            // Freeing null is a no-op, as in the reference model, and so is
            // any pointer this service did not allocate (foreign, interior
            // or already released): the void result has no failure channel
            // and the guest allocator dispatch must not be trapped.
            if addr != 0 && !mem.release_xmem_allocation(addr) {
                eprintln!("[CLXIV] XMemFreeDefault untracked ptr={addr:#x} ignored");
            }
            let _ = &xmem_s;
            Ok(0)
        },
    );
    phoenix_clxiv_xmem::register(registry, &state);
    d3d12_device::clxvi_register_arena(registry, &state, &d3d_objects);
    registry.register_with_status(
        "xmem.dll",
        "XMemIsToolsMemAvailable",
        ServiceStatus::Partial,
        |_args, _cpu, _mem| Ok(0),
    );
    // Series X title-memory model (Victory `console::title_memory`):
    // 10 GiB GPU-optimal plus 3.5 GiB standard. Series S has one 7,776 MiB
    // range counted as standard, selected by `XENORA_CONSOLE=series-s`.
    // These are modelled guest-visible budgets, not host commitments: the
    // dense XMem arena stays bounded by the dynamic budget in budgets.rs.
    let console_profile = crate::console_profile::ConsoleProfile::from_env();
    let (xmem_gpu_optimal, xmem_standard) = console_profile.title_memory_budgets();
    let reservation_size = console_profile.reservation_size();
    // Cumulative title-to-system transfer, shared only by the working-set
    // and transfer handlers of this registration. Per-registration (not
    // process-static) so independent registries in one host process do not
    // spend each other's budget.
    let xmem_transferred = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let xmem_transferred_stats = Arc::clone(&xmem_transferred);
    registry.register_with_status(
        "xmem.dll",
        "XMemGetWorkingSetStatistics",
        ServiceStatus::Partial,
        move |args, _cpu, mem| {
            // Xbox ABI: RCX = WorkingSetFlags, RDX = output pointer to the
            // 80-byte XMEM_WORKING_SET_STATISTICS. All fields are filled
            // whatever the flags ask for (Victory's shortcut). No tools
            // partition is modelled, GPU-optimal use is not split by
            // bandwidth class, and stack/physical-page/kernel-pool fields
            // have no Xenora counter, so those read zero.
            let out = args.rdx;
            if out == 0 {
                return Ok(0);
            }
            // Validate the complete span before writing any field: a
            // pointer near the top of the address space must fault instead
            // of wrapping host pointer arithmetic.
            mem.validate_access(out, 0x50, "write")
                .map_err(ExitReason::MemoryFault)?;
            let (private, xmem) = mem.xmem_working_set_bytes();
            let transferred = xmem_transferred_stats.load(Ordering::SeqCst);
            let title_limit = (xmem_gpu_optimal + xmem_standard).saturating_sub(transferred);
            let title_used = private.saturating_add(xmem);
            let field = |offset: u64| -> Result<u64, ExitReason> {
                out.checked_add(offset)
                    .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))
            };
            mem.write_u64(field(0x00)?, title_limit)
                .map_err(ExitReason::MemoryFault)?;
            mem.write_u64(field(0x08)?, title_used)
                .map_err(ExitReason::MemoryFault)?;
            mem.write_u64(field(0x10)?, 0)
                .map_err(ExitReason::MemoryFault)?;
            mem.write_u64(field(0x18)?, 0)
                .map_err(ExitReason::MemoryFault)?;
            mem.write_u32(field(0x20)?, 0)
                .map_err(ExitReason::MemoryFault)?;
            mem.write_u32(field(0x24)?, 0)
                .map_err(ExitReason::MemoryFault)?;
            mem.write_u64(field(0x28)?, xmem_gpu_optimal)
                .map_err(ExitReason::MemoryFault)?;
            mem.write_u64(field(0x30)?, 0)
                .map_err(ExitReason::MemoryFault)?;
            mem.write_u64(field(0x38)?, 0)
                .map_err(ExitReason::MemoryFault)?;
            mem.write_u64(field(0x40)?, 0)
                .map_err(ExitReason::MemoryFault)?;
            mem.write_u32(field(0x48)?, 0)
                .map_err(ExitReason::MemoryFault)?;
            mem.write_u32(field(0x4c)?, 0)
                .map_err(ExitReason::MemoryFault)?;
            Ok(1)
        },
    );
    // CXIV: guest-owned physical-page descriptors, always registered
    // (the reference model admits the plain and TileHeap flag shapes
    // unconditionally; allocation failure zeroes the in/out count).
    {
        let s = state.clone();
        registry.register_with_status(
            "xmem.dll",
            "XMemAllocatePhysicalPages",
            ServiceStatus::Partial,
            move |a, c, m| match m.cxiv_allocate_pages(a.rcx, a.rdx, a.r8) {
                Ok(n) => {
                    eprintln!(
                        "[phoenix-cxiv] allocate flags={:#x} pages={} bytes={}",
                        a.rcx,
                        n,
                        n * 65536
                    );
                    Ok(1)
                }
                Err(e) => {
                    eprintln!(
                        "[phoenix-cxiv] allocate rejected flags={:#x} error={}",
                        a.rcx, e
                    );
                    let _ = m.write_u64(a.rdx, 0);
                    s.fail(c.gs_base, e, 0)
                }
            },
        );
        let s = state.clone();
        registry.register_with_status(
            "xmem.dll",
            "XMemFreePhysicalPages",
            ServiceStatus::Partial,
            move |a, c, m| match m.cxiv_free_pages(a.rcx, a.rdx) {
                Ok(()) => {
                    eprintln!("[phoenix-cxiv] free pages={}", a.rcx);
                    Ok(1)
                }
                Err(e) => s.fail(c.gs_base, e, 0),
            },
        );
    }
    {
        let s = state.clone();
        registry.register_with_status("xmem.dll", "XMemMapPhysicalPages", ServiceStatus::Partial,
            move |a, c, m| {
                // Observed three-argument ABI: destination, 64 KiB page count,
                // PFN array. R9 is not used by this call contract.
                match m.cxxvii_map_physical_pages(a.rcx, a.rdx, a.r8) {
                    Ok(base) => {
                        let (logical, resident) = m.wave50_xmem_usage();
                        eprintln!("[phoenix-cxxvii] mapped base={:#x} pages={} bytes={} logical={} resident={}",
                            base, a.rdx, a.rdx * 65536, logical, resident);
                        Ok(base)
                    }
                    Err(e) => {
                        eprintln!("[phoenix-cxxvii] map rejected base={:#x} pages={} array={:#x} error={}",
                            a.rcx, a.rdx, a.r8, e);
                        s.fail(c.gs_base, e, 0)
                    }
                }
            });
    }
    {
        let shared = state.clone();

        registry.register_with_status(
            "xmem.dll",
            "XMemMapPhysicalPagesScatter",
            ServiceStatus::Partial,
            move |a, c, m| {
                // Always registered, like the other physical-page calls:
                // failures report FALSE (0) with a named last error, never
                // a trap. A zero count succeeds even with null arrays
                // (reference-model shape); a null address array with a
                // nonzero count fails. Unmap entries (null pages array or
                // a zero token) remain unsupported by the memory layer and
                // also report FALSE through the shared failure path below.
                if a.rdx == 0 {
                    return Ok(1);
                }
                if a.rcx == 0 {
                    return shared.fail(c.gs_base, ERROR_INVALID_PARAMETER, 0);
                }

                eprintln!(
                    "[XMEM-SCATTER] addresses={:#x} count={} pages={:#x}",
                    a.rcx, a.rdx, a.r8
                );

                match m.phoenix_scatter_map(a.rcx, a.rdx, a.r8) {
                    Ok(()) => Ok(1),
                    Err(error) => {
                        eprintln!("[XMEM-SCATTER] rejected error={error}");
                        shared.fail(c.gs_base, error, 0)
                    }
                }
            },
        );
    }

    {
        // BOOL XMemTransferMemory(kind, size). Victory accepts kind 0
        // (title -> system); ScarlettVI's dumpbin-verified title caller
        // uses kind 1 for the same direction, so both move memory here.
        // Other kinds name tools/other partitions, which a retail-style
        // guest has none of. Success is BOOL TRUE (1): title callers test
        // the result as a BOOL, so an S_OK-shaped 0 would read as failure.
        // Invalid shapes return FALSE with a named last error instead of
        // faulting the guest.
        let xmem_transferred_move = Arc::clone(&xmem_transferred);
        let s = state.clone();
        registry.register_with_status(
            "xmem.dll",
            "XMemTransferMemory",
            ServiceStatus::Partial,
            move |args, cpu, _mem| {
                let kind = args.rcx as u32;
                let size = args.rdx;
                if size == 0 {
                    return Ok(1);
                }
                // Sizes round up to 2 MiB pages. The cumulative transfer
                // is capped at the standard budget and is applied whole
                // or not at all, under one atomic update.
                let Some(rounded) = size.checked_next_multiple_of(2 * 1024 * 1024) else {
                    return s.fail(cpu.gs_base, 87, 0); // ERROR_INVALID_PARAMETER
                };
                if kind != 0 && kind != 1 {
                    return s.fail(cpu.gs_base, 87, 0); // ERROR_INVALID_PARAMETER
                }
                let moved = xmem_transferred_move
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |t| {
                        t.checked_add(rounded).filter(|&t| t <= xmem_standard)
                    })
                    .is_ok();
                if moved {
                    Ok(1)
                } else {
                    s.fail(cpu.gs_base, 8, 0) // ERROR_NOT_ENOUGH_MEMORY
                }
            },
        );
    }

    registry.register_with_status(
        "xmem.dll",
        "XMemVirtualAlloc",
        ServiceStatus::Partial,
        move |a, _, m| {
            // The fifth argument (protection) rides on the guest stack. If
            // it cannot be read, this allocation has failed: answer null,
            // which the guest checks and falls back on, instead of faulting
            // the allocating thread.
            let fifth = match a.get(4, m) {
                Ok(value) => value as u32,
                Err(error) => {
                    eprintln!(
                        "[xmem-alloc] unreadable fifth argument error={error:?}; returning null"
                    );
                    return Ok(0);
                }
            };
            eprintln!(
                "[xmem-alloc] addr={:#x} size={:#x} type={:#x} attr={:#x} protect={:#x}",
                a.rcx, a.rdx, a.r8, a.r9, fifth
            );
            // Entry trace for the capped large-allocation log: the
            // branch shapes below log their own outcomes and several
            // return early, so the result field stays 0 ("at entry")
            // here and the caller PC is the new information.
            crate::memory::trace_large_guest_allocation(
                "xmem-virtual-alloc-entry",
                a.rdx,
                xmem_caller_pc(a, m),
                0,
            );

            if std::env::var_os("XENORA_CXXVI_PLACEHOLDERS").is_some()
                && a.r8 == 0x20406000 && a.r9 == 0x27
                && matches!(fifth, 0x1004 | 0x1404 | 0x8404 | 0x2404 | 0x2004)
            {
                let result = m.cxxvi_replace_placeholder(a.rcx, a.rdx, fifth);
                eprintln!("[phoenix-cxxvi] replace base={:#x} size={:#x} protect={:#x} result={:?}",
                    a.rcx, a.rdx, fifth, result);
                return Ok(result.unwrap_or(0));
            }
            if a.rcx != 0 {
                // Explicit-base forms: commit onto a placeholder/reserve
                // (reference-model admission, failure returns null rather
                // than trapping the guest thread).
                if fifth & 0x1000 != 0 {
                    if let Ok(base) = m.cxxvi_replace_placeholder(a.rcx, a.rdx, fifth) {
                        return Ok(base);
                    }
                    return Ok(m.wave101_commit_reserved_gpu_va(a.rcx).unwrap_or(0));
                }
                return Ok(0);
            }
            if let Some(result) = phoenix_cxvi_small_commit(
                m, a.rcx, a.rdx, a.r8, a.r9, fifth,
                std::env::var_os("XENORA_CXVI_SMALL_COMMIT").is_some(),
            ) {
                let (logical, resident) = m.wave50_xmem_usage();
                eprintln!(
                    "[phoenix-cxvi] small-commit size={:#x} result={:#x} logical={} resident={}",
                    a.rdx, result, logical, resident
                );
                return Ok(result);
            }
            if let Some(result) = phoenix_cxxv_noaccess_reserve(
                m, a.rcx, a.rdx, a.r8, a.r9, fifth,
                std::env::var_os("XENORA_CXXV_NOACCESS_RESERVE").is_some(),
            ) {
                let (logical, resident) = m.wave50_xmem_usage();
                eprintln!(
                    "[phoenix-cxxv] noaccess-reserve size={:#x} result={:#x} logical={} resident={}",
                    a.rdx, result, logical, resident
                );
                return Ok(result);
            }

            // CLXXXV: attributed physical-memory reservation.
            if let Some(result) = phoenix_clxxxv_reserve(
                m,
                a.rcx,
                a.rdx,
                a.r8,
                a.r9,
                fifth,
                std::env::var_os(
                    "XENORA_CLXXXV_PHYSICAL_RESERVE"
                ).is_some_and(|v| v == "1").then_some(reservation_size),
            ) {
                let (logical, resident) =
                    m.wave50_xmem_usage();

                eprintln!(
                    "[CLXXXV] physical reserve size={:#x} base={result:#x} attributes={:#x} protection={fifth:#x} logical={logical} resident={resident}",
                    a.rdx,
                    a.r9,
                );

                return Ok(result);
            }

            match (a.r8 as u32, a.r9 as u32, fifth) {
                (0x20402000, 0x21, 4) | (0x20402000, 3, 0x801) => {
                    Ok(m.wave48_reserve_gpu_va(0, a.rdx).unwrap_or(0))
                }
                (0x20003000, 0x183, 0x22004)
                | (0x20003000, 0x283, 0x2404)
                | (0x20003000, 0x283, 0x2004)
                | (0x20403000, 0x181, 4) => {
                    // Wave 52: the last tuple is a bounded reserve+commit
                    // software compatibility mode. All three use the same
                    // demand-backed allocator, alignment, logical budget and
                    // resident-payload accounting. Native page attributes,
                    // cache behavior and GPU visibility are not modeled.
                    let result = m.wave49_commit_gpu_va(a.rdx).unwrap_or(0);
                    if std::env::var_os("XENORA_MEMORY_TRACE").is_some() {
                        let (logical, resident) = m.wave50_xmem_usage();
                        eprintln!(
                            "[xmem-budget] result={:#x} logical_bytes={} resident_payload_bytes={}",
                            result, logical, resident
                        );
                    }
                    Ok(result)
                }
                _ => {
                    // Generic admission for shapes outside the exact
                    // tuples above (reference-model classes): failures
                    // return null, never a trap.
                    if a.rdx == 0 {
                        return Ok(0);
                    }
                    let kind = a.r8 as u32;
                    let commit = fifth & 0x1000 != 0;
                    let placeholder = kind & 0x2040_0000 == 0x2040_0000 && !commit;
                    if placeholder {
                        return Ok(m.cxxvi_reserve_placeholder(a.rdx).unwrap_or(0));
                    }
                    if a.r9 & 4 != 0 {
                        // 32-bit addressing class: place below 4 GiB.
                        let align = if kind & 0x2000_0000 != 0 { 2 << 20 } else { 65536 };
                        if commit {
                            return Ok(m
                                .find_free_span(a.rdx, 0x10000, 0x1_0000_0000, align)
                                .and_then(|base| {
                                    m.map_xmem_allocation(
                                        base,
                                        a.rdx as usize,
                                        crate::memory::MemoryPermissions::READ_WRITE,
                                    )
                                })
                                .unwrap_or(0));
                        }
                        return Ok(m.cxxvi_reserve_placeholder(a.rdx).unwrap_or(0));
                    }
                    if commit {
                        let Some(size) = a.rdx.checked_next_multiple_of(65536) else {
                            return Ok(0);
                        };
                        Ok(m.wave49_commit_gpu_va(size).unwrap_or(0))
                    } else {
                        Ok(m.wave48_reserve_gpu_va(0, a.rdx).unwrap_or(0))
                    }
                }
            }
        },
    );

    // XMemVirtualQuery(process, address, out): 0x40-byte console query
    // record — the 48-byte MBI layout plus flags (GRAPHICS=3 iff the page
    // is MEM_COMMIT, else 0) and zero tag fields. Unknown addresses
    // return FALSE (0), matching the reference model.
    registry.register_with_status(
        "xmem.dll",
        "XMemVirtualQuery",
        ServiceStatus::Partial,
        |a, _, m| {
            let out = a.r8;
            if out == 0 {
                return Ok(0);
            }
            m.validate_access(out, 0x40, "write")
                .map_err(ExitReason::MemoryFault)?;
            let Some(region) = m.query_memory(a.rdx) else {
                return Ok(0);
            };
            let mut bytes = [0u8; 0x40];
            bytes[0..8].copy_from_slice(&region.base.to_le_bytes());
            bytes[8..16].copy_from_slice(&region.allocation_base.to_le_bytes());
            bytes[16..20].copy_from_slice(&region.allocation_protect.to_le_bytes());
            bytes[24..32].copy_from_slice(&region.region_size.to_le_bytes());
            bytes[32..36].copy_from_slice(&region.state.to_le_bytes());
            bytes[36..40].copy_from_slice(&region.protect.to_le_bytes());
            bytes[40..44].copy_from_slice(&region.kind.to_le_bytes());
            // flags @0x30: GRAPHICS (3) iff MEM_COMMIT, else 0; tag fields zero.
            bytes[0x30..0x38]
                .copy_from_slice(&(if region.state == 0x1000 { 3u64 } else { 0u64 }).to_le_bytes());
            m.write_bytes(out, &bytes)
                .map_err(ExitReason::MemoryFault)?;
            Ok(1)
        },
    );

    if !registry.is_image_provider("xenora_fixture.dll") {
        // 10. Synthetic Test Graphics Device Creation (xenora_fixture.dll)
        // Prototype graphics device creation for original integration fixtures.
        // In guest ABI: ppDevice is Arg 3 (R9). Writes generation-checked device handle.
        let s_gfx = state.graphics.clone();
        let handler = move |args: &crate::imports::Win64Args,
                            _cpu: &mut crate::cpu::CpuState,
                            mem: &mut GuestMemory|
              -> Result<u64, ExitReason> {
            let pp_device = args.get(3, mem).map_err(ExitReason::MemoryFault)?;
            if pp_device == 0 {
                return Ok(HResult::from_win32(ERROR_INVALID_PARAMETER).guest_return());
            }
            let mut gfx = s_gfx
                .lock()
                .map_err(|_| ExitReason::MemoryFault(crate::memory::MemoryError::Overflow))?;
            match gfx.create_device() {
                Ok(handle) => {
                    mem.write_u64(pp_device, handle.to_u64())
                        .map_err(ExitReason::MemoryFault)?;
                    Ok(HResult::OK.guest_return())
                }
                Err(_) => Ok(HResult::FAIL.guest_return()),
            }
        };
        registry.register("xenora_fixture.dll", "CreateGraphicsDevice", handler);
        registry.set_status(
            "xenora_fixture.dll",
            "CreateGraphicsDevice",
            ServiceStatus::Implemented,
        );

        // 11. Synthetic Test Command Submission & Presentation (xenora_fixture.dll)
        // Prototype graphics submission service:
        // Arg 0 (RCX): Guest address of vertex buffer (12 x f32 coordinates)
        // Arg 1 (RDX): Clear color packed as RGBA u32 or pointer to 4 floats
        // Arg 2 (R8): Viewport dimensions (width in lower 32 bits, height in upper 32 bits)
        // Arg 3 (R9): Optional guest output pointer for readback status or frame index
        let s_gfx = state.graphics.clone();
        let handler = move |args: &crate::imports::Win64Args,
                            _cpu: &mut crate::cpu::CpuState,
                            mem: &mut GuestMemory|
              -> Result<u64, ExitReason> {
            let vtx_addr = args.get(0, mem).map_err(ExitReason::MemoryFault)?;
            if vtx_addr == 0 {
                return Ok(HResult::from_win32(ERROR_INVALID_PARAMETER).guest_return());
            }
            let clear_raw = args.get(1, mem).map_err(ExitReason::MemoryFault)? as u32;
            let clear_color = [
                (clear_raw & 0xFF) as u8,
                ((clear_raw >> 8) & 0xFF) as u8,
                ((clear_raw >> 16) & 0xFF) as u8,
                ((clear_raw >> 24) & 0xFF) as u8,
            ];
            let dims_raw = args.get(2, mem).map_err(ExitReason::MemoryFault)?;
            let width = (dims_raw as u32) as usize;
            let height = ((dims_raw >> 32) as u32) as usize;
            let (vp_w, vp_h) = if width > 0 && height > 0 {
                (width, height)
            } else {
                (4, 3)
            };

            let mut gfx = s_gfx
                .lock()
                .map_err(|_| ExitReason::MemoryFault(crate::memory::MemoryError::Overflow))?;

            // Build and execute guest command list through GraphicsContext
            let dev = gfx
                .create_device()
                .map_err(|_| ExitReason::MemoryFault(crate::memory::MemoryError::Overflow))?;
            let queue = gfx
                .create_command_queue(dev, crate::graphics::CommandListType::Direct)
                .map_err(|_| ExitReason::MemoryFault(crate::memory::MemoryError::Overflow))?;
            let alloc = gfx
                .create_command_allocator(dev, crate::graphics::CommandListType::Direct)
                .map_err(|_| ExitReason::MemoryFault(crate::memory::MemoryError::Overflow))?;
            let list = gfx
                .create_command_list(dev, alloc, crate::graphics::CommandListType::Direct)
                .map_err(|_| ExitReason::MemoryFault(crate::memory::MemoryError::Overflow))?;

            let vb_desc = crate::graphics::ResourceDesc {
                dimension: crate::graphics::ResourceDimension::Buffer,
                width: 48,
                height: 1,
                depth_or_array_size: 1,
                mip_levels: 1,
                format_rgba8: false,
            };
            let vb = gfx
                .create_committed_resource(
                    dev,
                    vb_desc,
                    crate::graphics::ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
                    Some(vtx_addr),
                )
                .map_err(|_| ExitReason::MemoryFault(crate::memory::MemoryError::Overflow))?;

            gfx.cmd_set_viewport(list, vp_w, vp_h)
                .map_err(|_| ExitReason::MemoryFault(crate::memory::MemoryError::Overflow))?;
            gfx.cmd_set_render_targets(list, None, clear_color)
                .map_err(|_| ExitReason::MemoryFault(crate::memory::MemoryError::Overflow))?;
            gfx.cmd_set_vertex_buffer(list, vb, 0, 16)
                .map_err(|_| ExitReason::MemoryFault(crate::memory::MemoryError::Overflow))?;
            gfx.cmd_draw_instanced(list, 3, 1, 0, 0)
                .map_err(|_| ExitReason::MemoryFault(crate::memory::MemoryError::Overflow))?;
            gfx.close_command_list(list)
                .map_err(|_| ExitReason::MemoryFault(crate::memory::MemoryError::Overflow))?;

            let outcome = gfx.execute_command_list(queue, list, mem).map_err(|e| {
                ExitReason::IllegalInstruction(match e {
                    crate::graphics::GraphicsError::NativeMetalRequired => 0xFE,
                    _ => 0xFF,
                })
            })?;

            let pp_out = args.get(3, mem).map_err(ExitReason::MemoryFault)?;
            if pp_out != 0 {
                mem.write_u64(pp_out, outcome.pixels.len() as u64)
                    .map_err(ExitReason::MemoryFault)?;
            }

            Ok(HResult::OK.guest_return())
        };
        registry.register("xenora_fixture.dll", "SubmitGuestDraw", handler);
        registry.set_status(
            "xenora_fixture.dll",
            "SubmitGuestDraw",
            ServiceStatus::Implemented,
        );
    }
    winsock::register(registry, &state);
    winhttp::register(registry, &state);
    http_request::register(registry, &state);
    media_foundation::register(registry, &state);
    mf_attributes::register(registry, &state);
    gdk_queue::register(registry, &state);
    xasync::register(registry, &state);
    process::register(registry, &state);
    threadpool::register(registry, &state);
    // Last: the module catalog lists every service registered before it.
    wave87_register_api_sets(registry);
    wave87b_crt::register(registry);
    register_msvcp_win_aliases(registry);

    // PHOENIX II: Wave 110 API-set recovery
    registry.alias(
        "api-ms-win-core-com-l1-1-0.dll",
        "combase.dll",
        "CoWaitForMultipleHandles",
    );
    registry.alias(
        "api-ms-win-core-winrt-error-l1-1-0.dll",
        "combase.dll",
        "RoTransformError",
    );
    registry.alias(
        "api-ms-win-core-winrt-error-l1-1-0.dll",
        "combase.dll",
        "RoOriginateError",
    );
    registry.alias(
        "api-ms-win-core-winrt-error-l1-1-0.dll",
        "combase.dll",
        "SetRestrictedErrorInfo",
    );
    registry.alias(
        "api-ms-win-core-winrt-error-l1-1-0.dll",
        "combase.dll",
        "GetRestrictedErrorInfo",
    );
    registry.alias(
        "api-ms-win-core-winrt-error-l1-1-0.dll",
        "combase.dll",
        "RoOriginateErrorW",
    );
    registry.alias(
        "api-ms-win-core-winrt-error-l1-1-1.dll",
        "combase.dll",
        "RoGetMatchingRestrictedErrorInfo",
    );
    registry.alias(
        "api-ms-win-core-winrt-error-l1-1-1.dll",
        "combase.dll",
        "IsErrorPropagationEnabled",
    );
    registry.alias(
        "api-ms-win-core-winrt-error-l1-1-1.dll",
        "combase.dll",
        "RoReportFailedDelegate",
    );
    registry.alias(
        "api-ms-win-eventing-provider-l1-1-0.dll",
        "advapi32.dll",
        "EventUnregister",
    );
    registry.alias(
        "api-ms-win-eventing-provider-l1-1-0.dll",
        "advapi32.dll",
        "EventSetInformation",
    );
    registry.alias(
        "api-ms-win-eventing-provider-l1-1-0.dll",
        "advapi32.dll",
        "EventWriteTransfer",
    );
    registry.alias(
        "api-ms-win-eventing-provider-l1-1-0.dll",
        "advapi32.dll",
        "EventRegister",
    );
    registry.alias(
        "api-ms-win-eventing-provider-l1-1-0.dll",
        "advapi32.dll",
        "EventActivityIdControl",
    );
    registry.alias(
        "api-ms-win-core-winrt-l1-1-0.dll",
        "combase.dll",
        "RoActivateInstance",
    );
    registry.alias(
        "api-ms-win-core-winrt-l1-1-0.dll",
        "combase.dll",
        "RoGetActivationFactory",
    );
    registry.alias(
        "api-ms-win-core-winrt-robuffer-l1-1-0.dll",
        "wintypes.dll",
        "RoGetBufferMarshaler",
    );

    // PHOENIX II: Wave 111 OLE ordinal recovery
    registry
        .try_ordinal_alias("oleaut32.dll", "SysAllocString", 2)
        .expect("OLE ordinal 2");
    registry
        .try_ordinal_alias("oleaut32.dll", "SysAllocStringLen", 4)
        .expect("OLE ordinal 4");
    registry
        .try_ordinal_alias("oleaut32.dll", "SysFreeString", 6)
        .expect("OLE ordinal 6");
    registry
        .try_ordinal_alias("oleaut32.dll", "SysStringLen", 7)
        .expect("OLE ordinal 7");
    registry
        .try_ordinal_alias("oleaut32.dll", "VariantInit", 8)
        .expect("OLE ordinal 8");
    registry
        .try_ordinal_alias("oleaut32.dll", "VariantClear", 9)
        .expect("OLE ordinal 9");
    // The title's Bink2Scarlett.dll imports XAudio2_9 by ordinal 1 only;
    // that ordinal is XAudio2Create in the XAudio2_9 export list.
    registry
        .try_ordinal_alias("xaudio2_9.dll", "XAudio2Create", 1)
        .expect("XAudio2 ordinal 1");
    // PHOENIX: Wave 113 bounded scalar SAFEARRAY support.
    com_fixture::register_standard_arrays(registry);
    #[cfg(feature = "native-xsd")]
    if std::env::var("XENORA_PUBLIC_MSXML").as_deref() == Ok("1") {
        com_fixture::register_public_msxml(registry, &state);
    }

    for (ordinal, symbol) in [
        (19, "SafeArrayGetUBound"),
        (20, "SafeArrayGetLBound"),
        (25, "SafeArrayGetElement"),
        (26, "SafeArrayPutElement"),
        (411, "SafeArrayCreateVector"),
    ] {
        registry
            .try_ordinal_alias("oleaut32.dll", symbol, ordinal)
            .expect("SAFEARRAY ordinal");
    }

    // PHOENIX: Wave 114 private CRT batch A
    {
        const PRIVATE: &str = "api-ms-win-crt-private-l1-1-0.dll";

        registry.register_with_status(
            PRIVATE,
            "_o_toupper",
            ServiceStatus::Partial,
            |args, cpu, memory| crt_ctype::toupper(memory, cpu.gs_base, args.rcx),
        );

        registry.register_with_status(
            PRIVATE,
            "_o__stricmp",
            ServiceStatus::Partial,
            |args, _, memory| crt::crt_stricmp(memory, args.rcx, args.rdx, u64::MAX),
        );

        registry.register_with_status(
            PRIVATE,
            "_o__wcsnicmp",
            ServiceStatus::Partial,
            |args, _, memory| {
                if args.r8 > 1_048_576 {
                    return Err(ExitReason::IllegalInstruction(0xfe));
                }
                crt_wide::wcsnicmp(memory, args.rcx, args.rdx, args.r8)
            },
        );

        let private_random = crt_legacy::RandState::default();
        let private_state = Arc::clone(&state);

        registry.register_with_status(
            PRIVATE,
            "_o_rand",
            ServiceStatus::Partial,
            move |_, cpu, _| crt_legacy::rand_typed(&private_state, &private_random, cpu.gs_base),
        );
    }

    phoenix_private_crt::register(registry);

    // PHOENIX: Mega Batch 116-118
    crt::register_private_integer(registry);

    // Preserve the existing context-aware C++ EH dispatcher.
    for symbol in ["_CxxThrowException", "__CxxFrameHandler3"] {
        registry
            .try_alias(
                "api-ms-win-crt-private-l1-1-0.dll",
                "vcruntime140.dll",
                symbol,
            )
            .expect("private CRT exception binding");
    }

    registry
        .try_alias(
            "msvcp_win.dll",
            "msvcp140.dll",
            "?snextc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEAAHXZ",
        )
        .expect("MSVCP snextc");

    // ios_base::operator bool is equivalent to !fail().
    registry.register_with_status(
        "msvcp_win.dll",
        "??Bios_base@std@@QEBA_NXZ",
        ServiceStatus::Partial,
        |args, _, memory| {
            let failed = msvc_stl::ios_fail_typed(memory, args.rcx)?;

            Ok(u64::from(failed == 0))
        },
    );

    // PHOENIX: Batch 119-124
    phoenix_private_crt::register_batch(registry, &state);
    for symbol in [
        "__std_type_info_compare",
        "__std_terminate",
        "__std_type_info_destroy_list",
    ] {
        registry
            .try_alias(
                "api-ms-win-crt-private-l1-1-0.dll",
                "vcruntime140.dll",
                symbol,
            )
            .expect("private CRT exact VCRT export");
    }
    // PHOENIX: Batch 125-130
    crt_streams::register_phoenix_private_format(registry);
    crt_callbacks::register_phoenix_private_cleanup(registry);
    msvc_exception_data::register_phoenix_private_exception(registry);
    crt_arguments::register_phoenix_private_startup(registry, &state);
    // PHOENIX: Batch 131-136
    phoenix_private_crt::register_phoenix_multibyte(registry, &state);
    registry::register_phoenix_registry(registry, &state);
    registry.register_with_status(
        "msvcp_win.dll",
        "??0_Locinfo@std@@QEAA@PEBD@Z",
        ServiceStatus::Partial,
        |a, _, m| {
            if a.rcx == 0 || a.rdx == 0 {
                return Err(ExitReason::IllegalInstruction(0xfe));
            }
            m.validate_access(a.rcx, 64, "write")
                .map_err(ExitReason::MemoryFault)?;
            let first = m.read_u8(a.rdx).map_err(ExitReason::MemoryFault)?;
            if first != 0
                && (first != b'C'
                    || m.read_u8(a.rdx.checked_add(1).ok_or(ExitReason::MemoryFault(
                        crate::memory::MemoryError::Overflow,
                    ))?)
                    .map_err(ExitReason::MemoryFault)?
                        != 0)
            {
                return Err(ExitReason::IllegalInstruction(0xfe));
            }
            msvc_lockit::locinfo_ctor_typed(m, a.rcx, 0, a.rdx)
        },
    );
    let once_state = Arc::clone(&state);
    registry.register_callback_task(
        "msvcp_win.dll",
        "?_Execute_once@std@@YAHAEAUonce_flag@1@P6AHPEAX1PEAPEAX@Z1@Z",
        ServiceStatus::Partial,
        move |a, teb, m, scratch| {
            synch::init_once_execute_once(&once_state, m, teb, scratch, a.rcx, a.rdx, a.r8, 0)
        },
    );
    // PHOENIX: Batch 137-142
    msvc_locale::register_phoenix_collation(registry);
    msvc_ctype::register_phoenix_ctype(registry);
    files::register_phoenix_search(registry, &state);
    phoenix_private_crt::register_phoenix_new_handler(registry);
    {
        let st = Arc::clone(&state);
        registry.register_with_status(
            "api-ms-win-security-sddl-l1-1-0.dll",
            "ConvertSidToStringSidW",
            ServiceStatus::Partial,
            move |a, c, m| {
                if a.rcx == 0 || a.rdx == 0 {
                    return st.fail(c.gs_base, 87, 0);
                }
                let mut head = [0u8; 8];
                m.read_bytes(a.rcx, &mut head)
                    .map_err(ExitReason::MemoryFault)?;
                if head[0] != 1 || head[1] > 15 {
                    return st.fail(c.gs_base, 1337, 0);
                }
                let authority = head[2..8]
                    .iter()
                    .fold(0u64, |v, b| (v << 8) | u64::from(*b));
                let auth = if authority > u32::MAX as u64 {
                    format!("0x{authority:012x}")
                } else {
                    authority.to_string()
                };
                let mut text = format!("S-1-{auth}");
                for i in 0..u64::from(head[1]) {
                    let p = a.rcx.checked_add(8 + i * 4).ok_or(ExitReason::MemoryFault(
                        crate::memory::MemoryError::Overflow,
                    ))?;
                    let value = m.read_u32(p).map_err(ExitReason::MemoryFault)?;
                    text.push_str(&format!("-{value}"));
                }
                let mut bytes = Vec::new();
                for v in text.encode_utf16().chain([0]) {
                    bytes.extend(v.to_le_bytes());
                }
                m.validate_access(a.rdx, 8, "write")
                    .map_err(ExitReason::MemoryFault)?;
                let Ok(p) = m.map_heap_allocation(crate::memory::PROCESS_HEAP, bytes.len()) else {
                    return st.fail(c.gs_base, 8, 0);
                };
                if let Err(e) = m.write_bytes(p, &bytes).and_then(|_| m.write_u64(a.rdx, p)) {
                    m.release_heap_allocation(crate::memory::PROCESS_HEAP, p);
                    return Err(ExitReason::MemoryFault(e));
                }
                Ok(1)
            },
        );
        registry.register_with_status(
            "api-ms-win-shcore-unicodeansi-l1-1-0.dll",
            "SHUnicodeToAnsi",
            ServiceStatus::Partial,
            |a, _, m| {
                let cap = a.r8 as u32 as i32;
                if cap <= 0 || a.rcx == 0 || a.rdx == 0 {
                    return Ok(0);
                }
                if cap > 1_048_576 {
                    return Err(ExitReason::IllegalInstruction(0xfe));
                }
                let mut units = Vec::new();
                let mut ended = false;
                for i in 0..1_048_576u64 {
                    let p = a.rcx.checked_add(i * 2).ok_or(ExitReason::MemoryFault(
                        crate::memory::MemoryError::Overflow,
                    ))?;
                    let v = m.read_u16(p).map_err(ExitReason::MemoryFault)?;
                    if v == 0 {
                        ended = true;
                        break;
                    }
                    units.push(v);
                }
                if !ended {
                    return Err(ExitReason::IllegalInstruction(0xfe));
                }
                // Existing Xenora ACP is UTF-8; preserve complete scalar sequences.
                let text = String::from_utf16_lossy(&units);
                let mut n = text.len().min(cap as usize - 1);
                while !text.is_char_boundary(n) {
                    n -= 1;
                }
                let mut bytes = text.as_bytes()[..n].to_vec();
                bytes.push(0);
                m.write_bytes(a.rdx, &bytes)
                    .map_err(ExitReason::MemoryFault)?;
                Ok(bytes.len() as u64)
            },
        );
    }
    // PHOENIX: Batch 143-148
    phoenix_final_queries::register(registry, &state);
    advapi::register_phoenix_account_lookup(registry, &state);
    // PHOENIX: Batch 149-154
    phoenix_desktop_queries::register(registry);
    // PHOENIX: Batch 155-160
    phoenix_final_services::register(registry, &state);
    // PHOENIX: Batch 161-172 provider-backed desktop services.
    phoenix_provider_services::register(registry, &state);
    // PHOENIX: Batch 173-179
    phoenix_cert_wnf::register(registry, &state);
    modules::register(registry, &state);
    win32_compat_batch194::register(registry, &state);
    win32_compat_batch196::register(registry, &state);
    win32_compat_batch197::register(registry, &state);
    registry::register_batch197(registry, &state);
    win32_compat_batch198::register(registry, &state);
    win32_compat_batch199::register(registry, &state);
    win32_compat_batch200::register(registry, &state);
    phoenix_cert_wnf::register_stores200(registry, &state);
    events::register_named_event200(registry, &state);
    win32_compat_batch201::register(registry, &state);
    phoenix_cert_wnf::register_metadata201(registry, &state);
    win32_compat_batch202::register(registry, &state);
    com_ext::register_file_stream202(registry, &state);
    file_mapping::register_named_mapping203(registry, &state);
    win32_compat_batch204::register(registry, &state);
    eventing::register_batch199(registry, &state);
    crt_streams::register_batch199(registry);
    phoenix_cert_wnf::register_batch198(registry, &state);
    advapi::register_asym209(registry, &state);
    win32_compat_batch208::register(registry, &state);
    phoenix_cert_wnf::register_find208(registry, &state);
    win32_compat_batch212::register(registry, &state);
    win32_compat_batch213::register(registry, &state);
    win32_compat_batch210::register(registry, &state);
    // PHOENIX_PUBLIC_RTL_DISOWN: Application Verifier is not modeled.
    // Microsoft documents this notification as a no-op without Verifier.
    // Do not free, transfer, or modify any guest heap allocation here.
    if !registry.has_binding("ntdll.dll", "RtlDisownModuleHeapAllocation") {
        registry.register_with_status(
            "ntdll.dll",
            "RtlDisownModuleHeapAllocation",
            crate::imports::ServiceStatus::Partial,
            |_, _, _| Ok(0),
        );
    }
    modules::finalize_catalog214(registry);
}

// msvcp_win.dll is the Windows-shipped import name for the same documented
// MSVC STL ABI implemented by the existing msvcp140 services.  Alias only
// symbols with a concrete implementation; unsupported exports remain errors.
fn register_msvcp_win_aliases(registry: &mut ImportRegistry) {
    let symbols = [
        // PHOENIX: Wave 112 MSVCP recovery
        "?sgetc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEAAHXZ",
        "?sbumpc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEAAHXZ",
        "??1?$basic_streambuf@DU?$char_traits@D@std@@@std@@UEAA@XZ",
        "??0?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAA@XZ",
        "?uflow@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAHXZ",
        "?xsgetn@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAA_JPEAD_J@Z",
        "?xsputn@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAA_JPEBD_J@Z",
        "?_Xout_of_range@std@@YAXPEBD@Z",
        "?_Xinvalid_argument@std@@YAXPEBD@Z",
        "?_Xbad_function_call@std@@YAXXZ",
        "?_Xbad_alloc@std@@YAXXZ",
        "?_Throw_C_error@std@@YAXH@Z",
        "?_Xlength_error@std@@YAXPEBD@Z",
        "?_Getgloballocale@locale@std@@CAPEAV_Locimp@12@XZ",
        "?_Init@locale@std@@CAPEAV_Locimp@12@_N@Z",
        "??Bid@locale@std@@QEAA_KXZ",
        "?_Ipfx@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAA_N_N@Z",
        "?_Syserror_map@std@@YAPEBDH@Z",
        "?setstate@?$basic_ios@DU?$char_traits@D@std@@@std@@QEAAXH_N@Z",
        "??1?$basic_ios@DU?$char_traits@D@std@@@std@@UEAA@XZ",
        "?_Pninc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAAPEADXZ",
        "?gbump@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAAXH@Z",
        "?pptr@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEBAPEADXZ",
        "?gptr@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEBAPEADXZ",
        "??0?$basic_ios@DU?$char_traits@D@std@@@std@@IEAA@XZ",
        "??0?$basic_istream@DU?$char_traits@D@std@@@std@@QEAA@PEAV?$basic_streambuf@DU?$char_traits@D@std@@@1@_N@Z",
        "?_Incref@facet@locale@std@@UEAAXXZ",
        "?sync@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAHXZ",
        "?showmanyc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAA_JXZ",
        "?c_str@?$_Yarn@D@std@@QEBAPEBDXZ",
        "??1?$basic_istream@DU?$char_traits@D@std@@@std@@UEAA@XZ",
        "?_Lock@?$basic_streambuf@DU?$char_traits@D@std@@@std@@UEAAXXZ",
        "??1_Locinfo@std@@QEAA@XZ",
        "?_Unlock@?$basic_streambuf@DU?$char_traits@D@std@@@std@@UEAAXXZ",
        "?imbue@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAXAEBVlocale@2@@Z",
        "??1_Lockit@std@@QEAA@XZ",
        "??0_Lockit@std@@QEAA@H@Z",
        "_Cnd_broadcast",
        "_Cnd_wait",
        "_Cnd_destroy_in_situ",
        "_Cnd_init_in_situ",
        "_Mtx_unlock",
        "_Mtx_lock",
        "_Mtx_destroy_in_situ",
        "?_Decref@facet@locale@std@@UEAAPEAV_Facet_base@3@XZ",
        "_Mtx_init_in_situ",
        "?setbuf@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAPEAV12@PEAD_J@Z",
    ];
    for symbol in symbols {
        registry.alias("msvcp_win.dll", "msvcp140.dll", symbol);
    }
}

#[cfg(test)]
mod xmem_tests {
    use super::*;
    use crate::memory::GuestMemory;

    fn xmem_registry() -> ImportRegistry {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, state);
        registry
    }

    fn call_xmem(
        registry: &ImportRegistry,
        mem: &mut GuestMemory,
        symbol: &str,
        regs: [u64; 4],
    ) -> Result<u64, ExitReason> {
        use crate::cpu::{CpuState, Register};
        use crate::import_table::ImportName;
        use crate::imports::Win64Args;
        let mut cpu = CpuState::default();
        for (reg, val) in [Register::Rcx, Register::Rdx, Register::R8, Register::R9]
            .into_iter()
            .zip(regs)
        {
            cpu.set(reg, val);
        }
        let descriptor = registry
            .resolve("xmem.dll", &ImportName::Name(symbol.to_owned()))
            .unwrap_or_else(|| panic!("missing xmem export {symbol}"));
        (descriptor.handler)(&Win64Args::new(&cpu), &mut cpu, mem)
    }

    #[test]
    fn xmem_alignment_decodes_log2_bits_24_to_28_with_16_byte_floor() {
        assert_eq!(xmem_alignment(0), 16);
        assert_eq!(xmem_alignment(4 << 24), 16);
        assert_eq!(xmem_alignment(12 << 24), 4096);
        assert_eq!(xmem_alignment(16 << 24), 65_536);
        assert_eq!(xmem_alignment(21 << 24), 2 * 1024 * 1024);
        // Object-type, memory-type and 32-bit fields do not leak into
        // the alignment field.
        assert_eq!(xmem_alignment(0x123 | (7 << 29) | (1 << 33)), 16);
    }

    #[test]
    fn xmem_allocate_honours_alignment_and_32bit_constraints() {
        let mut mem = GuestMemory::new();
        let bump = std::sync::atomic::AtomicU64::new(0x2_0000_0000);
        // Default alignment keeps the sequential bump placement.
        let first = xmem_allocate(&mut mem, &bump, 0x1000, 0, false).unwrap();
        assert_eq!(first, 0x2_0000_0000);
        // Alignment above a page goes through the aligned arena search
        // and is not satisfied by the next bump address.
        let aligned = xmem_allocate(&mut mem, &bump, 0x1000, 16 << 24, false).unwrap();
        assert_eq!(aligned % 65_536, 0);
        assert_ne!(aligned, 0x2_0000_1000);
        // The 32-bit attribute keeps the block below 4 GiB.
        let low = xmem_allocate(&mut mem, &bump, 0x1000, 1 << 33, false).unwrap();
        assert!(low >= 0x1_0000 && low < 0x1_0000_0000, "{low:#x}");
        assert_eq!(
            mem.xmem_working_set_bytes(),
            (0, 0x3000),
            "all three placements are XMem-owned exactly once"
        );
    }

    #[test]
    fn xmem_free_null_is_a_noop_not_a_trap() {
        let registry = xmem_registry();
        let mut mem = GuestMemory::new();
        // The reference `XMemFreeDefault` returns immediately on a null
        // pointer; the guest-visible result is the void success value.
        assert_eq!(
            call_xmem(&registry, &mut mem, "XMemFree", [0, 0, 0, 0]).unwrap(),
            0
        );
        assert_eq!(
            call_xmem(&registry, &mut mem, "XMemFreeDefault", [0, 0, 0, 0]).unwrap(),
            0
        );
    }

    #[test]
    fn xmem_alloc_failure_shapes_return_null_not_a_trap() {
        let registry = xmem_registry();
        let mut mem = GuestMemory::new();
        // Size zero, overflowing and plainly unaffordable sizes, and the
        // maximum attribute alignment all answer null: the guest allocator
        // dispatch checks for null and falls back, so none of these may
        // fault the allocating thread.
        for symbol in ["XMemAlloc", "XMemAllocDefault"] {
            for [size, attr] in [
                [0, 0],
                [u64::MAX, 0],
                [u64::MAX - 100, 0],
                [1 << 62, 0],
                [0x1000, 31 << 24],
                [0x1000, (31 << 24) | (1 << 33)],
            ] {
                let result = call_xmem(&registry, &mut mem, symbol, [size, attr, 0, 0])
                    .unwrap_or_else(|e| {
                        panic!("{symbol} size={size:#x} attr={attr:#x} trapped: {e:?}")
                    });
                assert!(
                    result == 0 || result % (1u64 << ((attr >> 24) & 0x1f).max(4)) == 0,
                    "{symbol} size={size:#x} attr={attr:#x} returned unaligned {result:#x}"
                );
                if size == 0 || size >= (1 << 62) {
                    assert_eq!(
                        result, 0,
                        "{symbol} size={size:#x} must fail closed as null"
                    );
                }
            }
        }
    }

    #[test]
    fn xmem_free_foreign_interior_and_repeat_are_void_noops_not_traps() {
        let registry = xmem_registry();
        let mut mem = GuestMemory::new();
        let base = call_xmem(&registry, &mut mem, "XMemAlloc", [0x1000, 0, 0, 0]).unwrap();
        assert_ne!(base, 0);
        // Exact-base release still works.
        assert_eq!(
            call_xmem(&registry, &mut mem, "XMemFree", [base, 0, 0, 0]).unwrap(),
            0
        );
        // A repeat free, a foreign pointer and an interior pointer are
        // tolerated void no-ops for both entry points: the guest default
        // allocator dispatch can present all three during init/teardown
        // and has no error channel to fall back on.
        for symbol in ["XMemFree", "XMemFreeDefault"] {
            for addr in [base, 0xdead_0000, base + 0x100] {
                assert_eq!(
                    call_xmem(&registry, &mut mem, symbol, [addr, 0, 0, 0]).unwrap(),
                    0,
                    "{symbol} free of {addr:#x}"
                );
            }
        }
    }

    #[test]
    fn xmem_virtual_alloc_unreadable_fifth_argument_returns_null() {
        let registry = xmem_registry();
        let mut mem = GuestMemory::new();
        // call_xmem leaves rsp at 0, so the stack-borne fifth argument
        // (protection) is unreadable: the allocation fails as null rather
        // than faulting the allocating thread. A zero size answers null
        // through the same path once the argument is readable.
        assert_eq!(
            call_xmem(&registry, &mut mem, "XMemVirtualAlloc", [0, 0x1000, 0, 0]).unwrap(),
            0
        );
    }

    #[test]
    fn xmem_scatter_zero_count_succeeds_and_null_addresses_fail_false() {
        let registry = xmem_registry();
        let mut mem = GuestMemory::new();
        // Zero count succeeds even with both arrays null (reference shape),
        // without any opt-in environment gate trapping the guest.
        assert_eq!(
            call_xmem(
                &registry,
                &mut mem,
                "XMemMapPhysicalPagesScatter",
                [0, 0, 0, 0]
            )
            .unwrap(),
            1
        );
        // A null address array with a nonzero count reports FALSE (0)
        // through the last-error path, never a trap.
        assert_eq!(
            call_xmem(
                &registry,
                &mut mem,
                "XMemMapPhysicalPagesScatter",
                [0, 3, 0, 0]
            )
            .unwrap(),
            0
        );
    }

    #[test]
    fn xmem_working_set_and_transfer_report_modelled_figures() {
        let registry = xmem_registry();
        let mut mem = GuestMemory::new();
        let (gpu_optimal, standard) =
            crate::console_profile::ConsoleProfile::from_env().title_memory_budgets();
        // The output record lives in its own 100-byte XMem allocation,
        // page-rounded to one page: the only guest region, so the
        // reported title-used bytes are exactly that page.
        let out = call_xmem(&registry, &mut mem, "XMemAlloc", [100, 0, 0, 0]).unwrap();
        assert_ne!(out, 0);
        // A null output pointer reports FALSE (0), matching the reference.
        assert_eq!(
            call_xmem(
                &registry,
                &mut mem,
                "XMemGetWorkingSetStatistics",
                [0, 0, 0, 0]
            )
            .unwrap(),
            0
        );
        assert_eq!(
            call_xmem(
                &registry,
                &mut mem,
                "XMemGetWorkingSetStatistics",
                [0, out, 0, 0]
            )
            .unwrap(),
            1
        );
        assert_eq!(mem.read_u64(out).unwrap(), gpu_optimal + standard);
        assert_eq!(mem.read_u64(out + 8).unwrap(), 4096);
        assert_eq!(mem.read_u64(out + 0x28).unwrap(), gpu_optimal);
        // Sizes round up to 2 MiB pages; the title limit shrinks by the
        // rounded transfer, and the other transfer kinds report FALSE.
        assert_eq!(
            call_xmem(
                &registry,
                &mut mem,
                "XMemTransferMemory",
                [0, (2 << 20) - 1, 0, 0]
            )
            .unwrap(),
            1
        );
        assert_eq!(
            call_xmem(
                &registry,
                &mut mem,
                "XMemTransferMemory",
                [2, 1 << 20, 0, 0]
            )
            .unwrap(),
            0
        );
        assert_eq!(
            call_xmem(
                &registry,
                &mut mem,
                "XMemTransferMemory",
                [0, u64::MAX, 0, 0]
            )
            .unwrap(),
            0
        );
        assert_eq!(
            call_xmem(
                &registry,
                &mut mem,
                "XMemGetWorkingSetStatistics",
                [0, out, 0, 0]
            )
            .unwrap(),
            1
        );
        assert_eq!(
            mem.read_u64(out).unwrap(),
            gpu_optimal + standard - (2 << 20)
        );
    }
}

#[cfg(test)]
mod guest_keyboard_tests {
    use super::*;
    use crate::cpu::{CpuState, Register};
    use crate::import_table::ImportName;
    use crate::imports::Win64Args;
    use crate::memory::{GuestMemory, MemoryPermissions};

    fn state_with_pad(pad: Option<XInputControllerState>) -> Arc<ServicesState> {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        if let Some(pad) = pad {
            assert!(state.set_xinput_controller(0, Some(pad)));
        }
        state
    }

    fn call(registry: &ImportRegistry, memory: &mut GuestMemory, symbol: &str, arg: u64) -> u64 {
        let mut cpu = CpuState::default();
        cpu.set(Register::Rcx, arg);
        let descriptor = registry
            .resolve("user32.dll", &ImportName::Name(symbol.to_owned()))
            .unwrap();
        (descriptor.handler)(&Win64Args::new(&cpu), &mut cpu, memory).unwrap()
    }

    #[test]
    fn stand_in_keyboard_is_up_without_a_pad_or_while_input_is_disabled() {
        assert!(
            guest_keyboard_down(&state_with_pad(None))
                .iter()
                .all(|down| !down)
        );
        let state = state_with_pad(Some(XInputControllerState {
            buttons: 0x1000 | 0x0010,
            ..XInputControllerState::default()
        }));
        state.set_xinput_input_enabled(false);
        assert!(
            guest_keyboard_down(&state).iter().all(|down| !down),
            "XInputEnable(false) neutralizes the pad, so it neutralizes its stand-in keys"
        );
    }

    #[test]
    fn pad_snapshot_maps_to_the_documented_virtual_keys() {
        // START | A | DPAD_UP | LB, left trigger full, left stick past half.
        let state = state_with_pad(Some(XInputControllerState {
            buttons: 0x0010 | 0x1000 | 0x0001 | 0x0100,
            left_trigger: 255,
            left_x: 20000,
            ..XInputControllerState::default()
        }));
        let down = guest_keyboard_down(&state);
        for vk in [
            0x1Busize,
            0x09,
            0x0D,
            0x20,
            0x26,
            usize::from(b'Q'),
            usize::from(b'Z'),
            usize::from(b'D'),
        ] {
            assert!(down[vk], "virtual key {vk:#04x} reads down");
        }
        for vk in [
            0x08usize,
            usize::from(b'X'),
            usize::from(b'C'),
            usize::from(b'A'),
        ] {
            assert!(!down[vk], "virtual key {vk:#04x} reads up");
        }
    }

    #[test]
    fn async_key_state_reports_press_edges_once_and_keyboard_state_fills_the_array() {
        let state = state_with_pad(None);
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();

        // No pad connected: even the Start stand-in keys read up.
        assert_eq!(call(&registry, &mut memory, "GetAsyncKeyState", 0x0D), 0);
        assert_eq!(call(&registry, &mut memory, "GetKeyState", 0x1B), 0);

        // Press A + Start: Return and Escape are down, and the first async
        // read for each carries the pressed-since-last-call low bit.
        assert!(state.set_xinput_controller(
            0,
            Some(XInputControllerState {
                buttons: 0x1000 | 0x0010,
                ..XInputControllerState::default()
            })
        ));
        assert_eq!(
            call(&registry, &mut memory, "GetAsyncKeyState", 0x0D),
            0x8001
        );
        assert_eq!(
            call(&registry, &mut memory, "GetAsyncKeyState", 0x0D),
            0x8000
        );
        assert_eq!(
            call(&registry, &mut memory, "GetAsyncKeyState", 0x1B),
            0x8001
        );
        assert_eq!(call(&registry, &mut memory, "GetKeyState", 0x1B), 0x8000);
        assert_eq!(call(&registry, &mut memory, "GetAsyncKeyState", 0x58), 0);

        // The 256-byte array form: high bits only, at the virtual-key offsets.
        memory.write_bytes(0x1200, &[0xaa; 256]).unwrap();
        assert_eq!(call(&registry, &mut memory, "GetKeyboardState", 0x1200), 1);
        assert_eq!(memory.read_u8(0x1200 + 0x0D).unwrap(), 0x80);
        assert_eq!(memory.read_u8(0x1200 + 0x1B).unwrap(), 0x80);
        assert_eq!(memory.read_u8(0x1200 + 0x58).unwrap(), 0);
        assert_eq!(call(&registry, &mut memory, "GetKeyboardState", 0), 0);

        // Release: no key stays down and no stale edge is reported.
        assert!(state.set_xinput_controller(0, Some(XInputControllerState::default())));
        assert_eq!(call(&registry, &mut memory, "GetAsyncKeyState", 0x0D), 0);
        assert_eq!(call(&registry, &mut memory, "GetKeyboardState", 0x1200), 1);
        assert_eq!(memory.read_u8(0x1200 + 0x0D).unwrap(), 0);
    }
}
