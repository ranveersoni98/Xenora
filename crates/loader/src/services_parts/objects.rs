enum GuestObject {
    Thread(u32),
    File(files::OpenFile),
    Search(files::Search),
    Waitable {
        state: Arc<Mutex<events::Waitable>>,
        access: u32,
    },
    FileMapping {
        size: u64,
        backing: Arc<Mutex<SparsePageStorage>>,
        protection: u32,
        charged_capacity: u64,
    },
    CompletionPort(Arc<Mutex<iocp::CompletionPort>>),
    Pipe {
        state: Arc<Mutex<files::PipeState>>,
        write: bool,
    },
    /// A toolhelp snapshot of the machine's one process: no data, the
    /// enumeration reads the live state.
    Snapshot,
    ConsoleBuffer(Arc<Mutex<console::ScreenBuffer>>),
    /// A handle to the machine's one process, opened through OpenProcess.
    Process,
    ChildProcess(Arc<ChildProcess>),
}

/// Process identity, exit status and wait signal shared by every handle.
struct ChildProcess {
    id: u32,
    status: AtomicU32,
    signal: Arc<Mutex<events::Waitable>>,
    /// Scheduler hooks bound for completion wakes, when a caller with
    /// `ServicesState` access supplied them. `insert_child_process` has no
    /// `ServicesState` in scope, so binding happens at completion time via
    /// `complete_with_hooks` (which also remembers the hooks for later).
    hooks: Mutex<Option<Arc<threads::SchedulerHooks>>>,
}

impl ChildProcess {
    fn status(&self) -> u32 {
        self.status.load(Ordering::Acquire)
    }

    /// Remember the scheduler hooks completion wakes must go through.
    #[allow(dead_code)] // bound by `complete_with_hooks`; kept for callers holding only `Arc` hooks
    fn attach_hooks(&self, hooks: Arc<threads::SchedulerHooks>) {
        *self.hooks.lock().expect("child process hooks") = Some(hooks);
    }

    fn complete(&self, status: u32) {
        self.finish(status, None);
    }

    /// Complete and wake parked waiters through `hooks`, pairing `signal`
    /// with a wake-generation bump as `events::wake_object_waiters` does,
    /// after the waitable lock is dropped. The hooks are also remembered
    /// so a later plain [`Self::complete`] wakes the same way.
    #[allow(dead_code)] // caller is `run_pending_child` in crt_parts/spawn.rs, outside this change's files
    fn complete_with_hooks(&self, status: u32, hooks: Arc<threads::SchedulerHooks>) {
        self.finish(status, Some(hooks));
    }

    fn finish(&self, status: u32, hooks: Option<Arc<threads::SchedulerHooks>>) {
        self.status.store(status, Ordering::Release);
        {
            let mut signal = self.signal.lock().expect("child process signal");
            if let events::Waitable::Event { signaled, .. } = &mut *signal {
                *signaled = true;
            }
        }
        // The waitable lock is dropped before waking, so a retried waiter
        // never queues behind the completer.
        let hooks = match hooks {
            Some(hooks) => {
                *self.hooks.lock().expect("child process hooks") = Some(Arc::clone(&hooks));
                Some(hooks)
            }
            None => self.hooks.lock().expect("child process hooks").clone(),
        };
        if let Some(hooks) = hooks {
            hooks.signal();
            hooks.bump_wake_generation();
        }
    }
}

pub(super) struct MappingViewEntry {
    pub(super) length: u64,
    pub(super) backing: Arc<Mutex<SparsePageStorage>>,
    pub(super) charged_capacity: u64,
}

/// The live views of file mappings machine-wide: guest base address to
/// view length, the object's backing store and whether the view is copy-on-write.
type MappingViews = BTreeMap<u64, MappingViewEntry>;

