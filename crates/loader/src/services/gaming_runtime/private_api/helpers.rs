/// One session's private runtime export surface.
pub struct PrivateRuntimeApi {
    inner: Arc<Mutex<Inner>>,
}

fn fault(error: MemoryError) -> ExitReason {
    ExitReason::MemoryFault(error)
}

fn trace(message: impl std::fmt::Display) {
    if std::env::var_os("XENORA_MODULE_TRACE").is_some() {
        eprintln!("[runtime-private] {message}");
    }
}

/// Per-call logging for the user-device slots 3/4/5 and the game-UI
/// player-picker slots 11-13, gated by `XENORA_XUSERDEV_LOG=1`.
///
/// The name deliberately avoids the `*_TRACE*` shape: the wr* watch
/// scripts unset every `*_TRACE*` variable before launching the guest,
/// which silently disabled earlier trace gates (the Bink audit could
/// not tell whether picker slot 4 was ever exercised in wr104 because
/// no per-slot line survived to the log); `_LOG` survives that strip.
/// The gate latches in an atomic on first use, so with the variable
/// unset each site costs one atomic load and changes no behaviour:
/// formatting and the only guest-memory reads (reading back a
/// handle/token the call itself just wrote) happen solely after the
/// gate and the line cap admit the line, and an unreadable readback
/// is reported as text instead of faulting the call. Entry and exit
/// lines claim separately against a per-process cap of
/// `XUSERDEV_LOG_MAX_LINES`; pointer arguments print as hex values.
const XUSERDEV_LOG_MAX_LINES: usize = 512;
/// 0 = unresolved, 1 = off, 2 = on.
static XUSERDEV_LOG_STATE: AtomicU8 = AtomicU8::new(0);
static XUSERDEV_LOG_LINES: AtomicUsize = AtomicUsize::new(0);

fn xuserdev_log_value(value: Option<&std::ffi::OsStr>) -> bool {
    value == Some(std::ffi::OsStr::new("1"))
}

fn xuserdev_log_enabled() -> bool {
    match XUSERDEV_LOG_STATE.load(Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => {
            let enabled = xuserdev_log_value(std::env::var_os("XENORA_XUSERDEV_LOG").as_deref());
            XUSERDEV_LOG_STATE.store(u8::from(enabled) + 1, Ordering::Relaxed);
            enabled
        }
    }
}

/// Claim one log line: the gate is open and the cap is not reached.
fn xuserdev_claim_line() -> bool {
    xuserdev_log_enabled()
        && XUSERDEV_LOG_LINES.fetch_add(1, Ordering::Relaxed) < XUSERDEV_LOG_MAX_LINES
}

fn xuserdev_emit(line: String) {
    eprintln!("{line}");
}

/// Bind-time discriminator for user-device slots 3-5 and game-UI slots
/// 11-13: one line per slot naming the serving path chosen at bind
/// (`local`, `aliased`, `alias-unlogged`, or `fallback`). Binding runs
/// unconditionally before guest execution on the synthetic-runtime
/// path, so on a gated run these lines prove the gate variable was
/// alive in the guest process and which path each slot took; their
/// presence with no following `phase=entry` line then isolates a
/// guest that never called the slot (as opposed to a dead gate or a
/// fallback whose callback never runs).
fn xuserdev_bind_line(class: &str, slot: u8, op: &str, path: &str) {
    if xuserdev_claim_line() {
        xuserdev_emit(format!(
            "[xuserdev] phase=bind class={class} slot={slot} op={op} path={path}"
        ));
    }
}

fn xuserdev_rc(result: &Result<u64, ExitReason>) -> String {
    match result {
        Ok(rc) => format!("{rc:#x}"),
        Err(reason) => format!("fault:{reason:?}"),
    }
}

fn xuserdev_opt_ptr(value: Option<u64>) -> String {
    value.map_or_else(|| "unreadable".to_owned(), |value| format!("{value:#x}"))
}

/// The token a register call just wrote through its out-pointer:
/// reported only on the `S_OK` answer the named handler returns after
/// storing the registration (`xuser::XUsers` registry membership
/// itself is not observable from this module).
fn xuserdev_written_token(
    memory: &GuestMemory,
    token_out: Option<u64>,
    result: &Result<u64, ExitReason>,
) -> String {
    if !matches!(result, Ok(0)) {
        return "none".to_owned();
    }
    match token_out {
        Some(0) | None => "none".to_owned(),
        Some(at) => memory
            .read_u64(at)
            .map_or_else(|_| "unreadable".to_owned(), |token| format!("{token:#x}")),
    }
}