#[derive(Default)]
struct ObjectState {
    /// Guest thread priorities by thread id (`THREAD_PRIORITY_NORMAL`, 0,
    /// until set). Keyed by thread object, not by handle: every handle
    /// naming one thread (CreateThread, OpenThread, DuplicateHandle
    /// clones) shares an entry, and distinct threads never overwrite each
    /// other. Main-thread handles (`GuestObject::Thread` and the
    /// pseudo-handle) resolve to the main thread id in
    /// `priority_thread`; worker handles key on their `Waitable::Thread`
    /// id. Entries outlive a single handle close: thread ids are never
    /// reused, so a stale entry cannot answer for a new thread, and other
    /// handles to a live thread must keep seeing its priority. The
    /// scheduler never reads this map (see scheduler.rs): a stored guest
    /// priority deliberately does not affect quantum allocation.
    thread_priorities: BTreeMap<u32, i32>,
    active_screen_buffer: u64,
    last_handle: u64,
    handles: BTreeMap<u64, GuestObject>,
    power_requests200: BTreeMap<u64, (u32, [u32; 4])>,
    named_events200: BTreeMap<(u32, String), Weak<Mutex<events::Waitable>>>,
    named_mappings203: BTreeMap<(u32, String), (u64, Weak<Mutex<SparsePageStorage>>, u32)>,
    /// Pending launches and open handles own the process objects.
    child_processes: BTreeMap<u32, Weak<ChildProcess>>,
    files: BTreeMap<String, Arc<Mutex<SparsePageStorage>>>,
    // PHOENIX_CXIII_STREAM: metadata entries share the existing name/handle
    // model; actual bytes are obtained only through the admitted descriptor.
    cxiii_streams: BTreeMap<String, std::fs::File>,
    /// Per-file times as Windows FILETIMEs: creation, access, write. An
    /// entry appears when the file does and moves with it; a file without
    /// one reports the fixed Unix epoch, the answer of a drive that does
    /// not know.
    file_times: BTreeMap<String, [u64; 3]>,
    directories: BTreeSet<String>,
    /// Locked byte ranges per file path, as (owning handle, offset, length, exclusive).
    locks: BTreeMap<String, Vec<(u64, u64, u64, bool)>>,
    /// Files the CRT `_wchmod` made read-only. Writes, truncation and
    /// deletion of one fail; `_wstat` and `_access` report the mode.
    readonly: BTreeSet<String>,
    /// Hard links as alias to canonical name: every alias names a key of
    /// `files`, and content, times, attributes and locks live only under
    /// the canonical name, exactly as the one file behind several directory
    /// entries does on Windows. Deleting the canonical name while aliases
    /// survive promotes one of them, as the file dies only with its last
    /// name.
    hardlinks: BTreeMap<String, String>,
    /// Symbolic links as link name to target text exactly as written:
    /// absolute targets anchor at the volume root, relative ones resolve
    /// against the link's parent directory at follow time, never the
    /// working directory. Content operations follow them, operations on
    /// the names themselves do not - the matrix Windows applies between
    /// opening a file and unlinking it.
    symlinks: BTreeMap<String, String>,
    /// Live views of file mappings: guest base address to (length, backing
    /// store). Machine-wide because only one process executes at a time,
    /// so the running process owns every live view.
    mapping_views: MappingViews,
    next_temp: u32,
    /// Machine-wide pipe end references by handle value, standing in for
    /// the per-process handle tables the machine-wide object table is not.
    pipe_refs: BTreeMap<u64, u32>,
    /// Named-pipe server instances by normalized `\\.\pipe\<name>` key.
    /// Only one instance per name is modeled; the value is its server handle.
    named_pipes: BTreeMap<String, u64>,
    /// The clock file times stamp from: the process clock inside the
    /// machine, none in a bare drive as the tests build one - file times
    /// then stamp at the fixed Unix epoch, exactly the answer they report
    /// for a file no write ever timed.
    clock: Option<Arc<dyn Clock>>,
}

impl ObjectState {
    /// Machine-wide pipe end references, by handle value. The handle tables
    /// of Windows are per-process, which the machine-wide object table is
    /// not: the count stands in for them, so the object lives exactly as
    /// long as some process's descriptor or handle names it.
    pub(crate) fn pipe_ref_add(&mut self, handle: u64) {
        *self.pipe_refs.entry(handle).or_insert(0) += 1;
    }

    /// One reference less: true when the last one went, as the object dies
    /// when nothing anywhere names it.
    pub(crate) fn pipe_ref_release(&mut self, handle: u64) -> bool {
        let Some(count) = self.pipe_refs.get_mut(&handle) else {
            return true;
        };
        *count = count.saturating_sub(1);
        if *count == 0 {
            self.pipe_refs.remove(&handle);
            return true;
        }
        false
    }

    /// Release one reference to a known pipe handle. A duplicated Win32
    /// handle has its own number but keeps the same endpoint alive.
    pub(super) fn close_pipe_handle(&mut self, handle: u64) -> Option<GuestObject> {
        if !self.pipe_ref_release(handle) {
            return None;
        }
        let removed = self.handles.remove(&handle)?;
        self.named_pipes.retain(|_, server| *server != handle);
        let GuestObject::Pipe { state, write } = &removed else {
            unreachable!("close_pipe_handle requires a pipe handle");
        };
        if !self.handles.values().any(|object| {
            matches!(object, GuestObject::Pipe { state: other, write: direction }
                if write == direction && Arc::ptr_eq(state, other))
        }) {
            let mut pipe = state.lock().expect("pipe state");
            if *write {
                pipe.write_open = false;
            } else {
                pipe.read_open = false;
            }
        }
        Some(removed)
    }