/// Drop `this` exactly as dispatch's method shift does for an aliased
/// slot (`imports::method_arguments`, which is not exported): register
/// arguments shift left, the first stack argument is read into r9 only
/// when the handler takes a fifth argument (arity 4), other r9 values
/// are cleared, and rsp advances one slot.
fn xuserdev_shifted(
    args: &Win64Args,
    memory: &GuestMemory,
    arity: u8,
) -> Result<Win64Args, ExitReason> {
    let r9 = if arity >= 4 {
        args.get(4, memory).map_err(fault)?
    } else {
        0
    };
    Ok(Win64Args {
        rcx: args.rdx,
        rdx: args.r8,
        r8: args.r9,
        r9,
        rsp: args
            .rsp
            .checked_add(8)
            .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?,
    })
}

/// Register user-device slot 4 or 5 as a logging wrapper around the
/// named association handler, in place of `register_method_alias`:
/// the alias shares the handler closure directly, leaving no host code
/// of ours on the call to log the entry arguments or the issued token.
/// The wrapper preserves the alias contract exactly — the same
/// owned-object guard (`E_INVALIDARG` for a foreign object, before any
/// stack read, as dispatch checks the guard before shifting), the
/// same `xuserdev_shifted` argument shift, then the shared handler —
/// so the only observable difference is the gated log lines. Callers
/// keep the true alias for handlers dispatch treats specially
/// (context/data services), which these two plain handlers are not.
fn register_xuserdev_aliased_slot(
    registry: &mut ImportRegistry,
    name: &str,
    status: ServiceStatus,
    handler: ServiceHandler,
    shared: Arc<Mutex<Inner>>,
    slot: u8,
    arity: u8,
) {
    registry.register_with_status(USER_DEVICE_SLOTS, name, status, move |args, cpu, memory| {
        let entry = xuserdev_claim_line();
        let token_out = if entry && slot == 4 {
            args.get(4, memory).ok()
        } else {
            None
        };
        if entry {
            if slot == 4 {
                xuserdev_emit(format!(
                    "[xuserdev] phase=entry class=user-device slot=4 op=register path=aliased \
                         this={:#x} queue={:#x} context={:#x} callback={:#x} token_out={}",
                    args.rcx,
                    args.rdx,
                    args.r8,
                    args.r9,
                    xuserdev_opt_ptr(token_out)
                ));
            } else {
                xuserdev_emit(format!(
                    "[xuserdev] phase=entry class=user-device slot=5 op=unregister path=aliased \
                         this={:#x} token={:#x}",
                    args.rcx, args.rdx
                ));
            }
        }
        if !owned(&shared, args.rcx) {
            if xuserdev_claim_line() {
                xuserdev_emit(format!(
                    "[xuserdev] phase=exit class=user-device slot={slot} \
                         op={} path=aliased rc={E_INVALIDARG:#x} guard=rejected-object",
                    if slot == 4 { "register" } else { "unregister" }
                ));
            }
            return Ok(E_INVALIDARG);
        }
        let shifted = match xuserdev_shifted(args, memory, arity) {
            Ok(shifted) => shifted,
            Err(reason) => {
                if xuserdev_claim_line() {
                    xuserdev_emit(format!(
                        "[xuserdev] phase=exit class=user-device slot={slot} \
                             op={} path=aliased rc=fault:{reason:?}",
                        if slot == 4 { "register" } else { "unregister" }
                    ));
                }
                return Err(reason);
            }
        };
        let result = handler(&shifted, cpu, memory);
        if xuserdev_claim_line() {
            if slot == 4 {
                xuserdev_emit(format!(
                    "[xuserdev] phase=exit class=user-device slot=4 op=register path=aliased \
                         rc={} token={}",
                    xuserdev_rc(&result),
                    xuserdev_written_token(memory, token_out, &result)
                ));
            } else {
                xuserdev_emit(format!(
                    "[xuserdev] phase=exit class=user-device slot=5 op=unregister path=aliased \
                         rc={}",
                    xuserdev_rc(&result)
                ));
            }
        }
        result
    });
}

/// Whether an initialization rejection with this occurrence number (for one
/// exact argument set) earns a trace line: the first occurrence, then every
/// 1024th repeat, so a retry loop cannot flood the module trace.
fn init_rejection_sampled(occurrence: u64) -> bool {
    occurrence == 1 || occurrence % 1024 == 0
}

/// Two-digit hex byte list for a GUID, e.g. `[cb, 7d, 3b, 07, ...]`. This is
/// the searchable form the module trace has always used for class and
/// interface identities; keep it stable so captured runs stay greppable by
/// exact byte content.
fn format_guid_bytes(guid: &[u8; 16]) -> String {
    format!("{guid:02x?}")
}

/// Count one rejected `QueryApiImpl` probe and return its occurrence number
/// when this occurrence earns a trace line (the first for the exact pair,
/// then every 1024th, via the shared `init_rejection_sampled` predicate);
/// `None` when tracing is off or this repeat is sampled out.
fn query_probe_occurrence(
    inner: &Arc<Mutex<Inner>>,
    class: &[u8; 16],
    iid: &[u8; 16],
    outcome: u8,
) -> Option<u64> {
    if std::env::var_os("XENORA_MODULE_TRACE").is_none() {
        return None;
    }
    let occurrence = inner
        .lock()
        .expect("private runtime state")
        .record_query_probe(*class, *iid, outcome);
    init_rejection_sampled(occurrence).then_some(occurrence)
}