    fn next_handle(&self) -> Option<u64> {
        self.handle_after(1)
    }

    fn handle_after(&self, count: usize) -> Option<u64> {
        if count
            > MAX_OBJECT_HANDLES.saturating_sub(
                self.handles
                    .len()
                    .saturating_add(self.power_requests200.len()),
            )
        {
            return None;
        }
        // Never hand out a number a live object still owns: a caller may
        // have inserted an arbitrary handle (the spawn-child fallback at
        // table exhaustion) below the monotonic counter.
        let mut candidate = self.last_handle.checked_add(4 * count as u64)?;
        while self.handles.contains_key(&candidate) {
            candidate = candidate.checked_add(4)?;
        }
        Some(candidate)
    }

    fn insert_handle(&mut self, handle: u64, object: GuestObject) {
        self.handles.insert(handle, object);
        // The counter only moves forward. Regressing it to an arbitrary
        // inserted handle would reissue numbers later inserts still own,
        // silently replacing live objects in the table.
        self.last_handle = self.last_handle.max(handle);
    }

    fn insert_child_process(
        &mut self,
        handle: u64,
        status: u32,
        signaled: bool,
    ) -> Arc<ChildProcess> {
        let child = Arc::new(ChildProcess {
            id: handle as u32,
            status: AtomicU32::new(status),
            signal: Arc::new(Mutex::new(events::Waitable::Event {
                manual_reset: true,
                signaled,
                pending: 0,
                pulse_epoch: 0,
            })),
            hooks: Mutex::new(None),
        });
        self.child_processes
            .retain(|_, process| process.strong_count() != 0);
        self.child_processes
            .insert(child.id, Arc::downgrade(&child));
        self.insert_handle(handle, GuestObject::ChildProcess(Arc::clone(&child)));
        child
    }

    /// Granted rights and worker id behind a handle that names a thread.
    /// `CreateThread`/`OpenThread`/`DuplicateHandle` name a worker thread
    /// as `GuestObject::Waitable` over `Waitable::Thread` (with
    /// `THREAD_ALL_ACCESS` from CreateThread, threads.rs), while the main
    /// thread is named by `GuestObject::Thread`; mirror
    /// `ServicesState::thread_rights` (threads.rs) and accept both. A
    /// waitable of any other kind (event, mutex, ...) is not a thread
    /// handle, whatever access bits it carries. The worker id is `None`
    /// for the main thread's object.
    fn handle_thread_rights(&self, handle: u64) -> Result<(u32, Option<u32>), u32> {
        match self.handles.get(&handle) {
            Some(GuestObject::Thread(access)) => Ok((*access, None)),
            Some(GuestObject::Waitable { state, access }) => {
                let worker_id = match &*state.lock().expect("guest waitable state") {
                    events::Waitable::Thread { id, .. } => Some(*id),
                    _ => None,
                };
                match worker_id {
                    Some(id) => Ok((*access, Some(id))),
                    None => Err(ERROR_INVALID_HANDLE),
                }
            }
            _ => Err(ERROR_INVALID_HANDLE),
        }
    }

    fn check_access(&self, handle: u64, required: u32) -> Result<(), u32> {
        if handle == CURRENT_THREAD {
            return Ok(());
        }
        let (access, _) = self.handle_thread_rights(handle)?;
        if access & required != 0 {
            Ok(())
        } else {
            Err(ERROR_ACCESS_DENIED)
        }
    }

    /// Thread id whose priority `handle` names, when the handle carries
    /// any of `required` (the composite masks in `THREAD_QUERY_RIGHTS` /
    /// `THREAD_SET_RIGHTS` pass on either bit, as on the main-thread
    /// object). The pseudo-handle and main-thread handles resolve to
    /// `main_thread_id`; worker handles resolve to their thread id.
    fn priority_thread(
        &self,
        handle: u64,
        main_thread_id: u32,
        required: u32,
    ) -> Result<u32, u32> {
        if handle == CURRENT_THREAD {
            return Ok(main_thread_id);
        }
        let (access, worker_id) = self.handle_thread_rights(handle)?;
        if access & required == 0 {
            return Err(ERROR_ACCESS_DENIED);
        }
        Ok(worker_id.unwrap_or(main_thread_id))
    }
}

#[cfg(test)]
#[test]
fn child_process_complete_bumps_wake_generation_for_parked_waiter() {
    use crate::cpu::CpuState;
    use crate::memory::MemoryPermissions;

    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut memory = GuestMemory::new();
    memory
        .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
        .unwrap();
    let main = CpuState {
        gs_base: 1,
        ..CpuState::default()
    };
    state.attach_scheduler(&main, &memory).unwrap();

    let child = {
        let mut objects = state.objects.lock().expect("guest object state");
        objects.insert_child_process(0x5100, 259, false)
    };
    let signaled = |child: &ChildProcess| {
        matches!(
            &*child.signal.lock().expect("child process signal"),
            events::Waitable::Event { signaled: true, .. }
        )
    };
    assert_eq!(child.status(), 259);
    assert!(!signaled(&child));

    // Completion through explicit hooks: status and signal land, then the
    // signal+bump pairing wakes a waiter parked on this process promptly.
    let generation = state.hooks.wake_generation();
    child.complete_with_hooks(7, Arc::clone(&state.hooks));
    assert_eq!(child.status(), 7);
    assert!(signaled(&child));
    assert!(
        state.hooks.wake_generation() > generation,
        "complete_with_hooks must bump the wake generation alongside signal()"
    );
    assert!(
        state.hooks.switch_requested(),
        "complete_with_hooks must signal()"
    );
    let bumped = state.hooks.wake_generation();
    state.hooks.take_switch();
    assert_eq!(
        state.hooks.wake_generation(),
        bumped,
        "consuming the switch flag must not lose the generation bump"
    );

    // Hooks bound by the first completion are remembered: the legacy
    // `complete(status)` entry point wakes through them too.
    let generation = state.hooks.wake_generation();
    child.complete(9);
    assert_eq!(child.status(), 9);
    assert!(
        state.hooks.wake_generation() > generation,
        "complete() must wake through the remembered hooks"
    );
    state.detach_scheduler(&mut memory, None);
}

#[cfg(test)]
#[test]
fn waitable_worker_handles_pass_priority_rights_per_thread() {
    // CreateThread names a worker as Waitable::Thread with
    // THREAD_ALL_ACCESS; OpenThread(main) names the main thread as
    // GuestObject::Thread. Both shapes must pass the priority rights
    // check, keyed to their own thread, and a non-thread waitable must
    // not pass however many access bits it carries.
    const MAIN_ID: u32 = 7;
    const WORKER_ID: u32 = 9;
    const OTHER_ID: u32 = 10;
    let worker = || {
        Arc::new(Mutex::new(events::Waitable::Thread {
            id: WORKER_ID,
            exit_code: None,
        }))
    };
    let mut objects = ObjectState::default();
    objects.insert_handle(
        0x100,
        GuestObject::Waitable {
            state: worker(),
            access: threads::THREAD_ALL_ACCESS,
        },
    );
    objects.insert_handle(
        0x104,
        GuestObject::Waitable {
            state: Arc::new(Mutex::new(events::Waitable::Thread {
                id: OTHER_ID,
                exit_code: None,
            })),
            access: threads::THREAD_ALL_ACCESS,
        },
    );
    // OpenThread(worker, THREAD_QUERY_INFORMATION) shape.
    objects.insert_handle(
        0x108,
        GuestObject::Waitable {
            state: worker(),
            access: 0x40,
        },
    );
    objects.insert_handle(
        0x10c,
        GuestObject::Waitable {
            state: Arc::new(Mutex::new(events::Waitable::Event {
                manual_reset: true,
                signaled: false,
                pending: 0,
                pulse_epoch: 0,
            })),
            access: threads::THREAD_ALL_ACCESS,
        },
    );
    // OpenThread(main, THREAD_SET_INFORMATION | THREAD_QUERY_INFORMATION).
    objects.insert_handle(0x110, GuestObject::Thread(0x60));

    assert_eq!(objects.check_access(0x100, THREAD_QUERY_RIGHTS), Ok(()));
    assert_eq!(objects.check_access(0x100, THREAD_SET_RIGHTS), Ok(()));
    assert_eq!(objects.check_access(0x108, THREAD_QUERY_RIGHTS), Ok(()));
    assert_eq!(
        objects.check_access(0x108, THREAD_SET_RIGHTS),
        Err(ERROR_ACCESS_DENIED)
    );
    assert_eq!(
        objects.check_access(0x10c, THREAD_QUERY_RIGHTS),
        Err(ERROR_INVALID_HANDLE)
    );
    assert_eq!(
        objects.check_access(0x999, THREAD_QUERY_RIGHTS),
        Err(ERROR_INVALID_HANDLE)
    );

    assert_eq!(
        objects.priority_thread(0x100, MAIN_ID, THREAD_SET_RIGHTS),
        Ok(WORKER_ID)
    );
    assert_eq!(
        objects.priority_thread(0x104, MAIN_ID, THREAD_SET_RIGHTS),
        Ok(OTHER_ID)
    );
    assert_eq!(
        objects.priority_thread(0x110, MAIN_ID, THREAD_SET_RIGHTS),
        Ok(MAIN_ID)
    );
    assert_eq!(
        objects.priority_thread(CURRENT_THREAD, MAIN_ID, THREAD_SET_RIGHTS),
        Ok(MAIN_ID)
    );
    assert_eq!(
        objects.priority_thread(0x108, MAIN_ID, THREAD_SET_RIGHTS),
        Err(ERROR_ACCESS_DENIED)
    );

    // Storage is per thread object: setting one worker leaves the main
    // thread and the other worker at the unset default.
    objects.thread_priorities.insert(WORKER_ID, 2);
    assert_eq!(objects.thread_priorities.get(&WORKER_ID), Some(&2));
    assert_eq!(objects.thread_priorities.get(&MAIN_ID), None);
    assert_eq!(objects.thread_priorities.get(&OTHER_ID), None);
}