/// The readable projection of an Ex2 options payload: two u32 words at
/// offsets 0 and 4 and one u64 at offset 8. A word that cannot be read
/// (unmapped or overflowing address) is `None`, never substituted.
fn ex2_options_words(memory: &GuestMemory, at: u64) -> (Option<u32>, Option<u32>, Option<u64>) {
    (
        memory.read_u32(at).ok(),
        at.checked_add(4).and_then(|p| memory.read_u32(p).ok()),
        at.checked_add(8).and_then(|p| memory.read_u64(p).ok()),
    )
}

/// The one documented non-null Ex2 options shape: the default payload the
/// authored contract admits (`authored_dll_contract::request` reads exactly
/// these words: `1`, `0`, `0`). Anything else requests behaviour this
/// synthetic provider does not model and must not be silently ignored.
fn is_default_ex2_options(words: (Option<u32>, Option<u32>, Option<u64>)) -> bool {
    words == (Some(1), Some(0), Some(0))
}

fn format_options_words(words: (Option<u32>, Option<u32>, Option<u64>)) -> String {
    fn word(value: Option<u64>) -> String {
        value.map_or_else(|| "unreadable".to_owned(), |value| format!("{value:#x}"))
    }
    format!(
        "{},{},{}",
        word(words.0.map(u64::from)),
        word(words.1.map(u64::from)),
        word(words.2)
    )
}

fn read_guid(memory: &GuestMemory, at: u64) -> Result<[u8; 16], ExitReason> {
    let mut guid = [0; 16];
    memory.read_bytes(at, &mut guid).map_err(fault)?;
    Ok(guid)
}

fn reference_count(memory: &GuestMemory, object: u64) -> Result<u32, ExitReason> {
    memory.read_u32(object + 8).map_err(fault)
}

fn write_reference_count(
    memory: &mut GuestMemory,
    object: u64,
    refs: u32,
) -> Result<(), ExitReason> {
    memory.write_u32(object + 8, refs).map_err(fault)
}

fn owned(inner: &Arc<Mutex<Inner>>, object: u64) -> bool {
    class_of(inner, object).is_some()
}

/// Which served class an object belongs to, if this module allocated it.
fn class_of(inner: &Arc<Mutex<Inner>>, object: u64) -> Option<InterfaceClass> {
    let inner = inner.lock().expect("private runtime objects");
    if inner.objects.contains(&object) {
        Some(InterfaceClass::Threading)
    } else if inner.user_objects.contains(&object) {
        Some(InterfaceClass::User)
    } else if inner.storage_objects.contains(&object) {
        Some(InterfaceClass::Storage)
    } else if inner.package_objects.contains(&object) {
        Some(InterfaceClass::Package)
    } else if inner.networking_objects.contains(&object) {
        Some(InterfaceClass::Networking)
    } else if inner.display_objects.contains(&object) {
        Some(InterfaceClass::Display)
    } else if inner.speech_objects.contains(&object) {
        Some(InterfaceClass::Speech)
    } else if inner.system_objects.contains(&object) {
        Some(InterfaceClass::System)
    } else if inner.analytics_objects.contains(&object) {
        Some(InterfaceClass::Analytics)
    } else if inner.gameui_objects.contains(&object) {
        Some(InterfaceClass::GameUi)
    } else if inner.gamesave_objects.contains(&object) {
        Some(InterfaceClass::GameSave)
    } else if inner.store_objects.contains(&object) {
        Some(InterfaceClass::Store)
    } else if inner.game_title_objects.contains(&object) {
        Some(InterfaceClass::GameTitle)
    } else if inner.game_features_objects.contains(&object) {
        Some(InterfaceClass::GameFeatures)
    } else if inner.game_invites_objects.contains(&object) {
        Some(InterfaceClass::GameInvites)
    } else if inner.game_events_objects.contains(&object) {
        Some(InterfaceClass::GameEvents)
    } else if inner.display_shell_objects.contains(&object) {
        Some(InterfaceClass::DisplayShell)
    } else if inner.display_capture_objects.contains(&object) {
        Some(InterfaceClass::DisplayCapture)
    } else if inner.user_gamertag_objects.contains(&object) {
        Some(InterfaceClass::UserGamertag)
    } else if inner.user_device_objects.contains(&object) {
        Some(InterfaceClass::UserDevice)
    } else {
        None
    }
}

/// Validate the interface object before a shared named-export handler runs.
fn object_guard(inner: &Arc<Mutex<Inner>>) -> MethodGuard {
    let inner = Arc::clone(inner);
    Arc::new(move |object: u64, _memory: &GuestMemory| {
        if owned(&inner, object) {
            Ok(())
        } else {
            Err(E_INVALIDARG)
        }
    })
}