#[cfg(test)]
#[test]
fn worker_handle_priority_round_trips_through_handlers() {
    // The guest-visible handler path (the same entry points the runtime
    // adapters call): a real CreateThread-shaped worker handle sets and
    // reads back its own priority, the main thread's priority is
    // untouched, and a query-only handle to the same worker is denied
    // for setting (not mistaken for an invalid handle).
    const WORKER_ID: u32 = 9;
    const TEB: u64 = 0x3000;
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut memory = GuestMemory::new();
    {
        let mut objects = state.objects.lock().expect("guest object state");
        objects.insert_handle(
            0x100,
            GuestObject::Waitable {
                state: Arc::new(Mutex::new(events::Waitable::Thread {
                    id: WORKER_ID,
                    exit_code: None,
                })),
                access: threads::THREAD_ALL_ACCESS,
            },
        );
        objects.insert_handle(
            0x104,
            GuestObject::Waitable {
                state: Arc::new(Mutex::new(events::Waitable::Thread {
                    id: WORKER_ID,
                    exit_code: None,
                })),
                access: 0x40, // THREAD_QUERY_INFORMATION only
            },
        );
    }
    let mut context = crate::runtime::ServiceContext {
        state: &state,
        teb: TEB,
        memory: &mut memory,
    };
    assert_eq!(
        crate::services::handlers::get_thread_priority(&mut context, 0x100),
        Ok(0)
    );
    assert_eq!(
        crate::services::handlers::set_thread_priority(&mut context, 0x100, 2),
        Ok(true)
    );
    assert_eq!(
        crate::services::handlers::get_thread_priority(&mut context, 0x100),
        Ok(2)
    );
    // The second handle to the same worker sees the same stored value.
    assert_eq!(
        crate::services::handlers::get_thread_priority(&mut context, 0x104),
        Ok(2)
    );
    // ...but cannot set it without THREAD_SET_INFORMATION.
    assert_eq!(
        crate::services::handlers::set_thread_priority(&mut context, 0x104, 1),
        Ok(false)
    );
    assert_eq!(state.last_error(TEB), ERROR_ACCESS_DENIED);
    // The main thread (pseudo-handle from this non-worker context) is
    // independent: still at the default, and setting it does not move
    // the worker's stored priority.
    assert_eq!(
        crate::services::handlers::get_thread_priority(&mut context, CURRENT_THREAD),
        Ok(0)
    );
    assert_eq!(
        crate::services::handlers::set_thread_priority(&mut context, CURRENT_THREAD, -1),
        Ok(true)
    );
    assert_eq!(
        crate::services::handlers::get_thread_priority(&mut context, CURRENT_THREAD),
        Ok(-1)
    );
    assert_eq!(
        crate::services::handlers::get_thread_priority(&mut context, 0x100),
        Ok(2)
    );
    // Unknown handles keep the documented error return.
    assert_eq!(
        crate::services::handlers::get_thread_priority(&mut context, 0x999),
        Ok(THREAD_PRIORITY_ERROR_RETURN as i32)
    );
    assert_eq!(state.last_error(TEB), ERROR_INVALID_HANDLE);
}
